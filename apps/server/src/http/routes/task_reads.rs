//! Read-only task details backed by saved intent and native observations.

use crate::http::error::ApiError;

use crate::http::access::authorize;
use std::{error::Error, path::PathBuf};

use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, header::CACHE_CONTROL},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Serialize;
use serde_json::{Value, json};
use tower_http::compression::CompressionLayer;

use crate::{
    coordination::{
        advisor_bridge::AdvisorRole,
        root_session_store::{self, RootObservationRows},
        workflows,
    },
    http::{
        AppState,
        contracts::{
            task_reads::{
                TaskActivityAction, TaskActivityActionKind, TaskActivityResponse,
                TaskActivitySession, TaskActivityTurn, TaskDiffResponse, TaskDiffSummaryResponse,
                TaskExecutionReasoning, TaskExecutionResponse, TaskExecutionSession,
                TaskExecutionTool, TaskToolStatus, TaskTurnAuthor, TaskWorkerAssignment,
                WorkerAssignmentMode, WorkerAssignmentPurpose,
            },
            typed::tasks::TaskIdParams,
        },
        read_cache::{
            CachedObservation, DiffBaseKey, DiffSummaryKey, PullRequestObservationKey, ReadCache,
            ResolvedDiffBase,
        },
        validation::ValidPath,
    },
    integrations::{
        github::Access,
        github_delivery::{Github, GithubResult},
    },
    platform::database::SuplexDatabase,
    runtimes::{task_harness::ReaderSession, task_harness_registry},
    tasks::control::SessionRow,
    tasks::worktree,
    terminals::{self, host::HostTerminals},
};

use super::auth;
use crate::tasks::control::SessionKind;

pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/api/tasks/{task_id}/activity",
            get(activity).layer(CompressionLayer::new()),
        )
        .route(
            "/api/tasks/{task_id}/setup/log",
            get(setup_log).layer(CompressionLayer::new()),
        )
        .route("/api/tasks/{task_id}/execution", get(execution))
        .route("/api/tasks/{task_id}/diff", get(diff))
        .route("/api/tasks/{task_id}/diff/summary", get(diff_summary))
        .route("/api/tasks/{task_id}/checks", get(checks))
}

/// Live check runs of the task's pull request.
async fn checks(
    State(state): State<AppState>,
    ValidPath(TaskIdParams { task_id }): ValidPath<TaskIdParams>,
    headers: HeaderMap,
) -> Response {
    checks_with_github(state, task_id, headers, None).await
}

async fn checks_with_github(
    state: AppState,
    task_id: String,
    headers: HeaderMap,
    github_override: Option<GithubResult<Github>>,
) -> Response {
    let (user_id, cookies) = match authorize(&state, &headers) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let intent = state.with_database(|database| -> Result<_, Box<dyn Error + Send + Sync>> {
        let (rows, _) = read_task(database, &user_id, &task_id)?;
        let configuration = &rows.context["configuration"];
        Ok(rows
            .control
            .pull_request
            .as_ref()
            .map(|pull| pull.number)
            .map(|number| {
                (
                    number,
                    rows.company_id.clone(),
                    configuration["repository"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned(),
                    configuration["branch"].as_str().unwrap_or("").to_owned(),
                )
            }))
    });
    let (number, company, repository, branch) = match intent {
        Ok(Some(intent)) => intent,
        Ok(None) => return respond(Ok(json!({"available":false,"runs":[]})), cookies),
        Err(error) => return respond::<Value>(Err(error), cookies),
    };
    // Check observations use GitHub for every repository connection, shared through ReadCache.
    let observed = match github_override {
        Some(Err(error)) => Err(error),
        github_source => {
            let api_base = match &github_source {
                Some(Ok(github)) => github.api_base().to_owned(),
                _ => Access::default_api_base(),
            };
            let key = PullRequestObservationKey::new(
                &api_base,
                &company,
                &repository,
                &branch,
                Some(number),
            );
            state
                .read_cache
                .get_or_load_pull_request_observation(key, move || async move {
                    let github = match github_source {
                        Some(Ok(github)) => github,
                        Some(Err(error)) => return Err(error),
                        None => Github::load().await?.for_company(&company),
                    };
                    let observation = github
                        .observe_pull_request(&repository, &branch, Some(number))
                        .await?;
                    Ok(CachedObservation {
                        observation,
                        observed_at: crate::shared::time::now_millis_rfc3339(),
                    })
                })
                .await
                .map(|cached| cached.observation)
        }
    };
    let (value, observed_for_store) = match observed {
        Ok(observation) => {
            let pull_request_state = match observation.state.as_deref() {
                Some("open") if observation.is_draft == Some(false) => json!("ready"),
                Some("open") => json!("draft"),
                other => json!(other),
            };
            // One sentence for each branch rule that blocks the merge.
            let merge_blocks = observation
                .block_reasons
                .iter()
                .map(crate::integrations::merge_block::describe)
                .collect::<Vec<_>>();
            let has_merge_conflicts = observation.has_merge_conflicts();
            let value = if observation.exists {
                json!({
                    "available": true,
                    "runs": observation.checks.runs,
                    "pullRequestState": pull_request_state,
                    "mergeBlocks": merge_blocks,
                    "hasMergeConflicts": has_merge_conflicts,
                })
            } else {
                json!({"available": false, "runs": []})
            };
            (value, observation.exists.then_some(observation))
        }
        // GitHub owns the checks. When it cannot report them, for example
        // with an unusable credential, an unreachable API, a rate limit, or an
        // unreadable pull request, the checks are unavailable, and the reason
        // goes only to the host log.
        Err(error) => {
            crate::platform::system_events::emit(json!({
                "type": "task_checks", "state": "unavailable", "level": 40,
                "taskId": task_id, "reason": error.to_string(),
            }));
            (json!({"available": false, "runs": []}), None)
        }
    };
    let scope = state.with_database(|database| {
        let rows = read_task(database, &user_id, &task_id)?;
        if let Some(observation) = observed_for_store.as_ref() {
            let _ = crate::delivery::operations::record_pull_request_conflict_observation(
                database,
                &task_id,
                observation,
            );
        }
        Ok(rows)
    });
    respond(scope.map(|_| value), cookies)
}

fn read_task(
    database: &SuplexDatabase,
    user_id: &str,
    task_id: &str,
) -> Result<(RootObservationRows, PathBuf), Box<dyn Error + Send + Sync>> {
    crate::tasks::authorize_task(database, user_id, task_id)?;
    let rows = root_session_store::root_observation_rows(database, task_id)?;
    let database_path = PathBuf::from(
        database
            .connection()
            .path()
            .ok_or("Task database has no file path")?,
    );
    Ok((rows, database_path))
}

fn respond<T: Serialize>(
    result: Result<T, Box<dyn Error + Send + Sync>>,
    cookies: Vec<String>,
) -> Response {
    let mut response = match result {
        Ok(value) => {
            let mut response = Json(value).into_response();
            response.headers_mut().insert(
                CACHE_CONTROL,
                "private, no-store".parse().expect("cache header"),
            );
            response
        }
        Err(error) => ApiError::response(error),
    };
    auth::append_cookies(&mut response, cookies);
    response
}

fn role_label(session: &SessionRow) -> &'static str {
    workflows::role_label(
        session.kind.as_str(),
        session.advisor_role.map(AdvisorRole::as_str),
    )
}

/// Only the delegating turn stores its own input; continuation turns carry none.
fn worker_assignment(input: Option<&Value>) -> Option<TaskWorkerAssignment> {
    let input = input.filter(|input| input["kind"] == SessionKind::Worker.as_str())?;
    serde_json::from_value(input.clone()).ok()
}

/// Older Standard implementations stored no input, so their saved Worker
/// prompt is the only record. Those are always planned implementations with
/// this fixed section order; split from the end because a plan can hold any text.
fn legacy_worker_assignment(prompt: &str) -> Option<TaskWorkerAssignment> {
    let (_, rest) = prompt.split_once("\n\nAssignment:\nCoordinator plan:\n")?;
    let (rest, _) = rest.rsplit_once("\n\nScreenshots:\n")?;
    let (rest, instruction) = rest.rsplit_once("\n\nWorker instructions:\n")?;
    let (plan, criteria) = rest.rsplit_once("\n\nAcceptance criteria:\n")?;
    let mut acceptance_criteria = Vec::new();
    let mut remaining = criteria;
    for number in 1.. {
        let Some(item) = remaining.strip_prefix(&format!("{number}. ")) else {
            break;
        };
        let next = format!("\n{}. ", number + 1);
        // Keep the newline so the next item starts with its number.
        let (criterion, tail) = match item.split_once(&next) {
            Some((head, _)) => (head, &item[head.len() + 1..]),
            None => (item, ""),
        };
        acceptance_criteria.push(criterion.to_owned());
        remaining = tail;
    }
    Some(TaskWorkerAssignment {
        mode: WorkerAssignmentMode::Planned,
        purpose: WorkerAssignmentPurpose::Implementation,
        plan: Some(plan.to_owned()),
        acceptance_criteria,
        instruction: instruction.to_owned(),
    })
}

/// A paired agent's note starts with `Agent note (<agentId>):`. A deleted
/// agent has no name.
fn note_agent_name(database: &SuplexDatabase, prompt: &str) -> Option<String> {
    let (agent_id, _) = prompt.strip_prefix("Agent note (")?.split_once("):\n")?;
    database
        .connection()
        .query_row(
            "SELECT name FROM suplex_agents WHERE id = ?1",
            [agent_id],
            |row| row.get(0),
        )
        .ok()
}

/// The person who wrote an answer or note, by their current name and avatar.
fn turn_author(
    database: &SuplexDatabase,
    turn_id: &str,
) -> Result<Option<TaskTurnAuthor>, Box<dyn Error + Send + Sync>> {
    let author: Option<String> = database.connection().query_row(
        "SELECT author_user_id FROM suplex_task_turns WHERE id = ?1",
        [turn_id],
        |row| row.get(0),
    )?;
    let Some(author) = author else {
        return Ok(None);
    };
    Ok(
        crate::identity::auth::public_user(database, &author)?.map(|user| TaskTurnAuthor {
            id: user.id,
            name: user.display_name,
            avatar_seed: user.avatar_seed,
        }),
    )
}

/// The task's audited commands, each with the name of who sent it. The caller
/// already checked that the reader can read the task.
pub(crate) fn task_actions(
    database: &SuplexDatabase,
    task_id: &str,
) -> Result<Vec<TaskActivityAction>, Box<dyn Error + Send + Sync>> {
    let mut statement = database.connection().prepare(
        "SELECT e.id, e.action, COALESCE(u.display_name, a.name, CASE WHEN e.actor_user_id IS NULL AND e.actor_agent_id IS NULL THEN 'Suplex' END), e.created_at, json_extract(e.metadata_json, '$.queue') FROM suplex_audit_events e LEFT JOIN suplex_users u ON u.id = e.actor_user_id LEFT JOIN suplex_agents a ON a.id = e.actor_agent_id WHERE json_extract(e.metadata_json, '$.taskId') = ?1 AND e.company_id = (SELECT company_id FROM suplex_tasks WHERE id = ?1) ORDER BY e.created_at, e.rowid",
    )?;
    let rows = statement.query_map([task_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, Option<String>>(4)?,
        ))
    })?;
    let mut actions = Vec::new();
    for row in rows {
        let (id, action, actor_name, created_at, queue) = row?;
        // Other audit actions, such as terminal attaches, stay out of the activity.
        let (Some(action), Some(actor_name)) = (TaskActivityActionKind::parse(&action), actor_name)
        else {
            continue;
        };
        actions.push(TaskActivityAction {
            id,
            action,
            actor_name,
            created_at,
            // Older records have no queue; one in an older shape shows no reason either.
            queue: queue.and_then(|raw| serde_json::from_str(&raw).ok()),
        });
    }
    Ok(actions)
}

/// `host` derives terminal ids for host terminals instead of stored Herdr panes.
pub(crate) fn activity_document(
    database: &SuplexDatabase,
    rows: &RootObservationRows,
    task_id: &str,
    host: Option<&HostTerminals>,
) -> Result<TaskActivityResponse, Box<dyn Error + Send + Sync>> {
    let sessions = rows
        .sessions
        .iter()
        .map(|session| {
            let profile = rows.profile_of(session);
            TaskActivitySession {
                id: session.id.clone(),
                kind: session.kind,
                advisor_role: session.advisor_role,
                label: role_label(session).into(),
                profile_id: profile.profile_id.clone(),
                generation: session.generation,
                native_session_id: session.native_session_id.clone(),
                pane_id: terminals::session_pane(host.is_some(), session, profile.provider),
                current: session.current,
                replacement: session.replacement.clone(),
                harness: profile.provider,
            }
        })
        .collect::<Vec<_>>();
    let turns = rows
        .turns
        .iter()
        .map(|turn| -> Result<_, Box<dyn Error + Send + Sync>> {
            Ok(TaskActivityTurn {
                id: turn.id.clone(),
                session_id: turn.session_id.clone(),
                prompt: turn.prompt_text.clone(),
                status: turn.status,
                prompted_at: turn.prompted_at.clone(),
                completed_at: turn.completed_at.clone(),
                result: turn.terminal_observation.clone(),
                assignment: match &turn.workflow_input {
                    None if rows
                        .session(&turn.session_id)
                        .is_some_and(SessionRow::is_plain_worker) =>
                    {
                        legacy_worker_assignment(&turn.prompt_text)
                    }
                    input => worker_assignment(input.as_ref()),
                },
                note_agent_name: note_agent_name(database, &turn.prompt_text),
                author: turn_author(database, &turn.id)?,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(TaskActivityResponse {
        setup: crate::tasks::preparation::read_setup(
            PathBuf::from(
                database
                    .connection()
                    .path()
                    .ok_or("Task database has no file path")?,
            )
            .as_path(),
            task_id,
        )?,
        sessions,
        turns,
        actions: task_actions(database, task_id)?,
        shell_pane_id: terminals::shell_pane(
            host,
            task_id,
            rows.control.worktree_path(),
            rows.control.shell_pane_id.as_ref(),
        ),
        dispatch_notice: crate::coordination::dispatch_notice::read(database, task_id)?,
    })
}

pub(crate) async fn execution_document(
    rows: &RootObservationRows,
    database_path: &std::path::Path,
) -> Result<TaskExecutionResponse, Box<dyn Error + Send + Sync>> {
    let mut sessions = Vec::new();
    for session in rows
        .sessions
        .iter()
        .filter(|session| session.native_session_id.is_some())
    {
        let profile = rows.profile_of(session);
        let mut observed = None;
        if let Some(native_session_id) = session.native_session_id.as_deref()
            && let Some(reader) = task_harness_registry::native_session_reader(native_session_id)
        {
            let session = ReaderSession {
                database_path,
                session_id: &session.id,
                native_session_id,
                instance_home_directory: profile
                    .instance_home_directory()
                    .map(std::path::Path::new),
            };
            // Read native logs twice; combine observations if Activity polling becomes costly.
            if let Ok(execution) = reader.execution(&session).await {
                observed = Some((
                    execution,
                    reader.reasoning(&session).await.unwrap_or_default(),
                ));
            }
        }
        let available = observed.is_some();
        let (tools, plan, reasoning) = match observed {
            Some(((tools, plan), reasoning)) => {
                let tools = tools
                    .into_iter()
                    .map(|tool| {
                        Ok(TaskExecutionTool {
                            id: tool.id,
                            name: tool.name,
                            status: TaskToolStatus::parse(tool.status)
                                .ok_or("Native tool status is invalid")?,
                            input: Value::Object(tool.input),
                            output: tool.output,
                            error: tool.error,
                        })
                    })
                    .collect::<Result<Vec<_>, Box<dyn Error + Send + Sync>>>()?;
                (
                    tools,
                    serde_json::from_value(plan)?,
                    reasoning
                        .into_iter()
                        .map(|part| TaskExecutionReasoning {
                            id: part.id,
                            text: part.text,
                        })
                        .collect(),
                )
            }
            None => (Vec::new(), None, Vec::new()),
        };
        sessions.push(TaskExecutionSession {
            id: session.id.clone(),
            role: session.kind,
            advisor_role: session.advisor_role,
            label: role_label(session).into(),
            generation: session.generation,
            available,
            limited: false,
            tools,
            reasoning,
            plan,
        });
    }
    Ok(TaskExecutionResponse { sessions })
}

async fn setup_log(
    State(state): State<AppState>,
    ValidPath(TaskIdParams { task_id }): ValidPath<TaskIdParams>,
    headers: HeaderMap,
) -> Response {
    let (user_id, cookies) = match authorize(&state, &headers) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let path = match state.with_database(|database| read_task(database, &user_id, &task_id)) {
        Ok((_, path)) => path,
        Err(error) => return respond::<()>(Err(error), cookies),
    };
    let read_id = task_id.clone();
    let result = tokio::task::spawn_blocking(move || {
        crate::tasks::preparation::read_setup_log(&path, &read_id)
    })
    .await;
    let result = result
        .map_err(|error| Box::new(error) as Box<dyn Error + Send + Sync>)
        .and_then(|result| result.map_err(|error| Box::new(error) as Box<dyn Error + Send + Sync>));
    let result = state
        .with_database(|database| read_task(database, &user_id, &task_id))
        .and(result);
    respond(result, cookies)
}

async fn activity(
    State(state): State<AppState>,
    ValidPath(TaskIdParams { task_id }): ValidPath<TaskIdParams>,
    headers: HeaderMap,
) -> Response {
    let (user_id, cookies) = match authorize(&state, &headers) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let result = state.with_database(
        |database| -> Result<TaskActivityResponse, Box<dyn Error + Send + Sync>> {
            let (rows, _) = read_task(database, &user_id, &task_id)?;
            activity_document(
                database,
                &rows,
                &task_id,
                terminals::host_enabled(database).then_some(&*state.host_terminals),
            )
        },
    );
    respond(result, cookies)
}

async fn execution(
    State(state): State<AppState>,
    ValidPath(TaskIdParams { task_id }): ValidPath<TaskIdParams>,
    headers: HeaderMap,
) -> Response {
    let (user_id, cookies) = match authorize(&state, &headers) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let (rows, database_path) =
        match state.with_database(|database| read_task(database, &user_id, &task_id)) {
            Ok(value) => value,
            Err(error) => return respond::<Value>(Err(error), cookies),
        };
    let observation = match execution_document(&rows, &database_path).await {
        Ok(value) => value,
        Err(error) => return respond::<Value>(Err(error.to_string().into()), cookies),
    };
    // Native files can change during observation; refresh user scope after it.
    let scope = state.with_database(|database| read_task(database, &user_id, &task_id));
    respond(scope.map(|_| observation), cookies)
}

async fn diff_summary(
    State(state): State<AppState>,
    ValidPath(TaskIdParams { task_id }): ValidPath<TaskIdParams>,
    headers: HeaderMap,
) -> Response {
    diff_summary_with_access(state, task_id, headers, None).await
}

async fn diff(
    State(state): State<AppState>,
    ValidPath(TaskIdParams { task_id }): ValidPath<TaskIdParams>,
    headers: HeaderMap,
) -> Response {
    read_diff(state, task_id, headers, None, DiffKind::Patch).await
}

#[derive(Clone, Copy)]
enum DiffKind {
    Patch,
    Summary,
}

#[derive(Serialize)]
#[serde(untagged)]
enum DiffResponse {
    Patch(TaskDiffResponse),
    Summary(TaskDiffSummaryResponse),
}

async fn diff_summary_with_access(
    state: AppState,
    task_id: String,
    headers: HeaderMap,
    access_override: Option<Access>,
) -> Response {
    read_diff(state, task_id, headers, access_override, DiffKind::Summary).await
}

async fn read_diff(
    state: AppState,
    task_id: String,
    headers: HeaderMap,
    access_override: Option<Access>,
    kind: DiffKind,
) -> Response {
    let (user_id, cookies) = match authorize(&state, &headers) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    enum DiffIntent {
        NoWorktree,
        Local(DiffTarget),
    }
    let intent = match state.with_database(
        |database| -> Result<DiffIntent, Box<dyn Error + Send + Sync>> {
            let (rows, _) = read_task(database, &user_id, &task_id)?;
            let Some(path) = rows.control.worktree_path() else {
                return Ok(DiffIntent::NoWorktree);
            };
            let configuration = &rows.context["configuration"];
            // A pull request diff uses its current base branch.
            let pull_request = rows
                .control
                .pull_request
                .as_ref()
                .map(|pull| pull.number)
                .or_else(|| {
                    (configuration["source"]["kind"] == "pull_request")
                        .then(|| configuration["source"]["number"].as_u64())
                        .flatten()
                });
            let repository = configuration["repository"]
                .as_str()
                .ok_or("Task repository is missing")?;
            let base_branch = configuration["baseBranch"]
                .as_str()
                .ok_or("Task base branch is missing")?;
            Ok(DiffIntent::Local(DiffTarget {
                path: PathBuf::from(path),
                company: rows.company_id,
                repository: repository.to_owned(),
                base_branch: base_branch.to_owned(),
                pull_request,
            }))
        },
    ) {
        Ok(intent) => intent,
        Err(error) => return respond::<Value>(Err(error), cookies),
    };
    let target = match intent {
        DiffIntent::NoWorktree => {
            let value = match kind {
                DiffKind::Patch => DiffResponse::Patch(TaskDiffResponse {
                    available: false,
                    patch: String::new(),
                    truncated: false,
                }),
                DiffKind::Summary => DiffResponse::Summary(TaskDiffSummaryResponse {
                    available: false,
                    files: 0,
                }),
            };
            return respond(Ok(value), cookies);
        }
        DiffIntent::Local(target) => target,
    };
    let value = match observe_local_diff(&state.read_cache, target, access_override, kind).await {
        Ok(value) => value,
        // Git and GitHub own the diff. When they cannot report it, the summary
        // is unavailable, and the reason goes only to the host log.
        Err(DiffFailure::Unobservable(error)) if matches!(kind, DiffKind::Summary) => {
            crate::platform::system_events::emit(json!({
                "type": "task_diff", "state": "unavailable", "level": 40,
                "taskId": task_id, "reason": error.to_string(),
            }));
            DiffResponse::Summary(TaskDiffSummaryResponse {
                available: false,
                files: 0,
            })
        }
        Err(DiffFailure::Unobservable(error) | DiffFailure::Internal(error)) => {
            return respond::<Value>(Err(error), cookies);
        }
    };
    let scope = state.with_database(|database| read_task(database, &user_id, &task_id));
    respond(scope.map(|_| value), cookies)
}

enum DiffFailure {
    /// Git or GitHub could not report the diff: for example a missing branch
    /// or worktree, an unusable credential, an unreachable remote, an unborn
    /// HEAD, or unrelated history.
    Unobservable(Box<dyn Error + Send + Sync>),
    /// A server defect, such as a panicked blocking task.
    Internal(Box<dyn Error + Send + Sync>),
}

struct DiffTarget {
    path: PathBuf,
    company: String,
    repository: String,
    base_branch: String,
    pull_request: Option<u64>,
}

async fn observe_local_diff(
    read_cache: &ReadCache,
    target: DiffTarget,
    access_override: Option<Access>,
    kind: DiffKind,
) -> Result<DiffResponse, DiffFailure> {
    let api_base = match &access_override {
        Some(access) => access.api_base().to_owned(),
        None => Access::default_api_base(),
    };
    let base_key = DiffBaseKey::new(
        &api_base,
        &target.company,
        &target.repository,
        &target.base_branch,
        target.pull_request,
    );
    let resolved_base = {
        let company = target.company.clone();
        let repository = target.repository.clone();
        let mut base_branch = target.base_branch.clone();
        let pull_request = target.pull_request;
        let access_override = access_override.clone();
        read_cache
            .get_or_load_diff_base(base_key, move || async move {
                if let Some(number) = pull_request {
                    let github = match &access_override {
                        Some(access) => Github::new(access.clone()).for_company(&company),
                        None => Github::load()
                            .await
                            .map_err(|error| error.to_string())?
                            .for_company(&company),
                    };
                    base_branch = github
                        .get_pull_request(&repository, number)
                        .await
                        .map_err(|error| error.to_string())?
                        .base_branch;
                }
                let access = match access_override {
                    Some(access) => access,
                    None => Access::for_repository(Some(&company), &repository)
                        .await
                        .map_err(|error| error.to_string())?,
                };
                let published_sha = access
                    .published_branch_sha(&repository, &base_branch)
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(ResolvedDiffBase {
                    base_branch,
                    published_sha,
                })
            })
            .await
            .map_err(|error| DiffFailure::Unobservable(error.into()))?
    };
    let published_sha = resolved_base.published_sha;
    match kind {
        DiffKind::Summary => {
            let fp_path = target.path.clone();
            let fingerprint = tokio::task::spawn_blocking(move || {
                worktree::diff_summary_fingerprint(&fp_path, published_sha)
                    .map_err(|error| error.to_string())
            })
            .await
            .map_err(|error| DiffFailure::Internal(Box::new(error)))?
            .map_err(|error| DiffFailure::Unobservable(error.into()))?;
            let summary_key = DiffSummaryKey {
                worktree_path: target.path.clone(),
                head_sha: fingerprint.head_sha,
                index_stamp: fingerprint.index_stamp,
                config_stamp: fingerprint.config_stamp,
                worktree_config_stamp: fingerprint.worktree_config_stamp,
                published_sha,
            };
            let has_published_commit = fingerprint.has_published_commit;
            let path = target.path;
            let company = target.company;
            let repository = target.repository;
            let files = read_cache
                .get_or_load_diff_summary(summary_key, move || async move {
                    let token = if has_published_commit {
                        None
                    } else {
                        match access_override {
                            Some(access) => access.token().map(str::to_owned),
                            None => Access::for_repository(Some(&company), &repository)
                                .await
                                .map_err(|error| error.to_string())?
                                .token()
                                .map(str::to_owned),
                        }
                    };
                    tokio::task::spawn_blocking(move || {
                        worktree::local_diff_file_count(&path, published_sha, token.as_deref())
                            .map_err(|error| error.to_string())
                    })
                    .await
                    .map_err(|error| error.to_string())?
                })
                .await
                .map_err(|error| DiffFailure::Unobservable(error.into()))?;
            Ok(DiffResponse::Summary(TaskDiffSummaryResponse {
                available: true,
                files,
            }))
        }
        DiffKind::Patch => {
            let check_path = target.path.clone();
            let has_published_commit = tokio::task::spawn_blocking(move || {
                worktree::local_commit_present(&check_path, published_sha)
                    .map_err(|error| error.to_string())
            })
            .await
            .map_err(|error| DiffFailure::Internal(Box::new(error)))?
            .map_err(|error| DiffFailure::Unobservable(error.into()))?;
            let token = if has_published_commit {
                None
            } else {
                match access_override {
                    Some(access) => access.token().map(str::to_owned),
                    None => Access::for_repository(Some(&target.company), &target.repository)
                        .await
                        .map_err(DiffFailure::Unobservable)?
                        .token()
                        .map(str::to_owned),
                }
            };
            let path = target.path;
            tokio::task::spawn_blocking(move || {
                worktree::local_diff_patch(&path, published_sha, token.as_deref())
                    .map(|patch| {
                        DiffResponse::Patch(TaskDiffResponse {
                            available: true,
                            patch,
                            truncated: false,
                        })
                    })
                    .map_err(|error| DiffFailure::Unobservable(error.to_string().into()))
            })
            .await
            .map_err(|error| DiffFailure::Internal(Box::new(error)))?
        }
    }
}

#[cfg(test)]
include!("../../../tests/routes/task_reads.rs");
