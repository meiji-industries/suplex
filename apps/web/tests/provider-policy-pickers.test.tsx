// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, test, vi } from "vitest";

const api = vi.hoisted(() => ({ readJsonUnchecked: vi.fn() }));
vi.mock("../lib/api.js", async importOriginal => ({ ...(await importOriginal<object>()), readJsonUnchecked: api.readJsonUnchecked }));
vi.mock("../shell/company-context.js", () => {
  const context = () => ({ user: { id: "user-a", role: "admin" }, currentCompany: { id: "company-a" }, avatars: {} });
  return { useCompanyContext: context, useOptionalCompanyContext: context };
});
vi.mock("../components/app/entity-avatar.js", () => ({ EntityAvatar: () => null }));

import type { MoveResponse } from "../contracts/generated/MoveResponse.js";
import { MoveDialog } from "../features/moves/move-dialog.js";
import { isProfileAllowed } from "../features/projects/lib/provider-policy.js";
import type { ApiProfile, ApiProject } from "../shell/view-shared.js";

const namedOnly = { allowedProviders: [], allowedInstanceIds: ["inst_named"] };
const cascade = { id: "profile_cascade", name: "Cascade agent", role: "worker", avatarSeed: "seed", provider: "codex", model: "m", reasoningLevel: "medium", serviceTier: "default", providerInstanceId: null, accountMode: "cascade", archivedAt: null, createdAt: "", updatedAt: "" } as unknown as ApiProfile;
const project = { id: "project", companyId: "company-a", name: "Project", providerPolicy: namedOnly, workerProfileId: "profile_other", rootProfileId: "profile_other", integration: null } as unknown as ApiProject;
const move: MoveResponse = {
  id: "move", companyId: "company-a", projectId: "project", name: "Move", prompt: "Prompt", runner: "prompt", profileId: "profile_cascade", confirm: false,
  workflow: "standard", deliveryTarget: "pull_request_ready", runProjectTests: true, visualEvidence: "off", inputs: [], lastRun: null, createdAt: "", updatedAt: "", archivedAt: null,
};

let root: Root | undefined;
const settle = () => act(async () => { for (let index = 0; index < 5; index += 1) await new Promise(resolve => setTimeout(resolve, 0)); });

function serve(instances: { id: string; provider: string; label: string }[] | "fail") {
  api.readJsonUnchecked.mockImplementation(async (url: string) => {
    if (url === "/api/profiles") return { profiles: [cascade] };
    if (url === "/api/projects/project/provider-instances") {
      if (instances === "fail") throw new Error("Service unavailable");
      return { instances };
    }
    return {};
  });
}

async function agentLabel(): Promise<string> {
  const container = document.createElement("div");
  document.body.append(container);
  const mounted = createRoot(container);
  root = mounted;
  await act(async () => mounted.render(<MoveDialog companyId="company-a" projects={[project]} move={move} open onOpenChange={() => undefined} onSaved={() => undefined} onDeleted={() => undefined} onArchived={() => undefined} />));
  await settle();
  return document.body.querySelector('button[aria-label="Agent"]')?.textContent ?? "";
}

beforeEach(() => { Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true }); api.readJsonUnchecked.mockReset(); });
afterEach(async () => { const mounted = root; root = undefined; if (mounted) await act(async () => mounted.unmount()); document.body.replaceChildren(); });

test("a cascading agent is allowed when the project allows one of its provider's named logins", () => {
  const instances = [{ id: "inst_named", provider: "codex" as const }];
  expect(isProfileAllowed(namedOnly, cascade, instances)).toBe(true);
  expect(isProfileAllowed(namedOnly, cascade, [{ id: "inst_named", provider: "claude-code" as const }])).toBe(false);
  expect(isProfileAllowed(namedOnly, cascade, [])).toBe(false);
  expect(isProfileAllowed({ allowedProviders: ["codex"], allowedInstanceIds: [] }, cascade, [])).toBe(true);
  expect(isProfileAllowed(namedOnly, { provider: "codex", providerInstanceId: "inst_named" }, [])).toBe(true);
  expect(isProfileAllowed(namedOnly, { provider: "codex", providerInstanceId: null }, [])).toBe(false);
  // Unknown named logins keep a cascading agent allowed; a pinned or System agent is still checked.
  expect(isProfileAllowed(namedOnly, cascade, null)).toBe(true);
  expect(isProfileAllowed(namedOnly, { provider: "codex", providerInstanceId: null }, null)).toBe(false);
  expect(isProfileAllowed(namedOnly, { provider: "codex", providerInstanceId: "inst_other" }, null)).toBe(false);
});

test("the move picker reads the project's named logins and lists the cascading agent", async () => {
  serve([{ id: "inst_named", provider: "codex", label: "Named" }]);
  expect(await agentLabel()).toBe("Cascade agent");
  expect(api.readJsonUnchecked).toHaveBeenCalledWith("/api/projects/project/provider-instances", expect.objectContaining({ signal: expect.any(AbortSignal) }));
});

test("the move picker omits the cascading agent when the project allows no login of its provider", async () => {
  serve([{ id: "inst_named", provider: "claude-code", label: "Named" }]);
  expect(await agentLabel()).toBe("profile_cascade");
});

test("a failed named-login read keeps the cascading agent of a named-only project selected", async () => {
  serve("fail");
  expect(await agentLabel()).toBe("Cascade agent");
});
