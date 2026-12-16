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
use crate::tasks::control::{HarnessKind, SessionKind, TaskProfile};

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
        if let Some(harness_provider) = HarnessKind::parse(provider) {
            wake_unbound_cascading_tasks(database, harness_provider, &now)?;
        }
        Ok(())
    })?;
    get(database, &id)
}

/// Clears `not_before` and wakes active tasks waiting on unbound cascading pending turns for
/// `provider` so newly added login capacity is used immediately.
fn wake_unbound_cascading_tasks(
    database: &SuplexDatabase,
    provider: HarnessKind,
    now_iso: &str,
) -> Result<()> {
    let mut statement = database.connection().prepare(
        "SELECT u.id, u.task_id, s.kind, s.profile_json, c.root_profile_json, c.worker_profile_json
         FROM suplex_task_turns u
         JOIN suplex_task_sessions s ON s.id = u.session_id
         JOIN suplex_task_controls c ON c.task_id = u.task_id
         JOIN suplex_tasks t ON t.id = u.task_id
         WHERE c.status = 'active'
           AND t.archived_at IS NULL
           AND s.is_current = 1
           AND s.lifecycle <> 'cancelled'
           AND s.stop_requested_at IS NULL
           AND s.native_session_id IS NULL
           AND u.status = 'pending_prompt'
           AND u.not_before IS NOT NULL",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, SessionKind>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, String>(5)?,
        ))
    })?;
    let mut turn_ids = Vec::new();
    let mut task_ids = std::collections::HashSet::new();
    for row in rows {
        let (turn_id, task_id, kind, session_profile, root_profile, worker_profile) = row?;
        let raw_profile = session_profile
            .as_deref()
            .unwrap_or(if kind == SessionKind::Root {
                root_profile.as_str()
            } else {
                worker_profile.as_str()
            });
        if let Ok(profile) = serde_json::from_str::<TaskProfile>(raw_profile)
            && profile.provider == provider
            && profile.is_cascading()
            && !profile.has_bound_account()
        {
            turn_ids.push(turn_id);
            task_ids.insert(task_id);
        }
    }
    drop(statement);
    for turn_id in turn_ids {
        database.connection().execute(
            "UPDATE suplex_task_turns SET not_before = NULL, updated_at = ?1 WHERE id = ?2 AND status = 'pending_prompt'",
            params![now_iso, turn_id],
        )?;
    }
    for task_id in task_ids {
        database.connection().execute(
            "UPDATE suplex_task_controls SET wake_at = ?1, updated_at = ?1 WHERE task_id = ?2 AND status = 'active'",
            params![now_iso, task_id],
        )?;
    }
    Ok(())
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

/// A session of an open, unarchived task runs on this login. Its native
/// transcripts live in the login's home, so removing the home would strand the
/// session. A finished, cancelled, or archived task releases the login.
fn bound_to_open_task(database: &SuplexDatabase, id: &str) -> rusqlite::Result<bool> {
    database.connection().query_row(
        "SELECT EXISTS(SELECT 1 FROM suplex_task_sessions s JOIN suplex_task_controls c ON c.task_id = s.task_id JOIN suplex_tasks t ON t.id = s.task_id WHERE json_extract(s.profile_json, '$.providerInstanceId') = ?1 AND s.lifecycle <> 'cancelled' AND t.archived_at IS NULL AND c.status NOT IN ('cancelled','delivered'))",
        [id],
        |row| row.get(0),
    )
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
        if bound_to_open_task(database, id)? {
            return Err(failure(
                "An open task uses this login. Cancel, deliver, or archive the task, then remove the login",
                409,
            ));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::database::OpenMode;

    #[test]
    fn a_login_bound_to_an_open_task_keeps_its_home_until_the_task_releases_it() {
        let dir =
            std::env::temp_dir().join(format!("suplex-instance-delete-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut database =
            SuplexDatabase::open(&dir.join("suplex.sqlite"), OpenMode::Migrate).unwrap();
        let time = now_millis_rfc3339();
        let connection = database.connection();
        connection.execute("INSERT INTO suplex_users (id, display_name, username, role, status, created_at, updated_at, identity_version) VALUES ('u', 'U', 'u', 'admin', 'active', ?1, ?1, 1)", [&time]).unwrap();
        connection.execute("INSERT INTO suplex_companies (id,name,status,created_at) VALUES ('c','C','active',?1)", [&time]).unwrap();
        connection.execute("INSERT INTO suplex_projects (id,company_id,name,repository_path,worktree_root,repository_identity,base_branch,setup_command,verification_command,root_profile_id,worker_profile_id,created_at,updated_at) VALUES ('p','c','P','/tmp/r','/tmp/w',NULL,'main','','','root','worker',?1,?1)", [&time]).unwrap();
        connection.execute("INSERT INTO suplex_tasks (id,company_id,project_id,title,description,configuration_json,idempotency_key,request_hash,creator_user_id,created_at,updated_at) VALUES ('t','c','p','T','','{}','k','h','u',?1,?1)", [&time]).unwrap();
        connection.execute("INSERT INTO suplex_task_controls (task_id,objective,delivery_target,delivery_intent_json,status,root_profile_json,worker_profile_json,workflow,advisor_profiles_json,workflow_state_json,status_changed_at,created_at,updated_at) VALUES ('t','T','local_worktree','{}','active','{}','{}','standard','{}','{}',?1,?1,?1)", [&time]).unwrap();
        let instance = create(&mut database, "u", "claude-code", "Second account").unwrap();
        let id = instance["id"].as_str().unwrap().to_owned();
        let home = PathBuf::from(instance["homeDirectory"].as_str().unwrap());
        assert!(home.is_dir());
        let profile = json!({"profileId":"worker","provider":"claude-code","model":"opus","reasoningLevel":"high","serviceTier":"default","providerInstanceId":id,"instanceHomeDirectory":home,"accountMode":"cascade","accountBound":true});
        database.connection().execute("INSERT INTO suplex_task_sessions (id,task_id,kind,generation,is_current,lifecycle,profile_json,created_at,updated_at) VALUES ('s','t','worker',1,1,'live',?1,?2,?2)", params![profile.to_string(), time]).unwrap();

        let refused = delete(&mut database, "u", &id).unwrap_err();
        assert!(
            refused.to_string().contains("An open task uses this login"),
            "{refused}"
        );
        assert!(home.is_dir());
        assert!(get(&database, &id).is_ok());

        // Waiting for a person still needs the login.
        database.connection().execute("UPDATE suplex_task_controls SET status = 'waiting_human', human_question = 'Continue?', human_question_id = 'q' WHERE task_id = 't'", []).unwrap();
        assert!(delete(&mut database, "u", &id).is_err());

        // A cancelled task releases it.
        database.connection().execute("UPDATE suplex_task_controls SET status = 'cancelled', human_question = NULL, human_question_id = NULL WHERE task_id = 't'", []).unwrap();
        delete(&mut database, "u", &id).unwrap();
        assert!(!home.exists());
        assert!(get(&database, &id).is_err());
        drop(database);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
