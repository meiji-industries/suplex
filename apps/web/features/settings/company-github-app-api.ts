import type { CompanyGithubAppManifest } from "../../contracts/generated/CompanyGithubAppManifest.js";
import type { CompanyGithubAppStatus } from "../../contracts/generated/CompanyGithubAppStatus.js";
import { readJsonUnchecked } from "../../lib/api.js";

function path(companyId: string): string {
  return `/api/companies/${encodeURIComponent(companyId)}/github-app`;
}

export function readCompanyGithubApp(companyId: string): Promise<CompanyGithubAppStatus> {
  return readJsonUnchecked(path(companyId));
}

export function startCompanyGithubApp(companyId: string, organization: string): Promise<CompanyGithubAppManifest> {
  return readJsonUnchecked(path(companyId), { method: "POST", body: JSON.stringify({ organization }) });
}

export function removeCompanyGithubApp(companyId: string, pending: boolean): Promise<unknown> {
  return readJsonUnchecked(`${path(companyId)}${pending ? "/setup" : ""}`, { method: "DELETE" });
}

export function verifyCompanyGithubApp(companyId: string): Promise<CompanyGithubAppStatus> {
  return readJsonUnchecked(`${path(companyId)}/verify`, { method: "POST" });
}
