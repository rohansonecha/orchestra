// codex_server.rs — Codex 0.180 runs its agent in a daemon that outlives the
// pane. This asks it for a thread's running turn and interrupts it, through
// `codex app-server proxy`: a WebSocket on the program's stdin and stdout.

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

/// Why `ask` has no reply.
enum NoReply {
    /// The program did not get through to a daemon.
    Handshake,
    Failed,
}

/// The daemon's reply to `method`, an error reply included. As `Err` what it
/// means for the turn: `Turn::None` without a daemon, else `Turn::Unknown`.
fn ask(method: &'static str, params: Value) -> Result<Value, Turn> {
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
            let _ = tx.send(talk(Pipe { stdin, stdout }, method, params));
        });
    }
    let reply = match rx.recv_timeout(ANSWER_WAIT) {
        Ok(Ok(reply)) => Ok(reply),
        // Ended before the handshake: no daemon, or a Codex that has none.
        Ok(Err(NoReply::Handshake)) if ended(&mut child) => Err(Turn::None),
        _ => Err(Turn::Unknown),
    };
    // SAFETY: the child is not waited for unless it ended, and it leads the
    // group.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    let _ = child.wait();
    reply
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

fn talk(pipe: Pipe, method: &str, params: Value) -> Result<Value, NoReply> {
    let (mut ws, _) =
        tungstenite::client("ws://localhost/", pipe).map_err(|_| NoReply::Handshake)?;
    let send = |ws: &mut WebSocket<Pipe>, message: Value| {
        ws.send(Message::Text(message.to_string()))
            .map_err(|_| NoReply::Failed)
    };
    let hello = json!({"clientInfo": {"name": "orchestra", "version": "0"}});
    send(
        &mut ws,
        json!({"id": 1, "method": "initialize", "params": hello}),
    )?;
    answer(&mut ws, 1)?;
    send(&mut ws, json!({"method": "initialized"}))?;
    send(
        &mut ws,
        json!({"id": 2, "method": method, "params": params}),
    )?;
    answer(&mut ws, 2)
}

/// The reply to request `id`; other messages are skipped.
fn answer(ws: &mut WebSocket<Pipe>, id: u64) -> Result<Value, NoReply> {
    loop {
        let message = ws.read().map_err(|_| NoReply::Failed)?;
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
    match thread_id(sess) {
        Some(id) => turn_of_thread(&id),
        None => Turn::None,
    }
}

fn turn_of_thread(id: &str) -> Turn {
    match ask("thread/read", json!({"threadId": id, "includeTurns": true})) {
        Ok(reply) => running_turn(&reply),
        Err(turn) => turn,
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

/// End the turn that the daemon runs for `sess`, and with it the queue of that
/// turn.
pub fn end_turn(sess: &Session) {
    let Some(thread) = thread_id(sess) else {
        return;
    };
    let failed = |why: &str| {
        watch::log(&format!("{}: Codex's turn not ended: {why}", sess.name));
    };
    let running = match turn_of_thread(&thread) {
        Turn::None => return,
        Turn::Running(id) => id,
        Turn::Unknown => return failed("Codex did not say whether one runs"),
    };
    let params = json!({"threadId": thread, "turnId": running});
    match ask("turn/interrupt", params) {
        Ok(reply) if reply.get("error").is_none() => {}
        Ok(reply) => failed(&reply["error"].to_string()),
        Err(_) => failed("no answer to the interrupt"),
    }
    let deadline = Instant::now() + END_WAIT;
    while matches!(turn_of_thread(&thread), Turn::Running(_)) {
        if Instant::now() >= deadline {
            return failed("it still runs");
        }
        std::thread::sleep(Duration::from_millis(250));
    }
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
}
