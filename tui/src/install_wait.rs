// install_wait.rs — A task whose PR is merged in orchestra's own repository
// waits until a build with it runs: before that, its change does not work.
// `orchestra task merge` records the wait. `Installs::tick`, called by
// `orchestra watch`, finds the PRs merged another way, and tells the task's
// orchestrator (resuming it when stopped) once the build has its PR.
// db install_waits holds one row per task.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::AtomicU8;
use std::sync::mpsc::{self, TryRecvError};

use crate::commands::{self, SendError};
use crate::db::Db;
use crate::docwatch::{self, Agent};
use crate::merge::{self, Gh};
use crate::message::Message;
use crate::paths;
use crate::repo;
use crate::session::{self, Session};
use crate::task::{self, ApprovalPoint};
use crate::watch::{self, log};

/// How often GitHub is asked for merged PRs after a start of the watcher,
/// when not every task could be asked about.
const MAX_LOOKS: u32 = 5;
/// Seconds between two of these looks.
const LOOK_AGAIN_SECS: u64 = 300;
/// Failed sends before orchestra gives up.
const MAX_TRIES: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallState {
    /// The build that runs does not have the PR, or the notice was not sent.
    Waiting,
    Told,
    /// The task was over before the build ran.
    Closed,
    /// The notice could not be sent.
    Failed,
}

impl InstallState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Told => "told",
            Self::Closed => "closed",
            Self::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "waiting" => Some(Self::Waiting),
            "told" => Some(Self::Told),
            "closed" => Some(Self::Closed),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

/// A row of db install_waits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallWait {
    pub url: String,
    /// The merge commit.
    pub commit: String,
    /// As GitHub gives it; compares as text.
    pub merged_at: String,
    pub state: InstallState,
    /// Failed sends.
    pub tries: u32,
    /// When the row last changed.
    pub at: u64,
}

impl InstallWait {
    pub fn short_commit(&self) -> &str {
        self.commit.get(..12).unwrap_or(&self.commit)
    }
}

/// A PR that GitHub says is merged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedPr {
    pub url: String,
    pub commit: String,
    pub merged_at: String,
}

/// Whether a PR of the repo in `dir` reaches Rohan only with an upgrade.
pub fn is_own_repo(dir: &Path) -> bool {
    task::same_repo(dir, &paths::orchestra_checkout())
}

/// Record that the task waits for a build with `pr`. A PR that is not newer
/// than the recorded one changes nothing. Returns whether the row was written.
pub fn record(db: &Db, task_id: &str, pr: &MergedPr, now: u64) -> rusqlite::Result<bool> {
    if db
        .install_wait(task_id)
        .is_some_and(|w| pr.merged_at <= w.merged_at)
    {
        return Ok(false);
    }
    db.set_install_wait(
        task_id,
        &InstallWait {
            url: pr.url.clone(),
            commit: pr.commit.clone(),
            merged_at: pr.merged_at.clone(),
            state: InstallState::Waiting,
            tries: 0,
            at: now,
        },
    )?;
    Ok(true)
}

/// The commit this binary was built from; None when it is not known.
fn built_from() -> Option<&'static str> {
    let commit = env!("ORCHESTRA_GIT_COMMIT");
    let commit = commit.strip_suffix("-dirty").unwrap_or(commit);
    (commit != "unknown").then_some(commit)
}

/// Whether `commit` is in the build made from `built`, by the history in
/// `checkout`.
fn includes(checkout: &Path, built: &str, commit: &str) -> bool {
    repo::git(checkout, &["merge-base", "--is-ancestor", commit, built]).is_some()
}

fn notice(w: &InstallWait, built: &str) -> String {
    format!(
        "[orchestra] Installed: {} (commit {}) is in the orchestra build that now runs ({built}). \
         If your task waited for this, finish it now: check what the task asks to check after the \
         install, move the card with orchestra task move done, and tell Rohan in one line with \
         orchestra project notify.",
        w.url,
        w.short_commit()
    )
}

#[derive(Debug, PartialEq, Eq)]
enum Next {
    Nothing,
    Close,
    Send,
}

/// What to do about a waiting row.
fn next(open: bool, included: bool, agent: Agent, w: &InstallWait, now: u64) -> Next {
    if !open {
        return Next::Close;
    }
    if !included || (w.tries > 0 && now.saturating_sub(w.at) < docwatch::RETRY_SECS) {
        return Next::Nothing;
    }
    match agent {
        Agent::Idle | Agent::Stopped => Next::Send,
        Agent::Missing | Agent::Working | Agent::Asking => Next::Nothing,
    }
}

/// The row after a send that failed at `now`.
fn after_failure(w: &InstallWait, now: u64) -> InstallWait {
    let tries = w.tries + 1;
    InstallWait {
        state: if tries >= MAX_TRIES {
            InstallState::Failed
        } else {
            InstallState::Waiting
        },
        tries,
        at: now,
        ..w.clone()
    }
}

/// Record the newest merged PR of each open task that has the merge approval,
/// from its worktrees of orchestra's own repository (`own`). False when a
/// task could not be asked about.
fn find_merged(db: &Db, gh: Gh, own: impl Fn(&Path) -> bool, now: u64) -> bool {
    let phases = db.phases();
    let mut complete = true;
    for t in db.load_tasks().values() {
        let approved = || {
            let point = ApprovalPoint::Merge.as_str();
            db.approvals_for(&t.id).iter().any(|a| a.point == point)
        };
        if phases.is_last(&t.phase) || !approved() {
            continue;
        }
        let mut newest: Option<MergedPr> = None;
        for (dir, branch) in merge::worktrees_of(db, &t.id) {
            if !own(&dir) {
                continue;
            }
            match merge::merged_pr(&dir, &branch, gh) {
                Ok(pr) => {
                    let both = newest.into_iter().chain(pr);
                    newest = both.max_by(|a, b| a.merged_at.cmp(&b.merged_at));
                }
                Err(e) => {
                    complete = false;
                    log(&format!(
                        "{} merged PRs of {branch} not read: {e}",
                        task::short_id(&t.id)
                    ));
                }
            }
        }
        if let Some(pr) = newest {
            if let Err(e) = record(db, &t.id, &pr, now) {
                complete = false;
                log(&format!(
                    "{} wait for {} not recorded: {e}",
                    task::short_id(&t.id),
                    pr.url
                ));
            }
        }
    }
    complete
}

/// The watcher's part: what it keeps between two ticks.
#[derive(Default)]
pub struct Installs {
    /// Merge commits known to be in this build, or not: neither changes while
    /// it runs.
    included: HashMap<String, bool>,
    /// Looks at GitHub so far.
    looks: u32,
    next_look: u64,
    /// The look that runs. It sends true when every task was asked about.
    looking: Option<mpsc::Receiver<bool>>,
}

impl Installs {
    pub fn tick(&mut self, db: &Db, now: u64) {
        self.look(now);
        let waits = db.install_waits();
        if waits.is_empty() {
            return;
        }
        let (phases, tasks) = (db.phases(), db.load_tasks());
        for (id, w) in waits {
            let open = tasks.get(&id).is_some_and(|t| !phases.is_last(&t.phase));
            let built = built_from().filter(|b| open && self.includes(b, &w.commit));
            let session = built.and_then(|_| task::orchestrator_session(db, &id));
            if session.as_ref().is_some_and(|s| watch::delivering(&s.name)) {
                continue; // told after the running delivery ends
            }
            let agent = watch::agent(session.as_ref());
            match next(open, built.is_some(), agent, &w, now) {
                Next::Nothing => {}
                Next::Close => {
                    let closed = InstallWait {
                        state: InstallState::Closed,
                        at: now,
                        ..w
                    };
                    if let Err(e) = db.set_install_wait(&id, &closed) {
                        log(&format!(
                            "{} install wait not closed: {e}",
                            task::short_id(&id)
                        ));
                    }
                }
                Next::Send => {
                    if let (Some(s), Some(built)) = (session, built) {
                        tell(db, id, w, s, built, now);
                    }
                }
            }
        }
    }

    fn includes(&mut self, built: &str, commit: &str) -> bool {
        if let Some(known) = self.included.get(commit) {
            return *known;
        }
        let included = includes(&paths::orchestra_checkout(), built, commit);
        self.included.insert(commit.to_string(), included);
        included
    }

    /// Ask GitHub for merged PRs that nobody recorded, in a thread: after a
    /// start of the watcher, until every task was asked about.
    fn look(&mut self, now: u64) {
        if let Some(running) = &self.looking {
            match running.try_recv() {
                Err(TryRecvError::Empty) => return,
                Ok(true) => self.looks = MAX_LOOKS,
                Ok(false) | Err(TryRecvError::Disconnected) => {
                    self.next_look = now + LOOK_AGAIN_SECS;
                }
            }
            self.looking = None;
        }
        if self.looks >= MAX_LOOKS || now < self.next_look {
            return;
        }
        self.looks += 1;
        let (done, looking) = mpsc::channel();
        self.looking = Some(looking);
        std::thread::spawn(move || {
            let complete = match Db::open_default() {
                Ok(db) => find_merged(&db, &merge::run_gh, is_own_repo, now),
                Err(e) => {
                    log(&format!("merged PRs not looked up: {e}"));
                    false
                }
            };
            let _ = done.send(complete);
        });
    }
}

/// Send the notice to the task's orchestrator `s`, in a thread.
fn tell(db: &Db, id: String, w: InstallWait, mut s: Session, built: &str, now: u64) {
    let short = task::short_id(&id);
    let told = InstallWait {
        state: InstallState::Told,
        at: now,
        ..w
    };
    // Recorded before sending, so a slow send is never repeated.
    if let Err(e) = db.set_install_wait(&id, &told) {
        return log(&format!("{short} install notice not recorded: {e}"));
    }
    log(&format!(
        "{short} installed {}; telling {}",
        told.short_commit(),
        s.name
    ));
    let text = notice(&told, built);
    let name = s.name.clone();
    watch::set_delivering(&name, true);
    let work = crate::handover::work();
    std::thread::spawn(move || {
        let _work = work;
        let state = AtomicU8::new(commands::SEND_PENDING);
        match commands::resume_and_send(&mut s, &Message::pasted(&text), &state) {
            Ok(()) => {}
            // The text was typed: it is not typed again.
            Err(SendError::Unconfirmed(e)) => log(&format!("sent to {name} but not taken: {e}")),
            Err(e) => {
                log(&format!("could not send to {name}: {e}"));
                send_failed(&id, &told);
            }
        }
        watch::set_delivering(&name, false);
    });
}

/// Count a failed send in the task's row, unless a newer PR has replaced it.
fn send_failed(id: &str, told: &InstallWait) {
    let recorded = Db::open_default().and_then(|db| {
        if db.install_wait(id).as_ref() != Some(told) {
            return Ok(());
        }
        db.set_install_wait(id, &after_failure(told, session::unix_now()))
            .map_err(|e| e.to_string())
    });
    if let Err(e) = recorded {
        log(&format!("failed install notice not recorded: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::IngestKind;

    const NOW: u64 = 100_000;

    fn wait(tries: u32, at: u64) -> InstallWait {
        InstallWait {
            url: "https://github.com/o/r/pull/1".into(),
            commit: "0123456789abcdef0123456789abcdef01234567".into(),
            merged_at: "2026-10-01T10:00:00Z".into(),
            state: InstallState::Waiting,
            tries,
            at,
        }
    }

    #[test]
    fn next_cases() {
        let retry = docwatch::RETRY_SECS;
        for (what, open, included, agent, tries, age, want) in [
            ("idle", true, true, Agent::Idle, 0, 0, Next::Send),
            ("stopped", true, true, Agent::Stopped, 0, 0, Next::Send),
            (
                "mid-turn waits",
                true,
                true,
                Agent::Working,
                0,
                0,
                Next::Nothing,
            ),
            (
                "on a question waits",
                true,
                true,
                Agent::Asking,
                0,
                0,
                Next::Nothing,
            ),
            (
                "no session",
                true,
                true,
                Agent::Missing,
                0,
                0,
                Next::Nothing,
            ),
            (
                "not in the build",
                true,
                false,
                Agent::Idle,
                0,
                0,
                Next::Nothing,
            ),
            ("task over", false, true, Agent::Idle, 0, 0, Next::Close),
            (
                "task over, not in the build",
                false,
                false,
                Agent::Missing,
                0,
                0,
                Next::Close,
            ),
            (
                "retry only after RETRY_SECS",
                true,
                true,
                Agent::Idle,
                1,
                retry - 1,
                Next::Nothing,
            ),
            ("retry", true, true, Agent::Idle, 1, retry, Next::Send),
        ] {
            let w = wait(tries, NOW - age);
            assert_eq!(next(open, included, agent, &w, NOW), want, "{what}");
        }
    }

    #[test]
    fn a_failed_send_is_tried_three_times() {
        let told = InstallWait {
            state: InstallState::Told,
            ..wait(0, 5)
        };
        let first = after_failure(&told, NOW);
        assert_eq!(first, wait(1, NOW));
        let second = after_failure(&first, NOW + 60);
        assert_eq!(second, wait(2, NOW + 60));
        let third = after_failure(&second, NOW + 120);
        assert_eq!((third.state, third.tries), (InstallState::Failed, 3));
    }

    #[test]
    fn includes_reads_the_history() {
        use crate::repo::tests::sh;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        sh(dir, &["init", "-q"]);
        let commit = |name: &str| {
            sh(dir, &["commit", "-q", "--allow-empty", "-m", name]);
            repo::git(dir, &["rev-parse", "HEAD"]).unwrap()
        };
        let (a, b) = (commit("a"), commit("b"));
        assert!(includes(dir, &b, &a));
        assert!(includes(dir, &b, &b));
        assert!(!includes(dir, &a, &b));
        assert!(!includes(dir, &b, &"1".repeat(40)));
    }

    #[test]
    fn an_older_pr_changes_nothing() {
        let mut db = Db::open_in_memory().unwrap();
        let id = db
            .create_task("s", "default", IngestKind::Feature, "review", None)
            .unwrap()
            .id;
        let pr = |n: u32, merged_at: &str| MergedPr {
            url: format!("https://github.com/o/r/pull/{n}"),
            commit: format!("c{n}"),
            merged_at: merged_at.into(),
        };
        let first = pr(1, "2026-10-02T10:00:00Z");
        assert!(record(&db, &id, &first, 5).unwrap());
        let told = InstallWait {
            state: InstallState::Told,
            ..db.install_wait(&id).unwrap()
        };
        db.set_install_wait(&id, &told).unwrap();
        assert!(!record(&db, &id, &first, 6).unwrap());
        assert!(!record(&db, &id, &pr(2, "2026-10-01T10:00:00Z"), 6).unwrap());
        assert_eq!(db.install_wait(&id), Some(told));
        assert!(record(&db, &id, &pr(3, "2026-10-03T10:00:00Z"), 7).unwrap());
        let w = db.install_wait(&id).unwrap();
        assert_eq!((w.state, w.at), (InstallState::Waiting, 7));
        assert_eq!(w.commit, "c3");
    }

    #[test]
    fn the_notice_says_what_to_do() {
        let text = notice(&wait(0, 0), "abcdef");
        assert!(text.starts_with("[orchestra] Installed: "), "{text}");
        assert!(text.contains("https://github.com/o/r/pull/1 (commit 0123456789ab) "));
        assert!(text.contains("now runs (abcdef)"), "{text}");
        assert!(text.contains("orchestra task move done"), "{text}");
        assert!(!text.contains('\n') && !text.contains("  "), "{text}");
    }
}
