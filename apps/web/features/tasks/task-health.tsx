import { useEffect, useState, type ReactElement } from "react";
import { CircleAlert } from "lucide-react";
import type { z } from "zod";
import { Alert, AlertDescription, AlertTitle } from "../../components/ui/alert.js";
import { Badge } from "../../components/ui/badge.js";
import { Button } from "../../components/ui/button.js";
import { ProviderIcon } from "../../components/app/provider-icons.js";
import { providerLabel } from "../agents/agent-display.js";
import type { ProviderAuthPrompt } from "../../contracts/generated/ProviderAuthPrompt.js";
import type { TaskHealthSchema } from "../../contracts/task-responses.js";
import type { Task } from "../../contracts/tasks.js";
import type { TaskActivity } from "./task-work.js";
import { useOptionalCompanyContext } from "../../shell/company-context.js";

export type TaskHealth = z.infer<typeof TaskHealthSchema>;
export type TaskHealthProvider = TaskHealth["providers"][number];

/** A task without a usual turn time gets this much time before it shows no progress. */
export const NO_PROGRESS_FLOOR_MS = 10 * 60_000;

/** The time since the last progress when it is more than the floor and more than twice the usual turn time, else `null`. */
export function noProgressFor(health: TaskHealth, now: number): number | null {
  if (!health.lastProgressAt) return null;
  const elapsed = now - Date.parse(health.lastProgressAt);
  if (!Number.isFinite(elapsed)) return null;
  return elapsed > Math.max(NO_PROGRESS_FLOOR_MS, 2 * (health.usualTurnSeconds ?? 0) * 1_000) ? elapsed : null;
}

function duration(milliseconds: number): string {
  const minutes = Math.floor(milliseconds / 60_000);
  if (minutes < 60) return `${minutes} min`;
  const hours = Math.floor(minutes / 60);
  return hours < 48 ? `${hours} h` : `${Math.floor(hours / 24)} d`;
}

export function providerConnectionLabel(connection: Pick<TaskHealthProvider, "provider" | "label">): string {
  return connection.label?.trim() ? connection.label.trim() : providerLabel(connection.provider);
}

const LEGACY_AUTH_ERROR_PHRASES = [
  "failed to authenticate",
  "claude auth login",
  "claude setup-token",
  "opencode auth login",
  "codex login",
  "agy acp --login",
  "please run /login",
  "run /login",
  "not logged in",
  "logged out",
  "not signed in",
  "login reached its time limit",
  "oauth token has expired",
  "oauth token expired",
  "invalid api key",
  "invalid_api_key",
  "authentication_error",
  "authentication failed",
  "authentication required",
  "providerautherror",
  "unauthenticated",
  "no credentials",
  "missing api key",
  "login required",
  "401 unauthorized",
];

/**
 * Fallback for tasks paused on a generic native_error question before structured providerAuth existed:
 * inspects the latest errored turn output in activity so existing paused tasks also show the reconnect UI.
 */
export function legacyProviderAuthFromActivity(task: Task, activity: TaskActivity): ProviderAuthPrompt | undefined {
  if (task.status !== "waiting_human" || task.humanQuestion?.kind !== "question" || task.humanQuestion.providerAuth) return undefined;
  const text = task.humanQuestion.text;
  if (!text.startsWith("The agent stopped the Coordinator turn (error).") && !text.startsWith("Suplex could not start the ")) return undefined;
  const latest = [...activity.turns].reverse().find(turn => turn.result);
  if (!latest?.result) return undefined;
  let parsed: { state?: unknown; text?: unknown; native?: { error?: { name?: unknown; data?: { message?: unknown } } } };
  try { parsed = JSON.parse(latest.result) as typeof parsed; }
  catch { return undefined; }
  if (parsed.state !== "error") return undefined;
  const rawText = typeof parsed.text === "string" ? parsed.text : "";
  const nativeErrorName = typeof parsed.native?.error?.name === "string" ? parsed.native.error.name : "";
  const nativeErrorMessage = typeof parsed.native?.error?.data?.message === "string" ? parsed.native.error.data.message : "";
  const matchedStructured = nativeErrorName.toLowerCase() === "providerautherror";
  const normalized = rawText.toLowerCase();
  if (!matchedStructured && !LEGACY_AUTH_ERROR_PHRASES.some(phrase => normalized.includes(phrase))) return undefined;
  const session = activity.sessions.find(item => item.id === latest.sessionId);
  const roleProfile = session?.kind === "worker"
    ? (session.advisorRole ? task.advisorProfiles[session.advisorRole] : task.workerProfile) ?? task.workerProfile
    : task.rootProfile;
  const provider = session?.harness ?? roleProfile.provider;
  const summarySource = (matchedStructured && nativeErrorMessage ? nativeErrorMessage : rawText).replace(/\s+/g, " ").trim();
  const summary = summarySource.length > 280 ? summarySource.slice(0, 280).replace(/\s+\S*$/, "") : summarySource || `${providerLabel(provider)} authentication failed.`;
  const providerInstanceId = roleProfile.providerInstanceId ?? undefined;
  return {
    provider,
    ...(providerInstanceId ? { providerInstanceId } : {}),
    label: providerLabel(provider),
    agentRole: session?.label ?? "Coordinator",
    summary,
  };
}

/**
 * One dense row that shows why a task does not advance: a provider that is not connected, retries of the current work,
 * and no progress for longer than usual. A healthy task shows nothing. These are display observations only.
 */
export function TaskHealthBadges({ health, className = "", onReconnect }: { health: TaskHealth | undefined; className?: string; onReconnect?: ((provider: TaskHealthProvider) => void) | undefined }): ReactElement | null {
  const [now, setNow] = useState(Date.now);
  const lastProgressAt = health?.lastProgressAt;
  useEffect(() => {
    if (!lastProgressAt) return;
    setNow(Date.now());
    const timer = setInterval(() => setNow(Date.now()), 30_000);
    return () => clearInterval(timer);
  }, [lastProgressAt]);
  if (!health) return null;
  const notConnected = health.providers.filter(provider => provider.status === "not-connected");
  const stalled = noProgressFor(health, now);
  if (!notConnected.length && !health.retries && stalled === null) return null;
  return <span data-task-health className={`flex min-w-0 flex-wrap items-center gap-1 ${className}`}>
    {notConnected.map((provider, index) => {
      const label = providerConnectionLabel(provider);
      const badge = <Badge key={`${provider.provider}-${provider.providerInstanceId ?? index}`} variant="destructive" data-task-health-provider={provider.provider} title={provider.summary}>{label} is not connected</Badge>;
      return onReconnect
        ? <button key={`${provider.provider}-${provider.providerInstanceId ?? index}`} type="button" className="cursor-pointer rounded-full focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring" aria-label={`Sign in to ${label}`} onClick={() => onReconnect(provider)}>{badge}</button>
        : badge;
    })}
    {health.retries ? <Badge variant="secondary" data-task-health-retries={health.retries}>Retried {health.retries} {health.retries === 1 ? "time" : "times"}</Badge> : null}
    {stalled !== null && lastProgressAt ? <Badge variant="outline" data-task-health-stalled title={`Last progress ${new Date(lastProgressAt).toLocaleString()}`}>No progress for {duration(stalled)}</Badge> : null}
  </span>;
}

/** Prominent callout for disconnected providers observed on a task, with a one-click dialog to sign in again. */
export function ProviderDisconnectedAlert({ providers, onReconnect }: { providers: TaskHealthProvider[]; onReconnect: (provider: TaskHealthProvider) => void }): ReactElement | null {
  const context = useOptionalCompanyContext();
  const isAdmin = context?.user?.role === "admin";
  if (!providers.length) return null;
  return <div className="space-y-2" data-provider-disconnected-alert>
    {providers.map((provider, index) => {
      const label = providerConnectionLabel(provider);
      return (
        <Alert key={`${provider.provider}-${provider.providerInstanceId ?? index}`} variant="destructive">
          <CircleAlert />
          <AlertTitle>{label} is not signed in</AlertTitle>
          <AlertDescription>
            <div className="mt-1 space-y-2 text-foreground">
              <p className="text-muted-foreground">{label} cannot run models until you sign in again.{provider.summary && provider.summary !== `${label} is not signed in` ? ` ${provider.summary}` : ""}</p>
              {isAdmin ? (
                <div className="flex flex-wrap items-center gap-2">
                  <Button type="button" size="sm" onClick={() => onReconnect(provider)}><ProviderIcon provider={provider.provider} tone="mono" />Sign in to {label}</Button>
                </div>
              ) : (
                <p className="text-xs text-muted-foreground">Ask a Suplex administrator to sign in to {label} on this host.</p>
              )}
            </div>
          </AlertDescription>
        </Alert>
      );
    })}
  </div>;
}
