// rename.rs — Full session rename across the three places a session's
// identity lives:
//
//   1. tmux session name
//   2. git worktree dir (<worktrees>/<name>) + branch (worktree-<name>),
//      only for worktrees orchestra created (imported sessions run in
//      someone else's directory, which is left alone)
//   3. state dir + ready marker (<sessions>/<name>{,.ready})
//
// The display label is separate from the underlying name: `display_name`
// keeps whatever the user typed ("My Researcher"), while the tmux/worktree
// name is sanitized ("my-researcher").

use std::path::Path;
use std::process::Command;

use crate::paths;
use crate::session::{Backend, Session};

/// Filesystem locations a rename touches. Injected so tests can point at a temp dir.
pub struct Paths {
    /// Main checkout owning the worktree; empty = don't touch any worktree.
    pub repo: String,
    pub worktrees: String,
    pub sessions: String,
}

/// Paths for renaming session `name`, read from its state.json: the repo
/// and worktree parent it was created with, or nothing to move when
/// orchestra doesn't own its directory.
pub fn paths_for_session(name: &str) -> Paths {
    let mut p = Paths {
        repo: String::new(),
        worktrees: String::new(),
        sessions: paths::sessions_dir().to_string_lossy().to_string(),
    };
    let state = paths::sessions_dir().join(name).join("state.json");
    let sess = std::fs::read_to_string(state)
        .ok()
        .and_then(|s| serde_json::from_str::<Session>(&s).ok());
    if let Some((repo, wt, _)) = sess.as_ref().and_then(|s| s.owned_worktree()) {
        p.repo = repo.to_string_lossy().to_string();
        p.worktrees = wt
            .parent()
            .map(|d| d.to_string_lossy().to_string())
            .unwrap_or_default();
    }
    p
}

/// Result of a rename attempt.
pub struct Outcome {
    /// The sanitized underlying name, or empty on refusal.
    pub new_name: String,
    /// Human-readable steps (for the status line / CLI output).
    pub logs: Vec<String>,
}

/// Sanitize a candidate name into a valid tmux/git identifier: lowercase,
/// alphanumeric + hyphens, collapsed runs, no leading/trailing hyphens.
pub fn sanitize_name(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_hyphen = false;
    for c in raw.trim().chars() {
        if c.is_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            prev_hyphen = false;
        } else if !prev_hyphen && !out.is_empty() {
            out.push('-');
            prev_hyphen = true;
        }
    }
    out.trim_end_matches('-').to_string()
}

fn tmux_alive(name: &str) -> bool {
    crate::tmux::cmd([
        // `=`: exact name; without it tmux falls back to a prefix match.
        "has-session",
        "-t",
        &format!("={name}"),
    ])
    .output()
    .map(|o| o.status.success())
    .unwrap_or(false)
}

/// Rename a session end-to-end. `display` is the raw user input; the
/// underlying name is sanitized from it. Returns the new name (empty on
/// refusal) plus logs.
pub fn rename_session(old: &str, display: &str, p: &Paths) -> Outcome {
    let mut logs = Vec::new();
    let new = sanitize_name(display);

    if new.is_empty() {
        return Outcome {
            new_name: String::new(),
            logs: vec!["invalid name (no usable characters)".to_string()],
        };
    }
    if new == old {
        // Nothing physical to rename; caller updates the label only.
        return Outcome {
            new_name: old.to_string(),
            logs,
        };
    }
    // A stopped session has no tmux session, only its state dir.
    if tmux_alive(&new) || Path::new(&p.sessions).join(&new).exists() {
        return Outcome {
            new_name: String::new(),
            logs: vec![format!("a session named '{new}' already exists")],
        };
    }
    let new_wt = format!("{}/{new}", p.worktrees);
    if !p.repo.is_empty() && Path::new(&new_wt).exists() {
        // `git worktree move` would put the worktree inside this folder.
        return Outcome {
            new_name: String::new(),
            logs: vec![format!("the folder {new_wt} already exists")],
        };
    }

    // 1. tmux session.
    if tmux_alive(old) {
        let ok = crate::tmux::cmd(["rename-session", "-t", old, &new])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        logs.push(if ok {
            format!("tmux: {old} -> {new}")
        } else {
            format!("tmux rename failed ({old})")
        });
    } else {
        logs.push(format!("tmux: {old} not running (skipped)"));
    }

    // 2. git worktree dir + branch.
    let old_wt = format!("{}/{old}", p.worktrees);
    let mut moved_wt = false;
    let mut codex_thread = None;
    if p.repo.is_empty() {
        logs.push("worktree: not owned by orchestra (left in place)".to_string());
    } else if Path::new(&old_wt).exists() {
        // Codex threads are found by folder: record this one before the folder moves.
        let state = Path::new(&p.sessions).join(old).join("state.json");
        if let Some(s) = std::fs::read_to_string(state)
            .ok()
            .and_then(|s| serde_json::from_str::<Session>(&s).ok())
            .filter(|s| s.backend == Backend::Codex && s.external_id.is_none())
        {
            codex_thread = match crate::codex_server::own_thread(&s) {
                Ok(id) => id,
                Err(why) => {
                    logs.push(format!("conversation: not kept, {why}"));
                    None
                }
            };
        }
        let moved = Command::new("git")
            .args(["worktree", "move", &old_wt, &new_wt])
            .current_dir(&p.repo)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if moved {
            moved_wt = true;
            logs.push(format!("worktree: {old} -> {new}"));
            // Rename the branch from inside the worktree (renaming a branch
            // checked out in a linked worktree must be done there).
            let branch_ok = Command::new("git")
                .args(["branch", "-m", &format!("worktree-{new}")])
                .current_dir(&new_wt)
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            logs.push(if branch_ok {
                format!("branch: worktree-{old} -> worktree-{new}")
            } else {
                "branch rename failed".to_string()
            });
        } else {
            logs.push(format!("worktree move failed ({old_wt})"));
        }
    } else {
        logs.push(format!("worktree: {old_wt} not found (skipped)"));
    }

    // 3. state dir + ready marker.
    let old_dir = Path::new(&p.sessions).join(old);
    let new_dir = Path::new(&p.sessions).join(&new);
    if old_dir.exists() {
        std::fs::create_dir_all(&new_dir).ok();
        let old_state = old_dir.join("state.json");
        if let Ok(content) = std::fs::read_to_string(&old_state) {
            if let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&content) {
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("name".to_string(), serde_json::json!(new));
                    if moved_wt {
                        obj.insert("worktree_path".to_string(), serde_json::json!(new_wt));
                        if let Some(id) = &codex_thread {
                            obj.insert("external_id".to_string(), serde_json::json!(id));
                        }
                        if obj.get("branch").is_some_and(|b| !b.is_null()) {
                            obj.insert(
                                "branch".to_string(),
                                serde_json::json!(format!("worktree-{new}")),
                            );
                        }
                    }
                }
                let _ = std::fs::write(
                    new_dir.join("state.json"),
                    serde_json::to_string_pretty(&v).unwrap_or_default(),
                );
            }
        }
        // The wrapper may still need the first prompt (session::spawn).
        for e in std::fs::read_dir(&old_dir).into_iter().flatten().flatten() {
            if e.file_name().to_string_lossy().starts_with("prompt-") {
                let _ = std::fs::rename(e.path(), new_dir.join(e.file_name()));
            }
        }
        let _ = std::fs::remove_dir_all(&old_dir);
        logs.push(format!("state dir: {old} -> {new}"));
    }
    let old_ready = Path::new(&p.sessions).join(format!("{old}.ready"));
    if old_ready.exists() {
        let _ = std::fs::rename(
            &old_ready,
            Path::new(&p.sessions).join(format!("{new}.ready")),
        );
    }

    Outcome {
        new_name: new,
        logs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(root: &Path) -> Paths {
        Paths {
            repo: root.join("repo").to_string_lossy().to_string(),
            worktrees: root.join("worktrees").to_string_lossy().to_string(),
            sessions: root.join("sessions").to_string_lossy().to_string(),
        }
    }

    #[test]
    fn sanitize_cases() {
        assert_eq!(sanitize_name("My Researcher"), "my-researcher");
        assert_eq!(sanitize_name("  spaced  out  "), "spaced-out");
        assert_eq!(sanitize_name("a--b"), "a-b");
        assert_eq!(sanitize_name("--lead/trail--"), "lead-trail");
        assert_eq!(sanitize_name("!!!"), "");
        assert_eq!(sanitize_name("Fix bug #42"), "fix-bug-42");
        assert_eq!(sanitize_name("Already-ok"), "already-ok");
    }

    #[test]
    fn empty_name_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let p = paths(tmp.path());
        let out = rename_session("old", "!!!", &p);
        assert!(out.new_name.is_empty());
        assert!(out.logs[0].contains("invalid"));
    }

    #[test]
    fn unchanged_name_is_noop() {
        let tmp = tempfile::tempdir().unwrap();
        let p = paths(tmp.path());
        let out = rename_session("my-session", "My Session", &p);
        assert_eq!(out.new_name, "my-session");
        assert!(out.logs.is_empty());
    }

    #[test]
    fn moves_state_dir_and_ready_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let p = paths(tmp.path());
        let old_dir = Path::new(&p.sessions).join("old-name");
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::write(
            old_dir.join("state.json"),
            r#"{"name":"old-name","prompt":"hi","state":"working"}"#,
        )
        .unwrap();
        std::fs::write(Path::new(&p.sessions).join("old-name.ready"), "").unwrap();
        std::fs::write(old_dir.join("prompt-ID"), "p").unwrap();

        let out = rename_session("old-name", "New Name", &p);
        assert_eq!(out.new_name, "new-name");

        assert!(!old_dir.exists());
        let new_state = Path::new(&p.sessions).join("new-name/state.json");
        assert!(new_state.exists());
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&new_state).unwrap()).unwrap();
        assert_eq!(v["name"], "new-name");
        assert_eq!(v["prompt"], "hi", "other fields preserved");
        assert!(Path::new(&p.sessions).join("new-name.ready").exists());
        let prompt = Path::new(&p.sessions).join("new-name/prompt-ID");
        assert_eq!(std::fs::read_to_string(prompt).unwrap(), "p");
        assert!(!Path::new(&p.sessions).join("old-name.ready").exists());
    }

    #[test]
    fn a_stopped_sessions_name_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let p = paths(tmp.path());
        let state = |name: &str| Path::new(&p.sessions).join(name).join("state.json");
        let text = |name: &str| format!(r#"{{"name":"{name}","prompt":"for {name}"}}"#);
        for name in ["one", "two"] {
            std::fs::create_dir_all(state(name).parent().unwrap()).unwrap();
            std::fs::write(state(name), text(name)).unwrap();
        }
        let out = rename_session("one", "Two", &p);
        assert!(out.new_name.is_empty());
        assert_eq!(out.logs, ["a session named 'two' already exists"]);
        for name in ["one", "two"] {
            assert_eq!(std::fs::read_to_string(state(name)).unwrap(), text(name));
        }
    }

    #[test]
    fn an_existing_worktree_folder_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let p = paths(tmp.path());
        let folder = |name: &str| Path::new(&p.worktrees).join(name);
        std::fs::create_dir_all(folder("one")).unwrap();
        std::fs::create_dir_all(folder("two")).unwrap();
        let old_dir = Path::new(&p.sessions).join("one");
        std::fs::create_dir_all(&old_dir).unwrap();
        let out = rename_session("one", "two", &p);
        assert!(out.new_name.is_empty());
        assert_eq!(
            out.logs,
            [format!("the folder {}/two already exists", p.worktrees)]
        );
        assert!(old_dir.exists());
        assert!(folder("one").exists() && !folder("two").join("one").exists());
    }

    #[test]
    fn rename_without_tmux_or_worktree_succeeds() {
        let tmp = tempfile::tempdir().unwrap();
        let p = paths(tmp.path());
        // No tmux session and no worktree — the rename still reports success.
        let out = rename_session("ghost", "Renamed", &p);
        assert_eq!(out.new_name, "renamed");
        assert!(out
            .logs
            .iter()
            .any(|l| l.contains("not found") || l.contains("not running")));
    }
}
