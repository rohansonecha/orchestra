// paths.rs — Locations orchestra reads and writes, resolved from $HOME so the
// TUI works for any user (not just the main box's `sky` user).

use std::path::{Path, PathBuf};

pub fn home() -> PathBuf {
    // Unit tests never touch the real home, whatever $HOME is.
    if cfg!(test) {
        return PathBuf::from(concat!(env!("OUT_DIR"), "/test-home"));
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/home/sky"))
}

/// ~/.orchestra — per-user state (sessions, skills, config).
pub fn state_dir() -> PathBuf {
    home().join(".orchestra")
}

pub fn sessions_dir() -> PathBuf {
    state_dir().join("sessions")
}

/// pi conversation files, keyed by the session's stable id (not its name)
/// so a rename never moves a file a running pi is appending to.
pub fn pi_sessions_dir() -> PathBuf {
    state_dir().join("pi-sessions")
}

/// Per-session system prompt files (orchestra note + skills), by id.
pub fn prompts_dir() -> PathBuf {
    state_dir().join("prompts")
}

/// What each Claude Code session asked last, by session id (see web/ask.rs).
pub fn asks_dir() -> PathBuf {
    state_dir().join("asks")
}

pub fn env_file() -> PathBuf {
    state_dir().join("env")
}

/// The last good copy of `env_file`, kept by env_backup.rs.
pub fn env_backup_file() -> PathBuf {
    state_dir().join("env.bak")
}

pub fn skills_dir() -> PathBuf {
    state_dir().join("skills")
}

pub fn config_file() -> PathBuf {
    state_dir().join("config.json")
}

/// The apps the web GUI shows as pages (see web/spaces.rs).
pub fn spaces_file() -> PathBuf {
    state_dir().join("spaces.json")
}

pub fn db_file() -> PathBuf {
    state_dir().join("orchestra.db")
}

/// ~/.orchestra/tasks — one directory of documents per Kanban task.
pub fn tasks_dir() -> PathBuf {
    state_dir().join("tasks")
}

/// ~/.orchestra/uploads — images sent from the phone page.
pub fn uploads_dir() -> PathBuf {
    state_dir().join("uploads")
}

/// ~/.orchestra/push — the key that signs notifications (push/crypto.rs).
pub fn push_dir() -> PathBuf {
    state_dir().join("push")
}

/// ~/.orchestra/artifacts — what agents published, one directory each.
pub fn artifacts_dir() -> PathBuf {
    state_dir().join("artifacts")
}

/// ~/.orchestra/tasks/<task id>.
pub fn task_dir(task_id: &str) -> PathBuf {
    tasks_dir().join(task_id)
}

/// ~/orchestra — the orchestra checkout itself (used by `orchestra upgrade`).
pub fn orchestra_checkout() -> PathBuf {
    home().join("orchestra")
}

/// Where sessions created before per-repo worktrees lived. Only used to
/// clean up / rename those old sessions.
pub fn legacy_worktrees_dir() -> PathBuf {
    home().join("orchestra").join("worktrees")
}

pub fn legacy_repo() -> PathBuf {
    home().join("work-repos").join("prototype")
}

pub fn claude_projects_dir() -> PathBuf {
    home().join(".claude").join("projects")
}

/// Claude Code's per-process records (`<pid>.json`).
pub fn claude_sessions_dir() -> PathBuf {
    home().join(".claude").join("sessions")
}

pub fn codex_dir() -> PathBuf {
    // As in `home`: unit tests never follow the shell's CODEX_HOME.
    if cfg!(test) {
        return home().join(".codex");
    }
    std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".codex"))
}

/// Write `text` to `path` through a temp file next to it, so another
/// process never reads half of it. A file that exists keeps its mode.
pub fn write_atomic(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let write = || {
        let mut file = std::fs::File::create(&tmp)?;
        if let Ok(old) = std::fs::metadata(path) {
            file.set_permissions(old.permissions())?;
        }
        std::io::Write::write_all(&mut file, text.as_bytes())?;
        std::fs::rename(&tmp, path)
    };
    let done = write();
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

/// The user's home in the user database, whatever $HOME says.
fn real_home() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: called once, from main, before any other thread starts;
    // the strings are copied before anything else can call getpwuid.
    unsafe {
        let pw = libc::getpwuid(libc::geteuid());
        if pw.is_null() || (*pw).pw_dir.is_null() {
            return None;
        }
        let dir = std::ffi::CStr::from_ptr((*pw).pw_dir);
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(dir.to_bytes())))
    }
}

/// Whether both name one existing directory, through symlinks too.
fn same_dir(a: &Path, b: &Path) -> bool {
    matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

/// Whether `home` is `real`, or shares its `.orchestra`.
fn is_real_home(home: &Path, real: &Path) -> bool {
    same_dir(home, real) || same_dir(&home.join(".orchestra"), &real.join(".orchestra"))
}

/// In test mode (ORCHESTRA_TEST=1), why orchestra must not run: a test must
/// never read or write the real ~/.orchestra.
pub fn test_mode_refusal() -> Option<String> {
    if !crate::tmux::test_mode() {
        return None;
    }
    let (home, real) = (home(), real_home()?);
    is_real_home(&home, &real).then(|| {
        format!(
            "orchestra: refused: ORCHESTRA_TEST=1 with your real home ({}). \
             Set HOME to a temp dir, or unset ORCHESTRA_TEST.",
            real.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_atomic_replaces_and_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("state.json");
        write_atomic(&file, "a").unwrap();
        write_atomic(&file, "b").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "b");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn unit_tests_have_their_own_home() {
        assert!(home().ends_with("test-home"));
        assert!(!is_real_home(&home(), &real_home().unwrap()));
    }

    #[test]
    fn real_home_is_recognized() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let at = |p: &str| dir.path().join(p);
        for d in ["real/.orchestra", "other/.orchestra", "linked"] {
            std::fs::create_dir_all(at(d)).unwrap();
        }
        symlink(at("real"), at("alias")).unwrap();
        symlink(at("real/.orchestra"), at("linked/.orchestra")).unwrap();
        for (home, want) in [
            ("real", true),
            ("alias", true),
            ("linked", true),
            ("other", false),
            ("missing", false),
        ] {
            assert_eq!(is_real_home(&at(home), &at("real")), want, "{home}");
        }
    }
}
