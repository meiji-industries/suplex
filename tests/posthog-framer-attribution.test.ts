import { readFile } from "node:fs/promises";
import { Window as HappyWindow } from "happy-dom";
import { expect, test, vi } from "vitest";
import { runRealSdk, sentUrls } from "./helpers/posthog-sdk.js";

const source = await readFile(new URL("../apps/server/src/hosted/framer-attribution.js", import.meta.url), "utf8");
// suplex.sh loads this configuration before the same file as /analytics.js.
const configSource = await readFile(new URL("../apps/server/src/hosted/analytics-config.js", import.meta.url), "utf8");
// Framer loads the shared banner from https://suplex.sh/consent.js next to this file.
const consentSource = await readFile(new URL("../apps/server/src/hosted/consent.js", import.meta.url), "utf8");

type AnalyticsWindow = Window & typeof globalThis & {
  SuplexAnalytics: { grantConsent(): void; denyConsent(): void; clearConsent(): void };
  posthog: { _i: Array<[string, Record<string, unknown>]> };
  dataLayer?: unknown[];
};

function fixture(url = "https://suplex.sh/download?utm_source=github&utm_campaign=launch&gclid=abc_123&secret=do-not-send", privacySignal = false) {
  const window = new HappyWindow({ url, settings: { disableIframePageLoading: true } });
  window.document.write("<!doctype html><title>Download</title><script></script><a id='download' href='https://suplex.sh/download?platform=macos-arm64&token=private'>Download</a>");
  Object.defineProperty(window.document, "referrer", { configurable: true, value: "https://news.example/story?private=yes" });
  if (privacySignal) Object.defineProperty(window.navigator, "globalPrivacyControl", { configurable: true, value: true });
  // The version request never answers here, so the version stays unknown.
  (window as unknown as { fetch: unknown }).fetch = vi.fn(() => new Promise(() => undefined));
  window.eval(consentSource);
  window.eval(source);
  return window;
}

test("defaults to no capture, no replay, and no third-party pixel", () => {
  const window = fixture();
  const win = window as unknown as AnalyticsWindow;
  expect(win.posthog).toBeUndefined();
  expect(window.document.querySelector("#suplex-analytics-consent")?.textContent).toContain("Suplex collects usage data to improve the product.");
  expect(Array.from(window.document.scripts).map(script => script.src).filter(Boolean)).toEqual([]);
  expect(win.localStorage.getItem("suplex.analytics.attribution.v1")).toBeNull();
  win.SuplexAnalytics.grantConsent();
  const [apiKey, options] = win.posthog._i[0]!;
  expect(apiKey).toMatch(/^phc_/);
  expect(options).toMatchObject({
    api_host: "https://meta.suplex.sh",
    ui_host: "https://us.posthog.com",
    defaults: "2026-05-30",
    respect_dnt: true,
    // The page URL properties are sent and reduced by before_send; the referrers are not sent.
    property_denylist: ["$referrer", "$initial_referrer", "$session_entry_referrer"],
    advanced_disable_flags: true,
    opt_out_capturing_by_default: true,
    capture_pageview: false,
    autocapture: false,
    disable_session_recording: true,
  });
  expect(options).not.toHaveProperty("session_recording");
  expect(Array.from(window.document.scripts).map(script => script.src).filter(Boolean)).toEqual(["https://meta.suplex.sh/static/array.js"]);
  window.close();
});

test("scrubs SDK-added URL properties before send", () => {
  const window = fixture();
  const win = window as unknown as AnalyticsWindow;
  win.SuplexAnalytics.grantConsent();
  const options = win.posthog._i[0]![1];
  const beforeSend = options.before_send as (event: { properties: Record<string, unknown> }) => { properties: Record<string, unknown> };
  const event = beforeSend({ properties: {
    $current_url: "https://suplex.sh/product?token=private#secret",
    $referrer: "https://search.example/results?q=private",
    $session_entry_url: "https://getsuplex.ai/welcome?platform=windows-x64&gclid=secret#private",
    $session_entry_referrer: "https://search.example/results?q=private",
    $set: { $session_entry_url: "https://getsuplex.ai/pricing?gclid=secret" },
    $set_once: {
      $initial_current_url: "https://suplex.sh/?gclid=secret",
      $initial_referrer: "https://news.example/story?id=private",
      $session_entry_url: "https://getsuplex.ai/?utm_source=private&gclid=secret",
    },
  } });
  expect(event.properties).toMatchObject({
    $current_url: "https://suplex.sh/product",
    $referrer: "https://search.example",
    $session_entry_url: "https://getsuplex.ai/welcome",
    $session_entry_referrer: "https://search.example",
    $set: { $session_entry_url: "https://getsuplex.ai/pricing" },
    $set_once: { $initial_current_url: "https://suplex.sh/", $initial_referrer: "https://news.example", $session_entry_url: "https://getsuplex.ai/" },
  });
  expect(JSON.stringify(event)).not.toMatch(/private|secret/);
  window.close();
});

test("the real SDK sends the page URL and the session entry URL as origin and path", async () => {
  const landing = "https://getsuplex.ai/welcome?platform=windows-x64&gclid=x&ref=query-secret#hash-secret";
  const window = new HappyWindow({ url: landing, settings: { disableIframePageLoading: true, disableJavaScriptFileLoading: true } });
  window.document.write("<!doctype html><title>Welcome</title><script></script>");
  Object.defineProperty(window.document, "referrer", { configurable: true, value: "https://news.example/story?id=referrer-secret" });
  (window as unknown as { fetch: unknown }).fetch = vi.fn(() => new Promise(() => undefined));
  window.eval(consentSource);
  window.eval(source);
  const win = window as unknown as AnalyticsWindow;
  win.SuplexAnalytics.grantConsent();
  const sdk = runRealSdk(window, "https://meta.suplex.sh");
  await sdk.settle();
  sdk.client().identify("website-person-1");
  await sdk.settle();

  const events = sdk.events();
  expect(events.map(event => event.event)).toEqual(expect.arrayContaining(["$pageview", "$identify"]));
  for (const event of events) {
    expect(event.properties, event.event).toMatchObject({
      $current_url: "https://getsuplex.ai/welcome",
      $session_entry_url: "https://getsuplex.ai/welcome",
      $session_entry_pathname: "/welcome",
    });
    // The referrers are still not sent, as before.
    for (const key of ["$referrer", "$initial_referrer", "$session_entry_referrer"]) expect(event.properties, `${event.event} ${key}`).not.toHaveProperty(key);
  }
  const identify = events.find(event => event.event === "$identify")!;
  expect(identify.$set_once).toMatchObject({ $initial_current_url: "https://getsuplex.ai/welcome", $initial_referrer: "https://news.example" });
  // No sent URL keeps a query or a fragment, and no request skips before_send.
  for (const [path, url] of sentUrls(events)) expect(`${new URL(url).search}${new URL(url).hash}`, path).toBe("");
  expect(JSON.stringify(events)).not.toMatch(/query-secret|hash-secret|referrer-secret|platform=/);
  expect(sdk.requests().filter(url => new URL(url).pathname.startsWith("/flags"))).toEqual([]);

  // A withdrawn choice sends nothing more.
  const sent = events.length;
  win.SuplexAnalytics.denyConsent();
  sdk.client().capture("after_withdrawal");
  await sdk.settle();
  expect(sdk.events().slice(sent).map(event => event.event)).not.toContain("after_withdrawal");
  window.close();
});

test("does not load or persist consent when Global Privacy Control is enabled", () => {
  const window = fixture(undefined, true);
  const win = window as unknown as AnalyticsWindow;
  expect(win.posthog).toBeUndefined();
  expect(window.document.querySelector("#suplex-analytics-consent")).toBeNull();
  expect(window.document.querySelector("#suplex-analytics-settings")).toBeNull();
  win.SuplexAnalytics.grantConsent();
  expect(win.localStorage.getItem("suplex.analytics.consent.v1")).toBeNull();
  expect(win.posthog).toBeUndefined();
  window.close();
});

test("revalidates persisted attribution against the bounded allowlist", () => {
  const window = fixture();
  const win = window as unknown as AnalyticsWindow;
  win.localStorage.setItem("suplex.analytics.attribution.v1", JSON.stringify({
    first: { source: "x".repeat(500), referrer_domain: "evil.example/path?secret=yes", unknown: "private" },
    last: { gclid: "invalid value with spaces" },
  }));
  win.SuplexAnalytics.grantConsent();
  const options = win.posthog._i[0]![1];
  const capture = vi.fn();
  (options.loaded as (loadedClient: unknown) => void)({ capture, opt_in_capturing: vi.fn(), opt_out_capturing: vi.fn() });
  const properties = capture.mock.calls[0]![1] as Record<string, unknown>;
  expect(properties.attribution_first_source).toBe("x".repeat(120));
  expect(properties).not.toHaveProperty("attribution_first_referrer_domain");
  expect(JSON.stringify(properties)).not.toMatch(/unknown|private|invalid value/);
  window.close();
});

test("rejecting consent persists the choice without loading the SDK", () => {
  const window = fixture();
  const win = window as unknown as AnalyticsWindow;
  const buttons = Array.from(window.document.querySelectorAll("#suplex-analytics-consent button"));
  (buttons[0] as unknown as { click(): void }).click();
  expect(win.localStorage.getItem("suplex.analytics.consent.v1")).toBe("denied");
  expect(win.posthog).toBeUndefined();
  expect(Array.from(window.document.scripts).map(script => script.src).filter(Boolean)).toEqual([]);
  expect(window.document.querySelector("#suplex-analytics-settings")?.textContent).toBe("Analytics settings");
  window.close();
});

test("the visible settings button revokes consent and reopens the choice", () => {
  const window = fixture();
  const win = window as unknown as AnalyticsWindow;
  win.SuplexAnalytics.grantConsent();
  const options = win.posthog._i[0]![1];
  const client = {
    capture: vi.fn(), opt_in_capturing: vi.fn(), opt_out_capturing: vi.fn()
  };
  (options.loaded as (loadedClient: unknown) => void)(client);
  const settings = window.document.querySelector("#suplex-analytics-settings") as unknown as { click(): void };
  expect(settings).toBeTruthy();
  settings.click();
  expect(win.localStorage.getItem("suplex.analytics.consent.v1")).toBeNull();
  expect(client.opt_out_capturing).toHaveBeenCalledTimes(1);
  expect(window.document.querySelector("#suplex-analytics-settings")).toBeNull();
  expect(window.document.querySelector("#suplex-analytics-consent")?.textContent).toContain("Accept");
  window.close();
});

test("captures only allowlisted, bounded attribution after consent", () => {
  const window = fixture();
  const win = window as unknown as AnalyticsWindow;
  win.SuplexAnalytics.grantConsent();
  const options = win.posthog._i[0]![1];
  const capture = vi.fn();
  const client = {
    capture,
    opt_in_capturing: vi.fn(),
    opt_out_capturing: vi.fn(),
  };
  (options.loaded as (loadedClient: unknown) => void)(client);
  expect(capture).toHaveBeenCalledWith("$pageview", expect.objectContaining({
    surface: "website",
    page_path: "/download",
    attribution_first_source: "github",
    attribution_first_campaign: "launch",
    attribution_first_gclid: "abc_123",
    attribution_first_referrer_domain: "news.example",
  }));
  const pageview = capture.mock.calls[0]![1] as Record<string, unknown>;
  expect(JSON.stringify(pageview)).not.toContain("secret");
  expect(JSON.stringify(pageview)).not.toContain("private=yes");
  window.close();
});

test("emits consented download conversion without leaking the destination query", () => {
  const window = fixture("https://getsuplex.ai/");
  const win = window as unknown as AnalyticsWindow;
  win.SuplexAnalytics.grantConsent();
  const options = win.posthog._i[0]![1];
  const capture = vi.fn();
  (options.loaded as (client: unknown) => void)({ capture, get_distinct_id: () => "0190a1b2-c3d4-7e5f", opt_in_capturing: vi.fn(), opt_out_capturing: vi.fn() });
  capture.mockClear();
  const link = window.document.querySelector("#download") as unknown as { click(): void; href: string };
  link.click();
  // Without a configured version or a link version, the version is "unknown".
  expect(capture).toHaveBeenCalledWith("website_download_clicked", expect.objectContaining({ platform: "macos-arm64", version: "unknown", destination_domain: "suplex.sh" }));
  expect(capture.mock.calls.filter(([event]) => event === "website_download_clicked")).toHaveLength(1);
  expect(JSON.stringify(capture.mock.calls)).not.toContain("token=private");
  // The dataLayer push is on by default.
  expect(win.dataLayer).toEqual([{ event: "website_download_clicked", ...capture.mock.calls[0]![1] }]);
  expect(new URL(link.href).searchParams.get("visitor")).toBe("0190a1b2-c3d4-7e5f");

  capture.mockClear();
  const unapproved = window.document.createElement("a");
  unapproved.href = "https://downloads.example/download?platform=macos-arm64";
  window.document.body.appendChild(unapproved);
  unapproved.click();
  expect(capture).not.toHaveBeenCalled();
  expect(unapproved.href).not.toContain("visitor");

  const trial = window.document.createElement("a");
  trial.href = "https://suplex.sh/start?plan=pro";
  window.document.body.appendChild(trial);
  trial.click();
  expect(capture).toHaveBeenCalledWith("website_cta_clicked", expect.objectContaining({ cta: "start-trial", destination_domain: "suplex.sh" }));
  expect(new URL(trial.href).searchParams.get("visitor")).toBe("0190a1b2-c3d4-7e5f");
  window.close();
});

// A getsuplex.ai ad landing: every click ID, every UTM value, and the Conversion Linker.
const LANDING = "https://getsuplex.ai/?gclid=Cj0K-test_1&gbraid=gb.1&wbraid=wb-1&msclkid=ms_1&fbclid=fb.1~x&utm_source=google&utm_medium=cpc&utm_campaign=spring&utm_term=agents&utm_content=hero&_gl=1*abc*_ga*MTIz";
const CAMPAIGN: Record<string, string> = {
  gclid: "Cj0K-test_1",
  gbraid: "gb.1",
  wbraid: "wb-1",
  msclkid: "ms_1",
  fbclid: "fb.1~x",
  utm_source: "google",
  utm_medium: "cpc",
  utm_campaign: "spring",
  utm_term: "agents",
  utm_content: "hero",
};
const LINKS = [
  "<a id='start' href='https://suplex.sh/start'>Start free</a>",
  "<a id='privacy' href='https://suplex.sh/privacy'>Privacy</a>",
  "<a id='docs' href='https://suplex.sh/docs'>Docs</a>",
  "<a id='own' href='https://suplex.sh/start?plan=pro&amp;utm_source=own&amp;_gl=own'>Trial</a>",
  "<a id='other' href='https://example.com/start'>Other</a>",
  "<a id='product' href='/product'>Product</a>",
  "<form id='form' method='post' action='https://suplex.sh/start/email'><button id='submit'>Go</button></form>",
].join("");

type Site = {
  url?: string;
  stored?: string;
  gpc?: boolean;
  dnt?: boolean;
  // The attribution a visit before this one stored.
  touch?: unknown;
  // consent.js loads after this file instead of before it.
  consentLast?: boolean;
  // Framer replaces document.addEventListener and drops what it receives.
  framerPatch?: boolean;
  // window.google_tag_data from the Google tag, set before this file runs.
  gtag?: unknown;
};

function landing({ url = LANDING, stored, gpc, dnt, touch, consentLast, framerPatch, gtag }: Site = {}) {
  const window = new HappyWindow({ url, settings: { disableIframePageLoading: true } });
  if (gtag) (window as unknown as { google_tag_data: unknown }).google_tag_data = gtag;
  window.document.write(`<!doctype html><title>Suplex</title><script></script>${LINKS}`);
  if (stored) window.localStorage.setItem("suplex.analytics.consent.v1", stored);
  if (touch) window.localStorage.setItem("suplex.analytics.attribution.v1", JSON.stringify(touch));
  if (gpc) Object.defineProperty(window.navigator, "globalPrivacyControl", { configurable: true, value: true });
  if (dnt) Object.defineProperty(window.navigator, "doNotTrack", { configurable: true, value: "1" });
  if (framerPatch) window.document.addEventListener = () => undefined;
  (window as unknown as { fetch: unknown }).fetch = vi.fn(() => new Promise(() => undefined));
  if (!consentLast) window.eval(consentSource);
  window.eval(source);
  if (consentLast) window.eval(consentSource);
  // Framer moves to another page without a reload before the visitor chooses.
  window.history.replaceState({}, "", "/pricing");
  return window;
}

function href(window: HappyWindow, selector: string) {
  const element = window.document.querySelector(selector)!;
  return new URL(element.getAttribute(element.tagName === "FORM" ? "action" : "href")!, window.location.href);
}

function open(window: HappyWindow, selector: string, type: "click" | "auxclick" | "contextmenu" | "submit" = "click") {
  const element = window.document.querySelector(selector)!;
  // The test stops navigation after every other listener ran.
  window.EventTarget.prototype.addEventListener.call(window, type, (event: { preventDefault(): void }) => event.preventDefault(), { once: true });
  const event = type === "submit"
    ? new window.Event("submit", { bubbles: true, cancelable: true })
    : new window.MouseEvent(type, { bubbles: true, cancelable: true, button: type === "auxclick" ? 1 : type === "contextmenu" ? 2 : 0 });
  element.dispatchEvent(event);
  return href(window, selector);
}

function accept(window: HappyWindow) {
  const buttons = Array.from(window.document.querySelectorAll("#suplex-analytics-consent button"));
  (buttons.find(button => button.textContent === "Accept") as unknown as { click(): void }).click();
}

function loadClient(window: HappyWindow) {
  const options = (window as unknown as AnalyticsWindow).posthog._i[0]![1];
  (options.loaded as (client: unknown) => void)({ capture: vi.fn(), get_distinct_id: () => "0190a1b2-c3d4-7e5f", opt_in_capturing: vi.fn(), opt_out_capturing: vi.fn() });
}

const CARRIED = [...Object.keys(CAMPAIGN), "_gl", "visitor"];

test("an ad landing accepted after an in-page navigation carries its campaign to every suplex.sh link", () => {
  const window = landing();
  expect(window.localStorage.getItem("suplex.analytics.attribution.v1")).toBeNull();
  // Before consent nothing is added.
  expect([...open(window, "#start").searchParams.keys()]).toEqual([]);
  accept(window);
  const stored = JSON.parse(window.localStorage.getItem("suplex.analytics.attribution.v1")!);
  const touch = Object.fromEntries(Object.entries(CAMPAIGN).map(([key, value]) => [key.replace(/^utm_/, ""), value]));
  expect(stored).toEqual({ first: touch, last: touch });
  loadClient(window);

  const start = open(window, "#start");
  expect(start.pathname).toBe("/start");
  for (const [key, value] of Object.entries(CAMPAIGN)) expect(start.searchParams.get(key), key).toBe(value);
  expect(start.searchParams.get("consent")).toBe("granted");
  expect(start.searchParams.get("_gl")).toBe("1*abc*_ga*MTIz");
  expect(start.searchParams.get("visitor")).toBe("0190a1b2-c3d4-7e5f");
  // Opening the link again adds nothing twice.
  expect(open(window, "#start").toString()).toBe(start.toString());

  for (const [selector, type] of [["#privacy", "auxclick"], ["#docs", "contextmenu"], ["#form", "submit"]] as const) {
    const decorated = open(window, selector, type);
    for (const key of CARRIED) expect(decorated.searchParams.getAll(key), `${selector} ${key}`).toHaveLength(1);
    expect(decorated.searchParams.get("gclid")).toBe("Cj0K-test_1");
    expect(decorated.searchParams.get("consent")).toBe("granted");
  }

  // A value the link already has is kept.
  const own = open(window, "#own");
  expect(own.searchParams.getAll("utm_source")).toEqual(["own"]);
  expect(own.searchParams.getAll("_gl")).toEqual(["own"]);
  expect(own.searchParams.get("gclid")).toBe("Cj0K-test_1");
  expect(own.searchParams.get("plan")).toBe("pro");

  // Other sites and same-site links get nothing.
  expect(open(window, "#other").toString()).toBe("https://example.com/start");
  expect(window.document.querySelector("#product")!.getAttribute("href")).toBe("/product");
  window.close();
});

test("the newest touch with a campaign is the one links carry", () => {
  const window = landing({ url: "https://getsuplex.ai/?utm_source=newsletter", stored: "granted" });
  window.localStorage.setItem("suplex.analytics.attribution.v1", JSON.stringify({
    first: { source: "first", gclid: "first-click" },
    last: { referrer_domain: "news.example" },
  }));
  // A referrer-only last touch falls back to the first touch.
  expect(open(window, "#start").searchParams.get("gclid")).toBe("first-click");
  window.localStorage.setItem("suplex.analytics.attribution.v1", JSON.stringify({
    first: { source: "first", gclid: "first-click" },
    last: { source: "last", medium: "cpc" },
  }));
  const start = open(window, "#start");
  expect(start.searchParams.get("utm_source")).toBe("last");
  expect(start.searchParams.get("utm_medium")).toBe("cpc");
  expect(start.searchParams.has("gclid")).toBe(false);
  window.close();
});

test("without granted consent nothing is stored or added to any link", () => {
  const cases: Array<[string, Site, ((window: HappyWindow) => void) | undefined]> = [
    ["absent", {}, undefined],
    ["denied", {}, window => (Array.from(window.document.querySelectorAll("#suplex-analytics-consent button")).find(button => button.textContent === "Reject") as unknown as { click(): void }).click()],
    ["stored denied", { stored: "denied" }, undefined],
    ["GPC", { gpc: true }, window => (window as unknown as AnalyticsWindow).SuplexAnalytics.grantConsent()],
    ["GPC after a granted choice", { gpc: true, stored: "granted" }, undefined],
    ["DNT", { dnt: true }, window => (window as unknown as AnalyticsWindow).SuplexAnalytics.grantConsent()],
  ];
  for (const [name, site, act] of cases) {
    const window = landing(site);
    act?.(window);
    expect(window.localStorage.getItem("suplex.analytics.attribution.v1"), name).toBeNull();
    for (const [selector, type] of [["#start", "click"], ["#privacy", "auxclick"], ["#docs", "contextmenu"], ["#form", "submit"], ["#other", "click"]] as const) {
      const decorated = open(window, selector, type);
      for (const key of CARRIED) expect(decorated.searchParams.has(key), `${name} ${selector} ${key}`).toBe(false);
    }
    window.close();
  }
});

test("a withdrawn choice removes the parameters this file added", () => {
  const window = landing();
  accept(window);
  loadClient(window);
  expect(open(window, "#start").searchParams.get("gclid")).toBe("Cj0K-test_1");
  (window.document.querySelector("#suplex-analytics-settings") as unknown as { click(): void }).click();
  expect(window.localStorage.getItem("suplex.analytics.attribution.v1")).toBeNull();
  const start = open(window, "#start");
  for (const key of CARRIED) expect(start.searchParams.has(key), key).toBe(false);
  const own = open(window, "#own");
  expect(own.searchParams.get("utm_source")).toBe("own");
  expect(own.searchParams.get("_gl")).toBe("own");
  expect(own.searchParams.has("gclid")).toBe(false);
  window.close();
});

test("a click ID that is too long or unsafe is dropped, not cut", () => {
  const window = landing({ url: `https://getsuplex.ai/?gclid=${"a".repeat(257)}&fbclid=${"b".repeat(256)}&msclkid=bad%20id`, stored: "granted" });
  const start = open(window, "#start");
  expect(start.searchParams.has("gclid")).toBe(false);
  expect(start.searchParams.get("fbclid")).toBe("b".repeat(256));
  expect(start.searchParams.has("msclkid")).toBe(false);
  window.close();
});

test("neither website script can end an inline script element", () => {
  for (const text of [source, consentSource]) expect(text).not.toMatch(/<\/script/i);
});

// A visit before this one stored this touch. The page URL of this visit has no campaign.
const RETURNING_TOUCH = {
  first: { source: "google", medium: "cpc", campaign: "spring", gclid: "Cj0K-test_1" },
  last: { source: "google", medium: "cpc", campaign: "spring", term: "agents", content: "hero", gclid: "Cj0K-test_1" },
};
const RETURNING = { url: "https://getsuplex.ai/pricing", stored: "granted", touch: RETURNING_TOUCH };
const RETURNING_PARAMS: Record<string, string> = {
  gclid: "Cj0K-test_1",
  utm_source: "google",
  utm_medium: "cpc",
  utm_campaign: "spring",
  utm_term: "agents",
  utm_content: "hero",
};

function addLink(window: HappyWindow, id: string) {
  const link = window.document.createElement("a");
  link.id = id;
  link.setAttribute("href", "https://suplex.sh/start?plan=pro");
  window.document.body.appendChild(link);
}

for (const consentLast of [false, true]) {
  const order = consentLast ? "consent.js last" : "consent.js first";

  test(`a returning consented visitor's links carry the stored touch without a click (${order})`, () => {
    const window = landing({ ...RETURNING, consentLast });
    const win = window as unknown as AnalyticsWindow;
    for (const selector of ["#start", "#privacy", "#form"]) {
      const decorated = href(window, selector);
      for (const [key, value] of Object.entries(RETURNING_PARAMS)) expect(decorated.searchParams.get(key), `${selector} ${key}`).toBe(value);
      expect(decorated.searchParams.get("consent")).toBe("granted");
    }
    expect(href(window, "#other").toString()).toBe("https://example.com/start");
    expect(JSON.parse(window.localStorage.getItem("suplex.analytics.attribution.v1")!)).toEqual(RETURNING_TOUCH);

    // The SDK loads once, and only its loaded callback captures the pageview.
    expect(win.posthog._i).toHaveLength(1);
    expect(Array.from(window.document.scripts).map(script => script.src).filter(Boolean)).toEqual(["https://meta.suplex.sh/static/array.js"]);
    const options = win.posthog._i[0]![1];
    const capture = vi.fn();
    (options.loaded as (client: unknown) => void)({ capture, get_distinct_id: () => "0190a1b2-c3d4-7e5f", opt_in_capturing: vi.fn(), opt_out_capturing: vi.fn() });
    expect(capture.mock.calls.filter(([event]) => event === "$pageview")).toHaveLength(1);
    // The loaded client adds `visitor` to the links without a click.
    expect(href(window, "#start").searchParams.get("visitor")).toBe("0190a1b2-c3d4-7e5f");
    expect(href(window, "#start").searchParams.getAll("gclid")).toEqual(["Cj0K-test_1"]);
    window.close();
  });

  test(`a link that Framer renders later is decorated on window load (${order})`, () => {
    const window = landing({ ...RETURNING, consentLast });
    addLink(window, "late");
    expect(href(window, "#late").searchParams.has("gclid")).toBe(false);
    window.dispatchEvent(new window.Event("load"));
    const late = href(window, "#late");
    for (const [key, value] of Object.entries(RETURNING_PARAMS)) expect(late.searchParams.get(key), key).toBe(value);
    expect(late.searchParams.get("plan")).toBe("pro");
    window.close();
  });

  test(`a returning visitor with a privacy signal or a stored denial gets nothing (${order})`, () => {
    for (const site of [{ gpc: true }, { dnt: true }, { stored: "denied" }]) {
      const name = JSON.stringify(site);
      const window = landing({ ...RETURNING, ...site, consentLast });
      addLink(window, "late");
      window.dispatchEvent(new window.Event("load"));
      expect((window as unknown as AnalyticsWindow).posthog, name).toBeUndefined();
      for (const selector of ["#start", "#form", "#late"]) {
        for (const key of CARRIED) expect(href(window, selector).searchParams.has(key), `${name} ${selector} ${key}`).toBe(false);
        for (const key of CARRIED) expect(open(window, selector, selector === "#form" ? "submit" : "click").searchParams.has(key), `${name} ${selector} ${key}`).toBe(false);
      }
      window.close();
    }
  });
}

test("a click decorates the link when Framer replaced document.addEventListener", () => {
  const window = landing({ ...RETURNING, framerPatch: true });
  // A link that neither load decoration saw.
  addLink(window, "late");
  expect(href(window, "#late").searchParams.has("gclid")).toBe(false);
  const late = open(window, "#late");
  for (const [key, value] of Object.entries(RETURNING_PARAMS)) expect(late.searchParams.get(key), key).toBe(value);
  window.close();
});

test("the landing _gl is read before the click and stays bounded", () => {
  const window = landing({ url: `https://getsuplex.ai/?gclid=abc&_gl=1*abc`, stored: "granted" });
  // Framer drops the query before the visitor clicks.
  expect(href(window, "#start").searchParams.get("_gl")).toBe("1*abc");
  addLink(window, "late");
  expect(open(window, "#late").searchParams.get("_gl")).toBe("1*abc");
  window.close();

  const long = landing({ url: `https://getsuplex.ai/?gclid=abc&_gl=${"a".repeat(513)}`, stored: "granted" });
  expect(href(long, "#start").searchParams.get("gclid")).toBe("abc");
  expect(open(long, "#start").searchParams.has("_gl")).toBe(false);
  long.close();
});

type Capture = ReturnType<typeof vi.fn>;

// A Framer page with the download links, the SDK loaded, and a recorded capture.
type Fetch = (url: string, init?: Record<string, unknown>) => Promise<unknown>;

// A version response from https://suplex.sh/download/version.
function answer(body: unknown, ok = true): Fetch {
  return () => Promise.resolve({ ok, json: () => Promise.resolve(body) });
}

function site({ url = "https://getsuplex.ai/", stored = "granted", gpc = false, config, links = "", fetch = () => Promise.reject(new Error("offline")) }: { url?: string; stored?: string | null; gpc?: boolean; config?: Record<string, unknown>; links?: string; fetch?: Fetch | null } = {}) {
  const window = new HappyWindow({ url, settings: { disableIframePageLoading: true } });
  window.document.write(`<!doctype html><title>Suplex</title><script></script>${links}`);
  // Framer replaces document.addEventListener and drops what it receives.
  window.document.addEventListener = () => undefined;
  if (stored) window.localStorage.setItem("suplex.analytics.consent.v1", stored);
  if (gpc) Object.defineProperty(window.navigator, "globalPrivacyControl", { configurable: true, value: true });
  if (config) (window as unknown as { SUPLEX_POSTHOG_CONFIG: unknown }).SUPLEX_POSTHOG_CONFIG = config;
  const request = vi.fn(fetch ?? (() => Promise.reject(new Error("no fetch"))));
  (window as unknown as { fetch: unknown }).fetch = fetch ? request : undefined;
  window.eval(consentSource);
  window.eval(source);
  const capture: Capture = vi.fn();
  const load = () => {
    const options = (window as unknown as AnalyticsWindow).posthog._i[0]![1];
    (options.loaded as (client: unknown) => void)({ capture, get_distinct_id: () => "0190a1b2-c3d4-7e5f", opt_in_capturing: vi.fn(), opt_out_capturing: vi.fn() });
  };
  return { window, win: window as unknown as AnalyticsWindow, capture, load, request };
}

function events(capture: Capture, name: string) {
  return capture.mock.calls.filter(([event]) => event === name).map(([, properties]) => properties as Record<string, unknown>);
}

function click(window: HappyWindow, selector: string) {
  // The test stops navigation after every other listener ran.
  window.EventTarget.prototype.addEventListener.call(window, "click", (event: { preventDefault(): void }) => event.preventDefault(), { once: true });
  window.document.querySelector(selector)!.dispatchEvent(new window.MouseEvent("click", { bubbles: true, cancelable: true, button: 0 }));
}

const WELCOME_LINKS = [
  "<a id='windows' href='/welcome?platform=windows-x64'>Windows</a>",
  "<a id='deb' href='https://getsuplex.ai/welcome?platform=linux-desktop-x64'>Linux</a>",
  "<a id='bare' href='/welcome'>Welcome</a>",
  "<a id='unknown' href='/welcome?platform=amiga'>Amiga</a>",
  "<a id='marked' data-suplex-download href='/welcome?platform=bootstrap-linux-x64'>Bootstrap</a>",
  "<a id='other-welcome' href='https://example.com/welcome?platform=windows-x64'>Other</a>",
  "<a id='download-windows' href='https://suplex.sh/download?platform=windows-x64'>Windows</a>",
  "<a id='download-deb' href='https://suplex.sh/download?platform=linux-desktop-x64'>Linux</a>",
].join("");

test("a /welcome download link click is captured once and pushed to dataLayer under Framer's patched listeners", () => {
  const { window, win, capture, load } = site({ links: WELCOME_LINKS });
  load();
  click(window, "#windows");
  const [clicked, ...rest] = events(capture, "website_download_clicked");
  expect(rest).toEqual([]);
  expect(clicked).toMatchObject({ surface: "website", cta: "download", platform: "windows-x64", version: "unknown", destination_domain: "getsuplex.ai", page_path: "/" });
  expect(win.dataLayer).toEqual([{ event: "website_download_clicked", ...clicked }]);
  window.close();
});

test("windows-x64 and linux-desktop-x64 /download and /welcome links report their platform", () => {
  const { window, capture, load } = site({ links: WELCOME_LINKS });
  load();
  for (const selector of ["#windows", "#deb", "#download-windows", "#download-deb"]) click(window, selector);
  expect(events(capture, "website_download_clicked").map(properties => [properties.platform, properties.destination_domain])).toEqual([
    ["windows-x64", "getsuplex.ai"],
    ["linux-desktop-x64", "getsuplex.ai"],
    ["windows-x64", "suplex.sh"],
    ["linux-desktop-x64", "suplex.sh"],
  ]);
  window.close();
});

test("a /welcome link without a known platform is not a download", () => {
  const { window, win, capture, load } = site({ links: WELCOME_LINKS });
  load();
  capture.mockClear();
  for (const selector of ["#bare", "#unknown", "#marked", "#other-welcome"]) click(window, selector);
  expect(capture).not.toHaveBeenCalled();
  expect(win.dataLayer).toBeUndefined();
  window.close();
});

test("without consent or with a privacy signal a download click sends nothing", () => {
  for (const options of [{ stored: null }, { stored: "denied" }, { gpc: true }, { gpc: true, stored: "granted" }]) {
    const name = JSON.stringify(options);
    const { window, win } = site({ ...options, links: WELCOME_LINKS });
    const conversions: unknown[] = [];
    window.addEventListener("suplex:conversion", event => conversions.push(event));
    for (const selector of ["#windows", "#download-windows"]) click(window, selector);
    expect(win.posthog, name).toBeUndefined();
    expect(win.dataLayer, name).toBeUndefined();
    expect(conversions, name).toEqual([]);
    window.close();
  }
  // Consent that is withdrawn stops the click events too.
  const { window, win, capture, load } = site({ links: WELCOME_LINKS });
  load();
  win.SuplexAnalytics.denyConsent();
  capture.mockClear();
  click(window, "#windows");
  expect(capture).not.toHaveBeenCalled();
  expect(win.dataLayer).toBeUndefined();
  window.close();
});

const WELCOME = "https://getsuplex.ai/welcome?platform=windows-x64&gclid=Cj0K-test_1&secret=private";

async function settle(window: HappyWindow) {
  await new Promise(resolve => window.setTimeout(resolve, 0));
}

test("the /welcome page sends website_download_started once, with a stored choice and history calls after load", async () => {
  const { window, win, capture, load } = site({ url: WELCOME });
  load();
  // Framer writes the same URL, and then the URL without its query, to history.
  window.history.replaceState({}, "", window.location.href);
  window.history.pushState({}, "", window.location.href);
  window.history.replaceState({}, "", "/welcome");
  await settle(window);
  win.SuplexAnalytics.grantConsent();
  await settle(window);
  const [started, ...rest] = events(capture, "website_download_started");
  expect(rest).toEqual([]);
  expect(started).toMatchObject({ surface: "website", page_path: "/welcome", platform: "windows-x64", version: "unknown", attribution_first_gclid: "Cj0K-test_1" });
  expect(JSON.stringify(capture.mock.calls)).not.toMatch(/secret|private|platform=/);
  expect(win.dataLayer).toEqual([{ event: "website_download_started", ...started }]);
  window.close();
});

test("the /welcome page sends website_download_started once when the visitor accepts after load", async () => {
  const { window, win, capture, load } = site({ url: WELCOME, stored: null });
  window.history.replaceState({}, "", window.location.href);
  await settle(window);
  expect(win.posthog).toBeUndefined();
  accept(window);
  load();
  window.history.replaceState({}, "", window.location.href);
  await settle(window);
  expect(events(capture, "website_download_started")).toEqual([expect.objectContaining({ platform: "windows-x64", page_path: "/welcome" })]);
  expect(events(capture, "$pageview")).toHaveLength(1);
  expect(win.dataLayer).toHaveLength(1);
  window.close();
});

test("website_download_started needs /welcome, a known platform, and consent", async () => {
  const pages: Array<[string, { stored?: string | null; gpc?: boolean }]> = [
    ["https://getsuplex.ai/welcome", {}],
    ["https://getsuplex.ai/welcome?platform=amiga", {}],
    ["https://getsuplex.ai/download?platform=windows-x64", {}],
    ["https://getsuplex.ai/?platform=windows-x64", {}],
    [WELCOME, { stored: "denied" }],
    [WELCOME, { stored: null }],
    [WELCOME, { gpc: true }],
  ];
  for (const [url, options] of pages) {
    const name = `${url} ${JSON.stringify(options)}`;
    const { window, win, capture } = site({ url, ...options });
    if (win.posthog) {
      const options = win.posthog._i[0]![1];
      (options.loaded as (client: unknown) => void)({ capture, opt_in_capturing: vi.fn(), opt_out_capturing: vi.fn() });
    }
    window.history.replaceState({}, "", window.location.href);
    await settle(window);
    expect(events(capture, "website_download_started"), name).toEqual([]);
    expect(win.dataLayer, name).toBeUndefined();
    window.close();
  }
  // A visitor who leaves /welcome before accepting gets no website_download_started.
  const { window, capture, load } = site({ url: WELCOME, stored: null });
  window.history.pushState({}, "", "/pricing");
  accept(window);
  load();
  await settle(window);
  expect(events(capture, "website_download_started")).toEqual([]);
  window.close();
});

test("one page view records one $pageview, and a navigation records a new one", async () => {
  const { window, win, capture, load } = site({ url: WELCOME });
  load();
  window.history.replaceState({}, "", window.location.href);
  window.history.replaceState({ framer: 1 }, "", window.location.href);
  win.SuplexAnalytics.grantConsent();
  await settle(window);
  expect(events(capture, "$pageview").map(properties => properties.page_path)).toEqual(["/welcome"]);
  // The same path with another query, or without one, is the same page view.
  window.history.replaceState({}, "", "/welcome");
  window.history.replaceState({}, "", "/welcome?platform=macos-arm64&utm_source=other");
  await settle(window);
  expect(events(capture, "$pageview").map(properties => properties.page_path)).toEqual(["/welcome"]);
  window.history.pushState({}, "", "/pricing");
  window.history.replaceState({}, "", "/pricing?ref=menu");
  await settle(window);
  window.history.pushState({}, "", "/welcome?platform=windows-x64&gclid=Cj0K-test_1&secret=private");
  await settle(window);
  expect(events(capture, "$pageview").map(properties => properties.page_path)).toEqual(["/welcome", "/pricing", "/welcome"]);
  expect(events(capture, "website_download_started")).toHaveLength(1);
  window.close();
});

test("dataLayer is on by default, an explicit false turns it off, and the configured version is used", () => {
  const off = site({ config: { enableDataLayer: false }, links: WELCOME_LINKS });
  off.load();
  click(off.window, "#windows");
  expect(events(off.capture, "website_download_clicked")).toHaveLength(1);
  expect(off.win.dataLayer).toBeUndefined();
  off.window.close();

  const versioned = site({ config: { downloadVersion: "1.13.7" }, links: `${WELCOME_LINKS}<a id='pinned' data-suplex-version='1.12.0' href='/welcome?platform=macos-arm64'>Mac</a><a id='bad' data-suplex-version='1 2' href='/welcome?platform=macos-x64'>Mac</a>` });
  versioned.load();
  for (const selector of ["#windows", "#pinned", "#bad"]) click(versioned.window, selector);
  expect(events(versioned.capture, "website_download_clicked").map(properties => properties.version)).toEqual(["1.13.7", "1.12.0", "1.13.7"]);
  expect(versioned.win.dataLayer).toHaveLength(3);
  versioned.window.close();

  const invalid = site({ config: { downloadVersion: "<script>" }, links: WELCOME_LINKS });
  invalid.load();
  click(invalid.window, "#windows");
  expect(events(invalid.capture, "website_download_clicked")[0]).toMatchObject({ version: "unknown" });
  invalid.window.close();
});

const VERSION_URL = "https://suplex.sh/download/version";

test("the fetched release version reaches website_download_started and later download clicks", async () => {
  const { window, win, capture, load, request } = site({ url: WELCOME, links: WELCOME_LINKS, fetch: answer({ version: "1.13.7" }) });
  load();
  await settle(window);
  expect(events(capture, "website_download_started")).toEqual([expect.objectContaining({ platform: "windows-x64", version: "1.13.7" })]);
  click(window, "#windows");
  click(window, "#download-deb");
  expect(events(capture, "website_download_clicked").map(properties => [properties.platform, properties.version])).toEqual([
    ["windows-x64", "1.13.7"],
    ["linux-desktop-x64", "1.13.7"],
  ]);
  // One request per platform, with only the platform, no credentials, and no referrer.
  const urls = request.mock.calls.map(([url]) => url);
  expect(urls.sort()).toEqual([`${VERSION_URL}?platform=linux-desktop-x64`, `${VERSION_URL}?platform=windows-x64`]);
  for (const [, init] of request.mock.calls) expect(init).toEqual({ credentials: "omit", referrerPolicy: "no-referrer" });
  window.history.replaceState({}, "", "/welcome");
  window.dispatchEvent(new window.Event("load"));
  win.SuplexAnalytics.grantConsent();
  await settle(window);
  expect(request).toHaveBeenCalledTimes(2);
  expect(events(capture, "website_download_started")).toHaveLength(1);
  expect(win.dataLayer!.map(item => (item as { version: string }).version)).toEqual(["1.13.7", "1.13.7", "1.13.7"]);
  window.close();
});

test("a configured version, or a link version, is used without a request", async () => {
  const { window, capture, load, request } = site({ url: WELCOME, links: `${WELCOME_LINKS}<a id='pinned' data-suplex-version='1.12.0' href='/welcome?platform=macos-arm64'>Mac</a>`, config: { downloadVersion: "1.2.0" }, fetch: answer({ version: "9.9.9" }) });
  load();
  window.dispatchEvent(new window.Event("load"));
  await settle(window);
  click(window, "#windows");
  click(window, "#pinned");
  expect(request).not.toHaveBeenCalled();
  expect(events(capture, "website_download_started")).toEqual([expect.objectContaining({ version: "1.2.0" })]);
  expect(events(capture, "website_download_clicked").map(properties => properties.version)).toEqual(["1.2.0", "1.12.0"]);
  window.close();
});

test("no version request is made without consent or with a privacy signal", async () => {
  for (const options of [{ stored: null }, { stored: "denied" }, { gpc: true }, { gpc: true, stored: "granted" }]) {
    const name = JSON.stringify(options);
    const { window, request } = site({ url: WELCOME, links: WELCOME_LINKS, fetch: answer({ version: "1.13.7" }), ...options });
    window.dispatchEvent(new window.Event("load"));
    window.history.replaceState({}, "", "/welcome");
    click(window, "#windows");
    await settle(window);
    expect(request, name).not.toHaveBeenCalled();
    window.close();
  }
});

test("a failed or invalid version request leaves the version unknown and sends website_download_started once", async () => {
  const failures: Array<[string, Fetch | null]> = [
    ["network error", () => Promise.reject(new Error("offline"))],
    ["throws", () => { throw new Error("blocked"); }],
    ["not found", answer({ version: "1.13.7" }, false)],
    ["bad JSON", () => Promise.resolve({ ok: true, json: () => Promise.reject(new SyntaxError("bad")) })],
    ["no body", answer(null)],
    ["unsafe value", answer({ version: "<script>" })],
    ["too long", answer({ version: "1".repeat(65) })],
    ["not a string", answer({ version: 1137 })],
    ["the word unknown", answer({ version: "unknown" })],
    ["no fetch API", null],
  ];
  for (const [name, fetch] of failures) {
    const { window, win, capture, load } = site({ url: WELCOME, links: WELCOME_LINKS, fetch });
    load();
    click(window, "#windows");
    await settle(window);
    window.history.replaceState({}, "", "/welcome");
    await settle(window);
    expect(events(capture, "website_download_clicked"), name).toEqual([expect.objectContaining({ version: "unknown" })]);
    expect(events(capture, "website_download_started"), name).toEqual([expect.objectContaining({ platform: "windows-x64", version: "unknown" })]);
    expect(win.dataLayer, name).toHaveLength(2);
    expect(JSON.stringify(capture.mock.calls), name).not.toContain("script");
    window.close();
  }
});

test("a version request that never answers delays only website_download_started, and only briefly", async () => {
  const { window, win, capture, load, request } = site({ url: WELCOME, links: WELCOME_LINKS, fetch: () => new Promise(() => undefined) });
  load();
  // A click does not wait for the request.
  click(window, "#windows");
  expect(events(capture, "website_download_clicked")).toEqual([expect.objectContaining({ version: "unknown" })]);
  window.history.replaceState({}, "", "/welcome");
  await settle(window);
  expect(events(capture, "website_download_started")).toEqual([]);
  await new Promise(resolve => window.setTimeout(resolve, 1600));
  window.history.replaceState({}, "", "/welcome");
  win.SuplexAnalytics.grantConsent();
  await settle(window);
  expect(events(capture, "website_download_started")).toEqual([expect.objectContaining({ platform: "windows-x64", version: "unknown" })]);
  expect(request.mock.calls.filter(([url]) => url === `${VERSION_URL}?platform=windows-x64`)).toHaveLength(1);
  window.close();
});

// A getsuplex.ai /welcome page after an ad click. The page starts the Windows download.
const AD_WELCOME = `https://getsuplex.ai/welcome?platform=windows-x64&${LANDING.split("?")[1]}`;
const DOWNLOAD_LINKS = [
  "<a id='dl' href='https://suplex.sh/download?platform=macos-arm64'>Mac</a>",
  "<a id='start' href='https://suplex.sh/start'>Start free</a>",
].join("");

type Welcome = Site & { config?: Record<string, unknown>; suplexSh?: boolean };

function welcomePage({ url = AD_WELCOME, stored, gpc, dnt, touch, consentLast, config, suplexSh, gtag }: Welcome = {}) {
  const window = new HappyWindow({ url, settings: { disableIframePageLoading: true } });
  if (gtag) (window as unknown as { google_tag_data: unknown }).google_tag_data = gtag;
  window.document.write(`<!doctype html><title>Suplex</title><script></script>${DOWNLOAD_LINKS}`);
  // Framer replaces document.addEventListener and drops what it receives.
  window.document.addEventListener = () => undefined;
  if (stored) window.localStorage.setItem("suplex.analytics.consent.v1", stored);
  if (touch) window.localStorage.setItem("suplex.analytics.attribution.v1", JSON.stringify(touch));
  if (gpc) Object.defineProperty(window.navigator, "globalPrivacyControl", { configurable: true, value: true });
  if (dnt) Object.defineProperty(window.navigator, "doNotTrack", { configurable: true, value: "1" });
  if (config) (window as unknown as { SUPLEX_POSTHOG_CONFIG: unknown }).SUPLEX_POSTHOG_CONFIG = config;
  (window as unknown as { fetch: unknown }).fetch = vi.fn(() => new Promise(() => undefined));
  if (!consentLast) window.eval(consentSource);
  if (suplexSh) window.eval(configSource);
  window.eval(source);
  if (consentLast) window.eval(consentSource);
  return window;
}

function downloadFrames(window: HappyWindow) {
  return Array.from(window.document.querySelectorAll("iframe")).map(frame => new URL(frame.getAttribute("src")!));
}

function expectCarried(url: URL, params: Record<string, string>, name: string) {
  for (const [key, value] of Object.entries(params)) expect(url.searchParams.getAll(key), `${name} ${key}`).toEqual([value]);
  expect(url.searchParams.getAll("consent"), `${name} consent`).toEqual(["granted"]);
  expect(url.searchParams.getAll("visitor"), `${name} visitor`).toEqual(["0190a1b2-c3d4-7e5f"]);
}

const AD_PARAMS = { ...CAMPAIGN, _gl: "1*abc*_ga*MTIz" };

test("a consented ad landing on /welcome starts one decorated download and decorates download links without a click", async () => {
  for (const [name, site] of [
    ["stored choice", { stored: "granted" }],
    ["choice from suplex.sh", { url: `${AD_WELCOME}&consent=granted` }],
    ["consent.js last", { stored: "granted", consentLast: true }],
  ] as Array<[string, Welcome]>) {
    const window = welcomePage(site);
    // The download waits briefly for the PostHog client, so it can carry `visitor`.
    expect(downloadFrames(window), name).toEqual([]);
    loadClient(window);
    const [frame, ...rest] = downloadFrames(window);
    expect(rest, name).toEqual([]);
    expect(`${frame!.origin}${frame!.pathname}`).toBe("https://suplex.sh/download");
    expect(frame!.searchParams.get("platform")).toBe("windows-x64");
    expectCarried(frame!, AD_PARAMS, `${name} iframe`);
    const iframe = window.document.querySelector("iframe")!;
    expect(iframe.getAttribute("aria-hidden")).toBe("true");
    expect((iframe as unknown as { style: { display: string } }).style.display).toBe("none");
    for (const selector of ["#dl", "#start"]) expectCarried(href(window, selector), AD_PARAMS, `${name} ${selector}`);
    expect(href(window, "#dl").searchParams.get("platform")).toBe("macos-arm64");
    const stored = JSON.parse(window.localStorage.getItem("suplex.analytics.attribution.v1")!);
    expect(stored.first.gclid, name).toBe("Cj0K-test_1");
    window.close();
  }
});

test("a consented download starts without `visitor` when the PostHog client does not load in time", async () => {
  const window = welcomePage({ stored: "granted" });
  await new Promise(resolve => window.setTimeout(resolve, 1600));
  const frames = downloadFrames(window);
  expect(frames).toHaveLength(1);
  expect(frames[0]!.searchParams.get("gclid")).toBe("Cj0K-test_1");
  expect(frames[0]!.searchParams.get("consent")).toBe("granted");
  expect(frames[0]!.searchParams.has("visitor")).toBe(false);
  // A client that loads later starts no second download.
  loadClient(window);
  expect(downloadFrames(window)).toHaveLength(1);
  window.close();
});

test("a returning consented visitor's /welcome download and links carry the stored touch", () => {
  const window = welcomePage({ url: "https://getsuplex.ai/welcome?platform=macos-arm64", stored: "granted", touch: RETURNING_TOUCH });
  loadClient(window);
  const frames = downloadFrames(window);
  expect(frames).toHaveLength(1);
  expect(frames[0]!.searchParams.get("platform")).toBe("macos-arm64");
  expectCarried(frames[0]!, RETURNING_PARAMS, "iframe");
  expect(frames[0]!.searchParams.has("_gl")).toBe(false);
  for (const selector of ["#dl", "#start"]) expectCarried(href(window, selector), RETURNING_PARAMS, selector);
  expect(JSON.parse(window.localStorage.getItem("suplex.analytics.attribution.v1")!)).toEqual(RETURNING_TOUCH);
  window.close();
});

test("a new ad click on a return visit is the carried touch, and the first touch stays", () => {
  const window = welcomePage({ url: "https://getsuplex.ai/welcome?platform=windows-x64&msclkid=ms-new_2&utm_source=bing&utm_medium=cpc", stored: "granted", touch: RETURNING_TOUCH });
  loadClient(window);
  const newTouch = { msclkid: "ms-new_2", utm_source: "bing", utm_medium: "cpc" };
  for (const url of [downloadFrames(window)[0]!, href(window, "#dl"), href(window, "#start")]) {
    expectCarried(url, newTouch, url.pathname);
    for (const key of ["gclid", "utm_campaign", "utm_term", "utm_content"]) expect(url.searchParams.has(key), `${url.pathname} ${key}`).toBe(false);
  }
  const stored = JSON.parse(window.localStorage.getItem("suplex.analytics.attribution.v1")!);
  expect(stored.first).toEqual(RETURNING_TOUCH.first);
  expect(stored.last).toEqual({ source: "bing", medium: "cpc", msclkid: "ms-new_2" });
  window.close();
});

test("without granted consent, or with a privacy signal, the download starts at once and carries no campaign", async () => {
  const cases: Array<[string, Welcome, string | null]> = [
    ["no choice", {}, null],
    ["stored denial", { stored: "denied" }, "denied"],
    ["denial from suplex.sh", { url: `${AD_WELCOME}&consent=denied` }, "denied"],
    ["GPC", { gpc: true }, "denied"],
    ["GPC with a stored grant", { gpc: true, stored: "granted" }, "denied"],
    ["DNT with a stored grant", { dnt: true, stored: "granted", touch: RETURNING_TOUCH }, "denied"],
  ];
  for (const [name, site, consent] of cases) {
    const window = welcomePage(site);
    const frames = downloadFrames(window);
    expect(frames, name).toHaveLength(1);
    expect(frames[0]!.searchParams.get("platform"), name).toBe("windows-x64");
    expect(frames[0]!.searchParams.get("consent"), name).toBe(consent);
    for (const url of [frames[0]!, href(window, "#dl"), href(window, "#start")]) {
      for (const key of CARRIED) expect(url.searchParams.has(key), `${name} ${url.pathname} ${key}`).toBe(false);
    }
    window.close();
  }
  // A grant after the download started starts no second one, and changes nothing that started.
  const window = welcomePage();
  const before = downloadFrames(window).map(String);
  accept(window);
  loadClient(window);
  window.history.replaceState({}, "", window.location.href);
  await settle(window);
  expect(downloadFrames(window).map(String)).toEqual(before);
  // The links now carry the campaign.
  expect(href(window, "#dl").searchParams.get("gclid")).toBe("Cj0K-test_1");
  window.close();
});

test("one download per page load, only on /welcome with a known platform", async () => {
  // A navigation to /welcome without a reload starts it, once.
  const window = welcomePage({ url: "https://getsuplex.ai/", stored: "granted" });
  loadClient(window);
  expect(downloadFrames(window)).toEqual([]);
  window.history.pushState({}, "", "/welcome?platform=linux-desktop-x64");
  const [frame, ...rest] = downloadFrames(window);
  expect(rest).toEqual([]);
  expect(frame!.searchParams.get("platform")).toBe("linux-desktop-x64");
  expect(frame!.searchParams.get("visitor")).toBe("0190a1b2-c3d4-7e5f");
  window.history.replaceState({}, "", "/welcome");
  window.history.pushState({}, "", "/pricing");
  window.history.pushState({}, "", "/welcome?platform=macos-arm64");
  window.dispatchEvent(new window.PopStateEvent("popstate"));
  (window as unknown as AnalyticsWindow).SuplexAnalytics.denyConsent();
  (window as unknown as AnalyticsWindow).SuplexAnalytics.grantConsent();
  await settle(window);
  expect(downloadFrames(window)).toHaveLength(1);
  window.close();

  // A choice withdrawn while the download waits starts it at once, without the campaign.
  const waiting = welcomePage({ stored: "granted" });
  (waiting as unknown as AnalyticsWindow).SuplexAnalytics.denyConsent();
  const withdrawn = downloadFrames(waiting);
  expect(withdrawn).toHaveLength(1);
  for (const key of CARRIED) expect(withdrawn[0]!.searchParams.has(key), key).toBe(false);
  await new Promise(resolve => waiting.setTimeout(resolve, 1600));
  expect(downloadFrames(waiting)).toHaveLength(1);
  waiting.close();

  for (const url of [
    "https://getsuplex.ai/welcome",
    "https://getsuplex.ai/welcome?platform=amiga",
    "https://getsuplex.ai/welcome?platform=bootstrap-linux-x64",
    "https://getsuplex.ai/download?platform=windows-x64",
    "https://getsuplex.ai/?platform=windows-x64",
  ]) {
    for (const stored of ["granted", undefined]) {
      const page = welcomePage(stored ? { url, stored } : { url });
      if (stored) loadClient(page);
      await new Promise(resolve => page.setTimeout(resolve, 0));
      expect(downloadFrames(page), `${url} ${stored}`).toEqual([]);
      page.close();
    }
  }
});

test("the suplex.sh analytics configuration starts no download and changes no link", async () => {
  const window = welcomePage({ url: "https://suplex.sh/welcome?platform=windows-x64&gclid=Cj0K-test_1&utm_source=google", stored: "granted", suplexSh: true });
  loadClient(window);
  window.history.pushState({}, "", "/welcome?platform=macos-arm64");
  addLink(window, "late");
  await new Promise(resolve => window.setTimeout(resolve, 1600));
  expect(downloadFrames(window)).toEqual([]);
  for (const selector of ["#dl", "#late"]) expect(href(window, selector).searchParams.has("gclid"), selector).toBe(false);
  window.close();
});

test("links that Framer renders or rewrites after a navigation are decorated without a click", async () => {
  const window = welcomePage({ url: LANDING, stored: "granted" });
  loadClient(window);
  // Framer moves to /welcome and renders its download links later.
  window.history.pushState({}, "", "/welcome");
  const section = window.document.createElement("section");
  section.innerHTML = "<a id='late-dl' href='https://suplex.sh/download?platform=windows-x64'>Windows</a><a id='late-other' href='https://example.com/download'>Other</a>";
  window.document.body.appendChild(section);
  addLink(window, "late");
  await settle(window);
  for (const selector of ["#late-dl", "#late"]) expectCarried(href(window, selector), AD_PARAMS, selector);
  expect(href(window, "#late-other").toString()).toBe("https://example.com/download");
  // Framer writes the plain href again.
  window.document.querySelector("#late-dl")!.setAttribute("href", "https://suplex.sh/download?platform=windows-arm64");
  await settle(window);
  expectCarried(href(window, "#late-dl"), AD_PARAMS, "rewritten");
  expect(href(window, "#late-dl").searchParams.get("platform")).toBe("windows-arm64");

  // A withdrawn choice removes what this file added, also from links rendered later.
  (window.document.querySelector("#suplex-analytics-settings") as unknown as { click(): void }).click();
  await settle(window);
  addLink(window, "after");
  await settle(window);
  for (const selector of ["#late-dl", "#late", "#after", "#dl"]) {
    for (const key of CARRIED) expect(href(window, selector).searchParams.has(key), `${selector} ${key}`).toBe(false);
  }
  expect(href(window, "#late-dl").searchParams.get("platform")).toBe("windows-arm64");
  window.close();
});

// Framer can run body-end Custom Code again without a reload, and a page can hold the snippet
// twice. The page view state, the history wrapper, the listeners, the SDK, and the download
// exist once per page load, however often the window evaluates the script.
type Repeat = { url?: string; stored?: string | null; consentLast?: boolean; suplexSh?: boolean; links?: string };

function repeatedPage({ url = "https://getsuplex.ai/", stored = "granted", consentLast = false, suplexSh = false, links = LINKS }: Repeat = {}) {
  const window = new HappyWindow({ url, settings: { disableIframePageLoading: true } });
  window.document.write(`<!doctype html><title>Suplex</title><script></script>${links}`);
  // Framer replaces document.addEventListener and drops what it receives.
  window.document.addEventListener = () => undefined;
  if (stored) window.localStorage.setItem("suplex.analytics.consent.v1", stored);
  (window as unknown as { fetch: unknown }).fetch = vi.fn(() => Promise.reject(new Error("offline")));
  // suplex.sh serves both files as one /analytics.js, so its repeat evaluates both again.
  const evaluate = () => window.eval(suplexSh ? configSource + source : source);
  if (!consentLast) window.eval(consentSource);
  evaluate();
  if (consentLast) window.eval(consentSource);
  // The live client: posthog-js replaces the snippet's stub on window.posthog when it loads.
  const client = { __SV: 1, init: vi.fn(), capture: vi.fn() as Capture, get_distinct_id: () => "0190a1b2-c3d4-7e5f", opt_in_capturing: vi.fn(), opt_out_capturing: vi.fn() };
  const load = () => {
    const stub = (window as unknown as AnalyticsWindow).posthog;
    expect(stub._i).toHaveLength(1);
    (window as unknown as { posthog: unknown }).posthog = client;
    (stub._i[0]![1].loaded as (loaded: unknown) => void)(client);
  };
  return { window, win: window as unknown as AnalyticsWindow, client, evaluate, load };
}

function pageviews(capture: Capture) {
  return events(capture, "$pageview").map(properties => properties.page_path);
}

// Framer's history calls for the path it already shows.
async function samePathHistory(window: HappyWindow, path: string) {
  window.history.replaceState({}, "", path);
  window.history.pushState({}, "", path);
  window.history.replaceState({ framer: 1 }, "", `${path}?ref=menu`);
  window.history.replaceState({}, "", `${path}#get`);
  window.dispatchEvent(new window.PopStateEvent("popstate", { state: null }));
  await settle(window);
  await settle(window);
}

const REPEATS: Array<[string, Repeat]> = [
  ["consent.js first", {}],
  ["consent.js last", { consentLast: true }],
  ["suplex.sh /analytics.js", { suplexSh: true }],
];

for (const [name, options] of REPEATS) {
  test(`evaluating the script again records one $pageview for the home page (${name})`, async () => {
    for (const when of ["after the client loads", "before the client loads"]) {
      const label = `${name} ${when}`;
      const { window, win, client, evaluate, load } = repeatedPage(options);
      if (when === "after the client loads") { load(); evaluate(); evaluate(); }
      else { evaluate(); evaluate(); load(); }
      await samePathHistory(window, "/");
      expect(pageviews(client.capture), label).toEqual(["/"]);
      expect(events(client.capture, "$pageview")[0], label).toMatchObject({ surface: options.suplexSh ? "suplex.sh" : "website" });
      // A later evaluation neither starts the SDK again nor installs a second hook.
      expect(client.init, label).not.toHaveBeenCalled();
      expect(Array.from(window.document.scripts).map(script => script.src).filter(Boolean), label).toEqual(["https://meta.suplex.sh/static/array.js"]);
      // A navigation, and a return to an earlier path, each record one new $pageview.
      window.history.pushState({}, "", "/pricing");
      await samePathHistory(window, "/pricing");
      window.history.pushState({}, "", "/");
      await samePathHistory(window, "/");
      expect(pageviews(client.capture), label).toEqual(["/", "/pricing", "/"]);
      expect(win.SuplexAnalytics, label).toBeTruthy();
      window.close();
    }
  });

  test(`a visitor who accepts after the script ran again records one $pageview (${name})`, async () => {
    const { window, client, evaluate, load } = repeatedPage({ ...options, stored: null });
    evaluate();
    evaluate();
    await samePathHistory(window, "/");
    expect((window as unknown as AnalyticsWindow).posthog).toBeUndefined();
    accept(window);
    load();
    await samePathHistory(window, "/");
    expect(pageviews(client.capture)).toEqual(["/"]);
    expect(client.init).not.toHaveBeenCalled();
    window.close();
  });
}

test("after the script ran again, one action records one event and the consent controls still work", async () => {
  const { window, win, client, evaluate, load } = repeatedPage({ url: WELCOME, links: WELCOME_LINKS });
  evaluate();
  load();
  evaluate();
  await samePathHistory(window, "/welcome");
  expect(pageviews(client.capture)).toEqual(["/welcome"]);
  expect(events(client.capture, "website_download_started")).toEqual([expect.objectContaining({ platform: "windows-x64" })]);
  expect(downloadFrames(window)).toHaveLength(1);
  click(window, "#windows");
  expect(events(client.capture, "website_download_clicked")).toHaveLength(1);
  expect(win.dataLayer).toHaveLength(2);

  // A withdrawn choice resets the page view, so a later grant records the open page once.
  win.SuplexAnalytics.denyConsent();
  expect(window.localStorage.getItem("suplex.analytics.consent.v1")).toBe("denied");
  expect(client.opt_out_capturing).toHaveBeenCalledTimes(1);
  win.SuplexAnalytics.grantConsent();
  await samePathHistory(window, "/welcome");
  expect(pageviews(client.capture)).toEqual(["/welcome", "/welcome"]);
  expect(events(client.capture, "website_download_started")).toHaveLength(1);
  expect(downloadFrames(window)).toHaveLength(1);
  win.SuplexAnalytics.clearConsent();
  expect(window.localStorage.getItem("suplex.analytics.consent.v1")).toBeNull();
  window.close();
});

// The Google tag's Conversion Linker. decorate() returns the URL it receives with a `_gl`.
const MINTED = "1*mint*_ga*NDU2";
function googleTag(decorate: (url: string) => unknown = url => `${url}?_gl=${MINTED}`) {
  const spy = vi.fn(decorate);
  return { data: { gl: { decorate: spy } }, decorate: spy };
}
// An ad landing without a `_gl`, with a page query that the Google tag must not receive.
const NO_GL = "https://getsuplex.ai/?gclid=abc&secret=page-query";

test("a consented visit without a URL _gl carries a minted _gl and mints it once", async () => {
  const tag = googleTag();
  const window = landing({ url: NO_GL, stored: "granted", gtag: tag.data });
  expect(href(window, "#start").searchParams.get("_gl")).toBe(MINTED);
  expect(href(window, "#start").searchParams.get("gclid")).toBe("abc");
  expect(href(window, "#form").searchParams.get("_gl")).toBe(MINTED);
  // A link's own `_gl` is kept.
  expect(href(window, "#own").searchParams.getAll("_gl")).toEqual(["own"]);
  // The Google tag receives no page query.
  expect(tag.decorate.mock.calls).toEqual([["https://suplex.sh/"]]);

  addLink(window, "late");
  await settle(window);
  expect(href(window, "#late").searchParams.get("_gl")).toBe(MINTED);
  expect(open(window, "#late").searchParams.get("_gl")).toBe(MINTED);
  (window as unknown as AnalyticsWindow).SuplexAnalytics.grantConsent();
  expect(tag.decorate).toHaveBeenCalledTimes(1);

  // A `_gl` that the URL gets later wins over the minted value.
  window.history.replaceState({}, "", "/pricing?_gl=1*late");
  addLink(window, "later");
  await settle(window);
  expect(href(window, "#later").searchParams.get("_gl")).toBe("1*late");
  expect(tag.decorate).toHaveBeenCalledTimes(1);
  window.close();
});

test("an accepted choice mints a _gl, and a withdrawn choice removes it", () => {
  const tag = googleTag();
  const window = landing({ url: NO_GL, gtag: tag.data });
  expect(href(window, "#start").searchParams.has("_gl")).toBe(false);
  expect(tag.decorate).not.toHaveBeenCalled();
  accept(window);
  expect(href(window, "#start").searchParams.get("_gl")).toBe(MINTED);
  expect(tag.decorate).toHaveBeenCalledTimes(1);

  const win = window as unknown as AnalyticsWindow;
  win.SuplexAnalytics.denyConsent();
  expect(href(window, "#start").searchParams.has("_gl")).toBe(false);
  win.SuplexAnalytics.clearConsent();
  expect(href(window, "#start").searchParams.has("_gl")).toBe(false);
  expect(tag.decorate).toHaveBeenCalledTimes(1);
  window.close();
});

test("no _gl is minted without consent or with a privacy signal", async () => {
  for (const [name, site] of [
    ["no choice", {}],
    ["denied", { stored: "denied" }],
    ["Global Privacy Control", { stored: "granted", gpc: true }],
    ["Do Not Track", { stored: "granted", dnt: true }],
  ] as Array<[string, Site]>) {
    const tag = googleTag();
    const window = landing({ ...site, url: NO_GL, gtag: tag.data });
    addLink(window, "late");
    await settle(window);
    expect(open(window, "#late").searchParams.has("_gl"), name).toBe(false);
    expect(href(window, "#start").searchParams.has("_gl"), name).toBe(false);
    expect(tag.decorate, name).not.toHaveBeenCalled();
    window.close();
  }
});

test("a URL or landing _gl wins, and the Google tag is not asked", async () => {
  const tag = googleTag();
  // landing() leaves the ad landing for /pricing, so only the landing URL has the `_gl`.
  const window = landing({ stored: "granted", gtag: tag.data });
  expect(href(window, "#start").searchParams.get("_gl")).toBe("1*abc*_ga*MTIz");
  addLink(window, "late");
  await settle(window);
  expect(href(window, "#late").searchParams.get("_gl")).toBe("1*abc*_ga*MTIz");
  expect(tag.decorate).not.toHaveBeenCalled();
  window.close();

  const current = googleTag();
  const welcome = welcomePage({ stored: "granted", gtag: current.data });
  loadClient(welcome);
  expect(downloadFrames(welcome)[0]!.searchParams.get("_gl")).toBe("1*abc*_ga*MTIz");
  expect(href(welcome, "#start").searchParams.get("_gl")).toBe("1*abc*_ga*MTIz");
  expect(current.decorate).not.toHaveBeenCalled();
  welcome.close();
});

test("a consented /welcome download and its links carry the minted _gl", () => {
  const tag = googleTag();
  const window = welcomePage({ url: "https://getsuplex.ai/welcome?platform=windows-x64&gclid=abc", stored: "granted", gtag: tag.data });
  loadClient(window);
  const frames = downloadFrames(window);
  expect(frames).toHaveLength(1);
  expect(frames[0]!.searchParams.get("_gl")).toBe(MINTED);
  expect(frames[0]!.searchParams.get("gclid")).toBe("abc");
  for (const selector of ["#dl", "#start"]) expect(href(window, selector).searchParams.get("_gl"), selector).toBe(MINTED);
  expect(tag.decorate.mock.calls).toEqual([["https://suplex.sh/"]]);
  window.close();
});

test("the Google tag's element result and fragment _gl are read", () => {
  for (const decorate of [
    (url: string) => ({ href: `${url}?_gl=${MINTED}` }),
    (url: string) => `${url}#_gl=${MINTED}`,
  ]) {
    const window = landing({ url: NO_GL, stored: "granted", gtag: googleTag(decorate).data });
    expect(href(window, "#start").searchParams.get("_gl")).toBe(MINTED);
    window.close();
  }
});

test("a missing, failing, or unusable Google tag adds no _gl and throws nothing, and a later decoration tries again", async () => {
  for (const [name, gtag] of [
    ["no google_tag_data", undefined],
    ["no gl", {}],
    ["no decorate", { gl: {} }],
    ["throws", googleTag(() => { throw new Error("tag"); }).data],
    ["returns nothing", googleTag(() => undefined).data],
    ["returns no _gl", googleTag(url => url).data],
    ["returns an object without href", googleTag(() => ({})).data],
    ["returns a bad URL", googleTag(() => "http://[bad").data],
    ["returns a _gl over 512 characters", googleTag(url => `${url}?_gl=${"a".repeat(513)}`).data],
  ] as Array<[string, unknown]>) {
    const window = landing({ url: NO_GL, stored: "granted", gtag });
    addLink(window, "late");
    await settle(window);
    expect(href(window, "#start").searchParams.get("gclid"), name).toBe("abc");
    expect(href(window, "#start").searchParams.has("_gl"), name).toBe(false);
    expect(open(window, "#late").searchParams.has("_gl"), name).toBe(false);
    window.close();
  }

  let calls = 0;
  const tag = googleTag(url => {
    calls += 1;
    if (calls === 1) throw new Error("tag not ready");
    return `${url}?_gl=${MINTED}`;
  });
  const window = landing({ url: NO_GL, stored: "granted", gtag: tag.data });
  expect(href(window, "#start").searchParams.has("_gl")).toBe(false);
  addLink(window, "late");
  await settle(window);
  expect(href(window, "#late").searchParams.get("_gl")).toBe(MINTED);
  expect(tag.decorate).toHaveBeenCalledTimes(2);
  window.close();
});

test("the suplex.sh configuration never asks the Google tag for a _gl", () => {
  const tag = googleTag();
  const window = welcomePage({ url: "https://getsuplex.ai/welcome?platform=windows-x64", stored: "granted", suplexSh: true, gtag: tag.data });
  loadClient(window);
  (window as unknown as AnalyticsWindow).SuplexAnalytics.grantConsent();
  expect(href(window, "#start").searchParams.has("_gl")).toBe(false);
  expect(tag.decorate).not.toHaveBeenCalled();
  window.close();
});

// The second source: google_tag_data.glBridge.decorate(values, url), as in the Google tag's
// linker code: it returns the URL with a `_gl` made from `values`. The values come from the
// callbacks of the tag's linker decorators (google_tag_data.gl.decorators).
const BRIDGED = "1*brg*_ga*R0ExLjEuMTIz";
type Decorator = { callback: () => unknown; domains: unknown[]; fragment: boolean; forms: boolean };
function decorator(callback: () => unknown = () => ({ _ga: "GA1.1.123" })): Decorator & { callback: ReturnType<typeof vi.fn> } {
  return { callback: vi.fn(callback), domains: ["suplex.sh"], fragment: false, forms: false };
}
function bridgedUrl(values: unknown, url: string) {
  const pairs = Object.entries(values as Record<string, string | number>).map(([key, value]) => `${key}*${btoa(String(value))}`);
  return `${url}?_gl=1*brg*${pairs.join("*")}`;
}
function glBridge({
  decorate = bridgedUrl,
  decorators = [decorator()],
  gl = {},
}: { decorate?: (values: unknown, url: string) => unknown; decorators?: Decorator[]; gl?: Record<string, unknown> } = {}) {
  const spy = vi.fn(decorate);
  return { data: { gl: { ...gl, decorators }, glBridge: { decorate: spy } }, decorate: spy, decorators };
}

test("glBridge mints the _gl when gl.decorate is missing, once, with only https://suplex.sh/ and the tag's values", async () => {
  const tag = glBridge();
  const window = landing({ url: NO_GL, stored: "granted", gtag: tag.data });
  expect(href(window, "#start").searchParams.get("_gl")).toBe(BRIDGED);
  expect(href(window, "#own").searchParams.getAll("_gl")).toEqual(["own"]);
  expect(tag.decorate.mock.calls).toEqual([[{ _ga: "GA1.1.123" }, "https://suplex.sh/"]]);
  addLink(window, "late");
  await settle(window);
  expect(open(window, "#late").searchParams.get("_gl")).toBe(BRIDGED);
  (window as unknown as AnalyticsWindow).SuplexAnalytics.grantConsent();
  expect(tag.decorate).toHaveBeenCalledTimes(1);
  expect(tag.decorators[0]!.callback).toHaveBeenCalledTimes(1);
  expect(JSON.stringify(tag.decorate.mock.calls)).not.toMatch(/page-query|gclid|getsuplex/);
  window.close();

  const welcomeTag = glBridge();
  const welcome = welcomePage({ url: "https://getsuplex.ai/welcome?platform=windows-x64&gclid=abc", stored: "granted", gtag: welcomeTag.data });
  loadClient(welcome);
  expect(downloadFrames(welcome)[0]!.searchParams.get("_gl")).toBe(BRIDGED);
  expect(href(welcome, "#dl").searchParams.get("_gl")).toBe(BRIDGED);
  expect(welcomeTag.decorate.mock.calls).toEqual([[{ _ga: "GA1.1.123" }, "https://suplex.sh/"]]);
  welcome.close();
});

test("gl.decorate wins over glBridge, and glBridge is asked when gl.decorate gives no usable _gl", () => {
  const first = googleTag();
  const both = glBridge({ gl: { decorate: first.decorate } });
  const window = landing({ url: NO_GL, stored: "granted", gtag: both.data });
  expect(href(window, "#start").searchParams.get("_gl")).toBe(MINTED);
  expect(both.decorate).not.toHaveBeenCalled();
  expect(both.decorators[0]!.callback).not.toHaveBeenCalled();
  window.close();

  for (const decorate of [
    () => { throw new Error("tag"); },
    () => undefined,
    (url: string) => `${url}?_gl=1*empty*`,
  ]) {
    const fallback = glBridge({ gl: { decorate } });
    const page = landing({ url: NO_GL, stored: "granted", gtag: fallback.data });
    expect(href(page, "#start").searchParams.get("_gl")).toBe(BRIDGED);
    expect(fallback.decorate).toHaveBeenCalledTimes(1);
    page.close();
  }
});

test("glBridge gets the values of every decorator, and a throwing callback does not stop the others", () => {
  const tag = glBridge({ decorators: [
    decorator(() => { throw new Error("cookie"); }),
    decorator(() => ({ _ga: "GA1.1.123", empty: "", object: { nested: "x" }, missing: null, nan: Number.NaN })),
    decorator(() => "not an object"),
    decorator(() => ({ _gcl_aw: "GCL.1.abc", count: 2 })),
  ] });
  const window = landing({ url: NO_GL, stored: "granted", gtag: tag.data });
  expect(tag.decorate.mock.calls).toEqual([[{ _ga: "GA1.1.123", _gcl_aw: "GCL.1.abc", count: 2 }, "https://suplex.sh/"]]);
  expect(href(window, "#start").searchParams.get("_gl")).toMatch(/^1\*brg\*_ga\*/);
  for (const item of tag.decorators) expect(item.callback).toHaveBeenCalledTimes(1);
  window.close();
});

test("a missing, failing, or unusable glBridge adds no _gl and throws nothing, and a later decoration tries again", async () => {
  for (const [name, gtag] of [
    ["no glBridge", { gl: { decorators: [decorator()] } }],
    ["no decorate", { gl: { decorators: [decorator()] }, glBridge: {} }],
    ["throws", glBridge({ decorate: () => { throw new Error("bridge"); } }).data],
    ["returns nothing", glBridge({ decorate: () => undefined }).data],
    ["returns no _gl", glBridge({ decorate: (_values, url) => url }).data],
    ["returns a _gl without a payload", glBridge({ decorate: (_values, url) => `${url}?_gl=1*abc*` }).data],
    ["returns a _gl over 512 characters", glBridge({ decorate: (_values, url) => `${url}?_gl=1*a*_ga*${"a".repeat(512)}` }).data],
    ["no decorators", glBridge({ decorators: [] }).data],
    ["decorators missing", { gl: {}, glBridge: { decorate: bridgedUrl } }],
    ["an empty value map", glBridge({ decorators: [decorator(() => ({})), decorator(() => ({ _ga: "" }))] }).data],
    ["a decorator callback throws", glBridge({ decorators: [decorator(() => { throw new Error("cookie"); })] }).data],
  ] as Array<[string, unknown]>) {
    const window = landing({ url: NO_GL, stored: "granted", gtag });
    addLink(window, "late");
    await settle(window);
    expect(href(window, "#start").searchParams.get("gclid"), name).toBe("abc");
    expect(href(window, "#start").searchParams.has("_gl"), name).toBe(false);
    expect(open(window, "#late").searchParams.has("_gl"), name).toBe(false);
    window.close();
  }

  // An empty value map does not ask glBridge.
  const empty = glBridge({ decorators: [decorator(() => ({}))] });
  const quiet = landing({ url: NO_GL, stored: "granted", gtag: empty.data });
  expect(empty.decorate).not.toHaveBeenCalled();
  quiet.close();

  let calls = 0;
  const tag = glBridge({ decorate: (values, url) => {
    calls += 1;
    if (calls === 1) throw new Error("bridge not ready");
    return bridgedUrl(values, url);
  } });
  const window = landing({ url: NO_GL, stored: "granted", gtag: tag.data });
  expect(href(window, "#start").searchParams.has("_gl")).toBe(false);
  addLink(window, "late");
  await settle(window);
  expect(href(window, "#late").searchParams.get("_gl")).toBe(BRIDGED);
  expect(tag.decorate).toHaveBeenCalledTimes(2);
  window.close();
});

test("glBridge and the decorator callbacks are never called without consent, with a privacy signal, with a URL _gl, or on suplex.sh", async () => {
  for (const [name, site] of [
    ["no choice", { url: NO_GL }],
    ["denied", { url: NO_GL, stored: "denied" }],
    ["Global Privacy Control", { url: NO_GL, stored: "granted", gpc: true }],
    ["Do Not Track", { url: NO_GL, stored: "granted", dnt: true }],
    ["landing _gl", { stored: "granted" }],
  ] as Array<[string, Site]>) {
    const tag = glBridge();
    const window = landing({ ...site, gtag: tag.data });
    addLink(window, "late");
    await settle(window);
    open(window, "#late");
    expect(href(window, "#start").searchParams.get("_gl"), name).not.toBe(BRIDGED);
    expect(tag.decorate, name).not.toHaveBeenCalled();
    expect(tag.decorators[0]!.callback, name).not.toHaveBeenCalled();
    window.close();
  }

  // A `_gl` that the current URL gets is used, and the Google tag is not asked.
  const current = glBridge();
  const page = landing({ url: NO_GL, gtag: current.data });
  page.history.replaceState({}, "", "/pricing?_gl=1*now");
  accept(page);
  expect(href(page, "#start").searchParams.get("_gl")).toBe("1*now");
  expect(current.decorate).not.toHaveBeenCalled();
  expect(current.decorators[0]!.callback).not.toHaveBeenCalled();
  page.close();

  const tag = glBridge();
  const window = welcomePage({ url: "https://getsuplex.ai/welcome?platform=windows-x64", stored: "granted", suplexSh: true, gtag: tag.data });
  loadClient(window);
  (window as unknown as AnalyticsWindow).SuplexAnalytics.grantConsent();
  expect(href(window, "#start").searchParams.has("_gl")).toBe(false);
  expect(tag.decorate).not.toHaveBeenCalled();
  expect(tag.decorators[0]!.callback).not.toHaveBeenCalled();
  window.close();
});
