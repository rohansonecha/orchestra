// host.rs — `orchestra remote-host`: runs in the box and holds the agent's
// terminal, so the agent goes on when the link here is gone or restarted. One
// link at a time connects to it, through Sail's tunnel to 127.0.0.1.
//
// It also sends the transcript and the task's documents as they grow, and
// passes `orchestra …` commands run in the box to the link (`forward`).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::proto::{
    self, file_frames, mtime_ms, safe_key, Assembler, Call, CallReply, Decoder, Exit, FileHead,
    Frame, From, HostHello, LinkHello, Start, Status, CHUNK,
};
use super::work;
use crate::session::{self, Backend, Session};
use crate::{commands, history, paths};

/// Set in the environment of everything that runs in a box.
pub const IN_BOX: &str = "ORCHESTRA_IN_BOX";
/// Output kept for a link that connects later.
const RING: usize = 8 << 20;
/// Bytes waiting to go to the link before more is read for it.
const QUEUE: usize = 1 << 20;
/// The largest document that travels.
pub const MAX_DOC: u64 = 5 << 20;
const SCAN: Duration = Duration::from_millis(500);
const STATUS_EVERY: Duration = Duration::from_secs(5);
/// How long a command in the box waits for the main machine.
const CALL_WAIT: Duration = Duration::from_secs(600);

fn socket_path() -> PathBuf {
    paths::state_dir().join("remote-host.sock")
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

/// `orchestra remote-host`: start the host unless it runs, and return once it
/// listens.
pub fn run_cli(args: &[String]) -> anyhow::Result<()> {
    if args.first().is_some_and(|a| a == "--serve") {
        return serve();
    }
    if !args.is_empty() {
        anyhow::bail!("usage: orchestra remote-host [--serve]");
    }
    let listening = || TcpStream::connect(("127.0.0.1", proto::PORT)).is_ok();
    if let Some(lock) = host_lock()? {
        drop(lock);
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(paths::state_dir().join("remote-host.log"))?;
        let mut c = Command::new(super::own_exe());
        c.args(["remote-host", "--serve"])
            .env(IN_BOX, "1")
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log);
        // Safety: setsid is safe between fork and exec.
        unsafe {
            c.pre_exec(|| {
                libc::setsid();
                Ok(())
            })
        };
        c.spawn()?;
    }
    let started = Instant::now();
    while !listening() {
        if started.elapsed() > Duration::from_secs(15) {
            anyhow::bail!("the host does not listen; see ~/.orchestra/remote-host.log");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

/// The lock a running host holds; None when one runs.
fn host_lock() -> anyhow::Result<Option<std::fs::File>> {
    std::fs::create_dir_all(paths::state_dir())?;
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(paths::state_dir().join("remote-host.lock"))?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn serve() -> anyhow::Result<()> {
    // Safety: ignoring a signal has no preconditions.
    unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) };
    let Some(_lock) = host_lock()? else {
        return Ok(());
    };
    let listener = TcpListener::bind(("127.0.0.1", proto::PORT))?;
    let sock = socket_path();
    let _ = std::fs::remove_file(&sock);
    let calls = UnixListener::bind(&sock)?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600))?;
    let mut host = Host::new(listener, Some(calls))?;
    loop {
        host.step(Duration::from_millis(250));
    }
}

/// `orchestra remote-snapshot <dir> <have>…`: the work in `dir` as JSON, with
/// its branches and stashes, and the path of a bundle of what the main machine
/// does not have.
pub fn snapshot_cli(args: &[String]) -> Result<(), String> {
    let (dir, have) = args
        .split_first()
        .ok_or("usage: orchestra remote-snapshot <dir> <have>…")?;
    let dir = Path::new(dir);
    let (snap, refs) = (work::snapshot(dir)?, work::Refs::of(dir)?);
    let out = paths::state_dir().join("work.bundle");
    let _ = std::fs::remove_file(&out);
    let new = work::bundle(dir, &snap, &refs, have, &[], &out)?;
    let mut v = serde_json::to_value(&snap).map_err(|e| e.to_string())?;
    v["refs"] = serde_json::json!(refs);
    v["bundle"] = serde_json::json!(new.then_some(out));
    println!("{v}");
    Ok(())
}

/// What the host notes for `remote-status`, when it changes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Noted {
    /// When the agent last wrote to its terminal, in unix seconds.
    output_at: u64,
    cpu_percent: u32,
    agent_alive: bool,
}

/// The answer of `orchestra remote-status`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Quiet {
    /// Seconds since the agent's last output.
    pub secs: u64,
    pub cpu_percent: u32,
    pub agent_alive: bool,
}

fn noted_path() -> PathBuf {
    paths::state_dir().join("remote-host.state")
}

/// `orchestra remote-status`: how busy the box is, as JSON, for a main machine
/// that has no link to it.
pub fn status_cli() -> Result<(), String> {
    let n: Noted = if host_lock().map_err(|e| e.to_string())?.is_some() {
        Noted::default() // no host runs, and so no agent
    } else {
        let text = std::fs::read_to_string(noted_path()).map_err(|e| e.to_string())?;
        serde_json::from_str(&text).map_err(|e| e.to_string())?
    };
    let quiet = Quiet {
        secs: session::unix_now().saturating_sub(n.output_at),
        cpu_percent: n.cpu_percent,
        agent_alive: n.agent_alive,
    };
    println!("{}", serde_json::json!(quiet));
    Ok(())
}

/// Where work from the main machine is kept in the box's repo.
pub const IN: &str = "refs/orchestra/in";

/// `orchestra remote-claim <dir> <cwd>`: make the pi conversations in `dir`
/// belong to `cwd`.
pub fn claim_cli(args: &[String]) -> Result<(), String> {
    let [dir, cwd] = args else {
        return Err("usage: orchestra remote-claim <dir> <cwd>".into());
    };
    crate::history::claim_pi_dir(Path::new(dir), cwd).map_err(|e| format!("{dir}: {e}"))
}

/// `orchestra remote-apply <dir> <bundle or -> <snap> <last head> <last tree>`:
/// put work from the main machine in `dir`. A folder without a repo gets one.
pub fn apply_cli(args: &[String]) -> Result<(), String> {
    let [dir, bundle, snap, head, tree] = args else {
        return Err("usage: orchestra remote-apply <dir> <bundle> <snap> <head> <tree>".into());
    };
    let dir = Path::new(dir);
    let snap: work::Snap = serde_json::from_str(snap).map_err(|e| e.to_string())?;
    let bundle = Some(Path::new(bundle)).filter(|b| *b != Path::new("-"));
    if dir.join(".git").exists() {
        work::import(dir, bundle, IN, &snap, None, None)?;
        let last = (!head.is_empty()).then_some((head.as_str(), tree.as_str()));
        println!("{}", work::apply(dir, &snap, last)?.as_str());
        return Ok(());
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    work::git(dir, &["init", "--quiet"])?;
    work::import(dir, bundle, IN, &snap, None, None)?;
    if let Some(b) = bundle {
        work::unpack_refs(dir, b)?;
    }
    match &snap.branch {
        Some(b) => {
            let full = format!("refs/heads/{b}");
            work::git(dir, &["update-ref", &full, &snap.head])?;
            work::git(dir, &["symbolic-ref", "HEAD", &full])?;
        }
        None => {
            work::git(dir, &["update-ref", "--no-deref", "HEAD", &snap.head])?;
        }
    }
    work::git(dir, &["reset", "--quiet", "--hard", &snap.wip])?;
    work::git(dir, &["reset", "--quiet", "--mixed", &snap.head])?;
    println!("done");
    Ok(())
}

/// Whether this process runs in a box and must ask the main machine to run
/// `orchestra <command>`.
pub fn must_forward(command: Option<&str>) -> bool {
    std::env::var(IN_BOX).is_ok_and(|v| v == "1") && !runs_in_box(command)
}

/// Commands of the setup, and those that an agent's wrapper and its settings
/// run (`session.rs`).
fn runs_in_box(command: Option<&str>) -> bool {
    let here = [
        "remote-host",
        "remote-snapshot",
        "remote-apply",
        "remote-claim",
        "remote-status",
        "agent-env",
        "claude-new",
        "claude-open",
        "pi-open",
        "unstarted",
        "ask-hook",
        "version",
        "--version",
        "-V",
    ];
    command.is_some_and(|c| here.contains(&c))
}

/// Run `orchestra <args>` on the main machine, print what it printed and
/// return its exit code.
pub fn forward(args: Vec<String>) -> i32 {
    if args.is_empty() {
        eprintln!("orchestra: the board does not open on a Sailbox");
        return 1;
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    match ask(&socket_path(), &with_whole_brief(args, &cwd)) {
        Some(r) => {
            print!("{}", r.stdout);
            eprint!("{}", r.stderr);
            let _ = std::io::stdout().flush();
            r.code
        }
        None => {
            eprintln!("orchestra: the main machine did not answer");
            1
        }
    }
}

/// The main machine does not know this folder: give a brief its whole path.
fn with_whole_brief(mut args: Vec<String>, cwd: &Path) -> Vec<String> {
    for i in 1..args.len() {
        if args[i - 1] == "--brief" {
            args[i] = cwd.join(&args[i]).to_string_lossy().into_owned();
        }
    }
    args
}

fn ask(sock: &Path, args: &[String]) -> Option<CallReply> {
    let mut s = UnixStream::connect(sock).ok()?;
    s.set_read_timeout(Some(CALL_WAIT)).ok()?;
    let mut line = serde_json::to_vec(args).ok()?;
    line.push(b'\n');
    s.write_all(&line).ok()?;
    let mut answer = Vec::new();
    s.read_to_end(&mut answer).ok()?;
    serde_json::from_slice(&answer).ok()
}

// ---------------------------------------------------------------------------
// The host
// ---------------------------------------------------------------------------

/// The last `RING` bytes of output, by absolute offset.
#[derive(Default)]
struct Ring {
    bytes: VecDeque<u8>,
    start: u64,
}

impl Ring {
    fn end(&self) -> u64 {
        self.start + self.bytes.len() as u64
    }

    fn push(&mut self, b: &[u8]) {
        self.bytes.extend(b);
        let over = self.bytes.len().saturating_sub(RING);
        self.bytes.drain(..over);
        self.start += over as u64;
    }

    fn clear(&mut self) {
        self.start = self.end();
        self.bytes.clear();
    }

    /// At most `max` bytes from `from`, or from the oldest held.
    fn read(&self, from: u64, max: usize) -> (u64, Vec<u8>) {
        let from = from.clamp(self.start, self.end());
        let skip = (from - self.start) as usize;
        (from, self.bytes.range(skip..).take(max).copied().collect())
    }
}

struct Agent {
    start: Start,
    child: Child,
    tty: std::fs::File,
    /// Input accepted but not written yet.
    typed: VecDeque<u8>,
}

struct Link {
    stream: TcpStream,
    decoder: Decoder,
    queue: VecDeque<u8>,
    greeted: bool,
    /// The next byte of output to send.
    out: u64,
    status: Option<Status>,
}

/// A command in the box that waits for its answer.
struct Asker {
    stream: UnixStream,
    read: Vec<u8>,
    call: Option<Call>,
}

struct Host {
    listener: TcpListener,
    calls: Option<UnixListener>,
    link: Option<Link>,
    agent: Option<Agent>,
    /// The session of the last start; its files are sent even when its agent
    /// has ended.
    session: Option<Start>,
    ring: Ring,
    in_from: u64,
    /// Pings to answer once every file there was is on its way.
    pings: Vec<u64>,
    askers: Vec<Asker>,
    /// How much of each `log/` file the link has.
    logs: BTreeMap<String, u64>,
    /// (mtime, size) of each document as the link has it.
    docs: HashMap<String, (u64, u64)>,
    parts: Assembler,
    claude_id: Option<String>,
    scanned: Instant,
    measured: Instant,
    cpu: Option<u64>,
    output_at: u64,
    noted: Noted,
}

fn blocked(e: &std::io::Error) -> bool {
    matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted)
}

impl Host {
    fn new(listener: TcpListener, calls: Option<UnixListener>) -> std::io::Result<Self> {
        listener.set_nonblocking(true)?;
        if let Some(c) = &calls {
            c.set_nonblocking(true)?;
        }
        Ok(Self {
            listener,
            calls,
            link: None,
            agent: None,
            session: None,
            ring: Ring::default(),
            in_from: 0,
            pings: Vec::new(),
            askers: Vec::new(),
            logs: BTreeMap::new(),
            docs: HashMap::new(),
            parts: Assembler::default(),
            claude_id: None,
            scanned: Instant::now(),
            measured: Instant::now(),
            cpu: None,
            output_at: session::unix_now(),
            noted: Noted::default(),
        })
    }

    /// Wait for something to do, at most `wait`, and do it.
    fn step(&mut self, wait: Duration) {
        let mut fds = vec![pollfd(self.listener.as_raw_fd(), false)];
        if let Some(c) = &self.calls {
            fds.push(pollfd(c.as_raw_fd(), false));
        }
        if let Some(l) = &self.link {
            fds.push(pollfd(l.stream.as_raw_fd(), !l.queue.is_empty()));
        }
        if let Some(a) = &self.agent {
            fds.push(pollfd(a.tty.as_raw_fd(), !a.typed.is_empty()));
        }
        fds.extend(
            self.askers
                .iter()
                .filter(|a| a.call.is_none())
                .map(|a| pollfd(a.stream.as_raw_fd(), false)),
        );
        // Safety: `fds` is a live slice of its own length.
        unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, wait.as_millis() as i32) };

        if let Ok((s, _)) = self.listener.accept() {
            let _ = s.set_nonblocking(true);
            let _ = s.set_nodelay(true);
            // The newest link wins: an old one may hang on a dead connection.
            self.link = Some(Link {
                stream: s,
                decoder: Decoder::new(From::Link),
                queue: VecDeque::new(),
                greeted: false,
                out: 0,
                status: None,
            });
        }
        self.read_terminal();
        self.write_terminal();
        self.read_link();
        self.answer_pings();
        self.take_calls();
        if self.scanned.elapsed() >= SCAN {
            self.scanned = Instant::now();
            self.scan();
        }
        if self.measured.elapsed() >= STATUS_EVERY {
            self.measure();
        }
        self.send_output();
        self.write_link();
    }

    fn greeted(&self) -> bool {
        self.link.as_ref().is_some_and(|l| l.greeted)
    }

    fn queued(&self) -> usize {
        self.link.as_ref().map_or(0, |l| l.queue.len())
    }

    fn send(&mut self, f: &Frame) {
        if let Some(l) = self.link.as_mut().filter(|l| l.greeted) {
            l.queue.extend(f.encode());
        }
    }

    // --- the terminal ---

    fn read_terminal(&mut self) {
        let mut buf = [0; 65536];
        // A few reads at most, so a flood of output does not hold up input.
        for _ in 0..16 {
            let Some(a) = &mut self.agent else { return };
            match a.tty.read(&mut buf) {
                Ok(n) if n > 0 => {
                    self.ring.push(&buf[..n]);
                    self.output_at = session::unix_now();
                }
                Err(e) if blocked(&e) => return,
                // EIO: every process has closed the terminal.
                _ => {
                    let ended = a.child.try_wait().ok().flatten();
                    if let Some(status) = ended {
                        self.forget_agent();
                        let text = format!("the agent's shell ended ({status})");
                        self.send(&Frame::Exit(Exit { text }));
                        self.measure();
                    }
                    return;
                }
            }
        }
    }

    fn write_terminal(&mut self) {
        let Some(a) = &mut self.agent else { return };
        let mut wrote = false;
        while !a.typed.is_empty() {
            match a.tty.write(a.typed.as_slices().0) {
                Ok(n) if n > 0 => {
                    a.typed.drain(..n);
                    self.in_from += n as u64;
                    wrote = true;
                }
                _ => break,
            }
        }
        if wrote {
            self.send(&Frame::InputAck(self.in_from));
        }
    }

    /// The agent goes, and what was typed for it: the link counted that too.
    fn forget_agent(&mut self) -> Option<Agent> {
        let a = self.agent.take()?;
        self.in_from += a.typed.len() as u64;
        Some(a)
    }

    fn start(&mut self, s: Start) {
        if self.agent.as_ref().is_some_and(|a| a.start.run == s.run) {
            return self.resize(s.cols, s.rows);
        }
        if let Some(a) = self.forget_agent() {
            end_group(a.child);
        }
        self.ring.clear();
        if let Some(l) = &mut self.link {
            l.out = self.ring.end();
        }
        if self.session.as_ref().is_none_or(|o| o.session != s.session) {
            self.docs.clear();
        }
        self.claude_id = None;
        // An agent writes its documents there, also the first one.
        if let Some(t) = s.session.task.as_deref().filter(|t| proto::safe_name(t)) {
            let _ = std::fs::create_dir_all(paths::task_dir(t));
        }
        self.session = Some(s.clone());
        match open_terminal(&s) {
            Ok((child, tty)) => {
                self.agent = Some(Agent {
                    start: s,
                    child,
                    tty,
                    typed: VecDeque::new(),
                })
            }
            Err(e) => {
                let text = format!("the agent did not start: {e}");
                self.send(&Frame::Exit(Exit { text }));
            }
        }
        self.measure();
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        if let Some(a) = &self.agent {
            set_size(a.tty.as_raw_fd(), cols, rows);
        }
    }

    // --- the link ---

    fn read_link(&mut self) {
        let mut buf = [0; 65536];
        for _ in 0..64 {
            let Some(l) = &mut self.link else { return };
            match l.stream.read(&mut buf) {
                Ok(n) if n > 0 => l.decoder.buf.extend(&buf[..n]),
                Err(e) if blocked(&e) => break,
                _ => {
                    self.link = None;
                    return;
                }
            }
        }
        while let Some(l) = &mut self.link {
            match l.decoder.next() {
                Ok(Some(f)) => self.take(f),
                Ok(None) => return,
                Err(e) => {
                    eprintln!("link closed: {e}");
                    self.link = None;
                }
            }
        }
    }

    fn take(&mut self, f: Frame) {
        match f {
            Frame::LinkHello(h) => self.greet(h),
            _ if !self.greeted() => self.link = None,
            Frame::Start(s) => self.start(s),
            Frame::Input(offset, bytes) => {
                let next = self.in_next();
                // Sent again after a new connection: take what is new.
                let skip = next.saturating_sub(offset);
                if offset <= next && skip < bytes.len() as u64 {
                    let new = &bytes[skip as usize..];
                    match &mut self.agent {
                        Some(a) => a.typed.extend(new),
                        // Nobody reads it, but the next agent's input
                        // follows it.
                        None => self.in_from += new.len() as u64,
                    }
                }
                self.write_terminal();
            }
            Frame::Resize(c, r) => self.resize(c, r),
            Frame::File(h, b) => self.take_file(&h, &b),
            Frame::CallReply(r) => self.answer(r),
            Frame::Ping(n) => self.pings.push(n),
            _ => {}
        }
    }

    /// The offset of the next byte of input.
    fn in_next(&self) -> u64 {
        self.in_from + self.agent.as_ref().map_or(0, |a| a.typed.len() as u64)
    }

    /// An answer comes after the documents and transcripts of that moment: with
    /// it the link has them all.
    fn answer_pings(&mut self) {
        if self.pings.is_empty() {
            return;
        }
        self.scan();
        // Else a transcript may have a rest: at the next step.
        if self.queued() < QUEUE {
            for n in std::mem::take(&mut self.pings) {
                self.send(&Frame::Pong(n));
            }
        }
    }

    fn greet(&mut self, h: LinkHello) {
        self.pings.clear();
        self.resize(h.cols, h.rows);
        let (out_from, _) = self.ring.read(h.out_from, 0);
        let hello = HostHello {
            version: proto::version(),
            run: self.agent.as_ref().map(|a| a.start.run.clone()),
            out_from,
            out_to: self.ring.end(),
            in_from: self.in_next(),
            claude_id: self.claude_id.clone(),
        };
        if let Some(l) = &mut self.link {
            l.greeted = true;
            l.out = out_from;
        }
        self.send(&Frame::HostHello(hello));
        self.logs = h.files;
        self.docs.clear();
        self.send_docs();
        // After the documents: with it the link knows them all.
        self.measure();
        let calls: Vec<Call> = self.askers.iter().filter_map(|a| a.call.clone()).collect();
        for c in calls {
            self.send(&Frame::Call(c));
        }
    }

    fn send_output(&mut self) {
        while self.greeted() && self.queued() < QUEUE {
            let Some(l) = &self.link else { return };
            let (at, bytes) = self.ring.read(l.out, CHUNK);
            if bytes.is_empty() {
                return;
            }
            let next = at + bytes.len() as u64;
            self.send(&Frame::Output(at, bytes));
            if let Some(l) = &mut self.link {
                l.out = next;
            }
        }
    }

    fn write_link(&mut self) {
        while let Some(l) = self.link.as_mut().filter(|l| !l.queue.is_empty()) {
            match l.stream.write(l.queue.as_slices().0) {
                Ok(n) if n > 0 => {
                    l.queue.drain(..n);
                }
                Err(e) if blocked(&e) => return,
                _ => self.link = None,
            }
        }
    }

    // --- files ---

    fn session(&self) -> Option<Session> {
        let r = &self.session.as_ref()?.session;
        let path = paths::sessions_dir().join(&r.name).join("state.json");
        std::fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str::<Session>(&t).ok())
            .filter(|s| s.id == r.id)
    }

    fn scan(&mut self) {
        if self.session.is_none() {
            return;
        }
        self.follow_claude();
        if !self.greeted() {
            return;
        }
        self.send_docs();
        for (key, path) in self.log_files() {
            if self.queued() >= QUEUE {
                return; // the rest at the next scan
            }
            self.send_log(key, &path);
        }
    }

    /// The transcript files of the session, with their keys.
    fn log_files(&self) -> Vec<(String, PathBuf)> {
        let Some(start) = &self.session else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if start.session.backend == Backend::Pi.as_str() {
            let dir = paths::pi_sessions_dir().join(&start.session.id);
            jsonl_under(&dir, "log", 0, &mut out);
            return out;
        }
        let dir = history::claude_project_dir(&start.cwd);
        let mut ids = vec![start.session.id.clone()];
        ids.extend(self.claude_id.clone());
        if let Some(s) = self.session() {
            ids.extend(s.external_id);
            ids.extend(s.former_ids);
        }
        ids.sort();
        ids.dedup();
        for id in ids {
            let file = dir.join(format!("{id}.jsonl"));
            if is_file(&file) {
                out.push((format!("log/{id}.jsonl"), file));
            }
            let below = dir.join(&id).join("subagents");
            jsonl_under(&below, &format!("log/{id}/subagents"), 1, &mut out);
        }
        out.retain(|(k, _)| safe_key(k));
        out
    }

    fn send_log(&mut self, key: String, path: &Path) {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return;
        };
        let total = meta.len();
        let has = self.logs.get(&key).copied();
        let mut offset = has.unwrap_or(0);
        if offset == total && has.is_some() {
            return;
        }
        let mut reset = offset > total;
        if reset {
            offset = 0;
        }
        let Ok(mut f) = std::fs::File::open(path) else {
            return;
        };
        if f.seek(SeekFrom::Start(offset)).is_err() {
            return;
        }
        while self.queued() < QUEUE {
            let mut bytes = Vec::new();
            if (&mut f).take(CHUNK as u64).read_to_end(&mut bytes).is_err() || bytes.is_empty() {
                break;
            }
            let head = FileHead {
                key: key.clone(),
                offset,
                total,
                mtime: mtime_ms(&meta),
                reset,
            };
            offset += bytes.len() as u64;
            reset = false;
            self.send(&Frame::File(head, bytes));
        }
        if !reset {
            self.logs.insert(key, offset);
        }
    }

    fn docs_dir(&self) -> Option<PathBuf> {
        let task = self.session.as_ref()?.session.task.as_deref()?;
        proto::safe_name(task).then(|| paths::task_dir(task))
    }

    fn send_docs(&mut self) {
        let Some(own) = self.docs_dir() else { return };
        let mut all: Vec<_> = documents(&own)
            .into_iter()
            .map(|(name, path, seen)| (format!("doc/{name}"), path, seen))
            .collect();
        // The main machine takes only what is a brief of this session.
        for e in std::fs::read_dir(paths::tasks_dir())
            .into_iter()
            .flatten()
            .flatten()
        {
            let task = e.file_name().to_string_lossy().into_owned();
            let real = e.file_type().is_ok_and(|t| t.is_dir());
            if real && proto::safe_name(&task) && e.path() != own {
                let docs = documents(&e.path()).into_iter();
                all.extend(docs.map(|(n, path, seen)| (format!("brief/{task}/{n}"), path, seen)));
            }
        }
        for (key, path, seen) in all {
            if self.docs.get(&key) == Some(&seen) {
                continue;
            }
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            for f in file_frames(&key, &bytes, seen.0, false) {
                self.send(&f);
            }
            self.docs.insert(key, seen);
        }
    }

    fn take_file(&mut self, h: &FileHead, bytes: &[u8]) {
        if !safe_key(&h.key) {
            return;
        }
        let Some(whole) = self.parts.add(h, bytes, MAX_DOC as usize) else {
            return;
        };
        let (kind, name) = h.key.split_once('/').unwrap_or_default();
        match kind {
            "push" => {
                let _ = write_whole(&paths::uploads_dir().join(name), &whole);
            }
            "doc" | "brief" => {
                let own = self
                    .session
                    .as_ref()
                    .and_then(|s| s.session.task.as_deref());
                let Some(path) = own.and_then(|own| doc_path_in(own, &h.key)) else {
                    return;
                };
                let now = std::fs::symlink_metadata(&path)
                    .ok()
                    .map(|m| (mtime_ms(&m), m.len()));
                // Changed here since the link got it: the link gets it first,
                // and decides.
                if h.reset || now.is_none() || now == self.docs.get(&h.key).copied() {
                    let _ = write_whole(&path, &whole);
                }
                // Sent back at the next scan: so the link knows it arrived.
                self.docs.remove(&h.key);
            }
            _ => {}
        }
    }

    /// Claude Code can move a conversation to a new id (/clear, a branch).
    fn follow_claude(&mut self) {
        let Some(a) = &self.agent else { return };
        if a.start.session.backend != Backend::Claude.as_str() {
            return;
        }
        let root = a.child.id();
        let procs = session::claude_procs();
        let Some(p) = procs.iter().find(|p| is_under(p.pid, root)) else {
            return;
        };
        if self.claude_id.as_ref() == Some(&p.session_id) {
            return;
        }
        self.claude_id = Some(p.session_id.clone());
        if let Some(mut s) = self.session() {
            session::adopt_claude_id(&mut s, &p.session_id);
            session::save_session(&s);
        }
    }

    // --- status ---

    /// Tell the link how busy the box is, when that changed, and note it for
    /// when there is no link.
    fn measure(&mut self) {
        let now = cpu_ticks();
        let took = self.measured.elapsed().as_secs_f64();
        let ticks = self.cpu.map_or(0, |before| now.saturating_sub(before));
        // Too short a time says nothing.
        let known = self.link.as_ref().and_then(|l| l.status.clone());
        let whole = took >= 1.0;
        let cpu_percent = if whole {
            self.cpu = Some(now);
            self.measured = Instant::now();
            // Safety: sysconf has no preconditions.
            let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
            rounded(ticks as f64 / hz / took * 100.0)
        } else {
            known.as_ref().map_or(100, |s| s.cpu_percent)
        };
        let status = Status {
            cpu_percent,
            claude_id: self.claude_id.clone(),
            agent_alive: self.agent.as_ref().is_some_and(|a| {
                commands::procs_from_reply(&format!("{} 0", a.child.id()))
                    .is_some_and(|p| commands::runs_agent(&p))
            }),
        };
        let noted = Noted {
            output_at: self.output_at,
            cpu_percent,
            agent_alive: status.agent_alive,
        };
        if whole && noted != self.noted {
            let text = serde_json::to_vec(&noted).unwrap_or_default();
            if write_whole(&noted_path(), &text).is_ok() {
                self.noted = noted;
            }
        }
        if known.as_ref() != Some(&status) {
            self.send(&Frame::Status(status.clone()));
            // Nothing goes to a link before its hello.
            if let Some(l) = self.link.as_mut().filter(|l| l.greeted) {
                l.status = Some(status);
            }
        }
    }

    // --- calls ---

    fn take_calls(&mut self) {
        while let Some(Ok((s, _))) = self.calls.as_ref().map(UnixListener::accept) {
            let _ = s.set_nonblocking(true);
            self.askers.push(Asker {
                stream: s,
                read: Vec::new(),
                call: None,
            });
        }
        let mut new = Vec::new();
        self.askers.retain_mut(|a| {
            let mut buf = [0; 4096];
            loop {
                match a.stream.read(&mut buf) {
                    Ok(0) => return false,
                    Ok(n) => a.read.extend(&buf[..n]),
                    Err(e) => {
                        if !blocked(&e) {
                            return false;
                        }
                        break;
                    }
                }
                if a.read.len() > proto::MAX_FRAME / 2 {
                    return false;
                }
            }
            if a.call.is_none() && a.read.last() == Some(&b'\n') {
                let Ok(args) = serde_json::from_slice::<Vec<String>>(&a.read) else {
                    return false;
                };
                let call = Call {
                    id: uuid::Uuid::new_v4().to_string(),
                    args,
                };
                new.push(call.clone());
                a.call = Some(call);
            }
            true
        });
        // Without a link it goes when one connects.
        for c in new {
            self.send(&Frame::Call(c));
        }
    }

    fn answer(&mut self, r: CallReply) {
        let of = |a: &Asker| a.call.as_ref().is_some_and(|c| c.id == r.id);
        if let Some(i) = self.askers.iter().position(of) {
            let mut a = self.askers.remove(i);
            let _ = a.stream.set_nonblocking(false);
            let _ = a.stream.set_write_timeout(Some(Duration::from_secs(5)));
            let _ = a
                .stream
                .write_all(&serde_json::to_vec(&r).unwrap_or_default());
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

/// `percent` of one processor, rounded up to 0, 5, 25 or 100, so an idle
/// agent's small changes are not worth a message.
fn rounded(percent: f64) -> u32 {
    match percent {
        p if p <= 1.0 => 0,
        p if p <= 5.0 => 5,
        p if p <= 25.0 => 25,
        _ => 100,
    }
}

/// Processor time all processes have used so far, ended children included.
fn cpu_ticks() -> u64 {
    let entries = std::fs::read_dir("/proc").into_iter().flatten().flatten();
    entries
        .filter(|e| {
            let name = e.file_name();
            name.to_string_lossy().bytes().all(|b| b.is_ascii_digit())
        })
        .filter_map(|e| std::fs::read_to_string(e.path().join("stat")).ok())
        .filter_map(|s| {
            // utime, stime, cutime, cstime: fields 14 to 17.
            let rest = s[s.rfind(')')? + 1..].split_whitespace().skip(11).take(4);
            Some(rest.filter_map(|n| n.parse::<u64>().ok()).sum::<u64>())
        })
        .sum()
}

/// Whether process `pid` is `root` or runs under it.
fn is_under(mut pid: u32, root: u32) -> bool {
    for _ in 0..64 {
        if pid == root {
            return true;
        }
        let parent = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|s| {
                let rest = &s[s.rfind(')')? + 1..];
                rest.split_whitespace().nth(1)?.parse().ok()
            });
        match parent {
            Some(p) if p > 1 => pid = p,
            _ => return false,
        }
    }
    false
}

fn is_file(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file())
}

/// Every .jsonl file in `dir` and `depth` levels below it. Links are left out.
fn jsonl_under(dir: &Path, key: &str, depth: u32, out: &mut Vec<(String, PathBuf)>) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let (path, name) = (e.path(), e.file_name().to_string_lossy().into_owned());
        let Ok(kind) = e.file_type() else { continue };
        let key = format!("{key}/{name}");
        if kind.is_dir() && depth > 0 {
            jsonl_under(&path, &key, depth - 1, out);
        } else if kind.is_file() && name.ends_with(".jsonl") {
            out.push((key, path));
        }
    }
}

/// Where the document `key` belongs in the box of a session of the task `own`.
fn doc_path_in(own: &str, key: &str) -> Option<PathBuf> {
    let parts: Vec<&str> = key.split('/').collect();
    let (task, name) = match parts.as_slice() {
        ["doc", name] => (own, *name),
        ["brief", task, name] if *task != own => (*task, *name),
        _ => return None,
    };
    (proto::safe_name(task) && proto::safe_name(name)).then(|| paths::task_dir(task).join(name))
}

/// The documents in a task's directory: name, path, (mtime, size).
pub fn documents(dir: &Path) -> Vec<(String, PathBuf, (u64, u64))> {
    let mut out: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let meta = std::fs::symlink_metadata(e.path()).ok()?;
            // `asking-<session>` is the watcher's own record.
            let ours = proto::safe_name(&name) && !name.starts_with("asking-");
            (ours && meta.is_file() && meta.len() <= MAX_DOC)
                .then(|| (name, e.path(), (mtime_ms(&meta), meta.len())))
        })
        .collect();
    out.sort();
    out.truncate(200);
    out
}

/// Write `path` through a file next to it, so a reader never sees half of it.
pub fn write_whole(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().ok_or(ErrorKind::InvalidInput)?;
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".{}.tmp", uuid::Uuid::new_v4()));
    let done = std::fs::write(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, path));
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

/// Run `s.script` in a new terminal.
fn open_terminal(s: &Start) -> std::io::Result<(Child, std::fs::File)> {
    let size = winsize(s.cols, s.rows);
    let (mut master, mut slave) = (-1, -1);
    // Safety: the pointers are to live values; the name and settings may be null.
    let made = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &size as *const _ as *mut _,
        )
    };
    if made != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // Safety: openpty gave both descriptors to us alone.
    let (master, slave) = unsafe {
        (
            std::fs::File::from_raw_fd(master),
            OwnedFd::from_raw_fd(slave),
        )
    };
    // Safety: plain flag changes on a descriptor we own.
    unsafe {
        libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK);
    }
    // From a file, which bash holds open while it runs: with a long prompt the
    // script is too long for an argument.
    let script = paths::state_dir().join(format!("start-{}.sh", uuid::Uuid::new_v4()));
    write_whole(&script, format!("rm -f -- \"$0\"\n{}", s.script).as_bytes())?;
    let mut c = Command::new("bash");
    c.arg(&script)
        .current_dir(&s.cwd)
        .envs(&s.env)
        .env("TERM", "screen-256color")
        .env("COLORTERM", "truecolor")
        .env(IN_BOX, "1")
        .stdin(slave.try_clone()?)
        .stdout(slave.try_clone()?)
        .stderr(slave);
    // Safety: both calls are safe between fork and exec.
    unsafe {
        c.pre_exec(|| {
            libc::signal(libc::SIGHUP, libc::SIG_DFL);
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        })
    };
    Ok((c.spawn()?, master))
}

fn winsize(cols: u16, rows: u16) -> libc::winsize {
    libc::winsize {
        ws_col: cols.max(20),
        ws_row: rows.max(5),
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

fn set_size(fd: RawFd, cols: u16, rows: u16) {
    let size = winsize(cols, rows);
    // Safety: `size` lives through the call.
    unsafe { libc::ioctl(fd, libc::TIOCSWINSZ as _, &size) };
}

/// End a terminal's process group: HUP, and KILL for what is left after 3 s.
fn end_group(mut child: Child) {
    let group = -(child.id() as i32);
    // Safety: signals to a group we made.
    unsafe { libc::kill(group, libc::SIGHUP) };
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(3) {
        let _ = child.try_wait();
        // Safety: signal 0 only asks whether the group exists.
        if unsafe { libc::kill(group, 0) } != 0 {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    // Safety: as above.
    unsafe { libc::kill(group, libc::SIGKILL) };
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host on a free port, stepped by the test, and one link to it.
    struct Pair {
        host: Host,
        link: Option<(TcpStream, Decoder)>,
        got: Vec<Frame>,
    }

    impl Pair {
        fn new() -> Self {
            let host = Host::new(TcpListener::bind("127.0.0.1:0").unwrap(), None).unwrap();
            Self {
                host,
                link: None,
                got: Vec::new(),
            }
        }

        fn connect(&mut self, out_from: u64) -> HostHello {
            let s = TcpStream::connect(self.host.listener.local_addr().unwrap()).unwrap();
            s.set_nonblocking(true).unwrap();
            self.link = Some((s, Decoder::new(From::Host)));
            self.got.clear();
            self.send(Frame::LinkHello(LinkHello {
                out_from,
                cols: 80,
                rows: 24,
                ..Default::default()
            }));
            self.until(|got| {
                got.iter().find_map(|f| match f {
                    Frame::HostHello(h) => Some(h.clone()),
                    _ => None,
                })
            })
        }

        fn send(&mut self, f: Frame) {
            let (s, _) = self.link.as_mut().unwrap();
            s.write_all(&f.encode()).unwrap();
        }

        fn start(&mut self, run: &str, script: &str) {
            self.send(Frame::Start(Start {
                run: run.into(),
                script: script.into(),
                cwd: "/".into(),
                cols: 80,
                rows: 24,
                ..Default::default()
            }));
        }

        fn step(&mut self) {
            self.host.step(Duration::from_millis(5));
            if let Some((s, d)) = &mut self.link {
                let mut buf = [0; 65536];
                while let Ok(n) = s.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    d.buf.extend(&buf[..n]);
                }
                while let Some(f) = d.next().unwrap() {
                    self.got.push(f);
                }
            }
        }

        fn until<T>(&mut self, f: impl Fn(&[Frame]) -> Option<T>) -> T {
            let end = Instant::now() + Duration::from_secs(10);
            loop {
                if let Some(v) = f(&self.got) {
                    return v;
                }
                assert!(Instant::now() < end, "{:?}", self.got);
                self.step();
            }
        }

        /// Wait until the output received holds `text`.
        fn shows(&mut self, text: &str) {
            self.until(|got| output(got).contains(text).then_some(()));
        }
    }

    impl Drop for Pair {
        fn drop(&mut self) {
            if let Some(a) = self.host.agent.take() {
                end_group(a.child);
            }
        }
    }

    fn output(got: &[Frame]) -> String {
        let bytes: Vec<u8> = got
            .iter()
            .filter_map(|f| match f {
                Frame::Output(_, b) => Some(b.clone()),
                _ => None,
            })
            .flatten()
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    #[test]
    fn only_calls_for_the_main_machine_are_forwarded() {
        for c in [
            "ask-hook",
            "agent-env",
            "unstarted",
            "remote-claim",
            "remote-status",
        ] {
            assert!(runs_in_box(Some(c)), "{c}");
        }
        for c in [None, Some("task"), Some("project"), Some("spawn")] {
            assert!(!runs_in_box(c), "{c:?}");
        }
        // Here nothing is.
        assert!(!must_forward(Some("task")));
    }

    #[test]
    fn the_agent_outlives_its_link() {
        let mut p = Pair::new();
        assert_eq!(p.connect(0).run, None);
        p.start(
            "a",
            "printf 'one\\n'; read -r x; printf \"got $x\\n\"; exec cat",
        );
        p.shows("one");
        p.link = None;
        for _ in 0..20 {
            p.step();
        }
        // A new link gets what was shown, and types.
        let h = p.connect(0);
        assert_eq!((h.run.as_deref(), h.out_from), (Some("a"), 0));
        assert!(h.out_to >= 4);
        p.shows("one");
        p.send(Frame::Input(h.in_from, b"abc\n".to_vec()));
        p.shows("got abc");
        // One that has seen it continues after it.
        let end = p.host.ring.end();
        let h = p.connect(end);
        assert_eq!((h.out_from, h.in_from), (end, 4));
        p.send(Frame::Input(4, b"more\n".to_vec()));
        p.shows("more");
        assert!(!output(&p.got).contains("one"));
    }

    #[test]
    fn input_goes_on_after_an_agent_that_did_not_read() {
        let mut p = Pair::new();
        p.connect(0);
        p.start("a", "stty raw -echo; echo ready; exec sleep 60");
        p.shows("ready");
        // More than its terminal holds.
        let much = vec![b'x'; 300_000];
        for (n, part) in much.chunks(CHUNK).enumerate() {
            p.send(Frame::Input((n * CHUNK) as u64, part.to_vec()));
        }
        let all = much.len() as u64;
        for _ in 0..500 {
            p.step();
            if p.host.in_next() == all {
                break;
            }
        }
        assert!(p.host.in_from < all && p.host.in_next() == all);
        p.start("b", "stty -echo; echo other; read -r x; echo \"got $x\"");
        p.shows("other");
        p.send(Frame::Input(all, b"hi\n".to_vec()));
        p.shows("got hi");
        // Typed while there is no agent, and then to another.
        p.until(|got| {
            got.iter()
                .any(|f| matches!(f, Frame::Exit(_)))
                .then_some(())
        });
        p.send(Frame::Input(all + 3, b"lost\n".to_vec()));
        p.start("c", "stty -echo; echo third; read -r x; echo \"has $x\"");
        p.shows("third");
        p.send(Frame::Input(all + 8, b"it\n".to_vec()));
        p.shows("has it");
    }

    #[test]
    fn input_sent_twice_is_typed_once() {
        let mut p = Pair::new();
        p.connect(0);
        p.start("a", "stty -echo; echo ready; exec cat");
        p.shows("ready");
        p.send(Frame::Input(0, b"abc".to_vec()));
        p.send(Frame::Input(0, b"abcdef".to_vec()));
        p.send(Frame::Input(3, b"def\n".to_vec()));
        // Past the end: something is missing, so it is not typed.
        p.send(Frame::Input(50, b"zzz\n".to_vec()));
        p.shows("abcdef");
        p.until(|got| got.contains(&Frame::InputAck(7)).then_some(()));
        assert!(!output(&p.got).contains("abcabc") && !output(&p.got).contains("zzz"));
    }

    #[test]
    fn another_run_replaces_the_agent() {
        let mut p = Pair::new();
        p.connect(0);
        p.start("a", "trap '' HUP; echo first; sleep 60 & wait; sleep 60");
        p.shows("first");
        let old = p.host.agent.as_ref().unwrap().child.id();
        p.start("a", "echo not run");
        p.start("b", "echo second; exec cat");
        p.shows("second");
        assert!(!output(&p.got).contains("not run"));
        assert!(!is_under(old, old) || session::pid_start(old).is_none());
        // A link that connects now does not get the first one's screen.
        let h = p.connect(0);
        assert_eq!(h.run.as_deref(), Some("b"));
        p.shows("second");
        assert!(!output(&p.got).contains("first"));
    }

    #[test]
    fn a_status_measured_before_the_hello_is_sent_after_it() {
        let mut p = Pair::new();
        let s = TcpStream::connect(p.host.listener.local_addr().unwrap()).unwrap();
        s.set_nonblocking(true).unwrap();
        p.link = Some((s, Decoder::new(From::Host)));
        while p.host.link.is_none() {
            p.step();
        }
        p.host.measure();
        let started = Instant::now();
        p.send(Frame::LinkHello(LinkHello::default()));
        p.until(|got| {
            got.iter()
                .any(|f| matches!(f, Frame::Status(_)))
                .then_some(())
        });
        // With the hello, not once something changes.
        assert!(started.elapsed() < STATUS_EVERY / 2);
    }

    #[test]
    fn an_agent_that_ends_is_reported() {
        let mut p = Pair::new();
        p.connect(0);
        p.start("a", "echo bye");
        p.until(|got| {
            got.iter()
                .any(|f| matches!(f, Frame::Exit(_)))
                .then_some(())
        });
        assert!(output(&p.got).contains("bye"));
        assert_eq!(p.connect(0).run, None);
    }

    #[test]
    fn the_ring_keeps_the_newest() {
        let mut r = Ring::default();
        r.push(&vec![1; RING]);
        r.push(b"abc");
        assert_eq!((r.start, r.end()), (3, RING as u64 + 3));
        assert_eq!(r.read(0, 1), (3, vec![1]));
        assert_eq!(r.read(RING as u64, 9), (RING as u64, b"abc".to_vec()));
        assert_eq!(r.read(u64::MAX, 9), (r.end(), vec![]));
        r.clear();
        assert_eq!(r.start, r.end());
    }

    #[test]
    fn documents_have_their_place() {
        let at = |key: &str| doc_path_in("own", key);
        let file = |task: &str| Some(paths::task_dir(task).join("a.md"));
        assert_eq!(at("doc/a.md"), file("own"));
        assert_eq!(at("brief/parent/a.md"), file("parent"));
        for bad in [
            "brief/own/a.md",
            "doc/.a",
            "brief/../a.md",
            "brief/parent/..",
            "brief/a.md",
            "push/a.md",
        ] {
            assert_eq!(at(bad), None, "{bad}");
        }
        assert_eq!(doc_path_in("..", "doc/a.md"), None);
    }

    #[test]
    fn a_brief_gets_its_whole_path() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            with_whole_brief(args(&["task", "--brief", "a.md"]), Path::new("/d")),
            args(&["task", "--brief", "/d/a.md"])
        );
        assert_eq!(
            with_whole_brief(args(&["--brief", "/x/a.md", "b"]), Path::new("/d")),
            args(&["--brief", "/x/a.md", "b"])
        );
    }

    #[test]
    fn little_changes_of_load_are_one_value() {
        assert_eq!(
            [0.4, 3.0, 24.0, 26.0, 390.0].map(rounded),
            [0, 5, 25, 100, 100]
        );
    }
}
