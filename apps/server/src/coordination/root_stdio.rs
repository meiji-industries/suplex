//! Authenticated stdio MCP transport for implemented Standard Root operations.

use std::{collections::HashSet, path::PathBuf};

use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ListToolsResult,
        PaginatedRequestParams, ServerConfig, Tool,
    },
    service::RequestContext,
};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, json};

use crate::{
    delivery::{self, DeliveryOperation},
    http::contracts::task_reads::{WorkerAssignmentMode, WorkerAssignmentPurpose},
    http::contracts::typed::tasks::TaskWorkerReplacementBody,
    identity::auth::js_trim,
    platform::database::{OpenMode, SuplexDatabase},
};

use crate::tasks::response::HumanQuestionOption;

use super::{
    advisor_bridge::AdvisorRole,
    root_bridge::{self, RootIdentity},
    root_controller::{self, WorkerAssignment, WorkerEvidenceRequest},
    root_session_store,
    worker_evidence::{EvidenceField, EvidencePosition, EvidenceQuery},
    workflows::Workflow,
};

pub struct RootBridgeServer {
    root: RootIdentity,
    database_path: PathBuf,
    artifact_root: PathBuf,
}

enum RootCall {
    Observe,
    RerunFailedChecks(u64),
    ReadImage(String),
    ReadWorkerEvidence(WorkerEvidenceRequest),
    DelegateWorker(WorkerAssignment),
    DelegateAdvisor {
        role: AdvisorRole,
        brief: Option<String>,
    },
    DelegatePlanners,
    ReplaceWorker(TaskWorkerReplacementBody),
    RequestDelivery {
        operation: DeliveryOperation,
        expected_head: Option<String>,
        review: Option<delivery::inspection::ReviewRange>,
        pull_request_title: Option<String>,
        pull_request_body: Option<String>,
    },
    AskHuman {
        question: String,
        options: Value,
    },
    RequestPlanApproval(String),
    StopTask,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum WireCall {
    Observe(Empty),
    RerunFailedChecks {
        #[serde(rename = "runId")]
        run_id: u64,
    },
    ReadImage {
        #[serde(rename = "artifactId")]
        artifact_id: String,
    },
    ReadWorkerEvidence(WorkerEvidenceInput),
    DelegateWorker(Box<WorkerInput>),
    DelegateAdvisor {
        role: AdvisorRole,
        #[serde(default, deserialize_with = "present")]
        brief: Option<String>,
    },
    DelegatePlanners(Empty),
    ReplaceWorker {
        #[serde(rename = "sessionId")]
        session_id: String,
        reason: String,
        #[serde(default, deserialize_with = "present")]
        handoff: Option<String>,
    },
    RequestDelivery(DeliveryInput),
    AskHuman {
        question: String,
        options: Vec<HumanQuestionOption>,
    },
    RequestPlanApproval {
        plan: String,
    },
    StopTask(Empty),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerInput {
    #[serde(default, deserialize_with = "present")]
    plan: Option<String>,
    #[serde(rename = "acceptanceCriteria")]
    acceptance_criteria: Vec<String>,
    instruction: String,
    #[serde(default = "planned")]
    mode: WorkerAssignmentMode,
    #[serde(default = "implementation")]
    purpose: WorkerAssignmentPurpose,
    #[serde(rename = "advisorTurnId", default, deserialize_with = "present")]
    advisor_turn_id: Option<String>,
    #[serde(rename = "candidateTurnIds", default, deserialize_with = "present")]
    candidate_turn_ids: Option<[String; 2]>,
    #[serde(rename = "advisorSessionId", default, deserialize_with = "present")]
    advisor_session_id: Option<String>,
    #[serde(rename = "candidateSessionIds", default, deserialize_with = "present")]
    candidate_session_ids: Option<[String; 2]>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WorkerEvidenceInput {
    turn_id: String,
    #[serde(default, deserialize_with = "present")]
    tool_id: Option<String>,
    #[serde(default, deserialize_with = "present")]
    field: Option<EvidenceField>,
    #[serde(default, deserialize_with = "present")]
    position: Option<EvidencePosition>,
    #[serde(default, deserialize_with = "present")]
    cursor: Option<String>,
    #[serde(default, deserialize_with = "js_positive_integer")]
    max_characters: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DeliveryInput {
    operation: DeliveryOperation,
    #[serde(default, deserialize_with = "present")]
    expected_head: Option<String>,
    #[serde(default, deserialize_with = "present")]
    review: Option<DeliveryReview>,
    #[serde(default, deserialize_with = "present")]
    pull_request_title: Option<String>,
    #[serde(default, deserialize_with = "present")]
    pull_request_body: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DeliveryReview {
    base_sha: String,
    head_sha: String,
    files: Vec<String>,
    commits: Vec<String>,
    #[serde(default, deserialize_with = "present")]
    patch_digest: Option<String>,
}

fn planned() -> WorkerAssignmentMode {
    WorkerAssignmentMode::Planned
}

fn implementation() -> WorkerAssignmentPurpose {
    WorkerAssignmentPurpose::Implementation
}

fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

fn js_positive_integer<'de, D>(deserializer: D) -> Result<Option<usize>, D::Error>
where
    D: Deserializer<'de>,
{
    let number = f64::deserialize(deserializer)?;
    if !number.is_finite() || number.fract() != 0.0 || number < 0.0 || number > usize::MAX as f64 {
        return Err(serde::de::Error::custom("expected a nonnegative integer"));
    }
    Ok(Some(number as usize))
}

fn valid_sha(value: &str) -> bool {
    (40..=64).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn validate_delivery_extras(input: &DeliveryInput) -> Result<(), String> {
    if input.expected_head.as_deref().is_some_and(str::is_empty) {
        return Err("expectedHead: expected nonempty text".into());
    }
    if let Some(review) = &input.review {
        if !valid_sha(&review.base_sha)
            || !valid_sha(&review.head_sha)
            || review.files.iter().any(String::is_empty)
            || review.commits.iter().any(|sha| !valid_sha(sha))
        {
            return Err("review: invalid source revision or file".into());
        }
        let _ = &review.patch_digest;
    }
    if let Some(title) = &input.pull_request_title {
        let trimmed = js_trim(title);
        let length = trimmed.encode_utf16().count();
        if title.chars().any(|ch| ch <= '\u{1f}' || ch == '\u{7f}') || !(1..=120).contains(&length)
        {
            return Err("pullRequestTitle: invalid title".into());
        }
    }
    if let Some(body) = &input.pull_request_body {
        let trimmed = js_trim(body);
        if !(1..=20_000).contains(&trimmed.encode_utf16().count()) {
            return Err("pullRequestBody: invalid description".into());
        }
        let headings = ["## Summary", "## Why", "## Validation", "## Review notes"];
        let lines = trimmed.lines().collect::<Vec<_>>();
        let mut previous = None;
        for heading in headings {
            let position = lines
                .iter()
                .position(|line| *line == heading)
                .ok_or_else(|| "pullRequestBody: missing required headings".to_owned())?;
            if previous.is_some_and(|before| position <= before) {
                return Err("pullRequestBody: headings are out of order".into());
            }
            previous = Some(position);
        }
    }
    Ok(())
}

fn parse_call(mut input: Map<String, Value>) -> Result<RootCall, String> {
    input.remove("_meta");
    let call: WireCall =
        serde_json::from_value(Value::Object(input)).map_err(|error| error.to_string())?;
    match call {
        WireCall::Observe(_) => Ok(RootCall::Observe),
        WireCall::RerunFailedChecks { run_id } => {
            if run_id == 0 || run_id > 9_007_199_254_740_991 {
                return Err("runId: expected a positive safe integer".into());
            }
            Ok(RootCall::RerunFailedChecks(run_id))
        }
        WireCall::ReplaceWorker {
            session_id,
            reason,
            handoff,
        } => {
            let reason = js_trim(&reason).to_owned();
            if session_id.is_empty() || reason.is_empty() {
                return Err("Worker replacement requires sessionId and reason".into());
            }
            Ok(RootCall::ReplaceWorker(TaskWorkerReplacementBody {
                session_id,
                reason,
                handoff: handoff.map(|text| js_trim(&text).to_owned()),
                worker_profile_id: None,
            }))
        }
        WireCall::ReadImage { artifact_id } => {
            if !root_bridge::valid_opaque_id(&artifact_id) {
                return Err("Task image artifact id is invalid".into());
            }
            Ok(RootCall::ReadImage(artifact_id))
        }
        WireCall::ReadWorkerEvidence(input) => {
            if !root_bridge::valid_opaque_id(&input.turn_id)
                || input
                    .tool_id
                    .as_deref()
                    .is_some_and(|id| !root_bridge::valid_opaque_id(id))
            {
                return Err("Worker evidence turn or tool id is invalid".into());
            }
            let max_characters = input.max_characters.unwrap_or(12_000);
            if !(1_000..=20_000).contains(&max_characters) {
                return Err("maxCharacters: expected 1000 to 20000".into());
            }
            if input.tool_id.is_none() && (input.field.is_some() || input.position.is_some()) {
                return Err("field and position require toolId".into());
            }
            if let Some(cursor) = &input.cursor {
                if cursor.starts_with("field:") && input.tool_id.is_none() {
                    return Err("A field cursor requires toolId".into());
                }
                if cursor.starts_with("index:") && input.tool_id.is_some() {
                    return Err("An index cursor cannot select a tool field".into());
                }
                if input.tool_id.is_some() && input.position != Some(EvidencePosition::Head) {
                    return Err("A field cursor is valid only with position head".into());
                }
                let Some((prefix, value)) = cursor.split_once(':') else {
                    return Err("Worker evidence cursor is invalid".into());
                };
                if !matches!(prefix, "field" | "index")
                    || value.is_empty()
                    || !value.bytes().all(|byte| byte.is_ascii_digit())
                {
                    return Err("Worker evidence cursor is invalid".into());
                }
            }
            Ok(RootCall::ReadWorkerEvidence(WorkerEvidenceRequest {
                turn_id: input.turn_id,
                query: EvidenceQuery {
                    tool_id: input.tool_id,
                    field: input.field,
                    position: input.position,
                    cursor: input.cursor,
                    max_characters,
                },
            }))
        }
        WireCall::RequestDelivery(input) => {
            validate_delivery_extras(&input)?;
            Ok(RootCall::RequestDelivery {
                operation: input.operation,
                expected_head: input.expected_head,
                review: input
                    .review
                    .map(|review| delivery::inspection::ReviewRange {
                        base_sha: review.base_sha,
                        head_sha: review.head_sha,
                        files: review.files,
                        commits: review.commits,
                        patch_digest: review.patch_digest,
                    }),
                pull_request_title: input.pull_request_title,
                pull_request_body: input.pull_request_body,
            })
        }
        WireCall::DelegateWorker(input) => {
            let WorkerInput {
                plan,
                acceptance_criteria,
                instruction,
                mode,
                purpose,
                advisor_turn_id,
                candidate_turn_ids,
                advisor_session_id,
                candidate_session_ids,
            } = *input;
            if advisor_turn_id
                .as_deref()
                .is_some_and(|id| !root_bridge::valid_opaque_id(id))
                || advisor_session_id
                    .as_deref()
                    .is_some_and(|id| !root_bridge::valid_opaque_id(id))
                || candidate_turn_ids
                    .as_ref()
                    .is_some_and(|ids| ids.iter().any(|id| !root_bridge::valid_opaque_id(id)))
                || candidate_session_ids
                    .as_ref()
                    .is_some_and(|ids| ids.iter().any(|id| !root_bridge::valid_opaque_id(id)))
            {
                return Err("Worker Advisor reference is invalid".into());
            }
            let plan = plan.map(|plan| js_trim(&plan).to_owned());
            if plan.as_deref().is_some_and(str::is_empty) {
                return Err("plan: expected nonempty text".into());
            }
            let instruction = js_trim(&instruction).to_owned();
            let criteria = acceptance_criteria
                .into_iter()
                .map(|value| {
                    let text = js_trim(&value);
                    if text.is_empty() {
                        Err("acceptanceCriteria: expected nonempty text")
                    } else {
                        Ok(text.to_owned())
                    }
                })
                .collect::<Result<Vec<_>, _>>()?;
            if instruction.is_empty() || criteria.is_empty() {
                return Err("acceptanceCriteria and instruction are required".into());
            }
            if mode == WorkerAssignmentMode::Planned && plan.is_none() {
                return Err("A planned assignment requires the Coordinator's plan".into());
            }
            Ok(RootCall::DelegateWorker(WorkerAssignment {
                plan,
                acceptance_criteria: criteria,
                instruction,
                mode,
                purpose,
                advisor_turn_id,
                advisor_session_id,
                candidate_turn_ids,
                candidate_session_ids,
            }))
        }
        WireCall::DelegateAdvisor { role, brief } => {
            let brief = brief.map(|brief| js_trim(&brief).to_owned());
            if brief
                .as_deref()
                .is_some_and(|brief| brief.is_empty() || brief.encode_utf16().count() > 20_000)
            {
                return Err("brief: expected 1 to 20000 characters".into());
            }
            Ok(RootCall::DelegateAdvisor { role, brief })
        }
        WireCall::DelegatePlanners(_) => Ok(RootCall::DelegatePlanners),
        WireCall::StopTask(_) => Ok(RootCall::StopTask),
        WireCall::RequestPlanApproval { plan } => {
            let plan = js_trim(&plan).to_owned();
            if plan.is_empty() {
                return Err("plan: expected nonempty text".into());
            }
            Ok(RootCall::RequestPlanApproval(plan))
        }
        WireCall::AskHuman {
            question,
            mut options,
        } => {
            if question.is_empty() {
                return Err("question: expected nonempty text".into());
            }
            if !(2..=4).contains(&options.len()) {
                return Err("options: expected two to four choices".into());
            }
            let mut labels = HashSet::new();
            let mut recommended = 0;
            for option in &mut options {
                option.label = js_trim(&option.label).to_owned();
                option.description = js_trim(&option.description).to_owned();
                if option.label.is_empty() || option.description.is_empty() {
                    return Err("options: label and description must be nonempty".into());
                }
                let lower = option.label.to_lowercase();
                if lower == "other" || !labels.insert(lower) {
                    return Err("options: use unique labels; Suplex adds Other".into());
                }
                recommended += usize::from(option.recommended);
            }
            if recommended != 1 {
                return Err("options: provide exactly one recommended choice".into());
            }
            Ok(RootCall::AskHuman {
                question,
                options: serde_json::to_value(options).expect("typed question options"),
            })
        }
    }
}

#[cfg(test)]
fn tool() -> Tool {
    tool_for_workflow(None)
}

fn tool_for_workflow(workflow: Option<Workflow>) -> Tool {
    let allow_direct = matches!(workflow, None | Some(Workflow::DirectBuild));
    let advisor_roles: &[&str] = match workflow {
        None => &["reviewer", "planner_a", "planner_b", "rater"],
        Some(wf) => wf.definition().advisor_roles,
    };
    let has_advisors = !advisor_roles.is_empty();
    let has_reviewer = advisor_roles.contains(&"reviewer");
    let has_planners = matches!(workflow, None | Some(Workflow::CompetingPlans));
    let has_plan_approval = matches!(workflow, None | Some(Workflow::ApproveThenBuild));

    let mut kinds = vec![
        "observe",
        "rerun_failed_checks",
        "read_image",
        "read_worker_evidence",
        "delegate_worker",
    ];
    if has_advisors {
        kinds.push("delegate_advisor");
    }
    if has_planners {
        kinds.push("delegate_planners");
    }
    kinds.push("replace_worker");
    kinds.push("request_delivery");
    kinds.push("ask_human");
    if has_plan_approval {
        kinds.push("request_plan_approval");
    }
    kinds.push("stop_task");

    let mut kind_docs = vec![
        "Fields per kind. observe: no other fields. rerun_failed_checks: required runId (GitHub Actions workflow run ID). After diagnosing a retryable CI failure, retry failed jobs for the current task pull request. Read GitHub state after an uncertain result before retrying. Do not call or retry rerun_failed_checks when actions: write permission or ciRerunAvailable is reported unavailable; surface the missing Actions: Read & Write GitHub App permission to the user if CI reruns are necessary. read_image: required artifactId. read_worker_evidence: required turnId; optional toolId, field (input/output/error), position (head/tail), cursor, maxCharacters (1000..20000).".to_owned(),
    ];
    if allow_direct {
        kind_docs.push(
            "delegate_worker: required acceptanceCriteria, instruction; plan is required when mode is planned or omitted; optional mode (planned or direct; direct only for Direct build), purpose (implementation or verification), advisorTurnId (Pull request repair: the latest valid Rater report turn), candidateTurnIds (Combined planning: the Plan A and Plan B report turns), advisorSessionId and candidateSessionIds (legacy session forms).".to_owned(),
        );
    } else {
        kind_docs.push(
            "delegate_worker: required plan, acceptanceCriteria, instruction; mode must be planned (or omitted); optional purpose (implementation or verification), advisorTurnId (Pull request repair: the latest valid Rater report turn; omitted auto-attaches the latest valid Rater report), candidateTurnIds (Combined planning: the Plan A and Plan B report turns), advisorSessionId and candidateSessionIds (legacy session forms).".to_owned(),
        );
    }
    if has_advisors {
        let roles_list = advisor_roles.join(", ");
        if has_reviewer {
            kind_docs.push(format!(
                "delegate_advisor: required role ({roles_list}); optional brief (Reviewer only: your plan and acceptance criteria)."
            ));
        } else {
            kind_docs.push(format!("delegate_advisor: required role ({roles_list})."));
        }
    }
    if has_planners {
        kind_docs.push(
            "delegate_planners: no other fields; Combined planning reserves Plan A and Plan B together.".to_owned(),
        );
    }
    kind_docs.push(
        "replace_worker: required sessionId and reason; optional handoff. request_delivery: required operation; expectedHead and review are required for push_branch, create_or_adopt_pull_request, request_review, and merge_pull_request; pullRequestTitle and pullRequestBody create a pull request. ask_human: required question, options (2 to 4 items; every option must include label, description, and boolean recommended, with recommended: true on exactly one option).".to_owned(),
    );
    if has_plan_approval {
        kind_docs.push(
            "request_plan_approval: required plan; Approve then build only. Suplex shows the complete plan to the user and waits for approval or change requests.".to_owned(),
        );
    }
    kind_docs.push(
        "stop_task: no other fields. Cancels this task and ends this session. Call it only after the user chose to stop the task. Tell the user why in your message before the call. It publishes nothing and keeps the worktree and the pull request as they are.".to_owned(),
    );
    let kind_description = kind_docs.join(" ");

    let mode_schema = if allow_direct {
        json!({
            "type": "string",
            "enum": ["planned", "direct"],
            "description": "Worker assignment mode. Defaults to planned (requires plan). direct is allowed only for the Direct build workflow."
        })
    } else {
        json!({
            "type": "string",
            "enum": ["planned"],
            "description": "Worker assignment mode. Only planned mode is allowed for this workflow."
        })
    };

    let plan_description = match workflow {
        None => {
            "Coordinator plan. Required for delegate_worker when mode is planned or omitted (optional when mode is direct), and required for request_plan_approval."
        }
        Some(Workflow::DirectBuild) => {
            "Coordinator plan. Required for delegate_worker when mode is planned or omitted; optional when mode is direct."
        }
        Some(Workflow::ApproveThenBuild) => {
            "Coordinator plan. Required for delegate_worker and request_plan_approval."
        }
        Some(_) => "Coordinator plan. Required for delegate_worker in this workflow.",
    };

    let options_schema = json!({
        "type": "array",
        "minItems": 2,
        "maxItems": 4,
        "description": "Two to four distinct choices for ask_human. Every option must include label, description, and boolean recommended, with recommended: true on exactly one option. Suplex adds Other automatically.",
        "items": {
            "type": "object",
            "properties": {
                "label": {"type": "string", "description": "Concise action-oriented option label. Must be unique and not Other."},
                "description": {"type": "string", "description": "Plain explanation of what choosing this option changes."},
                "recommended": {"type": "boolean", "description": "Required boolean on every option. Must be true on exactly one option and false on all other options."}
            },
            "required": ["label", "description", "recommended"],
            "additionalProperties": false
        }
    });

    Tool::new(
        "suplex_root",
        "Observe this task, read an image or native Worker evidence, delegate a Worker or an Advisor, inspect, publish, observe, or complete delivery, or ask a specific human question.",
        serde_json::from_value::<Map<String, Value>>(json!({
            "type":"object",
            "properties":{
                "kind":{"type":"string","enum":kinds,"description":kind_description},
                "sessionId":{"type":"string","minLength":1},
                "reason":{"type":"string","minLength":1},
                "handoff":{"type":"string"},
                "runId":{"type":"integer","minimum":1,"maximum":9007199254740991_u64},
                "artifactId":{"type":"string","minLength":1,"maxLength":256,"pattern":"^[A-Za-z0-9][A-Za-z0-9._:-]*$"},
                "operation":{"type":"string","enum":["inspect_delivery_diff","complete_local_work","push_branch","create_or_adopt_pull_request","observe_pull_request","observe_checks","request_review","merge_pull_request"],"description":"Inspect the published-base-to-head patch, complete reviewed local work, or publish and observe the reviewed head."},
                "expectedHead":{"type":"string","minLength":1},
                "review":{"type":"object","description":"The reviewed range { baseSha, headSha, files, commits, patchDigest } from inspect_delivery_diff."},
                "pullRequestTitle":{"type":"string","description":"For pull request creation, use concise action-oriented wording based on the final reviewed diff. Do not copy task prose or a commit message."},
                "pullRequestBody":{"type":"string","description":"For pull request creation, markdown with exactly these headings in order: ## Summary (bullets of what changed), ## Why (the motivation), ## Validation (bullets of checks run and their results), ## Review notes (what a reviewer should look at). Base it on the final reviewed diff; do not copy task prose."},
                "turnId":{"type":"string","minLength":1,"maxLength":256,"pattern":"^[A-Za-z0-9][A-Za-z0-9._:-]*$"},
                "toolId":{"type":"string","minLength":1,"maxLength":256,"pattern":"^[A-Za-z0-9][A-Za-z0-9._:-]*$"},
                "field":{"type":"string","enum":["input","output","error"],"description":"Selected-tool field. Defaults to output. Valid only with toolId."},
                "position":{"type":"string","enum":["head","tail"],"description":"Selected-tool position. Defaults to tail; head supports continuation cursors. Valid only with toolId."},
                "cursor":{"type":"string","pattern":"^(index|field):[0-9]+$","description":"Pagination cursor from a previous read_worker_evidence nextCursor response for the same turnId (and toolId for field cursors). Omit cursor on the first call."},
                "maxCharacters":{"type":"integer","minimum":1000,"maximum":20000,"description":"Maximum evidence characters; defaults to 12000."},
                "plan":{"type":"string","minLength":1,"description":plan_description},
                "acceptanceCriteria":{"type":"array","minItems":1,"items":{"type":"string","minLength":1}},
                "instruction":{"type":"string","minLength":1},
                "mode":mode_schema,
                "purpose":{"type":"string","enum":["implementation","verification"]},
                "advisorTurnId":{"type":"string","minLength":1,"maxLength":256,"pattern":"^[A-Za-z0-9][A-Za-z0-9._:-]*$"},
                "candidateTurnIds":{"type":"array","minItems":2,"maxItems":2,"items":{"type":"string","minLength":1,"maxLength":256,"pattern":"^[A-Za-z0-9][A-Za-z0-9._:-]*$"}},
                "advisorSessionId":{"type":"string","minLength":1,"maxLength":256,"pattern":"^[A-Za-z0-9][A-Za-z0-9._:-]*$"},
                "candidateSessionIds":{"type":"array","minItems":2,"maxItems":2,"items":{"type":"string","minLength":1,"maxLength":256,"pattern":"^[A-Za-z0-9][A-Za-z0-9._:-]*$"}},
                "question":{"type":"string","minLength":1},
                "options":options_schema
            },
            "required":["kind"],
            "additionalProperties":false
        }))
        .map(|mut schema| {
            // A second literal keeps the schema within the json! recursion limit.
            if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
                if has_advisors {
                    properties.insert("role".into(), json!({"type":"string","enum":advisor_roles}));
                }
                if has_reviewer {
                    properties.insert("brief".into(), json!({"type":"string","minLength":1,"maxLength":20000,"description":"Reviewer only: Coordinator's plan and acceptance criteria. Suplex composes every other Advisor input."}));
                }
            }
            schema
        })
        .expect("static Root tool schema"),
    )
}

impl RootBridgeServer {
    fn workflow(&self) -> Option<Workflow> {
        let database = SuplexDatabase::open(&self.database_path, OpenMode::ReadOnly).ok()?;
        database
            .connection()
            .query_row(
                "SELECT workflow FROM suplex_task_controls WHERE task_id = ?1",
                [self.root.task_id.as_str()],
                |row| row.get::<_, Workflow>(0),
            )
            .ok()
    }

    async fn call(&self, call: RootCall) -> Result<Value, String> {
        let database_path = self.database_path.clone();
        let artifact_root = self.artifact_root.clone();
        let root = self.root.clone();
        // The spawned task owns claim, operation, and release together. Dropping
        // the MCP request future cannot strand a token held by this live process.
        tokio::spawn(async move {
            let mut database = SuplexDatabase::open(&database_path, OpenMode::ReadWrite)
                .map_err(|error| error.to_string())?;
            root_session_store::assert_current_root(&database, &root.task_id, &root.session_id, root.generation)
                .map_err(|error| error.to_string())?;
            let token = root_session_store::claim_tool_owner(&mut database, &root.task_id, chrono::Utc::now())
                .map_err(|error| error.to_string())?
                .ok_or_else(|| "Another Suplex tool call for this task is still in progress. Retry after it finishes.".to_owned())?;
            let (path, artifacts, db) = (&database_path, &artifact_root, &mut database);
            let result = async {
                match call {
                    RootCall::Observe => root_controller::observe(db, path, &root).await,
                    RootCall::RerunFailedChecks(run_id) => {
                        delivery::operations::DeliveryOperations::new(path, artifacts)
                            .rerun_failed_checks(&root, &token, run_id).await
                    }
                    RootCall::ReadImage(artifact_id) => {
                        root_controller::read_image(db, artifacts, &root, &artifact_id)
                    }
                    RootCall::ReadWorkerEvidence(request) => {
                        root_controller::read_worker_evidence(db, path, &root, &request).await
                    }
                    RootCall::DelegateWorker(assignment) => {
                        root_controller::delegate_worker(db, path, &root, &token, &assignment).await
                    }
                    RootCall::DelegateAdvisor { role, brief } => {
                        root_controller::delegate_advisor(db, path, artifacts, &root, &token, role, brief.as_deref()).await
                    }
                    RootCall::DelegatePlanners => {
                        root_controller::delegate_planners(db, path, artifacts, &root, &token).await
                    }
                    RootCall::RequestDelivery { operation: DeliveryOperation::InspectDeliveryDiff, .. }
                        if root_session_store::root_observation_rows(db, &root.task_id)
                            .is_ok_and(|rows| rows.control.workflow != Workflow::Standard) =>
                    {
                        root_controller::inspect_workflow_delivery_diff(db, path, artifacts, &root, &token).await
                    }
                    RootCall::ReplaceWorker(request) => {
                        root_controller::replace_worker(db, &root, &token, &request)
                    }
                    RootCall::RequestDelivery { operation, expected_head, review, pull_request_title, pull_request_body } => {
                        delivery::operations::DeliveryOperations::new(path, artifacts)
                            .execute(
                                &root,
                                Some(&token),
                                &delivery::operations::DeliveryRequest {
                                    operation,
                                    expected_head: expected_head.as_deref(),
                                    review: review.as_ref(),
                                    pull_request_title: pull_request_title.as_deref(),
                                    pull_request_body: pull_request_body.as_deref(),
                                },
                            )
                            .await
                    }
                    RootCall::AskHuman { question, options } => {
                        root_controller::ask_human(db, &root, &question, &options)
                    }
                    RootCall::RequestPlanApproval(plan) => {
                        root_controller::request_plan_approval(db, &root, &plan)
                    }
                    RootCall::StopTask => root_controller::stop_task(db, &root),
                }
                .map_err(|error| error.to_string())
            }
            .await;
            root_session_store::release_tool_owner(&mut database, &root.task_id, &token)
                .map_err(|error| error.to_string())?;
            result
        })
        .await
        .map_err(|error| error.to_string())?
    }
}

/// The TypeScript bridges spoke the `initialize` lifecycle only. Claude Code
/// 2.1.283 drops every tool from a `server/discover` (2026-07-28) session, so
/// the stdio bridges stop at 2025-11-25 and clients fall back to `initialize`.
pub(crate) fn session_protocol_versions()
-> std::borrow::Cow<'static, [rmcp::model::ProtocolVersion]> {
    std::borrow::Cow::Borrowed(rmcp::model::ProtocolVersion::known_up_to(
        &rmcp::model::ProtocolVersion::V_2025_11_25,
    ))
}

impl ServerHandler for RootBridgeServer {
    fn supported_protocol_versions(
        &self,
    ) -> std::borrow::Cow<'static, [rmcp::model::ProtocolVersion]> {
        session_protocol_versions()
    }

    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::default();
        info.server_info.name = "suplex-root-bridge".into();
        info.server_info.version = "1".into();
        info.capabilities.tools = Some(Default::default());
        info
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        (name == "suplex_root").then(|| tool_for_workflow(self.workflow()))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(vec![tool_for_workflow(
            self.workflow(),
        )]))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        if request.name != "suplex_root" {
            return Err(McpError::method_not_found::<
                rmcp::model::CallToolRequestMethod,
            >());
        }
        let result = match parse_call(request.arguments.unwrap_or_default()) {
            Ok(call) => match self.call(call).await {
                Ok(value) if value["kind"] == "image" => {
                    let (Some(filename), Some(mime_type), Some(data)) = (
                        value["filename"].as_str(),
                        value["mimeType"].as_str(),
                        value["data"].as_str(),
                    ) else {
                        return Ok(CallToolResult::error(vec![ContentBlock::text(
                            "Task image result is invalid",
                        )])
                        .into());
                    };
                    CallToolResult::success(vec![
                        ContentBlock::text(filename),
                        ContentBlock::image(data, mime_type),
                    ])
                }
                Ok(value) => CallToolResult::structured(value),
                Err(error) => CallToolResult::error(vec![ContentBlock::text(error)]),
            },
            Err(error) => CallToolResult::error(vec![ContentBlock::text(format!(
                "Coordinator bridge request is invalid: {error}"
            ))]),
        };
        Ok(result.into())
    }
}

pub async fn serve_from_environment() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let binding = root_bridge::authenticated_binding()?;
    let server = RootBridgeServer {
        root: binding.root,
        database_path: binding.database_path,
        artifact_root: binding.artifact_root,
    };
    // See session_protocol_versions: skip rmcp's handshake so a discover probe cannot fix the lifecycle.
    rmcp::service::serve_directly(server, rmcp::transport::stdio(), None)
        .waiting()
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stdio_bridges_never_offer_the_discover_lifecycle() {
        let versions = session_protocol_versions();
        assert_eq!(
            versions.last(),
            Some(&rmcp::model::ProtocolVersion::V_2025_11_25)
        );
        assert!(!versions.contains(&rmcp::model::ProtocolVersion::V_2026_07_28));
    }

    #[test]
    fn evidence_queries_and_pull_request_text_reject_invalid_combinations() {
        let parse = |value: Value| parse_call(value.as_object().unwrap().clone());
        for invalid in [
            json!({"kind":"read_worker_evidence","turnId":"turn_1","field":"input"}),
            json!({"kind":"read_worker_evidence","turnId":"turn_1","toolId":"tool_1","cursor":"field:10"}),
            json!({"kind":"read_worker_evidence","turnId":"turn_1","toolId":"tool_1","position":"head","cursor":"index:1"}),
        ] {
            assert!(parse(invalid.clone()).is_err(), "{invalid}");
        }
        let request = |title: &str| json!({"kind":"request_delivery","operation":"create_or_adopt_pull_request","pullRequestTitle":title});
        assert!(parse(request("Create a pull request")).is_ok());
        for title in [
            " ",
            "\nCreate a pull request",
            "Create\na pull request",
            "Create\u{1} a pull request",
            &"a".repeat(121),
        ] {
            assert!(parse(request(title)).is_err(), "{title:?}");
        }
        assert!(parse(json!({"kind":"request_delivery","operation":"create_or_adopt_pull_request","pullRequestBody":"## Summary\n\n- Change\n\n## Validation\n\n- pnpm test (passed)\n\n## Review notes\n\nReview it."})).is_err());
    }

    #[test]
    fn human_questions_require_distinct_choices_and_one_recommendation() {
        let options = json!([
            {"label":"Wait","description":"Wait for the prerequisite","recommended":true},
            {"label":"Change scope","description":"Use published code","recommended":false}
        ]);
        let call = |options| {
            parse_call(
                json!({"kind":"ask_human","question":"Which base?","options":options})
                    .as_object()
                    .unwrap()
                    .clone(),
            )
        };
        assert!(call(options.clone()).is_ok());
        for invalid in [
            Value::Null,
            json!([]),
            json!([options[0]]),
            json!([options[1], {"label":"Continue","description":"Use this base","recommended":false}]),
            json!([options[0], {"label":"Continue","description":"Use this base","recommended":true}]),
            json!([options[0], {"label":"Other","description":"Use this base","recommended":false}]),
            json!([options[0], {"label":"Wait","description":"Use this base","recommended":false}]),
        ] {
            assert!(call(invalid.clone()).is_err(), "{invalid}");
        }
        assert!(
            parse_call(
                json!({"kind":"ask_human","question":"Which base?"})
                    .as_object()
                    .unwrap()
                    .clone()
            )
            .is_err()
        );
    }

    #[test]
    fn advisor_and_planner_requests_follow_the_root_tool_contract() {
        let parse = |value: Value| parse_call(value.as_object().unwrap().clone());
        assert!(parse(json!({"kind":"delegate_advisor","role":"editor"})).is_err());
        assert!(parse(json!({"kind":"delegate_advisor"})).is_err());
        assert!(parse(json!({"kind":"delegate_advisor","role":"reviewer","brief":"  "})).is_err());
        assert!(matches!(
            parse(json!({"kind":"delegate_advisor","role":"reviewer","brief":" Plan "})),
            Ok(RootCall::DelegateAdvisor { role, brief }) if role == AdvisorRole::Reviewer && brief.as_deref() == Some("Plan")
        ));
        assert!(matches!(
            parse(json!({"kind":"delegate_planners"})),
            Ok(RootCall::DelegatePlanners)
        ));
        assert!(parse(json!({"kind":"delegate_planners","role":"planner_a"})).is_err());
        assert!(matches!(
            parse(json!({"kind":"request_plan_approval","plan":" Build it "})),
            Ok(RootCall::RequestPlanApproval(plan)) if plan == "Build it"
        ));
        assert!(parse(json!({"kind":"request_plan_approval","plan":"  "})).is_err());
        assert!(parse(json!({"kind":"request_plan_approval"})).is_err());
        assert!(matches!(
            parse(json!({"kind":"delegate_worker","acceptanceCriteria":["Done"],"instruction":"Build","mode":"direct"})),
            Ok(RootCall::DelegateWorker(assignment)) if assignment.plan.is_none() && assignment.mode == WorkerAssignmentMode::Direct
        ));
        assert!(parse(json!({"kind":"delegate_worker","acceptanceCriteria":["Done"],"instruction":"Build"})).is_err());
        assert!(matches!(
            parse(json!({"kind":"delegate_worker","plan":"Check","acceptanceCriteria":["Done"],"instruction":"Run","purpose":"verification","candidateTurnIds":["a","b"]})),
            Ok(RootCall::DelegateWorker(assignment)) if assignment.purpose == WorkerAssignmentPurpose::Verification && assignment.candidate_turn_ids.is_some()
        ));
        assert!(parse(json!({"kind":"delegate_worker","plan":"P","acceptanceCriteria":["Done"],"instruction":"Run","mode":"fast"})).is_err());
    }

    #[test]
    fn ci_rerun_requires_only_a_positive_run_id() {
        let parse = |value: Value| parse_call(value.as_object().unwrap().clone());
        assert!(matches!(
            parse(json!({"kind":"rerun_failed_checks","runId":42})),
            Ok(RootCall::RerunFailedChecks(42))
        ));
        for id in [
            json!(0),
            json!(-1),
            json!(1.5),
            json!("42"),
            Value::Null,
            json!(9007199254740992_u64),
        ] {
            assert!(parse(json!({"kind":"rerun_failed_checks","runId":id})).is_err());
        }
        assert!(parse(json!({"kind":"rerun_failed_checks"})).is_err());
        assert!(
            parse(json!({"kind":"rerun_failed_checks","runId":42,"repository":"other/repo"}))
                .is_err()
        );
    }

    #[test]
    fn advertised_kinds_match_the_root_tool_contract() {
        let schema = tool().input_schema;
        assert_eq!(
            schema["properties"]["kind"]["enum"],
            json!([
                "observe",
                "rerun_failed_checks",
                "read_image",
                "read_worker_evidence",
                "delegate_worker",
                "delegate_advisor",
                "delegate_planners",
                "replace_worker",
                "request_delivery",
                "ask_human",
                "request_plan_approval",
                "stop_task"
            ])
        );
        assert_eq!(
            schema["properties"]["role"]["enum"],
            json!(["reviewer", "planner_a", "planner_b", "rater"])
        );
        let cursor_desc = schema["properties"]["cursor"]["description"]
            .as_str()
            .expect("cursor description");
        assert!(cursor_desc.contains("nextCursor"));
        assert!(cursor_desc.contains("Omit cursor"));
        assert!(
            parse_call(
                json!({"kind":"request_delivery"})
                    .as_object()
                    .unwrap()
                    .clone()
            )
            .is_err()
        );
        assert!(
            parse_call(
                json!({"kind":"observe","extra":1})
                    .as_object()
                    .unwrap()
                    .clone()
            )
            .is_err()
        );
        assert!(parse_call(json!({"kind":"delegate_worker","plan":"Plan","acceptanceCriteria":["Done"],"instruction":"Build","extra":1}).as_object().unwrap().clone()).is_err());
        assert!(parse_call(json!({"kind":"delegate_worker","plan":"Plan","acceptanceCriteria":["Done"],"instruction":"Build","mode":null}).as_object().unwrap().clone()).is_err());
        assert!(parse_call(json!({"kind":"delegate_worker","plan":"Plan","acceptanceCriteria":["Done"],"instruction":"Build","advisorTurnId":"report_1","candidateSessionIds":["a","b"]}).as_object().unwrap().clone()).is_ok());
        assert!(parse_call(json!({"kind":"delegate_worker","plan":"Plan","acceptanceCriteria":["Done"],"instruction":"Build","advisorTurnId":null}).as_object().unwrap().clone()).is_err());
        let replaced = parse_call(json!({"kind":"replace_worker","sessionId":"worker_1","reason":"  Change strategy  ","handoff":"  Continue work  "}).as_object().unwrap().clone()).unwrap();
        assert!(
            matches!(replaced, RootCall::ReplaceWorker(request) if request.session_id == "worker_1" && request.reason == "Change strategy" && request.handoff.as_deref() == Some("Continue work") && request.worker_profile_id.is_none())
        );
        assert!(
            parse_call(
                json!({"kind":"replace_worker","sessionId":"worker_1","reason":"  "})
                    .as_object()
                    .unwrap()
                    .clone()
            )
            .is_err()
        );
        assert!(parse_call(json!({"kind":"replace_worker","sessionId":"worker_1","reason":"Change","workerProfileId":"other"}).as_object().unwrap().clone()).is_err());
        assert!(parse_call(json!({"kind":"ask_human","question":"Choose","options":[{"label":"One","description":"First","recommended":true},{"label":"Two","description":"Second","recommended":false}],"extra":1}).as_object().unwrap().clone()).is_err());
        assert!(
            parse_call(
                json!({"kind":"read_worker_evidence","turnId":"msg_1"})
                    .as_object()
                    .unwrap()
                    .clone()
            )
            .is_ok()
        );
        assert!(parse_call(json!({"kind":"read_worker_evidence","turnId":"msg_1","toolId":"item_1","field":"output","position":"head","maxCharacters":1000.0}).as_object().unwrap().clone()).is_ok());
        assert!(parse_call(json!({"kind":"request_delivery","operation":"complete_local_work","expectedHead":"abc"}).as_object().unwrap().clone()).is_ok());
        assert!(matches!(
            parse_call(
                json!({"kind":"request_delivery","operation":"inspect_delivery_diff"})
                    .as_object()
                    .unwrap()
                    .clone()
            ),
            Ok(RootCall::RequestDelivery {
                operation: DeliveryOperation::InspectDeliveryDiff,
                ..
            })
        ));
        assert!(matches!(
            parse_call(
                json!({"kind":"request_delivery","operation":"merge_pull_request"})
                    .as_object()
                    .unwrap()
                    .clone()
            ),
            Ok(RootCall::RequestDelivery {
                operation: DeliveryOperation::MergePullRequest,
                ..
            })
        ));
        assert!(
            parse_call(
                json!({"kind":"request_delivery","operation":"force_push"})
                    .as_object()
                    .unwrap()
                    .clone()
            )
            .is_err()
        );
        assert!(parse_call(json!({"kind":"request_delivery","operation":"complete_local_work","expectedHead":null}).as_object().unwrap().clone()).is_err());
        assert!(
            parse_call(
                json!({"kind":"read_worker_evidence","turnId":"msg_1","toolId":null})
                    .as_object()
                    .unwrap()
                    .clone()
            )
            .is_err()
        );
        assert!(
            parse_call(
                json!({"kind":"read_worker_evidence","turnId":"msg_1","field":"input"})
                    .as_object()
                    .unwrap()
                    .clone()
            )
            .is_err()
        );
        assert!(parse_call(json!({"kind":"read_worker_evidence","turnId":"msg_1","toolId":"item_1","cursor":"index:1"}).as_object().unwrap().clone()).is_err());
    }

    #[test]
    fn tool_for_workflow_tailors_mode_plan_kinds_roles_and_human_options() {
        let planned_workflows = [
            Workflow::Standard,
            Workflow::IndependentReview,
            Workflow::CompetingPlans,
            Workflow::RefinePullRequest,
            Workflow::ApproveThenBuild,
        ];
        for workflow in planned_workflows {
            let schema = tool_for_workflow(Some(workflow)).input_schema;
            let properties = schema["properties"].as_object().unwrap();
            assert_eq!(
                properties["mode"]["enum"],
                json!(["planned"]),
                "workflow {workflow:?} must omit direct mode"
            );
            assert!(
                properties["plan"]["description"]
                    .as_str()
                    .unwrap()
                    .contains("Required for delegate_worker"),
                "workflow {workflow:?} must mark plan required"
            );
            let kind_desc = properties["kind"]["description"].as_str().unwrap();
            assert!(
                !kind_desc.contains("planned or direct"),
                "workflow {workflow:?} kind description must not advertise direct mode"
            );
            assert!(
                kind_desc.contains("required plan, acceptanceCriteria, instruction"),
                "workflow {workflow:?} kind description must state plan is required"
            );
            assert!(
                kind_desc.contains("recommended: true on exactly one option"),
                "workflow {workflow:?} kind description must document ask_human recommended"
            );
            let options = &properties["options"];
            assert!(
                options["description"]
                    .as_str()
                    .unwrap()
                    .contains("recommended: true on exactly one option")
            );
            assert!(
                options["items"]["properties"]["recommended"]["description"]
                    .as_str()
                    .unwrap()
                    .contains("true on exactly one option")
            );

            let kinds = properties["kind"]["enum"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(
                kinds.contains(&"delegate_planners"),
                workflow == Workflow::CompetingPlans
            );
            assert_eq!(
                kinds.contains(&"request_plan_approval"),
                workflow == Workflow::ApproveThenBuild
            );
            let expected_roles = workflow.definition().advisor_roles;
            assert_eq!(
                kinds.contains(&"delegate_advisor"),
                !expected_roles.is_empty()
            );
            if expected_roles.is_empty() {
                assert!(!properties.contains_key("role"));
                assert!(!properties.contains_key("brief"));
            } else {
                assert_eq!(properties["role"]["enum"], json!(expected_roles));
                assert_eq!(
                    properties.contains_key("brief"),
                    expected_roles.contains(&"reviewer")
                );
            }
        }

        // Direct build allows direct mode and keeps plan/options documentation.
        let direct_schema = tool_for_workflow(Some(Workflow::DirectBuild)).input_schema;
        let direct_props = direct_schema["properties"].as_object().unwrap();
        assert_eq!(direct_props["mode"]["enum"], json!(["planned", "direct"]));
        assert!(
            direct_props["plan"]["description"]
                .as_str()
                .unwrap()
                .contains("optional when mode is direct")
        );
        assert!(
            direct_props["options"]["items"]["properties"]["recommended"]["description"]
                .as_str()
                .unwrap()
                .contains("true on exactly one option")
        );
        let direct_kinds = direct_props["kind"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect::<Vec<_>>();
        assert!(!direct_kinds.contains(&"delegate_advisor"));
        assert!(!direct_kinds.contains(&"delegate_planners"));
        assert!(!direct_kinds.contains(&"request_plan_approval"));
        assert!(!direct_props.contains_key("role"));
        assert!(!direct_props.contains_key("brief"));
    }

    #[tokio::test]
    async fn root_bridge_get_tool_and_list_tools_reflect_persisted_task_workflow() {
        use crate::{
            identity::auth,
            tasks::repository::{self, PreparedTask, TaskCreator},
        };
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let directory = std::env::temp_dir().join(format!(
            "suplex-root-stdio-workflow-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&directory).unwrap();
        let database_path = directory.join("suplex.sqlite");
        let mut database = SuplexDatabase::open(&database_path, OpenMode::Migrate).unwrap();
        let now = chrono::Utc::now();
        let user = auth::development_sign_in(&mut database, now).unwrap().user;
        let stamp = now.to_rfc3339();
        database.connection().execute(
            "INSERT INTO suplex_companies (id,name,status,created_at) VALUES ('company_schema','Schema','active',?1)",
            [&stamp],
        ).unwrap();
        database.connection().execute(
            "INSERT INTO suplex_projects (id,company_id,name,repository_path,worktree_root,repository_identity,base_branch,setup_command,verification_command,root_profile_id,worker_profile_id,created_at,updated_at) VALUES ('project_schema','company_schema','Schema','/tmp/repo','/tmp/worktrees',NULL,'main','','','profile_root','profile_worker',?1,?1)",
            [&stamp],
        ).unwrap();

        let mut make_task = |workflow: Workflow, key: &str| {
            let task = repository::create(
                &mut database,
                &PreparedTask {
                    id: repository::new_task_id(),
                    company_id: "company_schema".into(),
                    project_id: "project_schema".into(),
                    title: format!("Task {key}"),
                    description: "Verify schema".into(),
                    configuration: json!({"branch":"task-schema","baseBranch":"main"}),
                    idempotency_key: key.into(),
                    request_hash: format!("hash-{key}"),
                    creator: TaskCreator::User(user.id.clone()),
                    delivery_target: "local_worktree".into(),
                    delivery_intent: serde_json::from_value(json!({"repository":"owner/repo","headBranch":"task-schema","baseBranch":"main","baselineSha":"head","pullRequestNumber":null})).unwrap(),
                    root_profile: serde_json::from_value(json!({"profileId":"profile_root","provider":"codex","model":"gpt-6-sol","reasoningLevel":"medium","serviceTier":"default"})).unwrap(),
                    worker_profile: serde_json::from_value(json!({"profileId":"profile_worker","provider":"codex","model":"gpt-6-sol","reasoningLevel":"medium","serviceTier":"default"})).unwrap(),
                    advisor_profiles: serde_json::from_value(json!({})).unwrap(),
                    issue: None,
                    start_queued: true,
                    copied_from_task_id: None,
                    depends_on: vec![],
                    pull_request_dependencies: vec![],
                    workflow,
                },
                now,
            )
            .unwrap()
            .task;
            database
                .connection()
                .execute(
                    "UPDATE suplex_task_controls SET workflow = ?1 WHERE task_id = ?2",
                    rusqlite::params![workflow, &task.id],
                )
                .unwrap();
            let root = root_session_store::reserve_root(&mut database, &task.id, now).unwrap();
            RootBridgeServer {
                root: RootIdentity {
                    task_id: task.id,
                    session_id: root.id,
                    generation: root.generation,
                },
                database_path: database_path.clone(),
                artifact_root: directory.clone(),
            }
        };

        let refine_server = make_task(Workflow::RefinePullRequest, "refine");
        let direct_server = make_task(Workflow::DirectBuild, "direct");

        // Verify get_tool for both workflows.
        let refine_tool = refine_server.get_tool("suplex_root").unwrap();
        assert_eq!(
            refine_tool.input_schema["properties"]["mode"]["enum"],
            json!(["planned"])
        );
        assert_eq!(
            refine_tool.input_schema["properties"]["role"]["enum"],
            json!(["rater"])
        );
        assert!(
            refine_tool.input_schema["properties"]
                .get("brief")
                .is_none()
        );

        let direct_tool = direct_server.get_tool("suplex_root").unwrap();
        assert_eq!(
            direct_tool.input_schema["properties"]["mode"]["enum"],
            json!(["planned", "direct"])
        );
        assert!(direct_tool.input_schema["properties"].get("role").is_none());

        // Verify list_tools over MCP stdio transport returns the workflow-tailored schema.
        let list_via_mcp = |server_handler: RootBridgeServer| async move {
            let (client, server) = tokio::io::duplex(32_768);
            let (server_reader, server_writer) = tokio::io::split(server);
            let task = tokio::spawn(async move {
                rmcp::service::serve_directly(server_handler, (server_reader, server_writer), None)
                    .waiting()
                    .await
                    .unwrap();
            });
            let (reader, mut writer) = tokio::io::split(client);
            let mut reader = BufReader::new(reader);
            async fn exchange(
                writer: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
                reader: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
                request: Value,
            ) -> Value {
                writer
                    .write_all(request.to_string().as_bytes())
                    .await
                    .unwrap();
                writer.write_all(b"\n").await.unwrap();
                let mut line = String::new();
                tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    reader.read_line(&mut line),
                )
                .await
                .unwrap()
                .unwrap();
                serde_json::from_str(&line).unwrap()
            }
            let _ = exchange(
                &mut writer,
                &mut reader,
                json!({
                    "jsonrpc":"2.0","id":1,"method":"initialize","params":{
                        "protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"probe","version":"1"}
                    }
                }),
            )
            .await;
            writer
                .write_all(
                    json!({"jsonrpc":"2.0","method":"notifications/initialized"})
                        .to_string()
                        .as_bytes(),
                )
                .await
                .unwrap();
            writer.write_all(b"\n").await.unwrap();
            let listed = exchange(
                &mut writer,
                &mut reader,
                json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
            )
            .await;
            drop(writer);
            drop(reader);
            task.await.unwrap();
            listed["result"]["tools"][0]["inputSchema"].clone()
        };

        let listed_refine = list_via_mcp(refine_server).await;
        assert_eq!(
            listed_refine["properties"]["mode"]["enum"],
            json!(["planned"])
        );
        assert_eq!(
            listed_refine["properties"]["role"]["enum"],
            json!(["rater"])
        );

        let listed_direct = list_via_mcp(direct_server).await;
        assert_eq!(
            listed_direct["properties"]["mode"]["enum"],
            json!(["planned", "direct"])
        );
        assert!(listed_direct["properties"].get("role").is_none());

        // Fallback to full unscoped schema when DB is unavailable.
        let missing_db_server = RootBridgeServer {
            root: RootIdentity {
                task_id: "task_missing".into(),
                session_id: "session_missing".into(),
                generation: 1,
            },
            database_path: directory.join("nonexistent.sqlite"),
            artifact_root: directory.clone(),
        };
        let fallback_tool = missing_db_server.get_tool("suplex_root").unwrap();
        assert_eq!(
            fallback_tool.input_schema["properties"]["mode"]["enum"],
            json!(["planned", "direct"])
        );
        assert_eq!(
            fallback_tool.input_schema["properties"]["role"]["enum"],
            json!(["reviewer", "planner_a", "planner_b", "rater"])
        );

        std::fs::remove_dir_all(directory).unwrap();
    }
}
