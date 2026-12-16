// @vitest-environment happy-dom
import { act } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import type { TaskActivityResponse } from "../contracts/generated/TaskActivityResponse.js";
import type { TaskActivitySession } from "../contracts/generated/TaskActivitySession.js";
import type { TaskActivityTurn } from "../contracts/generated/TaskActivityTurn.js";
import { LivePaneDock } from "../features/tasks/task-chat/live-pane-dock.js";
import {
  defaultLivePaneSession,
  isPendingTaskTurn,
  isWorkingTaskTurn,
} from "../features/tasks/task-chat/live-pane-selection.js";
import { readTaskSetupLog } from "../features/tasks/lib/task-api.js";

vi.mock("../features/tasks/lib/task-api.js", () => ({ readTaskSetupLog: vi.fn() }));
vi.mock("../features/tasks/task-chat/live-pane-terminal.js", () => ({
  LivePaneTerminal: ({ taskId, role, paneId }: { taskId: string; role: string; paneId: string | null }) => (
    <div data-live-terminal={role} data-task-id={taskId} data-pane-id={paneId ?? ""} />
  ),
}));
vi.mock("../features/tasks/task-chat/session-history.js", () => ({
  SessionHistory: ({ taskId, sessionId }: { taskId: string; sessionId: string }) => (
    <div data-session-history={sessionId} data-task-id={taskId} />
  ),
}));

const viewer = vi.hoisted(() => ({ role: "admin" }));
vi.mock("../shell/company-context.js", () => ({
  useOptionalCompanyContext: () => ({ user: { id: "user-a", role: viewer.role }, avatars: {} }),
}));

function makeSession(overrides: Partial<TaskActivitySession> & { id: string }): TaskActivitySession {
  return {
    kind: "worker",
    advisorRole: null,
    label: "Worker",
    profileId: "profile-1",
    generation: 1,
    nativeSessionId: `native-${overrides.id}`,
    paneId: `pane-${overrides.id}`,
    current: true,
    replacement: null,
    harness: "codex",
    ...overrides,
  };
}

function makeTurn(overrides: Partial<TaskActivityTurn> & { id: string; sessionId: string }): TaskActivityTurn {
  return {
    prompt: "Prompt",
    status: "completed",
    promptedAt: "2026-09-08T00:00:00.000Z",
    completedAt: "2026-09-08T00:00:05.000Z",
    result: JSON.stringify({ text: "Done" }),
    assignment: null,
    ...overrides,
  };
}

function makeActivity(overrides: Partial<TaskActivityResponse> = {}): TaskActivityResponse {
  return {
    setup: { state: "none", exitStatus: null },
    sessions: [],
    turns: [],
    actions: [],
    shellPaneId: null,
    ...overrides,
  };
}

describe("working and pending turn predicates", () => {
  test("distinguishes working (prompted without result) from queued and completed turns", () => {
    const working = makeTurn({ id: "t-working", sessionId: "s1", status: "prompted", completedAt: null, result: null });
    const promptedWithResult = makeTurn({ id: "t-partial", sessionId: "s1", status: "prompted", completedAt: null, result: JSON.stringify({ text: "Partial" }) });
    const queued = makeTurn({ id: "t-queued", sessionId: "s1", status: "pending_prompt", promptedAt: null, completedAt: null, result: null });
    const queuedWithResult = makeTurn({ id: "t-queued-res", sessionId: "s1", status: "pending_prompt", promptedAt: null, completedAt: null, result: JSON.stringify({ text: "Done" }) });
    const completed = makeTurn({ id: "t-done", sessionId: "s1", status: "completed", result: null });
    const cancelled = makeTurn({ id: "t-cancel", sessionId: "s1", status: "cancelled", result: null });
    const unknown = makeTurn({ id: "t-unknown", sessionId: "s1", status: "unknown", result: null });

    expect(isWorkingTaskTurn(working)).toBe(true);
    expect(isPendingTaskTurn(working)).toBe(true);

    expect(isWorkingTaskTurn(promptedWithResult)).toBe(false);
    expect(isPendingTaskTurn(promptedWithResult)).toBe(false);

    expect(isWorkingTaskTurn(queued)).toBe(false);
    expect(isPendingTaskTurn(queued)).toBe(true);

    expect(isWorkingTaskTurn(queuedWithResult)).toBe(false);
    expect(isPendingTaskTurn(queuedWithResult)).toBe(false);

    for (const turn of [completed, cancelled, unknown]) {
      expect(isWorkingTaskTurn(turn)).toBe(false);
      expect(isPendingTaskTurn(turn)).toBe(false);
    }
  });
});

describe("defaultLivePaneSession", () => {
  const coordinator = makeSession({ id: "coord", kind: "root", label: "Coordinator" });
  const planA = makeSession({ id: "plan-a", kind: "worker", advisorRole: "planner_a", label: "Plan A" });
  const planB = makeSession({ id: "plan-b", kind: "worker", advisorRole: "planner_b", label: "Plan B" });
  const rater = makeSession({ id: "rater", kind: "worker", advisorRole: "rater", label: "Rater" });
  const reviewer = makeSession({ id: "reviewer", kind: "worker", advisorRole: "reviewer", label: "Reviewer" });
  const worker = makeSession({ id: "worker", kind: "worker", advisorRole: null, label: "Worker" });

  test("double plans task with active Worker selects Worker instead of Plan A", () => {
    const sessions = Object.freeze([coordinator, planA, planB, worker]);
    const turns = Object.freeze([
      makeTurn({ id: "t1", sessionId: "coord", status: "completed" }),
      makeTurn({ id: "t2", sessionId: "plan-a", status: "completed" }),
      makeTurn({ id: "t3", sessionId: "plan-b", status: "completed" }),
      makeTurn({ id: "t4", sessionId: "worker", status: "prompted", completedAt: null, result: null }),
    ]);

    expect(defaultLivePaneSession(sessions, turns)?.id).toBe("worker");
  });

  test("active Coordinator turn selects Coordinator even when earlier Plan A and Worker sessions exist", () => {
    const sessions = [coordinator, planA, worker];
    const turns = [
      makeTurn({ id: "t1", sessionId: "plan-a", status: "completed" }),
      makeTurn({ id: "t2", sessionId: "worker", status: "completed" }),
      makeTurn({ id: "t3", sessionId: "coord", status: "prompted", completedAt: null, result: null }),
    ];

    expect(defaultLivePaneSession(sessions, turns)?.id).toBe("coord");
  });

  test("active advisor turn selects that advisor, and simultaneous Coordinator + worker/advisor prefers newest active worker/advisor", () => {
    const sessions = [coordinator, planA, planB, rater, reviewer, worker];

    for (const advisor of [planB, rater, reviewer]) {
      const turns = [
        makeTurn({ id: "t1", sessionId: "coord", status: "completed" }),
        makeTurn({ id: "t2", sessionId: advisor.id, status: "prompted", completedAt: null, result: null }),
      ];
      expect(defaultLivePaneSession(sessions, turns)?.id).toBe(advisor.id);
    }

    // Simultaneous Coordinator (newer) + Plan B (working) -> prefers Plan B
    expect(defaultLivePaneSession(sessions, [
      makeTurn({ id: "t1", sessionId: "plan-a", status: "prompted", completedAt: null, result: null }),
      makeTurn({ id: "t2", sessionId: "plan-b", status: "prompted", completedAt: null, result: null }),
      makeTurn({ id: "t3", sessionId: "coord", status: "prompted", completedAt: null, result: null }),
    ])?.id).toBe("plan-b");

    // Simultaneous Coordinator (older) + Worker (working) -> prefers Worker
    expect(defaultLivePaneSession(sessions, [
      makeTurn({ id: "t1", sessionId: "coord", status: "prompted", completedAt: null, result: null }),
      makeTurn({ id: "t2", sessionId: "worker", status: "prompted", completedAt: null, result: null }),
    ])?.id).toBe("worker");
  });

  test("queued (pending_prompt) and result-bearing turns do not displace an actively working session", () => {
    const sessions = [coordinator, planA, worker];

    // Queued Coordinator turn does not displace active Worker
    expect(defaultLivePaneSession(sessions, [
      makeTurn({ id: "t1", sessionId: "worker", status: "prompted", completedAt: null, result: null }),
      makeTurn({ id: "t2", sessionId: "coord", status: "pending_prompt", promptedAt: null, completedAt: null, result: null }),
    ])?.id).toBe("worker");

    // Queued Worker turn does not displace active Coordinator
    expect(defaultLivePaneSession(sessions, [
      makeTurn({ id: "t1", sessionId: "coord", status: "prompted", completedAt: null, result: null }),
      makeTurn({ id: "t2", sessionId: "worker", status: "pending_prompt", promptedAt: null, completedAt: null, result: null }),
    ])?.id).toBe("coord");

    // Prompted turn with a result does not displace an actively working session
    expect(defaultLivePaneSession(sessions, [
      makeTurn({ id: "t1", sessionId: "coord", status: "prompted", completedAt: null, result: null }),
      makeTurn({ id: "t2", sessionId: "worker", status: "prompted", completedAt: null, result: JSON.stringify({ text: "Finished" }) }),
    ])?.id).toBe("coord");

    // When nothing is actively working, most-recent-turn rule still selects a queued session
    expect(defaultLivePaneSession(sessions, [
      makeTurn({ id: "t1", sessionId: "coord", status: "completed" }),
      makeTurn({ id: "t2", sessionId: "worker", status: "pending_prompt", promptedAt: null, completedAt: null, result: null }),
    ])?.id).toBe("worker");
  });

  test("idle/completed task selects the visible session of the most recent turn, skipping hidden/missing sessionIds", () => {
    const sessions = [coordinator, planA, worker];
    const turns = [
      makeTurn({ id: "t1", sessionId: "coord", status: "completed" }),
      makeTurn({ id: "t2", sessionId: "plan-a", status: "completed" }),
      makeTurn({ id: "t3", sessionId: "hidden-session", status: "prompted", completedAt: null, result: null }),
      makeTurn({ id: "t4", sessionId: "missing-session", status: "completed" }),
    ];

    expect(defaultLivePaneSession(sessions, turns)?.id).toBe("plan-a");
  });

  test("falls back in order when no turn matches a visible session", () => {
    const oldWorker = makeSession({ id: "worker-old", kind: "worker", advisorRole: null, current: false });
    const worker1 = makeSession({ id: "worker-1", kind: "worker", advisorRole: null, current: true });
    const worker2 = makeSession({ id: "worker-2", kind: "worker", advisorRole: null, current: true });
    const oldCoord = makeSession({ id: "coord-old", kind: "root", current: false, label: "Coordinator" });
    const nonMatchingTurns = [makeTurn({ id: "t1", sessionId: "unlisted", status: "prompted", completedAt: null, result: null })];

    // Tier 1: last current non-advisor worker
    expect(defaultLivePaneSession([coordinator, planA, worker1, worker2, planB], nonMatchingTurns)?.id).toBe("worker-2");

    // Tier 2: last current worker/advisor when no current non-advisor worker exists
    expect(defaultLivePaneSession([coordinator, oldWorker, planA, planB], [])?.id).toBe("plan-b");

    // Tier 3: last current session when no current worker exists
    const coord2 = makeSession({ id: "coord-2", kind: "root", current: true, label: "Coordinator" });
    expect(defaultLivePaneSession([coordinator, oldWorker, coord2], [])?.id).toBe("coord-2");

    // Tier 4: last visible session when no current session exists
    expect(defaultLivePaneSession([oldCoord, oldWorker], [])?.id).toBe("worker-old");

    // Empty sessions
    expect(defaultLivePaneSession([], nonMatchingTurns)).toBeUndefined();
  });
});

describe("LivePaneDock", () => {
  let cleanup: (() => Promise<void>) | undefined;

  beforeEach(() => {
    Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
    vi.mocked(readTaskSetupLog).mockResolvedValue({ setup: { state: "succeeded", exitStatus: "0" }, output: "setup ok\n" });
  });

  afterEach(async () => {
    await cleanup?.();
    cleanup = undefined;
    vi.clearAllMocks();
    viewer.role = "admin";
  });

  async function mountDock(initialTaskId: string, initialActivity: TaskActivityResponse) {
    const container = document.createElement("div");
    document.body.append(container);
    const root = createRoot(container);
    const render = async (taskId: string, activity: TaskActivityResponse, key?: string) => {
      await act(async () => {
        root.render(<LivePaneDock key={key} taskId={taskId} activity={activity} />);
        await Promise.resolve();
      });
    };
    cleanup = async () => {
      await act(async () => { root.unmount(); });
      container.remove();
    };
    await render(initialTaskId, initialActivity);
    const tabLabel = (tab: Element | null) => tab?.getAttribute("aria-label") ?? tab?.textContent ?? null;
    return {
      container,
      render,
      tabs: () => Array.from(container.querySelectorAll<HTMLButtonElement>('[role="tab"]')),
      tabLabels: () => Array.from(container.querySelectorAll<HTMLButtonElement>('[role="tab"]'), tab => tabLabel(tab)),
      findTab: (label: string) => Array.from(container.querySelectorAll<HTMLButtonElement>('[role="tab"]')).find(tab => tabLabel(tab) === label),
      selectedTabLabel: () => tabLabel(container.querySelector<HTMLButtonElement>('[role="tab"][aria-selected="true"]')),
      activeHistorySessionId: () => container.querySelector<HTMLElement>("[data-session-history]")?.dataset.sessionHistory ?? null,
    };
  }

  test("defaults to latest active session and updates automatically until user manually clicks a tab", async () => {
    const coordinator = makeSession({ id: "coord", kind: "root", label: "Coordinator" });
    const planA = makeSession({ id: "plan-a", kind: "worker", advisorRole: "planner_a", label: "Plan A" });
    const planB = makeSession({ id: "plan-b", kind: "worker", advisorRole: "planner_b", label: "Plan B" });
    const worker = makeSession({ id: "worker", kind: "worker", advisorRole: null, label: "Worker" });
    const hidden = makeSession({ id: "hidden", kind: "worker", advisorRole: null, label: "Hidden", nativeSessionId: null, paneId: null, current: true });

    const dock = await mountDock("task-1", makeActivity({
      sessions: [coordinator, hidden],
      turns: [
        makeTurn({ id: "t1", sessionId: "coord", status: "prompted", completedAt: null, result: null }),
        makeTurn({ id: "t-hidden", sessionId: "hidden", status: "prompted", completedAt: null, result: null }),
      ],
    }));

    expect(dock.tabLabels()).toEqual(["Shell", "Coordinator"]);
    expect(dock.selectedTabLabel()).toBe("Coordinator");
    expect(dock.activeHistorySessionId()).toBe("coord");

    // Double plans: Worker becomes active while Plan A and Plan B are also current -> switches to Worker
    await dock.render("task-1", makeActivity({
      sessions: [coordinator, planA, planB, worker],
      turns: [
        makeTurn({ id: "t1", sessionId: "coord", status: "completed" }),
        makeTurn({ id: "t2", sessionId: "plan-a", status: "completed" }),
        makeTurn({ id: "t3", sessionId: "plan-b", status: "completed" }),
        makeTurn({ id: "t4", sessionId: "worker", status: "prompted", completedAt: null, result: null }),
      ],
    }));

    expect(dock.selectedTabLabel()).toBe("Worker");
    expect(dock.activeHistorySessionId()).toBe("worker");

    // Coordinator starts working again -> switches to Coordinator
    await dock.render("task-1", makeActivity({
      sessions: [coordinator, planA, planB, worker],
      turns: [
        makeTurn({ id: "t1", sessionId: "coord", status: "completed" }),
        makeTurn({ id: "t2", sessionId: "plan-a", status: "completed" }),
        makeTurn({ id: "t3", sessionId: "plan-b", status: "completed" }),
        makeTurn({ id: "t4", sessionId: "worker", status: "completed" }),
        makeTurn({ id: "t5", sessionId: "coord", status: "prompted", completedAt: null, result: null }),
      ],
    }));

    expect(dock.selectedTabLabel()).toBe("Coordinator");
    expect(dock.activeHistorySessionId()).toBe("coord");
  });

  test("keeps manual tab selection sticky across activity updates on the same task and falls back if that tab disappears", async () => {
    const coordinator = makeSession({ id: "coord", kind: "root", label: "Coordinator" });
    const planA = makeSession({ id: "plan-a", kind: "worker", advisorRole: "planner_a", label: "Plan A" });
    const worker = makeSession({ id: "worker", kind: "worker", advisorRole: null, label: "Worker" });

    const dock = await mountDock("task-1", makeActivity({
      setup: { state: "succeeded", exitStatus: "0" },
      shellPaneId: "shell-pane",
      sessions: [coordinator, planA, worker],
      turns: [
        makeTurn({ id: "t1", sessionId: "worker", status: "prompted", completedAt: null, result: null }),
      ],
    }));

    expect(dock.selectedTabLabel()).toBe("Worker");

    // Manually click Plan A -> stays sticky even when Coordinator becomes active
    const planATab = dock.findTab("Plan A")!;
    await act(async () => { planATab.click(); });
    expect(dock.selectedTabLabel()).toBe("Plan A");
    expect(dock.activeHistorySessionId()).toBe("plan-a");

    await dock.render("task-1", makeActivity({
      setup: { state: "succeeded", exitStatus: "0" },
      shellPaneId: "shell-pane",
      sessions: [coordinator, planA, worker],
      turns: [
        makeTurn({ id: "t1", sessionId: "worker", status: "completed" }),
        makeTurn({ id: "t2", sessionId: "coord", status: "prompted", completedAt: null, result: null }),
      ],
    }));
    expect(dock.selectedTabLabel()).toBe("Plan A");

    // Plan A disappears -> automatically falls back to active Coordinator
    await dock.render("task-1", makeActivity({
      setup: { state: "succeeded", exitStatus: "0" },
      shellPaneId: "shell-pane",
      sessions: [coordinator, worker],
      turns: [
        makeTurn({ id: "t1", sessionId: "worker", status: "completed" }),
        makeTurn({ id: "t2", sessionId: "coord", status: "prompted", completedAt: null, result: null }),
      ],
    }));
    expect(dock.selectedTabLabel()).toBe("Coordinator");

    // Manually click Setup -> stays sticky across updates, then falls back when setup disappears
    const setupTab = dock.findTab("Setup")!;
    await act(async () => { setupTab.click(); });
    expect(dock.selectedTabLabel()).toBe("Setup");

    await dock.render("task-1", makeActivity({
      setup: { state: "succeeded", exitStatus: "0" },
      shellPaneId: "shell-pane",
      sessions: [coordinator, worker],
      turns: [
        makeTurn({ id: "t1", sessionId: "worker", status: "prompted", completedAt: null, result: null }),
      ],
    }));
    expect(dock.selectedTabLabel()).toBe("Setup");

    await dock.render("task-1", makeActivity({
      setup: { state: "none", exitStatus: null },
      shellPaneId: "shell-pane",
      sessions: [coordinator, worker],
      turns: [
        makeTurn({ id: "t1", sessionId: "worker", status: "prompted", completedAt: null, result: null }),
      ],
    }));
    expect(dock.selectedTabLabel()).toBe("Worker");

    // Manually click Shell -> stays sticky, then falls back if shell becomes unavailable
    const shellTab = dock.findTab("Shell")!;
    await act(async () => { shellTab.click(); });
    expect(dock.selectedTabLabel()).toBe("Shell");

    await dock.render("task-1", makeActivity({
      shellPaneId: null,
      sessions: [{ ...worker, current: false }],
      turns: [
        makeTurn({ id: "t1", sessionId: "worker", status: "completed" }),
      ],
    }));
    expect(dock.selectedTabLabel()).toBe("Worker");
  });

  test("resets manual selection cleanly when taskId changes even when both tasks share tab values", async () => {
    const sharedA = makeSession({ id: "shared-a", kind: "worker", advisorRole: "planner_a", label: "Plan A" });
    const sharedB = makeSession({ id: "shared-b", kind: "worker", advisorRole: null, label: "Worker" });

    const activity = makeActivity({
      setup: { state: "succeeded", exitStatus: "0" },
      shellPaneId: "shell-pane",
      sessions: [sharedA, sharedB],
      turns: [
        makeTurn({ id: "t1", sessionId: "shared-b", status: "prompted", completedAt: null, result: null }),
      ],
    });

    const dock = await mountDock("task-1", activity);
    expect(dock.selectedTabLabel()).toBe("Worker");

    // Manual session selection on task-1 does not leak into task-2 with identical session IDs
    await act(async () => { dock.findTab("Plan A")!.click(); });
    expect(dock.selectedTabLabel()).toBe("Plan A");
    await dock.render("task-2", activity);
    expect(dock.selectedTabLabel()).toBe("Worker");

    // Manual Setup selection on task-2 does not leak into task-3 that also has Setup
    await act(async () => { dock.findTab("Setup")!.click(); });
    expect(dock.selectedTabLabel()).toBe("Setup");
    await dock.render("task-3", activity);
    expect(dock.selectedTabLabel()).toBe("Worker");

    // Manual Shell selection on task-3 does not leak into task-4 that also has Shell
    await act(async () => { dock.findTab("Shell")!.click(); });
    expect(dock.selectedTabLabel()).toBe("Shell");
    await dock.render("task-4", activity);
    expect(dock.selectedTabLabel()).toBe("Worker");

    // Remounting with a new key (as in TaskDetailsPage) also starts with default selection
    await act(async () => { dock.findTab("Plan A")!.click(); });
    expect(dock.selectedTabLabel()).toBe("Plan A");
    await dock.render("task-5", activity, "task-5");
    expect(dock.selectedTabLabel()).toBe("Worker");
  });

  test("preserves Live/Mirror toggle behavior and hides dock when empty", async () => {
    const activeWorker = makeSession({ id: "worker", kind: "worker", label: "Worker", current: true, paneId: "pane-w" });
    const oldCoord = makeSession({ id: "coord", kind: "root", label: "Coordinator", current: false, paneId: null });

    const dock = await mountDock("task-1", makeActivity({
      setup: { state: "succeeded", exitStatus: "0" },
      sessions: [oldCoord, activeWorker],
      turns: [makeTurn({ id: "t1", sessionId: "worker", status: "prompted", completedAt: null, result: null })],
    }));

    const liveButton = () => dock.container.querySelector<HTMLButtonElement>('[aria-label="Session output"] button:nth-of-type(1)');
    const mirrorBtn = () => dock.container.querySelector<HTMLButtonElement>('[aria-label="Session output"] button:nth-of-type(2)');

    expect(liveButton()?.getAttribute("aria-pressed")).toBe("true");
    expect(mirrorBtn()?.disabled).toBe(false);

    await act(async () => { mirrorBtn()!.click(); });
    expect(mirrorBtn()?.getAttribute("aria-pressed")).toBe("true");
    expect(dock.container.querySelector('[data-live-terminal="worker"]')?.getAttribute("data-pane-id")).toBe("pane-w");

    // Switching to historical session disables Mirror and falls back to Live
    await act(async () => { dock.findTab("Coordinator")!.click(); });
    expect(mirrorBtn()?.disabled).toBe(true);
    expect(liveButton()?.getAttribute("aria-pressed")).toBe("true");
    expect(dock.activeHistorySessionId()).toBe("coord");

    // Switching to Setup hides Live/Mirror controls
    await act(async () => { dock.findTab("Setup")!.click(); });
    expect(dock.container.querySelector('[aria-label="Session output"]')).toBeNull();

    // Empty activity hides the entire dock
    await dock.render("task-2", makeActivity());
    expect(dock.container.innerHTML).toBe("");
  });
});
