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
        persistence::{EncodedTurnText, new_turn_id},
        root_session_store::{self, NewTurn, RootObservationRows},
    },
    platform::database::{DatabaseResult, SuplexDatabase},
    profiles::{
        connection_cache::{self, ConnectionKey},
        provider_auth::{login_label, provider_label},
        provider_instances,
        provider_quota::bound_rate_limit_cooldown,
        provider_usage,
    },
    projects::ProjectProviderPolicy,
    shared::time::rfc3339_millis,
    tasks::{
        TaskError,
        control::{
            HarnessKind, ProviderAccountMode, SessionKind, SessionRow, TaskProfile, TurnRow,
        },
    },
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
pub enum SessionAccountResolution {
    /// Proceed with dispatching or observing on this profile.
    Ready(TaskProfile),
    /// Every non-auth-failed, non-signed-out eligible account is in an active runtime
    /// cooldown; leave the session unbound and defer dispatch until `wake_at`.
    CooldownBackoff {
        profile: TaskProfile,
        wake_at: DateTime<Utc>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RateLimitOutcome {
    /// Account is temporarily rate-limited; scheduled automatic retry at `wake_at` on the same sticky account.
    ScheduledRetry { wake_at: DateTime<Utc> },
    /// No near-term automatic retry scheduled (e.g. weekly limit > 6h away).
    Exhausted,
    /// The task, session, or turn no longer owns this work (cancelled, retired, or replaced),
    /// so Suplex neither retries nor asks about it.
    Superseded,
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

/// Ready for a fresh selection: no runtime auth failure, no fresh signed-out probe, no active
/// cooldown, and no freshly observed exhausted window. Unknown observations are ready.
fn is_candidate_ready(candidate: &AccountCandidate, now: DateTime<Utc>) -> bool {
    let key = candidate.connection_key();
    !connection_cache::HOST.auth_failed(&key)
        && !provider_usage::HOST.is_signed_out(&key)
        && !provider_usage::HOST.is_rate_limited(&key, now)
        && !provider_usage::HOST.is_exhausted(&key, now)
}

/// The task's sticky account when it is still eligible; otherwise the first ready candidate in
/// stack order; otherwise the first candidate without a runtime auth failure, so cached
/// observations never block a launch outright.
fn choose_account<'a>(
    candidates: &'a [AccountCandidate],
    sticky: Option<&'a AccountCandidate>,
    now: DateTime<Utc>,
) -> Option<&'a AccountCandidate> {
    sticky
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
        .or_else(|| candidates.first())
}

fn with_account(profile: &TaskProfile, candidate: &AccountCandidate) -> TaskProfile {
    TaskProfile {
        provider_instance_id: Some(candidate.provider_instance_id.clone()),
        instance_home_directory: Some(candidate.home_directory.clone()),
        account_mode: Some(ProviderAccountMode::Cascade),
        account_bound: Some(true),
        ..profile.clone()
    }
}

/// Returns the account bound to an earlier session on the same task for `provider`, if any,
/// so Coordinator, Worker, and Advisor sessions on one task stay sticky to one account.
/// Only a snapshot whose account Suplex selected counts: a reserved delegate snapshot that
/// still waits for selection is not a binding.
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
            && profile.has_bound_account()
        {
            return Ok(Some(profile.provider_instance_id().map(str::to_owned)));
        }
    }
    Ok(None)
}

/// Before dispatching the first turn of a fresh cascading session (no native session bound yet),
/// reuses the task's bound account for this provider when the project policy still allows it,
/// or picks the first ready account in stack order and persists it onto `session.profile_json`.
///
/// The choice is always within the project's eligible pool. An empty pool refuses the launch:
/// it never falls back to the System login.
///
/// Reading the eligible logins and writing the binding happen in one write transaction. A login
/// deletion (`provider_instances::delete`) or a competing first launch is either fully before it,
/// so the choice is recomputed without that login or reuses the other launch's binding, or fully
/// after it, so deletion sees the bound session and keeps the login's home.
pub fn resolve_initial_session_account(
    database: &mut SuplexDatabase,
    rows: &RootObservationRows,
    session: &SessionRow,
    profile: &TaskProfile,
    now: DateTime<Utc>,
) -> DatabaseResult<SessionAccountResolution> {
    // Pinned and legacy profiles keep their account, and a bound snapshot keeps its selection.
    if !profile.is_cascading() || profile.has_bound_account() {
        return Ok(SessionAccountResolution::Ready(profile.clone()));
    }
    // A native session already lives in the account it started on.
    if session.native_session_id.is_some() {
        return Ok(SessionAccountResolution::Ready(profile.clone()));
    }
    let policy = task_provider_policy(rows);
    database.transaction(true, |database| {
        // A competing launch may have bound this session since the caller read it.
        let (stored, native): (Option<String>, Option<String>) = database.connection().query_row(
            "SELECT profile_json, native_session_id FROM suplex_task_sessions WHERE id = ?1",
            [&session.id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if native.is_some() {
            return Ok(SessionAccountResolution::Ready(profile.clone()));
        }
        if let Some(bound) = stored
            .as_deref()
            .and_then(|json| serde_json::from_str::<TaskProfile>(json).ok())
            .filter(TaskProfile::has_bound_account)
        {
            return Ok(SessionAccountResolution::Ready(bound));
        }
        let candidates = eligible_accounts(database, profile.provider, policy.as_ref())?;
        if candidates.is_empty() {
            return Err(TaskError::new(
                format!(
                    "This project allows no {} login. Add a login to the project's allowed logins or select another agent",
                    provider_label(profile.provider)
                ),
                409,
            )
            .into());
        }

        // Stay sticky to the account already chosen for this task and provider when still eligible,
        // unless that sticky login is in an active runtime cooldown and another eligible account
        // can take this fresh unbound session.
        let sticky =
            existing_task_account_for_provider(database, &session.task_id, profile.provider)?
                .and_then(|bound_id| {
                    candidates
                        .iter()
                        .find(|candidate| candidate.provider_instance_id == bound_id)
                });
        let ready_candidate = candidates
            .iter()
            .find(|candidate| is_candidate_ready(candidate, now));

        let chosen = if let Some(sticky_candidate) = sticky
            && !provider_usage::HOST.is_rate_limited(&sticky_candidate.connection_key(), now)
        {
            Some(sticky_candidate)
        } else if let Some(ready) = ready_candidate {
            Some(ready)
        } else if let Some(non_cooled) = candidates.iter().find(|candidate| {
            let key = candidate.connection_key();
            !connection_cache::HOST.auth_failed(&key)
                && !provider_usage::HOST.is_signed_out(&key)
                && !provider_usage::HOST.is_rate_limited(&key, now)
        }) {
            // No mirror gates: an account without an active runtime cooldown is never blocked
            // solely because another account is cooled down or a probe observation looks full.
            Some(non_cooled)
        } else {
            let earliest_cooled = candidates
                .iter()
                .filter(|candidate| {
                    let key = candidate.connection_key();
                    !connection_cache::HOST.auth_failed(&key)
                        && !provider_usage::HOST.is_signed_out(&key)
                })
                .filter_map(|candidate| {
                    provider_usage::HOST
                        .cooldown_until(&candidate.connection_key(), now)
                        .map(|until| (candidate, until))
                })
                .min_by_key(|(_, until)| *until);
            if let Some((earliest_candidate, earliest_until)) = earliest_cooled {
                let wake_at =
                    earliest_until.max(now + Duration::seconds(MIN_AUTO_RETRY_WAIT_SECONDS));
                // Keep session.profile_json unbound so a newly added or recovered login
                // can claim this session on wake.
                return Ok(SessionAccountResolution::CooldownBackoff {
                    profile: with_account(profile, earliest_candidate),
                    wake_at,
                });
            }
            choose_account(&candidates, sticky, now)
        };

        let Some(chosen) = chosen else {
            return Err(TaskError::internal("No eligible login could be selected").into());
        };

        let resolved = with_account(profile, chosen);
        let profile_json = serde_json::to_string(&resolved)?;
        let time = rfc3339_millis(now);
        database.connection().execute(
            "UPDATE suplex_task_sessions SET profile_json = ?1, updated_at = ?2 WHERE id = ?3 AND native_session_id IS NULL",
            params![profile_json, time, session.id],
        )?;
        Ok(SessionAccountResolution::Ready(resolved))
    })
}

/// Durably defers an unadmitted pending turn until `wake_at`, recording the display-only
/// `QuotaWait` notice and updating `suplex_task_controls.wake_at`.
pub fn defer_pending_turn_for_cooldown(
    database: &mut SuplexDatabase,
    session: &SessionRow,
    turn: &TurnRow,
    profile: &TaskProfile,
    wake_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> DatabaseResult<()> {
    let wake_iso = rfc3339_millis(wake_at);
    let time = rfc3339_millis(now);
    let notice = quota_wait_notice(database, session, profile, wake_at, now);
    database.transaction(true, |database| {
        let updated = database.connection().execute(
            "UPDATE suplex_task_turns SET not_before = ?1, updated_at = ?2 WHERE id = ?3 AND status = 'pending_prompt' AND dispatch_attempt_json IS NULL",
            params![wake_iso, time, turn.id],
        )?;
        if updated == 1 {
            database.connection().execute(
                "UPDATE suplex_task_controls SET wake_at = ?1, updated_at = ?2 WHERE task_id = ?3 AND status = 'active'",
                params![wake_iso, time, session.task_id],
            )?;
            dispatch_notice::record(database, &session.task_id, &notice)?;
        }
        Ok(())
    })
}

/// When a quota retry turn may first dispatch. The deadline lives on the turn row, so host
/// sweeps that reschedule `wake_at` and host restarts cannot advance it.
pub fn turn_not_before(
    database: &SuplexDatabase,
    turn_id: &str,
) -> DatabaseResult<Option<DateTime<Utc>>> {
    let value: Option<String> = database
        .connection()
        .query_row(
            "SELECT not_before FROM suplex_task_turns WHERE id = ?1",
            [turn_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    Ok(value
        .and_then(|text| DateTime::parse_from_rfc3339(&text).ok())
        .map(|time| time.with_timezone(&Utc)))
}

/// The retry notice for a turn that waits for its quota reset, shown again on each sweep.
pub fn quota_wait_notice(
    database: &SuplexDatabase,
    session: &SessionRow,
    profile: &TaskProfile,
    not_before: DateTime<Utc>,
    now: DateTime<Utc>,
) -> DispatchNotice {
    let label = login_label(database, profile.provider, profile.provider_instance_id());
    let text =
        format!("{label} reached its limit. Suplex retries automatically when quota resets.");
    let agent = if session.kind == SessionKind::Root {
        DispatchAgent::Coordinator
    } else {
        DispatchAgent::Worker
    };
    DispatchNotice::new(
        DispatchNoticeKind::QuotaWait,
        agent,
        text,
        Some(not_before),
        now,
    )
}

fn retry_wake_for_account(
    key: &ConnectionKey,
    failure_reset: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let wake = failure_reset
        .filter(|dt| *dt > now)
        .or_else(|| provider_usage::HOST.earliest_reset(key, now))?;
    // Compare the exact interval: a reset 500 ms ahead is a positive wait, not zero.
    let wait = wake - now;
    if wait <= Duration::zero() || wait > Duration::seconds(MAX_AUTO_RETRY_WAIT_SECONDS) {
        return None;
    }
    // The retry waits for the reset itself, and at least the minimum wait.
    Some(wake.max(now + Duration::seconds(MIN_AUTO_RETRY_WAIT_SECONDS)))
}

/// The task is active and unarchived, the session is still the current, uncancelled session of
/// its generation, and the rate-limited turn is the session's only open turn of that generation.
/// Mirrors the ownership checks of other coordination commands so a cancelled task or a retired
/// or replaced session is never reactivated.
fn retry_still_owned(
    database: &SuplexDatabase,
    session: &SessionRow,
    turn: &TurnRow,
) -> DatabaseResult<bool> {
    let owned: bool = database.connection().query_row(
        "SELECT EXISTS (SELECT 1 FROM suplex_task_controls c JOIN suplex_tasks t ON t.id = c.task_id JOIN suplex_task_sessions s ON s.task_id = c.task_id JOIN suplex_task_turns u ON u.session_id = s.id WHERE c.task_id = ?1 AND c.status = 'active' AND t.archived_at IS NULL AND s.id = ?2 AND s.generation = ?3 AND s.is_current = 1 AND s.lifecycle <> 'cancelled' AND s.stop_requested_at IS NULL AND (s.kind <> 'root' OR c.root_session_id = s.id) AND u.id = ?4 AND u.generation = s.generation AND NOT EXISTS (SELECT 1 FROM suplex_task_turns o WHERE o.session_id = s.id AND o.id <> u.id AND o.status IN ('pending_prompt','prompted','unknown')))",
        params![session.task_id, session.id, session.generation, turn.id],
        |row| row.get(0),
    )?;
    Ok(owned)
}

/// Records the rate-limit cooldown on this account so new tasks pick another account in the stack,
/// and schedules an automatic deferred retry on this task's sticky account when quota resets
/// within `MAX_AUTO_RETRY_WAIT_SECONDS`. The retry turn stores its deadline in `not_before`.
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
    let raw_reset = resets_at
        .filter(|dt| *dt > now)
        .or_else(|| provider_usage::HOST.earliest_reset(&key, now));
    let cooldown_until = bound_rate_limit_cooldown(raw_reset, now);
    provider_usage::HOST.record_rate_limit_at(&key, cooldown_until, summary, now);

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
    let notice = quota_wait_notice(database, session, profile, wake_at, now);

    database.transaction(true, |database| {
        if !retry_still_owned(database, session, turn)? {
            return Ok(RateLimitOutcome::Superseded);
        }
        // The failed turn completes in the same transaction that enqueues its retry, so an
        // interruption leaves either the open turn (observed again) or both rows.
        if let Some(obs) = terminal_observation_json {
            let completed = database.connection().execute(
                "UPDATE suplex_task_turns SET status = 'completed', terminal_observation = ?1, completed_at = ?2, updated_at = ?2 WHERE id = ?3 AND status IN ('pending_prompt','prompted','unknown')",
                params![EncodedTurnText(obs), time, turn.id],
            )?;
            if completed != 1 {
                return Ok(RateLimitOutcome::Superseded);
            }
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
            "UPDATE suplex_task_turns SET not_before = ?1 WHERE id = ?2",
            params![wake_iso, new_turn],
        )?;
        database.connection().execute(
            "UPDATE suplex_task_controls SET wake_at = ?1, updated_at = ?2 WHERE task_id = ?3 AND status = 'active'",
            params![wake_iso, time, session.task_id],
        )?;
        dispatch_notice::record(database, &session.task_id, &notice)?;
        Ok(RateLimitOutcome::ScheduledRetry { wake_at })
    })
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
            account_bound: Some(true),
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
        assert_eq!(
            restricted[0].provider_instance_id.as_deref(),
            Some("inst_a")
        );
        assert_eq!(
            restricted[1].provider_instance_id.as_deref(),
            Some("inst_b")
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    fn candidate(instance: Option<&str>, home: Option<&str>) -> AccountCandidate {
        AccountCandidate {
            provider: HarnessKind::ClaudeCode,
            provider_instance_id: instance.map(str::to_owned),
            home_directory: home.map(str::to_owned),
            label: instance.unwrap_or("System").to_owned(),
        }
    }

    /// A fresh task skips a System login a fresh probe found signed out and takes the ready
    /// named login, before any runtime launch failed. Unknown observations stay ready, and a
    /// task already bound keeps its account.
    #[test]
    fn a_fresh_task_skips_a_freshly_signed_out_system_login() {
        let now = Utc::now();
        let home = std::env::temp_dir()
            .join(format!("suplex-cascade-signed-out-{}", Uuid::new_v4()))
            .to_string_lossy()
            .into_owned();
        let system = candidate(None, None);
        let named = candidate(Some("inst_named"), Some(&home));
        let candidates = vec![system.clone(), named.clone()];
        let system_key = system.connection_key();
        let observed = |status| provider_usage::AccountQuotaObservation {
            status,
            summary: None,
            account: None,
            plan: None,
            windows: Vec::new(),
            checked_at: rfc3339_millis(now),
            rate_limited_http: false,
        };

        // Unknown observations never block: the System login is first in stack order.
        provider_usage::HOST.forget_for_test(&system_key);
        assert!(is_candidate_ready(&system, now));
        assert_eq!(choose_account(&candidates, None, now), Some(&system));

        provider_usage::HOST.seed_for_test(
            &system_key,
            observed(provider_usage::ProviderQuotaStatus::SignedOut),
        );
        assert!(!connection_cache::HOST.auth_failed(&system_key));
        assert!(!is_candidate_ready(&system, now));
        assert!(is_candidate_ready(&named, now));
        assert_eq!(choose_account(&candidates, None, now), Some(&named));
        // A task already bound to the System login keeps it.
        assert_eq!(
            choose_account(&candidates, Some(&candidates[0]), now),
            Some(&system)
        );
        // With no ready login, the launch still gets a login rather than a gate.
        assert_eq!(choose_account(&candidates[..1], None, now), Some(&system));

        provider_usage::HOST.forget_for_test(&system_key);
    }

    #[test]
    fn a_reset_under_a_second_away_waits_the_minimum_and_one_beyond_six_hours_is_not_automatic() {
        let now = Utc::now();
        let key = ConnectionKey {
            provider: HarnessKind::ClaudeCode,
            home_directory: Some(format!("/tmp/suplex-retry-wake-{}", Uuid::new_v4())),
        };
        let soon = now + Duration::milliseconds(500);
        assert_eq!(
            retry_wake_for_account(&key, Some(soon), now),
            Some(now + Duration::seconds(MIN_AUTO_RETRY_WAIT_SECONDS))
        );
        let limit = now + Duration::seconds(MAX_AUTO_RETRY_WAIT_SECONDS);
        assert_eq!(retry_wake_for_account(&key, Some(limit), now), Some(limit));
        let beyond = limit + Duration::milliseconds(500);
        assert_eq!(retry_wake_for_account(&key, Some(beyond), now), None);
        assert_eq!(
            retry_wake_for_account(&key, Some(now + Duration::hours(7)), now),
            None
        );
        let later = now + Duration::minutes(30);
        assert_eq!(retry_wake_for_account(&key, Some(later), now), Some(later));
    }

    #[test]
    fn resolve_initial_session_account_cascades_skips_cooled_down_and_defers_when_all_cooled_down()
    {
        let (dir, mut db) = test_db();
        let now = Utc::now();
        let now_iso = rfc3339_millis(now);
        let home_a = dir
            .join(format!("claude-a-{}", Uuid::new_v4()))
            .to_string_lossy()
            .into_owned();
        let home_b = dir
            .join(format!("claude-b-{}", Uuid::new_v4()))
            .to_string_lossy()
            .into_owned();
        let key_a = ConnectionKey {
            provider: HarnessKind::ClaudeCode,
            home_directory: Some(home_a.clone()),
        };
        let key_b = ConnectionKey {
            provider: HarnessKind::ClaudeCode,
            home_directory: Some(home_b.clone()),
        };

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

        let cascading_profile = TaskProfile {
            profile_id: "profile_root".into(),
            provider: HarnessKind::ClaudeCode,
            model: "claude-opus-4-6".into(),
            reasoning_level: crate::tasks::control::ReasoningLevel::High,
            service_tier: crate::tasks::control::ServiceTier::Default,
            provider_instance_id: None,
            instance_home_directory: None,
            account_mode: Some(ProviderAccountMode::Cascade),
            account_bound: None,
        };
        let profile_json = serde_json::to_string(&cascading_profile).unwrap();
        let config_json = serde_json::json!({
            "branch": "test",
            "baseBranch": "main",
            "providerPolicy": {
                "allowedProviders": [],
                "allowedInstanceIds": ["inst_a", "inst_b"]
            }
        })
        .to_string();

        db.connection()
            .execute_batch("PRAGMA foreign_keys = OFF;")
            .unwrap();
        for (task_id, session_id) in [
            ("task_1", "sess_1"),
            ("task_2", "sess_2"),
            ("task_3", "sess_3"),
        ] {
            db.connection()
                .execute(
                    "INSERT INTO suplex_tasks (id, company_id, project_id, title, description, configuration_json, idempotency_key, request_hash, creator_user_id, created_at, updated_at) VALUES (?1, 'c1', 'p1', 'T', 'D', ?2, ?1, ?1, 'u1', ?3, ?3)",
                    params![task_id, &config_json, &now_iso],
                )
                .unwrap();
            db.connection()
                .execute(
                    "INSERT INTO suplex_task_controls (task_id, objective, delivery_target, delivery_intent_json, status, root_profile_json, worker_profile_json, workflow, advisor_profiles_json, workflow_state_json, status_changed_at, created_at, updated_at) VALUES (?1, 'T', 'local_worktree', '{\"repository\":\"owner/repo\",\"headBranch\":\"test\",\"baseBranch\":\"main\",\"baselineSha\":\"head\",\"pullRequestNumber\":null}', 'active', ?2, ?2, 'standard', '{}', '{\"version\":1,\"reviews\":[],\"acceptedDelivery\":null,\"deliveryWait\":null,\"completion\":null,\"toolOwner\":null}', ?3, ?3, ?3)",
                    params![task_id, &profile_json, &now_iso],
                )
                .unwrap();
            db.connection()
                .execute(
                    "INSERT INTO suplex_task_sessions (id, task_id, kind, generation, is_current, lifecycle, created_at, updated_at) VALUES (?1, ?2, 'root', 1, 1, 'reserved', ?3, ?3)",
                    params![session_id, task_id, &now_iso],
                )
                .unwrap();
        }

        // 1. Account A cooled down -> Task 1 cascades immediately to healthy Account B.
        let until_a = now + Duration::hours(4);
        provider_usage::HOST.record_rate_limit_at(
            &key_a,
            until_a,
            "Weekly limit reached".into(),
            now,
        );
        let rows1 = root_session_store::root_observation_rows(&db, "task_1").unwrap();
        let sess1 = rows1.root.clone().unwrap();
        let res1 =
            resolve_initial_session_account(&mut db, &rows1, &sess1, &cascading_profile, now)
                .unwrap();
        match res1 {
            SessionAccountResolution::Ready(bound) => {
                assert_eq!(bound.provider_instance_id(), Some("inst_b"));
                assert!(bound.has_bound_account());
            }
            other @ SessionAccountResolution::CooldownBackoff { .. } => {
                panic!("expected Ready(inst_b), got {other:?}")
            }
        }

        // 2. Existing native session keeps its bound profile even if cooled down.
        let mut native_sess = sess1.clone();
        native_sess.native_session_id = Some("native-1".into());
        let bound_a = with_account(
            &cascading_profile,
            &candidate(Some("inst_a"), Some(&home_a)),
        );
        let res_native =
            resolve_initial_session_account(&mut db, &rows1, &native_sess, &bound_a, now).unwrap();
        assert_eq!(res_native, SessionAccountResolution::Ready(bound_a));

        // 3. Account A cooled down + Account B has ONLY a stale/exhausted probe (no runtime cooldown)
        //    -> no mirror gates: Task 2 still launches on Account B!
        provider_usage::HOST.seed_for_test(
            &key_b,
            provider_usage::AccountQuotaObservation {
                status: provider_usage::ProviderQuotaStatus::Ready,
                summary: None,
                account: None,
                plan: None,
                windows: vec![provider_usage::UsageWindow {
                    id: "five_hour".into(),
                    kind: provider_usage::UsageWindowKind::Session,
                    label: "5-hour".into(),
                    used_percent: 100.0,
                    remaining_percent: 0.0,
                    resets_at: Some(rfc3339_millis(now + Duration::hours(2))),
                    window_minutes: Some(300),
                }],
                checked_at: now_iso.clone(),
                rate_limited_http: false,
            },
        );
        let rows2 = root_session_store::root_observation_rows(&db, "task_2").unwrap();
        let sess2 = rows2.root.clone().unwrap();
        let res2 =
            resolve_initial_session_account(&mut db, &rows2, &sess2, &cascading_profile, now)
                .unwrap();
        match res2 {
            SessionAccountResolution::Ready(bound) => {
                assert_eq!(bound.provider_instance_id(), Some("inst_b"));
            }
            other @ SessionAccountResolution::CooldownBackoff { .. } => {
                panic!("probe alone must never block launch, got {other:?}")
            }
        }

        // 4. Both Account A (+4h) and Account B (+2h) have active runtime cooldowns
        //    -> Task 3 returns CooldownBackoff at earliest (+2h) and leaves session.profile_json unbound!
        let until_b = now + Duration::hours(2);
        provider_usage::HOST.record_rate_limit_at(
            &key_b,
            until_b,
            "5-hour limit reached".into(),
            now,
        );
        let rows3 = root_session_store::root_observation_rows(&db, "task_3").unwrap();
        let sess3 = rows3.root.clone().unwrap();
        let res3 =
            resolve_initial_session_account(&mut db, &rows3, &sess3, &cascading_profile, now)
                .unwrap();
        match res3 {
            SessionAccountResolution::CooldownBackoff { wake_at, .. } => {
                assert_eq!(wake_at, until_b);
            }
            other @ SessionAccountResolution::Ready(_) => {
                panic!("expected CooldownBackoff, got {other:?}")
            }
        }
        let stored_profile: Option<String> = db
            .connection()
            .query_row(
                "SELECT profile_json FROM suplex_task_sessions WHERE id = 'sess_3'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            stored_profile, None,
            "deferred cascading session must stay unbound"
        );

        provider_usage::HOST.forget_for_test(&key_a);
        provider_usage::HOST.forget_for_test(&key_b);
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
