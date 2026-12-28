// web/chat.rs — One chat: what was said, what its agent asks, and the keys
// that answer it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use super::ask::Card;
use super::pane::{self, Pane, Writing};
use super::transcript::Transcript;
use super::{ask, state, tools, Req, Resp};
use crate::app::PaneState;
use crate::commands::{self, Keys};
use crate::db::Db;
use crate::history::{Block, Log, Mark, Role, Tool, COMPACTED};
use crate::kanban_view::{current_activity, format_answers};
use crate::message::Message;
use crate::paths;
use crate::sailbox::encode;
use crate::serve;
use crate::session::{self, Backend, Session, SessionState};
use crate::switch;
use crate::uploads;

/// Items sent when the page does not say how many.
pub const LIMIT: usize = 150;
/// One look at a chat serves everyone who asks within this time.
const FRESH: Duration = Duration::from_millis(400);
/// Chats whose transcripts are kept in memory.
const KEPT: usize = 16;
/// The agent's last texts, to tell whether the screen shows a new one.
const LAST_REPLIES: usize = 8;

// ---------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------

/// The session with this id. There can be hundreds, so where it was last
/// time is tried first.
fn find(id: &str) -> Option<Session> {
    static NAMES: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);
    let mut names = lock(&NAMES);
    let names = names.get_or_insert_with(HashMap::new);
    let read = |name: &str| -> Option<Session> {
        let file = paths::sessions_dir().join(name).join("state.json");
        serde_json::from_str(&std::fs::read_to_string(file).ok()?).ok()
    };
    if let Some(s) = names.get(id).and_then(|n| read(n)).filter(|s| s.id == id) {
        return Some(s);
    }
    let found = session::load_sessions_with(&HashMap::new())
        .into_iter()
        .find(|s| s.id == id);
    match &found {
        Some(s) => names.insert(id.to_string(), s.name.clone()),
        None => names.remove(id),
    };
    found
}

/// What one look at a session shows.
struct Look {
    /// None: the agent is not running.
    pane: Option<Pane>,
    state: PaneState,
    status: &'static str,
    /// The API error its last turn ended on, when the status is `failing`.
    error: Option<String>,
}

fn look(sess: &mut Session) -> Look {
    let Some(pane) = Pane::read(&sess.name) else {
        return Look {
            pane: None,
            state: PaneState::Idle,
            status: "stopped",
            error: None,
        };
    };
    sess.refresh_state(&HashMap::from([(sess.name.clone(), false)]));
    let state = pane.state();
    let mut error = None;
    let status = match state {
        _ if sess.state == SessionState::Initializing => "starting",
        PaneState::Working => "working",
        PaneState::Waiting => "waiting",
        PaneState::Idle => {
            error = switch::turn_error(sess, &session::claude_procs());
            if error.is_some() {
                "failing"
            } else {
                "ready"
            }
        }
    };
    Look {
        pane: Some(pane),
        state,
        status,
        error,
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------------------
// GET chats/<id>
// ---------------------------------------------------------------------------

pub fn get(req: &Req, id: &str) -> Resp {
    match body(id, limit(req)) {
        Some(b) => Resp::new(200, super::JSON, b.json()),
        None => no_chat(),
    }
}

/// `?limit=`: how many items.
pub fn limit(req: &Req) -> usize {
    let asked = req.query.get("limit").and_then(|l| l.parse().ok());
    asked.unwrap_or(LIMIT).max(1)
}

fn no_chat() -> Resp {
    Resp::err(404, "This session is gone.")
}

fn not_running() -> Resp {
    Resp::err(409, "The agent is not running.")
}

/// Why nothing went to the terminal of `sess`: its Sailbox may not wake.
fn not_sent(sess: &Session, why: &str) -> Resp {
    if !sess.remote {
        return not_running();
    }
    let mut rest = why.trim_end_matches('.').chars();
    let first = rest.next().map(|c| c.to_uppercase().to_string());
    let text = format!("{}{}.", first.unwrap_or_default(), rest.as_str());
    Resp::err(409, &text)
}

/// One item, written once and sent to everyone who follows the chat.
#[derive(Debug, PartialEq)]
pub struct Item {
    pub id: String,
    pub json: String,
}

/// The body of `GET chats/<id>`; events send it too.
#[derive(PartialEq)]
pub struct Body {
    /// Every field but `items` and `earlier`.
    head: String,
    earlier: usize,
    items: Arc<Vec<Item>>,
}

impl Body {
    pub fn json(&self) -> String {
        self.with(&format!("\"earlier\":{}", self.earlier), &self.items)
    }

    fn with(&self, fields: &str, items: &[Item]) -> String {
        let items: Vec<&str> = items.iter().map(|i| i.json.as_str()).collect();
        // `head` is an object with at least one field.
        let head = self.head.strip_suffix('}').unwrap_or(&self.head);
        format!("{head},{fields},\"items\":[{}]}}", items.join(","))
    }

    /// What changed since `old`: the items after the last one that stayed the
    /// same. None when nothing stayed the same.
    pub fn since(&self, old: &Body) -> Option<String> {
        let first = self.items.first()?;
        let from = old.items.iter().position(|i| i.id == first.id)?;
        let same = self
            .items
            .iter()
            .zip(&old.items[from..])
            .take_while(|(a, b)| a == b)
            .count();
        let after = &self.items.get(same.checked_sub(1)?)?.id;
        let total = self.earlier + self.items.len();
        let fields = format!("\"after\":{},\"total\":{total}", json!(after));
        Some(self.with(&fields, &self.items[same..]))
    }
}

/// What is kept of an open chat between two looks.
#[derive(Default)]
struct Kept {
    transcript: Transcript,
    /// Counts the changes of `transcript`.
    version: u64,
    thread: Option<(ThreadKey, Arc<Thread>)>,
    body: Option<(Instant, usize, Arc<Body>)>,
    live: Live,
}

/// The text being written, between two looks.
#[derive(Default)]
struct Live {
    /// What the screen last showed of it.
    writing: Option<Writing>,
    /// How it starts and how many replies the transcript had when it was
    /// first shown. Only a later one can be this text: words it shares with
    /// an older one must not hide it again.
    shown: Option<(String, usize)>,
}

impl Live {
    /// Whether `text` is not in the transcript yet. Once it is, it is
    /// forgotten: it must not come back when its reply is no longer among
    /// the last ones.
    fn is_new(&mut self, text: &str, thread: &Thread) -> bool {
        let start: String = pane::letters(text).chars().take(40).collect();
        let since = self.shown.as_ref().filter(|(shown, said)| {
            *said <= thread.said && (start.starts_with(shown) || shown.starts_with(&start))
        });
        let later = since.map(|(_, said)| thread.said - said);
        if later.is_some_and(|n| n > LAST_REPLIES)
            || thread
                .replies
                .iter()
                .take(later.unwrap_or(LAST_REPLIES))
                .any(|said| pane::is_said(text, said))
        {
            *self = Live::default();
            return false;
        }
        let said = since.map_or(thread.said, |(_, said)| *said);
        self.shown = Some((start, said));
        true
    }
}

/// What a `Thread` depends on: version, limit, whether the agent is stopped.
type ThreadKey = (u64, usize, bool);

/// The chat as it is now; None when there is no such session.
pub fn body(id: &str, limit: usize) -> Option<Arc<Body>> {
    let kept = kept(id);
    let mut kept = lock(&kept);
    if let Some((at, l, body)) = &kept.body {
        if at.elapsed() < FRESH && *l == limit {
            return Some(body.clone());
        }
    }
    let mut sess = find(id)?;
    let body = Arc::new(read(&mut sess, limit, &mut kept));
    kept.body = Some((Instant::now(), limit, body.clone()));
    Some(body)
}

fn kept(id: &str) -> Arc<Mutex<Kept>> {
    type Chats = HashMap<String, (u64, Arc<Mutex<Kept>>)>;
    static CHATS: Mutex<Option<Chats>> = Mutex::new(None);
    static USE: AtomicU64 = AtomicU64::new(0);
    let now = USE.fetch_add(1, Ordering::Relaxed);
    let mut chats = lock(&CHATS);
    let chats = chats.get_or_insert_with(HashMap::new);
    if !chats.contains_key(id) && chats.len() >= KEPT {
        let oldest = chats.iter().min_by_key(|(_, (used, _))| *used);
        if let Some(oldest) = oldest.map(|(id, _)| id.clone()) {
            chats.remove(&oldest);
        }
    }
    let chat = chats.entry(id.to_string()).or_default();
    chat.0 = now;
    chat.1.clone()
}

fn read(sess: &mut Session, limit: usize, kept: &mut Kept) -> Body {
    // Claude Code may have moved the session to a new id: read that one.
    if session::follow_claude_rotation(sess) {
        // On the session as saved now: it may have been switched meanwhile.
        session::update(sess, |s| {
            session::follow_claude_rotation(s);
        });
    }
    // The screen first: a reply that ends in between is then in the
    // transcript, and not in neither.
    let Look {
        pane,
        state,
        status,
        error,
    } = look(sess);
    if kept.transcript.follow(sess) {
        kept.version += 1;
    }
    let key = (kept.version, limit, status == "stopped");
    let thread = match &kept.thread {
        Some((k, t)) if *k == key => t.clone(),
        _ => {
            let logs: Vec<_> = kept
                .transcript
                .files
                .iter()
                .map(|f| (f.log(), f.held()))
                .collect();
            let t = Arc::new(thread(&logs, sess, limit, key.2));
            kept.thread = Some((key, t.clone()));
            t
        }
    };
    let working = status == "working";
    let mut queued = kept.transcript.queued();
    if let (Some(p), Backend::Pi | Backend::Codex) = (&pane, sess.backend) {
        queued.extend(p.queued());
    }
    let prompt = pane.as_ref().filter(|_| status == "waiting").map(|p| {
        let menu = p.asks();
        if menu.options.is_empty() {
            return menu.json(&Card::default(), &[]);
        }
        let asks = match sess.backend {
            Backend::Claude => ask::recent(&sess.id),
            _ => Vec::new(),
        };
        let (card, choices) = ask::card(&menu, p.cols, &asks);
        menu.json(&card, &choices)
    });
    let (mut chat, task) = in_state(&state::value(), sess, status);
    chat["error"] = json!(error);
    let head = json!({
        "chat": chat,
        "task": task,
        "live": pane.and_then(|p| live(&p, sess.backend, state, &thread, &mut kept.live)),
        "activity": thread.activity.as_ref().filter(|_| working),
        "prompt": prompt,
        "queued": queued,
        "outbox": Db::open_default().map_or_else(|_| vec![], |db| serve::outbox_json(&db, &sess.id, || commands::agent_alive(&sess.name))),
    });
    Body {
        head: head.to_string(),
        earlier: thread.earlier,
        items: thread.items.clone(),
    }
}

/// The text the agent is writing, when the transcript does not have it yet.
fn live(
    pane: &Pane,
    backend: Backend,
    state: PaneState,
    thread: &Thread,
    before: &mut Live,
) -> Option<String> {
    // Between turns only a reply still on its way to the transcript counts.
    if state == PaneState::Idle && thread.ends_with_reply {
        *before = Live::default();
        return None;
    }
    let reply = pane.reply(backend, state, &mut before.writing);
    if reply.is_none() {
        before.shown = None;
    }
    reply
        .filter(|r| before.is_new(r, thread))
        // pi's dark theme draws the user's message like its own text.
        .filter(|r| !thread.asked.iter().any(|said| pane::is_same(r, said)))
}

/// The chat's and its task's entries in `GET state`, with the status just
/// read. A session too new to be there gets what is known of it.
fn in_state(all: &Value, sess: &Session, status: &str) -> (Value, Value) {
    let entry = |list: &str, id: &Value| {
        let list = all.get(list).and_then(Value::as_array)?;
        list.iter().find(|e| e.get("id") == Some(id)).cloned()
    };
    let mut chat = entry("chats", &json!(sess.id)).unwrap_or_else(|| {
        json!({
            "id": sess.id,
            "name": sess.name,
            "title": sess.display_title(),
            "role": "session",
            "task_id": null,
            "project": null,
            "backend": sess.backend.as_str(),
            "model": sess.backend.as_str(),
            "model_label": sess.tag(),
            "switching": null,
            "switch_waits": false,
            "last_activity": sess.last_activity,
            "cwd": sess.worktree_path,
            "folder_note": sess.folder_note,
            "remote": null,
        })
    });
    chat["status"] = json!(status);
    let task = chat.get("task_id").and_then(|id| entry("tasks", id));
    (chat, task.unwrap_or(Value::Null))
}

// ---------------------------------------------------------------------------
// Items
// ---------------------------------------------------------------------------

/// The part of a chat that comes from its transcripts.
struct Thread {
    earlier: usize,
    items: Arc<Vec<Item>>,
    activity: Option<String>,
    /// The agent's last texts, newest first.
    replies: Vec<String>,
    /// How many texts it wrote in all.
    said: usize,
    /// The ids of all images in the user's messages.
    images: Vec<String>,
    /// The user's last message.
    asked: Option<String>,
    /// The agent's text is the last thing in it.
    ends_with_reply: bool,
}

/// An item before it is written.
enum Draft<'a> {
    User(String, Mark, &'a str),
    Reply(String, Mark, &'a str),
    Note(String, &'static str),
    Question(String, &'a str, &'a Value),
    /// Each call's id for the page, its own id, and the tool.
    Tools(Vec<(String, &'a str, &'a Tool)>),
}

/// An output and whether it is an error.
type Results<'a> = HashMap<&'a str, (&'a str, bool)>;

type Held = [(Mark, String)];

fn thread(logs: &[(&Log, &Held)], sess: &Session, limit: usize, stopped: bool) -> Thread {
    let (drafts, results, asked_at) = drafts(logs);
    let earlier = drafts.len().saturating_sub(limit);
    let shown = drafts[earlier..].iter().enumerate();
    let mut items: Vec<Item> = shown
        .map(|(i, d)| {
            // A call without an output runs only while nothing came after.
            let over = stopped || earlier + i < asked_at;
            item(d, &results, over, sess)
        })
        .collect();
    let mut images = Vec::new();
    let first = Message::decode(&sess.prompt).plain();
    if items.is_empty() && !first.trim().is_empty() {
        items.push(said_by_user("prompt", first.trim(), None, sess));
        images = uploads::ids(&first);
    }
    let asked = drafts.iter().rev().find_map(|d| match d {
        Draft::User(_, _, t) => Some(t.to_string()),
        _ => None,
    });
    images.extend(drafts.iter().flat_map(|d| match d {
        Draft::User(_, _, t) => uploads::ids(t),
        _ => Vec::new(),
    }));
    let replies = drafts.iter().rev().filter_map(|d| match d {
        Draft::Reply(_, _, t) => Some(t.to_string()),
        _ => None,
    });
    Thread {
        earlier,
        items: Arc::new(items),
        activity: logs.last().and_then(|(l, _)| current_activity(&l.msgs)),
        replies: replies.take(LAST_REPLIES).collect(),
        said: drafts
            .iter()
            .filter(|d| matches!(d, Draft::Reply(..)))
            .count(),
        asked,
        images,
        ends_with_reply: matches!(drafts.last(), Some(Draft::Reply(..))),
    }
}

/// The conversation as items, the outputs by call id, and the index of the
/// user's last message.
fn drafts<'a>(logs: &[(&'a Log, &'a Held)]) -> (Vec<Draft<'a>>, Results<'a>, usize) {
    let mut out: Vec<Draft> = Vec::new();
    let mut results = Results::new();
    let mut asked_at = 0;
    for (n, (log, held)) in logs.iter().enumerate() {
        // Where a block's line starts in its file names it for good; `k`
        // counts the blocks of one line.
        let (mut line, mut k) = (u64::MAX, 0);
        let mut name = |m: &Mark| {
            k = if m.line == line { k + 1 } else { 0 };
            line = m.line;
            format!("{n}-{line}-{k}")
        };
        let blocks = log.msgs.iter().zip(&log.marks);
        let blocks = blocks.flat_map(|(m, marks)| m.blocks.iter().zip(marks).map(|b| (m.role, b)));
        for (role, (block, mark)) in blocks {
            let id = name(mark);
            match block {
                Block::Text(t) if t.trim().is_empty() => {}
                Block::Text(t) if role == Role::Assistant => {
                    out.push(Draft::Reply(id, *mark, t.trim()))
                }
                Block::Text(t) => {
                    asked_at = out.len();
                    out.push(match note(t.trim()) {
                        Some(note) => Draft::Note(id, note),
                        None => Draft::User(id, *mark, t.trim()),
                    });
                }
                Block::Call { id: call, tool } => match (question(tool), out.last_mut()) {
                    (Some(q), _) => out.push(Draft::Question(id, call, q)),
                    (None, Some(Draft::Tools(calls))) => calls.push((id, call, tool)),
                    (None, _) => out.push(Draft::Tools(vec![(id, call, tool)])),
                },
                Block::Result {
                    id,
                    output,
                    is_error,
                } => {
                    results.insert(id, (output, *is_error));
                }
            }
        }
        for (mark, t) in held.iter() {
            out.push(Draft::User(name(mark), *mark, t));
        }
    }
    (out, results, asked_at)
}

/// What stands for something that is not a message of Rohan's.
fn note(text: &str) -> Option<&'static str> {
    if text == COMPACTED {
        return Some("Conversation compacted. The agent continues from a summary.");
    }
    text.starts_with("[Request interrupted by user")
        .then_some("Interrupted")
}

/// The arguments of a call that asks Rohan something.
fn question(tool: &Tool) -> Option<&Value> {
    match tool {
        Tool::Other { name, args }
            if matches!(name.as_str(), "AskUserQuestion" | "request_user_input")
                && args.get("questions").is_some_and(Value::is_array) =>
        {
            Some(args)
        }
        _ => None,
    }
}

fn item(draft: &Draft, results: &Results, over: bool, sess: &Session) -> Item {
    match draft {
        Draft::User(id, m, t) => said_by_user(id, t, m.at, sess),
        Draft::Reply(id, m, t) => written(id, json!({"type": "assistant", "text": t, "at": m.at})),
        Draft::Note(id, t) => written(id, json!({"type": "note", "text": t})),
        Draft::Question(id, call, args) => {
            let answer = results.get(call).map(|(out, _)| answer(out));
            let answer = answer.or(over.then(|| "No answer".to_string()));
            written(
                id,
                json!({"type": "question", "questions": questions(args), "answer": answer}),
            )
        }
        Draft::Tools(calls) => {
            let calls: Vec<Value> = calls
                .iter()
                .map(|(id, call, tool)| {
                    let shown = tools::show(tool, &sess.worktree_path);
                    let result = results.get(call);
                    let output = result.map(|(out, _)| plain_output(out));
                    json!({
                        "id": id,
                        "tool": shown.kind,
                        "title": shown.title,
                        "input": shown.input,
                        "output": output.or(over.then(|| "(no output)".to_string())),
                        "is_error": result.is_some_and(|(_, e)| *e),
                    })
                })
                .collect();
            // Named after its first call, so it keeps its place as it grows.
            let id = calls[0]["id"].as_str().unwrap_or_default();
            written(&format!("t{id}"), json!({"type": "tools", "calls": calls}))
        }
    }
}

/// With the addresses of the images it carries (`image`).
fn said_by_user(id: &str, text: &str, at: Option<u64>, sess: &Session) -> Item {
    let mut fields = json!({"type": "user", "text": text, "at": at});
    let images: Vec<String> = uploads::ids(text)
        .iter()
        .map(|i| format!("/api/v2/chats/{}/images/{i}", encode(&sess.id)))
        .collect();
    if !images.is_empty() {
        fields["images"] = json!(images);
    }
    written(id, fields)
}

fn written(id: &str, fields: Value) -> Item {
    let mut all = Map::new();
    all.insert("id".into(), json!(id));
    if let Value::Object(fields) = fields {
        all.extend(fields);
    }
    Item {
        id: id.to_string(),
        json: Value::Object(all).to_string(),
    }
}

/// An output without colours and Claude Code's tags around an error.
fn plain_output(out: &str) -> String {
    let out = session::strip_ansi(out);
    let inner = out
        .trim()
        .strip_prefix("<tool_use_error>")
        .and_then(|t| t.strip_suffix("</tool_use_error>"));
    match inner {
        Some(t) => t.trim().to_string(),
        None => out.trim_end().to_string(),
    }
}

fn questions(args: &Value) -> Vec<Value> {
    let list = |v: &Value, k: &str| v.get(k).and_then(Value::as_array).cloned();
    let text = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    list(args, "questions")
        .unwrap_or_default()
        .iter()
        .map(|q| {
            let options: Vec<Value> = list(q, "options")
                .unwrap_or_default()
                .iter()
                .map(|o| json!({"label": text(o, "label"), "description": text(o, "description")}))
                .collect();
            json!({"question": text(q, "question"), "options": options})
        })
        .collect()
}

/// What Rohan answered, from a question's output.
fn answer(output: &str) -> String {
    // Codex: {"answers": {"<id>": {"answers": ["…"]}}}
    let codex = serde_json::from_str::<Value>(output).ok().and_then(|v| {
        let all = v.get("answers")?.as_object()?.clone();
        let given = all.values().filter_map(|a| a.get("answers")?.as_array());
        let given: Vec<&str> = given.flatten().filter_map(Value::as_str).collect();
        Some(given.join("\n"))
    });
    match codex {
        Some(a) => a,
        None if output.contains("doesn't want to proceed") => "Dismissed".to_string(),
        None => format_answers(output),
    }
}

// ---------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------

/// The most keys and the longest text of one request.
const MAX_KEYS: usize = 60;
const MAX_TEXT: usize = 20_000;

/// `POST chats/<id>/keys {keys: [...]}` or `{text}`, with `enter: true` to press
/// Enter after it. With `prompt`, the id of
/// the menu they answer, nothing is sent once the agent shows another one.
pub fn keys(req: &Req, id: &str) -> Resp {
    let body = match req.json() {
        Ok(b) => b,
        Err(e) => return e,
    };
    let keys = match asked_keys(&body) {
        Ok(k) => k,
        Err(e) => return Resp::err(400, &e),
    };
    let Some(sess) = find(id) else {
        return no_chat();
    };
    if Pane::read(&sess.name).is_none() {
        return not_running();
    }
    let prompt = body.get("prompt").and_then(Value::as_str);
    let still = || match prompt {
        None => true,
        Some(id) => Pane::read(&sess.name)
            .filter(|p| p.state() == PaneState::Waiting)
            .is_some_and(|p| p.asks().id() == id),
    };
    let sent = match &keys {
        Asked::Named(names) => {
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            commands::send_keys(&sess.name, Keys::Named(&names), still)
        }
        Asked::Text(text) => commands::send_keys(&sess.name, Keys::Text(text), still),
        Asked::Answer(text) => commands::send_keys(&sess.name, Keys::Answer(text), still),
    };
    match sent {
        Ok(true) => Resp::json(&json!({ "ok": true })),
        Ok(false) => Resp::err(409, "The agent no longer asks this. Nothing was sent."),
        Err(e) => not_sent(&sess, &e),
    }
}

#[derive(Debug, PartialEq)]
enum Asked {
    Named(Vec<String>),
    Text(String),
    Answer(String),
}

fn asked_keys(body: &Value) -> Result<Asked, String> {
    let enter = match body.get("enter") {
        None => false,
        Some(_) if body.get("keys").is_some() => return Err("enter goes with text only".into()),
        Some(e) => e.as_bool().ok_or("enter must be true or false")?,
    };
    match (body.get("keys"), body.get("text")) {
        (Some(keys), None) => {
            let list = keys.as_array().ok_or("keys must be a list")?;
            let mut names = Vec::new();
            for k in list {
                // A menu's option can need several: "Down Down Enter".
                let k = k.as_str().ok_or("a key must be a text")?;
                names.extend(k.split(' ').map(str::to_string));
            }
            if names.is_empty() || names.len() > MAX_KEYS {
                return Err(format!("send 1 to {MAX_KEYS} keys"));
            }
            match names.iter().find(|k| !is_key(k)) {
                Some(k) => Err(format!("not a key that can be sent: {k:?}")),
                None => Ok(Asked::Named(names)),
            }
        }
        (None, Some(text)) => {
            // Only text: an escape sequence in it would be a key.
            let text = Message::typed(text.as_str().ok_or("text must be a text")?).plain();
            if text.is_empty() || text.chars().count() > MAX_TEXT {
                return Err(format!("send 1 to {MAX_TEXT} characters"));
            }
            Ok(match enter {
                true => Asked::Answer(text),
                false => Asked::Text(text),
            })
        }
        _ => Err("send either keys or text".to_string()),
    }
}

/// tmux takes any other argument as text to type, or as a command's end.
fn is_key(k: &str) -> bool {
    const NAMED: [&str; 8] = [
        "Enter", "Escape", "Up", "Down", "Left", "Right", "Tab", "Space",
    ];
    NAMED.contains(&k) || (k.len() == 1 && k.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// `GET chats/<id>/images/<image>`: an image one of the chat's messages
/// carries. All chats' images are in one folder, so the message is what makes
/// it this chat's.
pub fn image(id: &str, image: &str) -> Resp {
    let gone = || Resp::err(404, "This image is gone.");
    // Reads the chat, if nobody did just now.
    if body(id, LIMIT).is_none() {
        return no_chat();
    }
    let kept = kept(id);
    let is_carried = lock(&kept)
        .thread
        .as_ref()
        .is_some_and(|(_, t)| t.images.iter().any(|i| i == image));
    if !is_carried {
        return gone();
    }
    // The name is made for one image and never used again.
    match uploads::read(&paths::uploads_dir(), image) {
        Some(jpeg) => Resp::new(200, "image/jpeg", jpeg)
            .with("Cache-Control", "private, max-age=604800, immutable")
            .with("Content-Security-Policy", "default-src 'none'"),
        None => gone(),
    }
}

/// `POST chats/<id>/interrupt`: Esc, which stops the turn. pi and Codex then
/// put the messages queued for them back into their input box, where nobody
/// sees them and the next message would be added to them: those go in now, as
/// Claude Code does by itself.
pub fn interrupt(id: &str) -> Resp {
    let Some(sess) = find(id) else {
        return no_chat();
    };
    let has_queue = sess.backend != Backend::Claude
        && Pane::read(&sess.name).is_some_and(|p| !p.queued().is_empty());
    let _stay = commands::delivery_lock(&sess.name);
    let stopped = if has_queue {
        commands::interrupt_and_send_queued(&sess.name, sess.backend)
    } else {
        commands::interrupt(&sess.name)
    };
    match stopped {
        Ok(()) => Resp::json(&json!({ "ok": true })),
        Err(e) => not_sent(&sess, &e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::{ClaudeLog, Reader};

    fn row(role: &str, content: Value) -> Value {
        json!({"type": role, "timestamp": "2026-01-02T03:04:05Z",
            "message": {"role": role, "content": content}})
    }
    fn says(role: &str, text: &str) -> Value {
        row(role, json!([{"type": "text", "text": text}]))
    }
    fn call(id: &str, name: &str, input: Value) -> Value {
        row(
            "assistant",
            json!([{"type": "tool_use", "id": id, "name": name, "input": input}]),
        )
    }
    fn result(id: &str, out: &str) -> Value {
        row(
            "user",
            json!([{"type": "tool_result", "tool_use_id": id, "content": out}]),
        )
    }

    fn read_rows(rows: &[Value], limit: usize, stopped: bool) -> Thread {
        let mut log = ClaudeLog::new(Reader::Human, None);
        for (i, r) in rows.iter().enumerate() {
            log.line(r, i as u64 * 100);
        }
        let sess = Session::new("s".into(), "first".into(), "/w".into(), Backend::Claude);
        thread(&[(&log.log, &log.held)], &sess, limit, stopped)
    }

    fn values(t: &Thread) -> Vec<Value> {
        t.items
            .iter()
            .map(|i| serde_json::from_str(&i.json).unwrap())
            .collect()
    }

    #[test]
    fn a_turn_as_items() {
        let rows = [
            says("user", "do it"),
            says("assistant", "I'll look."),
            call("a", "Bash", json!({"command": "ls"})),
            result("a", "\u{1b}[31mx.rs\u{1b}[0m\n"),
            call("b", "Read", json!({"file_path": "/w/x.rs"})),
        ];
        let t = read_rows(&rows, 150, false);
        let v = values(&t);
        let kinds: Vec<&str> = v.iter().map(|i| i["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["user", "assistant", "tools"]);
        assert_eq!(v[0]["at"], 1767323045);
        let calls = &v[2]["calls"];
        assert_eq!(calls[0]["title"], "ls");
        assert_eq!(calls[0]["output"], "x.rs");
        assert_eq!(calls[1]["title"], "x.rs");
        assert_eq!(calls[1]["output"], Value::Null);
        assert!(!t.ends_with_reply);
        assert_eq!(t.replies, ["I'll look."]);
        assert!(t.asked.is_some());
        // The agent stopped: that call does not run any more.
        assert_eq!(
            values(&read_rows(&rows, 150, true))[2]["calls"][1]["output"],
            "(no output)"
        );
    }

    #[test]
    fn ids_stay_while_the_chat_grows() {
        let mut rows = vec![
            says("user", "do it"),
            call("a", "Bash", json!({"command": "ls"})),
            json!({"type": "attachment", "attachment": {"type": "queued_command", "prompt": "also this"}}),
        ];
        let ids = |t: &Thread| t.items.iter().map(|i| i.id.clone()).collect::<Vec<_>>();
        let before = ids(&read_rows(&rows, 150, false));
        assert_eq!(before.len(), 3);
        rows.push(result("a", "ok"));
        assert_eq!(ids(&read_rows(&rows, 150, false)), before);
        rows.push(call("b", "Bash", json!({"command": "ls"})));
        rows.push(says("assistant", "done"));
        let after = ids(&read_rows(&rows, 150, false));
        assert_eq!(after[..3], before);
        let unique: std::collections::HashSet<_> = after.iter().collect();
        assert_eq!(unique.len(), after.len());
        let last = read_rows(&rows, 2, false);
        assert_eq!(last.earlier, after.len() - 2);
        assert_eq!(ids(&last), after[after.len() - 2..]);
    }

    #[test]
    fn questions_notes_and_the_first_prompt() {
        let q = json!({"questions": [{"question": "Which?", "options": [
            {"label": "Red", "description": "warm"}, {"label": "Blue"}]}]});
        let mut rows = vec![says("user", "go"), call("q", "AskUserQuestion", q)];
        let v = values(&read_rows(&rows, 150, false));
        assert_eq!(v[1]["type"], "question");
        assert_eq!(v[1]["answer"], Value::Null);
        assert_eq!(v[1]["questions"][0]["options"][0]["description"], "warm");
        rows.push(result(
            "q",
            "User has answered your questions: \"Which?\"=\"Red\".",
        ));
        rows.push(json!({"type": "user", "isCompactSummary": true, "message": {"content": "sum"}}));
        rows.push(says("user", "[Request interrupted by user for tool use]"));
        let v = values(&read_rows(&rows, 150, false));
        assert_eq!(v[1]["answer"], "Red");
        assert_eq!(v[2]["type"], "note");
        assert_eq!(v[3]["text"], "Interrupted");
        let v = values(&read_rows(&[], 150, false));
        assert_eq!(
            (&v[0]["id"], &v[0]["text"]),
            (&json!("prompt"), &json!("first"))
        );
        assert_eq!(answer(r#"{"answers":{"x":{"answers":["A","B"]}}}"#), "A\nB");
    }

    #[test]
    fn a_delta_holds_what_changed() {
        let body = |items: &[(&str, &str)], earlier| Body {
            head: r#"{"live":null,"outbox":[]}"#.into(),
            earlier,
            items: Arc::new(
                items
                    .iter()
                    .map(|(id, t)| written(id, json!({"text": t})))
                    .collect(),
            ),
        };
        let old = body(&[("a", "1"), ("b", "2"), ("c", "3")], 0);
        let whole: Value = serde_json::from_str(&old.json()).unwrap();
        assert_eq!(whole["items"][2]["text"], "3");
        assert_eq!(whole["earlier"], 0);
        // The window moved on by one, and "c" grew.
        let new = body(&[("b", "2"), ("c", "33"), ("d", "4")], 1);
        let d: Value = serde_json::from_str(&new.since(&old).unwrap()).unwrap();
        assert_eq!((&d["after"], &d["total"]), (&json!("b"), &json!(4)));
        assert_eq!(d["items"].as_array().unwrap().len(), 2);
        assert_eq!(d["outbox"], json!([]));
        // Only the rest changed.
        let d: Value = serde_json::from_str(&old.since(&old).unwrap()).unwrap();
        assert_eq!((&d["after"], &d["items"]), (&json!("c"), &json!([])));
        assert!(body(&[("x", "1")], 0).since(&old).is_none());
        assert!(body(&[("a", "changed")], 0).since(&old).is_none());
    }

    /// The words of an older reply in a text being written do not hide it
    /// again once it is shown; the transcript having it does.
    #[test]
    fn a_text_being_written_stays() {
        let old = "All three of the read-only checks came back and match the plan.";
        let new = "The three read-only checks came back, and I merge the first pull request now.";
        let rows = [says("user", "go"), says("assistant", old)];
        let t = read_rows(&rows, 50, false);
        let mut live = Live::default();
        let words: Vec<&str> = new.split(' ').collect();
        let seen: Vec<bool> = (1..=words.len())
            .map(|n| live.is_new(&words[..n].join(" "), &t))
            .collect();
        assert!(seen.iter().all(|s| *s), "{seen:?}");
        assert!(pane::is_said(&words[..6].join(" "), old));
        let rows = [&rows[..], &[says("assistant", new)]].concat();
        let t = read_rows(&rows, 50, false);
        assert!(!live.is_new(new, &t));
        // Nobody looked while many replies came: it is not shown again.
        for later in [1, 7, 8, 12] {
            let screen = |s: &str| {
                let rule = "─".repeat(60);
                Pane::sized(&format!("{s}\n\n{rule}\n❯ \n{rule}\n"), 80, 24)
            };
            let look = |s: &str, t: &Thread, live_before: &mut Live| {
                super::live(
                    &screen(s),
                    Backend::Claude,
                    PaneState::Working,
                    t,
                    live_before,
                )
            };
            let mut seen = Live::default();
            let t = read_rows(&rows[..2], 50, false);
            assert_eq!(
                look(&format!("● {new}"), &t, &mut seen).as_deref(),
                Some(new)
            );
            let mut all = rows.clone();
            all.extend((0..later).map(|n| says("assistant", &format!("Step number {n} is done."))));
            let t = read_rows(&all, 50, false);
            for _ in 0..2 {
                let now = look("  Other text of a long reply that goes on.", &t, &mut seen);
                assert_eq!(now, None, "{later}");
            }
        }
        // A page that opens now has not seen it yet.
        assert!(!Live::default().is_new(new, &t));
    }

    #[test]
    fn a_page_learns_why_a_sailbox_got_nothing() {
        let mut sess = Session::new("s".into(), "p".into(), "/w".into(), Backend::Claude);
        let said = |sess: &Session, why: &str| {
            let r = not_sent(sess, why);
            (r.status, String::from_utf8(r.body).unwrap())
        };
        let why = "not sent: the Sailbox did not wake: out of credits.";
        assert!(said(&sess, why).1.contains("The agent is not running."));
        sess.remote = true;
        let (status, text) = said(&sess, why);
        assert_eq!(status, 409);
        assert!(
            text.contains("\"Not sent: the Sailbox did not wake: out of credits.\""),
            "{text}"
        );
    }

    #[test]
    fn only_known_keys_are_sent() {
        let named = |k: &[&str]| Ok(Asked::Named(k.iter().map(|k| k.to_string()).collect()));
        let ask = |v: Value| asked_keys(&v);
        assert_eq!(
            ask(json!({"keys": ["1", "Enter", "Tab"]})),
            named(&["1", "Enter", "Tab"])
        );
        assert_eq!(
            ask(json!({"keys": ["Down Down Enter"]})),
            named(&["Down", "Down", "Enter"])
        );
        for bad in [
            ";",
            "kill-server",
            "-t",
            "-l",
            "",
            "C-c",
            "C-z",
            "C-cc",
            "C-",
            "BTab",
            "BSpace",
            "PageUp",
            "enter",
            "Enter;",
            "M-x",
            "\u{1b}",
            "é",
            "Enter\nx",
            "12",
            "  ",
        ] {
            assert!(ask(json!({"keys": [bad]})).is_err(), "{bad:?}");
        }
        for bad in [
            json!({}),
            json!({"keys": []}),
            json!({"keys": "Enter"}),
            json!({"keys": [1]}),
            json!({"keys": vec!["Up"; 61]}),
            json!({"text": ""}),
            json!({"text": "\u{1b}"}),
            json!({"text": "a", "keys": ["Up"]}),
            json!({"keys": ["Up"], "enter": true}),
            json!({"text": "a", "enter": "yes"}),
            json!({"enter": true}),
        ] {
            assert!(ask(bad.clone()).is_err(), "{bad}");
        }
        assert_eq!(
            ask(json!({"text": "a", "enter": true})),
            Ok(Asked::Answer("a".into()))
        );
        assert_eq!(
            ask(json!({"text": "a", "enter": false})),
            Ok(Asked::Text("a".into()))
        );
        // The escape character goes, so nothing in a text is a key.
        assert_eq!(
            ask(json!({"text": "-a\u{1b}[A;\nb"})),
            Ok(Asked::Text("-a[A;\nb".into()))
        );
    }
}
