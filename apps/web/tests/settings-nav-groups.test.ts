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

test("items keep their existing hrefs", () => {
  expect(hrefs(buildSettingsGroups("company-1", admin))).toEqual({
    Onboarding: "/admin/onboarding?company=company-1",
    Profile: "/profile?company=company-1",
    Projects: "/projects?company=company-1",
    Billing: "/billing?company=company-1",
    Templates: "/templates?company=company-1",
    Workspace: "/companies/company-1/settings?company=company-1",
    Workflows: "/admin/workflows?company=company-1",
    Triggers: "/admin/triggers?company=company-1",
    Agents: "/admin/agents?company=company-1",
    Providers: "/admin/providers?company=company-1",
    Terminal: "/admin/terminal?company=company-1",
    "API & MCP": "/admin/api-mcp?company=company-1",
    Users: "/admin?company=company-1",
    Companies: "/admin/companies?company=company-1",
    "Remote Access": "/admin/access?company=company-1",
    Environment: "/admin/environment?company=company-1",
    Experiments: "/admin/experiments?company=company-1",
    Backups: "/admin/backups?company=company-1",
    "Host health": "/health?company=company-1",
    Licenses: "/licenses?company=company-1",
  });
});
