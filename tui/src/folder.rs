// folder.rs — Makes a session's folder again when it is missing: the cleanup
// of a Done task removes the worktree, and its chat can still be taken up.

use std::path::{Path, PathBuf};

use crate::cleanup;
use crate::db::Db;
use crate::session::{self, Session};
use crate::worktree::{self, Made};

/// The worktree a session's folder is in.
#[derive(Debug, PartialEq, Eq)]
struct Owned {
    /// The session it was made for.
    id: String,
    root: PathBuf,
    path: PathBuf,
    /// Where its work may be, best first.
    branches: Vec<String>,
    /// The new branch when none of them is left, and what it starts from.
    branch: String,
    base: String,
}

/// Make the folder of `sess` again when it is missing, and note in the
/// session what was done. Runs git: not on the UI thread.
pub fn ensure(sess: &mut Session) -> Result<(), String> {
    let there = |s: &Session| Path::new(&s.worktree_path).is_dir();
    if there(sess) {
        return Ok(());
    }
    // A worker and its orchestrator share one folder.
    let _lock = crate::lead::lock("worktrees")?;
    if there(sess) {
        return Ok(());
    }
    let gone = format!("its directory {} is gone", sess.worktree_path);
    let owned = owner(sess, &session::load_sessions())
        .filter(|o| o.root.is_dir())
        .ok_or_else(|| gone.clone())?;
    let (made, warnings) = worktree::make_again(
        &owned.root,
        &owned.path,
        &owned.branches,
        &owned.branch,
        &owned.base,
    )
    .map_err(|e| format!("{gone} and could not be made again: {e}"))?;
    let note = note(&made);
    cleanup::log(&format!(
        "made {} again for {}: {note}",
        owned.path.display(),
        sess.name
    ));
    for w in warnings {
        cleanup::log(&w);
    }
    // Before the check below: the worktree is there either way.
    match Db::open_default() {
        Ok(db) => clean_again(&db, &[&owned.id, &sess.id], &owned.path),
        Err(e) => crate::watch::log(&format!(
            "{} is not cleaned up again: {e}",
            owned.path.display()
        )),
    }
    // It was a folder inside the worktree that git does not have.
    if !there(sess) {
        return Err(gone);
    }
    session::update(sess, |s| s.folder_note = Some(note));
    Ok(())
}

/// Whose worktree the folder of `sess` is: its own, that of a session of
/// `all` with the same folder, or the orchestra worktree around it.
fn owner(sess: &Session, all: &[Session]) -> Option<Owned> {
    let same = all.iter().filter(|s| s.worktree_path == sess.worktree_path);
    let recorded = std::iter::once(sess)
        .chain(same)
        .find_map(|s| Some((s, s.owned_worktree()?)));
    if let Some((s, (root, path, branch))) = recorded {
        let mut branches: Vec<String> = s.left_branch.iter().cloned().collect();
        branches.extend([format!("{branch}-saved"), branch.clone()]);
        return Some(Owned {
            id: s.id.clone(),
            root,
            path,
            branches,
            branch,
            base: s.base_ref.clone().unwrap_or_else(|| "origin/main".into()),
        });
    }
    let (root, path) = worktree::enclosing(Path::new(&sess.worktree_path))?;
    let branch = worktree::branch_name(&path.file_name()?.to_string_lossy());
    Some(Owned {
        id: sess.id.clone(),
        base: crate::repo::detect(&root)?.base_ref,
        root,
        path,
        branches: vec![format!("{branch}-saved"), branch.clone()],
        branch,
    })
}

/// What the chat says about the folder.
fn note(made: &Made) -> String {
    match made {
        Made::On(b) => {
            format!("Its folder was removed after Done. It was made again from its branch {b}.")
        }
        Made::Detached(b) => format!(
            "Its folder was removed after Done. It was made again at the last commit of {b}, \
             on no branch, because {b} is checked out elsewhere."
        ),
        Made::New { branch, base } => format!(
            "Its folder was removed after Done and its branch is merged or deleted. \
             The folder was made again from {base}, on a new branch {branch}."
        ),
    }
}

/// Have the cleanup of the Done task take `path` again: the task of the first
/// of `sessions` that has one. A task that was not cleaned up gets no row.
fn clean_again(db: &Db, sessions: &[&str], path: &Path) {
    let Some((task, _)) = sessions.iter().find_map(|id| db.task_for_session(id)) else {
        return;
    };
    if db.cleanup_row(&task.id).is_none() {
        return;
    }
    let kept = format!("{}: made again for a chat", path.display());
    if let Err(e) = db.record_cleanup(&task.id, &kept) {
        crate::watch::log(&format!("{} is not cleaned up again: {e}", path.display()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::IngestKind;
    use crate::session::Backend;

    fn sess(name: &str, folder: &str) -> Session {
        Session::new(name.into(), "p".into(), folder.into(), Backend::Claude)
    }

    fn owning(name: &str, folder: &str) -> Session {
        let mut s = sess(name, folder);
        s.repo_root = Some("/r".into());
        s.branch = Some("worktree-w".into());
        s
    }

    #[test]
    fn the_owner_is_the_session_or_one_with_its_folder() {
        let folder = "/r/.orchestra/worktrees/w";
        let mut orch = owning("orch", folder);
        orch.base_ref = Some("origin/trunk".into());
        orch.left_branch = Some("other".into());
        let want = Owned {
            id: orch.id.clone(),
            root: "/r".into(),
            path: folder.into(),
            branches: ["other", "worktree-w-saved", "worktree-w"]
                .map(String::from)
                .to_vec(),
            branch: "worktree-w".into(),
            base: "origin/trunk".into(),
        };
        assert_eq!(owner(&orch, &[]).as_ref(), Some(&want));
        let worker = sess("worker", folder);
        let all = [owning("elsewhere", "/other"), sess("x", folder), orch];
        assert_eq!(owner(&worker, &all), Some(want));

        let plain = owner(&owning("plain", folder), &[]).unwrap();
        assert_eq!(plain.branches, ["worktree-w-saved", "worktree-w"]);
        assert_eq!(plain.base, "origin/main");
    }

    #[test]
    fn without_an_owner_the_worktree_around_the_folder_counts() {
        let tmp = tempfile::tempdir().unwrap();
        let clone = crate::repo::tests::clone_fixture(tmp.path());
        let path = clone.join(".orchestra/worktrees/w");
        let s = sess("s", &path.join("tui").to_string_lossy());
        let want = Owned {
            id: s.id.clone(),
            root: clone,
            path,
            branches: vec!["worktree-w-saved".into(), "worktree-w".into()],
            branch: "worktree-w".into(),
            base: "origin/trunk".into(),
        };
        assert_eq!(owner(&s, &[]), Some(want));
        assert_eq!(owner(&sess("s", "/nowhere"), &[]), None);
    }

    #[test]
    fn a_cleaned_task_is_cleaned_again() {
        let mut db = Db::open_in_memory().unwrap();
        let t = db
            .create_task("orch", "default", IngestKind::Feature, "done", None)
            .unwrap();
        let path = Path::new("/wt");
        clean_again(&db, &["orch"], path);
        assert_eq!(db.cleanup_row(&t.id), None, "never cleaned");
        db.record_cleanup(&t.id, "").unwrap();
        clean_again(&db, &["nobody"], path);
        assert_eq!(db.cleanup_row(&t.id).unwrap().kept, "");
        clean_again(&db, &["nobody", "orch"], path);
        assert_eq!(
            db.cleanup_row(&t.id).unwrap().kept,
            "/wt: made again for a chat"
        );
    }

    #[test]
    fn notes_say_where_the_folder_comes_from() {
        assert_eq!(
            note(&Made::On("b".into())),
            "Its folder was removed after Done. It was made again from its branch b."
        );
        assert_eq!(
            note(&Made::Detached("b".into())),
            "Its folder was removed after Done. It was made again at the last commit of b, on no branch, because b is checked out elsewhere."
        );
        let new = Made::New {
            branch: "b".into(),
            base: "origin/main".into(),
        };
        assert_eq!(
            note(&new),
            "Its folder was removed after Done and its branch is merged or deleted. The folder was made again from origin/main, on a new branch b."
        );
    }
}
