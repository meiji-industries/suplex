import { useEffect, useState, type ReactElement } from "react";
import type { CompanyGithubAppStatus } from "../../contracts/generated/CompanyGithubAppStatus.js";
import { Alert, AlertDescription } from "../../components/ui/alert.js";
import { Button } from "../../components/ui/button.js";
import { Input } from "../../components/ui/input.js";
import { SettingRow, SettingsSection } from "./settings-layout.js";
import { readCompanyGithubApp, removeCompanyGithubApp, startCompanyGithubApp, verifyCompanyGithubApp } from "./company-github-app-api.js";

export function CompanyGithubApp({ companyId }: { companyId: string }): ReactElement {
  const [status, setStatus] = useState<CompanyGithubAppStatus>();
  const [organization, setOrganization] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState(() => new URLSearchParams(location.search).get("githubApp") === "error"
    ? "Suplex could not verify the GitHub App. Retry the setup." : "");

  useEffect(() => {
    let active = true;
    void readCompanyGithubApp(companyId).then(
      (value) => { if (active) setStatus(value); },
      () => { if (active) setError("Suplex could not read the GitHub App status."); },
    );
    return () => { active = false; };
  }, [companyId]);

  async function start(): Promise<void> {
    setBusy(true);
    setError("");
    try {
      const setup = await startCompanyGithubApp(companyId, organization.trim());
      const form = document.createElement("form");
      form.method = "post";
      form.action = setup.action;
      const field = document.createElement("input");
      field.type = "hidden";
      field.name = "manifest";
      field.value = setup.manifest;
      form.append(field);
      document.body.append(form);
      form.submit();
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : "Suplex could not start GitHub App setup.");
      setBusy(false);
    }
  }

  async function verify(): Promise<void> {
    setBusy(true);
    setError("");
    try {
      setStatus(await verifyCompanyGithubApp(companyId));
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : "Suplex could not verify the GitHub App.");
    } finally {
      setBusy(false);
    }
  }

  async function remove(pending: boolean): Promise<void> {
    setBusy(true);
    setError("");
    try {
      await removeCompanyGithubApp(companyId, pending);
      setStatus(await readCompanyGithubApp(companyId));
    } catch {
      setError("Suplex could not remove the GitHub App connection.");
    } finally {
      setBusy(false);
    }
  }

  return (
    <div id="github-app">
      <SettingsSection title="GitHub App">
        <SettingRow label={status?.organization ?? "Company connection"} description={status?.organization
          ? "Connected. Company projects use the App quota for repositories you select in GitHub."
          : "Share a dedicated GitHub API quota across company projects."}>
          {status?.organization ? (
            <div className="flex flex-wrap gap-2">
              {status.manageUrl ? <Button variant="outline" size="sm" nativeButton={false} render={<a href={status.manageUrl} />}>Open GitHub</Button> : null}
              <Button variant="outline" size="sm" disabled={busy} onClick={() => void remove(false)}>Remove connection</Button>
            </div>
          ) : status?.installUrl ? (
            <div className="flex flex-wrap gap-2">
              <Button size="sm" nativeButton={false} render={<a href={status.installUrl} />}>Continue in GitHub</Button>
              <Button size="sm" variant="outline" disabled={busy} onClick={() => void verify()}>Check connection</Button>
            </div>
          ) : status ? (
            <form className="flex flex-wrap items-center gap-2" onSubmit={(event) => { event.preventDefault(); void start(); }}>
              <Input size="sm" aria-label="GitHub organization login" placeholder="GitHub organization" value={organization}
                onChange={(event) => setOrganization(event.target.value)} maxLength={100} required />
              <Button size="sm" type="submit" disabled={busy || !organization.trim()}>Add GitHub App</Button>
            </form>
          ) : null}
        </SettingRow>
        {status?.installUrl ? (
          <SettingRow label="Setup" description="Cancel the setup to start with a different organization.">
            <Button variant="outline" size="sm" disabled={busy} onClick={() => void remove(true)}>Cancel setup</Button>
          </SettingRow>
        ) : null}
        {error ? <Alert variant="destructive"><AlertDescription>{error}</AlertDescription></Alert> : null}
      </SettingsSection>
    </div>
  );
}
