// web/events.rs — `GET /api/v2/events`: the state and the chats on the page, sent when
// they change (server-sent events). Each page has a thread; what they send
// is read once for all of them (`state::value`, `chat::body`).

use std::collections::HashMap;
use std::io::{ErrorKind, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::chat::{self, Body};
use super::{auth, state, Req};

const CHAT_EVERY: Duration = Duration::from_millis(500);
const STATE_EVERY: Duration = Duration::from_millis(1500);
/// Something is sent at least this often, so that both ends notice a dead
/// connection.
const ALIVE_EVERY: Duration = Duration::from_secs(15);
/// How often to ask whether the page may still have this.
const ASK_EVERY: Duration = Duration::from_secs(15);
/// A phone that is gone takes nothing: give its thread back.
const WRITE_TIMEOUT: Duration = Duration::from_secs(20);
/// Streams at the same time.
const MAX_STREAMS: usize = 64;
/// Chats one page can show.
const MAX_CHATS: usize = 4;

/// Counts the open streams.
struct Open;

impl Open {
    fn new() -> Option<Open> {
        let before = Self::count().fetch_add(1, Ordering::Relaxed);
        let open = Open;
        (before < MAX_STREAMS).then_some(open)
    }

    fn count() -> &'static AtomicUsize {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        &COUNT
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        Self::count().fetch_sub(1, Ordering::Relaxed);
    }
}

/// Writes to `stream` until the page goes away.
pub fn stream(req: &Req, mut stream: TcpStream) -> std::io::Result<()> {
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    stream.set_nodelay(true)?;
    let Some(_open) = Open::new() else {
        return stream.write_all(
            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
    };
    stream.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
          Cache-Control: no-cache, no-transform\r\nX-Accel-Buffering: no\r\n\
          Connection: close\r\n\r\n",
    )?;
    let open_chats: Vec<&str> = req.query.get("chat").map_or(Vec::new(), |c| {
        c.split(',')
            .filter(|id| !id.is_empty())
            .take(MAX_CHATS)
            .collect()
    });
    let mut page = Page {
        delta: req.query.get("delta").is_some_and(|d| d == "1"),
        limit: chat::limit(req),
        state: String::new(),
        chats: HashMap::new(),
    };
    let (mut state_at, mut sent_at) = (None::<Instant>, Instant::now());
    let mut asked_at = Instant::now();
    loop {
        let round = Instant::now();
        // The token can be replaced while a page is open. On a clock of its
        // own: a busy board always has something to send.
        if asked_at.elapsed() >= ASK_EVERY {
            if auth::refuse(req).is_some() {
                return Ok(());
            }
            asked_at = Instant::now();
        }
        let mut out = String::new();
        if state_at.is_none_or(|t| t.elapsed() >= STATE_EVERY) {
            state_at = Some(round);
            out.push_str(&page.state(state::value().to_string()));
        }
        for id in &open_chats {
            if let Some(body) = chat::body(id, page.limit) {
                // Open in the GUI: not idle (idle.rs). The page ends the stream when hidden.
                crate::idle::mark_open(id);
                out.push_str(&page.chat(id, body));
            }
        }
        if out.is_empty() && sent_at.elapsed() >= ALIVE_EVERY {
            out.push_str(": alive\n\n");
        }
        if !out.is_empty() {
            stream.write_all(out.as_bytes())?;
            sent_at = Instant::now();
        }
        let every = if open_chats.is_empty() {
            STATE_EVERY
        } else {
            CHAT_EVERY
        };
        if is_closed_within(&stream, every.saturating_sub(round.elapsed()))? {
            return Ok(());
        }
    }
}

/// Waits for `time`, or until the other end closes.
fn is_closed_within(stream: &TcpStream, time: Duration) -> std::io::Result<bool> {
    // Zero would mean no time limit.
    let time = time.max(Duration::from_millis(50));
    stream.set_read_timeout(Some(time))?;
    match stream.peek(&mut [0]) {
        Ok(0) => Ok(true),
        // It has nothing to say; do not spin on what it sent.
        Ok(_) => {
            std::thread::sleep(time);
            Ok(false)
        }
        Err(e) => match e.kind() {
            ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted => Ok(false),
            _ => Err(e),
        },
    }
}

/// What one page has.
struct Page {
    /// It takes `chat_delta` events.
    delta: bool,
    limit: usize,
    state: String,
    /// By the chat's id.
    chats: HashMap<String, Arc<Body>>,
}

impl Page {
    fn state(&mut self, now: String) -> String {
        if self.state == now {
            return String::new();
        }
        self.state = now;
        event("state", &self.state)
    }

    fn chat(&mut self, id: &str, now: Arc<Body>) -> String {
        let old = self.chats.insert(id.to_string(), now.clone());
        let Some(old) = old else {
            return event("chat", &now.json());
        };
        if Arc::ptr_eq(&old, &now) || old == now {
            return String::new();
        }
        match now.since(&old).filter(|_| self.delta) {
            Some(delta) => event("chat_delta", &delta),
            None => event("chat", &now.json()),
        }
    }
}

/// JSON has no line breaks of its own, so it is one `data` line.
fn event(name: &str, json: &str) -> String {
    format!("event: {name}\ndata: {json}\n\n")
}
