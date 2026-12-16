/** @vitest-environment happy-dom */
import { QueryClient, QueryClientProvider, focusManager, notifyManager } from "@tanstack/react-query";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, test, vi } from "vitest";

import { SystemHealthProvider } from "../components/app/system-health.js";
import { ThemeProvider } from "../components/app/theme.js";
import { UpdateProvider } from "../components/app/update-provider.js";
import { openTaskSync } from "../features/tasks/lib/task-sync-api.js";
import { SessionHistory } from "../features/tasks/task-chat/session-history.js";
import { TaskDataProvider, useTaskData } from "../features/tasks/task-data.js";
import { ApiError, readJson } from "../lib/api.js";
import { isAuthSuspended, markAuthenticated, verifyAuthStatus } from "../lib/auth-session.js";
import { AppRouter } from "../shell/app-router.js";
import { installBrowserAnalytics } from "../shell/browser-analytics.js";
import { CompanyProvider, activeCompanyStorageKey, useCompanyContext } from "../shell/company-context.js";

class FakeWebSocket {
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSING = 2;
  static readonly CLOSED = 3;
  static instances: FakeWebSocket[] = [];

  readonly url: string;
  readyState = FakeWebSocket.CONNECTING;
  onopen: (() => void) | null = null;
  onmessage: ((event: MessageEvent) => void) | null = null;
  onclose: ((event: CloseEvent) => void) | null = null;

  constructor(url: string) {
    this.url = url;
    FakeWebSocket.instances.push(this);
  }

  open(): void {
    this.readyState = FakeWebSocket.OPEN;
    this.onopen?.();
  }

  send(_data: string): void {}

  close(code = 1000): void {
    if (this.readyState === FakeWebSocket.CLOSED) return;
    this.readyState = FakeWebSocket.CLOSED;
    this.onclose?.(new CloseEvent("close", { code }));
  }

  emit(value: unknown): void {
    this.readyState = FakeWebSocket.OPEN;
    this.onmessage?.(new MessageEvent("message", { data: JSON.stringify(value) }));
  }
}

const healthPayload = {
  status: "healthy",
  ready: true,
  generatedAt: "2026-12-16T00:00:00.000Z",
  checks: [],
};

const updatePayload = {
  channel: "stable",
  currentVersion: "1.0.0",
  canRestart: false,
  status: { kind: "idle" },
};

const telemetryPayload = {
  noticeRequired: false,
  enabled: false,
};

let root: Root;
let container: HTMLDivElement;
let client: QueryClient;

beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  vi.useFakeTimers();
  notifyManager.setScheduler(queueMicrotask);
  focusManager.setFocused(true);
  markAuthenticated();
  Object.assign(window, { __SUPLEX_VIEW__: undefined, __SUPLEX_HEALTH__: undefined });
  window.history.replaceState({}, "", "/tasks");
  const stored = new Map<string, string>();
  vi.stubGlobal("localStorage", {
    getItem: (key: string) => stored.get(key) ?? null,
    setItem: (key: string, value: string) => { stored.set(key, value); },
    removeItem: (key: string) => { stored.delete(key); },
    clear: () => { stored.clear(); },
  });
  FakeWebSocket.instances = [];
  vi.stubGlobal("WebSocket", FakeWebSocket);
  client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});

afterEach(async () => {
  await act(async () => root?.unmount());
  markAuthenticated();
  Object.assign(window, { __SUPLEX_VIEW__: undefined, __SUPLEX_HEALTH__: undefined });
  client.clear();
  container.remove();
  focusManager.setFocused(undefined);
  notifyManager.setScheduler(callback => setTimeout(callback, 0));
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

test("401 clears company context, transitions AppRouter to login, and restores on /api/auth/me", async () => {
  const fetchMock = vi.fn(async (url: string) => {
    if (url === "/api/auth/me") {
      return new Response(JSON.stringify({
        user: { id: "user-1", displayName: "Ada", username: "ada", avatarSeed: "ada", title: "", role: "admin" },
      }));
    }
    if (url === "/api/companies") {
      return new Response(JSON.stringify({
        companies: [{ id: "comp-1", name: "Acme", status: "active", role: "admin" }],
      }));
    }
    if (url === "/api/avatars") return new Response(JSON.stringify({ avatars: {} }));
    if (url === "/api/account") {
      return new Response(JSON.stringify({ configured: true, canManage: true, unclaimed: false, account: null }));
    }
    if (url === "/api/experiments") {
      return new Response(JSON.stringify({ todayPage: false, hostTerminal: false }));
    }
    if (url === "/api/provider-usage") {
      return new Response(JSON.stringify({ observedAt: "2026-12-16T00:00:00.000Z", providers: [] }));
    }
    if (url === "/api/billing") {
      return new Response(JSON.stringify({ checked: false, plan: "free", teamLapsed: false }));
    }
    if (url === "/api/protected") return new Response(JSON.stringify({ error: "Authentication required" }), { status: 401 });
    return new Response(JSON.stringify({ tasks: [], moves: [], projects: [], ...healthPayload, ...updatePayload, ...telemetryPayload }));
  });
  vi.stubGlobal("fetch", fetchMock);

  let observedUser: string | undefined;
  let observedCompany: string | undefined;
  function Probe() {
    const context = useCompanyContext();
    observedUser = context.user?.id;
    observedCompany = context.currentCompany?.id;
    return null;
  }

  await act(async () => {
    root.render(<CompanyProvider><Probe /></CompanyProvider>);
  });
  expect(observedUser).toBe("user-1");
  expect(observedCompany).toBe("comp-1");
  expect(window.localStorage.getItem(activeCompanyStorageKey)).toBe("comp-1");

  await act(async () => {
    await expect(readJson("/api/protected")).rejects.toBeInstanceOf(ApiError);
  });
  expect(isAuthSuspended()).toBe(true);
  expect(observedUser).toBeUndefined();
  expect(observedCompany).toBeUndefined();
  expect(window.localStorage.getItem(activeCompanyStorageKey)).toBeNull();

  // AppRouter renders AccountLoginView while auth is suspended.
  await act(async () => {
    root.render(<ThemeProvider><AppRouter /></ThemeProvider>);
  });
  expect(container.textContent).toContain("Continue with email");

  // Successful /api/auth/me lifts suspension.
  await act(async () => {
    await readJson("/api/auth/me");
  });
  expect(isAuthSuspended()).toBe(false);
});

test("401 halts polling across /sync, /update, /telemetry, and /health until re-login", async () => {
  let healthUnauthorized = false;
  const fetchMock = vi.fn(async (url: string) => {
    if (url === "/api/auth/me") {
      return new Response(JSON.stringify({
        user: { id: "user-1", displayName: "Ada", username: "ada", avatarSeed: "ada", title: "", role: "admin" },
      }));
    }
    if (url === "/api/companies") {
      return new Response(JSON.stringify({
        companies: [{ id: "comp-1", name: "Acme", status: "active", role: "admin" }],
      }));
    }
    if (url === "/api/avatars") return new Response(JSON.stringify({ avatars: {} }));
    if (url === "/api/billing") return new Response(JSON.stringify({ checked: false, plan: "free", teamLapsed: false }));
    if (url.startsWith("/api/health")) {
      return healthUnauthorized
        ? new Response(JSON.stringify({ error: "Authentication required" }), { status: 401 })
        : new Response(JSON.stringify(healthPayload));
    }
    if (url.startsWith("/api/update")) return new Response(JSON.stringify(updatePayload));
    if (url.startsWith("/api/telemetry")) return new Response(JSON.stringify(telemetryPayload));
    if (url.includes("/tasks?")) return new Response(JSON.stringify({ tasks: [] }));
    if (url.endsWith("/task-costs")) return new Response(JSON.stringify({ tasks: [] }));
    return new Response(JSON.stringify({}));
  });
  vi.stubGlobal("fetch", fetchMock);

  function TaskConsumer() {
    useTaskData();
    return null;
  }

  const uninstallAnalytics = installBrowserAnalytics();
  try {
    await act(async () => {
      root.render(
        <QueryClientProvider client={client}>
          <CompanyProvider>
            <TaskDataProvider>
              <UpdateProvider>
                <SystemHealthProvider initialSnapshot={undefined}>
                  <TaskConsumer />
                </SystemHealthProvider>
              </UpdateProvider>
            </TaskDataProvider>
          </CompanyProvider>
        </QueryClientProvider>,
      );
    });

    const count = (part: string) => fetchMock.mock.calls.filter(([url]) => url.includes(part)).length;
    expect(count("/api/health")).toBe(1);
    expect(count("/api/update")).toBe(1);
    expect(count("/api/telemetry")).toBe(1);
    expect(FakeWebSocket.instances).toHaveLength(1);
    expect(FakeWebSocket.instances[0]?.url).toContain("/api/companies/comp-1/sync");

    // Trigger 401 on the next /api/health refresh.
    healthUnauthorized = true;
    await act(async () => {
      await vi.advanceTimersByTimeAsync(60_000);
    });
    expect(isAuthSuspended()).toBe(true);

    const healthAfter401 = count("/api/health");
    const updateAfter401 = count("/api/update");
    const telemetryAfter401 = count("/api/telemetry");
    const tasksAfter401 = count("/tasks?");
    const socketsAfter401 = FakeWebSocket.instances.length;

    // Advance timers by 2 full minutes and fire visibility/telemetry events: zero polling!
    await act(async () => {
      window.dispatchEvent(new Event("focus"));
      document.dispatchEvent(new Event("visibilitychange"));
      window.dispatchEvent(new Event("suplex:telemetry-change"));
      await vi.advanceTimersByTimeAsync(120_000);
    });

    expect(count("/api/health")).toBe(healthAfter401);
    expect(count("/api/update")).toBe(updateAfter401);
    expect(count("/api/telemetry")).toBe(telemetryAfter401);
    expect(count("/tasks?")).toBe(tasksAfter401);
    expect(FakeWebSocket.instances).toHaveLength(socketsAfter401);

    // Re-authenticate: health and telemetry polling resume cleanly.
    healthUnauthorized = false;
    await act(async () => {
      markAuthenticated();
      await Promise.resolve();
    });
    expect(count("/api/health")).toBeGreaterThan(healthAfter401);
    expect(count("/api/telemetry")).toBeGreaterThan(telemetryAfter401);
  } finally {
    uninstallAnalytics();
  }
});

test("sync and history/live sockets halt on 4403 and pre-traffic close when /api/auth/status is unauthenticated", async () => {
  let authStatusBody: Record<string, unknown> = { authenticated: false };
  const fetchMock = vi.fn(async (url: string) => {
    if (url === "/api/auth/status") return new Response(JSON.stringify(authStatusBody));
    return new Response(JSON.stringify({}));
  });
  vi.stubGlobal("fetch", fetchMock);

  // 1. Pre-traffic close with unrelated JSON does NOT falsely trip auth suspension.
  authStatusBody = { ok: true };
  const sync1 = openTaskSync("comp-1", () => undefined, () => undefined);
  expect(FakeWebSocket.instances).toHaveLength(1);
  await act(async () => {
    FakeWebSocket.instances[0]?.close(1006);
    await Promise.resolve();
  });
  expect(isAuthSuspended()).toBe(false);
  await act(async () => {
    await vi.advanceTimersByTimeAsync(1_000);
  });
  expect(FakeWebSocket.instances).toHaveLength(2);
  sync1.close();

  // 2. Pre-traffic close with { authenticated: false } suspends auth and cancels retry.
  authStatusBody = { authenticated: false };
  FakeWebSocket.instances = [];
  fetchMock.mockClear();
  const sync2 = openTaskSync("comp-1", () => undefined, () => undefined);
  await act(async () => {
    FakeWebSocket.instances[0]?.close(1006);
    await Promise.resolve();
  });
  expect(fetchMock).toHaveBeenCalledWith("/api/auth/status", expect.any(Object));
  expect(isAuthSuspended()).toBe(true);
  await act(async () => {
    await vi.advanceTimersByTimeAsync(15_000);
  });
  expect(FakeWebSocket.instances).toHaveLength(1);
  sync2.close();

  // 3. SessionHistory close 4403 stops retrying and triggers /api/auth/status, and resumes on re-auth.
  markAuthenticated();
  FakeWebSocket.instances = [];
  fetchMock.mockClear();
  await act(async () => {
    root.render(<SessionHistory taskId="task-1" sessionId="sess-1" />);
  });
  expect(FakeWebSocket.instances).toHaveLength(1);
  expect(FakeWebSocket.instances[0]?.url).toContain("/api/tasks/task-1/sessions/sess-1/history/live");
  await act(async () => {
    FakeWebSocket.instances[0]?.close(4403);
    await Promise.resolve();
  });
  expect(isAuthSuspended()).toBe(true);
  await act(async () => {
    await vi.advanceTimersByTimeAsync(15_000);
  });
  expect(FakeWebSocket.instances).toHaveLength(1);

  // Re-login reconnects SessionHistory cleanly.
  await act(async () => {
    markAuthenticated();
  });
  expect(FakeWebSocket.instances).toHaveLength(2);
});

test("verifyAuthStatus deduplicates concurrent /api/auth/status checks", async () => {
  let resolveFetch: ((response: Response) => void) | undefined;
  const fetchMock = vi.fn(() => new Promise<Response>((resolve) => { resolveFetch = resolve; }));
  vi.stubGlobal("fetch", fetchMock);

  const first = verifyAuthStatus();
  const second = verifyAuthStatus();
  expect(fetchMock).toHaveBeenCalledTimes(1);

  resolveFetch?.(new Response(JSON.stringify({ authenticated: false })));
  expect(await Promise.all([first, second])).toEqual([false, false]);
  expect(isAuthSuspended()).toBe(true);
});

test("SystemHealthProvider does not poll /api/health on auth or account-login views", async () => {
  const fetchMock = vi.fn(async () => new Response(JSON.stringify(healthPayload)));
  vi.stubGlobal("fetch", fetchMock);
  window.__SUPLEX_VIEW__ = "account-login";

  await act(async () => {
    root.render(<SystemHealthProvider initialSnapshot={undefined}><div /></SystemHealthProvider>);
    window.dispatchEvent(new Event("focus"));
    document.dispatchEvent(new Event("visibilitychange"));
    await vi.advanceTimersByTimeAsync(180_000);
  });

  expect(fetchMock).not.toHaveBeenCalled();
});
