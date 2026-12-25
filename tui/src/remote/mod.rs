// remote/ — Agents on Sailboxes. A remote session keeps its tmux pane here;
// the pane runs `orchestra remote-link` (link.rs), which shows the terminal
// that `orchestra remote-host` (host.rs) holds in the box. Everything that
// reads a pane, a transcript or a document works as for a local session.
//
//   setup.rs  makes a box and fills it      work.rs   git work, both ways
//   proto.rs  frames between link and host  calls.rs  what a box may ask for

pub mod calls;
pub mod host;
pub mod link;
pub mod proto;
pub mod setup;
pub mod upkeep;
pub mod work;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::db::Db;
use crate::paths;
use crate::sailbox::Sail;
use crate::session::{sq, unix_now, Session};

/// The states of a box (`remote_boxes.state`).
pub const STARTING: &str = "starting";
pub const RUNNING: &str = "running";
pub const SLEEPING: &str = "sleeping";
pub const WAKING: &str = "waking";
pub const LOST: &str = "lost";
pub const ENDED: &str = "ended";
/// What views say when the database cannot be read.
const UNKNOWN: &str = "unknown";

/// A row of `remote_boxes`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteBox {
    /// `<install id>:<session id>:<n>`, the box's external id at Sail.
    pub external_id: String,
    pub session_id: String,
    pub box_id: String,
    pub state: String,
    pub error: String,
    pub created_at: u64,
    pub ended_at: u64,
    pub cost_nanos: u64,
    pub cost_at: u64,
    pub ran_at: u64,
    pub policy_id: String,
    pub repo_root: String,
    pub worktree: String,
    pub branch: String,
    pub last_head: String,
    pub last_tree: String,
    pub saved_at: u64,
    pub end_wanted: u64,
    pub note: String,
    /// When it was filled and an agent could start in it; 0 before.
    pub ready_at: u64,
    /// When it fell asleep with all its transcripts and documents here; 0
    /// while some may be missing.
    pub files_at: u64,
    /// Failed tries to fetch those when it was to end.
    pub files_tries: u64,
}

impl RemoteBox {
    /// Nothing has changed in the box since its work was saved.
    pub fn all_saved(&self) -> bool {
        self.state == SLEEPING && self.saved_at > 0 && self.saved_at >= self.ran_at
    }
}

/// The state for a status as Sail names it; None for one we do not know.
pub fn state_of(status: &str) -> Option<&'static str> {
    Some(match status {
        "creating" => STARTING,
        "running" | "pausing" => RUNNING,
        "sleeping" | "paused" => SLEEPING,
        "resuming" => WAKING,
        "failed" | "terminating" | "terminated" => LOST,
        _ => return None,
    })
}

/// This program, also after its file was replaced or deleted (then
/// `current_exe` names a file that is not there). With the process id: other
/// programs read it too.
pub fn own_exe() -> PathBuf {
    PathBuf::from(format!("/proc/{}/exe", std::process::id()))
}

/// The app orchestra's boxes are in.
pub fn app_name() -> &'static str {
    if crate::tmux::test_mode() {
        "orchestra-agents-test"
    } else {
        "orchestra-agents"
    }
}

/// This installation's id, made once: it tells our boxes from those of
/// another machine with the same Sail account.
pub fn install_id() -> Result<String, String> {
    install_id_in(&paths::state_dir())
}

fn install_id_in(dir: &std::path::Path) -> Result<String, String> {
    use std::io::Write;
    let path = dir.join("install-id");
    let read = || {
        std::fs::read_to_string(&path)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| uuid::Uuid::parse_str(s).is_ok())
    };
    if let Some(id) = read() {
        return Ok(id);
    }
    let failed = |e: std::io::Error| format!("cannot write {}: {e}", path.display());
    std::fs::create_dir_all(dir).map_err(failed)?;
    // Written whole, then linked: a reader never sees half of it, and of two
    // processes the first one wins.
    let id = uuid::Uuid::new_v4().to_string();
    let tmp = dir.join(format!("install-id.{id}"));
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .and_then(|mut f| f.write_all(id.as_bytes()))
        .map_err(failed)?;
    let linked = std::fs::hard_link(&tmp, &path);
    let _ = std::fs::remove_file(&tmp);
    read().ok_or_else(|| match linked {
        Err(e) => failed(e),
        Ok(()) => format!("{} holds no id", path.display()),
    })
}

/// ~/.orchestra/remote/<session id> — the link's files of one session.
pub fn dir(session_id: &str) -> PathBuf {
    paths::state_dir().join("remote").join(session_id)
}

/// Where the work of a session's box is kept in the repo here.
pub fn namespace(session_id: &str) -> String {
    let short: String = session_id.chars().take(8).collect();
    format!("refs/orchestra/remote/{short}")
}

/// Whether the last work saved for a session is only under its `namespace`,
/// because its worktree had changed.
pub fn kept_aside(session_id: &str) -> bool {
    aside_marker(session_id).exists()
}

fn aside_marker(session_id: &str) -> PathBuf {
    dir(session_id).join("kept-aside")
}

/// Where work is kept that a newer version would have replaced in
/// `namespace` although it is nowhere else.
fn kept_namespace(session_id: &str) -> String {
    let short: String = session_id.chars().take(8).collect();
    format!("refs/orchestra/kept/{short}")
}

/// How many such versions there are, for a list; empty for none.
pub fn kept_note(row: &RemoteBox) -> String {
    let under = kept_namespace(&row.session_id);
    let refs = work::git(
        Path::new(&row.repo_root),
        &["for-each-ref", "--format=%(refname)", &under],
    )
    .unwrap_or_default();
    match refs.lines().filter(|l| l.ends_with("/wip")).count() {
        0 => String::new(),
        n => format!("{n} older version(s) of its work under {under}"),
    }
}

// ---------------------------------------------------------------------------
// The documents
// ---------------------------------------------------------------------------

/// `file` as a document of the task whose directory is `dir`: a file, not a
/// link, right in it.
pub fn document_in(dir: &Path, file: &Path) -> Option<PathBuf> {
    let name = file.file_name()?.to_str()?;
    let there = file.parent()?.canonicalize().ok()?;
    let path = dir.join(name);
    // `asking-<session>` is the watcher's own record.
    let ours = there == dir.canonicalize().ok()?
        && proto::safe_name(name)
        && !name.starts_with("asking-")
        && std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file());
    ours.then_some(path)
}

/// The documents of its parent task that a session was handed as its brief:
/// key and path. Its box gets these besides its own task's documents.
pub fn briefs(db: &Db, sess: &Session) -> Vec<(String, PathBuf)> {
    let task = db.task_for_session(&sess.id).map(|(t, _)| t);
    let Some(parent) = task.and_then(|t| t.parent_id) else {
        return Vec::new();
    };
    let mut handed: Vec<PathBuf> = db
        .worker_briefs(&parent)
        .into_iter()
        .filter(|b| b.session_id == sess.id)
        .map(|b| b.path.into())
        .collect();
    // The row is written only once the session has started.
    handed.extend(crate::promote::brief_in_prompt(&sess.prompt));
    briefs_in(&paths::task_dir(&parent), &parent, &handed)
}

/// Those of `candidates` that are documents in `dir`, the task `parent`'s.
pub fn briefs_in(dir: &Path, parent: &str, candidates: &[PathBuf]) -> Vec<(String, PathBuf)> {
    let mut out: Vec<_> = candidates
        .iter()
        .filter_map(|c| document_in(dir, c))
        .filter_map(|p| {
            let name = p.file_name()?.to_str()?;
            Some((format!("brief/{parent}/{name}"), p.clone()))
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

// ---------------------------------------------------------------------------
// The work
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Saved {
    /// New work arrived.
    Done,
    /// There was nothing new.
    Same,
    /// It arrived, but the worktree had changed: it is only under
    /// `namespace`.
    Aside,
}

const MAX_WORK: u64 = 1 << 30;

type Lock = crate::lead::LockFile;

/// Nobody else brings work into `worktree`, or reads it for a box: sessions of
/// one task can share it.
fn lock_worktree(worktree: &Path) -> Result<Lock, String> {
    let real = worktree.canonicalize();
    let real = real.as_deref().unwrap_or(worktree).to_string_lossy();
    let name = format!("remote-worktree-{:016x}", setup::stable_hash(&real));
    crate::lead::lock(&name)
}

/// The locks for moving the work of a session: always in this order.
fn lock_work(worktree: &Path, session_id: &str) -> Result<(Lock, Lock), String> {
    let first = lock_worktree(worktree)?;
    let then = crate::lead::lock(&format!("remote-save-{session_id}"))?;
    Ok((first, then))
}

/// Bring the work of a session's box here, uncommitted files too. When both
/// sides changed, its agent gets the version here, to merge it in its box: the
/// result comes with a later save.
pub fn save(db: &Db, sess: &Session) -> Result<Saved, String> {
    let Some(row) = db.remote_of(&sess.id)? else {
        return Ok(Saved::Same);
    };
    let (saved, blocked) = save_work(db, &row, true)?;
    if !blocked.is_empty() {
        tell_blocked(db, sess, &blocked);
    }
    if saved == Saved::Aside {
        let pushed = Sail::open()
            .map_err(setup::said)
            .and_then(|sail| push_work(db, &sail, sess));
        // The next wake tries again.
        if let Err(e) = pushed {
            log(&format!("{}: work not sent: {e}", sess.name));
        }
    }
    Ok(saved)
}

/// `save` for a box whose session may be gone. `apply`: put it in the
/// worktree too, not only in the repo.
pub fn save_box(db: &Db, row: &RemoteBox, apply: bool) -> Result<Saved, String> {
    save_work(db, row, apply).map(|(saved, _)| saved)
}

/// `save_box`, and the files of the box for which ignored ones here are in
/// the way.
fn save_work(db: &Db, row: &RemoteBox, apply: bool) -> Result<(Saved, Vec<String>), String> {
    let _locks = lock_work(Path::new(&row.worktree), &row.session_id)?;
    let Some(row) = db
        .remote_of(&row.session_id)?
        .filter(|r| r.external_id == row.external_id)
    else {
        return Ok((Saved::Same, Vec::new()));
    };
    // No agent ran in one that was never filled.
    if row.box_id.is_empty() || row.ready_at == 0 || row.all_saved() {
        return Ok((Saved::Same, Vec::new()));
    }
    let wt = Path::new(&row.worktree);
    let repo = if wt.is_dir() {
        wt
    } else {
        Path::new(&row.repo_root)
    };
    let sail = Sail::open().map_err(setup::said)?;
    let started = unix_now();
    let ns = namespace(&row.session_id);
    let had = work::Refs::under(repo, &ns)?;
    let have = known(repo, &row, &had);
    let (snap, refs, new) = snapshot_in(&sail, &row.box_id, &row.worktree, &have)?;
    let done = |saved| {
        db.remote_set_saved(&row.external_id, &snap.head, &snap.tree, started)
            .map_err(|e| format!("DB write failed: {e}"))?;
        settle_aside(db, &row);
        Ok((saved, Vec::new()))
    };
    let same = snap.same_work(&row.last_head, &row.last_tree);
    if same && refs == had {
        return done(Saved::Same);
    }
    let file = if new {
        Some(bundle_from(&sail, &row.box_id)?)
    } else {
        None
    };
    let keep = work::Keep {
        under: kept_namespace(&row.session_id),
        agreed: &row.last_tree,
    };
    work::import(
        repo,
        file.as_ref().map(|f| f.0.as_path()),
        &ns,
        &snap,
        Some(&refs),
        Some(&keep),
    )?;
    work::branches(repo, &ns, &refs)?;
    // `same`: only another branch or a stash is new.
    if same || !apply || !wt.is_dir() {
        return done(Saved::Done);
    }
    match work::apply(wt, &snap, Some((&row.last_head, &row.last_tree)))? {
        work::Applied::Done => done(Saved::Done),
        work::Applied::Same => done(Saved::Same),
        work::Applied::Changed(blocked) => {
            let mut note = format!("its work is at {ns}/wip, not in the worktree");
            if !blocked.is_empty() {
                note += &format!(": {} ignored here", these(&blocked));
            }
            db.remote_kept_aside(&row.external_id, started, &note)
                .map_err(|e| format!("DB write failed: {e}"))?;
            let _ = host::write_whole(&aside_marker(&row.session_id), snap.head.as_bytes());
            Ok((Saved::Aside, blocked))
        }
    }
}

/// `paths`, which a box chose, for a sentence: the first one and how many more.
fn these(paths: &[String]) -> String {
    let first: String = paths[0]
        .chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .take(300)
        .collect();
    match paths.len() - 1 {
        0 => format!("{first} is"),
        1 => format!("{first} and 1 more file are"),
        n => format!("{first} and {n} more files are"),
    }
}

fn told_blocked(session_id: &str) -> PathBuf {
    dir(session_id).join("told-blocked")
}

/// Tell the agent of `sess`, once for the same files, that these keep its work
/// out of the worktree here.
fn tell_blocked(db: &Db, sess: &Session, blocked: &[String]) {
    let told = told_blocked(&sess.id);
    let paths = blocked.join("\0");
    if std::fs::read_to_string(&told).is_ok_and(|t| t == paths) {
        return;
    }
    let text = format!(
        "[orchestra] {} ignored on the main machine and there with other content, so none of your work since then is in its worktree. Take what is ignored there out of your commits (git rm --cached, then commit), or ask for it to be moved.",
        these(blocked)
    );
    crate::outbox::hold(db, sess, &text);
    let _ = host::write_whole(&told, paths.as_bytes());
}

/// The work in a box, and whether it has a bundle of what is not in `have`.
fn snapshot_in(
    sail: &Sail,
    box_id: &str,
    worktree: &str,
    have: &[String],
) -> Result<(work::Snap, work::Refs, bool), String> {
    let script = format!(
        "{} remote-snapshot {} {}",
        sq(&box_bin()),
        sq(worktree),
        have.join(" ")
    );
    let out = setup::run(sail, box_id, &script, 150)?;
    let bad = |_| "the Sailbox sent a bad snapshot".to_string();
    let v: Value = serde_json::from_str(out.trim()).map_err(bad)?;
    let snap: work::Snap = serde_json::from_value(v.clone()).map_err(bad)?;
    snap.check()?;
    let refs = serde_json::from_value(v["refs"].clone()).map_err(bad)?;
    Ok((snap, refs, !v["bundle"].is_null()))
}

/// How busy the agent in a box is, asked without a link.
fn status_of(sail: &Sail, box_id: &str) -> Result<host::Quiet, String> {
    let script = format!("{} remote-status", sq(&box_bin()));
    let out = setup::run(sail, box_id, &script, 30)?;
    serde_json::from_str(out.trim()).map_err(|_| "the Sailbox sent a bad status".into())
}

fn bundle_from(sail: &Sail, box_id: &str) -> Result<work::Temp, String> {
    let file = work::Temp::new("bundle");
    let from = paths::state_dir().join("work.bundle");
    sail.get_file(box_id, &from.to_string_lossy(), &file.0, MAX_WORK)
        .map_err(setup::said)?;
    Ok(file)
}

/// Keep the work of a box of `sess` that has no live row, next to that of the
/// session's other box: only in the repo, as an older version.
pub fn save_stray(sail: &Sail, sess: &Session, box_id: &str) -> Result<(), String> {
    let wt = Path::new(&sess.worktree_path);
    let _locks = lock_work(wt, &sess.id)?;
    let root = sess.repo_root.as_deref().map(Path::new);
    let repo = Some(wt).filter(|w| w.is_dir()).or(root).ok_or("no repo")?;
    let (snap, refs, new) = snapshot_in(sail, box_id, &sess.worktree_path, &[])?;
    let file = if new {
        Some(bundle_from(sail, box_id)?)
    } else {
        None
    };
    let ns = format!("{}/{}", kept_namespace(&sess.id), unix_now());
    let bundle = file.as_ref().map(|f| f.0.as_path());
    work::import(repo, bundle, &ns, &snap, Some(&refs), None)
}

/// The commits of a session's box that `repo` has: a bundle leaves them out.
fn known(repo: &Path, row: &RemoteBox, refs: &work::Refs) -> Vec<String> {
    let ns = namespace(&row.session_id);
    let mut have = vec![row.last_head.clone()];
    have.extend(["head", "wip"].iter().filter_map(|n| {
        let name = format!("{ns}/{n}");
        work::git(repo, &["rev-parse", "--verify", "--quiet", &name]).ok()
    }));
    have.extend(refs.heads.values().chain(&refs.stash).cloned());
    have.retain(|h| work::is_hash(h));
    have.sort();
    have.dedup();
    have
}

/// Bring the work of `sess` here before another session is made from it. What
/// to say when that did not go as it should; empty for a local session.
pub fn save_for_copy(sess: &Session) -> String {
    if !sess.remote {
        return String::new();
    }
    let db = match Db::open_default() {
        Ok(db) => db,
        Err(e) => return format!(" (its Sailbox was not asked for newer work: {e})"),
    };
    match save(&db, sess) {
        Ok(Saved::Aside) => format!(
            " (its newest work is only at {}/wip: files changed here too)",
            namespace(&sess.id)
        ),
        Ok(_) => String::new(),
        Err(e) => {
            log(&format!("{}: not saved before a copy: {e}", sess.name));
            match saved_at(&db, sess) {
                0 => " without the work in its Sailbox".into(),
                at => format!(" with its work as of {}", clock(at)),
            }
        }
    }
}

/// When the work of `sess` was last saved; 0 when it was not.
fn saved_at(db: &Db, sess: &Session) -> u64 {
    let row = db.remote_of(&sess.id).ok().flatten();
    row.map_or(0, |r| r.saved_at)
}

/// Where orchestra is in a box.
fn box_bin() -> String {
    let bin = paths::state_dir().join("bin/orchestra");
    bin.to_string_lossy().into_owned()
}

fn settle_aside(db: &Db, row: &RemoteBox) {
    if std::fs::remove_file(aside_marker(&row.session_id)).is_ok() {
        let _ = std::fs::remove_file(told_blocked(&row.session_id));
        let _ = db.remote_set_note(&row.external_id, "");
    }
}

/// Say that the work of a box that has ended waits to be merged: to the task's
/// orchestrator, or to the project's when that one had a box itself.
pub fn tell_aside(db: &Db, row: &RemoteBox) {
    let text = format!(
        "its work is saved as {0}/head and {0}/wip on the main machine, in {1}, but not in {2}, because files changed there too or ignored ones are in its way. Merge it by hand.",
        namespace(&row.session_id),
        row.repo_root,
        row.worktree
    );
    tell(db, row, &text);
}

/// Tell the orchestrator of the task `row` belongs to, or else its project's.
pub fn tell(db: &Db, row: &RemoteBox, text: &str) {
    let sess = crate::spawn::find_session(&row.session_id);
    let task = db.task_for_session(&row.session_id).map(|(t, _)| t);
    let title = sess.map_or("A deleted session".into(), |s| s.display_title());
    let orch = task
        .as_ref()
        .and_then(|t| db.orchestrator_of(&t.id))
        .and_then(|id| crate::spawn::find_session(&id))
        .filter(|s| !s.remote);
    if let Some(s) = orch {
        return crate::outbox::hold(db, &s, &format!("[orchestra] {title}: {text}"));
    }
    let project = task.as_ref().map_or("default", |t| t.project.as_str());
    let Some(lead) = crate::lead::session(db, project) else {
        return log(&format!("nobody to tell about {title}: {text}"));
    };
    let text = match &task {
        Some(t) => crate::lead::notice_text(&title, &t.id, db.phases().label(&t.phase), text),
        None => format!("[orchestra] {title}: {text}"),
    };
    crate::outbox::hold(db, &lead, &text);
}

/// Bring what changed in the worktree here to the box, before its agent goes
/// on. Work both sides changed is left to the agent to merge.
pub fn push_work(db: &Db, sail: &Sail, sess: &Session) -> Result<(), String> {
    let wt = Path::new(&sess.worktree_path);
    let _locks = lock_work(wt, &sess.id)?;
    let Some(row) = db.remote_of(&sess.id)?.filter(|_| wt.is_dir()) else {
        return Ok(());
    };
    let snap = work::snapshot(wt)?;
    if row.ready_at == 0 || snap.same_work(&row.last_head, &row.last_tree) {
        return Ok(());
    }
    let refused = dir(&sess.id).join("push-refused");
    let state = format!("{} {} {}", row.external_id, snap.head, snap.tree);
    let told = std::fs::read_to_string(&refused).is_ok_and(|t| t == state);
    if told && !merged_since(&row) {
        return Ok(());
    }
    let ns = namespace(&sess.id);
    let refs = work::Refs::default();
    let have = known(wt, &row, &refs);
    let file = work::Temp::new("bundle");
    let new = {
        let _lock = crate::lead::lock("remote-bundle")?;
        work::bundle(wt, &snap, &refs, &have, &[], &file.0)?
    };
    let there = paths::state_dir().join("in.bundle");
    let there = there.to_string_lossy();
    if new {
        sail.put_file(&row.box_id, &file.0, &there, 0o600)
            .map_err(setup::said)?;
    }
    let script = format!(
        "{} remote-apply {} {} {} {} {}",
        sq(&box_bin()),
        sq(&row.worktree),
        if new { sq(&there) } else { "-".into() },
        sq(&serde_json::to_string(&snap).map_err(|e| e.to_string())?),
        sq(&row.last_head),
        sq(&row.last_tree),
    );
    let answer = setup::run(sail, &row.box_id, &script, 150)?;
    if answer.trim() == work::Applied::Changed(Vec::new()).as_str() {
        let _ = host::write_whole(&refused, state.as_bytes());
        if told {
            return Ok(());
        }
        let text = format!(
            "[orchestra] Files in {} changed on the main machine and here. The main machine's work is at {}/wip in this repo: commit your work, run git merge {1}/wip, resolve what conflicts, then go on.",
            row.worktree,
            host::IN
        );
        crate::outbox::hold(db, sess, &text);
        return Ok(());
    }
    let _ = std::fs::remove_file(refused);
    let keep = work::Keep {
        under: kept_namespace(&sess.id),
        agreed: &row.last_tree,
    };
    work::import(wt, None, &ns, &snap, None, Some(&keep))?;
    settle_aside(db, &row);
    db.remote_set_saved(&row.external_id, &snap.head, &snap.tree, unix_now())
        .map_err(|e| format!("DB write failed: {e}"))
}

/// Where the parent task's last commit is kept in the box's repo.
const PARENT: &str = "refs/orchestra/parent";

/// Make `commit` of the repo here known in the box of `sess`.
pub fn send_commit(db: &Db, sess: &Session, commit: &str) -> Result<(), String> {
    let row = db
        .remote_of(&sess.id)?
        .filter(|r| r.ready_at > 0)
        .ok_or("its Sailbox is not ready")?;
    let wt = Path::new(&sess.worktree_path);
    let refs = work::Refs::default();
    let have = known(wt, &row, &refs);
    let snap = work::Snap {
        branch: None,
        head: commit.into(),
        wip: commit.into(),
        tree: work::git(wt, &["rev-parse", &format!("{commit}^{{tree}}")])?,
    };
    let file = work::Temp::new("bundle");
    let new = {
        let _lock = crate::lead::lock("remote-bundle")?;
        work::bundle(wt, &snap, &refs, &have, &[], &file.0)?
    };
    let sail = Sail::open().map_err(setup::said)?;
    let mut script = format!("cd {}\n", sq(&row.worktree));
    if new {
        let there = paths::state_dir().join("parent.bundle");
        let there = there.to_string_lossy();
        sail.put_file(&row.box_id, &file.0, &there, 0o600)
            .map_err(setup::said)?;
        script += &format!(
            "git fetch --quiet --no-tags --no-write-fetch-head {} refs/orchestra/out/head\n",
            sq(&there)
        );
    }
    script += &format!("git update-ref {PARENT} {}", sq(commit));
    setup::run(&sail, &row.box_id, &script, 150).map(|_| ())
}

/// What the box of `sess` holds, saved here first: for a new worktree.
pub fn work_here(db: &Db, sess: &Session) -> Result<work::Snap, String> {
    if let Some(row) = db.remote_of(&sess.id)? {
        // Not `save`: that would also send the box a version to merge.
        save_box(db, &row, true)
            .map_err(|e| format!("the work in its Sailbox could not be saved: {e}"))?;
    }
    let ns = namespace(&sess.id);
    let find = |name: &str| {
        let rev = format!("{ns}/{name}");
        work::git(
            Path::new(&sess.worktree_path),
            &["rev-parse", "--verify", "--quiet", &rev],
        )
        .map_err(|_| "no work of its Sailbox is here".to_string())
    };
    let snap = work::Snap {
        branch: None,
        head: find("head")?,
        wip: find("wip")?,
        tree: find("wip^{tree}")?,
    };
    // One that was never filled replaces a lost one, whose work this is.
    let stale = db.remote_of(&sess.id)?.is_some_and(|r| {
        r.ready_at > 0 && !kept_aside(&sess.id) && !snap.same_work(&r.last_head, &r.last_tree)
    });
    if stale {
        return Err(
            "the newest work of its Sailbox is not here; try again after its next turn".into(),
        );
    }
    Ok(snap)
}

/// The new worktree of `sess` holds `snap`: nothing is kept aside any more.
pub fn moved_out(db: &Db, sess: &Session, snap: &work::Snap) {
    match db.remote_of(&sess.id) {
        Ok(Some(row)) => {
            let _ = db.remote_set_saved(&row.external_id, &snap.head, &snap.tree, row.saved_at);
            settle_aside(db, &row);
        }
        _ => {
            for file in [aside_marker(&sess.id), told_blocked(&sess.id)] {
                let _ = std::fs::remove_file(file);
            }
        }
    }
    // Of the old folder: the next start fills the box again.
    for name in ["started", "push-refused"] {
        let _ = std::fs::remove_file(dir(&sess.id).join(name));
    }
}

/// Forget what both sides had: the session gets another task and folder. Not
/// for `briefs`, which it keeps: its agent may write one until its host is
/// stopped, and that version is known as the newer one by what both had.
/// Returns what was there before, for `restore_sync`.
pub fn forget_sync(session_id: &str, briefs: &[(String, PathBuf)]) -> Option<Vec<u8>> {
    let docs = dir(session_id).join("docs.json");
    let before = std::fs::read(&docs).ok();
    let had = before
        .as_ref()
        .and_then(|t| serde_json::from_slice(t).ok())
        .unwrap_or_default();
    let kept = as_briefs(&had, briefs);
    let written = !kept.is_empty()
        && serde_json::to_vec(&kept).is_ok_and(|t| host::write_whole(&docs, &t).is_ok());
    if !written {
        let _ = std::fs::remove_file(docs);
    }
    before
}

/// Undo `forget_sync`, which returned `before`: the session stays where it was.
pub fn restore_sync(session_id: &str, before: Option<Vec<u8>>) {
    let docs = dir(session_id).join("docs.json");
    let _ = match before {
        Some(bytes) => host::write_whole(&docs, &bytes),
        None => std::fs::remove_file(docs),
    };
}

/// The hashes in `had`, of documents of its own task, that go on under the
/// keys of `briefs`.
fn as_briefs(had: &BTreeMap<String, u64>, briefs: &[(String, PathBuf)]) -> BTreeMap<String, u64> {
    let kept = briefs.iter().filter_map(|(key, path)| {
        let name = path.file_name()?.to_str()?;
        Some((key.clone(), *had.get(name)?))
    });
    kept.collect()
}

/// Whether new work came from the box since it refused ours: it may have
/// merged it.
fn merged_since(row: &RemoteBox) -> bool {
    let refused = dir(&row.session_id).join("push-refused");
    std::fs::metadata(refused).is_ok_and(|m| proto::mtime_ms(&m) / 1000 < row.saved_at)
}

/// A box is gone and orchestra did not end it.
pub fn lost(db: &Db, row: &RemoteBox, why: &str) {
    log(&format!("{} {} lost: {why}", row.session_id, row.box_id));
    let _ = db.remote_set_state(&row.external_id, LOST, why);
    let _ = db.remote_ended(&row.external_id, crate::session::unix_now());
}

// ---------------------------------------------------------------------------
// Asking the link
// ---------------------------------------------------------------------------

/// `f` with the path of a link's socket. A socket's path has at most 107
/// bytes, which a long HOME would exceed: so it is named through the open
/// directory.
fn link_socket<T>(id: &str, f: impl Fn(&Path) -> std::io::Result<T>) -> std::io::Result<T> {
    use std::os::fd::AsRawFd;
    let open = std::fs::File::open(dir(id))?;
    f(Path::new(&format!(
        "/proc/self/fd/{}/link.sock",
        open.as_raw_fd()
    )))
}

/// Ask the link of `sess` for something (see link.rs) and wait for it. A link
/// that is only starting is waited for.
pub fn ask(sess: &Session, what: &str, limit: Duration) -> Result<Value, String> {
    use std::io::{BufRead, BufReader, Write};
    let started = Instant::now();
    let mut s = loop {
        match link_socket(&sess.id, |p| std::os::unix::net::UnixStream::connect(p)) {
            Ok(s) => break s,
            Err(_)
                if started.elapsed() < Duration::from_secs(10)
                    && crate::session::tmux_alive(&sess.name) =>
            {
                std::thread::sleep(Duration::from_millis(100))
            }
            Err(_) => return Err("its pane does not run".into()),
        }
    };
    let failed = |e: std::io::Error| format!("no answer from its pane: {e}");
    s.set_read_timeout(Some(limit)).map_err(failed)?;
    writeln!(s, "{}", json!({"cmd": what})).map_err(failed)?;
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).map_err(failed)?;
    let v: Value = serde_json::from_str(&line).map_err(|_| "its pane ended".to_string())?;
    if v["ok"] == true {
        return Ok(v);
    }
    Err(v["error"].as_str().unwrap_or("it failed").to_string())
}

/// Wake the box of `sess`, so that keys typed into its pane reach the agent
/// and its screen is as it is now. Nothing to do for a local session.
pub fn wake(sess: &Session) -> Result<(), String> {
    if !sess.remote {
        return Ok(());
    }
    ask(sess, "wake", Duration::from_secs(90)).map(|_| ())
}

/// `wake` for the session with this tmux name.
pub fn wake_named(name: &str) -> Result<(), String> {
    match crate::spawn::find_session(name) {
        Some(s) => wake(&s),
        None => Ok(()),
    }
}

/// Have the images that `text` names sent to the box of `sess`.
pub fn send_images(sess: &Session, text: &str) {
    let uploads = paths::uploads_dir();
    for file in crate::uploads::attached(text) {
        let Some(name) = file.file_name().filter(|_| file.parent() == Some(&uploads)) else {
            continue;
        };
        let Ok(bytes) = std::fs::read(&file) else {
            continue;
        };
        let _ = host::write_whole(&dir(&sess.id).join("push").join(name), &bytes);
    }
}

/// What the link needs to start the agent of a session.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct StartSpec {
    /// `<backend and model>-<conversation>`.
    pub run: String,
    pub script: String,
    /// The same for a conversation that has begun, when `script` begins one.
    pub again: String,
    pub cwd: String,
    pub env: BTreeMap<String, String>,
    /// Only to fetch what the box still has: a lost one is not replaced.
    #[serde(default)]
    pub fetch: bool,
}

/// Names an agent, its model and its conversation.
pub fn run_name(sess: &Session) -> String {
    let what = format!(
        "{} {}",
        sess.backend.as_str(),
        sess.model.as_deref().unwrap_or_default()
    );
    let id = sess.external_id.as_deref().unwrap_or(&sess.id);
    format!("{:016x}-{id}", setup::stable_hash(&what))
}

/// Whether the agent of run `has`, now in conversation `claude_id`, is the
/// one of run `want`.
pub fn same_run(has: &str, claude_id: Option<&str>, want: &str) -> bool {
    has == want
        || claude_id.is_some_and(|id| {
            let kind = has.split('-').next().unwrap_or_default();
            want == format!("{kind}-{id}")
        })
}

/// Whether tasks of `project` run on a Sailbox unless said otherwise.
pub fn by_default(project: &str) -> bool {
    let projects = crate::config::Config::load().remote.projects;
    projects.iter().any(|p| p == project)
}

/// The end of the line that says a session was started.
pub fn on_a_box(sess: &Session) -> &'static str {
    if sess.remote {
        " · on a Sailbox"
    } else {
        ""
    }
}

/// A unix time as `HH:MM` here.
pub fn clock(at: u64) -> String {
    chrono::DateTime::from_timestamp(at as i64, 0)
        .map(|t| t.with_timezone(&chrono::Local).format("%H:%M").to_string())
        .unwrap_or_default()
}

/// Text from a box, or from Sail, for a terminal or a file here: without
/// control characters, which a terminal would obey, and not too long.
pub fn plain(text: &str) -> String {
    without_controls(text).take(2000).collect()
}

fn without_controls(text: &str) -> impl Iterator<Item = char> + '_ {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
}

/// Append a line to ~/.orchestra/logs/remote.log; errors are ignored.
pub fn log(line: &str) {
    use std::io::Write;
    if cfg!(test) {
        return;
    }
    let dir = paths::state_dir().join("logs");
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("remote.log"))
    {
        let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
        let _ = writeln!(f, "{now} {line}");
    }
}

/// What all boxes of a session have cost, in dollars; None until it was read.
fn cost_usd(boxes: &[RemoteBox]) -> Option<f64> {
    if boxes.iter().all(|b| b.cost_at == 0) {
        return None;
    }
    let nanos: u64 = boxes.iter().map(|b| b.cost_nanos).sum();
    Some((nanos as f64 / 1e5).round() / 1e4)
}

/// The boxes of `sess` for a view; as they were last seen when the database
/// cannot be read, None when that was never.
fn boxes_of(db: &Db, sess: &Session) -> Option<Vec<RemoteBox>> {
    static SEEN: Mutex<BTreeMap<String, Vec<RemoteBox>>> = Mutex::new(BTreeMap::new());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    match db.remote_all_of(&sess.id) {
        Ok(boxes) => {
            seen.insert(sess.id.clone(), boxes.clone());
            Some(boxes)
        }
        Err(_) => seen.get(&sess.id).cloned(),
    }
}

/// A session's box for a page: null for a local session, else
/// `{"box": id or null, "state": …, "cost_usd": number or null}`.
pub fn json_for(db: &Db, sess: &Session) -> Value {
    if !sess.remote {
        return Value::Null;
    }
    match boxes_of(db, sess) {
        Some(boxes) => json_of(sess, &boxes),
        None => json!({"box": null, "state": UNKNOWN, "cost_usd": null}),
    }
}

/// `json_for` with every box the session has had, oldest first.
pub fn json_of(sess: &Session, boxes: &[RemoteBox]) -> Value {
    if !sess.remote {
        return Value::Null;
    }
    let last = boxes.last();
    json!({
        "box": last.map(|b| b.box_id.as_str()).filter(|b| !b.is_empty()),
        "state": last.map_or(STARTING, |b| b.state.as_str()),
        "cost_usd": cost_usd(boxes),
    })
}

/// How views name a state.
fn state_word(state: &str) -> &str {
    match state {
        SLEEPING => "asleep",
        s => s,
    }
}

fn state_and_cost(db: &Db, sess: &Session) -> Option<String> {
    if !sess.remote {
        return None;
    }
    let Some(boxes) = boxes_of(db, sess) else {
        return Some(UNKNOWN.into());
    };
    let state = boxes.last().map_or(STARTING, |b| b.state.as_str());
    let cost = cost_usd(&boxes).map_or(String::new(), |c| format!(" · ${c:.2}"));
    Some(format!("{}{cost}", state_word(state)))
}

/// `☁ asleep · $0.12` for the board; None for a local session.
pub fn label(db: &Db, sess: &Session) -> Option<String> {
    state_and_cost(db, sess).map(|s| format!("☁ {s}"))
}

/// ` · Sailbox asleep · $0.12` for `orchestra task status`; empty for a local
/// session.
pub fn status_words(db: &Db, sess: &Session) -> String {
    state_and_cost(db, sess).map_or(String::new(), |s| format!(" · Sailbox {s}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Backend;

    fn session(remote: bool) -> Session {
        let mut s = Session::new("n".into(), "p".into(), "/w".into(), Backend::Claude);
        s.remote = remote;
        s
    }

    fn row(sess: &Session, n: u32) -> RemoteBox {
        RemoteBox {
            external_id: format!("i:{}:{n}", sess.id),
            session_id: sess.id.clone(),
            state: STARTING.into(),
            created_at: 100 + u64::from(n),
            worktree: "/w".into(),
            last_head: "h".into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_row_keeps_what_it_is_given() {
        let db = Db::open_in_memory().unwrap();
        let s = session(true);
        db.remote_add(&row(&s, 1)).unwrap();
        let x = row(&s, 1).external_id;
        db.remote_set_box(&x, "sb_1", "ep_1").unwrap();
        db.remote_set_state(&x, RUNNING, "").unwrap();
        let b = db.remote_of(&s.id).unwrap().unwrap();
        assert_eq!((b.box_id.as_str(), b.policy_id.as_str()), ("sb_1", "ep_1"));
        assert_eq!((b.worktree.as_str(), b.last_head.as_str()), ("/w", "h"));
        assert!(b.ran_at > 100 && !b.all_saved());
        db.remote_set_saved(&x, "h2", "t2", 200).unwrap();
        db.remote_slept(&x).unwrap();
        db.remote_set_place(&x, "/w2", "b2").unwrap();
        let b = db.remote_of(&s.id).unwrap().unwrap();
        assert_eq!((b.worktree.as_str(), b.branch.as_str()), ("/w2", "b2"));
        assert_eq!((b.last_tree.as_str(), b.ran_at), ("t2", 200));
        assert!(b.all_saved());
        db.remote_want_end(&s.id).unwrap();
        assert_eq!(db.remote_live().unwrap()[0].end_wanted, 1);
        db.remote_ended(&x, 300).unwrap();
        assert!(db.remote_of(&s.id).unwrap().is_none() && db.remote_live().unwrap().is_empty());
        // Nothing revives it.
        db.remote_set_state(&x, RUNNING, "").unwrap();
        assert_eq!(db.remote_all_of(&s.id).unwrap()[0].state, ENDED);
    }

    #[test]
    fn only_a_brief_in_the_parents_directory_travels() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, other) = (tmp.path().join("t"), tmp.path().join("o"));
        for d in [&dir, &other] {
            std::fs::create_dir(d).unwrap();
        }
        for f in ["a.md", ".hidden", "asking-x"] {
            std::fs::write(dir.join(f), "x").unwrap();
        }
        std::fs::write(other.join("b.md"), "x").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", dir.join("link.md")).unwrap();
        let all = [
            dir.join("a.md"),
            dir.join("../t/a.md"),
            other.join("b.md"),
            dir.join("link.md"),
            dir.join("none.md"),
            dir.join(".hidden"),
            dir.join("asking-x"),
        ];
        assert_eq!(
            briefs_in(&dir, "t", &all),
            [("brief/t/a.md".to_string(), dir.join("a.md"))]
        );
    }

    #[test]
    fn a_failed_promote_puts_back_what_both_sides_had() {
        let id = uuid::Uuid::new_v4().to_string();
        let docs = dir(&id).join("docs.json");
        let brief = ("brief/p/a.md".to_string(), PathBuf::from("/t/p/a.md"));
        let read = || std::fs::read(&docs).ok();
        for before in [None, Some(br#"{"a.md":1,"plan.md":2}"#.to_vec())] {
            if let Some(b) = &before {
                host::write_whole(&docs, b).unwrap();
            }
            let had = forget_sync(&id, std::slice::from_ref(&brief));
            assert_eq!(had, before);
            let forgotten = before.as_ref().map(|_| br#"{"brief/p/a.md":1}"#.to_vec());
            assert_eq!(read(), forgotten);
            restore_sync(&id, had);
            assert_eq!(read(), before);
        }
        let _ = std::fs::remove_dir_all(dir(&id));
    }

    #[test]
    fn only_a_brief_keeps_its_hash() {
        let brief = ("brief/p/a.md".to_string(), PathBuf::from("/t/p/a.md"));
        let hashes = |all: &[(&str, u64)]| -> BTreeMap<String, u64> {
            all.iter().map(|(k, h)| (k.to_string(), *h)).collect()
        };
        let had = hashes(&[("a.md", 1), ("plan.md", 2), ("brief/x/a.md", 3)]);
        let kept = as_briefs(&had, std::slice::from_ref(&brief));
        assert_eq!(kept, hashes(&[("brief/p/a.md", 1)]));
        assert!(as_briefs(&had, &[]).is_empty());
        assert!(as_briefs(&hashes(&[("plan.md", 2)]), &[brief]).is_empty());
    }

    #[test]
    fn a_box_found_asleep_has_unsaved_work() {
        let db = Db::open_in_memory().unwrap();
        let s = session(true);
        db.remote_add(&row(&s, 1)).unwrap();
        let x = row(&s, 1).external_id;
        db.remote_set_state(&x, RUNNING, "").unwrap();
        db.remote_set_saved(&x, "h", "t", unix_now()).unwrap();
        db.remote_set_state(&x, SLEEPING, "").unwrap();
        assert!(!db.remote_of(&s.id).unwrap().unwrap().all_saved());
        // Seen again: no change. Put to sleep by us after a save: saved.
        db.remote_slept(&x).unwrap();
        db.remote_set_state(&x, SLEEPING, "").unwrap();
        assert!(db.remote_of(&s.id).unwrap().unwrap().all_saved());
    }

    #[test]
    fn two_sessions_do_not_change_one_worktree_at_once() {
        let tmp = tempfile::tempdir().unwrap();
        let other = tmp.path().join("link");
        std::os::unix::fs::symlink(tmp.path(), &other).unwrap();
        let held = lock_work(tmp.path(), "test-one").unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(lock_work(&other, "test-two").is_ok()));
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        drop(held);
        assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok(true));
    }

    #[test]
    fn a_run_is_the_agent_its_model_and_conversation() {
        let mut s = session(true);
        let first = run_name(&s);
        s.external_id = Some(s.id.clone());
        assert_eq!(run_name(&s), first);
        // /clear moved it to another conversation: still the same agent.
        s.external_id = Some("other".into());
        let moved = run_name(&s);
        assert!(same_run(&first, Some("other"), &moved));
        assert!(!same_run(&first, None, &moved));
        s.model = Some("haiku".into());
        assert!(!same_run(&first, Some("other"), &run_name(&s)));
    }

    #[test]
    fn json_and_label() {
        let db = Db::open_in_memory().unwrap();
        assert_eq!(json_for(&db, &session(false)), Value::Null);
        assert_eq!(label(&db, &session(false)), None);
        let s = session(true);
        let want = json!({"box": null, "state": "starting", "cost_usd": null});
        assert_eq!(json_for(&db, &s), want);
        db.remote_add(&row(&s, 1)).unwrap();
        assert_eq!(json_for(&db, &s), want);
        assert_eq!(label(&db, &s).unwrap(), "☁ starting");
        let first = row(&s, 1).external_id;
        db.remote_set_cost(&first, 100_000_000, 1).unwrap();
        db.remote_set_state(&first, LOST, "").unwrap();
        db.remote_ended(&first, 5).unwrap();
        assert_eq!(label(&db, &s).unwrap(), "☁ lost · $0.10");
        db.remote_add(&row(&s, 2)).unwrap();
        let second = row(&s, 2).external_id;
        db.remote_set_box(&second, "sb_2", "").unwrap();
        db.remote_set_cost(&second, 23_456_789, 1).unwrap();
        db.remote_set_state(&second, SLEEPING, "").unwrap();
        assert_eq!(
            json_for(&db, &s),
            json!({"box": "sb_2", "state": "sleeping", "cost_usd": 0.1235})
        );
        assert_eq!(label(&db, &s).unwrap(), "☁ asleep · $0.12");
        assert_eq!(status_words(&db, &s), " · Sailbox asleep · $0.12");
        // The database fails: what was seen last, and nothing is ended.
        db.break_remote();
        assert_eq!(json_for(&db, &s)["box"], "sb_2");
        assert_eq!(label(&db, &s).unwrap(), "☁ asleep · $0.12");
        assert_eq!(label(&db, &session(true)).unwrap(), "☁ unknown");
        assert!(db.remote_live().is_err() && db.read_board().is_err());
        assert!(save(&db, &s).is_err() && upkeep::end(&db, &s).is_err());
    }

    #[test]
    fn files_in_the_way_are_named() {
        let these = |p: &[&str]| these(&p.iter().map(|p| p.to_string()).collect::<Vec<_>>());
        assert_eq!(these(&["a\n\x1bb"]), "a??b is");
        assert_eq!(these(&["a", "b"]), "a and 1 more file are");
        assert_eq!(these(&["a", "b", "c"]), "a and 2 more files are");
    }

    #[test]
    fn text_from_a_box_is_plain() {
        let said = "a\x1b]52;c;aGk=\x07b\u{9b}31mc\u{7f}\r\n\td é";
        assert_eq!(plain(said), "a]52;c;aGk=b31mc\n\td é");
        assert_eq!(plain(&"é".repeat(3000)).chars().count(), 2000);
        let db = Db::open_in_memory().unwrap();
        let s = session(true);
        db.remote_add(&row(&s, 1)).unwrap();
        let x = row(&s, 1).external_id;
        db.remote_set_state(&x, STARTING, said).unwrap();
        db.remote_set_note(&x, said).unwrap();
        let b = db.remote_of(&s.id).unwrap().unwrap();
        assert!(!(b.error + &b.note).contains(['\x1b', '\u{9b}']));
    }

    #[test]
    fn states_from_sails_words() {
        for (status, want) in [
            ("creating", Some(STARTING)),
            ("running", Some(RUNNING)),
            ("pausing", Some(RUNNING)),
            ("sleeping", Some(SLEEPING)),
            ("paused", Some(SLEEPING)),
            ("resuming", Some(WAKING)),
            ("failed", Some(LOST)),
            ("terminating", Some(LOST)),
            ("terminated", Some(LOST)),
            ("something new", None),
        ] {
            assert_eq!(state_of(status), want, "{status}");
        }
    }

    #[test]
    fn the_install_id_is_made_once() {
        let tmp = tempfile::tempdir().unwrap();
        let a = install_id_in(tmp.path()).unwrap();
        assert_eq!(install_id_in(tmp.path()).unwrap(), a);
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);
    }
}
