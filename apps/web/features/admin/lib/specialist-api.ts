import { readJsonUnchecked } from "../../../lib/api.js";
import type { SpecialistsResponse } from "../../../contracts/generated/SpecialistsResponse.js";

/** Every specialist definition, the agents that carry it, and how Suplex dispatches each trigger. */
export function readSpecialists(signal?: AbortSignal): Promise<SpecialistsResponse> {
  return readJsonUnchecked<SpecialistsResponse>("/api/specialists", signal ? { signal } : undefined);
}
