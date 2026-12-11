#[cfg(test)]
mod tests {
    use std::time::Duration;

    use reqwest::Method;
    use serde_json::Value;

    use super::*;
    use crate::{
        http::routes::task_pane::tests::{
            client::{Frame, connect},
            enable_host_terminals, fixture, wait_for_output,
        },
        integrations::herdr_bridge::tests::fake_terminal,
        profiles::provider_login::tests::login_herdr,
    };

    #[tokio::test]
    async fn provider_login_and_instance_routes_create_reuse_and_close_sign_in_panes() {
        let mut fixture = fixture();
        fixture.state.herdr = login_herdr().0;
        let address = fixture.serve().await;
        let client = reqwest::Client::new();
        let request = |method: Method, path: &str| {
            client
                .request(method, format!("http://{address}{path}"))
                .header("host", "127.0.0.1:4113")
                .header("origin", "http://127.0.0.1:4113")
                .header("cookie", &fixture.cookie)
        };
        let status = |response: reqwest::Response| response.status().as_u16();
        let started = request(Method::POST, "/api/admin/providers/devin/login")
            .send()
            .await
            .unwrap();
        assert_eq!(started.status(), 200);
        assert_eq!(started.headers()["cache-control"], "private, no-store");
        assert_eq!(
            started.json::<Value>().await.unwrap(),
            json!({"paneId":"pane-login-1"})
        );
        let reused: Value = request(Method::POST, "/api/admin/providers/devin/login")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(reused["paneId"], "pane-login-1");
        assert_eq!(
            status(
                request(Method::POST, "/api/admin/providers/openai/login")
                    .send()
                    .await
                    .unwrap()
            ),
            400
        );
        let refused = request(Method::POST, "/api/admin/provider-instances")
            .json(&json!({"provider":"opencode","label":"No"}))
            .send()
            .await
            .unwrap();
        assert_eq!(status(refused), 422);
        let created = request(Method::POST, "/api/admin/provider-instances")
            .json(&json!({"provider":"claude-code","label":" Work "}))
            .send()
            .await
            .unwrap();
        assert_eq!(created.status(), 201);
        let instance: Value = created.json().await.unwrap();
        assert_eq!(instance["label"], "Work");
        assert!(std::path::Path::new(instance["homeDirectory"].as_str().unwrap()).is_dir());
        let id = instance["id"].as_str().unwrap();
        let login: Value = request(
            Method::POST,
            &format!("/api/admin/provider-instances/{id}/login"),
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
        assert_eq!(login["paneId"], "pane-login-2");
        assert_eq!(
            status(
                request(
                    Method::POST,
                    "/api/admin/provider-instances/instance_missing/login"
                )
                .send()
                .await
                .unwrap()
            ),
            404
        );
        let listed: Value = request(Method::GET, "/api/admin/provider-instances")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(listed["instances"][0]["id"], id);
        assert!(listed["instances"][0]["readiness"]["status"].is_string());
        assert!(listed["instances"][0]["connection"]["status"].is_string());
        assert_eq!(
            status(
                request(Method::DELETE, "/api/admin/provider-login/pane-login-1")
                    .send()
                    .await
                    .unwrap()
            ),
            404
        );
        assert_eq!(
            status(
                request(Method::DELETE, "/api/admin/provider-login/pane-login-2")
                    .send()
                    .await
                    .unwrap()
            ),
            204
        );
        assert_eq!(
            status(
                request(
                    Method::DELETE,
                    &format!("/api/admin/provider-instances/{id}")
                )
                .send()
                .await
                .unwrap()
            ),
            204
        );
        assert_eq!(
            status(
                request(
                    Method::DELETE,
                    &format!("/api/admin/provider-instances/{id}")
                )
                .send()
                .await
                .unwrap()
            ),
            404
        );
        fixture.execute("UPDATE suplex_users SET role = 'member'", &[]);
        assert_eq!(
            status(
                request(Method::POST, "/api/admin/providers/devin/login")
                    .send()
                    .await
                    .unwrap()
            ),
            403
        );
        assert_eq!(
            status(
                request(Method::GET, "/api/admin/provider-instances")
                    .send()
                    .await
                    .unwrap()
            ),
            403
        );
        let _ = std::fs::remove_dir_all(&fixture.root);
    }

    #[tokio::test]
    async fn provider_install_opens_its_own_pane_with_the_install_command_and_closes() {
        let mut fixture = fixture();
        let (herdr, calls) = login_herdr();
        fixture.state.herdr = herdr;
        let address = fixture.serve().await;
        let client = reqwest::Client::new();
        let request = |method: Method, path: &str| {
            client
                .request(method, format!("http://{address}{path}"))
                .header("host", "127.0.0.1:4113")
                .header("origin", "http://127.0.0.1:4113")
                .header("cookie", &fixture.cookie)
        };
        let post = |path: &'static str| request(Method::POST, path).send();

        let started = post("/api/admin/providers/devin/install").await.unwrap();
        assert_eq!(started.status(), 200);
        assert_eq!(started.headers()["cache-control"], "private, no-store");
        assert_eq!(
            started.json::<Value>().await.unwrap(),
            json!({"paneId":"pane-login-1"})
        );
        let (command, _) = crate::profiles::provider_readiness::install_remedy("devin");
        assert!(
            calls
                .lock()
                .unwrap()
                .iter()
                .any(|call| call.iter().any(|arg| arg.contains(command))),
            "the pane runs the install command"
        );

        let reused: Value = post("/api/admin/providers/devin/install")
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(reused["paneId"], "pane-login-1");

        // The sign-in has its own target, so it does not reuse the install pane.
        let login: Value = post("/api/admin/providers/devin/login")
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(login["paneId"], "pane-login-2");
        let install: Value = post("/api/admin/providers/devin/install")
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(install["paneId"], "pane-login-3");

        assert_eq!(
            post("/api/admin/providers/openai/install")
                .await
                .unwrap()
                .status(),
            400
        );
        let closed = request(Method::DELETE, "/api/admin/provider-login/pane-login-3")
            .send()
            .await
            .unwrap();
        assert_eq!(closed.status(), 204);

        fixture.execute("UPDATE suplex_users SET role = 'member'", &[]);
        assert_eq!(
            post("/api/admin/providers/devin/install")
                .await
                .unwrap()
                .status(),
            403
        );
        let _ = std::fs::remove_dir_all(&fixture.root);
    }

    #[tokio::test]
    async fn the_sign_in_terminal_is_admin_only_and_bridges_control_input() {
        let mut fixture = fixture();
        let frame = r#"{"type":"terminal.frame","seq":1,"full":true,"width":80,"height":24,"bytes":"aGk="}"#;
        let script = fake_terminal(&fixture.root.join("herdr"), &[frame]);
        let (mut herdr, _) = login_herdr();
        herdr.binary = script.to_string_lossy().into_owned();
        fixture.state.herdr = herdr;
        let session = fixture
            .state
            .provider_logins
            .start(
                &fixture.state.herdr,
                "provider:codex",
                "codex",
                "codex login",
                "/",
                None,
            )
            .unwrap();
        let address = fixture.serve().await;
        let path = format!(
            "/api/admin/provider-login/{}/terminal?cols=100&rows=30",
            session.pane_id
        );
        let cookie = ("cookie", fixture.cookie.as_str());
        let (_, mut unknown) = connect(
            address,
            "/api/admin/provider-login/pane-unknown/terminal",
            &[cookie],
        )
        .await;
        assert_eq!(unknown.next().await, Frame::Close(4404, "not found".into()));
        let (_, mut foreign) = connect(
            address,
            &path,
            &[cookie, ("origin", "https://evil.example")],
        )
        .await;
        assert_eq!(foreign.next().await, Frame::Close(4403, "origin".into()));
        let (_, mut terminal) = connect(address, &path, &[cookie]).await;
        let Frame::Text(opened) = terminal.next().await else {
            panic!("open message")
        };
        assert_eq!(
            serde_json::from_str::<Value>(&opened).unwrap(),
            json!({"type":"open","paneId":"pane-login-1","readOnly":false,"cols":100,"rows":30,"scroll":"remote"})
        );
        assert_eq!(
            terminal.next().await,
            Frame::Text(r#"{"type":"size","cols":80,"rows":24}"#.into())
        );
        assert_eq!(terminal.next().await, Frame::Binary(b"hi".to_vec()));
        terminal.send(2, b"yes\n").await;
        let stdin = fixture.root.join("herdr/stdin");
        for _ in 0..100 {
            if std::fs::read_to_string(&stdin).is_ok_and(|text| !text.is_empty()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(
            std::fs::read_to_string(&stdin).unwrap(),
            "{\"type\":\"terminal.input\",\"bytes\":\"eWVzCg==\"}\n"
        );
        assert!(
            fixture
                .state
                .provider_logins
                .close(&fixture.state.herdr, &session.pane_id)
                .is_some()
        );
        assert_eq!(
            terminal.next().await,
            Frame::Close(4404, "pane closed".into())
        );
        fixture.execute("UPDATE suplex_users SET role = 'member'", &[]);
        let (_, mut member) = connect(address, &path, &[cookie]).await;
        assert_eq!(member.next().await, Frame::Close(4403, "access".into()));
        let _ = std::fs::remove_dir_all(&fixture.root);
    }

    #[tokio::test]
    async fn host_sign_in_terminals_start_attach_and_close_without_herdr() {
        let mut fixture = fixture();
        fixture.state.herdr = crate::integrations::herdr::Herdr::new(
            fixture.root.join("no-herdr").to_string_lossy(),
        );
        enable_host_terminals(&fixture.state);
        let session = fixture
            .state
            .provider_logins
            .start_host(
                &fixture.state.herdr,
                "provider:codex",
                "codex",
                "echo signed-in-$((6*7)); read answer; echo \"answer:$answer\"; read done",
                "/",
                None,
            )
            .unwrap();
        assert!(session.host);
        assert_eq!(
            fixture
                .state
                .provider_logins
                .start_host(
                    &fixture.state.herdr,
                    "provider:codex",
                    "codex",
                    "x",
                    "/",
                    None,
                )
                .unwrap(),
            session
        );
        let address = fixture.serve().await;
        let path = format!(
            "/api/admin/provider-login/{}/terminal?cols=100&rows=30",
            session.pane_id
        );
        let cookie = ("cookie", fixture.cookie.as_str());
        let (_, mut terminal) = connect(address, &path, &[cookie]).await;
        let Frame::Text(opened) = terminal.next().await else {
            panic!("open message")
        };
        assert_eq!(
            serde_json::from_str::<Value>(&opened).unwrap(),
            json!({"type":"open","paneId":session.pane_id,"readOnly":false,"cols":100,"rows":30,"scroll":"local"})
        );
        wait_for_output(&mut terminal, "signed-in-42").await;
        terminal.send(2, b"yes\n").await;
        wait_for_output(&mut terminal, "answer:yes").await;
        let client = reqwest::Client::new();
        let closed = client
            .delete(format!(
                "http://{address}/api/admin/provider-login/{}",
                session.pane_id
            ))
            .header("host", "127.0.0.1:4113")
            .header("origin", "http://127.0.0.1:4113")
            .header("cookie", &fixture.cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(closed.status(), 204);
        loop {
            if let Frame::Close(code, _) = terminal.next().await {
                assert!([1000, 4404].contains(&code));
                break;
            }
        }
        assert!(fixture.state.provider_logins.get(&session.pane_id).is_none());
        fixture.state.host_terminals.close_all().await;
        let _ = std::fs::remove_dir_all(&fixture.root);
    }

    #[tokio::test]
    async fn provider_connection_routes_report_status_and_enforce_admin_access() {
        let mut fixture = fixture();
        fixture.state.herdr = login_herdr().0;
        let address = fixture.serve().await;
        let client = reqwest::Client::new();
        let request = |method: Method, path: &str| {
            client
                .request(method, format!("http://{address}{path}"))
                .header("host", "127.0.0.1:4113")
                .header("origin", "http://127.0.0.1:4113")
                .header("cookie", &fixture.cookie)
        };
        let response = request(Method::GET, "/api/admin/providers/claude-code/connection")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["cache-control"], "private, no-store");
        let body: Value = response.json().await.unwrap();
        assert!(matches!(
            body["status"].as_str(),
            Some("connected" | "not-connected" | "unknown")
        ));
        assert_eq!(body["loginCommand"], "claude auth login");
        assert_eq!(body["runtimeAuthFailed"], false);

        let created: Value = request(Method::POST, "/api/admin/provider-instances")
            .json(&json!({"provider":"claude-code","label":"Dedicated"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let id = created["id"].as_str().unwrap();
        let instance_conn = request(
            Method::GET,
            &format!("/api/admin/provider-instances/{id}/connection"),
        )
        .send()
        .await
        .unwrap();
        assert_eq!(instance_conn.status(), 200);
        let instance_body: Value = instance_conn.json().await.unwrap();
        let command = instance_body["loginCommand"].as_str().unwrap();
        assert!(command.contains("CLAUDE_CONFIG_DIR="), "{command}");
        assert!(command.ends_with("auth login"), "{command}");

        assert_eq!(
            request(
                Method::GET,
                "/api/admin/provider-instances/instance_missing/connection"
            )
            .send()
            .await
            .unwrap()
            .status(),
            404
        );
        fixture.execute("UPDATE suplex_users SET role = 'member'", &[]);
        assert_eq!(
            request(Method::GET, "/api/admin/providers/claude-code/connection")
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
        let _ = std::fs::remove_dir_all(&fixture.root);
    }
}
