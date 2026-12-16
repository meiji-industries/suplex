use crate::platform::system_events::{self, REQUEST_ID};
use axum::{
    extract::{MatchedPath, Request},
    middleware::Next,
    response::Response,
};
use serde_json::json;
use std::time::Instant;

fn http_log_level(method: &str, path: &str, status: u16) -> u8 {
    if status >= 500 {
        50
    } else if status == 405 && path == "/mcp" && matches!(method, "GET" | "HEAD") {
        // Streamable HTTP MCP clients probe GET/HEAD /mcp for an optional SSE stream.
        20
    } else if status >= 400 {
        40
    } else if method == "GET" || method == "HEAD" {
        20
    } else {
        30
    }
}

pub(super) async fn request(request: Request, next: Next) -> Response {
    let method = request.method().to_string();
    let path = request.uri().path().to_owned();
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|matched| matched.as_str().to_owned());
    let started = Instant::now();
    REQUEST_ID
        .scope(uuid::Uuid::new_v4().to_string(), async move {
            let response = next.run(request).await;
            let status = response.status().as_u16();
            super::panics::report_if_internal_error(&method, route.as_deref(), &response);
            let level = http_log_level(&method, &path, status);
            system_events::emit(json!({
                "type":"http", "state":"completed", "level":level,
                "method":method, "url":path, "status":status,
                "durationMs":started.elapsed().as_millis() as u64,
            }));
            response
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router,
        response::IntoResponse,
        routing::{get, post},
    };
    use serde_json::Value;

    #[tokio::test]
    async fn requests_and_failures_are_correlated_without_credentials() {
        let logs = system_events::install_for_test();
        let prefix = format!("/logging-{}", uuid::Uuid::new_v4());
        let router = Router::new()
            .route(&format!("{prefix}/ok"), get(|| async { "ok" }))
            .route(&format!("{prefix}/mutate"), post(|| async { "ok" }))
            .route(
                &format!("{prefix}/fail"),
                get(|| async {
                    crate::shared::public_failure("provider secret=do-not-leak".into())
                        .into_response()
                }),
            )
            .route(
                &format!("{prefix}/reject"),
                get(|| async {
                    crate::shared::public_failure(
                        crate::shared::PublicFailure::new(422, "Rejected").into(),
                    )
                    .into_response()
                }),
            )
            .layer(axum::middleware::from_fn(request));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = reqwest::Client::new();
        for (method, path, expected) in [
            ("GET", "ok", 200),
            ("POST", "mutate", 200),
            ("GET", "fail", 500),
            ("GET", "reject", 422),
        ] {
            let response = client
                .request(
                    method.parse().unwrap(),
                    format!("http://{address}{prefix}/{path}?token=query-secret"),
                )
                .header("cookie", "suplex_session=cookie-secret")
                .header("authorization", "Bearer header-secret")
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
            if expected == 500 {
                assert_eq!(
                    response.json::<Value>().await.unwrap(),
                    json!({"error":"Internal server error"})
                );
            }
        }
        server.abort();
        let raw = std::fs::read_to_string(logs.join("system.log")).unwrap();
        let records: Vec<Value> = raw
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let requests: Vec<_> = records
            .iter()
            .filter(|record| {
                record["url"]
                    .as_str()
                    .is_some_and(|url| url.starts_with(&prefix))
            })
            .collect();
        assert_eq!(requests.len(), 4);
        for (record, level) in requests.iter().zip([20, 30, 50, 40]) {
            assert_eq!(record["level"], level);
            assert!(record["durationMs"].is_number());
            assert!(record["requestId"].is_string());
            assert!(!record["url"].as_str().unwrap().contains('?'));
        }
        let errors: Vec<_> = records
            .iter()
            .filter(|record| {
                record["type"] == "failure"
                    && requests
                        .iter()
                        .any(|request| request["requestId"] == record["requestId"])
            })
            .collect();
        assert_eq!(errors.len(), 2);
        assert!(errors.iter().any(|error| {
            error["reason"]
                .as_str()
                .unwrap()
                .contains("provider [REDACTED]")
        }));
        assert!(errors.iter().any(|error| error["reason"] == "Rejected"));
        let relevant = format!("{requests:?}{errors:?}");
        for secret in [
            "do-not-leak",
            "query-secret",
            "cookie-secret",
            "header-secret",
        ] {
            assert!(!relevant.contains(secret));
        }
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_500_and_a_caught_panic_are_reported_once_by_route_template() {
        let (_guard, collected) = crate::telemetry::exceptions::isolate_for_test();
        let prefix = format!("/exceptions-{}", uuid::Uuid::new_v4().simple());
        let router = Router::new()
            .route(
                &format!("{prefix}/{{id}}/fail"),
                get(|| async { axum::http::StatusCode::INTERNAL_SERVER_ERROR }),
            )
            .route(
                &format!("{prefix}/{{id}}/panic"),
                get(|| async {
                    if true {
                        panic!("token=sk-live-1234 in /home/ada/secret-repo");
                    }
                    "unreachable"
                }),
            )
            .route(&format!("{prefix}/{{id}}/ok"), get(|| async { "ok" }))
            .layer(axum::middleware::from_fn(super::super::panics::contain))
            .layer(axum::middleware::from_fn(request));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = reqwest::Client::new();
        for (path, status) in [("fail", 500), ("panic", 500), ("ok", 200)] {
            let response = client
                .get(format!("http://{address}{prefix}/ada-private-id/{path}"))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), status, "{path}");
        }
        server.abort();
        std::thread::sleep(std::time::Duration::from_millis(500));
        let reports = collected.lock().unwrap().clone();
        let route = |name: &str| format!("{prefix}/{{id}}/{name}");
        let failures: Vec<_> = reports
            .iter()
            .filter(|report| report.attributes.get("http_route") == Some(&route("fail")))
            .collect();
        assert_eq!(failures.len(), 1);
        assert!(failures[0].handled && failures[0].mechanism == "http_internal_error");
        // A caught panic is one handled report, not also a 500 report.
        assert!(
            reports
                .iter()
                .all(|report| report.attributes.get("http_route") != Some(&route("panic")))
        );
        let panics: Vec<_> = reports
            .iter()
            .filter(|report| report.mechanism == "caught_panic")
            .collect();
        assert!(!panics.is_empty() && panics.iter().all(|report| report.handled));
        let sent = serde_json::to_string(&reports).unwrap();
        for leak in ["ada-private-id", "sk-live", "secret-repo", "/home/ada"] {
            assert!(!sent.contains(leak), "{leak}");
        }
    }

    #[test]
    fn mcp_get_and_head_405_probes_log_at_level_20_without_broadening_other_errors() {
        assert_eq!(http_log_level("GET", "/mcp", 405), 20);
        assert_eq!(http_log_level("HEAD", "/mcp", 405), 20);
        assert_eq!(http_log_level("DELETE", "/mcp", 405), 40);
        assert_eq!(http_log_level("POST", "/mcp", 405), 40);
        assert_eq!(http_log_level("POST", "/mcp", 401), 40);
        assert_eq!(http_log_level("POST", "/mcp", 403), 40);
        assert_eq!(http_log_level("POST", "/mcp", 500), 50);
        assert_eq!(http_log_level("GET", "/mcp", 401), 40);
        assert_eq!(http_log_level("GET", "/mcp", 500), 50);
        assert_eq!(http_log_level("GET", "/mcp/extra", 405), 40);
        assert_eq!(http_log_level("GET", "/other", 405), 40);
        assert_eq!(http_log_level("HEAD", "/other", 405), 40);
        assert_eq!(http_log_level("GET", "/ok", 200), 20);
        assert_eq!(http_log_level("POST", "/ok", 200), 30);
    }

    #[tokio::test]
    async fn mcp_405_middleware_downgrades_only_get_and_head_on_exact_mcp_path() {
        use axum::http::{StatusCode, header};

        let logs = system_events::install_for_test();
        let other = format!("/other-405-{}", uuid::Uuid::new_v4());
        let before_lines = std::fs::read_to_string(logs.join("system.log"))
            .map(|raw| raw.lines().count())
            .unwrap_or(0);
        let router = Router::new()
            .route(
                "/mcp",
                post(|| async { StatusCode::UNAUTHORIZED })
                    .get(|| async {
                        (
                            StatusCode::METHOD_NOT_ALLOWED,
                            [(header::ALLOW, "POST")],
                            axum::Json(json!({"error": "method_not_allowed"})),
                        )
                    })
                    .delete(|| async {
                        (
                            StatusCode::METHOD_NOT_ALLOWED,
                            [(header::ALLOW, "POST")],
                            axum::Json(json!({"error": "method_not_allowed"})),
                        )
                    }),
            )
            .route(
                &other,
                post(|| async { "ok" }).get(|| async { StatusCode::METHOD_NOT_ALLOWED }),
            )
            .layer(axum::middleware::from_fn(request));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = reqwest::Client::new();
        for (method, path, expected_status) in [
            ("GET", "/mcp", 405),
            ("HEAD", "/mcp", 405),
            ("DELETE", "/mcp", 405),
            ("POST", "/mcp", 401),
            ("GET", other.as_str(), 405),
        ] {
            let response = client
                .request(method.parse().unwrap(), format!("http://{address}{path}"))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), expected_status, "{method} {path}");
        }
        server.abort();
        let raw = std::fs::read_to_string(logs.join("system.log")).unwrap();
        let records: Vec<Value> = raw
            .lines()
            .skip(before_lines)
            .filter_map(|line| serde_json::from_str(line).ok())
            .filter(|record: &Value| record["type"] == "http")
            .collect();
        for (method, path, status, expected_level) in [
            ("GET", "/mcp", 405, 20),
            ("HEAD", "/mcp", 405, 20),
            ("DELETE", "/mcp", 405, 40),
            ("POST", "/mcp", 401, 40),
            ("GET", other.as_str(), 405, 40),
        ] {
            let matching: Vec<_> = records
                .iter()
                .filter(|record| {
                    record["method"] == method
                        && record["url"] == path
                        && record["status"] == status
                })
                .collect();
            assert!(
                !matching.is_empty(),
                "expected http log for {method} {path} {status}"
            );
            assert!(
                matching
                    .iter()
                    .all(|record| record["level"] == expected_level),
                "{method} {path} {status}: {matching:?}"
            );
        }
    }
}
