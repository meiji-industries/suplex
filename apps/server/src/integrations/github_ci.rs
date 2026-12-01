//! Read Actions failures for the current head of a pull request.

use std::{path::Path, time::Duration};

use serde::Deserialize;

use super::{
    github::AccessResult,
    github_delivery::{Github, remote_repository},
};

#[derive(Deserialize)]
struct Runs {
    workflow_runs: Vec<Run>,
}

#[derive(Deserialize)]
struct Run {
    id: u64,
    name: String,
    head_sha: String,
    conclusion: Option<String>,
}

#[derive(Deserialize)]
struct Jobs {
    jobs: Vec<Job>,
}

#[derive(Deserialize)]
struct Job {
    id: u64,
    name: String,
    conclusion: Option<String>,
    steps: Option<Vec<Step>>,
}

#[derive(Deserialize)]
struct Step {
    name: String,
    conclusion: Option<String>,
}

fn failed(conclusion: Option<&str>) -> bool {
    matches!(
        conclusion,
        Some("failure" | "timed_out" | "action_required" | "startup_failure")
    )
}

async fn log_excerpt(client: &reqwest::Client, url: &str, token: &str) -> AccessResult<String> {
    let response = client.get(url).bearer_auth(token).send().await?;
    let mut response = if response.status() == reqwest::StatusCode::FOUND {
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .ok_or("GitHub did not supply a log URL")?
            .to_str()?;
        let location =
            reqwest::Url::parse(location).map_err(|_| "GitHub returned an invalid log URL")?;
        if location.scheme() != "https"
            || !location.username().is_empty()
            || location.password().is_some()
        {
            return Err("GitHub returned an unsafe log URL".into());
        }
        // A signed download URL already authorizes the request.
        client
            .get(location)
            .send()
            .await
            .map_err(|_| "GitHub log download failed")?
    } else {
        response
    };
    if !response.status().is_success() {
        return Err(format!("GitHub log request returned HTTP {}", response.status()).into());
    }
    let mut tail = Vec::new();
    const TAIL: usize = 48 * 1024;
    // shortcut: keep the tail of at most 16 MiB per job, revisit if normal job logs exceed that size.
    let mut remaining = 16 * 1024 * 1024;
    while remaining != 0 {
        let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| "GitHub log download was interrupted")?
        else {
            break;
        };
        let chunk = &chunk[..remaining.min(chunk.len())];
        remaining -= chunk.len();
        if chunk.len() >= TAIL {
            tail.clear();
            tail.extend_from_slice(&chunk[chunk.len() - TAIL..]);
        } else {
            let remove = (tail.len() + chunk.len()).saturating_sub(TAIL);
            tail.drain(..remove);
            tail.extend_from_slice(chunk);
        }
    }
    let output = String::from_utf8_lossy(&tail);
    let output = crate::platform::redaction::command_output(&output).replace(token, "[redacted]");
    Ok(if remaining == 0 {
        format!("[Log exceeded 16 MiB. Showing the end of the downloaded portion.]\n{output}")
    } else {
        output
    })
}

fn worktree_company(database_path: &Path, directory: &Path) -> AccessResult<Option<String>> {
    use crate::platform::database::{OpenMode, SuplexDatabase};
    if !database_path.is_file() {
        return Ok(None);
    }
    let checkout = git2::Repository::discover(directory)?;
    let Some(worktree) = checkout.workdir() else {
        return Ok(None);
    };
    let canonical = worktree.canonicalize()?;
    let db = SuplexDatabase::open(database_path, OpenMode::ReadOnly)?;
    // Use the recorded worktree, never the remote name alone. A repository
    // can belong to projects in multiple companies on the same host.
    let mut query = db.connection().prepare(
        "SELECT DISTINCT t.company_id, json_extract(c.worktree_json, '$.path')
         FROM suplex_task_controls c JOIN suplex_tasks t ON t.id = c.task_id
         WHERE c.worktree_json IS NOT NULL AND t.archived_at IS NULL",
    )?;
    let mut companies = std::collections::BTreeSet::new();
    for row in query.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
    })? {
        let (company, path) = row?;
        if path
            .and_then(|path| Path::new(&path).canonicalize().ok())
            .is_some_and(|path| path == canonical)
        {
            companies.insert(company);
        }
    }
    Ok(if companies.len() == 1 {
        companies.pop_first()
    } else {
        None
    })
}

pub(crate) async fn print_failures(
    database_path: &Path,
    directory: &Path,
    number: u64,
) -> AccessResult<()> {
    let repository = remote_repository(directory)?;
    let mut github = Github::load().await?;
    if let Some(company) = worktree_company(database_path, directory)? {
        github = github.for_company(&company);
    }
    let pull = github.get_pull_request(&repository, number).await?;
    let head = pull.head_sha;
    let route = format!("/repos/{repository}/actions");
    let value = github
        .get_json(
            &format!("{route}/runs?head_sha={head}&per_page=30"),
            "Actions runs for pull request head",
        )
        .await?;
    let runs: Runs = serde_json::from_value(value)?;
    let token = github
        .token_for(&repository)
        .await?
        .ok_or("Sign in to GitHub to read Actions logs")?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()?;
    println!("Pull request #{number}, head {head}");
    let mut shown = 0;
    for run in runs
        .workflow_runs
        .into_iter()
        .filter(|run| run.head_sha == head && failed(run.conclusion.as_deref()))
    {
        let value = github
            .get_json(
                &format!("{route}/runs/{}/jobs?filter=latest&per_page=100", run.id),
                "Actions jobs for latest run attempt",
            )
            .await?;
        let jobs: Jobs = serde_json::from_value(value)?;
        for job in jobs
            .jobs
            .into_iter()
            .filter(|job| failed(job.conclusion.as_deref()))
        {
            println!("\n{} / {} (job {})", run.name, job.name, job.id);
            for step in job
                .steps
                .unwrap_or_default()
                .iter()
                .filter(|step| failed(step.conclusion.as_deref()))
            {
                println!("Failed step: {}", step.name);
            }
            let url = format!("https://api.github.com{route}/jobs/{}/logs", job.id);
            match log_excerpt(&client, &url, &token).await {
                Ok(log) if !log.trim().is_empty() => println!("{log}"),
                Ok(_) => println!("GitHub returned an empty log for this job."),
                Err(error) => println!("Log unavailable: {error}"),
            }
            shown += 1;
            if shown == 6 {
                println!(
                    "Showing up to six failed jobs. Open GitHub Actions for the remaining jobs."
                );
                return Ok(());
            }
        }
    }
    if shown == 0 {
        println!(
            "GitHub returned no failed Actions jobs for this head. Check whether CI is pending or run by another provider."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use axum::{Router, http::HeaderMap, routing::get};

    use super::*;

    #[tokio::test]
    async fn log_excerpt_keeps_failure_output_and_redacts_the_credential() {
        let router = Router::new().route(
            "/log",
            get(|headers: HeaderMap| async move {
                assert_eq!(headers["authorization"], "Bearer fixture-secret");
                format!("{}\nFAILED example\nfixture-secret\n", "a".repeat(50_000))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/log", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let result = log_excerpt(&reqwest::Client::new(), &url, "fixture-secret")
            .await
            .unwrap();
        assert!(result.contains("FAILED example"));
        assert!(!result.contains("fixture-secret"));
        assert!(result.len() <= 48 * 1024);
        server.abort();
    }
}
