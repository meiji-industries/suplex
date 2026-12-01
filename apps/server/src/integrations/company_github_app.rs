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
    github_delivery::normalize_repository,
};
use crate::shared::fs::{read_optional, write_private};

const API: &str = "https://api.github.com";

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

#[derive(Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct CompanyGithubAppStatus {
    pub organization: Option<String>,
    pub install_url: Option<String>,
    pub manage_url: Option<String>,
}

#[derive(Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct CompanyGithubAppManifest {
    pub action: String,
    pub manifest: String,
}

pub struct CompanyApp(PathBuf);

impl CompanyApp {
    pub fn open(company: &str) -> AccessResult<Option<Self>> {
        if company.is_empty()
            || !company
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err("Invalid company ID".into());
        }
        Ok(
            credentials_directory()
                .map(|root| Self(root.join("company-github-apps").join(company))),
        )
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
        let manage_url = connection.as_ref().map(|c| {
            format!(
                "https://github.com/organizations/{}/settings/installations/{}",
                c.organization, c.installation_id
            )
        });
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

    pub async fn start(
        &self,
        company: &str,
        user: String,
        organization: &str,
        origin: &str,
    ) -> AccessResult<CompanyGithubAppManifest> {
        if !valid_slug(organization) {
            return Err("Enter a GitHub organization login".into());
        }
        let _lock = credential_lock(&self.0.join("setup.lock")).await?;
        if self.read::<Connection>("connection.json")?.is_some() {
            return Err("Remove the existing GitHub App connection first".into());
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
        )?;
        Ok(CompanyGithubAppManifest {
            action: format!("https://github.com/organizations/{organization}/settings/apps/new?state={state}"),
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

    pub async fn register(&self, user: &str, state: Uuid, code: &str) -> AccessResult<String> {
        self.register_at(user, state, code, API).await
    }

    async fn register_at(
        &self,
        user: &str,
        state: Uuid,
        code: &str,
        api: &str,
    ) -> AccessResult<String> {
        let _lock = credential_lock(&self.0.join("setup.lock")).await?;
        let mut setup = self
            .pending(user)?
            .filter(|s| s.state == state)
            .ok_or("GitHub App setup expired")?;
        if let Some(app) = &setup.app {
            return Ok(install_url(&app.slug));
        }
        if code.is_empty()
            || code.len() > 256
            || !code
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err("Invalid GitHub registration code".into());
        }
        let response = client()?
            .post(format!("{api}/app-manifests/{code}/conversions"))
            .send()
            .await?
            .error_for_status()?;
        let app: App = response.json().await?;
        if app.id == 0 || !valid_slug(&app.slug) {
            return Err("GitHub returned invalid App credentials".into());
        }
        let url = install_url(&app.slug);
        setup.app = Some(app);
        setup.expires_at = Utc::now() + Duration::days(7);
        self.save("setup.json", &setup)?;
        Ok(url)
    }

    pub async fn connect(&self, user: &str, state: Option<Uuid>) -> AccessResult<()> {
        self.connect_at(user, state, API).await
    }

    async fn connect_at(&self, user: &str, state: Option<Uuid>, api: &str) -> AccessResult<()> {
        let _lock = credential_lock(&self.0.join("setup.lock")).await?;
        let setup = self
            .pending(user)?
            .filter(|setup| state.is_none_or(|state| setup.state == state))
            .ok_or("GitHub App setup expired")?;
        let app = setup.app.ok_or("GitHub App registration is incomplete")?;
        let mut settings = Settings {
            app_id: app.id,
            installation_id: 0,
            repository: String::new(),
        };
        let jwt = settings.jwt(&app.pem)?;
        let client = client()?;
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
        let installation: Installation = client
            .get(format!("{api}/orgs/{}/installation", setup.organization))
            .bearer_auth(&jwt)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        if installation.id == 0
            || installation.app_id != app.id
            || installation.target_type != "Organization"
            || !installation
                .account
                .login
                .eq_ignore_ascii_case(&setup.organization)
        {
            return Err("GitHub App installation belongs to a different organization".into());
        }
        let installation_id = installation.id;
        settings.installation_id = installation_id;
        let token = settings.token(&client, api, &jwt, None).await?;
        #[derive(Deserialize)]
        struct Repositories {
            total_count: u64,
        }
        let repositories: Repositories = client
            .get(format!("{api}/installation/repositories?per_page=1"))
            .bearer_auth(&token.token)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        if repositories.total_count == 0 {
            return Err("Select at least one repository in GitHub".into());
        }
        client
            .get(format!("{api}/rate_limit"))
            .bearer_auth(&token.token)
            .send()
            .await?
            .error_for_status()?;
        self.save(
            "connection.json",
            &Connection {
                organization: setup.organization,
                app,
                installation_id,
            },
        )?;
        Self::remove(&self.0.join("setup.json"))?;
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
        Self::remove(&self.0.join("setup.json"))?;
        Self::remove(&self.0.join("connection.json"))?;
        match fs::remove_dir_all(self.0.join("tokens")) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        http::StatusCode,
        routing::{get, post},
    };
    use jwt_simple::prelude::RS256KeyPair;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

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
        let installed = Arc::new(AtomicBool::new(false));
        let installed_fixture = installed.clone();
        let router = Router::new()
            .route(
                "/app-manifests/fixture/conversions",
                post(
                    move || async move { Json(json!({"id": 10, "slug": "test-app", "pem": pem})) },
                ),
            )
            .route("/orgs/example-org/installation", get(move || async move {
                let login = if installed_fixture.load(Ordering::Relaxed) { "Example-Org" } else { "Other-Org" };
                Json(json!({"id":20,"app_id":10,"target_type":"Organization","account":{"login":login}}))
            }))
            .route(
                "/installation/repositories",
                get(|| async { Json(json!({"total_count": 1})) }),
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
        assert!(
            company
                .connect_at("admin", Some(setup.state), &api)
                .await
                .is_err()
        );
        assert!(
            company
                .access_at("example-org/selected", &api)
                .await
                .unwrap()
                .is_none()
        );
        installed.store(true, Ordering::Relaxed);
        company
            .connect_at("admin", Some(setup.state), &api)
            .await
            .unwrap();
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
        company.disconnect().await.unwrap();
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
