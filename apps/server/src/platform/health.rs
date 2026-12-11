//! Live host health probes.
use crate::{
    http::AppState,
    integrations::github,
    platform::{
        backup,
        database::{DatabaseHealth, SchemaState},
        environment_settings::{self, js_number},
    },
    shared::time::now_millis_rfc3339,
};
use crate::{
    http::contracts::typed::storage::{
        StorageAlert, StorageAlertReason, StorageAlertSeverity, StorageHealthStatus,
    },
    identity::auth::AuthUser,
    platform::database::SuplexDatabase,
    profiles::agent_profiles,
    projects::{ProjectError, service as projects},
    shared::PublicFailure,
};
use chrono::Utc;
use serde_json::{Value, json};
use std::{
    ffi::{CString, OsStr},
    fs::OpenOptions,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    sync::LazyLock,
};
const MINIMUM_ARTIFACT_FREE_BYTES: u64 = 100 * 1024 * 1024;

/// The path and (device, inode) of the program this process started from.
/// `serve` forces it at start, before an update can replace the file.
pub static STARTED_EXECUTABLE: LazyLock<Option<(PathBuf, (u64, u64))>> = LazyLock::new(|| {
    let path = std::env::current_exe().ok()?;
    let identity = file_identity(&path)?;
    Some((path, identity))
});

fn file_identity(path: &Path) -> Option<(u64, u64)> {
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.dev(), metadata.ino()))
}

/// Linux names an unlinked running program `<path> (deleted)`. Other systems
/// show a replaced or removed program only as a changed or missing inode.
fn executable_replaced(
    link: &str,
    started: Option<(u64, u64)>,
    current: Option<(u64, u64)>,
) -> bool {
    link.ends_with(" (deleted)") || started.is_some_and(|started| current != Some(started))
}

fn executable_check() -> Value {
    let link = std::env::current_exe()
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    let started = STARTED_EXECUTABLE.as_ref();
    let current = started.and_then(|(path, _)| file_identity(path));
    let replaced = executable_replaced(&link, started.map(|(_, identity)| *identity), current);
    let version = env!("CARGO_PKG_VERSION");
    check(
        "executable",
        "Suplex program",
        if replaced { "warning" } else { "healthy" },
        &if replaced {
            format!(
                "The Suplex program on disk changed, but the host still runs the previous program, version {version}. Agents cannot start Suplex tools. Restart Suplex."
            )
        } else {
            "The host runs the Suplex program that is on disk".to_owned()
        },
        json!({"version":version,"path":link}),
    )
}

pub(crate) fn check(id: &str, label: &str, status: &str, summary: &str, details: Value) -> Value {
    json!({"id":id,"label":label,"status":status,"summary":summary,"details":details})
}

pub(crate) fn database_check(health: DatabaseHealth) -> Value {
    let current = health.schema_state == SchemaState::Current;
    let usable = health.wal_mode && health.readable && (health.writable || health.read_only);
    let status = if current && usable {
        "healthy"
    } else if health.schema_state == SchemaState::Ahead && usable {
        "warning"
    } else {
        "unhealthy"
    };
    let summary = match status {
        "healthy" if health.read_only => {
            "Schema is current and WAL is enabled. Writes are not tested in read-only mode"
                .to_owned()
        }
        "healthy" => "Schema is current and WAL is enabled".to_owned(),
        "warning" => {
            let unknown = health
                .applied_migrations
                .saturating_sub(health.expected_migrations);
            format!(
                "Database has {unknown} migration{} this build does not know about — pull/restart",
                if unknown == 1 { "" } else { "s" }
            )
        }
        _ if current && !health.wal_mode => "Schema is current but WAL is disabled".to_owned(),
        _ => format!(
            "Schema state is {}",
            format!("{:?}", health.schema_state).to_lowercase()
        ),
    };
    check(
        "database",
        "SQLite database",
        status,
        &summary,
        json!({
            "schemaState":format!("{:?}", health.schema_state).to_lowercase(),
            "expectedMigrations":health.expected_migrations,
            "appliedMigrations":health.applied_migrations,
            "walMode":health.wal_mode,
        }),
    )
}

// statvfs block counts are u32 on macOS and u64 on Linux.
#[allow(clippy::unnecessary_cast)]
fn filesystem_bytes(path: &Path) -> Option<(u64, u64)> {
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut result = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::statvfs(path.as_ptr(), result.as_mut_ptr()) } != 0 {
        return None;
    }
    let result = unsafe { result.assume_init() };
    let unit = result.f_frsize;
    Some((
        (result.f_bavail as u64).saturating_mul(unit),
        (result.f_blocks as u64).saturating_mul(unit),
    ))
}

/// What the artifact root write probe found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ArtifactProbe {
    NotConfigured,
    Writable {
        free: u64,
        total: u64,
    },
    /// The probe could not write, read space, or remove its file. The error
    /// stays so that a full disk is not reported as a permission problem.
    Failed {
        error_kind: Option<std::io::ErrorKind>,
        raw_os_error: Option<i32>,
        space: Option<(u64, u64)>,
    },
}

impl ArtifactProbe {
    /// The filesystem reports no space or no quota left.
    pub(crate) fn disk_full(&self) -> bool {
        match self {
            Self::Failed {
                error_kind,
                raw_os_error,
                space,
            } => {
                matches!(raw_os_error, Some(code) if *code == libc::ENOSPC || *code == libc::EDQUOT)
                    || matches!(
                        error_kind,
                        Some(std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded)
                    )
                    || space.is_some_and(|(free, _)| free < MINIMUM_ARTIFACT_FREE_BYTES)
            }
            Self::NotConfigured | Self::Writable { .. } => false,
        }
    }

    fn space(&self) -> Option<(u64, u64)> {
        match self {
            Self::Writable { free, total } => Some((*free, *total)),
            Self::Failed { space, .. } => *space,
            Self::NotConfigured => None,
        }
    }
}

/// Write, then remove, a small file in the artifact root.
pub(crate) fn probe_artifact_root(path: Option<&Path>) -> ArtifactProbe {
    let Some(path) = path else {
        return ArtifactProbe::NotConfigured;
    };
    let failed = |error: std::io::Error| ArtifactProbe::Failed {
        error_kind: Some(error.kind()),
        raw_os_error: error.raw_os_error(),
        space: filesystem_bytes(path),
    };
    if let Err(error) = std::fs::create_dir_all(path) {
        return failed(error);
    }
    let probe = path.join(format!(
        ".suplex-health-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let mut file = match OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(file) => file,
        Err(error) => return failed(error),
    };
    let written =
        std::io::Write::write_all(&mut file, b"ok").and_then(|()| std::io::Write::flush(&mut file));
    drop(file);
    let removed = std::fs::remove_file(&probe);
    if let Err(error) = written.and(removed) {
        return failed(error);
    }
    match filesystem_bytes(path) {
        Some((free, total)) => ArtifactProbe::Writable { free, total },
        None => ArtifactProbe::Failed {
            error_kind: None,
            raw_os_error: None,
            space: None,
        },
    }
}

pub(crate) fn artifact_check_from(probe: &ArtifactProbe) -> Value {
    let label = "Artifact root";
    match probe {
        ArtifactProbe::NotConfigured => check(
            "artifact-root",
            label,
            "unhealthy",
            "Artifact storage is not configured",
            json!({"writable":false,"readable":false}),
        ),
        ArtifactProbe::Writable { free, .. } => {
            let enough = *free >= MINIMUM_ARTIFACT_FREE_BYTES;
            check(
                "artifact-root",
                label,
                if enough { "healthy" } else { "unhealthy" },
                if enough {
                    "Artifact storage is writable with sufficient space"
                } else {
                    "Artifact storage is low on space"
                },
                json!({"writable":true,"readable":true,"freeBytes":free}),
            )
        }
        ArtifactProbe::Failed {
            error_kind,
            raw_os_error,
            space,
        } => {
            let full = probe.disk_full();
            let mut details = json!({"writable":false,"readable":false,"diskFull":full});
            if let Some(kind) = error_kind {
                details["error"] = json!(format!("{kind:?}"));
            }
            if let Some(code) = raw_os_error {
                details["rawOsError"] = json!(code);
            }
            if let Some((free, _)) = space {
                details["freeBytes"] = json!(free);
            }
            check(
                "artifact-root",
                label,
                "unhealthy",
                if full {
                    "Artifact storage is full. Suplex cannot write task files"
                } else {
                    "Artifact storage is not writable or cannot be inspected"
                },
                details,
            )
        }
    }
}

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
/// The early warning starts at least this much above the minimum.
const EARLY_WARNING_MARGIN_BYTES: f64 = 5.0 * GIB;
/// A database log larger than this did not checkpoint for a long time.
pub(crate) const LARGE_WAL_BYTES: u64 = 100 * 1024 * 1024;

/// How close free space is to the configured minimum.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum DiskTier {
    Healthy,
    Warning,
    Critical,
}

/// Health warns below `max(minimum * 1.5, minimum + 5 GB)`, before the minimum is reached.
pub(crate) fn warning_free_bytes(minimum_bytes: f64) -> f64 {
    if minimum_bytes <= 0.0 {
        return 0.0;
    }
    (minimum_bytes * 1.5).max(minimum_bytes + EARLY_WARNING_MARGIN_BYTES)
}

/// Critical below the minimum, a warning below the early buffer. A minimum of 0 is off.
pub(crate) fn disk_tier(free: u64, minimum_bytes: f64) -> DiskTier {
    let free = free as f64;
    if minimum_bytes <= 0.0 {
        DiskTier::Healthy
    } else if free < minimum_bytes {
        DiskTier::Critical
    } else if free < warning_free_bytes(minimum_bytes) {
        DiskTier::Warning
    } else {
        DiskTier::Healthy
    }
}

/// The free and total bytes of the worktree and artifact roots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiskSpace {
    pub worktree: PathBuf,
    pub worktree_free: u64,
    pub worktree_total: u64,
    pub artifact: PathBuf,
    pub artifact_free: u64,
    pub artifact_total: u64,
}

impl DiskSpace {
    pub(crate) fn measure(worktree: Option<&Path>, artifact: Option<&Path>) -> Option<Self> {
        let (worktree, artifact) = worktree.zip(artifact)?;
        let ((worktree_free, worktree_total), (artifact_free, artifact_total)) =
            filesystem_bytes(worktree).zip(filesystem_bytes(artifact))?;
        Some(Self {
            worktree: worktree.to_path_buf(),
            worktree_free,
            worktree_total,
            artifact: artifact.to_path_buf(),
            artifact_free,
            artifact_total,
        })
    }

    /// The root with the least free space, as (free, total).
    pub(crate) fn least_free(&self) -> (u64, u64) {
        if self.worktree_free <= self.artifact_free {
            (self.worktree_free, self.worktree_total)
        } else {
            (self.artifact_free, self.artifact_total)
        }
    }
}

fn gb(bytes: f64) -> String {
    format!("{:.2} GB", bytes / GIB)
}

fn minimum_bytes(minimum_gb: f64) -> f64 {
    minimum_gb * GIB
}

pub(crate) fn disk_check_from(space: Option<&DiskSpace>, minimum_gb: Option<f64>) -> Value {
    let (Some(space), Some(minimum_gb)) = (space, minimum_gb) else {
        return check(
            "disk-space",
            "Disk space",
            "warning",
            "Free disk space could not be read",
            json!({}),
        );
    };
    let minimum = minimum_bytes(minimum_gb);
    let roots = [
        ("Worktree root", space.worktree_free),
        ("Artifact root", space.artifact_free),
    ];
    let tier = roots
        .iter()
        .map(|(_, free)| disk_tier(*free, minimum))
        .max()
        .unwrap_or(DiskTier::Healthy);
    let low = roots
        .iter()
        .filter(|(_, free)| disk_tier(*free, minimum) != DiskTier::Healthy)
        .map(|(label, free)| format!("{label}: {} free", gb(*free as f64)))
        .collect::<Vec<_>>();
    let (status, summary) = match tier {
        DiskTier::Healthy => (
            "healthy",
            "Free disk space meets the configured minimum".to_owned(),
        ),
        DiskTier::Warning => (
            "warning",
            format!(
                "{}; free space is close to the minimum of {}",
                low.join("; "),
                gb(minimum)
            ),
        ),
        DiskTier::Critical => (
            "unhealthy",
            format!("{}; minimum is {}", low.join("; "), gb(minimum)),
        ),
    };
    check(
        "disk-space",
        "Disk space",
        status,
        &summary,
        json!({
            "freeBytes":space.worktree_free.min(space.artifact_free),"minFreeBytes":js_number(minimum),
            "warningFreeBytes":js_number(warning_free_bytes(minimum)),
            "worktreeRoot":space.worktree.display().to_string(),"worktreeFreeBytes":space.worktree_free,"worktreeTotalBytes":space.worktree_total,
            "artifactRoot":space.artifact.display().to_string(),"artifactFreeBytes":space.artifact_free,"artifactTotalBytes":space.artifact_total,
        }),
    )
}

/// The size of the SQLite write-ahead log next to `database_path`.
pub(crate) fn wal_bytes(database_path: &Path) -> Option<u64> {
    let mut wal = database_path.as_os_str().to_owned();
    wal.push("-wal");
    std::fs::metadata(PathBuf::from(wal))
        .ok()
        .map(|metadata| metadata.len())
}

/// One measurement of the storage that Suplex writes to.
#[derive(Debug, Clone)]
pub(crate) struct StorageObservation {
    pub disk: Option<DiskSpace>,
    pub artifact: ArtifactProbe,
    pub minimum_gb: Option<f64>,
    pub wal_bytes: Option<u64>,
}

impl StorageObservation {
    /// Blocking: it reads filesystems and writes a probe file.
    pub(crate) fn observe(
        worktree_root: Option<&Path>,
        artifact_root: Option<&Path>,
        minimum_gb: Option<f64>,
        database_path: Option<&Path>,
    ) -> Self {
        // The probe creates a missing artifact root before its space is read.
        let artifact = probe_artifact_root(artifact_root);
        Self {
            disk: DiskSpace::measure(worktree_root, artifact_root),
            artifact,
            minimum_gb,
            wal_bytes: database_path.and_then(wal_bytes),
        }
    }

    pub(crate) fn free_bytes(&self) -> Option<u64> {
        self.disk
            .as_ref()
            .map(|disk| disk.least_free().0)
            .or_else(|| self.artifact.space().map(|(free, _)| free))
    }

    pub(crate) fn min_free_bytes(&self) -> u64 {
        self.minimum_gb.map_or(0.0, minimum_bytes).max(0.0) as u64
    }

    pub(crate) fn alert(&self) -> Option<StorageAlert> {
        storage_alert(
            self.disk.as_ref(),
            self.minimum_gb,
            &self.artifact,
            self.wal_bytes,
        )
    }

    pub(crate) fn status(&self) -> StorageHealthStatus {
        match self.alert().map(|alert| alert.severity) {
            None => StorageHealthStatus::Healthy,
            Some(StorageAlertSeverity::Warning) => StorageHealthStatus::Warning,
            Some(StorageAlertSeverity::Critical) => StorageHealthStatus::Critical,
        }
    }
}

/// The storage problem that cleanup can help with, from measured numbers.
/// `None` when free space, the artifact root, and the database log are healthy.
pub(crate) fn storage_alert(
    disk: Option<&DiskSpace>,
    minimum_gb: Option<f64>,
    artifact: &ArtifactProbe,
    wal_bytes: Option<u64>,
) -> Option<StorageAlert> {
    let minimum = minimum_gb.map_or(0.0, minimum_bytes).max(0.0);
    let warning = warning_free_bytes(minimum);
    let mut severity = None;
    let mut reasons = Vec::new();
    let mut sentences = Vec::new();
    let mut raise = |level: StorageAlertSeverity, reason: StorageAlertReason| {
        severity = severity.max(Some(level));
        if !reasons.contains(&reason) {
            reasons.push(reason);
        }
    };
    let (free, total) = match disk.map(DiskSpace::least_free) {
        Some(space) => (Some(space.0), Some(space.1)),
        None => artifact
            .space()
            .map_or((None, None), |(free, total)| (Some(free), Some(total))),
    };
    if let Some(disk) = disk {
        let (least, _) = disk.least_free();
        match disk_tier(least, minimum) {
            DiskTier::Critical => {
                raise(StorageAlertSeverity::Critical, StorageAlertReason::LowDisk);
                sentences.push(format!(
                    "Free disk space is below the minimum. {} is free and the minimum is {}.",
                    gb(least as f64),
                    gb(minimum)
                ));
            }
            DiskTier::Warning => {
                raise(StorageAlertSeverity::Warning, StorageAlertReason::LowDisk);
                sentences.push(format!(
                    "Free disk space is low. {} is free and the minimum is {}.",
                    gb(least as f64),
                    gb(minimum)
                ));
            }
            DiskTier::Healthy => {}
        }
    }
    match artifact {
        ArtifactProbe::Failed { .. } => {
            raise(
                StorageAlertSeverity::Critical,
                StorageAlertReason::ArtifactRootUnwritable,
            );
            sentences.push(if artifact.disk_full() {
                "The disk is full. Suplex cannot write task files.".to_owned()
            } else {
                "Suplex cannot write task files to the artifact root.".to_owned()
            });
        }
        ArtifactProbe::Writable { free, .. } if *free < MINIMUM_ARTIFACT_FREE_BYTES => {
            raise(StorageAlertSeverity::Critical, StorageAlertReason::LowDisk);
            sentences.push(format!(
                "The artifact root has only {} free.",
                gb(*free as f64)
            ));
        }
        ArtifactProbe::NotConfigured | ArtifactProbe::Writable { .. } => {}
    }
    if let Some(wal) = wal_bytes.filter(|bytes| *bytes > LARGE_WAL_BYTES) {
        raise(StorageAlertSeverity::Warning, StorageAlertReason::WalLarge);
        sentences.push(format!("The database log uses {}.", gb(wal as f64)));
    }
    Some(StorageAlert {
        severity: severity?,
        reasons,
        summary: sentences.join(" "),
        free_bytes: free,
        total_bytes: total,
        min_free_bytes: minimum as u64,
        warning_free_bytes: warning as u64,
    })
}

/// `checkTailscale` from `platform/host-health.ts`, reported only when the
/// installation exposes itself through Tailscale Serve.
async fn tailscale_check() -> Value {
    let command =
        std::env::var_os("SUPLEX_TAILSCALE_COMMAND").unwrap_or_else(|| "tailscale".into());
    tailscale_check_with_command(&command).await
}

async fn tailscale_check_with_command(command: &OsStr) -> Value {
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::process::Command::new(command)
            .args(["status", "--json"])
            .env("TAILSCALE_BE_CLI", "1")
            .kill_on_drop(true)
            .output(),
    )
    .await;
    let failure = match output {
        Err(_) => "status-timeout",
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => "command-missing",
        Ok(Err(_)) => "status-failed",
        Ok(Ok(output)) if !output.status.success() => "status-failed",
        Ok(Ok(output)) => match tailscale_hostname(&output.stdout) {
            Some(hostname) => {
                return check(
                    "tailscale",
                    "Tailscale",
                    "healthy",
                    "Tailscale is available",
                    json!({"hostname": hostname}),
                );
            }
            None => "status-format",
        },
    };
    let missing = failure == "command-missing";
    json!({
        "id":"tailscale","label":"Tailscale","status":"warning",
        "summary": if missing { "Tailscale CLI is not installed" } else { "Tailscale is not running" },
        "remedy": if missing { "brew install --cask tailscale" } else { "Open the Tailscale app and sign in" },
        "details":{"failure":failure},
    })
}

/// `parseTailscaleHostname`: the MagicDNS name without its trailing dot.
pub(crate) fn tailscale_hostname(raw: &[u8]) -> Option<String> {
    let status: Value = serde_json::from_slice(raw).ok()?;
    let hostname = status["Self"]["DNSName"].as_str()?.trim_end_matches('.');
    hostname.ends_with(".ts.net").then(|| hostname.to_owned())
}

fn git_check() -> Value {
    if !crate::projects::git::libgit2_transport() {
        return match std::process::Command::new("git").arg("--version").output() {
            Ok(output) if output.status.success() => check(
                "git",
                "Git",
                "healthy",
                "Git is available for source control",
                json!({"version":String::from_utf8_lossy(&output.stdout).trim(),"engine":"git"}),
            ),
            _ => check(
                "git",
                "Git",
                "unhealthy",
                "Git is not installed",
                json!({"version":"unavailable","engine":"git"}),
            ),
        };
    }
    let (major, minor, patch) = git2::Version::get().libgit2_version();
    check(
        "git",
        "Git",
        "healthy",
        "libgit2 is available for source control",
        json!({"version":format!("libgit2 {major}.{minor}.{patch}"),"engine":"libgit2"}),
    )
}

/// The GitHub CLI sign-in on the host. Agents run read-only `gh` commands with it.
async fn github_cli_check() -> Value {
    let label = "GitHub CLI";
    let environment = std::env::vars().collect();
    let home = crate::profiles::agent_profiles::home_directory();
    let installed = crate::runtimes::task_harness::resolve_executable(
        &crate::runtimes::task_harness::GH_EXECUTABLE,
        None,
        &environment,
        home.as_deref(),
    )
    .is_ok();
    let mut result = match github::installed_gh_token().await {
        Ok(Some(token)) => {
            let login = match github::Access::for_api("https://api.github.com", Some(token)) {
                Ok(access) => access.current_user_login().await.ok(),
                Err(_) => None,
            };
            let mut details = json!({"status":"connected"});
            if let Some(login) = login {
                details["logins"] = json!(login);
            }
            check(
                "gh-cli",
                label,
                "healthy",
                "GitHub CLI is signed in",
                details,
            )
        }
        _ if !installed => check(
            "gh-cli",
            label,
            "warning",
            "GitHub CLI is not installed",
            json!({"status":"missing"}),
        ),
        _ => check(
            "gh-cli",
            label,
            "warning",
            "Sign in to the GitHub CLI",
            json!({"status":"sign_in_required"}),
        ),
    };
    if result["status"] != "healthy" {
        result["remedy"] = json!(if installed {
            "gh auth login -s workflow"
        } else {
            "https://cli.github.com"
        });
        result["remedyKind"] = json!(if installed { "command" } else { "link" });
    }
    result
}

async fn github_check() -> Value {
    github_access_check(github::Access::load().await).await
}

async fn github_access_check(access: github::AccessResult<github::Access>) -> Value {
    match access {
        // Validate the same credential that repository operations use.
        Ok(access) => match access.current_user_login().await {
            Ok(login) => check(
                "gh-auth",
                "GitHub",
                "healthy",
                "GitHub is connected",
                json!({"method":"device","source":access.source().as_str(),"status":"connected","logins":login}),
            ),
            Err(error) if matches!(error.downcast_ref::<octocrab::Error>(), Some(octocrab::Error::GitHub { source, .. }) if source.status_code.as_u16() == 401) => {
                check(
                    "gh-auth",
                    "GitHub",
                    "warning",
                    "Sign in to GitHub",
                    json!({"method":"device","source":access.source().as_str(),"status":"sign_in_required"}),
                )
            }
            Err(_) => check(
                "gh-auth",
                "GitHub",
                "warning",
                "GitHub could not confirm the account",
                json!({"method":"device","source":access.source().as_str(),"status":"unavailable"}),
            ),
        },
        Err(_) => check(
            "gh-auth",
            "GitHub",
            "warning",
            "GitHub authentication is not available",
            json!({"method":"device","source":"none","status":"unavailable"}),
        ),
    }
}

/// The host health snapshot from `platform/health.ts` `inspectHostHealth`.
pub async fn snapshot(
    state: &AppState,
    providers: Vec<String>,
    github_override: Option<Value>,
) -> Value {
    let (database, minimum_gb, host_terminal, antigravity_enabled, data_root, database_path) =
        state.with_database(|database| {
            let settings = environment_settings::read(database).ok();
            let minimum_gb = settings.as_ref().map(|settings| settings.min_free_disk_gb);
            let host_terminal = settings.is_some_and(|settings| settings.host_terminal_enabled);
            let antigravity_enabled = crate::platform::experiments::is_enabled(
                database,
                crate::platform::experiments::Experiment::Antigravity,
            );
            let database_path = database
                .connection()
                .path()
                .filter(|path| !path.is_empty())
                .map(PathBuf::from);
            let data_root = database_path
                .as_deref()
                .and_then(|path| path.parent().map(Path::to_path_buf));
            (
                database.health(),
                minimum_gb,
                host_terminal,
                antigravity_enabled,
                data_root,
                database_path,
            )
        });
    let artifact_root = state.artifact_root.clone();
    let worktree_root = state
        .project_roots
        .as_ref()
        .map(|roots| roots.worktrees.clone());
    let storage = tokio::task::spawn_blocking(move || {
        StorageObservation::observe(
            worktree_root.as_deref(),
            artifact_root.as_deref(),
            minimum_gb,
            database_path.as_deref(),
        )
    })
    .await
    .ok();
    let (artifact, disk, storage_alert) = match &storage {
        Some(storage) => (
            artifact_check_from(&storage.artifact),
            disk_check_from(storage.disk.as_ref(), storage.minimum_gb),
            storage.alert(),
        ),
        None => (
            check(
                "artifact-root",
                "Artifact root",
                "unhealthy",
                "Artifact storage could not be checked",
                json!({}),
            ),
            check(
                "disk-space",
                "Disk space",
                "warning",
                "Free disk space could not be read",
                json!({}),
            ),
            None,
        ),
    };
    let (github, github_cli) = match github_override {
        Some(github) => (github, github_cli_check().await),
        None => tokio::join!(github_check(), github_cli_check()),
    };
    let mut herdr = crate::integrations::herdr_readiness::check_herdr_readiness(&state.herdr).await;
    // Host terminals do not need Herdr, so a Herdr problem is only a warning.
    if host_terminal
        && let Some(status) = herdr.get_mut("status")
        && status == "unhealthy"
    {
        *status = "warning".into();
    }
    let mut checks = vec![
        database_check(database),
        artifact,
        disk,
        git_check(),
        herdr,
        github,
        github_cli,
    ];
    if state.session_config.tailscale_exposure == "serve" {
        checks.push(tailscale_check().await);
    }
    if let Some(data_root) = data_root {
        checks.push(backup::health_check(&data_root, Utc::now()));
    }
    checks.push(executable_check());
    for provider in providers {
        checks.push(
            crate::profiles::provider_readiness::check_with_antigravity(
                &provider,
                None,
                false,
                antigravity_enabled,
            )
            .await,
        );
    }
    let ready = checks
        .iter()
        .filter(|check| check["id"] == "database" || check["id"] == "artifact-root")
        .all(|check| check["status"] != "unhealthy");
    let mut snapshot = json!({
        "generatedAt":now_millis_rfc3339(),
        "reachableAddress":state.session_config.reachable_address,
        "version":env!("CARGO_PKG_VERSION"),
        "ready":ready,"checks":checks,
    });
    // Present only while storage needs attention.
    if let Some(alert) = storage_alert {
        snapshot["storageAlert"] = serde_json::to_value(alert).unwrap_or(Value::Null);
    }
    snapshot
}

/// The providers that have a readiness check. Antigravity has one only when
/// its flag is on.
pub fn checked_providers(antigravity_enabled: bool) -> Vec<&'static str> {
    let mut providers = vec!["opencode", "claude-code", "codex", "pi", "omp"];
    if antigravity_enabled {
        providers.push(crate::runtimes::antigravity::cli::PROVIDER);
    }
    providers
}

pub fn provider_context(
    database: &SuplexDatabase,
    user: &AuthUser,
    project_id: Option<&str>,
    profile_ids: Option<&str>,
    antigravity_enabled: bool,
) -> Result<Vec<String>, PublicFailure> {
    if project_id.is_none() && profile_ids.is_none() {
        return Ok(Vec::new());
    }
    if project_id.is_some() && profile_ids.is_some() {
        return Err(PublicFailure::new(400, "Select one provider context"));
    }
    let profiles =
        agent_profiles::list(database, &user.id, true).map_err(crate::shared::public_failure)?;
    let requested = if let Some(project_id) = &project_id {
        let project = projects::get(database, &user.id, project_id).map_err(|error| {
            if let Some(failure) = error.downcast_ref::<ProjectError>() {
                PublicFailure::new(failure.status(), failure.to_string())
            } else {
                crate::shared::public_failure(error)
            }
        })?;
        [
            project.root_profile_id,
            project.alt_profile_id,
            project.worker_profile_id,
        ]
        .to_vec()
    } else {
        let mut ids = Vec::new();
        for id in profile_ids.unwrap_or_default().split(',') {
            let id = id.trim();
            if !id.is_empty() && !ids.iter().any(|saved| saved == id) {
                ids.push(id.to_owned());
            }
        }
        ids
    };
    let mut providers = Vec::new();
    for id in requested {
        let Some(profile) = profiles.iter().find(|profile| profile.id == id) else {
            if profile_ids.is_some() {
                return Err(PublicFailure::new(404, "Not found"));
            }
            continue;
        };
        if checked_providers(antigravity_enabled).contains(&profile.provider.as_str())
            && !providers.contains(&profile.provider)
        {
            providers.push(profile.provider.clone());
        }
    }
    Ok(providers)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disk_check(
        worktree: Option<&Path>,
        artifact: Option<&Path>,
        minimum_gb: Option<f64>,
    ) -> Value {
        disk_check_from(DiskSpace::measure(worktree, artifact).as_ref(), minimum_gb)
    }

    #[test]
    fn system_health_checks_antigravity_only_while_its_flag_is_on() {
        let path = std::env::temp_dir().join(format!(
            "suplex-health-providers-{}.sqlite",
            uuid::Uuid::new_v4()
        ));
        let mut database =
            SuplexDatabase::open(&path, crate::platform::database::OpenMode::Migrate).unwrap();
        let now = Utc::now().to_rfc3339();
        let user = crate::identity::auth::development_sign_in(&mut database, Utc::now())
            .unwrap()
            .user;
        // An agent saved while the flag was on stays after it is turned off.
        for (id, provider) in [("profile_codex", "codex"), ("profile_agy", "antigravity")] {
            database.connection().execute(
                "INSERT INTO suplex_profiles (id, name, role, avatar_seed, provider, model, reasoning_level, service_tier, created_at, updated_at) VALUES (?1, ?1, 'worker', '0123456789abcdef0123456789abcdef', ?2, 'default', 'high', 'default', ?3, ?3)",
                rusqlite::params![id, provider, now],
            ).unwrap();
        }
        let context = |enabled| {
            provider_context(
                &database,
                &user,
                None,
                Some("profile_codex,profile_agy"),
                enabled,
            )
            .unwrap()
        };
        assert_eq!(context(false), ["codex"]);
        assert_eq!(context(true), ["codex", "antigravity"]);
        assert!(!checked_providers(false).contains(&"antigravity"));
        assert_eq!(checked_providers(true).last(), Some(&"antigravity"));
        drop(database);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[tokio::test]
    async fn github_health_uses_live_access_without_a_suplex_credential() {
        use axum::{Json, Router, http::StatusCode, routing::get};

        for (status, expected) in [
            (StatusCode::OK, "connected"),
            (StatusCode::UNAUTHORIZED, "sign_in_required"),
            (StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
        ] {
            let app = Router::new().route(
                "/user",
                get(move || async move {
                    (
                        status,
                        Json(json!({"login":"fixture-user", "message":"fixture response"})),
                    )
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let access = github::Access::for_api(&url, Some("fixture-token".into())).unwrap();
            assert!(access.source() != github::CredentialSource::Suplex);
            let result = github_access_check(Ok(access)).await;
            server.abort();
            assert_eq!(result["details"]["status"], expected);
            assert_eq!(
                result["status"],
                if status == StatusCode::OK {
                    "healthy"
                } else {
                    "warning"
                }
            );
            if status == StatusCode::OK {
                assert_eq!(result["details"]["logins"], "fixture-user");
            }
        }
    }

    #[tokio::test]
    async fn tailscale_health_runs_the_cli_in_cli_mode() {
        use std::os::unix::fs::PermissionsExt;

        let root =
            std::env::temp_dir().join(format!("suplex-tailscale-health-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let command = root.join("tailscale");
        std::fs::write(
            &command,
            concat!(
                "#!/bin/sh\n",
                "if [ \"$TAILSCALE_BE_CLI\" != 1 ]; then\n",
                "  printf 'GUI failed to start'\n",
                "  exit 0\n",
                "fi\n",
                "printf '%s' '{\"Self\":{\"DNSName\":\"host.test-tailnet.ts.net.\"}}'\n",
            ),
        )
        .unwrap();
        std::fs::set_permissions(&command, std::fs::Permissions::from_mode(0o700)).unwrap();

        let health = tailscale_check_with_command(command.as_os_str()).await;

        assert_eq!(health["status"], "healthy");
        assert_eq!(health["details"]["hostname"], "host.test-tailnet.ts.net");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn malformed_tailnet_observations_and_unreadable_storage_are_not_healthy() {
        for raw in [
            "not-json",
            r#"{"Self":{"DNSName":4}}"#,
            r#"{"Self":{"DNSName":"private-host.example.com"}}"#,
            "{}",
        ] {
            assert_eq!(tailscale_hostname(raw.as_bytes()), None);
        }
        assert_eq!(disk_check(None, None, Some(1.0))["status"], "warning");
        let directory = std::env::temp_dir();
        assert_eq!(
            disk_check(Some(&directory), Some(&directory), None)["status"],
            "warning"
        );
        let unavailable = DatabaseHealth {
            wal_mode: true,
            schema_state: SchemaState::Locked,
            expected_migrations: 1,
            applied_migrations: 1,
            readable: true,
            writable: false,
            read_only: false,
        };
        assert_eq!(database_check(unavailable)["status"], "unhealthy");
    }

    fn space(free: u64) -> DiskSpace {
        DiskSpace {
            worktree: PathBuf::from("/worktrees"),
            worktree_free: free,
            worktree_total: 500 * GIB as u64,
            artifact: PathBuf::from("/artifacts"),
            artifact_free: free + GIB as u64,
            artifact_total: 600 * GIB as u64,
        }
    }

    const WRITABLE: ArtifactProbe = ArtifactProbe::Writable {
        free: 400 * 1024 * 1024 * 1024,
        total: 600 * 1024 * 1024 * 1024,
    };

    #[test]
    fn free_space_tiers_warn_before_the_minimum() {
        let minimum = 10.0 * GIB;
        // The early buffer is the larger of 1.5 times the minimum and the minimum plus 5 GB.
        assert_eq!(warning_free_bytes(minimum), 15.0 * GIB);
        assert_eq!(warning_free_bytes(20.0 * GIB), 30.0 * GIB);
        assert_eq!(warning_free_bytes(2.0 * GIB), 7.0 * GIB);
        assert_eq!(disk_tier((9.0 * GIB) as u64, minimum), DiskTier::Critical);
        assert_eq!(disk_tier((12.0 * GIB) as u64, minimum), DiskTier::Warning);
        assert_eq!(disk_tier((15.0 * GIB) as u64, minimum), DiskTier::Healthy);
        // A minimum of 0 turns the check off.
        assert_eq!(disk_tier(0, 0.0), DiskTier::Healthy);

        let warning = disk_check_from(Some(&space((12.0 * GIB) as u64)), Some(10.0));
        assert_eq!(warning["status"], "warning");
        let critical = disk_check_from(Some(&space((9.0 * GIB) as u64)), Some(10.0));
        assert_eq!(critical["status"], "unhealthy");
        assert_eq!(
            critical["summary"],
            // The artifact root, 1 GB larger, is in the warning band and is listed too.
            "Worktree root: 9.00 GB free; Artifact root: 10.00 GB free; minimum is 10.00 GB"
        );
        let healthy = disk_check_from(Some(&space((50.0 * GIB) as u64)), Some(10.0));
        assert_eq!(healthy["status"], "healthy");
        // Every earlier detail field stays.
        for field in [
            "freeBytes",
            "minFreeBytes",
            "worktreeRoot",
            "worktreeFreeBytes",
            "worktreeTotalBytes",
            "artifactRoot",
            "artifactFreeBytes",
            "artifactTotalBytes",
        ] {
            assert!(healthy["details"].get(field).is_some(), "{field}");
        }
        assert_eq!(
            disk_check_from(Some(&space(0)), Some(0.0))["status"],
            "healthy"
        );
    }

    #[test]
    fn storage_alert_fires_for_low_space_and_clears_when_healthy() {
        let warning = storage_alert(
            Some(&space((12.0 * GIB) as u64)),
            Some(10.0),
            &WRITABLE,
            None,
        )
        .unwrap();
        assert_eq!(warning.severity, StorageAlertSeverity::Warning);
        assert_eq!(warning.reasons, [StorageAlertReason::LowDisk]);
        assert_eq!(warning.free_bytes, Some((12.0 * GIB) as u64));
        assert_eq!(warning.total_bytes, Some(500 * GIB as u64));
        assert_eq!(warning.min_free_bytes, 10 * GIB as u64);
        assert_eq!(warning.warning_free_bytes, 15 * GIB as u64);
        assert_eq!(
            warning.summary,
            "Free disk space is low. 12.00 GB is free and the minimum is 10.00 GB."
        );
        let critical = storage_alert(
            Some(&space((3.0 * GIB) as u64)),
            Some(10.0),
            &WRITABLE,
            None,
        )
        .unwrap();
        assert_eq!(critical.severity, StorageAlertSeverity::Critical);
        assert_eq!(critical.reasons, [StorageAlertReason::LowDisk]);
        assert!(
            storage_alert(
                Some(&space((50.0 * GIB) as u64)),
                Some(10.0),
                &WRITABLE,
                None
            )
            .is_none()
        );
        // A minimum of 0 raises no low-disk alert.
        assert!(storage_alert(Some(&space(GIB as u64)), Some(0.0), &WRITABLE, None).is_none());
        // Unknown settings or roots raise no alert by themselves.
        assert!(storage_alert(None, None, &ArtifactProbe::NotConfigured, None).is_none());
        // A large database log asks for cleanup, which checkpoints it.
        let wal = storage_alert(
            Some(&space((50.0 * GIB) as u64)),
            Some(10.0),
            &WRITABLE,
            Some(LARGE_WAL_BYTES + 1),
        )
        .unwrap();
        assert_eq!(wal.severity, StorageAlertSeverity::Warning);
        assert_eq!(wal.reasons, [StorageAlertReason::WalLarge]);
        assert!(storage_alert(None, None, &WRITABLE, Some(LARGE_WAL_BYTES)).is_none());
    }

    #[test]
    fn a_full_or_unwritable_artifact_root_raises_a_critical_alert() {
        let full = ArtifactProbe::Failed {
            error_kind: Some(std::io::ErrorKind::StorageFull),
            raw_os_error: Some(libc::ENOSPC),
            space: Some((0, 100)),
        };
        assert!(full.disk_full());
        let check = artifact_check_from(&full);
        assert_eq!(check["status"], "unhealthy");
        assert_eq!(check["details"]["writable"], false);
        assert_eq!(check["details"]["readable"], false);
        assert_eq!(check["details"]["diskFull"], true);
        assert_eq!(check["details"]["rawOsError"], libc::ENOSPC);
        assert_eq!(
            check["summary"],
            "Artifact storage is full. Suplex cannot write task files"
        );
        let alert = storage_alert(None, Some(10.0), &full, None).unwrap();
        assert_eq!(alert.severity, StorageAlertSeverity::Critical);
        assert_eq!(alert.reasons, [StorageAlertReason::ArtifactRootUnwritable]);
        assert_eq!(alert.free_bytes, Some(0));
        assert_eq!(
            alert.summary,
            "The disk is full. Suplex cannot write task files."
        );

        let denied = ArtifactProbe::Failed {
            error_kind: Some(std::io::ErrorKind::PermissionDenied),
            raw_os_error: Some(libc::EACCES),
            space: Some((400 * GIB as u64, 600 * GIB as u64)),
        };
        assert!(!denied.disk_full());
        assert_eq!(
            artifact_check_from(&denied)["summary"],
            "Artifact storage is not writable or cannot be inspected"
        );
        let alert =
            storage_alert(Some(&space((50.0 * GIB) as u64)), Some(10.0), &denied, None).unwrap();
        assert_eq!(alert.severity, StorageAlertSeverity::Critical);
        assert_eq!(alert.reasons, [StorageAlertReason::ArtifactRootUnwritable]);

        // A writable root with almost no space is critical too.
        let low = ArtifactProbe::Writable {
            free: 1024,
            total: 600 * GIB as u64,
        };
        assert_eq!(
            artifact_check_from(&low)["summary"],
            "Artifact storage is low on space"
        );
        let alert = storage_alert(None, Some(0.0), &low, None).unwrap();
        assert_eq!(alert.severity, StorageAlertSeverity::Critical);
        assert_eq!(alert.reasons, [StorageAlertReason::LowDisk]);

        // Low disk and a full artifact root together keep both reasons.
        let both =
            storage_alert(Some(&space((12.0 * GIB) as u64)), Some(10.0), &full, None).unwrap();
        assert_eq!(both.severity, StorageAlertSeverity::Critical);
        assert_eq!(
            both.reasons,
            [
                StorageAlertReason::LowDisk,
                StorageAlertReason::ArtifactRootUnwritable
            ]
        );
    }

    #[test]
    fn the_artifact_probe_reports_a_writable_root_and_a_missing_configuration() {
        let root =
            std::env::temp_dir().join(format!("suplex-artifact-probe-{}", uuid::Uuid::new_v4()));
        assert!(matches!(
            probe_artifact_root(Some(&root)),
            ArtifactProbe::Writable { .. }
        ));
        assert_eq!(probe_artifact_root(None), ArtifactProbe::NotConfigured);
        assert_eq!(
            artifact_check_from(&ArtifactProbe::NotConfigured)["summary"],
            "Artifact storage is not configured"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_replaced_or_removed_program_is_detected() {
        let path = "/usr/local/bin/suplex";
        let started = Some((1, 100));
        assert!(!executable_replaced(path, started, started));
        assert!(executable_replaced(
            "/usr/local/bin/suplex (deleted)",
            started,
            started
        ));
        assert!(executable_replaced(path, started, Some((1, 101))));
        assert!(executable_replaced(path, started, None));
    }
}
