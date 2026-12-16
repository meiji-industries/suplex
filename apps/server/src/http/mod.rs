use std::borrow::Cow;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use axum::{
    Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use tokio_util::sync::CancellationToken;
use tower_http::compression::CompressionLayer;

use crate::identity::{oauth::OAuth, remote_access_repository};
use crate::integrations::{github_device::DeviceAuth, herdr::Herdr};
use crate::platform::{
    config::Installation,
    database::{DatabaseResult, SuplexDatabase},
    embedded,
};
use crate::profiles::provider_login::ProviderLogins;
use crate::projects::git::Github;
use crate::sync::CompanyFeed;
use crate::tasks::host::TaskHostHandle;
use crate::terminals::host::HostTerminals;

pub mod access;
pub mod agent_api_runtime;
pub(crate) mod agent_telemetry;
pub mod contracts;
pub mod error;
mod logging;
pub(crate) mod panics;
pub mod read_cache;
pub mod routes {
    pub mod access;
    pub mod account;
    pub mod admin_identity;
    pub mod admin_platform;
    pub mod agent_api;
    pub mod agent_pairing;
    pub mod analytics;
    pub mod auth;
    pub mod avatars;
    pub mod billing;
    pub mod companies;
    pub mod company_github_app;
    pub mod company_invitations;
    pub mod discovery;
    pub mod external_agent_administration;
    pub mod github_auth;
    pub mod github_triggers;
    pub mod health;
    pub mod local_endpoints;
    pub mod mcp;
    pub mod moves;
    pub mod oauth;
    pub mod pages;
    pub mod profiles;
    pub mod projects;
    pub mod provider_login;
    pub mod provider_usage;
    pub mod pwa;
    pub mod quick_shell;
    pub mod storage;
    pub mod sync;
    pub mod task_agents;
    pub mod task_artifacts;
    pub mod task_history;
    pub mod task_pane;
    pub mod task_reads;
    pub mod task_templates;
    pub mod task_timeline;
    pub mod task_worktree;
    pub mod tasks;
    pub mod today;
    pub mod update;
    pub mod web_push;
    pub mod workflows;
}
pub mod session;
pub mod validation;

#[derive(Clone)]
pub struct ProjectRoots {
    pub repositories: PathBuf,
    pub worktrees: PathBuf,
}

#[derive(Clone)]
pub struct AppState {
    database: Arc<Mutex<SuplexDatabase>>,
    pub session_config: session::SessionConfig,
    pub installation: Option<Installation>,
    pub project_roots: Option<ProjectRoots>,
    pub artifact_root: Option<PathBuf>,
    pub project_github: Github,
    pub task_host: Option<TaskHostHandle>,
    pub history_shutdown: CancellationToken,
    pub github_device: Arc<DeviceAuth>,
    pub herdr: Herdr,
    pub provider_logins: Arc<ProviderLogins>,
    pub host_terminals: Arc<HostTerminals>,
    pub company_feed: Arc<CompanyFeed>,
    pub read_cache: Arc<read_cache::ReadCache>,
    dev_assets_dir: Option<PathBuf>,
    /// Dynamic client registrations per source address in the last hour.
    pub oauth_registrations: OAuthRegistrations,
    pub billing: Option<crate::billing::BillingClient>,
    pub accounts: Option<crate::accounts::AccountClient>,
    /// The host update operations of the agent update routes.
    pub host_update: Arc<dyn crate::platform::agent_update::HostUpdate>,
}

pub type OAuthRegistrations =
    Arc<Mutex<std::collections::HashMap<String, Vec<std::time::Instant>>>>;

impl AppState {
    pub fn new(database: SuplexDatabase, session_config: session::SessionConfig) -> Self {
        let host_terminals = Arc::<HostTerminals>::default();
        let company_feed = Arc::new(CompanyFeed::new(
            database.connection().path().unwrap_or_default().into(),
            host_terminals.clone(),
        ));
        Self {
            database: Arc::new(Mutex::new(database)),
            session_config,
            installation: None,
            project_roots: None,
            artifact_root: None,
            project_github: Github::default(),
            task_host: None,
            history_shutdown: CancellationToken::new(),
            github_device: Arc::new(DeviceAuth::new().expect("GitHub device endpoints are valid")),
            herdr: Herdr::default(),
            provider_logins: Arc::new(ProviderLogins::new(host_terminals.clone())),
            host_terminals,
            company_feed,
            read_cache: Arc::new(read_cache::ReadCache::new()),
            dev_assets_dir: None,
            oauth_registrations: OAuthRegistrations::default(),
            billing: None,
            accounts: None,
            host_update: crate::platform::agent_update::native(),
        }
    }

    pub fn with_project_roots(mut self, repositories: PathBuf, worktrees: PathBuf) -> Self {
        self.project_roots = Some(ProjectRoots {
            repositories,
            worktrees,
        });
        self
    }

    pub fn with_installation(mut self, installation: Installation) -> Self {
        self.installation = Some(installation);
        self
    }

    pub fn with_artifact_root(mut self, root: PathBuf) -> Self {
        self.artifact_root = Some(root);
        self
    }

    pub fn with_task_host(mut self, task_host: TaskHostHandle) -> Self {
        self.task_host = Some(task_host);
        self
    }

    /// Shares one terminal registry with the task host, which closes the
    /// terminals of finished tasks.
    pub fn with_host_terminals(mut self, host_terminals: Arc<HostTerminals>) -> Self {
        self.provider_logins = Arc::new(ProviderLogins::new(host_terminals.clone()));
        self.company_feed = Arc::new(self.company_feed.with_terminals(host_terminals.clone()));
        self.host_terminals = host_terminals;
        self
    }

    pub fn with_billing(mut self, billing: crate::billing::BillingClient) -> Self {
        self.billing = Some(billing);
        self
    }

    pub fn with_accounts(mut self, accounts: crate::accounts::AccountClient) -> Self {
        self.accounts = Some(accounts);
        self
    }

    #[cfg(any(debug_assertions, test))]
    pub fn with_dev_assets_dir(mut self, directory: PathBuf) -> Self {
        self.dev_assets_dir = Some(directory);
        self
    }

    pub(crate) fn dev_assets_dir(&self) -> Option<&FsPath> {
        self.dev_assets_dir.as_deref()
    }

    /// The OAuth issuer and MCP resource that external clients use. The admin
    /// HTTPS address wins over the derived reachable address, so a reverse proxy
    /// in front of a loopback bind advertises its public origin.
    pub fn oauth(&self) -> DatabaseResult<OAuth> {
        let external = self
            .with_database(|database| remote_access_repository::external_https_origin(database))?;
        let origin = remote_access_repository::effective_https_origin(
            external.as_deref(),
            &self.session_config.reachable_address,
        );
        Ok(OAuth::new(
            origin
                .as_deref()
                .unwrap_or(&self.session_config.reachable_address),
        ))
    }

    fn run_with_database(&self, operation: &mut dyn FnMut(&mut SuplexDatabase)) {
        let mut database = self.database.lock().expect("Suplex database lock poisoned");
        database.defer_callbacks();
        let result = catch_unwind(AssertUnwindSafe(|| operation(&mut database)));
        let callbacks = database.take_deferred_callbacks();
        drop(database);
        for callback in callbacks {
            let _ = catch_unwind(AssertUnwindSafe(callback));
        }
        if let Err(payload) = result {
            resume_unwind(payload);
        }
    }

    pub fn with_database<T>(&self, operation: impl FnOnce(&mut SuplexDatabase) -> T) -> T {
        let mut operation = Some(operation);
        let mut output = None;
        self.run_with_database(&mut |database| {
            let operation = operation.take().expect("database operation runs once");
            output = Some(operation(database));
        });
        output.expect("database operation produced a result")
    }

    pub fn shutdown_history(&self) {
        self.history_shutdown.cancel();
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .merge(routes::access::router())
        .merge(routes::account::router())
        .merge(routes::company_invitations::router())
        .merge(routes::admin_identity::router())
        .merge(routes::agent_pairing::router())
        .merge(routes::external_agent_administration::router())
        .merge(routes::admin_platform::router())
        .merge(routes::analytics::router())
        .merge(routes::auth::router(&state))
        .merge(routes::avatars::router())
        .merge(routes::billing::router())
        .merge(routes::mcp::router())
        .merge(routes::oauth::router())
        .merge(routes::discovery::router())
        .merge(routes::agent_api::router())
        .merge(routes::companies::router())
        .merge(routes::github_auth::router())
        .merge(routes::company_github_app::router())
        .merge(routes::github_triggers::router())
        .merge(routes::health::router())
        .merge(routes::local_endpoints::router())
        .merge(routes::pages::router())
        .merge(routes::profiles::router())
        .merge(routes::projects::router())
        .merge(routes::provider_login::router())
        .merge(routes::provider_usage::router())
        .merge(routes::pwa::router())
        .merge(routes::task_agents::router())
        .merge(routes::task_artifacts::router())
        .merge(routes::task_reads::router())
        .merge(routes::task_timeline::router())
        .merge(routes::task_history::router())
        .merge(routes::task_pane::router())
        .merge(routes::task_worktree::router())
        .merge(routes::task_templates::router())
        .merge(routes::moves::router())
        .merge(routes::quick_shell::router())
        .merge(routes::storage::router())
        .merge(routes::sync::router())
        .merge(routes::tasks::router())
        .merge(routes::today::router())
        .merge(routes::web_push::router())
        .merge(routes::workflows::router())
        .merge(routes::update::router())
        .route("/auth", get(auth_page))
        .route(
            "/assets/{filename}",
            get(asset).layer(CompressionLayer::new()),
        )
        .method_not_allowed_fallback(not_found)
        .fallback(not_found)
        .layer(axum::middleware::from_fn(panics::contain))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            agent_telemetry::observe,
        ))
        .layer(axum::middleware::from_fn(access::cookie_refresh))
        .layer(axum::middleware::from_fn(logging::request))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            access::remote_access_boundary,
        ))
        .with_state(state)
}

async fn auth_page(
    axum::extract::State(state): axum::extract::State<AppState>,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    match state.with_database(|db| {
        session::session_user(
            db,
            &headers,
            Some(&state.session_config),
            chrono::Utc::now(),
        )
    }) {
        Ok(session) => {
            let ready = session.user.is_some()
                && (state.accounts.is_none()
                    || !session::is_local_recovery(&headers)
                    || state
                        .with_database(|db| crate::accounts::linked(db))
                        .ok()
                        .flatten()
                        .is_some());
            let response = if ready {
                axum::response::Redirect::to("/").into_response()
            } else {
                (
                    [
                        (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                        (header::CACHE_CONTROL, "no-store"),
                    ],
                    ui::auth_page(
                        state.dev_assets_dir(),
                        routes::update::current_build(state.installation.is_some()),
                    ),
                )
                    .into_response()
            };
            access::with_cookies(response, session.set_cookies)
        }
        Err(error) => error::ApiError::response(error),
    }
}

static EMBEDDED_JS_ENTRY: LazyLock<Option<&'static str>> =
    LazyLock::new(|| embedded::frontend_entry(".js"));
static EMBEDDED_CSS_ENTRY: LazyLock<Option<&'static str>> =
    LazyLock::new(|| embedded::frontend_entry(".css"));

fn dev_entry_name(directory: &FsPath, ext: &str) -> Option<String> {
    let mut matches: Vec<String> = std::fs::read_dir(directory)
        .ok()?
        .flatten()
        .filter(|entry| entry.path().is_file())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| embedded::is_frontend_entry(name, ext))
        .collect();
    matches.sort();
    matches.pop()
}

fn load_frontend_asset(
    dev_assets_dir: Option<&FsPath>,
    filename: &str,
) -> Option<Cow<'static, [u8]>> {
    dev_assets_dir
        .and_then(|directory| std::fs::read(directory.join(filename)).ok())
        .map(Cow::Owned)
        .or_else(|| embedded::frontend_asset(filename).map(Cow::Borrowed))
}

/// URL of the Vite-hashed `suplex-ui-<hash>.{js,css}` entry bundle when built,
/// falling back to the unhashed path only when no bundle is present (such as debug unit tests).
pub(crate) fn entry_asset_path(dev_assets_dir: Option<&FsPath>, ext: &str) -> String {
    let embedded_entry = match ext {
        ".js" => *EMBEDDED_JS_ENTRY,
        ".css" => *EMBEDDED_CSS_ENTRY,
        _ => None,
    };
    let name = dev_assets_dir
        .and_then(|directory| dev_entry_name(directory, ext))
        .or_else(|| embedded_entry.map(str::to_owned));
    match name {
        Some(filename) => format!("/assets/{filename}"),
        None => format!("/assets/suplex-ui{ext}"),
    }
}

async fn asset(
    State(state): State<AppState>,
    Path(filename): Path<String>,
    request_headers: HeaderMap,
) -> Response {
    if !filename
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        || filename.is_empty()
    {
        return (
            StatusCode::NOT_FOUND,
            [(header::CACHE_CONTROL, "no-store")],
            "Not found",
        )
            .into_response();
    }
    let Some(body) = load_frontend_asset(state.dev_assets_dir(), &filename) else {
        return (
            StatusCode::NOT_FOUND,
            [(header::CACHE_CONTROL, "no-store")],
            "Suplex UI asset is not built",
        )
            .into_response();
    };
    let content_type = if filename.ends_with(".js") {
        "text/javascript; charset=utf-8"
    } else if filename.ends_with(".woff2") {
        "font/woff2"
    } else if filename.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if filename.ends_with(".txt") {
        "text/plain; charset=utf-8"
    } else {
        "application/octet-stream"
    };
    // Every Vite-emitted JS, CSS, font, and media asset carries a content hash in its filename.
    // Only unhashed text notices (such as third-party-licenses.txt) change under one name.
    let cache_control = if filename.ends_with(".txt") {
        "no-store"
    } else {
        "public, max-age=31536000, immutable"
    };
    let hash = &crate::shared::hash::sha256_hex(&body)[..16];
    let etag = format!("\"{hash}\"");
    let headers = [
        (header::CONTENT_TYPE, content_type),
        (header::CACHE_CONTROL, cache_control),
        (header::ETAG, etag.as_str()),
    ];
    if request_headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.split(',').any(|tag| tag.trim() == etag))
    {
        return (StatusCode::NOT_MODIFIED, headers).into_response();
    }
    (headers, body).into_response()
}

async fn not_found(
    State(_state): State<AppState>,
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if let Some(location) = ui::development_source(
        std::env::var("SUPLEX_FRONTEND_DEV_URL").ok().as_deref(),
        host,
        uri.path_and_query()
            .map_or(uri.path(), |value| value.as_str()),
    ) {
        return axum::response::Redirect::temporary(&location).into_response();
    }
    if uri.path().starts_with("/api/") {
        (
            StatusCode::NOT_FOUND,
            axum::Json(serde_json::json!({ "error": "Not found" })),
        )
            .into_response()
    } else {
        (StatusCode::NOT_FOUND, "Not found").into_response()
    }
}

mod ui;

#[cfg(test)]
impl AppState {
    pub fn with_project_github(mut self, github: Github) -> Self {
        self.project_github = github;
        self
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    };

    use super::*;
    use crate::platform::database::OpenMode;
    use axum::body::to_bytes;

    #[tokio::test]
    async fn development_assets_refresh_without_restarting_the_server() {
        static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);
        let directory = std::env::temp_dir().join(format!(
            "suplex-assets-{}-{}",
            std::process::id(),
            NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let database =
            SuplexDatabase::open(&directory.join("test.sqlite"), OpenMode::Migrate).unwrap();
        let state = AppState::new(
            database,
            session::SessionConfig {
                port: 4113,
                reachable_address: "http://127.0.0.1:4113".to_owned(),
                tailscale_exposure: "off".to_owned(),
            },
        )
        .with_dev_assets_dir(directory.clone());
        let first_name = "suplex-ui-Ab12_cD3.js".to_owned();
        std::fs::write(directory.join(&first_name), b"first build").unwrap();
        let first = asset(
            State(state.clone()),
            Path(first_name.clone()),
            HeaderMap::new(),
        )
        .await;
        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(
            first.headers()[header::CACHE_CONTROL],
            "public, max-age=31536000, immutable"
        );
        let etag = first.headers()[header::ETAG].clone();
        assert_eq!(
            to_bytes(first.into_body(), 1024).await.unwrap(),
            "first build"
        );
        let mut revalidate = HeaderMap::new();
        revalidate.insert(header::IF_NONE_MATCH, etag);
        let unchanged = asset(State(state.clone()), Path(first_name.clone()), revalidate).await;
        assert_eq!(unchanged.status(), StatusCode::NOT_MODIFIED);

        // Rebuilding replaces the hashed entry file on disk; the old hash returns 404 (no-store).
        std::fs::remove_file(directory.join(&first_name)).unwrap();
        let second_name = "suplex-ui-Ef45-gH6.js".to_owned();
        std::fs::write(directory.join(&second_name), b"second build").unwrap();
        let stale = asset(State(state.clone()), Path(first_name), HeaderMap::new()).await;
        assert_eq!(stale.status(), StatusCode::NOT_FOUND);
        assert_eq!(stale.headers()[header::CACHE_CONTROL], "no-store");
        let second = asset(State(state.clone()), Path(second_name), HeaderMap::new()).await;
        assert_eq!(second.status(), StatusCode::OK);
        assert_eq!(
            second.headers()[header::CACHE_CONTROL],
            "public, max-age=31536000, immutable"
        );
        assert_eq!(
            to_bytes(second.into_body(), 1024).await.unwrap(),
            "second build"
        );

        std::fs::write(directory.join("third-party-licenses.txt"), b"licenses").unwrap();
        let notice = asset(
            State(state.clone()),
            Path("third-party-licenses.txt".to_owned()),
            HeaderMap::new(),
        )
        .await;
        assert_eq!(notice.status(), StatusCode::OK);
        assert_eq!(notice.headers()[header::CACHE_CONTROL], "no-store");
        std::fs::write(directory.join("cpp-D7oTDj03.js"), b"chunk").unwrap();
        let chunk = asset(
            State(state),
            Path("cpp-D7oTDj03.js".to_owned()),
            HeaderMap::new(),
        )
        .await;
        assert_eq!(
            chunk.headers()[header::CACHE_CONTROL],
            "public, max-age=31536000, immutable"
        );
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn committed_callback_can_reenter_shared_database() {
        static NEXT_DATABASE: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "suplex-http-{}-{}.sqlite",
            std::process::id(),
            NEXT_DATABASE.fetch_add(1, Ordering::Relaxed)
        ));
        let state = AppState {
            database: Arc::new(Mutex::new(
                SuplexDatabase::open(&path, OpenMode::Migrate).unwrap(),
            )),
            session_config: session::SessionConfig {
                port: 4113,
                reachable_address: "http://127.0.0.1:4113".to_owned(),
                tailscale_exposure: "off".to_owned(),
            },
            installation: None,
            project_roots: None,
            artifact_root: None,
            project_github: Github::default(),
            task_host: None,
            history_shutdown: CancellationToken::new(),
            github_device: Arc::new(DeviceAuth::new().unwrap()),
            herdr: Herdr::default(),
            provider_logins: Arc::default(),
            host_terminals: Arc::default(),
            company_feed: Arc::new(CompanyFeed::new(path.clone(), Arc::default())),
            read_cache: Arc::new(read_cache::ReadCache::new()),
            dev_assets_dir: None,
            oauth_registrations: OAuthRegistrations::default(),
            billing: None,
            accounts: None,
            host_update: crate::platform::agent_update::native(),
        };
        let observed = Arc::new(AtomicBool::new(false));
        let callback_state = state.clone();
        let callback_observed = observed.clone();
        state
            .with_database(|database| {
                database.transaction(false, |database| {
                    database.after_commit(move || {
                        if callback_state.database.try_lock().is_err() {
                            return;
                        }
                        let count: i64 = callback_state.with_database(|database| {
                            database
                                .connection()
                                .query_row("SELECT 1", [], |row| row.get(0))
                                .unwrap()
                        });
                        callback_observed.store(count == 1, Ordering::Relaxed);
                    });
                    Ok(())
                })
            })
            .unwrap();
        assert!(observed.load(Ordering::Relaxed));
        let events = Arc::new(Mutex::new(Vec::new()));
        let first = events.clone();
        state
            .with_database(|database| {
                database.transaction(false, |database| {
                    database.after_commit(move || first.lock().unwrap().push("first"));
                    Ok(())
                })
            })
            .unwrap();
        let second = events.clone();
        let later_error: crate::platform::database::DatabaseResult<()> =
            state.with_database(|database| {
                assert_eq!(&*events.lock().unwrap(), &["first"]);
                database.transaction(false, |database| {
                    database.after_commit(move || second.lock().unwrap().push("second"));
                    Ok(())
                })?;
                Err("later service step failed".into())
            });
        assert!(later_error.is_err());
        assert_eq!(&*events.lock().unwrap(), &["first", "second"]);
        let failure = catch_unwind(AssertUnwindSafe(|| {
            state.with_database(|database| {
                let _: crate::platform::database::DatabaseResult<()> =
                    database.transaction(false, |_| panic!("transaction failed"));
            });
        }));
        assert!(failure.is_err());
        let value: i64 = state.with_database(|database| {
            database
                .connection()
                .query_row("SELECT 1", [], |row| row.get(0))
                .unwrap()
        });
        assert_eq!(value, 1);
        drop(state);
        let _ = std::fs::remove_file(path);
    }
}
