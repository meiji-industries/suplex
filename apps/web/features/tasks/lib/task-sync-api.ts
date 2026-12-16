import type { SyncMessage } from "../../../contracts/generated/SyncMessage.js";
import type { SyncRequest } from "../../../contracts/generated/SyncRequest.js";
import { isAuthSuspended, subscribeAuthState, verifyAuthStatus } from "../../../lib/auth-session.js";
import { clientTabId } from "../../../shell/client-lifecycle.js";

const reconnectDelay = (attempt: number): number => Math.min(10_000, 1_000 * 2 ** attempt);
/** The server sends a frame every 15 seconds. Three missed frames mean the socket is dead. */
const silenceLimit = 45_000;

/** The watch of a new connection. The server watches nothing until the browser sends a request. */
const idle = JSON.stringify({ type: "watch", agentTaskIds: [], openTaskId: null } satisfies SyncRequest);

/**
 * Opens the company sync socket and opens it again after each loss.
 * `onDown` runs when the socket closes or goes silent. `watch` replaces what the server pushes beyond the company lists;
 * each new connection receives the last request again. `close` closes the socket.
 */
export function openTaskSync(companyId: string, onMessage: (message: SyncMessage) => void, onDown: () => void): { close: () => void; watch: (request: SyncRequest) => void } {
  let disposed = false;
  let socket: WebSocket | undefined;
  let retry: number | undefined;
  let watchdog: number | undefined;
  let attempt = 0;
  let request = idle;
  const release = (source: WebSocket): void => {
    window.clearTimeout(watchdog);
    source.onopen = null;
    source.onmessage = null;
    source.onclose = null;
    source.close();
  };
  const down = (source: WebSocket, code?: number, hadTraffic?: boolean): void => {
    if (disposed || source !== socket) return;
    socket = undefined;
    release(source);
    onDown();
    if (isAuthSuspended()) return;
    if (code === 4403) {
      void verifyAuthStatus();
      return;
    }
    retry = window.setTimeout(connect, reconnectDelay(attempt++));
    if (hadTraffic === false) {
      void verifyAuthStatus().then(authenticated => {
        if (!authenticated && retry !== undefined) {
          window.clearTimeout(retry);
          retry = undefined;
        }
      });
    }
  };
  const connect = (): void => {
    if (disposed || isAuthSuspended()) return;
    let next: WebSocket;
    try {
      const scheme = location.protocol === "https:" ? "wss" : "ws";
      const tabId = clientTabId();
      next = new WebSocket(`${scheme}://${location.host}/api/companies/${encodeURIComponent(companyId)}/sync${tabId ? `?tabId=${encodeURIComponent(tabId)}` : ""}`);
    } catch {
      // No WebSocket is available. The task list keeps its HTTP reads.
      return;
    }
    socket = next;
    let hadTraffic = false;
    const heard = (): void => {
      window.clearTimeout(watchdog);
      watchdog = window.setTimeout(() => down(next, undefined, hadTraffic), silenceLimit);
    };
    heard();
    next.onopen = () => { hadTraffic = true; if (request !== idle) next.send(request); };
    next.onmessage = event => {
      hadTraffic = true;
      let message: SyncMessage;
      try { message = JSON.parse(String(event.data)); } catch { down(next, undefined, hadTraffic); return; }
      attempt = 0;
      heard();
      onMessage(message);
    };
    next.onclose = event => down(next, event.code, hadTraffic);
  };
  const unsubscribeAuth = subscribeAuthState(() => {
    if (disposed || !isAuthSuspended()) return;
    window.clearTimeout(retry);
    retry = undefined;
    if (socket) {
      const active = socket;
      socket = undefined;
      release(active);
      onDown();
    }
  });
  connect();
  return {
    close: () => {
      disposed = true;
      unsubscribeAuth();
      window.clearTimeout(retry);
      if (socket) release(socket);
      socket = undefined;
    },
    watch: next => {
      const text = JSON.stringify(next);
      if (disposed || text === request) return;
      request = text;
      if (socket && socket.readyState === WebSocket.OPEN) socket.send(text);
    },
  };
}
