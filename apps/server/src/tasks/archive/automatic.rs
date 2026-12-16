//! Archive delivered and cancelled tasks after the host's configured number of
//! days without activity, so their worktrees stop using disk space. Both
//! statuses follow the same rules. A task in any other status stays until a
//! person changes or archives it.
//!
//! Each pass reads the setting and the candidates from the database, then
//! archives them one at a time through [`archive_task`]. Archive stops idle
//! sessions, removes the worktree, closes displays, and sets `archived_at`.
//! A task with uncommitted files, a busy agent, or any other failure stays as
//! it is, and a later pass tries it again.

use std::{path::Path, sync::Arc, time::Duration};

use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};
use tokio::sync::watch;

use crate::{
    platform::{
        database::{DatabaseResult, OpenMode, SuplexDatabase},
        environment_settings,
    },
    shared::time::rfc3339_millis,
    tasks::{
        TaskError,
        archive::operations::{ArchiveOutcome, archive_task},
        commands,
        control::TaskStatus,
        repository::TaskRecord,
    },
    terminals::host::HostTerminals,
};

/// How often the host looks for delivered and cancelled tasks to archive.
pub const PERIOD: Duration = Duration::from_secs(60 * 60);
/// The most tasks one pass archives.
pub const MAX_ARCHIVES_PER_PASS: usize = 25;
/// The most candidates one pass reads. Skipped tasks do not hide others
/// until this many tasks are skipped.
const MAX_CANDIDATES_PER_PASS: i64 = 100;

/// The last activity of a task: its own or its control's latest write, or its
/// last status change. Older rows have an empty `status_changed_at`.
/// On-demand storage cleanup selects tasks with the same definition.
pub(super) const LAST_ACTIVITY: &str = "MAX(t.updated_at, c.updated_at, c.status_changed_at)";

/// The statuses that automatic archive selects. The candidate query and the
/// check at each archive step both read this list.
const ELIGIBLE_STATUSES: [TaskStatus; 2] = [TaskStatus::Delivered, TaskStatus::Cancelled];

/// The SQL condition on `c` (control) and `t` (task) for an eligible task whose
/// last activity is before the bound `cutoff` parameter.
fn eligible_condition(cutoff_parameter: &str) -> String {
    let statuses = ELIGIBLE_STATUSES
        .iter()
        .map(|status| format!("'{}'", status.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "c.status IN ({statuses}) AND t.archived_at IS NULL AND {LAST_ACTIVITY} < {cutoff_parameter}"
    )
}

/// What one pass did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SweepReport {
    pub archived: Vec<String>,
    pub skipped: Vec<String>,
    pub failed: Vec<String>,
}

/// The newest last activity that a task or a Move can have and still be
/// archived, or `None` when automatic archive is off.
pub(crate) fn cutoff(days: i64, now: DateTime<Utc>) -> Option<String> {
    if days <= 0 {
        return None;
    }
    let age = chrono::Duration::try_days(days)?;
    // A value too large for a date never archives anything.
    now.checked_sub_signed(age).map(rfc3339_millis)
}

/// The oldest delivered or cancelled, unarchived tasks whose last activity is
/// before `cutoff`.
fn candidates(database: &SuplexDatabase, cutoff: &str) -> DatabaseResult<Vec<String>> {
    let mut statement = database.connection().prepare(&format!(
        "SELECT t.id FROM suplex_task_controls c JOIN suplex_tasks t ON t.id = c.task_id WHERE {} ORDER BY {LAST_ACTIVITY}, t.id LIMIT ?2",
        eligible_condition("?1")
    ))?;
    Ok(statement
        .query_map(params![cutoff, MAX_CANDIDATES_PER_PASS], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?)
}

/// Archive keeps calling this at each step, so a task that a person starts,
/// changes, or archives during the cleanup stops the automatic archive.
fn still_eligible(
    database: &SuplexDatabase,
    task: &TaskRecord,
    cutoff: &str,
) -> DatabaseResult<()> {
    let eligible = ELIGIBLE_STATUSES.contains(&task.status)
        && database
            .connection()
            .query_row(
                &format!(
                    "SELECT 1 FROM suplex_task_controls c JOIN suplex_tasks t ON t.id = c.task_id WHERE t.id = ?1 AND {}",
                    eligible_condition("?2")
                ),
                params![task.id, cutoff],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
    if eligible {
        Ok(())
    } else {
        Err(TaskError::Failure {
            message: "The task is no longer ready for automatic archive".into(),
            status: 409,
            code: "illegal_command",
        }
        .into())
    }
}

/// One pass: read the setting, select candidates with one query, and archive
/// them in order. The pass stops early when the host shuts down.
pub async fn sweep(
    database_path: &Path,
    shutdown: &watch::Receiver<bool>,
    now: DateTime<Utc>,
) -> DatabaseResult<SweepReport> {
    let mut report = SweepReport::default();
    let (cutoff, ids) = {
        let database = SuplexDatabase::open(database_path, OpenMode::ReadOnly)?;
        let days = environment_settings::read(&database)?.auto_archive_after_days;
        let Some(cutoff) = cutoff(days, now) else {
            return Ok(report);
        };
        let ids = candidates(&database, &cutoff)?;
        (cutoff, ids)
    };
    let authority =
        |database: &SuplexDatabase, task: &TaskRecord| still_eligible(database, task, &cutoff);
    for task_id in ids {
        if *shutdown.borrow() || report.archived.len() >= MAX_ARCHIVES_PER_PASS {
            break;
        }
        // Never discard files: a dirty worktree returns the paths and stays.
        match archive_task(database_path, &authority, &task_id, false).await {
            Ok(ArchiveOutcome::Archived(task)) => {
                if let Err(error) = record_archive(database_path, &task) {
                    eprintln!("Task {task_id} automatic archive was not audited: {error}");
                }
                report.archived.push(task_id);
            }
            Ok(ArchiveOutcome::ConfirmationRequired(_)) => report.skipped.push(task_id),
            Err(error) => {
                eprintln!("Task {task_id} automatic archive will retry: {error}");
                report.failed.push(task_id);
            }
        }
    }
    Ok(report)
}

fn record_archive(database_path: &Path, task: &TaskRecord) -> DatabaseResult<()> {
    let database = SuplexDatabase::open(database_path, OpenMode::ReadWrite)?;
    commands::system_audit(&database, "task_archived", task, Utc::now())
}

/// Run a pass when the host starts and then every [`PERIOD`] until shutdown.
pub fn spawn(
    database_path: std::path::PathBuf,
    host_terminals: Arc<HostTerminals>,
    shutdown: watch::Receiver<bool>,
) {
    let observed = shutdown.clone();
    tokio::spawn(crate::tasks::host::poll_periodically(
        PERIOD,
        shutdown,
        "Automatic archive",
        move || {
            let path = database_path.clone();
            let terminals = host_terminals.clone();
            let shutdown = observed.clone();
            async move {
                let now = Utc::now();
                let auto_result = sweep(&path, &shutdown, now).await.map(|_| ());
                if !*shutdown.borrow()
                    && let Err(error) =
                        super::retention::sweep(&path, &terminals, &shutdown, now).await
                {
                    eprintln!("Archive retention sweep will retry: {error}");
                }
                auto_result
            }
        },
    ));
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::{
        identity::auth,
        tasks::{
            repository::{self, PreparedTask, TaskCreator},
            worktree::{self, TaskWorktreeIntent},
        },
    };
    use git2::{Repository, Signature};
    use serde_json::json;
    use std::{fs, path::PathBuf};

    pub(in crate::tasks::archive) const OLD: &str = "2026-01-01T00:00:00.000Z";

    /// A repository, a project, and a database. Storage cleanup tests reuse it.
    pub(in crate::tasks::archive) struct Fixture {
        pub base: PathBuf,
        pub repository_path: PathBuf,
        worktree_root: PathBuf,
        sha: String,
        pub database_path: PathBuf,
        pub user_id: String,
    }

    pub(in crate::tasks::archive) fn fixture() -> Fixture {
        let base =
            std::env::temp_dir().join(format!("suplex-auto-archive-{}", uuid::Uuid::new_v4()));
        let repository_path = base.join("repository");
        let worktree_root = base.join("worktrees");
        fs::create_dir_all(&repository_path).unwrap();
        let repository = Repository::init(&repository_path).unwrap();
        fs::write(
            repository_path.join("README.md"),
            "automatic archive fixture\n",
        )
        .unwrap();
        let mut index = repository.index().unwrap();
        index.add_path(Path::new("README.md")).unwrap();
        let tree = repository.find_tree(index.write_tree().unwrap()).unwrap();
        let signature = Signature::now("Suplex", "suplex@example.invalid").unwrap();
        let sha = repository
            .commit(Some("HEAD"), &signature, &signature, "Initial", &tree, &[])
            .unwrap()
            .to_string();
        let database_path = base.join("suplex.sqlite");
        let now = Utc::now();
        let mut database = SuplexDatabase::open(&database_path, OpenMode::Migrate).unwrap();
        let user = auth::development_sign_in(&mut database, now).unwrap().user;
        let time = rfc3339_millis(now);
        database.connection().execute("INSERT INTO suplex_companies (id,name,status,created_at) VALUES ('auto_company','Automatic','active',?1)", [&time]).unwrap();
        database.connection().execute("INSERT INTO suplex_projects (id,company_id,name,repository_path,worktree_root,repository_identity,base_branch,setup_command,verification_command,root_profile_id,worker_profile_id,created_at,updated_at) VALUES ('auto_project','auto_company','Project',?1,?2,NULL,'main','','','root_profile','worker_profile',?3,?3)", params![repository_path.to_string_lossy(),worktree_root.to_string_lossy(),time]).unwrap();
        Fixture {
            base,
            repository_path,
            worktree_root,
            sha,
            database_path,
            user_id: user.id,
        }
    }

    impl Fixture {
        /// A task with `status`, last active at `activity`, with a worktree when `worktree`.
        pub(in crate::tasks::archive) fn task(
            &self,
            name: &str,
            status: &str,
            activity: Option<&str>,
            worktree: bool,
        ) -> (String, PathBuf) {
            let mut database =
                SuplexDatabase::open(&self.database_path, OpenMode::ReadWrite).unwrap();
            let profile = json!({"profileId":"profile_root","provider":"codex","model":"gpt-6-sol","reasoningLevel":"medium","serviceTier":"default"});
            let id = repository::new_task_id();
            let branch = format!("task-{name}");
            repository::create(
                &mut database,
                &PreparedTask {
                    id: id.clone(),
                    company_id: "auto_company".into(),
                    project_id: "auto_project".into(),
                    title: format!("Automatic archive {name}"),
                    description: "".into(),
                    configuration: json!({"repository":"owner/repo","baseBranch":"main","baselineSha":self.sha,"capturedAt":OLD,"repositoryPath":self.repository_path,"worktreeRoot":self.worktree_root,"branch":branch,"startingSha":self.sha}),
                    idempotency_key: format!("auto-key-{name}"),
                    request_hash: format!("auto-hash-{name}"),
                    creator: TaskCreator::User(self.user_id.clone()),
                    delivery_target: "pull_request_draft".into(),
                    delivery_intent: serde_json::from_value(json!({"repository":"owner/repo","headBranch":branch,"baseBranch":"main","baselineSha":self.sha,"pullRequestNumber":null})).unwrap(),
                    root_profile: serde_json::from_value(profile.clone()).unwrap(),
                    worker_profile: serde_json::from_value(profile).unwrap(),
                    advisor_profiles: serde_json::from_value(json!({})).unwrap(),
                    issue: None,
                    start_queued: false,
                    copied_from_task_id: None,
                    depends_on: vec![],
                    pull_request_dependencies: vec![],
                    workflow: crate::coordination::workflows::Workflow::Standard,
                },
                Utc::now(),
            )
            .unwrap();
            let path = if worktree {
                worktree::prepare_local_task_worktree(
                    &TaskWorktreeIntent {
                        task_id: id.clone(),
                        repository_path: self.repository_path.clone(),
                        worktree_root: self.worktree_root.clone(),
                        branch,
                        starting_sha: self.sha.clone(),
                    },
                    None,
                )
                .unwrap()
                .path
            } else {
                self.worktree_root.join(&id)
            };
            let connection = database.connection();
            connection
                .execute(
                    "UPDATE suplex_task_controls SET status = ?1, human_question = CASE WHEN ?1 = 'waiting_human' THEN 'Continue?' END, human_question_id = CASE WHEN ?1 = 'waiting_human' THEN 'question' END WHERE task_id = ?2",
                    params![status, id],
                )
                .unwrap();
            if let Some(activity) = activity {
                connection.execute("UPDATE suplex_task_controls SET updated_at = ?1, status_changed_at = ?1 WHERE task_id = ?2", params![activity, id]).unwrap();
                connection
                    .execute(
                        "UPDATE suplex_tasks SET updated_at = ?1 WHERE id = ?2",
                        params![activity, id],
                    )
                    .unwrap();
            }
            (id, path)
        }

        fn set_days(&self, days: i64) {
            let mut database =
                SuplexDatabase::open(&self.database_path, OpenMode::ReadWrite).unwrap();
            let current = environment_settings::read(&database).unwrap();
            environment_settings::update(
                &mut database,
                environment_settings::EnvironmentSettings {
                    auto_archive_after_days: days,
                    ..current
                },
            )
            .unwrap();
        }

        pub(in crate::tasks::archive) fn archived_at(&self, id: &str) -> Option<String> {
            let database = SuplexDatabase::open(&self.database_path, OpenMode::ReadOnly).unwrap();
            database
                .connection()
                .query_row(
                    "SELECT archived_at FROM suplex_tasks WHERE id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .unwrap()
        }

        async fn sweep(&self) -> SweepReport {
            let (_shutdown_tx, shutdown) = watch::channel(false);
            sweep(&self.database_path, &shutdown, Utc::now())
                .await
                .unwrap()
        }
    }

    /// Set `status` but keep the task's last activity at [`OLD`], so only the
    /// status decides whether the task is eligible. A trigger otherwise records
    /// the status change as new activity.
    fn set_status_keeping_old_activity(database: &SuplexDatabase, task: &str, status: &str) {
        let connection = database.connection();
        connection
            .execute(
                "UPDATE suplex_task_controls SET status = ?1, human_question = CASE WHEN ?1 = 'waiting_human' THEN 'Continue?' END, human_question_id = CASE WHEN ?1 = 'waiting_human' THEN 'question' END WHERE task_id = ?2",
                params![status, task],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE suplex_task_controls SET status_changed_at = ?1, updated_at = ?1 WHERE task_id = ?2",
                params![OLD, task],
            )
            .unwrap();
    }

    #[test]
    fn zero_or_out_of_range_days_select_nothing() {
        let now = Utc::now();
        assert_eq!(cutoff(0, now), None);
        assert_eq!(cutoff(-3, now), None);
        assert_eq!(cutoff(i64::MAX, now), None);
        assert_eq!(
            cutoff(30, now),
            Some(rfc3339_millis(now - chrono::Duration::days(30)))
        );
    }

    #[tokio::test]
    async fn sweep_archives_only_old_delivered_and_cancelled_tasks_and_keeps_dirty_files() {
        let fixture = fixture();
        // Oldest first: the failing and dirty candidates come before the others.
        let (broken, _) = fixture.task(
            "broken",
            "delivered",
            Some("2025-12-01T00:00:00.000Z"),
            false,
        );
        let database = SuplexDatabase::open(&fixture.database_path, OpenMode::ReadWrite).unwrap();
        database.connection().execute("UPDATE suplex_tasks SET configuration_json = json_set(configuration_json, '$.repositoryPath', '') WHERE id = ?1", [&broken]).unwrap();
        drop(database);
        let (dirty, dirty_path) =
            fixture.task("dirty", "delivered", Some("2025-12-02T00:00:00.000Z"), true);
        fs::write(dirty_path.join("draft.txt"), "keep\n").unwrap();
        let (delivered, delivered_path) = fixture.task("delivered", "delivered", Some(OLD), true);
        let (second, _) = fixture.task(
            "second",
            "delivered",
            Some("2026-01-02T00:00:00.000Z"),
            false,
        );
        // A cancelled task follows the same rules as a delivered one.
        let (cancelled, cancelled_path) = fixture.task(
            "cancelled",
            "cancelled",
            Some("2025-11-01T00:00:00.000Z"),
            true,
        );
        let (dirty_cancelled, dirty_cancelled_path) = fixture.task(
            "dirty-cancelled",
            "cancelled",
            Some("2025-12-03T00:00:00.000Z"),
            true,
        );
        fs::write(dirty_cancelled_path.join("draft.txt"), "keep\n").unwrap();
        let (recent, recent_path) = fixture.task("recent", "delivered", None, true);
        let (recent_cancelled, recent_cancelled_path) =
            fixture.task("recent-cancelled", "cancelled", None, true);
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

        // 0 turns automatic archive off.
        fixture.set_days(0);
        assert_eq!(fixture.sweep().await, SweepReport::default());
        assert!(fixture.archived_at(&delivered).is_none());
        assert!(delivered_path.exists());
        assert!(fixture.archived_at(&cancelled).is_none());
        assert!(cancelled_path.exists());

        fixture.set_days(30);
        let report = fixture.sweep().await;
        assert_eq!(report.failed, [broken.as_str()]);
        assert_eq!(report.skipped, [dirty.clone(), dirty_cancelled.clone()]);
        assert_eq!(
            report.archived,
            [cancelled.clone(), delivered.clone(), second.clone()]
        );
        assert!(fixture.archived_at(&delivered).is_some());
        assert!(fixture.archived_at(&second).is_some());
        assert!(fixture.archived_at(&cancelled).is_some());
        assert!(!cancelled_path.exists());
        assert!(!delivered_path.exists());
        // The branch stays after the worktree is removed.
        let source = Repository::open(&fixture.repository_path).unwrap();
        assert!(
            source
                .find_branch("task-delivered", git2::BranchType::Local)
                .is_ok()
        );
        drop(source);
        // A skipped dirty task keeps its worktree and its files.
        assert!(fixture.archived_at(&dirty).is_none());
        assert_eq!(
            fs::read_to_string(dirty_path.join("draft.txt")).unwrap(),
            "keep\n"
        );
        assert!(fixture.archived_at(&dirty_cancelled).is_none());
        assert_eq!(
            fs::read_to_string(dirty_cancelled_path.join("draft.txt")).unwrap(),
            "keep\n"
        );
        assert!(fixture.archived_at(&broken).is_none());
        assert!(fixture.archived_at(&recent).is_none());
        assert!(recent_path.exists());
        assert!(fixture.archived_at(&recent_cancelled).is_none());
        assert!(recent_cancelled_path.exists());
        for (id, path) in &unfinished {
            assert!(fixture.archived_at(id).is_none());
            assert!(path.exists());
        }
        assert_eq!(fixture.archived_at(&archived).as_deref(), Some(OLD));

        // Each automatic archive has the audit of a manual one, sent by Suplex.
        let database = SuplexDatabase::open(&fixture.database_path, OpenMode::ReadOnly).unwrap();
        let (count, actors): (i64, i64) = database.connection().query_row(
            "SELECT COUNT(*), COUNT(actor_user_id) + COUNT(actor_agent_id) FROM suplex_audit_events WHERE action = 'task_archived'",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        assert_eq!((count, actors), (3, 0));
        for id in [&delivered, &cancelled] {
            let actions = crate::http::routes::task_reads::task_actions(&database, id).unwrap();
            assert_eq!(actions.len(), 1);
            assert_eq!(actions[0].actor_name, "Suplex");
            assert_eq!(
                actions[0].action,
                crate::http::contracts::task_reads::TaskActivityActionKind::Archived
            );
        }
        drop(database);

        // A later pass retries the skipped tasks once their files are committed or gone.
        fs::remove_file(dirty_path.join("draft.txt")).unwrap();
        fs::remove_file(dirty_cancelled_path.join("draft.txt")).unwrap();
        let report = fixture.sweep().await;
        assert_eq!(report.archived, [dirty.clone(), dirty_cancelled.clone()]);
        assert_eq!(report.failed, [broken]);
        assert!(!dirty_path.exists());
        assert!(!dirty_cancelled_path.exists());
        // Archived tasks are not selected again.
        let report = fixture.sweep().await;
        assert!(report.archived.is_empty());
        fs::remove_dir_all(fixture.base).unwrap();
    }

    #[tokio::test]
    async fn a_task_that_changes_during_the_pass_is_not_archived() {
        let fixture = fixture();
        let (task, path) = fixture.task("reopened", "delivered", Some(OLD), true);
        let database = SuplexDatabase::open(&fixture.database_path, OpenMode::ReadOnly).unwrap();
        let record = repository::task_by_id(&database, &task).unwrap().unwrap();
        let cutoff = cutoff(30, Utc::now()).unwrap();
        assert!(still_eligible(&database, &record, &cutoff).is_ok());
        drop(database);
        // A person moves the task back to the backlog after the selection.
        let database = SuplexDatabase::open(&fixture.database_path, OpenMode::ReadWrite).unwrap();
        set_status_keeping_old_activity(&database, &task, "backlog");
        let record = repository::task_by_id(&database, &task).unwrap().unwrap();
        assert!(still_eligible(&database, &record, &cutoff).is_err());
        // Only a delivered or cancelled task is eligible.
        for (status, eligible) in [
            ("queued", false),
            ("active", false),
            ("waiting_human", false),
            ("cancelled", true),
        ] {
            set_status_keeping_old_activity(&database, &task, status);
            let record = repository::task_by_id(&database, &task).unwrap().unwrap();
            assert_eq!(
                still_eligible(&database, &record, &cutoff).is_ok(),
                eligible,
                "{status}"
            );
        }
        // New activity on a delivered task restarts its count of days.
        set_status_keeping_old_activity(&database, &task, "delivered");
        database
            .connection()
            .execute(
                "UPDATE suplex_tasks SET updated_at = ?1 WHERE id = ?2",
                params![rfc3339_millis(Utc::now()), task],
            )
            .unwrap();
        let record = repository::task_by_id(&database, &task).unwrap().unwrap();
        assert!(still_eligible(&database, &record, &cutoff).is_err());
        drop(database);
        assert_eq!(fixture.sweep().await, SweepReport::default());
        assert!(path.exists());
        fs::remove_dir_all(fixture.base).unwrap();
    }

    #[tokio::test]
    async fn a_cancelled_task_that_changes_during_the_pass_is_not_archived() {
        let fixture = fixture();
        let (task, path) = fixture.task("cancelled", "cancelled", Some(OLD), true);
        let (archived, _) = fixture.task("archived-cancelled", "cancelled", Some(OLD), false);
        let cutoff = cutoff(30, Utc::now()).unwrap();
        let database = SuplexDatabase::open(&fixture.database_path, OpenMode::ReadWrite).unwrap();
        let record = repository::task_by_id(&database, &task).unwrap().unwrap();
        assert!(still_eligible(&database, &record, &cutoff).is_ok());
        // An archived cancelled task is not archived again.
        database
            .connection()
            .execute(
                "UPDATE suplex_tasks SET archived_at = ?1 WHERE id = ?2",
                params![OLD, archived],
            )
            .unwrap();
        let record = repository::task_by_id(&database, &archived)
            .unwrap()
            .unwrap();
        assert!(still_eligible(&database, &record, &cutoff).is_err());
        // A person moves the cancelled task back to the backlog after the selection.
        set_status_keeping_old_activity(&database, &task, "backlog");
        let record = repository::task_by_id(&database, &task).unwrap().unwrap();
        assert!(still_eligible(&database, &record, &cutoff).is_err());
        // New activity on a cancelled task restarts its count of days.
        set_status_keeping_old_activity(&database, &task, "cancelled");
        let record = repository::task_by_id(&database, &task).unwrap().unwrap();
        assert!(still_eligible(&database, &record, &cutoff).is_ok());
        database
            .connection()
            .execute(
                "UPDATE suplex_tasks SET updated_at = ?1 WHERE id = ?2",
                params![rfc3339_millis(Utc::now()), task],
            )
            .unwrap();
        let record = repository::task_by_id(&database, &task).unwrap().unwrap();
        assert!(still_eligible(&database, &record, &cutoff).is_err());
        drop(database);
        assert_eq!(fixture.sweep().await, SweepReport::default());
        assert!(path.exists());
        assert!(fixture.archived_at(&task).is_none());
        fs::remove_dir_all(fixture.base).unwrap();
    }

    #[tokio::test]
    async fn a_task_with_an_active_session_operation_is_retried_later() {
        let fixture = fixture();
        let (busy, path) = fixture.task("busy", "delivered", Some(OLD), true);
        let (busy_cancelled, cancelled_path) = fixture.task(
            "busy-cancelled",
            "cancelled",
            Some("2026-01-01T12:00:00.000Z"),
            true,
        );
        let (other, _) = fixture.task(
            "other",
            "delivered",
            Some("2026-01-02T00:00:00.000Z"),
            false,
        );
        let owner = crate::runtimes::process::inspect_process(std::process::id()).unwrap();
        let database = SuplexDatabase::open(&fixture.database_path, OpenMode::ReadWrite).unwrap();
        for (session, task) in [
            ("busy_session", &busy),
            ("busy_cancelled_session", &busy_cancelled),
        ] {
            database.connection().execute("INSERT INTO suplex_task_sessions (id,task_id,kind,generation,is_current,lifecycle,created_at,updated_at,launch_owner_pid,launch_owner_start_time) VALUES (?1,?2,'root',1,1,'reserved',?3,?3,?4,?5)", params![session, task, OLD, owner.pid, owner.start_time]).unwrap();
        }
        drop(database);
        let report = fixture.sweep().await;
        assert_eq!(report.failed, [busy.clone(), busy_cancelled.clone()]);
        assert_eq!(report.archived, [other]);
        assert!(fixture.archived_at(&busy).is_none());
        assert!(fixture.archived_at(&busy_cancelled).is_none());
        assert!(path.exists());
        assert!(cancelled_path.exists());
        // The operation stops; the next pass archives the task.
        let database = SuplexDatabase::open(&fixture.database_path, OpenMode::ReadWrite).unwrap();
        database.connection().execute("UPDATE suplex_task_sessions SET launch_owner_pid = NULL, launch_owner_start_time = NULL", []).unwrap();
        drop(database);
        assert_eq!(fixture.sweep().await.archived, [busy, busy_cancelled]);
        assert!(!path.exists());
        assert!(!cancelled_path.exists());
        fs::remove_dir_all(fixture.base).unwrap();
    }

    #[tokio::test]
    async fn a_pass_stops_when_the_host_shuts_down() {
        let fixture = fixture();
        let (task, _) = fixture.task("shutdown", "delivered", Some(OLD), false);
        let (_shutdown_tx, shutdown) = watch::channel(true);
        let report = sweep(&fixture.database_path, &shutdown, Utc::now())
            .await
            .unwrap();
        assert_eq!(report, SweepReport::default());
        assert!(fixture.archived_at(&task).is_none());
        fs::remove_dir_all(fixture.base).unwrap();
    }
}
