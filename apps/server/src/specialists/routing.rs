//! The pure specialist resolver.
//!
//! Precedence, first match wins:
//! 1. `explicit`: the request names a specialist.
//! 2. `agent`: a requested Worker, then a requested Coordinator, carries a specialist.
//! 3. `label`: a request label is one of the definition's labels.
//! 4. `task_type`: the request task type is one of the definition's task types.
//! 5. `schedule`: the request schedule name is one of the definition's schedules.
//!
//! Tiers 3 to 5 consider only a definition that an active agent allowed by
//! the project carries: a built-in definition takes no work until someone
//! attaches it. Inside one tier, the definition with more matching values
//! wins; then the lower id in byte order. Labels compare without ASCII case.
//!
//! For each role, a requested agent wins. Otherwise an agent that carries the
//! specialist runs it: the project default when it carries it, then the first
//! by name without case and then id. Otherwise the project default runs it.

use serde::Serialize;
use ts_rs::TS;

use super::definition::SpecialistDefinition;
use crate::shared::wire_enum;
use crate::tasks::control::SessionKind;

wire_enum! {
    /// Why a specialist applies to a task.
    pub enum SpecialistMatchKind {
        Explicit = "explicit",
        Agent = "agent",
        Label = "label",
        TaskType = "task_type",
        Schedule = "schedule",
    }
}

wire_enum! {
    /// Why an agent runs a role of the task.
    pub enum RoutedAgentSource {
        Requested = "requested",
        Specialist = "specialist",
        ProjectDefault = "project_default",
    }
}

/// An agent profile as the resolver sees it.
#[derive(Clone, Debug)]
pub struct RoutingAgent {
    pub profile_id: String,
    pub name: String,
    pub role: SessionKind,
    pub specialist_id: Option<String>,
    /// Active and allowed by the project's provider policy.
    pub usable: bool,
}

/// What the task asks for.
#[derive(Clone, Debug, Default)]
pub struct RoutingRequest {
    pub specialist_id: Option<String>,
    pub task_type: Option<String>,
    pub labels: Vec<String>,
    pub schedule: Option<String>,
    pub root_profile_id: Option<String>,
    pub worker_profile_id: Option<String>,
}

/// The project's default agents.
#[derive(Clone, Debug)]
pub struct RoutingDefaults {
    pub root_profile_id: String,
    pub worker_profile_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct RoutedAgent {
    pub profile_id: String,
    pub source: RoutedAgentSource,
}

/// Each definition, and why it matched or did not.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct SpecialistCandidate {
    pub specialist_id: String,
    pub name: String,
    pub matched: bool,
    pub reason: String,
    /// Usable agents that carry this specialist.
    pub agent_ids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct RoutedSpecialist {
    pub id: String,
    pub name: String,
    pub matched_by: SpecialistMatchKind,
}

/// The result of routing one request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct SpecialistRouting {
    pub specialist: Option<RoutedSpecialist>,
    pub reason: String,
    pub coordinator: RoutedAgent,
    pub worker: RoutedAgent,
    pub candidates: Vec<SpecialistCandidate>,
}

/// The request names a specialist that no definition has.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("The selected specialist does not exist")]
pub struct UnknownSpecialist;

fn carriers<'a>(agents: &'a [RoutingAgent], id: &str) -> Vec<&'a RoutingAgent> {
    agents
        .iter()
        .filter(|agent| agent.usable && agent.specialist_id.as_deref() == Some(id))
        .collect()
}

fn matches(values: &[String], requested: &[String], case_insensitive: bool) -> Vec<String> {
    values
        .iter()
        .filter(|value| {
            requested.iter().any(|candidate| {
                if case_insensitive {
                    candidate.eq_ignore_ascii_case(value)
                } else {
                    candidate == *value
                }
            })
        })
        .cloned()
        .collect()
}

/// The values of one trigger kind that this request matches.
fn tier_matches(
    kind: SpecialistMatchKind,
    definition: &SpecialistDefinition,
    request: &RoutingRequest,
) -> Vec<String> {
    let one = |value: &Option<String>| value.iter().cloned().collect::<Vec<_>>();
    match kind {
        SpecialistMatchKind::Label => matches(&definition.triggers.labels, &request.labels, true),
        SpecialistMatchKind::TaskType => matches(
            &definition.triggers.task_types,
            &one(&request.task_type),
            false,
        ),
        SpecialistMatchKind::Schedule => {
            let names = definition
                .triggers
                .schedules
                .iter()
                .map(|schedule| schedule.name.clone())
                .collect::<Vec<_>>();
            matches(&names, &one(&request.schedule), false)
        }
        SpecialistMatchKind::Explicit | SpecialistMatchKind::Agent => Vec::new(),
    }
}

fn kind_text(kind: SpecialistMatchKind) -> &'static str {
    match kind {
        SpecialistMatchKind::Label => "label",
        SpecialistMatchKind::TaskType => "task type",
        SpecialistMatchKind::Schedule => "schedule",
        SpecialistMatchKind::Explicit => "request",
        SpecialistMatchKind::Agent => "agent",
    }
}

fn agent_for(
    role: SessionKind,
    requested: Option<&String>,
    default_id: &str,
    specialist: Option<&str>,
    agents: &[RoutingAgent],
) -> RoutedAgent {
    if let Some(id) = requested {
        return RoutedAgent {
            profile_id: id.clone(),
            source: RoutedAgentSource::Requested,
        };
    }
    if let Some(specialist) = specialist {
        let mut carrying = carriers(agents, specialist)
            .into_iter()
            .filter(|agent| agent.role == role)
            .collect::<Vec<_>>();
        carrying.sort_by(|a, b| {
            (a.profile_id != default_id)
                .cmp(&(b.profile_id != default_id))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.profile_id.cmp(&b.profile_id))
        });
        if let Some(agent) = carrying.first() {
            return RoutedAgent {
                profile_id: agent.profile_id.clone(),
                source: RoutedAgentSource::Specialist,
            };
        }
    }
    RoutedAgent {
        profile_id: default_id.to_owned(),
        source: RoutedAgentSource::ProjectDefault,
    }
}

/// Route one request. An unknown explicit specialist is an error; anything
/// else without a match routes no specialist, as before specialists existed.
pub fn resolve(
    definitions: &[SpecialistDefinition],
    agents: &[RoutingAgent],
    defaults: &RoutingDefaults,
    request: &RoutingRequest,
) -> Result<SpecialistRouting, UnknownSpecialist> {
    let by_id = |id: &str| definitions.iter().find(|definition| definition.id == id);
    let mut chosen: Option<(&SpecialistDefinition, SpecialistMatchKind, String)> = None;
    if let Some(id) = &request.specialist_id {
        let definition = by_id(id).ok_or(UnknownSpecialist)?;
        chosen = Some((
            definition,
            SpecialistMatchKind::Explicit,
            format!("The request names {}.", definition.name),
        ));
    }
    if chosen.is_none() {
        let requested = [
            (&request.worker_profile_id, "Worker"),
            (&request.root_profile_id, "Coordinator"),
        ];
        chosen = requested.into_iter().find_map(|(id, role)| {
            let agent = agents
                .iter()
                .find(|agent| Some(&agent.profile_id) == id.as_ref())?;
            let definition = by_id(agent.specialist_id.as_deref()?)?;
            Some((
                definition,
                SpecialistMatchKind::Agent,
                format!(
                    "The requested {role} {} carries {}.",
                    agent.name, definition.name
                ),
            ))
        });
    }
    if chosen.is_none() {
        for kind in [
            SpecialistMatchKind::Label,
            SpecialistMatchKind::TaskType,
            SpecialistMatchKind::Schedule,
        ] {
            let mut ranked = definitions
                .iter()
                .filter(|definition| !carriers(agents, &definition.id).is_empty())
                .map(|definition| (definition, tier_matches(kind, definition, request)))
                .filter(|(_, matched)| !matched.is_empty())
                .collect::<Vec<_>>();
            ranked.sort_by(|(a, a_matched), (b, b_matched)| {
                b_matched
                    .len()
                    .cmp(&a_matched.len())
                    .then_with(|| a.id.cmp(&b.id))
            });
            if let Some((definition, matched)) = ranked.first() {
                chosen = Some((
                    definition,
                    kind,
                    format!(
                        "The {} {} matches {}.",
                        kind_text(kind),
                        matched.join(", "),
                        definition.name
                    ),
                ));
                break;
            }
        }
    }
    let candidates = definitions
        .iter()
        .map(|definition| {
            let agent_ids = carriers(agents, &definition.id)
                .iter()
                .map(|agent| agent.profile_id.clone())
                .collect::<Vec<_>>();
            let (matched, reason) = match &chosen {
                Some((winner, _, reason)) if winner.id == definition.id => (true, reason.clone()),
                _ => (
                    false,
                    non_match(definition, request, &agent_ids, chosen.as_ref()),
                ),
            };
            SpecialistCandidate {
                specialist_id: definition.id.clone(),
                name: definition.name.clone(),
                matched,
                reason,
                agent_ids,
            }
        })
        .collect();
    let specialist_id = chosen
        .as_ref()
        .map(|(definition, _, _)| definition.id.as_str());
    let coordinator = agent_for(
        SessionKind::Root,
        request.root_profile_id.as_ref(),
        &defaults.root_profile_id,
        specialist_id,
        agents,
    );
    let worker = agent_for(
        SessionKind::Worker,
        request.worker_profile_id.as_ref(),
        &defaults.worker_profile_id,
        specialist_id,
        agents,
    );
    Ok(SpecialistRouting {
        reason: chosen.as_ref().map_or_else(
            || "No specialist matches. The task runs as a general task.".to_owned(),
            |(_, _, reason)| reason.clone(),
        ),
        specialist: chosen.map(|(definition, kind, _)| RoutedSpecialist {
            id: definition.id.clone(),
            name: definition.name.clone(),
            matched_by: kind,
        }),
        coordinator,
        worker,
        candidates,
    })
}

fn non_match(
    definition: &SpecialistDefinition,
    request: &RoutingRequest,
    agent_ids: &[String],
    chosen: Option<&(&SpecialistDefinition, SpecialistMatchKind, String)>,
) -> String {
    let matched = [
        SpecialistMatchKind::Label,
        SpecialistMatchKind::TaskType,
        SpecialistMatchKind::Schedule,
    ]
    .into_iter()
    .find_map(|kind| {
        let values = tier_matches(kind, definition, request);
        (!values.is_empty()).then_some((kind, values))
    });
    match (matched, chosen) {
        (Some((kind, values)), _) if agent_ids.is_empty() => format!(
            "The {} {} matches, but no active agent carries this specialist.",
            kind_text(kind),
            values.join(", ")
        ),
        (Some(_), Some((winner, kind, _))) => format!(
            "It matches, but {} wins by {} precedence or tie-break.",
            winner.name,
            kind_text(*kind)
        ),
        (None, Some((winner, kind, _)))
            if matches!(
                kind,
                SpecialistMatchKind::Explicit | SpecialistMatchKind::Agent
            ) =>
        {
            format!("{} was chosen by {}.", winner.name, kind_text(*kind))
        }
        _ => "No requested task type, label, or schedule matches its triggers.".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn definition(id: &str, labels: &[&str], task_types: &[&str]) -> SpecialistDefinition {
        let mut definition = crate::specialists::find("content").unwrap().clone();
        definition.id = id.into();
        definition.name = format!("{id} specialist");
        definition.triggers.labels = labels.iter().map(|v| (*v).to_owned()).collect();
        definition.triggers.task_types = task_types.iter().map(|v| (*v).to_owned()).collect();
        definition.triggers.schedules = vec![];
        definition
    }

    fn agent(id: &str, role: SessionKind, specialist: Option<&str>) -> RoutingAgent {
        RoutingAgent {
            profile_id: id.into(),
            name: id.into(),
            role,
            specialist_id: specialist.map(str::to_owned),
            usable: true,
        }
    }

    fn defaults() -> RoutingDefaults {
        RoutingDefaults {
            root_profile_id: "root".into(),
            worker_profile_id: "worker".into(),
        }
    }

    fn fixture() -> (Vec<SpecialistDefinition>, Vec<RoutingAgent>) {
        (
            vec![
                definition("content", &["seo:approved", "docs"], &["blog_post"]),
                definition("docs", &["docs"], &["blog_post"]),
                definition("support", &["support"], &["answer"]),
            ],
            vec![
                agent("root", SessionKind::Root, None),
                agent("worker", SessionKind::Worker, None),
                agent("writer", SessionKind::Worker, Some("content")),
                agent("docs-writer", SessionKind::Worker, Some("docs")),
            ],
        )
    }

    #[test]
    fn an_explicit_specialist_wins_and_an_unknown_one_is_an_error() {
        let (definitions, agents) = fixture();
        let request = RoutingRequest {
            specialist_id: Some("support".into()),
            labels: vec!["seo:approved".into()],
            ..RoutingRequest::default()
        };
        let routed = resolve(&definitions, &agents, &defaults(), &request).unwrap();
        let specialist = routed.specialist.unwrap();
        assert_eq!(
            (specialist.id.as_str(), specialist.matched_by),
            ("support", SpecialistMatchKind::Explicit)
        );
        // No agent carries Support, so the project defaults run it.
        assert_eq!(routed.worker.source, RoutedAgentSource::ProjectDefault);
        let content = routed
            .candidates
            .iter()
            .find(|c| c.specialist_id == "content")
            .unwrap();
        assert!(!content.matched);
        assert!(
            content.reason.contains("support specialist wins"),
            "{}",
            content.reason
        );
        let unknown = RoutingRequest {
            specialist_id: Some("missing".into()),
            ..RoutingRequest::default()
        };
        assert_eq!(
            resolve(&definitions, &agents, &defaults(), &unknown),
            Err(UnknownSpecialist)
        );
    }

    #[test]
    fn a_requested_agent_brings_its_specialist() {
        let (definitions, agents) = fixture();
        let request = RoutingRequest {
            worker_profile_id: Some("docs-writer".into()),
            ..RoutingRequest::default()
        };
        let routed = resolve(&definitions, &agents, &defaults(), &request).unwrap();
        assert_eq!(
            routed.specialist.unwrap().matched_by,
            SpecialistMatchKind::Agent
        );
        assert_eq!(
            routed.worker,
            RoutedAgent {
                profile_id: "docs-writer".into(),
                source: RoutedAgentSource::Requested
            }
        );
        assert_eq!(routed.coordinator.source, RoutedAgentSource::ProjectDefault);
    }

    #[test]
    fn a_label_routes_to_the_specialist_and_its_agent() {
        let (definitions, agents) = fixture();
        let request = RoutingRequest {
            labels: vec!["SEO:Approved".into()],
            ..RoutingRequest::default()
        };
        let routed = resolve(&definitions, &agents, &defaults(), &request).unwrap();
        let specialist = routed.specialist.unwrap();
        assert_eq!(
            (specialist.id.as_str(), specialist.matched_by),
            ("content", SpecialistMatchKind::Label)
        );
        assert_eq!(
            routed.worker,
            RoutedAgent {
                profile_id: "writer".into(),
                source: RoutedAgentSource::Specialist
            }
        );
        assert_eq!(routed.coordinator.source, RoutedAgentSource::ProjectDefault);
    }

    #[test]
    fn a_task_type_routes_when_no_label_matches() {
        let (definitions, mut agents) = fixture();
        agents.retain(|agent| agent.profile_id != "docs-writer");
        let request = RoutingRequest {
            task_type: Some("blog_post".into()),
            ..RoutingRequest::default()
        };
        let routed = resolve(&definitions, &agents, &defaults(), &request).unwrap();
        assert_eq!(
            routed.specialist.unwrap().matched_by,
            SpecialistMatchKind::TaskType
        );
        let docs = routed
            .candidates
            .iter()
            .find(|c| c.specialist_id == "docs")
            .unwrap();
        assert!(
            docs.reason.contains("no active agent carries"),
            "{}",
            docs.reason
        );
    }

    #[test]
    fn ties_go_to_more_matches_then_the_lower_id() {
        let (definitions, agents) = fixture();
        // Both match `docs`; content also matches `seo:approved`.
        let two = RoutingRequest {
            labels: vec!["docs".into(), "seo:approved".into()],
            ..RoutingRequest::default()
        };
        assert_eq!(
            resolve(&definitions, &agents, &defaults(), &two)
                .unwrap()
                .specialist
                .unwrap()
                .id,
            "content"
        );
        // One match each: the lower id wins, whatever the definition order.
        let one = RoutingRequest {
            labels: vec!["docs".into()],
            ..RoutingRequest::default()
        };
        let mut reversed = definitions.clone();
        reversed.reverse();
        for list in [&definitions, &reversed] {
            assert_eq!(
                resolve(list, &agents, &defaults(), &one)
                    .unwrap()
                    .specialist
                    .unwrap()
                    .id,
                "content"
            );
        }
        // Label precedence beats task type precedence.
        let mixed = RoutingRequest {
            labels: vec!["support".into()],
            task_type: Some("blog_post".into()),
            ..RoutingRequest::default()
        };
        let mut agents = agents;
        agents.push(agent("helper", SessionKind::Worker, Some("support")));
        assert_eq!(
            resolve(&definitions, &agents, &defaults(), &mixed)
                .unwrap()
                .specialist
                .unwrap()
                .id,
            "support"
        );
    }

    #[test]
    fn the_project_default_runs_when_it_carries_the_specialist() {
        let (definitions, mut agents) = fixture();
        agents[1].specialist_id = Some("content".into());
        let request = RoutingRequest {
            labels: vec!["seo:approved".into()],
            ..RoutingRequest::default()
        };
        let routed = resolve(&definitions, &agents, &defaults(), &request).unwrap();
        assert_eq!(
            routed.worker,
            RoutedAgent {
                profile_id: "worker".into(),
                source: RoutedAgentSource::Specialist
            }
        );
    }

    #[test]
    fn no_match_routes_no_specialist_and_keeps_the_defaults() {
        let (definitions, agents) = fixture();
        for request in [
            RoutingRequest::default(),
            RoutingRequest {
                labels: vec!["bug".into()],
                task_type: Some("fix".into()),
                ..RoutingRequest::default()
            },
            // An archived or disallowed carrier does not route.
            RoutingRequest {
                labels: vec!["support".into()],
                ..RoutingRequest::default()
            },
        ] {
            let routed = resolve(&definitions, &agents, &defaults(), &request).unwrap();
            assert_eq!(routed.specialist, None);
            assert_eq!(
                routed.coordinator,
                RoutedAgent {
                    profile_id: "root".into(),
                    source: RoutedAgentSource::ProjectDefault
                }
            );
            assert_eq!(
                routed.worker,
                RoutedAgent {
                    profile_id: "worker".into(),
                    source: RoutedAgentSource::ProjectDefault
                }
            );
            assert!(routed.candidates.iter().all(|candidate| !candidate.matched));
        }
        let mut unusable = agents.clone();
        unusable[2].usable = false;
        let request = RoutingRequest {
            labels: vec!["seo:approved".into()],
            ..RoutingRequest::default()
        };
        assert_eq!(
            resolve(&definitions, &unusable, &defaults(), &request)
                .unwrap()
                .specialist,
            None
        );
    }
}
