//! Company-owned GitHub Apps. Private keys and cached grants stay on this host.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use super::{
    github::{Access, AccessResult, credential_lock, credentials_directory},
    github_app::{Settings, client},
    github_delivery::{
        invalidate_actions_write_denials, invalidate_actions_write_denials_for_app,
        normalize_repository,
    },
};
use crate::shared::fs::{read_optional, write_private};

const API: &str = "https://api.github.com";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupError {
    BadRequest(&'static str),
    Conflict(&'static str),
    Unavailable(&'static str),
}

impl std::fmt::Display for SetupError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadRequest(message) | Self::Conflict(message) | Self::Unavailable(message) => {
                formatter.write_str(message)
            }
        }
    }
}

impl std::error::Error for SetupError {}

#[derive(Serialize, Deserialize)]
struct App {
    id: u64,
    slug: String,
    pem: String,
}

#[derive(Serialize, Deserialize)]
struct Setup {
    state: Uuid,
    user: String,
    organization: String,
    expires_at: DateTime<Utc>,
    app: Option<App>,
}

#[derive(Serialize, Deserialize)]
struct Connection {
    organization: String,
    app: App,
    installation_id: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompanyGithubAppReference {
    pub organization: String,
    pub manage_url: String,
}

#[derive(Debug, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct CompanyGithubAppStatus {
    pub organization: Option<String>,
    pub install_url: Option<String>,
    pub manage_url: Option<String>,
}

#[derive(Debug, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct CompanyGithubAppManifest {
    pub action: String,
    pub manifest: String,
}

fn unavailable<E>(message: &'static str) -> impl FnOnce(E) -> SetupError {
    move |_| SetupError::Unavailable(message)
}

pub struct CompanyApp(PathBuf);

impl CompanyApp {
    pub fn open(company: &str) -> AccessResult<Option<Self>> {
        let Some(root) = credentials_directory() else {
            return Ok(None);
        };
        Self::open_in(root, company).map(Some)
    }

    pub(crate) fn open_in(root: &Path, company: &str) -> AccessResult<Self> {
        if company.is_empty()
            || !company
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err("Invalid company ID".into());
        }
        Ok(Self(root.join("company-github-apps").join(company)))
    }

    fn read<T: serde::de::DeserializeOwned>(&self, name: &str) -> AccessResult<Option<T>> {
        read_optional(&self.0.join(name))?
            .map(|raw| {
                serde_json::from_str(&raw)
                    .map_err(|_| "Invalid company GitHub App credentials".into())
            })
            .transpose()
    }

    fn save(&self, name: &str, value: &impl Serialize) -> AccessResult<()> {
        Ok(write_private(
            &self.0.join(name),
            &serde_json::to_vec(value)?,
        )?)
    }

    fn remove(path: &Path) -> io::Result<()> {
        match fs::remove_file(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    fn pending(&self, user: &str) -> AccessResult<Option<Setup>> {
        Ok(self
            .read::<Setup>("setup.json")?
            .filter(|setup| setup.user == user && setup.expires_at > Utc::now()))
    }

    pub fn status(&self, user: &str) -> AccessResult<CompanyGithubAppStatus> {
        let connection = self.read::<Connection>("connection.json")?;
        let manage_url = connection
            .as_ref()
            .map(|c| manage_url(&c.organization, c.installation_id));
        let organization = connection.map(|c| c.organization);
        let install_url = self
            .pending(user)?
            .and_then(|setup| setup.app.map(|app| install_url(&app.slug)));
        Ok(CompanyGithubAppStatus {
            organization,
            install_url,
            manage_url,
        })
    }

    pub fn connected_reference(&self) -> AccessResult<Option<CompanyGithubAppReference>> {
        Ok(self
            .read::<Connection>("connection.json")?
            .map(|connection| CompanyGithubAppReference {
                manage_url: manage_url(&connection.organization, connection.installation_id),
                organization: connection.organization,
            }))
    }

    pub async fn start(
        &self,
        company: &str,
        user: String,
        organization: &str,
        origin: &str,
    ) -> Result<CompanyGithubAppManifest, SetupError> {
        const ERROR: &str =
            "Suplex could not start GitHub App setup. Return to company settings and retry.";
        if !valid_slug(organization) {
            return Err(SetupError::BadRequest("Enter a GitHub organization login"));
        }
        let _lock = credential_lock(&self.0.join("setup.lock"))
            .await
            .map_err(unavailable(ERROR))?;
        if self
            .read::<Connection>("connection.json")
            .map_err(unavailable(ERROR))?
            .is_some()
        {
            return Err(SetupError::Conflict(
                "Delete the existing GitHub App connection first.",
            ));
        }
        let state = Uuid::new_v4();
        let callback = format!("{origin}/api/companies/{company}/github-app");
        let organization = organization.to_ascii_lowercase();
        self.save(
            "setup.json",
            &Setup {
                state,
                user,
                organization: organization.clone(),
                expires_at: Utc::now() + Duration::hours(1),
                app: None,
            },
        )
        .map_err(unavailable(ERROR))?;
        Ok(CompanyGithubAppManifest {
            action: format!(
                "https://github.com/organizations/{organization}/settings/apps/new?state={state}"
            ),
            manifest: json!({
                "name": format!("Suplex {}", &state.simple().to_string()[..8]),
                "url": origin,
                "redirect_url": format!("{callback}/register"),
                "setup_url": format!("{callback}/install/{state}"),
                "public": false,
                "hook_attributes": {"url": origin, "active": false},
                "default_permissions": {"contents": "write", "pull_requests": "write", "actions": "read", "checks": "read", "issues": "write", "workflows": "write"}
            }).to_string(),
        })
    }

    pub async fn register(
        &self,
        user: &str,
        state: Uuid,
        code: &str,
    ) -> Result<String, SetupError> {
        self.register_at(user, state, code, API).await
    }

    pub(crate) async fn register_at(
        &self,
        user: &str,
        state: Uuid,
        code: &str,
        api: &str,
    ) -> Result<String, SetupError> {
        const ERROR: &str =
            "Suplex could not complete GitHub App setup. Return to company settings and retry.";
        let _lock = credential_lock(&self.0.join("setup.lock"))
            .await
            .map_err(unavailable(ERROR))?;
        let mut setup = self
            .pending(user)
            .map_err(unavailable(ERROR))?
            .filter(|s| s.state == state)
            .ok_or(SetupError::Conflict(
                "GitHub App setup expired. Start the setup again.",
            ))?;
        if let Some(app) = &setup.app {
            return Ok(install_url(&app.slug));
        }
        if code.is_empty()
            || code.len() > 256
            || !code
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(SetupError::BadRequest("Invalid GitHub registration code"));
        }
        let response = client()
            .map_err(unavailable(ERROR))?
            .post(format!("{api}/app-manifests/{code}/conversions"))
            .send()
            .await
            .map_err(unavailable(ERROR))?
            .error_for_status()
            .map_err(unavailable(ERROR))?;
        let app: App = response.json().await.map_err(unavailable(ERROR))?;
        if app.id == 0 || !valid_slug(&app.slug) {
            return Err(SetupError::Unavailable(
                "GitHub returned invalid App credentials.",
            ));
        }
        let url = install_url(&app.slug);
        setup.app = Some(app);
        setup.expires_at = Utc::now() + Duration::days(7);
        self.save("setup.json", &setup)
            .map_err(unavailable(ERROR))?;
        Ok(url)
    }

    pub async fn connect(&self, user: &str, state: Option<Uuid>) -> Result<(), SetupError> {
        self.connect_at(user, state, API).await
    }

    pub(crate) async fn connect_at(
        &self,
        user: &str,
        state: Option<Uuid>,
        api: &str,
    ) -> Result<(), SetupError> {
        const ERROR: &str = "GitHub could not verify the App. Try again.";
        let _lock = credential_lock(&self.0.join("setup.lock"))
            .await
            .map_err(unavailable(ERROR))?;
        let setup = self
            .pending(user)
            .map_err(unavailable(ERROR))?
            .filter(|setup| state.is_none_or(|state| setup.state == state))
            .ok_or(SetupError::Conflict(
                "GitHub App setup expired. Start the setup again.",
            ))?;
        let app = setup.app.ok_or(SetupError::Conflict(
            "GitHub App registration is incomplete. Start the setup again.",
        ))?;
        let mut settings = Settings {
            app_id: app.id,
            installation_id: 0,
            repository: String::new(),
            slug: Some(app.slug.clone()),
        };
        let jwt = settings.jwt(&app.pem).map_err(unavailable(ERROR))?;
        let client = client().map_err(unavailable(ERROR))?;
        #[derive(Deserialize)]
        struct Installation {
            id: u64,
            app_id: u64,
            target_type: String,
            account: Account,
        }
        #[derive(Deserialize)]
        struct Account {
            login: String,
        }
        // Look up the installation GitHub associates with this private App and its intended org.
        let installation_response = client
            .get(format!("{api}/orgs/{}/installation", setup.organization))
            .bearer_auth(&jwt)
            .send()
            .await
            .map_err(unavailable(ERROR))?;
        if installation_response.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(SetupError::Conflict(
                "Install the App in GitHub, then check the connection again.",
            ));
        }
        let installation: Installation = installation_response
            .error_for_status()
            .map_err(unavailable(ERROR))?
            .json()
            .await
            .map_err(unavailable(ERROR))?;
        if installation.id == 0
            || installation.app_id != app.id
            || installation.target_type != "Organization"
            || !installation
                .account
                .login
                .eq_ignore_ascii_case(&setup.organization)
        {
            return Err(SetupError::Conflict(
                "Install the App on the configured GitHub organization.",
            ));
        }
        let installation_id = installation.id;
        settings.installation_id = installation_id;
        let token = settings
            .token(&client, api, &jwt, None)
            .await
            .map_err(unavailable(ERROR))?;
        #[derive(Deserialize)]
        struct Repositories {
            total_count: u64,
        }
        let repositories: Repositories = client
            .get(format!("{api}/installation/repositories?per_page=1"))
            .bearer_auth(&token.token)
            .send()
            .await
            .map_err(unavailable(ERROR))?
            .error_for_status()
            .map_err(unavailable(ERROR))?
            .json()
            .await
            .map_err(unavailable(ERROR))?;
        if repositories.total_count == 0 {
            return Err(SetupError::Conflict(
                "Select at least one repository in GitHub, then check the connection again.",
            ));
        }
        client
            .get(format!("{api}/rate_limit"))
            .bearer_auth(&token.token)
            .send()
            .await
            .map_err(unavailable(ERROR))?
            .error_for_status()
            .map_err(unavailable(ERROR))?;
        let organization = setup.organization;
        let app_identity = settings.identity();
        self.save(
            "connection.json",
            &Connection {
                organization: organization.clone(),
                app,
                installation_id,
            },
        )
        .map_err(unavailable(ERROR))?;
        Self::remove(&self.0.join("setup.json")).map_err(unavailable(ERROR))?;
        invalidate_actions_write_denials_for_app(&app_identity, &organization);
        Ok(())
    }

    pub async fn cancel(&self, user: &str) -> AccessResult<()> {
        let _lock = credential_lock(&self.0.join("setup.lock")).await?;
        if self.pending(user)?.is_some() {
            Self::remove(&self.0.join("setup.json"))?;
        }
        Ok(())
    }

    pub async fn disconnect(&self) -> AccessResult<()> {
        let _lock = credential_lock(&self.0.join("setup.lock")).await?;
        let previous = self.read::<Connection>("connection.json");
        Self::remove(&self.0.join("setup.json"))?;
        Self::remove(&self.0.join("connection.json"))?;
        match fs::remove_dir_all(self.0.join("tokens")) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
        match previous {
            Ok(Some(connection)) => {
                let identity = format!(
                    "github-app:{}:{}",
                    connection.app.id, connection.installation_id
                );
                invalidate_actions_write_denials_for_app(&identity, &connection.organization);
            }
            Ok(None) => {}
            Err(_) => invalidate_actions_write_denials(),
        }
        Ok(())
    }

    pub async fn access(&self, repository: &str) -> AccessResult<Option<Access>> {
        self.access_at(repository, API).await
    }

    async fn access_at(&self, repository: &str, api: &str) -> AccessResult<Option<Access>> {
        let Some(connection) = self.read::<Connection>("connection.json")? else {
            return Ok(None);
        };
        let repository = normalize_repository(repository)?;
        let (owner, name) = repository.split_once('/').ok_or("Invalid repository")?;
        if matches!(name, "." | "..") || !connection.organization.eq_ignore_ascii_case(owner) {
            return Ok(None);
        }
        let cache = self.0.join("tokens");
        let _lock = credential_lock(&cache.join(format!("{name}.lock"))).await?;
        let settings = Settings {
            app_id: connection.app.id,
            installation_id: connection.installation_id,
            repository: repository.clone(),
            slug: Some(connection.app.slug.clone()),
        };
        settings
            .cached(&cache.join(format!("{name}.json")), async {
                let client = client()?;
                let jwt = settings.jwt(&connection.app.pem)?;
                let response = client
                    .get(format!("{api}/repos/{repository}/installation"))
                    .bearer_auth(&jwt)
                    .send()
                    .await?;
                if response.status() == reqwest::StatusCode::NOT_FOUND {
                    return Ok(None);
                }
                #[derive(Deserialize)]
                struct Installation {
                    id: u64,
                }
                if response
                    .error_for_status()?
                    .json::<Installation>()
                    .await?
                    .id
                    != settings.installation_id
                {
                    return Ok(None);
                }
                settings
                    .token(&client, api, &jwt, Some(name))
                    .await
                    .map(Some)
            })
            .await
    }
}

pub fn valid_slug(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 100
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn install_url(slug: &str) -> String {
    format!("https://github.com/apps/{slug}/installations/new")
}

fn manage_url(organization: &str, installation_id: u64) -> String {
    format!(
        "https://github.com/organizations/{organization}/settings/installations/{installation_id}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        http::StatusCode,
        routing::{get, post},
    };
    use jwt_simple::prelude::RS256KeyPair;
    use std::sync::{Arc, atomic::Ordering};

    #[tokio::test]
    async fn setup_verifies_installation_before_activating_only_its_company() {
        let root = std::env::temp_dir().join(format!("suplex-app-{}", Uuid::new_v4()));
        let company = CompanyApp(root.join("company_a"));
        let other_company = CompanyApp(root.join("company_b"));
        let manifest = company
            .start(
                "company_a",
                "admin".into(),
                "Example-Org",
                "https://suplex.example",
            )
            .await
            .unwrap();
        let setup = company.pending("admin").unwrap().unwrap();
        assert!(manifest.action.contains(&format!(
            "example-org/settings/apps/new?state={}",
            setup.state
        )));
        assert!(
            manifest
                .manifest
                .contains(&format!("/company_a/github-app/install/{}", setup.state))
        );
        let pem = RS256KeyPair::generate(2048).unwrap().to_pem().unwrap();
        let state_flag = Arc::new(std::sync::atomic::AtomicU8::new(0));
        let installation_state = state_flag.clone();
        let repos_state = state_flag.clone();
        let router = Router::new()
            .route(
                "/app-manifests/fixture/conversions",
                post(
                    move || async move { Json(json!({"id": 10, "slug": "test-app", "pem": pem})) },
                ),
            )
            .route("/orgs/example-org/installation", get(move || async move {
                match installation_state.load(Ordering::Relaxed) {
                    0 => (StatusCode::NOT_FOUND, Json(json!({"message": "Not Found"}))),
                    1 => (StatusCode::OK, Json(json!({"id":20,"app_id":10,"target_type":"Organization","account":{"login":"Other-Org"}}))),
                    _ => (StatusCode::OK, Json(json!({"id":20,"app_id":10,"target_type":"Organization","account":{"login":"Example-Org"}}))),
                }
            }))
            .route(
                "/installation/repositories",
                get(move || async move {
                    let count = if repos_state.load(Ordering::Relaxed) == 2 { 0 } else { 1 };
                    Json(json!({"total_count": count}))
                }),
            )
            .route(
                "/rate_limit",
                get(|| async { Json(json!({"rate": {"limit": 5000}})) }),
            )
            .route(
                "/repos/example-org/selected/installation",
                get(|| async { Json(json!({"id":20})) }),
            )
            .route(
                "/app/installations/20/access_tokens",
                post(|Json(body): Json<serde_json::Value>| async move {
                    let token = if body == json!({}) {
                        "verification"
                    } else {
                        assert_eq!(body, json!({"repositories":["selected"]}));
                        "repository-token"
                    };
                    (
                        StatusCode::CREATED,
                        Json(json!({"token":token,"expires_at":Utc::now() + Duration::hours(1)})),
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        assert!(
            company
                .register_at("another-admin", setup.state, "fixture", &api)
                .await
                .is_err()
        );
        assert!(
            company
                .register_at("admin", Uuid::new_v4(), "fixture", &api)
                .await
                .is_err()
        );
        assert_eq!(
            company
                .register_at("admin", setup.state, "fixture", &api)
                .await
                .unwrap(),
            "https://github.com/apps/test-app/installations/new"
        );
        assert!(
            company
                .status("another-admin")
                .unwrap()
                .install_url
                .is_none()
        );
        assert_eq!(
            company
                .connect_at("admin", Some(setup.state), &api)
                .await
                .unwrap_err(),
            SetupError::Conflict("Install the App in GitHub, then check the connection again.")
        );
        state_flag.store(1, Ordering::Relaxed);
        assert_eq!(
            company
                .connect_at("admin", Some(setup.state), &api)
                .await
                .unwrap_err(),
            SetupError::Conflict("Install the App on the configured GitHub organization.")
        );
        state_flag.store(2, Ordering::Relaxed);
        assert_eq!(
            company
                .connect_at("admin", Some(setup.state), &api)
                .await
                .unwrap_err(),
            SetupError::Conflict(
                "Select at least one repository in GitHub, then check the connection again."
            )
        );
        assert!(
            company
                .access_at("example-org/selected", &api)
                .await
                .unwrap()
                .is_none()
        );
        assert!(company.connected_reference().unwrap().is_none());
        state_flag.store(3, Ordering::Relaxed);
        // Seed a cached actions:write denial for this organization; connecting the App invalidates it.
        crate::integrations::github_delivery::tests::record_actions_write_denial_for_test(
            "github-app:10:20",
            "example-org/selected",
        );
        assert!(
            crate::integrations::github_delivery::has_cached_actions_write_denial_for_repository(
                "example-org/selected"
            )
        );
        company
            .connect_at("admin", Some(setup.state), &api)
            .await
            .unwrap();
        assert!(
            !crate::integrations::github_delivery::has_cached_actions_write_denial_for_repository(
                "example-org/selected"
            )
        );
        assert_eq!(
            company.connected_reference().unwrap(),
            Some(CompanyGithubAppReference {
                organization: "example-org".into(),
                manage_url:
                    "https://github.com/organizations/example-org/settings/installations/20".into(),
            })
        );
        assert_eq!(
            company
                .start(
                    "company_a",
                    "admin".into(),
                    "Example-Org",
                    "https://suplex.example",
                )
                .await
                .unwrap_err(),
            SetupError::Conflict("Delete the existing GitHub App connection first.")
        );
        assert_eq!(
            company
                .access_at("example-org/selected", &api)
                .await
                .unwrap()
                .unwrap()
                .bot_login(),
            Some("test-app[bot]")
        );
        assert_eq!(
            company.status("admin").unwrap().organization.as_deref(),
            Some("example-org")
        );
        assert!(company.status("admin").unwrap().install_url.is_none());
        assert_eq!(
            company
                .access_at("Example-Org/Selected", &api)
                .await
                .unwrap()
                .unwrap()
                .token(),
            Some("repository-token")
        );
        for (target, repository) in [
            (&company, "example-org/not-selected"),
            (&company, "other-org/selected"),
            (&other_company, "example-org/selected"),
        ] {
            assert!(target.access_at(repository, &api).await.unwrap().is_none());
        }
        server.abort();
        assert!(
            company
                .access_at("example-org/selected", &api)
                .await
                .unwrap()
                .is_some()
        );
        crate::integrations::github_delivery::tests::record_actions_write_denial_for_test(
            "github-app:10:20",
            "example-org/selected",
        );
        assert!(
            crate::integrations::github_delivery::has_cached_actions_write_denial_for_repository(
                "example-org/selected"
            )
        );
        company.disconnect().await.unwrap();
        assert!(
            !crate::integrations::github_delivery::has_cached_actions_write_denial_for_repository(
                "example-org/selected"
            )
        );
        assert!(company.connected_reference().unwrap().is_none());
        assert!(
            company
                .access_at("example-org/selected", &api)
                .await
                .unwrap()
                .is_none()
        );
        fs::remove_dir_all(&root).unwrap();
    }
}
