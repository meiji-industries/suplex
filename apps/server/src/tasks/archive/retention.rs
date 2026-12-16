//! Retain analytics while reclaiming disk space from expired archived tasks:
//! prune runtime directories, roll up per-message usage rows into per-session
//! summaries, backfill legacy large turn payloads with zstd compression, and
//! run bounded non-blocking SQLite maintenance.

use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params, types::ValueRef};
use tokio::sync::watch;

use crate::{
    coordination::persistence::{TURN_TEXT_COMPRESSION_THRESHOLD, compress_turn_text},
    integrations::herdr::Herdr,
    platform::{
        database::{DatabaseResult, OpenMode, SuplexDatabase},
        environment_settings,
    },
    runtimes::{
        native as session_reader, process::inspect_process, task_harness::ReaderSession,
        task_harness_registry,
    },
    shared::{hash::sha256_hex, time::rfc3339_millis},
    tasks::{
        analytics::{self, CacheTokens, TaskUsage, Tokens},
        archive::{automatic::cutoff, operations},
        preparation,
    },
    terminals::host::HostTerminals,
};

/// Maximum expired archived tasks processed in one retention pass.
pub const MAX_RETENTION_TASKS_PER_PASS: usize = 100;
/// Maximum orphan or leftover runtime directories pruned in one pass.
const MAX_ORPHAN_DIRS_PER_PASS: usize = 500;
/// Maximum legacy uncompressed turn rows compacted in one pass.
const MAX_BACKFILL_TURNS_PER_PASS: i64 = 200;
/// Number of turn rows updated per short write transaction during backfill.
const BACKFILL_TX_BATCH: usize = 25;
/// Minimum age of an orphan runtime directory and its immediate children before removal.
const ORPHAN_GRACE: Duration = Duration::from_secs(24 * 60 * 60);
/// Pages reclaimed per incremental vacuum step when `auto_vacuum = INCREMENTAL`.
const INCREMENTAL_VACUUM_PAGES: u32 = 500;
/// Prefix identifying rolled-up usage rows in `suplex_task_usage.message_id`.
pub const ROLLUP_MESSAGE_PREFIX: &str = "rollup:";

/// Summary of work performed by one retention pass.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RetentionReport {
    pub swept_tasks: Vec<String>,
    pub skipped_tasks: Vec<String>,
    pub pruned_dirs: usize,
    pub pruned_orphan_dirs: usize,
    pub rolled_up_usage_rows: usize,
    pub compacted_turns: usize,
}

/// Session fields required to verify live ownership and prune session runtime dirs.
struct TaskSessionInfo {
    id: String,
    launch_owner_pid: Option<u32>,
    launch_owner_start_time: Option<String>,
    native_session_id: Option<String>,
    instance_home_directory: Option<String>,
}

/// Live-owner observations shared across one retention pass.
struct SweepContext<'a> {
    database_path: &'a Path,
    host_terminals: &'a HostTerminals,
    live_herdr_tasks: &'a HashSet<String>,
    shutdown: &'a watch::Receiver<bool>,
}

/// Run one retention pass using the default Herdr client.
pub async fn sweep(
    database_path: &Path,
    host_terminals: &HostTerminals,
    shutdown: &watch::Receiver<bool>,
    now: DateTime<Utc>,
) -> DatabaseResult<RetentionReport> {
    sweep_with_herdr(
        database_path,
        host_terminals,
        &Herdr::default(),
        shutdown,
        now,
    )
    .await
}

/// Run one retention pass with an explicit Herdr client (used by tests).
pub(crate) async fn sweep_with_herdr(
    database_path: &Path,
    host_terminals: &HostTerminals,
    herdr: &Herdr,
    shutdown: &watch::Receiver<bool>,
    now: DateTime<Utc>,
) -> DatabaseResult<RetentionReport> {
    let mut report = RetentionReport::default();
    if *shutdown.borrow() {
        return Ok(report);
    }

    let (cutoff_iso, candidates) = {
        let database = SuplexDatabase::open(database_path, OpenMode::ReadOnly)?;
        let days = environment_settings::read(&database)?.archive_retention_days;
        let Some(cutoff_iso) = cutoff(days, now) else {
            return Ok(report);
        };
        let candidates = expired_archived_candidates(&database, &cutoff_iso)?;
        (cutoff_iso, candidates)
    };

    let live_herdr_tasks = {
        let herdr = herdr.clone();
        tokio::task::spawn_blocking(move || live_herdr_task_ids(&herdr))
            .await
            .unwrap_or_default()
    };
    let context = SweepContext {
        database_path,
        host_terminals,
        live_herdr_tasks: &live_herdr_tasks,
        shutdown,
    };
    let now_iso = rfc3339_millis(now);

    for task_id in candidates {
        if *shutdown.borrow() {
            break;
        }
        let Some(sessions) = check_task_safe_to_sweep(&context, &task_id).await? else {
            report.skipped_tasks.push(task_id);
            continue;
        };
        let mut database = SuplexDatabase::open(database_path, OpenMode::ReadWrite)?;
        let outcome = database.transaction(true, |database| {
            let eligible = is_task_expired_and_unswept(database, &task_id, &cutoff_iso)?;
            if !eligible {
                return Ok(None);
            }
            let rolled_up = rollup_task_usage(database, &task_id, &now_iso)?;
            database.connection().execute(
                "UPDATE suplex_tasks SET retention_swept_at = ?1 WHERE id = ?2",
                params![now_iso, task_id],
            )?;
            Ok(Some(rolled_up))
        })?;
        drop(database);

        let Some(rolled_up) = outcome else {
            report.skipped_tasks.push(task_id);
            continue;
        };
        report.rolled_up_usage_rows += rolled_up;
        report.pruned_dirs += prune_task_runtime_dirs(database_path, &task_id, &sessions);
        report.swept_tasks.push(task_id);
    }

    if !*shutdown.borrow() {
        prune_orphan_and_leftover_dirs(&context, now, &mut report).await?;
    }

    if !*shutdown.borrow() {
        report.compacted_turns = backfill_legacy_turn_payloads(database_path, shutdown)?;
    }

    if (report.rolled_up_usage_rows > 0 || report.compacted_turns > 0) && !*shutdown.borrow() {
        let database = SuplexDatabase::open(database_path, OpenMode::ReadWrite)?;
        if let Err(error) = database.incremental_vacuum(INCREMENTAL_VACUUM_PAGES) {
            eprintln!("Retention incremental_vacuum failed: {error}");
        }
        if let Err(error) = database.wal_checkpoint_passive() {
            eprintln!("Retention wal_checkpoint failed: {error}");
        }
    }

    Ok(report)
}

fn expired_archived_candidates(
    database: &SuplexDatabase,
    cutoff_iso: &str,
) -> DatabaseResult<Vec<String>> {
    let mut statement = database.connection().prepare(
        "SELECT t.id FROM suplex_tasks t JOIN suplex_task_controls c ON c.task_id = t.id WHERE t.archived_at IS NOT NULL AND t.archived_at < ?1 AND t.retention_swept_at IS NULL AND c.status NOT IN ('active', 'waiting_human', 'queued') ORDER BY t.archived_at, t.id LIMIT ?2",
    )?;
    Ok(statement
        .query_map(
            params![cutoff_iso, MAX_RETENTION_TASKS_PER_PASS as i64],
            |row| row.get(0),
        )?
        .collect::<rusqlite::Result<Vec<String>>>()?)
}

fn is_task_expired_and_unswept(
    database: &SuplexDatabase,
    task_id: &str,
    cutoff_iso: &str,
) -> DatabaseResult<bool> {
    Ok(database
        .connection()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM suplex_tasks t JOIN suplex_task_controls c ON c.task_id = t.id WHERE t.id = ?1 AND t.archived_at IS NOT NULL AND t.archived_at < ?2 AND t.retention_swept_at IS NULL AND c.status NOT IN ('active', 'waiting_human', 'queued'))",
            params![task_id, cutoff_iso],
            |row| row.get(0),
        )?)
}

fn load_task_sessions(
    database: &SuplexDatabase,
    task_id: &str,
) -> DatabaseResult<Vec<TaskSessionInfo>> {
    let mut statement = database.connection().prepare(
        "SELECT id, launch_owner_pid, launch_owner_start_time, native_session_id, json_extract(profile_json, '$.instanceHomeDirectory') FROM suplex_task_sessions WHERE task_id = ?1 ORDER BY created_at, id",
    )?;
    Ok(statement
        .query_map([task_id], |row| {
            Ok(TaskSessionInfo {
                id: row.get(0)?,
                launch_owner_pid: row.get(1)?,
                launch_owner_start_time: row.get(2)?,
                native_session_id: row.get(3)?,
                instance_home_directory: row.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Best-effort Herdr live pane scan. Never blocks when Herdr is absent or unreachable.
fn live_herdr_task_ids(herdr: &Herdr) -> HashSet<String> {
    let Ok(workspaces) = herdr.list_workspaces() else {
        return HashSet::new();
    };
    let mut live = HashSet::new();
    for workspace in workspaces {
        let Ok(panes) = herdr.list_panes(&workspace.workspace_id) else {
            continue;
        };
        for pane in panes {
            if let Some(task_id) = pane.token("suplex_task_id") {
                live.insert(task_id.to_owned());
            }
        }
    }
    live
}

/// Verify authoritative live-owner state before pruning or rolling up a task.
/// Returns `Some(sessions)` when safe to sweep, or `None` if any live owner is present.
async fn check_task_safe_to_sweep(
    context: &SweepContext<'_>,
    task_id: &str,
) -> DatabaseResult<Option<Vec<TaskSessionInfo>>> {
    if operations::in_progress(task_id) {
        return Ok(None);
    }
    if preparation::task_preparation_directory(context.database_path, task_id)
        .ok()
        .is_some_and(|directory| preparation::setup_running(&directory))
    {
        return Ok(None);
    }
    if context
        .host_terminals
        .task_ids()
        .iter()
        .any(|id| id == task_id)
    {
        return Ok(None);
    }
    if context.live_herdr_tasks.contains(task_id) {
        return Ok(None);
    }

    let sessions = {
        let database = SuplexDatabase::open(context.database_path, OpenMode::ReadOnly)?;
        load_task_sessions(&database, task_id)?
    };
    for session in &sessions {
        if session_is_live(context.database_path, session).await {
            return Ok(None);
        }
    }
    Ok(Some(sessions))
}

async fn session_is_live(database_path: &Path, session: &TaskSessionInfo) -> bool {
    if let (Some(pid), Some(start_time)) = (
        session.launch_owner_pid,
        session.launch_owner_start_time.as_deref(),
    ) && inspect_process(pid)
        .as_ref()
        .is_some_and(|owner| owner.start_time == start_time)
    {
        return true;
    }
    let Ok(directory) = session_reader::session_directory(database_path, &session.id) else {
        return false;
    };
    if !is_real_dir(&directory) {
        return false;
    }
    let Some(harness) = task_harness_registry::for_session(session.native_session_id.as_deref())
    else {
        return true;
    };
    harness
        .busy(&ReaderSession {
            database_path,
            session_id: &session.id,
            native_session_id: session.native_session_id.as_deref().unwrap_or_default(),
            instance_home_directory: session.instance_home_directory.as_deref().map(Path::new),
        })
        .await
        .unwrap_or(true)
}

fn safe_runtime_id(id: &str) -> bool {
    !id.is_empty() && !id.contains('/') && !id.contains('\\') && id != "." && id != ".."
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .is_ok_and(|metadata| metadata.is_dir() && !metadata.file_type().is_symlink())
}

fn remove_real_dir_if_exists(path: &Path) -> bool {
    if !is_real_dir(path) {
        return false;
    }
    match fs::remove_dir_all(path) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            eprintln!("Retention could not remove {}: {error}", path.display());
            false
        }
    }
}

fn runtime_root(database_path: &Path) -> PathBuf {
    database_path
        .parent()
        .unwrap_or(Path::new("."))
        .join("runtime")
}

fn prune_task_runtime_dirs(
    database_path: &Path,
    task_id: &str,
    sessions: &[TaskSessionInfo],
) -> usize {
    let runtime = runtime_root(database_path);
    if !is_real_dir(&runtime) {
        return 0;
    }
    let mut removed = 0;
    if safe_runtime_id(task_id) {
        for bucket in ["task-preparation", "task-evidence"] {
            let bucket_dir = runtime.join(bucket);
            if is_real_dir(&bucket_dir) && remove_real_dir_if_exists(&bucket_dir.join(task_id)) {
                removed += 1;
            }
        }
    }
    let sessions_dir = runtime.join("task-sessions");
    if is_real_dir(&sessions_dir) {
        for session in sessions {
            if safe_runtime_id(&session.id)
                && remove_real_dir_if_exists(&sessions_dir.join(&session.id))
            {
                removed += 1;
            }
        }
    }
    removed
}

fn orphan_older_than_grace(directory: &Path, grace_cutoff: SystemTime) -> bool {
    let Ok(metadata) = fs::symlink_metadata(directory) else {
        return false;
    };
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return false;
    }
    let Ok(modified) = metadata.modified() else {
        return false;
    };
    if modified >= grace_cutoff {
        return false;
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return false;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        let Ok(child_meta) = fs::symlink_metadata(entry.path()) else {
            return false;
        };
        let Ok(child_modified) = child_meta.modified() else {
            return false;
        };
        if child_modified >= grace_cutoff {
            return false;
        }
    }
    true
}

#[derive(Clone, Copy)]
enum RuntimeBucket {
    Preparation,
    Evidence,
    Sessions,
}

impl RuntimeBucket {
    fn dir_name(&self) -> &'static str {
        match self {
            Self::Preparation => "task-preparation",
            Self::Evidence => "task-evidence",
            Self::Sessions => "task-sessions",
        }
    }
}

enum PendingRuntimeDirPrune {
    Orphan {
        bucket: RuntimeBucket,
        name: String,
        path: PathBuf,
    },
    Leftover {
        task_id: String,
        path: PathBuf,
    },
}

async fn prune_orphan_and_leftover_dirs(
    context: &SweepContext<'_>,
    now: DateTime<Utc>,
    report: &mut RetentionReport,
) -> DatabaseResult<()> {
    let runtime = runtime_root(context.database_path);
    if !is_real_dir(&runtime) {
        return Ok(());
    }
    let Some(grace_cutoff) = SystemTime::from(now).checked_sub(ORPHAN_GRACE) else {
        return Ok(());
    };
    let candidates = collect_orphan_and_leftover_candidates(context, &runtime, grace_cutoff)?;
    let mut remaining = MAX_ORPHAN_DIRS_PER_PASS;
    for candidate in candidates {
        if remaining == 0 || *context.shutdown.borrow() {
            break;
        }
        match candidate {
            PendingRuntimeDirPrune::Orphan { bucket, name, path } => {
                if is_orphan_active(context, &bucket, &name, &path) {
                    continue;
                }
                if remove_real_dir_if_exists(&path) {
                    report.pruned_orphan_dirs += 1;
                    remaining -= 1;
                }
            }
            PendingRuntimeDirPrune::Leftover { task_id, path } => {
                if check_task_safe_to_sweep(context, &task_id).await?.is_none() {
                    continue;
                }
                if remove_real_dir_if_exists(&path) {
                    report.pruned_dirs += 1;
                    remaining -= 1;
                }
            }
        }
    }
    Ok(())
}

/// Scan runtime buckets using a single `ReadOnly` database connection and prepared
/// owner lookup statements so the connection is dropped before any async safety check.
fn collect_orphan_and_leftover_candidates(
    context: &SweepContext<'_>,
    runtime: &Path,
    grace_cutoff: SystemTime,
) -> DatabaseResult<Vec<PendingRuntimeDirPrune>> {
    let database = SuplexDatabase::open(context.database_path, OpenMode::ReadOnly)?;
    let mut task_stmt = database.connection().prepare(
        "SELECT t.id, t.archived_at, t.retention_swept_at, c.status \
         FROM suplex_tasks t \
         LEFT JOIN suplex_task_controls c ON c.task_id = t.id \
         WHERE t.id = ?1",
    )?;
    let mut session_stmt = database.connection().prepare(
        "SELECT t.id, t.archived_at, t.retention_swept_at, c.status \
         FROM suplex_task_sessions s \
         JOIN suplex_tasks t ON t.id = s.task_id \
         LEFT JOIN suplex_task_controls c ON c.task_id = t.id \
         WHERE s.id = ?1",
    )?;
    let mut candidates = Vec::new();
    for bucket in [
        RuntimeBucket::Preparation,
        RuntimeBucket::Evidence,
        RuntimeBucket::Sessions,
    ] {
        if candidates.len() >= MAX_ORPHAN_DIRS_PER_PASS || *context.shutdown.borrow() {
            break;
        }
        let bucket_dir = runtime.join(bucket.dir_name());
        if !is_real_dir(&bucket_dir) {
            continue;
        }
        let Ok(entries) = fs::read_dir(&bucket_dir) else {
            continue;
        };
        for entry in entries {
            if candidates.len() >= MAX_ORPHAN_DIRS_PER_PASS || *context.shutdown.borrow() {
                break;
            }
            let Ok(entry) = entry else {
                continue;
            };
            let path = entry.path();
            if !is_real_dir(&path) {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !safe_runtime_id(&name) {
                continue;
            }
            let stmt = match bucket {
                RuntimeBucket::Preparation | RuntimeBucket::Evidence => &mut task_stmt,
                RuntimeBucket::Sessions => &mut session_stmt,
            };
            match lookup_runtime_owner(stmt, &name)? {
                RuntimeOwnerState::Orphan => {
                    if is_orphan_active(context, &bucket, &name, &path)
                        || !orphan_older_than_grace(&path, grace_cutoff)
                    {
                        continue;
                    }
                    candidates.push(PendingRuntimeDirPrune::Orphan { bucket, name, path });
                }
                RuntimeOwnerState::SweptTask(task_id) => {
                    if operations::in_progress(&task_id)
                        || context.live_herdr_tasks.contains(&task_id)
                    {
                        continue;
                    }
                    candidates.push(PendingRuntimeDirPrune::Leftover { task_id, path });
                }
                RuntimeOwnerState::Retained => {}
            }
        }
    }
    Ok(candidates)
}

enum RuntimeOwnerState {
    Orphan,
    SweptTask(String),
    Retained,
}

struct RuntimeOwnerRow {
    task_id: String,
    archived_at: Option<String>,
    retention_swept_at: Option<String>,
    status: Option<String>,
}

fn lookup_runtime_owner(
    stmt: &mut rusqlite::Statement<'_>,
    id: &str,
) -> DatabaseResult<RuntimeOwnerState> {
    let row = stmt
        .query_row([id], |row| {
            Ok(RuntimeOwnerRow {
                task_id: row.get(0)?,
                archived_at: row.get(1)?,
                retention_swept_at: row.get(2)?,
                status: row.get(3)?,
            })
        })
        .optional()?;
    let Some(owner) = row else {
        return Ok(RuntimeOwnerState::Orphan);
    };
    let inactive = !matches!(
        owner.status.as_deref(),
        Some("active" | "waiting_human" | "queued")
    );
    if owner.archived_at.is_some() && owner.retention_swept_at.is_some() && inactive {
        Ok(RuntimeOwnerState::SweptTask(owner.task_id))
    } else {
        Ok(RuntimeOwnerState::Retained)
    }
}

fn is_orphan_active(
    context: &SweepContext<'_>,
    bucket: &RuntimeBucket,
    id: &str,
    path: &Path,
) -> bool {
    if operations::in_progress(id) {
        return true;
    }
    match bucket {
        RuntimeBucket::Preparation | RuntimeBucket::Evidence => {
            preparation::setup_running(path)
                || context
                    .host_terminals
                    .task_ids()
                    .iter()
                    .any(|live| live == id)
                || context.live_herdr_tasks.contains(id)
        }
        RuntimeBucket::Sessions => false,
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct RollupKey {
    session_id: String,
    utc_day: i64,
    role: String,
    provider: String,
    model: String,
    is_unpriced: bool,
    subsidized: bool,
    is_incomplete: bool,
    has_generation_ms: bool,
}

impl RollupKey {
    fn from_entry(entry: &TaskUsage) -> Self {
        Self {
            session_id: entry.session_id.clone(),
            utc_day: (entry.started_at / 86_400_000.0).floor() as i64,
            role: entry.role.clone(),
            provider: entry.provider.clone(),
            model: entry.model.clone(),
            is_unpriced: analytics::usage_is_unpriced(entry),
            subsidized: entry.subsidized,
            is_incomplete: entry.completed_at.is_none(),
            has_generation_ms: entry.generation_ms.is_some(),
        }
    }

    fn deterministic_id(&self) -> String {
        let material = format!(
            "{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}",
            self.session_id,
            self.utc_day,
            self.role,
            self.provider,
            self.model,
            u8::from(self.is_unpriced),
            u8::from(self.subsidized),
            u8::from(self.is_incomplete),
            u8::from(self.has_generation_ms),
        );
        format!(
            "{ROLLUP_MESSAGE_PREFIX}{}",
            &sha256_hex(material.as_bytes())[..24]
        )
    }
}

fn unioned_duration_ms(intervals: &mut [(f64, f64)]) -> f64 {
    intervals.sort_by(|left, right| left.0.total_cmp(&right.0));
    let mut total = 0.0;
    let mut end = f64::NEG_INFINITY;
    for &(start, finish) in intervals.iter() {
        let finish = finish.max(start);
        total += (finish - start.max(end)).max(0.0);
        end = end.max(finish);
    }
    total
}

fn median(mut values: Vec<f64>) -> Option<f64> {
    values.sort_by(f64::total_cmp);
    let middle = values.len() / 2;
    match values.len() {
        0 => None,
        len if len % 2 == 1 => Some(values[middle]),
        _ => Some((values[middle - 1] + values[middle]) / 2.0),
    }
}

struct AggregatedBucket {
    key: RollupKey,
    min_started_at: f64,
    duration_ms: f64,
    usage: TaskUsage,
}

/// Roll up all `TaskUsage` rows belonging to one session into analytics-preserving
/// summary rows.
pub(crate) fn rollup_session_usage(entries: &[TaskUsage]) -> Vec<TaskUsage> {
    if entries.is_empty() {
        return Vec::new();
    }
    let mut groups: BTreeMap<RollupKey, Vec<&TaskUsage>> = BTreeMap::new();
    let mut all_completed_intervals = Vec::new();
    for entry in entries {
        groups
            .entry(RollupKey::from_entry(entry))
            .or_default()
            .push(entry);
        if let Some(completed) = entry.completed_at {
            all_completed_intervals.push((entry.started_at, entry.started_at.max(completed)));
        }
    }
    let session_target_duration = unioned_duration_ms(&mut all_completed_intervals).round();

    let mut completed_buckets = Vec::new();
    let mut incomplete_rows = Vec::new();

    for (key, group) in groups {
        let mut tokens = Tokens::default();
        let mut cost = 0.0;
        let mut steps = 0.0;
        let mut failed = false;
        let mut summary = false;
        let mut has_steps_source = false;
        let mut min_started_at = f64::INFINITY;
        let mut generation_ms_sum = 0.0;
        let mut first_responses = Vec::new();
        let mut bucket_intervals = Vec::new();

        for entry in &group {
            tokens.input += entry.tokens.input;
            tokens.output += entry.tokens.output;
            tokens.reasoning += entry.tokens.reasoning;
            tokens.cache.read += entry.tokens.cache.read;
            tokens.cache.write += entry.tokens.cache.write;
            cost += entry.cost;
            steps += entry.steps;
            failed |= entry.failed;
            summary |= entry.summary;
            has_steps_source |= entry.source == "steps";
            min_started_at = min_started_at.min(entry.started_at);
            if let Some(generation_ms) = entry.generation_ms {
                generation_ms_sum += generation_ms;
            }
            if let Some(first_response) = entry.first_response_ms {
                first_responses.push(first_response);
            }
            if let Some(completed) = entry.completed_at {
                bucket_intervals.push((entry.started_at, entry.started_at.max(completed)));
            }
        }

        let min_started_at = min_started_at.trunc();
        let duration_ms = if key.is_incomplete {
            0.0
        } else {
            unioned_duration_ms(&mut bucket_intervals).round()
        };
        let id = key.deterministic_id();
        let usage = TaskUsage {
            session_id: key.session_id.clone(),
            message_id: id.clone(),
            turn_id: id,
            role: key.role.clone(),
            provider: key.provider.clone(),
            model: key.model.clone(),
            started_at: min_started_at,
            completed_at: (!key.is_incomplete).then(|| (min_started_at + duration_ms).round()),
            failed,
            summary,
            steps,
            cost,
            subsidized: key.subsidized,
            tokens: Tokens {
                input: tokens.input,
                output: tokens.output,
                reasoning: tokens.reasoning,
                cache: CacheTokens {
                    read: tokens.cache.read,
                    write: tokens.cache.write,
                },
            },
            source: if has_steps_source {
                "steps".to_owned()
            } else {
                "message".to_owned()
            },
            generation_ms: key.has_generation_ms.then_some(generation_ms_sum),
            first_response_ms: median(first_responses),
        };

        if key.is_incomplete {
            incomplete_rows.push(usage);
        } else {
            completed_buckets.push(AggregatedBucket {
                key,
                min_started_at,
                duration_ms,
                usage,
            });
        }
    }

    // Place completed bucket intervals so the session's unioned duration matches
    // the exact pre-rollup union even when multiple buckets interleaved in time,
    // while keeping the earliest bucket at exact MIN(started_at) and every bucket
    // in its original UTC day with integer millisecond timestamps.
    completed_buckets.sort_by(|left, right| {
        left.min_started_at
            .total_cmp(&right.min_started_at)
            .then_with(|| left.key.cmp(&right.key))
    });
    let sum_bucket_durations: f64 = completed_buckets
        .iter()
        .map(|bucket| bucket.duration_ms)
        .sum();
    let mut remaining_excess_overlap = (sum_bucket_durations - session_target_duration).max(0.0);
    let mut cursor = f64::NEG_INFINITY;

    let mut result = Vec::with_capacity(completed_buckets.len() + incomplete_rows.len());
    for mut bucket in completed_buckets {
        let raw_start = bucket.min_started_at;
        let duration = bucket.duration_ms;
        let day_end = ((bucket.key.utc_day + 1) * 86_400_000 - 1) as f64;
        let placed_start = if raw_start >= cursor {
            raw_start
        } else {
            let naive_overlap = (cursor - raw_start).min(duration);
            let actual_overlap = naive_overlap.min(remaining_excess_overlap);
            remaining_excess_overlap = (remaining_excess_overlap - actual_overlap).max(0.0);
            (cursor - actual_overlap).min(day_end).trunc()
        };
        let placed_end = (placed_start + duration).round();
        cursor = cursor.max(placed_end);
        bucket.usage.started_at = placed_start;
        bucket.usage.completed_at = Some(placed_end);
        result.push(bucket.usage);
    }
    result.extend(incomplete_rows);
    result
}

/// Roll up all non-rolled-up `suplex_task_usage` rows for `task_id` inside an
/// open write transaction. Returns the number of replaced raw rows.
pub(crate) fn rollup_task_usage(
    database: &SuplexDatabase,
    task_id: &str,
    now_iso: &str,
) -> DatabaseResult<usize> {
    let rows = {
        let mut statement = database.connection().prepare(
            "SELECT session_id, message_id, snapshot FROM suplex_task_usage WHERE task_id = ?1 ORDER BY session_id, message_id",
        )?;
        statement
            .query_map([task_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };

    if rows.is_empty()
        || rows
            .iter()
            .all(|(_, message_id, _)| message_id.starts_with(ROLLUP_MESSAGE_PREFIX))
    {
        return Ok(0);
    }

    let mut by_session: BTreeMap<String, (bool, Vec<TaskUsage>)> = BTreeMap::new();
    for (session_id, message_id, snapshot) in rows {
        let parsed: TaskUsage = serde_json::from_str(&snapshot)?;
        let entry = by_session
            .entry(session_id)
            .or_insert_with(|| (false, Vec::new()));
        if !message_id.starts_with(ROLLUP_MESSAGE_PREFIX) {
            entry.0 = true;
        }
        entry.1.push(parsed);
    }

    let mut replaced_rows = 0;
    for (session_id, (has_raw, session_entries)) in by_session {
        if !has_raw {
            continue;
        }
        replaced_rows += session_entries.len();
        let rolled_up = rollup_session_usage(&session_entries);
        database.connection().execute(
            "DELETE FROM suplex_task_usage WHERE task_id = ?1 AND session_id = ?2",
            params![task_id, session_id],
        )?;
        for entry in rolled_up {
            database.connection().execute(
                "INSERT INTO suplex_task_usage (task_id, session_id, message_id, snapshot, observed_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    task_id,
                    entry.session_id,
                    entry.message_id,
                    analytics::js(&entry),
                    now_iso
                ],
            )?;
        }
    }
    Ok(replaced_rows)
}

/// Compress up to [`MAX_BACKFILL_TURNS_PER_PASS`] legacy uncompressed `TEXT`
/// turn payloads (largest first) in short transactions.
pub(crate) fn backfill_legacy_turn_payloads(
    database_path: &Path,
    shutdown: &watch::Receiver<bool>,
) -> DatabaseResult<usize> {
    let candidates = {
        let database = SuplexDatabase::open(database_path, OpenMode::ReadOnly)?;
        let mut statement = database.connection().prepare(
            "SELECT id FROM suplex_task_turns WHERE status IN ('completed', 'cancelled') AND ((typeof(prompt_text) = 'text' AND length(CAST(prompt_text AS BLOB)) >= ?1) OR (typeof(terminal_observation) = 'text' AND length(CAST(terminal_observation AS BLOB)) >= ?1)) ORDER BY MAX(CASE WHEN typeof(prompt_text) = 'text' THEN length(CAST(prompt_text AS BLOB)) ELSE 0 END, CASE WHEN typeof(terminal_observation) = 'text' THEN length(CAST(terminal_observation AS BLOB)) ELSE 0 END) DESC, id LIMIT ?2",
        )?;
        statement
            .query_map(
                params![
                    TURN_TEXT_COMPRESSION_THRESHOLD as i64,
                    MAX_BACKFILL_TURNS_PER_PASS
                ],
                |row| row.get::<_, String>(0),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };

    if candidates.is_empty() {
        return Ok(0);
    }

    let mut database = SuplexDatabase::open(database_path, OpenMode::ReadWrite)?;
    let mut compacted = 0;
    for chunk in candidates.chunks(BACKFILL_TX_BATCH) {
        if *shutdown.borrow() {
            break;
        }
        compacted += database.transaction(false, |database| {
            let mut batch_compacted = 0;
            for turn_id in chunk {
                let raw: Option<(Option<String>, Option<String>)> = database
                    .connection()
                    .query_row(
                        "SELECT prompt_text, terminal_observation FROM suplex_task_turns WHERE id = ?1 AND status IN ('completed', 'cancelled')",
                        [turn_id],
                        |row| {
                            let prompt = match row.get_ref(0)? {
                                ValueRef::Text(bytes) => {
                                    std::str::from_utf8(bytes).ok().map(str::to_owned)
                                }
                                ValueRef::Null
                                | ValueRef::Integer(_)
                                | ValueRef::Real(_)
                                | ValueRef::Blob(_) => None,
                            };
                            let observation = match row.get_ref(1)? {
                                ValueRef::Text(bytes) => {
                                    std::str::from_utf8(bytes).ok().map(str::to_owned)
                                }
                                ValueRef::Null
                                | ValueRef::Integer(_)
                                | ValueRef::Real(_)
                                | ValueRef::Blob(_) => None,
                            };
                            Ok((prompt, observation))
                        },
                    )
                    .optional()?;
                let Some((prompt, observation)) = raw else {
                    continue;
                };
                let mut updated = false;
                if let Some(compressed) = prompt.as_deref().and_then(compress_turn_text) {
                    let changed = database.connection().execute(
                        "UPDATE suplex_task_turns SET prompt_text = ?1 WHERE id = ?2 AND status IN ('completed', 'cancelled') AND typeof(prompt_text) = 'text'",
                        params![compressed, turn_id],
                    )?;
                    updated |= changed == 1;
                }
                if let Some(compressed) = observation.as_deref().and_then(compress_turn_text) {
                    let changed = database.connection().execute(
                        "UPDATE suplex_task_turns SET terminal_observation = ?1 WHERE id = ?2 AND status IN ('completed', 'cancelled') AND typeof(terminal_observation) = 'text'",
                        params![compressed, turn_id],
                    )?;
                    updated |= changed == 1;
                }
                if updated {
                    batch_compacted += 1;
                }
            }
            Ok(batch_compacted)
        })?;
    }
    Ok(compacted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        coordination::persistence::ZSTD_FRAME_MAGIC,
        integrations::herdr::{Pane, fake as fake_herdr},
        runtimes::{
            headless::{HeadlessTurnRecord, RecordedProcessIdentity},
            native::UsageTokens,
            task_harness::{NativeTimeline, UsageEntry},
        },
        tasks::{
            analytics::collector,
            archive::{
                automatic::tests::{Fixture, OLD, fixture},
                operations::{backlog_local_task, unarchive_local_task},
            },
            limits, response as task_response, timeline,
        },
    };
    use serde_json::json;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    fn set_mtime(path: &Path, time: SystemTime) {
        let dur = time
            .duration_since(SystemTime::UNIX_EPOCH)
            .expect("after unix epoch");
        let spec = libc::timespec {
            tv_sec: dur.as_secs() as libc::time_t,
            tv_nsec: dur.subsec_nanos() as libc::c_long,
        };
        let times = [spec, spec];
        let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
        let rc = unsafe {
            libc::utimensat(
                libc::AT_FDCWD,
                c_path.as_ptr(),
                times.as_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        assert_eq!(rc, 0, "utimensat failed for {}", path.display());
    }

    fn set_retention_days(fixture: &Fixture, days: i64) {
        let mut db = SuplexDatabase::open(&fixture.database_path, OpenMode::ReadWrite).unwrap();
        let current = environment_settings::read(&db).unwrap();
        environment_settings::update(
            &mut db,
            environment_settings::EnvironmentSettings {
                archive_retention_days: days,
                ..current
            },
        )
        .unwrap();
    }

    fn mark_archived(fixture: &Fixture, task_id: &str, archived_at: &str) {
        let db = SuplexDatabase::open(&fixture.database_path, OpenMode::ReadWrite).unwrap();
        db.connection()
            .execute(
                "UPDATE suplex_tasks SET archived_at = ?1 WHERE id = ?2",
                params![archived_at, task_id],
            )
            .unwrap();
    }

    fn retention_swept_at(fixture: &Fixture, task_id: &str) -> Option<String> {
        let db = SuplexDatabase::open(&fixture.database_path, OpenMode::ReadOnly).unwrap();
        db.connection()
            .query_row(
                "SELECT retention_swept_at FROM suplex_tasks WHERE id = ?1",
                [task_id],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn insert_session(
        fixture: &Fixture,
        session_id: &str,
        task_id: &str,
        native_session_id: Option<&str>,
    ) {
        let db = SuplexDatabase::open(&fixture.database_path, OpenMode::ReadWrite).unwrap();
        db.connection()
            .execute(
                "INSERT INTO suplex_task_sessions (id, task_id, kind, generation, is_current, lifecycle, native_session_id, created_at, updated_at) VALUES (?1, ?2, 'root', 1, 1, 'stopped', ?3, ?4, ?4)",
                params![session_id, task_id, native_session_id, OLD],
            )
            .unwrap();
    }

    fn create_runtime_dirs(
        fixture: &Fixture,
        task_id: &str,
        session_id: Option<&str>,
    ) -> Vec<PathBuf> {
        let rt = runtime_root(&fixture.database_path);
        let mut dirs = vec![
            rt.join("task-preparation").join(task_id),
            rt.join("task-evidence").join(task_id),
        ];
        if let Some(session_id) = session_id {
            dirs.push(rt.join("task-sessions").join(session_id));
        }
        for dir in &dirs {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("marker.txt"), "runtime data").unwrap();
        }
        dirs
    }

    fn sample_usage(
        session_id: &str,
        message_id: &str,
        started_at: f64,
        completed_at: Option<f64>,
        cost: f64,
    ) -> TaskUsage {
        TaskUsage {
            session_id: session_id.into(),
            message_id: message_id.into(),
            turn_id: format!("turn_{message_id}"),
            role: "root".into(),
            provider: "openai".into(),
            model: "gpt-6".into(),
            started_at,
            completed_at,
            failed: false,
            summary: false,
            steps: 1.0,
            cost,
            subsidized: false,
            tokens: Tokens {
                input: 100.0,
                output: 40.0,
                reasoning: 10.0,
                cache: CacheTokens {
                    read: 20.0,
                    write: 5.0,
                },
            },
            source: "message".into(),
            generation_ms: None,
            first_response_ms: None,
        }
    }

    #[tokio::test]
    async fn retention_disabled_when_archive_retention_days_is_zero() {
        let fixture = fixture();
        let (task_id, _) = fixture.task("expired", "delivered", Some(OLD), false);
        mark_archived(&fixture, &task_id, OLD);
        insert_session(&fixture, "sess_disabled", &task_id, Some("codex-dis"));
        let dirs = create_runtime_dirs(&fixture, &task_id, Some("sess_disabled"));

        set_retention_days(&fixture, 0);
        let terminals = HostTerminals::default();
        let (_tx, shutdown) = watch::channel(false);
        let report = sweep(&fixture.database_path, &terminals, &shutdown, Utc::now())
            .await
            .unwrap();
        assert_eq!(report, RetentionReport::default());
        assert!(retention_swept_at(&fixture, &task_id).is_none());
        for dir in &dirs {
            assert!(dir.exists());
        }
        fs::remove_dir_all(&fixture.base).unwrap();
    }

    #[tokio::test]
    async fn retention_only_sweeps_expired_archived_inactive_tasks_and_preserves_artifacts_and_moves()
     {
        let fixture = fixture();
        let now = Utc::now();
        let recent = rfc3339_millis(now - chrono::Duration::days(5));

        let (expired_delivered, _) = fixture.task("exp_del", "delivered", Some(OLD), false);
        mark_archived(&fixture, &expired_delivered, OLD);
        insert_session(
            &fixture,
            "sess_exp_del",
            &expired_delivered,
            Some("codex-del"),
        );
        let exp_del_dirs = create_runtime_dirs(&fixture, &expired_delivered, Some("sess_exp_del"));

        let (expired_cancelled, _) = fixture.task("exp_can", "cancelled", Some(OLD), false);
        mark_archived(&fixture, &expired_cancelled, OLD);
        insert_session(
            &fixture,
            "sess_exp_can",
            &expired_cancelled,
            Some("codex-can"),
        );
        let exp_can_dirs = create_runtime_dirs(&fixture, &expired_cancelled, Some("sess_exp_can"));

        let (recent_archived, _) = fixture.task("rec_arc", "delivered", Some(OLD), false);
        mark_archived(&fixture, &recent_archived, &recent);
        let recent_dirs = create_runtime_dirs(&fixture, &recent_archived, None);

        let (unarchived, _) = fixture.task("unarc", "delivered", Some(OLD), false);
        let unarc_dirs = create_runtime_dirs(&fixture, &unarchived, None);

        let mut protected = Vec::new();
        for status in ["active", "waiting_human", "queued"] {
            let (id, _) = fixture.task(status, status, Some(OLD), false);
            mark_archived(&fixture, &id, OLD);
            let dirs = create_runtime_dirs(&fixture, &id, None);
            protected.push((id, dirs));
        }

        // Artifacts and move runtime directories must never be touched.
        let artifact_file = fixture.base.join("data/artifacts/company/keep.png");
        fs::create_dir_all(artifact_file.parent().unwrap()).unwrap();
        fs::write(&artifact_file, "keep-artifact").unwrap();
        let move_dir = runtime_root(&fixture.database_path).join("move-run-keep");
        fs::create_dir_all(&move_dir).unwrap();
        fs::write(move_dir.join("log.txt"), "keep-move").unwrap();
        set_mtime(
            &move_dir.join("log.txt"),
            SystemTime::from(now) - Duration::from_secs(48 * 3600),
        );
        set_mtime(
            &move_dir,
            SystemTime::from(now) - Duration::from_secs(48 * 3600),
        );

        let terminals = HostTerminals::default();
        let (_tx, shutdown) = watch::channel(false);
        let report = sweep(&fixture.database_path, &terminals, &shutdown, now)
            .await
            .unwrap();

        assert_eq!(report.swept_tasks.len(), 2);
        assert!(report.swept_tasks.contains(&expired_delivered));
        assert!(report.swept_tasks.contains(&expired_cancelled));
        assert!(retention_swept_at(&fixture, &expired_delivered).is_some());
        assert!(retention_swept_at(&fixture, &expired_cancelled).is_some());
        for dir in exp_del_dirs.iter().chain(&exp_can_dirs) {
            assert!(!dir.exists(), "should be pruned: {}", dir.display());
        }

        assert!(retention_swept_at(&fixture, &recent_archived).is_none());
        assert!(retention_swept_at(&fixture, &unarchived).is_none());
        for dir in recent_dirs.iter().chain(&unarc_dirs) {
            assert!(dir.exists(), "should stay: {}", dir.display());
        }
        for (id, dirs) in &protected {
            assert!(retention_swept_at(&fixture, id).is_none(), "{id}");
            for dir in dirs {
                assert!(dir.exists(), "protected dir should stay: {}", dir.display());
            }
        }
        assert_eq!(fs::read_to_string(&artifact_file).unwrap(), "keep-artifact");
        assert_eq!(
            fs::read_to_string(move_dir.join("log.txt")).unwrap(),
            "keep-move"
        );
        fs::remove_dir_all(&fixture.base).unwrap();
    }

    #[tokio::test]
    async fn retention_respects_live_owner_safety_checks_and_non_blocking_herdr() {
        let fixture = fixture();
        let now = Utc::now();

        // 1. Live launch_owner_pid skips task.
        let (pid_task, _) = fixture.task("live_pid", "delivered", Some(OLD), false);
        mark_archived(&fixture, &pid_task, OLD);
        let owner = inspect_process(std::process::id()).unwrap();
        {
            let db = SuplexDatabase::open(&fixture.database_path, OpenMode::ReadWrite).unwrap();
            db.connection()
                .execute(
                    "INSERT INTO suplex_task_sessions (id, task_id, kind, generation, is_current, lifecycle, launch_owner_pid, launch_owner_start_time, created_at, updated_at) VALUES ('s_pid', ?1, 'root', 1, 1, 'stopped', ?2, ?3, ?4, ?4)",
                    params![pid_task, owner.pid, owner.start_time, OLD],
                )
                .unwrap();
        }
        let pid_dirs = create_runtime_dirs(&fixture, &pid_task, Some("s_pid"));

        // 2. Running setup skips task.
        let (setup_task, _) = fixture.task("live_setup", "delivered", Some(OLD), false);
        mark_archived(&fixture, &setup_task, OLD);
        let setup_dirs = create_runtime_dirs(&fixture, &setup_task, None);
        let prep_dir =
            preparation::task_preparation_directory(&fixture.database_path, &setup_task).unwrap();
        let _setup_guard = preparation::mark_setup_running_for_test(prep_dir);

        // 3. Live HostTerminals task skips task.
        let (term_task, _) = fixture.task("live_term", "delivered", Some(OLD), false);
        mark_archived(&fixture, &term_task, OLD);
        let term_dirs = create_runtime_dirs(&fixture, &term_task, None);
        let terminals = HostTerminals::default();
        let _terminal = terminals
            .open(
                "retention-term-key",
                crate::terminals::host::Spec::mirror(&term_task, "sleep 30", fixture.base.clone()),
                80,
                24,
            )
            .unwrap();

        // 4. Live Herdr pane skips task.
        let (herdr_task, _) = fixture.task("live_herdr", "delivered", Some(OLD), false);
        mark_archived(&fixture, &herdr_task, OLD);
        let herdr_dirs = create_runtime_dirs(&fixture, &herdr_task, None);
        let mut live_pane = Pane {
            pane_id: "w1:p1".into(),
            workspace_id: Some("w1".into()),
            ..Pane::default()
        };
        live_pane
            .tokens
            .insert("suplex_task_id".into(), herdr_task.clone());
        let (herdr, _) = fake_herdr::herdr(move |args| {
            let args = args.iter().map(String::as_str).collect::<Vec<_>>();
            match args.as_slice() {
                ["workspace", "list"] => fake_herdr::envelope(json!({
                    "workspaces": [{"workspace_id": "w1", "label": "suplex-live"}]
                })),
                ["pane", "list", "--workspace", "w1"] => fake_herdr::envelope(json!({
                    "panes": [fake_herdr::pane_value(&live_pane)]
                })),
                other => panic!("unexpected herdr call {other:?}"),
            }
        });

        // 5. Busy harness (headless turn.json with live process identity) skips task.
        let (busy_task, _) = fixture.task("live_busy", "delivered", Some(OLD), false);
        mark_archived(&fixture, &busy_task, OLD);
        insert_session(&fixture, "s_busy", &busy_task, Some("codex-busy"));
        let busy_dirs = create_runtime_dirs(&fixture, &busy_task, Some("s_busy"));
        let busy_session_dir =
            session_reader::session_directory(&fixture.database_path, "s_busy").unwrap();
        let native_record = HeadlessTurnRecord {
            generation: "gen-1".into(),
            turn_id: "turn-1".into(),
            session_id: "codex-busy".into(),
            pid: owner.pid,
            process_identity: RecordedProcessIdentity {
                command: owner.command,
                executable: owner.executable,
                argv: owner.argv,
                process_group: owner.process_group,
                start_time: owner.start_time,
                owner_uid: owner.owner_uid.unwrap(),
            },
            dispatch_arguments: vec![],
        };
        fs::write(
            busy_session_dir.join("turn.json"),
            serde_json::to_vec(&native_record).unwrap(),
        )
        .unwrap();

        // 6. Eligible expired task with no live owner is swept.
        let (clean_task, _) = fixture.task("clean", "delivered", Some(OLD), false);
        mark_archived(&fixture, &clean_task, OLD);
        insert_session(&fixture, "s_clean", &clean_task, Some("codex-clean"));
        let clean_dirs = create_runtime_dirs(&fixture, &clean_task, Some("s_clean"));

        let (_tx, shutdown) = watch::channel(false);
        let report = sweep_with_herdr(&fixture.database_path, &terminals, &herdr, &shutdown, now)
            .await
            .unwrap();

        assert_eq!(report.swept_tasks, vec![clean_task.clone()]);
        for skipped in [&pid_task, &setup_task, &term_task, &herdr_task, &busy_task] {
            assert!(
                report.skipped_tasks.contains(skipped),
                "expected skip: {skipped}"
            );
            assert!(retention_swept_at(&fixture, skipped).is_none(), "{skipped}");
        }
        for dir in pid_dirs
            .iter()
            .chain(&setup_dirs)
            .chain(&term_dirs)
            .chain(&herdr_dirs)
            .chain(&busy_dirs)
        {
            assert!(dir.exists(), "live task dir must remain: {}", dir.display());
        }
        for dir in &clean_dirs {
            assert!(!dir.exists(), "clean task dir should be pruned");
        }

        // Unreachable Herdr does not block sweeping herdr_task (No Mirror Gates).
        let (unreachable_herdr, _) = fake_herdr::herdr(|_| {
            fake_herdr::failed(json!({"error": {"code": "unavailable", "message": "down"}}))
        });
        let report2 = sweep_with_herdr(
            &fixture.database_path,
            &terminals,
            &unreachable_herdr,
            &shutdown,
            now,
        )
        .await
        .unwrap();
        assert!(report2.swept_tasks.contains(&herdr_task));
        for dir in &herdr_dirs {
            assert!(!dir.exists());
        }

        terminals.close_all().await;
        drop(_setup_guard);
        fs::remove_dir_all(&fixture.base).unwrap();
    }

    #[tokio::test]
    async fn retention_prunes_aged_orphans_and_leftovers_and_spares_young_and_symlinks() {
        let fixture = fixture();
        let now = Utc::now();
        let old_time = SystemTime::from(now) - Duration::from_secs(36 * 3600);
        let young_time = SystemTime::from(now) - Duration::from_secs(2 * 3600);
        let rt = runtime_root(&fixture.database_path);

        // Aged orphan (dir AND immediate child older than 24h) -> pruned.
        let aged_orphan = rt.join("task-evidence/orphan_aged");
        fs::create_dir_all(&aged_orphan).unwrap();
        fs::write(aged_orphan.join("old.txt"), "old").unwrap();
        set_mtime(&aged_orphan.join("old.txt"), old_time);
        set_mtime(&aged_orphan, old_time);

        // Aged orphan dir with a YOUNG immediate child -> spared!
        let mixed_orphan = rt.join("task-preparation/orphan_young_child");
        fs::create_dir_all(&mixed_orphan).unwrap();
        fs::write(mixed_orphan.join("fresh.txt"), "fresh").unwrap();
        set_mtime(&mixed_orphan.join("fresh.txt"), young_time);
        set_mtime(&mixed_orphan, old_time);

        // Young orphan -> spared.
        let young_orphan = rt.join("task-sessions/orphan_young");
        fs::create_dir_all(&young_orphan).unwrap();
        fs::write(young_orphan.join("fresh.txt"), "fresh").unwrap();
        set_mtime(&young_orphan.join("fresh.txt"), young_time);
        set_mtime(&young_orphan, young_time);

        // Symlink inside runtime bucket pointing to outside dir -> NEVER followed or removed.
        let outside_target = fixture.base.join("outside_real_dir");
        fs::create_dir_all(&outside_target).unwrap();
        fs::write(outside_target.join("precious.txt"), "do-not-delete").unwrap();
        let symlink_entry = rt.join("task-evidence/symlink_orphan");
        std::os::unix::fs::symlink(&outside_target, &symlink_entry).unwrap();

        // Leftover directory for an already-swept archived task -> pruned.
        let (swept_task, _) = fixture.task("already_swept", "delivered", Some(OLD), false);
        mark_archived(&fixture, &swept_task, OLD);
        {
            let db = SuplexDatabase::open(&fixture.database_path, OpenMode::ReadWrite).unwrap();
            db.connection()
                .execute(
                    "UPDATE suplex_tasks SET retention_swept_at = ?1 WHERE id = ?2",
                    params![OLD, swept_task],
                )
                .unwrap();
        }
        let leftover = rt.join("task-evidence").join(&swept_task);
        fs::create_dir_all(&leftover).unwrap();
        fs::write(leftover.join("leftover.txt"), "old").unwrap();

        let terminals = HostTerminals::default();
        let (_tx, shutdown) = watch::channel(false);
        let report = sweep(&fixture.database_path, &terminals, &shutdown, now)
            .await
            .unwrap();

        assert_eq!(report.pruned_orphan_dirs, 1);
        assert_eq!(report.pruned_dirs, 1);
        assert!(!aged_orphan.exists());
        assert!(!leftover.exists());
        assert!(mixed_orphan.exists());
        assert!(young_orphan.exists());
        assert!(fs::symlink_metadata(&symlink_entry).is_ok());
        assert_eq!(
            fs::read_to_string(outside_target.join("precious.txt")).unwrap(),
            "do-not-delete"
        );
        fs::remove_dir_all(&fixture.base).unwrap();
    }

    #[tokio::test]
    async fn unarchive_and_backlog_clear_retention_swept_at() {
        let fixture = fixture();
        let (t1, _) = fixture.task("unarc_clear", "delivered", Some(OLD), false);
        let (t2, _) = fixture.task("backlog_clear", "delivered", Some(OLD), false);
        for id in [&t1, &t2] {
            mark_archived(&fixture, id, OLD);
            let db = SuplexDatabase::open(&fixture.database_path, OpenMode::ReadWrite).unwrap();
            db.connection()
                .execute(
                    "UPDATE suplex_tasks SET retention_swept_at = ?1 WHERE id = ?2",
                    params![OLD, id],
                )
                .unwrap();
        }

        {
            let mut db = SuplexDatabase::open(&fixture.database_path, OpenMode::ReadWrite).unwrap();
            unarchive_local_task(&mut db, &fixture.user_id, &t1).unwrap();
        }
        assert!(retention_swept_at(&fixture, &t1).is_none());

        backlog_local_task(&fixture.database_path, &fixture.user_id, &t2, true)
            .await
            .unwrap();
        assert!(retention_swept_at(&fixture, &t2).is_none());

        fs::remove_dir_all(&fixture.base).unwrap();
    }

    #[test]
    fn usage_rollup_preserves_costs_metrics_started_at_timeline_and_idempotency() {
        let fixture = fixture();
        let (task_id, _) = fixture.task("rollup", "delivered", Some(OLD), false);
        insert_session(&fixture, "s_root", &task_id, Some("codex-root"));
        let mut db = SuplexDatabase::open(&fixture.database_path, OpenMode::ReadWrite).unwrap();
        db.connection()
            .execute(
                "INSERT INTO suplex_task_sessions (id, task_id, kind, generation, is_current, lifecycle, native_session_id, created_at, updated_at) VALUES ('s_worker', ?1, 'worker', 1, 1, 'stopped', 'claude-worker', ?2, ?2)",
                params![task_id, OLD],
            )
            .unwrap();

        let day1 = 1_780_012_800_000.0; // UTC day boundary aligned
        let day2 = day1 + 86_400_000.0;

        // Mix of priced, unpriced, subsidized, billed, incomplete, timed, untimed,
        // overlapping, and interleaved entries across two sessions and two UTC days.
        let root_entries = vec![
            TaskUsage {
                generation_ms: Some(2000.0),
                first_response_ms: Some(150.0),
                source: "steps".into(),
                ..sample_usage(
                    "codex-root",
                    "m1",
                    day1 + 1_000.0,
                    Some(day1 + 5_000.0),
                    1.5,
                )
            },
            // Overlapping with m1 in same bucket.
            TaskUsage {
                generation_ms: Some(3000.0),
                first_response_ms: Some(350.0),
                summary: true,
                ..sample_usage(
                    "codex-root",
                    "m2",
                    day1 + 3_000.0,
                    Some(day1 + 9_000.0),
                    2.5,
                )
            },
            // Interleaved unpriced untimed entry in same session on same day.
            TaskUsage {
                source: "message".into(),
                ..sample_usage(
                    "codex-root",
                    "m3",
                    day1 + 9_000.0,
                    Some(day1 + 12_000.0),
                    0.0,
                )
            },
            // Another timed priced entry after m3.
            TaskUsage {
                generation_ms: Some(1000.0),
                first_response_ms: Some(250.0),
                ..sample_usage(
                    "codex-root",
                    "m4",
                    day1 + 12_000.0,
                    Some(day1 + 16_000.0),
                    1.0,
                )
            },
            // Subsidized entry on day 2.
            TaskUsage {
                subsidized: true,
                ..sample_usage(
                    "codex-root",
                    "m5",
                    day2 + 1_000.0,
                    Some(day2 + 4_000.0),
                    0.5,
                )
            },
            // Incomplete entry.
            TaskUsage {
                ..sample_usage("codex-root", "m6", day2 + 5_000.0, None, 0.25)
            },
        ];
        let worker_entries = vec![
            TaskUsage {
                role: "worker".into(),
                provider: "anthropic".into(),
                model: "claude-opus".into(),
                subsidized: true,
                generation_ms: Some(4000.0),
                first_response_ms: Some(400.0),
                ..sample_usage(
                    "claude-worker",
                    "w1",
                    day1 + 2_000.0,
                    Some(day1 + 7_000.0),
                    3.0,
                )
            },
            TaskUsage {
                role: "worker".into(),
                provider: "anthropic".into(),
                model: "claude-opus".into(),
                subsidized: true,
                failed: true,
                generation_ms: Some(2000.0),
                first_response_ms: Some(200.0),
                ..sample_usage(
                    "claude-worker",
                    "w2",
                    day1 + 8_000.0,
                    Some(day1 + 11_000.0),
                    1.0,
                )
            },
        ];

        analytics::record(&mut db, &task_id, "s_root", &root_entries, OLD).unwrap();
        analytics::record(&mut db, &task_id, "s_worker", &worker_entries, OLD).unwrap();

        let before_usage = analytics::read(&db, &task_id).unwrap().usage;
        let before_metrics = analytics::usage_metrics(&before_usage);
        let before_costs = analytics::company_task_costs(&db, "auto_company").unwrap();
        let before_started_at = serde_json::to_value(
            task_response::get(&db, &task_id).unwrap().unwrap(),
        )
        .unwrap()["startedAt"]
            .clone();
        assert_eq!(before_usage.len(), 8);

        let rolled_up_count = db
            .transaction(true, |db| rollup_task_usage(db, &task_id, OLD))
            .unwrap();
        assert_eq!(rolled_up_count, 8);

        let after_usage = analytics::read(&db, &task_id).unwrap().usage;
        assert!(after_usage.len() < before_usage.len());
        for entry in &after_usage {
            assert!(entry.message_id.starts_with(ROLLUP_MESSAGE_PREFIX));
            assert!(entry.turn_id.starts_with(ROLLUP_MESSAGE_PREFIX));
            assert!(matches!(entry.source.as_str(), "steps" | "message"));
            assert_eq!(entry.started_at.fract(), 0.0);
            if let Some(completed) = entry.completed_at {
                assert_eq!(completed.fract(), 0.0);
                assert!(completed >= entry.started_at);
            }
        }

        let after_metrics = analytics::usage_metrics(&after_usage);
        let after_costs = analytics::company_task_costs(&db, "auto_company").unwrap();
        let after_started_at = serde_json::to_value(
            task_response::get(&db, &task_id).unwrap().unwrap(),
        )
        .unwrap()["startedAt"]
            .clone();

        assert_eq!(
            serde_json::to_value(before_costs).unwrap(),
            serde_json::to_value(after_costs).unwrap()
        );
        assert_eq!(before_started_at, after_started_at);
        assert_eq!(before_metrics.cost, after_metrics.cost);
        assert_eq!(before_metrics.tokens, after_metrics.tokens);
        assert_eq!(before_metrics.total_tokens, after_metrics.total_tokens);
        assert_eq!(before_metrics.steps, after_metrics.steps);
        assert_eq!(before_metrics.subsidized, after_metrics.subsidized);
        assert_eq!(
            before_metrics.unpriced_messages > 0,
            after_metrics.unpriced_messages > 0
        );
        assert_eq!(
            before_metrics.incomplete_messages > 0,
            after_metrics.incomplete_messages > 0
        );
        assert_eq!(before_metrics.duration_ms, after_metrics.duration_ms);
        assert_eq!(
            before_metrics.output_tokens_per_second,
            after_metrics.output_tokens_per_second
        );

        // Timeline deserializes integer started_at / completed_at cleanly.
        assert!(timeline::read_saved(&db, &task_id).unwrap().is_some());

        // Re-running rollup is a no-op and does not bump suplex_company_usage_revisions.
        let rev_before: i64 = db
            .connection()
            .query_row(
                "SELECT revision FROM suplex_company_usage_revisions WHERE company_id = 'auto_company'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let second_count = db
            .transaction(true, |db| rollup_task_usage(db, &task_id, OLD))
            .unwrap();
        assert_eq!(second_count, 0);
        let rev_after: i64 = db
            .connection()
            .query_row(
                "SELECT revision FROM suplex_company_usage_revisions WHERE company_id = 'auto_company'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rev_before, rev_after);

        drop(db);
        fs::remove_dir_all(&fixture.base).unwrap();
    }

    #[tokio::test]
    async fn collector_skips_swept_and_rolled_up_sessions_and_writers_preserve_rollups() {
        let fixture = fixture();
        let now = Utc::now();
        let (task_id, _) = fixture.task("collector_immune", "delivered", Some(OLD), false);
        mark_archived(&fixture, &task_id, OLD);
        insert_session(&fixture, "s_old", &task_id, Some("codex-old"));
        let dirs = create_runtime_dirs(&fixture, &task_id, Some("s_old"));

        {
            let mut db = SuplexDatabase::open(&fixture.database_path, OpenMode::ReadWrite).unwrap();
            let usage = vec![
                sample_usage(
                    "codex-old",
                    "m1",
                    1_780_000_000_000.0,
                    Some(1_780_000_002_000.0),
                    1.0,
                ),
                sample_usage(
                    "codex-old",
                    "m2",
                    1_780_000_003_000.0,
                    Some(1_780_000_005_000.0),
                    2.0,
                ),
            ];
            analytics::record(&mut db, &task_id, "s_old", &usage, OLD).unwrap();
        }

        let terminals = HostTerminals::default();
        let (_tx, shutdown) = watch::channel(false);
        let report = sweep(&fixture.database_path, &terminals, &shutdown, now)
            .await
            .unwrap();
        assert_eq!(report.swept_tasks, vec![task_id.clone()]);
        for dir in &dirs {
            assert!(!dir.exists());
        }

        // Startup collector pass must NOT read the swept Codex session or mark error_at.
        let mut db = SuplexDatabase::open(&fixture.database_path, OpenMode::ReadWrite).unwrap();
        let mut reads = Vec::new();
        let mut reader = |session: &collector::Session| {
            reads.push(session.native_session_id.clone());
            Err("should not read swept session".into())
        };
        let mut reporter = |_: &str, error: Box<dyn std::error::Error + Send + Sync>| {
            panic!("unexpected collector error: {error}");
        };
        collector::collect(&mut db, true, now, &mut reader, &mut reporter)
            .await
            .unwrap();
        assert!(reads.is_empty());
        let observations = analytics::session_observations(&db, &task_id).unwrap();
        assert!(observations.iter().all(|obs| obs.error_at.is_none()));

        // After unarchive (retention_swept_at = NULL), collector STILL skips the old rolled-up
        // session while reading a newly created session.
        unarchive_local_task(&mut db, &fixture.user_id, &task_id).unwrap();
        db.connection()
            .execute(
                "INSERT INTO suplex_task_sessions (id, task_id, kind, generation, is_current, lifecycle, native_session_id, created_at, updated_at) VALUES ('s_new', ?1, 'root', 2, 0, 'stopped', 'codex-new', ?2, ?2)",
                params![task_id, rfc3339_millis(now)],
            )
            .unwrap();
        let mut new_reads = Vec::new();
        let mut reader2 = |session: &collector::Session| {
            new_reads.push(session.native_session_id.clone());
            Ok(vec![sample_usage(
                &session.native_session_id,
                "m_new",
                1_780_100_000_000.0,
                Some(1_780_100_005_000.0),
                0.5,
            )])
        };
        collector::collect(&mut db, true, now, &mut reader2, &mut reporter)
            .await
            .unwrap();
        assert_eq!(new_reads, vec!["codex-new"]);

        // analytics::record and limits::replace_observed_usage preserve rollup:% rows.
        analytics::record(
            &mut db,
            &task_id,
            "s_old",
            &[sample_usage(
                "codex-old",
                "m_extra",
                1_780_200_000_000.0,
                Some(1_780_200_001_000.0),
                0.1,
            )],
            &rfc3339_millis(now),
        )
        .unwrap();
        assert!(
            analytics::read(&db, &task_id)
                .unwrap()
                .usage
                .iter()
                .any(|entry| entry.message_id.starts_with(ROLLUP_MESSAGE_PREFIX))
        );

        let timeline_entry = UsageEntry {
            message_id: "m_limit".into(),
            turn_id: "turn_limit".into(),
            provider: "openai".into(),
            model: "gpt-6".into(),
            started_at_ms: 1_780_300_000_000,
            completed_at_ms: Some(1_780_300_001_000),
            failed: false,
            summary: false,
            steps: 1.0,
            cost_usd: 0.2,
            subsidized: false,
            tokens: UsageTokens {
                input: 10.0,
                output: 5.0,
                reasoning: 0.0,
                cache_read: 0.0,
                cache_write: 0.0,
            },
            source: "message",
            generation_ms: None,
            first_response_ms: None,
        };
        limits::replace_observed_usage(
            &mut db,
            &task_id,
            vec![(
                "codex-new".into(),
                "root".into(),
                NativeTimeline {
                    usage: vec![timeline_entry],
                    live_message_id: None,
                },
            )],
        )
        .unwrap();
        let final_usage = analytics::read(&db, &task_id).unwrap().usage;
        assert!(
            final_usage
                .iter()
                .any(|entry| entry.message_id.starts_with(ROLLUP_MESSAGE_PREFIX))
        );
        assert!(
            final_usage
                .iter()
                .any(|entry| entry.message_id == "m_limit")
        );

        drop(db);
        fs::remove_dir_all(&fixture.base).unwrap();
    }

    #[tokio::test]
    async fn legacy_turn_backfill_compresses_completed_and_cancelled_large_text_rows() {
        let fixture = fixture();
        let (task_id, _) = fixture.task("backfill", "delivered", Some(OLD), false);
        insert_session(&fixture, "s_bf", &task_id, None);

        let big_prompt = "Legacy completed prompt text repeated for backfill.\n".repeat(300);
        let big_obs = "Legacy completed terminal observation text repeated.\n".repeat(250);
        let cancelled_prompt = "Legacy cancelled prompt text repeated for backfill.\n".repeat(200);
        let pending_prompt = "Open pending prompt should not be touched by backfill.\n".repeat(200);
        let small_prompt = "Small legacy completed prompt.";

        {
            let db = SuplexDatabase::open(&fixture.database_path, OpenMode::ReadWrite).unwrap();
            let conn = db.connection();
            conn.execute(
                "INSERT INTO suplex_task_turns (id, task_id, session_id, generation, prompt_hash, prompt_text, status, terminal_observation, created_at, updated_at) VALUES ('t_done', ?1, 's_bf', 1, ?2, ?3, 'completed', ?4, ?5, ?5)",
                params![task_id, sha256_hex(big_prompt.as_bytes()), &big_prompt, &big_obs, OLD],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO suplex_task_turns (id, task_id, session_id, generation, prompt_hash, prompt_text, status, created_at, updated_at) VALUES ('t_cancel', ?1, 's_bf', 1, ?2, ?3, 'cancelled', ?4, ?4)",
                params![task_id, sha256_hex(cancelled_prompt.as_bytes()), &cancelled_prompt, OLD],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO suplex_task_turns (id, task_id, session_id, generation, prompt_hash, prompt_text, status, created_at, updated_at) VALUES ('t_open', ?1, 's_bf', 1, ?2, ?3, 'pending_prompt', ?4, ?4)",
                params![task_id, sha256_hex(pending_prompt.as_bytes()), &pending_prompt, OLD],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO suplex_task_turns (id, task_id, session_id, generation, prompt_hash, prompt_text, status, created_at, updated_at) VALUES ('t_small', ?1, 's_bf', 1, ?2, ?3, 'completed', ?4, ?4)",
                params![task_id, sha256_hex(small_prompt.as_bytes()), small_prompt, OLD],
            )
            .unwrap();
        }

        let terminals = HostTerminals::default();
        let (_tx, shutdown) = watch::channel(false);
        let report = sweep(&fixture.database_path, &terminals, &shutdown, Utc::now())
            .await
            .unwrap();
        assert_eq!(report.compacted_turns, 2);

        let db = SuplexDatabase::open(&fixture.database_path, OpenMode::ReadOnly).unwrap();
        let type_of = |turn_id: &str, col: &str| -> String {
            db.connection()
                .query_row(
                    &format!("SELECT typeof({col}) FROM suplex_task_turns WHERE id = ?1"),
                    [turn_id],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert_eq!(type_of("t_done", "prompt_text"), "blob");
        assert_eq!(type_of("t_done", "terminal_observation"), "blob");
        assert_eq!(type_of("t_cancel", "prompt_text"), "blob");
        assert_eq!(type_of("t_open", "prompt_text"), "text");
        assert_eq!(type_of("t_small", "prompt_text"), "text");

        let blob: Vec<u8> = db
            .connection()
            .query_row(
                "SELECT prompt_text FROM suplex_task_turns WHERE id = 't_done'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(blob.starts_with(&ZSTD_FRAME_MAGIC));

        let rows = crate::coordination::persistence::root_observation_rows(&db, &task_id).unwrap();
        let by_id = |id: &str| rows.turns.iter().find(|t| t.id == id).unwrap();
        assert_eq!(by_id("t_done").prompt_text, big_prompt);
        assert_eq!(
            by_id("t_done").terminal_observation.as_deref(),
            Some(big_obs.as_str())
        );
        assert_eq!(by_id("t_cancel").prompt_text, cancelled_prompt);
        assert_eq!(by_id("t_open").prompt_text, pending_prompt);
        assert_eq!(by_id("t_small").prompt_text, small_prompt);

        // Second pass finds no remaining compressible legacy rows.
        drop(db);
        let report2 = sweep(&fixture.database_path, &terminals, &shutdown, Utc::now())
            .await
            .unwrap();
        assert_eq!(report2.compacted_turns, 0);

        fs::remove_dir_all(&fixture.base).unwrap();
    }
}
