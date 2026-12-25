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

use std::path::{Path, PathBuf};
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
    dir(session_id).join("kept-aside").exists()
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

fn lock_work(session_id: &str) -> Result<crate::lead::LockFile, String> {
    crate::lead::lock(&format!("remote-save-{session_id}"))
}

/// Bring the work of a session's box here, uncommitted files too.
pub fn save(db: &Db, sess: &Session) -> Result<Saved, String> {
    match db.remote_of(&sess.id) {
        Some(row) => save_box(db, &row, true),
        None => Ok(Saved::Same),
    }
}

/// `save` for a box whose session may be gone. `apply`: put it in the
/// worktree too, not only in the repo.
pub fn save_box(db: &Db, row: &RemoteBox, apply: bool) -> Result<Saved, String> {
    let _lock = lock_work(&row.session_id)?;
    let Some(row) = db
        .remote_of(&row.session_id)
        .filter(|r| r.external_id == row.external_id)
    else {
        return Ok(Saved::Same);
    };
    // Without a first save it was never filled, so no agent ran in it.
    if row.box_id.is_empty() || row.saved_at == 0 || row.all_saved() {
        return Ok(Saved::Same);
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
    let mut have = vec![row.last_head.clone()];
    have.extend(["head", "wip"].iter().filter_map(|n| {
        work::git(
            repo,
            &["rev-parse", "--verify", "--quiet", &format!("{ns}/{n}")],
        )
        .ok()
    }));
    have.retain(|h| work::is_hash(h));
    let script = format!(
        "{} remote-snapshot {} {}",
        sq(&box_bin()),
        sq(&row.worktree),
        have.join(" ")
    );
    let out = setup::run(&sail, &row.box_id, &script, 150)?;
    let bad = || "the Sailbox sent a bad snapshot".to_string();
    let v: Value = serde_json::from_str(out.trim()).map_err(|_| bad())?;
    let snap: work::Snap = serde_json::from_value(v.clone()).map_err(|_| bad())?;
    snap.check()?;
    let done = |saved| {
        db.remote_set_saved(&row.external_id, &snap.head, &snap.tree, started)
            .map_err(|e| format!("DB write failed: {e}"))?;
        settle_aside(db, &row);
        Ok(saved)
    };
    if snap.same_work(&row.last_head, &row.last_tree) {
        return done(Saved::Same);
    }
    let file = work::Temp::new("bundle");
    let new = !v["bundle"].is_null();
    if new {
        let from = paths::state_dir().join("work.bundle");
        sail.get_file(&row.box_id, &from.to_string_lossy(), &file.0, MAX_WORK)
            .map_err(setup::said)?;
    }
    work::import(repo, new.then_some(file.0.as_path()), &ns, &snap)?;
    if !apply || !wt.is_dir() {
        return done(Saved::Done);
    }
    match work::apply(wt, &snap, Some((&row.last_head, &row.last_tree)))? {
        work::Applied::Done => done(Saved::Done),
        work::Applied::Same => done(Saved::Same),
        work::Applied::Changed => {
            let note = format!("its work is at {ns}/wip, not in the worktree");
            db.remote_kept_aside(&row.external_id, started, &note)
                .map_err(|e| format!("DB write failed: {e}"))?;
            tell_aside(db, &row, &ns, &snap);
            Ok(Saved::Aside)
        }
    }
}

/// Where orchestra is in a box.
fn box_bin() -> String {
    let bin = paths::state_dir().join("bin/orchestra");
    bin.to_string_lossy().into_owned()
}

fn settle_aside(db: &Db, row: &RemoteBox) {
    let marker = dir(&row.session_id).join("kept-aside");
    if std::fs::remove_file(marker).is_ok() {
        let _ = db.remote_set_note(&row.external_id, "");
    }
}

/// Say once for each commit that the work waits to be merged.
fn tell_aside(db: &Db, row: &RemoteBox, ns: &str, snap: &work::Snap) {
    let marker = dir(&row.session_id).join("kept-aside");
    if std::fs::read_to_string(&marker).is_ok_and(|t| t == snap.head) {
        return;
    }
    let _ = host::write_whole(&marker, snap.head.as_bytes());
    let Some(sess) = crate::spawn::find_session(&row.session_id) else {
        return;
    };
    let to = db
        .task_for_session(&sess.id)
        .and_then(|(t, _)| db.orchestrator_of(&t.id))
        .and_then(|id| crate::spawn::find_session(&id));
    let text = format!(
        "[orchestra] {}: its work is saved as {ns}/head and {ns}/wip but not in {}, because files changed there too. Merge it by hand.",
        sess.display_title(),
        row.worktree
    );
    crate::outbox::hold(db, to.as_ref().unwrap_or(&sess), &text);
}

/// Bring what changed in the worktree here to the box, before its agent goes
/// on. Work both sides changed is left to the agent to merge.
pub fn push_work(db: &Db, sail: &Sail, sess: &Session) -> Result<(), String> {
    let _lock = lock_work(&sess.id)?;
    let wt = Path::new(&sess.worktree_path);
    let Some(row) = db.remote_of(&sess.id).filter(|_| wt.is_dir()) else {
        return Ok(());
    };
    let snap = work::snapshot(wt)?;
    if row.saved_at == 0 || snap.same_work(&row.last_head, &row.last_tree) {
        return Ok(());
    }
    let refused = dir(&sess.id).join("push-refused");
    let state = format!("{} {}", snap.head, snap.tree);
    if std::fs::read_to_string(&refused).is_ok_and(|t| t == state) && !merged_since(&row) {
        return Ok(());
    }
    let ns = namespace(&sess.id);
    let mut have = vec![row.last_head.clone()];
    have.extend(["head", "wip"].iter().filter_map(|n| {
        work::git(
            wt,
            &["rev-parse", "--verify", "--quiet", &format!("{ns}/{n}")],
        )
        .ok()
    }));
    let file = work::Temp::new("bundle");
    let new = {
        let _lock = crate::lead::lock("remote-bundle")?;
        work::bundle(wt, &snap, &have, &[], &file.0)?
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
    if answer.trim() == work::Applied::Changed.as_str() {
        let _ = host::write_whole(&refused, state.as_bytes());
        let text = format!(
            "[orchestra] Files in {} changed on the main machine and here. The main machine's work is at {}/wip in this repo: run git merge {1}/wip, resolve what conflicts, then go on.",
            row.worktree,
            host::IN
        );
        crate::outbox::hold(db, sess, &text);
        return Ok(());
    }
    let _ = std::fs::remove_file(refused);
    work::import(wt, None, &ns, &snap)?;
    settle_aside(db, &row);
    db.remote_set_saved(&row.external_id, &snap.head, &snap.tree, unix_now())
        .map_err(|e| format!("DB write failed: {e}"))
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
    pub env: std::collections::BTreeMap<String, String>,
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

/// A session's box for a page: null for a local session, else
/// `{"box": id or null, "state": …, "cost_usd": number or null}`.
pub fn json_for(db: &Db, sess: &Session) -> Value {
    if !sess.remote {
        return Value::Null;
    }
    let boxes = db.remote_all_of(&sess.id);
    let last = boxes.last();
    json!({
        "box": last.map(|b| b.box_id.as_str()).filter(|b| !b.is_empty()),
        "state": last.map_or(STARTING, |b| b.state.as_str()),
        "cost_usd": cost_usd(&boxes),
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
    let boxes = db.remote_all_of(&sess.id);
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
        let b = db.remote_of(&s.id).unwrap();
        assert_eq!((b.box_id.as_str(), b.policy_id.as_str()), ("sb_1", "ep_1"));
        assert_eq!((b.worktree.as_str(), b.last_head.as_str()), ("/w", "h"));
        assert!(b.ran_at > 100 && !b.all_saved());
        db.remote_set_saved(&x, "h2", "t2", 200).unwrap();
        db.remote_slept(&x).unwrap();
        let b = db.remote_of(&s.id).unwrap();
        assert_eq!((b.last_tree.as_str(), b.ran_at), ("t2", 200));
        assert!(b.all_saved());
        db.remote_want_end(&s.id).unwrap();
        assert_eq!(db.remote_live()[0].end_wanted, 1);
        db.remote_ended(&x, 300).unwrap();
        assert!(db.remote_of(&s.id).is_none() && db.remote_live().is_empty());
        // Nothing revives it.
        db.remote_set_state(&x, RUNNING, "").unwrap();
        assert_eq!(db.remote_all_of(&s.id)[0].state, ENDED);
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
        assert!(!db.remote_of(&s.id).unwrap().all_saved());
        // Seen again: no change. Put to sleep by us after a save: saved.
        db.remote_slept(&x).unwrap();
        db.remote_set_state(&x, SLEEPING, "").unwrap();
        assert!(db.remote_of(&s.id).unwrap().all_saved());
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
