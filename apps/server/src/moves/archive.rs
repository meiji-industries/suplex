//! Archive finished Moves after the host's configured number of days without
//! activity, with the task automatic archive's setting and period.
//!
//! A Move is eligible when it is not archived, it has at least one run, no run
//! of it is live in the host terminal registry, and its last activity is older
//! than the cutoff. A Move that was never run is not finished and stays.
//! Archive sets `archived_at` and nothing else: it closes no terminal, deletes
//! no run, and keeps every worktree.

use std::{path::Path, sync::Arc};

use chrono::{DateTime, Utc};
use rusqlite::params;
use tokio::sync::watch;

use crate::{
    platform::{
        database::{DatabaseResult, OpenMode, SuplexDatabase},
        environment_settings,
    },
    shared::time::rfc3339_millis,
    tasks::archive::automatic::{PERIOD, cutoff},
    terminals::host::HostTerminals,
};

/// The most Moves one pass archives.
pub const MAX_ARCHIVES_PER_PASS: usize = 100;
/// The most candidates one pass reads. Live Moves do not hide others until
/// this many are skipped.
const MAX_CANDIDATES_PER_PASS: i64 = 200;

/// The last activity of a Move `m`: its own latest write, or the latest start
/// or end of any of its runs, archived or not. A run without an end counts its
/// start. With no runs the value is NULL, so the Move is never selected.
pub const LAST_ACTIVITY: &str = "MAX(m.updated_at, (SELECT MAX(MAX(r.started_at, COALESCE(r.ended_at, r.started_at))) FROM suplex_move_runs r WHERE r.move_id = m.id))";

/// The stored part of eligibility: not archived, run at least once, and idle
/// since before the cutoff (`?` placeholder `cutoff`).
fn eligible(cutoff: &str) -> String {
    format!(
        "m.archived_at IS NULL AND EXISTS (SELECT 1 FROM suplex_move_runs r WHERE r.move_id = m.id) AND {LAST_ACTIVITY} < {cutoff}"
    )
}

/// What one pass did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SweepReport {
    pub archived: Vec<String>,
    /// Live, or no longer eligible when the pass reached it.
    pub skipped: Vec<String>,
    pub failed: Vec<String>,
}

/// The oldest eligible Moves by their stored state. Liveness is read later,
/// from the host terminals, for each one.
fn candidates(database: &SuplexDatabase, cutoff: &str) -> DatabaseResult<Vec<String>> {
    let mut statement = database.connection().prepare(&format!(
        "SELECT m.id FROM suplex_moves m WHERE {} ORDER BY {LAST_ACTIVITY}, m.id LIMIT ?2",
        eligible("?1")
    ))?;
    Ok(statement
        .query_map(params![cutoff, MAX_CANDIDATES_PER_PASS], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?)
}

/// Archives one Move when it is still eligible. The write takes the database
/// write lock, reads the host terminals, and sets `archived_at` only where the
/// stored conditions still hold. A start opens its terminal while it holds the
/// same lock, so a Move that a person edits, starts, archives, or runs after
/// the selection stays as it is for a later pass. Returns whether it archived.
fn archive_one(
    database: &mut SuplexDatabase,
    terminals: &HostTerminals,
    move_id: &str,
    cutoff: &str,
    now: DateTime<Utc>,
) -> DatabaseResult<bool> {
    database.transaction(false, |database| {
        if super::has_live_run(database, terminals, move_id)? {
            return Ok(false);
        }
        let changed = database.connection().execute(
            &format!(
                "UPDATE suplex_moves AS m SET archived_at = ?1 WHERE m.id = ?2 AND {}",
                eligible("?3")
            ),
            params![rfc3339_millis(now), move_id, cutoff],
        )?;
        Ok(changed == 1)
    })
}

/// One pass: read the setting, select candidates, and archive them in order.
/// The pass stops early when the host shuts down.
pub fn sweep(
    database_path: &Path,
    terminals: &HostTerminals,
    shutdown: &watch::Receiver<bool>,
    now: DateTime<Utc>,
) -> DatabaseResult<SweepReport> {
    let mut report = SweepReport::default();
    let mut database = SuplexDatabase::open(database_path, OpenMode::ReadWrite)?;
    let days = environment_settings::read(&database)?.auto_archive_after_days;
    let Some(cutoff) = cutoff(days, now) else {
        return Ok(report);
    };
    for move_id in candidates(&database, &cutoff)? {
        if *shutdown.borrow() || report.archived.len() >= MAX_ARCHIVES_PER_PASS {
            break;
        }
        match archive_one(&mut database, terminals, &move_id, &cutoff, now) {
            Ok(true) => {
                eprintln!("Suplex archived move {move_id} automatically");
                report.archived.push(move_id);
            }
            Ok(false) => report.skipped.push(move_id),
            Err(error) => {
                eprintln!("Move {move_id} automatic archive will retry: {error}");
                report.failed.push(move_id);
            }
        }
    }
    Ok(report)
}

/// Run a pass when the host starts and then every [`PERIOD`] until shutdown.
pub fn spawn(
    database_path: std::path::PathBuf,
    terminals: Arc<HostTerminals>,
    shutdown: watch::Receiver<bool>,
) {
    let observed = shutdown.clone();
    tokio::spawn(crate::tasks::host::poll_periodically(
        PERIOD,
        shutdown,
        "Move automatic archive",
        move || {
            let path = database_path.clone();
            let terminals = terminals.clone();
            let shutdown = observed.clone();
            async move {
                tokio::task::spawn_blocking(move || {
                    sweep(&path, &terminals, &shutdown, Utc::now()).map(|_| ())
                })
                .await?
            }
        },
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{moves::shell::terminal_id, terminals::host::Spec};
    use std::{fs, path::PathBuf};

    const OLD: &str = "2026-01-01T00:00:00.000Z";
    const ALSO_OLD: &str = "2026-01-02T00:00:00.000Z";

    struct Fixture {
        base: PathBuf,
        database_path: PathBuf,
        terminals: HostTerminals,
    }

    fn fixture() -> Fixture {
        let base =
            std::env::temp_dir().join(format!("suplex-move-archive-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&base).unwrap();
        let database_path = base.join("suplex.sqlite");
        let database = SuplexDatabase::open(&database_path, OpenMode::Migrate).unwrap();
        let time = rfc3339_millis(Utc::now());
        database.connection().execute("INSERT INTO suplex_companies (id,name,status,created_at) VALUES ('move_company','Moves','active',?1)", [&time]).unwrap();
        database.connection().execute("INSERT INTO suplex_projects (id,company_id,name,repository_path,worktree_root,repository_identity,base_branch,setup_command,verification_command,root_profile_id,worker_profile_id,created_at,updated_at) VALUES ('move_project','move_company','Project','/tmp/suplex-move-archive-missing','/tmp/suplex-move-archive-missing-worktrees',NULL,'main','','','root_profile','worker_profile',?1,?1)", [&time]).unwrap();
        Fixture {
            base,
            database_path,
            terminals: HostTerminals::default(),
        }
    }

    impl Fixture {
        fn database(&self) -> SuplexDatabase {
            SuplexDatabase::open(&self.database_path, OpenMode::ReadWrite).unwrap()
        }

        /// A Move last edited at `updated`.
        fn item(&self, id: &str, runner: &str, updated: &str) -> String {
            self.database().connection().execute(
                "INSERT INTO suplex_moves (id, company_id, project_id, name, prompt, runner, confirm, workflow, delivery_target, run_project_tests, visual_evidence, created_at, updated_at) VALUES (?1, 'move_company', 'move_project', ?1, 'echo', ?2, 0, 'standard', 'pull_request_ready', 1, 'off', ?3, ?3)",
                params![id, runner, updated],
            ).unwrap();
            id.to_owned()
        }

        /// A run of `move_id` that started at `started` and, with `ended`,
        /// ended then with `result`.
        fn run(
            &self,
            move_id: &str,
            id: &str,
            started: &str,
            ended: Option<&str>,
            result: Option<&str>,
        ) -> String {
            let runner: String = self
                .database()
                .connection()
                .query_row(
                    "SELECT runner FROM suplex_moves WHERE id = ?1",
                    [move_id],
                    |row| row.get(0),
                )
                .unwrap();
            self.database().connection().execute(
                "INSERT INTO suplex_move_runs (id, move_id, company_id, project_id, move_name, runner, prompt, inputs_json, excluded_pull_requests_json, outcomes_json, started_at, idempotency_key, ended_at, result) VALUES (?1, ?2, 'move_company', 'move_project', ?2, ?3, 'echo', '{}', '[]', '[]', ?4, ?1, ?5, ?6)",
                params![id, move_id, runner, started, ended, result],
            ).unwrap();
            id.to_owned()
        }

        /// Opens the host terminal of `run_id`, as a start does.
        fn live(&self, run_id: &str) {
            let cwd = self.base.join(run_id);
            fs::create_dir_all(&cwd).unwrap();
            self.terminals
                .open(
                    &terminal_id(run_id),
                    Spec::move_run("sleep 600", cwd),
                    80,
                    24,
                )
                .unwrap();
        }

        fn set_days(&self, days: i64) {
            let mut database = self.database();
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

        fn archived_at(&self, id: &str) -> Option<String> {
            self.database()
                .connection()
                .query_row(
                    "SELECT archived_at FROM suplex_moves WHERE id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .unwrap()
        }

        fn sweep_at(&self, now: DateTime<Utc>) -> SweepReport {
            let (_shutdown_tx, shutdown) = watch::channel(false);
            sweep(&self.database_path, &self.terminals, &shutdown, now).unwrap()
        }

        fn sweep(&self) -> SweepReport {
            self.sweep_at(Utc::now())
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    #[tokio::test]
    async fn sweep_archives_old_finished_moves_and_keeps_the_others() {
        let fixture = fixture();
        let now = rfc3339_millis(Utc::now());
        // Ended runs: each result, a run with no recorded result, and task runs.
        let mut finished = Vec::new();
        for (id, result) in [
            ("succeeded", Some("succeeded")),
            ("failed", Some("failed")),
            ("stopped", Some("stopped")),
            ("unknown", None),
        ] {
            let item = fixture.item(id, "script", OLD);
            fixture.run(
                &item,
                &format!("{id}_run"),
                OLD,
                result.map(|_| ALSO_OLD),
                result,
            );
            finished.push(item);
        }
        for runner in ["task", "pull_request_tasks"] {
            let item = fixture.item(runner, runner, OLD);
            fixture.run(&item, &format!("{runner}_run"), OLD, None, None);
            finished.push(item);
        }
        // A Move whose only run is archived is finished too.
        let archived_run = fixture.item("archived_run", "script", OLD);
        fixture.run(
            &archived_run,
            "archived_run_run",
            OLD,
            Some(OLD),
            Some("succeeded"),
        );
        fixture
            .database()
            .connection()
            .execute(
                "UPDATE suplex_move_runs SET archived_at = ?1 WHERE id = 'archived_run_run'",
                [OLD],
            )
            .unwrap();
        finished.push(archived_run);

        let never_run = fixture.item("never_run", "script", OLD);
        let edited = fixture.item("edited", "script", &now);
        fixture.run(&edited, "edited_run", OLD, Some(OLD), Some("succeeded"));
        let recent_start = fixture.item("recent_start", "task", OLD);
        fixture.run(&recent_start, "recent_start_old", OLD, None, None);
        fixture.run(&recent_start, "recent_start_new", &now, None, None);
        // A run that started long ago and ended recently.
        let recent_end = fixture.item("recent_end", "script", OLD);
        fixture.run(
            &recent_end,
            "recent_end_run",
            OLD,
            Some(&now),
            Some("failed"),
        );
        // An archived run counts as activity.
        let recent_archived_run = fixture.item("recent_archived_run", "script", OLD);
        fixture.run(
            &recent_archived_run,
            "recent_archived_run_run",
            &now,
            Some(&now),
            Some("succeeded"),
        );
        fixture
            .database()
            .connection()
            .execute(
                "UPDATE suplex_move_runs SET archived_at = ?1 WHERE id = 'recent_archived_run_run'",
                [&now],
            )
            .unwrap();
        // The host terminal registry is the authority on a live run, also
        // one whose command recorded a result while its login shell stays open.
        let live = fixture.item("live", "prompt", OLD);
        let live_run = fixture.run(&live, "live_run", OLD, Some(OLD), Some("succeeded"));
        fixture.live(&live_run);
        let already = fixture.item("already", "script", OLD);
        fixture.run(&already, "already_run", OLD, Some(OLD), Some("succeeded"));
        fixture
            .database()
            .connection()
            .execute(
                "UPDATE suplex_moves SET archived_at = ?1 WHERE id = 'already'",
                [OLD],
            )
            .unwrap();
        let runs_before: i64 = fixture
            .database()
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM suplex_move_runs WHERE archived_at IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();

        // 0 turns automatic archive off.
        fixture.set_days(0);
        assert_eq!(fixture.sweep(), SweepReport::default());
        assert!(finished.iter().all(|id| fixture.archived_at(id).is_none()));

        fixture.set_days(30);
        let report = fixture.sweep();
        let mut archived = report.archived.clone();
        archived.sort();
        let mut expected = finished.clone();
        expected.sort();
        assert_eq!(archived, expected);
        assert_eq!(report.skipped, [live.as_str()]);
        assert!(report.failed.is_empty());
        for id in [
            &never_run,
            &edited,
            &recent_start,
            &recent_end,
            &recent_archived_run,
            &live,
        ] {
            assert!(fixture.archived_at(id).is_none(), "{id}");
        }
        assert_eq!(fixture.archived_at(&already).as_deref(), Some(OLD));
        // Archive changes only the Move: runs stay, and the live terminal stays open.
        let runs_after: i64 = fixture
            .database()
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM suplex_move_runs WHERE archived_at IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(runs_after, runs_before);
        assert!(fixture.terminals.contains(&terminal_id(&live_run)));

        // The live run ends; the next pass archives its Move. Archived Moves are not selected again.
        fixture
            .terminals
            .close_and_wait(&terminal_id(&live_run))
            .await;
        let report = fixture.sweep();
        assert_eq!(report.archived, [live.as_str()]);
        assert_eq!(fixture.sweep(), SweepReport::default());
    }

    #[tokio::test]
    async fn the_cutoff_is_exclusive() {
        let fixture = fixture();
        fixture.set_days(30);
        let now = Utc::now();
        let cutoff = cutoff(30, now).unwrap();
        let before =
            rfc3339_millis(now - chrono::Duration::days(30) - chrono::Duration::milliseconds(1));
        let at = fixture.item("at", "script", &cutoff);
        fixture.run(&at, "at_run", OLD, Some(&cutoff), Some("succeeded"));
        let older = fixture.item("older", "script", &before);
        fixture.run(&older, "older_run", OLD, Some(&before), Some("succeeded"));
        let report = fixture.sweep_at(now);
        assert_eq!(report.archived, [older]);
        assert!(fixture.archived_at(&at).is_none());
    }

    #[tokio::test]
    async fn a_move_that_changes_after_selection_is_not_archived() {
        let fixture = fixture();
        let now = Utc::now();
        let cutoff = cutoff(30, now).unwrap();
        let mut items = Vec::new();
        for id in ["edited", "started", "live", "archived", "kept"] {
            let item = fixture.item(id, "script", OLD);
            fixture.run(
                &item,
                &format!("{id}_run"),
                OLD,
                Some(OLD),
                Some("succeeded"),
            );
            items.push(item);
        }
        let mut database = fixture.database();
        let mut selected = candidates(&database, &cutoff).unwrap();
        selected.sort();
        let mut expected = items.clone();
        expected.sort();
        assert_eq!(selected, expected);
        // After the selection: a person edits one, starts one, a terminal
        // opens for one, and a person archives one.
        let stamp = rfc3339_millis(Utc::now());
        database
            .connection()
            .execute(
                "UPDATE suplex_moves SET updated_at = ?1 WHERE id = 'edited'",
                [&stamp],
            )
            .unwrap();
        fixture.run("started", "started_new", &stamp, None, None);
        fixture.live("live_run");
        database
            .connection()
            .execute(
                "UPDATE suplex_moves SET archived_at = ?1 WHERE id = 'archived'",
                [OLD],
            )
            .unwrap();
        for id in ["edited", "started", "live", "archived"] {
            assert!(
                !archive_one(&mut database, &fixture.terminals, id, &cutoff, now).unwrap(),
                "{id}"
            );
        }
        assert!(archive_one(&mut database, &fixture.terminals, "kept", &cutoff, now).unwrap());
        for id in ["edited", "started", "live"] {
            assert!(fixture.archived_at(id).is_none(), "{id}");
        }
        assert_eq!(fixture.archived_at("archived").as_deref(), Some(OLD));
        assert!(fixture.archived_at("kept").is_some());
        fixture
            .terminals
            .close_and_wait(&terminal_id("live_run"))
            .await;
    }

    #[tokio::test]
    async fn an_unarchived_move_is_not_archived_again_by_the_next_pass() {
        let fixture = fixture();
        fixture.set_days(30);
        let item = fixture.item("returned", "script", OLD);
        fixture.run(&item, "returned_run", OLD, Some(OLD), Some("succeeded"));
        assert_eq!(fixture.sweep().archived, [item.as_str()]);
        let database = fixture.database();
        crate::moves::set_archived(&database, &fixture.terminals, &item, false).unwrap();
        drop(database);
        assert!(fixture.archived_at(&item).is_none());
        assert_eq!(fixture.sweep(), SweepReport::default());
        assert!(fixture.archived_at(&item).is_none());
    }

    #[tokio::test]
    async fn a_pass_stops_when_the_host_shuts_down() {
        let fixture = fixture();
        fixture.set_days(30);
        let item = fixture.item("shutdown", "script", OLD);
        fixture.run(&item, "shutdown_run", OLD, Some(OLD), Some("succeeded"));
        let (_shutdown_tx, shutdown) = watch::channel(true);
        let report = sweep(
            &fixture.database_path,
            &fixture.terminals,
            &shutdown,
            Utc::now(),
        )
        .unwrap();
        assert_eq!(report, SweepReport::default());
        assert!(fixture.archived_at(&item).is_none());
    }
}
