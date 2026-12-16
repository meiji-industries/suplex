//! Strict, default-deny read-only shell command verifier for Antigravity
//! Coordinator and Advisor turns.
//!
//! `agy acp` does not ship a dedicated grep/search tool in read-only roles, so
//! Advisors and Coordinators may invoke `run_command` (`kind: "execute"`) for
//! strictly verified read-only inspection commands. Anything outside the
//! allowlist — including redirections, chaining, command substitution, subshells,
//! unknown binaries, and mutating or command-executing flags — is rejected.

use serde_json::Value;

const COMMAND_KEYS: [&str; 5] = [
    "CommandLine",
    "command",
    "commandLine",
    "command_line",
    "cmd",
];

/// Returns `true` when an ACP `execute` tool call is strictly verified as a
/// read-only inspection command.
pub(crate) fn is_allowed_execute_call(call: &Value) -> bool {
    let raw_input = &call["rawInput"];
    if raw_input["IsDaemon"] == true || raw_input["isDaemon"] == true {
        return false;
    }
    match raw_input {
        Value::Object(map) => {
            let mut saw_command_key = false;
            for key in COMMAND_KEYS {
                let Some(value) = map.get(key) else {
                    continue;
                };
                if value.is_null() {
                    continue;
                }
                saw_command_key = true;
                if !is_allowed_command_value(value) {
                    return false;
                }
            }
            if saw_command_key {
                return true;
            }
            // Fall back to `title` only when `rawInput` provides no command field.
            call["title"].as_str().is_some_and(is_safe_readonly_command)
        }
        Value::String(command) => is_safe_readonly_command(command),
        Value::Array(items) => is_safe_readonly_argv_value(items),
        Value::Null => call["title"].as_str().is_some_and(is_safe_readonly_command),
        Value::Bool(_) | Value::Number(_) => false,
    }
}

/// Extracts a human-readable command string from `rawInput` (when present) for
/// turn logs and permission-denial diagnostics.
pub(crate) fn command_display_from_input(raw_input: &Value) -> Option<String> {
    match raw_input {
        Value::Object(map) => COMMAND_KEYS.iter().find_map(|key| {
            let value = map.get(*key)?;
            display_command_value(value)
        }),
        Value::String(_) | Value::Array(_) => display_command_value(raw_input),
        Value::Null | Value::Bool(_) | Value::Number(_) => None,
    }
}

/// Extracts a human-readable command string from an ACP `toolCall` object.
pub(crate) fn command_display(call: &Value) -> Option<String> {
    command_display_from_input(&call["rawInput"]).or_else(|| {
        (call["kind"].as_str() == Some("execute"))
            .then(|| call["title"].as_str())
            .flatten()
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_owned)
    })
}

fn display_command_value(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Value::Array(items) => {
            let parts = items
                .iter()
                .map(|item| item.as_str())
                .collect::<Option<Vec<_>>>()?;
            (!parts.is_empty()).then(|| parts.join(" "))
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::Object(_) => None,
    }
}

fn is_allowed_command_value(value: &Value) -> bool {
    match value {
        Value::String(command) => is_safe_readonly_command(command),
        Value::Array(items) => is_safe_readonly_argv_value(items),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::Object(_) => false,
    }
}

fn is_safe_readonly_argv_value(items: &[Value]) -> bool {
    let Some(argv) = items
        .iter()
        .map(|item| item.as_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    if argv.is_empty() || argv.iter().any(|arg| has_forbidden_control_char(arg)) {
        return false;
    }
    is_allowed_command(&argv)
}

/// Strictly parses a shell command line into pipeline stages (respecting single
/// and double quotes) and verifies every stage against the read-only allowlist.
pub(crate) fn is_safe_readonly_command(command: &str) -> bool {
    let Some(stages) = parse_readonly_pipeline(command) else {
        return false;
    };
    !stages.is_empty() && stages.iter().all(|stage| is_allowed_command(stage))
}

fn has_forbidden_control_char(text: &str) -> bool {
    text.chars().any(|ch| {
        (ch.is_control() && ch != '\t') || matches!(ch, '\u{0085}' | '\u{2028}' | '\u{2029}')
    })
}

/// Shell-quote-aware tokenizer that allows ONLY single `|` pipes between
/// commands and rejects all other shell control, redirection, substitution,
/// grouping, and unclosed-quote constructs.
fn parse_readonly_pipeline(input: &str) -> Option<Vec<Vec<String>>> {
    if input.trim().is_empty() || has_forbidden_control_char(input) {
        return None;
    }
    let mut stages: Vec<Vec<String>> = Vec::new();
    let mut stage: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            ' ' | '\t' => {
                if in_word {
                    stage.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            '|' => {
                if matches!(chars.peek(), Some('|' | '&')) {
                    return None;
                }
                if in_word {
                    stage.push(std::mem::take(&mut word));
                    in_word = false;
                }
                if stage.is_empty() {
                    return None;
                }
                stages.push(std::mem::take(&mut stage));
            }
            ';' | '&' | '<' | '>' | '(' | ')' | '`' | '$' | '{' | '}' => return None,
            '#' if !in_word => return None,
            '\\' => {
                let escaped = chars.next()?;
                word.push(escaped);
                in_word = true;
            }
            '\'' => {
                in_word = true;
                let mut closed = false;
                for inner in chars.by_ref() {
                    if inner == '\'' {
                        closed = true;
                        break;
                    }
                    word.push(inner);
                }
                if !closed {
                    return None;
                }
            }
            '"' => {
                in_word = true;
                let mut closed = false;
                while let Some(inner) = chars.next() {
                    match inner {
                        '"' => {
                            closed = true;
                            break;
                        }
                        '`' => return None,
                        '$' => {
                            // Inside double quotes, `$` immediately before the closing quote
                            // or whitespace is literal in POSIX sh/bash/zsh (e.g. regex `"foo$"`).
                            // Reject everything else (`$(...)`, `${...}`, `$VAR`, etc.).
                            if matches!(chars.peek(), Some('"' | ' ' | '\t')) {
                                word.push('$');
                            } else {
                                return None;
                            }
                        }
                        '\\' => {
                            let next = chars.next()?;
                            if matches!(next, '"' | '\\' | '$' | '`') {
                                word.push(next);
                            } else {
                                word.push('\\');
                                word.push(next);
                            }
                        }
                        other => word.push(other),
                    }
                }
                if !closed {
                    return None;
                }
            }
            other => {
                word.push(other);
                in_word = true;
            }
        }
    }

    if in_word {
        stage.push(word);
    }
    if stage.is_empty() {
        return None;
    }
    stages.push(stage);
    Some(stages)
}

fn is_allowed_command(argv: &[String]) -> bool {
    let Some((program, args)) = argv.split_first() else {
        return false;
    };
    if program.is_empty() || program.contains('/') || program.contains('=') {
        return false;
    }
    match program.as_str() {
        "ls" | "cat" | "wc" | "nl" | "stat" | "file" | "pwd" | "realpath" | "readlink"
        | "dirname" | "basename" | "cut" | "tr" | "diff" | "grep" | "egrep" | "fgrep" | "uname"
        | "nproc" | "sw_vers" | "whoami" | "id" | "uptime" | "df" | "du" | "which" | "locale"
        | "getconf" | "jq" | "shasum" | "sha256sum" | "sha512sum" | "md5" | "md5sum" | "cksum"
        | "cmp" | "comm" | "paste" | "fold" | "column" | "expand" | "unexpand" | "strings"
        | "nm" | "otool" | "ldd" | "readelf" | "objdump" | "od" | "hexdump" | "echo" | "printf"
        | "test" | "[" | "true" | "false" => true,
        "arch" => is_safe_arch(args),
        "hostname" => is_safe_hostname(args),
        "date" => is_safe_date(args),
        "command" => is_safe_command_lookup(args),
        "rg" => is_safe_rg(args),
        "head" | "tail" => is_safe_head_or_tail(args),
        "sort" => is_safe_sort(args),
        "uniq" => is_safe_uniq(args),
        "tree" => is_safe_tree(args),
        "find" => is_safe_find(args),
        "fd" | "fdfind" => is_safe_fd(args),
        "sed" => is_safe_sed(args),
        "git" => is_safe_git(args),
        "rustc" | "cargo" | "node" | "npm" | "pnpm" | "yarn" | "python" | "python3" | "uv"
        | "ffmpeg" | "ffprobe" | "clang" | "gcc" | "cmake" | "gh" | "docker" | "mise" => {
            is_version_probe(args)
        }
        "go" => is_version_probe(args) || matches!(args, [arg] if arg == "version"),
        "rustup" => is_safe_rustup(args),
        _ => false,
    }
}

/// On macOS, `arch -arm64 <prog>` executes `<prog>`, so allow only bare `arch`
/// (or `--version` / `--help`).
fn is_safe_arch(args: &[String]) -> bool {
    args.is_empty() || matches!(args, [arg] if matches!(arg.as_str(), "--version" | "--help"))
}

fn is_safe_hostname(args: &[String]) -> bool {
    for arg in args {
        if matches!(
            arg.as_str(),
            "-s" | "-f"
                | "-d"
                | "-i"
                | "-I"
                | "-a"
                | "-A"
                | "-y"
                | "--short"
                | "--fqdn"
                | "--long"
                | "--domain"
                | "--ip-address"
                | "--all-ip-addresses"
                | "--alias"
                | "--all-fqdns"
                | "--nis"
                | "--yp"
                | "--version"
                | "--help"
        ) {
            continue;
        }
        if let Some(short) = short_flags(arg)
            && short
                .chars()
                .all(|ch| matches!(ch, 's' | 'f' | 'd' | 'i' | 'I' | 'a' | 'A'))
        {
            continue;
        }
        return false;
    }
    true
}

fn is_safe_date(args: &[String]) -> bool {
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg.starts_with('+') {
            index += 1;
            continue;
        }
        if matches!(
            arg,
            "-u" | "--utc"
                | "--universal"
                | "-R"
                | "--rfc-email"
                | "--rfc-2822"
                | "-I"
                | "--iso-8601"
                | "-j"
                | "--version"
                | "--help"
        ) || arg
            .strip_prefix("-I")
            .or_else(|| arg.strip_prefix("--iso-8601="))
            .is_some_and(|fmt| matches!(fmt, "date" | "hours" | "minutes" | "seconds" | "ns"))
            || arg.starts_with("--rfc-3339=")
            || arg.starts_with("--date=")
            || arg.starts_with("--reference=")
        {
            index += 1;
            continue;
        }
        if matches!(arg, "-d" | "--date" | "-r" | "--reference" | "--rfc-3339") {
            if index + 1 >= args.len() {
                return false;
            }
            index += 2;
            continue;
        }
        return false;
    }
    true
}

/// Allows ONLY POSIX lookup (`command -v <cmd>...` or `command -V <cmd>...`,
/// optionally with `-p`) and rejects plain `command <cmd>` execution.
fn is_safe_command_lookup(args: &[String]) -> bool {
    let mut saw_lookup_flag = false;
    let mut after_double_dash = false;
    let mut positional = 0usize;

    for arg in args {
        if after_double_dash {
            positional += 1;
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            continue;
        }
        if positional == 0
            && let Some(short) = short_flags(arg)
        {
            if !short.chars().all(|ch| matches!(ch, 'v' | 'V' | 'p')) {
                return false;
            }
            if short.chars().any(|ch| matches!(ch, 'v' | 'V')) {
                saw_lookup_flag = true;
            }
            continue;
        }
        if positional == 0 && arg.starts_with('-') {
            return false;
        }
        positional += 1;
    }

    saw_lookup_flag && positional >= 1
}

fn is_version_probe(args: &[String]) -> bool {
    matches!(args, [arg] if matches!(arg.as_str(), "--version" | "-V" | "-version"))
}

fn is_safe_rustup(args: &[String]) -> bool {
    if is_version_probe(args) {
        return true;
    }
    matches!(
        args.iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .as_slice(),
        ["show"] | ["show", "active-toolchain"] | ["toolchain", "list"]
    )
}

fn is_safe_rg(args: &[String]) -> bool {
    for arg in args {
        if arg == "--" {
            break;
        }
        if arg == "--pre"
            || arg == "--pre-glob"
            || arg.starts_with("--pre=")
            || arg.starts_with("--pre-glob=")
        {
            return false;
        }
    }
    true
}

fn is_safe_head_or_tail(args: &[String]) -> bool {
    for arg in args {
        if arg == "--" {
            break;
        }
        if arg == "--follow"
            || arg.starts_with("--follow=")
            || arg == "--retry"
            || arg == "--pid"
            || arg.starts_with("--pid=")
        {
            return false;
        }
        if let Some(short) = short_flags(arg)
            && short.chars().any(|ch| matches!(ch, 'f' | 'F'))
        {
            return false;
        }
    }
    true
}

fn is_safe_sort(args: &[String]) -> bool {
    for arg in args {
        if arg == "--" {
            break;
        }
        if arg == "-o"
            || arg == "--output"
            || arg.starts_with("--output=")
            || arg == "--compress-program"
            || arg.starts_with("--compress-program=")
        {
            return false;
        }
        if let Some(short) = short_flags(arg) {
            for ch in short.chars() {
                if ch == 'o' {
                    return false;
                }
                if matches!(ch, 'k' | 't' | 'T' | 'S') {
                    break;
                }
            }
        }
    }
    true
}

/// `uniq [INPUT [OUTPUT]]` overwrites `OUTPUT` when given a second positional
/// argument, so allow at most one positional argument.
fn is_safe_uniq(args: &[String]) -> bool {
    let mut index = 0;
    let mut after_double_dash = false;
    let mut positional = 0usize;
    while index < args.len() {
        let arg = &args[index];
        if after_double_dash {
            positional += 1;
            index += 1;
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            index += 1;
            continue;
        }
        if matches!(
            arg.as_str(),
            "-f" | "-s" | "-w" | "--skip-fields" | "--skip-chars" | "--check-chars"
        ) {
            index += 2;
            continue;
        }
        if arg.starts_with('-') && arg != "-" {
            index += 1;
            continue;
        }
        positional += 1;
        index += 1;
    }
    positional <= 1
}

fn is_safe_tree(args: &[String]) -> bool {
    for arg in args {
        if arg == "--" {
            break;
        }
        if arg == "-o" || arg == "--output" || arg.starts_with("--output=") {
            return false;
        }
        if let Some(short) = short_flags(arg) {
            for ch in short.chars() {
                if ch == 'o' {
                    return false;
                }
                if matches!(ch, 'L' | 'P' | 'I' | 'T' | 'H') {
                    break;
                }
            }
        }
    }
    true
}

fn is_safe_find(args: &[String]) -> bool {
    for arg in args {
        if matches!(
            arg.as_str(),
            "-exec"
                | "-execdir"
                | "-ok"
                | "-okdir"
                | "-delete"
                | "-fprint"
                | "-fprint0"
                | "-fprintf"
                | "-fls"
        ) || arg.starts_with("-exec")
            || arg.starts_with("-ok")
            || arg.starts_with("-fprint")
        {
            return false;
        }
    }
    true
}

fn is_safe_fd(args: &[String]) -> bool {
    for arg in args {
        if arg == "--" {
            break;
        }
        if arg == "-x"
            || arg == "-X"
            || arg == "--exec"
            || arg.starts_with("--exec=")
            || arg == "--exec-batch"
            || arg.starts_with("--exec-batch=")
        {
            return false;
        }
        if let Some(short) = short_flags(arg) {
            for ch in short.chars() {
                if matches!(ch, 'x' | 'X') {
                    return false;
                }
                if matches!(ch, 'e' | 'E' | 't' | 'd' | 'S' | 'c' | 'j' | 'o') {
                    break;
                }
            }
        }
    }
    true
}

/// Allows ONLY `sed -n` (quiet/silent) with simple address-print scripts such
/// as `1,200p`, `42p`, `10,$p`, `10,+20p`, or `1,50p;50q`.
fn is_safe_sed(args: &[String]) -> bool {
    let mut quiet = false;
    let mut scripts: Vec<&str> = Vec::new();
    let mut index = 0;

    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--" {
            index += 1;
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            break;
        }
        match arg {
            "-n" | "--quiet" | "--silent" => {
                quiet = true;
                index += 1;
            }
            "-e" | "--expression" => {
                let Some(script) = args.get(index + 1) else {
                    return false;
                };
                scripts.push(script.as_str());
                index += 2;
            }
            _ if arg.starts_with("--expression=") => {
                scripts.push(&arg["--expression=".len()..]);
                index += 1;
            }
            _ if arg.starts_with("-e") && arg.len() > 2 => {
                scripts.push(&arg[2..]);
                index += 1;
            }
            _ => return false,
        }
    }

    if !quiet {
        return false;
    }
    if scripts.is_empty() {
        let Some(script) = args.get(index) else {
            return false;
        };
        scripts.push(script.as_str());
    }
    !scripts.is_empty() && scripts.into_iter().all(is_safe_sed_print_script)
}

fn is_safe_sed_print_script(script: &str) -> bool {
    let trimmed = script.trim();
    if trimmed.is_empty() {
        return false;
    }
    let trimmed = trimmed.strip_suffix(';').unwrap_or(trimmed);
    let mut count = 0usize;
    for raw_part in trimmed.split(';') {
        let part = raw_part.trim();
        if part.is_empty() {
            return false;
        }
        let Some(cmd) = part.chars().last() else {
            return false;
        };
        if !matches!(cmd, 'p' | '=' | 'q') {
            return false;
        }
        let addr = part[..part.len() - cmd.len_utf8()].trim();
        if !addr.is_empty() {
            if let Some((start, end)) = addr.split_once(',') {
                if !is_sed_line_address(start.trim()) || !is_sed_end_address(end.trim()) {
                    return false;
                }
            } else if !is_sed_line_address(addr) {
                return false;
            }
        }
        count += 1;
    }
    count > 0
}

fn is_sed_line_address(addr: &str) -> bool {
    addr == "$"
        || (!addr.is_empty()
            && !addr.starts_with('0')
            && addr.bytes().all(|byte| byte.is_ascii_digit()))
}

fn is_sed_end_address(addr: &str) -> bool {
    if is_sed_line_address(addr) {
        return true;
    }
    let Some(rest) = addr.strip_prefix('+').or_else(|| addr.strip_prefix('~')) else {
        return false;
    };
    !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit())
}

fn is_safe_git(args: &[String]) -> bool {
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if !arg.starts_with('-') {
            break;
        }
        match arg {
            "-C" => {
                if index + 1 >= args.len() {
                    return false;
                }
                index += 2;
            }
            _ if arg.starts_with("-C") && arg.len() > 2 => {
                index += 1;
            }
            "--no-pager" | "-P" | "--literal-pathspecs" | "--no-optional-locks" => {
                index += 1;
            }
            _ => return false,
        }
    }

    let Some(subcommand) = args.get(index).map(String::as_str) else {
        return false;
    };
    let rest = &args[index + 1..];
    match subcommand {
        "status" | "rev-parse" | "rev-list" | "merge-base" | "merge-tree" | "ls-files"
        | "ls-tree" | "cat-file" | "describe" | "blame" | "for-each-ref" | "name-rev"
        | "check-ignore" => true,
        "diff" | "log" | "show" | "shortlog" => is_safe_git_output_command(rest),
        "grep" => is_safe_git_grep(rest),
        "branch" => is_safe_git_branch(rest),
        "tag" => is_safe_git_tag(rest),
        "remote" => is_safe_git_remote(rest),
        "config" => is_safe_git_config(rest),
        _ => false,
    }
}

fn is_safe_git_remote(args: &[String]) -> bool {
    let mut index = 0;
    while index < args.len() && matches!(args[index].as_str(), "-v" | "--verbose") {
        index += 1;
    }
    let rest = &args[index..];
    let Some((sub, sub_args)) = rest.split_first() else {
        return true;
    };
    match sub.as_str() {
        "show" => {
            let mut positional = 0usize;
            let mut after_double_dash = false;
            for arg in sub_args {
                if after_double_dash {
                    positional += 1;
                    continue;
                }
                if arg == "--" {
                    after_double_dash = true;
                    continue;
                }
                if arg == "-n" {
                    continue;
                }
                if arg.starts_with('-') {
                    return false;
                }
                positional += 1;
            }
            positional >= 1
        }
        "get-url" => {
            let mut positional = 0usize;
            let mut after_double_dash = false;
            for arg in sub_args {
                if after_double_dash {
                    positional += 1;
                    continue;
                }
                if arg == "--" {
                    after_double_dash = true;
                    continue;
                }
                if matches!(arg.as_str(), "--all" | "--push") {
                    continue;
                }
                if arg.starts_with('-') {
                    return false;
                }
                positional += 1;
            }
            positional == 1
        }
        _ => false,
    }
}

fn is_safe_git_config(args: &[String]) -> bool {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mode {
        Get,
        List,
    }

    let mut mode: Option<Mode> = None;
    let mut index = 0;
    let mut after_double_dash = false;
    let mut positional = 0usize;

    while index < args.len() {
        let arg = args[index].as_str();
        if after_double_dash {
            positional += 1;
            index += 1;
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            index += 1;
            continue;
        }
        match arg {
            "--get" | "--get-all" | "--get-regexp" => {
                if mode.is_some() {
                    return false;
                }
                mode = Some(Mode::Get);
                index += 1;
            }
            "--list" | "-l" => {
                if mode.is_some() {
                    return false;
                }
                mode = Some(Mode::List);
                index += 1;
            }
            "--local" | "--global" | "--system" | "--worktree" | "--includes" | "--no-includes"
            | "--show-origin" | "--show-scope" | "--name-only" | "-z" | "--null" | "--bool"
            | "--int" | "--bool-or-int" | "--path" | "--expiry-date" | "--fixed-value" => {
                index += 1;
            }
            "--default" | "--type" => {
                if index + 1 >= args.len() {
                    return false;
                }
                index += 2;
            }
            _ if arg.starts_with("--default=") || arg.starts_with("--type=") => {
                index += 1;
            }
            _ if arg.starts_with('-') => return false,
            _ => {
                positional += 1;
                index += 1;
            }
        }
    }

    match mode {
        Some(Mode::List) => positional == 0,
        Some(Mode::Get) => (1..=2).contains(&positional),
        None => false,
    }
}

fn is_safe_git_output_command(args: &[String]) -> bool {
    for arg in args {
        if arg == "--" {
            break;
        }
        if arg == "--output" || arg.starts_with("--output=") || arg == "--ext-diff" {
            return false;
        }
    }
    true
}

fn is_safe_git_grep(args: &[String]) -> bool {
    for arg in args {
        if arg == "--" {
            break;
        }
        if arg == "-O"
            || arg == "--open-files-in-pager"
            || arg.starts_with("--open-files-in-pager=")
        {
            return false;
        }
        if let Some(short) = short_flags(arg) {
            for ch in short.chars() {
                if ch == 'O' {
                    return false;
                }
                if matches!(ch, 'e' | 'f' | 'A' | 'B' | 'C' | 'm') {
                    break;
                }
            }
        }
    }
    true
}

fn is_safe_git_branch(args: &[String]) -> bool {
    if args.is_empty() {
        return true;
    }
    let mut index = 0;
    let mut list_mode = false;
    let mut after_double_dash = false;
    let mut positional = 0usize;

    while index < args.len() {
        let arg = args[index].as_str();
        if after_double_dash {
            positional += 1;
            index += 1;
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            index += 1;
            continue;
        }
        if matches!(arg, "--list" | "-l") {
            list_mode = true;
            index += 1;
            continue;
        }
        if matches!(
            arg,
            "-a" | "--all"
                | "-r"
                | "--remotes"
                | "-v"
                | "-vv"
                | "--verbose"
                | "--show-current"
                | "--abbrev"
                | "--no-abbrev"
                | "--color"
                | "--no-color"
                | "--column"
                | "--no-column"
                | "-i"
                | "--ignore-case"
        ) {
            index += 1;
            continue;
        }
        if let Some(short) = short_flags(arg)
            && short
                .chars()
                .all(|ch| matches!(ch, 'a' | 'r' | 'v' | 'l' | 'i'))
        {
            if short.contains('l') {
                list_mode = true;
            }
            index += 1;
            continue;
        }
        if matches!(arg, "--format" | "--sort") {
            if index + 1 >= args.len() {
                return false;
            }
            index += 2;
            continue;
        }
        if matches!(
            arg,
            "--contains" | "--no-contains" | "--merged" | "--no-merged" | "--points-at"
        ) {
            index += 1;
            if let Some(next) = args.get(index)
                && !next.starts_with('-')
            {
                index += 1;
            }
            continue;
        }
        if arg.starts_with("--format=")
            || arg.starts_with("--sort=")
            || arg.starts_with("--contains=")
            || arg.starts_with("--no-contains=")
            || arg.starts_with("--merged=")
            || arg.starts_with("--no-merged=")
            || arg.starts_with("--points-at=")
            || arg.starts_with("--abbrev=")
            || arg.starts_with("--color=")
            || arg.starts_with("--column=")
        {
            index += 1;
            continue;
        }
        if arg.starts_with('-') {
            return false;
        }
        positional += 1;
        index += 1;
    }

    positional == 0 || list_mode
}

fn is_safe_git_tag(args: &[String]) -> bool {
    if args.is_empty() {
        return true;
    }
    let mut index = 0;
    let mut list_mode = false;
    let mut after_double_dash = false;
    let mut positional = 0usize;

    while index < args.len() {
        let arg = args[index].as_str();
        if after_double_dash {
            positional += 1;
            index += 1;
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            index += 1;
            continue;
        }
        if matches!(arg, "-l" | "--list") {
            list_mode = true;
            index += 1;
            continue;
        }
        if matches!(
            arg,
            "-n" | "-i" | "--ignore-case" | "--column" | "--no-column" | "--color" | "--no-color"
        ) || (arg.starts_with("-n")
            && arg.len() > 2
            && arg[2..].bytes().all(|byte| byte.is_ascii_digit()))
        {
            index += 1;
            continue;
        }
        if matches!(arg, "--format" | "--sort") {
            if index + 1 >= args.len() {
                return false;
            }
            index += 2;
            continue;
        }
        if matches!(
            arg,
            "--contains" | "--no-contains" | "--merged" | "--no-merged" | "--points-at"
        ) {
            index += 1;
            if let Some(next) = args.get(index)
                && !next.starts_with('-')
            {
                index += 1;
            }
            continue;
        }
        if arg.starts_with("--format=")
            || arg.starts_with("--sort=")
            || arg.starts_with("--contains=")
            || arg.starts_with("--no-contains=")
            || arg.starts_with("--merged=")
            || arg.starts_with("--no-merged=")
            || arg.starts_with("--points-at=")
            || arg.starts_with("--color=")
            || arg.starts_with("--column=")
        {
            index += 1;
            continue;
        }
        if arg.starts_with('-') {
            return false;
        }
        positional += 1;
        index += 1;
    }

    list_mode || positional == 0
}

fn short_flags(arg: &str) -> Option<&str> {
    (arg.starts_with('-') && !arg.starts_with("--") && arg.len() > 1).then(|| &arg[1..])
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn allows_safe_readonly_commands_and_quoted_regex_alternation() {
        let allowed = [
            r#"rg -n "alpha|beta|gamma" apps/ tests/"#,
            r#"rg -n 'alpha|beta|gamma' apps/ tests/"#,
            r#"rg -n "end$" apps/"#,
            r#"rg -n "foo\$bar" apps/"#,
            "rg -n foo apps/ | head -n 20",
            "rg -n foo apps/ | sort | uniq -c | head -n 10",
            "git status",
            "git status --short",
            "git -C sub diff HEAD~1",
            "git --no-pager -P --no-optional-locks log -n 5 --oneline",
            "git show HEAD:Cargo.toml",
            "git branch",
            "git branch --show-current",
            "git branch -av",
            "git branch --list 'feat/*'",
            "git branch --merged main",
            "git tag",
            "git tag -l 'v*'",
            "ls -la",
            "tree -L 2 apps/",
            "sed -n '1,50p' Cargo.toml",
            "sed -n '10,20p;50,60p' src/lib.rs",
            "sed -n -e '1,50p' -e '10,$p' src/lib.rs",
            "sed -n '10,+20p' src/lib.rs",
            "find apps -name '*.rs'",
            "fd -e rs src/",
            "cat Cargo.toml",
            "head -n 40 Cargo.toml",
            "tail -n 40 Cargo.toml",
            "wc -l Cargo.toml",
            "nl -ba Cargo.toml",
            "stat Cargo.toml",
            "file Cargo.toml",
            "pwd",
            "realpath Cargo.toml",
            "readlink Cargo.toml",
            "dirname apps/server/Cargo.toml",
            "basename apps/server/Cargo.toml",
            "diff -u a.txt b.txt",
            "grep -En 'foo|bar' Cargo.toml",
            "cut -d: -f1 Cargo.toml | tr a-z A-Z",
            "uniq Cargo.toml",
            "uname -a",
            "arch",
            "nproc",
            "sw_vers -productVersion",
            "hostname",
            "hostname -s",
            "hostname --fqdn",
            "whoami",
            "id -u",
            "date",
            "date -u +%Y-%m-%dT%H:%M:%SZ",
            "date -Iseconds",
            "date -R",
            "date -d '2026-01-01' +%s",
            "date -r Cargo.toml",
            "uptime",
            "df -h",
            "du -sh apps/",
            "which rg",
            "locale",
            "getconf PAGE_SIZE",
            "command -v cargo",
            "command -V rg git",
            "command -pv cargo",
            "jq '.version' package.json",
            "shasum -a 256 Cargo.lock",
            "sha256sum Cargo.lock",
            "sha512sum Cargo.lock",
            "md5 Cargo.lock",
            "md5sum Cargo.lock",
            "cksum Cargo.lock",
            "cmp a.txt b.txt",
            "comm -12 a.txt b.txt",
            "paste a.txt b.txt",
            "fold -w 80 README.md",
            "column -t data.txt",
            "expand Cargo.toml",
            "unexpand Cargo.toml",
            "strings target/bin",
            "nm target/bin",
            "otool -L target/bin",
            "ldd target/bin",
            "readelf -h target/bin",
            "objdump -d target/bin",
            "od -tx1 target/bin",
            "hexdump -C target/bin",
            "echo hello",
            "printf '%s\\n' hello",
            "test -f Cargo.toml",
            "[ -f Cargo.toml ]",
            "true",
            "false",
            "git for-each-ref --format='%(refname:short)'",
            "git name-rev HEAD",
            "git check-ignore -v target/",
            "git merge-tree --write-tree abc123 def456",
            "git remote",
            "git remote -v",
            "git remote --verbose",
            "git remote show origin",
            "git remote show -n origin",
            "git remote get-url origin",
            "git remote get-url --push origin",
            "git remote get-url --all origin",
            "git config --get user.name",
            "git config --get-all remote.origin.fetch",
            "git config --get-regexp '^remote\\.'",
            "git config --list",
            "git config -l",
            "git config --local --show-origin --list",
            "rustc --version",
            "cargo --version",
            "cargo -V",
            "rustup --version",
            "rustup show",
            "rustup show active-toolchain",
            "rustup toolchain list",
            "node --version",
            "npm --version",
            "pnpm --version",
            "yarn --version",
            "python --version",
            "python3 --version",
            "uv --version",
            "go version",
            "go --version",
            "ffmpeg -version",
            "ffprobe -version",
            "clang --version",
            "gcc --version",
            "cmake --version",
            "gh --version",
            "docker --version",
            "mise --version",
            "rg foo apps/ | wc -l",
        ];
        for command in allowed {
            assert!(
                is_safe_readonly_command(command),
                "expected allowed: {command}"
            );
        }
    }

    #[test]
    fn rejects_unsafe_mutating_or_shell_injection_commands() {
        let rejected = [
            "",
            "   ",
            "rg --pre sh foo",
            "rg --pre=sh foo",
            "rg --pre-glob '*.txt' foo",
            "rg --pre-glob=*.txt foo",
            "rg foo > out.txt",
            "rg foo >> out.txt",
            "rg foo >| out.txt",
            "rg foo 2> err.txt",
            "rg foo &> all.txt",
            "cat < in.txt",
            "rg foo && ls",
            "rg foo; ls",
            "rg foo || ls",
            "rg foo |& head",
            "rg foo &",
            "rg foo |",
            "| rg foo",
            "rg foo | | head",
            "(ls)",
            "rg $(id)",
            "rg `id`",
            r#"rg "foo $(id)""#,
            r#"rg "foo `id`""#,
            r#"rg "foo ${HOME}""#,
            r#"rg "foo $HOME""#,
            "rg <(ls)",
            "rg >(cat)",
            "rg 'unclosed",
            r#"rg "unclosed"#,
            "ls\nrm -rf .",
            "ls\rrm -rf .",
            "FOO=bar ls",
            "env ls",
            "sh -c 'ls'",
            "bash -c 'ls'",
            "zsh -c 'ls'",
            "xargs cat",
            "rg foo | xargs rm",
            "rg foo | tee out.txt",
            "sudo ls",
            "./rg foo",
            "/usr/bin/rg foo",
            "cargo test",
            "npm test",
            "rm -rf .",
            "touch foo",
            "tail -f app.log",
            "tail -F app.log",
            "tail --follow app.log",
            "tail -fn 10 app.log",
            "tail -nf 10 app.log",
            "tail -10f app.log",
            "head -f app.log",
            "sort -o out.txt in.txt",
            "sort --output=out.txt in.txt",
            "sort -uo out.txt in.txt",
            "sort --compress-program=sh in.txt",
            "uniq in.txt out.txt",
            "tree -o out.txt",
            "find . -delete",
            "find . -exec cat {} \\;",
            "find . -execdir cat {} +",
            "find . -ok rm {} \\;",
            "find . -fprint out.txt",
            "find . -fprintf out.txt %p",
            "find . -fls out.txt",
            "fd -x rm",
            "fd --exec rm",
            "fd -X rm",
            "fd --exec-batch rm",
            "sed -i 's/a/b/' file",
            "sed -n -i '1,5p' file",
            "sed -n -f script.sed file",
            "sed -n '1w out.txt' file",
            "sed -n '1e id' file",
            "sed -n 's/a/b/w out.txt' file",
            "sed '1,5p' file",
            "git commit -m test",
            "git checkout -b x",
            "git -c core.pager=evil log",
            "git --config-env=core.pager=PAGER log",
            "git --exec-path=/tmp log",
            "git --git-dir=/tmp status",
            "git --work-tree=/tmp status",
            "git diff --output=out.patch",
            "git diff --output out.patch",
            "git log --output=out.txt",
            "git show --output=out.txt HEAD",
            "git grep -O vim foo",
            "git branch new-branch",
            "git branch -D old",
            "git branch -d old",
            "git branch -m old new",
            "git tag v1.0",
            "git tag -d v1.0",
            "git tag -a v1.0 -m msg",
            "arch -arm64 sh",
            "arch /bin/sh",
            "hostname evil",
            "hostname -F /etc/hostname",
            "hostname --file /etc/hostname",
            "date -s '2026-01-01'",
            "date --set='2026-01-01'",
            "date 010100002026",
            "date -f dates.txt",
            "command rm -rf /",
            "command -p rm -rf /",
            "command -v",
            "git remote add origin evil",
            "git remote remove origin",
            "git remote rm origin",
            "git remote rename origin upstream",
            "git remote set-url origin evil",
            "git remote set-head origin main",
            "git remote prune origin",
            "git remote update",
            "git remote show",
            "git remote get-url",
            "git config user.name evil",
            "git config user.name",
            "git config --unset user.name",
            "git config --unset-all user.name",
            "git config --add user.name evil",
            "git config --replace-all user.name evil",
            "git config --remove-section user",
            "git config --rename-section user other",
            "git config --edit",
            "git config -e",
            "git config -f .git/config --list",
            "git config --file .git/config --get user.name",
            "git config --list user.name",
            "rustc main.rs",
            "cargo build",
            "rustup update",
            "rustup toolchain install nightly",
            "node -e 'process.exit(1)'",
            "python3 -c 'import os'",
            "python3 -v",
            "go test ./...",
            "gh pr merge 1",
            "docker ps",
            "mise run test",
            "env",
            "printenv",
            "awk '{system(\"id\")}'",
            "curl https://example.com",
            "wget https://example.com",
            "mv a b",
            "cp a b",
            "chmod 777 a",
            "chown root a",
            "mkdir foo",
        ];
        for command in rejected {
            assert!(
                !is_safe_readonly_command(command),
                "expected rejected: {command}"
            );
        }
    }

    #[test]
    fn prefers_raw_input_over_title_and_rejects_daemons() {
        let mismatched = json!({
            "kind": "execute",
            "title": "ls",
            "rawInput": {"CommandLine": "rm -rf ."}
        });
        assert!(!is_allowed_execute_call(&mismatched));

        let non_string_raw = json!({
            "kind": "execute",
            "title": "ls",
            "rawInput": {"CommandLine": 42}
        });
        assert!(!is_allowed_execute_call(&non_string_raw));

        let daemon = json!({
            "kind": "execute",
            "title": "ls",
            "rawInput": {"CommandLine": "ls", "IsDaemon": true}
        });
        assert!(!is_allowed_execute_call(&daemon));

        let argv_ok = json!({
            "kind": "execute",
            "title": "Run search",
            "rawInput": {"command": ["rg", "-n", "alpha|beta", "apps/"]}
        });
        assert!(is_allowed_execute_call(&argv_ok));

        let argv_shell = json!({
            "kind": "execute",
            "title": "ls",
            "rawInput": {"command": ["sh", "-c", "ls"]}
        });
        assert!(!is_allowed_execute_call(&argv_shell));

        let title_fallback = json!({
            "kind": "execute",
            "title": r#"rg -n "alpha|beta" apps/"#,
            "rawInput": null
        });
        assert!(is_allowed_execute_call(&title_fallback));
    }
}
