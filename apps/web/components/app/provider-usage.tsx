import { createContext, useCallback, useContext, useEffect, useRef, useState, type ReactElement, type ReactNode } from "react";
import { Gauge, Info, RefreshCw } from "lucide-react";

import type { AccountUsageSnapshot } from "../../contracts/generated/AccountUsageSnapshot.js";
import type { ProviderPoolSummary } from "../../contracts/generated/ProviderPoolSummary.js";
import type { ProviderUsageResponse } from "../../contracts/generated/ProviderUsageResponse.js";
import type { UsageWindow } from "../../contracts/generated/UsageWindow.js";
import { fetchProviderUsage, refreshProviderUsage } from "../../features/settings/lib/provider-usage-api.js";
import { withCompany } from "../../lib/api.js";
import { useAuthSuspended } from "../../lib/auth-session.js";
import { useOptionalCompanyContext } from "../../shell/company-context.js";
import { relativeTime } from "../../shell/view-shared.js";
import { ProviderIcon } from "./provider-icons.js";
import { Badge } from "../ui/badge.js";
import { Button } from "../ui/button.js";
import { Checkbox } from "../ui/checkbox.js";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "../ui/dialog.js";
import { Progress } from "../ui/progress.js";
import { SidebarMenuButton, useSidebar } from "../ui/sidebar.js";
import { Tooltip, TooltipContent, TooltipProvider, TooltipTrigger } from "../ui/tooltip.js";

const POLL_INTERVAL_MS = 5 * 60_000;
const FOCUS_REFRESH_FLOOR_MS = 60_000;

type ProviderUsageContextValue = {
  data: ProviderUsageResponse | undefined;
  loading: boolean;
  refreshing: boolean;
  error: string | null;
  refresh: () => Promise<void>;
  openDialog: () => void;
};

const ProviderUsageContext = createContext<ProviderUsageContextValue | undefined>(undefined);

export function ProviderUsageProvider({ children }: { children: ReactNode }): ReactElement {
  const company = useOptionalCompanyContext();
  const authSuspended = useAuthSuspended();
  const signedIn = Boolean(company?.user) && !authSuspended;
  const [data, setData] = useState<ProviderUsageResponse>();
  const [loading, setLoading] = useState(false);
  const [refreshing, setRefreshing] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [dialogOpen, setDialogOpen] = useState(false);
  const lastFetchedAt = useRef(0);
  const openDialog = useCallback(() => setDialogOpen(true), []);

  const load = useCallback(async (signal?: AbortSignal): Promise<void> => {
    if (!signedIn) return;
    setLoading((current) => current || lastFetchedAt.current === 0);
    try {
      const next = await fetchProviderUsage(signal);
      if (signal?.aborted) return;
      lastFetchedAt.current = Date.now();
      setData(next);
      setError(null);
    } catch (reason) {
      if (signal?.aborted) return;
      setError(reason instanceof Error ? reason.message : "Provider usage is not available.");
    } finally {
      if (!signal?.aborted) setLoading(false);
    }
  }, [signedIn]);

  const refresh = useCallback(async (): Promise<void> => {
    if (!signedIn) return;
    setRefreshing(true);
    try {
      const next = await refreshProviderUsage();
      lastFetchedAt.current = Date.now();
      setData(next);
      setError(null);
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : "Provider usage is not available.");
    } finally {
      setRefreshing(false);
    }
  }, [signedIn]);

  useEffect(() => {
    if (!signedIn) {
      setData(undefined);
      lastFetchedAt.current = 0;
      return;
    }
    const controller = new AbortController();
    void load(controller.signal);
    const timer = window.setInterval(() => {
      if (document.visibilityState === "visible") void load();
    }, POLL_INTERVAL_MS);
    const onFocusOrVisible = (): void => {
      if (document.visibilityState === "visible" && Date.now() - lastFetchedAt.current >= FOCUS_REFRESH_FLOOR_MS) {
        void load();
      }
    };
    document.addEventListener("visibilitychange", onFocusOrVisible);
    window.addEventListener("focus", onFocusOrVisible);
    return () => {
      controller.abort();
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", onFocusOrVisible);
      window.removeEventListener("focus", onFocusOrVisible);
    };
  }, [signedIn, load]);

  // The first read starts missing probes in the background.
  useEffect(() => {
    if (!signedIn || !data?.providers.some(pool => pool.accounts.some(account => account.status === "loading"))) return;
    const timer = window.setTimeout(() => void load(), 2_000);
    return () => window.clearTimeout(timer);
  }, [data, load, signedIn]);

  const isAdmin = company?.user?.role === "admin";
  const providersHref = withCompany("/admin/providers", company?.currentCompany?.id);
  const pools = data?.providers ?? [];

  return (
    <ProviderUsageContext.Provider value={{ data, loading, refreshing, error, refresh, openDialog }}>
      {children}
      {signedIn ? (
        <Dialog open={dialogOpen} onOpenChange={setDialogOpen}>
          <DialogContent showCloseButton className="max-h-[85dvh] overflow-y-auto sm:max-w-xl">
            <DialogHeader>
              <DialogTitle>Provider usage</DialogTitle>
              <DialogDescription>
                Live subscription quota across connected accounts. Agents on All accounts select an available account in stack order when a task starts.
              </DialogDescription>
            </DialogHeader>
            <div className="flex items-center justify-between gap-2 text-xs text-muted-foreground">
              <span>
                {data?.observedAt
                  ? `Updated ${relativeTime(data.observedAt)}`
                  : "Checking provider usage…"}
              </span>
              <div className="flex items-center gap-1.5">
                {isAdmin ? (
                  <Button size="xs" variant="outline" nativeButton={false} render={<a href={providersHref} onClick={() => setDialogOpen(false)} />}>
                    Manage accounts
                  </Button>
                ) : null}
                <Button
                  size="icon-xs"
                  variant="ghost"
                  aria-label="Refresh provider usage"
                  title="Refresh provider usage"
                  disabled={refreshing}
                  onClick={() => void refresh()}
                >
                  <RefreshCw aria-hidden="true" className={refreshing ? "size-3.5 animate-spin" : "size-3.5"} />
                </Button>
              </div>
            </div>
            {error ? <p role="alert" className="text-xs text-destructive">{error}</p> : null}
            <div className="space-y-3">
              {pools.map((pool) => (
                <ProviderPoolCard key={pool.provider} pool={pool} />
              ))}
            </div>
          </DialogContent>
        </Dialog>
      ) : null}
    </ProviderUsageContext.Provider>
  );
}

export function useProviderUsage(): ProviderUsageContextValue | undefined {
  return useContext(ProviderUsageContext);
}

/** Formats a future ISO reset timestamp as a compact countdown or weekday/time. */
export function formatResetCountdown(resetsAt: string | undefined, nowMs = Date.now()): string | null {
  if (!resetsAt) return null;
  const target = Date.parse(resetsAt);
  if (!Number.isFinite(target)) return null;
  const diffMs = target - nowMs;
  if (diffMs <= 60_000) return "Resets soon";
  const totalMinutes = Math.round(diffMs / 60_000);
  if (totalMinutes < 60) return `Resets in ${totalMinutes}m`;
  const hours = Math.floor(totalMinutes / 60);
  const minutes = totalMinutes % 60;
  if (hours < 24) return minutes > 0 ? `Resets in ${hours}h ${minutes}m` : `Resets in ${hours}h`;
  const days = Math.floor(hours / 24);
  const remHours = hours % 24;
  return remHours > 0 ? `Resets in ${days}d ${remHours}h` : `Resets in ${days}d`;
}

/** Fraction (0..100) of the rolling window that has already elapsed, for even-spending pacing. */
export function elapsedWindowPercent(window: UsageWindow, nowMs = Date.now()): number | null {
  if (!window.resetsAt || !window.windowMinutes || window.windowMinutes <= 0) return null;
  const target = Date.parse(window.resetsAt);
  if (!Number.isFinite(target)) return null;
  const durationMs = window.windowMinutes * 60_000;
  const remainingMs = target - nowMs;
  if (remainingMs <= 0 || remainingMs >= durationMs) return null;
  return Math.max(0, Math.min(100, ((durationMs - remainingMs) / durationMs) * 100));
}

export function severityBarClass(usedPercent: number): string {
  if (usedPercent >= 90) return "[&_[data-slot=progress-indicator]]:bg-destructive";
  if (usedPercent >= 70) return "[&_[data-slot=progress-indicator]]:bg-amber-500 dark:[&_[data-slot=progress-indicator]]:bg-amber-400";
  return "[&_[data-slot=progress-indicator]]:bg-emerald-600 dark:[&_[data-slot=progress-indicator]]:bg-emerald-500";
}

function statusBadge(account: AccountUsageSnapshot): ReactElement | null {
  switch (account.status) {
    case "ready":
      return account.stale ? <Badge variant="outline">Cached</Badge> : null;
    case "rate-limited":
      return <Badge variant="destructive">Limit reached</Badge>;
    case "token-stale":
      return <Badge variant="outline">Token refreshes on next run</Badge>;
    case "token-expired":
      return <Badge variant="destructive">Sign-in expired</Badge>;
    case "signed-out":
      return <Badge variant="outline">Not signed in</Badge>;
    case "unsupported":
      return <Badge variant="secondary">{account.plan ?? "Not available"}</Badge>;
    case "loading":
      return <Badge variant="outline">Checking…</Badge>;
    case "unavailable":
      return <Badge variant="outline">Not available</Badge>;
  }
}

/** One dense horizontal quota bar row: label, progress bar with optional pace line, percentage, and reset timer. */
export function QuotaWindowRow({
  window,
  compact = false,
}: {
  window: UsageWindow;
  compact?: boolean;
}): ReactElement {
  const used = Math.round(window.usedPercent);
  const reset = formatResetCountdown(window.resetsAt);
  const pace = elapsedWindowPercent(window);
  const fullLabel = !compact && window.kind === "model";
  return (
    <div
      className={fullLabel ? "grid grid-cols-[minmax(0,1fr)_2.5rem_5.5rem] items-center gap-x-2 text-xs" : compact ? "grid grid-cols-[3.5rem_minmax(0,1fr)_2.5rem] items-center gap-2 text-xs" : "grid grid-cols-[3.75rem_minmax(0,1fr)_2.5rem_4.5rem] items-center gap-2 text-xs sm:grid-cols-[5rem_minmax(0,1fr)_2.75rem_5.5rem]"}
      title={`${window.label}: ${used}% used (${Math.round(window.remainingPercent)}% left)${reset ? ` · ${reset}` : ""}`}
    >
      <span className={fullLabel ? "col-span-full break-words text-muted-foreground" : "truncate text-muted-foreground"}>{window.label}</span>
      <div className="relative">
        <Progress
          value={Math.max(0, Math.min(100, window.usedPercent))}
          aria-label={`${window.label} usage ${used}%`}
          className={severityBarClass(window.usedPercent)}
        />
        {pace !== null ? (
          <span
            aria-hidden="true"
            className="pointer-events-none absolute top-0 bottom-0 w-px bg-foreground/50"
            style={{ left: `${pace}%` }}
          />
        ) : null}
      </div>
      <span className="text-right font-medium tabular-nums">{used}%</span>
      {!compact ? (
        <span className="truncate text-right text-muted-foreground tabular-nums">
          {reset ? reset.replace(/^Resets /, "") : ""}
        </span>
      ) : null}
    </div>
  );
}

function primaryWindows(windows: UsageWindow[], provider: ProviderPoolSummary["provider"]): UsageWindow[] {
  const general = windows.filter(w => w.kind === "session" || w.kind === "weekly" || w.kind === "monthly");
  if (provider !== "antigravity" && general.length > 0) return general;
  return [...windows].sort((a, b) => b.usedPercent - a.usedPercent);
}

/** Inline quota bars for Settings -> Providers table cells. */
export function InlineQuotaBars({ account }: { account: AccountUsageSnapshot | undefined }): ReactElement {
  if (!account) return <span className="text-xs text-muted-foreground">Not available</span>;
  const windows = primaryWindows(account.windows, account.provider).slice(0, 2);
  if (windows.length === 0) {
    return (
      <span className="flex items-center gap-1.5 text-xs text-muted-foreground" title={account.summary ?? undefined}>
        {statusBadge(account) ?? "No windows"}
      </span>
    );
  }
  return (
    <div className="space-y-1 py-0.5" data-provider-quota-bars>
      {windows.map((window) => (
        <QuotaWindowRow key={window.id} window={window} compact />
      ))}
    </div>
  );
}

function ProviderPoolCard({ pool, showAccounts = true }: { pool: ProviderPoolSummary; showAccounts?: boolean }): ReactElement {
  return (
    <section className="space-y-2.5 rounded-md border p-3" data-provider-pool={pool.provider}>
      <div className="flex flex-wrap items-center gap-2">
        <ProviderIcon provider={pool.provider} tone="mono" />
        <span className="text-sm font-medium">{pool.label}</span>
        {pool.accountCount > 1 ? (
          <Badge variant="secondary">
            {pool.availableAccounts} of {pool.accountCount} available
          </Badge>
        ) : null}
      </div>

      {pool.accountCount > 1 && pool.pooledWindows.length > 0 ? (
        <div className="space-y-1.5 rounded bg-muted/40 p-2">
          <p className="text-[11px] font-medium text-muted-foreground">Combined pool across all accounts</p>
          {pool.pooledWindows.map((window) => (
            <QuotaWindowRow key={window.id} window={window} />
          ))}
        </div>
      ) : null}

      {showAccounts ? (
        <div className="divide-y">
          {pool.accounts.map((account, index) => {
            const cooldown = formatResetCountdown(account.cooldownUntil);
            return (
              <div
                key={account.providerInstanceId ?? "system"}
                className="space-y-1.5 py-2 first:pt-0 last:pb-0"
                data-provider-account={account.providerInstanceId ?? "system"}
              >
                <div className="flex flex-wrap items-center gap-1.5 text-xs">
                  {pool.accountCount > 1 ? (
                    <span className="w-5 text-muted-foreground tabular-nums">#{index + 1}</span>
                  ) : null}
                  <span className="font-medium">{account.label}</span>
                  {account.account ? (
                    <span className="truncate text-muted-foreground">{account.account}</span>
                  ) : null}
                  {account.plan && account.status === "ready" ? (
                    <Badge variant="outline">{account.plan}</Badge>
                  ) : null}
                  <span className="ml-auto flex items-center gap-1">{statusBadge(account)}</span>
                </div>
                {account.windows.length > 0 ? (
                  <div className="space-y-1">
                    {account.windows.map((window) => (
                      <QuotaWindowRow key={window.id} window={window} />
                    ))}
                  </div>
                ) : account.summary ? (
                  <p className="text-xs text-muted-foreground">{account.summary}</p>
                ) : null}
                {account.status === "rate-limited" && cooldown ? (
                  <p className="text-xs text-destructive">
                    Cooldown active · {cooldown}
                  </p>
                ) : null}
              </div>
            );
          })}
        </div>
      ) : null}
    </section>
  );
}

/** Locked checked indicator explaining task-sticky account selection. */
export function TaskStickyAccountNotice({ id }: { id: string }): ReactElement {
  return (
    <TooltipProvider delay={150}>
      <Tooltip>
        <TooltipTrigger
          render={
            <div
              tabIndex={0}
              aria-disabled="true"
              className="inline-flex w-fit cursor-not-allowed items-center gap-2 text-xs text-muted-foreground opacity-60 select-none"
              data-task-sticky-notice
            >
              <Checkbox id={id} checked disabled />
              <label htmlFor={id} className="cursor-not-allowed font-medium">
                Keep each task on one account
              </label>
              <Info className="size-3.5 shrink-0" aria-hidden="true" />
            </div>
          }
        />
        <TooltipContent side="top" align="start">
          Suplex selects one available account when a task starts and keeps that task on it. This preserves session context and avoids mid-task account switching.
        </TooltipContent>
      </Tooltip>
    </TooltipProvider>
  );
}

/** Compact multi-provider quota strip for Analytics and Settings -> Providers. */
export function ProviderQuotaOverview({ compact = false, className = "" }: { compact?: boolean; className?: string }): ReactElement | null {
  const usage = useProviderUsage();
  const pools = usage?.data?.providers ?? [];
  if (!usage || pools.length === 0) return null;
  const hasAnyWindowOrAccount = pools.some((pool) => pool.accounts.length > 0);
  if (!hasAnyWindowOrAccount) return null;

  return (
    <section aria-label="Provider usage limits" className={`space-y-3 ${className}`.trim()} data-provider-quota-overview>
      <div className="flex items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          <h2 className="text-sm font-medium">Provider limits</h2>
          {usage.data?.observedAt ? (
            <span className="text-xs text-muted-foreground">
              Updated {relativeTime(usage.data.observedAt)}
            </span>
          ) : null}
        </div>
        <Button
          type="button"
          size="icon-xs"
          variant="ghost"
          aria-label="Refresh provider limits"
          title="Refresh provider limits"
          disabled={usage.refreshing}
          onClick={() => void usage.refresh()}
        >
          <RefreshCw aria-hidden="true" className={usage.refreshing ? "size-3.5 animate-spin" : "size-3.5"} />
        </Button>
      </div>
      <div className={compact ? "grid gap-3 grid-cols-[repeat(auto-fit,minmax(min(100%,19rem),1fr))]" : "grid gap-3 grid-cols-[repeat(auto-fit,minmax(min(100%,22rem),1fr))]"}>
        {pools.map((pool) => (
          <ProviderPoolCard key={pool.provider} pool={pool} />
        ))}
      </div>
    </section>
  );
}

function tightestWindow(pool: ProviderPoolSummary): UsageWindow | undefined {
  const source = pool.accountCount > 1 && pool.pooledWindows.length > 0
    ? pool.pooledWindows
    : pool.accounts.flatMap((account) => account.windows);
  const general = primaryWindows(source, pool.provider);
  if (general.length === 0) return undefined;
  return general.reduce((worst, current) => (current.usedPercent > worst.usedPercent ? current : worst));
}

/** Compact sidebar entry showing live provider quota utilization and opening the full breakdown dialog. */
export function ProviderUsageIndicator(): ReactElement | null {
  const usage = useProviderUsage();
  const { setOpenMobile } = useSidebar();
  const pools = usage?.data?.providers ?? [];
  if (!usage || pools.length === 0) return null;

  const summaryProviders = pools
    .map((pool) => ({ pool, tightest: tightestWindow(pool) }))
    .filter(({ pool }) => pool.accounts.length > 0);
  if (summaryProviders.length === 0) return null;

  const worstPercent = summaryProviders.reduce(
    (max, { tightest }) => Math.max(max, tightest?.usedPercent ?? 0),
    0,
  );
  const hasAnyWindows = summaryProviders.some(({ tightest }) => tightest !== undefined);

  return (
    <SidebarMenuButton
      aria-label="Provider usage"
      title="Provider usage"
      data-provider-usage-trigger
      className="h-auto py-1.5"
      onClick={() => {
        setOpenMobile(false);
        usage.openDialog();
      }}
    >
      <div className="flex w-full min-w-0 flex-col gap-1.5">
        <div className="flex items-center gap-2">
          <Gauge className="size-4 shrink-0 text-muted-foreground" aria-hidden="true" />
          <span className="text-xs font-medium">Usage</span>
          {hasAnyWindows ? (
            <span className="ml-auto text-xs text-muted-foreground tabular-nums">
              {Math.round(worstPercent)}% peak
            </span>
          ) : null}
        </div>
        {hasAnyWindows ? (
          <div className="space-y-1 pl-6">
            {summaryProviders.map(({ pool, tightest }) => {
              if (!tightest) return null;
              const used = Math.round(tightest.usedPercent);
              return (
                <div key={pool.provider} className="grid grid-cols-[4.5rem_minmax(0,1fr)_2.25rem] items-center gap-1.5 text-[11px]">
                  <span className="truncate text-muted-foreground">
                    {pool.provider === "claude-code" ? "Claude" : pool.provider === "codex" ? "Codex" : pool.label}
                  </span>
                  <Progress
                    value={Math.max(0, Math.min(100, tightest.usedPercent))}
                    aria-label={`${pool.label} ${tightest.label} ${used}%`}
                    className={severityBarClass(tightest.usedPercent)}
                  />
                  <span className="text-right text-muted-foreground tabular-nums">{used}%</span>
                </div>
              );
            })}
          </div>
        ) : null}
      </div>
    </SidebarMenuButton>
  );
}
