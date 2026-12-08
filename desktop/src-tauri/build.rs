use std::path::Path;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn main() {
    watch_build_identity();
    emit_build_metadata();
    tauri_build::build()
}

/// Cargo only re-runs this script when something it is told to watch changes.
/// Emitting a single `build.rs` entry left the embedded commit stale after every
/// new commit or working-tree edit, so the inputs that decide the identity are
/// watched explicitly: this crate's sources and UI, the core crate, and git's
/// own bookkeeping (a commit moves a ref, a checkout moves HEAD, staging writes
/// the index).
fn watch_build_identity() {
    println!("cargo:rerun-if-changed=build.rs");
    for path in [
        "src",
        "../ui",
        "../../src",
        "Cargo.toml",
        "../../Cargo.toml",
    ] {
        println!("cargo:rerun-if-changed={path}");
    }

    if let Some(git_dir) = git(&["rev-parse", "--absolute-git-dir"]) {
        for name in ["HEAD", "index", "refs", "packed-refs"] {
            let path = format!("{git_dir}/{name}");
            if Path::new(&path).exists() {
                println!("cargo:rerun-if-changed={path}");
            }
        }
    }
}

/// Record the identity of this build so the running app can say exactly which
/// binary it is: the crate version, the git commit and when it was built.
fn emit_build_metadata() {
    let commit = git(&["rev-parse", "--short=7", "HEAD"])
        .filter(|text| !text.is_empty())
        .map(|text| {
            // A build from a modified tree is not that commit, so say so.
            let dirty = git(&["status", "--porcelain"]).is_some_and(|status| !status.is_empty());
            if dirty { format!("{text}-dirty") } else { text }
        })
        .unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=BLOCKER_GIT_COMMIT={commit}");

    let built_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    println!("cargo:rustc-env=BLOCKER_BUILT_AT={built_at}");
}

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        // Read-only queries must not refresh the index: that write would touch
        // a watched path and re-run this script on every build.
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8(output.stdout).ok()?.trim().to_string())
}
