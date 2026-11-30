# Specialist agents

A specialist definition focuses an agent profile on one kind of work. It adds a
persona, skills, a scope, standing context, triggers, an output contract,
quality gates, and a model recommendation to the agents Suplex already runs. A
specialist is not a new runtime: a task with a specialist runs through the same
Coordinator, Worker, and delivery path as any other task, with the definition in
its prompts.

Source: [definitions](../apps/server/src/specialists/definition.rs),
[routing](../apps/server/src/specialists/routing.rs),
[prompt text](../apps/server/src/specialists/brief.rs),
[built-in files](../apps/server/specialists).

## Definition schema

Each built-in definition is one TOML file in `apps/server/specialists`. The
build embeds every `*.toml` file there, and the host validates each one when it
first reads the catalog. A test proves that every shipped file validates. The
file name is the id. Keys use the same camelCase names as the JSON API, and an
unknown key is an error, so a typo cannot drop a quality gate.

| Field | Meaning |
| --- | --- |
| `id`, `name`, `purpose` | A lowercase slug equal to the file name, a display name, and one sentence about the work. |
| `persona` | System instructions for the Coordinator and Worker, including the pipeline the specialist works in. |
| `refusals` | Work the specialist refuses. |
| `skills` | Repository-relative skill files (`path`, `purpose`). Suplex resolves each path in the task worktree. |
| `passes` | Named review passes (`name`, `instructions`) the specialist runs before delivery, such as `unslop`. |
| `inputs` | What the specialist reads as input, such as an issue and attached research notes. |
| `scope` | `read` and `write` repository paths, allowed `actions`, `mustNotTouch` areas, and `forbiddenActions`. Actions come from a fixed vocabulary: `comment_on_issues`, `open_issues`, `reopen_issues`, `edit_issue_labels`, `open_pull_requests`, `comment_on_pull_requests`. |
| `memory` | Standing `context` text and repository-relative `files` the specialist reads and can update through its normal delivery. |
| `triggers` | `taskTypes` (slugs), `labels`, `issueComments` (`label`, `state`), and `schedules` (`name`, five-field `cron`, `description`). |
| `output` | The output contract. |
| `qualityGates` | The gates the Coordinator checks before delivery. A gate can defer to a skill file. |
| `model` | A recommended `provider`, `model`, `reasoningLevel`, and the `rationale`. Suplex shows it; it does not change the agent. |

Nothing in the schema is specific to one kind of work.

## Attachment

An agent profile has one optional `specialistId`. Set, change, or clear it on
the Agents page, or through the existing profile endpoints:
`POST /api/admin/profiles`, `PATCH /api/admin/profiles/{agentId}` (`null`
clears it, an omitted field keeps it), and duplicate, which copies it. Profile
responses, `GET /api/profiles`, and `GET /api/agent/profiles` return it. An
unknown id returns 422. An agent keeps a stored id that a later build removed
until someone changes it; routing and prompts ignore an id with no definition.

## Routing

One pure resolver chooses the specialist and its agents. The first match wins:

1. `explicit`: the task request names `specialistId`. An unknown id is a 422.
2. `agent`: the requested Worker, then the requested Coordinator, carries a specialist.
3. `label`: a request label is one of the definition's labels. Labels compare without ASCII case.
4. `task_type`: the request `taskType` is one of the definition's task types.
5. `schedule`: the request schedule name is one of the definition's schedules.

Steps 3 to 5 consider only a definition that an active agent allowed by the
project carries. A built-in definition takes no work until you attach it to an
agent. Inside one step, the definition with more matching values wins, and then
the lower id in byte order.

For each role, a requested agent wins. Otherwise an agent that carries the
specialist runs it: the project default when it carries it, and then the first
by name without case and then id. Otherwise the project default runs it, so an
explicit specialist runs even when no agent carries it. A request without a
match routes no specialist and keeps today's agents.

Task creation applies the resolver in the browser, the agent API, Move task
runs, and GitHub trigger rule tasks. A trigger rule passes its pull request
label. The browser and agent API accept `specialistId`, `taskType`, and
`labels` on task creation. Move task and pull request runs create their tasks
through the same paths; a Move has no type or label, so only a specialist on a
selected agent applies there.

Inspect routing without creating a task:

- `GET /api/projects/{projectId}/specialist-routing`
- `GET /api/agent/projects/{projectId}/specialist-routing`

Both take `specialistId`, `taskType`, comma-separated `labels`, `schedule`,
`rootProfileId`, and `workerProfileId`, and return the specialist, the
Coordinator and Worker with their source, and the reason for every match and
non-match. `GET /api/specialists` and `GET /api/agent/specialists` list each
definition, the agents that carry it, and the dispatch status of each trigger.

### Trigger dispatch

| Trigger | Status |
| --- | --- |
| Task type | Task creation routes on it. |
| Label | Task creation routes on it, and a GitHub trigger rule task carries its pull request label. Suplex does not watch issue labels. |
| Issue comment | Declared only. No dispatcher watches issue comments. |
| Schedule | Declared only. Suplex has no scheduler; Moves start by hand. The inspection endpoint matches a schedule name. |

The listing reports each declared trigger as `declared`, so nothing claims a
dispatcher that does not exist.

## At run time

Task creation stores the routed definition in the task's captured configuration
as `specialist` (`matchedBy`, `reason`, `definition`). The task keeps this copy
when the definition changes later. A task without a specialist has no such key.

- The Coordinator prompt adds the brief: persona, refusals, inputs, skills,
  passes, scope, memory and context, output contract, and quality gates. It
  tells the Coordinator to give every Worker assignment the scope, output
  contract, and gates, and to review the diff against the scope before
  delivery. A change outside scope is a finding to repair or explain. Scope is
  prompt guidance; Suplex adds no delivery gate for it.
- Every Worker assignment adds the same brief, with each skill checked in the
  task worktree.
- Preparation writes the skill resolution to the prepared task context. A
  present skill is named with its path for the agent to read and follow. A
  missing skill tells the agent to report the gap and not invent rules that
  conflict with the brief. A missing skill never blocks the task.

## Content Specialist

The first built-in definition, [`content.toml`](../apps/server/specialists/content.toml).

- Pipeline: an external vetting agent moves `seo:proposed` issues to
  `seo:approved` and never drafts. The specialist authors and ships from
  `seo:approved`. A comment on a closed `seo:shipped` issue asks for an edit
  pass; the specialist does not reopen the issue or open a new one.
- Inputs: the issue and its attached research notes (NotebookLM output).
- Skills: `.agents/skills/blog-authoring/SKILL.md`, and one `unslop` pass with
  fact verification.
- Scope: writes only `server/content/blog`; can comment on issues and open pull
  requests; does not touch application code, pricing, or `/packs` indexing;
  cannot open, reopen, or relabel issues.
- Output: Markdown in `server/content/blog`, one pull request that follows the
  repository's pull request template, and on an edit `updated_at` with the slug
  and URL unchanged.
- Quality gates: the skill's copy rules, the `unslop` pass, every factual claim
  verified, `/packs` stays `noindex` and out of the sitemap, and only blog
  content changes. The detailed copy rules stay in the skill file.
- Model: Claude Code with `claude-opus-5-5` at high reasoning. Long-form writing
  with fact verification needs the strongest writing model.
- Triggers: label `seo:approved` and task types `blog_post` and `blog_edit`
  route; the `seo:shipped` closed-issue comment trigger is declared only.

The skill and pull request template live in the content repository, not in this
one. When a task runs elsewhere, preparation reports the missing skill.

## Add a specialist

1. Add `apps/server/specialists/<id>.toml` with the fields above.
2. Run `cargo test -p suplex specialists`. The catalog test validates every file.
3. Attach it to an agent on the Agents page.

No code change is necessary.

## Roadmap

These are sketches, not shipped definitions.

| | Support | Release notes | SEO research |
| --- | --- | --- | --- |
| Persona | Answers support issues from documentation and code, and escalates bugs. | Writes release notes from merged pull requests since the last release. | Researches keywords and competitors and writes `seo:proposed` issues. Never drafts posts. |
| Skills | A support-tone skill; a reproduction pass. | A changelog style skill; an `unslop` pass. | A research-notes skill; a source-citation pass. |
| Scope | Comments on issues; reads docs and code; writes nothing. | Writes `CHANGELOG.md` and release drafts; opens pull requests. | Opens issues with `seo:proposed`; writes nothing in the repository. |
| Memory and context | A known-issues file. | The last release tag and the changelog. | A keyword register file. |
| Triggers | Label `support`; issue comments on open support issues. | Task type `release_notes`; a weekly schedule. | Task type `seo_research`; a monthly schedule. |
| Output | One issue comment with cited sources. | One pull request with the notes. | One issue per proposal with research notes attached. |

Issue comment and schedule triggers need a dispatcher before these run without
a person or a paired agent creating the task.
