// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, test, vi } from "vitest";
import { toast } from "sonner";

import type { StorageAlert } from "../contracts/generated/StorageAlert.js";
import type { StorageCleanupPreview } from "../contracts/generated/StorageCleanupPreview.js";
import type { HealthSnapshot } from "../contracts/health.js";
import { HealthSnapshotSchema } from "../contracts/health-schema.js";
import { fetchStorageCleanupPreview, runStorageCleanup } from "../features/storage/lib/storage-cleanup-api.js";
import { PREVIEW_DELAY_MS, StorageBanner, previewText } from "../features/storage/storage-banner.js";

const health = vi.hoisted(() => ({ value: undefined as unknown }));
vi.mock("../components/app/system-health.js", () => ({ useOptionalSystemHealth: () => health.value }));
vi.mock("sonner", () => ({ toast: { success: vi.fn() } }));
vi.mock("../features/storage/lib/storage-cleanup-api.js", () => ({ fetchStorageCleanupPreview: vi.fn(), runStorageCleanup: vi.fn() }));

const GB = 1024 ** 3;
const warning: StorageAlert = { severity: "warning", reasons: ["low_disk"], summary: "Free disk space is low. 12.00 GB is free and the minimum is 10.00 GB.", freeBytes: 12 * GB, totalBytes: 500 * GB, minFreeBytes: 10 * GB, warningFreeBytes: 15 * GB };
const critical: StorageAlert = { ...warning, severity: "critical", summary: "Free disk space is below the minimum. 3.00 GB is free and the minimum is 10.00 GB.", freeBytes: 3 * GB };
const artifactFull: StorageAlert = { ...warning, severity: "critical", reasons: ["artifact_root_unwritable"], summary: "The disk is full. Suplex cannot write task files.", freeBytes: 0 };
const snapshot = (storageAlert?: StorageAlert): HealthSnapshot => ({
  generatedAt: "2026-12-01T00:00:00.000Z",
  reachableAddress: "http://127.0.0.1:4111",
  ready: true,
  checks: [{ id: "disk-space", label: "Disk space", status: storageAlert ? "warning" : "healthy", summary: "Disk", details: {} }],
  ...(storageAlert ? { storageAlert } : {}),
});
const preview = (olderThanDays: number, includeCancelled: boolean): StorageCleanupPreview => ({
  olderThanDays, includeCancelled, eligibleCount: olderThanDays + (includeCancelled ? 1 : 0), deliveredCount: olderThanDays, cancelledCount: includeCancelled ? 1 : 0,
  skippedCount: 0, estimatedReclaimableBytes: olderThanDays * GB, estimateComplete: true, freeBytes: 12 * GB, minFreeBytes: 10 * GB,
});

let container: HTMLDivElement;
let root: Root;
const refresh = vi.fn(async () => undefined);
const wait = (ms = PREVIEW_DELAY_MS + 50) => act(async () => { await new Promise(resolve => setTimeout(resolve, ms)); });
const banner = () => container.querySelector<HTMLElement>("[data-storage-alert]");
const button = (text: string) => Array.from(container.querySelectorAll("button")).find(element => element.textContent === text);
const status = () => container.querySelector("[data-storage-cleanup-status]")?.textContent ?? "";

async function render(alert?: StorageAlert): Promise<void> {
  health.value = { snapshot: snapshot(alert), refresh };
  await act(async () => { root.render(<StorageBanner />); });
}

beforeEach(() => {
  sessionStorage.clear();
  vi.mocked(fetchStorageCleanupPreview).mockReset().mockImplementation(async ({ olderThanDays, includeCancelled }) => preview(olderThanDays, includeCancelled));
  vi.mocked(runStorageCleanup).mockReset();
  vi.mocked(toast.success).mockReset();
  refresh.mockClear();
  Object.defineProperty(globalThis.crypto, "randomUUID", { configurable: true, value: () => "cleanup-key" });
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});

afterEach(() => {
  act(() => root.unmount());
  document.body.replaceChildren();
});

test("health parses the storage alert and keeps a snapshot without one", () => {
  expect(HealthSnapshotSchema.parse(snapshot(warning)).storageAlert).toEqual(warning);
  expect(HealthSnapshotSchema.parse(snapshot()).storageAlert).toBeUndefined();
  expect(HealthSnapshotSchema.safeParse({ ...snapshot(), storageAlert: { ...warning, severity: "unknown" } }).success).toBe(false);
});

test("the banner shows each severity, and only a warning has a close button", async () => {
  await render(warning);
  expect(banner()?.dataset.severity).toBe("warning");
  expect(banner()?.textContent).toContain("Free disk space is low.");
  expect(container.querySelector('[aria-label="Close"]')).not.toBeNull();
  expect(container.querySelector('a[href="/health"]')?.textContent).toBe("Open host health");

  await render(critical);
  expect(banner()?.dataset.severity).toBe("critical");
  expect(container.querySelector('[aria-label="Close"]')).toBeNull();

  await render(artifactFull);
  expect(banner()?.dataset.severity).toBe("critical");
  expect(banner()?.textContent).toContain("The disk is full.");
  expect(container.querySelector('[aria-label="Close"]')).toBeNull();
});

test("the banner disappears when health has no storage alert", async () => {
  await render(warning);
  expect(banner()).not.toBeNull();
  await render();
  expect(banner()).toBeNull();
  health.value = undefined;
  await act(async () => { root.render(<StorageBanner />); });
  expect(banner()).toBeNull();
});

test("a warning closes for the session, and a critical alert still shows", async () => {
  await render(warning);
  await act(async () => { container.querySelector<HTMLButtonElement>('[aria-label="Close"]')!.click(); });
  expect(banner()).toBeNull();
  expect(sessionStorage.getItem("suplex:storage-alert-dismissed")).toBe("warning");
  await render(warning);
  expect(banner()).toBeNull();
  await render(critical);
  expect(banner()).not.toBeNull();
  // A healthy snapshot ends the dismissal, so a later warning shows again.
  await render();
  await render(warning);
  expect(banner()).not.toBeNull();
});

test("the preview follows the age, the custom days, and the cancelled tasks switch", async () => {
  await render(warning);
  await wait();
  expect(fetchStorageCleanupPreview).toHaveBeenLastCalledWith({ olderThanDays: 14, includeCancelled: true }, expect.any(AbortSignal));
  expect(status()).toBe("14 delivered and 1 cancelled tasks · 14.00 GB");
  expect(button("14d")?.getAttribute("aria-pressed")).toBe("true");

  await act(async () => { button("3d")!.click(); });
  await wait();
  expect(fetchStorageCleanupPreview).toHaveBeenLastCalledWith({ olderThanDays: 3, includeCancelled: true }, expect.any(AbortSignal));
  expect(status()).toBe("3 delivered and 1 cancelled tasks · 3.00 GB");

  const input = container.querySelector<HTMLInputElement>('[aria-label="Custom number of days"]')!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input, "30");
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
  await wait();
  expect(fetchStorageCleanupPreview).toHaveBeenLastCalledWith({ olderThanDays: 30, includeCancelled: true }, expect.any(AbortSignal));
  expect(status()).toBe("30 delivered and 1 cancelled tasks · 30.00 GB");

  await act(async () => { container.querySelector<HTMLElement>('[role="switch"]')!.click(); });
  await wait();
  expect(fetchStorageCleanupPreview).toHaveBeenLastCalledWith({ olderThanDays: 30, includeCancelled: false }, expect.any(AbortSignal));
  expect(status()).toBe("30 delivered tasks · 30.00 GB");

  // A value out of range asks for a valid number and does not request a preview.
  const calls = vi.mocked(fetchStorageCleanupPreview).mock.calls.length;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input, "0");
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
  await wait();
  expect(vi.mocked(fetchStorageCleanupPreview).mock.calls.length).toBe(calls);
  expect(status()).toBe("Write a number of days from 1 to 3650.");
  expect(button("Archive and free space")?.disabled).toBe(true);
});

test("cleanup runs, shows the freed space, and refreshes health", async () => {
  vi.mocked(runStorageCleanup).mockResolvedValue({ archivedCount: 4, skippedCount: 1, failedCount: 0, reclaimedBytes: 4 * GB, freeBytesAfter: 16 * GB, healthStatus: "healthy" });
  await render(warning);
  await wait();
  await act(async () => { button("7d")!.click(); });
  await wait();
  await act(async () => { button("Archive and free space")!.click(); });
  await wait(0);
  expect(runStorageCleanup).toHaveBeenCalledWith({ olderThanDays: 7, includeCancelled: true, idempotencyKey: "cleanup-key" });
  const summary = "Suplex archived 4 tasks and freed 4.00 GB. Suplex kept 1 task with uncommitted files. 16.00 GB is free now.";
  expect(status()).toBe(summary);
  expect(toast.success).toHaveBeenCalledWith(summary);
  expect(refresh).toHaveBeenCalled();
  // The preview for the same parameters is read again after the cleanup.
  await wait();
  expect(fetchStorageCleanupPreview).toHaveBeenLastCalledWith({ olderThanDays: 7, includeCancelled: true }, expect.any(AbortSignal));
  const calls = vi.mocked(fetchStorageCleanupPreview).mock.calls.filter(([query]) => query.olderThanDays === 7);
  expect(calls.length).toBe(2);
  expect(status()).toBe(summary);

  // New parameters show their own preview instead of the earlier result.
  await act(async () => { button("3d")!.click(); });
  await wait();
  expect(status()).toBe("3 delivered and 1 cancelled tasks · 3.00 GB");
  await act(async () => { container.querySelector<HTMLElement>('[role="switch"]')!.click(); });
  await wait();
  expect(status()).toBe("3 delivered tasks · 3.00 GB");
});

test("cleanup of tasks older than 1 day asks for confirmation first", async () => {
  vi.mocked(runStorageCleanup).mockResolvedValue({ archivedCount: 2, skippedCount: 0, failedCount: 0, reclaimedBytes: GB, freeBytesAfter: 20 * GB, healthStatus: "healthy" });
  await render(critical);
  await act(async () => { button("1d")!.click(); });
  await wait();
  await act(async () => { button("Archive and free space")!.click(); });
  expect(runStorageCleanup).not.toHaveBeenCalled();
  expect(banner()?.textContent).toContain("Suplex archives all finished tasks older than 1 day.");
  await act(async () => { button("Cancel")!.click(); });
  expect(runStorageCleanup).not.toHaveBeenCalled();
  await act(async () => { button("Archive and free space")!.click(); });
  await act(async () => { button("Continue")!.click(); });
  await wait(0);
  expect(runStorageCleanup).toHaveBeenCalledWith({ olderThanDays: 1, includeCancelled: true, idempotencyKey: "cleanup-key" });
  expect(status()).toContain("Suplex archived 2 tasks and freed 1.00 GB.");
});

test("a failed cleanup keeps its key, so a retry does not run a second cleanup", async () => {
  vi.mocked(runStorageCleanup).mockRejectedValueOnce(new Error("Connection lost")).mockResolvedValueOnce({ archivedCount: 0, skippedCount: 0, failedCount: 0, reclaimedBytes: 0, freeBytesAfter: null, healthStatus: "warning" });
  let key = 0;
  Object.defineProperty(globalThis.crypto, "randomUUID", { configurable: true, value: () => `key-${++key}` });
  await render(warning);
  await wait();
  await act(async () => { button("Archive and free space")!.click(); });
  await wait(0);
  expect(status()).toBe("Suplex could not archive the tasks. Connection lost");
  expect(button("Archive and free space")?.disabled).toBe(false);
  await act(async () => { button("Archive and free space")!.click(); });
  await wait(0);
  expect(vi.mocked(runStorageCleanup).mock.calls.map(([body]) => body.idempotencyKey)).toEqual(["key-1", "key-1"]);
  expect(status()).toBe("Suplex archived 0 tasks and freed 0.00 GB.");
});

test("a failure gives way to the preview when the days change", async () => {
  vi.mocked(runStorageCleanup).mockRejectedValueOnce(new Error("Connection lost"));
  await render(warning);
  await wait();
  await act(async () => { button("Archive and free space")!.click(); });
  await wait(0);
  expect(status()).toBe("Suplex could not archive the tasks. Connection lost");
  await act(async () => { button("7d")!.click(); });
  await wait();
  expect(status()).toBe("7 delivered and 1 cancelled tasks · 7.00 GB");
});

test("the readout lists delivered and cancelled tasks and marks an incomplete size", () => {
  const base = preview(34, true);
  expect(previewText({ ...base, eligibleCount: 43, deliveredCount: 34, cancelledCount: 9, estimatedReclaimableBytes: 14.2 * GB })).toBe("34 delivered and 9 cancelled tasks · 14.20 GB");
  expect(previewText({ ...base, eligibleCount: 3, deliveredCount: 3, cancelledCount: 0, estimatedReclaimableBytes: GB, estimateComplete: false, skippedCount: 2 })).toBe("3 delivered tasks · at least 1.00 GB · 2 active");
  expect(previewText({ ...preview(1, false), eligibleCount: 1 })).toBe("1 delivered task · 1.00 GB");
  expect(previewText({ ...base, eligibleCount: 0, deliveredCount: 0, cancelledCount: 0 })).toBe("No finished tasks are old enough");
});
