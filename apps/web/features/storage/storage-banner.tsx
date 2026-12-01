import { HardDrive, X } from "lucide-react";
import { useEffect, useId, useRef, useState, type ReactElement } from "react";
import { toast } from "sonner";

import { Button } from "../../components/ui/button.js";
import { ButtonGroup } from "../../components/ui/button-group.js";
import { Input } from "../../components/ui/input.js";
import { Label } from "../../components/ui/label.js";
import { Spinner } from "../../components/ui/spinner.js";
import { Switch } from "../../components/ui/switch.js";
import { useOptionalSystemHealth } from "../../components/app/system-health.js";
import type { StorageAlert } from "../../contracts/generated/StorageAlert.js";
import type { StorageCleanupPreview } from "../../contracts/generated/StorageCleanupPreview.js";
import type { StorageCleanupResponse } from "../../contracts/generated/StorageCleanupResponse.js";
import { MAX_CLEANUP_DAYS } from "../../contracts/storage.js";
import { fetchStorageCleanupPreview, runStorageCleanup } from "./lib/storage-cleanup-api.js";

export const STORAGE_CLEANUP_PRESETS = [14, 7, 3, 1] as const;
export const PREVIEW_DELAY_MS = 300;
const DISMISSED_KEY = "suplex:storage-alert-dismissed";

/** Bytes as GB, or TB above 1 TB, like host health. */
export function storageSize(bytes: number): string {
  return bytes >= 1024 ** 4 ? `${(bytes / 1024 ** 4).toFixed(2)} TB` : `${(bytes / 1024 ** 3).toFixed(2)} GB`;
}

const plural = (count: number, one: string, many: string): string => `${count} ${count === 1 ? one : many}`;

/** The days a custom value names, or undefined when it is not a whole number in range. */
export function cleanupDays(value: string): number | undefined {
  if (!/^\d+$/.test(value.trim())) return undefined;
  const days = Number(value);
  return days >= 1 && days <= MAX_CLEANUP_DAYS ? days : undefined;
}

export function previewText(preview: StorageCleanupPreview): string {
  if (preview.eligibleCount === 0) return "No finished tasks are old enough";
  const size = `${preview.estimateComplete ? "" : "at least "}${storageSize(preview.estimatedReclaimableBytes)}`;
  const busy = preview.skippedCount > 0 ? ` · ${preview.skippedCount} active` : "";
  const tasks = preview.includeCancelled && preview.cancelledCount > 0
    ? `${preview.deliveredCount} delivered and ${preview.cancelledCount} cancelled ${preview.eligibleCount === 1 ? "task" : "tasks"}`
    : plural(preview.deliveredCount, "delivered task", "delivered tasks");
  return `${tasks} · ${size}${busy}`;
}

export function resultText(result: StorageCleanupResponse): string {
  const sentences = [`Suplex archived ${plural(result.archivedCount, "task", "tasks")} and freed ${storageSize(result.reclaimedBytes)}.`];
  if (result.skippedCount > 0) sentences.push(`Suplex kept ${plural(result.skippedCount, "task", "tasks")} with uncommitted files.`);
  if (result.failedCount > 0) sentences.push(`Suplex could not archive ${plural(result.failedCount, "task", "tasks")}.`);
  if (result.freeBytesAfter !== null) sentences.push(`${storageSize(result.freeBytesAfter)} is free now.`);
  return sentences.join(" ");
}

function readDismissed(): boolean {
  try { return sessionStorage.getItem(DISMISSED_KEY) === "warning"; } catch { return false; }
}

function writeDismissed(dismissed: boolean): void {
  try {
    if (dismissed) sessionStorage.setItem(DISMISSED_KEY, "warning");
    else sessionStorage.removeItem(DISMISSED_KEY);
  } catch { /* A private window can refuse storage. The banner then stays. */ }
}

/** The storage alert from host health, above the page content. */
export function StorageBanner(): ReactElement | null {
  const health = useOptionalSystemHealth();
  const snapshot = health?.snapshot;
  const alert = snapshot?.storageAlert ?? undefined;
  const [dismissed, setDismissed] = useState(readDismissed);
  // A healthy snapshot ends the dismissal, so a new warning shows again.
  useEffect(() => {
    if (snapshot && !alert && dismissed) {
      writeDismissed(false);
      setDismissed(false);
    }
  }, [snapshot, alert, dismissed]);
  if (!health || !alert) return null;
  if (alert.severity === "warning" && dismissed) return null;
  return <StorageAlertBanner alert={alert} refresh={() => health.refresh()} onDismiss={() => { writeDismissed(true); setDismissed(true); }} />;
}

export function StorageAlertBanner({ alert, refresh, onDismiss }: { alert: StorageAlert; refresh: () => Promise<void>; onDismiss: () => void }): ReactElement {
  const switchId = useId();
  const [preset, setPreset] = useState<number | undefined>(14);
  const [custom, setCustom] = useState("");
  const [includeCancelled, setIncludeCancelled] = useState(true);
  const [preview, setPreview] = useState<StorageCleanupPreview>();
  const [previewFailed, setPreviewFailed] = useState(false);
  const [confirming, setConfirming] = useState(false);
  const [running, setRunning] = useState(false);
  const [result, setResult] = useState<string>();
  const [failure, setFailure] = useState<string>();
  // A completed cleanup changes the counts, so it asks for a new preview.
  const [previewVersion, setPreviewVersion] = useState(0);
  // A retry after a lost response sends the same key, so the server does not run a second cleanup.
  const pendingKey = useRef<string | undefined>(undefined);
  const days = preset ?? cleanupDays(custom);
  const critical = alert.severity === "critical";

  // New parameters replace an earlier result or failure with their own preview.
  useEffect(() => {
    pendingKey.current = undefined;
    setConfirming(false);
    setResult(undefined);
    setFailure(undefined);
  }, [days, includeCancelled]);

  useEffect(() => {
    if (days === undefined) {
      setPreview(undefined);
      return undefined;
    }
    const controller = new AbortController();
    const timer = window.setTimeout(() => {
      fetchStorageCleanupPreview({ olderThanDays: days, includeCancelled }, controller.signal)
        .then((next) => { setPreview(next); setPreviewFailed(false); })
        .catch(() => { if (!controller.signal.aborted) setPreviewFailed(true); });
    }, PREVIEW_DELAY_MS);
    return () => { window.clearTimeout(timer); controller.abort(); };
  }, [days, includeCancelled, previewVersion]);

  const run = async (): Promise<void> => {
    if (days === undefined) return;
    setConfirming(false);
    setRunning(true);
    setFailure(undefined);
    setResult(undefined);
    pendingKey.current ??= crypto.randomUUID();
    try {
      const response = await runStorageCleanup({ olderThanDays: days, includeCancelled, idempotencyKey: pendingKey.current });
      pendingKey.current = undefined;
      const text = resultText(response);
      setResult(text);
      setPreviewVersion((version) => version + 1);
      toast.success(text);
      await refresh().catch(() => undefined);
    } catch (error) {
      setFailure(`Suplex could not archive the tasks. ${error instanceof Error ? error.message : ""}`.trim());
    } finally {
      setRunning(false);
    }
  };

  const start = (): void => {
    if (days !== undefined && days <= 1) setConfirming(true);
    else void run();
  };

  const status = running ? "Suplex archives the tasks." : failure ?? result ?? (days === undefined ? "Write a number of days from 1 to 3650." : previewFailed ? "Suplex could not count the tasks." : preview ? previewText(preview) : undefined);

  return (
    <section
      aria-label={critical ? "Disk space is critical" : "Disk space is low"}
      data-storage-alert
      data-severity={alert.severity}
      className={`flex flex-wrap items-center gap-x-3 gap-y-1.5 border-b px-4 py-1.5 text-xs lg:px-6 ${critical ? "bg-destructive/10 text-destructive" : "bg-amber-500/10 text-amber-900 dark:text-amber-200"}`}
    >
      <HardDrive aria-hidden="true" className="size-4 shrink-0" />
      <span className="min-w-0 flex-1 basis-60 font-medium">{alert.summary}</span>
      <ButtonGroup aria-label="Task age">
        {STORAGE_CLEANUP_PRESETS.map((value) => (
          <Button key={value} type="button" size="xs" variant={preset === value ? "secondary" : "outline"} aria-pressed={preset === value} disabled={running} onClick={() => { setPreset(value); setCustom(""); }}>{value}d</Button>
        ))}
      </ButtonGroup>
      <Input size="sm" type="number" inputMode="numeric" min={1} max={MAX_CLEANUP_DAYS} placeholder="Days" aria-label="Custom number of days" className="w-20" value={custom} disabled={running} onChange={(event) => { setCustom(event.target.value); setPreset(event.target.value === "" ? 14 : undefined); }} />
      <span className="flex items-center gap-2">
        <Switch id={switchId} size="sm" checked={includeCancelled} disabled={running} onCheckedChange={(checked) => setIncludeCancelled(checked)} />
        <Label htmlFor={switchId}>Include cancelled tasks</Label>
      </span>
      <span role="status" aria-live="polite" className="min-w-0" data-storage-cleanup-status>{status ?? <Spinner aria-label="Suplex counts the tasks" />}</span>
      {confirming ? (
        <span className="flex items-center gap-2">
          <span>Suplex archives all finished tasks older than 1 day.</span>
          <Button type="button" size="xs" variant="destructive" onClick={() => void run()}>Continue</Button>
          <Button type="button" size="xs" variant="outline" onClick={() => setConfirming(false)}>Cancel</Button>
        </span>
      ) : (
        <Button type="button" size="xs" disabled={running || days === undefined} aria-busy={running} onClick={start}>{running ? <Spinner /> : null}Archive and free space</Button>
      )}
      <Button variant="link" size="xs" nativeButton={false} render={<a href="/health" />}>Open host health</Button>
      {critical ? null : <Button type="button" variant="ghost" size="icon-xs" aria-label="Close" title="Close" onClick={onDismiss}><X aria-hidden="true" /></Button>}
    </section>
  );
}
