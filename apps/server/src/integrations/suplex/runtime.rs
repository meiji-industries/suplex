//! `SuplexMcpRuntime`: the OAuth MCP tools run in process with the token's principal.

use crate::identity::IdentityError;
use crate::tasks::TaskError;
use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, ListToolsResult, PaginatedRequestParams,
        ServerConfig, Tool,
    },
    service::RequestContext,
};
use serde_json::{Map, Value, json};

use crate::{
    http::{AppState, routes::agent_api as routes},
    identity::external_agents::Principal,
    moves,
    tasks::{
        agent_api::{self, Creation},
        agent_profiles, agent_transcript, agent_turns,
    },
};

use super::{InvalidArguments, TOOLS};
use crate::tasks::control::TaskStatus;

pub struct SuplexMcpRuntime {
    pub state: AppState,
    pub principal: Principal,
    pub agent_delivery: bool,
}

type Outcome = Result<(u16, Value), Box<dyn std::error::Error + Send + Sync>>;

impl SuplexMcpRuntime {
    fn wake(&self, task_id: &str) {
        if let Some(host) = &self.state.task_host {
            host.wake(task_id.to_owned());
        }
    }

    pub async fn call(&self, name: &str, args: &Map<String, Value>) -> Outcome {
        let (state, principal) = (&self.state, &self.principal);
        match name {
            "suplex_whoami" => Ok((
                200,
                state.with_database(|database| agent_api::identity(database, principal))?,
            )),
            "suplex_capabilities" => Ok((
                200,
                routes::capabilities(
                    self.agent_delivery,
                    principal.answer_grant.is_some(),
                    principal.moves_grant,
                    principal.transcripts_grant,
                    principal.project_agents_grant,
                    principal.project_delivery_defaults_grant,
                    principal.system_health_grant,
                    principal.apply_update_grant,
                ),
            )),
            "suplex_get_system_health" => {
                Ok((200, routes::agent_system_health(state, principal).await?))
            }
            "suplex_update_status" => {
                let query = super::update_status_arguments(args)?;
                Ok((
                    200,
                    routes::agent_update_status(state, principal, &query).await?,
                ))
            }
            "suplex_apply_update" => {
                let body = super::apply_update_arguments(args)?;
                routes::agent_apply_update(state, principal, &body).await
            }
            "suplex_list_workflows" => {
                let project_id = super::project_arguments(args)?;
                let workflows = state.with_database(|database| {
                    agent_api::workflows(database, principal, &project_id)
                })?;
                Ok((200, json!({"workflows": workflows})))
            }
            "suplex_list_templates" => {
                let project_id = super::project_arguments(args)?;
                let templates = state.with_database(|database| {
                    agent_api::templates(database, principal, &project_id)
                })?;
                Ok((200, json!({"templates": templates})))
            }
            "suplex_list_profiles" => {
                let query = super::profile_list_arguments(args)?;
                let profiles = state
                    .with_database(|database| agent_profiles::list(database, principal, &query))?;
                Ok((200, serde_json::to_value(profiles)?))
            }
            "suplex_update_project_agents" => {
                let (project_id, body) = super::project_agents_arguments(args)?;
                let project = state.with_database(|database| {
                    agent_profiles::update_project_agents(database, principal, &project_id, &body)
                })?;
                Ok((200, project))
            }
            "suplex_update_project_delivery_defaults" => {
                let (project_id, body) = super::project_delivery_defaults_arguments(args)?;
                let project = state.with_database(|database| {
                    agent_profiles::update_project_delivery_defaults(
                        database,
                        principal,
                        &project_id,
                        &body,
                    )
                })?;
                Ok((200, project))
            }
            "suplex_list_tasks" => {
                let query = super::list_arguments(args)?;
                let view = query.view.clone().unwrap_or_else(|| "summary".into());
                Ok((
                    200,
                    agent_api::read_list(state, principal, &query, &view).await?,
                ))
            }
            "suplex_get_task" => {
                let (task_id, known) = super::get_task_arguments(args)?;
                let task = agent_api::read(state, principal, &task_id).await?;
                if known
                    .as_ref()
                    .is_some_and(|known| task["revision"] == json!(known))
                {
                    return Ok((
                        304,
                        json!({"unchanged": true, "revision": task["revision"]}),
                    ));
                }
                Ok((200, task))
            }
            "suplex_get_task_delivery" => {
                let task_id = super::task_only_arguments(args)?;
                let task = agent_api::read(state, principal, &task_id).await?;
                Ok((
                    200,
                    json!({"taskId": task["id"], "taskStatus": task["status"], "revision": task["revision"], "queue": task["queue"], "blocker": task["blocker"], "delivery": task["delivery"]}),
                ))
            }
            "suplex_create_task" => {
                let request = super::create_arguments(args)?;
                let creation = agent_api::create(state, principal, &request, None).await?;
                match creation {
                    Creation::DryRun(preview) => Ok((200, preview)),
                    Creation::Task {
                        id,
                        created,
                        active,
                    } => {
                        if active {
                            self.wake(&id);
                        }
                        Ok((
                            if created { 201 } else { 200 },
                            agent_api::read(state, principal, &id).await?,
                        ))
                    }
                }
            }
            "suplex_update_task" => {
                let (task_id, body) = super::update_arguments(args)?;
                let task = state.with_database(|database| {
                    agent_api::update(database, principal, &task_id, &body)
                })?;
                if task["status"] == TaskStatus::Active.as_str() {
                    self.wake(&task_id);
                }
                Ok((200, task))
            }
            "suplex_set_task_dependencies" => {
                let (task_id, body) = super::dependencies_arguments(args)?;
                let result = state.with_database(|database| {
                    if body.dry_run == Some(true) {
                        agent_api::preview_dependencies(
                            database,
                            principal,
                            &task_id,
                            &body.depends_on,
                        )
                    } else {
                        agent_api::set_dependencies_array(
                            database,
                            principal,
                            &task_id,
                            &body.depends_on,
                        )
                    }
                })?;
                Ok((200, result))
            }
            "suplex_command_task" => {
                let (task_id, body) = super::command_arguments(args)?;
                let task = agent_api::command(state, principal, &task_id, &body).await?;
                if agent_api::wakes_host(&body.command) {
                    self.wake(&task_id);
                }
                Ok((200, task))
            }
            "suplex_list_moves" => {
                let query = super::move_list_arguments(args)?;
                Ok((
                    200,
                    json!(state.with_database(|db| moves::agent_list(
                        db,
                        principal,
                        &query.project_id,
                        query.archived(),
                        &state.host_terminals
                    ))?),
                ))
            }
            "suplex_get_move" => {
                let id = super::move_id_arguments(args)?;
                Ok((
                    200,
                    json!(state.with_database(|db| moves::agent_get(
                        db,
                        principal,
                        &id,
                        &state.host_terminals
                    ))?),
                ))
            }
            "suplex_create_move" => {
                let (body, key) = super::move_create_arguments(args)?;
                let (created, value) = state.with_database(|db| {
                    moves::agent_create(db, principal, body, &key, &state.host_terminals)
                })?;
                Ok((if created { 201 } else { 200 }, json!(value)))
            }
            "suplex_update_move" => {
                let (id, request, updated) = super::move_update_arguments(args)?;
                let stored = state.with_database(|db| {
                    moves::agent_get(db, principal, &id, &state.host_terminals)
                })?;
                let body = super::move_update_body(&stored, &request)?;
                Ok((
                    200,
                    json!(state.with_database(|db| moves::agent_update(
                        db,
                        principal,
                        &id,
                        body,
                        &updated,
                        &state.host_terminals
                    ))?),
                ))
            }
            "suplex_delete_move" => {
                let (id, updated) = super::move_delete_arguments(args)?;
                state.with_database(|db| moves::agent_delete(db, principal, &id, &updated))?;
                Ok((204, Value::Null))
            }
            "suplex_archive_move" => {
                let id = super::move_id_arguments(args)?;
                Ok((
                    200,
                    json!(state.with_database(|db| moves::agent_archive_move(
                        db,
                        principal,
                        &id,
                        &state.host_terminals
                    ))?),
                ))
            }
            "suplex_unarchive_move" => {
                let id = super::move_id_arguments(args)?;
                Ok((
                    200,
                    json!(state.with_database(|db| moves::agent_unarchive_move(
                        db,
                        principal,
                        &id,
                        &state.host_terminals
                    ))?),
                ))
            }
            "suplex_start_move" => {
                let (id, body) = super::move_run_arguments(args)?;
                let (created, run) =
                    moves::start(state, moves::RunActor::Agent(principal), &id, body).await?;
                let run = moves::observed(&state.host_terminals, run);
                Ok((if created { 201 } else { 200 }, json!(run)))
            }
            "suplex_list_move_runs" => {
                let id = super::move_id_arguments(args)?;
                Ok((
                    200,
                    json!(state.with_database(|db| moves::agent_runs(
                        db,
                        principal,
                        &id,
                        &state.host_terminals
                    ))?),
                ))
            }
            "suplex_get_move_run" => {
                let id = super::run_id_arguments(args)?;
                Ok((
                    200,
                    json!(state.with_database(|db| moves::agent_run(
                        db,
                        principal,
                        &id,
                        &state.host_terminals
                    ))?),
                ))
            }
            "suplex_get_move_run_transcript" => {
                let query = super::move_run_output_arguments(args)?;
                Ok((
                    200,
                    json!(state.with_database(|db| moves::agent_output(
                        db,
                        principal,
                        &query.run_id,
                        &state.host_terminals,
                        query.cursor,
                        Some(query.limit as usize),
                    ))?),
                ))
            }
            "suplex_stop_move_run" => {
                let id = super::run_id_arguments(args)?;
                state.with_database(|db| moves::agent_stop(db, principal, &id))?;
                state
                    .host_terminals
                    .close_and_wait(&moves::shell::terminal_id(&id))
                    .await;
                Ok((204, Value::Null))
            }
            "suplex_archive_move_run" => {
                let id = super::run_id_arguments(args)?;
                state.with_database(|db| moves::agent_archive(db, principal, &id))?;
                state
                    .host_terminals
                    .close_and_wait(&moves::shell::terminal_id(&id))
                    .await;
                Ok((204, Value::Null))
            }
            "suplex_list_task_turns" => {
                let tool = super::turns_arguments(args)?;
                let query = crate::http::contracts::typed::agent_api::TaskTurnsQuery {
                    limit: tool.limit,
                    cursor: tool.cursor,
                };
                let turns = agent_turns::read(state, principal, &tool.task_id, &query).await?;
                Ok((200, serde_json::to_value(turns)?))
            }
            "suplex_get_task_session_history" => {
                let tool = super::session_history_arguments(args)?;
                Ok((
                    200,
                    agent_transcript::read(
                        state,
                        principal,
                        &tool.task_id,
                        &tool.session_id,
                        tool.before.as_deref(),
                    )
                    .await?,
                ))
            }
            _ => Err(format!("Suplex MCP tool is unsupported: {name}").into()),
        }
    }
}

/// The OAuth endpoint's error mapping: task and agent failures keep their own code.
pub fn failure(error: &(dyn std::error::Error + 'static)) -> (u16, Value) {
    let domain =
        |status: u16, message: &str, code: &str| (status, json!({"error": message, "code": code}));
    // A refused field keeps its `field`, `value`, and `reason`, as over HTTP.
    if let Some(TaskError::Agent {
        status,
        code,
        details,
        ..
    }) = error.downcast_ref()
    {
        let (status, mut body) = domain(*status, &error.to_string(), code);
        if let Some(body) = body.as_object_mut() {
            body.extend(details.clone());
        }
        return (status, body);
    }
    if let Some(TaskError::Failure { status, code, .. }) = error.downcast_ref() {
        return domain(*status, &error.to_string(), code);
    }
    if let Some(IdentityError::ExternalAgent {
        status,
        code,
        message,
    }) = error.downcast_ref()
    {
        return domain(*status, message, code);
    }
    if error.is::<InvalidArguments>() {
        return domain(400, "Invalid request", "request_invalid");
    }
    domain(500, "Internal server error", "internal_error")
}

impl ServerHandler for SuplexMcpRuntime {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::default();
        info.server_info.name = "suplex".into();
        info.server_info.version = "1.0.0".into();
        info.capabilities.tools = Some(Default::default());
        info
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        super::tool(name)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        // 2026-07-28 clients require a cache policy on list results. The tools
        // depend on this paired agent's delivery grant, so nothing is shared.
        Ok(ListToolsResult::with_all_items(TOOLS.clone())
            .with_ttl_ms(0)
            .with_cache_scope(rmcp::model::CacheScope::Private))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let args = request.arguments.unwrap_or_default();
        let (status, body) = match self.call(&request.name, &args).await {
            Ok(result) => result,
            Err(error) => failure(error.as_ref()),
        };
        let mut result = super::present(status, body);
        if status < 400 {
            result.is_error = None;
        }
        Ok(result.into())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use crate::http::routes::{
        agent_api::tests::agent,
        oauth::tests::{authorize, exchange, register},
    };

    /// Ports the in-process half of `tests/oauth-mcp.test.ts`: OAuth MCP drives the same agent task service.
    #[tokio::test]
    async fn oauth_mcp_lists_tools_and_calls_the_agent_task_service() {
        let agent = agent().await;
        let server = &agent.server;
        let client = register(server, "SDK integration").await;
        let verifier = "s".repeat(43);
        let code = authorize(server, &client, &verifier, "sdk-state").await;
        let token = exchange(server, &client, &code, &verifier).await.1["access_token"]
            .as_str()
            .unwrap()
            .to_owned();
        let bearer = format!("Bearer {token}");
        let mut id = 0;
        let mut rpc = async |method: &str, params: Value| {
            id += 1;
            let response = server
                .request(
                    reqwest::Method::POST,
                    "/mcp",
                    &[
                        ("authorization", bearer.as_str()),
                        ("accept", "application/json, text/event-stream"),
                        ("mcp-protocol-version", "2025-06-18"),
                    ],
                    Some(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})),
                )
                .await;
            assert_eq!(response.status(), 200);
            response.json::<Value>().await.unwrap()
        };
        let initialized = rpc("initialize", json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}})).await;
        assert_eq!(initialized["result"]["serverInfo"]["name"], "suplex");
        let listed = rpc("tools/list", json!({})).await;
        assert!(
            listed["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["name"] == "suplex_whoami")
        );
        let whoami = rpc(
            "tools/call",
            json!({"name": "suplex_whoami", "arguments": {}}),
        )
        .await;
        assert_eq!(whoami["result"]["structuredContent"]["status"], 200);
        assert!(
            whoami["result"]["structuredContent"]["body"]["agent"]["id"]
                .as_str()
                .unwrap()
                .starts_with("agent_")
        );
        let oauth_agent_id = whoami["result"]["structuredContent"]["body"]["agent"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let profiles = rpc(
            "tools/call",
            json!({"name": "suplex_list_profiles", "arguments": {"role": "worker"}}),
        )
        .await;
        assert_eq!(
            profiles["result"]["structuredContent"]["status"], 200,
            "{profiles}"
        );
        let token =
            whoami["result"]["structuredContent"]["body"]["projects"][0]["updatedAt"].clone();
        let denied = rpc("tools/call", json!({"name": "suplex_update_project_agents", "arguments": {"projectId": "project_api", "updatedAt": token, "idempotencyKey": "oauth-agents-1", "rootProfileId": "profile_native_root"}})).await;
        assert_eq!(
            denied["result"]["structuredContent"]["body"]["code"],
            "project_agents_grant_required"
        );
        let defaults_request = json!({"name": "suplex_update_project_delivery_defaults", "arguments": {
            "projectId": "project_api", "updatedAt": token, "idempotencyKey": "oauth-delivery-defaults", "runProjectTests": false
        }});
        let denied = rpc("tools/call", defaults_request.clone()).await;
        assert_eq!(
            denied["result"]["structuredContent"]["body"]["code"],
            "project_delivery_defaults_grant_required"
        );
        server.state.with_database(|database| {
            database.connection().execute(
                "UPDATE suplex_external_agents SET project_delivery_defaults_granted_at = '2026-10-05T00:00:00.000Z' WHERE id = ?1",
                [&oauth_agent_id],
            ).unwrap();
        });
        let updated = rpc("tools/call", defaults_request).await;
        assert_eq!(
            updated["result"]["structuredContent"]["status"], 200,
            "{updated}"
        );
        let refreshed = rpc(
            "tools/call",
            json!({"name": "suplex_whoami", "arguments": {}}),
        )
        .await;
        assert_eq!(
            refreshed["result"]["structuredContent"]["body"]["projects"][0]["deliveryDefaults"]["runProjectTests"],
            false
        );
        // OAuth has its own paired principal.  Grant that principal, rather
        // than the bridge fixture, and prove the next tool call observes it.
        agent.server.state.with_database(|database| {
            database.connection().execute(
                "UPDATE suplex_external_agents SET moves_granted_at = '2026-10-05T00:00:00.000Z' WHERE id = ?1",
                [&oauth_agent_id],
            ).unwrap();
        });
        let oauth_move = rpc("tools/call", json!({"name":"suplex_create_move","arguments":{
            "projectId":"project_api","name":"OAuth move","prompt":"Build it","runner":"task","workflow":"standard","deliveryTarget":"local_worktree","confirm":false,"idempotencyKey":"oauth-move-1"
        }})).await;
        assert_eq!(
            oauth_move["result"]["structuredContent"]["status"], 201,
            "{oauth_move}"
        );
        let oauth_move_id = oauth_move["result"]["structuredContent"]["body"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let oauth_run = rpc("tools/call", json!({"name":"suplex_start_move","arguments":{"moveId":oauth_move_id,"idempotencyKey":"oauth-run-1","inputs":{},"excludedPullRequests":[]}})).await;
        assert_eq!(
            oauth_run["result"]["structuredContent"]["status"], 201,
            "{oauth_run}"
        );
        let oauth_run_id = oauth_run["result"]["structuredContent"]["body"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        for (name, args, status) in [
            ("suplex_get_move", json!({"moveId":oauth_move_id}), 200),
            ("suplex_list_moves", json!({"projectId":"project_api"}), 200),
            (
                "suplex_list_move_runs",
                json!({"moveId":oauth_move_id}),
                200,
            ),
            ("suplex_get_move_run", json!({"runId":oauth_run_id}), 200),
            // Reading output needs the transcript grant, which this agent lacks.
            (
                "suplex_get_move_run_transcript",
                json!({"runId":oauth_run_id}),
                403,
            ),
            ("suplex_stop_move_run", json!({"runId":oauth_run_id}), 204),
            (
                "suplex_archive_move_run",
                json!({"runId":oauth_run_id}),
                204,
            ),
        ] {
            let result = rpc("tools/call", json!({"name":name,"arguments":args})).await;
            assert_eq!(
                result["result"]["structuredContent"]["status"], status,
                "{result}"
            );
        }
        // A partial update changes only the fields it names.
        let updated = rpc("tools/call", json!({"name":"suplex_update_move","arguments":{
            "moveId":oauth_move_id,"updatedAt":oauth_move["result"]["structuredContent"]["body"]["updatedAt"],
            "name":"OAuth move updated"
        }})).await;
        assert_eq!(
            updated["result"]["structuredContent"]["status"], 200,
            "{updated}"
        );
        let body = &updated["result"]["structuredContent"]["body"];
        assert_eq!(
            (body["name"].as_str(), body["deliveryTarget"].as_str()),
            (Some("OAuth move updated"), Some("local_worktree")),
            "{updated}"
        );
        // Archive and unarchive in process, with the archived list filter.
        let structured = |result: Value| result["result"]["structuredContent"].clone();
        let archived = structured(
            rpc(
                "tools/call",
                json!({"name":"suplex_archive_move","arguments":{"moveId":oauth_move_id}}),
            )
            .await,
        );
        assert_eq!(archived["status"], 200, "{archived}");
        assert!(archived["body"]["archivedAt"].is_string(), "{archived}");
        let listed = structured(rpc("tools/call", json!({"name":"suplex_list_moves","arguments":{"projectId":"project_api","archived":"true"}})).await);
        assert_eq!(
            listed["body"]["moves"][0]["id"],
            json!(oauth_move_id),
            "{listed}"
        );
        let refused = structured(rpc("tools/call", json!({"name":"suplex_start_move","arguments":{"moveId":oauth_move_id,"idempotencyKey":"oauth-move-run-2","inputs":{},"excludedPullRequests":[]}})).await);
        assert_eq!(
            (refused["status"].as_u64(), refused["body"]["code"].as_str()),
            (Some(409), Some("move_archived")),
            "{refused}"
        );
        let restored = structured(
            rpc(
                "tools/call",
                json!({"name":"suplex_unarchive_move","arguments":{"moveId":oauth_move_id}}),
            )
            .await,
        );
        assert_eq!(
            (restored["status"].as_u64(), &restored["body"]["archivedAt"]),
            (Some(200), &Value::Null),
            "{restored}"
        );
        let deleted = rpc("tools/call", json!({"name":"suplex_delete_move","arguments":{"moveId":oauth_move_id,"updatedAt":restored["body"]["updatedAt"]}})).await;
        assert_eq!(
            deleted["result"]["structuredContent"]["status"], 204,
            "{deleted}"
        );

        let foreign = agent
            .create("Created by another agent", "foreign-task-001")
            .await;
        let foreign_id = foreign["id"].as_str().unwrap();
        let read = rpc(
            "tools/call",
            json!({"name": "suplex_get_task", "arguments": {"taskId": foreign_id}}),
        )
        .await;
        assert_eq!(
            (
                read["result"]["structuredContent"]["status"].as_u64(),
                read["result"]["structuredContent"]["body"]["permittedCommands"].clone()
            ),
            (
                Some(200),
                json!([
                    "start_task",
                    "cancel_task",
                    "archive_task",
                    "duplicate_task"
                ])
            )
        );
        let cancelled = rpc("tools/call", json!({"name": "suplex_command_task", "arguments": {"taskId": foreign_id, "command": "cancel_task", "revision": read["result"]["structuredContent"]["body"]["revision"], "idempotencyKey": "oauth-shared-command"}})).await;
        assert_eq!(
            (
                cancelled["result"]["structuredContent"]["status"].as_u64(),
                cancelled["result"]["structuredContent"]["body"]["status"].as_str()
            ),
            (Some(200), Some("cancelled")),
            "{cancelled}"
        );

        let created = rpc("tools/call", json!({"name": "suplex_create_task", "arguments": {"projectId": "project_api", "title": "Created through remote MCP", "idempotencyKey": "sdk-create-1"}})).await;
        assert_eq!(
            created["result"]["structuredContent"]["status"], 201,
            "{created}"
        );
        let task_id = created["result"]["structuredContent"]["body"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let revision = created["result"]["structuredContent"]["body"]["revision"].clone();
        let unchanged = rpc("tools/call", json!({"name": "suplex_get_task", "arguments": {"taskId": task_id, "knownRevision": revision}})).await;
        assert_eq!(
            unchanged["result"]["structuredContent"],
            json!({"unchanged": true, "revision": revision})
        );
        let delivery = rpc(
            "tools/call",
            json!({"name": "suplex_get_task_delivery", "arguments": {"taskId": task_id}}),
        )
        .await;
        assert_eq!(
            delivery["result"]["structuredContent"]["body"],
            json!({"taskId": task_id, "taskStatus": "backlog", "revision": revision, "queue": {"projectConcurrencyLimited": false, "planConcurrencyLimited": false, "waitingOn": []}, "blocker": null, "delivery": null})
        );
        let summary = rpc(
            "tools/call",
            json!({"name": "suplex_list_tasks", "arguments": {"projectId": "project_api"}}),
        )
        .await;
        assert!(
            summary["result"]["structuredContent"]["body"]["tasks"][0]
                .get("integration")
                .is_none()
        );
        let invalid = rpc(
            "tools/call",
            json!({"name": "suplex_get_task", "arguments": {}}),
        )
        .await;
        assert_eq!(
            invalid["result"]["structuredContent"],
            json!({"status": 400, "body": {"error": "Invalid request", "code": "request_invalid"}})
        );
        let capabilities = rpc(
            "tools/call",
            json!({"name": "suplex_capabilities", "arguments": {}}),
        )
        .await;
        assert_eq!(
            capabilities["result"]["structuredContent"]["body"],
            crate::http::routes::agent_api::capabilities(
                true, false, true, false, false, true, false, false
            )
        );
    }
}
