//! Database reads for specialist listing and routing.

use rusqlite::params;
use serde::Serialize;
use ts_rs::TS;

use super::{
    definition::SpecialistDefinition,
    routing::{self, RoutingAgent, RoutingDefaults, RoutingRequest, SpecialistRouting},
};
use crate::{
    platform::database::{DatabaseResult, SuplexDatabase},
    profiles::agent_profiles::policy_allows,
    projects::service::Project,
    shared::wire_enum,
    tasks::{
        TaskError,
        control::{HarnessKind, SessionKind},
    },
};

wire_enum! {
    pub enum SpecialistTriggerKind {
        TaskType = "task_type",
        Label = "label",
        IssueComment = "issue_comment",
        Schedule = "schedule",
    }
}

wire_enum! {
    /// `task_creation`: task creation routes on this trigger. `declared`: the
    /// definition declares it, but nothing in Suplex dispatches it yet.
    pub enum SpecialistTriggerDispatch {
        TaskCreation = "task_creation",
        Declared = "declared",
    }
}

/// One trigger of a definition and whether Suplex dispatches it.
#[derive(Clone, Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct SpecialistTriggerStatus {
    pub kind: SpecialistTriggerKind,
    pub value: String,
    pub dispatch: SpecialistTriggerDispatch,
    pub note: String,
}

/// An agent that carries a specialist.
#[derive(Clone, Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct SpecialistAgent {
    pub profile_id: String,
    pub name: String,
    pub role: SessionKind,
    pub archived: bool,
}

#[derive(Clone, Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct SpecialistSummary {
    pub definition: SpecialistDefinition,
    pub agents: Vec<SpecialistAgent>,
    pub triggers: Vec<SpecialistTriggerStatus>,
}

/// `GET /api/specialists` and `GET /api/agent/specialists`.
#[derive(Clone, Debug, Serialize, TS)]
#[ts(export)]
pub struct SpecialistsResponse {
    pub specialists: Vec<SpecialistSummary>,
}

/// How Suplex handles each trigger of a definition today.
pub fn trigger_statuses(definition: &SpecialistDefinition) -> Vec<SpecialistTriggerStatus> {
    let triggers = &definition.triggers;
    let task_types = triggers
        .task_types
        .iter()
        .map(|value| SpecialistTriggerStatus {
            kind: SpecialistTriggerKind::TaskType,
            value: value.clone(),
            dispatch: SpecialistTriggerDispatch::TaskCreation,
            note: "Routes a task created with this task type.".into(),
        });
    let labels = triggers.labels.iter().map(|value| SpecialistTriggerStatus {
        kind: SpecialistTriggerKind::Label,
        value: value.clone(),
        dispatch: SpecialistTriggerDispatch::TaskCreation,
        note: "Routes a task created with this label, and a GitHub trigger rule task for a pull request with this label. Suplex does not watch issue labels.".into(),
    });
    let comments = triggers
        .issue_comments
        .iter()
        .map(|trigger| SpecialistTriggerStatus {
            kind: SpecialistTriggerKind::IssueComment,
            value: format!("{} ({})", trigger.label, trigger.state.as_str()),
            dispatch: SpecialistTriggerDispatch::Declared,
            note: "Declared only. No dispatcher watches issue comments yet. Create the task with this specialist or a task type.".into(),
        });
    let schedules = triggers.schedules.iter().map(|schedule| SpecialistTriggerStatus {
        kind: SpecialistTriggerKind::Schedule,
        value: format!("{} ({})", schedule.name, schedule.cron),
        dispatch: SpecialistTriggerDispatch::Declared,
        note: "Declared only. Suplex has no scheduler yet. The routing inspection matches this schedule name.".into(),
    });
    task_types
        .chain(labels)
        .chain(comments)
        .chain(schedules)
        .collect()
}

struct StoredAgent {
    id: String,
    name: String,
    role: SessionKind,
    specialist_id: Option<String>,
    provider: HarnessKind,
    provider_instance_id: Option<String>,
    archived: bool,
}

fn stored_agents(database: &SuplexDatabase) -> DatabaseResult<Vec<StoredAgent>> {
    let mut statement = database.connection().prepare(
        "SELECT id, name, role, specialist_id, provider, provider_instance_id, archived_at IS NOT NULL FROM suplex_profiles ORDER BY name COLLATE NOCASE, id",
    )?;
    let rows = statement
        .query_map(params![], |row| {
            Ok(StoredAgent {
                id: row.get(0)?,
                name: row.get(1)?,
                role: row.get(2)?,
                specialist_id: row.get(3)?,
                provider: row.get(4)?,
                provider_instance_id: row.get(5)?,
                archived: row.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Every definition with the agents that carry it and its trigger status.
pub fn list(
    database: &SuplexDatabase,
    definitions: &[SpecialistDefinition],
) -> DatabaseResult<SpecialistsResponse> {
    let agents = stored_agents(database)?;
    Ok(SpecialistsResponse {
        specialists: definitions
            .iter()
            .map(|definition| SpecialistSummary {
                agents: agents
                    .iter()
                    .filter(|agent| agent.specialist_id.as_deref() == Some(&definition.id))
                    .map(|agent| SpecialistAgent {
                        profile_id: agent.id.clone(),
                        name: agent.name.clone(),
                        role: agent.role,
                        archived: agent.archived,
                    })
                    .collect(),
                triggers: trigger_statuses(definition),
                definition: definition.clone(),
            })
            .collect(),
    })
}

/// The agents the resolver may route to for this project.
fn routing_agents(
    database: &SuplexDatabase,
    project: &Project,
) -> DatabaseResult<Vec<RoutingAgent>> {
    let antigravity = crate::runtimes::antigravity::cli::enabled();
    Ok(stored_agents(database)?
        .into_iter()
        .map(|agent| RoutingAgent {
            usable: !agent.archived
                && crate::runtimes::antigravity::cli::require_enabled(
                    agent.provider.as_str(),
                    antigravity,
                )
                .is_ok()
                && policy_allows(
                    project.provider_policy.as_ref(),
                    agent.provider,
                    agent.provider_instance_id.as_deref(),
                ),
            profile_id: agent.id,
            name: agent.name,
            role: agent.role,
            specialist_id: agent.specialist_id,
        })
        .collect())
}

/// Route a request for this project against the given definitions. An
/// unknown explicit specialist is a 422.
pub fn route_with(
    database: &SuplexDatabase,
    project: &Project,
    definitions: &[SpecialistDefinition],
    request: &RoutingRequest,
) -> DatabaseResult<SpecialistRouting> {
    let agents = routing_agents(database, project)?;
    let defaults = RoutingDefaults {
        root_profile_id: project.root_profile_id.clone(),
        worker_profile_id: project.worker_profile_id.clone(),
    };
    routing::resolve(definitions, &agents, &defaults, request)
        .map_err(|error| TaskError::new(error.to_string(), 422).into())
}

/// [`route_with`] the built-in definitions.
pub fn route(
    database: &SuplexDatabase,
    project: &Project,
    request: &RoutingRequest,
) -> DatabaseResult<SpecialistRouting> {
    route_with(database, project, super::catalog(), request)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_comment_and_schedule_triggers_are_reported_as_declared() {
        let mut definition = crate::specialists::find("content").unwrap().clone();
        definition
            .triggers
            .schedules
            .push(super::super::definition::ScheduleTrigger {
                name: "weekly".into(),
                cron: "0 9 * * 1".into(),
                description: "Weekly review".into(),
            });
        let statuses = trigger_statuses(&definition);
        let dispatch = |kind| {
            statuses
                .iter()
                .filter(|status| status.kind == kind)
                .map(|status| status.dispatch)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            dispatch(SpecialistTriggerKind::Label),
            [SpecialistTriggerDispatch::TaskCreation]
        );
        assert!(
            dispatch(SpecialistTriggerKind::TaskType)
                .iter()
                .all(|d| *d == SpecialistTriggerDispatch::TaskCreation)
        );
        assert_eq!(
            dispatch(SpecialistTriggerKind::IssueComment),
            [SpecialistTriggerDispatch::Declared]
        );
        assert_eq!(
            dispatch(SpecialistTriggerKind::Schedule),
            [SpecialistTriggerDispatch::Declared]
        );
    }
}
