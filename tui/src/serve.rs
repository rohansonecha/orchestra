// serve.rs — Lightweight local HTTP server (`orchestra serve`) for the
// mobile-first PWA (designed to sit behind `tailscale serve`).
//
// Zero extra dependencies: std::net::TcpListener + serde_json + the same
// SQLite DB, session store, SubQ Snap classifier, Haiku titler, and tmux
// helpers used by the TUI.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};

use serde_json::{json, Value};

use crate::app::{pane_state, PaneState};
use crate::classify::{self, IngestKind};
use crate::commands;
use crate::config::Config;
use crate::db::Db;
use crate::kanban_view::{self, PreviewKind};
use crate::paths;
use crate::render::ago;
use crate::repo;
use crate::session::{self, Phase, Session, SessionState};
use crate::switch;
use crate::worktree;

const PWA_HTML: &str = include_str!("pwa.html");

const MANIFEST_JSON: &str = r##"{
  "name": "Orchestra",
  "short_name": "Orchestra",
  "start_url": "/",
  "display": "standalone",
  "background_color": "#141413",
  "theme_color": "#d77757",
  "icons": [
    { "src": "/icon.svg", "sizes": "any", "type": "image/svg+xml" }
  ]
}"##;

const ICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 128 128">
  <rect width="128" height="128" rx="28" fill="#141413"/>
  <circle cx="64" cy="64" r="36" fill="none" stroke="#d77757" stroke-width="10"/>
  <circle cx="64" cy="64" r="12" fill="#d77757"/>
</svg>"##;

pub fn run(bind: &str) -> anyhow::Result<()> {
    let listener = TcpListener::bind(bind)?;
    println!("orchestra serve listening on http://{bind}");
    println!("Tip (Tailscale HTTPS for iPhone PWA): tailscale serve --bg http://{bind}");
    for stream in listener.incoming().flatten() {
        std::thread::spawn(move || {
            let _ = handle_conn(stream);
        });
    }
    Ok(())
}

fn handle_conn(mut stream: TcpStream) -> std::io::Result<()> {
    stream.set_read_timeout(Some(std::time::Duration::from_secs(10))).ok();
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(());
    }
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        return write_resp(&mut stream, 400, "text/plain", b"Bad Request");
    }
    let method = parts[0];
    let path = parts[1].split('?').next().unwrap_or(parts[1]);

    let mut content_len = 0usize;
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h)? == 0 || h == "\r\n" || h == "\n" {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0).min(2 * 1024 * 1024);
            }
        }
    }
    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        reader.read_exact(&mut body)?;
    }

    let (status, ct, payload) = route(method, path, &body);
    write_resp(&mut stream, status, ct, &payload)
}

fn write_resp(stream: &mut TcpStream, status: u16, content_type: &str, body: &[u8]) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "OK",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn json_ok(v: Value) -> (u16, &'static str, Vec<u8>) {
    (200, "application/json; charset=utf-8", serde_json::to_vec(&v).unwrap_or_default())
}

fn json_err(status: u16, msg: &str) -> (u16, &'static str, Vec<u8>) {
    (status, "application/json; charset=utf-8", serde_json::to_vec(&json!({ "error": msg })).unwrap_or_default())
}

fn route(method: &str, path: &str, body: &[u8]) -> (u16, &'static str, Vec<u8>) {
    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => (200, "text/html; charset=utf-8", PWA_HTML.as_bytes().to_vec()),
        ("GET", "/manifest.json") => (200, "application/manifest+json", MANIFEST_JSON.as_bytes().to_vec()),
        ("GET", "/icon.svg") => (200, "image/svg+xml", ICON_SVG.as_bytes().to_vec()),
        ("GET", "/api/board") => api_board(),
        ("POST", "/api/ingest") => api_ingest(body),
        ("POST", "/api/projects") => api_create_project(body),
        _ => {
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
            json_err(404, "not found")
        }
    }
}

fn percent_decode(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(hex) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(hex);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn live_status(s: &Session, live: &std::collections::HashMap<String, bool>) -> &'static str {
    if !live.contains_key(&s.name) {
        return "stopped";
    }
    if s.state == SessionState::Initializing {
        return "starting";
    }
    match pane_state(&s.name) {
        PaneState::Working => "working",
        PaneState::Waiting => "waiting",
        PaneState::Idle => "ready",
    }
}

fn api_board() -> (u16, &'static str, Vec<u8>) {
    let db = Db::open_default();
    let projects = db.list_projects();
    let tasks_map = db.load_tasks();
    let mut sessions = session::load_sessions();
    let live = session::tmux_sessions();
    for s in &mut sessions {
        s.refresh_state(&live);
    }

    let mut tasks = Vec::new();
    for s in &sessions {
        let Some(t) = tasks_map.get(&s.id) else { continue };
        let status = live_status(s, &live);
        tasks.push(json!({
            "id": s.id,
            "name": s.name,
            "title": s.display_title(),
            "project": t.project,
            "kind": t.kind.as_str(),
            "phase": t.phase.as_str(),
            "model": s.tag(),
            "model_override": t.model_override,
            "status": status,
            "age": ago(s.last_activity.max(s.created_at)),
        }));
    }
    json_ok(json!({ "projects": projects, "tasks": tasks }))
}

fn api_messages(id: &str) -> (u16, &'static str, Vec<u8>) {
    let db = Db::open_default();
    let tasks_map = db.load_tasks();
    let mut sessions = session::load_sessions();
    let live = session::tmux_sessions();
    let Some(s) = sessions.iter_mut().find(|s| s.id == id) else {
        return json_err(404, "task not found");
    };
    s.refresh_state(&live);
    let t = tasks_map.get(&s.id);
    let status = live_status(s, &live);
    let preview = match switch::conversation(s) {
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
    let messages: Vec<Value> = preview
        .into_iter()
        .filter(|p| p.kind != PreviewKind::Muted)
        .map(|p| {
            json!({
                "role": if p.kind == PreviewKind::UserText { "user" } else { "assistant" },
                "text": p.text,
            })
        })
        .collect();
    json_ok(json!({
        "id": s.id,
        "name": s.name,
        "title": s.display_title(),
        "project": t.map(|r| r.project.as_str()).unwrap_or("default"),
        "phase": t.map(|r| r.phase.as_str()).unwrap_or("plan"),
        "model": s.tag(),
        "model_override": t.is_some_and(|r| r.model_override),
        "status": status,
        "messages": messages,
    }))
}

fn api_reply(id: &str, body: &[u8]) -> (u16, &'static str, Vec<u8>) {
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return json_err(400, "invalid json");
    };
    let text = v.get("text").and_then(Value::as_str).unwrap_or("").trim();
    if text.is_empty() {
        return json_err(400, "empty reply");
    }
    let mut sessions = session::load_sessions();
    let live = session::tmux_sessions();
    let Some(s) = sessions.iter_mut().find(|s| s.id == id) else {
        return json_err(404, "task not found");
    };
    s.refresh_state(&live);
    if !live.contains_key(&s.name) {
        s.origin = session::Origin::Resumed;
        let _ = session::spawn(s);
        session::save_session(s);
        std::thread::sleep(std::time::Duration::from_millis(800));
    }
    let name = s.name.clone();
    let text_owned = text.to_string();
    std::thread::spawn(move || {
        let _ = commands::send_to_session(&name, &text_owned);
    });
    json_ok(json!({ "ok": true }))
}

fn api_move_phase(id: &str, body: &[u8]) -> (u16, &'static str, Vec<u8>) {
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return json_err(400, "invalid json");
    };
    let Some(to_phase) = v.get("phase").and_then(Value::as_str).and_then(Phase::parse) else {
        return json_err(400, "invalid phase");
    };
    let mut db = Db::open_default();
    let tasks = db.load_tasks();
    let Some(task) = tasks.get(id).cloned() else {
        return json_err(404, "task not found");
    };
    let mut sessions = session::load_sessions();
    let Some(s) = sessions.iter_mut().find(|s| s.id == id) else {
        return json_err(404, "session not found");
    };
    let config = Config::load();
    let target = db.phase_target(to_phase).unwrap_or_else(|| switch::Target {
        backend: config.default_backend,
        model: config.model_for(config.default_backend),
    });
    let will_switch = !task.model_override && (target.backend != s.backend || target.model != s.model);
    let label = if will_switch {
        target.label()
    } else {
        switch::Target { backend: s.backend, model: s.model.clone() }.label()
    };
    if let Err(e) = db.move_phase(id, task.phase, to_phase, Some(&label)) {
        return json_err(500, &e.to_string());
    }
    if will_switch {
        let mut copy = s.clone_for_read();
        let name = copy.name.clone();
        std::thread::spawn(move || {
            if switch::switch(&mut copy, &target).is_ok() {
                let _ = Command::new("tmux")
                    .args(["kill-session", "-t", &name])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                let _ = std::fs::remove_file(paths::sessions_dir().join(format!("{name}.ready")));
                copy.state = SessionState::Initializing;
                let _ = session::spawn(&copy);
                session::save_session(&copy);
            }
        });
        return json_ok(json!({ "ok": true, "message": format!("Moved to {} · switching to {label}", to_phase.label()) }));
    }
    json_ok(json!({ "ok": true, "message": format!("Moved to {}", to_phase.label()) }))
}

fn api_move_project(id: &str, body: &[u8]) -> (u16, &'static str, Vec<u8>) {
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return json_err(400, "invalid json");
    };
    let proj = v.get("project").and_then(Value::as_str).unwrap_or("default");
    let db = Db::open_default();
    match db.move_project(id, proj) {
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
    let db = Db::open_default();
    match db.ensure_project(name) {
        Ok(p) => json_ok(json!({ "ok": true, "project": p })),
        Err(e) => json_err(500, &e.to_string()),
    }
}

fn api_ingest(body: &[u8]) -> (u16, &'static str, Vec<u8>) {
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return json_err(400, "invalid json");
    };
    let prompt = v.get("prompt").and_then(Value::as_str).unwrap_or("").trim();
    if prompt.is_empty() {
        return json_err(400, "empty prompt");
    }
    let active_proj = v.get("project").and_then(Value::as_str).filter(|p| !p.is_empty());
    let mut db = Db::open_default();
    let projects = db.list_projects();
    let config = Config::load();

    let (kind, phase, project, snap_note) = if classify::has_subq_key() {
        match classify::classify_prompt(prompt, &projects, active_proj, Phase::Plan) {
            Ok(c) => (
                c.kind,
                c.phase,
                c.project,
                format!("Snap → {} ({:.0}%)", c.kind.label(), c.kind_confidence * 100.0),
            ),
            Err(_) => (
                IngestKind::Feature,
                Phase::Plan,
                active_proj.unwrap_or("default").to_string(),
                "Feature".into(),
            ),
        }
    } else {
        (
            IngestKind::Feature,
            Phase::Plan,
            active_proj.unwrap_or("default").to_string(),
            "Feature".into(),
        )
    };

    let target = db.phase_target(phase).unwrap_or_else(|| switch::Target {
        backend: config.default_backend,
        model: config.model_for(config.default_backend),
    });
    let name = session::generate_name(prompt);
    let mut sess = Session::new(name.clone(), prompt.to_string(), String::new(), target.backend);
    sess.model = target.model.clone();

    let launch_dir = std::env::current_dir().unwrap_or_else(|_| paths::home());
    let detected = repo::detect_for_launch(&launch_dir);
    let need_worktree = kind != IngestKind::Qq;
    match (detected, need_worktree) {
        (Some(r), true) => match worktree::create_worktree(&r, &name) {
            Ok(wt) => {
                sess.worktree_path = wt.path.to_string_lossy().to_string();
                sess.repo_root = Some(r.root.to_string_lossy().to_string());
                sess.base_ref = Some(r.base_ref);
                sess.branch = Some(wt.branch);
            }
            Err(e) => return json_err(500, &format!("worktree failed: {e}")),
        },
        (Some(r), false) => sess.worktree_path = r.root.to_string_lossy().to_string(),
        (None, _) => sess.worktree_path = launch_dir.to_string_lossy().to_string(),
    }

    if let Err(e) = session::spawn(&sess) {
        return json_err(500, &format!("spawn failed: {e}"));
    }
    session::save_session(&sess);
    let label = target.label();
    let _ = db.create_task(&sess.id, &project, kind, phase, Some(&label));

    // Async Haiku 2-4 word title update.
    let sess_name = sess.name.clone();
    let prompt_owned = prompt.to_string();
    std::thread::spawn(move || {
        if let Some(title) = classify::short_title(&prompt_owned) {
            let path = paths::sessions_dir().join(&sess_name).join("state.json");
            if let Ok(raw) = std::fs::read_to_string(&path) {
                if let Ok(mut s) = serde_json::from_str::<Session>(&raw) {
                    if s.title.is_none() {
                        s.title = Some(title);
                        session::save_session(&s);
                    }
                }
            }
        }
    });

    json_ok(json!({
        "ok": true,
        "id": sess.id,
        "phase": phase.as_str(),
        "project": project,
        "message": format!("{snap_note} · {project} · {}", phase.label()),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_decode_handles_ids() {
        assert_eq!(percent_decode("abc-123"), "abc-123");
        assert_eq!(percent_decode("hello%20world"), "hello world");
    }

    #[test]
    fn serves_pwa_and_manifest() {
        let (st, ct, body) = route("GET", "/", b"");
        assert_eq!(st, 200);
        assert!(ct.contains("text/html"));
        assert!(String::from_utf8_lossy(&body).contains("orchestra"));

        let (st2, _, mbody) = route("GET", "/manifest.json", b"");
        assert_eq!(st2, 200);
        assert!(serde_json::from_slice::<Value>(&mbody).is_ok());
    }
}
