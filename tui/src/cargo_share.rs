// cargo_share.rs — the worktrees of a repo share compiled dependencies.
//
// Shared: `<repo>/.orchestra/cargo-cache` is the build dir of every
// orchestra worktree, so a dependency is compiled once. The folder is set in
// `<repo>/.orchestra/.cargo/config.toml`, which cargo reads in every folder
// below it; a copy of the repo elsewhere, built from the same session, keeps
// its own `target`.
//
// Not shared: a workspace's own crates. Cargo names their outputs by their
// path inside the workspace, the same in every worktree, so one worktree would
// run another's code. `<repo>/.orchestra/bin/cargo`, first on the PATH of
// sessions in a worktree, runs the real cargo with a key that changes those
// names. The key comes from the workspace that is built, not from the session:
// a session may build another worktree, and a worktree may hold two
// workspaces. It takes two variables:
//   - RUSTC_WORKSPACE_WRAPPER, by a path that names the workspace. Clippy puts
//     its own wrapper in its place;
//   - the dev profile's codegen-units (for clippy also the release one's), a
//     number from the workspace's path. The config file sets one value for all
//     dependencies, so those stay shared.
//
// The guard (`build.rustc-wrapper`) refuses to compile a worktree's crate
// without a key in the shared folder. So no output there lacks one, and a
// cargo that was not started through the launcher fails instead of running the
// wrong code.
//
// Owners: the launcher writes `worktrees/<key>` in the shared folder (the
// workspace's path; its mtime is the last use). The guard writes the key to
// `worktree-key` in each output it compiles for a workspace, and gives each
// workspace its own folder below `incremental`. cargo_trim.rs reads all three.

use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::session::sq;
use crate::worktree;

/// The build dir a repo's worktrees share, below the repo.
pub const DIR: &str = ".orchestra/cargo-cache";
/// The ones before it: their outputs do not say which worktree they belong to.
pub const OLD_DIRS: [&str; 2] = [".orchestra/cargo-shared", ".orchestra/cargo-build"];

const GUARD: &str = include_str!("../templates/rustc-wrapper.sh");
const LAUNCHER: &str = include_str!("../templates/cargo-launcher.sh");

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

/// Write the files the shared build needs. The guard comes first: the launcher
/// and the config name it.
pub fn write_setup(repo: &Path) -> io::Result<()> {
    let dir = repo.join(".orchestra");
    write_file(&dir.join("rustc-wrapper"), GUARD, 0o755)?;
    write_file(&dir.join("bin/cargo"), LAUNCHER, 0o755)?;
    write_file(&dir.join(".cargo/config.toml"), &config(repo), 0o644)
}

/// Replace `path` in one step, since a build may be reading it; leave it
/// alone when it is already right.
fn write_file(path: &Path, content: &str, mode: u32) -> io::Result<()> {
    // Two threads may write the same file at once.
    static CALLS: AtomicU64 = AtomicU64::new(0);
    if std::fs::read_to_string(path).is_ok_and(|c| c == content) {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let call = CALLS.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp-{}-{call}", std::process::id()));
    let written = std::fs::write(&tmp, content)
        .and_then(|()| std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode)))
        .and_then(|()| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// Shell line that puts the launcher first on PATH, for a session in the
/// orchestra worktree `dir` is in; None outside one.
pub fn env_line(dir: &Path) -> Option<String> {
    let (repo, _) = worktree::enclosing(dir)?;
    let bin = sq(&repo.join(".orchestra/bin").to_string_lossy());
    Some(format!(
        "unset CARGO_BUILD_BUILD_DIR; export PATH={bin}:\"$PATH\""
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Barrier;

    #[test]
    fn env_line_only_in_worktrees() {
        assert_eq!(env_line(Path::new("/r")), None);
        let want = "unset CARGO_BUILD_BUILD_DIR; export PATH='/r/.orchestra/bin':\"$PATH\"";
        for dir in ["/r/.orchestra/worktrees/n", "/r/.orchestra/worktrees/n/tui"] {
            assert_eq!(env_line(Path::new(dir)).as_deref(), Some(want), "{dir}");
        }
    }

    /// The files `write_setup` writes, with their content and mode.
    fn files(repo: &Path) -> [(PathBuf, String, u32); 3] {
        let dir = repo.join(".orchestra");
        [
            (dir.join("rustc-wrapper"), GUARD.into(), 0o755),
            (dir.join("bin/cargo"), LAUNCHER.into(), 0o755),
            (dir.join(".cargo/config.toml"), config(repo), 0o644),
        ]
    }

    fn assert_written(repo: &Path) {
        for (path, content, mode) in files(repo) {
            assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
            let got = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(got & 0o777, mode, "{}", path.display());
        }
    }

    #[test]
    fn write_setup_is_repeatable() {
        let tmp = tempfile::tempdir().unwrap();
        let modified =
            || files(tmp.path()).map(|(f, ..)| std::fs::metadata(f).unwrap().modified().unwrap());
        write_setup(tmp.path()).unwrap();
        assert_written(tmp.path());
        let first = modified();
        std::thread::sleep(std::time::Duration::from_millis(20));
        write_setup(tmp.path()).unwrap();
        assert_eq!(modified(), first);
    }

    #[test]
    fn write_setup_from_two_threads() {
        for _ in 0..200 {
            let tmp = tempfile::tempdir().unwrap();
            let start = Barrier::new(2);
            std::thread::scope(|s| {
                for _ in 0..2 {
                    s.spawn(|| {
                        start.wait();
                        write_setup(tmp.path()).unwrap();
                    });
                }
            });
            assert_written(tmp.path());
            for (path, ..) in files(tmp.path()) {
                for entry in std::fs::read_dir(path.parent().unwrap()).unwrap() {
                    let name = entry.unwrap().file_name();
                    assert!(!name.to_string_lossy().contains("tmp-"), "{name:?}");
                }
            }
        }
    }
}
