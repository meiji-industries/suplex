import { useSyncExternalStore } from "react";

function initialAuthSuspended(): boolean {
  return typeof window !== "undefined"
    && (window.__SUPLEX_VIEW__ === "auth" || window.__SUPLEX_VIEW__ === "account-login");
}

let suspended = initialAuthSuspended();
const listeners = new Set<() => void>();
let verifyInFlight: Promise<boolean> | undefined;

function notify(): void {
  for (const listener of [...listeners]) {
    listener();
  }
}

export function isAuthSuspended(): boolean {
  return suspended;
}

export function markAuthExpired(): void {
  if (suspended) return;
  suspended = true;
  notify();
}

export function markAuthenticated(): void {
  if (!suspended) return;
  suspended = false;
  notify();
}

export function subscribeAuthState(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

export function useAuthSuspended(): boolean {
  return useSyncExternalStore(subscribeAuthState, isAuthSuspended, isAuthSuspended);
}

/**
 * Verifies the host session once across concurrent callers when a WebSocket closes
 * with an auth error or before delivering traffic.
 */
export function verifyAuthStatus(): Promise<boolean> {
  if (suspended) return Promise.resolve(false);
  if (verifyInFlight) return verifyInFlight;
  const request = fetch("/api/auth/status", { headers: { Accept: "application/json" } })
    .then(async (response) => {
      if (response.status === 401) {
        markAuthExpired();
        return false;
      }
      if (response.ok) {
        try {
          const body: unknown = await response.json();
          if (typeof body === "object" && body !== null && Reflect.get(body, "authenticated") === false) {
            markAuthExpired();
            return false;
          }
        } catch {
          // Ignore non-JSON bodies from proxies or test stubs.
        }
      }
      return !suspended;
    })
    .catch(() => !suspended)
    .finally(() => {
      if (verifyInFlight === request) verifyInFlight = undefined;
    });
  verifyInFlight = request;
  return request;
}
