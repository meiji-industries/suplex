import { expect, test } from "vitest";

import type { ApiUser } from "../lib/api.js";
import { buildSettingsGroups, type SettingsNavGroup } from "../features/settings/settings-nav.js";

const admin: ApiUser = { id: "user-1", displayName: "Admin", title: "", username: "admin", avatarSeed: "seed", role: "admin", status: "active", companyIds: ["company-1"] };
const member: ApiUser = { ...admin, id: "user-2", username: "member", role: "member" };

const titles = (groups: SettingsNavGroup[]): string[] => groups.map((group) => group.title);
const items = (groups: SettingsNavGroup[], title: string): string[] =>
  groups.find((group) => group.title === title)?.items.map((item) => item.label) ?? [];
const hrefs = (groups: SettingsNavGroup[]): Record<string, string> =>
  Object.fromEntries(groups.flatMap((group) => group.items.map((item) => [item.label, item.href])));

test("admin sees Company, AI, and System groups in order", () => {
  const groups = buildSettingsGroups("company-1", admin);
  expect(titles(groups)).toEqual(["Company", "Features", "System"]);
  expect(items(groups, "Company")).toEqual(["Profile", "Users", "Projects", "Billing", "Templates", "Workspace", "Onboarding"]);
  expect(items(groups, "Features")).toEqual(["Agents", "Providers", "Terminal", "API & MCP", "Workflows", "Triggers"]);
  expect(items(groups, "System")).toEqual(["Companies", "Remote Access", "Environment", "Experiments", "Backups", "Host health", "Licenses"]);
});

test("member sees Profile, Projects, Billing, Templates, Host health, and Licenses", () => {
  const groups = buildSettingsGroups("company-1", member);
  expect(titles(groups)).toEqual(["Company", "System"]);
  expect(items(groups, "Company")).toEqual(["Profile", "Projects", "Billing", "Templates"]);
  expect(items(groups, "System")).toEqual(["Host health", "Licenses"]);
});

test("signed-out user sees only System with Host health", () => {
  const groups = buildSettingsGroups("company-1", undefined);
  expect(titles(groups)).toEqual(["System"]);
  expect(items(groups, "System")).toEqual(["Host health"]);
});

test("items use clean hrefs without company query parameters", () => {
  expect(hrefs(buildSettingsGroups("company-1", admin))).toEqual({
    Onboarding: "/admin/onboarding",
    Profile: "/profile",
    Projects: "/projects",
    Billing: "/billing",
    Templates: "/templates",
    Workspace: "/companies/company-1/settings",
    Workflows: "/admin/workflows",
    Triggers: "/admin/triggers",
    Agents: "/admin/agents",
    Providers: "/admin/providers",
    Terminal: "/admin/terminal",
    "API & MCP": "/admin/api-mcp",
    Users: "/admin",
    Companies: "/admin/companies",
    "Remote Access": "/admin/access",
    Environment: "/admin/environment",
    Experiments: "/admin/experiments",
    Backups: "/admin/backups",
    "Host health": "/health",
    Licenses: "/licenses",
  });
});
