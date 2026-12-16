// @vitest-environment happy-dom
import { QueryClient, QueryClientProvider, notifyManager } from "@tanstack/react-query";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, test, vi } from "vitest";

const api = vi.hoisted(() => ({ readJson: vi.fn() }));
vi.mock("../lib/api.js", async importOriginal => ({
  ...(await importOriginal<object>()),
  readJsonUnchecked: api.readJson,
}));
vi.mock("../features/tasks/task-work.js", () => ({
  TaskWork: ({ task }: { task: { id: string } }) => <div data-task-work={task.id} />,
}));
vi.mock("../features/tasks/task-chat/live-pane-dock.js", () => ({ LivePaneDock: () => null }));
vi.mock("../features/tasks/task-agent.js", () => ({ TaskAgent: () => null }));
vi.mock("../features/tasks/task-options.js", () => ({ TaskOptions: () => null }));
vi.mock("../features/tasks/issue-picker.js", () => ({ IssuePicker: () => null }));
vi.mock("../shell/application-frame.js", () => ({
  ApplicationFrame: ({ children }: { children: React.ReactNode }) => <div>{children}</div>,
}));
vi.mock("../features/projects/project-details-layout.js", () => ({
  ProjectDetailsLayout: ({ children }: { children: React.ReactNode }) => <div>{children}</div>,
}));
vi.mock("../features/projects/project-repository-connection.js", () => ({
  ProjectRepositoryConnection: () => null,
}));
vi.mock("../features/projects/project-connections.js", () => ({ ProjectConnections: () => null }));
vi.mock("../features/projects/project-company-transfer.js", () => ({
  ProjectCompanyTransfer: () => null,
}));

import type { Task } from "../contracts/tasks.js";
import {
  billingSettingsPath,
  companySettingsPath,
  taskPath,
  withCompany,
  type ApiCompany,
} from "../lib/api.js";
import {
  activeCompanyStorageKey,
  CompanyProvider,
  useCompanyContext,
  type CompanyContextValue,
} from "../shell/company-context.js";
import { TaskDataProvider } from "../features/tasks/task-data.js";
import { TasksView } from "../features/tasks/tasks.js";
import { ProjectDetails } from "../features/projects/project-details.js";

class FakeWebSocket {
  static OPEN = 1;
  static instances: FakeWebSocket[] = [];
  readonly url: string;
  readyState = 1;
  readonly sent: unknown[] = [];
  onopen: (() => void) | null = null;
  onmessage: ((event: MessageEvent) => void) | null = null;
  onclose: ((event: CloseEvent) => void) | null = null;

  constructor(url: string) {
    this.url = url;
    FakeWebSocket.instances.push(this);
  }

  send(data: string): void { this.sent.push(JSON.parse(data)); }
  close(): void { this.readyState = 3; }
  emit(value: unknown): void { this.onmessage?.(new MessageEvent("message", { data: JSON.stringify(value) })); }
}

const company = (id: string, name: string, issueCode: string | null): ApiCompany => ({
  id,
  name,
  status: "active",
  issueCode,
  createdAt: "2026-10-01T00:00:00.000Z",
  plan: "pro",
  access: "edit",
  teamLapsed: false,
});

const profile = {
  profileId: "profile-1",
  provider: "codex",
  model: "gpt-5",
  reasoningLevel: "medium",
  serviceTier: "default",
} as const;

function taskFixture(overrides: Partial<Task> = {}): Task {
  return {
    id: "task_abc123",
    companyId: "company-1",
    projectId: "project-1",
    issueKey: "ACME-42",
    issue: null,
    title: "Clean URL task",
    description: "",
    status: "active",
    deliveryTarget: "pull_request_draft",
    rootProfile: profile,
    workerProfile: profile,
    workflow: "standard",
    advisorProfiles: {},
    workflowState: { version: 1, reviews: [], acceptedDelivery: null, deliveryWait: null, completion: null },
    configuration: {
      repository: "acme/repo",
      repositoryPath: "/repo",
      worktreeRoot: "/worktrees",
      branch: "suplex/acme-42",
      baseBranch: "main",
      baselineSha: "a".repeat(40),
      startingSha: "a".repeat(40),
      setupCommand: "",
      verificationCommand: "",
      runProjectTests: true,
      visualEvidence: "off",
      source: null,
      capturedAt: "2026-10-01T00:00:00.000Z",
    },
    worktree: null,
    pullRequest: null,
    humanQuestion: null,
    blockedBy: [],
    queue: { projectConcurrencyLimited: false, planConcurrencyLimited: false, waitingOn: [] },
    limits: { budgetUsd: 15, maxTurns: 40, admittedTurns: 0 },
    wakeAt: null,
    images: [],
    artifacts: [],
    dependsOn: [],
    createdAt: "2026-10-01T00:00:00.000Z",
    updatedAt: "2026-10-01T00:00:00.000Z",
    statusChangedAt: "2026-10-01T00:00:00.000Z",
    queuePriority: 0,
    archivedAt: null,
    ...overrides,
  };
}

let root: Root | undefined;
let container: HTMLDivElement | undefined;
let client: QueryClient;
let stored: Map<string, string>;
let context: CompanyContextValue | undefined;

function Probe(): null {
  context = useCompanyContext();
  return null;
}

const companies = [
  company("company-1", "Acme", "ACME"),
  company("company-2", "Beta", "BETA"),
];

beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  notifyManager.setScheduler(queueMicrotask);
  FakeWebSocket.instances = [];
  vi.stubGlobal("WebSocket", FakeWebSocket);
  stored = new Map<string, string>();
  vi.stubGlobal("localStorage", {
    getItem: (key: string) => stored.get(key) ?? null,
    setItem: (key: string, value: string) => { stored.set(key, value); },
    removeItem: (key: string) => { stored.delete(key); },
  });
  client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  api.readJson.mockReset();
  context = undefined;
  window.history.replaceState({}, "", "/tasks");
});

afterEach(async () => {
  if (root) await act(async () => { root!.unmount(); });
  root = undefined;
  container?.remove();
  container = undefined;
  client.clear();
  notifyManager.setScheduler(callback => setTimeout(callback, 0));
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

async function mount(node: React.ReactElement): Promise<HTMLDivElement> {
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  await act(async () => { root!.render(node); });
  return container;
}

test("taskPath uses issueKey when present and falls back to id when null or blank", () => {
  expect(taskPath({ id: "task_123", issueKey: "ACME-42" })).toBe("/tasks/ACME-42");
  expect(taskPath({ id: "task_123", issueKey: "ACME-42" }, "/board")).toBe("/board/ACME-42");
  expect(taskPath({ id: "task_123", issueKey: null })).toBe("/tasks/task_123");
  expect(taskPath({ id: "task_123", issueKey: undefined })).toBe("/tasks/task_123");
  expect(taskPath({ id: "task_123", issueKey: "   " })).toBe("/tasks/task_123");
  expect(withCompany("/tasks", "company-1")).toBe("/tasks");
  expect(withCompany("/admin?invite=1", "company-1")).toBe("/admin?invite=1");
  expect(billingSettingsPath("company-1")).toBe("/billing");
  expect(companySettingsPath("company-1")).toBe("/companies/company-1/settings");
});

test("CompanyProvider uses localStorage with clean URLs and honors & strips legacy ?company= while preserving other params and hash", async () => {
  api.readJson.mockImplementation(async (url: string) => {
    if (url === "/api/auth/me") return { user: { id: "user-1", role: "admin" } };
    if (url === "/api/companies") return { companies };
    if (url === "/api/avatars") return { avatars: {} };
    if (url === "/api/billing") return { checked: false };
    throw new Error(`unexpected ${url}`);
  });

  // Explicit legacy ?company=company-2 selects company-2, persists to localStorage, and strips ?company= while preserving ?invite=1 and #section.
  window.history.replaceState({}, "", "/admin?company=company-2&invite=1#section");
  await mount(<CompanyProvider><Probe /></CompanyProvider>);
  expect(context?.currentCompany?.id).toBe("company-2");
  expect(stored.get(activeCompanyStorageKey)).toBe("company-2");
  expect(`${window.location.pathname}${window.location.search}${window.location.hash}`).toBe("/admin?invite=1#section");

  await act(async () => { root!.unmount(); });
  root = undefined;
  container?.remove();

  // Subsequent visit without ?company= restores company-2 from localStorage and never stamps ?company= into the URL.
  window.history.replaceState({}, "", "/tasks");
  await mount(<CompanyProvider><Probe /></CompanyProvider>);
  expect(context?.currentCompany?.id).toBe("company-2");
  expect(`${window.location.pathname}${window.location.search}${window.location.hash}`).toBe("/tasks");

  // Switching companies on a task detail route navigates cleanly to /tasks with no ?company=.
  window.history.replaceState({}, "", "/tasks/BETA-7");
  act(() => { context!.selectCompany("company-1"); });
  expect(context?.currentCompany?.id).toBe("company-1");
  expect(stored.get(activeCompanyStorageKey)).toBe("company-1");
  expect(`${window.location.pathname}${window.location.search}`).toBe("/tasks");
});

test("task detail canonicalizes legacy /tasks/task_... and lowercase /tasks/acme-42 to /tasks/ACME-42 while using canonical task.id for sub-resources", async () => {
  const loaded = taskFixture({ id: "task_legacy_42", companyId: "company-1", issueKey: "ACME-42", title: "Canonical task" });
  api.readJson.mockImplementation(async (url: string) => {
    if (url === "/api/auth/me") return { user: { id: "user-1", role: "admin" } };
    if (url === "/api/companies") return { companies };
    if (url === "/api/avatars") return { avatars: {} };
    if (url === "/api/billing") return { checked: false };
    if (url === "/api/tasks/task_legacy_42" || url === "/api/tasks/acme-42" || url === "/api/tasks/ACME-42") return loaded;
    if (url === "/api/tasks/task_legacy_42/activity") return { setup: { state: "none", exitStatus: null }, sessions: [], turns: [], actions: [], shellPaneId: null };
    if (url.includes("/projects")) return { projects: [] };
    if (url.includes("/tasks")) return { tasks: [] };
    if (url.includes("/task-costs")) return { tasks: [] };
    if (url.includes("/task-agents")) return { tasks: [] };
    return {};
  });

  // 1) Legacy task ID URL with #hash -> canonicalizes to /tasks/ACME-42#notes and fetches /activity with task_legacy_42.
  window.history.replaceState({}, "", "/tasks/task_legacy_42#notes");
  await mount(
    <QueryClientProvider client={client}>
      <CompanyProvider>
        <TaskDataProvider>
          <TasksView />
        </TaskDataProvider>
      </CompanyProvider>
    </QueryClientProvider>,
  );
  await vi.waitFor(() => expect(container!.querySelector("h2")?.textContent).toBe("Canonical task"));
  expect(`${window.location.pathname}${window.location.search}${window.location.hash}`).toBe("/tasks/ACME-42#notes");
  expect(api.readJson.mock.calls.some(([url]) => url === "/api/tasks/task_legacy_42/activity")).toBe(true);
  expect(api.readJson.mock.calls.some(([url]) => url === "/api/tasks/ACME-42/activity")).toBe(false);

  // Live sync openTask push updates the open task even after canonicalization.
  const pushed = { ...loaded, title: "Updated via sync", updatedAt: "2026-10-02T00:00:00.000Z" };
  await act(async () => {
    FakeWebSocket.instances[0]?.emit({ type: "openTask", taskId: "task_legacy_42", task: pushed });
  });
  await vi.waitFor(() => expect(container!.querySelector("h2")?.textContent).toBe("Updated via sync"));

  await act(async () => { root!.unmount(); });
  root = undefined;
  container?.remove();
  client.clear();

  // 2) Lowercase issue key URL -> canonicalizes to uppercase /tasks/ACME-42.
  window.history.replaceState({}, "", "/tasks/acme-42");
  await mount(
    <QueryClientProvider client={client}>
      <CompanyProvider>
        <TaskDataProvider>
          <TasksView />
        </TaskDataProvider>
      </CompanyProvider>
    </QueryClientProvider>,
  );
  await vi.waitFor(() => expect(container!.querySelector("h2")?.textContent).toBe("Canonical task"));
  expect(`${window.location.pathname}${window.location.search}`).toBe("/tasks/ACME-42");
});

test("opening a task or project from another visible company auto-syncs currentCompany without leaving the detail route", async () => {
  stored.set(activeCompanyStorageKey, "company-1");
  const betaTask = taskFixture({ id: "task_beta_7", companyId: "company-2", projectId: "project-2", issueKey: "BETA-7", title: "Beta task" });
  const betaProject = {
    id: "project-2",
    companyId: "company-2",
    name: "Beta repo",
    repository: "beta/repo",
    repositoryPath: "/beta/repo",
    worktreeRoot: "/beta/worktrees",
    baseBranch: "main",
    setupCommand: "",
    verificationCommand: "",
    rootProfileId: "profile-1",
    workerProfileId: "profile-1",
    altProfileId: "profile-1",
    deliveryDefaults: { deliveryTarget: "pull_request_draft", runProjectTests: true, visualEvidence: "off" },
    providerPolicy: null,
    taskConcurrency: 1,
    repositorySettings: null,
    createdAt: "2026-10-01T00:00:00.000Z",
    updatedAt: "2026-10-01T00:00:00.000Z",
  };
  api.readJson.mockImplementation(async (url: string) => {
    if (url === "/api/auth/me") return { user: { id: "user-1", role: "admin" } };
    if (url === "/api/companies") return { companies };
    if (url === "/api/avatars") return { avatars: {} };
    if (url === "/api/billing") return { checked: false };
    if (url === "/api/tasks/BETA-7") return betaTask;
    if (url === "/api/tasks/task_beta_7/activity") return { setup: { state: "none", exitStatus: null }, sessions: [], turns: [], actions: [], shellPaneId: null };
    if (url === "/api/projects/project-2") return betaProject;
    if (url === "/api/projects/project-2/provider-instances") return { instances: [] };
    if (url === "/api/profiles") return { profiles: [] };
    if (url.includes("/projects")) return { projects: [betaProject] };
    if (url.includes("/tasks")) return { tasks: [] };
    if (url.includes("/task-costs")) return { tasks: [] };
    if (url.includes("/task-agents")) return { tasks: [] };
    return {};
  });

  // Open /tasks/BETA-7 while active company in localStorage is company-1.
  window.history.replaceState({}, "", "/tasks/BETA-7");
  await mount(
    <QueryClientProvider client={client}>
      <CompanyProvider>
        <Probe />
        <TaskDataProvider>
          <TasksView />
        </TaskDataProvider>
      </CompanyProvider>
    </QueryClientProvider>,
  );
  await vi.waitFor(() => expect(container!.querySelector("h2")?.textContent).toBe("Beta task"));
  expect(context?.currentCompany?.id).toBe("company-2");
  expect(stored.get(activeCompanyStorageKey)).toBe("company-2");
  expect(`${window.location.pathname}${window.location.search}`).toBe("/tasks/BETA-7");

  await act(async () => { root!.unmount(); });
  root = undefined;
  container?.remove();
  client.clear();

  // Switch stored active company back to company-1, then open /projects/project-2 directly.
  stored.set(activeCompanyStorageKey, "company-1");
  window.history.replaceState({}, "", "/projects/project-2");
  await mount(
    <QueryClientProvider client={client}>
      <CompanyProvider>
        <Probe />
        <ProjectDetails projectId="project-2" />
      </CompanyProvider>
    </QueryClientProvider>,
  );
  await vi.waitFor(() => expect(context?.currentCompany?.id).toBe("company-2"));
  expect(stored.get(activeCompanyStorageKey)).toBe("company-2");
  expect(`${window.location.pathname}${window.location.search}`).toBe("/projects/project-2");
  expect(container!.textContent).not.toContain("Project not found");
});
