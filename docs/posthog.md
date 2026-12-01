# PostHog operations

Suplex uses one PostHog project for three explicitly separated surfaces:

- the native application sends product events with `$lib=suplex-host`;
- hosted billing sends verified Stripe webhook facts with `$lib=suplex-billing`;
- the public website sends consented browser events with `surface=website`.

Crash and error reports (`$exception`) come from every Suplex surface and go to
PostHog Error Tracking. See [Error Tracking](#error-tracking).

Do not combine those filters when an insight describes one surface. The managed
dashboard definitions in `scripts/posthog-provision.ts` apply the relevant
filter to each insight.

## Error Tracking

`$exception` events carry `$exception_list` with a raw stack trace, so PostHog
Error Tracking groups them without symbol upload. Each event has a fingerprint
that ignores line numbers, so a release does not split a group. The surfaces
are told apart by `$lib` and `exception_source`:

| `$lib` | `exception_source` | Surface |
| --- | --- | --- |
| `suplex-host` | `host` | native host and `suplex` subcommands |
| `suplex-host` | `desktop` | desktop shell panics, forwarded by the host |
| `posthog-js` | none | signed-in browser (mechanism `onerror`, `onunhandledrejection`, `react.*`) |
| `suplex-hosted` | `hosted` | `suplex hosted serve` |
| `suplex-billing` | `billing` | `suplex billing` commands |

The native, desktop, and browser reports follow the same consent as the other
product events; hosted reports need `BILLING_TELEMETRY`. [Telemetry](telemetry.md#exceptions)
lists the properties, the exclusions, the bounds on volume, and the gaps (mobile,
bootstrap, and processes the operating system kills).

Suggested Error Tracking setup: add an issue-created alert to the team channel,
and group by `app_version` to confirm that a release fixed a crash. The
product-health dashboard has two insights for this, "Reliability — exceptions
by surface" and "Reliability — unhandled exceptions by app version".

## Provision dashboards and flags

The provisioning script manages resources carrying both
`managed-by:suplex-posthog-v1` and a stable `suplex:<type>:<key>` tag. It reads
every page from the PostHog API, updates a tagged match, and creates a resource
when no tagged match exists. It stops on duplicate ownership tags and does not
adopt an untagged feature flag with the same key.

Use a PostHog personal API key with the project scopes needed to read and write
dashboards, insights, and feature flags. Never use the website project token for
management calls.

```bash
# Offline review; no credential or API request.
pnpm tsx scripts/posthog-provision.ts --print-plan

# Read current resources and describe writes without making them.
POSTHOG_PERSONAL_API_KEY=... pnpm tsx scripts/posthog-provision.ts --dry-run

# Reconcile the project.
POSTHOG_PERSONAL_API_KEY=... pnpm tsx scripts/posthog-provision.ts
```

The safe defaults are `https://us.posthog.com` and project `642585`. An override
must also be placed in the corresponding allowlist:

```bash
POSTHOG_HOST=https://eu.posthog.com \
POSTHOG_ALLOWED_HOSTS=https://eu.posthog.com \
POSTHOG_PROJECT_ID=12345 \
POSTHOG_ALLOWED_PROJECTS=12345 \
POSTHOG_PERSONAL_API_KEY=... \
pnpm tsx scripts/posthog-provision.ts --dry-run
```

The script never prints the key. PostHog links and request errors contain only
the origin, project path, and HTTP status.

The managed feature flags are created inactive with zero-percent rollout:

- `suplex-website-cta-experiment` reserves a website experiment switch.

These flags do not control authentication, payment, entitlements, or application
availability.

## Dashboard semantics

The AARRR dashboard uses the following evidence:

| Stage | Evidence | Limit |
| --- | --- | --- |
| Acquisition | consented website `$pageview`, browser-local first source, and last campaign | attribution is bounded to the current browser; it is not cross-device identity |
| Activation | `project_created` → `task_started` → `task_delivered` | grouped by the native host installation |
| Retention | weekly return to `task_started` | this measures native task activity; `task_started` uses the host person, so group retention by the `host` group, not by person |
| Referral proxy | `membership_added` | collaboration proxy; `via=invitation` marks an accepted invitation, not a referral |
| Revenue | production `billing_invoice_paid`, `amount_paid_minor`, and `currency` from verified Stripe webhooks | Stripe minor-unit totals grouped by currency; not MRR |

The dashboard does not label invoice cash as MRR, ARR, churn, or ARPA. Exact
recurring-revenue KPIs need an authoritative subscription-state model that can
reconstruct active recurring line items, billing intervals, changes, pauses,
cancellations, credits, and currency treatment at a point in time. The current
event stream is useful operational evidence but is not that model. Add a Stripe
warehouse or another authoritative subscription snapshot before provisioning
those KPIs. Never sum mixed currencies; select one currency or normalize through
an approved exchange-rate source.

The product-health dashboard covers native host activity, task workflow,
delivery duration, version, OS, pull request outcomes, and consented website CTA
and download events, including the consented `/welcome` page load
`website_download_started`. It also reports server-observed `download_started`
requests from `$lib=suplex-web`, in total and by platform. The download server assigns a
new identity to each request, so these counts cannot be joined to a Framer
visitor or native installation. They are independent of the consented
`website_download_clicked` click count and do not change financial metrics.
The AARRR dashboard has the funnel **Acquisition — website CTA to subscription
by person**: a consented `website_cta_clicked` and `website_download_started`
on the website (`surface=website`), then the server-side `signup_complete` and
`subscribe`. The website visitor becomes the account person through the login
`$identify`, so all four steps can share one person. `host_started` is not a
step: it belongs to the `<installation>:host` person, which never merges into a
user. Join hosts to accounts through the `host` group.
The duration insight uses a `HogQLQuery`; the remaining
managed definitions use `InsightVizNode` with real `TrendsQuery`, `FunnelsQuery`,
and `RetentionQuery` sources.

The SaaS billing-health dashboard keeps Stripe and RevenueCat roles separate.
Verified production Stripe webhook facts supply paid-company, checkout, payment,
refund, subscription, and cash insights. Cash uses `amount_paid_minor`; refunds
use the incremental `refund_amount_minor`. Both remain in Stripe minor units and
split by currency because currencies have different exponents. RevenueCat supplies
purchase, renewal, cancellation, expiration, billing issue, grace-period,
pause, transfer, and refund lifecycle counts only. RevenueCat events have no
money properties, so they cannot double count Stripe cash.

## Install on Framer

Framer Custom Code has three parts:

1. Start of `<head>`: the Google Tag Manager snippet for `GTM-N739QG5C` with its
   Consent Mode defaults. `apps/server/src/shared/page.html` has the same
   snippet; copy it from there, without changes.
2. End of `<body>`: `<script src="https://suplex.sh/consent.js"></script>`.
3. End of `<body>`: `apps/server/src/hosted/framer-attribution.js`, pasted as
   is. Parts 2 and 3 can be in either order. Paste the script one time; a
   second copy does nothing.

The script starts the `/welcome` download in its own hidden iframe (see
[Download page](#download-page)). When you paste a version that does this,
remove the hidden Framer iframe to `https://suplex.sh/download` from the
`/welcome` page. If you keep both, each page load starts two downloads.

`framer-attribution.js` holds the PostHog setup. Its `phc_` token is a public,
write-only project token, not a management secret. The snippet sends through
`https://meta.suplex.sh` and uses `https://us.posthog.com` for PostHog UI links.

### Shared consent banner

`apps/server/src/hosted/consent.js` is the only copy of the consent banner and
its **Analytics settings** button. suplex.sh serves it at
`https://suplex.sh/consent.js`. getsuplex.ai loads it from there, and the
suplex.sh pages load it too: every page made with `shared/page.html` (`/start`,
login, and billing pages) and the legal pages. Do not copy the banner text or
styles into Framer.

- The choice is `localStorage["suplex.analytics.consent.v1"]`, `granted` or
  `denied`, on each site.
- A `consent=granted` or `consent=denied` URL parameter is stored as the choice
  on either site. Other values are ignored. On getsuplex.ai the stored parameter
  starts or stops PostHog as Accept or Reject does.
- localStorage is per origin, so links carry the choice. When a link to the
  other site (`https://suplex.sh`, `https://getsuplex.ai`) is opened, the script
  sets its `consent` parameter to the stored choice. Same-site links that
  already have `consent` get the current choice, or lose the parameter when no
  choice is stored. The suplex.sh redirect to getsuplex.ai keeps the query
  unchanged, but removes a `consent` parameter that is not `denied` or
  `granted`, and `granted` under Global Privacy Control.
- The banner shows only when no choice is stored and no valid `consent`
  parameter arrived.
- Global Privacy Control or Do Not Track: the choice is always `denied`.
  `granted` is never stored, even from a `consent=granted` parameter, and the
  banner and settings button do not show. Links carry `consent=denied`.
- Consent Mode starts with every type denied. Only the Google Tag Manager
  snippet grants the ad types, when the stored choice is `granted` and Global
  Privacy Control is off. When a `granted` choice is withdrawn, `consent.js`
  sends a denied Consent Mode update.

### PostHog on suplex.sh

suplex.sh serves the same snippet as `https://suplex.sh/analytics.js`:
`apps/server/src/hosted/analytics-config.js`, then `framer-attribution.js`
unchanged. Every page made with `shared/page.html` (`/start`, login, done,
invitation errors, and billing return pages) and the legal pages load it after
`consent.js`. The rules are the same as on getsuplex.ai: PostHog loads only
with a stored `granted` choice and no Do Not Track or Global Privacy Control
signal, with the same project token, ingestion host, `property_denylist`, and
`before_send` scrubbing, and with autocapture, session replay, and console
capture off. The configuration changes only this:

- Each page records one `$pageview` with `surface` set to `suplex.sh`,
  `page_path` (the path only), `page_title`, and the bounded attribution
  fields. It records no CTA or download click, no `website_download_started`,
  and no `dataLayer` push. It starts no download iframe (`startDownload: false`).
- A valid `visitor` URL parameter (`^[A-Za-z0-9._:-]{8,64}$`), which a
  consented getsuplex.ai link adds, is the PostHog `bootstrap.distinctID`. The
  suplex.sh page views then belong to the getsuplex.ai person. Later pages
  without `visitor` keep the stored identity.
- The SDK keeps its state in `localStorage` only, so no `.suplex.sh` cookie
  holds a page URL or goes to `meta.suplex.sh`.
- The script changes no link or form. The signup pages keep the incoming query,
  including `consent` and `visitor`, on the server
  ([Suplex accounts](accounts.md#suplexsh-signup-pages)).

A page URL can hold a secret: the magic link `token`, the `signup` marker,
`attempt`, or the Checkout `session_id`. No event sends the query or fragment:
`page_path` is the path, and the SDK URL properties are reduced to origin and
path. For example, `$current_url` and `$session_entry_url` of a
`/auth/done?signup=...&token=...` page are `https://suplex.sh/auth/done`. `/download` answers with a 302 and has no page, so it records no
`$pageview`; the server sends its own `download_started`. The invitation page
does not load `consent.js` or `analytics.js`.

### PostHog on getsuplex.ai

PostHog does not load until the visitor allows analytics. A custom site consent
control can call exactly one of:

```js
window.SuplexAnalytics.grantConsent()
window.SuplexAnalytics.denyConsent()
window.SuplexAnalytics.clearConsent()
```

After consent it records the initial page and History API navigation. One
page view records one `$pageview`: the script records a path only when it
differs from the last recorded path. The query is not compared, because the
event carries only `page_path`. The SDK `loaded` callback, a consent
notification, and Framer's `replaceState` or `pushState` calls for the path it
already shows, also with a changed or removed query, do not add a second
`$pageview`. A navigation to another path, and a return to an earlier path,
record a new one. A withdrawn choice resets this, so a later grant records the
open page.

The script runs once per page load. Framer can run Custom Code again without a
reload, and a page can hold the snippet twice. When `window.SuplexAnalytics`
already exists, a later run does nothing: it does not start a second page view
state, history wrapper, listener, link observer, SDK, or download. Without this
rule, each run records the open page again on the next history call.

It stores
bounded first- and last-touch values for the UTM fields `source`, `medium`,
`campaign`, `content`, and `term`; the referring hostname; and allowlisted click
IDs. It never stores a referrer path or query. This attribution remains in the
same browser and must not be presented as cross-device or cross-browser.

Annotate CTA and download links in Framer:

```html
<a data-suplex-cta="pricing" href="/pricing">See pricing</a>
<a
  data-suplex-download
  data-suplex-cta="hero-download"
  data-suplex-platform="macOS"
  data-suplex-version="1.2.3"
  href="https://downloads.example/suplex.dmg"
>Download</a>
```

The live `/download?platform=` links and same-site `/welcome?platform=` links
are also recognized without annotations for the allowlisted values
`macos-arm64`, `macos-x64`, `linux-desktop-x64`, `linux-desktop-arm64`,
`linux-x64`, `linux-arm64`, `windows-x64`, and `windows-arm64`: every platform
that `/download` serves except the bootstrap wizard. A test checks the list
against the server's release feed. A Linux app download is always
`linux-desktop-<arch>` (the `.deb` or `.rpm`), on the website, the suplex.sh
`/start` pages, and the invitation page. `linux-<arch>` is the command line
archive that `install.sh` downloads. A click sends `website_download_clicked` with `cta=download`
(unless the link has a `data-suplex-cta` key), the platform, and the version.
`/download` includes exact HTTPS links from `getsuplex.ai` to
`suplex.sh/download`; matching paths on other hosts are ignored. A `/welcome`
link with no platform or an unknown platform is not a download, even with
`data-suplex-download`; it sends a CTA event only when it has a
`data-suplex-cta` key. The live `#pricing`, `#get`, and `/product` destinations
are recognized as fixed CTA keys. Link text never becomes an analytics property.

The click listener is registered once, on `window`, in the capture phase, with
the native `addEventListener`. Framer replaces `document.addEventListener` and
runs those listeners after it navigates, so a `document` listener can miss the
click. The listener captures nothing without granted consent or with a privacy
signal.

#### Download page

A page load of `/welcome?platform=<allowlisted value>` sends
`website_download_started` once, with the platform, the version, the safe page
fields (`page_path` is `/welcome`, without the query), and the bounded
attribution fields. It is sent when PostHog loads with granted consent, or when
the visitor accepts later on that page. It waits up to 1.5 seconds for the
version request (see [Download version](#download-version)), then is sent once
with the version it knows. A request that fails or never answers gives
`unknown`; it never stops the event. Later `replaceState` and `pushState`
calls, including a URL without the query, do not send it again. A History API
navigation to `/welcome?platform=` sends it when no earlier one was sent in
this page load. A `/welcome` URL with no platform or an unknown platform, any
other path, and a visitor who leaves `/welcome` before accepting send none.

The same page starts the download. The script adds one hidden iframe to
`https://suplex.sh/download?platform=<platform>` for the first `/welcome`
URL with an allowlisted platform in the page load, from the initial URL or a
History API navigation. A page load never starts a second download, also when
the visitor navigates again or the choice changes later. A `/welcome` URL with
no platform or an unknown platform, and any other path, start none.

- With granted consent and no privacy signal, the iframe URL carries the same
  parameters as [links to suplex.sh](#links-to-suplexsh), with
  `consent=granted`. To include `visitor`, it waits for the PostHog client up
  to 1.5 seconds, then starts without it.
- Without a choice, the iframe starts at once with only `platform`. With a
  denial or a privacy signal, it starts at once with `platform` and
  `consent=denied`. It carries no click ID, UTM value, `_gl`, or `visitor`.
  A choice withdrawn during the wait starts it at once, the same way.

`window.SUPLEX_POSTHOG_CONFIG = { startDownload: false }` turns the iframe off.
suplex.sh `/download` records the download as `download_started`
([Download events](#download-events)).

#### Download version

The version is the first valid value of:

1. the link's `data-suplex-version` (download clicks only);
2. `window.SUPLEX_POSTHOG_CONFIG.downloadVersion`, set before the snippet;
3. the version read from `https://suplex.sh/download/version` (the
   `versionUrl` setting);
4. `unknown`.

A valid value matches `^[A-Za-z0-9._-]+$`, has at most 64 characters, and is
not `unknown`. An invalid value falls through to the next one. A plain Framer
paste needs no setting. To pin a version, set it before the snippet:

```html
<script>window.SUPLEX_POSTHOG_CONFIG = { downloadVersion: "1.2.3" };</script>
```

The script requests `/download/version?platform=<platform>` only with granted
consent and no privacy signal, and only when no valid `downloadVersion` is
set. It makes at most one request for each platform in each page load: for the
`/welcome` platform, and for each download link on the page without its own
version. It starts them when the visitor accepts, when PostHog loads, and on
the window `load` event. The request has no query other than `platform`, sends
no credentials, and sends no referrer. A missing `fetch`, a network error, a
non-200 status, bad JSON, or an invalid value leaves the version `unknown`.
A click never waits for a request: it uses the version known at the time of the
click.

`GET https://suplex.sh/download/version?platform=&channel=` takes the same
`platform` and optional `channel` as `/download` and reads the same live
release manifest. It returns `{"version":"1.2.3"}` with
`Access-Control-Allow-Origin: *` and `Cache-Control: public, max-age=300`. An
unknown platform or channel is 404; a missing manifest, or a manifest without a
valid `version:` line, is 502. It sets no cookie, keeps no visitor or
attribution, and records no `download_started` or other event.

#### Links to suplex.sh

With granted consent and no Do Not Track or Global Privacy Control signal, the
script decorates every link and form whose target origin is
`https://suplex.sh`, not only the classified CTAs. It adds the parameters when
the script loads with a stored granted choice, when the visitor accepts, when
PostHog loads, on the window `load` event, after a History API navigation, when
Framer adds a link or form to the page or changes its `href` or `action` (a
`MutationObserver`), and in the capture phase of `click`, `auxclick`,
`contextmenu`, and `submit`. A download link that Framer renders after an
in-page navigation to `/welcome` thus carries them without a click. It
registers the event listeners on `window` with the native `addEventListener`, so they run before Framer's
`document` listeners navigate. A returning visitor with a stored granted choice
does not have to accept again. It adds:

- The click IDs `gclid`, `gbraid`, `wbraid`, `msclkid`, and `fbclid`, and the
  UTM values `utm_source`, `utm_medium`, `utm_campaign`, `utm_term`, and
  `utm_content`, from one stored touch: the last touch when it has a campaign
  value, else the first touch. A referrer-only last touch falls back to the
  first touch.
- `_gl`, from the page URL when links are decorated, or else from the landing
  URL. When neither URL has one, the script asks the Google tag for one, from
  two sources in this order:
  1. `window.google_tag_data.gl.decorate("https://suplex.sh/")`.
  2. `window.google_tag_data.glBridge.decorate(values, "https://suplex.sh/")`,
     which returns the URL with a `_gl` made from `values`. The script makes
     `values` from what the callbacks of the Google tag's linker decorators
     (`google_tag_data.gl.decorators`) return: the values that the Google tag
     itself puts in `_gl`. It keeps only non-empty string and number values,
     and one failing callback does not stop the others. It never reads
     `document.cookie`. With no values, it does not call `glBridge`.

  Both are undocumented Google tag internals that Google can change without
  notice. The script reads only the `_gl` of the result (a URL string, or an
  object with an `href`, in the query or the fragment). It uses the value only
  when it has a payload (`1*<hash>*<payload>`) and at most 512 characters. It
  sends no page URL, page query, or page element to the Google tag. It keeps
  the value in memory and asks again only when it has no value, such as when
  the Google tag was not ready or returned no usable `_gl`. A `_gl` that the
  page URL gets later is used instead. A missing or failing Google tag gives no
  `_gl`. Only the website asks; the suplex.sh configuration changes no link and
  never asks. The script reads `_gl` before a click, never in the click
  handler.
- `visitor`, the visitor's PostHog distinct ID, when it matches
  `^[A-Za-z0-9._:-]{8,64}$`.
- `consent=granted`. `consent.js` also sets the choice when a link opens.

A parameter that the link already has is kept, never replaced. When the choice
is withdrawn, the script removes the parameters it added. Links to other
origins and same-site links get none of them. Without consent, or with a
privacy signal, nothing is stored, the Google tag is not asked for a `_gl`, and
no link gets a click ID, UTM value, `visitor`, or `_gl`. A withdrawn choice
also drops a `_gl` that the Google tag made.

The script keeps the landing URL's touch and `_gl` in memory, never in
storage, until the visitor accepts. Accept stores that touch even when Framer
changed the URL without a reload first. A click ID over 256 characters, or with
a character outside `A-Z`, `a-z`, `0-9`, and `._~-`, is dropped, not cut.

suplex.sh keeps these values for the signup and stores them on a new account
([Suplex accounts](accounts.md#signup-attribution)). The `/download` and
`/start` pages keep `visitor` in a first-party `suplex_visitor` cookie. A later
Suplex account login in the same browser sends `$identify`, which joins this
visitor to the account. See
[Suplex accounts](accounts.md#posthog-identity-bridge). Of the server-side
events of suplex.sh, only `download_started` can carry click IDs
([Download events](#download-events)). The consented suplex.sh page views carry
the same bounded attribution fields as the website ones.

#### Download events

suplex.sh `/download` queues an anonymous `download_started` for each request
without `DNT: 1`: a new random `distinct_id`, `$process_person_profile=false`,
and `$geoip_disable=true`. Its properties are `$lib` (`suplex-web`),
`platform`, `source` (`install_script` or `browser`), the valid UTM values of
that request's query (`utm_source`, `utm_medium`, `utm_campaign`,
`utm_content`, `utm_term`, each 1 to 64 safe characters), and its click IDs
(`gclid`, `gbraid`, `wbraid`, `msclkid`, `fbclid`) only when the query has
`consent=granted` and the request has no `Sec-GPC: 1`. The validation is the
signup attribution's
([`attribution.rs`](../apps/server/src/accounts/hosted/attribution.rs)). The
event never carries `_gl`, `visitor`, the referrer, or the attribution cookie.
A request with `DNT: 1` sends no event.

Only the CTA label, destination hostname, platform, version, safe page fields,
and bounded attribution fields are sent. Destination and referrer query strings
are discarded. Automatic capture is off. Session replay is disabled and has no
switch. Console capture is off. The SDK sends the URL properties
`$current_url`, `$initial_current_url`, and `$session_entry_url`, so PostHog
gets the session entry URL (`$entry_current_url` on the session). `before_send`
reduces each of them to its origin and path, in the event properties, in
`$set`, and in `$set_once`. For example,
`https://getsuplex.ai/welcome?platform=windows-x64&gclid=x#y` is sent as
`https://getsuplex.ai/welcome`. The referrer properties `$referrer`,
`$initial_referrer`, and `$session_entry_referrer` are in `property_denylist`,
so the event properties do not have them. In `$set_once`, `before_send` reduces
`$initial_referrer` to its origin. No query (such as `gclid`) or fragment
remains. The SDK removes `property_denylist` properties before `before_send`
runs, so a URL property in that list is not sent at all. The feature flag
request is off (`advanced_disable_flags`), because it sends the initial URL and
referrer without `before_send`, and this script uses no feature flags.
Browser Do Not Track and Global Privacy Control signals prevent both the SDK and
consent controls from loading. After a visitor accepts or rejects analytics, a
compact **Analytics settings** button remains at the bottom left. It revokes the
saved choice, stops capture, and reopens the Accept/Reject bar. Without
`consent.js` on the page, `window.SuplexAnalytics` still stores the choice and
controls PostHog, but no banner shows.

Every consented CTA click, download click, and `website_download_started` also
emits a local `suplex:conversion` browser event and, by default, pushes the
same allowlisted object, with `event` set to the event name, to
`window.dataLayer`. `window.SUPLEX_POSTHOG_CONFIG = { enableDataLayer: false }`,
set before the snippet, turns off the push. Nothing is pushed without granted
consent or with a privacy signal. This only prepares a consented handoff. The artifact installs no advertising
pixel and must not be extended with one until the actual provider and account or
pixel ID are supplied and approved.

Framer publication and consent-banner wiring are external operations. Verify the
published site in a private browser: reject consent, accept consent, navigate
without a reload, and click each annotated download platform. Then confirm that
PostHog receives only the documented properties. Open a Start link: suplex.sh
shows no banner and the URL has `consent`. Select **Analytics settings** on
suplex.sh, select the other choice, and open the Suplex link on a legal page:
getsuplex.ai uses that choice.
