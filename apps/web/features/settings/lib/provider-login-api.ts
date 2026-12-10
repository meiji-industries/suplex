import type { HarnessKind } from "../../../contracts/generated/HarnessKind.js";
import type { ProviderConnectionResponse } from "../../../contracts/generated/ProviderConnectionResponse.js";
import type { ProviderLoginResponse } from "../../../contracts/generated/ProviderLoginResponse.js";
import { readJsonUnchecked } from "../../../lib/api.js";

export type ProviderTarget = {
  provider: HarnessKind;
  providerInstanceId?: string | null | undefined;
};

export function providerLoginUrl(target: ProviderTarget): string {
  return target.providerInstanceId
    ? `/api/admin/provider-instances/${encodeURIComponent(target.providerInstanceId)}/login`
    : `/api/admin/providers/${encodeURIComponent(target.provider)}/login`;
}

export function providerConnectionUrl(target: ProviderTarget): string {
  return target.providerInstanceId
    ? `/api/admin/provider-instances/${encodeURIComponent(target.providerInstanceId)}/connection`
    : `/api/admin/providers/${encodeURIComponent(target.provider)}/connection`;
}

export function startProviderLogin(target: ProviderTarget): Promise<ProviderLoginResponse> {
  return readJsonUnchecked<ProviderLoginResponse>(providerLoginUrl(target), { method: "POST" });
}

export function checkProviderConnection(target: ProviderTarget): Promise<ProviderConnectionResponse> {
  return readJsonUnchecked<ProviderConnectionResponse>(providerConnectionUrl(target));
}

export async function closeProviderLogin(paneId: string): Promise<void> {
  await readJsonUnchecked(`/api/admin/provider-login/${encodeURIComponent(paneId)}`, { method: "DELETE" }).catch(() => undefined);
}
