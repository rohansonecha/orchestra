//! Bakes the git commit orchestra was built from into ORCHESTRA_GIT_COMMIT,
//! for `orchestra version` and /report. A missing git never fails the build.

use std::path::PathBuf;
use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn absolute(p: &str) -> PathBuf {
    let p = PathBuf::from(p);
    if p.is_absolute() {
        return p;
    }
    match std::env::var("CARGO_MANIFEST_DIR") {
        Ok(dir) => PathBuf::from(dir).join(p),
        Err(_) => p,
    }
}

fn main() {
    let mut commit = git(&["rev-parse", "--short=12", "HEAD"]).unwrap_or_else(|| "unknown".into());
    if git(&["status", "--porcelain", "--untracked-files=no"]).is_some_and(|s| !s.is_empty()) {
        commit.push_str("-dirty");
    }
    println!("cargo:rustc-env=ORCHESTRA_GIT_COMMIT={commit}");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src");
    if let Some(d) = git(&["rev-parse", "--git-dir"]) {
        let d = absolute(&d);
        println!("cargo:rerun-if-changed={}", d.join("HEAD").display());
        println!("cargo:rerun-if-changed={}", d.join("index").display());
    }
    if let Some(c) = git(&["rev-parse", "--git-common-dir"]) {
        let c = absolute(&c);
        println!("cargo:rerun-if-changed={}", c.join("refs/heads").display());
        println!("cargo:rerun-if-changed={}", c.join("packed-refs").display());
    }
}
