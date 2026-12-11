// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, test, vi } from "vitest";
import type { Task } from "../contracts/tasks.js";

const api = vi.hoisted(() => ({
  user: { id: "user-1", role: "admin" as "admin" | "member" },
  isMobile: false,
  readJsonUnchecked: vi.fn(),
  withCompany: (path: string) => path,
}));
vi.mock("../lib/api.js", async importOriginal => ({ ...(await importOriginal<Record<string, unknown>>()), readJsonUnchecked: api.readJsonUnchecked, withCompany: api.withCompany }));
vi.mock("../lib/hooks/use-mobile.js", () => ({
  useIsMobile: () => api.isMobile,
}));
vi.mock("../shell/company-context.js", () => ({
  useOptionalCompanyContext: () => ({ user: api.user }),
  useCompanyContext: () => ({ user: api.user }),
}));
vi.mock("../features/tasks/task-chat/live-pane-terminal.js", () => ({
  PaneTerminal: (props: { path: string; paneId: string; label: string }) => <div data-pane-terminal={props.path} data-pane-id={props.paneId} aria-label={props.label} />,
}));

import { ProviderReconnectDialog, type ProviderReconnectTarget } from "../features/settings/provider-reconnect-dialog.js";
import { TaskQuestion } from "../features/tasks/task-question.js";
import { ProviderDisconnectedAlert } from "../features/tasks/task-health.js";

let container: HTMLDivElement;
let root: Root;

beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  vi.useFakeTimers();
  api.user = { id: "user-1", role: "admin" };
  api.isMobile = false;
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
    if (url === "/api/admin/providers/claude-code/connection") return { status, summary: status === "connected" ? "Signed in" : "Not signed in", runtimeAuthFailed: true, loginCommand: "claude auth login" };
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

  // Poll observes local CLI status, which stays untested after a runtime auth failure.
  status = "connected";
  await act(async () => { await vi.advanceTimersByTimeAsync(3_100); });
  expect(document.body.querySelector('[data-provider-reconnect-status="untested"]')).not.toBeNull();
  expect(retryButton?.disabled).toBe(false);

  await act(async () => { retryButton!.click(); });
  await flush();
  expect(api.readJsonUnchecked).toHaveBeenCalledWith("/api/admin/provider-login/pane-auth-1", { method: "DELETE" });
  expect(onReconnected).toHaveBeenCalled();
  expect(onContinue).toHaveBeenCalled();
  expect(onOpenChange).toHaveBeenCalledWith(false);
});

test("ProviderReconnectDialog targets provider instances and keeps untested status after local probe", async () => {
  api.readJsonUnchecked.mockImplementation(async (url: string, init?: RequestInit) => {
    if (init?.method === "POST" && url === "/api/admin/provider-instances/instance_work/login") return { paneId: "pane-inst-1" };
    if (url === "/api/admin/provider-instances/instance_work/connection") {
      return {
        status: "connected",
        summary: "Signed in. Model access is not tested.",
        runtimeAuthFailed: true,
        loginCommand: "env CLAUDE_CONFIG_DIR='/instances/work' claude auth login",
      };
    }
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
  expect(document.body.textContent).toContain("env CLAUDE_CONFIG_DIR='/instances/work' claude auth login");
  expect(document.body.querySelector('[data-provider-reconnect-status="untested"]')).not.toBeNull();

  const checkButton = Array.from(document.body.querySelectorAll("button")).find(button => button.textContent?.includes("Check the status"));
  await act(async () => { checkButton!.click(); });
  await flush();
  expect(document.body.querySelector('[data-provider-reconnect-status="untested"]')).not.toBeNull();
});

test("ProviderReconnectDialog distinguishes verified connected from untested runtime auth failures", async () => {
  let runtimeAuthFailed = false;
  api.readJsonUnchecked.mockImplementation(async (url: string, init?: RequestInit) => {
    if (init?.method === "POST" && url === "/api/admin/providers/claude-code/login") return { paneId: "pane-verify-1" };
    if (url === "/api/admin/providers/claude-code/connection") {
      return { status: "connected", summary: "Signed in", runtimeAuthFailed, loginCommand: "claude auth login" };
    }
    if (init?.method === "DELETE") return {};
    return {};
  });
  const target: ProviderReconnectTarget = {
    provider: "claude-code",
    label: "Claude Code",
    authFailed: false,
  };

  await act(async () => {
    root.render(<ProviderReconnectDialog target={target} onOpenChange={() => undefined} />);
  });
  await flush();
  expect(document.body.querySelector('[data-provider-reconnect-status="connected"]')).not.toBeNull();

  runtimeAuthFailed = true;
  const checkButton = Array.from(document.body.querySelectorAll("button")).find(button => button.textContent?.includes("Check the status"));
  await act(async () => { checkButton!.click(); });
  await flush();
  expect(document.body.querySelector('[data-provider-reconnect-status="untested"]')).not.toBeNull();
});

test("ProviderReconnectDialog skips the terminal on narrow viewports while still polling status", async () => {
  api.isMobile = true;
  api.readJsonUnchecked.mockImplementation(async (url: string, init?: RequestInit) => {
    if (url === "/api/admin/providers/claude-code/connection") {
      return { status: "not-connected", summary: "Not signed in", runtimeAuthFailed: true, loginCommand: "claude auth login" };
    }
    if (init?.method === "DELETE") return {};
    return {};
  });
  const target: ProviderReconnectTarget = {
    provider: "claude-code",
    label: "Claude Code",
    authFailed: true,
  };

  await act(async () => {
    root.render(<ProviderReconnectDialog target={target} onOpenChange={() => undefined} />);
  });
  await flush();

  expect(api.readJsonUnchecked).not.toHaveBeenCalledWith("/api/admin/providers/claude-code/login", { method: "POST" });
  expect(document.body.querySelector("[data-pane-terminal]")).toBeNull();
  expect(document.body.textContent).toContain("Sign-in terminal is not available on this screen");
  expect(document.body.textContent).toContain("Run on the Suplex host:");
  expect(document.body.textContent).toContain("claude auth login");

  const initialChecks = api.readJsonUnchecked.mock.calls.filter(([url]) => url === "/api/admin/providers/claude-code/connection").length;
  expect(initialChecks).toBe(1);
  await act(async () => { await vi.advanceTimersByTimeAsync(3_100); });
  const afterPollChecks = api.readJsonUnchecked.mock.calls.filter(([url]) => url === "/api/admin/providers/claude-code/connection").length;
  expect(afterPollChecks).toBeGreaterThan(initialChecks);
});

test("ProviderReconnectDialog waits for the previous pane close before opening a new pane", async () => {
  let postCount = 0;
  let resolveDelete!: () => void;
  const deletePromise = new Promise<Record<string, never>>(resolve => {
    resolveDelete = () => resolve({});
  });
  api.readJsonUnchecked.mockImplementation(async (url: string, init?: RequestInit) => {
    if (init?.method === "POST" && url === "/api/admin/providers/claude-code/login") {
      postCount += 1;
      return { paneId: `pane-race-${postCount}` };
    }
    if (url === "/api/admin/providers/claude-code/connection") {
      return { status: "not-connected", summary: "Not signed in", runtimeAuthFailed: true, loginCommand: "claude auth login" };
    }
    if (init?.method === "DELETE" && url === "/api/admin/provider-login/pane-race-1") {
      return deletePromise;
    }
    if (init?.method === "DELETE") return {};
    return {};
  });
  const target: ProviderReconnectTarget = {
    provider: "claude-code",
    label: "Claude Code",
    authFailed: true,
  };

  await act(async () => {
    root.render(<ProviderReconnectDialog target={target} onOpenChange={() => undefined} />);
  });
  await flush();
  expect(postCount).toBe(1);
  expect(document.body.querySelector<HTMLElement>("[data-pane-terminal]")?.dataset.paneId).toBe("pane-race-1");

  await act(async () => {
    root.render(<ProviderReconnectDialog target={null} onOpenChange={() => undefined} />);
  });
  await flush();
  expect(api.readJsonUnchecked).toHaveBeenCalledWith("/api/admin/provider-login/pane-race-1", { method: "DELETE" });

  await act(async () => {
    root.render(<ProviderReconnectDialog target={target} onOpenChange={() => undefined} />);
  });
  await flush();
  expect(postCount).toBe(1);

  resolveDelete();
  await flush();
  expect(postCount).toBe(2);
  expect(document.body.querySelector<HTMLElement>("[data-pane-terminal]")?.dataset.paneId).toBe("pane-race-2");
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
    if (url.endsWith("/connection")) return { status: "not-connected", summary: "Not signed in", runtimeAuthFailed: true, loginCommand: "claude auth login" };
    if (init?.method === "DELETE") return {};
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
