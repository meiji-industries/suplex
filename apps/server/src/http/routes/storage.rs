//! On-demand storage cleanup. Any signed-in member can preview and run it for
//! the tasks they can archive. Both routes measure storage and read tasks when
//! they run; they do not depend on a health snapshot or a storage alert.

use std::path::PathBuf;

use axum::{
    Json, Router,
    extract::{RawQuery, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::Utc;

use crate::{
    http::{
        AppState,
        access::{authorize, authorize_method, with_cookies},
        contracts::typed::{
            agent_api::query_object,
            storage::{StorageCleanupBody, StorageCleanupQuery},
        },
        error::ApiError,
        validation::{Valid, valid},
    },
    tasks::archive::cleanup::{self, CleanupParameters, StorageRoots},
};

use super::auth;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/system/storage/cleanup-preview", get(cleanup_preview))
        .route("/api/system/storage/cleanup", post(cleanup_run))
}

fn roots(state: &AppState) -> StorageRoots {
    StorageRoots {
        worktree: state
            .project_roots
            .as_ref()
            .map(|roots| roots.worktrees.clone()),
        artifact: state.artifact_root.clone(),
    }
}

fn database_path(state: &AppState) -> Option<PathBuf> {
    state.with_database(|database| {
        database
            .connection()
            .path()
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
    })
}

fn internal_error(cookies: Vec<String>) -> Response {
    with_cookies(
        auth::error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error"),
        cookies,
    )
}

async fn cleanup_preview(
    State(state): State<AppState>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let query = match valid::<StorageCleanupQuery>(query_object(raw_query.as_deref())) {
        Ok(query) => query,
        Err(response) => return *response,
    };
    let (user_id, cookies) = match authorize(&state, &headers) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let Some(database_path) = database_path(&state) else {
        return internal_error(cookies);
    };
    let parameters = CleanupParameters {
        older_than_days: query.older_than_days,
        include_cancelled: query.include_cancelled(),
    };
    let roots = roots(&state);
    // Directory sizes and the storage probe block, so they leave the async workers free.
    let result = tokio::task::spawn_blocking(move || {
        cleanup::preview(&database_path, &roots, &user_id, parameters, Utc::now())
    })
    .await;
    match result {
        Ok(Ok(preview)) => with_cookies(Json(preview).into_response(), cookies),
        Ok(Err(error)) => with_cookies(ApiError::response(error), cookies),
        Err(_) => internal_error(cookies),
    }
}

async fn cleanup_run(
    State(state): State<AppState>,
    headers: HeaderMap,
    Valid(request): Valid<StorageCleanupBody>,
) -> Response {
    let (user_id, cookies) = match authorize_method(&state, &headers, "POST") {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let Some(database_path) = database_path(&state) else {
        return internal_error(cookies);
    };
    let parameters = CleanupParameters {
        older_than_days: request.older_than_days,
        include_cancelled: request.include_cancelled,
    };
    let roots = roots(&state);
    // The spawned cleanup finishes even if the browser disconnects, so its
    // archives keep their audit and the key records the result.
    let operation = tokio::spawn(async move {
        cleanup::run(
            &database_path,
            &roots,
            &user_id,
            parameters,
            &request.idempotency_key,
            Utc::now(),
        )
        .await
    });
    match operation.await {
        Ok(Ok(outcome)) => {
            if outcome.ran {
                for task_id in &outcome.archived_task_ids {
                    state.host_terminals.close_task(task_id, false);
                }
            }
            with_cookies(Json(outcome.response).into_response(), cookies)
        }
        Ok(Err(error)) => with_cookies(ApiError::response(error), cookies),
        Err(_) => internal_error(cookies),
    }
}

#[cfg(test)]
include!("../../../tests/routes/storage.rs");
