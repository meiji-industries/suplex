use super::repository_settings::{RepositorySettings, RepositorySettingsField};
use super::{git, provisioning, repository_settings};
use crate::http::{AppState, contracts::typed::projects::RepositoryConnection};
use crate::identity::IdentityError;
use crate::identity::auth::UserRole;
use crate::identity::companies::CompanyStatus;
use crate::projects::ProjectError;
use crate::shared::ids::random_hex_id;
use crate::shared::time::rfc3339_millis;
use std::error::Error;

use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, Row, params};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    http::contracts::typed::projects::{
        self as project_contracts, LocalProjectCreate, ProjectCreateBody, ProjectDeliveryDefaults,
        ProjectExecution, ProjectIntegration, ProjectPatch, ProjectProviderPolicy, ProjectResponse,
    },
    identity::{auth, companies},
    platform::database::{DatabaseResult, SuplexDatabase},
};

use super::git::{Finding, PreparedLocalProject};

fn failure(message: &'static str, status: u16, findings: Vec<Finding>) -> Box<ProjectError> {
    ProjectError::new(message, status, findings).into()
}

fn finding(code: &str, field: &str, message: &str) -> Finding {
    Finding {
        code: code.to_owned(),
        field: field.to_owned(),
        message: message.to_owned(),
    }
}

fn project_id() -> DatabaseResult<String> {
    Ok(format!("project_{}", crate::shared::ids::random_hex(12)?))
}

/// Internal database view. HTTP output still requires the full project
/// integration, execution, provider policy, and response contracts.
#[derive(Clone, Debug)]
pub struct Project {
    pub repository_settings: Option<RepositorySettings>,
    pub integration: Option<ProjectIntegration>,
    pub execution: Option<ProjectExecution>,
    pub id: String,
    pub company_id: String,
    pub name: String,
    pub repository_path: String,
    pub worktree_root: String,
    pub repository: Option<String>,
    pub base_branch: String,
    pub setup_command: String,
    pub verification_command: String,
    pub root_profile_id: String,
    pub worker_profile_id: String,
    pub alt_profile_id: String,
    pub delivery_defaults: ProjectDeliveryDefaults,
    pub provider_policy: Option<ProjectProviderPolicy>,
    pub task_concurrency: Option<i64>,
    pub created_at: String,
    pub updated_at: String,
}

pub fn response_project(project: &Project) -> ProjectResponse {
    ProjectResponse {
        repository_settings: project.repository_settings.clone(),
        integration: project.integration.clone(),
        execution: project.execution.clone(),
        id: project.id.clone(),
        company_id: project.company_id.clone(),
        name: project.name.clone(),
        repository_path: project.repository_path.clone(),
        worktree_root: project.worktree_root.clone(),
        repository: project.repository.clone(),
        base_branch: project.base_branch.clone(),
        setup_command: project.setup_command.clone(),
        verification_command: project.verification_command.clone(),
        root_profile_id: project.root_profile_id.clone(),
        worker_profile_id: project.worker_profile_id.clone(),
        alt_profile_id: project.alt_profile_id.clone(),
        delivery_defaults: project.delivery_defaults,
        provider_policy: project.provider_policy.clone(),
        task_concurrency: project.task_concurrency,
        created_at: project.created_at.clone(),
        updated_at: project.updated_at.clone(),
    }
}

struct StoredProject {
    integration_json: Option<String>,
    execution_json: Option<String>,
    provider_policy_json: Option<String>,
    id: String,
    company_id: String,
    name: String,
    repository_path: String,
    worktree_root: String,
    repository: Option<String>,
    base_branch: String,
    setup_command: String,
    verification_command: String,
    root_profile_id: String,
    worker_profile_id: String,
    alt_profile_id: String,
    delivery_defaults: ProjectDeliveryDefaults,
    task_concurrency: Option<i64>,
    created_at: String,
    updated_at: String,
}

const SELECTION: &str = "SELECT p.integration_json, p.execution_json, p.provider_policy_json, p.id, p.company_id, p.name, p.repository_path, p.worktree_root, p.repository_identity, p.base_branch, p.setup_command, p.verification_command, p.root_profile_id, p.worker_profile_id, p.created_at, p.updated_at, p.alt_profile_id, p.task_concurrency, p.delivery_target, p.run_project_tests, p.visual_evidence FROM suplex_projects p";

fn stored(row: &Row<'_>) -> rusqlite::Result<StoredProject> {
    Ok(StoredProject {
        integration_json: row.get(0)?,
        execution_json: row.get(1)?,
        provider_policy_json: row.get(2)?,
        id: row.get(3)?,
        company_id: row.get(4)?,
        name: row.get(5)?,
        repository_path: row.get(6)?,
        worktree_root: row.get(7)?,
        repository: row.get(8)?,
        base_branch: row.get(9)?,
        setup_command: row.get(10)?,
        verification_command: row.get(11)?,
        root_profile_id: row.get(12)?,
        worker_profile_id: row.get(13)?,
        created_at: row.get(14)?,
        updated_at: row.get(15)?,
        alt_profile_id: row.get(16)?,
        task_concurrency: row.get(17)?,
        delivery_defaults: ProjectDeliveryDefaults {
            delivery_target: row.get(18)?,
            run_project_tests: row.get(19)?,
            visual_evidence: row.get(20)?,
        },
    })
}

fn json_text<T: Serialize>(value: &T) -> DatabaseResult<String> {
    Ok(crate::shared::js_json::stringify(&serde_json::to_value(
        value,
    )?))
}

fn profile_provider(
    database: &SuplexDatabase,
    profile_id: &str,
    role: &str,
) -> DatabaseResult<Option<(String, Option<String>)>> {
    database.connection().query_row(
        "SELECT provider, provider_instance_id FROM suplex_profiles WHERE id = ?1 AND role = ?2 AND archived_at IS NULL",
        params![profile_id, role],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional().map_err(Into::into)
}

fn validate_provider_policy(
    database: &SuplexDatabase,
    policy: &ProjectProviderPolicy,
    root_profile_id: &str,
    worker_profile_id: &str,
    alt_profile_id: &str,
) -> DatabaseResult<()> {
    for instance_id in &policy.allowed_instance_ids {
        let exists: bool = database.connection().query_row(
            "SELECT EXISTS(SELECT 1 FROM suplex_provider_instances WHERE id = ?1)",
            [instance_id],
            |row| row.get(0),
        )?;
        if !exists {
            return Err(failure(
                "Project configuration is invalid",
                422,
                vec![finding(
                    "instance-ineligible",
                    "providerPolicy",
                    "Select an existing provider login",
                )],
            ));
        }
    }
    for (field, role, profile_id) in [
        ("rootProfileId", "root", root_profile_id),
        ("workerProfileId", "worker", worker_profile_id),
        ("altProfileId", "root", alt_profile_id),
    ] {
        let (provider, instance) =
            profile_provider(database, profile_id, role)?.ok_or_else(|| {
                failure(
                    "Project configuration is invalid",
                    422,
                    vec![finding(
                        "profile-ineligible",
                        field,
                        "Select an active profile with the matching role",
                    )],
                )
            })?;
        let allowed = instance.as_ref().map_or_else(
            || {
                policy
                    .allowed_providers
                    .iter()
                    .any(|allowed| allowed.as_str() == provider)
            },
            |instance| policy.allowed_instance_ids.contains(instance),
        );
        if !allowed {
            return Err(failure(
                "Project configuration is invalid",
                422,
                vec![finding(
                    "profile-provider-ineligible",
                    field,
                    "Select an agent with a provider and login allowed by this project",
                )],
            ));
        }
    }
    Ok(())
}

fn stored_contract<T>(
    raw: &str,
    parse: fn(Option<&Value>) -> project_contracts::ContractResult<T>,
) -> DatabaseResult<T> {
    let parsed: Value = serde_json::from_str(raw)?;
    parse(Some(&parsed)).map_err(|error| {
        Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Stored project configuration is invalid: {error:?}"),
        )) as Box<dyn Error + Send + Sync>
    })
}

fn parse_optional<T>(
    raw: Option<String>,
    parse: fn(Option<&Value>) -> project_contracts::ContractResult<T>,
) -> DatabaseResult<Option<T>> {
    raw.filter(|value| !value.is_empty())
        .map(|value| stored_contract(&value, parse))
        .transpose()
}

fn public_project(stored: StoredProject) -> DatabaseResult<Project> {
    let mut project = Project {
        repository_settings: None,
        integration: parse_optional(
            stored.integration_json,
            project_contracts::parse_integration,
        )?,
        execution: parse_optional(stored.execution_json, project_contracts::parse_execution)?,
        id: stored.id,
        company_id: stored.company_id,
        name: stored.name,
        repository_path: stored.repository_path,
        worktree_root: stored.worktree_root,
        repository: stored.repository,
        base_branch: stored.base_branch,
        setup_command: stored.setup_command,
        verification_command: stored.verification_command,
        root_profile_id: stored.root_profile_id,
        worker_profile_id: stored.worker_profile_id,
        alt_profile_id: stored.alt_profile_id,
        delivery_defaults: stored.delivery_defaults,
        provider_policy: parse_optional(
            stored.provider_policy_json,
            project_contracts::parse_provider_policy,
        )?,
        task_concurrency: stored.task_concurrency,
        created_at: stored.created_at,
        updated_at: stored.updated_at,
    };
    repository_settings::overlay(&mut project);
    Ok(project)
}

fn active_role(database: &SuplexDatabase, actor_user_id: &str) -> DatabaseResult<UserRole> {
    database
        .connection()
        .query_row(
            "SELECT role FROM suplex_users WHERE id = ?1 AND status = 'active'",
            [actor_user_id],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| {
            Box::new(IdentityError::auth(
                "Authentication required",
                401,
                "auth_failure",
            )) as _
        })
}

pub fn get(
    database: &SuplexDatabase,
    actor_user_id: &str,
    project_id: &str,
) -> DatabaseResult<Project> {
    let role = active_role(database, actor_user_id)?;
    let sql = if role == UserRole::Admin {
        format!("{SELECTION} WHERE p.id = ?1")
    } else {
        format!(
            "{SELECTION} JOIN suplex_memberships m ON m.company_id = p.company_id WHERE p.id = ?1 AND m.user_id = ?2"
        )
    };
    let result = if role == UserRole::Admin {
        database
            .connection()
            .query_row(&sql, [project_id], stored)
            .optional()?
    } else {
        database
            .connection()
            .query_row(&sql, params![project_id, actor_user_id], stored)
            .optional()?
    };
    public_project(
        result.ok_or_else(|| failure("Not found", 404, vec![]) as Box<dyn Error + Send + Sync>)?,
    )
}

/// `getProjectInCompany`: the caller already holds the company authority.
pub fn get_in_company(
    database: &SuplexDatabase,
    company_id: &str,
    id: &str,
) -> DatabaseResult<Project> {
    let sql = format!("{SELECTION} WHERE p.id = ?1 AND p.company_id = ?2");
    let row = database
        .connection()
        .query_row(&sql, params![id, company_id], stored)
        .optional()?;
    public_project(
        row.ok_or_else(|| failure("Not found", 404, vec![]) as Box<dyn Error + Send + Sync>)?,
    )
}

pub fn list(
    database: &SuplexDatabase,
    actor_user_id: &str,
    company_id: Option<&str>,
) -> DatabaseResult<Vec<Project>> {
    let role = active_role(database, actor_user_id)?;
    if let Some(company_id) = company_id {
        companies::require_company_access(database, actor_user_id, company_id)?;
        return list_company(database, company_id);
    }
    let mut statement = if role == UserRole::Admin {
        database
            .connection()
            .prepare(&format!("{SELECTION} ORDER BY p.name"))?
    } else {
        database.connection().prepare(&format!(
            "{SELECTION} JOIN suplex_memberships m ON m.company_id = p.company_id WHERE m.user_id = ?1 ORDER BY p.name"
        ))?
    };
    let rows = if role == UserRole::Admin {
        statement.query_map([], stored)?
    } else {
        statement.query_map([actor_user_id], stored)?
    }
    .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter().map(public_project).collect()
}

/// One company's projects in the order of the project list, for the list and
/// the sync feed. The caller authorizes.
pub(crate) fn list_company(
    database: &SuplexDatabase,
    company_id: &str,
) -> DatabaseResult<Vec<Project>> {
    let mut statement = database.connection().prepare(&format!(
        "{SELECTION} WHERE p.company_id = ?1 ORDER BY p.name"
    ))?;
    let rows = statement
        .query_map([company_id], stored)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter().map(public_project).collect()
}

#[derive(Serialize)]
pub struct ProviderInstance {
    pub id: String,
    pub provider: String,
    pub label: String,
}

pub fn list_provider_instances(
    database: &SuplexDatabase,
    actor_user_id: &str,
    project_id: &str,
) -> DatabaseResult<Vec<ProviderInstance>> {
    get(database, actor_user_id, project_id)?;
    let mut statement = database.connection().prepare(
        "SELECT id, provider, label FROM suplex_provider_instances ORDER BY provider, label COLLATE NOCASE, id",
    )?;
    Ok(statement
        .query_map([], |row| {
            Ok(ProviderInstance {
                id: row.get(0)?,
                provider: row.get(1)?,
                label: row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

pub struct CreateLocalOptions<'a> {
    pub root_profile_id: &'a str,
    pub worker_profile_id: &'a str,
    pub configuration: Option<&'a ProjectCreateBody>,
    pub now: DateTime<Utc>,
}

pub fn create_local(
    database: &mut SuplexDatabase,
    actor_user_id: &str,
    company_id: &str,
    prepared: &PreparedLocalProject,
    options: CreateLocalOptions<'_>,
) -> DatabaseResult<Project> {
    let root_profile_id = auth::js_trim(options.root_profile_id);
    let worker_profile_id = auth::js_trim(options.worker_profile_id);
    let (integration, execution, delivery_defaults, provider_policy) = match options.configuration {
        Some(ProjectCreateBody::Local(value)) => (
            value.integration.clone(),
            value.execution.clone(),
            value.delivery_defaults.unwrap_or_default(),
            value.provider_policy.clone().flatten(),
        ),
        Some(ProjectCreateBody::ExistingRepository(value)) => (
            value.integration.clone(),
            None,
            ProjectDeliveryDefaults::default(),
            None,
        ),
        Some(ProjectCreateBody::NewRepository(value)) => (
            value.integration.clone(),
            None,
            ProjectDeliveryDefaults::default(),
            None,
        ),
        None => (None, None, ProjectDeliveryDefaults::default(), None),
    };
    let explicit_alt = match options.configuration {
        Some(ProjectCreateBody::Local(value)) => value.alt_profile_id.as_deref(),
        _ => None,
    };
    let alt_profile_id = if let Some(id) = explicit_alt {
        auth::js_trim(id).to_owned()
    } else {
        let alt_default = crate::profiles::defaults::resolve(
            database,
            crate::profiles::defaults::DefaultSlot::Alt,
        )?;
        crate::profiles::agent_profiles::read_profile(database, &alt_default, "root")?
            .filter(|profile| {
                crate::profiles::agent_profiles::allowed_profile(provider_policy.as_ref(), profile)
            })
            .map_or_else(|| root_profile_id.to_owned(), |profile| profile.profile_id)
    };
    let company = companies::require_company_edit(database, actor_user_id, company_id)?;
    if company.status != CompanyStatus::Active {
        return Err(failure(
            "Company is not active",
            409,
            vec![finding(
                "company-inactive",
                "companyId",
                "Project configuration requires an active company",
            )],
        ));
    }
    let id = project_id()?;
    let audit_id = random_hex_id("audit")?;
    let stamp = rfc3339_millis(options.now);
    let integration_json = integration.as_ref().map(json_text).transpose()?;
    let execution_json = execution.as_ref().map(json_text).transpose()?;
    let provider_policy_json = provider_policy.as_ref().map(json_text).transpose()?;
    let result = database.transaction(false, |database| {
        let company = companies::require_company_edit(database, actor_user_id, company_id)?;
        if company.status != CompanyStatus::Active {
            return Err(failure("Company is not active", 409, vec![]));
        }
        crate::billing::require(database, crate::billing::Limit::Projects, options.now)?;
        for (role, profile_id) in [("root", root_profile_id), ("worker", worker_profile_id)] {
            let exists: bool = database.connection().query_row(
                "SELECT EXISTS(SELECT 1 FROM suplex_profiles WHERE id = ?1 AND role = ?2 AND archived_at IS NULL)",
                params![profile_id, role],
                |row| row.get(0),
            )?;
            if !exists {
                return Err(failure(
                    "Project configuration is invalid",
                    422,
                    vec![finding("profile-ineligible", &format!("{role}ProfileId"), "Select an active profile with the matching role")],
                ));
            }
        }
        require_profile(database, "root", &alt_profile_id, "altProfileId")?;
        if let Some(policy) = &provider_policy {
            validate_provider_policy(database, policy, root_profile_id, worker_profile_id, &alt_profile_id)?;
        }
        database.connection().execute(
            "INSERT INTO suplex_projects (id, company_id, name, repository_path, worktree_root, repository_identity, base_branch, setup_command, verification_command, root_profile_id, worker_profile_id, delivery_target, run_project_tests, visual_evidence, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?15)",
            params![id, company_id, prepared.name, prepared.repository_path.to_string_lossy(), prepared.worktree_root.to_string_lossy(), prepared.repository, prepared.base_branch, prepared.setup_command, prepared.verification_command, root_profile_id, worker_profile_id, delivery_defaults.delivery_target.as_str(), delivery_defaults.run_project_tests, delivery_defaults.visual_evidence.as_str(), stamp],
        )?;
        database.connection().execute(
            "UPDATE suplex_projects SET integration_json = ?1, execution_json = ?2, alt_profile_id = ?4 WHERE id = ?3",
            params![integration_json, execution_json, id, alt_profile_id],
        )?;
        crate::identity::audit::record(database, &crate::identity::audit::AuditEvent { id: &audit_id, actor_user_id: Some(actor_user_id), actor_agent_id: None, action: "project_created", target_user_id: None, company_id: Some(company_id), metadata_json: &crate::shared::js_json::stringify(&json!({"projectId": id})), created_at: &stamp })?;
        database.connection().execute(
            "UPDATE suplex_projects SET provider_policy_json = ?1 WHERE id = ?2",
            params![provider_policy_json, id],
        )?;
        Ok(())
    });
    if let Err(error) = result {
        let message = error.to_string();
        let field = if message.contains("suplex_projects.repository_path") {
            Some("repositoryPath")
        } else if message.contains("suplex_projects.worktree_root") {
            Some("worktreeRoot")
        } else if message.contains("suplex_projects.repository_identity") {
            Some("repository")
        } else if message.contains("suplex_projects.company_id")
            && message.contains("suplex_projects.name")
        {
            Some("name")
        } else {
            None
        };
        if let Some(field) = field {
            return Err(failure(
                "Project configuration is invalid",
                409,
                vec![finding(
                    "already-assigned",
                    field,
                    "This coordinate is already assigned to another project",
                )],
            ));
        }
        return Err(error);
    }
    get(database, actor_user_id, &id)
}

fn already_assigned(error: Box<dyn Error + Send + Sync>) -> Box<dyn Error + Send + Sync> {
    let message = error.to_string();
    let field = if message.contains("suplex_projects.repository_path") {
        "repositoryPath"
    } else if message.contains("suplex_projects.worktree_root") {
        "worktreeRoot"
    } else if message.contains("suplex_projects.repository_identity") {
        "repository"
    } else if message.contains("suplex_projects.company_id")
        && message.contains("suplex_projects.name")
    {
        "name"
    } else {
        return error;
    };
    failure(
        "Project configuration is invalid",
        409,
        vec![finding(
            "already-assigned",
            field,
            "This coordinate is already assigned to another project",
        )],
    )
}

fn stored_row(
    database: &SuplexDatabase,
    project_id: &str,
) -> DatabaseResult<Option<StoredProject>> {
    Ok(database
        .connection()
        .query_row(
            &format!("{SELECTION} WHERE p.id = ?1"),
            [project_id],
            stored,
        )
        .optional()?)
}

fn write_delivery_defaults(
    database: &SuplexDatabase,
    project_id: &str,
    defaults: &ProjectDeliveryDefaults,
) -> DatabaseResult<()> {
    database.connection().execute(
        "UPDATE suplex_projects SET delivery_target = ?1, run_project_tests = ?2, visual_evidence = ?3 WHERE id = ?4",
        params![
            defaults.delivery_target.as_str(),
            defaults.run_project_tests,
            defaults.visual_evidence.as_str(),
            project_id
        ],
    )?;
    Ok(())
}

fn require_profile(
    database: &SuplexDatabase,
    role: &str,
    profile_id: &str,
    field: &str,
) -> DatabaseResult<()> {
    if profile_provider(database, profile_id, role)?.is_none() {
        return Err(failure(
            "Project configuration is invalid",
            422,
            vec![finding(
                "profile-ineligible",
                field,
                "Select an active profile with the matching role",
            )],
        ));
    }
    Ok(())
}

fn audit_update(
    database: &SuplexDatabase,
    actor_user_id: &str,
    company_id: &str,
    project_id: &str,
    stamp: &str,
) -> DatabaseResult<()> {
    crate::identity::audit::record(
        database,
        &crate::identity::audit::AuditEvent {
            id: &random_hex_id("audit")?,
            actor_user_id: Some(actor_user_id),
            actor_agent_id: None,
            action: "project_updated",
            target_user_id: None,
            company_id: Some(company_id),
            metadata_json: &crate::shared::js_json::stringify(&json!({"projectId": project_id})),
            created_at: stamp,
        },
    )?;
    Ok(())
}

/// Move a project, with its tasks, moves, triggers, and attachments, to another
/// company. Only an admin can do this, because it changes who can see the
/// project. Moved tasks get new issue numbers in the target company. External
/// agent grants and dependencies on tasks outside the project stay behind.
pub fn transfer(
    database: &mut SuplexDatabase,
    artifact_root: Option<&std::path::Path>,
    actor_user_id: &str,
    project_id: &str,
    target_company_id: &str,
    now: DateTime<Utc>,
) -> DatabaseResult<Project> {
    companies::require_admin(database, actor_user_id)?;
    let from = get(database, actor_user_id, project_id)?.company_id;
    if from == target_company_id {
        return Err(failure(
            "The project is already in this company",
            409,
            vec![],
        ));
    }
    let stamp = rfc3339_millis(now);
    let files = database.transaction(false, |database| {
        require_active_company(database, actor_user_id, target_company_id)?;
        let connection = database.connection();
        connection.execute(
            "DELETE FROM suplex_external_agent_project_grants WHERE project_id = ?1",
            [project_id],
        )?;
        connection.execute(
            "DELETE FROM suplex_task_dependencies WHERE (task_id IN (SELECT id FROM suplex_tasks WHERE project_id = ?1)) <> (depends_on_task_id IN (SELECT id FROM suplex_tasks WHERE project_id = ?1))",
            [project_id],
        )?;
        let mut artifacts = connection.prepare(
            "SELECT id, storage_path FROM suplex_artifacts WHERE company_id = ?1 AND task_id IN (SELECT id FROM suplex_tasks WHERE project_id = ?2)",
        )?;
        let artifacts = artifacts
            .query_map(params![from, project_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut files = Vec::new();
        for (id, old) in artifacts {
            let Some(rest) = old.strip_prefix(&format!("{from}/")) else {
                continue;
            };
            let new = format!("{target_company_id}/{rest}");
            connection.execute(
                "UPDATE suplex_artifacts SET company_id = ?1, storage_path = ?2 WHERE id = ?3",
                params![target_company_id, new, id],
            )?;
            files.push((old, new));
        }
        // Issue numbers are unique per company, so moved tasks take the
        // target company's next numbers in creation order.
        let mut tasks = connection.prepare(
            "SELECT id FROM suplex_tasks WHERE project_id = ?1 ORDER BY created_at, id",
        )?;
        let tasks = tasks
            .query_map([project_id], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        for task_id in tasks {
            connection.execute(
                "UPDATE suplex_tasks SET company_id = ?1, issue_number = (SELECT next_issue_number FROM suplex_companies WHERE id = ?1) WHERE id = ?2",
                params![target_company_id, task_id],
            )?;
            connection.execute(
                "UPDATE suplex_companies SET next_issue_number = next_issue_number + 1 WHERE id = ?1",
                [target_company_id],
            )?;
        }
        for table in [
            "suplex_moves",
            "suplex_move_runs",
            "suplex_github_trigger_rules",
            "suplex_github_trigger_dispatches",
        ] {
            connection.execute(
                &format!("UPDATE {table} SET company_id = ?1 WHERE project_id = ?2"),
                params![target_company_id, project_id],
            )?;
        }
        connection
            .execute(
                "UPDATE suplex_projects SET company_id = ?1, updated_at = ?2 WHERE id = ?3",
                params![target_company_id, stamp, project_id],
            )
            .map_err(|error| already_assigned(error.into()))?;
        let metadata = crate::shared::js_json::stringify(
            &json!({"projectId": project_id, "fromCompanyId": from, "toCompanyId": target_company_id}),
        );
        for company_id in [from.as_str(), target_company_id] {
            crate::identity::audit::record(
                database,
                &crate::identity::audit::AuditEvent {
                    id: &random_hex_id("audit")?,
                    actor_user_id: Some(actor_user_id),
                    actor_agent_id: None,
                    action: "project_transferred",
                    target_user_id: None,
                    company_id: Some(company_id),
                    metadata_json: &metadata,
                    created_at: &stamp,
                },
            )?;
        }
        Ok(files)
    })?;
    // Attachment files live under their company's folder. A file that is
    // already at its new path was moved by an earlier attempt.
    if let Some(root) = artifact_root {
        for (old, new) in files {
            let (old, new) = (root.join(old), root.join(new));
            if let Some(parent) = new.parent() {
                std::os::unix::fs::DirBuilderExt::mode(
                    std::fs::DirBuilder::new().recursive(true),
                    0o700,
                )
                .create(parent)?;
            }
            if let Err(error) = std::fs::rename(&old, &new)
                && !new.exists()
            {
                return Err(error.into());
            }
        }
    }
    get(database, actor_user_id, project_id)
}

fn require_active_company(
    database: &SuplexDatabase,
    actor_user_id: &str,
    company_id: &str,
) -> DatabaseResult<()> {
    if companies::require_company_edit(database, actor_user_id, company_id)?.status
        != CompanyStatus::Active
    {
        return Err(failure("Company is not active", 409, vec![]));
    }
    Ok(())
}

/// TypeScript `updateProject`: a full configuration replaces the project. The
/// caller has already checked the paths, Git, and the repository host.
pub fn update_local(
    database: &mut SuplexDatabase,
    actor_user_id: &str,
    existing: &Project,
    prepared: &PreparedLocalProject,
    body: &LocalProjectCreate,
    now: DateTime<Utc>,
) -> DatabaseResult<Project> {
    let root = auth::js_trim(&body.root_profile_id);
    let worker = auth::js_trim(&body.worker_profile_id);
    let alt = body
        .alt_profile_id
        .as_deref()
        .map_or(existing.alt_profile_id.as_str(), auth::js_trim);
    let stamp = rfc3339_millis(now);
    let company_id = existing.company_id.as_str();
    let project_id = existing.id.as_str();
    database
        .transaction(false, |database| {
            require_active_company(database, actor_user_id, company_id)?;
            require_profile(database, "root", root, "rootProfileId")?;
            require_profile(database, "worker", worker, "workerProfileId")?;
            require_profile(database, "root", alt, "altProfileId")?;
            let stored = stored_row(database, project_id)?;
            let provider_policy_json = match &body.provider_policy {
                None => stored.as_ref().and_then(|row| row.provider_policy_json.clone()),
                Some(None) => None,
                Some(Some(policy)) => Some(json_text(policy)?),
            };
            if let Some(policy) = &provider_policy_json {
                let policy = stored_contract(policy, project_contracts::parse_provider_policy)?;
                validate_provider_policy(database, &policy, root, worker, alt)?;
                for instance_id in &policy.allowed_instance_ids {
                    let exists: bool = database.connection().query_row(
                        "SELECT EXISTS(SELECT 1 FROM suplex_provider_instances WHERE id = ?1)",
                        [instance_id],
                        |row| row.get(0),
                    )?;
                    if !exists {
                        return Err(failure(
                            "Project configuration is invalid",
                            422,
                            vec![finding(
                                "instance-ineligible",
                                "providerPolicy",
                                "Select an existing provider login",
                            )],
                        ));
                    }
                }
            }
            let Some(stored) = stored.filter(|row| row.company_id == company_id) else {
                return Err(failure("Not found", 404, vec![]));
            };
            reject_repository_replacement(&stored.repository_path, body)?;
            database.connection().execute(
                "UPDATE suplex_projects SET name = ?1, repository_path = ?2, worktree_root = ?3, repository_identity = ?4, base_branch = ?5, setup_command = ?6, verification_command = ?7, root_profile_id = ?8, worker_profile_id = ?9, updated_at = ?10 WHERE id = ?11",
                params![prepared.name, prepared.repository_path.to_string_lossy(), prepared.worktree_root.to_string_lossy(), prepared.repository, prepared.base_branch, prepared.setup_command, prepared.verification_command, root, worker, stamp, project_id],
            )?;
            let integration_json = match &body.integration {
                Some(integration) => Some(json_text(integration)?),
                None => stored.integration_json,
            };
            let execution_json = match &body.execution {
                Some(execution) => Some(json_text(execution)?),
                None => stored.execution_json,
            };
            database.connection().execute(
                "UPDATE suplex_projects SET integration_json = ?1, execution_json = ?2, alt_profile_id = ?4 WHERE id = ?3",
                params![integration_json, execution_json, project_id, alt],
            )?;
            if let Some(defaults) = &body.delivery_defaults {
                write_delivery_defaults(database, project_id, defaults)?;
            }
            audit_update(database, actor_user_id, company_id, project_id, &stamp)?;
            database.connection().execute(
                "UPDATE suplex_projects SET provider_policy_json = ?1 WHERE id = ?2",
                params![provider_policy_json, project_id],
            )?;
            Ok(())
        })
        .map_err(already_assigned)?;
    get(database, actor_user_id, project_id)
}

/// A patch merged over the stored project, before any repository check.
pub struct PatchPlan {
    pub candidate: Project,
    pub findings: Vec<Finding>,
    pub repository_changed: bool,
    pub remote_changed: bool,
}

pub fn plan_patch(existing: &Project, patch: &ProjectPatch) -> PatchPlan {
    let mut candidate = existing.clone();
    for (field, value) in [
        (&mut candidate.repository_path, &patch.repository_path),
        (&mut candidate.worktree_root, &patch.worktree_root),
        (&mut candidate.base_branch, &patch.base_branch),
    ] {
        if let Some(value) = value {
            field.clone_from(value);
        }
    }
    if patch.repository.is_some() {
        candidate.repository.clone_from(&patch.repository);
    }
    if patch.integration.is_some() {
        candidate.integration.clone_from(&patch.integration);
    }
    let mut findings = Vec::new();
    if patch
        .name
        .as_deref()
        .is_some_and(|name| !super::git::valid_name(auth::js_trim(name)))
    {
        findings.push(finding("invalid-name", "name", "Project name is invalid"));
    }
    for (field, command) in [
        ("setupCommand", &patch.setup_command),
        ("verificationCommand", &patch.verification_command),
    ] {
        if command
            .as_deref()
            .is_some_and(|command| !super::git::valid_command(command))
        {
            findings.push(finding(
                "unapproved-command",
                field,
                "Command must be a single non-empty line without secrets",
            ));
        }
    }
    let connection = |integration: Option<&ProjectIntegration>| {
        integration.map_or_else(
            || json!({"kind": "github"}),
            |integration| serde_json::to_value(&integration.repository).unwrap_or_default(),
        )
    };
    let connection_changed = patch.integration.is_some()
        && connection(patch.integration.as_ref()) != connection(existing.integration.as_ref());
    let path_changed = patch
        .repository_path
        .as_ref()
        .is_some_and(|path| *path != existing.repository_path);
    let identity_changed = patch.repository.as_deref().is_some_and(|repository| {
        Some(auth::js_trim(repository).to_lowercase()) != existing.repository
    });
    let repository_changed = path_changed
        || patch
            .worktree_root
            .as_ref()
            .is_some_and(|root| *root != existing.worktree_root)
        || identity_changed
        || patch
            .base_branch
            .as_deref()
            .is_some_and(|branch| auth::js_trim(branch) != existing.base_branch)
        || connection_changed;
    PatchPlan {
        candidate,
        findings,
        repository_changed,
        remote_changed: path_changed || identity_changed || connection_changed,
    }
}

/// TypeScript `validatePatchedRepository`.
pub async fn validate_patched_repository(
    github: &super::git::Github,
    roots: (&std::path::Path, &std::path::Path),
    candidate: &Project,
    validate_worktree_write: bool,
    validate_remote: bool,
) -> (String, String, Vec<Finding>) {
    use super::git as checks;
    let repository =
        checks::canonical_directory(&candidate.repository_path, roots.0, "repositoryPath");
    let worktree = checks::canonical_directory(&candidate.worktree_root, roots.1, "worktreeRoot");
    let mut findings = Vec::new();
    for result in [&repository, &worktree] {
        if let Err(errors) = result {
            findings.extend(errors.iter().cloned());
        }
    }
    if let (Ok(repository), Ok(worktree)) = (&repository, &worktree)
        && (checks::within_root(repository, worktree) || checks::within_root(worktree, repository))
    {
        findings.push(finding(
            "worktree-separation",
            "worktreeRoot",
            "Worktree root must be separate from the repository",
        ));
    }
    let identity = candidate
        .repository
        .as_deref()
        .map(|repository| auth::js_trim(repository).to_lowercase())
        .unwrap_or_default();
    let base_branch = auth::js_trim(&candidate.base_branch);
    if !checks::valid_repository(&identity) {
        findings.push(finding(
            "repository-identity",
            "repository",
            "Repository must use owner/name identity without credentials",
        ));
    }
    if !checks::valid_branch(base_branch) {
        findings.push(finding(
            "unsafe-branch",
            "baseBranch",
            "Base branch is unsafe",
        ));
    }
    if checks::secret_shaped(&identity) || checks::secret_shaped(&candidate.base_branch) {
        findings.push(finding(
            "secret-shaped-value",
            "configuration",
            "Secret-shaped configuration values are not accepted",
        ));
    }
    if validate_worktree_write
        && let Ok(worktree) = &worktree
        && !checks::writable(worktree)
    {
        findings.push(finding(
            "worktree-unwritable",
            "worktreeRoot",
            "Worktree root must be writable",
        ));
    }
    let absolute = |raw: &str| std::path::absolute(raw).unwrap_or_else(|_| raw.into());
    let repository_path = repository.unwrap_or_else(|_| absolute(&candidate.repository_path));
    let worktree_root = worktree.unwrap_or_else(|_| absolute(&candidate.worktree_root));
    let bitbucket = matches!(
        candidate
            .integration
            .as_ref()
            .map(|integration| &integration.repository),
        Some(project_contracts::RepositoryConnection::Bitbucket { .. })
    );
    let mut access = None;
    if findings.is_empty() {
        let host = if bitbucket { "bitbucket" } else { "github" };
        access = if bitbucket {
            None
        } else {
            github.repository_access(&identity).await.ok()
        };
        match checks::inspect_with(access.as_ref(), &repository_path, base_branch, host).await {
            Err(errors) => findings.extend(errors),
            Ok(inspection) => {
                if inspection.canonical_path != repository_path {
                    findings.push(finding(
                        "repository-path-mismatch",
                        "repositoryPath",
                        "Repository path is not canonical",
                    ));
                }
                if inspection.base_sha.is_empty() {
                    findings.push(finding(
                        "branch-unavailable",
                        "baseBranch",
                        "Configured branches must resolve to commits",
                    ));
                }
                if bitbucket {
                    if inspection.remote_repository != identity {
                        findings.push(finding(
                            "repository-mismatch",
                            "repository",
                            "Local origin does not match configured repository identity",
                        ));
                    }
                } else if let Err(error) =
                    checks::verify_origin(access.as_ref(), &inspection.remote_repository, &identity)
                        .await
                {
                    findings.push(error);
                }
            }
        }
    }
    if validate_remote && findings.is_empty() {
        let verified = if bitbucket {
            let connection = &candidate
                .integration
                .as_ref()
                .expect("Bitbucket integration")
                .repository;
            let client = crate::integrations::bitbucket::BitbucketClient::new(
                &serde_json::to_value(connection).expect("repository connection serializes"),
            );
            verify_bitbucket(&client, &identity).await
        } else {
            checks::verify_github(access.as_ref(), &identity).await
        };
        if let Err(error) = verified {
            findings.push(error);
        }
    }
    (
        repository_path.to_string_lossy().into_owned(),
        worktree_root.to_string_lossy().into_owned(),
        findings,
    )
}

fn reject_repository_settings(
    repository_path: &str,
    changes: &[(RepositorySettingsField, bool)],
) -> DatabaseResult<()> {
    let Some((settings, _)) = repository_settings::read(repository_path) else {
        return Ok(());
    };
    let message = "The repository settings file provides this value. Edit .suplex/settings.toml in the repository.";
    let findings = changes
        .iter()
        .filter(|(field, present)| *present && settings.fields.contains(field))
        .map(|(field, _)| {
            let name = match field {
                RepositorySettingsField::SetupCommand => "setupCommand",
                RepositorySettingsField::VerificationCommand => "verificationCommand",
                RepositorySettingsField::TaskConcurrency => "taskConcurrency",
                RepositorySettingsField::Instructions => "execution.instructions",
            };
            finding("repository-settings", name, message)
        })
        .collect::<Vec<_>>();
    if findings.is_empty() {
        Ok(())
    } else {
        Err(failure(message, 422, findings))
    }
}

fn reject_repository_replacement(
    repository_path: &str,
    body: &LocalProjectCreate,
) -> DatabaseResult<()> {
    reject_repository_settings(
        repository_path,
        &[
            (RepositorySettingsField::SetupCommand, true),
            (RepositorySettingsField::VerificationCommand, true),
            (
                RepositorySettingsField::Instructions,
                body.execution.is_some(),
            ),
        ],
    )
}

fn reject_repository_patch(repository_path: &str, patch: &ProjectPatch) -> DatabaseResult<()> {
    use RepositorySettingsField::*;
    reject_repository_settings(
        repository_path,
        &[
            (SetupCommand, patch.setup_command.is_some()),
            (VerificationCommand, patch.verification_command.is_some()),
            (TaskConcurrency, patch.task_concurrency.is_some()),
            (
                Instructions,
                patch
                    .execution
                    .as_ref()
                    .is_some_and(|execution| execution.contains_key("instructions")),
            ),
        ],
    )
}

/// TypeScript `patchProject` after its repository checks: write only the
/// fields the caller sent.
pub fn apply_patch(
    database: &mut SuplexDatabase,
    actor_user_id: &str,
    existing: &Project,
    patch: &ProjectPatch,
    (repository_path, worktree_root): (&str, &str),
    now: DateTime<Utc>,
) -> DatabaseResult<Project> {
    let stamp = rfc3339_millis(now);
    let company_id = existing.company_id.as_str();
    let project_id = existing.id.as_str();
    database
        .transaction(false, |database| {
            require_active_company(database, actor_user_id, company_id)?;
            let Some(stored) =
                stored_row(database, project_id)?.filter(|row| row.company_id == company_id)
            else {
                return Err(failure("Not found", 404, vec![]));
            };
            reject_repository_patch(&stored.repository_path, patch)?;
            let update = |column: &str, value: Option<String>| -> DatabaseResult<()> {
                database.connection().execute(
                    &format!("UPDATE suplex_projects SET {column} = ?1 WHERE id = ?2"),
                    params![value, project_id],
                )?;
                Ok(())
            };
            let trimmed = |value: &Option<String>| {
                value
                    .as_deref()
                    .map(|value| auth::js_trim(value).to_owned())
            };
            if patch.name.is_some() {
                update("name", trimmed(&patch.name))?;
            }
            if patch.repository_path.is_some() {
                update("repository_path", Some(repository_path.to_owned()))?;
            }
            if patch.worktree_root.is_some() {
                update("worktree_root", Some(worktree_root.to_owned()))?;
            }
            if patch.repository.is_some() {
                update(
                    "repository_identity",
                    trimmed(&patch.repository).map(|value| value.to_lowercase()),
                )?;
            }
            if patch.base_branch.is_some() {
                update("base_branch", trimmed(&patch.base_branch))?;
            }
            if patch.setup_command.is_some() {
                update("setup_command", trimmed(&patch.setup_command))?;
            }
            if patch.verification_command.is_some() {
                update("verification_command", trimmed(&patch.verification_command))?;
            }
            if let Some(integration) = &patch.integration {
                update("integration_json", Some(json_text(integration)?))?;
            }
            if let Some(limit) = patch.task_concurrency {
                database.connection().execute(
                    "UPDATE suplex_projects SET task_concurrency = ?1 WHERE id = ?2",
                    params![limit, project_id],
                )?;
            }
            if let Some(changes) = &patch.execution {
                let mut execution = match &stored.execution_json {
                    Some(raw) if !raw.is_empty() => serde_json::from_str(raw)?,
                    _ => serde_json::Map::new(),
                };
                execution.extend(changes.clone());
                let execution = project_contracts::parse_execution(Some(&Value::Object(execution)))
                    .map_err(|error| format!("Project execution is invalid: {error:?}"))?;
                update("execution_json", Some(json_text(&execution)?))?;
            }
            if let Some(defaults) = &patch.delivery_defaults {
                write_delivery_defaults(database, project_id, defaults)?;
            }
            if patch.root_profile_id.is_some()
                || patch.alt_profile_id.is_some()
                || patch.worker_profile_id.is_some()
                || patch.provider_policy.is_some()
            {
                patch_agent_configuration(database, &stored, patch)?;
            }
            update("updated_at", Some(stamp.clone()))?;
            audit_update(database, actor_user_id, company_id, project_id, &stamp)
        })
        .map_err(already_assigned)?;
    get(database, actor_user_id, project_id)
}

fn patch_agent_configuration(
    database: &SuplexDatabase,
    stored: &StoredProject,
    patch: &ProjectPatch,
) -> DatabaseResult<()> {
    write_agent_configuration(
        database,
        stored,
        AgentSelection {
            root: patch.root_profile_id.as_deref(),
            worker: patch.worker_profile_id.as_deref(),
            alt: patch.alt_profile_id.as_deref(),
        },
        patch.provider_policy.as_ref(),
    )
}

/// The default agents a Project > Agents write names. An omitted agent keeps its stored ID.
#[derive(Clone, Copy, Default)]
pub struct AgentSelection<'a> {
    pub root: Option<&'a str>,
    pub worker: Option<&'a str>,
    pub alt: Option<&'a str>,
}

/// The Project > Agents rules: each agent is active and has its role, and the
/// project's provider policy allows it.
fn write_agent_configuration(
    database: &SuplexDatabase,
    stored: &StoredProject,
    selection: AgentSelection<'_>,
    policy_patch: Option<&Option<ProjectProviderPolicy>>,
) -> DatabaseResult<()> {
    let root = selection
        .root
        .map_or(stored.root_profile_id.as_str(), auth::js_trim);
    let worker = selection
        .worker
        .map_or(stored.worker_profile_id.as_str(), auth::js_trim);
    let alt = selection
        .alt
        .map_or(stored.alt_profile_id.as_str(), auth::js_trim);
    require_profile(database, "root", alt, "altProfileId")?;
    require_profile(database, "root", root, "rootProfileId")?;
    require_profile(database, "worker", worker, "workerProfileId")?;
    let provider_policy = match policy_patch {
        Some(policy) => policy.clone(),
        None => parse_optional(
            stored.provider_policy_json.clone(),
            project_contracts::parse_provider_policy,
        )?,
    };
    if let Some(policy) = &provider_policy {
        validate_provider_policy(database, policy, root, worker, alt)?;
    }
    let connection = database.connection();
    if selection.root.is_some() || selection.alt.is_some() {
        connection.execute(
            "UPDATE suplex_projects SET root_profile_id = ?1, alt_profile_id = ?2 WHERE id = ?3",
            params![root, alt, stored.id],
        )?;
    }
    if selection.worker.is_some() {
        connection.execute(
            "UPDATE suplex_projects SET worker_profile_id = ?1 WHERE id = ?2",
            params![worker, stored.id],
        )?;
    }
    if policy_patch.is_some() {
        connection.execute(
            "UPDATE suplex_projects SET provider_policy_json = ?1 WHERE id = ?2",
            params![
                provider_policy.as_ref().map(json_text).transpose()?,
                stored.id
            ],
        )?;
    }
    Ok(())
}

/// A paired agent's Project > Agents write. The caller checks the agent's
/// grants. `expected_updated_at` is the project's `updatedAt` the agent read;
/// `None` means another write changed the project after that read.
pub fn set_agents_from_agent(
    database: &mut SuplexDatabase,
    agent_id: &str,
    company_id: &str,
    project_id: &str,
    selection: AgentSelection<'_>,
    expected_updated_at: &str,
    now: DateTime<Utc>,
) -> DatabaseResult<Option<Project>> {
    let stamp = rfc3339_millis(now);
    let written = database.transaction(true, |database| {
        let Some(stored) =
            stored_row(database, project_id)?.filter(|row| row.company_id == company_id)
        else {
            return Err(failure("Not found", 404, vec![]));
        };
        if stored.updated_at != expected_updated_at {
            return Ok(false);
        }
        write_agent_configuration(database, &stored, selection, None)?;
        database.connection().execute(
            "UPDATE suplex_projects SET updated_at = ?1 WHERE id = ?2",
            params![stamp, project_id],
        )?;
        crate::identity::audit::record(
            database,
            &crate::identity::audit::AuditEvent {
                id: &random_hex_id("audit")?,
                actor_user_id: None,
                actor_agent_id: Some(agent_id),
                action: "project_updated",
                target_user_id: None,
                company_id: Some(company_id),
                metadata_json: &crate::shared::js_json::stringify(
                    &json!({"projectId": project_id}),
                ),
                created_at: &stamp,
            },
        )?;
        Ok(true)
    })?;
    if !written {
        return Ok(None);
    }
    get_in_company(database, company_id, project_id).map(Some)
}

/// A paired agent's project delivery-defaults write. The caller checks its
/// separate administrator grant before this revision-checked update.
pub fn set_delivery_defaults_from_agent(
    database: &mut SuplexDatabase,
    agent_id: &str,
    company_id: &str,
    project_id: &str,
    defaults: &ProjectDeliveryDefaults,
    expected_updated_at: &str,
    now: DateTime<Utc>,
) -> DatabaseResult<Option<Project>> {
    let stamp = rfc3339_millis(now);
    let written = database.transaction(true, |database| {
        let Some(stored) =
            stored_row(database, project_id)?.filter(|row| row.company_id == company_id)
        else {
            return Err(failure("Not found", 404, vec![]));
        };
        if stored.updated_at != expected_updated_at {
            return Ok(false);
        }
        write_delivery_defaults(database, project_id, defaults)?;
        database.connection().execute(
            "UPDATE suplex_projects SET updated_at = ?1 WHERE id = ?2",
            params![stamp, project_id],
        )?;
        crate::identity::audit::record(
            database,
            &crate::identity::audit::AuditEvent {
                id: &random_hex_id("audit")?,
                actor_user_id: None,
                actor_agent_id: Some(agent_id),
                action: "project_updated",
                target_user_id: None,
                company_id: Some(company_id),
                metadata_json: &crate::shared::js_json::stringify(
                    &json!({"projectId": project_id}),
                ),
                created_at: &stamp,
            },
        )?;
        Ok(true)
    })?;
    if !written {
        return Ok(None);
    }
    get_in_company(database, company_id, project_id).map(Some)
}

fn repository_connection(body: &ProjectCreateBody) -> Option<&RepositoryConnection> {
    match body {
        ProjectCreateBody::Local(value) => value.integration.as_ref(),
        ProjectCreateBody::ExistingRepository(value) => value.integration.as_ref(),
        ProjectCreateBody::NewRepository(value) => value.integration.as_ref(),
    }
    .map(|integration| &integration.repository)
}
fn repository_host(connection: Option<&RepositoryConnection>) -> &'static str {
    if matches!(connection, Some(RepositoryConnection::Bitbucket { .. })) {
        "bitbucket"
    } else {
        "github"
    }
}
async fn verify_bitbucket(
    client: &crate::integrations::bitbucket::BitbucketClient,
    identity: &str,
) -> Result<(), Finding> {
    let (_, href) = client.repository(identity).await.map_err(|_| {
        finding(
            "github-repository-unavailable",
            "repository",
            "GitHub repository identity could not be verified",
        )
    })?;
    let url = url::Url::parse(&href).map_err(|_| {
        finding(
            "provider-host",
            "repository",
            "GitHub provider returned a URL outside github.com",
        )
    })?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url
            .path()
            .trim_end_matches('/')
            .trim_end_matches(".git")
            .trim_start_matches('/')
            .to_lowercase()
            != identity
    {
        return Err(finding(
            "provider-path",
            "repository",
            "GitHub provider URL does not match configured repository identity",
        ));
    }
    Ok(())
}
async fn prepare_local_project(
    github: &git::Github,
    roots: &crate::http::ProjectRoots,
    input: &git::LocalProjectInput<'_>,
    connection: Option<&RepositoryConnection>,
) -> Result<PreparedLocalProject, Vec<Finding>> {
    let prepared = git::prepare_local_project(
        github,
        &roots.repositories,
        &roots.worktrees,
        input,
        repository_host(connection),
    )
    .await?;
    if let Some(connection @ RepositoryConnection::Bitbucket { .. }) = connection {
        let client = crate::integrations::bitbucket::BitbucketClient::new(
            &serde_json::to_value(connection).expect("repository connection serializes"),
        );
        verify_bitbucket(&client, &prepared.repository)
            .await
            .map_err(|error| vec![error])?;
    }
    Ok(prepared)
}

pub async fn create_project(
    state: &crate::http::AppState,
    roots: &crate::http::ProjectRoots,
    user_id: &str,
    company_id: &str,
    body: &ProjectCreateBody,
) -> DatabaseResult<Project> {
    match body {
        ProjectCreateBody::ExistingRepository(value) => {
            create_from_repository(
                state,
                roots,
                user_id,
                company_id,
                body,
                &value.repository_url,
                value.base_branch.as_deref(),
            )
            .await
        }
        ProjectCreateBody::NewRepository(value) => {
            create_with_new_repository(
                state,
                roots,
                user_id,
                company_id,
                body,
                &value.repository_name,
                value.base_branch.as_deref(),
            )
            .await
        }
        ProjectCreateBody::Local(value) => {
            let fields = [
                value.name.clone(),
                value.repository_path.clone(),
                value.worktree_root.clone(),
                value.repository.clone(),
                value.base_branch.clone(),
                value.setup_command.clone(),
                value.verification_command.clone(),
                value.root_profile_id.clone(),
                value.worker_profile_id.clone(),
            ];
            finish_local_project(state, roots, user_id, company_id, body, &fields).await
        }
    }
}

pub(crate) fn admit_configuration(
    database: &SuplexDatabase,
    user_id: &str,
    company_id: &str,
) -> DatabaseResult<()> {
    let company = companies::require_company_edit(database, user_id, company_id)?;
    if company.status != CompanyStatus::Active {
        return Err(ProjectError::new(
            "Company is not active",
            409,
            vec![finding(
                "company-inactive",
                "companyId",
                "Project configuration requires an active company",
            )],
        )
        .into());
    }
    Ok(())
}

async fn finish_local_project(
    state: &AppState,
    roots: &crate::http::ProjectRoots,
    user_id: &str,
    company_id: &str,
    body: &ProjectCreateBody,
    fields: &[String; 9],
) -> DatabaseResult<Project> {
    let input = git::LocalProjectInput {
        name: &fields[0],
        repository_path: &fields[1],
        worktree_root: &fields[2],
        repository: &fields[3],
        base_branch: &fields[4],
        setup_command: &fields[5],
        verification_command: &fields[6],
    };
    let prepared = prepare_local_project(
        &state.project_github.for_company(company_id),
        roots,
        &input,
        repository_connection(body),
    )
    .await
    .map_err(|findings| ProjectError::new("Project configuration is invalid", 422, findings))?;
    commit_local(
        state,
        user_id,
        company_id,
        &prepared,
        Some(body),
        (&fields[7], &fields[8]),
    )
    .await
}

/// The plan's project limit is decided again inside the commit transaction.
async fn commit_local(
    state: &AppState,
    user_id: &str,
    company_id: &str,
    prepared: &PreparedLocalProject,
    configuration: Option<&ProjectCreateBody>,
    (root_profile_id, worker_profile_id): (&str, &str),
) -> DatabaseResult<Project> {
    state.with_database(|database| {
        create_local(
            database,
            user_id,
            company_id,
            prepared,
            CreateLocalOptions {
                root_profile_id,
                worker_profile_id,
                configuration,
                now: Utc::now(),
            },
        )
    })
}

async fn create_from_repository(
    state: &AppState,
    roots: &crate::http::ProjectRoots,
    user_id: &str,
    company_id: &str,
    body: &ProjectCreateBody,
    raw_url: &str,
    requested_base_branch: Option<&str>,
) -> DatabaseResult<Project> {
    let Some(coordinate) = git::repository_coordinate(raw_url) else {
        return Err(ProjectError::new("Repository URL is invalid", 422, Vec::new()).into());
    };
    if coordinate.host != repository_host(repository_connection(body)) {
        return Err(ProjectError::new(
            "Select the repository host and its credentials",
            422,
            Vec::new(),
        )
        .into());
    }
    let base_branch = requested_base_branch.unwrap_or("main").to_owned();
    create_coordinate(
        state,
        roots,
        user_id,
        company_id,
        body,
        coordinate,
        base_branch,
    )
    .await
}

async fn create_coordinate(
    state: &AppState,
    roots: &crate::http::ProjectRoots,
    user_id: &str,
    company_id: &str,
    body: &ProjectCreateBody,
    coordinate: git::Coordinate,
    base_branch: String,
) -> DatabaseResult<Project> {
    let mut parts = coordinate.repository.split('/');
    let owner = parts.next().expect("validated coordinate owner");
    let name = parts.next().expect("validated coordinate name");
    let repository_path = roots.repositories.join(owner).join(name);
    let worktree_root = roots.worktrees.join(owner).join(name);
    if let Err(error) = provisioning::ensure(
        &state.project_github.for_company(company_id),
        &coordinate.clone_url,
        &coordinate.repository,
        &repository_path,
        &worktree_root,
    )
    .await
    {
        return Err(Box::new(error));
    }
    let (setup, verification) = provisioning::infer_commands(&repository_path);
    let (root_profile_id, worker_profile_id) =
        state.with_database(|database| -> DatabaseResult<_> {
            use crate::profiles::defaults::{DefaultSlot, resolve};
            Ok((
                resolve(database, DefaultSlot::Root)?,
                resolve(database, DefaultSlot::Worker)?,
            ))
        })?;
    let fields = [
        coordinate.name,
        repository_path.to_string_lossy().into_owned(),
        worktree_root.to_string_lossy().into_owned(),
        coordinate.repository,
        base_branch,
        setup,
        verification,
        root_profile_id,
        worker_profile_id,
    ];
    finish_local_project(state, roots, user_id, company_id, body, &fields).await
}

async fn create_with_new_repository(
    state: &AppState,
    roots: &crate::http::ProjectRoots,
    user_id: &str,
    company_id: &str,
    body: &ProjectCreateBody,
    repository_name: &str,
    requested_base_branch: Option<&str>,
) -> DatabaseResult<Project> {
    let mut parts = repository_name.trim().split('/');
    let first = parts.next().unwrap_or_default();
    let second = parts.next();
    let bitbucket = repository_host(repository_connection(body)) == "bitbucket";
    let owner = if second.is_some() {
        first.to_owned()
    } else if bitbucket {
        String::new()
    } else {
        match provisioning::github_owners(&state.project_github).await {
            Ok(owners) => owners.into_iter().next().unwrap_or_default(),
            Err(error) => return Err(Box::new(error)),
        }
    };
    if owner.is_empty() {
        return Err(ProjectError::Rejected {
            message: "Repository name is invalid",
            status: 422,
            findings: vec![git::Finding {
                code: "repository-name".to_owned(),
                field: "repositoryName".to_owned(),
                message: "Use workspace/name for a Bitbucket repository".to_owned(),
            }],
        }
        .into());
    }
    let name = second.unwrap_or(first);
    let coordinate = git::repository_coordinate(&format!(
        "https://{}/{owner}/{name}",
        if bitbucket {
            "bitbucket.org"
        } else {
            "github.com"
        }
    ));
    let base_branch = requested_base_branch.unwrap_or("main").to_owned();
    let Some(coordinate) = coordinate.filter(|_| git::valid_branch(&base_branch)) else {
        return Err(ProjectError::Rejected {
            message: "Repository name is invalid",
            status: 422,
            findings: vec![git::Finding {
                code: "repository-name".to_owned(),
                field: "repositoryName".to_owned(),
                message: "Use letters, numbers, dots, dashes, and underscores".to_owned(),
            }],
        }
        .into());
    };
    let mut parts = coordinate.repository.split('/');
    let owner = parts.next().expect("validated coordinate owner");
    let name = parts.next().expect("validated coordinate name");
    let repository_path = roots.repositories.join(owner).join(name);
    if let Err(error) = provisioning::create(
        &state.project_github.for_company(company_id),
        &coordinate,
        &coordinate.clone_url,
        &repository_path,
        &base_branch,
        repository_connection(body),
    )
    .await
    {
        return Err(Box::new(error));
    }
    create_coordinate(
        state,
        roots,
        user_id,
        company_id,
        body,
        coordinate,
        base_branch,
    )
    .await
}

pub async fn replace_project(
    state: &AppState,
    roots: &crate::http::ProjectRoots,
    user_id: &str,
    existing: &Project,
    body: &project_contracts::LocalProjectCreate,
) -> DatabaseResult<Project> {
    reject_repository_replacement(&existing.repository_path, body)?;
    let integration = body.integration.as_ref().or(existing.integration.as_ref());
    let input = git::LocalProjectInput {
        name: &body.name,
        repository_path: &body.repository_path,
        worktree_root: &body.worktree_root,
        repository: &body.repository,
        base_branch: &body.base_branch,
        setup_command: &body.setup_command,
        verification_command: &body.verification_command,
    };
    let prepared = match prepare_local_project(
        &state.project_github.for_company(&existing.company_id),
        roots,
        &input,
        integration.map(|integration| &integration.repository),
    )
    .await
    {
        Ok(prepared) => prepared,
        Err(findings) => {
            return Err(
                ProjectError::new("Project configuration is invalid", 422, findings).into(),
            );
        }
    };
    state.with_database(|database| {
        update_local(database, user_id, existing, &prepared, body, Utc::now())
    })
}

pub async fn patch_project(
    state: &AppState,
    roots: &crate::http::ProjectRoots,
    user_id: &str,
    existing: &Project,
    patch: &project_contracts::ProjectPatch,
) -> DatabaseResult<Project> {
    reject_repository_patch(&existing.repository_path, patch)?;
    let plan = plan_patch(existing, patch);
    let mut findings = plan.findings;
    let mut paths = (
        plan.candidate.repository_path.clone(),
        plan.candidate.worktree_root.clone(),
    );
    if plan.repository_changed {
        let (repository_path, worktree_root, errors) = validate_patched_repository(
            &state.project_github.for_company(&existing.company_id),
            (&roots.repositories, &roots.worktrees),
            &plan.candidate,
            patch.worktree_root.is_some(),
            plan.remote_changed,
        )
        .await;
        paths = (repository_path, worktree_root);
        findings.extend(errors);
    }
    if !findings.is_empty() {
        return Err(ProjectError::new("Project configuration is invalid", 422, findings).into());
    }
    state.with_database(|database| {
        apply_patch(
            database,
            user_id,
            existing,
            patch,
            (&paths.0, &paths.1),
            Utc::now(),
        )
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::platform::database::OpenMode;

    use super::*;

    fn create_local_default(
        database: &mut SuplexDatabase,
        actor_user_id: &str,
        company_id: &str,
        prepared: &PreparedLocalProject,
        root_profile_id: &str,
        worker_profile_id: &str,
        now: DateTime<Utc>,
    ) -> DatabaseResult<Project> {
        create_local(
            database,
            actor_user_id,
            company_id,
            prepared,
            CreateLocalOptions {
                root_profile_id,
                worker_profile_id,
                configuration: None,
                now,
            },
        )
    }

    #[test]
    fn repository_settings_reject_full_replacement_without_a_cached_observation() {
        let root = std::env::temp_dir().join(random_hex_id("repository_replacement").unwrap());
        std::fs::create_dir_all(root.join(".suplex")).unwrap();
        std::fs::write(
            root.join(repository_settings::PATH),
            "[scripts]\nsetup = 'install'",
        )
        .unwrap();
        let ProjectCreateBody::Local(body) = local_configuration(json!({})) else {
            panic!("expected local configuration");
        };
        let error = reject_repository_replacement(root.to_str().unwrap(), &body).unwrap_err();
        let error = error.downcast_ref::<ProjectError>().unwrap();
        assert_eq!(error.status(), 422);
        assert_eq!(error.findings()[0].code, "repository-settings");
        assert_eq!(error.findings()[0].field, "setupCommand");
        std::fs::remove_file(root.join(repository_settings::PATH)).unwrap();
        assert!(reject_repository_replacement(root.to_str().unwrap(), &body).is_ok());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn bitbucket_repository_validation_uses_provider_identity_and_reports_access_failures() {
        use crate::integrations::bitbucket::BitbucketClient;
        use axum::{
            Json, Router, extract::Path, http::StatusCode, response::IntoResponse, routing::get,
        };
        let app = Router::new().route("/2.0/repositories/team/{name}", get(|Path(name): Path<String>| async move {
            if name == "denied" { return StatusCode::FORBIDDEN.into_response(); }
            let path = if name == "wrong_path" { "other" } else { &name };
            Json(json!({"full_name":format!("team/{name}"),"links":{"html":{"href":format!("https://bitbucket.org/team/{path}")}}})).into_response()
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        // This credential name belongs only to this test.
        unsafe { std::env::set_var("SUPLEX_P3_BITBUCKET_VALIDATION_TOKEN", "fixture") };
        let client = BitbucketClient::with_origin(
            &json!({"tokenEnvironment":"SUPLEX_P3_BITBUCKET_VALIDATION_TOKEN"}),
            &origin,
        );
        verify_bitbucket(&client, "team/repo").await.unwrap();
        assert_eq!(
            verify_bitbucket(&client, "team/wrong_path")
                .await
                .unwrap_err()
                .code,
            "provider-path"
        );
        assert_eq!(
            verify_bitbucket(&client, "team/denied")
                .await
                .unwrap_err()
                .code,
            "github-repository-unavailable"
        );
        use git::fixtures::{github_checkout, temporary};
        let root = temporary("suplex-bitbucket-project");
        let local = root.join("repo");
        let bare = root.join("bare");
        let checkout = github_checkout(&local, &bare, "team/repo");
        let origin = "https://bitbucket.org/team/repo.git";
        checkout.remote_set_url("origin", origin).unwrap();
        checkout
            .config()
            .unwrap()
            .set_str(&format!("url.file://{}.insteadOf", bare.display()), origin)
            .unwrap();
        let worktrees = root.join("worktrees");
        std::fs::create_dir_all(&worktrees).unwrap();
        let input = git::LocalProjectInput {
            name: "Bitbucket",
            repository_path: local.to_str().unwrap(),
            worktree_root: worktrees.to_str().unwrap(),
            repository: "team/repo",
            base_branch: "main",
            setup_command: "true",
            verification_command: "true",
        };
        let github = git::Github::default();
        let prepared = git::prepare_local_project(&github, &root, &root, &input, "bitbucket")
            .await
            .unwrap();
        assert_eq!(prepared.repository, "team/repo");
        let roots = crate::http::ProjectRoots {
            repositories: root.clone(),
            worktrees: root.clone(),
        };
        let connection = serde_json::from_value(
            json!({"kind":"bitbucket", "tokenEnvironment":"SUPLEX_P3_BITBUCKET_MISSING_TOKEN"}),
        )
        .unwrap();
        let findings = prepare_local_project(&github, &roots, &input, Some(&connection))
            .await
            .unwrap_err();
        assert_eq!(findings[0].code, "github-repository-unavailable");
        drop(checkout);
        std::fs::remove_dir_all(root).unwrap();
        server.abort();
    }

    fn local_configuration(fields: Value) -> ProjectCreateBody {
        let mut base = json!({
            "name":"Local repository",
            "repositoryPath":"/tmp/project-local-repository",
            "worktreeRoot":"/tmp/project-local-worktrees",
            "repository":"owner/local",
            "baseBranch":"main",
            "setupCommand":"pnpm install",
            "verificationCommand":"pnpm test",
            "rootProfileId":"profile_native_root",
            "workerProfileId":"profile_native_worker"
        });
        base.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        serde_json::from_value(base).unwrap()
    }

    #[test]
    fn local_create_audits_once_and_reads_follow_live_membership() {
        let filename = std::env::temp_dir().join(format!(
            "{}.sqlite",
            random_hex_id("suplex_project").unwrap()
        ));
        let mut database = SuplexDatabase::open(&filename, OpenMode::Migrate).unwrap();
        crate::billing::tests::grant_pro(&database);
        let now = DateTime::parse_from_rfc3339("2026-09-24T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let admin = auth::development_sign_in(&mut database, now).unwrap().user;
        let company =
            companies::create_company(&mut database, &admin.id, "Local projects", now).unwrap();
        database.connection().execute(
            "INSERT INTO suplex_users (id, display_name, username, role, status, created_at, updated_at, identity_version) VALUES ('project_member', 'Member', 'user_v1_project_member', 'member', 'active', ?1, ?1, 1)",
            [now.to_rfc3339()],
        ).unwrap();
        let prepared = PreparedLocalProject {
            name: "Local repository".to_owned(),
            repository_path: PathBuf::from("/tmp/project-local-repository"),
            worktree_root: PathBuf::from("/tmp/project-local-worktrees"),
            repository: "owner/local".to_owned(),
            base_branch: "main".to_owned(),
            setup_command: "pnpm install".to_owned(),
            verification_command: "pnpm test".to_owned(),
        };
        let configured = local_configuration(
            json!({"integration":{"repository":{"kind":"github"}},"execution":{"instructions":"Build"},"deliveryDefaults":{"deliveryTarget":"local_worktree","runProjectTests":false},"providerPolicy":null}),
        );
        let created = create_local(
            &mut database,
            &admin.id,
            &company.id,
            &prepared,
            CreateLocalOptions {
                root_profile_id: " profile_native_root ",
                worker_profile_id: " profile_native_worker ",
                configuration: Some(&configured),
                now,
            },
        )
        .unwrap();
        assert!(created.id.starts_with("project_"));
        assert_eq!(created.alt_profile_id, "profile_native_independent");
        assert_eq!(created.id.len(), 32);
        assert_eq!(created.repository.as_deref(), Some("owner/local"));
        assert_eq!(created.root_profile_id, "profile_native_root");
        assert_eq!(
            serde_json::to_value(created.integration.as_ref().unwrap()).unwrap(),
            json!({"repository":{"kind":"github"},"tracker":null})
        );
        assert!(created.execution.unwrap().instructions == "Build");
        assert_eq!(
            serde_json::to_value(created.delivery_defaults).unwrap(),
            json!({"deliveryTarget":"local_worktree","runProjectTests":false,"visualEvidence":"off"})
        );
        assert_eq!(
            list(&database, &admin.id, Some(&company.id)).unwrap().len(),
            1
        );
        assert!(list(&database, "project_member", None).unwrap().is_empty());
        assert_eq!(
            get(&database, "project_member", &created.id)
                .unwrap_err()
                .downcast_ref::<ProjectError>()
                .unwrap()
                .status(),
            404
        );
        database.connection().execute(
            "INSERT INTO suplex_memberships (user_id, company_id, created_at) VALUES ('project_member', ?1, ?2)",
            params![company.id, now.to_rfc3339()],
        ).unwrap();
        assert_eq!(list(&database, "project_member", None).unwrap().len(), 1);
        assert_eq!(
            get(&database, "project_member", &created.id).unwrap().id,
            created.id
        );
        let missing_instance = local_configuration(
            json!({"providerPolicy":{"allowedProviders":[],"allowedInstanceIds":["missing_instance"]}}),
        );
        let rejected_instance = create_local(
            &mut database,
            &admin.id,
            &company.id,
            &prepared,
            CreateLocalOptions {
                root_profile_id: "profile_native_root",
                worker_profile_id: "profile_native_worker",
                configuration: Some(&missing_instance),
                now,
            },
        )
        .unwrap_err();
        let rejected_instance = rejected_instance.downcast_ref::<ProjectError>().unwrap();
        assert_eq!(rejected_instance.status(), 422);
        assert_eq!(rejected_instance.findings()[0].code, "instance-ineligible");
        let duplicate = create_local_default(
            &mut database,
            &admin.id,
            &company.id,
            &prepared,
            "profile_native_root",
            "profile_native_worker",
            now,
        )
        .unwrap_err();
        assert_eq!(
            duplicate.downcast_ref::<ProjectError>().unwrap().status(),
            409
        );
        let rejected_profile = create_local_default(
            &mut database,
            &admin.id,
            &company.id,
            &prepared,
            "missing_root",
            "profile_native_worker",
            now,
        )
        .unwrap_err();
        assert_eq!(
            rejected_profile
                .downcast_ref::<ProjectError>()
                .unwrap()
                .status(),
            422
        );
        let audit: String = database
            .connection()
            .query_row(
                "SELECT metadata_json FROM suplex_audit_events WHERE action = 'project_created'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(audit, format!("{{\"projectId\":\"{}\"}}", created.id));
        let audit_count: i64 = database
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM suplex_audit_events WHERE action = 'project_created'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(audit_count, 1);
        let count: i64 = database
            .connection()
            .query_row("SELECT COUNT(*) FROM suplex_projects", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
        database
            .connection()
            .execute(
                "UPDATE suplex_companies SET status = 'paused' WHERE id = ?1",
                [&company.id],
            )
            .unwrap();
        assert_eq!(
            create_local_default(
                &mut database,
                &admin.id,
                &company.id,
                &prepared,
                "profile_native_root",
                "profile_native_worker",
                now,
            )
            .unwrap_err()
            .downcast_ref::<ProjectError>()
            .unwrap()
            .status(),
            409
        );
        database
            .connection()
            .execute(
                "DELETE FROM suplex_memberships WHERE user_id = 'project_member'",
                [],
            )
            .unwrap();
        assert_eq!(
            get(&database, "project_member", &created.id)
                .unwrap_err()
                .downcast_ref::<ProjectError>()
                .unwrap()
                .status(),
            404
        );
        drop(database);
        let _ = std::fs::remove_file(&filename);
        let _ = std::fs::remove_file(filename.with_extension("sqlite-wal"));
        let _ = std::fs::remove_file(filename.with_extension("sqlite-shm"));
    }

    #[test]
    fn new_projects_copy_the_stored_defaults_and_existing_projects_keep_theirs() {
        use crate::profiles::agent_profiles::{self, ProfileInput};
        use crate::profiles::defaults::{self, DefaultSlot};
        let filename = std::env::temp_dir().join(format!(
            "{}.sqlite",
            random_hex_id("suplex_project_defaults").unwrap()
        ));
        let mut database = SuplexDatabase::open(&filename, OpenMode::Migrate).unwrap();
        crate::billing::tests::grant_pro(&database);
        let now = DateTime::parse_from_rfc3339("2026-09-24T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let admin = auth::development_sign_in(&mut database, now).unwrap().user;
        let company =
            companies::create_company(&mut database, &admin.id, "Project defaults", now).unwrap();
        let mut agent = |name: &str, role: &str, provider: &str| {
            let input = ProfileInput {
                name: name.to_owned(),
                role: role.to_owned(),
                avatar_seed: "0123456789abcdef0123456789abcdef".to_owned(),
                provider: provider.to_owned(),
                model: "model".to_owned(),
                reasoning_level: "medium".to_owned(),
                service_tier: "default".to_owned(),
                provider_instance_id: None,
            };
            agent_profiles::create(&mut database, &admin.id, &input, now)
                .unwrap()
                .id
        };
        let alt = agent("Spare Coordinator", "root", "claude-code");
        let worker = agent("Spare Worker", "worker", "codex");
        let prepared = |slug: &str| PreparedLocalProject {
            name: format!("Project {slug}"),
            repository_path: PathBuf::from(format!("/tmp/project-defaults-{slug}")),
            worktree_root: PathBuf::from(format!("/tmp/project-defaults-{slug}-worktrees")),
            repository: format!("owner/{slug}"),
            base_branch: "main".to_owned(),
            setup_command: String::new(),
            verification_command: String::new(),
        };
        let unchanged = create_local_default(
            &mut database,
            &admin.id,
            &company.id,
            &prepared("seeded"),
            "profile_native_root",
            "profile_native_worker",
            now,
        )
        .unwrap();
        assert_eq!(unchanged.alt_profile_id, "profile_native_independent");

        defaults::set(&mut database, &admin.id, &alt, DefaultSlot::Alt, now).unwrap();
        defaults::set(&mut database, &admin.id, &worker, DefaultSlot::Worker, now).unwrap();
        let worker_default = defaults::resolve(&database, DefaultSlot::Worker).unwrap();
        let stored = create_local_default(
            &mut database,
            &admin.id,
            &company.id,
            &prepared("stored"),
            "profile_native_root",
            &worker_default,
            now,
        )
        .unwrap();
        assert_eq!(
            (
                stored.alt_profile_id.as_str(),
                stored.worker_profile_id.as_str()
            ),
            (alt.as_str(), worker.as_str())
        );
        // A provider policy that does not allow the stored Alt Coordinator gives the project's Coordinator.
        let restricted = local_configuration(
            json!({"providerPolicy":{"allowedProviders":["codex"],"allowedInstanceIds":[]}}),
        );
        let fallback = create_local(
            &mut database,
            &admin.id,
            &company.id,
            &prepared("restricted"),
            CreateLocalOptions {
                root_profile_id: "profile_native_root",
                worker_profile_id: &worker,
                configuration: Some(&restricted),
                now,
            },
        )
        .unwrap();
        assert_eq!(fallback.alt_profile_id, "profile_native_root");

        let reread = get(&database, &admin.id, &unchanged.id).unwrap();
        assert_eq!(
            (
                reread.root_profile_id.as_str(),
                reread.alt_profile_id.as_str(),
                reread.worker_profile_id.as_str()
            ),
            (
                "profile_native_root",
                "profile_native_independent",
                "profile_native_worker"
            )
        );
        drop(database);
        let _ = std::fs::remove_file(&filename);
        let _ = std::fs::remove_file(filename.with_extension("sqlite-wal"));
        let _ = std::fs::remove_file(filename.with_extension("sqlite-shm"));
    }

    #[test]
    fn stored_configuration_contracts_normalize_defaults_and_unknown_fields() {
        let filename = std::env::temp_dir().join(format!(
            "{}.sqlite",
            random_hex_id("suplex_project_json").unwrap()
        ));
        let mut database = SuplexDatabase::open(&filename, OpenMode::Migrate).unwrap();
        let now = DateTime::parse_from_rfc3339("2026-09-24T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let admin = auth::development_sign_in(&mut database, now).unwrap().user;
        let company =
            companies::create_company(&mut database, &admin.id, "Stored JSON", now).unwrap();
        let prepared = PreparedLocalProject {
            name: "Local repository".to_owned(),
            repository_path: PathBuf::from("/tmp/project-json-repository"),
            worktree_root: PathBuf::from("/tmp/project-json-worktrees"),
            repository: "owner/json".to_owned(),
            base_branch: "main".to_owned(),
            setup_command: String::new(),
            verification_command: String::new(),
        };
        let created = create_local_default(
            &mut database,
            &admin.id,
            &company.id,
            &prepared,
            "profile_native_root",
            "profile_native_worker",
            now,
        )
        .unwrap();
        database.connection().execute(
            r#"UPDATE suplex_projects SET integration_json = '{}', execution_json = '{"instructions":"Build","mcp":[{"name":"context7","transport":{"type":"http","url":"https://example.test/mcp","extra":true},"grants":{"root":[],"advisor":[],"worker":[],"extra":true},"extra":true}]}', provider_policy_json = '{"allowedProviders":["codex"],"allowedInstanceIds":["instance_a"]}' WHERE id = ?1"#,
            [&created.id],
        ).unwrap();
        let normalized = get(&database, &admin.id, &created.id).unwrap();
        let response = serde_json::to_value(response_project(&normalized)).unwrap();
        assert_eq!(response["execution"]["instructions"], "Build");
        assert_eq!(
            response["deliveryDefaults"],
            json!({"deliveryTarget":"pull_request_draft","runProjectTests":true,"visualEvidence":"off"})
        );
        assert_eq!(response["execution"]["skillDirectories"], json!([]));
        assert!(!response.to_string().contains("extra"));
        assert_eq!(
            serde_json::to_value(normalized.integration.as_ref().unwrap()).unwrap(),
            json!({"repository":{"kind":"github"},"tracker":null})
        );
        let execution = serde_json::to_value(normalized.execution.as_ref().unwrap()).unwrap();
        assert_eq!(execution["instructions"], "Build");
        assert!(!execution.to_string().contains("extra"));
        assert_eq!(execution["skillDirectories"], json!([]));
        assert_eq!(
            serde_json::to_value(normalized.provider_policy.as_ref().unwrap()).unwrap(),
            json!({"allowedProviders":["codex"],"allowedInstanceIds":["instance_a"]})
        );
        assert_eq!(
            normalized.delivery_defaults,
            ProjectDeliveryDefaults::default()
        );
        database.connection().execute(
            "UPDATE suplex_projects SET execution_json = '{\"environment\":{\"PATH\":\"x\"}}' WHERE id = ?1",
            [&created.id],
        ).unwrap();
        assert!(get(&database, &admin.id, &created.id).is_err());
        database
            .connection()
            .execute(
                "UPDATE suplex_projects SET execution_json = '{bad' WHERE id = ?1",
                [&created.id],
            )
            .unwrap();
        assert!(get(&database, &admin.id, &created.id).is_err());
        drop(database);
        let _ = std::fs::remove_file(&filename);
        let _ = std::fs::remove_file(filename.with_extension("sqlite-wal"));
        let _ = std::fs::remove_file(filename.with_extension("sqlite-shm"));
    }

    #[tokio::test]
    async fn the_project_limit_follows_the_plan_confirmed_at_commit() {
        use crate::billing::tests::{fixture, pro_plan};
        let f = fixture().await;
        let commit = |slug: String| {
            let f = &f;
            async move {
                let prepared = PreparedLocalProject {
                    name: format!("Project {slug}"),
                    repository_path: PathBuf::from(format!("/tmp/suplex-quota-{slug}")),
                    worktree_root: PathBuf::from(format!("/tmp/suplex-quota-{slug}-worktrees")),
                    repository: format!("acme/{slug}"),
                    base_branch: "main".to_owned(),
                    setup_command: String::new(),
                    verification_command: String::new(),
                };
                commit_local(
                    &f.state,
                    &f.admin_id,
                    &f.company_id,
                    &prepared,
                    None,
                    ("profile_native_root", "profile_native_worker"),
                )
                .await
            }
        };
        let code = |error: Box<dyn Error + Send + Sync>| crate::shared::public_failure(error).code;
        commit("1".into()).await.unwrap();
        commit("2".into()).await.unwrap();
        let refused = crate::shared::public_failure(commit("3".into()).await.unwrap_err());
        assert_eq!(refused.code, Some("project_limit_reached"));
        assert_eq!(
            refused.message,
            "Free includes 2 projects. Select Pro in Settings > Billing."
        );
        f.fake
            .with(|hosted| hosted.respond("/v1/plan", 200, pro_plan()));
        crate::billing::observe(&f.state, crate::billing::Limit::Projects).await;
        for slug in 3..=25 {
            commit(slug.to_string()).await.unwrap();
        }
        assert_eq!(
            code(commit("26".into()).await.unwrap_err()),
            Some("project_limit_reached")
        );
    }
}
