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

vi.mock("../shell/company-context.js", () => {
  const context = () => ({ user: { id: "user-a", role: "admin" }, currentCompany: { id: "company-a" }, avatars: {} });
  return { useCompanyContext: context, useOptionalCompanyContext: context };
});
vi.mock("../shell/application-frame.js", () => ({ ApplicationFrame: ({ headerPrimary, children }: { headerPrimary?: ReactNode; children: ReactNode }) => <>{headerPrimary}{children}</> }));
vi.mock("../components/app/entity-avatar.js", () => ({ EntityAvatar: () => null }));
vi.mock("../features/tasks/lib/task-sync-api.js", () => ({ openTaskSync: () => ({ close: () => undefined, watch: () => undefined }) }));

const at = "2026-09-08T00:00:00.000Z";
const moveFor = (id: string, name: string): MoveResponse => ({
  id, companyId: "company-a", projectId: "project", name, prompt: `Prompt for ${name}`, runner: "prompt", profileId: null, confirm: true,
  workflow: "standard", deliveryTarget: "pull_request_ready", runProjectTests: true, visualEvidence: "off", inputs: [], lastRun: null, createdAt: at, updatedAt: at, archivedAt: null,
});

/** What the server stores. A save changes it. */
let moves: MoveResponse[];
let fetch: ReturnType<typeof vi.fn<(url: string, init?: RequestInit) => Promise<Response>>>;
let root: Root;
let container: HTMLDivElement;
let client: QueryClient;

const json = (value: unknown, status = 200) => new Response(JSON.stringify(value), { status, headers: { "content-type": "application/json" } });
const rows = () => Array.from(document.body.querySelectorAll("[data-move-row]")).map(row => row.textContent ?? "");
const button = (label: string) => Array.from(document.body.querySelectorAll("button")).find(element => element.textContent === label || element.getAttribute("aria-label") === label);
const menuItems = () => Array.from(document.body.querySelectorAll<HTMLElement>('[role="menuitem"]'));
const dialogTitle = () => document.body.querySelector('[role="dialog"] [data-slot="dialog-title"]')?.textContent;
const nameInput = () => document.body.querySelector<HTMLInputElement>('input[aria-label="Move name"]');
const settle = () => act(async () => { for (let index = 0; index < 5; index += 1) await new Promise(resolve => setTimeout(resolve, 0)); });
const click = async (element: Element | undefined) => { await act(async () => { (element as HTMLElement | undefined)?.click(); }); await settle(); };
const type = (value: string) => act(async () => {
  const input = nameInput();
  if (!input) return;
  Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(input, value);
  input.dispatchEvent(new Event("input", { bubbles: true }));
});
const submit = async () => { await act(async () => { nameInput()?.form?.requestSubmit(); }); await settle(); };

async function show(path: string) {
  window.history.replaceState({}, "", path);
  await act(async () => root.render(<QueryClientProvider client={client}><TaskDataProvider><MovesView /></TaskDataProvider></QueryClientProvider>));
  await settle();
}

beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  notifyManager.setScheduler(queueMicrotask);
  moves = [moveFor("deploy", "Deploy"), moveFor("review", "Review")];
  fetch = vi.fn(async (url: string, init?: RequestInit) => {
    const path = new URL(url, "https://suplex.test").pathname;
    const single = /^\/api\/moves\/([^/]+)$/.exec(path);
    if (single && init?.method === "DELETE") {
      moves = moves.filter(move => move.id !== decodeURIComponent(single[1] ?? ""));
      return new Response(null, { status: 204 });
    }
    if (single && init?.method === "PATCH") {
      const id = decodeURIComponent(single[1] ?? "");
      const updated = { ...moveFor(id, ""), ...JSON.parse(String(init.body)) as Partial<MoveResponse> };
      moves = moves.map(move => move.id === id ? updated : move);
      return json(updated);
    }
    if (path === "/api/companies/company-a/moves" && init?.method === "POST") {
      const created = { ...moveFor("created", ""), ...JSON.parse(String(init.body)) as Partial<MoveResponse> };
      moves = [...moves, created];
      return json(created, 201);
    }
    if (path === "/api/companies/company-a/moves") return json({ moves: moves.filter(move => Boolean(move.archivedAt) === url.includes("archived=true")) });
    if (path.endsWith("/runs")) return json({ runs: [] });
    if (path === "/api/companies/company-a/projects") return json({ projects: [{ id: "project", name: "Repository" }] });
    if (path === "/api/profiles") return json({ profiles: [] });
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

test("Edit in a row menu opens that move, and a save stays on the index with the new name", async () => {
  await show("/moves");
  expect(rows()).toEqual([expect.stringContaining("Deploy"), expect.stringContaining("Review")]);

  await click(button("Review actions"));
  expect(menuItems().map(item => item.textContent)).toEqual(["Edit", "Archive", "Delete"]);
  await click(menuItems()[0]);
  expect(dialogTitle()).toBe("Edit move");
  expect(nameInput()?.value).toBe("Review");

  await type("Review the changes");
  await submit();
  expect(fetch.mock.calls.some(([url, init]) => url.endsWith("/api/moves/review") && init?.method === "PATCH")).toBe(true);
  expect(window.location.pathname).toBe("/moves");
  expect(nameInput()).toBeNull();
  expect(rows()).toEqual([expect.stringContaining("Deploy"), expect.stringContaining("Review the changes")]);
});

test("Delete in the dialog opened from the index returns to an updated index", async () => {
  await show("/moves");
  await click(button("Review actions"));
  await click(menuItems().find(item => item.textContent === "Edit"));
  await click(Array.from(document.body.querySelectorAll('[role="dialog"] button')).find(element => element.textContent === "Delete"));
  await click(Array.from(document.body.querySelectorAll('[role="alertdialog"] button')).find(element => element.textContent === "Delete"));
  expect(fetch.mock.calls.some(([url, init]) => url.endsWith("/api/moves/review") && init?.method === "DELETE")).toBe(true);
  expect(window.location.pathname).toBe("/moves");
  expect(nameInput()).toBeNull();
  expect(rows()).toEqual([expect.stringContaining("Deploy")]);
});

test("a new move opens its detail page after it is created", async () => {
  await show("/moves");
  await click(button("New move"));
  expect(dialogTitle()).toBe("New move");
  await type("Release");
  await act(async () => {
    const prompt = document.body.querySelector<HTMLTextAreaElement>('textarea[aria-label="Prompt"]');
    if (!prompt) return;
    Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")?.set?.call(prompt, "Prepare the release");
    prompt.dispatchEvent(new Event("input", { bubbles: true }));
  });
  await submit();
  expect(window.location.pathname).toBe("/moves/created");
});

test("a save from the detail page stays on the detail page", async () => {
  await show("/moves/deploy");
  await click(button("Edit"));
  expect(dialogTitle()).toBe("Edit move");
  await type("Deploy now");
  await submit();
  expect(window.location.pathname).toBe("/moves/deploy");
  expect(nameInput()).toBeNull();
});
