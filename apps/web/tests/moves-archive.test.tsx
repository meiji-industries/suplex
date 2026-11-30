/**
 * @vitest-environment happy-dom
 * @vitest-environment-options { "url": "https://suplex.test/moves" }
 */
import { QueryClient, QueryClientProvider, notifyManager } from "@tanstack/react-query";
import { act, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, test, vi } from "vitest";

import type { MoveResponse } from "../contracts/generated/MoveResponse.js";
import { MovesView } from "../features/moves/moves.js";
import { TaskDataProvider } from "../features/tasks/task-data.js";
import { useRegisteredCommandMenuActions } from "../shell/command-menu-actions.js";

vi.mock("../shell/company-context.js", () => {
  const context = () => ({ user: { id: "user-a", role: "admin" }, currentCompany: { id: "company-a" }, avatars: {} });
  return { useCompanyContext: context, useOptionalCompanyContext: context };
});
vi.mock("../shell/application-frame.js", () => ({ ApplicationFrame: ({ headerPrimary, children }: { headerPrimary?: ReactNode; children: ReactNode }) => <>{headerPrimary}{children}</> }));
vi.mock("../components/app/entity-avatar.js", () => ({ EntityAvatar: () => null }));
vi.mock("../features/tasks/lib/task-sync-api.js", () => ({ openTaskSync: () => ({ close: () => undefined, watch: () => undefined }) }));

const at = "2026-09-08T00:00:00.000Z";
const moveFor = (id: string, name: string, archivedAt: string | null = null): MoveResponse => ({
  id, companyId: "company-a", projectId: "project", name, prompt: `Prompt for ${name}`, runner: "prompt", profileId: null, confirm: true,
  workflow: "standard", deliveryTarget: "pull_request_ready", runProjectTests: true, visualEvidence: "off", inputs: [], lastRun: null, createdAt: at, updatedAt: at, archivedAt,
});

/** What the server stores. Archive and unarchive change it. */
let moves: MoveResponse[];
/** A live run makes Suplex refuse the archive of this move. */
let liveMove: string | null;
let fetch: ReturnType<typeof vi.fn<(url: string, init?: RequestInit) => Promise<Response>>>;
let root: Root;
let container: HTMLDivElement;
let client: QueryClient;
let actions: ReturnType<typeof useRegisteredCommandMenuActions> = [];

const json = (value: unknown, status = 200) => new Response(JSON.stringify(value), { status, headers: { "content-type": "application/json" } });
const rows = () => Array.from(document.body.querySelectorAll("[data-move-row]")).map(row => row.textContent ?? "");
const buttons = () => Array.from(document.body.querySelectorAll("button"));
const button = (label: string) => buttons().find(element => element.textContent === label || element.getAttribute("aria-label") === label);
const tab = (label: string) => Array.from(document.body.querySelectorAll<HTMLElement>('[role="tab"]')).find(element => element.textContent === label);
const menuItems = () => Array.from(document.body.querySelectorAll<HTMLElement>('[role="menuitem"]'));
const settle = () => act(async () => { for (let index = 0; index < 5; index += 1) await new Promise(resolve => setTimeout(resolve, 0)); });
const click = async (element: Element | undefined) => { await act(async () => { (element as HTMLElement | undefined)?.click(); }); await settle(); };
const posted = (path: string) => fetch.mock.calls.filter(([url, init]) => url.endsWith(path) && init?.method === "POST").length;

/** Reads what the mounted views add to the command menu. */
function CommandMenuProbe(): null {
  actions = useRegisteredCommandMenuActions();
  return null;
}

async function show(path: string) {
  window.history.replaceState({}, "", path);
  await act(async () => root.render(<QueryClientProvider client={client}><TaskDataProvider><MovesView /><CommandMenuProbe /></TaskDataProvider></QueryClientProvider>));
  await settle();
}

beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  notifyManager.setScheduler(queueMicrotask);
  moves = [moveFor("deploy", "Deploy"), moveFor("review", "Review"), moveFor("old", "Old cleanup", at)];
  liveMove = null;
  fetch = vi.fn(async (url: string, init?: RequestInit) => {
    const { pathname, searchParams } = new URL(url, "https://suplex.test");
    const change = /^\/api\/moves\/([^/]+)\/(archive|unarchive)$/.exec(pathname);
    if (change && init?.method === "POST") {
      const id = decodeURIComponent(change[1] ?? "");
      if (change[2] === "archive" && id === liveMove) return json({ error: "A run of this move is live. Stop the run before you archive the move", code: "move_run_live" }, 409);
      moves = moves.map(move => move.id === id ? { ...move, archivedAt: change[2] === "archive" ? move.archivedAt ?? "2026-10-01T00:00:00.000Z" : null } : move);
      return json(moves.find(move => move.id === id));
    }
    if (pathname === "/api/companies/company-a/moves") return json({ moves: moves.filter(move => Boolean(move.archivedAt) === (searchParams.get("archived") === "true")).sort((left, right) => left.name.localeCompare(right.name)) });
    if (pathname.endsWith("/runs")) return json({ runs: [] });
    if (pathname === "/api/companies/company-a/projects") return json({ projects: [{ id: "project", name: "Repository" }] });
    if (pathname === "/api/profiles") return json({ profiles: [] });
    return json({ tasks: [] });
  });
  vi.stubGlobal("fetch", fetch);
  client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  container = document.createElement("div"); document.body.append(container); root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  client.clear(); container.remove(); document.body.innerHTML = "";
  notifyManager.setScheduler(callback => setTimeout(callback, 0));
  vi.unstubAllGlobals(); vi.restoreAllMocks();
});

test("the default views leave out archived moves, and the Archived view lists them in the URL", async () => {
  await show("/moves");
  expect(rows()).toEqual([expect.stringContaining("Deploy"), expect.stringContaining("Review")]);
  for (const label of ["Live", "Ended"]) {
    await click(tab(label));
    expect(rows().some(row => row.includes("Old cleanup"))).toBe(false);
  }

  await click(tab("Archived"));
  expect(rows()).toEqual([expect.stringContaining("Old cleanup")]);
  expect(new URLSearchParams(window.location.search).get("archived")).toBe("1");
  // An archived move offers no Start, and its menu offers Unarchive.
  expect(button("Start")).toBeUndefined();
  await click(button("Old cleanup actions"));
  expect(menuItems().map(item => item.textContent)).toEqual(["Edit", "Unarchive", "Delete"]);
  await click(menuItems().find(item => item.textContent === "Unarchive"));
  expect(posted("/api/moves/old/unarchive")).toBe(1);
  expect(rows()).toEqual([]);
  expect(document.body.textContent).toContain("No archived moves");

  await click(tab("All"));
  expect(window.location.search).toBe("");
  expect(rows()).toEqual([expect.stringContaining("Deploy"), expect.stringContaining("Old cleanup"), expect.stringContaining("Review")]);
});

test("a link to the Archived view opens it", async () => {
  await show("/moves?archived=1");
  expect(tab("Archived")?.getAttribute("aria-selected")).toBe("true");
  expect(rows()).toEqual([expect.stringContaining("Old cleanup")]);
});

test("Archive in a row menu moves the move to the Archived view, and a refusal shows the reason", async () => {
  await show("/moves");
  await click(button("Review actions"));
  expect(menuItems().map(item => item.textContent)).toEqual(["Edit", "Archive", "Delete"]);
  await click(menuItems().find(item => item.textContent === "Archive"));
  expect(posted("/api/moves/review/archive")).toBe(1);
  expect(rows()).toEqual([expect.stringContaining("Deploy")]);
  await click(tab("Archived"));
  expect(rows()).toEqual([expect.stringContaining("Old cleanup"), expect.stringContaining("Review")]);

  await click(tab("All"));
  liveMove = "deploy";
  await click(button("Deploy actions"));
  await click(menuItems().find(item => item.textContent === "Archive"));
  expect(document.body.textContent).toContain("A run of this move is live. Stop the run before you archive the move");
  expect(rows()).toEqual([expect.stringContaining("Deploy")]);
});

test("the move dialog archives the move it edits", async () => {
  await show("/moves");
  await click(button("Deploy actions"));
  await click(menuItems().find(item => item.textContent === "Edit"));
  await click(Array.from(document.body.querySelectorAll('[role="dialog"] button')).find(element => element.textContent === "Archive"));
  expect(posted("/api/moves/deploy/archive")).toBe(1);
  expect(document.body.querySelector('[role="dialog"]')).toBeNull();
  expect(rows()).toEqual([expect.stringContaining("Review")]);
});

test("an archived move page offers Unarchive and no Start, and the command menu has Unarchive move", async () => {
  await show("/moves/old");
  expect(document.body.textContent).toContain("Archived");
  expect(button("Start")).toBeUndefined();
  expect(button("Run now")).toBeUndefined();
  expect(actions.map(action => action.label)).toEqual(["Unarchive move"]);

  await act(async () => { actions[0]?.run(); });
  await settle();
  expect(posted("/api/moves/old/unarchive")).toBe(1);
  expect(button("Start")).toBeDefined();
  expect(actions.map(action => action.label)).toEqual(["Archive move"]);

  await act(async () => { actions[0]?.run(); });
  await settle();
  expect(posted("/api/moves/old/archive")).toBe(1);
  expect(actions.map(action => action.label)).toEqual(["Unarchive move"]);
});

test("the command menu has Archive move only while a move is open", async () => {
  await show("/moves");
  expect(actions).toEqual([]);
  await show("/moves/deploy");
  expect(actions.map(action => action.label)).toEqual(["Archive move"]);
  // Leaving the Moves view removes its entries.
  await act(async () => root.render(<CommandMenuProbe />));
  expect(actions).toEqual([]);
});
