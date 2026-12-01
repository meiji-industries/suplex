import { readFile } from "node:fs/promises";
import { Window as HappyWindow } from "happy-dom";
import { expect, test, vi } from "vitest";
import { runRealSdk, sentUrls } from "./helpers/posthog-sdk.js";

const root = new URL("../", import.meta.url);
const read = (path: string) => readFile(new URL(path, root), "utf8");
// suplex.sh serves analytics-config.js and then framer-attribution.js as /analytics.js.
const served = (await read("apps/server/src/hosted/analytics-config.js")) + (await read("apps/server/src/hosted/framer-attribution.js"));
const consentSource = await read("apps/server/src/hosted/consent.js");
const framerSource = await read("apps/server/src/hosted/framer-attribution.js");
const siteSource = await read("apps/server/src/hosted/site.rs");
const startSource = await read("apps/server/src/accounts/hosted/start.rs");
const inviteSource = await read("apps/server/src/accounts/hosted/invite.html");

const KEY = "suplex.analytics.consent.v1";
const VISITOR = "0190a1b2-c3d4-7e5f";
const SECRETS = ["marker-secret-1", "token-secret-2", "attempt_secret3", "cs_test_secret4"];
// A done page URL with every secret that a suplex.sh page URL can carry.
const DONE_URL = `https://suplex.sh/auth/done?signup=${SECRETS[0]}&token=${SECRETS[1]}&attempt=${SECRETS[2]}&session_id=${SECRETS[3]}&visitor=${VISITOR}&utm_source=news#frag-secret`;

type HostedWindow = Window & typeof globalThis & {
  posthog?: { _i: Array<[string, Record<string, unknown>]> };
};

function page({ url = DONE_URL, stored, gpc = false, dnt = false, gtag }: { url?: string; stored?: string; gpc?: boolean; dnt?: boolean; gtag?: unknown }) {
  const window = new HappyWindow({ url });
  // window.google_tag_data from a Google tag on the page.
  if (gtag) (window as unknown as { google_tag_data: unknown }).google_tag_data = gtag;
  window.document.write("<!doctype html><title>You are signed in · Suplex</title><script></script><a id='download' href='/download?platform=macos-arm64&visitor=x'>Download</a><form id='form' action='/account/delete/confirm'></form>");
  if (stored) window.localStorage.setItem(KEY, stored);
  if (gpc) Object.defineProperty(window.navigator, "globalPrivacyControl", { configurable: true, value: true });
  if (dnt) Object.defineProperty(window.navigator, "doNotTrack", { configurable: true, value: "1" });
  (window as unknown as { fetch: unknown }).fetch = vi.fn(() => new Promise(() => undefined));
  // page.html loads both scripts with `defer`, consent.js first.
  window.eval(consentSource);
  window.eval(served);
  return window;
}

function sdkScripts(window: HappyWindow) {
  return Array.from(window.document.scripts).map(script => script.src).filter(Boolean);
}

test("a suplex.sh page with a stored granted choice records one scrubbed $pageview as the website visitor", () => {
  const window = page({ stored: "granted" });
  const win = window as unknown as HostedWindow;
  const [apiKey, options] = win.posthog!._i[0]!;
  // The same project, ingestion host, and privacy settings as getsuplex.ai.
  expect(apiKey).toBe(framerSource.match(/apiKey: "(phc_[A-Za-z0-9]+)"/)![1]);
  expect(options).toMatchObject({
    api_host: "https://meta.suplex.sh",
    bootstrap: { distinctID: VISITOR },
    persistence: "localStorage",
    respect_dnt: true,
    capture_pageview: false,
    autocapture: false,
    disable_session_recording: true,
    enable_recording_console_log: false,
    disable_capture_url_hashes: true,
  });
  expect(sdkScripts(window)).toEqual(["https://meta.suplex.sh/static/array.js"]);

  const client = { capture: vi.fn(), get_distinct_id: () => VISITOR, opt_in_capturing: vi.fn(), opt_out_capturing: vi.fn() };
  (options.loaded as (loaded: unknown) => void)(client);
  expect(client.capture).toHaveBeenCalledTimes(1);
  const [name, properties] = client.capture.mock.calls[0]! as [string, Record<string, unknown>];
  expect(name).toBe("$pageview");
  expect(properties).toMatchObject({ surface: "suplex.sh", page_path: "/auth/done", attribution_first_source: "news" });

  // The SDK URL properties lose the query and fragment before send.
  const beforeSend = options.before_send as (event: { properties: Record<string, unknown> }) => { properties: Record<string, unknown> };
  const event = beforeSend({ properties: { ...properties, $current_url: DONE_URL, $set_once: { $initial_current_url: DONE_URL } } });
  expect(event.properties.$current_url).toBe("https://suplex.sh/auth/done");
  const sent = JSON.stringify([event, options.bootstrap]);
  for (const secret of [...SECRETS, "frag-secret"]) expect(sent).not.toContain(secret);

  // Page views only: links and forms keep their URLs, and a download click records nothing.
  expect(window.document.querySelector("#download")!.getAttribute("href")).toBe("/download?platform=macos-arm64&visitor=x");
  expect(window.document.querySelector("#form")!.getAttribute("action")).toBe("/account/delete/confirm");
  (window.document.querySelector("#download") as unknown as { click(): void }).click();
  expect(client.capture).toHaveBeenCalledTimes(1);
  expect((window as unknown as { dataLayer?: unknown[] }).dataLayer ?? []).toEqual([]);
  window.close();
});

test("the real SDK on a suplex.sh page sends the page and session entry URL without any secret", async () => {
  const window = new HappyWindow({ url: DONE_URL, settings: { disableJavaScriptFileLoading: true } });
  window.document.write("<!doctype html><title>You are signed in · Suplex</title><script></script>");
  Object.defineProperty(window.document, "referrer", { configurable: true, value: `https://suplex.sh/auth/start?token=${SECRETS[1]}` });
  window.localStorage.setItem(KEY, "granted");
  (window as unknown as { fetch: unknown }).fetch = vi.fn(() => new Promise(() => undefined));
  window.eval(consentSource);
  window.eval(served);
  const sdk = runRealSdk(window, "https://meta.suplex.sh");
  await sdk.settle();
  // identify sends the initial person properties in $set_once.
  sdk.client().identify("suplex-person-1");
  await sdk.settle();

  const events = sdk.events();
  const pageview = events.find(event => event.event === "$pageview")!;
  expect(pageview.properties).toMatchObject({ surface: "suplex.sh", distinct_id: VISITOR });
  for (const event of events) {
    expect(event.properties, event.event).toMatchObject({
      $current_url: "https://suplex.sh/auth/done",
      $session_entry_url: "https://suplex.sh/auth/done",
    });
    for (const key of ["$referrer", "$initial_referrer", "$session_entry_referrer"]) expect(event.properties, `${event.event} ${key}`).not.toHaveProperty(key);
  }
  const identify = events.find(event => event.event === "$identify")!;
  expect(identify.$set_once).toMatchObject({ $initial_current_url: "https://suplex.sh/auth/done", $initial_referrer: "https://suplex.sh" });
  for (const [path, url] of sentUrls(events)) expect(`${new URL(url).search}${new URL(url).hash}`, path).toBe("");
  const sent = JSON.stringify(events);
  for (const secret of [...SECRETS, "frag-secret"]) expect(sent).not.toContain(secret);
  expect(sdk.requests().filter(url => new URL(url).pathname.startsWith("/flags"))).toEqual([]);
  // localStorage persistence: the SDK sets no cookie that carries the page URL.
  expect(window.document.cookie).not.toContain("auth");
  window.close();
});

test("a consented suplex.sh page never asks the Google tag for a _gl", async () => {
  const decorate = vi.fn((url: string) => `${url}?_gl=1*mint*_ga*MTIz`);
  const bridge = vi.fn((_values: unknown, url: string) => `${url}?_gl=1*brg*_ga*MTIz`);
  const callback = vi.fn(() => ({ _ga: "GA1.1.123" }));
  const decorators = [{ callback, domains: ["suplex.sh"], fragment: false, forms: false }];
  const window = page({ url: "https://suplex.sh/start?gclid=abc", stored: "granted", gtag: { gl: { decorate, decorators }, glBridge: { decorate: bridge } } });
  const win = window as unknown as HostedWindow & { SuplexAnalytics: { grantConsent(): void } };
  win.SuplexAnalytics.grantConsent();
  const link = window.document.createElement("a");
  link.setAttribute("href", "https://suplex.sh/download?platform=macos-arm64");
  window.document.body.appendChild(link);
  await new Promise(resolve => window.setTimeout(resolve, 0));
  link.click();
  expect(link.getAttribute("href")).toBe("https://suplex.sh/download?platform=macos-arm64");
  expect(window.document.querySelector("#download")!.getAttribute("href")).toBe("/download?platform=macos-arm64&visitor=x");
  expect(decorate).not.toHaveBeenCalled();
  expect(bridge).not.toHaveBeenCalled();
  expect(callback).not.toHaveBeenCalled();
  window.close();
});

test("a suplex.sh page without a valid visitor starts PostHog without a bootstrap identity", () => {
  const window = page({ url: "https://suplex.sh/start?visitor=bad%20id", stored: "granted" });
  const options = (window as unknown as HostedWindow).posthog!._i[0]![1];
  expect(options).not.toHaveProperty("bootstrap");
  window.close();
});

for (const [label, settings] of [
  ["no stored choice", {}],
  ["a denied choice", { stored: "denied" }],
  ["Global Privacy Control", { stored: "granted", gpc: true }],
  ["Do Not Track", { stored: "granted", dnt: true }],
] as const) {
  test(`a suplex.sh page with ${label} loads no PostHog`, () => {
    const window = page(settings);
    expect((window as unknown as HostedWindow).posthog).toBeUndefined();
    expect(sdkScripts(window)).toEqual([]);
    window.close();
  });
}

test("accepting on a suplex.sh page starts PostHog for that page", () => {
  const window = page({ url: `https://suplex.sh/start?plan=pro&visitor=${VISITOR}` });
  expect((window as unknown as HostedWindow).posthog).toBeUndefined();
  const accept = Array.from(window.document.querySelectorAll("#suplex-analytics-consent button")).find(button => button.textContent === "Accept") as unknown as { click(): void };
  accept.click();
  const options = (window as unknown as HostedWindow).posthog!._i[0]![1];
  expect(options).toMatchObject({ bootstrap: { distinctID: VISITOR } });
  window.close();
});

test("the website snippet keeps its own defaults when no hosted configuration runs first", () => {
  const window = new HappyWindow({ url: `https://getsuplex.ai/?visitor=${VISITOR}` });
  window.document.write("<!doctype html><title>Suplex</title><script></script>");
  window.localStorage.setItem(KEY, "granted");
  window.eval(consentSource);
  window.eval(framerSource);
  const options = (window as unknown as HostedWindow).posthog!._i[0]![1];
  expect(options).not.toHaveProperty("bootstrap");
  expect(options).not.toHaveProperty("persistence");
  const client = { capture: vi.fn(), get_distinct_id: () => VISITOR, opt_in_capturing: vi.fn(), opt_out_capturing: vi.fn() };
  (options.loaded as (loaded: unknown) => void)(client);
  expect(client.capture.mock.calls[0]![1]).toMatchObject({ surface: "website" });
  window.close();
});

test("analytics platform values are the release feed platforms, and every Linux app link uses linux-desktop", () => {
  const feed = siteSource.slice(siteSource.indexOf("fn feed("), siteSource.indexOf("_ => return None"));
  const served = [...feed.matchAll(/"([a-z0-9-]+)" => \(/g)].map(match => match[1]!).filter(platform => !platform.startsWith("bootstrap-"));
  const allowlist = JSON.parse(framerSource.match(/var allowedPlatforms = (\[[^\]]*\]);/)![1]!) as string[];
  expect([...allowlist].sort()).toEqual([...served].sort());
  // The pages that offer the desktop app name the Linux app download one way.
  const pageLinks = [startSource, inviteSource].flatMap(source => [...source.matchAll(/\/download\?platform=([a-z0-9-]+)/g)].map(match => match[1]!));
  expect(pageLinks.length).toBeGreaterThan(0);
  for (const platform of pageLinks) {
    expect(allowlist).toContain(platform);
    if (platform.startsWith("linux")) expect(platform).toMatch(/^linux-desktop-(x64|arm64)$/);
  }
});
