#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        identity::auth,
        integrations::github_delivery::Checks,
        platform::database::OpenMode,
        tasks::repository::{self, PreparedTask, TaskCreator},
    };
    use chrono::Utc;
    use std::fs;

    fn git(directory: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(directory)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    #[test]
    fn advisor_sees_the_pull_request_checks_github_reports() {
        let directory =
            std::env::temp_dir().join(format!("suplex-advisor-checks-{}", uuid::Uuid::new_v4()));
        let worktree = directory.join("work");
        fs::create_dir_all(&worktree).unwrap();
        git(&worktree, &["init", "-q", "-b", "main"]);
        git(&worktree, &["config", "user.name", "Evidence"]);
        git(
            &worktree,
            &["config", "user.email", "evidence@example.invalid"],
        );
        fs::write(worktree.join("a.txt"), "before\n").unwrap();
        git(&worktree, &["add", "."]);
        git(&worktree, &["commit", "-q", "-m", "base"]);
        let base_sha = git(&worktree, &["rev-parse", "HEAD"]);
        fs::write(worktree.join("a.txt"), "after\n").unwrap();
        git(&worktree, &["commit", "-q", "-am", "change"]);
        let head_sha = git(&worktree, &["rev-parse", "HEAD"]);

        let database_path = directory.join("suplex.sqlite");
        let mut database = SuplexDatabase::open(&database_path, OpenMode::Migrate).unwrap();
        let now = Utc::now();
        let user = auth::development_sign_in(&mut database, now).unwrap().user;
        let stamp = now.to_rfc3339();
        database.connection().execute("INSERT INTO suplex_companies (id,name,status,created_at) VALUES ('company_checks','Checks','active',?1)", [&stamp]).unwrap();
        database.connection().execute("INSERT INTO suplex_projects (id,company_id,name,repository_path,worktree_root,repository_identity,base_branch,setup_command,verification_command,root_profile_id,worker_profile_id,created_at,updated_at) VALUES ('project_checks','company_checks','Checks','/tmp/repo','/tmp/worktrees',NULL,'main','','','profile_root','profile_worker',?1,?1)", [&stamp]).unwrap();
        let task = repository::create(&mut database, &PreparedTask {
            id: repository::new_task_id(), company_id: "company_checks".into(), project_id: "project_checks".into(),
            title: "Refine the pull request".into(), description: "Review it".into(),
            configuration: json!({"branch":"task-checks","baseBranch":"main","verificationCommand":"make test","runProjectTests":true,"visualEvidence":"off"}),
            idempotency_key: "checks-1".into(), request_hash: "checks-hash".into(),
            creator: TaskCreator::User(user.id), delivery_target: "merged".into(),
            delivery_intent: serde_json::from_value(json!({"repository":"owner/repo","headBranch":"task-checks","baseBranch":"main","baselineSha":base_sha,"pullRequestNumber":7})).unwrap(),
            root_profile: serde_json::from_value(json!({"profileId":"profile_root","provider":"codex","model":"gpt-6-sol","reasoningLevel":"medium","serviceTier":"default"})).unwrap(),
            worker_profile: serde_json::from_value(json!({"profileId":"profile_worker","provider":"codex","model":"gpt-6-sol","reasoningLevel":"medium","serviceTier":"default"})).unwrap(),
            advisor_profiles: serde_json::from_value(json!({})).unwrap(), issue: None, start_queued: true,
            copied_from_task_id: None, depends_on: vec![], pull_request_dependencies: vec![], workflow: crate::coordination::workflows::Workflow::Standard,
        }, now).unwrap().task;
        database.connection().execute(
            "UPDATE suplex_task_controls SET worktree_json = ?1 WHERE task_id = ?2",
            rusqlite::params![json!({"path":worktree,"branch":"task-checks","baseSha":base_sha,"headSha":head_sha,"dirty":false}).to_string(), task.id],
        ).unwrap();
        let rows = root_session_store::root_observation_rows(&database, &task.id).unwrap();
        let range = ReviewRange {
            base_sha,
            head_sha: head_sha.clone(),
            files: vec!["a.txt".into()],
            commits: vec![head_sha.clone()],
            patch_digest: None,
        };
        let checks = Observation {
            exists: true,
            number: Some(7),
            head_sha: Some(head_sha.clone()),
            checks: Checks {
                total: 2,
                successful: 2,
                ..Checks::default()
            },
            ..Observation::default()
        };
        let verification = |checks: Option<&Observation>| -> Value {
            let written = prepare_advisor_evidence(
                &database,
                &database_path,
                &directory.join("artifacts"),
                &rows,
                &range,
                checks,
            )
            .unwrap();
            serde_json::from_str(
                &fs::read_to_string(written.evidence.directory.join("verification.json")).unwrap(),
            )
            .unwrap()
        };

        let observed = verification(Some(&checks));
        assert_eq!(observed["pullRequestChecks"]["headSha"], head_sha);
        assert_eq!(observed["pullRequestChecks"]["checks"]["successful"], 2);
        assert_eq!(verification(None)["pullRequestChecks"], Value::Null);
        fs::remove_dir_all(directory).unwrap();
    }

    fn make_evidence_fixture() -> (PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!(
            "suplex-advisor-evidence-reader-{}",
            uuid::Uuid::new_v4()
        ));
        let evidence_dir = base.join("evidence_1");
        let attachments_dir = evidence_dir.join("attachments");
        fs::create_dir_all(&attachments_dir).unwrap();
        fs::write(
            evidence_dir.join("manifest.json"),
            json!({
                "version": 1,
                "taskId": "task_demo",
                "files": ["src/lib.rs"],
                "commits": ["abc123"],
                "attachments": [
                    {"artifactId": "img_1", "path": "attachments/img_1.png", "error": null},
                    {"artifactId": "missing", "path": "attachments/missing.png", "error": "missing"},
                    {"artifactId": "escaped", "path": "../outside.txt", "error": null}
                ]
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            evidence_dir.join("patch.diff"),
            "diff --git a/a.txt b/a.txt\n-old\n+new café 🚀 日本語\n",
        )
        .unwrap();
        fs::write(
            evidence_dir.join("verification.json"),
            json!({"workerTurns": [], "pullRequestChecks": null}).to_string(),
        )
        .unwrap();
        fs::write(attachments_dir.join("img_1.png"), [0x89, b'P', b'N', b'G', 0x0d, 0x0a])
            .unwrap();
        fs::write(attachments_dir.join("notes.txt"), "extra attachment text\n").unwrap();
        // Unallowlisted file inside evidence_dir
        fs::write(evidence_dir.join("secret.txt"), "do not expose").unwrap();
        // Sibling-prefix directory and outside file
        let sibling = base.join("evidence_1_evil");
        fs::create_dir_all(&sibling).unwrap();
        fs::write(sibling.join("patch.diff"), "evil sibling").unwrap();
        fs::write(base.join("outside.txt"), "outside secret").unwrap();
        (base, evidence_dir)
    }

    #[test]
    fn list_and_read_evidence_resources_enforce_allowlist_jail_and_caps() {
        let (base, evidence_dir) = make_evidence_fixture();
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(
                base.join("outside.txt"),
                evidence_dir.join("attachments/escape.txt"),
            )
            .unwrap();
            symlink(
                evidence_dir.join("secret.txt"),
                evidence_dir.join("attachments/internal_secret.txt"),
            )
            .unwrap();
        }

        let entries = list_evidence_files(&evidence_dir).unwrap();
        let paths: Vec<&str> = entries
            .iter()
            .map(|entry| entry.relative_path.as_str())
            .collect();
        assert_eq!(
            paths,
            vec![
                "attachments/img_1.png",
                "attachments/notes.txt",
                "manifest.json",
                "patch.diff",
                "verification.json",
            ]
        );
        assert_eq!(entries[0].uri, "suplex-evidence:///attachments/img_1.png");
        assert_eq!(entries[0].mime_type, "image/png");
        assert_eq!(entries[2].mime_type, "application/json");
        assert_eq!(entries[3].mime_type, "text/x-diff");

        // Canonical URI text read
        let diff = read_evidence_resource(&evidence_dir, "suplex-evidence:///patch.diff").unwrap();
        assert_eq!(diff.mime_type, "text/x-diff");
        assert_eq!(diff.uri, "suplex-evidence:///patch.diff");
        assert_eq!(
            diff.content,
            EvidenceResourceContent::Text(
                "diff --git a/a.txt b/a.txt\n-old\n+new café 🚀 日本語\n".into()
            )
        );

        // file:// URI read inside evidence_dir
        let file_uri = url::Url::from_file_path(evidence_dir.join("patch.diff"))
            .unwrap()
            .to_string();
        let diff_via_file = read_evidence_resource(&evidence_dir, &file_uri).unwrap();
        assert_eq!(diff_via_file.content, diff.content);

        // Binary attachment read as base64 blob
        let img = read_evidence_resource(&evidence_dir, "suplex-evidence:///attachments/img_1.png")
            .unwrap();
        assert_eq!(img.mime_type, "image/png");
        assert_eq!(
            img.content,
            EvidenceResourceContent::Blob(BASE64_STANDARD.encode([0x89, b'P', b'N', b'G', 0x0d, 0x0a]))
        );

        // Security rejections
        let sibling_uri =
            url::Url::from_file_path(base.join("evidence_1_evil/patch.diff"))
                .unwrap()
                .to_string();
        let outside_uri = url::Url::from_file_path(base.join("outside.txt"))
            .unwrap()
            .to_string();
        for rejected_uri in [
            "suplex-evidence:///../outside.txt",
            "suplex-evidence:///attachments/../manifest.json",
            "suplex-evidence:///%2e%2e/outside.txt",
            "suplex-evidence:///secret.txt",
            "suplex-evidence:///attachments/escape.txt",
            "suplex-evidence:///attachments/internal_secret.txt",
            "suplex-evidence:///attachments",
            "http://example.com/patch.diff",
            &sibling_uri,
            &outside_uri,
        ] {
            let err = read_evidence_resource(&evidence_dir, rejected_uri).unwrap_err();
            assert!(
                matches!(err, EvidenceReadError::InvalidPath(_)),
                "expected InvalidPath for {rejected_uri}, got {err:?}"
            );
        }

        // Oversized text file returns actionable TooLarge error rather than truncating
        let oversized = "a".repeat((MAX_RESOURCE_TEXT_BYTES + 128) as usize);
        fs::write(evidence_dir.join("patch.diff"), &oversized).unwrap();
        let err = read_evidence_resource(&evidence_dir, "suplex-evidence:///patch.diff")
            .unwrap_err();
        let EvidenceReadError::TooLarge(message) = err else {
            panic!("expected TooLarge, got {err:?}");
        };
        assert!(message.contains("read_evidence"), "{message}");
        assert!(
            message.contains(&(MAX_RESOURCE_TEXT_BYTES + 128).to_string()),
            "{message}"
        );

        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn read_evidence_range_paginates_utf8_cleanly_and_rejects_unsafe_targets() {
        let (base, evidence_dir) = make_evidence_fixture();
        let utf8_patch = "header\n+café\n+🚀 rocket\n+日本語テスト\n+end\n";
        fs::write(evidence_dir.join("patch.diff"), utf8_patch).unwrap();

        // Paginate with a small chunk size that splits inside multi-byte UTF-8 sequences
        let mut reconstructed = String::new();
        let mut offset = 0;
        let mut calls = 0;
        loop {
            let chunk = read_evidence_range(&evidence_dir, "patch.diff", offset, Some(5)).unwrap();
            assert_eq!(chunk.path, "patch.diff");
            assert_eq!(chunk.offset, offset);
            assert_eq!(chunk.total_bytes, utf8_patch.len() as u64);
            assert!(chunk.bytes_read > 0);
            assert_eq!(chunk.bytes_read, chunk.content.len() as u64);
            reconstructed.push_str(&chunk.content);
            calls += 1;
            if chunk.eof {
                assert_eq!(chunk.next_offset, None);
                break;
            }
            offset = chunk.next_offset.unwrap();
            assert!(calls < 50, "pagination did not converge");
        }
        assert_eq!(reconstructed, utf8_patch);

        // Clean EOF at and past total_bytes
        let at_eof = read_evidence_range(
            &evidence_dir,
            "patch.diff",
            utf8_patch.len() as u64,
            Some(32),
        )
        .unwrap();
        assert!(at_eof.eof);
        assert_eq!(at_eof.bytes_read, 0);
        assert_eq!(at_eof.next_offset, None);
        assert_eq!(at_eof.content, "");

        let past_eof = read_evidence_range(
            &evidence_dir,
            "patch.diff",
            utf8_patch.len() as u64 + 100,
            Some(32),
        )
        .unwrap();
        assert!(past_eof.eof);
        assert_eq!(past_eof.bytes_read, 0);
        assert_eq!(past_eof.next_offset, None);

        // Mid-character starting offset rejected cleanly without panicking
        let rocket_pos = utf8_patch.find('🚀').unwrap() as u64;
        let mid_err =
            read_evidence_range(&evidence_dir, "patch.diff", rocket_pos + 1, Some(16)).unwrap_err();
        assert!(
            matches!(mid_err, EvidenceReadError::InvalidPath(_)),
            "got {mid_err:?}"
        );

        // Binary attachment rejected with pointer to resources/read
        let bin_err =
            read_evidence_range(&evidence_dir, "attachments/img_1.png", 0, Some(32)).unwrap_err();
        let EvidenceReadError::UnsupportedEncoding(message) = bin_err else {
            panic!("expected UnsupportedEncoding, got {bin_err:?}");
        };
        assert!(message.contains("resources/read"), "{message}");

        // Absolute path inside evidence_dir succeeds
        let abs_inside = evidence_dir.join("patch.diff");
        let via_abs =
            read_evidence_range(&evidence_dir, abs_inside.to_str().unwrap(), 0, Some(6)).unwrap();
        assert_eq!(via_abs.path, "patch.diff");
        assert_eq!(via_abs.content, "header");

        // Security rejections: .., outside absolute, sibling prefix, unallowlisted, escaping symlink, FIFO
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(
                base.join("outside.txt"),
                evidence_dir.join("attachments/escape.txt"),
            )
            .unwrap();
            let fifo = evidence_dir.join("attachments/pipe.txt");
            let c_path = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
            let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
            assert_eq!(rc, 0, "mkfifo failed");
            let fifo_err =
                read_evidence_range(&evidence_dir, "attachments/pipe.txt", 0, Some(16))
                    .unwrap_err();
            assert!(
                matches!(fifo_err, EvidenceReadError::InvalidPath(_)),
                "expected InvalidPath for FIFO, got {fifo_err:?}"
            );
        }
        let sibling_path = base.join("evidence_1_evil/patch.diff");
        let outside_path = base.join("outside.txt");
        for rejected in [
            "../outside.txt",
            "attachments/../manifest.json",
            "secret.txt",
            "attachments/escape.txt",
            "attachments",
            sibling_path.to_str().unwrap(),
            outside_path.to_str().unwrap(),
        ] {
            let err = read_evidence_range(&evidence_dir, rejected, 0, Some(32)).unwrap_err();
            assert!(
                matches!(err, EvidenceReadError::InvalidPath(_)),
                "expected InvalidPath for {rejected}, got {err:?}"
            );
        }

        // limit=0 rejected; missing allowlisted file returns NotFound
        assert!(matches!(
            read_evidence_range(&evidence_dir, "patch.diff", 0, Some(0)),
            Err(EvidenceReadError::InvalidPath(_))
        ));
        assert!(matches!(
            read_evidence_range(&evidence_dir, "attachments/does_not_exist.txt", 0, Some(16)),
            Err(EvidenceReadError::NotFound(_))
        ));

        fs::remove_dir_all(base).unwrap();
    }
}
