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
// A row in `sending` names the process that sends it; when that process is
// gone, `settle_dead` fails the row.
//
// Both chats (phone and TUI) show the rows of their session.

use std::io::ErrorKind;
use std::sync::atomic::AtomicU8;
use std::time::{Duration, Instant};

use crate::app::{try_pane_state, PaneState};
use crate::commands::{self, SendError};
use crate::db::Db;
use crate::delivery_log;
use crate::history;
use crate::message::Message;
use crate::session::{self, Session};
use crate::spawn;

/// Seconds before a held notice is tried again.
const RETRY_SECS: u64 = 60;
/// A row nobody acted on is dropped, and a delivered id forgotten, after this
/// long.
const KEEP_SECS: u64 = 7 * 24 * 3600;
/// A row still `sending` after this long lost its sender.
const SENDING_SECS: u64 = 10 * 60;
/// How long another message waits for the ones a switch moved.
const MOVED_WAIT: Duration = Duration::from_secs(3 * 60);

pub const SENDING: &str = "sending";
pub const FAILED: &str = "failed";
pub const HELD: &str = "held";
pub const REPLY: &str = "reply";
pub const NOTICE: &str = "notice";
/// Messages that waited in Claude Code's queue at a switch, for the next
/// agent. Not a `REPLY`: the queue can hold notices, which are not Rohan's
/// words.
pub const MOVED: &str = "moved";
/// A command from that queue: always `FAILED`, never sent.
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
    /// `SENDING`, `FAILED` or `HELD`.
    pub state: String,
    pub error: String,
    pub created_at: u64,
    pub tried_at: u64,
    pub tries: u64,
    /// The process that sends it (`session::this_process`), or empty.
    pub owner: String,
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
            tried_at: if state == SENDING { now } else { 0 },
            tries: 0,
            owner: session::this_process().into(),
        }
    }

    pub fn message(&self) -> Message {
        if self.kind == NOTICE {
            Message::pasted(&self.text)
        } else {
            Message::decode(&self.text)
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

/// Store what a switch took from Claude Code's queue, `queued`: the texts as
/// one `MOVED` message, each command as a `COMMAND`. `cut_off` goes first: the
/// prompt for an agent whose turn on an earlier moved message the switch cut
/// off. The new message's id and its plain text; None when nothing is to be
/// sent. On an error nothing stays stored.
pub fn store_moved(
    db: &Db,
    session_id: &str,
    queued: &[String],
    cut_off: Option<&str>,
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
    let moved = (!text.is_empty()).then(|| row(MOVED, &text, SENDING));
    rows.extend(moved.clone());
    for (i, r) in rows.iter().enumerate() {
        if let Err(e) = db.outbox_add(r) {
            for stored in &rows[..i] {
                let _ = db.outbox_remove(&stored.id);
            }
            return Err(e);
        }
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

/// Before any other message is typed into `sess`: send the ones a switch moved
/// to it, each at most once, and wait for one that is being sent.
pub fn moved_first(sess: &mut Session) {
    let Ok(db) = Db::open_default() else {
        return;
    };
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
        settle_dead(&db);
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
    std::thread::spawn(move || {
        if let Told::Failed(e) = notify_stored(&sess, &text) {
            crate::watch::log(&format!("notice to {}: {e}", sess.name));
        }
    });
}

/// Fail every row whose sender no longer runs. Rows of no known sender are
/// left to `tick`.
pub fn settle_dead(db: &Db) {
    for row in db.outbox_rows().iter().filter(|r| r.state == SENDING) {
        let Some((pid, start)) = row.owner.split_once(' ') else {
            continue;
        };
        if pid.parse().is_ok_and(|pid| session::pid_alive(pid, start)) {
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

/// Called by the watcher every 5 s: send held notices to the sessions that
/// can take them now, and settle rows nobody works on any more.
pub fn tick(db: &Db, now: u64) {
    settle_dead(db);
    let _ = db.outbox_forget(now.saturating_sub(KEEP_SECS));
    let mut held: Vec<(String, Vec<OutRow>)> = Vec::new();
    for row in db.outbox_rows() {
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
        std::thread::spawn(move || match rows.is_empty() {
            true => moved_first(&mut sess),
            false => send_held(sess, rows),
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
    use crate::session::Backend;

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
        settle_dead(&db);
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
        let stored = store_moved(&db, "s", &queued, cut_off).unwrap();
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
        store_moved(&db, &s.id, &["a".to_string()], None).unwrap();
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
