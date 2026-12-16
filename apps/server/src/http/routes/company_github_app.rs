#![cfg_attr(not(test), deny(clippy::disallowed_types, clippy::disallowed_macros))]

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
    routing::{delete, get, post},
};
use serde::Deserialize;
use uuid::Uuid;

use crate::{
    http::{AppState, access, error::ApiError, session},
    identity::companies,
    integrations::company_github_app::{CompanyApp, SetupError, valid_slug},
    shared::PublicFailure,
};

pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/api/companies/{company}/github-app",
            get(status).post(start).delete(disconnect),
        )
        .route("/api/companies/{company}/github-app/verify", post(verify))
        .route("/api/companies/{company}/github-app/setup", delete(cancel))
        .route(
            "/api/companies/{company}/github-app/register",
            get(register),
        )
        .route(
            "/api/companies/{company}/github-app/install/{state}",
            get(install),
        )
}

fn authorize(
    state: &AppState,
    headers: &HeaderMap,
    company: &str,
    method: &str,
) -> Result<(CompanyApp, String, Vec<String>), Box<Response>> {
    let (user, cookies) = access::authorize_profile(state, headers, method, true)?;
    state
        .with_database(|db| companies::require_admin_company(db, &user, company))
        .map_err(|err| {
            Box::new(access::with_cookies(
                ApiError::response(err),
                cookies.clone(),
            ))
        })?;
    let app = CompanyApp::open(company).ok().flatten();
    #[cfg(test)]
    let app = test_override(company)
        .and_then(|(root, _)| CompanyApp::open_in(&root, company).ok())
        .or(app);
    let app = app.ok_or_else(|| {
        Box::new(respond(
            PublicFailure::new(503, "Company GitHub App setup is not available").into_response(),
            cookies.clone(),
        ))
    })?;
    Ok((app, user, cookies))
}

fn respond(mut response: Response, cookies: Vec<String>) -> Response {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        "no-store".parse().expect("static header"),
    );
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        "no-referrer".parse().expect("static header"),
    );
    access::with_cookies(response, cookies)
}

fn setup_error() -> Response {
    PublicFailure::new(
        502,
        "Suplex could not complete GitHub App setup. Return to company settings and retry.",
    )
    .into_response()
}

fn setup_failure(error: SetupError) -> Response {
    let (status, message) = match error {
        SetupError::BadRequest(message) => (400, message),
        SetupError::Conflict(message) => (409, message),
        SetupError::Unavailable(message) => (502, message),
    };
    PublicFailure::new(status, message).into_response()
}

async fn status(
    State(state): State<AppState>,
    Path(company): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (app, user, cookies) = match authorize(&state, &headers, &company, "GET") {
        Ok(value) => value,
        Err(response) => return *response,
    };
    respond(
        app.status(&user)
            .map_or_else(|_| setup_error(), |status| Json(status).into_response()),
        cookies,
    )
}

#[derive(Deserialize)]
struct Start {
    organization: String,
}

async fn start(
    State(state): State<AppState>,
    Path(company): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Start>,
) -> Response {
    let (app, user, cookies) = match authorize(&state, &headers, &company, "POST") {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let organization = body.organization.trim();
    if !valid_slug(organization) {
        return respond(
            PublicFailure::new(400, "Enter a GitHub organization login").into_response(),
            cookies,
        );
    }
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    let origin = headers
        .get(session::VERIFIED_ORIGIN_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .or_else(|| {
            host.filter(|_| session::is_loopback_host(&state.session_config, host))
                .map(|host| format!("http://{host}"))
        });
    let Some(origin) = origin else {
        return respond(
            PublicFailure::new(400, "Open Suplex at its configured HTTPS address").into_response(),
            cookies,
        );
    };
    let response = app
        .start(&company, user, organization, &origin)
        .await
        .map_or_else(setup_failure, |manifest| Json(manifest).into_response());
    respond(response, cookies)
}

#[derive(Deserialize)]
struct Registration {
    state: Uuid,
    code: String,
}

async fn register(
    State(state): State<AppState>,
    Path(company): Path<String>,
    headers: HeaderMap,
    Query(query): Query<Registration>,
) -> Response {
    let (app, user, cookies) = match authorize(&state, &headers, &company, "GET") {
        Ok(value) => value,
        Err(response) => return *response,
    };
    #[cfg(test)]
    let api = test_override(&company).map(|(_, api)| api);
    let result = tokio::spawn(async move {
        #[cfg(test)]
        if let Some(api) = api {
            return app.register_at(&user, query.state, &query.code, &api).await;
        }
        app.register(&user, query.state, &query.code).await
    })
    .await;
    let response = match result {
        Ok(Ok(url)) => {
            state.read_cache.invalidate_company(&company);
            Redirect::to(&url).into_response()
        }
        _ => Redirect::to(&settings_url(&company, "error")).into_response(),
    };
    respond(response, cookies)
}

async fn install(
    State(state): State<AppState>,
    Path((company, challenge)): Path<(String, Uuid)>,
    headers: HeaderMap,
) -> Response {
    let (app, user, cookies) = match authorize(&state, &headers, &company, "GET") {
        Ok(value) => value,
        Err(response) => return *response,
    };
    #[cfg(test)]
    let connected = match test_override(&company) {
        Some((_, api)) => app.connect_at(&user, Some(challenge), &api).await.is_ok(),
        None => app.connect(&user, Some(challenge)).await.is_ok(),
    };
    #[cfg(not(test))]
    let connected = app.connect(&user, Some(challenge)).await.is_ok();
    if connected {
        state.read_cache.invalidate_company(&company);
    }
    let result = if connected { "connected" } else { "error" };
    respond(
        Redirect::to(&settings_url(&company, result)).into_response(),
        cookies,
    )
}

async fn verify(
    State(state): State<AppState>,
    Path(company): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (app, user, cookies) = match authorize(&state, &headers, &company, "POST") {
        Ok(value) => value,
        Err(response) => return *response,
    };
    #[cfg(test)]
    let connect_result = match test_override(&company) {
        Some((_, api)) => app.connect_at(&user, None, &api).await,
        None => app.connect(&user, None).await,
    };
    #[cfg(not(test))]
    let connect_result = app.connect(&user, None).await;
    if connect_result.is_ok() {
        state.read_cache.invalidate_company(&company);
    }
    let response = match connect_result.and_then(|()| {
        app.status(&user)
            .map_err(|_| SetupError::Unavailable("Suplex could not read GitHub App status."))
    }) {
        Ok(status) => Json(status).into_response(),
        Err(error) => setup_failure(error),
    };
    respond(response, cookies)
}

fn settings_url(company: &str, result: &str) -> String {
    format!("/companies/{company}/settings?githubApp={result}#github-app")
}

async fn cancel(
    State(state): State<AppState>,
    Path(company): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (app, user, cookies) = match authorize(&state, &headers, &company, "DELETE") {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let response = app.cancel(&user).await.map_or_else(
        |_| setup_error(),
        |()| {
            state.read_cache.invalidate_company(&company);
            StatusCode::NO_CONTENT.into_response()
        },
    );
    respond(response, cookies)
}

async fn disconnect(
    State(state): State<AppState>,
    Path(company): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (app, _, cookies) = match authorize(&state, &headers, &company, "DELETE") {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let response = app.disconnect().await.map_or_else(
        |_| setup_error(),
        |()| {
            state.read_cache.invalidate_company(&company);
            StatusCode::NO_CONTENT.into_response()
        },
    );
    respond(response, cookies)
}

#[cfg(test)]
fn test_overrides()
-> &'static std::sync::Mutex<std::collections::HashMap<String, (std::path::PathBuf, String)>> {
    static OVERRIDES: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, (std::path::PathBuf, String)>>,
    > = std::sync::OnceLock::new();
    OVERRIDES.get_or_init(Default::default)
}

#[cfg(test)]
fn test_override(company: &str) -> Option<(std::path::PathBuf, String)> {
    test_overrides().lock().unwrap().get(company).cloned()
}

#[cfg(test)]
include!("../../../tests/routes/company_github_app.rs");
