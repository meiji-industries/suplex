import { pullRequestActions, usePullRequestChecks, pullRequestObservation, taskActionFailure, taskActionLabel, taskActionRequest, type TaskActionId } from "./lib/task-actions.js";
import { useEffect, useState, type ReactElement } from "react";
import { CheckCircle2, CircleMinus, ExternalLink, GitMerge, GitPullRequest, LoaderCircle, TriangleAlert, XCircle } from "lucide-react";
import type { Task } from "../../contracts/tasks.js";
import { Badge } from "../../components/ui/badge.js";
import { Button } from "../../components/ui/button.js";
import { Alert, AlertDescription, AlertTitle } from "../../components/ui/alert.js";
import { checkRunLabel, checkRunName, checkRunStatus, checkRunSummary, type CheckRun, type CheckRunStatus } from "./lib/task-checks.js";
import { MergeConflictBadge } from "./merge-conflict-badge.js";

const runIcons = { passed: CheckCircle2, failed: XCircle, pending: LoaderCircle, skipped: CircleMinus, neutral: CircleMinus } satisfies Record<CheckRunStatus, typeof CheckCircle2>;
const runColors = { passed: "text-emerald-500", failed: "text-rose-500", pending: "text-amber-500", skipped: "text-muted-foreground", neutral: "text-muted-foreground" } satisfies Record<CheckRunStatus, string>;

function CheckRunRow({ run, now }: { run: CheckRun; now: number }): ReactElement {
  const status = checkRunStatus(run);
  const Icon = runIcons[status];
  const name = checkRunName(run);
  return <li className="flex items-center gap-2 px-3 py-1.5 text-xs">
    <Icon aria-hidden="true" className={`size-3.5 shrink-0 ${runColors[status]}${status === "pending" ? " animate-spin" : ""}`} />
    {run.url ? <a href={run.url} target="_blank" rel="noreferrer" className="min-w-0 truncate underline-offset-2 hover:underline">{name}</a> : <span className="min-w-0 truncate">{name}</span>}
    <span className="ml-auto shrink-0 text-muted-foreground">{checkRunLabel(run, now)}</span>
  </li>;
}

export function TaskPullRequestCard({ task, onChange }: { task: Task; onChange: (task: Task) => void }): ReactElement | null {
  const pullRequest = task.pullRequest;
  const [pending, setPending] = useState(false);
  const [error, setError] = useState("");
  const [now, setNow] = useState(() => Date.now());
  const { checks } = usePullRequestChecks(task);
  const observation = pullRequestObservation(task, checks);
  const { merged, observed, runs, mergeBlocks, hasMergeConflicts, continuing, canPublish, canMerge, canFixCi } = observation;
  const state = merged ? "Merged" : observed === "closed" ? "Closed" : observed === "draft" || !observed && task.deliveryTarget === "pull_request_draft" ? "Draft" : "Open";
  const hasRunningCheck = runs.some((run) => checkRunStatus(run) === "pending" && Number.isFinite(Date.parse(run.startedAt ?? "")));
  useEffect(() => {
    if (!hasRunningCheck) return;
    setNow(Date.now());
    const timer = setInterval(() => setNow(Date.now()), 1_000);
    return () => clearInterval(timer);
  }, [hasRunningCheck]);
  const perform = async (id: TaskActionId) => {
    const request = taskActionRequest(task, id);
    if (pending || !request) return;
    setPending(true); setError("");
    try { onChange(await request()); }
    catch (cause) { setError(cause instanceof Error ? cause.message : taskActionFailure(id)); }
    finally { setPending(false); }
  };
  // The first action is the primary button.
  const buttons = pullRequestActions(task, observation).filter(id => id !== "open-pull-request");
  const showActions = continuing || canPublish || canMerge || canFixCi;
  return <div data-active-pull-request className="rounded-md border">
    <div className="flex min-w-0 flex-wrap items-center gap-3 p-3">
      {pullRequest ? <a href={pullRequest.url} target="_blank" rel="noreferrer" className="flex min-w-48 flex-1 items-center gap-3 hover:underline">
        {merged ? <GitMerge className="size-5 shrink-0 text-violet-500" /> : <GitPullRequest className="size-5 shrink-0 text-emerald-500" />}
        <span className="min-w-0 flex-1"><span className="block truncate text-sm font-medium">{task.title}</span><span className="text-xs text-muted-foreground">{task.configuration.repository} #{pullRequest.number}</span></span>
      </a> : <><GitPullRequest className="size-5 shrink-0" /><span className="min-w-40 flex-1 truncate text-sm font-medium">{task.title}</span></>}
      {pullRequest && state !== "Open" ? <Badge variant="secondary">{state}</Badge> : null}
      <MergeConflictBadge hasConflicts={hasMergeConflicts} />
      {buttons.map((id, index) => <Button key={id} size="sm" variant={index ? "outline" : "default"} disabled={pending} onClick={() => void perform(id)}>{taskActionLabel(id)}</Button>)}
      {pullRequest ? <a href={pullRequest.url} target="_blank" rel="noreferrer" aria-label={taskActionLabel("open-pull-request")} className="shrink-0 text-muted-foreground"><ExternalLink className="size-3.5" /></a> : null}
    </div>
    {showActions && (continuing || error) ? <div className="flex flex-wrap items-center gap-2 border-t px-3 py-2">
      {continuing ? <span className="text-xs text-muted-foreground">Coordinator prepares this pull request for review.</span> : null}
      {error ? <span role="alert" className="text-xs text-destructive">{error}</span> : null}
    </div> : null}
    {runs.length || mergeBlocks.length || hasMergeConflicts ? <div className="grid gap-2 border-t px-3 py-2">
      {runs.length ? <p className="text-xs text-muted-foreground" aria-label="Checks summary">{checkRunSummary(runs)}</p> : null}
      {hasMergeConflicts ? <Alert role="status" aria-label="Merge conflicts">
        <TriangleAlert aria-hidden="true" />
        <AlertTitle>Merge conflicts</AlertTitle>
        <AlertDescription>GitHub reports merge conflicts on this pull request. Resolve the conflicts before you merge.</AlertDescription>
      </Alert> : null}
      {mergeBlocks.length ? <Alert role="status" aria-label="Merge blocks">
        <AlertTitle>GitHub blocks the merge</AlertTitle>
        <AlertDescription><ul className="grid gap-1">{mergeBlocks.map(block => <li key={block}>{block}</li>)}</ul></AlertDescription>
      </Alert> : null}
    </div> : null}
    {runs.length ? <ul aria-label="Pull request checks" className="border-t">{runs.map((run, index) => <CheckRunRow key={`${run.name}:${index}`} run={run} now={now} />)}</ul> : null}
  </div>;
}
