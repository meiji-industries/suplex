//! Move request contracts.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    Contract, ContractResult, Fields, MAX, choice, coerced, flag, int, list, nullable, one_of,
    record, text, trimmed,
};
use crate::{
    coordination::workflows::Workflow,
    moves::{MoveRunner, prompt::MAX_TEXT_INPUT},
    tasks::{control::DeliveryTarget, response::VisualEvidence},
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MoveBody {
    pub project_id: String,
    pub name: String,
    pub prompt: String,
    pub runner: MoveRunner,
    /// The agent profile for a prompt. None means the project's Worker.
    #[serde(default)]
    pub profile_id: Option<String>,
    pub confirm: bool,
    /// The settings of the task that a `task` move starts.
    #[serde(default)]
    pub workflow: Option<Workflow>,
    #[serde(default)]
    pub delivery_target: Option<DeliveryTarget>,
    pub run_project_tests: bool,
    pub visual_evidence: VisualEvidence,
}

impl Contract for MoveBody {
    fn schema(input: Option<&Value>) -> ContractResult<Value> {
        Fields::new(input)?
            .req("projectId", text(1, 256))
            .req("name", trimmed(1, MAX))
            .req("prompt", text(0, 20_000))
            .req("runner", choice::<MoveRunner>)
            .opt("profileId", nullable(text(1, 256)))
            .req("confirm", flag)
            .opt("workflow", nullable(choice::<Workflow>))
            .opt("deliveryTarget", nullable(choice::<DeliveryTarget>))
            .or("runProjectTests", json!(true), flag)
            .or("visualEvidence", json!("off"), choice::<VisualEvidence>)
            .strict()
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MoveRunBody {
    pub inputs: BTreeMap<String, String>,
    pub excluded_pull_requests: Vec<i64>,
    pub idempotency_key: String,
}

fn input_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64
}

impl Contract for MoveRunBody {
    fn schema(input: Option<&Value>) -> ContractResult<Value> {
        Fields::new(input)?
            .req(
                "inputs",
                record(input_name, "invalid_key", text(0, MAX_TEXT_INPUT * 2)),
            )
            .req(
                "excludedPullRequests",
                list(int(1.0, 9_007_199_254_740_991.0), 0, 200),
            )
            .req("idempotencyKey", text(1, 256))
            .strict()
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompanyMovesParams {
    pub company_id: String,
}

impl Contract for CompanyMovesParams {
    fn schema(input: Option<&Value>) -> ContractResult<Value> {
        super::params(input, &["companyId"], (1, 256))
    }
}

/// `GET /api/agent/moves` query and the `suplex_list_moves` arguments: the
/// granted project, and `archived=true` to list only archived Moves, as the
/// task list does.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MoveListQuery {
    pub project_id: String,
    #[serde(default)]
    pub archived: Option<String>,
}

impl MoveListQuery {
    pub fn archived(&self) -> bool {
        self.archived.as_deref() == Some("true")
    }
}

impl Contract for MoveListQuery {
    fn schema(input: Option<&Value>) -> ContractResult<Value> {
        Fields::new(input)?
            .req("projectId", text(1, 128))
            .opt("archived", one_of(&["true", "false"]))
            .strict()
    }
}

/// `GET /api/agent/move-runs/{id}/transcript` query: the first line to read
/// and the most lines to return.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MoveRunOutputQuery {
    #[serde(default)]
    pub cursor: Option<u64>,
    pub limit: u64,
}

fn output_fields(fields: Fields<'_>) -> Fields<'_> {
    fields
        .opt("cursor", coerced(0.0, 9_007_199_254_740_991.0))
        .or(
            "limit",
            json!(crate::moves::OUTPUT_DEFAULT_LINES),
            coerced(1.0, crate::moves::OUTPUT_MAX_LINES as f64),
        )
}

impl Contract for MoveRunOutputQuery {
    fn schema(input: Option<&Value>) -> ContractResult<Value> {
        output_fields(Fields::new(input)?).strict()
    }
}

/// The `suplex_get_move_run_transcript` arguments.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MoveRunOutputTool {
    pub run_id: String,
    #[serde(default)]
    pub cursor: Option<u64>,
    pub limit: u64,
}

impl Contract for MoveRunOutputTool {
    fn schema(input: Option<&Value>) -> ContractResult<Value> {
        output_fields(Fields::new(input)?.req("runId", text(1, 256))).strict()
    }
}
