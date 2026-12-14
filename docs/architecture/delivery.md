# Repository delivery

For maintainers tracing how work reaches a repository, this page explains
Suplex's delivery decisions and how they accommodate manual intervention.
Sources: [delivery operations](../../apps/server/src/delivery/operations.rs),
[GitHub observations](../../apps/server/src/integrations/github_delivery.rs), and
[workflow policy](../../apps/server/src/coordination/workflows.rs).

## Intent and observed work

A delivery target describes the outcome requested from the agents. People can
edit, push, rebase, or merge independently. Suplex observes those changes from
Git and the repository service instead of requiring people to reconstruct a
prescribed sequence of steps. An external merge remains a remote fact even if
Suplex cannot establish that its workflow review covered the merged revision.
The completion record distinguishes an external merge from verified workflow
completion and retains the revision that was actually reviewed.

GitHub supports all delivery targets. Bitbucket supports local work, branch
publication, and draft pull requests. Issue association is independent of
repository hosting; see [project execution](../project-execution.md) for tracker
publication and retry destinations.

## Reviews and operation boundaries

Before Suplex publishes or merges changes, it inspects the worktree and the
remote delivery range. Coordinator reviews that range; additional workflow
reviews apply according to the selected preset. A changed source cannot inherit
an unrelated approval. An advanced base branch is not by itself an authorization
failure: review equivalence can establish whether the integrated change is still
covered. Ordinary conflicts become repair work for the agents.

A task created from a pull request or branch source works on its own local
branch (`configuration.localBranch`) and publishes to the source's branch
(`deliveryIntent.headBranch`), so its worktree never competes with another
checkout of that branch. Delivery pushes the reviewed head by SHA to the
published branch. When that branch has moved since the work started, the push
is refused with the new head so the Coordinator can fetch, integrate, and review
again. Starting such a task reads the pull request from GitHub first; a merged
or closed pull request asks the human instead of building a worktree.

For non-Standard workflows, recording verified completion reloads reviews,
delegates, cancellation, and operation ownership in the same database transaction
as the completion write. Git and network observations happen outside that short
transaction. These checks protect Suplex's own actions and records; they do not
control actions a person takes in GitHub or their worktree.

The implementation includes narrow target checks for local completion and host
capability checks. It does not provide a universal target-based fence around
all repository actions. Do not infer such a fence from a target's name or add
one as a documentation-derived requirement.

## Trigger pull requests

A task from a GitHub trigger delivers to the pull request its dispatch admitted.
Each push and merge reads that pull request from GitHub. A closed pull request,
a fork head, another head branch, or a draft the dispatch did not admit asks a
person. New commits return to the Coordinator as repair work.

A trigger rule admits only pull requests that target the project base branch.
A person can change the base branch after the task starts, for example to stack
the pull request on another. Suplex then reads the delivery range against the
base GitHub reports, and continues to push and review. Only the merge compares
the base with the admitted one: Suplex does not merge a trigger pull request
into another branch, and asks a person instead. A person can merge on GitHub or
set the base branch back, and delivery continues.

## Merge refusals

`merge_pull_request` sends an exact-head merge to GitHub and reports the answer.
When GitHub waits for required checks or adds the pull request to a merge queue,
Suplex stores a delivery wait, because only GitHub can end it. When GitHub
refuses the merge for another reason, the operation fails with
`merge_not_eligible` and GitHub's message, and Suplex stores no wait. The
Coordinator reads the reason and then repairs, retries, or asks a person. A wait
on a refused pull request that is ready to merge cannot wake, because nothing on
GitHub changes.

## CI retries

Coordinator can call `suplex_root` with
`{"kind":"rerun_failed_checks","runId":123}` after diagnosing a retryable
GitHub Actions failure. Worker can inspect logs with `gh run view` and report
the run ID and tested revision; its GitHub mutation guard stays in place.
Suplex requests failed jobs and their dependent jobs through GitHub's
`rerun-failed-jobs` API, using the host's repository credential. That credential
needs Actions write permission (or `repo` scope for a classic/OAuth token).

The action reads the run and the task's current open pull request from GitHub.
It checks repository, branch, and tested revision, including PR merge-ref runs.
Missing or stale local PR observations and review receipts do not block it.
A pending run is observed without another rerun request. Closed PRs, unrelated
runs, old revisions, and successful runs are not retried. Authentication and
provider failures return to Coordinator; an uncertain write must be observed
before retrying. After requesting a rerun, Coordinator uses `observe_checks`
and the existing delivery wait.

## Code owner review waits

A repository can require code owner review with zero required approvals. GitHub
then reports `reviewDecision: null` while `mergeStateStatus` is `BLOCKED`, so the
decision alone cannot show whether a review is necessary. `review_blocks_merge`
gives the one answer for delivery, the agent API, and `actionRequired`. It also
counts an open `asCodeOwner` review request while the merge state is `BLOCKED` or
`UNKNOWN`. A blocked pull request with a null decision and no such request reads
as it always did.

A token that GitHub lets bypass branch protection (`viewerCanMergeAsAdmin`) still
requests the merge, as it did before. Otherwise, when a person's review is all that
remains, the Coordinator's merge request makes no merge call. Suplex decides from a fresh GitHub read, stores a `review` delivery
wait, and tells the Coordinator to end its turn. The wait stops only that merge
attempt. A person can still merge on GitHub, archive, or cancel the task, and
`recheck_delivery_wait` still works. The task stays `active` and keeps its project
slot. The wait is durable intent, so a restart keeps it.

A `review` wait reads GitHub on each sweep and compares no fingerprint. It holds
while the pull request is open at the same head and only a review blocks it. A
new head, an approval, requested changes, a failed check, a conflict, or a closed
pull request wakes the Coordinator once. An external merge finishes the task.

GitHub reports `UNKNOWN` in `mergeable` and `mergeStateStatus` while it recomputes,
which it does when the base moves. For every other wait, a current `UNKNOWN` is
not a change. An open question also ignores an `UNKNOWN` baseline, so a person's
pending answer survives the recompute. Another wait with an `UNKNOWN` baseline
still wakes when GitHub settles, because it can wait for exactly that.

GitHub can reject the whole observation query when a classic token without
`read:org` selects team fields. Suplex then repeats the query without them, and
each team reviewer reads as `a code owner`. A host with that token sends a second
GraphQL request on each observation.


## Merge turn

Two tasks can ask to merge into the same base at the same time. Each merge is
correct alone, but together they can land in an order neither task tested, for
example two timestamped migrations. The merge turn makes these requests take
turns. It is soft coordination, not a gate: it never refuses an operation and
never asks a person.

`merge_pull_request` takes the turn for the repository and base branch after
the reviewed-head check and before the eligibility rechecks and the GitHub merge
call. `suplex_merge_turns` (in `delivery/merge_turn.rs`) stores one holder for
each repository and base branch. One SQL statement takes the turn when no one
holds it, when this task holds it, when it expired, or when its holder is
cancelled, delivered, archived, or deleted. When another live task holds an
unexpired turn, the request makes no merge call. It stores a `merge_turn`
delivery wait that records the base head GitHub reported and the holder, and it
tells the Coordinator to end its turn.

The holder keeps the turn while GitHub completes its merge (a `checks` or
`merge_queue` wait). Each unchanged sweep of that wait renews the turn. Every
other exit releases it: a merge, a refusal, an error, a review or observation
wait, or the end of the holder's wait. A turn that is not renewed expires after
ten minutes. A host restart, a stale row, or a missing row never blocks a merge.

A `merge_turn` wait holds while another live task holds an unexpired turn. When
the turn is free, Suplex wakes the Coordinator once and says whether the base
moved since the wait started. If it moved, the Coordinator integrates the
published base, runs the configured checks, gets a fresh review if its workflow
requires one, and requests the merge again. If it did not move, the Coordinator
requests the merge again with its current review. A merge on GitHub during the
wait finishes the task as usual.

The turn is per host, because each host has its own database. It does not read
or block merges that people make on GitHub, and there is no setting for it.
## Observation failures

A failed GitHub read does not erase local task intent or prove that a remote
operation failed. Suplex classifies remote failures and gives Coordinator a
concrete cause. Transient failures can retry; missing executables, expired
credentials, and missing repository access need their respective repairs.
After an uncertain write, observe the repository before repeating it.

GitHub rate-limit responses establish a shared cooldown for clients with the
same API origin and credential in each process. REST and GraphQL primary limits
are separate; secondary limits pause both. This includes rate-limit errors in
HTTP 200 GraphQL responses. Suplex honors `Retry-After` and exhausted-quota reset
headers. Without a usable deadline, cooldowns increase from one minute to a
maximum of fifteen minutes. No observation request is sent during the cooldown,
and one request probes recovery when it expires. Writes such as merges still
reach GitHub, which gives the authoritative answer. The host logs entry and recovery once
per cooldown instead of repeating warnings for each task. Restart discards the
process-local cooldown; a new GitHub response reestablishes it.

The dedicated minute poller refreshes delivered pull requests in batches.
It skips missed ticks instead of replaying refreshes after suspension or a slow read.
Individual task recovery sweeps do not repeat that batch read. GitHub cooldowns
do not stop native task recovery or cleanup, change task authorization, or
substitute stored observations for authoritative delivery evidence.

Checks, review records, command output, and published artifacts help explain the
work. Their existence does not imply a mandatory client-facing evidence packet
or a second completion receipt. [Recovery](recovery.md) describes the same
observe-before-retry rule for native execution.

[Architecture index](README.md)
