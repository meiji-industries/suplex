//! Host-wide read-only provider quota and rate-limit observation cache.
//!
//! Fetches subscription utilization windows (for example 5-hour and weekly
//! limits) for Claude Code, Codex CLI, and Antigravity using existing CLI credentials
//! strictly read-only: Suplex never refreshes OAuth tokens, never alters CLI
//! auth files, and caches results for at least 5 minutes per account to avoid
//! upstream throttling.
//!
//! All quota observations are display data and scheduling hints. Unknown or
//! stale observations never block commands or agent execution.

use std::{
    collections::HashMap,
    fs,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use base64::Engine;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use ts_rs::TS;

use crate::{
    profiles::{
        agent_profiles::home_directory,
        connection_cache::{self, ConnectionKey},
        provider_auth::provider_label,
        provider_instances::ProviderInstanceRecord,
        provider_quota::RateLimitFailure,
        provider_readiness,
    },
    runtimes::antigravity::cli as agy,
    shared::time::rfc3339_millis,
    tasks::control::HarnessKind,
};

#[cfg(test)]
pub use crate::profiles::provider_quota::MAX_RATE_LIMIT_COOLDOWN_DAYS;
pub use crate::profiles::provider_quota::bound_rate_limit_cooldown;

crate::shared::wire_enum! {
    /// Classification of one provider quota window.
    pub enum UsageWindowKind {
        Session = "session",
        Weekly = "weekly",
        Model = "model",
        Monthly = "monthly",
        Other = "other",
    }
}

crate::shared::wire_enum! {
    /// Live quota observation state for one provider account.
    pub enum ProviderQuotaStatus {
        Ready = "ready",
        RateLimited = "rate-limited",
        TokenStale = "token-stale",
        TokenExpired = "token-expired",
        Unsupported = "unsupported",
        SignedOut = "signed-out",
        Unavailable = "unavailable",
        Loading = "loading",
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct UsageWindow {
    pub id: String,
    pub kind: UsageWindowKind,
    pub label: String,
    pub used_percent: f64,
    pub remaining_percent: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub resets_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub window_minutes: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct AccountUsageSnapshot {
    pub provider: HarnessKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub provider_instance_id: Option<String>,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub plan: Option<String>,
    pub sort_order: i64,
    pub status: ProviderQuotaStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub summary: Option<String>,
    pub windows: Vec<UsageWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub cooldown_until: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub cooldown_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub checked_at: Option<String>,
    pub stale: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ProviderPoolSummary {
    pub provider: HarnessKind,
    pub label: String,
    pub account_count: u32,
    pub available_accounts: u32,
    pub pooled_windows: Vec<UsageWindow>,
    pub accounts: Vec<AccountUsageSnapshot>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ProviderUsageResponse {
    pub observed_at: String,
    pub providers: Vec<ProviderPoolSummary>,
}

/// Minimum cache TTL between automatic quota probes (5 minutes to avoid Anthropic 429 throttling).
pub const FRESH_FOR: Duration = Duration::from_secs(300);
/// Floor between explicit manual refreshes of one account.
pub const MANUAL_REFRESH_FLOOR: Duration = Duration::from_secs(30);
/// Backoff after receiving HTTP 429 from an upstream usage endpoint.
pub const RATE_LIMIT_BACKOFF: Duration = Duration::from_secs(600);
/// Utilization threshold at or above which an account is treated as exhausted for cascade pre-selection.
pub const EXHAUSTED_USED_PERCENT: f64 = 98.0;

const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, PartialEq)]
pub struct AccountQuotaObservation {
    pub status: ProviderQuotaStatus,
    pub summary: Option<String>,
    pub account: Option<String>,
    pub plan: Option<String>,
    pub windows: Vec<UsageWindow>,
    pub checked_at: String,
    pub rate_limited_http: bool,
}

#[derive(Clone, Debug)]
struct RuntimeCooldown {
    until: DateTime<Utc>,
    reason: String,
}

#[derive(Default)]
struct CacheEntry {
    observed: Option<(Instant, AccountQuotaObservation)>,
    last_good_windows: Vec<UsageWindow>,
    /// When each window id was last observed. A stream event refreshes only the windows it
    /// reports, so a merged older window keeps its own age.
    window_seen: HashMap<String, Instant>,
    last_good_account: Option<String>,
    last_good_plan: Option<String>,
    backoff_until: Option<Instant>,
    cooldown: Option<RuntimeCooldown>,
    probing: bool,
    login_generation: u64,
    /// When the last full quota probe finished. A partial stream event never advances it, so
    /// it alone decides when the next full probe runs.
    probed_at: Option<Instant>,
}

type Fetcher = Arc<
    dyn Fn(ConnectionKey) -> Pin<Box<dyn Future<Output = AccountQuotaObservation> + Send>>
        + Send
        + Sync,
>;

struct ProbingGuard {
    cache: Arc<ProviderUsageCache>,
    key: ConnectionKey,
}

impl Drop for ProbingGuard {
    fn drop(&mut self) {
        if let Ok(mut entries) = self.cache.entries.lock()
            && let Some(entry) = entries.get_mut(&self.key)
        {
            entry.probing = false;
        }
    }
}

pub struct ProviderUsageCache {
    entries: Mutex<HashMap<ConnectionKey, CacheEntry>>,
    fetcher: Fetcher,
    fresh_for: Duration,
    manual_floor: Duration,
}

pub static HOST: LazyLock<Arc<ProviderUsageCache>> = LazyLock::new(|| {
    ProviderUsageCache::new(
        FRESH_FOR,
        MANUAL_REFRESH_FLOOR,
        Arc::new(|key| Box::pin(fetch_account_quota(key))),
    )
});

impl ProviderUsageCache {
    pub fn new(fresh_for: Duration, manual_floor: Duration, fetcher: Fetcher) -> Arc<Self> {
        Arc::new(Self {
            entries: Mutex::default(),
            fetcher,
            fresh_for,
            manual_floor,
        })
    }

    /// Reads the current cached quota for one account without blocking, starting a
    /// background refresh if missing or stale.
    pub fn read(self: &Arc<Self>, key: &ConnectionKey, now: DateTime<Utc>) -> CachedAccountQuota {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = entries.entry(key.clone()).or_default();
        self.clear_expired_cooldown(entry, now);

        let needs_refresh = entry
            .probed_at
            .is_none_or(|at| at.elapsed() >= self.fresh_for);
        let backed_off = entry
            .backoff_until
            .is_some_and(|until| Instant::now() < until);

        if needs_refresh && !backed_off && !entry.probing {
            self.spawn_fetch(entry, key.clone());
        }

        self.snapshot_entry(entry, now)
    }

    /// Triggers a refresh if outside the manual floor and backoff window, and waits
    /// for it to complete (up to `wait_timeout`) if launched.
    pub async fn refresh_keys(self: &Arc<Self>, keys: &[ConnectionKey], wait_timeout: Duration) {
        let mut handles = Vec::new();
        {
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for key in keys {
                let entry = entries.entry(key.clone()).or_default();
                let backed_off = entry
                    .backoff_until
                    .is_some_and(|until| Instant::now() < until);
                let too_recent = entry
                    .probed_at
                    .is_some_and(|at| at.elapsed() < self.manual_floor);
                if !backed_off && !too_recent && !entry.probing {
                    handles.push(self.spawn_fetch(entry, key.clone()));
                }
            }
        }
        if !handles.is_empty() {
            let _ = tokio::time::timeout(wait_timeout, futures::future::join_all(handles)).await;
        }
    }

    fn spawn_fetch(
        self: &Arc<Self>,
        entry: &mut CacheEntry,
        key: ConnectionKey,
    ) -> tokio::task::JoinHandle<()> {
        entry.probing = true;
        let login_generation = entry.login_generation;
        let guard = ProbingGuard {
            cache: self.clone(),
            key: key.clone(),
        };
        let fut = (self.fetcher)(key);
        tokio::spawn(async move {
            let observed = fut.await;
            let mut entries = guard
                .cache
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entry = entries.entry(guard.key.clone()).or_default();
            if entry.login_generation != login_generation {
                // The old login finished probing after the sign-in pane closed.
                return;
            }
            if observed.rate_limited_http {
                entry.backoff_until = Some(Instant::now() + RATE_LIMIT_BACKOFF);
            } else {
                entry.backoff_until = None;
            }
            if !observed.windows.is_empty() {
                entry.last_good_windows = observed.windows.clone();
                let seen = Instant::now();
                entry.window_seen = observed
                    .windows
                    .iter()
                    .map(|window| (window.id.clone(), seen))
                    .collect();
            } else if matches!(
                observed.status,
                ProviderQuotaStatus::Unsupported
                    | ProviderQuotaStatus::SignedOut
                    | ProviderQuotaStatus::TokenExpired
            ) {
                entry.last_good_windows.clear();
            }
            // A probe that answered (signed in, signed out, or expired) states this
            // login's identity now; it replaces the last known one, missing fields
            // included, so a switched or signed-out login never shows the previous
            // email or plan. Only a transient failure keeps the last known identity.
            if observed.status != ProviderQuotaStatus::Unavailable {
                entry.last_good_account = observed.account.clone();
                entry.last_good_plan = observed.plan.clone();
            }
            let probed = Instant::now();
            entry.probed_at = Some(probed);
            entry.observed = Some((probed, observed));
            drop(entries);
            drop(guard);
        })
    }

    fn clear_expired_cooldown(&self, entry: &mut CacheEntry, now: DateTime<Utc>) {
        if entry
            .cooldown
            .as_ref()
            .is_some_and(|cooldown| cooldown.until <= now)
        {
            entry.cooldown = None;
        }
    }

    fn snapshot_entry(&self, entry: &CacheEntry, now: DateTime<Utc>) -> CachedAccountQuota {
        let active_cooldown = entry
            .cooldown
            .as_ref()
            .filter(|cooldown| cooldown.until > now);

        let (base_status, summary, account, plan, windows, checked_at, stale) =
            match &entry.observed {
                None => (
                    if entry.probing {
                        ProviderQuotaStatus::Loading
                    } else {
                        ProviderQuotaStatus::Unavailable
                    },
                    None,
                    entry.last_good_account.clone(),
                    entry.last_good_plan.clone(),
                    entry.last_good_windows.clone(),
                    None,
                    false,
                ),
                Some((_, observed)) => {
                    let is_transient_fail = observed.status == ProviderQuotaStatus::Unavailable
                        && !entry.last_good_windows.is_empty();
                    let windows = if observed.windows.is_empty() && is_transient_fail {
                        entry.last_good_windows.clone()
                    } else {
                        observed.windows.clone()
                    };
                    let status = if is_transient_fail {
                        ProviderQuotaStatus::Ready
                    } else {
                        observed.status
                    };
                    // Identity falls back only across a transient probe failure.
                    let transient = observed.status == ProviderQuotaStatus::Unavailable;
                    (
                        status,
                        observed.summary.clone(),
                        observed
                            .account
                            .clone()
                            .or_else(|| entry.last_good_account.clone().filter(|_| transient)),
                        observed
                            .plan
                            .clone()
                            .or_else(|| entry.last_good_plan.clone().filter(|_| transient)),
                        windows,
                        Some(observed.checked_at.clone()),
                        is_transient_fail,
                    )
                }
            };

        let status = if active_cooldown.is_some() {
            ProviderQuotaStatus::RateLimited
        } else {
            base_status
        };
        // Each window is current only when it was itself read within the freshness interval.
        // A window merged in from an older reading is shown stale and never counts against
        // the account's availability.
        let current_window_ids: Vec<String> = windows
            .iter()
            .filter(|window| !stale && self.window_is_fresh(entry, window))
            .map(|window| window.id.clone())
            .collect();
        let stale = stale
            || (entry.observed.is_some()
                && windows
                    .iter()
                    .any(|window| !current_window_ids.contains(&window.id)));

        CachedAccountQuota {
            status,
            summary,
            account,
            plan,
            windows,
            cooldown_until: active_cooldown.map(|cooldown| rfc3339_millis(cooldown.until)),
            cooldown_reason: active_cooldown.map(|cooldown| cooldown.reason.clone()),
            checked_at,
            stale,
            current_window_ids,
        }
    }

    /// Records a runtime-observed rate limit / quota exhaustion on an account so
    /// cascading immediately shifts traffic to another eligible account.
    #[cfg(test)]
    pub fn record_rate_limit(&self, key: &ConnectionKey, until: DateTime<Utc>, reason: String) {
        self.record_rate_limit_at(key, until, reason, Utc::now());
    }

    /// Records a bounded runtime-observed rate limit relative to `now`, preserving any
    /// longer active cooldown already latched on this account.
    pub fn record_rate_limit_at(
        &self,
        key: &ConnectionKey,
        until: DateTime<Utc>,
        reason: String,
        now: DateTime<Utc>,
    ) {
        let bounded = bound_rate_limit_cooldown(Some(until), now);
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = entries.entry(key.clone()).or_default();
        let effective_until = match &entry.cooldown {
            Some(existing) if existing.until > now => existing.until.max(bounded),
            _ => bounded,
        };
        entry.cooldown = Some(RuntimeCooldown {
            until: effective_until,
            reason,
        });
    }

    /// Clears any runtime rate-limit cooldown after a turn succeeds on this account.
    pub fn clear_rate_limit(&self, key: &ConnectionKey) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = entries.get_mut(key) {
            entry.cooldown = None;
        }
    }

    /// Returns the active runtime cooldown timestamp if this account is currently cooled down.
    pub fn cooldown_until(&self, key: &ConnectionKey, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = entries.get_mut(key)?;
        self.clear_expired_cooldown(entry, now);
        entry.cooldown.as_ref().map(|cooldown| cooldown.until)
    }

    /// True if a runtime turn observed rate limiting on this account and its cooldown has not elapsed.
    pub fn is_rate_limited(&self, key: &ConnectionKey, now: DateTime<Utc>) -> bool {
        self.cooldown_until(key, now).is_some()
    }

    /// True only when fresh quota data shows a primary general window (`session` or `weekly`)
    /// at or above `EXHAUSTED_USED_PERCENT` whose reset time has not yet passed.
    /// Unknown, stale, or unsupported observations always return `false`.
    pub fn is_exhausted(&self, key: &ConnectionKey, now: DateTime<Utc>) -> bool {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(entry) = entries.get(key) else {
            return false;
        };
        if entry
            .cooldown
            .as_ref()
            .is_some_and(|cooldown| cooldown.until > now)
        {
            return true;
        }
        let Some((at, observed)) = &entry.observed else {
            return false;
        };
        if at.elapsed() >= self.fresh_for || observed.status != ProviderQuotaStatus::Ready {
            return false;
        }
        // Only windows read within the freshness interval exclude the account.
        observed.windows.iter().any(|window| {
            self.window_is_fresh(entry, window)
                && matches!(
                    window.kind,
                    UsageWindowKind::Session | UsageWindowKind::Weekly | UsageWindowKind::Monthly
                )
                && window.used_percent >= EXHAUSTED_USED_PERCENT
                && window_reset_in_future(window.resets_at.as_deref(), now)
        })
    }

    /// A window of a ready observation that was itself read within the freshness interval.
    fn window_is_fresh(&self, entry: &CacheEntry, window: &UsageWindow) -> bool {
        entry
            .window_seen
            .get(&window.id)
            .is_some_and(|seen| seen.elapsed() < self.fresh_for)
    }

    /// True when a fresh probe found this login signed out. Unknown or stale observations
    /// return `false`.
    pub fn is_signed_out(&self, key: &ConnectionKey) -> bool {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries
            .get(key)
            .and_then(|entry| entry.observed.as_ref())
            .is_some_and(|(at, observed)| {
                at.elapsed() < self.fresh_for && observed.status == ProviderQuotaStatus::SignedOut
            })
    }

    /// Earliest known reset timestamp for an account: an active cooldown, or an exhausted window
    /// of a fresh, ready observation. An expired observation is ignored: its windows may have
    /// reset since, so it must not lengthen a retry the runtime gave no reset time for.
    pub fn earliest_reset(&self, key: &ConnectionKey, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = entries.get(key)?;
        let cooldown = entry
            .cooldown
            .as_ref()
            .filter(|cooldown| cooldown.until > now)
            .map(|cooldown| cooldown.until);
        let window_reset = entry
            .observed
            .as_ref()
            .filter(|(_, observed)| observed.status == ProviderQuotaStatus::Ready)
            .into_iter()
            .flat_map(|(_, observed)| observed.windows.iter())
            .filter(|window| self.window_is_fresh(entry, window))
            .filter(|window| {
                key.provider != HarnessKind::Antigravity || window.kind != UsageWindowKind::Model
            })
            .filter(|window| window.used_percent >= EXHAUSTED_USED_PERCENT)
            .filter_map(|window| {
                window
                    .resets_at
                    .as_deref()
                    .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
                    .map(|time| time.with_timezone(&Utc))
                    .filter(|time| *time > now)
            })
            .min();
        match (cooldown, window_reset) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    /// Passively ingests a live Claude Code stream-json `rate_limit_event` with zero HTTP calls.
    #[cfg(test)]
    pub fn record_claude_rate_limit_event(&self, key: &ConnectionKey, event: &Value) {
        let _ = self.record_claude_rate_limit_event_at(key, event, Utc::now(), true);
    }

    /// Passively ingests a Claude Code stream-json `rate_limit_event`, updating observed windows
    /// and (when `rejected && latch_rejected`) immediately latching a bounded host-wide runtime
    /// cooldown on `key`.
    pub fn record_claude_rate_limit_event_at(
        &self,
        key: &ConnectionKey,
        event: &Value,
        now: DateTime<Utc>,
        latch_rejected: bool,
    ) -> Option<RateLimitFailure> {
        let parsed = parse_claude_rate_limit_details(event)?;
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = entries.entry(key.clone()).or_default();
        if let Some(window) = parsed.window {
            let now_iso = rfc3339_millis(now);
            let mut merged = entry.last_good_windows.clone();
            let seen = Instant::now();
            // Only the windows this event reports are observed now; merged older windows
            // keep the time they were last read.
            entry.window_seen.insert(window.id.clone(), seen);
            if let Some(existing) = merged.iter_mut().find(|item| item.id == window.id) {
                *existing = window;
            } else {
                merged.push(window);
            }
            entry.last_good_windows = merged.clone();
            let existing_account = entry.last_good_account.clone();
            let existing_plan = entry.last_good_plan.clone();
            entry.observed = Some((
                seen,
                AccountQuotaObservation {
                    status: ProviderQuotaStatus::Ready,
                    summary: None,
                    account: existing_account,
                    plan: existing_plan,
                    windows: merged,
                    checked_at: now_iso,
                    rate_limited_http: false,
                },
            ));
        }
        if parsed.rejected && latch_rejected {
            let until = bound_rate_limit_cooldown(parsed.resets_at, now);
            let reason = claude_rate_limit_reason(parsed.rate_limit_type.as_deref());
            let effective_until = match &entry.cooldown {
                Some(existing) if existing.until > now => existing.until.max(until),
                _ => until,
            };
            entry.cooldown = Some(RuntimeCooldown {
                until: effective_until,
                reason: reason.clone(),
            });
            return Some(RateLimitFailure {
                summary: reason,
                resets_at: Some(until),
            });
        }
        None
    }

    /// A login may have changed. Retain runtime cooldowns and probe backoff.
    pub fn invalidate_login(&self, key: &ConnectionKey) {
        if let Some(entry) = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(key)
        {
            entry.login_generation += 1;
            entry.probed_at = None;
            entry.observed = None;
            entry.last_good_windows.clear();
            entry.last_good_plan = None;
            entry.last_good_account = None;
            entry.window_seen.clear();
        }
    }

    /// Injects a test observation directly.
    #[cfg(test)]
    #[allow(dead_code)]
    pub fn seed_for_test(&self, key: &ConnectionKey, observed: AccountQuotaObservation) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = entries.entry(key.clone()).or_default();
        if !observed.windows.is_empty() {
            entry.last_good_windows = observed.windows.clone();
        }
        let seen = Instant::now();
        entry.window_seen = observed
            .windows
            .iter()
            .map(|window| (window.id.clone(), seen))
            .collect();
        entry.last_good_account = observed.account.clone();
        entry.last_good_plan = observed.plan.clone();
        entry.probed_at = Some(seen);
        entry.observed = Some((seen, observed));
    }

    /// Removes every observation of one account.
    #[cfg(test)]
    pub fn forget_for_test(&self, key: &ConnectionKey) {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(key);
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CachedAccountQuota {
    pub status: ProviderQuotaStatus,
    pub summary: Option<String>,
    pub account: Option<String>,
    pub plan: Option<String>,
    pub windows: Vec<UsageWindow>,
    pub cooldown_until: Option<String>,
    pub cooldown_reason: Option<String>,
    pub checked_at: Option<String>,
    pub stale: bool,
    /// Ids of the windows read within the freshness interval.
    pub current_window_ids: Vec<String>,
}

fn window_reset_in_future(resets_at: Option<&str>, now: DateTime<Utc>) -> bool {
    match resets_at {
        None => true,
        Some(raw) => DateTime::parse_from_rfc3339(raw)
            .map(|parsed| parsed.with_timezone(&Utc) > now)
            .unwrap_or(true),
    }
}

fn tracked_providers(
    instances: &[ProviderInstanceRecord],
    antigravity_enabled: bool,
    installed: impl Fn(HarnessKind) -> bool,
) -> Vec<HarnessKind> {
    [
        HarnessKind::ClaudeCode,
        HarnessKind::Codex,
        HarnessKind::Antigravity,
    ]
    .into_iter()
    .filter(|&provider| {
        if provider == HarnessKind::Antigravity {
            antigravity_enabled && installed(provider)
        } else {
            installed(provider)
                || instances
                    .iter()
                    .any(|instance| instance.provider == provider)
        }
    })
    .collect()
}

fn quota_providers(
    instances: &[ProviderInstanceRecord],
    antigravity_enabled: bool,
) -> Vec<HarnessKind> {
    tracked_providers(instances, antigravity_enabled, |provider| {
        provider_readiness::resolve_executable(provider.as_str()).is_ok()
    })
}

pub fn build_response(
    cache: &Arc<ProviderUsageCache>,
    instances: &[ProviderInstanceRecord],
    antigravity_enabled: bool,
    now: DateTime<Utc>,
) -> ProviderUsageResponse {
    let mut providers = Vec::new();
    for provider in quota_providers(instances, antigravity_enabled) {
        let provider_instances = instances
            .iter()
            .filter(|instance| instance.provider == provider);
        let mut accounts = Vec::new();
        let mut available_accounts = 0_u32;
        // System login (sort_order = 0)
        let system_key = ConnectionKey {
            provider,
            home_directory: None,
        };
        let (account, available) =
            account_snapshot(cache, &system_key, None, "System".into(), 0, now);
        available_accounts += u32::from(available);
        accounts.push(account);
        // Named company instances in stack order
        for instance in provider_instances {
            let key = ConnectionKey {
                provider,
                home_directory: Some(instance.home_directory.clone()),
            };
            let (account, available) = account_snapshot(
                cache,
                &key,
                Some(instance.id.clone()),
                instance.label.clone(),
                instance.sort_order,
                now,
            );
            available_accounts += u32::from(available);
            accounts.push(account);
        }

        let pooled_windows = compute_pooled_windows(&accounts, now);
        let account_count = accounts.len() as u32;
        providers.push(ProviderPoolSummary {
            provider,
            label: provider_label(provider).into(),
            account_count,
            available_accounts,
            pooled_windows,
            accounts,
        });
    }
    ProviderUsageResponse {
        observed_at: rfc3339_millis(now),
        providers,
    }
}

/// Lists every `ConnectionKey` tracked by the provider usage view.
pub fn tracked_keys(
    instances: &[ProviderInstanceRecord],
    antigravity_enabled: bool,
) -> Vec<ConnectionKey> {
    let mut keys = Vec::new();
    for provider in quota_providers(instances, antigravity_enabled) {
        let provider_instances = instances
            .iter()
            .filter(|instance| instance.provider == provider);
        keys.push(ConnectionKey {
            provider,
            home_directory: None,
        });
        for instance in provider_instances {
            keys.push(ConnectionKey {
                provider,
                home_directory: Some(instance.home_directory.clone()),
            });
        }
    }
    keys
}

/// The account's usage row, and whether it counts as available.
fn account_snapshot(
    cache: &Arc<ProviderUsageCache>,
    key: &ConnectionKey,
    provider_instance_id: Option<String>,
    label: String,
    sort_order: i64,
    now: DateTime<Utc>,
) -> (AccountUsageSnapshot, bool) {
    let quota = cache.read(key, now);
    let status = if connection_cache::HOST.auth_failed(key)
        && !matches!(
            quota.status,
            ProviderQuotaStatus::SignedOut | ProviderQuotaStatus::TokenExpired
        ) {
        ProviderQuotaStatus::TokenExpired
    } else {
        quota.status
    };
    let snapshot = AccountUsageSnapshot {
        provider: key.provider,
        provider_instance_id,
        label,
        account: quota.account,
        plan: quota.plan,
        sort_order,
        status,
        summary: quota.summary,
        windows: quota.windows,
        cooldown_until: quota.cooldown_until,
        cooldown_reason: quota.cooldown_reason,
        checked_at: quota.checked_at,
        stale: quota.stale,
    };
    let available = is_account_available(&snapshot, &quota.current_window_ids, now);
    (snapshot, available)
}

/// Ready, and no current primary window is exhausted. A stale window alone never makes an
/// account unavailable, matching the scheduler's per-window freshness.
fn is_account_available(
    account: &AccountUsageSnapshot,
    current_window_ids: &[String],
    now: DateTime<Utc>,
) -> bool {
    if !matches!(account.status, ProviderQuotaStatus::Ready) {
        return false;
    }
    !account.windows.iter().any(|window| {
        current_window_ids.contains(&window.id)
            && matches!(
                window.kind,
                UsageWindowKind::Session | UsageWindowKind::Weekly | UsageWindowKind::Monthly
            )
            && window.used_percent >= EXHAUSTED_USED_PERCENT
            && window_reset_in_future(window.resets_at.as_deref(), now)
    })
}

/// Computes pooled utilization across all accounts that report quota windows for a provider.
pub fn compute_pooled_windows(
    accounts: &[AccountUsageSnapshot],
    now: DateTime<Utc>,
) -> Vec<UsageWindow> {
    let mut pooled = Vec::new();
    for (kind, id, label, default_minutes) in [
        (UsageWindowKind::Session, "pooled_session", "5-hour", 300),
        (UsageWindowKind::Weekly, "pooled_weekly", "Weekly", 10_080),
    ] {
        let matching: Vec<&UsageWindow> = accounts
            .iter()
            .filter(|account| {
                matches!(
                    account.status,
                    ProviderQuotaStatus::Ready | ProviderQuotaStatus::RateLimited
                )
            })
            .filter_map(|account| account.windows.iter().find(|window| window.kind == kind))
            .collect();
        if matching.is_empty() {
            continue;
        }
        let sum_used: f64 = matching.iter().map(|window| window.used_percent).sum();
        let avg_used = (sum_used / matching.len() as f64).clamp(0.0, 100.0);
        let avg_used_rounded = (avg_used * 10.0).round() / 10.0;
        let remaining = ((100.0 - avg_used_rounded) * 10.0).round() / 10.0;
        // Soonest future reset among accounts with usage > 0 (or soonest overall if all 0).
        let resets_at =
            soonest_reset(&matching, now, true).or_else(|| soonest_reset(&matching, now, false));
        let window_minutes = matching
            .first()
            .and_then(|window| window.window_minutes)
            .or(Some(default_minutes));
        pooled.push(UsageWindow {
            id: id.into(),
            kind,
            label: label.into(),
            used_percent: avg_used_rounded,
            remaining_percent: remaining,
            resets_at,
            window_minutes,
        });
    }
    pooled
}

fn soonest_reset(windows: &[&UsageWindow], now: DateTime<Utc>, only_used: bool) -> Option<String> {
    windows
        .iter()
        .filter(|window| !only_used || window.used_percent > 0.0)
        .filter_map(|window| {
            let raw = window.resets_at.as_deref()?;
            let parsed = DateTime::parse_from_rfc3339(raw).ok()?.with_timezone(&Utc);
            (parsed > now).then_some(parsed)
        })
        .min()
        .map(rfc3339_millis)
}

// ---------------------------------------------------------------------------
// Upstream read-only fetchers
// ---------------------------------------------------------------------------

#[cfg(test)]
async fn fetch_account_quota(_key: ConnectionKey) -> AccountQuotaObservation {
    AccountQuotaObservation {
        status: ProviderQuotaStatus::Unavailable,
        summary: Some("Usage probe disabled in unit tests".into()),
        account: None,
        plan: None,
        windows: Vec::new(),
        checked_at: rfc3339_millis(Utc::now()),
        rate_limited_http: false,
    }
}

#[cfg(not(test))]
async fn fetch_account_quota(key: ConnectionKey) -> AccountQuotaObservation {
    match key.provider {
        HarnessKind::ClaudeCode => fetch_claude_quota(key.home_directory.as_deref()).await,
        HarnessKind::Codex => fetch_codex_quota(key.home_directory.as_deref()).await,
        HarnessKind::Antigravity => fetch_antigravity_quota().await,
        HarnessKind::Opencode | HarnessKind::Devin | HarnessKind::Pi | HarnessKind::Omp => {
            AccountQuotaObservation {
                status: ProviderQuotaStatus::Unsupported,
                summary: Some("This provider does not report quota windows.".into()),
                account: None,
                plan: None,
                windows: Vec::new(),
                checked_at: rfc3339_millis(Utc::now()),
                rate_limited_http: false,
            }
        }
    }
}

#[derive(Deserialize)]
struct AgyUsage {
    status: String,
    command: Option<AgyCommand>,
    response: Option<String>,
}

#[derive(Default, Deserialize)]
struct AgyCommand {
    #[serde(default)]
    name: String,
    #[serde(default)]
    data: Option<AgyQuota>,
}

#[derive(Default, Deserialize)]
struct AgyQuota {
    account: Option<String>,
    plan: Option<String>,
    #[serde(default)]
    groups: Vec<AgyGroup>,
}

#[derive(Default, Deserialize)]
struct AgyGroup {
    #[serde(default)]
    name: String,
    #[serde(default)]
    buckets: Vec<AgyBucket>,
}

#[derive(Default, Deserialize)]
struct AgyBucket {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    window: String,
    remaining_fraction: Option<f64>,
    remaining_amount: Option<f64>,
    reset_time: Option<Value>,
}

fn agy_status(status: ProviderQuotaStatus, summary: &str) -> AccountQuotaObservation {
    AccountQuotaObservation {
        status,
        summary: Some(summary.into()),
        account: None,
        plan: None,
        windows: vec![],
        checked_at: rfc3339_millis(Utc::now()),
        rate_limited_http: false,
    }
}

fn agy_failure(message: &str) -> AccountQuotaObservation {
    use ProviderQuotaStatus::*;
    // Never expose CLI diagnostics, which can contain credentials or account details.
    let text = message.to_ascii_lowercase();
    let has = |terms: &[&str]| terms.iter().any(|term| text.contains(term));
    if has(&[
        "429",
        "too many requests",
        "rate limit",
        "resource_exhausted",
    ]) {
        AccountQuotaObservation {
            rate_limited_http: true,
            ..agy_status(
                Unavailable,
                "Antigravity limited usage checks. Suplex waits before retrying.",
            )
        }
    } else if has(&[
        "api key",
        "google_cloud_project",
        "unknown command",
        "unknown subcommand",
        "unknown flag",
        "not supported",
    ]) {
        agy_status(
            Unsupported,
            "Antigravity does not report usage for this configuration.",
        )
    } else if has(&["expired", "invalid_grant"]) {
        agy_status(TokenExpired, "The Antigravity sign-in expired.")
    } else if has(&["stale", "401", "unauthenticated", "refresh token"]) {
        agy_status(TokenStale, "Antigravity could not verify the token.")
    } else if has(&[
        "sign in",
        "not signed in",
        "not logged in",
        "authentication required",
    ]) {
        agy_status(SignedOut, "Sign in to Antigravity.")
    } else {
        agy_status(Unavailable, "Suplex could not check Antigravity usage.")
    }
}

fn parse_agy_usage(stdout: &[u8]) -> AccountQuotaObservation {
    let Ok(payload) = serde_json::from_slice::<AgyUsage>(stdout) else {
        return agy_failure("");
    };
    if payload.status != "SUCCESS" {
        return agy_failure(payload.response.as_deref().unwrap_or_default());
    }
    let Some(command) = payload.command.filter(|command| command.name == "usage") else {
        return agy_failure("");
    };
    let data = command.data.unwrap_or_default();
    let grouped = data.groups.len() > 1;
    let mut windows = Vec::new();
    let mut missing = false;
    for (group_index, mut group) in data.groups.into_iter().enumerate() {
        group
            .buckets
            .sort_by_key(|bucket| match bucket.window.as_str() {
                "5h" => 0,
                "weekly" => 1,
                "monthly" => 2,
                _ => 3,
            });
        for (bucket_index, bucket) in group.buckets.into_iter().enumerate() {
            // A count without a limit cannot be converted into a percentage.
            let Some(fraction) = bucket
                .remaining_fraction
                .filter(|v| (0.0..=1.0).contains(v))
            else {
                missing |= bucket.remaining_amount.is_none() || bucket.remaining_fraction.is_some();
                continue;
            };
            let (kind, label, window_minutes) = match bucket.window.as_str() {
                "5h" => (UsageWindowKind::Session, "5-hour", Some(300)),
                "weekly" => (UsageWindowKind::Weekly, "Weekly", Some(10_080)),
                "monthly" => (UsageWindowKind::Monthly, "Monthly", None),
                _ => (UsageWindowKind::Other, bucket.name.as_str(), None),
            };
            // Exhausting one model group says nothing about the other models.
            windows.push(UsageWindow {
                id: if group.name.is_empty() || bucket.id.is_empty() {
                    format!("agy:{group_index}:{bucket_index}")
                } else {
                    format!("{}:{}", group.name, bucket.id)
                },
                kind: if grouped {
                    UsageWindowKind::Model
                } else {
                    kind
                },
                label: if grouped && !group.name.is_empty() {
                    format!("{label} · {}", group.name)
                } else {
                    label.into()
                },
                used_percent: normalize_percent((1.0 - fraction) * 100.0),
                remaining_percent: normalize_percent(fraction * 100.0),
                resets_at: parse_reset_timestamp(bucket.reset_time.as_ref()),
                window_minutes,
            });
        }
    }
    if windows.is_empty() && missing {
        return agy_failure("");
    }
    let mut result = agy_status(
        ProviderQuotaStatus::Unsupported,
        "Antigravity does not report usage percentages for this plan.",
    );
    result.account = data.account;
    result.plan = data.plan;
    if !windows.is_empty() {
        result.status = ProviderQuotaStatus::Ready;
        result.summary = None;
        result.windows = windows;
    }
    result
}

async fn run_agy_usage(path: &Path, timeout: Duration) -> AccountQuotaObservation {
    let run = |args: &'static [&'static str]| {
        tokio::process::Command::new(path)
            .args(args)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output()
    };
    let probe = async {
        // Older versions can interpret an unknown subcommand as interactive input.
        let version = run(&["--version"]).await.ok()?;
        if !version.status.success() {
            return None;
        }
        if agy::parse_version(&String::from_utf8_lossy(&version.stdout))?
            < agy::USAGE_MINIMUM_VERSION
        {
            return Some(agy_status(
                ProviderQuotaStatus::Unsupported,
                "Antigravity reports usage from version 1.5.22.",
            ));
        }
        let output = run(agy::USAGE_ARGS).await.ok()?;
        Some(if output.status.success() {
            parse_agy_usage(&output.stdout)
        } else {
            agy_failure(&format!(
                "{} {}",
                String::from_utf8_lossy(&output.stderr),
                String::from_utf8_lossy(&output.stdout)
            ))
        })
    };
    tokio::time::timeout(timeout, probe)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| agy_failure(""))
}

#[cfg(not(test))]
async fn fetch_antigravity_quota() -> AccountQuotaObservation {
    if let Some(unsupported) = unsupported_agy_auth(&|key| std::env::var(key).ok()) {
        return unsupported;
    }
    let Ok(path) = provider_readiness::resolve_executable(agy::PROVIDER) else {
        return agy_failure("");
    };
    run_agy_usage(&path, HTTP_TIMEOUT).await
}

fn unsupported_agy_auth(
    environment: &dyn Fn(&str) -> Option<String>,
) -> Option<AccountQuotaObservation> {
    (agy::auth_method(environment) != "oauth-personal").then(|| {
        agy_status(
            ProviderQuotaStatus::Unsupported,
            "Antigravity does not report usage for API keys or Google Cloud projects.",
        )
    })
}

#[derive(Clone, Debug)]
struct ClaudeOAuthCredential {
    access_token: String,
    has_refresh_token: bool,
    expires_at_ms: Option<i64>,
}

#[derive(Clone, Debug, Default)]
struct ClaudeProfileMeta {
    email: Option<String>,
    plan: Option<String>,
}

fn claude_config_dir(home_directory_override: Option<&str>) -> Option<PathBuf> {
    if let Some(dir) = home_directory_override.filter(|dir| !dir.trim().is_empty()) {
        return Some(PathBuf::from(dir));
    }
    if let Ok(env_dir) = std::env::var("CLAUDE_CONFIG_DIR")
        && !env_dir.trim().is_empty()
    {
        return Some(PathBuf::from(env_dir));
    }
    home_directory().map(|home| home.join(".claude"))
}

/// Reads the account email and plan Claude Code recorded for a login. A
/// dedicated login reads only its own home: when that home has no identity,
/// the identity is unknown. Only the System login also reads the host
/// `~/.claude.json`.
fn read_claude_profile_meta(config_dir: &Path, dedicated: bool) -> ClaudeProfileMeta {
    let mut candidates = vec![config_dir.join(".claude.json")];
    if !dedicated && let Some(home) = home_directory() {
        candidates.push(home.join(".claude.json"));
    }
    candidates
        .iter()
        .find_map(|path| claude_profile_meta_at(path))
        .unwrap_or_default()
}

fn claude_profile_meta_at(path: &Path) -> Option<ClaudeProfileMeta> {
    let bytes = fs::read(path).ok()?;
    let value = serde_json::from_slice::<Value>(&bytes).ok()?;
    let oauth = value.get("oauthAccount")?;
    let email = oauth
        .get("emailAddress")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let plan = oauth
        .get("subscriptionType")
        .or_else(|| oauth.get("billingType"))
        .and_then(Value::as_str)
        .map(format_plan_label);
    (email.is_some() || plan.is_some()).then_some(ClaudeProfileMeta { email, plan })
}

fn parse_claude_credentials_json(raw: &str) -> Option<ClaudeOAuthCredential> {
    let value: Value = serde_json::from_str(raw).ok()?;
    let oauth = value.get("claudeAiOauth").unwrap_or(&value);
    let access_token = oauth
        .get("accessToken")
        .or_else(|| oauth.get("access_token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())?
        .to_owned();
    let has_refresh_token = oauth
        .get("refreshToken")
        .or_else(|| oauth.get("refresh_token"))
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty());
    let expires_at_ms = oauth
        .get("expiresAt")
        .or_else(|| oauth.get("expires_at"))
        .and_then(Value::as_i64);
    Some(ClaudeOAuthCredential {
        access_token,
        has_refresh_token,
        expires_at_ms,
    })
}

fn claude_keychain_service_names(custom_config_dir: Option<&Path>) -> Vec<String> {
    let Some(dir) = custom_config_dir else {
        return vec!["Claude Code-credentials".into()];
    };
    let mut paths = Vec::new();
    let literal = dir.to_string_lossy().into_owned();
    let trimmed = literal.trim_end_matches('/').to_owned();
    paths.push(literal);
    if !paths.contains(&trimmed) {
        paths.push(trimmed);
    }
    if let Ok(canonical) = fs::canonicalize(dir) {
        let canon = canonical.to_string_lossy().into_owned();
        if !paths.contains(&canon) {
            paths.push(canon);
        }
    }
    let mut services = Vec::new();
    for candidate in paths {
        let mut hasher = Sha256::new();
        hasher.update(candidate.as_bytes());
        let digest = format!("{:x}", hasher.finalize());
        let service = format!("Claude Code-credentials-{}", &digest[..8]);
        if !services.contains(&service) {
            services.push(service);
        }
    }
    services
}

#[cfg(target_os = "macos")]
async fn read_macos_keychain_password(service: &str) -> Option<String> {
    let output = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::process::Command::new("/usr/bin/security")
            .args(["find-generic-password", "-s", service, "-w"])
            .stdin(std::process::Stdio::null())
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(not(target_os = "macos"))]
async fn read_macos_keychain_password(_service: &str) -> Option<String> {
    None
}

fn pick_freshest_claude_credential(
    candidates: Vec<ClaudeOAuthCredential>,
    now_ms: i64,
) -> Option<ClaudeOAuthCredential> {
    candidates.into_iter().max_by_key(|cred| {
        let tier = match cred.expires_at_ms {
            None => 2,
            Some(exp) if exp > now_ms => 3,
            Some(_) if cred.has_refresh_token => 1,
            Some(_) => 0,
        };
        (tier, cred.expires_at_ms.unwrap_or(i64::MIN))
    })
}

async fn read_claude_credential(
    home_directory_override: Option<&str>,
    config_dir: &Path,
) -> Option<ClaudeOAuthCredential> {
    let mut candidates = Vec::new();
    let is_custom = home_directory_override.is_some()
        || std::env::var("CLAUDE_CONFIG_DIR")
            .ok()
            .is_some_and(|value| !value.trim().is_empty());

    // 1. Plaintext credentials file in config dir
    if let Ok(text) = fs::read_to_string(config_dir.join(".credentials.json"))
        && let Some(cred) = parse_claude_credentials_json(&text)
    {
        candidates.push(cred);
    }
    // 2. XDG credentials file for default login only
    if !is_custom
        && let Some(home) = home_directory()
        && let Ok(text) = fs::read_to_string(home.join(".config/claude/credentials.json"))
        && let Some(cred) = parse_claude_credentials_json(&text)
    {
        candidates.push(cred);
    }
    // 3. macOS Keychain (scoped hash for custom config dirs, legacy name for default)
    let services = claude_keychain_service_names(is_custom.then_some(config_dir));
    for service in services {
        if let Some(raw) = read_macos_keychain_password(&service).await
            && let Some(cred) = parse_claude_credentials_json(&raw)
        {
            candidates.push(cred);
        }
    }

    pick_freshest_claude_credential(candidates, Utc::now().timestamp_millis())
}

fn claude_system_uses_non_oauth_billing() -> bool {
    [
        "ANTHROPIC_API_KEY",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
    ]
    .iter()
    .any(|key| {
        std::env::var(key)
            .ok()
            .is_some_and(|v| !v.trim().is_empty())
    })
}

#[allow(dead_code)]
async fn fetch_claude_quota(home_directory_override: Option<&str>) -> AccountQuotaObservation {
    let checked_at = rfc3339_millis(Utc::now());
    let Some(config_dir) = claude_config_dir(home_directory_override) else {
        return AccountQuotaObservation {
            status: ProviderQuotaStatus::SignedOut,
            summary: Some("Claude Code configuration directory is not available.".into()),
            account: None,
            plan: None,
            windows: Vec::new(),
            checked_at,
            rate_limited_http: false,
        };
    };
    let dedicated = home_directory_override.is_some_and(|dir| !dir.trim().is_empty());
    let meta = read_claude_profile_meta(&config_dir, dedicated);
    let Some(cred) = read_claude_credential(home_directory_override, &config_dir).await else {
        if home_directory_override.is_none() && claude_system_uses_non_oauth_billing() {
            return AccountQuotaObservation {
                status: ProviderQuotaStatus::Unsupported,
                summary: Some(
                    "API key or cloud billing does not report subscription windows.".into(),
                ),
                account: meta.email,
                plan: Some("API".into()),
                windows: Vec::new(),
                checked_at,
                rate_limited_http: false,
            };
        }
        return AccountQuotaObservation {
            status: ProviderQuotaStatus::SignedOut,
            summary: Some("Claude Code is not signed in.".into()),
            account: meta.email,
            plan: meta.plan,
            windows: Vec::new(),
            checked_at,
            rate_limited_http: false,
        };
    };

    let Ok(client) = reqwest::Client::builder().timeout(HTTP_TIMEOUT).build() else {
        return AccountQuotaObservation {
            status: ProviderQuotaStatus::Unavailable,
            summary: Some("Suplex could not create the usage client.".into()),
            account: meta.email,
            plan: meta.plan,
            windows: Vec::new(),
            checked_at,
            rate_limited_http: false,
        };
    };

    let Ok(response) = client
        .get(CLAUDE_USAGE_URL)
        .header("Authorization", format!("Bearer {}", cred.access_token))
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("User-Agent", "claude-code/2.1.0")
        .header("Accept", "application/json")
        .send()
        .await
    else {
        return AccountQuotaObservation {
            status: ProviderQuotaStatus::Unavailable,
            summary: Some("Suplex could not reach the Claude usage endpoint.".into()),
            account: meta.email,
            plan: meta.plan,
            windows: Vec::new(),
            checked_at,
            rate_limited_http: false,
        };
    };

    let status_code = response.status().as_u16();
    if status_code == 429 {
        return AccountQuotaObservation {
            status: ProviderQuotaStatus::Unavailable,
            summary: Some("Claude throttled usage checks. Suplex waits before retrying.".into()),
            account: meta.email,
            plan: meta.plan,
            windows: Vec::new(),
            checked_at,
            rate_limited_http: true,
        };
    }
    if status_code == 401 || status_code == 403 {
        let (status, summary) = if cred.has_refresh_token {
            (
                ProviderQuotaStatus::TokenStale,
                "Token refreshes automatically when Claude Code runs.",
            )
        } else {
            (
                ProviderQuotaStatus::TokenExpired,
                "Claude Code sign-in expired. Sign in again.",
            )
        };
        return AccountQuotaObservation {
            status,
            summary: Some(summary.into()),
            account: meta.email,
            plan: meta.plan,
            windows: Vec::new(),
            checked_at,
            rate_limited_http: false,
        };
    }
    if !response.status().is_success() {
        return AccountQuotaObservation {
            status: ProviderQuotaStatus::Unavailable,
            summary: Some(format!(
                "Claude usage endpoint returned HTTP {status_code}."
            )),
            account: meta.email,
            plan: meta.plan,
            windows: Vec::new(),
            checked_at,
            rate_limited_http: false,
        };
    }

    let Ok(payload) = response.json::<Value>().await else {
        return AccountQuotaObservation {
            status: ProviderQuotaStatus::Unavailable,
            summary: Some("Claude usage endpoint returned invalid JSON.".into()),
            account: meta.email,
            plan: meta.plan,
            windows: Vec::new(),
            checked_at,
            rate_limited_http: false,
        };
    };

    let windows = parse_claude_usage_payload(&payload);
    if windows.is_empty() {
        return AccountQuotaObservation {
            status: ProviderQuotaStatus::Unsupported,
            summary: Some("This Claude plan does not report subscription windows.".into()),
            account: meta.email,
            plan: meta.plan,
            windows,
            checked_at,
            rate_limited_http: false,
        };
    }

    AccountQuotaObservation {
        status: ProviderQuotaStatus::Ready,
        summary: None,
        account: meta.email,
        plan: meta.plan,
        windows,
        checked_at,
        rate_limited_http: false,
    }
}

/// Parses `GET https://api.anthropic.com/api/oauth/usage` response JSON into `UsageWindow`s.
pub fn parse_claude_usage_payload(payload: &Value) -> Vec<UsageWindow> {
    let mut windows = Vec::new();
    if let Some(window) = parse_claude_window(
        payload.get("five_hour"),
        "five_hour",
        UsageWindowKind::Session,
        "5-hour",
        300,
    ) {
        windows.push(window);
    }
    if let Some(window) = parse_claude_window(
        payload.get("seven_day"),
        "seven_day",
        UsageWindowKind::Weekly,
        "Weekly",
        10_080,
    ) {
        windows.push(window);
    }
    for (field, label) in [
        ("seven_day_sonnet", "Weekly · Sonnet"),
        ("seven_day_opus", "Weekly · Opus"),
        ("seven_day_fable", "Weekly · Fable"),
        ("fable_weekly", "Weekly · Fable"),
    ] {
        if let Some(window) = parse_claude_window(
            payload.get(field),
            field,
            UsageWindowKind::Model,
            label,
            10_080,
        ) && !windows
            .iter()
            .any(|existing| existing.label == window.label)
        {
            windows.push(window);
        }
    }
    if let Some(limits) = payload.get("limits").and_then(Value::as_array) {
        for limit in limits {
            if limit.get("kind").and_then(Value::as_str) != Some("weekly_scoped") {
                continue;
            }
            let Some(percent) = limit
                .get("percent")
                .or_else(|| limit.get("utilization"))
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite())
            else {
                continue;
            };
            let model_name = limit
                .pointer("/scope/model/display_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .unwrap_or("Model");
            let label = format!("Weekly · {model_name}");
            if windows.iter().any(|existing| existing.label == label) {
                continue;
            }
            let used = normalize_percent(percent);
            windows.push(UsageWindow {
                id: format!("weekly_{}", model_name.to_lowercase()),
                kind: UsageWindowKind::Model,
                label,
                used_percent: used,
                remaining_percent: round_one_decimal(100.0 - used),
                resets_at: parse_reset_timestamp(limit.get("resets_at")),
                window_minutes: Some(10_080),
            });
        }
    }
    windows
}

fn parse_claude_window(
    value: Option<&Value>,
    id: &str,
    kind: UsageWindowKind,
    label: &str,
    window_minutes: u32,
) -> Option<UsageWindow> {
    let object = value?.as_object()?;
    let raw_percent = object
        .get("utilization")
        .or_else(|| object.get("used_percentage"))
        .or_else(|| object.get("used_percent"))
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())?;
    let used = normalize_percent(raw_percent);
    Some(UsageWindow {
        id: id.into(),
        kind,
        label: label.into(),
        used_percent: used,
        remaining_percent: round_one_decimal(100.0 - used),
        resets_at: parse_reset_timestamp(object.get("resets_at")),
        window_minutes: Some(window_minutes),
    })
}

#[derive(Clone, Debug, PartialEq)]
pub struct ClaudeRateLimitEvent {
    pub rejected: bool,
    pub rate_limit_type: Option<String>,
    pub resets_at: Option<DateTime<Utc>>,
    pub window: Option<UsageWindow>,
}

pub fn claude_rate_limit_reason(rate_limit_type: Option<&str>) -> String {
    match rate_limit_type {
        Some("five_hour") => "5-hour limit reached".into(),
        Some("seven_day" | "seven_day_overage_included") => "Weekly limit reached".into(),
        Some("seven_day_sonnet") => "Weekly Sonnet limit reached".into(),
        Some("seven_day_opus") => "Weekly Opus limit reached".into(),
        _ => "Rate limit reached".into(),
    }
}

/// Parses a Claude Code headless stream-json `rate_limit_event` line, preserving rejection
/// status and `resetsAt` even when `utilization` is omitted.
pub fn parse_claude_rate_limit_details(event: &Value) -> Option<ClaudeRateLimitEvent> {
    if event.get("type").and_then(Value::as_str) != Some("rate_limit_event") {
        return None;
    }
    let info = event.get("rate_limit_info").unwrap_or(event);
    let rejected = info.get("status").and_then(Value::as_str) == Some("rejected");
    let rate_limit_type = info
        .get("rateLimitType")
        .or_else(|| info.get("rate_limit_type"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let resets_at = parse_reset_datetime(info.get("resetsAt").or_else(|| info.get("resets_at")));
    let utilization = info
        .get("utilization")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite());

    let window_spec = match rate_limit_type.as_deref() {
        Some("five_hour") => Some(("five_hour", UsageWindowKind::Session, "5-hour", 300)),
        Some("seven_day" | "seven_day_overage_included") => {
            Some(("seven_day", UsageWindowKind::Weekly, "Weekly", 10_080))
        }
        Some("seven_day_sonnet") => Some((
            "seven_day_sonnet",
            UsageWindowKind::Model,
            "Weekly · Sonnet",
            10_080,
        )),
        Some("seven_day_opus") => Some((
            "seven_day_opus",
            UsageWindowKind::Model,
            "Weekly · Opus",
            10_080,
        )),
        _ => None,
    };

    let window = window_spec.and_then(|(id, kind, label, mins)| {
        let used = match utilization {
            Some(raw) if raw <= 1.0 => round_one_decimal((raw * 100.0).clamp(0.0, 100.0)),
            Some(raw) => normalize_percent(raw),
            None if rejected => 100.0,
            None => return None,
        };
        Some(UsageWindow {
            id: id.into(),
            kind,
            label: label.into(),
            used_percent: used,
            remaining_percent: round_one_decimal(100.0 - used),
            resets_at: resets_at.map(rfc3339_millis),
            window_minutes: Some(mins),
        })
    });

    if !rejected && window.is_none() {
        return None;
    }

    Some(ClaudeRateLimitEvent {
        rejected,
        rate_limit_type,
        resets_at,
        window,
    })
}

/// Parses a Claude Code headless stream-json `rate_limit_event` line into `UsageWindow`s.
#[cfg(test)]
pub fn parse_claude_rate_limit_event(event: &Value) -> Option<Vec<UsageWindow>> {
    parse_claude_rate_limit_details(event)?
        .window
        .map(|window| vec![window])
}

// ---------------------------------------------------------------------------
// Codex CLI read-only quota fetcher
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct CodexOAuthCredential {
    access_token: String,
    account_id: Option<String>,
    email: Option<String>,
}

fn codex_home_dir(home_directory_override: Option<&str>) -> Option<PathBuf> {
    if let Some(dir) = home_directory_override.filter(|dir| !dir.trim().is_empty()) {
        return Some(PathBuf::from(dir));
    }
    if let Ok(env_dir) = std::env::var("CODEX_HOME")
        && !env_dir.trim().is_empty()
    {
        return Some(PathBuf::from(env_dir));
    }
    home_directory().map(|home| home.join(".codex"))
}

fn extract_jwt_email(jwt: &str) -> Option<String> {
    let payload_b64 = jwt.split('.').nth(1)?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload_b64))
        .ok()?;
    let json: Value = serde_json::from_slice(&decoded).ok()?;
    json.get("email")
        .or_else(|| json.pointer("/https:~1~1api.openai.com~1profile/email"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn read_codex_auth_file(codex_home: &Path) -> Option<CodexAuthFile> {
    let bytes = fs::read(codex_home.join("auth.json")).ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    let access_token = value
        .pointer("/tokens/access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    if let Some(access_token) = access_token {
        let account_id = value
            .pointer("/tokens/account_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let email = value
            .pointer("/tokens/id_token")
            .and_then(Value::as_str)
            .and_then(extract_jwt_email);
        return Some(CodexAuthFile::OAuth(CodexOAuthCredential {
            access_token,
            account_id,
            email,
        }));
    }
    let has_api_key = value
        .get("OPENAI_API_KEY")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty());
    if has_api_key {
        return Some(CodexAuthFile::ApiKey);
    }
    None
}

enum CodexAuthFile {
    OAuth(CodexOAuthCredential),
    ApiKey,
}

#[allow(dead_code)]
async fn fetch_codex_quota(home_directory_override: Option<&str>) -> AccountQuotaObservation {
    let checked_at = rfc3339_millis(Utc::now());
    let Some(codex_home) = codex_home_dir(home_directory_override) else {
        return AccountQuotaObservation {
            status: ProviderQuotaStatus::SignedOut,
            summary: Some("Codex home directory is not available.".into()),
            account: None,
            plan: None,
            windows: Vec::new(),
            checked_at,
            rate_limited_http: false,
        };
    };

    let cred = match read_codex_auth_file(&codex_home) {
        Some(CodexAuthFile::OAuth(cred)) => cred,
        Some(CodexAuthFile::ApiKey) => {
            return AccountQuotaObservation {
                status: ProviderQuotaStatus::Unsupported,
                summary: Some("API key billing does not report subscription windows.".into()),
                account: None,
                plan: Some("API".into()),
                windows: Vec::new(),
                checked_at,
                rate_limited_http: false,
            };
        }
        None => {
            if home_directory_override.is_none()
                && std::env::var("OPENAI_API_KEY")
                    .ok()
                    .is_some_and(|v| !v.trim().is_empty())
            {
                return AccountQuotaObservation {
                    status: ProviderQuotaStatus::Unsupported,
                    summary: Some("API key billing does not report subscription windows.".into()),
                    account: None,
                    plan: Some("API".into()),
                    windows: Vec::new(),
                    checked_at,
                    rate_limited_http: false,
                };
            }
            return AccountQuotaObservation {
                status: ProviderQuotaStatus::SignedOut,
                summary: Some("Codex CLI is not signed in.".into()),
                account: None,
                plan: None,
                windows: Vec::new(),
                checked_at,
                rate_limited_http: false,
            };
        }
    };

    let Ok(client) = reqwest::Client::builder().timeout(HTTP_TIMEOUT).build() else {
        return AccountQuotaObservation {
            status: ProviderQuotaStatus::Unavailable,
            summary: Some("Suplex could not create the usage client.".into()),
            account: cred.email,
            plan: None,
            windows: Vec::new(),
            checked_at,
            rate_limited_http: false,
        };
    };

    let mut request = client
        .get(CODEX_USAGE_URL)
        .header("Authorization", format!("Bearer {}", cred.access_token))
        .header("OpenAI-Beta", "codex-1")
        .header("Originator", "Codex Desktop")
        .header("Accept", "application/json");
    if let Some(account_id) = &cred.account_id {
        request = request.header("ChatGPT-Account-Id", account_id);
    }

    let Ok(response) = request.send().await else {
        return AccountQuotaObservation {
            status: ProviderQuotaStatus::Unavailable,
            summary: Some("Suplex could not reach the Codex usage endpoint.".into()),
            account: cred.email,
            plan: None,
            windows: Vec::new(),
            checked_at,
            rate_limited_http: false,
        };
    };

    let status_code = response.status().as_u16();
    if status_code == 429 {
        return AccountQuotaObservation {
            status: ProviderQuotaStatus::Unavailable,
            summary: Some("Codex throttled usage checks. Suplex waits before retrying.".into()),
            account: cred.email,
            plan: None,
            windows: Vec::new(),
            checked_at,
            rate_limited_http: true,
        };
    }
    if status_code == 401 || status_code == 403 {
        return AccountQuotaObservation {
            status: ProviderQuotaStatus::TokenExpired,
            summary: Some("Codex sign-in expired. Sign in again.".into()),
            account: cred.email,
            plan: None,
            windows: Vec::new(),
            checked_at,
            rate_limited_http: false,
        };
    }
    if !response.status().is_success() {
        return AccountQuotaObservation {
            status: ProviderQuotaStatus::Unavailable,
            summary: Some(format!("Codex usage endpoint returned HTTP {status_code}.")),
            account: cred.email,
            plan: None,
            windows: Vec::new(),
            checked_at,
            rate_limited_http: false,
        };
    }

    let Ok(payload) = response.json::<Value>().await else {
        return AccountQuotaObservation {
            status: ProviderQuotaStatus::Unavailable,
            summary: Some("Codex usage endpoint returned invalid JSON.".into()),
            account: cred.email,
            plan: None,
            windows: Vec::new(),
            checked_at,
            rate_limited_http: false,
        };
    };

    let (plan, windows) = parse_codex_usage_payload(&payload, Utc::now());
    if windows.is_empty() {
        return AccountQuotaObservation {
            status: ProviderQuotaStatus::Unsupported,
            summary: Some("This Codex plan does not report subscription windows.".into()),
            account: cred.email,
            plan,
            windows,
            checked_at,
            rate_limited_http: false,
        };
    }

    AccountQuotaObservation {
        status: ProviderQuotaStatus::Ready,
        summary: None,
        account: cred.email,
        plan,
        windows,
        checked_at,
        rate_limited_http: false,
    }
}

/// Parses `GET https://chatgpt.com/backend-api/wham/usage` response JSON into `(plan, windows)`.
pub fn parse_codex_usage_payload(
    payload: &Value,
    now: DateTime<Utc>,
) -> (Option<String>, Vec<UsageWindow>) {
    let plan = payload
        .get("plan_type")
        .and_then(Value::as_str)
        .map(format_plan_label);
    let mut windows = Vec::new();
    if let Some(rate_limit) = payload.get("rate_limit") {
        if let Some(primary) = rate_limit.get("primary_window")
            && let Some(window) = parse_codex_window(primary, "primary", true, now)
        {
            windows.push(window);
        }
        if let Some(secondary) = rate_limit.get("secondary_window")
            && let Some(window) = parse_codex_window(secondary, "secondary", false, now)
        {
            windows.push(window);
        }
    }
    // Keep Session before Weekly for consistent display order.
    windows.sort_by_key(|window| match window.kind {
        UsageWindowKind::Session => 0,
        UsageWindowKind::Weekly => 1,
        UsageWindowKind::Monthly => 2,
        UsageWindowKind::Model => 3,
        UsageWindowKind::Other => 4,
    });
    (plan, windows)
}

fn parse_codex_window(
    value: &Value,
    id: &str,
    is_primary: bool,
    now: DateTime<Utc>,
) -> Option<UsageWindow> {
    let object = value.as_object()?;
    let used_raw = object
        .get("used_percent")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())?;
    let used = normalize_percent(used_raw);
    let duration_secs = object.get("limit_window_seconds").and_then(Value::as_u64);
    let window_minutes = duration_secs
        .filter(|secs| *secs > 0)
        .map(|secs| u32::try_from(secs.div_ceil(60)).unwrap_or(u32::MAX));
    let (kind, label) = classify_codex_window(window_minutes, is_primary);
    let resets_at = parse_reset_timestamp(object.get("reset_at")).or_else(|| {
        object
            .get("reset_after_seconds")
            .and_then(Value::as_i64)
            .filter(|secs| *secs > 0)
            .map(|secs| rfc3339_millis(now + chrono::Duration::seconds(secs)))
    });
    Some(UsageWindow {
        id: id.into(),
        kind,
        label,
        used_percent: used,
        remaining_percent: round_one_decimal(100.0 - used),
        resets_at,
        window_minutes,
    })
}

fn classify_codex_window(
    window_minutes: Option<u32>,
    is_primary: bool,
) -> (UsageWindowKind, String) {
    match window_minutes {
        Some(mins) if mins >= 40_000 => (UsageWindowKind::Monthly, "Monthly".into()),
        Some(mins) if mins >= 6 * 24 * 60 => (UsageWindowKind::Weekly, "Weekly".into()),
        Some(mins) if mins <= 24 * 60 => {
            let hours = (mins as f64 / 60.0).round() as u32;
            let label = if hours == 5 || mins == 299 || mins == 300 {
                "5-hour".into()
            } else if hours >= 1 {
                format!("{hours}-hour")
            } else {
                format!("{mins}-min")
            };
            (UsageWindowKind::Session, label)
        }
        Some(_) => (UsageWindowKind::Other, "Quota".into()),
        None if is_primary => (UsageWindowKind::Session, "5-hour".into()),
        None => (UsageWindowKind::Weekly, "Weekly".into()),
    }
}

fn normalize_percent(value: f64) -> f64 {
    round_one_decimal(value.clamp(0.0, 100.0))
}

fn round_one_decimal(value: f64) -> f64 {
    (value.clamp(0.0, 100.0) * 10.0).round() / 10.0
}

pub fn parse_reset_datetime(value: Option<&Value>) -> Option<DateTime<Utc>> {
    let value = value?;
    if let Some(text) = value.as_str() {
        return DateTime::parse_from_rfc3339(text.trim())
            .ok()
            .map(|dt| dt.with_timezone(&Utc));
    }
    if let Some(epoch) = value.as_i64() {
        return if epoch > 10_000_000_000 {
            DateTime::<Utc>::from_timestamp_millis(epoch)
        } else {
            DateTime::<Utc>::from_timestamp(epoch, 0)
        };
    }
    if let Some(epoch) = value.as_f64().filter(|v| v.is_finite()) {
        return if epoch > 10_000_000_000.0 {
            DateTime::<Utc>::from_timestamp_millis(epoch.trunc() as i64)
        } else {
            DateTime::<Utc>::from_timestamp(epoch.trunc() as i64, 0)
        };
    }
    None
}

fn parse_reset_timestamp(value: Option<&Value>) -> Option<String> {
    parse_reset_datetime(value).map(rfc3339_millis)
}

fn format_plan_label(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut chars = trimmed.chars();
    match chars.next() {
        Some(first) => format!(
            "{}{}",
            first.to_uppercase(),
            chars.as_str().to_lowercase().replace('_', " ")
        ),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn agy_payload(groups: Value) -> AccountQuotaObservation {
        parse_agy_usage(
            &serde_json::to_vec(
                &json!({"status":"SUCCESS","command":{"name":"usage","data":{
                    "account":"user@example.invalid","plan":"Example","groups":groups
                }}}),
            )
            .unwrap(),
        )
    }

    #[test]
    fn antigravity_requires_experiment_and_installation() {
        let ag = HarnessKind::Antigravity;
        assert!(
            !tracked_providers(&[], false, |provider| {
                assert_ne!(provider, ag);
                true
            })
            .contains(&ag)
        );
        assert!(!tracked_providers(&[], true, |_| false).contains(&ag));
        assert_eq!(
            tracked_providers(&[], true, |_| true),
            [HarnessKind::ClaudeCode, HarnessKind::Codex, ag]
        );
        assert!(
            !tracked_keys(&[], false)
                .iter()
                .any(|key| key.provider == ag)
        );
    }

    #[tokio::test]
    async fn antigravity_throttling_keeps_stale_windows_without_excluding_the_login() {
        let key = ConnectionKey {
            provider: HarnessKind::Antigravity,
            home_directory: None,
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let cache = ProviderUsageCache::new(
            FRESH_FOR,
            Duration::ZERO,
            Arc::new(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { agy_failure("HTTP 429") })
            }),
        );
        cache.seed_for_test(
            &key,
            agy_payload(json!([{"name":"Alpha","buckets":[
                {"id":"a","name":"Hours","window":"5h","remaining_fraction":0}
            ]}])),
        );
        let now = Utc::now();
        assert!(cache.is_exhausted(&key, now));
        for _ in 0..2 {
            cache
                .refresh_keys(std::slice::from_ref(&key), Duration::from_secs(1))
                .await;
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let snapshot = cache.read(&key, now);
        assert!(snapshot.stale);
        assert_eq!(snapshot.windows[0].used_percent, 100.0);
        assert!(!cache.is_exhausted(&key, now));
        assert!(!cache.is_rate_limited(&key, now));
        cache.invalidate_login(&key);
        let cleared = cache.read(&key, now);
        assert!(cleared.windows.is_empty());
        assert!(cleared.account.is_none());
    }

    #[test]
    fn antigravity_classifies_partial_commands_before_reading_windows() {
        let error = parse_agy_usage(br#"{"status":"ERROR","response":"Too many requests","command":{"name":"usage","data":{}}}"#);
        assert!(error.rate_limited_http);
        for command in [
            json!({"name":"usage","data":{"description":"Shared quota"}}),
            json!({"name":"usage","data":null}),
            json!({"name":"usage"}),
        ] {
            let response = json!({"status":"SUCCESS","command":command});
            assert_eq!(
                parse_agy_usage(&serde_json::to_vec(&response).unwrap()).status,
                ProviderQuotaStatus::Unsupported
            );
        }
    }

    #[test]
    fn antigravity_orders_each_group_and_keeps_percentages_without_valid_resets() {
        let observation = agy_payload(json!([
            {"name":"Alpha","buckets":[
                {"window":"daily","name":"Daily","remaining_fraction":0.9,"reset_time":"bad"},
                {"window":"monthly","remaining_fraction":0.8,"reset_time":1893456000000_i64},
                {"window":"weekly","remaining_fraction":0.7,"reset_time":1893456000},
                {"window":"5h","remaining_fraction":0.25,"reset_time":""}
            ]},
            {"name":"Beta","buckets":[
                {"window":"weekly","remaining_fraction":1},
                {"window":"5h","remaining_fraction":0}
            ]}
        ]));
        assert_eq!(observation.status, ProviderQuotaStatus::Ready);
        let windows = observation.windows;
        assert_eq!(
            windows.iter().map(|w| w.label.as_str()).collect::<Vec<_>>(),
            [
                "5-hour · Alpha",
                "Weekly · Alpha",
                "Monthly · Alpha",
                "Daily · Alpha",
                "5-hour · Beta",
                "Weekly · Beta"
            ]
        );
        assert_ne!(windows[0].id, windows[1].id);
        assert_eq!(windows[0].used_percent, 75.0);
        assert_eq!(windows[0].resets_at, None);
        assert_eq!(
            windows[1].resets_at.as_deref(),
            Some("2030-01-01T00:00:00.000Z")
        );
        assert_eq!(windows[2].resets_at, windows[1].resets_at);
        assert_eq!(windows[3].resets_at, None);
    }

    #[test]
    fn antigravity_preserves_durations_resets_and_group_scope() {
        let group = json!({"name":"Alpha","buckets":[
            {"id":"a","name":"Hours","window":"5h","remaining_fraction":0.125,"reset_time":"2030-01-01T01:00:00Z"},
            {"id":"b","name":"Week","window":"weekly","remaining_fraction":1},
            {"id":"c","name":"Month","window":"monthly","remaining_fraction":0},
            {"id":"d","name":"Daily","window":"daily","remaining_fraction":0.3}
        ]});
        let single = agy_payload(json!([group]));
        assert_eq!(single.status, ProviderQuotaStatus::Ready);
        assert_eq!(single.account.as_deref(), Some("user@example.invalid"));
        assert_eq!(single.plan.as_deref(), Some("Example"));
        assert_eq!(
            single.windows.iter().map(|w| w.kind).collect::<Vec<_>>(),
            [
                UsageWindowKind::Session,
                UsageWindowKind::Weekly,
                UsageWindowKind::Monthly,
                UsageWindowKind::Other
            ]
        );
        assert_eq!(single.windows[0].used_percent, 87.5);
        assert_eq!(
            single.windows[0].resets_at.as_deref(),
            Some("2030-01-01T01:00:00.000Z")
        );
        assert_eq!(single.windows[1].resets_at, None);
        assert_eq!(single.windows[1].window_minutes, Some(10080));
        let grouped = agy_payload(
            json!([group,{"name":"Beta","buckets":[{"id":"a","name":"Hours","window":"5h","remaining_fraction":0,"reset_time":"2099-01-01T00:00:00Z"}]}]),
        );
        assert_eq!(grouped.windows.len(), 5);
        assert_ne!(grouped.windows[0].id, grouped.windows[4].id);
        assert!(grouped.windows[4].label.contains("Beta"));
        assert_eq!(grouped.windows[4].window_minutes, Some(300));
        let key = ConnectionKey {
            provider: HarnessKind::Antigravity,
            home_directory: None,
        };
        let cache = ProviderUsageCache::new(
            FRESH_FOR,
            MANUAL_REFRESH_FLOOR,
            Arc::new(|key| Box::pin(fetch_account_quota(key))),
        );
        cache.seed_for_test(&key, grouped);
        assert!(!cache.is_exhausted(&key, Utc::now()));
        assert_eq!(cache.earliest_reset(&key, Utc::now()), None);
    }

    #[test]
    fn antigravity_never_invents_a_percentage_or_displays_diagnostics() {
        use ProviderQuotaStatus::*;
        assert_eq!(
            agy_payload(json!([{"name":"Shared","description":"Shared quota"}])).status,
            Unsupported
        );
        assert_eq!(agy_payload(json!([{"name":"Count","buckets":[{"id":"a","name":"Requests","remaining_amount":3}]}])).status,Unsupported);
        for fraction in [json!(null), json!(-0.1), json!(1.1)] {
            assert_eq!(agy_payload(json!([{"name":"Group","buckets":[{"id":"a","name":"Hours","remaining_fraction":fraction}]}])).status,Unavailable);
        }
        assert_eq!(parse_agy_usage(b"{").status, Unavailable);
        for (error, status) in [
            ("Please sign in to view account usage", SignedOut),
            ("API key", Unsupported),
            ("unknown command", Unsupported),
            ("token expired", TokenExpired),
            ("401", TokenStale),
            ("connection failed", Unavailable),
        ] {
            let observation = agy_failure(&format!("{error} private-detail"));
            assert_eq!(observation.status, status);
            assert!(!observation.summary.unwrap().contains("private-detail"));
        }
        assert!(agy_failure("HTTP 429").rate_limited_http);
        assert!(
            parse_agy_usage(br#"{"status":"ERROR","response":"Too many requests"}"#)
                .rate_limited_http
        );
        for variable in ["GEMINI_API_KEY", "GOOGLE_CLOUD_PROJECT"] {
            assert_eq!(
                unsupported_agy_auth(&|name| (name == variable).then(|| "example".into()))
                    .unwrap()
                    .status,
                Unsupported
            );
        }
        assert!(unsupported_agy_auth(&|_| None).is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn antigravity_runner_uses_only_supported_read_only_commands() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("quota-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("agy");
        for (version, command, status) in [
            ("1.5.21", "exit 2", ProviderQuotaStatus::Unsupported),
            (
                "1.5.31",
                "echo 'Please sign in' >&2; exit 1",
                ProviderQuotaStatus::SignedOut,
            ),
            (
                "1.5.31",
                r#"echo '{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"name":"Group","buckets":[{"name":"Weekly","id":"w","window":"weekly","remaining_fraction":1}]}]}}}'"#,
                ProviderQuotaStatus::Ready,
            ),
            ("1.5.31", "exec sleep 5", ProviderQuotaStatus::Unavailable),
        ] {
            fs::write(&path,format!("#!/bin/sh\ncase \"$*\" in\n--version) echo {version} ;;\n'usage --json') {command} ;;\n*) exit 2 ;;\nesac\n")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(
                run_agy_usage(&path, Duration::from_secs(1)).await.status,
                status
            );
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn dedicated_claude_home_without_identity_reports_unknown_identity() {
        let dir = std::env::temp_dir().join(format!("suplex-claude-meta-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        // No `.claude.json`: the identity is unknown, never the System login's.
        let missing = read_claude_profile_meta(&dir, true);
        assert_eq!((missing.email, missing.plan), (None, None));
        // A metadata file without an OAuth account is also unknown.
        fs::write(dir.join(".claude.json"), r#"{"numStartups":3}"#).unwrap();
        let empty = read_claude_profile_meta(&dir, true);
        assert_eq!((empty.email, empty.plan), (None, None));
        // An unreadable metadata file is unknown too.
        fs::write(dir.join(".claude.json"), "not json").unwrap();
        let invalid = read_claude_profile_meta(&dir, true);
        assert_eq!((invalid.email, invalid.plan), (None, None));
        // The dedicated home's own identity is reported.
        fs::write(
            dir.join(".claude.json"),
            r#"{"oauthAccount":{"emailAddress":"dedicated@example.invalid","subscriptionType":"max"}}"#,
        )
        .unwrap();
        let own = read_claude_profile_meta(&dir, true);
        assert_eq!(own.email.as_deref(), Some("dedicated@example.invalid"));
        assert!(own.plan.is_some());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn parses_claude_oauth_usage_windows() {
        let payload = json!({
            "five_hour": {
                "utilization": 42.5,
                "resets_at": "2026-12-15T20:00:00+00:00"
            },
            "seven_day": {
                "utilization": 18.0,
                "resets_at": "2026-12-20T00:00:00+00:00"
            },
            "seven_day_sonnet": {
                "utilization": 5.0,
                "resets_at": "2026-12-20T00:00:00+00:00"
            },
            "limits": [
                {
                    "kind": "weekly_scoped",
                    "percent": 12.0,
                    "resets_at": "2026-12-20T00:00:00+00:00",
                    "scope": { "model": { "display_name": "Fable" } }
                }
            ]
        });
        let windows = parse_claude_usage_payload(&payload);
        assert_eq!(windows.len(), 4);
        assert_eq!(windows[0].id, "five_hour");
        assert_eq!(windows[0].kind, UsageWindowKind::Session);
        assert_eq!(windows[0].used_percent, 42.5);
        assert_eq!(windows[0].remaining_percent, 57.5);
        assert_eq!(windows[1].id, "seven_day");
        assert_eq!(windows[1].kind, UsageWindowKind::Weekly);
        assert_eq!(windows[2].label, "Weekly · Sonnet");
        assert_eq!(windows[3].label, "Weekly · Fable");
    }

    #[test]
    fn parses_claude_stream_rate_limit_event() {
        let event = json!({
            "type": "rate_limit_event",
            "rate_limit_info": {
                "rateLimitType": "five_hour",
                "utilization": 0.73,
                "resetsAt": 1_800_000_000
            }
        });
        let windows = parse_claude_rate_limit_event(&event).expect("parsed window");
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].used_percent, 73.0);
        assert_eq!(windows[0].remaining_percent, 27.0);
        assert!(windows[0].resets_at.is_some());
    }

    #[tokio::test]
    async fn rejected_claude_rate_limit_event_latches_bounded_cooldown_with_or_without_utilization()
    {
        let now = DateTime::parse_from_rfc3339("2026-12-16T06:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let weekly_reset = now + chrono::Duration::days(4);
        let five_hour_reset = now + chrono::Duration::hours(3);

        // 1. Rejected seven_day without utilization synthesizes 100% window and latches cooldown.
        let key = ConnectionKey {
            provider: HarnessKind::ClaudeCode,
            home_directory: Some(format!(
                "/tmp/suplex-usage-rejected-{}",
                uuid::Uuid::new_v4()
            )),
        };
        let cache = scripted(
            Duration::from_secs(300),
            vec![observation(
                ProviderQuotaStatus::Unavailable,
                None,
                None,
                Vec::new(),
            )],
        );
        let seven_day_event = json!({
            "type": "rate_limit_event",
            "rate_limit_info": {
                "status": "rejected",
                "rateLimitType": "seven_day",
                "resetsAt": weekly_reset.timestamp()
            }
        });
        let failure = cache
            .record_claude_rate_limit_event_at(&key, &seven_day_event, now, true)
            .expect("rejected seven_day should latch cooldown");
        assert_eq!(failure.summary, "Weekly limit reached");
        assert_eq!(failure.resets_at, Some(weekly_reset));
        assert_eq!(cache.cooldown_until(&key, now), Some(weekly_reset));
        let snap = cache.read(&key, now);
        assert_eq!(snap.status, ProviderQuotaStatus::RateLimited);
        assert_eq!(snap.windows.len(), 1);
        assert_eq!(snap.windows[0].id, "seven_day");
        assert_eq!(snap.windows[0].used_percent, 100.0);
        assert_eq!(snap.windows[0].remaining_percent, 0.0);

        // 2. Shorter rejected five_hour preserves longer active weekly cooldown.
        let five_hour_event = json!({
            "type": "rate_limit_event",
            "rate_limit_info": {
                "status": "rejected",
                "rate_limit_type": "five_hour",
                "utilization": 1.0,
                "resets_at": five_hour_reset.timestamp_millis()
            }
        });
        let failure_5h = cache
            .record_claude_rate_limit_event_at(&key, &five_hour_event, now, true)
            .expect("rejected five_hour failure");
        assert_eq!(failure_5h.summary, "5-hour limit reached");
        assert_eq!(failure_5h.resets_at, Some(five_hour_reset));
        assert_eq!(
            cache.cooldown_until(&key, now),
            Some(weekly_reset),
            "longer active cooldown must be preserved"
        );

        // 3. Far-future resetsAt is defensively capped at MAX_RATE_LIMIT_COOLDOWN_DAYS.
        let key_far = ConnectionKey {
            provider: HarnessKind::ClaudeCode,
            home_directory: Some(format!("/tmp/suplex-usage-far-{}", uuid::Uuid::new_v4())),
        };
        let far_event = json!({
            "type": "rate_limit_event",
            "rate_limit_info": {
                "status": "rejected",
                "rateLimitType": "seven_day",
                "resetsAt": "2099-01-01T00:00:00Z"
            }
        });
        let far_failure = cache
            .record_claude_rate_limit_event_at(&key_far, &far_event, now, true)
            .expect("far-future rejected event");
        let max_until = now + chrono::Duration::days(MAX_RATE_LIMIT_COOLDOWN_DAYS);
        assert_eq!(far_failure.resets_at, Some(max_until));
        assert_eq!(cache.cooldown_until(&key_far, now), Some(max_until));

        // 4. Missing or past resetsAt falls back to DEFAULT_COOLDOWN_MINUTES.
        let key_missing = ConnectionKey {
            provider: HarnessKind::ClaudeCode,
            home_directory: Some(format!(
                "/tmp/suplex-usage-missing-{}",
                uuid::Uuid::new_v4()
            )),
        };
        let missing_event = json!({
            "type": "rate_limit_event",
            "rate_limit_info": {
                "status": "rejected",
                "rateLimitType": "five_hour",
                "resetsAt": (now - chrono::Duration::minutes(5)).timestamp()
            }
        });
        let missing_failure = cache
            .record_claude_rate_limit_event_at(&key_missing, &missing_event, now, true)
            .expect("past resetsAt fallback");
        let default_until = now
            + chrono::Duration::minutes(crate::profiles::provider_quota::DEFAULT_COOLDOWN_MINUTES);
        assert_eq!(missing_failure.resets_at, Some(default_until));
        assert_eq!(cache.cooldown_until(&key_missing, now), Some(default_until));

        // 5. Completed turns (latch_rejected = false) never latch a runtime cooldown.
        let key_no_latch = ConnectionKey {
            provider: HarnessKind::ClaudeCode,
            home_directory: Some(format!(
                "/tmp/suplex-usage-nolatch-{}",
                uuid::Uuid::new_v4()
            )),
        };
        assert!(
            cache
                .record_claude_rate_limit_event_at(&key_no_latch, &seven_day_event, now, false)
                .is_none()
        );
        assert_eq!(cache.cooldown_until(&key_no_latch, now), None);
    }

    #[test]
    fn parses_codex_wham_usage_and_classifies_windows() {
        let now = DateTime::parse_from_rfc3339("2026-12-15T18:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let payload = json!({
            "plan_type": "plus",
            "rate_limit": {
                "primary_window": {
                    "used_percent": 65.0,
                    "limit_window_seconds": 18000,
                    "reset_at": 1_797_364_800
                },
                "secondary_window": {
                    "used_percent": 22.0,
                    "limit_window_seconds": 604800,
                    "reset_after_seconds": 3600
                }
            }
        });
        let (plan, windows) = parse_codex_usage_payload(&payload, now);
        assert_eq!(plan.as_deref(), Some("Plus"));
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].kind, UsageWindowKind::Session);
        assert_eq!(windows[0].label, "5-hour");
        assert_eq!(windows[0].used_percent, 65.0);
        assert_eq!(windows[1].kind, UsageWindowKind::Weekly);
        assert_eq!(windows[1].label, "Weekly");
        assert_eq!(windows[1].used_percent, 22.0);
        assert!(windows[1].resets_at.is_some());
    }

    #[test]
    fn extracts_email_from_jwt_payload() {
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"email":"person@example.com","sub":"123"}"#);
        let token = format!("eyJhbGciOiJSUzI1NiJ9.{payload}.sig");
        assert_eq!(
            extract_jwt_email(&token).as_deref(),
            Some("person@example.com")
        );
    }

    #[test]
    fn computes_pooled_multi_account_averages_and_soonest_reset() {
        let now = DateTime::parse_from_rfc3339("2026-12-15T18:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let acct = |label: &str, status: ProviderQuotaStatus, five_h: f64, reset: &str| {
            AccountUsageSnapshot {
                provider: HarnessKind::ClaudeCode,
                provider_instance_id: None,
                label: label.into(),
                account: None,
                plan: None,
                sort_order: 0,
                status,
                summary: None,
                windows: vec![UsageWindow {
                    id: "five_hour".into(),
                    kind: UsageWindowKind::Session,
                    label: "5-hour".into(),
                    used_percent: five_h,
                    remaining_percent: 100.0 - five_h,
                    resets_at: Some(reset.into()),
                    window_minutes: Some(300),
                }],
                cooldown_until: None,
                cooldown_reason: None,
                checked_at: None,
                stale: false,
            }
        };
        let accounts = vec![
            acct(
                "Account 1",
                ProviderQuotaStatus::RateLimited,
                100.0,
                "2026-12-15T19:00:00.000Z",
            ),
            acct(
                "Account 2",
                ProviderQuotaStatus::Ready,
                50.0,
                "2026-12-15T21:00:00.000Z",
            ),
            acct(
                "Account 3",
                ProviderQuotaStatus::Ready,
                0.0,
                "2026-12-15T18:30:00.000Z",
            ),
        ];
        let pooled = compute_pooled_windows(&accounts, now);
        assert_eq!(pooled.len(), 1);
        assert_eq!(pooled[0].used_percent, 50.0);
        assert_eq!(pooled[0].remaining_percent, 50.0);
        // Soonest reset among accounts with usage > 0 is Account 1 (19:00), not Account 3 (0% used).
        assert_eq!(
            pooled[0].resets_at.as_deref(),
            Some("2026-12-15T19:00:00.000Z")
        );
    }

    #[tokio::test]
    async fn preserves_last_good_windows_on_transient_failure_and_tracks_cooldowns() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let cache = ProviderUsageCache::new(
            Duration::from_millis(30),
            Duration::from_millis(10),
            Arc::new(move |_| {
                let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
                Box::pin(async move {
                    if n == 1 {
                        AccountQuotaObservation {
                            status: ProviderQuotaStatus::Ready,
                            summary: None,
                            account: Some("a@example.com".into()),
                            plan: Some("Max".into()),
                            windows: vec![UsageWindow {
                                id: "five_hour".into(),
                                kind: UsageWindowKind::Session,
                                label: "5-hour".into(),
                                used_percent: 40.0,
                                remaining_percent: 60.0,
                                resets_at: None,
                                window_minutes: Some(300),
                            }],
                            checked_at: rfc3339_millis(Utc::now()),
                            rate_limited_http: false,
                        }
                    } else {
                        AccountQuotaObservation {
                            status: ProviderQuotaStatus::Unavailable,
                            summary: Some("Temporary 429".into()),
                            account: None,
                            plan: None,
                            windows: Vec::new(),
                            checked_at: rfc3339_millis(Utc::now()),
                            rate_limited_http: true,
                        }
                    }
                })
            }),
        );
        let key = ConnectionKey {
            provider: HarnessKind::ClaudeCode,
            home_directory: None,
        };
        let now = Utc::now();
        // Unknown state never marks an account exhausted (no mirror gate).
        assert!(!cache.is_exhausted(&key, now));
        assert_eq!(cache.read(&key, now).status, ProviderQuotaStatus::Loading);
        tokio::time::sleep(Duration::from_millis(20)).await;
        let first = cache.read(&key, now);
        assert_eq!(first.status, ProviderQuotaStatus::Ready);
        assert_eq!(first.windows.len(), 1);
        assert!(!first.stale);

        // After TTL, second fetch fails with 429 -> last good windows preserved with stale=true.
        tokio::time::sleep(Duration::from_millis(35)).await;
        let _ = cache.read(&key, now);
        tokio::time::sleep(Duration::from_millis(20)).await;
        let second = cache.read(&key, now);
        assert_eq!(second.status, ProviderQuotaStatus::Ready);
        assert!(second.stale);
        assert_eq!(second.windows[0].used_percent, 40.0);

        // Runtime cooldown overrides status immediately and clears on success.
        let future = now + chrono::Duration::minutes(15);
        cache.record_rate_limit(&key, future, "Hit 5-hour limit".into());
        assert!(cache.is_rate_limited(&key, now));
        assert!(cache.is_exhausted(&key, now));
        assert_eq!(
            cache.read(&key, now).status,
            ProviderQuotaStatus::RateLimited
        );
        cache.clear_rate_limit(&key);
        assert!(!cache.is_rate_limited(&key, now));
    }

    fn observation(
        status: ProviderQuotaStatus,
        account: Option<&str>,
        plan: Option<&str>,
        windows: Vec<UsageWindow>,
    ) -> AccountQuotaObservation {
        AccountQuotaObservation {
            status,
            summary: None,
            account: account.map(str::to_owned),
            plan: plan.map(str::to_owned),
            windows,
            checked_at: rfc3339_millis(Utc::now()),
            rate_limited_http: false,
        }
    }

    fn window(used_percent: f64, resets_at: Option<DateTime<Utc>>) -> UsageWindow {
        UsageWindow {
            id: "seven_day".into(),
            kind: UsageWindowKind::Weekly,
            label: "Weekly".into(),
            used_percent,
            remaining_percent: 100.0 - used_percent,
            resets_at: resets_at.map(rfc3339_millis),
            window_minutes: None,
        }
    }

    /// A cache whose fetcher returns the given observations in order, then repeats the last.
    fn scripted(
        fresh_for: Duration,
        script: Vec<AccountQuotaObservation>,
    ) -> Arc<ProviderUsageCache> {
        let calls = Arc::new(AtomicUsize::new(0));
        ProviderUsageCache::new(
            fresh_for,
            Duration::from_millis(0),
            Arc::new(move |_| {
                let index = calls.fetch_add(1, Ordering::SeqCst).min(script.len() - 1);
                let observed = script[index].clone();
                Box::pin(async move { observed })
            }),
        )
    }

    fn claude_key() -> ConnectionKey {
        ConnectionKey {
            provider: HarnessKind::ClaudeCode,
            home_directory: Some("/tmp/suplex-usage-identity".into()),
        }
    }

    #[tokio::test]
    async fn an_expired_observation_never_sets_the_retry_time() {
        let now = Utc::now();
        let weekly_reset = now + chrono::Duration::days(3);
        let exhausted = observation(
            ProviderQuotaStatus::Ready,
            None,
            None,
            vec![window(100.0, Some(weekly_reset))],
        );
        let key = claude_key();
        let cache = scripted(Duration::from_millis(40), vec![exhausted]);
        cache
            .refresh_keys(std::slice::from_ref(&key), Duration::from_secs(5))
            .await;
        // A fresh exhausted window gives its reset.
        assert_eq!(
            cache.earliest_reset(&key, now).map(rfc3339_millis),
            Some(rfc3339_millis(weekly_reset))
        );
        // Once the observation expires, it no longer sets a retry time.
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(cache.earliest_reset(&key, now), None);
        assert!(!cache.is_exhausted(&key, now));
        // A fresh five-hour stream event does not make the expired weekly reading fresh again.
        let five_hour_reset = now + chrono::Duration::hours(2);
        cache.record_claude_rate_limit_event(
            &key,
            &json!({"type": "rate_limit_event", "rate_limit_info": {"rateLimitType": "five_hour", "utilization": 0.2, "resetsAt": rfc3339_millis(five_hour_reset)}}),
        );
        assert_eq!(cache.earliest_reset(&key, now), None);
        assert!(!cache.is_exhausted(&key, now));
        // A window the event reports as exhausted is current, so its reset counts.
        cache.record_claude_rate_limit_event(
            &key,
            &json!({"type": "rate_limit_event", "rate_limit_info": {"rateLimitType": "five_hour", "utilization": 1.0, "resetsAt": rfc3339_millis(five_hour_reset)}}),
        );
        assert_eq!(
            cache.earliest_reset(&key, now).map(rfc3339_millis),
            Some(rfc3339_millis(five_hour_reset))
        );
        assert!(cache.is_exhausted(&key, now));
        // A runtime cooldown still does.
        let cooldown = now + chrono::Duration::minutes(20);
        cache.record_rate_limit(&key, cooldown, "limit".into());
        assert_eq!(cache.earliest_reset(&key, now), Some(cooldown));
    }

    /// A Claude five-hour stream event does not postpone the full quota probe after the full
    /// observation expires. Until the probe answers, the old weekly window is shown stale and
    /// does not make the account unavailable.
    #[tokio::test]
    async fn a_stream_event_does_not_postpone_the_full_probe_or_revive_an_old_weekly_window() {
        let now = Utc::now();
        let home = format!("/tmp/suplex-usage-stream-{}", uuid::Uuid::new_v4());
        let key = ConnectionKey {
            provider: HarnessKind::ClaudeCode,
            home_directory: Some(home.clone()),
        };
        let weekly_reset = now + chrono::Duration::days(3);
        let five_hour = move |used: f64| UsageWindow {
            id: "five_hour".into(),
            kind: UsageWindowKind::Session,
            label: "5-hour".into(),
            used_percent: used,
            remaining_percent: 100.0 - used,
            resets_at: Some(rfc3339_millis(now + chrono::Duration::hours(2))),
            window_minutes: Some(300),
        };
        let probes = Arc::new(AtomicUsize::new(0));
        let counter = probes.clone();
        let probed_key = key.clone();
        let cache = ProviderUsageCache::new(
            Duration::from_millis(40),
            Duration::from_millis(0),
            Arc::new(move |requested| {
                let ours = requested == probed_key;
                let n = if ours {
                    counter.fetch_add(1, Ordering::SeqCst) + 1
                } else {
                    0
                };
                Box::pin(async move {
                    match n {
                        0 => observation(ProviderQuotaStatus::Unsupported, None, None, Vec::new()),
                        // The first full probe: weekly exhausted for three more days.
                        1 => observation(
                            ProviderQuotaStatus::Ready,
                            None,
                            None,
                            vec![window(100.0, Some(weekly_reset)), five_hour(10.0)],
                        ),
                        // A later full probe: the weekly window has room again.
                        _ => observation(
                            ProviderQuotaStatus::Ready,
                            None,
                            None,
                            vec![window(30.0, Some(weekly_reset)), five_hour(20.0)],
                        ),
                    }
                })
            }),
        );
        let instance = ProviderInstanceRecord {
            id: "inst_stream".into(),
            provider: HarnessKind::ClaudeCode,
            label: "Stream".into(),
            home_directory: home,
            sort_order: 10,
            created_at: rfc3339_millis(now),
            updated_at: rfc3339_millis(now),
        };
        let row = |response: &ProviderUsageResponse| {
            let pool = response
                .providers
                .iter()
                .find(|pool| pool.provider == HarnessKind::ClaudeCode)
                .unwrap();
            let account = pool
                .accounts
                .iter()
                .find(|account| account.provider_instance_id.as_deref() == Some("inst_stream"))
                .unwrap()
                .clone();
            (account, pool.available_accounts)
        };

        cache
            .refresh_keys(std::slice::from_ref(&key), Duration::from_secs(5))
            .await;
        assert_eq!(probes.load(Ordering::SeqCst), 1);
        let (fresh, _) = row(&build_response(
            &cache,
            std::slice::from_ref(&instance),
            false,
            now,
        ));
        assert!(!fresh.stale);
        assert!(!is_account_available(
            &fresh,
            &cache.read(&key, now).current_window_ids,
            now
        ));

        // The full observation expires, then a fresh five-hour event arrives.
        tokio::time::sleep(Duration::from_millis(60)).await;
        cache.record_claude_rate_limit_event(
            &key,
            &json!({"type": "rate_limit_event", "rate_limit_info": {"rateLimitType": "five_hour", "utilization": 0.15, "resetsAt": rfc3339_millis(now + chrono::Duration::hours(2))}}),
        );
        // `read` still starts the full probe, once, and the response shows the old weekly
        // window stale without counting it against the account.
        let before = cache.read(&key, now);
        assert!(before.stale);
        assert_eq!(before.current_window_ids, vec!["five_hour".to_owned()]);
        let response = build_response(&cache, std::slice::from_ref(&instance), false, now);
        let (account, available) = row(&response);
        assert!(account.stale);
        assert_eq!(account.status, ProviderQuotaStatus::Ready);
        assert!(
            account
                .windows
                .iter()
                .any(|window| window.id == "seven_day" && window.used_percent == 100.0)
        );
        assert!(is_account_available(
            &account,
            &before.current_window_ids,
            now
        ));
        // The System login is still loading, so the named login is the one available account.
        assert_eq!(available, 1);
        // The scheduler agrees: the expired weekly window sets no retry time.
        assert_eq!(cache.earliest_reset(&key, now), None);
        assert!(!cache.is_exhausted(&key, now));

        // The single probe in flight answers; no second probe started.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(probes.load(Ordering::SeqCst), 2);
        let after = cache.read(&key, now);
        assert!(!after.stale);
        assert_eq!(
            after
                .windows
                .iter()
                .find(|window| window.id == "seven_day")
                .map(|window| window.used_percent),
            Some(30.0)
        );
        assert_eq!(probes.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_switched_login_without_an_email_shows_no_previous_identity() {
        let key = claude_key();
        let cache = scripted(
            Duration::from_secs(300),
            vec![
                observation(
                    ProviderQuotaStatus::Ready,
                    Some("first@example.invalid"),
                    Some("Max"),
                    vec![window(10.0, None)],
                ),
                // The login now belongs to another account; the probe returns windows only.
                observation(
                    ProviderQuotaStatus::Ready,
                    None,
                    None,
                    vec![window(20.0, None)],
                ),
                // A transient failure keeps the identity of this same login.
                observation(ProviderQuotaStatus::Unavailable, None, None, Vec::new()),
            ],
        );
        let now = Utc::now();
        cache
            .refresh_keys(std::slice::from_ref(&key), Duration::from_secs(5))
            .await;
        let first = cache.read(&key, now);
        assert_eq!(first.account.as_deref(), Some("first@example.invalid"));
        cache
            .refresh_keys(std::slice::from_ref(&key), Duration::from_secs(5))
            .await;
        let switched = cache.read(&key, now);
        assert_eq!((switched.account, switched.plan), (None, None));
        assert_eq!(switched.windows[0].used_percent, 20.0);
        cache
            .refresh_keys(std::slice::from_ref(&key), Duration::from_secs(5))
            .await;
        let transient = cache.read(&key, now);
        assert_eq!((transient.account, transient.plan), (None, None));
    }

    #[tokio::test]
    async fn sign_out_after_a_successful_read_shows_no_previous_identity() {
        let key = claude_key();
        let cache = scripted(
            Duration::from_secs(300),
            vec![
                observation(
                    ProviderQuotaStatus::Ready,
                    Some("first@example.invalid"),
                    Some("Max"),
                    vec![window(10.0, None)],
                ),
                observation(ProviderQuotaStatus::Unavailable, None, None, Vec::new()),
                observation(ProviderQuotaStatus::SignedOut, None, None, Vec::new()),
            ],
        );
        let now = Utc::now();
        cache
            .refresh_keys(std::slice::from_ref(&key), Duration::from_secs(5))
            .await;
        cache
            .refresh_keys(std::slice::from_ref(&key), Duration::from_secs(5))
            .await;
        // A transient failure of the same login keeps its identity.
        let transient = cache.read(&key, now);
        assert_eq!(transient.account.as_deref(), Some("first@example.invalid"));
        assert_eq!(transient.plan.as_deref(), Some("Max"));
        cache
            .refresh_keys(std::slice::from_ref(&key), Duration::from_secs(5))
            .await;
        let signed_out = cache.read(&key, now);
        assert_eq!(signed_out.status, ProviderQuotaStatus::SignedOut);
        assert_eq!((signed_out.account, signed_out.plan), (None, None));
    }
}
