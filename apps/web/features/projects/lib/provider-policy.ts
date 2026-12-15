import type { HarnessKind } from "../../../contracts/generated/HarnessKind.js";
import type { ProjectProviderPolicy } from "../../../contracts/generated/ProjectProviderPolicy.js";

/**
 * The project's named provider logins, or null while they are unknown (still
 * loading, or the read failed). Unknown is not the same as none.
 */
export type KnownProviderInstances = ReadonlyArray<{ id: string; provider: HarnessKind }> | null;

/**
 * Whether the project's provider policy allows an agent. A cascading agent is
 * allowed when the policy allows its provider's System login or one of its
 * named logins. While the named logins are unknown, a cascading agent stays
 * allowed: the picker keeps the person's choice and the server decides.
 */
export function isProfileAllowed(
  policy: ProjectProviderPolicy | null | undefined,
  profile: {
    provider: HarnessKind;
    providerInstanceId?: string | null | undefined;
    accountMode?: "cascade" | "single" | undefined;
  },
  instances: KnownProviderInstances,
): boolean {
  if (!policy) return true;
  if (profile.accountMode === "cascade" && !profile.providerInstanceId) {
    if (policy.allowedProviders.includes(profile.provider)) return true;
    if (instances === null) return true;
    return instances.some(instance => instance.provider === profile.provider && policy.allowedInstanceIds.includes(instance.id));
  }
  if (profile.providerInstanceId) return policy.allowedInstanceIds.includes(profile.providerInstanceId);
  return policy.allowedProviders.includes(profile.provider);
}
