import { useEffect, useState } from "react";
import type { ProjectProviderInstance } from "../../../contracts/projects.js";
import { listProjectProviderInstances } from "./project-api.js";

/**
 * The named provider logins of a project, which agent pickers pass to
 * `isProfileAllowed` so a cascading agent shows when the project allows one
 * of its named logins. It is undefined until the read finishes. A failed read
 * lists none; the server still decides.
 */
export function useProjectProviderInstances(projectId: string | null | undefined, active: boolean): ProjectProviderInstance[] | undefined {
  const [loaded, setLoaded] = useState<{ projectId: string; instances: ProjectProviderInstance[] } | null>(null);
  useEffect(() => {
    if (!active || !projectId) return;
    const controller = new AbortController();
    listProjectProviderInstances(projectId, controller.signal).then(
      instances => { if (!controller.signal.aborted) setLoaded({ projectId, instances: Array.isArray(instances) ? instances : [] }); },
      () => { if (!controller.signal.aborted) setLoaded({ projectId, instances: [] }); },
    );
    return () => controller.abort();
  }, [projectId, active]);
  return loaded && loaded.projectId === projectId ? loaded.instances : undefined;
}
