#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use serde_json::json;

    use crate::{
        accounts::{
            hosted::{
                fakes::{
                    Fixture, INSTALLATION, ORIGIN, account_config, conversion, query,
                    signup_marker,
                },
                load_config,
            },
            wire::{random_token, token_shape, valid_account_id},
        },
        shared::hash::sha256_hex,
    };

    const MINUTE: i64 = 60 * 1000;

    #[tokio::test]
    async fn google_login_completes_the_attempt_once() {
        let f = Fixture::new().await;
        let (attempt, verifier) = f.attempt().await;
        assert_eq!(
            f.poll(&attempt, &verifier).await,
            (200, json!({"status": "pending"}))
        );

        let authorize = f.start(&attempt, "google").await;
        assert_eq!(authorize.path(), "/o/oauth2/v2/auth");
        assert_eq!(query(&authorize, "client_id").unwrap(), "google-client");
        assert_eq!(
            query(&authorize, "redirect_uri").unwrap(),
            format!("{ORIGIN}/auth/callback/google")
        );
        assert_eq!(query(&authorize, "scope").unwrap(), "openid email profile");
        assert_eq!(query(&authorize, "prompt").unwrap(), "select_account");
        let state = query(&authorize, "state").unwrap();
        assert!(token_shape(&state));

        let response = f
            .callback("google", &state, Some("theme=dark; suplex_visitor=visitor-12345"))
            .await;
        assert_eq!(response.status(), 303);
        let location = response.headers()["location"].to_str().unwrap().to_owned();
        assert!(location.starts_with("/auth/done?signup="), "{location}");
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert_eq!(response.headers()["referrer-policy"], "no-referrer");
        let exchange = &f.calls("/token")[0];
        assert_eq!(
            exchange.form,
            [
                ("code", "code-1"),
                ("client_id", "google-client"),
                ("client_secret", "google-secret"),
                ("redirect_uri", &format!("{ORIGIN}/auth/callback/google")),
                ("grant_type", "authorization_code"),
            ]
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
        );
        assert_eq!(
            f.calls("/v1/userinfo")[0].header("authorization"),
            Some("Bearer google-access")
        );

        // A reused state fails; so does a wrong verifier, which consumes nothing.
        let reused = f.callback("google", &state, None).await;
        assert_eq!(reused.status(), 400);
        assert!(reused.text().await.unwrap().contains("could not complete the login"));
        assert_eq!(
            f.poll(&attempt, &random_token().unwrap()).await.0,
            404
        );

        let (status, body) = f.poll(&attempt, &verifier).await;
        assert_eq!(status, 200);
        assert_eq!(body["status"], "complete");
        let token = body["token"].as_str().unwrap();
        assert!(token_shape(token));
        let id = body["account"]["id"].as_str().unwrap();
        assert!(valid_account_id(id));
        assert_eq!(body["account"]["email"], "ada@example.com");
        assert_eq!(body["account"]["name"], "Ada");
        assert_eq!(
            f.count(&format!(
                "SELECT COUNT(*) FROM account_tokens WHERE token_hash = '{}' AND installation_id = '{INSTALLATION}'",
                sha256_hex(token)
            )),
            1
        );
        assert_eq!(f.poll(&attempt, &verifier).await.0, 404);

        let events = f.events();
        assert_eq!(events.len(), 3);
        assert_eq!(
            (events[0].0.as_str(), events[0].1.as_str()),
            ("account_signed_up", id)
        );
        assert_eq!(
            events[0].2,
            json!({
                "$lib": "suplex-hosted",
                "provider": "google",
                "$groups": {"host": INSTALLATION},
                "$set": {"email": "ada@example.com"},
            })
        );
        assert_eq!(
            (events[1].0.as_str(), events[1].1.as_str()),
            ("$identify", id)
        );
        assert_eq!(events[1].2["$anon_distinct_id"], "visitor-12345");
        // The funnel step, queued with the account, before any done page renders.
        assert_eq!(
            (events[2].0.as_str(), events[2].1.as_str()),
            ("signup_complete", id)
        );
        assert_eq!(
            events[2].2,
            json!({
                "$lib": "suplex-hosted",
                "method": "google",
                "plan": "free",
                "$groups": {"host": INSTALLATION},
            })
        );
    }

    #[tokio::test]
    async fn a_signup_done_page_pushes_signup_complete_once() {
        let f = Fixture::new().await;
        let (attempt, _) = f.attempt().await;
        let response = f.sign_in(&attempt, "google", None).await;
        let location = response.headers()["location"].to_str().unwrap().to_owned();
        let marker = signup_marker(&location).unwrap();
        assert!(token_shape(&marker));
        // Only the marker's hash is kept.
        assert_eq!(
            f.count(&format!(
                "SELECT COUNT(*) FROM account_signup_conversions WHERE marker_hash = '{}'",
                sha256_hex(&marker)
            )),
            1
        );

        let html = f.get(&location, &[]).await.text().await.unwrap();
        let (event, hash) = conversion(&html).unwrap();
        assert_eq!(
            event,
            json!({"event": "signup_complete", "method": "google", "plan": "free"})
        );
        assert_eq!(hash, json!(sha256_hex("ada@example.com")));
        assert!(!html.contains("ada@example.com") && !html.contains("Ada"));
        // The push runs before the page script opens the app.
        let push = html.find("(function (event, emailHash)").unwrap();
        assert!(push < html.find("location.replace(\"suplex://auth/done\")").unwrap());
        assert!(html.contains("href=\"suplex://auth/done\""));

        // A reload, the same marker again, or a forged marker push nothing.
        let reload = f.get(&location, &[]).await.text().await.unwrap();
        assert_eq!(conversion(&reload), None);
        assert!(reload.contains("suplex://auth/done"));
        for forged in ["/auth/done?signup=forged", &format!("/auth/done?signup={}", "b".repeat(43))] {
            assert_eq!(conversion(&f.get(forged, &[]).await.text().await.unwrap()), None);
        }

        // A returning login has no marker and pushes nothing.
        let (attempt, _) = f.attempt().await;
        let response = f.sign_in(&attempt, "github", None).await;
        assert_eq!(response.headers()["location"], "/auth/done");
        assert_eq!(conversion(&f.get("/auth/done", &[]).await.text().await.unwrap()), None);

        // An expired marker pushes nothing, and the sweep removes it.
        let other = Fixture::new().await;
        let (attempt, _) = other.attempt().await;
        let response = other.sign_in(&attempt, "google", None).await;
        let location = response.headers()["location"].to_str().unwrap().to_owned();
        other.advance(61 * MINUTE);
        assert_eq!(conversion(&other.get(&location, &[]).await.text().await.unwrap()), None);
        other.advance(61 * MINUTE);
        other.accounts.sweep().unwrap();
        assert_eq!(other.count("SELECT COUNT(*) FROM account_signup_conversions"), 0);
    }

    /// `signup_complete` reaches PostHog from the server once per new
    /// account, whether or not a done page renders.
    #[tokio::test]
    async fn a_new_account_queues_one_posthog_signup_complete() {
        let signups = |f: &Fixture| {
            f.events()
                .into_iter()
                .filter(|event| event.0 == "signup_complete")
                .collect::<Vec<_>>()
        };
        let f = Fixture::new().await;
        let first = f.login("google").await;
        let id = first["account"]["id"].as_str().unwrap().to_owned();
        // Returning logins, through either provider, queue none.
        f.login("google").await;
        f.login("github").await;
        let queued = signups(&f);
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].1, id);
        assert_eq!(queued[0].2["method"], "google");
        assert_eq!(queued[0].2["$groups"]["host"], INSTALLATION);
        assert!(!queued[0].2.to_string().contains("ada@example.com"));
        // The done page still pushes its own dataLayer event.
        assert_eq!(
            f.count("SELECT COUNT(*) FROM account_signup_conversions"),
            1
        );

        // An email signup names its method.
        let email = Fixture::new().await;
        let (attempt, _) = email.attempt().await;
        let (status, _) = email
            .post("/v1/auth/email", &json!({"attemptId": attempt, "email": "bo@example.com"}))
            .await;
        assert_eq!(status, 204);
        let sent = email.calls("/emails")[0].json();
        let link = sent["template"]["variables"]["ACTION_URL"].as_str().unwrap();
        let token = link
            .strip_prefix(&format!("{ORIGIN}/auth/email/verify?token="))
            .unwrap();
        let verified = email.post_form("/auth/email/verify", &[("token", token)]).await;
        assert_eq!(verified.status(), 303);
        let queued = signups(&email);
        assert_eq!(queued.len(), 1, "{:?}", email.events());
        assert_eq!(queued[0].2["method"], "email");

        // A signup through the `/start` page starts its trial later, so the
        // plan is not known when the account is created.
        let site = Fixture::new().await;
        let html = site.get("/start?plan=pro", &[]).await.text().await.unwrap();
        let start = html.find("attempt=").unwrap() + "attempt=".len();
        let attempt: String = html[start..].chars().take_while(|c| *c != '&' && *c != '"').collect();
        assert_eq!(site.sign_in(&attempt, "google", None).await.status(), 303);
        let queued = signups(&site);
        assert_eq!(queued.len(), 1);
        assert!(queued[0].2.get("plan").is_none(), "{}", queued[0].2);
        assert_eq!(queued[0].2["$groups"]["host"], "suplex.sh");

        // Delivery sends it once.
        f.answer("POST /batch/", 200, "{}");
        f.accounts.hosted.run_processor_pass().await.unwrap();
        let body: serde_json::Value =
            serde_json::from_slice(&f.calls("/batch/")[0].body).unwrap();
        let sent = body["batch"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["event"] == "signup_complete")
            .collect::<Vec<_>>();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["distinct_id"], id.as_str());
        assert!(uuid::Uuid::parse_str(sent[0]["uuid"].as_str().unwrap()).is_ok());
    }

    /// A telemetry enqueue failure never stops a login.
    #[tokio::test]
    async fn a_login_completes_when_the_outbox_cannot_take_events() {
        let f = Fixture::new().await;
        f.accounts
            .hosted
            .query(|db| db.execute_batch("DROP TABLE billing_telemetry_events"))
            .unwrap();
        let body = f.login("google").await;
        assert_eq!(body["status"], "complete");
        assert_eq!(f.count("SELECT COUNT(*) FROM accounts"), 1);
    }

    #[tokio::test]
    async fn a_web_signup_pushes_before_the_tab_closes() {
        let f = Fixture::new().await;
        let (attempt, _) = f.attempt_for(crate::accounts::wire::LoginClient::Web).await;
        let response = f.sign_in(&attempt, "google", None).await;
        let location = response.headers()["location"].to_str().unwrap().to_owned();
        assert!(location.starts_with("/auth/done?client=web&signup="), "{location}");
        let html = f.get(&location, &[]).await.text().await.unwrap();
        let push = html.find("(function (event, emailHash)").unwrap();
        assert!(push < html.find("window.close()").unwrap());
        assert_eq!(conversion(&html).unwrap().0["event"], "signup_complete");
    }

    #[tokio::test]
    async fn github_login_reuses_the_account_with_the_primary_verified_email() {
        let f = Fixture::new().await;
        let first = f.login("google").await;
        let second = f.login("github").await;
        assert_eq!(second["account"]["id"], first["account"]["id"]);
        assert_eq!(second["account"]["email"], "ada@example.com");
        assert_eq!(f.count("SELECT COUNT(*) FROM accounts"), 1);
        let events = f.events();
        assert_eq!(events[2].0, "account_logged_in");
        assert_eq!(events[2].2["provider"], "github");

        let exchange = &f.calls("/login/oauth/access_token")[0];
        assert_eq!(exchange.header("accept"), Some("application/json"));
        let user = &f.calls("/user")[0];
        assert_eq!(user.header("user-agent"), Some("suplex-hosted"));
        assert_eq!(user.header("x-github-api-version"), Some("2022-11-28"));

        // Without a primary verified address, any verified address counts.
        f.answer(
            "GET /user/emails",
            200,
            json!([
                {"email": "primary@example.com", "primary": true, "verified": false},
                {"email": "verified@example.com", "primary": false, "verified": true}
            ]),
        );
        assert_eq!(
            f.login("github").await["account"]["email"],
            "verified@example.com"
        );

        f.answer(
            "GET /user/emails",
            200,
            json!([{"email": "primary@example.com", "primary": true, "verified": false}]),
        );
        let (attempt, verifier) = f.attempt().await;
        let refused = f.sign_in(&attempt, "github", None).await;
        assert_eq!(refused.status(), 403);
        assert!(refused.text().await.unwrap().contains("verified email address"));
        assert_eq!(
            f.poll(&attempt, &verifier).await,
            (200, json!({"status": "pending"}))
        );
    }

    #[tokio::test]
    async fn unverified_or_failing_providers_do_not_complete_the_attempt() {
        let f = Fixture::new().await;
        f.answer(
            "GET /v1/userinfo",
            200,
            json!({"email": "ada@example.com", "email_verified": false}),
        );
        let (attempt, _) = f.attempt().await;
        assert_eq!(f.sign_in(&attempt, "google", None).await.status(), 403);

        f.answer("POST /token", 500, "secret provider body");
        let failed = f.sign_in(&attempt, "google", None).await;
        assert_eq!(failed.status(), 502);
        assert!(!failed.text().await.unwrap().contains("secret"));

        assert_eq!(f.callback("google", &random_token().unwrap(), None).await.status(), 400);
        assert_eq!(f.callback("saml", "state", None).await.status(), 400);
        let email = f
            .get(&format!("/auth/start?attempt={attempt}&provider=email"), &[])
            .await;
        assert_eq!(email.status(), 400);
        assert_eq!(f.count("SELECT COUNT(*) FROM accounts"), 0);
    }

    #[tokio::test]
    async fn attempts_expire_after_fifteen_minutes_and_are_swept() {
        let f = Fixture::new().await;
        let (attempt, verifier) = f.attempt().await;
        f.advance(15 * MINUTE);
        assert_eq!(f.poll(&attempt, &verifier).await.0, 404);
        let start = f
            .get(&format!("/auth/start?attempt={attempt}&provider=google"), &[])
            .await;
        assert_eq!(start.status(), 400);
        f.accounts.sweep().unwrap();
        assert_eq!(f.count("SELECT COUNT(*) FROM account_attempts"), 1);
        f.advance(60 * MINUTE);
        f.accounts.sweep().unwrap();
        assert_eq!(f.count("SELECT COUNT(*) FROM account_attempts"), 0);
    }

    #[tokio::test]
    async fn magic_link_get_shows_a_form_and_post_consumes_it_once() {
        let f = Fixture::new().await;
        let (attempt, verifier) = f.attempt().await;
        let (status, _) = f
            .post(
                "/v1/auth/email",
                &json!({"attemptId": attempt, "email": " Ada@Example.com "}),
            )
            .await;
        assert_eq!(status, 204);
        let sent = f.calls("/emails")[0].json();
        assert_eq!(sent["to"], json!(["ada@example.com"]));
        assert_eq!(sent["subject"], "Sign in to Suplex");
        assert_eq!(sent["from"], "Suplex <login@suplex.test>");
        assert_eq!(
            f.calls("/emails")[0].header("authorization"),
            Some("Bearer re_test")
        );
        assert_eq!(sent["template"]["id"], "suplex-base");
        let link = sent["template"]["variables"]["ACTION_URL"].as_str().unwrap();
        let token = link
            .strip_prefix(&format!("{ORIGIN}/auth/email/verify?token="))
            .unwrap();
        assert!(token_shape(token));

        // A GET (a mail scanner) does not consume the link.
        let form = f.get(&format!("/auth/email/verify?token={token}"), &[]).await;
        assert_eq!(form.status(), 200);
        assert_eq!(form.headers()["cache-control"], "no-store");
        let html = form.text().await.unwrap();
        assert!(html.contains(&format!("value=\"{token}\"")));
        assert!(html.contains("/start/background.png"));
        assert!(html.contains("class=\"button primary\""));
        assert_eq!(
            f.poll(&attempt, &verifier).await,
            (200, json!({"status": "pending"}))
        );
        let bad = f.get("/auth/email/verify?token=<script>bad()", &[]).await;
        assert_eq!(bad.status(), 400);
        // The page has its own scripts (Google Tag Manager); the token is not one of them.
        assert!(!bad.text().await.unwrap().contains("<script>bad"));

        let verified = f.post_form("/auth/email/verify", &[("token", token)]).await;
        assert_eq!(verified.status(), 303);
        let location = verified.headers()["location"].to_str().unwrap().to_owned();
        assert!(signup_marker(&location).is_some(), "{location}");
        let done = f.get(&location, &[]).await.text().await.unwrap();
        assert_eq!(
            conversion(&done).unwrap().0,
            json!({"event": "signup_complete", "method": "email", "plan": "free"})
        );
        let again = f.post_form("/auth/email/verify", &[("token", token)]).await;
        assert_eq!(again.status(), 400);

        let (status, body) = f.poll(&attempt, &verifier).await;
        assert_eq!(status, 200);
        assert_eq!(body["account"]["email"], "ada@example.com");
        assert_eq!(f.events()[0].2["provider"], "email");
    }

    #[tokio::test]
    async fn magic_links_are_limited_per_address_and_need_resend() {
        let f = Fixture::new().await;
        let (attempt, _) = f.attempt().await;
        let body = json!({"attemptId": attempt, "email": "ada@example.com"});
        for _ in 0..5 {
            assert_eq!(f.post("/v1/auth/email", &body).await.0, 204);
        }
        assert_eq!(
            f.post("/v1/auth/email", &body).await,
            (
                429,
                json!({"error": "Too many sign-in emails for this address", "code": "rate_limited"})
            )
        );
        f.advance(61 * MINUTE);
        let (attempt, _) = f.attempt().await;
        let body = json!({"attemptId": attempt, "email": "ada@example.com"});
        f.answer("POST /emails", 500, "{}");
        let (status, error) = f.post("/v1/auth/email", &body).await;
        assert_eq!((status, &error["code"]), (503, &json!("email_unavailable")));
        assert_eq!(
            f.count(&format!(
                "SELECT COUNT(*) FROM account_magic_links WHERE attempt_id = '{attempt}'"
            )),
            0
        );
        assert_eq!(
            f.post(
                "/v1/auth/email",
                &json!({"attemptId": attempt, "email": "not-an-email"})
            )
            .await
            .0,
            400
        );
    }

    #[tokio::test]
    async fn logout_forgets_the_token_and_is_idempotent() {
        let f = Fixture::new().await;
        let token = f.login("google").await["token"].as_str().unwrap().to_owned();
        assert_eq!(f.count("SELECT COUNT(*) FROM account_tokens"), 1);
        assert_eq!(f.logout(Some(&token)).await, 204);
        assert_eq!(f.count("SELECT COUNT(*) FROM account_tokens"), 0);
        assert_eq!(f.logout(Some(&token)).await, 204);
        assert_eq!(f.logout(None).await, 204);
    }

    #[tokio::test]
    async fn without_account_config_auth_answers_503_and_the_rest_still_works() {
        let f = Fixture::with(None).await;
        let unavailable = json!({"error": "Suplex accounts are not available", "code": "account_unavailable"});
        assert_eq!(
            f.post(
                "/v1/auth/attempts",
                &json!({"challenge": "x", "installationId": INSTALLATION})
            )
            .await,
            (503, unavailable.clone())
        );
        assert_eq!(f.logout(None).await, 503);
        let start = f.get("/auth/start?attempt=a&provider=google", &[]).await;
        assert_eq!(start.status(), 503);
        assert_eq!(start.headers()["referrer-policy"], "no-referrer");
        let done = f.get("/auth/done", &[]).await;
        assert_eq!(done.status(), 200);
        assert_eq!(done.headers()["cache-control"], "no-store");
        assert_eq!(done.headers()["referrer-policy"], "no-referrer");
        let html = done.text().await.unwrap();
        assert!(html.contains("suplex://auth/done"));
        assert!(html.contains("/start/background.png"));
        assert_eq!(f.get("/health", &[]).await.status(), 200);
    }

    #[tokio::test]
    async fn auth_bodies_over_64_kib_are_refused() {
        let f = Fixture::new().await;
        let (status, _) = f
            .post(
                "/v1/auth/attempts",
                &json!({"padding": "x".repeat(64 * 1024)}),
            )
            .await;
        assert_eq!(status, 413);
    }

    #[tokio::test]
    async fn the_review_address_logs_in_without_an_email() {
        let mut config = account_config();
        config.review_email = Some("review-k3y@suplex.test".into());
        let f = Fixture::with(Some(config)).await;
        let (attempt, verifier) = f.attempt().await;
        let body = json!({"attemptId": attempt, "email": " Review-K3Y@suplex.test "});
        assert_eq!(f.post("/v1/auth/email", &body).await.0, 204);
        assert!(f.calls("/emails").is_empty());
        let (status, body) = f.poll(&attempt, &verifier).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["account"]["email"], "review-k3y@suplex.test");
        // Every other address still gets an email.
        let (other, _) = f.attempt().await;
        let body = json!({"attemptId": other, "email": "review-k3y@suplex.tes"});
        assert_eq!(f.post("/v1/auth/email", &body).await.0, 204);
        assert_eq!(f.calls("/emails").len(), 1);
    }

    #[test]
    fn configuration_requires_all_or_none_of_the_account_group() {
        let full = HashMap::from([
            ("ACCOUNT_GOOGLE_CLIENT_ID", "a"),
            ("ACCOUNT_GOOGLE_CLIENT_SECRET", "b"),
            ("ACCOUNT_GITHUB_CLIENT_ID", "c"),
            ("ACCOUNT_GITHUB_CLIENT_SECRET", "d"),
            ("RESEND_API_KEY", "e"),
            ("ACCOUNT_EMAIL_FROM", "f"),
            ("ACCOUNT_REVIEW_EMAIL", " Review-1@Suplex.test "),
        ]);
        let load = |skip: &[&str]| {
            load_config(&|name| {
                (!skip.contains(&name))
                    .then(|| full.get(name).map(|value| (*value).to_owned()))
                    .flatten()
            })
        };
        assert_eq!(load(&[]).unwrap().unwrap().email_from, "f");
        assert_eq!(load(&[]).unwrap().unwrap().review_email.as_deref(), Some("review-1@suplex.test"));
        assert_eq!(load(&["ACCOUNT_REVIEW_EMAIL"]).unwrap().unwrap().review_email, None);
        assert_eq!(load(&[]).unwrap().unwrap().resend_webhook_secret, None);
        let with_secret = |secret: &str| {
            load_config(&|name| match name {
                "RESEND_WEBHOOK_SECRET" => Some(secret.to_owned()),
                _ => full.get(name).map(|value| (*value).to_owned()),
            })
        };
        assert_eq!(
            with_secret("whsec_a2V5").unwrap().unwrap().resend_webhook_secret.as_deref(),
            Some("whsec_a2V5")
        );
        assert!(with_secret("a2V5").is_err());
        assert!(with_secret("whsec_not base64").is_err());
        let without = load(&[
            "ACCOUNT_GOOGLE_CLIENT_ID",
            "ACCOUNT_GOOGLE_CLIENT_SECRET",
            "ACCOUNT_GITHUB_CLIENT_ID",
            "ACCOUNT_GITHUB_CLIENT_SECRET",
            "RESEND_API_KEY",
            "ACCOUNT_EMAIL_FROM",
        ])
        .unwrap();
        assert!(without.is_none());
        assert!(
            load(&["RESEND_API_KEY"])
                .unwrap_err()
                .starts_with("Set all or none of ACCOUNT_GOOGLE_CLIENT_ID")
        );
    }

    /// The private host's client against this service: the two halves agree.
    #[tokio::test]
    async fn the_host_client_links_through_the_real_service() {
        use crate::accounts::{AccountClient, LoginPoll, wire::{AuthProvider, LoginClient}};

        let f = Fixture::new().await;
        let client = AccountClient::new(f.url.parse().unwrap(), INSTALLATION.to_owned());
        let (attempt, url) = client.start_login(AuthProvider::Google, None, LoginClient::Web).await.unwrap();
        let url = url::Url::parse(&url.unwrap()).unwrap();
        assert_eq!(url.path(), "/auth/start");
        assert_eq!(client.poll_login(&attempt).await.unwrap(), LoginPoll::Pending);
        let state = query(&f.start(&attempt, "google").await, "state").unwrap();
        // A login that started in a web browser does not open the desktop app.
        let finished = f.callback("google", &state, None).await;
        assert_eq!(finished.status(), 303);
        let location = finished.headers()["location"].to_str().unwrap();
        assert!(location.starts_with("/auth/done?client=web&signup="), "{location}");
        let LoginPoll::Complete { token, account } = client.poll_login(&attempt).await.unwrap()
        else {
            panic!("the attempt did not complete");
        };
        assert!(token_shape(&token) && valid_account_id(&account.id));
        assert_eq!(client.poll_login(&attempt).await.unwrap(), LoginPoll::Expired);

        let (email_attempt, url) = client
            .start_login(AuthProvider::Email, Some("ada@example.com"), LoginClient::Desktop)
            .await
            .unwrap();
        assert!(url.is_none());
        assert_eq!(client.poll_login(&email_attempt).await.unwrap(), LoginPoll::Pending);

        client.logout(&token).await;
        assert_eq!(f.logout(Some(&token)).await, 204);
    }

    #[test]
    fn apply_schema_adds_the_client_column_to_an_older_database() {
        use crate::accounts::hosted::{attribution::Attribution, store};
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch("PRAGMA foreign_keys = ON; CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT NOT NULL UNIQUE, name TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL); CREATE TABLE account_attempts (id TEXT PRIMARY KEY, challenge TEXT NOT NULL, installation_id TEXT NOT NULL, provider TEXT, provider_state TEXT UNIQUE, account_id TEXT, created_at TEXT NOT NULL, expires_at TEXT NOT NULL); INSERT INTO accounts VALUES ('user_1', 'ada@example.com', NULL, '1', '1'); INSERT INTO account_attempts (id, challenge, installation_id, created_at, expires_at) VALUES ('old', 'c', 'i', '1', '3')").unwrap();
        store::apply_schema(&db).unwrap();
        store::apply_schema(&db).unwrap();
        store::insert_attempt(&db, "a", "c", "i", crate::accounts::wire::LoginClient::Web, "1", "3").unwrap();
        assert_eq!(store::find_attempt(&db, "a", "2").unwrap().unwrap().client, crate::accounts::wire::LoginClient::Web);
        // An attempt from before the upgrade has no attribution.
        let old = store::find_attempt(&db, "old", "2").unwrap().unwrap();
        assert_eq!(old.client, crate::accounts::wire::LoginClient::Desktop);
        assert!(old.attribution.is_empty());
        let attribution = Attribution::decode("utm_source=ads&gclid=g-1");
        store::set_attempt_attribution(&db, "old", &attribution, "2").unwrap();
        assert_eq!(store::find_attempt(&db, "old", "2").unwrap().unwrap().attribution, attribution);
        // An account from before the upgrade has no attribution, and can get one once.
        assert_eq!(store::find_account_attribution(&db, "user_1").unwrap(), None);
        store::insert_account_attribution(&db, "user_1", &attribution, "2").unwrap();
        store::insert_account_attribution(&db, "user_1", &Attribution::decode("utm_source=other"), "3").unwrap();
        assert_eq!(store::find_account_attribution(&db, "user_1").unwrap(), Some(attribution));
        // A value written outside Suplex is checked again when read.
        db.execute("UPDATE account_attribution SET utm_medium = 'bad<value>', fbclid = 'f b'", []).unwrap();
        assert_eq!(store::find_account_attribution(&db, "user_1").unwrap().unwrap().encode(), "utm_source=ads&gclid=g-1");
        // Deleting the account deletes its attribution.
        db.execute("DELETE FROM accounts WHERE id = 'user_1'", []).unwrap();
        assert_eq!(db.query_row("SELECT COUNT(*) FROM account_attribution", [], |row| row.get::<_, i64>(0)).unwrap(), 0);
    }

    /// The OAuth callback stores the cookie's click IDs and UTM values on a
    /// new account. A later login keeps them as they are; PostHog gets no click ID.
    #[tokio::test]
    async fn an_oauth_signup_keeps_consented_click_ids_on_the_account() {
        let f = Fixture::new().await;
        let entry = f
            .get(
                "/start?utm_source=ads&utm_medium=cpc&gclid=Cj0K-test_1&gbraid=gb.1&wbraid=wb~1&msclkid=ms-1&fbclid=fb_1&consent=granted",
                &[],
            )
            .await;
        let cookie = entry
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|value| value.to_str().ok())
            .find(|value| value.starts_with("suplex_attribution="))
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let kept = "utm_source=ads&utm_medium=cpc&gclid=Cj0K-test_1&gbraid=gb.1&wbraid=wb%7E1&msclkid=ms-1&fbclid=fb_1";
        assert_eq!(cookie, format!("suplex_attribution={kept}"));
        let (attempt, _) = f.attempt().await;
        assert_eq!(f.sign_in(&attempt, "google", Some(&cookie)).await.status(), 303);
        assert_eq!(f.account_attribution("ada@example.com").as_deref(), Some(kept));
        let events = f.events();
        assert_eq!(events[0].0, "account_signed_up");
        assert_eq!(events[0].2["utm_source"], "ads");
        assert!(!events[0].2.to_string().contains("Cj0K"), "{}", events[0].2);

        // A login with another campaign does not change the account.
        let (attempt, _) = f.attempt().await;
        let other = "suplex_attribution=utm_source=other&gclid=other-1";
        assert_eq!(f.sign_in(&attempt, "github", Some(other)).await.status(), 303);
        assert_eq!(f.events()[2].0, "account_logged_in");
        assert_eq!(f.account_attribution("ada@example.com").as_deref(), Some(kept));
        assert_eq!(f.count("SELECT COUNT(*) FROM account_attribution"), 1);
    }

    /// A signup request with `Sec-GPC: 1` keeps the UTM values but no click ID.
    #[tokio::test]
    async fn a_signup_with_a_privacy_signal_keeps_no_click_id() {
        let f = Fixture::new().await;
        let (attempt, _) = f.attempt().await;
        let authorize = f.start(&attempt, "google").await;
        let state = crate::accounts::hosted::fakes::query(&authorize, "state").unwrap();
        let response = f
            .get(
                &format!("/auth/callback/google?code=code-1&state={state}"),
                &[
                    ("cookie", "suplex_attribution=utm_source=ads&gclid=g-1"),
                    ("sec-gpc", "1"),
                ],
            )
            .await;
        assert_eq!(response.status(), 303);
        assert_eq!(
            f.account_attribution("ada@example.com").as_deref(),
            Some("utm_source=ads")
        );
    }

    /// The first campaign visit is kept for the signup; the outbox sends it with the processor pass.
    #[tokio::test]
    async fn a_signup_carries_first_touch_attribution_and_the_processor_sends_it() {
        let f = Fixture::new().await;
        let entry = f
            .get(
                "/start?utm_source=newsletter&utm_medium=email&utm_campaign=launch&utm_term=ai%20agents&gclid=click-1",
                &[("referer", "https://News.Example.com/post/42?reader=ada@example.com")],
            )
            .await;
        assert_eq!(entry.status(), 200);
        let cookie = entry
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|value| value.to_str().ok())
            .find(|value| value.starts_with("suplex_attribution="))
            .expect("the first visit keeps its attribution")
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        // A later visit with other parameters keeps the first touch.
        let later = f
            .get("/start?utm_source=other", &[("cookie", cookie.as_str())])
            .await;
        assert!(
            later
                .headers()
                .get_all("set-cookie")
                .iter()
                .all(|value| !value.to_str().unwrap().starts_with("suplex_attribution="))
        );
        let (attempt, _) = f.attempt().await;
        assert_eq!(f.sign_in(&attempt, "google", Some(&cookie)).await.status(), 303);
        let (attempt, _) = f.attempt().await;
        assert_eq!(f.sign_in(&attempt, "google", Some(&cookie)).await.status(), 303);
        let events = f.events();
        assert_eq!(
            events.iter().map(|event| event.0.as_str()).collect::<Vec<_>>(),
            ["account_signed_up", "signup_complete", "account_logged_in"]
        );
        assert_eq!(
            events[0].2,
            json!({
                "$lib": "suplex-hosted",
                "provider": "google",
                "$groups": {"host": INSTALLATION},
                "$set": {"email": "ada@example.com"},
                "utm_source": "newsletter",
                "utm_medium": "email",
                "utm_campaign": "launch",
                "utm_term": "ai agents",
                "referring_domain": "news.example.com",
            })
        );
        // `signup_complete` carries the same campaign; a returning login none.
        assert_eq!(
            events[1].2,
            json!({
                "$lib": "suplex-hosted",
                "method": "google",
                "plan": "free",
                "$groups": {"host": INSTALLATION},
                "utm_source": "newsletter",
                "utm_medium": "email",
                "utm_campaign": "launch",
                "utm_term": "ai agents",
                "referring_domain": "news.example.com",
            })
        );
        assert!(events[2].2.get("utm_source").is_none());
        // Without `consent=granted` the click ID was not kept.
        assert_eq!(
            f.account_attribution("ada@example.com").as_deref(),
            Some("utm_source=newsletter&utm_medium=email&utm_campaign=launch&utm_term=ai+agents&referring_domain=news.example.com")
        );

        // The processor pass delivers the outbox to PostHog once.
        f.answer("POST /batch/", 200, "{}");
        f.accounts.hosted.run_processor_pass().await.unwrap();
        let batches = f.calls("/batch/");
        assert_eq!(batches.len(), 1);
        let body: serde_json::Value = serde_json::from_slice(&batches[0].body).unwrap();
        assert_eq!(body["api_key"], "phc_test");
        let sent = body["batch"].as_array().unwrap();
        let signed_up = sent
            .iter()
            .find(|event| event["event"] == "account_signed_up")
            .unwrap();
        assert_eq!(signed_up["properties"]["utm_source"], "newsletter");
        assert_eq!(signed_up["properties"]["$groups"]["host"], INSTALLATION);
        assert!(sent.iter().any(|event| event["event"] == "account_logged_in"));
        assert!(sent.iter().any(|event| event["event"] == "signup_complete"));
        assert_eq!(
            f.count("SELECT COUNT(*) FROM billing_telemetry_events WHERE sent_at IS NULL"),
            0
        );
        f.accounts.hosted.run_processor_pass().await.unwrap();
        assert_eq!(f.calls("/batch/").len(), 1);
    }
}
