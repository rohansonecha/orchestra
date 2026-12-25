// promote.rs — `orchestra task worker promote`: turn a worker into a
// sub-task with its own card. The session, and so the conversation, stays
// the same; it moves to a worktree and branch of its own.
//
//   check ─▶ stop the agent ─▶ worktree ─▶ database ─▶ plan.md ─▶ resume
//
// Until the database is written, a failure puts everything back. A worker
// deleted meanwhile stays deleted, and its new sub-task and worktree go too.
//
// A worker on a Sailbox keeps its box. Its new worktree gets all that the box
// has, and the box moves there at the next start (`remote::setup::move_box`).
//
// `start_apart` starts a new worker as such a sub-task right away
// (`orchestra task worker start --parallel`).

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU8;
use std::time::Duration;

use crate::app::{pane_state, PaneState};
use crate::commands;
use crate::db::{Db, TaskRecord};
use crate::docs;
use crate::lead;
use crate::message::Message;
use crate::paths;
use crate::remote::{self, work};
use crate::repo::{self, Repo};
use crate::session::{self, Backend, Session, StopReason};
use crate::spawn;
use crate::switch::{self, Target};
use crate::task::{orchestrator_session, Role};
use crate::worktree;

/// The sub-task's plan.md.
const TEMPLATE: &str = include_str!("../templates/promoted.md");

/// The part of plan.md for a worker that leaves uncommitted files behind.
const EDITS: &str = "\
## First: move your uncommitted edits

{{old}} has {{n}} uncommitted file(s). Other agents work in that folder too, so orchestra moved none of them. For the files that you changed, and only those:

1. Copy your edits, run in {{new}}: `git -C {{old}} diff HEAD --binary -- <files> | git apply`; copy new files with `cp`.
2. Check that they arrived: `git status`.
3. Then undo them in the old folder: `git -C {{old}} checkout HEAD -- <files>`; delete your new files there.

If another agent changed one of those files too, leave it as it is there and tell the parent.

";

/// The part of plan.md for a sub-task with a worktree of its own.
const CURRENT: &str = "\
- **Current code:** your worktree does not follow the parent's. Before each round of work, commit yours and get the parent's last commit: `git merge \"$(git -C {{parent_dir}} rev-parse HEAD)\"`. Then rebuild.
";

/// `CURRENT` for a worker on a Sailbox: the parent's folder is not in its box.
const CURRENT_REMOTE: &str = "\
- **Current code:** your worktree does not follow the parent's. Before each round of work, commit yours and get the parent's last commit: `git merge \"$(orchestra task parent-commit)\"`. Then rebuild.
";

/// How the sub-task speaks to its parent, and from a Sailbox, where
/// `orchestra resume` is refused.
const ASK: &str = "\
- To ask or tell the parent's orchestrator something: `orchestra resume {{parent_session}} \"<text>\"`. It arrives even when that session is stopped.
";
const ASK_REMOTE: &str = "\
- To ask or tell the parent's orchestrator something: write it at the end of your brief under \"## For the orchestrator\" and set line 1 of the brief to \"> status: blocked; waiting_for: orchestrator; round: <n>\". The answer comes as a message. Your Sailbox has only the brief of the parent's documents.
";

#[derive(Debug)]
pub struct Promoted {
    pub task: TaskRecord,
    pub session: Session,
    /// Uncommitted files left in the folder it shared.
    pub uncommitted: usize,
    /// Whether the worker took the message that tells it.
    pub told: Result<(), String>,
}

/// Where the promoted worker runs.
#[derive(Debug, PartialEq, Eq)]
enum Place {
    /// A new worktree at the commit its folder is at.
    New,
    /// A new worktree with what its Sailbox has.
    Boxed,
    /// A worktree the worker made itself: its path and branch.
    Adopt(PathBuf, String),
    /// Its folder is in no repo, or is already its own worktree.
    Stay,
}

/// The worktree the worker moves to.
struct Folder {
    repo: Repo,
    path: PathBuf,
    branch: String,
    /// Made here, so removed again on a failure.
    created: bool,
}

impl Folder {
    fn undo(&self) {
        if self.created && self.path.exists() {
            if let Err(e) = worktree::remove_worktree(&self.repo.root, &self.path, &self.branch) {
                eprintln!("{} is left behind: {e}", self.path.display());
            }
        }
    }
}

/// What `move_out` did.
struct Moved {
    task: TaskRecord,
    /// Uncommitted files left in the folder it shared.
    uncommitted: usize,
    folder: Option<Folder>,
}

/// Save all of `sess`, over what another process saved meanwhile. False,
/// with nothing written, when it was deleted.
fn save_whole(sess: &mut Session) -> bool {
    let whole = sess.clone_for_read();
    session::update(sess, |s| *s = whole)
}

/// Whether `sess` was deleted meanwhile. If so, an agent started during the
/// delete is stopped: no list would show it.
fn deleted(sess: &Session) -> bool {
    if spawn::find_session(&sess.id).is_some() {
        return false;
    }
    session::kill_tmux(&sess.name);
    let _ = std::fs::remove_file(session::ready_marker(&sess.name));
    true
}

/// Turn the worker `key` of `parent` into a sub-task with its own card,
/// named `title` if given. It moves to a new worktree, or to `worktree`,
/// one it made itself.
pub fn promote(
    db: &mut Db,
    parent: &TaskRecord,
    key: &str,
    title: Option<&str>,
    worktree: Option<&Path>,
) -> Result<Promoted, String> {
    let seen =
        spawn::find_session(key).ok_or_else(|| format!("no orchestra session named {key}"))?;
    check(db, parent, &seen, worktree)?;
    let name = &seen.name;
    // `settle` uses `switch::switch`; a switch elsewhere would be undone.
    let switching = switch::try_lock(&seen.id)?
        .ok_or_else(|| format!("{name} is switching its agent; try again in a moment"))?;
    // Held until the agent runs in its new folder: a message sent meanwhile
    // waits, so it cannot start the agent in the old one.
    let lock = commands::try_stop_lock(name)
        .ok_or_else(|| format!("a message is on its way to {name}; try again in a few seconds"))?;
    // It may have changed until the lock was ours.
    let mut sess = spawn::find_session(&seen.id)
        .filter(|s| s.name == *name)
        .ok_or_else(|| format!("{name} was renamed or deleted just now; try again"))?;
    let Checked { role, state, place } = check(db, parent, &sess, worktree)?;
    let brief = brief_of(db, &parent.id, &sess).filter(|b| reaches(&sess, &parent.id, b));
    let parent_title = lead::task_title(db, parent);
    let orch = orchestrator_session(db, &parent.id);
    let mut old = sess.clone_for_read();
    // Before its folder is looked at: what it commits or edits later would
    // be left behind.
    if state.is_some() {
        if sess.remote {
            // Its last work, messages and brief, also in the middle of a turn.
            if let Err(e) = remote::ask(&sess, "sleep", Duration::from_secs(120)) {
                eprintln!("the Sailbox of {name} was not put to sleep: {e}");
            }
        }
        session::stop(&mut sess, StopReason::Command, 0);
    }
    let Moved {
        task,
        uncommitted,
        folder,
    } = match move_out(db, parent, role, &mut sess, &place, title, brief.as_deref()) {
        Ok(moved) => moved,
        Err(e) => {
            let kept = save_whole(&mut old);
            drop((lock, switching));
            if kept && state.is_some() {
                if let Err(e) = commands::resume_ready(&mut old) {
                    eprintln!("{e}");
                }
            }
            return Err(if deleted(&old) {
                format!("{name} was deleted")
            } else {
                e
            });
        }
    };

    let title = sess.display_title();
    let plan = write_plan(
        &task.id,
        &Facts {
            title: &title,
            parent: &parent_title,
            parent_id: &parent.id,
            parent_session: orch.as_ref().map_or("", |o| &o.id),
            parent_dir: orch.as_ref().map(|o| Path::new(&o.worktree_path)),
            place: &place,
            old_dir: Path::new(&old.worktree_path),
            commit: None,
            dir: Path::new(&sess.worktree_path),
            branch: sess.branch.as_deref().unwrap_or_default(),
            uncommitted,
            brief: brief.as_deref(),
            started: false,
            remote: sess.remote,
        },
    );
    // Another process may have started the agent in the old folder or saved
    // its old copy meanwhile, and `resume` takes the folder that is on disk.
    session::kill_tmux(name);
    save_whole(&mut sess);
    // An error is not final: `resume_and_send` tries again and reports it.
    // A deleted session is not started.
    let _ = session::resume(&mut sess);
    if deleted(&sess) {
        if let Err(e) = db.undo_promote_member(&task.id, &parent.id, role) {
            eprintln!("the sub-task {} is left behind: {e}", task.id);
        }
        let _ = std::fs::remove_dir_all(paths::task_dir(&task.id));
        if let Some(f) = &folder {
            f.undo();
        }
        return Err(format!("{name} was deleted"));
    }
    // `resume_and_send` takes the same stop lock and would wait for ever.
    drop((lock, switching));
    let was_working = state == Some(PaneState::Working);
    let told = commands::resume_and_send(
        &mut sess,
        &Message::pasted(&message(&title, &parent_title, &plan, was_working)),
        &AtomicU8::new(commands::SEND_PENDING),
    )
    .map_err(String::from);
    Ok(Promoted {
        task,
        session: sess,
        uncommitted,
        told,
    })
}

/// Where the worktree of a new worker with its own card starts.
#[derive(Debug, PartialEq, Eq)]
pub struct Start {
    pub dir: PathBuf,
    /// None: the last commit of `dir`.
    pub commit: Option<String>,
}

/// A new worker that got its own card.
#[derive(Debug)]
pub struct Card {
    pub task: TaskRecord,
    /// The folder its worktree starts from, at its last commit unless
    /// `commit` is set.
    pub from: PathBuf,
    /// The last commit of the worker it replaces, whose folder is gone.
    pub commit: Option<String>,
    /// Uncommitted files in `from`: it does not see them.
    pub uncommitted: usize,
}

/// Start `sess`, a new worker of `parent` that is not running yet, as a
/// sub-task with its own card, and with a worktree and branch that start at
/// `start`. An error leaves nothing.
pub(crate) fn start_apart(
    db: &mut Db,
    parent: &TaskRecord,
    role: Role,
    sess: &mut Session,
    brief: &Path,
    start: &Start,
) -> Result<Card, String> {
    let from = start.dir.as_path();
    let commit = start.commit.as_deref();
    let place = if repo::is_inside_repo(from) {
        Place::New
    } else {
        Place::Stay
    };
    let uncommitted = if place == Place::New && commit.is_none() {
        uncommitted_files(from)
    } else {
        0
    };
    let folder = folder(&place, from, commit, &sess.name)?;
    if let Some(f) = &folder {
        move_to(sess, f);
    }
    let boxed = sess.remote;
    let undo = |db: &mut Db, task: Option<&TaskRecord>, id: &str| {
        if let Some(t) = task {
            let _ = db.undo_promote_member(&t.id, &parent.id, role);
        }
        if boxed {
            let _ = db.remote_want_end(id);
        }
        let _ = db.forget_member(id);
        if let Some(t) = task {
            let _ = std::fs::remove_dir_all(paths::task_dir(&t.id));
        }
        // Written by `session::spawn` before it starts tmux.
        let _ = std::fs::remove_file(paths::prompts_dir().join(format!("{id}.md")));
        if let Some(f) = &folder {
            f.undo();
        }
    };

    let label = Target {
        backend: sess.backend,
        model: sess.model.clone(),
    }
    .label();
    let phase = phase_of(db, parent, role);
    let task = db
        .add_member(&parent.id, &sess.id, role)
        .and_then(|()| db.promote_member(&sess.id, parent, &phase, Some(&label)));
    let task = match task {
        Ok(task) => task,
        Err(e) => {
            undo(db, None, &sess.id);
            return Err(format!("task DB write failed: {e}"));
        }
    };

    let parent_title = lead::task_title(db, parent);
    let orch = orchestrator_session(db, &parent.id);
    let plan = write_plan(
        &task.id,
        &Facts {
            title: &sess.display_title(),
            parent: &parent_title,
            parent_id: &parent.id,
            parent_session: orch.as_ref().map_or("", |o| &o.id),
            parent_dir: orch.as_ref().map(|o| Path::new(&o.worktree_path)),
            place: &place,
            old_dir: from,
            commit,
            dir: Path::new(&sess.worktree_path),
            branch: sess.branch.as_deref().unwrap_or_default(),
            // None of them are its own, so it has none to move.
            uncommitted: 0,
            brief: Some(brief).filter(|b| reaches(sess, &parent.id, b)),
            started: true,
            remote: sess.remote,
        },
    );
    sess.prompt.push_str(&format!(
        "You have a card of your own, a sub-task of \"{parent_title}\". Read {} too: it says which folder to work in and how to report.\n",
        plan.display()
    ));
    if let Err(e) = session::spawn(sess) {
        undo(db, Some(&task), &sess.id);
        return Err(format!("{} spawn failed: {e}", sess.backend.as_str()));
    }
    session::save_session(sess);
    Ok(Card {
        task,
        from: start.dir.clone(),
        commit: start.commit.clone(),
        uncommitted,
    })
}

/// Write the plan.md of the sub-task `task_id`. Returns its path.
fn write_plan(task_id: &str, f: &Facts) -> PathBuf {
    let plan = docs::path(task_id, Role::Orchestrator.doc());
    let written = std::fs::create_dir_all(paths::task_dir(task_id))
        .and_then(|()| std::fs::write(&plan, plan_text(f)));
    if let Err(e) = written {
        eprintln!("cannot write {}: {e}", plan.display());
    }
    plan
}

/// Make `f` the folder of `sess`.
fn move_to(sess: &mut Session, f: &Folder) {
    sess.worktree_path = f.path.display().to_string();
    sess.repo_root = Some(f.repo.root.display().to_string());
    sess.base_ref = Some(f.repo.base_ref.clone());
    sess.branch = Some(f.branch.clone());
}

/// The phase a sub-task made for a worker of `role` starts in.
fn phase_of(db: &Db, parent: &TaskRecord, role: Role) -> String {
    db.phases()
        .of_role(role)
        .map_or_else(|| parent.phase.clone(), |p| p.key.clone())
}

/// What `check` found out about a worker.
struct Checked {
    role: Role,
    /// None when its agent is stopped.
    state: Option<PaneState>,
    place: Place,
}

/// Everything about the worker `sess` of `parent` that could refuse its
/// promotion. Changes nothing.
fn check(
    db: &Db,
    parent: &TaskRecord,
    sess: &Session,
    worktree: Option<&Path>,
) -> Result<Checked, String> {
    let name = &sess.name;
    let role = check_session(db, parent, sess)?;
    if switch::native_transcript(sess).is_none() {
        return Err(format!(
            "{name} has no conversation yet; try again in a moment"
        ));
    }
    let state = commands::agent_alive(name).then(|| pane_state(name));
    if state == Some(PaneState::Waiting) {
        return Err(format!(
            "{name} is stopped at a prompt; answer it first, then promote it"
        ));
    }
    let place = place(sess, worktree, &session::load_sessions())?;
    Ok(Checked { role, state, place })
}

/// Move the stopped `sess` to its folder and to a sub-task of its own. An
/// error leaves no new worktree and no new task.
fn move_out(
    db: &mut Db,
    parent: &TaskRecord,
    role: Role,
    sess: &mut Session,
    place: &Place,
    title: Option<&str>,
    brief: Option<&Path>,
) -> Result<Moved, String> {
    let old_dir = PathBuf::from(&sess.worktree_path);
    let work = (*place == Place::Boxed)
        .then(|| remote::work_here(db, sess))
        .transpose()?;
    // Only a worker that gets a new worktree leaves edits behind.
    let uncommitted = if matches!(place, Place::New | Place::Boxed) {
        uncommitted_files(&old_dir)
    } else {
        0
    };
    let commit = work.as_ref().map(|w| w.head.as_str());
    let folder = folder(place, &old_dir, commit, &sess.name)?;
    if let (Some(w), Some(f)) = (&work, &folder) {
        let failed = match work::apply(&f.path, w, None) {
            Ok(work::Applied::Changed(_)) => {
                Some("the work of its Sailbox does not fit the new worktree".into())
            }
            Ok(_) => None,
            Err(e) => Some(e),
        };
        if let Some(e) = failed {
            f.undo();
            return Err(e);
        }
    }
    let task = settle(
        db,
        parent,
        role,
        sess,
        folder.as_ref(),
        title,
        work.as_ref().map(|w| (w, brief)),
    );
    if let (Err(_), Some(f)) = (&task, &folder) {
        f.undo();
    }
    Ok(Moved {
        task: task?,
        uncommitted,
        folder,
    })
}

/// The role of `sess` in `parent`, or why it is no worker to promote.
fn check_session(db: &Db, parent: &TaskRecord, sess: &Session) -> Result<Role, String> {
    let name = &sess.name;
    let role = match db.task_for_session(&sess.id) {
        Some((t, Role::Orchestrator)) if t.id == parent.id => {
            return Err(format!(
                "{name} is the task's orchestrator; only a worker becomes a sub-task"
            ))
        }
        Some((t, role)) if t.id == parent.id => role,
        _ => return Err(format!("{name} is not a worker of this task")),
    };
    let phases = db.phases();
    if phases.is_last(&parent.phase) {
        return Err(format!(
            "the task is in {}; move it back before promoting a worker",
            phases.label(&parent.phase)
        ));
    }
    if sess.backend == Backend::Codex {
        return Err(format!(
            "{name} runs on Codex, which promote does not support; start the part with orchestra spawn --sub"
        ));
    }
    Ok(role)
}

/// Where `sess` runs as a sub-task: in `worktree` if given, which no
/// session of `all` may use, else in its own or a new one. A worker on a
/// Sailbox always gets a new one.
fn place(sess: &Session, worktree: Option<&Path>, all: &[Session]) -> Result<Place, String> {
    if sess.remote {
        return match worktree {
            Some(_) => Err(format!(
                "--worktree is for a worker on this machine; {} runs on a Sailbox and gets a new one",
                sess.name
            )),
            None => Ok(Place::Boxed),
        };
    }
    let old = Path::new(&sess.worktree_path);
    let Some(dir) = worktree else {
        let stays = sess.owned_worktree().is_some() || !repo::is_inside_repo(old);
        return Ok(if stays { Place::Stay } else { Place::New });
    };
    let shown = dir.display();
    let dir =
        std::fs::canonicalize(dir).map_err(|_| format!("--worktree {shown} does not exist"))?;
    let top = repo::git(&dir, &["rev-parse", "--show-toplevel"])
        .and_then(|top| std::fs::canonicalize(top).ok())
        .ok_or_else(|| format!("--worktree {shown} is not in a git repository"))?;
    let root =
        |dir: &Path| repo::detect(dir).map(|r| std::fs::canonicalize(&r.root).unwrap_or(r.root));
    let new_root = root(&top);
    if new_root.is_none() || new_root != root(old) {
        return Err(format!("--worktree {shown} belongs to another repository"));
    }
    if new_root.as_deref() == Some(top.as_path()) {
        return Err(format!(
            "--worktree {shown} is the main checkout; the sub-task needs a worktree of its own"
        ));
    }
    let uses = |s: &&Session| std::fs::canonicalize(&s.worktree_path).is_ok_and(|p| p == top);
    if let Some(s) = all.iter().chain([sess]).find(uses) {
        return Err(format!("{shown} is the worktree of {}", s.name));
    }
    let branch = worktree::current_branch(&top)
        .ok_or_else(|| format!("{shown} has no branch checked out"))?;
    Ok(Place::Adopt(top, branch))
}

/// The worktree of `place`; a new one is made at `commit`, else at the last
/// commit of `old_dir`.
fn folder(
    place: &Place,
    old_dir: &Path,
    commit: Option<&str>,
    name: &str,
) -> Result<Option<Folder>, String> {
    if *place == Place::Stay {
        return Ok(None);
    }
    let repo = repo::detect(old_dir)
        .ok_or_else(|| format!("{} is not in a git repository", old_dir.display()))?;
    if let Place::Adopt(path, branch) = place {
        return Ok(Some(Folder {
            repo,
            path: path.clone(),
            branch: branch.clone(),
            created: false,
        }));
    }
    let commit = commit
        .map(str::to_string)
        .or_else(|| repo::git(old_dir, &["rev-parse", "HEAD"]))
        .ok_or_else(|| {
            format!(
                "{} has no commit yet, so there is nothing to branch from",
                old_dir.display()
            )
        })?;
    let made = worktree::create_worktree_from(&repo, name, Some(&commit))
        .map_err(|e| format!("worktree failed: {e}"))?;
    for w in &made.warnings {
        eprintln!("{w}");
    }
    Ok(Some(Folder {
        repo,
        path: made.path,
        branch: made.branch,
        created: true,
    }))
}

/// Point the stopped `sess` at its new folder and make it the orchestrator
/// of a new sub-task. The database comes last, so an error leaves only `sess`
/// to put back. `work`: what its new folder has from its Sailbox.
fn settle(
    db: &mut Db,
    parent: &TaskRecord,
    role: Role,
    sess: &mut Session,
    folder: Option<&Folder>,
    title: Option<&str>,
    boxed: Option<(&work::Snap, Option<&Path>)>,
) -> Result<TaskRecord, String> {
    let target = Target {
        backend: sess.backend,
        model: sess.model.clone(),
    };
    // Before the folder changes: it finds the conversation by the folder,
    // marks the session as resumed and records the conversation's id.
    switch::switch(sess, &target)?;
    if let Some(f) = folder {
        move_to(sess, f);
    }
    if let Some(t) = title.map(str::trim).filter(|t| !t.is_empty()) {
        sess.title = Some(t.to_string());
    }
    // Before the DB write: a crash in between leaves the parent's hashes to
    // the new sub-task. A failed write puts them back.
    let forgotten = boxed.map(|(_, brief)| {
        let brief: Vec<PathBuf> = brief.map(Path::to_path_buf).into_iter().collect();
        let briefs = remote::briefs_in(&paths::task_dir(&parent.id), &parent.id, &brief);
        remote::forget_sync(&sess.id, &briefs)
    });
    let phase = phase_of(db, parent, role);
    let task = match db.promote_member(&sess.id, parent, &phase, Some(&target.label())) {
        Ok(task) => task,
        Err(e) => {
            if let Some(before) = forgotten {
                remote::restore_sync(&sess.id, before);
            }
            return Err(format!("task DB write failed: {e}"));
        }
    };
    if let Some((w, _)) = boxed {
        remote::moved_out(db, sess, w);
    }
    // `promote` notices a delete once it has resumed the session.
    save_whole(sess);
    Ok(task)
}

/// How many files `git status` lists in `dir`; 0 outside a repo.
fn uncommitted_files(dir: &Path) -> usize {
    repo::git(dir, &["status", "--porcelain"]).map_or(0, |s| s.lines().count())
}

/// The brief `sess` was last handed as a worker of `task_id`.
fn brief_of(db: &Db, task_id: &str, sess: &Session) -> Option<PathBuf> {
    db.worker_briefs(task_id)
        .into_iter()
        .rfind(|b| b.session_id == sess.id)
        .map(|b| PathBuf::from(b.path))
        .or_else(|| brief_in_prompt(&sess.prompt))
}

/// Whether `sess` can read `brief`: a box has no files of the task `parent` but
/// the briefs among its documents.
fn reaches(sess: &Session, parent: &str, brief: &Path) -> bool {
    !sess.remote || remote::document_in(&paths::task_dir(parent), brief).is_some()
}

/// The brief a worker's first prompt names (`task::worker_prompt`).
pub(crate) fn brief_in_prompt(prompt: &str) -> Option<PathBuf> {
    prompt
        .lines()
        .find_map(|l| l.strip_prefix("Your brief: "))
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
}

/// What the sub-task's plan.md says.
struct Facts<'a> {
    title: &'a str,
    parent: &'a str,
    parent_id: &'a str,
    /// Id of the parent's orchestrator session (a name can change).
    parent_session: &'a str,
    /// The folder of the parent's orchestrator.
    parent_dir: Option<&'a Path>,
    place: &'a Place,
    old_dir: &'a Path,
    /// `Start::commit`.
    commit: Option<&'a str>,
    dir: &'a Path,
    branch: &'a str,
    uncommitted: usize,
    brief: Option<&'a Path>,
    /// Started as a sub-task (`start_apart`), not promoted to one.
    started: bool,
    /// It runs on a Sailbox.
    remote: bool,
}

/// How a promoted worker, and one started apart, got its card.
const PROMOTED: &str = "You were a worker of that task; orchestra made you a sub-task (`orchestra task worker promote`). Your conversation and your brief stay the same.";
const STARTED: &str = "The orchestrator of that task started you next to its other workers, so orchestra gave you a card of your own. Do what your brief says.";

fn plan_text(f: &Facts) -> String {
    let (dir, old) = (f.dir.display().to_string(), f.old_dir.display().to_string());
    let branch = f.branch;
    let folder = match f.place {
        Place::New => {
            let start = match f.commit {
                Some(c) => format!(
                    "commit {}, the last one of the worker you replace",
                    c.get(..8).unwrap_or(c)
                ),
                None => format!("the last commit of {old}"),
            };
            format!("{dir}, your own worktree on branch `{branch}`. Work and commit only there; the parent merges that branch. It starts at {start}.")
        }
        Place::Boxed => {
            // Inside the old folder: `move_script` makes no link.
            let link = if f.dir.starts_with(f.old_dir) {
                String::new()
            } else {
                format!("; {old} is now a link to it")
            };
            format!("{dir}, your own worktree on branch `{branch}`. Orchestra moved your repo there as it was, uncommitted files included{link}. Work and commit only there; the parent merges that branch. If you were asked to merge {}/wip, do not: that was the parent's folder.", remote::host::IN)
        }
        Place::Adopt(..) => format!("{dir}, the worktree you made, on branch `{branch}`. Work and commit only there; the parent merges that branch."),
        Place::Stay if f.started => format!("{dir}, the same as the parent's orchestrator."),
        Place::Stay => format!("{dir}, as before."),
    };
    let current = match f.parent_dir {
        Some(_) if f.remote && !branch.is_empty() => CURRENT_REMOTE.to_string(),
        // Without a branch it shares the parent's folder, or is in no repo.
        Some(parent) if !branch.is_empty() => {
            CURRENT.replace("{{parent_dir}}", &parent.display().to_string())
        }
        _ => String::new(),
    };
    let edits = if *f.place == Place::New && f.uncommitted > 0 && !f.remote {
        EDITS
            .replace("{{old}}", &old)
            .replace("{{new}}", &dir)
            .replace("{{n}}", &f.uncommitted.to_string())
    } else {
        String::new()
    };
    let brief = f.brief.map_or_else(
        || "none recorded; it is in your conversation".to_string(),
        |b| b.display().to_string(),
    );
    let report = if f.brief.is_some() {
        "Through the status line of your brief: \"waiting_for: orchestrator\" there still means the parent's orchestrator."
    } else if f.remote {
        "With `orchestra project notify \"<text>\"`: say when you are done or blocked."
    } else {
        "With the command in the next line: say when you are done or blocked."
    };
    let ask = match (f.remote, f.brief) {
        (false, _) => ASK,
        (true, Some(_)) => ASK_REMOTE,
        (true, None) => "",
    };
    TEMPLATE
        .replace("{{origin}}", if f.started { STARTED } else { PROMOTED })
        .replace("{{folder}}", &folder)
        .replace("{{current}}", &current)
        .replace("{{brief}}", &brief)
        .replace("{{edits}}", &edits)
        .replace("{{report}}", report)
        .replace("{{ask}}", ask)
        .replace("{{parent_id}}", f.parent_id)
        .replace("{{parent_session}}", f.parent_session)
        .replace("{{parent}}", f.parent)
        .replace("{{title}}", f.title)
}

/// What the worker is told once it is a sub-task.
fn message(title: &str, parent: &str, plan: &Path, was_working: bool) -> String {
    let mut text = format!(
        "[orchestra] You are now a sub-task with your own card: \"{title}\", under \"{parent}\". Your conversation goes on. Read {} now: it says which folder to work in and how to report. Then carry on with your work.",
        plan.display()
    );
    if was_working {
        text.push_str(" You were stopped in the middle of a turn: check what your last step did before you repeat it.");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::IngestKind;
    use crate::db::WorkerBrief;
    use crate::repo::tests::sh;

    fn sess(name: &str, dir: &Path) -> Session {
        Session::new(
            name.into(),
            "p".into(),
            dir.display().to_string(),
            Backend::Claude,
        )
    }

    /// A repo with one commit, and worktrees `shared` and `mine` of it.
    fn repo_with_worktrees(tmp: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let tmp = std::fs::canonicalize(tmp).unwrap();
        let (main, shared, mine) = (tmp.join("main"), tmp.join("shared"), tmp.join("mine"));
        std::fs::create_dir(&main).unwrap();
        sh(&main, &["init", "-q"]);
        sh(&main, &["commit", "-q", "--allow-empty", "-m", "x"]);
        for (dir, branch) in [(&shared, "shared"), (&mine, "mine")] {
            let dir = dir.to_str().unwrap();
            sh(&main, &["worktree", "add", "-q", "-b", branch, dir]);
        }
        (main, shared, mine)
    }

    #[test]
    fn brief_in_prompt_reads_the_worker_prompt() {
        let brief = Path::new("/x/brief-chat.md");
        let prompt = crate::task::worker_prompt(Role::Implementer, "T", "t1", brief);
        assert_eq!(brief_in_prompt(&prompt).as_deref(), Some(brief));
        assert_eq!(brief_in_prompt("do x"), None);
    }

    #[test]
    fn brief_of_prefers_the_one_handed_last() {
        let mut db = Db::open_in_memory().unwrap();
        let task = db
            .create_task("o1", "default", IngestKind::Feature, "plan", None)
            .unwrap();
        let mut worker = sess("w", Path::new("/r"));
        worker.prompt = "Your brief: /x/first.md\n".into();
        let brief = |db: &Db| brief_of(db, &task.id, &worker).unwrap();
        assert_eq!(brief(&db), Path::new("/x/first.md"));
        let handed = WorkerBrief {
            path: "/x/second.md".into(),
            role: Role::Implementer,
            session_id: worker.id.clone(),
        };
        db.set_worker_brief(&task.id, &handed).unwrap();
        assert_eq!(brief(&db), Path::new("/x/second.md"));
    }

    #[test]
    fn place_of_a_worker() {
        let tmp = tempfile::tempdir().unwrap();
        let (main, shared, mine) = repo_with_worktrees(tmp.path());
        let worker = sess("w", &shared);
        assert_eq!(place(&worker, None, &[]), Ok(Place::New));
        let mut boxed = sess("w", &shared);
        boxed.remote = true;
        assert_eq!(place(&boxed, None, &[]), Ok(Place::Boxed));
        assert_eq!(
            place(&boxed, Some(&mine), &[]).unwrap_err(),
            "--worktree is for a worker on this machine; w runs on a Sailbox and gets a new one"
        );
        let plain = tempfile::tempdir().unwrap();
        assert_eq!(place(&sess("w", plain.path()), None, &[]), Ok(Place::Stay));
        let mut own = sess("w", &shared);
        own.repo_root = Some(main.display().to_string());
        own.branch = Some("shared".into());
        assert_eq!(place(&own, None, &[]), Ok(Place::Stay));

        let orch = [sess("o", &shared)];
        let at = |dir: &Path, all: &[Session]| place(&worker, Some(dir), all);
        assert_eq!(
            at(&mine, &orch),
            Ok(Place::Adopt(mine.clone(), "mine".into()))
        );
        let fails = |dir: &Path, all: &[Session], why: &str| {
            let e = at(dir, all).unwrap_err();
            assert!(e.contains(why), "{e}");
        };
        fails(&main.join("none"), &orch, "does not exist");
        fails(plain.path(), &orch, "is not in a git repository");
        let other = tempfile::tempdir().unwrap();
        sh(other.path(), &["init", "-q"]);
        fails(other.path(), &orch, "belongs to another repository");
        fails(&main, &orch, "is the main checkout");
        fails(&shared, &orch, "is the worktree of o");
        fails(&shared, &[], "is the worktree of w");
        fails(&mine, &[sess("x", &mine)], "is the worktree of x");
        sh(&mine, &["checkout", "-q", "--detach"]);
        fails(&mine, &orch, "has no branch checked out");
    }

    #[test]
    fn check_refuses_non_workers() {
        let mut db = Db::open_in_memory().unwrap();
        let orch = sess("o", Path::new("/r"));
        let mut worker = sess("w", Path::new("/r"));
        let task = db
            .create_task(&orch.id, "default", IngestKind::Feature, "plan", None)
            .unwrap();
        let e = check_session(&db, &task, &orch).unwrap_err();
        assert_eq!(
            e,
            "o is the task's orchestrator; only a worker becomes a sub-task"
        );
        let e = check_session(&db, &task, &worker).unwrap_err();
        assert_eq!(e, "w is not a worker of this task");
        db.add_member(&task.id, &worker.id, Role::Tester).unwrap();
        assert_eq!(check_session(&db, &task, &worker), Ok(Role::Tester));

        let done = TaskRecord {
            phase: "done".into(),
            ..task.clone()
        };
        let e = check_session(&db, &done, &worker).unwrap_err();
        assert_eq!(
            e,
            "the task is in Done; move it back before promoting a worker"
        );
        worker.backend = Backend::Codex;
        let e = check_session(&db, &task, &worker).unwrap_err();
        assert!(e.starts_with("w runs on Codex"), "{e}");
        worker.backend = Backend::Claude;
        worker.remote = true;
        assert_eq!(check_session(&db, &task, &worker), Ok(Role::Tester));
    }

    #[test]
    fn plan_text_says_where_and_how() {
        let full = |started: bool,
                    place: &Place,
                    uncommitted: usize,
                    brief: Option<&Path>,
                    commit: Option<&str>| {
            let t = plan_text(&Facts {
                title: "chat",
                parent: "GUI",
                parent_id: "p1",
                parent_session: "s1",
                parent_dir: Some(Path::new("/orch")),
                place,
                old_dir: Path::new("/old"),
                commit,
                dir: Path::new("/new"),
                branch: if *place == Place::Stay {
                    ""
                } else {
                    "worktree-w"
                },
                uncommitted,
                brief,
                started,
                remote: false,
            });
            assert!(!t.contains("{{"), "{t}");
            assert_eq!(docs::parse_status(&t).unwrap().state, "in_progress");
            assert!(t.contains("orchestra resume s1 "), "{t}");
            t
        };
        let plan = |started: bool, place: &Place, uncommitted: usize, brief: Option<&Path>| {
            full(started, place, uncommitted, brief, None)
        };
        let text = |place: &Place, uncommitted: usize, brief: Option<&Path>| {
            plan(false, place, uncommitted, brief)
        };
        let brief = Some(Path::new("/x/brief.md"));
        let t = text(&Place::New, 2, brief);
        assert!(t.contains("## First: move your uncommitted edits"), "{t}");
        assert!(t.contains("/old has 2 uncommitted file(s)"), "{t}");
        assert!(t.contains("/new, your own worktree on branch `worktree-w`"));
        assert!(t.contains("**Brief:** /x/brief.md"), "{t}");
        assert!(t.contains("the parent.\n\n## How to report"), "{t}");
        assert!(!text(&Place::New, 0, brief).contains("## First"));
        let t = text(&Place::Stay, 2, brief);
        assert!(t.contains("**Folder:** /new, as before."), "{t}");
        assert!(!t.contains("## First"), "{t}");
        let t = text(&Place::New, 0, None);
        assert!(t.contains("none recorded"), "{t}");
        assert!(t.contains("With the command in the next line"), "{t}");
        assert!(t.contains("You were a worker of that task"), "{t}");

        let t = plan(true, &Place::New, 0, brief);
        for want in [
            "a sub-task of \"GUI\" (task p1)",
            "started you next to its other workers",
            "/new, your own worktree on branch `worktree-w`",
            "**Brief:** /x/brief.md",
        ] {
            assert!(t.contains(want), "{want}: {t}");
        }
        assert!(!t.contains("promote"), "{t}");
        let t = plan(true, &Place::Stay, 0, brief);
        assert!(!t.contains("as before"), "{t}");

        let merge = "`git merge \"$(git -C /orch rev-parse HEAD)\"`";
        let adopt = Place::Adopt("/new".into(), "worktree-w".into());
        for started in [false, true] {
            for place in [&Place::New, &adopt] {
                let t = plan(started, place, 0, brief);
                assert!(t.contains(merge), "{t}");
                assert!(t.contains(".\n- **Current code:**"), "{t}");
                assert!(t.contains("rebuild.\n- **Brief:**"), "{t}");
            }
            let t = plan(started, &Place::Stay, 0, brief);
            assert!(!t.contains("Current code"), "{t}");
        }
        let t = full(true, &Place::New, 0, brief, Some("0123456789abcdef"));
        assert!(
            t.contains("It starts at commit 01234567, the last one of the worker you replace."),
            "{t}"
        );
    }

    #[test]
    fn plan_text_for_a_sailbox() {
        let text_in = |dir: &str, place: &Place, brief: Option<&Path>| {
            let t = plan_text(&Facts {
                title: "chat",
                parent: "GUI",
                parent_id: "p1",
                parent_session: "s1",
                parent_dir: Some(Path::new("/orch")),
                place,
                old_dir: Path::new("/old"),
                commit: None,
                dir: Path::new(dir),
                branch: "worktree-w",
                uncommitted: 2,
                brief,
                started: *place == Place::New,
                remote: true,
            });
            assert!(!t.contains("{{"), "{t}");
            for want in [
                "`git merge \"$(orchestra task parent-commit)\"`",
                &format!("{dir}, your own worktree on branch `worktree-w`"),
            ] {
                assert!(t.contains(want), "{want}: {t}");
            }
            // Neither works in a box.
            for not in ["orchestra resume", "git -C", "## First"] {
                assert!(!t.contains(not), "{not}: {t}");
            }
            t
        };
        let text = |place: &Place, brief| text_in("/new", place, brief);
        let brief = Some(Path::new("/x/brief.md"));
        for place in [&Place::New, &Place::Boxed] {
            let t = text(place, brief);
            assert!(t.contains("under \"## For the orchestrator\""), "{t}");
            assert!(t.contains("documents.\n- When the work is finished"), "{t}");
        }
        assert!(text(&Place::Boxed, brief).contains("included; /old is now a link to it. Work"));
        let inside = text_in("/old/w", &Place::Boxed, brief);
        assert!(inside.contains("files included. Work"), "{inside}");
        assert!(!inside.contains("link to it"), "{inside}");
        let t = text(&Place::Boxed, None);
        assert!(!t.contains("For the orchestrator"), "{t}");
        assert!(
            t.contains("With `orchestra project notify \"<text>\"`: say when you are done or blocked.\n- When"),
            "{t}"
        );
    }
}
