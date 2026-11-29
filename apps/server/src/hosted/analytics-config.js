// The configuration of framer-attribution.js on the pages that suplex.sh serves. suplex.sh
// sends this file, then framer-attribution.js, as /analytics.js (docs/posthog.md): page views
// only, the consented `visitor` of the URL as identity, no link changes, no download iframe,
// no dataLayer push, and no SDK cookie.
window.SUPLEX_POSTHOG_CONFIG = Object.assign({
  surface: "suplex.sh",
  bootstrapVisitor: true,
  decorateLinks: false,
  captureClicks: false,
  startDownload: false,
  enableDataLayer: false,
  persistence: "localStorage",
}, window.SUPLEX_POSTHOG_CONFIG || {});
