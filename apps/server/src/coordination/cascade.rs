//! Task-sticky multi-account selection and automatic cooldown retry for Coordinator,
//! Worker, and Advisor sessions when a profile uses `ProviderAccountMode::Cascade`.
//!
//! Account selection follows two rules:
//! - **Task-sticky**: when a task launches its first session for a provider, Suplex
//!   picks the first ready eligible account in stack order and binds it to that task.
//!   Subsequent sessions on the same task and provider reuse that account so one task
//!   never spans multiple accounts.
//! - **No mirror gates**: fresh quota observations and active runtime cooldowns steer
//!   new tasks toward the first ready account, while unknown or stale observations
//!   never block a session from running.

use chrono::{DateTime, Duration, Utc};
use rusqlite::{OptionalExtension, params};

use crate::{
    coordination::{
        dispatch_notice::{self, DispatchAgent, DispatchNotice, DispatchNoticeKind},
        persistence::new_turn_id,
        root_session_store::{self, NewTurn, RootObservationRows},
    },
    platform::database::{DatabaseResult, SuplexDatabase},
    profiles::{
        connection_cache::{self, ConnectionKey},
        provider_auth::{login_label, provider_label},
        provider_instances,
        provider_quota::DEFAULT_COOLDOWN_MINUTES,
        provider_usage,
    },
    projects::ProjectProviderPolicy,
    shared::time::rfc3339_millis,
    tasks::control::{HarnessKind, ProviderAccountMode, SessionKind, SessionRow, TaskProfile, TurnRow},
};

/// Maximum automatic deferred wait before escalating to a human (6 hours covers 5-hour windows).
pub const MAX_AUTO_RETRY_WAIT_SECONDS: i64 = 6 * 3600;
/// Minimum deferred wait when retrying after an account hits a rate limit.
pub const MIN_AUTO_RETRY_WAIT_SECONDS: i64 = 60;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountCandidate {
    pub provider: HarnessKind,
    pub provider_instance_id: Option<String>,
    pub home_directory: Option<String>,
    pub label: String,
}

impl AccountCandidate {
    pub fn connection_key(&self) -> ConnectionKey {
        ConnectionKey {
            provider: self.provider,
            home_directory: self.home_directory.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RateLimitOutcome {
    /// Account is temporarily rate-limited; scheduled automatic retry at `wake_at` on the same sticky account.
    ScheduledRetry { wake_at: DateTime<Utc> },
    /// No near-term automatic retry scheduled (e.g. weekly limit > 6h away).
    Exhausted,
}

/// Inputs describing a rate-limited turn on a sticky account.
#[derive(Clone, Copy)]
pub struct RateLimitContext<'a> {
    pub session: &'a SessionRow,
    pub turn: &'a TurnRow,
    pub profile: &'a TaskProfile,
    pub terminal_observation_json: Option<&'a str>,
    pub now: DateTime<Utc>,
}

/// Reads the task's captured `ProjectProviderPolicy` from `rows.context["configuration"]`.
pub fn task_provider_policy(rows: &RootObservationRows) -> Option<ProjectProviderPolicy> {
    let value = rows.context.pointer("/configuration/providerPolicy")?;
    if value.is_null() {
        return None;
    }
    serde_json::from_value(value.clone()).ok()
}

/// Returns all accounts for `provider` permitted by `policy`, in stack order
/// (System login first when allowed, then named company instances by `sort_order`).
pub fn eligible_accounts(
    database: &SuplexDatabase,
    provider: HarnessKind,
    policy: Option<&ProjectProviderPolicy>,
) -> DatabaseResult<Vec<AccountCandidate>> {
    let mut accounts = Vec::new();
    let system_allowed = policy.is_none_or(|p| p.allowed_providers.contains(&provider));
    if system_allowed {
        accounts.push(AccountCandidate {
            provider,
            provider_instance_id: None,
            home_directory: None,
            label: format!("{} (System)", provider_label(provider)),
        });
    }
    if provider_instances::supports_instances(provider.as_str()) {
        let instances = provider_instances::list_for_provider(database, provider)?;
        for instance in instances {
            let allowed = policy.is_none_or(|p| p.allowed_instance_ids.contains(&instance.id));
            if allowed {
                accounts.push(AccountCandidate {
                    provider,
                    provider_instance_id: Some(instance.id),
                    home_directory: Some(instance.home_directory),
                    label: instance.label,
                });
            }
        }
    }
    Ok(accounts)
}

fn is_candidate_ready(candidate: &AccountCandidate, now: DateTime<Utc>) -> bool {
    let key = candidate.connection_key();
    !connection_cache::HOST.auth_failed(&key)
        && !provider_usage::HOST.is_rate_limited(&key, now)
        && !provider_usage::HOST.is_exhausted(&key, now)
}

fn with_account(profile: &TaskProfile, candidate: &AccountCandidate) -> TaskProfile {
    TaskProfile {
        provider_instance_id: Some(candidate.provider_instance_id.clone()),
        instance_home_directory: Some(candidate.home_directory.clone()),
        account_mode: Some(ProviderAccountMode::Cascade),
        ..profile.clone()
    }
}

/// Returns the account already bound to an earlier session on the same task for `provider`,
/// if any, so Coordinator and Worker sessions on one task stay sticky to one account.
fn existing_task_account_for_provider(
    database: &SuplexDatabase,
    task_id: &str,
    provider: HarnessKind,
) -> DatabaseResult<Option<Option<String>>> {
    let mut statement = database.connection().prepare(
        "SELECT profile_json FROM suplex_task_sessions WHERE task_id = ?1 AND profile_json IS NOT NULL ORDER BY created_at ASC, id ASC",
    )?;
    let rows = statement.query_map([task_id], |row| row.get::<_, String>(0))?;
    for row in rows {
        let json = row?;
        if let Ok(profile) = serde_json::from_str::<TaskProfile>(&json)
            && profile.provider == provider
        {
            return Ok(Some(profile.provider_instance_id().map(str::to_owned)));
        }
    }
    Ok(None)
}

/// Before dispatching the first turn of a fresh cascading session (no native session bound yet),
/// reuses the task's existing account for this provider when present, or picks the first ready
/// account in stack order and persists it onto `session.profile_json`.
pub fn resolve_initial_session_account(
    database: &mut SuplexDatabase,
    rows: &RootObservationRows,
    session: &SessionRow,
    profile: &TaskProfile,
    now: DateTime<Utc>,
) -> DatabaseResult<TaskProfile> {
    if !profile.is_cascading() || session.native_session_id.is_some() {
        return Ok(profile.clone());
    }
    // If a session already has an explicit profile persisted, keep its bound account.
    if session.profile.is_some() {
        return Ok(profile.clone());
    }
    let policy = task_provider_policy(rows);
    let candidates = eligible_accounts(database, profile.provider, policy.as_ref())?;
    if candidates.is_empty() {
        return Ok(profile.clone());
    }

    // Stay sticky to the account already chosen for this task and provider when still eligible.
    let sticky = existing_task_account_for_provider(database, &session.task_id, profile.provider)?
        .and_then(|bound_id| {
            candidates
                .iter()
                .find(|candidate| candidate.provider_instance_id == bound_id)
        });

    // Otherwise pick the first ready candidate in stack order; if none is ready, pick the first
    // non-auth-failed candidate (never hard-block on cached observations).
    let chosen = sticky
        .or_else(|| {
            candidates
                .iter()
                .find(|candidate| is_candidate_ready(candidate, now))
        })
        .or_else(|| {
            candidates
                .iter()
                .find(|candidate| !connection_cache::HOST.auth_failed(&candidate.connection_key()))
        })
        .unwrap_or(&candidates[0]);

    let resolved = with_account(profile, chosen);
    let profile_json = serde_json::to_string(&resolved)?;
    let time = rfc3339_millis(now);
    database.connection().execute(
        "UPDATE suplex_task_sessions SET profile_json = ?1, updated_at = ?2 WHERE id = ?3 AND native_session_id IS NULL",
        params![profile_json, time, session.id],
    )?;
    Ok(resolved)
}

fn retry_wake_for_account(
    key: &ConnectionKey,
    failure_reset: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let wake = failure_reset
        .filter(|dt| *dt > now)
        .or_else(|| provider_usage::HOST.earliest_reset(key, now))?;
    let wait_secs = (wake - now).num_seconds();
    if wait_secs <= 0 || wait_secs > MAX_AUTO_RETRY_WAIT_SECONDS {
        return None;
    }
    let clamped = wait_secs.max(MIN_AUTO_RETRY_WAIT_SECONDS);
    Some(now + Duration::seconds(clamped))
}

/// Records the rate-limit cooldown on this account so new tasks pick another account in the stack,
/// and schedules an automatic deferred retry on this task's sticky account when quota resets
/// within `MAX_AUTO_RETRY_WAIT_SECONDS`.
pub fn handle_rate_limit(
    database: &mut SuplexDatabase,
    context: RateLimitContext<'_>,
    summary: String,
    resets_at: Option<DateTime<Utc>>,
) -> DatabaseResult<RateLimitOutcome> {
    let RateLimitContext {
        session,
        turn,
        profile,
        terminal_observation_json,
        now,
    } = context;
    let key = ConnectionKey {
        provider: profile.provider,
        home_directory: profile.instance_home_directory().map(str::to_owned),
    };
    let cooldown_until = resets_at
        .filter(|dt| *dt > now)
        .or_else(|| provider_usage::HOST.earliest_reset(&key, now))
        .unwrap_or_else(|| now + Duration::minutes(DEFAULT_COOLDOWN_MINUTES));
    provider_usage::HOST.record_rate_limit(&key, cooldown_until, summary);

    let Some(wake_at) = retry_wake_for_account(&key, Some(cooldown_until), now) else {
        return Ok(RateLimitOutcome::Exhausted);
    };

    let time = rfc3339_millis(now);
    let wake_iso = rfc3339_millis(wake_at);
    let new_turn = new_turn_id(now)?;
    let workflow_input: Option<String> = database
        .connection()
        .query_row(
            "SELECT workflow_input_json FROM suplex_task_turns WHERE id = ?1",
            [&turn.id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    let label = login_label(database, profile.provider, profile.provider_instance_id());
    let text = format!("{label} reached its limit. Suplex retries automatically when quota resets.");
    let agent = if session.kind == SessionKind::Root {
        DispatchAgent::Coordinator
    } else {
        DispatchAgent::Worker
    };
    let notice = DispatchNotice::new(DispatchNoticeKind::IdleWait, agent, text, Some(wake_at), now);

    database.transaction(true, |database| {
        if let Some(obs) = terminal_observation_json {
            database.connection().execute(
                "UPDATE suplex_task_turns SET status = 'completed', terminal_observation = ?1, completed_at = ?2, updated_at = ?2 WHERE id = ?3 AND status <> 'completed'",
                params![obs, time, turn.id],
            )?;
        }
        root_session_store::insert_pending_turn(
            database,
            &NewTurn {
                id: &new_turn,
                task_id: &session.task_id,
                session_id: &session.id,
                generation: session.generation,
                assignment_hash: session.assignment_hash.as_deref(),
                prompt: &turn.prompt_text,
                workflow_input: workflow_input.as_deref(),
            },
            &time,
        )?;
        database.connection().execute(
            "UPDATE suplex_task_controls SET status = 'active', wake_at = ?1, updated_at = ?2 WHERE task_id = ?3",
            params![wake_iso, time, session.task_id],
        )?;
        dispatch_notice::record(database, &session.task_id, &notice)?;
        Ok(())
    })?;

    Ok(RateLimitOutcome::ScheduledRetry { wake_at })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::database::OpenMode;
    use uuid::Uuid;

    fn test_db() -> (std::path::PathBuf, SuplexDatabase) {
        let dir = std::env::temp_dir().join(format!("suplex-cascade-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("suplex.sqlite");
        let db = SuplexDatabase::open(&path, OpenMode::Migrate).unwrap();
        (dir, db)
    }

    #[test]
    fn initial_account_selection_skips_rate_limited_account_without_blocking_unknowns() {
        let (dir, db) = test_db();
        let now = Utc::now();
        let now_iso = rfc3339_millis(now);
        let home_a = dir.join("claude-a").to_string_lossy().into_owned();
        let home_b = dir.join("claude-b").to_string_lossy().into_owned();
        db.connection()
            .execute(
                "INSERT INTO suplex_provider_instances (id, provider, label, home_directory, sort_order, created_at, updated_at) VALUES (?1, 'claude-code', ?2, ?3, ?4, ?5, ?5)",
                params!["inst_a", "Account A", &home_a, 10, &now_iso],
            )
            .unwrap();
        db.connection()
            .execute(
                "INSERT INTO suplex_provider_instances (id, provider, label, home_directory, sort_order, created_at, updated_at) VALUES (?1, 'claude-code', ?2, ?3, ?4, ?5, ?5)",
                params!["inst_b", "Account B", &home_b, 20, &now_iso],
            )
            .unwrap();

        let policy = ProjectProviderPolicy {
            allowed_providers: vec![],
            allowed_instance_ids: vec!["inst_a".into(), "inst_b".into()],
        };
        let candidates = eligible_accounts(&db, HarnessKind::ClaudeCode, Some(&policy)).unwrap();
        assert_eq!(candidates.len(), 2);

        // Both have unknown quota -> Account A is ready (no mirror gate).
        assert!(is_candidate_ready(&candidates[0], now));
        assert!(is_candidate_ready(&candidates[1], now));

        // Mark Account A rate-limited -> Account A skipped, Account B selected for new tasks.
        let key_a = candidates[0].connection_key();
        provider_usage::HOST.record_rate_limit(
            &key_a,
            now + Duration::minutes(20),
            "5-hour limit reached".into(),
        );
        assert!(!is_candidate_ready(&candidates[0], now));
        assert!(is_candidate_ready(&candidates[1], now));

        provider_usage::HOST.clear_rate_limit(&key_a);
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn task_stays_sticky_to_its_assigned_account_across_sessions() {
        let (dir, db) = test_db();
        let now_iso = rfc3339_millis(Utc::now());
        let home_a = dir.join("claude-a").to_string_lossy().into_owned();
        db.connection()
            .execute(
                "INSERT INTO suplex_provider_instances (id, provider, label, home_directory, sort_order, created_at, updated_at) VALUES (?1, 'claude-code', ?2, ?3, ?4, ?5, ?5)",
                params!["inst_a", "Account A", &home_a, 10, &now_iso],
            )
            .unwrap();
        let bound_profile = TaskProfile {
            profile_id: "profile_root".into(),
            provider: HarnessKind::ClaudeCode,
            model: "opus".into(),
            reasoning_level: crate::tasks::control::ReasoningLevel::High,
            service_tier: crate::tasks::control::ServiceTier::Default,
            provider_instance_id: Some(Some("inst_a".into())),
            instance_home_directory: Some(Some(home_a)),
            account_mode: Some(ProviderAccountMode::Cascade),
        };
        let profile_json = serde_json::to_string(&bound_profile).unwrap();
        db.connection()
            .execute_batch("PRAGMA foreign_keys = OFF;")
            .unwrap();
        db.connection()
            .execute(
                "INSERT INTO suplex_task_sessions (id, task_id, kind, generation, is_current, lifecycle, profile_json, created_at, updated_at) VALUES ('sess_root', 'task_sticky', 'root', 1, 1, 'live', ?1, ?2, ?2)",
                params![profile_json, &now_iso],
            )
            .unwrap();

        let existing =
            existing_task_account_for_provider(&db, "task_sticky", HarnessKind::ClaudeCode)
                .unwrap();
        assert_eq!(existing, Some(Some("inst_a".into())));

        // Different provider on the same task has no binding yet.
        let codex_existing =
            existing_task_account_for_provider(&db, "task_sticky", HarnessKind::Codex).unwrap();
        assert_eq!(codex_existing, None);

        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn eligible_accounts_respects_stack_order_and_project_policy() {
        let (dir, db) = test_db();
        let now = rfc3339_millis(Utc::now());
        db.connection()
            .execute(
                "INSERT INTO suplex_provider_instances (id, provider, label, home_directory, sort_order, created_at, updated_at) VALUES (?1, 'claude-code', ?2, ?3, ?4, ?5, ?5)",
                params!["inst_b", "Account B", dir.join("b").to_string_lossy(), 20, now],
            )
            .unwrap();
        db.connection()
            .execute(
                "INSERT INTO suplex_provider_instances (id, provider, label, home_directory, sort_order, created_at, updated_at) VALUES (?1, 'claude-code', ?2, ?3, ?4, ?5, ?5)",
                params!["inst_a", "Account A", dir.join("a").to_string_lossy(), 10, now],
            )
            .unwrap();

        let all = eligible_accounts(&db, HarnessKind::ClaudeCode, None).unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].provider_instance_id, None);
        assert_eq!(all[1].provider_instance_id.as_deref(), Some("inst_a"));
        assert_eq!(all[2].provider_instance_id.as_deref(), Some("inst_b"));

        let policy = ProjectProviderPolicy {
            allowed_providers: vec![],
            allowed_instance_ids: vec!["inst_a".into(), "inst_b".into()],
        };
        let restricted = eligible_accounts(&db, HarnessKind::ClaudeCode, Some(&policy)).unwrap();
        assert_eq!(restricted.len(), 2);
        assert_eq!(restricted[0].provider_instance_id.as_deref(), Some("inst_a"));
        assert_eq!(restricted[1].provider_instance_id.as_deref(), Some("inst_b"));

        std::fs::remove_dir_all(dir).unwrap();
    }
}
