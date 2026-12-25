// cleanup.rs — stop a task's agents when their work is done, and clean up a
// task when it moves to Done. Never deletes records: only tmux sessions,
// the task's worktrees (uncommitted work is committed to the branch first),
// merged branches (unmerged ones are kept), and an oversized shared cargo
// build dir. `orchestra watch` runs it (`tick`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use crate::app::{classify_pane, has_background_work, pane_capture, PaneState};
use crate::cargo_share;
use crate::db::{CleanupRow, Db, Member, TaskRecord, WorkerBrief};
use crate::docs::{self, DocStatus};
use crate::docwatch;
use crate::paths;
use crate::phases::Phases;
use crate::remote::{self, Saved};
use crate::session::{self, Session, StopReason};
use crate::spawn;
use crate::task::Role;
use crate::worktree;

/// Where every cleanup action is logged.
pub fn log_path() -> PathBuf {
    paths::state_dir().join("logs/cleanup.log")
}

/// Append one line, prefixed with the local time, to cleanup.log. Errors
/// are ignored; nothing is written from tests.
pub(crate) fn log(line: &str) {
    use std::io::Write;
    if cfg!(test) {
        return;
    }
    let p = log_path();
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&p)
    {
        let _ = writeln!(
            f,
            "{} {line}",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
        );
    }
}

/// First 8 characters of a task id, for log lines.
fn short(task_id: &str) -> &str {
    task_id.get(..8).unwrap_or(task_id)
}

/// What the documents of a task say about one of its sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemberDocs {
    /// A document waits on it.
    pub waited_on: bool,
    /// Its own briefs all say done; without one, its role's document does.
    pub done: bool,
}

/// `MemberDocs` of the session `id` with `role`, for the task whose directory is `dir`.
///
/// Whom a status line waits on is docwatch::waiting_role's rule (`blocked`
/// waits on the orchestrator, `draft` on nobody). One of the four documents
/// waits on every session of the role; a worker's own brief only on the
/// session of the role it was handed to, or on all when none was. An own
/// brief without a readable status line is not done; one that was deleted
/// is ignored.
pub fn member_docs(dir: &Path, briefs: &[WorkerBrief], id: &str, role: Role) -> MemberDocs {
    let is_done = |st: Option<&DocStatus>| st.is_some_and(|st| st.state == "done");
    let mut waited_on = false;
    let mut own_done: Option<bool> = None;
    for (i, doc) in docs::watched(dir, briefs).iter().enumerate() {
        let st = docs::read_status(&doc.path);
        let handed = || briefs.iter().filter(|b| b.path == doc.key);
        if st.as_ref().and_then(docwatch::waiting_role) == Some(role) {
            let mut holders = handed().filter(|b| b.role == role).peekable();
            waited_on |= role == Role::Orchestrator
                || holders.peek().is_none()
                || holders.any(|b| b.session_id == id);
        }
        let own = i >= docs::DOCS.len() && handed().any(|b| b.session_id == id);
        if own && doc.path.exists() {
            own_done = Some(own_done.unwrap_or(true) && is_done(st.as_ref()));
        }
    }
    let done =
        own_done.unwrap_or_else(|| is_done(docs::read_status(&dir.join(role.doc().file)).as_ref()));
    MemberDocs { waited_on, done }
}

/// A worker is finished when the task has moved past its role's phase
/// (`Phases::of_role`, compared by position), its documents say done, and
/// none waits on it (`member_docs`: a review round sent to the implementer
/// marks review.md `waiting_for: implementer`). The orchestrator is never
/// finished; an unknown phase or a role without a phase is not finished.
pub fn worker_finished(
    phases: &Phases,
    role: Role,
    task_phase: &str,
    doc_done: bool,
    waited_on: bool,
) -> bool {
    let (Some(task_at), Some(role_at)) = (
        phases.index(task_phase),
        phases.of_role(role).and_then(|p| phases.index(&p.key)),
    ) else {
        return false;
    };
    role != Role::Orchestrator && !waited_on && task_at > role_at && doc_done
}

/// `worker_finished` for a task member, given what its documents say.
pub fn member_finished(phases: &Phases, task: &TaskRecord, role: Role, docs: MemberDocs) -> bool {
    worker_finished(phases, role, &task.phase, docs.done, docs.waited_on)
}

/// What is known about a session when deciding whether orchestra may stop it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StopFacts {
    pub pane: PaneState,
    /// Rohan has it open in tmux.
    pub attached: bool,
    /// It has a /loop.
    pub looping: bool,
    /// A document of its open task waits on it (`member_docs`).
    pub waited_on: bool,
}

/// Orchestra stops a session on its own (idle suspend, finished worker) only
/// when its pane is idle (not mid-turn, not on a question), nobody has it
/// open, it has no /loop and no document waits on it.
pub fn session_may_stop(f: StopFacts) -> bool {
    f.pane == PaneState::Idle && !f.attached && !f.looping && !f.waited_on
}

/// A Done task waits at most this long for each worker at work, counted from
/// when that worker became busy. Claude Code ends a foreground command after
/// 10 minutes at most, so a test run and a commit fit; what is still
/// uncommitted then is saved on the branch.
pub const BUSY_WORKER_SECS: u64 = 1800;

/// A running session of a Done task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoneMember {
    pub session_id: String,
    pub name: String,
    pub role: Role,
    pub stop: StopFacts,
    /// Shells or monitors it started still run; a stop would kill them.
    pub background: bool,
    /// Seconds the cleanup has waited for it so far (`note_waits`).
    pub waited: u64,
    /// It has no pane, but its Sailbox is awake: its agent may be at work.
    pub box_only: bool,
}

impl DoneMember {
    fn new(m: &Member, s: &Session, (stop, background): (StopFacts, bool)) -> Self {
        DoneMember {
            session_id: m.session_id.clone(),
            name: s.name.clone(),
            role: m.role,
            stop,
            background,
            waited: 0,
            box_only: false,
        }
    }

    /// A session without a pane whose Sailbox is awake.
    fn on_box(m: &Member, s: &Session) -> Self {
        let stop = StopFacts {
            pane: PaneState::Idle,
            attached: false,
            looping: false,
            waited_on: false,
        };
        DoneMember {
            box_only: true,
            ..DoneMember::new(m, s, (stop, false))
        }
    }

    /// Why it should not be stopped now; None when it may be. Background work
    /// counts only for workers: an orchestrator may leave a server running.
    /// Without a pane there is nothing to stop: after the wait the cleanup
    /// itself ends the box.
    fn busy(&self) -> Option<&'static str> {
        if self.box_only {
            return (self.waited < BUSY_WORKER_SECS).then_some("its Sailbox still works");
        }
        let background = self.background && self.role != Role::Orchestrator;
        if session_may_stop(self.stop) && !background {
            return None;
        }
        Some(match self.stop.pane {
            _ if self.stop.attached => "open in tmux",
            PaneState::Working => "mid-turn",
            PaneState::Waiting => "on a question",
            PaneState::Idle if self.stop.looping => "has a /loop",
            PaneState::Idle => "background work runs",
        })
    }

    /// `busy`, when the cleanup still waits for it: up to `BUSY_WORKER_SECS`,
    /// and without limit for the orchestrator and a session Rohan has open.
    fn holds(&self) -> Option<&'static str> {
        let no_limit = self.role == Role::Orchestrator || self.stop.attached;
        self.busy()
            .filter(|_| no_limit || self.waited < BUSY_WORKER_SECS)
    }
}

/// Stop a member's agent and log why. False when this call did not stop it
/// (see `session::stop`).
pub fn stop_member(sess: &mut Session, why: &str) -> bool {
    let stopped = session::stop(sess, StopReason::Finished, 0);
    if stopped {
        log(&format!("stopped {} ({why})", sess.name));
    }
    stopped
}

/// After a task moved to `to` (CLI, PWA or TUI): stop its finished workers,
/// or every worker when it moved to Done. Only running agents that are not at
/// work are stopped (`session_may_stop`; for Done also `DoneMember::busy`).
/// The orchestrator is left alone: a Done task is cleaned up later by
/// `orchestra watch` (`tidy`), its Sailboxes too, once the orchestrator has had
/// its notice and gone idle and no worker is at work. Returns the names stopped.
pub fn after_move(db: &Db, task_id: &str, to: &str) -> Vec<String> {
    let mut stopped = Vec::new();
    let Some(task) = db.task(task_id) else {
        return stopped;
    };
    let dir = paths::task_dir(task_id);
    let briefs = db.worker_briefs(task_id);
    let s = short(task_id);
    let phases = db.phases();
    let done = phases.is_last(to);
    if done {
        crate::artifact::end_of_task(db, task_id, "its task is done");
    }
    let live = session::tmux_sessions();
    let now = session::unix_now();
    for m in db.members_of(task_id) {
        let finished = || {
            let docs = member_docs(&dir, &briefs, &m.session_id, m.role);
            member_finished(&phases, &task, m.role, docs)
        };
        if m.role == Role::Orchestrator || (!done && !finished()) {
            continue;
        }
        let Some(mut sess) = spawn::find_session(&m.session_id) else {
            continue;
        };
        if !live.contains_key(&sess.name) {
            continue;
        }
        let seen = look(&sess, &live, now);
        let may_stop = if done {
            DoneMember::new(&m, &sess, seen).busy().is_none()
        } else {
            session_may_stop(seen.0)
        };
        if !may_stop {
            continue;
        }
        let why = if done {
            format!("task {s} is done")
        } else {
            format!("task {s} moved to {to}; {} done", m.role.doc().file)
        };
        if stop_member(&mut sess, &why) {
            stopped.push(sess.name.clone());
        }
    }
    stopped
}

/// A Done task waits this long after its move before it is cleaned up, so
/// the orchestrator gets the move notice and starts its turn first.
pub const DONE_GRACE_SECS: u64 = 120;
/// A finished worker that wrote to its conversation this recently is left alone.
pub const RECENT_WRITE_SECS: u64 = 120;
/// A cleanup that kept worktrees is tried again after this long.
pub const RETRY_KEPT_SECS: u64 = 3600;

/// A running worker of an open task, as `plan_tidy` sees it.
#[derive(Debug, Clone)]
pub struct TidyMember {
    pub session_id: String,
    pub role: Role,
    pub stop: StopFacts,
    /// `member_finished`.
    pub finished: bool,
    /// Last write to its conversation (unix seconds).
    pub last_write: Option<u64>,
}

/// A task, as `plan_tidy` sees it.
#[derive(Debug, Clone)]
pub struct TidyTask {
    pub id: String,
    /// It is in the last phase (Done).
    pub done: bool,
    /// When it moved to Done (its last phase transition), if it is in Done.
    pub done_at: Option<u64>,
    pub cleanup: Option<CleanupRow>,
    /// Its running sessions, orchestrator included, when it is Done.
    pub running: Vec<DoneMember>,
    pub members: Vec<TidyMember>,
}

impl TidyTask {
    /// It is time to clean it up, if none of its sessions holds that up.
    fn due(&self, now: u64) -> bool {
        self.done
            && self
                .done_at
                .is_some_and(|d| now.saturating_sub(d) >= DONE_GRACE_SECS)
            && needs_cleaning(self.cleanup.as_ref(), now)
    }

    /// Whom its cleanup waits for and why, for the log; empty: nobody.
    fn held(&self) -> String {
        // It was cleaned before, so these were started since; the idle stop
        // ends them.
        let again = self.cleanup.as_ref().map(|_| "taken up again");
        let held = |m: &DoneMember| {
            again
                .or_else(|| m.holds())
                .map(|why| format!("{} ({why})", m.name))
        };
        self.running
            .iter()
            .filter_map(held)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// What `tidy` should do in this pass.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct TidyPlan {
    /// Sessions to stop, by id, and why: finished workers of open tasks, and
    /// workers of Done tasks still at work after `BUSY_WORKER_SECS`.
    pub stop: Vec<(String, String)>,
    /// One Done task to clean up.
    pub clean: Option<String>,
}

/// A Done task needs cleaning when it was never cleaned, or its last
/// cleanup kept worktrees and is over an hour old.
pub fn needs_cleaning(row: Option<&CleanupRow>, now: u64) -> bool {
    match row {
        None => true,
        Some(r) => !r.kept.is_empty() && now.saturating_sub(r.checked_at) > RETRY_KEPT_SECS,
    }
}

/// The decisions of `tidy`, given what it knows.
pub fn plan_tidy(tasks: &[TidyTask], now: u64) -> TidyPlan {
    let mut plan = TidyPlan::default();
    for t in tasks.iter().filter(|t| !t.done) {
        for m in &t.members {
            let recent = m
                .last_write
                .is_some_and(|w| now.saturating_sub(w) < RECENT_WRITE_SECS);
            if m.role != Role::Orchestrator && m.finished && session_may_stop(m.stop) && !recent {
                let why = format!(
                    "task {} is past its phase; {} done",
                    short(&t.id),
                    m.role.doc().file
                );
                plan.stop.push((m.session_id.clone(), why));
            }
        }
    }
    for t in tasks.iter().filter(|t| t.due(now) && t.held().is_empty()) {
        let busy: Vec<_> = t
            .running
            .iter()
            .filter_map(|m| Some((m, m.busy()?)))
            .collect();
        if busy.is_empty() {
            plan.clean.get_or_insert_with(|| t.id.clone());
        }
        // Cleaned up by a later pass: commands it started may still write.
        for (m, why) in busy {
            let why = format!(
                "task {} is done; {why} after waiting {} minutes",
                short(&t.id),
                m.waited / 60
            );
            plan.stop.push((m.session_id.clone(), why));
        }
    }
    plan
}

/// The wait of a Done task for its sessions at work.
#[derive(Default)]
struct Wait {
    /// The first pass that saw each session busy and not open in tmux, by
    /// session id.
    busy: HashMap<String, u64>,
    /// `TidyTask::held` as last logged.
    logged: String,
}

/// The waits by task id. In memory: a restart of the watcher gives every
/// worker the full time again, and one that was down cuts nobody off.
static WAITS: Mutex<Option<HashMap<String, Wait>>> = Mutex::new(None);

/// Set `waited` of each session of the tasks due for cleanup, and forget the
/// other tasks. The time is counted per session: it starts again when the
/// session was idle, stopped or open in tmux in between, but not when only
/// the reason it is busy changes. Returns the lines to log: one when a task
/// starts to wait, and one when whom it waits for changes.
fn note_waits(waits: &mut HashMap<String, Wait>, tasks: &mut [TidyTask], now: u64) -> Vec<String> {
    waits.retain(|id, _| tasks.iter().any(|t| &t.id == id && t.due(now)));
    let counts = |m: &DoneMember| !m.stop.attached && m.busy().is_some();
    let mut lines = Vec::new();
    for t in tasks.iter_mut().filter(|t| t.due(now)) {
        let wait = waits.entry(t.id.clone()).or_default();
        wait.busy
            .retain(|id, _| t.running.iter().any(|m| &m.session_id == id && counts(m)));
        for m in &mut t.running {
            m.waited = 0;
            if counts(m) {
                let since = *wait.busy.entry(m.session_id.clone()).or_insert(now);
                m.waited = now.saturating_sub(since);
            }
        }
        let held = t.held();
        if !held.is_empty() && wait.logged != held {
            lines.push(format!(
                "task {} is done; cleanup waits for {held}",
                short(&t.id)
            ));
            wait.logged = held;
        }
    }
    lines
}

/// Seconds between two passes of `tidy`.
const TIDY_SECS: u64 = 15;
/// A pass that has run for longer than this hangs, for example in a git hook.
const STUCK_SECS: u64 = 600;
/// When the running pass of `tidy` started (unix seconds); 0: none runs.
static STARTED: AtomicU64 = AtomicU64::new(0);
static NEXT: AtomicU64 = AtomicU64::new(0);

/// A pass of `tidy` is running.
pub fn busy() -> bool {
    STARTED.load(Ordering::SeqCst) != 0
}

/// The running pass of `tidy` hangs.
pub fn stuck(now: u64) -> bool {
    overdue(STARTED.load(Ordering::SeqCst), now)
}

pub(crate) fn overdue(started: u64, now: u64) -> bool {
    started != 0 && now.saturating_sub(started) > STUCK_SECS
}

/// Called by the watcher every 5 s: runs `tidy` every `TIDY_SECS` on a thread
/// of its own, since a cleanup can outlast the watcher's lease. Without
/// `clean` it only stops sessions.
pub fn tick(now: u64, clean: bool) {
    if now < NEXT.load(Ordering::SeqCst)
        || STARTED
            .compare_exchange(0, now, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
    {
        return;
    }
    NEXT.store(now + TIDY_SECS, Ordering::SeqCst);
    std::thread::spawn(move || {
        struct Done;
        impl Drop for Done {
            fn drop(&mut self) {
                STARTED.store(0, Ordering::SeqCst);
            }
        }
        let _done = Done;
        if let Err(e) = tidy(clean) {
            crate::watch::log(&format!(
                "sessions and Done tasks not tidied up, trying again: {e}"
            ));
        }
    });
}

/// Stop the finished workers of open tasks and the idle sessions (idle.rs)
/// and, with `clean`, clean up at most one Done task. The decisions about
/// tasks are `plan_tidy`'s.
fn tidy(clean: bool) -> Result<(), String> {
    // A watcher that lost its lease may still be at it.
    let Some(_lock) = crate::lead::try_lock("tidy")? else {
        return Ok(());
    };
    let db = Db::open_default()?;
    let live = session::tmux_sessions();
    // The watcher itself runs in tmux: none means tmux could not be read, and
    // every agent would look stopped.
    if live.is_empty() {
        return Ok(());
    }
    let now = session::unix_now();
    let sessions = session::load_sessions_with(&live);
    let procs = session::claude_procs();
    let mut tasks = tidy_input(
        &db,
        &paths::tasks_dir(),
        &sessions,
        &live,
        now,
        |s| look(s, &live, now),
        |s| last_write(&session::followed(s, &procs)),
    );
    {
        let mut waits = WAITS.lock().unwrap_or_else(|e| e.into_inner());
        for line in note_waits(waits.get_or_insert_with(HashMap::new), &mut tasks, now) {
            log(&line);
        }
    }
    let plan = plan_tidy(&tasks, now);
    for (id, why) in &plan.stop {
        if let Some(mut s) = spawn::find_session(id) {
            stop_member(&mut s, why);
        }
    }
    // Before the cleanup, which can take a minute.
    crate::idle::pass(&db, &sessions, &live, &procs);
    if let Some(id) = plan.clean.filter(|_| clean) {
        // Held until its row is written: no agent starts meanwhile. When it is
        // taken, one starts now; the next pass tries again.
        if let Some(_folder) = crate::folder::lock_task(&id)? {
            if may_clean(&db, &id, now) {
                cleanup_done(&db, &id);
            }
        }
    }
    Ok(())
}

/// Read again just before a cleanup, which stops every session of the task
/// whatever it does: the task is still Done, and none of its sessions is at
/// work. False when that cannot be read; the next pass tries again.
fn may_clean(db: &Db, task_id: &str, now: u64) -> bool {
    let live = session::tmux_sessions();
    !live.is_empty()
        && may_clean_with(db, task_id, &live, spawn::find_session, |s| {
            look(s, &live, now)
        })
}

/// `may_clean` with the sessions passed in (tests).
fn may_clean_with(
    db: &Db,
    task_id: &str,
    live: &HashMap<String, bool>,
    find: impl Fn(&str) -> Option<Session>,
    look: impl Fn(&Session) -> (StopFacts, bool),
) -> bool {
    let (Some(task), Ok(phases), Ok(members)) = (
        db.task(task_id),
        db.try_phases(),
        db.try_members_of(task_id),
    ) else {
        return false;
    };
    // Cleaned before: what runs now was started since (`TidyTask::held`).
    let again = db.cleanup_row(task_id).is_some();
    phases.is_last(&task.phase)
        && members
            .iter()
            .filter_map(|m| Some((m, find(&m.session_id)?)))
            .filter(|(_, s)| live.contains_key(&s.name))
            .all(|(m, s)| !again && DoneMember::new(m, &s, look(&s)).busy().is_none())
}

/// What `plan_tidy` decides on: the open tasks with their running workers,
/// and the Done tasks that need cleaning with all their running sessions, and
/// those without a pane whose Sailbox is awake.
fn tidy_input(
    db: &Db,
    tasks_dir: &Path,
    sessions: &[Session],
    live: &HashMap<String, bool>,
    now: u64,
    look: impl Fn(&Session) -> (StopFacts, bool),
    last_write: impl Fn(&Session) -> Option<u64>,
) -> Vec<TidyTask> {
    let phases = db.phases();
    let boxes = db.remote_live();
    let running = |m: &Member| {
        sessions
            .iter()
            .find(|s| s.id == m.session_id && live.contains_key(&s.name))
    };
    let mut out = Vec::new();
    for t in db.load_tasks().into_values() {
        let members = db.members_of(&t.id);
        let mut tidy = TidyTask {
            id: t.id.clone(),
            done: phases.is_last(&t.phase),
            done_at: None,
            cleanup: None,
            running: Vec::new(),
            members: Vec::new(),
        };
        if tidy.done {
            tidy.cleanup = db.cleanup_row(&t.id);
            if !needs_cleaning(tidy.cleanup.as_ref(), now) {
                continue;
            }
            tidy.done_at = db.transitions_for(&t.id).last().map(|t| t.created_at);
            // Unread, a box at work would look like none.
            let Ok(boxes) = &boxes else { continue };
            let awake = |m: &Member| {
                boxes.iter().any(|b| {
                    b.session_id == m.session_id && b.ready_at > 0 && b.state != remote::SLEEPING
                })
            };
            let on_box = |m: &Member| {
                let s = sessions.iter().find(|s| s.id == m.session_id)?;
                awake(m).then(|| DoneMember::on_box(m, s))
            };
            tidy.running = members
                .iter()
                .filter_map(|m| match running(m) {
                    Some(s) => Some(DoneMember::new(m, s, look(s))),
                    None => on_box(m),
                })
                .collect();
        } else {
            let briefs = db.worker_briefs(&t.id);
            let dir = tasks_dir.join(&t.id);
            for m in members.iter().filter(|m| m.role != Role::Orchestrator) {
                let Some(s) = running(m) else { continue };
                let docs = member_docs(&dir, &briefs, &m.session_id, m.role);
                tidy.members.push(TidyMember {
                    session_id: m.session_id.clone(),
                    role: m.role,
                    stop: StopFacts {
                        waited_on: docs.waited_on,
                        ..look(s).0
                    },
                    finished: member_finished(&phases, &t, m.role, docs),
                    last_write: last_write(s),
                });
            }
        }
        out.push(tidy);
    }
    out
}

/// `StopFacts` of a running session, documents aside. One that is starting,
/// is being switched to another agent or cannot be read counts as working.
pub(crate) fn stop_facts(s: &Session, live: &HashMap<String, bool>, now: u64) -> StopFacts {
    let starting = !session::ready_marker(&s.name).exists()
        && session::still_starting(session::tmux_session_created(&s.name), now);
    let switching = !matches!(crate::switch::try_lock(&s.id), Ok(Some(_)));
    let pane = if starting || switching {
        PaneState::Working
    } else {
        pane_capture(&s.name, 12).map_or(PaneState::Working, |t| classify_pane(&t))
    };
    StopFacts {
        pane,
        attached: live.get(&s.name).copied().unwrap_or(false),
        looping: live.contains_key(&crate::commands::loop_tmux_name(&s.name)),
        waited_on: false,
    }
}

/// `stop_facts`, and whether background work of the session runs.
fn look(s: &Session, live: &HashMap<String, bool>, now: u64) -> (StopFacts, bool) {
    let background = has_background_work(&s.name);
    (stop_facts(s, live, now), background)
}

/// When a session's conversation was last written to (unix seconds).
pub(crate) fn last_write(s: &Session) -> Option<u64> {
    let path = crate::switch::native_transcript(s)?;
    let at = std::fs::metadata(path).and_then(|m| m.modified()).ok()?;
    at.duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

/// The box of a chat taken up again after its task's cleanup ends after it has
/// slept this long.
const TAKEN_UP_SECS: u64 = 3600;

/// A Sailbox of a session of a Done task, as `box_may_end` sees it.
#[derive(Debug, Clone)]
struct DoneBox {
    /// Its task's cleanup.
    cleanup: Option<CleanupRow>,
    /// Since when it sleeps; None while it does not.
    asleep_since: Option<u64>,
    /// Its running agent; None when that is stopped.
    stop: Option<StopFacts>,
    /// A message for the session is on its way.
    message: bool,
    /// When ending it last failed.
    failed_at: Option<u64>,
}

fn box_may_end(b: &DoneBox, now: u64) -> bool {
    let since = |at: u64| now.saturating_sub(at);
    // Until then `cleanup_done` ends it. Afterwards that waits for the running
    // agent, which nothing stops for being idle, so also when it kept something.
    b.cleanup.is_some()
        && b.asleep_since.is_some_and(|a| since(a) >= TAKEN_UP_SECS)
        && !b.message
        && b.stop.is_none_or(session_may_stop)
        && b.failed_at.is_none_or(|at| since(at) > RETRY_KEPT_SECS)
}

/// End the Sailboxes of chats that were taken up again after the cleanup of
/// their Done task, their work saved first. Nothing of the task runs then, and
/// the next cleanup removes the worktree. All other boxes of Done tasks are
/// `cleanup_done`'s. `failed`: external id of a box to
/// when ending it failed.
pub fn end_done_boxes(db: &Db, failed: &mut HashMap<String, u64>, now: u64) -> Result<(), String> {
    let phases = db.phases();
    let live = session::tmux_sessions();
    // As in `tidy`: tmux could not be read.
    if live.is_empty() {
        return Ok(());
    }
    for row in db.remote_live()? {
        let Some((task, _)) = db.task_for_session(&row.session_id) else {
            continue;
        };
        if !phases.is_last(&task.phase) {
            continue;
        }
        let Some(mut sess) = spawn::find_session(&row.session_id) else {
            continue;
        };
        let runs = live.contains_key(&sess.name);
        let facts = DoneBox {
            cleanup: db.cleanup_row(&task.id),
            asleep_since: (row.state == remote::SLEEPING).then(|| row.ran_at.max(row.saved_at)),
            stop: runs.then(|| stop_facts(&sess, &live, now)),
            message: db.outbox_waits(&sess.id),
            failed_at: failed.get(&row.external_id).copied(),
        };
        if !box_may_end(&facts, now)
            || (runs && !stop_member(&mut sess, &format!("task {} is done", short(&task.id))))
        {
            continue;
        }
        if let Err(e) = remote::upkeep::end(db, &sess) {
            remote::log(&format!("{} not ended: {e}", row.box_id));
            let _ = db.remote_set_note(&row.external_id, &format!("not ended: {e}"));
            failed.insert(row.external_id.clone(), now);
        }
    }
    Ok(())
}

/// What `cleanup_done` did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// tmux names of agents stopped.
    pub stopped: Vec<String>,
    /// "<worktree> (<branch>)" removed.
    pub removed: Vec<String>,
    /// "<worktree> (<branch>): <reason>" kept.
    pub kept: Vec<String>,
    /// "<branch>: not merged into <base>" branches kept after their
    /// worktree was removed.
    pub branches_kept: Vec<String>,
}

/// The shared cargo build dir (`cargo_share::DIR`) is deleted at Done cleanup
/// once it is larger than this.
pub const SHARED_BUILD_CAP: u64 = 4 << 30;

/// Whether a `cargo` process may be running: false only when pgrep runs and
/// reports no match (exit 1). A missing pgrep or any other result counts as
/// running, so the shared build dir is never deleted under a build.
fn cargo_running() -> bool {
    match std::process::Command::new("pgrep")
        .args(["-x", "cargo"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
    {
        Ok(st) => st.code() != Some(1),
        Err(_) => true,
    }
}

/// Delete the build dirs the worktrees of `root` share: the current one when
/// it is larger than `cap`, the one older versions used whatever its size.
/// Nothing while cargo runs. Returns what was deleted, with its size.
fn remove_build_dirs(root: &Path, cap: u64, cargo_running: bool) -> Vec<(PathBuf, u64)> {
    if cargo_running {
        return Vec::new();
    }
    [(cargo_share::DIR, Some(cap)), (cargo_share::OLD_DIR, None)]
        .into_iter()
        .map(|(rel, cap)| (root.join(rel), cap))
        .filter(|(dir, _)| dir.exists())
        .map(|(dir, cap)| (worktree::dir_size(&dir), dir, cap))
        .filter(|(size, dir, cap)| {
            cap.is_none_or(|cap| *size > cap) && std::fs::remove_dir_all(dir).is_ok()
        })
        .map(|(size, dir, _)| (dir, size))
        .collect()
}

/// Clean up a Done task: stop every agent (orchestrator included), fetch the
/// base, and remove every owned worktree. Cargo target dirs are deleted, then
/// uncommitted work is committed to the worktree's branch (a detached HEAD is
/// first switched onto a new `<branch>-saved`, unless `<branch>` has all of it).
/// Only the task's own branches (the recorded one and `<branch>-saved…`) are
/// deleted, and only when merged;
/// unmerged ones are kept (`branches_kept`), and any other branch checked out
/// in the worktree is left alone. A
/// worktree is kept only when saving or removing it fails; those are recorded
/// and retried later (see `needs_cleaning`). Finally the repo's shared cargo
/// build dir is deleted when it passes `SHARED_BUILD_CAP` and no cargo runs,
/// and the one older versions used (`cargo_share::OLD_DIR`) whatever its size.
/// Session state files, transcripts, documents and DB rows are never touched.
/// A task that is moved out of Done meanwhile keeps what is not removed yet,
/// and gets no row. The caller holds `folder::lock_task`.
pub fn cleanup_done(db: &Db, task_id: &str) -> Report {
    cleanup_with(db, task_id, spawn::find_session, |s| {
        crate::remote::upkeep::end(db, s)
    })
}

/// `cleanup_done` with the session lookup passed in (tests).
/// `end` as `remote::upkeep::end`; what it returns beside `Saved` is kept
/// until the worktrees are gone.
fn cleanup_with<L>(
    db: &Db,
    task_id: &str,
    find: impl Fn(&str) -> Option<Session>,
    end: impl Fn(&Session) -> Result<(Saved, L), String>,
) -> Report {
    let mut r = Report::default();
    let s = short(task_id);
    let mut fetched: Vec<(PathBuf, String)> = Vec::new();
    let mut roots: Vec<PathBuf> = Vec::new();
    let still_done = || {
        db.task(task_id)
            .is_some_and(|t| db.try_phases().is_ok_and(|p| p.is_last(&t.phase)))
    };
    // Several sessions can share a worktree: all of them stop, and all work on
    // Sailboxes comes back, before one is removed.
    let mut stopped: Vec<Session> = Vec::new();
    let mut in_use: Vec<String> = Vec::new();
    // Else a message that waits starts a session again just before its worktree
    // goes, in a new box that nothing ends.
    let mut quiet: Vec<L> = Vec::new();
    for m in db.members_of(task_id) {
        if !still_done() {
            // Those not looked at yet may work in the same worktrees.
            stopped.clear();
            break;
        }
        let Some(mut sess) = find(&m.session_id) else {
            continue;
        };
        if session::tmux_alive(&sess.name) {
            if !stop_member(&mut sess, &format!("task {s} is done")) {
                // Its agent may still work there; the next cleanup takes it.
                r.kept.push(format!(
                    "{} ({}): a message is on its way to it, or another orchestra process is changing it",
                    sess.worktree_path, sess.name
                ));
                in_use.push(sess.worktree_path);
                continue;
            }
            r.stopped.push(sess.name.clone());
        }
        if sess.remote {
            match end(&sess) {
                Ok((saved, lock)) => {
                    quiet.push(lock);
                    if saved == Saved::Aside {
                        r.branches_kept.push(format!(
                            "{}/wip: work of {} that is not in its worktree",
                            crate::remote::namespace(&sess.id),
                            sess.name
                        ));
                    }
                }
                Err(e) => {
                    r.kept.push(format!(
                        "{} ({}): its Sailbox did not end: {e}",
                        sess.worktree_path, sess.name
                    ));
                    in_use.push(sess.worktree_path);
                    continue;
                }
            }
        }
        stopped.push(sess);
    }
    // Work from any box may be in a worktree the task shares.
    let received = stopped.iter().any(|s| s.remote);
    for mut sess in stopped {
        if in_use.contains(&sess.worktree_path) {
            continue;
        }
        let Some((repo_root, wt, branch)) = sess.owned_worktree() else {
            continue;
        };
        if !wt.exists() {
            continue;
        }
        if !wt.join(".git").exists() {
            // A removal that ended halfway.
            r.kept.push(format!(
                "{} ({branch}): its .git is missing, so its files cannot be checked; delete it by hand",
                wt.display()
            ));
            continue;
        }
        let base = sess
            .base_ref
            .clone()
            .unwrap_or_else(|| "origin/main".into());
        if !fetched.contains(&(repo_root.clone(), base.clone())) {
            let _ = worktree::fetch_base(&repo_root, &base, std::time::Duration::from_secs(20));
            fetched.push((repo_root.clone(), base.clone()));
        }
        if !roots.contains(&repo_root) {
            roots.push(repo_root.clone());
        }
        // The fetch can take long.
        if !still_done() {
            break;
        }
        let short_id = short(task_id);
        // Build output is never worth saving: drop it before the WIP commit
        // so `git add -A` cannot pick up an unignored target dir.
        worktree::remove_cargo_targets(&wt);
        let work = match worktree::current_branch(&wt) {
            Some(head) => head,
            // On no branch, with nothing that its branch does not have.
            None if worktree::is_clean(&wt) && worktree::head_is_on(&wt, &branch) => branch.clone(),
            None => {
                let saved = worktree::free_branch(&repo_root, &branch)
                    .and_then(|b| worktree::save_detached(&wt, &b, received).map(|()| b));
                match saved {
                    Ok(b) => b,
                    Err(e) => {
                        r.kept.push(format!(
                            "{} ({branch}): detached HEAD, could not save: {e}",
                            wt.display()
                        ));
                        continue;
                    }
                }
            }
        };
        if !worktree::is_clean(&wt) {
            if let Err(e) = worktree::commit_wip(&wt, short_id, received) {
                r.kept.push(format!(
                    "{} ({work}): uncommitted changes, WIP commit failed: {e}",
                    wt.display()
                ));
                continue;
            }
            log(&format!(
                "saved uncommitted changes in {} as a commit on {work}",
                wt.display()
            ));
        }
        // Only branches the task created may be deleted; any other branch
        // checked out here (e.g. Rohan's own, or local main) is left alone.
        let owned = work == branch || work.starts_with(&format!("{branch}-saved"));
        let merged = worktree::is_merged(&repo_root, &work, &base);
        if !still_done() {
            break;
        }
        let removed = if !owned {
            worktree::remove_worktree_keep_branch(&repo_root, &wt).map(|()| {
                log(&format!(
                    "removed {}; left branch {work} (not created by the task)",
                    wt.display()
                ));
                r.removed.push(wt.display().to_string());
                if !merged {
                    r.branches_kept
                        .push(format!("{work}: not merged into {base}"));
                }
            })
        } else if merged {
            worktree::remove_worktree(&repo_root, &wt, &work).map(|()| {
                let item = format!("{} ({work})", wt.display());
                log(&format!("removed {item}"));
                r.removed.push(item);
            })
        } else {
            worktree::remove_worktree_keep_branch(&repo_root, &wt).map(|()| {
                log(&format!(
                    "removed {}; kept branch {work} (not merged into {base})",
                    wt.display()
                ));
                r.removed.push(wt.display().to_string());
                r.branches_kept
                    .push(format!("{work}: not merged into {base}"));
            })
        };
        match removed {
            Ok(()) => {
                session::update(&mut sess, |s| s.left_branch = Some(work.clone()));
                // The session switched branches: drop the recorded one too
                // when it holds nothing unmerged.
                if work != branch && worktree::is_merged(&repo_root, &branch, &base) {
                    let _ = worktree::delete_branch(&repo_root, &branch);
                }
            }
            Err(e) => {
                r.kept.push(format!("{} ({work}): {e}", wt.display()));
                worktree::remove_cargo_targets(&wt);
            }
        }
    }
    drop(quiet);
    for root in roots.iter().filter(|_| still_done()) {
        for (dir, size) in remove_build_dirs(root, SHARED_BUILD_CAP, cargo_running()) {
            log(&format!(
                "removed shared build dir {} ({:.1} GiB)",
                dir.display(),
                size as f64 / (1u64 << 30) as f64
            ));
        }
    }
    let kept = r.kept.join("\n");
    // Log kept worktrees only when the list changed since the last check,
    // so the hourly retry does not repeat them.
    if db.cleanup_row(task_id).map(|row| row.kept) != Some(kept.clone()) {
        for item in &r.kept {
            log(&format!("kept {item}"));
        }
    }
    // Moved out of Done meanwhile: with a row, its next Done would not be
    // cleaned up.
    let mut done = still_done();
    if done {
        if let Err(e) = db.record_cleanup(task_id, &kept) {
            log(&format!("task {s}: the cleanup could not be recorded: {e}"));
        }
        // The move may have come between the check and the row.
        done = still_done();
        if !done {
            let _ = db.clear_cleanup(task_id);
        }
    }
    if !done {
        log(&format!("task {s} left Done during its cleanup"));
        if r.removed.is_empty() {
            return r;
        }
    }
    log(&format!(
        "task {s} cleaned: {} stopped, {} removed, {} kept, {} branches kept",
        r.stopped.len(),
        r.removed.len(),
        r.kept.len(),
        r.branches_kept.len()
    ));
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::IngestKind;

    #[test]
    fn build_dirs_are_removed_by_size() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let shared = root.join(cargo_share::DIR);
        let old = root.join(cargo_share::OLD_DIR);
        assert_eq!(remove_build_dirs(root, 0, false), []);
        for dir in [&shared, &old] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("out"), [0; 100]).unwrap();
        }
        let size = worktree::dir_size(&shared);
        assert!(size >= 100, "{size}");

        assert_eq!(remove_build_dirs(root, 0, true), []);
        assert!(shared.exists() && old.exists(), "cargo runs");
        assert_eq!(
            remove_build_dirs(root, size, false),
            [(old.clone(), size)],
            "the shared one is at the cap"
        );
        assert!(shared.exists() && !old.exists());
        assert_eq!(
            remove_build_dirs(root, size - 1, false),
            [(shared.clone(), size)]
        );
        assert!(!shared.exists());
    }

    #[test]
    fn worker_finished_rule() {
        let cases = [
            (Role::Implementer, "testing", true, false, true),
            (Role::Implementer, "implementation", true, false, false),
            (Role::Implementer, "review", false, false, false),
            (Role::Orchestrator, "done", true, false, false),
            (Role::Tester, "review", false, false, false),
            (Role::Implementer, "bogus", true, false, false),
            // R2: a review round sent to the implementer (review.md waiting_for: implementer).
            (Role::Implementer, "review", true, true, false),
        ];
        let seed = Phases::seed();
        for (role, phase, done, waited, want) in cases {
            assert_eq!(
                worker_finished(&seed, role, phase, done, waited),
                want,
                "{role:?} {phase} {done} {waited}"
            );
        }
    }

    fn write(dir: &Path, file: &str, status: &str) {
        std::fs::write(dir.join(file), format!("> status: {status}; round: 1\n")).unwrap();
    }

    #[test]
    fn member_docs_reads_every_document() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write(dir, "impl-plan.md", "done; waiting_for: orchestrator");
        write(dir, "review.md", "ready; waiting_for: implementer");
        let docs = member_docs(dir, &[], "w1", Role::Implementer);
        assert!(docs.waited_on && docs.done, "{docs:?}");
        let docs = member_docs(dir, &[], "t1", Role::Tester);
        assert!(!docs.waited_on && !docs.done, "{docs:?}");
    }

    #[test]
    fn member_docs_reads_blocked_and_skips_draft() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let waited_on = |role| member_docs(dir, &[], "s", role).waited_on;
        write(dir, "plan.md", "draft; waiting_for: orchestrator");
        assert!(!waited_on(Role::Orchestrator), "a draft waits on nobody");
        write(dir, "test-plan.md", "blocked; waiting_for: tester");
        assert!(
            waited_on(Role::Orchestrator),
            "blocked waits on the orchestrator"
        );
        assert!(!waited_on(Role::Tester));
    }

    #[test]
    fn member_docs_reads_a_workers_own_brief() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = std::fs::canonicalize(tmp.path()).unwrap();
        let handed = |file: &str, id: &str| WorkerBrief {
            path: dir.join(file).display().to_string(),
            role: Role::Implementer,
            session_id: id.into(),
        };
        let briefs = [handed("brief-chat.md", "w1")];
        let of = |id, role| member_docs(&dir, &briefs, id, role);
        let implementer = |id| of(id, Role::Implementer);
        write(&dir, "impl-plan.md", "done; waiting_for: orchestrator");

        write(&dir, "brief-chat.md", "in_progress; waiting_for: none");
        assert!(!implementer("w1").done);
        assert!(implementer("w2").done, "w2 has only impl-plan.md");

        write(&dir, "brief-chat.md", "ready; waiting_for: implementer");
        assert!(implementer("w1").waited_on);
        assert!(!implementer("w2").waited_on);
        // Handed to no implementer: it waits on all of them.
        let docs = |id, role| {
            let to_tester = [WorkerBrief {
                role: Role::Tester,
                ..handed("brief-chat.md", "t1")
            }];
            member_docs(&dir, &to_tester, id, role)
        };
        assert!(docs("w2", Role::Implementer).waited_on);
        assert!(!docs("t1", Role::Tester).waited_on);

        write(&dir, "brief-chat.md", "blocked; waiting_for: orchestrator");
        assert!(of("o1", Role::Orchestrator).waited_on);
        assert!(!implementer("w1").waited_on);

        std::fs::write(dir.join("brief-chat.md"), "no status line\n").unwrap();
        assert!(!implementer("w1").done);

        write(&dir, "impl-plan.md", "in_progress; waiting_for: none");
        write(&dir, "brief-chat.md", "done; waiting_for: orchestrator");
        assert!(implementer("w1").done);
        assert!(!implementer("w2").done);

        // Its brief is deleted: back to the role's document.
        std::fs::remove_file(dir.join("brief-chat.md")).unwrap();
        assert!(!implementer("w1").done);
        write(&dir, "impl-plan.md", "done; waiting_for: orchestrator");
        assert!(implementer("w1").done);
    }

    fn idle() -> StopFacts {
        StopFacts {
            pane: PaneState::Idle,
            attached: false,
            looping: false,
            waited_on: false,
        }
    }

    #[test]
    fn may_stop_only_idle_unattached_local() {
        assert!(session_may_stop(idle()));
        assert!(!session_may_stop(StopFacts {
            pane: PaneState::Waiting,
            ..idle()
        }));
        assert!(!session_may_stop(StopFacts {
            pane: PaneState::Working,
            ..idle()
        }));
        assert!(!session_may_stop(StopFacts {
            attached: true,
            ..idle()
        }));
        assert!(!session_may_stop(StopFacts {
            looping: true,
            ..idle()
        }));
        assert!(!session_may_stop(StopFacts {
            waited_on: true,
            ..idle()
        }));
    }

    const NOW: u64 = 1_000_000;

    #[test]
    fn a_box_of_a_chat_taken_up_after_the_cleanup_ends_when_it_slept() {
        let row = |kept: &str| {
            Some(CleanupRow {
                checked_at: NOW - 2 * RETRY_KEPT_SECS,
                kept: kept.into(),
            })
        };
        let good = || DoneBox {
            cleanup: row(""),
            asleep_since: Some(NOW - TAKEN_UP_SECS),
            stop: Some(idle()),
            message: false,
            failed_at: None,
        };
        assert!(box_may_end(&good(), NOW));
        type Change = fn(&mut DoneBox);
        let cases: [(&str, bool, Change); 9] = [
            ("its agent is stopped", true, |b| b.stop = None),
            ("not cleaned up yet", false, |b| b.cleanup = None),
            ("its worktree was made again", true, |b| {
                b.cleanup.as_mut().unwrap().kept = "wt: made again for a chat".into()
            }),
            ("awake", false, |b| b.asleep_since = None),
            ("asleep for less", false, |b| {
                b.asleep_since = Some(NOW - TAKEN_UP_SECS + 1)
            }),
            ("on a question", false, |b| {
                b.stop = Some(pane(PaneState::Waiting))
            }),
            ("a message comes", false, |b| b.message = true),
            ("failed lately", false, |b| {
                b.failed_at = Some(NOW - RETRY_KEPT_SECS)
            }),
            ("failed long ago", true, |b| {
                b.failed_at = Some(NOW - RETRY_KEPT_SECS - 1)
            }),
        ];
        for (what, want, change) in cases {
            let mut b = good();
            change(&mut b);
            assert_eq!(box_may_end(&b, NOW), want, "{what}");
        }
    }

    #[test]
    fn a_done_task_waits_for_a_box_at_work_without_a_pane() {
        for role in [Role::Orchestrator, Role::Implementer] {
            let t = || TidyTask {
                running: vec![DoneMember {
                    box_only: true,
                    ..running("b", role, idle())
                }],
                ..done_task("t", 600)
            };
            let mut waits = HashMap::new();
            // As in `tidy`, the tasks are read anew in each pass.
            let mut pass = |now| {
                let mut tasks = [t()];
                let lines = note_waits(&mut waits, &mut tasks, now);
                (lines, plan_tidy(&tasks, now))
            };
            let (lines, plan) = pass(NOW);
            assert_eq!(
                lines,
                ["task t is done; cleanup waits for b (its Sailbox still works)"]
            );
            assert_eq!(plan, TidyPlan::default());
            assert_eq!(pass(NOW + BUSY_WORKER_SECS - 1).1, TidyPlan::default());
            // Nothing to stop: the cleanup ends the box, also when it is tried again.
            for later in [0, 15] {
                let (_, plan) = pass(NOW + BUSY_WORKER_SECS + later);
                assert_eq!(plan.clean.as_deref(), Some("t"), "{role:?}");
                assert!(plan.stop.is_empty(), "{plan:?}");
            }
        }
    }

    #[test]
    fn a_box_awake_without_a_pane_counts_as_running() {
        let mut db = Db::open_in_memory().unwrap();
        let t = db
            .create_task("orch", "default", IngestKind::Feature, "review", None)
            .unwrap();
        db.add_member(&t.id, "impl", Role::Implementer).unwrap();
        db.move_phase(&t.id, "review", "done", None).unwrap();
        let session = |id: &str| {
            let mut s = Session::new(
                format!("tmux-{id}"),
                String::new(),
                "/nowhere".into(),
                crate::session::Backend::Claude,
            );
            s.id = id.into();
            s
        };
        let sessions = [session("orch"), session("impl")];
        let boxes = |db: &Db, live: &HashMap<String, bool>| {
            let look = |_: &Session| (idle(), false);
            let got = tidy_input(db, Path::new("/none"), &sessions, live, NOW, look, |_| None);
            let of = |m: &DoneMember| (m.session_id.clone(), m.box_only);
            got[0].running.iter().map(of).collect::<Vec<_>>()
        };
        let none = HashMap::new();
        db.remote_add(&remote::RemoteBox {
            external_id: "x".into(),
            session_id: "impl".into(),
            box_id: "sb".into(),
            state: remote::STARTING.into(),
            created_at: NOW,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(boxes(&db, &none), [], "never filled");
        db.remote_set_ready("x", NOW).unwrap();
        assert_eq!(boxes(&db, &none), [("impl".to_string(), true)]);
        let pane = HashMap::from([("tmux-impl".to_string(), false)]);
        assert_eq!(boxes(&db, &pane), [("impl".to_string(), false)]);
        // `plan_tidy` decided on it: it does not hold up the cleanup again.
        let orch = HashMap::from([("tmux-orch".to_string(), false)]);
        let find = |id: &str| Some(session(id));
        assert!(may_clean_with(&db, &t.id, &orch, find, |_| (idle(), false)));
        db.remote_set_state("x", remote::SLEEPING, "").unwrap();
        assert_eq!(boxes(&db, &none), []);
    }

    fn worker(id: &str) -> TidyMember {
        TidyMember {
            session_id: id.into(),
            role: Role::Implementer,
            stop: idle(),
            finished: true,
            last_write: Some(NOW - 600),
        }
    }

    fn task(id: &str, done: bool) -> TidyTask {
        TidyTask {
            id: id.into(),
            done,
            done_at: None,
            cleanup: None,
            running: Vec::new(),
            members: Vec::new(),
        }
    }

    fn done_task(id: &str, since: u64) -> TidyTask {
        TidyTask {
            done_at: Some(NOW - since),
            ..task(id, true)
        }
    }

    fn running(id: &str, role: Role, stop: StopFacts) -> DoneMember {
        DoneMember {
            session_id: id.into(),
            name: id.into(),
            role,
            stop,
            background: false,
            waited: 0,
            box_only: false,
        }
    }

    fn pane(pane: PaneState) -> StopFacts {
        StopFacts { pane, ..idle() }
    }

    fn stop_ids(plan: &TidyPlan) -> Vec<&str> {
        plan.stop.iter().map(|(id, _)| id.as_str()).collect()
    }

    #[test]
    fn a_done_task_waits_for_busy_sessions() {
        let attached = StopFacts {
            attached: true,
            ..idle()
        };
        let looping = StopFacts {
            looping: true,
            ..idle()
        };
        let (working, waiting) = (pane(PaneState::Working), pane(PaneState::Waiting));
        let (w, o) = (Role::Implementer, Role::Orchestrator);
        // Role, facts, background work; why it is busy, held up to the
        // limit, held after it.
        let cases = [
            (w, idle(), false, None, false, false),
            (w, working, false, Some("mid-turn"), true, false),
            (w, waiting, false, Some("on a question"), true, false),
            (w, attached, false, Some("open in tmux"), true, true),
            (w, looping, false, Some("has a /loop"), true, false),
            (w, idle(), true, Some("background work runs"), true, false),
            (o, idle(), false, None, false, false),
            (o, working, false, Some("mid-turn"), true, true),
            (o, waiting, false, Some("on a question"), true, true),
            (o, attached, false, Some("open in tmux"), true, true),
            (o, looping, false, Some("has a /loop"), true, true),
            (o, idle(), true, None, false, false),
        ];
        for (role, stop, background, why, before, after) in cases {
            let m = |waited| DoneMember {
                background,
                waited,
                ..running("s", role, stop)
            };
            let (early, late) = (m(BUSY_WORKER_SECS - 1), m(BUSY_WORKER_SECS));
            assert_eq!(early.busy(), why, "{early:?}");
            assert_eq!(early.holds().is_some(), before, "{early:?}");
            assert_eq!(late.holds().is_some(), after, "{late:?}");
        }
    }

    #[test]
    fn tidy_stops_busy_workers_of_a_done_task_after_the_limit() {
        let held = |orch: StopFacts, worker: StopFacts, waited: u64| TidyTask {
            running: vec![
                running("orch", Role::Orchestrator, orch),
                DoneMember {
                    waited,
                    ..running("impl", Role::Implementer, worker)
                },
            ],
            ..done_task("t", 600)
        };
        let working = pane(PaneState::Working);
        let attached = StopFacts {
            attached: true,
            ..working
        };
        for t in [
            held(idle(), working, BUSY_WORKER_SECS - 1),
            held(idle(), attached, BUSY_WORKER_SECS),
            held(working, working, BUSY_WORKER_SECS),
        ] {
            assert_eq!(
                plan_tidy(std::slice::from_ref(&t), NOW),
                TidyPlan::default(),
                "{t:?}"
            );
        }
        let plan = plan_tidy(&[held(idle(), working, BUSY_WORKER_SECS)], NOW);
        assert_eq!(stop_ids(&plan), ["impl"]);
        assert!(
            plan.stop[0].1.contains("mid-turn after waiting 30 minutes"),
            "{plan:?}"
        );
        assert_eq!(plan.clean, None);
        // A held task does not hold up the next one.
        let plan = plan_tidy(&[held(idle(), working, 0), done_task("next", 600)], NOW);
        assert_eq!(plan.stop, []);
        assert_eq!(plan.clean.as_deref(), Some("next"));
    }

    #[test]
    fn waits_are_counted_and_logged_once() {
        let mut waits = HashMap::new();
        let mut tasks = [TidyTask {
            running: vec![running("impl", Role::Implementer, pane(PaneState::Working))],
            ..done_task("t", 600)
        }];
        let lines = note_waits(&mut waits, &mut tasks, NOW);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("impl (mid-turn)"), "{lines:?}");
        assert_eq!(tasks[0].running[0].waited, 0);

        assert!(note_waits(&mut waits, &mut tasks, NOW + 15).is_empty());
        assert_eq!(tasks[0].running[0].waited, 15);

        tasks[0].running[0].stop = pane(PaneState::Waiting);
        let lines = note_waits(&mut waits, &mut tasks, NOW + 30);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("on a question"), "{lines:?}");
        assert_eq!(tasks[0].running[0].waited, 30, "not started again");

        let limit = NOW + BUSY_WORKER_SECS;
        assert!(note_waits(&mut waits, &mut tasks, limit).is_empty());
        assert_eq!(tasks[0].held(), "");
        assert!(waits.contains_key("t"));

        tasks[0].cleanup = Some(CleanupRow {
            checked_at: limit,
            kept: String::new(),
        });
        assert!(note_waits(&mut waits, &mut tasks, limit).is_empty());
        assert!(waits.is_empty());
    }

    /// A due Done task with these two sessions.
    fn pair(orch: StopFacts, worker: StopFacts) -> [TidyTask; 1] {
        [TidyTask {
            running: vec![
                running("orch", Role::Orchestrator, orch),
                running("impl", Role::Implementer, worker),
            ],
            ..done_task("t", 600)
        }]
    }

    #[test]
    fn a_worker_gets_the_full_time_after_another_wait() {
        let working = pane(PaneState::Working);
        let attached = StopFacts {
            attached: true,
            ..working
        };
        // Long waits without a limit: Rohan has the worker open, or the
        // orchestrator works while the worker is idle.
        for (orch, worker) in [(idle(), attached), (working, idle())] {
            let mut waits = HashMap::new();
            for at in [NOW, NOW + 2400] {
                let mut tasks = pair(orch, worker);
                note_waits(&mut waits, &mut tasks, at);
                assert_eq!(tasks[0].running[1].waited, 0);
                assert_eq!(plan_tidy(&tasks, at), TidyPlan::default());
            }
            if orch == working {
                // It starts to work in the orchestrator's last busy pass.
                note_waits(&mut waits, &mut pair(orch, working), NOW + 2415);
            }
            let mut tasks = pair(idle(), working);
            note_waits(&mut waits, &mut tasks, NOW + 2430);
            let waited = if orch == working { 15 } else { 0 };
            assert_eq!(tasks[0].running[1].waited, waited);
            assert_eq!(plan_tidy(&tasks, NOW + 2430), TidyPlan::default());
        }
    }

    #[test]
    fn a_worker_busy_for_the_whole_time_is_stopped() {
        let mut waits = HashMap::new();
        let mut pass = |worker: StopFacts, at: u64| {
            let mut tasks = pair(idle(), worker);
            note_waits(&mut waits, &mut tasks, at);
            plan_tidy(&tasks, at)
        };
        let working = pane(PaneState::Working);
        assert_eq!(pass(working, NOW), TidyPlan::default());
        let before = NOW + BUSY_WORKER_SECS - 1;
        assert_eq!(pass(working, before), TidyPlan::default());
        let limit = NOW + BUSY_WORKER_SECS;
        assert_eq!(stop_ids(&pass(working, limit)), ["impl"]);
        // Idle once: its next turn starts at 0.
        assert_eq!(pass(idle(), limit + 15).clean.as_deref(), Some("t"));
        assert_eq!(pass(working, limit + 30), TidyPlan::default());
    }

    #[test]
    fn tidy_stops_only_finished_idle_quiet_workers() {
        let mut t = task("t", false);
        t.members = vec![
            worker("stop"),
            TidyMember {
                stop: StopFacts {
                    pane: PaneState::Waiting,
                    ..idle()
                },
                ..worker("waiting")
            },
            TidyMember {
                stop: StopFacts {
                    attached: true,
                    ..idle()
                },
                ..worker("attached")
            },
            TidyMember {
                finished: false,
                ..worker("waited-for")
            },
            TidyMember {
                last_write: Some(NOW - 30),
                ..worker("recent")
            },
            TidyMember {
                role: Role::Orchestrator,
                ..worker("orch")
            },
        ];
        assert_eq!(stop_ids(&plan_tidy(&[t], NOW)), ["stop"]);
    }

    #[test]
    fn tidy_cleans_done_after_grace_and_idle_orchestrator() {
        // R1: just moved to Done → wait for the notice.
        assert_eq!(plan_tidy(&[done_task("t", 30)], NOW).clean, None);
        // Busy orchestrator → wait.
        let with = |f: StopFacts| TidyTask {
            running: vec![running("orch", Role::Orchestrator, f)],
            ..done_task("t", 600)
        };
        for busy in [
            StopFacts {
                pane: PaneState::Working,
                ..idle()
            },
            StopFacts {
                pane: PaneState::Waiting,
                ..idle()
            },
            // R7: Rohan has it open, or it has a /loop.
            StopFacts {
                attached: true,
                ..idle()
            },
            StopFacts {
                looping: true,
                ..idle()
            },
        ] {
            assert_eq!(plan_tidy(&[with(busy)], NOW).clean, None, "{busy:?}");
        }
        assert_eq!(plan_tidy(&[with(idle())], NOW).clean.as_deref(), Some("t"));
        assert_eq!(
            plan_tidy(&[done_task("t", 600)], NOW).clean.as_deref(),
            Some("t")
        );
        // At most one per tick.
        let plan = plan_tidy(&[done_task("a", 600), done_task("b", 600)], NOW);
        assert_eq!(plan.clean.as_deref(), Some("a"));
        // Workers of a task not in Done are not cleaned.
        assert_eq!(plan_tidy(&[task("t", false)], NOW).clean, None);
    }

    #[test]
    fn tidy_retries_kept_worktrees_hourly() {
        let row = |age: u64, kept: &str| {
            Some(CleanupRow {
                checked_at: NOW - age,
                kept: kept.into(),
            })
        };
        let with = |c| TidyTask {
            cleanup: c,
            ..done_task("t", 7200)
        };
        // Cleaned with nothing kept: never again.
        assert_eq!(plan_tidy(&[with(row(7200, ""))], NOW).clean, None);
        // Kept something: retried only after an hour.
        assert_eq!(
            plan_tidy(&[with(row(600, "wt (b): not merged"))], NOW).clean,
            None
        );
        assert_eq!(
            plan_tidy(&[with(row(3700, "wt (b): not merged"))], NOW)
                .clean
                .as_deref(),
            Some("t")
        );
        // R4: reopening clears the row, so it is cleaned again.
        assert_eq!(plan_tidy(&[with(None)], NOW).clean.as_deref(), Some("t"));
    }

    #[test]
    fn a_task_taken_up_again_is_cleaned_once_nothing_runs() {
        let with = |running| TidyTask {
            cleanup: Some(CleanupRow {
                checked_at: NOW - 3700,
                kept: "/wt: made again for a chat".into(),
            }),
            running,
            ..done_task("t", 7200)
        };
        let orch = running("orch", Role::Orchestrator, idle());
        assert_eq!(plan_tidy(&[with(vec![orch])], NOW), TidyPlan::default());
        // Nor is a worker stopped after the limit.
        let worker = DoneMember {
            waited: BUSY_WORKER_SECS,
            ..running("impl", Role::Implementer, pane(PaneState::Working))
        };
        assert_eq!(plan_tidy(&[with(vec![worker])], NOW), TidyPlan::default());
        let plan = plan_tidy(&[with(Vec::new())], NOW);
        assert_eq!(plan.clean.as_deref(), Some("t"));
    }

    #[test]
    fn cleanup_done_records_once() {
        let mut db = Db::open_in_memory().unwrap();
        let t = db
            .create_task(
                "cleanup-test-orch-x1",
                "default",
                IngestKind::Feature,
                "done",
                None,
            )
            .unwrap();
        db.add_member(&t.id, "cleanup-test-impl-x1", Role::Implementer)
            .unwrap();
        assert_eq!(db.cleanup_row(&t.id), None);
        assert_eq!(
            cleanup_with(&db, &t.id, |_| None, |_| Ok((Saved::Same, ()))),
            Report::default()
        );
        assert_eq!(db.cleanup_row(&t.id).unwrap().kept, "");
    }

    #[test]
    fn tidy_input_reads_running_workers_and_unclean_done_tasks() {
        let mut db = Db::open_in_memory().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let t = db
            .create_task("orch", "default", IngestKind::Feature, "testing", None)
            .unwrap();
        for id in ["runs", "stopped"] {
            db.add_member(&t.id, id, Role::Implementer).unwrap();
        }
        let dir = tmp.path().join(&t.id);
        std::fs::create_dir_all(&dir).unwrap();
        let sessions: Vec<Session> = ["orch", "runs", "stopped"]
            .iter()
            .map(|id| {
                let mut s = Session::new(
                    format!("tmux-{id}"),
                    String::new(),
                    "/nowhere".into(),
                    crate::session::Backend::Pi,
                );
                s.id = id.to_string();
                s
            })
            .collect();
        let facts = StopFacts {
            attached: true,
            ..idle()
        };
        let input = |db: &Db, running: &[&str]| {
            let live = running
                .iter()
                .map(|id| (format!("tmux-{id}"), false))
                .collect();
            tidy_input(
                db,
                tmp.path(),
                &sessions,
                &live,
                NOW,
                |_| (facts, false),
                |_| Some(NOW - 7),
            )
        };

        write(&dir, "impl-plan.md", "done; waiting_for: none");
        let got = input(&db, &["orch", "runs"]);
        assert_eq!(got.len(), 1);
        assert!(!got[0].done);
        assert_eq!(got[0].members.len(), 1, "{got:?}");
        let m = &got[0].members[0];
        assert_eq!(m.session_id, "runs");
        assert_eq!(m.role, Role::Implementer);
        assert!(m.finished);
        assert_eq!(m.stop, facts);
        assert_eq!(m.last_write, Some(NOW - 7));

        write(&dir, "impl-plan.md", "done; waiting_for: implementer");
        let got = input(&db, &["orch", "runs"]);
        let m = &got[0].members[0];
        assert!(!m.finished && m.stop.waited_on, "{m:?}");

        db.move_phase(&t.id, "testing", "done", None).unwrap();
        let got = input(&db, &["orch", "runs"]);
        assert_eq!(got.len(), 1);
        assert!(got[0].done && got[0].done_at.is_some(), "{got:?}");
        let member = |id: &str, role| DoneMember {
            name: format!("tmux-{id}"),
            ..running(id, role, facts)
        };
        let runs = member("runs", Role::Implementer);
        let mut all = got[0].running.clone();
        all.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        assert_eq!(all, [member("orch", Role::Orchestrator), runs.clone()]);
        assert_eq!(input(&db, &["runs"])[0].running, [runs]);

        db.record_cleanup(&t.id, "").unwrap();
        assert!(input(&db, &["orch", "runs"]).is_empty());
    }

    #[test]
    fn may_clean_reads_the_task_again() {
        let mut db = Db::open_in_memory().unwrap();
        let t = db
            .create_task("orch", "default", IngestKind::Feature, "done", None)
            .unwrap();
        db.add_member(&t.id, "impl", Role::Implementer).unwrap();
        let find = |id: &str| {
            let mut s = Session::new(
                format!("tmux-{id}"),
                String::new(),
                "/nowhere".into(),
                crate::session::Backend::Pi,
            );
            s.id = id.into();
            Some(s)
        };
        let may = |db: &Db, running: &str, pane: PaneState| {
            let live = HashMap::from([(running.to_string(), false)]);
            let facts = StopFacts { pane, ..idle() };
            may_clean_with(db, &t.id, &live, find, |_| (facts, false))
        };
        assert!(may(&db, "tmux-orch", PaneState::Idle));
        assert!(!may(&db, "tmux-orch", PaneState::Working));
        assert!(!may(&db, "tmux-impl", PaneState::Working));
        assert!(may(&db, "tmux-impl", PaneState::Idle));
        assert!(!may_clean_with(
            &db,
            "no such task",
            &HashMap::new(),
            find,
            |_| (idle(), false)
        ));
        db.record_cleanup(&t.id, "/wt: made again for a chat")
            .unwrap();
        assert!(!may(&db, "tmux-orch", PaneState::Idle), "taken up again");
        assert!(may(&db, "tmux-other", PaneState::Idle), "nothing runs");
        db.clear_cleanup(&t.id).unwrap();
        db.move_phase(&t.id, "done", "review", None).unwrap();
        assert!(!may(&db, "tmux-orch", PaneState::Idle), "moved back");
    }

    #[test]
    fn a_pass_is_overdue_after_ten_minutes() {
        assert!(!overdue(0, NOW), "none runs");
        assert!(!overdue(NOW, NOW));
        assert!(!overdue(NOW - STUCK_SECS, NOW));
        assert!(overdue(NOW - STUCK_SECS - 1, NOW));
        assert!(!overdue(NOW + 5, NOW), "the clock was set back");
    }

    #[test]
    fn a_worktree_without_git_is_kept_and_the_main_checkout_untouched() {
        use crate::repo::git;
        let tmp = tempfile::tempdir().unwrap();
        let clone = crate::repo::tests::clone_fixture(tmp.path());
        let repo = crate::repo::detect(&clone).unwrap();
        let wt = worktree::create_worktree(&repo, "half").unwrap().path;
        std::fs::write(wt.join("unsaved"), "x").unwrap();
        std::fs::write(clone.join("README"), "changed").unwrap();
        std::fs::write(clone.join("new"), "x").unwrap();
        std::fs::remove_file(wt.join(".git")).unwrap();
        let main = || {
            let state = [&["rev-parse", "HEAD"][..], &["status", "--porcelain"]];
            state.map(|args| git(&clone, args).unwrap())
        };
        let before = main();
        assert!(before[1].contains("README") && before[1].contains("new"));
        let mut db = Db::open_in_memory().unwrap();
        let (_, r) = run_cleanup(&mut db, &clone, &[("half", wt.clone())]);
        assert_eq!(main(), before);
        assert_eq!(r.kept.len(), 1, "{r:?}");
        assert!(r.kept[0].contains("its .git is missing"), "{r:?}");
        assert!(r.removed.is_empty(), "{r:?}");
        assert!(wt.join("unsaved").exists());
    }

    /// A worktree at `<tmp>/<name>` on a new branch `b-<name>` off trunk.
    fn worktree_fixture(tmp: &std::path::Path, clone: &std::path::Path, name: &str) -> PathBuf {
        let p = tmp.join(name);
        crate::repo::tests::sh(
            clone,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                &format!("b-{name}"),
                p.to_str().unwrap(),
                "trunk",
            ],
        );
        p
    }

    /// Run `cleanup_with` on a Done task whose members own `wts`.
    fn run_cleanup(
        db: &mut Db,
        clone: &std::path::Path,
        wts: &[(&str, PathBuf)],
    ) -> (String, Report) {
        run_cleanup_ending(db, clone, wts, false, |_| Ok((Saved::Same, ())))
    }

    /// The same for sessions that are `remote`, whose boxes end by `end`.
    fn run_cleanup_ending<L>(
        db: &mut Db,
        clone: &std::path::Path,
        wts: &[(&str, PathBuf)],
        remote: bool,
        end: impl Fn(&Session) -> Result<(Saved, L), String>,
    ) -> (String, Report) {
        run_cleanup_in("done", db, clone, wts, remote, end)
    }

    fn run_cleanup_in<L>(
        phase: &str,
        db: &mut Db,
        clone: &std::path::Path,
        wts: &[(&str, PathBuf)],
        remote: bool,
        end: impl Fn(&Session) -> Result<(Saved, L), String>,
    ) -> (String, Report) {
        let t = db
            .create_task(
                "cleanup-fixture-orch-x1",
                "default",
                IngestKind::Feature,
                phase,
                None,
            )
            .unwrap();
        for (name, _) in wts {
            db.add_member(
                &t.id,
                &format!("cleanup-fixture-{name}-x1"),
                Role::Implementer,
            )
            .unwrap();
        }
        let r = cleanup_with(
            db,
            &t.id,
            |id| {
                let (name, path) = wts
                    .iter()
                    .find(|(n, _)| id == format!("cleanup-fixture-{n}-x1"))?;
                let mut s = Session::new(
                    id.into(),
                    String::new(),
                    path.to_string_lossy().into(),
                    crate::session::Backend::Pi,
                );
                s.id = id.into();
                s.remote = remote;
                s.repo_root = Some(clone.to_string_lossy().into());
                s.branch = Some(format!("b-{name}"));
                s.base_ref = Some("origin/trunk".into());
                Some(s)
            },
            end,
        );
        (t.id, r)
    }

    fn branch_tip(clone: &std::path::Path, branch: &str) -> Option<String> {
        crate::repo::git(
            clone,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ],
        )
    }

    #[test]
    fn cleanup_removes_every_worktree_keeping_unmerged_work() {
        use crate::repo::tests::{clone_fixture, sh};
        let tmp = tempfile::tempdir().unwrap();
        let clone = clone_fixture(tmp.path());
        let wt = |n| worktree_fixture(tmp.path(), &clone, n);
        let (merged, unmerged, dirty, renamed) =
            (wt("merged"), wt("unmerged"), wt("dirty"), wt("renamed"));
        std::fs::write(unmerged.join("f"), "f").unwrap();
        sh(&unmerged, &["add", "."]);
        sh(&unmerged, &["commit", "-q", "-m", "f"]);
        let unmerged_tip = crate::repo::git(&unmerged, &["rev-parse", "HEAD"]).unwrap();
        std::fs::write(dirty.join("scratch"), "x").unwrap();
        sh(&renamed, &["checkout", "-q", "-b", "other"]);
        std::fs::write(renamed.join("g"), "g").unwrap();
        sh(&renamed, &["add", "."]);
        sh(&renamed, &["commit", "-q", "-m", "g"]);
        // A pre-existing merged branch checked out in the worktree is left
        // alone (review R2).
        sh(&clone, &["branch", "b-existing", "trunk"]);
        let existing = wt("ext");
        sh(&existing, &["checkout", "-q", "b-existing"]);

        let mut db = Db::open_in_memory().unwrap();
        let wts = [
            ("merged", merged.clone()),
            ("unmerged", unmerged.clone()),
            ("dirty", dirty.clone()),
            ("renamed", renamed.clone()),
            ("ext", existing.clone()),
        ];
        let (id, r) = run_cleanup(&mut db, &clone, &wts);
        assert!(r.stopped.is_empty());
        assert!(r.kept.is_empty(), "{:?}", r.kept);
        assert_eq!(r.removed.len(), 5, "{:?}", r.removed);
        assert!(r
            .removed
            .contains(&format!("{} (b-merged)", merged.display())));
        for p in [&merged, &unmerged, &dirty, &renamed, &existing] {
            assert!(!p.exists(), "{} still exists", p.display());
        }
        // Merged: branch deleted.
        assert_eq!(branch_tip(&clone, "b-merged"), None);
        // Unmerged: branch kept with its commit.
        assert_eq!(branch_tip(&clone, "b-unmerged"), Some(unmerged_tip));
        assert!(r
            .branches_kept
            .contains(&"b-unmerged: not merged into origin/trunk".to_string()));
        // Dirty: the untracked file was committed to its branch.
        assert!(branch_tip(&clone, "b-dirty").is_some());
        assert_eq!(
            crate::repo::git(&clone, &["show", "b-dirty:scratch"]).as_deref(),
            Some("x")
        );
        // Renamed: the checked-out branch is kept, the recorded one deleted.
        assert!(branch_tip(&clone, "other").is_some());
        assert_eq!(branch_tip(&clone, "b-renamed"), None);
        // Existing: not created by the task, so kept; recorded b-ext deleted.
        assert!(branch_tip(&clone, "b-existing").is_some());
        assert_eq!(branch_tip(&clone, "b-ext"), None);
        assert_eq!(r.branches_kept.len(), 3, "{:?}", r.branches_kept);
        assert_eq!(db.cleanup_row(&id).unwrap().kept, "");
    }

    #[test]
    fn a_detached_head_that_its_branch_has_needs_no_new_branch() {
        use crate::repo::tests::{clone_fixture, sh};
        let tmp = tempfile::tempdir().unwrap();
        let clone = clone_fixture(tmp.path());
        // `ahead`: its branch has one commit more than HEAD, unmerged.
        let ahead = worktree_fixture(tmp.path(), &clone, "ahead");
        std::fs::write(ahead.join("f"), "f").unwrap();
        sh(&ahead, &["add", "."]);
        sh(&ahead, &["commit", "-q", "-m", "f"]);
        let tip = crate::repo::git(&ahead, &["rev-parse", "HEAD"]).unwrap();
        sh(&ahead, &["checkout", "-q", "--detach", "HEAD~1"]);
        let merged = worktree_fixture(tmp.path(), &clone, "merged");
        sh(&merged, &["checkout", "-q", "--detach"]);
        // The name of the last time is taken.
        let again = worktree_fixture(tmp.path(), &clone, "again");
        sh(&clone, &["branch", "b-again-saved", "trunk"]);
        sh(&again, &["checkout", "-q", "--detach"]);
        std::fs::write(again.join("new"), "n").unwrap();

        let mut db = Db::open_in_memory().unwrap();
        let wts = [
            ("ahead", ahead.clone()),
            ("merged", merged.clone()),
            ("again", again.clone()),
        ];
        let (_, r) = run_cleanup(&mut db, &clone, &wts);
        assert!(r.kept.is_empty(), "{:?}", r.kept);
        assert!(!ahead.exists() && !merged.exists() && !again.exists());
        assert_eq!(branch_tip(&clone, "b-ahead"), Some(tip));
        assert_eq!(branch_tip(&clone, "b-ahead-saved"), None);
        assert_eq!(branch_tip(&clone, "b-merged"), None);
        assert_eq!(branch_tip(&clone, "b-merged-saved"), None);
        assert_eq!(
            crate::repo::git(&clone, &["show", "b-again-saved-2:new"]).as_deref(),
            Some("n")
        );
    }

    #[test]
    fn a_task_that_left_done_keeps_its_worktree_and_gets_no_row() {
        let tmp = tempfile::tempdir().unwrap();
        let clone = crate::repo::tests::clone_fixture(tmp.path());
        let wt = worktree_fixture(tmp.path(), &clone, "back");
        std::fs::write(wt.join("unsaved"), "x").unwrap();
        let mut db = Db::open_in_memory().unwrap();
        let wts = [("back", wt.clone())];
        let end = |_: &Session| panic!("its box must not end");
        let (id, r) = run_cleanup_in::<()>("review", &mut db, &clone, &wts, true, end);
        assert_eq!(r, Report::default());
        assert!(wt.join("unsaved").exists());
        assert!(!worktree::is_clean(&wt), "nothing is committed");
        assert_eq!(db.cleanup_row(&id), None);
    }

    #[test]
    fn cleanup_ends_the_box_before_the_worktree() {
        use crate::repo::tests::clone_fixture;
        let tmp = tempfile::tempdir().unwrap();
        let clone = clone_fixture(tmp.path());
        let wt = worktree_fixture(tmp.path(), &clone, "box");
        let wts = [("box", wt.clone())];
        // Its work cannot come back now: nothing is removed.
        let mut db = Db::open_in_memory().unwrap();
        let no_end = |_: &Session| Err::<(Saved, ()), String>("no Sail".into());
        let (id, r) = run_cleanup_ending(&mut db, &clone, &wts, true, no_end);
        assert!(wt.exists());
        assert!(r.kept[0].contains("no Sail"), "{:?}", r.kept);
        assert!(db.cleanup_row(&id).unwrap().kept.contains("no Sail"));
        // The lock that `end` returns: whether the worktree was there when it went.
        struct Lock<'a>(&'a Path, &'a std::cell::Cell<Option<bool>>);
        impl Drop for Lock<'_> {
            fn drop(&mut self) {
                self.1.set(Some(self.0.exists()));
            }
        }
        let freed = std::cell::Cell::new(None);
        // What the end brings back is on the branch, and no hook of it ran.
        let mut db = Db::open_in_memory().unwrap();
        let (_, r) = run_cleanup_ending(&mut db, &clone, &wts, true, |s| {
            std::fs::write(PathBuf::from(&s.worktree_path).join("late"), "work").unwrap();
            Ok((Saved::Done, Lock(&wt, &freed)))
        });
        assert!(r.kept.is_empty(), "{:?}", r.kept);
        assert!(!wt.exists());
        assert_eq!(freed.get(), Some(false), "no message until it is gone");
        assert_eq!(
            crate::repo::git(&clone, &["show", "b-box:late"]).as_deref(),
            Some("work")
        );
    }

    #[test]
    fn cleanup_saves_detached_head() {
        use crate::repo::tests::{clone_fixture, sh};
        let tmp = tempfile::tempdir().unwrap();
        let clone = clone_fixture(tmp.path());
        let detached = worktree_fixture(tmp.path(), &clone, "detached");
        sh(&detached, &["checkout", "-q", "--detach"]);
        std::fs::write(detached.join("d"), "d").unwrap();
        sh(&detached, &["add", "."]);
        sh(&detached, &["commit", "-q", "-m", "d"]);
        let tip = crate::repo::git(&detached, &["rev-parse", "HEAD"]).unwrap();
        // Detached at trunk (merged) with uncommitted work (review R1): the
        // WIP must land on the saved branch, which is then kept.
        let dirty = worktree_fixture(tmp.path(), &clone, "dirtydet");
        sh(&dirty, &["checkout", "-q", "--detach"]);
        std::fs::write(dirty.join("wip"), "w").unwrap();

        let mut db = Db::open_in_memory().unwrap();
        let (_, r) = run_cleanup(
            &mut db,
            &clone,
            &[("detached", detached.clone()), ("dirtydet", dirty.clone())],
        );
        assert!(r.kept.is_empty(), "{:?}", r.kept);
        assert!(!detached.exists() && !dirty.exists());
        assert_eq!(branch_tip(&clone, "b-detached-saved"), Some(tip));
        assert_eq!(
            crate::repo::git(&clone, &["show", "b-dirtydet-saved:wip"]).as_deref(),
            Some("w")
        );
    }
}
