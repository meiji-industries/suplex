//! `http/contracts/system-events.ts` and `http/contracts/update.ts` requests.

use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    Contract, ContractResult, Fields, MAX, choice, flag, formatted, int, number, one_of, rule, text,
};
use crate::platform::{
    environment_settings::{self, EnvironmentSettings, MAX_MIN_FREE_DISK_GB, UpdateChannel},
    experiments::{Experiment, ExperimentState},
};

pub const CLIENT_STATES: &[&str] = &[
    "startup",
    "resumed",
    "api_activity",
    "pageshow",
    "pagehide",
    "visible",
    "hidden",
    "online",
    "offline",
];

static UUID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[1-8][0-9a-fA-F]{3}-[89abAB][0-9a-fA-F]{3}-[0-9a-fA-F]{12}|00000000-0000-0000-0000-000000000000|ffffffff-ffff-ffff-ffff-ffffffffffff)$").expect("Zod UUID pattern")
});

/// `z.iso.datetime()`: UTC only, optional seconds, any fraction.
static DATETIME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:(?:\d\d[2468][048]|\d\d[13579][26]|\d\d0[48]|[02468][048]00|[13579][26]00)-02-29|\d{4}-(?:(?:0[13578]|1[02])-(?:0[1-9]|[12]\d|3[01])|(?:0[469]|11)-(?:0[1-9]|[12]\d|30)|(?:02)-(?:0[1-9]|1\d|2[0-8])))T(?:[01]\d|2[0-3]):[0-5]\d(?::[0-5]\d(?:\.\d+)?)?Z$").expect("Zod datetime pattern")
});

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ClientLifecycle {
    pub state: String,
    pub tab_id: String,
    pub document_id: String,
    pub client_time: String,
    pub visible: bool,
    pub online: bool,
}

fn uuid(value: &str, _: &()) -> garde::Result {
    rule(UUID.is_match(value), "invalid_format")
}

fn datetime(value: &str, _: &()) -> garde::Result {
    rule(DATETIME.is_match(value), "invalid_format")
}

impl Contract for ClientLifecycle {
    fn schema(input: Option<&Value>) -> ContractResult<Value> {
        Fields::new(input)?
            .req("state", one_of(CLIENT_STATES))
            .req("tabId", formatted(0, MAX, uuid))
            .req("documentId", formatted(0, MAX, uuid))
            .req("clientTime", formatted(0, MAX, datetime))
            .req("visible", flag)
            .req("online", flag)
            .strict()
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct UpdateQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
}

impl Contract for UpdateQuery {
    fn schema(input: Option<&Value>) -> ContractResult<Value> {
        Fields::new(input)?.opt("check", one_of(&["1"])).strict()
    }
}

/// `HealthQuerySchema`: the project and profiles whose providers to check.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthQuery {
    pub project_id: Option<String>,
    pub profile_ids: Option<String>,
}

impl Contract for HealthQuery {
    fn schema(input: Option<&Value>) -> ContractResult<Value> {
        Fields::new(input)?
            .opt("projectId", text(1, MAX))
            .opt("profileIds", text(1, MAX))
            .strict()
    }
}

/// The outcome of the one-click Herdr install and start.
#[derive(Debug, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct HerdrInstallResponse {
    pub ok: bool,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub remedy: Option<String>,
}

/// Host-wide experiments that change what every signed-in user sees.
#[derive(Debug, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ExperimentsResponse {
    pub today_page: bool,
    pub host_terminal: bool,
}

/// One opt-in experiment in Settings > Experiments.
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ExperimentItemResponse {
    pub key: Experiment,
    pub label: String,
    pub description: String,
    pub enabled: bool,
    pub overridden_by_env: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub env_override: Option<String>,
}

impl From<ExperimentState> for ExperimentItemResponse {
    fn from(state: ExperimentState) -> Self {
        Self {
            key: state.spec.key,
            label: state.spec.label.to_owned(),
            description: state.spec.description.to_owned(),
            enabled: state.enabled,
            overridden_by_env: state.overridden_by_env,
            env_override: state.spec.env_override.map(str::to_owned),
        }
    }
}

/// `GET /api/admin/experiments`: all active experiments for this host.
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct AdminExperimentsResponse {
    pub experiments: Vec<ExperimentItemResponse>,
}

/// `PUT /api/admin/experiments/{key}` request body.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExperimentToggleBody {
    pub enabled: bool,
}

impl Contract for ExperimentToggleBody {
    fn schema(input: Option<&Value>) -> ContractResult<Value> {
        Fields::new(input)?.req("enabled", flag).finish()
    }
}

#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct TelemetryResponse {
    // True only for an administrator who still has to see the notice.
    pub notice_required: bool,
    // True only while this signed-in browser may send product analytics.
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub project_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub installation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub app_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub app_revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub user_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub user_role: Option<TelemetryUserRole>,
    /// This user's Suplex account, their PostHog person across hosts.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub account_id: Option<String>,
}

crate::shared::wire_enum! {
    pub enum TelemetryUserRole {
        Admin = "admin",
        Member = "member",
    }
}

/// The host environment settings that administrators edit.
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct EnvironmentSettingsResponse {
    #[serde(serialize_with = "js_number")]
    #[ts(type = "number")]
    pub min_free_disk_gb: f64,
    #[serde(serialize_with = "js_number")]
    #[ts(type = "number")]
    pub default_budget_usd: f64,
    #[ts(type = "number")]
    pub default_max_turns: i64,
    pub host_terminal_enabled: bool,
    pub telemetry_enabled: bool,
    /// Days after its last activity that a delivered or cancelled task is
    /// archived. 0 turns automatic archiving off.
    #[ts(type = "number")]
    pub auto_archive_after_days: i64,
    /// Days after a task is archived that its runtime directories are pruned
    /// and its usage rows are rolled up. 0 turns retention sweeping off.
    #[ts(type = "number")]
    pub archive_retention_days: i64,
    pub update_channel: UpdateChannel,
}

/// A whole number prints without a fraction, as JavaScript prints it.
fn js_number<S: serde::Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    environment_settings::js_number(*value).serialize(serializer)
}

impl From<EnvironmentSettings> for EnvironmentSettingsResponse {
    fn from(settings: EnvironmentSettings) -> Self {
        Self {
            min_free_disk_gb: settings.min_free_disk_gb,
            default_budget_usd: settings.default_budget_usd,
            default_max_turns: settings.default_max_turns,
            host_terminal_enabled: settings.host_terminal_enabled,
            telemetry_enabled: settings.telemetry_enabled,
            auto_archive_after_days: settings.auto_archive_after_days,
            archive_retention_days: settings.archive_retention_days,
            update_channel: settings.update_channel,
        }
    }
}

/// `EnvironmentSettingsBodySchema`: at least one bounded setting.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentPatch {
    pub min_free_disk_gb: Option<f64>,
    pub default_budget_usd: Option<f64>,
    pub default_max_turns: Option<i64>,
    pub host_terminal_enabled: Option<bool>,
    pub telemetry_enabled: Option<bool>,
    pub auto_archive_after_days: Option<i64>,
    pub archive_retention_days: Option<i64>,
    pub update_channel: Option<UpdateChannel>,
}

impl Contract for EnvironmentPatch {
    fn schema(input: Option<&Value>) -> ContractResult<Value> {
        let mut fields = Fields::new(input)?
            .opt("minFreeDiskGb", number(0.0, MAX_MIN_FREE_DISK_GB))
            .opt("defaultBudgetUsd", number(0.0, f64::MAX))
            .opt("defaultMaxTurns", int(0.0, f64::MAX))
            .opt("hostTerminalEnabled", flag)
            .opt("telemetryEnabled", flag)
            .opt("autoArchiveAfterDays", int(0.0, f64::MAX))
            .opt("archiveRetentionDays", int(0.0, f64::MAX))
            .opt("updateChannel", choice::<UpdateChannel>);
        if fields.refinable()
            && [
                "minFreeDiskGb",
                "defaultBudgetUsd",
                "defaultMaxTurns",
                "hostTerminalEnabled",
                "telemetryEnabled",
                "autoArchiveAfterDays",
                "archiveRetentionDays",
                "updateChannel",
            ]
            .iter()
            .all(|name| fields.raw(name).is_none())
        {
            fields.fail("custom", ".");
        }
        fields.finish()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::http::contracts::typed::{ContractFailure, issue};

    #[test]
    fn client_lifecycle_rejects_malformed_identity_and_time() {
        let body = json!({"state":"startup","tabId":"not-a-uuid","documentId":"11111111-1111-4111-8111-111111111111","clientTime":"2026-09-22T12:00:00+01:00","visible":true,"online":false});
        let Err(ContractFailure::Issues(issues)) = ClientLifecycle::parse(Some(&body)) else {
            panic!("malformed lifecycle accepted");
        };
        assert_eq!(
            issues,
            [
                issue("invalid_format", ".tabId"),
                issue("invalid_format", ".clientTime")
            ]
        );
    }
}
