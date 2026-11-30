// @vitest-environment happy-dom
import { act, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, expect, test, vi } from "vitest";
import { toast } from "sonner";
import type { Task } from "../contracts/tasks.js";
import type { TaskChecks } from "../features/tasks/lib/task-checks.js";
import { AppSidebar } from "../shell/navigation.js";
import { useCommandMenuActions, type CommandMenuAction } from "../shell/command-menu-actions.js";
import { Archive } from "lucide-react";
import { ArchiveTaskDialog } from "../features/tasks/archive-task-dialog.js";
import { NewTaskDialog } from "../features/tasks/new-task-dialog.js";
import { addTaskNote, continueTaskDelivery, getTask, renameTask, runTaskAction } from "../features/tasks/lib/task-api.js";
import { copyToClipboard } from "../lib/clipboard.js";
import { updateTaskCache } from "../features/tasks/task-data.js";

const state = vi.hoisted(() => ({ checks: null as TaskChecks | null, navigate: vi.fn<(href: string) => void>() }));

vi.mock("sonner", () => ({ toast: { success: vi.fn(), error: vi.fn() } }));
vi.mock("../components/ui/sidebar.js", async () => {
  const React = await import("react");
  const box = ({ children }: { children?: ReactNode }) => React.createElement("div", null, children);
  return {
    Sidebar: box, SidebarContent: box, SidebarFooter: box, SidebarGroup: box, SidebarGroupContent: box, SidebarHeader: box, SidebarMenu: box, SidebarMenuItem: box,
    SidebarMenuButton: ({ render, children }: { render?: ReactNode; children?: ReactNode }) => React.createElement("div", null, render ?? children),
    SidebarTrigger: () => null,
    useSidebar: () => ({ isMobile: false, setOpenMobile: () => undefined }),
  };
});
vi.mock("../shell/navigation-state.js", () => ({ navigate: state.navigate }));
vi.mock("../shell/company-context.js", () => ({
  useOptionalCompanyContext: () => ({ user: { id: "user-a", role: "admin", displayName: "Ada", username: "ada", avatarSeed: null }, currentCompany: { id: "company-a", status: "active" } }),
}));
vi.mock("../shell/experiments-api.js", () => ({ useExperiments: () => undefined }));
vi.mock("../shell/global-new-task-dialog.js", () => ({ requestNewTask: () => undefined, useHasProjects: () => true }));
vi.mock("../shell/company-switcher.js", () => ({ CompanySwitcher: () => null }));
vi.mock("../shell/server-state.js", () => ({ useSignOut: () => async () => undefined }));
vi.mock("../features/tasks/recent-tasks.js", () => ({ RecentTasks: () => null }));
vi.mock("../components/app/system-health.js", () => ({ SystemHealthIndicator: () => null }));
vi.mock("../components/app/entity-avatar.js", () => ({ EntityAvatar: () => null }));
vi.mock("../features/tasks/archive-task-dialog.js", () => ({ ArchiveTaskDialog: vi.fn(() => null) }));
vi.mock("../features/tasks/new-task-dialog.js", () => ({ NewTaskDialog: vi.fn(() => null) }));
vi.mock("../features/tasks/task-data.js", () => ({ updateTaskCache: vi.fn(async () => undefined) }));
vi.mock("../lib/clipboard.js", () => ({ copyToClipboard: vi.fn(async () => true) }));
vi.mock("../features/tasks/lib/duplicate-task-prefill.js", async importOriginal => ({ ...await importOriginal<object>(), duplicateTaskDraft: vi.fn(async (task: Task) => ({ projectId: task.projectId, title: `${task.title} 2`, description: "" })) }));
vi.mock("../features/tasks/lib/task-checks.js", async importOriginal => ({ ...await importOriginal<object>(), useTaskChecks: (taskId: string | null) => ({ checks: taskId ? state.checks : null, error: "" }) }));
vi.mock("../features/tasks/lib/task-api.js", async importOriginal => ({
  ...await importOriginal<object>(),
  getTask: vi.fn(), runTaskAction: vi.fn(), renameTask: vi.fn(), addTaskNote: vi.fn(), continueTaskDelivery: vi.fn(),
}));

const profile: Task["rootProfile"] = { profileId: "profile", provider: "opencode", model: "model", reasoningLevel: "medium", serviceTier: "default" };
function taskFixture(overrides: Partial<Task> = {}): Task {
  return {
    id: "task-url", title: "Current work", companyId: "company/a&b", projectId: "project", issueKey: null, issue: null, artifacts: [], description: "", status: "backlog", deliveryTarget: "pull_request_draft",
    rootProfile: profile, workerProfile: profile, workflow: "standard", advisorProfiles: {}, workflowState: { version: 1, reviews: [], acceptedDelivery: null, deliveryWait: null, completion: null },
    configuration: { repository: "owner/repo", repositoryPath: "/repo", worktreeRoot: "/worktrees", branch: "task-url", baseBranch: "main", baselineSha: "a".repeat(40), startingSha: "a".repeat(40), setupCommand: "", verificationCommand: "", runProjectTests: true, visualEvidence: "off", source: null, capturedAt: "2026-09-08T00:00:00.000Z" },
    worktree: null, pullRequest: null, humanQuestion: null, blockedBy: [], queue: { projectConcurrencyLimited: false, planConcurrencyLimited: false, waitingOn: [] }, limits: { budgetUsd: 15, maxTurns: 40, admittedTurns: 0 }, wakeAt: null, images: [], dependsOn: [],
    createdAt: "2026-09-08T00:00:00.000Z", updatedAt: "2026-09-08T00:00:00.000Z", statusChangedAt: "2026-09-08T00:00:00.000Z", queuePriority: 0, archivedAt: null,
    ...overrides,
  };
}
const waitingOn: Task["queue"]["waitingOn"] = [{ kind: "task", id: "blocker", title: "Prerequisite", status: "backlog", deliveryTarget: "pull_request_draft", reason: "prerequisite_not_started", summary: "Prerequisite. Start it to unblock this task." }];
const pullRequest: NonNullable<Task["pullRequest"]> = { repository: "owner/repo", number: 7, url: "https://github.com/owner/repo/pull/7", headSha: "b".repeat(40), state: "open", mergedAt: null };
const failingChecks = { available: true, pullRequestState: "draft", runs: [{ name: "test", status: "failing", url: null }], mergeBlocks: [] } as unknown as TaskChecks;

let root: Root | undefined;
let client: QueryClient;
beforeEach(() => {
  vi.clearAllMocks();
  state.checks = null;
  client = new QueryClient();
  vi.mocked(runTaskAction).mockImplementation(async (id, action) => taskFixture({ id, title: `after ${action}` }));
  window.history.replaceState({}, "", "/tasks");
});
afterEach(() => { act(() => root?.unmount()); root = undefined; document.body.replaceChildren(); });

async function mount(content?: ReactNode): Promise<void> {
  const container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  await act(async () => { root!.render(<QueryClientProvider client={client}><AppSidebar />{content}</QueryClientProvider>); });
}

async function openMenu(): Promise<void> {
  await act(async () => { window.dispatchEvent(new Event("suplex:command-menu")); });
  await act(async () => { await Promise.resolve(); });
}

const menu = (): HTMLElement | null => document.querySelector<HTMLElement>("[role=dialog]");
const taskGroup = (): HTMLElement | null => document.querySelector<HTMLElement>('[role=group][aria-label="Current task"]');
const taskLabels = (): string[] => Array.from(taskGroup()?.querySelectorAll("button") ?? []).map(button => button.textContent ?? "");
const entry = (label: string): HTMLButtonElement => Array.from(taskGroup()!.querySelectorAll("button")).find(button => button.textContent === label)!;

async function openFor(task: Task): Promise<void> {
  vi.mocked(getTask).mockResolvedValue(task);
  window.history.replaceState({}, "", `/tasks/${task.id}?company=company%2Fa%26b`);
  await mount();
  await openMenu();
}

async function choose(label: string): Promise<void> {
  await act(async () => entry(label).click());
  await act(async () => { await Promise.resolve(); });
}

test("without a current task the menu lists no task action and keeps its entries", async () => {
  await mount(<a data-shortcut-item href="/tasks/other">Row</a>);
  await openMenu();
  expect(getTask).not.toHaveBeenCalled();
  expect(taskGroup()).toBeNull();
  const text = menu()!.textContent!;
  for (const label of ["New task", "Tasks", "Board", "Settings", "Keyboard shortcuts"]) expect(text).toContain(label);
  expect(text).not.toContain("Archive task");
});

test.each([
  ["a backlog task", taskFixture(), ["Edit task", "Start task", "Copy task URL", "Refresh", "Rename", "Duplicate", "Cancel task", "Archive task"]],
  ["a backlog task with prerequisites", taskFixture({ queue: { projectConcurrencyLimited: false, planConcurrencyLimited: false, waitingOn } }), ["Edit task", "Queue task", "Copy task URL", "Refresh", "Rename", "Duplicate", "Cancel task", "Archive task"]],
  ["a queued task", taskFixture({ status: "queued" }), ["Edit task", "Move to front", "Send to backlog", "Start anyway", "Copy task URL", "Refresh", "Rename", "Duplicate", "Cancel task", "Archive task"]],
  ["an archived task", taskFixture({ archivedAt: "2026-10-07T00:00:00.000Z" }), ["Copy task URL", "Refresh", "Rename", "Duplicate", "Cancel task", "Send to backlog", "Open from archive"]],
  ["an active task", taskFixture({ status: "active" }), ["Copy task URL", "Refresh", "Rename", "Duplicate", "Cancel task", "Send to backlog"]],
  ["a cancelled task", taskFixture({ status: "cancelled" }), ["Copy task URL", "Refresh", "Rename", "Duplicate", "Send to backlog", "Archive task"]],
])("the menu lists the task page actions of %s", async (_name, task, labels) => {
  await openFor(task);
  expect(getTask).toHaveBeenCalledWith("task-url", expect.any(AbortSignal));
  expect(taskGroup()!.textContent).toContain("Current work");
  expect(taskLabels()).toEqual(labels);
});

test("a delivered task with a pull request lists the pull request card actions under its conditions", async () => {
  state.checks = failingChecks;
  await openFor(taskFixture({ status: "delivered", pullRequest }));
  expect(taskLabels()).toEqual(["Fix CI", "Publish for review", "Continue to merge", "Open pull request on GitHub", "Copy task URL", "Refresh", "Rename", "Duplicate", "Archive task"]);

  act(() => root?.unmount());
  state.checks = { ...failingChecks, pullRequestState: "merged" } as TaskChecks;
  await openFor(taskFixture({ status: "delivered", pullRequest }));
  expect(taskLabels()).toEqual(["Open pull request on GitHub", "Copy task URL", "Refresh", "Rename", "Duplicate", "Archive task"]);
});

test("the focused row or board card is the current task on a list", async () => {
  vi.mocked(getTask).mockResolvedValue(taskFixture({ id: "row-task" }));
  await mount(<a data-shortcut-item href="/board/row-task?company=company-a">Row</a>);
  document.querySelector<HTMLAnchorElement>("[data-shortcut-item]")!.focus();
  await openMenu();
  expect(getTask).toHaveBeenCalledWith("row-task", expect.any(AbortSignal));
  expect(taskLabels()).toContain("Archive task");
});

test("the open board task is the current task", async () => {
  vi.mocked(getTask).mockResolvedValue(taskFixture());
  window.history.replaceState({}, "", "/board/task-url");
  await mount();
  await openMenu();
  expect(getTask).toHaveBeenCalledWith("task-url", expect.any(AbortSignal));
});

test("a failed task read shows no task action and keeps the menu", async () => {
  vi.mocked(getTask).mockRejectedValue(new Error("not found"));
  window.history.replaceState({}, "", "/tasks/task-url");
  await mount();
  await openMenu();
  expect(taskGroup()).toBeNull();
  expect(menu()!.textContent).toContain("New task");
  expect(toast.error).not.toHaveBeenCalled();
});

test("the search filters the task actions", async () => {
  await openFor(taskFixture());
  const input = document.querySelector<HTMLInputElement>('[aria-label="Search Suplex"]')!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input, "archive");
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
  expect(taskLabels()).toEqual(["Archive task"]);
});

test("Archive task and Send to backlog of active work open the confirmation dialog and call no task route", async () => {
  await openFor(taskFixture({ status: "active" }));
  await choose("Send to backlog");
  expect(menu()).toBeNull();
  expect(vi.mocked(ArchiveTaskDialog).mock.lastCall![0]).toMatchObject({ kind: "backlog", open: true });
  expect(runTaskAction).not.toHaveBeenCalled();

  act(() => root?.unmount());
  await openFor(taskFixture());
  await choose("Archive task");
  const archive = vi.mocked(ArchiveTaskDialog).mock.calls.findLast(([props]) => props.kind === undefined)![0];
  expect(archive.open).toBe(true);
  expect(runTaskAction).not.toHaveBeenCalled();
  // The archive returns to the list from the archived task page, as the task options do.
  act(() => archive.onArchived(taskFixture({ archivedAt: "2026-10-07T00:00:00.000Z" })));
  expect(state.navigate).toHaveBeenCalledWith("/tasks?company=company%2Fa%26b");
});

test.each([
  [taskFixture(), "Refresh", "refresh"],
  [taskFixture(), "Cancel task", "cancel"],
  [taskFixture(), "Start task", "start"],
  [taskFixture({ queue: { projectConcurrencyLimited: false, planConcurrencyLimited: false, waitingOn } }), "Queue task", "start"],
  [taskFixture({ status: "queued" }), "Move to front", "move-to-front"],
  [taskFixture({ status: "queued" }), "Start anyway", "force-start"],
  [taskFixture({ status: "queued" }), "Send to backlog", "disarm"],
  [taskFixture({ archivedAt: "2026-10-07T00:00:00.000Z" }), "Open from archive", "unarchive"],
] as const)("%#: %s sends the task route action %s", async (task, label, action) => {
  await openFor(task);
  await choose(label);
  expect(menu()).toBeNull();
  expect(runTaskAction).toHaveBeenCalledExactlyOnceWith("task-url", action);
  expect(updateTaskCache).toHaveBeenCalledWith(client, "user-a", expect.objectContaining({ title: `after ${action}` }));
  expect(vi.mocked(ArchiveTaskDialog).mock.lastCall![0].open).toBe(false);
});

test("a failed action shows its error", async () => {
  vi.mocked(runTaskAction).mockRejectedValue(new Error("The task is busy"));
  await openFor(taskFixture());
  await choose("Refresh");
  expect(toast.error).toHaveBeenCalledWith("The task is busy");
});

test("Copy task URL copies the same URL with the same message as the task options", async () => {
  await openFor(taskFixture());
  await choose("Copy task URL");
  expect(copyToClipboard).toHaveBeenCalledExactlyOnceWith(`${window.location.origin}/tasks/task-url?company=company%2Fa%26b`, "Copied the task URL to clipboard");
});

test("Rename, Duplicate, and Edit task open the task dialogs after the menu closes", async () => {
  vi.mocked(renameTask).mockResolvedValue(taskFixture({ title: "New title" }));
  await openFor(taskFixture());
  await choose("Rename");
  expect(menu()?.textContent).toContain("Rename task");
  const title = document.querySelector<HTMLInputElement>('[aria-label="Task title"]')!;
  expect(title.value).toBe("Current work");
  await act(async () => title.form!.requestSubmit());
  expect(renameTask).toHaveBeenCalledExactlyOnceWith("task-url", "Current work");

  await openMenu();
  await choose("Duplicate");
  expect(vi.mocked(NewTaskDialog).mock.lastCall![0]).toMatchObject({ open: true, companyId: "company/a&b", initialDraft: { title: "Current work 2" } });
  expect(vi.mocked(NewTaskDialog).mock.lastCall![0].editTask).toBeUndefined();

  act(() => root?.unmount());
  vi.mocked(NewTaskDialog).mockClear();
  await openFor(taskFixture());
  await choose("Edit task");
  expect(vi.mocked(NewTaskDialog).mock.lastCall![0]).toMatchObject({ open: true, editTask: { id: "task-url" }, initialDraft: { title: "Current work" } });
});

test("the pull request actions make the same requests as the pull request card", async () => {
  state.checks = failingChecks;
  const open = vi.spyOn(window, "open").mockReturnValue(null);
  vi.mocked(addTaskNote).mockResolvedValue(taskFixture());
  vi.mocked(continueTaskDelivery).mockResolvedValue(taskFixture());
  await openFor(taskFixture({ status: "delivered", pullRequest }));
  await choose("Fix CI");
  expect(addTaskNote).toHaveBeenCalledExactlyOnceWith("task-url", "Fix the failing pull request checks.");
  for (const [label, target] of [["Publish for review", "pull_request_ready"], ["Continue to merge", "merged"]] as const) {
    await openMenu();
    await choose(label);
    expect(continueTaskDelivery).toHaveBeenLastCalledWith("task-url", target);
  }
  await openMenu();
  await choose("Open pull request on GitHub");
  expect(open).toHaveBeenCalledExactlyOnceWith(pullRequest.url, "_blank", "noreferrer");
});

function ViewWithActions({ actions }: { actions: readonly CommandMenuAction[] }): null {
  useCommandMenuActions(actions);
  return null;
}

test("the actions of the open view and of the current task show together", async () => {
  const run = vi.fn();
  vi.mocked(getTask).mockResolvedValue(taskFixture());
  window.history.replaceState({}, "", "/tasks/task-url");
  await mount(<ViewWithActions actions={[{ id: "view-action", label: "Archive move", icon: Archive, run }]} />);
  await openMenu();
  expect(menu()!.textContent).toContain("Archive move");
  expect(taskLabels()).toContain("Archive task");
  const input = document.querySelector<HTMLInputElement>('[aria-label="Search Suplex"]')!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input, "archive");
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
  expect(menu()!.textContent).toContain("Archive move");
  expect(taskLabels()).toEqual(["Archive task"]);
});
