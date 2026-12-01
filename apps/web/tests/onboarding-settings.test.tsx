// @vitest-environment happy-dom
import { act, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, test, vi } from "vitest";

const fixture = vi.hoisted(() => ({
  role: "admin",
  company: { id: "company-1", name: "Acme", issueCode: "ACME", status: "active" },
  stepsComplete: true,
}));

const appApi = vi.hoisted(() => ({
  readCompanyGithubApp: vi.fn(),
}));

vi.mock("../shell/company-context.js", () => ({
  useCompanyContext: () => ({
    currentCompany: fixture.company,
    user: { id: "user-1", role: fixture.role, displayName: "Ada", username: "ada", avatarSeed: "ada", title: "" },
  }),
}));

vi.mock("../features/onboarding/onboarding.js", async importOriginal => ({
  ...(await importOriginal()),
  useOnboardingData: () => ({
    state: { company: fixture.company, checks: [], providers: [], profiles: [], projects: [] },
    loading: false,
    error: "",
    reload: vi.fn(async () => undefined),
  }),
  stepComplete: () => fixture.stepsComplete,
}));

vi.mock("../features/settings/company-github-app-api.js", () => appApi);
vi.mock("../features/settings/settings-layout.js", async importOriginal => ({
  ...(await importOriginal()),
  SettingsLayout: ({ children }: { children: ReactNode }) => <div>{children}</div>,
}));

import { OnboardingSettingsView } from "../features/settings/onboarding-settings.js";

Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });

let root: Root | undefined;

beforeEach(() => {
  fixture.role = "admin";
  fixture.stepsComplete = true;
  appApi.readCompanyGithubApp.mockReset();
});

afterEach(async () => {
  await act(async () => root?.unmount());
  root = undefined;
  document.body.replaceChildren();
});

test("renders optional recommended GitHub App row without counting it as a required onboarding step", async () => {
  appApi.readCompanyGithubApp.mockResolvedValue({ organization: null, installUrl: null, manageUrl: null });

  const container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  await act(async () => root!.render(<OnboardingSettingsView />));

  expect(container.textContent).toContain("4 of 4 steps complete");
  expect(container.textContent).toContain("Recommended");
  expect(container.textContent).toContain("Optional");
  const link = container.querySelector<HTMLAnchorElement>('a[href="/companies/company-1/settings?company=company-1#github-app"]');
  expect(link?.textContent).toBe("Add GitHub App");
});

test("reflects pending and connected GitHub App states and links to Workspace settings", async () => {
  appApi.readCompanyGithubApp.mockResolvedValue({
    organization: null,
    installUrl: "https://github.com/apps/suplex/installations/new",
    manageUrl: null,
  });

  const container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  await act(async () => root!.render(<OnboardingSettingsView />));

  expect(container.textContent).toContain("Setup started");
  expect(container.querySelector<HTMLAnchorElement>('a[href="/companies/company-1/settings?company=company-1#github-app"]')?.textContent)
    .toBe("Continue setup");

  appApi.readCompanyGithubApp.mockResolvedValue({
    organization: "acme-org",
    installUrl: null,
    manageUrl: "https://github.com/organizations/acme-org/settings/installations/20",
  });
  const fresh = document.createElement("div");
  document.body.append(fresh);
  const freshRoot = createRoot(fresh);
  await act(async () => freshRoot.render(<OnboardingSettingsView />));
  expect(fresh.textContent).toContain("Connected to acme-org.");
  expect(fresh.querySelector<HTMLAnchorElement>('a[href="/companies/company-1/settings?company=company-1#github-app"]')?.textContent)
    .toBe("Open Workspace");
  await act(async () => freshRoot.unmount());
});

test("hides Recommended GitHub App section for non-admin users", async () => {
  fixture.role = "member";
  const container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  await act(async () => root!.render(<OnboardingSettingsView />));

  expect(appApi.readCompanyGithubApp).not.toHaveBeenCalled();
  expect(container.textContent).not.toContain("Recommended");
  expect(container.textContent).not.toContain("GitHub App");
});
