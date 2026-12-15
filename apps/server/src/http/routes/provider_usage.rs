//! Read-only provider usage and quota endpoints for the sidebar indicator,
//! Settings -> Providers, and Analytics.

use std::time::Duration;

use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, header::CACHE_CONTROL},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::Utc;

use crate::{
    http::{
        AppState,
        access::{authorize, with_cookies},
        error::ApiError,
    },
    profiles::{provider_instances, provider_usage},
};

const REFRESH_WAIT_TIMEOUT: Duration = Duration::from_secs(6);

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/provider-usage", get(read_usage))
        .route("/api/provider-usage/refresh", post(refresh_usage))
}

async fn read_usage(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let (_, cookies) = match authorize(&state, &headers) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let instances = match state.with_database(|database| provider_instances::list_all(database)) {
        Ok(instances) => instances,
        Err(error) => return with_cookies(ApiError::response(error), cookies),
    };
    let body = provider_usage::build_response(&provider_usage::HOST, &instances, Utc::now());
    let mut response = Json(body).into_response();
    response.headers_mut().insert(
        CACHE_CONTROL,
        "private, no-store".parse().expect("cache header"),
    );
    with_cookies(response, cookies)
}

async fn refresh_usage(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let (_, cookies) = match authorize(&state, &headers) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let (instances, keys) = match state.with_database(|database| {
        let instances = provider_instances::list_all(database)?;
        let keys = provider_usage::tracked_keys(database);
        Ok((instances, keys))
    }) {
        Ok(value) => value,
        Err(error) => return with_cookies(ApiError::response(error), cookies),
    };
    provider_usage::HOST
        .refresh_keys(&keys, REFRESH_WAIT_TIMEOUT)
        .await;
    let body = provider_usage::build_response(&provider_usage::HOST, &instances, Utc::now());
    let mut response = Json(body).into_response();
    response.headers_mut().insert(
        CACHE_CONTROL,
        "private, no-store".parse().expect("cache header"),
    );
    with_cookies(response, cookies)
}
