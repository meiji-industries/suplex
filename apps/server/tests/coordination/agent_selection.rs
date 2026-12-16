#[cfg(test)]
mod agent_selection_tests {
    use super::*;
    use crate::{
        identity::auth,
        platform::database::OpenMode,
        tasks::repository::{self, PreparedTask, TaskCreator},
    };
    use serde_json::json;

    struct Fixture {
        database: SuplexDatabase,
        path: std::path::PathBuf,
        task_id: String,
        now: DateTime<Utc>,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn fixture() -> Fixture {
        let path = std::env::temp_dir().join(format!("suplex-selection-{}.sqlite", Uuid::new_v4()));
        let now = DateTime::parse_from_rfc3339("2026-09-25T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut database = SuplexDatabase::open(&path, OpenMode::Migrate).unwrap();
        let user = auth::development_sign_in(&mut database, now).unwrap().user;
        let time = rfc3339_millis(now);
        database.connection().execute("INSERT INTO suplex_companies (id,name,status,created_at) VALUES ('select_company','Select','active',?1)", [&time]).unwrap();
        database.connection().execute("INSERT INTO suplex_projects (id,company_id,name,repository_path,worktree_root,repository_identity,base_branch,setup_command,verification_command,root_profile_id,worker_profile_id,created_at,updated_at) VALUES ('select_project','select_company','Select','/tmp/select-repo','/tmp/select-worktrees',NULL,'main','','','root','worker',?1,?1)", [&time]).unwrap();
        for (id, role, provider) in [
            ("new-root", "root", "codex"),
            ("new-worker", "worker", "opencode"),
        ] {
            database.connection().execute("INSERT INTO suplex_profiles (id,name,role,avatar_seed,provider,model,reasoning_level,service_tier,created_at,updated_at) VALUES (?1,?1,?2,?1,?3,'test','medium','default',?4,?4)", rusqlite::params![id, role, provider, time]).unwrap();
        }
        let prepared = PreparedTask {
            id: repository::new_task_id(), company_id: "select_company".into(), project_id: "select_project".into(),
            title: "Agent selection".into(), description: String::new(),
            configuration: json!({"repository":"owner/repo","repositoryPath":"/tmp/select-repo","worktreeRoot":"/tmp/select-worktrees","branch":"task-select","baseBranch":"main","baselineSha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","startingSha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","setupCommand":"","verificationCommand":"","runProjectTests":false,"visualEvidence":"off","source":null,"capturedAt":"2026-09-25T12:00:00.000Z"}),
            idempotency_key: "select-key".into(), request_hash: "select-hash".into(), creator: TaskCreator::User(user.id),
            delivery_target: "local_worktree".into(),
            delivery_intent: serde_json::from_value(json!({"repository":"owner/repo","headBranch":"task-select","baseBranch":"main","baselineSha":"head","pullRequestNumber":null})).unwrap(),
            root_profile: serde_json::from_value(json!({"profileId":"root","provider":"codex","model":"test","reasoningLevel":"medium","serviceTier":"default"})).unwrap(),
            worker_profile: serde_json::from_value(json!({"profileId":"worker","provider":"codex","model":"test","reasoningLevel":"medium","serviceTier":"default"})).unwrap(),
            advisor_profiles: serde_json::from_value(json!({})).unwrap(), issue: None, start_queued: true, copied_from_task_id: None,
            depends_on: vec![], pull_request_dependencies: vec![], workflow: crate::coordination::workflows::Workflow::Standard,
        };
        let task_id = repository::create(&mut database, &prepared, now)
            .unwrap()
            .task
            .id;
        Fixture {
            database,
            path,
            task_id,
            now,
        }
    }

    fn request(
        role: &str,
        expected_profile_id: &str,
        expected_session_id: Option<&str>,
        profile_id: &str,
        direction: &str,
        resume: bool,
        question_id: Option<&str>,
    ) -> AgentSelection {
        AgentSelection {
            role: role.into(),
            expected_profile_id: expected_profile_id.into(),
            expected_session_id: expected_session_id.map(str::to_owned),
            profile_id: profile_id.into(),
            direction: direction.into(),
            resume,
            question_id: question_id.map(str::to_owned),
        }
    }

    fn turns(fixture: &Fixture, session_id: &str) -> Vec<String> {
        let mut statement = fixture.database.connection().prepare("SELECT prompt_text FROM suplex_task_turns WHERE session_id = ?1 ORDER BY created_at, id").unwrap();
        statement
            .query_map([session_id], |row| {
                crate::coordination::persistence::decode_turn_text(row, 0)
            })
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    #[test]
    fn first_coordinator_selection_is_atomic_idempotent_and_keeps_direction() {
        let mut f = fixture();
        let selected = request(
            "root",
            "root",
            None,
            "new-root",
            "Keep the notes.",
            false,
            None,
        );
        select_initial_root(&mut f.database, &f.task_id, &selected, "user_development", f.now).unwrap();
        let first = current_root(&f.database, &f.task_id).unwrap().unwrap();
        select_initial_root(&mut f.database, &f.task_id, &selected, "user_development", f.now).unwrap();
        assert_eq!(
            current_root(&f.database, &f.task_id).unwrap().unwrap().id,
            first.id
        );
        assert!(turns(&f, &first.id).join("\n").contains("Keep the notes."));
        let changed = request(
            "root",
            "root",
            None,
            "new-root",
            "Other direction",
            false,
            None,
        );
        assert!(select_initial_root(&mut f.database, &f.task_id, &changed, "user_development", f.now).is_err());
    }

    #[test]
    fn worker_selection_replaces_active_session_and_preserves_assignment() {
        let mut f = fixture();
        let root = reserve_root(&mut f.database, &f.task_id, f.now).unwrap();
        let old = launch_standard_worker(
            &mut f.database,
            &root,
            "Build the change",
            "Build the change",
            None,
            f.now,
        )
        .unwrap();
        let selected = request(
            "worker",
            "worker",
            Some(&old.id),
            "new-worker",
            "Keep prior checks.",
            false,
            None,
        );
        select_delegate(&mut f.database, &f.task_id, &selected, "user_development", f.now).unwrap();
        let next = current_delegate(&f.database, &f.task_id, "delegate").unwrap().unwrap();
        assert_ne!(next.id, old.id);
        assert_eq!(next.profile.as_ref().unwrap().provider, crate::tasks::control::HarnessKind::Opencode);
        assert!(turns(&f, &next.id).join("\n").contains("Build the change"));
        assert!(
            turns(&f, &next.id)
                .join("\n")
                .contains("Keep prior checks.")
        );
        select_delegate(&mut f.database, &f.task_id, &selected, "user_development", f.now).unwrap();
        assert_eq!(
            current_delegate(&f.database, &f.task_id, "delegate").unwrap().unwrap().id,
            next.id
        );
        let current: i64 = f
            .database
            .connection()
            .query_row(
                "SELECT is_current FROM suplex_task_sessions WHERE id = ?1",
                [&old.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(current, 0);
    }

    #[test]
    fn active_reviewer_selection_preserves_workflow_input_and_assignment() {
        let mut f = fixture();
        f.database.connection().execute("UPDATE suplex_task_controls SET workflow = 'independent_review' WHERE task_id = ?1", [&f.task_id]).unwrap();
        let root = reserve_root(&mut f.database, &f.task_id, f.now).unwrap();
        let input = json!({"kind":"advisor","role":"reviewer","range":{"baseSha":"a","headSha":"b","files":["README.md"],"commits":["b"]},"evidenceDirectory":"/tmp/evidence","evidenceSha256":"a","verificationTurnIds":[]});
        let old = launch_advisor(
            &mut f.database,
            &root,
            "reviewer",
            "Review the change",
            &input,
            f.now,
        )
        .unwrap();
        let selected = request(
            "reviewer",
            "root",
            Some(&old.id),
            "new-root",
            "Check the changed files.",
            false,
            None,
        );
        select_delegate(&mut f.database, &f.task_id, &selected, "user_development", f.now).unwrap();
        let (id, saved_input): (String, String) = f.database.connection().query_row("SELECT id,workflow_input_json FROM suplex_task_sessions WHERE task_id = ?1 AND kind = 'worker' AND advisor_role = 'reviewer' AND is_current = 1", [&f.task_id], |row| Ok((row.get(0)?,row.get(1)?))).unwrap();
        assert_ne!(id, old.id);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&saved_input).unwrap(),
            input
        );
        assert!(turns(&f, &id).join("\n").contains("Review the change"));
        assert!(
            turns(&f, &id)
                .join("\n")
                .contains("Check the changed files.")
        );
        let old_current: i64 = f
            .database
            .connection()
            .query_row(
                "SELECT is_current FROM suplex_task_sessions WHERE id = ?1",
                [&old.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(old_current, 0);
    }

    #[test]
    fn completed_worker_selection_changes_future_profile_without_replaying_completed_work() {
        let mut f = fixture();
        let root = reserve_root(&mut f.database, &f.task_id, f.now).unwrap();
        let old = launch_standard_worker(
            &mut f.database,
            &root,
            "First assignment",
            "First assignment",
            None,
            f.now,
        )
        .unwrap();
        f.database.connection().execute("UPDATE suplex_task_turns SET status = 'completed', terminal_observation = ?1 WHERE session_id = ?2", rusqlite::params![json!({"state":"completed","text":"Done"}).to_string(), old.id]).unwrap();
        let selected = request(
            "worker",
            "worker",
            Some(&old.id),
            "new-worker",
            "Future work only.",
            false,
            None,
        );
        select_delegate(&mut f.database, &f.task_id, &selected, "user_development", f.now).unwrap();
        assert_eq!(
            current_delegate(&f.database, &f.task_id, "delegate").unwrap().unwrap().id,
            old.id
        );
        assert_eq!(turns(&f, &old.id).len(), 1);
        let next = launch_standard_worker(
            &mut f.database,
            &root,
            "Second assignment",
            "Second assignment",
            None,
            f.now,
        )
        .unwrap();
        assert_ne!(next.id, old.id);
        assert_eq!(next.profile.as_ref().unwrap().profile_id, "new-worker");
    }

    #[test]
    fn role_selection_cannot_resume_task_limit_or_cleanup_decisions() {
        let mut f = fixture();
        assert!(
            ask_human(
                &mut f.database,
                &f.task_id,
                "Choose a source",
                &json!([]),
                f.now
            )
            .unwrap()
        );
        let question: String = f
            .database
            .connection()
            .query_row(
                "SELECT human_question_id FROM suplex_task_controls WHERE task_id = ?1",
                [&f.task_id],
                |row| row.get(0),
            )
            .unwrap();
        let selected = request(
            "worker",
            "worker",
            None,
            "new-worker",
            "Continue",
            true,
            Some(&question),
        );
        f.database
            .connection()
            .execute(
                "UPDATE suplex_task_controls SET limit_pause_json = ?1 WHERE task_id = ?2",
                rusqlite::params![
                    json!({"estimatedCostUsd":999,"admittedTurns":1}).to_string(),
                    f.task_id
                ],
            )
            .unwrap();
        assert!(select_delegate(&mut f.database, &f.task_id, &selected, "user_development", f.now).is_err());
        let turn_id = new_turn_id(f.now).unwrap();
        let time = rfc3339_millis(f.now);
        f.database.connection().execute("INSERT INTO suplex_task_sessions (id,task_id,kind,generation,is_current,lifecycle,created_at,updated_at) VALUES ('cleanup-root',?1,'root',1,1,'reserved',?2,?2)", rusqlite::params![f.task_id, time]).unwrap();
        f.database.connection().execute("INSERT INTO suplex_task_turns (id,task_id,session_id,generation,prompt_hash,prompt_text,status,created_at,updated_at) VALUES (?1,?2,'cleanup-root',1,'cleanup','Cleanup','pending_prompt',?3,?3)", rusqlite::params![turn_id, f.task_id, time]).unwrap();
        f.database.connection().execute("UPDATE suplex_task_controls SET limit_pause_json = NULL, recovery_turn_id = ?1 WHERE task_id = ?2", rusqlite::params![turn_id, f.task_id]).unwrap();
        assert!(select_delegate(&mut f.database, &f.task_id, &selected, "user_development", f.now).is_err());
        assert_eq!(
            current_root(&f.database, &f.task_id).unwrap().unwrap().id,
            "cleanup-root"
        );
    }

    #[test]
    fn ordinary_question_selection_keeps_question_unanswered_and_requires_exact_resume_id() {
        let mut f = fixture();
        assert!(
            ask_human(
                &mut f.database,
                &f.task_id,
                "Choose a source",
                &json!([{"label":"Main"}]),
                f.now
            )
            .unwrap()
        );
        let question: String = f
            .database
            .connection()
            .query_row(
                "SELECT human_question_id FROM suplex_task_controls WHERE task_id = ?1",
                [&f.task_id],
                |row| row.get(0),
            )
            .unwrap();
        let selected = request(
            "root",
            "root",
            None,
            "new-root",
            "Use existing commits.",
            true,
            Some(&question),
        );
        let wrong = request(
            "root",
            "root",
            None,
            "new-root",
            "Use existing commits.",
            true,
            Some("stale"),
        );
        assert!(select_initial_root(&mut f.database, &f.task_id, &wrong, "user_development", f.now).is_err());
        select_initial_root(&mut f.database, &f.task_id, &selected, "user_development", f.now).unwrap();
        let root = current_root(&f.database, &f.task_id).unwrap().unwrap();
        assert!(
            turns(&f, &root.id)
                .join("\n")
                .contains(&format!("Question {question} remains unanswered"))
        );
        let (status, question_id): (String, Option<String>) = f
            .database
            .connection()
            .query_row(
                "SELECT status,human_question_id FROM suplex_task_controls WHERE task_id = ?1",
                [&f.task_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((status.as_str(), question_id), ("active", None));
    }

    #[test]
    fn active_rater_selection_recalibrates_prompt_and_workflow_input_across_models() {
        let mut f = fixture();
        let time = rfc3339_millis(f.now);
        f.database
            .connection()
            .execute(
                "INSERT INTO suplex_profiles (id,name,role,avatar_seed,provider,model,reasoning_level,service_tier,created_at,updated_at) VALUES ('astra-rater','Astra Rater','root','astra','codex','gpt-6.3-astra','high','default',?1,?1)",
                [&time],
            )
            .unwrap();
        f.database
            .connection()
            .execute(
                "INSERT INTO suplex_profiles (id,name,role,avatar_seed,provider,model,reasoning_level,service_tier,created_at,updated_at) VALUES ('fable-rater','Fable Rater','root','fable','claude-code','claude-fable-5-2','low','default',?1,?1)",
                [&time],
            )
            .unwrap();
        f.database
            .connection()
            .execute(
                "UPDATE suplex_task_controls SET workflow = 'refine_pull_request', advisor_profiles_json = ?1 WHERE task_id = ?2",
                rusqlite::params![
                    json!({"rater":{"profileId":"astra-rater","provider":"codex","model":"gpt-6.3-astra","reasoningLevel":"high","serviceTier":"default"}}).to_string(),
                    &f.task_id
                ],
            )
            .unwrap();
        let root = reserve_root(&mut f.database, &f.task_id, f.now).unwrap();
        let range = crate::coordination::workflows::ReviewRange {
            base_sha: "a".repeat(40),
            head_sha: "b".repeat(40),
            files: vec!["src/lib.rs".into()],
            commits: vec!["b".repeat(40)],
            patch_digest: None,
        };
        let astra_prompt = root_prompts::compose_advisor_assignment(&root_prompts::AdvisorAssignment {
            role: "rater",
            target_model: Some("gpt-6.3-astra"),
            objective: "Rate the pull request",
            configuration: &json!({"runProjectTests":true}),
            visual_evidence: "off",
            repository: "owner/repo",
            head_branch: "feature",
            base_branch: "main",
            pull_request_number: Some(12),
            range: &range,
            evidence_directory: "/tmp/evidence",
            attachments: &[],
            brief: None,
            prior_findings: None,
            repair_evidence: None,
            review_round: None,
            prior_ratings: None,
        });
        assert!(astra_prompt.contains("Model calibration"));
        let astra_input = json!({"kind":"advisor","role":"rater","range":range,"evidenceDirectory":"/tmp/evidence","evidenceSha256":"a","verificationTurnIds":[],"promptCalibration":"astra-review-v1"});
        let astra_session = launch_advisor(
            &mut f.database,
            &root,
            "rater",
            &astra_prompt,
            &astra_input,
            f.now,
        )
        .unwrap();

        // Swap unfinished Rater from Astra -> Fable: calibration is stripped from prompt and workflow_input.
        let to_fable = request(
            "rater",
            "astra-rater",
            Some(&astra_session.id),
            "fable-rater",
            "Continue with Fable.",
            false,
            None,
        );
        select_delegate(&mut f.database, &f.task_id, &to_fable, "user_development", f.now).unwrap();
        let (fable_id, fable_input_raw): (String, String) = f.database.connection().query_row(
            "SELECT id,workflow_input_json FROM suplex_task_sessions WHERE task_id = ?1 AND kind = 'worker' AND advisor_role = 'rater' AND is_current = 1",
            [&f.task_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        let fable_turn_prompt = turns(&f, &fable_id).join("\n");
        let fable_input: serde_json::Value = serde_json::from_str(&fable_input_raw).unwrap();
        assert!(!fable_turn_prompt.contains("Model calibration"));
        assert!(fable_turn_prompt.contains("Objective:\nRate the pull request"));
        assert!(fable_turn_prompt.contains("Continue with Fable."));
        assert!(fable_input.get("promptCalibration").is_none());

        // Swap unfinished Rater back from Fable -> Astra: calibration is restored on prompt and workflow_input.
        let to_astra = request(
            "rater",
            "fable-rater",
            Some(&fable_id),
            "astra-rater",
            "Continue with Astra.",
            false,
            None,
        );
        select_delegate(&mut f.database, &f.task_id, &to_astra, "user_development", f.now).unwrap();
        let (re_astra_id, re_astra_input_raw): (String, String) = f.database.connection().query_row(
            "SELECT id,workflow_input_json FROM suplex_task_sessions WHERE task_id = ?1 AND kind = 'worker' AND advisor_role = 'rater' AND is_current = 1",
            [&f.task_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        let re_astra_turn_prompt = turns(&f, &re_astra_id).join("\n");
        let re_astra_input: serde_json::Value = serde_json::from_str(&re_astra_input_raw).unwrap();
        assert!(re_astra_turn_prompt.contains("Model calibration"));
        assert!(
            re_astra_turn_prompt.find("Model calibration").unwrap()
                < re_astra_turn_prompt.find("\n\nObjective:\n").unwrap()
        );
        assert_eq!(re_astra_input["promptCalibration"], "astra-review-v1");
    }

    fn control_json(fixture: &Fixture, column: &str) -> serde_json::Value {
        let raw: String = fixture.database.connection().query_row(&format!("SELECT {column} FROM suplex_task_controls WHERE task_id = ?1"), [&fixture.task_id], |row| row.get(0)).unwrap();
        serde_json::from_str(&raw).unwrap()
    }

    fn session_count(fixture: &Fixture) -> i64 {
        fixture.database.connection().query_row("SELECT COUNT(*) FROM suplex_task_sessions WHERE task_id = ?1", [&fixture.task_id], |row| row.get(0)).unwrap()
    }

    fn edit_profile(fixture: &Fixture, id: &str, assignments: &str) {
        fixture.database.connection().execute(&format!("UPDATE suplex_profiles SET {assignments} WHERE id = ?1"), [id]).unwrap();
    }

    fn complete_turns(fixture: &Fixture, session_id: &str) {
        fixture.database.connection().execute("UPDATE suplex_task_turns SET status = 'completed', terminal_observation = ?1 WHERE session_id = ?2", rusqlite::params![json!({"state":"completed","text":"Done"}).to_string(), session_id]).unwrap();
    }

    #[test]
    fn idle_worker_reapplies_an_edited_profile_for_the_next_assignment() {
        let mut f = fixture();
        let root = reserve_root(&mut f.database, &f.task_id, f.now).unwrap();
        let switch = request("worker", "worker", None, "new-worker", "", false, None);
        select_delegate(&mut f.database, &f.task_id, &switch, "user_development", f.now).unwrap();
        let idle = launch_standard_worker(&mut f.database, &root, "First assignment", "First assignment", None, f.now).unwrap();
        assert_eq!(idle.profile.as_ref().unwrap().model, "test");
        complete_turns(&f, &idle.id);
        // The user re-applies the same profile against the idle session.
        let reapply = request("worker", "new-worker", Some(&idle.id), "new-worker", "", false, None);
        select_delegate(&mut f.database, &f.task_id, &reapply, "user_development", f.now).unwrap();
        let notes = turns(&f, &root.id).len();
        // The user edits the profile, then sends the identical request again.
        edit_profile(&f, "new-worker", "model = 'edited-model', reasoning_level = 'high', service_tier = 'priority'");
        let sessions = session_count(&f);
        select_delegate(&mut f.database, &f.task_id, &reapply, "user_development", f.now).unwrap();
        let snapshot = control_json(&f, "worker_profile_json");
        assert_eq!((snapshot["profileId"].as_str(), snapshot["model"].as_str(), snapshot["reasoningLevel"].as_str(), snapshot["serviceTier"].as_str()), (Some("new-worker"), Some("edited-model"), Some("high"), Some("priority")));
        assert_eq!(current_delegate(&f.database, &f.task_id, "delegate").unwrap().unwrap().id, idle.id);
        assert_eq!(session_count(&f), sessions);
        assert_eq!(turns(&f, &root.id).len(), notes + 1);
        // An identical retry without another edit changes nothing.
        select_delegate(&mut f.database, &f.task_id, &reapply, "user_development", f.now).unwrap();
        assert_eq!(turns(&f, &root.id).len(), notes + 1);
        assert_eq!(control_json(&f, "worker_profile_json"), snapshot);
        let next = launch_standard_worker(&mut f.database, &root, "Second assignment", "Second assignment", None, f.now).unwrap();
        assert_ne!(next.id, idle.id);
        assert_eq!(next.profile.as_ref().unwrap().model, "edited-model");
    }

    #[test]
    fn identical_retry_without_a_profile_edit_is_a_no_op() {
        let mut f = fixture();
        let root = reserve_root(&mut f.database, &f.task_id, f.now).unwrap();
        let worker = launch_standard_worker(&mut f.database, &root, "Build the change", "Build the change", None, f.now).unwrap();
        complete_turns(&f, &worker.id);
        let selected = request("worker", "worker", Some(&worker.id), "new-worker", "Use the checks.", false, None);
        select_delegate(&mut f.database, &f.task_id, &selected, "user_development", f.now).unwrap();
        let (notes, sessions, snapshot) = (turns(&f, &root.id).len(), session_count(&f), control_json(&f, "worker_profile_json"));
        for _ in 0..2 {
            select_delegate(&mut f.database, &f.task_id, &selected, "user_development", f.now).unwrap();
        }
        assert_eq!((turns(&f, &root.id).len(), session_count(&f)), (notes, sessions));
        assert_eq!(control_json(&f, "worker_profile_json"), snapshot);
        // A selection against another agent than the current one stays a conflict.
        let stale = request("worker", "worker", Some("old-session"), "new-worker", "", false, None);
        let error = select_delegate(&mut f.database, &f.task_id, &stale, "user_development", f.now).unwrap_err();
        assert!(matches!(error.downcast_ref::<TaskError>(), Some(TaskError::Failure { status: 409, .. })));
    }

    #[test]
    fn mid_turn_worker_reapply_of_an_edited_profile_replaces_the_session() {
        let mut f = fixture();
        let root = reserve_root(&mut f.database, &f.task_id, f.now).unwrap();
        let switch = request("worker", "worker", None, "new-worker", "", false, None);
        select_delegate(&mut f.database, &f.task_id, &switch, "user_development", f.now).unwrap();
        let old = launch_standard_worker(&mut f.database, &root, "Build the change", "Build the change", None, f.now).unwrap();
        edit_profile(&f, "new-worker", "provider = 'codex', model = 'edited-model'");
        let reapply = request("worker", "new-worker", Some(&old.id), "new-worker", "", false, None);
        select_delegate(&mut f.database, &f.task_id, &reapply, "user_development", f.now).unwrap();
        let next = current_delegate(&f.database, &f.task_id, "delegate").unwrap().unwrap();
        assert_ne!(next.id, old.id);
        let profile = next.profile.as_ref().unwrap();
        assert_eq!((profile.provider, profile.model.as_str()), (crate::tasks::control::HarnessKind::Codex, "edited-model"));
        assert!(turns(&f, &next.id).join("\n").contains("Build the change"));
        assert_eq!(control_json(&f, "worker_profile_json")["model"], "edited-model");
        let sessions = session_count(&f);
        select_delegate(&mut f.database, &f.task_id, &reapply, "user_development", f.now).unwrap();
        assert_eq!(session_count(&f), sessions);
        assert_eq!(current_delegate(&f.database, &f.task_id, "delegate").unwrap().unwrap().id, next.id);
    }

    #[test]
    fn mid_turn_advisor_reapply_of_an_edited_model_recalibrates_the_assignment() {
        let mut f = fixture();
        let time = rfc3339_millis(f.now);
        f.database.connection().execute("INSERT INTO suplex_profiles (id,name,role,avatar_seed,provider,model,reasoning_level,service_tier,created_at,updated_at) VALUES ('rater-profile','Rater','root','rater','codex','gpt-6.3-astra','high','default',?1,?1)", [&time]).unwrap();
        f.database.connection().execute(
            "UPDATE suplex_task_controls SET workflow = 'refine_pull_request', advisor_profiles_json = ?1 WHERE task_id = ?2",
            rusqlite::params![json!({"rater":{"profileId":"rater-profile","provider":"codex","model":"gpt-6.3-astra","reasoningLevel":"high","serviceTier":"default"}}).to_string(), &f.task_id],
        ).unwrap();
        let root = reserve_root(&mut f.database, &f.task_id, f.now).unwrap();
        let range = crate::coordination::workflows::ReviewRange { base_sha: "a".repeat(40), head_sha: "b".repeat(40), files: vec!["src/lib.rs".into()], commits: vec!["b".repeat(40)], patch_digest: None };
        let prompt = root_prompts::compose_advisor_assignment(&root_prompts::AdvisorAssignment {
            role: "rater", target_model: Some("gpt-6.3-astra"), objective: "Rate the pull request", configuration: &json!({"runProjectTests":true}),
            visual_evidence: "off", repository: "owner/repo", head_branch: "feature", base_branch: "main", pull_request_number: Some(12), range: &range,
            evidence_directory: "/tmp/evidence", attachments: &[], brief: None, prior_findings: None, repair_evidence: None, review_round: None, prior_ratings: None,
        });
        assert!(prompt.contains("Model calibration"));
        let input = json!({"kind":"advisor","role":"rater","range":range,"evidenceDirectory":"/tmp/evidence","evidenceSha256":"a","verificationTurnIds":[],"promptCalibration":"astra-review-v1"});
        let old = launch_advisor(&mut f.database, &root, "rater", &prompt, &input, f.now).unwrap();
        edit_profile(&f, "rater-profile", "provider = 'claude-code', model = 'claude-fable-5-2'");
        let reapply = request("rater", "rater-profile", Some(&old.id), "rater-profile", "", false, None);
        select_delegate(&mut f.database, &f.task_id, &reapply, "user_development", f.now).unwrap();
        let rater = &control_json(&f, "advisor_profiles_json")["rater"];
        assert_eq!((rater["provider"].as_str(), rater["model"].as_str()), (Some("claude-code"), Some("claude-fable-5-2")));
        let (id, saved_input): (String, String) = f.database.connection().query_row("SELECT id,workflow_input_json FROM suplex_task_sessions WHERE task_id = ?1 AND kind = 'worker' AND advisor_role = 'rater' AND is_current = 1", [&f.task_id], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
        assert_ne!(id, old.id);
        let next_prompt = turns(&f, &id).join("\n");
        assert!(next_prompt.contains("Objective:\nRate the pull request"));
        assert!(!next_prompt.contains("Model calibration"));
        assert!(serde_json::from_str::<serde_json::Value>(&saved_input).unwrap().get("promptCalibration").is_none());
    }

    #[test]
    fn coordinator_reapply_of_an_edited_profile_installs_a_successor_with_new_settings() {
        let mut f = fixture();
        // Before the Coordinator has a session, the first selection reserves one with the profile.
        let first = request("root", "root", None, "new-root", "", false, None);
        select_initial_root(&mut f.database, &f.task_id, &first, "user_development", f.now).unwrap();
        let root = current_root(&f.database, &f.task_id).unwrap().unwrap();
        let root_turns = turns(&f, &root.id).len();
        edit_profile(&f, "new-root", "model = 'edited-model', reasoning_level = 'high'");
        // The same request can only come from a dialog read before that session
        // existed. It stays a retry; a fresh dialog read sends the session and
        // replaces the Coordinator below.
        select_initial_root(&mut f.database, &f.task_id, &first, "user_development", f.now).unwrap();
        assert_eq!(current_root(&f.database, &f.task_id).unwrap().unwrap().id, root.id);
        assert_eq!(turns(&f, &root.id).len(), root_turns);
        let reapply = crate::tasks::control::TaskCoordinatorReplacementBody { session_id: root.id.clone(), root_profile_id: "new-root".into(), handoff: Some(String::new()), resume: false, question_id: None };
        let successor = replace_coordinator(&mut f.database, &f.task_id, &reapply, "Start", f.now).unwrap();
        assert_ne!(successor.id, root.id);
        let profile = successor.profile.as_ref().unwrap();
        assert_eq!((profile.profile_id.as_str(), profile.model.as_str()), ("new-root", "edited-model"));
        assert_eq!(control_json(&f, "root_profile_json")["model"], "edited-model");
        let sessions = session_count(&f);
        assert_eq!(replace_coordinator(&mut f.database, &f.task_id, &reapply, "Start", f.now).unwrap().id, successor.id);
        assert_eq!(session_count(&f), sessions);
    }

    #[test]
    fn legacy_snapshots_match_the_resolved_defaults() {
        let legacy: TaskProfile = serde_json::from_value(json!({"profileId":"p","provider":"codex","model":"m","reasoningLevel":"medium","serviceTier":"default"})).unwrap();
        let resolved: TaskProfile = serde_json::from_value(json!({"profileId":"p","provider":"codex","model":"m","reasoningLevel":"medium","serviceTier":"default","providerInstanceId":null,"instanceHomeDirectory":null,"accountMode":"single"})).unwrap();
        assert!(resolved.same_settings(&legacy));
        let bound = TaskProfile { account_bound: Some(true), ..resolved.clone() };
        assert!(resolved.same_settings(&bound));
        for edited in [
            TaskProfile { account_mode: Some(crate::tasks::control::ProviderAccountMode::Cascade), ..resolved.clone() },
            TaskProfile { provider_instance_id: Some(Some("instance".into())), ..resolved.clone() },
            TaskProfile { instance_home_directory: Some(Some("/home/agent".into())), ..resolved.clone() },
            TaskProfile { model: "other".into(), ..resolved.clone() },
        ] {
            assert!(!edited.same_settings(&legacy));
        }
    }
}
