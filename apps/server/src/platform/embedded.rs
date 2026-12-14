pub struct EmbeddedFile {
    pub name: &'static str,
    pub bytes: &'static [u8],
}

include!(concat!(env!("OUT_DIR"), "/embedded.rs"));

fn lookup(files: &[EmbeddedFile], name: &str) -> Option<&'static [u8]> {
    files
        .iter()
        .find(|asset| asset.name == name)
        .map(|asset| asset.bytes)
}

pub fn frontend_asset(name: &str) -> Option<&'static [u8]> {
    lookup(FRONTEND, name)
}

pub fn is_frontend_entry(name: &str, ext: &str) -> bool {
    let Some(rest) = name.strip_prefix("suplex-ui-") else {
        return false;
    };
    let Some(hash) = rest.strip_suffix(ext) else {
        return false;
    };
    !hash.is_empty()
        && hash
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn find_entry(files: &[EmbeddedFile], ext: &str) -> Option<&'static str> {
    files
        .iter()
        .find(|asset| is_frontend_entry(asset.name, ext))
        .map(|asset| asset.name)
}

pub fn frontend_entry(ext: &str) -> Option<&'static str> {
    find_entry(FRONTEND, ext)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_migrations_contain_sql() {
        assert!(!MIGRATIONS.is_empty());
        assert!(
            MIGRATIONS
                .iter()
                .all(|migration| migration.name.ends_with(".sql") && !migration.bytes.is_empty())
        );
    }

    #[test]
    fn frontend_asset_lookup_returns_matching_bytes_and_none_for_unknown() {
        const FIXTURES: &[EmbeddedFile] = &[
            EmbeddedFile {
                name: "suplex-ui-Ab12_cD3.js",
                bytes: b"export {};",
            },
            EmbeddedFile {
                name: "suplex-ui-Ef45-gH6.css",
                bytes: b"body{}",
            },
        ];
        assert_eq!(find_entry(FIXTURES, ".js"), Some("suplex-ui-Ab12_cD3.js"));
        assert_eq!(find_entry(FIXTURES, ".css"), Some("suplex-ui-Ef45-gH6.css"));
        assert_eq!(
            lookup(FIXTURES, "suplex-ui-Ab12_cD3.js"),
            Some(&b"export {};"[..])
        );
        assert_eq!(
            lookup(FIXTURES, "suplex-ui-Ef45-gH6.css"),
            Some(&b"body{}"[..])
        );
        assert_eq!(lookup(FIXTURES, "missing.js"), None);
        assert!(!is_frontend_entry("suplex-ui.js", ".js"));
        assert!(!is_frontend_entry("suplex-ui-.js", ".js"));
        assert!(!is_frontend_entry("chunk-Ab12.js", ".js"));
        if !FRONTEND.is_empty() {
            let js = frontend_entry(".js").expect("embedded JS entry");
            let css = frontend_entry(".css").expect("embedded CSS entry");
            assert!(!frontend_asset(js).unwrap().is_empty());
            assert!(!frontend_asset(css).unwrap().is_empty());
        }
    }
}
