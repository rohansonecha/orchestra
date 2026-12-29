// handover.rs — `orchestra serve` and `orchestra watch` move to a new build
// by themselves: when their program file is replaced, and the new one passes
// `orchestra check-build`, they exec it. The process stays the same, so it
// does not matter how it was started, and `serve` keeps its ports open.
//
// Each records itself in ~/.orchestra/services/, where `orchestra upgrade`
// reads which build it runs and why it did not switch.

use std::net::TcpListener;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::{paths, proc, repo, session};

/// The new build's check may take this long.
const CHECK_TIME: Duration = Duration::from_secs(30);
/// How long `orchestra upgrade` waits: until a check that hangs is refused.
/// The watcher looks every 5 s, before and after the check.
pub const REPORT_TIME: Duration = Duration::from_secs(45);
/// After a build was refused, it is checked again.
const RETRY: Duration = Duration::from_secs(60);
/// Work that takes longer hangs, and a switch no longer waits for it.
pub const WORK_TIME: Duration = Duration::from_secs(600);
/// A connection that has not sent its request.
const UNUSED_TIME: Duration = Duration::from_secs(1);
/// A request to a space that began when the new build was ready already.
const LATE_TIME: Duration = Duration::from_secs(2);
/// The listeners passed on: "<pid> <fd> <fd> ...", the server's own first.
const LISTENERS: &str = "ORCHESTRA_HANDOVER";

// ---------------------------------------------------------------------------
// Work that a switch waits for
// ---------------------------------------------------------------------------

/// What a switch waits for. `Connection` is one to the server's own port,
/// `Gate` one to the port of a space.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Sending,
    Connection,
    Gate,
}

struct Entry {
    id: u64,
    kind: Kind,
    began: Instant,
    until: Instant,
}

impl Entry {
    /// Whether it holds a switch up at `now`, to a build ready since `ready`.
    /// A space's page may ask again and again and wait long for each answer,
    /// so what began after the build was ready counts shortly.
    fn counts(&self, now: Instant, ready: Option<Instant>) -> bool {
        let late = self.kind == Kind::Gate && ready.is_some_and(|ready| self.began > ready);
        now < self.until && !(late && now >= self.began + LATE_TIME)
    }
}

static WORK: Mutex<Vec<Entry>> = Mutex::new(Vec::new());

fn all_work() -> MutexGuard<'static, Vec<Entry>> {
    WORK.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Holds a switch up while it lives. Take it before the thread that does the
/// work starts, and move it there.
pub struct Work(u64);

fn begin(kind: Kind, limit: Duration) -> Work {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let (id, began) = (NEXT.fetch_add(1, Ordering::Relaxed), Instant::now());
    all_work().push(Entry {
        id,
        kind,
        began,
        until: began + limit,
    });
    Work(id)
}

/// A message, a notice, a title or a switch of agent or model.
pub fn work() -> Work {
    begin(Kind::Sending, WORK_TIME)
}

/// A connection to the server. It counts only shortly until `Work::asked`:
/// a browser opens some ahead of time and sends nothing.
pub fn connection() -> Work {
    begin(Kind::Connection, UNUSED_TIME)
}

/// As `connection`, to the port of a space.
pub fn gate_connection() -> Work {
    begin(Kind::Gate, UNUSED_TIME)
}

impl Work {
    fn entry(&self, change: impl FnOnce(&mut Entry)) {
        if let Some(entry) = all_work().iter_mut().find(|e| e.id == self.0) {
            change(entry);
        }
    }

    /// Its request has come: it counts from now on, for `limit` at most.
    pub fn asked(&self, limit: Duration) {
        self.entry(|e| {
            e.began = Instant::now();
            e.until = e.began + limit;
        });
    }

    /// It counts for `limit` at most since it began.
    pub fn at_most(&self, limit: Duration) {
        self.entry(|e| e.until = e.until.min(e.began + limit));
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        all_work().retain(|e| e.id != self.0);
    }
}

/// Whether work holds up a switch to a build that is ready since `ready`.
pub fn busy(ready: Option<Instant>) -> bool {
    let now = Instant::now();
    all_work().iter().any(|e| e.counts(now, ready))
}

/// Whether nothing but connections to the server holds that switch up, so
/// that taking no new ones for a while helps.
pub fn only_connections(ready: Option<Instant>) -> bool {
    only_connections_in(&all_work(), Instant::now(), ready)
}

fn only_connections_in(all: &[Entry], now: Instant, ready: Option<Instant>) -> bool {
    all.iter()
        .filter(|e| e.counts(now, ready))
        .all(|e| e.kind == Kind::Connection)
}

// ---------------------------------------------------------------------------
// The record
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Refused {
    build: String,
    why: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Record {
    /// "serve" or "watch".
    kind: String,
    pid: u32,
    /// `session::pid_start`; empty where it is not known (macOS).
    start: String,
    exe: PathBuf,
    /// `build_of` the program that runs.
    build: String,
    /// The last build that it did not switch to.
    refused: Option<Refused>,
}

/// A build, by the time its file was written; None while there is no file.
fn build_of(exe: &Path) -> Option<String> {
    let at = std::fs::metadata(exe).ok()?.modified().ok()?;
    Some(at.duration_since(UNIX_EPOCH).ok()?.as_nanos().to_string())
}

fn dir() -> PathBuf {
    paths::state_dir().join("services")
}

impl Record {
    fn file(&self, dir: &Path) -> PathBuf {
        dir.join(format!("{}-{}.json", self.kind, self.pid))
    }

    fn save(&self, dir: &Path) {
        let file = self.file(dir);
        let tmp = file.with_extension("tmp");
        let saved = std::fs::create_dir_all(dir)
            .and_then(|()| std::fs::write(&tmp, serde_json::to_vec(self)?))
            .and_then(|()| std::fs::rename(&tmp, &file));
        if let Err(e) = saved {
            eprintln!("{}: {e}", file.display());
        }
    }

    fn runs(&self) -> bool {
        if self.start.is_empty() {
            return unsafe { libc::kill(self.pid as i32, 0) } == 0;
        }
        session::pid_alive(self.pid, &self.start)
    }
}

/// The records in `dir` of processes that run; the others are removed.
fn records(dir: &Path) -> Vec<Record> {
    let files = std::fs::read_dir(dir).into_iter().flatten().flatten();
    let mut all: Vec<Record> = files
        .filter(|f| f.path().extension().is_some_and(|e| e == "json"))
        .filter_map(|f| {
            let record: Record = serde_json::from_slice(&std::fs::read(f.path()).ok()?).ok()?;
            if !record.runs() {
                let _ = std::fs::remove_file(f.path());
                return None;
            }
            Some(record)
        })
        .collect();
    all.sort_by(|a, b| (&a.kind, a.pid).cmp(&(&b.kind, b.pid)));
    all
}

// ---------------------------------------------------------------------------
// The switch
// ---------------------------------------------------------------------------

/// This process, as one that switches to a new build.
pub struct Service {
    record: Record,
    dir: PathBuf,
    looked: Option<Instant>,
    /// The build being checked, and where its result comes.
    checking: Option<(String, mpsc::Receiver<Result<(), String>>)>,
    /// The build that passed, and when.
    ready: Option<(String, Instant)>,
    retry_at: Option<Instant>,
}

impl Service {
    /// Call it first thing: a build made later must be seen as new.
    pub fn start(kind: &str) -> std::io::Result<Service> {
        let exe = std::env::current_exe()?;
        // On macOS it can be a link, and `report` compares it.
        let exe = exe.canonicalize().unwrap_or(exe);
        Ok(Service::of(kind, exe, dir()))
    }

    fn of(kind: &str, exe: PathBuf, dir: PathBuf) -> Service {
        let pid = std::process::id();
        let record = Record {
            kind: kind.into(),
            pid,
            start: session::pid_start(pid).unwrap_or_default(),
            build: build_of(&exe).unwrap_or_default(),
            exe,
            refused: None,
        };
        records(&dir); // removes the ones left behind
        record.save(&dir);
        Service {
            record,
            dir,
            looked: None,
            checking: None,
            ready: None,
            retry_at: None,
        }
    }

    /// Whether a new build is there and passed its check. Does not wait: the
    /// check runs on a thread, and the file is looked at once a second.
    pub fn poll(&mut self) -> bool {
        if let Some((build, result)) = &self.checking {
            match result.try_recv() {
                Err(mpsc::TryRecvError::Empty) => return false,
                Ok(Ok(())) => self.ready = Some((build.clone(), Instant::now())),
                Ok(Err(why)) => self.refuse(build.clone(), why),
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.refuse(build.clone(), "its check crashed".into())
                }
            }
            self.checking = None;
        }
        if self
            .looked
            .is_some_and(|at| at.elapsed() < Duration::from_secs(1))
        {
            return self.ready.is_some();
        }
        self.looked = Some(Instant::now());
        // No file: it is being replaced right now.
        let Some(build) = build_of(&self.record.exe) else {
            self.ready = None;
            return false;
        };
        if build == self.record.build {
            self.ready = None;
            return false;
        }
        if self.ready.as_ref().is_some_and(|(b, _)| *b == build) {
            return true;
        }
        self.ready = None;
        let refused = self
            .record
            .refused
            .as_ref()
            .is_some_and(|r| r.build == build);
        if refused && self.retry_at.is_some_and(|at| Instant::now() < at) {
            return false;
        }
        let (tell, result) = mpsc::channel();
        let exe = self.record.exe.clone();
        std::thread::spawn(move || tell.send(check(&exe)));
        self.checking = Some((build, result));
        false
    }

    /// Since when the new build is ready; None while there is none.
    pub fn ready_since(&self) -> Option<Instant> {
        self.ready.as_ref().map(|(_, at)| *at)
    }

    fn refuse(&mut self, build: String, why: String) {
        eprintln!("not switched to the new build: {why}");
        crate::watch::log(&format!(
            "orchestra {} (pid {}) not switched to the new build: {why}",
            self.record.kind, self.record.pid
        ));
        self.record.refused = Some(Refused { build, why });
        self.record.save(&self.dir);
        self.retry_at = Some(Instant::now() + RETRY);
    }

    /// Become the new build, with the same arguments, and pass `listeners` on.
    /// Returns only when that failed; the old build then goes on.
    pub fn exec(&mut self, listeners: &[RawFd]) {
        let mut cmd = Command::new(&self.record.exe);
        cmd.args(std::env::args_os().skip(1));
        // The new build reads the env file again.
        for name in repo::set_from_file() {
            cmd.env_remove(name);
        }
        if !listeners.is_empty() {
            let fds: Vec<String> = listeners.iter().map(RawFd::to_string).collect();
            cmd.env(
                LISTENERS,
                format!("{} {}", std::process::id(), fds.join(" ")),
            );
        }
        let pass = listeners.to_vec();
        // Runs right before the exec, so that hardly any other child can
        // inherit a listener and keep the port taken.
        unsafe {
            cmd.pre_exec(move || {
                pass.iter().for_each(|fd| close_on_exec(*fd, false));
                Ok(())
            });
        }
        let e = cmd.exec();
        listeners.iter().for_each(|fd| close_on_exec(*fd, true));
        // `exec` set it back to its default, which ends the process when a
        // client closes its connection.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
        let build = self.ready.take().map_or_else(String::new, |(b, _)| b);
        self.refuse(build, format!("it did not start: {e}"));
    }
}

fn close_on_exec(fd: RawFd, on: bool) {
    unsafe { libc::fcntl(fd, libc::F_SETFD, if on { libc::FD_CLOEXEC } else { 0 }) };
}

/// Whether the build at `exe` works: `orchestra check-build` says "ok".
fn check(exe: &Path) -> Result<(), String> {
    let out = proc::output_within(Command::new(exe).arg("check-build"), CHECK_TIME)
        .map_err(|e| format!("its check did not run: {e}"))?;
    if out.status.success() && out.stdout.trim_ascii() == b"ok" {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&out.stderr);
    let last = said.lines().rev().find(|l| !l.trim().is_empty());
    Err(format!(
        "its check failed: {}",
        last.unwrap_or("it said nothing").trim()
    ))
}

/// `orchestra check-build`, run by the old build on the new one.
pub fn check_build() -> Result<(), String> {
    crate::db::Db::open_default()?;
    println!("ok");
    Ok(())
}

/// The listeners that the build before passed on, the server's own first.
/// Call it before any thread or child starts.
pub fn listeners() -> Vec<TcpListener> {
    let passed = std::env::var(LISTENERS).unwrap_or_default();
    std::env::remove_var(LISTENERS);
    let mut words = passed.split(' ');
    // Of another process: inherited from it with its environment.
    if words.next() != Some(&std::process::id().to_string()) {
        return Vec::new();
    }
    words
        .filter_map(|fd| fd.parse::<RawFd>().ok())
        .map(|fd| {
            close_on_exec(fd, true);
            unsafe { TcpListener::from_raw_fd(fd) }
        })
        .collect()
}

pub fn fd_of(listener: &TcpListener) -> RawFd {
    listener.as_raw_fd()
}

// ---------------------------------------------------------------------------
// orchestra upgrade
// ---------------------------------------------------------------------------

/// Wait up to `limit` until every service that runs `binary` runs its present
/// build. Returns a line for each service, and whether all is well.
pub fn report(binary: &Path, limit: Duration) -> (Vec<String>, bool) {
    report_in(&dir(), binary, limit)
}

fn report_in(dir: &Path, binary: &Path, limit: Duration) -> (Vec<String>, bool) {
    let binary = binary.canonicalize().unwrap_or_else(|_| binary.into());
    let Some(build) = build_of(&binary) else {
        return (vec![format!("There is no {}.", binary.display())], false);
    };
    let end = Instant::now() + limit;
    let (mut said, mut well) = (Vec::new(), true);
    for first in records(dir) {
        let name = format!("orchestra {} (pid {})", first.kind, first.pid);
        if first.exe != binary {
            said.push(format!(
                "{name} runs {}, not this install: left alone.",
                first.exe.display()
            ));
            continue;
        }
        loop {
            let now = records(dir)
                .into_iter()
                .find(|r| (r.pid, &r.start, &r.kind) == (first.pid, &first.start, &first.kind));
            let Some(now) = now else {
                well = false;
                said.push(format!("{name} has stopped. Start it again."));
                break;
            };
            if now.build == build {
                said.push(format!("{name} runs the new build."));
                break;
            }
            if let Some(refused) = now.refused.filter(|r| r.build == build) {
                well = false;
                said.push(format!(
                    "{name} still runs the old build: {}. It tries again every minute.",
                    refused.why
                ));
                break;
            }
            if Instant::now() >= end {
                said.push(format!(
                    "{name} still works on something. It switches to the new build by itself when that is done."
                ));
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    (said, well)
}

/// Whether a `serve` recorded itself.
pub fn serve_recorded() -> bool {
    records(&dir()).iter().any(|r| r.kind == "serve")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::SystemTime;

    /// A program at `<dir>/orchestra`, put there with a rename, whose file
    /// is `age` seconds newer than the time now.
    fn build(dir: &Path, script: &str, age: u64) -> PathBuf {
        let (new, exe) = (dir.join("new"), dir.join("orchestra"));
        std::fs::write(&new, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755)).unwrap();
        let file = std::fs::File::open(&new).unwrap();
        file.set_modified(SystemTime::now() + Duration::from_secs(age))
            .unwrap();
        std::fs::rename(&new, &exe).unwrap();
        exe
    }

    fn poll_now(service: &mut Service) -> bool {
        service.looked = None;
        service.poll()
    }

    /// Polls until a new build is ready or refused.
    fn polled(service: &mut Service) -> bool {
        for _ in 0..200 {
            if poll_now(service) {
                return true;
            }
            if service.record.refused.is_some() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    #[test]
    fn a_new_build_that_works_is_ready() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = build(tmp.path(), "echo ok", 0);
        let old = std::fs::metadata(&exe).unwrap().modified().unwrap();
        let mut service = Service::of("serve", exe.clone(), tmp.path().join("services"));
        assert!(!poll_now(&mut service));
        assert!(service.checking.is_none());
        build(tmp.path(), "echo ok", 5);
        assert!(polled(&mut service));
        std::fs::File::open(&exe)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(!poll_now(&mut service));
    }

    #[test]
    fn a_broken_build_is_refused_and_says_why() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("services");
        let exe = build(tmp.path(), "echo ok", 0);
        let mut service = Service::of("serve", exe, dir.clone());
        build(tmp.path(), "echo broken >&2; exit 1", 5);
        assert!(!polled(&mut service));
        let why = |r: &Record| r.refused.as_ref().map(|r| r.why.clone());
        let broken = Some("its check failed: broken".to_string());
        assert_eq!(why(&service.record), broken);
        assert_eq!(records(&dir).iter().map(why).collect::<Vec<_>>(), [broken]);
        // `polled` stops at a refusal: look past the one above.
        build(tmp.path(), "echo ok", 10);
        service.record.refused = None;
        assert!(polled(&mut service));
    }

    #[test]
    fn a_missing_file_is_no_new_build() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = build(tmp.path(), "echo ok", 0);
        let mut service = Service::of("serve", exe.clone(), tmp.path().join("services"));
        std::fs::remove_file(exe).unwrap();
        assert!(!poll_now(&mut service));
        assert!(service.checking.is_none());
        assert_eq!(service.record.refused, None);
    }

    /// Other tests of the crate take work at the same time, so this looks for
    /// its own.
    #[test]
    fn work_holds_a_switch_up_until_it_ends() {
        let counts = |work: &Work, after: u64| {
            let at = Instant::now() + Duration::from_secs(after);
            let all = all_work();
            all.iter().any(|e| e.id == work.0 && e.counts(at, None))
        };
        let work = work();
        assert!(busy(None));
        assert!(counts(&work, 590) && !counts(&work, 601));
        let id = work.0;
        drop(work);
        assert!(!all_work().iter().any(|e| e.id == id));

        let unused = connection();
        assert!(counts(&unused, 0) && !counts(&unused, 1));
        unused.asked(WORK_TIME);
        assert!(counts(&unused, 590) && !counts(&unused, 601));
        unused.at_most(Duration::from_secs(2));
        assert!(counts(&unused, 1) && !counts(&unused, 2));
    }

    #[test]
    fn a_late_request_to_a_space_counts_shortly() {
        let ready = Instant::now();
        let secs = Duration::from_secs;
        let entry = |kind, began: Instant| Entry {
            id: 0,
            kind,
            began,
            until: began + secs(60),
        };
        let (before, after) = (ready - secs(1), ready + secs(1));
        assert!(entry(Kind::Gate, before).counts(ready + secs(50), Some(ready)));
        assert!(entry(Kind::Gate, after).counts(ready + secs(2), Some(ready)));
        assert!(!entry(Kind::Gate, after).counts(ready + secs(3), Some(ready)));
        assert!(entry(Kind::Connection, after).counts(ready + secs(50), Some(ready)));
        assert!(!entry(Kind::Connection, after).counts(ready + secs(61), Some(ready)));
    }

    #[test]
    fn new_connections_wait_only_for_other_connections() {
        let now = Instant::now();
        let entry = |kind, secs| Entry {
            id: 0,
            kind,
            began: now,
            until: now + Duration::from_secs(secs),
        };
        let only = |all: &[Entry]| only_connections_in(all, now, Some(now));
        assert!(only(&[entry(Kind::Connection, 9)]));
        for kind in [Kind::Sending, Kind::Gate] {
            assert!(!only(&[entry(Kind::Connection, 9), entry(kind, 9)]));
            assert!(only(&[entry(Kind::Connection, 9), entry(kind, 0)]));
        }
    }

    #[test]
    fn the_upgrade_outwaits_a_check_that_hangs() {
        assert!(REPORT_TIME >= CHECK_TIME + Duration::from_secs(10));
    }

    #[test]
    fn the_report_tells_each_service_apart() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("services");
        let exe = build(tmp.path(), "echo ok", 0).canonicalize().unwrap();
        let build = build_of(&exe).unwrap();
        let pid = std::process::id();
        let record = |kind: &str| Record {
            kind: kind.into(),
            pid,
            start: session::pid_start(pid).unwrap_or_default(),
            exe: exe.clone(),
            build: "old".into(),
            refused: None,
        };
        let new = Record {
            build: build.clone(),
            ..record("a")
        };
        let refused = Record {
            refused: Some(Refused {
                build,
                why: "its check failed: broken".into(),
            }),
            ..record("b")
        };
        let other = Record {
            exe: "/other/orchestra".into(),
            ..record("d")
        };
        for r in [&new, &refused, &record("c"), &other] {
            r.save(&dir);
        }
        let mut said = vec![
            format!("orchestra a (pid {pid}) runs the new build."),
            format!("orchestra b (pid {pid}) still runs the old build: its check failed: broken. It tries again every minute."),
            format!("orchestra c (pid {pid}) still works on something. It switches to the new build by itself when that is done."),
            format!("orchestra d (pid {pid}) runs /other/orchestra, not this install: left alone."),
        ];
        let report = || report_in(&dir, &exe, Duration::ZERO);
        assert_eq!(report(), (said.clone(), false));
        std::fs::remove_file(refused.file(&dir)).unwrap();
        said.remove(1);
        assert_eq!(report(), (said.clone(), true));

        let gone = Record {
            start: "1".into(),
            ..record("e")
        };
        gone.save(&dir);
        assert_eq!(report(), (said, true));
        assert!(!gone.file(&dir).exists());
    }
}
