//! Classifies runtime turn errors caused by a disconnected or expired provider sign-in.

use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use ts_rs::TS;

use crate::{
    platform::database::SuplexDatabase, profiles::provider_readiness::strip_ansi,
    tasks::control::HarnessKind,
};

/// Structured provider authentication prompt attached to a paused task question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ProviderAuthPrompt {
    pub provider: HarnessKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub provider_instance_id: Option<String>,
    /// Friendly name of the provider or local instance (for example "Claude Code" or "Work").
    pub label: String,
    /// Agent role whose turn failed (for example "Coordinator", "Worker", or "Reviewer").
    pub agent_role: String,
    /// Concise error detail observed from the provider runtime.
    pub summary: String,
}

/// Display name for a harness provider.
pub fn provider_label(provider: HarnessKind) -> &'static str {
    match provider {
        HarnessKind::Opencode => "OpenCode",
        HarnessKind::ClaudeCode => "Claude Code",
        HarnessKind::Devin => "Devin CLI",
        HarnessKind::Codex => "Codex CLI",
        HarnessKind::Pi => "Pi",
        HarnessKind::Omp => "OMP",
        HarnessKind::Antigravity => "Antigravity",
    }
}

/// Friendly label for a provider login, preferring the local instance label when present.
pub fn login_label(
    database: &SuplexDatabase,
    provider: HarnessKind,
    provider_instance_id: Option<&str>,
) -> String {
    provider_instance_label(database, provider_instance_id)
        .unwrap_or_else(|| provider_label(provider).to_owned())
}

/// Stored label of a local provider instance, when it exists.
pub fn provider_instance_label(
    database: &SuplexDatabase,
    provider_instance_id: Option<&str>,
) -> Option<String> {
    let id = provider_instance_id.filter(|id| !id.is_empty())?;
    database
        .connection()
        .query_row(
            "SELECT label FROM suplex_provider_instances WHERE id = ?1",
            [id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten()
        .map(|label| label.trim().to_owned())
        .filter(|label| !label.is_empty())
}

/// Simplified Technical English question text for a task paused on provider sign-in.
pub fn question_text(label: &str, agent_role: &str) -> String {
    format!(
        "{label} is not signed in. Suplex paused the {agent_role} turn. Sign in to {label}, then retry the task."
    )
}

const AUTH_ERROR_PHRASES: &[&str] = &[
    "failed to authenticate",
    "claude auth login",
    "claude setup-token",
    "opencode auth login",
    "codex login",
    "agy acp --login",
    "please run /login",
    "run /login",
    "not logged in",
    "logged out",
    "not signed in",
    "login reached its time limit",
    "oauth token has expired",
    "oauth token expired",
    "invalid api key",
    "invalid_api_key",
    "invalid x-api-key",
    "authentication_error",
    "authentication required",
    "providerautherror",
    "unauthenticated",
    "no credentials",
    "missing api key",
    "login required",
];

/// Longest error text that the phrase list reads. A provider runtime reports a
/// sign-in failure in one short message. Longer text is agent prose that can
/// quote these phrases.
const MAX_PHRASE_TEXT_CHARS: usize = 600;

fn summarize_error(raw: &str, fallback: &str) -> String {
    let cleaned = strip_ansi(raw)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if cleaned.is_empty() {
        return fallback.to_owned();
    }
    const MAX_CHARS: usize = 280;
    if cleaned.chars().count() <= MAX_CHARS {
        return cleaned;
    }
    let truncated: String = cleaned.chars().take(MAX_CHARS).collect();
    truncated
        .rsplit_once(' ')
        .map_or(truncated.clone(), |(head, _)| head.to_owned())
}

/// Returns a concise summary when a terminal runtime error indicates that the
/// provider sign-in is missing, expired, or rejected.
pub fn detect_auth_failure(provider: HarnessKind, text: &str, native: &Value) -> Option<String> {
    let label = provider_label(provider);
    let fallback = format!("{label} authentication failed.");
    if let Some(error) = native.get("error")
        && error
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| name.eq_ignore_ascii_case("ProviderAuthError"))
    {
        let detail = error
            .pointer("/data/message")
            .and_then(Value::as_str)
            .filter(|message| !message.trim().is_empty())
            .unwrap_or(text);
        return Some(summarize_error(detail, &fallback));
    }

    let stripped = strip_ansi(text);
    let compact = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
    let normalized = compact.to_lowercase();
    if compact.chars().count() <= MAX_PHRASE_TEXT_CHARS
        && AUTH_ERROR_PHRASES
            .iter()
            .any(|phrase| normalized.contains(phrase))
    {
        return Some(summarize_error(&compact, &fallback));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn detects_claude_expired_oauth_and_signed_out_errors() {
        let expired = "Failed to authenticate: this login reached its time limit and cannot be renewed. Run claude auth login to sign in again, or use claude setup-token and set CLAUDE_CODE_OAUTH_TOKEN for unattended jobs";
        let summary =
            detect_auth_failure(HarnessKind::ClaudeCode, expired, &json!({})).expect("auth error");
        assert!(summary.contains("Failed to authenticate"));

        let not_logged_in = "\x1b[31mError: Not logged in\x1b[0m";
        assert_eq!(
            detect_auth_failure(HarnessKind::ClaudeCode, not_logged_in, &json!({})).as_deref(),
            Some("Error: Not logged in")
        );
    }

    #[test]
    fn detects_opencode_structured_provider_auth_error() {
        let native = json!({
            "error": {
                "name": "ProviderAuthError",
                "data": { "providerID": "anthropic", "message": "Token rejected" }
            }
        });
        assert_eq!(
            detect_auth_failure(HarnessKind::Opencode, "", &native).as_deref(),
            Some("Token rejected")
        );
    }

    #[test]
    fn ignores_non_authentication_runtime_errors() {
        assert_eq!(
            detect_auth_failure(
                HarnessKind::ClaudeCode,
                "Rate limit exceeded. Retry in 30 seconds.",
                &json!({})
            ),
            None
        );
        assert_eq!(
            detect_auth_failure(
                HarnessKind::Codex,
                "Context window exceeded for this session.",
                &json!({})
            ),
            None
        );
        assert_eq!(
            detect_auth_failure(
                HarnessKind::Opencode,
                "Network connection reset by peer",
                &json!({"error": {"name": "NetworkError"}})
            ),
            None
        );
    }

    #[test]
    fn truncates_long_auth_errors_cleanly_without_ellipses() {
        let long = format!("Failed to authenticate: {}", "token ".repeat(80));
        let summary = detect_auth_failure(HarnessKind::ClaudeCode, &long, &json!({})).unwrap();
        assert!(summary.chars().count() <= 280);
        assert!(!summary.contains("..."));
    }

    #[test]
    fn builds_ste_question_text() {
        assert_eq!(
            question_text("Claude Code", "Coordinator"),
            "Claude Code is not signed in. Suplex paused the Coordinator turn. Sign in to Claude Code, then retry the task."
        );
    }

    #[test]
    fn ignores_agent_prose_and_git_errors_that_quote_sign_in_phrases() {
        let prose = format!(
            "I updated the session middleware. {} A visitor who is not logged in now gets a redirect.",
            "The handler reads the cookie and checks the expiry. ".repeat(15)
        );
        assert!(prose.chars().count() > MAX_PHRASE_TEXT_CHARS);
        assert_eq!(
            detect_auth_failure(HarnessKind::ClaudeCode, &prose, &json!({})),
            None
        );
        assert_eq!(
            detect_auth_failure(
                HarnessKind::ClaudeCode,
                "remote: Invalid username or password. fatal: Authentication failed for 'https://example.com/repo.git/'",
                &json!({})
            ),
            None
        );
        // A structured provider error has no length limit.
        let native =
            json!({"error": {"name": "ProviderAuthError", "data": {"message": "Token rejected"}}});
        assert_eq!(
            detect_auth_failure(HarnessKind::Opencode, &prose, &native).as_deref(),
            Some("Token rejected")
        );
    }
}
