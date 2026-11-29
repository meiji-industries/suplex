#[cfg(test)]
mod update_tests {
    use std::sync::{Arc, Mutex};

    use chrono::Utc;
    use rusqlite::params;
    use serde_json::{Map, Value, json};

    use super::tests::{Agent, agent_using};
    use crate::{
        identity::external_agents,
        integrations::suplex::{bridge, runtime::SuplexMcpRuntime},
        platform::{
            agent_update::{ApplyBlocker, HostUpdate},
            config::Installation,
        },
    };

    const FROM: &str = "1111111111111111111111111111111111111111";
    const TARGET: &str = "2222222222222222222222222222222222222222";

    /// The host the fake update path reports.
    struct Host {
        status: Value,
        current_revision: String,
        /// What a check finds on the remote.
        remote_revision: String,
        /// The revision a snapshot reports as available.
        available: Option<String>,
        blocker: Option<ApplyBlocker>,
        checks: u32,
        checks_while_applying: u32,
        applies: u32,
    }

    /// Stands in for `update::snapshot` and `update::request_apply`, so no
    /// test runs a Git fetch, a build, or a restart.
    #[derive(Clone)]
    struct FakeUpdate(Arc<Mutex<Host>>);

    impl FakeUpdate {
        fn new() -> Self {
            Self(Arc::new(Mutex::new(Host {
                status: json!({"kind": "idle"}),
                current_revision: FROM.to_owned(),
                remote_revision: FROM.to_owned(),
                available: None,
                blocker: None,
                checks: 0,
                checks_while_applying: 0,
                applies: 0,
            })))
        }

        fn host(&self) -> std::sync::MutexGuard<'_, Host> {
            self.0.lock().unwrap()
        }

        /// Checks, checks while an update applied, and applies.
        fn counts(&self) -> (u32, u32, u32) {
            let host = self.host();
            (host.checks, host.checks_while_applying, host.applies)
        }
    }

    impl HostUpdate for FakeUpdate {
        fn snapshot(&self, _: Option<&Installation>, check: bool) -> Option<Value> {
            let mut host = self.host();
            if check {
                host.checks += 1;
                if host.status["kind"] == "applying" {
                    host.checks_while_applying += 1;
                }
                host.available =
                    (host.remote_revision != host.current_revision).then(|| host.remote_revision.clone());
                host.status = json!({"kind": if host.available.is_some() { "available" } else { "current" }});
            }
            let mut snapshot = json!({"status": host.status, "canRestart": host.blocker.is_none(), "currentRevision": host.current_revision});
            if let Some(available) = &host.available {
                snapshot["availableRevision"] = json!(available);
            }
            Some(snapshot)
        }

        fn blocker(&self, _: Option<&Installation>) -> Option<ApplyBlocker> {
            self.host().blocker
        }

        fn request_apply(
            &self,
            _: Option<&Installation>,
        ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
            let mut host = self.host();
            host.applies += 1;
            host.status = json!({"kind": "applying", "step": "fetch", "message": "Suplex checks the update."});
            Ok(json!({"accepted": true, "status": host.status}))
        }
    }

    async fn fixture() -> (Agent, FakeUpdate) {
        let fake = FakeUpdate::new();
        let host_update = fake.clone();
        // The fake replaces the host update operations, so no test fetches, builds, or restarts.
        let agent = agent_using(move |mut state| {
            state.host_update = Arc::new(host_update);
            state
        })
        .await;
        (agent, fake)
    }

    fn set_apply_update_grant(agent: &Agent, granted: bool) {
        agent.server.state.with_database(|database| {
            database.connection().execute(
                "UPDATE suplex_external_agents SET apply_update_granted_at = ?1 WHERE id = ?2",
                params![granted.then(|| Utc::now().to_rfc3339()), agent.agent_id],
            ).unwrap();
        });
    }

    /// One active task in the agent's project and one in a project it has no grant for.
    async fn active_tasks(agent: &Agent) -> String {
        let granted = agent.create("Granted active task", "update-active-1").await;
        let hidden = agent.create("Hidden active task", "update-active-2").await;
        let (granted, hidden) = (granted["id"].as_str().unwrap().to_owned(), hidden["id"].as_str().unwrap().to_owned());
        agent.server.state.with_database(|database| {
            database.connection().execute("UPDATE suplex_task_controls SET status = 'active' WHERE task_id IN (?1, ?2)", params![granted, hidden]).unwrap();
            database.connection().execute("UPDATE suplex_tasks SET project_id = 'project_api_2' WHERE id = ?1", [&hidden]).unwrap();
        });
        granted
    }

    fn finish_tasks(agent: &Agent) {
        agent.server.state.with_database(|database| {
            database.connection().execute("UPDATE suplex_task_controls SET status = 'delivered' WHERE status = 'active'", []).unwrap();
        });
    }

    async fn apply(agent: &Agent, body: Value) -> (u16, Value) {
        agent.call(reqwest::Method::POST, "/api/agent/update", Some(body)).await
    }

    async fn status(agent: &Agent, path: &str) -> Value {
        let (status, body) = agent.call(reqwest::Method::GET, path, None).await;
        assert_eq!(status, 200, "{body}");
        body
    }

    /// Every paired agent reads the update state without a grant; a check asks
    /// the owning system, and active tasks outside its grants are only counted.
    #[tokio::test]
    async fn every_paired_agent_reads_the_update_state_and_the_tasks_a_restart_affects() {
        let (agent, fake) = fixture().await;
        let granted = active_tasks(&agent).await;
        assert_eq!(agent.server.request(reqwest::Method::GET, "/api/agent/update", &[], None).await.status(), 401);
        for path in ["/api/agent/update", "/api/hermes/update"] {
            let state = status(&agent, path).await;
            assert_eq!(state["currentVersion"], env!("CARGO_PKG_VERSION"));
            assert_eq!(state["currentRevision"], FROM);
            assert_eq!((state["latestRevision"].clone(), state["latestVersion"].clone(), state["updatePending"].clone()), (Value::Null, Value::Null, json!(false)));
            assert_eq!((state["canApply"].clone(), state["cannotApplyReason"].clone()), (json!(false), json!("grant_required")), "{state}");
            assert!(state["cannotApplyMessage"].as_str().unwrap().contains("Apply Suplex updates"));
            assert_eq!(state["progress"]["phase"], "idle");
            assert_eq!(state["activeTasks"], json!({"tasks": [{"id": granted, "title": "Granted active task", "status": "active", "projectId": "project_api"}], "otherCount": 1, "total": 2}));
        }
        assert_eq!(fake.host().checks, 0, "a read without check asks nothing");

        fake.host().remote_revision = TARGET.to_owned();
        let checked = status(&agent, "/api/agent/update?check=true").await;
        assert_eq!(fake.host().checks, 1);
        assert_eq!((checked["latestRevision"].clone(), checked["updatePending"].clone()), (json!(TARGET), json!(true)));
        let invalid = agent.call(reqwest::Method::GET, "/api/agent/update?check=yes", None).await;
        assert_eq!((invalid.0, invalid.1["code"].as_str()), (400, Some("request_invalid")));

        set_apply_update_grant(&agent, true);
        let state = status(&agent, "/api/agent/update").await;
        assert_eq!((state["canApply"].clone(), state["cannotApplyReason"].clone()), (json!(true), Value::Null));
        fake.host().blocker = Some(ApplyBlocker::NotSupervised);
        let state = status(&agent, "/api/agent/update").await;
        assert_eq!((state["canApply"].clone(), state["cannotApplyReason"].clone()), (json!(false), json!("not_supervised")));
    }

    /// A check never replaces the state of an update that applies.
    #[tokio::test]
    async fn a_check_never_disturbs_an_update_that_applies() {
        let (agent, fake) = fixture().await;
        fake.host().status = json!({"kind": "applying", "step": "build", "message": "Suplex builds production assets."});
        let state = status(&agent, "/api/agent/update?check=true").await;
        assert_eq!(fake.counts(), (0, 0, 0));
        assert_eq!(fake.host().status["kind"], "applying");
        assert_eq!(state["progress"]["phase"], "started");
        assert_eq!(state["progress"]["step"], "build");
        fake.host().status = json!({"kind": "applying", "step": "restart", "message": "Suplex restarts the host."});
        assert_eq!(status(&agent, "/api/agent/update?check=true").await["progress"]["phase"], "restarting");
        assert_eq!(fake.host().checks, 0);
    }

    /// Capabilities and `/me` report the versions and the live apply update grant.
    #[tokio::test]
    async fn capabilities_report_the_versions_and_the_live_apply_update_grant() {
        let (agent, _) = fixture().await;
        let (_, capabilities) = agent.call(reqwest::Method::GET, "/api/agent/capabilities", None).await;
        assert_eq!((capabilities["apiVersion"].clone(), capabilities["serverVersion"].clone()), (json!("v1"), json!(env!("CARGO_PKG_VERSION"))));
        let openapi: Value = serde_json::from_str(include_str!("../../src/http/routes/agent_api_openapi.json")).unwrap();
        assert_eq!(capabilities["apiVersion"], openapi["info"]["version"]);
        assert_eq!(capabilities["capabilities"]["applyUpdate"], false);
        let commands = |capabilities: &Value| capabilities["autonomousCommands"].as_array().unwrap().clone();
        assert!(!commands(&capabilities).contains(&json!("apply_update")));
        assert!(commands(&capabilities).contains(&json!("get_update_status")));
        let (_, identity) = agent.call(reqwest::Method::GET, "/api/agent/me", None).await;
        assert_eq!((identity["capabilities"]["applyUpdate"].clone(), identity["applyUpdateGrant"].clone()), (json!(false), json!(false)));

        set_apply_update_grant(&agent, true);
        let (_, capabilities) = agent.call(reqwest::Method::GET, "/api/agent/capabilities", None).await;
        assert_eq!(capabilities["capabilities"]["applyUpdate"], true);
        assert!(commands(&capabilities).contains(&json!("apply_update")));
        let (_, identity) = agent.call(reqwest::Method::GET, "/api/agent/me", None).await;
        assert_eq!((identity["capabilities"]["applyUpdate"].clone(), identity["applyUpdateGrant"].clone()), (json!(true), json!(true)));
    }

    /// Without the grant nothing starts; with it and no pending update, nothing restarts.
    #[tokio::test]
    async fn the_apply_command_needs_the_grant_and_does_nothing_without_a_pending_update() {
        let (agent, fake) = fixture().await;
        let (status_code, denied) = apply(&agent, json!({"idempotencyKey": "update-1"})).await;
        assert_eq!((status_code, denied["code"].as_str()), (403, Some("apply_update_grant_required")), "{denied}");
        assert!(denied["error"].as_str().unwrap().contains("Apply Suplex updates"));
        assert_eq!(fake.counts(), (0, 0, 0));
        let (status_code, invalid) = apply(&agent, json!({})).await;
        assert_eq!((status_code, invalid["code"].as_str()), (400, Some("request_invalid")));

        set_apply_update_grant(&agent, true);
        let (status_code, current) = apply(&agent, json!({"idempotencyKey": "update-1"})).await;
        assert_eq!(status_code, 200, "{current}");
        assert_eq!(current["outcome"], "no_update");
        assert_eq!((current["targetRevision"].clone(), current["progress"]["phase"].clone()), (Value::Null, json!("idle")));
        assert_eq!(fake.counts(), (1, 0, 0), "a fresh check decides, and nothing applies");
        assert_eq!(apply(&agent, json!({"idempotencyKey": "update-1"})).await, (200, current.clone()), "the key replays");
        assert_eq!(fake.host().checks, 1);

        set_apply_update_grant(&agent, false);
        assert_eq!(apply(&agent, json!({"idempotencyKey": "update-2"})).await.0, 403, "revocation applies to the next request");
    }

    /// Active tasks stop the apply until the agent allows them; the apply uses
    /// the update path once, and a repeated key or a second request while it
    /// applies starts no second update. After the restart the result is done.
    #[tokio::test]
    async fn the_apply_command_starts_one_update_and_reports_its_outcome_after_the_restart() {
        let (agent, fake) = fixture().await;
        set_apply_update_grant(&agent, true);
        let granted = active_tasks(&agent).await;
        fake.host().remote_revision = TARGET.to_owned();

        let (status_code, refused) = apply(&agent, json!({"idempotencyKey": "update-active"})).await;
        assert_eq!((status_code, refused["code"].as_str()), (409, Some("active_tasks_running")), "{refused}");
        assert_eq!(refused["activeTasks"]["tasks"][0]["id"], json!(granted));
        assert_eq!((refused["activeTasks"]["otherCount"].clone(), refused["activeTasks"]["total"].clone()), (json!(1), json!(2)));
        assert_eq!(fake.host().applies, 0);

        let body = json!({"idempotencyKey": "update-go", "allowActiveTasks": true});
        let (status_code, started) = apply(&agent, body.clone()).await;
        assert_eq!(status_code, 202, "{started}");
        assert_eq!((started["outcome"].clone(), started["targetRevision"].clone(), started["fromRevision"].clone()), (json!("started"), json!(TARGET), json!(FROM)));
        assert_eq!((started["progress"]["phase"].clone(), started["progress"]["targetRevision"].clone()), (json!("started"), json!(TARGET)));
        assert_eq!(started["activeTasks"]["tasks"][0]["id"], json!(granted));
        assert_eq!(fake.host().applies, 1);
        let audit: (i64, Option<String>) = agent.server.state.with_database(|database| database.connection().query_row(
            "SELECT COUNT(*), MAX(json_extract(metadata_json, '$.targetRevision')) FROM suplex_audit_events WHERE action = 'external_agent_update_apply_requested' AND actor_agent_id = ?1 AND actor_user_id IS NULL",
            [&agent.agent_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap());
        assert_eq!(audit, (1, Some(TARGET.to_owned())));

        let checks = fake.host().checks;
        let (status_code, again) = apply(&agent, json!({"idempotencyKey": "update-again"})).await;
        assert_eq!((status_code, again["outcome"].clone()), (200, json!("already_applying")), "{again}");
        assert_eq!(again["progress"]["phase"], "started");
        assert_eq!(fake.counts(), (checks, 0, 1), "no second update and no check while it applies");
        let (status_code, replay) = apply(&agent, body.clone()).await;
        assert_eq!((status_code, replay.clone()), (202, started.clone()));
        let (status_code, conflict) = apply(&agent, json!({"idempotencyKey": "update-go"})).await;
        assert_eq!((status_code, conflict["code"].as_str()), (409, Some("idempotency_conflict")), "{conflict}");

        fake.host().status = json!({"kind": "applying", "step": "restart", "message": "Suplex restarts the host."});
        assert_eq!(status(&agent, "/api/agent/update").await["progress"]["phase"], "restarting");

        // The host restarted into the target: the update state file is current again.
        {
            let mut host = fake.host();
            host.status = json!({"kind": "current"});
            host.current_revision = TARGET.to_owned();
            host.available = None;
        }
        finish_tasks(&agent);
        let state = status(&agent, "/api/agent/update").await;
        assert_eq!((state["progress"]["phase"].clone(), state["progress"]["targetRevision"].clone(), state["currentRevision"].clone()), (json!("done"), json!(TARGET), json!(TARGET)), "{state}");
        let (status_code, replay) = apply(&agent, body).await;
        assert_eq!((status_code, replay["outcome"].clone(), replay["progress"]["phase"].clone()), (202, json!("started"), json!("done")));
        assert_eq!(fake.host().applies, 1, "a replay after the restart starts nothing");
    }

    /// A failed update reports the reason from the update status.
    #[tokio::test]
    async fn a_failed_update_reports_its_reason() {
        let (agent, fake) = fixture().await;
        set_apply_update_grant(&agent, true);
        fake.host().remote_revision = TARGET.to_owned();
        let body = json!({"idempotencyKey": "update-fails"});
        assert_eq!(apply(&agent, body.clone()).await.0, 202);
        fake.host().status = json!({"kind": "failed", "action": "apply", "message": "Suplex could not apply an update.", "error": "pnpm install failed"});
        let state = status(&agent, "/api/agent/update").await;
        assert_eq!((state["progress"]["phase"].clone(), state["progress"]["error"].clone()), (json!("failed"), json!("pnpm install failed")), "{state}");
        let (_, replay) = apply(&agent, body).await;
        assert_eq!((replay["progress"]["phase"].clone(), replay["progress"]["error"].clone()), (json!("failed"), json!("pnpm install failed")));

        // The update process ended without a change: the host still runs the old revision.
        fake.host().status = json!({"kind": "current"});
        let state = status(&agent, "/api/agent/update").await;
        assert_eq!(state["progress"]["phase"], "failed");
        assert!(state["progress"]["error"].as_str().unwrap().contains(FROM), "{state}");
    }

    /// A host that cannot apply refuses with a stable code and starts nothing.
    #[tokio::test]
    async fn a_host_that_cannot_apply_refuses_with_its_reason() {
        let (agent, fake) = fixture().await;
        set_apply_update_grant(&agent, true);
        fake.host().remote_revision = TARGET.to_owned();
        for blocker in [ApplyBlocker::Packaged, ApplyBlocker::NotSupervised, ApplyBlocker::NoInstallation] {
            fake.host().blocker = Some(blocker);
            let (status_code, refused) = apply(&agent, json!({"idempotencyKey": format!("blocked-{blocker}")})).await;
            assert_eq!((status_code, refused["code"].as_str(), refused["reason"].as_str()), (409, Some("update_apply_unavailable"), Some(blocker.as_str())), "{refused}");
            assert_eq!(refused["error"], blocker.message());
        }
        assert_eq!(fake.counts(), (0, 0, 0));

        // The production seam on a host without an installation refuses alike.
        let native = crate::http::routes::agent_api::tests::agent().await;
        set_apply_update_grant(&native, true);
        let state = status(&native, "/api/agent/update?check=true").await;
        assert_eq!((state["canApply"].clone(), state["cannotApplyReason"].clone(), state["progress"]["phase"].clone()), (json!(false), json!("no_installation"), json!("idle")));
        let (status_code, refused) = apply(&native, json!({"idempotencyKey": "native-1"})).await;
        assert_eq!((status_code, refused["code"].as_str(), refused["reason"].as_str()), (409, Some("update_apply_unavailable"), Some("no_installation")));
    }

    /// The stdio bridge and the in-process OAuth runtime return the same state
    /// and enforce the same grant.
    #[tokio::test]
    async fn both_mcp_transports_read_the_update_state_and_enforce_the_grant() {
        let (agent, fake) = fixture().await;
        let arguments = |value: Value| value.as_object().cloned().unwrap_or_default();
        let bridge = bridge::Bridge::new(bridge::Settings { base_url: agent.server.base.clone(), credential: agent.credential.clone() });
        let principal = agent.server.state.with_database(|database| external_agents::authenticate(database, &agent.credential, Utc::now()).unwrap());
        let runtime = SuplexMcpRuntime { state: agent.server.state.clone(), principal, agent_delivery: false };
        let http = status(&agent, "/api/agent/update").await;
        let (status_code, bridged) = bridge.call("suplex_update_status", &Map::new()).await.unwrap();
        assert_eq!((status_code, bridged.clone()), (200, http.clone()));
        let (status_code, local) = runtime.call("suplex_update_status", &Map::new()).await.unwrap();
        assert_eq!((status_code, local), (200, http));
        fake.host().remote_revision = TARGET.to_owned();
        let (_, checked) = bridge.call("suplex_update_status", &arguments(json!({"check": true}))).await.unwrap();
        assert_eq!(checked["latestRevision"], TARGET);
        let (_, checked) = runtime.call("suplex_update_status", &arguments(json!({"check": true}))).await.unwrap();
        assert_eq!(checked["latestRevision"], TARGET);
        assert_eq!(fake.host().checks, 2);

        let key = arguments(json!({"idempotencyKey": "mcp-update-1"}));
        let (status_code, refused) = bridge.call("suplex_apply_update", &key).await.unwrap();
        assert_eq!((status_code, refused["code"].as_str()), (403, Some("apply_update_grant_required")));
        let denied = runtime.call("suplex_apply_update", &key).await.unwrap_err();
        let (status_code, body) = crate::integrations::suplex::runtime::failure(denied.as_ref());
        assert_eq!((status_code, body), (403, refused), "both transports refuse alike");
        assert_eq!(fake.host().applies, 0);

        set_apply_update_grant(&agent, true);
        let (status_code, started) = runtime.call("suplex_apply_update", &key).await.unwrap();
        assert_eq!((status_code, started["outcome"].clone()), (202, json!("started")), "{started}");
        let (status_code, replay) = bridge.call("suplex_apply_update", &key).await.unwrap();
        assert_eq!((status_code, replay), (202, started));
        assert_eq!(fake.host().applies, 1);
    }
}
