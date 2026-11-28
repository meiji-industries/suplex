//! Read-only specialist routes: the definitions with their agents and
//! trigger status, and the routing a project would apply to a request.

use axum::{
    Json, Router,
    extract::{OriginalUri, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::{Value, json};

use crate::{
    http::{
        AppState,
        access::{authorize, authorize_profile, with_cookies},
        contracts::typed::projects::{ProjectIdParams, SpecialistRoutingQuery},
        error::ApiError,
        validation::{ValidPath, valid},
    },
    projects::service as projects,
    specialists::{self, service},
};

pub fn router() -> Router<AppState> {
    Router::new().route("/api/specialists", get(list)).route(
        "/api/projects/{project_id}/specialist-routing",
        get(routing),
    )
}

fn query_object(uri: &axum::http::Uri) -> Value {
    Value::Object(
        url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
            .map(|(key, value)| (key.into_owned(), json!(value.into_owned())))
            .collect(),
    )
}

/// Every built-in definition, the agents that carry it, and its trigger status.
async fn list(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let (_, cookies) = match authorize_profile(&state, &headers, "GET", false) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let response =
        match state.with_database(|database| service::list(database, specialists::catalog())) {
            Ok(listing) => Json(listing).into_response(),
            Err(error) => ApiError::response(error),
        };
    with_cookies(response, cookies)
}

/// The specialist and agents that task creation would choose for this request.
async fn routing(
    State(state): State<AppState>,
    ValidPath(ProjectIdParams { project_id }): ValidPath<ProjectIdParams>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> Response {
    let query = match valid::<SpecialistRoutingQuery>(query_object(&uri)) {
        Ok(query) => query,
        Err(response) => return *response,
    };
    let (user_id, cookies) = match authorize(&state, &headers) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let response = match state.with_database(|database| {
        let project = projects::get(database, &user_id, &project_id)?;
        service::route(database, &project, &query.request())
    }) {
        Ok(routing) => Json(routing).into_response(),
        Err(error) => ApiError::response(error),
    };
    with_cookies(response, cookies)
}

#[cfg(test)]
include!("../../../tests/routes/specialists.rs");
