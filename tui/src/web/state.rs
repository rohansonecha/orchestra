// web/state.rs — `GET /api/v2/state`: every project, task and chat.
//
// Every page asks for it, and events compare it about once a second, so one
// read serves all of them: `value` computes it at most once a second, or at
// once after `invalidate`.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashMap};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde::{Serialize, Serializer};
use serde_json::{json, Value};

use super::{actions, auth, pane, Resp};
use crate::app::{self, PaneState};
use crate::config::Config;
use crate::db::{BoardRead, Db, Member, Mode, TaskRecord};
use crate::docs::DocStatus;
use crate::lead;
use crate::phases::{target_spec, Phases};
use crate::question::{self, Ask};
use crate::serve;
use crate::session::{self, ClaudeProc, Session, SessionState};
use crate::switch::{self, Target};
use crate::task::Role;

const FRESH: Duration = Duration::from_secs(1);
/// Panes read at the same time.
const READERS: usize = 8;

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
    /// The questions that orchestrators asked Rohan, by session id.
    asks: HashMap<String, Ask>,
    /// Newest first.
    sessions: Vec<Session>,
    /// By session id.
    seen: HashMap<String, Seen>,
    switches: HashMap<String, actions::Switch>,
    tasks_dir: PathBuf,
    artifacts: Vec<Value>,
}

/// Something that waits for Rohan: an entry of "Needs you".
#[derive(Debug, Clone, Serialize)]
pub struct Need {
    /// The task's id, or the chat's when it is in no task.
    pub id: String,
    pub title: String,
    pub why: String,
    /// approve | answer | stuck
    pub kind: &'static str,
    pub task_id: Option<String>,
    pub chat_id: Option<String>,
    /// Whether it sends a notification (push/).
    pub push: bool,
    /// Names its notification.
    pub tag: String,
    /// The same as long as it is the same thing that waits.
    #[serde(skip)]
    pub key: String,
    /// `why` for a notification, which can be read on a locked phone: never
    /// words of a prompt or a question.
    #[serde(skip)]
    pub short: &'static str,
    /// It ends by itself soon: a prompt with a countdown.
    #[serde(skip)]
    pub urgent: bool,
    /// What else its orchestrator waits with, that notifies as well: it comes
    /// up when this is answered. The page gets the tags.
    #[serde(serialize_with = "tags")]
    pub behind: Vec<Need>,
}

fn tags<S: Serializer>(needs: &[Need], to: S) -> Result<S::Ok, S::Error> {
    to.collect_seq(needs.iter().map(|n| &n.tag))
}

/// What `Facts` finds out about a need; `Facts::needs` adds whose it is.
struct Why {
    why: String,
    kind: &'static str,
    chat: Option<String>,
    push: bool,
    key: String,
    short: &'static str,
    urgent: bool,
}

impl Why {
    /// Something that waits for Rohan without a notification.
    fn quiet(id: &str, why: String, kind: &'static str, chat: &str) -> Self {
        Why {
            why,
            kind,
            chat: Some(chat.into()),
            push: false,
            key: format!("other:{id}"),
            short: "",
            urgent: false,
        }
    }

    fn need(self, id: &str, title: String, task_id: Option<&str>) -> Need {
        Need {
            id: id.into(),
            title,
            why: self.why,
            kind: self.kind,
            task_id: task_id.map(str::to_string),
            chat_id: self.chat,
            push: self.push,
            tag: format!("need-{}", hash(&self.key)),
            key: self.key,
            short: self.short,
            urgent: self.urgent,
            behind: Vec::new(),
        }
    }

    /// The need of `all`, the one that is shown first.
    fn first(all: Vec<Why>, id: &str, title: &str, task_id: Option<&str>) -> Option<Need> {
        let mut needs = all.into_iter().map(|w| w.need(id, title.into(), task_id));
        let mut shown = needs.next()?;
        shown.behind = needs.filter(|n| n.push).collect();
        Some(shown)
    }
}

const ASKS: &str = "Asks a question";
const HAS_QUESTION: &str = "Has a question for you";

fn hash(text: &str) -> String {
    let mut h = DefaultHasher::new();
    text.hash(&mut h);
    format!("{:016x}", h.finish())
}

/// What waits for Rohan now, read afresh.
pub fn needs_now(db: &Db) -> rusqlite::Result<Vec<Need>> {
    Ok(facts(db)?.needs())
}

fn facts(db: &Db) -> rusqlite::Result<Facts> {
    let board = db.read_board()?;
    let live = session::tmux_sessions();
    let mut sessions = session::load_sessions_with(&live);
    let seen = look_at_all(&mut sessions, &live);
    Ok(Facts {
        project_modes: board
            .projects
            .iter()
            .map(|p| (p.clone(), db.project_mode(p)))
            .collect(),
        board,
        stuck: db.stuck_docs(),
        approvals: db.last_approvals(),
        asks: question::open(db, &sessions)?,
        sessions,
        seen,
        switches: actions::switches(),
        tasks_dir: crate::paths::tasks_dir(),
        artifacts: crate::artifact::list(db),
    })
}

fn read() -> rusqlite::Result<Value> {
    let db = Db::open(&crate::paths::db_file())?;
    let facts = facts(&db)?;
    let config = Config::load();
    let mut v = facts.json();
    v["user"] = json!(auth::owner());
    v["spaces"] = super::spaces::json();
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
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Seen {
    status: &'static str,
    /// The question it is stopped at.
    prompt: Option<Prompt>,
    /// The API error its last turn ended on, when it is failing.
    error: Option<String>,
    last_activity: u64,
}

/// A question or permission prompt on a session's screen.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Prompt {
    /// What it asks, on one line.
    text: String,
    /// Tells it from another prompt, also one with the same `text`.
    id: String,
    /// It is a question form, not a permission or another menu.
    form: bool,
    /// The agent answers it itself when its countdown ends.
    urgent: bool,
}

/// `look` at every session, by id; the panes in parallel.
fn look_at_all(sessions: &mut [Session], live: &HashMap<String, bool>) -> HashMap<String, Seen> {
    if sessions.is_empty() {
        return HashMap::new();
    }
    // Read once for all of them.
    let procs = &session::claude_procs();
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
                        .map(|s| (s.id.clone(), look(s, live, procs)))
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

fn look(s: &mut Session, live: &HashMap<String, bool>, procs: &[ClaudeProc]) -> Seen {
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
    let error = (status == "ready")
        .then(|| switch::turn_error(s, procs))
        .flatten();
    Seen {
        status: if error.is_some() { "failing" } else { status },
        prompt,
        error,
        last_activity,
    }
}

/// A running session's status from its screen, and the question on it.
fn pane_status(screen: &str) -> (&'static str, Option<Prompt>) {
    match app::classify_pane(screen) {
        PaneState::Working => ("working", None),
        PaneState::Idle => ("ready", None),
        PaneState::Waiting => {
            let menu = app::extract_menu(screen).unwrap_or_default();
            let all = app::menu_text(&menu);
            let prompt = Prompt {
                text: prompt_text(&menu),
                // The same prompt while its time runs down.
                id: hash(&pane::without_countdown(&all)),
                urgent: pane::seconds_left(&all).is_some(),
                form: plain(&menu).iter().any(|l| pane::is_tabs(l)),
            };
            ("waiting", Some(prompt))
        }
    }
}

/// The lines of `menu` without marks and the bar at their start.
fn plain(menu: &[String]) -> Vec<String> {
    menu.iter()
        .map(|l| pane::strip_bar(&app::strip_marks(l)).to_string())
        .collect()
}

/// What the agent asks in `menu`, on one line: in Claude Code's question form
/// the question, without the form's tabs; else the prompt's name.
fn prompt_text(menu: &[String]) -> String {
    let lines = plain(menu);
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
        None => app::prompt_name(&lines),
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
    let written = switch::transcript(s)
        .and_then(|p| std::fs::metadata(p).ok()?.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    let at = written.max(s.last_activity).max(s.created_at);
    at - at % 60
}

/// What the agent of a session costs on its Sailbox and how it is, for
/// sessions that run on one; null for the others.
fn remote(s: &Session, board: &BoardRead) -> Value {
    let boxes = board.boxes.get(&s.id).map_or(&[][..], Vec::as_slice);
    crate::remote::json_of(s, boxes)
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
        json!({
            "user": null,
            "spaces": [],
            "host": null,
            "default_model": null,
            "pi_model": null,
            "phases": self.phases(),
            "projects": self.board.projects.iter().map(|p| self.project(p)).collect::<Vec<_>>(),
            "tasks": self.tasks().into_iter().filter_map(|t| self.task(t)).collect::<Vec<_>>(),
            "chats": self.sessions.iter().map(|s| self.chat(s)).collect::<Vec<_>>(),
            "artifacts": self.artifacts,
            "repos": self.repos(),
            "needs": self.needs(),
        })
    }

    /// What waits for Rohan: "Needs you" and what notifies him, one entry per
    /// task or chat. Tasks first, the newest first, as in `json`.
    fn needs(&self) -> Vec<Need> {
        let mut out = Vec::new();
        for t in self.tasks() {
            let members = self.members(&t.id);
            if members.is_empty() || self.is_hidden(t) {
                continue;
            }
            let all = self.task_needs(t, &members);
            out.extend(Why::first(
                all,
                &t.id,
                &self.title(t, members[0]),
                Some(&t.id),
            ));
        }
        for s in &self.sessions {
            let task = self.board.members.get(&s.id).map(|m| &m.task_id);
            if task.is_some_and(|t| self.board.tasks.contains_key(t)) {
                continue;
            }
            out.extend(Why::first(
                self.chat_needs(s),
                &s.id,
                &s.display_title(),
                None,
            ));
        }
        out
    }

    /// A task in a hidden phase (Done) is finished.
    fn is_hidden(&self, t: &TaskRecord) -> bool {
        let phases = &self.board.phases;
        let column = phases.column_of(&t.phase);
        phases.all().iter().any(|p| p.key == column && p.hidden)
    }

    /// What waits for Rohan in a task, the first first; `members` as `members`
    /// gives them.
    fn task_needs(&self, t: &TaskRecord, members: &[&Member]) -> Vec<Why> {
        let first = members[0];
        let chat = &first.session_id;
        let orchestrates = first.role == Role::Orchestrator;
        let doc = self.doc_need(t, chat);
        let (doc, quiet_doc) = if doc.as_ref().is_some_and(|d| d.push) {
            (doc, None)
        } else {
            (None, doc)
        };
        // A prompt first: it keeps the orchestrator from acting on an answer
        // about the document. A document that does not notify hides nothing
        // that does.
        let all = [
            self.prompt_need(chat).filter(|_| orchestrates),
            doc,
            self.ask_need(chat).filter(|_| orchestrates),
            quiet_doc,
        ];
        let all: Vec<Why> = all.into_iter().flatten().collect();
        if all.is_empty() {
            return self.quiet_need(t, members).into_iter().collect();
        }
        all
    }

    /// What a task waits with that never notifies: its workers, what fails.
    fn quiet_need(&self, t: &TaskRecord, members: &[&Member]) -> Option<Why> {
        let quiet = |why, kind, m: &Member| Some(Why::quiet(&t.id, why, kind, &m.session_id));
        for m in members {
            if self.seen[&m.session_id].status == "waiting" {
                return quiet(ASKS.into(), "answer", m);
            }
        }
        for m in members {
            if let Some(e) = &self.seen[&m.session_id].error {
                return quiet(fail_line(m.role, e), "stuck", m);
            }
        }
        let stuck = crate::docwatch::stuck_text(self.stuck.get(&t.id)?)?;
        quiet(format!("Stuck: {stuck}"), "stuck", members[0])
    }

    /// The task's document that waits for Rohan.
    fn doc_need(&self, t: &TaskRecord, chat: &str) -> Option<Why> {
        let dir = self.tasks_dir.join(&t.id);
        let waits = waiting_doc(&self.board.phases, t, &dir, &self.approvals)?;
        let WaitingDoc { doc, gate, round } = waits;
        let (why, short) = match gate {
            Some("merge") => ("Approve the merge".into(), "Approve the merge"),
            Some(_) => (format!("Approve the {doc}"), "Approve the plan"),
            None => (format!("Read the {doc}"), HAS_QUESTION),
        };
        Some(Why {
            why,
            kind: "approve",
            chat: Some(chat.into()),
            // On autopilot an approval passes by itself; a question does not.
            push: gate.is_none() || !self.board.autopilot.contains(&t.id),
            key: format!("doc:{}:{doc}:{}:{round}", t.id, gate.unwrap_or("")),
            short,
            urgent: false,
        })
    }

    /// The prompt on the screen of a task's or a project's orchestrator.
    fn prompt_need(&self, chat: &str) -> Option<Why> {
        let seen = self.seen.get(chat).filter(|s| s.status == "waiting")?;
        let prompt = seen.prompt.clone().unwrap_or_default();
        Some(Why {
            why: ASKS.into(),
            kind: "answer",
            chat: Some(chat.into()),
            push: true,
            key: format!("prompt:{chat}:{}", prompt.id),
            short: if prompt.form {
                ASKS
            } else {
                "Waits for your answer"
            },
            urgent: prompt.urgent,
        })
    }

    /// The question such an orchestrator asked with `orchestra project ask`.
    fn ask_need(&self, chat: &str) -> Option<Why> {
        let ask = self.asks.get(chat)?;
        Some(Why {
            why: ask.text.clone(),
            kind: "answer",
            chat: Some(chat.into()),
            push: true,
            key: format!("ask:{chat}:{}", ask.at),
            short: HAS_QUESTION,
            urgent: false,
        })
    }

    /// What a chat in no task waits for Rohan with.
    fn chat_needs(&self, s: &Session) -> Vec<Why> {
        if self.board.leads.iter().any(|l| l.session_id == s.id) {
            let all = [self.prompt_need(&s.id), self.ask_need(&s.id)];
            let all: Vec<Why> = all.into_iter().flatten().collect();
            if !all.is_empty() {
                return all;
            }
        }
        let Some(seen) = self.seen.get(&s.id) else {
            return Vec::new();
        };
        let (why, kind) = match (seen.status, &seen.error) {
            ("waiting", _) => (ASKS.into(), "answer"),
            (_, Some(e)) => (format!("Failing: {e}"), "stuck"),
            _ => return Vec::new(),
        };
        vec![Why::quiet(&s.id, why, kind, &s.id)]
    }

    /// Newest first, always in the same order.
    fn tasks(&self) -> Vec<&TaskRecord> {
        let mut tasks: Vec<&TaskRecord> = self.board.tasks.values().collect();
        tasks.sort_by(|a, b| (b.created_at, &b.id).cmp(&(a.created_at, &a.id)));
        tasks
    }

    /// A task's title; `first` is the first of its `members`.
    fn title(&self, t: &TaskRecord, first: &Member) -> String {
        self.session(&first.session_id)
            .filter(|_| first.role == Role::Orchestrator)
            .map_or_else(|| crate::task::short_id(&t.id), Session::display_title)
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
        let models: BTreeMap<&String, String> = self
            .board
            .project_models
            .get(name)
            .into_iter()
            .flatten()
            .map(|(phase, t)| (phase, target_spec(t)))
            .collect();
        json!({
            "name": name,
            "repo": repo,
            "models": models,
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
        let title = self.title(t, first);
        let seen: Vec<(Role, &Seen)> = members
            .iter()
            .filter_map(|m| Some((m.role, self.seen.get(&m.session_id)?)))
            .collect();
        let statuses: Vec<&'static str> = seen.iter().map(|(_, s)| s.status).collect();
        let asks: Vec<String> = seen
            .iter()
            .filter_map(|(role, s)| Some(ask_line(*role, &s.prompt.as_ref()?.text)))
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
            "switch_waits": switch.is_some_and(|w| w.error.is_none() && w.waits),
            "switch_error": switch.and_then(|w| w.error.as_ref()),
            "last_activity": seen.map_or(s.created_at, |s| s.last_activity),
            "cwd": s.worktree_path,
            "folder_note": s.folder_note,
            "remote": remote(s, &self.board),
        })
    }
}

/// A task's document that waits for Rohan.
struct WaitingDoc {
    doc: &'static str,
    /// The approval point that answers it; None: it asks something else.
    gate: Option<&'static str>,
    round: u32,
}

/// The document of `task`, in `dir`, that waits for Rohan now.
fn waiting_doc(
    phases: &Phases,
    task: &TaskRecord,
    dir: &Path,
    approvals: &HashMap<(String, String), u64>,
) -> Option<WaitingDoc> {
    if phases.is_last(&task.phase) || !lead::needs_rohan_in(dir, phases, task, approvals) {
        return None;
    }
    let status = lead::current_doc_status_in(dir, phases, task);
    Some(WaitingDoc {
        doc: lead::current_doc(phases, task).0,
        gate: open_gate(phases, task, status.as_ref()),
        round: status.map_or(0, |s| s.round),
    })
}

/// A task's `needs_rohan` on the page.
fn needs_rohan(
    phases: &Phases,
    task: &TaskRecord,
    dir: &Path,
    approvals: &HashMap<(String, String), u64>,
) -> Value {
    match waiting_doc(phases, task, dir, approvals) {
        Some(w) => json!({ "doc": w.doc, "gate": w.gate }),
        None => Value::Null,
    }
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
    use crate::session::Backend;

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
            last_activity: s.created_at,
            ..Default::default()
        };
        Facts {
            project_modes: HashMap::new(),
            board,
            stuck: db.stuck_docs(),
            approvals: db.last_approvals(),
            asks: db.asks().unwrap(),
            seen: sessions.iter().map(|s| (s.id.clone(), seen(s))).collect(),
            sessions,
            switches: HashMap::new(),
            tasks_dir: tasks_dir.into(),
            artifacts: Vec::new(),
        }
    }

    fn doc(dir: &Path, task: &str, file: &str, status: &str) {
        round(dir, task, file, status, 1);
    }

    fn round(dir: &Path, task: &str, file: &str, status: &str, nr: u32) {
        std::fs::create_dir_all(dir.join(task)).unwrap();
        let text = format!("> status: {status}; round: {nr}\n# T\n");
        std::fs::write(dir.join(task).join(file), text).unwrap();
    }

    fn waiting(text: &str) -> Seen {
        Seen {
            status: "waiting",
            prompt: Some(Prompt {
                text: text.into(),
                id: hash(text),
                form: false,
                urgent: false,
            }),
            ..Default::default()
        }
    }

    fn failing(error: &str) -> Seen {
        Seen {
            status: "failing",
            error: Some(error.into()),
            ..Default::default()
        }
    }

    /// A task "orch" with an implementer "impl", in phase plan.
    struct Board {
        db: Db,
        tmp: tempfile::TempDir,
        task: String,
        orch: String,
        worker: String,
        sessions: Vec<Session>,
    }

    impl Board {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let mut db = Db::open_in_memory().unwrap();
            let sessions = vec![named("orch"), named("impl")];
            let (orch, worker) = (sessions[0].id.clone(), sessions[1].id.clone());
            let t = db
                .create_task(&orch, "web", IngestKind::Feature, "plan", None)
                .unwrap();
            db.add_member(&t.id, &worker, Role::Implementer).unwrap();
            Board {
                db,
                tmp,
                task: t.id,
                orch,
                worker,
                sessions,
            }
        }

        fn facts(&self) -> Facts {
            let sessions = self.sessions.iter().map(Session::clone_for_read).collect();
            facts(&self.db, sessions, self.tmp.path())
        }

        /// The one thing that waits, with these sessions seen like this.
        fn need(&self, seen: &[(&str, Seen)]) -> Need {
            let mut f = self.facts();
            for (id, s) in seen {
                f.seen.insert(id.to_string(), s.clone());
            }
            let mut needs = f.needs();
            assert_eq!(needs.len(), 1, "{needs:?}");
            needs.remove(0)
        }

        fn plan(&self, status: &str, nr: u32) {
            round(self.tmp.path(), &self.task, "plan.md", status, nr);
        }
    }

    const READY: &str = "ready; waiting_for: rohan";

    #[test]
    fn needs_an_approval() {
        let b = Board::new();
        assert!(b.facts().needs().is_empty());
        b.plan(READY, 1);
        // After a prompt of its orchestrator, before its question.
        let n = b.need(&[(&b.orch, waiting("Run it?"))]);
        assert!(n.key.starts_with("prompt:") && n.push, "{}", n.key);
        b.db.set_ask(&b.orch, "Red?", 5).unwrap();
        let behind = |n: &Need| n.behind.iter().map(|b| b.key.clone()).collect::<Vec<_>>();
        let (plan, ask) = (
            format!("doc:{}:plan:plan:1", b.task),
            format!("ask:{}:5", b.orch),
        );
        let n = b.need(&[(&b.orch, waiting("Run it?"))]);
        assert_eq!(behind(&n), [plan, ask.clone()]);
        let json = serde_json::to_value(&n).unwrap();
        assert_eq!(json["behind"], json!([n.behind[0].tag, n.behind[1].tag]));
        let n = b.need(&[]);
        assert_eq!(behind(&n), [ask]);
        assert_eq!((n.why.as_str(), n.kind), ("Approve the plan", "approve"));
        assert_eq!((n.short, n.push), ("Approve the plan", true));
        assert_eq!(n.title, b.sessions[0].display_title());
        assert_eq!(n.id, b.task);
        assert_eq!(
            (&n.task_id, &n.chat_id),
            (&Some(b.task.clone()), &Some(b.orch.clone()))
        );
        assert_eq!(n.key, format!("doc:{}:plan:plan:1", b.task));
        // An edit in the same round is the same thing, a new round is not.
        let file = b.tmp.path().join(&b.task).join("plan.md");
        let text = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, text + "more\n").unwrap();
        assert_eq!(b.need(&[]).tag, n.tag);
        b.plan(READY, 2);
        let next = b.need(&[]);
        assert!(next.key != n.key && next.tag != n.tag);
        b.db.remove_ask(&b.orch).unwrap();
        // An approval passes by itself on autopilot.
        b.db.set_task_mode(&b.task, Mode::Autopilot, "go").unwrap();
        let n = b.need(&[]);
        assert_eq!((n.why.as_str(), n.push), ("Approve the plan", false));

        let json = b.facts().json()["needs"][0].clone();
        assert_eq!(json["tag"], n.tag);
        assert!(json.get("key").is_none() && json.get("short").is_none());
    }

    #[test]
    fn needs_an_answer_behind_a_document_that_stays_quiet() {
        let b = Board::new();
        b.db.set_task_mode(&b.task, Mode::Autopilot, "go").unwrap();
        b.plan(READY, 1);
        assert!(!b.need(&[]).push);
        let n = b.need(&[(&b.orch, waiting("Run it?"))]);
        assert!(n.key.starts_with("prompt:") && n.push, "{}", n.key);
        // A worker's prompt does not notify either: the document stays first.
        let n = b.need(&[(&b.worker, waiting("Run it?"))]);
        assert_eq!((n.why.as_str(), n.push), ("Approve the plan", false));
        b.db.set_ask(&b.orch, "Red?", 5).unwrap();
        let n = b.need(&[]);
        assert_eq!((n.why.as_str(), n.push), ("Red?", true));
        assert!(n.behind.is_empty(), "the document does not notify");
    }

    #[test]
    fn needs_an_approval_of_the_merge() {
        let mut b = Board::new();
        b.db.move_phase(&b.task, "plan", "review", None).unwrap();
        doc(b.tmp.path(), &b.task, "review.md", READY);
        let n = b.need(&[]);
        assert_eq!(
            (n.why.as_str(), n.short),
            ("Approve the merge", "Approve the merge")
        );
        assert!(n.push);
    }

    #[test]
    fn needs_an_answer_to_a_document() {
        let b = Board::new();
        b.db.set_task_mode(&b.task, Mode::Autopilot, "go").unwrap();
        b.plan("blocked; waiting_for: rohan", 1);
        let n = b.need(&[]);
        assert_eq!((n.why.as_str(), n.kind), ("Read the plan", "approve"));
        assert_eq!((n.short, n.push), (HAS_QUESTION, true));
        assert_eq!(n.key, format!("doc:{}:plan::1", b.task));
    }

    #[test]
    fn needs_an_answer_to_a_prompt() {
        let b = Board::new();
        let worker = waiting("Delete secret.txt?");
        // The orchestrator's, before a worker's and before its own question.
        b.db.set_ask(&b.orch, "Red?", 5).unwrap();
        let mine = waiting("Run secret.sh?");
        let n = b.need(&[(&b.orch, mine.clone()), (&b.worker, worker.clone())]);
        assert_eq!((n.why.as_str(), n.kind), (ASKS, "answer"));
        assert_eq!((n.short, n.push), ("Waits for your answer", true));
        assert_eq!(
            n.key,
            format!("prompt:{}:{}", b.orch, hash("Run secret.sh?"))
        );
        let mut form = mine;
        form.prompt.as_mut().unwrap().form = true;
        assert_eq!(b.need(&[(&b.orch, form)]).short, ASKS);
        // A worker's: on the page only, and it opens the worker.
        b.db.remove_ask(&b.orch).unwrap();
        let n = b.need(&[(&b.worker, worker)]);
        assert_eq!((n.why.as_str(), n.kind), (ASKS, "answer"));
        assert_eq!((n.short, n.push), ("", false));
        assert_eq!(n.chat_id, Some(b.worker.clone()));
    }

    #[test]
    fn needs_an_answer_to_a_question() {
        let b = Board::new();
        b.db.set_ask(&b.orch, "Red or secret blue?", 5).unwrap();
        // Before a worker's prompt.
        let n = b.need(&[(&b.worker, waiting("Run it?"))]);
        assert_eq!((n.why.as_str(), n.kind), ("Red or secret blue?", "answer"));
        assert_eq!((n.short, n.push), (HAS_QUESTION, true));
        assert_eq!(n.key, format!("ask:{}:5", b.orch));
        assert_eq!(n.chat_id, Some(b.orch.clone()));
    }

    #[test]
    fn needs_a_look_at_what_fails_or_is_stuck() {
        let b = Board::new();
        let n = b.need(&[(&b.worker, failing("529"))]);
        assert_eq!(
            (n.why.as_str(), n.kind),
            ("implementer failing: 529", "stuck")
        );
        assert_eq!((n.chat_id, n.push), (Some(b.worker.clone()), false));
        let both = [(&*b.orch, failing("400")), (&*b.worker, waiting("Run it?"))];
        assert_eq!(b.need(&both).kind, "answer", "a question first");
        let mut f = b.facts();
        f.stuck
            .insert(b.task.clone(), vec![("plan".into(), Role::Tester)]);
        let n = f.needs().remove(0);
        assert!(n.why.starts_with("Stuck: "), "{n:?}");
        assert_eq!(
            (n.kind, n.push, n.chat_id),
            ("stuck", false, Some(b.orch.clone()))
        );
    }

    #[test]
    fn needs_nothing_once_done() {
        let mut b = Board::new();
        b.db.move_phase(&b.task, "plan", "done", None).unwrap();
        b.db.set_ask(&b.orch, "Red?", 5).unwrap();
        let mut f = b.facts();
        f.seen.insert(b.worker.clone(), waiting("Run it?"));
        assert!(f.needs().is_empty());
    }

    #[test]
    fn needs_of_chats_in_no_task() {
        let mut b = Board::new();
        b.sessions = vec![named("lead"), named("other")];
        let (lead, other) = (b.sessions[0].id.clone(), b.sessions[1].id.clone());
        b.db.set_lead("web", &lead, "/r").unwrap();
        b.db.set_ask(&lead, "Red?", 5).unwrap();
        let n = b.need(&[]);
        assert_eq!((n.why.as_str(), n.push), ("Red?", true));
        assert_eq!((&n.id, &n.task_id), (&lead, &None));
        let prompt = b.need(&[(&lead, waiting("Run it?"))]);
        assert_eq!((prompt.why.as_str(), &prompt.behind[0].key), (ASKS, &n.key));
        b.db.remove_ask(&lead).unwrap();
        let n = b.need(&[(&lead, failing("529"))]);
        assert_eq!(
            (n.why.as_str(), n.kind, n.push),
            ("Failing: 529", "stuck", false)
        );
        let n = b.need(&[(&other, waiting("Run it?"))]);
        assert_eq!((n.why.as_str(), n.kind, n.push), (ASKS, "answer", false));
        assert_eq!(
            (n.chat_id, n.key),
            (Some(other.clone()), format!("other:{other}"))
        );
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
    fn a_chat_on_a_sailbox_says_so() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Db::open_in_memory().unwrap();
        let (here, mut there) = (named("here"), named("there"));
        there.remote = true;
        let external_id = format!("i:{}:1", there.id);
        let row = crate::remote::RemoteBox {
            external_id: external_id.clone(),
            session_id: there.id.clone(),
            state: "starting".into(),
            ..Default::default()
        };
        db.remote_add(&row).unwrap();
        db.remote_set_box(&external_id, "sb_1", "").unwrap();
        db.remote_set_state(&external_id, "sleeping", "").unwrap();
        db.remote_set_cost(&external_id, 120_000_000, 1).unwrap();
        let f = facts(&db, vec![here, there], tmp.path());
        let chats = f.json()["chats"].clone();
        assert_eq!(chats[0]["remote"], Value::Null);
        assert_eq!(
            chats[1]["remote"],
            json!({"box": "sb_1", "state": "sleeping", "cost_usd": 0.12})
        );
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
        let own = crate::switch::Target::parse("claude:haiku");
        db.set_project_model("web", "plan", own.as_ref()).unwrap();
        doc(tmp.path(), &t.id, "plan.md", "ready; waiting_for: rohan");
        let mut f = facts(&db, all.into(), tmp.path());
        f.seen.insert(ids[1].clone(), waiting("Run it?"));
        let v = f.json();
        assert_eq!(v["projects"][0]["name"], "default");
        assert_eq!(v["projects"][0]["lead"], Value::Null);
        assert_eq!(v["projects"][0]["models"], json!({}));
        assert_eq!(
            v["projects"][1],
            json!({"name": "web", "repo": "/repo", "mode": "loop", "lead": ids[2],
                   "models": {"plan": "claude:haiku"}})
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
        f.seen.insert(ids[1].clone(), failing("400: too long"));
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
        let prompt = prompt.unwrap();
        assert_eq!(prompt.text, "Bash command: rm -rf build");
        assert!(!prompt.form);
        assert_eq!(pane_status("$ \n"), ("ready", None));
    }

    #[test]
    fn a_countdown_does_not_make_another_prompt() {
        let screen = include_str!("fixtures/rm.screen.txt");
        let ask = " Do you want to proceed?";
        assert!(screen.contains(ask));
        let at = |time: &str, command: &str| {
            let line = format!(
                " ⚠ Claude Code will automatically block this request in {time}, to avoid\n holding up an unattended session\n\n{ask}"
            );
            let screen = screen.replace(ask, &line).replace("probe", command);
            let (status, prompt) = pane_status(&screen);
            assert_eq!(status, "waiting");
            prompt.unwrap()
        };
        let first = at("0:59", "probe");
        assert!(first.urgent);
        for time in ["1:00", "0:48", "9s"] {
            assert_eq!(at(time, "probe"), first, "{time}");
        }
        assert_ne!(at("0:59", "other").id, first.id);
        assert!(!pane_status(screen).1.unwrap().urgent);
        let b = Board::new();
        let mut seen = waiting("Run it?");
        assert!(!b.need(&[(&b.orch, seen.clone())]).urgent);
        seen.prompt = Some(first);
        assert!(b.need(&[(&b.orch, seen)]).urgent);
    }

    #[test]
    fn a_question_has_no_borders() {
        let (status, prompt) = pane_status(include_str!("fixtures/rmw.screen.txt"));
        assert_eq!(status, "waiting");
        let prompt = prompt.unwrap().text;
        assert!(
            prompt.starts_with("Bash command: Write test file"),
            "{prompt}"
        );
        assert!(!prompt.contains('│'));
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
            let prompt = prompt.unwrap();
            assert!(prompt.form, "{form}");
            prompt.text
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
