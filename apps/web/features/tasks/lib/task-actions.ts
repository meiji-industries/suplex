import { QueryClientContext, type QueryClient } from "@tanstack/react-query";
import { useContext, useEffect } from "react";
import { Archive, ArchiveRestore, ArrowUpToLine, Copy, ExternalLink, FastForward, GitMerge, GitPullRequest, Inbox, Link, ListPlus, Pencil, Play, RefreshCw, Square, SquarePen, Wrench, type LucideIcon } from "lucide-react";
import type { PullRequestReference } from "../../../contracts/generated/PullRequestReference.js";
import type { TaskListTask } from "../../../contracts/task-responses.js";
import type { Task } from "../../../contracts/tasks.js";
import { taskPath } from "../../../lib/api.js";
import { copyToClipboard } from "../../../lib/clipboard.js";
import { useOptionalCompanyContext } from "../../../shell/company-context.js";
import { pullRequestHasMergeConflicts } from "../merge-conflict-badge.js";
import { supportsDeliveryTarget } from "./delivery-target-capabilities.js";
import { checkRunStatus, useTaskChecks, type TaskChecks } from "./task-checks.js";
import { addTaskNote, continueTaskDelivery, runTaskAction, type TaskAction } from "./task-api.js";
import { taskListKey } from "./task-queries.js";

/**
 * The task actions that the task options menu, the queue status, the pull request card, and the command menu show.
 * Each surface reads its availability and its handler here, so the labels and the rules stay the same everywhere.
 */
export type TaskActionId =
  | "copy-url" | "refresh" | "rename" | "duplicate" | "cancel" | "backlog" | "archive" | "unarchive"
  | "edit" | "start" | "queue" | "move-to-front" | "force-start"
  | "fix-ci" | "publish" | "merge" | "open-pull-request";

export type TaskActionDescriptor = { id: TaskActionId; label: string; icon: LucideIcon };

export const taskActionDescriptors: Readonly<Record<TaskActionId, TaskActionDescriptor>> = {
  "copy-url": { id: "copy-url", label: "Copy task URL", icon: Link },
  refresh: { id: "refresh", label: "Refresh", icon: RefreshCw },
  rename: { id: "rename", label: "Rename", icon: Pencil },
  duplicate: { id: "duplicate", label: "Duplicate", icon: Copy },
  cancel: { id: "cancel", label: "Cancel task", icon: Square },
  backlog: { id: "backlog", label: "Send to backlog", icon: Inbox },
  archive: { id: "archive", label: "Archive task", icon: Archive },
  unarchive: { id: "unarchive", label: "Open from archive", icon: ArchiveRestore },
  edit: { id: "edit", label: "Edit task", icon: SquarePen },
  start: { id: "start", label: "Start task", icon: Play },
  queue: { id: "queue", label: "Queue task", icon: ListPlus },
  "move-to-front": { id: "move-to-front", label: "Move to front", icon: ArrowUpToLine },
  "force-start": { id: "force-start", label: "Start anyway", icon: FastForward },
  "fix-ci": { id: "fix-ci", label: "Fix CI", icon: Wrench },
  publish: { id: "publish", label: "Publish for review", icon: GitPullRequest },
  merge: { id: "merge", label: "Continue to merge", icon: GitMerge },
  "open-pull-request": { id: "open-pull-request", label: "Open pull request on GitHub", icon: ExternalLink },
};

export const taskActionLabel = (id: TaskActionId): string => taskActionDescriptors[id].label;

/** Send to backlog applies to queued, active, waiting, cancelled, and archived tasks. */
export function canSendToBacklog(task: Pick<Task, "status" | "archivedAt">): boolean {
  return Boolean(task.archivedAt) || task.status === "queued" || task.status === "active" || task.status === "waiting_human" || task.status === "cancelled";
}

/** A queued task only leaves the queue. Other work loses its worktree and starts fresh, so it needs confirmation. */
export function backlogMode(task: Pick<Task, "status" | "archivedAt">): "disarm" | "dialog" | null {
  return canSendToBacklog(task) ? task.status === "queued" && !task.archivedAt ? "disarm" : "dialog" : null;
}

/** The task options: the copy button, then the menu items in their order. */
export function taskOptionActions(task: Pick<Task, "status" | "archivedAt">): TaskActionId[] {
  const terminal = task.status === "cancelled" || task.status === "delivered";
  return [
    "copy-url", "refresh", "rename", "duplicate",
    ...(!terminal ? ["cancel" as const] : []),
    ...(canSendToBacklog(task) ? ["backlog" as const] : []),
    ...(terminal || task.status === "backlog" || task.status === "queued" ? [task.archivedAt ? "unarchive" as const : "archive" as const] : []),
  ];
}

/** Backlog and queued tasks that are not archived can change and move in the queue. */
export function isTaskEditable(task: Pick<Task, "status" | "archivedAt">): boolean {
  return (task.status === "backlog" || task.status === "queued") && !task.archivedAt;
}

/** The task page shows the pull request card for a pull request, or for a delivery that targets one. */
export function showsPullRequestCard(task: Pick<Task, "pullRequest" | "status" | "deliveryTarget">): boolean {
  return Boolean(task.pullRequest) || task.status === "delivered" && ["pull_request_draft", "pull_request_ready", "merged"].includes(task.deliveryTarget);
}

/** The task page shows the queue status for backlog and queued tasks without the pull request card. */
export function showsQueueStatus(task: Pick<Task, "pullRequest" | "status" | "deliveryTarget">): boolean {
  return !showsPullRequestCard(task) && (task.status === "backlog" || task.status === "queued");
}

/** The buttons of the queue status of an editable task, in their order. */
export function taskQueueActions(task: Pick<Task, "status" | "queue">): TaskActionId[] {
  if (task.status === "queued") return ["edit", "move-to-front", "backlog", "force-start"];
  return ["edit", task.queue.waitingOn.length ? "queue" : "start"];
}

export type PullRequestObservation = {
  merged: boolean;
  observed: NonNullable<TaskChecks["pullRequestState"]> | null;
  runs: TaskChecks["runs"];
  mergeBlocks: string[];
  hasMergeConflicts: boolean;
  continuing: boolean;
  canPublish: boolean;
  canMerge: boolean;
  canFixCi: boolean;
};

function withPullRequestConflict<T extends { pullRequest: PullRequestReference | null }>(
  item: T,
  pullRequestNumber: number,
  conflicting: boolean,
): T {
  const pull = item.pullRequest;
  if (!pull || pull.number !== pullRequestNumber) return item;
  const nextConflict = pull.state === "open" && conflicting;
  const currentConflict = Boolean(pull.hasMergeConflicts);
  if (nextConflict === currentConflict && (nextConflict || pull.hasMergeConflicts === undefined)) {
    return item;
  }
  const nextPull: PullRequestReference = {
    repository: pull.repository,
    number: pull.number,
    url: pull.url,
    headSha: pull.headSha,
    state: pull.state,
    mergedAt: pull.mergedAt,
    ...(nextConflict ? { hasMergeConflicts: true } : {}),
  };
  return {
    ...item,
    pullRequest: nextPull,
  };
}

function syncPullRequestConflictCache(
  client: QueryClient,
  userId: string,
  companyId: string,
  taskId: string,
  pullRequestNumber: number,
  conflicting: boolean,
): void {
  for (const [key, current] of client.getQueriesData<Task>({ queryKey: ["task-observation", userId, companyId] })) {
    if (key[4] !== "task" || !current || current.id !== taskId) continue;
    const updated = withPullRequestConflict(current, pullRequestNumber, conflicting);
    if (updated !== current) client.setQueryData<Task>(key, updated);
  }
  for (const archived of [false, true]) {
    const listKey = taskListKey(userId, companyId, archived);
    const current = client.getQueryData<TaskListTask[]>(listKey);
    if (!current) continue;
    let changed = false;
    const next = current.map(row => {
      if (row.id !== taskId) return row;
      const updated = withPullRequestConflict(row, pullRequestNumber, conflicting);
      if (updated !== row) changed = true;
      return updated;
    });
    if (changed) client.setQueryData<TaskListTask[]>(listKey, next);
  }
}

/** The checks read of the pull request card. Each reader of one task shares the same poll. */
export function usePullRequestChecks(
  task: (Pick<Task, "id" | "pullRequest"> & Partial<Pick<Task, "companyId">>) | null,
): { checks: TaskChecks | null; error: string } {
  const pullRequest = task?.pullRequest;
  const result = useTaskChecks(pullRequest ? task.id : null, pullRequest ? `${pullRequest.number}:${pullRequest.state}:${pullRequest.headSha}` : null);
  const client = useContext(QueryClientContext);
  const company = useOptionalCompanyContext();
  const userId = company?.user?.id;
  const companyId = task?.companyId ?? company?.currentCompany?.id;
  const taskId = task?.id;
  const pullRequestNumber = pullRequest?.number;
  const available = result.checks?.available === true;
  const conflicting = available
    && result.checks?.pullRequestState !== "merged"
    && result.checks?.pullRequestState !== "closed"
    && Boolean(result.checks?.hasMergeConflicts);
  useEffect(() => {
    if (!available || !client || !userId || !companyId || !taskId || pullRequestNumber === undefined) return;
    syncPullRequestConflictCache(client, userId, companyId, taskId, pullRequestNumber, conflicting);
  }, [available, client, userId, companyId, taskId, pullRequestNumber, conflicting]);
  return result;
}

/** The pull request card state from the task and its latest checks read. */
export function pullRequestObservation(task: Task, checks: TaskChecks | null): PullRequestObservation {
  const merged = checks?.available ? checks.pullRequestState === "merged" : task.deliveryTarget === "merged" && task.status === "delivered";
  const observed = checks?.available ? checks.pullRequestState ?? null : null;
  const runs = checks?.available ? checks.runs : [];
  const hasMergeConflicts = !merged && observed !== "closed" && (checks?.available ? Boolean(checks.hasMergeConflicts) : pullRequestHasMergeConflicts(task.pullRequest));
  const actionable = task.status === "delivered" && !task.archivedAt && !merged;
  const repository = task.configuration.integration?.repository;
  return {
    merged, observed, runs,
    mergeBlocks: checks?.available && !merged ? checks.mergeBlocks ?? [] : [],
    hasMergeConflicts,
    continuing: task.status === "active" && task.deliveryTarget === "pull_request_ready",
    canPublish: actionable && task.deliveryTarget === "pull_request_draft" && observed !== "ready" && supportsDeliveryTarget(repository, "pull_request_ready"),
    canMerge: actionable && (task.deliveryTarget === "pull_request_draft" || task.deliveryTarget === "pull_request_ready") && supportsDeliveryTarget(repository, "merged"),
    canFixCi: actionable && observed !== "closed" && runs.some(run => checkRunStatus(run) === "failed"),
  };
}

/** The actions of the pull request card, in their order. */
export function pullRequestActions(task: Pick<Task, "pullRequest">, observation: PullRequestObservation): TaskActionId[] {
  return [
    ...(observation.canFixCi ? ["fix-ci" as const] : []),
    ...(observation.canPublish ? ["publish" as const] : []),
    ...(observation.canMerge ? ["merge" as const] : []),
    ...(task.pullRequest ? ["open-pull-request" as const] : []),
  ];
}

/** Every action that the task page shows for this task. `checks` is the checks read of the pull request card. */
export function availableTaskActions(task: Task, checks: TaskChecks | null): TaskActionDescriptor[] {
  const ids = new Set<TaskActionId>([
    ...(showsQueueStatus(task) && isTaskEditable(task) ? taskQueueActions(task) : []),
    ...(showsPullRequestCard(task) ? pullRequestActions(task, pullRequestObservation(task, checks)) : []),
    ...taskOptionActions(task),
  ]);
  return [...ids].map(id => taskActionDescriptors[id]);
}

/** The task route action of each queue and option action. */
const routeActions: Partial<Record<TaskActionId, TaskAction>> = {
  refresh: "refresh", cancel: "cancel", unarchive: "unarchive", start: "start", queue: "start",
  "move-to-front": "move-to-front", "force-start": "force-start",
};

export function taskRouteAction(id: TaskActionId): TaskAction | undefined {
  return routeActions[id];
}

/** The request of an action that changes the task at once, or undefined when the action opens a dialog or acts in the browser. */
export function taskActionRequest(task: Pick<Task, "id" | "status" | "archivedAt">, id: TaskActionId): (() => Promise<Task>) | undefined {
  if (id === "backlog") return backlogMode(task) === "disarm" ? () => runTaskAction(task.id, "disarm") : undefined;
  if (id === "fix-ci") return () => addTaskNote(task.id, "Fix the failing pull request checks.");
  if (id === "publish") return () => continueTaskDelivery(task.id, "pull_request_ready");
  if (id === "merge") return () => continueTaskDelivery(task.id, "merged");
  const action = routeActions[id];
  return action ? () => runTaskAction(task.id, action) : undefined;
}

/** The message when an action fails without its own message. */
export function taskActionFailure(id: TaskActionId): string {
  if (id === "fix-ci" || id === "publish" || id === "merge") return "Suplex could not update the task.";
  if (id === "duplicate") return "The task could not be copied.";
  if (id === "rename") return "The task could not be renamed.";
  return "The action failed";
}

export function copyTaskUrl(task: Pick<Task, "id" | "issueKey" | "companyId">): Promise<boolean> {
  return copyToClipboard(window.location.origin + taskPath(task), "Copied the task URL to clipboard");
}

export function openPullRequest(task: Pick<Task, "pullRequest">): void {
  if (task.pullRequest) window.open(task.pullRequest.url, "_blank", "noreferrer");
}

/** The task list for the archived task page; null for any other page. The archive can finish after you leave the task. */
export function archivedTaskListPath(task: Pick<Task, "id" | "issueKey">): "/board" | "/tasks" | null {
  const path = window.location.pathname;
  const matches = (base: "/board" | "/tasks"): boolean => {
    const prefix = `${base}/`;
    if (!path.startsWith(prefix)) return false;
    const segment = path.slice(prefix.length);
    if (!segment || segment.includes("/")) return false;
    let decoded = segment;
    try { decoded = decodeURIComponent(segment); } catch { /* compare raw */ }
    return decoded === task.id || Boolean(task.issueKey && decoded.toUpperCase() === task.issueKey.toUpperCase());
  };
  return matches("/board") ? "/board" : matches("/tasks") ? "/tasks" : null;
}
