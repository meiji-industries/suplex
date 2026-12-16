//! Task-specific prompt text shared by the Root host and controller.

use serde_json::Value;

use super::workflows::{RefineLoopBreakReason, RefineRoundRecord, Workflow};
use crate::shared::js_json;
use crate::tasks::control::{DependencyRow, SessionKind, TaskControlRow, TaskStatus};

const STANDARD_INITIAL_PROMPT: &str = include_str!("root_standard_initial_prompt.txt");
const CAPTURED_CONTEXT_SUFFIX: &str = include_str!("root_standard_context_suffix.txt");
const STANDARD_CONTEXT_PREFIX: &str =
    "Inspect the repository yourself before deciding whether Worker setup is needed. ";
const COORDINATOR_SYSTEM_PROMPT: &str = include_str!("prompts/coordinator_system.txt");
const CONFIGURED_CHECK_EVIDENCE_POLICY: &str =
    include_str!("prompts/configured_check_evidence_policy.txt");
const ASTRA_REVIEW_CALIBRATION_KEY: &str = "astra-review-v1";
const ASTRA_REVIEW_CALIBRATION: &str = include_str!("prompts/calibration_astra_review.txt");
const ALL_ADVISOR_CALIBRATIONS: &[AdvisorPromptCalibration] = &[AdvisorPromptCalibration {
    key: ASTRA_REVIEW_CALIBRATION_KEY,
    text: ASTRA_REVIEW_CALIBRATION,
}];

/// Built-in model-family prompt calibration applied to an Advisor assignment
/// without altering the base contract for other models.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdvisorPromptCalibration {
    pub key: &'static str,
    pub text: &'static str,
}

/// Match Astra model identifiers across direct runtime slugs (`gpt-6-astra`,
/// `gpt-6.3-astra`) and provider-scoped identifiers (`openai/gpt-6.3-astra`).
fn is_astra_model(model: &str) -> bool {
    let candidate = model.rsplit('/').next().unwrap_or(model);
    candidate
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .any(|token| token.eq_ignore_ascii_case("astra"))
}

/// Return the built-in prompt calibration for an Advisor role and target model.
/// Models without a registered calibration return `None`, leaving their prompt
/// byte-for-byte identical to the base role prompt.
pub fn advisor_prompt_calibration(
    role: &str,
    model: Option<&str>,
) -> Option<AdvisorPromptCalibration> {
    let model = model.map(str::trim).filter(|model| !model.is_empty())?;
    match role {
        "rater" | "reviewer" if is_astra_model(model) => Some(AdvisorPromptCalibration {
            key: ASTRA_REVIEW_CALIBRATION_KEY,
            text: ASTRA_REVIEW_CALIBRATION,
        }),
        _ => None,
    }
}

/// Reconcile any built-in model calibration on a preserved Advisor assignment
/// when the user replaces an unfinished Advisor with another profile.
pub fn recalibrate_advisor_assignment(
    assignment: &str,
    role: &str,
    target_model: Option<&str>,
) -> String {
    let mut base = assignment.to_owned();
    for calibration in ALL_ADVISOR_CALIBRATIONS {
        let block = format!("\n\n{}", calibration.text.trim());
        base = base.replacen(&block, "", 1);
    }
    let Some(calibration) = advisor_prompt_calibration(role, target_model) else {
        return base;
    };
    let block = format!("\n\n{}", calibration.text.trim());
    if let Some(boundary) = base.find("\n\nObjective:\n") {
        let mut updated = String::with_capacity(base.len() + block.len());
        updated.push_str(&base[..boundary]);
        updated.push_str(&block);
        updated.push_str(&base[boundary..]);
        updated
    } else {
        format!("{base}{block}")
    }
}

/// Update `promptCalibration` on a preserved Advisor `workflow_input_json`
/// snapshot when an unfinished Advisor is replaced with another profile.
pub fn recalibrate_advisor_workflow_input(
    workflow_input: Option<String>,
    role: &str,
    target_model: Option<&str>,
) -> Option<String> {
    let raw = workflow_input?;
    let Ok(mut value) = serde_json::from_str::<Value>(&raw) else {
        return Some(raw);
    };
    let Some(object) = value.as_object_mut() else {
        return Some(raw);
    };
    if object.get("kind").and_then(Value::as_str) != Some("advisor") {
        return Some(raw);
    }
    match advisor_prompt_calibration(role, target_model) {
        Some(calibration) => {
            object.insert(
                "promptCalibration".to_owned(),
                Value::String(calibration.key.to_owned()),
            );
        }
        None => {
            object.remove("promptCalibration");
        }
    }
    serde_json::to_string(&value).ok().or(Some(raw))
}
const PULL_REQUEST_CI_EVIDENCE: &str = "runProjectTests is false for this Pull request repair. Local project checks are not required. The pull request's CI is the verification evidence. Missing local check output is not missing verification. Do not run the repository's test suite locally and do not instruct Worker to run local project tests.";
const NO_PROJECT_TESTS_COORDINATOR_INSTRUCTION: &str = "Project tests are off (runProjectTests is false) for this task. Do not run the repository's test suite locally and do not instruct Worker to run local project tests. Rely on remote GitHub CI (and fast static checks like lint or typecheck when appropriate) as verification evidence. Missing local test output is not missing verification.";
const NO_PROJECT_TESTS_WORKER_INSTRUCTION: &str = "Project tests are off (runProjectTests is false) for this task. Never run the repository's test suite locally (do not run the full test suite or broad local test commands). Rely on remote GitHub CI for test verification; run only fast non-test checks (such as lint, formatting, or typecheck) if applicable.";
const NO_PROJECT_TESTS_ADVISOR_INSTRUCTION: &str = "Project tests are off (runProjectTests is false) for this task. Local project tests are disabled and must not be run locally. Rely on remote GitHub CI as the test verification evidence. Do not request local test runs, withhold approval, or lower a rating for missing local test output.";

fn run_project_tests_disabled(configuration: &Value) -> bool {
    configuration.get("runProjectTests") == Some(&Value::Bool(false))
}

/// Pull request repair without project tests verifies with the pull request's CI.
fn pull_request_ci_evidence(configuration: &Value) -> String {
    if run_project_tests_disabled(configuration) {
        format!("\n{PULL_REQUEST_CI_EVIDENCE}")
    } else {
        String::new()
    }
}

fn coordinator_project_tests_instruction(workflow: Workflow, configuration: &Value) -> String {
    if !run_project_tests_disabled(configuration) {
        return String::new();
    }
    if workflow == Workflow::RefinePullRequest {
        pull_request_ci_evidence(configuration)
    } else {
        format!("\n{NO_PROJECT_TESTS_COORDINATOR_INSTRUCTION}")
    }
}
/// Static outputs of TypeScript `taskRolePrompt` for the non-Standard roles.
pub const ROOT_WORKFLOW_ROLE_PROMPT: &str = include_str!("prompts/role_root_workflow.txt");
pub const ADVISOR_ROLE_PROMPT: &str = include_str!("prompts/role_advisor.txt");
pub const WORKER_DIRECT_ROLE_PROMPT: &str =
    include_str!("prompts/role_worker_direct_implementation.txt");
/// The Root turn that continues an interrupted execution without a replay.
pub const INTERRUPTED_CONTINUATION: &str = "The previous execution stopped before a final response. Its admitted message will not be replayed. Observe current task, worktree and GitHub state, preserve any partial work, and continue from that evidence.";

/// The bounded one-shot Root turn that recovers from a read-only permission
/// rejection instead of immediately escalating to a human.
pub fn permission_rejected_continuation(diagnostic: &str) -> String {
    let diagnostic = diagnostic.trim();
    if diagnostic.is_empty() {
        "The previous Coordinator turn stopped because a tool call was denied by the read-only permission policy. Do not run that command or tool again. Continue the task without it using read_file, allowed read-only inspection commands, or your suplex_root bridge tools.".to_owned()
    } else {
        format!(
            "The previous Coordinator turn stopped because a tool call was denied by the read-only permission policy: {diagnostic} Do not run that command or tool again. Continue the task without it using read_file, allowed read-only inspection commands, or your suplex_root bridge tools."
        )
    }
}
pub const STANDARD_WORKER_RESULT_WAKE: &str = "You own independent review. Read the changed source yourself, compare it with acceptedAssignment and the acceptance criteria, and assess the native command evidence. A completed turn or tool call is not proof that the assignment or check passed. Worker summary text is routing context, not a gate. If work remains, diagnose the assignment, scope, or fixture and delegate one coherent repair. Observe current state and decide the next action. If repeated continuations do not advance the accepted behavior, inspect why execution stopped and change strategy. Do not repeat an ineffective assignment merely because the previous turn ended. This is a judgment about progress, not a fixed retry count. If the Worker reports the assignment incomplete, do not run a full review yet. Confirm progress from the commits, then delegate the remaining work to the same Worker as one assignment. Run the full independent review when the Worker reports the assignment finished.";

fn visual_evidence_instruction(value: &str) -> &'static str {
    match value {
        "off" => {
            "Screenshots are off for this task. Do not capture, request, or require browser screenshots or any other browser evidence; verify with source reading and the configured checks instead. Missing browser evidence is never a finding."
        }
        "capture" => {
            "Screenshots are on for this task. Capture browser screenshots of user-visible changes when practical and review them. Missing screenshots are advisory, not blocking."
        }
        _ => {
            "Screenshots are necessary for this task. User-visible changes need browser screenshots as evidence. Missing screenshots are a missing check."
        }
    }
}

pub fn initial_coordinator_prompt(
    control: &TaskControlRow,
    context: &Value,
    dependencies: &[DependencyRow],
) -> String {
    let intent = &control.delivery_intent;
    let visual_evidence = context
        .get("configuration")
        .and_then(|value| value.get("visualEvidence"))
        .and_then(Value::as_str)
        .unwrap_or("required");
    let local_branch = context["configuration"]["localBranch"]
        .as_str()
        .filter(|local| *local != intent.head_branch)
        .map(|local| {
            format!(
                "\nLocal branch: {local} (Suplex publishes it to {})",
                intent.head_branch
            )
        })
        .unwrap_or_default();
    let identity = format!(
        "Objective: {}\nDelivery target: {}\nRepository: {}\nBranch: {}{local_branch}",
        control.objective, control.delivery_target, intent.repository, intent.head_branch,
    );
    let instructions = match control.workflow {
        Workflow::Standard => None,
        Workflow::DirectBuild => Some(include_str!("prompts/workflow_direct_build.txt")),
        Workflow::IndependentReview => {
            Some(include_str!("prompts/workflow_independent_review.txt"))
        }
        Workflow::CompetingPlans => Some(include_str!("prompts/workflow_competing_plans.txt")),
        Workflow::RefinePullRequest => {
            Some(include_str!("prompts/workflow_refine_pull_request.txt"))
        }
        Workflow::ApproveThenBuild => Some(include_str!("prompts/workflow_approve_then_build.txt")),
    };
    // A review-only trigger task repairs the pull request without requesting review or merge.
    let instructions = instructions.map(|text| {
        if control.workflow == Workflow::RefinePullRequest
            && control.delivery_target == crate::tasks::control::DeliveryTarget::PullRequestDraft
        {
            format!(
                "{text}\n\n{}",
                include_str!("prompts/workflow_refine_pull_request_draft_target.txt")
            )
        } else {
            text.to_owned()
        }
    });
    let mut prompt = if let Some(instructions) = instructions {
        let base_branch = &intent.base_branch;
        let pull = intent
            .pull_request_number
            .map(|number| {
                format!(
                    "\nPull request: #{number} ({} into {base_branch})",
                    intent.head_branch
                )
            })
            .unwrap_or_default();
        let suffix = CAPTURED_CONTEXT_SUFFIX
            .strip_prefix(STANDARD_CONTEXT_PREFIX)
            .unwrap_or(CAPTURED_CONTEXT_SUFFIX);
        let ci_evidence =
            coordinator_project_tests_instruction(control.workflow, &context["configuration"]);
        format!(
            "{COORDINATOR_SYSTEM_PROMPT}\n\n{instructions}\n\n{identity}\nBase branch: {base_branch}{pull}\n\nCaptured task configuration:\n{}\n\n{suffix}{ci_evidence}\n\n{}",
            js_json::stringify(context),
            visual_evidence_instruction(visual_evidence),
        )
    } else {
        let project_tests_evidence =
            coordinator_project_tests_instruction(control.workflow, &context["configuration"]);
        format!(
            "{STANDARD_INITIAL_PROMPT}\n\n{identity}\n\nCaptured task configuration:\n{}\n\n{CAPTURED_CONTEXT_SUFFIX}{project_tests_evidence}\n\n{}",
            js_json::stringify(context),
            visual_evidence_instruction(visual_evidence),
        )
    };
    let pending = dependencies
        .iter()
        .filter(|dependency| dependency.status != TaskStatus::Delivered)
        .map(DependencyRow::describe)
        .collect::<Vec<_>>();
    if !pending.is_empty() && control.workflow_state.manual_start == Some(true) {
        prompt.push_str(&format!(
            "\n\nThis task depends on these tasks: {}. The user started this task before they were delivered. Work now. Before you integrate prerequisite work, observe the actual Git and GitHub state for {}. Delivery checks are unchanged.",
            pending.join(", "),
            intent.base_branch,
        ));
    } else if !pending.is_empty() {
        prompt.push_str(&format!(
            "\n\nThis task depends on these tasks: {}. The dependencies constrain execution and delivery ordering. Suplex does not admit new work for this task until every dependency is delivered. After release, observe the actual Git and GitHub state for {}. Integrate prerequisite work only when the current repository state requires it. Suplex resumes this task when every dependency is delivered.",
            pending.join(", "),
            intent.base_branch,
        ));
    }
    prompt
}

pub struct WorkerAssignmentText<'a> {
    pub mode: &'a str,
    pub purpose: &'a str,
    pub plan: Option<&'a str>,
    pub acceptance_criteria: &'a [String],
    pub instruction: &'a str,
    pub visual_evidence: &'a str,
    pub run_project_tests: bool,
    pub verification_range: Option<(&'a str, &'a str)>,
    /// `(label, report text)` of the Advisor report a repair implements.
    pub advisor_report: Option<(&'a str, &'a str)>,
}

pub fn compose_worker_assignment(assignment: &WorkerAssignmentText<'_>) -> Result<String, String> {
    let criteria = assignment
        .acceptance_criteria
        .iter()
        .enumerate()
        .map(|(index, criterion)| format!("{}. {criterion}", index + 1))
        .collect::<Vec<_>>()
        .join("\n");
    let mut sections = Vec::new();
    match assignment.mode {
        "planned" => sections.push(format!("Coordinator plan:\n{}", assignment.plan.unwrap_or(""))),
        "direct" => sections.push("Direct build: choose the implementation approach yourself within the objective and constraints below.".into()),
        _ => return Err("Worker assignment mode is invalid".into()),
    }
    if let Some((label, text)) = assignment.advisor_report {
        sections.push(format!("{label} report and repair constraints:\n{text}"));
    }
    sections.push(format!("Acceptance criteria:\n{criteria}"));
    sections.push(format!("Worker instructions:\n{}", assignment.instruction));
    sections.push(format!(
        "Screenshots:\n{}",
        visual_evidence_instruction(assignment.visual_evidence)
    ));
    if !assignment.run_project_tests {
        sections.push(format!(
            "Project tests:\n{NO_PROJECT_TESTS_WORKER_INSTRUCTION}"
        ));
    }
    if assignment.purpose == WorkerAssignmentPurpose::Verification.as_str() {
        if let Some((base, head)) = assignment.verification_range {
            sections.push(format!("Verification source: base {base}, head {head}. Verify this revision without intentional source edits."));
        }
    } else if assignment.purpose != WorkerAssignmentPurpose::Implementation.as_str() {
        return Err("Worker assignment purpose is invalid".into());
    }
    Ok(sections.join("\n\n"))
}

/// TypeScript `workerAssignmentPreamble` followed by the saved assignment.
pub fn worker_prompt(mode: &str, purpose: &str, assignment_text: &str) -> Result<String, String> {
    let preamble = match (mode, purpose) {
        (_, "verification") => include_str!("root_standard_worker_verification_preamble.txt"),
        ("direct", "implementation") => {
            include_str!("prompts/worker_direct_implementation_preamble.txt")
        }
        (_, "implementation") => include_str!("root_standard_worker_implementation_preamble.txt"),
        _ => return Err("Worker assignment purpose is invalid".into()),
    };
    Ok(format!(
        "{preamble}\n\nFor a failing GitHub Actions run, use `suplex ci-logs <pull-request-number>` from the task worktree to read failed jobs for the current pull request head. Use remote CI as evidence when project tests are off.\n\nAssignment:\n{assignment_text}"
    ))
}

pub struct AdvisorAssignment<'a> {
    pub role: &'a str,
    pub target_model: Option<&'a str>,
    pub objective: &'a str,
    pub configuration: &'a Value,
    pub visual_evidence: &'a str,
    pub repository: &'a str,
    pub head_branch: &'a str,
    pub base_branch: &'a str,
    pub pull_request_number: Option<u64>,
    pub range: &'a super::workflows::ReviewRange,
    pub evidence_directory: &'a str,
    pub attachments: &'a [super::workflow_evidence::ManifestAttachment],
    pub brief: Option<&'a str>,
    pub prior_findings: Option<&'a [String]>,
    pub repair_evidence: Option<&'a [String]>,
    pub review_round: Option<u32>,
    pub prior_ratings: Option<&'a [i64]>,
}

/// TypeScript `composeAdvisorAssignment`.
pub fn compose_advisor_assignment(input: &AdvisorAssignment<'_>) -> String {
    let source = match input.pull_request_number {
        None => format!(
            "Repository {}, branch {}, base branch {}.",
            input.repository, input.head_branch, input.base_branch
        ),
        Some(number) => format!(
            "Repository {}, pull request #{number} ({} into {}).",
            input.repository, input.head_branch, input.base_branch
        ),
    };
    let attachments = if input.attachments.is_empty() {
        String::new()
    } else {
        let items = input
            .attachments
            .iter()
            .map(|item| match &item.path {
                Some(path) => format!("{path} (artifact {})", item.artifact_id),
                None => format!(
                    "artifact {} missing: {}",
                    item.artifact_id,
                    item.error.as_deref().unwrap_or("null")
                ),
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!("\nTask images: {items}. A missing image is missing input; say so.")
    };
    let prompt = match input.role {
        "reviewer" => include_str!("prompts/advisor_reviewer.txt"),
        "rater" => include_str!("prompts/advisor_rater.txt"),
        _ => include_str!("prompts/advisor_planner.txt"),
    };
    let or_none = |values: &[String]| {
        if values.is_empty() {
            "none".to_owned()
        } else {
            values.join(", ")
        }
    };
    let role_section = match advisor_prompt_calibration(input.role, input.target_model) {
        Some(calibration) => format!(
            "Role: {}.\n\n{prompt}\n\n{}",
            super::workflows::advisor_label(input.role),
            calibration.text.trim()
        ),
        None => format!(
            "Role: {}.\n\n{prompt}",
            super::workflows::advisor_label(input.role)
        ),
    };
    let directory = input.evidence_directory;
    let mut sections = vec![
        role_section,
        format!("Objective:\n{}", input.objective),
        format!(
            "Captured task configuration:\n{}",
            js_json::stringify(input.configuration)
        ),
        format!(
            "Configured project check evidence:\n{CONFIGURED_CHECK_EVIDENCE_POLICY}{}",
            if input.role == AdvisorRole::Rater.as_str() {
                pull_request_ci_evidence(input.configuration)
            } else if run_project_tests_disabled(input.configuration) {
                format!("\n{NO_PROJECT_TESTS_ADVISOR_INSTRUCTION}")
            } else {
                String::new()
            }
        ),
        format!(
            "Screenshots:\n{}",
            visual_evidence_instruction(input.visual_evidence)
        ),
        format!(
            "{source}\nPinned base {}, head {}.\nChanged files ({}): {}\nCommits ({}): {}",
            input.range.base_sha,
            input.range.head_sha,
            input.range.files.len(),
            or_none(&input.range.files),
            input.range.commits.len(),
            or_none(&input.range.commits),
        ),
        format!(
            "Evidence directory: {directory}\nRead {directory}/patch.diff with file-read ranges until you have read it completely; it is the entire base-to-head patch. {directory}/manifest.json lists the files, commits, and attachments. {directory}/verification.json contains the actual Worker command inputs, outputs, and errors, the task configuration, and the current pull request check observation. A check-only Worker turn's matching verificationRange.valid is a direct shortcut proving its committed source stayed unchanged. Missing verificationRange is not proof that a check is invalid: checks from implementation or historical turns may establish coverage when actual native command inputs and outputs plus Git source-state evidence establish that the checked source is this pinned range. Do not infer that merely from an implementation turn's final HEAD. Reject successful checks run on older or different source, and account for commits or dirty edits after a check. Request a check-only assignment only when the existing evidence cannot establish that the reviewed range was tested. Binary changes require inspecting the corresponding source and assets; a binary notice is not a reviewed binary.{attachments}"
        ),
    ];
    if let Some(brief) = input.brief.filter(|brief| !brief.is_empty()) {
        sections.push(format!(
            "Coordinator brief (plan and acceptance criteria):\n{brief}"
        ));
    }
    if input.role == AdvisorRole::Rater.as_str() {
        if let Some(round) = input.review_round.filter(|round| *round >= 3) {
            let history = input
                .prior_ratings
                .filter(|ratings| !ratings.is_empty())
                .map(|ratings| {
                    let scores = ratings
                        .iter()
                        .map(|rating| format!("{rating}/10"))
                        .collect::<Vec<_>>()
                        .join(" -> ");
                    format!(" Prior ratings: {scores}.")
                })
                .unwrap_or_default();
            sections.push(format!(
                "Late-round review focus (round {round}):{history}\nFocus strictly on unresolved prior blocking findings and genuine correctness, security, data-loss, behavioral regression, or necessary verification defects. Do not introduce new minor style, naming, formatting, or refactor nits that are not required for merge readiness. If all unresolved blockers and necessary verification are satisfied, rate 9 or above with an empty blockingFindings array."
            ));
        }
        if let Some(findings) = input.prior_findings.filter(|findings| !findings.is_empty()) {
            let findings = findings
                .iter()
                .map(|finding| format!("- {finding}"))
                .collect::<Vec<_>>()
                .join("\n");
            sections.push(format!("Prior findings from the previous rating (assess the current source first, then check that these were resolved):\n{findings}"));
        }
        if let Some(evidence) = input
            .repair_evidence
            .filter(|evidence| !evidence.is_empty())
        {
            sections.push(format!(
                "Worker repair evidence since the previous rating:\n{}",
                evidence.join("\n\n")
            ));
        }
    }
    sections.join("\n\n")
}

/// JavaScript `text.trim().slice(0, units)` over UTF-16 code units.
pub fn js_trim_slice(text: &str, units: usize) -> String {
    let mut used = 0;
    crate::identity::auth::js_trim(text)
        .chars()
        .take_while(|character| {
            used += character.len_utf16();
            used <= units
        })
        .collect()
}

pub struct WorkerResult<'a> {
    pub turn_id: &'a str,
    pub state: &'a str,
    pub text: &'a str,
    /// `(valid, invalidReason)` of a recorded check-only source range.
    pub verification_range: Option<(bool, Option<&'a str>)>,
}

/// TypeScript `workerResultWake`.
pub fn worker_result_wake(
    workflow: Workflow,
    receipt_id: &str,
    result: &WorkerResult<'_>,
    purpose: &str,
) -> String {
    let summary = js_trim_slice(result.text, 1_200);
    let summary = if summary.is_empty() {
        "(no Worker summary)"
    } else {
        &summary
    };
    let access = format!(
        "Worker reported ({}): {summary}\nCall suplex_root read_worker_evidence with turnId {} for the compact tool index. Then select the exact toolId, field, and position tail to read its final evidence. Use position head and the returned field cursor only when you need earlier content. Do not rerun commands only to obtain logs.",
        result.state, result.turn_id
    );
    let range = match (purpose, result.verification_range) {
        ("verification", Some((true, _))) => {
            " Suplex recorded a valid unchanged check-only source range.".to_owned()
        }
        ("verification", Some((false, reason))) => format!(
            " Suplex recorded a source-range limitation: {}. Inspect the existing native command and Git evidence; rerun only when it shows that the reviewed source was not tested or was invalidated.",
            reason.unwrap_or("the range was invalid")
        ),
        ("verification", None) => " No check-only range shortcut was recorded. This alone does not invalidate implementation or historical command evidence; inspect native command and Git evidence before deciding whether a check is missing.".to_owned(),
        _ => String::new(),
    };
    let next = match workflow {
        Workflow::Standard => {
            return format!(
                "Worker result {receipt_id}. {STANDARD_WORKER_RESULT_WAKE}{range} {access}"
            );
        }
        Workflow::IndependentReview => {
            "When the implementation and its checks satisfy you, request Reviewer with delegate_advisor. Reviewer approval for the current range is necessary before delivery."
        }
        Workflow::RefinePullRequest => {
            "Rater owns quality assessment. Inspect only delivery integrity: objective scope, unrelated or unpublished work, real check evidence, and teammate or base integration. Do not delegate source repairs from your own code-quality opinion. Source repairs require a Rater report and its advisorTurnId. If you suspect Rater missed a serious defect, request a fresh Rater assessment. After a passing rating, delegate Worker only for teammate pushes, base conflicts, or CI failures, then request a fresh Rater assessment for the complete current range. Do not request delivery on an earlier rating."
        }
        Workflow::CompetingPlans => {
            "Compare the result with the accepted combined assignment. Request coherent repairs if necessary, then request the selected delivery target."
        }
        Workflow::ApproveThenBuild => {
            "Compare the result with the user-approved plan and its acceptance criteria. Request coherent repairs or missing checks if necessary, then request the selected delivery target."
        }
        Workflow::DirectBuild => {
            "Compare the result with the accepted assignment and acceptance outcomes. Request coherent repairs or missing checks if necessary, then request the selected delivery target."
        }
    };
    let kind = if purpose == WorkerAssignmentPurpose::Verification.as_str() {
        "Verification result"
    } else {
        "Worker result"
    };
    format!(
        "{kind} {receipt_id}. Inspect the changed source and the actual command evidence yourself. A completed turn, completed tool call, or Worker claim alone is not verification.{range} {access} {next}"
    )
}

/// Fixed STE-compliant option labels and descriptions for a `refine_pull_request`
/// plateau or oscillation pause.
pub const ACCEPT_CURRENT_LABEL: &str = "Accept the current pull request";
pub const ACCEPT_CURRENT_DESCRIPTION: &str = "Coordinator delivers this reviewed revision without another repair round. GitHub checks still apply.";
pub const ONE_MORE_ROUND_LABEL: &str = "Continue with one repair round";
pub const ONE_MORE_ROUND_DESCRIPTION: &str = "Coordinator runs one more repair and rating round. Write guidance in Other to redirect the repair.";
pub const CANCEL_TASK_LABEL: &str = "Cancel the task";
pub const CANCEL_TASK_DESCRIPTION: &str = "Coordinator stops the task and publishes nothing. Suplex keeps the worktree and the pull request as they are.";

pub fn refine_loop_pause_options() -> Value {
    serde_json::json!([
        {
            "label": ACCEPT_CURRENT_LABEL,
            "description": ACCEPT_CURRENT_DESCRIPTION,
            "recommended": false
        },
        {
            "label": ONE_MORE_ROUND_LABEL,
            "description": ONE_MORE_ROUND_DESCRIPTION,
            "recommended": false
        },
        {
            "label": CANCEL_TASK_LABEL,
            "description": CANCEL_TASK_DESCRIPTION,
            "recommended": false
        }
    ])
}

pub fn refine_loop_pause_question(
    reason: RefineLoopBreakReason,
    rounds: &[RefineRoundRecord],
) -> String {
    let reason_text = match reason {
        RefineLoopBreakReason::ScorePlateau => {
            "Suplex paused this task because the Rater rating did not improve across the last three rounds."
        }
        RefineLoopBreakReason::Oscillation => {
            "Suplex paused this task because the Rater findings returned to an earlier finding set without a higher rating."
        }
        RefineLoopBreakReason::RepeatedFindings => {
            "Suplex paused this task because Rater reported the same blocking findings across the last three rounds."
        }
        RefineLoopBreakReason::GuidedRoundExhausted => {
            "Suplex paused this task because the extra repair round did not reach a passing Rater rating."
        }
    };
    let history = rounds
        .iter()
        .map(|round| {
            let verification = if round.verification.is_empty() {
                "unknown"
            } else {
                round.verification.as_str()
            };
            let count = round.blocking_findings.len();
            let noun = if count == 1 { "finding" } else { "findings" };
            format!(
                "- Round {}: {}/10 (verification: {verification}, {count} blocking {noun})",
                round.round, round.rating
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let remaining = rounds
        .last()
        .filter(|round| !round.blocking_findings.is_empty())
        .map(|round| {
            round
                .blocking_findings
                .iter()
                .map(|finding| format!("- {finding}"))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_else(|| "None reported.".to_owned());
    format!(
        "How should Suplex continue this pull request repair?\n\n{reason_text} Suplex keeps the worktree, the branch, the commits, and the review history.\n\nRating history:\n{history}\n\nRemaining blocking findings:\n{remaining}\n\nSelect a decision below, or write instructions in Other."
    )
}

/// TypeScript `advisorResultWake`, including its single double-space collapse.
pub fn advisor_result_wake(
    role: &str,
    receipt_id: &str,
    turn_id: Option<&str>,
    valid: bool,
    summary: &str,
    observation: &str,
) -> String {
    let label = super::workflows::advisor_label(role);
    let next = if !valid {
        format!(
            "The {label} report was not accepted: {summary}. Diagnose the report input or evidence, then request a fresh {label}."
        )
    } else {
        match role {
            "reviewer" => "If Reviewer approved the current range, request delivery. If only current-head CI evidence is missing, inspect and push the branch, collect the checks, and request a fresh Reviewer assessment. Otherwise delegate a coherent Worker repair for every blocking finding, inspect the result, and request a new Reviewer assessment.".to_owned(),
            "rater" => match turn_id.filter(|id| !id.is_empty()) {
                Some(turn_id) => format!(
                    "Latest valid Rater advisorTurnId: {turn_id}. Rater owns quality assessment. If the rating is at least 9 with no blocking findings and adequate verification, inspect only delivery integrity: objective scope, unrelated or unpublished work, real check evidence, and teammate or base integration. Do not delegate source repairs from your own code-quality opinion. Source repairs require a Rater report and its advisorTurnId. If you suspect Rater missed a serious defect, request a fresh Rater assessment. After a passing rating, delegate Worker only for teammate pushes, base conflicts, or CI failures, then request a fresh Rater assessment. Otherwise delegate planned Worker implementation only for this Rater report's findings, with advisorTurnId set to {turn_id}. If only verification is missing, delegate a bounded verification assignment first."
                ),
                None => "Rater owns quality assessment. If the rating is at least 9 with no blocking findings and adequate verification, inspect only delivery integrity: objective scope, unrelated or unpublished work, real check evidence, and teammate or base integration. Do not delegate source repairs from your own code-quality opinion. Source repairs require a Rater report and its advisorTurnId. If you suspect Rater missed a serious defect, request a fresh Rater assessment. After a passing rating, delegate Worker only for teammate pushes, base conflicts, or CI failures, then request a fresh Rater assessment. Otherwise delegate planned Worker implementation only for this Rater report's findings, with advisorTurnId set to this Rater report turn. If only verification is missing, delegate a bounded verification assignment first.".to_owned(),
            },
            _ => "This individual planner result is available for a retry or historical session. When a Combined pair settles, read both complete plan reports and relevant source, write one combined plan, and delegate Worker with both candidateTurnIds.".to_owned(),
        }
    };
    format!(
        "{label} result {receipt_id}. {} {next}\n\n{observation}",
        if valid { summary } else { "" }
    )
    .replacen("  ", " ", 1)
}

const DEPENDENCY_STATUS_PREFIX: &str = "\n\n[Suplex prerequisite status]\nCurrent prerequisites: ";
const DEPENDENCY_STATUS_SUFFIX: &str = ". Prerequisites constrain delivery ordering. Suplex resumes native work when all are delivered. Observe actual Git and GitHub state before integration.\n[/Suplex prerequisite status]";
const MANUAL_START_DEPENDENCY_STATUS_SUFFIX: &str = ". The user started this task before they were delivered. Observe actual Git and GitHub state before integration.\n[/Suplex prerequisite status]";

pub(crate) fn without_current_dependency_status(prompt: &str) -> &str {
    let Some(start) = prompt.rfind(DEPENDENCY_STATUS_PREFIX) else {
        return prompt;
    };
    let generated = &prompt[start + DEPENDENCY_STATUS_PREFIX.len()..];
    if [
        DEPENDENCY_STATUS_SUFFIX,
        MANUAL_START_DEPENDENCY_STATUS_SUFFIX,
    ]
    .iter()
    .any(|suffix| generated.len() > suffix.len() && generated.ends_with(suffix))
    {
        &prompt[..start]
    } else {
        prompt
    }
}

pub const IDLE_ROOT_PROMPT: &str = "Observe the current task, worktree, and GitHub state and continue toward the delivery target. Adopt out-of-band progress. If checks or another external operation are pending, report what you are waiting for. Ask a specific human question only if a necessary decision or external failure requires it. If progress needs a person to act first, ask that person as a human question instead of reporting the same state again.";

/// TypeScript `withCurrentDependencyStatus`.
pub fn with_current_dependency_status(
    prompt: &str,
    dependencies: &[DependencyRow],
    manual_start: bool,
) -> String {
    let base = without_current_dependency_status(prompt);
    if dependencies.is_empty() {
        return base.to_owned();
    }
    let list = dependencies
        .iter()
        .map(DependencyRow::describe)
        .collect::<Vec<_>>()
        .join(", ");
    let suffix = if manual_start {
        MANUAL_START_DEPENDENCY_STATUS_SUFFIX
    } else {
        DEPENDENCY_STATUS_SUFFIX
    };
    format!("{base}{DEPENDENCY_STATUS_PREFIX}{list}{suffix}")
}

use super::advisor_bridge::AdvisorRole;
use crate::http::contracts::task_reads::WorkerAssignmentPurpose;
pub(crate) fn worker_replacement_prompt(
    reason: &str,
    handoff: Option<&String>,
    latest_result: Option<&str>,
    previous_handoff: Option<&str>,
    assignment_prompt: &str,
) -> (String, String) {
    let result = latest_result
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|value| value["text"].as_str().map(ToOwned::to_owned))
        .unwrap_or_else(|| {
            if latest_result.is_some() {
                String::new()
            } else {
                "No completed Worker result exists.".into()
            }
        });
    let result_units = result.encode_utf16().collect::<Vec<_>>();
    let excerpt =
        String::from_utf16_lossy(&result_units[result_units.len().saturating_sub(12_000)..]);
    let handoff = [
            format!("Reason for replacement: {}", reason),
            handoff.filter(|text| !text.is_empty()).map(|text| format!("Additional direction:\n{text}")).unwrap_or_default(),
            format!("Latest Worker result (verify its claims against source and command evidence):\n{excerpt}"),
            "Inspect the preserved worktree, branch, and current Git status. Preserve existing commits and uncommitted work. Finish the remaining assignment and its checks. Report exact verification and the resulting commit. Use a different approach if the previous attempts did not advance the assignment.".into(),
        ].into_iter().filter(|text| !text.is_empty()).collect::<Vec<_>>().join("\n\n");
    let previous_suffix = previous_handoff.map(|text| format!("\n\nFresh Worker handoff:\n{text}"));
    let saved_assignment = previous_suffix
        .as_deref()
        .and_then(|suffix| assignment_prompt.strip_suffix(suffix))
        .unwrap_or(assignment_prompt);
    let prompt = format!("{saved_assignment}\n\nFresh Worker handoff:\n{handoff}");
    (handoff, prompt)
}
fn js_suffix(text: &str, size: usize) -> String {
    let units = text.encode_utf16().collect::<Vec<_>>();
    String::from_utf16_lossy(&units[units.len().saturating_sub(size)..])
}

fn outcome_text_owned(observation: &str) -> String {
    serde_json::from_str::<Value>(observation)
        .ok()
        .and_then(|value| {
            value
                .get("text")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| observation.to_owned())
}

pub(crate) fn replacement_delegates(rows: &super::persistence::RootObservationRows) -> String {
    rows.sessions
        .iter()
        .filter(|session| session.kind == SessionKind::Worker && session.current)
        .map(|session| {
            let id = &session.id;
            // TypeScript `ORDER BY created_at DESC, id DESC LIMIT 1`; the rows are in that order ascending.
            let latest = rows.turns.iter().rfind(|turn| turn.session_id == *id);
            let assignment = latest.map_or("", |turn| turn.prompt_text.as_str());
            let result = latest.and_then(|turn| turn.terminal_observation.as_deref());
            format!(
                "Session {id}, {}, {}. Latest assignment/turn {} ({}):\n{}\nLatest result: {}",
                session.advisor_role.map_or("Worker", AdvisorRole::as_str),
                session.lifecycle,
                latest.map_or("none", |turn| turn.id.as_str()),
                latest.map_or("none", |turn| turn.status.as_str()),
                js_suffix(assignment, 5000),
                result
                    .map(|raw| js_suffix(&outcome_text_owned(raw), 4000))
                    .unwrap_or_else(|| "pending".into())
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}
pub(crate) fn replacement_outcome(raw: &str) -> String {
    js_suffix(&outcome_text_owned(raw), 3000)
}
pub(crate) struct CoordinatorHandoff<'a> {
    pub status: TaskStatus,
    pub worktree: Option<&'a str>,
    pub pull_request: Option<&'a str>,
    pub workflow_state: &'a str,
    pub pending_question: String,
    pub messages: &'a [String],
    pub earlier_directions: String,
    pub delegates: String,
    pub outcomes: String,
    pub handoff: &'a str,
}
pub(crate) fn coordinator_replacement_prompt(
    initial_prompt: &str,
    input: CoordinatorHandoff<'_>,
) -> (String, String) {
    let CoordinatorHandoff {
        status,
        worktree,
        pull_request,
        workflow_state,
        pending_question,
        messages,
        earlier_directions,
        delegates,
        outcomes,
        handoff,
    } = input;
    let handoff_text = [
            "Fresh Coordinator handoff. Continue this task from current authoritative Git, GitHub, native session, and task state. Do not replay an admitted old turn. Continue existing delegates and do not repeat completed assignments.".into(),
            format!("Current task state: {status}. Worktree: {}. Pull request: {}. Workflow state: {}.",worktree.unwrap_or("none"),pull_request.unwrap_or("none"),workflow_state),
            pending_question,
            format!("Previously accepted human answers and notes, in order:\n{}",if messages.is_empty() { "None recorded.".into() } else { messages.join("\n\n") }),
            format!("Earlier additional directions from the user, in order:\n{}",if earlier_directions.is_empty() { "None recorded.".into() } else { earlier_directions }),
            format!("Current delegate assignments and results:\n{}",if delegates.is_empty() { "No current delegates.".into() } else { delegates }),
            format!("Recent Coordinator outcomes:\n{}",if outcomes.is_empty() { "None recorded.".into() } else { outcomes }),
            if handoff.is_empty() { String::new() } else { format!("Additional direction from the user:\n{handoff}") },
        ].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n\n");
    let prompt = format!("{initial_prompt}\n\n{handoff_text}");
    (handoff_text, prompt)
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct PendingQuestion {
    pub id: String,
    pub text: String,
    pub options: Value,
}

pub(crate) fn pending_replacement_questions(
    unanswered: &[PendingQuestion],
    resume: bool,
    status: TaskStatus,
) -> String {
    if unanswered.is_empty() {
        String::new()
    } else {
        let items = unanswered
            .iter()
            .map(|pending| {
                format!(
                    "Question {}:\n{}\nOptions: {}",
                    pending.id,
                    pending.text,
                    js_json::stringify(&pending.options)
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        let guidance = if resume {
            "The user authorized resuming with a new Coordinator. Resolve a provider failure if possible; ask the user if a real decision is still necessary."
        } else if status == TaskStatus::WaitingHuman {
            "The task stays paused until the user answers its current decision."
        } else {
            "The task is active. Reassess these questions and ask the user if a decision is still necessary."
        };
        format!(
            "Questions without an accepted answer:\n{items}\nThese questions have NOT been answered. {guidance}"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn role_prompts_allow_branch_progress_and_preserve_worker_check_time() {
        use crate::runtimes::{
            codex::role_prompt,
            task_harness::{TaskRole, WorkerPurpose, WorkflowLaunch},
        };
        for prompt in [
            role_prompt::ROOT_STANDARD,
            role_prompt::worker_standard_role(WorkerPurpose::Implementation),
        ] {
            assert!(prompt.contains("captured starting SHA records provenance; it does not permanently freeze the branch"));
            assert!(
                !prompt.contains("Work only on the captured task branch and starting revision")
            );
            assert!(
                prompt.contains("Never force-push the main or base branch, or any shared branch")
            );
        }
        for direct in [false, true] {
            for purpose in [WorkerPurpose::Implementation, WorkerPurpose::Verification] {
                let prompt = WorkflowLaunch {
                    direct,
                    ..Default::default()
                }
                .role_prompt(TaskRole::Worker(purpose));
                assert_eq!(prompt.matches("For builds, test runs, and configured verification commands, set a 30-minute shell timeout, or the tool maximum if lower. Normal completion ends the command immediately.").count(), 1);
                if purpose == WorkerPurpose::Implementation {
                    for text in [
                        "own the design and implementation choices within that assignment",
                        "routine internal seams, fixture corrections, and tests",
                        "Continue until the complete assignment and its necessary checks are done",
                    ] {
                        assert!(prompt.contains(text));
                    }
                    for text in [
                        "Return missing design decisions",
                        "Coordinator owns planning, design decisions",
                        "Do not take over planning",
                    ] {
                        assert!(!prompt.contains(text));
                    }
                }
            }
        }
    }

    #[test]
    fn standard_prompt_includes_intent_and_live_dependencies() {
        let mut control = TaskControlRow::fixture();
        control.objective = "Complete the change".into();
        control.delivery_intent.head_branch = "task".into();
        let context = json!({"configuration":{"visualEvidence":"off"},"images":[]});
        let prompt = initial_coordinator_prompt(
            &control,
            &context,
            &[DependencyRow {
                id: "first".into(),
                title: "Prior task".into(),
                status: TaskStatus::Active,
            }],
        );
        assert_eq!(prompt, include_str!("root_standard_initial_example.txt"));
    }

    #[test]
    fn planned_worker_assignment_keeps_source_sections() {
        let criteria = vec!["The button changes".to_owned()];
        let text = compose_worker_assignment(&WorkerAssignmentText {
            mode: "planned",
            purpose: "implementation",
            plan: Some("Make the update"),
            acceptance_criteria: &criteria,
            instruction: "Implement the plan.",
            visual_evidence: "off",
            run_project_tests: true,
            verification_range: None,
            advisor_report: None,
        })
        .unwrap();
        assert_eq!(text, include_str!("root_worker_assignment_example.txt"));
        let prompt = worker_prompt("planned", "implementation", &text).unwrap();
        assert!(prompt.ends_with(&format!("\n\nAssignment:\n{text}")));
    }

    fn range() -> crate::coordination::workflows::ReviewRange {
        crate::coordination::workflows::ReviewRange {
            base_sha: "a".repeat(40),
            head_sha: "b".repeat(40),
            files: vec!["src/a.ts".into(), "src/b.ts".into()],
            commits: vec!["b".repeat(40)],
            patch_digest: None,
        }
    }

    #[test]
    fn repair_without_project_tests_uses_pull_request_ci_as_verification() {
        let mut control = TaskControlRow::fixture();
        control.workflow = Workflow::RefinePullRequest;
        control.delivery_intent.pull_request_number = Some(7);
        let rater = |configuration: &Value| {
            compose_advisor_assignment(&AdvisorAssignment {
                role: "rater",
                target_model: None,
                objective: "Repair it",
                configuration,
                visual_evidence: "off",
                repository: "owner/repo",
                head_branch: "feature",
                base_branch: "main",
                pull_request_number: Some(7),
                range: &range(),
                evidence_directory: "/tmp/evidence",
                attachments: &[],
                brief: None,
                prior_findings: None,
                repair_evidence: None,
                review_round: None,
                prior_ratings: None,
            })
        };
        let skipped = json!({"runProjectTests":false,"verificationCommand":"pnpm check"});
        for prompt in [
            initial_coordinator_prompt(
                &control,
                &json!({"configuration": skipped, "images": []}),
                &[],
            ),
            rater(&skipped),
        ] {
            assert!(prompt.contains("Local project checks are not required. The pull request's CI is the verification evidence. Missing local check output is not missing verification."), "{prompt}");
        }
        let required = json!({"runProjectTests":true,"verificationCommand":"pnpm check"});
        for prompt in [
            initial_coordinator_prompt(
                &control,
                &json!({"configuration": required, "images": []}),
                &[],
            ),
            rater(&required),
        ] {
            assert!(!prompt.contains("The pull request's CI is the verification evidence"));
            assert!(prompt.contains("runProjectTests=true and a configured verificationCommand each name required coverage."));
        }
    }

    #[test]
    fn workflow_prompts_match_pinned_typescript_bytes() {
        let mut control = TaskControlRow::fixture();
        control.objective = "Repair it".into();
        control.delivery_target = crate::tasks::control::DeliveryTarget::Merged;
        control.delivery_intent.head_branch = "feature".into();
        control.delivery_intent.pull_request_number = Some(7);
        control.workflow = Workflow::RefinePullRequest;
        let context = json!({"configuration":{"visualEvidence":"capture"},"images":[]});
        let dependency = DependencyRow {
            id: "task_dep".into(),
            title: "Dep".into(),
            status: TaskStatus::Active,
        };
        assert_eq!(
            initial_coordinator_prompt(&control, &context, &[dependency]),
            include_str!("prompts/example_initial_refine.txt")
        );
        let draft_target = include_str!("prompts/workflow_refine_pull_request_draft_target.txt");
        assert!(!initial_coordinator_prompt(&control, &context, &[]).contains(draft_target));
        let review_only = TaskControlRow {
            delivery_target: crate::tasks::control::DeliveryTarget::PullRequestDraft,
            ..control.clone()
        };
        let prompt = initial_coordinator_prompt(&review_only, &context, &[]);
        assert!(prompt.contains(&format!(
            "{}\n\n{draft_target}",
            include_str!("prompts/workflow_refine_pull_request.txt")
        )));
        assert!(draft_target.contains("Do not request review and do not merge."));
        let range = range();
        let attachments = [
            crate::coordination::workflow_evidence::ManifestAttachment {
                artifact_id: "img_1".into(),
                path: Some("attachments/img_1.png".into()),
                error: None,
            },
            crate::coordination::workflow_evidence::ManifestAttachment {
                artifact_id: "img_2".into(),
                path: None,
                error: Some("gone".into()),
            },
        ];
        let findings = ["src/a.ts: bug".to_owned()];
        let repairs = ["Turn t1: fixed".to_owned()];
        let rater = compose_advisor_assignment(&AdvisorAssignment {
            role: "rater",
            target_model: None,
            objective: "Repair it",
            configuration: &json!({"runProjectTests":true}),
            visual_evidence: "off",
            repository: "owner/repo",
            head_branch: "feature",
            base_branch: "main",
            pull_request_number: Some(7),
            range: &range,
            evidence_directory: "/tmp/evidence_1",
            attachments: &attachments,
            brief: None,
            prior_findings: Some(&findings),
            repair_evidence: Some(&repairs),
            review_round: None,
            prior_ratings: None,
        });
        assert_eq!(rater, include_str!("prompts/example_advisor_rater.txt"));
        let empty = crate::coordination::workflows::ReviewRange {
            files: vec![],
            commits: vec![],
            ..range.clone()
        };
        let reviewer = compose_advisor_assignment(&AdvisorAssignment {
            role: "reviewer",
            target_model: None,
            objective: "Build it",
            configuration: &json!({}),
            visual_evidence: "required",
            repository: "owner/repo",
            head_branch: "task",
            base_branch: "main",
            pull_request_number: None,
            range: &empty,
            evidence_directory: "/tmp/evidence_2",
            attachments: &[],
            brief: Some("Plan and criteria"),
            prior_findings: None,
            repair_evidence: None,
            review_round: None,
            prior_ratings: None,
        });
        assert_eq!(
            reviewer,
            include_str!("prompts/example_advisor_reviewer.txt")
        );
        let criteria = ["One".to_owned(), "Two".to_owned()];
        let repair = compose_worker_assignment(&WorkerAssignmentText {
            mode: "planned",
            purpose: "implementation",
            plan: Some("Fix"),
            acceptance_criteria: &criteria,
            instruction: "Do it",
            visual_evidence: "capture",
            run_project_tests: true,
            verification_range: Some((&range.base_sha, &range.head_sha)),
            advisor_report: Some(("Rater", "Rated 7")),
        })
        .unwrap();
        assert_eq!(
            repair,
            include_str!("prompts/example_worker_assignment_rater.txt")
        );
        let checks = ["Checks pass".to_owned()];
        let direct = compose_worker_assignment(&WorkerAssignmentText {
            mode: "direct",
            purpose: "verification",
            plan: None,
            acceptance_criteria: &checks,
            instruction: "Run checks",
            visual_evidence: "off",
            run_project_tests: true,
            verification_range: Some((&range.base_sha, &range.head_sha)),
            advisor_report: None,
        })
        .unwrap();
        assert_eq!(
            direct,
            include_str!("prompts/example_worker_assignment_direct_verification.txt")
        );
    }

    #[test]
    fn result_wakes_match_pinned_typescript_bytes() {
        let result = |state, text, verification_range| WorkerResult {
            turn_id: "t1",
            state,
            text,
            verification_range,
        };
        let cases = [
            (
                worker_result_wake(
                    Workflow::IndependentReview,
                    "r1",
                    &result("completed", "  done  ", Some((true, None))),
                    "verification",
                ),
                include_str!("prompts/example_wake_worker_review_verification_valid.txt"),
            ),
            (
                worker_result_wake(
                    Workflow::RefinePullRequest,
                    "r1",
                    &result("error", "", Some((false, Some("moved")))),
                    "verification",
                ),
                include_str!("prompts/example_wake_worker_refine_verification_invalid.txt"),
            ),
            (
                worker_result_wake(
                    Workflow::CompetingPlans,
                    "r1",
                    &result("completed", "built", None),
                    "implementation",
                ),
                include_str!("prompts/example_wake_worker_plans_implementation.txt"),
            ),
            (
                worker_result_wake(
                    Workflow::DirectBuild,
                    "r1",
                    &result("completed", "checked", None),
                    "verification",
                ),
                include_str!("prompts/example_wake_worker_direct_verification_missing.txt"),
            ),
            (
                worker_result_wake(
                    Workflow::Standard,
                    "r1",
                    &result("completed", "checked", Some((true, None))),
                    "verification",
                ),
                include_str!("prompts/example_wake_worker_standard_verification_valid.txt"),
            ),
            (
                advisor_result_wake(
                    "reviewer",
                    "r2",
                    Some("turn-rev"),
                    true,
                    "Approved with 0 blocking finding(s); verification passed.",
                    "{\"state\":\"completed\"}",
                ),
                include_str!("prompts/example_wake_advisor_reviewer_valid.txt"),
            ),
            (
                advisor_result_wake("rater", "r2", Some("turn-bad"), false, "bad json", "{}"),
                include_str!("prompts/example_wake_advisor_rater_invalid.txt"),
            ),
            (
                advisor_result_wake("planner_b", "r2", Some("turn-plan"), true, "Plan", "{}"),
                include_str!("prompts/example_wake_advisor_planner_valid.txt"),
            ),
        ];
        for (actual, expected) in cases {
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn disabled_project_tests_prohibit_local_suite_for_coordinator_worker_and_advisors() {
        let skipped = json!({"runProjectTests": false, "visualEvidence": "off"});
        let enabled = json!({"runProjectTests": true, "visualEvidence": "off"});
        for workflow in [
            Workflow::Standard,
            Workflow::DirectBuild,
            Workflow::IndependentReview,
            Workflow::RefinePullRequest,
        ] {
            let mut control = TaskControlRow::fixture();
            control.workflow = workflow;
            let without_tests = initial_coordinator_prompt(
                &control,
                &json!({"configuration": skipped, "images": []}),
                &[],
            );
            assert!(
                without_tests.contains("Do not run the repository's test suite locally"),
                "workflow {workflow:?} prompt missing prohibition: {without_tests}"
            );
            let with_tests = initial_coordinator_prompt(
                &control,
                &json!({"configuration": enabled, "images": []}),
                &[],
            );
            assert!(
                !with_tests.contains("Do not run the repository's test suite locally"),
                "workflow {workflow:?} prompt should not prohibit local tests when enabled"
            );
        }

        let criteria = ["Done".to_owned()];
        let worker_without_tests = compose_worker_assignment(&WorkerAssignmentText {
            mode: "direct",
            purpose: "implementation",
            plan: None,
            acceptance_criteria: &criteria,
            instruction: "Ship it.",
            visual_evidence: "off",
            run_project_tests: false,
            verification_range: None,
            advisor_report: None,
        })
        .unwrap();
        assert!(worker_without_tests.contains("Project tests:\nProject tests are off"));
        assert!(worker_without_tests.contains("Never run the repository's test suite locally"));

        let worker_with_tests = compose_worker_assignment(&WorkerAssignmentText {
            mode: "direct",
            purpose: "implementation",
            plan: None,
            acceptance_criteria: &criteria,
            instruction: "Ship it.",
            visual_evidence: "off",
            run_project_tests: true,
            verification_range: None,
            advisor_report: None,
        })
        .unwrap();
        assert!(!worker_with_tests.contains("Project tests:"));

        for role in ["reviewer", "rater"] {
            let advisor = compose_advisor_assignment(&AdvisorAssignment {
                role,
                target_model: None,
                objective: "Check it",
                configuration: &skipped,
                visual_evidence: "off",
                repository: "owner/repo",
                head_branch: "feature",
                base_branch: "main",
                pull_request_number: Some(7),
                range: &range(),
                evidence_directory: "/tmp/evidence",
                attachments: &[],
                brief: None,
                prior_findings: None,
                repair_evidence: None,
                review_round: None,
                prior_ratings: None,
            });
            assert!(
                advisor.contains("runProjectTests is false")
                    && advisor.contains("not be run locally")
                    || advisor.contains("Do not run the repository's test suite locally"),
                "advisor {role} prompt missing no-local-tests policy: {advisor}"
            );
        }
    }

    #[test]
    fn advisor_prompt_calibration_matches_only_astra_review_roles() {
        for model in [
            "gpt-6-astra",
            "gpt-6.2-astra",
            "gpt-6.3-astra",
            "openai/gpt-6.3-astra",
            "openai/gpt-6.3-astra:high",
            "GPT-6.3-ASTRA",
            "astra",
        ] {
            for role in ["rater", "reviewer"] {
                let cal = advisor_prompt_calibration(role, Some(model))
                    .unwrap_or_else(|| panic!("expected calibration for {role}/{model}"));
                assert_eq!(cal.key, "astra-review-v1");
                assert!(cal.text.contains("Model calibration"));
            }
            for role in ["planner_a", "planner_b"] {
                assert_eq!(
                    advisor_prompt_calibration(role, Some(model)),
                    None,
                    "planner role {role} should not receive review calibration for {model}"
                );
            }
        }
        for model in [
            None,
            Some(""),
            Some("   "),
            Some("fable"),
            Some("claude-fable-5-1"),
            Some("claude-fable-5-2"),
            Some("claude-opus-5-5"),
            Some("gpt-6-sol"),
            Some("mastra-1"),
            Some("astronomy-7b"),
            Some("astra/claude-fable-5-2"),
        ] {
            for role in ["rater", "reviewer", "planner_a", "planner_b"] {
                assert_eq!(
                    advisor_prompt_calibration(role, model),
                    None,
                    "unexpected calibration for {role}/{model:?}"
                );
            }
        }
    }

    #[test]
    fn non_astra_models_keep_advisor_prompts_byte_for_byte_identical() {
        let range = range();
        let attachments = [
            crate::coordination::workflow_evidence::ManifestAttachment {
                artifact_id: "img_1".into(),
                path: Some("attachments/img_1.png".into()),
                error: None,
            },
            crate::coordination::workflow_evidence::ManifestAttachment {
                artifact_id: "img_2".into(),
                path: None,
                error: Some("gone".into()),
            },
        ];
        let findings = ["src/a.ts: bug".to_owned()];
        let repairs = ["Turn t1: fixed".to_owned()];
        for model in [
            None,
            Some("fable"),
            Some("claude-fable-5-1"),
            Some("claude-fable-5-2"),
            Some("gpt-6-sol"),
        ] {
            let rater = compose_advisor_assignment(&AdvisorAssignment {
                role: "rater",
                target_model: model,
                objective: "Repair it",
                configuration: &json!({"runProjectTests":true}),
                visual_evidence: "off",
                repository: "owner/repo",
                head_branch: "feature",
                base_branch: "main",
                pull_request_number: Some(7),
                range: &range,
                evidence_directory: "/tmp/evidence_1",
                attachments: &attachments,
                brief: None,
                prior_findings: Some(&findings),
                repair_evidence: Some(&repairs),
                review_round: None,
                prior_ratings: None,
            });
            assert_eq!(
                rater,
                include_str!("prompts/example_advisor_rater.txt"),
                "rater prompt drifted for model {model:?}"
            );
            let empty = crate::coordination::workflows::ReviewRange {
                files: vec![],
                commits: vec![],
                ..range.clone()
            };
            let reviewer = compose_advisor_assignment(&AdvisorAssignment {
                role: "reviewer",
                target_model: model,
                objective: "Build it",
                configuration: &json!({}),
                visual_evidence: "required",
                repository: "owner/repo",
                head_branch: "task",
                base_branch: "main",
                pull_request_number: None,
                range: &empty,
                evidence_directory: "/tmp/evidence_2",
                attachments: &[],
                brief: Some("Plan and criteria"),
                prior_findings: None,
                repair_evidence: None,
                review_round: None,
                prior_ratings: None,
            });
            assert_eq!(
                reviewer,
                include_str!("prompts/example_advisor_reviewer.txt"),
                "reviewer prompt drifted for model {model:?}"
            );
        }
    }

    #[test]
    fn astra_review_roles_include_calibration_and_support_mid_turn_recalibration() {
        let range = range();
        let config = json!({"runProjectTests":true});
        let compose = |role: &str, model: Option<&str>| {
            compose_advisor_assignment(&AdvisorAssignment {
                role,
                target_model: model,
                objective: "Repair it",
                configuration: &config,
                visual_evidence: "off",
                repository: "owner/repo",
                head_branch: "feature",
                base_branch: "main",
                pull_request_number: Some(7),
                range: &range,
                evidence_directory: "/tmp/evidence",
                attachments: &[],
                brief: (role == "reviewer").then_some("Plan and criteria"),
                prior_findings: None,
                repair_evidence: None,
                review_round: None,
                prior_ratings: None,
            })
        };
        let calibration = include_str!("prompts/calibration_astra_review.txt").trim();
        for role in ["rater", "reviewer"] {
            let fable = compose(role, Some("claude-fable-5-2"));
            let astra = compose(role, Some("gpt-6.3-astra"));
            assert!(!fable.contains(calibration));
            assert!(astra.contains(calibration));
            assert!(
                astra.find(calibration).unwrap() < astra.find("\n\nObjective:\n").unwrap(),
                "calibration must sit inside the Role section before Objective"
            );
            // Mid-turn swap Astra -> Fable restores exact Fable bytes, and Fable -> Astra restores exact Astra bytes.
            assert_eq!(
                recalibrate_advisor_assignment(&astra, role, Some("claude-fable-5-2")),
                fable
            );
            assert_eq!(
                recalibrate_advisor_assignment(&fable, role, Some("openai/gpt-6.3-astra")),
                astra
            );
            assert_eq!(
                recalibrate_advisor_assignment(&astra, role, Some("gpt-6.3-astra")),
                astra
            );
        }
        // Planners stay untouched even on Astra.
        assert_eq!(
            compose("planner_a", Some("gpt-6.3-astra")),
            compose("planner_a", Some("claude-fable-5-2"))
        );

        let base_input =
            json!({"kind":"advisor","role":"rater","evidenceSha256":"abc"}).to_string();
        let with_cal = recalibrate_advisor_workflow_input(
            Some(base_input.clone()),
            "rater",
            Some("gpt-6.3-astra"),
        )
        .unwrap();
        let parsed: Value = serde_json::from_str(&with_cal).unwrap();
        assert_eq!(parsed["promptCalibration"], "astra-review-v1");
        let without_cal =
            recalibrate_advisor_workflow_input(Some(with_cal), "rater", Some("claude-fable-5-2"))
                .unwrap();
        let parsed: Value = serde_json::from_str(&without_cal).unwrap();
        assert!(parsed.get("promptCalibration").is_none());
    }

    #[test]
    fn read_only_role_prompts_allow_read_only_shell_inspection_when_no_file_tool_exists() {
        for prompt in [
            ADVISOR_ROLE_PROMPT,
            ROOT_WORKFLOW_ROLE_PROMPT,
            COORDINATOR_SYSTEM_PROMPT,
        ] {
            assert!(!prompt.contains("Do not edit, run commands"));
            assert!(!prompt.contains("Do not edit files, run shell commands"));
            assert!(prompt.contains("Do not edit files, run builds, tests, or mutating commands"));
            assert!(prompt.contains(
                "if this runtime only inspects local files through a read-only shell, use read-only commands strictly to read source, Git state, and supplied evidence."
            ));
        }
    }

    #[test]
    fn coordinator_prompts_keep_file_and_search_tools_inside_task_worktree() {
        let context = json!({"configuration":{"visualEvidence":"off"},"images":[]});
        for workflow in [
            Workflow::Standard,
            Workflow::DirectBuild,
            Workflow::IndependentReview,
            Workflow::CompetingPlans,
            Workflow::RefinePullRequest,
            Workflow::ApproveThenBuild,
        ] {
            let mut control = TaskControlRow::fixture();
            control.workflow = workflow;
            let prompt = initial_coordinator_prompt(&control, &context, &[]);
            assert!(
                prompt.contains("Read, Glob, Grep"),
                "workflow {workflow:?} prompt missing tool list"
            );
            assert!(
                prompt.contains("task_<id>/"),
                "workflow {workflow:?} prompt missing worktree path boundary"
            );
            assert!(
                prompt.contains("shared repos/ directory")
                    && prompt.contains("parent worktrees/ directory"),
                "workflow {workflow:?} prompt missing forbidden parent/shared directories"
            );
        }
    }

    #[test]
    fn refine_loop_pause_copy_follows_ste_rules_for_all_reasons() {
        let rounds = vec![
            RefineRoundRecord {
                round: 1,
                turn_id: "t1".into(),
                head_sha: "b".repeat(40),
                rating: 8,
                verification: "passed".into(),
                blocking_findings: vec!["src/a.rs:10: missing guard".into()],
                finding_signatures: vec!["src/a.rs: missing guard".into()],
                recorded_at: "2026-10-01T12:00:00.000Z".into(),
            },
            RefineRoundRecord {
                round: 2,
                turn_id: "t2".into(),
                head_sha: "c".repeat(40),
                rating: 8,
                verification: "passed".into(),
                blocking_findings: vec![],
                finding_signatures: vec![],
                recorded_at: "2026-10-01T12:05:00.000Z".into(),
            },
        ];
        for reason in [
            RefineLoopBreakReason::ScorePlateau,
            RefineLoopBreakReason::Oscillation,
            RefineLoopBreakReason::RepeatedFindings,
            RefineLoopBreakReason::GuidedRoundExhausted,
        ] {
            let question = refine_loop_pause_question(reason, &rounds);
            assert!(question.lines().next().unwrap().ends_with('?'));
            assert!(question.contains(
                "Suplex keeps the worktree, the branch, the commits, and the review history."
            ));
            assert!(
                question.contains("- Round 1: 8/10 (verification: passed, 1 blocking finding)")
            );
            assert!(
                question.contains("- Round 2: 8/10 (verification: passed, 0 blocking findings)")
            );
            assert!(question.contains("None reported."));
            for forbidden in ["—", ";", "…", "...", "don't", "didn't", "won't", "can't"] {
                assert!(!question.contains(forbidden), "{reason:?}: {question}");
            }
        }
        let options = refine_loop_pause_options();
        let list = options.as_array().unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!(list[0]["label"], ACCEPT_CURRENT_LABEL);
        assert_eq!(list[1]["label"], ONE_MORE_ROUND_LABEL);
        assert_eq!(list[2]["label"], CANCEL_TASK_LABEL);
    }
}
