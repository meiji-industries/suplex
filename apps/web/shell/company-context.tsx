import { saveProfile } from "../features/profiles/lib/profile-api.js";
import { getBillingSummary } from "../features/settings/lib/billing-api.js";
import { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState, type ReactElement, type ReactNode } from "react";
import { flushSync } from "react-dom";

import { companySettingsPath, readJsonUnchecked, withCompany, type ApiCompany, type ApiUser, type CompanyStatus } from "../lib/api.js";
import { isAuthSuspended, subscribeAuthState } from "../lib/auth-session.js";
import type { AvatarRecord, AvatarUpdateBody } from "../contracts/avatars.js";
import type { BillingSummary } from "../contracts/billing.js";
import { navigate } from "./navigation-state.js";
import { useVisibleRefresh } from "./use-visible-refresh.js";

const activeCompanyStorageKey = "suplex.activeCompanyId";
const companiesStorageKey = "suplex.companies";
const userStorageKey = "suplex.user";
/** The shell reads the installation plan this often while the tab is visible. */
const planReadIntervalMs = 5 * 60_000;
/** A return to the tab reads the plan at most this often. */
const planReadGapMs = 15_000;

export type CompanyContextValue = {
  user?: ApiUser;
  companies: ApiCompany[];
  currentCompany?: ApiCompany;
  loading: boolean;
  error?: string;
  selectCompany: (companyId: string) => void;
  /** Switches the active company to a visible company without leaving the current detail route. Returns false if not visible. */
  syncCompany: (companyId: string) => boolean;
  createCompany: (name: string) => Promise<ApiCompany>;
  renameCompany: (companyId: string, name: string) => Promise<ApiCompany>;
  setCompanyIssueCode: (companyId: string, issueCode: string | null) => Promise<ApiCompany>;
  setCompanyStatus: (companyId: string, status: CompanyStatus) => Promise<ApiCompany>;
  /**
   * Shows the plan from a live billing read on every company. The plan belongs to the installation.
   * A summary that suplex.sh did not check changes nothing. A display observation: never gate a command on it.
   */
  applyBillingSummary: (summary: BillingSummary) => void;
  updateProfile: (profile: { displayName: string; username: string; avatarSeed: string; title: string }) => Promise<ApiUser>;
  avatars: Record<string, AvatarRecord>;
  saveAvatar: (ownerId: string, patch: AvatarUpdateBody) => Promise<AvatarRecord>;
  reloadCompanies: () => Promise<void>;
};

const CompanyContext = createContext<CompanyContextValue | undefined>(undefined);

function sortCompanies(companies: ApiCompany[]): ApiCompany[] {
  const order: Record<CompanyStatus, number> = { active: 0, paused: 1, archived: 2 };
  return [...companies].sort((left, right) => order[left.status] - order[right.status] || left.name.localeCompare(right.name));
}

function stripCompanyParam(): void {
  const url = new URL(window.location.href);
  if (!url.searchParams.has("company")) return;
  url.searchParams.delete("company");
  window.history.replaceState(window.history.state, "", `${url.pathname}${url.search}${url.hash}`);
}

function isScopedDetailPath(pathname: string, companyId: string): string | undefined {
  if (/^\/tasks\/[^/]+$/.test(pathname)) return "/tasks";
  if (/^\/board\/[^/]+$/.test(pathname)) return "/board";
  if (/^\/projects\/[^/]+(?:\/templates)?$/.test(pathname)) return "/projects";
  if (/^\/companies\/[^/]+\/settings$/.test(pathname)) return companySettingsPath(companyId);
  return undefined;
}

export function CompanyProvider({ children }: { children: ReactNode }): ReactElement {
  const [user, setUser] = useState<ApiUser>();
  const [companies, setCompanies] = useState<ApiCompany[]>([]);
  const [currentCompany, setCurrentCompany] = useState<ApiCompany>();
  const [avatars, setAvatars] = useState<Record<string, AvatarRecord>>({});
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string>();

  const resolveSelection = useCallback((visibleCompanies: ApiCompany[]): void => {
    const visible = sortCompanies(visibleCompanies);
    const params = new URLSearchParams(window.location.search);
    const urlSelection = params.get("company");
    const storedSelection = window.localStorage.getItem(activeCompanyStorageKey);
    const selected = visible.find((company) => company.id === urlSelection)
      ?? visible.find((company) => company.id === storedSelection)
      ?? visible.find((company) => company.status === "active")
      ?? visible.find((company) => company.status === "paused")
      ?? visible.find((company) => company.status === "archived");
    setCurrentCompany(selected);
    if (selected) {
      window.localStorage.setItem(activeCompanyStorageKey, selected.id);
    } else {
      window.localStorage.removeItem(activeCompanyStorageKey);
    }
    if (params.has("company")) stripCompanyParam();
  }, []);

  const reloadCompanies = useCallback(async (): Promise<void> => {
    setLoading(true);
    setError(undefined);
    try {
      const [me, result] = await Promise.all([
        readJsonUnchecked<{ user: ApiUser }>("/api/auth/me"),
        readJsonUnchecked<{ companies: ApiCompany[] }>("/api/companies"),
      ]);
      setUser(me.user);
      const sorted = sortCompanies(result.companies);
      setCompanies(sorted);
      resolveSelection(result.companies);
    } catch (reason) {
      setCompanies([]);
      setCurrentCompany(undefined);
      window.localStorage.removeItem(activeCompanyStorageKey);
      if (new URLSearchParams(window.location.search).has("company")) stripCompanyParam();
      setError(reason instanceof Error && reason.message === "Authentication required" ? "Unable to load companies" : "Unable to load companies");
    } finally {
      setLoading(false);
    }
  }, [resolveSelection]);

  useEffect(() => subscribeAuthState(() => {
    if (!isAuthSuspended()) return;
    setUser(undefined);
    setCompanies([]);
    setCurrentCompany(undefined);
    window.localStorage.removeItem(activeCompanyStorageKey);
  }), []);

  useEffect(() => {
    // These caches were written before company data was scoped to the active
    // authenticated session. Do not render or retain their tenant metadata.
    window.localStorage.removeItem(companiesStorageKey);
    window.localStorage.removeItem(userStorageKey);
    if (isAuthSuspended()) {
      setLoading(false);
      return;
    }
    let cancelled = false;
    void Promise.all([
      readJsonUnchecked<{ user: ApiUser }>("/api/auth/me"),
      readJsonUnchecked<{ companies: ApiCompany[] }>("/api/companies"),
      readJsonUnchecked<{ avatars: Record<string, AvatarRecord> }>("/api/avatars").catch(() => ({ avatars: {} })),
    ]).then(([me, result, directory]) => {
      if (cancelled) return;
      setUser(me.user);
      setAvatars(directory.avatars);
      const sorted = sortCompanies(result.companies);
      setCompanies(sorted);
      resolveSelection(result.companies);
    }).catch((reason) => {
      if (cancelled) return;
      setCompanies([]);
      setCurrentCompany(undefined);
      window.localStorage.removeItem(activeCompanyStorageKey);
      setError(reason instanceof Error && reason.message === "Authentication required" ? "Unable to load companies" : "Unable to load companies");
    }).finally(() => {
      if (!cancelled) setLoading(false);
    });
    return () => { cancelled = true; };
  }, [resolveSelection]);

  const selectCompany = useCallback((companyId: string): void => {
    const selected = companies.find((company) => company.id === companyId);
    if (!selected) return;
    if (selected.id === currentCompany?.id) return;
    const detailRoot = isScopedDetailPath(window.location.pathname, selected.id);
    window.localStorage.setItem(activeCompanyStorageKey, selected.id);
    flushSync(() => setCurrentCompany(selected));
    if (detailRoot && detailRoot !== window.location.pathname) {
      navigate(detailRoot);
    } else {
      stripCompanyParam();
    }
    window.dispatchEvent(new Event("suplex:company-change"));
  }, [companies, currentCompany?.id]);

  const syncCompany = useCallback((companyId: string): boolean => {
    const selected = companies.find((company) => company.id === companyId);
    if (!selected) return false;
    if (selected.id !== currentCompany?.id) {
      window.localStorage.setItem(activeCompanyStorageKey, selected.id);
      setCurrentCompany(selected);
      stripCompanyParam();
      window.dispatchEvent(new Event("suplex:company-change"));
    }
    return true;
  }, [companies, currentCompany?.id]);

  const createCompany = useCallback(async (name: string): Promise<ApiCompany> => {
    const created = await readJsonUnchecked<ApiCompany>("/api/admin/companies", { method: "POST", body: JSON.stringify({ name }) });
    window.localStorage.setItem(activeCompanyStorageKey, created.id);
    await reloadCompanies();
    return created;
  }, [reloadCompanies]);

  const renameCompany = useCallback(async (companyId: string, name: string): Promise<ApiCompany> => {
    const renamed = await readJsonUnchecked<ApiCompany>(`/api/admin/companies/${encodeURIComponent(companyId)}`, { method: "PATCH", body: JSON.stringify({ name }) });
    await reloadCompanies();
    return renamed;
  }, [reloadCompanies]);

  const setCompanyStatus = useCallback(async (companyId: string, status: CompanyStatus): Promise<ApiCompany> => {
    const updated = await readJsonUnchecked<ApiCompany>(`/api/admin/companies/${encodeURIComponent(companyId)}/status/${status}`, { method: "POST", body: "{}" });
    await reloadCompanies();
    return updated;
  }, [reloadCompanies]);

  const setCompanyIssueCode = useCallback(async (companyId: string, issueCode: string | null): Promise<ApiCompany> => {
    const updated = await readJsonUnchecked<ApiCompany>(`/api/admin/companies/${encodeURIComponent(companyId)}/issue-code`, { method: "PATCH", body: JSON.stringify({ issueCode }) });
    await reloadCompanies();
    return updated;
  }, [reloadCompanies]);

  const companiesRef = useRef(companies);
  useEffect(() => { companiesRef.current = companies; }, [companies]);

  // Access follows the plan, such as read-only work after Team ends. Read it
  // again without the loading state; a failed read keeps what is shown.
  const refreshAccess = useCallback(async (): Promise<void> => {
    try {
      const result = await readJsonUnchecked<{ companies: ApiCompany[] }>("/api/companies");
      setCompanies(sortCompanies(result.companies));
      resolveSelection(result.companies);
    } catch {
      // The next plan read tries again.
    }
  }, [resolveSelection]);

  const applyBillingSummary = useCallback((summary: BillingSummary): void => {
    if (!summary.checked) return;
    const changed = companiesRef.current.some((company) => company.plan !== summary.plan || (company.teamLapsed ?? false) !== summary.teamLapsed);
    if (!changed) return;
    const label = (company: ApiCompany): ApiCompany => ({ ...company, plan: summary.plan, teamLapsed: summary.teamLapsed });
    companiesRef.current = companiesRef.current.map(label);
    setCompanies((current) => current.map(label));
    setCurrentCompany((current) => current && label(current));
    void refreshAccess();
  }, [refreshAccess]);

  // GET /api/billing reads suplex.sh, so the shell shows the live plan
  // without a visit to Settings > Billing.
  const planReading = useRef(false);
  const readPlan = useCallback((): void => {
    if (planReading.current || isAuthSuspended()) return;
    planReading.current = true;
    void getBillingSummary().then(applyBillingSummary, () => undefined).finally(() => { planReading.current = false; });
  }, [applyBillingSummary]);
  const userId = user?.id;
  useEffect(() => { if (userId) readPlan(); }, [readPlan, userId]);
  useVisibleRefresh(readPlan, planReadIntervalMs, { enabled: userId !== undefined, minGapMs: planReadGapMs });

  const updateProfile = useCallback(async (profile: { displayName: string; username: string; avatarSeed: string; title: string }): Promise<ApiUser> => {
    const updated = await saveProfile(profile);
    setUser(updated);
    return updated;
  }, []);

  const saveAvatar = useCallback(async (ownerId: string, patch: AvatarUpdateBody): Promise<AvatarRecord> => {
    const record = await readJsonUnchecked<AvatarRecord>(`/api/avatars/${encodeURIComponent(ownerId)}`, { method: "PUT", body: JSON.stringify(patch) });
    setAvatars((current) => {
      const next = { ...current };
      if (record.shape || record.imageVersion) next[ownerId] = record; else delete next[ownerId];
      return next;
    });
    return record;
  }, []);

  const value = useMemo<CompanyContextValue>(() => ({
    ...(user ? { user } : {}),
    companies,
    ...(currentCompany ? { currentCompany } : {}),
    loading,
    ...(error ? { error } : {}),
    selectCompany,
    syncCompany,
    createCompany,
    renameCompany,
    setCompanyIssueCode,
    setCompanyStatus,
    applyBillingSummary,
    updateProfile,
    avatars,
    saveAvatar,
    reloadCompanies,
  }), [avatars, companies, createCompany, currentCompany, error, loading, reloadCompanies, renameCompany, saveAvatar, selectCompany, syncCompany, setCompanyIssueCode, applyBillingSummary, setCompanyStatus, updateProfile, user]);
  return <CompanyContext.Provider value={value}>{children}</CompanyContext.Provider>;
}

export function useCompanyContext(): CompanyContextValue {
  const context = useContext(CompanyContext);
  if (!context) throw new Error("CompanyProvider is required");
  return context;
}

export function useOptionalCompanyContext(): CompanyContextValue | undefined {
  return useContext(CompanyContext);
}

export { activeCompanyStorageKey, companySettingsPath, withCompany };
