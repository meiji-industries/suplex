import { expect, test } from "vitest";
import type { TaskProfile } from "../contracts/generated/TaskProfile.js";
import type { ProfileResponse } from "../contracts/projects.js";
import { agentSelectionUnchanged, profileSettingsChanged } from "../features/tasks/lib/task-role-profile.js";

const live: ProfileResponse = {
  id: "profile-a", name: "Agent A", role: "worker", avatarSeed: "0".repeat(32), provider: "codex", model: "model-a",
  reasoningLevel: "high", serviceTier: "default", providerInstanceId: null, accountMode: "single",
  archivedAt: null, createdAt: "2026-01-01T00:00:00.000Z", updatedAt: "2026-01-01T00:00:00.000Z",
};
const snapshot: TaskProfile = { profileId: "profile-a", provider: "codex", model: "model-a", reasoningLevel: "high", serviceTier: "default", providerInstanceId: null, instanceHomeDirectory: null, accountMode: "single" };
const legacy: TaskProfile = { profileId: "profile-a", provider: "codex", model: "model-a", reasoningLevel: "high", serviceTier: "default" };
const unchanged = (profile: ProfileResponse, saved: TaskProfile | null = snapshot, extra: { selected?: string; direction?: string; resume?: boolean } = {}) =>
  agentSelectionUnchanged({ selected: extra.selected ?? "profile-a", snapshot: saved, profiles: [profile], direction: extra.direction ?? "", resume: extra.resume ?? false });

test("matching settings keep Save disabled, including a legacy snapshot without optional fields", () => {
  expect(profileSettingsChanged(live, snapshot)).toBe(false);
  expect(profileSettingsChanged(live, legacy)).toBe(false);
  expect(profileSettingsChanged({ ...live, providerInstanceId: undefined, accountMode: undefined }, legacy)).toBe(false);
  expect(unchanged(live)).toBe(true);
  expect(unchanged(live, legacy)).toBe(true);
  // The snapshot's instance home directory and account binding have no live equivalent.
  expect(unchanged(live, { ...snapshot, instanceHomeDirectory: "/home/agent", accountBound: true })).toBe(true);
});

test.each<[string, Partial<ProfileResponse>]>([
  ["provider", { provider: "claude-code" }],
  ["model", { model: "model-b" }],
  ["reasoning level", { reasoningLevel: "max" }],
  ["service tier", { serviceTier: "priority" }],
  ["provider instance", { providerInstanceId: "instance-1" }],
  ["account mode", { accountMode: "cascade" }],
])("an edited %s on the same profile enables Save", (_field, edit) => {
  expect(profileSettingsChanged({ ...live, ...edit }, snapshot)).toBe(true);
  expect(unchanged({ ...live, ...edit })).toBe(false);
  expect(unchanged({ ...live, ...edit }, legacy)).toBe(false);
});

test("direction, resume, and another profile still enable Save", () => {
  expect(unchanged(live, snapshot, { direction: "  " })).toBe(true);
  expect(unchanged(live, snapshot, { direction: "Use tests" })).toBe(false);
  expect(unchanged(live, snapshot, { resume: true })).toBe(false);
  expect(unchanged(live, snapshot, { selected: "profile-b" })).toBe(false);
  // Without a loaded live profile the dialog has nothing to compare and treats the selection as unchanged.
  expect(agentSelectionUnchanged({ selected: "profile-a", snapshot, profiles: [], direction: "", resume: false })).toBe(true);
});
