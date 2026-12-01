use crate::http::access::authorize;
use crate::http::access::with_cookies;
use crate::http::error::ApiError;
use std::error::Error;

use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};

use crate::{
    http::{
        AppState,
        contracts::typed::{
            Contract,
            auth::CompanyIdParams,
            projects::{
                IssueSearchQuery, LocalProjectCreate, OwnerParams, ProjectCreateBody,
                ProjectIdParams, ProjectPatch, ProjectTransferBody, RecentRepositoriesQuery,
                TaskSourceQuery,
            },
        },
        session,
        validation::{Valid, ValidPath, checked, valid},
    },
    projects::{provisioning, service},
};

use super::auth;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/projects", get(list_all))
        .route(
            "/api/companies/{company_id}/projects",
            get(list_company).post(create),
        )
        .route(
            "/api/companies/{company_id}/recent-repositories",
            get(recent_repositories),
        )
        .route(
            "/api/companies/{company_id}/repository-owners",
            get(repository_owners),
        )
        .route(
            "/api/companies/{company_id}/repository-owners/{owner}/repositories",
            get(owner_repositories),
        )
        .route("/api/projects/{project_id}", get(get_one).patch(update))
        .route("/api/projects/{project_id}/transfer", post(transfer))
        .route(
            "/api/projects/{project_id}/repository-status",
            get(repository_status),
        )
        .route(
            "/api/projects/{project_id}/repository-defaults",
            get(repository_defaults),
        )
        .route(
            "/api/projects/{project_id}/provider-instances",
            get(provider_instances),
        )
        .route("/api/projects/{project_id}/issues", get(issues))
        .route("/api/projects/{project_id}/task-sources", get(task_sources))
}

async fn repository_status(
    State(state): State<AppState>,
    ValidPath(ProjectIdParams { project_id }): ValidPath<ProjectIdParams>,
    headers: HeaderMap,
) -> Response {
    let (user_id, cookies) = match authorize(&state, &headers) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let project =
        match state.with_database(|database| service::get(database, &user_id, &project_id)) {
            Ok(project) => project,
            Err(error) => {
                return with_cookies(ApiError::response(error), cookies);
            }
        };
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        crate::projects::connection::check(
            &state.project_github.for_company(&project.company_id),
            &project.repository_path,
            project.repository.as_deref(),
            &project.base_branch,
        ),
    )
    .await;
    if let Err(error) =
        state.with_database(|database| service::get(database, &user_id, &project_id))
    {
        return with_cookies(ApiError::response(error), cookies);
    }
    let response = match result {
        Ok(result) => axum::Json(result).into_response(),
        // The checkout was not observed; report Ready so the timeout shows no checkout repair.
        Err(_) => axum::Json(crate::projects::connection::ConnectionStatus {
            status: "unavailable",
            message: "Repository check timed out. Try again.",
            method: "device",
            checkout: crate::projects::connection::CheckoutStatus::Ready,
            origin_repository: None,
            login: None,
            company_github_app: None,
        })
        .into_response(),
    };
    let mut response = with_cookies(response, cookies);
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

/// Query pairs as a JSON object; a repeated key keeps its last value.
fn query_object(uri: &axum::http::Uri) -> Value {
    Value::Object(
        url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
            .map(|(key, value)| (key.into_owned(), json!(value.into_owned())))
            .collect(),
    )
}

/// The configured tracker, else the project's GitHub Issues.
async fn issues(
    State(state): State<AppState>,
    ValidPath(ProjectIdParams { project_id }): ValidPath<ProjectIdParams>,
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
    headers: HeaderMap,
) -> Response {
    let query = match valid::<IssueSearchQuery>(query_object(&uri)) {
        Ok(search) => search.query,
        Err(response) => return *response,
    };
    let (user_id, cookies) = match authorize(&state, &headers) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let project =
        match state.with_database(|database| service::get(database, &user_id, &project_id)) {
            Ok(project) => project,
            Err(source) => {
                return with_cookies(ApiError::response(source), cookies);
            }
        };
    let tracker = match &project.integration {
        Some(integration) => serde_json::to_value(&integration.tracker).unwrap_or_default(),
        None => project.repository.as_ref().map_or(
            Value::Null,
            |repository| json!({"kind": "github", "repository": repository}),
        ),
    };
    if tracker.is_null() {
        return with_cookies(axum::Json(json!({"issues": []})).into_response(), cookies);
    }
    let found = async {
        crate::integrations::issue_tracker::IssueTracker::new(&project.company_id, &tracker)
            .await?
            .search(&query)
            .await
    };
    let response = match found.await {
        Ok(mut issues) => {
            if let Err(error) = state.with_database(|database| {
                for issue in &mut issues {
                    let (Some(kind), Some(id)) = (issue["kind"].as_str(), issue["id"].as_str())
                    else {
                        continue;
                    };
                    let owner = crate::tasks::repository::issue_owner(database, kind, id)?;
                    issue["usedBy"] = serde_json::to_value(owner)?;
                }
                Ok(())
            }) {
                return with_cookies(ApiError::response(error), cookies);
            }
            axum::Json(json!({"issues": issues})).into_response()
        }
        Err(error) => ApiError::response(error.to_string().into()),
    };
    with_cookies(response, cookies)
}

async fn task_sources(
    State(state): State<AppState>,
    ValidPath(ProjectIdParams { project_id }): ValidPath<ProjectIdParams>,
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
    headers: HeaderMap,
) -> Response {
    let kind = match valid::<TaskSourceQuery>(query_object(&uri)) {
        Ok(query) => query.kind,
        Err(response) => return *response,
    };
    let (user_id, cookies) = match authorize(&state, &headers) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let project =
        match state.with_database(|database| service::get(database, &user_id, &project_id)) {
            Ok(project) => project,
            Err(source) => {
                return with_cookies(ApiError::response(source), cookies);
            }
        };
    let response = match crate::tasks::sources::discover(&project, &kind).await {
        Ok(mut sources) => {
            if kind == "pull_request"
                && let Err(error) = annotate_pull_request_owners(&state, &project, &mut sources)
            {
                return with_cookies(ApiError::response(error), cookies);
            }
            axum::Json(sources).into_response()
        }
        Err(error) => ApiError::response(error),
    };
    with_cookies(response, cookies)
}

/// Mark each pull request that an open task already uses.
pub(crate) fn annotate_pull_request_owners(
    state: &AppState,
    project: &service::Project,
    sources: &mut serde_json::Value,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let Some(repository) = project.repository.as_deref() else {
        return Ok(());
    };
    let host = match &project.integration {
        Some(integration) => serde_json::to_value(&integration.repository)?["kind"]
            .as_str()
            .unwrap_or("github")
            .to_owned(),
        None => "github".to_owned(),
    };
    let Some(rows) = sources["sources"].as_array_mut() else {
        return Ok(());
    };
    state.with_database(|database| {
        for row in rows.iter_mut() {
            let Some(number) = row["number"].as_i64() else {
                continue;
            };
            let owner = crate::tasks::repository::pull_request_owner(
                database, "", &host, repository, number,
            )?;
            row["usedBy"] = serde_json::to_value(owner)?;
        }
        Ok(())
    })
}

async fn create(
    State(state): State<AppState>,
    ValidPath(CompanyIdParams { company_id }): ValidPath<CompanyIdParams>,
    headers: HeaderMap,
    Valid(body): Valid<ProjectCreateBody>,
) -> Response {
    if !session::csrf_allowed(&state.session_config, &headers, "POST", false) {
        return auth::error(StatusCode::FORBIDDEN, "request_origin_invalid");
    }
    let (user_id, cookies) = match authorize(&state, &headers) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let Some(roots) = state.project_roots.clone() else {
        return auth::error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
    };
    if let Err(error) = state
        .with_database(|database| service::admit_configuration(database, &user_id, &company_id))
    {
        return with_cookies(ApiError::response(error), cookies);
    }
    let operation = tokio::spawn(async move {
        // The plan check runs before a clone, so an installation at its
        // limit never provisions a repository it cannot keep.
        crate::billing::observe(&state, crate::billing::Limit::Projects).await;
        if let Err(error) = state.with_database(|database| {
            crate::billing::require(
                database,
                crate::billing::Limit::Projects,
                chrono::Utc::now(),
            )
        }) {
            return with_cookies(ApiError::response(error), cookies);
        }
        let response =
            match service::create_project(&state, &roots, &user_id, &company_id, &body).await {
                Ok(project) => (
                    StatusCode::CREATED,
                    axum::Json(service::response_project(&project)),
                )
                    .into_response(),
                Err(error) => ApiError::response(error),
            };
        with_cookies(response, cookies)
    });
    operation
        .await
        .unwrap_or_else(|_| auth::error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error"))
}

fn list_for(state: AppState, headers: HeaderMap, company_id: Option<String>) -> Response {
    let (user_id, cookies) = match authorize(&state, &headers) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let result =
        state.with_database(|database| service::list(database, &user_id, company_id.as_deref()));
    let response = match result {
        Ok(projects) => axum::Json(json!({"projects": projects.iter().map(service::response_project).collect::<Vec<_>>() })).into_response(),
        Err(source) => ApiError::response(source),
    };
    with_cookies(response, cookies)
}

async fn list_all(State(state): State<AppState>, headers: HeaderMap) -> Response {
    list_for(state, headers, None)
}

async fn list_company(
    State(state): State<AppState>,
    ValidPath(CompanyIdParams { company_id }): ValidPath<CompanyIdParams>,
    headers: HeaderMap,
) -> Response {
    list_for(state, headers, Some(company_id))
}

async fn get_one(
    State(state): State<AppState>,
    ValidPath(ProjectIdParams { project_id }): ValidPath<ProjectIdParams>,
    headers: HeaderMap,
) -> Response {
    let (user_id, cookies) = match authorize(&state, &headers) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let response =
        match state.with_database(|database| service::get(database, &user_id, &project_id)) {
            Ok(project) => axum::Json(service::response_project(&project)).into_response(),
            Err(source) => ApiError::response(source),
        };
    with_cookies(response, cookies)
}

/// Move the project to another company. Only an admin can do this.
async fn transfer(
    State(state): State<AppState>,
    ValidPath(ProjectIdParams { project_id }): ValidPath<ProjectIdParams>,
    headers: HeaderMap,
    Valid(body): Valid<ProjectTransferBody>,
) -> Response {
    let (user_id, cookies) =
        match crate::http::access::authorize_profile(&state, &headers, "POST", true) {
            Ok(value) => value,
            Err(response) => return *response,
        };
    let response = match state.with_database(|database| {
        service::transfer(
            database,
            state.artifact_root.as_deref(),
            &user_id,
            &project_id,
            &body.company_id,
            chrono::Utc::now(),
        )
    }) {
        Ok(project) => axum::Json(service::response_project(&project)).into_response(),
        Err(error) => ApiError::response(error),
    };
    with_cookies(response, cookies)
}

/// A full project body replaces the configuration; any other body patches the
/// fields it names.
async fn update(
    State(state): State<AppState>,
    ValidPath(ProjectIdParams { project_id }): ValidPath<ProjectIdParams>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let parsed = match auth::parsed_body(&headers, &body) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let patch = match checked(ProjectPatch::parse(parsed.as_ref())) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    if !session::csrf_allowed(&state.session_config, &headers, "PATCH", false) {
        return auth::error(StatusCode::FORBIDDEN, "request_origin_invalid");
    }
    let (user_id, cookies) = match authorize(&state, &headers) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let Some(roots) = state.project_roots.clone() else {
        return with_cookies(
            auth::error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error"),
            cookies,
        );
    };
    let existing = match state.with_database(|database| {
        let existing = service::get(database, &user_id, &project_id)?;
        service::admit_configuration(database, &user_id, &existing.company_id)?;
        Ok::<_, Box<dyn Error + Send + Sync>>(existing)
    }) {
        Ok(existing) => existing,
        Err(error) => {
            return with_cookies(ApiError::response(error), cookies);
        }
    };
    let response = if let Ok(full) = LocalProjectCreate::parse(parsed.as_ref()) {
        service::replace_project(&state, &roots, &user_id, &existing, &full).await
    } else {
        service::patch_project(&state, &roots, &user_id, &existing, &patch).await
    };
    let response = match response {
        Ok(project) => axum::Json(service::response_project(&project)).into_response(),
        Err(error) => ApiError::response(error),
    };
    with_cookies(response, cookies)
}

async fn repository_defaults(
    State(state): State<AppState>,
    ValidPath(ProjectIdParams { project_id }): ValidPath<ProjectIdParams>,
    headers: HeaderMap,
) -> Response {
    let (user_id, cookies) = match authorize(&state, &headers) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let response =
        match state.with_database(|database| service::get(database, &user_id, &project_id)) {
            Ok(project) => {
                let (setup_command, verification_command) =
                    provisioning::infer_commands(std::path::Path::new(&project.repository_path));
                axum::Json(json!({
                    "setupCommand": setup_command,
                    "verificationCommand": verification_command
                }))
                .into_response()
            }
            Err(source) => ApiError::response(source),
        };
    with_cookies(response, cookies)
}

async fn provider_instances(
    State(state): State<AppState>,
    ValidPath(ProjectIdParams { project_id }): ValidPath<ProjectIdParams>,
    headers: HeaderMap,
) -> Response {
    let (user_id, cookies) = match authorize(&state, &headers) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let response = match state
        .with_database(|database| service::list_provider_instances(database, &user_id, &project_id))
    {
        Ok(instances) => axum::Json(json!({"instances": instances})).into_response(),
        Err(source) => ApiError::response(source),
    };
    with_cookies(response, cookies)
}

async fn repository_owners(
    State(state): State<AppState>,
    ValidPath(CompanyIdParams { company_id }): ValidPath<CompanyIdParams>,
    headers: HeaderMap,
) -> Response {
    let (user_id, cookies) = match authorize(&state, &headers) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    if let Err(response) = state
        .with_database(|database| {
            crate::identity::companies::require_company_access(database, &user_id, &company_id)
        })
        .map(|_| ())
        .map_err(ApiError::response)
    {
        return with_cookies(response, cookies);
    }
    let result = provisioning::github_owners(&state.project_github).await;
    let response = match result {
        Ok(owners) => axum::Json(json!({"owners": owners})).into_response(),
        Err(error) => ApiError::response(Box::new(error)),
    };
    with_cookies(response, cookies)
}

#[derive(serde::Serialize, ts_rs::TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
struct RecentRepositories {
    repositories: Vec<provisioning::RecentRepository>,
    next_page: Option<u32>,
}

/// Suggestions for a new project, newest pushed first.
async fn recent_repositories(
    State(state): State<AppState>,
    ValidPath(CompanyIdParams { company_id }): ValidPath<CompanyIdParams>,
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
    headers: HeaderMap,
) -> Response {
    let page = match valid::<RecentRepositoriesQuery>(query_object(&uri)) {
        Ok(query) => query.page,
        Err(response) => return *response,
    };
    let (user_id, cookies) = match authorize(&state, &headers) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    if let Err(response) = state
        .with_database(|database| {
            crate::identity::companies::require_company_access(database, &user_id, &company_id)
        })
        .map(|_| ())
        .map_err(ApiError::response)
    {
        return with_cookies(response, cookies);
    }
    let response = match provisioning::recent_github_repositories(&state.project_github, page).await
    {
        Ok((repositories, next_page)) => axum::Json(RecentRepositories {
            repositories,
            next_page,
        })
        .into_response(),
        Err(error) => ApiError::response(Box::new(error)),
    };
    with_cookies(response, cookies)
}

async fn owner_repositories(
    State(state): State<AppState>,
    ValidPath(OwnerParams { company_id, owner }): ValidPath<OwnerParams>,
    headers: HeaderMap,
) -> Response {
    let (user_id, cookies) = match authorize(&state, &headers) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    if let Err(response) = state
        .with_database(|database| {
            crate::identity::companies::require_company_access(database, &user_id, &company_id)
        })
        .map(|_| ())
        .map_err(ApiError::response)
    {
        return with_cookies(response, cookies);
    }
    let result = provisioning::github_repositories(&state.project_github, &owner).await;
    let response = match result {
        Ok(repositories) => axum::Json(json!({"repositories": repositories})).into_response(),
        Err(error) => ApiError::response(Box::new(error)),
    };
    with_cookies(response, cookies)
}

#[cfg(test)]
include!("../../../tests/routes/projects.rs");
