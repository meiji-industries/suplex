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

test("github_app connection renders GitHub App label without the host disconnect action", async () => {
  api.readJsonUnchecked.mockResolvedValue({
    status: "connected",
    message: "GitHub access, local origin, and base branch are valid.",
    method: "github_app",
    checkout: "ready",
    originRepository: "acme-org/repo",
    login: null,
  });

  const container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  await act(async () => root!.render(
    <ProjectRepositoryConnection projectId="project-1" repository="acme-org/repo" repositoryPath="/tmp/repo" />,
  ));

  expect(container.textContent).toContain("GitHub App");
  expect(container.querySelector('button[aria-label="Disconnect GitHub"]')).toBeNull();
  expect(container.querySelector('button[aria-label="Check again"]')).not.toBeNull();
});

test("device connection renders the user login and keeps the host disconnect action", async () => {
  api.readJsonUnchecked.mockResolvedValue({
    status: "connected",
    message: "GitHub access, local origin, and base branch are valid.",
    method: "device",
    checkout: "ready",
    originRepository: "acme-org/repo",
    login: "octocat",
  });

  const container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  await act(async () => root!.render(
    <ProjectRepositoryConnection projectId="project-1" repository="acme-org/repo" repositoryPath="/tmp/repo" />,
  ));

  expect(container.textContent).toContain("@octocat");
  expect(container.querySelector('button[aria-label="Disconnect GitHub"]')).not.toBeNull();
});
