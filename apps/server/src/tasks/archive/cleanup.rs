//! Archive old delivered and cancelled tasks when a person asks, to free disk
//! space. Cleanup selects tasks with the same last-activity definition as
//! [`automatic`](super::automatic), then archives each one through
//! [`archive_task`]. It never discards files: a dirty worktree stays and the
//! task counts as skipped.
//!
//! Cleanup reads free space, task state, and access from the filesystem and
//! the database when it runs. It does not depend on a health snapshot or on a
//! storage alert. Orphaned worktree directories without a task are not
//! removed: Suplex cannot prove that no person or tool uses them.

use std::{
    collections::HashMap,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::{
    http::contracts::typed::storage::{StorageCleanupPreview, StorageCleanupResponse},
    identity::{audit, companies},
    platform::{
        database::{DatabaseResult, OpenMode, SuplexDatabase},
        environment_settings,
        health::StorageObservation,
    },
    runtimes::process::inspect_process,
    shared::time::rfc3339_millis,
    tasks::{
        TaskError,
        archive::{
            automatic::{LAST_ACTIVITY, cutoff},
            operations::{self, ArchiveOutcome, archive_task},
        },
        commands,
        control::TaskStatus,
        repository::TaskRecord,
    },
};

/// The most tasks one cleanup reads. A later cleanup continues with the rest.
const MAX_CLEANUP_TASKS: i64 = 500;
/// Worktree size measurement stops after this time or this many entries.
const SIZE_TIME_LIMIT: Duration = Duration::from_secs(2);
const SIZE_ENTRY_LIMIT: usize = 200_000;
/// The audit action of the cleanup summary. Its metadata keeps the idempotency key.
pub const CLEANUP_AUDIT_ACTION: &str = "storage_cleanup";

/// Which tasks a cleanup selects.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupParameters {
    pub older_than_days: i64,
    pub include_cancelled: bool,
}

/// The roots whose free space cleanup reports.
#[derive(Clone, Debug, Default)]
pub struct StorageRoots {
    pub worktree: Option<PathBuf>,
    pub artifact: Option<PathBuf>,
}

impl StorageRoots {
    fn observe(&self, database: &SuplexDatabase, database_path: &Path) -> StorageObservation {
        let minimum_gb = environment_settings::read(database)
            .ok()
            .map(|settings| settings.min_free_disk_gb);
        StorageObservation::observe(
            self.worktree.as_deref(),
            self.artifact.as_deref(),
            minimum_gb,
            Some(database_path),
        )
    }
}

#[derive(Clone, Debug)]
struct Candidate {
    id: String,
    status: TaskStatus,
    worktree: Option<PathBuf>,
}

fn selected_status(status: TaskStatus, include_cancelled: bool) -> bool {
    status == TaskStatus::Delivered || include_cancelled && status == TaskStatus::Cancelled
}

/// Delivered, and optionally cancelled, unarchived tasks that the user can
/// edit and whose last activity is before `cutoff`, oldest first.
fn candidates(
    database: &SuplexDatabase,
    user_id: &str,
    cutoff: &str,
    include_cancelled: bool,
) -> DatabaseResult<Vec<Candidate>> {
    let mut statement = database.connection().prepare(&format!(
        "SELECT t.id, t.company_id, c.status, json_extract(t.configuration_json, '$.worktreeRoot') FROM suplex_task_controls c JOIN suplex_tasks t ON t.id = c.task_id WHERE (c.status = 'delivered' OR (?2 AND c.status = 'cancelled')) AND t.archived_at IS NULL AND {LAST_ACTIVITY} < ?1 ORDER BY {LAST_ACTIVITY}, t.id LIMIT ?3"
    ))?;
    let rows = statement
        .query_map(
            params![cutoff, include_cancelled, MAX_CLEANUP_TASKS],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, TaskStatus>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    // Cleanup uses the member's own archive authority, so it skips companies
    // the member cannot edit.
    let mut editable = HashMap::new();
    let mut selected = Vec::new();
    for (id, company_id, status, worktree_root) in rows {
        let can_edit = match editable.get(&company_id) {
            Some(can_edit) => *can_edit,
            None => {
                let can_edit =
                    companies::require_company_edit(database, user_id, &company_id).is_ok();
                editable.insert(company_id, can_edit);
                can_edit
            }
        };
        if can_edit {
            let worktree = worktree_root
                .filter(|root| !root.is_empty())
                .map(|root| Path::new(&root).join(&id));
            selected.push(Candidate {
                id,
                status,
                worktree,
            });
        }
    }
    Ok(selected)
}

/// Archive calls this at each step. A task that a person starts, changes, or
/// archives during the cleanup, or whose company access changes, stays.
fn still_eligible(
    database: &SuplexDatabase,
    user_id: &str,
    task: &TaskRecord,
    cutoff: &str,
    include_cancelled: bool,
) -> DatabaseResult<()> {
    companies::require_company_edit(database, user_id, &task.company_id)?;
    let eligible = selected_status(task.status, include_cancelled)
        && database
            .connection()
            .query_row(
                &format!(
                    "SELECT 1 FROM suplex_task_controls c JOIN suplex_tasks t ON t.id = c.task_id WHERE t.id = ?1 AND (c.status = 'delivered' OR (?3 AND c.status = 'cancelled')) AND t.archived_at IS NULL AND {LAST_ACTIVITY} < ?2"
                ),
                params![task.id, cutoff, include_cancelled],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
    if eligible {
        Ok(())
    } else {
        Err(TaskError::Failure {
            message: "The task is no longer ready for cleanup".into(),
            status: 409,
            code: "illegal_command",
        }
        .into())
    }
}

/// An archive or a session operation that is active now makes archive refuse the task.
fn busy(database: &SuplexDatabase, task_id: &str) -> DatabaseResult<bool> {
    if operations::in_progress(task_id) {
        return Ok(true);
    }
    let mut statement = database.connection().prepare(
        "SELECT launch_owner_pid, launch_owner_start_time FROM suplex_task_sessions WHERE task_id = ?1 AND launch_owner_pid IS NOT NULL AND launch_owner_start_time IS NOT NULL",
    )?;
    let owners = statement
        .query_map([task_id], |row| {
            Ok((row.get::<_, u32>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(owners.into_iter().any(|(pid, start_time)| {
        inspect_process(pid).is_some_and(|owner| owner.start_time == start_time)
    }))
}

/// A shared limit for one size measurement.
struct SizeBudget {
    deadline: Instant,
    entries: usize,
    complete: bool,
}

impl SizeBudget {
    fn new() -> Self {
        Self {
            deadline: Instant::now() + SIZE_TIME_LIMIT,
            entries: SIZE_ENTRY_LIMIT,
            complete: true,
        }
    }

    fn take(&mut self) -> bool {
        if self.entries == 0 || Instant::now() >= self.deadline {
            self.complete = false;
            return false;
        }
        self.entries -= 1;
        true
    }
}

/// The disk blocks under `path`, without following symbolic links.
fn directory_bytes(path: &Path, budget: &mut SizeBudget) -> u64 {
    let mut total = 0_u64;
    let mut pending = vec![path.to_path_buf()];
    while let Some(next) = pending.pop() {
        if !budget.take() {
            break;
        }
        let Ok(metadata) = std::fs::symlink_metadata(&next) else {
            continue;
        };
        total = total.saturating_add(metadata.blocks().saturating_mul(512));
        if metadata.is_dir()
            && let Ok(entries) = std::fs::read_dir(&next)
        {
            pending.extend(entries.filter_map(|entry| entry.ok().map(|entry| entry.path())));
        }
    }
    total
}

fn parameters_cutoff(parameters: CleanupParameters, now: DateTime<Utc>) -> Option<String> {
    // The request contract keeps days at 1 or more.
    cutoff(parameters.older_than_days.max(1), now)
}

/// What a cleanup with `parameters` would archive now. Blocking: it measures directories.
pub fn preview(
    database_path: &Path,
    roots: &StorageRoots,
    user_id: &str,
    parameters: CleanupParameters,
    now: DateTime<Utc>,
) -> DatabaseResult<StorageCleanupPreview> {
    let database = SuplexDatabase::open(database_path, OpenMode::ReadOnly)?;
    let selected = match parameters_cutoff(parameters, now) {
        Some(cutoff) => candidates(&database, user_id, &cutoff, parameters.include_cancelled)?,
        None => Vec::new(),
    };
    let mut budget = SizeBudget::new();
    let mut preview = StorageCleanupPreview {
        older_than_days: parameters.older_than_days,
        include_cancelled: parameters.include_cancelled,
        eligible_count: selected.len() as u64,
        delivered_count: 0,
        cancelled_count: 0,
        skipped_count: 0,
        estimated_reclaimable_bytes: 0,
        estimate_complete: true,
        free_bytes: None,
        min_free_bytes: 0,
    };
    for candidate in &selected {
        if candidate.status == TaskStatus::Cancelled {
            preview.cancelled_count += 1;
        } else {
            preview.delivered_count += 1;
        }
        if busy(&database, &candidate.id)? {
            preview.skipped_count += 1;
            continue;
        }
        if let Some(worktree) = &candidate.worktree {
            preview.estimated_reclaimable_bytes = preview
                .estimated_reclaimable_bytes
                .saturating_add(directory_bytes(worktree, &mut budget));
        }
    }
    preview.estimate_complete = budget.complete;
    let storage = roots.observe(&database, database_path);
    preview.free_bytes = storage.free_bytes();
    preview.min_free_bytes = storage.min_free_bytes();
    Ok(preview)
}

/// The summary audit metadata. It is also the idempotency record.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CleanupRecord {
    idempotency_key: String,
    #[serde(flatten)]
    parameters: CleanupParameters,
    archived_task_ids: Vec<String>,
    skipped_task_ids: Vec<String>,
    failed_task_ids: Vec<String>,
    result: StorageCleanupResponse,
}

/// The cleanup that `user_id` already ran with `key`, if any.
fn previous(
    database: &SuplexDatabase,
    user_id: &str,
    key: &str,
) -> DatabaseResult<Option<CleanupRecord>> {
    let metadata: Option<String> = database
        .connection()
        .query_row(
            "SELECT metadata_json FROM suplex_audit_events WHERE action = ?1 AND actor_user_id = ?2 AND json_extract(metadata_json, '$.idempotencyKey') = ?3 ORDER BY rowid DESC LIMIT 1",
            params![CLEANUP_AUDIT_ACTION, user_id, key],
            |row| row.get(0),
        )
        .optional()?;
    Ok(match metadata {
        Some(metadata) => Some(serde_json::from_str(&metadata)?),
        None => None,
    })
}

/// One cleanup at a time, so a repeated key waits and then reads the first result.
static CLEANUP: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// What one cleanup changed, and the tasks it archived.
#[derive(Clone, Debug)]
pub struct CleanupOutcome {
    pub response: StorageCleanupResponse,
    pub archived_task_ids: Vec<String>,
    /// False when the result comes from an earlier request with the same key.
    pub ran: bool,
}

/// Archive the selected tasks, oldest first, as `user_id`. A key that the
/// user already sent with the same parameters returns the first result; with
/// other parameters it is a conflict.
pub async fn run(
    database_path: &Path,
    roots: &StorageRoots,
    user_id: &str,
    parameters: CleanupParameters,
    idempotency_key: &str,
    now: DateTime<Utc>,
) -> DatabaseResult<CleanupOutcome> {
    let _cleanup = CLEANUP.lock().await;
    let (cutoff, selected) = {
        let database = SuplexDatabase::open(database_path, OpenMode::ReadOnly)?;
        if let Some(record) = previous(&database, user_id, idempotency_key)? {
            if record.parameters != parameters {
                return Err(TaskError::Conflict.into());
            }
            return Ok(CleanupOutcome {
                response: record.result,
                archived_task_ids: record.archived_task_ids,
                ran: false,
            });
        }
        let Some(cutoff) = parameters_cutoff(parameters, now) else {
            return Err(TaskError::Failure {
                message: "The number of days is not valid".into(),
                status: 400,
                code: "invalid_request",
            }
            .into());
        };
        let selected = candidates(&database, user_id, &cutoff, parameters.include_cancelled)?;
        (cutoff, selected)
    };
    let authority = |database: &SuplexDatabase, task: &TaskRecord| {
        still_eligible(
            database,
            user_id,
            task,
            &cutoff,
            parameters.include_cancelled,
        )
    };
    let mut archived = Vec::new();
    let mut skipped = Vec::new();
    let mut failed = Vec::new();
    let mut reclaimed = 0_u64;
    for candidate in selected {
        // Measure before archive removes the worktree.
        let size = match candidate.worktree.clone() {
            Some(worktree) => tokio::task::spawn_blocking(move || {
                directory_bytes(&worktree, &mut SizeBudget::new())
            })
            .await
            .unwrap_or(0),
            None => 0,
        };
        // Never discard files: a dirty worktree returns its paths and stays.
        match archive_task(database_path, &authority, &candidate.id, false).await {
            Ok(ArchiveOutcome::Archived(task)) => {
                if let Err(error) = record_archive(database_path, user_id, &task) {
                    eprintln!("Task {} cleanup archive was not audited: {error}", task.id);
                }
                reclaimed = reclaimed.saturating_add(size);
                archived.push(candidate.id);
            }
            Ok(ArchiveOutcome::ConfirmationRequired(_)) => skipped.push(candidate.id),
            Err(error) => {
                eprintln!("Task {} cleanup archive failed: {error}", candidate.id);
                failed.push(candidate.id);
            }
        }
    }
    let path = database_path.to_path_buf();
    let roots = roots.clone();
    let storage = tokio::task::spawn_blocking(move || -> DatabaseResult<StorageObservation> {
        let database = SuplexDatabase::open(&path, OpenMode::ReadWrite)?;
        checkpoint(&database);
        Ok(roots.observe(&database, &path))
    })
    .await
    .map_err(|_| TaskError::internal("Storage could not be measured"))??;
    let response = StorageCleanupResponse {
        archived_count: archived.len() as u64,
        skipped_count: skipped.len() as u64,
        failed_count: failed.len() as u64,
        reclaimed_bytes: reclaimed,
        free_bytes_after: storage.free_bytes(),
        health_status: storage.status(),
    };
    let record = CleanupRecord {
        idempotency_key: idempotency_key.to_owned(),
        parameters,
        archived_task_ids: archived.clone(),
        skipped_task_ids: skipped,
        failed_task_ids: failed,
        result: response.clone(),
    };
    let database = SuplexDatabase::open(database_path, OpenMode::ReadWrite)?;
    audit::record(
        &database,
        &audit::AuditEvent {
            id: &format!("audit_{}", uuid::Uuid::new_v4().simple()),
            actor_user_id: Some(user_id),
            actor_agent_id: None,
            action: CLEANUP_AUDIT_ACTION,
            target_user_id: None,
            company_id: None,
            metadata_json: &serde_json::to_string(&record)?,
            created_at: &rfc3339_millis(Utc::now()),
        },
    )?;
    Ok(CleanupOutcome {
        response,
        archived_task_ids: archived,
        ran: true,
    })
}

fn record_archive(database_path: &Path, user_id: &str, task: &TaskRecord) -> DatabaseResult<()> {
    let database = SuplexDatabase::open(database_path, OpenMode::ReadWrite)?;
    commands::audit(&database, user_id, "task_archived", task, Utc::now())
}

/// Return the space of the database log to the filesystem. A busy reader can
/// keep the log; that is not an error for cleanup.
fn checkpoint(database: &SuplexDatabase) {
    if let Err(error) =
        database
            .connection()
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
    {
        eprintln!("Storage cleanup could not checkpoint the database log: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::{
        archive::automatic::tests::{OLD, fixture},
        repository,
    };
    use std::fs;

    fn parameters(older_than_days: i64, include_cancelled: bool) -> CleanupParameters {
        CleanupParameters {
            older_than_days,
            include_cancelled,
        }
    }

    fn audits(database_path: &Path, action: &str) -> Vec<(Option<String>, String)> {
        let database = SuplexDatabase::open(database_path, OpenMode::ReadOnly).unwrap();
        let mut statement = database
            .connection()
            .prepare("SELECT actor_user_id, metadata_json FROM suplex_audit_events WHERE action = ?1 ORDER BY rowid")
            .unwrap();
        statement
            .query_map([action], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    }

    #[tokio::test]
    async fn cleanup_archives_old_finished_tasks_oldest_first_and_keeps_dirty_files() {
        let fixture = fixture();
        let roots = StorageRoots {
            worktree: Some(fixture.base.clone()),
            artifact: Some(fixture.base.join("artifacts")),
        };
        let (cancelled, cancelled_path) = fixture.task(
            "cancelled",
            "cancelled",
            Some("2025-11-01T00:00:00.000Z"),
            true,
        );
        let (dirty, dirty_path) =
            fixture.task("dirty", "delivered", Some("2025-12-01T00:00:00.000Z"), true);
        fs::write(dirty_path.join("draft.txt"), "keep\n").unwrap();
        let (delivered, delivered_path) = fixture.task("delivered", "delivered", Some(OLD), true);
        let (recent, recent_path) = fixture.task("recent", "delivered", None, true);
        let (recent_cancelled, _) = fixture.task("recent-cancelled", "cancelled", None, false);
        let mut unfinished = Vec::new();
        for status in ["backlog", "queued", "active", "waiting_human"] {
            unfinished.push(fixture.task(status, status, Some(OLD), true));
        }
        let (archived, _) = fixture.task("archived", "delivered", Some(OLD), false);
        let database = SuplexDatabase::open(&fixture.database_path, OpenMode::ReadWrite).unwrap();
        database
            .connection()
            .execute(
                "UPDATE suplex_tasks SET archived_at = ?1, updated_at = ?1 WHERE id = ?2",
                params![OLD, archived],
            )
            .unwrap();
        drop(database);
        let now = Utc::now();

        // The preview counts what each setting selects, without changing anything.
        let without = preview(
            &fixture.database_path,
            &roots,
            &fixture.user_id,
            parameters(30, false),
            now,
        )
        .unwrap();
        assert_eq!(
            (
                without.eligible_count,
                without.delivered_count,
                without.cancelled_count,
                without.skipped_count
            ),
            (2, 2, 0, 0)
        );
        assert!(without.estimated_reclaimable_bytes > 0);
        assert!(without.estimate_complete);
        assert!(without.free_bytes.is_some());
        let with = preview(
            &fixture.database_path,
            &roots,
            &fixture.user_id,
            parameters(30, true),
            now,
        )
        .unwrap();
        assert_eq!(
            (
                with.eligible_count,
                with.delivered_count,
                with.cancelled_count
            ),
            (3, 2, 1)
        );
        assert!(with.estimated_reclaimable_bytes > without.estimated_reclaimable_bytes);
        assert!(delivered_path.exists());

        // Without cancelled tasks: the dirty task is skipped and keeps its files.
        let first = run(
            &fixture.database_path,
            &roots,
            &fixture.user_id,
            parameters(30, false),
            "cleanup-one",
            now,
        )
        .await
        .unwrap();
        assert!(first.ran);
        assert_eq!(first.archived_task_ids, std::slice::from_ref(&delivered));
        assert_eq!(
            (
                first.response.archived_count,
                first.response.skipped_count,
                first.response.failed_count
            ),
            (1, 1, 0)
        );
        assert!(first.response.reclaimed_bytes > 0);
        assert!(first.response.free_bytes_after.is_some());
        assert!(fixture.archived_at(&delivered).is_some());
        assert!(!delivered_path.exists());
        assert!(fixture.archived_at(&cancelled).is_none());
        assert!(cancelled_path.exists());
        assert!(fixture.archived_at(&dirty).is_none());
        assert_eq!(
            fs::read_to_string(dirty_path.join("draft.txt")).unwrap(),
            "keep\n"
        );

        // The same key returns the first result and does not run again.
        let replay = run(
            &fixture.database_path,
            &roots,
            &fixture.user_id,
            parameters(30, false),
            "cleanup-one",
            now,
        )
        .await
        .unwrap();
        assert!(!replay.ran);
        assert_eq!(replay.response, first.response);
        assert_eq!(
            audits(&fixture.database_path, CLEANUP_AUDIT_ACTION).len(),
            1
        );
        // The same key with other parameters is a conflict.
        let conflict = run(
            &fixture.database_path,
            &roots,
            &fixture.user_id,
            parameters(30, true),
            "cleanup-one",
            now,
        )
        .await
        .unwrap_err();
        assert!(matches!(conflict.downcast_ref(), Some(TaskError::Conflict)));
        assert!(fixture.archived_at(&cancelled).is_none());

        // With cancelled tasks, oldest first.
        let second = run(
            &fixture.database_path,
            &roots,
            &fixture.user_id,
            parameters(30, true),
            "cleanup-two",
            now,
        )
        .await
        .unwrap();
        assert_eq!(second.archived_task_ids, std::slice::from_ref(&cancelled));
        assert_eq!(
            (
                second.response.archived_count,
                second.response.skipped_count
            ),
            (1, 1)
        );
        assert!(!cancelled_path.exists());

        // Unfinished, recent, and already archived tasks stay as they are.
        assert!(fixture.archived_at(&recent).is_none());
        assert!(recent_path.exists());
        assert!(fixture.archived_at(&recent_cancelled).is_none());
        for (id, path) in &unfinished {
            assert!(fixture.archived_at(id).is_none());
            assert!(path.exists());
        }
        assert_eq!(fixture.archived_at(&archived).as_deref(), Some(OLD));
        assert!(dirty_path.join("draft.txt").exists());

        // Each archive names the person, and each cleanup records its parameters and tasks.
        let archives = audits(&fixture.database_path, "task_archived");
        assert_eq!(archives.len(), 2);
        assert!(
            archives
                .iter()
                .all(|(actor, _)| actor.as_deref() == Some(fixture.user_id.as_str()))
        );
        let database = SuplexDatabase::open(&fixture.database_path, OpenMode::ReadOnly).unwrap();
        let actions = crate::http::routes::task_reads::task_actions(&database, &delivered).unwrap();
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].actor_name, "Operator");
        drop(database);
        let summaries = audits(&fixture.database_path, CLEANUP_AUDIT_ACTION);
        assert_eq!(summaries.len(), 2);
        let (actor, metadata) = &summaries[1];
        assert_eq!(actor.as_deref(), Some(fixture.user_id.as_str()));
        let metadata: serde_json::Value = serde_json::from_str(metadata).unwrap();
        assert_eq!(metadata["idempotencyKey"], "cleanup-two");
        assert_eq!(metadata["olderThanDays"], 30);
        assert_eq!(metadata["includeCancelled"], true);
        assert_eq!(metadata["archivedTaskIds"], serde_json::json!([cancelled]));
        assert_eq!(metadata["skippedTaskIds"], serde_json::json!([dirty]));
        assert_eq!(metadata["result"]["archivedCount"], 1);
        fs::remove_dir_all(fixture.base).unwrap();
    }

    #[tokio::test]
    async fn cleanup_uses_the_member_archive_authority() {
        let fixture = fixture();
        let (task, path) = fixture.task("member", "delivered", Some(OLD), true);
        let now = rfc3339_millis(Utc::now());
        let database = SuplexDatabase::open(&fixture.database_path, OpenMode::ReadWrite).unwrap();
        database.connection().execute("INSERT INTO suplex_users (id, display_name, username, role, status, created_at, updated_at, identity_version) VALUES ('cleanup_member', 'Member', 'user_v1_cleanup_member', 'member', 'active', ?1, ?1, 1)", [&now]).unwrap();
        drop(database);
        let roots = StorageRoots::default();
        let count = || {
            preview(
                &fixture.database_path,
                &roots,
                "cleanup_member",
                parameters(30, true),
                Utc::now(),
            )
            .unwrap()
            .eligible_count
        };
        // A member who cannot see the company, or can only read it, archives nothing.
        assert_eq!(count(), 0);
        let database = SuplexDatabase::open(&fixture.database_path, OpenMode::ReadWrite).unwrap();
        database.connection().execute("INSERT INTO suplex_memberships (company_id, user_id, access, created_at) VALUES ('auto_company', 'cleanup_member', 'read', ?1)", [&now]).unwrap();
        drop(database);
        assert_eq!(count(), 0);
        let outcome = run(
            &fixture.database_path,
            &roots,
            "cleanup_member",
            parameters(30, true),
            "member-read",
            Utc::now(),
        )
        .await
        .unwrap();
        assert_eq!(outcome.response.archived_count, 0);
        assert!(path.exists());
        // With edit access, the member archives the task.
        let database = SuplexDatabase::open(&fixture.database_path, OpenMode::ReadWrite).unwrap();
        database
            .connection()
            .execute(
                "UPDATE suplex_memberships SET access = 'edit' WHERE user_id = 'cleanup_member'",
                [],
            )
            .unwrap();
        drop(database);
        assert_eq!(count(), 1);
        let outcome = run(
            &fixture.database_path,
            &roots,
            "cleanup_member",
            parameters(30, true),
            "member-edit",
            Utc::now(),
        )
        .await
        .unwrap();
        assert_eq!(outcome.archived_task_ids, std::slice::from_ref(&task));
        assert!(fixture.archived_at(&task).is_some());
        let archives = audits(&fixture.database_path, "task_archived");
        assert_eq!(archives[0].0.as_deref(), Some("cleanup_member"));
        fs::remove_dir_all(fixture.base).unwrap();
    }

    #[tokio::test]
    async fn a_task_that_changes_or_has_an_active_operation_is_not_archived() {
        let fixture = fixture();
        let (task, path) = fixture.task("changed", "cancelled", Some(OLD), true);
        let cutoff = cutoff(30, Utc::now()).unwrap();
        let database = SuplexDatabase::open(&fixture.database_path, OpenMode::ReadWrite).unwrap();
        let record = repository::task_by_id(&database, &task).unwrap().unwrap();
        assert!(still_eligible(&database, &fixture.user_id, &record, &cutoff, true).is_ok());
        // A cancelled task is not selected when cancelled tasks are off.
        assert!(still_eligible(&database, &fixture.user_id, &record, &cutoff, false).is_err());
        // A person moves the task back to the backlog after the selection.
        database
            .connection()
            .execute(
                "UPDATE suplex_task_controls SET status = 'backlog' WHERE task_id = ?1",
                [&task],
            )
            .unwrap();
        let record = repository::task_by_id(&database, &task).unwrap().unwrap();
        assert!(still_eligible(&database, &fixture.user_id, &record, &cutoff, true).is_err());
        drop(database);

        // An active session operation: preview counts it as skipped and cleanup fails it.
        let (busy_task, busy_path) = fixture.task("busy", "delivered", Some(OLD), true);
        let owner = inspect_process(std::process::id()).unwrap();
        let database = SuplexDatabase::open(&fixture.database_path, OpenMode::ReadWrite).unwrap();
        database.connection().execute("INSERT INTO suplex_task_sessions (id,task_id,kind,generation,is_current,lifecycle,created_at,updated_at,launch_owner_pid,launch_owner_start_time) VALUES ('cleanup_busy_session',?1,'root',1,1,'reserved',?2,?2,?3,?4)", params![busy_task, OLD, owner.pid, owner.start_time]).unwrap();
        drop(database);
        let roots = StorageRoots::default();
        let preview = preview(
            &fixture.database_path,
            &roots,
            &fixture.user_id,
            parameters(30, true),
            Utc::now(),
        )
        .unwrap();
        assert_eq!((preview.eligible_count, preview.skipped_count), (1, 1));
        let outcome = run(
            &fixture.database_path,
            &roots,
            &fixture.user_id,
            parameters(30, true),
            "busy",
            Utc::now(),
        )
        .await
        .unwrap();
        assert_eq!(
            (
                outcome.response.archived_count,
                outcome.response.failed_count
            ),
            (0, 1)
        );
        assert!(fixture.archived_at(&busy_task).is_none());
        assert!(busy_path.exists());
        assert!(path.exists());
        fs::remove_dir_all(fixture.base).unwrap();
    }

    #[test]
    fn size_measurement_stops_at_its_limit() {
        let root =
            std::env::temp_dir().join(format!("suplex-cleanup-size-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join("nested")).unwrap();
        fs::write(root.join("nested/file.bin"), vec![7_u8; 64 * 1024]).unwrap();
        let mut budget = SizeBudget::new();
        assert!(directory_bytes(&root, &mut budget) >= 64 * 1024);
        assert!(budget.complete);
        let mut budget = SizeBudget::new();
        budget.entries = 1;
        directory_bytes(&root, &mut budget);
        assert!(!budget.complete);
        fs::remove_dir_all(root).unwrap();
    }
}
