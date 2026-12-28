// codex_server.rs — Codex 0.180 runs its agent in a daemon that outlives the
// pane. This asks it for a thread's running turn, and ends what it runs for a
// session, through `codex app-server proxy`: a WebSocket on the program's stdin
// and stdout.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tungstenite::{Message, WebSocket};

use crate::session::{self, Backend, Session};
use crate::switch;
use crate::watch;

/// How long the daemon may take to answer.
const ANSWER_WAIT: Duration = Duration::from_secs(5);
/// How long an interrupted turn may take to end.
const END_WAIT: Duration = Duration::from_secs(3);
/// How long ending everything of a session may take.
const END_ALL_WAIT: Duration = Duration::from_secs(8);

/// What the daemon does for a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Turn {
    /// No turn runs, or there is no daemon.
    None,
    /// The id of the turn that runs.
    Running(String),
    /// It gave no usable answer.
    Unknown,
}

/// The program's stdin and stdout as one stream.
struct Pipe {
    stdin: ChildStdin,
    stdout: ChildStdout,
}

impl Read for Pipe {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.stdout.read(buf)
    }
}

impl Write for Pipe {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.stdin.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stdin.flush()
    }
}

/// Why the daemon gave no reply.
enum NoReply {
    /// The program did not get through to a daemon.
    Handshake,
    Failed,
}

/// A connection to the daemon.
struct Server {
    ws: WebSocket<Pipe>,
    last_id: u64,
}

impl Server {
    fn connect(pipe: Pipe) -> Result<Self, NoReply> {
        let (ws, _) =
            tungstenite::client("ws://localhost/", pipe).map_err(|_| NoReply::Handshake)?;
        let mut server = Self { ws, last_id: 0 };
        let hello = json!({
            "clientInfo": {"name": "orchestra", "version": "0"},
            // `thread/backgroundTerminals/clean` needs it.
            "capabilities": {"experimentalApi": true, "requestAttestation": false},
        });
        server.call("initialize", hello)?;
        server.send(json!({"method": "initialized"}))?;
        Ok(server)
    }

    fn send(&mut self, message: Value) -> Result<(), NoReply> {
        self.ws
            .send(Message::Text(message.to_string()))
            .map_err(|_| NoReply::Failed)
    }

    /// The reply to `method`, an error reply included; other messages are
    /// skipped.
    fn call(&mut self, method: &str, params: Value) -> Result<Value, NoReply> {
        self.last_id += 1;
        let id = self.last_id;
        self.send(json!({"id": id, "method": method, "params": params}))?;
        loop {
            let message = self.ws.read().map_err(|_| NoReply::Failed)?;
            let Message::Text(text) = message else {
                continue;
            };
            let reply: Value = serde_json::from_str(&text).map_err(|_| NoReply::Failed)?;
            // A request of the daemon has an id of its own, and a method.
            if reply["id"] == json!(id) && reply.get("method").is_none() {
                return Ok(reply);
            }
        }
    }

    fn turn(&mut self, thread: &str) -> Result<Turn, NoReply> {
        let params = json!({"threadId": thread, "includeTurns": true});
        Ok(running_turn(&self.call("thread/read", params)?))
    }
}

/// What `work` returns with a connection to the daemon, within `limit`. As
/// `Err` what a failure means for a turn: `Turn::None` without a daemon, else
/// `Turn::Unknown`.
fn with_server<T: Send + 'static>(
    limit: Duration,
    work: impl FnOnce(&mut Server) -> Result<T, NoReply> + Send + 'static,
) -> Result<T, Turn> {
    let mut child = Command::new("codex")
        .args(["app-server", "proxy"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        // `codex` may be a script that starts the program: end both.
        .process_group(0)
        .spawn()
        .map_err(|_| Turn::Unknown)?;
    let pipe = child.stdin.take().zip(child.stdout.take());
    let (tx, rx) = mpsc::channel();
    if let Some((stdin, stdout)) = pipe {
        std::thread::spawn(move || {
            let done = Server::connect(Pipe { stdin, stdout }).and_then(|mut s| work(&mut s));
            let _ = tx.send(done);
        });
    }
    let done = match rx.recv_timeout(limit) {
        Ok(Ok(done)) => Ok(done),
        // Ended before the handshake: no daemon, or a Codex that has none.
        Ok(Err(NoReply::Handshake)) if ended(&mut child) => Err(Turn::None),
        _ => Err(Turn::Unknown),
    };
    // SAFETY: the child is not waited for unless it ended, and it leads the
    // group.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    let _ = child.wait();
    done
}

/// Whether `child`, which closed its output, ends by itself.
fn ended(child: &mut Child) -> bool {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => return false,
        }
    }
}

/// The thread of a local Codex session, None when it has none yet. An error
/// when it can be the one of another session: Codex picks the id, and orchestra
/// can only guess it by the folder until it is saved.
pub fn own_thread(sess: &Session) -> Result<Option<String>, &'static str> {
    if sess.remote || sess.backend != Backend::Codex {
        return Ok(None);
    }
    let mut others = session::load_sessions_with(&HashMap::new());
    others.retain(|s| s.id != sess.id);
    own_thread_of(sess, &others, || switch::codex_threads(&sess.worktree_path))
}

/// The pure part: `others` are the other sessions, `threads` the top-level
/// threads of the session's folder.
fn own_thread_of(
    sess: &Session,
    others: &[Session],
    threads: impl FnOnce() -> Vec<(i64, String, PathBuf)>,
) -> Result<Option<String>, &'static str> {
    let taken = |id: &str| others.iter().any(|s| s.external_id.as_deref() == Some(id));
    if let Some(id) = &sess.external_id {
        return match taken(id) {
            true => Err("another session has the same thread"),
            false => Ok(Some(id.clone())),
        };
    }
    // Its first one: a later one is from a chat made later, or from /new.
    let Some((ts, id, _)) = threads()
        .into_iter()
        .filter(|(ts, _, _)| switch::may_have_started(sess.created_at, *ts))
        .min_by_key(|(ts, _, _)| *ts)
    else {
        return Ok(None);
    };
    // Any other one without an id can have started it just as well, unless it
    // was stopped before.
    let may_have_it = |s: &Session| {
        s.backend == Backend::Codex
            && s.external_id.is_none()
            && s.worktree_path == sess.worktree_path
            && s.stopped.as_ref().is_none_or(|stop| stop.at as i64 >= ts)
            && switch::may_have_started(s.created_at, ts)
    };
    if taken(&id) || others.iter().any(may_have_it) {
        return Err("the thread of its folder can be another session's");
    }
    Ok(Some(id))
}

/// The thread to open for a session whose own one is unclear: the first of its
/// folder that no other session has saved. Never save it, it is only a guess.
pub fn thread_to_open(sess: &Session) -> Option<String> {
    let mut others = session::load_sessions_with(&HashMap::new());
    others.retain(|s| s.id != sess.id);
    first_free_thread(sess, &others, switch::codex_threads(&sess.worktree_path))
}

/// The pure part of `thread_to_open`.
fn first_free_thread(
    sess: &Session,
    others: &[Session],
    threads: Vec<(i64, String, PathBuf)>,
) -> Option<String> {
    let taken = |id: &str| others.iter().any(|s| s.external_id.as_deref() == Some(id));
    threads
        .into_iter()
        .filter(|(ts, id, _)| switch::may_have_started(sess.created_at, *ts) && !taken(id))
        .min_by_key(|(ts, _, _)| *ts)
        .map(|(_, id, _)| id)
}

/// How often `save_thread_ids` looks.
const SAVE_EVERY_SECS: u64 = 10;
static NEXT_SAVE: AtomicU64 = AtomicU64::new(0);
static SAVING: AtomicBool = AtomicBool::new(false);

/// Called by the watcher every 5 s: saves the thread id of each running Codex
/// session that has none yet, before a later chat in its folder makes the guess
/// unclear. On a thread of its own, since it reads Codex's files.
pub fn save_thread_ids(now: u64) {
    if now < NEXT_SAVE.load(Ordering::SeqCst) || SAVING.swap(true, Ordering::SeqCst) {
        return;
    }
    NEXT_SAVE.store(now + SAVE_EVERY_SECS, Ordering::SeqCst);
    std::thread::spawn(|| {
        struct Done;
        impl Drop for Done {
            fn drop(&mut self) {
                SAVING.store(false, Ordering::SeqCst);
            }
        }
        let _done = Done;
        let live = session::tmux_sessions();
        for mut sess in session::load_sessions_with(&live) {
            if lacks_thread_id(&sess) && live.contains_key(&sess.name) {
                if let Ok(Some(id)) = own_thread(&sess) {
                    save_thread_id(&mut sess, &id);
                }
            }
        }
    });
}

fn lacks_thread_id(sess: &Session) -> bool {
    !sess.remote && sess.backend == Backend::Codex && sess.external_id.is_none()
}

/// Save `id` as the thread of `sess`, unless it was switched or got one
/// meanwhile, or another session has that thread now.
pub fn save_thread_id(sess: &mut Session, id: &str) {
    session::update(sess, |s| {
        let others = session::load_sessions_with(&HashMap::new());
        let mut others = others.iter().filter(|o| o.id != s.id);
        if lacks_thread_id(s) && !others.any(|o| o.external_id.as_deref() == Some(id)) {
            s.external_id = Some(id.to_string());
        }
    });
}

/// The turn that the daemon runs for `sess`.
pub fn turn(sess: &Session) -> Turn {
    match own_thread(sess) {
        Ok(Some(id)) => with_server(ANSWER_WAIT, move |s| s.turn(&id)).unwrap_or_else(|turn| turn),
        Ok(None) => Turn::None,
        Err(_) => Turn::Unknown,
    }
}

/// The pure part: the turn in the reply to `thread/read`.
fn running_turn(reply: &Value) -> Turn {
    let Some(thread) = reply.pointer("/result/thread") else {
        return Turn::Unknown;
    };
    let Some(status) = thread.pointer("/status/type").and_then(Value::as_str) else {
        return Turn::Unknown;
    };
    let last = thread["turns"].as_array().and_then(|t| t.last());
    match last {
        Some(t) if status == "active" && t["status"] == "inProgress" => match t["id"].as_str() {
            Some(id) => Turn::Running(id.into()),
            None => Turn::Unknown,
        },
        _ => Turn::None,
    }
}

/// End what the daemon runs for `sess`: its turn with the queue, its commands,
/// and the same for its subagents.
pub fn end_session(sess: &Session) {
    let id = match own_thread(sess) {
        Ok(Some(id)) => id,
        Ok(None) => return,
        Err(why) => {
            watch::log(&format!(
                "{}: what Codex's daemon runs is not ended: {why}",
                sess.name
            ));
            return;
        }
    };
    let ended = with_server(END_ALL_WAIT, move |server| {
        end_thread(server, &id)?;
        let of_it = json!({
            "ancestorThreadId": id,
            "sourceKinds": ["subAgent", "subAgentThreadSpawn", "subAgentOther"],
        });
        let list = server.call("thread/list", of_it)?;
        log_error(&id, "its subagents are not known", &list);
        for sub in active_threads(&list) {
            end_thread(server, &sub)?;
        }
        Ok(())
    });
    if ended == Err(Turn::Unknown) {
        watch::log(&format!(
            "{}: Codex's daemon did not say that everything of it ended",
            sess.name
        ));
    }
}

/// End the turn of thread `id`, and the commands it left running: also without
/// a turn, as they end with the pane when there is no daemon.
fn end_thread(server: &mut Server, id: &str) -> Result<(), NoReply> {
    if let Turn::Running(turn) = server.turn(id)? {
        let params = json!({"threadId": id, "turnId": turn});
        let reply = server.call("turn/interrupt", params)?;
        log_error(id, "its turn is not interrupted", &reply);
        let deadline = Instant::now() + END_WAIT;
        while matches!(server.turn(id)?, Turn::Running(_)) {
            if Instant::now() >= deadline {
                watch::log(&format!("Codex thread {id}: its turn still runs"));
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    let reply = server.call("thread/backgroundTerminals/clean", json!({"threadId": id}))?;
    // An older daemon may not know it.
    log_error(id, "its commands are not ended", &reply);
    Ok(())
}

fn log_error(id: &str, what: &str, reply: &Value) {
    if let Some(error) = reply.get("error") {
        watch::log(&format!("Codex thread {id}: {what}: {error}"));
    }
}

/// The pure part: the threads that work in the reply to `thread/list`.
fn active_threads(reply: &Value) -> Vec<String> {
    let threads = reply.pointer("/result/data").and_then(Value::as_array);
    threads
        .into_iter()
        .flatten()
        .filter(|t| t.pointer("/status/type").and_then(Value::as_str) == Some("active"))
        .filter_map(|t| t["id"].as_str().map(str::to_string))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{Stop, StopReason};

    #[test]
    fn running_turn_reads_a_threads_status() {
        let thread = |status: &str, turns: Value| {
            running_turn(
                &json!({"id": 2, "result": {"thread": {"status": {"type": status}, "turns": turns}}}),
            )
        };
        let turns =
            json!([{"id": "t1", "status": "completed"}, {"id": "t2", "status": "inProgress"}]);
        assert_eq!(thread("active", turns.clone()), Turn::Running("t2".into()));
        let done = json!([{"id": "t1", "status": "completed"}]);
        assert_eq!(thread("active", done.clone()), Turn::None);
        assert_eq!(thread("idle", done), Turn::None);
        assert_eq!(thread("notLoaded", turns), Turn::None);
        let error = json!({"id": 2, "error": {"code": -32600, "message": "no such thread"}});
        assert_eq!(running_turn(&error), Turn::Unknown);
    }

    fn codex(created_at: u64, thread: Option<&str>) -> Session {
        let mut s = Session::new("s".into(), "p".into(), "/w".into(), Backend::Codex);
        s.created_at = created_at;
        s.external_id = thread.map(str::to_string);
        s
    }

    fn own(sess: &Session, others: &[Session], threads: &[(i64, &str)]) -> Option<String> {
        let threads = threads
            .iter()
            .map(|(ts, id)| (*ts, id.to_string(), PathBuf::new()));
        own_thread_of(sess, others, || threads.collect())
            .ok()
            .flatten()
    }

    #[test]
    fn a_thread_that_two_sessions_have_is_not_ended() {
        let (a, b) = (codex(100, Some("t1")), codex(100, Some("t1")));
        assert_eq!(own(&a, &[b], &[]), None);
        let c = codex(100, Some("t2"));
        assert_eq!(own(&a, &[c], &[]).as_deref(), Some("t1"));
        // Only a guess, and saved by another one.
        assert_eq!(own(&codex(100, None), &[a], &[(101, "t1")]), None);
    }

    #[test]
    fn a_guessed_thread_is_the_first_that_no_other_can_have() {
        let s = codex(100, None);
        let one = [(50, "before"), (101, "t1")];
        assert_eq!(own(&s, &[], &one).as_deref(), Some("t1"));
        let two = [(101, "t1"), (102, "t2")];
        assert_eq!(own(&s, &[], &two).as_deref(), Some("t1"));
        assert_eq!(own(&s, &[], &[(50, "before")]), None);
        // A session that never got a message, and a chat started there later.
        let later = codex(200, None);
        assert_eq!(own(&s, &[later.clone_for_read()], &[(201, "t2")]), None);
        assert_eq!(own(&later, &[s], &[(201, "t2")]), None);
    }

    #[test]
    fn two_chats_get_their_own_threads_once_both_are_used() {
        let (x, y) = (|| codex(100, None), || codex(200, None));
        let only_y = [(201, "ty")];
        assert_eq!(own(&x(), &[y()], &only_y), None);
        assert_eq!(own(&y(), &[x()], &only_y), None);

        let both = [(201, "ty"), (101, "tx")];
        assert_eq!(own(&x(), &[y()], &both).as_deref(), Some("tx"));
        assert_eq!(own(&y(), &[x()], &both), None);
        let x_saved = codex(100, Some("tx"));
        assert_eq!(own(&y(), &[x_saved], &both).as_deref(), Some("ty"));

        // The first one is another chat's: the second can be from its /new.
        let a = codex(100, Some("a1"));
        assert_eq!(own(&x(), &[a], &[(101, "a1"), (150, "a2")]), None);

        // Both were made before the first thread.
        let later = || codex(106, None);
        let threads = [(200, "t1"), (300, "t2")];
        assert_eq!(own(&x(), &[later()], &threads), None);
        assert_eq!(own(&later(), &[x()], &threads), None);
    }

    #[test]
    fn a_thread_that_another_open_session_can_have_is_not_its_own() {
        let threads = [(300, "t")];
        let a = || codex(100, None);
        let b = || codex(200, None);
        let c = || codex(250, None);
        assert_eq!(own(&a(), &[b()], &threads), None);
        assert_eq!(own(&b(), &[a()], &threads), None);
        assert_eq!(own(&a(), &[b(), c()], &threads), None);
        assert_eq!(own(&b(), &[a(), c()], &threads), None);
        assert_eq!(own(&c(), &[a(), b()], &threads), None);

        let stopped = |at: u64| {
            let mut s = a();
            s.stopped = Some(Stop {
                at,
                reason: StopReason::Idle,
                idle_minutes: 0,
            });
            s
        };
        // Stopped before the thread began.
        assert_eq!(own(&b(), &[stopped(260)], &threads).as_deref(), Some("t"));
        assert_eq!(own(&b(), &[stopped(260), c()], &threads), None);
        assert_eq!(own(&b(), &[stopped(400)], &threads), None);

        let has_it = || codex(100, Some("t"));
        assert_eq!(own(&b(), &[has_it()], &threads), None);
        assert_eq!(own(&has_it(), &[b()], &threads).as_deref(), Some("t"));
    }

    #[test]
    fn an_unclear_thread_is_opened_unless_another_session_has_it() {
        let open = |others: &[Session]| {
            let threads = [(50, "before"), (300, "t2"), (200, "t1")]
                .map(|(ts, id)| (ts, id.to_string(), PathBuf::new()));
            first_free_thread(&codex(100, None), others, threads.to_vec())
        };
        let has = |id: &str| codex(100, Some(id));
        assert_eq!(open(&[]).as_deref(), Some("t1"));
        assert_eq!(open(&[has("t1")]).as_deref(), Some("t2"));
        assert_eq!(open(&[has("t1"), has("t2")]), None);
    }

    #[test]
    fn only_subagents_that_work_are_ended() {
        let list = json!({"id": 3, "result": {"data": [
            {"id": "a", "status": {"type": "active", "activeFlags": []}},
            {"id": "b", "status": {"type": "idle"}},
            {"id": "c", "status": {"type": "notLoaded"}},
        ]}});
        assert_eq!(active_threads(&list), ["a"]);
        assert!(active_threads(&json!({"id": 3, "error": {}})).is_empty());
    }
}
