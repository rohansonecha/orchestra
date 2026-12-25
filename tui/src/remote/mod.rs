// remote/ — Agents on Sailboxes. A remote session keeps its tmux pane here;
// the pane runs `orchestra remote-link` (link.rs), which shows the terminal
// that `orchestra remote-host` (host.rs) holds in the box. Everything that
// reads a pane, a transcript or a document works as for a local session.
//
//   setup.rs  makes a box and fills it      work.rs   git work, both ways
//   proto.rs  frames between link and host  calls.rs  what a box may ask for

pub mod host;
pub mod proto;
pub mod setup;
pub mod work;

use std::path::PathBuf;

use serde_json::{json, Value};

use crate::db::Db;
use crate::paths;
use crate::session::Session;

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

/// A box is gone and orchestra did not end it.
pub fn lost(db: &Db, row: &RemoteBox, why: &str) {
    log(&format!("{} {} lost: {why}", row.session_id, row.box_id));
    let _ = db.remote_set_state(&row.external_id, LOST, why);
    let _ = db.remote_ended(&row.external_id, crate::session::unix_now());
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
