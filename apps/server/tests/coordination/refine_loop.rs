#[cfg(test)]
mod refine_loop_tests {
    use super::*;
    use crate::{
        coordination::{
            root_controller::{self, WorkerAssignment},
            root_prompts::{
                self, ACCEPT_CURRENT_DESCRIPTION, ACCEPT_CURRENT_LABEL, AdvisorAssignment,
                CANCEL_TASK_DESCRIPTION, CANCEL_TASK_LABEL, ONE_MORE_ROUND_LABEL,
            },
            worker_evidence::{self, EvidenceField, EvidencePosition, EvidenceQuery},
            workflows::{
                self, LocalSourceFacts, RefineLoopBreakReason, RefineLoopDecision, RefineLoopState,
                RefineRoundRecord, ReviewRange, Workflow, WorkflowState,
            },
        },
        http::contracts::task_reads::{WorkerAssignmentMode, WorkerAssignmentPurpose},
        identity::auth,
        platform::database::OpenMode,
        runtimes::native::NativeTool,
        tasks::{
            control::{TaskStatus, TurnRow},
            repository::{self, PreparedTask, TaskCreator},
        },
    };
    use serde_json::{Map, Value, json};
    use std::path::PathBuf;

    struct RefineFixture {
        directory: PathBuf,
        database: SuplexDatabase,
        task_id: String,
        root: SessionRow,
        now: DateTime<Utc>,
    }

    impl Drop for RefineFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.directory);
        }
    }

    fn sha(letter: char) -> String {
        letter.to_string().repeat(40)
    }

    fn review_range(head: char) -> ReviewRange {
        ReviewRange {
            base_sha: sha('a'),
            head_sha: sha(head),
            files: vec!["src/lib.rs".into()],
            commits: vec![sha(head)],
            patch_digest: Some(letter_digest(head)),
        }
    }

    fn letter_digest(letter: char) -> String {
        letter.to_string().repeat(64)
    }

    fn refine_fixture() -> RefineFixture {
        let directory = std::env::temp_dir().join(format!("suplex-refine-loop-{}", Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let now = DateTime::parse_from_rfc3339("2026-10-01T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut database =
            SuplexDatabase::open(&directory.join("suplex.sqlite"), OpenMode::Migrate).unwrap();
        let user = auth::development_sign_in(&mut database, now).unwrap().user;
        let stamp = rfc3339_millis(now);
        database
            .connection()
            .execute(
                "INSERT INTO suplex_companies (id,name,status,created_at) VALUES ('company_refine','Refine','active',?1)",
                [&stamp],
            )
            .unwrap();
        database
            .connection()
            .execute(
                "INSERT INTO suplex_projects (id,company_id,name,repository_path,worktree_root,repository_identity,base_branch,setup_command,verification_command,root_profile_id,worker_profile_id,created_at,updated_at) VALUES ('project_refine','company_refine','Refine','/tmp/refine-repo','/tmp/refine-worktrees',NULL,'main','','','profile_root','profile_worker',?1,?1)",
                [&stamp],
            )
            .unwrap();
        let profile = json!({
            "profileId": "profile_root",
            "provider": "codex",
            "model": "gpt-6-sol",
            "reasoningLevel": "medium",
            "serviceTier": "default"
        });
        let task = repository::create(
            &mut database,
            &PreparedTask {
                id: repository::new_task_id(),
                company_id: "company_refine".into(),
                project_id: "project_refine".into(),
                title: "Repair pull request".into(),
                description: "Repair findings until merge ready".into(),
                configuration: json!({
                    "branch": "feature-refine",
                    "baseBranch": "main",
                    "visualEvidence": "off",
                    "runProjectTests": true
                }),
                idempotency_key: format!("refine-{}", Uuid::new_v4()),
                request_hash: "refine-hash".into(),
                creator: TaskCreator::User(user.id),
                delivery_target: "merged".into(),
                delivery_intent: serde_json::from_value(json!({
                    "repository": "owner/repo",
                    "headBranch": "feature-refine",
                    "baseBranch": "main",
                    "baselineSha": sha('a'),
                    "pullRequestNumber": 42
                }))
                .unwrap(),
                root_profile: serde_json::from_value(profile.clone()).unwrap(),
                worker_profile: serde_json::from_value(profile.clone()).unwrap(),
                advisor_profiles: serde_json::from_value(json!({ "rater": profile })).unwrap(),
                issue: None,
                start_queued: true,
                copied_from_task_id: None,
                depends_on: vec![],
                pull_request_dependencies: vec![],
                workflow: Workflow::RefinePullRequest,
            },
            now,
        )
        .unwrap()
        .task;
        database
            .connection()
            .execute(
                "UPDATE suplex_task_controls SET workflow = 'refine_pull_request', worktree_json = ?1 WHERE task_id = ?2",
                params![
                    json!({
                        "path": "/tmp/refine-worktrees/feature-refine",
                        "branch": "feature-refine",
                        "baseSha": sha('a'),
                        "headSha": sha('b'),
                        "dirty": false
                    })
                    .to_string(),
                    task.id
                ],
            )
            .unwrap();
        let root = reserve_root(&mut database, &task.id, now).unwrap();
        RefineFixture {
            directory,
            database,
            task_id: task.id,
            root,
            now,
        }
    }

    fn rater_result_json(rating: i64, findings: &[&str], verification: &str) -> Value {
        json!({
            "role": "rater",
            "rating": rating,
            "blockingFindings": findings,
            "verification": verification,
            "verificationSummary": "checks observed",
            "summary": format!("Rated {rating}/10")
        })
    }

    fn run_rater_round(
        f: &mut RefineFixture,
        range: &ReviewRange,
        receipt: &str,
        result: Option<Value>,
        invalid_reason: Option<&str>,
    ) -> (SessionRow, TurnRow, DelegateResultOutcome) {
        f.now += chrono::Duration::seconds(10);
        let input = json!({
            "kind": "advisor",
            "role": "rater",
            "range": range,
            "evidenceDirectory": "/tmp/evidence",
            "evidenceSha256": "e".repeat(64),
            "verificationTurnIds": []
        });
        let session = launch_advisor(
            &mut f.database,
            &f.root,
            "rater",
            "Rate the pull request",
            &input,
            f.now,
        )
        .unwrap();
        let turn = pending_turns(&f.database, &session.id).unwrap().remove(0);
        let review = json!({
            "result": result.clone().unwrap_or(Value::Null),
            "invalidReason": invalid_reason
        });
        let observation = json!({
            "state": "completed",
            "text": format!("Rater report for {}", turn.id),
            "advisor": {
                "role": "rater",
                "result": result.clone().unwrap_or(Value::Null),
                "invalidReason": invalid_reason
            }
        })
        .to_string();
        let wake = root_prompts::advisor_result_wake(
            "rater",
            receipt,
            Some(&turn.id),
            result.is_some(),
            "Rating recorded.",
            &observation,
        );
        let outcome = record_delegate_result(
            &mut f.database,
            &StandardWorkerResult {
                task_id: &f.task_id,
                session_id: &session.id,
                generation: session.generation,
                receipt_id: receipt,
                observation: &observation,
                native_turn_id: Some(&turn.id),
                wake_prompt: &wake,
                review: Some(&review),
            },
            f.now,
        )
        .unwrap();
        (session, turn, outcome)
    }

    fn root_turn_count(database: &SuplexDatabase, root_id: &str) -> i64 {
        database
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM suplex_task_turns WHERE session_id = ?1",
                [root_id],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn latest_root_prompt(database: &SuplexDatabase, root_id: &str) -> String {
        database
            .connection()
            .query_row(
                "SELECT prompt_text FROM suplex_task_turns WHERE session_id = ?1 ORDER BY created_at DESC, id DESC LIMIT 1",
                [root_id],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn sample_round(
        round: u32,
        rating: i64,
        findings: &[&str],
        verification: &str,
    ) -> RefineRoundRecord {
        let blocking_findings = findings
            .iter()
            .map(|text| (*text).to_owned())
            .collect::<Vec<_>>();
        let finding_signatures = workflows::finding_signatures(&blocking_findings);
        RefineRoundRecord {
            round,
            turn_id: format!("turn_{round}"),
            head_sha: sha('b'),
            rating,
            verification: verification.into(),
            blocking_findings,
            finding_signatures,
            recorded_at: "2026-10-01T12:00:00.000Z".into(),
        }
    }

    #[test]
    fn legacy_workflow_state_deserializes_without_refine_loop_and_hydrates_from_reviews() {
        let range = review_range('b');
        let legacy_json = json!({
            "version": 1,
            "reviews": [
                {
                    "sessionId": "s_rev",
                    "turnId": "t_rev",
                    "role": "reviewer",
                    "range": range,
                    "result": { "role": "reviewer", "approved": false, "blockingFindings": ["other"], "verification": "passed" },
                    "invalidReason": null,
                    "recordedAt": "2026-10-01T11:00:00.000Z"
                },
                {
                    "sessionId": "s_r1",
                    "turnId": "t_r1",
                    "role": "rater",
                    "range": range,
                    "result": rater_result_json(8, &["src/lib.rs:12: missing check."], "passed"),
                    "invalidReason": null,
                    "recordedAt": "2026-10-01T11:05:00.000Z"
                },
                {
                    "sessionId": "s_r_bad",
                    "turnId": "t_r_bad",
                    "role": "rater",
                    "range": range,
                    "result": null,
                    "invalidReason": "malformed json",
                    "recordedAt": "2026-10-01T11:06:00.000Z"
                },
                {
                    "sessionId": "s_r2",
                    "turnId": "t_r2",
                    "role": "rater",
                    "range": range,
                    "result": rater_result_json(8, &["src/lib.rs:18: missing check"], "passed"),
                    "invalidReason": null,
                    "recordedAt": "2026-10-01T11:10:00.000Z"
                }
            ],
            "acceptedDelivery": null,
            "deliveryWait": null,
            "completion": null,
            "toolOwner": null
        });
        let state: WorkflowState = serde_json::from_value(legacy_json.clone()).unwrap();
        assert!(state.refine_loop.is_none());
        assert_eq!(workflows::completed_rater_rounds(&state), 2);
        assert_eq!(workflows::prior_rater_ratings(&state), vec![8, 8]);

        let hydrated = workflows::hydrate_refine_loop(&state);
        assert_eq!(hydrated.rounds.len(), 2);
        assert_eq!(hydrated.rounds[0].round, 1);
        assert_eq!(hydrated.rounds[0].turn_id, "t_r1");
        assert_eq!(hydrated.rounds[1].round, 2);
        assert_eq!(hydrated.rounds[1].turn_id, "t_r2");
        assert_eq!(
            hydrated.rounds[0].finding_signatures,
            hydrated.rounds[1].finding_signatures
        );

        // Persist legacy state onto an in-flight task, then finish round 3 with 8/10 -> pauses atomically.
        let mut f = refine_fixture();
        f.database
            .connection()
            .execute(
                "UPDATE suplex_task_controls SET workflow_state_json = ?1 WHERE task_id = ?2",
                params![legacy_json.to_string(), f.task_id],
            )
            .unwrap();
        let before_root_turns = root_turn_count(&f.database, &f.root.id);
        let (_, _, outcome) = run_rater_round(
            &mut f,
            &range,
            "rcpt-legacy-3",
            Some(rater_result_json(
                8,
                &["src/lib.rs:24: missing check"],
                "passed",
            )),
            None,
        );
        assert!(matches!(outcome, DelegateResultOutcome::PausedForHuman));
        assert_eq!(root_turn_count(&f.database, &f.root.id), before_root_turns);
        let rows = root_observation_rows(&f.database, &f.task_id).unwrap();
        assert_eq!(rows.control.status, TaskStatus::WaitingHuman);
        let loop_state = rows.control.workflow_state.refine_loop.unwrap();
        assert_eq!(loop_state.rounds.len(), 3);
        assert_eq!(
            loop_state
                .rounds
                .iter()
                .map(|r| r.rating)
                .collect::<Vec<_>>(),
            vec![8, 8, 8]
        );
    }

    #[test]
    fn normal_refine_progression_completes_without_pausing_and_passes_delivery_gate() {
        let mut f = refine_fixture();
        let r1 = review_range('b');
        let r2 = review_range('c');
        let r3 = review_range('d');

        let (_, _, o1) = run_rater_round(
            &mut f,
            &r1,
            "rcpt-1",
            Some(rater_result_json(6, &["src/lib.rs:10: fix A"], "passed")),
            None,
        );
        assert!(matches!(o1, DelegateResultOutcome::Woke(_)));

        let (_, _, o2) = run_rater_round(
            &mut f,
            &r2,
            "rcpt-2",
            Some(rater_result_json(8, &["src/lib.rs:20: fix B"], "passed")),
            None,
        );
        assert!(matches!(o2, DelegateResultOutcome::Woke(_)));

        let (_, _, o3) = run_rater_round(
            &mut f,
            &r3,
            "rcpt-3",
            Some(rater_result_json(9, &[], "passed")),
            None,
        );
        assert!(matches!(o3, DelegateResultOutcome::Woke(_)));

        let rows = root_observation_rows(&f.database, &f.task_id).unwrap();
        assert_eq!(rows.control.status, TaskStatus::Active);
        assert_eq!(
            workflows::workflow_ready_for_delivery(
                Workflow::RefinePullRequest,
                &rows.control.workflow_state,
                &rows.sessions,
                &rows.turns,
                &r3,
            ),
            Ok(())
        );
    }

    #[test]
    fn score_plateau_patterns_pause_atomically_and_dedupe_duplicate_receipts() {
        // Pure detector patterns.
        let eval = |scores: &[i64]| {
            let rounds = scores
                .iter()
                .enumerate()
                .map(|(idx, &score)| {
                    sample_round(
                        (idx + 1) as u32,
                        score,
                        &[&format!("src/f{idx}.rs: defect {idx}")],
                        "passed",
                    )
                })
                .collect();
            workflows::evaluate_refine_loop(&RefineLoopState {
                rounds,
                ..RefineLoopState::default()
            })
        };
        assert_eq!(
            eval(&[8, 8, 8]),
            RefineLoopDecision::Pause(RefineLoopBreakReason::ScorePlateau)
        );
        assert_eq!(eval(&[6, 8, 8]), RefineLoopDecision::Continue);
        assert_eq!(
            eval(&[6, 8, 8, 8]),
            RefineLoopDecision::Pause(RefineLoopBreakReason::ScorePlateau)
        );
        assert_eq!(
            eval(&[8, 7, 8]),
            RefineLoopDecision::Pause(RefineLoopBreakReason::ScorePlateau)
        );
        assert_eq!(eval(&[6, 7, 8]), RefineLoopDecision::Continue);

        // Passing 9/10 never pauses even after flat 8s.
        let passing = RefineLoopState {
            rounds: vec![
                sample_round(1, 8, &["src/a.rs: bug"], "passed"),
                sample_round(2, 8, &["src/b.rs: bug"], "passed"),
                sample_round(3, 9, &[], "passed"),
            ],
            ..RefineLoopState::default()
        };
        assert_eq!(
            workflows::evaluate_refine_loop(&passing),
            RefineLoopDecision::Continue
        );

        // End-to-end atomic pause on 8 -> (invalid) -> 8 -> 8, plus duplicate receipt idempotency.
        let mut f = refine_fixture();
        let range = review_range('b');

        let (_, _, o1) = run_rater_round(
            &mut f,
            &range,
            "rcpt-p1",
            Some(rater_result_json(8, &["src/a.rs:10: first"], "passed")),
            None,
        );
        assert!(matches!(o1, DelegateResultOutcome::Woke(_)));

        // Invalid report does not count as a round or pause.
        let (_, _, o_bad) =
            run_rater_round(&mut f, &range, "rcpt-bad", None, Some("malformed json"));
        assert!(matches!(o_bad, DelegateResultOutcome::Woke(_)));

        let (_, _, o2) = run_rater_round(
            &mut f,
            &range,
            "rcpt-p2",
            Some(rater_result_json(8, &["src/b.rs:20: second"], "passed")),
            None,
        );
        assert!(matches!(o2, DelegateResultOutcome::Woke(_)));

        let root_turns_before_pause = root_turn_count(&f.database, &f.root.id);
        let (session3, turn3, o3) = run_rater_round(
            &mut f,
            &range,
            "rcpt-p3",
            Some(rater_result_json(8, &["src/c.rs:30: third"], "passed")),
            None,
        );
        assert!(matches!(o3, DelegateResultOutcome::PausedForHuman));
        assert_eq!(
            root_turn_count(&f.database, &f.root.id),
            root_turns_before_pause,
            "pausing must not enqueue a Coordinator wake turn"
        );

        let rows = root_observation_rows(&f.database, &f.task_id).unwrap();
        assert_eq!(rows.control.status, TaskStatus::WaitingHuman);
        assert!(rows.control.limit_pause.is_none());
        assert!(rows.control.workflow_state.delivery_wait.is_none());
        let question_id = rows.control.human_question_id.clone().expect("question id");
        let loop_state = rows
            .control
            .workflow_state
            .refine_loop
            .as_ref()
            .expect("refine loop state");
        assert_eq!(loop_state.rounds.len(), 3);
        assert_eq!(
            loop_state.pending_question_id.as_deref(),
            Some(question_id.as_str())
        );

        // STE copy and content checks.
        let question = rows
            .control
            .human_question
            .as_deref()
            .expect("question text");
        let title = question.lines().next().unwrap();
        assert!(title.ends_with('?'), "title must end with ?: {title}");
        assert!(question.contains(
            "Suplex keeps the worktree, the branch, the commits, and the review history."
        ));
        assert!(question.contains("Round 1: 8/10"));
        assert!(question.contains("Round 2: 8/10"));
        assert!(question.contains("Round 3: 8/10"));
        assert!(question.contains("src/c.rs:30: third"));
        for forbidden in ["—", ";", "…", "...", "don't", "didn't", "won't", "can't"] {
            assert!(
                !question.contains(forbidden),
                "STE forbids {forbidden:?} in question: {question}"
            );
        }
        let options = rows
            .control
            .human_question_options
            .as_array()
            .expect("options array");
        assert_eq!(options.len(), 3);
        assert_eq!(options[0]["label"], ACCEPT_CURRENT_LABEL);
        assert_eq!(options[1]["label"], ONE_MORE_ROUND_LABEL);
        assert_eq!(options[2]["label"], CANCEL_TASK_LABEL);
        for option in options {
            let label = option["label"].as_str().unwrap();
            let desc = option["description"].as_str().unwrap();
            for forbidden in ["—", ";", "…", "...", "don't", "didn't", "won't", "can't"] {
                assert!(!label.contains(forbidden) && !desc.contains(forbidden));
            }
        }

        // Duplicate receipt must not double-count rounds, change question_id, or wake Coordinator.
        let dup_review = json!({
            "result": rater_result_json(8, &["src/c.rs:30: third"], "passed"),
            "invalidReason": null
        });
        let dup = record_delegate_result(
            &mut f.database,
            &StandardWorkerResult {
                task_id: &f.task_id,
                session_id: &session3.id,
                generation: session3.generation,
                receipt_id: "rcpt-p3",
                observation: "{}",
                native_turn_id: Some(&turn3.id),
                wake_prompt: "unused",
                review: Some(&dup_review),
            },
            f.now,
        )
        .unwrap();
        assert!(matches!(dup, DelegateResultOutcome::NoWake));
        let after_dup = root_observation_rows(&f.database, &f.task_id).unwrap();
        assert_eq!(
            after_dup.control.human_question_id.as_deref(),
            Some(question_id.as_str())
        );
        assert_eq!(
            after_dup
                .control
                .workflow_state
                .refine_loop
                .unwrap()
                .rounds
                .len(),
            3
        );
        assert_eq!(
            root_turn_count(&f.database, &f.root.id),
            root_turns_before_pause
        );
    }

    #[test]
    fn oscillation_and_repeated_findings_handle_line_drift_and_ignore_empty_findings() {
        assert_eq!(
            workflows::normalize_finding_signature("  Src/Foo.rs:42:10: Missing null check.  "),
            workflows::normalize_finding_signature("src/foo.rs:99: missing null check!")
        );
        assert_eq!(
            workflows::normalize_finding_signature("src/foo.rs (line 42): missing check"),
            workflows::normalize_finding_signature("src/foo.rs (lines 50-58): missing check.")
        );
        assert_eq!(
            workflows::normalize_finding_signature("src/foo.rs:42-48: bug;"),
            workflows::normalize_finding_signature("src/foo.rs:L10-L20: bug")
        );

        // Oscillation [A] -> [B] -> [A] with non-improving rating (7 -> 8 -> 7) and line drift.
        let oscillating = RefineLoopState {
            rounds: vec![
                sample_round(1, 7, &["src/a.rs:10: null deref."], "passed"),
                sample_round(2, 8, &["src/b.rs:20: race condition"], "passed"),
                sample_round(3, 7, &["src/a.rs:42:8: null deref"], "passed"),
            ],
            ..RefineLoopState::default()
        };
        assert_eq!(
            workflows::evaluate_refine_loop(&oscillating),
            RefineLoopDecision::Pause(RefineLoopBreakReason::Oscillation)
        );

        // Same oscillation pattern with strictly improving rating (6 -> 7 -> 8) continues.
        let improving_osc = RefineLoopState {
            rounds: vec![
                sample_round(1, 6, &["src/a.rs:10: null deref"], "passed"),
                sample_round(2, 7, &["src/b.rs:20: race condition"], "passed"),
                sample_round(3, 8, &["src/a.rs:42: null deref"], "passed"),
            ],
            ..RefineLoopState::default()
        };
        assert_eq!(
            workflows::evaluate_refine_loop(&improving_osc),
            RefineLoopDecision::Continue
        );

        // Repeated finding set [A] -> [A] -> [A] across 3 rounds with line drift pauses even if rating climbs.
        let repeated = RefineLoopState {
            rounds: vec![
                sample_round(1, 6, &["src/a.rs:12:4: missing guard."], "passed"),
                sample_round(2, 7, &["src/a.rs:19: missing guard"], "passed"),
                sample_round(3, 8, &["src/a.rs:25:8: missing guard!"], "passed"),
            ],
            ..RefineLoopState::default()
        };
        assert_eq!(
            workflows::evaluate_refine_loop(&repeated),
            RefineLoopDecision::Pause(RefineLoopBreakReason::RepeatedFindings)
        );

        // Empty blockingFindings across 3 improving rounds must NOT falsely pause.
        let empty_findings = RefineLoopState {
            rounds: vec![
                sample_round(1, 6, &[], "missing"),
                sample_round(2, 7, &[], "missing"),
                sample_round(3, 8, &[], "missing"),
            ],
            ..RefineLoopState::default()
        };
        assert_eq!(
            workflows::evaluate_refine_loop(&empty_findings),
            RefineLoopDecision::Continue
        );

        // End-to-end DB pause on repeated findings with line drift.
        let mut f = refine_fixture();
        let range = review_range('b');
        assert!(matches!(
            run_rater_round(
                &mut f,
                &range,
                "rcpt-rep-1",
                Some(rater_result_json(6, &["src/a.rs:10: leak."], "passed")),
                None
            )
            .2,
            DelegateResultOutcome::Woke(_)
        ));
        assert!(matches!(
            run_rater_round(
                &mut f,
                &range,
                "rcpt-rep-2",
                Some(rater_result_json(7, &["src/a.rs:18:2: leak"], "passed")),
                None
            )
            .2,
            DelegateResultOutcome::Woke(_)
        ));
        assert!(matches!(
            run_rater_round(
                &mut f,
                &range,
                "rcpt-rep-3",
                Some(rater_result_json(8, &["src/a.rs:24: leak!"], "passed")),
                None
            )
            .2,
            DelegateResultOutcome::PausedForHuman
        ));
        let rows = root_observation_rows(&f.database, &f.task_id).unwrap();
        assert_eq!(rows.control.status, TaskStatus::WaitingHuman);
        assert!(
            rows.control
                .human_question
                .as_deref()
                .unwrap()
                .contains("same blocking findings")
        );
    }

    #[test]
    fn human_accept_records_range_scoped_override_and_rejects_range_change_or_newer_review() {
        let mut f = refine_fixture();
        let r1 = review_range('b');
        let r2 = review_range('c');

        for idx in 1..=3 {
            run_rater_round(
                &mut f,
                &r1,
                &format!("rcpt-acc-{idx}"),
                Some(rater_result_json(8, &["src/lib.rs:5: minor"], "passed")),
                None,
            );
        }
        let paused = root_observation_rows(&f.database, &f.task_id).unwrap();
        assert_eq!(paused.control.status, TaskStatus::WaitingHuman);
        let question_id = paused.control.human_question_id.clone().unwrap();

        // Refused before user accepts.
        assert!(
            workflows::workflow_ready_for_delivery(
                Workflow::RefinePullRequest,
                &paused.control.workflow_state,
                &paused.sessions,
                &paused.turns,
                &r1,
            )
            .is_err()
        );

        // User accepts using the "{label}: {description}" wire format.
        let answer = format!("{ACCEPT_CURRENT_LABEL}: {ACCEPT_CURRENT_DESCRIPTION}");
        answer_human(
            &mut f.database,
            &f.task_id,
            &question_id,
            &answer,
            false,
            None,
            f.now + chrono::Duration::seconds(5),
        )
        .unwrap();

        let accepted = root_observation_rows(&f.database, &f.task_id).unwrap();
        assert_eq!(accepted.control.status, TaskStatus::Active);
        let loop_state = accepted
            .control
            .workflow_state
            .refine_loop
            .as_ref()
            .unwrap();
        assert!(loop_state.pending_question_id.is_none());
        assert_eq!(loop_state.accepted_override.as_ref(), Some(&r1));

        let prompt_json: Value =
            serde_json::from_str(&latest_root_prompt(&f.database, &f.root.id)).unwrap();
        assert_eq!(prompt_json["refineLoopDecision"], "accept_current");

        // Delivery allowed strictly for exact reviewed range r1.
        assert_eq!(
            workflows::workflow_ready_for_delivery(
                Workflow::RefinePullRequest,
                &accepted.control.workflow_state,
                &accepted.sessions,
                &accepted.turns,
                &r1,
            ),
            Ok(())
        );
        // Dirty worktree is still refused by delivery_decision.
        assert_eq!(
            workflows::delivery_decision(
                &accepted.control,
                &accepted.sessions,
                &accepted.turns,
                &r1,
                &LocalSourceFacts {
                    head_sha: Some(&r1.head_sha),
                    clean: false,
                },
                true,
            )
            .unwrap_err()
            .code,
            "worktree_dirty"
        );
        // Changed head_sha / range r2 is refused.
        assert!(
            workflows::workflow_ready_for_delivery(
                Workflow::RefinePullRequest,
                &accepted.control.workflow_state,
                &accepted.sessions,
                &accepted.turns,
                &r2,
            )
            .is_err()
        );

        // A newer Rater review supersedes and clears the override.
        run_rater_round(
            &mut f,
            &r1,
            "rcpt-acc-4",
            Some(rater_result_json(
                7,
                &["src/lib.rs:5: regression"],
                "passed",
            )),
            None,
        );
        let after_new = root_observation_rows(&f.database, &f.task_id).unwrap();
        assert!(
            after_new
                .control
                .workflow_state
                .refine_loop
                .as_ref()
                .unwrap()
                .accepted_override
                .is_none()
        );
        assert!(
            workflows::workflow_ready_for_delivery(
                Workflow::RefinePullRequest,
                &after_new.control.workflow_state,
                &after_new.sessions,
                &after_new.turns,
                &r1,
            )
            .is_err()
        );
    }

    #[test]
    fn human_continue_grants_one_guided_round_and_repauses_or_delivers() {
        let mut f = refine_fixture();
        let r1 = review_range('b');
        let mut last_turn_id = String::new();
        for idx in 1..=3 {
            let (_, turn, _) = run_rater_round(
                &mut f,
                &r1,
                &format!("rcpt-cont-{idx}"),
                Some(rater_result_json(
                    8,
                    &["src/lib.rs:10: handle empty input"],
                    "passed",
                )),
                None,
            );
            last_turn_id = turn.id;
        }
        let paused = root_observation_rows(&f.database, &f.task_id).unwrap();
        assert_eq!(paused.control.status, TaskStatus::WaitingHuman);
        let q1 = paused.control.human_question_id.clone().unwrap();

        // Answer with the fixed "Continue with one repair round" label.
        answer_human(
            &mut f.database,
            &f.task_id,
            &q1,
            ONE_MORE_ROUND_LABEL,
            false,
            None,
            f.now + chrono::Duration::seconds(5),
        )
        .unwrap();
        let resumed = root_observation_rows(&f.database, &f.task_id).unwrap();
        assert_eq!(resumed.control.status, TaskStatus::Active);
        let loop_state = resumed.control.workflow_state.refine_loop.as_ref().unwrap();
        assert_eq!(loop_state.reset_after_round, 3);
        assert_eq!(loop_state.remaining_guided_rounds, Some(1));
        assert!(loop_state.pending_question_id.is_none());

        let prompt_json: Value =
            serde_json::from_str(&latest_root_prompt(&f.database, &f.root.id)).unwrap();
        assert_eq!(prompt_json["refineLoopDecision"], "one_more_round");
        assert_eq!(prompt_json["latestAdvisorTurnId"], last_turn_id);
        assert_eq!(
            prompt_json["remainingFindings"],
            json!(["src/lib.rs:10: handle empty input"])
        );

        // Non-passing guided round 4 exhausts the guided round and re-pauses atomically.
        let r2 = review_range('c');
        let (_, turn4, o4) = run_rater_round(
            &mut f,
            &r2,
            "rcpt-cont-4",
            Some(rater_result_json(
                8,
                &["src/lib.rs:15: still missing empty guard"],
                "passed",
            )),
            None,
        );
        assert!(matches!(o4, DelegateResultOutcome::PausedForHuman));
        let repaused = root_observation_rows(&f.database, &f.task_id).unwrap();
        assert_eq!(repaused.control.status, TaskStatus::WaitingHuman);
        assert!(
            repaused
                .control
                .human_question
                .as_deref()
                .unwrap()
                .contains("extra repair round")
        );
        let q2 = repaused.control.human_question_id.clone().unwrap();

        // Answer with custom "Other" text -> grants 1 guided round again with latest turn4 id.
        answer_human(
            &mut f.database,
            &f.task_id,
            &q2,
            "Return Ok(Vec::new()) on empty input and add a unit test.",
            false,
            None,
            f.now + chrono::Duration::seconds(5),
        )
        .unwrap();
        let prompt2: Value =
            serde_json::from_str(&latest_root_prompt(&f.database, &f.root.id)).unwrap();
        assert_eq!(prompt2["refineLoopDecision"], "one_more_round");
        assert_eq!(prompt2["latestAdvisorTurnId"], turn4.id);

        // Passing round 5 clears remaining_guided_rounds, wakes Coordinator, and passes delivery gate.
        let r3 = review_range('d');
        let (_, _, o5) = run_rater_round(
            &mut f,
            &r3,
            "rcpt-cont-5",
            Some(rater_result_json(9, &[], "passed")),
            None,
        );
        assert!(matches!(o5, DelegateResultOutcome::Woke(_)));
        let passed = root_observation_rows(&f.database, &f.task_id).unwrap();
        assert_eq!(passed.control.status, TaskStatus::Active);
        assert_eq!(
            passed
                .control
                .workflow_state
                .refine_loop
                .as_ref()
                .unwrap()
                .remaining_guided_rounds,
            None
        );
        assert_eq!(
            workflows::workflow_ready_for_delivery(
                Workflow::RefinePullRequest,
                &passed.control.workflow_state,
                &passed.sessions,
                &passed.turns,
                &r3,
            ),
            Ok(())
        );
    }

    #[test]
    fn human_cancel_instructs_coordinator_to_stop_task() {
        let mut f = refine_fixture();
        let range = review_range('b');
        for idx in 1..=3 {
            run_rater_round(
                &mut f,
                &range,
                &format!("rcpt-cancel-{idx}"),
                Some(rater_result_json(8, &["src/lib.rs:9: blocker"], "passed")),
                None,
            );
        }
        let paused = root_observation_rows(&f.database, &f.task_id).unwrap();
        let q = paused.control.human_question_id.clone().unwrap();
        let answer = format!("{CANCEL_TASK_LABEL}: {CANCEL_TASK_DESCRIPTION}");
        answer_human(
            &mut f.database,
            &f.task_id,
            &q,
            &answer,
            false,
            None,
            f.now + chrono::Duration::seconds(5),
        )
        .unwrap();
        let after = root_observation_rows(&f.database, &f.task_id).unwrap();
        assert_eq!(after.control.status, TaskStatus::Active);
        assert!(
            after
                .control
                .workflow_state
                .refine_loop
                .as_ref()
                .unwrap()
                .accepted_override
                .is_none()
        );
        let prompt_json: Value =
            serde_json::from_str(&latest_root_prompt(&f.database, &f.root.id)).unwrap();
        assert_eq!(prompt_json["refineLoopDecision"], "cancel_task");
        assert!(
            prompt_json["instruction"]
                .as_str()
                .unwrap()
                .contains("stop_task")
        );
    }

    #[test]
    fn reopen_delivered_resets_stagnation_window_and_clears_override_and_guided_state() {
        let mut f = refine_fixture();
        let range = review_range('b');
        for idx in 1..=3 {
            run_rater_round(
                &mut f,
                &range,
                &format!("rcpt-reopen-{idx}"),
                Some(rater_result_json(8, &["src/lib.rs:9: blocker"], "passed")),
                None,
            );
        }
        let paused = root_observation_rows(&f.database, &f.task_id).unwrap();
        let q = paused.control.human_question_id.clone().unwrap();
        answer_human(
            &mut f.database,
            &f.task_id,
            &q,
            ACCEPT_CURRENT_LABEL,
            false,
            None,
            f.now + chrono::Duration::seconds(5),
        )
        .unwrap();
        mark_delivered(
            &mut f.database,
            &f.task_id,
            f.now + chrono::Duration::seconds(10),
        )
        .unwrap();

        let delivered = root_observation_rows(&f.database, &f.task_id).unwrap();
        reopen_delivered(
            &f.database,
            &f.task_id,
            delivered.control.root_session_id.as_deref(),
            &delivered.control.workflow_state,
            &rfc3339_millis(f.now + chrono::Duration::seconds(20)),
        )
        .unwrap();

        let reopened = root_observation_rows(&f.database, &f.task_id).unwrap();
        assert_eq!(reopened.control.status, TaskStatus::Active);
        let loop_state = reopened
            .control
            .workflow_state
            .refine_loop
            .as_ref()
            .unwrap();
        assert_eq!(loop_state.reset_after_round, 3);
        assert_eq!(loop_state.remaining_guided_rounds, None);
        assert!(loop_state.accepted_override.is_none());
        assert!(loop_state.pending_question_id.is_none());

        // Follow-up round 4 gets a fresh window and does NOT immediately pause.
        let (_, _, o4) = run_rater_round(
            &mut f,
            &review_range('c'),
            "rcpt-reopen-4",
            Some(rater_result_json(
                8,
                &["src/lib.rs:12: follow-up"],
                "passed",
            )),
            None,
        );
        assert!(matches!(o4, DelegateResultOutcome::Woke(_)));
        assert_eq!(
            root_observation_rows(&f.database, &f.task_id)
                .unwrap()
                .control
                .status,
            TaskStatus::Active
        );
    }

    #[test]
    fn rater_round_3_adds_nit_suppression_while_rounds_1_2_and_other_roles_stay_unchanged() {
        let range = ReviewRange {
            base_sha: sha('a'),
            head_sha: sha('b'),
            files: vec!["src/a.ts".into(), "src/b.ts".into()],
            commits: vec![sha('b')],
            patch_digest: None,
        };
        let attachments = [
            crate::coordination::workflow_evidence::ManifestAttachment {
                artifact_id: "img_1".into(),
                path: Some("attachments/img_1.png".into()),
                error: None,
            },
            crate::coordination::workflow_evidence::ManifestAttachment {
                artifact_id: "img_2".into(),
                path: None,
                error: Some("gone".into()),
            },
        ];
        let findings = ["src/a.ts: bug".to_owned()];
        let repairs = ["Turn t1: fixed".to_owned()];
        let cfg = json!({"runProjectTests":true});

        let compose_rater = |round: Option<u32>, ratings: Option<&[i64]>, model: Option<&str>| {
            root_prompts::compose_advisor_assignment(&AdvisorAssignment {
                role: "rater",
                target_model: model,
                objective: "Repair it",
                configuration: &cfg,
                visual_evidence: "off",
                repository: "owner/repo",
                head_branch: "feature",
                base_branch: "main",
                pull_request_number: Some(7),
                range: &range,
                evidence_directory: "/tmp/evidence_1",
                attachments: &attachments,
                brief: None,
                prior_findings: Some(&findings),
                repair_evidence: Some(&repairs),
                review_round: round,
                prior_ratings: ratings,
            })
        };

        let expected_r1_r2 =
            include_str!("../../src/coordination/prompts/example_advisor_rater.txt");
        assert_eq!(compose_rater(None, None, None), expected_r1_r2);
        assert_eq!(compose_rater(Some(1), Some(&[]), None), expected_r1_r2);
        assert_eq!(compose_rater(Some(2), Some(&[6]), None), expected_r1_r2);

        let r3 = compose_rater(Some(3), Some(&[6, 8]), None);
        assert!(r3.contains("Late-round review focus (round 3): Prior ratings: 6/10 -> 8/10."));
        assert!(r3.contains("unresolved prior blocking findings"));
        assert!(r3.contains("correctness, security, data-loss, behavioral regression, or necessary verification defects"));
        assert!(r3.contains("minor style, naming, formatting, or refactor nits"));
        assert!(
            r3.find("Late-round review focus").unwrap() > r3.find("Evidence directory:").unwrap(),
            "late-round focus must sit after Evidence directory"
        );

        // Recalibration between Astra and non-Astra still works cleanly on Round 3 prompts.
        let r3_astra = compose_rater(Some(3), Some(&[6, 8]), Some("gpt-6.3-astra"));
        assert_eq!(
            root_prompts::recalibrate_advisor_assignment(
                &r3_astra,
                "rater",
                Some("claude-fable-5-2")
            ),
            r3
        );

        // Non-Rater roles never receive late-round nit suppression.
        let reviewer_base = root_prompts::compose_advisor_assignment(&AdvisorAssignment {
            role: "reviewer",
            target_model: None,
            objective: "Build it",
            configuration: &json!({}),
            visual_evidence: "required",
            repository: "owner/repo",
            head_branch: "task",
            base_branch: "main",
            pull_request_number: None,
            range: &range,
            evidence_directory: "/tmp/evidence_2",
            attachments: &[],
            brief: Some("Plan and criteria"),
            prior_findings: None,
            repair_evidence: None,
            review_round: None,
            prior_ratings: None,
        });
        let reviewer_r5 = root_prompts::compose_advisor_assignment(&AdvisorAssignment {
            role: "reviewer",
            target_model: None,
            objective: "Build it",
            configuration: &json!({}),
            visual_evidence: "required",
            repository: "owner/repo",
            head_branch: "task",
            base_branch: "main",
            pull_request_number: None,
            range: &range,
            evidence_directory: "/tmp/evidence_2",
            attachments: &[],
            brief: Some("Plan and criteria"),
            prior_findings: None,
            repair_evidence: None,
            review_round: Some(5),
            prior_ratings: Some(&[6, 7, 8, 8]),
        });
        assert_eq!(reviewer_base, reviewer_r5);
    }

    #[test]
    fn valid_rater_wake_and_stale_rater_reference_name_exact_latest_advisor_turn_id() {
        let wake = root_prompts::advisor_result_wake(
            "rater",
            "rcpt-1",
            Some("turn_rater_latest"),
            true,
            "Rating 8/10 with 1 blocking finding(s); verification passed.",
            "{}",
        );
        assert!(wake.contains("Latest valid Rater advisorTurnId: turn_rater_latest."));
        assert!(wake.contains("with advisorTurnId set to turn_rater_latest."));

        let invalid_wake = root_prompts::advisor_result_wake(
            "rater",
            "r2",
            Some("turn_bad"),
            false,
            "bad json",
            "{}",
        );
        assert_eq!(
            invalid_wake,
            include_str!("../../src/coordination/prompts/example_wake_advisor_rater_invalid.txt")
        );

        // Test root_controller::rater_reference directly against persisted reviews/turns.
        let mut f = refine_fixture();
        let range = review_range('b');
        let assignment = |turn_id: Option<&str>| WorkerAssignment {
            plan: Some("Fix the blocker".into()),
            acceptance_criteria: vec!["Blocker fixed".into()],
            instruction: "Implement fix".into(),
            mode: WorkerAssignmentMode::Planned,
            purpose: WorkerAssignmentPurpose::Implementation,
            advisor_turn_id: turn_id.map(str::to_owned),
            advisor_session_id: None,
            candidate_turn_ids: None,
            candidate_session_ids: None,
        };

        // No Rater report yet.
        let rows_none = root_observation_rows(&f.database, &f.task_id).unwrap();
        let err_none = root_controller::rater_reference(&rows_none, &assignment(Some("turn_old")))
            .unwrap_err()
            .to_string();
        assert!(
            err_none
                .starts_with("advisorTurnId must be the latest valid Rater report for this task.")
        );
        assert!(err_none.contains("No Rater report exists yet"));

        // Two valid Rater turns: stale id rejected while naming the latest valid turn id.
        let (_, turn1, _) = run_rater_round(
            &mut f,
            &range,
            "rcpt-ref-1",
            Some(rater_result_json(7, &["src/a.rs: bug 1"], "passed")),
            None,
        );
        let (_, turn2, _) = run_rater_round(
            &mut f,
            &range,
            "rcpt-ref-2",
            Some(rater_result_json(8, &["src/a.rs: bug 2"], "passed")),
            None,
        );
        let rows_valid = root_observation_rows(&f.database, &f.task_id).unwrap();
        let err_stale = root_controller::rater_reference(&rows_valid, &assignment(Some(&turn1.id)))
            .unwrap_err()
            .to_string();
        assert!(
            err_stale
                .starts_with("advisorTurnId must be the latest valid Rater report for this task.")
        );
        assert!(err_stale.contains(&turn2.id));

        // Exact latest valid id succeeds.
        let (text, reference) =
            root_controller::rater_reference(&rows_valid, &assignment(Some(&turn2.id))).unwrap();
        assert!(text.contains(&turn2.id));
        assert_eq!(reference["turnId"], turn2.id);

        // When latest Rater report is invalid, error keeps prefix and explains it is invalid.
        let (_, turn3, _) =
            run_rater_round(&mut f, &range, "rcpt-ref-3", None, Some("malformed json"));
        let rows_invalid = root_observation_rows(&f.database, &f.task_id).unwrap();
        let err_invalid =
            root_controller::rater_reference(&rows_invalid, &assignment(Some(&turn2.id)))
                .unwrap_err()
                .to_string();
        assert!(
            err_invalid
                .starts_with("advisorTurnId must be the latest valid Rater report for this task.")
        );
        assert!(err_invalid.contains("invalid"));
        assert!(err_invalid.contains(&turn3.id));
    }

    #[test]
    fn worker_evidence_reports_total_tools_and_out_of_range_bounds_with_recovery_guidance() {
        let make_tool = |id: &str, output: &str| {
            let mut input = Map::new();
            input.insert("command".into(), json!("pnpm test"));
            NativeTool {
                id: id.into(),
                name: "command_execution".into(),
                status: "completed",
                input,
                output: Some(output.into()),
                error: None,
            }
        };
        let tools = vec![
            make_tool("t0", "hello"),
            make_tool("t1", "world"),
            make_tool("t2", "done!"),
        ];

        let index = worker_evidence::read(
            &tools,
            &EvidenceQuery {
                tool_id: None,
                field: None,
                position: None,
                cursor: None,
                max_characters: 2_000,
            },
        )
        .unwrap();
        assert_eq!(index["kind"], "index");
        assert_eq!(index["totalTools"], 3);

        let index_err = worker_evidence::read(
            &tools,
            &EvidenceQuery {
                tool_id: None,
                field: None,
                position: None,
                cursor: Some("index:10".into()),
                max_characters: 2_000,
            },
        )
        .unwrap_err();
        assert!(index_err.starts_with("Worker evidence cursor is out of range"));
        assert!(index_err.contains("totalTools is 3"));
        assert!(index_err.contains("0..=3"));
        assert!(index_err.contains("Omit cursor"));
        assert!(index_err.contains("nextCursor"));
        assert!(index_err.contains("turnId"));

        let field_err = worker_evidence::read(
            &tools,
            &EvidenceQuery {
                tool_id: Some("t0".into()),
                field: Some(EvidenceField::Output),
                position: Some(EvidencePosition::Head),
                cursor: Some("field:999".into()),
                max_characters: 2_000,
            },
        )
        .unwrap_err();
        assert!(field_err.starts_with("Worker evidence cursor is out of range"));
        assert!(field_err.contains("totalCharacters is 5"));
        assert!(field_err.contains("0..=5"));
        assert!(field_err.contains("Omit cursor"));
        assert!(field_err.contains("nextCursor"));
        assert!(field_err.contains("turnId"));
    }
}
