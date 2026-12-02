//! The Suplex MCP tools: in-process for the OAuth `/mcp` endpoint, and a stdio
//! bridge over the Agent API for a paired credential (`suplex mcp`).

pub mod bridge;
pub mod runtime;

use std::sync::LazyLock;

use rmcp::model::{CallToolResult, Tool};
use serde_json::{Map, Value, json};

use crate::http::contracts::typed::{
    Contract, ContractFailure, ContractResult,
    agent_api::{
        self, GetTaskTool, TaskCommandBody, TaskDependenciesBody, TaskSessionHistoryTool, TaskTool,
        TaskTurnsTool, TaskUpdateBody,
    },
};
use crate::moves::{MoveBody, MoveRunBody};

/// Canonical tool names, descriptions, and input schemas for both transports.
pub static TOOLS: LazyLock<Vec<Tool>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("tools.json")).expect("MCP tools are valid")
});

pub fn tool(name: &str) -> Option<Tool> {
    TOOLS.iter().find(|tool| tool.name == name).cloned()
}

/// `presentSuplexMcpResult` plus the text and error flag both transports add.
pub fn present(status: u16, body: Value) -> CallToolResult {
    let result = if status == 304 {
        body
    } else {
        json!({"status": status, "body": body})
    };
    if status >= 400 {
        CallToolResult::structured_error(result)
    } else {
        CallToolResult::structured(result)
    }
}

/// A tool argument that fails its schema; TypeScript surfaces the Zod issues.
#[derive(Debug)]
pub struct InvalidArguments(pub Vec<Value>);

impl std::fmt::Display for InvalidArguments {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&Value::Array(self.0.clone()).to_string())
    }
}

impl std::error::Error for InvalidArguments {}

fn arguments<T>(result: ContractResult<T>) -> Result<T, InvalidArguments> {
    match result {
        Ok(value) => Ok(value),
        Err(ContractFailure::Issues(issues)) => Err(InvalidArguments(issues)),
        Err(other) => Err(InvalidArguments(vec![json!(format!("{other:?}"))])),
    }
}

fn parsed<T: Contract>(fields: &Map<String, Value>) -> Result<T, InvalidArguments> {
    arguments(T::parse(Some(&Value::Object(fields.clone()))))
}

/// `{ taskId, knownRevision? }`, strict.
pub fn get_task_arguments(
    fields: &Map<String, Value>,
) -> Result<(String, Option<String>), InvalidArguments> {
    parsed::<GetTaskTool>(fields).map(|tool| (tool.task_id, tool.known_revision))
}

/// `{ taskId }`, strict.
pub fn task_only_arguments(fields: &Map<String, Value>) -> Result<String, InvalidArguments> {
    arguments(agent_api::task_tool(Some(&Value::Object(fields.clone()))))
}

pub fn turns_arguments(fields: &Map<String, Value>) -> Result<TaskTurnsTool, InvalidArguments> {
    parsed(fields)
}

pub fn session_history_arguments(
    fields: &Map<String, Value>,
) -> Result<TaskSessionHistoryTool, InvalidArguments> {
    parsed(fields)
}

pub fn command_arguments(
    fields: &Map<String, Value>,
) -> Result<(String, TaskCommandBody), InvalidArguments> {
    parsed::<TaskTool<TaskCommandBody>>(fields).map(|tool| (tool.task_id, tool.body))
}

pub fn update_arguments(
    fields: &Map<String, Value>,
) -> Result<(String, TaskUpdateBody), InvalidArguments> {
    parsed::<TaskTool<TaskUpdateBody>>(fields).map(|tool| (tool.task_id, tool.body))
}

pub fn dependencies_arguments(
    fields: &Map<String, Value>,
) -> Result<(String, TaskDependenciesBody), InvalidArguments> {
    parsed::<TaskTool<TaskDependenciesBody>>(fields).map(|tool| (tool.task_id, tool.body))
}

pub fn list_arguments(
    fields: &Map<String, Value>,
) -> Result<agent_api::TaskListQuery, InvalidArguments> {
    parsed(fields)
}

pub fn project_arguments(fields: &Map<String, Value>) -> Result<String, InvalidArguments> {
    parsed::<agent_api::ProjectDiscoveryQuery>(fields).map(|query| query.project_id)
}

pub fn profile_list_arguments(
    fields: &Map<String, Value>,
) -> Result<agent_api::ProfileListQuery, InvalidArguments> {
    parsed(fields)
}

pub fn project_agents_arguments(
    fields: &Map<String, Value>,
) -> Result<(String, agent_api::ProjectAgentsBody), InvalidArguments> {
    parsed::<agent_api::ProjectTool<agent_api::ProjectAgentsBody>>(fields)
        .map(|tool| (tool.project_id, tool.body))
}

pub fn project_delivery_defaults_arguments(
    fields: &Map<String, Value>,
) -> Result<(String, agent_api::ProjectDeliveryDefaultsBody), InvalidArguments> {
    parsed::<agent_api::ProjectTool<agent_api::ProjectDeliveryDefaultsBody>>(fields)
        .map(|tool| (tool.project_id, tool.body))
}

pub fn update_status_arguments(
    fields: &Map<String, Value>,
) -> Result<agent_api::AgentUpdateQuery, InvalidArguments> {
    parsed(fields)
}

pub fn apply_update_arguments(
    fields: &Map<String, Value>,
) -> Result<agent_api::AgentUpdateApplyBody, InvalidArguments> {
    parsed(fields)
}

pub fn create_arguments(
    fields: &Map<String, Value>,
) -> Result<agent_api::TaskCreateBody, InvalidArguments> {
    parsed(fields)
}

fn string_field(fields: &Map<String, Value>, name: &str) -> Result<String, InvalidArguments> {
    fields
        .get(name)
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            InvalidArguments(vec![
                json!({"path": format!(".{name}"), "code": "required"}),
            ])
        })
}
/// `{ projectId, archived? }`, strict, as `GET /api/agent/moves` reads it.
pub fn move_list_arguments(
    fields: &Map<String, Value>,
) -> Result<crate::http::contracts::typed::moves::MoveListQuery, InvalidArguments> {
    parsed(fields)
}
pub fn move_id_arguments(fields: &Map<String, Value>) -> Result<String, InvalidArguments> {
    string_field(fields, "moveId")
}
pub fn run_id_arguments(fields: &Map<String, Value>) -> Result<String, InvalidArguments> {
    string_field(fields, "runId")
}
pub fn move_run_output_arguments(
    fields: &Map<String, Value>,
) -> Result<crate::http::contracts::typed::moves::MoveRunOutputTool, InvalidArguments> {
    parsed(fields)
}
pub fn move_create_arguments(
    fields: &Map<String, Value>,
) -> Result<(MoveBody, String), InvalidArguments> {
    let key = string_field(fields, "idempotencyKey")?;
    let mut body = fields.clone();
    body.remove("idempotencyKey");
    parsed::<MoveBody>(&body).map(|body| (body, key))
}
/// The Move ID, the requested fields, and the `updatedAt` revision. The
/// fields are a partial update; `move_update_body` merges them onto the Move.
pub fn move_update_arguments(
    fields: &Map<String, Value>,
) -> Result<(String, Map<String, Value>, String), InvalidArguments> {
    let id = move_id_arguments(fields)?;
    let updated = string_field(fields, "updatedAt")?;
    let mut body = fields.clone();
    body.remove("moveId");
    body.remove("updatedAt");
    body.remove("idempotencyKey");
    Ok((id, body, updated))
}
/// The complete body of a partial update: omitted fields keep the stored
/// values and the read-only fields of the Move response are ignored.
pub fn move_update_body(
    stored: &crate::moves::MoveResponse,
    request: &Map<String, Value>,
) -> Result<MoveBody, InvalidArguments> {
    parsed::<MoveBody>(&crate::moves::agent_update_request(
        stored,
        request,
        crate::moves::AgentUpdate::Merge,
    ))
}
pub fn move_delete_arguments(
    fields: &Map<String, Value>,
) -> Result<(String, String), InvalidArguments> {
    Ok((
        move_id_arguments(fields)?,
        string_field(fields, "updatedAt")?,
    ))
}
pub fn move_run_arguments(
    fields: &Map<String, Value>,
) -> Result<(String, MoveRunBody), InvalidArguments> {
    let id = move_id_arguments(fields)?;
    let mut body = fields.clone();
    body.remove("moveId");
    parsed::<MoveRunBody>(&body).map(|body| (id, body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_keep_the_typescript_names_and_carry_no_credential() {
        let names = TOOLS
            .iter()
            .map(|tool| tool.name.to_string())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "suplex_whoami",
                "suplex_capabilities",
                "suplex_list_workflows",
                "suplex_list_templates",
                "suplex_list_profiles",
                "suplex_list_tasks",
                "suplex_get_task",
                "suplex_get_task_delivery",
                "suplex_create_task",
                "suplex_update_task",
                "suplex_update_project_agents",
                "suplex_update_project_delivery_defaults",
                "suplex_set_task_dependencies",
                "suplex_command_task",
                "suplex_list_moves",
                "suplex_get_move",
                "suplex_create_move",
                "suplex_update_move",
                "suplex_delete_move",
                "suplex_archive_move",
                "suplex_unarchive_move",
                "suplex_start_move",
                "suplex_list_move_runs",
                "suplex_get_move_run",
                "suplex_get_move_run_transcript",
                "suplex_stop_move_run",
                "suplex_archive_move_run",
                "suplex_list_task_turns",
                "suplex_get_task_session_history",
                "suplex_get_system_health",
                "suplex_update_status",
                "suplex_apply_update"
            ]
        );
        let command = tool("suplex_command_task").unwrap();
        assert!(
            command
                .description
                .as_deref()
                .unwrap()
                .contains("not reversible")
        );
        let schema = serde_json::to_value(&command.input_schema).unwrap();
        assert!(
            schema["properties"]["command"]["enum"]
                .as_array()
                .unwrap()
                .contains(&json!("move_to_front"))
        );
        assert!(
            schema["required"]
                .as_array()
                .unwrap()
                .iter()
                .any(|name| name == "taskId")
        );
        for tool in TOOLS.iter() {
            assert!(
                !serde_json::to_string(&tool.input_schema)
                    .unwrap()
                    .contains("credential")
            );
        }
        let openapi: Value =
            serde_json::from_str(include_str!("../../http/routes/agent_api_openapi.json")).unwrap();
        let create = &openapi["paths"]["/api/agent/tasks"]["post"]["requestBody"]["content"]["application/json"]
            ["schema"];
        let mut expected = create["properties"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        let mut actual = serde_json::to_value(&tool("suplex_create_task").unwrap().input_schema)
            .unwrap()["properties"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        expected.sort();
        actual.sort();
        assert_eq!(actual, expected);

        // suplex_update_move takes the fields of the published PATCH body.
        let move_path = &openapi["paths"]["/api/agent/moves/{moveId}"];
        let patch = &move_path["patch"]["requestBody"]["content"]["application/json"]["schema"];
        let put = &move_path["put"]["requestBody"]["content"]["application/json"]["schema"];
        assert_eq!(patch["properties"], put["properties"]);
        let mut published = patch["properties"]
            .as_object()
            .unwrap()
            .keys()
            .filter(|key| *key != "idempotencyKey")
            .cloned()
            .collect::<Vec<_>>();
        let update =
            serde_json::to_value(&tool("suplex_update_move").unwrap().input_schema).unwrap();
        let mut accepted = update["properties"]
            .as_object()
            .unwrap()
            .keys()
            .filter(|key| *key != "moveId")
            .cloned()
            .collect::<Vec<_>>();
        published.sort();
        accepted.sort();
        assert_eq!(accepted, published);
        assert_eq!(patch["required"], json!(["updatedAt"]));
        for key in crate::moves::AGENT_UPDATE_READ_ONLY {
            assert!(patch["properties"].get(key).is_some(), "{key}");
        }
    }

    #[test]
    fn a_move_update_changes_only_the_named_fields() {
        let fields = |value: Value| value.as_object().unwrap().clone();
        let stored = crate::moves::MoveResponse {
            id: "move_1".into(),
            company_id: "company_1".into(),
            project_id: "project_1".into(),
            name: "Review".into(),
            prompt: "Review it".into(),
            runner: crate::moves::MoveRunner::PullRequestTasks,
            profile_id: Some("profile_1".into()),
            confirm: true,
            workflow: crate::coordination::workflows::Workflow::Standard,
            delivery_target: crate::tasks::control::DeliveryTarget::PullRequestReady,
            run_project_tests: true,
            visual_evidence: crate::tasks::response::VisualEvidence::Off,
            inputs: Vec::new(),
            last_run: None,
            created_at: "2026-01-01T00:00:00.000Z".into(),
            updated_at: "2026-01-02T00:00:00.000Z".into(),
            archived_at: None,
        };
        let (id, request, updated) = move_update_arguments(&fields(
            json!({"moveId": "move_1", "updatedAt": "u", "confirm": false}),
        ))
        .unwrap();
        assert_eq!((id.as_str(), updated.as_str()), ("move_1", "u"));
        let body = move_update_body(&stored, &request).unwrap();
        assert_eq!(
            (
                body.confirm,
                body.name.as_str(),
                body.prompt.as_str(),
                body.profile_id.as_deref(),
                body.project_id.as_str()
            ),
            (false, "Review", "Review it", Some("profile_1"), "project_1")
        );
        let mut read = serde_json::to_value(&stored).unwrap();
        read["confirm"] = json!(false);
        assert!(
            !move_update_body(&stored, read.as_object().unwrap())
                .unwrap()
                .confirm
        );
        assert!(move_update_body(&stored, &fields(json!({"schedule": "daily"}))).is_err());
        assert!(
            move_update_arguments(&fields(json!({"moveId": "move_1", "confirm": false}))).is_err()
        );
    }

    #[test]
    fn tool_arguments_add_task_id_to_the_strict_http_schemas() {
        let fields = |value: Value| value.as_object().unwrap().clone();
        assert_eq!(
            get_task_arguments(&fields(json!({"taskId": "t", "knownRevision": "r"}))).unwrap(),
            ("t".to_owned(), Some("r".to_owned()))
        );
        assert!(get_task_arguments(&fields(json!({}))).is_err());
        assert!(task_only_arguments(&fields(json!({"taskId": "t", "x": 1}))).is_err());
        let (id, command) = command_arguments(&fields(
            json!({"taskId": "t", "command": "start_task", "revision": "r", "idempotencyKey": "k"}),
        ))
        .unwrap();
        assert_eq!((id.as_str(), command.command.as_str()), ("t", "start_task"));
        assert!(
            command_arguments(&fields(
                json!({"command": "start_task", "revision": "r", "idempotencyKey": "k"})
            ))
            .is_err()
        );
        let (id, update) = update_arguments(&fields(json!({"taskId": "t", "revision": "r", "idempotencyKey": "k", "advisorProfileIds": {"rater": "p"}}))).unwrap();
        assert_eq!(
            (
                id.as_str(),
                update.advisor_profile_ids.unwrap().rater.as_deref()
            ),
            ("t", Some("p"))
        );
        assert!(
            update_arguments(&fields(
                json!({"taskId": "t", "revision": "r", "idempotencyKey": "k"})
            ))
            .is_err(),
            "an update names at least one field"
        );
        let (_, body) =
            dependencies_arguments(&fields(json!({"taskId": "t", "dependsOn": ["a"]}))).unwrap();
        assert_eq!(body.depends_on, ["a"]);
        assert_eq!(
            present(304, json!({"unchanged": true})).structured_content,
            Some(json!({"unchanged": true}))
        );
        assert_eq!(
            present(409, json!({"code": "illegal_command"})).is_error,
            Some(true)
        );
    }
}
