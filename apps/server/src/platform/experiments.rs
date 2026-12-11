//! Host-wide opt-in experiments stored in `suplex_experiments`.
//!
//! Every active experiment is declared in [`Experiment`], [`Experiment::spec`],
//! and [`ALL`].
//! Promoting or removing an experiment needs no database migration and no
//! frontend changes: delete its variant from [`Experiment`], follow the
//! compiler errors to remove its gates, and retired rows in SQLite are
//! ignored automatically.

use std::{collections::HashMap, path::Path};

use rusqlite::{OptionalExtension, params};

use crate::{
    platform::database::{DatabaseResult, OpenMode, SuplexDatabase},
    runtimes::antigravity::cli as antigravity_cli,
    shared::time::now_millis_rfc3339,
};

crate::shared::wire_enum! {
    /// Active opt-in experiments on this host.
    pub enum Experiment {
        TodayPage = "today-page",
        Git2 = "git2",
        Antigravity = "antigravity",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExperimentSpec {
    pub key: Experiment,
    pub label: &'static str,
    pub description: &'static str,
    pub default_enabled: bool,
    /// Optional environment variable (`=1`) that forces this experiment on.
    pub env_override: Option<&'static str>,
}

impl Experiment {
    pub const fn spec(self) -> ExperimentSpec {
        match self {
            Self::TodayPage => ExperimentSpec {
                key: self,
                label: "Today page",
                description: "Show the Today page in the navigation.",
                default_enabled: false,
                env_override: None,
            },
            Self::Git2 => ExperimentSpec {
                key: self,
                label: "Built-in Git",
                description: "Suplex uses libgit2 and the GitHub sign-in to clone, fetch, and push. When this is off, Suplex uses the Git on this host and its credentials.",
                default_enabled: false,
                env_override: None,
            },
            Self::Antigravity => ExperimentSpec {
                key: self,
                label: "Antigravity",
                description: "Suplex runs the Google Antigravity CLI as a provider. Use a personal Google sign-in only on a host that only you use. GEMINI_API_KEY also works.",
                default_enabled: false,
                env_override: Some(antigravity_cli::FLAG),
            },
        }
    }
}

/// Every experiment shown in Settings > Experiments, in display order.
pub const ALL: &[ExperimentSpec] = &[
    Experiment::TodayPage.spec(),
    Experiment::Git2.spec(),
    Experiment::Antigravity.spec(),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExperimentState {
    pub spec: ExperimentSpec,
    /// Effective enabled state (database setting or environment override).
    pub enabled: bool,
    /// True when the experiment is forced on by its environment variable.
    pub overridden_by_env: bool,
}

fn env_override_active(spec: ExperimentSpec, environment: &dyn Fn(&str) -> Option<String>) -> bool {
    spec.env_override
        .is_some_and(|name| environment(name).as_deref() == Some("1"))
}

fn process_env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn stored_enabled(
    database: &SuplexDatabase,
    experiment: Experiment,
) -> DatabaseResult<Option<bool>> {
    Ok(database
        .connection()
        .query_row(
            "SELECT enabled FROM suplex_experiments WHERE key = ?1",
            [experiment.as_str()],
            |row| row.get::<_, bool>(0),
        )
        .optional()?)
}

/// Whether `experiment` is enabled in `database` or forced on in `environment`.
pub fn is_enabled_in(
    database: &SuplexDatabase,
    experiment: Experiment,
    environment: &dyn Fn(&str) -> Option<String>,
) -> bool {
    let spec = experiment.spec();
    if env_override_active(spec, environment) {
        return true;
    }
    stored_enabled(database, experiment)
        .ok()
        .flatten()
        .unwrap_or(spec.default_enabled)
}

/// Whether `experiment` is enabled on this host.
pub fn is_enabled(database: &SuplexDatabase, experiment: Experiment) -> bool {
    is_enabled_in(database, experiment, &process_env)
}

/// Whether `experiment` is enabled for the database at `database_path`, or
/// forced on in `environment`. Used by headless runtime dispatches that hold
/// only the database path.
pub fn is_enabled_at_path_in(
    database_path: &Path,
    experiment: Experiment,
    environment: &dyn Fn(&str) -> Option<String>,
) -> bool {
    let spec = experiment.spec();
    if env_override_active(spec, environment) {
        return true;
    }
    SuplexDatabase::open(database_path, OpenMode::ReadOnly)
        .ok()
        .and_then(|database| stored_enabled(&database, experiment).ok().flatten())
        .unwrap_or(spec.default_enabled)
}

/// Lists all active experiments with their effective states. Unknown keys left
/// over from promoted or retired experiments are ignored.
pub fn list_in(
    database: &SuplexDatabase,
    environment: &dyn Fn(&str) -> Option<String>,
) -> DatabaseResult<Vec<ExperimentState>> {
    let mut statement = database
        .connection()
        .prepare("SELECT key, enabled FROM suplex_experiments")?;
    let stored: HashMap<String, bool> = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(ALL
        .iter()
        .copied()
        .map(|spec| {
            let overridden_by_env = env_override_active(spec, environment);
            let enabled = overridden_by_env
                || stored
                    .get(spec.key.as_str())
                    .copied()
                    .unwrap_or(spec.default_enabled);
            ExperimentState {
                spec,
                enabled,
                overridden_by_env,
            }
        })
        .collect())
}

pub fn list(database: &SuplexDatabase) -> DatabaseResult<Vec<ExperimentState>> {
    list_in(database, &process_env)
}

pub fn set_in(
    database: &mut SuplexDatabase,
    experiment: Experiment,
    enabled: bool,
    environment: &dyn Fn(&str) -> Option<String>,
) -> DatabaseResult<ExperimentState> {
    database.transaction(false, |database| {
        database.connection().execute(
            "INSERT INTO suplex_experiments (key, enabled, updated_at) VALUES (?1, ?2, ?3) ON CONFLICT(key) DO UPDATE SET enabled = excluded.enabled, updated_at = excluded.updated_at",
            params![experiment.as_str(), enabled, now_millis_rfc3339()],
        )?;
        Ok(())
    })?;
    let spec = experiment.spec();
    let overridden_by_env = env_override_active(spec, environment);
    Ok(ExperimentState {
        spec,
        enabled: overridden_by_env || enabled,
        overridden_by_env,
    })
}

pub fn set(
    database: &mut SuplexDatabase,
    experiment: Experiment,
    enabled: bool,
) -> DatabaseResult<ExperimentState> {
    set_in(database, experiment, enabled, &process_env)
}

/// Applies runtime side effects for one experiment toggle.
pub fn apply_runtime(experiment: Experiment, enabled: bool) {
    match experiment {
        Experiment::Git2 => crate::projects::git::set_libgit2_transport(enabled),
        Experiment::TodayPage | Experiment::Antigravity => {}
    }
}

/// Syncs process-wide runtime side effects from `database` (on startup,
/// backup restore, or factory reset).
pub fn sync_runtime(database: &SuplexDatabase) {
    apply_runtime(Experiment::Git2, is_enabled(database, Experiment::Git2));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::database::OpenMode;

    fn database() -> (std::path::PathBuf, SuplexDatabase) {
        let directory =
            std::env::temp_dir().join(format!("suplex-experiments-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let database =
            SuplexDatabase::open(&directory.join("suplex.sqlite"), OpenMode::Migrate).unwrap();
        (directory, database)
    }

    #[test]
    fn experiments_default_off_persist_and_ignore_retired_keys() {
        let (directory, mut database) = database();
        let empty = |_: &str| None;
        for spec in ALL {
            assert_eq!(spec.key.spec(), *spec);
            assert!(!is_enabled_in(&database, spec.key, &empty));
        }
        // Retired rows in SQLite from promoted experiments are ignored cleanly.
        database
            .connection()
            .execute(
                "INSERT INTO suplex_experiments (key, enabled, updated_at) VALUES ('retired-feature', 1, '2026-01-01T00:00:00.000Z')",
                [],
            )
            .unwrap();
        let states = list_in(&database, &empty).unwrap();
        assert_eq!(states.len(), ALL.len());
        assert!(
            states
                .iter()
                .all(|state| !state.enabled && !state.overridden_by_env)
        );

        let updated = set_in(&mut database, Experiment::Antigravity, true, &empty).unwrap();
        assert!(updated.enabled);
        assert!(!updated.overridden_by_env);
        assert!(is_enabled_in(&database, Experiment::Antigravity, &empty));
        assert!(is_enabled_at_path_in(
            &directory.join("suplex.sqlite"),
            Experiment::Antigravity,
            &empty
        ));

        let disabled = set_in(&mut database, Experiment::Antigravity, false, &empty).unwrap();
        assert!(!disabled.enabled);
        assert!(!is_enabled_in(&database, Experiment::Antigravity, &empty));

        let forced = |name: &str| (name == antigravity_cli::FLAG).then(|| "1".to_owned());
        assert!(is_enabled_in(&database, Experiment::Antigravity, &forced));
        let listed = list_in(&database, &forced).unwrap();
        let agy = listed
            .iter()
            .find(|state| state.spec.key == Experiment::Antigravity)
            .unwrap();
        assert!(agy.enabled);
        assert!(agy.overridden_by_env);

        // Only the value `1` forces an experiment on.
        for off in ["", "0", "true", "yes", " 1"] {
            let other = |name: &str| (name == antigravity_cli::FLAG).then(|| off.to_owned());
            assert!(
                !is_enabled_in(&database, Experiment::Antigravity, &other),
                "{off:?}"
            );
        }

        drop(database);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
