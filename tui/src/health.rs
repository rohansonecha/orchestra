// health.rs — a status file per running orchestra, for diagnosing freezes.
//
// The main loop records what it is doing and when it last finished a pass
// and received a key. A background thread writes that to
// ~/.orchestra/logs/<pid>.status every 2 seconds, and appends a line to
// ~/.orchestra/logs/hangs.log when the loop has not come round for 3 seconds
// (other than while a session is open). If orchestra stops responding,
// those files say whether the loop is stuck, where, and whether keys still
// arrive.
//
// Each frame is also timed, from the input that started it to the end of
// its draw (FrameTimer). A frame of SLOW_FRAME_MS or more appends a
// "slow frame:" entry to hangs.log with the time of each step. With
// ORCHESTRA_FRAME_LOG=<file>, every frame's timing is appended to <file>.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::paths;

pub const IDLE: usize = 0;
pub const REFRESH: usize = 1;
pub const ACTIVITY: usize = 2;
pub const DRAW: usize = 3;
pub const KEY: usize = 4;
pub const ATTACHED: usize = 5;
const PHASES: [&str; 6] = [
    "waiting for input",
    "refreshing sessions",
    "refreshing activity",
    "drawing",
    "handling a key",
    "in a session",
];

static PHASE: AtomicUsize = AtomicUsize::new(IDLE);
static PHASE_SINCE: AtomicU64 = AtomicU64::new(0);
static LOOP_AT: AtomicU64 = AtomicU64::new(0);
static KEY_AT: AtomicU64 = AtomicU64::new(0);
static KEYS: AtomicU64 = AtomicU64::new(0);
static LAST_KEY: Mutex<String> = Mutex::new(String::new());
static VIEW: Mutex<String> = Mutex::new(String::new());

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn phase(p: usize) {
    PHASE.store(p, Ordering::Relaxed);
    PHASE_SINCE.store(now_ms(), Ordering::Relaxed);
}

/// For the panic hook: on any thread but `ui`, append the panic `text` to
/// `<logs>/panics.log` and return true. False on `ui`, whose panic ends
/// orchestra.
pub fn log_thread_panic(ui: std::thread::ThreadId, logs: &std::path::Path, text: &str) -> bool {
    if std::thread::current().id() == ui {
        return false;
    }
    let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    crate::session::append_log(logs, "panics.log", &format!("{now} {text}"));
    true
}

/// One pass of the main loop finished; `view` describes what is shown.
pub fn loop_done(view: String) {
    LOOP_AT.store(now_ms(), Ordering::Relaxed);
    if let Ok(mut v) = VIEW.lock() {
        *v = view;
    }
}

pub fn key(desc: String) {
    KEY_AT.store(now_ms(), Ordering::Relaxed);
    KEYS.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut k) = LAST_KEY.lock() {
        *k = desc;
    }
}

fn status_path() -> std::path::PathBuf {
    paths::state_dir()
        .join("logs")
        .join(format!("{}.status", std::process::id()))
}

pub fn start() {
    let now = now_ms();
    LOOP_AT.store(now, Ordering::Relaxed);
    PHASE_SINCE.store(now, Ordering::Relaxed);
    let _ = std::fs::create_dir_all(paths::state_dir().join("logs"));
    std::thread::spawn(|| {
        let mut reported_stall = false;
        loop {
            std::thread::sleep(std::time::Duration::from_secs(2));
            let now = now_ms();
            let ago = |t: u64| {
                if t == 0 {
                    "never".to_string()
                } else {
                    format!("{} ms ago", now.saturating_sub(t))
                }
            };
            let phase = PHASE.load(Ordering::Relaxed);
            let loop_at = LOOP_AT.load(Ordering::Relaxed);
            let text = format!(
                "pid: {}\ntty: {}\nphase: {} (for {} ms)\nlast loop pass: {}\nlast key: {} ({} keys so far, last {})\nview: {}\n",
                std::process::id(),
                std::fs::read_link("/proc/self/fd/0").map(|p| p.display().to_string()).unwrap_or_default(),
                PHASES[phase],
                now.saturating_sub(PHASE_SINCE.load(Ordering::Relaxed)),
                ago(loop_at),
                ago(KEY_AT.load(Ordering::Relaxed)),
                KEYS.load(Ordering::Relaxed),
                LAST_KEY.lock().map(|k| k.clone()).unwrap_or_default(),
                VIEW.lock().map(|v| v.clone()).unwrap_or_default(),
            );
            let _ = std::fs::write(status_path(), &text);
            let stalled = phase != ATTACHED && now.saturating_sub(loop_at) > 3000;
            if stalled && !reported_stall {
                use std::io::Write;
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(paths::state_dir().join("logs").join("hangs.log"))
                {
                    let when = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
                    let _ = writeln!(f, "--- {when}\n{text}");
                }
            }
            reported_stall = stalled;
        }
    });
}

/// Remove this process's status file (on quit).
pub fn stop() {
    let _ = std::fs::remove_file(status_path());
}

/// Frames slower than this are logged to hangs.log with a per-step
/// breakdown.
pub const SLOW_FRAME_MS: u128 = 100;

/// Times the steps of one main-loop pass. `mark` ends the current step;
/// `finish` logs the pass to hangs.log when it took `SLOW_FRAME_MS` or
/// more (at most one line every 10 seconds), so slow frames show which
/// step was slow.
pub struct FrameTimer {
    start: std::time::Instant,
    last: std::time::Instant,
    steps: Vec<(&'static str, u128)>,
}

static LAST_SLOW_LOG: AtomicU64 = AtomicU64::new(0);
static PROFILE: Mutex<Vec<(&'static str, u128)>> = Mutex::new(Vec::new());

impl Default for FrameTimer {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameTimer {
    pub fn new() -> Self {
        let now = std::time::Instant::now();
        if let Ok(mut p) = PROFILE.lock() {
            p.clear();
        }
        FrameTimer {
            start: now,
            last: now,
            steps: Vec::new(),
        }
    }

    pub fn mark(&mut self, step: &'static str) {
        let now = std::time::Instant::now();
        self.steps.push((step, (now - self.last).as_micros()));
        self.last = now;
    }

    /// Total time so far, in milliseconds.
    pub fn total_ms(&self) -> u128 {
        self.start.elapsed().as_millis()
    }

    /// One line: "total 123 ms: refresh 1.2, draw 120.0 (inside draw:
    /// render 118.0)", in ms; steps under 0.1 ms are left out.
    pub fn summary(&self) -> String {
        let fmt = |v: &[(&str, u128)]| {
            v.iter()
                .filter(|(_, us)| *us >= 100)
                .map(|(s, us)| format!("{s} {:.1}", *us as f64 / 1000.0))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let inner = PROFILE.lock().map(|p| fmt(&p)).unwrap_or_default();
        let mut s = format!("total {} ms: {}", self.total_ms(), fmt(&self.steps));
        if !inner.is_empty() {
            s.push_str(&format!(" (steps: {inner})"));
        }
        s
    }

    pub fn finish(&self, view: &str) {
        if self.total_ms() < SLOW_FRAME_MS {
            return;
        }
        let now = now_ms();
        if now.saturating_sub(LAST_SLOW_LOG.load(Ordering::Relaxed)) < 10_000 {
            return;
        }
        LAST_SLOW_LOG.store(now, Ordering::Relaxed);
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(paths::state_dir().join("logs").join("hangs.log"))
        {
            let when = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
            let _ = writeln!(
                f,
                "--- {when}\npid: {}\nslow frame: {}\nview: {view}\n",
                std::process::id(),
                self.summary()
            );
        }
    }
}

/// Record a step inside the draw (render code has no FrameTimer at hand).
pub fn profile(step: &'static str, since: std::time::Instant) {
    if let Ok(mut p) = PROFILE.lock() {
        p.push((step, since.elapsed().as_micros()));
    }
}

/// Run `f`, recording how long it took as `step` (see `profile`).
pub fn timed<T>(step: &'static str, f: impl FnOnce() -> T) -> T {
    let t = std::time::Instant::now();
    let out = f();
    profile(step, t);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_panic_off_the_ui_thread_is_logged() {
        let dir = tempfile::tempdir().unwrap();
        let ui = std::thread::current().id();
        assert!(!log_thread_panic(ui, dir.path(), "boom"));
        assert!(!dir.path().join("panics.log").exists());
        let logs = dir.path().to_path_buf();
        let logged = std::thread::spawn(move || log_thread_panic(ui, &logs, "boom"));
        assert!(logged.join().unwrap());
        let text = std::fs::read_to_string(dir.path().join("panics.log")).unwrap();
        assert!(text.ends_with(" boom\n"), "{text}");
    }
}
