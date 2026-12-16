//! TypeScript `coordination/advisor-evidence.ts`: pins the Worker evidence,
//! task configuration, and task images an Advisor reviews.

use crate::shared::hash::sha256_hex;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    path::{Component, Path, PathBuf},
};

use serde_json::{Value, json};

use crate::integrations::github_delivery::Observation;
use crate::platform::{artifacts, database::SuplexDatabase};
use crate::tasks::control::{SessionRow, TurnRow, TurnStatus};

use super::{
    root_session_store::{self, RootObservationRows},
    workflow_evidence::{self, EvidenceAttachment, WrittenEvidence},
    workflows::{ReviewRange, turn_outcome, turn_workflow_input},
};
use crate::tasks::control::SessionKind;

/// TypeScript `parseObservation` fields that describe one Worker turn.
fn parsed_observation(turn: &TurnRow) -> Value {
    let raw = turn.terminal_observation.as_deref();
    let outcome = turn_outcome(raw);
    let parsed = raw
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .unwrap_or(Value::Null);
    json!({
        "state": outcome.state, "text": outcome.text,
        "tools": parsed.get("tools").filter(|tools| tools.is_array()).cloned().unwrap_or(Value::Null),
        "toolsLimit": parsed.get("toolsLimit").cloned().unwrap_or(Value::Null),
        "verificationRange": parsed.get("verificationRange").cloned().unwrap_or(Value::Null),
    })
}

/// Completed plain Worker turns in task order, as `(turn, parsed observation)`.
pub fn completed_worker_turns(rows: &RootObservationRows) -> Vec<(&TurnRow, Value)> {
    rows.turns
        .iter()
        .filter(|turn| {
            turn.status == TurnStatus::Completed
                && rows
                    .session(&turn.session_id)
                    .is_some_and(SessionRow::is_plain_worker)
        })
        .map(|turn| (turn, parsed_observation(turn)))
        .collect()
}

pub struct AdvisorEvidence {
    pub evidence: WrittenEvidence,
    pub worker_turn_ids: Vec<String>,
}

fn image(
    database: &SuplexDatabase,
    artifact_root: &Path,
    task_id: &str,
    artifact_id: &str,
) -> Result<EvidenceAttachment, Box<dyn std::error::Error + Send + Sync>> {
    let artifact = root_session_store::task_artifact(database, task_id, artifact_id)?
        .ok_or("Task image is not available")?;
    let bytes = artifacts::read(artifact_root, &artifact.company_id, &artifact.storage_path)
        .map_err(|error| error.to_string())
        .and_then(|bytes| {
            if sha256_hex(&bytes) == artifact.sha256 {
                Ok(bytes)
            } else {
                Err("The task image changed in storage".to_owned())
            }
        });
    Ok(EvidenceAttachment {
        artifact_id: artifact_id.to_owned(),
        mime_type: artifact.mime_type,
        bytes,
    })
}

/// TypeScript `prepareAdvisorEvidence`. `pullRequestChecks` is the pull
/// request check observation; it is null when none is available.
pub fn prepare_advisor_evidence(
    database: &SuplexDatabase,
    database_path: &Path,
    artifact_root: &Path,
    rows: &RootObservationRows,
    range: &ReviewRange,
    pull_request_checks: Option<&Observation>,
) -> Result<AdvisorEvidence, Box<dyn std::error::Error + Send + Sync>> {
    let task_id = rows.control.task_id.as_str();
    let worktree = rows
        .control
        .worktree_path()
        .ok_or("The task has no worktree")?;
    let configuration = &rows.context["configuration"];
    let workers = completed_worker_turns(rows);
    let worker_turns = workers
        .iter()
        .map(|(turn, parsed)| {
            let input = turn_workflow_input(&rows.sessions, turn).filter(|input| input["kind"] == SessionKind::Worker.as_str());
            let verification_range = &parsed["verificationRange"];
            json!({
                "turnId": turn.id, "sessionId": turn.session_id,
                "mode": input.map_or(json!("planned"), |input| input["mode"].clone()),
                "purpose": input.map_or(json!("implementation"), |input| input["purpose"].clone()),
                "range": input.map_or(Value::Null, |input| input["range"].clone()),
                "state": parsed["state"], "text": parsed["text"], "tools": parsed["tools"],
                "limit": if parsed["toolsLimit"].is_null() && parsed["tools"].is_null() { json!("Native tool evidence was not captured for this turn") } else { parsed["toolsLimit"].clone() },
                "verificationRange": verification_range,
                "sourceRangeProof": if verification_range.is_null() { "none" } else if verification_range["valid"] == true { "valid" } else { "invalid" },
            })
        })
        .collect::<Vec<_>>();
    let verification = json!({
        "configuration": {"verificationCommand": configuration["verificationCommand"], "runProjectTests": configuration["runProjectTests"], "visualEvidence": configuration["visualEvidence"]},
        "pullRequest": rows.control.pull_request, "pullRequestChecks": pull_request_checks, "workerTurns": worker_turns,
    });
    let attachments = rows.context["images"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|item| {
            image(
                database,
                artifact_root,
                task_id,
                item["artifactId"].as_str().unwrap_or_default(),
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let evidence = workflow_evidence::write_task_evidence(
        &workflow_evidence::task_evidence_root(database_path),
        task_id,
        Path::new(worktree),
        range,
        attachments,
        &verification,
    )?;
    Ok(AdvisorEvidence {
        evidence,
        worker_turn_ids: workers.iter().map(|(turn, _)| turn.id.clone()).collect(),
    })
}

pub const EVIDENCE_URI_PREFIX: &str = "suplex-evidence:///";
pub const MAX_RESOURCE_TEXT_BYTES: u64 = 512 * 1024;
pub const MAX_RESOURCE_BINARY_BYTES: u64 = 5 * 1024 * 1024;
pub const DEFAULT_RANGE_LIMIT: u64 = 32 * 1024;
pub const MAX_RANGE_LIMIT: u64 = 64 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum EvidenceReadError {
    #[error("{0}")]
    InvalidPath(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    TooLarge(String),
    #[error("{0}")]
    UnsupportedEncoding(String),
    #[error("{0}")]
    Io(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceFileEntry {
    pub relative_path: String,
    pub uri: String,
    pub name: String,
    pub description: String,
    pub mime_type: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvidenceResourceContent {
    Text(String),
    Blob(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceResource {
    pub relative_path: String,
    pub uri: String,
    pub mime_type: String,
    pub content: EvidenceResourceContent,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EvidenceRange {
    pub path: String,
    pub offset: u64,
    pub bytes_read: u64,
    pub total_bytes: u64,
    pub eof: bool,
    pub next_offset: Option<u64>,
    pub content: String,
}

pub struct ResolvedEvidenceFile {
    pub relative_path: String,
    pub uri: String,
    pub mime_type: String,
    pub size: u64,
    pub file: File,
}

fn has_forbidden_chars(value: &str) -> bool {
    value.is_empty()
        || value
            .chars()
            .any(|ch| ch == '\0' || ch.is_control() || ch == '\\')
}

fn normalize_allowlisted_relative(path: &Path) -> Result<String, EvidenceReadError> {
    let mut parts: Vec<&str> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => {
                let Some(text) = part.to_str() else {
                    return Err(EvidenceReadError::InvalidPath(
                        "Evidence path must be valid UTF-8".into(),
                    ));
                };
                if has_forbidden_chars(text) {
                    return Err(EvidenceReadError::InvalidPath(
                        "Evidence path contains invalid characters".into(),
                    ));
                }
                parts.push(text);
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(EvidenceReadError::InvalidPath(
                    "Evidence path traversal is not allowed".into(),
                ));
            }
        }
    }
    match parts.as_slice() {
        ["manifest.json"] => Ok("manifest.json".to_owned()),
        ["patch.diff"] => Ok("patch.diff".to_owned()),
        ["verification.json"] => Ok("verification.json".to_owned()),
        ["attachments", file] if !file.is_empty() => Ok(format!("attachments/{file}")),
        _ => Err(EvidenceReadError::InvalidPath(format!(
            "Path '{}' is not an allowlisted evidence file",
            parts.join("/")
        ))),
    }
}

fn mime_type_for_path(relative_path: &str) -> &'static str {
    match relative_path {
        "manifest.json" | "verification.json" => "application/json",
        "patch.diff" => "text/x-diff",
        other => match Path::new(other)
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("json") => "application/json",
            Some("diff" | "patch") => "text/x-diff",
            Some("png") => "image/png",
            Some("jpg" | "jpeg") => "image/jpeg",
            Some("webp") => "image/webp",
            Some("gif") => "image/gif",
            Some("svg") => "image/svg+xml",
            _ => "text/plain",
        },
    }
}

fn is_binary_mime(mime_type: &str) -> bool {
    matches!(
        mime_type,
        "image/png" | "image/jpeg" | "image/webp" | "image/gif" | "application/octet-stream"
    )
}

fn description_for_path(relative_path: &str) -> &'static str {
    match relative_path {
        "manifest.json" => "Pinned review manifest (files, commits, and attachments)",
        "patch.diff" => "Complete base-to-head unified diff for the pinned review range",
        "verification.json" => {
            "Worker verification commands, outputs, task configuration, and pull request checks"
        }
        _ => "Pinned task evidence attachment",
    }
}

fn open_regular_file(path: &Path) -> Result<(File, u64), EvidenceReadError> {
    let pre_meta = fs::metadata(path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            EvidenceReadError::NotFound("Evidence file does not exist".into())
        } else {
            EvidenceReadError::Io(format!("Unable to inspect evidence file: {error}"))
        }
    })?;
    if !pre_meta.is_file() {
        return Err(EvidenceReadError::InvalidPath(
            "Evidence target is not a regular file".into(),
        ));
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .map_err(|error| EvidenceReadError::Io(format!("Unable to open evidence file: {error}")))?;
    let handle_meta = file.metadata().map_err(|error| {
        EvidenceReadError::Io(format!("Unable to read evidence file metadata: {error}"))
    })?;
    if !handle_meta.is_file() {
        return Err(EvidenceReadError::InvalidPath(
            "Evidence target is not a regular file".into(),
        ));
    }
    Ok((file, handle_meta.len()))
}

fn canonical_evidence_root(evidence_dir: &Path) -> Result<PathBuf, EvidenceReadError> {
    let canonical_root = fs::canonicalize(evidence_dir).map_err(|error| {
        EvidenceReadError::Io(format!("Evidence directory is unavailable: {error}"))
    })?;
    let meta = fs::metadata(&canonical_root).map_err(|error| {
        EvidenceReadError::Io(format!("Evidence directory is unavailable: {error}"))
    })?;
    if !meta.is_dir() {
        return Err(EvidenceReadError::Io(
            "Evidence directory is not a directory".into(),
        ));
    }
    Ok(canonical_root)
}

/// Resolve and open one allowlisted regular file jailed inside `evidence_dir`.
pub fn resolve_evidence_file(
    evidence_dir: &Path,
    raw_path: &str,
) -> Result<ResolvedEvidenceFile, EvidenceReadError> {
    if has_forbidden_chars(raw_path) {
        return Err(EvidenceReadError::InvalidPath(
            "Evidence path is empty or contains invalid characters".into(),
        ));
    }
    let input_path = Path::new(raw_path);
    if input_path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(EvidenceReadError::InvalidPath(
            "Parent directory traversal ('..') is not allowed".into(),
        ));
    }
    let canonical_root = canonical_evidence_root(evidence_dir)?;
    let relative = if input_path.is_absolute() {
        input_path
            .strip_prefix(evidence_dir)
            .or_else(|_| input_path.strip_prefix(&canonical_root))
            .map_err(|_| {
                EvidenceReadError::InvalidPath("Path is outside the evidence directory".into())
            })?
    } else {
        input_path
    };
    let relative_path = normalize_allowlisted_relative(relative)?;
    let candidate = canonical_root.join(&relative_path);
    match fs::symlink_metadata(&candidate) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(EvidenceReadError::NotFound(format!(
                "Evidence file '{relative_path}' was not found"
            )));
        }
        Err(error) => {
            return Err(EvidenceReadError::Io(format!(
                "Unable to inspect '{relative_path}': {error}"
            )));
        }
    }
    let canonical_target = fs::canonicalize(&candidate).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            EvidenceReadError::InvalidPath(format!(
                "Evidence path '{relative_path}' is a broken or escaping symlink"
            ))
        } else {
            EvidenceReadError::Io(format!("Unable to resolve '{relative_path}': {error}"))
        }
    })?;
    if !canonical_target.starts_with(&canonical_root) || canonical_target == canonical_root {
        return Err(EvidenceReadError::InvalidPath(format!(
            "Evidence path '{relative_path}' escapes the evidence directory"
        )));
    }
    let canonical_relative = canonical_target
        .strip_prefix(&canonical_root)
        .map_err(|_| {
            EvidenceReadError::InvalidPath("Evidence path escapes the evidence directory".into())
        })?;
    normalize_allowlisted_relative(canonical_relative)?;
    let (file, size) = open_regular_file(&canonical_target)?;
    let mime_type = mime_type_for_path(&relative_path).to_owned();
    let uri = format!("{EVIDENCE_URI_PREFIX}{relative_path}");
    Ok(ResolvedEvidenceFile {
        relative_path,
        uri,
        mime_type,
        size,
        file,
    })
}

fn percent_decode_strict(input: &str) -> Result<String, EvidenceReadError> {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return Err(EvidenceReadError::InvalidPath(
                    "Invalid percent-encoding in evidence URI".into(),
                ));
            }
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).map_err(|_| {
                EvidenceReadError::InvalidPath("Invalid percent-encoding in evidence URI".into())
            })?;
            let value = u8::from_str_radix(hex, 16).map_err(|_| {
                EvidenceReadError::InvalidPath("Invalid percent-encoding in evidence URI".into())
            })?;
            decoded.push(value);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).map_err(|_| {
        EvidenceReadError::InvalidPath("Evidence URI must decode to valid UTF-8".into())
    })
}

fn contains_raw_parent_segment(raw_path: &str) -> bool {
    raw_path.split('/').any(|segment| {
        segment == ".."
            || percent_decode_strict(segment)
                .map(|decoded| decoded == ".." || decoded.contains('/'))
                .unwrap_or(true)
    })
}

/// Resolve either a canonical `suplex-evidence:///<relative>` URI or a
/// `file://<absolute>` URI inside `evidence_dir`.
pub fn resolve_evidence_uri(
    evidence_dir: &Path,
    uri: &str,
) -> Result<ResolvedEvidenceFile, EvidenceReadError> {
    if has_forbidden_chars(uri) {
        return Err(EvidenceReadError::InvalidPath(
            "Evidence URI is empty or contains invalid characters".into(),
        ));
    }
    if let Some(rest) = uri.strip_prefix(EVIDENCE_URI_PREFIX) {
        if rest.is_empty()
            || rest.starts_with('/')
            || rest.contains('?')
            || rest.contains('#')
            || contains_raw_parent_segment(rest)
        {
            return Err(EvidenceReadError::InvalidPath(format!(
                "Invalid evidence resource URI '{uri}'"
            )));
        }
        let decoded = percent_decode_strict(rest)?;
        return resolve_evidence_file(evidence_dir, &decoded);
    }
    if let Some(rest) = uri.strip_prefix("file://") {
        if rest.contains('?') || rest.contains('#') || contains_raw_parent_segment(rest) {
            return Err(EvidenceReadError::InvalidPath(format!(
                "Invalid file evidence URI '{uri}'"
            )));
        }
        let parsed = url::Url::parse(uri).map_err(|_| {
            EvidenceReadError::InvalidPath(format!("Invalid file evidence URI '{uri}'"))
        })?;
        if parsed.scheme() != "file" || parsed.query().is_some() || parsed.fragment().is_some() {
            return Err(EvidenceReadError::InvalidPath(format!(
                "Invalid file evidence URI '{uri}'"
            )));
        }
        let file_path = parsed.to_file_path().map_err(|()| {
            EvidenceReadError::InvalidPath(format!(
                "File evidence URI '{uri}' is not a local file path"
            ))
        })?;
        let Some(path_str) = file_path.to_str() else {
            return Err(EvidenceReadError::InvalidPath(
                "Evidence file path must be valid UTF-8".into(),
            ));
        };
        return resolve_evidence_file(evidence_dir, path_str);
    }
    Err(EvidenceReadError::InvalidPath(format!(
        "Unsupported evidence resource URI '{uri}'; expected '{EVIDENCE_URI_PREFIX}<path>' or 'file://<path>'"
    )))
}

/// Enumerate all present, valid, allowlisted evidence files sorted deterministically.
pub fn list_evidence_files(
    evidence_dir: &Path,
) -> Result<Vec<EvidenceFileEntry>, EvidenceReadError> {
    let canonical_root = canonical_evidence_root(evidence_dir)?;
    let mut candidates = BTreeSet::from([
        "manifest.json".to_owned(),
        "patch.diff".to_owned(),
        "verification.json".to_owned(),
    ]);
    if let Ok(resolved_manifest) = resolve_evidence_file(&canonical_root, "manifest.json")
        && resolved_manifest.size <= MAX_RESOURCE_TEXT_BYTES
    {
        let mut raw = Vec::new();
        if resolved_manifest
            .file
            .take(MAX_RESOURCE_TEXT_BYTES + 1)
            .read_to_end(&mut raw)
            .is_ok()
            && raw.len() as u64 <= MAX_RESOURCE_TEXT_BYTES
            && let Ok(manifest) = serde_json::from_slice::<Value>(&raw)
            && let Some(attachments) = manifest.get("attachments").and_then(Value::as_array)
        {
            for attachment in attachments {
                if let Some(path) = attachment.get("path").and_then(Value::as_str)
                    && !path.is_empty()
                {
                    candidates.insert(path.to_owned());
                }
            }
        }
    }
    let attachments_dir = canonical_root.join("attachments");
    if let Ok(canonical_attachments) = fs::canonicalize(&attachments_dir)
        && canonical_attachments.starts_with(&canonical_root)
        && canonical_attachments != canonical_root
        && let Ok(entries) = fs::read_dir(&canonical_attachments)
    {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str()
                && !name.is_empty()
            {
                candidates.insert(format!("attachments/{name}"));
            }
        }
    }
    let mut results = Vec::new();
    for candidate in candidates {
        if let Ok(resolved) = resolve_evidence_file(&canonical_root, &candidate) {
            let description = description_for_path(&resolved.relative_path).to_owned();
            results.push(EvidenceFileEntry {
                name: resolved.relative_path.clone(),
                relative_path: resolved.relative_path,
                uri: resolved.uri,
                description,
                mime_type: resolved.mime_type,
                size: resolved.size,
            });
        }
    }
    Ok(results)
}

/// Read an allowlisted evidence resource with strict byte caps.
pub fn read_evidence_resource(
    evidence_dir: &Path,
    uri: &str,
) -> Result<EvidenceResource, EvidenceReadError> {
    let resolved = resolve_evidence_uri(evidence_dir, uri)?;
    let binary = is_binary_mime(&resolved.mime_type);
    let cap = if binary {
        MAX_RESOURCE_BINARY_BYTES
    } else {
        MAX_RESOURCE_TEXT_BYTES
    };
    if resolved.size > cap {
        return Err(oversized_error(
            &resolved.relative_path,
            resolved.size,
            cap,
            binary,
        ));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(resolved.size).unwrap_or(0).min(64 * 1024));
    resolved
        .file
        .take(cap + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            EvidenceReadError::Io(format!(
                "Unable to read '{}': {error}",
                resolved.relative_path
            ))
        })?;
    if bytes.len() as u64 > cap {
        return Err(oversized_error(
            &resolved.relative_path,
            bytes.len() as u64,
            cap,
            binary,
        ));
    }
    let content = if binary {
        EvidenceResourceContent::Blob(BASE64_STANDARD.encode(&bytes))
    } else {
        match String::from_utf8(bytes) {
            Ok(text) => EvidenceResourceContent::Text(text),
            Err(error) => EvidenceResourceContent::Blob(BASE64_STANDARD.encode(error.into_bytes())),
        }
    };
    Ok(EvidenceResource {
        relative_path: resolved.relative_path,
        uri: resolved.uri,
        mime_type: resolved.mime_type,
        content,
    })
}

fn oversized_error(relative_path: &str, size: u64, cap: u64, binary: bool) -> EvidenceReadError {
    if binary {
        EvidenceReadError::TooLarge(format!(
            "Binary evidence attachment '{relative_path}' is {size} bytes, exceeding the {cap}-byte resource limit."
        ))
    } else {
        EvidenceReadError::TooLarge(format!(
            "Evidence file '{relative_path}' is {size} bytes, exceeding the {cap}-byte resource limit. Read it in chunks with the read_evidence tool: read_evidence(path=\"{relative_path}\", offset=0, limit={DEFAULT_RANGE_LIMIT})."
        ))
    }
}

fn is_mid_utf8_offset(file: &mut File, offset: u64) -> bool {
    if offset == 0 {
        return false;
    }
    let back = offset.min(3);
    let probe_start = offset - back;
    if file.seek(SeekFrom::Start(probe_start)).is_err() {
        return false;
    }
    let mut probe = Vec::new();
    if file.take(back + 4).read_to_end(&mut probe).is_err() {
        return false;
    }
    let offset_in_probe = back as usize;
    if probe.len() <= offset_in_probe {
        return false;
    }
    for start in 0..offset_in_probe {
        let lead = probe[start];
        let char_len = if lead & 0b1110_0000 == 0b1100_0000 {
            2
        } else if lead & 0b1111_0000 == 0b1110_0000 {
            3
        } else if lead & 0b1111_1000 == 0b1111_0000 {
            4
        } else {
            continue;
        };
        if start + char_len > offset_in_probe
            && start + char_len <= probe.len()
            && std::str::from_utf8(&probe[start..start + char_len]).is_ok()
        {
            return true;
        }
    }
    false
}

/// Read a bounded UTF-8 byte range from an allowlisted text evidence file.
pub fn read_evidence_range(
    evidence_dir: &Path,
    raw_path: &str,
    offset: u64,
    limit: Option<u64>,
) -> Result<EvidenceRange, EvidenceReadError> {
    let effective_limit = match limit {
        Some(0) => {
            return Err(EvidenceReadError::InvalidPath(
                "limit must be at least 1".into(),
            ));
        }
        Some(value) => value.min(MAX_RANGE_LIMIT),
        None => DEFAULT_RANGE_LIMIT,
    };
    let mut resolved = resolve_evidence_file(evidence_dir, raw_path)?;
    if is_binary_mime(&resolved.mime_type) {
        return Err(EvidenceReadError::UnsupportedEncoding(format!(
            "Evidence file '{}' is binary ({}); read it via MCP resources/read ({}) instead of read_evidence.",
            resolved.relative_path, resolved.mime_type, resolved.uri
        )));
    }
    let total_bytes = resolved.size;
    if offset >= total_bytes {
        return Ok(EvidenceRange {
            path: resolved.relative_path,
            offset,
            bytes_read: 0,
            total_bytes,
            eof: true,
            next_offset: None,
            content: String::new(),
        });
    }
    resolved
        .file
        .seek(SeekFrom::Start(offset))
        .map_err(|error| {
            EvidenceReadError::Io(format!(
                "Unable to seek '{}': {error}",
                resolved.relative_path
            ))
        })?;
    let mut buffer = Vec::new();
    (&mut resolved.file)
        .take(effective_limit)
        .read_to_end(&mut buffer)
        .map_err(|error| {
            EvidenceReadError::Io(format!(
                "Unable to read '{}': {error}",
                resolved.relative_path
            ))
        })?;
    let reached_file_end = offset.saturating_add(buffer.len() as u64) >= total_bytes;
    let content = match std::str::from_utf8(&buffer) {
        Ok(text) => text.to_owned(),
        Err(error) => {
            let valid_up_to = error.valid_up_to();
            if error.error_len().is_none() && !reached_file_end {
                if valid_up_to == 0 {
                    return Err(EvidenceReadError::InvalidPath(
                        "limit is too small to decode the multi-byte UTF-8 character at offset; use a limit of at least 4 bytes".into(),
                    ));
                }
                String::from_utf8(buffer[..valid_up_to].to_vec()).map_err(|_| {
                    EvidenceReadError::UnsupportedEncoding(format!(
                        "Evidence file '{}' is not valid UTF-8; read binary files via MCP resources/read.",
                        resolved.relative_path
                    ))
                })?
            } else if valid_up_to == 0
                && !buffer.is_empty()
                && (buffer[0] & 0b1100_0000) == 0b1000_0000
                && is_mid_utf8_offset(&mut resolved.file, offset)
            {
                return Err(EvidenceReadError::InvalidPath(format!(
                    "Offset {offset} lands in the middle of a UTF-8 character in '{}'; align offset to a UTF-8 boundary (for example, use nextOffset from the previous read_evidence call).",
                    resolved.relative_path
                )));
            } else {
                return Err(EvidenceReadError::UnsupportedEncoding(format!(
                    "Evidence file '{}' is not valid UTF-8; read binary files via MCP resources/read ({}).",
                    resolved.relative_path, resolved.uri
                )));
            }
        }
    };
    let bytes_read = content.len() as u64;
    let next_position = offset.saturating_add(bytes_read);
    let eof = next_position >= total_bytes;
    Ok(EvidenceRange {
        path: resolved.relative_path,
        offset,
        bytes_read,
        total_bytes,
        eof,
        next_offset: (!eof).then_some(next_position),
        content,
    })
}

include!("../../tests/coordination/advisor_evidence.rs");
