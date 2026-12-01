// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, test, vi } from "vitest";

const api = vi.hoisted(() => ({ readJsonUnchecked: vi.fn() }));
vi.mock("../lib/api.js", async importOriginal => ({ ...(await importOriginal()), ...api }));

import { CompanyGithubApp } from "../features/settings/company-github-app.js";

Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });

let root: Root | undefined;

beforeEach(() => {
  api.readJsonUnchecked.mockReset();
  window.history.replaceState(null, "", "/companies/company-1/settings");
});

afterEach(async () => {
  await act(async () => root?.unmount());
  root = undefined;
  document.body.replaceChildren();
  vi.restoreAllMocks();
});

function setInputValue(input: HTMLInputElement, value: string): void {
  const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
  setter?.call(input, value);
  input.dispatchEvent(new Event("input", { bubbles: true }));
}

function findButton(label: string): HTMLButtonElement | undefined {
  return Array.from(document.querySelectorAll("button")).find(button => button.textContent?.trim() === label);
}

test("unconnected state submits a manifest POST form to GitHub", async () => {
  api.readJsonUnchecked.mockImplementation(async (url: string, init?: RequestInit) => {
    if (!init?.method && url === "/api/companies/company-1/github-app") {
      return { organization: null, installUrl: null, manageUrl: null };
    }
    if (init?.method === "POST" && url === "/api/companies/company-1/github-app") {
      return {
        action: "https://github.com/organizations/acme-org/settings/apps/new?state=state-1",
        manifest: "{\"name\":\"Suplex\"}",
      };
    }
    return {};
  });
  let submittedForm: HTMLFormElement | undefined;
  vi.spyOn(HTMLFormElement.prototype, "submit").mockImplementation(function (this: HTMLFormElement) {
    submittedForm = this;
  });

  const container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  await act(async () => root!.render(<CompanyGithubApp companyId="company-1" />));

  expect(container.textContent).toContain("Recommended");
  expect(container.textContent).toContain("Optional");

  const input = container.querySelector<HTMLInputElement>('input[aria-label="GitHub organization login"]');
  expect(input).not.toBeNull();
  await act(async () => {
    setInputValue(input!, " acme-org ");
  });
  const form = input!.closest("form")!;
  await act(async () => {
    form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
  });

  expect(api.readJsonUnchecked).toHaveBeenCalledWith(
    "/api/companies/company-1/github-app",
    { method: "POST", body: JSON.stringify({ organization: "acme-org" }) },
  );
  expect(submittedForm).toBeDefined();
  expect(submittedForm?.method).toBe("post");
  expect(submittedForm?.action).toBe("https://github.com/organizations/acme-org/settings/apps/new?state=state-1");
  const manifestInput = submittedForm?.querySelector<HTMLInputElement>('input[name="manifest"]');
  expect(manifestInput?.value).toBe("{\"name\":\"Suplex\"}");
});

test("pending state checks connection with server error display and cancels setup", async () => {
  let pending = true;
  api.readJsonUnchecked.mockImplementation(async (url: string, init?: RequestInit) => {
    if (!init?.method && url === "/api/companies/company-1/github-app") {
      return pending
        ? { organization: null, installUrl: "https://github.com/apps/suplex-app/installations/new", manageUrl: null }
        : { organization: null, installUrl: null, manageUrl: null };
    }
    if (init?.method === "POST" && url === "/api/companies/company-1/github-app/verify") {
      throw new Error("Select at least one repository in GitHub, then check the connection again.");
    }
    if (init?.method === "DELETE" && url === "/api/companies/company-1/github-app/setup") {
      pending = false;
      return {};
    }
    return {};
  });

  const container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  await act(async () => root!.render(<CompanyGithubApp companyId="company-1" />));

  const continueLink = container.querySelector<HTMLAnchorElement>("a");
  expect(continueLink?.getAttribute("href")).toBe("https://github.com/apps/suplex-app/installations/new");
  expect(continueLink?.getAttribute("target")).toBe("_blank");
  expect(continueLink?.getAttribute("rel")).toBe("noreferrer");
  expect(container.textContent).toContain("Setup started");

  await act(async () => findButton("Check connection")?.click());
  expect(container.querySelector('[role="alert"]')?.textContent).toBe(
    "Select at least one repository in GitHub, then check the connection again.",
  );

  await act(async () => findButton("Cancel setup")?.click());
  expect(api.readJsonUnchecked).toHaveBeenCalledWith(
    "/api/companies/company-1/github-app/setup",
    { method: "DELETE" },
  );
  expect(findButton("Add GitHub App")).toBeDefined();
});

test("connected state opens GitHub in a new tab and requires confirmation before deleting", async () => {
  let connected = true;
  api.readJsonUnchecked.mockImplementation(async (url: string, init?: RequestInit) => {
    if (!init?.method && url === "/api/companies/company-1/github-app") {
      return connected
        ? {
            organization: "acme-org",
            installUrl: null,
            manageUrl: "https://github.com/organizations/acme-org/settings/installations/20",
          }
        : { organization: null, installUrl: null, manageUrl: null };
    }
    if (init?.method === "DELETE" && url === "/api/companies/company-1/github-app") {
      connected = false;
      return {};
    }
    return {};
  });

  const container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  await act(async () => root!.render(<CompanyGithubApp companyId="company-1" />));

  const openLink = container.querySelector<HTMLAnchorElement>("a");
  expect(openLink?.getAttribute("href")).toBe("https://github.com/organizations/acme-org/settings/installations/20");
  expect(openLink?.getAttribute("target")).toBe("_blank");
  expect(openLink?.getAttribute("rel")).toBe("noreferrer");
  expect(container.textContent).toContain("Connected");

  await act(async () => findButton("Delete connection")?.click());
  expect(api.readJsonUnchecked.mock.calls.some(([, init]) => init?.method === "DELETE")).toBe(false);
  expect(document.body.textContent).toContain("Delete the GitHub App connection?");

  const confirmButtons = Array.from(document.querySelectorAll("button")).filter(
    button => button.textContent?.trim() === "Delete connection",
  );
  expect(confirmButtons.length).toBeGreaterThanOrEqual(2);
  await act(async () => confirmButtons.at(-1)?.click());

  expect(api.readJsonUnchecked).toHaveBeenCalledWith(
    "/api/companies/company-1/github-app",
    { method: "DELETE" },
  );
  expect(findButton("Add GitHub App")).toBeDefined();
});

test("initial githubApp=error query parameter displays an error and strips the query parameter", async () => {
  window.history.replaceState(null, "", "/companies/company-1/settings?githubApp=error&tab=workspace#github-app");
  api.readJsonUnchecked.mockResolvedValue({ organization: null, installUrl: null, manageUrl: null });

  const container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  await act(async () => root!.render(<CompanyGithubApp companyId="company-1" />));

  expect(container.querySelector('[role="alert"]')?.textContent).toBe(
    "Suplex could not verify the GitHub App. Retry the setup.",
  );
  expect(window.location.search).toBe("?tab=workspace");
  expect(window.location.hash).toBe("#github-app");
});
