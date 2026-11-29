//! The host update as a paired agent reads and applies it.
//!
//! Suplex has one update mechanism: `update::snapshot` reads and checks the
//! update state, and `update::request_apply` starts `suplex update-apply`, as
//! `GET /api/update` and `POST /api/update/restart` do. This module adds what
//! an agent needs around it: a fresh check before an apply, so a host with no
//! pending update does not rebuild or restart; no check while an update
//! applies, because a check replaces the `applying` state; the tasks that a
//! restart affects; and one stored result per idempotency key, so a repeated
//! request after a restart never starts a second update.

use std::{error::Error, sync::Arc};

use chrono::Utc;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    http::{
        AppState,
        contracts::typed::agent_api::{AgentUpdateApplyBody, AgentUpdateQuery},
    },
    identity::external_agents::{self, APPLY_UPDATE_GRANT_REQUIRED, Principal},
    platform::{
        config::Installation,
        database::{DatabaseResult, SuplexDatabase},
        supervisor, update,
    },
    shared::{hash::sha256_hex, js_json, time::rfc3339_millis},
    tasks::{TaskError, control::TaskStatus},
};

type BoxError = Box<dyn Error + Send + Sync>;

/// The host update operations. Production uses [`NativeHostUpdate`], the same
/// functions as the web update routes; tests replace it so that no test runs a
/// Git fetch, a release feed request, a build, or a restart.
pub trait HostUpdate: Send + Sync {
    /// The update state as `GET /api/update` reports it, or `None` when the
    /// host has no installation. `check` asks the owning system now.
    fn snapshot(&self, installation: Option<&Installation>, check: bool) -> Option<Value>;
    /// Why this host cannot apply an update, if it cannot.
    fn blocker(&self, installation: Option<&Installation>) -> Option<ApplyBlocker>;
    /// Start the update, as `POST /api/update/restart` does.
    fn request_apply(&self, installation: Option<&Installation>) -> Result<Value, BoxError>;
}

/// The update path of the web routes.
pub struct NativeHostUpdate;

impl HostUpdate for NativeHostUpdate {
    fn snapshot(&self, installation: Option<&Installation>, check: bool) -> Option<Value> {
        installation.map(|installation| update::snapshot(installation, check, true))
    }

    fn blocker(&self, installation: Option<&Installation>) -> Option<ApplyBlocker> {
        let Some(installation) = installation else {
            return Some(ApplyBlocker::NoInstallation);
        };
        if update::packaged() {
            return Some(ApplyBlocker::Packaged);
        }
        (!supervisor::current_is_supervised(installation)).then_some(ApplyBlocker::NotSupervised)
    }

    fn request_apply(&self, installation: Option<&Installation>) -> Result<Value, BoxError> {
        update::request_apply(installation.ok_or("Suplex update control is not available.")?)
    }
}

pub fn native() -> Arc<dyn HostUpdate> {
    Arc::new(NativeHostUpdate)
}

/// The agent update reads and the apply command run one at a time, so a check
/// never replaces the state of an update that an apply started.
static AGENT_UPDATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

crate::shared::wire_enum! {
    /// Why the host cannot apply an update.
    pub enum ApplyBlocker {
        NoInstallation = "no_installation",
        Packaged = "packaged",
        NotSupervised = "not_supervised",
        GrantRequired = "grant_required",
    }
}

impl ApplyBlocker {
    pub fn message(self) -> &'static str {
        match self {
            Self::NoInstallation => {
                "This Suplex host has no installation. It cannot apply updates."
            }
            Self::Packaged => {
                "Updates come with the desktop app. Install the new app to update this host."
            }
            Self::NotSupervised => {
                "This Suplex host does not run under the Suplex supervisor. It cannot restart into an update."
            }
            Self::GrantRequired => APPLY_UPDATE_GRANT_REQUIRED,
        }
    }
}

crate::shared::wire_enum! {
    /// The progress or outcome of the host update.
    pub enum UpdatePhase {
        Idle = "idle",
        Started = "started",
        Restarting = "restarting",
        Done = "done",
        Failed = "failed",
    }
}

crate::shared::wire_enum! {
    /// What one apply command did.
    pub enum ApplyOutcome {
        Started = "started",
        NoUpdate = "no_update",
        AlreadyApplying = "already_applying",
    }
}

/// The progress of the update that applies now, or the outcome of the last
/// update that an agent started.
#[derive(Debug, Clone, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct UpdateProgress {
    pub phase: UpdatePhase,
    /// The update step, such as `fetch`, `build`, or `restart`, while it applies.
    pub step: Option<String>,
    pub message: Option<String>,
    /// Why the update failed.
    pub error: Option<String>,
    pub target_version: Option<String>,
    pub target_revision: Option<String>,
    /// When an agent started the update that this progress describes.
    pub requested_at: Option<String>,
}

/// An active task that a restart affects.
#[derive(Debug, Clone, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct AffectedTask {
    pub id: String,
    pub title: String,
    pub status: TaskStatus,
    pub project_id: String,
}

/// The active tasks on the host. Only tasks in the agent's granted projects
/// have details; `otherCount` counts the rest.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct AffectedTasks {
    pub tasks: Vec<AffectedTask>,
    pub other_count: u32,
    pub total: u32,
}

/// `GET /api/agent/update`.
#[derive(Debug, Clone, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct AgentUpdateStatus {
    pub current_version: String,
    pub current_revision: Option<String>,
    /// The latest published version, for a host that installs releases.
    pub latest_version: Option<String>,
    /// The latest remote revision, for a host that runs a checkout.
    pub latest_revision: Option<String>,
    pub update_pending: bool,
    /// Whether this agent can apply an update to this host now.
    pub can_apply: bool,
    pub cannot_apply_reason: Option<ApplyBlocker>,
    pub cannot_apply_message: Option<String>,
    /// Why the last check for an update failed.
    pub check_error: Option<String>,
    pub progress: UpdateProgress,
    pub active_tasks: AffectedTasks,
}

/// `POST /api/agent/update`. A repeated idempotency key returns this result
/// again with the current `progress`.
#[derive(Debug, Clone, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct AgentUpdateApply {
    pub outcome: ApplyOutcome,
    pub idempotency_key: String,
    pub requested_at: String,
    pub from_version: String,
    pub from_revision: Option<String>,
    pub target_version: Option<String>,
    pub target_revision: Option<String>,
    pub progress: UpdateProgress,
    /// The active tasks when Suplex accepted the request.
    pub active_tasks: AffectedTasks,
}

/// The versions a snapshot reports.
struct Versions {
    current_version: String,
    current_revision: Option<String>,
    latest_version: Option<String>,
    latest_revision: Option<String>,
}

fn text(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn versions(snapshot: Option<&Value>) -> Versions {
    let field = |name: &str| snapshot.and_then(|snapshot| text(&snapshot[name]));
    Versions {
        current_version: field("currentVersion")
            .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned()),
        current_revision: field("currentRevision").or_else(|| {
            snapshot
                .is_none()
                .then(crate::http::routes::update::current_revision)
                .flatten()
                .map(str::to_owned)
        }),
        latest_version: field("availableVersion"),
        latest_revision: field("availableRevision"),
    }
}

fn status_of(snapshot: Option<&Value>) -> Value {
    snapshot
        .map(|snapshot| snapshot["status"].clone())
        .unwrap_or_else(|| json!({"kind": "idle"}))
}

fn applying(status: &Value) -> bool {
    status["kind"] == "applying"
}

/// An update that an agent started, as its receipt stores it.
struct Requested {
    requested_at: String,
    from_version: String,
    from_revision: Option<String>,
    target_version: Option<String>,
    target_revision: Option<String>,
}

impl From<&AgentUpdateApply> for Requested {
    fn from(result: &AgentUpdateApply) -> Self {
        Self {
            requested_at: result.requested_at.clone(),
            from_version: result.from_version.clone(),
            from_revision: result.from_revision.clone(),
            target_version: result.target_version.clone(),
            target_revision: result.target_revision.clone(),
        }
    }
}

/// The last update that any agent started on this host.
fn last_requested(database: &SuplexDatabase) -> DatabaseResult<Option<Requested>> {
    let stored: Option<String> = database
        .connection()
        .query_row(
            "SELECT result_json FROM suplex_external_agent_update_receipts WHERE outcome = 'started' ORDER BY created_at DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()?;
    Ok(match stored {
        Some(json) => Some(Requested::from(&serde_json::from_str::<AgentUpdateApply>(
            &json,
        )?)),
        None => None,
    })
}

/// The phase from the update status file and, after it applies, from the
/// version that runs now. `current` says whether the status file describes
/// `requested`, the last update an agent started.
fn progress_of(
    status: &Value,
    running: &Versions,
    requested: Option<&Requested>,
    current: bool,
) -> UpdateProgress {
    let mut progress = UpdateProgress {
        phase: UpdatePhase::Idle,
        step: None,
        message: None,
        error: None,
        target_version: requested.and_then(|requested| requested.target_version.clone()),
        target_revision: requested.and_then(|requested| requested.target_revision.clone()),
        requested_at: requested.map(|requested| requested.requested_at.clone()),
    };
    if current && applying(status) {
        let step = text(&status["step"]);
        progress.phase = match step.as_deref() {
            Some("stop" | "start" | "restart") => UpdatePhase::Restarting,
            _ => UpdatePhase::Started,
        };
        progress.step = step;
        progress.message = text(&status["message"]);
        return progress;
    }
    if current && status["kind"] == "failed" && status["action"] == "apply" {
        progress.phase = UpdatePhase::Failed;
        progress.message = text(&status["message"]);
        progress.error = text(&status["error"]);
        return progress;
    }
    let Some(requested) = requested else {
        return progress;
    };
    let reached = (requested.target_revision.is_some()
        && requested.target_revision == running.current_revision)
        || (requested.target_version.is_some()
            && requested.target_version.as_deref() == Some(running.current_version.as_str()));
    let moved = running.current_version != requested.from_version
        || (requested.from_revision.is_some()
            && running.current_revision.is_some()
            && requested.from_revision != running.current_revision);
    if reached || moved {
        progress.phase = UpdatePhase::Done;
    } else {
        progress.phase = UpdatePhase::Failed;
        progress.message = Some("Suplex could not apply an update.".to_owned());
        progress.error = Some(format!(
            "The update stopped and the host still runs version {}.",
            running
                .current_revision
                .as_deref()
                .unwrap_or(&running.current_version)
        ));
    }
    progress
}

/// The active tasks on the host, read from the task store now. Only tasks in
/// the agent's granted projects have details.
fn affected_tasks(
    database: &SuplexDatabase,
    principal: &Principal,
) -> DatabaseResult<AffectedTasks> {
    let mut statement = database.connection().prepare(
        "SELECT t.id, t.title, c.status, t.project_id, t.company_id FROM suplex_tasks t JOIN suplex_task_controls c ON c.task_id = t.id WHERE t.archived_at IS NULL AND c.status IN ('active', 'waiting_human') ORDER BY t.created_at, t.id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            AffectedTask {
                id: row.get(0)?,
                title: row.get(1)?,
                status: row.get(2)?,
                project_id: row.get(3)?,
            },
            row.get::<_, String>(4)?,
        ))
    })?;
    let mut affected = AffectedTasks::default();
    for row in rows {
        let (task, company_id) = row?;
        affected.total += 1;
        if company_id == principal.company_id && principal.project_ids.contains(&task.project_id) {
            affected.tasks.push(task);
        } else {
            affected.other_count += 1;
        }
    }
    Ok(affected)
}

async fn snapshot(state: &AppState, check: bool) -> Result<Option<Value>, BoxError> {
    let host_update = state.host_update.clone();
    let installation = state.installation.clone();
    Ok(
        tokio::task::spawn_blocking(move || host_update.snapshot(installation.as_ref(), check))
            .await?,
    )
}

/// A snapshot, checked now when `check` asks and no update applies.
async fn observed(state: &AppState, check: bool) -> Result<Option<Value>, BoxError> {
    let observed = snapshot(state, false).await?;
    if !check
        || observed.is_none()
        || applying(&status_of(observed.as_ref()))
        || state.host_update.blocker(state.installation.as_ref()) == Some(ApplyBlocker::Packaged)
    {
        return Ok(observed);
    }
    snapshot(state, true).await
}

fn check_error(status: &Value) -> Option<String> {
    (status["kind"] == "failed" && status["action"] == "check")
        .then(|| text(&status["error"]).or_else(|| text(&status["message"])))
        .flatten()
}

/// `GET /api/agent/update`: every paired agent can read it.
pub async fn status(
    state: &AppState,
    principal: &Principal,
    query: &AgentUpdateQuery,
) -> Result<AgentUpdateStatus, BoxError> {
    let _serial = AGENT_UPDATE.lock().await;
    let snapshot = observed(state, query.check).await?;
    let (granted, requested, active_tasks) = state.with_database(|database| {
        Ok::<_, BoxError>((
            external_agents::require_apply_update_grant(database, principal).is_ok(),
            last_requested(database)?,
            affected_tasks(database, principal)?,
        ))
    })?;
    let running = versions(snapshot.as_ref());
    let status = status_of(snapshot.as_ref());
    let blocker = state
        .host_update
        .blocker(state.installation.as_ref())
        .or((!granted).then_some(ApplyBlocker::GrantRequired));
    Ok(AgentUpdateStatus {
        update_pending: running.latest_version.is_some() || running.latest_revision.is_some(),
        can_apply: blocker.is_none(),
        cannot_apply_reason: blocker,
        cannot_apply_message: blocker.map(|blocker| blocker.message().to_owned()),
        check_error: check_error(&status),
        progress: progress_of(&status, &running, requested.as_ref(), true),
        active_tasks,
        current_version: running.current_version,
        current_revision: running.current_revision,
        latest_version: running.latest_version,
        latest_revision: running.latest_revision,
    })
}

fn refusal(message: &str, status: u16, code: &'static str, details: Value) -> BoxError {
    TaskError::Agent {
        status,
        code,
        message: message.to_owned(),
        details: details.as_object().cloned().unwrap_or_default(),
    }
    .into()
}

/// The stored result of an earlier request with this key, with the current progress.
fn replayed(
    database: &SuplexDatabase,
    principal: &Principal,
    body: &AgentUpdateApplyBody,
    hash: &str,
) -> Result<Option<AgentUpdateApply>, BoxError> {
    let stored: Option<(String, String)> = database
        .connection()
        .query_row(
            "SELECT request_hash, result_json FROM suplex_external_agent_update_receipts WHERE agent_id = ?1 AND idempotency_key = ?2",
            params![principal.agent_id, body.idempotency_key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((stored_hash, result)) = stored else {
        return Ok(None);
    };
    if stored_hash != hash {
        return Err(refusal(
            "This idempotency key belongs to a different request",
            409,
            "idempotency_conflict",
            Value::Null,
        ));
    }
    Ok(Some(serde_json::from_str(&result)?))
}

fn store(
    database: &mut SuplexDatabase,
    principal: &Principal,
    hash: &str,
    result: &AgentUpdateApply,
) -> DatabaseResult<()> {
    let now = Utc::now();
    database.transaction(true, |database| {
        database.connection().execute(
            "INSERT INTO suplex_external_agent_update_receipts (agent_id, idempotency_key, request_hash, outcome, result_json, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                principal.agent_id,
                result.idempotency_key,
                hash,
                result.outcome.as_str(),
                js_json::stringify(&serde_json::to_value(result)?),
                rfc3339_millis(now)
            ],
        )?;
        if result.outcome != ApplyOutcome::Started {
            return Ok(());
        }
        let mut metadata = serde_json::Map::new();
        metadata.insert("agentId".into(), json!(principal.agent_id));
        metadata.insert("idempotencyKey".into(), json!(result.idempotency_key));
        metadata.insert("fromVersion".into(), json!(result.from_version));
        metadata.insert("fromRevision".into(), json!(result.from_revision));
        metadata.insert("targetVersion".into(), json!(result.target_version));
        metadata.insert("targetRevision".into(), json!(result.target_revision));
        metadata.insert("activeTaskCount".into(), json!(result.active_tasks.total));
        external_agents::audit(
            database,
            (None, Some(&principal.agent_id)),
            "external_agent_update_apply_requested",
            &principal.company_id,
            metadata,
            now,
        )
    })
}

/// The HTTP status of an apply result: `202` when it started an update.
pub fn apply_status(result: &AgentUpdateApply) -> u16 {
    if result.outcome == ApplyOutcome::Started {
        202
    } else {
        200
    }
}

/// `POST /api/agent/update`: apply the pending update when the administrator
/// allows it, the host can apply it, a fresh check finds it, and no active
/// task stops it.
pub async fn apply(
    state: &AppState,
    principal: &Principal,
    body: &AgentUpdateApplyBody,
) -> Result<AgentUpdateApply, BoxError> {
    state.with_database(|database| {
        external_agents::require_apply_update_grant(database, principal)
    })?;
    let hash = sha256_hex(js_json::stringify(
        &json!({"allowActiveTasks": body.allow_active_tasks}),
    ));
    let _serial = AGENT_UPDATE.lock().await;
    if let Some(mut stored) =
        state.with_database(|database| replayed(database, principal, body, &hash))?
    {
        if stored.outcome == ApplyOutcome::NoUpdate {
            return Ok(stored);
        }
        // The status file describes the last update an agent started. An
        // earlier update finished when a later one started.
        let observed = snapshot(state, false).await?;
        let latest = state.with_database(|database| last_requested(database))?;
        let (requested, current) = if stored.outcome == ApplyOutcome::Started {
            let current = latest
                .as_ref()
                .is_none_or(|latest| latest.requested_at == stored.requested_at);
            (Some(Requested::from(&stored)), current)
        } else {
            (latest, true)
        };
        stored.progress = progress_of(
            &status_of(observed.as_ref()),
            &versions(observed.as_ref()),
            requested.as_ref(),
            current,
        );
        return Ok(stored);
    }
    if let Some(blocker) = state.host_update.blocker(state.installation.as_ref()) {
        return Err(refusal(
            blocker.message(),
            409,
            "update_apply_unavailable",
            json!({"reason": blocker}),
        ));
    }
    let requested_at = rfc3339_millis(Utc::now());
    let before = snapshot(state, false).await?;
    let before_versions = versions(before.as_ref());
    let latest = state.with_database(|database| last_requested(database))?;
    let active_tasks = state.with_database(|database| affected_tasks(database, principal))?;
    let result = |outcome, target: &Versions, progress| AgentUpdateApply {
        outcome,
        idempotency_key: body.idempotency_key.clone(),
        requested_at: requested_at.clone(),
        from_version: before_versions.current_version.clone(),
        from_revision: before_versions.current_revision.clone(),
        target_version: target.latest_version.clone(),
        target_revision: target.latest_revision.clone(),
        progress,
        active_tasks: active_tasks.clone(),
    };
    let before_status = status_of(before.as_ref());
    if applying(&before_status) {
        let progress = progress_of(&before_status, &before_versions, latest.as_ref(), true);
        let mut outcome = result(ApplyOutcome::AlreadyApplying, &before_versions, progress);
        if let Some(latest) = &latest {
            outcome.target_version.clone_from(&latest.target_version);
            outcome.target_revision.clone_from(&latest.target_revision);
        }
        state.with_database(|database| store(database, principal, &hash, &outcome))?;
        return Ok(outcome);
    }
    let checked = snapshot(state, true).await?;
    let checked_status = status_of(checked.as_ref());
    if let Some(error) = check_error(&checked_status) {
        return Err(refusal(
            &format!("Suplex could not check for an update: {error}"),
            502,
            "update_check_failed",
            json!({"checkError": error}),
        ));
    }
    let target = versions(checked.as_ref());
    if target.latest_version.is_none() && target.latest_revision.is_none() {
        let progress = progress_of(&checked_status, &target, None, true);
        let outcome = result(ApplyOutcome::NoUpdate, &target, progress);
        state.with_database(|database| store(database, principal, &hash, &outcome))?;
        return Ok(outcome);
    }
    if active_tasks.total > 0 && !body.allow_active_tasks {
        return Err(refusal(
            "Active tasks run on this host. A restart interrupts them. Wait for them to finish, or send allowActiveTasks: true.",
            409,
            "active_tasks_running",
            json!({"activeTasks": active_tasks}),
        ));
    }
    let host_update = state.host_update.clone();
    let installation = state.installation.clone();
    let started =
        tokio::task::spawn_blocking(move || host_update.request_apply(installation.as_ref()))
            .await?
            .map_err(|error| {
                refusal(
                    &format!("Suplex could not start the update: {error}"),
                    503,
                    "update_apply_failed",
                    Value::Null,
                )
            })?;
    let requested = Requested {
        requested_at: requested_at.clone(),
        from_version: before_versions.current_version.clone(),
        from_revision: before_versions.current_revision.clone(),
        target_version: target.latest_version.clone(),
        target_revision: target.latest_revision.clone(),
    };
    let progress = progress_of(&started["status"], &before_versions, Some(&requested), true);
    let outcome = result(ApplyOutcome::Started, &target, progress);
    state.with_database(|database| store(database, principal, &hash, &outcome))?;
    Ok(outcome)
}
