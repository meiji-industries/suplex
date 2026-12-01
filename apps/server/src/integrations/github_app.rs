//! One opt-in repository backed by a customer-owned GitHub App installation.

use std::{fs, path::Path};

use chrono::{DateTime, Duration, Utc};
use jwt_simple::prelude::{Claims, Duration as JwtDuration, RS256KeyPair, RSAKeyPairLike};
use serde::{Deserialize, Serialize};

use super::github::{Access, AccessResult};

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct Settings {
    pub(super) app_id: u64,
    pub(super) installation_id: u64,
    pub(super) repository: String,
    #[serde(default)]
    pub(super) slug: Option<String>,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Token {
    pub(super) token: String,
    expires_at: DateTime<Utc>,
}

#[derive(Deserialize, Serialize)]
struct Cached {
    identity: String,
    grant: Token,
}

impl Settings {
    pub(super) fn read(directory: &Path) -> AccessResult<Option<Self>> {
        let Some(raw) = crate::shared::fs::read_optional(&directory.join("github-app.json"))?
        else {
            return Ok(None);
        };
        let mut settings: Self =
            serde_json::from_str(&raw).map_err(|_| "Invalid GitHub App configuration")?;
        settings.repository = super::github_delivery::normalize_repository(&settings.repository)?;
        if settings.app_id == 0 || settings.installation_id == 0 {
            return Err("GitHub App and installation IDs must be positive".into());
        }
        Ok(Some(settings))
    }

    pub(super) fn identity(&self) -> String {
        format!("github-app:{}:{}", self.app_id, self.installation_id)
    }

    pub(super) fn jwt(&self, pem: &str) -> AccessResult<String> {
        let key = RS256KeyPair::from_pem(pem).map_err(|_| "Invalid GitHub App RSA private key")?;
        let mut claims = Claims::create(JwtDuration::from_mins(8)).with_issuer(self.app_id);
        claims.issued_at = claims
            .issued_at
            .map(|time| time - JwtDuration::from_secs(60));
        key.sign(claims)
            .map_err(|_| "Could not sign GitHub App token".into())
    }

    async fn exchange(&self, directory: &Path, api: &str) -> AccessResult<Token> {
        let key = fs::read_to_string(directory.join("github-app.pem"))
            .map_err(|error| format!("Could not read GitHub App private key: {error}"))?;
        let (owner, repository) = self
            .repository
            .split_once('/')
            .ok_or("Invalid GitHub App repository")?;
        let client = client()?;
        let jwt = self.jwt(&key)?;
        let installation = client
            .get(format!("{api}/repos/{owner}/{repository}/installation"))
            .bearer_auth(&jwt)
            .header("User-Agent", "Suplex")
            .send()
            .await?;
        #[derive(Deserialize)]
        struct Installation {
            id: u64,
        }
        if installation.status() != reqwest::StatusCode::OK
            || installation.json::<Installation>().await?.id != self.installation_id
        {
            return Err("GitHub App is not installed on the configured repository".into());
        }
        self.token(&client, api, &jwt, Some(repository)).await
    }

    pub(super) async fn token(
        &self,
        client: &reqwest::Client,
        api: &str,
        jwt: &str,
        repository: Option<&str>,
    ) -> AccessResult<Token> {
        let body = repository.map_or_else(
            || serde_json::json!({}),
            |name| serde_json::json!({"repositories": [name]}),
        );
        let response = client
            .post(format!(
                "{api}/app/installations/{}/access_tokens",
                self.installation_id
            ))
            .bearer_auth(jwt)
            .json(&body)
            .send()
            .await?;
        if response.status() != reqwest::StatusCode::CREATED {
            return Err(format!(
                "GitHub App token request failed (HTTP {})",
                response.status()
            )
            .into());
        }
        let token: Token = response
            .json()
            .await
            .map_err(|_| "GitHub returned an invalid App token")?;
        if token.token.is_empty() || token.expires_at <= Utc::now() + Duration::minutes(2) {
            return Err("GitHub returned an unusable App token".into());
        }
        Ok(token)
    }

    pub(super) async fn access(&self, directory: &Path) -> AccessResult<Access> {
        let _lock = super::github::credential_lock(&directory.join("github-app.lock")).await?;
        let path = directory.join("github-app-token.json");
        self.cached(&path, async {
            self.exchange(directory, "https://api.github.com")
                .await
                .map(Some)
        })
        .await?
        .ok_or_else(|| "GitHub App is not installed on the configured repository".into())
    }

    pub(super) async fn cached(
        &self,
        path: &Path,
        exchange: impl Future<Output = AccessResult<Option<Token>>>,
    ) -> AccessResult<Option<Access>> {
        let identity = format!("{}:{}", self.identity(), self.repository);
        let cached = crate::shared::fs::read_optional(path)?
            .and_then(|raw| serde_json::from_str::<Cached>(&raw).ok())
            .filter(|cached| {
                cached.identity == identity
                    && !cached.grant.token.is_empty()
                    && cached.grant.expires_at > Utc::now() + Duration::minutes(2)
            });
        let cached = match cached {
            Some(cached) => cached,
            None => {
                let Some(grant) = exchange.await? else {
                    return Ok(None);
                };
                let cached = Cached { identity, grant };
                crate::shared::fs::write_private(path, &serde_json::to_vec(&cached)?)?;
                cached
            }
        };
        Access::for_app(
            cached.grant.token,
            self.identity(),
            self.slug.as_deref().map(|slug| format!("{slug}[bot]")),
        )
        .map(Some)
    }
}

pub(super) fn client() -> AccessResult<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(15))
        .user_agent("Suplex")
        .build()?)
}

#[cfg(test)]
mod tests {
    use axum::{
        Json, Router,
        http::StatusCode,
        routing::{get, post},
    };
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn app_checks_the_installation_and_requests_only_the_configured_repository() {
        let directory = std::env::temp_dir().join(format!("suplex-app-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&directory).unwrap();
        let key = RS256KeyPair::generate(2048).unwrap();
        crate::shared::fs::write_private(
            &directory.join("github-app.pem"),
            key.to_pem().unwrap().as_bytes(),
        )
        .unwrap();
        assert!(Settings::read(&directory).unwrap().is_none());
        fs::write(
            directory.join("github-app.json"),
            r#"{"appId":1,"installationId":2,"repository":"Owner/Repo"}"#,
        )
        .unwrap();
        let settings = Settings::read(&directory).unwrap().unwrap();
        let router = Router::new()
            .route("/repos/owner/repo/installation", get(|| async { Json(json!({"id": 2})) }))
            .route("/app/installations/2/access_tokens", post(|Json(body): Json<serde_json::Value>| async move {
                assert_eq!(body, json!({"repositories": ["repo"]}));
                (StatusCode::CREATED, Json(json!({"token": "fixture", "expires_at": Utc::now() + Duration::hours(1)})))
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        assert_eq!(
            settings.exchange(&directory, &api).await.unwrap().token,
            "fixture"
        );
        let wrong = Settings {
            installation_id: 3,
            ..settings
        };
        assert!(wrong.exchange(&directory, &api).await.is_err());
        server.abort();
        fs::remove_dir_all(directory).unwrap();
    }
}
