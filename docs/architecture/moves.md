# Moves

For contributors who change Moves, this page explains what a move stores, how a
run starts work, which system owns each fact, and where each part of the
feature lives. Sources:
[domain and tests](../../apps/server/src/moves/mod.rs),
[automatic archive](../../apps/server/src/moves/archive.rs),
[terminal runners](../../apps/server/src/moves/shell.rs),
[input rendering](../../apps/server/src/moves/prompt.rs),
[request contracts](../../apps/server/src/http/contracts/typed/moves.rs),
[HTTP routes](../../apps/server/src/http/routes/moves.rs),
[route tests](../../apps/server/tests/routes/moves.rs), and the
[Moves page](../../apps/web/features/moves/moves.tsx).
Terminal runs use the host terminal registry; see
[host terminals](host-terminals.md).

## What a move is

A move is a saved, project-scoped prompt, script, or task that a person starts
from the Moves page. Placeholders in its text declare inputs. Each start records a
run. There is no scheduling: a person starts every run.

| Field | Meaning |
| --- | --- |
| `name` | Unique in its project, archived Moves included. |
| `prompt` | The text: a prompt, a script, pull request instructions, or a task description. Up to 20,000 characters. |
| `runner` | What a run does. See [runners](#runners). |
| `profile_id` | The agent profile for a `prompt` or `pull_request_tasks` move. Empty means the project's default Worker. A `script` move always has none. |
| `confirm` | When true, the start asks for a confirmation ("ask before start"). A `task` move always has false. |
| `workflow`, `delivery_target`, `run_project_tests`, `visual_evidence` | The settings of the task that a `task` move starts. Save requires a workflow other than `refine_pull_request` and a delivery target (422). Other runners store the defaults: `standard`, `pull_request_ready`, tests on, proof off. |
| `archived_at` | When a person, an agent, or the automatic archive archived the move. Null when it is not archived. See [Archive](#archive). |

## Runners

| Runner | What a run does |
| --- | --- |
| `prompt` | Opens a Worker agent, interactive, in a host terminal. The agent receives the rendered prompt and keeps its normal permission prompts. A login shell stays open after the agent exits. |
| `script` | Runs the rendered text as a script in a login shell (`$SHELL -l -c`), in a host terminal, and records its exit. The terminal ends when the script ends. |
| `pull_request_tasks` | Creates one queued Pull request repair task for each open pull request that is not excluded and has no open task, through `creation::create_browser`. The rendered prompt is the description of each task. |
| `task` | Creates one task through `creation::create_browser` and starts it at once. The title is the move name, the description is the rendered text when it is not empty, and the task uses the saved workflow, delivery target, tests, and proof. |

`prompt` and `script` are terminal runners. Their terminal starts in a new
worktree at `<worktree root>/move-<run id>`, detached at
`origin/<base branch>`. Suplex fetches the base branch first; a failed fetch
keeps the last fetched base, and the agent or script can fetch again. The
prompt gets a short preamble that names the worktree and tells the agent to
publish with `git push HEAD:<base branch>`.

The agent and the script run in a non-interactive login shell, so the login
profile applies but `.bashrc` and `.zshrc` do not. Many tool installers add
their directory to PATH only in such an rc file. Before the agent or script,
the command line appends each well-known per-user tool directory (for example
`~/.local/bin`, `~/.cargo/bin`, `~/.fly/bin`, and the mise shims; the list is
`USER_TOOL_DIRECTORIES` in `shell.rs`) that exists and is not on PATH yet. It
sources no rc file, so no alias or shell function reaches the run.

The `pull_request_tasks` runner reads open pull requests from GitHub when the
run starts, through the same discovery as the task source picker. Pull requests
that open after the start dialog loads are included unless you exclude them.
Exclusions are pull request numbers. They never enter the prompt.

## Agent selection

`profile_id` selects the agent; `crate::tasks::commands::selected_profile`
resolves it against the project's provider policy.

- **Default.** With no `profile_id`, the run uses the project's
  `worker_profile_id`. When that profile is not allowed, `selected_profile`
  falls back to the first allowed Worker profile.
- **`prompt`.** Any Worker profile that the project allows. The run opens
  the agent's interactive command line (`shell::command`) with the profile's
  model and, where the command line takes one, its reasoning level. The
  OpenCode interface and Devin take no reasoning level. A local endpoint
  model works as described below. After the agent exits, the login shell
  starts without the endpoint variables.
- **`pull_request_tasks`.** The profile becomes `workerProfileId` on each
  created task. Any Worker profile that the project allows is valid.
- **`script`.** No agent. Save clears `profile_id`.
- **`task`.** The task uses the project's Coordinator and Worker, and the
  workflow's default Advisors. Save clears `profile_id`.

The editor lists Worker profiles that the project allows. "The default
agent" shows the avatar of the project's default Worker.

## Recommendations

`POST /api/projects/{project_id}/move-recommendations`
([`recommend.rs`](../../apps/server/src/moves/recommend.rs)) asks the project's
default Worker to read the repository once and propose moves. It saves
nothing. The person imports the moves they want through the normal create
route.

- **Agent run.** One headless call in the project's repository clone, with the
  person's login and the reduced user environment from
  [host terminals](host-terminals.md). Claude Code runs with `-p`,
  `--output-format json`, `--tools Read,Glob,Grep`, and `--strict-mcp-config`,
  so it cannot run commands, change files, use the web, start subagents, or
  load MCP servers. Codex runs `exec` with `sandbox_mode="read-only"` and
  `approval_policy="never"`. OpenCode runs `run` with an
  `OPENCODE_PERMISSION` that denies every tool except read, glob, grep, and
  list. Devin runs `--print` with `--permission-mode auto`, which rejects
  every tool that is not read-only. Pi and OMP run `-p` with `--tools` set to
  their read-only tools. OMP still offers `write`, but it reaches only its
  `xd://` devices. Antigravity runs `-p` with `--mode plan`, which plans
  without changing files.
- **Local endpoints.** A prompt move or a recommendation registers the
  [local endpoint](../../apps/server/src/profiles/local_endpoints.rs) of an
  OpenCode, Pi, or OMP model as a task run does
  ([`agent.rs`](../../apps/server/src/moves/agent.rs)). OpenCode receives the
  provider in `OPENCODE_CONFIG_CONTENT`. Pi and OMP load the endpoint
  extension with `-e` from a private directory under
  `runtime/move-endpoints`, and receive the API key in
  `SUPLEX_ENDPOINT_API_KEY`. The key is only in the agent's environment,
  never in an argument or a file. The directory is removed when the move
  terminal ends or the recommendation finishes. A deleted or changed endpoint
  stops the start with a 422.
- **Prompt.** It lists dozens of places where projects define commands
  (package manifests, task runners, build files, CI, deploy configs, scripts,
  and docs). It explains the runners and the placeholder syntax, and asks for
  5 to 15 moves as one JSON object. It tells the agent to use only commands it
  found.
- **Parsing.** `extract` reads the result event, alone or last in an array of
  events, then the reply text, and takes the first JSON object with a `moves`
  list. `admitted` keeps only `script` and `prompt` moves with a name and text,
  drops names that repeat or that the project uses already, and keeps at most
  20.
- **Limits.** The call has a 5-minute limit (504). A reply without moves
  returns 502 with the last line of the agent's error output. A cancelled
  request ends the agent, because the child process dies with the request.

In the browser, [`recommend-moves.tsx`](../../apps/web/features/moves/recommend-moves.tsx)
shows a spinner and rotating shimmer phrases while the agent reads, then a
card for each move, all selected, with "Select none" and "Import N moves".
Import creates the selected moves one at a time and reports any that fail. The
result is cached for each project during the session (query key
`["move-recommendations", project]`), and "Read again" runs the agent again.
Recommendations whose names the project already uses stay hidden, so an import
never starts another read. With no moves, the Moves page starts reading at
once, under the empty state. With moves, "Recommend moves" in the header opens
the same panel in a dialog.

## Inputs

Placeholders in the text declare inputs. `{{name}}` is text, and
`{{name: a | b | c}}` is a choice whose first option is the default. A name
used more than once is one input. Invalid placeholders stay as literal text.
The browser preview in `move-inputs.ts` mirrors the Rust parser. The server
parser is the authority.

`prompt::resolve` rejects unknown inputs, a choice value outside its options,
text over 2,000 characters, and NUL characters. `prompt::render` inserts a
choice as written and inserts text as a JSON string literal. Text input stays
delimited data in the prompt. In a script, that literal is a double-quoted shell
string, so the shell still expands `$` in it.

## Starting a run

`moves::start` runs these steps:

1. Read the move and its project, and check access.
2. Return the recorded run when the idempotency key already has one.
3. Resolve and render the inputs.
4. Reserve the run row. An archived move answers 409 `move_archived` here and
   starts nothing.
5. For a terminal runner: resolve the agent (prompt only), build the command,
   create the worktree, and open the host terminal `move-run:<run id>`. The
   terminal opens inside a database write that reads `archived_at` again, so
   a move archived during the start answers 409 and opens no terminal. For
   `pull_request_tasks`: discover pull requests and create the tasks. For
   `task`: create one task with the idempotency key
   `move:<move id>:<run key>:task` and `startImmediately`, and record one
   outcome, created with the task ID or failed with the reason.
6. Record the outcomes in the run row and return it.

The browser decides how a start begins (`asksForInputs` in
`start-move-dialog.tsx`):

- A move with inputs, or a `pull_request_tasks` move, opens the start form.
  The form asks for a confirmation after it when `confirm` is true.
- Any other move with `confirm` shows only the confirmation.
- Any other move without `confirm` starts at once. The page ignores a second
  click while that start is in progress.

After a terminal run starts, the page opens the run's terminal. After a `task`
run starts, the page opens the created task.

## Run lifecycle

A run row stores the rendered prompt, the resolved inputs, the exclusions, and
one outcome for each task or pull request: created, excluded, has a task, or
failed with a reason. It does not store task status. The page reads each
task's current status, so an archived, cancelled, or merged task shows its
real state. A start with a used idempotency key returns the recorded run. Task
idempotency keys include the run key, so a retry creates only missing tasks.

A terminal run has these states:

| State | Authority | Notes |
| --- | --- | --- |
| Live | The host terminal registry | `live` in a response is read from `HostTerminals::contains` at read time by `moves::observed`. It is never stored. |
| Ended | The host terminal registry | The terminal is gone: the script ended, you chose Stop, the shell exited, or Suplex stopped. |
| Archived | Suplex (`archived_at`) | Hidden from the run history, the moves list `lastRun`, Activity, and the Board. Still readable by ID. |

### Run result

Every run response has `status` (`MoveRunStatus`), `exitCode`, `endedAt`, and
`error`. `run_response` derives them from the row as if the terminal were
closed, and `observed` makes a terminal run without a recorded result
`running` while the registry has its terminal. Every browser and agent read
goes through `observed`, so an empty registry after a restart reads `unknown`,
never `running`.

| Runner | Result |
| --- | --- |
| `prompt`, `script` | `running` until the command ends. Exit code 0 is `succeeded`; another code or a signal is `failed`. `stopped` when Suplex closed the terminal first. `unknown` with no recorded result and no open terminal, such as an older run or one a restart cut off. |
| `task`, `pull_request_tasks` | `started`, or `failed` when an outcome failed. No exit code or `endedAt`. No task status is read or copied. |

**Command exit.** A script is the whole `$SHELL -l -c` command
(`shell::script`), so the terminal process ends with the script: with the
status of its last command, or the code of its own `exit N`. `with_exit`
records that exit: `stopped` when Suplex closed the terminal first, `failed`
for a signal, else the exit code. A prompt run's command line writes the
agent's exit status to a private file, `runtime/move-results/<run>.exit` next
to the database (`moves::result_file`), before the login shell after it starts
(`shell::command`). The host terminal looks for that file every 200 ms and
once more when the process ends (`Spec::with_command_exit`), with or without a
viewer, and removes it. The login shell after the agent keeps the directory
and variables the agent left. `record_end` stores `ended_at`, `exit_code`, and
`result` once; a later end keeps the first result. Both record the result
before the terminal leaves the registry, so `live` is `false` only after it.
Stop and archive answer after the result is recorded
(`HostTerminals::close_and_wait`).

**Error.** `error` is not stored. `run_error` derives it at read time from the
result and the exit code: a failed command names its exit code (or the
signal), a stopped run says that Suplex closed the terminal first, an
`unknown` run says that no result was recorded, and a failed task run counts
its failed outcomes and gives the first reason. A `running`, `succeeded`, or
`started` run has none. A single-run read (`GET /api/agent/move-runs/{id}`,
`moves::agent_run`) adds the last complete output line from the saved plain
text (`with_last_line`); lists, `lastRun`, the start response, and the browser
routes state the exit code alone.

### Output

`terminals::plain::PlainLog` keeps a plain-text log of a move terminal next to
the emulator. It removes control sequences and applies carriage returns,
backspaces, tabs, and line erases to the current line. It skips the alternate
screen and ignores other cursor movement. It keeps the last 2,000 lines, each
cut at 4,000 characters, numbered from the start of the output.

- **Agents.** `GET /api/agent/move-runs/{id}/transcript` (`moves::agent_output`)
  needs the Move grant to see the run and the transcript grant
  (`transcripts_granted_at`, read for each request) to read output; without it
  the response is 403 `transcripts_grant_required`. It returns a page of lines
  from `cursor` with `nextCursor`, `hasMore`, `droppedLines`, `partialLine`,
  `live`, `status`, and `source`. Pages have up to `limit` lines (default 200,
  at most 1,000) and about 60,000 bytes. While the terminal is in the registry,
  also while it closes, the page comes from the live log
  (`HostTerminals::plain_page`); after that from the `plain` key of
  `transcript_json`, saved when the command ends and again when the terminal
  ends. The saved log keeps its line numbers, so a cursor taken while the run
  was live continues in the saved text. A transcript saved without the key
  reads its replay through `plain::from_replay`, numbered from 0. A `task` or
  `pull_request_tasks` run, or a terminal run with no saved output, returns 404.
- **Browser.** Unchanged: the run view shows the live terminal or the saved
  replay.

- **Stop** (`DELETE /api/move-runs/{id}/terminal`) closes the terminal.
- **Archive** (`POST /api/move-runs/{id}/archive`) sets `archived_at` once and
  closes the terminal if it is live. A repeated archive succeeds.
- **Transcript.** When the command ends, and again when the terminal process
  ends for any reason, the host gives the screen and scrollback (up to 2,000
  lines) to the run. Suplex stores it in `transcript_json` as
  `{cols, rows, output, plain}`, where `plain` is the plain-text log
  `{first, lines, partial}`. The browser reads only `cols`, `rows`, and
  `output`. `HostTerminals::close` keeps the closing terminal
  in the registry, not live, until its exit is saved, so its output stays
  readable in between.
  `GET /api/move-runs/{id}/transcript` returns it, or 404 when there is none.
  An ended run shows it read-only in `run-transcript.tsx`. The page retries
  for a short time after Stop, because the save happens after the process
  exits.
- **Worktree.** The worktree stays after the run, archived or not, so you can
  inspect it. Nothing removes it yet.

Deleting a move deletes its runs (the foreign key cascades).

## Archive

Archive hides a move from the lists. It is not a delete: the move keeps its
name, its runs, their transcripts, and their worktrees. Archive closes no
terminal and runs no task worktree or session cleanup. Run archive
(`archive_run`) is a separate action and does not change.

**Manual.** `POST /api/moves/{move_id}/archive` and `/unarchive` (and the Agent
API and MCP equivalents) need the access of edit and delete (`editable`, or
the agent's Move grant and project grant). Both return the move and are
idempotent: archiving an archived move keeps its `archived_at`, and
unarchiving a move that is not archived changes nothing. Unarchive clears
`archived_at` and sets `updated_at`, so the automatic archive counts its days
again from then.

**Live runs.** Archive answers 409 `move_run_live` while any run of the move
has a terminal in the host terminal registry (`moves::has_live_run`). The
registry is read at decision time, inside the write that sets `archived_at`;
nothing about liveness is stored. A start reads `archived_at` and opens its
terminal inside one write, and every write takes the SQLite write lock first,
so either the archive sees the new run live or the start sees the move
archived. A move is never archived with a live run.

**Start.** Starting an archived move answers 409 `move_archived`. A retry with
a key that already has a run returns that run.

**Lists.** The browser list, the sync feed (`list_company(…, false)`), and the
agent list leave out archived moves, so the Moves tabs All, Live, and Ended,
the Board, and Activity show none. `?archived=true` lists only archived moves,
the same rule as the task list (`ArchivedQuery`: `true` or `false`, default
`false`). A read by ID returns an archived move.

**Name.** The unique `(project_id, name)` index covers archived moves. Create
or rename to the name of an archived move answers 409 "An archived move in
this project has this name. Select a different name", so unarchive never
makes a duplicate.

**Automatic.** [`archive.rs`](../../apps/server/src/moves/archive.rs) runs a
pass when the host starts and then every hour (`PERIOD` of the task automatic
archive), from the task host. It reads the same environment setting,
`auto_archive_after_days` (0 is off), and the same `cutoff` as the task
automatic archive, which it does not change. A move is eligible when:

- `archived_at IS NULL`,
- it has at least one run (a move that never ran is not finished and stays),
- no run of it is live in the host terminal registry, and
- its last activity is earlier than the cutoff (the cutoff itself is not
  eligible).

Last activity is, for the move `m`:

```sql
MAX(m.updated_at, (SELECT MAX(MAX(r.started_at, COALESCE(r.ended_at, r.started_at))) FROM suplex_move_runs r WHERE r.move_id = m.id))
```

Every run counts, archived or not. A run that ended with `succeeded`,
`failed`, or `stopped`, a run with no result (`unknown`), and a `task` or
`pull_request_tasks` run (never live) all count as ended once their terminal
is gone. One query selects up to 200 candidates, oldest first. For each, one
write reads the host terminals and then sets `archived_at` only where the
stored conditions still hold, so a move that a person edits, starts, archives,
or runs after the selection stays for a later pass. A pass archives at most
100 moves and logs each one. Moves have no audit events.

## HTTP routes

| Route | Purpose |
| --- | --- |
| `GET`, `POST /api/companies/{company_id}/moves` | List the unarchived moves with each one's latest unarchived run, or with `?archived=true` only the archived moves. Or create a move. |
| `GET`, `PATCH`, `DELETE /api/moves/{move_id}` | Read (archived or not), edit, or delete a move. |
| `POST /api/moves/{move_id}/archive`, `/unarchive` | Archive or unarchive a move. See [Archive](#archive). |
| `GET`, `POST /api/moves/{move_id}/runs` | Read up to 50 unarchived runs, newest first, or start a run. |
| `POST /api/projects/{project_id}/move-recommendations` | Ask the default Worker to propose moves. Saves nothing. |
| `GET /api/move-runs/{run_id}` | Read one run, archived or not. |
| `POST /api/move-runs/{run_id}/archive` | Archive a run. |
| `GET /api/move-runs/{run_id}/transcript` | Read a saved terminal. |
| `GET`, `DELETE /api/move-runs/{run_id}/terminal` | WebSocket view of a live run's terminal, or Stop. |
| `GET /moves`, `/moves/{move_id}`, `/moves/{move_id}/runs/{run_id}` | Browser pages. |

Every route checks the session and the CSRF rule, then project access through
the move. Browser types come from `apps/web/contracts/generated`
(`MoveResponse`, `MoveRunResponse`, `MoveRunsResponse`, `MovesResponse`,
`MoveRunTranscript`, `MoveRunner`, `MoveRunStatus`, and for the Agent API
`MoveRunOutput` and `MoveRunOutputSource`). Fetches live in
[`move-api.ts`](../../apps/web/features/moves/lib/move-api.ts).

## Storage

| Table | Columns | Migrations |
| --- | --- | --- |
| `suplex_moves` | `id`, `company_id`, `project_id`, `name`, `prompt`, `runner` (`prompt`, `script`, `pull_request_tasks`, `task`), `profile_id` (null on profile delete), `confirm`, `workflow`, `delivery_target`, `run_project_tests`, `visual_evidence`, `created_by_user_id`, timestamps, `archived_at` (nullable). Unique `(project_id, name)` over all rows, archived or not. | `20261001003021651_add_moves`, `20261001014053320_run_moves_in_a_shell`, `20261001030651655_move_run_types_and_providers`, `20261005000102976_task_moves`, `20261130221958481_archive_moves` |
| `suplex_move_runs` | `id`, `move_id`, `company_id`, `project_id`, `move_name`, `runner`, `prompt`, `inputs_json`, `excluded_pull_requests_json`, `outcomes_json`, `started_by_user_id`, `started_at`, `idempotency_key`, `archived_at`, `transcript_json`, `ended_at`, `exit_code`, `result` (`succeeded`, `failed`, `stopped`). Unique `(move_id, idempotency_key)`. | `20261001003021651_add_moves`, `20261001021153679_archive_move_runs`, `20261001021832268_save_move_run_transcripts`, `20261128160410478_record_move_run_results` |

`20261001030651655` rebuilds `suplex_moves` to change its runner CHECK. It
renames the `shell` runner to `prompt` in moves and in run history. Migrations
run with foreign keys off, so the rebuild keeps run history.
`20261005000102976` rebuilds it again the same way to allow the `task` runner
and add the task settings columns.

## Browser surfaces

| Surface | Source | Behavior |
| --- | --- | --- |
| Moves list | `moves.tsx`, `MoveRow` | Tabs All, Live, Ended, and Archived, kept in the URL (`archived=1`, `view`, `project`, `q`) as the task list keeps its filters; the ⌘K filter; the project filter; columns Move, Project, Runs, Status, and Last run; Start; a row menu with Edit, Archive, and Delete. An archived row has no Start, and its menu offers Unarchive. "Recommend moves" in the header, or the empty state, shows [recommendations](#recommendations). |
| Move page | `moves.tsx`, `RunHistory` | Run history. Live rows offer Stop, ended rows offer Archive, every row offers Start again. A row opens its terminal or task. Empty history offers Run now. An archived move shows an Archived badge and Unarchive in the header, and offers no Start, Start again, or Run now. The page reads an archived move from the archived list. |
| Run view | `move-run.tsx` | The terminal inside the app frame, with a bar for project, inputs, status, starter, Stop, Start again, full screen, and Close. Full screen shows the Suplex logo. |
| Editor | `move-dialog.tsx` | The New Task layout. A plain field for a prompt, a terminal-styled `ScriptEditor` for a script, and the option bar "Run … with … and …". For a task, the bar is "Run as a task using … with … then …" and reuses the New Task dialog's workflow icons and its tests, proof, and delivery controls (`task-settings-options.tsx`). Changing the runner resets the fields that no longer apply. A "Placeholders" link (`placeholders-help.tsx`) opens on hover or click, explains the input syntax, and lists the inputs in the draft. `DeleteMoveDialog` is shared with the row menu. |
| Start | `start-move-dialog.tsx` | Inputs, pull request exclusions, and the confirmation. |
| Command menu | `shell/navigation.tsx`, `shell/command-menu-actions.ts` | On a move page or its run view, the menu has Archive move, or Unarchive move for an archived move. A view adds entries with `useCommandMenuActions` while it is mounted. |
| Activity | `features/tasks/recent-tasks.tsx` | Each move's latest terminal run, sorted by time with tasks. A Live badge offers Stop on hover; an Ended badge offers Archive. |
| Board | `features/tasks/tasks.tsx` | Terminal runs are cards in Delivered, newest first with tasks. The "Tasks and moves" filter (`?show=`) selects tasks, moves, or both. |

Activity and the Board read moves through `useShellRuns` in
[`move-runs.ts`](../../apps/web/features/moves/lib/move-runs.ts), one
query keyed `["moves", user, company]`. The [sync feed](sync.md) pushes every
unarchived move into it while its socket is open; otherwise it polls. The
archived moves are a separate query, `["moves", user, company, "archived"]`
(`useArchivedMoves`), that the feed does not push. It reads again when a move
leaves or enters the pushed list, and after an archive or unarchive. `useRunActions` performs Stop
and Archive and refreshes that query. `runsInTerminal` is the one place that
decides whether a runner has a terminal.

The Moves and Tasks lists share `ListToolbar`, `ViewTabs`, `FilterInput`,
`DataList`, and `DataListRow` from
[`data-list.tsx`](../../apps/web/components/app/data-list.tsx), and
`ProjectSelect` from
[`project-select.tsx`](../../apps/web/components/app/project-select.tsx).

## Ownership and safety

A terminal run executes in an interactive terminal that you watch, so the
Worker Git and GitHub guard does not apply. The agent asks before it runs
commands, as it does in your own terminal. A script runs with your host user's
permissions, as in your own shell.

| Fact | Authority |
| --- | --- |
| The move, its runner, agent, and confirmation | Suplex |
| Whether a move is archived | Suplex (`archived_at`) |
| Whether a run is live, and whether a terminal run is `running` | The host terminal registry |
| Whether archive must wait for a live run, and automatic archive eligibility | The host terminal registry, read in the write that sets `archived_at`, and the stored move and runs |
| A command's exit code and end | The command's own exit status file, read by the terminal owner |
| Task status for `pull_request_tasks` and `task` outcomes | The task, read at display time |
| Worktree contents and commits | Git |
| Open pull requests | GitHub, read when the run starts |

## Development note

The development data directory `.suplex` is inside the checkout. Vite does not
watch it: the Vite root is `apps/web`, and `apps/web/vite.config.ts` also ignores
`.suplex`. Otherwise a new run worktree adds files that Vite watches, Vite
reloads the page, and the reload cancels the start request.

## Known limits

- A start request that the client cancels while it runs can leave a worktree
  without a run row, because the handler stops at the cancel point.
- A command runs as your user and could write its own exit status file.
- A hard stop of Suplex (no shutdown) while a command runs saves no output
  for it, and the run reads `unknown`.
- Run worktrees accumulate. Run archive and move archive do not remove them.
- A Suplex restart ends every live terminal run.

See [unresolved work](unknowns.md).
