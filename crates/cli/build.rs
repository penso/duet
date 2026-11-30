//! Records the git commit `duet --version` reports.
//!
//! Release builds can set `DUET_GIT_COMMIT` instead; builds outside a git
//! checkout (a crates.io tarball) report `unknown`.

use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// Watch a git file for changes, if it exists: cargo reruns the script on
/// every build for a missing one.
fn watch(name: &str) {
    if let Some(path) = git(&["rev-parse", "--git-path", name])
        && std::path::Path::new(&path).exists()
    {
        println!("cargo:rerun-if-changed={path}");
    }
}

fn main() {
    println!("cargo:rerun-if-env-changed=DUET_GIT_COMMIT");
    // Rebuild when HEAD moves: a checkout or a new commit on the branch.
    watch("HEAD");
    watch("packed-refs");
    if let Some(reference) = git(&["symbolic-ref", "-q", "HEAD"]) {
        watch(&reference);
    }
    let commit = std::env::var("DUET_GIT_COMMIT")
        .ok()
        .filter(|commit| !commit.is_empty())
        .or_else(|| git(&["rev-parse", "--short=12", "HEAD"]))
        .unwrap_or_else(|| "unknown".to_owned());
    println!("cargo:rustc-env=DUET_GIT_COMMIT={commit}");
}
