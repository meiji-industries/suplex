//! Provider instances and interactive provider sign-in panes.

use crate::http::access::with_cookies;
use crate::http::error::ApiError;
use crate::identity::auth::UserRole;
use std::collections::HashMap;

use axum::{
    Json, Router,
    extract::{Path, RawQuery, State, ws::WebSocketUpgrade},
    http::{HeaderMap, StatusCode, header::CACHE_CONTROL},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use rusqlite::OptionalExtension;
use serde::Serialize;
use serde_json::{Value, json};
use ts_rs::TS;

use crate::{
    http::{
        AppState,
        contracts::typed::projects::{
            ProviderInstanceCreateBody, ProviderInstanceReorderBody, ProviderParams,
        },
        validation::{Valid, valid},
    },
    integrations::herdr_bridge,
    profiles::{
        connection_cache::{self, ConnectionKey, ProviderConnection, ProviderConnectionStatus},
        provider_connection::{self, connection_from_health},
        provider_instances, provider_login, provider_readiness,
    },
    tasks::control::HarnessKind,
    terminals::{self, Bridge, Mode},
};

#[derive(Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ProviderLoginResponse {
    pub pane_id: String,
}

#[derive(Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ProviderConnectionResponse {
    pub status: ProviderConnectionStatus,
    pub summary: String,
    /// A task turn failed authentication on this login and no later turn or
    /// sign-in cleared it. The local probe in `status` cannot test model access.
    pub runtime_auth_failed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub account: Option<String>,
    /// The command that signs in to this login on the host.
    pub login_command: String,
}

use super::{
    auth,
    profiles::authorize,
    task_pane::{TerminalSession, origin_allowed, run_terminal, terminal_size},
};

pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/api/admin/provider-instances",
            get(list_instances).post(create_instance),
        )
        .route(
            "/api/admin/provider-instances/reorder",
            post(reorder_instances),
        )
        .route(
            "/api/admin/provider-instances/{instance_id}",
            delete(delete_instance),
        )
        .route(
            "/api/admin/provider-instances/{instance_id}/login",
            post(instance_login),
        )
        .route(
            "/api/admin/provider-instances/{instance_id}/connection",
            get(instance_connection),
        )
        .route(
            "/api/admin/providers/{provider_id}/login",
            post(provider_login),
        )
        .route(
            "/api/admin/providers/{provider_id}/connection",
            get(provider_connection),
        )
        .route(
            "/api/admin/providers/{provider_id}/install",
            post(provider_install),
        )
        .route("/api/admin/provider-login/{pane_id}", delete(close_login))
        .route(
            "/api/admin/provider-login/{pane_id}/terminal",
            get(terminal),
        )
}

async fn list_instances(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let (user_id, cookies) = match authorize(&state, &headers, "GET", false) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let instances = state
        .with_database(|database| provider_instances::list(database, &user_id))
        .map_err(ApiError::response);
    let instances = match instances {
        Ok(instances) => instances,
        Err(response) => return with_cookies(response, cookies),
    };
    let inherited = std::env::vars().collect::<HashMap<_, _>>();
    let mut listed = Vec::new();
    for mut instance in instances {
        let provider = instance["provider"]
            .as_str()
            .unwrap_or("claude-code")
            .to_owned();
        let home = instance["homeDirectory"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let environment =
            provider_readiness::instance_environment(&provider, Some(&home), inherited.clone());
        let check = provider_readiness::check(&provider, Some(environment), true).await;
        let readiness = json!({"status": check["status"], "summary": check["summary"], "details": check["details"]});
        instance["connection"] = connection_from_health(&readiness);
        instance["readiness"] = json!({"status": check["status"], "summary": check["summary"]});
        listed.push(instance);
    }
    with_cookies(Json(json!({"instances": listed})).into_response(), cookies)
}

async fn reorder_instances(
    State(state): State<AppState>,
    headers: HeaderMap,
    Valid(input): Valid<ProviderInstanceReorderBody>,
) -> Response {
    let (user_id, cookies) = match authorize(&state, &headers, "POST", true) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let response = match state
        .with_database(|database| {
            provider_instances::reorder(database, &user_id, &input.provider, &input.instance_ids)
        })
        .map_err(ApiError::response)
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(response) => response,
    };
    with_cookies(response, cookies)
}

async fn create_instance(
    State(state): State<AppState>,
    headers: HeaderMap,
    Valid(input): Valid<ProviderInstanceCreateBody>,
) -> Response {
    let (user_id, cookies) = match authorize(&state, &headers, "POST", false) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let created = state
        .with_database(|database| {
            provider_instances::create(database, &user_id, &input.provider, &input.label)
        })
        .map_err(ApiError::response);
    let response = match created {
        Ok(instance) => (StatusCode::CREATED, Json(instance)).into_response(),
        Err(response) => response,
    };
    with_cookies(response, cookies)
}

async fn delete_instance(
    State(state): State<AppState>,
    Path(instance_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (user_id, cookies) = match authorize(&state, &headers, "DELETE", false) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let response = match state
        .with_database(|database| provider_instances::delete(database, &user_id, &instance_id))
        .map_err(ApiError::response)
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(response) => response,
    };
    with_cookies(response, cookies)
}

/// Opens a sign-in or install pane; a Herdr or terminal failure is a 503 the
/// admin can act on. `command` receives whether the pane is a host terminal.
async fn open_pane(
    state: AppState,
    target: String,
    label: String,
    purpose: &str,
    connection_key: Option<ConnectionKey>,
    command: impl FnOnce(bool) -> String + Send + 'static,
) -> Response {
    let host = state.with_database(|database| terminals::host_enabled(database));
    let opened = tokio::task::spawn_blocking(move || {
        let command = command(host);
        let cwd = std::env::current_dir()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        let logins = &state.provider_logins;
        if host {
            logins
                .start_host(
                    &state.herdr,
                    &target,
                    &label,
                    &command,
                    &cwd,
                    connection_key,
                )
                .map_err(|_| ())
        } else {
            logins
                .start(
                    &state.herdr,
                    &target,
                    &label,
                    &command,
                    &cwd,
                    connection_key,
                )
                .map_err(|_| ())
        }
    })
    .await;
    match opened {
        Ok(Ok(session)) => {
            let mut response = Json(ProviderLoginResponse {
                pane_id: session.pane_id,
            })
            .into_response();
            response.headers_mut().insert(
                CACHE_CONTROL,
                "private, no-store".parse().expect("cache header"),
            );
            response
        }
        _ if host => auth::error(
            StatusCode::SERVICE_UNAVAILABLE,
            &format!("Suplex could not open {purpose} terminal."),
        ),
        _ => auth::error(
            StatusCode::SERVICE_UNAVAILABLE,
            &format!("Suplex could not open {purpose} pane. Check Herdr on the Suplex host."),
        ),
    }
}

async fn start(
    state: AppState,
    target: String,
    label: String,
    provider: String,
    home: Option<String>,
) -> Response {
    let connection_key = HarnessKind::parse(&provider).map(|kind| ConnectionKey {
        provider: kind,
        home_directory: home.clone(),
    });
    open_pane(
        state,
        target,
        label,
        "a sign-in",
        connection_key,
        move |_| provider_login::login_command(&provider, home.as_deref()),
    )
    .await
}

fn connection_response(provider: &str, key: Option<&ConnectionKey>, value: &Value) -> Response {
    let observed = ProviderConnection::from_value(value);
    let account = value["account"]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let home = key.and_then(|key| key.home_directory.as_deref());
    let login_command = match home {
        Some(home) => provider_login::login_command(provider, Some(home)),
        None => provider_readiness::login_remedy(provider).to_owned(),
    };
    let mut response = Json(ProviderConnectionResponse {
        status: observed.status,
        summary: observed.summary,
        runtime_auth_failed: key.is_some_and(|key| connection_cache::HOST.auth_failed(key)),
        account,
        login_command,
    })
    .into_response();
    response.headers_mut().insert(
        CACHE_CONTROL,
        "private, no-store".parse().expect("cache header"),
    );
    response
}

async fn provider_connection(
    State(state): State<AppState>,
    Path(provider_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = valid::<ProviderParams>(json!({"providerId": provider_id})) {
        return *response;
    }
    let (_, cookies) = match authorize(&state, &headers, "GET", true) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    if let Err(response) = provider_enabled(&state, &provider_id) {
        return with_cookies(*response, cookies);
    }
    let value = provider_connection::provider_connection_with(&provider_id, true).await;
    let key = HarnessKind::parse(&provider_id).map(|provider| ConnectionKey {
        provider,
        home_directory: None,
    });
    if let Some(key) = &key {
        connection_cache::HOST.record(key, ProviderConnection::from_value(&value));
    }
    with_cookies(
        connection_response(&provider_id, key.as_ref(), &value),
        cookies,
    )
}

async fn instance_connection(
    State(state): State<AppState>,
    Path(instance_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (user_id, cookies) = match authorize(&state, &headers, "GET", true) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let instance = state
        .with_database(|database| provider_instances::list(database, &user_id))
        .map_err(ApiError::response)
        .map(|instances| {
            instances
                .into_iter()
                .find(|instance| instance["id"] == instance_id)
        });
    let response = match instance {
        Err(response) => response,
        Ok(None) => auth::error(StatusCode::NOT_FOUND, "Not found"),
        Ok(Some(instance)) => {
            let provider = instance["provider"]
                .as_str()
                .unwrap_or("claude-code")
                .to_owned();
            let home = instance["homeDirectory"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let inherited = std::env::vars().collect::<HashMap<_, _>>();
            let environment =
                provider_readiness::instance_environment(&provider, Some(&home), inherited);
            let check = provider_readiness::check(&provider, Some(environment), true).await;
            let value = connection_from_health(&check);
            let key = HarnessKind::parse(&provider).map(|provider| ConnectionKey {
                provider,
                home_directory: Some(home),
            });
            if let Some(key) = &key {
                connection_cache::HOST.record(key, ProviderConnection::from_value(&value));
            }
            connection_response(&provider, key.as_ref(), &value)
        }
    };
    with_cookies(response, cookies)
}

async fn provider_login(
    State(state): State<AppState>,
    Path(provider_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = valid::<ProviderParams>(json!({"providerId": provider_id})) {
        return *response;
    }
    let (_, cookies) = match authorize(&state, &headers, "POST", true) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    if let Err(response) = provider_enabled(&state, &provider_id) {
        return with_cookies(*response, cookies);
    }
    let response = start(
        state,
        format!("provider:{provider_id}"),
        provider_id.clone(),
        provider_id,
        None,
    )
    .await;
    with_cookies(response, cookies)
}

/// Suplex does not sign in to or install Antigravity while its experiment is off.
fn provider_enabled(state: &AppState, provider_id: &str) -> Result<(), Box<Response>> {
    let antigravity_enabled = state.with_database(|database| {
        crate::platform::experiments::is_enabled(
            database,
            crate::platform::experiments::Experiment::Antigravity,
        )
    });
    crate::runtimes::antigravity::cli::require_enabled(provider_id, antigravity_enabled)
        .map_err(|message| Box::new(auth::error(StatusCode::UNPROCESSABLE_ENTITY, message)))
}

async fn provider_install(
    State(state): State<AppState>,
    Path(provider_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = valid::<ProviderParams>(json!({"providerId": provider_id})) {
        return *response;
    }
    let (_, cookies) = match authorize(&state, &headers, "POST", true) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    if let Err(response) = provider_enabled(&state, &provider_id) {
        return with_cookies(*response, cookies);
    }
    let response = open_pane(
        state,
        format!("install:{provider_id}"),
        provider_id.clone(),
        "an install",
        None,
        move |host| provider_login::install_command(&provider_id, host),
    )
    .await;
    with_cookies(response, cookies)
}

async fn instance_login(
    State(state): State<AppState>,
    Path(instance_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (user_id, cookies) = match authorize(&state, &headers, "POST", true) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let instance = state
        .with_database(|database| provider_instances::list(database, &user_id))
        .map_err(ApiError::response)
        .map(|instances| {
            instances
                .into_iter()
                .find(|instance| instance["id"] == instance_id)
        });
    let response = match instance {
        Err(response) => response,
        Ok(None) => auth::error(StatusCode::NOT_FOUND, "Not found"),
        Ok(Some(instance)) => {
            let text = |key: &str| instance[key].as_str().unwrap_or_default().to_owned();
            start(
                state,
                format!("instance:{instance_id}"),
                text("label"),
                text("provider"),
                Some(text("homeDirectory")),
            )
            .await
        }
    };
    with_cookies(response, cookies)
}

async fn close_login(
    State(state): State<AppState>,
    Path(pane_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (_, cookies) = match authorize(&state, &headers, "DELETE", true) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let logins = state.clone();
    let closed =
        tokio::task::spawn_blocking(move || logins.provider_logins.close(&logins.herdr, &pane_id))
            .await
            .ok()
            .flatten();
    let response = if let Some(session) = closed {
        if let Some(key) = session.connection_key {
            connection_cache::HOST.invalidate(&key);
            crate::profiles::provider_usage::HOST.invalidate_login(&key);
        }
        StatusCode::NO_CONTENT.into_response()
    } else {
        auth::error(StatusCode::NOT_FOUND, "Not found")
    };
    with_cookies(response, cookies)
}

fn admin(state: &AppState, user_id: &str) -> bool {
    state.with_database(|database| {
        database
            .connection()
            .query_row(
                "SELECT role FROM suplex_users WHERE id = ?1 AND status = 'active'",
                [user_id],
                |row| row.get::<_, UserRole>(0),
            )
            .optional()
            .ok()
            .flatten()
            .is_some_and(|role| role == UserRole::Admin)
    })
}

async fn terminal(
    State(state): State<AppState>,
    Path(pane_id): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let (cols, rows) = match terminal_size(query.as_deref()) {
        Ok(size) => size,
        Err(response) => return *response,
    };
    let (user_id, cookies) = match authorize(&state, &headers, "GET", false) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let mut response = upgrade.on_upgrade(move |mut socket| async move {
        let refusal = if !origin_allowed(&headers, &state.session_config.reachable_address) {
            Some((4403, "origin"))
        } else if !admin(&state, &user_id) {
            Some((4403, "access"))
        } else {
            None
        };
        let login = if refusal.is_some() {
            None
        } else {
            state.provider_logins.get(&pane_id)
        };
        let bridge = match login {
            Some(login) if login.host => state
                .provider_logins
                .attach_host(&pane_id)
                .map(Bridge::Host),
            Some(_) => {
                let (connection, events) = herdr_bridge::open(
                    state.herdr.clone(),
                    pane_id.clone(),
                    Some(cols as f64),
                    Some(rows as f64),
                    Mode::Control,
                );
                Some(Bridge::Herdr(connection, events))
            }
            None => None,
        };
        let Some(bridge) = bridge else {
            let (code, reason) = refusal.unwrap_or((4404, "not found"));
            let frame = axum::extract::ws::CloseFrame {
                code,
                reason: reason.into(),
            };
            let _ = socket
                .send(axum::extract::ws::Message::Close(Some(frame)))
                .await;
            return;
        };
        if let Bridge::Host(viewer) = &bridge {
            viewer.resize(cols as f64, rows as f64);
        }
        let session = TerminalSession {
            pane_id: pane_id.clone(),
            read_only: false,
            cols,
            rows,
            ended_code: 1000,
        };
        run_terminal(socket, session, bridge, || {
            if !admin(&state, &user_id) {
                Some((4403, "access revoked"))
            } else if state.provider_logins.get(&pane_id).is_none() {
                Some((4404, "pane closed"))
            } else {
                None
            }
        })
        .await;
    });
    auth::append_cookies(&mut response, cookies);
    response
}

#[cfg(test)]
include!("../../../tests/routes/provider_login.rs");
