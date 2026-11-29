//! suplex.sh: `/download`, `/download/version`, `/install.sh`, `/install.ps1`, `/bootstrap.sh`, `/terms`, `/privacy`, `/support`,
//! `/consent.js`, `/analytics.js`, and a redirect to the website at getsuplex.ai, a Framer
//! site, with the request query for every other path. The pages are
//! compiled in; nothing is read from disk.

use axum::{
    Router,
    extract::{Query, RawQuery, Request, State},
    http::{HeaderMap, StatusCode, Uri, header},
    middleware::Next,
    response::{Html, IntoResponse, Response},
    routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::accounts::hosted::{Accounts, VISITOR_COOKIE, valid_visitor};
use crate::platform::environment_settings::UpdateChannel;

const WEBSITE: &str = "https://getsuplex.ai/";
const INSTALL_SCRIPT: &str = include_str!("install.sh");
const WINDOWS_INSTALL_SCRIPT: &str = include_str!("install.ps1");
const BOOTSTRAP_SCRIPT: &str = include_str!("bootstrap.sh");
const TERMS_PAGE: &str = include_str!("legal/terms.html");
const PRIVACY_PAGE: &str = include_str!("legal/privacy.html");
const SUPPORT_PAGE: &str = include_str!("legal/support.html");
/// The analytics consent banner and its cross-site `consent` parameter, for
/// suplex.sh and getsuplex.ai both (docs/posthog.md).
const CONSENT_SCRIPT: &str = include_str!("consent.js");
/// The website PostHog snippet, which suplex.sh pages load as `/analytics.js`
/// after `analytics-config.js` (docs/posthog.md).
const ANALYTICS_SCRIPT: &str = include_str!("framer-attribution.js");
const ANALYTICS_CONFIG: &str = include_str!("analytics-config.js");

fn javascript(text: String) -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=300"),
        ],
        text,
    )
        .into_response()
}

/// The release feed directory, its manifest, and its formats. The first
/// format is the default download.
fn feed(platform: &str) -> Option<(&'static str, &'static str, &'static [&'static str])> {
    Some(match platform {
        "macos-arm64" => ("mac/arm64", "latest-mac.yml", &["dmg", "zip"]),
        "macos-x64" => ("mac/x64", "latest-mac.yml", &["dmg", "zip"]),
        "linux-arm64" => ("linux/arm64", "latest-linux.yml", &["tar.gz"]),
        "linux-x64" => ("linux/x64", "latest-linux.yml", &["tar.gz"]),
        "linux-desktop-arm64" => ("linux/arm64", "latest-linux-desktop.yml", &["deb", "rpm"]),
        "linux-desktop-x64" => ("linux/x64", "latest-linux-desktop.yml", &["deb", "rpm"]),
        "windows-x64" => ("windows/x64", "latest-windows.yml", &["exe"]),
        "windows-arm64" => ("windows/arm64", "latest-windows.yml", &["exe"]),
        // suplex-bootstrap, the cloud server wizard (scripts/build-bootstrap.sh).
        "bootstrap-macos-arm64" => ("bootstrap/macos-arm64", "latest.yml", &["tar.gz"]),
        "bootstrap-macos-x64" => ("bootstrap/macos-x64", "latest.yml", &["tar.gz"]),
        "bootstrap-linux-arm64" => ("bootstrap/linux-arm64", "latest.yml", &["tar.gz"]),
        "bootstrap-linux-x64" => ("bootstrap/linux-x64", "latest.yml", &["tar.gz"]),
        _ => return None,
    })
}

#[derive(Deserialize)]
struct DownloadQuery {
    platform: Option<String>,
    format: Option<String>,
    visitor: Option<String>,
    /// `stable` (default) or `dev`: the release channel's feed folder.
    channel: Option<String>,
}

/// Redirects to the file named in the live release manifest, so the link
/// follows each release.
// Reads the manifest on every download; cache it for a minute if
// download volume grows.
async fn download(
    State(accounts): State<Accounts>,
    Query(query): Query<DownloadQuery>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let platform = query.platform.as_deref().unwrap_or("macos-arm64");
    let Some((directory, manifest, formats)) = feed(platform) else {
        return (StatusCode::NOT_FOUND, "Unknown platform.").into_response();
    };
    let format = query.format.as_deref().unwrap_or(formats[0]);
    if !formats.contains(&format) {
        return (StatusCode::NOT_FOUND, "Unknown format.").into_response();
    }
    let channel = match release_channel(query.channel.as_deref()) {
        Ok(channel) => channel,
        Err(failure) => return failure.into_response(),
    };
    let (base, text) = match live_manifest(&accounts, channel, directory, manifest).await {
        Ok(found) => found,
        Err(failure) => return failure.into_response(),
    };
    let file = regex::Regex::new(&format!(r"url:\s*(\S+\.{})", regex::escape(format)))
        .ok()
        .and_then(|pattern| pattern.captures(&text))
        .and_then(|captures| captures.get(1))
        .map(|file| file.as_str())
        .filter(|file| !file.contains('/') && !file.contains(".."));
    let Some(file) = file else {
        return (
            StatusCode::BAD_GATEWAY,
            format!("No {format} in the latest release."),
        )
            .into_response();
    };
    let mut response = (
        StatusCode::FOUND,
        [(header::LOCATION, format!("{base}{file}"))],
    )
        .into_response();
    if headers.get("dnt").is_some_and(|value| value == "1") {
        return response;
    }
    remember_visitor(&accounts, &headers, query.visitor.as_deref(), &mut response);
    crate::accounts::hosted::attribution::remember(
        &accounts.hosted.config.origin,
        &headers,
        uri.query(),
        &mut response,
    );
    // Anonymous: a fresh id and no person profile (docs/telemetry.md).
    let source = headers
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|agent| agent.starts_with("curl/") || agent.contains("PowerShell/"));
    let mut properties = serde_json::Map::from_iter([
        ("$lib".to_owned(), json!("suplex-web")),
        ("$process_person_profile".to_owned(), json!(false)),
        ("$geoip_disable".to_owned(), json!(true)),
        ("platform".to_owned(), json!(platform)),
        (
            "source".to_owned(),
            json!(if source { "install_script" } else { "browser" }),
        ),
    ]);
    // The valid UTM values of this request's query, and its click IDs only
    // with `consent=granted` and no privacy signal (docs/posthog.md).
    let campaign = crate::accounts::hosted::attribution::Attribution::observe(
        uri.query(),
        None,
        None,
        crate::accounts::hosted::attribution::click_ids_allowed(&headers, uri.query()),
    );
    properties.extend(campaign.properties_with_click_ids());
    let tracked = accounts.hosted.query(|db| {
        accounts.track(
            db,
            "download_started",
            &uuid::Uuid::new_v4().to_string(),
            serde_json::Value::Object(properties),
        )
    });
    if tracked.is_err() {
        eprintln!("site: download_started enqueue failed");
    }
    response
}

/// A plain-text failure from a release feed route.
type Failure = (StatusCode, &'static str);

/// `stable` when no channel is given; an unknown channel is a 404.
fn release_channel(channel: Option<&str>) -> Result<UpdateChannel, Failure> {
    match channel.map(UpdateChannel::parse) {
        None => Ok(UpdateChannel::Stable),
        Some(Some(channel)) => Ok(channel),
        Some(None) => Err((StatusCode::NOT_FOUND, "Unknown channel.")),
    }
}

/// The release feed folder URL and the text of its live manifest. A missing
/// manifest is a 502.
async fn live_manifest(
    accounts: &Accounts,
    channel: UpdateChannel,
    directory: &str,
    manifest: &str,
) -> Result<(String, String), Failure> {
    let base = format!("{}/{channel}/{directory}/", accounts.endpoints.downloads);
    let text = match accounts.http.get(format!("{base}{manifest}")).send().await {
        Ok(response) if response.status().is_success() => response.text().await.ok(),
        _ => None,
    };
    match text {
        Some(text) => Ok((base, text)),
        None => Err((StatusCode::BAD_GATEWAY, "No release is published.")),
    }
}

/// The `version:` line of a release manifest, when it is a plain version.
fn manifest_version(text: &str) -> Option<&str> {
    regex::Regex::new(r"(?m)^version:[ \t]*([A-Za-z0-9._-]{1,64})[ \t]*\r?$")
        .ok()?
        .captures(text)?
        .get(1)
        .map(|version| version.as_str())
}

#[derive(Deserialize)]
struct VersionQuery {
    platform: Option<String>,
    channel: Option<String>,
}

#[derive(Serialize)]
struct ReleaseVersion {
    version: String,
}

/// The version in the live release manifest, for the website's download
/// events (docs/posthog.md). The data is public, so any origin can read it.
/// It sets no cookie, keeps no attribution, and counts nothing.
async fn download_version(
    State(accounts): State<Accounts>,
    Query(query): Query<VersionQuery>,
) -> Response {
    let mut response = release_version(&accounts, &query).await;
    response.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        header::HeaderValue::from_static("*"),
    );
    response
}

async fn release_version(accounts: &Accounts, query: &VersionQuery) -> Response {
    let platform = query.platform.as_deref().unwrap_or("macos-arm64");
    let Some((directory, manifest, _)) = feed(platform) else {
        return (StatusCode::NOT_FOUND, "Unknown platform.").into_response();
    };
    let channel = match release_channel(query.channel.as_deref()) {
        Ok(channel) => channel,
        Err(failure) => return failure.into_response(),
    };
    let text = match live_manifest(accounts, channel, directory, manifest).await {
        Ok((_, text)) => text,
        Err(failure) => return failure.into_response(),
    };
    let Some(version) = manifest_version(&text) else {
        return (StatusCode::BAD_GATEWAY, "No version in the latest release.").into_response();
    };
    (
        [(header::CACHE_CONTROL, "public, max-age=300")],
        axum::Json(ReleaseVersion {
            version: version.to_owned(),
        }),
    )
        .into_response()
}

/// Keeps a valid website visitor id in a first-party cookie for a year, so a
/// later login joins the visitor to the account. `DNT: 1` keeps nothing.
pub fn remember_visitor(
    accounts: &Accounts,
    headers: &HeaderMap,
    visitor: Option<&str>,
    response: &mut Response,
) {
    if headers.get("dnt").is_some_and(|value| value == "1") {
        return;
    }
    let Some(visitor) = visitor.filter(|visitor| valid_visitor(visitor)) else {
        return;
    };
    let secure = if accounts.hosted.config.origin.starts_with("https:") {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!(
        "{VISITOR_COOKIE}={visitor}; Max-Age=31536000; Path=/; HttpOnly; SameSite=Lax{secure}"
    );
    if let Ok(cookie) = cookie.parse() {
        response.headers_mut().append(header::SET_COOKIE, cookie);
    }
}

fn script(text: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=300"),
        ],
        text,
    )
        .into_response()
}

/// Forwards the query unchanged, so ad click ids, `utm_*`, `visitor`, and
/// `_gl` reach the website. Each pair keeps its order and encoding. A
/// `consent` pair stays only when it is `denied`, or `granted` without
/// `Sec-GPC: 1`, so the website shows the choice made here.
async fn website(RawQuery(raw): RawQuery, headers: HeaderMap) -> Response {
    let gpc = headers.get("sec-gpc").is_some_and(|value| value == "1");
    let raw = raw.unwrap_or_default();
    let query = raw
        .split('&')
        .filter(|pair| {
            let Some((key, value)) = url::form_urlencoded::parse(pair.as_bytes()).next() else {
                return false;
            };
            key != "consent" || value == "denied" || (value == "granted" && !gpc)
        })
        .collect::<Vec<_>>()
        .join("&");
    let location = if query.is_empty() {
        WEBSITE.to_owned()
    } else {
        format!("{WEBSITE}?{query}")
    };
    (StatusCode::FOUND, [(header::LOCATION, location)]).into_response()
}

/// `www.` hosts redirect to `BILLING_PUBLIC_ORIGIN`, never to the request
/// host. Other hosts are served without a redirect.
pub async fn redirect_www(State(origin): State<String>, request: Request, next: Next) -> Response {
    let www = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|host| host.starts_with("www."));
    if !www {
        return next.run(request).await;
    }
    let path = request
        .uri()
        .path_and_query()
        .map_or("/", |path| path.as_str());
    (
        StatusCode::MOVED_PERMANENTLY,
        [(header::LOCATION, format!("{origin}{path}"))],
    )
        .into_response()
}

pub fn router(accounts: Accounts) -> Router {
    Router::new()
        .route("/download", get(download))
        .route("/download/version", get(download_version))
        .route("/install.sh", get(|| async { script(INSTALL_SCRIPT) }))
        .route("/bootstrap.sh", get(|| async { script(BOOTSTRAP_SCRIPT) }))
        .route(
            "/install.ps1",
            get(|| async { script(WINDOWS_INSTALL_SCRIPT) }),
        )
        .route("/terms", get(|| async { Html(TERMS_PAGE) }))
        .route("/privacy", get(|| async { Html(PRIVACY_PAGE) }))
        .route("/support", get(|| async { Html(SUPPORT_PAGE) }))
        .route(
            "/consent.js",
            get(|| async {
                (
                    [
                        (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
                        (header::CACHE_CONTROL, "public, max-age=300"),
                    ],
                    CONSENT_SCRIPT,
                )
                    .into_response()
            }),
        )
        .route(
            "/analytics.js",
            get(|| async { javascript(format!("{ANALYTICS_CONFIG}{ANALYTICS_SCRIPT}")) }),
        )
        .fallback(website)
        .with_state(accounts)
}

#[cfg(test)]
include!("../../tests/accounts/site.rs");
