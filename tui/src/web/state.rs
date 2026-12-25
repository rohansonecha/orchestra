// web/state.rs — `GET /api/v2/state`: every project, task and chat.
//
// Every page asks for it, and events compare it about once a second, so one
// read serves all of them: `value` computes it at most once a second, or at
// once after `invalidate`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use super::{actions, auth, pane, Resp};
use crate::app::{self, PaneState};
use crate::config::Config;
use crate::db::{BoardRead, Db, Member, Mode, TaskRecord};
use crate::docs::DocStatus;
use crate::history;
use crate::lead;
use crate::phases::{target_spec, Phases};
use crate::serve;
use crate::session::{self, Backend, Session, SessionState};
use crate::switch::{self, Target};
use crate::task::Role;

const FRESH: Duration = Duration::from_secs(1);
/// Panes read at the same time.
const READERS: usize = 8;
/// Seconds before a transcript that was not found is looked for again.
const LOOK_AGAIN_SECS: u64 = 30;

pub fn get() -> Resp {
    Resp::json(&value())
}

/// Counts what changed the state; see `invalidate`.
static CHANGES: AtomicU64 = AtomicU64::new(0);

struct Kept {
    value: Value,
    at: Instant,
    /// `CHANGES` when the read started.
    changes: u64,
}

/// The next `value` is read afresh. Call it after a change, so the page that
/// made it sees it at once.
pub fn invalidate() {
    CHANGES.fetch_add(1, Ordering::SeqCst);
}

/// The body of `GET state`. The lock is held during a read: callers that come
/// meanwhile wait for it and take its result.
pub fn value() -> Value {
    static KEPT: Mutex<Option<Kept>> = Mutex::new(None);
    let mut kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    let changes = CHANGES.load(Ordering::SeqCst);
    if let Some(k) = kept
        .as_ref()
        .filter(|k| k.changes == changes && k.at.elapsed() < FRESH)
    {
        return k.value.clone();
    }
    let value = match read() {
        Ok(v) => v,
        // A busy database must not empty every open page.
        Err(e) => match kept.as_ref() {
            Some(k) => {
                eprintln!("state not read: {e}");
                k.value.clone()
            }
            None => json!({ "error": format!("The database is not available: {e}") }),
        },
    };
    *kept = Some(Kept {
        value: value.clone(),
        at: Instant::now(),
        changes,
    });
    value
}

/// What the state is made of.
struct Facts {
    board: BoardRead,
    project_modes: HashMap<String, Mode>,
    stuck: HashMap<String, Vec<(String, Role)>>,
    approvals: HashMap<(String, String), u64>,
    /// Newest first.
    sessions: Vec<Session>,
    /// By session id.
    seen: HashMap<String, Seen>,
    switches: HashMap<String, actions::Switch>,
    tasks_dir: PathBuf,
    artifacts: Vec<Value>,
}

fn read() -> rusqlite::Result<Value> {
    let db = Db::open(&crate::paths::db_file())?;
    let board = db.read_board()?;
    let live = session::tmux_sessions();
    let mut sessions = session::load_sessions_with(&live);
    let seen = look_at_all(&mut sessions, &live);
    let facts = Facts {
        project_modes: board
            .projects
            .iter()
            .map(|p| (p.clone(), db.project_mode(p)))
            .collect(),
        board,
        stuck: db.stuck_docs(),
        approvals: db.last_approvals(),
        sessions,
        seen,
        switches: actions::switches(),
        tasks_dir: crate::paths::tasks_dir(),
        artifacts: crate::artifact::list(&db),
    };
    let config = Config::load();
    let mut v = facts.json();
    v["user"] = json!(auth::owner());
    v["host"] = json!(host());
    v["pi_model"] = json!(pi_model());
    v["default_model"] = json!(target_spec(&switch::start_target(
        None, None, None, &config
    )));
    Ok(v)
}

/// The model a session on just "pi" starts with, as `provider/id` (only the id
/// when ORCHESTRA_MODEL names no provider); None when
/// that is not known. In the order the start line has (`Session::launch`).
fn pi_model() -> Option<String> {
    let file = std::fs::read_to_string(crate::paths::env_file()).unwrap_or_default();
    let env = crate::repo::env_file_entries(&file).into_iter().collect();
    let process = |name: &str| std::env::var(name).ok();
    pi_model_from(&env, &process, crate::commands::pi_settings_default)
}

fn pi_model_from(
    env: &BTreeMap<String, String>,
    process: &dyn Fn(&str) -> Option<String>,
    settings: impl Fn() -> Option<String>,
) -> Option<String> {
    let provider = env
        .get("ORCHESTRA_PROVIDER")
        .cloned()
        .or_else(|| process("ORCHESTRA_PROVIDER"));
    match crate::sail::orchestra_model(env, process) {
        Some(m) => Some(m),
        // A provider alone: pi takes that provider's own default.
        None if provider.is_some_and(|p| !p.is_empty()) => None,
        None => settings(),
    }
}

fn host() -> &'static str {
    static HOST: OnceLock<String> = OnceLock::new();
    HOST.get_or_init(|| {
        std::process::Command::new("hostname")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default()
    })
}

/// What a session does now.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Seen {
    status: &'static str,
    /// The question it is stopped at.
    prompt: Option<String>,
    /// The API error its last turn ended on, when it is failing.
    error: Option<String>,
    last_activity: u64,
}

/// `look` at every session, by id; the panes in parallel.
fn look_at_all(sessions: &mut [Session], live: &HashMap<String, bool>) -> HashMap<String, Seen> {
    if sessions.is_empty() {
        return HashMap::new();
    }
    // Live ones cost a tmux call each: deal all out in turn, so that they do
    // not end up with one reader (the newest sessions come first).
    let mut hands: Vec<Vec<&mut Session>> = (0..READERS).map(|_| Vec::new()).collect();
    let (running, stopped): (Vec<_>, Vec<_>) = sessions
        .iter_mut()
        .partition(|s| live.contains_key(&s.name));
    for (i, s) in running.into_iter().chain(stopped).enumerate() {
        hands[i % READERS].push(s);
    }
    std::thread::scope(|scope| {
        let readers: Vec<_> = hands
            .into_iter()
            .map(|hand| {
                scope.spawn(move || {
                    hand.into_iter()
                        .map(|s| (s.id.clone(), look(s, live)))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        readers
            .into_iter()
            .flat_map(|r| r.join().unwrap_or_default())
            .collect()
    })
}

fn look(s: &mut Session, live: &HashMap<String, bool>) -> Seen {
    s.refresh_state(live);
    let last_activity = last_activity(s);
    let (status, prompt) = if !live.contains_key(&s.name) {
        ("stopped", None)
    } else if s.state == SessionState::Initializing {
        ("starting", None)
    } else {
        pane_status(&app::pane_capture(&s.name, 12).unwrap_or_default())
    };
    // Only a session at rest: one that is retrying also has the error last.
    let error = (status == "ready").then(|| turn_error(s)).flatten();
    Seen {
        status: if error.is_some() { "failing" } else { status },
        prompt,
        error,
        last_activity,
    }
}

/// A running session's status from its screen, and the question on it.
fn pane_status(screen: &str) -> (&'static str, Option<String>) {
    match app::classify_pane(screen) {
        PaneState::Working => ("working", None),
        PaneState::Idle => ("ready", None),
        PaneState::Waiting => {
            let menu = app::extract_menu(screen).unwrap_or_default();
            ("waiting", Some(prompt_text(&menu)))
        }
    }
}

/// What the agent asks in `menu`, on one line: in Claude Code's question form
/// the question, without the form's tabs; else the prompt's name.
fn prompt_text(menu: &[String]) -> String {
    let lines: Vec<String> = menu.iter().map(|l| app::strip_marks(l)).collect();
    let question = lines
        .iter()
        .position(|l| pane::is_tabs(l))
        .map(|tabs| {
            lines[tabs + 1..]
                .iter()
                .map(|l| l.trim())
                .skip_while(|l| l.is_empty())
                // Up to the options, or the answers to review.
                .take_while(|l| {
                    !l.is_empty() && !l.starts_with(['❯', '●']) && pane::numbered(l).is_none()
                })
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|q| !q.is_empty());
    match question {
        Some(q) => app::prompt_name(&[q]),
        None => app::prompt_name(menu),
    }
}

/// The line on a task's card: its own agent's question as it is, a worker's
/// with who asks.
fn ask_line(role: Role, prompt: &str) -> String {
    match role {
        Role::Orchestrator => prompt.to_string(),
        _ => serve::ask_text(role, prompt),
    }
}

/// The line on a task's card for a session that is failing, like `ask_line`.
fn fail_line(role: Role, error: &str) -> String {
    match role {
        Role::Orchestrator => format!("failing: {error}"),
        _ => format!("{} failing: {error}", role.as_str()),
    }
}

/// When the conversation last grew, to the minute: to the second, the state
/// would change (and be sent to every page) all the time an agent works.
fn last_activity(s: &Session) -> u64 {
    let written = transcript(s)
        .and_then(|p| std::fs::metadata(p).ok()?.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    let at = written.max(s.last_activity).max(s.created_at);
    at - at % 60
}

/// Where a transcript was found, or when it was not.
type Found = Result<PathBuf, u64>;

/// `switch::native_transcript`, remembered: Codex's needs a walk through all
/// its files, and Claude Code's can need one through every project.
fn transcript(s: &Session) -> Option<PathBuf> {
    if s.backend == Backend::Pi {
        return switch::native_transcript(s);
    }
    static FOUND: Mutex<Option<HashMap<String, Found>>> = Mutex::new(None);
    let lock = || FOUND.lock().unwrap_or_else(|e| e.into_inner());
    let key = format!(
        "{} {} {}",
        s.backend.as_str(),
        s.id,
        s.external_id.as_deref().unwrap_or("")
    );
    let now = session::unix_now();
    match lock().get_or_insert_default().get(&key) {
        Some(Ok(p)) if p.exists() => return Some(p.clone()),
        Some(Err(at)) if now.saturating_sub(*at) < LOOK_AGAIN_SECS => return None,
        _ => {}
    }
    let found = switch::native_transcript(s);
    lock()
        .get_or_insert_default()
        .insert(key, found.clone().ok_or(now));
    found
}

/// What `turn_error` read: each transcript's error, and its mtime then.
type Errors = HashMap<PathBuf, (SystemTime, Option<String>)>;

/// The API error the session's last turn ended on; None when it ended well.
/// A transcript that did not change is read once.
pub(super) fn turn_error(s: &Session) -> Option<String> {
    static ERRORS: Mutex<Option<Errors>> = Mutex::new(None);
    let lock = || ERRORS.lock().unwrap_or_else(|e| e.into_inner());
    let path = transcript(s)?;
    let written = std::fs::metadata(&path).ok()?.modified().ok()?;
    if let Some((at, error)) = lock().get_or_insert_default().get(&path) {
        if *at == written {
            return error.clone();
        }
    }
    let error = history::turn_error(s.backend, &path);
    lock()
        .get_or_insert_default()
        .insert(path, (written, error.clone()));
    error
}

/// What the agent of a session costs on its Sailbox and how it is, for
/// sessions that run on one. Filled in by the task that adds remote sessions.
fn remote(_s: &Session) -> Value {
    Value::Null
}

/// The approval point Rohan answers when the task's current document waits
/// for him; None when it asks him something else: it is not ready, or the
/// task has passed that point.
fn open_gate(phases: &Phases, task: &TaskRecord, doc: Option<&DocStatus>) -> Option<&'static str> {
    let (_, point) = lead::current_doc(phases, task);
    let at = phases.index(&task.phase)?;
    let ahead = phases.all()[at + 1..]
        .iter()
        .any(|p| p.approval.is_some_and(|a| a.as_str() == point));
    (ahead && doc?.state == "ready").then_some(point)
}

impl Facts {
    fn json(&self) -> Value {
        let mut tasks: Vec<&TaskRecord> = self.board.tasks.values().collect();
        // Newest first, always in the same order.
        tasks.sort_by(|a, b| (b.created_at, &b.id).cmp(&(a.created_at, &a.id)));
        json!({
            "user": null,
            "host": null,
            "default_model": null,
            "pi_model": null,
            "phases": self.phases(),
            "projects": self.board.projects.iter().map(|p| self.project(p)).collect::<Vec<_>>(),
            "tasks": tasks.into_iter().filter_map(|t| self.task(t)).collect::<Vec<_>>(),
            "chats": self.sessions.iter().map(|s| self.chat(s)).collect::<Vec<_>>(),
            "artifacts": self.artifacts,
            "repos": self.repos(),
        })
    }

    /// The repositories of the projects and the sessions, those of the newest
    /// sessions first after the projects'. Only ones still there.
    fn repos(&self) -> Vec<&str> {
        let projects = self.board.leads.iter().map(|l| l.repo.as_str());
        let sessions = self.sessions.iter().filter_map(|s| s.repo_root.as_deref());
        let mut repos: Vec<&str> = Vec::new();
        for r in projects.chain(sessions) {
            if !r.is_empty() && !repos.contains(&r) {
                repos.push(r);
            }
        }
        repos.retain(|r| Path::new(r).join(".git").exists());
        repos
    }

    fn phases(&self) -> Vec<Value> {
        self.board
            .phases
            .all()
            .iter()
            .map(|p| {
                json!({
                    "key": p.key,
                    "label": p.label,
                    "hidden": p.hidden,
                    "gate": p.approval.map(|a| a.as_str()),
                    "worker": p.worker.map(Role::as_str),
                    "model": p.model.as_ref().map(target_spec),
                })
            })
            .collect()
    }

    fn session(&self, id: &str) -> Option<&Session> {
        self.sessions.iter().find(|s| s.id == id)
    }

    fn project(&self, name: &str) -> Value {
        let row = self.board.leads.iter().find(|l| l.project == name);
        let repo = row
            .map(|l| l.repo.clone())
            .filter(|r| !r.is_empty())
            .or_else(|| {
                lead::newest_repo(name, self.board.tasks.values(), |t| {
                    let orchestrator = self.members(&t.id).first()?.session_id.as_str();
                    self.session(orchestrator)?.repo_root.clone()
                })
            });
        json!({
            "name": name,
            "repo": repo,
            "mode": self.project_modes.get(name).copied().unwrap_or_default().as_str(),
            "lead": row.and_then(|l| self.session(&l.session_id)).map(|s| &s.id),
        })
    }

    /// The members of a task whose sessions exist, its orchestrator first.
    fn members(&self, task_id: &str) -> Vec<&Member> {
        let mut members: Vec<&Member> = self
            .board
            .members
            .values()
            .filter(|m| m.task_id == task_id && self.seen.contains_key(&m.session_id))
            .collect();
        members.sort_by_key(|m| {
            let worker = m.role != Role::Orchestrator;
            (worker, m.created_at, &m.session_id)
        });
        members
    }

    /// None for a task with no session left: there is nothing to show.
    fn task(&self, t: &TaskRecord) -> Option<Value> {
        let members = self.members(&t.id);
        let first = members.first()?;
        let title = self
            .session(&first.session_id)
            .filter(|_| first.role == Role::Orchestrator)
            .map_or_else(|| crate::task::short_id(&t.id), Session::display_title);
        let seen: Vec<(Role, &Seen)> = members
            .iter()
            .filter_map(|m| Some((m.role, self.seen.get(&m.session_id)?)))
            .collect();
        let statuses: Vec<&'static str> = seen.iter().map(|(_, s)| s.status).collect();
        let asks: Vec<String> = seen
            .iter()
            .filter_map(|(role, s)| Some(ask_line(*role, s.prompt.as_deref()?)))
            .collect();
        let errors: Vec<String> = seen
            .iter()
            .filter_map(|(role, s)| Some(fail_line(*role, s.error.as_deref()?)))
            .collect();
        let mode = if self.board.autopilot.contains(&t.id) {
            Mode::Autopilot
        } else {
            Mode::Loop
        };
        Some(json!({
            "id": t.id,
            "project": t.project,
            "kind": t.kind.as_str(),
            "title": title,
            "phase": self.board.phases.column_of(&t.phase),
            "parent_id": t.parent_id,
            "mode": mode.as_str(),
            "model": self.board.models.get(&t.id).map(target_spec),
            "status": serve::card_status(statuses[0], &statuses),
            "chats": members.iter().map(|m| &m.session_id).collect::<Vec<_>>(),
            "needs_rohan": needs_rohan(&self.board.phases, t, &self.tasks_dir.join(&t.id), &self.approvals),
            "asks": asks,
            "errors": errors,
            "stuck": self.stuck.get(&t.id).and_then(|v| crate::docwatch::stuck_text(v)),
            "docs": serve::docs_list(&self.tasks_dir.join(&t.id), &self.board.phases),
            "created_at": t.created_at,
            "updated_at": t.updated_at,
        }))
    }

    fn chat(&self, s: &Session) -> Value {
        let member = self.board.members.get(&s.id);
        let task = member.and_then(|m| self.board.tasks.get(&m.task_id));
        let lead = self.board.leads.iter().find(|l| l.session_id == s.id);
        let role = match (lead, member) {
            (Some(_), _) => "lead",
            (None, Some(m)) => m.role.as_str(),
            (None, None) => "session",
        };
        let target = Target {
            backend: s.backend,
            model: s.model.clone(),
        };
        let seen = self.seen.get(&s.id);
        let switch = self.switches.get(&s.id);
        json!({
            "id": s.id,
            "name": s.name,
            "title": s.display_title(),
            "role": role,
            "task_id": task.map(|t| &t.id),
            "project": lead.map(|l| &l.project).or(task.map(|t| &t.project)),
            "backend": s.backend.as_str(),
            "model": target_spec(&target),
            "model_label": model_label(&target),
            "status": seen.map_or("stopped", |s| s.status),
            "error": seen.and_then(|s| s.error.as_ref()),
            "switching": switch.filter(|w| w.error.is_none()).map(|w| &w.label),
            "switch_error": switch.and_then(|w| w.error.as_ref()),
            "last_activity": seen.map_or(s.created_at, |s| s.last_activity),
            "cwd": s.worktree_path,
            "remote": remote(s),
        })
    }
}

/// A task's `needs_rohan`: the document that waits for him, in `dir`, and the
/// approval point that answers it.
fn needs_rohan(
    phases: &Phases,
    task: &TaskRecord,
    dir: &Path,
    approvals: &HashMap<(String, String), u64>,
) -> Value {
    if phases.is_last(&task.phase) || !lead::needs_rohan_in(dir, phases, task, approvals) {
        return Value::Null;
    }
    let status = lead::current_doc_status_in(dir, phases, task);
    json!({
        "doc": lead::current_doc(phases, task).0,
        "gate": open_gate(phases, task, status.as_ref()),
    })
}

/// The approval point task `t` waits at now, if any.
pub(super) fn waiting_gate(db: &Db, t: &TaskRecord) -> Option<String> {
    let dir = crate::paths::task_dir(&t.id);
    needs_rohan(&db.phases(), t, &dir, &db.last_approvals())["gate"]
        .as_str()
        .map(str::to_string)
}

/// "opus" for `claude:opus`; the agent's name when it uses its own default.
pub(super) fn model_label(t: &Target) -> String {
    match &t.model {
        Some(m) => m.rsplit('/').next().unwrap_or(m).to_string(),
        None => t.label(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::IngestKind;

    fn named(name: &str) -> Session {
        let mut s = Session::new(
            name.into(),
            format!("{name} prompt\nsecret line"),
            "/w".into(),
            Backend::Claude,
        );
        s.model = Some("opus".into());
        s
    }

    fn facts(db: &Db, sessions: Vec<Session>, tasks_dir: &Path) -> Facts {
        let board = db.read_board().unwrap();
        let seen = |s: &Session| Seen {
            status: "ready",
            prompt: None,
            error: None,
            last_activity: s.created_at,
        };
        Facts {
            project_modes: HashMap::new(),
            board,
            stuck: db.stuck_docs(),
            approvals: db.last_approvals(),
            seen: sessions.iter().map(|s| (s.id.clone(), seen(s))).collect(),
            sessions,
            switches: HashMap::new(),
            tasks_dir: tasks_dir.into(),
            artifacts: Vec::new(),
        }
    }

    fn doc(dir: &Path, task: &str, file: &str, status: &str) {
        std::fs::create_dir_all(dir.join(task)).unwrap();
        let text = format!("> status: {status}; round: 1\n# T\n");
        std::fs::write(dir.join(task).join(file), text).unwrap();
    }

    #[test]
    fn repos_are_the_known_ones_that_are_still_there() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = |name: &str| tmp.path().join(name).to_string_lossy().to_string();
        for repo in ["a", "b"] {
            std::fs::create_dir_all(tmp.path().join(repo).join(".git")).unwrap();
        }
        std::fs::create_dir_all(tmp.path().join("plain")).unwrap();
        let db = Db::open_in_memory().unwrap();
        db.set_lead("web", "", &dir("b")).unwrap();
        db.set_lead("notes", "", &dir("plain")).unwrap();
        let sessions = ["gone", "a", "b", "a"].map(|r| {
            let mut s = named(r);
            s.repo_root = Some(dir(r));
            s
        });
        let f = facts(&db, sessions.into(), tmp.path());
        assert_eq!(f.json()["repos"], json!([dir("b"), dir("a")]));
    }

    #[test]
    fn the_model_behind_pi() {
        let model = |vars: &[(&str, &str)]| {
            let env = vars
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            pi_model_from(&env, &|_| None, || Some("sail/a/set".into()))
        };
        assert_eq!(model(&[]).unwrap(), "sail/a/set");
        let (provider, id) = (("ORCHESTRA_PROVIDER", "xai"), ("ORCHESTRA_MODEL", "g"));
        assert_eq!(model(&[provider, id]).unwrap(), "xai/g");
        assert_eq!(model(&[provider]), None);
    }

    #[test]
    fn a_task_and_its_chats() {
        let tmp = tempfile::tempdir().unwrap();
        let mut db = Db::open_in_memory().unwrap();
        let all = [named("orch"), named("impl"), named("lead"), named("other")];
        let ids: Vec<String> = all.iter().map(|s| s.id.clone()).collect();
        let t = db
            .create_task(&ids[0], "web", IngestKind::Feature, "plan", None)
            .unwrap();
        db.add_member(&t.id, &ids[1], Role::Implementer).unwrap();
        db.create_task("gone", "web", IngestKind::Feature, "plan", None)
            .unwrap();
        db.set_lead("web", &ids[2], "/repo").unwrap();
        doc(tmp.path(), &t.id, "plan.md", "ready; waiting_for: rohan");
        let mut f = facts(&db, all.into(), tmp.path());
        f.seen.insert(
            ids[1].clone(),
            Seen {
                status: "waiting",
                prompt: Some("Run it?".into()),
                error: None,
                last_activity: 0,
            },
        );
        let v = f.json();
        assert_eq!(v["projects"][0]["name"], "default");
        assert_eq!(v["projects"][0]["lead"], Value::Null);
        assert_eq!(
            v["projects"][1],
            json!({"name": "web", "repo": "/repo", "mode": "loop", "lead": ids[2]})
        );
        assert_eq!(v["tasks"].as_array().unwrap().len(), 1, "{v:#}");
        let task = &v["tasks"][0];
        assert_eq!(task["chats"], json!([ids[0], ids[1]]));
        assert_eq!(task["status"], "waiting");
        assert_eq!(task["asks"], json!(["implementer asks: Run it?"]));
        assert_eq!(task["needs_rohan"], json!({"doc": "plan", "gate": "plan"}));
        let roles: Vec<&str> = v["chats"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["orchestrator", "implementer", "lead", "session"]);
        assert_eq!(v["chats"][2]["project"], "web");
        assert_eq!(v["chats"][3]["project"], Value::Null);
        assert_eq!(v["chats"][0]["model"], "claude:opus");
        assert_eq!(v["chats"][0]["model_label"], "opus");
        assert!(!v.to_string().contains("secret line"));

        assert_eq!(task["errors"], json!([]));
        f.seen.insert(
            ids[1].clone(),
            Seen {
                status: "failing",
                prompt: None,
                error: Some("400: too long".into()),
                last_activity: 0,
            },
        );
        let v = f.json();
        let task = &v["tasks"][0];
        assert_eq!(task["status"], "failing");
        assert_eq!(task["asks"], json!([]));
        assert_eq!(
            task["errors"],
            json!(["implementer failing: 400: too long"])
        );
        assert_eq!(v["chats"][0]["error"], Value::Null);
        assert_eq!(v["chats"][1]["status"], "failing");
        assert_eq!(v["chats"][1]["error"], "400: too long");
        f.seen.get_mut(&ids[0]).unwrap().error = Some("529".into());
        assert_eq!(
            f.json()["tasks"][0]["errors"],
            json!(["failing: 529", "implementer failing: 400: too long"])
        );
    }

    #[test]
    fn a_question_is_not_an_approval() {
        let tmp = tempfile::tempdir().unwrap();
        let mut db = Db::open_in_memory().unwrap();
        let mut t = db
            .create_task("s", "default", IngestKind::Feature, "plan", None)
            .unwrap();
        let phases = db.phases();
        let mut needs = |phase: &str, file: &str, status: &str| {
            t.phase = phase.into();
            doc(tmp.path(), &t.id, file, status);
            needs_rohan(&phases, &t, &tmp.path().join(&t.id), &HashMap::new())
        };
        let ready = "ready; waiting_for: rohan";
        let asks = "blocked; waiting_for: rohan";
        assert_eq!(
            needs("plan", "plan.md", asks),
            json!({"doc": "plan", "gate": null})
        );
        // The plan was approved already.
        assert_eq!(
            needs("implementation", "plan.md", ready),
            json!({"doc": "plan", "gate": null})
        );
        assert_eq!(
            needs("review", "review.md", ready),
            json!({"doc": "review", "gate": "merge"})
        );
        assert_eq!(
            needs("plan", "plan.md", "ready; waiting_for: none"),
            Value::Null
        );
        assert_eq!(needs("done", "review.md", ready), Value::Null);
    }

    #[test]
    fn a_menu_is_a_question() {
        let screen = "work\n────────────────\n Bash command\n   rm -rf build\n Do you want to proceed?\n ❯ 1. Yes\n   2. No\n Esc to cancel · Tab to amend\n";
        let (status, prompt) = pane_status(screen);
        assert_eq!(status, "waiting");
        assert_eq!(prompt.unwrap(), "Bash command: rm -rf build");
        assert_eq!(pane_status("$ \n"), ("ready", None));
    }

    #[test]
    fn a_question_form_reads_as_its_question() {
        let ask = |form: &str| {
            let rule = "─".repeat(16);
            let screen = format!(
                "work\n{rule}\n{form}\n\n  ↑/↓ to navigate · enter to select · esc to cancel\n"
            );
            let (status, prompt) = pane_status(&screen);
            assert_eq!(status, "waiting", "{form}");
            prompt.unwrap()
        };
        assert_eq!(
            ask("  Ask · Bar color\n\n  Which color should the bar\n  have?\n  ❯ 1. Red\n    2. Blue"),
            "Which color should the bar have?"
        );
        assert_eq!(
            ask("  Ask  Color ✔   Toppings   Submit\n\n  Which toppings?\n    1. Ham\n  ❯ 2. Cheese"),
            "Which toppings?"
        );
        assert_eq!(
            ask("←  ☒ A  ☐ B  ✔ Submit  →\nPick one\n  1. X\n❯ 2. Y"),
            "Pick one"
        );
    }

    #[test]
    fn only_a_workers_question_says_who_asks() {
        assert_eq!(ask_line(Role::Orchestrator, "Which color?"), "Which color?");
        assert_eq!(
            ask_line(Role::Tester, "Which color?"),
            "tester asks: Which color?"
        );
    }
}
