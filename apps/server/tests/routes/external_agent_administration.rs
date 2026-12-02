#[cfg(test)]
pub(crate) mod tests {
    use crate::shared::time::rfc3339_millis;
    use rusqlite::params;
    use serde_json::{Value, json};

    use crate::{
        http::{AppState, routes::auth},
    };

    pub(crate) struct Server {
        pub base: String,
        pub state: AppState,
        pub admin_cookie: String,
        pub member_cookie: String,
        pub client: reqwest::Client,
        pub path: std::path::PathBuf,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.task.abort();
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
            }
        }
    }

    pub(crate) const ORIGIN: &str = "https://suplex.example.test:4111";
    pub(crate) const HOST: &str = "suplex.example.test:4111";

    /// A served app with an admin session, a member session, a company, and two projects.
    pub(crate) async fn server(state: Option<(AppState, std::path::PathBuf)>) -> Server {
        let (mut state, path) = state.unwrap_or_else(auth::tests::state);
        let now = chrono::Utc::now();
        let stamp = rfc3339_millis(now);
        let admin = auth::tests::operator_account(&state, now);
        let member = state.with_database(|database| {
            let connection = database.connection();
            connection.execute("INSERT INTO suplex_users (id, display_name, username, role, status, created_at, updated_at, identity_version) VALUES ('member_user', 'Member', 'user_v1_member_user', 'member', 'active', ?1, ?1, 1)", [&stamp]).unwrap();
            connection.execute("INSERT INTO suplex_companies (id, name, status, created_at) VALUES ('company_api', 'Agent API Company', 'active', ?1)", [&stamp]).unwrap();
            for (id, name) in [("project_api", "API Project"), ("project_api_2", "API Project 2")] {
                connection.execute("INSERT INTO suplex_projects (id, company_id, name, repository_path, worktree_root, repository_identity, base_branch, setup_command, verification_command, created_at, updated_at) VALUES (?1, 'company_api', ?2, ?3, ?4, ?5, 'main', '', '', ?6, ?6)", params![id, name, format!("/tmp/{id}"), format!("/tmp/{id}-worktrees"), format!("meiji/{id}"), stamp]).unwrap();
            }
            connection.execute("INSERT INTO suplex_memberships (user_id, company_id, created_at) VALUES ('member_user', 'company_api', ?1)", [&stamp]).unwrap();
            auth::tests::verified_session(database, "member_user", now).unwrap()
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        state.session_config.port = listener.local_addr().unwrap().port();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = crate::http::router(state.clone())
            .into_make_service_with_connect_info::<std::net::SocketAddr>();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Server {
            base,
            state,
            admin_cookie: format!("sid_v1={admin}"),
            member_cookie: format!("sid_v1={member}"),
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            path,
            task,
        }
    }

    impl Server {
        pub(crate) async fn request(
            &self,
            method: reqwest::Method,
            path: &str,
            headers: &[(&str, &str)],
            body: Option<Value>,
        ) -> reqwest::Response {
            let mut request = self
                .client
                .request(method, format!("{}{path}", self.base))
                .header("host", HOST)
                .header("x-forwarded-host", HOST)
                .header("x-forwarded-proto", "https");
            for (name, value) in headers {
                request = request.header(*name, *value);
            }
            if let Some(body) = body {
                request = request.json(&body);
            }
            request.send().await.unwrap()
        }

        pub(crate) async fn send(
            &self,
            method: reqwest::Method,
            path: &str,
            cookie: Option<&str>,
            body: Option<Value>,
        ) -> (u16, Value) {
            let mut headers = vec![("origin", ORIGIN)];
            if let Some(cookie) = cookie {
                headers.push(("cookie", cookie));
            }
            let response = self.request(method, path, &headers, body).await;
            let status = response.status().as_u16();
            let text = response.text().await.unwrap();
            (status, serde_json::from_str(&text).unwrap_or(Value::Null))
        }
    }

    #[tokio::test]
    async fn admin_lifecycle_creates_lists_scopes_reissues_rotates_and_revokes() {
        let server = server(None).await;
        let admin = Some(server.admin_cookie.as_str());
        let (status, created) = server.send(reqwest::Method::POST, "/api/admin/external-agents", admin, Some(json!({"name": "External agent 1", "companyId": "company_api", "projectIds": ["project_api"]}))).await;
        assert_eq!(status, 201, "{created}");
        assert_eq!(
            (
                created["agent"]["name"].as_str(),
                created["agent"]["status"].as_str()
            ),
            (Some("External agent 1"), Some("pending"))
        );
        assert_eq!(created["agent"]["projectIds"], json!(["project_api"]));
        assert_eq!(
            (
                created["agent"]["answerGrantedByUserId"].clone(),
                created["agent"]["answerGrantedAt"].clone()
            ),
            (Value::Null, Value::Null)
        );
        assert!(created["pairingCode"].as_str().unwrap().starts_with("fhp_"));
        let id = created["agent"]["id"].as_str().unwrap().to_owned();

        let (status, listed) = server
            .send(
                reqwest::Method::GET,
                "/api/admin/external-agents",
                admin,
                None,
            )
            .await;
        assert_eq!(status, 200);
        assert_eq!(listed["agents"].as_array().unwrap().len(), 1);
        assert!(listed["agents"][0].get("hermesProfileId").is_none());
        let (_, legacy) = server
            .send(
                reqwest::Method::GET,
                "/api/admin/hermes-agents",
                admin,
                None,
            )
            .await;
        assert_eq!(legacy, listed);

        let (status, scoped) = server
            .send(
                reqwest::Method::PUT,
                &format!("/api/admin/external-agents/{id}/projects"),
                admin,
                Some(json!({"projectIds": ["project_api", "project_api_2"]})),
            )
            .await;
        assert_eq!(
            (status, scoped["agent"]["projectIds"].clone()),
            (200, json!(["project_api", "project_api_2"]))
        );

        let (status, reissued) = server
            .send(
                reqwest::Method::POST,
                &format!("/api/admin/external-agents/{id}/pairing-code"),
                admin,
                Some(json!({})),
            )
            .await;
        assert_eq!(status, 200);
        assert_ne!(reissued["pairingCode"], created["pairingCode"]);

        let (status, paired) = server
            .send(
                reqwest::Method::POST,
                "/api/agent/pairing/exchange",
                None,
                Some(
                    json!({"pairingCode": reissued["pairingCode"], "profileId": "profile-test-1"}),
                ),
            )
            .await;
        assert_eq!(status, 200, "{paired}");
        assert_eq!(
            (
                paired["agent"]["status"].as_str(),
                paired["agent"]["profileId"].as_str()
            ),
            (Some("paired"), Some("profile-test-1"))
        );
        assert!(paired["credential"].as_str().unwrap().starts_with("fha_"));

        let (status, rotated) = server
            .send(
                reqwest::Method::POST,
                &format!("/api/admin/external-agents/{id}/rotate"),
                admin,
                Some(json!({})),
            )
            .await;
        assert_eq!(status, 200);
        let (status, _) = server
            .send(
                reqwest::Method::POST,
                "/api/agent/pair",
                None,
                Some(json!({"pairingCode": rotated["pairingCode"], "profileId": "profile-test-1"})),
            )
            .await;
        assert_eq!(status, 200);
        let (status, replay) = server
            .send(
                reqwest::Method::POST,
                "/api/hermes/pair",
                None,
                Some(json!({"pairingCode": rotated["pairingCode"]})),
            )
            .await;
        assert_eq!(
            (status, replay),
            (
                401,
                json!({"error": "Pairing failed", "code": "pairing_invalid"})
            )
        );

        let (status, _) = server
            .send(
                reqwest::Method::POST,
                &format!("/api/admin/external-agents/{id}/revoke"),
                admin,
                Some(json!({})),
            )
            .await;
        assert_eq!(status, 204);
        let (_, finally) = server
            .send(
                reqwest::Method::GET,
                "/api/admin/external-agents",
                admin,
                None,
            )
            .await;
        assert_eq!(finally["agents"][0]["status"], "revoked");
    }

    #[tokio::test]
    async fn only_live_administrators_manage_agents_and_validation_precedes_authority() {
        let server = server(None).await;
        auth::tests::require_remote_login(&server.state);
        let body =
            json!({"name": "Anon", "companyId": "company_api", "projectIds": ["project_api"]});
        assert_eq!(
            server
                .send(
                    reqwest::Method::GET,
                    "/api/admin/external-agents",
                    None,
                    None
                )
                .await
                .0,
            401
        );
        assert_eq!(
            server
                .send(
                    reqwest::Method::POST,
                    "/api/admin/external-agents",
                    None,
                    Some(body.clone())
                )
                .await
                .0,
            401
        );
        let member = Some(server.member_cookie.as_str());
        assert_eq!(
            server
                .send(
                    reqwest::Method::GET,
                    "/api/admin/external-agents",
                    member,
                    None
                )
                .await,
            (404, json!({"error": "Not found", "code": "not_found"}))
        );
        assert_eq!(
            server
                .send(
                    reqwest::Method::POST,
                    "/api/admin/external-agents",
                    member,
                    Some(body)
                )
                .await
                .0,
            404
        );
        let (status, invalid) = server
            .send(
                reqwest::Method::POST,
                "/api/admin/external-agents",
                None,
                Some(json!({"name": " "})),
            )
            .await;
        assert_eq!(status, 400);
        assert_eq!(invalid["error"], "Invalid request");
        assert!(invalid.get("code").is_none());
    }

    #[tokio::test]
    async fn administrators_toggle_moves_grants_for_paired_agents() {
        let server = server(None).await;
        let admin = Some(server.admin_cookie.as_str());
        let (_, created) = server.send(reqwest::Method::POST, "/api/admin/external-agents", admin, Some(json!({"name":"Move agent","companyId":"company_api","projectIds":["project_api"]}))).await;
        assert!(created["agent"]["movesGrantedAt"].is_null());
        let id = created["agent"]["id"].as_str().unwrap();
        let (_, paired) = server.send(reqwest::Method::POST, "/api/agent/pairing/exchange", None, Some(json!({"pairingCode":created["pairingCode"],"profileId":"moves"}))).await;
        let bearer = format!("Bearer {}", paired["credential"].as_str().unwrap());
        let headers = [("authorization", bearer.as_str())];
        assert_eq!(server.request(reqwest::Method::GET, "/api/agent/moves?projectId=project_api", &headers, None).await.status(), 403);
        let (status, granted) = server.send(reqwest::Method::PUT, &format!("/api/admin/external-agents/{id}/moves-grant"), admin, Some(json!({"granted":true}))).await;
        assert_eq!(status, 200); assert!(granted["agent"]["movesGrantedAt"].is_string()); assert!(granted["agent"]["movesGrantedByUserId"].is_string());
        assert_eq!(server.request(reqwest::Method::GET, "/api/agent/moves?projectId=project_api", &headers, None).await.status(), 200);
        let me: Value = server.request(reqwest::Method::GET, "/api/agent/me", &headers, None).await.json().await.unwrap(); assert_eq!(me["capabilities"]["moves"], true);
        let (status, revoked) = server.send(reqwest::Method::PUT, &format!("/api/admin/external-agents/{id}/moves-grant"), admin, Some(json!({"granted":false}))).await;
        assert_eq!(status, 200); assert!(revoked["agent"]["movesGrantedAt"].is_null()); assert!(revoked["agent"]["movesGrantedByUserId"].is_null());
        assert_eq!(server.request(reqwest::Method::GET, "/api/agent/moves?projectId=project_api", &headers, None).await.status(), 403);
        assert_eq!(server.send(reqwest::Method::PUT, &format!("/api/admin/external-agents/{id}/moves-grant"), Some(server.member_cookie.as_str()), Some(json!({"granted":true}))).await.0, 404);
    }

    #[tokio::test]
    async fn administrators_toggle_transcript_grants_for_paired_agents() {
        let server = server(None).await;
        let admin = Some(server.admin_cookie.as_str());
        let (_, created) = server.send(reqwest::Method::POST, "/api/admin/external-agents", admin, Some(json!({"name":"Transcript agent","companyId":"company_api","projectIds":["project_api"]}))).await;
        assert!(created["agent"]["transcriptsGrantedAt"].is_null());
        let id = created["agent"]["id"].as_str().unwrap();
        let (_, paired) = server.send(reqwest::Method::POST, "/api/agent/pairing/exchange", None, Some(json!({"pairingCode":created["pairingCode"],"profileId":"transcripts"}))).await;
        let bearer = format!("Bearer {}", paired["credential"].as_str().unwrap());
        let headers = [("authorization", bearer.as_str())];
        async fn me(server: &Server, headers: &[(&str, &str)]) -> Value {
            server.request(reqwest::Method::GET, "/api/agent/me", headers, None).await.json::<Value>().await.unwrap()
        }
        assert_eq!(me(&server, &headers).await["transcriptsGrant"], false);
        let (status, granted) = server.send(reqwest::Method::PUT, &format!("/api/admin/external-agents/{id}/transcripts-grant"), admin, Some(json!({"granted":true}))).await;
        assert_eq!(status, 200);
        assert!(granted["agent"]["transcriptsGrantedAt"].is_string());
        assert!(granted["agent"]["transcriptsGrantedByUserId"].is_string());
        assert_eq!(me(&server, &headers).await["capabilities"]["transcripts"], true);
        let (status, revoked) = server.send(reqwest::Method::PUT, &format!("/api/admin/external-agents/{id}/transcripts-grant"), admin, Some(json!({"granted":false}))).await;
        assert_eq!(status, 200);
        assert!(revoked["agent"]["transcriptsGrantedAt"].is_null());
        assert_eq!(me(&server, &headers).await["transcriptsGrant"], false);
        assert_eq!(server.send(reqwest::Method::PUT, &format!("/api/admin/external-agents/{id}/transcripts-grant"), Some(server.member_cookie.as_str()), Some(json!({"granted":true}))).await.0, 404);
    }

    #[tokio::test]
    async fn administrators_toggle_system_health_grants_for_paired_agents() {
        let server = server(None).await;
        let admin = Some(server.admin_cookie.as_str());
        let (_, created) = server.send(reqwest::Method::POST, "/api/admin/external-agents", admin, Some(json!({"name":"Health agent","companyId":"company_api","projectIds":["project_api"]}))).await;
        assert!(created["agent"]["systemHealthGrantedAt"].is_null());
        let id = created["agent"]["id"].as_str().unwrap();
        let (_, paired) = server.send(reqwest::Method::POST, "/api/agent/pairing/exchange", None, Some(json!({"pairingCode":created["pairingCode"],"profileId":"system-health"}))).await;
        let bearer = format!("Bearer {}", paired["credential"].as_str().unwrap());
        let headers = [("authorization", bearer.as_str())];
        async fn me(server: &Server, headers: &[(&str, &str)]) -> Value {
            server.request(reqwest::Method::GET, "/api/agent/me", headers, None).await.json::<Value>().await.unwrap()
        }
        let audits = |granted: &str| -> i64 {
            server.state.with_database(|database| database.connection().query_row(
                "SELECT COUNT(*) FROM suplex_audit_events WHERE action = 'external_agent_system_health_grant_updated' AND json_extract(metadata_json, '$.agentId') = ?1 AND json_extract(metadata_json, '$.systemHealthGranted') = ?2",
                [id, granted],
                |row| row.get(0),
            ).unwrap())
        };
        assert_eq!(me(&server, &headers).await["systemHealthGrant"], false);
        assert_eq!(server.request(reqwest::Method::GET, "/api/agent/health", &headers, None).await.status(), 403);
        let (status, granted) = server.send(reqwest::Method::PUT, &format!("/api/admin/external-agents/{id}/system-health-grant"), admin, Some(json!({"granted":true}))).await;
        assert_eq!(status, 200);
        assert!(granted["agent"]["systemHealthGrantedAt"].is_string());
        assert!(granted["agent"]["systemHealthGrantedByUserId"].is_string());
        assert_eq!(audits("true"), 1);
        assert_eq!(me(&server, &headers).await["capabilities"]["systemHealth"], true);
        assert_eq!(server.request(reqwest::Method::GET, "/api/agent/health", &headers, None).await.status(), 200);
        let (status, revoked) = server.send(reqwest::Method::PUT, &format!("/api/admin/external-agents/{id}/system-health-grant"), admin, Some(json!({"granted":false}))).await;
        assert_eq!(status, 200);
        assert!(revoked["agent"]["systemHealthGrantedAt"].is_null());
        assert!(revoked["agent"]["systemHealthGrantedByUserId"].is_null());
        assert_eq!(audits("false"), 1);
        assert_eq!(me(&server, &headers).await["systemHealthGrant"], false);
        assert_eq!(server.request(reqwest::Method::GET, "/api/agent/health", &headers, None).await.status(), 403);
        assert_eq!(server.send(reqwest::Method::PUT, &format!("/api/admin/external-agents/{id}/system-health-grant"), Some(server.member_cookie.as_str()), Some(json!({"granted":true}))).await.0, 404);
    }

    #[tokio::test]
    async fn administrators_toggle_apply_update_grants_for_paired_agents() {
        let server = server(None).await;
        let admin = Some(server.admin_cookie.as_str());
        let (_, created) = server.send(reqwest::Method::POST, "/api/admin/external-agents", admin, Some(json!({"name":"Update agent","companyId":"company_api","projectIds":["project_api"]}))).await;
        assert!(created["agent"]["applyUpdateGrantedAt"].is_null(), "the grant is off for a new agent");
        let id = created["agent"]["id"].as_str().unwrap();
        let (_, paired) = server.send(reqwest::Method::POST, "/api/agent/pairing/exchange", None, Some(json!({"pairingCode":created["pairingCode"],"profileId":"apply-update"}))).await;
        let bearer = format!("Bearer {}", paired["credential"].as_str().unwrap());
        let headers = [("authorization", bearer.as_str())];
        async fn me(server: &Server, headers: &[(&str, &str)]) -> Value {
            server.request(reqwest::Method::GET, "/api/agent/me", headers, None).await.json::<Value>().await.unwrap()
        }
        async fn apply(server: &Server, headers: &[(&str, &str)]) -> Value {
            server.request(reqwest::Method::POST, "/api/agent/update", headers, Some(json!({"idempotencyKey":"admin-grant-update"}))).await.json::<Value>().await.unwrap()
        }
        let audits = |granted: &str| -> i64 {
            server.state.with_database(|database| database.connection().query_row(
                "SELECT COUNT(*) FROM suplex_audit_events WHERE action = 'external_agent_apply_update_grant_updated' AND json_extract(metadata_json, '$.agentId') = ?1 AND json_extract(metadata_json, '$.applyUpdateGranted') = ?2",
                [id, granted],
                |row| row.get(0),
            ).unwrap())
        };
        assert_eq!(me(&server, &headers).await["applyUpdateGrant"], false);
        assert_eq!(apply(&server, &headers).await["code"], "apply_update_grant_required");
        let (status, granted) = server.send(reqwest::Method::PUT, &format!("/api/admin/external-agents/{id}/apply-update-grant"), admin, Some(json!({"granted":true}))).await;
        assert_eq!(status, 200);
        assert!(granted["agent"]["applyUpdateGrantedAt"].is_string());
        assert!(granted["agent"]["applyUpdateGrantedByUserId"].is_string());
        assert_eq!(audits("true"), 1);
        assert_eq!(me(&server, &headers).await["capabilities"]["applyUpdate"], true);
        // The fixture host has no installation, so the granted command refuses with that reason.
        let refused = apply(&server, &headers).await;
        assert_eq!((refused["code"].as_str(), refused["reason"].as_str()), (Some("update_apply_unavailable"), Some("no_installation")), "{refused}");
        let (status, revoked) = server.send(reqwest::Method::PUT, &format!("/api/admin/external-agents/{id}/apply-update-grant"), admin, Some(json!({"granted":false}))).await;
        assert_eq!(status, 200);
        assert!(revoked["agent"]["applyUpdateGrantedAt"].is_null());
        assert!(revoked["agent"]["applyUpdateGrantedByUserId"].is_null());
        assert_eq!(audits("false"), 1);
        assert_eq!(me(&server, &headers).await["applyUpdateGrant"], false);
        assert_eq!(apply(&server, &headers).await["code"], "apply_update_grant_required");
        assert_eq!(server.send(reqwest::Method::PUT, &format!("/api/admin/external-agents/{id}/apply-update-grant"), Some(server.member_cookie.as_str()), Some(json!({"granted":true}))).await.0, 404);
    }

    #[tokio::test]
    async fn administrators_toggle_project_agents_grants_for_paired_agents() {
        let server = server(None).await;
        let admin = Some(server.admin_cookie.as_str());
        let (_, created) = server.send(reqwest::Method::POST, "/api/admin/external-agents", admin, Some(json!({"name":"Project agents agent","companyId":"company_api","projectIds":["project_api"]}))).await;
        assert!(created["agent"]["projectAgentsGrantedAt"].is_null());
        let id = created["agent"]["id"].as_str().unwrap();
        let (_, paired) = server.send(reqwest::Method::POST, "/api/agent/pairing/exchange", None, Some(json!({"pairingCode":created["pairingCode"],"profileId":"project-agents"}))).await;
        let bearer = format!("Bearer {}", paired["credential"].as_str().unwrap());
        let headers = [("authorization", bearer.as_str())];
        async fn me(server: &Server, headers: &[(&str, &str)]) -> Value {
            server.request(reqwest::Method::GET, "/api/agent/me", headers, None).await.json::<Value>().await.unwrap()
        }
        let write = |token: Value| json!({"updatedAt": token, "idempotencyKey": "admin-grant-1", "rootProfileId": "profile_native_root"});
        let identity = me(&server, &headers).await;
        assert_eq!(identity["projectAgentsGrant"], false);
        let token = identity["projects"][0]["updatedAt"].clone();
        assert_eq!(server.request(reqwest::Method::PATCH, "/api/agent/projects/project_api/agents", &headers, Some(write(token.clone()))).await.status(), 404);
        let (status, granted) = server.send(reqwest::Method::PUT, &format!("/api/admin/external-agents/{id}/project-agents-grant"), admin, Some(json!({"granted":true}))).await;
        assert_eq!(status, 200);
        assert!(granted["agent"]["projectAgentsGrantedAt"].is_string());
        assert!(granted["agent"]["projectAgentsGrantedByUserId"].is_string());
        assert_eq!(me(&server, &headers).await["capabilities"]["projectAgents"], true);
        assert_eq!(server.request(reqwest::Method::PATCH, "/api/agent/projects/project_api/agents", &headers, Some(write(token))).await.status(), 200);
        let (status, revoked) = server.send(reqwest::Method::PUT, &format!("/api/admin/external-agents/{id}/project-agents-grant"), admin, Some(json!({"granted":false}))).await;
        assert_eq!(status, 200);
        assert!(revoked["agent"]["projectAgentsGrantedAt"].is_null());
        assert_eq!(me(&server, &headers).await["projectAgentsGrant"], false);
        assert_eq!(server.send(reqwest::Method::PUT, &format!("/api/admin/external-agents/{id}/project-agents-grant"), Some(server.member_cookie.as_str()), Some(json!({"granted":true}))).await.0, 404);
    }

    #[tokio::test]
    async fn administrators_toggle_project_delivery_defaults_grants_for_paired_agents() {
        let server = server(None).await;
        let admin = Some(server.admin_cookie.as_str());
        let (_, created) = server.send(reqwest::Method::POST, "/api/admin/external-agents", admin, Some(json!({"name":"Project delivery defaults agent","companyId":"company_api","projectIds":["project_api"]}))).await;
        assert!(created["agent"]["projectDeliveryDefaultsGrantedAt"].is_null());
        let id = created["agent"]["id"].as_str().unwrap();
        let (_, paired) = server.send(reqwest::Method::POST, "/api/agent/pairing/exchange", None, Some(json!({"pairingCode":created["pairingCode"],"profileId":"project-delivery-defaults"}))).await;
        let bearer = format!("Bearer {}", paired["credential"].as_str().unwrap());
        let headers = [("authorization", bearer.as_str())];
        async fn me(server: &Server, headers: &[(&str, &str)]) -> Value {
            server.request(reqwest::Method::GET, "/api/agent/me", headers, None).await.json::<Value>().await.unwrap()
        }
        let write = |token: Value| json!({"updatedAt": token, "idempotencyKey": "admin-defaults-grant-1", "runProjectTests": false});
        let identity = me(&server, &headers).await;
        assert_eq!(identity["projectDeliveryDefaultsGrant"], false);
        assert_eq!(identity["capabilities"]["projectDeliveryDefaults"], false);
        let token = identity["projects"][0]["updatedAt"].clone();
        assert_eq!(server.request(reqwest::Method::PATCH, "/api/agent/projects/project_api/delivery-defaults", &headers, Some(write(token.clone()))).await.status(), 404);
        let (status, granted) = server.send(reqwest::Method::PUT, &format!("/api/admin/external-agents/{id}/project-delivery-defaults-grant"), admin, Some(json!({"granted":true}))).await;
        assert_eq!(status, 200);
        assert!(granted["agent"]["projectDeliveryDefaultsGrantedAt"].is_string());
        assert!(granted["agent"]["projectDeliveryDefaultsGrantedByUserId"].is_string());
        let refreshed = me(&server, &headers).await;
        assert_eq!(refreshed["projectDeliveryDefaultsGrant"], true);
        assert_eq!(refreshed["capabilities"]["projectDeliveryDefaults"], true);
        assert_eq!(server.request(reqwest::Method::PATCH, "/api/agent/projects/project_api/delivery-defaults", &headers, Some(write(token))).await.status(), 200);
        let (status, revoked) = server.send(reqwest::Method::PUT, &format!("/api/admin/external-agents/{id}/project-delivery-defaults-grant"), admin, Some(json!({"granted":false}))).await;
        assert_eq!(status, 200);
        assert!(revoked["agent"]["projectDeliveryDefaultsGrantedAt"].is_null());
        assert_eq!(me(&server, &headers).await["projectDeliveryDefaultsGrant"], false);
        assert_eq!(server.send(reqwest::Method::PUT, &format!("/api/admin/external-agents/{id}/project-delivery-defaults-grant"), Some(server.member_cookie.as_str()), Some(json!({"granted":true}))).await.0, 404);
    }
}
