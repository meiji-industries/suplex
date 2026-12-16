//! Classifies runtime turn errors caused by provider rate limits or quota exhaustion
//! and parses optional reset times for automatic multi-account cascading and deferred retry.

use chrono::{DateTime, Duration, Utc};
use regex::Regex;
use serde_json::Value;

use crate::{
    profiles::{provider_auth::provider_label, provider_readiness::strip_ansi},
    tasks::control::HarnessKind,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RateLimitFailure {
    /// Concise error summary observed from the provider runtime.
    pub summary: String,
    /// Parsed reset time when reported by the provider error, if any.
    pub resets_at: Option<DateTime<Utc>>,
}

/// Default cooldown when a provider reports quota exhaustion without a parseable reset timestamp.
pub const DEFAULT_COOLDOWN_MINUTES: i64 = 15;
/// Maximum cooldown latched from a provider-reported reset timestamp so malformed far-future
/// values can never wedge an account indefinitely.
pub const MAX_RATE_LIMIT_COOLDOWN_DAYS: i64 = 14;

/// Bounds a provider-reported reset time into `(now, now + MAX_RATE_LIMIT_COOLDOWN_DAYS]`,
/// falling back to `now + DEFAULT_COOLDOWN_MINUTES` when missing or not in the future.
pub fn bound_rate_limit_cooldown(
    resets_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> DateTime<Utc> {
    let max_until = now + Duration::days(MAX_RATE_LIMIT_COOLDOWN_DAYS);
    match resets_at {
        Some(dt) if dt > now => dt.min(max_until),
        _ => now + Duration::minutes(DEFAULT_COOLDOWN_MINUTES),
    }
}

fn bounded_future(dt: DateTime<Utc>, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    (dt > now).then(|| dt.min(now + Duration::days(MAX_RATE_LIMIT_COOLDOWN_DAYS)))
}

fn bounded_offset_seconds(now: DateTime<Utc>, seconds: i64) -> Option<DateTime<Utc>> {
    (seconds > 0).then(|| {
        let max_seconds = MAX_RATE_LIMIT_COOLDOWN_DAYS * 86_400;
        now + Duration::seconds(seconds.min(max_seconds))
    })
}

/// Longest error text that phrase matching reads. Longer text is agent prose
/// that can mention rate limits while completing normal work.
const MAX_PHRASE_TEXT_CHARS: usize = 600;

const RATE_LIMIT_PHRASES: &[&str] = &[
    "you've hit your limit",
    "you have hit your limit",
    "hit your limit",
    "hit your usage limit",
    "you've hit your usage limit",
    "5-hour limit",
    "five-hour limit",
    "weekly limit",
    "usage limit reached",
    "usage_limit_exceeded",
    "usage limit exceeded",
    "rate_limit_error",
    "rate_limit_exceeded",
    "rate limit exceeded",
    "rate limit reached",
    "too many requests",
    "quota exceeded",
    "out of extra usage",
];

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

fn looks_like_git_or_github_error(normalized: &str) -> bool {
    normalized.contains("github.com")
        || normalized.contains("api.github.com")
        || normalized.contains("fatal:")
        || normalized.contains("remote:")
}

/// Parses a reset time from structured error metadata or natural-language error text.
pub fn parse_reset_time(text: &str, native: &Value, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    // 1. Structured fields in native error payload
    for pointer in [
        "/error/resets_at",
        "/error/resetsAt",
        "/error/data/resets_at",
        "/error/data/resetsAt",
        "/resets_at",
        "/resetsAt",
    ] {
        if let Some(value) = native.pointer(pointer) {
            if let Some(s) = value.as_str()
                && let Ok(parsed) = DateTime::parse_from_rfc3339(s.trim())
                && let Some(dt) = bounded_future(parsed.with_timezone(&Utc), now)
            {
                return Some(dt);
            }
            if let Some(epoch) = value.as_i64() {
                let dt = if epoch > 10_000_000_000 {
                    DateTime::<Utc>::from_timestamp_millis(epoch)
                } else {
                    DateTime::<Utc>::from_timestamp(epoch, 0)
                };
                if let Some(dt) = dt.and_then(|dt| bounded_future(dt, now)) {
                    return Some(dt);
                }
            }
        }
    }
    for pointer in [
        "/error/retry_after",
        "/error/retryAfter",
        "/error/resets_in_seconds",
        "/retry_after",
    ] {
        if let Some(secs) = native.pointer(pointer).and_then(Value::as_i64)
            && let Some(dt) = bounded_offset_seconds(now, secs)
        {
            return Some(dt);
        }
    }

    // 2. ISO-8601 timestamp inside error text
    let iso_re =
        Regex::new(r"\b\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})\b")
            .expect("iso regex");
    if let Some(found) = iso_re.find(text)
        && let Ok(parsed) = DateTime::parse_from_rfc3339(found.as_str())
        && let Some(dt) = bounded_future(parsed.with_timezone(&Utc), now)
    {
        return Some(dt);
    }

    // 3. Relative durations: "in 2 hours 15 minutes", "in 45 minutes", "in 30 seconds", "in 2h 10m"
    let lower = text.to_lowercase();
    let hm_re = Regex::new(
        r"(?:in|after)\s+(\d+)\s*(?:hours?|hrs?|h)\s*(?:and\s+)?(\d+)\s*(?:minutes?|mins?|m)\b",
    )
    .expect("hm regex");
    if let Some(cap) = hm_re.captures(&lower)
        && let (Ok(hours), Ok(mins)) = (cap[1].parse::<i64>(), cap[2].parse::<i64>())
        && (hours > 0 || mins > 0)
    {
        let total_secs = hours
            .saturating_mul(3600)
            .saturating_add(mins.saturating_mul(60));
        return bounded_offset_seconds(now, total_secs);
    }
    let hours_re = Regex::new(r"(?:in|after)\s+(\d+)\s*(?:hours?|hrs?|h)\b").expect("h regex");
    if let Some(cap) = hours_re.captures(&lower)
        && let Ok(hours) = cap[1].parse::<i64>()
        && hours > 0
    {
        return bounded_offset_seconds(now, hours.saturating_mul(3600));
    }
    let mins_re = Regex::new(r"(?:in|after)\s+(\d+)\s*(?:minutes?|mins?|m)\b").expect("m regex");
    if let Some(cap) = mins_re.captures(&lower)
        && let Ok(mins) = cap[1].parse::<i64>()
        && mins > 0
    {
        return bounded_offset_seconds(now, mins.saturating_mul(60));
    }
    let secs_re = Regex::new(r"(?:in|after)\s+(\d+)\s*(?:seconds?|secs?|s)\b").expect("s regex");
    if let Some(cap) = secs_re.captures(&lower)
        && let Ok(secs) = cap[1].parse::<i64>()
        && secs > 0
    {
        return bounded_offset_seconds(now, secs);
    }

    None
}

/// Returns a structured rate-limit failure when a terminal runtime error indicates
/// that the provider account hit its usage or rate limit.
pub fn detect_rate_limit(
    provider: HarnessKind,
    text: &str,
    native: &Value,
    now: DateTime<Utc>,
) -> Option<RateLimitFailure> {
    let label = provider_label(provider);
    let fallback = format!("{label} reached its usage limit.");

    // 1. Structured error objects (no text length limit)
    if let Some(error) = native.get("error") {
        let code_or_type = error
            .get("code")
            .or_else(|| error.get("type"))
            .or_else(|| error.get("name"))
            .and_then(Value::as_str)
            .map(str::to_lowercase);
        if matches!(
            code_or_type.as_deref(),
            Some(
                "rate_limit_error"
                    | "rate_limit_exceeded"
                    | "usage_limit_exceeded"
                    | "ratelimiterror"
                    | "insufficient_quota"
            )
        ) {
            let detail = error
                .pointer("/data/message")
                .or_else(|| error.get("message"))
                .and_then(Value::as_str)
                .filter(|message| !message.trim().is_empty())
                .unwrap_or(text);
            return Some(RateLimitFailure {
                summary: summarize_error(detail, &fallback),
                resets_at: parse_reset_time(detail, native, now),
            });
        }
    }

    // 2. Concise error messages
    let stripped = strip_ansi(text);
    let compact = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
    let normalized = compact.to_lowercase();
    if compact.chars().count() <= MAX_PHRASE_TEXT_CHARS
        && !looks_like_git_or_github_error(&normalized)
        && RATE_LIMIT_PHRASES
            .iter()
            .any(|phrase| normalized.contains(phrase))
    {
        return Some(RateLimitFailure {
            summary: summarize_error(&compact, &fallback),
            resets_at: parse_reset_time(&compact, native, now),
        });
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn detects_claude_and_codex_rate_limit_messages_and_parses_reset_time() {
        let now = DateTime::parse_from_rfc3339("2026-12-15T18:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let claude = detect_rate_limit(
            HarnessKind::ClaudeCode,
            "You've hit your limit · resets in 2 hours 15 minutes",
            &json!({}),
            now,
        )
        .expect("claude rate limit");
        assert!(claude.summary.contains("hit your limit"));
        assert_eq!(
            claude.resets_at,
            Some(now + Duration::hours(2) + Duration::minutes(15))
        );

        let codex = detect_rate_limit(
            HarnessKind::Codex,
            "You've hit your usage limit. Try again in 45 minutes.",
            &json!({}),
            now,
        )
        .expect("codex rate limit");
        assert_eq!(codex.resets_at, Some(now + Duration::minutes(45)));
    }

    #[test]
    fn detects_structured_rate_limit_errors_even_with_long_text() {
        let now = Utc::now();
        let long_text = "x ".repeat(400);
        let native = json!({
            "error": {
                "type": "rate_limit_error",
                "message": "5-hour usage limit reached",
                "retry_after": 600
            }
        });
        let failure = detect_rate_limit(HarnessKind::ClaudeCode, &long_text, &native, now)
            .expect("structured error");
        assert_eq!(failure.summary, "5-hour usage limit reached");
        assert_eq!(failure.resets_at, Some(now + Duration::seconds(600)));
    }

    #[test]
    fn ignores_long_agent_prose_and_github_rate_limits() {
        let now = Utc::now();
        let prose = format!(
            "I added retry handling when the API returns rate limit exceeded. {}",
            "Tests verify exponential backoff and jitter. ".repeat(20)
        );
        assert!(prose.chars().count() > MAX_PHRASE_TEXT_CHARS);
        assert_eq!(
            detect_rate_limit(HarnessKind::ClaudeCode, &prose, &json!({}), now),
            None
        );
        assert_eq!(
            detect_rate_limit(
                HarnessKind::Codex,
                "remote: api.github.com returned 429 Too Many Requests",
                &json!({}),
                now,
            ),
            None
        );
    }

    #[test]
    fn bounds_far_future_reset_times_and_falls_back_on_missing_or_past() {
        let now = DateTime::parse_from_rfc3339("2026-12-16T06:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let max_until = now + Duration::days(MAX_RATE_LIMIT_COOLDOWN_DAYS);
        assert_eq!(
            parse_reset_time(
                "",
                &json!({"error": {"resetsAt": "2099-01-01T00:00:00Z"}}),
                now
            ),
            Some(max_until)
        );
        assert_eq!(
            parse_reset_time("", &json!({"error": {"retry_after": 999_999_999}}), now),
            Some(max_until)
        );
        assert_eq!(
            bound_rate_limit_cooldown(Some(now + Duration::days(365)), now),
            max_until
        );
        assert_eq!(
            bound_rate_limit_cooldown(None, now),
            now + Duration::minutes(DEFAULT_COOLDOWN_MINUTES)
        );
        assert_eq!(
            bound_rate_limit_cooldown(Some(now - Duration::minutes(1)), now),
            now + Duration::minutes(DEFAULT_COOLDOWN_MINUTES)
        );
    }
}
