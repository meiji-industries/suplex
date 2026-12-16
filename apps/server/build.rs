use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

fn files(root: &Path, suffix: Option<&str>) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for entry in entries {
        let path = entry.expect("read bundle entry").path();
        if path.is_dir() {
            paths.extend(files(&path, suffix));
        } else if suffix
            .is_none_or(|extension| path.extension().is_some_and(|actual| actual == extension))
        {
            paths.push(path);
        }
    }
    paths.sort();
    paths
}

fn embedded_files(root: &Path, suffix: Option<&str>) -> String {
    println!("cargo:rerun-if-changed={}", root.display());
    let mut entries = String::new();
    for path in files(root, suffix) {
        println!("cargo:rerun-if-changed={}", path.display());
        let name = path
            .strip_prefix(root)
            .expect("bundle file under root")
            .to_str()
            .expect("UTF-8 bundle filename");
        let absolute = path.canonicalize().expect("bundle file exists");
        entries.push_str(&format!(
            "EmbeddedFile {{ name: {name:?}, bytes: include_bytes!({:?}) }},\n",
            absolute.to_str().expect("UTF-8 bundle path")
        ));
    }
    entries
}

fn git(manifest: &Path, args: &[&str]) -> Option<String> {
    Command::new("git")
        .args(args)
        .current_dir(manifest)
        .output()
        .ok()
        .filter(|result| result.status.success())
        .and_then(|result| String::from_utf8(result.stdout).ok())
        .map(|value| value.trim().to_owned())
}

fn main() {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("Cargo manifest directory"));
    let migrations = embedded_files(&manifest.join("migrations"), Some("sql"));
    println!("cargo:rerun-if-env-changed=SUPLEX_DEV_EMBED_FRONTEND");
    // Release builds always embed the frontend bundle. Debug builds skip embedding by default
    // so dev, lint, and test commands share one build and serve apps/web/dist from disk or Vite;
    // set SUPLEX_DEV_EMBED_FRONTEND=1 to embed in debug builds.
    let embed_frontend = env::var("PROFILE").as_deref() == Ok("release")
        || env::var("SUPLEX_DEV_EMBED_FRONTEND").as_deref() == Ok("1");
    let frontend = if embed_frontend {
        embedded_files(&manifest.join("../web/dist"), None)
    } else {
        String::new()
    };
    if env::var("PROFILE").as_deref() == Ok("release") {
        let dist = manifest.join("../web/dist");
        for ext in [".js", ".css"] {
            let matches: Vec<_> = files(&dist, None)
                .into_iter()
                .filter(|path| {
                    path.parent() == Some(dist.as_path())
                        && path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .and_then(|name| name.strip_prefix("suplex-ui-"))
                            .and_then(|rest| rest.strip_suffix(ext))
                            .is_some_and(|hash| {
                                !hash.is_empty()
                                    && hash.bytes().all(|byte| {
                                        byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
                                    })
                            })
                })
                .collect();
            assert_eq!(
                matches.len(),
                1,
                "Expected exactly one frontend suplex-ui-*{ext} entry in {}; found {}; run pnpm --filter suplex-web build",
                dist.display(),
                matches.len(),
            );
        }
    }
    let output = format!(
        "pub static MIGRATIONS: &[EmbeddedFile] = &[{migrations}];\npub static FRONTEND: &[EmbeddedFile] = &[{frontend}];\n"
    );
    let embedded_path =
        PathBuf::from(env::var("OUT_DIR").expect("Cargo output directory")).join("embedded.rs");
    if fs::read_to_string(&embedded_path).ok().as_deref() != Some(output.as_str()) {
        fs::write(&embedded_path, output).expect("write bundle index");
    }

    let revision = git(&manifest, &["rev-parse", "HEAD"]).unwrap_or_else(|| "unknown".to_owned());
    println!("cargo:rustc-env=SUPLEX_REVISION={revision}");
    // Cargo treats a watched path that does not exist as always changed, and Git keeps a
    // packed branch out of refs/heads. The reflog records every move of HEAD.
    let branch = git(&manifest, &["symbolic-ref", "--quiet", "HEAD"]);
    for name in ["HEAD", "logs/HEAD"].into_iter().chain(branch.as_deref()) {
        if let Some(path) = git(&manifest, &["rev-parse", "--git-path", name])
            && manifest.join(&path).exists()
        {
            println!("cargo:rerun-if-changed={path}");
        }
    }
}
