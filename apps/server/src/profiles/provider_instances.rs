//! Local provider instances: a private home directory per dedicated Claude Code or Codex login.

use crate::identity::IdentityError;
use crate::identity::auth::UserRole;
use crate::shared::time::now_millis_rfc3339;
use std::{
    error::Error,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
};

use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};

use crate::platform::database::SuplexDatabase;
use crate::tasks::control::HarnessKind;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

const SELECTION: &str = "SELECT id, provider, label, home_directory, sort_order, created_at, updated_at FROM suplex_provider_instances";

/// Providers that support isolated local account directories (`CLAUDE_CONFIG_DIR` / `CODEX_HOME`).
pub fn supports_instances(provider: &str) -> bool {
    matches!(
        HarnessKind::parse(provider),
        Some(HarnessKind::ClaudeCode | HarnessKind::Codex)
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderInstanceRecord {
    pub id: String,
    pub provider: HarnessKind,
    pub label: String,
    pub home_directory: String,
    pub sort_order: i64,
    pub created_at: String,
    pub updated_at: String,
}

fn failure(message: &'static str, status_code: u16) -> Box<dyn Error + Send + Sync> {
    IdentityError::auth(message, status_code, "auth_failure").into()
}

pub fn provider_instances_directory(database_path: &Path) -> PathBuf {
    database_path
        .parent()
        .unwrap_or(Path::new("."))
        .join("provider-instances")
}

fn require_admin(database: &SuplexDatabase, user_id: &str) -> Result<()> {
    let role: Option<UserRole> = database
        .connection()
        .query_row(
            "SELECT role FROM suplex_users WHERE id = ?1 AND status = 'active'",
            [user_id],
            |row| row.get(0),
        )
        .optional()?;
    if role == Some(UserRole::Admin) {
        Ok(())
    } else {
        Err(failure("Administrator access required", 403))
    }
}

fn instance(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": row.get::<_, String>(0)?,
        "provider": row.get::<_, String>(1)?,
        "label": row.get::<_, String>(2)?,
        "homeDirectory": row.get::<_, String>(3)?,
        "sortOrder": row.get::<_, i64>(4)?,
        "createdAt": row.get::<_, String>(5)?,
        "updatedAt": row.get::<_, String>(6)?,
    }))
}

fn instance_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProviderInstanceRecord> {
    Ok(ProviderInstanceRecord {
        id: row.get(0)?,
        provider: row.get(1)?,
        label: row.get(2)?,
        home_directory: row.get(3)?,
        sort_order: row.get(4)?,
        created_at: row.get(5)?,
        updated_at: row.get(6)?,
    })
}

/// Internal read of all configured provider instances in cascade order. Caller authorizes.
pub fn list_all(database: &SuplexDatabase) -> Result<Vec<ProviderInstanceRecord>> {
    let mut statement = database.connection().prepare(&format!(
        "{SELECTION} ORDER BY provider, sort_order, label COLLATE NOCASE, id"
    ))?;
    Ok(statement
        .query_map([], instance_record)?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Internal read of configured provider instances for one provider in cascade order. Caller authorizes.
pub fn list_for_provider(
    database: &SuplexDatabase,
    provider: HarnessKind,
) -> Result<Vec<ProviderInstanceRecord>> {
    let mut statement = database.connection().prepare(&format!(
        "{SELECTION} WHERE provider = ?1 ORDER BY sort_order, label COLLATE NOCASE, id"
    ))?;
    Ok(statement
        .query_map([provider.as_str()], instance_record)?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

fn get(database: &SuplexDatabase, id: &str) -> Result<Value> {
    database
        .connection()
        .query_row(&format!("{SELECTION} WHERE id = ?1"), [id], instance)
        .optional()?
        .ok_or_else(|| failure("Not found", 404))
}

pub fn list(database: &SuplexDatabase, user_id: &str) -> Result<Vec<Value>> {
    require_admin(database, user_id)?;
    let mut statement = database.connection().prepare(&format!(
        "{SELECTION} ORDER BY provider, sort_order, label COLLATE NOCASE, id"
    ))?;
    Ok(statement
        .query_map([], instance)?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

/// `provider` and `label` come from the validated create body.
pub fn create(
    database: &mut SuplexDatabase,
    user_id: &str,
    provider: &str,
    label: &str,
) -> Result<Value> {
    require_admin(database, user_id)?;
    if !supports_instances(provider) {
        return Err(failure(
            "This provider does not support local instances",
            422,
        ));
    }
    let id = format!("instance_{}", uuid::Uuid::new_v4().simple());
    let database_path = PathBuf::from(
        database
            .connection()
            .path()
            .ok_or("Database has no file path")?,
    );
    let home = provider_instances_directory(&database_path).join(&id);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&home)?;
    let now = now_millis_rfc3339();
    database.transaction(true, |database| {
        let next_order: i64 = database.connection().query_row(
            "SELECT COALESCE(MAX(sort_order), 0) + 10 FROM suplex_provider_instances WHERE provider = ?1",
            [provider],
            |row| row.get(0),
        )?;
        database.connection().execute(
            "INSERT INTO suplex_provider_instances (id, provider, label, home_directory, sort_order, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
            params![id, provider, label, home.to_string_lossy(), next_order, now],
        )?;
        Ok(())
    })?;
    get(database, &id)
}

/// Sets the cascade priority order for dedicated instances of one provider.
pub fn reorder(
    database: &mut SuplexDatabase,
    user_id: &str,
    provider: &str,
    instance_ids: &[String],
) -> Result<()> {
    require_admin(database, user_id)?;
    if !supports_instances(provider) {
        return Err(failure(
            "This provider does not support local instances",
            422,
        ));
    }
    let now = now_millis_rfc3339();
    database.transaction(true, |database| {
        for (index, id) in instance_ids.iter().enumerate() {
            let order = i64::try_from(index + 1).unwrap_or(i64::MAX / 10) * 10;
            database.connection().execute(
                "UPDATE suplex_provider_instances SET sort_order = ?1, updated_at = ?2 WHERE id = ?3 AND provider = ?4",
                params![order, now, id, provider],
            )?;
        }
        Ok(())
    })
}

pub fn delete(database: &mut SuplexDatabase, user_id: &str, id: &str) -> Result<()> {
    require_admin(database, user_id)?;
    let instance = get(database, id)?;
    database.transaction(true, |database| {
        let referenced: bool = database.connection().query_row(
            "SELECT EXISTS(SELECT 1 FROM suplex_profiles WHERE provider_instance_id = ?1) OR EXISTS(SELECT 1 FROM suplex_projects p, json_each(p.provider_policy_json, '$.allowedInstanceIds') allowed WHERE allowed.value = ?1)",
            [id],
            |row| row.get(0),
        )?;
        if referenced {
            return Err(failure("This provider instance is used by an agent profile or project", 409));
        }
        database
            .connection()
            .execute("DELETE FROM suplex_provider_instances WHERE id = ?1", [id])?;
        Ok(())
    })?;
    match std::fs::remove_dir_all(instance["homeDirectory"].as_str().unwrap_or_default()) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}
