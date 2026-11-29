//! Hosted account rows. One function per SQL statement. Timestamps are
//! RFC 3339 UTC strings, so text comparison orders them.

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use super::attribution::{Attribution, FIELDS};
use crate::accounts::wire::{AuthProvider, HostedAccount, LoginClient};

const SCHEMA: &str = include_str!("schema.sql");

/// Creates the account tables and upgrades the tables an older database has.
pub fn apply_schema(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(SCHEMA)?;
    // Ad hoc upgrades, no migration runner. A new table needs none: SCHEMA
    // creates it. A new column needs an `add_column` line.
    add_column(
        db,
        "account_attempts",
        "client",
        "TEXT NOT NULL DEFAULT 'desktop'",
    )?;
    add_column(db, "account_attempts", "attribution", "TEXT")?;
    allow_email_source(db)
}

/// Adds `column` to `table` when an older database does not have it.
fn add_column(
    db: &Connection,
    table: &str,
    column: &str,
    definition: &str,
) -> rusqlite::Result<()> {
    let exists = db
        .prepare("SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2")?
        .exists(params![table, column])?;
    if !exists {
        db.execute_batch(&format!(
            "ALTER TABLE {table} ADD COLUMN {column} {definition}"
        ))?;
    }
    Ok(())
}

/// SQLite cannot change a CHECK constraint, so a table without the `email`
/// source is rebuilt from SCHEMA. Every row keeps its id.
fn allow_email_source(db: &Connection) -> rusqlite::Result<()> {
    let definition: String = db.query_row(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'account_email_updates'",
        [],
        |row| row.get(0),
    )?;
    if definition.contains("'email'") {
        return Ok(());
    }
    let transaction = db.unchecked_transaction()?;
    transaction.execute_batch(
        "ALTER TABLE account_email_updates RENAME TO account_email_updates_old;
         DROP INDEX account_email_updates_account;",
    )?;
    transaction.execute_batch(SCHEMA)?;
    transaction.execute_batch(
        "INSERT INTO account_email_updates (id, account_id, subscribed, source, wording, created_at)
           SELECT id, account_id, subscribed, source, wording, created_at FROM account_email_updates_old;
         DROP TABLE account_email_updates_old;",
    )?;
    transaction.commit()
}

pub struct Attempt {
    pub challenge: String,
    pub installation_id: String,
    pub account_id: Option<String>,
    pub client: LoginClient,
    /// Checked again when read.
    pub attribution: Attribution,
}

pub fn insert_attempt(
    db: &Connection,
    id: &str,
    challenge: &str,
    installation_id: &str,
    client: LoginClient,
    now: &str,
    expires_at: &str,
) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO account_attempts (id, challenge, installation_id, client, created_at, expires_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![id, challenge, installation_id, client, now, expires_at],
    )?;
    Ok(())
}

/// An attempt that has not expired.
pub fn find_attempt(db: &Connection, id: &str, now: &str) -> rusqlite::Result<Option<Attempt>> {
    db.query_row(
        "SELECT challenge, installation_id, account_id, client, attribution FROM account_attempts WHERE id = ?1 AND expires_at > ?2",
        params![id, now],
        |row| {
            Ok(Attempt {
                challenge: row.get(0)?,
                installation_id: row.get(1)?,
                account_id: row.get(2)?,
                client: row.get(3)?,
                attribution: row
                    .get::<_, Option<String>>(4)?
                    .map(|raw| Attribution::decode(&raw))
                    .unwrap_or_default(),
            })
        },
    )
    .optional()
}

/// Replaces the attribution of an attempt that has not completed.
pub fn set_attempt_attribution(
    db: &Connection,
    id: &str,
    attribution: &Attribution,
    now: &str,
) -> rusqlite::Result<()> {
    db.execute(
        "UPDATE account_attempts SET attribution = ?2 WHERE id = ?1 AND account_id IS NULL AND expires_at > ?3",
        params![id, attribution.encode(), now],
    )?;
    Ok(())
}

/// Starts an OAuth round trip. A later start replaces the earlier state.
pub fn set_attempt_provider(
    db: &Connection,
    id: &str,
    provider: AuthProvider,
    state: &str,
    now: &str,
) -> rusqlite::Result<bool> {
    let changed = db.execute(
        "UPDATE account_attempts SET provider = ?2, provider_state = ?3 WHERE id = ?1 AND account_id IS NULL AND expires_at > ?4",
        params![id, provider, state, now],
    )?;
    Ok(changed == 1)
}

/// Consumes an OAuth state once, whatever the provider answers next.
pub fn find_attempt_by_state(
    db: &Connection,
    provider: AuthProvider,
    state: &str,
    now: &str,
) -> rusqlite::Result<Option<String>> {
    db.query_row(
        "UPDATE account_attempts SET provider_state = NULL WHERE provider_state = ?1 AND provider = ?2 AND account_id IS NULL AND expires_at > ?3 RETURNING id",
        params![state, provider, now],
        |row| row.get(0),
    )
    .optional()
}

pub fn complete_attempt(
    db: &Connection,
    id: &str,
    account_id: &str,
    provider: AuthProvider,
    now: &str,
) -> rusqlite::Result<bool> {
    let changed = db.execute(
        "UPDATE account_attempts SET account_id = ?2, provider = ?3, provider_state = NULL WHERE id = ?1 AND account_id IS NULL AND expires_at > ?4",
        params![id, account_id, provider, now],
    )?;
    Ok(changed == 1)
}

/// Removes a completed attempt and returns its account and installation.
pub fn delete_attempt(db: &Connection, id: &str) -> rusqlite::Result<Option<(String, String)>> {
    db.query_row(
        "DELETE FROM account_attempts WHERE id = ?1 AND account_id IS NOT NULL RETURNING account_id, installation_id",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
}

/// Deletes attempts, their magic links, and signup markers that expired
/// before `cutoff`.
pub fn sweep(db: &Connection, cutoff: &str) -> rusqlite::Result<usize> {
    db.execute(
        "DELETE FROM account_signup_conversions WHERE expires_at <= ?1",
        [cutoff],
    )?;
    db.execute(
        "DELETE FROM account_attempts WHERE expires_at <= ?1",
        [cutoff],
    )
}

fn account(row: &rusqlite::Row<'_>) -> rusqlite::Result<HostedAccount> {
    Ok(HostedAccount {
        id: row.get(0)?,
        email: row.get(1)?,
        name: row.get(2)?,
    })
}

/// Inserts `id` or reuses the account with this email. `true` when inserted.
pub fn upsert_account(
    db: &Connection,
    id: &str,
    email: &str,
    name: Option<&str>,
    now: &str,
) -> rusqlite::Result<(HostedAccount, bool)> {
    let account = db.query_row(
        "INSERT INTO accounts (id, email, name, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?4) ON CONFLICT(email) DO UPDATE SET name = COALESCE(excluded.name, accounts.name), updated_at = excluded.updated_at RETURNING id, email, name",
        params![id, email, name, now],
        account,
    )?;
    let created = account.id == id;
    Ok((account, created))
}

pub fn find_account(db: &Connection, id: &str) -> rusqlite::Result<HostedAccount> {
    db.query_row(
        "SELECT id, email, name FROM accounts WHERE id = ?1",
        [id],
        account,
    )
}

/// Keeps the attribution of a new account. An account keeps its first row.
pub fn insert_account_attribution(
    db: &Connection,
    account_id: &str,
    attribution: &Attribution,
    now: &str,
) -> rusqlite::Result<()> {
    let values: Vec<Option<&str>> = FIELDS.iter().map(|key| attribution.get(key)).collect();
    db.execute(
        &format!(
            "INSERT INTO account_attribution (account_id, created_at, {}) VALUES (?1, ?2, {}) ON CONFLICT(account_id) DO NOTHING",
            FIELDS.join(", "),
            (3..FIELDS.len() + 3).map(|index| format!("?{index}")).collect::<Vec<_>>().join(", ")
        ),
        rusqlite::params_from_iter(
            [Some(account_id), Some(now)].into_iter().chain(values),
        ),
    )?;
    Ok(())
}

/// The attribution kept for an account, with every value checked again.
/// `None` when the signup brought none.
pub fn find_account_attribution(
    db: &Connection,
    account_id: &str,
) -> rusqlite::Result<Option<Attribution>> {
    db.query_row(
        &format!(
            "SELECT {} FROM account_attribution WHERE account_id = ?1",
            FIELDS.join(", ")
        ),
        [account_id],
        |row| {
            let mut pairs = Vec::new();
            for (index, key) in FIELDS.into_iter().enumerate() {
                if let Some(value) = row.get::<_, Option<String>>(index)? {
                    pairs.push((key, value));
                }
            }
            Ok(Attribution::from_pairs(pairs))
        },
    )
    .optional()
}

/// Keeps the signup marker of a new account until a done page consumes it.
pub fn insert_signup_conversion(
    db: &Connection,
    marker_hash: &str,
    account_id: &str,
    provider: AuthProvider,
    now: &str,
    expires_at: &str,
) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO account_signup_conversions (marker_hash, account_id, provider, created_at, expires_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![marker_hash, account_id, provider, now, expires_at],
    )?;
    Ok(())
}

/// Consumes an unexpired signup marker once and returns its account and
/// provider. One statement, so two concurrent requests cannot both read it.
pub fn consume_signup_conversion(
    db: &Connection,
    marker_hash: &str,
    now: &str,
) -> rusqlite::Result<Option<(String, AuthProvider)>> {
    db.query_row(
        "UPDATE account_signup_conversions SET consumed_at = ?2 WHERE marker_hash = ?1 AND consumed_at IS NULL AND expires_at > ?2 RETURNING account_id, provider",
        params![marker_hash, now],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
}

pub fn insert_magic_link(
    db: &Connection,
    token_hash: &str,
    attempt_id: &str,
    email: &str,
    now: &str,
    expires_at: &str,
) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO account_magic_links (token_hash, attempt_id, email, created_at, expires_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![token_hash, attempt_id, email, now, expires_at],
    )?;
    Ok(())
}

pub fn count_magic_links(db: &Connection, email: &str, since: &str) -> rusqlite::Result<i64> {
    db.query_row(
        "SELECT COUNT(*) FROM account_magic_links WHERE email = ?1 AND created_at > ?2",
        params![email, since],
        |row| row.get(0),
    )
}

/// Marks an unexpired link used once and returns its attempt and email.
pub fn consume_magic_link(
    db: &Connection,
    token_hash: &str,
    now: &str,
) -> rusqlite::Result<Option<(String, String)>> {
    db.query_row(
        "UPDATE account_magic_links SET used_at = ?2 WHERE token_hash = ?1 AND used_at IS NULL AND expires_at > ?2 RETURNING attempt_id, email",
        params![token_hash, now],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
}

pub fn delete_magic_link(db: &Connection, token_hash: &str) -> rusqlite::Result<()> {
    db.execute(
        "DELETE FROM account_magic_links WHERE token_hash = ?1",
        [token_hash],
    )?;
    Ok(())
}

pub fn insert_token(
    db: &Connection,
    token_hash: &str,
    account_id: &str,
    installation_id: &str,
    now: &str,
) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO account_tokens (token_hash, account_id, installation_id, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![token_hash, account_id, installation_id, now],
    )?;
    Ok(())
}

pub fn delete_token(db: &Connection, token_hash: &str) -> rusqlite::Result<()> {
    db.execute(
        "DELETE FROM account_tokens WHERE token_hash = ?1",
        [token_hash],
    )?;
    Ok(())
}

/// Queues one PostHog event under `key` once: a second call with the same key
/// queues nothing, and the event ID is derived from the key.
pub fn enqueue_posthog_once(
    db: &Connection,
    key: &str,
    event_name: &str,
    distinct_id: &str,
    timestamp: &str,
    properties: &Value,
) -> rusqlite::Result<()> {
    db.execute(
        "INSERT OR IGNORE INTO billing_telemetry_events (source_event_id, event_name, distinct_id, company_id, insert_id, timestamp, properties_json) VALUES (?1, ?2, ?3, '', ?4, ?5, ?6)",
        params![
            format!("hosted:{key}"),
            event_name,
            distinct_id,
            suplex_exception::event_uuid(&format!("hosted:{key}")),
            timestamp,
            properties.to_string()
        ],
    )?;
    Ok(())
}

/// Queues one PostHog event for the hosted telemetry outbox.
// Account and site events share billing_telemetry_events with
// company_id = ''; give them their own outbox if the billing columns diverge.
pub fn enqueue_posthog(
    db: &Connection,
    event_name: &str,
    distinct_id: &str,
    timestamp: &str,
    properties: &Value,
) -> rusqlite::Result<()> {
    let insert_id = uuid::Uuid::new_v4().to_string();
    db.execute(
        "INSERT INTO billing_telemetry_events (source_event_id, event_name, distinct_id, company_id, insert_id, timestamp, properties_json) VALUES (?1, ?2, ?3, '', ?4, ?5, ?6)",
        params![
            format!("hosted:{insert_id}"),
            event_name,
            distinct_id,
            insert_id,
            timestamp,
            properties.to_string()
        ],
    )?;
    Ok(())
}
