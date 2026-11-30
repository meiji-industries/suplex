//! The prompt text a specialist task carries, and the resolution of its skills
//! in the task worktree.

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use ts_rs::TS;

use super::{definition::SpecialistDefinition, routing::SpecialistMatchKind};

/// The specialist a task captured at creation. The task keeps this copy, so a
/// later change to the definition does not change the task's intent.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase")]
pub struct TaskSpecialist {
    pub matched_by: SpecialistMatchKind,
    pub reason: String,
    pub definition: SpecialistDefinition,
}

impl TaskSpecialist {
    /// The snapshot in a captured task configuration. A task without one, or
    /// with a snapshot this host cannot read, runs as a general task.
    pub fn of_configuration(configuration: &Value) -> Option<Self> {
        configuration
            .get("specialist")
            .filter(|value| !value.is_null())
            .and_then(|value| serde_json::from_value(value.clone()).ok())
    }
}

fn list(title: &str, values: &[String]) -> Option<String> {
    (!values.is_empty()).then(|| {
        let items = values
            .iter()
            .map(|value| format!("- {value}"))
            .collect::<Vec<_>>()
            .join("\n");
        format!("{title}:\n{items}")
    })
}

/// How the brief reports each attached skill.
pub enum SkillResolution<'a> {
    /// The skills are resolved in the task worktree when work starts.
    Deferred,
    /// Each skill is checked in this worktree now.
    Worktree(&'a Path),
}

/// One prompt line for each skill: read and follow a present skill; report a
/// missing one and do not invent rules. A missing skill never blocks the task.
pub fn skill_lines(definition: &SpecialistDefinition, resolution: &SkillResolution) -> Vec<String> {
    definition
        .skills
        .iter()
        .map(|skill| match resolution {
            SkillResolution::Deferred => format!(
                "{} ({}). Resolve it in the task worktree. If it exists, read and follow it. If it is missing, report the gap and do not invent rules that conflict with this brief.",
                skill.path, skill.purpose
            ),
            SkillResolution::Worktree(worktree) => {
                let path = worktree.join(&skill.path);
                if path.is_file() {
                    format!(
                        "{} ({}): present at {}. Read it and follow it before you work.",
                        skill.path,
                        skill.purpose,
                        path.display()
                    )
                } else {
                    format!(
                        "{} ({}): missing from this worktree. Report the missing skill in your result. Do not invent rules that conflict with this brief; continue with the brief alone.",
                        skill.path, skill.purpose
                    )
                }
            }
        })
        .collect()
}

/// The persona, skills, scope, memory and context, output contract, and
/// quality gates as one prompt section.
pub fn render(specialist: &TaskSpecialist, resolution: &SkillResolution) -> String {
    let definition = &specialist.definition;
    let mut sections = vec![
        format!(
            "Specialist: {} ({}). {}\nWhy this task has it: {}",
            definition.name, definition.id, definition.purpose, specialist.reason
        ),
        format!("Persona and instructions:\n{}", definition.persona.trim()),
    ];
    sections.extend(list("Refuse", &definition.refusals));
    sections.extend(list("Inputs", &definition.inputs));
    sections.extend(list("Skills", &skill_lines(definition, resolution)));
    let passes = definition
        .passes
        .iter()
        .map(|pass| format!("{}: {}", pass.name, pass.instructions))
        .collect::<Vec<_>>();
    sections.extend(list("Passes to run before delivery", &passes));
    let scope = &definition.scope;
    let actions = |values: &[super::definition::SpecialistAction]| {
        values
            .iter()
            .map(|action| action.describe())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut lines = Vec::new();
    if !scope.read.is_empty() {
        lines.push(format!("May read: {}", scope.read.join(", ")));
    }
    lines.push(if scope.write.is_empty() {
        "May write: no repository paths".to_owned()
    } else {
        format!("May write: {}", scope.write.join(", "))
    });
    if !scope.actions.is_empty() {
        lines.push(format!("May: {}", actions(&scope.actions)));
    }
    if !scope.must_not_touch.is_empty() {
        lines.push(format!(
            "Must not touch: {}",
            scope.must_not_touch.join("; ")
        ));
    }
    if !scope.forbidden_actions.is_empty() {
        lines.push(format!("Must not: {}", actions(&scope.forbidden_actions)));
    }
    sections.extend(list("Scope", &lines));
    let memory = &definition.memory;
    let mut memory_lines = Vec::new();
    if !memory.context.trim().is_empty() {
        memory_lines.push(memory.context.trim().to_owned());
    }
    if !memory.files.is_empty() {
        memory_lines.push(format!(
            "Read these repository files before you work. Update them only through this task's normal delivery: {}",
            memory.files.join(", ")
        ));
    }
    sections.extend(list("Memory and context", &memory_lines));
    sections.extend(list("Output contract", &definition.output));
    sections.extend(list("Quality gates", &definition.quality_gates));
    sections.join("\n\n")
}

/// The Coordinator's specialist section: the brief, plus the diff review
/// against scope. Scope is guidance for review, not a delivery gate.
pub fn coordinator_section(configuration: &Value) -> Option<String> {
    let specialist = TaskSpecialist::of_configuration(configuration)?;
    Some(format!(
        "This task runs with a specialist. Give every Worker assignment this brief's scope, output contract, and quality gates. Before delivery, review the diff against the scope: a change outside it is a finding to repair or explain, not a reason to stop.\n\n{}",
        render(&specialist, &SkillResolution::Deferred)
    ))
}

/// The Worker's specialist section, with skills checked in the worktree when known.
pub fn worker_section(configuration: &Value, worktree: Option<&Path>) -> Option<String> {
    let specialist = TaskSpecialist::of_configuration(configuration)?;
    let resolution = worktree.map_or(SkillResolution::Deferred, SkillResolution::Worktree);
    Some(render(&specialist, &resolution))
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn content_snapshot() -> TaskSpecialist {
        TaskSpecialist {
            matched_by: SpecialistMatchKind::Label,
            reason: "The label seo:approved matches Content Specialist.".into(),
            definition: crate::specialists::find("content").unwrap().clone(),
        }
    }

    #[test]
    fn the_brief_carries_persona_scope_memory_output_and_gates() {
        let snapshot = content_snapshot();
        let text = render(&snapshot, &SkillResolution::Deferred);
        for expected in [
            "Specialist: Content Specialist (content)",
            "You are the Content Specialist.",
            "May write: server/content/blog",
            "Must not touch: Application code; Pricing",
            "Must not: open new issues, reopen closed issues",
            "Memory and context:",
            "Output contract:",
            "Quality gates:",
            "/packs stays noindex",
            "unslop:",
            ".agents/skills/blog-authoring/SKILL.md",
            "If it is missing, report the gap",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in\n{text}");
        }
    }

    #[test]
    fn skills_resolve_in_the_worktree_and_a_missing_skill_is_reported() {
        let worktree = std::env::temp_dir().join(format!("suplex-skill-{}", uuid::Uuid::new_v4()));
        let definition = crate::specialists::find("content").unwrap();
        let missing = skill_lines(definition, &SkillResolution::Worktree(&worktree));
        assert!(missing[0].contains("missing from this worktree"));
        assert!(missing[0].contains("Do not invent rules"));
        let skill = worktree.join(".agents/skills/blog-authoring/SKILL.md");
        std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
        std::fs::write(&skill, "rules").unwrap();
        let present = skill_lines(definition, &SkillResolution::Worktree(&worktree));
        assert!(present[0].contains("Read it and follow it"));
        assert!(present[0].contains(&skill.display().to_string()));
        std::fs::remove_dir_all(&worktree).unwrap();
    }

    #[test]
    fn a_configuration_without_a_specialist_has_no_section() {
        let configuration = serde_json::json!({"repository": "owner/repo"});
        assert_eq!(coordinator_section(&configuration), None);
        assert_eq!(worker_section(&configuration, None), None);
        let with = serde_json::json!({"specialist": content_snapshot()});
        assert!(
            coordinator_section(&with)
                .unwrap()
                .contains("review the diff against the scope")
        );
    }
}
