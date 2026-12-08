use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn main() {
    emit_build_metadata();
    tauri_build::build()
}

/// Record the identity of this build so the running app can say exactly which
/// binary it is: the crate version, the git commit and when it was built.
fn emit_build_metadata() {
    println!("cargo:rerun-if-changed=build.rs");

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
    let output = Command::new("git").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8(output.stdout).ok()?.trim().to_string())
}
