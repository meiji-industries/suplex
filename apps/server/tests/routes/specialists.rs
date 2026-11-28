#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use crate::http::routes::agent_api::tests::agent;

    fn stored(
        server: &crate::http::routes::external_agent_administration::tests::Server,
        task_id: &str,
    ) -> (Value, String, String) {
        server.state.with_database(|database| {
            database
                .connection()
                .query_row(
                    "SELECT t.configuration_json, json_extract(c.root_profile_json, '$.profileId'), json_extract(c.worker_profile_json, '$.profileId') FROM suplex_tasks t JOIN suplex_task_controls c ON c.task_id = t.id WHERE t.id = ?1",
                    [task_id],
                    |row| {
                        Ok((
                            serde_json::from_str(&row.get::<_, String>(0)?).unwrap(),
                            row.get(1)?,
                            row.get(2)?,
                        ))
                    },
                )
                .unwrap()
        })
    }

    #[tokio::test]
    async fn agents_attach_specialists_and_task_creation_routes_to_them() {
        let agent = agent().await;
        let server = &agent.server;
        let admin = Some(server.admin_cookie.as_str());
        let profile = |name: &str, specialist: Value| {
            json!({
                "name": name, "role": "worker", "avatarSeed": "0123456789abcdef0123456789abcdef",
                "provider": "claude-code", "model": "claude-opus-5-5", "reasoningLevel": "high",
                "serviceTier": "default", "specialistId": specialist,
            })
        };

        // An unknown definition is a 422 on create and on update.
        let (status, body) = server
            .send(reqwest::Method::POST, "/api/admin/profiles", admin, Some(profile("Writer", json!("missing"))))
            .await;
        assert_eq!((status, body["error"].as_str()), (422, Some("The selected specialist does not exist")));

        // Attach, clear, swap back, and duplicate.
        let (status, writer) = server
            .send(reqwest::Method::POST, "/api/admin/profiles", admin, Some(profile("Writer", json!("content"))))
            .await;
        assert_eq!(status, 201, "{writer}");
        assert_eq!(writer["specialistId"], "content");
        let writer_id = writer["id"].as_str().unwrap().to_owned();
        let path = format!("/api/admin/profiles/{writer_id}");
        let (status, body) = server
            .send(reqwest::Method::PATCH, &path, admin, Some(json!({"specialistId": "missing"})))
            .await;
        assert_eq!(status, 422, "{body}");
        let (_, cleared) = server
            .send(reqwest::Method::PATCH, &path, admin, Some(json!({"specialistId": null})))
            .await;
        assert_eq!(cleared["specialistId"], Value::Null);
        let (_, renamed) = server
            .send(reqwest::Method::PATCH, &path, admin, Some(json!({"name": "Writer 2"})))
            .await;
        assert_eq!(renamed["specialistId"], Value::Null, "an omitted field keeps the value");
        let (_, attached) = server
            .send(reqwest::Method::PATCH, &path, admin, Some(json!({"specialistId": "content"})))
            .await;
        assert_eq!(attached["specialistId"], "content");
        let (status, copy) = server
            .send(reqwest::Method::POST, &format!("{path}/duplicate"), admin, None)
            .await;
        assert_eq!((status, &copy["specialistId"]), (201, &json!("content")));
        let copy_id = copy["id"].as_str().unwrap().to_owned();
        let (_, archived) = server
            .send(reqwest::Method::PATCH, &format!("/api/admin/profiles/{copy_id}"), admin, Some(json!({"archived": true})))
            .await;
        assert!(archived["archivedAt"].is_string());

        // Both profile lists return the attachment.
        let (_, listed) = server.send(reqwest::Method::GET, "/api/profiles", admin, None).await;
        let listed = listed["profiles"].as_array().unwrap();
        assert!(listed.iter().any(|p| p["id"] == writer_id.as_str() && p["specialistId"] == "content"));
        assert!(listed.iter().any(|p| p["id"] == "profile_native_worker" && p["specialistId"].is_null()));
        let (status, agent_listed) = agent.call(reqwest::Method::GET, "/api/agent/profiles", None).await;
        assert_eq!(status, 200, "{agent_listed}");
        assert!(agent_listed["profiles"].as_array().unwrap().iter().any(|p| p["id"] == writer_id.as_str() && p["specialistId"] == "content"));

        // The listing names the agents and reports each trigger honestly.
        for (status, listing) in [
            server.send(reqwest::Method::GET, "/api/specialists", admin, None).await,
            agent.call(reqwest::Method::GET, "/api/agent/specialists", None).await,
        ] {
            assert_eq!(status, 200, "{listing}");
            let content = listing["specialists"].as_array().unwrap().iter().find(|s| s["definition"]["id"] == "content").unwrap().clone();
            let agents = content["agents"].as_array().unwrap();
            assert!(agents.iter().any(|a| a["profileId"] == writer_id.as_str() && a["archived"] == false));
            let triggers = content["triggers"].as_array().unwrap();
            assert!(triggers.iter().any(|t| t["kind"] == "label" && t["value"] == "seo:approved" && t["dispatch"] == "task_creation"));
            assert!(triggers.iter().any(|t| t["kind"] == "issue_comment" && t["dispatch"] == "declared"));
        }

        // Inspection: a label routes to the specialist and its agent; nothing else does.
        for (status, routed) in [
            server.send(reqwest::Method::GET, "/api/projects/project_api/specialist-routing?labels=bug,seo:approved", admin, None).await,
            agent.call(reqwest::Method::GET, "/api/agent/projects/project_api/specialist-routing?labels=bug,seo:approved", None).await,
        ] {
            assert_eq!(status, 200, "{routed}");
            assert_eq!(routed["specialist"]["id"], "content");
            assert_eq!(routed["specialist"]["matchedBy"], "label");
            assert_eq!(routed["worker"], json!({"profileId": writer_id, "source": "specialist"}));
            assert_eq!(routed["coordinator"], json!({"profileId": "profile_native_root", "source": "project_default"}));
        }
        let (_, none) = server.send(reqwest::Method::GET, "/api/projects/project_api/specialist-routing?taskType=fix", admin, None).await;
        assert_eq!(none["specialist"], Value::Null);
        assert_eq!(none["candidates"][0]["matched"], false);
        let (status, _) = server.send(reqwest::Method::GET, "/api/projects/project_api/specialist-routing?specialistId=missing", admin, None).await;
        assert_eq!(status, 422);
        let (status, _) = agent.call(reqwest::Method::GET, "/api/agent/projects/project_api_2/specialist-routing", None).await;
        assert_eq!(status, 404, "a project outside the grants is not found");

        // Task creation applies the same routing and captures the snapshot.
        let (status, task) = agent.call(reqwest::Method::POST, "/api/agent/tasks", Some(json!({
            "projectId": "project_api", "title": "Ship a post", "idempotencyKey": "specialist-label-1",
            "labels": ["seo:approved"],
        }))).await;
        assert_eq!(status, 201, "{task}");
        let (configuration, root, worker) = stored(server, task["id"].as_str().unwrap());
        assert_eq!(configuration["specialist"]["matchedBy"], "label");
        assert_eq!(&configuration["specialist"]["definition"], &serde_json::to_value(crate::specialists::find("content").unwrap()).unwrap());
        assert_eq!((root.as_str(), worker.as_str()), ("profile_native_root", writer_id.as_str()));
        let rows = server.state.with_database(|database| {
            crate::coordination::root_session_store::root_observation_rows(database, task["id"].as_str().unwrap()).unwrap()
        });
        let prompt = crate::coordination::root_prompts::initial_coordinator_prompt(&rows.control, &rows.context, &rows.dependencies);
        assert!(prompt.contains("Specialist: Content Specialist (content)"));
        assert!(prompt.contains("review the diff against the scope"));

        // An explicit specialist wins, even without an agent that carries it.
        let (status, task) = agent.call(reqwest::Method::POST, "/api/agent/tasks", Some(json!({
            "projectId": "project_api", "title": "Edit a post", "idempotencyKey": "specialist-explicit-1",
            "specialistId": "content", "workerProfileId": "profile_native_worker",
        }))).await;
        assert_eq!(status, 201, "{task}");
        let (configuration, _, worker) = stored(server, task["id"].as_str().unwrap());
        assert_eq!(configuration["specialist"]["matchedBy"], "explicit");
        assert_eq!(worker, "profile_native_worker", "a requested agent wins");
        let (status, body) = agent.call(reqwest::Method::POST, "/api/agent/tasks", Some(json!({
            "projectId": "project_api", "title": "Unknown", "idempotencyKey": "specialist-unknown-1",
            "specialistId": "missing",
        }))).await;
        assert_eq!(status, 422, "{body}");

        // A task without a match is unchanged: no snapshot and the project defaults.
        let general = agent.create("General task", "specialist-general-1").await;
        let (configuration, root, worker) = stored(server, general["id"].as_str().unwrap());
        assert!(configuration.get("specialist").is_none(), "{configuration}");
        assert_eq!((root.as_str(), worker.as_str()), ("profile_native_root", "profile_native_worker"));
    }
}
