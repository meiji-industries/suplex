import { useEffect, type ReactElement } from "react";

import { useAuthSuspended } from "../lib/auth-session.js";
import { useCompanyContext } from "./company-context.js";
import { installBrowserAnalytics, updateBrowserAnalyticsContext } from "./browser-analytics.js";

export function BrowserAnalytics(): ReactElement | null {
  const { user, currentCompany } = useCompanyContext();
  const authSuspended = useAuthSuspended();
  const active = Boolean(user) && !authSuspended;

  useEffect(() => (active ? installBrowserAnalytics() : undefined), [active]);
  useEffect(() => {
    updateBrowserAnalyticsContext({
      ...(currentCompany ? { companyId: currentCompany.id } : {}),
      ...(currentCompany?.plan !== undefined ? { companyPlan: currentCompany.plan } : {}),
      platform: window.suplexApp ? "desktop" : window.suplexMobile ? "mobile" : "browser",
    });
  }, [currentCompany]);

  return null;
}
