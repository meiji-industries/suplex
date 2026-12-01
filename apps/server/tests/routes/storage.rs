#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        http::session::SessionConfig,
        platform::database::{OpenMode, SuplexDatabase},
    };
    use crate::http::contracts::typed::Contract;
    use axum::{body::to_bytes, http::header};
    use serde_json::{Value, json};

    fn state(root: &std::path::Path) -> AppState {
        let database = SuplexDatabase::open(&root.join("test.sqlite"), OpenMode::Migrate).unwrap();
        AppState::new(
            database,
            SessionConfig {
                port: 4113,
                reachable_address: "http://127.0.0.1:4113".into(),
                tailscale_exposure: "off".into(),
            },
        )
        .with_artifact_root(root.join("artifacts"))
        .with_project_roots(root.join("repositories"), root.join("worktrees"))
    }

    fn headers(local: bool) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "127.0.0.1:4113".parse().unwrap());
        headers.insert(header::ORIGIN, "http://127.0.0.1:4113".parse().unwrap());
        if local {
            headers.insert(
                crate::http::session::REQUEST_CLASS_HEADER,
                "local".parse().unwrap(),
            );
        }
        headers
    }

    async fn json(response: Response) -> (StatusCode, Value) {
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn preview(state: &AppState, query: &str, local: bool) -> (StatusCode, Value) {
        json(
            cleanup_preview(
                State(state.clone()),
                RawQuery(Some(query.to_owned())),
                headers(local),
            )
            .await,
        )
        .await
    }

    async fn run(state: &AppState, body: &Value, local: bool) -> (StatusCode, Value) {
        let body = StorageCleanupBody::parse(Some(body)).unwrap();
        json(cleanup_run(State(state.clone()), headers(local), Valid(body)).await).await
    }

    #[tokio::test]
    async fn storage_cleanup_needs_a_session_and_valid_parameters() {
        let root =
            std::env::temp_dir().join(format!("suplex-storage-route-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("worktrees")).unwrap();
        let state = state(&root);
        let preview_query = "olderThanDays=7";
        let body = json!({"olderThanDays":7,"includeCancelled":true,"idempotencyKey":"route-key"});

        // Without a session, both routes refuse the request and change nothing.
        let (status, _) = preview(&state, preview_query, false).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = run(&state, &body, false).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Days must be a whole number from 1 to the upper limit.
        for query in [
            "olderThanDays=0",
            "olderThanDays=1.5",
            "olderThanDays=99999",
            "",
            "olderThanDays=7&includeCancelled=maybe",
        ] {
            let (status, _) = preview(&state, query, true).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
        }
        for invalid in [
            json!({"olderThanDays":0,"includeCancelled":true,"idempotencyKey":"k"}),
            json!({"olderThanDays":"7","includeCancelled":true,"idempotencyKey":"k"}),
            json!({"olderThanDays":7,"includeCancelled":true}),
            json!({"olderThanDays":7,"includeCancelled":true,"idempotencyKey":""}),
        ] {
            assert!(StorageCleanupBody::parse(Some(&invalid)).is_err(), "{invalid}");
        }

        // A signed-in member previews and runs cleanup whether or not health reports an alert.
        let (status, previewed) = preview(&state, preview_query, true).await;
        assert_eq!(status, StatusCode::OK, "{previewed}");
        assert_eq!(previewed["olderThanDays"], 7);
        assert_eq!(previewed["includeCancelled"], true);
        for field in [
            "eligibleCount",
            "deliveredCount",
            "cancelledCount",
            "skippedCount",
            "estimatedReclaimableBytes",
            "minFreeBytes",
            "freeBytes",
        ] {
            assert!(previewed[field].as_u64().is_some(), "{field}: {previewed}");
        }
        let (status, previewed) =
            preview(&state, "olderThanDays=7&includeCancelled=false", true).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(previewed["includeCancelled"], false);

        let (status, result) = run(&state, &body, true).await;
        assert_eq!(status, StatusCode::OK, "{result}");
        assert_eq!(result["archivedCount"], 0);
        assert_eq!(result["skippedCount"], 0);
        assert_eq!(result["failedCount"], 0);
        assert_eq!(result["reclaimedBytes"], 0);
        assert!(result["freeBytesAfter"].as_u64().is_some(), "{result}");
        assert!(
            ["healthy", "warning", "critical"].contains(&result["healthStatus"].as_str().unwrap())
        );
        // The same key returns the first result; other parameters with it are a conflict.
        let (status, replay) = run(&state, &body, true).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(replay, result);
        let (status, _) = run(
            &state,
            &json!({"olderThanDays":3,"includeCancelled":true,"idempotencyKey":"route-key"}),
            true,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let audits: i64 = state.with_database(|database| {
            database
                .connection()
                .query_row(
                    "SELECT COUNT(*) FROM suplex_audit_events WHERE action = 'storage_cleanup' AND actor_user_id = 'user_development'",
                    [],
                    |row| row.get(0),
                )
                .unwrap()
        });
        assert_eq!(audits, 1);
        drop(state);
        std::fs::remove_dir_all(root).unwrap();
    }
}
