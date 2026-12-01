import { z } from "zod";

/** The most days a cleanup can look back. The server uses the same limit. */
export const MAX_CLEANUP_DAYS = 3650;

const days = z.number().int().min(1).max(MAX_CLEANUP_DAYS);

export const StorageCleanupBodySchema = z.object({
  olderThanDays: days,
  includeCancelled: z.boolean(),
  idempotencyKey: z.string().min(1).max(256),
}).strict();

export type StorageCleanupBody = z.infer<typeof StorageCleanupBodySchema>;

export const StorageCleanupQuerySchema = z.object({
  olderThanDays: days,
  includeCancelled: z.boolean(),
}).strict();

export type StorageCleanupQuery = z.infer<typeof StorageCleanupQuerySchema>;

/** The `storageAlert` that host health includes while storage needs attention. */
export const StorageAlertSchema = z.object({
  severity: z.enum(["warning", "critical"]),
  reasons: z.array(z.enum(["low_disk", "artifact_root_unwritable", "wal_large"])),
  summary: z.string(),
  freeBytes: z.number().nonnegative().nullable(),
  totalBytes: z.number().nonnegative().nullable(),
  minFreeBytes: z.number().nonnegative(),
  warningFreeBytes: z.number().nonnegative(),
});
