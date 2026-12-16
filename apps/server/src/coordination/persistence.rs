//! Row decoding and shared task persistence writes.
use crate::{
    coordination::CoordinationError,
    platform::database::{DatabaseResult, SuplexDatabase},
    shared::hash::sha256_hex,
    tasks::control::*,
};
use chrono::{DateTime, Utc};
use rusqlite::types::{ToSqlOutput, Type, Value as SqlValue, ValueRef};
use rusqlite::{OptionalExtension, Row, RowIndex, ToSql, params};
use serde_json::{Value, json};
use std::io::{self, Read};
use std::sync::Mutex;

/// Minimum UTF-8 byte length before a turn text column is zstd-compressed.
pub const TURN_TEXT_COMPRESSION_THRESHOLD: usize = 4096;
/// Standard zstd frame magic bytes (`0xFD2FB528` little-endian).
pub const ZSTD_FRAME_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
const ZSTD_COMPRESSION_LEVEL: i32 = 3;
const MAX_TURN_TEXT_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;

/// Compress a turn text payload when it meets the threshold and zstd shrinks it.
pub fn compress_turn_text(text: &str) -> Option<Vec<u8>> {
    if text.len() < TURN_TEXT_COMPRESSION_THRESHOLD {
        return None;
    }
    let compressed = zstd::stream::encode_all(text.as_bytes(), ZSTD_COMPRESSION_LEVEL).ok()?;
    (compressed.len() < text.len()).then_some(compressed)
}

/// Bind a turn text column (`prompt_text` or `terminal_observation`) as a zstd
/// `BLOB` when compression shrinks it, or as plain UTF-8 `TEXT` otherwise.
#[derive(Clone, Copy, Debug)]
pub struct EncodedTurnText<'a>(pub &'a str);

impl ToSql for EncodedTurnText<'_> {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        if let Some(compressed) = compress_turn_text(self.0) {
            Ok(ToSqlOutput::Owned(SqlValue::Blob(compressed)))
        } else {
            Ok(ToSqlOutput::Borrowed(ValueRef::Text(self.0.as_bytes())))
        }
    }
}

/// Decompress a zstd-encoded turn text `BLOB` with a safety size ceiling.
pub fn decode_turn_blob(bytes: &[u8]) -> io::Result<String> {
    if !bytes.starts_with(&ZSTD_FRAME_MAGIC) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Turn text blob is missing zstd frame magic",
        ));
    }
    let mut decoder = zstd::stream::read::Decoder::new(bytes)?;
    let mut decoded = Vec::new();
    let limit = (MAX_TURN_TEXT_DECOMPRESSED_BYTES + 1) as u64;
    decoder.by_ref().take(limit).read_to_end(&mut decoded)?;
    if decoded.len() > MAX_TURN_TEXT_DECOMPRESSED_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Decompressed turn text exceeds maximum size",
        ));
    }
    String::from_utf8(decoded).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn decode_turn_value(value: ValueRef<'_>) -> rusqlite::Result<String> {
    match value {
        ValueRef::Text(bytes) => std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(0, Type::Text, Box::new(error))
            }),
        ValueRef::Blob(bytes) => decode_turn_blob(bytes).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(0, Type::Blob, Box::new(error))
        }),
        other @ ValueRef::Null | other @ ValueRef::Integer(_) | other @ ValueRef::Real(_) => Err(
            rusqlite::Error::InvalidColumnType(0, String::new(), other.data_type()),
        ),
    }
}

/// Read a required turn text column that may be stored as plain `TEXT` or zstd `BLOB`.
pub fn decode_turn_text<I: RowIndex>(row: &Row<'_>, index: I) -> rusqlite::Result<String> {
    decode_turn_value(row.get_ref(index)?)
}

/// Read a nullable turn text column that may be `NULL`, plain `TEXT`, or zstd `BLOB`.
pub fn decode_opt_turn_text<I: RowIndex>(
    row: &Row<'_>,
    index: I,
) -> rusqlite::Result<Option<String>> {
    match row.get_ref(index)? {
        ValueRef::Null => Ok(None),
        other @ ValueRef::Integer(_)
        | other @ ValueRef::Real(_)
        | other @ ValueRef::Text(_)
        | other @ ValueRef::Blob(_) => decode_turn_value(other).map(Some),
    }
}
/// Persisted Root inputs. The controller adds live Git and native observations.
pub struct RootObservationRows {
    pub company_id: String,
    pub control: TaskControlRow,
    pub context: Value,
    pub dependencies: Vec<DependencyRow>,
    pub root: Option<SessionRow>,
    pub worker: Option<SessionRow>,
    pub workers: Vec<SessionRow>,
    pub sessions: Vec<SessionRow>,
    pub turns: Vec<TurnRow>,
}

impl RootObservationRows {
    /// TypeScript `session.profile ?? control.<role>Profile`: an Advisor
    /// without its own snapshot uses the Coordinator profile.
    pub fn profile_of<'a>(&'a self, session: &'a SessionRow) -> &'a TaskProfile {
        session.profile.as_ref().unwrap_or_else(|| {
            if session.kind == SessionKind::Root {
                &self.control.root_profile
            } else if let Some(role) = session.advisor_role {
                self.control
                    .advisor_profiles
                    .get(&role)
                    .unwrap_or(&self.control.root_profile)
            } else {
                &self.control.worker_profile
            }
        })
    }

    pub fn session(&self, id: &str) -> Option<&SessionRow> {
        self.sessions.iter().find(|session| session.id == id)
    }
}

pub struct TaskArtifact {
    pub kind: String,
    pub filename: String,
    pub mime_type: String,
    pub company_id: String,
    pub storage_path: String,
    pub sha256: String,
}

pub fn task_artifact(
    database: &SuplexDatabase,
    task_id: &str,
    artifact_id: &str,
) -> DatabaseResult<Option<TaskArtifact>> {
    Ok(database
        .connection()
        .query_row(
            "SELECT a.kind, a.filename, a.mime_type, a.company_id, a.storage_path, a.sha256 FROM suplex_artifacts a JOIN suplex_tasks t ON t.id = a.task_id AND t.company_id = a.company_id WHERE t.id = ?1 AND a.id = ?2",
            params![task_id, artifact_id],
            |row| Ok(TaskArtifact {
                kind: row.get(0)?,
                filename: row.get(1)?,
                mime_type: row.get(2)?,
                company_id: row.get(3)?,
                storage_path: row.get(4)?,
                sha256: row.get(5)?,
            }),
        )
        .optional()?)
}

/// A JSON text column parsed into its type; SQL NULL parses as JSON `null`.
fn json_column<T: serde::de::DeserializeOwned>(row: &Row<'_>, column: &str) -> rusqlite::Result<T> {
    let raw: Option<String> = row.get(column)?;
    serde_json::from_str(raw.as_deref().unwrap_or("null")).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            row.as_ref().column_index(column).unwrap_or_default(),
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

/// TypeScript `control(row)`: one `suplex_task_controls` row by column name.
fn control_row(row: &Row<'_>) -> rusqlite::Result<TaskControlRow> {
    Ok(TaskControlRow {
        task_id: row.get("task_id")?,
        objective: row.get("objective")?,
        delivery_target: row.get("delivery_target")?,
        delivery_intent: json_column(row, "delivery_intent_json")?,
        status: row.get("status")?,
        wake_at: row.get("wake_at")?,
        human_question: row.get("human_question")?,
        human_question_options: json_column::<Option<Value>>(row, "human_question_options_json")?
            .unwrap_or_else(|| json!([])),
        human_question_id: row.get("human_question_id")?,
        recovery_turn_id: row.get("recovery_turn_id")?,
        limit_pause: json_column(row, "limit_pause_json")?,
        worktree: json_column(row, "worktree_json")?,
        pull_request: json_column(row, "pull_request_json")?,
        root_session_id: row.get("root_session_id")?,
        worker_session_id: row.get("worker_session_id")?,
        shell_pane_id: row.get("shell_pane_id")?,
        root_profile: json_column(row, "root_profile_json")?,
        worker_profile: json_column(row, "worker_profile_json")?,
        workflow: row.get("workflow")?,
        advisor_profiles: json_column(row, "advisor_profiles_json")?,
        workflow_state: json_column(row, "workflow_state_json")?,
    })
}

/// The durable control of one task, when the task exists.
pub fn task_control(
    database: &SuplexDatabase,
    task_id: &str,
) -> DatabaseResult<Option<TaskControlRow>> {
    Ok(database
        .connection()
        .query_row(
            "SELECT * FROM suplex_task_controls WHERE task_id = ?1",
            [task_id],
            control_row,
        )
        .optional()?)
}

fn typed_rows<T>(
    database: &SuplexDatabase,
    sql: &str,
    task_id: &str,
    decode: fn(&Row<'_>) -> rusqlite::Result<T>,
) -> DatabaseResult<Vec<T>> {
    let mut statement = database.connection().prepare(sql)?;
    let rows = statement
        .query_map([task_id], decode)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub fn root_observation_rows(
    database: &SuplexDatabase,
    task_id: &str,
) -> DatabaseResult<RootObservationRows> {
    let control = task_control(database, task_id)?.ok_or("task_control_missing")?;
    let (company_id, context_raw) = database
        .connection()
        .query_row(
            r#"SELECT company_id, json_object(
                'configuration',json(configuration_json),
                'images',json(COALESCE((
                    SELECT json_group_array(json_object('artifactId',id,'filename',filename))
                    FROM (SELECT id,filename FROM suplex_artifacts
                          WHERE task_id = t.id AND kind IN ('task-image','delivery-image')
                          ORDER BY created_at,id)
                ),'[]')),
                'issueContext',json(issue_context_json))
                FROM suplex_tasks t WHERE id = ?1"#,
            [task_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?
        .ok_or("task_context_missing")?;
    let context: Value = serde_json::from_str(&context_raw)?;
    let dependencies = typed_rows(
        database,
        "SELECT t.id, t.title, COALESCE(c.status,'backlog') AS status
            FROM suplex_task_dependencies d JOIN suplex_tasks t ON t.id = d.depends_on_task_id
            LEFT JOIN suplex_task_controls c ON c.task_id = t.id
            WHERE d.task_id = ?1 ORDER BY t.id",
        task_id,
        |row| {
            Ok(DependencyRow {
                id: row.get("id")?,
                title: row.get("title")?,
                status: row.get("status")?,
            })
        },
    )?;
    let sessions = typed_rows(
        database,
        "SELECT * FROM suplex_task_sessions WHERE task_id = ?1 ORDER BY created_at,id",
        task_id,
        session,
    )?;
    let turns = typed_rows(
        database,
        "SELECT * FROM suplex_task_turns WHERE task_id = ?1 ORDER BY created_at,id",
        task_id,
        turn,
    )?;
    let root = sessions
        .iter()
        .find(|session| session.kind == SessionKind::Root && session.current)
        .cloned();
    let mut workers = sessions
        .iter()
        .filter(|session| session.kind == SessionKind::Worker && session.current)
        .cloned()
        .collect::<Vec<_>>();
    workers.sort_by_key(|session| match session.delegate_slot.as_deref() {
        Some("planner_a") => 0,
        Some("planner_b") => 1,
        _ => 2,
    });
    let pointed = control.worker_session_id.as_deref();
    let worker = workers
        .iter()
        .find(|session| Some(session.id.as_str()) == pointed)
        .or_else(|| workers.first())
        .cloned();
    Ok(RootObservationRows {
        company_id,
        control,
        context,
        dependencies,
        root,
        worker,
        workers,
        sessions,
        turns,
    })
}

pub(crate) fn new_turn_id(now: DateTime<Utc>) -> DatabaseResult<String> {
    const BASE62: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    static COUNTER: Mutex<(i64, u64)> = Mutex::new((0, 0));
    let millis = now.timestamp_millis();
    let counter = {
        let mut state = COUNTER
            .lock()
            .map_err(|_| CoordinationError::refused("turn ID counter poisoned"))?;
        if state.0 != millis {
            *state = (millis, 0);
        }
        state.1 += 1;
        state.1
    };
    let value = (millis as u128) * 0x1000 + u128::from(counter);
    let mut id = String::from("msg_");
    for index in 0..6 {
        let byte = ((value >> (40 - 8 * index)) & 0xff) as u8;
        id.push_str(&format!("{byte:02x}"));
    }
    let mut random = [0u8; 14];
    getrandom::fill(&mut random)?;
    for byte in random {
        id.push(BASE62[usize::from(byte % 62)] as char);
    }
    Ok(id)
}

/// TypeScript `session(row)`: one `suplex_task_sessions` row by column name.
pub(crate) fn session(row: &Row<'_>) -> rusqlite::Result<SessionRow> {
    let replaces: Option<String> = row.get("replaces_session_id")?;
    Ok(SessionRow {
        profile: json_column(row, "profile_json")?,
        replacement: replaces
            .map(|session_id| -> rusqlite::Result<_> {
                Ok(SessionReplacement {
                    session_id,
                    reason: row.get("replacement_reason")?,
                    handoff: row.get("replacement_handoff")?,
                })
            })
            .transpose()?,
        id: row.get("id")?,
        task_id: row.get("task_id")?,
        kind: row.get("kind")?,
        generation: row.get("generation")?,
        current: row.get("is_current")?,
        pane_id: row.get("pane_id")?,
        native_session_id: row.get("native_session_id")?,
        lifecycle: row.get("lifecycle")?,
        assignment_hash: row.get("assignment_hash")?,
        launch_owner: row.get("launch_owner")?,
        launch_owner_pid: row.get("launch_owner_pid")?,
        launch_owner_start_time: row.get("launch_owner_start_time")?,
        stop_requested_at: row.get("stop_requested_at")?,
        stopped_at: row.get("stopped_at")?,
        advisor_role: row.get("advisor_role")?,
        delegate_slot: row.get("delegate_slot")?,
        workflow_input: json_column(row, "workflow_input_json")?,
    })
}

/// TypeScript `turn(row)`: one `suplex_task_turns` row by column name.
pub(crate) fn turn(row: &Row<'_>) -> rusqlite::Result<TurnRow> {
    Ok(TurnRow {
        id: row.get("id")?,
        task_id: row.get("task_id")?,
        session_id: row.get("session_id")?,
        generation: row.get("generation")?,
        assignment_hash: row.get("assignment_hash")?,
        prompt_hash: row.get("prompt_hash")?,
        prompt_text: decode_turn_text(row, "prompt_text")?,
        status: row.get("status")?,
        prompted_at: row.get("prompted_at")?,
        completed_at: row.get("completed_at")?,
        result_receipt_id: row.get("result_receipt_id")?,
        terminal_observation: decode_opt_turn_text(row, "terminal_observation")?,
        native_turn_id: row.get("native_turn_id")?,
        dispatch_attempt: json_column(row, "dispatch_attempt_json")?,
        workflow_input: json_column(row, "workflow_input_json")?,
    })
}

/// One `pending_prompt` turn to insert for a session.
pub struct NewTurn<'a> {
    pub id: &'a str,
    pub task_id: &'a str,
    pub session_id: &'a str,
    pub generation: i64,
    pub assignment_hash: Option<&'a str>,
    pub prompt: &'a str,
    pub workflow_input: Option<&'a str>,
}

pub fn insert_pending_turn(
    database: &SuplexDatabase,
    turn: &NewTurn<'_>,
    time: &str,
) -> DatabaseResult<()> {
    let NewTurn {
        id,
        task_id,
        session_id,
        generation,
        assignment_hash,
        prompt,
        workflow_input,
    } = *turn;
    database.connection().execute(
        "INSERT INTO suplex_task_turns (id,task_id,session_id,generation,assignment_hash,prompt_hash,prompt_text,status,workflow_input_json,created_at,updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,'pending_prompt',?8,?9,?9)",
        params![id, task_id, session_id, generation, assignment_hash, sha256_hex(prompt.as_bytes()), EncodedTurnText(prompt), workflow_input, time],
    )?;
    Ok(())
}

/// Records the person who wrote a Coordinator prompt: an answer or a note.
pub fn set_turn_author(
    database: &SuplexDatabase,
    turn_id: &str,
    user_id: &str,
) -> DatabaseResult<()> {
    database.connection().execute(
        "UPDATE suplex_task_turns SET author_user_id = ?2 WHERE id = ?1",
        params![turn_id, user_id],
    )?;
    Ok(())
}

pub fn cancel_open_turns(
    database: &SuplexDatabase,
    task_id: &str,
    session_id: Option<&str>,
    time: &str,
) -> DatabaseResult<()> {
    database.connection().execute(
        "UPDATE suplex_task_turns SET status = 'cancelled', updated_at = ?1 WHERE task_id = ?2 AND (?3 IS NULL OR session_id = ?3) AND status IN ('pending_prompt','prompted','unknown')",
        params![time, task_id, session_id],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::database::OpenMode;

    #[test]
    fn turn_text_compression_threshold_hash_legacy_compat_and_cli_inspect() {
        let dir = std::env::temp_dir().join(format!("suplex-turn-zstd-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("suplex.sqlite");
        let mut database = SuplexDatabase::open(&path, OpenMode::Migrate).unwrap();
        let now = "2026-06-01T00:00:00.000Z";
        let conn = database.connection();
        conn.execute(
            "INSERT INTO suplex_users (id, display_name, username, role, status, created_at, updated_at, identity_version) VALUES ('u1', 'User', 'u1', 'admin', 'active', ?1, ?1, 1)",
            [now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO suplex_companies (id, name, status, created_at) VALUES ('c1', 'Co', 'active', ?1)",
            [now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO suplex_projects (id, company_id, name, repository_path, worktree_root, base_branch, setup_command, verification_command, root_profile_id, worker_profile_id, created_at, updated_at) VALUES ('p1', 'c1', 'Proj', '/tmp/r', '/tmp/w', 'main', '', '', 'rp', 'wp', ?1, ?1)",
            [now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO suplex_tasks (id, company_id, project_id, title, description, configuration_json, idempotency_key, request_hash, creator_user_id, created_at, updated_at) VALUES ('t1', 'c1', 'p1', 'Compression test', '', '{}', 'k1', 'h1', 'u1', ?1, ?1)",
            [now],
        )
        .unwrap();
        let profile_json = json!({"profileId":"rp","provider":"codex","model":"gpt-6-sol","reasoningLevel":"medium","serviceTier":"default"}).to_string();
        let intent_json = json!({"repository":"owner/repo","headBranch":"main","baseBranch":"main","baselineSha":"head","pullRequestNumber":null}).to_string();
        conn.execute(
            "INSERT INTO suplex_task_controls (task_id, objective, delivery_target, delivery_intent_json, status, root_profile_json, worker_profile_json, created_at, updated_at) VALUES ('t1', 'Obj', 'local_worktree', ?1, 'active', ?2, ?2, ?3, ?3)",
            params![intent_json, profile_json, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO suplex_task_sessions (id, task_id, kind, generation, is_current, lifecycle, created_at, updated_at) VALUES ('s1', 't1', 'root', 1, 1, 'live', ?1, ?1)",
            [now],
        )
        .unwrap();

        let small_prompt = "Short prompt under 4 KiB";
        let large_prompt = "Large repetitive prompt payload for zstd compression.\n".repeat(200);
        assert!(large_prompt.len() >= TURN_TEXT_COMPRESSION_THRESHOLD);
        let large_obs = serde_json::json!({
            "state": "completed",
            "text": "Detailed terminal observation output line.\n".repeat(250),
        })
        .to_string();
        assert!(large_obs.len() >= TURN_TEXT_COMPRESSION_THRESHOLD);

        insert_pending_turn(
            &database,
            &NewTurn {
                id: "turn_small",
                task_id: "t1",
                session_id: "s1",
                generation: 1,
                assignment_hash: None,
                prompt: small_prompt,
                workflow_input: None,
            },
            now,
        )
        .unwrap();
        insert_pending_turn(
            &database,
            &NewTurn {
                id: "turn_large",
                task_id: "t1",
                session_id: "s1",
                generation: 1,
                assignment_hash: None,
                prompt: &large_prompt,
                workflow_input: None,
            },
            now,
        )
        .unwrap();
        crate::coordination::root_session_store::complete_root_turn(
            &mut database,
            "turn_large",
            &large_obs,
            None,
            Utc::now(),
        )
        .unwrap();

        // Insert a legacy uncompressed large TEXT row directly to verify coexistence.
        let legacy_prompt = "Legacy uncompressed prompt row.\n".repeat(200);
        let legacy_obs = "Legacy uncompressed observation row.\n".repeat(200);
        database
            .connection()
            .execute(
                "INSERT INTO suplex_task_turns (id, task_id, session_id, generation, prompt_hash, prompt_text, status, terminal_observation, created_at, updated_at) VALUES ('turn_legacy', 't1', 's1', 1, ?1, ?2, 'completed', ?3, ?4, ?4)",
                params![
                    sha256_hex(legacy_prompt.as_bytes()),
                    &legacy_prompt,
                    &legacy_obs,
                    now
                ],
            )
            .unwrap();

        // Storage types: small stays text, large compresses to blob, legacy stays text.
        let type_of = |turn_id: &str, col: &str| -> String {
            database
                .connection()
                .query_row(
                    &format!("SELECT typeof({col}) FROM suplex_task_turns WHERE id = ?1"),
                    [turn_id],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert_eq!(type_of("turn_small", "prompt_text"), "text");
        assert_eq!(type_of("turn_large", "prompt_text"), "blob");
        assert_eq!(type_of("turn_large", "terminal_observation"), "blob");
        assert_eq!(type_of("turn_legacy", "prompt_text"), "text");
        assert_eq!(type_of("turn_legacy", "terminal_observation"), "text");

        // Compressed blob is strictly smaller than raw UTF-8 and starts with zstd magic.
        let blob: Vec<u8> = database
            .connection()
            .query_row(
                "SELECT prompt_text FROM suplex_task_turns WHERE id = 'turn_large'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(blob.starts_with(&ZSTD_FRAME_MAGIC));
        assert!(blob.len() < large_prompt.len());

        // Decoded rows match original plaintext and uncompressed prompt_hash.
        let rows = root_observation_rows(&database, "t1").unwrap();
        let by_id = |id: &str| rows.turns.iter().find(|t| t.id == id).unwrap();
        assert_eq!(by_id("turn_small").prompt_text, small_prompt);
        assert_eq!(
            by_id("turn_small").prompt_hash,
            sha256_hex(small_prompt.as_bytes())
        );
        assert_eq!(by_id("turn_large").prompt_text, large_prompt);
        assert_eq!(
            by_id("turn_large").prompt_hash,
            sha256_hex(large_prompt.as_bytes())
        );
        assert_eq!(
            by_id("turn_large").terminal_observation.as_deref(),
            Some(large_obs.as_str())
        );
        assert_eq!(by_id("turn_legacy").prompt_text, legacy_prompt);
        assert_eq!(
            by_id("turn_legacy").terminal_observation.as_deref(),
            Some(legacy_obs.as_str())
        );

        // `suplex task` CLI inspector decodes compressed BLOBs into JSON strings.
        let inspected = crate::cli::inspect_task(&database, "t1", true).unwrap();
        let cli_turns = inspected["turns"].as_array().unwrap();
        let cli_large = cli_turns.iter().find(|t| t["id"] == "turn_large").unwrap();
        assert_eq!(cli_large["prompt_text"], large_prompt);
        assert_eq!(cli_large["terminal_observation"], large_obs);
        let cli_legacy = cli_turns.iter().find(|t| t["id"] == "turn_legacy").unwrap();
        assert_eq!(cli_legacy["prompt_text"], legacy_prompt);
        assert_eq!(cli_legacy["terminal_observation"], legacy_obs);

        // Non-zstd blob is rejected by decode_turn_blob.
        assert!(decode_turn_blob(b"not-a-zstd-frame").is_err());

        drop(database);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
