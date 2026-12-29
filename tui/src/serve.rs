// serve.rs — Lightweight local HTTP server (`orchestra serve`) for the
// mobile-first PWA (designed to sit behind `tailscale serve`).
//
// Zero extra dependencies: std::net::TcpListener + serde_json + the same
// SQLite DB, session store, SubQ Snap classifier (Haiku fallback), Haiku titler, and tmux
// helpers used by the TUI.

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};

use crate::app::{pane_prompt, pane_state, PaneState};
use crate::classify::{self, IngestKind};
use crate::commands;
use crate::db::Db;
use crate::docs;
use crate::handover::{self, Service, Work};
use crate::kanban_view::{self, PreviewKind};
use crate::lead;
use crate::message::Message;
use crate::outbox::{self, OutRow};
use crate::phases::Phases;
use crate::render::ago;
use crate::session::{self, ClaudeProc, Session, SessionState};
use crate::switch;
use crate::task::{self, Caller, Role};
use crate::uploads;
use crate::web::{self, Req, Resp};

const PWA_HTML: &str = include_str!("pwa.html");

/// The largest JSON body taken.
const MAX_BODY: usize = 2 * 1024 * 1024;
/// The request line and all headers.
pub(crate) const MAX_HEAD: u64 = 64 * 1024;
/// For answers that do not set their own. No other site may frame a page:
/// through Tailscale it would be signed in, and take the user's clicks.
const DEFAULT_HEADERS: [(&str, &str); 4] = [
    ("Cache-Control", "no-store"),
    ("X-Frame-Options", "DENY"),
    ("X-Content-Type-Options", "nosniff"),
    ("Referrer-Policy", "no-referrer"),
];
/// More than this of a refused body is not read.
pub(crate) const MAX_DRAIN: u64 = 16 * 1024 * 1024;
const UPLOAD_PATH: &str = "/api/uploads";
/// The page sends this header with an upload. A browser asks a server first
/// before it lets another website send it, and orchestra never says yes.
const PAGE_HEADER: &str = "x-orchestra-page";

const MANIFEST_JSON: &str = r##"{
  "name": "Orchestra",
  "short_name": "Orchestra",
  "start_url": "./",
  "display": "standalone",
  "background_color": "#141413",
  "theme_color": "#d77757",
  "icons": [
    { "src": "icon.svg", "sizes": "any", "type": "image/svg+xml" }
  ]
}"##;

const ICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 128 128">
  <rect width="128" height="128" rx="28" fill="#141413"/>
  <circle cx="64" cy="64" r="36" fill="none" stroke="#d77757" stroke-width="10"/>
  <circle cx="64" cy="64" r="12" fill="#d77757"/>
</svg>"##;

pub fn run(bind: &str) -> anyhow::Result<()> {
    let mut service = Service::start("serve")?;
    // Before any thread: they come from the build before (handover.rs).
    let mut passed = handover::listeners().into_iter();
    let db = Db::open_default().map_err(anyhow::Error::msg)?;
    let listener = match passed.next() {
        Some(listener) => listener,
        None => bind_within(bind, PORT_WAIT)?,
    };
    println!("orchestra serve listening on http://{bind}");
    println!("Tip (Tailscale HTTPS for iPhone PWA): tailscale serve --bg http://{bind}");
    web::auth::listening(listener.local_addr()?.port());
    web::gate::start(passed.collect());
    web::actions::refresh_models();
    crate::watch::ensure();
    std::thread::spawn(|| loop {
        std::thread::sleep(std::time::Duration::from_secs(60));
        crate::watch::ensure();
    });
    // Rows of no session: the page got no answer and still has the text.
    if let Err(e) = db.outbox_remove_session("") {
        eprintln!("outbox: {e}");
    }
    outbox::settle_dead(&db, true);
    uploads::forget_old(&crate::paths::uploads_dir(), SystemTime::now());
    serve_until_replaced(&listener, &mut service)
}

/// How long to wait for the port: the server before may still be ending.
const PORT_WAIT: Duration = Duration::from_secs(10);

fn bind_within(bind: &str, wait: Duration) -> std::io::Result<TcpListener> {
    let end = Instant::now() + wait;
    let mut told = false;
    loop {
        match TcpListener::bind(bind) {
            Err(e) if e.kind() == ErrorKind::AddrInUse && Instant::now() < end => {
                if !told {
                    println!(
                        "{bind} is in use; waiting up to {} s for it",
                        wait.as_secs()
                    );
                    told = true;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            bound => return bound,
        }
    }
}

/// Once a new build waits this long for a quiet moment, make one.
const PATIENCE: Duration = Duration::from_secs(5);
/// How long new connections then wait at most, before some are taken again.
/// Longer than a connection counts that sends nothing (handover.rs).
const PAUSE: Duration = Duration::from_secs(2);

/// Answer requests, and become the new build when there is one. Connections
/// that come during the switch wait in the listener, which stays open.
fn serve_until_replaced(listener: &TcpListener, service: &mut Service) -> anyhow::Result<()> {
    listener.set_nonblocking(true)?;
    loop {
        let ready = service.poll();
        if ready && !handover::busy(service.ready_since()) {
            println!("new build; switching to it");
            let mut fds = vec![handover::fd_of(listener)];
            fds.extend(web::gate::fds());
            service.exec(&fds);
        }
        let since = service.ready_since();
        let waited = since.map_or(Duration::ZERO, |at| at.elapsed());
        // From PATIENCE on: closed for PAUSE, open for as long, and so on.
        let paused = waited >= PATIENCE
            && ((waited - PATIENCE).as_millis() / PAUSE.as_millis()).is_multiple_of(2)
            && handover::only_connections(since);
        if paused {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let work = handover::connection();
                std::thread::spawn(move || {
                    // Inherited from the listener on macOS.
                    let _ = stream.set_nonblocking(false);
                    let _ = handle_conn(stream, work);
                });
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                wait_readable(listener, if ready { 20 } else { 1000 })
            }
            // Out of file descriptors, or the client is gone already.
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// Until a connection comes, for at most `ms`.
fn wait_readable(listener: &TcpListener, ms: i32) {
    let mut fd = libc::pollfd {
        fd: handover::fd_of(listener),
        events: libc::POLLIN,
        revents: 0,
    };
    unsafe { libc::poll(&mut fd, 1, ms) };
}

/// `work` holds a switch to a new build up until the answer is written.
fn handle_conn(mut stream: TcpStream, work: Work) -> std::io::Result<()> {
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .ok();
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = Vec::new();
    reader
        .by_ref()
        .take(MAX_HEAD)
        .read_until(b'\n', &mut line)?;
    work.asked(handover::WORK_TIME);
    let head = line.chain(&mut reader);
    let mut req = match read_head(head, stream.peer_addr()?.ip())? {
        Head::Req(req) => req,
        Head::Nothing => return Ok(()),
        Head::Bad(answer) => {
            write_resp(&mut stream, &answer)?;
            // Read on, so the client gets the answer and not a closed connection.
            stream.shutdown(std::net::Shutdown::Write)?;
            let _ = std::io::copy(&mut reader.take(MAX_DRAIN), &mut std::io::sink());
            return Ok(());
        }
    };
    let path = req.path.clone();
    let path = path.as_str();
    let content_len: usize = req
        .header("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let max = if path == UPLOAD_PATH {
        uploads::MAX_BYTES
    } else {
        MAX_BODY
    };
    let refused = if content_len > max {
        Some(json_err(413, "too large").into())
    } else {
        web::auth::refuse(&req)
    };
    if let Some(answer) = refused {
        // Read on, so the browser gets the answer and not a closed connection.
        let mut rest = reader.by_ref().take(MAX_DRAIN.min(content_len as u64));
        let _ = std::io::copy(&mut rest, &mut std::io::sink());
        return write_resp(&mut stream, &answer);
    }
    req.body = vec![0u8; content_len];
    if content_len > 0 {
        reader.read_exact(&mut req.body)?;
    }
    if (req.method.as_str(), path) == ("GET", "/api/v2/events") {
        // It never ends by itself.
        drop(work);
        return web::events::stream(&req, stream);
    }
    write_resp(&mut stream, &answer(&req))
}

pub(crate) enum Head {
    Req(Req),
    Bad(Resp),
    Nothing,
}

/// The request line and headers. Anyone can send them, so at most `MAX_HEAD`
/// bytes are kept.
pub(crate) fn read_head(reader: impl BufRead, peer: std::net::IpAddr) -> std::io::Result<Head> {
    let mut reader = reader.take(MAX_HEAD);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(Head::Nothing);
    }
    let too_large = || Head::Bad(json_err(431, "the headers are too large").into());
    if reader.limit() == 0 {
        return Ok(too_large());
    }
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        let answer = Resp::new(400, "text/plain", "Bad Request");
        return Ok(Head::Bad(answer));
    }
    let (path, query) = parts[1].split_once('?').unwrap_or((parts[1], ""));
    let mut req = Req {
        method: parts[0].to_string(),
        path: path.to_string(),
        query: query
            .split('&')
            .filter_map(|kv| kv.split_once('='))
            .map(|(k, v)| (percent_decode(k), percent_decode(v)))
            .collect(),
        headers: Default::default(),
        body: Vec::new(),
        peer,
    };
    loop {
        let mut h = String::new();
        let n = reader.read_line(&mut h)?;
        if h == "\r\n" || h == "\n" {
            break;
        }
        if reader.limit() == 0 {
            return Ok(too_large());
        }
        if n == 0 {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            req.headers
                .insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Ok(Head::Req(req))
}

/// The answer to a request that may be answered.
fn answer(req: &Req) -> Resp {
    if let Some(rest) = req.path.strip_prefix("/api/v2/") {
        return web::route(req, rest);
    }
    if let Some(id) = req.path.strip_prefix("/a/").filter(|_| req.method == "GET") {
        return crate::artifact::page(&percent_decode(id));
    }
    let name = req.path.trim_start_matches('/');
    let name = if name.is_empty() { "index.html" } else { name };
    if let Some(file) = web::file_once(req, name).filter(|_| req.method == "GET") {
        return file;
    }
    if req.path == UPLOAD_PATH {
        let from_page = req.header(PAGE_HEADER).is_some();
        let dir = crate::paths::uploads_dir();
        return api_upload(&dir, &req.method, from_page, &req.body).into();
    }
    route(&req.method, &req.path, &req.body).into()
}

fn write_resp(stream: &mut TcpStream, resp: &Resp) -> std::io::Result<()> {
    let reason = match resp.status {
        200 => "OK",
        302 => "Found",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Content Too Large",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "OK",
    };
    let mut head = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nConnection: close\r\n",
        resp.status, resp.content_type,
    );
    // With a 304 it would be the length of the file it stands for.
    if resp.status != 304 {
        head.push_str(&format!("Content-Length: {}\r\n", resp.body.len()));
    }
    for (k, v) in DEFAULT_HEADERS {
        if !resp.headers.iter().any(|(h, _)| h.eq_ignore_ascii_case(k)) {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
    }
    for (k, v) in &resp.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(&resp.body)?;
    stream.flush()
}

impl From<Response> for Resp {
    fn from((status, content_type, body): Response) -> Self {
        Resp::new(status, content_type, body)
    }
}

fn json_ok(v: Value) -> (u16, &'static str, Vec<u8>) {
    (
        200,
        "application/json; charset=utf-8",
        serde_json::to_vec(&v).unwrap_or_default(),
    )
}

fn json_err(status: u16, msg: &str) -> (u16, &'static str, Vec<u8>) {
    (
        status,
        "application/json; charset=utf-8",
        serde_json::to_vec(&json!({ "error": msg })).unwrap_or_default(),
    )
}

/// The database, or the answer that says why it cannot be opened.
fn open_db() -> Result<Db, Response> {
    Db::open_default().map_err(|e| json_err(500, &e))
}

fn route(method: &str, path: &str, body: &[u8]) -> (u16, &'static str, Vec<u8>) {
    match (method, path) {
        ("GET", "/classic") => (
            200,
            "text/html; charset=utf-8",
            PWA_HTML.as_bytes().to_vec(),
        ),
        ("GET", "/manifest.json") => (
            200,
            "application/manifest+json",
            MANIFEST_JSON.as_bytes().to_vec(),
        ),
        ("GET", "/icon.svg") => (200, "image/svg+xml", ICON_SVG.as_bytes().to_vec()),
        ("GET", "/api/board") => api_board(),
        ("POST", "/api/lead") => api_lead(body),
        ("POST", "/api/projects") => api_create_project(body),
        _ => {
            if let Some(rest) = path.strip_prefix("/api/docs/") {
                return match (method, rest.split_once('/')) {
                    ("GET", Some((id_enc, key))) => {
                        api_doc(&percent_decode(id_enc), &percent_decode(key))
                    }
                    _ => json_err(404, "not found"),
                };
            }
            if let Some(rest) = path.strip_prefix("/api/tasks/") {
                if let Some((id_enc, action)) = rest.split_once('/') {
                    let id = percent_decode(id_enc);
                    return match (method, action) {
                        ("GET", "messages") => api_messages(&id),
                        ("POST", "reply") => api_reply(&id, body),
                        ("POST", "phase") => api_move_phase(&id, body),
                        ("POST", "project") => api_move_project(&id, body),
                        _ => json_err(404, "not found"),
                    };
                }
            }
            if let (Some(rest), "POST") = (path.strip_prefix("/api/outbox/"), method) {
                if let Some((id, action)) = rest.split_once('/') {
                    let db = match open_db() {
                        Ok(db) => db,
                        Err(answer) => return answer,
                    };
                    return api_outbox(&db, &percent_decode(id), action);
                }
            }
            json_err(404, "not found")
        }
    }
}

pub fn percent_decode(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        // Bytes, not `s[..]`: the next two may be half a character.
        if let [b'%', hi, lo, ..] = b[i..] {
            let hex = |c: u8| (c as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hex(hi), hex(lo)) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn live_status(
    s: &Session,
    live: &std::collections::HashMap<String, bool>,
    procs: &[ClaudeProc],
) -> &'static str {
    if !live.contains_key(&s.name) {
        return "stopped";
    }
    if s.state == SessionState::Initializing {
        return "starting";
    }
    match pane_state(&s.name) {
        PaneState::Working => "working",
        PaneState::Waiting => "waiting",
        PaneState::Idle if switch::turn_error(s, procs).is_some() => "failing",
        PaneState::Idle => "ready",
    }
}

/// The line on a card for a session stopped at `prompt`.
pub(crate) fn ask_text(role: Role, prompt: &str) -> String {
    format!("{} asks: {prompt}", role.as_str())
}

/// The line on a card for `s`, whose last turn ended in an API error.
fn fail_text(role: Role, s: &Session, procs: &[ClaudeProc]) -> Option<String> {
    let error = switch::turn_error(s, procs)?;
    Some(format!("{} failing: {error}", role.as_str()))
}

/// A task card's status from its orchestrator's (`own`) and every session
/// of the task: waiting if any asks, failing if any failed, working if any
/// works, else its own.
pub(crate) fn card_status(own: &'static str, all: &[&'static str]) -> &'static str {
    if own == "waiting" || all.contains(&"waiting") {
        "waiting"
    } else if own == "failing" || all.contains(&"failing") {
        "failing"
    } else if own == "working" || all.contains(&"working") {
        "working"
    } else {
        own
    }
}

/// The board's columns for the PWA: `{id, label, hidden}` per phase, in order.
fn phases_json(phases: &Phases) -> Vec<Value> {
    phases
        .all()
        .iter()
        .map(|p| json!({"id": p.key, "label": p.label, "hidden": p.hidden}))
        .collect()
}

/// A task id from a URL: letters, digits and dashes only, so it can never
/// name a path outside `~/.orchestra/tasks/`.
pub(crate) fn valid_task_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// A document's status line as JSON (`null` when it has none).
fn status_json(s: Option<&docs::DocStatus>) -> Value {
    s.map_or(
        Value::Null,
        |s| json!({"state": s.state, "waiting_for": s.waiting_for, "round": s.round}),
    )
}

/// A task document in `dir`: its parsed status line and the markdown after
/// that line. `None` when the file does not exist.
fn read_doc(dir: &Path, spec: &docs::DocSpec) -> Option<(Option<docs::DocStatus>, String)> {
    let text = std::fs::read_to_string(dir.join(spec.file)).ok()?;
    let status = docs::parse_status(&text);
    let trimmed = text.trim_start();
    let body = if trimmed.starts_with("> status:") {
        trimmed
            .split_once('\n')
            .map(|(_, rest)| rest.trim_start_matches(['\n', '\r']))
            .unwrap_or("")
            .to_string()
    } else {
        text.clone()
    };
    Some((status, body))
}

/// Every document of the task in `dir`, in `docs::DOCS` order, for the
/// detail view's chips: `{key, label, exists, status}`.
pub(crate) fn docs_list(dir: &Path, phases: &Phases) -> Vec<Value> {
    docs::DOCS
        .iter()
        .map(|spec| {
            let p = dir.join(spec.file);
            json!({
                "key": spec.key,
                "label": spec.tab_label(phases),
                "exists": p.exists(),
                "status": status_json(docs::read_status(&p).as_ref()),
            })
        })
        .collect()
}

fn api_board() -> (u16, &'static str, Vec<u8>) {
    let db = match open_db() {
        Ok(db) => db,
        Err(answer) => return answer,
    };
    let projects = db.list_projects();
    let phases = db.phases();
    let tasks_map = db.load_tasks();
    let members = db.load_members();
    let stuck = db.stuck_docs();
    let mut sessions = session::load_sessions();
    let live = session::tmux_sessions();
    for s in &mut sessions {
        s.refresh_state(&live);
    }

    let procs = session::claude_procs();

    // Each session's status, grouped by task, for the cards' dots.
    let mut by_task: std::collections::HashMap<&str, Vec<&'static str>> = Default::default();
    // The prompts a task's sessions are stopped at.
    let mut asks: std::collections::HashMap<&str, Vec<String>> = Default::default();
    // The API errors their last turns ended on.
    let mut errors: std::collections::HashMap<&str, Vec<String>> = Default::default();
    let mut agents: std::collections::HashMap<&str, Vec<Value>> = Default::default();
    for s in &sessions {
        if let Some(m) = members.get(&s.id) {
            let status = live_status(s, &live, &procs);
            by_task.entry(m.task_id.as_str()).or_default().push(status);
            agents.entry(m.task_id.as_str()).or_default().push(json!({
                "id": s.id,
                "role": m.role.as_str(),
                "status": status,
                "remote": crate::remote::json_for(&db, s),
            }));
            if status == "waiting" {
                asks.entry(m.task_id.as_str())
                    .or_default()
                    .push(ask_text(m.role, &pane_prompt(&s.name)));
            }
            if status == "failing" {
                errors
                    .entry(m.task_id.as_str())
                    .or_default()
                    .extend(fail_text(m.role, s, &procs));
            }
        }
    }
    // One card per task: its orchestrator session.
    let mut tasks = Vec::new();
    for s in &sessions {
        let Some(m) = members.get(&s.id).filter(|m| m.role == Role::Orchestrator) else {
            continue;
        };
        let Some(t) = tasks_map.get(&m.task_id) else {
            continue;
        };
        let status = card_status(
            live_status(s, &live, &procs),
            by_task.get(t.id.as_str()).map(Vec::as_slice).unwrap_or(&[]),
        );
        tasks.push(json!({
            "id": s.id,
            "task_id": t.id,
            "name": s.name,
            "title": s.display_title(),
            "project": t.project,
            "kind": t.kind.as_str(),
            "phase": phases.column_of(&t.phase),
            "model": s.tag(),
            "status": status,
            "remote": crate::remote::json_for(&db, s),
            "agents": agents.get(t.id.as_str()).cloned().unwrap_or_default(),
            "age": ago(s.last_activity.max(s.created_at)),
            "stuck": stuck.get(&t.id).and_then(|v| crate::docwatch::stuck_text(v)),
            "asks": asks.get(t.id.as_str()).cloned().unwrap_or_default(),
            "errors": errors.get(t.id.as_str()).cloned().unwrap_or_default(),
        }));
    }
    let approvals = db.last_approvals();
    let needs_rohan: Vec<&String> = tasks_map
        .values()
        .filter(|t| {
            !phases.is_last(&t.phase)
                && lead::needs_rohan_in(&crate::paths::task_dir(&t.id), &phases, t, &approvals)
        })
        .map(|t| &t.id)
        .collect();
    // The document each of those tasks waits on, so the card's "?" opens it.
    let needs_rohan_doc: serde_json::Map<String, Value> = needs_rohan
        .iter()
        .filter_map(|id| tasks_map.get(*id))
        .map(|t| (t.id.clone(), json!(lead::current_doc(&phases, t).0)))
        .collect();
    // Tasks with a session at work, for the lead cards' notes.
    let working: std::collections::HashSet<&str> = sessions
        .iter()
        .filter(|s| live_status(s, &live, &procs) == "working")
        .filter_map(|s| members.get(&s.id).map(|m| m.task_id.as_str()))
        .collect();
    // One card per project orchestrator, in project order.
    let leads: Vec<Value> = db
        .leads()
        .into_iter()
        .filter_map(|l| {
            let s = sessions.iter().find(|s| s.id == l.session_id)?;
            let open = tasks_map
                .values()
                .filter(|t| t.project == l.project && !phases.is_last(&t.phase));
            let (mut need, mut running) = (0, 0);
            for t in open {
                need += usize::from(
                    needs_rohan.contains(&&t.id)
                        || asks.contains_key(t.id.as_str())
                        || errors.contains_key(t.id.as_str()),
                );
                running += usize::from(working.contains(t.id.as_str()));
            }
            let status = live_status(s, &live, &procs);
            let asks: Vec<String> = (status == "waiting")
                .then(|| ask_text(Role::Orchestrator, &pane_prompt(&s.name)))
                .into_iter()
                .collect();
            let errors: Vec<String> = (status == "failing")
                .then(|| fail_text(Role::Orchestrator, s, &procs))
                .flatten()
                .into_iter()
                .collect();
            Some(json!({
                "project": l.project,
                "id": s.id,
                "title": s.display_title(),
                "status": status,
                "asks": asks,
                "errors": errors,
                "note": crate::render::lead_card_note(need, running, true),
            }))
        })
        .collect();
    json_ok(json!({
        "projects": projects,
        "phases": phases_json(&phases),
        "tasks": tasks,
        "leads": leads,
        "needs_rohan": needs_rohan,
        "needs_rohan_doc": needs_rohan_doc,
    }))
}

/// The project a phone message goes to, and the note to show: the
/// classifier's pick, else the body's project, else `default`.
fn pick_lead_project(
    classified: Result<String, String>,
    body_project: Option<&str>,
) -> (String, String) {
    match classified {
        Ok(p) => (p, "classified".into()),
        Err(_) => {
            let p = body_project
                .filter(|p| !p.trim().is_empty())
                .unwrap_or("default")
                .to_string();
            (p, "classifier unavailable".into())
        }
    }
}

/// The message in a posted `{text, parts: [{text, pasted}]}`.
pub(crate) fn posted_message(v: &Value) -> Message {
    let text = |v: &Value| {
        v.get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    match v.get("parts").and_then(Value::as_array) {
        Some(parts) => Message::from_parts(parts.iter().map(|p| {
            let pasted = p.get("pasted").and_then(Value::as_bool).unwrap_or(true);
            (text(p), pasted)
        })),
        // A page loaded before an update cannot say what was pasted.
        None => Message::pasted(&text(v)),
    }
    .trimmed()
}

/// `message` with the uploaded images named in a posted `{images: [id]}`.
pub(crate) fn with_images(dir: &Path, message: Message, v: &Value) -> Result<Message, String> {
    let Some(images) = v.get("images") else {
        return Ok(message);
    };
    let ids: Vec<&str> = images
        .as_array()
        .and_then(|ids| ids.iter().map(Value::as_str).collect())
        .ok_or("malformed images")?;
    if ids.len() > uploads::MAX_PER_MESSAGE {
        return Err(format!(
            "at most {} images in a message",
            uploads::MAX_PER_MESSAGE
        ));
    }
    let files = ids
        .iter()
        .map(|id| uploads::file(dir, id))
        .collect::<Option<Vec<_>>>()
        .ok_or("an image is no longer there; remove it and add it again")?;
    if files.is_empty() {
        return Ok(message);
    }
    Ok(uploads::attach(&message, &files))
}

/// `POST /api/uploads` with a JPEG as the body: stores it and answers its id,
/// which the page sends with the message (`images`).
fn api_upload(dir: &Path, method: &str, from_page: bool, jpeg: &[u8]) -> Response {
    if method != "POST" {
        return json_err(404, "not found");
    }
    if !from_page {
        return json_err(403, "not sent by the orchestra page");
    }
    uploads::forget_old(dir, SystemTime::now());
    match uploads::save(dir, jpeg) {
        Ok(id) => json_ok(json!({ "ok": true, "id": id })),
        Err(e) => json_err(400, &e),
    }
}

/// `POST /api/lead {text, parts, images, project}`: classify the text to a project and send
/// it to that project's orchestrator, starting it if needed.
fn api_lead(body: &[u8]) -> Response {
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return json_err(400, "invalid json");
    };
    let message = match with_images(&crate::paths::uploads_dir(), posted_message(&v), &v) {
        Ok(message) => message,
        Err(e) => return json_err(400, &e),
    };
    if message.is_empty() {
        return json_err(400, "empty text");
    }
    match message_id(&v) {
        Ok(id) => send_to_lead(&id, &message, &v),
        Err(e) => json_err(400, &e),
    }
}

/// `api_lead` once the message is checked: pick the project and tell its
/// orchestrator.
fn send_to_lead(id: &str, message: &Message, v: &Value) -> Response {
    let mut db = match open_db() {
        Ok(db) => db,
        Err(answer) => return answer,
    };
    let text = uploads::without_images(&message.plain());
    let classified = if text.is_empty() {
        Err("no text".to_string())
    } else {
        classify::classify_project(&text, &db.list_projects(), &classify::repo_hints(&db))
    };
    let (project, mut note) =
        pick_lead_project(classified, v.get("project").and_then(Value::as_str));
    if text.is_empty() {
        note = "no text to classify".into();
    }
    match tell_lead(&mut db, id, message, &project) {
        Ok(told) => {
            let mut answer = json!({
                "ok": true,
                "project": project,
                "started": told.started,
                "message": format!("{note} · {} the {project} orchestrator", told.what),
            });
            if let Some(id) = told.session_id {
                answer["id"] = json!(id);
            }
            json_ok(answer)
        }
        Err((status, e)) => json_err(status, &e),
    }
}

/// What `tell_lead` did.
pub(crate) struct LeadTold {
    /// None for a message sent again whose orchestrator is gone since.
    pub session_id: Option<String>,
    pub started: bool,
    /// "sending to", "sent to" or "started".
    what: &'static str,
}

/// Send `message` to `project`'s orchestrator. One that exists gets it
/// through the outbox; one that does not is started with it. Safe to repeat
/// with the same `id`. The error has an HTTP status.
pub(crate) fn tell_lead(
    db: &mut Db,
    id: &str,
    message: &Message,
    project: &str,
) -> Result<LeadTold, (u16, String)> {
    // Read before the row below: the first request stores its row, then its
    // orchestrator, so a repeat that finds the one also finds the other.
    let orchestrator = lead::session(db, project);
    let still_starting = || {
        Err((
            409,
            format!("The {project} orchestrator is still starting; press send again in a moment."),
        ))
    };
    // A row of no session: an earlier request with this id started it.
    if let Some(row) = db.outbox_row(id).filter(|r| r.session_id.is_empty()) {
        // That request crashed, and its row was failed: start over.
        if row.state == outbox::SENDING || !db.outbox_discard(id) {
            return still_starting();
        }
    }
    if let Some(s) = orchestrator {
        send_from_outbox(id, &s.id, message).map_err(|e| (500, e))?;
        return Ok(LeadTold {
            session_id: Some(s.id),
            started: false,
            what: "sending to",
        });
    }
    // Starting one can outlast the page's 15 s: the row, of no session yet,
    // refuses the id when the page sends it again meanwhile.
    let row = OutRow::new(
        id.into(),
        "",
        outbox::REPLY,
        &message.encode(),
        outbox::SENDING,
    );
    if matches!(db.outbox_add(&row), Ok(false)) {
        if db.outbox_row(id).is_some_and(|r| r.session_id.is_empty()) {
            return still_starting();
        }
        return Ok(LeadTold {
            session_id: None,
            started: false,
            what: "sent to",
        });
    }
    let fallback = std::env::current_dir().unwrap_or_else(|_| crate::paths::home());
    let sent = lead::ensure(db, project, &fallback, message);
    let settled = match &sent {
        Ok(_) => db.outbox_delivered(id, session::unix_now()),
        // The page keeps the text and may send it again.
        Err(_) => db.outbox_remove(id),
    };
    if let Err(e) = settled {
        eprintln!("outbox {id}: {e}");
    }
    let (s, started) = sent.map_err(|e| {
        (
            500,
            format!("Could not reach the {project} orchestrator: {e}"),
        )
    })?;
    Ok(LeadTold {
        session_id: Some(s.id),
        started,
        what: if started { "started" } else { "sent to" },
    })
}

/// The session's messages that did not reach its agent yet. "at": when the
/// last try to send it began. `alive`: whether its agent runs.
pub(crate) fn outbox_json(db: &Db, session_id: &str, alive: impl Fn() -> bool) -> Vec<Value> {
    db.outbox_rows()
        .iter()
        .filter(|r| r.session_id == session_id)
        .filter_map(|r| Some((r, r.shown_state(&alive)?)))
        .map(|(r, state)| json!({"id": r.id, "kind": r.kind, "text": r.message().plain(), "state": state, "error": r.error, "at": r.tried_at}))
        .collect()
}

fn api_messages(id: &str) -> (u16, &'static str, Vec<u8>) {
    let db = match open_db() {
        Ok(db) => db,
        Err(answer) => return answer,
    };
    let mut sessions = session::load_sessions();
    let live = session::tmux_sessions();
    let Some(s) = sessions.iter_mut().find(|s| s.id == id) else {
        return json_err(404, "task not found");
    };
    s.refresh_state(&live);
    // Claude Code may have moved the session to a new id: read that one.
    if session::follow_claude_rotation(s) {
        // On the session as saved now: it may have been switched meanwhile.
        session::update(s, |s| {
            session::follow_claude_rotation(s);
        });
    }
    // Before the thread is read, so that a message is not in both.
    outbox::settle_queued(&db, s);
    let task = db.task_for_session(&s.id).map(|(t, _)| t);
    let t = task.as_ref();
    let procs = session::claude_procs();
    let status = live_status(s, &live, &procs);
    let preview = match switch::conversation_for_human(s) {
        Ok(msgs) if !msgs.is_empty() => kanban_view::format_conversation(&msgs),
        _ => {
            if !s.prompt.trim().is_empty() {
                vec![kanban_view::PreviewLine {
                    kind: PreviewKind::UserText,
                    text: s.prompt.trim().to_string(),
                }]
            } else {
                Vec::new()
            }
        }
    };
    let mut preview = preview;
    preview.extend(kanban_view::queued_lines(s));
    preview.extend(kanban_view::screen_queued_lines(s));
    let messages: Vec<Value> = preview
        .into_iter()
        .filter(|p| {
            !matches!(
                p.kind,
                PreviewKind::Muted | PreviewKind::Activity | PreviewKind::Background
            )
        })
        .map(|p| {
            json!({
                "role": match p.kind {
                    PreviewKind::UserText => "user",
                    PreviewKind::Queued => "queued",
                    _ => "assistant",
                },
                "text": p.text,
            })
        })
        .collect();
    json_ok(json!({
        "id": s.id,
        "name": s.name,
        "title": s.display_title(),
        "project": t.map(|r| r.project.as_str()).unwrap_or("default"),
        "phase": t.map(|r| r.phase.clone()).unwrap_or_else(|| db.phases().for_kind(IngestKind::Feature).key.clone()),
        "model": s.tag(),
        "status": status,
        "error": (status == "failing").then(|| switch::turn_error(s, &procs)).flatten(),
        "folder_note": s.folder_note,
        "remote": crate::remote::json_for(&db, s),
        "lead": db.lead_of_session(&s.id),
        "task_id": t.map(|r| r.id.as_str()),
        "docs": t.map(|r| docs_list(&crate::paths::task_dir(&r.id), &db.phases())).unwrap_or_default(),
        "messages": messages,
        "outbox": outbox_json(&db, &s.id, || commands::agent_alive(&s.name)),
    }))
}

/// `GET api/docs/<task id>/<key>`: one of the task's own documents, read-only.
/// Only `docs::DOCS` keys and known task ids; nothing else is read.
pub(crate) fn api_doc(task_id: &str, key: &str) -> (u16, &'static str, Vec<u8>) {
    let Some(spec) = docs::spec(key) else {
        return json_err(404, "unknown document");
    };
    if !valid_task_id(task_id) {
        return json_err(404, "task not found");
    }
    let db = match open_db() {
        Ok(db) => db,
        Err(answer) => return answer,
    };
    api_doc_in(&db, &crate::paths::task_dir(task_id), task_id, spec)
}

/// `api_doc` once the key and id are checked: the task `task_id` from `db`
/// and its document `spec` in `dir`.
fn api_doc_in(
    db: &Db,
    dir: &Path,
    task_id: &str,
    spec: &docs::DocSpec,
) -> (u16, &'static str, Vec<u8>) {
    let tasks = db.load_tasks();
    let Some(task) = tasks.get(task_id) else {
        return json_err(404, "task not found");
    };
    let Some((status, body)) = read_doc(dir, spec) else {
        return json_err(404, &format!("{} is not written yet", spec.file));
    };
    json_ok(json!({
        "task_id": task_id,
        "key": spec.key,
        "file": spec.file,
        "label": spec.tab_label(&db.phases()),
        "title": lead::task_title(db, task),
        "status": status_json(status.as_ref()),
        "body": body,
    }))
}

pub(crate) type Response = (u16, &'static str, Vec<u8>);

/// The page's id for a message (8 to 64 characters of `[A-Za-z0-9-]`), or a
/// new one when it sent none. The page sends the same id again when it got
/// no answer, so a message is never taken twice.
pub(crate) fn message_id(v: &Value) -> Result<String, String> {
    let Some(id) = v.get("msg_id") else {
        return Ok(uuid::Uuid::new_v4().to_string());
    };
    id.as_str()
        .filter(|id| (8..=64).contains(&id.len()))
        .filter(|id| id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        .map(str::to_string)
        .ok_or_else(|| "malformed msg_id".into())
}

/// Put a phone message for `session_id` in the outbox and send it from a
/// thread. An id the outbox knows is not sent again.
pub(crate) fn send_from_outbox(
    id: &str,
    session_id: &str,
    message: &Message,
) -> Result<(), String> {
    let asked = Instant::now();
    let added = Db::open_default().and_then(|db| {
        db.outbox_add(&OutRow::new(
            id.into(),
            session_id,
            outbox::REPLY,
            &message.encode(),
            outbox::SENDING,
        ))
        .map_err(|e| e.to_string())
    });
    if added.map_err(|e| format!("not sent: {e}"))? {
        deliver_on_thread(id, asked, Instant::now());
    }
    Ok(())
}

/// `asked` and `stored`: see `outbox::deliver`.
fn deliver_on_thread(id: &str, asked: Instant, stored: Instant) {
    let id = id.to_string();
    let work = handover::work();
    std::thread::spawn(move || {
        let _work = work;
        outbox::deliver(&id, asked, stored)
    });
}

/// `POST /api/tasks/<session id>/reply {text, parts, images, msg_id}`: answers at once; the
/// chat shows the message as sending until the agent has it.
pub(crate) fn api_reply(session_id: &str, body: &[u8]) -> Response {
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return json_err(400, "invalid json");
    };
    let message = match with_images(&crate::paths::uploads_dir(), posted_message(&v), &v) {
        Ok(message) => message,
        Err(e) => return json_err(400, &e),
    };
    if message.is_empty() {
        return json_err(400, "empty reply");
    }
    let id = match message_id(&v) {
        Ok(id) => id,
        Err(e) => return json_err(400, &e),
    };
    if !session::load_sessions().iter().any(|s| s.id == session_id) {
        return json_err(404, "task not found");
    }
    match send_from_outbox(&id, session_id, &message) {
        Ok(()) => json_ok(json!({ "ok": true, "id": id })),
        // Nothing was stored: the page sends it again.
        Err(e) => json_err(503, &e),
    }
}

/// `POST /api/outbox/<id>/resend` and `/discard`.
fn api_outbox(db: &Db, id: &str, action: &str) -> Response {
    let done = match action {
        "resend" if db.outbox_row(id).is_some_and(|r| r.kind == outbox::COMMAND) => {
            return json_err(
                409,
                "this command is for Claude Code and is not sent to another agent",
            )
        }
        "resend" => {
            let claimed = db.outbox_claim(id, outbox::FAILED, outbox::SENDING, session::unix_now());
            if claimed {
                let now = Instant::now();
                deliver_on_thread(id, now, now);
            }
            claimed
        }
        "discard" => db.outbox_discard(id),
        _ => return json_err(404, "not found"),
    };
    if done {
        json_ok(json!({ "ok": true }))
    } else {
        json_err(409, "this message is being sent or is gone")
    }
}

fn api_move_phase(id: &str, body: &[u8]) -> (u16, &'static str, Vec<u8>) {
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return json_err(400, "invalid json");
    };
    let mut db = match open_db() {
        Ok(db) => db,
        Err(answer) => return answer,
    };
    let word = v.get("phase").and_then(Value::as_str).unwrap_or("");
    let task_id = db.task_for_session(id).map(|(t, _)| t.id);
    match move_card(&mut db, task_id.as_deref(), word, "PWA") {
        Ok(v) => json_ok(v),
        Err((status, e)) => json_err(status, &e),
    }
}

/// Move a task to the phase `word` names, as Rohan in `src`, and tell its
/// orchestrator. Returns the answer, or an HTTP status and why not.
pub(crate) fn move_card(
    db: &mut Db,
    task_id: Option<&str>,
    word: &str,
    src: &'static str,
) -> Result<Value, (u16, String)> {
    let phases = db.phases();
    let to = phases.find(word).ok_or((400, "invalid phase".into()))?;
    let id = task_id.ok_or((404, "task not found".into()))?;
    let mut moved = task::move_task(db, id, &to.key, &Caller::Human(src)).map_err(|e| (400, e))?;
    let note = moved.wake.as_mut().and_then(task::wake);
    for n in [moved.notice, moved.lead_notice, moved.parent_notice]
        .into_iter()
        .flatten()
    {
        outbox::notify_on_thread(n);
    }
    let mut message = format!("Moved to {}", moved.to_label);
    if let Some(n) = note {
        message.push_str(&format!(" — {n}"));
    }
    Ok(json!({ "ok": true, "phase": moved.to, "message": message }))
}

fn api_move_project(id: &str, body: &[u8]) -> (u16, &'static str, Vec<u8>) {
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return json_err(400, "invalid json");
    };
    let proj = v
        .get("project")
        .and_then(Value::as_str)
        .unwrap_or("default");
    let db = match open_db() {
        Ok(db) => db,
        Err(answer) => return answer,
    };
    let Some((task, _)) = db.task_for_session(id) else {
        return json_err(404, "task not found");
    };
    match db.move_project(&task.id, proj) {
        Ok(p) => json_ok(json!({ "ok": true, "project": p })),
        Err(e) => json_err(500, &e.to_string()),
    }
}

fn api_create_project(body: &[u8]) -> (u16, &'static str, Vec<u8>) {
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return json_err(400, "invalid json");
    };
    let name = v.get("name").and_then(Value::as_str).unwrap_or("").trim();
    if name.is_empty() {
        return json_err(400, "empty project name");
    }
    let db = match open_db() {
        Ok(db) => db,
        Err(answer) => return answer,
    };
    match db.ensure_project(name) {
        Ok(p) => json_ok(json!({ "ok": true, "project": p })),
        Err(e) => json_err(500, &e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn board_composer_only_tells_an_orchestrator() {
        assert_eq!(route("POST", "/api/ingest", b"{\"prompt\": \"x\"}").0, 404);
        let (_, _, body) = route("GET", "/classic", b"");
        let page = String::from_utf8_lossy(&body);
        assert!(!page.contains("taskToggle"));
        assert!(!page.contains("api/ingest"));
        assert!(page.contains("Tell an orchestrator…"));
    }

    #[test]
    fn malformed_message_ids_are_refused() {
        for id in ["short", "has space 123", "a/b/c/d/e/f", &"x".repeat(65)] {
            let body = json!({"text": "hi", "msg_id": id}).to_string();
            for path in ["/api/tasks/no-such-session/reply", "/api/lead"] {
                assert_eq!(route("POST", path, body.as_bytes()).0, 400, "{path} {id}");
            }
        }
        let own = json!({"msg_id": "0123-abcd"});
        assert_eq!(message_id(&own).unwrap(), "0123-abcd");
        assert_eq!(message_id(&json!({})).unwrap().len(), 36);
    }

    #[test]
    fn posted_message_reads_parts() {
        let parts = json!({"text": "x", "parts": [
            {"text": " see ", "pasted": false},
            {"text": "a\nb\n"},
        ]});
        assert_eq!(
            posted_message(&parts),
            Message::from_parts([("see ".into(), false), ("a\nb".into(), true)])
        );
        assert_eq!(
            posted_message(&json!({"text": " hi "})),
            Message::pasted("hi")
        );
        assert!(posted_message(&json!({"text": " "})).is_empty());
    }

    #[test]
    fn upload_needs_the_page_and_a_jpeg() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("uploads");
        let jpeg = [0xFF, 0xD8, 0xFF, 0x00];
        assert_eq!(api_upload(&dir, "GET", true, &jpeg).0, 404);
        assert_eq!(api_upload(&dir, "POST", false, &jpeg).0, 403);
        assert_eq!(api_upload(&dir, "POST", true, b"<svg/>").0, 400);
        assert!(!dir.exists());
        let (status, _, body) = api_upload(&dir, "POST", true, &jpeg);
        assert_eq!(status, 200);
        let answer: Value = serde_json::from_slice(&body).unwrap();
        assert!(uploads::file(&dir, answer["id"].as_str().unwrap()).is_some());
    }

    #[test]
    fn posted_images_are_attached_by_id() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let id = uploads::save(dir, &[0xFF, 0xD8, 0xFF]).unwrap();
        let line = format!("[Attached image: {}/{id}.jpg]", dir.display());
        let posted = |v: Value| with_images(dir, Message::typed("look"), &v);
        assert_eq!(
            posted(json!({"images": [id]})).unwrap(),
            Message::typed(&format!("look\n{line}"))
        );
        let alone = with_images(dir, Message::default(), &json!({"images": [id]})).unwrap();
        assert!(!alone.is_empty());
        assert_eq!(alone, Message::typed(&line));
        for v in [json!({}), json!({"images": []})] {
            assert_eq!(posted(v).unwrap(), Message::typed("look"));
        }
        let gone = "an image is no longer there; remove it and add it again";
        for (images, error) in [
            (json!("x"), "malformed images"),
            (json!([1]), "malformed images"),
            (json!(vec![&id; 11]), "at most 10 images in a message"),
            (json!(["../../etc/passwd"]), gone),
            (json!([uuid::Uuid::new_v4().to_string()]), gone),
        ] {
            assert_eq!(posted(json!({ "images": images })).unwrap_err(), error);
        }
    }

    /// What the server answers to `sent`, over a real connection.
    fn exchange(sent: &[u8]) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (stream, _) = listener.accept().unwrap();
        let server = std::thread::spawn(move || handle_conn(stream, handover::connection()));
        client.write_all(sent).unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let mut answer = String::new();
        client.read_to_string(&mut answer).unwrap();
        server.join().unwrap().unwrap();
        answer
    }

    #[test]
    fn a_taken_port_is_waited_for() {
        let taken = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = taken.local_addr().unwrap().to_string();
        let refused = bind_within(&addr, Duration::from_millis(100)).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::AddrInUse);
        let ending = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(taken);
        });
        assert!(bind_within(&addr, Duration::from_secs(5)).is_ok());
        ending.join().unwrap();
    }

    #[test]
    fn a_large_head_is_refused_and_not_kept() {
        let peer = [127, 0, 0, 1].into();
        let endless = |start: &'static str| {
            let mut reader = BufReader::new(start.as_bytes().chain(std::io::repeat(b'a')));
            matches!(read_head(&mut reader, peer), Ok(Head::Bad(r)) if r.status == 431)
        };
        assert!(endless("GET /"));
        assert!(endless("GET / HTTP/1.1\r\nX: "));
        let many = format!("GET / HTTP/1.1\r\n{}\r\n", "X: a\r\n".repeat(20_000));
        let answer = exchange(many.as_bytes());
        assert!(answer.starts_with("HTTP/1.1 431 "), "{answer}");
        // Cookies and a long address fit.
        let long = format!("GET /x HTTP/1.1\r\nCookie: {}\r\n\r\n", "a".repeat(32_000));
        assert!(matches!(
            read_head(long.as_bytes(), peer),
            Ok(Head::Req(r)) if r.headers["cookie"].len() == 32_000
        ));
    }

    #[test]
    fn no_answer_can_be_framed() {
        // Before sign-in, and for a request that is not one.
        for sent in ["GET /classic HTTP/1.1\r\n\r\n", "GET\r\n\r\n"] {
            let answer = exchange(sent.as_bytes());
            for (k, v) in DEFAULT_HEADERS {
                assert_eq!(answer.matches(&format!("{k}: {v}\r\n")).count(), 1);
            }
        }
    }

    #[test]
    fn percent_decode_takes_any_text() {
        for (from, to) in [
            ("%41b%2fc", "Ab/c"),
            ("%C3%A9", "é"),
            ("%aé", "%aé"),
            ("%é", "%é"),
            ("%+1%4", "%+1%4"),
            ("%", "%"),
        ] {
            assert_eq!(percent_decode(from), to);
        }
        let answer = exchange("GET /x?a=%aé HTTP/1.1\r\n\r\n".as_bytes());
        assert!(answer.starts_with("HTTP/1.1 401 "), "{answer}");
    }

    #[test]
    fn large_bodies_are_refused() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (stream, _) = listener.accept().unwrap();
        let server = std::thread::spawn(move || handle_conn(stream, handover::connection()));
        let len = uploads::MAX_BYTES + 1;
        let head = format!(
            "POST {UPLOAD_PATH} HTTP/1.1\r\nX-Orchestra-Page: 1\r\nContent-Length: {len}\r\n\r\n"
        );
        client.write_all(head.as_bytes()).unwrap();
        client.write_all(&vec![0u8; len]).unwrap();
        let mut answer = String::new();
        client.read_to_string(&mut answer).unwrap();
        assert!(answer.starts_with("HTTP/1.1 413"), "{answer}");
        server.join().unwrap().unwrap();
    }

    #[test]
    fn page_has_an_image_button_left_of_each_text_box() {
        let (_, _, body) = route("GET", "/classic", b"");
        let page = String::from_utf8_lossy(&body);
        for id in ["ingestInput", "replyInput"] {
            let button = page.find(&format!("data-box=\"{id}\"")).unwrap();
            let text_box = page.find(&format!("<textarea id=\"{id}\"")).unwrap();
            assert!(button < text_box, "{id}");
        }
        assert!(page.contains("accept=\"image/*\" multiple"));
        assert!(!page.contains("capture="));
    }

    #[test]
    fn a_queued_message_shows_once_its_agent_is_gone() {
        let db = Db::open_in_memory().unwrap();
        let row = OutRow::new("q1".into(), "s1", outbox::MOVED, "hi", outbox::QUEUED);
        db.outbox_add(&row).unwrap();
        assert!(outbox_json(&db, "s1", || true).is_empty());
        let shown = outbox_json(&db, "s1", || false);
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0]["state"], json!("held"));
    }

    #[test]
    fn outbox_actions_need_a_message_that_is_not_being_sent() {
        let db = Db::open_in_memory().unwrap();
        for action in ["resend", "discard"] {
            assert_eq!(api_outbox(&db, "no-such-id", action).0, 409, "{action}");
        }
        let row = OutRow::new("m1".into(), "s1", outbox::REPLY, "hi", outbox::SENDING);
        db.outbox_add(&row).unwrap();
        let outbox = |sid: &str| outbox_json(&db, sid, || true);
        assert_eq!(outbox("s1")[0]["state"], json!("sending"));
        assert_eq!(outbox("s1")[0]["at"], json!(db.outbox_rows()[0].tried_at));
        assert!(outbox("s2").is_empty());
        assert_eq!(api_outbox(&db, "m1", "resend").0, 409);
        assert_eq!(api_outbox(&db, "m1", "discard").0, 409);
        db.outbox_fail("m1", "no pane").unwrap();
        assert_eq!(api_outbox(&db, "m1", "discard").0, 200);
        assert_eq!(api_outbox(&db, "m1", "other").0, 404);
        let command = OutRow::new(
            "c1".into(),
            "s1",
            outbox::COMMAND,
            "/compact",
            outbox::FAILED,
        );
        db.outbox_add(&command).unwrap();
        let (status, _, body) = api_outbox(&db, "c1", "resend");
        assert_eq!(status, 409);
        assert!(String::from_utf8_lossy(&body).contains("is for Claude Code"));
        assert_eq!(db.outbox_row("c1").unwrap().state, outbox::FAILED);
        assert_eq!(api_outbox(&db, "c1", "discard").0, 200);
    }

    #[test]
    fn page_drops_the_id_of_an_edited_message() {
        let (_, _, body) = route("GET", "/classic", b"");
        let page = String::from_utf8_lossy(&body);
        let (_, listener) = page.split_once("el.addEventListener('input'").unwrap();
        let (listener, _) = listener.split_once("});").unwrap();
        assert!(listener.contains("delete unsent[where]"), "{listener}");
    }

    #[test]
    fn page_shows_undelivered_messages() {
        let (_, _, body) = route("GET", "/classic", b"");
        let page = String::from_utf8_lossy(&body);
        for needle in ["data-outbox", "Not delivered:", "msg_id", "AbortController"] {
            assert!(page.contains(needle), "{needle}");
        }
    }

    #[test]
    fn read_doc_splits_status_line_from_body() {
        let dir = tempfile::tempdir().unwrap();
        let plan = docs::spec("plan").unwrap();
        assert!(read_doc(dir.path(), plan).is_none());
        std::fs::write(
            dir.path().join("plan.md"),
            "> status: ready; waiting_for: rohan; round: 2\n\n# Plan: X\n\n| a | b |\n|---|---|\n| 1 | 2 |\n",
        )
        .unwrap();
        let (status, body) = read_doc(dir.path(), plan).unwrap();
        let s = status.unwrap();
        assert_eq!(
            (s.state.as_str(), s.waiting_for.as_str(), s.round),
            ("ready", "rohan", 2)
        );
        assert!(body.starts_with("# Plan: X"), "{body}");
        assert!(!body.contains("> status:"));
        std::fs::write(dir.path().join("plan.md"), "# No status\nbody\n").unwrap();
        let (status, body) = read_doc(dir.path(), plan).unwrap();
        assert!(status.is_none());
        assert_eq!(body, "# No status\nbody\n");
    }

    #[test]
    fn docs_list_has_every_doc_in_order() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("plan.md"),
            "> status: ready; waiting_for: rohan; round: 1\n# P\n",
        )
        .unwrap();
        let v = docs_list(dir.path(), &Phases::seed());
        let keys: Vec<&str> = v.iter().map(|d| d["key"].as_str().unwrap()).collect();
        assert_eq!(keys, ["plan", "impl-plan", "test-plan", "review"]);
        assert_eq!(v[0]["label"], json!("plan"));
        assert_eq!(v[0]["exists"], json!(true));
        assert_eq!(v[0]["status"]["waiting_for"], json!("rohan"));
        assert_eq!(v[1]["exists"], json!(false));
        assert_eq!(v[1]["status"], Value::Null);
    }

    #[test]
    fn doc_route_only_serves_task_documents() {
        for p in [
            "/api/docs/abc/secrets",
            "/api/docs/abc/..%2F..%2Fetc%2Fpasswd",
            "/api/docs/abc/../../etc/passwd",
            "/api/docs/..%2F..%2Fetc/plan",
            "/api/docs/abc",
            "/api/docs/",
        ] {
            assert_eq!(route("GET", p, b"").0, 404, "{p}");
        }
        assert_eq!(route("POST", "/api/docs/abc/plan", b"").0, 404);
        assert!(valid_task_id("01a27163-9e02-77f1-8c91-5ae3670b79f7"));
        for bad in ["", "..", "a/b", "a b", "a.b"] {
            assert!(!valid_task_id(bad), "{bad}");
        }
    }

    #[test]
    fn api_doc_serves_a_known_tasks_plan() {
        let mut db = Db::open_in_memory().unwrap();
        let t = db
            .create_task("s1", "default", IngestKind::Feature, "plan", None)
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("plan.md"),
            "> status: ready; waiting_for: rohan; round: 1\n# Plan: T\n",
        )
        .unwrap();
        let plan = docs::spec("plan").unwrap();
        let (code, _, body) = api_doc_in(&db, dir.path(), &t.id, plan);
        assert_eq!(code, 200);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["key"], json!("plan"));
        assert_eq!(v["status"]["waiting_for"], json!("rohan"));
        assert!(v["body"].as_str().unwrap().starts_with("# Plan: T"), "{v}");
        assert!(!v["title"].as_str().unwrap().is_empty(), "{v}");
        assert_eq!(api_doc_in(&db, dir.path(), "no-such-task", plan).0, 404);
    }

    #[test]
    fn page_opens_task_documents() {
        let (_, _, body) = route("GET", "/classic", b"");
        let page = String::from_utf8_lossy(&body);
        for needle in [
            "fetch(`api/docs/",
            "id=\"docView\"",
            "id=\"detailDocs\"",
            "function linkDocs",
            "needs_rohan_doc",
        ] {
            assert!(page.contains(needle), "{needle}");
        }
    }

    #[test]
    fn percent_decode_handles_ids() {
        assert_eq!(percent_decode("abc-123"), "abc-123");
        assert_eq!(percent_decode("hello%20world"), "hello world");
    }

    #[test]
    fn card_status_is_the_whole_tasks() {
        assert_eq!(
            card_status("ready", &["ready", "working", "stopped"]),
            "working"
        );
        assert_eq!(card_status("ready", &["working", "waiting"]), "waiting");
        assert_eq!(card_status("working", &["failing"]), "failing");
        assert_eq!(card_status("ready", &["failing", "waiting"]), "waiting");
        assert_eq!(card_status("stopped", &["stopped"]), "stopped");
        assert_eq!(card_status("starting", &["ready"]), "starting");
    }

    #[test]
    fn board_json_lists_phases() {
        let v = phases_json(&Phases::seed());
        assert_eq!(v.len(), 6);
        assert_eq!(
            v[2],
            json!({"id": "implementation", "label": "Implementation", "hidden": false})
        );
        let hidden: Vec<&str> = v
            .iter()
            .filter(|p| p["hidden"] == json!(true))
            .map(|p| p["id"].as_str().unwrap())
            .collect();
        assert_eq!(hidden, vec!["done"]);
        let (_, _, body) = route("GET", "/classic", b"");
        assert!(String::from_utf8_lossy(&body).contains("let PHASES = [];"));
    }

    #[test]
    fn page_fetches_use_relative_paths() {
        // The page is served behind path prefixes (code-server's /proxy/<port>/).
        let (_, _, body) = route("GET", "/classic", b"");
        let page = String::from_utf8_lossy(&body);
        assert!(
            !page.contains("fetch('/") && !page.contains("fetch(`/") && !page.contains("fetch(\"/")
        );
    }

    #[test]
    fn lead_route_falls_back_without_key() {
        assert_eq!(
            pick_lead_project(Ok("gpu".into()), Some("orchestra")),
            ("gpu".into(), "classified".into())
        );
        assert_eq!(
            pick_lead_project(Err("SUBQ_API_KEY not set".into()), Some("orchestra")),
            ("orchestra".into(), "classifier unavailable".into())
        );
        assert_eq!(pick_lead_project(Err("x".into()), None).0, "default");
        assert_eq!(pick_lead_project(Err("x".into()), Some("")).0, "default");
        assert_eq!(route("POST", "/api/lead", b"{\"text\": \" \"}").0, 400);
    }

    #[test]
    fn phone_page_hides_model_name() {
        let (_, _, body) = route("GET", "/classic", b"");
        let page = String::from_utf8_lossy(&body);
        // Split so the no-model-name grep over user-facing strings stays clean.
        for name in [concat!("Sub", "Q"), concat!("Sn", "ap"), "Haiku"] {
            assert!(!page.contains(name), "page names {name}");
        }
        assert!(page.contains("Classifying…"));
    }

    #[test]
    fn serves_pwa_and_manifest() {
        let (st, ct, body) = route("GET", "/classic", b"");
        assert_eq!(st, 200);
        assert!(ct.contains("text/html"));
        assert!(String::from_utf8_lossy(&body).contains("orchestra"));

        let (st2, _, mbody) = route("GET", "/manifest.json", b"");
        assert_eq!(st2, 200);
        assert!(serde_json::from_slice::<Value>(&mbody).is_ok());
    }

    #[test]
    fn pwa_keeps_composer_above_ios_keyboard() {
        let (_, _, body) = route("GET", "/classic", b"");
        let html = String::from_utf8_lossy(&body);
        assert!(html.contains("visualViewport"));
        assert!(html.contains("var(--app-h, 100dvh)"));
        assert!(html.contains("interactive-widget=resizes-content"));
        assert!(html.contains("--app-top"));
        assert!(!html.contains("scrollIntoView"));
        assert!(html.contains("max(10px, env(safe-area-inset-bottom))"));
        assert!(!html.contains("env(safe-area-inset-bottom) + 10px"));
        assert!(html.contains(".kb .composer { padding-bottom: 10px; }"));
        assert!(html.contains("h < t - 100"));
        assert!(html.contains("tallestByW"));
    }
}
