// docwatch.rs — Decide whom a task document's status line waits on and
// what to send them. Pure: the watcher (watch.rs) reads the documents and
// the sessions, calls `decide`, and carries the decision out.
//
// A status line that waits on a role reaches that role's session (resumed
// when stopped). A session that starts a turn after the notice has it
// (acked); one that stays idle gets one reminder after 10 minutes, and is
// then marked stuck (the orchestrator is told, once, when that is a worker).
// db doc_waits holds one row per (task, document or worker's brief).

use std::path::Path;

use crate::docs::DocStatus;
use crate::task::Role;

/// Documents whose status lines changed less than this long ago may be
/// told about on first sight (a watcher that was not running missed them);
/// older ones are taken as already handled.
pub const FRESH_SECS: u64 = 24 * 3600;
/// A worker's notice waits this long after the line changed.
pub const WORKER_GRACE_SECS: u64 = 60;
/// Idle time before the reminder, and again before stuck.
pub const REMIND_SECS: u64 = 600;
/// Wait before sending again after one failed delivery.
pub const RETRY_SECS: u64 = 60;

/// What the waiting role's session is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Agent {
    Missing,
    Stopped,
    Idle,
    Working,
    Asking,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitState {
    Told,
    Reminded,
    Stuck,
    Ignored,
    /// The told session worked after the notice: nothing more until the
    /// line changes.
    Acked,
    /// One delivery failed (resume failed, agent exited, nothing typed):
    /// sent again after `RETRY_SECS`; a second failure stores Stuck.
    Retry,
}

impl WaitState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Told => "told",
            Self::Reminded => "reminded",
            Self::Stuck => "stuck",
            Self::Ignored => "ignored",
            Self::Acked => "acked",
            Self::Retry => "retry",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "told" => Some(Self::Told),
            "reminded" => Some(Self::Reminded),
            "stuck" => Some(Self::Stuck),
            "ignored" => Some(Self::Ignored),
            "acked" => Some(Self::Acked),
            "retry" => Some(Self::Retry),
            _ => None,
        }
    }
}

/// A row of db doc_waits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wait {
    pub line: String,
    pub role: Role,
    pub state: WaitState,
    pub at: u64,
}

/// One document as read now.
pub struct Doc<'a> {
    pub file: &'a str,
    pub path: &'a Path,
    pub status: &'a DocStatus,
    pub changed_at: u64,
    /// Whether the worker it waits on has a worktree of its own.
    pub own_worktree: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Send {
    Notice,
    Reminder,
    /// The worker role has no session: told to the orchestrator.
    NoWorker,
    /// The worker did not act on the notice or the reminder: told to the
    /// orchestrator, once.
    WorkerStuck,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Nothing,
    /// Delete the doc_waits row.
    Clear,
    /// Write the row, send nothing.
    Store(Wait),
    /// Write the row, then send.
    Send {
        to: Role,
        send: Send,
        row: Wait,
    },
}

/// The status line as stored: "{state}; {waiting_for}; {round}".
pub fn status_line(st: &DocStatus) -> String {
    format!("{}; {}; {}", st.state, st.waiting_for, st.round)
}

/// The role a status line waits on: nobody for drafts, the orchestrator
/// when blocked, else the named role.
pub fn waiting_role(st: &DocStatus) -> Option<Role> {
    match st.state.as_str() {
        "draft" => None,
        "blocked" => Some(Role::Orchestrator),
        _ => Role::parse(&st.waiting_for),
    }
}

/// What to do about `doc` given its doc_waits `row` and what the waiting
/// role's session (`waiting`) and the orchestrator are doing.
pub fn decide(
    doc: &Doc,
    row: Option<&Wait>,
    waiting: Agent,
    orchestrator: Agent,
    now: u64,
) -> Decision {
    let Some(role) = waiting_role(doc.status) else {
        return if row.is_some() {
            Decision::Clear
        } else {
            Decision::Nothing
        };
    };
    let line = status_line(doc.status);
    let wait = |state: WaitState| Wait {
        line: line.clone(),
        role,
        state,
        at: now,
    };
    let worker_missing = role != Role::Orchestrator && waiting == Agent::Missing;

    let Some(row) = row.filter(|r| r.line == line) else {
        // A new line. Not told yet: drop the row of the old line, so the
        // old text is told again if the line comes back to it.
        let not_yet = || {
            if row.is_some() {
                Decision::Clear
            } else {
                Decision::Nothing
            }
        };
        if row.is_none() && now.saturating_sub(doc.changed_at) >= FRESH_SECS {
            return Decision::Store(wait(WaitState::Ignored));
        }
        if role == Role::Orchestrator {
            if waiting == Agent::Asking {
                return not_yet();
            }
            return Decision::Send {
                to: Role::Orchestrator,
                send: Send::Notice,
                row: wait(WaitState::Told),
            };
        }
        // The orchestrator writes the line before `worker start` returns.
        if now.saturating_sub(doc.changed_at) < WORKER_GRACE_SECS {
            return not_yet();
        }
        if worker_missing {
            if orchestrator == Agent::Asking {
                return not_yet();
            }
            return Decision::Send {
                to: Role::Orchestrator,
                send: Send::NoWorker,
                row: wait(WaitState::Told),
            };
        }
        if matches!(waiting, Agent::Working | Agent::Asking) {
            return not_yet();
        }
        return Decision::Send {
            to: role,
            send: Send::Notice,
            row: wait(WaitState::Told),
        };
    };

    if !matches!(
        row.state,
        WaitState::Told | WaitState::Reminded | WaitState::Retry
    ) {
        return Decision::Nothing;
    }
    let target = if worker_missing {
        orchestrator
    } else {
        waiting
    };
    let since = now.saturating_sub(row.at);
    // A turn after the notice means it was received.
    if target == Agent::Working {
        return Decision::Store(wait(WaitState::Acked));
    }
    if row.state == WaitState::Retry {
        // The first send again; the row stays Retry, so a second failure
        // ends in Stuck (watch::deliver).
        if matches!(target, Agent::Idle | Agent::Stopped | Agent::Missing) && since >= RETRY_SECS {
            let (to, send) = if worker_missing {
                (Role::Orchestrator, Send::NoWorker)
            } else {
                (role, Send::Notice)
            };
            return Decision::Send {
                to,
                send,
                row: wait(WaitState::Retry),
            };
        }
        return Decision::Nothing;
    }
    if matches!(target, Agent::Idle | Agent::Stopped | Agent::Missing) && since >= REMIND_SECS {
        return match row.state {
            WaitState::Told => {
                let (to, send) = if worker_missing {
                    (Role::Orchestrator, Send::NoWorker)
                } else {
                    (role, Send::Reminder)
                };
                Decision::Send {
                    to,
                    send,
                    row: wait(WaitState::Reminded),
                }
            }
            // The orchestrator ended its turn when it handed over the work,
            // so nobody else would tell it.
            _ if role != Role::Orchestrator && !worker_missing => match orchestrator {
                Agent::Asking => Decision::Nothing,
                Agent::Missing => Decision::Store(wait(WaitState::Stuck)),
                _ => Decision::Send {
                    to: Role::Orchestrator,
                    send: Send::WorkerStuck,
                    row: wait(WaitState::Stuck),
                },
            },
            _ => Decision::Store(wait(WaitState::Stuck)),
        };
    }
    Decision::Nothing
}

/// The text sent to `to` about `doc`, which waits on `role`.
pub fn text(send: &Send, to: Role, role: Role, doc: &Doc) -> String {
    let st = doc.status;
    let file = doc.file;
    let notice = || {
        if to == Role::Orchestrator {
            if st.state == "blocked" {
                format!(
                    "[orchestra] {file} says blocked (waiting for {}, round {}). Run orchestra task status and act on every document waiting for you.",
                    st.waiting_for, st.round
                )
            } else {
                format!(
                    "[orchestra] {file} is {} and waiting for you (round {}). Run orchestra task status and act on every document waiting for you.",
                    st.state, st.round
                )
            }
        } else {
            crate::task::worker_message(role, doc.path, doc.own_worktree)
        }
    };
    match send {
        Send::Notice => notice(),
        Send::Reminder => format!("[orchestra] Reminder: {}", notice().trim_start_matches("[orchestra] ")),
        Send::WorkerStuck => format!(
            "[orchestra] The {r} has not acted on {file} after a notice and a reminder. Run orchestra task status and read its session, then hand it the work again (orchestra task worker start --role {r} --brief {}) or tell Rohan it is blocked.",
            doc.path.display(),
            r = role.as_str()
        ),
        Send::NoWorker => format!(
            "[orchestra] {file} waits for the {r}, but the task has no {r} session. Start one: orchestra task worker start --role {r} --brief {}",
            doc.path.display(),
            r = role.as_str()
        ),
    }
}

/// Stuck documents as shown on a card: "review.md → reviewer, ...";
/// None when there are none. Entries are (doc key, role).
pub fn stuck_text(stuck: &[(String, Role)]) -> Option<String> {
    let parts: Vec<String> = stuck
        .iter()
        .map(|(key, role)| format!("{} → {}", crate::docs::label(key), role.as_str()))
        .collect();
    (!parts.is_empty()).then(|| parts.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(state: &str, w: &str, round: u32) -> DocStatus {
        DocStatus {
            state: state.into(),
            waiting_for: w.into(),
            round,
        }
    }

    const NOW: u64 = 1_000_000;

    #[test]
    fn stuck_text_names_a_brief() {
        assert_eq!(
            stuck_text(&[("/t/brief-chat.md".into(), Role::Implementer)]).as_deref(),
            Some("brief-chat.md → implementer")
        );
    }

    fn doc<'a>(file: &'a str, status: &'a DocStatus, changed_at: u64) -> Doc<'a> {
        Doc {
            file,
            path: Path::new("/t/review.md"),
            status,
            changed_at,
            own_worktree: false,
        }
    }

    fn row(status: &DocStatus, role: Role, state: WaitState, at: u64) -> Wait {
        Wait {
            line: status_line(status),
            role,
            state,
            at,
        }
    }

    #[test]
    fn draft_waits_on_nobody() {
        assert_eq!(waiting_role(&st("draft", "orchestrator", 0)), None);
        assert_eq!(
            waiting_role(&st("blocked", "tester", 1)),
            Some(Role::Orchestrator)
        );
        assert_eq!(waiting_role(&st("ready", "rohan", 0)), None);
        assert_eq!(
            waiting_role(&st("ready", "reviewer", 1)),
            Some(Role::Reviewer)
        );
    }

    #[test]
    fn orchestrator_told_at_once_unless_asking() {
        let s = st("done", "orchestrator", 1);
        let d = doc("impl-plan.md", &s, NOW);
        let told = row(&s, Role::Orchestrator, WaitState::Told, NOW);
        assert_eq!(
            decide(&d, None, Agent::Idle, Agent::Idle, NOW),
            Decision::Send {
                to: Role::Orchestrator,
                send: Send::Notice,
                row: told.clone()
            }
        );
        assert_eq!(
            decide(&d, None, Agent::Asking, Agent::Asking, NOW),
            Decision::Nothing
        );
        assert_eq!(
            decide(&d, None, Agent::Stopped, Agent::Stopped, NOW),
            Decision::Send {
                to: Role::Orchestrator,
                send: Send::Notice,
                row: told
            }
        );
        let t = text(&Send::Notice, Role::Orchestrator, Role::Orchestrator, &d);
        assert!(
            t.contains("impl-plan.md is done and waiting for you (round 1)"),
            "{t}"
        );
        let b = st("blocked", "tester", 1);
        let t = text(
            &Send::Notice,
            Role::Orchestrator,
            Role::Orchestrator,
            &doc("test-plan.md", &b, NOW),
        );
        assert!(t.contains("says blocked"), "{t}");
    }

    #[test]
    fn worker_told_after_grace_when_idle_or_stopped() {
        let s = st("ready", "reviewer", 1);
        assert_eq!(
            decide(
                &doc("review.md", &s, NOW - 10),
                None,
                Agent::Idle,
                Agent::Idle,
                NOW
            ),
            Decision::Nothing
        );
        let d = doc("review.md", &s, NOW - 61);
        let told = row(&s, Role::Reviewer, WaitState::Told, NOW);
        assert_eq!(
            decide(&d, None, Agent::Idle, Agent::Idle, NOW),
            Decision::Send {
                to: Role::Reviewer,
                send: Send::Notice,
                row: told.clone()
            }
        );
        assert_eq!(
            decide(&d, None, Agent::Working, Agent::Idle, NOW),
            Decision::Nothing
        );
        assert_eq!(
            decide(&d, None, Agent::Stopped, Agent::Idle, NOW),
            Decision::Send {
                to: Role::Reviewer,
                send: Send::Notice,
                row: told
            }
        );
        let t = text(&Send::Notice, Role::Reviewer, Role::Reviewer, &d);
        assert!(
            t.contains("/t/review.md") && t.contains("as the reviewer"),
            "{t}"
        );
    }

    #[test]
    fn missing_worker_tells_orchestrator() {
        let s = st("ready", "reviewer", 1);
        // The orchestrator may still be starting the worker.
        assert_eq!(
            decide(
                &doc("review.md", &s, NOW - 10),
                None,
                Agent::Missing,
                Agent::Idle,
                NOW
            ),
            Decision::Nothing
        );
        let d = doc("review.md", &s, NOW - 61);
        let got = decide(&d, None, Agent::Missing, Agent::Idle, NOW);
        assert_eq!(
            got,
            Decision::Send {
                to: Role::Orchestrator,
                send: Send::NoWorker,
                row: row(&s, Role::Reviewer, WaitState::Told, NOW)
            }
        );
        assert_eq!(
            decide(&d, None, Agent::Missing, Agent::Asking, NOW),
            Decision::Nothing
        );
        let t = text(&Send::NoWorker, Role::Orchestrator, Role::Reviewer, &d);
        assert!(
            t.contains("orchestra task worker start --role reviewer"),
            "{t}"
        );
    }

    #[test]
    fn one_reminder_then_stuck() {
        let s = st("ready", "reviewer", 1);
        let d = doc("review.md", &s, NOW - 700);
        let told = row(&s, Role::Reviewer, WaitState::Told, NOW - 601);
        assert_eq!(
            decide(&d, Some(&told), Agent::Idle, Agent::Idle, NOW),
            Decision::Send {
                to: Role::Reviewer,
                send: Send::Reminder,
                row: row(&s, Role::Reviewer, WaitState::Reminded, NOW)
            }
        );
        let reminded = row(&s, Role::Reviewer, WaitState::Reminded, NOW - 601);
        assert_eq!(
            decide(&d, Some(&reminded), Agent::Idle, Agent::Idle, NOW),
            Decision::Send {
                to: Role::Orchestrator,
                send: Send::WorkerStuck,
                row: row(&s, Role::Reviewer, WaitState::Stuck, NOW)
            }
        );
        assert_eq!(
            decide(&d, Some(&reminded), Agent::Idle, Agent::Asking, NOW),
            Decision::Nothing
        );
        assert_eq!(
            decide(&d, Some(&reminded), Agent::Idle, Agent::Missing, NOW),
            Decision::Store(row(&s, Role::Reviewer, WaitState::Stuck, NOW))
        );
        let stuck = row(&s, Role::Reviewer, WaitState::Stuck, NOW - 601);
        assert_eq!(
            decide(&d, Some(&stuck), Agent::Idle, Agent::Idle, NOW),
            Decision::Nothing
        );
        let t = text(&Send::Reminder, Role::Reviewer, Role::Reviewer, &d);
        assert!(t.starts_with("[orchestra] Reminder: New work"), "{t}");
        // A missing worker: the orchestrator is reminded with NoWorker.
        assert!(matches!(
            decide(&d, Some(&told), Agent::Missing, Agent::Idle, NOW),
            Decision::Send {
                to: Role::Orchestrator,
                send: Send::NoWorker,
                ..
            }
        ));
    }

    #[test]
    fn working_acks_the_notice() {
        let s = st("ready", "reviewer", 1);
        let d = doc("review.md", &s, NOW - 700);
        let told = row(&s, Role::Reviewer, WaitState::Told, NOW - 30);
        let acked = row(&s, Role::Reviewer, WaitState::Acked, NOW);
        assert_eq!(
            decide(&d, Some(&told), Agent::Working, Agent::Idle, NOW),
            Decision::Store(acked.clone())
        );
        // Idle long after: no reminder, no stuck.
        assert_eq!(
            decide(&d, Some(&acked), Agent::Idle, Agent::Idle, NOW + 601),
            Decision::Nothing
        );
        let reminded = row(&s, Role::Reviewer, WaitState::Reminded, NOW - 601);
        assert_eq!(
            decide(&d, Some(&reminded), Agent::Working, Agent::Idle, NOW),
            Decision::Store(acked)
        );
    }

    #[test]
    fn a_failed_delivery_is_retried_once() {
        let s = st("ready", "reviewer", 1);
        let d = doc("review.md", &s, NOW - 700);
        let retry = |at| row(&s, Role::Reviewer, WaitState::Retry, at);
        assert_eq!(
            decide(&d, Some(&retry(NOW - 30)), Agent::Stopped, Agent::Idle, NOW),
            Decision::Nothing
        );
        assert_eq!(
            decide(&d, Some(&retry(NOW - 61)), Agent::Stopped, Agent::Idle, NOW),
            Decision::Send {
                to: Role::Reviewer,
                send: Send::Notice,
                row: retry(NOW)
            }
        );
        assert_eq!(
            decide(&d, Some(&retry(NOW - 61)), Agent::Working, Agent::Idle, NOW),
            Decision::Store(row(&s, Role::Reviewer, WaitState::Acked, NOW))
        );
        // A missing worker: the orchestrator gets NoWorker again.
        assert!(matches!(
            decide(&d, Some(&retry(NOW - 61)), Agent::Missing, Agent::Idle, NOW),
            Decision::Send {
                to: Role::Orchestrator,
                send: Send::NoWorker,
                ..
            }
        ));
    }

    #[test]
    fn a_line_that_comes_back_is_told_again() {
        let a = st("done", "orchestrator", 3);
        let b = st("ready", "reviewer", 3);
        let told_a = row(&a, Role::Orchestrator, WaitState::Told, NOW - 100);
        let d = doc("review.md", &b, NOW - 70);
        assert_eq!(
            decide(&d, Some(&told_a), Agent::Working, Agent::Idle, NOW),
            Decision::Clear
        );
        let d = doc("review.md", &a, NOW);
        assert_eq!(
            decide(&d, None, Agent::Idle, Agent::Idle, NOW),
            Decision::Send {
                to: Role::Orchestrator,
                send: Send::Notice,
                row: row(&a, Role::Orchestrator, WaitState::Told, NOW)
            }
        );
    }

    #[test]
    fn same_line_after_a_reviewer_round_is_told_again() {
        let back = st("done", "orchestrator", 3);
        let out = st("ready", "reviewer", 3);
        let mut stored: Option<Wait> = None;
        // Apply a decision to the stored row, as watch::tick does.
        let apply = |d: &Decision, stored: &mut Option<Wait>| match d {
            Decision::Clear => *stored = None,
            Decision::Store(w) | Decision::Send { row: w, .. } => *stored = Some(w.clone()),
            Decision::Nothing => {}
        };
        // (1) Handed back: the orchestrator is told.
        let d1 = decide(
            &doc("review.md", &back, NOW),
            stored.as_ref(),
            Agent::Idle,
            Agent::Idle,
            NOW,
        );
        assert_eq!(
            d1,
            Decision::Send {
                to: Role::Orchestrator,
                send: Send::Notice,
                row: row(&back, Role::Orchestrator, WaitState::Told, NOW)
            }
        );
        apply(&d1, &mut stored);
        // (2) Sent to the reviewer, who works: the old row goes.
        let t2 = NOW + 100;
        let d2 = decide(
            &doc("review.md", &out, t2 - 70),
            stored.as_ref(),
            Agent::Working,
            Agent::Idle,
            t2,
        );
        assert_ne!(
            d2,
            Decision::Nothing,
            "keeping the step-1 row would hide step 3"
        );
        assert_eq!(d2, Decision::Clear);
        apply(&d2, &mut stored);
        assert!(stored.is_none());
        // (3) The exact same line as step 1 comes back: told again.
        let t3 = NOW + 1000;
        let d3 = decide(
            &doc("review.md", &back, t3),
            stored.as_ref(),
            Agent::Idle,
            Agent::Idle,
            t3,
        );
        assert_eq!(
            d3,
            Decision::Send {
                to: Role::Orchestrator,
                send: Send::Notice,
                row: row(&back, Role::Orchestrator, WaitState::Told, t3)
            }
        );
    }

    #[test]
    fn old_docs_are_not_woken() {
        let s = st("done", "orchestrator", 1);
        let d = doc("impl-plan.md", &s, NOW - FRESH_SECS - 1);
        let ignored = row(&s, Role::Orchestrator, WaitState::Ignored, NOW);
        assert_eq!(
            decide(&d, None, Agent::Idle, Agent::Idle, NOW),
            Decision::Store(ignored.clone())
        );
        assert_eq!(
            decide(&d, Some(&ignored), Agent::Idle, Agent::Idle, NOW + 5000),
            Decision::Nothing
        );
    }

    #[test]
    fn new_line_replaces_stuck() {
        let old = st("done", "orchestrator", 1);
        let new = st("done", "orchestrator", 2);
        let stuck = row(&old, Role::Orchestrator, WaitState::Stuck, NOW - 5000);
        let d = doc("impl-plan.md", &new, NOW - FRESH_SECS - 1);
        assert_eq!(
            decide(&d, Some(&stuck), Agent::Idle, Agent::Idle, NOW),
            Decision::Send {
                to: Role::Orchestrator,
                send: Send::Notice,
                row: row(&new, Role::Orchestrator, WaitState::Told, NOW)
            }
        );
    }

    #[test]
    fn no_wait_clears_row() {
        let s = st("ready", "rohan", 0);
        let d = doc("plan.md", &s, NOW);
        let r = Wait {
            line: "x".into(),
            role: Role::Orchestrator,
            state: WaitState::Told,
            at: NOW,
        };
        assert_eq!(
            decide(&d, Some(&r), Agent::Idle, Agent::Idle, NOW),
            Decision::Clear
        );
        assert_eq!(
            decide(&d, None, Agent::Idle, Agent::Idle, NOW),
            Decision::Nothing
        );
    }
}
