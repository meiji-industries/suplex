//! TypeScript `RootController`: Root operations for every workflow.

use super::CoordinationError;
use crate::shared::hash::sha256_hex;
use std::path::Path;

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Map, Value, json};

use crate::{
    delivery::operations::DeliveryOperations,
    http::contracts::task_reads::{WorkerAssignmentMode, WorkerAssignmentPurpose},
    http::contracts::typed::tasks::TaskWorkerReplacementBody,
    platform::{
        artifacts,
        database::{DatabaseResult, OpenMode, SuplexDatabase},
    },
    runtimes::{task_harness::ReaderSession, task_harness_registry},
    tasks::{
        control::{SessionRow, TaskControlRow, TaskProfile, TaskStatus, TurnRow, TurnStatus},
        worktree,
    },
};

use super::{
    advisor_bridge::AdvisorRole,
    advisor_evidence,
    root_bridge::RootIdentity,
    root_prompts::{self, WorkerAssignmentText},
    root_session_store::{self, RootObservationRows},
    worker_evidence::{self, EvidenceQuery},
    workflows::{
        ReviewRange, Workflow, advisor_label, latest_review, same_range, turn_outcome,
        turn_workflow_input,
    },
};
use crate::tasks::control::SessionKind;

/// TypeScript `WorkerAssignment` after the Root tool contract validated it.
pub struct WorkerAssignment {
    pub plan: Option<String>,
    pub acceptance_criteria: Vec<String>,
    pub instruction: String,
    pub mode: WorkerAssignmentMode,
    pub purpose: WorkerAssignmentPurpose,
    pub advisor_turn_id: Option<String>,
    pub advisor_session_id: Option<String>,
    pub candidate_turn_ids: Option<[String; 2]>,
    pub candidate_session_ids: Option<[String; 2]>,
}

const DELEGATED_NEXT: &str = "End this Coordinator turn now. Suplex will send the Worker's native result as a new turn on this same session. Do not poll or wait inside this turn.";
const REPLACED_NEXT: &str = "End this Coordinator turn. Suplex will stop the outgoing execution before starting this fresh Worker. Existing task limits remain in effect.";

/// Reserve an active Root and persist its first prompt once. Repeated host
/// recovery returns the same session without replaying a completed turn.
pub fn prepare_root(database: &mut SuplexDatabase, task_id: &str) -> DatabaseResult<SessionRow> {
    let root = root_session_store::reserve_root(database, task_id, chrono::Utc::now())?;
    let rows = root_session_store::root_observation_rows(database, task_id)?;
    let prompt =
        root_prompts::initial_coordinator_prompt(&rows.control, &rows.context, &rows.dependencies);
    root_session_store::ensure_initial_prompt(database, &root, &prompt, chrono::Utc::now())?;
    Ok(root)
}

fn invalid(message: &'static str) -> Box<dyn std::error::Error + Send + Sync> {
    CoordinationError::refused(message).into()
}

fn completed_worker_turn<'a>(turns: &'a [TurnRow], session_id: &str) -> Option<&'a TurnRow> {
    turns
        .iter()
        .rev()
        .find(|turn| turn.session_id == session_id && turn.status == TurnStatus::Completed)
}

fn accepted_assignment(turns: &[TurnRow], worker: &SessionRow) -> Option<Value> {
    let turn = turns
        .iter()
        .rev()
        .find(|turn| turn.session_id == worker.id && turn.generation == worker.generation)?;
    Some(match &turn.workflow_input {
        Some(input) if input["kind"] == SessionKind::Worker.as_str() => {
            json!({"kind":"workflow_input","input":input})
        }
        _ => json!({"kind":"saved_prompt","prompt":turn.prompt_text}),
    })
}

fn worker_result(turn: &TurnRow) -> Value {
    let observation = turn
        .terminal_observation
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
    let (state, text, tools_stored, limitation, verification_range) = match observation {
        Some(value) if value.is_object() => (
            value
                .get("state")
                .filter(|item| item.is_string())
                .cloned()
                .unwrap_or(Value::Null),
            value
                .get("text")
                .filter(|item| item.is_string())
                .cloned()
                .unwrap_or(Value::Null),
            value.get("tools").is_some_and(Value::is_array),
            value.get("toolsLimit").cloned().unwrap_or(Value::Null),
            value
                .get("verificationRange")
                .cloned()
                .unwrap_or(Value::Null),
        ),
        _ => (Value::Null, Value::Null, false, Value::Null, Value::Null),
    };
    json!({
        "turnId": turn.id, "state": state, "text": text,
        "evidence": {"operation":"read_worker_evidence", "toolsStored":tools_stored, "limitation":limitation},
        "verificationRange": verification_range,
    })
}

fn public_control(control: TaskControlRow) -> DatabaseResult<Value> {
    let mut control = serde_json::to_value(control)?;
    let workflow_state = control
        .get_mut("workflowState")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| invalid("workflow state is missing"))?;
    workflow_state.retain(|key, _| {
        matches!(
            key.as_str(),
            "version" | "reviews" | "acceptedDelivery" | "deliveryWait" | "completion"
        )
    });
    Ok(control)
}

fn assemble_observation(
    rows: RootObservationRows,
    worktree: Value,
    pull_request: Value,
) -> DatabaseResult<Value> {
    let mut results = Map::new();
    for worker in &rows.workers {
        let result = completed_worker_turn(&rows.turns, &worker.id)
            .map(worker_result)
            .unwrap_or(Value::Null);
        results.insert(worker.id.clone(), result);
    }
    let worker_result = rows
        .worker
        .as_ref()
        .and_then(|worker| results.get(&worker.id))
        .cloned()
        .unwrap_or(Value::Null);
    let accepted = rows
        .worker
        .as_ref()
        .filter(|worker| worker.advisor_role.is_none())
        .and_then(|worker| accepted_assignment(&rows.turns, worker))
        .unwrap_or(Value::Null);
    Ok(json!({
        "control": public_control(rows.control)?,
        "context": rows.context,
        "dependencies": rows.dependencies,
        "root": rows.root,
        "worker": rows.worker,
        "acceptedAssignment": accepted,
        "workerResult": worker_result,
        "workers": rows.workers,
        "results": results,
        "worktree": worktree,
        "pullRequest": pull_request,
        // Reached only after `delivery::operations::observe` succeeded.
        "github": {"available":true},
    }))
}

/// Observe durable task intent and fresh local Git state for the current Root.
/// A missing Git observation is reported as unknown; it does not gate the task.
pub async fn observe(
    database: &mut SuplexDatabase,
    database_path: &Path,
    root: &RootIdentity,
) -> DatabaseResult<Value> {
    let rows = open_root(database, root)?;
    let (pull_request, github) =
        crate::delivery::operations::observe_for_root(database_path, &rows.control).await?;
    let worktree = match &rows.control.worktree {
        Some(worktree) => match worktree::observe_worktree(Path::new(&worktree.path)) {
            Ok(observed) => json!({"headSha":observed.head_sha,"dirty":observed.dirty}),
            Err(error) => json!({"state":"unknown","error":error.to_string()}),
        },
        None => Value::Null,
    };
    let mut observation = assemble_observation(rows, worktree, pull_request)?;
    observation["github"] = github;
    Ok(observation)
}

/// Return task-owned image bytes to the Root MCP tool after a fresh Root check.
/// The artifact row is scoped by both task and company; the file hash is live
/// evidence that the opaque bytes still match that row.
pub fn read_image(
    database: &SuplexDatabase,
    artifact_root: &Path,
    root: &RootIdentity,
    artifact_id: &str,
) -> DatabaseResult<Value> {
    root_session_store::assert_current_root(
        database,
        &root.task_id,
        &root.session_id,
        root.generation,
    )?;
    let artifact = root_session_store::task_artifact(database, &root.task_id, artifact_id)?
        .ok_or_else(|| invalid("Task image is not available"))?;
    if !matches!(artifact.kind.as_str(), "task-image" | "delivery-image")
        || !matches!(
            artifact.mime_type.as_str(),
            "image/png" | "image/jpeg" | "image/webp" | "image/gif"
        )
    {
        return Err(invalid("Task image is not available"));
    }
    let bytes = artifacts::read(artifact_root, &artifact.company_id, &artifact.storage_path)?;
    root_session_store::assert_current_root(
        database,
        &root.task_id,
        &root.session_id,
        root.generation,
    )?;
    if sha256_hex(&bytes) != artifact.sha256 {
        return Err(invalid("The task image changed in storage"));
    }
    Ok(
        json!({"kind":"image", "filename":artifact.filename, "mimeType":artifact.mime_type, "data":STANDARD.encode(bytes)}),
    )
}

pub struct WorkerEvidenceRequest {
    pub turn_id: String,
    pub query: EvidenceQuery,
}

/// Read an admitted Worker's native turn log. The log is the evidence source;
/// persisted completion metadata only identifies and describes that turn.
pub async fn read_worker_evidence(
    database: &mut SuplexDatabase,
    database_path: &Path,
    root: &RootIdentity,
    request: &WorkerEvidenceRequest,
) -> DatabaseResult<Value> {
    let rows = open_root(database, root)?;
    let turn = rows
        .turns
        .iter()
        .find(|turn| turn.id == request.turn_id)
        .ok_or_else(|| invalid("Worker turn does not belong to this task"))?;
    let session = rows
        .session(&turn.session_id)
        .filter(|session| session.is_plain_worker())
        .ok_or_else(|| invalid("Worker turn does not belong to this task"))?;
    let session_id = session.id.as_str();
    let native_session_id = session.native_session_id.as_deref().unwrap_or_default();
    // An unbound session is read by its profile provider.
    let provider = session
        .profile
        .as_ref()
        .map(|profile| profile.provider.as_str());
    let reader = Some(native_session_id)
        .filter(|id| !id.is_empty())
        .and_then(task_harness_registry::native_session_reader)
        .or_else(|| {
            task_harness_registry::for_profile(
                provider.unwrap_or(rows.control.worker_profile.provider.as_str()),
            )
        });
    let evidence = reader
        .ok_or_else(|| invalid("The native provider is unavailable"))?
        .turn_evidence(
            &ReaderSession {
                database_path,
                session_id,
                native_session_id,
                instance_home_directory: session
                    .profile
                    .as_ref()
                    .and_then(TaskProfile::instance_home_directory)
                    .map(Path::new),
            },
            &request.turn_id,
        )
        .await?;
    let (tools, limitation) = match evidence {
        Some(tools) => (tools, Value::Null),
        None => (Vec::new(), json!("The native turn log is missing")),
    };
    let result = worker_evidence::read(&tools, &request.query)?;
    let mut output = result
        .as_object()
        .cloned()
        .ok_or_else(|| invalid("Worker evidence result is invalid"))?;
    output.insert("turnId".into(), json!(request.turn_id));
    output.insert("sessionId".into(), json!(session_id));
    output.insert(
        "localObservation".into(),
        json!({
            "status":turn.status,
            "terminalObservationAvailable":turn.terminal_observation.is_some(),
            "nativeTurnIdAvailable":turn.native_turn_id.is_some(),
        }),
    );
    output.insert("limitation".into(), limitation);
    Ok(Value::Object(output))
}

/// Before an external mutation: the Root is still current and this bridge
/// still owns the task's tool token.
fn recheck(
    database: &SuplexDatabase,
    root: &RootIdentity,
    owner_token: &str,
) -> DatabaseResult<()> {
    root_session_store::assert_current_root(
        database,
        &root.task_id,
        &root.session_id,
        root.generation,
    )?;
    root_session_store::assert_tool_owner(database, &root.task_id, owner_token)
}

fn delivery_failure(
    code: &'static str,
    message: &'static str,
) -> Box<dyn std::error::Error + Send + Sync> {
    crate::delivery::DeliveryError::operation(code, message).into()
}

pub struct ObservedRange {
    pub range: ReviewRange,
    pub base_branch: String,
    pub clean: bool,
}

/// TypeScript `currentRange`: the published-base-to-local-head range with the
/// tree state. Delegation pins Advisor and Worker inputs to it.
pub async fn current_range(database_path: &Path, task_id: &str) -> DatabaseResult<ObservedRange> {
    // The range read uses Git and GitHub only; it reads no stored artifacts.
    let observed = DeliveryOperations::new(database_path, Path::new(""))
        .current_range(task_id)
        .await?;
    Ok(ObservedRange {
        range: ReviewRange::from_value(&observed)
            .ok_or_else(|| invalid("The delivery range observation is invalid"))?,
        base_branch: observed["baseBranch"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        clean: observed["clean"] == true,
    })
}

/// Why the live source no longer matches a pinned range: the reason, the
/// observed range when known, and whether the worktree was clean.
pub type SourceMismatch = (String, Option<ReviewRange>, Option<bool>);

/// Compares the live committed source with a pinned range; any observation
/// failure is a concrete reason, never an approval.
pub async fn source_still_matches(
    database_path: &Path,
    task_id: &str,
    pinned: &ReviewRange,
    activity: &str,
) -> Result<ReviewRange, SourceMismatch> {
    let observed = match current_range(database_path, task_id).await {
        Ok(observed) => observed,
        Err(error) => {
            return Err((
                format!("The source could not be observed after the {activity}: {error}"),
                None,
                None,
            ));
        }
    };
    let short = |sha: &str| sha[..sha.len().min(12)].to_owned();
    if !observed.clean {
        return Err((
            format!(
                "The worktree has uncommitted changes after the {activity}; the pinned range {}..{} cannot be confirmed",
                short(&pinned.base_sha),
                short(&pinned.head_sha)
            ),
            Some(observed.range),
            Some(false),
        ));
    }
    if !same_range(&observed.range, pinned) {
        return Err((
            format!(
                "The source range changed during the {activity}: pinned base {} head {} ({} files), observed base {} head {} ({} files)",
                short(&pinned.base_sha),
                short(&pinned.head_sha),
                pinned.files.len(),
                short(&observed.range.base_sha),
                short(&observed.range.head_sha),
                observed.range.files.len()
            ),
            Some(observed.range),
            Some(true),
        ));
    }
    Ok(observed.range)
}

/// The current Root's task rows after a fresh Root check.
fn open_root(
    database: &SuplexDatabase,
    root: &RootIdentity,
) -> DatabaseResult<RootObservationRows> {
    root_session_store::assert_current_root(
        database,
        &root.task_id,
        &root.session_id,
        root.generation,
    )?;
    root_session_store::root_observation_rows(database, &root.task_id)
}

fn launched_worker(
    database: &SuplexDatabase,
    task_id: &str,
    worker: SessionRow,
) -> DatabaseResult<Value> {
    let after = root_session_store::root_observation_rows(database, task_id)?;
    let accepted = accepted_assignment(&after.turns, &worker).unwrap_or(Value::Null);
    Ok(json!({"worker":worker,"acceptedAssignment":accepted,"next":DELEGATED_NEXT}))
}

/// TypeScript `findAdvisorReport`: the named report turn, or the latest valid
/// report turn of the named session.
fn find_advisor_report<'a>(
    rows: &'a RootObservationRows,
    turn_id: Option<&str>,
    session_id: Option<&str>,
) -> Option<(&'a SessionRow, &'a TurnRow, &'a Value)> {
    let candidates: Vec<&TurnRow> = match turn_id {
        Some(id) => rows.turns.iter().filter(|turn| turn.id == id).collect(),
        None => rows
            .turns
            .iter()
            .rev()
            .filter(|turn| Some(turn.session_id.as_str()) == session_id)
            .collect(),
    };
    candidates.into_iter().find_map(|turn| {
        let session = rows.session(&turn.session_id)?;
        let role = session.advisor_role?;
        let input = turn_workflow_input(&rows.sessions, turn)?;
        let outcome = turn_outcome(turn.terminal_observation.as_deref()).advisor?;
        (turn.status == TurnStatus::Completed
            && input["kind"] == "advisor"
            && !outcome["result"].is_null()
            && outcome["role"] == role.as_str())
        .then_some((session, turn, input))
    })
}

const DIRTY_CHECK_SOURCE: &str = "The worktree has uncommitted changes. A check-only assignment needs a committed source; commit or discard the changes first.";

/// Direct mode belongs to Direct build; planned mode needs the plan.
fn check_assignment_mode(assignment: &WorkerAssignment, workflow: Workflow) -> DatabaseResult<()> {
    if assignment.mode == WorkerAssignmentMode::Direct && workflow != Workflow::DirectBuild {
        return Err(invalid(
            "Direct mode is legal only for the Direct build workflow. Supply a plan in planned mode.",
        ));
    }
    if assignment.mode == WorkerAssignmentMode::Planned
        && assignment.plan.as_deref().is_none_or(str::is_empty)
    {
        return Err(invalid(
            "A planned assignment requires the Coordinator's plan.",
        ));
    }
    Ok(())
}

/// A check-only assignment needs a committed source.
fn require_committed(observed: &ObservedRange) -> DatabaseResult<()> {
    if !observed.clean {
        return Err(delivery_failure("worktree_dirty", DIRTY_CHECK_SOURCE));
    }
    Ok(())
}

/// One Coordinator assignment rendered as Worker text and workflow input.
struct AssignmentDraft<'a> {
    assignment: &'a WorkerAssignment,
    visual_evidence: String,
    run_project_tests: bool,
}

impl AssignmentDraft<'_> {
    fn text(
        &self,
        range: Option<&ReviewRange>,
        advisor_report: Option<(&str, &str)>,
    ) -> DatabaseResult<String> {
        let assignment = self.assignment;
        Ok(
            root_prompts::compose_worker_assignment(&WorkerAssignmentText {
                mode: assignment.mode.as_str(),
                purpose: assignment.purpose.as_str(),
                plan: assignment.plan.as_deref(),
                acceptance_criteria: &assignment.acceptance_criteria,
                instruction: &assignment.instruction,
                visual_evidence: &self.visual_evidence,
                run_project_tests: self.run_project_tests,
                verification_range: range
                    .map(|range| (range.base_sha.as_str(), range.head_sha.as_str())),
                advisor_report,
            })
            .map_err(std::io::Error::other)?,
        )
    }

    /// `range` is absent only for an unpinned Standard implementation.
    fn input(
        &self,
        range: Option<&ReviewRange>,
        advisor_report: Value,
        candidate_reports: Value,
    ) -> Value {
        let assignment = self.assignment;
        json!({"kind":"worker","version":2,"mode":assignment.mode,"purpose":assignment.purpose,"range":range,"plan":assignment.plan,
            "acceptanceCriteria":assignment.acceptance_criteria,"instruction":assignment.instruction,
            "advisorReport":advisor_report,"candidateReports":candidate_reports})
    }
}

/// Launch the standard Worker for the current Root with the saved assignment.
fn launch_worker(
    database: &mut SuplexDatabase,
    root: &RootIdentity,
    assignment: &WorkerAssignment,
    text: &str,
    workflow_input: Option<&Value>,
) -> DatabaseResult<Value> {
    let prompt =
        root_prompts::worker_prompt(assignment.mode.as_str(), assignment.purpose.as_str(), text)?;
    let current_root = root_session_store::current_root(database, &root.task_id)?
        .ok_or_else(|| invalid(root_session_store::ROOT_IDENTITY_MISMATCH_MESSAGE))?;
    let worker = root_session_store::launch_standard_worker(
        database,
        &current_root,
        text,
        &prompt,
        workflow_input,
        chrono::Utc::now(),
    )?;
    launched_worker(database, &root.task_id, worker)
}

/// A plain Worker already completed an implementation for this task.
fn implementation_built(rows: &RootObservationRows) -> bool {
    rows.turns.iter().any(|turn| {
        let input = turn_workflow_input(&rows.sessions, turn);
        rows.session(&turn.session_id)
            .is_some_and(SessionRow::is_plain_worker)
            && input.is_some_and(|input| {
                input["kind"] == SessionKind::Worker.as_str()
                    && input["purpose"] == WorkerAssignmentPurpose::Implementation.as_str()
            })
            && turn.status == TurnStatus::Completed
            && turn_outcome(turn.terminal_observation.as_deref())
                .state
                .as_deref()
                == Some("completed")
    })
}

/// The named Planner report, which must be valid and planned against `range`.
fn planner_report(
    rows: &RootObservationRows,
    id: &str,
    role: AdvisorRole,
    by_turn: bool,
    range: &ReviewRange,
) -> DatabaseResult<Value> {
    let label = advisor_label(role.as_str());
    let report = if by_turn {
        find_advisor_report(rows, Some(id), None)
    } else {
        find_advisor_report(rows, None, Some(id))
    }
    .filter(|(session, _, input)| {
        session.advisor_role == Some(role) && input["role"] == role.as_str()
    })
    .ok_or_else(|| {
        CoordinationError::refused(format!(
            "{label} session {id} is not a completed valid {label} report for this task."
        ))
    })?;
    let planned = ReviewRange::from_value(&report.2["range"]).unwrap_or_default();
    if !same_range(&planned, range) {
        return Err(CoordinationError::refused(format!("{label} planned against a different source range. Request new plans for the current range.")).into());
    }
    Ok(json!({"sessionId":report.0.id,"turnId":report.1.id}))
}

/// Combined planning: the first implementation names the Plan A and Plan B
/// reports it combines. Every other assignment carries none.
fn candidate_plan_reports(
    rows: &RootObservationRows,
    workflow: Workflow,
    assignment: &WorkerAssignment,
    range: &ReviewRange,
) -> DatabaseResult<Value> {
    if workflow != Workflow::CompetingPlans {
        if assignment.candidate_turn_ids.is_some() || assignment.candidate_session_ids.is_some() {
            return Err(invalid("candidateTurnIds apply only to Combined planning."));
        }
        return Ok(Value::Null);
    }
    if assignment.purpose != WorkerAssignmentPurpose::Implementation || implementation_built(rows) {
        return Ok(Value::Null);
    }
    let by_turn = assignment.candidate_turn_ids.is_some();
    let Some([a, b]) = assignment
        .candidate_turn_ids
        .as_ref()
        .or(assignment.candidate_session_ids.as_ref())
    else {
        return Err(invalid(
            "Combined planning requires candidateSessionIds or candidateTurnIds [Plan A, Plan B] for the first implementation.",
        ));
    };
    if a == b {
        return Err(invalid(
            "candidateSessionIds must name two distinct Advisor sessions.",
        ));
    }
    let reports = [(a, AdvisorRole::PlannerA), (b, AdvisorRole::PlannerB)]
        .into_iter()
        .map(|(id, role)| planner_report(rows, id, role, by_turn, range))
        .collect::<DatabaseResult<Vec<_>>>()?;
    Ok(Value::Array(reports))
}

/// Approve then build: the first implementation builds the user-approved plan
/// exactly. Repairs and checks after that build need no new approval.
pub(crate) fn check_plan_approval(
    rows: &RootObservationRows,
    workflow: Workflow,
    assignment: &WorkerAssignment,
) -> DatabaseResult<()> {
    if workflow != Workflow::ApproveThenBuild
        || assignment.purpose != WorkerAssignmentPurpose::Implementation
        || implementation_built(rows)
    {
        return Ok(());
    }
    let approved = rows
        .control
        .workflow_state
        .plan_approval
        .as_ref()
        .and_then(|approval| approval.approved.as_deref());
    match approved {
        Some(plan) if assignment.plan.as_deref().map(str::trim) == Some(plan) => Ok(()),
        Some(_) => Err(CoordinationError::refused("This plan is not the plan the user approved. Delegate the approved plan exactly, or call request_plan_approval with the new plan and end this turn.").into()),
        None => Err(CoordinationError::refused("The user has not approved a plan. Call request_plan_approval with the complete plan and end this turn. Delegate Worker after the user approves it.").into()),
    }
}

fn matches_rater_reference(
    raw: &str,
    latest: &super::workflows::ReviewRecord,
    native_session_id: Option<&str>,
    result_receipt_id: Option<&str>,
) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed == latest.turn_id
        || trimmed == latest.session_id
        || native_session_id == Some(trimmed)
        || result_receipt_id == Some(trimmed)
    {
        return true;
    }
    let without_suffix = trimmed.strip_suffix(":completed").unwrap_or(trimmed);
    let Some((session_part, turn_part)) = without_suffix.rsplit_once(':') else {
        return false;
    };
    turn_part == latest.turn_id
        && (session_part == latest.session_id || native_session_id == Some(session_part))
}

/// Pull request repair: the implementation carries the latest valid Rater
/// report text and its reference.
pub(crate) fn rater_reference(
    rows: &RootObservationRows,
    assignment: &WorkerAssignment,
) -> DatabaseResult<(String, Value)> {
    let latest_rater = latest_review(&rows.control.workflow_state.reviews, AdvisorRole::Rater);
    let latest = latest_rater
        .filter(|latest| latest.result.is_some())
        .ok_or_else(|| {
            let detail = match latest_rater {
                Some(latest) => format!(
                    " The latest Rater report (turn {}) is invalid; request a fresh Rater assessment.",
                    latest.turn_id
                ),
                None => " No Rater report exists yet; request a Rater assessment first.".into(),
            };
            CoordinationError::refused(format!(
                "advisorTurnId must be the latest valid Rater report for this task.{detail}"
            ))
        })?;
    let report = rows
        .turns
        .iter()
        .find(|turn| {
            turn.id == latest.turn_id
                && turn.session_id == latest.session_id
                && turn.status == TurnStatus::Completed
        })
        .ok_or_else(|| invalid("The latest Rater report turn is missing."))?;
    let native_session_id = rows
        .session(&latest.session_id)
        .and_then(|session| session.native_session_id.as_deref());
    for supplied in [
        assignment.advisor_turn_id.as_deref(),
        assignment.advisor_session_id.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if !matches_rater_reference(
            supplied,
            latest,
            native_session_id,
            report.result_receipt_id.as_deref(),
        ) {
            return Err(CoordinationError::refused(format!(
                "advisorTurnId must be the latest valid Rater report for this task. Use advisorTurnId {}.",
                latest.turn_id
            ))
            .into());
        }
    }
    let text = turn_outcome(report.terminal_observation.as_deref())
        .text
        .unwrap_or_default();
    Ok((
        text,
        json!({"sessionId":latest.session_id,"turnId":latest.turn_id}),
    ))
}

/// An optional Advisor report reference outside pull request repair.
fn advisor_reference(
    rows: &RootObservationRows,
    assignment: &WorkerAssignment,
) -> DatabaseResult<Value> {
    if assignment.advisor_turn_id.is_none() && assignment.advisor_session_id.is_none() {
        return Ok(Value::Null);
    }
    let report = find_advisor_report(
        rows,
        assignment.advisor_turn_id.as_deref(),
        assignment.advisor_session_id.as_deref(),
    )
    .ok_or_else(|| {
        invalid("The Advisor reference does not name a completed report for this task.")
    })?;
    Ok(json!({"sessionId":report.0.id,"turnId":report.1.id}))
}

/// The Rater report text and reference for pull request repair, or any other
/// named Advisor reference.
fn advisor_references(
    rows: &RootObservationRows,
    workflow: Workflow,
    assignment: &WorkerAssignment,
) -> DatabaseResult<(Option<String>, Value)> {
    if workflow == Workflow::RefinePullRequest
        && assignment.purpose == WorkerAssignmentPurpose::Implementation
    {
        let (text, reference) = rater_reference(rows, assignment)?;
        return Ok((Some(text), reference));
    }
    Ok((None, advisor_reference(rows, assignment)?))
}

/// TypeScript `delegateWorker`. Standard implementation keeps its unpinned
/// assignment; every other assignment is pinned to the committed live range.
pub async fn delegate_worker(
    database: &mut SuplexDatabase,
    database_path: &Path,
    root: &RootIdentity,
    owner_token: &str,
    assignment: &WorkerAssignment,
) -> DatabaseResult<Value> {
    let rows = open_root(database, root)?;
    let workflow = rows.control.workflow;
    check_assignment_mode(assignment, workflow)?;
    let draft = AssignmentDraft {
        assignment,
        visual_evidence: rows.context["configuration"]["visualEvidence"]
            .as_str()
            .unwrap_or("required")
            .to_owned(),
        run_project_tests: rows.context["configuration"]["runProjectTests"]
            .as_bool()
            .unwrap_or(true),
    };
    let verification = assignment.purpose == WorkerAssignmentPurpose::Verification;
    if workflow == Workflow::Standard && !verification {
        let workflow_input = draft.input(None, Value::Null, Value::Null);
        return launch_worker(
            database,
            root,
            assignment,
            &draft.text(None, None)?,
            Some(&workflow_input),
        );
    }
    recheck(database, root, owner_token)?;
    let observed = current_range(database_path, &root.task_id).await?;
    if verification {
        require_committed(&observed)?;
    }
    let range = observed.range;
    if workflow == Workflow::Standard {
        let workflow_input = draft.input(Some(&range), Value::Null, Value::Null);
        return launch_worker(
            database,
            root,
            assignment,
            &draft.text(Some(&range), None)?,
            Some(&workflow_input),
        );
    }
    let rows = root_session_store::root_observation_rows(database, &root.task_id)?;
    check_plan_approval(&rows, workflow, assignment)?;
    let candidate_reports = candidate_plan_reports(&rows, workflow, assignment, &range)?;
    let (advisor_report, advisor_reference) = advisor_references(&rows, workflow, assignment)?;
    let text = draft.text(
        Some(&range),
        advisor_report.as_deref().map(|text| ("Rater", text)),
    )?;
    let workflow_input = draft.input(Some(&range), advisor_reference, candidate_reports);
    launch_worker(database, root, assignment, &text, Some(&workflow_input))
}

const ADVISOR_NEXT: &str = "End this Coordinator turn now. Suplex will send the Advisor's native report as a new turn on this same session. Do not poll or wait inside this turn.";

/// Observe the committed live range for an Advisor request and pin its evidence.
async fn advisor_source(
    database: &mut SuplexDatabase,
    database_path: &Path,
    artifact_root: &Path,
    root: &RootIdentity,
    owner_token: &str,
    dirty: &'static str,
) -> DatabaseResult<(
    ObservedRange,
    RootObservationRows,
    advisor_evidence::AdvisorEvidence,
)> {
    let rows = open_root(database, root)?;
    if rows.control.worktree.is_none() {
        return Err(invalid("The task has no worktree"));
    }
    recheck(database, root, owner_token)?;
    let observed = current_range(database_path, &root.task_id).await?;
    if !observed.clean {
        return Err(delivery_failure("worktree_dirty", dirty));
    }
    let checks = DeliveryOperations::new(database_path, artifact_root)
        .checks_observation(&root.task_id)
        .await?;
    let rows = root_session_store::root_observation_rows(database, &root.task_id)?;
    let evidence = advisor_evidence::prepare_advisor_evidence(
        database,
        database_path,
        artifact_root,
        &rows,
        &observed.range,
        checks.as_ref(),
    )?;
    Ok((observed, rows, evidence))
}

/// Effective profile for an Advisor role, matching `root_session_store::delegate_profile`:
/// explicit per-role profile first, falling back to `root_profile`.
fn advisor_profile<'a>(rows: &'a RootObservationRows, role: &str) -> &'a TaskProfile {
    AdvisorRole::parse(role)
        .and_then(|advisor| rows.control.advisor_profiles.get(&advisor))
        .unwrap_or(&rows.control.root_profile)
}

#[derive(Default)]
struct AdvisorPromptContext<'a> {
    brief: Option<&'a str>,
    prior_findings: Option<&'a [String]>,
    repair_evidence: Option<&'a [String]>,
    review_round: Option<u32>,
    prior_ratings: Option<&'a [i64]>,
}

fn advisor_prompt(
    rows: &RootObservationRows,
    role: &str,
    observed: &ObservedRange,
    evidence: &advisor_evidence::AdvisorEvidence,
    context: AdvisorPromptContext<'_>,
) -> String {
    let intent = &rows.control.delivery_intent;
    let configuration = &rows.context["configuration"];
    let profile = advisor_profile(rows, role);
    root_prompts::compose_advisor_assignment(&root_prompts::AdvisorAssignment {
        role,
        target_model: Some(&profile.model),
        objective: &rows.control.objective,
        configuration,
        visual_evidence: configuration["visualEvidence"]
            .as_str()
            .unwrap_or("required"),
        repository: &intent.repository,
        head_branch: &intent.head_branch,
        base_branch: &observed.base_branch,
        pull_request_number: intent.pull_request_number,
        range: &observed.range,
        evidence_directory: &evidence.evidence.directory.to_string_lossy(),
        attachments: &evidence.evidence.attachments,
        brief: context.brief,
        prior_findings: context.prior_findings,
        repair_evidence: context.repair_evidence,
        review_round: context.review_round,
        prior_ratings: context.prior_ratings,
    })
}

fn advisor_input(
    rows: &RootObservationRows,
    role: &str,
    observed: &ObservedRange,
    evidence: &advisor_evidence::AdvisorEvidence,
    pair_id: Option<&str>,
) -> Value {
    let mut input = json!({"kind":"advisor","role":role,"range":observed.range,
        "evidenceDirectory":evidence.evidence.directory.to_string_lossy(),"evidenceSha256":evidence.evidence.sha256,
        "verificationTurnIds":evidence.worker_turn_ids});
    if let Some(pair_id) = pair_id {
        input["plannerPairId"] = json!(pair_id);
    }
    let profile = advisor_profile(rows, role);
    if let Some(calibration) = root_prompts::advisor_prompt_calibration(role, Some(&profile.model))
    {
        input["promptCalibration"] = json!(calibration.key);
    }
    input
}

/// TypeScript `delegateAdvisor`: Suplex composes the Advisor input from the
/// committed live range, pinned evidence, and the latest same-role review.
pub async fn delegate_advisor(
    database: &mut SuplexDatabase,
    database_path: &Path,
    artifact_root: &Path,
    root: &RootIdentity,
    owner_token: &str,
    advisor: AdvisorRole,
    brief: Option<&str>,
) -> DatabaseResult<Value> {
    let rows = open_root(database, root)?;
    let definition = rows.control.workflow.definition();
    let role = advisor.as_str();
    let label = advisor_label(role);
    if !definition.advisor_roles.contains(&role) {
        return Err(CoordinationError::refused(format!(
            "The {} workflow has no {label} Advisor.",
            definition.name
        ))
        .into());
    }
    if brief.is_some() && advisor != AdvisorRole::Reviewer {
        return Err(CoordinationError::refused(format!(
            "Suplex composes the {label} input; a brief is accepted only for Reviewer."
        ))
        .into());
    }
    if advisor == AdvisorRole::Reviewer && brief.is_none() {
        return Err(invalid(
            "Reviewer requires a brief with your plan and acceptance criteria.",
        ));
    }
    let (observed, rows, evidence) = advisor_source(database, database_path, artifact_root, root, owner_token, "The worktree has uncommitted changes. Commit or discard them before requesting an Advisor; Advisors review committed source only.").await?;
    let previous = (advisor == AdvisorRole::Rater)
        .then(|| latest_review(&rows.control.workflow_state.reviews, AdvisorRole::Rater))
        .flatten();
    let prior_findings = previous
        .and_then(|previous| previous.result.as_ref()?["blockingFindings"].as_array())
        .map(|findings| {
            findings
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        });
    let repair_evidence = previous.map(|previous| {
        let index = rows
            .turns
            .iter()
            .position(|turn| turn.id == previous.turn_id);
        advisor_evidence::completed_worker_turns(&rows)
            .into_iter()
            .filter(|(turn, _)| {
                let position = rows
                    .turns
                    .iter()
                    .position(|candidate| candidate.id == turn.id);
                index.is_none_or(|index| position.is_some_and(|position| position > index))
            })
            .map(|(turn, parsed)| {
                format!(
                    "Turn {}: {}",
                    turn.id,
                    parsed["text"].as_str().unwrap_or("(no text)")
                )
            })
            .collect::<Vec<_>>()
    });
    let prior_ratings = (advisor == AdvisorRole::Rater)
        .then(|| super::workflows::prior_rater_ratings(&rows.control.workflow_state));
    let review_round = (advisor == AdvisorRole::Rater).then(|| {
        (super::workflows::completed_rater_rounds(&rows.control.workflow_state) + 1) as u32
    });
    let prompt = advisor_prompt(
        &rows,
        role,
        &observed,
        &evidence,
        AdvisorPromptContext {
            brief,
            prior_findings: prior_findings.as_deref(),
            repair_evidence: repair_evidence.as_deref(),
            review_round,
            prior_ratings: prior_ratings.as_deref(),
        },
    );
    let input = advisor_input(&rows, role, &observed, &evidence, None);
    let current_root = root_session_store::current_root(database, &root.task_id)?
        .ok_or_else(|| invalid(root_session_store::ROOT_IDENTITY_MISMATCH_MESSAGE))?;
    let advisor = root_session_store::launch_advisor(
        database,
        &current_root,
        role,
        &prompt,
        &input,
        chrono::Utc::now(),
    )?;
    Ok(
        json!({"advisor":advisor,"evidenceDirectory":evidence.evidence.directory,"next":ADVISOR_NEXT}),
    )
}

/// TypeScript `delegatePlanners`: Plan A and Plan B are reserved together on
/// the same pinned input. The task host dispatches both.
pub async fn delegate_planners(
    database: &mut SuplexDatabase,
    database_path: &Path,
    artifact_root: &Path,
    root: &RootIdentity,
    owner_token: &str,
) -> DatabaseResult<Value> {
    let rows = open_root(database, root)?;
    if rows.control.workflow != Workflow::CompetingPlans {
        return Err(invalid(
            "delegate_planners is legal only for Combined planning.",
        ));
    }
    let (observed, rows, evidence) = advisor_source(database, database_path, artifact_root, root, owner_token, "The worktree has uncommitted changes. Commit or discard them before requesting planners; planners inspect committed source only.").await?;
    let pair_id = uuid::Uuid::new_v4().to_string();
    let prompt = advisor_prompt(
        &rows,
        "planner_a",
        &observed,
        &evidence,
        AdvisorPromptContext::default(),
    );
    let prompt_b = advisor_prompt(
        &rows,
        "planner_b",
        &observed,
        &evidence,
        AdvisorPromptContext::default(),
    );
    let input_a = advisor_input(&rows, "planner_a", &observed, &evidence, Some(&pair_id));
    let input_b = advisor_input(&rows, "planner_b", &observed, &evidence, Some(&pair_id));
    let current_root = root_session_store::current_root(database, &root.task_id)?
        .ok_or_else(|| invalid(root_session_store::ROOT_IDENTITY_MISMATCH_MESSAGE))?;
    let planners = root_session_store::launch_planner_pair(
        database,
        &current_root,
        &pair_id,
        [(&prompt, &input_a), (&prompt_b, &input_b)],
        chrono::Utc::now(),
    )?;
    Ok(
        json!({"planners":planners,"evidenceDirectory":evidence.evidence.directory,"next":"End this Coordinator turn now. Suplex will send one combined planning result after both Plan A and Plan B have terminal reports. Do not poll or wait inside this turn."}),
    )
}

/// TypeScript `completeLocal` outside Standard: the committed live range must
/// satisfy the workflow policy at one final completion boundary.
pub async fn complete_workflow_local_work(
    database_path: &Path,
    root: &RootIdentity,
    owner_token: &str,
    expected_head: Option<&str>,
) -> DatabaseResult<Value> {
    use crate::delivery::operations::{self, WorkflowCompletion};
    let mut database = SuplexDatabase::open(database_path, OpenMode::ReadWrite)?;
    let control = open_root(&database, root)?.control;
    let path = operations::standard_local_worktree_path(&control)?.to_owned();
    let local = worktree::observe_local_revision(Path::new(&path))?;
    operations::check_standard_local_completion(&control, expected_head, &local)?;
    let range = current_range(database_path, &root.task_id).await?.range;
    // TypeScript `commitCompletion`: one last local observation after every await.
    let local = worktree::observe_local_revision(Path::new(&path)).map_err(|error| {
        CoordinationError::refused(format!("The local source could not be observed: {error}"))
    })?;
    let current = root_session_store::root_observation_rows(&database, &root.task_id)?.control;
    if current.status == TaskStatus::Active {
        let mut projected = current
            .worktree
            .ok_or_else(|| CoordinationError::refused("Invalid task worktree"))?;
        projected.branch = local.branch.clone();
        projected.head_sha = local.head_sha.clone();
        projected.dirty = !local.clean;
        root_session_store::set_worktree(
            &mut database,
            &root.task_id,
            &projected,
            chrono::Utc::now(),
        )?;
    }
    let decision = operations::complete_workflow_delivery(
        &mut database,
        &root.task_id,
        &range,
        &local,
        None,
        false,
        |database| recheck(database, root, owner_token),
    )?;
    match decision {
        WorkflowCompletion::Completed | WorkflowCompletion::Already => {
            Ok(json!({"kind":"local_work_completed","headSha":range.head_sha}))
        }
        WorkflowCompletion::Cancelled => {
            recheck(&database, root, owner_token)?;
            Err(invalid(
                "The task was cancelled; Suplex recorded no workflow completion.",
            ))
        }
        WorkflowCompletion::Declined { reason, .. } => {
            Err(CoordinationError::refused(reason).into())
        }
    }
}

/// TypeScript `requestDelivery` for `inspect_delivery_diff` outside Standard:
/// the reviewed range also gets a pinned evidence directory.
pub async fn inspect_workflow_delivery_diff(
    database: &mut SuplexDatabase,
    database_path: &Path,
    artifact_root: &Path,
    root: &RootIdentity,
    owner_token: &str,
) -> DatabaseResult<Value> {
    let mut result = DeliveryOperations::new(database_path, artifact_root)
        .execute(
            root,
            Some(owner_token),
            &crate::delivery::operations::DeliveryRequest {
                operation: crate::delivery::DeliveryOperation::InspectDeliveryDiff,
                expected_head: None,
                review: None,
                pull_request_title: None,
                pull_request_body: None,
            },
        )
        .await?;
    let rows = open_root(database, root)?;
    let range = ReviewRange::from_value(&json!({
        "baseSha": result["baseSha"], "headSha": result["headSha"], "files": result["files"],
        "commits": result["commits"], "patchDigest": result["patchDigest"],
    }))
    .ok_or_else(|| invalid("The delivery range observation is invalid"))?;
    let worktree = rows
        .control
        .worktree_path()
        .ok_or_else(|| invalid("The task has no worktree"))?;
    let evidence = crate::coordination::workflow_evidence::write_task_evidence(
        &crate::coordination::workflow_evidence::task_evidence_root(database_path),
        &root.task_id,
        Path::new(worktree),
        &range,
        vec![],
        &json!({"note":"Coordinator inspection; Worker evidence is attached to Advisor requests."}),
    )?;
    result["evidenceDirectory"] = json!(evidence.directory);
    Ok(result)
}

pub fn replace_worker(
    database: &mut SuplexDatabase,
    root: &RootIdentity,
    owner_token: &str,
    request: &TaskWorkerReplacementBody,
) -> DatabaseResult<Value> {
    database.transaction(true, |database| {
        root_session_store::assert_current_root(
            database,
            &root.task_id,
            &root.session_id,
            root.generation,
        )?;
        root_session_store::assert_tool_owner(database, &root.task_id, owner_token)?;
        let worker = root_session_store::replace_worker(
            database,
            &root.task_id,
            request,
            chrono::Utc::now(),
        )?;
        let rows = root_session_store::root_observation_rows(database, &root.task_id)?;
        Ok(json!({
            "acceptedAssignment": accepted_assignment(&rows.turns, &worker),
            "worker": worker,
            "next": REPLACED_NEXT,
        }))
    })
}

/// TypeScript `askHuman` checks no tool owner.
pub fn ask_human(
    database: &mut SuplexDatabase,
    root: &RootIdentity,
    question: &str,
    options: &Value,
) -> DatabaseResult<Value> {
    root_session_store::assert_current_root(
        database,
        &root.task_id,
        &root.session_id,
        root.generation,
    )?;
    if !root_session_store::ask_human_for_root(
        database,
        &root.task_id,
        &root.session_id,
        root.generation,
        question,
        options,
        chrono::Utc::now(),
    )? {
        return Err(invalid("The current Root could not ask this task question"));
    }
    Ok(serde_json::to_value(
        root_session_store::root_observation_rows(database, &root.task_id)?.control,
    )?)
}

/// The user chose to stop: the Coordinator cancels its own task, so no idle
/// wake follows. Git, GitHub, and the worktree stay as they are.
pub fn stop_task(database: &mut SuplexDatabase, root: &RootIdentity) -> DatabaseResult<Value> {
    root_session_store::assert_current_root(
        database,
        &root.task_id,
        &root.session_id,
        root.generation,
    )?;
    crate::tasks::commands::cancel_task_for_coordinator(
        database,
        &root.task_id,
        chrono::Utc::now(),
    )?;
    Ok(
        json!({"status":"cancelled","next":"End this Coordinator turn now. Suplex stops this session."}),
    )
}

const PLAN_APPROVAL_NEXT: &str = "End this Coordinator turn now. Suplex sends the user's answer as a new turn on this same session. Do not delegate Worker before the user approves the plan.";

/// Approve then build: record the plan and wait for the user to approve it.
pub fn request_plan_approval(
    database: &mut SuplexDatabase,
    root: &RootIdentity,
    plan: &str,
) -> DatabaseResult<Value> {
    let rows = open_root(database, root)?;
    if rows.control.workflow != Workflow::ApproveThenBuild {
        return Err(invalid(
            "request_plan_approval is legal only for Approve then build.",
        ));
    }
    if !root_session_store::request_plan_approval_for_root(
        database,
        &root.task_id,
        &root.session_id,
        root.generation,
        plan,
        chrono::Utc::now(),
    )? {
        return Err(invalid("The current Root could not ask for plan approval"));
    }
    Ok(json!({"status":"waiting_human","next":PLAN_APPROVAL_NEXT}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        identity::auth,
        tasks::repository::{self, PreparedTask, TaskCreator},
    };
    use chrono::Utc;
    use std::fs;

    #[tokio::test]
    async fn absent_worktree_evidence_does_not_remove_task_context() {
        let mut control = TaskControlRow::fixture();
        control.workflow_state.tool_owner = Some(super::super::workflows::ToolOwner {
            token: "private".into(),
            pid: 1,
            process_start_time: "start".into(),
        });
        let rows = RootObservationRows {
            company_id: "company_fixture".into(),
            control,
            context: json!({"configuration":{"visualEvidence":"off"},"images":[]}),
            dependencies: vec![],
            root: None,
            worker: None,
            workers: vec![],
            sessions: vec![],
            turns: vec![],
        };
        let pull_request =
            crate::delivery::operations::observe_for_root(Path::new(""), &rows.control)
                .await
                .unwrap()
                .0;
        assert_eq!(pull_request, Value::Null);
        let result = assemble_observation(
            rows,
            json!({"state":"unknown","error":"missing worktree"}),
            pull_request,
        )
        .unwrap();
        assert_eq!(result["pullRequest"], Value::Null);
        assert_eq!(result["worktree"]["state"], "unknown");
        assert!(
            result["control"]["workflowState"]
                .get("toolOwner")
                .is_none()
        );
        assert_eq!(result["context"]["configuration"]["visualEvidence"], "off");
    }

    /// A Standard task with its current Root in a fresh database.
    fn standard_task(
        label: &str,
    ) -> (
        std::path::PathBuf,
        SuplexDatabase,
        crate::tasks::repository::TaskRecord,
        SessionRow,
    ) {
        let directory =
            std::env::temp_dir().join(format!("suplex-{label}-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&directory).unwrap();
        let database_path = directory.join("suplex.sqlite");
        let mut database = SuplexDatabase::open(&database_path, OpenMode::Migrate).unwrap();
        let now = Utc::now();
        let user = auth::development_sign_in(&mut database, now).unwrap().user;
        let stamp = now.to_rfc3339();
        database.connection().execute("INSERT INTO suplex_companies (id,name,status,created_at) VALUES ('company_evidence','Evidence','active',?1)", [&stamp]).unwrap();
        database.connection().execute("INSERT INTO suplex_projects (id,company_id,name,repository_path,worktree_root,repository_identity,base_branch,setup_command,verification_command,root_profile_id,worker_profile_id,created_at,updated_at) VALUES ('project_evidence','company_evidence','Evidence','/tmp/repo','/tmp/worktrees',NULL,'main','','','profile_root','profile_worker',?1,?1)", [&stamp]).unwrap();
        let task = repository::create(&mut database, &PreparedTask {
            id: repository::new_task_id(), company_id: "company_evidence".into(), project_id: "project_evidence".into(),
            title: "Inspect the test result".into(), description: "Review Worker evidence".into(),
            configuration: json!({"branch":"task-evidence","baseBranch":"main"}),
            idempotency_key: "evidence-1".into(), request_hash: "evidence-hash".into(),
            creator: TaskCreator::User(user.id), delivery_target: "local_worktree".into(),
            delivery_intent: serde_json::from_value(json!({"repository":"owner/repo","headBranch":"task-evidence","baseBranch":"main","baselineSha":"head","pullRequestNumber":null})).unwrap(),
            root_profile: serde_json::from_value(json!({"profileId":"profile_root","provider":"codex","model":"gpt-6-sol","reasoningLevel":"medium","serviceTier":"default"})).unwrap(),
            worker_profile: serde_json::from_value(json!({"profileId":"profile_worker","provider":"codex","model":"gpt-6-sol","reasoningLevel":"medium","serviceTier":"default"})).unwrap(),
            advisor_profiles: serde_json::from_value(json!({})).unwrap(), issue: None, start_queued: true,
            copied_from_task_id: None, depends_on: vec![], pull_request_dependencies: vec![], workflow: crate::coordination::workflows::Workflow::Standard,
        }, now).unwrap().task;
        let root = root_session_store::reserve_root(&mut database, &task.id, now).unwrap();
        (database_path, database, task, root)
    }

    #[tokio::test]
    async fn worker_evidence_reads_only_the_admitted_native_turn() {
        let (database_path, mut database, task, root) = standard_task("worker-evidence");
        let directory = database_path.parent().unwrap().to_owned();
        let now = Utc::now();
        let worker = root_session_store::launch_standard_worker(
            &mut database,
            &root,
            "Inspect",
            "Run test",
            None,
            now,
        )
        .unwrap();
        let turn = root_session_store::root_observation_rows(&database, &task.id)
            .unwrap()
            .turns
            .into_iter()
            .find(|value| value.session_id == worker.id)
            .unwrap();
        let turn_id = turn.id.as_str().to_owned();
        let native_directory = crate::runtimes::task_harness::task_session_runtime_directory(
            &database_path,
            worker.id.as_str(),
        )
        .unwrap();
        fs::create_dir_all(&native_directory).unwrap();
        fs::write(native_directory.join(format!("turn-{turn_id}.jsonl")), concat!(
            "{\"type\":\"item.started\",\"item\":{\"id\":\"item_0\",\"type\":\"command_execution\",\"command\":\"pnpm test\",\"status\":\"in_progress\"}}\n",
            "{\"type\":\"item.completed\",\"item\":{\"id\":\"item_0\",\"type\":\"command_execution\",\"command\":\"pnpm test\",\"aggregated_output\":\"2 passed\",\"exit_code\":0,\"status\":\"completed\"}}\n",
        )).unwrap();
        let identity = RootIdentity {
            task_id: task.id,
            session_id: root.id,
            generation: root.generation,
        };
        let request = WorkerEvidenceRequest {
            turn_id: turn_id.clone(),
            query: EvidenceQuery {
                tool_id: Some("item_0".into()),
                field: None,
                position: None,
                cursor: None,
                max_characters: 1000,
            },
        };
        let result = read_worker_evidence(&mut database, &database_path, &identity, &request)
            .await
            .unwrap();
        assert_eq!(result["turnId"], turn_id);
        assert_eq!(result["tool"]["status"], "completed");
        assert_eq!(result["evidence"]["text"], "2 passed");
        assert_eq!(result["limitation"], Value::Null);
        assert!(
            read_worker_evidence(
                &mut database,
                &database_path,
                &RootIdentity {
                    generation: identity.generation + 1,
                    ..identity.clone()
                },
                &request
            )
            .await
            .is_err()
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn standard_implementation_stores_its_unpinned_assignment() {
        let (database_path, mut database, task, root) = standard_task("standard-delegation");
        let identity = RootIdentity {
            task_id: task.id.clone(),
            session_id: root.id,
            generation: root.generation,
        };
        let assignment = WorkerAssignment {
            plan: Some("Add the field".into()),
            acceptance_criteria: vec!["The field shows".into()],
            instruction: "Build it".into(),
            mode: WorkerAssignmentMode::Planned,
            purpose: WorkerAssignmentPurpose::Implementation,
            advisor_turn_id: None,
            advisor_session_id: None,
            candidate_turn_ids: None,
            candidate_session_ids: None,
        };
        let result = delegate_worker(
            &mut database,
            &database_path,
            &identity,
            "unused",
            &assignment,
        )
        .await
        .unwrap();
        let input = &result["acceptedAssignment"]["input"];
        assert_eq!(result["acceptedAssignment"]["kind"], "workflow_input");
        assert_eq!(input["kind"], "worker");
        assert_eq!(input["range"], Value::Null);
        assert_eq!(input["plan"], "Add the field");
        assert_eq!(input["acceptanceCriteria"], json!(["The field shows"]));
        fs::remove_dir_all(database_path.parent().unwrap()).unwrap();
    }

    #[test]
    fn advisor_prompt_and_input_resolve_model_calibration_from_effective_profile() {
        let (_database_path, database, task, _root) = standard_task("advisor-calibration");
        let mut rows = root_session_store::root_observation_rows(&database, &task.id).unwrap();
        let observed = ObservedRange {
            base_branch: "main".into(),
            clean: true,
            range: ReviewRange {
                base_sha: "a".repeat(40),
                head_sha: "b".repeat(40),
                files: vec!["src/lib.rs".into()],
                commits: vec!["b".repeat(40)],
                patch_digest: None,
            },
        };
        let evidence = advisor_evidence::AdvisorEvidence {
            evidence: crate::coordination::workflow_evidence::WrittenEvidence {
                directory: std::path::PathBuf::from("/tmp/evidence"),
                sha256: "deadbeef".into(),
                attachments: vec![],
            },
            worker_turn_ids: vec![],
        };
        let astra_profile = TaskProfile {
            profile_id: "profile_astra".into(),
            provider: crate::tasks::control::HarnessKind::Codex,
            model: "gpt-6.3-astra".into(),
            reasoning_level: crate::tasks::control::ReasoningLevel::High,
            service_tier: crate::tasks::control::ServiceTier::Default,
            provider_instance_id: None,
            instance_home_directory: None,
            account_mode: None,
            account_bound: None,
        };
        let fable_profile = TaskProfile {
            profile_id: "profile_fable".into(),
            provider: crate::tasks::control::HarnessKind::ClaudeCode,
            model: "claude-fable-5-2".into(),
            reasoning_level: crate::tasks::control::ReasoningLevel::Low,
            service_tier: crate::tasks::control::ServiceTier::Default,
            provider_instance_id: None,
            instance_home_directory: None,
            account_mode: None,
            account_bound: None,
        };

        // Explicit Fable rater gets zero calibration and omits promptCalibration.
        rows.control.root_profile = astra_profile.clone();
        rows.control
            .advisor_profiles
            .insert(AdvisorRole::Rater, fable_profile.clone());
        let fable_prompt = advisor_prompt(
            &rows,
            "rater",
            &observed,
            &evidence,
            AdvisorPromptContext::default(),
        );
        let fable_input = advisor_input(&rows, "rater", &observed, &evidence, None);
        assert!(!fable_prompt.contains("Model calibration"));
        assert!(fable_input.get("promptCalibration").is_none());

        // Explicit Astra rater gets calibration and records promptCalibration.
        rows.control
            .advisor_profiles
            .insert(AdvisorRole::Rater, astra_profile.clone());
        let astra_prompt = advisor_prompt(
            &rows,
            "rater",
            &observed,
            &evidence,
            AdvisorPromptContext::default(),
        );
        let astra_input = advisor_input(&rows, "rater", &observed, &evidence, None);
        assert!(astra_prompt.contains("Model calibration"));
        assert_eq!(astra_input["promptCalibration"], "astra-review-v1");

        // When advisor_profiles omits Reviewer, fallback to root_profile (Astra) applies calibration.
        rows.control.advisor_profiles.clear();
        let fallback_prompt = advisor_prompt(
            &rows,
            "reviewer",
            &observed,
            &evidence,
            AdvisorPromptContext {
                brief: Some("Plan"),
                ..AdvisorPromptContext::default()
            },
        );
        let fallback_input = advisor_input(&rows, "reviewer", &observed, &evidence, None);
        assert!(fallback_prompt.contains("Model calibration"));
        assert_eq!(fallback_input["promptCalibration"], "astra-review-v1");

        // Planner roles never receive review calibration even when resolved to Astra.
        let planner_prompt = advisor_prompt(
            &rows,
            "planner_a",
            &observed,
            &evidence,
            AdvisorPromptContext::default(),
        );
        let planner_input = advisor_input(&rows, "planner_a", &observed, &evidence, Some("pair-1"));
        assert!(!planner_prompt.contains("Model calibration"));
        assert!(planner_input.get("promptCalibration").is_none());

        fs::remove_dir_all(_database_path.parent().unwrap()).unwrap();
    }

    fn rater_rows_fixture() -> RootObservationRows {
        use super::super::workflows::ReviewRecord;
        let range = ReviewRange {
            base_sha: "a".repeat(40),
            head_sha: "b".repeat(40),
            files: vec!["src/lib.rs".into()],
            commits: vec!["b".repeat(40)],
            patch_digest: None,
        };
        let mut control = TaskControlRow::fixture();
        control.workflow = Workflow::RefinePullRequest;
        control.workflow_state.reviews = vec![
            ReviewRecord {
                session_id: "session_rater_old".into(),
                turn_id: "turn_rater_old".into(),
                role: AdvisorRole::Rater,
                range: range.clone(),
                result: Some(
                    json!({"role":"rater","rating":6,"blockingFindings":["old"],"verification":"passed"}),
                ),
                invalid_reason: None,
                recorded_at: "2026-09-25T11:00:00.000Z".into(),
            },
            ReviewRecord {
                session_id: "session_rater_latest".into(),
                turn_id: "turn_rater_latest".into(),
                role: AdvisorRole::Rater,
                range,
                result: Some(
                    json!({"role":"rater","rating":7,"blockingFindings":["fix bug"],"verification":"passed"}),
                ),
                invalid_reason: None,
                recorded_at: "2026-09-25T12:00:00.000Z".into(),
            },
        ];
        let mut old_session = SessionRow::fixture("session_rater_old", SessionKind::Worker);
        old_session.advisor_role = Some(AdvisorRole::Rater);
        old_session.native_session_id = Some("claude:native_old".into());
        let mut latest_session = SessionRow::fixture("session_rater_latest", SessionKind::Worker);
        latest_session.advisor_role = Some(AdvisorRole::Rater);
        latest_session.native_session_id = Some("claude:native_latest".into());

        let task_id = control.task_id.clone();
        let completed_turn = |id: &str, session_id: &str, receipt: &str, text: &str| TurnRow {
            id: id.into(),
            task_id: task_id.clone(),
            session_id: session_id.into(),
            generation: 1,
            assignment_hash: None,
            prompt_hash: "hash".into(),
            prompt_text: "rate".into(),
            status: TurnStatus::Completed,
            prompted_at: None,
            completed_at: None,
            result_receipt_id: Some(receipt.into()),
            terminal_observation: Some(json!({"state":"completed","text":text}).to_string()),
            native_turn_id: None,
            dispatch_attempt: None,
            workflow_input: None,
        };

        RootObservationRows {
            company_id: "company_fixture".into(),
            control,
            context: json!({"configuration":{"visualEvidence":"off"},"images":[]}),
            dependencies: vec![],
            root: None,
            worker: None,
            workers: vec![],
            sessions: vec![old_session, latest_session],
            turns: vec![
                completed_turn(
                    "turn_rater_old",
                    "session_rater_old",
                    "claude:native_old:turn_rater_old:completed",
                    "Old rater report",
                ),
                completed_turn(
                    "turn_rater_latest",
                    "session_rater_latest",
                    "receipt_custom_latest",
                    "Latest rater report",
                ),
            ],
        }
    }

    fn repair_assignment(
        advisor_turn_id: Option<&str>,
        advisor_session_id: Option<&str>,
    ) -> WorkerAssignment {
        WorkerAssignment {
            plan: Some("Fix the findings".into()),
            acceptance_criteria: vec!["Findings resolved".into()],
            instruction: "Repair the reported issue".into(),
            mode: WorkerAssignmentMode::Planned,
            purpose: WorkerAssignmentPurpose::Implementation,
            advisor_turn_id: advisor_turn_id.map(str::to_owned),
            advisor_session_id: advisor_session_id.map(str::to_owned),
            candidate_turn_ids: None,
            candidate_session_ids: None,
        }
    }

    #[test]
    fn rater_reference_normalizes_valid_forms_and_auto_resolves_when_omitted() {
        let rows = rater_rows_fixture();
        let expected_ref = json!({
            "sessionId": "session_rater_latest",
            "turnId": "turn_rater_latest",
        });

        for (turn_id, session_id) in [
            (None, None),
            (Some("turn_rater_latest"), None),
            (Some("  turn_rater_latest  "), None),
            (Some("session_rater_latest"), None),
            (None, Some("session_rater_latest")),
            (Some("claude:native_latest"), None),
            (None, Some("claude:native_latest")),
            (Some("receipt_custom_latest"), None),
            (Some("session_rater_latest:turn_rater_latest"), None),
            (
                Some("session_rater_latest:turn_rater_latest:completed"),
                None,
            ),
            (Some("claude:native_latest:turn_rater_latest"), None),
            (
                Some("claude:native_latest:turn_rater_latest:completed"),
                None,
            ),
            (Some("turn_rater_latest"), Some("claude:native_latest")),
            (
                Some("claude:native_latest:turn_rater_latest:completed"),
                Some("session_rater_latest"),
            ),
        ] {
            let assignment = repair_assignment(turn_id, session_id);
            let (text, reference) = rater_reference(&rows, &assignment).unwrap_or_else(|error| {
                panic!("expected ({turn_id:?}, {session_id:?}) to match: {error}")
            });
            assert_eq!(text, "Latest rater report");
            assert_eq!(reference, expected_ref);
        }
    }

    #[test]
    fn rater_reference_rejects_missing_invalid_or_stale_references() {
        let rows = rater_rows_fixture();
        for (turn_id, session_id) in [
            (Some("turn_rater_old"), None),
            (Some("session_rater_old"), None),
            (None, Some("session_rater_old")),
            (Some("claude:native_old:turn_rater_old:completed"), None),
            (Some("session_rater_old:turn_rater_latest:completed"), None),
            (Some("claude:native_old:turn_rater_latest"), None),
            (Some("turn_rater_latest"), Some("session_rater_old")),
            (Some("unknown_id"), None),
            (Some("   "), None),
        ] {
            let assignment = repair_assignment(turn_id, session_id);
            let error = rater_reference(&rows, &assignment)
                .expect_err(&format!("expected ({turn_id:?}, {session_id:?}) to fail"))
                .to_string();
            assert!(
                error.contains("turn_rater_latest"),
                "error should include expected advisorTurnId: {error}"
            );
        }

        // No Rater report recorded at all.
        let mut no_reviews = rater_rows_fixture();
        no_reviews.control.workflow_state.reviews.clear();
        let error = rater_reference(&no_reviews, &repair_assignment(None, None))
            .unwrap_err()
            .to_string();
        assert!(error.contains("valid Rater report"), "{error}");

        // Latest Rater review is invalid (result: None), superseding an earlier valid review.
        let mut invalid_latest = rater_rows_fixture();
        let range = invalid_latest.control.workflow_state.reviews[0]
            .range
            .clone();
        invalid_latest
            .control
            .workflow_state
            .reviews
            .push(super::super::workflows::ReviewRecord {
                session_id: "session_rater_latest".into(),
                turn_id: "turn_rater_invalid".into(),
                role: AdvisorRole::Rater,
                range,
                result: None,
                invalid_reason: Some("malformed json".into()),
                recorded_at: "2026-09-25T13:00:00.000Z".into(),
            });
        for (turn_id, session_id) in [(None, None), (Some("turn_rater_latest"), None)] {
            let error = rater_reference(&invalid_latest, &repair_assignment(turn_id, session_id))
                .unwrap_err()
                .to_string();
            assert!(error.contains("valid Rater report"), "{error}");
        }
    }
}
