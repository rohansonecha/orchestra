// link.rs — `orchestra remote-link <session id>`: the program in a remote
// session's pane. It shows the terminal the host holds in the box, keeps the
// transcript and the task's documents the same on both sides, saves the work,
// and puts the box to sleep while the agent waits.
//
// One loop owns everything. What takes time runs on a thread, one job at a
// time, and comes back as an event. Others ask it through link.sock: `wake`,
// `save`, `sleep`, `status`.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::host::{self, documents, write_whole};
use super::proto::{
    self, file_frames, mtime_ms, Assembler, Call, CallReply, Decoder, FileHead, Frame, From,
    HostHello, LinkHello, SessionRef, Start, Status,
};
use super::{calls, setup, RemoteBox, Saved, StartSpec};
use crate::app::{self, PaneState};
use crate::config::Config;
use crate::db::Db;
use crate::sailbox::{Sail, Tunnel};
use crate::session::{self, sq, Backend, Origin, Session};
use crate::{history, outbox, paths, spawn, switch};

const SILENT: Duration = Duration::from_secs(90);
const HELLO_WAIT: Duration = Duration::from_secs(30);
/// tmux answers what a replayed screen asked within this.
const REPLAY_WAIT: Duration = Duration::from_secs(5);
const LOOK_EVERY: Duration = Duration::from_secs(5);
const SAVE_EVERY: Duration = Duration::from_secs(600);
/// A save that fails holds up the sleep this long at most.
const SAVE_PATIENCE: Duration = Duration::from_secs(300);
const SAVE_RETRY: Duration = Duration::from_secs(30);
/// Typed text that the agent has not reacted to holds up the sleep this
/// long: a frozen agent reads it only while the box runs.
const UNREAD_PATIENCE: Duration = Duration::from_secs(300);
/// A message waits this long for a job that runs, to bring files with it.
const JOB_PATIENCE: Duration = Duration::from_secs(20);
/// A sleep waits this long for the files the box still has.
const FLUSH_WAIT: Duration = Duration::from_secs(10);
const FIRST_DELAY: Duration = Duration::from_secs(30);
const MOST_DELAY: Duration = Duration::from_secs(300);
/// Attempts to connect again before the pane shows an error.
const QUIET_TRIES: usize = 6;
/// All transcripts of a session together.
const MAX_LOG: u64 = 500 << 20;
const MAX_LOGS: usize = 2000;
const MAX_CALLS_A_MINUTE: usize = 60;

// ---------------------------------------------------------------------------
// Decisions
// ---------------------------------------------------------------------------

/// What the link sees of an agent that may be waiting.
#[derive(Debug, Clone, Copy)]
struct Seen {
    /// Its pane shows that it waits: for a message or an answer.
    waits: bool,
    background: bool,
    cpu: u32,
    /// Input or calls on their way, or a document not written yet.
    pending: bool,
    /// Something was typed, and the agent has not drawn anything since.
    unread: bool,
    /// Time since the last output or input.
    quiet: Duration,
}

fn may_sleep(s: &Seen, after: Duration) -> bool {
    let after = if s.unread {
        after.max(UNREAD_PATIENCE)
    } else {
        after
    };
    s.waits && !s.background && s.cpu <= 5 && !s.pending && s.quiet >= after
}

/// `bytes` without focus and mouse reports: what a person or `send-keys`
/// typed. Looking at a pane does not wake its box.
fn real_input(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let rest = &bytes[i..];
        let skip = match rest {
            [0x1b, b'[', b'I' | b'O', ..] => 3,
            [0x1b, b'[', b'M', _, _, _, ..] => 6,
            [0x1b, b'[', b'<', tail @ ..] => {
                let n = tail
                    .iter()
                    .take_while(|b| b.is_ascii_digit() || **b == b';')
                    .count();
                match tail.get(n) {
                    Some(b'M' | b'm') => n + 4,
                    _ => 0,
                }
            }
            _ => 0,
        };
        if skip == 0 {
            out.push(rest[0]);
        }
        i += skip.max(1);
    }
    out
}

/// After output was replayed the terminal answers the queries in it once
/// more. All input up to the answer to our own query is dropped; None while
/// that has not come.
fn after_answer(bytes: &[u8]) -> Option<&[u8]> {
    const ANSWER: &[u8] = b"\x1b[0n";
    let at = bytes.windows(ANSWER.len()).position(|w| w == ANSWER)?;
    Some(&bytes[at + ANSWER.len()..])
}

/// Which version of a document both sides keep.
#[derive(Debug, PartialEq, Eq)]
enum Keep {
    Same,
    /// Only this side changed, or both and this one is newer (`clash`).
    Ours {
        clash: bool,
    },
    Theirs {
        clash: bool,
    },
}

/// `base`: the hash both sides had last; the others are (hash, mtime).
fn keep(base: Option<u64>, ours: Option<(u64, u64)>, theirs: (u64, u64)) -> Keep {
    let Some(ours) = ours else {
        return Keep::Theirs { clash: false };
    };
    if ours.0 == theirs.0 {
        Keep::Same
    } else if base == Some(theirs.0) {
        Keep::Ours { clash: false }
    } else if base == Some(ours.0) {
        Keep::Theirs { clash: false }
    } else if ours.1 >= theirs.1 {
        Keep::Ours { clash: true }
    } else {
        Keep::Theirs { clash: true }
    }
}

/// The key a document travels under. Its id is its name, or for a brief of the
/// parent task the whole key.
fn doc_key(id: &str) -> String {
    if id.contains('/') {
        id.to_string()
    } else {
        format!("doc/{id}")
    }
}

/// Input on its way to the agent, by absolute offset.
#[derive(Default)]
struct Input {
    base: u64,
    bytes: Vec<u8>,
    sent: usize,
}

impl Input {
    /// The host has everything before `offset`. A new host counts from 0.
    fn acked(&mut self, offset: u64) {
        let end = self.base + self.bytes.len() as u64;
        let had = offset.clamp(self.base, end) - self.base;
        self.bytes.drain(..had as usize);
        self.sent = self.sent.saturating_sub(had as usize);
        self.base = offset;
    }

    /// Everything not acknowledged goes again.
    fn connected(&mut self, in_from: u64) {
        self.acked(in_from);
        self.sent = 0;
    }

    fn next(&mut self) -> Option<Frame> {
        let part = &self.bytes[self.sent..];
        let part = &part[..part.len().min(proto::CHUNK)];
        if part.is_empty() {
            return None;
        }
        let frame = Frame::Input(self.base + self.sent as u64, part.to_vec());
        self.sent += part.len();
        Some(frame)
    }
}

// ---------------------------------------------------------------------------
// Terminal and signals
// ---------------------------------------------------------------------------

static WAKE: AtomicI32 = AtomicI32::new(-1);

fn poke(byte: u8) {
    let fd = WAKE.load(Ordering::Relaxed);
    // Safety: writes one byte; a full pipe wakes the loop as well.
    unsafe { libc::write(fd, (&byte as *const u8).cast(), 1) };
}

extern "C" fn on_signal(sig: libc::c_int) {
    poke(sig as u8);
}

/// A pipe that signals and threads wake the loop with.
fn wake_pipe() -> std::io::Result<RawFd> {
    let mut fds = [0; 2];
    // Safety: plain calls on descriptors we make here.
    unsafe {
        if libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        WAKE.store(fds[1], Ordering::Relaxed);
        for sig in [libc::SIGWINCH, libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
            libc::signal(
                sig,
                on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t,
            );
        }
    }
    Ok(fds[0])
}

/// The terminal in raw mode; as it was when dropped.
struct Raw(Option<libc::termios>);

impl Raw {
    fn new() -> Self {
        // Safety: `t` is written by tcgetattr before it is read.
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut t) != 0 {
                return Self(None);
            }
            let old = t;
            libc::cfmakeraw(&mut t);
            libc::tcsetattr(0, libc::TCSANOW, &t);
            Self(Some(old))
        }
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        if let Some(t) = &self.0 {
            // Safety: the settings tcgetattr gave.
            unsafe { libc::tcsetattr(0, libc::TCSANOW, t) };
        }
    }
}

fn window() -> (u16, u16) {
    // Safety: TIOCGWINSZ writes one winsize.
    unsafe {
        let mut w: libc::winsize = std::mem::zeroed();
        if libc::ioctl(0, libc::TIOCGWINSZ as _, &mut w) == 0 && w.ws_col > 0 {
            return (w.ws_col, w.ws_row);
        }
    }
    (120, 40)
}

fn show(bytes: &[u8]) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(bytes).and_then(|()| out.flush());
}

// ---------------------------------------------------------------------------
// The link
// ---------------------------------------------------------------------------

/// What came of `reach`.
enum Reached {
    Up(Box<Tunnel>),
    Asleep,
    Lost(String),
    Failed(String),
}

enum Event {
    Say(String),
    Boxed(Result<Box<setup::Ready>, String>),
    Reached(Reached),
    Prepared(Result<(), String>),
    Saved(Instant, Result<Saved, String>),
    Slept(Result<(), String>),
    Pushed,
    Called(CallReply),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Job {
    Box,
    Reach,
    Prepare,
    Save,
    Sleep,
    Push,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ask {
    Wake,
    Save,
    Sleep,
}

/// Somebody waiting at link.sock.
struct Waiter {
    stream: UnixStream,
    ask: Ask,
    since: Instant,
    /// What changed here is in the box, for a `Wake`.
    pushed: bool,
    /// The ping whose answer ends a `Wake`.
    ping: Option<u64>,
}

struct Connection {
    tunnel: Tunnel,
    decoder: Decoder,
    since: Instant,
    /// The host has said hello.
    greeted: bool,
    /// Everything it had at the start has arrived, the documents too.
    known: bool,
    /// The log says that a file was refused: once is enough.
    refused: bool,
}

/// A document the box has changed, written here after the next save.
struct Doc {
    bytes: Vec<u8>,
    mtime: u64,
    came: Instant,
}

struct Link {
    db: Db,
    sess: Session,
    spec: StartSpec,
    dir: PathBuf,
    /// The pane as tmux names it, whatever its session is called.
    pane: String,
    tx: Sender<Event>,
    rx: Receiver<Event>,

    row: Option<RemoteBox>,
    conn: Option<Connection>,
    job: Option<Job>,
    asleep: bool,
    /// Somebody needs the box awake.
    wanted: bool,
    row_seen: Instant,

    error: Option<String>,
    retry_at: Option<Instant>,
    delay: Duration,
    drops: usize,

    /// The box has the files for this start, and this program.
    prepared: bool,
    updated: bool,
    /// The agent runs in the box, as far as we know.
    agent: bool,
    /// Its output is on the screen.
    shown: bool,
    ready: bool,
    out: u64,
    /// Output before this offset was shown before.
    replay_to: Option<u64>,
    filter: Option<Instant>,
    input: Input,
    size: (u16, u16),
    status: Option<Status>,
    active: Instant,
    /// Something was typed, and the agent has not drawn anything since.
    unread: bool,
    looked: Instant,
    worked: bool,

    ping: u64,
    /// The last ping that was answered.
    ponged: u64,
    /// The ping before a sleep, and when it was sent: its answer says that
    /// every transcript and document is here.
    flush: Option<(u64, Instant)>,
    /// A document of this connection could not be written here.
    doc_failed: bool,
    waiters: Vec<Waiter>,
    pushed: Vec<(PathBuf, u64)>,

    save_wanted: Option<Instant>,
    saved: Instant,
    /// When the transcript last grew.
    wrote: Instant,
    save_failing: Option<Instant>,
    /// When the last save that ended was started, failed or not.
    tried: Instant,
    save_after: Instant,
    /// Sleep once the running save has ended: since when.
    sleep_next: Option<Instant>,

    calls: VecDeque<(Call, Instant)>,
    calling: bool,
    called: VecDeque<Instant>,

    parts: Assembler,
    docs: HashMap<String, Doc>,
    doc_base: BTreeMap<String, u64>,
    doc_sent: HashMap<String, u64>,
    doc_seen: HashMap<String, (u64, u64)>,
    /// The transcripts that came from the box.
    logs: BTreeMap<String, u64>,
    room: LogRoom,
}

/// How much of the transcripts is here, and which ones found no room.
#[derive(Default)]
struct LogRoom {
    logged: u64,
    full: HashSet<String>,
}

/// What to do with a part of a transcript.
#[derive(Debug, PartialEq, Eq)]
enum LogPart {
    /// Write it, without its first bytes: they are here.
    Write(usize),
    /// Something before it is missing.
    Gap,
    /// No room for it, nor for what follows in this transcript.
    Full,
}

impl LogRoom {
    /// `had`: the size of the transcript here.
    fn take(&mut self, h: &FileHead, bytes: usize, had: u64) -> LogPart {
        // One that starts anew may fit again.
        if !h.reset && self.full.contains(&h.key) {
            return LogPart::Full;
        }
        let len = if h.reset { 0 } else { had };
        let new = h.offset.saturating_add(bytes as u64).saturating_sub(len);
        let logged = self.logged.saturating_sub(had - len) + new;
        // Before the gap: the box goes on after a part refused here.
        if logged > MAX_LOG {
            self.full.insert(h.key.clone());
            return LogPart::Full;
        }
        if h.offset > len {
            return LogPart::Gap;
        }
        self.full.remove(&h.key);
        self.logged = logged;
        LogPart::Write((len - h.offset) as usize)
    }
}

pub fn run_cli(args: &[String]) -> anyhow::Result<()> {
    let id = args
        .first()
        .ok_or_else(|| anyhow::anyhow!("usage: orchestra remote-link <session id>"))?;
    let sess = spawn::find_session(id)
        .filter(|s| s.remote)
        .ok_or_else(|| anyhow::anyhow!("no remote session {id}"))?;
    let dir = super::dir(&sess.id);
    std::fs::create_dir_all(&dir)?;
    // An older link of this session, or upkeep.rs, may still save the work.
    let lock = open_lock(&sess.id).map_err(anyhow::Error::msg)?;
    let started = Instant::now();
    while lock.0.try_lock().is_err() {
        if started.elapsed() > Duration::from_secs(600) {
            anyhow::bail!("another program holds this session's Sailbox");
        }
        if started.elapsed().as_millis() < 100 {
            println!("Waiting for the last run of this session to end …");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let spec = std::fs::read_to_string(dir.join("start.json"))?;
    let spec: StartSpec = serde_json::from_str(&spec)?;
    let wake = wake_pipe()?;
    let sock = dir.join("link.sock");
    let _ = std::fs::remove_file(&sock);
    let listener = super::link_socket(&sess.id, |p| UnixListener::bind(p))?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    let db = Db::open_default().map_err(anyhow::Error::msg)?;
    let raw = Raw::new();
    let mut link = Link::new(db, sess, spec, dir);
    link.run(wake, &listener);
    let _ = std::fs::remove_file(&sock);
    drop(raw);
    // A thread may still wait for Sail; nothing here depends on it.
    std::process::exit(0);
}

/// Held by the link of a session as long as it runs.
pub fn open_lock(session_id: &str) -> Result<crate::lead::LockFile, String> {
    crate::lead::open_lock(&super::dir(session_id), "link")
}

fn read_json<T: serde::de::DeserializeOwned + Default>(path: &Path) -> T {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn write_json<T: serde::Serialize>(path: &Path, v: &T) {
    let _ = write_whole(path, &serde_json::to_vec(v).unwrap_or_default());
}

fn hash(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
    })
}

impl Link {
    fn new(db: Db, sess: Session, spec: StartSpec, dir: PathBuf) -> Self {
        let (tx, rx) = channel();
        let now = Instant::now();
        let pane = std::env::var("TMUX_PANE").unwrap_or_else(|_| sess.name.clone());
        Self {
            db,
            doc_base: read_json(&dir.join("docs.json")),
            logs: read_json(&dir.join("logs.json")),
            room: LogRoom::default(),
            sess,
            spec,
            dir,
            pane,
            tx,
            rx,
            row: None,
            conn: None,
            job: None,
            asleep: false,
            // The pane was started to go on.
            wanted: true,
            row_seen: now,
            error: None,
            retry_at: None,
            delay: FIRST_DELAY,
            drops: 0,
            prepared: false,
            updated: false,
            agent: false,
            shown: false,
            ready: false,
            out: 0,
            replay_to: None,
            filter: None,
            input: Input::default(),
            size: window(),
            status: None,
            active: now,
            unread: false,
            looked: now,
            worked: false,
            ping: 0,
            ponged: 0,
            flush: None,
            doc_failed: false,
            waiters: Vec::new(),
            pushed: Vec::new(),
            save_wanted: None,
            saved: now,
            wrote: now,
            save_failing: None,
            tried: now,
            save_after: now,
            sleep_next: None,
            calls: VecDeque::new(),
            calling: false,
            called: VecDeque::new(),
            parts: Assembler::default(),
            docs: HashMap::new(),
            doc_sent: HashMap::new(),
            doc_seen: HashMap::new(),
        }
    }

    fn run(&mut self, wake: RawFd, listener: &UnixListener) {
        let mut asking: Vec<(UnixStream, Vec<u8>)> = Vec::new();
        let mut scanned = Instant::now();
        let mut typing = true;
        loop {
            let mut fds = vec![
                pollfd(wake, false),
                pollfd(listener.as_raw_fd(), false),
                // A closed terminal is always readable.
                pollfd(if typing { 0 } else { -1 }, false),
            ];
            if let Some(c) = &self.conn {
                fds.push(pollfd(c.tunnel.fd(), c.tunnel.wants_write()));
            }
            fds.extend(asking.iter().map(|(s, _)| pollfd(s.as_raw_fd(), false)));
            // Safety: `fds` is a live slice of its own length.
            unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, 250) };
            let mut signals = [0u8; 256];
            // Safety: reads into a live buffer of that size.
            let n = unsafe { libc::read(wake, signals.as_mut_ptr().cast(), signals.len()) };
            for s in &signals[..n.max(0) as usize] {
                match i32::from(*s) {
                    0 => {}
                    libc::SIGWINCH => self.resized(),
                    _ => return self.finish(),
                }
            }
            while let Ok(e) = self.rx.try_recv() {
                self.event(e);
            }
            self.receive();
            if fds[2].revents != 0 {
                let mut buf = [0; 65536];
                match std::io::stdin().lock().read(&mut buf) {
                    Ok(0) | Err(_) => typing = false,
                    Ok(n) => self.typed(&buf[..n]),
                }
            }
            while let Ok((s, _)) = listener.accept() {
                let _ = s.set_nonblocking(true);
                asking.push((s, Vec::new()));
            }
            asking = asking
                .into_iter()
                .filter_map(|(s, b)| self.asked(s, b))
                .collect();
            if scanned.elapsed() >= Duration::from_millis(500) {
                scanned = Instant::now();
                self.scan();
            }
            self.wake_waiters();
            self.think();
            self.flush_input();
        }
    }

    /// The pane closes: let a save or sleep that runs end first, and carry out
    /// a sleep that was asked for.
    fn finish(&mut self) {
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(120) {
            if self.job.is_none() && !self.asleep && self.sleep_next.is_some() {
                self.start_sleep();
            }
            if !matches!(self.job, Some(Job::Save | Job::Sleep | Job::Push)) {
                return;
            }
            if let Ok(e) = self.rx.recv_timeout(Duration::from_millis(100)) {
                self.event(e);
            }
        }
    }

    fn start_job(&mut self, job: Job, work: impl FnOnce(&Sender<Event>) -> Event + Send + 'static) {
        self.job = Some(job);
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let e = work(&tx);
            let _ = tx.send(e);
            poke(0);
        });
    }

    /// Whether the box sleeps, or is about to.
    fn dozing(&self) -> bool {
        self.asleep || self.job == Some(Job::Sleep)
    }

    fn set_state(&self, state: &str, error: &str) {
        if let Some(r) = &self.row {
            let _ = self.db.remote_set_state(&r.external_id, state, error);
        }
    }

    /// The session as it is on disk: it may have been renamed.
    fn refresh(&mut self) {
        if let Some(s) = spawn::find_session(&self.sess.id) {
            self.sess = s;
        }
    }

    fn say(&mut self, line: &str) {
        super::log(&format!("{}: {line}", self.sess.name));
        show(format!("{line}\r\n").as_bytes());
    }

    fn fail(&mut self, e: String) {
        self.set_state(super::STARTING, &e);
        self.say(&format!(
            "[orchestra] {e}. Trying again in {} s; press Enter to try now.",
            self.delay.as_secs()
        ));
        self.answer(None, |_| true, Err(&e));
        self.error = Some(e);
        self.retry_at = Some(Instant::now() + self.delay);
        self.delay = (self.delay * 2).min(MOST_DELAY);
    }

    fn drop_connection(&mut self) {
        self.conn = None;
        self.parts = Assembler::default();
        self.pushed.clear();
        self.flush = None;
        for w in &mut self.waiters {
            w.ping = None;
        }
    }

    // --- what to do next ---

    fn think(&mut self) {
        if self.job.is_some() {
            return;
        }
        if let Some(at) = self.retry_at {
            if Instant::now() < at {
                return;
            }
            self.retry_at = None;
        }
        let Some(row) = self.row.clone() else {
            let sess = self.sess.clone_for_read();
            let fetch = self.spec.fetch;
            return self.start_job(Job::Box, move |tx| {
                let db = match Db::open_default() {
                    Ok(db) => db,
                    Err(e) => return Event::Boxed(Err(e)),
                };
                if fetch {
                    // The box as it is; its worktree may be gone.
                    let row = db
                        .remote_of(&sess.id)
                        .and_then(|r| r.ok_or("no box".into()));
                    let ready = |row| setup::Ready {
                        row,
                        new: false,
                        replaced: None,
                    };
                    return Event::Boxed(row.map(|row| Box::new(ready(row))));
                }
                let tx = tx.clone();
                let say = move |line: &str| {
                    let _ = tx.send(Event::Say(line.to_string()));
                    poke(0);
                };
                Event::Boxed(setup::ensure_box(&db, &sess, &say).map(Box::new))
            });
        };
        if self.conn.is_none() && (self.wanted || !self.asleep) {
            let sess = self.sess.clone_for_read();
            let woken = self.wanted;
            if self.asleep {
                self.set_state(super::WAKING, "");
            }
            return self.start_job(Job::Reach, move |_| {
                Event::Reached(reach(&sess, &row.box_id, woken))
            });
        }
        let Some(c) = &self.conn else { return };
        if !c.greeted {
            if c.since.elapsed() > HELLO_WAIT {
                self.lost_connection("the Sailbox does not answer");
            }
            return;
        }
        if self.asleep || !self.agent {
            return;
        }
        if c.tunnel.last_heard.elapsed() > SILENT {
            return self.lost_connection("nothing came for 90 s");
        }
        if self.save_wanted.is_some() && Instant::now() >= self.save_after {
            return self.start_save();
        }
        if self.sleep_next.is_none() {
            self.flush = None;
        } else if self.save_wanted.is_none() && self.flushed() {
            self.start_sleep();
        }
    }

    /// Whether the files the box had after the last save are here, or were
    /// waited for long enough. A document among them wants another save first.
    fn flushed(&mut self) -> bool {
        if let Some((_, since)) = self.flush {
            return self.files_came() || since.elapsed() > FLUSH_WAIT;
        }
        self.send_ping();
        if self.conn.is_some() {
            self.flush = Some((self.ping, Instant::now()));
        }
        false
    }

    fn files_came(&self) -> bool {
        self.flush.is_some_and(|(n, _)| self.ponged >= n)
    }

    fn start_save(&mut self) {
        self.save_wanted = None;
        self.flush = None;
        let sess = self.sess.clone_for_read();
        let started = Instant::now();
        self.start_job(Job::Save, move |_| {
            Event::Saved(
                started,
                Db::open_default().and_then(|db| super::save(&db, &sess)),
            )
        });
    }

    fn start_sleep(&mut self) {
        let Some(row) = self.row.clone() else { return };
        // Something came in while the work was saved.
        let asked = |ask| self.waiters.iter().any(|w| w.ask == ask);
        let (forced, wake) = (asked(Ask::Sleep), asked(Ask::Wake));
        let since = self.sleep_next.take().unwrap_or_else(Instant::now);
        if !forced && (self.active > since || self.wanted || wake || self.pending()) {
            return;
        }
        let saved = self.save_failing.is_none();
        let files_here = self.files_came()
            && self.docs.is_empty()
            && !self.doc_failed
            && self.conn.as_ref().is_some_and(|c| !c.refused);
        // A tunnel that ends while the box sleeps would wake it.
        self.drop_connection();
        self.start_job(Job::Sleep, move |_| {
            let slept = Sail::open().and_then(|s| s.sleep(&row.box_id));
            if slept.is_ok() {
                // Without it the watcher sees the box asleep, with unsaved work.
                if let Ok(db) = Db::open_default() {
                    let _ = if saved {
                        db.remote_slept(&row.external_id)
                    } else {
                        db.remote_set_state(&row.external_id, super::SLEEPING, "")
                    };
                    if files_here {
                        let _ = db.remote_files_here(&row.external_id, session::unix_now());
                    }
                }
            }
            Event::Slept(slept.map_err(setup::said))
        });
    }

    fn pending(&self) -> bool {
        !self.input.bytes.is_empty()
            || self.calling
            || !self.calls.is_empty()
            || !self.docs.is_empty()
            || self.filter.is_some()
    }

    /// Every 5 s: whether the agent works, waits, or may sleep.
    fn look(&mut self) {
        self.looked = Instant::now();
        self.refresh();
        if self.asleep {
            // Somebody else may have woken it.
            if self.row_seen.elapsed() > Duration::from_secs(30) {
                self.row_seen = Instant::now();
                let row = self.db.remote_of(&self.sess.id);
                if row.is_ok_and(|r| r.is_some_and(|r| r.state == super::RUNNING)) {
                    self.wanted = true;
                }
            }
            return;
        }
        if !self.shown || self.job.is_some() {
            return;
        }
        let Some(text) = app::pane_capture(&self.pane, 12) else {
            return;
        };
        let state = app::classify_pane(&text);
        let working = state == PaneState::Working;
        // A turn can be shorter than the time between two looks.
        let stopped = !working && (self.worked || self.wrote > self.saved);
        self.worked = working;
        let due = self.saved.elapsed() > SAVE_EVERY && self.active > self.saved;
        if stopped || due {
            self.save_wanted.get_or_insert_with(Instant::now);
        }
        let seen = Seen {
            waits: !working,
            background: app::background_work(&text).is_some(),
            cpu: self.status.as_ref().map_or(100, |s| s.cpu_percent),
            pending: self.pending() || self.wanted || !self.waiters.is_empty(),
            unread: self.unread,
            quiet: self.active.elapsed(),
        };
        if may_sleep(&seen, Config::load().remote.sleep_after()) && self.sleep_next.is_none() {
            let patient = self
                .save_failing
                .is_none_or(|since| since.elapsed() < SAVE_PATIENCE);
            self.sleep_next = Some(Instant::now());
            if patient {
                self.save_wanted.get_or_insert_with(Instant::now);
            }
        }
    }

    /// Twice a second.
    fn scan(&mut self) {
        if self.looked.elapsed() >= LOOK_EVERY {
            self.look();
        }
        if self.shown && !self.ready {
            self.mark_ready();
        }
        if self
            .filter
            .is_some_and(|since| since.elapsed() > REPLAY_WAIT)
        {
            self.filter = None;
        }
        if !self.dozing() && self.conn.as_ref().is_some_and(|c| c.known) {
            self.send_docs();
        }
        self.next_call();
    }

    /// The marker says that the agent's screen is there (session.rs).
    fn mark_ready(&mut self) {
        let text = app::pane_capture(&self.pane, 0).unwrap_or_default();
        let ready = if self.sess.backend == Backend::Pi {
            text.contains("%/") || text.contains("?/")
        } else {
            text.lines().filter(|l| !l.trim().is_empty()).count() >= 3
        };
        if ready {
            self.refresh();
            let _ = std::fs::write(session::ready_marker(&self.sess.name), "");
            self.ready = true;
        }
    }

    // --- events ---

    fn event(&mut self, e: Event) {
        if !matches!(e, Event::Say(_) | Event::Called(_)) {
            self.job = None;
        }
        match e {
            Event::Say(line) => self.say(&super::plain(&line)),
            Event::Boxed(Ok(r)) => self.boxed(*r),
            Event::Boxed(Err(e)) => self.fail(e),
            Event::Reached(r) => self.reached(r),
            Event::Prepared(Ok(())) => self.prepared = true,
            Event::Prepared(Err(e)) => self.fail(e),
            Event::Saved(started, r) => self.was_saved(started, r),
            Event::Slept(Ok(())) => {
                self.asleep = true;
                self.row_seen = Instant::now();
                self.answer(Some(Ask::Sleep), |_| true, Ok(()));
            }
            Event::Slept(Err(e)) => {
                super::log(&format!("{}: no sleep: {e}", self.sess.name));
                self.active = Instant::now();
                self.answer(Some(Ask::Sleep), |_| true, Err(&e));
            }
            Event::Pushed => {}
            Event::Called(r) => {
                self.calling = false;
                self.active = Instant::now();
                self.send(&Frame::CallReply(r));
            }
        }
    }

    fn boxed(&mut self, r: setup::Ready) {
        // Once for each box, also when this link ended before it could say so.
        let marker = self.dir.join("replaced");
        let told = std::fs::read_to_string(&marker).unwrap_or_default();
        if let Some(saved) = r.replaced.filter(|_| told != r.row.external_id) {
            let at = super::clock(saved);
            let text = format!(
                "[orchestra] Your Sailbox was lost and replaced. Files are as they were at {at}; check them, then go on."
            );
            outbox::hold(&self.db, &self.sess, &text);
            let _ = write_whole(&marker, r.row.external_id.as_bytes());
        }
        self.prepared = r.new;
        self.updated = r.new;
        self.asleep = r.row.state == super::SLEEPING;
        self.row = Some(r.row);
    }

    fn reached(&mut self, r: Reached) {
        match r {
            Reached::Up(tunnel) => {
                self.asleep = false;
                self.wanted = false;
                self.set_state(super::RUNNING, "");
                self.active = Instant::now();
                self.doc_seen.clear();
                self.doc_failed = false;
                self.drop_connection();
                self.conn = Some(Connection {
                    tunnel: *tunnel,
                    decoder: Decoder::new(From::Host),
                    since: Instant::now(),
                    greeted: false,
                    known: false,
                    refused: false,
                });
                self.size = window();
                self.hello();
            }
            Reached::Asleep => {
                self.drop_connection();
                self.asleep = true;
                self.set_state(super::SLEEPING, "");
            }
            Reached::Lost(why) => {
                self.drop_connection();
                if let Some(row) = self.row.take() {
                    super::lost(&self.db, &row, &why);
                }
                if self.spec.fetch {
                    std::process::exit(1);
                }
                self.asleep = false;
                self.wanted = true;
                self.agent_gone();
                self.save_wanted = None;
                self.sleep_next = None;
                self.say("\r\n[orchestra] The Sailbox is gone; making a new one …");
            }
            Reached::Failed(e) => {
                self.drop_connection();
                self.drops += 1;
                if self.drops > QUIET_TRIES || !self.shown || self.asleep {
                    return self.fail(e);
                }
                self.retry_soon();
            }
        }
    }

    /// The agent on the screen no longer runs. Its input box must go too: a
    /// message would be typed into it.
    fn agent_gone(&mut self) {
        self.agent = false;
        self.ready = false;
        self.unread = false;
        if self.shown {
            self.shown = false;
            let _ = std::fs::remove_file(session::ready_marker(&self.sess.name));
            show(b"\x1b[2J\x1b[H");
        }
    }

    fn retry_soon(&mut self) {
        let secs = [1, 2, 5, 10][self.drops.clamp(1, 4) - 1];
        self.retry_at = Some(Instant::now() + Duration::from_secs(secs));
    }

    fn lost_connection(&mut self, why: &str) {
        super::log(&format!("{}: connection ended: {why}", self.sess.name));
        self.drop_connection();
        if !self.asleep {
            self.drops += 1;
            self.retry_soon();
        }
    }

    fn was_saved(&mut self, started: Instant, r: Result<Saved, String>) {
        self.tried = started;
        let result = match &r {
            Ok(_) => {
                self.saved = started;
                self.save_failing = None;
                Ok(())
            }
            Err(e) => {
                super::log(&format!("{}: work not saved: {e}", self.sess.name));
                self.save_failing.get_or_insert(started);
                self.save_after = Instant::now() + SAVE_RETRY;
                self.save_wanted.get_or_insert_with(Instant::now);
                Err(e.as_str())
            }
        };
        self.answer(Some(Ask::Save), |w| w.since <= started, result);
        // First the work, then the word that it is done.
        let ready: Vec<String> = self
            .docs
            .iter()
            .filter(|(_, d)| d.came <= started)
            .map(|(k, _)| k.clone())
            .collect();
        for name in ready {
            if let Some(d) = self.docs.remove(&name) {
                self.settle_doc(&name, d);
            }
        }
        if !self.docs.is_empty() {
            self.save_wanted.get_or_insert_with(Instant::now);
        }
        // `start_sleep` checks that nothing came in between; without the work
        // it waits, unless it has waited long enough.
        let forced = self.waiters.iter().any(|w| w.ask == Ask::Sleep);
        let waited = self
            .save_failing
            .is_some_and(|s| s.elapsed() > SAVE_PATIENCE);
        if r.is_err() {
            if forced || waited {
                self.save_wanted = None;
            } else {
                self.sleep_next = None;
            }
        }
        self.next_call();
    }

    // --- the host ---

    fn send(&mut self, f: &Frame) {
        let failed = match self.conn.as_mut() {
            Some(c) => c.tunnel.send(&f.encode()).err(),
            None => return,
        };
        if let Some(e) = failed {
            self.lost_connection(&e.text);
        }
    }

    fn hello(&mut self) {
        let mut files: BTreeMap<String, u64> = BTreeMap::new();
        for key in self.logs.keys() {
            if let Some(m) = self
                .log_path(key)
                .and_then(|p| std::fs::symlink_metadata(p).ok())
            {
                files.insert(key.clone(), m.len());
            }
        }
        self.room.logged = files.values().sum();
        let hello = LinkHello {
            version: proto::version(),
            run: self.spec.run.clone(),
            out_from: self.out,
            cols: self.size.0,
            rows: self.size.1,
            files,
        };
        self.send(&Frame::LinkHello(hello));
    }

    fn receive(&mut self) {
        let Some(c) = self.conn.as_mut() else { return };
        if c.tunnel.wants_write() {
            let _ = c.tunnel.flush();
        }
        let open = c.tunnel.recv(&mut c.decoder.buf);
        while let Some(c) = self.conn.as_mut() {
            match c.decoder.next() {
                Ok(Some(f)) => self.take(f),
                Ok(None) => break,
                Err(e) => return self.lost_connection(&e),
            }
        }
        let ended = match open {
            Ok(true) => return,
            Ok(false) => self.conn.as_ref().map(|c| c.tunnel.ended.clone()),
            Err(e) => Some(e.text),
        };
        if let Some(why) = ended {
            self.lost_connection(&why);
        }
    }

    fn take(&mut self, f: Frame) {
        match f {
            Frame::HostHello(h) => self.greeted(h),
            Frame::Output(at, bytes) => self.output(at, &bytes),
            Frame::InputAck(at) => self.input.acked(at),
            Frame::File(h, bytes) => self.file(&h, &bytes),
            Frame::Call(c) => {
                let known = self.calls.iter().any(|(k, _)| k.id == c.id);
                if !known {
                    self.active = Instant::now();
                    self.calls.push_back((c, Instant::now()));
                    self.save_wanted.get_or_insert_with(Instant::now);
                    self.save_after = Instant::now();
                }
            }
            Frame::Pong(n) => self.pong(n),
            Frame::Status(s) => {
                if let Some(id) = &s.claude_id {
                    self.follow_claude(&id.clone());
                }
                self.status = Some(s);
                if let Some(c) = &mut self.conn {
                    c.known = true;
                }
            }
            Frame::Exit(e) => {
                self.agent = false;
                self.fail(super::plain(&e.text));
            }
            _ => {}
        }
    }

    fn greeted(&mut self, h: HostHello) {
        let Some(row) = self.row.clone() else { return };
        self.drops = 0;
        self.error = None;
        let box_id = row.box_id.clone();
        if h.run.is_none() && h.version != proto::version() && !self.updated {
            self.updated = true;
            self.drop_connection();
            return self.start_job(Job::Prepare, move |_| {
                Event::Prepared(Sail::open().map_err(setup::said).and_then(|s| {
                    setup::stop_host(&s, &box_id)?;
                    setup::put_binary(&s, &box_id)?;
                    setup::start_host(&s, &box_id)
                }))
            });
        }
        let same = h
            .run
            .as_deref()
            .is_some_and(|r| super::same_run(r, h.claude_id.as_deref(), &self.spec.run));
        let started = std::fs::read_to_string(self.dir.join("started")).unwrap_or_default();
        let this_start = format!("{} {}", row.external_id, self.spec.run);
        if !same && !self.prepared && started != this_start {
            // Another model or agent: it needs the files of this start.
            self.out = u64::MAX;
            self.drop_connection();
            let sess = self.sess.clone_for_read();
            return self.start_job(Job::Prepare, move |_| {
                Event::Prepared(
                    Sail::open()
                        .map_err(setup::said)
                        .and_then(|s| Ok((s, Db::open_default()?)))
                        .and_then(|(s, db)| setup::prepare_restart(&s, &db, &sess, &row)),
                )
            });
        }
        if let Some(c) = &mut self.conn {
            c.greeted = true;
        }
        self.delay = FIRST_DELAY;
        self.input.connected(h.in_from);
        if same {
            if !self.shown && h.out_to > h.out_from {
                self.replay_to = Some(h.out_to);
            }
            self.out = h.out_from;
        } else {
            self.input.bytes.clear();
            self.input.sent = 0;
            self.replay_to = None;
            self.out = h.out_to;
            self.agent_gone();
            let start = self.start_frame();
            self.send(&Frame::Start(start));
            let _ = write_whole(&self.dir.join("started"), this_start.as_bytes());
        }
        self.agent = true;
    }

    fn start_frame(&mut self) -> Start {
        self.refresh();
        let begun = switch::native_transcript(&self.sess).is_some();
        let script = if begun && self.sess.origin == Origin::New {
            &self.spec.again
        } else {
            &self.spec.script
        };
        Start {
            run: self.spec.run.clone(),
            script: script.clone(),
            cwd: self.spec.cwd.clone(),
            env: self.spec.env.clone(),
            cols: self.size.0,
            rows: self.size.1,
            session: SessionRef {
                id: self.sess.id.clone(),
                name: self.sess.name.clone(),
                backend: self.sess.backend.as_str().into(),
                task: self.task(),
            },
        }
    }

    fn task(&self) -> Option<String> {
        self.db.task_for_session(&self.sess.id).map(|(t, _)| t.id)
    }

    fn output(&mut self, at: u64, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if !self.shown {
            self.shown = true;
            show(b"\x1b[2J\x1b[H");
        }
        show(bytes);
        self.active = Instant::now();
        // Output that is shown again says nothing about what was typed since.
        if self.replay_to.is_none() {
            self.unread = false;
        }
        self.out = at + bytes.len() as u64;
        if self.replay_to.is_some_and(|to| self.out >= to) {
            self.replay_to = None;
            self.filter = Some(Instant::now());
            show(b"\x1b[5n");
        }
    }

    fn resized(&mut self) {
        self.size = window();
        if !self.dozing() && self.conn.as_ref().is_some_and(|c| c.greeted) {
            self.send(&Frame::Resize(self.size.0, self.size.1));
        }
    }

    // --- input ---

    fn typed(&mut self, bytes: &[u8]) {
        let mut bytes = bytes;
        if self.filter.is_some() {
            match after_answer(bytes) {
                Some(rest) => {
                    self.filter = None;
                    bytes = rest;
                }
                None => return,
            }
        }
        if self.retry_at.is_some() && bytes.contains(&b'\r') {
            self.retry_at = Some(Instant::now());
            self.delay = FIRST_DELAY;
            if self.error.is_some() {
                return;
            }
        }
        if !self.shown || self.replay_to.is_some() {
            return; // no agent there to type to
        }
        let real = if self.dozing() {
            real_input(bytes)
        } else {
            bytes.to_vec()
        };
        if real.is_empty() {
            return;
        }
        if self.dozing() {
            self.wanted = true;
        }
        self.active = Instant::now();
        // Focus and mouse reports need no answer.
        self.unread |= !real_input(&real).is_empty();
        self.input.bytes.extend(real);
    }

    fn flush_input(&mut self) {
        let open = self.conn.as_ref().is_some_and(|c| c.greeted);
        if self.dozing() || self.wanted || !open || !self.agent {
            return;
        }
        if !self.input.bytes[self.input.sent..].is_empty() {
            self.send_images();
        }
        while let Some(f) = self.input.next() {
            self.send(&f);
        }
    }

    // --- who asks ---

    /// Read a request; the stream again while it is not whole.
    fn asked(&mut self, mut s: UnixStream, mut buf: Vec<u8>) -> Option<(UnixStream, Vec<u8>)> {
        let mut chunk = [0; 1024];
        match s.read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => buf.extend(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Some((s, buf)),
            Err(_) => return None,
        }
        if buf.last() != Some(&b'\n') {
            return (buf.len() < 4096).then_some((s, buf));
        }
        let v: Value = serde_json::from_slice(&buf).unwrap_or_default();
        let ask = match v["cmd"].as_str() {
            Some("wake") => Ask::Wake,
            Some("save") => Ask::Save,
            Some("sleep") => Ask::Sleep,
            _ => {
                let known = self.conn.as_ref().is_some_and(|c| c.greeted && c.known);
                let state = json!({
                    "ok": true,
                    "connected": self.agent && self.shown && (known || self.asleep),
                    "asleep": self.asleep,
                    "error": self.error,
                    "job": self.job.map(|j| format!("{j:?}")),
                    "agent": self.agent,
                    "shown": self.shown,
                    "wanted": self.wanted,
                    "pending": self.pending(),
                    "unread": self.unread,
                    "working": self.worked,
                    "cpu_percent": self.status.as_ref().map(|s| s.cpu_percent),
                    "quiet_secs": self.active.elapsed().as_secs(),
                });
                let _ = writeln!(s, "{state}");
                return None;
            }
        };
        let w = Waiter {
            stream: s,
            ask,
            since: Instant::now(),
            pushed: false,
            ping: None,
        };
        let starting = self.row.is_none() || !self.shown;
        match (ask, &self.error) {
            (_, Some(e)) if self.retry_at.is_some() => {
                let e = e.clone();
                self.retry_at = Some(Instant::now());
                reply(w, Err(&e));
            }
            // The sender waits for the agent's screen anyway.
            (Ask::Wake, _) if starting => reply(w, Ok(())),
            (_, _) if starting => reply(w, Err("it is still starting")),
            (Ask::Wake, _) => {
                if self.dozing() {
                    self.wanted = true;
                }
                self.waiters.push(w);
            }
            (_, _) if self.asleep => reply(w, Ok(())),
            (Ask::Save | Ask::Sleep, _) => {
                self.save_wanted = Some(Instant::now());
                self.save_after = Instant::now();
                if ask == Ask::Sleep {
                    self.sleep_next = Some(Instant::now());
                }
                self.waiters.push(w);
            }
        }
        None
    }

    fn answer(&mut self, ask: Option<Ask>, which: impl Fn(&Waiter) -> bool, r: Result<(), &str>) {
        for w in std::mem::take(&mut self.waiters) {
            if ask.is_none_or(|a| a == w.ask) && which(&w) {
                reply(w, r);
            } else {
                self.waiters.push(w);
            }
        }
    }

    /// Bring the files changed here to an agent that waits, before the message
    /// it is about to get; true until that is done. One that works gets them
    /// with its next message after the turn.
    fn pushes(&mut self) -> bool {
        let new = |w: &&mut Waiter| w.ask == Ask::Wake && !w.pushed;
        let Some(first) = self.waiters.iter_mut().filter(new).map(|w| w.since).min() else {
            return self.job == Some(Job::Push);
        };
        if self.job.is_some() {
            // It may be a save that takes long; the message goes all the same.
            return self.job == Some(Job::Push) || first.elapsed() < JOB_PATIENCE;
        }
        self.waiters.iter_mut().for_each(|w| w.pushed = true);
        let works = app::pane_capture(&self.pane, 12)
            .is_none_or(|t| app::classify_pane(&t) == PaneState::Working);
        if works {
            return false;
        }
        let sess = self.sess.clone_for_read();
        self.start_job(Job::Push, move |_| {
            let pushed = Db::open_default().and_then(|db| {
                let sail = Sail::open().map_err(setup::said)?;
                super::push_work(&db, &sail, &sess)
            });
            if let Err(e) = pushed {
                super::log(&format!("{}: work not sent: {e}", sess.name));
            }
            Event::Pushed
        });
        true
    }

    /// Once the box runs: send what changed here, then a ping. Its answer
    /// says that the agent has all of it and that its screen is up to date.
    fn wake_waiters(&mut self) {
        self.waiters
            .retain(|w| w.since.elapsed() < Duration::from_secs(100));
        let up = !self.dozing()
            && !self.wanted
            && self.agent
            && self.shown
            && self.filter.is_none()
            && self.replay_to.is_none()
            && self.conn.as_ref().is_some_and(|c| c.greeted && c.known);
        let new = |w: &Waiter| w.ask == Ask::Wake && w.ping.is_none();
        if !up || !self.waiters.iter().any(new) || self.pushes() {
            return;
        }
        self.send_docs();
        self.send_images();
        // Before it is sent: when the connection ends just then, all of them
        // ask again.
        let n = self.ping + 1;
        for w in self.waiters.iter_mut().filter(|w| new(w)) {
            w.ping = Some(n);
        }
        self.send_ping();
    }

    fn send_ping(&mut self) {
        self.ping += 1;
        self.send(&Frame::Ping(self.ping));
    }

    fn pong(&mut self, n: u64) {
        self.ponged = self.ponged.max(n);
        self.pushed.retain(|(file, ping)| {
            if *ping <= n {
                let _ = std::fs::remove_file(file);
            }
            *ping > n
        });
        let answers = |w: &Waiter| w.ask == Ask::Wake && w.ping.is_some_and(|p| p <= n);
        if self.waiters.iter().any(answers) {
            // Its message is typed next: no sleep before that.
            self.active = Instant::now();
        }
        self.answer(Some(Ask::Wake), |w| w.ping.is_some_and(|p| p <= n), Ok(()));
    }

    // --- calls ---

    /// Run the oldest call whose documents and work have arrived.
    fn next_call(&mut self) {
        let ready = |came: &Instant| *came <= self.tried;
        if self.calling || !self.calls.front().is_some_and(|(_, came)| ready(came)) {
            return;
        }
        let Some((call, _)) = self.calls.pop_front() else {
            return;
        };
        while self
            .called
            .front()
            .is_some_and(|t| t.elapsed() > Duration::from_secs(60))
        {
            self.called.pop_front();
        }
        if self.called.len() >= MAX_CALLS_A_MINUTE {
            return self.send(&Frame::CallReply(CallReply {
                id: call.id,
                code: 1,
                stdout: String::new(),
                stderr: "too many orchestra commands; wait a minute\n".into(),
            }));
        }
        self.called.push_back(Instant::now());
        self.calling = true;
        let sess = self.sess.clone_for_read();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(Event::Called(calls::run(&sess, &call.id, &call.args)));
            poke(0);
        });
    }

    // --- files ---

    fn send_images(&mut self) {
        let dir = self.dir.join("push");
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let (path, name) = (e.path(), e.file_name().to_string_lossy().into_owned());
            let sent = self.pushed.iter().any(|(p, _)| *p == path);
            if sent || !proto::safe_name(&name) {
                continue;
            }
            if let Ok(bytes) = std::fs::read(&path) {
                self.pushed.push((path, self.ping + 1));
                for f in file_frames(&format!("push/{name}"), &bytes, 0, true) {
                    self.send(&f);
                }
                self.send_ping();
            }
        }
    }

    fn docs_dir(&self) -> Option<PathBuf> {
        self.task().map(|t| paths::task_dir(&t))
    }

    fn refuse(&mut self, why: &str) {
        if let Some(c) = self.conn.as_mut().filter(|c| !c.refused) {
            c.refused = true;
            super::log(&format!("{}: refused a file: {why}", self.sess.name));
        }
    }

    fn file(&mut self, h: &FileHead, bytes: &[u8]) {
        if !proto::safe_key(&h.key) {
            return self.refuse("a bad name");
        }
        match h.key.split_once('/') {
            Some(("log", _)) => {
                if let Err(e) = self.log_part(h, bytes) {
                    self.refuse(&format!("{}: {e}", h.key));
                }
            }
            Some((kind @ ("doc" | "brief"), name)) => {
                let id = if kind == "brief" { &h.key } else { name };
                // The box also sends documents that are no brief.
                if kind == "brief" && self.doc_path(id).is_none() {
                    return;
                }
                if let Some(whole) = self.parts.add(h, bytes, host::MAX_DOC as usize) {
                    let doc = Doc {
                        bytes: whole,
                        mtime: h.mtime,
                        came: Instant::now(),
                    };
                    self.doc_came(id, doc);
                }
            }
            _ => {}
        }
    }

    /// Where a transcript of this session belongs.
    fn log_path(&self, key: &str) -> Option<PathBuf> {
        let rest = key.strip_prefix("log/").filter(|_| proto::safe_key(key))?;
        let root = if self.sess.backend == Backend::Pi {
            self.sess.pi_session_dir()
        } else {
            history::claude_project_dir(&self.sess.worktree_path)
        };
        let path = root.join(rest);
        path.extension()
            .is_some_and(|x| x == "jsonl")
            .then_some(path)
    }

    fn log_part(&mut self, h: &FileHead, bytes: &[u8]) -> Result<(), String> {
        use std::os::unix::fs::OpenOptionsExt;
        let path = self.log_path(&h.key).ok_or("not a transcript")?;
        // Several sessions can share the directory: only a file that is this
        // one's, or new.
        let id = h.key.split('/').nth(1).unwrap_or_default();
        let id = id.strip_suffix(".jsonl").unwrap_or(id);
        let ours = self.sess.backend == Backend::Pi
            || id == self.sess.id
            || self.sess.external_id.as_deref() == Some(id)
            || self.sess.former_ids.iter().any(|f| f == id)
            || self.logs.contains_key(&h.key);
        let meta = std::fs::symlink_metadata(&path).ok();
        if meta.as_ref().is_some_and(|m| !ours || !m.is_file()) {
            return Err("this file is not this session's".into());
        }
        if !self.logs.contains_key(&h.key) && self.logs.len() >= MAX_LOGS {
            return Err("too many transcripts".into());
        }
        let had = meta.map_or(0, |m| m.len());
        let first = self.room.full.is_empty();
        let new = match self.room.take(h, bytes.len(), had) {
            LogPart::Write(skip) => bytes.get(skip..).unwrap_or_default(),
            LogPart::Gap => {
                self.lost_connection("a transcript has a gap");
                return Err("a gap".into());
            }
            LogPart::Full => {
                if first {
                    self.say(&format!(
                        "[orchestra] The transcripts are over {} MiB; start a new session.",
                        MAX_LOG >> 20
                    ));
                }
                return Ok(());
            }
        };
        let parent = path.parent().ok_or("no directory")?;
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        // No link on the way to it.
        let real = parent.canonicalize().map_err(|e| e.to_string())?;
        let root = self
            .log_path("log/x.jsonl")
            .and_then(|p| p.parent()?.canonicalize().ok())
            .ok_or("no directory")?;
        if !real.starts_with(root) {
            return Err("a link".into());
        }
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .map_err(|e| e.to_string())?;
        if h.reset {
            f.set_len(0).map_err(|e| e.to_string())?;
        }
        f.write_all(new).map_err(|e| e.to_string())?;
        self.wrote = Instant::now();
        if self.logs.insert(h.key.clone(), 1).is_none() {
            write_json(&self.dir.join("logs.json"), &self.logs);
        }
        Ok(())
    }

    fn follow_claude(&mut self, id: &str) {
        self.refresh();
        let now = self.sess.external_id.as_deref().unwrap_or(&self.sess.id);
        // One that is known already was left; the host may not know yet.
        if now != id
            && self.sess.backend == Backend::Claude
            && uuid::Uuid::parse_str(id).is_ok()
            && self.logs.contains_key(&format!("log/{id}.jsonl"))
        {
            session::adopt_claude_id(&mut self.sess, id);
            session::save_session(&self.sess);
        }
    }

    // --- documents ---

    /// Where the document `id` is here. None for what is no brief of this
    /// session: that is decided anew each time.
    fn doc_path(&self, id: &str) -> Option<PathBuf> {
        if !id.contains('/') {
            return self.docs_dir().map(|d| d.join(id));
        }
        let briefs = super::briefs(&self.db, &self.sess);
        briefs.into_iter().find(|(k, _)| k == id).map(|(_, p)| p)
    }

    /// The document `id` as it is here: path, content, mtime.
    fn our_doc(&self, id: &str) -> Option<(PathBuf, Vec<u8>, u64)> {
        let path = self.doc_path(id)?;
        let meta = std::fs::symlink_metadata(&path).ok()?;
        let bytes = (meta.is_file() && meta.len() <= host::MAX_DOC)
            .then(|| std::fs::read(&path).ok())
            .flatten()?;
        Some((path, bytes, mtime_ms(&meta)))
    }

    fn doc_came(&mut self, name: &str, d: Doc) {
        let theirs = hash(&d.bytes);
        if self.doc_sent.get(name) == Some(&theirs) {
            // What we sent has arrived.
            self.doc_sent.remove(name);
            self.set_base(name, theirs);
        }
        let ours = self.our_doc(name).map(|(_, b, m)| (hash(&b), m));
        let base = self.doc_base.get(name).copied();
        match keep(base, ours, (theirs, d.mtime)) {
            Keep::Same | Keep::Ours { clash: false } => self.settle_doc(name, d),
            // It changes something here: after the work it speaks of.
            _ => {
                self.active = Instant::now();
                self.docs.insert(name.to_string(), d);
                self.save_wanted.get_or_insert_with(Instant::now);
                self.save_after = Instant::now();
            }
        }
    }

    fn set_base(&mut self, name: &str, h: u64) {
        if self.doc_base.insert(name.to_string(), h) != Some(h) {
            write_json(&self.dir.join("docs.json"), &self.doc_base);
        }
    }

    fn settle_doc(&mut self, name: &str, d: Doc) {
        let Some(path) = self.doc_path(name) else {
            return;
        };
        let theirs = hash(&d.bytes);
        let ours = self.our_doc(name);
        let known = ours.as_ref().map(|(_, b, m)| (hash(b), *m));
        let aside = |bytes: &[u8]| {
            let at = chrono::Local::now().format("%Y%m%d-%H%M%S");
            let file = format!("{at}-{}", name.replace('/', "-"));
            let _ = write_whole(&self.dir.join("conflicts").join(file), bytes);
            super::log(&format!("{}: {name} changed on both sides", self.sess.name));
        };
        match keep(self.doc_base.get(name).copied(), known, (theirs, d.mtime)) {
            Keep::Same => self.set_base(name, theirs),
            Keep::Ours { clash } => {
                if clash {
                    aside(&d.bytes);
                }
                if let Some((_, bytes, mtime)) = ours {
                    self.send_doc(name, &bytes, mtime, true);
                }
            }
            Keep::Theirs { clash } => {
                if let (true, Some((_, bytes, _))) = (clash, &ours) {
                    aside(bytes);
                }
                let free = match std::fs::symlink_metadata(&path) {
                    Ok(m) => m.is_file(),
                    // A box makes no file in its parent's directory.
                    Err(_) if name.contains('/') => return,
                    Err(_) => path.parent().is_some_and(|d| documents(d).len() < 200),
                };
                if free && write_whole(&path, &d.bytes).is_ok() {
                    self.set_base(name, theirs);
                } else {
                    self.doc_failed = true;
                }
            }
        }
    }

    fn send_doc(&mut self, name: &str, bytes: &[u8], mtime: u64, reset: bool) {
        self.doc_sent.insert(name.to_string(), hash(bytes));
        for f in file_frames(&doc_key(name), bytes, mtime, reset) {
            self.send(&f);
        }
    }

    /// Send the documents that changed here since the box had them.
    fn send_docs(&mut self) {
        let Some(dir) = self.docs_dir() else { return };
        let briefs = super::briefs(&self.db, &self.sess).into_iter();
        let briefs = briefs.filter_map(|(key, path)| {
            let m = std::fs::symlink_metadata(&path).ok()?;
            (m.len() <= host::MAX_DOC).then(|| (key, path, (mtime_ms(&m), m.len())))
        });
        for (name, path, seen) in documents(&dir).into_iter().chain(briefs) {
            if self.docs.contains_key(&name) || self.doc_seen.get(&name) == Some(&seen) {
                continue;
            }
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            self.doc_seen.insert(name.clone(), seen);
            let h = hash(&bytes);
            if self.doc_base.get(&name) != Some(&h) {
                self.send_doc(&name, &bytes, seen.0, false);
            }
        }
    }
}

fn pollfd(fd: RawFd, write: bool) -> libc::pollfd {
    libc::pollfd {
        fd,
        events: libc::POLLIN | if write { libc::POLLOUT } else { 0 },
        revents: 0,
    }
}

fn reply(mut w: Waiter, r: Result<(), &str>) {
    let v = match r {
        Ok(()) => json!({"ok": true}),
        Err(e) => json!({"ok": false, "error": e}),
    };
    let _ = writeln!(w.stream, "{v}");
}

/// Get to a running box and its host. `woken`: it may sleep, and is to run
/// again, with what changed here.
fn reach(sess: &Session, box_id: &str, woken: bool) -> Reached {
    let sail = match Sail::open() {
        Ok(s) => s,
        Err(e) => return Reached::Failed(setup::said(e)),
    };
    let info = match sail.get(box_id) {
        Ok(i) => i,
        Err(e) if e.not_found() => return Reached::Lost("Sail no longer has it".into()),
        Err(e) => return Reached::Failed(setup::said(e)),
    };
    if info.ended() {
        let why = if info.error.is_empty() {
            &info.status
        } else {
            &info.error
        };
        return Reached::Lost(why.clone());
    }
    let sleeps = matches!(info.status.as_str(), "sleeping" | "paused" | "pausing");
    if sleeps && !woken {
        return Reached::Asleep;
    }
    if woken {
        let db = match Db::open_default() {
            Ok(db) => db,
            Err(e) => return Reached::Failed(e),
        };
        if let Err(e) = setup::refresh_tokens(&db) {
            super::log(&format!("{}: tokens not renewed: {e}", sess.name));
        }
        if sleeps {
            if let Err(e) = sail.resume(box_id) {
                return if e.not_found() {
                    Reached::Lost(e.text)
                } else {
                    Reached::Failed(setup::said(e))
                };
            }
        }
        if let Err(e) = super::push_work(&db, &sail, sess) {
            super::log(&format!("{}: work not sent: {e}", sess.name));
        }
    }
    let mut last = String::new();
    for _ in 0..3 {
        match sail.tunnel(box_id, proto::PORT) {
            Ok(t) => return Reached::Up(Box::new(t)),
            Err(e) => {
                let started = match e.status {
                    409 => sail.resume(box_id).map_err(setup::said),
                    // Nothing listens: the box came back without its programs.
                    502 => setup::start_host(&sail, box_id),
                    _ if e.passing() => {
                        std::thread::sleep(Duration::from_secs(1));
                        Ok(())
                    }
                    _ => return Reached::Failed(setup::said(e)),
                };
                last = match started {
                    Ok(()) => setup::said(e),
                    Err(e) => return Reached::Failed(e),
                };
            }
        }
    }
    Reached::Failed(last)
}

/// Write what the link of `sess` starts from, and return the command of its
/// pane.
pub fn prepare(sess: &Session, spec: &StartSpec) -> std::io::Result<String> {
    use std::os::unix::fs::PermissionsExt;
    // The link reads the session.
    session::save_session(sess);
    let file = super::dir(&sess.id).join("start.json");
    write_whole(&file, &serde_json::to_vec(spec)?)?;
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))?;
    Ok(format!(
        "exec {} remote-link {}",
        sq(&session::orchestra_bin()),
        sq(&sess.id)
    ))
}

/// Variables of the agent that are no secret and not known in the box.
pub fn agent_vars() -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = [("LANG".to_string(), "C.UTF-8".to_string())].into();
    let text = std::fs::read_to_string(paths::env_file()).unwrap_or_default();
    for (k, v) in crate::repo::env_file_entries(&text) {
        if matches!(k.as_str(), "ORCHESTRA_PROVIDER" | "ORCHESTRA_MODEL") {
            env.insert(k, v);
        }
    }
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_transcript_without_room_is_left_out() {
        let part = |key: &str, offset, reset| FileHead {
            key: key.into(),
            offset,
            reset,
            ..Default::default()
        };
        let mut room = LogRoom {
            logged: MAX_LOG - 10,
            ..Default::default()
        };
        let had = MAX_LOG - 10;
        assert_eq!(
            room.take(&part("a", had - 2, false), 7, had),
            LogPart::Write(2)
        );
        assert_eq!(room.logged, MAX_LOG - 5);
        assert_eq!(
            room.take(&part("a", had + 5, false), 6, had + 5),
            LogPart::Full
        );
        // The box goes on after it: no gap, which would end the connection.
        assert_eq!(
            room.take(&part("a", had + 11, false), 1, had + 5),
            LogPart::Full
        );
        assert_eq!(room.logged, MAX_LOG - 5);
        // Another one still has room, and its gaps count.
        assert_eq!(room.take(&part("b", 0, false), 3, 0), LogPart::Write(0));
        assert_eq!(room.take(&part("b", 4, false), 1, 3), LogPart::Gap);
        // Started anew, it is short again.
        assert_eq!(
            room.take(&part("a", 0, true), 9, had + 5),
            LogPart::Write(0)
        );
        assert_eq!(room.logged, 12);
        assert_eq!(room.take(&part("a", 9, false), 1, 9), LogPart::Write(0));
    }

    #[test]
    fn a_box_sleeps_only_when_its_agent_waits() {
        let after = Duration::from_secs(60);
        let good = Seen {
            waits: true,
            background: false,
            cpu: 5,
            pending: false,
            unread: false,
            quiet: after,
        };
        assert!(may_sleep(&good, after));
        for bad in [
            Seen {
                waits: false,
                ..good
            },
            Seen {
                background: true,
                ..good
            },
            Seen { cpu: 25, ..good },
            Seen {
                pending: true,
                ..good
            },
            Seen {
                quiet: Duration::from_secs(59),
                ..good
            },
            Seen {
                unread: true,
                ..good
            },
            Seen {
                unread: true,
                quiet: UNREAD_PATIENCE - Duration::from_secs(1),
                ..good
            },
        ] {
            assert!(!may_sleep(&bad, after), "{bad:?}");
        }
        let hung = Seen {
            unread: true,
            quiet: UNREAD_PATIENCE,
            ..good
        };
        assert!(may_sleep(&hung, after));
        // A longer sleep_after_secs still counts.
        assert!(!may_sleep(&hung, UNREAD_PATIENCE * 2));
    }

    #[test]
    fn looking_at_a_pane_is_no_input() {
        for quiet in [
            &b"\x1b[I"[..],
            b"\x1b[O\x1b[I",
            b"\x1b[<35;10;5M\x1b[<0;1;1m",
            b"\x1b[M !!",
        ] {
            assert!(real_input(quiet).is_empty(), "{quiet:?}");
        }
        assert_eq!(real_input(b"\x1b[Ihi\x1b[O\r"), b"hi\r");
        assert_eq!(real_input(b"\x1b[A\x1b"), b"\x1b[A\x1b");
        assert_eq!(real_input(b"\x1b[<3"), b"\x1b[<3");
    }

    #[test]
    fn answers_to_a_replayed_screen_are_dropped() {
        assert_eq!(after_answer(b"\x1b[?1;2c"), None);
        assert_eq!(after_answer(b"\x1b[?1;2c\x1b[0nabc"), Some(&b"abc"[..]));
    }

    #[test]
    fn a_brief_travels_under_its_whole_key() {
        assert_eq!(doc_key("plan.md"), "doc/plan.md");
        assert_eq!(doc_key("brief/t/a.md"), "brief/t/a.md");
    }

    #[test]
    fn the_newer_document_wins() {
        let clash = |clash| (Keep::Ours { clash }, Keep::Theirs { clash });
        assert_eq!(keep(None, None, (1, 5)), clash(false).1);
        assert_eq!(keep(Some(1), Some((2, 9)), (2, 5)), Keep::Same);
        assert_eq!(keep(Some(1), Some((2, 1)), (1, 5)), clash(false).0);
        assert_eq!(keep(Some(1), Some((1, 9)), (2, 5)), clash(false).1);
        assert_eq!(keep(Some(1), Some((2, 9)), (3, 5)), clash(true).0);
        assert_eq!(keep(None, Some((2, 4)), (3, 5)), clash(true).1);
    }

    #[test]
    fn input_goes_again_after_a_new_connection() {
        let mut i = Input::default();
        i.bytes.extend(b"abcdef");
        assert_eq!(i.next(), Some(Frame::Input(0, b"abcdef".to_vec())));
        assert_eq!(i.next(), None);
        i.acked(2);
        i.bytes.extend(b"g");
        assert_eq!(i.next(), Some(Frame::Input(6, b"g".to_vec())));
        i.connected(3);
        assert_eq!(i.next(), Some(Frame::Input(3, b"defg".to_vec())));
        // A new host has seen nothing.
        i.connected(0);
        assert_eq!(i.next(), Some(Frame::Input(0, b"defg".to_vec())));
        // A new link does not know what an old one sent.
        let mut i = Input::default();
        i.connected(9);
        i.bytes.extend(b"x");
        assert_eq!(i.next(), Some(Frame::Input(9, b"x".to_vec())));
    }
}
