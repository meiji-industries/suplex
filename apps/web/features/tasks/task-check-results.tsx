import type { z } from "zod";
import { TriangleAlert } from "lucide-react";
import type { TaskChecksResponseSchema } from "../../contracts/task-responses.js";
import { Alert, AlertDescription, AlertTitle } from "../../components/ui/alert.js";
import { TestResults, TestResultsHeader, TestResultsSummary, TestResultsContent, Test, TestName, TestStatus } from "../../components/ai-elements/test-results.js";
import { MergeConflictBadge } from "./merge-conflict-badge.js";

const statuses = { successful: "passed", failing: "failed", pending: "running" } as const;
const skipped = (run: z.infer<typeof TaskChecksResponseSchema>["runs"][number]) => run.conclusion === "SKIPPED" || run.conclusion === "NEUTRAL";
export function TaskCheckResults({
  runs,
  mergeBlocks = [],
  hasMergeConflicts = false,
}: {
  runs: z.infer<typeof TaskChecksResponseSchema>["runs"];
  mergeBlocks?: readonly string[];
  hasMergeConflicts?: boolean;
}) {
  const summary = { total: runs.length, passed: runs.filter(run => run.status === "successful" && !skipped(run)).length, failed: runs.filter(run => run.status === "failing").length, skipped: runs.filter(run => run.conclusion === "SKIPPED").length };
  const pending = runs.filter(run => run.status === "pending").length;
  const neutral = runs.filter(run => run.conclusion === "NEUTRAL").length;
  return <TestResults summary={summary}>
    <TestResultsHeader><div className="grid gap-2">
      <div className="flex flex-wrap items-center gap-2"><h3 className="text-sm font-medium">GitHub check runs</h3><MergeConflictBadge hasConflicts={hasMergeConflicts} /></div>
      {runs.length ? <TestResultsSummary /> : null}
      {pending ? <p className="text-xs text-muted-foreground">{pending} pending</p> : null}
      {neutral ? <p className="text-xs text-muted-foreground">{neutral} neutral</p> : null}
      {hasMergeConflicts ? <Alert role="status" aria-label="Merge conflicts"><TriangleAlert aria-hidden="true" /><AlertTitle>Merge conflicts</AlertTitle><AlertDescription>GitHub reports merge conflicts on this pull request. Resolve the conflicts before you merge.</AlertDescription></Alert> : null}
      {mergeBlocks.length ? <ul aria-label="Merge blocks" className="grid gap-1 text-xs">{mergeBlocks.map(block => <li key={block}>{block}</li>)}</ul> : null}
    </div></TestResultsHeader>
    {runs.length ? <TestResultsContent>{runs.map((run, index) => <Test key={`${run.name}:${index}`} name={run.name} status={skipped(run) ? "skipped" : statuses[run.status]}>
      <TestStatus /><TestName><span className="break-all">{run.name}</span></TestName><span className="text-xs">{run.conclusion === "NEUTRAL" ? "Neutral" : skipped(run) ? "Skipped" : run.status === "pending" ? "Pending" : run.status === "failing" ? "Failed" : "Passed"}</span>
      {run.url ? <a href={run.url} target="_blank" rel="noreferrer" aria-label={`Open ${run.name}`} className="text-xs underline">Open</a> : null}
    </Test>)}</TestResultsContent> : <div className="p-4 text-xs text-muted-foreground">GitHub has no checks for this pull request.</div>}
  </TestResults>;
}
