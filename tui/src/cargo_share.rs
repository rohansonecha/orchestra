// cargo_share.rs — the worktrees of a repo share compiled dependencies.
//
// Shared: `<repo>/.orchestra/cargo-shared` is the build dir of every
// orchestra worktree, so a dependency is compiled once. The folder is set in
// `<repo>/.orchestra/.cargo/config.toml`, which cargo reads in every folder
// below it; a copy of the repo elsewhere, built from the same session, keeps
// its own `target`.
//
// Not shared: the workspace's own crates. Cargo names their outputs by their
// path inside the workspace, the same in every worktree, so one worktree
// would run another's code. Each session therefore exports its worktree's key,
// which changes those names. It takes two:
//   - RUSTC_WORKSPACE_WRAPPER, by a path that names the worktree: used by
//     test, build and --release. Clippy puts its own wrapper in its place;
//   - the dev profile's codegen-units, a number from the worktree's path: used
//     by clippy too. The config file sets one value for all dependencies, so
//     those stay shared.
//
// The guard (`build.rustc-wrapper`) fails the build of a worktree's crate that
// has neither key: a loud failure instead of a test run on the wrong code.

use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::session::sq;
use crate::worktree;

/// The build dir a repo's worktrees share, below the repo.
pub const DIR: &str = ".orchestra/cargo-shared";
/// The one before it: its outputs have no worktree key.
pub const OLD_DIR: &str = ".orchestra/cargo-build";

const WRAPPER: &str = include_str!("../templates/rustc-wrapper.sh");

/// The worktree's number for codegen-units: FNV-1a of its path, kept in a
/// range no one sets by hand.
fn key(worktree: &Path) -> u64 {
    let hash = worktree
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
            (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
        });
    1_000_000_000 + hash % 1_000_000_000
}

fn config(repo: &Path) -> String {
    // A JSON string is a valid TOML string.
    let quoted = |rel: &str| {
        serde_json::to_string(&repo.join(rel).to_string_lossy()).expect("a string is valid JSON")
    };
    format!(
        "\
# Written by orchestra: worktrees share compiled dependencies (see README).
[build]
build-dir = {}
rustc-wrapper = {}

# The same for every worktree, so dependencies are compiled once.
[profile.dev.package.\"*\"]
codegen-units = 256
",
        quoted(DIR),
        quoted(".orchestra/rustc-wrapper"),
    )
}

/// Write the files the shared build needs. The wrapper comes first: the
/// config names it.
pub fn write_setup(repo: &Path) -> io::Result<()> {
    let dir = repo.join(".orchestra");
    write_file(&dir.join("rustc-wrapper"), WRAPPER, 0o755)?;
    write_file(&dir.join(".cargo/config.toml"), &config(repo), 0o644)
}

/// Replace `path` in one step, since a build may be reading it; leave it
/// alone when it is already right.
fn write_file(path: &Path, content: &str, mode: u32) -> io::Result<()> {
    if std::fs::read_to_string(path).is_ok_and(|c| c == content) {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, content)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))?;
    std::fs::rename(&tmp, path)
}

/// Shell line with the key of the orchestra worktree `dir` is in; None
/// outside one. The wrapper's path keeps its `/../..`: cargo hashes the text,
/// so it differs per worktree while the file is one.
pub fn env_line(dir: &Path) -> Option<String> {
    let (_, wt) = worktree::enclosing(dir)?;
    let wrapper = sq(&format!("{}/../../rustc-wrapper", wt.display()));
    let key = key(&wt);
    Some(format!(
        "unset CARGO_BUILD_BUILD_DIR; export RUSTC_WORKSPACE_WRAPPER={wrapper} \
         CARGO_PROFILE_DEV_CODEGEN_UNITS={key} \
         CARGO_PROFILE_DEV_BUILD_OVERRIDE_CODEGEN_UNITS={key}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_differ_per_worktree() {
        let a = key(Path::new("/r/.orchestra/worktrees/a"));
        let b = key(Path::new("/r/.orchestra/worktrees/b"));
        assert_eq!(a, key(Path::new("/r/.orchestra/worktrees/a")));
        assert_ne!(a, b);
        for k in [a, b] {
            assert!((1_000_000_000..2_000_000_000).contains(&k), "{k}");
        }
    }

    #[test]
    fn env_line_only_in_worktrees() {
        assert_eq!(env_line(Path::new("/r")), None);
        let wt = Path::new("/r/.orchestra/worktrees/n");
        let k = key(wt);
        let want = format!(
            "unset CARGO_BUILD_BUILD_DIR; export \
             RUSTC_WORKSPACE_WRAPPER='/r/.orchestra/worktrees/n/../../rustc-wrapper' \
             CARGO_PROFILE_DEV_CODEGEN_UNITS={k} \
             CARGO_PROFILE_DEV_BUILD_OVERRIDE_CODEGEN_UNITS={k}"
        );
        assert_eq!(env_line(wt), Some(want.clone()));
        assert_eq!(env_line(&wt.join("tui")), Some(want));
    }

    #[test]
    fn write_setup_is_repeatable() {
        let tmp = tempfile::tempdir().unwrap();
        let files = [
            tmp.path().join(".orchestra/rustc-wrapper"),
            tmp.path().join(".orchestra/.cargo/config.toml"),
        ];
        let modified = || {
            files
                .each_ref()
                .map(|f| std::fs::metadata(f).unwrap().modified().unwrap())
        };
        write_setup(tmp.path()).unwrap();
        let mode = std::fs::metadata(&files[0]).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        let first = modified();
        std::thread::sleep(std::time::Duration::from_millis(20));
        write_setup(tmp.path()).unwrap();
        assert_eq!(modified(), first);
    }
}
