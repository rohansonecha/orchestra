// push/mod.rs — Notifications on Rohan's devices when an orchestrator needs
// him (docs/web-gui.md). `orchestra watch` looks every 10 s at what waits for
// him (web::state::needs_now) and sends what is due. What was sent is in the
// database, so a restart repeats nothing.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Mutex, MutexGuard, PoisonError};

use serde_json::{json, Value};

use crate::cleanup;
use crate::db::Db;
use crate::idle;
use crate::web::state::{self, Need};

pub mod crypto;
pub mod send;

/// Seconds between two passes.
const EVERY: u64 = 10;
/// How long something waits before it notifies: what Rohan answers at once
/// stays quiet.
const GRACE: u64 = 30;
/// The same for a prompt with a countdown: Claude Code's is 60 s.
const URGENT: u64 = 5;
/// The same while its chat is on screen.
const ON_SCREEN: u64 = 300;
/// What comes within this time after a notification waits, and then comes
/// together.
const BURST: u64 = 60;
/// How long something must be gone before it can notify again: a screen that
/// was misread once must not.
const GONE: u64 = 15;
/// The page notes the chat it shows about every 5 s (idle::mark_open).
const SHOWN_SECS: u64 = 15;
/// Days an expired device is kept, for its browser to renew it.
const KEEP_EXPIRED_DAYS: u64 = 90;
/// `sent_at` of what waited before there was a device. Not the present time:
/// that would hold back the first notification.
const BEFORE: u64 = 1;
/// The most tags in a payload, which has a limited size.
const MAX_OPEN: usize = 50;

/// A browser that gets notifications.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Device {
    pub id: String,
    pub name: String,
    /// Empty: the subscription has expired.
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
    pub created_at: u64,
    pub sent_at: u64,
    /// Why the last notification was not sent.
    pub error: String,
    pub expired_at: u64,
}

impl Device {
    pub fn active(&self) -> bool {
        !self.endpoint.is_empty()
    }
}

/// Something that needs Rohan, by `Need::key`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Item {
    pub seen_at: u64,
    /// 0: he was not notified.
    pub sent_at: u64,
    /// When it was gone; 0: it is there.
    pub gone_at: u64,
}

/// What a pass changes and sends.
#[derive(Debug, Default)]
struct Decision {
    put: Vec<(String, Item)>,
    remove: Vec<String>,
    send: Vec<Need>,
}

/// `secs`, or what a test sets instead.
fn or_test(secs: u64) -> u64 {
    let test = std::env::var("ORCHESTRA_PUSH_GRACE").ok();
    test.filter(|_| crate::tmux::test_mode())
        .and_then(|s| s.parse().ok())
        .unwrap_or(secs)
}

/// `needs`: what waits now and notifies. `last_sent`: when a notification
/// was last sent.
fn decide(
    items: &HashMap<String, Item>,
    needs: &[Need],
    on_screen: &dyn Fn(&str) -> bool,
    last_sent: u64,
    now: u64,
) -> Decision {
    let mut d = Decision::default();
    let behind = || needs.iter().flat_map(|n| &n.behind);
    let here = needs.iter().chain(behind());
    let here: HashSet<&str> = here.map(|n| n.key.as_str()).collect();
    for (key, item) in items.iter().filter(|(k, _)| !here.contains(k.as_str())) {
        if item.sent_at == 0 || (item.gone_at > 0 && now.saturating_sub(item.gone_at) >= GONE) {
            d.remove.push(key.clone());
        } else if item.gone_at == 0 {
            let gone_at = now;
            d.put.push((key.clone(), Item { gone_at, ..*item }));
        }
    }
    // Not sent now, and not over either: it waits behind another one.
    for key in behind().map(|n| &n.key) {
        if let Some(item) = items.get(key).filter(|i| i.gone_at > 0) {
            d.put.push((
                key.clone(),
                Item {
                    gone_at: 0,
                    ..*item
                },
            ));
        }
    }
    let quiet = now.saturating_sub(last_sent) < or_test(BURST);
    for need in needs {
        let old = items.get(&need.key).copied();
        let mut item = old.unwrap_or(Item {
            seen_at: now,
            ..Default::default()
        });
        item.gone_at = 0;
        let waited = now.saturating_sub(item.seen_at);
        let shown = || need.chat_id.as_deref().is_some_and(on_screen);
        let grace = if need.urgent { URGENT } else { or_test(GRACE) };
        let due = item.sent_at == 0 && waited >= grace && (waited >= ON_SCREEN || !shown());
        if due && (!quiet || need.urgent) {
            item.sent_at = now;
            d.send.push(need.clone());
        }
        if old != Some(item) {
            d.put.push((need.key.clone(), item));
        }
    }
    d
}

/// `text` with at most `max` characters.
fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.into();
    }
    let head: String = text.chars().take(max - 1).collect();
    format!("{}…", head.trim_end())
}

/// The notification about `send`; `needs` is everything that waits and
/// notifies. sw.js reads it. Titles and kinds of answer only: it is shown on a
/// locked phone.
fn payload(send: &[Need], needs: &[Need]) -> Value {
    let (title, body, href, tag) = match send {
        [one] => (
            cut(&one.title, 80),
            one.short.to_string(),
            one.chat_id
                .as_ref()
                .map_or("#/needs".into(), |c| format!("#/chat/{c}")),
            one.tag.clone(),
        ),
        _ => {
            let titles: Vec<String> = send.iter().take(3).map(|n| cut(&n.title, 40)).collect();
            (
                format!("{} things need you", send.len()),
                titles.join(" · "),
                "#/needs".to_string(),
                "need-group".to_string(),
            )
        }
    };
    let open = needs.iter().chain(needs.iter().flat_map(|n| &n.behind));
    let open: Vec<&str> = open.take(MAX_OPEN).map(|n| &*n.tag).collect();
    json!({
        "title": title,
        "body": body,
        "tag": tag,
        "href": href,
        "open": open,
        "count": needs.len(),
    })
}

fn waiting(db: &Db) -> rusqlite::Result<Vec<Need>> {
    let mut needs = state::needs_now(db)?;
    needs.retain(|n| n.push);
    Ok(needs)
}

/// What waits now does not notify: the first device was just added, by
/// someone who sees it on the page.
pub fn baseline(db: &Db) -> rusqlite::Result<()> {
    let item = Item {
        seen_at: crate::session::unix_now(),
        sent_at: BEFORE,
        gone_at: 0,
    };
    let put: Vec<(String, Item)> = waiting(db)?.into_iter().map(|n| (n.key, item)).collect();
    db.update_push_items(&put, &[])
}

/// When each pass and each delivery that still runs began.
static RUNNING: Mutex<Vec<u64>> = Mutex::new(Vec::new());

fn running() -> MutexGuard<'static, Vec<u64>> {
    RUNNING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// In `RUNNING` as long as it lives, also when its thread panics.
struct Running(u64);

impl Running {
    fn since(now: u64) -> Self {
        running().push(now);
        Running(now)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut all = running();
        if let Some(i) = all.iter().position(|at| *at == self.0) {
            all.swap_remove(i);
        }
    }
}

/// Something is being sent, and does not hang: a restart would lose it.
pub fn busy(now: u64) -> bool {
    running().iter().any(|at| !cleanup::overdue(*at, now))
}

static PASSING: AtomicBool = AtomicBool::new(false);

/// Clears `PASSING`, also when the pass panics.
struct Pass(#[allow(dead_code)] Running);

impl Drop for Pass {
    fn drop(&mut self) {
        PASSING.store(false, Ordering::SeqCst);
    }
}

/// Called by `orchestra watch` at each of its ticks.
pub fn tick(now: u64) {
    static LAST: AtomicU64 = AtomicU64::new(0);
    if now.saturating_sub(LAST.load(Ordering::SeqCst)) < EVERY
        || PASSING.swap(true, Ordering::SeqCst)
    {
        return;
    }
    let pass_ = Pass(Running::since(now));
    LAST.store(now, Ordering::SeqCst);
    std::thread::spawn(move || {
        let _pass = pass_;
        if let Err(e) = pass(now) {
            crate::watch::log(&format!("notifications: {e}; this pass is skipped"));
        }
    });
}

fn pass(now: u64) -> Result<(), String> {
    /// Kept beside the items: one that was answered soon after is removed.
    static LAST_SENT: AtomicU64 = AtomicU64::new(0);
    let failed = |e: rusqlite::Error| e.to_string();
    let db = Db::open_default()?;
    let mut devices = db.push_devices().map_err(failed)?;
    for d in devices.iter().filter(|d| !d.active()) {
        if now.saturating_sub(d.expired_at) > KEEP_EXPIRED_DAYS * 86_400 {
            db.remove_push_device(&d.id).map_err(failed)?;
        }
    }
    devices.retain(Device::active);
    if devices.is_empty() {
        return Ok(());
    }
    let needs = waiting(&db).map_err(failed)?;
    let items = db.push_items().map_err(failed)?;
    let last_sent = items
        .values()
        .map(|i| i.sent_at)
        .fold(LAST_SENT.load(Ordering::SeqCst), u64::max);
    let on_screen = |chat: &str| idle::shown_within(chat, SHOWN_SECS);
    let d = decide(&items, &needs, &on_screen, last_sent, now);
    // Before sending: a restart in between must not send it twice.
    db.update_push_items(&d.put, &d.remove).map_err(failed)?;
    if d.send.is_empty() {
        return Ok(());
    }
    LAST_SENT.store(now, Ordering::SeqCst);
    let sent: Vec<String> = d.send.iter().map(|n| n.key.clone()).collect();
    let jobs = devices.into_iter().map(|device| {
        let first = message(&d.send, &needs);
        let sent = sent.clone();
        move |tried: Tried| {
            let db = match Db::open_default() {
                Ok(db) => db,
                Err(e) => {
                    return crate::watch::log(&format!("notification to {}: {e}", device.id));
                }
            };
            let again = || still(&db, &device, &sent);
            // It logs and records its failures.
            let _ = send::deliver(&db, &device, first, || drop(tried), &again);
        }
    });
    first_tries(now, jobs);
    Ok(())
}

/// Dropped by a delivery after its first try.
type Tried = mpsc::Sender<()>;

/// Run each of `jobs` on a thread, and return once each is over its first try:
/// a push service that is slow must not hold up what comes next for the others.
fn first_tries<J: FnOnce(Tried) + Send + 'static>(now: u64, jobs: impl Iterator<Item = J>) {
    let (tried, all_tried) = mpsc::channel();
    for job in jobs {
        let (tried, running) = (tried.clone(), Running::since(now));
        std::thread::spawn(move || {
            let _running = running;
            job(tried);
        });
    }
    drop(tried);
    // Nothing is sent: it fails when the last one is dropped.
    let _ = all_tried.recv();
}

fn message(send: &[Need], needs: &[Need]) -> send::Message {
    let payload = payload(send, needs);
    send::Message {
        topic: payload["tag"].as_str().unwrap_or_default().into(),
        payload: payload.to_string().into_bytes(),
    }
}

/// What another try sends of `keys`: only what still waits, with what else
/// waits by now. None when there is nothing left or the device is gone.
fn still(db: &Db, device: &Device, keys: &[String]) -> Result<Option<send::Message>, String> {
    let failed = |e: rusqlite::Error| e.to_string();
    let here = |d: &Device| d.id == device.id && d.endpoint == device.endpoint;
    if !db.push_devices().map_err(failed)?.iter().any(here) {
        return Ok(None);
    }
    Ok(left(keys, &waiting(db).map_err(failed)?))
}

fn left(keys: &[String], needs: &[Need]) -> Option<send::Message> {
    let send: Vec<Need> = needs
        .iter()
        .chain(needs.iter().flat_map(|n| &n.behind))
        .filter(|n| keys.contains(&n.key))
        .cloned()
        .collect();
    (!send.is_empty()).then(|| message(&send, needs))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn need(name: &str) -> Need {
        Need {
            id: name.into(),
            title: format!("Task {name}"),
            why: format!("secret {name}"),
            kind: "answer",
            task_id: Some(name.into()),
            chat_id: Some(format!("chat-{name}")),
            push: true,
            tag: format!("need-{name}"),
            key: name.into(),
            short: "Has a question for you",
            urgent: name.starts_with("urgent"),
            behind: Vec::new(),
        }
    }

    fn stacked(names: &str) -> Need {
        let mut all = names.split('>').map(need);
        let mut shown = all.next().unwrap();
        shown.behind = all.collect();
        shown
    }

    /// Passes one after another, with what the database keeps between them.
    #[derive(Default)]
    struct World {
        items: HashMap<String, Item>,
        shown: Vec<String>,
    }

    impl World {
        fn showing(chat: &str) -> Self {
            World {
                shown: vec![chat.into()],
                ..Default::default()
            }
        }

        /// The names that a pass at `now` sends when `names` wait. "a>b": `b`
        /// waits behind `a`.
        fn pass(&mut self, now: u64, names: &[&str]) -> Vec<String> {
            let needs: Vec<Need> = names.iter().map(|n| stacked(n)).collect();
            let last = self.items.values().map(|i| i.sent_at).max().unwrap_or(0);
            let shown = |chat: &str| self.shown.iter().any(|s| s == chat);
            let d = decide(&self.items, &needs, &shown, last, now);
            self.items.extend(d.put);
            for key in d.remove {
                self.items.remove(&key);
            }
            d.send.into_iter().map(|n| n.key).collect()
        }
    }

    const NONE: [&str; 0] = [];

    #[test]
    fn it_waits_before_it_notifies_once() {
        let mut w = World::default();
        assert_eq!(w.pass(1000, &["a"]), NONE);
        assert_eq!(w.pass(1029, &["a"]), NONE);
        assert_eq!(w.pass(1030, &["a"]), ["a"]);
        // Also after a restart: only `items` is left of what was.
        for now in [1040, 1100, 9000] {
            assert_eq!(w.pass(now, &["a"]), NONE);
        }
    }

    #[test]
    fn what_is_answered_at_once_stays_quiet() {
        let mut w = World::default();
        w.pass(1000, &["a"]);
        assert_eq!(w.pass(1020, &[]), NONE);
        assert!(w.items.is_empty());
        assert_eq!(w.pass(1040, &["a"]), NONE, "a new wait");
        assert_eq!(w.pass(1070, &["a"]), ["a"]);
    }

    #[test]
    fn a_chat_on_screen_holds_it_for_a_while() {
        let mut w = World::showing("chat-a");
        w.pass(1000, &["a", "b"]);
        assert_eq!(w.pass(1030, &["a", "b"]), ["b"]);
        assert_eq!(w.pass(1290, &["a", "b"]), NONE);
        assert_eq!(w.pass(1300, &["a", "b"]), ["a"]);
        let mut w = World::showing("chat-a");
        w.pass(1000, &["a"]);
        assert_eq!(w.pass(1100, &["a"]), NONE);
        w.shown.clear();
        assert_eq!(w.pass(1110, &["a"]), ["a"], "he closed it unanswered");
    }

    #[test]
    fn a_misread_screen_does_not_notify_twice() {
        let mut w = World::default();
        w.pass(1000, &["a"]);
        assert_eq!(w.pass(1030, &["a"]), ["a"]);
        w.pass(1040, &[]);
        assert_eq!(w.items["a"].gone_at, 1040);
        assert_eq!(w.pass(1050, &["a"]), NONE);
        assert_eq!(w.items["a"].gone_at, 0);
        assert_eq!(w.pass(1200, &["a"]), NONE);
        // Gone for longer: the next time is another one.
        w.pass(1210, &[]);
        w.pass(1220, &[]);
        w.pass(1230, &[]);
        assert!(w.items.is_empty());
        w.pass(1240, &["a"]);
        assert_eq!(w.pass(1270, &["a"]), ["a"]);
    }

    #[test]
    fn what_waits_behind_another_is_not_over() {
        let mut w = World::default();
        w.pass(1000, &["plan"]);
        assert_eq!(w.pass(1030, &["plan"]), ["plan"]);
        // The orchestrator stops at a prompt for a minute.
        for now in (1100..=1120).step_by(10) {
            assert_eq!(w.pass(now, &["prompt>plan"]), NONE);
        }
        assert_eq!(w.pass(1130, &["prompt>plan"]), ["prompt"]);
        w.pass(1160, &["prompt>plan"]);
        for now in (1170..1400).step_by(10) {
            assert_eq!(w.pass(now, &["plan"]), NONE, "at {now}");
        }
        // One misread screen in between.
        w.pass(1400, &[]);
        w.pass(1410, &["prompt>plan"]);
        assert_eq!(w.items["plan"].gone_at, 0);

        // Never sent, because the prompt came first.
        let mut w = World::default();
        w.pass(1000, &["prompt>plan"]);
        assert_eq!(w.pass(1030, &["prompt>plan"]), ["prompt"]);
        w.pass(1100, &["prompt>plan"]);
        w.pass(1110, &["plan"]);
        assert_eq!(w.pass(1140, &["plan"]), ["plan"]);
    }

    #[test]
    fn a_burst_comes_together() {
        let mut w = World::default();
        w.pass(1000, &["a", "b"]);
        assert_eq!(w.pass(1030, &["a", "b"]), ["a", "b"]);
        w.pass(1031, &["a", "b", "c"]);
        w.pass(1050, &["a", "b", "c", "d"]);
        assert_eq!(w.pass(1080, &["a", "b", "c", "d"]), NONE);
        assert_eq!(w.pass(1090, &["a", "b", "c", "d"]), ["c", "d"]);
    }

    #[test]
    fn a_countdown_does_not_wait() {
        let mut w = World::default();
        w.pass(1000, &["a", "urgent"]);
        assert_eq!(w.pass(1004, &["a", "urgent"]), NONE);
        assert_eq!(w.pass(1005, &["a", "urgent"]), ["urgent"]);
        // Also right after another notification.
        w.pass(1010, &["a", "urgent-2"]);
        assert_eq!(w.pass(1020, &["a", "urgent-2"]), ["urgent-2"]);
        assert_eq!(w.pass(1030, &["a"]), NONE, "the others wait");
        let mut w = World::showing("chat-urgent");
        w.pass(1000, &["urgent"]);
        assert_eq!(w.pass(1050, &["urgent"]), NONE, "he sees it");
    }

    #[test]
    fn a_new_round_notifies_again() {
        let mut w = World::default();
        w.pass(1000, &["doc:t:plan:plan:1"]);
        w.pass(1030, &["doc:t:plan:plan:1"]);
        w.pass(1100, &["doc:t:plan:plan:2"]);
        assert_eq!(w.pass(1130, &["doc:t:plan:plan:2"]), ["doc:t:plan:plan:2"]);
    }

    #[test]
    fn a_slow_device_holds_up_nobody() {
        let (go, wait) = mpsc::channel::<()>();
        let (told, heard) = mpsc::channel();
        type Job = Box<dyn FnOnce(Tried) + Send>;
        let slow: Job = Box::new(move |tried| {
            drop(tried);
            let _ = wait.recv(); // between its tries
        });
        let good: Job = Box::new(move |_| told.send(()).unwrap());
        let broken: Job = Box::new(|_| std::panic::resume_unwind(Box::new(())));
        let now = 5_000_000;
        first_tries(now, [slow, good, broken].into_iter());
        heard.recv().unwrap();
        assert!(busy(now), "the slow one is not lost by a restart");
        assert!(!busy(now + 3600), "one that hangs does not hold it up");
        drop(go);
        while busy(now) {
            std::thread::yield_now();
        }
    }

    #[test]
    fn another_try_sends_what_still_waits() {
        let keys = ["a".to_string(), "b".to_string()];
        let topic = |needs: &[Need]| left(&keys, needs).map(|m| m.topic);
        assert_eq!(topic(&[need("a"), need("b")]).unwrap(), "need-group");
        assert_eq!(topic(&[need("b"), need("c")]).unwrap(), "need-b");
        let m = left(&keys, &[need("b"), need("c")]).unwrap();
        // Else sw.js would take the notification of `c` away.
        assert!(String::from_utf8(m.payload).unwrap().contains("need-c"));
        assert!(topic(&[need("c")]).is_none());
        assert_eq!(topic(&[stacked("c>b")]).unwrap(), "need-b");
    }

    #[test]
    fn the_text_is_fit_for_a_locked_phone() {
        let (a, b) = (need("a"), need("b"));
        let all = [a.clone(), b.clone()];
        let one = payload(&all[..1], &all);
        assert_eq!(
            one,
            json!({
                "title": "Task a", "body": "Has a question for you", "tag": "need-a",
                "href": "#/chat/chat-a", "open": ["need-a", "need-b"], "count": 2,
            })
        );
        // `b` waits behind `a`: its notification stays, and one thing counts.
        let front = [stacked("a>b")];
        let one = payload(&front, &front);
        assert_eq!(one["open"], json!(["need-a", "need-b"]));
        assert_eq!(one["count"], 1);
        let group = payload(&all, &all);
        assert_eq!(group["title"], "2 things need you");
        assert_eq!(group["body"], "Task a · Task b");
        assert_eq!(
            (&group["href"], &group["tag"]),
            (&json!("#/needs"), &json!("need-group"))
        );
        let mut long = need("x");
        long.title = "é".repeat(500);
        let many = vec![long; 60];
        let text = payload(&many, &many).to_string();
        assert!(text.contains(&format!("{}… · ", "é".repeat(39))));
        assert!(text.len() < 3000, "{} bytes", text.len());
        for v in [one, group] {
            assert!(!v.to_string().contains("secret"));
        }
    }
}
