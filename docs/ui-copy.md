# UI copy: Simplified Technical English

## Rules

- Write one instruction per sentence.
- Keep instructions to 20 words or fewer.
- Keep descriptions to 25 words or fewer.
- Use the active voice.
- Name the actor, except in live progress text. Use Suplex, Coordinator, Worker, OpenCode, GitHub, or you.
- Start instructions and buttons with an approved imperative verb.
- Use the article. Write "Delete the worktree", not "Delete worktree".
- Write live progress text with the -ing form and end it with "…". Omit the actor. Write "Downloading version 1.18.0…", not "Suplex downloads version 1.18.0." Omit "…" when the text ends with a percentage or amount, such as "Downloading 1.18.0 45%". This applies only to text that shows work in progress, such as spinners and status lines. Instructions, descriptions, and errors keep the other rules.
- Do not use contractions, idioms, or slang.
- Use "necessary", not "required" or "needed".
- Use "not available", not "unavailable".
- Use "can", not "may" or "might".
- Write "cannot" consistently.
- Use one term for one concept. See the glossary.
- Do not use em dashes, semicolons, or ellipses in UI text. Live progress text is the only use of "…".
- End a question in a title with "?". State what Suplex does and what Suplex keeps in the body.
- Describe present status. Use the past or a plain outcome for completed states, such as "Version 1.18.0 downloaded" or "Up to date".

`Sign in` names the host session. `Log in`, `Log out`, and `Sign up` name the Suplex account.

Approved imperative verbs: Accept, Add, Answer, Approve, Cancel, Check, Continue, Copy, Create, Delete, Describe, Discard, Keep, Log in, Log out, Move, Open, Publish, Recreate, Reject, Repair, Report, Request, Resolve, Restart, Resume, Retry, Review, Revise, Save, Select, Send, Sign in, Sign up, Start, Submit, Write.

## Glossary

| Term | Use | Do not use |
| --- | --- | --- |
| task | task | issue, ticket |
| Coordinator | Coordinator | Root, Planner, Lead, Integrator |
| Worker | Worker | Builder, Developer |
| workflow | workflow | pipeline, phase |
| Advisor | Advisor | second Worker |
| Reviewer, Plan A, Plan B, Rater | Reviewer, Plan A, Plan B, Rater | judge, critic, scorer |
| you | you | member, human, user |
| build | build | development, execution |
| worktree, branch, base branch, pull request, CI | worktree, branch, base branch, pull request, CI | PR, target base |
| decision | decision | call |
| move | move | runbook, automation, recipe |
| stopped | stopped | interrupted |
| Suplex account | Suplex account | user account, profile, login |

Code identifiers, command names, API fields, and log messages are not UI text and keep their names.

## Release blockers

| Failure code | Copy |
| --- | --- |
| `authentication-required` | GitHub could not authenticate this request. |
| `invalid-provider-response` | GitHub returned an invalid release response. |
| `wrong-remote` | git found a remote that does not match the pinned repository. |
| `local-revision-unavailable` | Suplex could not read the local commit. |
| `provider-rate-limited` | GitHub limited release requests. |
| `provider-unavailable` | GitHub did not answer the release request. |
