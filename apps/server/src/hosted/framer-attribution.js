/*
 * Suplex website analytics for Framer Custom Code (end of the body), with a script tag that
 * loads https://suplex.sh/consent.js before or after it (docs/posthog.md).
 * The project token is a public, write-only PostHog key. No personal API key belongs here.
 *
 * With granted consent and no privacy signal, links and forms to https://suplex.sh carry the
 * stored campaign touch (click IDs and UTM values), the Conversion Linker `_gl` (from the URL,
 * else from the Google tag), the PostHog `visitor`, and `consent=granted` on load, when Framer
 * renders or changes them, and when they are opened, so the signup on suplex.sh keeps them.
 *
 * A /welcome page with a known `platform` starts the download once per page load in a hidden
 * iframe to https://suplex.sh/download, which carries the same parameters with that consent.
 *
 * The script runs once per page load. When the window runs it again, such as when Framer runs
 * Custom Code again without a reload, the later run does nothing (docs/posthog.md).
 *
 * suplex.sh serves this file at /analytics.js for its own pages, with a configuration that
 * records only `$pageview` with `surface: "suplex.sh"`, starts PostHog with the consented
 * `visitor` of the URL as its identity, and changes no link (docs/posthog.md).
 */
(function suplexWebsiteAnalytics(window, document) {
  "use strict";

  // One page load runs this file once. Framer can run Custom Code again without a reload, and
  // a page can hold the snippet twice. A second run would start its own page view state, wrap
  // history again, and record the open page again, so it does nothing.
  if (window.SuplexAnalytics) return;

  var defaults = {
    apiKey: "phc_uPRTBcCQ33JsQF3wskzdPALBpeuDnkGPK39YeyRX7YCJ",
    apiHost: "https://meta.suplex.sh",
    uiHost: "https://us.posthog.com",
    defaults: "2026-05-30",
    consentStorageKey: "suplex.analytics.consent.v1",
    attributionStorageKey: "suplex.analytics.attribution.v1",
    // The release version for download events. Without one, the script reads it from
    // versionUrl after consent (docs/posthog.md).
    downloadVersion: "",
    versionUrl: "https://suplex.sh/download/version",
    enableDataLayer: true,
    // "website" on getsuplex.ai; "suplex.sh" on the pages that suplex.sh serves.
    surface: "website",
    // Start PostHog with a valid `visitor` URL parameter as its distinct ID.
    bootstrapVisitor: false,
    // Add the campaign, `_gl`, and `visitor` to links to suplex.sh.
    decorateLinks: true,
    // Record CTA and download clicks, and website_download_started.
    captureClicks: true,
    // Start the download of a /welcome?platform=<platform> page in a hidden iframe.
    startDownload: true,
    // The SDK persistence. suplex.sh uses "localStorage", so no SDK cookie for .suplex.sh holds
    // a page URL and goes to the ingestion host. Empty keeps the SDK default.
    persistence: "",
  };
  var config = Object.assign({}, defaults, window.SUPLEX_POSTHOG_CONFIG || {});
  var allowedUtm = ["utm_source", "utm_medium", "utm_campaign", "utm_content", "utm_term"];
  var allowedClickIds = ["gclid", "gbraid", "wbraid", "msclkid", "fbclid"];
  var maxValueLength = 120;
  // Real click IDs are about 100 characters. A longer one is dropped, never cut.
  var maxClickIdLength = 256;
  var siteOrigin = "https://suplex.sh";
  var allowedCtas = ["pricing", "get", "product", "download", "hero-download", "start-free", "start-trial"];
  // The platforms that https://suplex.sh/download serves, except the bootstrap wizard: the
  // desktop app (macos-*, linux-desktop-*, windows-*) and the Linux archive (linux-*). A
  // test checks this list against the server's release feed.
  var allowedPlatforms = ["macos-arm64", "macos-x64", "linux-desktop-x64", "linux-desktop-arm64", "linux-x64", "linux-arm64", "windows-x64", "windows-arm64"];
  var surfaces = ["website", "suplex.sh"];
  var visitorPattern = /^[A-Za-z0-9._:-]{8,64}$/;
  var sdkUrlProperties = ["$current_url", "$initial_current_url", "$session_entry_url"];
  var sdkReferrerProperties = ["$referrer", "$initial_referrer", "$session_entry_referrer"];
  var posthog;
  var started = false;
  // The path of the last recorded $pageview. One page view records one $pageview, also when
  // the SDK loads, the visitor accepts, or Framer writes the same path to history.
  var lastPageview = null;
  // How long website_download_started waits for the release version.
  var versionWaitMs = 1500;
  // How long a consented /welcome download waits for the PostHog client, so the iframe can
  // carry `visitor`. The download starts after this time without it.
  var visitorWaitMs = 1500;
  var maxVersionLength = 64;

  function bounded(value) {
    return typeof value === "string" ? value.trim().slice(0, maxValueLength) : "";
  }

  function clickId(value) {
    var id = typeof value === "string" ? value.trim() : "";
    return id.length <= maxClickIdLength && /^[A-Za-z0-9._~-]+$/.test(id) ? id : "";
  }

  function safeHost(value) {
    try { return bounded(new URL(value).hostname.toLowerCase()); } catch (_) { return ""; }
  }

  function storageRead(key) {
    try { return window.localStorage.getItem(key); } catch (_) { return null; }
  }

  function storageWrite(key, value) {
    try { window.localStorage.setItem(key, value); } catch (_) { /* storage is optional */ }
  }

  function storageRemove(key) {
    try { window.localStorage.removeItem(key); } catch (_) { /* storage is optional */ }
  }

  function consent() { return storageRead(config.consentStorageKey); }

  function privacySignal() {
    return window.navigator.globalPrivacyControl === true || window.navigator.doNotTrack === "1" || window.doNotTrack === "1";
  }

  function allowed() { return consent() === "granted" && !privacySignal(); }

  function urlWithoutSecrets(value, referrer) {
    try {
      var parsed = new URL(value, window.location.origin);
      return referrer ? parsed.origin : parsed.origin + parsed.pathname;
    } catch (_) { return ""; }
  }

  function scrubSdkProperties(properties) {
    var safe = Object.assign({}, properties || {});
    sdkUrlProperties.forEach(function (key) {
      if (safe[key]) safe[key] = urlWithoutSecrets(safe[key], false);
    });
    sdkReferrerProperties.forEach(function (key) {
      if (safe[key]) safe[key] = urlWithoutSecrets(safe[key], true);
    });
    if (safe.$set) safe.$set = scrubSdkProperties(safe.$set);
    if (safe.$set_once) safe.$set_once = scrubSdkProperties(safe.$set_once);
    return safe;
  }

  function currentTouch() {
    var params = new URLSearchParams(window.location.search);
    var touch = {};
    var referrer = safeHost(document.referrer);
    if (referrer) touch.referrer_domain = referrer;
    allowedUtm.forEach(function (key) {
      var value = bounded(params.get(key));
      if (value) touch[key.slice(4)] = value;
    });
    allowedClickIds.forEach(function (key) {
      var value = clickId(params.get(key));
      if (value) touch[key] = value;
    });
    return touch;
  }

  function linkerFrom(search) {
    var value = new URLSearchParams(search).get("_gl");
    return value && value.length <= 512 ? value : "";
  }

  // The landing page's campaign touch and `_gl`, held in memory only. Framer can change the
  // URL before the visitor accepts the banner; consent stores this touch, not the later URL.
  var landingTouch = currentTouch();
  var landingLinker = linkerFrom(window.location.search);
  // The `_gl` that links carry, read before any click: at load, and again each time links are
  // decorated, so a click handler never has to read the URL while Framer navigates.
  var linker = landingLinker;
  // A `_gl` that the Google tag made for this page load when no URL had one. It is held in
  // memory only, and dropped when the choice is withdrawn or a privacy signal is set.
  var mintedLinker = "";

  // The `_gl` of a URL that the Google tag decorated: a URL string, or an object with an `href`.
  // Only a `_gl` with a payload (`1*<hash>*<payload>`) and at most 512 characters is used.
  function mintedFrom(result) {
    var raw = typeof result === "string" ? result : result && typeof result.href === "string" ? result.href : "";
    if (!raw) return "";
    var url = new URL(raw, siteOrigin);
    var value = linkerFrom(url.search) || linkerFrom(url.hash.slice(1));
    return /^1\*[^*]+\*[^*]+\*/.test(value) ? value : "";
  }

  // The first source: google_tag_data.gl.decorate, given only https://suplex.sh/.
  function mintFromGl(data) {
    try {
      var gl = data.gl;
      return gl && typeof gl.decorate === "function" ? mintedFrom(gl.decorate(siteOrigin + "/")) : "";
    } catch (_) { return ""; }
  }

  // True when a Google tag linker decorator lists suplex.sh, as its own link decoration checks.
  function decoratesSuplexSh(domains) {
    var host = new URL(siteOrigin).hostname;
    if (!domains || typeof domains.length !== "number") return false;
    for (var i = 0; i < domains.length; i++) {
      var domain = domains[i];
      if (typeof domain === "string" ? domain && host.indexOf(domain) >= 0 : domain && typeof domain.test === "function" && domain.test(host)) return true;
    }
    return false;
  }

  // The second source: google_tag_data.glBridge.decorate(values, url, useFragment). The Google
  // tag builds `values` from the callbacks of the linker decorators for the destination
  // (google_tag_data.gl.decorators). This file passes those callbacks' result to the Google tag
  // without reading it, and only https://suplex.sh/ as the URL.
  function mintFromGlBridge(data) {
    try {
      var bridge = data.glBridge;
      var decorators = data.gl && data.gl.decorators;
      if (!bridge || typeof bridge.decorate !== "function" || !decorators || typeof decorators.length !== "number") return "";
      var query = {};
      var fragment = {};
      var found = { query: false, fragment: false };
      for (var i = 0; i < decorators.length; i++) {
        var decorator = decorators[i];
        if (!decorator || typeof decorator.callback !== "function" || !decoratesSuplexSh(decorator.domains)) continue;
        var values;
        try { values = decorator.callback(); } catch (_) { continue; }
        if (!values || typeof values !== "object") continue;
        Object.assign(decorator.fragment ? fragment : query, values);
        found[decorator.fragment ? "fragment" : "query"] = true;
      }
      if (found.query) return mintedFrom(bridge.decorate(query, siteOrigin + "/", false));
      if (found.fragment) return mintedFrom(bridge.decorate(fragment, siteOrigin + "/", true));
      return "";
    } catch (_) { return ""; }
  }

  // Asks the Google tag (Conversion Linker) for a `_gl`: gl.decorate first, then glBridge. Both
  // are unsupported Google tag internals. A missing API, a throw, or an unusable result gives "".
  function mintLinker() {
    var data;
    try { data = window.google_tag_data; } catch (_) { return ""; }
    if (!data || typeof data !== "object") return "";
    return mintFromGl(data) || mintFromGlBridge(data);
  }

  // The `_gl` of the current URL, else of the landing URL, else a minted one. The surface that
  // decorates links mints with consent only, at most once while it holds the minted value.
  function refreshLinker() {
    var fromUrl = linkerFrom(window.location.search) || landingLinker;
    if (fromUrl) {
      linker = fromUrl;
      return;
    }
    if (!config.decorateLinks || !allowed()) {
      mintedLinker = "";
      linker = "";
      return;
    }
    if (!mintedLinker) mintedLinker = mintLinker();
    linker = mintedLinker;
  }

  function attribution() {
    var saved = {};
    try { saved = JSON.parse(storageRead(config.attributionStorageKey) || "{}"); } catch (_) { saved = {}; }
    if (!saved || typeof saved !== "object") return {};
    function safeTouch(touch) {
      if (!touch || typeof touch !== "object") return null;
      var safe = {};
      ["source", "medium", "campaign", "content", "term"].forEach(function (key) {
        var value = bounded(touch[key]);
        if (value) safe[key] = value;
      });
      var domain = bounded(touch.referrer_domain).toLowerCase();
      if (domain && /^[a-z0-9.-]+$/.test(domain)) safe.referrer_domain = domain;
      allowedClickIds.forEach(function (key) {
        var value = clickId(touch[key]);
        if (value) safe[key] = value;
      });
      return Object.keys(safe).length ? safe : null;
    }
    return { first: safeTouch(saved.first), last: safeTouch(saved.last) };
  }

  function updateAttribution() {
    if (!allowed()) return {};
    var previous = attribution();
    var touch = landingTouch;
    var hasReferrer = touch.referrer_domain && touch.referrer_domain !== window.location.hostname.toLowerCase();
    if (!hasCampaign(touch) && !hasReferrer) return previous;
    var next = { first: previous.first || touch, last: touch };
    storageWrite(config.attributionStorageKey, JSON.stringify(next));
    return next;
  }

  function attributionProperties() {
    var saved = attribution();
    var result = {};
    ["first", "last"].forEach(function (position) {
      var touch = saved[position] || {};
      ["source", "medium", "campaign", "content", "term", "referrer_domain"].forEach(function (key) {
        if (touch[key]) result["attribution_" + position + "_" + key] = touch[key];
      });
      allowedClickIds.forEach(function (key) {
        if (touch[key]) result["attribution_" + position + "_" + key] = touch[key];
      });
    });
    return result;
  }

  function safePageProperties() {
    return Object.assign({
      surface: surfaces.indexOf(config.surface) >= 0 ? config.surface : "website",
      page_path: bounded(window.location.pathname),
      page_title: bounded(document.title),
    }, attributionProperties());
  }

  function capturePageview() {
    if (!posthog || !allowed()) return;
    var page = window.location.pathname;
    if (page === lastPageview) return;
    lastPageview = page;
    posthog.capture("$pageview", safePageProperties());
  }

  function platformFrom(url) {
    var platform = bounded(url.searchParams.get("platform"));
    return allowedPlatforms.indexOf(platform) >= 0 ? platform : "";
  }

  // The same-site page that starts a download, such as /welcome?platform=windows-x64.
  function isWelcome(url) {
    return url.origin === window.location.origin && url.pathname.replace(/\/+$/, "") === "/welcome";
  }

  function validVersion(value) {
    var version = typeof value === "string" ? value.trim() : "";
    return version.length <= maxVersionLength && version !== "unknown" && /^[A-Za-z0-9._-]+$/.test(version) ? version : "";
  }

  function configuredVersion() { return validVersion(config.downloadVersion); }

  // The versions read from versionUrl, and the requests made in this page load, by platform.
  var fetchedVersions = {};
  var versionRequests = {};

  // A release version: the link's, else the configured one, else the fetched one, else
  // "unknown". It never waits for a request.
  function downloadVersion(platform, linkVersion) {
    return validVersion(linkVersion) || configuredVersion() || fetchedVersions[platform] || "unknown";
  }

  // Reads the release version for a platform once per page load, after consent, and then
  // calls `done`. Every failure only leaves the version unknown.
  function requestVersion(platform, done) {
    var callback = typeof done === "function" ? done : function () {};
    var request = versionRequests[platform];
    if (request) {
      if (request.settled) callback();
      else request.waiting.push(callback);
      return;
    }
    if (!platform || configuredVersion() || !allowed() || typeof window.fetch !== "function") {
      callback();
      return;
    }
    request = versionRequests[platform] = { settled: false, waiting: [callback] };
    function settle(value) {
      if (request.settled) return;
      request.settled = true;
      var version = validVersion(value);
      if (version) fetchedVersions[platform] = version;
      request.waiting.splice(0).forEach(function (waiting) {
        try { waiting(); } catch (_) { /* one caller does not stop the others */ }
      });
    }
    try {
      var url = new URL(config.versionUrl);
      url.search = "";
      url.hash = "";
      url.searchParams.set("platform", platform);
      window.fetch(url.toString(), { credentials: "omit", referrerPolicy: "no-referrer" })
        .then(function (response) { return response && response.ok ? response.json() : null; })
        .then(function (body) { settle(body && body.version); }, function () { settle(""); });
    } catch (_) { settle(""); }
  }

  // The platform of the /welcome page that this page load opened, until the visitor leaves it.
  var welcomePlatform = "";
  var downloadStarted = false;

  function followWelcome() {
    var here;
    try { here = new URL(window.location.href); } catch (_) { return; }
    if (!isWelcome(here)) welcomePlatform = "";
    else if (platformFrom(here)) welcomePlatform = platformFrom(here);
  }

  // website_download_started, at most once per page load, after consent. It waits for the
  // release version up to versionWaitMs, then sends what is known.
  var downloadStartPending = false;

  function captureDownloadStarted() {
    if (!config.captureClicks) return;
    if (downloadStarted || downloadStartPending || !welcomePlatform || !posthog || !allowed()) return;
    downloadStartPending = true;
    var platform = welcomePlatform;
    var timer = null;
    function send() {
      if (!downloadStartPending) return;
      downloadStartPending = false;
      if (timer !== null) window.clearTimeout(timer);
      // A choice withdrawn while waiting sends nothing; a later grant tries again.
      if (!posthog || !allowed()) return;
      downloadStarted = true;
      var properties = Object.assign(safePageProperties(), {
        platform: platform,
        version: downloadVersion(platform, ""),
      });
      posthog.capture("website_download_started", properties);
      signalConversion("website_download_started", properties);
    }
    timer = window.setTimeout(send, versionWaitMs);
    requestVersion(platform, send);
  }

  // Starts the version requests that this page can use: the /welcome platform and the
  // download links without their own version. A click never waits for them.
  function prefetchVersions() {
    if (!config.captureClicks || !allowed() || configuredVersion()) return;
    if (welcomePlatform) requestVersion(welcomePlatform);
    if (!document.querySelectorAll) return;
    Array.prototype.forEach.call(document.querySelectorAll("a[href]"), function (element) {
      var link = classifiedLink(element);
      if (link && link.isDownload && link.platform && !validVersion(element.getAttribute("data-suplex-version"))) requestVersion(link.platform);
    });
  }

  function capturePage() {
    capturePageview();
    captureDownloadStarted();
  }

  function signalConversion(eventName, properties) {
    var detail = Object.assign({ event: eventName }, properties, attributionProperties());
    window.dispatchEvent(new CustomEvent("suplex:conversion", { detail: detail }));
    if (config.enableDataLayer) {
      window.dataLayer = window.dataLayer || [];
      window.dataLayer.push(detail);
    }
  }

  function classifiedLink(element) {
    var href;
    try { href = new URL(element.href || "", window.location.href); } catch (_) { return null; }
    var annotatedCta = bounded(element.getAttribute("data-suplex-cta"));
    var cta = allowedCtas.indexOf(annotatedCta) >= 0 ? annotatedCta : "";
    var requestedPlatform = bounded(element.getAttribute("data-suplex-platform"));
    var platform = allowedPlatforms.indexOf(requestedPlatform) >= 0 ? requestedPlatform : "";
    var isDownload = element.hasAttribute("data-suplex-download");
    var approvedDownloadOrigin = href.origin === window.location.origin || href.origin === "https://suplex.sh";
    if (approvedDownloadOrigin && href.pathname === "/download") {
      platform = platformFrom(href) || platform;
      isDownload = Boolean(platform);
      cta = cta || "download";
    } else if (isWelcome(href)) {
      // Only a known platform makes a /welcome link a download.
      platform = platformFrom(href);
      isDownload = Boolean(platform);
      if (isDownload) cta = cta || "download";
    }
    if (!cta && href.origin === "https://suplex.sh" && href.pathname === "/start") cta = href.searchParams.get("plan") === "pro" ? "start-trial" : "start-free";
    if (!cta && href.origin === window.location.origin && href.pathname === "/" && href.hash === "#pricing") cta = "pricing";
    if (!cta && href.origin === window.location.origin && href.pathname === "/" && href.hash === "#get") cta = "get";
    if (!cta && href.origin === window.location.origin && href.pathname === "/product") cta = "product";
    if (!cta && !isDownload) return null;
    return { cta: cta, destinationDomain: href.hostname.toLowerCase(), isDownload: isDownload, platform: platform };
  }

  function captureAnnotatedClick(target) {
    var element = target && target.closest ? target.closest("a,[data-suplex-cta],[data-suplex-download]") : null;
    if (!config.captureClicks || !element || !posthog || !allowed()) return;
    var link = classifiedLink(element);
    if (!link) return;
    var eventName = link.isDownload ? "website_download_clicked" : "website_cta_clicked";
    var properties = Object.assign(safePageProperties(), {
      cta: link.cta,
      destination_domain: link.destinationDomain,
    });
    if (link.isDownload) {
      properties.platform = link.platform;
      properties.version = downloadVersion(link.platform, element.getAttribute("data-suplex-version"));
    }
    posthog.capture(eventName, properties);
    signalConversion(eventName, properties);
  }

  function hasCampaign(touch) {
    return Boolean(touch) && Object.keys(touch).some(function (key) { return key !== "referrer_domain"; });
  }

  // The touch that links carry: the last touch with a campaign value, else the first one.
  // The landing touch is the fallback when storage is not available.
  function linkTouch() {
    var saved = attribution();
    if (hasCampaign(saved.last)) return saved.last;
    if (hasCampaign(saved.first)) return saved.first;
    return hasCampaign(landingTouch) ? landingTouch : {};
  }

  // What a consented link to suplex.sh carries. suplex.sh keeps the click IDs and UTM values for
  // the signup, and the visitor in a first-party cookie, so a later Suplex account login joins
  // this visitor (docs/accounts.md).
  function linkParams() {
    var touch = linkTouch();
    var params = [];
    allowedClickIds.forEach(function (key) {
      if (touch[key]) params.push([key, touch[key]]);
    });
    allowedUtm.forEach(function (key) {
      if (touch[key.slice(4)]) params.push([key, touch[key.slice(4)]]);
    });
    if (linker) params.push(["_gl", linker]);
    var visitor = posthog && typeof posthog.get_distinct_id === "function" ? posthog.get_distinct_id() : "";
    if (typeof visitor === "string" && visitorPattern.test(visitor)) params.push(["visitor", visitor]);
    // consent.js also adds the choice when a link opens. A link that Framer renders later, and
    // the download iframe, get it here.
    params.push(["consent", "granted"]);
    return params;
  }

  // The parameters this file added to each element, so a withdrawn choice removes them.
  var added = typeof WeakMap === "function" ? new WeakMap() : null;

  // Adds the consented parameters to a link or form to suplex.sh. A parameter the link already
  // has is kept. Without consent, the parameters this file added before are removed.
  function decorate(element) {
    if (!config.decorateLinks || !element || !element.getAttribute) return;
    var attribute = element.tagName === "FORM" ? "action" : "href";
    var raw = element.getAttribute(attribute);
    if (!raw) return;
    var target;
    try { target = new URL(raw, window.location.href); } catch (_) { return; }
    if (target.origin !== siteOrigin) return;
    var before = target.toString();
    var previous = (added && added.get(element)) || {};
    Object.keys(previous).forEach(function (key) {
      if (target.searchParams.get(key) === previous[key]) target.searchParams.delete(key);
    });
    var next = {};
    if (allowed()) {
      linkParams().forEach(function (pair) {
        if (target.searchParams.has(pair[0])) return;
        target.searchParams.set(pair[0], pair[1]);
        next[pair[0]] = pair[1];
      });
    }
    if (added) added.set(element, next);
    if (target.toString() !== before) element.setAttribute(attribute, target.toString());
  }

  function decorateAll() {
    refreshLinker();
    if (!document.querySelectorAll) return;
    Array.prototype.forEach.call(document.querySelectorAll("a[href],area[href],form[action]"), decorate);
  }

  function decorateEvent(event) {
    var target = event.target;
    if (!target || !target.closest) return;
    decorate(event.type === "submit" ? target.closest("form") : target.closest("a[href],area[href]"));
  }

  var decoratable = "a[href],area[href],form[action]";

  // Framer renders links after load, also after an in-page navigation, and can write an href
  // again. Each added or changed link is decorated without a click. decorate() changes an
  // attribute only when the value changes, so its own write ends the loop.
  function observeLinks() {
    if (!config.decorateLinks || typeof window.MutationObserver !== "function" || !document.documentElement) return;
    new window.MutationObserver(function (records) {
      refreshLinker();
      records.forEach(function (record) {
        if (record.type === "attributes") {
          if (record.target.matches && record.target.matches(decoratable)) decorate(record.target);
          return;
        }
        Array.prototype.forEach.call(record.addedNodes || [], function (node) {
          if (node.nodeType !== 1) return;
          if (node.matches && node.matches(decoratable)) decorate(node);
          if (node.querySelectorAll) Array.prototype.forEach.call(node.querySelectorAll(decoratable), decorate);
        });
      });
    }).observe(document.documentElement, { childList: true, subtree: true, attributes: true, attributeFilter: ["href", "action"] });
  }

  // The hidden iframe that starts the download of a /welcome page. At most one per page load,
  // also when the choice changes later. With consent it waits for the PostHog client up to
  // visitorWaitMs, so it carries `visitor`; without consent it starts at once and carries no
  // campaign value.
  var downloadFrame = { platform: "", timer: null, done: false, waitingForBody: false };

  function downloadSource(platform) {
    var url = new URL("/download", siteOrigin);
    url.searchParams.set("platform", platform);
    if (allowed()) {
      refreshLinker();
      linkParams().forEach(function (pair) {
        if (!url.searchParams.has(pair[0])) url.searchParams.set(pair[0], pair[1]);
      });
    } else if (consent() === "denied" || privacySignal()) {
      // The same choice that consent.js adds to links. suplex.sh then removes kept click IDs.
      url.searchParams.set("consent", "denied");
    }
    return url.toString();
  }

  function createDownloadFrame() {
    var platform = downloadFrame.platform;
    if (downloadFrame.done || !platform) return;
    if (!document.body) {
      if (!downloadFrame.waitingForBody) listen(window, "DOMContentLoaded", createDownloadFrame, false);
      downloadFrame.waitingForBody = true;
      return;
    }
    downloadFrame.done = true;
    if (downloadFrame.timer !== null) window.clearTimeout(downloadFrame.timer);
    downloadFrame.timer = null;
    var frame = document.createElement("iframe");
    frame.setAttribute("data-suplex-download-frame", platform);
    frame.setAttribute("aria-hidden", "true");
    frame.setAttribute("tabindex", "-1");
    frame.setAttribute("title", "Download");
    frame.style.display = "none";
    frame.src = downloadSource(platform);
    document.body.appendChild(frame);
  }

  function clientReady() {
    return Boolean(posthog) && typeof posthog.get_distinct_id === "function";
  }

  function startWelcomeDownload() {
    if (!config.startDownload || downloadFrame.done || downloadFrame.platform || !welcomePlatform) return;
    downloadFrame.platform = welcomePlatform;
    if (!allowed() || clientReady()) createDownloadFrame();
    else downloadFrame.timer = window.setTimeout(createDownloadFrame, visitorWaitMs);
  }

  // Starts a download that waits for the client: the client loaded, or the choice changed.
  function releaseDownload() {
    if (downloadFrame.platform && !downloadFrame.done && (!allowed() || clientReady())) createDownloadFrame();
  }

  // Framer calls replaceState for the path it already shows, also with another query, so a
  // history call is not always a new page. capturePageview records a path once in a row.
  function installSpaPageviews() {
    ["pushState", "replaceState"].forEach(function (method) {
      var original = window.history[method];
      if (typeof original !== "function") return;
      window.history[method] = function () {
        var result = original.apply(this, arguments);
        followWelcome();
        startWelcomeDownload();
        window.setTimeout(function () { capturePage(); decorateAll(); }, 0);
        return result;
      };
    });
    listen(window, "popstate", function () { followWelcome(); startWelcomeDownload(); capturePage(); decorateAll(); }, false);
  }

  // The website visitor that a consented link to suplex.sh carried, so the pages of
  // suplex.sh record under the same PostHog person as getsuplex.ai.
  function urlVisitor() {
    if (!config.bootstrapVisitor) return "";
    var visitor = "";
    try { visitor = new URL(window.location.href).searchParams.get("visitor") || ""; } catch (_) { return ""; }
    return visitorPattern.test(visitor) ? visitor : "";
  }

  function loadSdk() {
    if (started) return;
    started = true;
    (function (t, e) {
      var o, n, p, r;
      e.__SV || (window.posthog = e, e._i = [], e.init = function (i, s, a) {
        function g(t, e) { var o = e.split("."); if (o.length === 2) { t = t[o[0]]; e = o[1]; } t[e] = function () { t.push([e].concat(Array.prototype.slice.call(arguments))); }; }
        p = t.createElement("script"); p.type = "text/javascript"; p.async = true; p.src = s.api_host + "/static/array.js";
        r = t.getElementsByTagName("script")[0]; r.parentNode.insertBefore(p, r);
        var u = e; if (a !== undefined) u = e[a] = []; else a = "posthog"; u.people = u.people || [];
        o = "capture opt_in_capturing opt_out_capturing has_opted_out_capturing".split(" ");
        for (n = 0; n < o.length; n++) g(u, o[n]); e._i.push([i, s, a]);
      }, e.__SV = 1);
    }(document, window.posthog || []));
    posthog = window.posthog;
    var visitor = urlVisitor();
    var extra = {};
    if (visitor) extra.bootstrap = { distinctID: visitor };
    if (config.persistence === "localStorage") extra.persistence = "localStorage";
    posthog.init(config.apiKey, Object.assign(extra, {
      api_host: config.apiHost,
      ui_host: config.uiHost,
      defaults: config.defaults,
      respect_dnt: true,
      disable_capture_url_hashes: true,
      // The SDK removes denylisted properties before before_send runs. The page URL properties
      // stay, so PostHog gets the session entry URL; before_send keeps only origin and path.
      property_denylist: sdkReferrerProperties,
      // The flags request sends the initial page URL and referrer without before_send. This
      // file uses no feature flags.
      advanced_disable_flags: true,
      opt_out_capturing_by_default: true,
      capture_pageview: false,
      capture_pageleave: false,
      autocapture: false,
      capture_exceptions: false,
      capture_performance: false,
      capture_heatmaps: false,
      enable_recording_console_log: false,
      logs: { captureConsoleLogs: false },
      disable_session_recording: true,
      before_send: function (event) {
        if (!event || consent() !== "granted" || privacySignal()) return null;
        event.properties = scrubSdkProperties(event.properties);
        // The SDK sends person properties, such as $initial_current_url, next to properties.
        if (event.$set) event.$set = scrubSdkProperties(event.$set);
        if (event.$set_once) event.$set_once = scrubSdkProperties(event.$set_once);
        return event;
      },
      loaded: function (client) {
        posthog = client;
        if (consent() === "granted" && !privacySignal()) {
          client.opt_in_capturing();
          updateAttribution();
          capturePage();
          // The client knows `visitor` only now.
          decorateAll();
          releaseDownload();
          prefetchVersions();
        } else {
          client.opt_out_capturing();
          releaseDownload();
        }
      },
    }));
  }

  // The banner, its settings button, the `consent` URL parameter, and the links to suplex.sh
  // belong to the shared consent script (https://suplex.sh/consent.js). This file follows its
  // choice, in either load order.
  function sharedConsent() { return window.SuplexConsent; }

  function followConsent(choice) {
    if (choice === "granted") {
      if (privacySignal()) return;
      updateAttribution();
      if (!started) loadSdk();
      else if (posthog) { posthog.opt_in_capturing(); capturePage(); }
      decorateAll();
      prefetchVersions();
      return;
    }
    storageRemove(config.attributionStorageKey);
    // A later grant records the page that is open then.
    lastPageview = null;
    if (posthog) { posthog.opt_out_capturing(); }
    decorateAll();
    releaseDownload();
  }

  function choose(choice) {
    var shared = sharedConsent();
    if (shared) {
      if (choice === "granted") shared.grant();
      else if (choice === "denied") shared.deny();
      else shared.clear();
      return;
    }
    if (choice) storageWrite(config.consentStorageKey, choice);
    else storageRemove(config.consentStorageKey);
    followConsent(choice);
  }

  window.SuplexAnalytics = {
    grantConsent: function () {
      if (privacySignal()) return;
      choose("granted");
    },
    denyConsent: function () { choose("denied"); },
    clearConsent: function () { choose(null); },
  };

  if (sharedConsent()) sharedConsent().subscribe(followConsent);
  else (window.SuplexConsentListeners = window.SuplexConsentListeners || []).push(followConsent);

  // Framer replaces document.addEventListener and runs those listeners after it navigates.
  // The native method on window, in the capture phase, runs before any document listener.
  var nativeListen = window.EventTarget && window.EventTarget.prototype && window.EventTarget.prototype.addEventListener;
  function listen(target, type, listener, capture) {
    if (typeof nativeListen === "function") nativeListen.call(target, type, listener, capture);
    else target.addEventListener(type, listener, capture);
  }

  ["click", "auxclick", "contextmenu", "submit"].forEach(function (type) {
    listen(window, type, decorateEvent, true);
  });
  // CTA and download clicks, registered once. The listener captures nothing without consent
  // or when this page records page views only.
  listen(window, "click", function (event) { captureAnnotatedClick(event.target); }, true);

  followWelcome();
  installSpaPageviews();
  observeLinks();

  // A stored choice is not replayed by the consent script, so a returning visitor starts here.
  if (allowed()) followConsent("granted");
  startWelcomeDownload();

  // Framer renders more links after this script runs. A complete page was decorated above.
  if (document.readyState !== "complete") listen(window, "load", function () { decorateAll(); prefetchVersions(); }, false);
}(window, document));
