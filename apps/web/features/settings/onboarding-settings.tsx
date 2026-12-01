import { useEffect, useState, type ReactElement } from "react";

import type { CompanyGithubAppStatus } from "../../contracts/generated/CompanyGithubAppStatus.js";
import { Badge } from "../../components/ui/badge.js";
import { Button } from "../../components/ui/button.js";
import { Progress } from "../../components/ui/progress.js";
import { useCompanyContext } from "../../shell/company-context.js";
import { companySettingsPath, withCompany } from "../../lib/api.js";
import { SETUP_STEPS, onboardingSettingsPath, stepComplete, useOnboardingData } from "../onboarding/onboarding.js";
import { readCompanyGithubApp } from "./company-github-app-api.js";
import { SettingsContent, SettingsLayout, SettingsSection, SettingRow } from "./settings-layout.js";

export function OnboardingSettingsView(): ReactElement {
  const { currentCompany, user } = useCompanyContext();
  const companyId = currentCompany?.id ?? "";
  const canManage = user?.role === "admin";
  const { state } = useOnboardingData(currentCompany);
  const [githubApp, setGithubApp] = useState<CompanyGithubAppStatus>();
  const steps = SETUP_STEPS;
  const complete = steps.filter(step => stepComplete(state, step.id)).length;
  const appUrl = companyId ? `${companySettingsPath(companyId)}#github-app` : "";

  useEffect(() => {
    setGithubApp(undefined);
    if (!canManage || !companyId) return;
    let active = true;
    void readCompanyGithubApp(companyId).then(
      (value) => { if (active) setGithubApp(value); },
      () => {},
    );
    return () => { active = false; };
  }, [canManage, companyId]);

  const appDescription = githubApp?.organization
    ? `Connected to ${githubApp.organization}. Selected repositories use the App quota instead of your personal GitHub sign-in.`
    : githubApp?.installUrl
      ? "Continue GitHub App setup in Workspace settings to use the App quota on selected repositories."
      : "Add an organization GitHub App for a dedicated API quota on selected repositories. Projects use your personal GitHub sign-in by default.";

  const appActions = githubApp?.organization
    ? <div className="flex flex-wrap items-center gap-2"><Badge variant="green">Connected</Badge><Button variant="outline" size="sm" nativeButton={false} render={<a href={appUrl} />}>Open Workspace</Button></div>
    : githubApp?.installUrl
      ? <div className="flex flex-wrap items-center gap-2"><Badge variant="amber">Setup started</Badge><Button variant="outline" size="sm" nativeButton={false} render={<a href={appUrl} />}>Continue setup</Button></div>
      : <div className="flex flex-wrap items-center gap-2"><Badge variant="secondary">Recommended</Badge><Badge variant="outline">Optional</Badge><Button variant="outline" size="sm" nativeButton={false} render={<a href={appUrl} />}>Add GitHub App</Button></div>;

  return <SettingsLayout title="Onboarding" companyId={companyId} backHref={withCompany("/", companyId)} activeHref={onboardingSettingsPath(companyId)}><SettingsContent title="Onboarding" actions={<Button size="sm" nativeButton={false} render={<a href={withCompany("/onboarding?step=promise", companyId)} />}>Resume onboarding</Button>}><SettingsSection><SettingRow label={`${complete} of ${steps.length} steps complete`}><div className="w-40"><Progress aria-label="Onboarding progress" value={complete / steps.length * 100} /></div></SettingRow>{steps.map(step => <SettingRow key={step.id} label={step.label}>{stepComplete(state, step.id) ? <Badge variant="secondary">Complete</Badge> : <Badge variant="outline">Not complete</Badge>}</SettingRow>)}</SettingsSection>{canManage && companyId ? <SettingsSection title="Recommended"><SettingRow label="GitHub App" description={appDescription}>{appActions}</SettingRow></SettingsSection> : null}</SettingsContent></SettingsLayout>;
}
