//! Moves: list, create, edit, delete, archive, start, and read run history.

#![cfg_attr(not(test), deny(clippy::disallowed_types, clippy::disallowed_macros))]

use crate::http::error::ApiError;
use std::error::Error;

use axum::{
    Json, Router,
    extract::{OriginalUri, Path, RawQuery, State, ws::WebSocketUpgrade},
    http::{HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::Utc;

use crate::{
    http::{
        AppState,
        contracts::typed::{
            agent_api::query_object,
            moves::{CompanyMovesParams, MoveBody, MoveRunBody},
            tasks::ArchivedQuery,
        },
        session,
        validation::{Valid, ValidPath, valid},
    },
    identity::companies,
    moves,
    platform::database::SuplexDatabase,
};

use super::{
    auth,
    task_pane::{TerminalSession, origin_allowed, run_terminal, terminal_size},
};
use crate::terminals::Bridge;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/companies/{company_id}/moves", get(list).post(create))
        .route(
            "/api/moves/{move_id}",
            get(read).patch(update).delete(delete),
        )
        .route("/api/moves/{move_id}/archive", post(archive_move))
        .route("/api/moves/{move_id}/unarchive", post(unarchive_move))
        .route("/api/moves/{move_id}/runs", get(runs).post(start))
        .route(
            "/api/projects/{project_id}/move-recommendations",
            post(recommend),
        )
        .route("/api/move-runs/{run_id}", get(run))
        .route("/api/move-runs/{run_id}/archive", post(archive))
        .route("/api/move-runs/{run_id}/transcript", get(transcript))
        .route(
            "/api/move-runs/{run_id}/terminal",
            get(terminal).delete(end),
        )
}

fn observed(state: &AppState, run: moves::MoveRunResponse) -> moves::MoveRunResponse {
    moves::observed(&state.host_terminals, run)
}

pub(super) fn admitted(
    state: &AppState,
    headers: &HeaderMap,
    method: &Method,
) -> Result<(String, Vec<String>), Box<Response>> {
    if !session::csrf_allowed(&state.session_config, headers, method.as_str(), false) {
        return Err(Box::new(auth::error(
            StatusCode::FORBIDDEN,
            "request_origin_invalid",
        )));
    }
    let session = state
        .with_database(|database| {
            session::session_user(database, headers, Some(&state.session_config), Utc::now())
        })
        .map_err(|error| Box::new(ApiError::response(error)))?;
    match session.user {
        Some(user) => Ok((user.id, session.set_cookies)),
        None => {
            let mut response = auth::error(StatusCode::UNAUTHORIZED, "Authentication required");
            auth::append_cookies(&mut response, session.set_cookies);
            Err(Box::new(response))
        }
    }
}

fn respond<T: serde::Serialize>(
    state: &AppState,
    headers: &HeaderMap,
    method: Method,
    status: StatusCode,
    operation: impl FnOnce(&mut SuplexDatabase, &str) -> Result<T, Box<dyn Error + Send + Sync>>,
) -> Response {
    let (user_id, cookies) = match admitted(state, headers, &method) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let mut response = match state.with_database(|database| operation(database, &user_id)) {
        Ok(_) if status == StatusCode::NO_CONTENT => status.into_response(),
        Ok(value) => (status, Json(value)).into_response(),
        Err(error) => ApiError::response(error),
    };
    auth::append_cookies(&mut response, cookies);
    response
}

/// `?archived=true` lists only archived moves, as the task list does.
async fn list(
    State(state): State<AppState>,
    ValidPath(CompanyMovesParams { company_id }): ValidPath<CompanyMovesParams>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> Response {
    let archived = match valid::<ArchivedQuery>(query_object(uri.query())) {
        Ok(query) => query.archived.as_deref() == Some("true"),
        Err(response) => return *response,
    };
    respond(
        &state,
        &headers,
        Method::GET,
        StatusCode::OK,
        |database, user_id| {
            let mut list = moves::list(database, user_id, &company_id, archived)?;
            list.moves = list
                .moves
                .into_iter()
                .map(|item| moves::observed_move(&state.host_terminals, item))
                .collect();
            Ok(list)
        },
    )
}

async fn create(
    State(state): State<AppState>,
    ValidPath(CompanyMovesParams { company_id }): ValidPath<CompanyMovesParams>,
    headers: HeaderMap,
    Valid(body): Valid<MoveBody>,
) -> Response {
    respond(
        &state,
        &headers,
        Method::POST,
        StatusCode::CREATED,
        |database, user_id| moves::create(database, user_id, &company_id, body),
    )
}

async fn update(
    State(state): State<AppState>,
    Path(move_id): Path<String>,
    headers: HeaderMap,
    Valid(body): Valid<MoveBody>,
) -> Response {
    respond(
        &state,
        &headers,
        Method::PATCH,
        StatusCode::OK,
        |database, user_id| {
            moves::update(database, user_id, &move_id, body)
                .map(|item| moves::observed_move(&state.host_terminals, item))
        },
    )
}

/// One move, archived or not.
async fn read(
    State(state): State<AppState>,
    Path(move_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    respond(
        &state,
        &headers,
        Method::GET,
        StatusCode::OK,
        |database, user_id| {
            moves::get(database, user_id, &move_id)
                .map(|item| moves::observed_move(&state.host_terminals, item))
        },
    )
}

/// Archive answers 409 while a run of the move is live in the host terminals.
async fn archive_move(
    State(state): State<AppState>,
    Path(move_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    respond(
        &state,
        &headers,
        Method::POST,
        StatusCode::OK,
        |database, user_id| {
            moves::archive_move(database, user_id, &move_id, &state.host_terminals)
                .map(|item| moves::observed_move(&state.host_terminals, item))
        },
    )
}

async fn unarchive_move(
    State(state): State<AppState>,
    Path(move_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    respond(
        &state,
        &headers,
        Method::POST,
        StatusCode::OK,
        |database, user_id| {
            moves::unarchive_move(database, user_id, &move_id, &state.host_terminals)
                .map(|item| moves::observed_move(&state.host_terminals, item))
        },
    )
}

async fn delete(
    State(state): State<AppState>,
    Path(move_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    respond(
        &state,
        &headers,
        Method::DELETE,
        StatusCode::NO_CONTENT,
        |database, user_id| moves::delete(database, user_id, &move_id),
    )
}

async fn runs(
    State(state): State<AppState>,
    Path(move_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    respond(
        &state,
        &headers,
        Method::GET,
        StatusCode::OK,
        |database, user_id| {
            let mut runs = moves::runs(database, user_id, &move_id)?;
            runs.runs = runs
                .runs
                .into_iter()
                .map(|run| observed(&state, run))
                .collect();
            Ok(runs)
        },
    )
}

async fn start(
    State(state): State<AppState>,
    Path(move_id): Path<String>,
    headers: HeaderMap,
    Valid(body): Valid<MoveRunBody>,
) -> Response {
    let (user_id, cookies) = match admitted(&state, &headers, &Method::POST) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let mut response =
        match moves::start(&state, moves::RunActor::User(&user_id), &move_id, body).await {
            Ok((true, run)) => (StatusCode::CREATED, Json(observed(&state, run))).into_response(),
            Ok((false, run)) => Json(observed(&state, run)).into_response(),
            Err(error) => ApiError::response(error),
        };
    auth::append_cookies(&mut response, cookies);
    response
}

async fn run(
    State(state): State<AppState>,
    Path(run_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    respond(
        &state,
        &headers,
        Method::GET,
        StatusCode::OK,
        |database, user_id| {
            Ok(observed(
                &state,
                moves::get_run(database, user_id, &run_id)?,
            ))
        },
    )
}

async fn end(
    State(state): State<AppState>,
    Path(run_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let response = respond(
        &state,
        &headers,
        Method::DELETE,
        StatusCode::NO_CONTENT,
        |database, user_id| moves::require_run_edit(database, user_id, &run_id),
    );
    closing(&state, &run_id, response).await
}

/// Proposed moves for a project, read by its default Worker. Nothing is saved.
async fn recommend(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (user_id, cookies) = match admitted(&state, &headers, &Method::POST) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let mut response = match moves::recommend::recommend(&state, &user_id, &project_id).await {
        Ok(recommendations) => Json(recommendations).into_response(),
        Err(error) => ApiError::response(error),
    };
    auth::append_cookies(&mut response, cookies);
    response
}

async fn transcript(
    State(state): State<AppState>,
    Path(run_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    respond(
        &state,
        &headers,
        Method::GET,
        StatusCode::OK,
        |database, user_id| moves::transcript(database, user_id, &run_id),
    )
}

/// Archiving also closes the terminal, so no hidden run stays live.
async fn archive(
    State(state): State<AppState>,
    Path(run_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let response = respond(
        &state,
        &headers,
        Method::POST,
        StatusCode::NO_CONTENT,
        |database, user_id| moves::archive_run(database, user_id, &run_id),
    );
    closing(&state, &run_id, response).await
}

/// Closes the run's terminal after an authorized stop or archive, and answers
/// once the run's result is recorded.
async fn closing(state: &AppState, run_id: &str, response: Response) -> Response {
    if response.status().is_success() {
        state
            .host_terminals
            .close_and_wait(&moves::shell::terminal_id(run_id))
            .await;
    }
    response
}

async fn terminal(
    State(state): State<AppState>,
    Path(run_id): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let (cols, rows) = match terminal_size(query.as_deref()) {
        Ok(size) => size,
        Err(response) => return *response,
    };
    let (user_id, cookies) = match admitted(&state, &headers, &Method::GET) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let id = moves::shell::terminal_id(&run_id);
    // A run terminal is an interactive host shell, so only an admin attaches.
    let allowed = state.with_database(|database| {
        companies::require_admin(database, &user_id).is_ok()
            && moves::get_run(database, &user_id, &run_id).is_ok()
    });
    let mut response = upgrade.on_upgrade(move |mut socket| async move {
        let viewer =
            if !origin_allowed(&headers, &state.session_config.reachable_address) || !allowed {
                None
            } else {
                state.host_terminals.attach(&id)
            };
        let Some(viewer) = viewer else {
            let frame = axum::extract::ws::CloseFrame {
                code: 4404,
                reason: "terminal closed".into(),
            };
            let _ = socket
                .send(axum::extract::ws::Message::Close(Some(frame)))
                .await;
            return;
        };
        viewer.resize(cols as f64, rows as f64);
        let session = TerminalSession {
            pane_id: id.clone(),
            read_only: false,
            cols,
            rows,
            ended_code: 1000,
        };
        run_terminal(socket, session, Bridge::Host(viewer), || {
            (!state.host_terminals.contains(&id)).then_some((4404, "terminal closed"))
        })
        .await;
    });
    auth::append_cookies(&mut response, cookies);
    response
}

#[cfg(test)]
include!("../../../tests/routes/moves.rs");
