/**
 * @vitest-environment happy-dom
 * @vitest-environment-options { "url": "https://suplex.test/moves" }
 */
import { QueryClient, QueryClientProvider, focusManager, notifyManager } from "@tanstack/react-query";
import { act, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, test, vi } from "vitest";

import type { MoveResponse } from "../contracts/generated/MoveResponse.js";
import type { MoveRunResponse } from "../contracts/generated/MoveRunResponse.js";
import { MovesView } from "../features/moves/moves.js";
import { TaskDataProvider } from "../features/tasks/task-data.js";

vi.mock("../shell/company-context.js", () => {
  const context = () => ({ user: { id: "user-a", role: "admin" }, currentCompany: { id: "company-a" }, avatars: {} });
  return { useCompanyContext: context, useOptionalCompanyContext: context };
});
vi.mock("../shell/application-frame.js", () => ({ ApplicationFrame: ({ headerPrimary, children }: { headerPrimary?: ReactNode; children: ReactNode }) => <>{headerPrimary}{children}</> }));
vi.mock("../components/app/entity-avatar.js", () => ({ EntityAvatar: () => null }));
vi.mock("../features/tasks/task-chat/live-pane-terminal.js", () => ({ PaneTerminal: () => <p>Terminal</p> }));
vi.mock("../features/moves/run-transcript.js", () => ({ RunTranscript: () => <p>Transcript</p> }));
const sync = vi.hoisted(() => ({ emit: undefined as ((message: unknown) => void) | undefined }));
vi.mock("../features/tasks/lib/task-sync-api.js", () => ({
  openTaskSync: (_companyId: string, onMessage: (message: unknown) => void) => { sync.emit = onMessage; return { close: () => undefined, watch: () => undefined }; },
}));

const at = "2026-09-08T00:00:00.000Z";
const run = (id: string, live: boolean): MoveRunResponse => ({ id, moveId: "deploy", moveName: "Deploy", runner: "script", prompt: "make deploy", inputs: {}, excludedPullRequests: [], outcomes: [], startedBy: "Agent", startedById: null, startedAt: at, live, status: live ? "running" : "stopped", exitCode: null, endedAt: live ? null : at, error: live ? null : "Suplex closed the terminal before the command ended" });
const deploy = (confirm: boolean, live: boolean, name = "Deploy"): MoveResponse => ({
  id: "deploy", companyId: "company-a", projectId: "project", name, prompt: "make deploy", runner: "script", profileId: null, confirm,
  workflow: "standard", deliveryTarget: "pull_request_draft", runProjectTests: true, visualEvidence: "off", inputs: [], lastRun: run("run-2", live), createdAt: at, updatedAt: at, archivedAt: null,
});

/** What the server returns. A test changes it as an agent API call would. */
let server: { moves: MoveResponse[]; runs: MoveRunResponse[] };
let fetch: ReturnType<typeof vi.fn<(url: string, init?: RequestInit) => Promise<Response>>>;
let root: Root;
let container: HTMLDivElement;
let client: QueryClient;

const json = (value: unknown, status = 200) => new Response(JSON.stringify(value), { status, headers: { "content-type": "application/json" } });
const starts = () => fetch.mock.calls.filter(([url, init]) => url.endsWith("/api/moves/deploy/runs") && init?.method === "POST").length;
const reads = (path: string) => fetch.mock.calls.filter(([url, init]) => url.endsWith(path) && !init?.method).length;
const page = () => document.body.textContent ?? "";
const row = () => document.body.querySelector("[data-move-row]")?.textContent ?? "";
const button = (label: string) => Array.from(document.body.querySelectorAll("button")).find(element => element.textContent === label || element.getAttribute("aria-label") === label);
const startOption = () => document.body.querySelector('[role="dialog"] button[aria-label="Start"]')?.textContent;
const nameInput = () => document.body.querySelector<HTMLInputElement>('input[aria-label="Move name"]');
const click = (element: Element | undefined) => act(async () => { (element as HTMLElement | undefined)?.click(); });
const tick = (ms: number) => act(async () => { await vi.advanceTimersByTimeAsync(ms); });
const push = (moves: MoveResponse[], type: "snapshot" | "changes" = "changes", projects?: unknown[]) =>
  act(async () => sync.emit?.({ ...(type === "snapshot" ? { type, tasks: [] } : { type, tasks: [], removedTaskIds: [] }), moves, ...(projects ? { projects } : {}) }));
/** An agent API PUT sets `confirm` to false, and the agent's run ends. */
const agentChanges = () => { server = { moves: [deploy(false, false)], runs: [run("run-2", false), run("run-1", false)] }; };

async function show(path: string) {
  window.history.replaceState({}, "", path);
  await act(async () => root.render(<QueryClientProvider client={client}><TaskDataProvider><MovesView /></TaskDataProvider></QueryClientProvider>));
  await tick(0);
}

beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  vi.useFakeTimers();
  notifyManager.setScheduler(queueMicrotask);
  focusManager.setFocused(true);
  sync.emit = undefined;
  server = { moves: [deploy(true, true)], runs: [run("run-2", true), run("run-1", false)] };
  fetch = vi.fn(async (url: string, init?: RequestInit) => {
    if (url.includes("/api/move-runs/")) return json(server.runs.find(item => url.endsWith(`/${item.id}`)));
    if (url.endsWith("/api/moves/deploy/runs")) return init?.method === "POST" ? json(run("run-3", true), 201) : json({ runs: server.runs });
    if (url.includes("/api/companies/company-a/moves?archived=true")) return json({ moves: [] });
    if (url.includes("/api/companies/company-a/moves")) return json({ moves: server.moves });
    if (url.includes("/api/companies/company-a/projects")) return json({ projects: [{ id: "project", name: "Repository" }] });
    if (url.endsWith("/api/profiles")) return json({ profiles: [] });
    return json({ tasks: [] });
  });
  vi.stubGlobal("fetch", fetch);
  client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  container = document.createElement("div"); document.body.append(container); root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  client.clear(); container.remove(); document.body.innerHTML = "";
  focusManager.setFocused(undefined);
  notifyManager.setScheduler(callback => setTimeout(callback, 0));
  vi.useRealTimers(); vi.unstubAllGlobals(); vi.restoreAllMocks();
});

test("a pushed frame ends a run in the move list and starts the move without its old confirmation", async () => {
  await show("/moves");
  await push(server.moves, "snapshot");
  expect(row()).toContain("Live");
  const listReads = reads("/api/companies/company-a/moves");

  agentChanges();
  await push(server.moves);
  expect(row()).not.toContain("Live");
  expect(row()).toContain("Ended");
  // The frame alone changed the page.
  expect(reads("/api/companies/company-a/moves")).toBe(listReads);

  await click(button("Start"));
  await tick(0);
  expect(starts()).toBe(1);
  expect(page()).not.toContain("Start Deploy?");
});

test("without the socket, a changed HTTP body ends the run in the move list and starts the move directly", async () => {
  await show("/moves");
  expect(row()).toContain("Live");

  agentChanges();
  await tick(3000);
  expect(row()).toContain("Ended");
  expect(row()).not.toContain("Live");

  await click(button("Start"));
  await tick(0);
  expect(starts()).toBe(1);
  expect(page()).not.toContain("Start Deploy?");
});

/** Before the agent starts its run, run-1 is the last run and it ended. */
const beforeAgentRun = () => { server = { moves: [{ ...deploy(true, false), lastRun: run("run-1", false) }], runs: [run("run-1", false)] }; };
/** The agent starts run-2. */
const agentRun = () => { server = { moves: [deploy(true, true)], runs: [run("run-2", true), run("run-1", false)] }; };

test("the run history and the edit dialog follow a pushed frame, and an open draft stays", async () => {
  beforeAgentRun();
  await show("/moves/deploy");
  await push(server.moves, "snapshot");
  expect(button("Stop")).toBeUndefined();

  agentRun();
  await push(server.moves);
  await tick(0);
  expect(button("Stop")).toBeDefined();

  agentChanges();
  await push(server.moves);
  // The pushed last run changed, so the history reads again at once.
  await tick(0);
  expect(button("Stop")).toBeUndefined();

  await click(button("Edit"));
  await tick(0);
  expect(startOption()).toBe("start right away");

  // A frame that arrives while the dialog is open keeps the draft.
  await act(async () => {
    const input = nameInput();
    if (!input) return;
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(input, "My draft");
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
  server = { ...server, moves: [deploy(true, false, "Renamed by agent")] };
  await push(server.moves, "changes", [{ id: "project", name: "Renamed repository" }]);
  expect(nameInput()?.value).toBe("My draft");
  expect(startOption()).toBe("start right away");

  // A dialog opened after the change shows the new values.
  await act(async () => { document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true })); });
  await tick(500);
  await click(button("Edit"));
  await tick(0);
  expect(nameInput()?.value).toBe("Renamed by agent");
  expect(startOption()).toBe("ask before start");
});

test("without the socket, the run history shows an agent run that begins and ends", async () => {
  beforeAgentRun();
  await show("/moves/deploy");
  expect(button("Stop")).toBeUndefined();

  agentRun();
  await tick(3000);
  await tick(0);
  expect(button("Stop")).toBeDefined();

  // The agent ends it and turns off the confirmation.
  agentChanges();
  await tick(3000);
  await tick(0);
  expect(button("Stop")).toBeUndefined();
  expect(page()).toContain("Ended");
});

test("an open run that an agent ends shows as ended with the socket and without it", async () => {
  await show("/moves/deploy/runs/run-2");
  expect(page()).toContain("Terminal");
  agentChanges();
  await tick(3000);
  expect(page()).toContain("Ended");
  expect(page()).toContain("Transcript");

  await act(async () => root.unmount());
  root = createRoot(container);
  server = { moves: [deploy(true, true)], runs: [run("run-2", true), run("run-1", false)] };
  await show("/moves/deploy/runs/run-2");
  await push(server.moves, "snapshot");
  expect(page()).toContain("Terminal");
  agentChanges();
  await push(server.moves);
  expect(page()).toContain("Ended");
});
