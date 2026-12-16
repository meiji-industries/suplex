import { lazy, Suspense, useCallback, useEffect, useRef, useState, type ReactElement } from "react";
import { Check, CheckCircle2, CircleAlert, Copy, RefreshCw, Terminal } from "lucide-react";

import type { HarnessKind } from "../../contracts/generated/HarnessKind.js";
import type { ProviderConnectionResponse } from "../../contracts/generated/ProviderConnectionResponse.js";
import { Alert, AlertDescription, AlertTitle } from "../../components/ui/alert.js";
import { Badge } from "../../components/ui/badge.js";
import { Button } from "../../components/ui/button.js";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "../../components/ui/dialog.js";
import { Spinner } from "../../components/ui/spinner.js";
import { ProviderIcon } from "../../components/app/provider-icons.js";
import { copyToClipboard } from "../../lib/clipboard.js";
import { isAuthSuspended, useAuthSuspended } from "../../lib/auth-session.js";
import { useIsMobile } from "../../lib/hooks/use-mobile.js";
import { useOptionalCompanyContext } from "../../shell/company-context.js";
import { checkProviderConnection, closeProviderLogin, startProviderLogin } from "./lib/provider-login-api.js";

const PaneTerminal = lazy(() => import("../tasks/task-chat/live-pane-terminal.js").then(module => ({ default: module.PaneTerminal })));

/** The last sign-in pane close. A new pane waits for it, because the server reuses a pane for the same login. */
let pendingClose: Promise<void> = Promise.resolve();

export type ProviderReconnectTarget = {
  provider: HarnessKind;
  providerInstanceId?: string | null | undefined;
  label: string;
  summary?: string | undefined;
  /** True when a runtime turn failed authentication (local CLI probes can still report loggedIn: true for expired OAuth sessions). */
  authFailed?: boolean | undefined;
};

export function ProviderReconnectDialog({
  target,
  onOpenChange,
  onReconnected,
  onContinue,
  continueBusy = false,
}: {
  target: ProviderReconnectTarget | null;
  onOpenChange: (open: boolean) => void;
  onReconnected?: (() => Promise<void> | void) | undefined;
  onContinue?: (() => Promise<void>) | undefined;
  continueBusy?: boolean | undefined;
}): ReactElement {
  const context = useOptionalCompanyContext();
  const isAdmin = context?.user?.role === "admin";
  const isMobile = useIsMobile();
  const canOpenTerminal = isAdmin && !isMobile;
  const [paneId, setPaneId] = useState<string | null>(null);
  const [opening, setOpening] = useState(false);
  const [terminalError, setTerminalError] = useState("");
  const [connection, setConnection] = useState<ProviderConnectionResponse | null>(null);
  const [checking, setChecking] = useState(false);
  const [copied, setCopied] = useState(false);
  const [continuing, setContinuing] = useState(false);
  const [continueError, setContinueError] = useState("");
  const paneRef = useRef<string | null>(null);
  paneRef.current = paneId;

  const targetKey = target ? `${target.provider}:${target.providerInstanceId ?? ""}` : "";

  const closeActivePane = useCallback(async (): Promise<void> => {
    const active = paneRef.current;
    paneRef.current = null;
    setPaneId(null);
    if (active) {
      pendingClose = closeProviderLogin(active);
      await pendingClose;
    }
  }, []);

  const openTerminal = useCallback(async (nextTarget: ProviderReconnectTarget, isCancelled: () => boolean = () => false): Promise<void> => {
    setOpening(true);
    setTerminalError("");
    try {
      await pendingClose;
      if (isCancelled()) return;
      const session = await startProviderLogin({ provider: nextTarget.provider, providerInstanceId: nextTarget.providerInstanceId });
      if (isCancelled()) {
        pendingClose = closeProviderLogin(session.paneId);
        return;
      }
      setPaneId(session.paneId);
    } catch (reason) {
      if (!isCancelled()) setTerminalError(reason instanceof Error ? reason.message : "Suplex could not open a sign-in terminal.");
    } finally {
      if (!isCancelled()) setOpening(false);
    }
  }, []);

  const authSuspended = useAuthSuspended();
  const refreshConnection = useCallback(async (
    nextTarget: ProviderReconnectTarget,
    options: { manual?: boolean } = {},
  ): Promise<void> => {
    if (isAuthSuspended()) return;
    if (options.manual) setChecking(true);
    try {
      const observed = await checkProviderConnection({
        provider: nextTarget.provider,
        providerInstanceId: nextTarget.providerInstanceId,
      });
      setConnection(observed);
    } catch {
      // Keep the last observation; sign-in and retry never depend on the probe.
    } finally {
      if (options.manual) setChecking(false);
    }
  }, []);

  useEffect(() => {
    if (!target || authSuspended) return;
    setPaneId(null);
    setTerminalError("");
    setConnection(null);
    setContinueError("");
    if (!isAdmin) return;
    let cancelled = false;
    void refreshConnection(target);
    if (canOpenTerminal) void openTerminal(target, () => cancelled);
    const timer = window.setInterval(() => {
      if (!isAuthSuspended()) void refreshConnection(target);
    }, 3_000);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
      const active = paneRef.current;
      paneRef.current = null;
      if (active) pendingClose = closeProviderLogin(active);
    };
  }, [authSuspended, targetKey, isAdmin, canOpenTerminal, refreshConnection]);

  useEffect(() => {
    if (!copied) return;
    const timer = window.setTimeout(() => setCopied(false), 1_500);
    return () => window.clearTimeout(timer);
  }, [copied]);

  const handleClose = async (): Promise<void> => {
    await closeActivePane();
    onOpenChange(false);
    await Promise.resolve(onReconnected?.()).catch(() => undefined);
  };

  const handleContinue = async (): Promise<void> => {
    if (!onContinue || continuing || continueBusy) return;
    setContinuing(true);
    setContinueError("");
    try {
      await closeActivePane();
      await Promise.resolve(onReconnected?.()).catch(() => undefined);
      await onContinue();
      onOpenChange(false);
    } catch (reason) {
      setContinueError(reason instanceof Error ? reason.message : "Suplex could not resume the task.");
    } finally {
      setContinuing(false);
    }
  };

  const label = target?.label ?? "";
  const probeConnected = connection?.status === "connected";
  const untested = probeConnected && (target?.authFailed === true || connection.runtimeAuthFailed);
  const verifiedConnected = probeConnected && !untested;
  const loginCommand = connection?.loginCommand ?? "";
  const busy = continuing || continueBusy;

  return (
    <Dialog open={target !== null} onOpenChange={open => { if (!open && !busy) void handleClose(); }}>
      <DialogContent className="sm:max-w-3xl" showCloseButton={!busy} data-provider-reconnect-dialog>
        {target ? <>
          <DialogHeader>
            <div className="flex flex-wrap items-center gap-2 pr-8">
              <ProviderIcon provider={target.provider} tone="mono" />
              <DialogTitle>Sign in to {label}</DialogTitle>
              {verifiedConnected
                ? <Badge variant="secondary" data-provider-reconnect-status="connected"><CheckCircle2 />{connection.account ? `Connected · ${connection.account}` : "Connected"}</Badge>
                : untested
                  ? <Badge variant="outline" data-provider-reconnect-status="untested"><CircleAlert />Model access is not tested</Badge>
                  : connection?.status === "not-connected" || (connection === null && target.authFailed)
                    ? <Badge variant="destructive" data-provider-reconnect-status="not-connected">Not signed in</Badge>
                    : <Badge variant="outline" data-provider-reconnect-status="unknown"><CircleAlert />Status unknown</Badge>}
            </div>
            <DialogDescription>
              {verifiedConnected
                ? `${label} is signed in. ${onContinue ? "Continue the task or close this dialog." : "Close this dialog."}`
                : untested
                  ? `${label} reports a sign-in. Suplex cannot test model access. Sign in again${onContinue ? ", then select Retry and continue" : ""}.`
                  : `${label} cannot run models until you sign in again.`}
            </DialogDescription>
          </DialogHeader>

          {target.summary ? (
            <Alert variant={verifiedConnected ? "default" : "destructive"}>
              <CircleAlert />
              <AlertTitle>{verifiedConnected ? "Previous sign-in error" : "Model access stopped"}</AlertTitle>
              <AlertDescription><span className="text-foreground">{target.summary}</span></AlertDescription>
            </Alert>
          ) : null}

          {isAdmin ? (
            <div className="space-y-3">
              {canOpenTerminal ? (
                terminalError ? (
                  <Alert variant="destructive">
                    <Terminal />
                    <AlertTitle>Sign-in terminal is not available</AlertTitle>
                    <AlertDescription>
                      <p className="text-muted-foreground">{terminalError}</p>
                      <div className="mt-2 flex flex-wrap items-center gap-2 text-foreground">
                        <Button type="button" size="sm" variant="outline" disabled={opening} onClick={() => void openTerminal(target)}>
                          Retry the terminal
                        </Button>
                      </div>
                    </AlertDescription>
                  </Alert>
                ) : (
                  <div className="flex h-80 flex-col overflow-hidden rounded-md border bg-background sm:h-96" role="region" aria-label={`Sign-in terminal for ${label}`}>
                    <div className="flex h-8 shrink-0 items-center justify-between border-b bg-muted/40 px-3 text-xs text-muted-foreground">
                      <span className="truncate font-medium text-foreground">Sign-in terminal · {label}</span>
                      {opening ? <span className="flex items-center gap-1.5"><Spinner />Sign-in starts</span> : <span>Sign in below</span>}
                    </div>
                    <div className="min-h-0 flex-1 p-1.5">
                      {paneId
                        ? <Suspense fallback={null}><PaneTerminal path={`/api/admin/provider-login/${encodeURIComponent(paneId)}/terminal`} interactive paneId={paneId} label={`Sign-in pane for ${label}`} /></Suspense>
                        : <div className="flex h-full items-center justify-center gap-2 text-xs text-muted-foreground" aria-busy="true"><Spinner /><span>Starting the sign-in terminal…</span></div>}
                    </div>
                  </div>
                )
              ) : (
                <Alert>
                  <Terminal />
                  <AlertTitle>Sign-in terminal is not available on this screen</AlertTitle>
                  <AlertDescription>Run the command on the Suplex host. Then select Check the status.</AlertDescription>
                </Alert>
              )}

              {loginCommand ? (
                <div className="flex flex-wrap items-center justify-between gap-2 rounded-md border bg-muted/20 px-3 py-2 text-xs">
                  <span className="text-muted-foreground">{isMobile ? "Run on the Suplex host:" : "Or run on the Suplex host:"} <code className="break-all font-mono text-foreground">{loginCommand}</code></span>
                  <Button type="button" size="xs" variant="outline" aria-label="Copy the sign-in command" onClick={() => { void copyToClipboard(loginCommand, "Copied the sign-in command to clipboard").then(setCopied); }}>
                    {copied ? <Check /> : <Copy />}{copied ? "Copied" : "Copy"}
                  </Button>
                </div>
              ) : null}
            </div>
          ) : (
            <Alert>
              <CircleAlert />
              <AlertTitle>Administrator sign-in is necessary</AlertTitle>
              <AlertDescription>Ask a Suplex administrator to sign in to {label} on this host.{onContinue ? " Then select Retry and continue." : ""}</AlertDescription>
            </Alert>
          )}

          {continueError ? <p role="alert" className="text-xs text-destructive">{continueError}</p> : null}

          <DialogFooter className="flex-col gap-2 sm:flex-row sm:items-center sm:justify-between">
            <div className="flex items-center gap-2">
              {isAdmin ? (
                <Button type="button" size="sm" variant="outline" disabled={checking || busy} onClick={() => void refreshConnection(target, { manual: true })}>
                  {checking ? <Spinner /> : <RefreshCw />}Check the status
                </Button>
              ) : null}
            </div>
            <div className="flex flex-wrap items-center justify-end gap-2">
              <Button type="button" size="sm" variant={onContinue ? "outline" : "default"} disabled={busy} onClick={() => void handleClose()}>
                {onContinue ? "Close" : "Done"}
              </Button>
              {onContinue ? (
                <Button type="button" size="sm" disabled={busy} onClick={() => void handleContinue()}>
                  {busy ? <Spinner /> : null}Retry and continue
                </Button>
              ) : null}
            </div>
          </DialogFooter>
        </> : null}
      </DialogContent>
    </Dialog>
  );
}
