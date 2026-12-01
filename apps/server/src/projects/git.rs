use std::{
    ffi::CString,
    fs,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        LazyLock,
        atomic::{AtomicBool, Ordering},
    },
};

use regex::Regex;
use serde::Serialize;

use git2::{
    AutotagOption, Cred, CredentialType, Direction, FetchOptions, Remote, RemoteCallbacks,
    Repository,
};

use crate::integrations::github::{Access, AccessResult};

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Finding {
    pub code: String,
    pub field: String,
    pub message: String,
}

fn finding(code: &str, field: &str, message: &str) -> Finding {
    Finding {
        code: code.to_owned(),
        field: field.to_owned(),
        message: message.to_owned(),
    }
}

/// How project inspection and provisioning reach GitHub. The default uses the
/// installed credential for github.com. Tests point both at local fixtures.
#[derive(Clone, Debug, Default)]
pub struct Github {
    /// API base URI and token that replace the installed credential.
    pub api: Option<(String, String)>,
    /// Git base URL that stands in for `https://github.com/`.
    pub git: Option<String>,
    pub company: Option<String>,
}

impl Github {
    pub fn for_company(&self, company: &str) -> Self {
        Self {
            company: Some(company.to_owned()),
            ..self.clone()
        }
    }

    pub(super) async fn access(&self) -> AccessResult<Access> {
        match &self.api {
            Some((base, token)) => Access::for_api(base, Some(token.clone())),
            None => Access::load().await,
        }
    }

    pub(super) fn company_github_app(
        &self,
    ) -> Option<crate::integrations::company_github_app::CompanyGithubAppReference> {
        if self.api.is_some() {
            return None;
        }
        let company = self.company.as_deref()?;
        crate::integrations::company_github_app::CompanyApp::open(company)
            .ok()
            .flatten()
            .and_then(|app| app.connected_reference().ok().flatten())
    }

    pub(super) async fn repository_access(&self, repository: &str) -> AccessResult<Access> {
        match &self.api {
            Some(_) => self.access().await,
            None => Access::for_repository(self.company.as_deref(), repository).await,
        }
    }

    /// The token for Git and API requests. Without one, Git still tries the SSH
    /// agent and GitHub reports the missing authentication.
    pub(super) async fn token(&self, repository: &str) -> Option<String> {
        self.repository_access(repository)
            .await
            .ok()
            .and_then(|access| access.token().map(str::to_owned))
    }

    /// Route this repository's `https://github.com/` remotes to the Git fixture.
    pub(super) fn route_git(&self, repository: &Repository) -> Result<(), git2::Error> {
        if let Some(base) = &self.git {
            repository
                .config()?
                .set_str(&format!("url.{base}.insteadOf"), "https://github.com/")?;
        }
        Ok(())
    }
}

/// Experiment: libgit2 for Git network operations. Off means the system `git`
/// binary and the machine's own credentials. Loaded from environment settings.
static LIBGIT2_TRANSPORT: AtomicBool = AtomicBool::new(false);

pub fn set_libgit2_transport(enabled: bool) {
    LIBGIT2_TRANSPORT.store(enabled, Ordering::Relaxed);
}

/// Tests that need libgit2 hold it on here. The setting is process-wide, so a
/// parallel test that changes the setting must not switch their transport.
#[cfg(test)]
static FORCED_LIBGIT2: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub(crate) fn libgit2_transport() -> bool {
    #[cfg(test)]
    if FORCED_LIBGIT2.load(Ordering::SeqCst) > 0 {
        return true;
    }
    LIBGIT2_TRANSPORT.load(Ordering::Relaxed)
}

/// The stderr line that explains a failed Git command. GitHub names a missing token scope on a
/// "remote rejected" line, not the last line, so that line wins to keep the push failure actionable.
fn failure_line(stderr: &str) -> &str {
    stderr
        .lines()
        .map(str::trim)
        .find(|line| line.contains("`workflow` scope"))
        .or_else(|| {
            stderr
                .lines()
                .rev()
                .map(str::trim)
                .find(|line| !line.is_empty())
        })
        .unwrap_or("Git command failed")
}

/// Git config that offers the GitHub token for `https://github.com` after
/// the machine's own credential helpers. A fresh machine has none, so without
/// this the first clone fails before onboarding finishes. The token travels in
/// the environment, not the command line, and only answers `get`.
const GITHUB_TOKEN_HELPER_CONFIG: &str = concat!(
    "credential.https://github.com.helper=",
    r#"!f() { if test "$1" = get; then printf 'username=x-access-token\npassword=%s\n' "$SUPLEX_GIT_TOKEN"; fi; }; f"#
);

fn configure_git_token(command: &mut Command, token: &str) {
    // Both GitHub installation token formats start with ghs_. In an App
    // operation, existing credential helpers or an SSH origin would otherwise
    // use the host's GitHub user instead of the selected App.
    if token.starts_with("ghs_") {
        command.args([
            "-c",
            "credential.helper=",
            "-c",
            "http.https://github.com/.followRedirects=false",
        ]);
        for prefix in [
            "git@github.com:",
            "ssh://git@github.com/",
            "ssh://git@github.com:22/",
        ] {
            command
                .arg("-c")
                .arg(format!("url.https://github.com/.insteadOf={prefix}"));
        }
    }
    command
        .args(["-c", GITHUB_TOKEN_HELPER_CONFIG])
        .env("SUPLEX_GIT_TOKEN", token);
}

/// Run `git` with the machine's credentials, then the GitHub token. Prompts
/// are off so a missing credential fails at once. Failure becomes a `git2::Error`. The Root MCP
/// server runs delivery inside the agent environment, where `git` on PATH is
/// the Worker guard; the guard exports the real binary.
fn run_git(args: &[&str], token: Option<&str>) -> Result<(), git2::Error> {
    let git = std::env::var_os("SUPLEX_GIT_REAL_BIN").unwrap_or_else(|| "git".into());
    let mut command = Command::new(git);
    if let Some(token) = token {
        configure_git_token(&mut command, token);
    }
    let output = command
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| {
            let message = if error.kind() == std::io::ErrorKind::NotFound {
                "Git is not installed".to_owned()
            } else {
                format!("Git could not start: {error}")
            };
            git2::Error::new(git2::ErrorCode::GenericError, git2::ErrorClass::Os, message)
        })?;
    if output.status.success() {
        return Ok(());
    }
    static URL_CREDENTIALS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"://[^/@\s]+@").expect("URL credential pattern"));
    let stderr = String::from_utf8_lossy(&output.stderr);
    let lower = stderr.to_lowercase();
    let auth = [
        "authentication failed",
        "could not read username",
        "could not read password",
        "terminal prompts disabled",
        "permission denied (publickey",
    ]
    .iter()
    .any(|pattern| lower.contains(pattern));
    let line = failure_line(&stderr);
    Err(git2::Error::new(
        if auth {
            git2::ErrorCode::Auth
        } else {
            git2::ErrorCode::GenericError
        },
        git2::ErrorClass::Net,
        URL_CREDENTIALS.replace_all(line, "://"),
    ))
}

fn git_directory(repository: &Repository) -> String {
    repository
        .workdir()
        .unwrap_or_else(|| repository.path())
        .to_string_lossy()
        .into_owned()
}

/// Fetch from origin with the system `git`.
pub(crate) fn system_fetch(
    repository: &Repository,
    refspecs: &[&str],
    prune: bool,
    token: Option<&str>,
) -> Result<(), git2::Error> {
    let directory = git_directory(repository);
    let mut args = vec![
        "-C",
        &directory,
        "fetch",
        "--no-tags",
        "--no-write-fetch-head",
    ];
    if prune {
        args.push("--prune");
    }
    args.extend(["origin", "--"]);
    args.extend(refspecs);
    run_git(&args, token)
}

/// Push to origin with the system `git`. Never forced.
pub(crate) fn system_push(
    repository: &Repository,
    refspec: &str,
    token: Option<&str>,
) -> Result<(), git2::Error> {
    let directory = git_directory(repository);
    run_git(&["-C", &directory, "push", "origin", "--", refspec], token)
}

/// Clone with the system `git`, routing `https://github.com/` to the fixture
/// base when `github.git` is set. The routing stays in the new repository.
pub(crate) fn system_clone(
    github: &Github,
    url: &str,
    target: &Path,
    token: Option<&str>,
) -> Result<(), git2::Error> {
    let target = target.to_string_lossy();
    let mut args = vec!["clone".to_owned()];
    if let Some(base) = &github.git {
        args.push("-c".into());
        args.push(format!("url.{base}.insteadOf=https://github.com/"));
    }
    args.extend(["--".into(), url.to_owned(), target.into_owned()]);
    run_git(&args.iter().map(String::as_str).collect::<Vec<_>>(), token)
}

/// OAuth authenticates GitHub Git operations over HTTPS, including SSH origins.
pub(crate) fn github_transport_url(url: &str, token: Option<&str>) -> Option<String> {
    let coordinate = repository_coordinate(url)?;
    (token.is_some() && coordinate.host == "github")
        .then(|| format!("https://github.com/{}.git", coordinate.repository))
}

pub(crate) fn origin_remote<'repo>(
    repository: &'repo Repository,
    direction: Direction,
    token: Option<&str>,
) -> Result<Remote<'repo>, git2::Error> {
    let origin = repository.find_remote("origin")?;
    let config = repository.config()?;
    let url = match direction {
        Direction::Fetch => config.get_string("remote.origin.url")?,
        Direction::Push => match config.get_string("remote.origin.pushurl") {
            Ok(url) => url,
            Err(error) if error.code() == git2::ErrorCode::NotFound => {
                config.get_string("remote.origin.url")?
            }
            Err(error) => return Err(error),
        },
    };
    match github_transport_url(&url, token) {
        Some(url) => repository.remote_anonymous(&url),
        None => Ok(origin),
    }
}

/// Git credentials: the GitHub token over HTTPS to github.com, else the SSH agent.
pub(crate) fn remote_callbacks(token: Option<&str>) -> RemoteCallbacks<'_> {
    let mut callbacks = RemoteCallbacks::new();
    callbacks.credentials(remote_credentials(token));
    callbacks
}

fn remote_credentials(
    token: Option<&str>,
) -> impl FnMut(&str, Option<&str>, CredentialType) -> Result<Cred, git2::Error> + '_ {
    let mut attempted = false;
    move |url, username, allowed| {
        // libgit2 asks again after rejection, including when the SSH agent has no keys.
        if attempted {
            return Err(git2::Error::new(
                git2::ErrorCode::Auth,
                git2::ErrorClass::Callback,
                "Git remote authentication failed. Check the repository credentials.",
            ));
        }
        if allowed.contains(CredentialType::USER_PASS_PLAINTEXT)
            && let Some(token) = token
            && crate::tasks::worktree::token_audience_matches(url)
        {
            attempted = true;
            return Cred::userpass_plaintext("x-access-token", token);
        }
        if allowed.contains(CredentialType::SSH_KEY) {
            attempted = true;
            return Cred::ssh_key_from_agent(username.unwrap_or("git"));
        }
        Err(git2::Error::from_str("No credential for Git remote"))
    }
}

fn unavailable() -> Vec<Finding> {
    vec![finding(
        "repository-unavailable",
        "repositoryPath",
        "Git could not inspect the configured repository",
    )]
}

/// Check origin's identity, fetch the base branch from it, and return the
/// repository identity and fetched commit. Fetch refreshes Git's own
/// remote-tracking ref before it is read; a cached ref is not evidence of the
/// current branch head.
fn fetch_origin_branch(
    repository: &Repository,
    base_branch: &str,
    expected_host: &str,
    token: Option<&str>,
) -> Result<(String, String), Vec<Finding>> {
    // The configured value, not a URL rewritten by `insteadOf`.
    let remote_url = repository
        .config()
        .and_then(|config| config.get_string("remote.origin.url"))
        .map_err(|_| unavailable())?;
    static CREDENTIAL_URL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^[a-z][a-z0-9+.-]*://[^/@\s]+@|(?:token|password|secret)=")
            .expect("credential URL pattern")
    });
    if CREDENTIAL_URL.is_match(&remote_url) {
        return Err(vec![finding(
            "credential-url",
            "repository",
            "Credential-bearing repository URLs are not accepted",
        )]);
    }
    let coordinate = repository_coordinate(&remote_url)
        .filter(|coordinate| coordinate.host == expected_host)
        .ok_or_else(|| {
            vec![finding(
                "repository-identity",
                "repository",
                "Origin must identify the configured repository host",
            )]
        })?;
    let refspec = format!("refs/heads/{base_branch}:refs/remotes/origin/{base_branch}");
    let fetched = if libgit2_transport() {
        let mut origin =
            origin_remote(repository, Direction::Fetch, token).map_err(|_| unavailable())?;
        let mut options = FetchOptions::new();
        options
            .download_tags(AutotagOption::None)
            .remote_callbacks(remote_callbacks(token));
        origin.fetch(&[refspec.as_str()], Some(&mut options), None)
    } else {
        system_fetch(repository, &[refspec.as_str()], false, token)
    };
    fetched.map_err(|error| {
        if error.code() == git2::ErrorCode::Auth {
            vec![finding(
                "repository-authentication",
                "repositoryPath",
                "Git remote authentication failed. Check the repository credentials.",
            )]
        } else {
            unavailable()
        }
    })?;
    let commit = repository
        .find_reference(&format!("refs/remotes/origin/{base_branch}"))
        .and_then(|reference| reference.peel_to_commit())
        .map_err(|_| unavailable())?;
    Ok((coordinate.repository, commit.id().to_string()))
}

/// Capture the base commit from Git's origin, as task creation does in the
/// TypeScript service.
pub async fn capture_local_task_heads(
    github: &Github,
    repository_path: &Path,
    base_branch: &str,
    expected_host: &str,
) -> Result<String, Vec<Finding>> {
    let token = if expected_host == "github" {
        let repository = crate::integrations::github_delivery::remote_repository(repository_path)
            .unwrap_or_default();
        github
            .repository_access(&repository)
            .await
            .map_err(|_| {
                vec![finding(
                    "repository-authentication",
                    "repositoryPath",
                    "GitHub authentication is unavailable. Sign in to GitHub again.",
                )]
            })?
            .token()
            .map(str::to_owned)
    } else {
        None
    };
    let (path, branch, host) = (
        repository_path.to_owned(),
        base_branch.to_owned(),
        expected_host.to_owned(),
    );
    tokio::task::spawn_blocking(move || {
        capture_task_heads_with_token(&path, &branch, &host, token.as_deref())
    })
    .await
    .map_err(|_| unavailable())?
}

fn capture_task_heads_with_token(
    repository_path: &Path,
    base_branch: &str,
    expected_host: &str,
    token: Option<&str>,
) -> Result<String, Vec<Finding>> {
    if !repository_path.is_dir() {
        return Err(vec![finding(
            "repository-path-missing",
            "repositoryPath",
            "The repository path does not exist on this host",
        )]);
    }
    let repository = Repository::open(repository_path).map_err(|_| unavailable())?;
    repository.workdir().ok_or_else(unavailable)?;
    repository.statuses(None).map_err(|_| unavailable())?;
    fetch_origin_branch(&repository, base_branch, expected_host, token).map(|(_, sha)| sha)
}

fn resolve(path: &Path) -> std::io::Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

pub fn within_root(candidate: &Path, root: &Path) -> bool {
    candidate.starts_with(root)
}

fn contains_symlink(root: &Path, candidate: &Path) -> std::io::Result<bool> {
    let Ok(relative) = candidate.strip_prefix(root) else {
        return Ok(false);
    };
    let mut current = root.to_path_buf();
    for segment in relative.components() {
        current.push(segment);
        if fs::symlink_metadata(&current)?.file_type().is_symlink() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn accessible(path: &Path, mode: libc::c_int) -> bool {
    CString::new(path.as_os_str().as_bytes())
        .is_ok_and(|path| unsafe { libc::access(path.as_ptr(), mode) == 0 })
}

pub fn canonical_directory(
    raw: &str,
    root_raw: &Path,
    field: &str,
) -> Result<PathBuf, Vec<Finding>> {
    let trimmed = crate::identity::auth::js_trim(raw);
    if trimmed.is_empty() || trimmed.split(['/', '\\']).any(|segment| segment == "..") {
        return Err(vec![finding(
            "path-traversal",
            field,
            "Path must be an existing canonical directory inside the configured root",
        )]);
    }
    let result = (|| -> std::io::Result<(PathBuf, PathBuf, bool)> {
        let absolute = resolve(Path::new(trimmed))?;
        let root_absolute = resolve(root_raw)?;
        let root = fs::canonicalize(&root_absolute)?;
        let canonical = fs::canonicalize(&absolute)?;
        let symlinked = contains_symlink(&root_absolute, &absolute)?;
        Ok((root, canonical, symlinked))
    })();
    let Ok((root, canonical, symlinked)) = result else {
        return Err(vec![finding(
            "path-unavailable",
            field,
            "Path or configured root is unavailable",
        )]);
    };
    let mut findings = Vec::new();
    if symlinked {
        findings.push(finding(
            "symlink-ambiguous",
            field,
            "Symlinked paths are not accepted",
        ));
    }
    if !within_root(&canonical, &root) {
        findings.push(finding(
            "path-outside-root",
            field,
            "Path is outside the configured root",
        ));
    }
    if !accessible(&canonical, libc::R_OK) {
        findings.push(finding(
            "path-unavailable",
            field,
            "Path or configured root is unavailable",
        ));
    }
    if findings.is_empty() {
        Ok(canonical)
    } else {
        Err(findings)
    }
}

pub fn writable(path: &Path) -> bool {
    accessible(path, libc::W_OK)
}

pub struct LocalProjectInput<'a> {
    pub name: &'a str,
    pub repository_path: &'a str,
    pub worktree_root: &'a str,
    pub repository: &'a str,
    pub base_branch: &'a str,
    pub setup_command: &'a str,
    pub verification_command: &'a str,
}

#[derive(Clone, Debug)]
pub struct PreparedLocalProject {
    pub(super) name: String,
    pub(super) repository_path: PathBuf,
    pub(super) worktree_root: PathBuf,
    pub(super) repository: String,
    pub(super) base_branch: String,
    pub(super) setup_command: String,
    pub(super) verification_command: String,
}

pub(crate) fn valid_name(name: &str) -> bool {
    static NAME: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[\p{L}\p{N}](?:[\p{L}\p{N} ._'-]{0,78}[\p{L}\p{N}])?$")
            .expect("project name pattern")
    });
    NAME.is_match(name)
}

pub(crate) fn valid_repository(repository: &str) -> bool {
    static REPOSITORY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.-]{0,99}/[A-Za-z0-9][A-Za-z0-9_.-]{0,99}$")
            .expect("project repository pattern")
    });
    REPOSITORY.is_match(repository)
}

pub(crate) fn valid_branch(branch: &str) -> bool {
    !branch.is_empty()
        && !branch.starts_with(['.', '/'])
        && !branch.contains("..")
        && !branch.ends_with('.')
        && !branch.ends_with(".lock")
        && !branch.contains("//")
        && branch
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'/' | b'-'))
}

pub(crate) fn valid_command(command: &str) -> bool {
    let trimmed = crate::identity::auth::js_trim(command);
    !trimmed.is_empty()
        && trimmed.encode_utf16().count() <= 500
        && !command.contains(['\r', '\n'])
        && !secret_shaped(command)
}

pub async fn prepare_local_project(
    github: &Github,
    repository_root: &Path,
    worktree_root: &Path,
    input: &LocalProjectInput<'_>,
    host: &str,
) -> Result<PreparedLocalProject, Vec<Finding>> {
    let repository_path =
        canonical_directory(input.repository_path, repository_root, "repositoryPath");
    let worktree_path = canonical_directory(input.worktree_root, worktree_root, "worktreeRoot");
    let mut findings = Vec::new();
    if let Err(errors) = &repository_path {
        findings.extend(errors.clone());
    }
    if let Err(errors) = &worktree_path {
        findings.extend(errors.clone());
    }
    if let (Ok(repository_path), Ok(worktree_path)) = (&repository_path, &worktree_path)
        && (within_root(repository_path, worktree_path)
            || within_root(worktree_path, repository_path))
    {
        findings.push(finding(
            "worktree-separation",
            "worktreeRoot",
            "Worktree root must be separate from the repository",
        ));
    }
    let name = crate::identity::auth::js_trim(input.name);
    let repository = crate::identity::auth::js_trim(input.repository).to_ascii_lowercase();
    let base_branch = crate::identity::auth::js_trim(input.base_branch);
    if !valid_name(name) {
        findings.push(finding("invalid-name", "name", "Project name is invalid"));
    }
    if !valid_repository(&repository) {
        findings.push(finding(
            "repository-identity",
            "repository",
            "Repository must use owner/name identity without credentials",
        ));
    }
    if !valid_branch(base_branch) {
        findings.push(finding(
            "unsafe-branch",
            "baseBranch",
            "Base branch is unsafe",
        ));
    }
    if !valid_command(input.setup_command) {
        findings.push(finding(
            "unapproved-command",
            "setupCommand",
            "Command must be a single non-empty line without secrets",
        ));
    }
    if !valid_command(input.verification_command) {
        findings.push(finding(
            "unapproved-command",
            "verificationCommand",
            "Command must be a single non-empty line without secrets",
        ));
    }
    if secret_shaped(input.repository) || secret_shaped(input.base_branch) {
        findings.push(finding(
            "secret-shaped-value",
            "configuration",
            "Secret-shaped configuration values are not accepted",
        ));
    }
    if let Ok(worktree_path) = &worktree_path
        && !writable(worktree_path)
    {
        findings.push(finding(
            "worktree-unwritable",
            "worktreeRoot",
            "Worktree root must be writable",
        ));
    }
    if !findings.is_empty() {
        return Err(findings);
    }
    let repository_path = repository_path.expect("checked repository path");
    let worktree_path = worktree_path.expect("checked worktree path");
    // A failed credential load leaves Git to try the SSH agent; GitHub
    // verification then reports the missing authentication.
    let access = if host == "github" {
        github.repository_access(&repository).await.ok()
    } else {
        None
    };
    let inspection = inspect_with(access.as_ref(), &repository_path, base_branch, host).await?;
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
    if host == "bitbucket" {
        if inspection.remote_repository != repository {
            findings.push(finding(
                "repository-mismatch",
                "repository",
                "Local origin does not match configured repository identity",
            ));
        }
    } else if let Err(error) =
        verify_origin(access.as_ref(), &inspection.remote_repository, &repository).await
    {
        findings.push(error);
    }
    if !findings.is_empty() {
        return Err(findings);
    }
    if host == "github" {
        verify_github(access.as_ref(), &repository)
            .await
            .map_err(|error| vec![error])?;
    }
    Ok(PreparedLocalProject {
        name: name.to_owned(),
        repository_path,
        worktree_root: worktree_path,
        repository,
        base_branch: base_branch.to_owned(),
        setup_command: crate::identity::auth::js_trim(input.setup_command).to_owned(),
        verification_command: crate::identity::auth::js_trim(input.verification_command).to_owned(),
    })
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Coordinate {
    pub host: String,
    pub repository: String,
    pub name: String,
    pub clone_url: String,
}

pub(crate) fn secret_shaped(value: &str) -> bool {
    static SECRET: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?:gh[pousr]_|github_pat_|token\s*=|password\s*=|secret\s*=|BEGIN [A-Z ]+ PRIVATE KEY|sk-[A-Za-z0-9])")
            .expect("project secret pattern")
    });
    SECRET.is_match(value)
}

fn coordinate_parts(host: &str, path: &str, https: bool) -> Option<Coordinate> {
    let path = if https { path.strip_prefix('/')? } else { path };
    let path = if https {
        path.strip_suffix('/').unwrap_or(path)
    } else {
        path
    };
    let mut parts = path.split('/');
    let owner = parts.next()?;
    let mut name = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    name = name.strip_suffix(".git").unwrap_or(name);
    let valid = |part: &str| {
        !part.is_empty()
            && ![".", ".."].contains(&part)
            && !part.starts_with('-')
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
    };
    if !valid(owner) || !valid(name) {
        return None;
    }
    let kind = match host {
        "github.com" => "github".to_owned(),
        "bitbucket.org" => "bitbucket".to_owned(),
        _ => return None,
    };
    let repository = format!("{owner}/{name}").to_ascii_lowercase();
    let clone_url = if https {
        format!("https://{host}/{repository}.git")
    } else {
        format!("git@{host}:{repository}.git")
    };
    Some(Coordinate {
        host: kind,
        repository,
        name: name.to_owned(),
        clone_url,
    })
}

pub fn repository_coordinate(raw: &str) -> Option<Coordinate> {
    let raw = crate::identity::auth::js_trim(raw);
    if secret_shaped(raw) {
        return None;
    }
    if let Some(ssh) = raw.strip_prefix("git@") {
        let (host, path) = ssh.split_once(':')?;
        return coordinate_parts(host, path, false);
    }
    let url = url::Url::parse(raw).ok()?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    coordinate_parts(url.host_str()?, url.path(), true)
}

#[derive(Clone, Debug)]
pub struct Inspection {
    pub canonical_path: PathBuf,
    pub remote_repository: String,
    pub base_sha: String,
}

/// Inspect the checkout that contains `repository_path` and fetch its origin
/// base branch.
pub fn inspect(
    repository_path: &Path,
    base_branch: &str,
    expected_host: &str,
    token: Option<&str>,
) -> Result<Inspection, Vec<Finding>> {
    let repository = Repository::discover(repository_path).map_err(|_| unavailable())?;
    let canonical_path = repository
        .workdir()
        .and_then(|path| fs::canonicalize(path).ok())
        .ok_or_else(unavailable)?;
    let (remote_repository, base_sha) =
        fetch_origin_branch(&repository, base_branch, expected_host, token)?;
    Ok(Inspection {
        canonical_path,
        remote_repository,
        base_sha,
    })
}

/// `inspect` off the async runtime, fetching with the GitHub token when there is one.
pub async fn inspect_with(
    access: Option<&Access>,
    repository_path: &Path,
    base_branch: &str,
    expected_host: &str,
) -> Result<Inspection, Vec<Finding>> {
    let token = access.and_then(|access| access.token().map(str::to_owned));
    let (path, branch, host) = (
        repository_path.to_owned(),
        base_branch.to_owned(),
        expected_host.to_owned(),
    );
    tokio::task::spawn_blocking(move || inspect(&path, &branch, &host, token.as_deref()))
        .await
        .map_err(|_| unavailable())?
}

/// GitHub's status for a failed request, when GitHub answered.
pub(super) fn github_status(error: &octocrab::Error) -> Option<u16> {
    if let octocrab::Error::GitHub { source, .. } = error {
        Some(source.status_code.as_u16())
    } else {
        None
    }
}

pub async fn verify_origin(
    access: Option<&Access>,
    origin: &str,
    repository: &str,
) -> Result<(), Finding> {
    if origin == repository {
        return Ok(());
    }
    let access = access.ok_or_else(|| {
        finding(
            "github-auth-unavailable",
            "repository",
            "Sign in to GitHub to verify the local origin.",
        )
    })?;
    match super::connection::same_repository(access, origin, repository).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(finding(
            "repository-mismatch",
            "repository",
            "Local origin does not match configured repository identity",
        )),
        Err(_) => Err(finding(
            "github-repository-unavailable",
            "repository",
            "GitHub could not verify the local origin. Check repository access and try again.",
        )),
    }
}

pub async fn verify_github(access: Option<&Access>, repository: &str) -> Result<(), Finding> {
    let failure = |code| {
        finding(
            code,
            "repository",
            if code == "github-auth-unavailable" {
                "GitHub is not signed in."
            } else {
                "GitHub repository identity could not be verified"
            },
        )
    };
    let access = access
        .filter(|access| access.token().is_some())
        .ok_or_else(|| failure("github-auth-unavailable"))?;
    if !access.is_app() {
        access
        .current_user_login()
        .await
        .map_err(|error| {
            failure(if matches!(error.downcast_ref::<octocrab::Error>(), Some(error) if github_status(error) == Some(401)) {
                "github-auth-unavailable"
            } else {
                "github-repository-unavailable"
            })
        })?;
    }
    let value: serde_json::Value = access
        .client()
        .get(format!("/repos/{repository}"), None::<&()>)
        .await
        .map_err(|error| {
            failure(if github_status(&error) == Some(401) {
                "github-auth-unavailable"
            } else {
                "github-repository-unavailable"
            })
        })?;
    let actual = value["full_name"].as_str().unwrap_or_default();
    let url = value["html_url"].as_str().unwrap_or_default();
    if !valid_repository(actual) {
        return Err(failure("github-repository-unavailable"));
    }
    let parsed = url::Url::parse(url).ok();
    if parsed
        .as_ref()
        .is_none_or(|url| url.scheme() != "https" || url.host_str() != Some("github.com"))
    {
        return Err(finding(
            "provider-host",
            "repository",
            "GitHub provider returned a URL outside github.com",
        ));
    }
    let parsed = parsed.expect("checked provider URL");
    let provider_path = parsed.path().strip_prefix('/').unwrap_or(parsed.path());
    let provider_path = provider_path.strip_suffix('/').unwrap_or(provider_path);
    let provider_path = provider_path.strip_suffix(".git").unwrap_or(provider_path);
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !provider_path.eq_ignore_ascii_case(actual)
    {
        return Err(finding(
            "provider-path",
            "repository",
            "GitHub provider URL does not match configured repository identity",
        ));
    }
    Ok(())
}

/// Git and GitHub stand-ins for project tests, built with `git2` and a
/// loopback HTTP server instead of the `git` and `gh` executables.
#[cfg(test)]
pub(crate) mod fixtures {
    use std::path::{Path, PathBuf};

    use git2::{Repository, RepositoryInitOptions, Signature};

    /// Holds libgit2 transport on while a test runs. Guards are counted, so
    /// parallel tests do not end each other's hold. Both transports work against
    /// local fixtures, so tests without a guard are unaffected.
    pub struct Libgit2Transport;

    impl Libgit2Transport {
        pub fn on() -> Self {
            super::FORCED_LIBGIT2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Self
        }
    }

    impl Drop for Libgit2Transport {
        fn drop(&mut self) {
            super::FORCED_LIBGIT2.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    pub fn init(path: &Path, bare: bool) -> Repository {
        let mut options = RepositoryInitOptions::new();
        options.bare(bare).initial_head("main");
        Repository::init_opts(path, &options).unwrap()
    }

    /// Record an empty commit on HEAD.
    pub fn commit(repository: &Repository, message: &str) -> git2::Oid {
        let signature = Signature::now("Probe", "probe@example.invalid").unwrap();
        let tree = repository
            .find_tree(repository.index().unwrap().write_tree().unwrap())
            .unwrap();
        let parent = repository
            .head()
            .ok()
            .and_then(|head| head.peel_to_commit().ok());
        let parents = parent.iter().collect::<Vec<_>>();
        repository
            .commit(
                Some("HEAD"),
                &signature,
                &signature,
                message,
                &tree,
                &parents,
            )
            .unwrap()
    }

    pub fn push_main(repository: &Repository, bare: &Path) {
        repository
            .remote_anonymous(bare.to_str().unwrap())
            .unwrap()
            .push(&["refs/heads/main:refs/heads/main"], None)
            .unwrap();
    }

    /// A checkout whose origin is `https://github.com/<repository>.git`, served
    /// from a local bare repository through `insteadOf`.
    pub fn github_checkout(local: &Path, bare: &Path, repository: &str) -> Repository {
        init(bare, true);
        let checkout = init(local, false);
        commit(&checkout, "initial");
        push_main(&checkout, bare);
        let url = format!("https://github.com/{repository}.git");
        checkout.remote("origin", &url).unwrap();
        checkout
            .config()
            .unwrap()
            .set_str(&format!("url.file://{}.insteadOf", bare.display()), &url)
            .unwrap();
        checkout
    }

    /// Serve `router` on loopback and return its base URI.
    pub async fn github_api(router: axum::Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        base
    }

    pub fn temporary(prefix: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::canonicalize(root).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::{Json, Router, routing::get};
    use serde_json::{Value, json};

    use super::{fixtures::*, *};

    #[test]
    fn installation_git_operations_use_https_and_override_personal_helpers() {
        let mut app = Command::new("git");
        configure_git_token(&mut app, "ghs_fixture");
        let args = app.get_args().collect::<Vec<_>>();
        assert_eq!(args[1], "credential.helper=");
        assert!(args.contains(&std::ffi::OsStr::new(
            "url.https://github.com/.insteadOf=git@github.com:"
        )));
        assert_eq!(
            args.last().copied(),
            Some(std::ffi::OsStr::new(GITHUB_TOKEN_HELPER_CONFIG))
        );
        let mut personal = Command::new("git");
        configure_git_token(&mut personal, "ghp_fixture");
        assert_eq!(personal.get_args().count(), 2);
    }

    #[test]
    fn a_workflow_scope_rejection_outranks_the_last_stderr_line() {
        let stderr = "To https://github.com/acme/repo.git\n \
            ! [remote rejected] HEAD -> topic (refusing to allow an OAuth App to create or update workflow \
            `.github/workflows/ci.yml` without `workflow` scope)\n\
            error: failed to push some refs to 'https://github.com/acme/repo.git'\n";
        assert!(super::failure_line(stderr).contains("without `workflow` scope"));
        assert_eq!(
            super::failure_line("hint\nerror: failed\n\n"),
            "error: failed"
        );
        assert_eq!(super::failure_line(""), "Git command failed");
    }

    #[test]
    fn system_transport_fetches_pushes_and_clones_local_remotes() {
        let root = temporary("suplex-system-git");
        let bare = root.join("origin.git");
        let url = format!("file://{}", bare.display());
        init(&bare, true);
        let seed = init(&root.join("seed"), false);
        commit(&seed, "one");
        push_main(&seed, &bare);

        let target = root.join("clone");
        system_clone(&Github::default(), &url, &target, None).unwrap();
        let clone = Repository::open(&target).unwrap();
        commit(&seed, "two");
        push_main(&seed, &bare);
        let second = seed.head().unwrap().target().unwrap();
        assert!(clone.find_commit(second).is_err());
        system_fetch(
            &clone,
            &["refs/heads/main:refs/remotes/origin/main"],
            false,
            None,
        )
        .unwrap();
        assert_eq!(
            clone.refname_to_id("refs/remotes/origin/main").unwrap(),
            second
        );

        // A bare commit id, as the published base commit fetch uses.
        let third = commit(&seed, "three");
        push_main(&seed, &bare);
        system_fetch(&clone, &[&third.to_string()], false, None).unwrap();
        assert!(clone.find_commit(third).is_ok());

        // A push lands.
        clone.set_head_detached(third).unwrap();
        let fourth = commit(&clone, "four");
        system_push(&clone, &format!("{fourth}:refs/heads/topic"), None).unwrap();
        let published = Repository::open_bare(&bare).unwrap();
        assert_eq!(published.refname_to_id("refs/heads/topic").unwrap(), fourth);

        // A non-fast-forward push is rejected, never forced.
        let other = init(&root.join("other"), false);
        commit(&other, "unrelated");
        other.remote("origin", &url).unwrap();
        assert!(system_push(&other, "refs/heads/main:refs/heads/topic", None).is_err());
        assert_eq!(published.refname_to_id("refs/heads/topic").unwrap(), fourth);

        // A missing remote fails at once.
        let missing = init(&root.join("missing"), false);
        missing
            .remote(
                "origin",
                &format!("file://{}", root.join("nowhere").display()),
            )
            .unwrap();
        assert!(
            system_fetch(
                &missing,
                &["refs/heads/main:refs/remotes/origin/main"],
                false,
                None
            )
            .is_err()
        );
        fs::remove_dir_all(root).unwrap();
    }

    /// A machine with no credential helper of its own still gets the GitHub
    /// token for github.com, and nothing for other hosts.
    #[test]
    fn github_token_helper_answers_git_credential_fill() {
        let fill = |host: &str| {
            let output = Command::new("git")
                .args([
                    "-c",
                    super::GITHUB_TOKEN_HELPER_CONFIG,
                    "credential",
                    "fill",
                ])
                .env("SUPLEX_GIT_TOKEN", "ghu_fixture")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .env("GIT_TERMINAL_PROMPT", "0")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .and_then(|mut child| {
                    use std::io::Write;
                    write!(
                        child.stdin.take().unwrap(),
                        "protocol=https\nhost={host}\n\n"
                    )?;
                    child.wait_with_output()
                })
                .unwrap();
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        let github = fill("github.com");
        assert!(github.contains("username=x-access-token\n"), "{github}");
        assert!(github.contains("password=ghu_fixture\n"), "{github}");
        assert!(!fill("gitlab.com").contains("password="));
    }

    #[test]
    fn libgit2_transport_still_fetches_when_the_experiment_is_on() {
        let _transport = Libgit2Transport::on();
        let root = temporary("suplex-libgit2-transport");
        let bare = root.join("origin.git");
        let local = root.join("repo");
        let checkout = github_checkout(&local, &bare, "acme/repo");
        let next = commit(&checkout, "two");
        push_main(&checkout, &bare);
        checkout
            .reference(
                "refs/remotes/origin/main",
                checkout.head().unwrap().target().unwrap(),
                true,
                "",
            )
            .unwrap();
        assert_eq!(
            capture_task_heads_with_token(&local, "main", "github", None).unwrap(),
            next.to_string()
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn oauth_git_operations_use_https_for_ssh_origins() {
        // The token and SSH-to-HTTPS rewrite belong to libgit2 transport.
        let _transport = Libgit2Transport::on();
        let root = temporary("suplex-oauth-git");
        let bare = root.join("origin.git");
        let local = root.join("repo");
        let checkout = github_checkout(&local, &bare, "acme/repo");
        let ssh = "git@github.com:acme/repo.git";
        checkout.remote_set_url("origin", ssh).unwrap();
        let token = Some("fixture-token");
        let base = capture_task_heads_with_token(&local, "main", "github", token).unwrap();
        let upstream = Repository::clone(bare.to_str().unwrap(), root.join("upstream")).unwrap();
        let next = commit(&upstream, "new remote commit");
        push_main(&upstream, &bare);
        assert!(checkout.find_commit(next).is_err());
        let intent = crate::tasks::worktree::TaskWorktreeIntent {
            task_id: "task_oauth".into(),
            repository_path: local.clone(),
            worktree_root: root.join("worktrees"),
            branch: "feature/oauth".into(),
            starting_sha: next.to_string(),
        };
        let worktree = crate::tasks::worktree::prepare_local_task_worktree(&intent, token).unwrap();
        assert_eq!(worktree.head_sha, next.to_string());
        assert_ne!(
            base,
            capture_task_heads_with_token(&local, "main", "github", token).unwrap()
        );
        crate::integrations::github_delivery::push_normal(
            &worktree.path,
            &intent.branch,
            &worktree.head_sha,
            token,
        )
        .unwrap();
        let published = Repository::open_bare(&bare).unwrap();
        assert_eq!(
            published.refname_to_id("refs/heads/feature/oauth").unwrap(),
            next
        );
        assert_eq!(
            checkout
                .config()
                .unwrap()
                .get_string("remote.origin.url")
                .unwrap(),
            ssh
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn oauth_transport_keeps_remote_authority_and_push_destination() {
        assert_eq!(
            github_transport_url("git@github.com:acme/repo.git", Some("fixture")),
            Some("https://github.com/acme/repo.git".into())
        );
        for url in [
            "git@github.com:acme/repo.git",
            "https://github.com/acme/repo.git",
        ] {
            assert!(github_transport_url(url, None).is_none());
        }
        for url in [
            "git@bitbucket.org:acme/repo.git",
            "git@github.com.evil.test:acme/repo.git",
            "https://user:secret@github.com/acme/repo.git",
            "https://github.com:444/acme/repo.git",
        ] {
            assert!(github_transport_url(url, Some("fixture")).is_none());
        }
        let root = temporary("suplex-oauth-push-url");
        let repo = init(&root, false);
        repo.remote("origin", "git@github.com:acme/read.git")
            .unwrap();
        repo.remote_set_pushurl("origin", Some("git@github.com:acme/write.git"))
            .unwrap();
        assert_eq!(
            origin_remote(&repo, Direction::Fetch, Some("fixture"))
                .unwrap()
                .url()
                .unwrap(),
            "https://github.com/acme/read.git"
        );
        assert_eq!(
            origin_remote(&repo, Direction::Push, Some("fixture"))
                .unwrap()
                .url()
                .unwrap(),
            "https://github.com/acme/write.git"
        );
        assert_eq!(
            repo.config()
                .unwrap()
                .get_string("remote.origin.pushurl")
                .unwrap(),
            "git@github.com:acme/write.git"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_credentials_stop_after_rejection_and_preserve_token_scope() {
        for (url, kind, token) in [
            (
                "git@github.com:acme/repo.git",
                CredentialType::SSH_KEY,
                None,
            ),
            (
                "https://github.com/acme/repo.git",
                CredentialType::USER_PASS_PLAINTEXT,
                Some("fixture-token"),
            ),
        ] {
            let mut credentials = remote_credentials(token);
            assert!(credentials(url, Some("git"), kind).is_ok());
            assert_eq!(
                credentials(url, Some("git"), kind).err().unwrap().code(),
                git2::ErrorCode::Auth,
            );
            assert!(remote_credentials(token)(url, Some("git"), kind).is_ok());
        }
        assert!(
            remote_credentials(Some("fixture-token"))(
                "https://example.com/acme/repo.git",
                None,
                CredentialType::USER_PASS_PLAINTEXT,
            )
            .is_err()
        );
    }

    #[test]
    fn task_capture_refreshes_the_origin_branch_before_returning_its_commit() {
        let root = temporary("suplex-task-capture");
        let bare = root.join("origin.git");
        let local = root.join("repo");
        let checkout = github_checkout(&local, &bare, "acme/repo");
        let first = capture_task_heads_with_token(&local, "main", "github", None).unwrap();
        assert_eq!(first.len(), 40);

        let second = commit(&checkout, "two");
        push_main(&checkout, &bare);
        checkout
            .reference(
                "refs/remotes/origin/main",
                git2::Oid::from_str(&first).unwrap(),
                true,
                "stale observation",
            )
            .unwrap();
        assert_eq!(
            capture_task_heads_with_token(&local, "main", "github", None).unwrap(),
            second.to_string()
        );
        assert_eq!(
            capture_task_heads_with_token(&local, "main", "bitbucket", None).unwrap_err()[0].code,
            "repository-identity"
        );
        assert_eq!(
            capture_task_heads_with_token(&root.join("missing"), "main", "github", None)
                .unwrap_err()[0]
                .code,
            "repository-path-missing"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn canonical_path_guard_matches_local_project_boundaries() {
        let root = temporary("suplex-project-path");
        let repository = root.join("repositories/owner/project");
        let outside = root.join("outside");
        fs::create_dir_all(&repository).unwrap();
        fs::create_dir_all(&outside).unwrap();
        assert_eq!(
            canonical_directory(
                repository.to_str().unwrap(),
                &root.join("repositories"),
                "repositoryPath"
            )
            .unwrap(),
            fs::canonicalize(&repository).unwrap()
        );
        assert_eq!(
            canonical_directory("../outside", &root.join("repositories"), "repositoryPath")
                .unwrap_err()[0]
                .code,
            "path-traversal"
        );
        assert_eq!(
            canonical_directory(
                outside.to_str().unwrap(),
                &root.join("repositories"),
                "repositoryPath"
            )
            .unwrap_err()[0]
                .code,
            "path-outside-root"
        );
        std::os::unix::fs::symlink(&repository, root.join("repositories/link")).unwrap();
        assert_eq!(
            canonical_directory(
                root.join("repositories/link").to_str().unwrap(),
                &root.join("repositories"),
                "repositoryPath"
            )
            .unwrap_err()[0]
                .code,
            "symlink-ambiguous"
        );
        assert!(writable(&repository));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn repository_coordinates_preserve_host_and_reject_credentials() {
        for value in [
            "https://github.com/meiji-industries/sampler",
            "https://github.com/meiji-industries/sampler.git",
            "git@github.com:meiji-industries/sampler.git",
        ] {
            let coordinate = repository_coordinate(value).unwrap();
            assert_eq!(coordinate.host, "github");
            assert_eq!(coordinate.repository, "meiji-industries/sampler");
            assert_eq!(coordinate.name, "sampler");
        }
        assert_eq!(
            repository_coordinate("git@github.com:meiji-industries/sampler.git")
                .unwrap()
                .clone_url,
            "git@github.com:meiji-industries/sampler.git"
        );
        assert_eq!(
            repository_coordinate("https://github.com/Owner/Repo.git/").unwrap(),
            Coordinate {
                host: "github".to_owned(),
                repository: "owner/repo".to_owned(),
                name: "Repo".to_owned(),
                clone_url: "https://github.com/owner/repo.git".to_owned(),
            }
        );
        assert_eq!(
            repository_coordinate("git@bitbucket.org:Team/Repo.git").unwrap(),
            Coordinate {
                host: "bitbucket".to_owned(),
                repository: "team/repo".to_owned(),
                name: "Repo".to_owned(),
                clone_url: "git@bitbucket.org:team/repo.git".to_owned(),
            }
        );
        for value in [
            "https://github.com/owner/repo//",
            "https://github.com/owner/repo?token=value",
            "https://user:secret@github.com/owner/repo",
            "https://token@github.com/meiji-industries/sampler.git",
            "https://gitlab.com/meiji-industries/sampler.git",
            "https://github.com/-owner/repo",
            "https://github.com/owner/../repo",
        ] {
            assert!(repository_coordinate(value).is_none(), "{value}");
        }
    }

    /// GitHub's `/user` and `/repos/{owner}/{name}` answering with `repository`.
    async fn github_with(repository: Arc<Mutex<Value>>) -> String {
        github_api(
            Router::new()
                .route("/user", get(|| async { Json(json!({"login": "acme"})) }))
                .route(
                    "/repos/{owner}/{name}",
                    get(
                        move |axum::extract::Path((owner, _)): axum::extract::Path<(
                            String,
                            String,
                        )>| {
                            let repository = repository.clone();
                            async move {
                                let mut value = repository.lock().unwrap().clone();
                                value["id"] = json!(if owner == "other" { 2 } else { 1 });
                                Json(value)
                            }
                        },
                    ),
                ),
        )
        .await
    }

    #[tokio::test]
    async fn local_inspection_fetches_origin_and_checks_github_identity() {
        let root = temporary("suplex-project-inspect");
        let local = root.join("repo");
        github_checkout(&local, &root.join("bare"), "acme/repo");
        let answer = Arc::new(Mutex::new(
            json!({"full_name": "acme/repo", "html_url": "https://github.com/acme/repo"}),
        ));
        let base = github_with(answer.clone()).await;
        let github = Github {
            api: Some((base.clone(), "fixture-token".to_owned())),
            git: None,
            company: None,
        };

        let inspected = inspect(&local, "main", "github", None).unwrap();
        assert_eq!(inspected.remote_repository, "acme/repo");
        assert_eq!(inspected.base_sha.len(), 40);
        assert_eq!(inspected.canonical_path, local);
        assert_eq!(
            inspect(&local.join(".git"), "main", "github", None)
                .unwrap()
                .canonical_path,
            local
        );
        let access = github.access().await.unwrap();
        verify_github(Some(&access), "acme/repo").await.unwrap();

        let worktrees = root.join("worktrees");
        fs::create_dir_all(&worktrees).unwrap();
        let input = LocalProjectInput {
            name: " Local project ",
            repository_path: local.to_str().unwrap(),
            worktree_root: worktrees.to_str().unwrap(),
            repository: "ACME/REPO",
            base_branch: "main",
            setup_command: " pnpm install ",
            verification_command: " pnpm test ",
        };
        let prepared = prepare_local_project(&github, &root, &root, &input, "github")
            .await
            .unwrap();
        assert_eq!(prepared.name, "Local project");
        assert_eq!(prepared.repository, "acme/repo");
        assert_eq!(prepared.setup_command, "pnpm install");
        let mut database = crate::platform::database::SuplexDatabase::open(
            &root.join("service.sqlite"),
            crate::platform::database::OpenMode::Migrate,
        )
        .unwrap();
        let now = chrono::Utc::now();
        let admin = crate::identity::auth::development_sign_in(&mut database, now)
            .unwrap()
            .user;
        let company = crate::identity::companies::create_company(
            &mut database,
            &admin.id,
            "Repository integration",
            now,
        )
        .unwrap();
        let created = crate::projects::service::create_local(
            &mut database,
            &admin.id,
            &company.id,
            &prepared,
            crate::projects::service::CreateLocalOptions {
                root_profile_id: "profile_native_root",
                worker_profile_id: "profile_native_worker",
                configuration: None,
                now,
            },
        )
        .unwrap();
        assert_eq!(created.repository.as_deref(), Some("acme/repo"));
        assert_eq!(Path::new(&created.repository_path), local);
        drop(database);

        let mismatch = LocalProjectInput {
            repository: "other/repository",
            ..input
        };
        assert_eq!(
            prepare_local_project(&github, &root, &root, &mismatch, "github")
                .await
                .unwrap_err()[0]
                .code,
            "repository-mismatch"
        );
        assert_eq!(
            inspect(&local, "main", "bitbucket", None).unwrap_err()[0].code,
            "repository-identity"
        );
        assert_eq!(
            inspect(&local, "missing", "github", None).unwrap_err()[0].code,
            "repository-unavailable"
        );
        let anonymous = crate::integrations::github::Access::for_api(&base, None).unwrap();
        assert_eq!(
            verify_github(Some(&anonymous), "acme/repo")
                .await
                .unwrap_err()
                .code,
            "github-auth-unavailable"
        );
        assert_eq!(
            verify_github(None, "acme/repo").await.unwrap_err().code,
            "github-auth-unavailable"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn github_verification_accepts_renames_and_rejects_invalid_hosts_and_paths() {
        let answer = Arc::new(Mutex::new(Value::Null));
        let base = github_with(answer.clone()).await;
        let access =
            crate::integrations::github::Access::for_api(&base, Some("fixture".into())).unwrap();
        for (full_name, url, code) in [
            (
                "acme/repo.git",
                "https://github.com/acme/repo",
                "provider-path",
            ),
            (
                "acme/repo",
                "https://notgithub.com/acme/repo",
                "provider-host",
            ),
            (
                "acme/repo",
                "https://github.com/other/repo",
                "provider-path",
            ),
        ] {
            *answer.lock().unwrap() = json!({"full_name": full_name, "html_url": url});
            assert_eq!(
                verify_github(Some(&access), "acme/repo")
                    .await
                    .unwrap_err()
                    .code,
                code,
                "{full_name} {url}"
            );
        }
        *answer.lock().unwrap() =
            json!({"full_name": "acme/renamed", "html_url": "https://github.com/acme/renamed"});
        verify_github(Some(&access), "acme/repo").await.unwrap();
        let missing = github_api(
            Router::new()
                .route("/user", get(|| async { Json(json!({"login": "acme"})) }))
                .route(
                    "/repos/{owner}/{name}",
                    get(|| async {
                        (
                            axum::http::StatusCode::NOT_FOUND,
                            Json(json!({"message": "Not Found"})),
                        )
                    }),
                ),
        )
        .await;
        let access =
            crate::integrations::github::Access::for_api(&missing, Some("fixture".into())).unwrap();
        assert_eq!(
            verify_github(Some(&access), "acme/repo")
                .await
                .unwrap_err()
                .code,
            "github-repository-unavailable"
        );
    }

    #[test]
    fn project_fields_match_save_time_boundaries() {
        for value in ["", " leading", "trailing ", "x".repeat(81).as_str()] {
            assert!(!valid_name(value), "{value}");
        }
        assert!(valid_name("Équipe 2"));
        assert!(valid_name("Project"));
        assert!(!valid_repository("owner/-repo"));
        assert!(valid_repository("owner/repo"));
        for value in [
            "/main",
            ".branch",
            "a..b",
            "feature..token",
            "branch.lock",
            "a//b",
            "space here",
            "@bad",
        ] {
            assert!(!valid_branch(value), "{value}");
        }
        assert!(valid_branch("feature/local-project"));
        assert!(valid_command("pnpm test"));
        assert!(!valid_command("echo token =secret"));
        assert!(!valid_command("echo one\necho two"));
    }
}
