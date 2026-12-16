import type { PostHog } from "posthog-js";

import type { TelemetryResponse } from "../contracts/generated/TelemetryResponse.js";
import { getTelemetry, telemetryRefreshKey } from "./telemetry-api.js";
import { registerApiFailureCapture } from "../lib/analytics-capture.js";
import { isAuthSuspended, subscribeAuthState } from "../lib/auth-session.js";
import { parseStack } from "./exception-frames.js";

export type BrowserAnalyticsContext = {
  companyId?: string;
  companyPlan?: "free" | "pro" | "team" | null;
  platform: "desktop" | "mobile" | "browser";
};

/**
 * Static route segments: the app's screens and every static segment of the
 * server's `/api` and `/mcp` route table (`apps/server/src/http/routes`). A test
 * checks this list against that table. Anything else is an identifier.
 */
const staticSegments = new Set([
  "access", "account", "activity", "admin", "agent", "agents", "analytics", "answer", "answer-grant", "api", "apply-update-grant",
  "api-mcp", "approvals", "approve", "apps", "archive", "artifacts", "audit", "auth", "avatars", "backlog",
  "backups", "billing", "board", "cancel", "capabilities", "change", "check", "checkout", "checks",
  "cleanup", "cleanup-preview", "client-lifecycle", "commands", "companies", "company_invite", "connection", "consent", "continue-delivery", "decision",
  "default", "defaults", "delivery", "delivery-defaults", "deny", "dependencies", "device", "diff", "disarm", "disconnect", "duplicate",
  "email-updates", "environment", "exchange", "execution", "experiments", "external-agents", "factory-reset",
  "force-start", "github", "github-app", "github-labels", "github-triggers", "health", "herdr", "hermes", "hermes-agents",
  "history", "images", "install", "invitations", "issue", "issue-code", "issues", "key", "licenses", "live",
  "local-endpoints", "log", "login", "logout", "mcp", "me", "members", "merge", "merge-train", "models",
  "move-recommendations", "move-runs", "move-to-front", "moves", "moves-grant", "note", "notice", "oauth",
  "onboarding", "open", "openapi.json", "pair", "pairing", "pairing-code", "pane", "poll", "portal",
  "profile", "profiles", "project-agents-grant", "project-delivery-defaults-grant", "projects", "provenance", "provider-instances", "provider-login", "provider-usage", "providers", "reorder",
  "quick-shell", "recent-repositories", "refresh", "register", "rename", "repair", "replace-coordinator",
  "replace-worker", "repositories", "repository-defaults", "repository-owners", "repository-status",
  "restart", "restore", "revoke", "role", "rotate", "runs", "save-as-template", "select-agent", "sessions",
  "settings", "setup", "sign-out", "start", "status", "storage", "subscription", "summary", "sync", "system", "system-health-grant",
  "task-agents", "task-costs", "task-sources", "task-templates", "tasks", "telemetry", "templates",
  "terminal", "test", "timeline", "today", "transcript", "transcripts-grant", "transfer", "trial",
  "triggers", "turns", "unarchive", "update", "users", "verify", "web-push", "workflows", "worktree",
]);
/** Generated identifiers: `prefix_hex`, `prefix-hex`, UUIDs, numbers, and long hex. */
const idShape = /^(?:[a-z]+(?:[_-][a-z]+)*[_-][0-9a-f]{6,}|[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}|\d+|[0-9a-f]{12,})$/i;
const apiErrorCodes = new Set(["authentication_required", "request_origin_invalid", "administrator_required", "billing_unavailable", "forbidden", "not_found", "resource_not_found", "validation_failed", "conflict", "request_invalid", "revision_stale", "illegal_command", "command_in_progress", "plan_limit_reached", "company_read_only", "membership_duplicate", "last_admin", "rate_limited", "payload_too_large", "unsupported_media_type", "internal_error"]);
const httpMethods = new Set(["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"]);

let client: PostHog | undefined;
let initializedKey: string | undefined;
let initializedHost: string | undefined;
let currentContext: BrowserAnalyticsContext = { platform: "browser" };
let currentTelemetry: TelemetryResponse | undefined;
let refreshGeneration = 0;
let installed = false;
let refreshTimer: number | undefined;
let routeStartedAt = Date.now();
let lastScreenScope: string | undefined;

/** The route template of a path: static segments stay, identifiers and other text become `:id`. */
export function sanitizeRoute(pathname: string): string {
  const segments = pathname.split("/").filter(Boolean).map((segment) => {
    const decoded = (() => { try { return decodeURIComponent(segment); } catch { return segment; } })();
    return !idShape.test(decoded) && staticSegments.has(decoded) ? decoded : ":id";
  });
  return `/${segments.join("/")}` || "/";
}

function safeCurrentUrl(): string {
  return `app://suplex${sanitizeRoute(window.location.pathname)}`;
}

function sanitizeProperties(properties: Record<string, unknown>): Record<string, unknown> {
  const sanitized: Record<string, unknown> = {};
  for (const [key, value] of Object.entries(properties)) {
    if (/title|prompt|code|text|input|body|header/i.test(key)) continue;
    if (/(?:url|uri|href|referr|pathname)/i.test(key)) {
      sanitized[key] = safeCurrentUrl();
    } else if (typeof value === "string" && key !== "$exception_level" && /message|stack|exception|error/i.test(key)) {
      sanitized[key] = "[redacted]";
    } else if (typeof value === "string" && /(?:https?:\/\/|file:\/\/)/i.test(value)) {
      sanitized[key] = safeCurrentUrl();
    } else if (Array.isArray(value)) {
      sanitized[key] = value.map((entry) => {
        if (typeof entry === "string") return /message|stack|exception|error/i.test(key) ? "[redacted]" : entry;
        return entry && typeof entry === "object" ? sanitizeProperties(entry as Record<string, unknown>) : entry;
      });
    } else if (value && typeof value === "object") {
      sanitized[key] = sanitizeProperties(value as Record<string, unknown>);
    } else {
      sanitized[key] = value;
    }
  }
  return sanitized;
}

function dntEnabled(): boolean {
  const legacy = window as Window & { doNotTrack?: string; msDoNotTrack?: string };
  const privacy = navigator as Navigator & { globalPrivacyControl?: boolean };
  return privacy.globalPrivacyControl === true || [navigator.doNotTrack, legacy.doNotTrack, legacy.msDoNotTrack].some(value => value === "1" || value === "yes");
}

function baseProperties(): Record<string, unknown> {
  return {
    app_version: currentTelemetry?.appVersion,
    app_revision: currentTelemetry?.appRevision,
    platform: currentContext.platform,
    user_role: currentTelemetry?.userRole,
    company_plan: currentContext.companyPlan ?? "unknown",
    screen: sanitizeRoute(window.location.pathname),
    $current_url: safeCurrentUrl(),
  };
}

/** This user's Suplex account, else this signed-in user on this host. */
function personId(telemetry: TelemetryResponse): string {
  return telemetry.accountId ?? `${telemetry.installationId}:user:${telemetry.userId}`;
}

function identify(): void {
  if (!client || !currentTelemetry?.installationId || !currentTelemetry.userId) return;
  client.identify(personId(currentTelemetry), {
    app_version: currentTelemetry.appVersion,
    app_revision: currentTelemetry.appRevision,
    platform: currentContext.platform,
    user_role: currentTelemetry.userRole,
  });
  client.group("host", currentTelemetry.installationId);
  if (currentContext.companyId) client.group("company", currentContext.companyId, { plan: currentContext.companyPlan ?? "unknown" });
  client.register(baseProperties());
}

function captureScreen(): void {
  if (!client || !currentTelemetry?.enabled) return;
  client?.capture("$pageview", baseProperties());
  client?.capture("screen_viewed", baseProperties());
  routeStartedAt = Date.now();
}

function analyticsScope(): string | undefined {
  if (!currentTelemetry?.installationId || !currentTelemetry.userId) return undefined;
  return `${personId(currentTelemetry)}:${currentContext.companyId ?? "none"}`;
}

function captureScreenForNewScope(): void {
  const scope = analyticsScope();
  if (!scope || scope === lastScreenScope) return;
  lastScreenScope = scope;
  captureScreen();
}

function captureEngagement(): void {
  if (!client || !currentTelemetry?.enabled) return;
  client.capture("session_engaged", { ...baseProperties(), duration_s: Math.max(0, Math.round((Date.now() - routeStartedAt) / 1000)) });
}

function disableCapture(): void {
  refreshGeneration += 1;
  currentTelemetry = undefined;
  lastScreenScope = undefined;
  if (client) {
    client.opt_out_capturing();
    client.resetGroups();
    client.reset();
  }
}

export function stopBrowserAnalytics(): void {
  disableCapture();
}

export async function applyTelemetry(response: TelemetryResponse): Promise<void> {
  const generation = ++refreshGeneration;
  if (!response.enabled || dntEnabled() || !response.projectKey || !response.host || !response.installationId || !response.userId) {
    disableCapture();
    return;
  }
  if ((initializedKey && initializedKey !== response.projectKey) || (initializedHost && initializedHost !== response.host)) {
    disableCapture();
    return;
  }
  const previousUser = currentTelemetry?.installationId && currentTelemetry.userId ? personId(currentTelemetry) : undefined;
  const nextUser = personId(response);
  const imported = await import("posthog-js");
  if (generation !== refreshGeneration) return;
  if (!client) client = imported.posthog;
  const activeClient = client;
  if (previousUser && previousUser !== nextUser) {
    activeClient.resetGroups();
    activeClient.reset();
    lastScreenScope = undefined;
  }
  currentTelemetry = response;
  if (!initializedKey) {
    activeClient.init(response.projectKey, {
      api_host: response.host,
      ui_host: "https://us.posthog.com",
      defaults: "2026-05-30",
      autocapture: false,
      capture_pageview: false,
      capture_pageleave: false,
      capture_exceptions: false,
      capture_performance: false,
      capture_heatmaps: false,
      capture_dead_clicks: false,
      rageclick: false,
      disable_session_recording: true,
      enable_recording_console_log: false,
      logs: { captureConsoleLogs: false },
      mask_all_text: true,
      mask_all_element_attributes: true,
      disable_surveys: true,
      disable_surveys_automatic_display: true,
      disable_web_experiments: true,
      opt_out_capturing_by_default: true,
      opt_out_persistence_by_default: true,
      respect_dnt: true,
      before_send: (event) => event ? { ...event, properties: sanitizeProperties(event.properties ?? {}) } : null,
    });
    initializedKey = response.projectKey;
    initializedHost = response.host;
  }
  activeClient.opt_in_capturing({ captureEventName: false });
  identify();
  captureScreenForNewScope();
}

export async function refreshBrowserAnalytics(): Promise<void> {
  if (isAuthSuspended()) {
    disableCapture();
    return;
  }
  try { await applyTelemetry(await getTelemetry()); } catch { disableCapture(); }
}

export function updateBrowserAnalyticsContext(context: BrowserAnalyticsContext): void {
  const companyChanged = currentContext.companyId !== context.companyId;
  currentContext = context;
  if (companyChanged) {
    client?.resetGroups();
    lastScreenScope = undefined;
  }
  identify();
  captureScreenForNewScope();
}

export type ExceptionMechanism = "generic" | "onerror" | "onunhandledrejection" | "react.uncaught" | "react.caught" | "react.recoverable";

const unhandledMechanisms = new Set<ExceptionMechanism>(["onerror", "onunhandledrejection", "react.uncaught"]);
const exceptionTypes = new Set(["Error", "TypeError", "RangeError", "ReferenceError", "SyntaxError", "URIError", "EvalError"]);
// One report per error object, so React's rethrow to `window.onerror` is not a second exception.
const reported = new WeakSet<object>();

/**
 * Sends one sanitized exception. Messages never leave the browser: the type is
 * one of the built-in names, the value is fixed, and frames hold only function
 * names, `app://suplex/` bundle paths, and positions of this origin's scripts.
 */
export function captureBrowserException(reason: unknown, source?: { line?: number; column?: number; mechanism?: ExceptionMechanism }): void {
  if (!client || !currentTelemetry?.enabled) return;
  if (reason !== null && typeof reason === "object") {
    if (reported.has(reason)) return;
    reported.add(reason);
  }
  const mechanism = source?.mechanism ?? "generic";
  const rawType = reason instanceof Error ? reason.name : "Error";
  const type = exceptionTypes.has(rawType) ? rawType : "Error";
  const line = Number.isSafeInteger(source?.line) ? Math.max(0, source?.line ?? 0) : 0;
  const column = Number.isSafeInteger(source?.column) ? Math.max(0, source?.column ?? 0) : 0;
  const frames = reason instanceof Error ? parseStack(reason.stack, window.location.origin) : [];
  const safe = new Error(`Browser ${type}`);
  safe.name = type;
  safe.stack = `${type}: Browser ${type}\n    at app (suplex://app.js:${line}:${column})`;
  const list = [{
    type,
    value: `Browser ${type}`,
    mechanism: { type: mechanism, handled: !unhandledMechanisms.has(mechanism), synthetic: frames.length === 0 },
    stacktrace: {
      type: "raw",
      // PostHog reads the outermost call first.
      frames: frames.length ? frames.reverse() : [{ platform: "web:javascript", filename: "suplex://app.js", function: "app", lineno: line, colno: column, in_app: true, resolved: true }],
    },
  }];
  client.captureException(safe, { ...baseProperties(), source_line: line, source_column: column, $exception_list: list, $exception_level: unhandledMechanisms.has(mechanism) ? "fatal" : "error" });
}

/** For `createRoot`'s `onUncaughtError`, `onCaughtError`, and `onRecoverableError`. */
export function captureReactError(kind: "uncaught" | "caught" | "recoverable", error: unknown): void {
  captureBrowserException(error, { mechanism: `react.${kind}` });
}

function captureApiFailure({ url, method, status, code }: { url: string; method?: string; status: number; code?: string }): void {
  if (!client || !currentTelemetry?.enabled) return;
  let pathname = "/";
  try { pathname = new URL(url, window.location.origin).pathname; } catch { /* Use the root route. */ }
  const upper = method?.toUpperCase() ?? "GET";
  client.capture("api_request_failed", {
    ...baseProperties(),
    api_route: sanitizeRoute(pathname),
    http_method: httpMethods.has(upper) ? upper : "OTHER",
    status,
    error_code: code && apiErrorCodes.has(code) ? code : "unknown",
  });
}

function routeChanged(): void {
  captureEngagement();
  captureScreen();
}

export function installBrowserAnalytics(): () => void {
  if (installed) return () => undefined;
  installed = true;
  registerApiFailureCapture(captureApiFailure);
  const refresh = (): void => {
    if (isAuthSuspended()) return;
    void refreshBrowserAnalytics();
  };
  const startTimer = (): void => {
    if (refreshTimer === undefined && !isAuthSuspended()) {
      refreshTimer = window.setInterval(refresh, 30_000);
    }
  };
  const stopTimer = (): void => {
    if (refreshTimer !== undefined) {
      window.clearInterval(refreshTimer);
      refreshTimer = undefined;
    }
  };
  const storage = (event: StorageEvent): void => { if (event.key === telemetryRefreshKey) refresh(); };
  const visible = (): void => { if (document.visibilityState === "visible") refresh(); };
  const error = (event: ErrorEvent): void => captureBrowserException(event.error ?? event.message, { line: event.lineno, column: event.colno, mechanism: "onerror" });
  const rejection = (event: PromiseRejectionEvent): void => captureBrowserException(event.reason, { mechanism: "onunhandledrejection" });
  window.addEventListener("suplex:telemetry-change", refresh);
  window.addEventListener("suplex:navigate", routeChanged);
  window.addEventListener("popstate", routeChanged);
  window.addEventListener("storage", storage);
  window.addEventListener("pagehide", captureEngagement);
  window.addEventListener("error", error);
  window.addEventListener("unhandledrejection", rejection);
  document.addEventListener("visibilitychange", visible);
  const unsubscribeAuth = subscribeAuthState(() => {
    if (!installed) return;
    if (isAuthSuspended()) {
      stopTimer();
      disableCapture();
    } else {
      startTimer();
      refresh();
    }
  });
  if (!isAuthSuspended()) {
    startTimer();
    refresh();
  }
  return () => {
    installed = false;
    unsubscribeAuth();
    registerApiFailureCapture(undefined);
    window.removeEventListener("suplex:telemetry-change", refresh);
    window.removeEventListener("suplex:navigate", routeChanged);
    window.removeEventListener("popstate", routeChanged);
    window.removeEventListener("storage", storage);
    window.removeEventListener("pagehide", captureEngagement);
    window.removeEventListener("error", error);
    window.removeEventListener("unhandledrejection", rejection);
    document.removeEventListener("visibilitychange", visible);
    stopTimer();
    disableCapture();
  };
}

