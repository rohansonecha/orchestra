// delivery_log.rs — How long each step of a delivery took: one line per
// message in ~/.orchestra/logs/deliver.log, never with the message's text.
//
// The record belongs to the thread that delivers: `start` opens it, and the
// code on the way calls `step`, `note` and `tmux`, which do nothing when no
// record is open.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use crate::{paths, session};

/// Above this size deliver.log is cut to its last half before a new line.
const LOG_MAX: usize = 1_000_000;
/// A delivery this slow also logs how busy the disk is.
const SLOW: Duration = Duration::from_secs(5);

#[derive(Debug)]
struct Record {
    /// "reply", "board", "notice", "held", "moved", or "direct" for one that has no
    /// outbox row of its own.
    what: String,
    id: String,
    session: String,
    since: Instant,
    /// When the last step ended.
    last: Instant,
    steps: Vec<(&'static str, Duration)>,
    notes: Vec<(&'static str, String)>,
    tmux_calls: usize,
    slowest: Option<(String, Duration)>,
}

/// How a delivery ended.
struct End<'a> {
    /// Local time, as the line shows it.
    at: &'a str,
    total: Duration,
    result: &'a str,
    /// See `io_pressure`.
    io: Option<&'a str>,
}

thread_local! {
    static OPEN: RefCell<Option<Record>> = const { RefCell::new(None) };
}

/// Ends the record when the delivery did not: it panicked. Then the record
/// that was open before goes on.
#[must_use]
pub struct Guard(Option<Record>);

impl Drop for Guard {
    fn drop(&mut self) {
        end("failed: panic");
        OPEN.set(self.0.take());
    }
}

/// Open this thread's record: message `id` goes to `session`, and its first
/// step began at `since`.
pub fn start(what: &str, id: &str, session: &str, since: Instant) -> Guard {
    let record = Record {
        what: what.into(),
        id: id.into(),
        session: session.into(),
        since,
        last: since,
        steps: Vec::new(),
        notes: Vec::new(),
        tmux_calls: 0,
        slowest: None,
    };
    Guard(OPEN.replace(Some(record)))
}

/// `start` for a delivery that began now, unless this thread has a record
/// open already: that one goes on, and there is no guard.
pub fn start_if_none(what: &str, id: &str, session: &str) -> Option<Guard> {
    let open = OPEN.with_borrow(Option::is_some);
    (!open).then(|| start(what, id, session, Instant::now()))
}

fn with_open(f: impl FnOnce(&mut Record)) {
    OPEN.with_borrow_mut(|open| {
        if let Some(r) = open {
            f(r);
        }
    });
}

/// The session, for a record opened before it was known.
pub fn to_session(name: &str) {
    with_open(|r| r.session = name.into());
}

/// The time since the step before goes to `name`; a name used again adds up.
pub fn step(name: &'static str) {
    step_at(name, Instant::now());
}

/// `step` for one that ended at `at`.
pub fn step_at(name: &'static str, at: Instant) {
    with_open(|r| {
        let took = at.saturating_duration_since(r.last);
        r.last = at;
        match r.steps.iter_mut().find(|(n, _)| *n == name) {
            Some((_, sum)) => *sum += took,
            None => r.steps.push((name, took)),
        }
    });
}

/// Add `key=value` to the line. A key used again takes the new value.
pub fn note(key: &'static str, value: impl ToString) {
    with_open(|r| {
        r.notes.retain(|(k, _)| *k != key);
        r.notes.push((key, value.to_string()));
    });
}

/// A tmux call ended.
pub fn tmux(command: &str, took: Duration) {
    with_open(|r| {
        r.tmux_calls += 1;
        if r.slowest.as_ref().is_none_or(|(_, most)| took > *most) {
            r.slowest = Some((command.into(), took));
        }
    });
}

/// Close the record and write its line. `result`: "sent", "failed: <error>"
/// or "held: <error>".
pub fn end(result: &str) {
    let Some(r) = OPEN.take() else {
        return;
    };
    if cfg!(test) {
        return;
    }
    let total = r.since.elapsed();
    let io = (total >= SLOW)
        .then(|| std::fs::read_to_string("/proc/pressure/io").ok())
        .flatten()
        .and_then(|text| io_pressure(&text));
    let text = line(
        &r,
        &End {
            at: &chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
            total,
            result,
            io: io.as_deref(),
        },
    );
    let logs = paths::state_dir().join("logs");
    session::trim_log(&logs.join("deliver.log"), LOG_MAX);
    session::append_log(&logs, "deliver.log", &text);
}

/// `end` with the result of the send: "sent" or "failed: <error>".
pub fn end_with<E: std::fmt::Display>(sent: &Result<(), E>) {
    match sent {
        Ok(()) => end("sent"),
        Err(e) => end(&format!("failed: {e}")),
    }
}

/// The 10 s averages of `/proc/pressure/io`, "<some> <full>": the share of
/// time in which some, or all, programs waited for the disk.
fn io_pressure(text: &str) -> Option<String> {
    let avg10 = |kind: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(kind))?
            .split_whitespace()
            .find_map(|f| f.strip_prefix("avg10="))
    };
    Some(format!("{} {}", avg10("some")?, avg10("full")?))
}

fn line(r: &Record, end: &End) -> String {
    let mut out = format!(
        "{} {} {} session={} total={}ms {} |",
        end.at,
        r.what,
        r.id,
        r.session,
        end.total.as_millis(),
        // An error can quote a screen.
        end.result.replace('\n', " "),
    );
    for (name, took) in &r.steps {
        out.push_str(&format!(" {name} {}", took.as_millis()));
    }
    out.push_str(" |");
    for (key, value) in &r.notes {
        out.push_str(&format!(" {key}={value}"));
    }
    out.push_str(&format!(" tmux={}", r.tmux_calls));
    if let Some((command, took)) = &r.slowest {
        out.push_str(&format!(" slowest={command} {}ms", took.as_millis()));
    }
    if let Some(io) = end.io {
        out.push_str(&format!(" io={io}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn end_of(total: Duration, result: &'static str, io: Option<&'static str>) -> End<'static> {
        End {
            at: "2026-12-25 06:45:28",
            total,
            result,
            io,
        }
    }

    #[test]
    fn a_sent_message_is_one_line() {
        let t = Instant::now();
        let _log = start("reply", "m1", "-", t);
        to_session("fake");
        step_at("store", t + ms(12));
        step_at("enter", t + ms(712));
        step_at("receipt", t + ms(900));
        note("enters", 1);
        tmux("if-shell", ms(4));
        tmux("capture-pane", ms(8));
        tmux("if-shell", ms(5));
        let r = OPEN.take().unwrap();
        assert_eq!(
            line(&r, &end_of(ms(901), "sent", None)),
            "2026-12-25 06:45:28 reply m1 session=fake total=901ms sent \
             | store 12 enter 700 receipt 188 | enters=1 tmux=3 slowest=capture-pane 8ms"
        );
    }

    #[test]
    fn a_slow_failure_says_why_and_how_busy_the_disk_is() {
        let t = Instant::now();
        let _log = start("notice", "-", "fake", t);
        step_at("box", t + ms(60_000));
        let r = OPEN.take().unwrap();
        let io = "some avg10=40.12 avg60=2.93 avg300=2.88 total=26\n\
                  full avg10=31.50 avg60=2.62 avg300=2.60 total=20\n";
        assert_eq!(io_pressure(io).as_deref(), Some("40.12 31.50"));
        assert_eq!(io_pressure("nothing"), None);
        assert_eq!(
            line(
                &r,
                &end_of(ms(60_001), "failed: no\nbox", Some("40.12 31.50"))
            ),
            "2026-12-25 06:45:28 notice - session=fake total=60001ms failed: no box \
             | box 60000 | tmux=0 io=40.12 31.50"
        );
    }

    #[test]
    fn a_repeated_step_adds_up() {
        let t = Instant::now();
        let _log = start("reply", "m1", "fake", t);
        step_at("box", t + ms(10));
        step_at("type", t + ms(30));
        step_at("box", t + ms(35));
        let r = OPEN.take().unwrap();
        assert_eq!(r.steps, [("box", ms(15)), ("type", ms(20))]);
    }

    #[test]
    fn nothing_is_recorded_without_a_start() {
        step("box");
        note("enters", 1);
        tmux("capture-pane", ms(1));
        end("sent");
        assert!(OPEN.take().is_none());
    }

    #[test]
    fn a_delivery_inside_another_has_no_record_of_its_own() {
        let _log = start("reply", "m1", "fake", Instant::now());
        assert!(start_if_none("direct", "-", "fake").is_none());
        assert_eq!(OPEN.take().unwrap().what, "reply");
        assert!(start_if_none("direct", "-", "fake").is_some());
    }

    #[test]
    fn a_dropped_guard_ends_the_record() {
        drop(start("reply", "m1", "fake", Instant::now()));
        assert!(OPEN.take().is_none());
    }
}
