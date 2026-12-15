# Native provider runtimes

For maintainers adding or diagnosing an agent provider, this page explains native execution and its display limits.

[TaskHarness](../../apps/server/src/runtimes/task_harness.rs) supplies session setup,
dispatch, observation, recovery, and stop behavior. Its read-only session reader
provides history, execution detail, and usage. The
[registry](../../apps/server/src/runtimes/task_harness_registry.rs) selects by profile
provider. The host consumes a common prompt observation, including admission,
result state, running processes, unsettled tools, and whether retry is safe.
The Live history reader includes native reasoning for Claude Code, Codex CLI,
OpenCode, Pi, OMP, and Antigravity when their transcripts contain visible reasoning text.

| Provider | Execution and session data | Display implementation |
| --- | --- | --- |
| OpenCode | A managed native server receives prompts through its API; the runtime reads native session history. A Suplex reservation is paired with the native session ID. | Native attach identity matching exists. See the attachment limitation after this table. |
| Claude Code | Headless turns use the reserved native session ID and resume the provider transcript. | A Suplex viewer follows headless turn logs; it does not start an interactive Claude session. |
| Codex CLI | Headless turns record native JSON events. A Suplex routing ID maps to the native thread ID used for resume. | A Suplex viewer renders turn events and stderr. |
| Devin CLI | Headless turns record output and export data used to discover the resumable native session identity. | A Suplex output viewer exists; it does not take interactive ownership of the native session. See the attachment limitation after this table. |
| Pi | Headless turns record native JSON events. The Suplex session ID is also the Pi session ID, and Pi keeps its session file in the Suplex runtime directory, so later turns resume it. History reads that session file. Coordinator and Advisor bridges load from a per-turn extension file. See [ADR 14](../adr/0014-pi-cli-provider.md). | A Suplex viewer renders turn events and stderr. |
| OMP | The Pi runtime runs omp with its own [descriptor](../../apps/server/src/runtimes/pi/cli.rs). omp makes its own session ID, so the first turn creates the session in the Suplex runtime directory and later turns resume that file. Coordinator and Advisor bridges load from a per-turn `.mcp.json` directory; the reader shows omp's `xd://` device calls as the MCP tools they call. See [ADR 15](../adr/0015-omp-cli-provider.md). | The Pi viewer renders turn events and stderr. |
| Antigravity | Each turn runs `suplex antigravity-turn`, an ACP client for `agy acp`. It logs the agent's `session/update` stream, answers permission requests by role, and passes Coordinator, Advisor, and project MCP servers in `session/new`. The Suplex `antigravity-` id routes the session; the native ACP session id comes from the latest turn log, and later turns resume it with `session/resume`. History reads the turn logs. Requires `agy` 1.5 or later; Antigravity cannot rewind. Experimental: off by default and enabled in Settings → Experiments (stored in `suplex_experiments` and read through [`experiments::is_enabled`](../../apps/server/src/platform/experiments.rs), with `SUPLEX_ANTIGRAVITY=1` as a host override). While it is off, the provider catalog and System health omit it, profile and sign-in commands refuse it, and dispatch fails before any record or process; the registry still routes its sessions, so history stays readable. See [ADR 16](../adr/0016-antigravity-acp-provider.md). | A Suplex viewer renders turn logs and stderr. |

Claude, Codex, Pi, OMP, and Antigravity dispatch call the shared display attachment path.
OpenCode has attach matching and Devin has a viewer, but the inspected runtime
paths do not call that attachment path. Do not infer automatic pane attachment
for every provider from the presence of its module. This is a source
limitation to investigate when working on those providers, not a new launch gate.

The runtime does not require a model warm-up turn merely to open a log
viewer. Devin can read an old warm-up export when recovering session identity;
that compatibility read is not a current warm-up workflow.

Provider code lives under [runtimes](../../apps/server/src/runtimes/). Shared headless
execution records process identity and per-turn files; recovery uses the native
result and process observations rather than treating a wrapper exit alone as
proof that every tool finished.

Headless processes need the host's executable path and tool configuration.
[Claude dispatch](../../apps/server/src/runtimes/claude_code/task_runtime.rs) starts with
the inherited environment, applies the Worker Git guard where needed, then
adds task and project settings. A dedicated Claude login keeps general host
settings such as `PATH` and `HOME` but removes inherited Claude credentials
and routing settings before selecting its own configuration directory. A
dedicated Codex login similarly removes inherited OpenAI and Codex routing
variables before setting `CODEX_HOME`. The Herdr display Shell is a different
process: a command succeeding there does not establish that the headless agent
has the same authentication.

## Quota observation and multi-account cascading

[Provider usage](../../apps/server/src/profiles/provider_usage.rs) reads live
subscription quota windows (such as 5-hour and weekly limits) for Claude Code
and Codex CLI using existing CLI credentials strictly read-only. Suplex never
refreshes OAuth tokens and caches per-account reads for at least 5 minutes to
avoid upstream throttling. Claude Code turns also feed streamed
`rate_limit_event` updates into the host cache with no extra HTTP requests.
Quota observations are display data and scheduling hints; unknown or stale
observations never block commands or execution.

Agent profiles on multi-account providers (`claude-code`, `codex`) default to
`ProviderAccountMode::Cascade` (`All accounts`) and can also be pinned to a
single account (`Single`). [Cascade](../../apps/server/src/coordination/cascade.rs)
filters eligible accounts by the project's provider policy in stack order
(System login, then named instances by `sort_order`). A cascading profile is
allowed wherever the policy allows at least one of these accounts, so task
creation, editing, agent selection, and the web pickers accept it in a project
that allows only named logins. Account selection is task-sticky: when a session
first launches, Suplex selects the first account that is not auth-failed,
cooled down, or freshly observed at quota exhaustion, writes it to the session
snapshot with `accountBound`, and binds later sessions on that task and
provider to the same account so one task never spans multiple accounts. A
reserved Worker or Advisor snapshot without `accountBound` has no account yet.
Selection never leaves the eligible pool: when the policy allows no account of
the provider, the launch is refused instead of using the System login. When a
turn stops with a [rate limit](../../apps/server/src/profiles/provider_quota.rs),
Suplex records a cooldown on that account (so new tasks pick another ready
account in stack order) and, when the reset falls within six hours, enqueues a
retry turn on this task's sticky account with its reset time in the turn's
`not_before`. The failed turn's completion and its retry are written in one
transaction, so an interruption leaves the open turn to observe again. Host
sweeps and restarts do not dispatch that turn before then. When the runtime
reports no reset time, only a fresh quota observation can set it; an expired
one is ignored. Choosing and binding a login happen in one write transaction,
so a concurrent login deletion is either seen before the choice or refused
afterwards. Web pickers treat named logins that failed to load as unknown,
not as none: they keep cascading agents selectable and the server decides.
The retry is enqueued only while the task is active and the session and turn
still own the work, so cancelled or replaced work is never reactivated. A named
login's home cannot be removed while a session of an open task uses it.

[Architecture index](README.md)
