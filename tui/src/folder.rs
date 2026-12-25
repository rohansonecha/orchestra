// folder.rs — Makes a session's folder again when it is missing: the cleanup
// of a Done task removes the worktree, and its chat can still be taken up.

use std::path::{Path, PathBuf};

use crate::cleanup;
use crate::db::Db;
use crate::lead::LockFile;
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
    /// The cleanup removed it (`Session::left_branch`).
    left: bool,
    /// A session that works in it runs on a Sailbox.
    received: bool,
}

/// The name of the lock of `sess`'s folder: one per task, whose sessions share
/// folders and are cleaned up together.
fn lock_name(sess: &Session) -> String {
    let task = Db::open_default()
        .ok()
        .and_then(|db| db.task_for_session(&sess.id));
    format!(
        "folder-{}",
        task.map_or_else(|| sess.id.clone(), |(t, _)| t.id)
    )
}

/// Wait for the lock held while an agent of the task of `sess` is started and
/// while the task is cleaned up. A cleanup can take a minute: not on the UI
/// thread. Taken after the delivery or switch lock, before the state lock, and
/// never twice: the second one would wait for ever.
pub fn lock(sess: &Session) -> Result<LockFile, String> {
    crate::lead::lock(&lock_name(sess))
}

/// `lock` for the cleanup of a task, without waiting: None when it is taken.
pub fn lock_task(task_id: &str) -> Result<Option<LockFile>, String> {
    crate::lead::try_lock(&format!("folder-{task_id}"))
}

/// Make the folder of `sess` again when it is missing, and note in the
/// session what was done. The caller holds `lock`: git makes the folder first
/// and fills it afterwards. Runs git: not on the UI thread.
pub fn ensure(sess: &mut Session) -> Result<(), String> {
    let there = |s: &Session| Path::new(&s.worktree_path).is_dir();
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
        owned.received,
    )
    .map_err(|e| format!("{gone} and could not be made again: {e}"))?;
    let db = Db::open_default();
    let sid = sess.id.clone();
    let ids = [owned.id.as_str(), &sid];
    let cleaned = db.as_ref().is_ok_and(|db| cleaned_task(db, &ids).is_some());
    let note = note(&made, owned.left || cleaned);
    cleanup::log(&format!(
        "made {} again for {}: {note}",
        owned.path.display(),
        sess.name
    ));
    for w in warnings {
        cleanup::log(&w);
    }
    // Before the check below: the worktree is there either way.
    if owned.left {
        // Deleted by hand later, it was not removed after Done.
        if owned.id == sid {
            session::update(sess, |s| s.left_branch = None);
        } else if let Some(mut s) = crate::spawn::find_session(&owned.id) {
            session::update(&mut s, |s| s.left_branch = None);
        }
    }
    match db {
        Ok(db) => clean_again(&db, &ids, &owned.path),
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
    let received = sess.remote || same.clone().any(|s| s.remote);
    let recorded = std::iter::once(sess)
        .chain(same)
        .find_map(|s| Some((s, s.owned_worktree()?)));
    if let Some((s, (root, path, branch))) = recorded {
        let mut branches: Vec<String> = s.left_branch.iter().cloned().collect();
        branches.extend([format!("{branch}-saved"), branch.clone()]);
        return Some(Owned {
            id: s.id.clone(),
            left: s.left_branch.is_some(),
            received,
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
        left: false,
        received,
        base: crate::repo::detect(&root)?.base_ref,
        root,
        path,
        branches: vec![format!("{branch}-saved"), branch.clone()],
        branch,
    })
}

/// What the chat says about the folder. `after_done`: the cleanup removed it.
fn note(made: &Made, after_done: bool) -> String {
    let start = if after_done {
        "Its folder was removed after Done"
    } else {
        "Its folder was missing"
    };
    match made {
        Made::On(b) => format!("{start}. It was made again from its branch {b}."),
        Made::Detached(b) => format!(
            "{start}. It was made again at the last commit of {b}, on no branch, \
             because {b} is checked out elsewhere."
        ),
        Made::New { branch, base } => format!(
            "{start} and its branch is merged or deleted. \
             The folder was made again from {base}, on a new branch {branch}."
        ),
    }
}

/// The task of the first of `sessions` that has one, if it was cleaned up.
fn cleaned_task(db: &Db, sessions: &[&str]) -> Option<String> {
    let (task, _) = sessions.iter().find_map(|id| db.task_for_session(id))?;
    db.cleanup_row(&task.id).map(|_| task.id)
}

/// Have the cleanup of the Done task of `sessions` take `path` again. A task
/// that was not cleaned up gets no row.
fn clean_again(db: &Db, sessions: &[&str], path: &Path) {
    let Some(task) = cleaned_task(db, sessions) else {
        return;
    };
    let kept = format!("{}: made again for a chat", path.display());
    if let Err(e) = db.record_cleanup(&task, &kept) {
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
            left: true,
            received: false,
        };
        assert_eq!(owner(&orch, &[]).as_ref(), Some(&want));
        let worker = sess("worker", folder);
        let all = [owning("elsewhere", "/other"), sess("x", folder), orch];
        assert_eq!(owner(&worker, &all), Some(want));

        let plain = owner(&owning("plain", folder), &[]).unwrap();
        assert_eq!(plain.branches, ["worktree-w-saved", "worktree-w"]);
        assert_eq!(plain.base, "origin/main");
        assert!(!plain.left);
        // Its files are the same as those of the worker on a Sailbox.
        let mut remote = sess("remote", folder);
        remote.remote = true;
        assert!(owner(&remote, &all).unwrap().received);
        assert!(owner(&all[2], &[remote]).unwrap().received);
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
            left: false,
            received: false,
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
            note(&Made::On("b".into()), true),
            "Its folder was removed after Done. It was made again from its branch b."
        );
        assert_eq!(
            note(&Made::Detached("b".into()), true),
            "Its folder was removed after Done. It was made again at the last commit of b, on no branch, because b is checked out elsewhere."
        );
        let new = Made::New {
            branch: "b".into(),
            base: "origin/main".into(),
        };
        assert_eq!(
            note(&new, true),
            "Its folder was removed after Done and its branch is merged or deleted. The folder was made again from origin/main, on a new branch b."
        );
        assert_eq!(
            note(&Made::On("b".into()), false),
            "Its folder was missing. It was made again from its branch b."
        );
        assert_eq!(
            note(&new, false),
            "Its folder was missing and its branch is merged or deleted. The folder was made again from origin/main, on a new branch b."
        );
    }
}
