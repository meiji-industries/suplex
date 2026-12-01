#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        http::session::SessionConfig,
        platform::database::{OpenMode, SuplexDatabase},
        shared::time::{now_millis_rfc3339, rfc3339_millis},
    };
    use chrono::{Duration, Utc};
    use jwt_simple::prelude::RS256KeyPair;
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};
    use std::sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    };

    #[tokio::test]
    async fn company_github_app_routes_enforce_admin_origin_and_lifecycle() {
        let root = std::env::temp_dir().join(format!(
            "suplex-company-app-routes-{}",
            Uuid::new_v4()
        ));
        let data = root.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let mut database =
            SuplexDatabase::open(&data.join("suplex.sqlite"), OpenMode::Migrate).unwrap();
        let admin = crate::http::routes::auth::tests::verified_sign_in(&mut database, Utc::now()).unwrap();
        let company_id = format!("company_app_{}", Uuid::new_v4().simple());
        database
            .connection()
            .execute(
                "INSERT INTO suplex_companies (id, name, status, created_at) VALUES (?1, 'App Co', 'active', ?2)",
                rusqlite::params![company_id, now_millis_rfc3339()],
            )
            .unwrap();
        database
            .connection()
            .execute(
                "INSERT INTO suplex_users (id, display_name, username, role, status, created_at, updated_at, identity_version) VALUES ('member_app', 'Member', 'member@example.test', 'member', 'active', ?1, ?1, 1)",
                [now_millis_rfc3339()],
            )
            .unwrap();
        let member_token = "member_app_token";
        let member_hash = Sha256::digest(member_token.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        database
            .connection()
            .execute(
                "INSERT INTO suplex_sessions (id, token_hash, user_id, expires_at, created_at, token_version) VALUES ('member_app_session', ?1, 'member_app', ?2, ?3, 1)",
                rusqlite::params![
                    member_hash,
                    rfc3339_millis(Utc::now() + Duration::days(1)),
                    now_millis_rfc3339()
                ],
            )
            .unwrap();
        database
            .connection()
            .execute(
                "INSERT INTO suplex_account_users (user_id, account_id, email) VALUES ('member_app', 'account_member', 'member@example.test')",
                [],
            )
            .unwrap();
        database
            .connection()
            .execute(
                "INSERT INTO suplex_account_sessions (token_hash, account_id) VALUES (?1, 'account_member')",
                [crate::shared::hash::sha256_hex(member_token)],
            )
            .unwrap();
        database
            .connection()
            .execute(
                "INSERT INTO suplex_memberships (user_id, company_id, created_at) VALUES ('member_app', ?1, ?2)",
                rusqlite::params![company_id, now_millis_rfc3339()],
            )
            .unwrap();

        let pem = RS256KeyPair::generate(2048).unwrap().to_pem().unwrap();
        let install_stage = Arc::new(AtomicU8::new(0));
        let install_flag = install_stage.clone();
        let repos_flag = install_stage.clone();
        let github_api = Router::new()
            .route(
                "/app-manifests/gh-code/conversions",
                post(move || async move {
                    Json(json!({"id": 10, "slug": "suplex-app", "pem": pem}))
                }),
            )
            .route(
                "/orgs/acme-org/installation",
                get(move || async move {
                    if install_flag.load(Ordering::Relaxed) == 0 {
                        (StatusCode::NOT_FOUND, Json(json!({"message": "Not Found"})))
                    } else {
                        (
                            StatusCode::OK,
                            Json(json!({
                                "id": 20,
                                "app_id": 10,
                                "target_type": "Organization",
                                "account": {"login": "acme-org"}
                            })),
                        )
                    }
                }),
            )
            .route(
                "/app/installations/20/access_tokens",
                post(|| async {
                    (
                        StatusCode::CREATED,
                        Json(json!({"token": "ghs_test", "expires_at": Utc::now() + Duration::hours(1)})),
                    )
                }),
            )
            .route(
                "/installation/repositories",
                get(move || async move {
                    let count = if repos_flag.load(Ordering::Relaxed) < 2 { 0 } else { 1 };
                    Json(json!({"total_count": count}))
                }),
            )
            .route(
                "/rate_limit",
                get(|| async { Json(json!({"rate": {"limit": 5000}})) }),
            );
        let gh_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gh_base = format!("http://{}", gh_listener.local_addr().unwrap());
        let gh_server = tokio::spawn(async move { axum::serve(gh_listener, github_api).await.unwrap() });

        let creds = root.join("credentials");
        test_overrides()
            .lock()
            .unwrap()
            .insert(company_id.clone(), (creds, gh_base));
        let state = AppState::new(
            database,
            SessionConfig {
                port: 4111,
                reachable_address: "https://suplex.example.test".into(),
                tailscale_exposure: "none".into(),
            },
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app_server = tokio::spawn(async move {
            axum::serve(listener, router().with_state(state))
                .await
                .unwrap();
        });
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let route_url = format!("{base}/api/companies/{company_id}/github-app");

        // Non-admin member is refused with 403.
        let member_res = client
            .get(&route_url)
            .header(session::VERIFIED_HTTPS_HEADER, "1")
            .header(header::HOST, "suplex.example.test")
            .header(header::COOKIE, format!("sid_v1={member_token}"))
            .send()
            .await
            .unwrap();
        assert_eq!(member_res.status(), StatusCode::FORBIDDEN);

        // Missing verified origin & non-loopback host is rejected with 400.
        let no_origin = client
            .post(&route_url)
            .header(session::VERIFIED_HTTPS_HEADER, "1")
            .header(header::HOST, "suplex.example.test")
            .header(header::ORIGIN, "https://suplex.example.test")
            .header(header::COOKIE, format!("sid_v1={}", admin.session_token))
            .json(&json!({"organization": "acme-org"}))
            .send()
            .await
            .unwrap();
        assert_eq!(no_origin.status(), StatusCode::BAD_REQUEST);

        // Invalid slug is rejected with 400.
        let bad_slug = client
            .post(&route_url)
            .header(session::REQUEST_CLASS_HEADER, "local")
            .header(header::HOST, "127.0.0.1:4111")
            .header(header::ORIGIN, "http://127.0.0.1:4111")
            .header(header::COOKIE, format!("sid_v1={}", admin.session_token))
            .json(&json!({"organization": "bad/org"}))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_slug.status(), StatusCode::BAD_REQUEST);

        // Valid start returns manifest with strict caching/referrer headers.
        let started = client
            .post(&route_url)
            .header(session::VERIFIED_HTTPS_HEADER, "1")
            .header(session::VERIFIED_ORIGIN_HEADER, "https://suplex.example.test")
            .header(header::HOST, "suplex.example.test")
            .header(header::ORIGIN, "https://suplex.example.test")
            .header(header::COOKIE, format!("sid_v1={}", admin.session_token))
            .json(&json!({"organization": "Acme-Org"}))
            .send()
            .await
            .unwrap();
        assert_eq!(started.status(), StatusCode::OK);
        assert_eq!(started.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(started.headers()[header::REFERRER_POLICY], "no-referrer");
        let manifest: Value = started.json().await.unwrap();
        let action = manifest["action"].as_str().unwrap();
        let challenge = action.split("state=").nth(1).unwrap();

        // Register exchanges code and redirects to GitHub installation page.
        let registered = client
            .get(format!("{route_url}/register?state={challenge}&code=gh-code"))
            .header(session::REQUEST_CLASS_HEADER, "local")
            .header(header::HOST, "127.0.0.1:4111")
            .header(header::COOKIE, format!("sid_v1={}", admin.session_token))
            .send()
            .await
            .unwrap();
        assert_eq!(registered.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            registered.headers()[header::LOCATION],
            "https://github.com/apps/suplex-app/installations/new"
        );

        // Verify before installation returns specific 409 conflict.
        let not_installed = client
            .post(format!("{route_url}/verify"))
            .header(session::REQUEST_CLASS_HEADER, "local")
            .header(header::HOST, "127.0.0.1:4111")
            .header(header::ORIGIN, "http://127.0.0.1:4111")
            .header(header::COOKIE, format!("sid_v1={}", admin.session_token))
            .send()
            .await
            .unwrap();
        assert_eq!(not_installed.status(), StatusCode::CONFLICT);
        let body: Value = not_installed.json().await.unwrap();
        assert_eq!(
            body["error"],
            "Install the App in GitHub, then check the connection again."
        );

        // Verify with 0 selected repositories returns specific 409 message.
        install_stage.store(1, Ordering::Relaxed);
        let no_repos = client
            .post(format!("{route_url}/verify"))
            .header(session::REQUEST_CLASS_HEADER, "local")
            .header(header::HOST, "127.0.0.1:4111")
            .header(header::ORIGIN, "http://127.0.0.1:4111")
            .header(header::COOKIE, format!("sid_v1={}", admin.session_token))
            .send()
            .await
            .unwrap();
        assert_eq!(no_repos.status(), StatusCode::CONFLICT);
        let body: Value = no_repos.json().await.unwrap();
        assert_eq!(
            body["error"],
            "Select at least one repository in GitHub, then check the connection again."
        );

        // Cancel pending setup returns 204 and clears installUrl.
        let cancelled = client
            .delete(format!("{route_url}/setup"))
            .header(session::REQUEST_CLASS_HEADER, "local")
            .header(header::HOST, "127.0.0.1:4111")
            .header(header::ORIGIN, "http://127.0.0.1:4111")
            .header(header::COOKIE, format!("sid_v1={}", admin.session_token))
            .send()
            .await
            .unwrap();
        assert_eq!(cancelled.status(), StatusCode::NO_CONTENT);

        // Restart, re-register, and complete install callback.
        let restarted = client
            .post(&route_url)
            .header(session::REQUEST_CLASS_HEADER, "local")
            .header(header::HOST, "127.0.0.1:4111")
            .header(header::ORIGIN, "http://127.0.0.1:4111")
            .header(header::COOKIE, format!("sid_v1={}", admin.session_token))
            .json(&json!({"organization": "acme-org"}))
            .send()
            .await
            .unwrap();
        let manifest: Value = restarted.json().await.unwrap();
        let challenge = manifest["action"]
            .as_str()
            .unwrap()
            .split("state=")
            .nth(1)
            .unwrap();
        let registered = client
            .get(format!("{route_url}/register?state={challenge}&code=gh-code"))
            .header(session::REQUEST_CLASS_HEADER, "local")
            .header(header::HOST, "127.0.0.1:4111")
            .header(header::COOKIE, format!("sid_v1={}", admin.session_token))
            .send()
            .await
            .unwrap();
        assert_eq!(registered.status(), StatusCode::SEE_OTHER);

        install_stage.store(2, Ordering::Relaxed);
        let installed = client
            .get(format!("{route_url}/install/{challenge}"))
            .header(session::REQUEST_CLASS_HEADER, "local")
            .header(header::HOST, "127.0.0.1:4111")
            .header(header::COOKIE, format!("sid_v1={}", admin.session_token))
            .send()
            .await
            .unwrap();
        assert_eq!(installed.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            installed.headers()[header::LOCATION],
            format!("/companies/{company_id}/settings?githubApp=connected#github-app")
        );

        // Starting while already connected returns 409 conflict.
        let duplicate = client
            .post(&route_url)
            .header(session::REQUEST_CLASS_HEADER, "local")
            .header(header::HOST, "127.0.0.1:4111")
            .header(header::ORIGIN, "http://127.0.0.1:4111")
            .header(header::COOKIE, format!("sid_v1={}", admin.session_token))
            .json(&json!({"organization": "acme-org"}))
            .send()
            .await
            .unwrap();
        assert_eq!(duplicate.status(), StatusCode::CONFLICT);

        // Disconnect returns 204 and clears the connection.
        let disconnected = client
            .delete(&route_url)
            .header(session::REQUEST_CLASS_HEADER, "local")
            .header(header::HOST, "127.0.0.1:4111")
            .header(header::ORIGIN, "http://127.0.0.1:4111")
            .header(header::COOKIE, format!("sid_v1={}", admin.session_token))
            .send()
            .await
            .unwrap();
        assert_eq!(disconnected.status(), StatusCode::NO_CONTENT);

        test_overrides().lock().unwrap().remove(&company_id);
        app_server.abort();
        gh_server.abort();
        let _ = std::fs::remove_dir_all(&root);
    }
}
