// delete.rs — Where a session, and with it a task, ends. The board, the web
// GUI and anything else that deletes goes through here. (A task that reaches
// Done is cleaned up in cleanup.rs; a project orchestrator is dropped with
// lead::forget.)
//
// Kept: the task's documents in ~/.orchestra/tasks/<id>/, every transcript,
// and directories orchestra did not create.

use crate::artifact;
use crate::commands;
use crate::db::Db;
use crate::paths;
use crate::session::{self, Session};
use crate::switch;
use crate::task::Role;
use crate::worktree;

/// What a delete did.
#[derive(Debug, Default)]
pub struct Deleted {
    /// The ids of the sessions that are gone.
    pub ids: Vec<String>,
    /// What was removed with the last one, for a status line.
    pub log: String,
    /// What could not be removed.
    pub problems: Vec<String>,
}

/// The sessions `delete` takes with `sess`: `sess`, after the workers of the
/// task it orchestrates.
pub fn with_workers<'a>(db: &Db, sess: &'a Session, all: &'a [Session]) -> Vec<&'a Session> {
    let mut out = match db.task_for_session(&sess.id) {
        Some((t, Role::Orchestrator)) => task_sessions(db, &t.id, all)
            .into_iter()
            .filter(|s| s.id != sess.id)
            .collect(),
        _ => Vec::new(),
    };
    out.push(sess);
    out
}

/// The sessions of task `task_id` among `all`.
pub fn task_sessions<'a>(db: &Db, task_id: &str, all: &'a [Session]) -> Vec<&'a Session> {
    db.members_of(task_id)
        .iter()
        .filter_map(|m| all.iter().find(|s| s.id == m.session_id))
        .collect()
}

/// Delete `sess`: its tmux session, worktree and branch, state files, system
/// prompt and database rows. Deleting a task's orchestrator deletes the task
/// and its workers. `all`: every session, to find the workers in.
pub fn delete_session(db: &Db, sess: &Session, all: &[Session]) -> Deleted {
    let mut out = Deleted::default();
    for s in with_workers(db, sess, all) {
        delete_one(db, s, &mut out);
    }
    out
}

/// Delete task `task_id` and its sessions, also when its orchestrator's
/// session is gone already.
pub fn delete_task(db: &Db, task_id: &str, all: &[Session]) -> Result<Deleted, String> {
    let sessions = task_sessions(db, task_id, all);
    let orchestrator = db.orchestrator_of(task_id);
    if let Some(o) = sessions
        .iter()
        .find(|s| Some(&s.id) == orchestrator.as_ref())
    {
        let out = delete_session(db, o, all);
        return match db.task(task_id) {
            Some(_) => Err(format!("The task is still on the board ({})", out.log)),
            None => Ok(out),
        };
    }
    let mut out = Deleted::default();
    for s in sessions {
        delete_one(db, s, &mut out);
    }
    end_task(db, task_id)?;
    Ok(out)
}

/// The end of a deleted task: every other row of it goes with its own.
fn end_task(db: &Db, task_id: &str) -> Result<(), String> {
    db.delete_task(task_id)
        .map_err(|e| format!("task not removed: {e}"))?;
    artifact::end_of_task(db, task_id, "its task was deleted");
    Ok(())
}

/// Delete one session and add what was done to `out`.
fn delete_one(db: &Db, s: &Session, out: &mut Deleted) {
    let name = &s.name;
    let member = db.task_for_session(&s.id);
    let mut logs = Vec::new();
    if commands::end_agent(s) {
        logs.push(format!("tmux '{name}' killed"));
    } else {
        logs.push(format!(
            "tmux kill-session failed for '{name}' (may already be gone)"
        ));
    }

    // Only a worktree orchestra created: an imported session runs in its
    // original directory.
    match s.owned_worktree() {
        Some((repo_root, wt, branch)) => {
            match worktree::remove_worktree(&repo_root, &wt, &branch) {
                Ok(()) => logs.push("worktree removed".to_string()),
                Err(e) => {
                    let failed = format!("worktree remove failed: {e}");
                    out.problems.push(failed.clone());
                    logs.push(failed);
                }
            }
        }
        None => logs.push("directory left in place".to_string()),
    }

    // Keep the transcript findable after the session's state is gone.
    if let Some(p) = member.as_ref().and_then(|_| switch::native_transcript(s)) {
        if let Err(e) = db.set_transcript(&s.id, &p.to_string_lossy()) {
            logs.push(format!("transcript not logged: {e}"));
        }
    }

    // The pi conversation (~/.orchestra/pi-sessions/<id>) is kept.
    let mut rm_ok = std::fs::remove_dir_all(paths::sessions_dir().join(name)).is_ok();
    rm_ok |= std::fs::remove_file(session::ready_marker(name)).is_ok();
    if rm_ok {
        logs.push("state files removed".to_string());
    }
    let _ = std::fs::remove_file(paths::prompts_dir().join(format!("{}.md", s.id)));
    let _ = std::fs::remove_dir_all(paths::asks_dir().join(&s.id));

    let ended = match member {
        Some((t, Role::Orchestrator)) => end_task(db, &t.id),
        Some(_) => db.remove_member(&s.id).map_err(|e| e.to_string()),
        None => Ok(()),
    };
    if let Err(e) = ended {
        out.problems.push(e.clone());
        logs.push(e);
    }
    artifact::end_of_session(db, &s.id, "its session was deleted");
    let _ = db.outbox_remove_session(&s.id);
    // The watcher saves its work and ends its box.
    if s.remote && db.remote_want_end(&s.id).is_ok() {
        crate::watch::ensure();
    }
    out.log = logs.join(", ");
    out.ids.push(s.id.clone());
}

/// The work that is lost when `going` is deleted (see `with_workers`), as one
/// text naming the sessions; None when nothing is lost.
pub fn unsaved_text(going: &[&Session]) -> Option<String> {
    let lost: Vec<String> = going
        .iter()
        .filter_map(|s| {
            Some(format!(
                "“{}”: {}",
                s.display_title(),
                unsaved_work(s, going)?
            ))
        })
        .collect();
    (!lost.is_empty()).then(|| lost.join("; "))
}

/// The part of it in `sess`: files and commits of its worktree, and commits
/// of its branch.
fn unsaved_work(sess: &Session, going: &[&Session]) -> Option<String> {
    let (repo, wt, branch) = sess.owned_worktree()?;
    if !wt.exists() {
        // The cleanup of a Done task keeps the branch when it is not merged;
        // it counts a squash merge too.
        let base = sess.base_ref.as_deref().unwrap_or("HEAD");
        if !repo.exists() || worktree::is_merged(&repo, &branch, base) {
            return None;
        }
    }
    // Two sessions of a task may have the same commits: neither saves the
    // other's, since both go.
    let branches: Vec<String> = going
        .iter()
        .filter_map(|s| s.owned_worktree())
        .filter(|(r, _, _)| *r == repo)
        .map(|(_, _, b)| b)
        .collect();
    let branches: Vec<&str> = branches.iter().map(String::as_str).collect();
    worktree::lost_with(&repo, &wt, &branch, &branches)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::IngestKind;
    use crate::repo::tests as testutil;
    use crate::session::Backend;

    fn session(name: &str) -> Session {
        Session::new(name.into(), name.into(), "/tmp".into(), Backend::Claude)
    }

    #[test]
    fn an_orchestrator_takes_its_workers_along() {
        let mut db = Db::open_in_memory().unwrap();
        let all = [session("orch"), session("impl"), session("other")];
        let t = db
            .create_task(&all[0].id, "default", IngestKind::Feature, "plan", None)
            .unwrap();
        db.add_member(&t.id, &all[1].id, Role::Implementer).unwrap();
        let names = |s: &Session| -> Vec<String> {
            with_workers(&db, s, &all)
                .iter()
                .map(|s| s.name.clone())
                .collect()
        };
        assert_eq!(names(&all[0]), ["impl", "orch"]);
        assert_eq!(names(&all[1]), ["impl"]);
        assert_eq!(names(&all[2]), ["other"]);
    }

    #[test]
    fn a_task_whose_sessions_are_gone_can_be_deleted() {
        let mut db = Db::open_in_memory().unwrap();
        let t = db
            .create_task("gone", "default", IngestKind::Feature, "plan", None)
            .unwrap();
        let done = delete_task(&db, &t.id, &[]).unwrap();
        assert!(done.ids.is_empty());
        assert!(db.task(&t.id).is_none());
        assert!(db.members_of(&t.id).is_empty());
    }

    /// A session with a worktree of its own in `repo`.
    fn working_in(repo: &crate::repo::Repo, name: &str) -> Session {
        let wt = worktree::create_worktree(repo, name).unwrap();
        let mut s = session(name);
        s.worktree_path = wt.path.to_string_lossy().into();
        s.repo_root = Some(repo.root.to_string_lossy().into());
        s.base_ref = Some(repo.base_ref.clone());
        s.branch = Some(wt.branch);
        s
    }

    fn git(dir: impl AsRef<std::path::Path>, args: &[&str]) {
        testutil::sh(dir.as_ref(), args);
    }

    fn commit(s: &Session, file: &str) {
        std::fs::write(std::path::Path::new(&s.worktree_path).join(file), file).unwrap();
        git(&s.worktree_path, &["add", "."]);
        git(&s.worktree_path, &["commit", "-qm", file]);
    }

    fn lost(s: &Session) -> Option<String> {
        unsaved_work(s, &[s])
    }

    #[test]
    fn unsaved_work_names_what_is_lost() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::repo::detect(&testutil::clone_fixture(tmp.path())).unwrap();
        let s = working_in(&repo, "job");
        assert_eq!(lost(&s), None);
        let wt = std::path::PathBuf::from(&s.worktree_path);
        std::fs::write(wt.join("new.txt"), "x").unwrap();
        assert_eq!(lost(&s).unwrap(), "1 uncommitted file(s)");
        assert_eq!(
            unsaved_text(&[&s, &session("b")]).unwrap(),
            "“Job”: 1 uncommitted file(s)"
        );
        commit(&s, "new.txt");
        assert_eq!(lost(&s).unwrap(), "1 commit(s) on no other branch");
        // Another branch or a remote has it: nothing is lost.
        git(&wt, &["branch", "copy"]);
        assert_eq!(lost(&s), None);
        git(&wt, &["branch", "-D", "copy"]);
        git(&wt, &["push", "-q", "origin", "HEAD:refs/heads/pushed"]);
        assert_eq!(lost(&s), None);
        // Done: the cleanup removed the worktree and kept the branch.
        commit(&s, "more.txt");
        worktree::remove_worktree_keep_branch(&repo.root, &wt).unwrap();
        assert_eq!(lost(&s).unwrap(), "1 commit(s) on no other branch");
        worktree::delete_branch(&repo.root, s.branch.as_deref().unwrap()).unwrap();
        assert_eq!(lost(&s), None);
    }

    #[test]
    fn commits_are_unsaved_in_a_repo_without_a_remote() {
        let tmp = tempfile::tempdir().unwrap();
        git(tmp.path(), &["init", "-q", "-b", "main"]);
        git(tmp.path(), &["commit", "-q", "--allow-empty", "-m", "one"]);
        let repo = crate::repo::detect(tmp.path()).unwrap();
        assert_eq!(repo.base_ref, "HEAD");
        let s = working_in(&repo, "job");
        assert_eq!(lost(&s), None);
        commit(&s, "a");
        assert_eq!(lost(&s).unwrap(), "1 commit(s) on no other branch");
        git(tmp.path(), &["merge", "-q", s.branch.as_deref().unwrap()]);
        assert_eq!(lost(&s), None);
    }

    #[test]
    fn commits_are_unsaved_when_the_base_is_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::repo::detect(&testutil::clone_fixture(tmp.path())).unwrap();
        let mut s = working_in(&repo, "job");
        s.base_ref = Some("origin/pruned".into());
        assert_eq!(lost(&s), None);
        commit(&s, "a");
        assert_eq!(lost(&s).unwrap(), "1 commit(s) on no other branch");
    }

    #[test]
    fn commits_are_unsaved_when_the_worktree_left_its_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::repo::detect(&testutil::clone_fixture(tmp.path())).unwrap();
        let s = working_in(&repo, "job");
        commit(&s, "a");
        git(
            &s.worktree_path,
            &["switch", "-q", "--detach", "origin/trunk"],
        );
        assert_eq!(lost(&s).unwrap(), "1 commit(s) on no other branch");
        // And one on no branch at all.
        commit(&s, "b");
        assert_eq!(lost(&s).unwrap(), "2 commit(s) on no other branch");
        // A branch that is not the session's stays.
        git(&s.worktree_path, &["switch", "-q", "-c", "mine"]);
        assert_eq!(lost(&s).unwrap(), "1 commit(s) on no other branch");
    }

    #[test]
    fn sessions_that_go_together_do_not_save_each_others_commits() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::repo::detect(&testutil::clone_fixture(tmp.path())).unwrap();
        let (a, b) = (working_in(&repo, "a"), working_in(&repo, "b"));
        commit(&a, "x");
        git(
            &b.worktree_path,
            &["merge", "-q", a.branch.as_deref().unwrap()],
        );
        assert_eq!(unsaved_text(&[&a]), None);
        assert_eq!(
            unsaved_text(&[&a, &b]).unwrap(),
            "“A”: 1 commit(s) on no other branch; “B”: 1 commit(s) on no other branch"
        );
    }

    #[test]
    fn a_failing_check_counts_as_unsaved_work() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::repo::detect(&testutil::clone_fixture(tmp.path())).unwrap();
        let s = working_in(&repo, "job");
        std::fs::write(repo.root.join(".git/HEAD"), "broken").unwrap();
        let text = lost(&s).unwrap();
        assert!(text.contains("could not check"), "{text}");
    }
}
