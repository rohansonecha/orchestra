// watch.rs — `orchestra watch`: the one process that wakes a task's
// orchestrator or workers when a document's status line waits on them.
//
// It runs in its own tmux session (`orchestra-watch`), started by the TUI,
// `orchestra serve` and `orchestra task`, so it works with the TUI closed.
// A single-row lease in the DB keeps it to one process. Every 5 s it reads
// every open task's documents, decides with docwatch::decide, and sends
// (resuming a stopped session first). When the binary is rebuilt it
// switches to it (handover.rs). Once a day it also syncs Sail's model list (sail.rs).
// Every tick it ends the artifacts whose task is over (artifact.rs) and
// checks ~/.orchestra/env (env_backup.rs). Every 10 s it notifies Rohan's
// devices of what needs him (push/) and saves the thread ids of new Codex
// sessions (codex_server.rs). Every 15 s it stops finished
// workers, cleans up a Done task (cleanup.rs) and stops idle sessions
// (idle.rs). It tells a task when the build that its merged PR waited for
// runs (install_wait.rs).

use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::Path;
use std::sync::atomic::AtomicU8;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::app::{pane_state, PaneState};
use crate::commands::{self, SendError};
use crate::db::{Db, Member, TaskRecord};
use crate::docs;
use crate::docwatch::{self, Agent, Decision, Doc, WaitState};
use crate::handover::Service;
use crate::history;
use crate::lead;
use crate::message::Message;
use crate::outbox::{self, Told};
use crate::paths;
use crate::session::{self, Session};
use crate::spawn;
use crate::switch;
use crate::task::{self, Role};

/// The watcher's tmux session name.
pub fn tmux_name() -> String {
    std::env::var("ORCHESTRA_WATCH_NAME")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "orchestra-watch".into())
}

/// Start the watcher in tmux unless it is running.
///
/// Orchestra's tmux setup turns `remain-on-exit` on globally, so a watcher
/// that exited leaves its session behind with a dead pane. `ensure` kills
/// such a session and starts a new one, and turns `remain-on-exit` off for
/// the watcher's own session so that its next exit ends the session.
pub fn ensure() {
    if cfg!(test) {
        return;
    }
    let name = tmux_name();
    if watcher_running(&name) {
        return;
    }
    if session::tmux_alive(&name) {
        session::kill_tmux(&name);
    }
    let Ok(mut exe) = std::env::current_exe() else {
        return;
    };
    // Its file was replaced: a Sailbox's link runs for days.
    if !exe.exists() {
        exe = session::orchestra_bin().into();
    }
    let _ = crate::tmux::cmd([
        OsStr::new("new-session"),
        OsStr::new("-d"),
        OsStr::new("-s"),
        OsStr::new(&name),
        OsStr::new("-e"),
        OsStr::new(&format!("HOME={}", paths::home().display())),
        OsStr::new("-e"),
        OsStr::new(&format!("ORCHESTRA_WATCH_NAME={name}")),
        exe.as_os_str(),
        OsStr::new("watch"),
    ])
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    .status();
    let _ = tmux(&["set-option", "-t", &name, "remain-on-exit", "off"]);
}

/// True when the tmux session `name` exists and its pane is not dead.
pub fn watcher_running(name: &str) -> bool {
    if !session::tmux_alive(name) {
        return false;
    }
    let out = crate::tmux::cmd(["display-message", "-p", "-t", name, "#{pane_dead}"])
        .stderr(std::process::Stdio::null())
        .output();
    matches!(out, Ok(o) if o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "0")
}

fn tmux(args: &[&str]) -> std::io::Result<std::process::ExitStatus> {
    crate::tmux::cmd(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
}

fn mtime(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

/// Seconds between two ticks of the watcher.
const TICK_SECS: u64 = 5;
/// Refused leases in a row before a watcher gives up. One started just after
/// another one ended must outlast the old lease, which is free only when it
/// is more than 30 s old: the 8th try comes 35 s after the first.
const LEASE_TRIES: u64 = 8;

/// The watcher's loop. Exits when another watcher holds the lease.
pub fn run() -> anyhow::Result<()> {
    let mut service = Service::start("watch")?;
    let mut db = Db::open_default().map_err(|e| {
        log(&format!("{e}; exiting"));
        anyhow::Error::msg(e)
    })?;
    log(&format!("started (pid {})", std::process::id()));
    // Refused leases in a row.
    let mut refused = 0;
    let mut sweeping = false;
    let mut was_stuck = false;
    let mut lost = false;
    let mut env_backup = crate::env_backup::EnvBackup::default();
    let mut installs = crate::install_wait::Installs::default();
    loop {
        // Writes to a lost file would be seen by nobody.
        if db.file_lost() {
            match Db::open_default() {
                Ok(new) => {
                    log("the database file was replaced; opened the new one");
                    db = new;
                }
                Err(e) => {
                    if !lost {
                        log(&format!("{e}; waiting for it"));
                    }
                    lost = true;
                    std::thread::sleep(Duration::from_secs(TICK_SECS));
                    continue;
                }
            }
        }
        lost = false;
        let now = session::unix_now();
        // Then no cleanup and no work on the Sailboxes starts in this pass:
        // the restart waits for them, and work started in every pass would
        // put it off for ever.
        let changed = service.poll();
        // Before this pass starts anything: what the last one started has had
        // TICK_SECS to end.
        if changed && !halfway(now) {
            log("binary changed; re-exec");
            service.exec(&[]);
        }
        match db.take_watcher_lease(std::process::id(), now) {
            Ok(true) => {
                refused = 0;
                // Only the watcher that holds the lease sweeps; in its own
                // thread because a tick can take longer than a second.
                if !sweeping {
                    sweeping = true;
                    std::thread::spawn(|| {
                        let mut sweeper = crate::lowprio::Sweeper::default();
                        loop {
                            sweeper.sweep();
                            std::thread::sleep(Duration::from_secs(1));
                        }
                    });
                }
                tick(&db, now);
                // A new build is about to replace this one.
                if !changed {
                    installs.tick(&db, now);
                }
                crate::outbox::tick(&db, now);
                crate::sail::tick(&db, now);
                crate::artifact::tick(&db, now);
                crate::codex_server::save_thread_ids(now);
                if !changed {
                    crate::push::tick(now);
                    crate::cleanup::tick(now, true);
                    crate::cargo_trim::tick(now);
                    crate::remote::upkeep::tick(now);
                }
                env_backup.tick();
            }
            Ok(false) => {
                refused += 1;
                if refused >= LEASE_TRIES {
                    log("another watcher holds the lease; exiting");
                    while halfway(session::unix_now()) {
                        std::thread::sleep(Duration::from_secs(1));
                    }
                    return Ok(());
                }
            }
            // A DB busy past its timeout: try again next tick.
            Err(e) => {
                log(&format!(
                    "could not take the lease ({e}); skipping this tick"
                ));
                // Finished workers and idle sessions are stopped all the
                // same. A Done task waits: its cleanup could not be recorded.
                if !changed {
                    crate::cleanup::tick(now, false);
                }
            }
        }
        let stuck = crate::cleanup::stuck(now);
        if stuck && !was_stuck {
            log("a cleanup has run for over 10 minutes");
        }
        was_stuck = stuck;
        std::thread::sleep(Duration::from_secs(TICK_SECS));
    }
}

/// A cleanup, a notification, a message being sent or work on the Sailboxes
/// is running and does not hang: an exit or exec would end its thread halfway.
fn halfway(now: u64) -> bool {
    let cleaning = crate::cleanup::busy() && !crate::cleanup::stuck(now);
    cleaning
        || crate::push::busy(now)
        || crate::remote::upkeep::busy(now)
        || crate::handover::busy(None)
}

/// How long Claude Code gets to redraw after a declined recommendation.
const REDRAW_WAIT: Duration = Duration::from_secs(1);

/// What `read` says the pane is doing. A plugin recommendation is no question
/// for Rohan: `decline` closes it, and the pane is read again, as the prompt
/// can open in the middle of a turn and hides that the agent is working.
fn state_past_offer(
    mut read: impl FnMut() -> PaneState,
    decline: impl FnOnce() -> bool,
) -> PaneState {
    let state = read();
    if state == PaneState::Waiting && decline() {
        read()
    } else {
        state
    }
}

/// What a role's session is doing.
pub(crate) fn agent(s: Option<&Session>) -> Agent {
    let Some(s) = s else { return Agent::Missing };
    if !commands::agent_alive(&s.name) {
        return Agent::Stopped;
    }
    let decline = || {
        let closed = s.backend == session::Backend::Claude && commands::dismiss_offer(&s.name);
        if closed {
            std::thread::sleep(REDRAW_WAIT);
        }
        closed
    };
    match state_past_offer(|| pane_state(&s.name), decline) {
        PaneState::Idle => Agent::Idle,
        PaneState::Working => Agent::Working,
        PaneState::Waiting => Agent::Asking,
    }
}

fn unix_secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Sessions with a `deliver` running. A later tick leaves their documents
/// alone until it ends, so it never types into a session being resumed.
static DELIVERING: Mutex<Option<HashSet<String>>> = Mutex::new(None);

pub(crate) fn delivering(name: &str) -> bool {
    DELIVERING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|set| set.contains(name))
}

pub(crate) fn set_delivering(name: &str, on: bool) {
    let mut g = DELIVERING.lock().unwrap_or_else(|e| e.into_inner());
    let set = g.get_or_insert_with(HashSet::new);
    if on {
        set.insert(name.to_string());
    } else {
        set.remove(name);
    }
}

/// One text to type into a session, and the doc_waits row it came from.
struct Pending {
    task_id: String,
    /// `docs::Watched::key`.
    doc: String,
    text: String,
}

/// One pass over every open task's documents and its workers' briefs.
pub fn tick(db: &Db, now: u64) {
    let phases = db.phases();
    // Sends grouped by session, so a stopped session is resumed once.
    let mut sends: Vec<(Session, Vec<Pending>)> = Vec::new();
    for t in db.load_tasks().values() {
        if phases.is_last(&t.phase) {
            continue;
        }
        let orch = db
            .orchestrator_of(&t.id)
            .and_then(|id| spawn::find_session(&id));
        let dir = paths::task_dir(&t.id);
        for docs::Watched { key, path } in docs::watched(&dir, &db.worker_briefs(&t.id)) {
            let Some(st) = docs::read_status(&path) else {
                // Deleted: nothing waits any more. A file without a status
                // line may be half written, so its row stays.
                if matches!(path.try_exists(), Ok(false)) && db.doc_wait(&t.id, &key).is_some() {
                    db.clear_doc_wait(&t.id, &key);
                }
                continue;
            };
            let Some(changed) = mtime(&path) else {
                continue;
            };
            let row = db.doc_wait(&t.id, &key);
            let role = docwatch::waiting_role(&st);
            if role.is_none() && row.is_none() {
                continue;
            }
            let worker = match role {
                Some(r) if r != Role::Orchestrator => task::worker_for(db, &t.id, r, &path),
                _ => None,
            };
            let orch_agent = if role.is_some() {
                agent(orch.as_ref())
            } else {
                Agent::Missing
            };
            let waiting = match role {
                Some(Role::Orchestrator) => orch_agent,
                Some(_) => agent(worker.as_ref()),
                None => Agent::Missing,
            };
            let file = docs::label(&key);
            let doc = Doc {
                file: &file,
                path: &path,
                status: &st,
                changed_at: unix_secs(changed),
                own_worktree: worker
                    .as_ref()
                    .is_some_and(|w| w.owned_worktree().is_some()),
            };
            let short = &t.id[..t.id.len().min(8)];
            match docwatch::decide(&doc, row.as_ref(), waiting, orch_agent, now) {
                Decision::Nothing => {}
                Decision::Clear => db.clear_doc_wait(&t.id, &key),
                Decision::Store(w) => {
                    // Stuck, Ignored and Acked are stored once per line.
                    match w.state {
                        WaitState::Stuck => {
                            log(&format!("{short} {file} stuck on the {}", w.role.as_str()))
                        }
                        WaitState::Ignored => log(&format!("{short} {file} ignored (old)")),
                        WaitState::Acked => {
                            log(&format!("{short} {file} acked by the {}", w.role.as_str()))
                        }
                        _ => {}
                    }
                    let _ = db.set_doc_wait(&t.id, &key, &w);
                }
                Decision::Send { to, send, row: w } => {
                    let Some(role) = role else { continue };
                    let target = if to == Role::Orchestrator {
                        orch.as_ref()
                    } else {
                        worker.as_ref()
                    };
                    let Some(s) = target.map(Session::clone_for_read) else {
                        continue;
                    };
                    if delivering(&s.name) {
                        continue; // picked up after the running deliver ends
                    }
                    let text = docwatch::text(&send, to, role, &doc);
                    // Recorded before sending, so a slow send is never repeated.
                    let _ = db.set_doc_wait(&t.id, &key, &w);
                    log(&format!(
                        "{short} {file} {send:?} to {} ({})",
                        s.name,
                        to.as_str()
                    ));
                    let p = Pending {
                        task_id: t.id.clone(),
                        doc: key.clone(),
                        text,
                    };
                    match sends.iter_mut().find(|(o, _)| o.name == s.name) {
                        Some((_, v)) => v.push(p),
                        None => sends.push((s, vec![p])),
                    }
                }
            }
        }
    }
    owed_replies(db, &phases, now);
    stopped_sessions(db, &phases, now);
    for (s, pending) in sends {
        set_delivering(&s.name, true);
        let work = crate::handover::work();
        std::thread::spawn(move || {
            let _work = work;
            let name = s.name.clone();
            deliver(s, pending);
            set_delivering(&name, false);
        });
    }
}

/// Seconds after a relayed tell before a quiet orchestrator counts as not
/// answering: it may still be reading the message.
const OWED_GRACE_SECS: u64 = 60;
/// A reply owed this long is dropped: the lead has long moved on.
const OWED_MAX_SECS: u64 = 24 * 3600;

#[derive(Debug, PartialEq, Eq)]
enum Owed {
    Wait,
    Drop,
    Forward,
}

/// What to do about a reply owed since `told_at` by an orchestrator in
/// state `agent`: wait while it works; forward once it is idle, asking or
/// stopped: its reply if written after the tell, else that none came.
fn owed(told_at: u64, now: u64, agent: Agent) -> Owed {
    let age = now.saturating_sub(told_at);
    if age > OWED_MAX_SECS {
        return Owed::Drop;
    }
    if age < OWED_GRACE_SECS {
        return Owed::Wait;
    }
    match agent {
        Agent::Working => Owed::Wait,
        Agent::Missing => Owed::Drop,
        Agent::Idle | Agent::Asking | Agent::Stopped => Owed::Forward,
    }
}

/// How the forwarded note names the state of the task orchestrator's session.
fn state_words(a: Agent) -> &'static str {
    match a {
        Agent::Idle => "idle (its turn ended)",
        Agent::Asking => "waiting on a question or permission prompt; open it to answer",
        Agent::Stopped => "stopped",
        Agent::Working => "working",
        Agent::Missing => "missing",
    }
}

/// The last message, only when it carries a time no earlier than the tell.
fn reply_since(last: Option<(String, Option<u64>)>, told_at: u64) -> Option<(String, u64)> {
    match last {
        Some((t, Some(at))) if at >= told_at => Some((t, at)),
        _ => None,
    }
}

/// A task orchestrator told something by a project orchestrator that went
/// quiet without `orchestra project notify`: tell the task's project
/// orchestrator, quoting the task orchestrator's last message, once.
fn owed_replies(db: &Db, phases: &crate::phases::Phases, now: u64) {
    for t in db.load_tasks().values() {
        let Some(told_at) = lead::reply_owed_since(&t.id) else {
            continue;
        };
        let orch = db
            .orchestrator_of(&t.id)
            .and_then(|id| spawn::find_session(&id));
        let state = agent(orch.as_ref());
        let short = &t.id[..t.id.len().min(8)];
        match owed(told_at, now, state) {
            Owed::Wait => continue,
            Owed::Drop => {
                lead::clear_reply_owed(&t.id);
                log(&format!("{short} owed reply dropped"));
                continue;
            }
            Owed::Forward => {}
        }
        // Cleared before sending, so a slow send is never repeated.
        lead::clear_reply_owed(&t.id);
        let Some(lead_s) = lead::session(db, &t.project) else {
            log(&format!(
                "{short} owed reply: {} has no orchestrator",
                t.project
            ));
            continue;
        };
        let last = orch
            .as_ref()
            .and_then(|s| Some((s.backend, switch::native_transcript(s)?)))
            .and_then(|(b, p)| history::last_assistant_text_at(b, &p));
        let last = reply_since(last, told_at);
        let text = lead::unanswered_text(
            &lead::task_title(db, t),
            &t.id,
            phases.label(&t.phase),
            told_at,
            state_words(state),
            last.as_ref().map(|(s, at)| (s.as_str(), *at)),
        );
        log(&format!("{short} owed reply forwarded to {}", lead_s.name));
        let work = crate::handover::work();
        std::thread::spawn(move || {
            let _work = work;
            match outbox::notify_stored(&lead_s, &text) {
                Told::Sent => {}
                Told::Held => log(&format!("owed reply held for {}", lead_s.name)),
                Told::Failed(e) => log(&format!("owed reply to {}: {e}", lead_s.name)),
            }
        });
    }
}

/// Seconds a session is stopped at a prompt, or failing, before the
/// project's orchestrator is told.
const STOPPED_NOTICE_SECS: u64 = 120;

/// A prompt a task's session is stopped at, or the API error its last turn
/// ended on, kept in the task's directory (`asking-<session>` or
/// `failing-<session>`) so a restarted watcher does not tell of it twice.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Asking {
    since: u64,
    told: bool,
    /// Its name (`app::prompt_name`), which two prompts can share.
    prompt: String,
    /// All it says (`app::menu_text`): another text is another prompt.
    text: String,
}

/// The record to keep, and whether to tell the project's orchestrator now.
/// A new prompt starts a new clock.
fn asking_next(old: Option<Asking>, prompt: &str, text: &str, now: u64) -> (Asking, bool) {
    let mut a = old.filter(|a| a.text == text).unwrap_or(Asking {
        since: now,
        told: false,
        prompt: prompt.to_string(),
        text: text.to_string(),
    });
    let tell = !a.told && now.saturating_sub(a.since) >= STOPPED_NOTICE_SECS;
    a.told |= tell;
    (a, tell)
}

/// Read a record: `<since> <0|1>`, the prompt's name, and its text, a line each.
fn read_asking(path: &Path) -> Option<Asking> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut lines = text.lines();
    let (since, told) = lines.next()?.split_once(' ')?;
    Some(Asking {
        since: since.parse().ok()?,
        told: match told {
            "0" => false,
            "1" => true,
            _ => return None,
        },
        prompt: lines.next()?.to_string(),
        text: lines.next()?.to_string(),
    })
}

fn write_asking(path: &Path, a: &Asking) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(
        path,
        format!(
            "{} {}\n{}\n{}\n",
            a.since,
            u8::from(a.told),
            a.prompt,
            a.text
        ),
    )
}

/// The middle part of the notice about a session stopped at `prompt`.
fn asking_what(prompt: &str) -> String {
    format!(
        "stopped at a prompt for 2 minutes: \"{prompt}\". Rohan must answer it: open the \
         task on the board."
    )
}

/// The middle part of the notice about a session failing with `error`.
fn failing_what(error: &str) -> String {
    format!(
        "failing for 2 minutes; its last turn ended in an API error: \"{error}\". It does \
         nothing until someone acts: fix the cause or change its model, then send it a message."
    )
}

/// The notice about session `session`; `what` says what is wrong with it.
fn notice_text(
    title: &str,
    short: &str,
    phase: &str,
    role: &str,
    session: &str,
    what: &str,
) -> String {
    format!("[orchestra] {title} ({short}, {phase}): the {role} session {session} has been {what}")
}

/// Tell the project's orchestrator that `s` has been stopped for
/// `STOPPED_NOTICE_SECS`, once per `text`. `path` holds the record, `name`
/// is the prompt or error in short, and `what` the notice's middle part.
#[allow(clippy::too_many_arguments)]
fn tell_once(
    db: &Db,
    phases: &crate::phases::Phases,
    t: &TaskRecord,
    m: &Member,
    s: &Session,
    path: &Path,
    name: &str,
    text: &str,
    now: u64,
    what: &str,
) {
    let (mut record, tell) = asking_next(read_asking(path), name, text, now);
    let lead_s = if tell {
        lead::session(db, &t.project)
    } else {
        None
    };
    // No orchestrator yet: told once there is one.
    if tell && lead_s.is_none() {
        record.told = false;
    }
    // Written before sending, so a slow send is never repeated.
    if let Err(e) = write_asking(path, &record) {
        log(&format!("cannot write {}: {e}", path.display()));
        return;
    }
    let Some(lead_s) = lead_s else { return };
    let short = task::short_id(&t.id);
    let notice = notice_text(
        &lead::task_title(db, t),
        &short,
        phases.label(&t.phase),
        m.role.as_str(),
        &s.name,
        what,
    );
    log(&format!(
        "{short} {} is stopped ({name}); told {}",
        s.name, lead_s.name
    ));
    let work = crate::handover::work();
    std::thread::spawn(move || {
        let _work = work;
        match outbox::notify_stored(&lead_s, &notice) {
            Told::Sent => {}
            Told::Held => log(&format!("notice held for {}", lead_s.name)),
            Told::Failed(e) => log(&format!("notice to {}: {e}", lead_s.name)),
        }
    });
}

/// Tell the project's orchestrator of each task session that has been
/// stopped at a prompt, which only Rohan can answer, or failing with an API
/// error for `STOPPED_NOTICE_SECS`.
fn stopped_sessions(db: &Db, phases: &crate::phases::Phases, now: u64) {
    let procs = session::claude_procs();
    for t in db.load_tasks().values() {
        if phases.is_last(&t.phase) {
            continue;
        }
        for m in db.members_of(&t.id) {
            let Some(s) = spawn::find_session(&m.session_id) else {
                continue;
            };
            let dir = paths::task_dir(&t.id);
            let asking = dir.join(format!("asking-{}", s.name));
            let failing = dir.join(format!("failing-{}", s.name));
            let state = agent(Some(&s));
            if state == Agent::Asking {
                let (prompt, menu) = crate::app::pane_prompt_and_text(&s.name);
                let what = asking_what(&prompt);
                tell_once(db, phases, t, &m, &s, &asking, &prompt, &menu, now, &what);
            } else {
                let _ = std::fs::remove_file(&asking);
            }
            let error = (state == Agent::Idle)
                .then(|| switch::turn_error(&s, &procs))
                .flatten();
            if let Some(error) = error {
                let what = failing_what(&error);
                tell_once(db, phases, t, &m, &s, &failing, &error, &error, now, &what);
            } else {
                let _ = std::fs::remove_file(&failing);
            }
        }
    }
}

/// Resume `s` if stopped, then type each pending text in order. A
/// delivery that fails marks its doc_waits row Retry (decide sends again
/// after `RETRY_SECS`), or Stuck when it was Retry already.
fn deliver(mut s: Session, pending: Vec<Pending>) {
    for (i, p) in pending.iter().enumerate() {
        let message = Message::pasted(&p.text);
        // The first text also resumes it.
        let sent = if i == 0 {
            let state = AtomicU8::new(commands::SEND_PENDING);
            commands::resume_and_send(&mut s, &message, &state)
        } else {
            commands::send_or_resume(&mut s, &message)
        };
        match sent {
            Ok(()) => {}
            // The text was typed: count it as delivered, so it is not typed
            // again.
            Err(SendError::Unconfirmed(e)) => {
                log(&format!("sent to {} but not taken: {e}", s.name))
            }
            Err(e) => failed(
                std::slice::from_ref(p),
                &format!("could not send to {}: {e}", s.name),
            ),
        }
    }
}

/// Count a failed delivery in each row: Retry the first time, Stuck the
/// second.
fn failed(pending: &[Pending], why: &str) {
    log(why);
    let db = match Db::open_default() {
        Ok(db) => db,
        Err(e) => return log(&format!("failed delivery not recorded: {e}")),
    };
    let now = session::unix_now();
    for p in pending {
        let Some(w) = db.doc_wait(&p.task_id, &p.doc) else {
            continue;
        };
        // Stuck: the notice about a stuck worker failed; it is not resent.
        let state = if matches!(w.state, WaitState::Retry | WaitState::Stuck) {
            WaitState::Stuck
        } else {
            WaitState::Retry
        };
        if state == WaitState::Stuck {
            log(&format!(
                "{} {} stuck: could not deliver",
                &p.task_id[..p.task_id.len().min(8)],
                docs::label(&p.doc)
            ));
        }
        let _ = db.set_doc_wait(
            &p.task_id,
            &p.doc,
            &docwatch::Wait {
                state,
                at: now,
                ..w
            },
        );
    }
}

/// Append one line, prefixed with the local time, to logs/watch.log.
pub(crate) fn log(line: &str) {
    use std::io::Write;
    if cfg!(test) {
        return;
    }
    let p = paths::state_dir().join("logs/watch.log");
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_declined_offer_is_read_again() {
        use PaneState::{Idle, Waiting, Working};
        // The state, how often the pane was read, and whether `decline` ran.
        let run = |states: &[PaneState], closes: bool| {
            let (mut reads, mut asked) = (0, false);
            let state = state_past_offer(
                || {
                    reads += 1;
                    states[reads - 1]
                },
                || {
                    asked = true;
                    closes
                },
            );
            (state, reads, asked)
        };
        assert_eq!(run(&[Waiting, Working], true), (Working, 2, true));
        assert_eq!(run(&[Waiting, Idle], true), (Idle, 2, true));
        assert_eq!(run(&[Waiting], false), (Waiting, 1, true));
        assert_eq!(run(&[Working], true), (Working, 1, false));
    }

    #[test]
    fn a_new_watcher_outlasts_the_lease_of_a_dead_one() {
        let db = Db::open_in_memory().unwrap();
        assert!(db.take_watcher_lease(1, 1000).unwrap());
        let took =
            (0..LEASE_TRIES).find(|i| db.take_watcher_lease(2, 1000 + i * TICK_SECS).unwrap());
        assert_eq!(took, Some(LEASE_TRIES - 1), "only the last try gets it");
    }

    #[test]
    fn only_a_reply_after_the_tell_is_quoted() {
        assert_eq!(reply_since(Some(("old".into(), Some(100))), 200), None);
        assert_eq!(
            reply_since(Some(("new".into(), Some(200))), 200),
            Some(("new".into(), 200))
        );
        assert_eq!(reply_since(Some(("x".into(), None)), 200), None);
        assert_eq!(reply_since(None, 200), None);
        assert!(state_words(Agent::Asking).contains("permission prompt"));
    }

    #[test]
    fn owed_reply_waits_for_a_quiet_orchestrator() {
        let t = 1_000_000;
        assert_eq!(owed(t, t + 10, Agent::Idle), Owed::Wait);
        assert_eq!(owed(t, t + 61, Agent::Working), Owed::Wait);
        assert_eq!(owed(t, t + 61, Agent::Idle), Owed::Forward);
        assert_eq!(owed(t, t + 61, Agent::Asking), Owed::Forward);
        assert_eq!(owed(t, t + 61, Agent::Stopped), Owed::Forward);
        assert_eq!(owed(t, t + 61, Agent::Missing), Owed::Drop);
        assert_eq!(owed(t, t + OWED_MAX_SECS + 1, Agent::Working), Owed::Drop);
    }

    #[test]
    fn failing_notice_names_the_session_and_the_error() {
        assert_eq!(
            notice_text(
                "Fix login",
                "01a2",
                "Testing",
                "tester",
                "t-1",
                &failing_what("400: too long")
            ),
            "[orchestra] Fix login (01a2, Testing): the tester session t-1 has been failing \
             for 2 minutes; its last turn ended in an API error: \"400: too long\". It does \
             nothing until someone acts: fix the cause or change its model, then send it a \
             message."
        );
    }

    #[test]
    fn a_prompt_is_told_once_after_two_minutes() {
        let t = 1_000_000;
        let asking = |since, told, prompt: &str| Asking {
            since,
            told,
            prompt: prompt.into(),
            text: format!("{prompt} 1. Yes"),
        };
        let asking_next = |old, prompt: &str, now| {
            super::asking_next(old, prompt, &format!("{prompt} 1. Yes"), now)
        };
        let (a, tell) = asking_next(None, "Trust?", t);
        assert_eq!((&a, tell), (&asking(t, false, "Trust?"), false));
        let (a, tell) = asking_next(Some(a), "Trust?", t + 119);
        assert_eq!((&a, tell), (&asking(t, false, "Trust?"), false));
        let (a, tell) = asking_next(Some(a), "Trust?", t + 120);
        assert_eq!((&a, tell), (&asking(t, true, "Trust?"), true));
        let (a, tell) = asking_next(Some(a), "Trust?", t + 500);
        assert_eq!((&a, tell), (&asking(t, true, "Trust?"), false));
        let (a, tell) = asking_next(Some(a), "Bash command", t + 500);
        assert_eq!((a, tell), (asking(t + 500, false, "Bash command"), false));
    }

    #[test]
    fn two_prompts_with_one_name_are_told_apart() {
        let t = 1_000_000;
        let name = "Bash command: cat <<EOF";
        let (a, _) = asking_next(None, name, "Bash command cat <<EOF one", t);
        let (a, tell) = asking_next(Some(a), name, "Bash command cat <<EOF one", t + 120);
        assert!(tell && a.told);
        let (a, tell) = asking_next(Some(a), name, "Bash command cat <<EOF two", t + 125);
        assert_eq!((a.since, a.told, tell), (t + 125, false, false));
        let (_, tell) = asking_next(Some(a), name, "Bash command cat <<EOF two", t + 245);
        assert!(tell);
    }

    #[test]
    fn asking_record_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("task/asking-x");
        let a = Asking {
            since: 1_000_000,
            told: true,
            prompt: "Trust this folder? /root".into(),
            text: "Trust this folder? /root No, exit".into(),
        };
        write_asking(&path, &a).unwrap();
        assert_eq!(read_asking(&path), Some(a));
        for bad in [
            "",
            "x 0\np\nt\n",
            "5\np\nt\n",
            "5 2\np\nt\n",
            "5 1\n",
            "5 1\np\n",
        ] {
            std::fs::write(&path, bad).unwrap();
            assert_eq!(read_asking(&path), None, "{bad:?}");
        }
        assert_eq!(read_asking(&dir.path().join("none")), None);
    }

    #[test]
    fn no_session_is_missing() {
        assert_eq!(agent(None), Agent::Missing);
    }
}
