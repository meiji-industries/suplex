import { useEffect, useState, type ReactElement } from "react";
import type { CompanyGithubAppStatus } from "../../contracts/generated/CompanyGithubAppStatus.js";
import { Alert, AlertDescription } from "../../components/ui/alert.js";
import { AlertDialog, AlertDialogCancel, AlertDialogContent, AlertDialogDescription, AlertDialogFooter, AlertDialogHeader, AlertDialogTitle } from "../../components/ui/alert-dialog.js";
import { Badge } from "../../components/ui/badge.js";
import { Button } from "../../components/ui/button.js";
import { Input } from "../../components/ui/input.js";
import { SettingRow, SettingsSection } from "./settings-layout.js";
import { readCompanyGithubApp, removeCompanyGithubApp, startCompanyGithubApp, verifyCompanyGithubApp } from "./company-github-app-api.js";

export function CompanyGithubApp({ companyId }: { companyId: string }): ReactElement {
  const [status, setStatus] = useState<CompanyGithubAppStatus>();
  const [organization, setOrganization] = useState("");
  const [busy, setBusy] = useState(false);
  const [confirmDelete, setConfirmDelete] = useState(false);
  const [error, setError] = useState(() => new URLSearchParams(window.location.search).get("githubApp") === "error"
    ? "Suplex could not verify the GitHub App. Retry the setup." : "");

  useEffect(() => {
    const params = new URLSearchParams(window.location.search);
    if (params.has("githubApp")) {
      params.delete("githubApp");
      const query = params.toString();
      window.history.replaceState(null, "", `${window.location.pathname}${query ? `?${query}` : ""}${window.location.hash}`);
    }
  }, []);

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
      setConfirmDelete(false);
      setStatus(await readCompanyGithubApp(companyId));
    } catch (reason) {
      setConfirmDelete(false);
      setError(reason instanceof Error ? reason.message : pending
        ? "Suplex could not cancel the GitHub App setup."
        : "Suplex could not delete the GitHub App connection.");
    } finally {
      setBusy(false);
    }
  }

  const statusBadge = status?.organization
    ? <Badge variant="green">Connected</Badge>
    : status?.installUrl
      ? <Badge variant="amber">Setup started</Badge>
      : status
        ? <div className="flex items-center gap-1.5"><Badge variant="secondary">Recommended</Badge><Badge variant="outline">Optional</Badge></div>
        : undefined;

  return (
    <div id="github-app">
      <SettingsSection
        title="GitHub App"
        description="Optional. Recommended for organization repositories. Selected repositories use the App quota instead of your personal GitHub sign-in."
        {...(statusBadge ? { actions: statusBadge } : {})}
      >
        <SettingRow
          label={status?.organization ?? "Company connection"}
          {...(status && !status.organization && !status.installUrl ? { htmlFor: "company-github-organization" } : {})}
          description={status?.organization
            ? "Company projects use this App for repositories you select in GitHub. Unselected repositories keep your personal GitHub sign-in."
            : status?.installUrl
              ? "Install the App on your organization and select repositories in GitHub, then check the connection."
              : "Projects use your personal GitHub sign-in by default. Enter an organization login to add a GitHub App."}
        >
          {status?.organization ? (
            <div className="flex flex-wrap gap-2">
              {status.manageUrl ? <Button variant="outline" size="sm" nativeButton={false} render={<a href={status.manageUrl} target="_blank" rel="noreferrer" />}>Open GitHub</Button> : null}
              <Button variant="outline" size="sm" disabled={busy} onClick={() => setConfirmDelete(true)}>Delete connection</Button>
            </div>
          ) : status?.installUrl ? (
            <div className="flex flex-wrap gap-2">
              <Button size="sm" nativeButton={false} render={<a href={status.installUrl} target="_blank" rel="noreferrer" />}>Continue in GitHub</Button>
              <Button size="sm" variant="outline" disabled={busy} onClick={() => void verify()}>Check connection</Button>
            </div>
          ) : status ? (
            <form className="flex items-center gap-2" onSubmit={(event) => { event.preventDefault(); void start(); }}>
              <Input id="company-github-organization" size="sm" aria-label="GitHub organization login" placeholder="GitHub organization" value={organization}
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
      <AlertDialog open={confirmDelete} onOpenChange={setConfirmDelete}>
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>Delete the GitHub App connection?</AlertDialogTitle>
            <AlertDialogDescription>Suplex deletes the stored private key on this host and returns company projects to the host GitHub credential. GitHub keeps the App until you delete it there.</AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel disabled={busy}>Cancel</AlertDialogCancel>
            <Button type="button" variant="destructive" disabled={busy} onClick={() => void remove(false)}>Delete connection</Button>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </div>
  );
}
