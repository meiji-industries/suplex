//! Telemetry for agent surfaces: the pairing exchange, `/api/agent` and
//! `/api/hermes`, `/mcp`, and `suplex mcp`, which calls the Agent API with a
//! `suplex-mcp/<version>` client header. A handler names the authenticated
//! agent with [`authenticated`]; this layer records what the response shows.
//! It reads only the method, the matched route template, the status, the
//! client header shape, and the response `code`. On the task commands route,
//! [`task_command`] and [`task_state`] also name the allowlisted command and the
//! state of the task it read. Recording never changes the response.

use std::cell::RefCell;

use axum::{
    body::{Body, HttpBody, to_bytes},
    extract::{MatchedPath, Request, State},
    http::header,
    middleware::Next,
    response::Response,
};
use chrono::Utc;
use serde_json::{Map, Value, json};

use super::AppState;
use crate::telemetry::agent::{self, Surface};

/// Error bodies larger than this are not read for a code.
const MAX_ERROR_BODY: usize = 64 * 1024;

#[derive(Clone, Debug, Default)]
struct Agent {
    agent_id: String,
    company_id: String,
    profile_id: Option<String>,
}

/// The command a task commands request sent and the task state it read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TaskCommand {
    command: Option<&'static str>,
    task_status: Option<&'static str>,
    task_archived: Option<bool>,
}

#[derive(Clone, Debug, Default)]
struct Context {
    agent: Option<Agent>,
    task_command: TaskCommand,
}

tokio::task_local! {
    static CONTEXT: RefCell<Context>;
}

/// Names the agent that this request authenticated as, for the events of this request.
pub(crate) fn authenticated(agent_id: &str, company_id: &str, profile_id: Option<&str>) {
    let _ = CONTEXT.try_with(|context| {
        context.borrow_mut().agent = Some(Agent {
            agent_id: agent_id.to_owned(),
            company_id: company_id.to_owned(),
            profile_id: profile_id.map(str::to_owned),
        });
    });
}

/// Names the command that a task commands request sent: a `TASK_COMMANDS`
/// value, or `other` for any other text.
pub(crate) fn task_command(command: &str) {
    let _ = CONTEXT.try_with(|context| {
        context.borrow_mut().task_command.command = Some(agent::task_command(command));
    });
}

/// Names the state of the task that a task command read.
pub(crate) fn task_state(status: crate::tasks::control::TaskStatus, archived: bool) {
    let _ = CONTEXT.try_with(|context| {
        let mut context = context.borrow_mut();
        context.task_command.task_status = Some(status.as_str());
        context.task_command.task_archived = Some(archived);
    });
}

/// The task commands route template of each agent API prefix.
fn commands_route(route: &str) -> bool {
    matches!(
        route,
        "/api/agent/tasks/{task_id}/commands" | "/api/hermes/tasks/{task_id}/commands"
    )
}

const PAIRING_ROUTES: [&str; 4] = [
    "/api/agent/pairing/exchange",
    "/api/agent/pair",
    "/api/hermes/pairing/exchange",
    "/api/hermes/pair",
];

fn surface(path: &str, user_agent: Option<&str>) -> Option<Surface> {
    if path == "/mcp" {
        return Some(Surface::Mcp);
    }
    if !(path.starts_with("/api/agent/") || path.starts_with("/api/hermes/")) {
        return None;
    }
    Some(if agent::client_version(user_agent).is_some() {
        Surface::Cli
    } else {
        Surface::AgentApi
    })
}

/// The `code` of an agent error body, or `error` for `/mcp`, which puts its code there.
fn response_code(surface: Surface, body: &[u8]) -> Option<String> {
    let value = serde_json::from_slice::<Value>(body).ok()?;
    let field = if surface == Surface::Mcp {
        "error"
    } else {
        "code"
    };
    value.get(field)?.as_str().map(str::to_owned)
}

pub(crate) async fn observe(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let user_agent = request
        .headers()
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let Some(surface) = surface(request.uri().path(), user_agent.as_deref()) else {
        return next.run(request).await;
    };
    let method = agent::method(request.method().as_str());
    let route = agent::route(
        request
            .extensions()
            .get::<MatchedPath>()
            .map(MatchedPath::as_str),
    );
    let cli_version = agent::client_version(user_agent.as_deref());
    let (response, context) = CONTEXT
        .scope(RefCell::new(Context::default()), async move {
            let response = next.run(request).await;
            let context = CONTEXT.with(|context| context.borrow().clone());
            (response, context)
        })
        .await;
    let task_command = if commands_route(&route) {
        context.task_command
    } else {
        TaskCommand::default()
    };
    let status = response.status().as_u16();
    // Only a body known to be small is read, so the response always reaches the client whole.
    let small = response
        .body()
        .size_hint()
        .upper()
        .is_some_and(|size| size <= MAX_ERROR_BODY as u64);
    let (response, code) = if status >= 400 && small {
        let (parts, body) = response.into_parts();
        match to_bytes(body, MAX_ERROR_BODY).await {
            Ok(bytes) => {
                let code = response_code(surface, &bytes);
                (Response::from_parts(parts, Body::from(bytes)), code)
            }
            Err(_) => (Response::from_parts(parts, Body::empty()), None),
        }
    } else {
        (response, None)
    };
    let observation = Observation {
        surface,
        method,
        route,
        status,
        code: agent::error_code(code.as_deref()),
        cli_version,
        task_command,
        agent: context.agent,
    };
    if observation.worth_recording() {
        state.with_database(|database| observation.record(database));
    }
    response
}

struct Observation {
    surface: Surface,
    method: &'static str,
    route: String,
    status: u16,
    code: &'static str,
    cli_version: Option<String>,
    task_command: TaskCommand,
    agent: Option<Agent>,
}

impl Observation {
    fn agent_properties(&self) -> Map<String, Value> {
        let mut properties = Map::new();
        if let Some(agent) = &self.agent {
            properties.insert("agent_id".into(), json!(agent.agent_id));
            if let Some(profile_id) = &agent.profile_id {
                properties.insert("profile_id".into(), json!(agent::profile_hash(profile_id)));
            }
        }
        properties
    }

    /// The deduplication key of a successful MCP or `suplex mcp` request.
    fn success_key(&self, hour: &str) -> Option<String> {
        let agent = self.agent.as_ref()?;
        match self.surface {
            Surface::Mcp => Some(format!("mcp_connected:{}:{hour}", agent.agent_id)),
            Surface::Cli => Some(format!("cli_invoked:mcp:{}:{hour}", agent.agent_id)),
            Surface::AgentApi => None,
        }
    }

    /// False when the request can record nothing, so most agent requests never take the database lock.
    fn worth_recording(&self) -> bool {
        self.status >= 400 || self.success_key("").is_some()
    }

    fn record(&self, database: &crate::platform::database::SuplexDatabase) {
        let now = Utc::now();
        let hour = agent::hour(now);
        let company_id = self.agent.as_ref().map(|agent| agent.company_id.as_str());
        let agent_key = self
            .agent
            .as_ref()
            .map_or("anonymous", |agent| agent.agent_id.as_str());
        if self.status < 400 {
            if self.agent.is_none() {
                return;
            }
            match self.surface {
                Surface::Mcp => {
                    agent::record(
                        database,
                        "mcp_connected",
                        company_id,
                        self.agent_properties(),
                        &self.success_key(&hour).unwrap_or_default(),
                        now,
                    );
                }
                Surface::Cli => {
                    let mut properties = self.agent_properties();
                    properties.insert("command".into(), json!("mcp"));
                    properties.insert("cli_version".into(), json!(self.cli_version));
                    agent::record(
                        database,
                        "cli_invoked",
                        company_id,
                        properties,
                        &self.success_key(&hour).unwrap_or_default(),
                        now,
                    );
                }
                Surface::AgentApi => {}
            }
            return;
        }
        let failure = json!({"status": self.status, "error_code": self.code});
        if PAIRING_ROUTES.contains(&self.route.as_str()) {
            agent::record(
                database,
                "agent_pairing_failed",
                None,
                failure.as_object().cloned().unwrap_or_default(),
                &format!("agent_pairing_failed:{}:{}:{hour}", self.status, self.code),
                now,
            );
        }
        if self.surface == Surface::Mcp && matches!(self.status, 401 | 403) {
            agent::record(
                database,
                "mcp_auth_failed",
                None,
                failure.as_object().cloned().unwrap_or_default(),
                &format!("mcp_auth_failed:{}:{}:{hour}", self.status, self.code),
                now,
            );
        }
        let mut properties = self.agent_properties();
        properties.extend([
            ("exception_source".into(), json!(self.surface.as_str())),
            ("http_method".into(), json!(self.method)),
            ("http_route".into(), json!(self.route)),
            ("status".into(), json!(self.status)),
            ("error_code".into(), json!(self.code)),
        ]);
        if let Some(version) = &self.cli_version {
            properties.insert("cli_version".into(), json!(version));
        }
        let task_command = self.task_command;
        if let Some(command) = task_command.command {
            properties.insert("command".into(), json!(command));
        }
        if let Some(status) = task_command.task_status {
            properties.insert("task_status".into(), json!(status));
        }
        if let Some(archived) = task_command.task_archived {
            properties.insert("task_archived".into(), json!(archived));
        }
        // Each refused command and task state is its own event within the hour.
        let command_key = task_command.command.map_or_else(String::new, |command| {
            format!(
                ":{command}:{}:{}",
                task_command.task_status.unwrap_or("unread"),
                task_command
                    .task_archived
                    .map_or("unread", |archived| if archived {
                        "archived"
                    } else {
                        "open"
                    })
            )
        });
        agent::record(
            database,
            "agent_request_failed",
            company_id,
            properties,
            &format!(
                "agent_request_failed:{}:{}:{}:{}:{}{command_key}:{agent_key}:{hour}",
                self.surface.as_str(),
                self.method,
                self.route,
                self.status,
                self.code
            ),
            now,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surfaces_follow_the_path_and_the_bridge_header() {
        assert_eq!(surface("/mcp", None), Some(Surface::Mcp));
        assert_eq!(surface("/api/agent/tasks", None), Some(Surface::AgentApi));
        assert_eq!(
            surface("/api/hermes/me", Some("suplex-mcp/1.2.3")),
            Some(Surface::Cli)
        );
        assert_eq!(
            surface("/api/agent/me", Some("suplex-mcp/1.2.3 extra")),
            Some(Surface::AgentApi)
        );
        assert_eq!(surface("/api/tasks", None), None);
    }

    #[test]
    fn only_the_code_field_is_read() {
        assert_eq!(
            response_code(
                Surface::AgentApi,
                br#"{"error":"Pairing failed","code":"pairing_invalid"}"#
            )
            .as_deref(),
            Some("pairing_invalid")
        );
        assert_eq!(
            response_code(Surface::AgentApi, br#"{"error":"Invalid request"}"#),
            None
        );
        assert_eq!(
            response_code(Surface::Mcp, br#"{"error":"invalid_token"}"#).as_deref(),
            Some("invalid_token")
        );
    }
}
