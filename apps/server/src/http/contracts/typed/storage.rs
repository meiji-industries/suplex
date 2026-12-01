//! Storage alert and on-demand cleanup contracts: the `storageAlert` in the
//! host health snapshot, and `/api/system/storage/cleanup*`.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use ts_rs::TS;

use super::{Contract, ContractResult, Fields, coerced, flag, int, one_of, text};

/// The most days a cleanup can look back. Ten years is more than any task age.
pub const MAX_CLEANUP_DAYS: f64 = 3650.0;

crate::shared::wire_enum! {
    /// `warning` asks for cleanup soon; `critical` means Suplex can fail to write.
    pub enum StorageAlertSeverity {
        Warning = "warning",
        Critical = "critical",
    }
}

crate::shared::wire_enum! {
    /// Why the host reports a storage alert.
    pub enum StorageAlertReason {
        LowDisk = "low_disk",
        ArtifactRootUnwritable = "artifact_root_unwritable",
        WalLarge = "wal_large",
    }
}

crate::shared::wire_enum! {
    /// The storage state that Suplex measured after a cleanup.
    pub enum StorageHealthStatus {
        Healthy = "healthy",
        Warning = "warning",
        Critical = "critical",
    }
}

/// A storage problem that cleanup can help with. Health omits it when storage is healthy.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct StorageAlert {
    pub severity: StorageAlertSeverity,
    pub reasons: Vec<StorageAlertReason>,
    pub summary: String,
    /// The least free space of the worktree and artifact roots.
    pub free_bytes: Option<u64>,
    /// The size of the filesystem that has `free_bytes` free.
    pub total_bytes: Option<u64>,
    /// The configured minimum. 0 turns the low-disk alert off.
    pub min_free_bytes: u64,
    /// Below this free space, health reports a warning.
    pub warning_free_bytes: u64,
}

/// `GET /api/system/storage/cleanup-preview`. Query values are text.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageCleanupQuery {
    pub older_than_days: i64,
    pub include_cancelled: String,
}

impl StorageCleanupQuery {
    pub fn include_cancelled(&self) -> bool {
        self.include_cancelled == "true"
    }
}

impl Contract for StorageCleanupQuery {
    fn schema(input: Option<&Value>) -> ContractResult<Value> {
        Fields::new(input)?
            .req("olderThanDays", coerced(1.0, MAX_CLEANUP_DAYS))
            .or(
                "includeCancelled",
                json!("true"),
                one_of(&["true", "false"]),
            )
            .strict()
    }
}

/// `POST /api/system/storage/cleanup`.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageCleanupBody {
    pub older_than_days: i64,
    pub include_cancelled: bool,
    pub idempotency_key: String,
}

impl Contract for StorageCleanupBody {
    fn schema(input: Option<&Value>) -> ContractResult<Value> {
        Fields::new(input)?
            .req("olderThanDays", int(1.0, MAX_CLEANUP_DAYS))
            .or("includeCancelled", json!(true), flag)
            .req("idempotencyKey", text(1, 256))
            .strict()
    }
}

/// What a cleanup with these parameters would archive now.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct StorageCleanupPreview {
    pub older_than_days: i64,
    pub include_cancelled: bool,
    /// Delivered and cancelled tasks that cleanup selects.
    pub eligible_count: u64,
    pub delivered_count: u64,
    pub cancelled_count: u64,
    /// Selected tasks that cleanup skips now: a session operation or another
    /// archive is active. Uncommitted files are found only when cleanup runs.
    pub skipped_count: u64,
    /// Disk use of the selected worktrees. Suplex stops counting after a time
    /// and entry limit, so the value can be lower than the real use.
    pub estimated_reclaimable_bytes: u64,
    /// False when Suplex stopped counting at the limit.
    pub estimate_complete: bool,
    pub free_bytes: Option<u64>,
    pub min_free_bytes: u64,
}

/// The result of one cleanup. A repeated idempotency key returns the first result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct StorageCleanupResponse {
    pub archived_count: u64,
    pub skipped_count: u64,
    pub failed_count: u64,
    /// Disk use of the archived worktrees, measured before archive.
    pub reclaimed_bytes: u64,
    pub free_bytes_after: Option<u64>,
    pub health_status: StorageHealthStatus,
}
