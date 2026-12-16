//! Per-`AppState` coalesced short-TTL/SWR cache for read-only GitHub and Git observations.
//!
//! Entries here are display/read optimizations only. Mutations, delivery decisions,
//! merge checks, and archive operations remain strictly authoritative and never gate
//! on cached observations.

use std::{
    collections::HashMap,
    future::Future,
    hash::Hash,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use rusqlite::OptionalExtension;
use serde_json::Value;
use tokio::sync::watch;

use crate::{
    http::AppState,
    integrations::{
        github::Access,
        github_delivery::{GithubFailure, Observation, failure},
    },
    tasks::worktree::FileStamp,
};

const PR_OBSERVATION_FRESH_TTL: Duration = Duration::from_secs(20);
const PR_OBSERVATION_STALE_TTL: Duration = Duration::from_secs(60);
const DIFF_BASE_FRESH_TTL: Duration = Duration::from_secs(20);
const DIFF_BASE_STALE_TTL: Duration = Duration::from_secs(60);
const DIFF_SUMMARY_FRESH_TTL: Duration = Duration::from_secs(5);
const DEFAULT_MAX_ENTRIES: usize = 2_048;

type FetchOutcome<V, E> = Option<Result<V, E>>;
type FetchSender<V, E> = watch::Sender<FetchOutcome<V, E>>;
type FetchReceiver<V, E> = watch::Receiver<FetchOutcome<V, E>>;
type SpawnTicket<V, E> = (u64, FetchSender<V, E>);

struct CacheEntry<V> {
    value: V,
    inserted_at: Instant,
    seq: u64,
}

struct InFlightSlot<V, E> {
    id: u64,
    rx: FetchReceiver<V, E>,
}

struct CacheState<K, V, E> {
    entries: HashMap<K, CacheEntry<V>>,
    in_flight: HashMap<K, InFlightSlot<V, E>>,
    next_fetch_id: u64,
    next_seq: u64,
}

impl<K, V, E> Default for CacheState<K, V, E> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            in_flight: HashMap::new(),
            next_fetch_id: 1,
            next_seq: 1,
        }
    }
}

struct InFlightGuard<K: Eq + Hash + Clone, V, E> {
    state: Arc<Mutex<CacheState<K, V, E>>>,
    key: K,
    fetch_id: u64,
    completed: bool,
}

impl<K: Eq + Hash + Clone, V, E> Drop for InFlightGuard<K, V, E> {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        if let Ok(mut guard) = self.state.lock()
            && guard
                .in_flight
                .get(&self.key)
                .is_some_and(|slot| slot.id == self.fetch_id)
        {
            guard.in_flight.remove(&self.key);
        }
    }
}

enum Lookup<V, E> {
    Fresh(V),
    Stale {
        value: V,
        spawn_refresh: Option<SpawnTicket<V, E>>,
    },
    Wait {
        rx: FetchReceiver<V, E>,
        spawn: Option<SpawnTicket<V, E>>,
    },
}

/// Reusable single-flight coalesced cache with optional stale-while-revalidate (SWR)
/// and bounded memory eviction.
pub struct CoalescedCache<K, V, E> {
    fresh_ttl: Duration,
    stale_ttl: Duration,
    max_entries: usize,
    state: Arc<Mutex<CacheState<K, V, E>>>,
}

impl<K, V, E> CoalescedCache<K, V, E>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
    E: Clone + Send + Sync + 'static,
{
    pub fn new(fresh_ttl: Duration, stale_ttl: Duration, max_entries: usize) -> Self {
        Self {
            fresh_ttl,
            stale_ttl: stale_ttl.max(fresh_ttl),
            max_entries: max_entries.max(1),
            state: Arc::new(Mutex::new(CacheState::default())),
        }
    }

    /// Return a fresh or SWR-stale entry, or coalesce concurrent cold misses into
    /// a single in-flight fetch. Errors are delivered to waiters and never cached.
    pub async fn get_or_load<F, Fut>(
        &self,
        key: K,
        loader: F,
        on_aborted: impl FnOnce() -> E,
    ) -> Result<V, E>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<V, E>> + Send + 'static,
    {
        let lookup = {
            let mut guard = self.state.lock().expect("read cache lock poisoned");
            let now = Instant::now();
            if let Some(entry) = guard.entries.get(&key) {
                let age = now.saturating_duration_since(entry.inserted_at);
                if age <= self.fresh_ttl {
                    Lookup::Fresh(entry.value.clone())
                } else if age <= self.stale_ttl {
                    let value = entry.value.clone();
                    let spawn_refresh = if guard.in_flight.contains_key(&key) {
                        None
                    } else {
                        let fetch_id = guard.next_fetch_id;
                        guard.next_fetch_id += 1;
                        let (tx, rx) = watch::channel(None);
                        guard
                            .in_flight
                            .insert(key.clone(), InFlightSlot { id: fetch_id, rx });
                        Some((fetch_id, tx))
                    };
                    Lookup::Stale {
                        value,
                        spawn_refresh,
                    }
                } else {
                    guard.entries.remove(&key);
                    Self::join_or_start_in_flight(&mut guard, &key)
                }
            } else {
                Self::join_or_start_in_flight(&mut guard, &key)
            }
        };

        match lookup {
            Lookup::Fresh(value) => Ok(value),
            Lookup::Stale {
                value,
                spawn_refresh,
            } => {
                if let Some((fetch_id, tx)) = spawn_refresh {
                    self.spawn_loader(key, fetch_id, tx, loader);
                }
                Ok(value)
            }
            Lookup::Wait { mut rx, spawn } => {
                if let Some((fetch_id, tx)) = spawn {
                    self.spawn_loader(key, fetch_id, tx, loader);
                }
                match rx.wait_for(Option::is_some).await {
                    Ok(observed) => match observed.as_ref() {
                        Some(result) => result.clone(),
                        None => Err(on_aborted()),
                    },
                    Err(_) => Err(on_aborted()),
                }
            }
        }
    }

    fn join_or_start_in_flight(guard: &mut CacheState<K, V, E>, key: &K) -> Lookup<V, E> {
        if let Some(slot) = guard.in_flight.get(key) {
            return Lookup::Wait {
                rx: slot.rx.clone(),
                spawn: None,
            };
        }
        let fetch_id = guard.next_fetch_id;
        guard.next_fetch_id += 1;
        let (tx, rx) = watch::channel(None);
        guard.in_flight.insert(
            key.clone(),
            InFlightSlot {
                id: fetch_id,
                rx: rx.clone(),
            },
        );
        Lookup::Wait {
            rx,
            spawn: Some((fetch_id, tx)),
        }
    }

    fn spawn_loader<F, Fut>(&self, key: K, fetch_id: u64, tx: FetchSender<V, E>, loader: F)
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<V, E>> + Send + 'static,
    {
        let state = Arc::clone(&self.state);
        let max_entries = self.max_entries;
        let max_ttl = self.stale_ttl;
        tokio::spawn(async move {
            let mut in_flight_guard = InFlightGuard {
                state: Arc::clone(&state),
                key: key.clone(),
                fetch_id,
                completed: false,
            };
            let result = loader().await;
            {
                let mut guard = state.lock().expect("read cache lock poisoned");
                if guard
                    .in_flight
                    .get(&key)
                    .is_some_and(|slot| slot.id == fetch_id)
                {
                    guard.in_flight.remove(&key);
                    if let Ok(value) = &result {
                        Self::insert_entry(&mut guard, key, value.clone(), max_entries, max_ttl);
                    }
                }
                in_flight_guard.completed = true;
            }
            let _ = tx.send(Some(result));
        });
    }

    fn insert_entry(
        guard: &mut CacheState<K, V, E>,
        key: K,
        value: V,
        max_entries: usize,
        max_ttl: Duration,
    ) {
        let now = Instant::now();
        if !guard.entries.contains_key(&key) && guard.entries.len() >= max_entries {
            guard
                .entries
                .retain(|_, entry| now.saturating_duration_since(entry.inserted_at) <= max_ttl);
            while guard.entries.len() >= max_entries {
                let oldest = guard
                    .entries
                    .iter()
                    .min_by_key(|(_, entry)| (entry.inserted_at, entry.seq))
                    .map(|(oldest_key, _)| oldest_key.clone());
                match oldest {
                    Some(oldest_key) => {
                        guard.entries.remove(&oldest_key);
                    }
                    None => break,
                }
            }
        }
        let seq = guard.next_seq;
        guard.next_seq += 1;
        guard.entries.insert(
            key,
            CacheEntry {
                value,
                inserted_at: now,
                seq,
            },
        );
    }

    /// Immediately evict matching cached and in-flight entries so subsequent reads fetch fresh data.
    pub fn invalidate_where(&self, mut predicate: impl FnMut(&K) -> bool) {
        let mut guard = self.state.lock().expect("read cache lock poisoned");
        guard.entries.retain(|key, _| !predicate(key));
        guard.in_flight.retain(|key, _| !predicate(key));
    }

    /// Immediately evict all cached and in-flight entries.
    pub fn clear(&self) {
        let mut guard = self.state.lock().expect("read cache lock poisoned");
        guard.entries.clear();
        guard.in_flight.clear();
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.state
            .lock()
            .expect("read cache lock poisoned")
            .entries
            .len()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct PullRequestObservationKey {
    pub api_base: String,
    pub company_id: String,
    pub repository: String,
    pub branch: String,
    pub pull_request_number: Option<u64>,
}

impl PullRequestObservationKey {
    pub fn new(
        api_base: &str,
        company_id: &str,
        repository: &str,
        branch: &str,
        pull_request_number: Option<u64>,
    ) -> Self {
        Self {
            api_base: Access::normalize_api_base(api_base),
            company_id: company_id.to_owned(),
            repository: normalize_repo(repository),
            branch: branch.to_owned(),
            pull_request_number,
        }
    }
}

#[derive(Clone, Debug)]
pub struct CachedObservation {
    pub observation: Observation,
    pub observed_at: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct DiffBaseKey {
    pub api_base: String,
    pub company_id: String,
    pub repository: String,
    pub base_branch_hint: String,
    pub pull_request_number: Option<u64>,
}

impl DiffBaseKey {
    pub fn new(
        api_base: &str,
        company_id: &str,
        repository: &str,
        base_branch_hint: &str,
        pull_request_number: Option<u64>,
    ) -> Self {
        Self {
            api_base: Access::normalize_api_base(api_base),
            company_id: company_id.to_owned(),
            repository: normalize_repo(repository),
            base_branch_hint: base_branch_hint.to_owned(),
            pull_request_number,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedDiffBase {
    pub base_branch: String,
    pub published_sha: git2::Oid,
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct DiffSummaryKey {
    pub worktree_path: PathBuf,
    pub head_sha: git2::Oid,
    pub index_stamp: Option<FileStamp>,
    pub config_stamp: Option<FileStamp>,
    pub worktree_config_stamp: Option<FileStamp>,
    pub published_sha: git2::Oid,
}

/// Metadata captured for a task so its cache entries can be evicted even after
/// an archive/backlog operation clears `worktree_json`.
#[derive(Clone, Debug)]
pub struct TaskCacheTarget {
    pub company_id: String,
    pub repository: String,
    pub branch: Option<String>,
    pub pull_request_number: Option<u64>,
    pub source_pull_request_number: Option<u64>,
    pub worktree_path: Option<PathBuf>,
}

fn normalize_repo(repository: &str) -> String {
    repository.trim().to_lowercase()
}

pub struct ReadCache {
    pull_request_observations:
        CoalescedCache<PullRequestObservationKey, CachedObservation, GithubFailure>,
    diff_bases: CoalescedCache<DiffBaseKey, ResolvedDiffBase, String>,
    diff_summaries: CoalescedCache<DiffSummaryKey, usize, String>,
}

impl Default for ReadCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ReadCache {
    pub fn new() -> Self {
        Self {
            pull_request_observations: CoalescedCache::new(
                PR_OBSERVATION_FRESH_TTL,
                PR_OBSERVATION_STALE_TTL,
                DEFAULT_MAX_ENTRIES,
            ),
            diff_bases: CoalescedCache::new(
                DIFF_BASE_FRESH_TTL,
                DIFF_BASE_STALE_TTL,
                DEFAULT_MAX_ENTRIES,
            ),
            diff_summaries: CoalescedCache::new(
                DIFF_SUMMARY_FRESH_TTL,
                DIFF_SUMMARY_FRESH_TTL,
                DEFAULT_MAX_ENTRIES,
            ),
        }
    }

    pub async fn get_or_load_pull_request_observation<F, Fut>(
        &self,
        key: PullRequestObservationKey,
        loader: F,
    ) -> Result<CachedObservation, GithubFailure>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<CachedObservation, GithubFailure>> + Send + 'static,
    {
        self.pull_request_observations
            .get_or_load(key, loader, || {
                failure(
                    "provider-unavailable",
                    "GitHub observation task stopped unexpectedly",
                )
            })
            .await
    }

    pub async fn get_or_load_diff_base<F, Fut>(
        &self,
        key: DiffBaseKey,
        loader: F,
    ) -> Result<ResolvedDiffBase, String>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<ResolvedDiffBase, String>> + Send + 'static,
    {
        self.diff_bases
            .get_or_load(key, loader, || {
                "Diff base resolution task stopped unexpectedly".to_owned()
            })
            .await
    }

    pub async fn get_or_load_diff_summary<F, Fut>(
        &self,
        key: DiffSummaryKey,
        loader: F,
    ) -> Result<usize, String>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<usize, String>> + Send + 'static,
    {
        self.diff_summaries
            .get_or_load(key, loader, || {
                "Diff summary task stopped unexpectedly".to_owned()
            })
            .await
    }

    /// Hard-evict PR observations and diff base entries matching a task's PR/branch/repo.
    pub fn invalidate_pull_request(
        &self,
        company_id: &str,
        repository: &str,
        branch: Option<&str>,
        pull_request_number: Option<u64>,
    ) {
        let repo = normalize_repo(repository);
        let branch = branch.filter(|value| !value.is_empty());
        self.pull_request_observations.invalidate_where(|key| {
            if key.company_id != company_id || key.repository != repo {
                return false;
            }
            match (branch, pull_request_number) {
                (None, None) => true,
                _ => {
                    branch.is_some_and(|b| key.branch == b)
                        || pull_request_number.is_some_and(|n| key.pull_request_number == Some(n))
                }
            }
        });
        // Merging or updating a PR can also advance the base branch SHA for the repository.
        self.diff_bases
            .invalidate_where(|key| key.company_id == company_id && key.repository == repo);
    }

    /// Hard-evict all PR observations and diff base entries for one repository in a company.
    pub fn invalidate_repository(&self, company_id: &str, repository: &str) {
        let repo = normalize_repo(repository);
        self.pull_request_observations
            .invalidate_where(|key| key.company_id == company_id && key.repository == repo);
        self.diff_bases
            .invalidate_where(|key| key.company_id == company_id && key.repository == repo);
    }

    /// Hard-evict all PR observations and diff base entries for one company.
    pub fn invalidate_company(&self, company_id: &str) {
        self.pull_request_observations
            .invalidate_where(|key| key.company_id == company_id);
        self.diff_bases
            .invalidate_where(|key| key.company_id == company_id);
    }

    /// Hard-evict all GitHub-backed entries (for host-wide GitHub credential changes).
    pub fn invalidate_all_github(&self) {
        self.pull_request_observations.clear();
        self.diff_bases.clear();
    }

    /// Hard-evict cached diff summary counts for a worktree path.
    pub fn invalidate_worktree_diff(&self, path: &Path) {
        self.diff_summaries
            .invalidate_where(|key| key.worktree_path == path);
    }

    /// Read a task's cache invalidation target from SQLite.
    pub fn task_target(state: &AppState, task_id: &str) -> Option<TaskCacheTarget> {
        let row: Option<(String, String, Option<String>, Option<String>)> = state
            .with_database(|database| {
                database
                    .connection()
                    .query_row(
                        "SELECT t.company_id, t.configuration_json, c.pull_request_json, c.worktree_json FROM suplex_tasks t LEFT JOIN suplex_task_controls c ON c.task_id = t.id WHERE t.id = ?1",
                        [task_id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                    )
                    .optional()
            })
            .ok()
            .flatten();
        let (company_id, config_raw, pull_raw, worktree_raw) = row?;
        let config: Value = serde_json::from_str(&config_raw).unwrap_or(Value::Null);
        let repository = config["repository"].as_str().unwrap_or_default().to_owned();
        let branch = config["branch"]
            .as_str()
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let source_pull_request_number = (config["source"]["kind"] == "pull_request")
            .then(|| config["source"]["number"].as_u64())
            .flatten();
        let pull_request_number = pull_raw
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .and_then(|pull| pull["number"].as_u64());
        let worktree_path = worktree_raw
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .and_then(|worktree| {
                worktree["path"]
                    .as_str()
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from)
            });
        Some(TaskCacheTarget {
            company_id,
            repository,
            branch,
            pull_request_number,
            source_pull_request_number,
            worktree_path,
        })
    }

    /// Hard-evict entries corresponding to a previously captured `TaskCacheTarget`.
    pub fn invalidate_task_target(&self, target: &TaskCacheTarget) {
        if !target.repository.is_empty() {
            self.invalidate_pull_request(
                &target.company_id,
                &target.repository,
                target.branch.as_deref(),
                target.pull_request_number,
            );
            if target.source_pull_request_number.is_some()
                && target.source_pull_request_number != target.pull_request_number
            {
                self.invalidate_pull_request(
                    &target.company_id,
                    &target.repository,
                    target.branch.as_deref(),
                    target.source_pull_request_number,
                );
            }
        }
        if let Some(path) = &target.worktree_path {
            self.invalidate_worktree_diff(path);
        }
    }

    /// Convenience helper: read task metadata from SQLite and hard-evict matching entries.
    pub fn invalidate_task(&self, state: &AppState, task_id: &str) {
        if let Some(target) = Self::task_target(state, task_id) {
            self.invalidate_task_target(&target);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    #[tokio::test]
    async fn fresh_hit_reuses_cached_value_without_reinvoking_loader() {
        let cache = CoalescedCache::<String, usize, String>::new(
            Duration::from_secs(5),
            Duration::from_secs(10),
            64,
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let first = {
            let calls = Arc::clone(&calls);
            cache
                .get_or_load(
                    "k1".to_owned(),
                    move || async move { Ok(calls.fetch_add(1, Ordering::SeqCst) + 1) },
                    || "aborted".to_owned(),
                )
                .await
                .unwrap()
        };
        let second = {
            let calls = Arc::clone(&calls);
            cache
                .get_or_load(
                    "k1".to_owned(),
                    move || async move { Ok(calls.fetch_add(1, Ordering::SeqCst) + 1) },
                    || "aborted".to_owned(),
                )
                .await
                .unwrap()
        };
        assert_eq!(first, 1);
        assert_eq!(second, 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn single_flight_coalesces_concurrent_misses() {
        let cache = Arc::new(CoalescedCache::<String, usize, String>::new(
            Duration::from_secs(5),
            Duration::from_secs(10),
            64,
        ));
        let calls = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(Notify::new());
        let entered = Arc::new(Notify::new());

        let mut handles = Vec::new();
        for _ in 0..8 {
            let cache = Arc::clone(&cache);
            let calls = Arc::clone(&calls);
            let gate = Arc::clone(&gate);
            let entered = Arc::clone(&entered);
            handles.push(tokio::spawn(async move {
                cache
                    .get_or_load(
                        "shared".to_owned(),
                        move || async move {
                            let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                            entered.notify_one();
                            gate.notified().await;
                            Ok(n)
                        },
                        || "aborted".to_owned(),
                    )
                    .await
                    .unwrap()
            }));
        }
        entered.notified().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        gate.notify_waiters();

        for handle in handles {
            assert_eq!(handle.await.unwrap(), 1);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn stale_while_revalidate_returns_stale_immediately_and_refreshes_once() {
        let cache = CoalescedCache::<String, usize, String>::new(
            Duration::from_millis(30),
            Duration::from_millis(500),
            64,
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let first = {
            let calls = Arc::clone(&calls);
            cache
                .get_or_load(
                    "swr".to_owned(),
                    move || async move { Ok(calls.fetch_add(1, Ordering::SeqCst) + 1) },
                    || "aborted".to_owned(),
                )
                .await
                .unwrap()
        };
        assert_eq!(first, 1);

        tokio::time::sleep(Duration::from_millis(45)).await;

        let refresh_gate = Arc::new(Notify::new());
        let refresh_started = Arc::new(Notify::new());
        let stale_one = {
            let calls = Arc::clone(&calls);
            let gate = Arc::clone(&refresh_gate);
            let started = Arc::clone(&refresh_started);
            cache
                .get_or_load(
                    "swr".to_owned(),
                    move || async move {
                        let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                        started.notify_one();
                        gate.notified().await;
                        Ok(n)
                    },
                    || "aborted".to_owned(),
                )
                .await
                .unwrap()
        };
        assert_eq!(stale_one, 1);
        refresh_started.notified().await;

        // A second stale read while the refresh is in-flight must not spawn another refresh.
        let stale_two = {
            let calls = Arc::clone(&calls);
            cache
                .get_or_load(
                    "swr".to_owned(),
                    move || async move { Ok(calls.fetch_add(1, Ordering::SeqCst) + 1) },
                    || "aborted".to_owned(),
                )
                .await
                .unwrap()
        };
        assert_eq!(stale_two, 1);
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        refresh_gate.notify_waiters();
        tokio::time::sleep(Duration::from_millis(20)).await;

        let refreshed = {
            let calls = Arc::clone(&calls);
            cache
                .get_or_load(
                    "swr".to_owned(),
                    move || async move { Ok(calls.fetch_add(1, Ordering::SeqCst) + 1) },
                    || "aborted".to_owned(),
                )
                .await
                .unwrap()
        };
        assert_eq!(refreshed, 2);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn errors_are_not_cached_and_next_call_retries() {
        let cache = CoalescedCache::<String, usize, String>::new(
            Duration::from_secs(5),
            Duration::from_secs(10),
            64,
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let failed = {
            let calls = Arc::clone(&calls);
            cache
                .get_or_load(
                    "err".to_owned(),
                    move || async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Err("upstream failed".to_owned())
                    },
                    || "aborted".to_owned(),
                )
                .await
        };
        assert_eq!(failed, Err("upstream failed".to_owned()));
        assert_eq!(cache.len(), 0);

        let recovered = {
            let calls = Arc::clone(&calls);
            cache
                .get_or_load(
                    "err".to_owned(),
                    move || async move { Ok(calls.fetch_add(1, Ordering::SeqCst) + 1) },
                    || "aborted".to_owned(),
                )
                .await
                .unwrap()
        };
        assert_eq!(recovered, 2);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn hard_invalidation_evicts_entries_and_prevents_stale_inflight_writeback() {
        let cache = Arc::new(CoalescedCache::<String, usize, String>::new(
            Duration::from_secs(5),
            Duration::from_secs(10),
            64,
        ));
        let first = cache
            .get_or_load("k".to_owned(), || async { Ok(1) }, || "aborted".to_owned())
            .await
            .unwrap();
        assert_eq!(first, 1);

        cache.invalidate_where(|key| key == "k");
        assert_eq!(cache.len(), 0);

        // Start a slow fetch, invalidate while it is in-flight, and ensure a post-invalidation
        // caller fetches fresh data without the slow pre-invalidation fetch overwriting it.
        let slow_gate = Arc::new(Notify::new());
        let slow_started = Arc::new(Notify::new());
        let slow_handle = {
            let cache = Arc::clone(&cache);
            let gate = Arc::clone(&slow_gate);
            let started = Arc::clone(&slow_started);
            tokio::spawn(async move {
                cache
                    .get_or_load(
                        "k".to_owned(),
                        move || async move {
                            started.notify_one();
                            gate.notified().await;
                            Ok(10)
                        },
                        || "aborted".to_owned(),
                    )
                    .await
                    .unwrap()
            })
        };
        slow_started.notified().await;
        cache.invalidate_where(|key| key == "k");

        let post_invalidation = cache
            .get_or_load("k".to_owned(), || async { Ok(20) }, || "aborted".to_owned())
            .await
            .unwrap();
        assert_eq!(post_invalidation, 20);

        slow_gate.notify_waiters();
        assert_eq!(slow_handle.await.unwrap(), 10);

        let after_slow_finished = cache
            .get_or_load("k".to_owned(), || async { Ok(30) }, || "aborted".to_owned())
            .await
            .unwrap();
        assert_eq!(after_slow_finished, 20);
    }

    #[tokio::test]
    async fn capacity_limit_evicts_oldest_entries() {
        let cache = CoalescedCache::<usize, usize, String>::new(
            Duration::from_secs(5),
            Duration::from_secs(10),
            3,
        );
        for key in 1..=4 {
            let value = cache
                .get_or_load(
                    key,
                    move || async move { Ok(key * 10) },
                    || "aborted".to_owned(),
                )
                .await
                .unwrap();
            assert_eq!(value, key * 10);
        }
        assert_eq!(cache.len(), 3);
        // Key 1 was evicted; loading it invokes the loader again with a new value.
        let reloaded = cache
            .get_or_load(1, || async { Ok(999) }, || "aborted".to_owned())
            .await
            .unwrap();
        assert_eq!(reloaded, 999);
        // Key 4 is still present.
        let cached = cache
            .get_or_load(4, || async { Ok(888) }, || "aborted".to_owned())
            .await
            .unwrap();
        assert_eq!(cached, 40);
    }

    #[tokio::test]
    async fn targeted_invalidation_evicts_only_matching_scopes() {
        let cache = ReadCache::new();
        let make_obs = |number: u64| CachedObservation {
            observation: Observation {
                exists: true,
                number: Some(number),
                ..Observation::default()
            },
            observed_at: "2026-09-02T00:00:00.000Z".to_owned(),
        };
        let key_a = PullRequestObservationKey::new(
            "https://api.github.com",
            "co_a",
            "Acme/Demo",
            "b1",
            Some(1),
        );
        let key_b = PullRequestObservationKey::new(
            "https://api.github.com",
            "co_a",
            "acme/demo",
            "b2",
            Some(2),
        );
        let key_other_co = PullRequestObservationKey::new(
            "https://api.github.com",
            "co_b",
            "acme/demo",
            "b1",
            Some(1),
        );

        for (key, num) in [(&key_a, 1), (&key_b, 2), (&key_other_co, 3)] {
            cache
                .get_or_load_pull_request_observation(key.clone(), move || async move {
                    Ok(make_obs(num))
                })
                .await
                .unwrap();
        }
        assert_eq!(cache.pull_request_observations.len(), 3);

        // Invalidating PR 1 in co_a evicts only key_a.
        cache.invalidate_pull_request("co_a", "ACME/DEMO", Some("b1"), Some(1));
        assert_eq!(cache.pull_request_observations.len(), 2);

        // Invalidating company co_a evicts key_b, keeping co_b intact.
        cache.invalidate_company("co_a");
        assert_eq!(cache.pull_request_observations.len(), 1);

        // Global GitHub invalidation evicts co_b too.
        cache.invalidate_all_github();
        assert_eq!(cache.pull_request_observations.len(), 0);
    }
}
