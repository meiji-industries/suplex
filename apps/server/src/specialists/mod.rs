//! Specialist agents: reusable definitions that focus an agent profile on one
//! kind of work, the routing that picks one for a task, and the prompt text a
//! task carries. See `docs/specialists.md`.

pub mod brief;
pub mod definition;
pub mod routing;
pub mod service;

use std::sync::LazyLock;

pub use definition::SpecialistDefinition;

use crate::platform::embedded::{EmbeddedFile, SPECIALISTS};

/// Every embedded definition that parses and validates, in id order.
fn load(files: &[EmbeddedFile]) -> (Vec<SpecialistDefinition>, Vec<String>) {
    let mut definitions = Vec::new();
    let mut errors = Vec::new();
    for file in files {
        let parsed = std::str::from_utf8(file.bytes)
            .map_err(|error| error.to_string())
            .and_then(|source| {
                definition::parse(file.name, source).map_err(|error| error.to_string())
            });
        match parsed {
            Ok(definition) => definitions.push(definition),
            Err(error) => errors.push(format!("{}: {error}", file.name)),
        }
    }
    definitions.sort_by(|a, b| a.id.cmp(&b.id));
    (definitions, errors)
}

static CATALOG: LazyLock<Vec<SpecialistDefinition>> = LazyLock::new(|| {
    let (definitions, errors) = load(SPECIALISTS);
    // A test proves every shipped file validates; never stop the host for one.
    for error in errors {
        eprintln!("Suplex skipped an invalid specialist definition: {error}");
    }
    definitions
});

/// The built-in specialist definitions, in id order.
pub fn catalog() -> &'static [SpecialistDefinition] {
    &CATALOG
}

/// The built-in definition with this id.
pub fn find(id: &str) -> Option<&'static SpecialistDefinition> {
    catalog().iter().find(|definition| definition.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_shipped_definition_file_validates() {
        let (definitions, errors) = load(SPECIALISTS);
        assert_eq!(errors, Vec::<String>::new());
        assert_eq!(definitions.len(), SPECIALISTS.len());
        assert!(
            definitions
                .iter()
                .any(|definition| definition.id == "content")
        );
        assert_eq!(catalog().len(), SPECIALISTS.len());
    }

    #[test]
    fn a_new_definition_file_is_one_more_specialist() {
        const EXTRA: &[EmbeddedFile] = &[EmbeddedFile {
            name: "support.toml",
            bytes: br#"
id = "support"
name = "Support"
purpose = "Answer support issues."
persona = "You answer support questions."
output = ["A comment on the issue."]
qualityGates = ["Every answer cites documentation."]
[scope]
actions = ["comment_on_issues"]
[model]
reasoningLevel = "medium"
rationale = "Short answers."
"#,
        }];
        let files = SPECIALISTS.iter().chain(EXTRA).map(|file| EmbeddedFile {
            name: file.name,
            bytes: file.bytes,
        });
        let (definitions, errors) = load(&files.collect::<Vec<_>>());
        assert!(errors.is_empty(), "{errors:?}");
        assert!(
            definitions
                .iter()
                .any(|definition| definition.id == "support")
        );
    }

    #[test]
    fn invalid_definitions_name_the_field() {
        let base = r#"
id = "notes"
name = "Notes"
purpose = "Write notes."
persona = "You write notes."
output = ["Notes."]
qualityGates = ["Accurate."]
[scope]
[model]
reasoningLevel = "low"
rationale = "Small."
"#;
        assert!(definition::parse("notes.toml", base).is_ok());
        let field =
            |file: &str, source: String| definition::parse(file, &source).unwrap_err().field;
        assert_eq!(field("other.toml", base.to_owned()), "id");
        assert_eq!(
            field(
                "notes.toml",
                base.replace("output = [\"Notes.\"]", "output = []")
            ),
            "output"
        );
        assert_eq!(
            field(
                "notes.toml",
                format!("{base}[[skills]]\npath = \"../outside/SKILL.md\"\npurpose = \"x\"\n")
            ),
            "skills.path[0]"
        );
        assert_eq!(
            field(
                "notes.toml",
                base.replace(
                    "[scope]",
                    "[scope]\nactions = [\"open_issues\"]\nforbiddenActions = [\"open_issues\"]"
                )
            ),
            "scope.forbiddenActions"
        );
        assert_eq!(
            field(
                "notes.toml",
                format!("{base}[triggers]\ntaskTypes = [\"Blog Post\"]\n")
            ),
            "triggers.taskTypes"
        );
        assert_eq!(
            field(
                "notes.toml",
                format!(
                    "{base}[[triggers.schedules]]\nname = \"weekly\"\ncron = \"every week\"\ndescription = \"x\"\n"
                )
            ),
            "triggers.schedules[0].cron"
        );
        // Unknown keys are rejected, so a typo cannot silently drop a gate.
        assert_eq!(
            field("notes.toml", base.replace("qualityGates", "qualitygates")),
            "notes.toml"
        );
    }

    #[test]
    fn content_specialist_matches_its_pipeline() {
        let content = find("content").unwrap();
        assert_eq!(content.triggers.labels, ["seo:approved"]);
        assert_eq!(content.triggers.issue_comments.len(), 1);
        assert_eq!(content.triggers.issue_comments[0].label, "seo:shipped");
        assert_eq!(
            content.triggers.issue_comments[0].state,
            definition::IssueState::Closed
        );
        assert_eq!(
            content.skills[0].path,
            ".agents/skills/blog-authoring/SKILL.md"
        );
        assert_eq!(content.passes.len(), 1);
        assert_eq!(content.passes[0].name, "unslop");
        assert!(content.passes[0].instructions.contains("factual claim"));
        assert_eq!(content.scope.write, ["server/content/blog"]);
        let joined = |values: &[String]| values.join("\n");
        assert!(joined(&content.output).contains("server/content/blog"));
        assert!(joined(&content.output).contains("pull request template"));
        assert!(joined(&content.output).contains("updated_at"));
        assert!(joined(&content.output).contains("slug and the URL unchanged"));
        assert!(joined(&content.quality_gates).contains("/packs stays noindex"));
        assert!(joined(&content.quality_gates).contains("blog-authoring/SKILL.md"));
        assert!(content.persona.contains("never drafts"));
        assert!(content.persona.contains("Do not reopen the issue"));
        assert!(
            content
                .scope
                .forbidden_actions
                .contains(&definition::SpecialistAction::ReopenIssues)
        );
    }
}
