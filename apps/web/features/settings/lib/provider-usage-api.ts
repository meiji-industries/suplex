import type { HarnessKind } from "../../../contracts/generated/HarnessKind.js";
import type { ProviderUsageResponse } from "../../../contracts/generated/ProviderUsageResponse.js";
import { readJsonUnchecked } from "../../../lib/api.js";

export function fetchProviderUsage(signal?: AbortSignal): Promise<ProviderUsageResponse> {
  return readJsonUnchecked<ProviderUsageResponse>(
    "/api/provider-usage",
    signal ? { signal } : undefined,
  );
}

export function refreshProviderUsage(): Promise<ProviderUsageResponse> {
  return readJsonUnchecked<ProviderUsageResponse>("/api/provider-usage/refresh", {
    method: "POST",
    body: "{}",
  });
}

export async function reorderProviderInstances(
  provider: HarnessKind,
  instanceIds: string[],
): Promise<void> {
  await readJsonUnchecked("/api/admin/provider-instances/reorder", {
    method: "POST",
    body: JSON.stringify({ provider, instanceIds }),
  });
}
