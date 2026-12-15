//! Automatic multi-account selection and failover cascading for Coordinator,
//! Worker, and Advisor sessions when a profile uses `ProviderAccountMode::Cascade`.
//!
//! Cascading follows the no-mirror-gates principle:
//! - Fresh quota observations and active runtime cooldowns steer selection toward
//!   the first ready account in the provider's stack order.
//! - Unknown or stale quota observations never block a session from running.
//! - Mid-conversation failover creates a fresh session on the backup account with
//!   a structured handoff prompt while preserving the retired session's profile so
//!   earlier native transcripts stay readable.

use std::collections::HashSet;

use chrono::{DateTime, Duration, Utc};
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

use crate::{
    coordination::{
        dispatch_notice::{self, DispatchAgent, DispatchNotice, DispatchNoticeKind},
        persistence::new_turn_id,
        root_prompts,
        root_session_store::{self, NewTurn, RootObservationRows},
    },
    platform::database::{DatabaseResult, SuplexDatabase},
    profiles::{
        connection_cache::{self, ConnectionKey},
        provider_auth::provider_label,
        provider_instances,
        provider_quota::DEFAULT_COOLDOWN_MINUTES,
        provider_usage,
    },
    projects::ProjectProviderPolicy,
    shared::{hash::sha256_hex, time::rfc3339_millis},
    tasks::control::{HarnessKind, ProviderAccountMode, SessionKind, SessionRow, TaskProfile, TurnRow},
};

/// Maximum automatic deferred wait before escalating to a human (6 hours covers 5-hour windows).
pub const MAX_AUTO_RETRY_WAIT_SECONDS: i64 = 6 * 3600;
/// Minimum deferred wait when retrying after all accounts hit a rate limit.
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

    pub fn matches_profile(&self, profile: &TaskProfile) -> bool {
        self.provider == profile.provider
            && self.provider_instance_id.as_deref() == profile.provider_instance_id()
    }
}

#[derive(Clone, Debug)]
pub enum CascadeFailure {
    RateLimit {
        summary: String,
        resets_at: Option<DateTime<Utc>>,
    },
    AuthFailure {
        summary: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CascadeOutcome {
    /// Automatically rolled the session over to another account in the stack.
    Cascaded { from_label: String, to_label: String },
    /// All accounts are temporarily rate-limited; scheduled automatic retry at `wake_at`.
    ScheduledRetry { wake_at: DateTime<Utc> },
    /// No backup account available and no near-term automatic retry scheduled.
    Exhausted,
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

/// Before dispatching the first turn of a fresh cascading session (no native session bound yet),
/// picks the first ready account in the provider's stack and persists it onto `session.profile_json`.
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
    // If a prior cascade replacement already stamped an account onto this reserved session, keep it.
    if session.replacement.is_some() && session.profile.is_some() {
        return Ok(profile.clone());
    }
    let policy = task_provider_policy(rows);
    let candidates = eligible_accounts(database, profile.provider, policy.as_ref())?;
    if candidates.is_empty() {
        return Ok(profile.clone());
    }
    // First ready candidate in stack order; if none is ready, pick the first non-auth-failed
    // candidate (never hard-block on cached observations).
    let chosen = candidates
        .iter()
        .find(|candidate| is_candidate_ready(candidate, now))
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

/// Collects account keys already attempted in the current cascade chain so we never loop.
fn tried_account_keys(
    database: &SuplexDatabase,
    current_session: &SessionRow,
    current_profile: &TaskProfile,
) -> DatabaseResult<HashSet<Option<String>>> {
    let mut tried = HashSet::new();
    tried.insert(current_profile.provider_instance_id().map(str::to_owned));

    let mut cursor = current_session
        .replacement
        .as_ref()
        .map(|replacement| replacement.session_id.clone());
    let mut depth = 0;
    while let Some(prev_id) = cursor
        && depth < 16
    {
        depth += 1;
        let row: Option<(Option<String>, Option<String>, Option<String>)> = database
            .connection()
            .query_row(
                "SELECT profile_json, replaces_session_id, replacement_reason FROM suplex_task_sessions WHERE id = ?1",
                [&prev_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((profile_json, next_cursor, reason)) = row else {
            break;
        };
        if !reason
            .as_deref()
            .is_some_and(|value| value.starts_with("cascade:"))
        {
            break;
        }
        if let Some(json) = profile_json
            && let Ok(profile) = serde_json::from_str::<TaskProfile>(&json)
        {
            tried.insert(profile.provider_instance_id().map(str::to_owned));
        }
        cursor = next_cursor;
    }
    Ok(tried)
}

fn completed_turn_count(database: &SuplexDatabase, session_id: &str) -> DatabaseResult<i64> {
    let count: i64 = database.connection().query_row(
        "SELECT COUNT(*) FROM suplex_task_turns WHERE session_id = ?1 AND status = 'completed' AND json_extract(terminal_observation, '$.state') = 'completed'",
        [session_id],
        |row| row.get(0),
    )?;
    Ok(count)
}

fn earliest_retry_wake(
    candidates: &[AccountCandidate],
    failure_reset: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let mut earliest = failure_reset.filter(|dt| *dt > now);
    for candidate in candidates {
        let key = candidate.connection_key();
        if let Some(reset) = provider_usage::HOST.earliest_reset(&key, now) {
            earliest = Some(match earliest {
                Some(current) => current.min(reset),
                None => reset,
            });
        }
    }
    let wake = earliest?;
    let wait_secs = (wake - now).num_seconds();
    if wait_secs <= 0 || wait_secs > MAX_AUTO_RETRY_WAIT_SECONDS {
        return None;
    }
    let clamped = wait_secs.max(MIN_AUTO_RETRY_WAIT_SECONDS);
    Some(now + Duration::seconds(clamped))
}

fn account_display_label(
    database: &SuplexDatabase,
    profile: &TaskProfile,
) -> String {
    crate::profiles::provider_auth::login_label(
        database,
        profile.provider,
        profile.provider_instance_id(),
    )
}

#[derive(Clone, Copy)]
struct CascadeTarget<'a> {
    session: &'a SessionRow,
    turn: &'a TurnRow,
    profile: &'a TaskProfile,
    now: DateTime<Utc>,
}

/// Inputs describing a failed Worker or Advisor turn eligible for account cascading.
#[derive(Clone, Copy)]
pub struct WorkerFailureContext<'a> {
    pub session: &'a SessionRow,
    pub turn: &'a TurnRow,
    pub profile: &'a TaskProfile,
    pub terminal_observation_json: &'a str,
    pub now: DateTime<Utc>,
}

fn cascade_coordinator_to_account(
    database: &mut SuplexDatabase,
    rows: &RootObservationRows,
    target: CascadeTarget<'_>,
    next: &AccountCandidate,
    reason_summary: &str,
) -> DatabaseResult<CascadeOutcome> {
    let CascadeTarget {
        session,
        turn,
        profile: current_profile,
        now,
    } = target;
    let from_label = account_display_label(database, current_profile);
    let to_label = next.label.clone();
    let next_profile = with_account(current_profile, next);
    let current_profile_json = serde_json::to_string(current_profile)?;
    let next_profile_json = serde_json::to_string(&next_profile)?;
    let prior_completed = completed_turn_count(database, &session.id)?;

    let next_prompt = if prior_completed == 0 {
        turn.prompt_text.clone()
    } else {
        format!(
            "Suplex cascaded this Coordinator session from {from_label} to {to_label} because {from_label} stopped ({reason_summary}).\n\n\
            Task objective:\n{}\n\n\
            Continue from the current worktree and task state. Address the turn that stopped:\n{}",
            rows.control.objective, turn.prompt_text
        )
    };

    let time = rfc3339_millis(now);
    let new_session_id = Uuid::new_v4().to_string();
    let new_turn = new_turn_id(now)?;
    let replacement_reason = format!("cascade:{reason_summary}");
    let notice = DispatchNotice::new(
        DispatchNoticeKind::Dispatch,
        DispatchAgent::Coordinator,
        format!("Cascaded Coordinator from {from_label} to {to_label}."),
        None,
        now,
    );

    database.transaction(true, |database| {
        let generation = root_session_store::next_generation(database, &session.task_id, "root")?;
        database.connection().execute(
            "UPDATE suplex_task_sessions SET is_current = 0, lifecycle = 'cancelled', stopped_at = COALESCE(stopped_at, ?1), stop_requested_at = COALESCE(stop_requested_at, ?1), profile_json = COALESCE(profile_json, ?2), updated_at = ?1 WHERE id = ?3",
            params![time, current_profile_json, session.id],
        )?;
        database.connection().execute(
            "INSERT INTO suplex_task_sessions (id, task_id, kind, generation, is_current, lifecycle, profile_json, replaces_session_id, replacement_reason, created_at, updated_at) VALUES (?1, ?2, 'root', ?3, 1, 'reserved', ?4, ?5, ?6, ?7, ?7)",
            params![new_session_id, session.task_id, generation, next_profile_json, session.id, replacement_reason, time],
        )?;
        root_session_store::insert_pending_turn(
            database,
            &NewTurn {
                id: &new_turn,
                task_id: &session.task_id,
                session_id: &new_session_id,
                generation,
                assignment_hash: None,
                prompt: &next_prompt,
                workflow_input: None,
            },
            &time,
        )?;
        database.connection().execute(
            "UPDATE suplex_task_controls SET root_session_id = ?1, status = 'active', wake_at = ?2, updated_at = ?2 WHERE task_id = ?3",
            params![new_session_id, time, session.task_id],
        )?;
        dispatch_notice::record(database, &session.task_id, &notice)?;
        Ok(())
    })?;

    Ok(CascadeOutcome::Cascaded {
        from_label,
        to_label,
    })
}

fn cascade_worker_to_account(
    database: &mut SuplexDatabase,
    target: CascadeTarget<'_>,
    next: &AccountCandidate,
    terminal_observation_json: &str,
    reason_summary: &str,
) -> DatabaseResult<CascadeOutcome> {
    let CascadeTarget {
        session,
        turn,
        profile: current_profile,
        now,
    } = target;
    let from_label = account_display_label(database, current_profile);
    let to_label = next.label.clone();
    let next_profile = with_account(current_profile, next);
    let current_profile_json = serde_json::to_string(current_profile)?;
    let next_profile_json = serde_json::to_string(&next_profile)?;
    let prior_completed = completed_turn_count(database, &session.id)?;

    let workflow_input: Option<String> = database
        .connection()
        .query_row(
            "SELECT workflow_input_json FROM suplex_task_turns WHERE id = ?1",
            [&turn.id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();

    let (handoff, next_prompt) = if prior_completed == 0 {
        (None, turn.prompt_text.clone())
    } else {
        let (h, p) = root_prompts::worker_replacement_prompt(
            &format!("Account {from_label} reached its quota limit. Continue on {to_label}."),
            None,
            None,
            None,
            &turn.prompt_text,
        );
        (Some(h), p)
    };
    let hash = sha256_hex(next_prompt.as_bytes());
    let time = rfc3339_millis(now);
    let new_session_id = Uuid::new_v4().to_string();
    let new_turn = new_turn_id(now)?;
    let replacement_reason = format!("cascade:{reason_summary}");
    let delegate_slot = session
        .delegate_slot
        .as_deref()
        .unwrap_or("delegate")
        .to_owned();
    let advisor_role = session.advisor_role.map(|r| r.as_str().to_owned());
    let notice = DispatchNotice::new(
        DispatchNoticeKind::Dispatch,
        DispatchAgent::Worker,
        format!("Cascaded Worker from {from_label} to {to_label}."),
        None,
        now,
    );

    database.transaction(true, |database| {
        // Record the failed turn's observation without waking Coordinator.
        database.connection().execute(
            "UPDATE suplex_task_turns SET status = 'completed', terminal_observation = ?1, completed_at = ?2, updated_at = ?2 WHERE id = ?3 AND status <> 'completed'",
            params![terminal_observation_json, time, turn.id],
        )?;
        let generation = root_session_store::next_generation(database, &session.task_id, "worker")?;
        database.connection().execute(
            "UPDATE suplex_task_sessions SET is_current = 0, lifecycle = 'cancelled', stopped_at = COALESCE(stopped_at, ?1), stop_requested_at = COALESCE(stop_requested_at, ?1), profile_json = COALESCE(profile_json, ?2), updated_at = ?1 WHERE id = ?3",
            params![time, current_profile_json, session.id],
        )?;
        database.connection().execute(
            "INSERT INTO suplex_task_sessions (id, task_id, kind, generation, is_current, lifecycle, assignment_hash, advisor_role, delegate_slot, workflow_input_json, profile_json, replaces_session_id, replacement_reason, replacement_handoff, created_at, updated_at) VALUES (?1, ?2, 'worker', ?3, 1, 'reserved', ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?12)",
            params![
                new_session_id,
                session.task_id,
                generation,
                hash,
                advisor_role,
                delegate_slot,
                workflow_input,
                next_profile_json,
                session.id,
                replacement_reason,
                handoff,
                time
            ],
        )?;
        root_session_store::insert_pending_turn(
            database,
            &NewTurn {
                id: &new_turn,
                task_id: &session.task_id,
                session_id: &new_session_id,
                generation,
                assignment_hash: Some(&hash),
                prompt: &next_prompt,
                workflow_input: workflow_input.as_deref(),
            },
            &time,
        )?;
        if session.advisor_role.is_none() {
            database.connection().execute(
                "UPDATE suplex_task_controls SET worker_session_id = ?1, wake_at = ?2, updated_at = ?2 WHERE task_id = ?3",
                params![new_session_id, time, session.task_id],
            )?;
        } else {
            database.connection().execute(
                "UPDATE suplex_task_controls SET wake_at = ?1, updated_at = ?1 WHERE task_id = ?2",
                params![time, session.task_id],
            )?;
        }
        dispatch_notice::record(database, &session.task_id, &notice)?;
        Ok(())
    })?;

    Ok(CascadeOutcome::Cascaded {
        from_label,
        to_label,
    })
}

fn schedule_deferred_retry(
    database: &mut SuplexDatabase,
    target: CascadeTarget<'_>,
    terminal_observation_json: Option<&str>,
    multi_account: bool,
    wake_at: DateTime<Utc>,
) -> DatabaseResult<CascadeOutcome> {
    let CascadeTarget {
        session,
        turn,
        profile,
        now,
    } = target;
    let provider = profile.provider;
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
    let label = provider_label(provider);
    let text = if multi_account {
        format!("All {label} accounts reached their limit. Suplex retries automatically when quota resets.")
    } else {
        format!("{label} reached its limit. Suplex retries automatically when quota resets.")
    };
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

    Ok(CascadeOutcome::ScheduledRetry { wake_at })
}

/// Handles a rate-limit or auth failure on a Coordinator turn by cascading to the next
/// eligible account in the stack, or scheduling an automatic retry when quota resets.
pub fn handle_root_failure(
    database: &mut SuplexDatabase,
    rows: &RootObservationRows,
    session: &SessionRow,
    turn: &TurnRow,
    profile: &TaskProfile,
    failure: CascadeFailure,
    now: DateTime<Utc>,
) -> DatabaseResult<CascadeOutcome> {
    let key = ConnectionKey {
        provider: profile.provider,
        home_directory: profile.instance_home_directory().map(str::to_owned),
    };
    let (reason_summary, failure_reset) = match &failure {
        CascadeFailure::RateLimit { summary, resets_at } => {
            let cooldown_until = resets_at
                .filter(|dt| *dt > now)
                .or_else(|| provider_usage::HOST.earliest_reset(&key, now))
                .unwrap_or_else(|| now + Duration::minutes(DEFAULT_COOLDOWN_MINUTES));
            provider_usage::HOST.record_rate_limit(&key, cooldown_until, summary.clone());
            (summary.clone(), Some(cooldown_until))
        }
        CascadeFailure::AuthFailure { summary } => (summary.clone(), None),
    };

    let policy = task_provider_policy(rows);
    let candidates = if profile.is_cascading() {
        eligible_accounts(database, profile.provider, policy.as_ref())?
    } else {
        Vec::new()
    };

    let target = CascadeTarget {
        session,
        turn,
        profile,
        now,
    };

    if profile.is_cascading() {
        let tried = tried_account_keys(database, session, profile)?;
        if let Some(next) = candidates.iter().find(|candidate| {
            !candidate.matches_profile(profile)
                && !tried.contains(&candidate.provider_instance_id)
                && is_candidate_ready(candidate, now)
        }) {
            return cascade_coordinator_to_account(database, rows, target, next, &reason_summary);
        }
    }

    if matches!(failure, CascadeFailure::RateLimit { .. }) {
        let single_candidate = AccountCandidate {
            provider: profile.provider,
            provider_instance_id: profile.provider_instance_id().map(str::to_owned),
            home_directory: profile.instance_home_directory().map(str::to_owned),
            label: account_display_label(database, profile),
        };
        let pool: Vec<AccountCandidate> = if candidates.is_empty() {
            vec![single_candidate]
        } else {
            candidates
        };
        if let Some(wake_at) = earliest_retry_wake(&pool, failure_reset, now) {
            return schedule_deferred_retry(database, target, None, pool.len() > 1, wake_at);
        }
    }

    Ok(CascadeOutcome::Exhausted)
}

/// Handles a rate-limit or auth failure on a Worker/Advisor turn BEFORE waking Coordinator.
/// When it cascades or schedules a deferred retry, it closes the failed turn directly
/// without waking Coordinator so the assignment finishes seamlessly on the backup account.
pub fn handle_worker_failure(
    database: &mut SuplexDatabase,
    rows: &RootObservationRows,
    context: WorkerFailureContext<'_>,
    failure: CascadeFailure,
) -> DatabaseResult<CascadeOutcome> {
    let WorkerFailureContext {
        session,
        turn,
        profile,
        terminal_observation_json,
        now,
    } = context;
    let target = CascadeTarget {
        session,
        turn,
        profile,
        now,
    };
    let key = ConnectionKey {
        provider: profile.provider,
        home_directory: profile.instance_home_directory().map(str::to_owned),
    };
    let (reason_summary, failure_reset) = match &failure {
        CascadeFailure::RateLimit { summary, resets_at } => {
            let cooldown_until = resets_at
                .filter(|dt| *dt > now)
                .or_else(|| provider_usage::HOST.earliest_reset(&key, now))
                .unwrap_or_else(|| now + Duration::minutes(DEFAULT_COOLDOWN_MINUTES));
            provider_usage::HOST.record_rate_limit(&key, cooldown_until, summary.clone());
            (summary.clone(), Some(cooldown_until))
        }
        CascadeFailure::AuthFailure { summary } => (summary.clone(), None),
    };

    let policy = task_provider_policy(rows);
    let candidates = if profile.is_cascading() {
        eligible_accounts(database, profile.provider, policy.as_ref())?
    } else {
        Vec::new()
    };

    if profile.is_cascading() {
        let tried = tried_account_keys(database, session, profile)?;
        if let Some(next) = candidates.iter().find(|candidate| {
            !candidate.matches_profile(profile)
                && !tried.contains(&candidate.provider_instance_id)
                && is_candidate_ready(candidate, now)
        }) {
            return cascade_worker_to_account(
                database,
                target,
                next,
                terminal_observation_json,
                &reason_summary,
            );
        }
    }

    if matches!(failure, CascadeFailure::RateLimit { .. }) {
        let single_candidate = AccountCandidate {
            provider: profile.provider,
            provider_instance_id: profile.provider_instance_id().map(str::to_owned),
            home_directory: profile.instance_home_directory().map(str::to_owned),
            label: account_display_label(database, profile),
        };
        let pool: Vec<AccountCandidate> = if candidates.is_empty() {
            vec![single_candidate]
        } else {
            candidates
        };
        if let Some(wake_at) = earliest_retry_wake(&pool, failure_reset, now) {
            return schedule_deferred_retry(
                database,
                target,
                Some(terminal_observation_json),
                pool.len() > 1,
                wake_at,
            );
        }
    }

    Ok(CascadeOutcome::Exhausted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::database::OpenMode;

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

        // Restrict to inst_a and inst_b so host system login does not interfere with test isolation.
        let policy = ProjectProviderPolicy {
            allowed_providers: vec![],
            allowed_instance_ids: vec!["inst_a".into(), "inst_b".into()],
        };
        let candidates = eligible_accounts(&db, HarnessKind::ClaudeCode, Some(&policy)).unwrap();
        assert_eq!(candidates.len(), 2);

        // Both have unknown quota -> Account A is ready (no mirror gate).
        assert!(is_candidate_ready(&candidates[0], now));
        assert!(is_candidate_ready(&candidates[1], now));

        // Mark Account A rate-limited -> Account A skipped, Account B selected!
        let key_a = candidates[0].connection_key();
        provider_usage::HOST.record_rate_limit(
            &key_a,
            now + Duration::minutes(20),
            "5-hour limit reached".into(),
        );
        assert!(!is_candidate_ready(&candidates[0], now));
        assert!(is_candidate_ready(&candidates[1], now));

        // Clean up global cache state.
        provider_usage::HOST.clear_rate_limit(&key_a);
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

        // Unrestricted: System -> Account A (sort 10) -> Account B (sort 20)
        let all = eligible_accounts(&db, HarnessKind::ClaudeCode, None).unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].provider_instance_id, None);
        assert_eq!(all[1].provider_instance_id.as_deref(), Some("inst_a"));
        assert_eq!(all[2].provider_instance_id.as_deref(), Some("inst_b"));

        // Policy allowing only dedicated instances A and B excludes System login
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
