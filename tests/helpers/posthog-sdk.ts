import { readFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { gunzipSync } from "node:zlib";
import type { Window as HappyWindow } from "happy-dom";

// The posthog-js build that the web app installs. framer-attribution.js loads the same SDK
// from the ingestion host as /static/array.js.
const require = createRequire(new URL("../../apps/web/package.json", import.meta.url));
const sdkSource = await readFile(require.resolve("posthog-js/dist/array.full.no-external.js"), "utf8");

const CHROME = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36";

export type SentEvent = {
  event: string;
  properties: Record<string, unknown>;
  $set?: Record<string, unknown>;
  $set_once?: Record<string, unknown>;
};

export type RealSdk = {
  // Every event in the batches that the SDK posted to the ingestion host.
  events(): SentEvent[];
  // Every URL that the SDK requested.
  requests(): string[];
  client(): { identify(id: string): void; capture(name: string, properties?: Record<string, unknown>): void };
  settle(): Promise<void>;
};

type Queued = { posthog?: { _i?: Array<[string, Record<string, unknown>]> } };

function decode(body: unknown): unknown[] {
  let text: string;
  // The body comes from the window's realm, so instanceof ArrayBuffer is false.
  const tag = Object.prototype.toString.call(body);
  if (tag === "[object ArrayBuffer]" || tag === "[object Uint8Array]") {
    text = gunzipSync(new Uint8Array(body as ArrayBuffer)).toString("utf8");
  } else if (typeof body === "string") {
    text = body.startsWith("data=") ? Buffer.from(decodeURIComponent(body.slice(5)), "base64").toString("utf8") : body;
  } else {
    throw new Error(`unexpected PostHog request body: ${Object.prototype.toString.call(body)}`);
  }
  const payload = JSON.parse(text) as { batch?: unknown[] } | unknown[];
  if (Array.isArray(payload)) return payload;
  return payload.batch ?? [payload];
}

// Runs the real posthog-js with the init options that framer-attribution.js queued in the
// window, and records what the SDK sends. Call it after the script has called posthog.init.
// The only change to those options is request_batching: false, so each event is posted at
// once instead of after the SDK's 3 s flush interval.
export function runRealSdk(window: HappyWindow, apiHost: string): RealSdk {
  const win = window as unknown as Queued & { fetch: unknown; Response: typeof Response };
  const queued = win.posthog?._i?.[0];
  if (!queued) throw new Error("framer-attribution.js did not call posthog.init");
  queued[1].request_batching = false;
  // The SDK drops events from a webdriver browser or an unknown user agent as bot traffic.
  Object.defineProperty(window.navigator, "webdriver", { configurable: true, value: false });
  Object.defineProperty(window.navigator, "userAgent", { configurable: true, value: CHROME });
  const events: SentEvent[] = [];
  const requests: string[] = [];
  const previousFetch = win.fetch as (url: unknown, init?: unknown) => Promise<unknown>;
  win.fetch = async (url: unknown, init?: { body?: unknown }) => {
    const href = String(url);
    if (!href.startsWith(apiHost)) return previousFetch(url, init);
    requests.push(href);
    if (new URL(href).pathname.startsWith("/e/")) events.push(...(decode(init?.body) as SentEvent[]));
    return new win.Response("{}", { status: 200, headers: { "Content-Type": "application/json" } });
  };
  window.eval(sdkSource);
  return {
    events: () => events,
    requests: () => requests,
    client: () => (window as unknown as { posthog: ReturnType<RealSdk["client"]> }).posthog,
    // The SDK compresses each request asynchronously.
    settle: () => new Promise(resolve => setTimeout(resolve, 100)),
  };
}

// Every string in a sent payload that parses as an absolute http(s) URL.
export function sentUrls(value: unknown, path = "", found: Array<[string, string]> = []): Array<[string, string]> {
  if (typeof value === "string") {
    if (/^https?:\/\//.test(value)) found.push([path, value]);
  } else if (value && typeof value === "object") {
    for (const [key, child] of Object.entries(value)) sentUrls(child, path ? `${path}.${key}` : key, found);
  }
  return found;
}
