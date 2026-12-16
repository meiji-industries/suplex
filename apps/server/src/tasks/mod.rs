pub mod agent_api;
pub mod agent_profiles;
pub mod agent_transcript;
pub mod agent_turns;
pub mod analytics;
pub mod archive;
pub mod artifacts;
pub mod commands;
pub mod control;
pub mod creation;
pub mod dependencies;
pub mod health;
pub mod host;
pub mod images;
pub mod integration;
pub mod issue_context;
pub mod limits;
pub mod pane_layout;
pub mod preparation;
pub mod pull_request_dependencies;
pub mod repository;
pub mod response;
pub mod session_history;
pub mod sources;
pub mod templates;
pub mod timeline;
pub mod today_repository;
pub mod worktree;
pub mod worktree_open;

use serde_json::{Map, Value};

use crate::shared::PublicFailure;

/// Task command refusals, and the task domain's internal failures.
#[derive(Debug, thiserror::Error)]
pub enum TaskError {
    /// TypeScript `TaskFailure`.
    #[error("{message}")]
    Failure {
        status: u16,
        code: &'static str,
        message: String,
    },
    /// TypeScript `TaskConflict`.
    #[error("This idempotency key belongs to a different request")]
    Conflict,
    /// TypeScript `TaskSourceFailure`.
    #[error("{message}")]
    Source {
        status: u16,
        code: &'static str,
        message: &'static str,
    },
    /// A task failure with the runtime detail fields TypeScript spreads into the error body.
    #[error("{message}")]
    Agent {
        status: u16,
        code: &'static str,
        message: String,
        details: Map<String, Value>,
    },
    #[error("A task already uses this pull request.")]
    PullRequestOwned,
    /// A task invariant failed. Browsers see a server error.
    #[error("{0}")]
    Internal(String),
}

impl TaskError {
    pub fn new(message: impl Into<String>, status: u16) -> Self {
        Self::Failure {
            status,
            code: "task_failure",
            message: message.into(),
        }
    }

    pub fn not_found() -> Self {
        Self::new("Not found", 404)
    }

    /// A 422 refusal of one request field. The agent API spreads the field
    /// into its error body; the board lists it as a finding.
    pub fn field(code: &'static str, message: impl Into<String>, field: &str, value: &str) -> Self {
        let message = message.into();
        let details = serde_json::json!({"field": field, "value": value, "reason": message});
        Self::Agent {
            status: 422,
            code,
            message,
            details: details.as_object().cloned().unwrap_or_default(),
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::Internal(message.into())
    }

    pub fn is_pull_request_owned(error: &(dyn std::error::Error + 'static)) -> bool {
        matches!(error.downcast_ref(), Some(Self::PullRequestOwned))
    }
}

impl From<TaskError> for PublicFailure {
    fn from(error: TaskError) -> Self {
        let message = error.to_string();
        match error {
            TaskError::Agent {
                status,
                code,
                details,
                ..
            } if details.contains_key("field") => PublicFailure::new(status, &message)
                .with_code(code)
                .with_findings(
                    serde_json::json!([{"code": code, "field": details.get("field"), "message": message}]),
                ),
            // TypeScript `sendDomainFailure` shows every task code except `task_failure`.
            TaskError::Failure { status, code, .. } | TaskError::Agent { status, code, .. }
                if code != "task_failure" =>
            {
                PublicFailure::new(status, message).with_code(code)
            }
            TaskError::Failure { status, .. } | TaskError::Agent { status, .. } => {
                PublicFailure::new(status, message)
            }
            TaskError::Conflict => PublicFailure::new(409, message),
            TaskError::Source { status, code, .. } => {
                PublicFailure::new(status, message).with_code(code)
            }
            TaskError::PullRequestOwned => PublicFailure::new(409, message),
            TaskError::Internal(_) => PublicFailure::internal(),
        }
    }
}

/// Check task existence and the user's current company access.
pub fn authorize_task(
    database: &crate::platform::database::SuplexDatabase,
    user_id: &str,
    task_id: &str,
) -> crate::platform::database::DatabaseResult<String> {
    use rusqlite::OptionalExtension;
    let company: Option<String> = database
        .connection()
        .query_row(
            "SELECT company_id FROM suplex_tasks WHERE id = ?1",
            [task_id],
            |row| row.get(0),
        )
        .optional()?;
    let company = company.ok_or_else(TaskError::not_found)?;
    crate::identity::companies::require_company_access(database, user_id, &company)?;
    Ok(company)
}

/// Parse a task issue key such as `ACME-42` (case-insensitive) into `(UPPER_CODE, number)`.
pub fn parse_issue_key(reference: &str) -> Option<(String, i64)> {
    let (code, number) = reference.split_once('-')?;
    let code_bytes = code.as_bytes();
    if !(2..=10).contains(&code_bytes.len())
        || !code_bytes[0].is_ascii_alphabetic()
        || !code_bytes[1..].iter().all(u8::is_ascii_alphanumeric)
    {
        return None;
    }
    if number.is_empty()
        || number.starts_with('0')
        || !number.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let issue_number = number.parse::<i64>().ok()?;
    (issue_number > 0).then(|| (code.to_ascii_uppercase(), issue_number))
}

/// Resolve a task reference (either canonical `task_<hex>` ID or case-insensitive `<CODE>-<NUMBER>`
/// issue key) across companies visible to `user_id`, returning `(task_id, company_id)`.
///
/// When multiple visible companies share the same legacy `issue_code`, `preferred_company_id`
/// disambiguates if provided; otherwise an ambiguous lookup returns 404 rather than guessing.
pub fn resolve_task_reference(
    database: &crate::platform::database::SuplexDatabase,
    user_id: &str,
    task_ref: &str,
    preferred_company_id: Option<&str>,
) -> crate::platform::database::DatabaseResult<(String, String)> {
    use rusqlite::{OptionalExtension, params};
    use std::collections::HashSet;

    if let Some(company_id) = database
        .connection()
        .query_row(
            "SELECT company_id FROM suplex_tasks WHERE id = ?1",
            [task_ref],
            |row| row.get::<_, String>(0),
        )
        .optional()?
    {
        crate::identity::companies::require_company_access(database, user_id, &company_id)?;
        return Ok((task_ref.to_owned(), company_id));
    }

    let Some((issue_code, issue_number)) = parse_issue_key(task_ref) else {
        return Err(TaskError::not_found().into());
    };

    let visible = crate::identity::companies::list_visible_companies(database, user_id)?;
    let visible_ids: HashSet<&str> = visible.iter().map(|company| company.id.as_str()).collect();

    let mut statement = database.connection().prepare(
        "SELECT t.id, t.company_id FROM suplex_tasks t JOIN suplex_companies c ON c.id = t.company_id WHERE upper(c.issue_code) = ?1 AND t.issue_number = ?2",
    )?;
    let matches = statement
        .query_map(params![issue_code, issue_number], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .filter(|(_, company_id)| visible_ids.contains(company_id.as_str()))
        .collect::<Vec<_>>();

    match matches.as_slice() {
        [(task_id, company_id)] => Ok((task_id.clone(), company_id.clone())),
        [] => Err(TaskError::not_found().into()),
        multiple => {
            if let Some(preferred) = preferred_company_id
                && let Some((task_id, company_id)) = multiple
                    .iter()
                    .find(|(_, company_id)| company_id == preferred)
            {
                return Ok((task_id.clone(), company_id.clone()));
            }
            Err(TaskError::not_found().into())
        }
    }
}
