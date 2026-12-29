// idle.rs — Stops sessions nobody uses, to free their memory. `orchestra
// watch` runs it (cleanup::tidy). A stopped session keeps its conversation; a
// message or Enter resumes it.
//
// A session is idle since the latest of: the last pass that saw it in use,
// the last write to its conversation, the last time the web GUI showed its
// chat, and the last time its tmux session was started or opened. After
// Config::suspend_after it is stopped, unless `idle_for` says otherwise.
// session::stop refuses while a message is on its way to it or held for it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::app::{has_background_work, PaneState};
use crate::cleanup::{self, StopFacts};
use crate::config::Config;
use crate::db::Db;
use crate::install_wait::InstallState;
use crate::paths;
use crate::session::{self, ClaudeProc, Session, StopReason};
use crate::spawn;
use crate::switch;
use crate::task::Role;

/// When each running session (by id) was last seen in use, in unix seconds.
/// Kept in memory: after a restart of the watcher every session gets the
/// full time again.
static CLOCK: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);

/// What one pass sees of a running session.
#[derive(Clone, Copy)]
struct Look {
    stop: StopFacts,
    /// Shells or monitors it started still run; a stop would kill them.
    background: bool,
    /// Its last turn ended in an API error. It stays up, so that the board
    /// and the phone keep showing it.
    failing: bool,
    /// Last write to its conversation.
    last_write: Option<u64>,
    /// When the web GUI last showed its chat.
    shown: Option<u64>,
    /// `session::tmux_last_use`.
    tmux_use: Option<u64>,
}

/// Seconds the session `id` has been idle, when it may be stopped for that.
/// Notes in `clock` that it is in use, or that it was seen the first time.
fn idle_for(
    clock: &mut HashMap<String, u64>,
    id: &str,
    look: &Look,
    after: u64,
    now: u64,
) -> Option<u64> {
    let seen = clock.entry(id.to_string()).or_insert(now);
    if look.stop.pane == PaneState::Working
        || look.stop.attached
        || look.stop.looping
        || look.background
    {
        *seen = now;
    }
    let used = (*seen)
        .max(look.tmux_use?)
        .max(look.last_write.unwrap_or(0))
        .max(look.shown.unwrap_or(0));
    let idle = now.saturating_sub(used);
    (idle >= after && !look.failing && cleanup::session_may_stop(look.stop)).then_some(idle)
}

/// Stop the running sessions that were idle for Config::suspend_after.
pub fn pass(db: &Db, sessions: &[Session], live: &HashMap<String, bool>, procs: &[ClaudeProc]) {
    let mut clock = CLOCK.lock().unwrap_or_else(|e| e.into_inner());
    let clock = clock.get_or_insert_with(HashMap::new);
    let Some(after) = Config::suspend_after_in(&paths::config_file()) else {
        clock.clear();
        return;
    };
    forget_old(&open_dir());
    let running = || sessions.iter().filter(|s| looked_after(s, live));
    clock.retain(|id, _| running().any(|s| &s.id == id));
    for s in running() {
        let now = session::unix_now();
        let look = look(db, s, live, procs, now);
        let Some(idle) = idle_for(clock, &s.id, &look, after.as_secs(), now) else {
            continue;
        };
        let Some(mut saved) = spawn::find_session(&s.id) else {
            continue;
        };
        if session::stop(&mut saved, StopReason::Idle, idle / 60) {
            clock.remove(&s.id);
        }
    }
}

/// Whether `s` runs and is stopped here when nobody uses it. A session on a
/// Sailbox is not: its box sleeps by itself.
fn looked_after(s: &Session, live: &HashMap<String, bool>) -> bool {
    live.contains_key(&s.name) && !s.remote
}

fn look(
    db: &Db,
    s: &Session,
    live: &HashMap<String, bool>,
    procs: &[ClaudeProc],
    now: u64,
) -> Look {
    Look {
        stop: StopFacts {
            waited_on: waited_on(db, &s.id),
            ..cleanup::stop_facts(s, live, now)
        },
        background: has_background_work(&s.name),
        failing: switch::turn_error(s, procs).is_some(),
        last_write: cleanup::last_write(&session::followed(s, procs)),
        shown: modified(&open_dir().join(&s.id)),
        tmux_use: session::tmux_last_use(&s.name),
    }
}

/// A document of its open task waits on the session, or the task waits for a
/// build of orchestra and the session is its orchestrator (install_wait.rs).
fn waited_on(db: &Db, id: &str) -> bool {
    let Some((task, role)) = db.task_for_session(id) else {
        return false;
    };
    let briefs = db.worker_briefs(&task.id);
    !db.phases().is_last(&task.phase)
        && (waits_for_install(db, &task.id, role)
            || cleanup::member_docs(&paths::task_dir(&task.id), &briefs, id, role).waited_on)
}

/// Whether the session with `role` gets a notice when a build with the task's
/// merged PR runs.
fn waits_for_install(db: &Db, task_id: &str, role: Role) -> bool {
    role == Role::Orchestrator
        && db
            .install_wait(task_id)
            .is_some_and(|w| w.state == InstallState::Waiting)
}

/// One small file per chat the web GUI showed: its mtime says when.
fn open_dir() -> PathBuf {
    paths::state_dir().join("open")
}

/// Whether the web GUI showed the chat of session `id` in the last `secs`.
pub fn shown_within(id: &str, secs: u64) -> bool {
    modified(&open_dir().join(id)).is_some_and(|at| session::unix_now().saturating_sub(at) < secs)
}

/// The web GUI shows the chat of session `id`; called several times a second.
pub fn mark_open(id: &str) {
    mark_open_in(&open_dir(), id, session::unix_now());
}

fn mark_open_in(dir: &Path, id: &str, now: u64) {
    let file = dir.join(id);
    if modified(&file).is_some_and(|at| now.saturating_sub(at) < 5) {
        return;
    }
    let _ = std::fs::create_dir_all(dir);
    // Not empty: writing nothing to an empty file may keep its mtime.
    let _ = std::fs::write(file, "open\n");
}

/// Remove the files of chats not shown for a day.
fn forget_old(dir: &Path) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let old = |t: SystemTime| t.elapsed().is_ok_and(|d| d > Duration::from_secs(86_400));
        if e.metadata().and_then(|m| m.modified()).is_ok_and(old) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

fn modified(file: &Path) -> Option<u64> {
    let at = std::fs::metadata(file).and_then(|m| m.modified()).ok()?;
    at.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::IngestKind;
    use crate::install_wait::InstallWait;

    const NOW: u64 = 100_000;
    const AFTER: u64 = 1800;

    fn quiet() -> Look {
        Look {
            stop: StopFacts {
                pane: PaneState::Idle,
                attached: false,
                looping: false,
                waited_on: false,
            },
            background: false,
            failing: false,
            last_write: None,
            shown: None,
            tmux_use: Some(0),
        }
    }

    /// `quiet` with one change.
    fn with(change: impl Fn(&mut Look)) -> Look {
        let mut look = quiet();
        change(&mut look);
        look
    }

    /// A clock that last saw session `s` in use at 0.
    fn old_clock() -> HashMap<String, u64> {
        HashMap::from([("s".to_string(), 0)])
    }

    #[test]
    fn a_session_seen_first_gets_the_full_time() {
        let mut clock = HashMap::new();
        let mut at = |now| idle_for(&mut clock, "s", &quiet(), AFTER, now);
        assert_eq!(at(NOW), None);
        assert_eq!(at(NOW + AFTER - 1), None);
        assert_eq!(at(NOW + AFTER), Some(AFTER));
    }

    #[test]
    fn each_kind_of_use_restarts_the_time() {
        for used in [
            with(|l| l.stop.pane = PaneState::Working),
            with(|l| l.stop.attached = true),
            with(|l| l.stop.looping = true),
            with(|l| l.background = true),
        ] {
            let mut clock = old_clock();
            let mut at = |look: &Look, now| idle_for(&mut clock, "s", look, AFTER, now);
            assert_eq!(at(&used, NOW), None);
            assert_eq!(at(&quiet(), NOW + 10), None);
            assert_eq!(at(&quiet(), NOW + AFTER), Some(AFTER));
        }
    }

    #[test]
    fn the_latest_use_counts() {
        let sets: [fn(&mut Look, u64); 3] = [
            |l, at| l.last_write = Some(at),
            |l, at| l.shown = Some(at),
            |l, at| l.tmux_use = Some(at),
        ];
        for set in sets {
            let idle = |at| {
                let look = with(|l| set(l, at));
                idle_for(&mut old_clock(), "s", &look, AFTER, NOW)
            };
            assert_eq!(idle(NOW - 10), None);
            assert_eq!(idle(NOW - AFTER), Some(AFTER));
        }
    }

    #[test]
    fn some_sessions_are_never_idle() {
        let idle = |look: Look| idle_for(&mut old_clock(), "s", &look, AFTER, NOW);
        assert_eq!(idle(quiet()), Some(NOW));
        assert_eq!(idle(with(|l| l.stop.pane = PaneState::Waiting)), None);
        assert_eq!(idle(with(|l| l.stop.waited_on = true)), None);
        assert_eq!(idle(with(|l| l.failing = true)), None);
        assert_eq!(idle(with(|l| l.tmux_use = None)), None);
    }

    #[test]
    fn an_orchestrator_waiting_for_an_install_is_kept() {
        let mut db = Db::open_in_memory().unwrap();
        let id = db
            .create_task("s", "default", IngestKind::Feature, "review", None)
            .unwrap()
            .id;
        assert!(!waits_for_install(&db, &id, Role::Orchestrator));
        let set = |state| {
            let w = InstallWait {
                url: "u".into(),
                commit: "c".into(),
                merged_at: "m".into(),
                state,
                tries: 0,
                at: 1,
            };
            db.set_install_wait(&id, &w).unwrap();
        };
        set(InstallState::Waiting);
        assert!(waits_for_install(&db, &id, Role::Orchestrator));
        assert!(!waits_for_install(&db, &id, Role::Implementer));
        set(InstallState::Told);
        assert!(!waits_for_install(&db, &id, Role::Orchestrator));
    }

    #[test]
    fn a_session_on_a_sailbox_is_left_alone() {
        let live = HashMap::from([("a".to_string(), false)]);
        let backend = session::Backend::Claude;
        let mut s = Session::new("a".into(), String::new(), "/w".into(), backend);
        assert!(looked_after(&s, &live));
        assert!(!looked_after(&s, &HashMap::new()));
        s.remote = true;
        assert!(!looked_after(&s, &live));
    }

    #[test]
    fn an_open_chat_is_marked() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("open");
        let now = session::unix_now();
        mark_open_in(&dir, "a", now);
        assert!(modified(&dir.join("a")).unwrap().abs_diff(now) <= 5);
        std::fs::write(dir.join("b"), "open\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(dir.join("b"))
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(2 * 86_400))
            .unwrap();
        forget_old(&dir);
        assert!(dir.join("a").exists());
        assert!(!dir.join("b").exists());
    }
}
