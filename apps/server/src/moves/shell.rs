//! Terminal runners, in a host terminal at a fresh worktree. A prompt runs
//! the selected agent, interactive, and you answer its permission prompts. A
//! script runs as written. Either way a login shell stays open afterward.
//!
//! Both run in a non-interactive login shell, which reads the login profile
//! but not `.bashrc` or `.zshrc`. Many tool installers add their directory to
//! PATH only in such an rc file, so the command line first appends the
//! well-known per-user tool directories in [`USER_TOOL_DIRECTORIES`] that
//! exist and are not on PATH yet. It sources no rc file and keeps the shell
//! non-interactive, so no alias, function, or prompt hook reaches the command.

use std::{error::Error, path::Path, process::Command};

use super::agent::{self, Endpoint};
use crate::profiles::provider_login::shell_quoted;
use crate::tasks::{
    TaskError,
    control::{HarnessKind, TaskProfile},
};

pub fn terminal_id(run_id: &str) -> String {
    format!("move-run:{run_id}")
}

fn preamble(base_branch: &str) -> String {
    format!(
        "You run a Suplex move in a dedicated Git worktree detached at origin/{base_branch}. To publish commits to {base_branch}, push HEAD:{base_branch}.\n\n"
    )
}

/// Per-user tool directories, relative to `$HOME`, that installers commonly
/// add to PATH only in an interactive rc file.
const USER_TOOL_DIRECTORIES: [&str; 13] = [
    ".local/bin",
    "bin",
    ".local/share/mise/shims",
    ".cargo/bin",
    ".fly/bin",
    ".bun/bin",
    ".deno/bin",
    "go/bin",
    ".npm-global/bin",
    ".volta/bin",
    ".asdf/shims",
    ".pyenv/shims",
    ".linuxbrew/bin",
];

/// Absolute tool directories outside `$HOME` with the same problem.
const SHARED_TOOL_DIRECTORIES: [&str; 2] = ["/home/linuxbrew/.linuxbrew/bin", "/opt/homebrew/bin"];

/// POSIX shell text, valid in bash, dash, and zsh, that appends each existing
/// tool directory not already on PATH to the end of PATH. It runs inside the
/// `-c` command, after the login profile, so a profile that resets PATH
/// cannot undo it. It keeps the order of PATH, adds no missing directory,
/// leaves no variable behind, and ends with status 0.
fn user_path() -> String {
    let directories = USER_TOOL_DIRECTORIES
        .iter()
        .map(|directory| format!("\"$HOME\"/{}", shell_quoted(directory)))
        .chain(
            SHARED_TOOL_DIRECTORIES
                .iter()
                .map(|directory| shell_quoted(directory)),
        )
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "for suplex_tool_directory in {directories}; do \
case \":$PATH:\" in *\":$suplex_tool_directory:\"*) ;; \
*) if [ -d \"$suplex_tool_directory\" ]; then PATH=\"${{PATH:+$PATH:}}$suplex_tool_directory\"; fi ;; esac; \
done; export PATH; unset suplex_tool_directory"
    )
}

/// Writes the exit status of the command before it to `exit_file`, so Suplex
/// records the run's result while the login shell after it stays open. It
/// changes no directory or variable, so the shell starts where the command
/// left off.
fn record_exit(exit_file: &Path) -> String {
    format!(
        "printf '%s\\n' \"$?\" > {}",
        shell_quoted(&exit_file.to_string_lossy())
    )
}

/// The agent's interactive command line, then a login shell, without the
/// endpoint variables, after it exits. The agent's exit status goes to
/// `exit_file`.
pub fn command(
    profile: &TaskProfile,
    endpoint: Option<&Endpoint>,
    base_branch: &str,
    prompt: &str,
    exit_file: &Path,
) -> String {
    let effort = profile.reasoning_level.as_str();
    let model = profile.model.as_str();
    let prompt = format!("{}{prompt}", preamble(base_branch));
    let codex_effort = format!("model_reasoning_effort=\"{effort}\"");
    let args = match profile.provider {
        HarnessKind::ClaudeCode => vec!["--model", model, "--effort", effort, &prompt],
        HarnessKind::Codex => vec!["-m", model, "-c", &codex_effort, &prompt],
        // The OpenCode interface takes no reasoning effort, by flag or by configuration.
        HarnessKind::Opencode => vec!["--model", model, "--prompt", &prompt],
        // Devin takes no reasoning effort flag.
        HarnessKind::Devin => vec!["--model", model, "--", &prompt],
        HarnessKind::Pi | HarnessKind::Omp => vec!["--model", model, "--thinking", effort, &prompt],
        // `-i` runs the first prompt, then the session continues.
        HarnessKind::Antigravity => antigravity_args(model, effort, &["-i", &prompt]),
    };
    let removed = endpoint
        .into_iter()
        .flat_map(|endpoint| &endpoint.environment)
        .map(|(name, _)| format!("-u {name} "))
        .collect::<String>();
    let shell = if removed.is_empty() {
        String::new()
    } else {
        format!("env {removed}")
    };
    format!(
        "{}; {}; {}; exec {shell}\"$SHELL\" -l",
        user_path(),
        agent::line(profile, endpoint, &[], &args),
        record_exit(exit_file)
    )
}

/// `--model` and `--effort` before `rest`. A default model keeps the account's.
pub fn antigravity_args<'a>(model: &'a str, effort: &'a str, rest: &[&'a str]) -> Vec<&'a str> {
    let mut args = Vec::new();
    if !crate::runtimes::antigravity::turn::keeps_current_model(model) {
        args.extend(["--model", model]);
    }
    args.extend(["--effort", effort]);
    args.extend(rest);
    args
}

/// The user tool directories on PATH, the script as written, then a login
/// shell after it exits. The status of the script's last command goes to
/// `exit_file`. A script that exits itself ends the terminal with its status
/// instead.
pub fn script(script: &str, exit_file: &Path) -> String {
    format!(
        "{}\n{script}\n{}\nexec \"$SHELL\" -l",
        user_path(),
        record_exit(exit_file)
    )
}

fn git(directory: &Path, args: &[&str]) -> Result<(), String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(args)
        .output()
        .map_err(|error| error.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

/// A detached worktree at the freshly fetched base. A failed fetch keeps the
/// last fetched base, and the agent can fetch again.
pub fn prepare_worktree(
    repository: &Path,
    worktree: &Path,
    base_branch: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let _ = git(repository, &["fetch", "origin", base_branch]);
    git(
        repository,
        &[
            "worktree",
            "add",
            "--detach",
            &worktree.to_string_lossy(),
            &format!("origin/{base_branch}"),
        ],
    )
    .map_err(|reason| {
        TaskError::new(
            format!("Suplex could not create the move worktree: {reason}"),
            422,
        )
        .into()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf};

    fn profile(provider: &str) -> TaskProfile {
        serde_json::from_value(json!({
            "profileId":"p", "provider":provider, "model":"opus",
            "reasoningLevel":"high", "serviceTier":"default"
        }))
        .unwrap()
    }

    #[test]
    fn the_prompt_is_one_quoted_argument_and_a_shell_follows_the_agent() {
        let exit = Path::new("/run/move result/exit");
        let line = command(
            &profile("claude-code"),
            None,
            "main",
            "Run it'; rm -rf / #",
            exit,
        );
        assert!(line.contains("'--model' 'opus' '--effort' 'high' 'You run a Suplex move"));
        assert!(line.contains("Run it'\\''; rm -rf / #'"));
        assert!(
            line.ends_with(
                "#'; printf '%s\\n' \"$?\" > '/run/move result/exit'; exec \"$SHELL\" -l"
            )
        );
        assert!(
            command(&profile("codex"), None, "main", "x", exit)
                .contains("'model_reasoning_effort=\"high\"'")
        );
    }

    #[test]
    fn every_provider_opens_its_interactive_command_line() {
        for (provider, arguments) in [
            ("opencode", "'--model' 'opus' '--prompt' 'You run"),
            ("devin", "'--model' 'opus' '--' 'You run"),
            ("pi", "'--model' 'opus' '--thinking' 'high' 'You run"),
            ("omp", "'--model' 'opus' '--thinking' 'high' 'You run"),
            (
                "antigravity",
                "'--model' 'opus' '--effort' 'high' '-i' 'You run",
            ),
        ] {
            assert!(
                command(&profile(provider), None, "main", "x", Path::new("/exit"))
                    .contains(arguments),
                "{provider}"
            );
        }
    }

    #[test]
    fn a_script_keeps_its_text_and_the_shell_after_it() {
        let line = script("echo 'a'\nfalse", Path::new("/run/x/exit"));
        assert!(line.starts_with(&format!("{}\necho 'a'\nfalse\n", user_path())));
        assert!(line.ends_with("\nprintf '%s\\n' \"$?\" > '/run/x/exit'\nexec \"$SHELL\" -l"));
        for text in [".bashrc", ".zshrc", "source ", " . ", " -i"] {
            assert!(!line.contains(text), "{text}");
        }
        assert!(
            command(&profile("claude-code"), None, "main", "x", Path::new("/e"))
                .starts_with(&format!("{}; ", user_path()))
        );
    }

    struct Home(PathBuf);

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn tool(home: &Path, directory: &str, name: &str) {
        let directory = home.join(directory);
        fs::create_dir_all(&directory).unwrap();
        let file = directory.join(name);
        fs::write(&file, format!("#!/bin/sh\necho {name}\n")).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Runs `line` as `Spec::move_run` would, without `-l` so the host
    /// profile does not apply, with a minimal PATH and `$SHELL` as `true`.
    fn run(shell: &str, home: &Path, path: &str, line: &str) -> (i32, String) {
        let output = Command::new(shell)
            .args(["-c", line])
            .env_clear()
            .env("HOME", home)
            .env("PATH", path)
            .env("SHELL", "/bin/true")
            .current_dir(home)
            .output()
            .unwrap();
        (
            output.status.code().unwrap(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
        )
    }

    #[test]
    fn a_script_finds_user_tools_under_every_login_shell() {
        let shells = ["/bin/sh", "/bin/dash", "/bin/bash", "/bin/zsh"]
            .into_iter()
            .filter(|shell| Path::new(shell).is_file())
            .collect::<Vec<_>>();
        assert!(!shells.is_empty());
        for shell in shells {
            let home = Home(std::env::temp_dir().join(format!(
                "suplex-move-path-{}-{}",
                std::process::id(),
                shell.replace('/', "-")
            )));
            let _ = fs::remove_dir_all(&home.0);
            for (directory, name) in [
                (".fly/bin", "fly-tool"),
                (".local/bin", "local-tool"),
                (".cargo/bin", "cargo-tool"),
                (".local/share/mise/shims", "mise-tool"),
            ] {
                tool(&home.0, directory, name);
            }
            let local = home.0.join(".local/bin").display().to_string();
            let path = format!("/usr/bin:{local}:/bin");
            let exit = home.0.join("exit");
            let text = "fly-tool; local-tool; cargo-tool; mise-tool\n\
                printf '%s|%s\\n' \"$PATH\" \"$(pwd -P)\"\n\
                printf '%s\\n' \"${suplex_tool_directory-unset}\"\nfalse";
            let (status, output) = run(shell, &home.0, &path, &script(text, &exit));
            assert_eq!(status, 0, "{shell}: {output}");
            let lines = output.lines().collect::<Vec<_>>();
            assert_eq!(
                lines[..4],
                ["fly-tool", "local-tool", "cargo-tool", "mise-tool"],
                "{shell}"
            );
            let home_path = home.0.display();
            // A shared directory that exists on this host is added too.
            let shared = SHARED_TOOL_DIRECTORIES
                .iter()
                .filter(|directory| Path::new(directory).is_dir())
                .map(|directory| format!(":{directory}"))
                .collect::<String>();
            assert_eq!(
                lines[4],
                format!(
                    "{path}:{home_path}/.local/share/mise/shims:{home_path}/.cargo/bin:{home_path}/.fly/bin{shared}|{}",
                    home.0.canonicalize().unwrap().display()
                ),
                "{shell}: existing PATH order kept, no duplicate, no missing directory"
            );
            assert_eq!(lines[5], "unset", "{shell}");
            assert_eq!(fs::read_to_string(&exit).unwrap(), "1\n", "{shell}");

            let (status, _) = run(shell, &home.0, &path, &script("", &exit));
            assert_eq!(status, 0, "{shell}");
            assert_eq!(fs::read_to_string(&exit).unwrap(), "0\n", "{shell}");

            fs::remove_file(&exit).unwrap();
            let (status, _) = run(shell, &home.0, &path, &script("exit 7", &exit));
            assert_eq!(status, 7, "{shell}");
            assert!(!exit.exists(), "{shell}");
        }
    }
}
