// poller.rs — the board's file, tmux and sqlite reads, off the main loop.
//
// The main loop must never wait on a disk read (home is NFS), a tmux call
// or a sqlite query: one slow read froze the whole TUI for seconds. Two
// threads do those reads instead and send their results back:
//
//   main loop ──Refresh / Activity──▶ scanner ──RefreshScan / ActivityScan──▶ main loop
//   main loop ──Watch(panel)───────▶ watcher ──Watched (every 250 ms)──────▶ main loop
//
// The scanner reloads sessions, tasks and phases (about once a second) and
// reads each session's pane and transcript (about every 1.5 s). The watcher
// follows the panel's transcript and documents, so the chat and the
// document viewer update within 250 ms. The main loop only applies results
// (App::poll_background) and draws from what it holds.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, SystemTime};

use crate::app::{self, PaneState};
use crate::cleanup::{self, MemberDocs};
use crate::db::{BoardRead, CleanupRow, Db, TaskRecord, WorkerBrief};
use crate::outbox::OutRow;
use crate::phases::Phases;
use crate::session::{self, Backend, Session};
use crate::switch;
use crate::task::Role;

/// How often the watcher looks at the panel's files.
pub const WATCH_EVERY: Duration = Duration::from_millis(250);

/// A session, as the activity scan needs it.
pub struct ScanSession {
    pub id: String,
    pub name: String,
    pub backend: Backend,
    /// The transcript path found earlier, if any.
    pub known_path: Option<PathBuf>,
    /// A copy to find the transcript with (live sessions, or no path yet).
    pub session: Option<Session>,
    /// Codex: the thread id is not known yet.
    pub find_codex_id: bool,
}

pub struct ActivityRequest {
    pub sessions: Vec<ScanSession>,
    /// The panel's session: its pane is read for a reply the transcript lacks.
    pub panel: Option<String>,
    /// Open tasks, for needs-Rohan and the documents that wait on a role.
    pub tasks: Vec<TaskRecord>,
    /// (task id, session id, role) of every member of an open task.
    pub members: Vec<(String, String, Role)>,
    pub phases: Phases,
    pub tasks_dir: PathBuf,
    /// Transcripts of the adopted sessions the list shows, for summaries.
    pub externals: Vec<(Backend, PathBuf)>,
    /// Read the stuck documents and keep the document watcher running.
    pub watch_docs: bool,
    /// Read what `App::tidy_tasks` needs; the ids of the Done tasks.
    pub tidy: Option<Vec<String>>,
}

/// What `App::tidy_tasks` reads.
pub struct TidyFacts {
    /// Session ids of open tasks' finished workers (`cleanup::member_finished`).
    pub finished: HashSet<String>,
    /// Done tasks: when each moved to Done, and its cleanup row.
    pub done: HashMap<String, (Option<u64>, Option<CleanupRow>)>,
}

/// What the activity scan read for one session.
pub struct SessionScan {
    pub id: String,
    pub name: String,
    pub path: Option<PathBuf>,
    pub mtime: Option<SystemTime>,
    pub state: PaneState,
    pub queued: Vec<String>,
    pub background: Option<String>,
    pub menu: Option<Vec<String>>,
    pub summary: Option<String>,
    /// The API error its last turn ended on, while its agent runs and is idle.
    pub error: Option<String>,
    pub looping: bool,
    pub attached: bool,
    pub codex_id: Option<String>,
    /// Claude: the session id Claude Code moved the session to.
    pub claude_id: Option<String>,
    /// The panel session only: the last finished turn read from its pane.
    pub pane_reply: Option<(String, String)>,
}

pub struct ActivityScan {
    /// tmux sessions (name → attached) when the scan ran.
    pub live: HashMap<String, bool>,
    pub tidy: Option<TidyFacts>,
    pub sessions: Vec<SessionScan>,
    pub panel: Option<String>,
    pub needs_rohan: HashSet<String>,
    /// Session ids of open tasks' members that a document waits on.
    pub waited_on: HashSet<String>,
    pub stuck: Option<HashMap<String, Vec<(String, Role)>>>,
    /// Messages that did not reach their agent yet, by session id.
    pub outbox: HashMap<String, Vec<OutRow>>,
    pub summaries: Vec<(PathBuf, SystemTime, Option<String>)>,
}

pub struct RefreshScan {
    pub live: HashMap<String, bool>,
    pub disk: Vec<Session>,
    /// Live sessions whose agent is ready (their marker exists).
    pub ready: HashSet<String>,
    /// Tasks, members, projects and phases; None when the read failed
    /// (SQLite busy or an I/O error), and the board keeps what it has.
    pub board: Option<BoardRead>,
    /// pi's models.json, to reload the picker.
    pub models_mtime: Option<SystemTime>,
    /// The installed binary is newer than the one running.
    pub new_build: bool,
    /// Of the sessions asked about, the names of those deleted: no
    /// state.json, and not renamed.
    pub gone: HashSet<String>,
    /// config.json; None when it is missing or not valid.
    pub config: Option<crate::config::Config>,
}

/// The binary the board was started from, to notice that `orchestra
/// upgrade` replaced it: the open board keeps running the old build.
pub struct RunningBuild {
    exe: PathBuf,
    built: SystemTime,
}

impl RunningBuild {
    /// Call at startup: once the file is replaced, `current_exe` no longer
    /// names it.
    fn at_start() -> Option<Self> {
        Self::of(std::env::current_exe().ok()?)
    }

    fn of(exe: PathBuf) -> Option<Self> {
        let built = mtime(&exe)?;
        Some(Self { exe, built })
    }

    /// False while the file is missing: a build is replacing it.
    fn replaced(&self) -> bool {
        mtime(&self.exe).is_some_and(|m| m != self.built)
    }
}

/// The panel's files to follow.
#[derive(Clone, PartialEq, Eq)]
pub struct WatchTarget {
    pub session_id: Option<String>,
    pub transcript: Option<PathBuf>,
    pub docs: Vec<PathBuf>,
}

pub struct Watched {
    pub session_id: Option<String>,
    pub mtime: Option<SystemTime>,
    /// Each document: its mtime and text (None when it does not exist).
    pub docs: Vec<(PathBuf, Option<SystemTime>, Option<String>)>,
}

pub enum Request {
    /// Session names held now (to check which are ready).
    Refresh(Vec<String>),
    Activity(Box<ActivityRequest>),
}

pub enum Reply {
    Refresh(Box<RefreshScan>),
    Activity(Box<ActivityScan>),
    Watched(Watched),
}

pub struct Poller {
    pub requests: Sender<Request>,
    pub watch: Sender<WatchTarget>,
    pub replies: Receiver<Reply>,
}

/// Start the scanner and the watcher.
pub fn start(db: Db) -> Poller {
    let (req_tx, req_rx) = channel::<Request>();
    let (watch_tx, watch_rx) = channel::<WatchTarget>();
    let (reply_tx, reply_rx) = channel::<Reply>();
    let tx = reply_tx.clone();
    let build = RunningBuild::at_start();
    std::thread::spawn(move || {
        let mut summaries = HashMap::new();
        let mut errors = HashMap::new();
        while let Ok(req) = req_rx.recv() {
            let reply = match req {
                Request::Refresh(names) => {
                    Reply::Refresh(Box::new(refresh(&db, &names, build.as_ref())))
                }
                Request::Activity(r) => {
                    Reply::Activity(Box::new(activity(&db, *r, &mut summaries, &mut errors)))
                }
            };
            if tx.send(reply).is_err() {
                return;
            }
        }
    });
    std::thread::spawn(move || watcher(watch_rx, reply_tx));
    Poller {
        requests: req_tx,
        watch: watch_tx,
        replies: reply_rx,
    }
}

fn mtime(p: &std::path::Path) -> Option<SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

/// The names in `names` whose state.json is gone from `dir`. A file that
/// cannot be read is not gone, nor is anything while `dir` cannot be.
fn missing(dir: &std::path::Path, names: &[String]) -> HashSet<String> {
    if std::fs::read_dir(dir).is_err() {
        return HashSet::new();
    }
    names
        .iter()
        .filter(|n| {
            let file = dir.join(n).join("state.json");
            std::fs::metadata(file).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        })
        .cloned()
        .collect()
}

/// Sessions, tasks, projects and phases as stored now.
pub fn refresh(db: &Db, names: &[String], build: Option<&RunningBuild>) -> RefreshScan {
    let live = session::tmux_sessions();
    let mut disk = session::load_sessions_with(&live);
    let gone = missing(&crate::paths::sessions_dir(), names);
    if !gone.is_empty() {
        // Deleted, or renamed while `disk` was read: read it again, so a
        // renamed session is found under its new name.
        disk = session::load_sessions_with(&live);
    }
    let mut all: HashSet<&str> = names.iter().map(String::as_str).collect();
    all.extend(disk.iter().map(|s| s.name.as_str()));
    let now = session::unix_now();
    let ready = all
        .into_iter()
        .filter(|n| live.contains_key(*n))
        .filter(|n| {
            let marker = session::ready_marker(n);
            if marker.exists() {
                return true;
            }
            // Its marker never came (another spawn removed it, or its
            // watcher died): a session this old is not starting, and an
            // agent idle at its prompt would show "Starting…" for good.
            if session::still_starting(session::tmux_session_created(n), now) {
                return false;
            }
            let _ = std::fs::write(marker, "");
            true
        })
        .map(str::to_string)
        .collect();
    RefreshScan {
        live,
        disk,
        ready,
        board: db.read_board().ok(),
        models_mtime: mtime(&crate::config::pi_agent_dir().join("models.json")),
        new_build: build.is_some_and(RunningBuild::replaced),
        gone,
        config: crate::config::Config::read(&crate::paths::config_file()),
    }
}

/// Each session's pane and transcript, and the open tasks' documents.
pub fn activity(
    db: &Db,
    req: ActivityRequest,
    summaries: &mut HashMap<PathBuf, (SystemTime, Option<String>)>,
    errors: &mut HashMap<PathBuf, (SystemTime, Option<String>)>,
) -> ActivityScan {
    let mut summary_of =
        |backend: Backend, p: &std::path::Path| -> Option<(SystemTime, Option<String>)> {
            let m = mtime(p)?;
            if let Some((t, s)) = summaries.get(p) {
                if *t == m {
                    return Some((m, s.clone()));
                }
            }
            let s = crate::history::last_assistant_text(backend, p);
            summaries.insert(p.to_path_buf(), (m, s.clone()));
            Some((m, s))
        };
    let approvals = db.last_approvals();
    let needs_rohan = req
        .tasks
        .iter()
        .filter(|t| {
            crate::lead::needs_rohan_in(&req.tasks_dir.join(&t.id), &req.phases, t, &approvals)
        })
        .map(|t| t.id.clone())
        .collect();
    let briefs: HashMap<&str, Vec<WorkerBrief>> = req
        .tasks
        .iter()
        .map(|t| (t.id.as_str(), db.worker_briefs(&t.id)))
        .collect();
    // What the documents say about each of `req.members`, in their order.
    let member_docs: Vec<MemberDocs> = req
        .members
        .iter()
        .map(|(task, id, role)| {
            let briefs = briefs.get(task.as_str()).map_or(&[][..], Vec::as_slice);
            cleanup::member_docs(&req.tasks_dir.join(task), briefs, id, *role)
        })
        .collect();
    let waited_on = req
        .members
        .iter()
        .zip(&member_docs)
        .filter(|(_, docs)| docs.waited_on)
        .map(|((_, id, _), _)| id.clone())
        .collect();
    let live = session::tmux_sessions();
    let mut out = Vec::with_capacity(req.sessions.len());
    // Claude Code's process records, read once for every Claude session.
    let claude_procs = if req.sessions.iter().any(|s| s.backend == Backend::Claude) {
        session::claude_procs()
    } else {
        Vec::new()
    };
    for mut s in req.sessions {
        let is_live = live.contains_key(&s.name);
        // Claude Code may have moved the session to a new id: find its
        // transcript under that one.
        let claude_id = match s.session.as_mut() {
            Some(copy) if is_live && copy.backend == Backend::Claude => {
                let current = copy.external_id.clone().unwrap_or_else(|| copy.id.clone());
                // Adopt only once the new id has a transcript; the next
                // scan retries.
                let new = session::rotated_claude_id_from(
                    &claude_procs,
                    &copy.name,
                    &current,
                    session::pid_alive,
                )
                .filter(|n| session::claude_transcript_exists(copy, n));
                if let Some(n) = &new {
                    session::adopt_claude_id(copy, n);
                }
                new
            }
            _ => None,
        };
        let path = match (&s.session, is_live) {
            (Some(copy), true) => switch::native_transcript(copy),
            (Some(copy), false) => s
                .known_path
                .clone()
                .or_else(|| switch::native_transcript(copy)),
            (None, _) => s.known_path.clone(),
        };
        let codex_id = match &s.session {
            Some(copy) if s.find_codex_id => {
                switch::discover_codex_thread(&copy.worktree_path, copy.created_at)
                    .map(|(id, _)| id)
            }
            _ => None,
        };
        let screen = if is_live {
            app::pane_capture(&s.name, 12)
        } else {
            None
        };
        let state = screen
            .as_deref()
            .map(app::classify_pane)
            .unwrap_or(PaneState::Idle);
        let pane_reply = if req.panel.as_deref() == Some(s.name.as_str())
            && s.backend == Backend::Claude
            && state == PaneState::Idle
            && is_live
        {
            app::pane_capture_joined(&s.name, 400)
                .as_deref()
                .and_then(app::pane_last_reply)
        } else {
            None
        };
        let queued = match (&screen, s.backend) {
            (Some(t), Backend::Pi | Backend::Codex) => app::screen_queue(t),
            _ => Vec::new(),
        };
        let menu = if state == PaneState::Waiting {
            app::read_menu(&s.name).and_then(|(_, m)| m)
        } else {
            None
        };
        let (mtime, summary) = match path.as_deref().and_then(|p| summary_of(s.backend, p)) {
            Some((m, sum)) => (Some(m), sum),
            None => (None, None),
        };
        // Only while idle: an agent that is retrying also has the error as
        // its last line. An unchanged transcript is read once.
        let error = match (&path, mtime) {
            (Some(p), Some(m)) if is_live && state == PaneState::Idle => match errors.get(p) {
                Some((t, e)) if *t == m => e.clone(),
                _ => {
                    let e = crate::history::turn_error(s.backend, p);
                    errors.insert(p.clone(), (m, e.clone()));
                    e
                }
            },
            _ => None,
        };
        out.push(SessionScan {
            looping: live.contains_key(&crate::commands::loop_tmux_name(&s.name)),
            attached: live.get(&s.name).copied().unwrap_or(false),
            background: screen.as_deref().and_then(app::background_work),
            id: s.id,
            name: s.name,
            path,
            mtime,
            state,
            queued,
            menu,
            summary,
            error,
            codex_id,
            claude_id,
            pane_reply,
        });
    }
    let summaries_out = req
        .externals
        .iter()
        .filter_map(|(b, p)| summary_of(*b, p).map(|(m, s)| (p.clone(), m, s)))
        .collect();
    let tidy = req.tidy.map(|done| TidyFacts {
        finished: req
            .members
            .iter()
            .zip(&member_docs)
            .filter(|((task, _, role), docs)| {
                req.tasks
                    .iter()
                    .find(|t| &t.id == task)
                    .is_some_and(|t| cleanup::member_finished(&req.phases, t, *role, **docs))
            })
            .map(|((_, id, _), _)| id.clone())
            .collect(),
        done: done
            .into_iter()
            .map(|id| {
                let at = db.transitions_for(&id).last().map(|t| t.created_at);
                let row = db.cleanup_row(&id);
                (id, (at, row))
            })
            .collect(),
    });
    let stuck = req.watch_docs.then(|| {
        crate::watch::ensure();
        db.stuck_docs()
    });
    let mut outbox: HashMap<String, Vec<OutRow>> = HashMap::new();
    for row in db.outbox_rows() {
        outbox.entry(row.session_id.clone()).or_default().push(row);
    }
    ActivityScan {
        live,
        tidy,
        sessions: out,
        panel: req.panel,
        needs_rohan,
        waited_on,
        stuck,
        outbox,
        summaries: summaries_out,
    }
}

/// Follow the panel's transcript and documents: send their state when it
/// changes, checking every `WATCH_EVERY` and at once on a new target.
fn watcher(rx: Receiver<WatchTarget>, tx: Sender<Reply>) {
    let mut target: Option<WatchTarget> = None;
    let mut last: Option<(Option<SystemTime>, Vec<Option<SystemTime>>)> = None;
    loop {
        match rx.recv_timeout(WATCH_EVERY) {
            Ok(t) => {
                target = Some(t);
                last = None;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        // Only the newest target matters.
        while let Ok(t) = rx.try_recv() {
            target = Some(t);
            last = None;
        }
        let Some(t) = &target else { continue };
        let tm = t.transcript.as_deref().and_then(mtime);
        let dm: Vec<Option<SystemTime>> = t.docs.iter().map(|d| mtime(d)).collect();
        let now = (tm, dm);
        if last.as_ref() == Some(&now) {
            continue;
        }
        let changed: Vec<bool> = match &last {
            Some((_, old)) => old.iter().zip(&now.1).map(|(a, b)| a != b).collect(),
            None => vec![true; t.docs.len()],
        };
        let docs = t
            .docs
            .iter()
            .zip(&now.1)
            .zip(changed)
            .filter(|(_, c)| *c)
            .map(|((p, m), _)| {
                let text = m.and_then(|_| std::fs::read_to_string(p).ok());
                (p.clone(), *m, text)
            })
            .collect();
        let msg = Watched {
            session_id: t.session_id.clone(),
            mtime: now.0,
            docs,
        };
        last = Some(now);
        if tx.send(Reply::Watched(msg)).is_err() {
            return;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A poller whose replies the test sends itself; returns the sender.
    pub(crate) fn fake() -> (Poller, Sender<Reply>) {
        let (requests, _) = channel();
        let (watch, _) = channel();
        let (tx, replies) = channel();
        (
            Poller {
                requests,
                watch,
                replies,
            },
            tx,
        )
    }

    fn recv(rx: &Receiver<Reply>) -> Watched {
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Reply::Watched(w)) => w,
            _ => panic!("no Watched reply"),
        }
    }

    #[test]
    fn watcher_sends_documents_and_again_when_one_changes() {
        let dir = tempfile::tempdir().unwrap();
        let plan = dir.path().join("plan.md");
        let review = dir.path().join("review.md");
        std::fs::write(&plan, "first").unwrap();
        let (tx, rx) = channel();
        let (reply_tx, reply_rx) = channel();
        std::thread::spawn(move || watcher(rx, reply_tx));
        tx.send(WatchTarget {
            session_id: Some("s1".into()),
            transcript: None,
            docs: vec![plan.clone(), review.clone()],
        })
        .unwrap();
        let w = recv(&reply_rx);
        assert_eq!(w.session_id.as_deref(), Some("s1"));
        assert_eq!(w.docs.len(), 2);
        assert_eq!(w.docs[0].2.as_deref(), Some("first"));
        assert_eq!(w.docs[1].1, None, "review.md does not exist");

        std::fs::write(&plan, "second").unwrap();
        let f = std::fs::File::options().write(true).open(&plan).unwrap();
        f.set_modified(SystemTime::now() + Duration::from_secs(5))
            .unwrap();
        let w = recv(&reply_rx);
        assert_eq!(w.docs.len(), 1, "only the changed document is sent");
        assert_eq!(w.docs[0].0, plan);
        assert_eq!(w.docs[0].2.as_deref(), Some("second"));
    }

    #[test]
    fn only_a_missing_state_file_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["kept", "broken", "empty"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        let kept = Session::new("kept".into(), "p".into(), "/tmp".into(), Backend::Pi);
        let json = serde_json::to_string(&kept).unwrap();
        std::fs::write(dir.path().join("kept/state.json"), json).unwrap();
        std::fs::write(dir.path().join("broken/state.json"), "{").unwrap();
        let names = ["kept", "broken", "empty", "never"].map(String::from);
        let want: HashSet<String> = ["empty", "never"].map(String::from).into();
        assert_eq!(missing(dir.path(), &names), want);
        assert!(missing(&dir.path().join("absent"), &names).is_empty());
    }

    #[test]
    fn a_replaced_binary_is_noticed_once_the_new_one_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("orchestra");
        std::fs::write(&exe, "old").unwrap();
        let build = RunningBuild::of(exe.clone()).unwrap();
        assert!(!build.replaced());
        std::fs::remove_file(&exe).unwrap();
        assert!(!build.replaced(), "missing while a build replaces it");
        std::fs::write(&exe, "new").unwrap();
        let f = std::fs::File::options().write(true).open(&exe).unwrap();
        f.set_modified(SystemTime::now() + Duration::from_secs(5))
            .unwrap();
        assert!(build.replaced());
    }
}
