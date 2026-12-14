import { expect, test } from "vitest";

import { buildIdentity, observeRestart, selectUpdateNotice } from "../components/app/update-notice-state.js";

const base = { canRestart: true };

test("an available host update has a compact notice", () => {
  expect(selectUpdateNotice({ ...base, status: { kind: "available" }, availableRevision: "a".repeat(40) })).toEqual({ kind: "available", message: "Suplex update available." });
});

test("apply progress and failure stay visible", () => {
  expect(selectUpdateNotice({ ...base, status: { kind: "applying", step: "install", message: "Suplex installs dependencies." } })).toEqual({ kind: "progress", message: "Suplex installs dependencies." });
  expect(selectUpdateNotice({ ...base, status: { kind: "failed", action: "apply", message: "Suplex could not apply the update.", error: "install failed" } })).toEqual({ kind: "failure", message: "Suplex could not apply the update." });
});

test("current and check failure states do not create a restart notice", () => {
  expect(selectUpdateNotice({ ...base, status: { kind: "current" } })).toBeUndefined();
  expect(selectUpdateNotice({ ...base, status: { kind: "failed", action: "check", message: "Suplex could not check for an update.", error: "offline" } })).toBeUndefined();
});

test("an uncertain POST keeps polling until a new instance or an actual apply failure", () => {
  const attempt = { userId: "user", instanceId: "old-instance" };
  expect(observeRestart(attempt, { ...base, instanceId: "old-instance", status: { kind: "applying", step: "start", message: "Suplex reconnects to the host." } })).toBe("wait");
  expect(observeRestart(attempt, { ...base, instanceId: "new-instance", status: { kind: "applying", step: "start", message: "Suplex starts the host." } })).toBe("reload");
  expect(observeRestart(attempt, { ...base, instanceId: "old-instance", status: { kind: "failed", action: "apply", message: "Suplex could not apply the update.", error: "install failed" } })).toBe("settled");
});

test("an open tab prompts to reload when the host upgrades out of band", () => {
  const loaded = buildIdentity({ ...base, status: { kind: "current" }, currentVersion: "1.18.0" });
  expect(loaded).toBe("1.18.0");
  expect(selectUpdateNotice({ ...base, status: { kind: "current" }, currentVersion: "1.18.0" }, undefined)).toBeUndefined();
  expect(selectUpdateNotice({ ...base, status: { kind: "current" }, currentVersion: "1.18.0" }, loaded)).toBeUndefined();
  expect(selectUpdateNotice({ ...base, status: { kind: "current" }, currentVersion: "1.19.0" }, loaded)).toEqual({
    kind: "reload",
    message: "Suplex updated. Reload the page.",
  });
  expect(selectUpdateNotice({ ...base, status: { kind: "applying", step: "start", message: "Suplex starts the host." }, currentVersion: "1.19.0" }, loaded)).toEqual({
    kind: "progress",
    message: "Suplex starts the host.",
  });
  const loadedRevision = buildIdentity({ ...base, status: { kind: "current" }, currentRevision: "a".repeat(40) });
  expect(selectUpdateNotice({ ...base, status: { kind: "current" }, currentRevision: "b".repeat(40) }, loadedRevision)).toEqual({
    kind: "reload",
    message: "Suplex updated. Reload the page.",
  });
});
