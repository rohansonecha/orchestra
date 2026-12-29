// web/actions.rs — The requests of /api/v2 that change something, and the
// lists they need (models, documents). See docs/web-gui.md.
//
// Each request runs on its own thread, so a slow one (starting a task,
// asking pi for its models) holds up no other.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};

use super::{gate, spaces, state, Req, Resp};
use crate::artifact;
use crate::commands;
use crate::config::{self, Config};
use crate::db::{Db, Mode, TaskRecord, TaskRequest};
use crate::delete::{self, Deleted};
use crate::lead;
use crate::message::Message;
use crate::outbox;
use crate::repo;
use crate::serve;
use crate::session::{self, Backend, Session, StopReason};
use crate::spawn;
use crate::switch::{self, Target};
use crate::task::{self, ApprovalPoint, Caller};

/// How this module's changes are recorded.
const SOURCE: &str = "web GUI";
const ROHAN: Caller = Caller::Human(SOURCE);
/// How long a repeated `POST tasks` waits for the first one. The page gives
/// up after 60 s.
const START_WAIT: Duration = Duration::from_secs(8);
/// How long `GET models` waits for the first list from pi.
const MODELS_WAIT: Duration = Duration::from_secs(8);

type Answer = Result<Value, Resp>;

/// `parts`: the decoded path after /api/v2/.
pub fn route(req: &Req, parts: &[&str]) -> Resp {
    let answer = handle(req, parts).map_or_else(|refused| refused, |v| Resp::json(&v));
    if req.method != "GET" {
        state::invalidate();
    }
    answer
}

fn handle(req: &Req, parts: &[&str]) -> Answer {
    match (req.method.as_str(), parts) {
        ("POST", ["chats", id, "messages"]) => Err(serve::api_reply(id, &req.body).into()),
        ("POST", ["chats", id, "model"]) => switch_chat(id, &body(req)?),
        ("POST", ["chats", id, "rename"]) => rename_chat(id, &body(req)?),
        ("POST", ["chats", id, "stop"]) => stop_chat(id),
        ("POST", ["chats", id, "resume"]) => resume_chat(id),
        ("DELETE", ["chats", id]) => delete_chat(id, forced(req)),

        ("GET", ["models"]) => Ok(models()),
        ("PUT", ["default-model"]) => set_default_model(&body(req)?),
        ("PUT", ["phases", key, "model"]) => set_phase_model(&db()?, key, &body(req)?),

        ("POST", ["tasks"]) => create_task(&body(req)?),
        ("POST", ["tasks", id, "move"]) => {
            let v = body(req)?;
            let phase = text(&v, "phase")?.unwrap_or("");
            serve::move_card(&mut db()?, Some(id), phase, SOURCE).map_err(refuse)
        }
        ("POST", ["tasks", id, "approve"]) => approve(id, &body(req)?),
        ("POST", ["tasks", id, "mode"]) => set_task_mode(id, &body(req)?),
        ("POST", ["tasks", id, "model"]) => set_task_model(&db()?, id, &body(req)?),
        ("POST", ["tasks", id, "project"]) => move_to_project(&db()?, id, &body(req)?),
        ("DELETE", ["tasks", id]) => delete_task(id, forced(req)),
        ("GET", ["docs", id, key]) => Err(serve::api_doc(id, key).into()),

        ("POST", ["lead"]) => tell_lead(&body(req)?),
        ("POST", ["projects"]) => create_project(&db()?, &body(req)?),
        ("PUT", ["projects", name, "phases", key, "model"]) => {
            set_project_model(&db()?, name, key, &body(req)?)
        }
        ("PATCH", ["projects", name]) => change_project(&mut db()?, name, &body(req)?),
        ("DELETE", ["projects", name]) => delete_project(&mut db()?, name),

        ("POST", ["spaces"]) => add_space(&body(req)?),
        ("DELETE", ["spaces", id]) => spaces::remove(id)
            .map(|note| json!({ "ok": true, "note": note }))
            .map_err(refuse),

        ("POST", ["artifacts", id, "open"]) => artifact::open(&db()?, id).map_err(failed),
        ("DELETE", ["artifacts", id]) => artifact::delete(&db()?, id)
            .map(|()| json!({ "ok": true }))
            .map_err(failed),
        _ => Err(Resp::err(404, "not found")),
    }
}

// ---------------------------------------------------------------------------
// Reading a request
// ---------------------------------------------------------------------------

fn bad(why: impl AsRef<str>) -> Resp {
    Resp::err(400, why.as_ref())
}

fn failed(why: impl ToString) -> Resp {
    Resp::err(500, &why.to_string())
}

fn refuse((status, why): (u16, String)) -> Resp {
    Resp::err(status, &why)
}

fn db() -> Result<Db, Resp> {
    Db::open_default().map_err(failed)
}

fn body(req: &Req) -> Answer {
    let v = req.json()?;
    if !v.is_object() {
        return Err(bad("the body must be a JSON object"));
    }
    Ok(v)
}

fn forced(req: &Req) -> bool {
    req.query.get("force").is_some_and(|v| v == "1")
}

/// The text at `key`; None when it is missing or null.
fn text<'a>(v: &'a Value, key: &str) -> Result<Option<&'a str>, Resp> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.trim())),
        Some(_) => Err(bad(format!("{key} must be a text"))),
    }
}

/// The posted message and its id (see `serve::message_id`).
fn posted(v: &Value) -> Result<(String, Message), Resp> {
    let message = serve::posted_message(v);
    let message = serve::with_images(&crate::paths::uploads_dir(), message, v).map_err(bad)?;
    if message.is_empty() {
        return Err(bad("The message is empty."));
    }
    Ok((serve::message_id(v).map_err(bad)?, message))
}

fn mode_of(v: &Value) -> Result<Option<Mode>, Resp> {
    text(v, "mode")?
        .map(|m| Mode::parse(m).ok_or_else(|| bad(format!("unknown mode {m}"))))
        .transpose()
}

/// The model at `model`; None when it is missing or null. A pi model must be
/// one pi knows, which takes a second or two unless it is on the list already.
fn model_of(v: &Value) -> Result<Option<Target>, Resp> {
    let Some(spec) = text(v, "model")? else {
        return Ok(None);
    };
    let known = Target::parse(spec).filter(|t| {
        let list = models_cache();
        t.backend == Backend::Pi
            && list.pi.iter().flatten().any(|(provider, model, _)| {
                t.model.as_deref() == Some(&format!("{provider}/{model}"))
            })
    });
    match known {
        Some(t) => Ok(Some(t)),
        None => switch::resolve_target(spec).map(Some).map_err(bad),
    }
}

/// A directory Rohan typed, `~` included.
fn dir_of(typed: &str) -> PathBuf {
    match typed.strip_prefix('~') {
        Some("") => crate::paths::home(),
        Some(rest) if rest.starts_with('/') => crate::paths::home().join(&rest[1..]),
        _ => typed.into(),
    }
}

fn chat(id: &str) -> Result<Session, Resp> {
    Some(id)
        .filter(|id| serve::valid_task_id(id))
        .and_then(spawn::find_session)
        .filter(|s| s.id == id)
        .ok_or_else(|| Resp::err(404, "This chat no longer exists."))
}

fn task(db: &Db, id: &str) -> Result<TaskRecord, Resp> {
    db.task(id)
        .ok_or_else(|| Resp::err(404, "This task no longer exists."))
}

fn known_project(db: &Db, name: &str) -> Result<(), Resp> {
    if db.list_projects().iter().any(|p| p == name) {
        return Ok(());
    }
    Err(Resp::err(404, &format!("There is no project {name}.")))
}

fn add_space(v: &Value) -> Answer {
    let of = |key| text(v, key).map(Option::unwrap_or_default);
    let added = spaces::add(of("name")?, of("icon")?, of("address")?).map_err(refuse)?;
    // At once: the page opens it as soon as it has the answer.
    gate::adopt(added.space.port, added.listener);
    Ok(json!({
        "ok": true,
        "id": added.space.id,
        "port": added.space.port,
        "note": added.note,
    }))
}

// ---------------------------------------------------------------------------
// Chats
// ---------------------------------------------------------------------------

fn rename_chat(id: &str, v: &Value) -> Answer {
    let title = text(v, "title")?.ok_or_else(|| bad("title is missing"))?;
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut s = chat(id)?;
    if !session::update(&mut s, |s| s.set_title(&title)) {
        return Err(Resp::err(404, "The chat was deleted."));
    }
    Ok(json!({ "ok": true }))
}

fn stop_chat(id: &str) -> Answer {
    let mut s = chat(id)?;
    // The end of the switch would start it again.
    not_switching(id)?;
    if session::tmux_alive(&s.name) {
        session::stop(&mut s, StopReason::Command, 0);
    }
    Ok(json!({ "ok": true }))
}

fn resume_chat(id: &str) -> Answer {
    let mut s = chat(id)?;
    not_switching(id)?;
    let _delivery = commands::delivery_lock(&s.name);
    if !commands::agent_alive(&s.name) {
        session::resume(&mut s).map_err(|e| Resp::err(409, &e))?;
    }
    Ok(json!({ "ok": true }))
}

fn delete_chat(id: &str, force: bool) -> Answer {
    let s = chat(id)?;
    let db = db()?;
    if let Some(project) = db.lead_of_session(id) {
        not_switching(id)?;
        lead::forget(&db, &project).map_err(failed)?;
        return Ok(json!({
            "ok": true,
            "message": format!("Stopped and dropped the {project} orchestrator. The next message starts a new one."),
        }));
    }
    let all = session::load_sessions();
    let going = delete::with_workers(&db, &s, &all);
    may_delete(&going, force)?;
    let deleted = delete::delete_session(&db, &s, &all);
    Ok(deleted_answer(&s.display_title(), &deleted))
}

/// Refuses a delete that would lose work, unless it is forced.
fn may_delete(sessions: &[&Session], force: bool) -> Result<(), Resp> {
    for s in sessions {
        not_switching(&s.id)?;
    }
    match delete::unsaved_text(sessions).filter(|_| !force) {
        Some(lost) => Err(Resp::err(
            409,
            &format!("Deleting this loses work that is not merged: {lost}."),
        )),
        None => Ok(()),
    }
}

fn deleted_answer(title: &str, d: &Deleted) -> Value {
    let mut message = format!("Deleted “{title}”");
    match d.ids.len() {
        0 | 1 => {}
        2 => message.push_str(" and its worker"),
        n => message.push_str(&format!(" and its {} workers", n - 1)),
    }
    if !d.problems.is_empty() {
        message.push_str(&format!(" ({})", d.problems.join("; ")));
    }
    json!({ "ok": true, "message": message })
}

/// A chat's switch to another model: running, or failed with the reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Switch {
    /// What it switches to.
    pub label: String,
    /// It waits for a message that is being typed into the chat.
    pub waits: bool,
    /// Why it failed; kept until the next one.
    pub error: Option<String>,
}

/// The switches started here, by session id. The board of the TUI has its own.
static SWITCHES: Mutex<Option<HashMap<String, Switch>>> = Mutex::new(None);

fn with_switches<T>(f: impl FnOnce(&mut HashMap<String, Switch>) -> T) -> T {
    let mut all = SWITCHES.lock().unwrap_or_else(|e| e.into_inner());
    f(all.get_or_insert_default())
}

pub fn switches() -> HashMap<String, Switch> {
    with_switches(|all| all.clone())
}

fn not_switching(id: &str) -> Result<(), Resp> {
    match with_switches(|all| all.get(id).filter(|w| w.error.is_none()).cloned()) {
        Some(w) => Err(Resp::err(
            409,
            &format!(
                "This chat is switching to {}; try again in a moment.",
                w.label
            ),
        )),
        None => Ok(()),
    }
}

/// Take the one switch session `id` may have at a time.
fn begin_switch(id: &str, label: String) -> Result<(), Resp> {
    with_switches(|all| match all.get(id).filter(|w| w.error.is_none()) {
        Some(w) => Err(Resp::err(
            409,
            &format!("This chat is already switching to {}.", w.label),
        )),
        None => {
            let started = Switch {
                label,
                waits: false,
                error: None,
            };
            all.insert(id.into(), started);
            Ok(())
        }
    })
}

/// The switch of session `id` waits for a message.
fn set_waits(id: &str) {
    with_switches(|all| {
        if let Some(w) = all.get_mut(id) {
            w.waits = true;
        }
    });
    state::invalidate();
}

fn end_switch(id: &str, done: Result<(), String>) {
    with_switches(|all| match done {
        Ok(()) => {
            all.remove(id);
        }
        Err(e) => {
            if let Some(w) = all.get_mut(id) {
                w.error = Some(e);
            }
        }
    });
    state::invalidate();
}

fn switch_chat(id: &str, v: &Value) -> Answer {
    let target = model_of(v)?.ok_or_else(|| bad("model is missing"))?;
    chat(id)?; // An unknown id gets no lock file.
               // From before the session is read: the board may be switching it.
    let Some(lock) = switch::try_lock(id).map_err(failed)? else {
        not_switching(id)?;
        return Err(Resp::err(
            409,
            "This chat is already switching to another model.",
        ));
    };
    let s = chat(id)?;
    let label = target.label();
    if s.backend == target.backend && s.model == target.model {
        return Ok(json!({ "ok": true, "message": format!("Already on {label}.") }));
    }
    begin_switch(id, label.clone())?;
    let id = id.to_string();
    let work = crate::handover::work();
    std::thread::spawn(move || {
        let _work = work;
        let work = std::panic::AssertUnwindSafe(|| run_switch(s, &target));
        let done = std::panic::catch_unwind(work)
            .unwrap_or_else(|_| Err("orchestra crashed while switching".into()));
        // Free before the page hears that it is done, and may switch again.
        drop(lock);
        end_switch(&id, done);
    });
    Ok(json!({
        "ok": true,
        "message": format!("Switching to {label}. The chat keeps running until the switch is ready."),
    }))
}

/// Switch `s`, which keeps running until its new transcript is written, and
/// restart it.
fn run_switch(mut s: Session, target: &Target) -> Result<(), String> {
    let id = s.id.clone();
    match switch::switch_when_free(&mut s, target, || set_waits(&id)) {
        Ok(_) => Ok(()),
        Err(switch::SwitchError::Failed(e)) => Err(format!("Not switched: {e}")),
        Err(switch::SwitchError::Deleted) => Err("Not switched: the chat was deleted".into()),
        Err(switch::SwitchError::NotStarted { error, .. }) => {
            Err(format!("Switched, but the agent did not start: {error}"))
        }
    }
}

// ---------------------------------------------------------------------------
// Models
// ---------------------------------------------------------------------------

/// How old the list of pi's models may be before it is read again.
const MODELS_FRESH: Duration = Duration::from_secs(600);
/// The same after pi listed none: it may have failed to run.
const MODELS_RETRY: Duration = Duration::from_secs(60);

/// pi's models: `pi --list-models` takes seconds, so they are kept and read
/// again in the background.
struct Models {
    /// (provider, id, context); None before the first read.
    pi: Option<Vec<(String, String, String)>>,
    reading: bool,
    /// Read again after this, or when pi's models.json changes.
    until: Option<Instant>,
    file: Option<SystemTime>,
}

static MODELS: Mutex<Models> = Mutex::new(Models {
    pi: None,
    reading: false,
    until: None,
    file: None,
});
static MODELS_READ: Condvar = Condvar::new();

fn models_cache() -> MutexGuard<'static, Models> {
    MODELS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Read pi's models in the background when there is no list or it is old.
pub fn refresh_models() {
    let file = std::fs::metadata(config::pi_agent_dir().join("models.json"))
        .and_then(|m| m.modified())
        .ok();
    let mut m = models_cache();
    let fresh = m.until.is_some_and(|t| Instant::now() < t) && m.file == file;
    if m.reading || fresh {
        return;
    }
    m.reading = true;
    m.file = file;
    std::thread::spawn(|| {
        let new = std::panic::catch_unwind(config::pi_models_table).unwrap_or_default();
        let mut m = models_cache();
        let keep = if new.is_empty() {
            MODELS_RETRY
        } else {
            MODELS_FRESH
        };
        m.until = Some(Instant::now() + keep);
        if !new.is_empty() || m.pi.is_none() {
            m.pi = Some(new);
        }
        m.reading = false;
        MODELS_READ.notify_all();
    });
}

fn models() -> Value {
    refresh_models();
    let (m, _) = MODELS_READ
        .wait_timeout_while(models_cache(), MODELS_WAIT, |m| m.pi.is_none())
        .unwrap_or_else(|e| e.into_inner());
    let mut v = models_json(m.pi.as_deref().unwrap_or_default());
    v["loading"] = json!(m.pi.is_none());
    v
}

fn models_json(pi: &[(String, String, String)]) -> Value {
    let options = crate::app::model_options(pi);
    let groups: Vec<Value> = [Backend::Claude, Backend::Codex, Backend::Pi]
        .into_iter()
        .map(|backend| {
            let models: Vec<Value> = options
                .iter()
                .filter(|o| o.target.backend == backend)
                .map(|o| {
                    let label = match &o.target.model {
                        Some(_) => state::model_label(&o.target),
                        None => "Default".into(),
                    };
                    json!({
                        "spec": crate::phases::target_spec(&o.target),
                        "label": label,
                        "note": o.desc,
                    })
                })
                .collect();
            let agent = Target {
                backend,
                model: None,
            };
            json!({ "backend": backend.as_str(), "label": agent.label(), "models": models })
        })
        .collect();
    json!({ "groups": groups })
}

fn set_default_model(v: &Value) -> Answer {
    let target = model_of(v)?.ok_or_else(|| bad("model is missing"))?;
    Config::default()
        .try_update(|c| {
            c.default_backend = target.backend;
            c.set_model(target.backend, target.model);
        })
        .map_err(|e| bad(&e))?;
    Ok(json!({ "ok": true }))
}

fn set_phase_model(db: &Db, key: &str, v: &Value) -> Answer {
    let model = model_of(v)?;
    let mut phase = db
        .phases()
        .get(key)
        .cloned()
        .ok_or_else(|| Resp::err(404, &format!("There is no phase {key}.")))?;
    phase.model = model;
    db.update_phase(&phase).map_err(failed)?;
    Ok(json!({ "ok": true }))
}

/// A project's own model for a phase; null: the phase's again.
fn set_project_model(db: &Db, project: &str, key: &str, v: &Value) -> Answer {
    if v.get("model").is_none() {
        return Err(bad("model is missing"));
    }
    known_project(db, project)?;
    if db.phases().get(key).is_none() {
        return Err(Resp::err(404, &format!("There is no phase {key}.")));
    }
    let model = model_of(v)?;
    db.set_project_model(project, key, model.as_ref())
        .map_err(failed)?;
    Ok(json!({ "ok": true }))
}

// ---------------------------------------------------------------------------
// Tasks
// ---------------------------------------------------------------------------

/// `POST tasks`, safe to repeat with the same msg_id: the second one answers
/// what the first one started.
fn create_task(v: &Value) -> Answer {
    let (id, message) = posted(v)?;
    let mut db = db()?;
    let deadline = Instant::now() + START_WAIT;
    loop {
        match db.claim_task_request(&id).map_err(failed)? {
            TaskRequest::New => break,
            TaskRequest::Started(session) => return started(&db, &session),
            TaskRequest::Starting if Instant::now() >= deadline => {
                return Err(Resp::err(
                    409,
                    "The task is still starting; press send again in a moment.",
                ))
            }
            TaskRequest::Starting => std::thread::sleep(Duration::from_millis(250)),
        }
    }
    let new = start_task(&mut db, v, &message);
    let session = new.as_ref().ok().map(|s| s.id.as_str());
    if let Err(e) = db.end_task_request(&id, session) {
        eprintln!("task request {id}: {e}");
    }
    started(&db, &new?.id)
}

fn started(db: &Db, session_id: &str) -> Answer {
    let (t, _) = db
        .task_for_session(session_id)
        .ok_or_else(|| Resp::err(409, "This task was started and deleted since."))?;
    Ok(json!({ "ok": true, "task_id": t.id, "chat_id": session_id }))
}

fn start_task(db: &mut Db, v: &Value, message: &Message) -> Result<Session, Resp> {
    let request = task_request(db, v, message)?;
    if repo::first_repo(&request.repo_dirs).is_none() {
        return Err(bad(format!(
            "Project {} has no git repository. Set one in its settings, or choose one for this task.",
            request.project
        )));
    }
    spawn::create(db, &request)
        .map(|(s, _)| s)
        .map_err(|e| failed(format!("The task did not start: {e}")))
}

/// What to start for a `POST tasks` body.
fn task_request(db: &Db, v: &Value, message: &Message) -> Result<spawn::Request, Resp> {
    let project = text(v, "project")?
        .filter(|p| !p.is_empty())
        .unwrap_or("default");
    known_project(db, project)?;
    let phases = db.phases();
    let phase = match text(v, "phase")? {
        Some(word) => phases
            .find(word)
            .ok_or_else(|| bad(format!("unknown phase {word}")))?,
        None => phases.for_kind(crate::classify::IngestKind::Feature),
    };
    let repo_dirs = match text(v, "repo")?.filter(|r| !r.is_empty()) {
        Some(typed) => {
            let dir = lead::repo_dir(&dir_of(typed)).map_err(bad)?;
            if !repo::is_inside_repo(dir.as_ref()) {
                return Err(bad(format!("{dir} is not inside a git repository.")));
            }
            vec![dir.into()]
        }
        // Not the directory the server runs in: it says nothing about the task.
        None => spawn::repo_candidates(None, None, project, lead::known_repo(db, project), None),
    };
    let mode = mode_of(v)?;
    Ok(spawn::Request {
        prompt: message.plain(),
        project: project.into(),
        kind: phases.default_kind(&phase.key),
        phase: phase.key.clone(),
        parent_id: None,
        spawned_from: None,
        repo_dirs,
        no_repo: None,
        title: text(v, "title")?
            .filter(|t| !t.is_empty())
            .map(String::from),
        mode,
        said: mode.map(|_| format!("set by Rohan in the {SOURCE}")),
        model: model_of(v)?,
    })
}

/// What Rohan's button says to the task's orchestrator.
fn approval_text(gate: ApprovalPoint) -> &'static str {
    match gate {
        ApprovalPoint::Plan => "Approved: go ahead with the plan.",
        ApprovalPoint::Merge => "Approved: merge it.",
    }
}

/// Send the approval like a reply typed in the page: the outbox records it as
/// Rohan's words, which `orchestra task approve --said` checks.
fn approve(id: &str, v: &Value) -> Answer {
    let gate = text(v, "gate")?
        .and_then(ApprovalPoint::parse)
        .ok_or_else(|| bad("gate must be plan or merge"))?;
    let msg_id = serve::message_id(v).map_err(bad)?;
    let db = db()?;
    let t = task(&db, id)?;
    // The page may be old: "merge it" must not answer another question.
    if state::waiting_gate(&db, &t).as_deref() != Some(gate.as_str()) {
        return Err(Resp::err(
            409,
            &format!(
                "The task does not wait for a {} approval now.",
                gate.as_str()
            ),
        ));
    }
    let orchestrator = db
        .orchestrator_of(id)
        .filter(|s| chat(s).is_ok())
        .ok_or_else(|| Resp::err(409, "The task's orchestrator is gone."))?;
    let message = Message::typed(approval_text(gate));
    serve::send_from_outbox(&msg_id, &orchestrator, &message).map_err(failed)?;
    Ok(json!({ "ok": true }))
}

fn set_task_mode(id: &str, v: &Value) -> Answer {
    let mode = mode_of(v)?.ok_or_else(|| bad("mode is missing"))?;
    let db = db()?;
    task(&db, id)?;
    let (message, notice) = task::set_mode(&db, id, mode, None, &ROHAN).map_err(failed)?;
    if let Some(n) = notice {
        outbox::notify_on_thread(n);
    }
    Ok(json!({ "ok": true, "message": message }))
}

fn set_task_model(db: &Db, id: &str, v: &Value) -> Answer {
    if v.get("model").is_none() {
        return Err(bad("model is missing"));
    }
    let model = model_of(v)?;
    task(db, id)?;
    let message = task::set_model(db, id, model, &ROHAN).map_err(failed)?;
    Ok(json!({ "ok": true, "message": message }))
}

fn move_to_project(db: &Db, id: &str, v: &Value) -> Answer {
    let project = text(v, "project")?.ok_or_else(|| bad("project is missing"))?;
    task(db, id)?;
    known_project(db, project)?;
    db.move_project(id, project).map_err(failed)?;
    Ok(json!({ "ok": true }))
}

fn delete_task(id: &str, force: bool) -> Answer {
    let db = db()?;
    task(&db, id)?;
    let all = session::load_sessions();
    let going = delete::task_sessions(&db, id, &all);
    may_delete(&going, force)?;
    let title = db
        .orchestrator_of(id)
        .and_then(|o| going.iter().find(|s| s.id == o))
        .map_or_else(|| task::short_id(id), |s| s.display_title());
    let deleted = delete::delete_task(&db, id, &all).map_err(failed)?;
    Ok(deleted_answer(&title, &deleted))
}

// ---------------------------------------------------------------------------
// Projects
// ---------------------------------------------------------------------------

fn tell_lead(v: &Value) -> Answer {
    let (id, message) = posted(v)?;
    let project = text(v, "project")?
        .filter(|p| !p.is_empty())
        .unwrap_or("default");
    let mut db = db()?;
    known_project(&db, project)?;
    let told = serve::tell_lead(&mut db, &id, &message, project).map_err(refuse)?;
    let chat = told
        .session_id
        .or_else(|| lead::session(&db, project).map(|s| s.id));
    Ok(json!({ "ok": true, "chat_id": chat, "started": told.started }))
}

fn repo_of(v: &Value) -> Result<Option<String>, Resp> {
    match text(v, "repo")? {
        None => Ok(None),
        Some("") => Ok(Some(String::new())),
        Some(typed) => lead::repo_dir(&dir_of(typed)).map(Some).map_err(bad),
    }
}

fn create_project(db: &Db, v: &Value) -> Answer {
    let name = lead::check_project_name(text(v, "name")?.unwrap_or("")).map_err(bad)?;
    let repo = repo_of(v)?.filter(|r| !r.is_empty());
    lead::create_project(db, &name, repo.as_deref()).map_err(|e| Resp::err(409, &e))?;
    Ok(json!({ "ok": true, "name": name }))
}

/// Everything is checked before anything changes; the rename comes last,
/// since it is the one that can still be refused.
fn change_project(db: &mut Db, project: &str, v: &Value) -> Answer {
    known_project(db, project)?;
    let name = text(v, "name")?
        .map(lead::check_project_name)
        .transpose()
        .map_err(bad)?
        .filter(|n| n != project);
    let (repo, mode) = (repo_of(v)?, mode_of(v)?);
    if let Some(mode) = mode {
        db.set_project_mode(project, mode).map_err(failed)?;
    }
    if let Some(repo) = repo {
        lead::set_repo(db, project, &repo).map_err(failed)?;
    }
    let Some(name) = name else {
        return Ok(json!({ "ok": true, "name": project }));
    };
    let renamed =
        lead::rename_project(db, project, &name, false).map_err(|e| Resp::err(409, &e))?;
    if let Some(n) = lead::rename_notice(project, &renamed) {
        outbox::notify_on_thread(n);
    }
    Ok(json!({ "ok": true, "name": renamed.name }))
}

fn delete_project(db: &mut Db, name: &str) -> Answer {
    known_project(db, name)?;
    let moved = lead::delete_project(db, name).map_err(|e| Resp::err(409, &e))?;
    let message = match moved {
        0 => format!("Deleted project {name}."),
        n => format!("Deleted project {name}; its {n} finished task(s) are in default now."),
    };
    Ok(json!({ "ok": true, "message": message }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::IngestKind;

    fn status<T>(r: Result<T, Resp>) -> u16 {
        r.err().map_or(200, |e| e.status)
    }

    fn error<T>(r: Result<T, Resp>) -> String {
        let e = r.err().expect("refused");
        let v: Value = serde_json::from_slice(&e.body).unwrap();
        v["error"].as_str().unwrap().to_string()
    }

    fn request(method: &str, body: &str) -> Req {
        Req {
            method: method.into(),
            path: String::new(),
            query: HashMap::new(),
            headers: HashMap::new(),
            body: body.into(),
            peer: [127, 0, 0, 1].into(),
        }
    }

    #[test]
    fn unknown_requests_and_bodies_are_refused() {
        assert_eq!(route(&request("POST", ""), &["no"]).status, 404);
        assert_eq!(route(&request("GET", ""), &["tasks"]).status, 404);
        for body in ["[]", "\"x\"", "{"] {
            assert_eq!(route(&request("POST", body), &["tasks"]).status, 400);
        }
        // No chat id names a path.
        for id in ["", "..", "../x", "no-such-chat"] {
            assert_eq!(status(chat(id)), 404, "{id}");
        }
        assert!(text(&json!({"a": 1}), "a").is_err());
        assert_eq!(text(&json!({"a": null}), "a").ok(), Some(None));
        assert_eq!(text(&json!({"a": " x "}), "a").ok(), Some(Some("x")));
    }

    #[test]
    fn a_typed_directory_may_start_with_the_home() {
        assert_eq!(dir_of("~"), crate::paths::home());
        assert_eq!(dir_of("~/a/b"), crate::paths::home().join("a/b"));
        assert_eq!(dir_of("~x"), PathBuf::from("~x"));
        assert_eq!(dir_of("/a"), PathBuf::from("/a"));
    }

    #[test]
    fn models_are_grouped_by_agent() {
        let v = models_json(&[("sail".into(), "zai/GLM".into(), "1M".into())]);
        let groups = v["groups"].as_array().unwrap();
        let names: Vec<_> = groups.iter().map(|g| g["backend"].clone()).collect();
        assert_eq!(names, ["claude", "codex", "pi"]);
        let specs: Vec<_> = groups[0]["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["spec"].clone())
            .collect();
        assert_eq!(
            specs,
            ["claude", "claude:opus", "claude:sonnet", "claude:haiku"]
        );
        assert_eq!(groups[0]["models"][0]["label"], "Default");
        assert_eq!(
            groups[2]["models"],
            json!([{"spec": "pi:sail/zai/GLM", "label": "GLM", "note": "sail · 1M context"}])
        );
        assert_eq!(models_json(&[])["groups"][2]["models"][0]["spec"], "pi");
    }

    #[test]
    fn models_are_checked() {
        let of = |v: Value| model_of(&v);
        assert_eq!(of(json!({})).ok(), Some(None));
        assert_eq!(of(json!({"model": null})).ok(), Some(None));
        assert_eq!(
            of(json!({"model": "claude:opus"})).ok().flatten(),
            Target::parse("claude:opus")
        );
        assert_eq!(status(of(json!({"model": "gpt:x"}))), 400);
        assert_eq!(status(of(json!({"model": ""}))), 400);
    }

    #[test]
    fn a_chat_switches_once_at_a_time() {
        let id = "actions-switch-test";
        assert!(begin_switch(id, "A".into()).is_ok());
        assert!(error(begin_switch(id, "B".into())).contains("already switching to A"));
        assert_eq!(status(not_switching(id)), 409);
        end_switch(id, Err("no".into()));
        assert_eq!(switches()[id].error.as_deref(), Some("no"));
        assert_eq!(status(not_switching(id)), 200);
        assert!(begin_switch(id, "B".into()).is_ok());
        assert_eq!(switches()[id].error, None);
        end_switch(id, Ok(()));
        assert!(!switches().contains_key(id));
    }

    #[test]
    fn a_tasks_request_is_read() {
        let db = Db::open_in_memory().unwrap();
        db.set_lead("default", "", "/no/repo").unwrap();
        let read = |v: Value| task_request(&db, &v, &Message::typed("fix it"));
        let r = read(json!({})).ok().unwrap();
        assert_eq!((r.prompt.as_str(), r.phase.as_str()), ("fix it", "plan"));
        assert_eq!((r.kind, r.mode), (IngestKind::Feature, None));
        assert_eq!(r.repo_dirs, [PathBuf::from("/no/repo")]);
        let r = read(
            json!({"phase": "investigate", "mode": "autopilot", "title": "T", "model": "codex"}),
        )
        .ok()
        .unwrap();
        assert_eq!((r.kind, r.mode), (IngestKind::Bug, Some(Mode::Autopilot)));
        assert_eq!(r.title.as_deref(), Some("T"));
        assert_eq!(r.model, Target::parse("codex"));
        for (v, want) in [
            (json!({"project": "gone"}), 404),
            (json!({"phase": "later"}), 400),
            (json!({"mode": "fast"}), 400),
            (json!({"repo": "/"}), 400),
            (json!({"repo": "/no/such/dir"}), 400),
        ] {
            assert_eq!(status(read(v.clone())), want, "{v}");
        }
    }

    #[test]
    fn projects_are_changed() {
        let mut db = Db::open_in_memory().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let dir = std::fs::canonicalize(tmp.path()).unwrap();
        let v = json!({"name": "web", "repo": dir});
        assert_eq!(status(create_project(&db, &v)), 200);
        assert_eq!(status(create_project(&db, &v)), 409);
        assert_eq!(status(create_project(&db, &json!({"name": "a/b"}))), 400);
        assert_eq!(db.lead("web").unwrap().repo, dir.to_string_lossy());
        // Nothing changes when one part is wrong.
        let v = json!({"mode": "autopilot", "repo": "/no/such/dir"});
        assert_eq!(status(change_project(&mut db, "web", &v)), 400);
        assert_eq!(db.project_mode("web"), Mode::Loop);
        let v = json!({"mode": "autopilot", "repo": ""});
        assert_eq!(status(change_project(&mut db, "web", &v)), 200);
        assert_eq!(db.project_mode("web"), Mode::Autopilot);
        assert_eq!(db.lead("web").unwrap().repo, "");
        let v = json!({"name": "site"});
        assert_eq!(status(change_project(&mut db, "gone", &v)), 404);
        assert_eq!(status(change_project(&mut db, "default", &v)), 409);
        let answer = change_project(&mut db, "web", &v).ok().unwrap();
        assert_eq!(answer["name"], "site");
        assert_eq!(db.project_mode("site"), Mode::Autopilot);
        db.create_task("s", "site", IngestKind::Feature, "plan", None)
            .unwrap();
        assert!(error(delete_project(&mut db, "site")).contains("1 open task"));
    }

    #[test]
    fn a_project_has_its_own_phase_model() {
        let db = Db::open_in_memory().unwrap();
        db.ensure_project("web").unwrap();
        let set = |project: &str, phase: &str, v: Value| {
            status(set_project_model(&db, project, phase, &v))
        };
        let haiku = json!({"model": "claude:haiku"});
        assert_eq!(set("web", "plan", haiku.clone()), 200);
        assert_eq!(
            db.phase_target("web", "plan"),
            Target::parse("claude:haiku")
        );
        assert_eq!(db.phase_target("default", "plan"), None);
        assert_eq!(set("web", "plan", json!({})), 400);
        assert_eq!(set("web", "plan", json!({"model": "gpt:x"})), 400);
        assert_eq!(set("gone", "plan", haiku.clone()), 404);
        assert_eq!(set("web", "gone", haiku), 404);
        assert_eq!(db.project_models()["web"].len(), 1);
        assert_eq!(set("web", "plan", json!({"model": null})), 200);
        assert!(db.project_models().is_empty());
    }

    #[test]
    fn a_task_changes_model_and_project() {
        let mut db = Db::open_in_memory().unwrap();
        let t = db
            .create_task("s", "default", IngestKind::Feature, "plan", None)
            .unwrap();
        let model = |v: Value| status(set_task_model(&db, &t.id, &v));
        assert_eq!(model(json!({"model": "claude:haiku"})), 200);
        assert_eq!(db.task_target(&t.id), Target::parse("claude:haiku"));
        assert_eq!(model(json!({})), 400);
        assert_eq!(model(json!({"model": null})), 200);
        assert_eq!(db.task_target(&t.id), None);
        let to = |p: &str| status(move_to_project(&db, &t.id, &json!({ "project": p })));
        assert_eq!(to("web"), 404);
        db.ensure_project("web").unwrap();
        assert_eq!(to("web"), 200);
        assert_eq!(db.task(&t.id).unwrap().project, "web");
        let v = json!({"model": "codex"});
        assert_eq!(status(set_phase_model(&db, "nope", &v)), 404);
        assert_eq!(status(set_phase_model(&db, "plan", &v)), 200);
        assert_eq!(db.phase_target("default", "plan"), Target::parse("codex"));
        let v = json!({"model": null});
        assert_eq!(status(set_phase_model(&db, "plan", &v)), 200);
        assert_eq!(db.phase_target("default", "plan"), None);
    }
}
