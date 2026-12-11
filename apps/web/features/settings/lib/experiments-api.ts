import { readJsonUnchecked } from "../../../lib/api.js";
import type { AdminExperimentsResponse } from "../../../contracts/generated/AdminExperimentsResponse.js";
import type { Experiment } from "../../../contracts/generated/Experiment.js";
import type { ExperimentItemResponse } from "../../../contracts/generated/ExperimentItemResponse.js";

export type ExperimentItem = ExperimentItemResponse;

export function listExperiments(): Promise<AdminExperimentsResponse> {
  return readJsonUnchecked<AdminExperimentsResponse>("/api/admin/experiments");
}

export function setExperimentEnabled(key: Experiment, enabled: boolean): Promise<ExperimentItem> {
  return readJsonUnchecked<ExperimentItem>(`/api/admin/experiments/${encodeURIComponent(key)}`, {
    method: "PUT",
    body: JSON.stringify({ enabled }),
  });
}
