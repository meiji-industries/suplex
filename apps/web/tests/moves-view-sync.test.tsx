/**
 * @vitest-environment happy-dom
 * @vitest-environment-options { "url": "https://suplex.test/moves?company=company-1" }
 */
import { act, type ReactNode } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, expect, test, vi } from "vitest";
import { notifyManager } from "@tanstack/react-query";
import { ServerStateProvider } from "../shell/server-state.js";
import { TaskDataProvider } from "../features/tasks/task-data.js";
import type { MoveResponse } from "../contracts/generated/MoveResponse.js";

const api = vi.hoisted(() => ({ company: { id: "company-1", status: "active", plan: "pro" }, user: { id: "user-1", role: "admin" }, readJsonUnchecked: vi.fn(), withCompany: (path: string) => path }));
vi.mock("../lib/api.js", async importOriginal => ({ ...(await importOriginal<Record<string, unknown>>()), ...api }));
vi.mock("../shell/company-context.js", () => ({ useCompanyContext: () => ({ user: api.user, currentCompany: api.company, loading: false }), useOptionalCompanyContext: () => ({ user: api.user, avatars: {} }) }));
vi.mock("../shell/application-frame.js", () => ({ ApplicationFrame: ({ headerPrimary, children }: { headerPrimary?: ReactNode; children: ReactNode }) => <>{headerPrimary}{children}</> }));
vi.mock("../shell/navigation-state.js", () => ({ navigate: vi.fn() }));
vi.mock("../features/moves/start-move-dialog.js", () => ({
  asksForInputs: (move: MoveResponse) => move.inputs.length > 0 || move.runner === "pull_request_tasks",
  StartMoveDialog: ({ move, onOpenChange }: { move: MoveResponse; onOpenChange: (open: boolean) => void }) => <div data-start-confirmation={move.id}><button type="button" onClick={() => onOpenChange(false)}>Close</button></div>,
}));
const sync = vi.hoisted(() => ({ emit: (_message: unknown): void => undefined }));
vi.mock("../features/tasks/lib/task-sync-api.js", () => ({ openTaskSync: (_companyId: string, onMessage: (message: unknown) => void) => { sync.emit = onMessage; return { close: () => undefined, watch: () => undefined }; } }));

import { MovesView } from "../features/moves/moves.js";

const move: MoveResponse = {
  id: "move-1", companyId: "company-1", projectId: "project-1", name: "Summarize the changes", prompt: "Summarize the changes", runner: "prompt", profileId: null, confirm: true,
  workflow: "standard", deliveryTarget: "pull_request_ready", runProjectTests: true, visualEvidence: "off", inputs: [], lastRun: null,
  createdAt: "2026-09-08T00:00:00.000Z", updatedAt: "2026-09-08T00:00:00.000Z", archivedAt: null,
};

beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  notifyManager.setScheduler(queueMicrotask);
});
afterEach(async () => {
  notifyManager.setScheduler(callback => setTimeout(callback, 0));
  vi.restoreAllMocks();
  await act(async () => { document.body.replaceChildren(); });
});

test("a pushed confirm value changes what Start does without a reload", async () => {
  // The server still answers with the first value: only the sync frame can change the view.
  api.readJsonUnchecked.mockImplementation(async (path: string, init?: { method?: string }) => {
    if (path.endsWith("/moves/move-1/runs") && init?.method === "POST") return { id: "run-1", moveId: "move-1", runner: "prompt", outcomes: [] };
    if (path.endsWith("/moves?archived=true")) return { moves: [] };
    if (path.endsWith("/moves")) return { moves: [move] };
    if (path.endsWith("/projects")) return { projects: [] };
    return { tasks: [] };
  });
  const container = document.createElement("div");
  document.body.append(container);
  const root = createRoot(container);
  const start = () => Array.from(container.querySelectorAll("button")).find(button => button.textContent === "Start");
  const starts = () => api.readJsonUnchecked.mock.calls.filter(([path, init]) => path === "/api/moves/move-1/runs" && (init as { method?: string } | undefined)?.method === "POST").length;
  try {
    await act(async () => root.render(<ServerStateProvider><TaskDataProvider><MovesView /></TaskDataProvider></ServerStateProvider>));
    expect(container.textContent).toContain("Summarize the changes");

    await act(async () => start()?.click());
    expect(container.querySelector('[data-start-confirmation="move-1"]')).not.toBeNull();
    expect(starts()).toBe(0);
    await act(async () => Array.from(container.querySelectorAll("button")).find(button => button.textContent === "Close")?.click());

    // An agent turns the confirmation off; the sync feed pushes the company's moves.
    await act(async () => sync.emit({ type: "changes", tasks: [], removedTaskIds: [], moves: [{ ...move, confirm: false, updatedAt: "2026-09-08T00:01:00.000Z" }] }));
    await act(async () => start()?.click());
    expect(container.querySelector("[data-start-confirmation]")).toBeNull();
    expect(starts()).toBe(1);
  } finally { await act(async () => root.unmount()); container.remove(); }
});
