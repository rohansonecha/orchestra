// lead.rs — Project orchestrators ("leads"): one long-lived agent per
// project that starts tasks, sets their mode and reports to Rohan. Creating,
// finding and messaging them, and the `orchestra project` CLI.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::commands;
use crate::config::Config;
use crate::db::{Db, Mode, TaskRecord};
use crate::docs::{self, DocStatus};
use crate::message::Message;
use crate::outbox::{self, Told};
use crate::phases::{self, target_spec, Phases};
use crate::repo;
use crate::session::{self, ClaudeProc, Session};
use crate::spawn;
use crate::switch::{self, Target};
use crate::task::{self, ApprovalPoint, Role};

/// tmux name of `project`'s orchestrator: `lead-` and the project,
/// lowercased, with anything but `[a-z0-9-]` replaced by `-`; at most 40
/// characters.
pub fn tmux_name(project: &str) -> String {
    let body: String = project
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    format!("lead-{body}").chars().take(40).collect()
}

/// The title a project's orchestrator starts with.
fn lead_title(project: &str) -> String {
    format!("{project} orchestrator")
}

/// The repo `project`'s orchestrator runs in, when one is known: the stored
/// lead repo, else the repo of the session of the project's newest task
/// that has one.
pub fn known_repo(db: &Db, project: &str) -> Option<PathBuf> {
    if let Some(row) = db.lead(project).filter(|r| !r.repo.is_empty()) {
        return Some(PathBuf::from(row.repo));
    }
    newest_repo(project, db.load_tasks().values(), |t| {
        db.orchestrator_of(&t.id)
            .and_then(|id| spawn::find_session(&id))
            .and_then(|s| s.repo_root)
    })
    .map(PathBuf::from)
}

/// The repo of `project`'s newest task that has one, by `repo_of`.
pub(crate) fn newest_repo<'a>(
    project: &str,
    tasks: impl Iterator<Item = &'a TaskRecord>,
    repo_of: impl Fn(&TaskRecord) -> Option<String>,
) -> Option<String> {
    let mut tasks: Vec<&TaskRecord> = tasks.filter(|t| t.project == project).collect();
    tasks.sort_by_key(|t| std::cmp::Reverse(t.updated_at));
    tasks.into_iter().find_map(repo_of)
}

/// `known_repo`, else `fallback`.
pub fn repo_for(db: &Db, project: &str, fallback: &Path) -> PathBuf {
    known_repo(db, project).unwrap_or_else(|| fallback.to_path_buf())
}

/// `project`'s orchestrator session, if it has one.
pub fn session(db: &Db, project: &str) -> Option<Session> {
    db.lead(project)
        .and_then(|row| spawn::find_session(&row.session_id))
}

/// The side effects `ensure` has, so tests can run it without tmux or the
/// sessions directory.
pub(crate) struct Ops<'a> {
    /// Does the tmux session with this name run its agent?
    pub alive: &'a dyn Fn(&str) -> bool,
    /// Does a tmux session hold this name at all (agent or not)?
    pub exists: &'a dyn Fn(&str) -> bool,
    /// The saved session with this id or tmux name.
    pub saved: &'a dyn Fn(&str) -> Option<Session>,
    pub spawn: &'a dyn Fn(&Session) -> Result<(), String>,
    pub resume: &'a dyn Fn(&mut Session) -> Result<(), String>,
    pub send: &'a dyn Fn(&Session, &Message) -> Result<(), String>,
    pub save: &'a dyn Fn(&Session),
}

/// An open lock file, unlocked on drop. Closing the file is not enough: a
/// child being started by another thread has a copy of it until it execs, and
/// the lock lasts while any copy is open.
pub struct LockFile(pub(crate) std::fs::File);

impl Drop for LockFile {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Hold `~/.orchestra/locks/<name>.lock` until the returned file is dropped.
/// Serializes `ensure` for one tmux name across threads and processes (the
/// TUI, `orchestra serve`, `orchestra project start`).
pub(crate) fn lock(name: &str) -> Result<LockFile, String> {
    let f = open_lock(&locks_dir(), name)?;
    f.0.lock().map_err(|e| format!("cannot lock {name}: {e}"))?;
    Ok(f)
}

/// `lock` without waiting: None when someone holds it.
pub(crate) fn try_lock(name: &str) -> Result<Option<LockFile>, String> {
    let f = open_lock(&locks_dir(), name)?;
    match f.0.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(e) => Err(format!("cannot lock {name}: {e}")),
    }
}

pub(crate) fn locks_dir() -> PathBuf {
    crate::paths::state_dir().join("locks")
}

/// Open `<dir>/<name>.lock`, creating both, without locking it.
pub(crate) fn open_lock(dir: &Path, name: &str) -> Result<LockFile, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let path = dir.join(format!("{name}.lock"));
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map(LockFile)
        .map_err(|e| format!("cannot open {}: {e}", path.display()))
}

/// Send `first_message` to `project`'s orchestrator, resuming it when
/// stopped and starting it when it has none. Returns its session and
/// whether it is new.
pub fn ensure(
    db: &mut Db,
    project: &str,
    fallback_repo: &Path,
    first_message: &Message,
) -> Result<(Session, bool), String> {
    let _lock = lock(&tmux_name(project))?;
    let ops = Ops {
        alive: &commands::agent_alive,
        exists: &session::tmux_alive,
        saved: &spawn::find_session,
        spawn: &|s| session::spawn(s).map_err(|e| e.to_string()),
        resume: &commands::resume_ready,
        send: &|s: &Session, m: &Message| {
            commands::send_to_session_as(
                s,
                m,
                &std::sync::atomic::AtomicU8::new(commands::SEND_PENDING),
            )
            .map_err(String::from)
        },
        save: &session::save_session,
    };
    ensure_with(db, project, fallback_repo, first_message, &ops)
}

/// `ensure` with its side effects in `ops`; the caller holds the lock.
pub(crate) fn ensure_with(
    db: &mut Db,
    project: &str,
    fallback_repo: &Path,
    first_message: &Message,
    ops: &Ops,
) -> Result<(Session, bool), String> {
    if let Some(mut s) = db
        .lead(project)
        .and_then(|row| (ops.saved)(&row.session_id))
    {
        if !(ops.alive)(&s.name) {
            (ops.resume)(&mut s)?;
        }
        (ops.send)(&s, first_message)?;
        return Ok((s, false));
    }
    let project = db
        .ensure_project(project)
        .map_err(|e| format!("project DB write failed: {e}"))?;
    let name = tmux_name(&project);
    // A session already holds the name: adopt it when it is this project's
    // orchestrator that lost its row; refuse when it is anything else.
    if let Some(mut s) = (ops.saved)(&name) {
        let owner = db.lead_of_session(&s.id);
        let ours = owner.as_deref() == Some(project.as_str())
            || (owner.is_none() && s.title.as_deref() == Some(lead_title(&project).as_str()));
        if ours {
            db.set_lead(&project, &s.id, &s.worktree_path)
                .map_err(|e| format!("lead DB write failed: {e}"))?;
            if !(ops.alive)(&s.name) {
                (ops.resume)(&mut s)?;
            }
            (ops.send)(&s, first_message)?;
            return Ok((s, false));
        }
        if (ops.exists)(&name) || owner.is_some() {
            return Err(in_use(&name));
        }
    } else if (ops.exists)(&name) {
        return Err(in_use(&name));
    }
    let target = db.phase_target(&project, "plan").unwrap_or_else(|| {
        let config = Config::load();
        Target {
            backend: config.default_backend,
            model: config.model_for(config.default_backend),
        }
    });
    let repo = repo_for(db, &project, fallback_repo);
    let root = repo::detect_for_launch(&repo)
        .map(|r| r.root)
        .unwrap_or(repo);
    let root = root.to_string_lossy().to_string();
    // No repo_root or branch: the lead works in the main checkout and
    // deleting it never removes a worktree.
    let mut sess = Session::new(name, first_message.plain(), root.clone(), target.backend);
    sess.model = target.model.clone();
    sess.title = Some(lead_title(&project));
    // The row exists before the agent starts, so its system prompt is the lead's.
    db.set_lead(&project, &sess.id, &root)
        .map_err(|e| format!("lead DB write failed: {e}"))?;
    if let Err(e) = (ops.spawn)(&sess) {
        let _ = db.delete_lead_if(&project, &sess.id);
        return Err(format!("{} spawn failed: {e}", sess.backend.as_str()));
    }
    (ops.save)(&sess);
    Ok((sess, true))
}

fn in_use(name: &str) -> String {
    format!("tmux session {name} is in use by another project or session; rename the project or kill that session")
}

fn short(id: &str) -> String {
    task::short_id(id)
}

/// What a task orchestrator's `orchestra project notify` types into the lead.
pub fn notice_text(title: &str, task_id: &str, phase_label: &str, text: &str) -> String {
    format!(
        "[orchestra] {title} ({}, {phase_label}): {text}",
        short(task_id)
    )
}

/// What `orchestra project tell` types into a task's orchestrator: relayed
/// by the orchestrator of `project` (any project, not only the task's), or
/// (None) typed by Rohan in his shell.
pub fn relay_text(project: Option<&str>, text: &str) -> String {
    match project {
        Some(p) => format!(
            "[orchestra] Rohan, via the {p} project orchestrator: \"{text}\" \
             (Answer with orchestra project notify \"<your answer>\": Rohan reads \
             the project orchestrator, not this session.)"
        ),
        None => format!("[orchestra] Rohan: \"{text}\""),
    }
}

/// The marker a relayed `orchestra project tell` leaves in the task's
/// directory until the task's orchestrator answers with `orchestra project
/// notify`. It holds the tell's unix time; `orchestra watch` forwards the
/// orchestrator's last message when the answer never comes.
pub fn reply_owed_path(task_id: &str) -> PathBuf {
    crate::paths::task_dir(task_id).join("reply-owed")
}

pub fn set_reply_owed(task_id: &str, now: u64) {
    let p = reply_owed_path(task_id);
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(p, now.to_string());
}

pub fn clear_reply_owed(task_id: &str) {
    let _ = std::fs::remove_file(reply_owed_path(task_id));
}

/// When the reply owed by `task_id` was asked for, if one is owed.
pub fn reply_owed_since(task_id: &str) -> Option<u64> {
    std::fs::read_to_string(reply_owed_path(task_id))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Longest quote of a task orchestrator's last message in
/// `unanswered_text`.
const QUOTE_CHARS: usize = 1500;

/// `secs` since the epoch as `2026-12-09 20:35 UTC`; empty when out of range.
pub fn utc_time(secs: u64) -> String {
    chrono::DateTime::from_timestamp(secs as i64, 0)
        .map(|d| d.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_default()
}

/// What the lead is told when a task's orchestrator went quiet after a
/// relayed tell without `orchestra project notify`. `last` is its last
/// message, only when written after the tell; an older one is never quoted.
/// On one line: a newline typed into a session would send it early.
pub fn unanswered_text(
    title: &str,
    task_id: &str,
    phase_label: &str,
    told_at: u64,
    state: &str,
    last: Option<(&str, u64)>,
) -> String {
    let head = format!(
        "[orchestra] {title} ({}, {phase_label}) did not answer your message (sent {}) \
         with orchestra project notify; its session is {state}.",
        short(task_id),
        utc_time(told_at)
    );
    let Some((last, at)) = last else {
        return format!("{head} It has sent no text message since (it may have run tools).");
    };
    let flat = last.split_whitespace().collect::<Vec<_>>().join(" ");
    let quote: String = if flat.chars().count() > QUOTE_CHARS {
        let cut: String = flat.chars().take(QUOTE_CHARS).collect();
        format!("{cut}…")
    } else {
        flat
    };
    format!("{head} Its last message ({}): \"{quote}\"", utc_time(at))
}

/// What the lead is told when a task of its project reaches the last phase.
pub fn done_text(title: &str) -> String {
    format!("[orchestra] {title} reached Done.")
}

/// The status line of the document a task is on now: review.md from the
/// reviewer's phase on, else plan.md.
pub fn current_doc_status(phases: &Phases, task: &TaskRecord) -> Option<DocStatus> {
    let spec = docs::spec("plan")?;
    let dir = docs::path(&task.id, spec).parent()?.to_path_buf();
    current_doc_status_in(&dir, phases, task)
}

/// The document a task is on now (review.md from the reviewer's phase on,
/// else plan.md) and the approval point that answers it.
pub(crate) fn current_doc(phases: &Phases, task: &TaskRecord) -> (&'static str, &'static str) {
    let at = phases.index(&task.phase);
    let review_from = phases
        .for_worker(Role::Reviewer)
        .and_then(|p| phases.index(&p.key));
    match (at, review_from) {
        (Some(a), Some(r)) if a >= r => ("review", ApprovalPoint::Merge.as_str()),
        _ => ("plan", ApprovalPoint::Plan.as_str()),
    }
}

pub(crate) fn current_doc_status_in(
    dir: &Path,
    phases: &Phases,
    task: &TaskRecord,
) -> Option<DocStatus> {
    docs::read_status(&dir.join(docs::spec(current_doc(phases, task).0)?.file))
}

/// True when the task's current document (in `dir`, the task's document
/// directory) waits for Rohan and he has not approved it since.
/// `approvals` is `Db::last_approvals`: an approval recorded at or after
/// the document's last write answers its `waiting_for: rohan`, so the card
/// stops asking for Rohan while the agent acts on it. A later rewrite of
/// the document (a new round) asks again.
pub(crate) fn needs_rohan_in(
    dir: &Path,
    phases: &Phases,
    task: &TaskRecord,
    approvals: &HashMap<(String, String), u64>,
) -> bool {
    let (key, point) = current_doc(phases, task);
    let Some(file) = docs::spec(key).map(|s| dir.join(s.file)) else {
        return false;
    };
    if !docs::read_status(&file).is_some_and(|s| s.waiting_for == "rohan") {
        return false;
    }
    let written = std::fs::metadata(&file)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs());
    let approved = approvals.get(&(task.id.clone(), point.to_string()));
    !matches!((approved, written), (Some(a), Some(w)) if *a >= w)
}

pub(crate) fn task_title(db: &Db, task: &TaskRecord) -> String {
    db.orchestrator_of(&task.id)
        .and_then(|id| spawn::find_session(&id))
        .map(|s| s.display_title())
        .unwrap_or_else(|| short(&task.id))
}

/// One session's state for `orchestra project status`.
fn live_state(s: &Session, procs: &[ClaudeProc]) -> &'static str {
    if !commands::agent_alive(&s.name) {
        return "stopped";
    }
    match crate::app::pane_state(&s.name) {
        crate::app::PaneState::Working => "working",
        crate::app::PaneState::Waiting => "waiting",
        crate::app::PaneState::Idle if crate::switch::turn_error(s, procs).is_some() => "failing",
        crate::app::PaneState::Idle => "idle",
    }
}

/// A task's state from all its sessions (role, state): `waiting (<roles>)`
/// if any session asks, else `failing (<roles>)` if any one's last turn ended
/// in an API error, else `working (<roles>)` if any works, else its
/// orchestrator's own `idle` or `stopped`.
pub(crate) fn task_state(sessions: &[(Role, &str)]) -> String {
    for want in ["waiting", "failing", "working"] {
        let mut roles: Vec<&str> = Vec::new();
        for (r, st) in sessions {
            if *st == want && !roles.contains(&r.as_str()) {
                roles.push(r.as_str());
            }
        }
        if !roles.is_empty() {
            return format!("{want} ({})", roles.join(", "));
        }
    }
    sessions
        .iter()
        .find(|(r, _)| *r == Role::Orchestrator)
        .map(|(_, st)| st.to_string())
        .unwrap_or_else(|| "stopped".into())
}

/// The line under a task, or the project, whose session is stopped at a prompt.
pub(crate) fn ask_line(role: Role, session: &str, prompt: &str) -> String {
    format!(
        "⚠ {} {session} is stopped at a prompt: {prompt}",
        role.as_str()
    )
}

/// The line under a task, or the project, whose session's last turn ended in
/// an API error.
pub(crate) fn fail_line(role: Role, session: &str, error: &str) -> String {
    format!("⚠ {} {session} is failing: {error}", role.as_str())
}

/// The `waits for` column: Rohan while a session is stopped at a prompt,
/// else whoever the task's document waits for.
fn waits_for(asking: bool, doc: Option<DocStatus>) -> String {
    if asking {
        return "rohan".into();
    }
    doc.map(|s| s.waiting_for).unwrap_or_else(|| "-".into())
}

/// When a task entered its phase: `HH:MM` today, else `Mon DD`.
fn since(at: u64, now: u64) -> String {
    use chrono::TimeZone;
    let local = |t: u64| chrono::Local.timestamp_opt(t as i64, 0).single();
    match (local(at), local(now)) {
        (Some(a), Some(n)) if a.date_naive() == n.date_naive() => a.format("%H:%M").to_string(),
        (Some(a), _) => a.format("%b %d").to_string(),
        _ => String::new(),
    }
}

/// `orchestra project status`: the project's open tasks, then those that
/// reached the last phase in the last 7 days.
pub fn status_text(db: &Db, project: &str) -> String {
    let phases = db.phases();
    let lead = db.lead(project);
    let lead_sess = lead
        .as_ref()
        .and_then(|r| spawn::find_session(&r.session_id));
    let mode = match db.project_mode(project) {
        Mode::Loop => "in the loop",
        Mode::Autopilot => "autopilot",
    };
    let lead_name = lead_sess
        .as_ref()
        .map(|s| s.name.clone())
        .unwrap_or_else(|| "none".into());
    let mut out = format!("Project {project} · default mode: {mode} · lead: {lead_name}\n");
    let procs = session::claude_procs();
    // The line for a session that needs someone, by its `live_state`.
    let trouble = |role: Role, s: &Session, state: &str| match state {
        "waiting" => Some(ask_line(role, &s.name, &crate::app::pane_prompt(&s.name))),
        "failing" => crate::switch::turn_error(s, &procs).map(|e| fail_line(role, &s.name, &e)),
        _ => None,
    };
    if let Some(line) = lead_sess
        .as_ref()
        .and_then(|s| trouble(Role::Orchestrator, s, live_state(s, &procs)))
    {
        out.push_str(&line);
        out.push('\n');
    }
    if let Some(own) = db.project_models().get(project) {
        out.push_str(&format!(
            "Own models: {}\n",
            phases::own_models(&phases, own)
        ));
    }
    let mut tasks: Vec<TaskRecord> = db
        .load_tasks()
        .into_values()
        .filter(|t| t.project == project)
        .collect();
    tasks.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    let last = phases
        .all()
        .last()
        .map(|p| p.key.clone())
        .unwrap_or_default();
    let by_lead: Vec<String> = lead
        .as_ref()
        .map(|l| db.tasks_spawned_from(&l.session_id))
        .unwrap_or_default();
    let (done, open): (Vec<&TaskRecord>, Vec<&TaskRecord>) =
        tasks.iter().partition(|t| t.phase == last);
    if open.is_empty() {
        out.push_str("No open tasks.\n");
    }
    let now = session::unix_now();
    out.push_str(&format!(
        "{:<13}  {:<18} {:<11} {:<24} {:<14} title\n",
        "task", "phase since", "mode", "state", "waits for"
    ));
    for t in &open {
        // Every session of the task, so a worker at work shows while the
        // task's orchestrator sits idle.
        let sessions: Vec<(Role, Session)> = db
            .members_of(&t.id)
            .into_iter()
            .filter_map(|m| spawn::find_session(&m.session_id).map(|s| (m.role, s)))
            .collect();
        let states: Vec<(Role, &'static str)> = sessions
            .iter()
            .map(|(role, s)| (*role, live_state(s, &procs)))
            .collect();
        let lines: Vec<String> = sessions
            .iter()
            .zip(&states)
            .filter_map(|((role, s), (_, state))| trouble(*role, s, state))
            .collect();
        let asking = states.iter().any(|(_, state)| *state == "waiting");
        let state = task_state(&states);
        let waiting = waits_for(asking, current_doc_status(&phases, t));
        let star = if by_lead.contains(&t.id) { "*" } else { "" };
        let phase = match db.entered_at(&t.id, &t.phase) {
            Some(at) => format!("{} {}", phases.label(&t.phase), since(at, now)),
            None => phases.label(&t.phase).to_string(),
        };
        let model = db
            .task_target(&t.id)
            .map(|m| format!(" [{}]", m.tag()))
            .unwrap_or_default();
        out.push_str(&format!(
            "{}  {:<18} {:<11} {:<24} {:<14} {star}{}{model}\n",
            short(&t.id),
            phase,
            db.task_mode(&t.id).mode.label(),
            state,
            waiting,
            task_title(db, t),
        ));
        for line in &lines {
            out.push_str(&format!("{:15}{line}\n", ""));
        }
    }
    let week_ago = session::unix_now().saturating_sub(7 * 24 * 3600);
    let recent: Vec<&&TaskRecord> = done
        .iter()
        .filter(|t| db.entered_at(&t.id, &last).is_some_and(|at| at >= week_ago))
        .collect();
    if !recent.is_empty() {
        out.push_str("Done in the last 7 days:\n");
        for t in recent {
            out.push_str(&format!("{}  {}\n", short(&t.id), task_title(db, t)));
        }
    }
    out
}

/// `orchestra project model`: what each phase starts on in `project`, and
/// where that is set.
fn models_text(db: &Db, project: &str, config: &Config) -> String {
    let all = db.project_models();
    let own = all.get(project);
    let mut rows = Vec::new();
    for p in db.phases().all() {
        let (target, from) = match (own.and_then(|m| m.get(&p.key)), &p.model) {
            (Some(t), _) => (t.clone(), "this project"),
            (None, Some(t)) => (t.clone(), "all projects"),
            (None, None) => (switch::start_target(None, None, None, config), "default"),
        };
        rows.push((p.key.clone(), target_spec(&target), from));
    }
    // Two spaces after the longest entry, so that no columns run together.
    let width = |least: usize, longest: Option<usize>| least.max(longest.unwrap_or(0) + 2);
    let keys = width(16, rows.iter().map(|r| r.0.chars().count()).max());
    let models = width(32, rows.iter().map(|r| r.1.chars().count()).max());
    let mut out = format!("Models in project {project}:\n");
    for (key, model, from) in rows {
        out.push_str(&format!("  {key:<keys$}{model:<models$}{from}\n"));
    }
    out
}

/// Set `project`'s own model for `phase`, or with `none` the one of all
/// projects again. Returns what to print.
fn set_model(db: &Db, project: &str, phase: &str, spec: &str) -> Result<String, String> {
    let phases = db.phases();
    let phase = phases::resolve(&phases, phase)?;
    let target = if spec.trim().eq_ignore_ascii_case("none") {
        None
    } else {
        Some(switch::resolve_target(spec)?)
    };
    db.set_project_model(project, &phase.key, target.as_ref())
        .map_err(|e| format!("project DB write failed: {e}"))?;
    Ok(match target {
        Some(t) => format!(
            "New {} sessions in {project} start on {}. Running sessions and tasks with a model of their own keep theirs.",
            phase.label,
            t.label()
        ),
        None => {
            let shared = db.phase_target(project, &phase.key);
            let now = switch::start_target(None, None, shared.as_ref(), &Config::load());
            format!(
                "{} in {project} uses the model of all projects again: {}.",
                phase.label,
                now.label()
            )
        }
    })
}

// ---------------------------------------------------------------------------
// `orchestra project`
// ---------------------------------------------------------------------------

pub const USAGE: &str = "\
usage: orchestra project <command>

Talk to a project's orchestrator (one long-lived agent per project, shown in
the board's Orchestrate column).

  status [--project <p>]              the project's open tasks and those done in
                                      the last 7 days
  start [--project <p>] [<text…>]     send the text to the project's orchestrator,
                                      starting it if needed
  notify <text…>                      (task orchestrators) tell the project's
                                      orchestrator about this task
  ask <question…> | --clear           (orchestrators) you stopped for Rohan's
                                      answer: shows in \"Needs you\" and
                                      notifies him
  tell <task> <text…>                 (Rohan or a project orchestrator) pass
                                      Rohan's words to the task's orchestrator
  repo <dir> [--project <p>]          the directory the project's orchestrator
                                      starts in (takes effect when the
                                      orchestrator is next created)
  model [--project <p>]               the model each phase starts on in the project
  model <phase> <target|none> [--project <p>]
                                      the project's own model for a phase, e.g.
                                      claude:opus or pi:<provider>/<model>; none:
                                      that of all projects (orchestra phase set)
  create <name> [--repo <dir>]        create a project (its orchestrator starts
                                      on its first message, in <dir> if given)
  delete <name>                       delete a project with no open tasks; its
                                      finished tasks move to default
  rename <old> <new> [--merge]        rename a project; its orchestrator keeps
                                      running with its conversation. Quote a name
                                      with spaces. --merge: <new> exists and has
                                      no orchestrator; it keeps its tasks and gets
                                      those of <old>
  forget [--project <p>]              stop the project's orchestrator and drop
                                      it; the next message creates a new one
                                      (its transcript stays in the sessions)

  --project defaults to the project of this session (its lead or its task),
  else default.";

/// A parsed `orchestra project` command.
#[derive(Debug, PartialEq, Eq)]
pub enum Cmd {
    Status {
        project: Option<String>,
    },
    Start {
        project: Option<String>,
        text: Option<String>,
    },
    Notify {
        text: String,
    },
    /// None: the question is settled.
    Ask {
        text: Option<String>,
    },
    Tell {
        task: String,
        text: String,
    },
    Repo {
        dir: PathBuf,
        project: Option<String>,
    },
    /// `set`: the phase and the model, as typed; None shows them.
    Model {
        project: Option<String>,
        set: Option<(String, String)>,
    },
    Forget {
        project: Option<String>,
    },
    Create {
        name: String,
        repo: Option<PathBuf>,
    },
    Delete {
        name: String,
    },
    Rename {
        old: String,
        new: String,
        merge: bool,
    },
}

pub fn parse_cli(args: &[String]) -> Result<Cmd, String> {
    let mut words: Vec<String> = Vec::new();
    let mut project = None;
    let mut repo = None;
    let mut merge = false;
    let mut clear = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => return Err(USAGE.into()),
            "--project" => project = Some(it.next().cloned().ok_or("--project needs a value")?),
            "--repo" => repo = Some(PathBuf::from(it.next().ok_or("--repo needs a value")?)),
            "--merge" => merge = true,
            "--clear" => clear = true,
            s if s.starts_with('-') && s.len() > 1 && !s.contains(char::is_whitespace) => {
                return Err(format!("unknown option: {s}\n\n{USAGE}"))
            }
            s => words.push(s.to_string()),
        }
    }
    let rest = |from: usize| words[from..].join(" ").trim().to_string();
    let first = words.first().map(String::as_str);
    if repo.is_some() && first != Some("create") {
        return Err("--repo goes with create".into());
    }
    if merge && first != Some("rename") {
        return Err("--merge goes with rename".into());
    }
    if clear && first != Some("ask") {
        return Err("--clear goes with ask".into());
    }
    if let (Some(_), Some(command @ ("create" | "delete" | "rename" | "tell"))) = (&project, first)
    {
        return Err(format!("{command} does not take --project"));
    }
    match first {
        None => Err(USAGE.into()),
        Some("status") if words.len() == 1 => Ok(Cmd::Status { project }),
        Some("start") => {
            let t = rest(1);
            Ok(Cmd::Start {
                project,
                text: (!t.is_empty()).then_some(t),
            })
        }
        Some("notify") => {
            if project.is_some() {
                return Err("notify tells this task's project; drop --project".into());
            }
            let text = rest(1);
            if text.is_empty() {
                return Err("notify needs a text".into());
            }
            Ok(Cmd::Notify { text })
        }
        Some("ask") => {
            if project.is_some() {
                return Err("ask is about this session; drop --project".into());
            }
            let text = rest(1);
            if text.is_empty() != clear {
                return Err("ask needs either a question or --clear".into());
            }
            Ok(Cmd::Ask {
                text: (!clear).then_some(text),
            })
        }
        Some("tell") => {
            let task = words
                .get(1)
                .cloned()
                .ok_or("tell needs a task and a text")?;
            let text = rest(2);
            if text.is_empty() {
                return Err("tell needs a task and a text".into());
            }
            Ok(Cmd::Tell { task, text })
        }
        Some("repo") if words.len() == 2 => Ok(Cmd::Repo {
            dir: PathBuf::from(&words[1]),
            project,
        }),
        Some("repo") => Err("repo needs one directory".into()),
        Some("model") => match &words[1..] {
            [] => Ok(Cmd::Model { project, set: None }),
            [phase, target] => Ok(Cmd::Model {
                project,
                set: Some((phase.clone(), target.clone())),
            }),
            _ => Err("model needs a phase and a model: orchestra project model <phase> <target|none>".into()),
        },
        Some("forget") if words.len() == 1 => Ok(Cmd::Forget { project }),
        Some("create") => Ok(Cmd::Create {
            name: check_project_name(&rest(1))?,
            repo,
        }),
        Some("delete") => {
            let name = rest(1);
            if name.is_empty() {
                return Err("delete needs a project name".into());
            }
            Ok(Cmd::Delete { name })
        }
        Some("rename") if words.len() == 3 => Ok(Cmd::Rename {
            old: words[1].trim().to_string(),
            new: check_project_name(&words[2])?,
            merge,
        }),
        Some("rename") => Err("rename needs two names: orchestra project rename <old> <new> (quote a name with spaces)".into()),
        _ => Err(format!("unknown command: {}\n\n{USAGE}", words.join(" "))),
    }
}

/// The directory a new orchestrator for `project` starts in: its stored
/// repo (or its newest task's). `default` may fall back to `cwd`.
pub(crate) fn start_repo(db: &Db, project: &str, cwd: &Path) -> Result<PathBuf, String> {
    match known_repo(db, project) {
        Some(r) => Ok(r),
        None if project == "default" => Ok(cwd.to_path_buf()),
        None => Err(format!("project {project} has no repo yet; run orchestra project repo <dir> --project {project} first")),
    }
}

/// Move `s`'s files in `dir` from `<name>` to `<name>-<id8>` and rename it,
/// so a new orchestrator can take the name and this one is never adopted.
/// Returns the new directory.
pub(crate) fn move_aside_in(dir: &Path, s: &mut Session) -> Result<PathBuf, String> {
    let id8: String = s.id.chars().take(8).collect();
    let name = format!("{}-{id8}", s.name);
    move_to_in(dir, s, &name)
}

/// Move `s`'s files in `dir` to `<name>` and rename it. When its state
/// cannot be written the directory gets its old name back. Returns the new
/// directory.
fn move_to_in(dir: &Path, s: &mut Session, name: &str) -> Result<PathBuf, String> {
    let old = dir.join(&s.name);
    s.name = name.to_string();
    let new = dir.join(&s.name);
    let json = serde_json::to_string_pretty(&*s).map_err(|e| e.to_string())?;
    std::fs::rename(&old, &new).map_err(|e| format!("cannot move {}: {e}", old.display()))?;
    if let Err(e) = std::fs::write(new.join("state.json"), json) {
        let _ = std::fs::rename(&new, &old);
        return Err(format!("cannot write {}: {e}", new.display()));
    }
    Ok(new)
}

/// A project name: 1–40 letters, digits, `-`, `_` or spaces, and not `All`
/// (the board's tab for every project).
pub(crate) fn check_project_name(name: &str) -> Result<String, String> {
    let n = name.trim();
    if n.is_empty() {
        return Err("a project needs a name".into());
    }
    if n.chars().count() > 40 {
        return Err("a project name has at most 40 characters".into());
    }
    if !n
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | ' '))
    {
        return Err(format!(
            "project names use letters, digits, -, _ and spaces: {n}"
        ));
    }
    if n.eq_ignore_ascii_case("all") {
        return Err("All is the board's tab for every project; pick another name".into());
    }
    Ok(n.to_string())
}

/// Create project `name`, with `repo` (canonical) as its orchestrator's
/// directory when given.
pub(crate) fn create_project(db: &Db, name: &str, repo: Option<&str>) -> Result<(), String> {
    if db.list_projects().iter().any(|p| p == name) {
        return Err(format!("project {name} already exists"));
    }
    db.ensure_project(name)
        .map_err(|e| format!("project DB write failed: {e}"))?;
    if let Some(d) = repo {
        db.set_lead(name, "", d)
            .map_err(|e| format!("lead DB write failed: {e}"))?;
    }
    Ok(())
}

/// What `rename_project` did.
pub struct Renamed {
    /// The new name, as stored.
    pub name: String,
    /// Tasks that changed project.
    pub tasks: usize,
    /// The project's orchestrator, under its new tmux name.
    pub lead: Option<Session>,
}

/// The tmux calls a rename makes, so tests can run it without tmux.
pub(crate) struct RenameOps<'a> {
    pub exists: &'a dyn Fn(&str) -> bool,
    pub rename: &'a dyn Fn(&str, &str) -> bool,
}

/// Rename project `old` to `new` (see `Db::rename_project`), and its
/// orchestrator's session with it: the agent keeps running, in the same
/// conversation. Never waits: refused while a message is being sent to either
/// project's orchestrator.
pub fn rename_project(db: &mut Db, old: &str, new: &str, merge: bool) -> Result<Renamed, String> {
    let new = check_project_name(new)?;
    let mut names = vec![tmux_name(old), tmux_name(&new)];
    names.dedup();
    let busy = "a message is being sent to the project's orchestrator; try again in a few seconds";
    let mut locks = Vec::new();
    for n in &names {
        locks.push(try_lock(n)?.ok_or(busy)?);
    }
    let lead = session(db, old);
    // Most messages hold only the delivery lock: a sender that missed the
    // agent under its old name would start a second one.
    let mut names = vec![tmux_name(&new)];
    names.extend(lead.as_ref().map(|s| s.name.clone()));
    names.dedup();
    for n in &names {
        locks.push(commands::try_stop_lock(n).ok_or(busy)?);
    }
    let target_lead = session(db, &new);
    let ops = RenameOps {
        exists: &session::tmux_alive,
        rename: &session::rename_tmux,
    };
    let dir = crate::paths::sessions_dir();
    rename_project_in(&dir, db, (old, &new, merge), (lead, target_lead), &ops)
}

/// `rename_project` with the sessions directory, both projects'
/// orchestrators and tmux passed in; the caller holds the locks.
pub(crate) fn rename_project_in(
    dir: &Path,
    db: &mut Db,
    (old, new, merge): (&str, &str, bool),
    (mut lead, target_lead): (Option<Session>, Option<Session>),
    ops: &RenameOps,
) -> Result<Renamed, String> {
    if old == new {
        return Err(format!("project {old} already has that name"));
    }
    if merge && target_lead.is_some() {
        return Err(format!("project {new} has its own orchestrator; stop it first: orchestra project forget --project \"{new}\""));
    }
    let tasks = db.rename_project(old, new, merge, || match &mut lead {
        Some(s) => rename_lead(dir, s, old, new, ops),
        None => Ok(()),
    })?;
    Ok(Renamed {
        name: new.to_string(),
        tasks,
        lead,
    })
}

/// Give `s`, the orchestrator of `old`, the tmux name, files and title of
/// `new`'s. On an error everything is as it was.
fn rename_lead(
    dir: &Path,
    s: &mut Session,
    old: &str,
    new: &str,
    ops: &RenameOps,
) -> Result<(), String> {
    let from = s.name.clone();
    let to = tmux_name(new);
    // A title Rohan typed stays.
    if s.title.as_deref() == Some(lead_title(old).as_str()) {
        s.title = Some(lead_title(new));
    }
    if from == to {
        // `gpu` to `GPU`: only the title changes.
        let json = serde_json::to_string_pretty(&*s).map_err(|e| e.to_string())?;
        let path = dir.join(&from).join("state.json");
        return std::fs::write(&path, json)
            .map_err(|e| format!("cannot write {}: {e}", path.display()));
    }
    if (ops.exists)(&to) {
        return Err(in_use(&to));
    }
    if dir.join(&to).exists() {
        return Err(format!(
            "{} belongs to another session; delete that session first",
            dir.join(&to).display()
        ));
    }
    let running = (ops.exists)(&from);
    if running && !(ops.rename)(&from, &to) {
        return Err(format!("tmux could not rename session {from} to {to}"));
    }
    if let Err(e) = move_to_in(dir, s, &to) {
        if running {
            (ops.rename)(&to, &from);
        }
        return Err(e);
    }
    let ready = |n: &str| dir.join(format!("{n}.ready"));
    let _ = std::fs::rename(ready(&from), ready(&to));
    Ok(())
}

/// What a running orchestrator is told: its system prompt has the old name
/// until it is next resumed.
pub fn renamed_text(old: &str, new: &str) -> String {
    format!(
        "[orchestra] Project {old} is now named {new}. You are still its orchestrator; \
         your tmux session is {}. Use {new} in commands: {old} no longer exists.",
        tmux_name(new)
    )
}

/// The notice for the renamed project's orchestrator, when it runs. A
/// stopped one reads the new name in its system prompt when it is resumed.
pub fn rename_notice(old: &str, r: &Renamed) -> Option<(Session, String)> {
    let s = r.lead.as_ref()?;
    commands::agent_alive(&s.name).then(|| (s.clone_for_read(), renamed_text(old, &r.name)))
}

/// `dir` as a project's repo is stored: an existing directory, in full.
pub(crate) fn repo_dir(dir: &Path) -> Result<String, String> {
    let d = std::fs::canonicalize(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if !d.is_dir() {
        return Err(format!("{} is not a directory", d.display()));
    }
    Ok(d.to_string_lossy().to_string())
}

/// Set the directory (from `repo_dir`) `project`'s orchestrator starts in.
pub(crate) fn set_repo(db: &Db, project: &str, dir: &str) -> Result<(), String> {
    let res = if db.lead(project).is_some() {
        db.set_lead_repo(project, dir)
    } else {
        // No orchestrator yet: an empty session id names none, and
        // `ensure` replaces the row when it starts one.
        db.set_lead(project, "", dir)
    };
    res.map_err(|e| format!("lead DB write failed: {e}"))
}

/// Stop and drop `project`'s orchestrator; the next message starts a new
/// one. Returns where its files are now, None when it has none.
pub(crate) fn forget(db: &Db, project: &str) -> Result<Option<PathBuf>, String> {
    let Some(mut s) = session(db, project) else {
        return Ok(None);
    };
    commands::end_agent(&s);
    let _ = db.remote_want_end(&s.id);
    let moved_to = move_aside_in(&crate::paths::sessions_dir(), &mut s)?;
    // Keep the repo for the next one.
    let repo = db.lead(project).map(|r| r.repo).unwrap_or_default();
    db.set_lead(project, "", &repo)
        .map_err(|e| format!("lead DB write failed: {e}"))?;
    crate::artifact::end_of_session(db, &s.id, "its orchestrator was forgotten");
    Ok(Some(moved_to))
}

/// Delete project `name` (see `Db::delete_project`) and stop its
/// orchestrator. Returns how many finished tasks moved to `default`.
pub(crate) fn delete_project(db: &mut Db, name: &str) -> Result<usize, String> {
    let lead = session(db, name);
    let moved = db.delete_project(name)?;
    if let Some(mut s) = lead {
        commands::end_agent(&s);
        let _ = db.remote_want_end(&s.id);
        // A project created later with this name must not adopt it.
        move_aside_in(&crate::paths::sessions_dir(), &mut s)?;
    }
    Ok(moved)
}

/// Only Rohan's shell and project orchestrators manage projects.
fn may_manage_projects(db: &Db, current: Option<&Session>) -> Result<(), String> {
    match current {
        Some(s) if db.lead_of_session(&s.id).is_none() && db.task_for_session(&s.id).is_some() => {
            Err("only Rohan or a project orchestrator manages projects".into())
        }
        _ => Ok(()),
    }
}

/// The project named by `--project`, else the one this session leads, else
/// this session's task's project, else `default`.
fn this_project(db: &Db, flag: Option<String>, current: Option<&Session>) -> String {
    flag.or_else(|| current.and_then(|s| db.lead_of_session(&s.id)))
        .or_else(|| {
            current
                .and_then(|s| db.task_for_session(&s.id))
                .map(|(t, _)| t.project)
        })
        .unwrap_or_else(|| "default".into())
}

/// Who relays `orchestra project tell`: None for Rohan's shell (no
/// session), Some(<its project>) for a project orchestrator of any
/// project. Other sessions may not tell a task.
pub(crate) fn tell_via(db: &Db, session_id: Option<&str>) -> Result<Option<String>, String> {
    match session_id {
        None => Ok(None),
        Some(id) => db
            .lead_of_session(id)
            .map(Some)
            .ok_or_else(|| "only Rohan or a project orchestrator can tell a task".to_string()),
    }
}

/// Record a told text as Rohan's words, which the task's orchestrator may
/// quote as an approval; returns its id. `via`: as `tell_via` returns it.
pub(crate) fn record_tell(
    db: &Db,
    task_id: &str,
    via: Option<&str>,
    text: &str,
) -> Result<Option<i64>, String> {
    let via = match via {
        Some(p) => format!("through the {p} project orchestrator"),
        None => "from his shell".to_string(),
    };
    db.add_rohan_message(task_id, text, &via, "")
        .map_err(|e| format!("task DB write failed: {e}"))
}

/// The result of a tell. After an error, also when it is not known whether
/// the text arrived, its record `id` is removed: Rohan says it again.
fn settle_tell<E: std::fmt::Display>(
    db: &Db,
    id: Option<i64>,
    sent: Result<(), E>,
) -> Result<(), String> {
    let Err(e) = sent else {
        return Ok(());
    };
    let mut why = format!("Not told: {e}");
    if let Some(Err(e)) = id.map(|id| db.remove_rohan_message(id)) {
        why.push_str(&format!(" (and its record was not removed: {e})"));
    }
    Err(why)
}

/// The session that may ask Rohan: a project's orchestrator or a task's.
fn may_ask(db: &Db, session_id: Option<&str>) -> Result<String, String> {
    let id = session_id.ok_or("ask runs inside an orchestrator's session")?;
    let role = db.task_for_session(id).map(|(_, role)| role);
    if db.lead_of_session(id).is_some() || role == Some(Role::Orchestrator) {
        Ok(id.to_string())
    } else {
        Err("only an orchestrator asks Rohan; tell your task's orchestrator".into())
    }
}

/// What the project's orchestrator hears of a task's question. It may run on
/// instructions from before `project ask`.
fn asks_text(question: &str) -> String {
    format!(
        "asks Rohan: {question} (This has notified him already: tell him, but do not run \
         orchestra project ask for it.)"
    )
}

/// Tell the orchestrator of this task's project `text` about the task.
fn notify_project(db: &Db, current: Option<&Session>, text: &str) -> Result<(), String> {
    let (t, _) = current
        .and_then(|s| db.task_for_session(&s.id))
        .ok_or("notify runs inside a task's session")?;
    clear_reply_owed(&t.id);
    let p = t.project.clone();
    let phases = db.phases();
    let msg = notice_text(&task_title(db, &t), &t.id, phases.label(&t.phase), text);
    let Some(s) = session(db, &p) else {
        return Err(format!(
            "The {p} project has no orchestrator; tell Rohan here."
        ));
    };
    match outbox::notify(db, &s, &msg) {
        Told::Sent => println!("Told the {p} orchestrator."),
        Told::Held if commands::agent_alive(&s.name) => println!("{}", task::held_on_question(&p)),
        Told::Held => println!("Queued for the {p} orchestrator: Rohan sees it in its chat now, and orchestra is starting it."),
        Told::Failed(e) => return Err(format!("Not confirmed: {e}")),
    }
    Ok(())
}

pub fn run_cli(args: &[String]) -> Result<(), String> {
    let cmd = parse_cli(args)?;
    let mut db = Db::open_default()?;
    let current = spawn::current_session();
    match cmd {
        Cmd::Status { project } => {
            let p = this_project(&db, project, current.as_ref());
            print!("{}", status_text(&db, &p));
        }
        Cmd::Start { project, text } => {
            let p = this_project(&db, project, current.as_ref());
            let message = match text {
                Some(t) => spawn::cli_message(current.as_ref(), &t),
                None => Message::pasted("Run orchestra project status and wait for Rohan."),
            };
            let cwd = std::env::current_dir().unwrap_or_else(|_| crate::paths::home());
            // Creating a lead needs the project's repo; this shell's directory
            // is often another project's.
            let fallback = if session(&db, &p).is_some() {
                cwd
            } else {
                start_repo(&db, &p, &cwd)?
            };
            let (s, new) = ensure(&mut db, &p, &fallback, &message)?;
            if new {
                println!("Started the {p} orchestrator ({})", s.name);
            } else {
                println!("Sent to the {p} orchestrator ({})", s.name);
            }
        }
        Cmd::Notify { text } => notify_project(&db, current.as_ref(), &text)?,
        Cmd::Ask { text } => {
            let me = may_ask(&db, current.as_ref().map(|s| s.id.as_str()))?;
            let failed = |e| format!("the question was not stored: {e}");
            let Some(text) = text else {
                db.remove_ask(&me).map_err(failed)?;
                println!("The question is settled.");
                return Ok(());
            };
            db.set_ask(&me, &text, session::unix_now())
                .map_err(failed)?;
            // Rohan sees it either way.
            if let Some((t, _)) = db.task_for_session(&me) {
                if session(&db, &t.project).is_some() {
                    let told = notify_project(&db, current.as_ref(), &asks_text(&text));
                    if let Err(e) = told {
                        println!("The {} orchestrator: {e}", t.project);
                    }
                }
            }
            println!("Rohan is asked. Do not ask again; end your turn.");
        }
        Cmd::Tell { task: key, text } => {
            let t = task::resolve(&db, Some(&key))?;
            let via = tell_via(&db, current.as_ref().map(|s| s.id.as_str()))?;
            let mut orch = db
                .orchestrator_of(&t.id)
                .and_then(|id| spawn::find_session(&id))
                .ok_or("the task has no orchestrator session")?;
            let sent_at = session::unix_now();
            let state = std::sync::atomic::AtomicU8::new(commands::SEND_PENDING);
            let message = Message::pasted(&relay_text(via.as_deref(), &text));
            let id = record_tell(&db, &t.id, via.as_deref(), &text)?;
            let sent = commands::resume_and_send(&mut orch, &message, &state);
            settle_tell(&db, id, sent)?;
            let _ = db.remove_ask(&orch.id);
            if via.is_some() {
                set_reply_owed(&t.id, sent_at);
            }
            println!("Told the orchestrator of \"{}\".", orch.display_title());
        }
        Cmd::Repo { dir, project } => {
            let p = this_project(&db, project, current.as_ref());
            let d = repo_dir(&dir)?;
            let running = session(&db, &p);
            set_repo(&db, &p, &d)?;
            match running {
                Some(s) if s.worktree_path != d => println!(
                    "The {p} orchestrator already runs in {}; run orchestra project forget to restart it in {d}.",
                    s.worktree_path
                ),
                _ => println!("The {p} orchestrator now starts in {d}."),
            }
        }
        Cmd::Model { project, set } => {
            if set.is_some() {
                may_manage_projects(&db, current.as_ref())?;
            }
            let p = this_project(&db, project, current.as_ref());
            if !db.list_projects().contains(&p) {
                return Err(format!("no project named {p}"));
            }
            match set {
                Some((phase, spec)) => println!("{}", set_model(&db, &p, &phase, &spec)?),
                None => print!("{}", models_text(&db, &p, &Config::load())),
            }
        }
        Cmd::Create { name, repo } => {
            may_manage_projects(&db, current.as_ref())?;
            let repo = repo.as_deref().map(repo_dir).transpose()?;
            create_project(&db, &name, repo.as_deref())?;
            match repo {
                Some(d) => println!("Created project {name} with repo {d}"),
                None => println!("Created project {name}"),
            }
        }
        Cmd::Delete { name } => {
            may_manage_projects(&db, current.as_ref())?;
            if current
                .as_ref()
                .and_then(|s| db.lead_of_session(&s.id))
                .as_deref()
                == Some(name.as_str())
            {
                return Err("ask another project's orchestrator, or run it from a shell".into());
            }
            let moved = delete_project(&mut db, &name)?;
            println!("Deleted project {name}; moved {moved} finished task(s) to default");
        }
        Cmd::Rename { old, new, merge } => {
            // Unlike delete, a project's own orchestrator may do it: nothing
            // is stopped, so it is not cut off halfway.
            may_manage_projects(&db, current.as_ref())?;
            let r = rename_project(&mut db, &old, &new, merge)?;
            println!("Renamed project {old} to {} ({} task(s)).", r.name, r.tasks);
            let own = current
                .as_ref()
                .is_some_and(|c| r.lead.as_ref().is_some_and(|l| l.id == c.id));
            if own {
                println!("{}", renamed_text(&old, &r.name));
            } else if let Some((s, text)) = rename_notice(&old, &r) {
                match outbox::notify(&db, &s, &text) {
                    Told::Sent => println!("Told its orchestrator ({}).", s.name),
                    Told::Held => println!(
                        "Its orchestrator ({}) hears of it once it can take a message.",
                        s.name
                    ),
                    Told::Failed(e) => println!("Its orchestrator ({}) was not told: {e}", s.name),
                }
            }
        }
        Cmd::Forget { project } => {
            let p = this_project(&db, project, current.as_ref());
            let own = |s: Session| current.as_ref().is_some_and(|c| c.id == s.id);
            if session(&db, &p).is_some_and(own) {
                return Err(
                    "an orchestrator cannot forget itself; Rohan runs this in his own shell".into(),
                );
            }
            let Some(moved_to) = forget(&db, &p)? else {
                println!("The {p} project has no orchestrator.");
                return Ok(());
            };
            println!("Stopped and dropped the {p} orchestrator; its files are in {}. The next message starts a new one.", moved_to.display());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::IngestKind;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn tmux_name_sanitizes() {
        assert_eq!(tmux_name("GPU Manager"), "lead-gpu-manager");
        assert_eq!(tmux_name("orchestra"), "lead-orchestra");
        assert_eq!(tmux_name(&"x".repeat(60)).chars().count(), 40);
    }

    #[test]
    fn texts() {
        assert_eq!(
            notice_text(
                "Dark theme",
                "0123456789abcdef",
                "Plan",
                "plan ready for approval: /x/plan.md"
            ),
            "[orchestra] Dark theme (0123456789abc, Plan): plan ready for approval: /x/plan.md"
        );
        assert_eq!(
            relay_text(Some("orchestra"), "approve the plan"),
            "[orchestra] Rohan, via the orchestra project orchestrator: \"approve the plan\" \
             (Answer with orchestra project notify \"<your answer>\": Rohan reads \
             the project orchestrator, not this session.)"
        );
        assert_eq!(
            relay_text(None, "approve the plan"),
            "[orchestra] Rohan: \"approve the plan\""
        );
        assert_eq!(
            done_text("Dark theme"),
            "[orchestra] Dark theme reached Done."
        );
    }

    #[test]
    fn unanswered_quotes_the_last_message_on_one_line() {
        let told = 1796848494;
        let t = unanswered_text(
            "TPUs",
            "0123456789abcdef",
            "Investigate",
            told,
            "idle",
            Some(("a\n\nb  c", told + 30)),
        );
        assert_eq!(
            t,
            format!(
                "[orchestra] TPUs (0123456789abc, Investigate) did not answer your message \
                 (sent {}) with orchestra project notify; its session is idle. Its last \
                 message ({}): \"a b c\"",
                utc_time(told),
                utc_time(told + 30)
            )
        );
        let none = unanswered_text("T", "0123456789", "Plan", told, "stopped", None);
        assert!(none.ends_with(
            "its session is stopped. It has sent no text message since (it may have run tools)."
        ));
        assert!(!none.contains("last message"));
        let long_text = "x".repeat(2000);
        let long = unanswered_text(
            "T",
            "0123456789",
            "Plan",
            told,
            "idle",
            Some((&long_text, told + 1)),
        );
        assert!(long.ends_with("…\""));
        assert!(!long.contains(&"x".repeat(QUOTE_CHARS + 1)));
        assert_eq!(utc_time(0), "1970-01-01 00:00 UTC");
    }

    #[test]
    fn a_session_at_a_prompt_waits_for_rohan() {
        let doc = || {
            Some(DocStatus {
                state: "in_progress".into(),
                waiting_for: "none".into(),
                round: 1,
            })
        };
        assert_eq!(waits_for(true, doc()), "rohan");
        assert_eq!(waits_for(false, doc()), "none");
        assert_eq!(waits_for(false, None), "-");
        assert_eq!(
            ask_line(Role::Implementer, "impl-1", "Trust this folder? /root"),
            "⚠ implementer impl-1 is stopped at a prompt: Trust this folder? /root"
        );
    }

    #[test]
    fn any_lead_may_tell_any_task() {
        let mut db = Db::open_in_memory().unwrap();
        db.set_lead("gpu", "s-gpu", "/r").unwrap();
        db.create_task("o1", "default", IngestKind::Feature, "plan", None)
            .unwrap();
        assert_eq!(tell_via(&db, None).unwrap(), None);
        assert_eq!(
            tell_via(&db, Some("s-gpu")).unwrap().as_deref(),
            Some("gpu")
        );
        assert!(tell_via(&db, Some("o1"))
            .unwrap_err()
            .contains("only Rohan or a project orchestrator"));
        assert!(relay_text(Some("gpu"), "hi").starts_with(
            "[orchestra] Rohan, via the gpu project orchestrator: \"hi\" (Answer with"
        ));
    }

    #[test]
    fn parses_ask() {
        let ask = |text: Option<&str>| Cmd::Ask {
            text: text.map(String::from),
        };
        let parse = |a: &[&str]| parse_cli(&args(a));
        assert_eq!(
            parse(&["ask", "Red", "or blue?"]),
            Ok(ask(Some("Red or blue?")))
        );
        assert_eq!(parse(&["ask", "--clear"]), Ok(ask(None)));
        for wrong in [
            &["ask"][..],
            &["ask", "  "],
            &["ask", "--clear", "Red?"],
            &["ask", "--project", "web", "Red?"],
            &["notify", "--clear"],
        ] {
            assert!(parse(wrong).is_err(), "{wrong:?}");
        }
    }

    #[test]
    fn unknown_options_are_refused() {
        for wrong in [
            &["create", "-x"][..],
            &["rename", "web", "-y"],
            &["start", "-x"],
        ] {
            let e = parse_cli(&args(wrong)).unwrap_err();
            assert!(e.starts_with("unknown option: -"), "{wrong:?}: {e}");
        }
        for wrong in [
            &["create", "foo"][..],
            &["delete", "zoo"],
            &["rename", "foo", "zoo"],
            &["tell", "abc12345", "hi"],
        ] {
            let e = parse_cli(&args(&[wrong, &["--project", "web"]].concat())).unwrap_err();
            assert_eq!(e, format!("{} does not take --project", wrong[0]));
        }
        assert_eq!(
            parse_cli(&args(&["notify", "- done"])),
            Ok(Cmd::Notify {
                text: "- done".into()
            })
        );
        assert_eq!(
            parse_cli(&args(&["start", "- look"])),
            Ok(Cmd::Start {
                project: None,
                text: Some("- look".into())
            })
        );
    }

    #[test]
    fn a_question_is_asked_once() {
        let told = asks_text("Red or blue?");
        assert!(told.starts_with("asks Rohan: Red or blue? (This has notified him already"));
        let rules = include_str!("../templates/roles/project-orchestrator.md");
        assert!(rules.contains("Approvals and questions of tasks (`asks Rohan: …`)"));
    }

    #[test]
    fn only_an_orchestrator_asks() {
        let mut db = Db::open_in_memory().unwrap();
        db.set_lead("gpu", "lead", "/r").unwrap();
        let t = db
            .create_task("orch", "default", IngestKind::Feature, "plan", None)
            .unwrap();
        db.add_member(&t.id, "impl", Role::Implementer).unwrap();
        assert!(may_ask(&db, Some("lead")).is_ok() && may_ask(&db, Some("orch")).is_ok());
        for other in ["impl", "no task"] {
            let e = may_ask(&db, Some(other)).unwrap_err();
            assert!(e.starts_with("only an orchestrator asks Rohan"), "{e}");
        }
        assert!(may_ask(&db, None).is_err());
    }

    #[test]
    fn a_tell_is_recorded_as_rohans_words() {
        let mut db = Db::open_in_memory().unwrap();
        let t = db
            .create_task("o1", "default", IngestKind::Feature, "plan", None)
            .unwrap();
        record_tell(&db, &t.id, Some("gpu"), "approve the plan").unwrap();
        record_tell(&db, &t.id, None, "merge it").unwrap();
        let m = db.rohan_messages(&t.id, "plan");
        let got: Vec<(&str, &str)> = m.iter().map(|m| (&*m.text, &*m.via)).collect();
        assert_eq!(
            got,
            [
                ("merge it", "from his shell"),
                ("approve the plan", "through the gpu project orchestrator"),
            ]
        );
    }

    #[test]
    fn a_failed_tell_cannot_be_quoted() {
        let mut db = Db::open_in_memory().unwrap();
        let t = db
            .create_task("o1", "default", IngestKind::Feature, "plan", None)
            .unwrap();
        let tell = |text: &str| record_tell(&db, &t.id, None, text).unwrap();
        settle_tell(&db, tell("go"), Ok::<(), String>(())).unwrap();
        let e = settle_tell(&db, tell("merge it"), Err("agent exited")).unwrap_err();
        assert_eq!(e, "Not told: agent exited");
        let m = db.rohan_messages(&t.id, "merge");
        assert_eq!(m.len(), 1, "{m:?}");
        assert_eq!(m[0].text, "go");
    }

    #[test]
    fn current_doc_is_review_from_review_on() {
        let dir = tempfile::tempdir().unwrap();
        let phases = Phases::seed();
        let mut db = Db::open_in_memory().unwrap();
        let mut t = db
            .create_task("o1", "default", IngestKind::Feature, "plan", None)
            .unwrap();
        std::fs::write(
            dir.path().join("plan.md"),
            "> status: ready; waiting_for: rohan; round: 1\n\n# P\n",
        )
        .unwrap();
        assert!(needs_rohan_in(dir.path(), &phases, &t, &HashMap::new()));
        t.phase = "review".into();
        assert!(
            !needs_rohan_in(dir.path(), &phases, &t, &HashMap::new()),
            "review.md is missing"
        );
        std::fs::write(
            dir.path().join("review.md"),
            "> status: in_progress; waiting_for: reviewer; round: 1\n",
        )
        .unwrap();
        assert!(!needs_rohan_in(dir.path(), &phases, &t, &HashMap::new()));
        assert_eq!(
            current_doc_status_in(dir.path(), &phases, &t)
                .unwrap()
                .waiting_for,
            "reviewer"
        );
        t.phase = "done".into();
        assert_eq!(
            current_doc_status_in(dir.path(), &phases, &t)
                .unwrap()
                .waiting_for,
            "reviewer"
        );
    }

    #[test]
    fn approval_answers_waiting_for_rohan_until_the_doc_is_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let phases = Phases::seed();
        let mut db = Db::open_in_memory().unwrap();
        let t = db
            .create_task("o1", "default", IngestKind::Feature, "investigate", None)
            .unwrap();
        let plan = dir.path().join("plan.md");
        std::fs::write(
            &plan,
            "> status: ready; waiting_for: rohan; round: 1\n\n# P\n",
        )
        .unwrap();
        let written = std::fs::metadata(&plan)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert!(needs_rohan_in(
            dir.path(),
            &phases,
            &t,
            &db.last_approvals()
        ));
        // A merge approval does not answer plan.md.
        db.record_approval(&t.id, "merge", "merge it", false)
            .unwrap();
        assert!(needs_rohan_in(
            dir.path(),
            &phases,
            &t,
            &db.last_approvals()
        ));
        db.record_approval(&t.id, "plan", "remove all of them", false)
            .unwrap();
        assert!(
            !needs_rohan_in(dir.path(), &phases, &t, &db.last_approvals()),
            "approved, still in Investigate"
        );
        // plan.md rewritten after the approval (a new round): asks again.
        let mut later = HashMap::new();
        later.insert((t.id.clone(), "plan".to_string()), written - 1);
        assert!(needs_rohan_in(dir.path(), &phases, &t, &later));
    }

    #[test]
    fn task_state_names_the_working_roles() {
        use Role::*;
        // The orchestrator sits idle while its tester works.
        assert_eq!(
            task_state(&[(Orchestrator, "idle"), (Tester, "working")]),
            "working (tester)"
        );
        assert_eq!(
            task_state(&[
                (Orchestrator, "working"),
                (Implementer, "stopped"),
                (Reviewer, "working")
            ]),
            "working (orchestrator, reviewer)"
        );
        // A session asking a question comes first.
        assert_eq!(
            task_state(&[
                (Orchestrator, "idle"),
                (Tester, "working"),
                (Reviewer, "waiting")
            ]),
            "waiting (reviewer)"
        );
        // Then one whose last turn failed.
        assert_eq!(
            task_state(&[(Orchestrator, "working"), (Tester, "failing")]),
            "failing (tester)"
        );
        assert_eq!(
            task_state(&[
                (Orchestrator, "working"),
                (Tester, "failing"),
                (Reviewer, "waiting")
            ]),
            "waiting (reviewer)"
        );
        // Idle only when no session works.
        assert_eq!(
            task_state(&[
                (Orchestrator, "idle"),
                (Tester, "idle"),
                (Implementer, "stopped")
            ]),
            "idle"
        );
        assert_eq!(task_state(&[(Tester, "idle")]), "stopped");
        assert_eq!(task_state(&[]), "stopped");
    }

    #[test]
    fn since_shows_the_time_today_else_the_date() {
        let now = 1_765_000_000;
        assert_eq!(since(now - 60, now).len(), 5, "{}", since(now - 60, now));
        assert!(
            since(now - 3 * 86_400, now).contains(' '),
            "{}",
            since(now - 3 * 86_400, now)
        );
    }

    #[test]
    fn status_text_lists_open_and_done() {
        let mut db = Db::open_in_memory().unwrap();
        let a = db
            .create_task("o1", "orchestra", IngestKind::Feature, "plan", None)
            .unwrap()
            .id;
        let b = db
            .create_task("o2", "orchestra", IngestKind::Feature, "review", None)
            .unwrap()
            .id;
        db.create_task("o3", "other", IngestKind::Feature, "plan", None)
            .unwrap();
        db.set_lead("orchestra", "lead-sess", "/r").unwrap();
        db.set_lineage(&a, None, Some("lead-sess")).unwrap();
        db.move_phase(&b, "review", "done", None).unwrap();
        let out = status_text(&db, "orchestra");
        assert!(
            out.starts_with("Project orchestra · default mode: in the loop · lead: none\n"),
            "{out}"
        );
        // UUID v7 ids made in the same millisecond share their first 13
        // characters, so check the sections by position.
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 5, "{out}");
        assert!(
            lines[1].starts_with("task") && lines[1].contains("phase since"),
            "{out}"
        );
        let open = lines[2];
        assert!(open.starts_with(&a[..13]), "{open}");
        assert!(
            open.contains("Plan ") && open.contains("in the loop") && open.contains("stopped"),
            "{open}"
        );
        // The phase carries the time the task entered it.
        let at = db.entered_at(&a, "plan").unwrap();
        assert!(open.contains(&format!("Plan {}", since(at, at))), "{open}");
        assert!(open.ends_with(&format!("*{}", &a[..13])), "{open}");
        assert_eq!(lines[3], "Done in the last 7 days:");
        assert_eq!(lines[4], format!("{}  {}", &b[..13], &b[..13]));
        assert!(status_text(&db, "empty").contains("No open tasks."));
        db.set_task_target(&a, crate::switch::Target::parse("claude:opus").as_ref())
            .unwrap();
        let out = status_text(&db, "orchestra");
        let open = out.lines().nth(2).unwrap();
        assert!(
            open.ends_with(&format!("*{} [cc:opus]", &a[..13])),
            "{open}"
        );
        assert!(!out.contains("Own models"), "{out}");
        for (phase, spec) in [("testing", "codex"), ("plan", "claude:haiku")] {
            db.set_project_model("orchestra", phase, Target::parse(spec).as_ref())
                .unwrap();
        }
        let out = status_text(&db, "orchestra");
        assert_eq!(
            out.lines().nth(1).unwrap(),
            "Own models: plan claude:haiku, testing codex"
        );
        assert!(!status_text(&db, "empty").contains("Own models"));
    }

    #[test]
    fn set_and_show_a_projects_model() {
        let db = Db::open_in_memory().unwrap();
        db.ensure_project("web").unwrap();
        let mut plan = db.phases().get("plan").unwrap().clone();
        plan.aliases.push("think".into());
        plan.model = Target::parse("codex");
        db.update_phase(&plan).unwrap();
        db.set_phase_target("review", &Target::parse("claude:opus").unwrap())
            .unwrap();
        assert_eq!(
            set_model(&db, "web", "Implementation", "claude:haiku").unwrap(),
            "New Implementation sessions in web start on Claude Code (haiku). \
             Running sessions and tasks with a model of their own keep theirs."
        );
        set_model(&db, "web", "think", "claude:sonnet").unwrap();
        assert_eq!(
            db.phase_target("web", "plan"),
            Target::parse("claude:sonnet")
        );
        let mut config = Config {
            default_backend: crate::session::Backend::Codex,
            ..Default::default()
        };
        config.set_model(config.default_backend, Some("gpt-6".into()));
        let text = models_text(&db, "web", &config);
        assert!(text.starts_with("Models in project web:\n"), "{text}");
        assert_eq!(text.lines().count(), 1 + db.phases().len());
        let row = |text: &str, key: &str| -> Vec<String> {
            let line = text.lines().find(|l| l.trim().starts_with(key)).unwrap();
            line.split("  ")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        };
        assert_eq!(
            row(&text, "implementation"),
            ["implementation", "claude:haiku", "this project"]
        );
        assert_eq!(
            row(&text, "review"),
            ["review", "claude:opus", "all projects"]
        );
        assert_eq!(row(&text, "testing"), ["testing", "codex:gpt-6", "default"]);
        // Long names keep the columns apart.
        let mut long = db.phases().get("testing").unwrap().clone();
        long.key = "a-phase-with-a-long-key".into();
        long.model = Target::parse("pi:sail/deepseek-ai/DeepSeek-V4.1-Flash");
        db.insert_phase(&long, 1).unwrap();
        let text = models_text(&db, "web", &config);
        assert!(
            text.contains(
                "\n  a-phase-with-a-long-key  pi:sail/deepseek-ai/DeepSeek-V4.1-Flash  all projects\n"
            ),
            "{text}"
        );
        assert_eq!(
            row(&text, "implementation"),
            ["implementation", "claude:haiku", "this project"]
        );
        let other = models_text(&db, "default", &config);
        assert_eq!(row(&other, "plan"), ["plan", "codex", "all projects"]);
        assert_eq!(
            set_model(&db, "web", "plan", "None").unwrap(),
            "Plan in web uses the model of all projects again: Codex."
        );
        assert_eq!(db.phase_target("web", "plan"), Target::parse("codex"));
        let before = db.project_models();
        assert!(set_model(&db, "web", "nope", "claude:opus")
            .unwrap_err()
            .contains("unknown phase"));
        assert!(set_model(&db, "web", "plan", "gpt:x")
            .unwrap_err()
            .contains("unknown model"));
        assert_eq!(db.project_models(), before);
    }

    #[test]
    fn parse() {
        let e = |a: &[&str]| parse_cli(&args(a)).unwrap_err();
        assert!(e(&["notify"]).contains("notify needs a text"));
        assert!(e(&["tell"]).contains("tell needs a task"));
        assert!(e(&["tell", "abc"]).contains("tell needs a task"));
        assert!(e(&["repo"]).contains("repo needs one directory"));
        assert!(e(&["forget", "x"]).contains("unknown command"));
        assert!(e(&["status", "--repo", "/x"]).contains("--repo goes with create"));
        assert!(e(&["delete"]).contains("delete needs a project name"));
        assert_eq!(
            parse_cli(&args(&["create", "web", "site", "--repo", "/src/web"])).unwrap(),
            Cmd::Create {
                name: "web site".into(),
                repo: Some(PathBuf::from("/src/web"))
            }
        );
        assert_eq!(
            parse_cli(&args(&["delete", "web", "site"])).unwrap(),
            Cmd::Delete {
                name: "web site".into()
            }
        );
        assert_eq!(
            parse_cli(&args(&["forget", "--project", "gpu"])).unwrap(),
            Cmd::Forget {
                project: Some("gpu".into())
            }
        );
        assert_eq!(
            parse_cli(&args(&["model"])).unwrap(),
            Cmd::Model {
                project: None,
                set: None
            }
        );
        assert_eq!(
            parse_cli(&args(&["model", "plan", "claude:opus", "--project", "gpu"])).unwrap(),
            Cmd::Model {
                project: Some("gpu".into()),
                set: Some(("plan".into(), "claude:opus".into()))
            }
        );
        assert!(e(&["model", "plan"]).contains("model needs a phase and a model"));
        assert!(e(&["model", "plan", "a", "b"]).contains("model needs a phase and a model"));
        let rename = |old: &str, new: &str, merge| Cmd::Rename {
            old: old.into(),
            new: new.into(),
            merge,
        };
        assert_eq!(
            parse_cli(&args(&["rename", "a", "b"])).unwrap(),
            rename("a", "b", false)
        );
        assert_eq!(
            parse_cli(&args(&["rename", "web site", "site", "--merge"])).unwrap(),
            rename("web site", "site", true)
        );
        assert!(e(&["rename", "a"]).contains("two names"));
        assert!(e(&["rename", "a", "b", "c"]).contains("two names"));
        assert!(e(&["rename", "a", "a/b"]).contains("project names use letters"));
        assert!(e(&["status", "--merge"]).contains("--merge goes with rename"));
        assert!(e(&["bogus"]).contains("unknown command"));
        assert!(e(&["--help"]).starts_with("usage: orchestra project"));
        assert!(e(&["status", "--x"]).contains("unknown option"));
        assert_eq!(
            parse_cli(&args(&["status"])).unwrap(),
            Cmd::Status { project: None }
        );
        assert_eq!(
            parse_cli(&args(&["start", "--project", "gpu", "look", "at", "this"])).unwrap(),
            Cmd::Start {
                project: Some("gpu".into()),
                text: Some("look at this".into())
            }
        );
        assert_eq!(
            parse_cli(&args(&["start"])).unwrap(),
            Cmd::Start {
                project: None,
                text: None
            }
        );
        assert_eq!(
            parse_cli(&args(&["tell", "abc12345", "go", "ahead"])).unwrap(),
            Cmd::Tell {
                task: "abc12345".into(),
                text: "go ahead".into()
            }
        );
        assert_eq!(
            parse_cli(&args(&["notify", "blocked:", "x"])).unwrap(),
            Cmd::Notify {
                text: "blocked: x".into()
            }
        );
    }

    /// Saved sessions by name, live tmux names, and what `ensure_with` did.
    struct Fake {
        saved: Vec<Session>,
        alive: Vec<String>,
        /// tmux sessions that hold a name but run no agent.
        agentless: Vec<String>,
        spawn_err: bool,
        spawned: std::cell::RefCell<Vec<String>>,
        sent: std::cell::RefCell<Vec<(String, String)>>,
    }

    impl Fake {
        fn new(saved: Vec<Session>, alive: &[&str]) -> Self {
            Fake {
                saved,
                alive: alive.iter().map(|s| s.to_string()).collect(),
                agentless: Vec::new(),
                spawn_err: false,
                spawned: Default::default(),
                sent: Default::default(),
            }
        }

        fn run(&self, db: &mut Db, project: &str) -> Result<(Session, bool), String> {
            let alive = |n: &str| self.alive.iter().any(|a| a == n);
            let exists = |n: &str| alive(n) || self.agentless.iter().any(|a| a == n);
            let saved = |k: &str| {
                self.saved
                    .iter()
                    .find(|s| s.id == k || s.name == k)
                    .map(dup)
            };
            let spawn = |s: &Session| {
                self.spawned.borrow_mut().push(s.name.clone());
                if self.spawn_err {
                    Err("boom".to_string())
                } else {
                    Ok(())
                }
            };
            let resume = |_: &mut Session| Ok(());
            let send = |s: &Session, m: &Message| {
                self.sent.borrow_mut().push((s.name.clone(), m.plain()));
                Ok(())
            };
            let save = |_: &Session| {};
            let ops = Ops {
                alive: &alive,
                exists: &exists,
                saved: &saved,
                spawn: &spawn,
                resume: &resume,
                send: &send,
                save: &save,
            };
            let hi = Message::typed("hi");
            ensure_with(db, project, Path::new("/nonexistent-repo"), &hi, &ops)
        }
    }

    /// Session is not Clone; copy it through its saved form.
    fn dup(s: &Session) -> Session {
        serde_json::from_str(&serde_json::to_string(s).unwrap()).unwrap()
    }

    fn sess(name: &str, title: &str) -> Session {
        let mut s = Session::new(
            name.into(),
            String::new(),
            "/r".into(),
            crate::session::Backend::Claude,
        );
        s.title = Some(title.into());
        s
    }

    #[test]
    fn ensure_adopts_its_own_orchestrator_without_a_row() {
        let mut db = Db::open_in_memory().unwrap();
        let orphan = sess("lead-gpu", "gpu orchestrator");
        let f = Fake::new(vec![dup(&orphan)], &["lead-gpu"]);
        let (s, new) = f.run(&mut db, "gpu").unwrap();
        assert!(!new);
        assert_eq!(s.id, orphan.id);
        assert_eq!(db.lead("gpu").unwrap().session_id, orphan.id);
        assert!(f.spawned.borrow().is_empty());
        assert_eq!(
            f.sent.borrow().as_slice(),
            &[("lead-gpu".to_string(), "hi".to_string())]
        );
    }

    #[test]
    fn ensure_refuses_a_name_held_by_something_else() {
        let mut db = Db::open_in_memory().unwrap();
        // Another project whose name sanitizes to the same tmux name.
        let other = sess("lead-gpu", "GPU orchestrator");
        db.set_lead("GPU", &other.id, "/r").unwrap();
        let f = Fake::new(vec![other], &["lead-gpu"]);
        let err = f.run(&mut db, "gpu").unwrap_err();
        assert!(err.contains("tmux session lead-gpu is in use"), "{err}");
        assert!(db.lead("gpu").is_none());
        // A live tmux session orchestra knows nothing about.
        let f = Fake::new(vec![], &["lead-web"]);
        assert!(f.run(&mut db, "web").unwrap_err().contains("in use"));
        // A saved session with another title.
        let f = Fake::new(vec![sess("lead-api", "something else")], &["lead-api"]);
        assert!(f.run(&mut db, "api").unwrap_err().contains("in use"));
        assert!(f.spawned.borrow().is_empty());
    }

    #[test]
    fn ensure_refuses_a_name_held_by_an_agentless_foreign_session() {
        let mut db = Db::open_in_memory().unwrap();
        // A tmux session orchestra knows nothing about, with only a shell.
        let mut f = Fake::new(vec![], &[]);
        f.agentless = vec!["lead-web".into()];
        assert!(f.run(&mut db, "web").unwrap_err().contains("in use"));
        // Another project's orchestrator whose agent exited.
        let other = sess("lead-gpu", "GPU orchestrator");
        db.set_lead("GPU", &other.id, "/r").unwrap();
        let mut f = Fake::new(vec![other], &[]);
        f.agentless = vec!["lead-gpu".into()];
        assert!(f.run(&mut db, "gpu").unwrap_err().contains("in use"));
        // A saved session with another title, agentless.
        let mut f = Fake::new(vec![sess("lead-api", "something else")], &[]);
        f.agentless = vec!["lead-api".into()];
        assert!(f.run(&mut db, "api").unwrap_err().contains("in use"));
        assert!(f.spawned.borrow().is_empty());
    }

    #[test]
    fn ensure_resumes_or_starts() {
        let mut db = Db::open_in_memory().unwrap();
        let f = Fake::new(vec![], &[]);
        let (s, new) = f.run(&mut db, "gpu").unwrap();
        assert!(new);
        assert_eq!(s.name, "lead-gpu");
        assert_eq!(db.lead("gpu").unwrap().session_id, s.id);
        let f = Fake::new(vec![dup(&s)], &["lead-gpu"]);
        let (again, new) = f.run(&mut db, "gpu").unwrap();
        assert!(!new);
        assert_eq!(again.id, s.id);
        assert_eq!(f.sent.borrow().len(), 1);
    }

    #[test]
    fn a_new_orchestrator_uses_its_projects_plan_model() {
        let mut db = Db::open_in_memory().unwrap();
        db.ensure_project("gpu").unwrap();
        db.set_phase_target("plan", &Target::parse("claude:haiku").unwrap())
            .unwrap();
        db.set_project_model("gpu", "plan", Target::parse("claude:opus").as_ref())
            .unwrap();
        for (project, model) in [("gpu", "opus"), ("web", "haiku")] {
            let (s, new) = Fake::new(vec![], &[]).run(&mut db, project).unwrap();
            assert!(new);
            assert_eq!(s.model.as_deref(), Some(model), "{project}");
        }
    }

    #[test]
    fn failed_spawn_drops_only_its_own_row() {
        let mut db = Db::open_in_memory().unwrap();
        let mut f = Fake::new(vec![], &[]);
        f.spawn_err = true;
        let err = f.run(&mut db, "gpu").unwrap_err();
        assert!(err.contains("spawn failed: boom"), "{err}");
        assert!(db.lead("gpu").is_none());
        // A row another caller wrote meanwhile stays.
        db.set_lead("gpu", "winner", "/r").unwrap();
        db.delete_lead_if("gpu", "loser").unwrap();
        assert_eq!(db.lead("gpu").unwrap().session_id, "winner");
    }

    #[test]
    fn create_and_delete_project() {
        let mut db = Db::open_in_memory().unwrap();
        create_project(&db, "web", Some("/src/web")).unwrap();
        assert!(db.list_projects().contains(&"web".to_string()));
        assert_eq!(db.lead("web").unwrap().repo, "/src/web");
        assert_eq!(db.lead("web").unwrap().session_id, "");
        assert_eq!(
            create_project(&db, "web", None).unwrap_err(),
            "project web already exists"
        );
        for bad in ["", "  ", "All", "all", "a/b", "x;rm", &"x".repeat(41)] {
            assert!(check_project_name(bad).is_err(), "{bad:?}");
        }
        assert_eq!(
            check_project_name(" GPU manager_2 ").unwrap(),
            "GPU manager_2"
        );
        assert_eq!(
            db.delete_project("default").unwrap_err(),
            "the default project cannot be deleted"
        );
        let open = db
            .create_task("o1", "web", IngestKind::Feature, "plan", None)
            .unwrap()
            .id;
        let err = db.delete_project("web").unwrap_err();
        assert!(err.contains("project web has 1 open task(s)"), "{err}");
        db.move_phase(&open, "plan", "done", None).unwrap();
        assert_eq!(db.delete_project("web").unwrap(), 1);
        assert!(!db.list_projects().contains(&"web".to_string()));
        assert!(db.lead("web").is_none());
        assert_eq!(db.load_tasks()[&open].project, "default");
        assert!(db
            .delete_project("web")
            .unwrap_err()
            .contains("no project named web"));
    }

    #[test]
    fn start_needs_a_repo_for_a_new_lead() {
        let db = Db::open_in_memory().unwrap();
        create_project(&db, "web", None).unwrap();
        let cwd = Path::new("/somewhere");
        let err = start_repo(&db, "web", cwd).unwrap_err();
        assert_eq!(
            err,
            "project web has no repo yet; run orchestra project repo <dir> --project web first"
        );
        assert_eq!(start_repo(&db, "default", cwd).unwrap(), cwd);
        db.set_lead("web", "", "/src/web").unwrap();
        assert_eq!(
            start_repo(&db, "web", cwd).unwrap(),
            PathBuf::from("/src/web")
        );
    }

    #[test]
    fn recreated_project_gets_a_new_orchestrator() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open_in_memory().unwrap();
        create_project(&db, "web", Some("/src/web")).unwrap();
        let (mut old, _) = Fake::new(vec![], &[]).run(&mut db, "web").unwrap();
        std::fs::create_dir_all(dir.path().join(&old.name)).unwrap();
        // What delete does: drop the project, move the lead's files aside.
        db.delete_project("web").unwrap();
        let moved = move_aside_in(dir.path(), &mut old).unwrap();
        assert!(!dir.path().join("lead-web").exists());
        let on_disk: Session =
            serde_json::from_str(&std::fs::read_to_string(moved.join("state.json")).unwrap())
                .unwrap();
        assert_eq!(on_disk.name, old.name);
        assert!(old.name.starts_with("lead-web-"), "{}", old.name);
        create_project(&db, "web", Some("/src/web")).unwrap();
        let f = Fake::new(vec![old], &[]);
        let saved_id = f.saved[0].id.clone();
        let (s, new) = f.run(&mut db, "web").unwrap();
        assert!(new, "a new session, not the deleted project's");
        assert_ne!(s.id, saved_id);
        assert_eq!(s.name, "lead-web");
    }

    /// `rename_project_in` with the live tmux names in `live`.
    fn rename_with(
        dir: &Path,
        db: &mut Db,
        (old, new, merge): (&str, &str, bool),
        lead: Option<Session>,
        target_lead: Option<Session>,
        live: &std::cell::RefCell<Vec<String>>,
    ) -> Result<Renamed, String> {
        let ops = RenameOps {
            exists: &|n| live.borrow().iter().any(|l| l == n),
            rename: &|from, to| {
                for l in live.borrow_mut().iter_mut().filter(|l| *l == from) {
                    *l = to.to_string();
                }
                true
            },
        };
        rename_project_in(dir, db, (old, new, merge), (lead, target_lead), &ops)
    }

    fn live(names: &[&str]) -> std::cell::RefCell<Vec<String>> {
        std::cell::RefCell::new(names.iter().map(|n| n.to_string()).collect())
    }

    fn write_state(dir: &Path, s: &Session) {
        std::fs::create_dir_all(dir.join(&s.name)).unwrap();
        let json = serde_json::to_string(s).unwrap();
        std::fs::write(dir.join(&s.name).join("state.json"), json).unwrap();
        std::fs::write(dir.join(format!("{}.ready", s.name)), "").unwrap();
    }

    fn read_state(dir: &Path, name: &str) -> Session {
        let json = std::fs::read_to_string(dir.join(name).join("state.json")).unwrap();
        serde_json::from_str(&json).unwrap()
    }

    /// Project `project` with an orchestrator titled `title`, its files in
    /// a temp dir.
    fn led(project: &str, title: &str) -> (tempfile::TempDir, Db, Session) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_in_memory().unwrap();
        let lead = sess(&tmux_name(project), title);
        write_state(dir.path(), &lead);
        db.set_lead(project, &lead.id, "/r").unwrap();
        (dir, db, lead)
    }

    #[test]
    fn rename_keeps_the_orchestrator() {
        let (tmp, mut db, lead) = led("web", "web orchestrator");
        let dir = tmp.path();
        let id = lead.id.clone();
        let live = live(&["lead-web"]);
        let names = ("web", "web site", false);
        let r = rename_with(dir, &mut db, names, Some(lead), None, &live).unwrap();
        assert_eq!(*live.borrow(), ["lead-web-site"]);
        let lead = r.lead.unwrap();
        for s in [&lead, &read_state(dir, "lead-web-site")] {
            assert_eq!(s.id, id);
            assert_eq!(s.name, "lead-web-site");
            assert_eq!(s.title.as_deref(), Some("web site orchestrator"));
        }
        assert!(!dir.join("lead-web").exists());
        assert!(!dir.join("lead-web.ready").exists());
        assert!(dir.join("lead-web-site.ready").exists());
        assert_eq!(db.lead("web site").unwrap().session_id, id);
        // The next message goes to it, not to a new one.
        let f = Fake::new(vec![lead], &["lead-web-site"]);
        let (s, new) = f.run(&mut db, "web site").unwrap();
        assert!(!new);
        assert_eq!(s.id, id);
    }

    #[test]
    fn rename_a_stopped_orchestrator() {
        let (tmp, mut db, lead) = led("web", "web orchestrator");
        let ops = RenameOps {
            exists: &|_| false,
            rename: &|_, _| panic!("no tmux session to rename"),
        };
        let names = ("web", "site", false);
        rename_project_in(tmp.path(), &mut db, names, (Some(lead), None), &ops).unwrap();
        assert_eq!(read_state(tmp.path(), "lead-site").name, "lead-site");
        assert!(!tmp.path().join("lead-web").exists());
    }

    #[test]
    fn rename_keeps_a_typed_title_and_a_same_tmux_name() {
        for (title, want) in [
            ("My GPUs", "My GPUs"),
            ("gpu orchestrator", "GPU orchestrator"),
        ] {
            let (tmp, mut db, lead) = led("gpu", title);
            let live = live(&["lead-gpu"]);
            let names = ("gpu", "GPU", false);
            let r = rename_with(tmp.path(), &mut db, names, Some(lead), None, &live).unwrap();
            assert_eq!(*live.borrow(), ["lead-gpu"]);
            for s in [&r.lead.unwrap(), &read_state(tmp.path(), "lead-gpu")] {
                assert_eq!(s.name, "lead-gpu");
                assert_eq!(s.title.as_deref(), Some(want));
            }
        }
    }

    #[test]
    fn rename_refuses_a_taken_name() {
        let (tmp, mut db, lead) = led("web", "web orchestrator");
        let dir = tmp.path();
        let names = ("web", "site", false);
        let unchanged = |db: &Db| {
            assert_eq!(db.lead("web").unwrap().session_id, lead.id);
            let s = read_state(dir, "lead-web");
            assert_eq!(s.name, "lead-web");
            assert_eq!(s.title.as_deref(), Some("web orchestrator"));
        };
        let err = |r: Result<Renamed, String>| r.err().unwrap();

        let taken = live(&["lead-web", "lead-site"]);
        let e = err(rename_with(
            dir,
            &mut db,
            names,
            Some(dup(&lead)),
            None,
            &taken,
        ));
        assert!(e.contains("in use"), "{e}");
        unchanged(&db);

        std::fs::create_dir(dir.join("lead-site")).unwrap();
        let free = live(&["lead-web"]);
        let e = err(rename_with(
            dir,
            &mut db,
            names,
            Some(dup(&lead)),
            None,
            &free,
        ));
        assert!(e.contains("belongs to another session"), "{e}");
        unchanged(&db);
        std::fs::remove_dir(dir.join("lead-site")).unwrap();

        let ops = RenameOps {
            exists: &|n| n == "lead-web",
            rename: &|_, _| false,
        };
        let leads = (Some(dup(&lead)), None);
        let e = err(rename_project_in(dir, &mut db, names, leads, &ops));
        assert!(e.contains("tmux could not rename"), "{e}");
        unchanged(&db);
    }

    #[test]
    fn rename_undoes_tmux_when_the_files_cannot_move() {
        let (tmp, mut db, lead) = led("web", "web orchestrator");
        std::fs::remove_dir_all(tmp.path().join("lead-web")).unwrap();
        let live = live(&["lead-web"]);
        let names = ("web", "site", false);
        assert!(rename_with(tmp.path(), &mut db, names, Some(lead), None, &live).is_err());
        assert_eq!(*live.borrow(), ["lead-web"]);
        assert!(db.lead("web").is_some());
    }

    #[test]
    fn rename_merge_needs_a_target_without_an_orchestrator() {
        let (tmp, mut db, lead) = led("web", "web orchestrator");
        for (s, p) in [("o1", "web"), ("o2", "site")] {
            db.create_task(s, p, IngestKind::Feature, "plan", None)
                .unwrap();
        }
        let live = live(&["lead-web"]);
        let names = ("web", "site", true);
        let target = Some(sess("lead-site", "site orchestrator"));
        let e = rename_with(tmp.path(), &mut db, names, Some(dup(&lead)), target, &live)
            .err()
            .unwrap();
        assert!(e.contains("orchestra project forget"), "{e}");
        let r = rename_with(tmp.path(), &mut db, names, Some(lead), None, &live).unwrap();
        assert_eq!(r.tasks, 1);
        assert_eq!(db.load_tasks().len(), 2);
        assert!(db.load_tasks().values().all(|t| t.project == "site"));
    }

    #[test]
    fn who_may_manage_projects() {
        let mut db = Db::open_in_memory().unwrap();
        let lead = sess("lead-web", "web orchestrator");
        db.set_lead("web", &lead.id, "/r").unwrap();
        let orch = sess("fix-it", "Fix it");
        db.create_task(&orch.id, "web", IngestKind::Feature, "plan", None)
            .unwrap();
        assert!(may_manage_projects(&db, None).is_ok());
        assert!(may_manage_projects(&db, Some(&lead)).is_ok());
        assert!(may_manage_projects(&db, Some(&orch)).is_err());
    }
}
