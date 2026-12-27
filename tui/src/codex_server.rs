// codex_server.rs — Codex 0.180 runs its agent in a daemon that outlives the
// pane. This asks it for a thread's running turn, and ends what it runs for a
// session, through `codex app-server proxy`: a WebSocket on the program's stdin
// and stdout.

use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tungstenite::{Message, WebSocket};

use crate::session::{Backend, Session};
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

/// The thread of a local Codex session.
fn thread_id(sess: &Session) -> Option<String> {
    if sess.remote || sess.backend != Backend::Codex {
        return None;
    }
    let from_file = || switch::codex_id(&switch::native_transcript(sess)?);
    sess.external_id.clone().or_else(from_file)
}

/// The turn that the daemon runs for `sess`.
pub fn turn(sess: &Session) -> Turn {
    let Some(id) = thread_id(sess) else {
        return Turn::None;
    };
    with_server(ANSWER_WAIT, move |s| s.turn(&id)).unwrap_or_else(|turn| turn)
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
    let Some(id) = thread_id(sess) else {
        return;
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
