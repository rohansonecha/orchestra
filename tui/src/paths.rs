// paths.rs — Locations orchestra reads and writes, resolved from $HOME so the
// TUI works for any user (not just the main box's `sky` user).

use std::path::PathBuf;

pub fn home() -> PathBuf {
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

pub fn env_file() -> PathBuf {
    state_dir().join("env")
}

pub fn skills_dir() -> PathBuf {
    state_dir().join("skills")
}

pub fn config_file() -> PathBuf {
    state_dir().join("config.json")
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
    std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".codex"))
}

/// Write `text` to `path` through a temp file next to it, so another
/// process never reads half of it.
pub fn write_atomic(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let done = std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, path));
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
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
}
