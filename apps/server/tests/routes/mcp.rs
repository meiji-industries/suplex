#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::routes::external_agent_administration::tests::server;
    use serde_json::Value;

    #[test]
    fn the_canonical_host_and_origin_decide_request_authority() {
        let reachable = "https://suplex.example.test:4111";
        assert!(authority_allowed(
            reachable,
            Some("SUPLEX.example.test:4111"),
            None
        ));
        assert!(authority_allowed(
            reachable,
            Some("suplex.example.test:4111"),
            Some(reachable)
        ));
        assert!(!authority_allowed(reachable, Some("attacker.test"), None));
        assert!(!authority_allowed(
            reachable,
            Some("suplex.example.test:4111"),
            Some("https://attacker.test")
        ));
        assert!(!authority_allowed(reachable, None, None));
    }

    #[tokio::test]
    async fn mcp_method_not_allowed_probes_return_405_allow_post_and_log_expected_levels() {
        let logs = crate::platform::system_events::install_for_test();
        let before_lines = std::fs::read_to_string(logs.join("system.log"))
            .map(|raw| raw.lines().count())
            .unwrap_or(0);
        let server = server(None).await;

        let get_response = server
            .request(reqwest::Method::GET, "/mcp", &[], None)
            .await;
        assert_eq!(get_response.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(get_response.headers()[header::ALLOW], "POST");
        assert_eq!(
            get_response.json::<Value>().await.unwrap(),
            json!({"error": "method_not_allowed"})
        );

        let head_response = server
            .request(reqwest::Method::HEAD, "/mcp", &[], None)
            .await;
        assert_eq!(head_response.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(head_response.headers()[header::ALLOW], "POST");
        assert!(head_response.bytes().await.unwrap().is_empty());

        let delete_response = server
            .request(reqwest::Method::DELETE, "/mcp", &[], None)
            .await;
        assert_eq!(delete_response.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(delete_response.headers()[header::ALLOW], "POST");
        assert_eq!(
            delete_response.json::<Value>().await.unwrap(),
            json!({"error": "method_not_allowed"})
        );

        let post_unauth = server
            .request(reqwest::Method::POST, "/mcp", &[], Some(json!({})))
            .await;
        assert_eq!(post_unauth.status(), StatusCode::UNAUTHORIZED);

        let post_forbidden = server
            .request(
                reqwest::Method::POST,
                "/mcp",
                &[("origin", "https://attacker.test")],
                Some(json!({})),
            )
            .await;
        assert_eq!(post_forbidden.status(), StatusCode::FORBIDDEN);

        let raw = std::fs::read_to_string(logs.join("system.log")).unwrap();
        let records: Vec<Value> = raw
            .lines()
            .skip(before_lines)
            .filter_map(|line| serde_json::from_str(line).ok())
            .filter(|record: &Value| record["type"] == "http" && record["url"] == "/mcp")
            .collect();
        for (method, status, expected_level) in [
            ("GET", 405, 20),
            ("HEAD", 405, 20),
            ("DELETE", 405, 40),
            ("POST", 401, 40),
            ("POST", 403, 40),
        ] {
            let matching: Vec<_> = records
                .iter()
                .filter(|record| record["method"] == method && record["status"] == status)
                .collect();
            assert!(
                !matching.is_empty(),
                "expected http log for {method} /mcp {status}"
            );
            assert!(
                matching.iter().all(|record| record["level"] == expected_level),
                "{method} /mcp {status}: {matching:?}"
            );
        }
    }
}
