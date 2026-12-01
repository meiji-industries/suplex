import type { StorageCleanupPreview } from "../../../contracts/generated/StorageCleanupPreview.js";
import type { StorageCleanupResponse } from "../../../contracts/generated/StorageCleanupResponse.js";
import { StorageCleanupBodySchema, StorageCleanupQuerySchema, type StorageCleanupBody, type StorageCleanupQuery } from "../../../contracts/storage.js";
import { readJsonUnchecked } from "../../../lib/api.js";

/** What a cleanup with these settings archives now. The server measures it at request time. */
export function fetchStorageCleanupPreview(query: StorageCleanupQuery, signal?: AbortSignal): Promise<StorageCleanupPreview> {
  const { olderThanDays, includeCancelled } = StorageCleanupQuerySchema.parse(query);
  const search = new URLSearchParams({ olderThanDays: String(olderThanDays), includeCancelled: String(includeCancelled) });
  return readJsonUnchecked<StorageCleanupPreview>(`/api/system/storage/cleanup-preview?${search.toString()}`, signal ? { signal } : undefined);
}

/** Archives old finished tasks. A repeated idempotency key returns the first result. */
export function runStorageCleanup(body: StorageCleanupBody): Promise<StorageCleanupResponse> {
  return readJsonUnchecked<StorageCleanupResponse>("/api/system/storage/cleanup", { method: "POST", body: JSON.stringify(StorageCleanupBodySchema.parse(body)) });
}
