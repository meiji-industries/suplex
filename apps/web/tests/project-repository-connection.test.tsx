// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, test, vi } from "vitest";

const api = vi.hoisted(() => ({ readJsonUnchecked: vi.fn() }));
vi.mock("../lib/api.js", async importOriginal => ({ ...(await importOriginal()), ...api }));

import { ProjectRepositoryConnection } from "../features/projects/project-repository-connection.js";

Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });

let root: Root | undefined;

beforeEach(() => {
  api.readJsonUnchecked.mockReset();
});

afterEach(async () => {
  await act(async () => root?.unmount());
  root = undefined;
  document.body.replaceChildren();
});

test("github_app connection renders GitHub App label, Open GitHub link, and hides host disconnect action", async () => {
  api.readJsonUnchecked.mockResolvedValue({
    status: "connected",
    message: "GitHub access, local origin, and base branch are valid.",
    method: "github_app",
    checkout: "ready",
    originRepository: "acme-org/repo",
    login: null,
    companyGithubApp: {
      organization: "acme-org",
      manageUrl: "https://github.com/organizations/acme-org/settings/installations/20",
    },
  });

  const container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  await act(async () => root!.render(
    <ProjectRepositoryConnection projectId="project-1" repository="acme-org/repo" repositoryPath="/tmp/repo" companyId="company-1" canManageCompany />,
  ));

  expect(container.textContent).toContain("GitHub App");
  expect(container.textContent).toContain("This repository uses the acme-org GitHub App.");
  const link = container.querySelector<HTMLAnchorElement>("a");
  expect(link?.textContent).toBe("Open GitHub");
  expect(link?.getAttribute("href")).toBe("https://github.com/organizations/acme-org/settings/installations/20");
  expect(link?.getAttribute("target")).toBe("_blank");
  expect(link?.getAttribute("rel")).toBe("noreferrer");
  expect(container.querySelector('button[aria-label="Disconnect GitHub"]')).toBeNull();
  expect(container.querySelector('button[aria-label="Check again"]')).not.toBeNull();
});

test("personal connection without company app offers Workspace GitHub App link to admins only", async () => {
  api.readJsonUnchecked.mockResolvedValue({
    status: "connected",
    message: "GitHub access, local origin, and base branch are valid.",
    method: "device",
    checkout: "ready",
    originRepository: "acme-org/repo",
    login: "octocat",
    companyGithubApp: null,
  });

  const container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  await act(async () => root!.render(
    <ProjectRepositoryConnection projectId="project-1" repository="acme-org/repo" repositoryPath="/tmp/repo" companyId="company-1" canManageCompany />,
  ));

  expect(container.textContent).toContain("@octocat");
  expect(container.textContent).toContain("This repository uses your personal GitHub sign-in.");
  const addLink = container.querySelector<HTMLAnchorElement>("a");
  expect(addLink?.textContent).toBe("Add a company GitHub App");
  expect(addLink?.getAttribute("href")).toBe("/companies/company-1/settings?company=company-1#github-app");
  expect(container.querySelector('button[aria-label="Disconnect GitHub"]')).not.toBeNull();

  await act(async () => root!.render(
    <ProjectRepositoryConnection projectId="project-1" repository="acme-org/repo" repositoryPath="/tmp/repo" companyId="company-1" canManageCompany={false} />,
  ));
  expect(container.querySelector("a")).toBeNull();
});

test("personal fallback on an organization with a connected GitHub App links to Open GitHub", async () => {
  api.readJsonUnchecked.mockResolvedValue({
    status: "connected",
    message: "GitHub access, local origin, and base branch are valid.",
    method: "device",
    checkout: "ready",
    originRepository: "acme-org/internal-api",
    login: "octocat",
    companyGithubApp: {
      organization: "acme-org",
      manageUrl: "https://github.com/organizations/acme-org/settings/installations/20",
    },
  });

  const container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  await act(async () => root!.render(
    <ProjectRepositoryConnection projectId="project-2" repository="acme-org/internal-api" repositoryPath="/tmp/internal-api" companyId="company-1" />,
  ));

  expect(container.textContent).toContain("@octocat");
  expect(container.textContent).toContain("Select it in GitHub to use the acme-org GitHub App.");
  const link = container.querySelector<HTMLAnchorElement>("a");
  expect(link?.textContent).toBe("Open GitHub");
  expect(link?.getAttribute("href")).toBe("https://github.com/organizations/acme-org/settings/installations/20");
  expect(link?.getAttribute("target")).toBe("_blank");
});
