// cleanup.rs — stop a task's agents when their work is done, and clean up a
// task when it moves to Done. Never deletes records: only tmux sessions, and
// worktrees/branches that are merged and clean.

use std::path::PathBuf;

use crate::app::{pane_state, PaneState};
use crate::db::{CleanupRow, Db, TaskRecord};
use crate::docs;
use crate::paths;
use crate::phases::Phases;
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
fn log(line: &str) {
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

/// A worker is finished when the task has moved past its role's phase
/// (`Phases::of_role`, compared by position), its document says done, and
/// no task document waits on its role (`waited_for`, docwatch::waiting_role:
/// a review round sent to the implementer marks review.md
/// `waiting_for: implementer`; blocked and draft lines wait on no worker). The
/// orchestrator is never finished; an unknown phase or a role without a
/// phase is not finished.
pub fn worker_finished(
    phases: &Phases,
    role: Role,
    task_phase: &str,
    doc_state: Option<&str>,
    waited_for: bool,
) -> bool {
    let (Some(task_at), Some(role_at)) = (
        phases.index(task_phase),
        phases.of_role(role).and_then(|p| phases.index(&p.key)),
    ) else {
        return false;
    };
    role != Role::Orchestrator && !waited_for && task_at > role_at && doc_state == Some("done")
}

/// True when a document of the task waits on `role` (docwatch::waiting_role).
pub fn waited_for(task_id: &str, role: Role) -> bool {
    waited_for_in(&paths::task_dir(task_id), role)
}

/// `waited_for` over the documents in `dir`.
fn waited_for_in(dir: &std::path::Path, role: Role) -> bool {
    role_waited_on(dir, role)
}

/// True when any document in `dir` waits on `role` (docwatch::waiting_role:
/// `blocked` waits on the orchestrator, `draft` on nobody).
pub fn role_waited_on(dir: &std::path::Path, role: Role) -> bool {
    docs::DOCS
        .iter()
        .filter_map(|d| docs::read_status(&dir.join(d.file)))
        .any(|st| crate::docwatch::waiting_role(&st) == Some(role))
}

/// `worker_finished` for a task member, reading its documents.
pub fn member_finished(phases: &Phases, task: &TaskRecord, role: Role) -> bool {
    let st = docs::read_status(&docs::path(&task.id, role.doc()));
    worker_finished(
        phases,
        role,
        &task.phase,
        st.as_ref().map(|s| s.state.as_str()),
        waited_for(&task.id, role),
    )
}

/// What is known about a session when deciding whether orchestra may stop it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StopFacts {
    pub pane: PaneState,
    /// Rohan has it open in tmux.
    pub attached: bool,
    /// It has a /loop.
    pub looping: bool,
    /// A document of its open task waits on its role.
    pub waited_on: bool,
}

/// Orchestra stops a session on its own (idle suspend, finished worker) only
/// when its pane is idle (not mid-turn, not on a question), nobody has it
/// open, it has no /loop and no document waits on it.
pub fn session_may_stop(f: StopFacts) -> bool {
    f.pane == PaneState::Idle && !f.attached && !f.looping && !f.waited_on
}

/// Stop a member's agent and log why.
pub fn stop_member(sess: &mut Session, why: &str) {
    session::stop(sess, StopReason::Finished, 0);
    log(&format!("stopped {} ({why})", sess.name));
}

/// After a task moved to `to` (CLI, PWA or TUI): stop its finished workers,
/// or every worker when it moved to Done. Only running agents whose
/// pane is idle are stopped. The orchestrator is left alone: a Done task is
/// cleaned up later by the TUI (App::tidy_tasks), once the orchestrator has
/// had its notice and gone idle. Returns the names stopped.
pub fn after_move(db: &Db, task_id: &str, to: &str) -> Vec<String> {
    let mut stopped = Vec::new();
    let Some(task) = db.task(task_id) else {
        return stopped;
    };
    let s = short(task_id);
    let phases = db.phases();
    let done = phases.is_last(to);
    for m in db.members_of(task_id) {
        if m.role == Role::Orchestrator || (!done && !member_finished(&phases, &task, m.role)) {
            continue;
        }
        let Some(mut sess) = spawn::find_session(&m.session_id) else {
            continue;
        };
        if !session::tmux_alive(&sess.name) || pane_state(&sess.name) != PaneState::Idle {
            continue;
        }
        let why = if done {
            format!("task {s} is done")
        } else {
            format!("task {s} moved to {to}; {} done", m.role.doc().file)
        };
        stop_member(&mut sess, &why);
        stopped.push(sess.name.clone());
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

/// A task member, as `plan_tidy` sees it.
#[derive(Debug, Clone)]
pub struct TidyMember {
    pub session_id: String,
    pub role: Role,
    /// Its agent is running.
    pub live: bool,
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
    /// Its running orchestrator; None when it is stopped or there is none.
    /// Cleanup waits until `session_may_stop` allows stopping it.
    pub orchestrator: Option<StopFacts>,
    pub members: Vec<TidyMember>,
}

/// What `App::tidy_tasks` should do this tick.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct TidyPlan {
    /// Session ids of finished workers to stop.
    pub stop: Vec<String>,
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

/// The decisions of `App::tidy_tasks`, given what it knows.
pub fn plan_tidy(tasks: &[TidyTask], now: u64) -> TidyPlan {
    let mut plan = TidyPlan::default();
    for t in tasks.iter().filter(|t| !t.done) {
        for m in &t.members {
            let recent = m
                .last_write
                .is_some_and(|w| now.saturating_sub(w) < RECENT_WRITE_SECS);
            if m.role != Role::Orchestrator
                && m.live
                && m.finished
                && session_may_stop(m.stop)
                && !recent
            {
                plan.stop.push(m.session_id.clone());
            }
        }
    }
    plan.clean = tasks
        .iter()
        .find(|t| {
            t.done
                && t.orchestrator.is_none_or(session_may_stop)
                && t.done_at
                    .is_some_and(|d| now.saturating_sub(d) >= DONE_GRACE_SECS)
                && needs_cleaning(t.cleanup.as_ref(), now)
        })
        .map(|t| t.id.clone());
    plan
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
}

/// Clean up a Done task: stop every agent (orchestrator included), fetch the
/// base, remove each owned worktree and branch that is merged and clean, keep
/// the others and say why, then record the cleanup with what was kept (kept
/// worktrees are retried later, see `needs_cleaning`). Session state files,
/// transcripts, documents and DB rows are never touched.
pub fn cleanup_done(db: &Db, task_id: &str) -> Report {
    cleanup_with(db, task_id, spawn::find_session)
}

/// `cleanup_done` with the session lookup passed in (tests).
fn cleanup_with(db: &Db, task_id: &str, find: impl Fn(&str) -> Option<Session>) -> Report {
    let mut r = Report::default();
    let s = short(task_id);
    let mut fetched: Vec<(PathBuf, String)> = Vec::new();
    for m in db.members_of(task_id) {
        let Some(mut sess) = find(&m.session_id) else {
            continue;
        };
        if session::tmux_alive(&sess.name) {
            stop_member(&mut sess, &format!("task {s} is done"));
            r.stopped.push(sess.name.clone());
        }
        let Some((repo_root, wt, branch)) = sess.owned_worktree() else {
            continue;
        };
        if !wt.exists() {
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
        let reason = if !worktree::is_clean(&wt) {
            Some("uncommitted changes".to_string())
        } else if !worktree::is_merged(&repo_root, &branch, &base) {
            Some(format!("not merged into {base}"))
        } else {
            None
        };
        let why = match reason {
            None => match worktree::remove_worktree(&repo_root, &wt, &branch) {
                Ok(()) => {
                    let item = format!("{} ({branch})", wt.display());
                    log(&format!("removed {item}"));
                    r.removed.push(item);
                    continue;
                }
                Err(e) => e,
            },
            Some(why) => why,
        };
        r.kept.push(format!("{} ({branch}): {why}", wt.display()));
    }
    let kept = r.kept.join("\n");
    // Log kept worktrees only when the list changed since the last check,
    // so the hourly retry does not repeat them.
    if db.cleanup_row(task_id).map(|row| row.kept) != Some(kept.clone()) {
        for item in &r.kept {
            log(&format!("kept {item}"));
        }
    }
    let _ = db.record_cleanup(task_id, &kept);
    log(&format!(
        "task {s} cleaned: {} stopped, {} removed, {} kept",
        r.stopped.len(),
        r.removed.len(),
        r.kept.len()
    ));
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::IngestKind;

    #[test]
    fn worker_finished_rule() {
        let cases = [
            (Role::Implementer, "testing", Some("done"), false, true),
            (
                Role::Implementer,
                "implementation",
                Some("done"),
                false,
                false,
            ),
            (
                Role::Implementer,
                "review",
                Some("in_progress"),
                false,
                false,
            ),
            (Role::Orchestrator, "done", Some("done"), false, false),
            (Role::Tester, "review", None, false, false),
            (Role::Implementer, "bogus", Some("done"), false, false),
            // R2: a review round sent to the implementer (review.md waiting_for: implementer).
            (Role::Implementer, "review", Some("done"), true, false),
        ];
        let seed = Phases::seed();
        for (role, phase, state, waited, want) in cases {
            assert_eq!(
                worker_finished(&seed, role, phase, state, waited),
                want,
                "{role:?} {phase} {state:?} {waited}"
            );
        }
    }

    #[test]
    fn waited_for_reads_every_document() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(
            dir.join("impl-plan.md"),
            "> status: done; waiting_for: orchestrator; round: 1\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("review.md"),
            "> status: ready; waiting_for: implementer; round: 1\n",
        )
        .unwrap();
        assert!(waited_for_in(dir, Role::Implementer));
        assert!(!waited_for_in(dir, Role::Tester));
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

    #[test]
    fn role_waited_on_reads_blocked_and_skips_draft() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join("plan.md"),
            "> status: draft; waiting_for: orchestrator; round: 0\n",
        )
        .unwrap();
        assert!(
            !role_waited_on(d.path(), Role::Orchestrator),
            "a draft waits on nobody"
        );
        std::fs::write(
            d.path().join("test-plan.md"),
            "> status: blocked; waiting_for: tester; round: 1\n",
        )
        .unwrap();
        assert!(
            role_waited_on(d.path(), Role::Orchestrator),
            "blocked waits on the orchestrator"
        );
        assert!(!role_waited_on(d.path(), Role::Tester));
    }

    const NOW: u64 = 1_000_000;

    fn worker(id: &str) -> TidyMember {
        TidyMember {
            session_id: id.into(),
            role: Role::Implementer,
            live: true,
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
            orchestrator: None,
            members: Vec::new(),
        }
    }

    fn done_task(id: &str, since: u64) -> TidyTask {
        TidyTask {
            done_at: Some(NOW - since),
            ..task(id, true)
        }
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
                live: false,
                ..worker("stopped")
            },
            TidyMember {
                role: Role::Orchestrator,
                ..worker("orch")
            },
        ];
        assert_eq!(plan_tidy(&[t], NOW).stop, vec!["stop".to_string()]);
    }

    #[test]
    fn tidy_cleans_done_after_grace_and_idle_orchestrator() {
        // R1: just moved to Done → wait for the notice.
        assert_eq!(plan_tidy(&[done_task("t", 30)], NOW).clean, None);
        // Busy orchestrator → wait.
        let with = |f: StopFacts| TidyTask {
            orchestrator: Some(f),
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
        assert_eq!(cleanup_with(&db, &t.id, |_| None), Report::default());
        assert_eq!(db.cleanup_row(&t.id).unwrap().kept, "");
    }

    #[test]
    fn cleanup_keeps_dirty_and_unmerged_worktrees() {
        use crate::repo::tests::{clone_fixture, sh};
        let tmp = tempfile::tempdir().unwrap();
        let clone = clone_fixture(tmp.path());
        let wt = |name: &str| {
            let p = tmp.path().join(name);
            sh(
                &clone,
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
        };
        let (dirty, unmerged, merged) = (wt("dirty"), wt("unmerged"), wt("merged"));
        std::fs::write(dirty.join("scratch"), "x").unwrap();
        std::fs::write(unmerged.join("f"), "f").unwrap();
        sh(&unmerged, &["add", "."]);
        sh(&unmerged, &["commit", "-q", "-m", "f"]);

        let mut db = Db::open_in_memory().unwrap();
        let t = db
            .create_task(
                "cleanup-fixture-orch-x1",
                "default",
                IngestKind::Feature,
                "done",
                None,
            )
            .unwrap();
        let wts = [
            ("dirty", &dirty),
            ("unmerged", &unmerged),
            ("merged", &merged),
        ];
        for (name, _) in wts {
            db.add_member(
                &t.id,
                &format!("cleanup-fixture-{name}-x1"),
                Role::Implementer,
            )
            .unwrap();
        }
        let r = cleanup_with(&db, &t.id, |id| {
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
            s.repo_root = Some(clone.to_string_lossy().into());
            s.branch = Some(format!("b-{name}"));
            s.base_ref = Some("origin/trunk".into());
            Some(s)
        });
        assert!(r.stopped.is_empty());
        assert_eq!(r.removed, vec![format!("{} (b-merged)", merged.display())]);
        assert_eq!(r.kept.len(), 2, "{:?}", r.kept);
        assert!(
            r.kept
                .iter()
                .any(|k| k.contains("(b-dirty): uncommitted changes")),
            "{:?}",
            r.kept
        );
        assert!(
            r.kept
                .iter()
                .any(|k| k.contains("(b-unmerged): not merged into origin/trunk")),
            "{:?}",
            r.kept
        );
        assert!(dirty.exists() && unmerged.exists() && !merged.exists());
        assert_eq!(db.cleanup_row(&t.id).unwrap().kept, r.kept.join("\n"));
    }
}
