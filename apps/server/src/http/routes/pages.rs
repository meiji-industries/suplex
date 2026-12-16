#![cfg_attr(not(test), deny(clippy::disallowed_types, clippy::disallowed_macros))]

use crate::http::access::with_cookies;
use crate::http::error::ApiError;
use crate::identity::auth::UserRole;
use axum::{
    Router,
    extract::{Path, RawQuery, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use chrono::Utc;

use crate::{
    http::{AppState, session, ui},
    identity::{auth::AuthUser, companies},
    projects::service,
};

use super::auth;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(root))
        .route("/oauth/consent", get(oauth_consent))
        .route("/admin", get(admin))
        .route("/admin/prompts", get(admin))
        .route("/admin/profiles", get(admin))
        .route("/admin/workflows", get(admin))
        .route("/admin/triggers", get(admin))
        .route("/admin/agents", get(admin))
        .route("/admin/providers", get(admin))
        .route("/admin/terminal", get(admin))
        .route("/admin/api-mcp", get(admin))
        .route("/admin/onboarding", get(admin_onboarding))
        .route("/admin/environment", get(admin))
        .route("/admin/experiments", get(admin))
        .route("/admin/backups", get(admin))
        .route("/admin/companies", get(admin))
        .route("/admin/access", get(admin))
        .route("/admin/invitations", get(admin))
        .route("/companies/{company_id}/settings", get(company_settings))
        .route("/profile", get(profile))
        .route("/billing", get(billing))
        .route("/templates", get(project_templates))
        .route("/projects/{project_id}/prompts", get(project_prompts))
        .route("/projects/{project_id}/templates", get(project_templates))
        .route("/projects/{project_id}", get(projects))
        .route("/projects", get(projects))
        .route("/tasks/{task_id}", get(tasks))
        .route("/tasks", get(tasks))
        .route("/today", get(today))
        .route("/board/{task_id}", get(board))
        .route("/board", get(board))
        .route("/timeline", get(timeline))
        .route("/moves/{move_id}/runs/{run_id}", get(moves))
        .route("/moves/{move_id}", get(moves))
        .route("/moves", get(moves))
        .route("/analytics", get(analytics))
        .route("/setup", get(setup))
        .route("/onboarding", get(onboarding))
        .route("/health", get(health))
        .route("/licenses", get(licenses))
}

fn redirect(location: &str) -> Response {
    (StatusCode::FOUND, [(header::LOCATION, location.to_owned())]).into_response()
}

fn page(view: &str, cookies: Vec<String>, state: &AppState) -> Response {
    let mut response = (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        ui::application_page(
            view,
            state.dev_assets_dir(),
            super::update::current_build(state.installation.is_some()),
        ),
    )
        .into_response();
    auth::append_cookies(&mut response, cookies);
    response
}

fn page_user(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(AuthUser, Vec<String>), Box<Response>> {
    let session = state
        .with_database(|database| {
            session::session_user(database, headers, Some(&state.session_config), Utc::now())
        })
        .map_err(ApiError::response)
        .map_err(Box::new)?;
    match session.user {
        Some(user) => Ok((user, session.set_cookies)),
        None => Err(Box::new(page("account-login", session.set_cookies, state))),
    }
}

/// `page_user` for the application: when this host uses the account service
/// and no account is linked yet, it shows the login view instead. The gate
/// reads only the local link row, never the hosted service.
fn app_page_user(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(AuthUser, Vec<String>), Box<Response>> {
    let (user, cookies) = page_user(state, headers)?;
    if state.accounts.is_none() || !session::is_local_recovery(headers) {
        return Ok((user, cookies));
    }
    match state.with_database(|database| crate::accounts::linked(database)) {
        Ok(Some(_)) => Ok((user, cookies)),
        Ok(None) => Err(Box::new(page("account-login", cookies, state))),
        Err(error) => Err(Box::new(with_cookies(ApiError::response(error), cookies))),
    }
}

fn authenticated_page(state: AppState, headers: HeaderMap, view: &str) -> Response {
    match app_page_user(&state, &headers) {
        Ok((_, cookies)) => page(view, cookies, &state),
        Err(response) => *response,
    }
}

async fn root(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    let (user, cookies) = match app_page_user(&state, &headers) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let destination = match state.with_database(|database| service::list(database, &user.id, None))
    {
        Ok(projects) if projects.is_empty() && user.role == UserRole::Admin => "/onboarding",
        Ok(_) => "/today",
        Err(source) => {
            return with_cookies(ApiError::response(source), cookies);
        }
    };
    let company = url::form_urlencoded::parse(query.as_deref().unwrap_or_default().as_bytes())
        .find(|(key, _)| key == "company")
        .map(|(_, value)| value.into_owned());
    let destination = if let Some(company) = company {
        format!(
            "{destination}?{}",
            url::form_urlencoded::Serializer::new(String::new())
                .append_pair("company", &company)
                .finish()
        )
    } else {
        destination.to_owned()
    };
    let mut response = redirect(&destination);
    auth::append_cookies(&mut response, cookies);
    response
}

async fn today(State(state): State<AppState>, headers: HeaderMap) -> Response {
    authenticated_page(state, headers, "today")
}

fn consent_request(raw_query: Option<&str>) -> Option<String> {
    let mut request = None;
    for (key, value) in url::form_urlencoded::parse(raw_query.unwrap_or_default().as_bytes()) {
        if key == "request" {
            if request.is_some() {
                return None;
            }
            request = Some(value.into_owned());
        }
    }
    let request = request?;
    let suffix = request.strip_prefix("oauth_request_")?;
    (suffix.len() == 32
        && suffix
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
    .then_some(request)
}

async fn oauth_consent(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let Some(request_id) = consent_request(raw_query.as_deref()) else {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "Invalid authorization request",
        )
            .into_response();
    };
    let (_, cookies) = match page_user(&state, &headers) {
        Ok(value) => value,
        Err(response) if response.status() == StatusCode::OK => {
            let return_to = format!("/oauth/consent?request={request_id}");
            let encoded: String =
                url::form_urlencoded::byte_serialize(return_to.as_bytes()).collect();
            return redirect(&format!("/auth?returnTo={encoded}"));
        }
        Err(response) => return *response,
    };
    let mut response = page("oauth-consent", cookies, &state);
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        axum::http::HeaderValue::from_static("no-referrer"),
    );
    response
}

async fn company_settings(
    State(state): State<AppState>,
    Path(company_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (user, cookies) = match app_page_user(&state, &headers) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    if user.role != UserRole::Admin
        || state
            .with_database(|database| {
                companies::require_company_access(database, &user.id, &company_id)
            })
            .is_err()
    {
        return with_cookies(
            (StatusCode::NOT_FOUND, "Not found").into_response(),
            cookies,
        );
    }
    page("company-settings", cookies, &state)
}

macro_rules! page_handler {
    ($name:ident, $view:literal) => {
        async fn $name(State(state): State<AppState>, headers: HeaderMap) -> Response {
            authenticated_page(state, headers, $view)
        }
    };
}

page_handler!(admin, "admin");
page_handler!(admin_onboarding, "onboarding");
page_handler!(profile, "profile");
page_handler!(billing, "billing");
page_handler!(project_templates, "project-templates");
page_handler!(project_prompts, "project-prompts");
page_handler!(projects, "projects");
page_handler!(tasks, "tasks");
page_handler!(board, "board");
page_handler!(timeline, "timeline");
page_handler!(moves, "moves");
page_handler!(analytics, "analytics");
page_handler!(setup, "setup");
page_handler!(onboarding, "onboarding");
page_handler!(licenses, "licenses");
async fn health(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let cookies = match page_user(&state, &headers) {
        Ok((_, cookies)) => cookies,
        Err(response) => return *response,
    };
    let snapshot = super::health::snapshot(&state, Vec::new(), None).await;
    let mut response = (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        super::health::health_page(
            &snapshot,
            state.dev_assets_dir(),
            super::update::current_build(state.installation.is_some()),
        ),
    )
        .into_response();
    // The desktop adopts a running server only when it serves the desktop's own installation.
    if let Some(id) = state
        .installation
        .as_ref()
        .and_then(|installation| header::HeaderValue::from_str(&installation.installation_id).ok())
    {
        response
            .headers_mut()
            .insert("x-suplex-installation-id", id);
    }
    with_cookies(response, cookies)
}

#[cfg(test)]
include!("../../../tests/routes/pages.rs");
