// outbox.rs — Messages that must not get lost: replies from the phone and the
// board, and notices from orchestra. A row in the `outbox` table is written
// before the message is typed and lives until the agent took the message or
// Rohan dropped it.
//
//   reply   sending ──delivered──▶ (row removed)
//              ▲ └────error──────▶ failed ──Resend──▶ sending
//   notice  sending ──▶ (removed) | held | failed
//   notice  held ──`tick` claims it──▶ sending ──▶ (removed) | held | failed
//   moved   sending ──▶ (removed) | held | failed
//   command failed ──Discard──▶ (removed)
//
// A busy agent takes a typed message into a queue in memory, which ends with
// it. Any of the above that such an agent took, but whose text its transcript
// does not have yet, gets a row of its own. For Claude Code that is a message
// sent while a `!` command or `/compact` runs:
//
//   moved   queued ──in the transcript──▶ (removed)
//             ├────taken back with Up───▶ (removed)
//             ├────its agent ended──────▶ held (all of them as one message)
//             └────agent idle, not there▶ failed
//
// A row in `sending` names the process that sends it; when that process is
// gone, `settle_dead` fails the row.
//
// Both chats (phone and TUI) show the rows of their session.

use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::atomic::AtomicU8;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::app::{screen_queue, try_pane_state, PaneState};
use crate::codex_server::{self, Turn};
use crate::commands::{self, Mark, SendError};
use crate::db::Db;
use crate::delivery_log;
use crate::history;
use crate::lead::LockFile;
use crate::message::{self, Message};
use crate::session::{self, Backend, Session};
use crate::spawn;
use crate::switch;

/// Seconds before a held notice is tried again.
const RETRY_SECS: u64 = 60;
/// A row nobody acted on is dropped, and a delivered id forgotten, after this
/// long.
const KEEP_SECS: u64 = 7 * 24 * 3600;
/// A row still `sending` after this long lost its sender.
const SENDING_SECS: u64 = 10 * 60;
/// How long another message waits for the ones a switch moved.
const MOVED_WAIT: Duration = Duration::from_secs(3 * 60);
/// How long another message waits for an agent that was stopped to end, so
/// that what it had in its queue goes first.
const ENDING_WAIT: Duration = Duration::from_secs(5);
/// Seconds after which an idle agent has a message in its conversation, or
/// never will.
const QUEUED_SECS: u64 = 60;

pub const SENDING: &str = "sending";
pub const FAILED: &str = "failed";
pub const HELD: &str = "held";
/// Typed into a busy agent, whose transcript does not have it yet.
pub const QUEUED: &str = "queued";
pub const REPLY: &str = "reply";
pub const NOTICE: &str = "notice";
/// Messages that waited in an agent's queue when it ended, for the next
/// agent. Not a `REPLY`: the queue can hold notices, which are not Rohan's
/// words.
pub const MOVED: &str = "moved";
/// A command from Claude Code's queue: always `FAILED`, never sent.
pub const COMMAND: &str = "command";

/// One message in the outbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutRow {
    pub id: String,
    pub session_id: String,
    /// `REPLY` (from Rohan), `NOTICE` (from orchestra), `MOVED` or `COMMAND`.
    pub kind: String,
    /// A notice's text as it is, the others as `Message::encode`: read it
    /// with `message`.
    pub text: String,
    /// `SENDING`, `FAILED`, `HELD` or `QUEUED`.
    pub state: String,
    pub error: String,
    pub created_at: u64,
    pub tried_at: u64,
    pub tries: u64,
    /// The process that sends it (`session::this_process`), or empty.
    pub owner: String,
    /// Of a `QUEUED` row: `Typed` as JSON.
    pub typed: String,
}

/// What a `QUEUED` row knows about its message.
#[derive(Serialize, Deserialize)]
struct Typed {
    /// Where the transcript ended before it was typed, or was last read.
    mark: Mark,
    /// The agent's process (`commands::agent_process`), or empty.
    agent: String,
    /// Whether the agent's screen lists it while it waits. Claude Code's is
    /// not read for that, so the chat shows the row.
    #[serde(default = "yes")]
    on_screen: bool,
}

fn yes() -> bool {
    true
}

impl OutRow {
    pub fn new(id: String, session_id: &str, kind: &str, text: &str, state: &str) -> Self {
        let now = session::unix_now();
        Self {
            id,
            session_id: session_id.into(),
            kind: kind.into(),
            text: text.into(),
            state: state.into(),
            error: String::new(),
            created_at: now,
            tried_at: if [SENDING, QUEUED].contains(&state) {
                now
            } else {
                0
            },
            tries: 0,
            owner: session::this_process().into(),
            typed: String::new(),
        }
    }

    pub fn message(&self) -> Message {
        if self.kind == NOTICE {
            Message::pasted(&self.text)
        } else {
            Message::decode(&self.text)
        }
    }

    fn typed(&self) -> Option<Typed> {
        serde_json::from_str(&self.typed).ok()
    }

    /// The process that has a `QUEUED` message, or empty.
    fn agent(&self) -> String {
        self.typed().map_or_else(String::new, |t| t.agent)
    }

    /// The state a chat shows. None for a queued message that the screen of
    /// its agent lists, while that is `alive`: the chat has it from there.
    pub fn shown_state(&self, alive: impl Fn() -> bool) -> Option<&str> {
        match self.state.as_str() {
            QUEUED if !alive() => Some(HELD),
            QUEUED => match self.typed() {
                Some(typed) if !typed.on_screen => Some(QUEUED),
                _ => None,
            },
            state => Some(state),
        }
    }
}

/// `f` on the database, tried for a few seconds and logged when it fails: a
/// row left `sending` would have nobody sending it.
fn with_db<T>(what: &str, f: impl Fn(&Db) -> rusqlite::Result<T>) -> Option<T> {
    for attempt in 1..=5 {
        match Db::open_default().and_then(|db| f(&db).map_err(|e| e.to_string())) {
            Ok(v) => return Some(v),
            Err(e) => crate::watch::log(&format!("outbox: {what}, try {attempt}: {e}")),
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    None
}

/// The result of `send`; a panic in it is a failed send, not a lost one.
fn caught(send: impl FnOnce() -> Result<(), SendError>) -> Result<(), SendError> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(send)).unwrap_or_else(|_| {
        Err(SendError::Unconfirmed(
            "orchestra crashed while sending; check the chat before sending it again".into(),
        ))
    })
}

fn send_to(sess: &mut Session, message: &Message) -> Result<(), SendError> {
    let state = AtomicU8::new(commands::SEND_PENDING);
    caught(|| commands::resume_and_send(sess, message, &state))
}

/// Send row `id`, already claimed as `sending`: gone once delivered, else
/// `failed` with the reason. Never retries. For the delivery log: the message
/// was `asked` for, and its row `stored`, at these times.
pub fn deliver(id: &str, asked: Instant, stored: Instant) {
    let row = with_db("read a reply", |db| db.outbox_read(id));
    if let Some(Some(row)) = row
        .as_ref()
        .filter(|r| r.as_ref().is_some_and(|r| r.kind == MOVED))
    {
        if let Some(mut s) = spawn::find_session(&row.session_id) {
            return deliver_moved(&mut s, row);
        }
    }
    let _log = delivery_log::start("reply", id, "-", asked);
    delivery_log::step_at("store", stored);
    delivery_log::step("pickup");
    let Some(Some(row)) = row else {
        crate::watch::log(&format!("outbox {id}: no such message"));
        delivery_log::end("failed: no such message");
        return;
    };
    let sent = match spawn::find_session(&row.session_id) {
        Some(mut s) => {
            delivery_log::to_session(&s.name);
            send_to(&mut s, &row.message())
        }
        None => Err(SendError::NotTyped("not sent: the session is gone".into())),
    };
    if let Err(e) = &sent {
        crate::watch::log(&format!("reply {id} not delivered: {e}"));
    }
    let sent = sent.map_err(String::from);
    settle(id, &sent);
    delivery_log::step("record");
    delivery_log::end_with(&sent);
}

/// Send a message typed on the board. `row` is its outbox row, gone once the
/// message is delivered; on an error the board settles it.
pub fn send_stored(
    row: Option<&str>,
    sess: &mut Session,
    message: &Message,
    state: &AtomicU8,
) -> Result<(), SendError> {
    let id = row.unwrap_or("-");
    let _log = delivery_log::start("board", id, &sess.name, Instant::now());
    let sent = caught(|| commands::resume_and_send(sess, message, state));
    if let (Ok(()), Some(id)) = (&sent, row) {
        settle(id, &Ok(()));
        delivery_log::step("record");
    }
    delivery_log::end_with(&sent);
    sent
}

/// Record how sending row `id` ended: delivered, or failed with the reason.
pub fn settle(id: &str, sent: &Result<(), String>) {
    with_db("record a reply", |db| match sent {
        Ok(()) => db.outbox_delivered(id, session::unix_now()),
        Err(e) => db.outbox_fail(id, e),
    });
}

/// What `store_moved` does when a row it replaces is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IfGone {
    /// Store the message all the same. For a switch, which has read the text
    /// and holds `switch::try_lock`, so that nobody else moves it: the old
    /// agent took it in, but the history for the new one may not have it.
    Insert,
    /// Store nothing: another process has moved it.
    Refuse,
}

/// Why a switch does not send what was in the queue of a Codex whose turn
/// cannot be ended.
const MAY_HAVE_IT: &str =
    "Codex may still have this message; check the chat before sending it again";

/// Store what an agent that ends had in its queue, `queued`: the texts as one
/// `MOVED` message in `state`, each command as a `COMMAND`. Of a busy pi or
/// Codex, `from` are the `QUEUED` rows of these texts, which this replaces.
/// `cut_off` goes first: the prompt for an agent whose turn on an earlier moved
/// message the switch cut off. The new message's id and its plain text; None
/// when nothing is to be sent, or a row of `from` is gone and `if_gone` refuses
/// that. On an error nothing stays stored.
pub fn store_moved(
    db: &Db,
    session_id: &str,
    queued: &[String],
    from: &[OutRow],
    cut_off: Option<&str>,
    state: &str,
    if_gone: IfGone,
) -> rusqlite::Result<Option<(String, String)>> {
    let (commands, texts): (Vec<String>, Vec<String>) = queued
        .iter()
        .cloned()
        .partition(|t| commands::leaves_no_row(t));
    let text = [
        cut_off.map(str::to_string),
        (!texts.is_empty()).then(|| history::resend_text(&texts)),
    ];
    let text = text.into_iter().flatten().collect::<Vec<_>>().join("\n\n");
    let row = |kind: &str, text: &str, state: &str| {
        let text = Message::from_transcript(text).encode();
        let id = uuid::Uuid::new_v4().to_string();
        OutRow::new(id, session_id, kind, &text, state)
    };
    let mut rows: Vec<OutRow> = commands
        .iter()
        .map(|c| OutRow {
            error: "a command for Claude Code; it was not run".into(),
            ..row(COMMAND, c, FAILED)
        })
        .collect();
    let moved = (!text.is_empty()).then(|| {
        let mut moved = row(MOVED, &text, state);
        let oldest = from.iter().map(|r| r.created_at).min();
        // A second earlier: the agent had these before anything that is still
        // to be sent, also what was stored in the same second.
        moved.created_at = oldest.map_or(moved.created_at, |at| at.saturating_sub(1));
        if state == FAILED {
            moved.error = MAY_HAVE_IT.into();
        }
        moved
    });
    rows.extend(moved.clone());
    let from: Vec<String> = from.iter().map(|r| r.id.clone()).collect();
    if rows.is_empty() || !db.outbox_replace(&from, &rows, if_gone)? {
        return Ok(None);
    }
    Ok(moved.map(|m| (m.id.clone(), m.message().plain())))
}

/// Keep a moved message whose agent does not run: `tick` sends it.
pub fn hold_moved(db: &Db, id: &str) {
    db.outbox_claim(id, SENDING, HELD, 0);
    crate::watch::ensure();
}

/// Send a moved message, already claimed as `sending`, and settle its row.
fn deliver_moved(sess: &mut Session, row: &OutRow) {
    let _log = delivery_log::start("moved", &row.id, &sess.name, Instant::now());
    let state = AtomicU8::new(commands::SEND_PENDING);
    let sent = caught(|| commands::resume_and_send_only(sess, &row.message(), &state));
    if let Err(e) = &sent {
        crate::watch::log(&format!("moved message {} not delivered: {e}", row.id));
    }
    with_db("record a moved message", |db| match &sent {
        Ok(()) => db.outbox_delivered(&row.id, session::unix_now()),
        Err(SendError::Unconfirmed(e)) => db.outbox_fail(&row.id, e),
        Err(e) => {
            db.outbox_hold_again(&row.id, &e.to_string())?;
            if !commands::agent_alive(&sess.name) {
                // Due as soon as it runs again, not after `RETRY_SECS`.
                db.outbox_claim(&row.id, HELD, HELD, 0);
            }
            Ok(())
        }
    });
    if matches!(sent, Err(SendError::NotTyped(_) | SendError::Cancelled)) {
        crate::watch::ensure();
    }
    delivery_log::step("record");
    delivery_log::end_with(&sent);
}

/// Send moved message `id`, stored as `sending`, to the agent that a switch
/// just started.
pub fn send_moved(session_id: &str, id: &str) {
    let Some(mut sess) = spawn::find_session(session_id) else {
        with_db("drop a moved message", |db| db.outbox_remove(id));
        return;
    };
    let Some(Some(row)) = with_db("read a moved message", |db| db.outbox_read(id)) else {
        return;
    };
    if sess.stopped.is_some() {
        with_db("hold a moved message", |db| {
            hold_moved(db, id);
            Ok(())
        });
    } else {
        deliver_moved(&mut sess, &row);
    }
}

/// Keep a message that a busy agent took, but whose text its transcript does
/// not have: of Claude Code one that it queued without the text. `mark`: where
/// the transcript ended before it was typed.
pub fn keep_typed(sess: &Session, mark: Mark, message: &Message) {
    let agent = match sess.remote {
        true => String::new(),
        false => commands::agent_process(&sess.name),
    };
    let mut row = OutRow::new(
        uuid::Uuid::new_v4().to_string(),
        &sess.id,
        MOVED,
        &message.encode(),
        QUEUED,
    );
    row.typed = as_json(&Typed {
        mark,
        agent,
        on_screen: sess.backend != Backend::Claude,
    });
    with_db("keep a queued message", |db| db.outbox_add(&row));
    crate::watch::ensure();
}

fn as_json(typed: &Typed) -> String {
    serde_json::to_string(typed).expect("a mark serializes")
}

/// Whether the agent already has `text`, typed after `mark`, in its
/// conversation. A row can prove an earlier message that still waits instead.
pub fn has_taken(sess: &Session, mark: &Mark, text: &str) -> bool {
    let rows = commands::current_transcript(sess).and_then(|p| commands::rows_since(&p, mark));
    let Some((rows, _)) = rows else {
        return false;
    };
    let mut texts: Vec<String> = Db::open_default()
        .map(|db| db.outbox_queued(&sess.id))
        .unwrap_or_default()
        .iter()
        .map(|r| r.message().plain())
        .collect();
    texts.push(text.into());
    let rows: Vec<String> = rows.iter().filter_map(history::user_row_text).collect();
    taken(&rows, &texts).last() == Some(&true)
}

/// The lines of `text` to compare by. Of each only its letters and digits:
/// Codex can lose a typed `?`. A line that has none counts without its
/// whitespace.
fn lines(text: &str) -> Vec<Line<'_>> {
    text.lines()
        .map(|raw| {
            let words: String = raw.chars().filter(|c| c.is_alphanumeric()).collect();
            let key = match words.is_empty() {
                true => commands::squash(raw),
                false => words,
            };
            Line { key, raw }
        })
        .filter(|l| !l.key.is_empty())
        .collect()
}

/// Whether `line` is nothing but the path of an image, in a form that Codex
/// 0.180.0 attaches: plain, quoted, with escaped spaces or as `file://`.
fn is_image_path(line: &str) -> bool {
    let line = line.trim();
    let quoted = line.starts_with(['\'', '"']);
    let one_word = !line.replace("\\ ", "").contains(char::is_whitespace);
    commands::ends_in_image(line) && (quoted || one_word)
}

/// Whether `line` is what Codex writes in the place of such a path:
/// `[Image #1]`.
fn is_image_mark(line: &str) -> bool {
    let number = line.trim().strip_prefix("[Image #");
    let number = number.and_then(|l| l.strip_suffix(']'));
    number.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// A line of a message or row: what to compare it by (see `lines`), and the
/// line itself.
struct Line<'a> {
    key: String,
    raw: &'a str,
}

impl Line<'_> {
    /// Whether the row's line `row` shows this line of a message.
    fn is_in(&self, row: &Line) -> bool {
        self.key == row.key || (is_image_path(self.raw) && is_image_mark(row.raw))
    }
}

/// Which of the messages `queued` are in `rows`, the texts of a transcript's
/// `user` rows: as a whole row, else as whole lines of one, since the agent can
/// take several messages in as one row. Each line of a row proves one message.
fn taken(rows: &[String], queued: &[String]) -> Vec<bool> {
    let same = |row: &[Line], want: &[Line]| {
        row.len() == want.len() && want.iter().zip(row).all(|(w, r)| w.is_in(r))
    };
    let mut rows: Vec<Vec<Line>> = rows.iter().map(|r| lines(r)).collect();
    queued
        .iter()
        .map(|text| {
            let want = lines(text);
            if want.is_empty() {
                return true;
            }
            if let Some(row) = rows.iter_mut().find(|r| same(r, &want)) {
                row.clear();
                return true;
            }
            rows.iter_mut().any(|row| {
                let at = row.windows(want.len()).position(|w| same(w, &want));
                if let Some(at) = at {
                    row.drain(at..at + want.len());
                }
                at.is_some()
            })
        })
        .collect()
}

/// `taken` for Claude Code, which puts tags and line breaks around a paste:
/// compared without both. A whole row first, then a part of one, since text
/// already in the input box joins a message.
fn claude_taken(rows: &[String], queued: &[String]) -> Vec<bool> {
    let plain = |t: &String| commands::squash(&message::without_tags(t));
    let mut rows: Vec<String> = rows.iter().map(plain).collect();
    let queued: Vec<String> = queued.iter().map(plain).collect();
    let mut done: Vec<bool> = queued
        .iter()
        .map(|text| {
            if text.is_empty() {
                return true;
            }
            let row = rows.iter_mut().find(|r| *r == text);
            row.map(|r| r.clear()).is_some()
        })
        .collect();
    for (text, done) in queued.iter().zip(&mut done).filter(|(_, d)| !**d) {
        if let Some(row) = rows.iter_mut().find(|r| r.contains(text)) {
            *row = row.replacen(text, "", 1);
            *done = true;
        }
    }
    done
}

/// Remove the queued messages that the agent of `sess` has taken into its
/// conversation, or that Rohan took back, and return the others. All of them,
/// unchanged, when its transcript cannot be read.
pub fn settle_queued(db: &Db, sess: &Session) -> Vec<OutRow> {
    let rows = db.outbox_queued(&sess.id);
    if rows.is_empty() {
        return rows;
    }
    match commands::current_transcript(sess) {
        Some(path) => settle_queued_at(db, rows, &path, sess.backend),
        None => rows,
    }
}

/// What a transcript says after one mark about the messages typed, and the mark
/// at its end.
type Since = (Vec<history::Told>, Mark);

/// The rows about typed messages after each of `marks`. None when the file
/// cannot be read, or grew between the reads.
fn read_since(path: &Path, marks: &[Mark], backend: Backend) -> Option<Vec<Since>> {
    let mut read: Vec<Since> = Vec::new();
    for mark in marks {
        let (rows, end) = commands::rows_since(path, mark)?;
        if read
            .first()
            .is_some_and(|(_, first)| !first.same_place(&end))
        {
            return None;
        }
        let told = |row| match backend {
            Backend::Claude => history::claude_row(row),
            Backend::Pi | Backend::Codex => history::user_row_text(row).map(history::Told::Has),
        };
        read.push((rows.iter().filter_map(told).collect(), end));
    }
    Some(read)
}

fn settle_queued_at(db: &Db, mut rows: Vec<OutRow>, path: &Path, backend: Backend) -> Vec<OutRow> {
    let typed: Option<Vec<Typed>> = rows.iter().map(OutRow::typed).collect();
    let Some(typed) = typed else {
        return rows;
    };
    let marks: Vec<Mark> = typed.iter().map(|t| t.mark.clone()).collect();
    let Some(since) = (0..5).find_map(|_| read_since(path, &marks, backend)) else {
        return rows;
    };
    // A row counts only for the messages typed before it: the rows
    // between one message and the next, for the messages up to that one.
    let mut done = vec![false; rows.len()];
    for i in 0..rows.len() {
        let later = since.get(i + 1).map_or(0, |(told, _)| told.len());
        let told = &since[i].0;
        let between = &told[..told.len().saturating_sub(later)];
        if between.contains(&history::Told::TakenBack) {
            done[..=i].fill(true);
            continue;
        }
        let texts: Vec<String> = between
            .iter()
            .filter_map(|t| match t {
                history::Told::Has(text) => Some(text.clone()),
                history::Told::TakenBack => None,
            })
            .collect();
        let open: Vec<usize> = (0..=i).filter(|j| !done[*j]).collect();
        let queued: Vec<String> = open.iter().map(|j| rows[*j].message().plain()).collect();
        let had = match backend {
            Backend::Claude => claude_taken(&texts, &queued),
            Backend::Pi | Backend::Codex => taken(&texts, &queued),
        };
        for (j, had) in open.into_iter().zip(had) {
            done[j] = had;
        }
    }
    let ends: Vec<String> = typed
        .into_iter()
        .zip(since)
        .map(|(t, (_, mark))| as_json(&Typed { mark, ..t }))
        .collect();
    let gone: Vec<&OutRow> = (0..rows.len())
        .filter(|i| done[*i])
        .map(|i| &rows[i])
        .collect();
    let left: Vec<(&OutRow, String)> = (0..rows.len())
        .filter(|i| !done[*i] && rows[*i].typed != ends[*i])
        .map(|i| (&rows[i], ends[i].clone()))
        .collect();
    if let Err(e) = db.outbox_settle(&gone, &left) {
        crate::watch::log(&format!("outbox: settle queued messages: {e}"));
    }
    let mut keep = done.iter().map(|d| !d);
    rows.retain(|_| keep.next() == Some(true));
    rows
}

/// The messages that the agent in tmux session `name` has in its queue and
/// that only the outbox knows, oldest first.
pub fn queued_messages(name: &str) -> Vec<Message> {
    let (Some(sess), Ok(db)) = (spawn::find_session(name), Db::open_default()) else {
        return Vec::new();
    };
    let rows = settle_queued(&db, &sess);
    rows.iter().map(OutRow::message).collect()
}

/// What `requeue` found.
#[derive(Debug, PartialEq, Eq)]
pub enum Queue {
    /// No message waits in an agent's queue.
    Empty,
    /// The agent that has them still works, or may.
    Later,
    /// It ended without them: they are one `MOVED` message now, `HELD`.
    Moved,
    /// A switch is at work, which settles them itself.
    Switching,
}

/// The right to switch `sess`; None while a switch has it.
fn switching(sess: &Session) -> Option<LockFile> {
    switch::try_lock(&sess.id).ok().flatten()
}

/// Settle the queued messages of `sess`, and take back those of an agent that
/// has ended.
pub fn requeue(db: &Db, sess: &Session) -> Queue {
    let rows = db.outbox_queued(&sess.id);
    if rows.is_empty() {
        return Queue::Empty;
    }
    if switching(sess).is_none() {
        return Queue::Switching;
    }
    let later = || match settle_queued(db, sess).is_empty() {
        true => Queue::Empty,
        false => Queue::Later,
    };
    let runs = |r: &OutRow| match r.agent().split_once(' ') {
        Some((pid, start)) => pid.parse().is_ok_and(|pid| session::pid_alive(pid, start)),
        // Not known which process has it.
        None => sess.remote || commands::agent_alive(&sess.name),
    };
    if rows.iter().any(runs) {
        return later();
    }
    // Codex's daemon goes on without the pane.
    match codex_server::turn(sess) {
        Turn::None => {}
        Turn::Running(_) => return later(),
        Turn::Unknown => {
            let left = settle_queued(db, sess);
            let old = session::unix_now().saturating_sub(SENDING_SECS);
            let (failed, rest): (Vec<&OutRow>, Vec<&OutRow>) =
                left.iter().partition(|r| r.tried_at < old);
            for r in failed {
                fail_one(
                    db,
                    r,
                    "Codex did not say whether it has this message; check the chat before sending it again",
                );
            }
            return match rest.is_empty() {
                true => Queue::Empty,
                false => Queue::Later,
            };
        }
    }
    // Held until they are stored: a switch that began in between would store
    // them a second time.
    let Some(_lock) = switching(sess) else {
        return Queue::Switching;
    };
    let left = settle_queued(db, sess);
    if left.is_empty() {
        return Queue::Empty;
    }
    let texts: Vec<String> = left.iter().map(|r| r.message().plain()).collect();
    match store_moved(db, &sess.id, &texts, &left, None, HELD, IfGone::Refuse) {
        // None: another process has just moved them.
        Ok(_) => {
            crate::watch::ensure();
            Queue::Moved
        }
        Err(e) => {
            crate::watch::log(&format!("outbox: move queued messages: {e}"));
            Queue::Later
        }
    }
}

/// Fail a queued message, unless it was settled or moved meanwhile.
fn fail_one(db: &Db, row: &OutRow, error: &str) {
    if db.outbox_claim(&row.id, QUEUED, FAILED, row.tried_at) {
        let _ = db.outbox_fail(&row.id, error);
    }
}

/// Fail what the agent of `sess`, which was restarted, had in its queue: for a
/// session whose transcript here can lag.
pub fn fail_queued(db: &Db, sess: &Session) {
    for r in settle_queued(db, sess) {
        fail_one(
            db,
            &r,
            "the agent was restarted; check the chat before sending it again",
        );
    }
}

/// Rohan took `texts` out of the queue of the agent in tmux session `name`.
pub fn taken_back(name: &str, texts: &[Message]) {
    if texts.is_empty() {
        return;
    }
    let Some(sess) = spawn::find_session(name) else {
        return;
    };
    let texts: Vec<String> = texts.iter().map(|t| commands::squash(&t.plain())).collect();
    with_db("take back queued messages", |db| {
        for r in db.outbox_queued(&sess.id) {
            let text = commands::squash(&r.message().plain());
            if texts.iter().any(|t| t.contains(&text)) {
                db.outbox_remove(&r.id)?;
            }
        }
        Ok(())
    });
}

/// Whether an agent that is not the one in `sess`'s pane now has a queued
/// message: it was stopped, and has not ended yet.
fn still_ending(db: &Db, sess: &Session) -> bool {
    let now = commands::agent_process(&sess.name);
    let rows = db.outbox_queued(&sess.id);
    let mut agents = rows.iter().map(OutRow::agent);
    agents.any(|agent| !agent.is_empty() && agent != now)
}

/// Before any other message is typed into `sess`: send the ones moved to it,
/// by a switch or from the queue of an agent that ended, each at most once, and
/// wait for one that is being sent.
pub fn moved_first(sess: &mut Session) {
    let Ok(db) = Db::open_default() else {
        return;
    };
    let ending = Instant::now() + ENDING_WAIT;
    loop {
        let wait = match requeue(&db, sess) {
            Queue::Later => still_ending(&db, sess),
            // Its lock is let go just after its messages are to be sent.
            Queue::Switching => true,
            Queue::Empty | Queue::Moved => false,
        };
        if !wait || Instant::now() >= ending {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    let deadline = Instant::now() + MOVED_WAIT;
    let mut tried: Vec<String> = Vec::new();
    loop {
        let rows = db.outbox_moved(&sess.id);
        let Some(row) = rows.iter().find(|r| !tried.contains(&r.id)) else {
            break;
        };
        if db.outbox_claim(&row.id, HELD, SENDING, session::unix_now()) {
            // As in `tick`: a power loss must not send it twice.
            db.sync("a moved message");
            tried.push(row.id.clone());
            deliver_moved(sess, row);
            continue;
        }
        settle_dead(&db, false);
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// What happened to a notice.
#[derive(Debug, PartialEq, Eq)]
pub enum Told {
    Sent,
    /// Kept: `tick` sends it once the session can take it.
    Held,
    /// Typed, but the session did not show that it took it.
    Failed(String),
}

/// Whether a notice for `sess` waits for `tick`: its agent does not run, or a
/// message that a switch moved goes first.
fn keeps_notice(db: &Db, sess: &Session, alive: bool) -> bool {
    !alive || !db.outbox_moved(&sess.id).is_empty()
}

/// Tell `sess` something from orchestra, or keep it until `sess` can take it.
pub fn notify(db: &Db, sess: &Session, text: &str) -> Told {
    let add = |state: &str| {
        let row = OutRow::new(
            uuid::Uuid::new_v4().to_string(),
            &sess.id,
            NOTICE,
            text,
            state,
        );
        db.outbox_add(&row).map(|_| row.id)
    };
    let held = |kept: rusqlite::Result<()>| match kept {
        Ok(()) => {
            crate::watch::ensure();
            Told::Held
        }
        Err(e) => Told::Failed(format!("could not keep the notice: {e}")),
    };
    requeue(db, sess);
    if keeps_notice(db, sess, commands::agent_alive(&sess.name)) {
        return held(add(HELD).map(|_| ()));
    }
    let asked = Instant::now();
    // Stored before it is typed: this process may end while it waits.
    let stored = add(SENDING);
    let id = stored.as_deref().unwrap_or("-");
    let _log = delivery_log::start("notice", id, &sess.name, asked);
    delivery_log::step("store");
    let sent = caught(|| commands::send_to_session(&sess.name, &Message::pasted(text)));
    let error = sent.as_ref().err().map(SendError::to_string);
    let told = match stored {
        Ok(id) => settle_notice(db, &id, sent, held),
        Err(e) => {
            crate::watch::log(&format!("notice to {} not stored: {e}", sess.name));
            match sent {
                Ok(()) => Told::Sent,
                Err(e) => Told::Failed(e.to_string()),
            }
        }
    };
    delivery_log::step("record");
    delivery_log::end(&match &told {
        Told::Sent => "sent".into(),
        Told::Held => format!("held: {}", error.unwrap_or_default()),
        Told::Failed(e) => format!("failed: {e}"),
    });
    told
}

/// Record how sending notice `id` ended. `held` keeps it for `tick`.
fn settle_notice(
    db: &Db,
    id: &str,
    sent: Result<(), SendError>,
    held: impl Fn(rusqlite::Result<()>) -> Told,
) -> Told {
    match sent {
        Ok(()) => {
            if let Err(e) = db.outbox_remove(id) {
                crate::watch::log(&format!("notice {id} sent, but not removed: {e}"));
            }
            Told::Sent
        }
        Err(SendError::Unconfirmed(e)) => {
            let _ = db.outbox_fail(id, &e);
            Told::Failed(e)
        }
        // Tried at 0: `tick` may send it as soon as the agent can take it.
        Err(e @ (SendError::NotTyped(_) | SendError::Cancelled)) => {
            if db.outbox_claim(id, SENDING, HELD, 0) {
                held(Ok(()))
            } else {
                Told::Failed(e.to_string())
            }
        }
    }
}

/// Keep a notice for `sess`; `tick` sends it. For callers that must not wait,
/// or that the sending itself would need.
pub fn hold(db: &Db, sess: &Session, text: &str) {
    let id = uuid::Uuid::new_v4().to_string();
    match db.outbox_add(&OutRow::new(id, &sess.id, NOTICE, text, HELD)) {
        Ok(_) => crate::watch::ensure(),
        Err(e) => crate::watch::log(&format!("notice to {} not kept: {e}", sess.name)),
    }
}

/// `notify` on the real database, for callers that have none open.
pub fn notify_stored(sess: &Session, text: &str) -> Told {
    with_db("tell a session", |db| Ok(notify(db, sess, text))).unwrap_or_else(|| {
        Told::Failed("the database is not available, so the notice was not sent".into())
    })
}

/// `notify_stored` on its own thread, for callers that must not wait.
pub fn notify_on_thread((sess, text): (Session, String)) {
    let work = crate::handover::work();
    std::thread::spawn(move || {
        let _work = work;
        if let Told::Failed(e) = notify_stored(&sess, &text) {
            crate::watch::log(&format!("notice to {}: {e}", sess.name));
        }
    });
}

/// Fail every row whose sender no longer runs. Rows of no known sender are
/// left to `tick`. `own`: also the rows of this very process, left by the
/// build before a switch (handover.rs).
pub fn settle_dead(db: &Db, own: bool) {
    for row in db.outbox_rows().iter().filter(|r| r.state == SENDING) {
        let Some((pid, start)) = row.owner.split_once(' ') else {
            continue;
        };
        let left = own && row.owner == session::this_process();
        if !left && pid.parse().is_ok_and(|pid| session::pid_alive(pid, start)) {
            continue;
        }
        let _ = db.outbox_fail_owned(
            &row.id,
            &row.owner,
            "the program sending it stopped; check the chat before sending it again",
        );
    }
}

/// Whether held notices may go to `sess` now: its agent runs and is not on a
/// question, or it is a stopped project orchestrator, which this starts. Not
/// now when tmux does not answer.
fn can_take(db: &Db, sess: &Session) -> bool {
    // Its pane may be there only to fetch the last files of its box, which
    // ends; a notice would start it again.
    if sess.remote && commands::try_delivery_lock(&sess.name).is_none() {
        return false;
    }
    if commands::agent_alive(&sess.name) {
        match try_pane_state(&sess.name) {
            Ok(state) => state != PaneState::Waiting,
            Err(e) => e.kind() != ErrorKind::TimedOut,
        }
    } else {
        db.lead_of_session(&sess.id).is_some()
    }
}

/// The sessions whose queued messages a thread looks at now.
static SETTLING: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// A session id in `SETTLING`, until dropped.
struct Settling(String);

impl Settling {
    fn begin(session_id: &str) -> Option<Self> {
        let mut ids = SETTLING.lock().unwrap_or_else(|e| e.into_inner());
        let new = ids.get_or_insert_default().insert(session_id.into());
        new.then(|| Self(session_id.into()))
    }
}

impl Drop for Settling {
    fn drop(&mut self) {
        let mut ids = SETTLING.lock().unwrap_or_else(|e| e.into_inner());
        ids.get_or_insert_default().remove(&self.0);
    }
}

/// Settle or move the queued messages of `sess`, and fail those that an idle
/// agent does not have.
fn look_at_queue(db: &Db, sess: &Session) {
    // The screen first: what it no longer shows is in the transcript by then.
    let idle = matches!(try_pane_state(&sess.name), Ok(PaneState::Idle));
    let none_shown = commands::capture(&sess.name)
        .is_some_and(|s| screen_queue(&s).is_empty() && !commands::shows_claude_queue(&s));
    if requeue(db, sess) != Queue::Later || !idle || !none_shown {
        return;
    }
    let old = session::unix_now().saturating_sub(QUEUED_SECS);
    for r in db.outbox_queued(&sess.id) {
        if r.tried_at < old {
            fail_one(
                db,
                &r,
                "typed into the agent, but it is not in its conversation; check the chat before sending it again",
            );
        }
    }
}

/// `look_at_queue` for every session that has queued messages, each on a thread
/// of its own.
fn look_at_queues(rows: &[OutRow]) {
    let ids: HashSet<&str> = rows
        .iter()
        .filter(|r| r.state == QUEUED)
        .map(|r| r.session_id.as_str())
        .collect();
    for id in ids {
        let Some(sess) = spawn::find_session(id) else {
            continue;
        };
        let Some(settling) = Settling::begin(id) else {
            continue;
        };
        let work = crate::handover::work();
        std::thread::spawn(move || {
            let _work = work;
            let _settling = settling;
            match Db::open_default() {
                Ok(db) => look_at_queue(&db, &sess),
                Err(e) => crate::watch::log(&format!("outbox: queued messages: {e}")),
            }
        });
    }
}

/// Called by the watcher every 5 s: send held notices to the sessions that
/// can take them now, settle queued messages, and settle rows nobody works on
/// any more.
pub fn tick(db: &Db, now: u64) {
    settle_dead(db, false);
    let _ = db.outbox_forget(now.saturating_sub(KEEP_SECS));
    let mut held: Vec<(String, Vec<OutRow>)> = Vec::new();
    let rows = db.outbox_rows();
    look_at_queues(&rows);
    for row in rows {
        if row.state == SENDING {
            if now.saturating_sub(row.tried_at) > SENDING_SECS {
                let _ = db.outbox_fail(
                    &row.id,
                    "interrupted while sending; check the chat before sending it again",
                );
            }
        } else if now.saturating_sub(row.created_at) > KEEP_SECS {
            crate::watch::log(&format!(
                "dropped a {} {} for session {} after 7 days: {}",
                row.state,
                row.kind,
                row.session_id,
                row.message().plain()
            ));
            let _ = db.outbox_remove(&row.id);
        } else if row.state == HELD && now.saturating_sub(row.tried_at) >= RETRY_SECS {
            match held.iter_mut().find(|(s, _)| *s == row.session_id) {
                Some((_, rows)) => rows.push(row),
                None => held.push((row.session_id.clone(), vec![row])),
            }
        }
    }
    let mut claimed = Vec::new();
    for (session_id, mut rows) in held {
        let Some(sess) = spawn::find_session(&session_id).filter(|s| can_take(db, s)) else {
            continue;
        };
        let moved = rows.iter().any(|r| r.kind == MOVED);
        rows.retain(|r| r.kind != MOVED && db.outbox_claim(&r.id, HELD, SENDING, now));
        if moved || !rows.is_empty() {
            claimed.push((sess, rows));
        }
    }
    if claimed.is_empty() {
        return;
    }
    // Before they are typed: after a power loss, rows that are `held` again
    // would be sent a second time.
    db.sync("held notices");
    for (mut sess, rows) in claimed {
        // Moved messages first: `send_held` does the same before its own.
        let work = crate::handover::work();
        std::thread::spawn(move || {
            let _work = work;
            match rows.is_empty() {
                true => moved_first(&mut sess),
                false => send_held(sess, rows),
            }
        });
    }
}

/// Send claimed notices to `sess` as one message and settle their rows.
fn send_held(mut sess: Session, rows: Vec<OutRow>) {
    let text = rows
        .iter()
        .map(|r| r.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    let first = rows.first().map_or("-", |r| r.id.as_str());
    let _log = delivery_log::start("held", first, &sess.name, Instant::now());
    let sent = send_to(&mut sess, &Message::pasted(&text));
    crate::watch::log(&match &sent {
        Ok(()) => format!("{} held notices sent to {}", rows.len(), sess.name),
        Err(e) => format!("held notices to {}: {e}", sess.name),
    });
    for r in &rows {
        with_db("record a notice", |db| match &sent {
            Ok(()) => db.outbox_remove(&r.id),
            Err(SendError::Unconfirmed(e)) => db.outbox_fail(&r.id, e),
            Err(e) => db.outbox_hold_again(&r.id, &e.to_string()),
        });
    }
    delivery_log::step("record");
    delivery_log::end(&match &sent {
        Ok(()) => "sent".into(),
        Err(SendError::Unconfirmed(e)) => format!("failed: {e}"),
        Err(e) => format!("held: {e}"),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notice_to_a_stopped_session_is_held() {
        let db = Db::open_in_memory().unwrap();
        let s = Session::new(
            "outbox-no-such-session".into(),
            "p".into(),
            "/tmp".into(),
            Backend::Claude,
        );
        assert_eq!(notify(&db, &s, "[orchestra] hello"), Told::Held);
        let rows = db.outbox_rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (
                rows[0].session_id.as_str(),
                rows[0].kind.as_str(),
                rows[0].state.as_str(),
                rows[0].text.as_str()
            ),
            (s.id.as_str(), NOTICE, HELD, "[orchestra] hello")
        );
    }

    #[test]
    fn a_dead_senders_row_is_failed() {
        let db = Db::open_in_memory().unwrap();
        let add = |id: &str, owner: &str| {
            let mut row = OutRow::new(id.into(), "gone", REPLY, "t", SENDING);
            row.owner = owner.into();
            db.outbox_add(&row).unwrap();
        };
        let me = session::this_process();
        let (pid, _) = me.split_once(' ').unwrap();
        add("live", me);
        add("dead", &format!("{} 1", u32::MAX));
        add("reused pid", &format!("{pid} 1"));
        add("unknown", "");
        settle_dead(&db, false);
        for (id, state) in [
            ("live", SENDING),
            ("dead", FAILED),
            ("reused pid", FAILED),
            ("unknown", SENDING),
        ] {
            assert_eq!(db.outbox_row(id).unwrap().state, state, "{id}");
        }
        let error = db.outbox_row("dead").unwrap().error;
        assert!(error.starts_with("the program sending it stopped"));
    }

    #[test]
    fn a_switch_fails_what_the_build_before_was_sending() {
        let me = session::this_process();
        if me.is_empty() {
            return; // macOS
        }
        let db = Db::open_in_memory().unwrap();
        let mut row = OutRow::new("own".into(), "gone", REPLY, "t", SENDING);
        row.owner = me.into();
        db.outbox_add(&row).unwrap();
        for (own, state) in [(false, SENDING), (true, FAILED)] {
            settle_dead(&db, own);
            assert_eq!(db.outbox_row("own").unwrap().state, state, "{own}");
        }
    }

    #[test]
    fn outbox_reply_keeps_its_parts() {
        let db = Db::open_in_memory().unwrap();
        let m = Message::from_parts([("see ".into(), false), ("a\nb".into(), true)]);
        for (id, kind, text) in [
            ("r", REPLY, m.encode()),
            ("m", MOVED, m.encode()),
            ("n", NOTICE, "news".into()),
        ] {
            db.outbox_add(&OutRow::new(id.into(), "s", kind, &text, SENDING))
                .unwrap();
        }
        assert_eq!(db.outbox_row("r").unwrap().message(), m);
        assert_eq!(db.outbox_row("m").unwrap().message(), m);
        assert_eq!(
            db.outbox_row("n").unwrap().message(),
            Message::pasted("news")
        );
    }

    fn moved(queued: &[&str], cut_off: Option<&str>) -> (Option<String>, Vec<OutRow>) {
        let db = Db::open_in_memory().unwrap();
        let queued: Vec<String> = queued.iter().map(|t| t.to_string()).collect();
        let stored = store_moved(&db, "s", &queued, &[], cut_off, SENDING, IfGone::Refuse).unwrap();
        let rows = db.outbox_rows();
        if let Some((id, text)) = &stored {
            let row = db.outbox_row(id).unwrap();
            assert_eq!((row.kind.as_str(), row.state.as_str()), (MOVED, SENDING));
            assert_eq!(&row.message().plain(), text);
        }
        (stored.map(|(_, text)| text), rows)
    }

    #[test]
    fn queued_commands_are_not_sent() {
        let (text, rows) = moved(&["a", "/compact", "/root/x is broken", "!ls"], None);
        assert_eq!(text.as_deref(), Some("a\n\n/root/x is broken"));
        let commands: Vec<_> = rows
            .iter()
            .filter(|r| r.kind == COMMAND)
            .map(|r| (r.message().plain(), r.state.as_str(), r.error.as_str()))
            .collect();
        let error = "a command for Claude Code; it was not run";
        assert_eq!(
            commands,
            [
                ("/compact".to_string(), FAILED, error),
                ("!ls".to_string(), FAILED, error)
            ]
        );
        assert_eq!(rows.len(), 3);
    }

    #[test]
    fn only_commands_send_nothing() {
        let (text, rows) = moved(&["/compact"], None);
        assert_eq!((text, rows.len()), (None, 1));
        assert_eq!(moved(&[], None), (None, vec![]));
    }

    #[test]
    fn a_cut_off_answer_comes_first() {
        let (text, _) = moved(&["b", "c"], Some("go on"));
        assert_eq!(text.as_deref(), Some("go on\n\nb\n\nc"));
        assert_eq!(moved(&[], Some("go on")).0.as_deref(), Some("go on"));
    }

    #[test]
    fn a_notice_waits_for_a_moved_message() {
        let db = Db::open_in_memory().unwrap();
        let s = Session::new("m".into(), "p".into(), "/tmp".into(), Backend::Pi);
        assert!(!keeps_notice(&db, &s, true));
        store_moved(
            &db,
            &s.id,
            &["a".to_string()],
            &[],
            None,
            SENDING,
            IfGone::Refuse,
        )
        .unwrap();
        assert!(keeps_notice(&db, &s, true));
        assert_eq!(notify(&db, &s, "news"), Told::Held);
        let states: Vec<_> = db
            .outbox_rows()
            .into_iter()
            .map(|r| (r.kind, r.state))
            .collect();
        assert_eq!(
            states,
            [(MOVED.into(), SENDING.into()), (NOTICE.into(), HELD.into())]
        );
    }

    #[test]
    fn taken_matches_whole_lines() {
        let taken = |rows: &[&str], queued: &[&str]| {
            let own = |t: &[&str]| t.iter().map(|t| t.to_string()).collect::<Vec<_>>();
            super::taken(&own(rows), &own(queued))
        };
        assert_eq!(taken(&["yesterday"], &["yes"]), [false]);
        assert_eq!(taken(&["yes"], &["yes", "yes"]), [true, false]);
        assert_eq!(taken(&["yes", "yes"], &["yes", "yes"]), [true, true]);
        assert_eq!(taken(&["a\n\nb"], &["a", "b"]), [true, true]);
        assert_eq!(taken(&["a\n\nb"], &["b", "a", "a"]), [true, true, false]);
        assert_eq!(taken(&["x\ty"], &["x    y"]), [true]);
        assert_eq!(taken(&["b", "a"], &["a", "b"]), [true, true]);
        // The whole row is the better proof.
        assert_eq!(taken(&["a\nb", "a"], &["a", "a\nb"]), [true, true]);
        assert_eq!(taken(&["is it done"], &["is it done?"]), [true]);
        assert_eq!(taken(&["!!"], &["??"]), [false]);
    }

    #[test]
    fn an_image_path_is_taken_as_codex_shows_it() {
        // The rows of Codex 0.180.0.
        let row = |text: &str| {
            let image =
                "<image name=[Image #1] path=\"/tmp/codex-clipboard-o4NkT9.png\">\n</image>";
            format!("{image}\n{text}")
        };
        let taken = |rows: &[String], queued: &[&str]| {
            super::taken(
                rows,
                &queued.iter().map(|t| t.to_string()).collect::<Vec<_>>(),
            )
        };
        let cases = [
            ("[Image #1]", "/w/a.png"),
            (
                "C2 before\n[Image #1] \nC2 after",
                "C2 before\n/w/a.png\nC2 after",
            ),
            (
                "C4 two\n[Image #1] \n[Image #2]",
                "C4 two\n/w/a.png\n/w/c.gif",
            ),
            ("C5 upper\n[Image #1]", "C5 upper\n/w/B.PNG"),
            ("C7 quoted\n[Image #1]", "C7 quoted\n'/w/a b.png'"),
            ("C8 url\n[Image #1]", "C8 url\nfile:///w/a.png"),
            ("C9 escaped\n[Image #1]", "C9 escaped\n/w/a\\ b.png"),
            ("C10 jpg\n[Image #1]", "C10 jpg\n/w/as.jpg"),
            ("C11 jpeg\n[Image #1]", "C11 jpeg\n/w/as.jpeg"),
            ("C12 webp\n[Image #1]", "C12 webp\n/w/as.webp"),
        ];
        for (shown, text) in cases {
            assert_eq!(taken(&[row(shown)], &[text]), [true], "{text}");
        }
        // These stay text.
        for text in [
            "C3 text\n[Attached image: /w/a.png]",
            "C6 spaces\n/w/a b.png",
            "C13 bmp\n/w/as.bmp",
            "C14 missing\n/w/none.png",
            "C15 inline /w/a.png",
        ] {
            assert_eq!(taken(&[text.to_string()], &[text]), [true], "{text}");
        }
        // One row proves one message, and only a path becomes an image.
        let one = [row("[Image #1]")];
        assert_eq!(taken(&one, &["/w/a.png", "/w/b.png"]), [true, false]);
        for text in [
            "see /w/a.png",
            "[Attached image: /w/a.png]",
            "/w/a.bmp",
            "yes",
        ] {
            assert_eq!(taken(&one, &[text]), [false], "{text}");
        }
    }

    #[test]
    fn a_message_that_codex_may_still_have_is_not_sent() {
        let db = Db::open_in_memory().unwrap();
        let queued = ["a".to_string(), "b".to_string()];
        store_moved(&db, "s", &queued, &[], None, FAILED, IfGone::Insert).unwrap();
        let rows = db.outbox_rows();
        assert_eq!(texts(&rows), ["a\n\nb"]);
        assert_eq!(
            (rows[0].state.as_str(), rows[0].error.as_str()),
            (FAILED, MAY_HAVE_IT)
        );
        assert!(db.outbox_moved("s").is_empty());
    }

    /// A pi session with a transcript of its own, removed when dropped.
    struct PiSession(Session);

    impl PiSession {
        fn new(name: &str) -> Self {
            let s = Session::new(name.into(), "p".into(), "/tmp".into(), Backend::Pi);
            std::fs::create_dir_all(s.pi_session_dir()).unwrap();
            let own = Self(s);
            own.write("{\"type\":\"session\"}\n");
            own
        }

        fn file(&self) -> std::path::PathBuf {
            self.0.pi_session_dir().join("a.jsonl")
        }

        fn write(&self, line: &str) {
            use std::io::Write;
            let mut f = std::fs::File::options()
                .create(true)
                .append(true)
                .open(self.file())
                .unwrap();
            f.write_all(line.as_bytes()).unwrap();
        }

        /// The agent takes `text` in.
        fn takes(&self, text: &str) {
            let row = serde_json::json!({"type": "message",
                "message": {"role": "user", "content": [{"type": "text", "text": text}]}});
            self.write(&format!("{row}\n"));
        }

        /// `text` was typed into process `agent` just now.
        fn typed(&self, db: &Db, text: &str, agent: &str) {
            let id = uuid::Uuid::new_v4().to_string();
            let mut row = OutRow::new(id, &self.0.id, MOVED, text, QUEUED);
            row.typed = as_json(&Typed {
                mark: commands::mark_at(Some(self.file())),
                agent: agent.into(),
                on_screen: true,
            });
            assert!(db.outbox_add(&row).unwrap());
        }
    }

    impl Drop for PiSession {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.0.pi_session_dir());
        }
    }

    /// A Claude Code session with a transcript of its own, removed when
    /// dropped.
    struct ClaudeSession {
        sess: Session,
        file: std::path::PathBuf,
        _cwd: tempfile::TempDir,
    }

    impl ClaudeSession {
        fn new(name: &str) -> Self {
            let cwd = tempfile::tempdir().unwrap();
            let path = cwd.path().to_string_lossy().to_string();
            let dir = history::claude_project_dir(&path);
            std::fs::create_dir_all(&dir).unwrap();
            let sess = Session::new(name.into(), "p".into(), path, Backend::Claude);
            let file = dir.join(format!("{}.jsonl", sess.id));
            let own = Self {
                sess,
                file,
                _cwd: cwd,
            };
            own.write(&serde_json::json!({"type": "user",
                "message": {"role": "user", "content": "start"}}));
            own
        }

        fn write(&self, row: &serde_json::Value) {
            use std::io::Write;
            let mut f = std::fs::File::options()
                .create(true)
                .append(true)
                .open(&self.file)
                .unwrap();
            writeln!(f, "{row}").unwrap();
        }

        fn queue_op(&self, operation: &str) {
            self.write(&serde_json::json!({"type": "queue-operation", "operation": operation}));
        }

        /// `text` was typed into it just now.
        fn typed(&self, db: &Db, text: &str) {
            let id = uuid::Uuid::new_v4().to_string();
            let mut row = OutRow::new(id, &self.sess.id, MOVED, text, QUEUED);
            row.typed = as_json(&Typed {
                mark: commands::mark_at(Some(self.file.clone())),
                agent: "1 0".into(),
                on_screen: false,
            });
            assert!(db.outbox_add(&row).unwrap());
        }
    }

    impl Drop for ClaudeSession {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.file.parent().unwrap());
        }
    }

    #[test]
    fn claude_taken_matches_whole_rows_first() {
        let taken = |rows: &[&str], queued: &[&str]| {
            let own = |t: &[&str]| t.iter().map(|t| t.to_string()).collect::<Vec<_>>();
            super::claude_taken(&own(rows), &own(queued))
        };
        let queued = ["ok", "looks ok too"];
        assert_eq!(taken(&["looks ok too", "ok"], &queued), [true, true]);
        assert_eq!(taken(&["looks ok too"], &queued), [false, true]);
        assert_eq!(taken(&["yes"], &["yes", "yes"]), [true, false]);
        let tagged = "see\n\n<pasted_content id=\"1\">\na\nb\n</pasted_content>\n";
        assert_eq!(taken(&[tagged], &["see a\nb"]), [true]);
        assert_eq!(taken(&["draft one"], &["one", ""]), [true, true]);
    }

    #[test]
    fn a_claude_message_is_settled_by_its_row() {
        let db = Db::open_in_memory().unwrap();
        let s = ClaudeSession::new("claude-settle");
        s.typed(&db, "apple");
        s.queue_op("enqueue");
        s.queue_op("dequeue");
        assert_eq!(texts(&settle_queued(&db, &s.sess)), ["apple"]);
        s.write(
            &serde_json::json!({"type": "user", "promptSource": "queued",
            "message": {"role": "user", "content": "apple"}}),
        );
        assert!(settle_queued(&db, &s.sess).is_empty());
        assert!(db.outbox_rows().is_empty());
    }

    #[test]
    fn a_message_taken_back_is_settled() {
        let db = Db::open_in_memory().unwrap();
        let s = ClaudeSession::new("claude-taken-back");
        s.typed(&db, "one");
        s.queue_op("enqueue");
        s.typed(&db, "two");
        s.queue_op("enqueue");
        s.queue_op("popAll");
        s.typed(&db, "three");
        s.queue_op("enqueue");
        assert_eq!(texts(&settle_queued(&db, &s.sess)), ["three"]);
    }

    #[test]
    fn a_queued_row_is_shown_only_when_no_screen_lists_it() {
        let mut row = OutRow::new("q".into(), "s", MOVED, "hi", QUEUED);
        let typed = |on_screen| {
            as_json(&Typed {
                mark: commands::mark_at(None),
                agent: "1 0".into(),
                on_screen,
            })
        };
        let mut before: serde_json::Value = serde_json::from_str(&typed(false)).unwrap();
        before.as_object_mut().unwrap().remove("on_screen");
        for (typed, shown) in [
            (typed(true), None),
            (typed(false), Some(QUEUED)),
            (before.to_string(), None),
            (String::new(), None),
        ] {
            row.typed = typed;
            assert_eq!(row.shown_state(|| true), shown, "{}", row.typed);
            assert_eq!(row.shown_state(|| false), Some(HELD), "{}", row.typed);
        }
    }

    fn texts(rows: &[OutRow]) -> Vec<&str> {
        rows.iter().map(|r| r.text.as_str()).collect()
    }

    #[test]
    fn settle_queued_reads_a_row_once() {
        let db = Db::open_in_memory().unwrap();
        let s = PiSession::new("settle-once");
        s.typed(&db, "yes", "1 0");
        s.typed(&db, "wait", "1 0");
        s.takes("yes");
        assert_eq!(texts(&settle_queued(&db, &s.0)), ["wait"]);
        s.typed(&db, "yes", "1 0");
        assert_eq!(texts(&settle_queued(&db, &s.0)), ["wait", "yes"]);
        s.takes("yes");
        assert_eq!(texts(&settle_queued(&db, &s.0)), ["wait"]);
        s.takes("wait");
        assert!(settle_queued(&db, &s.0).is_empty());
        assert!(db.outbox_rows().is_empty());
    }

    #[test]
    fn a_row_counts_only_for_messages_typed_before_it() {
        let db = Db::open_in_memory().unwrap();
        let s = PiSession::new("settle-order");
        s.typed(&db, "first", "1 0");
        s.takes("again");
        s.typed(&db, "again", "1 0");
        s.takes("first");
        assert_eq!(texts(&settle_queued(&db, &s.0)), ["again"]);
    }

    #[test]
    fn a_dead_agents_queue_is_moved_once() {
        let db = Db::open_in_memory().unwrap();
        let s = PiSession::new("dead-agent");
        s.typed(&db, "one", "1 0");
        s.typed(&db, "two", "1 0");
        assert_eq!(requeue(&db, &s.0), Queue::Moved);
        let rows = db.outbox_rows();
        assert_eq!(texts(&rows), ["one\n\ntwo"]);
        assert_eq!(
            (rows[0].kind.as_str(), rows[0].state.as_str()),
            (MOVED, HELD)
        );
        assert_eq!(requeue(&db, &s.0), Queue::Empty);
        assert_eq!(db.outbox_rows(), rows);
    }

    #[test]
    fn a_queue_goes_before_a_prompt_stored_in_the_same_second() {
        let db = Db::open_in_memory().unwrap();
        let s = PiSession::new("same-second");
        s.typed(&db, "one", "1 0");
        store_moved(&db, &s.0.id, &[], &[], Some("go on"), HELD, IfGone::Refuse).unwrap();
        assert_eq!(requeue(&db, &s.0), Queue::Moved);
        assert_eq!(texts(&db.outbox_moved(&s.0.id)), ["one", "go on"]);
    }

    #[test]
    fn a_switch_stores_a_message_that_was_settled_meanwhile() {
        let db = Db::open_in_memory().unwrap();
        let s = PiSession::new("settled-in-a-switch");
        s.typed(&db, "one", "1 0");
        s.typed(&db, "two", "1 0");
        let from = settle_queued(&db, &s.0);
        let queued: Vec<String> = texts(&from).iter().map(|t| t.to_string()).collect();
        s.takes("one");
        assert_eq!(texts(&settle_queued(&db, &s.0)), ["two"]);
        let store = |if_gone| {
            let prompt = Some("go on");
            store_moved(&db, &s.0.id, &queued, &from, prompt, SENDING, if_gone).unwrap()
        };
        assert_eq!(store(IfGone::Refuse), None);
        assert_eq!(texts(&db.outbox_rows()), ["two"]);
        let (_, text) = store(IfGone::Insert).unwrap();
        assert_eq!(text, "go on\n\none\n\ntwo");
        assert_eq!(texts(&db.outbox_rows()), [text]);
    }

    #[test]
    fn a_switch_settles_the_queue_alone() {
        let db = Db::open_in_memory().unwrap();
        let s = PiSession::new("queue-in-a-switch");
        s.typed(&db, "one", "1 0");
        s.typed(&db, "two", "1 0");
        s.takes("one");
        let lock = switch::try_lock(&s.0.id).unwrap().unwrap();
        let before = db.outbox_rows();
        assert_eq!(requeue(&db, &s.0), Queue::Switching);
        assert_eq!(db.outbox_rows(), before);
        drop(lock);
        assert_eq!(requeue(&db, &s.0), Queue::Moved);
        assert_eq!(texts(&db.outbox_rows()), ["two"]);
        // Free again for the next switch.
        assert!(switch::try_lock(&s.0.id).unwrap().is_some());
    }

    #[test]
    fn a_running_agents_queue_stays() {
        let db = Db::open_in_memory().unwrap();
        let s = PiSession::new("running-agent");
        s.typed(&db, "one", session::this_process());
        s.typed(&db, "two", session::this_process());
        s.takes("one");
        assert_eq!(requeue(&db, &s.0), Queue::Later);
        let rows = db.outbox_rows();
        assert_eq!(
            (texts(&rows), rows[0].state.as_str()),
            (vec!["two"], QUEUED)
        );
        s.takes("two");
        assert_eq!(requeue(&db, &s.0), Queue::Empty);
    }

    #[test]
    fn a_crash_while_sending_is_a_failed_send() {
        let sent = caught(|| panic!("boom"));
        assert!(matches!(sent, Err(SendError::Unconfirmed(_))));
        assert!(caught(|| Ok(())).is_ok());
    }

    #[test]
    fn tick_settles_old_rows() {
        let db = Db::open_in_memory().unwrap();
        let now = session::unix_now();
        let add = |id: &str, state: &str| {
            db.outbox_add(&OutRow::new(id.into(), "gone", NOTICE, "t", state))
                .unwrap()
        };
        assert!(add("sending", SENDING) && add("held", HELD));
        tick(&db, now + SENDING_SECS);
        assert_eq!(db.outbox_row("sending").unwrap().state, SENDING);
        tick(&db, now + SENDING_SECS + 1);
        let row = db.outbox_row("sending").unwrap();
        assert_eq!(row.state, FAILED);
        assert!(row.error.contains("interrupted"), "{}", row.error);
        assert_eq!(db.outbox_row("held").unwrap().state, HELD);
        tick(&db, now + KEEP_SECS + 1);
        assert!(db.outbox_rows().is_empty());
    }
}
