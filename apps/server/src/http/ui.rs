use std::path::Path;

use super::entry_asset_path;

fn page_template() -> &'static str {
    r##"<!doctype html>
<html lang="en">
  <head>
    <meta charset="utf-8">
    <meta name="viewport" content="width=device-width, initial-scale=1">
    <meta name="theme-color" content="#ffffff">
    <link rel="manifest" href="/manifest.webmanifest">
    <link rel="apple-touch-icon" href="/apple-touch-icon.png">
    <style>html { background: #ffffff; } html.dark { background: #0a0a0a; } .suplex-boot { position: fixed; inset: 0; display: grid; place-items: center; opacity: 0; animation: suplex-boot-in 200ms 400ms forwards; } .suplex-boot span { width: 20px; height: 20px; border: 2px solid #e5e5e5; border-top-color: #737373; border-radius: 50%; animation: suplex-boot-spin 700ms linear infinite; } html.dark .suplex-boot span { border-color: #262626; border-top-color: #a3a3a3; } @keyframes suplex-boot-in { to { opacity: 1; } } @keyframes suplex-boot-spin { to { transform: rotate(360deg); } } @media (prefers-reduced-motion: reduce) { .suplex-boot span { animation-duration: 2s; } }</style>
    <script>(() => { let saved = null; try { saved = localStorage.getItem("suplex.theme"); } catch {} const dark = saved === "dark" || saved !== "light" && matchMedia("(prefers-color-scheme: dark)").matches; const root = document.documentElement; root.classList.toggle("dark", dark); root.style.colorScheme = dark ? "dark" : "light"; document.querySelector('meta[name="theme-color"]').content = dark ? "#0a0a0a" : "#ffffff"; })();</script>
    <title>Suplex · Sign in</title>
    <link rel="stylesheet" href="/assets/suplex-ui.css">
  </head>
  <body>
    <div id="suplex-app"><div class="suplex-boot" role="status" aria-label="Suplex loads the app"><span></span></div></div>
    <noscript>Suplex requires JavaScript.</noscript>
    <script>window.__SUPLEX_VIEW__ = "auth";</script>
    <script type="module" src="/assets/suplex-ui.js"></script>
  </body>
</html>"##
}

pub fn auth_page(dev_assets_dir: Option<&Path>, current_build: Option<&str>) -> String {
    render_page(
        page_template(),
        std::env::var("SUPLEX_FRONTEND_DEV_URL").ok().as_deref(),
        dev_assets_dir,
        current_build,
    )
}

/// The port of a valid loopback Vite development URL.
fn development_port(dev_url: Option<&str>) -> Option<u16> {
    dev_url
        .and_then(|value| url::Url::parse(value).ok())
        .filter(|url| {
            url.scheme() == "http"
                && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
                && url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none()
        })
        .map(|url| url.port_or_known_default().unwrap_or(80))
}

/// Vite's development stylesheets name their fonts as root-relative paths (`/fonts/...` under `apps/web`, `/@fs/...`
/// for dependencies), which the browser resolves on this host. Send them to Vite on the host the browser used; the
/// scheme stays the page's.
pub fn development_source(
    dev_url: Option<&str>,
    host: &str,
    path_and_query: &str,
) -> Option<String> {
    let port = development_port(dev_url)?;
    if !["/fonts/", "/@fs/"]
        .iter()
        .any(|prefix| path_and_query.starts_with(prefix))
    {
        return None;
    }
    let hostname = match host.rsplit_once(':') {
        Some((name, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => name,
        _ => host,
    };
    (!hostname.is_empty()).then(|| format!("//{hostname}:{port}{path_and_query}"))
}

fn render_page(
    html: &str,
    dev_url: Option<&str>,
    dev_assets_dir: Option<&Path>,
    current_build: Option<&str>,
) -> String {
    let html = if development_port(dev_url).is_some() {
        development_html(html, dev_url)
    } else {
        let css_path = entry_asset_path(dev_assets_dir, ".css");
        let js_path = entry_asset_path(dev_assets_dir, ".js");
        html.replacen(
            "<link rel=\"stylesheet\" href=\"/assets/suplex-ui.css\">",
            &format!("<link rel=\"stylesheet\" href=\"{css_path}\">"),
            1,
        )
        .replacen(
            "<script type=\"module\" src=\"/assets/suplex-ui.js\"></script>",
            &format!("<script type=\"module\" src=\"{js_path}\"></script>"),
            1,
        )
    };
    let Some(build) = current_build.filter(|value| !value.is_empty()) else {
        return html;
    };
    let Ok(serialized) = serde_json::to_string(build) else {
        return html;
    };
    html.replacen(
        "<script>window.__SUPLEX_VIEW__ = \"auth\";</script>",
        &format!(
            "<script>window.__SUPLEX_VIEW__ = \"auth\";</script>\n    <script>window.__SUPLEX_BUILD__ = {serialized};</script>"
        ),
        1,
    )
}

fn development_html(html: &str, dev_url: Option<&str>) -> String {
    // Resolve Vite on the host the browser used, so remote access (such as Tailscale) reaches it.
    let Some(port) = development_port(dev_url) else {
        return html.to_owned();
    };
    html.replace(
        "    <link rel=\"stylesheet\" href=\"/assets/suplex-ui.css\">\n",
        "",
    )
    .replace(
        "<script type=\"module\" src=\"/assets/suplex-ui.js\"></script>",
        &format!(
            r#"<script type="module">
const origin = `${{location.protocol}}//${{location.hostname}}:{port}`;
const {{ default: RefreshRuntime }} = await import(`${{origin}}/@react-refresh`);
RefreshRuntime.injectIntoGlobalHook(window);
window.$RefreshReg$ = () => {{}};
window.$RefreshSig$ = () => (type) => type;
window.__vite_plugin_react_preamble_installed__ = true;
await import(`${{origin}}/@vite/client`);
await import(`${{origin}}/main.tsx`);
</script>"#
        ),
    )
}

pub fn application_page(
    view: &str,
    dev_assets_dir: Option<&Path>,
    current_build: Option<&str>,
) -> String {
    let title = match view {
        "auth" => "Sign in",
        "account-login" => "Log in",
        "oauth-consent" => "Approve connection",
        "admin" => "Administration",
        "projects" => "Projects",
        "project-prompts" => "Project prompts",
        "project-templates" => "Project templates",
        "today" => "Today",
        "tasks" => "Tasks",
        "board" => "Board",
        "timeline" => "Timeline",
        "moves" => "Moves",
        "analytics" => "Analytics",
        "profile" => "Profile",
        "billing" => "Billing",
        "setup" => "Set up",
        "onboarding" => "Onboarding",
        "health" => "Host health",
        "licenses" => "Licenses",
        _ => "Company settings",
    };
    auth_page(dev_assets_dir, current_build)
        .replacen(
            "<title>Suplex · Sign in</title>",
            &format!("<title>Suplex · {title}</title>"),
            1,
        )
        .replacen(
            "window.__SUPLEX_VIEW__ = \"auth\";",
            &format!("window.__SUPLEX_VIEW__ = \"{view}\";"),
            1,
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_is_applied_before_assets_and_boot_status_survives_until_react_loads() {
        for view in ["tasks", "health"] {
            let html = application_page(view, None, Some("1.18.0"));
            let bootstrap = html.find("localStorage.getItem(\"suplex.theme\")").unwrap();
            for asset in [
                entry_asset_path(None, ".css"),
                entry_asset_path(None, ".js"),
            ] {
                assert!(bootstrap < html.find(&asset).unwrap());
            }
            assert!(html.contains(r#"window.__SUPLEX_BUILD__ = "1.18.0";"#));
            assert!(html.contains(
                "const root = document.documentElement; root.classList.toggle(\"dark\", dark)"
            ));
            assert!(html.contains("content = dark ? \"#0a0a0a\" : \"#ffffff\""));
            assert_eq!(html.matches("root.classList.toggle").count(), 1);
            assert!(html.contains("<div id=\"suplex-app\"><div class=\"suplex-boot\" role=\"status\" aria-label=\"Suplex loads the app\"><span></span></div></div>"));
        }
    }

    #[test]
    fn built_entry_assets_use_vite_hashed_filenames_and_embed_build_identity() {
        let directory = std::env::temp_dir().join(format!(
            "suplex-ui-hash-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("suplex-ui-Ab12_cD3.js"), b"first js").unwrap();
        std::fs::write(directory.join("suplex-ui-Ef45-gH6.css"), b"first css").unwrap();
        let first = render_page(page_template(), None, Some(&directory), Some("1.18.0"));
        assert!(first.contains(r#"src="/assets/suplex-ui-Ab12_cD3.js""#));
        assert!(first.contains(r#"href="/assets/suplex-ui-Ef45-gH6.css""#));
        assert!(first.contains(r#"window.__SUPLEX_BUILD__ = "1.18.0";"#));

        std::fs::remove_file(directory.join("suplex-ui-Ab12_cD3.js")).unwrap();
        std::fs::write(directory.join("suplex-ui-Ij78_kL9.js"), b"second js").unwrap();
        let second = render_page(page_template(), None, Some(&directory), Some("1.19.0"));
        assert!(second.contains(r#"src="/assets/suplex-ui-Ij78_kL9.js""#));
        assert!(second.contains(r#"href="/assets/suplex-ui-Ef45-gH6.css""#));
        assert!(second.contains(r#"window.__SUPLEX_BUILD__ = "1.19.0";"#));
        assert_ne!(first, second);

        let dev = render_page(
            page_template(),
            Some("http://127.0.0.1:55013"),
            Some(&directory),
            Some("1.19.0"),
        );
        assert!(!dev.contains("/assets/suplex-ui"));
        assert!(dev.contains("${origin}/main.tsx"));
        assert!(dev.contains(r#"window.__SUPLEX_BUILD__ = "1.19.0";"#));
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn development_source_files_are_sent_to_vite_on_the_page_host() {
        let dev = Some("http://127.0.0.1:55013");
        assert_eq!(
            development_source(dev, "mac.tail1.ts.net:55012", "/fonts/Geist.woff2?v=1"),
            Some("//mac.tail1.ts.net:55013/fonts/Geist.woff2?v=1".into())
        );
        assert_eq!(
            development_source(dev, "[::1]:55012", "/@fs/repo/node_modules/a.woff2"),
            Some("//[::1]:55013/@fs/repo/node_modules/a.woff2".into())
        );
        assert_eq!(
            development_source(dev, "127.0.0.1:55012", "/api/fonts/x"),
            None
        );
        assert_eq!(
            development_source(None, "127.0.0.1:55012", "/fonts/a.woff2"),
            None
        );
    }

    #[test]
    fn development_page_loads_vite_and_react_refresh_from_the_page_host() {
        let html = development_html(page_template(), Some("http://127.0.0.1:55013"));
        assert!(html.contains("${location.hostname}:55013`"));
        assert!(html.contains("${origin}/@vite/client"));
        assert!(html.contains("${origin}/main.tsx"));
        assert!(html.contains("__vite_plugin_react_preamble_installed__"));
        assert!(!html.contains("/assets/suplex-ui"));
        for invalid in [
            "https://example.com",
            "http://localhost:1234/injected",
            "http://user@localhost:1234",
            "bad",
        ] {
            assert_eq!(
                development_html(page_template(), Some(invalid)),
                page_template()
            );
        }
        assert_eq!(development_html(page_template(), None), page_template());
    }

    #[test]
    fn pages_link_the_install_manifest_and_touch_icon() {
        let html = application_page("tasks", None, None);
        assert!(html.contains("    <link rel=\"manifest\" href=\"/manifest.webmanifest\">\n"));
        assert!(
            html.contains("    <link rel=\"apple-touch-icon\" href=\"/apple-touch-icon.png\">\n")
        );
    }

    #[test]
    fn analytics_page_has_its_initial_document_title() {
        assert!(
            application_page("analytics", None, None)
                .contains("<title>Suplex · Analytics</title>")
        );
    }
}
