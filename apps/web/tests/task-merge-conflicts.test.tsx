/**
 * @vitest-environment happy-dom
 * @vitest-environment-options { "url": "https://suplex.test/board?company=company-1" }
 */
import { QueryClient, QueryClientProvider, notifyManager } from "@tanstack/react-query";
import { act, type ReactNode } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, expect, test, vi } from "vitest";
import type { PullRequestReference } from "../contracts/generated/PullRequestReference.js";
import type { TaskListTask } from "../contracts/task-responses.js";
import type { Task } from "../contracts/tasks.js";
import type { TaskChecks } from "../features/tasks/lib/task-checks.js";
import { taskListKey, taskObservationKey } from "../features/tasks/lib/task-queries.js";
import { TaskDataProvider } from "../features/tasks/task-data.js";
import { ServerStateProvider } from "../shell/server-state.js";

const state = vi.hoisted(() => ({
  company: { id: "company-1", status: "active", plan: "pro" } as { id: string; status: string; plan: string } | undefined,
  user: { id: "user-1", role: "admin" } as { id: string; role: string } | undefined,
  withCompanyContext: true,
  readJsonUnchecked: vi.fn(),
  syncEmit: (_message: unknown): void => undefined,
  checksOverride: undefined as { checks: TaskChecks | null; error?: string } | undefined,
}));

vi.mock("../lib/api.js", async importOriginal => ({
  ...(await importOriginal<Record<string, unknown>>()),
  readJsonUnchecked: state.readJsonUnchecked,
  withCompany: (path: string) => path,
}));
vi.mock("../shell/company-context.js", () => ({
  useCompanyContext: () => ({ user: state.user, currentCompany: state.company, loading: false, avatars: {} }),
  useOptionalCompanyContext: () => state.withCompanyContext
    ? { user: state.user, currentCompany: state.company, loading: false, avatars: {} }
    : undefined,
}));
vi.mock("../shell/application-frame.js", () => ({ ApplicationFrame: ({ children }: { children: ReactNode }) => children }));
vi.mock("../shell/global-new-task-dialog.js", () => ({ requestNewTask: vi.fn(), useHasProjects: () => true }));
vi.mock("../features/analytics/lib/analytics.js", async importOriginal => ({
  ...(await importOriginal<Record<string, unknown>>()),
  useTaskCosts: () => new Map(),
}));
vi.mock("../features/tasks/task-details.js", () => ({ TaskDetailsPage: ({ task }: { task: Task }) => <h2>{task.title}</h2> }));
vi.mock("../features/tasks/task-options.js", () => ({ TaskOptions: () => null }));
vi.mock("../features/tasks/lib/task-sync-api.js", () => ({
  openTaskSync: (_companyId: string, onMessage: (message: unknown) => void) => {
    state.syncEmit = onMessage;
    return { close: () => undefined, watch: () => undefined };
  },
}));
vi.mock("../features/tasks/lib/task-checks.js", async importOriginal => {
  const actual = await importOriginal<Record<string, unknown>>() as {
    useTaskChecks: (taskId: string | null, refreshKey?: unknown) => { checks: TaskChecks | null; error: string };
  };
  return {
    ...actual,
    useTaskChecks: (taskId: string | null, refreshKey?: unknown) => {
      if (state.checksOverride !== undefined) {
        return { checks: state.checksOverride.checks, error: state.checksOverride.error ?? "" };
      }
      return actual.useTaskChecks(taskId, refreshKey);
    },
  };
});

import { MergeConflictBadge, pullRequestHasMergeConflicts } from "../features/tasks/merge-conflict-badge.js";
import { TaskPullRequestCard } from "../features/tasks/pull-request-card.js";
import { TaskCheckResults } from "../features/tasks/task-check-results.js";
import { TaskWork, type TaskActivity } from "../features/tasks/task-work.js";
import { TaskRow, TasksView } from "../features/tasks/tasks.js";
import { usePullRequestChecks } from "../features/tasks/lib/task-actions.js";

const profile = { profileId: "profile", provider: "opencode", model: "model", reasoningLevel: "medium", serviceTier: "default" } as const;

function pr(overrides: Partial<PullRequestReference> = {}): PullRequestReference {
  return {
    repository: "acme/demo",
    number: 12,
    url: "https://github.com/acme/demo/pull/12",
    headSha: "a".repeat(40),
    state: "open",
    mergedAt: null,
    ...overrides,
  };
}

function makeTask(id: string, title: string, overrides: Partial<Task> = {}): Task {
  return {
    id,
    companyId: "company-1",
    projectId: "project-1",
    issue: null,
    artifacts: [],
    issueKey: null,
    title,
    description: "",
    status: "delivered",
    deliveryTarget: "pull_request_ready",
    rootProfile: profile,
    workerProfile: profile,
    workflow: "standard",
    advisorProfiles: {},
    workflowState: { version: 1, reviews: [], acceptedDelivery: null, deliveryWait: null, completion: null },
    configuration: {
      repository: "acme/demo",
      repositoryPath: "/repo",
      worktreeRoot: "/worktrees",
      branch: id,
      baseBranch: "main",
      baselineSha: "a".repeat(40),
      startingSha: "a".repeat(40),
      setupCommand: "",
      verificationCommand: "",
      runProjectTests: true,
      visualEvidence: "off",
      source: null,
      capturedAt: "2026-09-08T00:00:00.000Z",
    },
    worktree: null,
    pullRequest: null,
    humanQuestion: null,
    blockedBy: [],
    queue: { projectConcurrencyLimited: false, planConcurrencyLimited: false, waitingOn: [] },
    limits: { budgetUsd: 15, maxTurns: 40, admittedTurns: 0 },
    wakeAt: null,
    images: [],
    dependsOn: [],
    createdAt: "2026-09-08T00:00:00.000Z",
    updatedAt: "2026-09-08T00:00:00.000Z",
    statusChangedAt: "2026-09-08T00:00:00.000Z",
    queuePriority: 0,
    archivedAt: null,
    ...overrides,
  };
}

function makeListTask(task: Task): TaskListTask {
  return {
    id: task.id,
    companyId: task.companyId,
    projectId: task.projectId,
    issueKey: task.issueKey,
    title: task.title,
    status: task.status,
    queuePriority: task.queuePriority,
    configuration: { repository: task.configuration.repository, branch: task.configuration.branch },
    pullRequest: task.pullRequest,
    humanQuestion: null,
    blockedBy: task.blockedBy,
    queue: task.queue,
    dependsOn: task.dependsOn,
    createdAt: task.createdAt,
    updatedAt: task.updatedAt,
    statusChangedAt: task.statusChangedAt,
    archivedAt: task.archivedAt,
  };
}

const cleanups: Array<() => void> = [];
function mount(): { container: HTMLElement; rerender: (next: ReactNode) => Promise<void> } {
  const container = document.createElement("div");
  document.body.append(container);
  const root = createRoot(container);
  cleanups.push(() => { root.unmount(); container.remove(); });
  return {
    container,
    rerender: async (next: ReactNode) => {
      await act(async () => { root.render(next); await Promise.resolve(); });
    },
  };
}

beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  notifyManager.setScheduler(queueMicrotask);
  state.company = { id: "company-1", status: "active", plan: "pro" };
  state.user = { id: "user-1", role: "admin" };
  state.withCompanyContext = true;
  state.readJsonUnchecked.mockReset();
  state.checksOverride = undefined;
  window.history.replaceState(null, "", "/board?company=company-1");
});

afterEach(async () => {
  await act(async () => { for (const cleanup of cleanups.splice(0)) cleanup(); });
  notifyManager.setScheduler(callback => setTimeout(callback, 0));
  vi.restoreAllMocks();
});

test("MergeConflictBadge renders shipped amber Badge with warning icon only for open conflicting pull requests", async () => {
  expect(pullRequestHasMergeConflicts(pr({ state: "open", hasMergeConflicts: true }))).toBe(true);
  expect(pullRequestHasMergeConflicts(pr({ state: "open", hasMergeConflicts: false }))).toBe(false);
  expect(pullRequestHasMergeConflicts(pr({ state: "open" }))).toBe(false);
  expect(pullRequestHasMergeConflicts(pr({ state: "merged", hasMergeConflicts: true }))).toBe(false);
  expect(pullRequestHasMergeConflicts(pr({ state: "closed", hasMergeConflicts: true }))).toBe(false);
  expect(pullRequestHasMergeConflicts(null)).toBe(false);

  const view = mount();
  await view.rerender(<MergeConflictBadge pullRequest={pr({ state: "open", hasMergeConflicts: true })} />);
  const badge = view.container.querySelector<HTMLElement>('[data-slot="badge"][aria-label="Merge conflicts"]');
  expect(badge).not.toBeNull();
  expect(badge?.getAttribute("data-variant")).toBe("amber");
  expect(badge?.textContent).toBe("Merge conflicts");
  expect(badge?.querySelector('svg[aria-hidden="true"]')).not.toBeNull();

  for (const nextPr of [
    pr({ state: "open", hasMergeConflicts: false }),
    pr({ state: "merged", hasMergeConflicts: true }),
    pr({ state: "closed", hasMergeConflicts: true }),
    null,
  ]) {
    await view.rerender(<MergeConflictBadge pullRequest={nextPr} />);
    expect(view.container.querySelector('[data-slot="badge"]')).toBeNull();
  }
});

test("/board and /tasks render merge conflicts for open conflicting PRs without issuing /checks requests and sync updates", async () => {
  const tasks = [
    makeTask("task-open-conflict", "Conflicting PR", { status: "active", pullRequest: pr({ number: 1, state: "open", hasMergeConflicts: true }) }),
    makeTask("task-open-clean", "Clean PR", { status: "active", pullRequest: pr({ number: 2, state: "open" }) }),
    makeTask("task-merged", "Merged PR", { status: "delivered", statusChangedAt: new Date().toISOString(), pullRequest: pr({ number: 3, state: "merged", mergedAt: "2026-09-08T00:00:00.000Z", hasMergeConflicts: true }) }),
    makeTask("task-closed", "Closed PR", { status: "cancelled", pullRequest: pr({ number: 4, state: "closed", hasMergeConflicts: true }) }),
  ];
  state.readJsonUnchecked.mockImplementation(async (path: string) =>
    path.endsWith("/projects") ? { projects: [{ id: "project-1", name: "Suplex" }] }
      : path.endsWith("/task-costs") ? { tasks: [] }
        : { tasks: tasks.map(makeListTask) },
  );

  // /board
  const board = mount();
  await board.rerender(<ServerStateProvider><TaskDataProvider><TasksView mode="board" /></TaskDataProvider></ServerStateProvider>);
  const boardBadge = (id: string) => board.container.querySelector(`a[href="/board/${id}"] [aria-label="Merge conflicts"]`);
  expect(boardBadge("task-open-conflict")).not.toBeNull();
  expect(boardBadge("task-open-clean")).toBeNull();
  expect(boardBadge("task-merged")).toBeNull();
  expect(boardBadge("task-closed")).toBeNull();
  expect(state.readJsonUnchecked.mock.calls.filter(([path]) => String(path).endsWith("/checks"))).toEqual([]);

  // Sync frame clears conflict on board card live.
  await act(async () => state.syncEmit({ type: "snapshot", tasks: tasks.map(makeListTask), moves: [], costs: [] }));
  await act(async () => state.syncEmit({
    type: "changes",
    tasks: [makeListTask({ ...tasks[0]!, pullRequest: pr({ number: 1, state: "open" }) })],
    removedTaskIds: [],
  }));
  expect(boardBadge("task-open-conflict")).toBeNull();

  // /tasks list view also renders conflict inside data-task-title without issuing /checks requests.
  window.history.replaceState(null, "", "/tasks?company=company-1");
  const listView = mount();
  await listView.rerender(<ServerStateProvider><TaskDataProvider><TasksView mode="list" /></TaskDataProvider></ServerStateProvider>);
  expect(listView.container.querySelector('a[href="/tasks/task-open-conflict"] [data-task-title] [aria-label="Merge conflicts"]')).not.toBeNull();
  expect(listView.container.querySelector('a[href="/tasks/task-open-clean"] [aria-label="Merge conflicts"]')).toBeNull();
  expect(listView.container.querySelector('a[href="/tasks/task-merged"] [aria-label="Merge conflicts"]')).toBeNull();
  expect(listView.container.querySelector('a[href="/tasks/task-closed"] [aria-label="Merge conflicts"]')).toBeNull();
  expect(state.readJsonUnchecked.mock.calls.filter(([path]) => String(path).endsWith("/checks"))).toEqual([]);

  // /tasks row renders conflict inside data-task-title, outside fixed 3.5rem data-task-pr column.
  const rowView = mount();
  await rowView.rerender(<TaskRow task={makeListTask(tasks[0]!)} project={undefined} cost={undefined} />);
  expect(rowView.container.querySelector('[data-task-title] [aria-label="Merge conflicts"]')).not.toBeNull();
  expect(rowView.container.querySelector('[data-task-pr] [aria-label="Merge conflicts"]')).toBeNull();

  await rowView.rerender(<TaskRow task={makeListTask(tasks[2]!)} project={undefined} cost={undefined} />);
  expect(rowView.container.querySelector('[aria-label="Merge conflicts"]')).toBeNull();
});

test("TaskPullRequestCard shows badge and STE alert with empty runs, uses persisted fallback, and hides on live resolution/merge/close", async () => {
  const openTask = makeTask("task-pr", "Resolve conflicts", {
    pullRequest: pr({ state: "open", hasMergeConflicts: true }),
  });

  // Persisted fallback while checks are unavailable.
  state.checksOverride = { checks: { available: false, runs: [] } };
  const view = mount();
  await view.rerender(<TaskPullRequestCard task={openTask} onChange={() => {}} />);
  expect(view.container.querySelector('[data-slot="badge"][aria-label="Merge conflicts"]')).not.toBeNull();
  const alert = view.container.querySelector('[role="status"][aria-label="Merge conflicts"]');
  expect(alert?.textContent).toContain("Merge conflicts");
  expect(alert?.textContent).toContain("GitHub reports merge conflicts on this pull request. Resolve the conflicts before you merge.");

  // Live checks with empty runs and hasMergeConflicts: true on a task without persisted conflict.
  const unpersistedTask = makeTask("task-pr", "Resolve conflicts", {
    pullRequest: pr({ state: "open" }),
  });
  state.checksOverride = { checks: { available: true, pullRequestState: "ready", runs: [], hasMergeConflicts: true } };
  await view.rerender(<TaskPullRequestCard task={unpersistedTask} onChange={() => {}} />);
  expect(view.container.querySelector('[data-slot="badge"][aria-label="Merge conflicts"]')).not.toBeNull();
  expect(view.container.querySelector('[role="status"][aria-label="Merge conflicts"]')).not.toBeNull();

  // Live resolution immediately hides persisted conflict.
  state.checksOverride = { checks: { available: true, pullRequestState: "ready", runs: [], hasMergeConflicts: false } };
  await view.rerender(<TaskPullRequestCard task={openTask} onChange={() => {}} />);
  expect(view.container.querySelector('[aria-label="Merge conflicts"]')).toBeNull();

  // Merged and closed hide conflict even if flag were set.
  for (const prState of ["merged", "closed"] as const) {
    state.checksOverride = { checks: { available: true, pullRequestState: prState, runs: [], hasMergeConflicts: true } };
    await view.rerender(<TaskPullRequestCard task={openTask} onChange={() => {}} />);
    expect(view.container.querySelector('[aria-label="Merge conflicts"]')).toBeNull();
  }
});

test("TaskCheckResults and Checks tab display merge conflicts even when runs are empty", async () => {
  const resultsView = mount();
  await resultsView.rerender(<TaskCheckResults runs={[]} hasMergeConflicts />);
  expect(resultsView.container.querySelector('[data-slot="badge"][aria-label="Merge conflicts"]')).not.toBeNull();
  expect(resultsView.container.querySelector('[role="status"][aria-label="Merge conflicts"]')?.textContent).toContain("Resolve the conflicts before you merge.");
  expect(resultsView.container.textContent).toContain("GitHub has no checks for this pull request.");

  const workTask = makeTask("task-work", "Work with conflicts", {
    pullRequest: pr({ state: "open", hasMergeConflicts: true }),
  });
  const activity: TaskActivity = { sessions: [], turns: [], setup: { state: "none", exitStatus: null }, actions: [], shellPaneId: null };
  state.readJsonUnchecked.mockImplementation(async (url: string) => {
    if (url.endsWith("/diff/summary")) return { available: false, files: 0 };
    if (url.endsWith("/execution")) return { sessions: [] };
    if (url.endsWith("/timeline")) return { tasks: [], unavailableSessions: 0 };
    return {};
  });
  state.checksOverride = { checks: { available: true, pullRequestState: "ready", runs: [], hasMergeConflicts: true } };
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const workView = mount();
  await workView.rerender(<QueryClientProvider client={client}><TaskWork task={workTask} activity={activity} onChange={() => {}} /></QueryClientProvider>);
  const checksTab = Array.from(workView.container.querySelectorAll<HTMLButtonElement>('[data-slot="tabs-trigger"]')).find(button => button.textContent === "Checks");
  await act(async () => { checksTab?.click(); await Promise.resolve(); });
  expect(workView.container.querySelector('[role="status"][aria-label="Merge conflicts"]')).not.toBeNull();

  // Live clear hides the conflict in Checks tab and shows empty checks message.
  state.checksOverride = { checks: { available: true, pullRequestState: "ready", runs: [], hasMergeConflicts: false } };
  await workView.rerender(<QueryClientProvider client={client}><TaskWork task={workTask} activity={activity} onChange={() => {}} /></QueryClientProvider>);
  expect(workView.container.querySelector('[aria-label="Merge conflicts"]')).toBeNull();
  expect(workView.container.textContent).toContain("GitHub has no checks for this pull request.");
  client.clear();
});

test("usePullRequestChecks syncs detail and active/archived list caches without extra fetches and degrades safely without providers", async () => {
  const baseTask = makeTask("task-sync", "Sync cache", {
    issueKey: "SUP-99",
    pullRequest: pr({ number: 77, state: "open" }),
  });

  function Probe({ task }: { task: Task }) {
    const { checks } = usePullRequestChecks(task);
    return <span data-probe>{checks?.hasMergeConflicts ? "yes" : "no"}</span>;
  }

  // Without QueryClientProvider or CompanyContext, renders safely without throwing.
  state.withCompanyContext = false;
  state.checksOverride = { checks: { available: true, pullRequestState: "ready", runs: [], hasMergeConflicts: true } };
  const standalone = mount();
  await standalone.rerender(<Probe task={baseTask} />);
  expect(standalone.container.querySelector("[data-probe]")?.textContent).toBe("yes");

  // With QueryClientProvider and CompanyContext, syncs detail (id + issueKey) and active + archived lists.
  state.withCompanyContext = true;
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const idKey = [...taskObservationKey("user-1", "company-1", baseTask.id), "task"];
  const issueKey = [...taskObservationKey("user-1", "company-1", "SUP-99"), "task"];
  const activeKey = taskListKey("user-1", "company-1", false);
  const archivedKey = taskListKey("user-1", "company-1", true);
  client.setQueryData<Task>(idKey, baseTask);
  client.setQueryData<Task>(issueKey, baseTask);
  client.setQueryData<TaskListTask[]>(activeKey, [makeListTask(baseTask)]);
  client.setQueryData<TaskListTask[]>(archivedKey, [makeListTask(baseTask)]);

  const withClient = mount();
  await withClient.rerender(<QueryClientProvider client={client}><Probe task={baseTask} /></QueryClientProvider>);
  expect(client.getQueryData<Task>(idKey)?.pullRequest?.hasMergeConflicts).toBe(true);
  expect(client.getQueryData<Task>(issueKey)?.pullRequest?.hasMergeConflicts).toBe(true);
  expect(client.getQueryData<TaskListTask[]>(activeKey)?.[0]?.pullRequest?.hasMergeConflicts).toBe(true);
  expect(client.getQueryData<TaskListTask[]>(archivedKey)?.[0]?.pullRequest?.hasMergeConflicts).toBe(true);
  expect(state.readJsonUnchecked).not.toHaveBeenCalled();

  // Live clear removes hasMergeConflicts from every cache entry.
  state.checksOverride = { checks: { available: true, pullRequestState: "ready", runs: [], hasMergeConflicts: false } };
  await withClient.rerender(<QueryClientProvider client={client}><Probe task={baseTask} /></QueryClientProvider>);
  expect(client.getQueryData<Task>(idKey)?.pullRequest?.hasMergeConflicts).toBeUndefined();
  expect(client.getQueryData<Task>(issueKey)?.pullRequest?.hasMergeConflicts).toBeUndefined();
  expect(client.getQueryData<TaskListTask[]>(activeKey)?.[0]?.pullRequest?.hasMergeConflicts).toBeUndefined();
  expect(client.getQueryData<TaskListTask[]>(archivedKey)?.[0]?.pullRequest?.hasMergeConflicts).toBeUndefined();
  expect(state.readJsonUnchecked).not.toHaveBeenCalled();
  client.clear();
});
