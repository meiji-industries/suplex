// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, test, vi } from "vitest";
import type { Task } from "../contracts/tasks.js";
import type { TaskActivity } from "../features/tasks/task-work.js";

const api = vi.hoisted(() => ({
  user: { id: "user-1", role: "admin" as "admin" | "member" },
  readJsonUnchecked: vi.fn(),
  withCompany: (path: string) => path,
}));
vi.mock("../lib/api.js", async importOriginal => ({ ...(await importOriginal<Record<string, unknown>>()), readJsonUnchecked: api.readJsonUnchecked, withCompany: api.withCompany }));
vi.mock("../shell/company-context.js", () => ({
  useOptionalCompanyContext: () => ({ user: api.user }),
  useCompanyContext: () => ({ user: api.user }),
}));
vi.mock("../features/tasks/task-chat/live-pane-terminal.js", () => ({
  PaneTerminal: (props: { path: string; paneId: string; label: string }) => <div data-pane-terminal={props.path} data-pane-id={props.paneId} aria-label={props.label} />,
}));

import { ProviderReconnectDialog, type ProviderReconnectTarget } from "../features/settings/provider-reconnect-dialog.js";
import { TaskQuestion } from "../features/tasks/task-question.js";
import { legacyProviderAuthFromActivity, ProviderDisconnectedAlert } from "../features/tasks/task-health.js";

let container: HTMLDivElement;
let root: Root;

beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  vi.useFakeTimers();
  api.user = { id: "user-1", role: "admin" };
  api.readJsonUnchecked.mockReset();
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});

afterEach(async () => {
  vi.useRealTimers();
  await act(async () => { root.unmount(); });
  container.remove();
  document.body.replaceChildren();
});

const flush = async () => { await act(async () => { await Promise.resolve(); await Promise.resolve(); }); };

test("ProviderReconnectDialog opens a sign-in terminal, polls status, and closes cleanly on Retry and continue", async () => {
  let status: "not-connected" | "connected" = "not-connected";
  api.readJsonUnchecked.mockImplementation(async (url: string, init?: RequestInit) => {
    if (init?.method === "POST" && url === "/api/admin/providers/claude-code/login") return { paneId: "pane-auth-1" };
    if (url === "/api/admin/providers/claude-code/connection") return { status, summary: status === "connected" ? "Signed in" : "Not signed in", loginCommand: "claude auth login" };
    if (init?.method === "DELETE") return {};
    return {};
  });
  const onOpenChange = vi.fn();
  const onReconnected = vi.fn();
  const onContinue = vi.fn().mockResolvedValue(undefined);
  const target: ProviderReconnectTarget = {
    provider: "claude-code",
    label: "Claude Code",
    summary: "Failed to authenticate: this login reached its time limit",
    authFailed: true,
  };

  await act(async () => {
    root.render(<ProviderReconnectDialog target={target} onOpenChange={onOpenChange} onReconnected={onReconnected} onContinue={onContinue} />);
  });
  await flush();

  expect(api.readJsonUnchecked).toHaveBeenCalledWith("/api/admin/providers/claude-code/login", { method: "POST" });
  expect(api.readJsonUnchecked).toHaveBeenCalledWith("/api/admin/providers/claude-code/connection");
  expect(document.body.querySelector<HTMLElement>("[data-pane-terminal]")?.dataset.paneTerminal).toBe("/api/admin/provider-login/pane-auth-1/terminal");
  expect(document.body.querySelector('[data-provider-reconnect-status="not-connected"]')).not.toBeNull();
  expect(document.body.textContent).toContain("claude auth login");

  // Retry and continue is never gated on connection status.
  const retryButton = Array.from(document.body.querySelectorAll("button")).find(button => button.textContent?.includes("Retry and continue"));
  expect(retryButton?.disabled).toBe(false);

  // Poll observes sign-in completion.
  status = "connected";
  await act(async () => { await vi.advanceTimersByTimeAsync(3_100); });
  expect(document.body.querySelector('[data-provider-reconnect-status="connected"]')).not.toBeNull();

  await act(async () => { retryButton!.click(); });
  await flush();
  expect(api.readJsonUnchecked).toHaveBeenCalledWith("/api/admin/provider-login/pane-auth-1", { method: "DELETE" });
  expect(onReconnected).toHaveBeenCalled();
  expect(onContinue).toHaveBeenCalled();
  expect(onOpenChange).toHaveBeenCalledWith(false);
});

test("ProviderReconnectDialog targets provider instances and does not prematurely claim Connected for expired OAuth tokens", async () => {
  api.readJsonUnchecked.mockImplementation(async (url: string, init?: RequestInit) => {
    if (init?.method === "POST" && url === "/api/admin/provider-instances/instance_work/login") return { paneId: "pane-inst-1" };
    if (url === "/api/admin/provider-instances/instance_work/connection") return { status: "connected", summary: "Signed in. Model access is not tested.", loginCommand: "claude auth login" };
    if (init?.method === "DELETE") return {};
    return {};
  });
  const target: ProviderReconnectTarget = {
    provider: "claude-code",
    providerInstanceId: "instance_work",
    label: "Work",
    summary: "Failed to authenticate: this login reached its time limit",
    authFailed: true,
  };

  await act(async () => {
    root.render(<ProviderReconnectDialog target={target} onOpenChange={() => undefined} />);
  });
  await flush();

  expect(api.readJsonUnchecked).toHaveBeenCalledWith("/api/admin/provider-instances/instance_work/login", { method: "POST" });
  expect(api.readJsonUnchecked).toHaveBeenCalledWith("/api/admin/provider-instances/instance_work/connection");
  // Even though claude auth status returned connected initially, authFailed keeps "Sign-in necessary" until re-checked.
  expect(document.body.querySelector('[data-provider-reconnect-status="not-connected"]')?.textContent).toContain("Sign-in necessary");

  const checkButton = Array.from(document.body.querySelectorAll("button")).find(button => button.textContent?.includes("Check status"));
  await act(async () => { checkButton!.click(); });
  await flush();
  expect(document.body.querySelector('[data-provider-reconnect-status="connected"]')).not.toBeNull();
});

test("ProviderReconnectDialog guides non-admin members without calling admin routes", async () => {
  api.user = { id: "user-2", role: "member" };
  const target: ProviderReconnectTarget = { provider: "claude-code", label: "Claude Code", authFailed: true };

  await act(async () => {
    root.render(<ProviderReconnectDialog target={target} onOpenChange={() => undefined} />);
  });
  await flush();

  expect(api.readJsonUnchecked).not.toHaveBeenCalled();
  expect(document.body.textContent).toContain("Ask a Suplex administrator to sign in to Claude Code on this host.");
});

test("TaskQuestion renders prominent provider sign-in actions and opens the reconnect dialog", async () => {
  api.readJsonUnchecked.mockImplementation(async (url: string, init?: RequestInit) => {
    if (init?.method === "POST" && url.endsWith("/login")) return { paneId: "pane-q-1" };
    if (url.endsWith("/connection")) return { status: "not-connected", summary: "Not signed in", loginCommand: "claude auth login" };
    return {};
  });
  const onAnswer = vi.fn().mockResolvedValue(undefined);
  const question: NonNullable<Task["humanQuestion"]> = {
    kind: "question",
    id: "q-auth-1",
    text: "Claude Code is not signed in. Suplex paused the Coordinator turn. Sign in to Claude Code, then retry the task.",
    options: [],
    requiresCommandCleanup: false,
    providerAuth: {
      provider: "claude-code",
      label: "Claude Code",
      agentRole: "Coordinator",
      summary: "Failed to authenticate: this login reached its time limit and cannot be renewed.",
    },
  };

  await act(async () => {
    root.render(<TaskQuestion question={question} busy={false} onAnswer={onAnswer} onLimitDecision={async () => undefined} />);
  });

  expect(container.querySelector("[data-provider-auth-question]")).not.toBeNull();
  expect(container.textContent).toContain("Claude Code is not signed in");
  expect(container.textContent).toContain("Failed to authenticate: this login reached its time limit");

  const signInButton = Array.from(container.querySelectorAll("button")).find(button => button.textContent === "Sign in to Claude Code");
  expect(signInButton).not.toBeNull();
  await act(async () => { signInButton!.click(); });
  await flush();
  expect(document.body.querySelector("[data-provider-reconnect-dialog]")).not.toBeNull();

  // Direct Retry and continue works without typing in a free-text box.
  const retryButton = Array.from(container.querySelectorAll("button")).find(button => button.textContent === "Retry and continue");
  await act(async () => { retryButton!.click(); });
  expect(onAnswer).toHaveBeenCalledWith({
    answer: "Claude Code is signed in. Retry the turn and continue.",
    confirmCommandsStopped: false,
  });
});

test("ProviderDisconnectedAlert renders a prominent alert and triggers reconnect", async () => {
  const onReconnect = vi.fn();
  await act(async () => {
    root.render(<ProviderDisconnectedAlert providers={[{ provider: "claude-code", status: "not-connected", summary: "Claude Code is not signed in", observedAt: "2026-10-20T12:00:00.000Z" }]} onReconnect={onReconnect} />);
  });
  expect(container.querySelector("[data-provider-disconnected-alert]")).not.toBeNull();
  const button = Array.from(container.querySelectorAll("button")).find(item => item.textContent === "Sign in to Claude Code");
  expect(button).not.toBeNull();
  await act(async () => { button!.click(); });
  expect(onReconnect).toHaveBeenCalledTimes(1);
});

test("legacyProviderAuthFromActivity detects expired login on pre-existing paused tasks", () => {
  const task = {
    status: "waiting_human",
    rootProfile: { profileId: "p1", provider: "claude-code", model: "opus", reasoningLevel: "high", serviceTier: "default" },
    workerProfile: { profileId: "p2", provider: "claude-code", model: "opus", reasoningLevel: "high", serviceTier: "default" },
    advisorProfiles: {},
    humanQuestion: {
      kind: "question",
      id: "q-legacy",
      text: "The agent stopped the Coordinator turn (error). native_error Can you resolve the failure and continue?",
      options: [],
      requiresCommandCleanup: false,
    },
  } as unknown as Task;
  const activity = {
    setup: { state: "none", exitStatus: null },
    sessions: [{ id: "sess-1", kind: "root", advisorRole: null, label: "Coordinator", profileId: "p1", harness: "claude-code", generation: 1, nativeSessionId: "n1", paneId: null, current: true }],
    turns: [{
      id: "turn-1",
      sessionId: "sess-1",
      prompt: "Start",
      status: "completed",
      promptedAt: "2026-10-20T12:00:00.000Z",
      completedAt: "2026-10-20T12:00:17.000Z",
      result: JSON.stringify({ state: "error", reason: "native_error", text: "Failed to authenticate: this login reached its time limit and cannot be renewed. Run claude auth login to sign in again" }),
      assignment: null,
    }],
    actions: [],
    shellPaneId: null,
  } as unknown as TaskActivity;

  const detected = legacyProviderAuthFromActivity(task, activity);
  expect(detected).toEqual({
    provider: "claude-code",
    label: "Claude Code",
    agentRole: "Coordinator",
    summary: "Failed to authenticate: this login reached its time limit and cannot be renewed. Run claude auth login to sign in again",
  });
});
