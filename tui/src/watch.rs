// watch.rs — `orchestra watch`: the one process that wakes a task's
// orchestrator or workers when a document's status line waits on them.
//
// It runs in its own tmux session (`orchestra-watch`), started by the TUI,
// `orchestra serve` and `orchestra task`, so it works with the TUI closed.
// A single-row lease in the DB keeps it to one process. Every 5 s it reads
// every open task's documents, decides with docwatch::decide, and sends
// (resuming a stopped session first). When the binary is rebuilt it
// re-execs itself.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::app::{pane_state, PaneState};
use crate::commands;
use crate::db::Db;
use crate::docs;
use crate::docwatch::{self, Agent, Decision, Doc, WaitState};
use crate::paths;
use crate::session::{self, Session};
use crate::spawn;
use crate::task::{self, Role};

/// The watcher's tmux session name.
pub fn tmux_name() -> String {
    std::env::var("ORCHESTRA_WATCH_NAME").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "orchestra-watch".into())
}

/// Start the watcher in tmux unless it is running.
pub fn ensure() {
    if cfg!(test) {
        return;
    }
    let name = tmux_name();
    if session::tmux_alive(&name) {
        return;
    }
    let Ok(exe) = std::env::current_exe() else { return };
    let _ = std::process::Command::new("tmux")
        .args(["new-session", "-d", "-s", &name, "-e"])
        .arg(format!("HOME={}", paths::home().display()))
        .arg("-e")
        .arg(format!("ORCHESTRA_WATCH_NAME={name}"))
        .arg(&exe)
        .arg("watch")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

fn mtime(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

/// The watcher's loop. Exits when another watcher holds the lease.
pub fn run() -> anyhow::Result<()> {
    let exe = std::env::current_exe()?;
    let built = mtime(&exe);
    let db = Db::open_default();
    log(&format!("started (pid {})", std::process::id()));
    loop {
        let now = session::unix_now();
        if !db.take_watcher_lease(std::process::id(), now) {
            log("another watcher holds the lease; exiting");
            return Ok(());
        }
        tick(&db, now);
        if mtime(&exe) != built {
            log("binary changed; re-exec");
            use std::os::unix::process::CommandExt;
            let e = std::process::Command::new(&exe).arg("watch").exec();
            log(&format!("re-exec failed: {e}"));
        }
        std::thread::sleep(Duration::from_secs(5));
    }
}

/// What a role's session is doing.
fn agent(s: Option<&Session>) -> Agent {
    let Some(s) = s else { return Agent::Missing };
    if !session::tmux_alive(&s.name) {
        return Agent::Stopped;
    }
    match pane_state(&s.name) {
        PaneState::Idle => Agent::Idle,
        PaneState::Working => Agent::Working,
        PaneState::Waiting => Agent::Asking,
    }
}

fn unix_secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// One pass over every open task's documents.
pub fn tick(db: &Db, now: u64) {
    let phases = db.phases();
    for t in db.load_tasks().values() {
        if phases.is_last(&t.phase) {
            continue;
        }
        let orch = db.orchestrator_of(&t.id).and_then(|id| spawn::find_session(&id));
        let dir = paths::task_dir(&t.id);
        for spec in &docs::DOCS {
            let path = dir.join(spec.file);
            let Some(st) = docs::read_status(&path) else { continue };
            let Some(changed) = mtime(&path) else { continue };
            let row = db.doc_wait(&t.id, spec.key);
            let role = docwatch::waiting_role(&st);
            if role.is_none() && row.is_none() {
                continue;
            }
            let worker = match role {
                Some(r) if r != Role::Orchestrator => task::pick_worker(db, &t.id, r),
                _ => None,
            };
            let orch_agent = if role.is_some() { agent(orch.as_ref()) } else { Agent::Missing };
            let waiting = match role {
                Some(Role::Orchestrator) => orch_agent,
                Some(_) => agent(worker.as_ref()),
                None => Agent::Missing,
            };
            let doc = Doc { file: spec.file, path: &path, status: &st, changed_at: unix_secs(changed) };
            let short = &t.id[..t.id.len().min(8)];
            match docwatch::decide(&doc, row.as_ref(), waiting, orch_agent, now) {
                Decision::Nothing => {}
                Decision::Clear => db.clear_doc_wait(&t.id, spec.key),
                Decision::Store(w) => {
                    // Stuck and Ignored are stored once; Told/Reminded only move the clock.
                    match w.state {
                        WaitState::Stuck => log(&format!("{short} {} stuck on the {}", spec.file, w.role.as_str())),
                        WaitState::Ignored => log(&format!("{short} {} ignored (old)", spec.file)),
                        _ => {}
                    }
                    let _ = db.set_doc_wait(&t.id, spec.key, &w);
                }
                Decision::Send { to, send, row: w } => {
                    let Some(role) = role else { continue };
                    let target = if to == Role::Orchestrator { orch.as_ref() } else { worker.as_ref() };
                    let Some(mut s) = target.map(Session::clone_for_read) else { continue };
                    let text = docwatch::text(&send, to, role, &doc);
                    // Recorded before sending, so a slow send is never repeated.
                    let _ = db.set_doc_wait(&t.id, spec.key, &w);
                    log(&format!("{short} {} {send:?} to {} ({})", spec.file, s.name, to.as_str()));
                    std::thread::spawn(move || {
                        if !session::tmux_alive(&s.name) {
                            if let Err(e) = session::resume(&mut s) {
                                log(&format!("could not resume {}: {e}", s.name));
                                return;
                            }
                        }
                        if let Err(e) = commands::send_to_session(&s.name, &text) {
                            log(&format!("could not send to {}: {e}", s.name));
                        }
                    });
                }
            }
        }
    }
}

/// Append one line, prefixed with the local time, to logs/watch.log.
fn log(line: &str) {
    use std::io::Write;
    if cfg!(test) {
        return;
    }
    let p = paths::state_dir().join("logs/watch.log");
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&p) {
        let _ = writeln!(f, "{} {line}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_session_is_missing() {
        assert_eq!(agent(None), Agent::Missing);
    }
}
