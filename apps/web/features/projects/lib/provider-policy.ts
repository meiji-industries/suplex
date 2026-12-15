import type { HarnessKind } from "../../../contracts/generated/HarnessKind.js";
import type { ProjectProviderPolicy } from "../../../contracts/generated/ProjectProviderPolicy.js";

export function isProfileAllowed(
  policy: ProjectProviderPolicy | null | undefined,
  profile: {
    provider: HarnessKind;
    providerInstanceId?: string | null | undefined;
    accountMode?: "cascade" | "single" | undefined;
  },
  instances?: ReadonlyArray<{ id: string; provider: HarnessKind }>,
): boolean {
  if (!policy) return true;
  if (profile.accountMode === "cascade" && !profile.providerInstanceId) {
    if (policy.allowedProviders.includes(profile.provider)) return true;
    if (
      instances?.some(
        (instance) =>
          instance.provider === profile.provider &&
          policy.allowedInstanceIds.includes(instance.id),
      )
    ) {
      return true;
    }
    return false;
  }
  if (profile.providerInstanceId) return policy.allowedInstanceIds.includes(profile.providerInstanceId);
  return policy.allowedProviders.includes(profile.provider);
}
