#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::database::{OpenMode, SuplexDatabase};
    use axum::body::to_bytes;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn test_state() -> (AppState, std::path::PathBuf) {
        static NEXT_DATABASE: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "suplex-pages-{}-{}.sqlite",
            std::process::id(),
            NEXT_DATABASE.fetch_add(1, Ordering::Relaxed)
        ));
        let database = SuplexDatabase::open(&path, OpenMode::Migrate).unwrap();
        (
            AppState::new(
                database,
                session::SessionConfig {
                    port: 4113,
                    reachable_address: "http://127.0.0.1:4113".to_owned(),
                    tailscale_exposure: "off".to_owned(),
                },
            ),
            path,
        )
    }

    #[test]
    fn oauth_request_validation_keeps_the_source_shape() {
        assert!(consent_request(None).is_none());
        assert!(
            consent_request(Some(
                "request=oauth_request_0000000000000000000000000000000x"
            ))
            .is_none()
        );
        assert_eq!(
            consent_request(Some(
                "request=oauth_request_0123456789abcdef0123456789abcdef"
            )),
            Some("oauth_request_0123456789abcdef0123456789abcdef".to_owned())
        );
    }

    #[test]
    fn application_shell_uses_the_page_view_and_built_assets() {
        let html = ui::application_page("onboarding", None, Some("1.18.0"));
        assert!(html.contains("<title>Suplex · Onboarding</title>"));
        assert!(html.contains("window.__SUPLEX_VIEW__ = \"onboarding\";"));
        assert!(html.contains("window.__SUPLEX_BUILD__ = \"1.18.0\";"));
        assert!(html.contains(&crate::http::entry_asset_path(None, ".js")));
        assert!(html.contains(&crate::http::entry_asset_path(None, ".css")));
    }

    #[tokio::test]
    async fn root_and_application_pages_follow_live_session_and_project_state() {
        let (state, path) = test_state();
        let anonymous = root(State(state.clone()), HeaderMap::new(), RawQuery(None)).await;
        assert_eq!(anonymous.status(), StatusCode::OK);
        let html = to_bytes(anonymous.into_body(), usize::MAX).await.unwrap();
        assert!(String::from_utf8_lossy(&html).contains("account-login"));

        let mut loopback = HeaderMap::new();
        loopback.insert(header::HOST, "127.0.0.1:4113".parse().unwrap());
        loopback.insert(
            session::REQUEST_CLASS_HEADER,
            "local".parse().unwrap(),
        );
        let onboarding = root(State(state.clone()), loopback.clone(), RawQuery(None)).await;
        assert_eq!(onboarding.status(), StatusCode::FOUND);
        assert_eq!(
            onboarding.headers().get(header::LOCATION).unwrap(),
            "/onboarding"
        );
        assert!(
            onboarding
                .headers()
                .get_all(header::SET_COOKIE)
                .iter()
                .count()
                >= 2
        );

        let signed_in = state.with_database(|database| {
            crate::identity::auth::development_sign_in(database, Utc::now()).unwrap()
        });
        let cookie = format!("sid_v1={}", signed_in.session_token);
        state.with_database(|database| {
            let time = crate::shared::time::now_millis_rfc3339();
            database.connection().execute("INSERT INTO suplex_companies (id,name,status,created_at) VALUES ('company_today_root','Today company','active',?1)", [&time]).unwrap();
            database.connection().execute("INSERT INTO suplex_projects (id,company_id,name,repository_path,worktree_root,repository_identity,base_branch,setup_command,verification_command,root_profile_id,worker_profile_id,created_at,updated_at) VALUES ('project_today_root','company_today_root','Today root','/tmp/today-root','/tmp/today-worktrees',NULL,'main','','','profile_native_root','profile_native_worker',?1,?1)", [&time]).unwrap();
        });
        let mut authenticated_root_headers = loopback.clone();
        authenticated_root_headers.insert(header::COOKIE, cookie.parse().unwrap());
        let default_page = root(State(state.clone()), authenticated_root_headers, RawQuery(None)).await;
        assert_eq!(default_page.status(), StatusCode::FOUND);
        assert_eq!(default_page.headers().get(header::LOCATION).unwrap(), "/today");
        // A database file cannot be an artifact directory. Broken optional host
        // resources must not redirect authenticated application pages to setup.
        let app = crate::http::router(state.clone().with_artifact_root(path.clone()));
        for uri in [
            "/today",
            "/tasks",
            "/tasks/task-test",
            "/projects",
            "/board",
            "/timeline",
            "/analytics",
            "/admin",
            "/admin/profiles",
            "/admin/providers",
            "/admin/terminal",
            "/admin/terminal?company=company_today_root",
            "/profile",
            "/billing",
            "/templates",
            "/setup",
        ] {
            let (status, headers, _) =
                super::super::avatars::tests::local_call(&app, "GET", uri, Some(&cookie), None).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            assert!(!headers.contains_key(header::LOCATION), "{uri}");
        }

        let projects = projects(State(state.clone()), loopback).await;
        assert_eq!(projects.status(), StatusCode::OK);
        assert_eq!(projects.headers()[header::CACHE_CONTROL], "no-store");
        let body = to_bytes(projects.into_body(), 32_768).await.unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains("window.__SUPLEX_VIEW__ = \"projects\";"));
        assert!(html.contains(&crate::http::entry_asset_path(None, ".js")));

        drop(state);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn html_pages_link_immutable_content_hashed_entry_assets_with_no_store_html() {
        let (state, path) = test_state();
        let assets_dir = std::env::temp_dir().join(format!(
            "suplex-pages-assets-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&assets_dir).unwrap();
        std::fs::write(assets_dir.join("suplex-ui-Ab12_cD3.js"), b"console.log('v1');").unwrap();
        std::fs::write(assets_dir.join("suplex-ui-Ef45-gH6.css"), b"body{color:black}").unwrap();
        let js_path = crate::http::entry_asset_path(Some(&assets_dir), ".js");
        let css_path = crate::http::entry_asset_path(Some(&assets_dir), ".css");
        assert_eq!(js_path, "/assets/suplex-ui-Ab12_cD3.js");
        assert_eq!(css_path, "/assets/suplex-ui-Ef45-gH6.css");
        let expected_build = super::super::update::current_build(state.installation.is_some());

        super::auth::tests::require_remote_login(&state);
        let app = crate::http::router(state.clone().with_dev_assets_dir(assets_dir.clone()));
        for (uri, local) in [("/board", true), ("/health", true), ("/auth", false)] {
            let (status, headers, body) = if local {
                super::super::avatars::tests::local_call(&app, "GET", uri, None, None).await
            } else {
                super::super::avatars::tests::call(&app, "GET", uri, None, None).await
            };
            assert_eq!(status, StatusCode::OK, "{uri}");
            assert_eq!(headers[header::CACHE_CONTROL], "no-store", "{uri}");
            let html = String::from_utf8(body).unwrap();
            assert!(html.contains(&format!(r#"src="{js_path}""#)), "{uri}");
            assert!(html.contains(&format!(r#"href="{css_path}""#)), "{uri}");
            if let Some(build) = expected_build {
                assert!(
                    html.contains(&format!(r#"window.__SUPLEX_BUILD__ = "{build}";"#)),
                    "{uri}"
                );
            }
        }
        for (asset_uri, expected_body) in [
            (js_path.as_str(), b"console.log('v1');".as_slice()),
            (css_path.as_str(), b"body{color:black}".as_slice()),
        ] {
            let (status, headers, body) =
                super::super::avatars::tests::local_call(&app, "GET", asset_uri, None, None).await;
            assert_eq!(status, StatusCode::OK, "{asset_uri}");
            assert_eq!(
                headers[header::CACHE_CONTROL],
                "public, max-age=31536000, immutable",
                "{asset_uri}"
            );
            assert_eq!(body, expected_body);
        }
        let (status, headers, _) = super::super::avatars::tests::local_call(
            &app,
            "GET",
            "/assets/suplex-ui-Stale123.js",
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");

        drop(app);
        drop(state);
        let _ = std::fs::remove_dir_all(assets_dir);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn consent_page_validates_request_before_session_and_preserves_return_path() {
        let (state, path) = test_state();
        let invalid = oauth_consent(
            State(state.clone()),
            HeaderMap::new(),
            RawQuery(Some("request=invalid".to_owned())),
        )
        .await;
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
        let body = to_bytes(invalid.into_body(), 1024).await.unwrap();
        assert_eq!(body, "Invalid authorization request");

        let request = "oauth_request_0123456789abcdef0123456789abcdef";
        let anonymous = oauth_consent(
            State(state),
            HeaderMap::new(),
            RawQuery(Some(format!("request={request}"))),
        )
        .await;
        assert_eq!(anonymous.status(), StatusCode::FOUND);
        assert_eq!(
            anonymous
                .headers()
                .get(header::LOCATION)
                .unwrap()
                .to_str()
                .unwrap(),
            format!("/auth?returnTo=%2Foauth%2Fconsent%3Frequest%3D{request}")
        );
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn denied_company_page_and_health_keep_session_cookies() {
        let (state, path) = test_state();
        let mut loopback = HeaderMap::new();
        loopback.insert(header::HOST, "127.0.0.1:4113".parse().unwrap());
        loopback.insert(
            session::REQUEST_CLASS_HEADER,
            "local".parse().unwrap(),
        );
        let denied = company_settings(
            State(state.clone()),
            Path("company_missing".to_owned()),
            loopback.clone(),
        )
        .await;
        assert_eq!(denied.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            denied.headers().get_all(header::SET_COOKIE).iter().count(),
            2
        );

        let page = health(State(state), loopback).await;
        assert_eq!(page.status(), StatusCode::OK);
        assert_eq!(page.headers().get_all(header::SET_COOKIE).iter().count(), 2);
        let body = to_bytes(page.into_body(), 32 * 1024).await.unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(body.contains("Suplex · Host health"));
        assert!(body.contains("window.__SUPLEX_HEALTH__ = {"));
        assert!(body.contains(r#"<article class="health-card" data-status="#));
        assert!(!body.contains("__SUPLEX_VIEW__"));
        let rendered = super::super::health::health_page(&serde_json::json!({
            "reachableAddress":"http://127.0.0.1:4113","ready":false,
            "checks":[{"status":"warning","label":"<Git>","summary":"</script>"}],
        }), None, Some("1.18.0"));
        assert!(rendered.contains(r#"window.__SUPLEX_BUILD__ = "1.18.0";"#));
        assert!(rendered.contains("<h2>&lt;Git&gt;</h2><p>&lt;/script&gt;</p>"));
        assert!(rendered.contains("<p>Attention needed</p>"));
        assert!(rendered.contains(r#""summary":"\u003c/script>""#));
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn a_host_with_the_account_service_shows_login_until_an_account_is_linked() {
        let (state, path) = test_state();
        let signed_in = state.with_database(|database| {
            crate::identity::auth::development_sign_in(database, Utc::now()).unwrap()
        });
        let cookie = format!("sid_v1={}", signed_in.session_token);
        let view = |body: &[u8]| {
            let html = String::from_utf8_lossy(body);
            html.split("window.__SUPLEX_VIEW__ = \"")
                .nth(1)
                .and_then(|rest| rest.split('"').next())
                .map(str::to_owned)
        };
        let gated = ["/today", "/profile", "/companies/company_x/settings"];
        let call = |app: Router, uri: &'static str| {
            let cookie = cookie.clone();
            async move {
                super::super::avatars::tests::local_call(&app, "GET", uri, Some(&cookie), None).await
            }
        };

        // Without the account service, nothing changes.
        let unconfigured = crate::http::router(state.clone());
        let (_, _, body) = call(unconfigured.clone(), "/today").await;
        assert_eq!(view(&body).as_deref(), Some("today"));

        // The account service is never called: an unreachable URL is enough.
        let configured = state.clone().with_accounts(crate::accounts::AccountClient::new(
            "http://127.0.0.1:9".parse().unwrap(),
            "install-1".to_owned(),
        ));
        let app = crate::http::router(configured);
        let (status, _, body) = call(app.clone(), "/").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(view(&body).as_deref(), Some("account-login"));
        assert!(String::from_utf8_lossy(&body).contains("<title>Suplex · Log in</title>"));
        for uri in gated {
            let (status, _, body) = call(app.clone(), uri).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            assert_eq!(view(&body).as_deref(), Some("account-login"), "{uri}");
        }
        let (status, headers, _) = call(app.clone(), "/health").await;
        assert_eq!(status, StatusCode::OK);
        assert!(headers.get("content-type").is_some());
        let (status, _, body) = call(
            app.clone(),
            "/oauth/consent?request=oauth_request_0123456789abcdef0123456789abcdef",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(view(&body).as_deref(), Some("oauth-consent"));

        state.with_database(|database| {
            crate::accounts::link(
                database,
                &crate::accounts::wire::HostedAccount {
                    id: "user_67e55044-10b1-426f-9247-bb680e5fe0c8".to_owned(),
                    email: "ada@example.com".to_owned(),
                    name: None,
                },
                &"t".repeat(43),
            )
            .unwrap();
        });
        let (status, headers, _) = call(app.clone(), "/").await;
        assert_eq!(status, StatusCode::FOUND);
        assert_eq!(headers["location"], "/onboarding");
        let (_, _, body) = call(app.clone(), "/today").await;
        assert_eq!(view(&body).as_deref(), Some("today"));
        let (_, _, body) = call(app.clone(), "/profile").await;
        assert_eq!(view(&body).as_deref(), Some("profile"));
        let (status, _, _) = call(app, "/companies/company_x/settings").await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        drop(state);
        let _ = std::fs::remove_file(path);
    }
}
