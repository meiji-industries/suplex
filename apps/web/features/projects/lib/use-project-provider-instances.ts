import { useEffect, useState } from "react";
import type { ProjectProviderInstance } from "../../../contracts/projects.js";
import { listProjectProviderInstances } from "./project-api.js";

/**
 * A project's named provider logins. `instances` is null until a read
 * succeeds; a failed read is `unavailable`, never an empty list.
 */
export type ProviderInstanceLookup =
  | { status: "loading" | "unavailable"; instances: null }
  | { status: "ready"; instances: ProjectProviderInstance[] };

const loading: ProviderInstanceLookup = { status: "loading", instances: null };

/**
 * The named provider logins of a project, which agent pickers pass to
 * `isProfileAllowed`. While they are unknown, pickers keep selections and
 * the server enforces the project's policy.
 */
export function useProjectProviderInstances(projectId: string | null | undefined, active: boolean): ProviderInstanceLookup {
  const [loaded, setLoaded] = useState<{ projectId: string; lookup: ProviderInstanceLookup } | null>(null);
  useEffect(() => {
    if (!active || !projectId) return;
    const controller = new AbortController();
    listProjectProviderInstances(projectId, controller.signal).then(
      instances => {
        if (controller.signal.aborted) return;
        setLoaded({ projectId, lookup: Array.isArray(instances) ? { status: "ready", instances } : { status: "unavailable", instances: null } });
      },
      () => { if (!controller.signal.aborted) setLoaded({ projectId, lookup: { status: "unavailable", instances: null } }); },
    );
    return () => controller.abort();
  }, [projectId, active]);
  return loaded && loaded.projectId === projectId ? loaded.lookup : loading;
}
