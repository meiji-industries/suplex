// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, expect, test, vi } from "vitest";

import { ExperimentsSettingsContent } from "../features/settings/experiments-settings.js";

let root: Root | undefined;
afterEach(async () => {
  await act(async () => root?.unmount());
  root = undefined;
  document.body.replaceChildren();
  vi.unstubAllGlobals();
});

test("lists experiments from the server and toggles one", async () => {
  const fetch = vi.fn(async (url: string, init?: RequestInit) => {
    if (url === "/api/admin/experiments" && !init?.method) {
      return new Response(JSON.stringify({
        experiments: [
          {
            key: "today-page",
            label: "Today page",
            description: "Show the Today page in the navigation.",
            enabled: false,
            overriddenByEnv: false,
          },
          {
            key: "antigravity",
            label: "Antigravity",
            description: "Use Google Antigravity CLI as a local provider.",
            enabled: true,
            overriddenByEnv: true,
            envOverride: "SUPLEX_ANTIGRAVITY",
          },
        ],
      }), { status: 200, headers: { "content-type": "application/json" } });
    }
    if (url === "/api/admin/experiments/today-page" && init?.method === "PUT") {
      const body = JSON.parse(String(init.body)) as { enabled: boolean };
      return new Response(JSON.stringify({
        key: "today-page",
        label: "Today page",
        description: "Show the Today page in the navigation.",
        enabled: body.enabled,
        overriddenByEnv: false,
      }), { status: 200, headers: { "content-type": "application/json" } });
    }
    if (url === "/api/experiments") {
      return new Response(JSON.stringify({ todayPage: true, hostTerminal: false }), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    }
    return new Response("Not found", { status: 404 });
  });
  vi.stubGlobal("fetch", fetch);

  const container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  await act(async () => root!.render(<ExperimentsSettingsContent />));

  const switches = container.querySelectorAll<HTMLElement>('[role="switch"]');
  expect(switches).toHaveLength(2);
  const [todaySwitch, agySwitch] = [switches[0]!, switches[1]!];
  expect(todaySwitch.getAttribute("aria-checked")).toBe("false");
  expect(todaySwitch.hasAttribute("data-disabled")).toBe(false);
  expect(agySwitch.getAttribute("aria-checked")).toBe("true");
  expect(agySwitch.hasAttribute("data-disabled")).toBe(true);
  expect(container.textContent).toContain("SUPLEX_ANTIGRAVITY=1 on this host keeps this experiment on.");

  await act(async () => todaySwitch.click());

  const put = fetch.mock.calls.find(([url, init]) => url === "/api/admin/experiments/today-page" && init?.method === "PUT");
  expect(put).toBeDefined();
  expect(JSON.parse(String(put?.[1]?.body))).toEqual({ enabled: true });
  expect(todaySwitch.getAttribute("aria-checked")).toBe("true");
});

test("a failed save puts the switch back and shows a message", async () => {
  const fetch = vi.fn(async (url: string, init?: RequestInit) => {
    if (url === "/api/admin/experiments" && !init?.method) {
      return new Response(JSON.stringify({
        experiments: [{
          key: "today-page",
          label: "Today page",
          description: "Show the Today page in the navigation.",
          enabled: false,
          overriddenByEnv: false,
        }],
      }), { status: 200, headers: { "content-type": "application/json" } });
    }
    return new Response(JSON.stringify({ error: "Internal server error" }), {
      status: 500,
      headers: { "content-type": "application/json" },
    });
  });
  vi.stubGlobal("fetch", fetch);

  const container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  await act(async () => root!.render(<ExperimentsSettingsContent />));

  const toggle = container.querySelector<HTMLElement>('[role="switch"]')!;
  await act(async () => toggle.click());

  expect(fetch.mock.calls.some(([url, init]) => url === "/api/admin/experiments/today-page" && init?.method === "PUT")).toBe(true);
  expect(toggle.getAttribute("aria-checked")).toBe("false");
  expect(toggle.hasAttribute("data-disabled")).toBe(false);
  expect(container.querySelector('[role="status"]')?.textContent).toBeTruthy();
});
