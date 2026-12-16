//! TypeScript `coordination/workflows.ts`: the built-in workflow catalog and
//! the pure delivery policy over Suplex-owned review records. Sessions, turns,
//! and review records use their persisted JSON shapes.

use regex::Regex;
use std::collections::BTreeMap;
use std::sync::OnceLock;
use ts_rs::TS;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::advisor_bridge::AdvisorRole;
use crate::http::contracts::task_reads::WorkerAssignmentMode;
use crate::http::contracts::task_reads::WorkerAssignmentPurpose;
use crate::profiles::provider_auth::ProviderAuthPrompt;
use crate::tasks::control::{SessionKind, SessionRow, TaskControlRow, TurnRow, TurnStatus};

pub const REPAIR_RATING_TARGET: i64 = 9;

pub struct WorkflowDefinition {
    pub id: &'static str,
    pub name: &'static str,
    pub advisor_roles: &'static [&'static str],
}

pub const WORKFLOWS: [WorkflowDefinition; 6] = [
    WorkflowDefinition {
        id: "standard",
        name: "Plan and build",
        advisor_roles: &[],
    },
    WorkflowDefinition {
        id: "direct_build",
        name: "Simple task",
        advisor_roles: &[],
    },
    WorkflowDefinition {
        id: "independent_review",
        name: "Double reviews",
        advisor_roles: &["reviewer"],
    },
    WorkflowDefinition {
        id: "competing_plans",
        name: "Double plans",
        advisor_roles: &["planner_a", "planner_b"],
    },
    WorkflowDefinition {
        id: "refine_pull_request",
        name: "Review and repair",
        advisor_roles: &["rater"],
    },
    WorkflowDefinition {
        id: "approve_then_build",
        name: "Approve then build",
        advisor_roles: &[],
    },
];

crate::shared::wire_enum! {
    /// TypeScript `WorkflowId`.
    pub enum Workflow {
        Standard = "standard",
        DirectBuild = "direct_build",
        IndependentReview = "independent_review",
        CompetingPlans = "competing_plans",
        RefinePullRequest = "refine_pull_request",
        ApproveThenBuild = "approve_then_build",
    }
}

impl Workflow {
    pub fn definition(self) -> &'static WorkflowDefinition {
        workflow_definition(self.as_str()).expect("every workflow is in the catalog")
    }
}

pub fn workflow_definition(workflow: &str) -> Option<&'static WorkflowDefinition> {
    WORKFLOWS
        .iter()
        .find(|definition| definition.id == workflow)
}

/// The Advisor roles of a workflow; an unknown workflow has none.
pub fn advisor_roles(workflow: &str) -> impl Iterator<Item = AdvisorRole> {
    workflow_definition(workflow)
        .map_or(&[][..], |definition| definition.advisor_roles)
        .iter()
        .map(|role| AdvisorRole::parse(role).expect("the catalog names Advisor roles"))
}

pub fn advisor_default_profile_id<'a>(
    role: AdvisorRole,
    coordinator: &'a str,
    alternate: &'a str,
) -> &'a str {
    match role {
        AdvisorRole::PlannerA => coordinator,
        AdvisorRole::PlannerB | AdvisorRole::Reviewer | AdvisorRole::Rater => alternate,
    }
}

pub fn advisor_label(role: &str) -> &'static str {
    match role {
        "reviewer" => "Reviewer",
        "planner_a" => "Plan A",
        "planner_b" => "Plan B",
        "rater" => "Rater",
        _ => "Advisor",
    }
}

/// One label helper for native titles, panes, API labels, and UI.
pub fn role_label(kind: &str, advisor_role: Option<&str>) -> &'static str {
    if kind == SessionKind::Root.as_str() {
        return "Coordinator";
    }
    advisor_role.map_or("Worker", advisor_label)
}

#[cfg(test)]
pub use crate::delivery::inspection::range_differences;
pub use crate::delivery::inspection::{ReviewRange, same_range};

impl ReviewRange {
    pub fn from_value(value: &Value) -> Option<Self> {
        serde_json::from_value(value.clone()).ok()
    }
}

/// TypeScript `WorkflowState`: the Suplex-owned review and delivery record of
/// one task. Fields after `tool_owner` are private bookkeeping that the public
/// state omits.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowState {
    pub version: u8,
    pub reviews: Vec<ReviewRecord>,
    pub accepted_delivery: Option<ReviewRange>,
    pub delivery_wait: Option<DeliveryWait>,
    pub completion: Option<Completion>,
    #[serde(default)]
    pub tool_owner: Option<ToolOwner>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow_up: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_history: Option<Vec<DeliveryHistoryEntry>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_selections: Option<BTreeMap<String, AgentSelection>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_root_selection_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_approval: Option<PlanApproval>,
    /// Provider sign-in failure metadata scoped to an open human question.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_auth: Option<StoredProviderAuth>,
    /// The user started the task before its prerequisites were delivered, so
    /// prerequisites no longer hold native dispatch. Plan limits still apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_start: Option<bool>,
    /// Internal review-and-repair trajectory bookkeeping for `refine_pull_request`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refine_loop: Option<RefineLoopState>,
}

/// Durable review-and-repair trajectory state for `refine_pull_request`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefineLoopState {
    #[serde(default)]
    pub rounds: Vec<RefineRoundRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_question_id: Option<String>,
    #[serde(default)]
    pub reset_after_round: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_guided_rounds: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted_override: Option<ReviewRange>,
}

/// One valid completed Rater round recorded for stagnation and oscillation detection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefineRoundRecord {
    pub round: u32,
    pub turn_id: String,
    pub head_sha: String,
    pub rating: i64,
    pub verification: String,
    pub blocking_findings: Vec<String>,
    pub finding_signatures: Vec<String>,
    pub recorded_at: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefineLoopBreakReason {
    ScorePlateau,
    Oscillation,
    RepeatedFindings,
    GuidedRoundExhausted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefineLoopDecision {
    Continue,
    Pause(RefineLoopBreakReason),
}

/// Provider sign-in pause bound to the open question id that raised it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredProviderAuth {
    pub question_id: String,
    #[serde(flatten)]
    pub prompt: ProviderAuthPrompt,
}

/// Approve then build: the plan the Coordinator last asked the user to
/// approve, and the plan the user last approved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct PlanApproval {
    pub proposed: String,
    pub question_id: String,
    pub approved: Option<String>,
}

impl Default for WorkflowState {
    fn default() -> Self {
        Self {
            version: 1,
            reviews: Vec::new(),
            accepted_delivery: None,
            delivery_wait: None,
            completion: None,
            tool_owner: None,
            follow_up: None,
            delivery_history: None,
            agent_selections: None,
            initial_root_selection_session_id: None,
            plan_approval: None,
            provider_auth: None,
            manual_start: None,
            refine_loop: None,
        }
    }
}

/// One Reviewer or Rater outcome, pinned to the range it assessed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ReviewRecord {
    pub session_id: String,
    pub turn_id: String,
    pub role: AdvisorRole,
    pub range: ReviewRange,
    #[ts(type = "unknown")]
    pub result: Option<Value>,
    pub invalid_reason: Option<String>,
    pub recorded_at: String,
}

crate::shared::wire_enum! {
    pub enum DeliveryWaitReason {
        Checks = "checks",
        Mergeability = "mergeability",
        MergeQueue = "merge_queue",
        Observation = "observation",
        Question = "question",
        Review = "review",
    }
}

crate::shared::wire_enum! {
    pub enum CompletionKind {
        Workflow = "workflow",
        ExternalMerge = "external_merge",
    }
}

/// TypeScript `DeliveryWait`: one persisted wait on GitHub delivery state.
/// A `question` wait holds the pull request state an open human question depends on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct DeliveryWait {
    pub head_sha: String,
    pub fingerprint: String,
    pub since: String,
    pub reason: DeliveryWaitReason,
}

/// TypeScript `WorkflowCompletion`: the recorded end of delivery.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct Completion {
    pub kind: CompletionKind,
    pub reviewed_head: Option<String>,
    pub pull_request_number: Option<u64>,
    pub observed_at: String,
}

/// The Root MCP bridge process that owns the task's delivery tools.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolOwner {
    pub token: String,
    pub pid: u32,
    pub process_start_time: String,
}

/// The delivery a follow-up replaced when a delivered task resumed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeliveryHistoryEntry {
    pub resumed_at: String,
    pub accepted_delivery: Option<ReviewRange>,
    pub completion: Option<Completion>,
}

/// TypeScript `AgentSelectionIntent`: a user's agent choice, kept so a retry
/// of the same choice is idempotent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSelection {
    pub role: String,
    pub expected_profile_id: String,
    pub expected_session_id: Option<String>,
    pub profile_id: String,
    pub direction: String,
    pub resume: bool,
    pub question_id: Option<String>,
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(12)]
}

fn verified_str(verification: &str) -> bool {
    matches!(verification, "passed" | "not_applicable" | "pending")
}

fn verified(verification: &Value) -> bool {
    verification.as_str().is_some_and(verified_str)
}

/// Normalize one blocking finding into a drift-resistant signature so line or
/// column shifts and trailing punctuation do not mask repeated findings.
pub fn normalize_finding_signature(finding: &str) -> String {
    static COLON_LINE_RE: OnceLock<Regex> = OnceLock::new();
    static LABELLED_LINE_RE: OnceLock<Regex> = OnceLock::new();
    static HASH_LINE_RE: OnceLock<Regex> = OnceLock::new();
    static WORD_LINE_RE: OnceLock<Regex> = OnceLock::new();

    let colon_line = COLON_LINE_RE
        .get_or_init(|| Regex::new(r":\d+(?:[:-]\d+)*").expect("valid line/column regex"));
    let labelled_line = LABELLED_LINE_RE
        .get_or_init(|| Regex::new(r":l\d+(?:[-–—]l?\d+)?\b").expect("valid :L regex"));
    let hash_line =
        HASH_LINE_RE.get_or_init(|| Regex::new(r"#l\d+(?:[-–—]l?\d+)?\b").expect("valid #L regex"));
    let word_line = WORD_LINE_RE.get_or_init(|| {
        Regex::new(
            r"\blines?\s+\d+(?:\s*[-–—]\s*\d+)?(?:\s*,?\s*col(?:umn)?s?\s+\d+(?:\s*[-–—]\s*\d+)?)?",
        )
        .expect("valid line-word regex")
    });

    let lowered = finding.trim().to_ascii_lowercase();
    let without_colon = colon_line.replace_all(&lowered, "");
    let without_labelled = labelled_line.replace_all(&without_colon, "");
    let without_hash = hash_line.replace_all(&without_labelled, "");
    let normalized_words = word_line.replace_all(&without_hash, "line");
    let collapsed = normalized_words
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    collapsed
        .trim_end_matches(['.', ',', ';', ':', '!', '?'])
        .trim()
        .to_owned()
}

pub fn finding_signatures(blocking_findings: &[String]) -> Vec<String> {
    let mut signatures = blocking_findings
        .iter()
        .map(|finding| normalize_finding_signature(finding))
        .filter(|signature| !signature.is_empty())
        .collect::<Vec<_>>();
    signatures.sort();
    signatures.dedup();
    signatures
}

pub fn round_passes(round: &RefineRoundRecord) -> bool {
    round.rating >= REPAIR_RATING_TARGET
        && round.blocking_findings.is_empty()
        && verified_str(&round.verification)
}

pub fn refine_round_from_review(record: &ReviewRecord, round: u32) -> Option<RefineRoundRecord> {
    if record.role != AdvisorRole::Rater {
        return None;
    }
    let result = record.result.as_ref()?;
    let rating = result["rating"].as_i64().unwrap_or(0);
    let verification = result["verification"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let blocking_findings = result["blockingFindings"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let finding_signatures = finding_signatures(&blocking_findings);
    Some(RefineRoundRecord {
        round,
        turn_id: record.turn_id.clone(),
        head_sha: record.range.head_sha.clone(),
        rating,
        verification,
        blocking_findings,
        finding_signatures,
        recorded_at: record.recorded_at.clone(),
    })
}

/// Hydrate durable loop trajectory from existing valid Rater reviews when an
/// in-flight task predates `refine_loop`.
pub fn hydrate_refine_loop(state: &WorkflowState) -> RefineLoopState {
    if let Some(existing) = &state.refine_loop {
        return existing.clone();
    }
    let mut rounds = Vec::new();
    for review in &state.reviews {
        let next_round = (rounds.len() + 1) as u32;
        if let Some(record) = refine_round_from_review(review, next_round) {
            rounds.push(record);
        }
    }
    RefineLoopState {
        rounds,
        ..RefineLoopState::default()
    }
}

/// Count valid completed Rater rounds for this task, hydrating from `reviews`
/// when `refine_loop` has not yet been persisted.
pub fn completed_rater_rounds(state: &WorkflowState) -> usize {
    match &state.refine_loop {
        Some(refine_loop) if !refine_loop.rounds.is_empty() => refine_loop.rounds.len(),
        _ => state
            .reviews
            .iter()
            .filter(|record| record.role == AdvisorRole::Rater && record.result.is_some())
            .count(),
    }
}

/// Prior valid Rater scores in chronological order.
pub fn prior_rater_ratings(state: &WorkflowState) -> Vec<i64> {
    match &state.refine_loop {
        Some(refine_loop) if !refine_loop.rounds.is_empty() => refine_loop
            .rounds
            .iter()
            .map(|round| round.rating)
            .collect(),
        _ => state
            .reviews
            .iter()
            .filter(|record| record.role == AdvisorRole::Rater)
            .filter_map(|record| record.result.as_ref())
            .map(|result| result["rating"].as_i64().unwrap_or(0))
            .collect(),
    }
}

/// Pure stagnation and oscillation detector over the active window of valid
/// `refine_pull_request` Rater rounds.
pub fn evaluate_refine_loop(state: &RefineLoopState) -> RefineLoopDecision {
    let start = state.reset_after_round.min(state.rounds.len());
    let window = &state.rounds[start..];
    let Some(latest) = window.last() else {
        return RefineLoopDecision::Continue;
    };
    if round_passes(latest) {
        return RefineLoopDecision::Continue;
    }
    if state.remaining_guided_rounds == Some(0) {
        return RefineLoopDecision::Pause(RefineLoopBreakReason::GuidedRoundExhausted);
    }
    if window.len() >= 3 {
        let a = &window[window.len() - 3];
        let b = &window[window.len() - 2];
        let c = &window[window.len() - 1];
        if b.rating <= a.rating && c.rating <= a.rating {
            return RefineLoopDecision::Pause(RefineLoopBreakReason::ScorePlateau);
        }
        if !c.finding_signatures.is_empty() {
            if c.finding_signatures == a.finding_signatures && c.rating <= a.rating {
                return RefineLoopDecision::Pause(RefineLoopBreakReason::Oscillation);
            }
            if a.finding_signatures == b.finding_signatures
                && b.finding_signatures == c.finding_signatures
            {
                return RefineLoopDecision::Pause(RefineLoopBreakReason::RepeatedFindings);
            }
        }
    }
    RefineLoopDecision::Continue
}

fn accepted_refine_override_applies(state: &WorkflowState, actual: &ReviewRange) -> bool {
    let Some(override_range) = state
        .refine_loop
        .as_ref()
        .and_then(|refine_loop| refine_loop.accepted_override.as_ref())
    else {
        return false;
    };
    if !same_range(override_range, actual) {
        return false;
    }
    latest_review(&state.reviews, AdvisorRole::Rater)
        .is_some_and(|latest| latest.result.is_some() && same_range(&latest.range, actual))
}

#[derive(Debug, Default, PartialEq)]
pub struct TurnOutcome {
    pub state: Option<String>,
    /// The stored `{ role, result, invalidReason }` Advisor outcome.
    pub advisor: Option<Value>,
    pub text: Option<String>,
}

/// TypeScript `turnOutcome`: any malformed field makes the whole outcome unknown.
pub fn turn_outcome(observation: Option<&str>) -> TurnOutcome {
    let Some(value) = observation.and_then(|raw| serde_json::from_str::<Value>(raw).ok()) else {
        return TurnOutcome::default();
    };
    let Some(fields) = value.as_object() else {
        return TurnOutcome::default();
    };
    let optional_text = |name: &str| match fields.get(name) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(()),
    };
    let (Ok(state), Ok(text)) = (optional_text("state"), optional_text("text")) else {
        return TurnOutcome::default();
    };
    let advisor = match fields.get("advisor") {
        None => None,
        Some(advisor) => {
            let valid = advisor["role"].as_str().is_some_and(|role| {
                ["reviewer", "planner_a", "planner_b", "rater"].contains(&role)
            }) && (advisor["result"].is_null() || advisor["result"].is_object())
                && advisor.get("result").is_some()
                && (advisor["invalidReason"].is_null() || advisor["invalidReason"].is_string())
                && advisor.get("invalidReason").is_some();
            if !valid {
                return TurnOutcome::default();
            }
            Some(advisor.clone())
        }
    };
    TurnOutcome {
        state,
        advisor,
        text,
    }
}

fn advisor_has_result(outcome: &TurnOutcome, role: &str) -> bool {
    outcome
        .advisor
        .as_ref()
        .is_some_and(|advisor| !advisor["result"].is_null() && advisor["role"] == role)
}

/// The latest Reviewer or Rater record of one role.
pub fn latest_review(reviews: &[ReviewRecord], role: AdvisorRole) -> Option<&ReviewRecord> {
    reviews.iter().rev().find(|record| record.role == role)
}

/// Whether `workflow` uses a Rater Advisor.
pub fn has_rater(workflow: Workflow) -> bool {
    review_role(workflow) == Some(AdvisorRole::Rater)
        || advisor_roles(workflow.as_str()).any(|role| role == AdvisorRole::Rater)
}

/// The latest valid Rater integer score (`1..=10`) for a workflow that uses a Rater.
pub fn latest_rater_rating(workflow: Workflow, reviews: &[ReviewRecord]) -> Option<u8> {
    if !has_rater(workflow) {
        return None;
    }
    let result = latest_review(reviews, AdvisorRole::Rater)?
        .result
        .as_ref()?;
    if result.get("role").and_then(Value::as_str) != Some(AdvisorRole::Rater.as_str()) {
        return None;
    }
    let validated =
        super::advisor_bridge::validate_report(AdvisorRole::Rater, result.clone(), true).ok()?;
    let rating = validated.get("rating")?.as_u64()?;
    u8::try_from(rating)
        .ok()
        .filter(|value| (1..=10).contains(value))
}

/// Pure gate over the latest Reviewer or Rater record; a newer invalid or
/// negative record supersedes an earlier positive one.
pub fn review_gate(
    workflow: Workflow,
    reviews: &[ReviewRecord],
    actual: &ReviewRange,
) -> Result<(), String> {
    let Some(role) = review_role(workflow) else {
        return Ok(());
    };
    let label = advisor_label(role.as_str());
    let Some(latest) = latest_review(reviews, role) else {
        return Err(format!(
            "No {label} result exists yet. Request {label} for the current range."
        ));
    };
    let Some(result) = &latest.result else {
        return Err(format!(
            "The latest {label} result is invalid: {}. Request a new {label} assessment.",
            latest.invalid_reason.as_deref().unwrap_or("unknown")
        ));
    };
    let range = &latest.range;
    if !same_range(range, actual) {
        return Err(format!(
            "The latest {label} result reviewed {}..{}, not the current range. Request a new {label} assessment.",
            short(&range.base_sha),
            short(&range.head_sha)
        ));
    }
    if result["role"] == AdvisorRole::Reviewer.as_str() {
        return if result["approved"] == true {
            Ok(())
        } else {
            Err("Reviewer did not approve the current range. Repair every blocking finding and request a new Reviewer assessment.".into())
        };
    }
    let rating = result["rating"].as_i64().unwrap_or(0);
    if rating < REPAIR_RATING_TARGET {
        return Err(format!(
            "Rater scored the current range {rating}/10. Repair the findings and request a new Rater assessment."
        ));
    }
    if result["blockingFindings"]
        .as_array()
        .is_some_and(|findings| !findings.is_empty())
        || !verified(&result["verification"])
    {
        return Err("The Rater result carries blocking findings or missing verification.".into());
    }
    Ok(())
}

/// TypeScript `turnWorkflowInput`: the immutable turn input, else the session's.
pub fn turn_workflow_input<'a>(sessions: &'a [SessionRow], turn: &'a TurnRow) -> Option<&'a Value> {
    turn.workflow_input
        .as_ref()
        .filter(|input| !input.is_null())
        .or_else(|| {
            sessions
                .iter()
                .find(|session| session.id == turn.session_id)
                .and_then(|session| session.workflow_input.as_ref())
                .filter(|input| !input.is_null())
        })
}

fn succeeded(turn: &TurnRow) -> bool {
    turn.status == TurnStatus::Completed
        && turn_outcome(turn.terminal_observation.as_deref())
            .state
            .as_deref()
            == Some("completed")
}

/// A completed turn whose stored Advisor outcome carries a result of `role`.
fn advisor_report(turn: &TurnRow, role: AdvisorRole) -> bool {
    turn.status == TurnStatus::Completed
        && advisor_has_result(
            &turn_outcome(turn.terminal_observation.as_deref()),
            role.as_str(),
        )
}

fn advisor_session(session: &SessionRow, role: AdvisorRole) -> bool {
    session.kind == SessionKind::Worker && session.advisor_role == Some(role)
}

pub fn valid_advisor_session(
    sessions: &[SessionRow],
    turns: &[TurnRow],
    session_id: &str,
    role: AdvisorRole,
) -> bool {
    sessions
        .iter()
        .find(|session| session.id == session_id)
        .is_some_and(|session| advisor_session(session, role))
        && turns
            .iter()
            .any(|turn| turn.session_id == session_id && advisor_report(turn, role))
}

fn valid_advisor_reference(
    sessions: &[SessionRow],
    turns: &[TurnRow],
    reference: &Value,
    role: AdvisorRole,
    exact: bool,
) -> bool {
    let Some(session_id) = reference["sessionId"].as_str() else {
        return false;
    };
    if !exact {
        return valid_advisor_session(sessions, turns, session_id, role);
    }
    let session = sessions.iter().find(|session| session.id == session_id);
    let turn = turns
        .iter()
        .find(|turn| reference["turnId"] == turn.id.as_str() && turn.session_id == session_id);
    session.is_some_and(|session| advisor_session(session, role))
        && turn.is_some_and(|turn| advisor_report(turn, role))
}

/// TypeScript `workerCandidateReports`: version 2 references, or legacy session IDs.
pub fn worker_candidate_reports(input: &Value) -> Option<[Value; 2]> {
    if input.get("version").is_some() {
        let reports = input["candidateReports"].as_array()?;
        return Some([reports.first()?.clone(), reports.get(1)?.clone()]);
    }
    let ids = input["candidateSessionIds"].as_array()?;
    let (first, second) = (ids.first()?, ids.get(1)?);
    Some([
        json!({"sessionId":first,"turnId":first}),
        json!({"sessionId":second,"turnId":second}),
    ])
}

/// Whether the workflow's obligations for the actual range are complete.
pub fn workflow_ready_for_delivery(
    workflow: Workflow,
    state: &WorkflowState,
    sessions: &[SessionRow],
    turns: &[TurnRow],
    actual: &ReviewRange,
) -> Result<(), String> {
    let worker_turn = |turn: &TurnRow| {
        sessions
            .iter()
            .any(|session| session.id == turn.session_id && session.is_plain_worker())
    };
    match workflow {
        Workflow::Standard => Ok(()),
        Workflow::DirectBuild => {
            let built = turns.iter().any(|turn| {
                let input = turn_workflow_input(sessions, turn);
                worker_turn(turn)
                    && input.is_some_and(|input| {
                        input["kind"] == SessionKind::Worker.as_str()
                            && input["mode"] == WorkerAssignmentMode::Direct.as_str()
                            && input["purpose"] == WorkerAssignmentPurpose::Implementation.as_str()
                    })
                    && succeeded(turn)
            });
            if built {
                Ok(())
            } else {
                Err("Simple task requires a completed Worker assignment in direct mode before delivery.".into())
            }
        }
        Workflow::CompetingPlans => {
            let build = turns.iter().find(|turn| {
                let input = turn_workflow_input(sessions, turn);
                worker_turn(turn)
                    && input.is_some_and(|input| {
                        input["kind"] == SessionKind::Worker.as_str()
                            && input["plan"].as_str().is_some_and(|plan| !plan.is_empty())
                            && worker_candidate_reports(input).is_some()
                    })
                    && succeeded(turn)
            });
            let valid = build.and_then(|build| {
                let input = turn_workflow_input(sessions, build)?;
                let candidates = worker_candidate_reports(input)?;
                let exact = input.get("version").is_some();
                Some(
                    valid_advisor_reference(
                        sessions,
                        turns,
                        &candidates[0],
                        AdvisorRole::PlannerA,
                        exact,
                    ) && valid_advisor_reference(
                        sessions,
                        turns,
                        &candidates[1],
                        AdvisorRole::PlannerB,
                        exact,
                    ),
                )
            });
            if valid == Some(true) {
                Ok(())
            } else {
                Err("Double plans requires two valid plan reports and a completed Worker build of the combined plan before delivery.".into())
            }
        }
        Workflow::ApproveThenBuild => {
            let approved = state
                .plan_approval
                .as_ref()
                .and_then(|approval| approval.approved.as_deref());
            let built = turns.iter().any(|turn| {
                let input = turn_workflow_input(sessions, turn);
                worker_turn(turn)
                    && input.is_some_and(|input| {
                        input["kind"] == SessionKind::Worker.as_str()
                            && input["purpose"] == WorkerAssignmentPurpose::Implementation.as_str()
                            && approved.is_some_and(|plan| {
                                input["plan"].as_str().map(str::trim) == Some(plan)
                            })
                    })
                    && succeeded(turn)
            });
            if built {
                Ok(())
            } else {
                Err("Approve then build requires a completed Worker build of the user-approved plan before delivery.".into())
            }
        }
        Workflow::IndependentReview => review_gate(workflow, &state.reviews, actual),
        Workflow::RefinePullRequest => match review_gate(workflow, &state.reviews, actual) {
            Ok(()) => Ok(()),
            Err(error) => {
                if accepted_refine_override_applies(state, actual) {
                    Ok(())
                } else {
                    Err(error)
                }
            }
        },
    }
}

pub struct LocalSourceFacts<'a> {
    pub head_sha: Option<&'a str>,
    pub clean: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct DeliveryRefusal {
    pub code: &'static str,
    pub reason: String,
}

pub fn review_role(workflow: Workflow) -> Option<AdvisorRole> {
    match workflow {
        Workflow::RefinePullRequest => Some(AdvisorRole::Rater),
        Workflow::IndependentReview => Some(AdvisorRole::Reviewer),
        Workflow::Standard
        | Workflow::DirectBuild
        | Workflow::CompetingPlans
        | Workflow::ApproveThenBuild => None,
    }
}

pub fn fresh_review_hint(workflow: Workflow) -> String {
    match review_role(workflow) {
        Some(role) => format!(
            " Inspect the new range and request a new {} assessment.",
            advisor_label(role.as_str())
        ),
        None => " Inspect the new range and review it again.".into(),
    }
}

/// The one delivery policy for non-Standard workflows, applied to one exact
/// range: the source is on the task branch at the reviewed head and clean, no
/// delegate is reserved, live, or unknown, and the workflow's own obligations hold.
pub fn delivery_decision(
    control: &TaskControlRow,
    sessions: &[SessionRow],
    turns: &[TurnRow],
    range: &ReviewRange,
    local: &LocalSourceFacts<'_>,
    require_review: bool,
) -> Result<(), DeliveryRefusal> {
    let workflow = control.workflow;
    if workflow == Workflow::Standard {
        return Ok(());
    }
    if let Some(head) = local.head_sha
        && head != range.head_sha
    {
        return Err(DeliveryRefusal {
            code: "head_diverged",
            reason: format!(
                "The worktree head {} is not the reviewed head {}.{}",
                short(head),
                short(&range.head_sha),
                fresh_review_hint(workflow)
            ),
        });
    }
    if !local.clean {
        return Err(DeliveryRefusal {
            code: "worktree_dirty",
            reason: "The worktree has uncommitted changes. Commit or discard them, inspect delivery again, and review the committed range.".into(),
        });
    }
    let delegate = sessions.iter().find(|session| {
        session.kind == SessionKind::Worker
            && session.current
            && (session
                .launch_owner
                .as_deref()
                .is_some_and(|owner| !owner.is_empty())
                || turns.iter().any(|turn| {
                    turn.session_id == session.id
                        && turn.generation == session.generation
                        && turn.status.is_open()
                }))
    });
    if let Some(delegate) = delegate {
        return Err(DeliveryRefusal {
            code: "delegate_active",
            reason: format!(
                "{} is still active. Wait for its result before requesting delivery.",
                delegate
                    .advisor_role
                    .map_or("Worker", |role| advisor_label(role.as_str()))
            ),
        });
    }
    if !require_review {
        return Ok(());
    }
    workflow_ready_for_delivery(workflow, &control.workflow_state, sessions, turns, range).map_err(
        |reason| DeliveryRefusal {
            code: "workflow_review_required",
            reason,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha(letter: char) -> String {
        letter.to_string().repeat(40)
    }

    fn range() -> ReviewRange {
        ReviewRange {
            base_sha: sha('a'),
            head_sha: sha('b'),
            files: vec!["src/a.ts".into()],
            commits: vec![sha('b')],
            patch_digest: None,
        }
    }

    fn record(role: &str, result: Value, range: &ReviewRange) -> ReviewRecord {
        serde_json::from_value(
            json!({"sessionId":"s","turnId":"t","role":role,"range":range,"result":result,
            "invalidReason": if result.is_null() { json!("malformed") } else { Value::Null },
            "recordedAt":"2026-09-06T00:00:00.000Z"}),
        )
        .unwrap()
    }

    #[test]
    fn the_catalog_has_six_workflows_with_fixed_roles() {
        assert_eq!(
            WORKFLOWS
                .iter()
                .map(|definition| definition.id)
                .collect::<Vec<_>>(),
            [
                "standard",
                "direct_build",
                "independent_review",
                "competing_plans",
                "refine_pull_request",
                "approve_then_build"
            ]
        );
        assert_eq!(
            WORKFLOWS
                .iter()
                .map(|definition| definition.name)
                .collect::<Vec<_>>(),
            [
                "Plan and build",
                "Simple task",
                "Double reviews",
                "Double plans",
                "Review and repair",
                "Approve then build"
            ]
        );
        assert_eq!(
            workflow_definition("competing_plans")
                .unwrap()
                .advisor_roles,
            ["planner_a", "planner_b"]
        );
        assert_eq!(role_label("worker", Some("planner_b")), "Plan B");
        assert_eq!(role_label("worker", None), "Worker");
        assert_eq!(role_label("root", None), "Coordinator");
    }

    #[test]
    fn the_review_gate_uses_the_latest_same_role_record_for_the_actual_range() {
        let range = range();
        let pass = json!({"role":"rater","rating":9,"blockingFindings":[],"verification":"passed","verificationSummary":"ok","summary":"ok"});
        assert_eq!(review_gate(Workflow::Standard, &[], &range), Ok(()));
        assert!(review_gate(Workflow::RefinePullRequest, &[], &range).is_err());
        assert_eq!(
            review_gate(
                Workflow::RefinePullRequest,
                &[record("rater", pass.clone(), &range)],
                &range
            ),
            Ok(())
        );
        assert!(
            review_gate(
                Workflow::RefinePullRequest,
                &[
                    record("rater", pass.clone(), &range),
                    record("rater", Value::Null, &range)
                ],
                &range
            )
            .unwrap_err()
            .contains("invalid")
        );
        let mut eight = pass.clone();
        eight["rating"] = json!(8);
        assert!(
            review_gate(
                Workflow::RefinePullRequest,
                &[
                    record("rater", pass.clone(), &range),
                    record("rater", eight, &range)
                ],
                &range
            )
            .unwrap_err()
            .contains("8/10")
        );
        let moved = ReviewRange {
            head_sha: sha('c'),
            ..range.clone()
        };
        assert!(
            review_gate(
                Workflow::RefinePullRequest,
                &[record("rater", pass, &moved)],
                &range
            )
            .unwrap_err()
            .contains("not the current range")
        );
        let approved = json!({"role":"reviewer","approved":true,"blockingFindings":[],"verification":"not_applicable","verificationSummary":"docs only","summary":"ok"});
        assert_eq!(
            review_gate(
                Workflow::IndependentReview,
                &[record("reviewer", approved, &range)],
                &range
            ),
            Ok(())
        );
        let rejected = json!({"role":"reviewer","approved":false,"blockingFindings":["x"],"verification":"passed","verificationSummary":"ok","summary":"no"});
        assert!(
            review_gate(
                Workflow::IndependentReview,
                &[record("reviewer", rejected, &range)],
                &range
            )
            .is_err()
        );
    }

    #[test]
    fn range_equivalence_uses_the_complete_patch_digest_when_bases_differ() {
        let base = ReviewRange {
            base_sha: sha('a'),
            head_sha: sha('b'),
            files: vec!["src.ts".into()],
            commits: vec![sha('b')],
            patch_digest: Some("c".repeat(64)),
        };
        let moved = ReviewRange {
            base_sha: sha('d'),
            ..base.clone()
        };
        assert!(range_differences(&base, &base).is_empty());
        assert!(range_differences(&base, &moved).is_empty());
        assert_eq!(
            range_differences(
                &base,
                &ReviewRange {
                    patch_digest: Some("e".repeat(64)),
                    ..moved.clone()
                }
            ),
            ["patch content"]
        );
        assert_eq!(
            range_differences(
                &base,
                &ReviewRange {
                    patch_digest: None,
                    ..moved.clone()
                }
            ),
            ["patch content"]
        );
        assert_eq!(
            range_differences(
                &base,
                &ReviewRange {
                    head_sha: sha('e'),
                    ..moved.clone()
                }
            ),
            ["head"]
        );
        assert!(same_range(&base, &moved));
    }

    #[test]
    fn delivery_decision_names_the_first_unsafe_condition() {
        let range = range();
        let mut control = TaskControlRow::fixture();
        control.workflow = Workflow::IndependentReview;
        control.delivery_intent.head_branch = "task".into();
        assert_eq!(
            delivery_decision(
                &TaskControlRow::fixture(),
                &[],
                &[],
                &range,
                &LocalSourceFacts {
                    head_sha: None,
                    clean: false
                },
                true
            ),
            Ok(())
        );
        let other = sha('c');
        let moved = delivery_decision(
            &control,
            &[],
            &[],
            &range,
            &LocalSourceFacts {
                head_sha: Some(&other),
                clean: true,
            },
            true,
        )
        .unwrap_err();
        assert!(
            moved.reason.ends_with("request a new Reviewer assessment."),
            "{}",
            moved.reason
        );
        assert_eq!(
            delivery_decision(
                &control,
                &[],
                &[],
                &range,
                &LocalSourceFacts {
                    head_sha: Some(&range.head_sha),
                    clean: false
                },
                true
            )
            .unwrap_err()
            .code,
            "worktree_dirty"
        );
        let sessions = [SessionRow {
            advisor_role: Some(AdvisorRole::Reviewer),
            generation: 2,
            ..SessionRow::fixture("r1", SessionKind::Worker)
        }];
        let turns = [TurnRow {
            generation: 2,
            ..TurnRow::fixture("t1", "r1", TurnStatus::Prompted)
        }];
        let busy = delivery_decision(
            &control,
            &sessions,
            &turns,
            &range,
            &LocalSourceFacts {
                head_sha: Some(&range.head_sha),
                clean: true,
            },
            true,
        )
        .unwrap_err();
        assert_eq!(
            (busy.code, busy.reason.as_str()),
            (
                "delegate_active",
                "Reviewer is still active. Wait for its result before requesting delivery."
            )
        );
        let facts = LocalSourceFacts {
            head_sha: Some(&range.head_sha),
            clean: true,
        };
        assert_eq!(
            delivery_decision(&control, &[], &[], &range, &facts, false),
            Ok(())
        );
        assert_eq!(
            delivery_decision(&control, &[], &[], &range, &facts, true)
                .unwrap_err()
                .code,
            "workflow_review_required"
        );
    }

    #[test]
    fn direct_and_combined_obligations_follow_worker_turn_inputs() {
        let range = range();
        let direct_worker = SessionRow::fixture("w", SessionKind::Worker);
        let completed = |id: &str, session: &str, input: Value, observation: Value| TurnRow {
            workflow_input: Some(input).filter(|input| !input.is_null()),
            terminal_observation: Some(observation.to_string()),
            ..TurnRow::fixture(id, session, TurnStatus::Completed)
        };
        let direct = completed(
            "t",
            "w",
            json!({"kind":"worker","mode":"direct","purpose":"implementation"}),
            json!({"state":"completed","text":"done"}),
        );
        assert_eq!(
            workflow_ready_for_delivery(
                Workflow::DirectBuild,
                &WorkflowState::default(),
                std::slice::from_ref(&direct_worker),
                std::slice::from_ref(&direct),
                &range
            ),
            Ok(())
        );
        let planned = completed(
            "t",
            "w",
            json!({"kind":"worker","mode":"planned","purpose":"implementation"}),
            json!({"state":"completed"}),
        );
        assert!(
            workflow_ready_for_delivery(
                Workflow::DirectBuild,
                &WorkflowState::default(),
                std::slice::from_ref(&direct_worker),
                &[planned],
                &range
            )
            .is_err()
        );
        let plan_a = SessionRow {
            advisor_role: Some(AdvisorRole::PlannerA),
            ..SessionRow::fixture("a", SessionKind::Worker)
        };
        let plan_b = SessionRow {
            advisor_role: Some(AdvisorRole::PlannerB),
            ..SessionRow::fixture("b", SessionKind::Worker)
        };
        let report = |role: &str| json!({"state":"completed","advisor":{"role":role,"result":{"role":role,"summary":"plan"},"invalidReason":null}});
        let a = completed("ta", "a", Value::Null, report("planner_a"));
        let b = completed("tb", "b", Value::Null, report("planner_b"));
        let build = completed(
            "tw",
            "w",
            json!({"kind":"worker","version":2,"mode":"planned","purpose":"implementation","plan":"Merged","candidateReports":[{"sessionId":"a","turnId":"ta"},{"sessionId":"b","turnId":"tb"}]}),
            json!({"state":"completed"}),
        );
        let sessions = [direct_worker, plan_a, plan_b];
        assert_eq!(
            workflow_ready_for_delivery(
                Workflow::CompetingPlans,
                &WorkflowState::default(),
                &sessions,
                &[a.clone(), b.clone(), build.clone()],
                &range
            ),
            Ok(())
        );
        let invalid_b = completed(
            "tb",
            "b",
            Value::Null,
            json!({"state":"completed","advisor":{"role":"planner_b","result":null,"invalidReason":"bad"}}),
        );
        assert!(
            workflow_ready_for_delivery(
                Workflow::CompetingPlans,
                &WorkflowState::default(),
                &sessions,
                &[a, invalid_b, build],
                &range
            )
            .is_err()
        );
    }

    #[test]
    fn approve_then_build_delivers_only_a_completed_build_of_the_approved_plan() {
        let worker = SessionRow::fixture("w", SessionKind::Worker);
        let build = |plan: &str, status: TurnStatus| TurnRow {
            workflow_input: Some(
                json!({"kind":"worker","version":2,"mode":"planned","purpose":"implementation","plan":plan}),
            ),
            terminal_observation: Some(json!({"state":"completed"}).to_string()),
            ..TurnRow::fixture("t", "w", status)
        };
        let state = |approved: Option<&str>| WorkflowState {
            plan_approval: Some(PlanApproval {
                proposed: "Revised".into(),
                question_id: "q".into(),
                approved: approved.map(str::to_owned),
            }),
            ..WorkflowState::default()
        };
        let ready = |state: &WorkflowState, turn: TurnRow| {
            workflow_ready_for_delivery(
                Workflow::ApproveThenBuild,
                state,
                std::slice::from_ref(&worker),
                &[turn],
                &range(),
            )
        };
        assert_eq!(
            ready(&state(Some("Plan")), build("Plan", TurnStatus::Completed)),
            Ok(())
        );
        assert!(ready(&state(Some("Plan")), build("Other", TurnStatus::Completed)).is_err());
        assert!(ready(&state(Some("Plan")), build("Plan", TurnStatus::Prompted)).is_err());
        assert!(ready(&state(None), build("Revised", TurnStatus::Completed)).is_err());
        assert!(
            ready(
                &WorkflowState::default(),
                build("Plan", TurnStatus::Completed)
            )
            .is_err()
        );
        assert_eq!(review_role(Workflow::ApproveThenBuild), None);
    }

    #[test]
    fn malformed_turn_outcomes_are_unknown() {
        assert_eq!(turn_outcome(Some(r#"{"state":1}"#)), TurnOutcome::default());
        assert_eq!(
            turn_outcome(Some(
                r#"{"state":"completed","advisor":{"role":"other","result":null,"invalidReason":null}}"#
            )),
            TurnOutcome::default()
        );
        assert_eq!(
            turn_outcome(Some(r#"{"state":"completed","text":"ok"}"#))
                .text
                .as_deref(),
            Some("ok")
        );
    }

    #[test]
    fn latest_rater_rating_projects_only_valid_latest_scores_for_rater_workflows() {
        let range = range();
        let rater = |rating: Value, findings: Value| {
            json!({
                "role": "rater",
                "rating": rating,
                "blockingFindings": findings,
                "verification": "passed",
                "verificationSummary": "Checks passed.",
                "summary": "Reviewed the pull request."
            })
        };
        let six = rater(json!(6), json!(["Repair the edge case."]));
        let nine = rater(json!(9), json!([]));

        // Before any rating.
        assert_eq!(latest_rater_rating(Workflow::RefinePullRequest, &[]), None);

        // Single valid round.
        assert_eq!(
            latest_rater_rating(
                Workflow::RefinePullRequest,
                &[record("rater", six.clone(), &range)]
            ),
            Some(6)
        );

        // Multiple rounds return the latest valid score.
        assert_eq!(
            latest_rater_rating(
                Workflow::RefinePullRequest,
                &[
                    record("rater", six.clone(), &range),
                    record("rater", nine.clone(), &range)
                ]
            ),
            Some(9)
        );

        // An invalid latest Rater report supersedes an earlier valid rating.
        assert_eq!(
            latest_rater_rating(
                Workflow::RefinePullRequest,
                &[
                    record("rater", six.clone(), &range),
                    record("rater", Value::Null, &range)
                ]
            ),
            None
        );

        // Malformed latest Rater results yield None.
        let mut missing_role = six.clone();
        missing_role.as_object_mut().unwrap().remove("role");
        let mut wrong_role = six.clone();
        wrong_role["role"] = json!("reviewer");
        let invalid_cases = [
            rater(json!(0), json!([])),
            rater(json!(11), json!([])),
            rater(json!(7.5), json!([])),
            rater(json!("7"), json!([])),
            rater(json!(9), json!(["Still broken"])),
            missing_role,
            wrong_role,
            json!({"role": "rater", "rating": 8}),
        ];
        for malformed in invalid_cases {
            assert_eq!(
                latest_rater_rating(
                    Workflow::RefinePullRequest,
                    &[
                        record("rater", six.clone(), &range),
                        record("rater", malformed, &range)
                    ]
                ),
                None
            );
        }

        // Non-rated workflows always return None, even if reviews carry a Rater record.
        for workflow in [
            Workflow::Standard,
            Workflow::DirectBuild,
            Workflow::IndependentReview,
            Workflow::CompetingPlans,
            Workflow::ApproveThenBuild,
        ] {
            assert_eq!(
                latest_rater_rating(workflow, &[record("rater", nine.clone(), &range)]),
                None
            );
        }
    }
}
