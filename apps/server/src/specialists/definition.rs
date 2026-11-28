//! The specialist definition document and its validation.
//!
//! A specialist definition turns a general agent into a focused one. Each
//! built-in definition is one TOML file in `apps/server/specialists`; the
//! build script embeds every file there, so a new specialist needs only a new
//! file. Nothing in this schema is specific to one kind of work.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::shared::wire_enum;
use crate::tasks::control::{HarnessKind, ReasoningLevel};

wire_enum! {
    /// A repository action that a specialist may take or must not take.
    pub enum SpecialistAction {
        CommentOnIssues = "comment_on_issues",
        OpenIssues = "open_issues",
        ReopenIssues = "reopen_issues",
        EditIssueLabels = "edit_issue_labels",
        OpenPullRequests = "open_pull_requests",
        CommentOnPullRequests = "comment_on_pull_requests",
    }
}

impl SpecialistAction {
    /// The action as prompt text.
    pub const fn describe(self) -> &'static str {
        match self {
            Self::CommentOnIssues => "comment on issues",
            Self::OpenIssues => "open new issues",
            Self::ReopenIssues => "reopen closed issues",
            Self::EditIssueLabels => "change issue labels",
            Self::OpenPullRequests => "open pull requests",
            Self::CommentOnPullRequests => "comment on pull requests",
        }
    }
}

wire_enum! {
    /// The state an issue must have for its comments to start work.
    pub enum IssueState {
        Open = "open",
        Closed = "closed",
    }
}

/// A skill file in the task's repository. Preparation resolves `path` in the
/// task worktree; a missing file is reported, never invented.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SpecialistSkill {
    /// Repository-relative path, such as `.agents/skills/name/SKILL.md`.
    pub path: String,
    /// Why the specialist uses the skill.
    pub purpose: String,
}

/// A named review pass the specialist runs over its own output.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SpecialistPass {
    pub name: String,
    pub instructions: String,
}

/// What the specialist may read, write, and do, and what it must not touch.
/// Suplex states the scope in prompts; the Coordinator reviews the diff against it.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SpecialistScope {
    #[serde(default)]
    pub read: Vec<String>,
    #[serde(default)]
    pub write: Vec<String>,
    #[serde(default)]
    pub actions: Vec<SpecialistAction>,
    #[serde(default)]
    pub must_not_touch: Vec<String>,
    #[serde(default)]
    pub forbidden_actions: Vec<SpecialistAction>,
}

/// Standing context and the repository files that hold the specialist's memory.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SpecialistMemory {
    #[serde(default)]
    pub context: String,
    /// Repository-relative files the specialist reads, and may update through
    /// its normal delivery.
    #[serde(default)]
    pub files: Vec<String>,
}

/// Comments on issues with `label` in `state` start work for the specialist.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IssueCommentTrigger {
    pub label: String,
    pub state: IssueState,
}

/// A named schedule. `cron` has five fields.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ScheduleTrigger {
    pub name: String,
    pub cron: String,
    pub description: String,
}

/// The work that routes to the specialist.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SpecialistTriggers {
    #[serde(default)]
    pub task_types: Vec<String>,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub issue_comments: Vec<IssueCommentTrigger>,
    #[serde(default)]
    pub schedules: Vec<ScheduleTrigger>,
}

/// The recommended model settings for an agent that carries the specialist.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SpecialistModel {
    pub provider: Option<HarnessKind>,
    pub model: Option<String>,
    pub reasoning_level: ReasoningLevel,
    pub rationale: String,
}

/// One specialist definition.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export)]
pub struct SpecialistDefinition {
    pub id: String,
    pub name: String,
    pub purpose: String,
    /// System instructions, including what the specialist refuses.
    pub persona: String,
    #[serde(default)]
    pub refusals: Vec<String>,
    #[serde(default)]
    pub skills: Vec<SpecialistSkill>,
    #[serde(default)]
    pub passes: Vec<SpecialistPass>,
    #[serde(default)]
    pub inputs: Vec<String>,
    pub scope: SpecialistScope,
    #[serde(default)]
    pub memory: SpecialistMemory,
    #[serde(default)]
    pub triggers: SpecialistTriggers,
    pub output: Vec<String>,
    pub quality_gates: Vec<String>,
    pub model: SpecialistModel,
}

/// The first invalid field of a definition.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("{field}: {message}")]
pub struct DefinitionError {
    pub field: String,
    pub message: String,
}

fn invalid(field: impl Into<String>, message: &str) -> DefinitionError {
    DefinitionError {
        field: field.into(),
        message: message.to_owned(),
    }
}

/// A lowercase slug: a letter, then letters, digits, `-`, or `_`.
pub fn is_slug(value: &str) -> bool {
    let mut chars = value.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && value.len() <= 64
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// A path inside the repository: relative, with no `..` and no backslash.
pub fn is_repository_path(value: &str) -> bool {
    !value.trim().is_empty()
        && value == value.trim()
        && !value.starts_with('/')
        && !value.starts_with('~')
        && !value.contains('\\')
        && !value.contains(':')
        && value
            .trim_end_matches('/')
            .split('/')
            .all(|part| !part.is_empty() && part != "..")
}

fn text(field: &str, value: &str) -> Result<(), DefinitionError> {
    if value.trim().is_empty() {
        return Err(invalid(field, "must not be empty"));
    }
    Ok(())
}

fn texts(field: &str, values: &[String], required: bool) -> Result<(), DefinitionError> {
    if required && values.is_empty() {
        return Err(invalid(field, "needs at least one entry"));
    }
    let mut seen = HashSet::new();
    for (index, value) in values.iter().enumerate() {
        text(&format!("{field}[{index}]"), value)?;
        if !seen.insert(value.to_lowercase()) {
            return Err(invalid(format!("{field}[{index}]"), "is a duplicate"));
        }
    }
    Ok(())
}

fn paths(field: &str, values: &[String]) -> Result<(), DefinitionError> {
    texts(field, values, false)?;
    for (index, value) in values.iter().enumerate() {
        if !is_repository_path(value) {
            return Err(invalid(
                format!("{field}[{index}]"),
                "must be a repository-relative path",
            ));
        }
    }
    Ok(())
}

fn cron(value: &str) -> bool {
    let fields = value.split_whitespace().collect::<Vec<_>>();
    fields.len() == 5
        && fields.iter().all(|field| {
            field
                .chars()
                .all(|c| c.is_ascii_digit() || matches!(c, '*' | '/' | ',' | '-'))
        })
}

impl SpecialistDefinition {
    /// Every field has a value Suplex can route and render.
    pub fn validate(&self) -> Result<(), DefinitionError> {
        if !is_slug(&self.id) {
            return Err(invalid("id", "must be a lowercase slug"));
        }
        text("name", &self.name)?;
        text("purpose", &self.purpose)?;
        text("persona", &self.persona)?;
        texts("refusals", &self.refusals, false)?;
        let skill_paths = self
            .skills
            .iter()
            .map(|skill| skill.path.clone())
            .collect::<Vec<_>>();
        paths("skills.path", &skill_paths)?;
        for (index, skill) in self.skills.iter().enumerate() {
            text(&format!("skills[{index}].purpose"), &skill.purpose)?;
        }
        let pass_names = self
            .passes
            .iter()
            .map(|pass| pass.name.clone())
            .collect::<Vec<_>>();
        texts("passes.name", &pass_names, false)?;
        for (index, pass) in self.passes.iter().enumerate() {
            if !is_slug(&pass.name) {
                return Err(invalid(
                    format!("passes[{index}].name"),
                    "must be a lowercase slug",
                ));
            }
            text(&format!("passes[{index}].instructions"), &pass.instructions)?;
        }
        texts("inputs", &self.inputs, false)?;
        paths("scope.read", &self.scope.read)?;
        paths("scope.write", &self.scope.write)?;
        texts("scope.mustNotTouch", &self.scope.must_not_touch, false)?;
        if let Some(action) = self
            .scope
            .actions
            .iter()
            .find(|action| self.scope.forbidden_actions.contains(action))
        {
            return Err(invalid(
                "scope.forbiddenActions",
                &format!("{} is both allowed and forbidden", action.as_str()),
            ));
        }
        paths("memory.files", &self.memory.files)?;
        texts("triggers.taskTypes", &self.triggers.task_types, false)?;
        if let Some(task_type) = self
            .triggers
            .task_types
            .iter()
            .find(|value| !is_slug(value))
        {
            return Err(invalid(
                "triggers.taskTypes",
                &format!("{task_type} is not a lowercase slug"),
            ));
        }
        texts("triggers.labels", &self.triggers.labels, false)?;
        for (index, trigger) in self.triggers.issue_comments.iter().enumerate() {
            text(
                &format!("triggers.issueComments[{index}].label"),
                &trigger.label,
            )?;
        }
        let schedule_names = self
            .triggers
            .schedules
            .iter()
            .map(|schedule| schedule.name.clone())
            .collect::<Vec<_>>();
        texts("triggers.schedules.name", &schedule_names, false)?;
        for (index, schedule) in self.triggers.schedules.iter().enumerate() {
            if !is_slug(&schedule.name) {
                return Err(invalid(
                    format!("triggers.schedules[{index}].name"),
                    "must be a lowercase slug",
                ));
            }
            if !cron(&schedule.cron) {
                return Err(invalid(
                    format!("triggers.schedules[{index}].cron"),
                    "must have five cron fields",
                ));
            }
            text(
                &format!("triggers.schedules[{index}].description"),
                &schedule.description,
            )?;
        }
        texts("output", &self.output, true)?;
        texts("qualityGates", &self.quality_gates, true)?;
        if let Some(model) = &self.model.model {
            text("model.model", model)?;
        }
        text("model.rationale", &self.model.rationale)?;
        Ok(())
    }
}

/// Parse and validate one definition file. The id must equal the file stem.
pub fn parse(file_name: &str, source: &str) -> Result<SpecialistDefinition, DefinitionError> {
    let definition: SpecialistDefinition =
        toml::from_str(source).map_err(|error| invalid(file_name, error.message()))?;
    definition.validate()?;
    let stem = file_name.strip_suffix(".toml").unwrap_or(file_name);
    if definition.id != stem {
        return Err(invalid("id", "must equal the definition file name"));
    }
    Ok(definition)
}
