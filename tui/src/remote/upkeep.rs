// upkeep.rs — What keeps going without a pane: `orchestra watch` reads the
// states and costs of the boxes, ends those that are to end and those nobody
// owns, and renews tokens. Also `orchestra remote`.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::{link, setup, RemoteBox, Saved};
use crate::config::Config;
use crate::db::Db;
use crate::lead::LockFile;
use crate::paths;
use crate::sailbox::{BoxInfo, Sail};
use crate::session::{self, unix_now, Session, StopReason};
use crate::spawn;

const LIST_EVERY: u64 = 30;
/// A box that runs without a link this long is asked whether its agent works,
const NO_LINK: u64 = 180;
/// and sleeps when the agent has been quiet this long. Else it is asked again
/// after as long.
const QUIET: u64 = 120;
const COST_EVERY: u64 = 300;
const ORPHANS_EVERY: u64 = 600;
const ORPHANS_IDLE: u64 = 3600;
/// An end that failed is tried again after this long.
const END_RETRY: u64 = 600;
/// A younger box may be one that is just being made.
const YOUNG: u64 = 600;

/// Held while `work` runs: `orchestra upgrade` waits for it before it restarts the watcher.
pub const LOCK: &str = "upkeep";

/// Time to fetch the last files of a box,
const FETCH_LIMIT: Duration = Duration::from_secs(120);
/// and the tries, one at each try to end it, before it ends without them.
const FETCH_TRIES: u64 = 3;
const NOT_FETCHED: &str = "its last documents or messages could not be fetched";

/// The box is saved and ended, its last transcript and documents fetched
/// first; its row says so. When that or saving its work fails it stays. The
/// session has no pane. While the caller keeps the returned lock no message
/// and no resume starts it again, which would make a new box.
pub fn end(db: &Db, sess: &Session) -> Result<(Saved, LockFile), String> {
    let _lock = end_lock(&sess.id)?;
    let quiet =
        crate::commands::try_stop_lock(&sess.name).ok_or("a message is on its way to it")?;
    // By a message that came before the lock was ours.
    if session::tmux_alive(&sess.name) {
        return Err("it was started again".into());
    }
    let Some(row) = db.remote_of(&sess.id)? else {
        return Ok((ended_before(&sess.id), quiet));
    };
    // Not moved yet since `worker promote`: its documents are the parent task's.
    let moved = row.worktree == sess.worktree_path;
    let missing = moved && files_missing(&row)?;
    let fetched = match missing.then(|| fetch_files(db, sess)) {
        None | Some(Ok(())) => true,
        Some(Err(e)) => {
            super::log(&format!("{}: files not fetched: {e}", sess.name));
            fetch_failed(db, &row, &e)?;
            false
        }
    };
    let saved = end_locked(db, &row, true)?;
    if !fetched {
        let _ = db.remote_set_note(&row.external_id, NOT_FETCHED);
        super::log(&format!("{}: {NOT_FETCHED}", sess.name));
        super::tell(
            db,
            &row,
            &format!("{NOT_FETCHED} before its Sailbox ended."),
        );
    }
    Ok((saved, quiet))
}

/// `cleanup_done` and `end_done_boxes` run on two threads of the watcher.
fn end_lock(session_id: &str) -> Result<LockFile, String> {
    crate::lead::lock(&format!("remote-end-{session_id}"))
}

/// Whether the box may have transcripts or documents that are not here, and no
/// link that brings them.
fn files_missing(row: &RemoteBox) -> Result<bool, String> {
    if row.box_id.is_empty() || row.ready_at == 0 || row.files_at > 0 {
        return Ok(false);
    }
    if link::open_lock(&row.session_id)?.0.try_lock().is_err() {
        return Ok(false);
    }
    match Sail::open().and_then(|s| s.get(&row.box_id)) {
        Ok(b) => Ok(!b.ended()),
        Err(e) if e.not_found() => Ok(false),
        Err(e) => Err(setup::said(e)),
    }
}

/// Count a failed try; an error while there are tries left.
fn fetch_failed(db: &Db, row: &RemoteBox, why: &str) -> Result<(), String> {
    let tries = db
        .remote_files_failed(&row.external_id)
        .map_err(|e| format!("DB write failed: {e}"))?;
    if tries < FETCH_TRIES {
        return Err(format!(
            "{NOT_FETCHED} (try {tries} of {FETCH_TRIES}): {why}"
        ));
    }
    Ok(())
}

/// Only a link brings the transcript and the documents of a box: start one for
/// that long, and put the box to sleep through it. The caller holds the stop
/// lock: nobody types into the pane, which ends at once.
fn fetch_files(db: &Db, sess: &Session) -> Result<(), String> {
    session::attach(sess).map_err(|e| e.to_string())?;
    let fetched = sleep_through_link(sess);
    session::kill_tmux(&sess.name);
    let _ = std::fs::remove_file(session::ready_marker(&sess.name));
    fetched?;
    let row = db.remote_of(&sess.id)?;
    if row.is_none_or(|r| r.files_at == 0) {
        return Err("not all of them came".into());
    }
    Ok(())
}

fn sleep_through_link(sess: &Session) -> Result<(), String> {
    let started = Instant::now();
    loop {
        let why = match super::ask(sess, "status", Duration::from_secs(5)) {
            Ok(v) if v["connected"] == true => break,
            Ok(v) => v["error"].as_str().unwrap_or("no connection").to_string(),
            Err(e) if !session::tmux_alive(&sess.name) => return Err(e),
            Err(e) => e,
        };
        if started.elapsed() > FETCH_LIMIT {
            return Err(why);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let left = FETCH_LIMIT.saturating_sub(started.elapsed());
    super::ask(sess, "sleep", left.max(Duration::from_secs(10))).map(|_| ())
}

/// What the end of a box that another process ended came to.
fn ended_before(session_id: &str) -> Saved {
    if super::kept_aside(session_id) {
        Saved::Aside
    } else {
        Saved::Same
    }
}

/// `end` for a box whose session may be gone: only its git work is saved.
/// `apply` as in `save_box`.
pub fn end_box(db: &Db, row: &RemoteBox, apply: bool) -> Result<Saved, String> {
    let _lock = end_lock(&row.session_id)?;
    end_locked(db, row, apply)
}

fn end_locked(db: &Db, row: &RemoteBox, apply: bool) -> Result<Saved, String> {
    let live = db.remote_of(&row.session_id)?;
    if live.is_none_or(|r| r.external_id != row.external_id) {
        return Ok(ended_before(&row.session_id));
    }
    let mut saved = Saved::Same;
    if !row.box_id.is_empty() {
        let sail = Sail::open().map_err(setup::said)?;
        let there = match sail.get(&row.box_id) {
            Ok(b) => !b.ended(),
            Err(e) if e.not_found() => false,
            Err(e) => return Err(setup::said(e)),
        };
        if there {
            saved = super::save_box(db, row, apply)?;
            sail.terminate(&row.box_id).map_err(setup::said)?;
            super::log(&format!("ended {} of {}", row.box_id, row.session_id));
        }
    }
    db.remote_ended(&row.external_id, unix_now())
        .map_err(|e| format!("DB write failed: {e}"))?;
    // Maybe set aside by an earlier save, with nothing new since.
    if apply && super::kept_aside(&row.session_id) {
        super::tell_aside(db, row);
        saved = Saved::Aside;
    }
    Ok(saved)
}

/// The boxes to end although nobody asked: ours by their external id, and
/// without a live row or a session.
fn to_end<'a>(
    boxes: &'a [BoxInfo],
    rows: &[RemoteBox],
    session_ids: &HashSet<String>,
    install_id: &str,
    own_box: Option<&str>,
    now: u64,
) -> Vec<&'a BoxInfo> {
    let ours = format!("{install_id}:");
    boxes
        .iter()
        .filter(|b| b.external_id.starts_with(&ours) && own_box != Some(b.id.as_str()))
        .filter(|b| b.created_at > 0 && now.saturating_sub(b.created_at) > YOUNG)
        .filter(|b| {
            let row = rows
                .iter()
                .find(|r| r.external_id == b.external_id && r.ended_at == 0);
            row.is_none_or(|r| !session_ids.contains(&r.session_id))
        })
        .collect()
}

/// The ids of all sessions; None when they cannot be read, so that nothing is
/// taken for an orphan.
fn session_ids() -> Option<HashSet<String>> {
    let mut ids = HashSet::new();
    for e in std::fs::read_dir(paths::sessions_dir()).ok()?.flatten() {
        let file = e.path().join("state.json");
        if !file.exists() {
            continue;
        }
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(file).ok()?).ok()?;
        ids.insert(v["id"].as_str()?.to_string());
    }
    Some(ids)
}

/// End the orphans; what was ended, one line each.
fn sweep(db: &Db, sail: &Sail) -> Result<Vec<String>, String> {
    let app = sail.app_id(super::app_name()).map_err(setup::said)?;
    // Read first: a box made after this has a row the list cannot miss.
    let boxes = sail.list(&app).map_err(setup::said)?;
    let ids = session_ids().ok_or("cannot read the sessions")?;
    let rows = db.remote_all()?;
    let own = std::env::var("SAILBOX_ID").ok();
    let mut out = Vec::new();
    for b in to_end(
        &boxes,
        &rows,
        &ids,
        &super::install_id()?,
        own.as_deref(),
        unix_now(),
    ) {
        let row = rows.iter().find(|r| r.external_id == b.external_id);
        let done = match row {
            Some(r) if r.ended_at == 0 => end_box(db, r, false).map(|_| ()),
            _ => end_stray(sail, b, row, &ids),
        };
        let line = match done {
            Ok(()) => format!("ended {} ({}): no session uses it", b.id, b.name),
            Err(e) => format!("kept {} ({}): {e}", b.id, b.name),
        };
        super::log(&line);
        out.push(line);
    }
    Ok(out)
}

/// End a box without a live row. When its session is still there, its work is
/// kept first: a person may miss it.
fn end_stray(
    sail: &Sail,
    b: &BoxInfo,
    row: Option<&RemoteBox>,
    ids: &HashSet<String>,
) -> Result<(), String> {
    let id = b.external_id.split(':').nth(1).unwrap_or_default();
    let empty = row.is_some_and(|r| r.ready_at == 0);
    if ids.contains(id) && !b.ended() && !empty {
        let sess = spawn::find_session(id).ok_or("cannot read its session")?;
        super::save_stray(sail, &sess, &b.id)?;
    }
    sail.terminate(&b.id).map_err(setup::said)
}

#[derive(Default)]
struct Times {
    listed: u64,
    cost: u64,
    orphans: u64,
    access: Access,
    /// External id to the last failed end.
    ends: HashMap<String, u64>,
    /// External id of a box that runs without a link to when it is asked.
    ask: HashMap<String, u64>,
    /// As `ends`, for boxes of Done tasks.
    done: HashMap<String, u64>,
}

/// Tries to take our access at Sail back.
#[derive(Default)]
struct Access {
    next: u64,
    tries: u32,
    /// The last line in watch.log about it.
    said: String,
}

static TIMES: Mutex<Option<Times>> = Mutex::new(None);
/// When the running `work` started (unix seconds); 0: none runs.
static BUSY: AtomicU64 = AtomicU64::new(0);

/// `work` is running, and does not hang.
pub fn busy(now: u64) -> bool {
    runs(BUSY.load(Ordering::SeqCst), now)
}

fn runs(started: u64, now: u64) -> bool {
    started != 0 && !crate::cleanup::overdue(started, now)
}

/// Called by the watcher every 5 s. Works on a thread, one at a time.
pub fn tick(now: u64) {
    // Without this file no box was ever made here: Sail is never asked.
    if !paths::state_dir().join("install-id").exists()
        || BUSY
            .compare_exchange(0, now, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
    {
        return;
    }
    std::thread::spawn(move || {
        struct Done;
        impl Drop for Done {
            fn drop(&mut self) {
                BUSY.store(0, Ordering::SeqCst);
            }
        }
        let _done = Done;
        pass(now);
    });
}

fn pass(now: u64) {
    let _lock = match crate::lead::try_lock(LOCK) {
        Ok(Some(lock)) => lock,
        // An upgrade restarts the watcher now.
        Ok(None) => return,
        Err(e) => return super::log(&format!("upkeep: {e}")),
    };
    let mut times = TIMES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .unwrap_or_default();
    if let Err(e) = Db::open_default().and_then(|db| work(&db, &mut times, now)) {
        super::log(&format!("upkeep: {e}"));
    }
    *TIMES.lock().unwrap_or_else(|e| e.into_inner()) = Some(times);
}

fn work(db: &Db, t: &mut Times, now: u64) -> Result<(), String> {
    let done = boxes(db, t, now);
    // Also after an error with the boxes: it must not keep the tokens at Sail.
    take_back(db, &mut t.access);
    done
}

/// The wait in seconds after so many failed tries to take our access back.
fn retry_after(tries: u32) -> u64 {
    (5 << tries.saturating_sub(1).min(6)).min(300)
}

/// Once no box is left, take our tokens and egress policies back from Sail,
/// and try until Sail no longer lists them.
fn take_back(db: &Db, a: &mut Access) {
    if !setup::has_access() || !db.remote_live().is_ok_and(|live| live.is_empty()) {
        *a = Access::default();
        return;
    }
    if unix_now() < a.next {
        return;
    }
    let taken = Sail::open()
        .map_err(setup::said)
        .and_then(|s| setup::withdraw_access(&s, db));
    match taken {
        Ok(gone) => {
            if gone {
                crate::watch::log("removed this machine's tokens and egress policies from Sail");
            }
            *a = Access::default();
        }
        Err(why) => {
            a.tries = a.tries.saturating_add(1);
            a.next = unix_now() + retry_after(a.tries);
            setup::note_failure(&why);
            let left = setup::left_at_sail().join(", ");
            let line = format!("may still be at Sail: {left}: {why}; trying again");
            if line != a.said {
                crate::watch::log(&line);
                a.said = line;
            }
        }
    }
}

fn boxes(db: &Db, t: &mut Times, now: u64) -> Result<(), String> {
    let live = db.remote_live()?;
    let since = |at: u64| now.saturating_sub(at);
    for row in live.iter().filter(|r| r.end_wanted > 0) {
        if t.ends
            .get(&row.external_id)
            .is_some_and(|at| since(*at) < END_RETRY)
        {
            continue;
        }
        if let Err(e) = end_box(db, row, false) {
            super::log(&format!("{} not ended: {e}", row.box_id));
            let _ = db.remote_set_note(&row.external_id, &format!("not ended: {e}"));
            t.ends.insert(row.external_id.clone(), now);
        }
    }
    let orphans = if live.is_empty() {
        ORPHANS_IDLE
    } else {
        ORPHANS_EVERY
    };
    let list_due = !live.is_empty() && since(t.listed) >= soon(LIST_EVERY);
    let cost_due = since(t.cost) >= COST_EVERY;
    let orphans_due = since(t.orphans) >= orphans;
    if list_due {
        t.listed = now;
        let mut rows = states(db, &live)?;
        rows.retain(|r| r.ready_at > 0);
        rows.extend(live.iter().filter(|r| r.ready_at == 0));
        unlinked(db, &mut t.ask, &rows, now);
        crate::cleanup::end_done_boxes(db, &mut t.done, now)?;
        if let Err(e) = setup::refresh_tokens(db) {
            super::log(&format!("tokens not renewed: {e}"));
        }
    }
    if cost_due {
        t.cost = now;
        costs(db, now)?;
    }
    if orphans_due {
        t.orphans = now;
        sweep(db, &Sail::open().map_err(setup::said)?)?;
    }
    Ok(())
}

/// A wait of `secs`; tests/remote.sh does not wait that long.
fn soon(secs: u64) -> u64 {
    if crate::tmux::test_mode() {
        return secs.min(Config::load().remote.sleep_after().as_secs());
    }
    secs
}

/// Put to sleep the boxes among `rows` that have no link to do it: their
/// pane ended without a stop. One that was never filled ends: no agent ran in
/// it, and the next start makes a new one. Nothing else stops what they cost: Sail's own
/// sleep did not act within 20 minutes on a real box. `ask`: when each is asked.
fn unlinked(db: &Db, ask: &mut HashMap<String, u64>, rows: &[&RemoteBox], now: u64) {
    ask.retain(|x, _| rows.iter().any(|r| r.external_id == *x));
    for row in rows {
        // A link that starts meanwhile waits for this lock.
        let lock = link::open_lock(&row.session_id);
        let Ok(_lock) = lock.and_then(|l| match l.0.try_lock() {
            Ok(()) => Ok(l),
            Err(e) => Err(e.to_string()),
        }) else {
            ask.remove(&row.external_id);
            continue;
        };
        let at = ask
            .entry(row.external_id.clone())
            .or_insert(now + soon(NO_LINK));
        if now < *at {
            continue;
        }
        *at = now + soon(QUIET);
        let done = if row.ready_at == 0 {
            end_box(db, row, false).map(|_| ())
        } else {
            sleep_if_quiet(db, row)
        };
        if let Err(e) = done {
            super::log(&format!("{} runs without a link: {e}", row.box_id));
        }
    }
}

fn sleep_if_quiet(db: &Db, row: &RemoteBox) -> Result<(), String> {
    let sail = Sail::open().map_err(setup::said)?;
    let q = super::status_of(&sail, &row.box_id)?;
    if q.secs < soon(QUIET) || q.cpu_percent > 5 {
        return Ok(());
    }
    let saved = super::save_box(db, row, true);
    sail.sleep(&row.box_id).map_err(setup::said)?;
    super::log(&format!("{} had no link; it sleeps", row.box_id));
    let noted = match &saved {
        Ok(_) => db.remote_slept(&row.external_id),
        // Its disk keeps the work; the next save tries again.
        Err(_) => db.remote_set_state(&row.external_id, super::SLEEPING, ""),
    };
    noted.map_err(|e| format!("DB write failed: {e}"))?;
    saved.map(|_| ()).map_err(|e| format!("not saved: {e}"))
}

/// Note the states Sail lists; a list wakes no box. The rows of those that run.
fn states<'a>(db: &Db, rows: &'a [RemoteBox]) -> Result<Vec<&'a RemoteBox>, String> {
    let mut running = Vec::new();
    let sail = Sail::open().map_err(setup::said)?;
    let app = sail.app_id(super::app_name()).map_err(setup::said)?;
    let boxes = sail.list(&app).map_err(setup::said)?;
    for row in rows.iter().filter(|r| !r.box_id.is_empty()) {
        // Until a box is filled, `setup::ensure_box` knows its state.
        if row.ready_at == 0 {
            continue;
        }
        let found = boxes.iter().find(|b| b.id == row.box_id);
        let Some(state) = found.and_then(|b| super::state_of(&b.status)) else {
            let gone = match sail.get(&row.box_id) {
                Ok(b) => b.ended(),
                Err(e) => e.not_found(),
            };
            if gone && db.remote_of(&row.session_id)?.is_some() {
                super::lost(db, row, "Sail no longer has it");
            }
            continue;
        };
        if found.is_some_and(|b| b.status == "running") {
            running.push(row);
        }
        if state != row.state && state != super::STARTING {
            // Not when the link has written since: it knows better.
            let _ = db.remote_seen(&row.external_id, &row.state, state);
        }
    }
    Ok(running)
}

/// Read what each box has cost that ran, or ended, since the last time.
fn costs(db: &Db, now: u64) -> Result<(), String> {
    let due = |r: &RemoteBox| {
        let changed = r.cost_at == 0
            || r.ran_at > r.cost_at
            || r.ended_at > r.cost_at
            || r.state == super::RUNNING;
        !r.box_id.is_empty() && changed && (r.ended_at == 0 || now < r.ended_at + 24 * 3600)
    };
    let rows: Vec<RemoteBox> = db.remote_all()?.into_iter().filter(due).collect();
    if rows.is_empty() {
        return Ok(());
    }
    let sail = Sail::open().map_err(setup::said)?;
    for r in rows {
        let from = r.created_at.saturating_sub(60);
        let nanos = sail
            .cost_nanos_since(&r.box_id, from)
            .map_err(setup::said)?;
        let _ = db.remote_set_cost(&r.external_id, nanos, now);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// `orchestra remote`
// ---------------------------------------------------------------------------

pub const USAGE: &str = "\
usage: orchestra remote <command>

Sessions that run on Sailboxes (orchestra spawn --remote).

  list              every box that has not ended: session, box, state, cost,
                    when its work was saved, and a note; when no box is left,
                    the tokens and egress policies still at Sail
  wake <session>    wake its box; a message does this by itself
  sleep <session>   save its work and put its box to sleep now
  save <session>    bring its work here now
  end <session>     stop its agent, save its work and end its box; the session
                    gets a new box when it goes on
  sweep             end boxes of this machine that no session uses; when no box
                    is left, also removes this machine's tokens and egress
                    policies from Sail";

pub fn run_cli(args: &[String]) -> Result<(), String> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let db = Db::open_default()?;
    let find = |key: &str| {
        let s = spawn::find_session(key).ok_or_else(|| format!("no orchestra session {key}"))?;
        if s.remote {
            Ok(s)
        } else {
            Err(format!("{} does not run on a Sailbox", s.name))
        }
    };
    let said = |saved: Saved, s: &Session| match saved {
        Saved::Aside => format!(
            "its work is at {}/wip, not in {}: files changed there too",
            super::namespace(&s.id),
            s.worktree_path
        ),
        _ => format!("its work is in {}", s.worktree_path),
    };
    if let ["wake" | "sleep" | "save" | "end", key] = words.as_slice() {
        if key.starts_with('-') {
            return Err(USAGE.into());
        }
        crate::watch::ensure();
    }
    if words == ["list"] && db.remote_live()?.is_empty() && setup::has_access() {
        crate::watch::ensure();
    }
    match words.as_slice() {
        ["list"] => print!("{}", list_text(&db)?),
        ["wake", key] => {
            let s = find(key)?;
            if !session::tmux_alive(&s.name) {
                return Err(format!("{0} is stopped; run orchestra resume {0}", s.name));
            }
            super::wake(&s)?;
            println!("The Sailbox of {} is awake.", s.name);
        }
        ["sleep", key] => {
            let s = find(key)?;
            if session::tmux_alive(&s.name) {
                super::ask(&s, "sleep", Duration::from_secs(120))?;
            } else {
                let row = db.remote_of(&s.id)?.ok_or("it has no Sailbox")?;
                super::save(&db, &s)?;
                Sail::open()
                    .and_then(|x| x.sleep(&row.box_id))
                    .map_err(setup::said)?;
                let _ = db.remote_slept(&row.external_id);
            }
            println!("The Sailbox of {} sleeps.", s.name);
        }
        ["save", key] => {
            let s = find(key)?;
            println!("Saved: {}.", said(super::save(&db, &s)?, &s));
        }
        ["end", key] => {
            let mut s = find(key)?;
            if session::tmux_alive(&s.name) {
                session::stop(&mut s, StopReason::Command, 0);
            }
            println!(
                "Ended the Sailbox of {}; {}.",
                s.name,
                said(end(&db, &s)?.0, &s)
            );
        }
        ["sweep"] => {
            let sail = Sail::open().map_err(setup::said)?;
            let ended = sweep(&db, &sail)?;
            for line in &ended {
                println!("{line}");
            }
            if ended.is_empty() {
                println!("Every Sailbox of this machine is in use.");
            }
            if db.remote_live()?.is_empty() {
                match setup::withdraw_access(&sail, &db) {
                    Ok(true) => {
                        println!("No token or egress policy of this machine is at Sail.");
                    }
                    Ok(false) => {}
                    Err(why) => {
                        setup::note_failure(&why);
                        print!(
                            "{}",
                            left_text(&setup::left_at_sail(), setup::last_failure())
                        );
                        crate::watch::ensure();
                    }
                }
            }
        }
        _ => return Err(USAGE.into()),
    }
    Ok(())
}

/// What is still at Sail although no box is left, and the last failed try to
/// remove it.
fn left_text(names: &[String], failed: Option<(u64, String)>) -> String {
    if names.is_empty() {
        return String::new();
    }
    let mut out = format!(
        "May still be at Sail: {}. orchestra watch is removing them.",
        names.join(", ")
    );
    if let Some((at, why)) = failed {
        let at = chrono::DateTime::from_timestamp(at as i64, 0).unwrap_or_default();
        let at = at.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M");
        out += &format!(" Last try {at}: {why}.");
    }
    out + "\n"
}

fn list_text(db: &Db) -> Result<String, String> {
    let rows = db.remote_live()?;
    if rows.is_empty() {
        let left = left_text(&setup::left_at_sail(), setup::last_failure());
        return Ok(format!("No session has a Sailbox.\n{left}"));
    }
    let mut out = String::new();
    for r in rows {
        let name = spawn::find_session(&r.session_id).map_or("(deleted)".into(), |s| s.name);
        let cost = if r.cost_at > 0 {
            format!("${:.2}", r.cost_nanos as f64 / 1e9)
        } else {
            "-".into()
        };
        let saved = chrono::DateTime::from_timestamp(r.saved_at as i64, 0)
            .filter(|_| r.saved_at > 0)
            .map_or("not saved yet".into(), |t| {
                let t = t.with_timezone(&chrono::Local);
                format!("saved {}", t.format("%Y-%m-%d %H:%M"))
            });
        let id = if r.box_id.is_empty() { "-" } else { &r.box_id };
        out += &format!("{name}  {id}  {}  {cost}  {saved}", r.state);
        for note in [&r.error, &r.note, &super::kept_note(&r)] {
            if !note.is_empty() {
                out += &format!("  · {note}");
            }
        }
        out.push('\n');
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_box_ends_without_its_last_files_after_three_tries() {
        let db = Db::open_in_memory().unwrap();
        let row = RemoteBox {
            external_id: "x".into(),
            session_id: "s".into(),
            state: super::super::RUNNING.into(),
            ..Default::default()
        };
        db.remote_add(&row).unwrap();
        for n in 1..=2 {
            let e = fetch_failed(&db, &row, "no Sail").unwrap_err();
            assert!(
                e.contains(&format!("try {n} of 3")) && e.contains("no Sail"),
                "{e}"
            );
        }
        assert_eq!(fetch_failed(&db, &row, "no Sail"), Ok(()));
        // Files are here only as long as the box sleeps.
        let files = |db: &Db| db.remote_of("s").unwrap().unwrap().files_at;
        db.remote_files_here("x", 7).unwrap();
        db.remote_set_state("x", super::super::SLEEPING, "")
            .unwrap();
        assert_eq!(files(&db), 7);
        db.remote_set_state("x", super::super::RUNNING, "").unwrap();
        assert_eq!(files(&db), 0);
    }

    #[test]
    fn access_is_taken_back_soon_and_then_every_five_minutes() {
        let waits: Vec<u64> = (1..=8).map(retry_after).collect();
        assert_eq!(waits, [5, 10, 20, 40, 80, 160, 300, 300]);
        assert_eq!(retry_after(u32::MAX), 300);
    }

    #[test]
    fn the_list_says_what_is_left_at_sail() {
        let failed = Some((1_700_000_000, "Sail answered 409: in use".to_string()));
        assert_eq!(left_text(&[], failed.clone()), "");
        let names = ["TOKEN_A".to_string(), "TOKEN_B".to_string()];
        let still = "May still be at Sail: TOKEN_A, TOKEN_B. orchestra watch is removing them.";
        assert_eq!(left_text(&names, None), format!("{still}\n"));
        let text = left_text(&names, failed);
        assert!(
            text.starts_with(&format!("{still} Last try 2023-11-1")),
            "{text}"
        );
        assert!(text.ends_with(": Sail answered 409: in use.\n"), "{text}");
    }

    #[test]
    fn the_watcher_waits_for_work_but_not_when_it_hangs() {
        let now = 100_000;
        assert!(!runs(0, now), "none runs");
        assert!(runs(now, now) && runs(now - 600, now));
        assert!(!runs(now - 601, now));
    }

    #[test]
    fn only_our_boxes_without_a_session_end() {
        let now = 10_000;
        let info = |id: &str, external: &str, age: u64| BoxInfo {
            id: id.into(),
            external_id: external.into(),
            created_at: now - age,
            ..Default::default()
        };
        let row = |external: &str, session: &str, ended: u64| RemoteBox {
            external_id: external.into(),
            session_id: session.into(),
            ended_at: ended,
            ..Default::default()
        };
        let boxes = [
            info("live", "me:s1:1", 5000),
            info("foreign", "you:s1:1", 5000),
            info("foreign2", "me2:s1:1", 5000),
            info("unnamed", "", 5000),
            info("own", "me:s9:1", 5000),
            info("young", "me:s9:2", 60),
            info("no-row", "me:s9:3", 5000),
            info("ended-row", "me:s1:0", 5000),
            info("no-session", "me:gone:1", 5000),
            BoxInfo {
                created_at: 0,
                ..info("unknown-age", "me:s9:4", 0)
            },
        ];
        let rows = [
            row("me:s1:1", "s1", 0),
            row("me:s1:0", "s1", 50),
            row("me:gone:1", "gone", 0),
        ];
        let ids = HashSet::from(["s1".to_string()]);
        let ended: Vec<&str> = to_end(&boxes, &rows, &ids, "me", Some("own"), now)
            .iter()
            .map(|b| b.id.as_str())
            .collect();
        assert_eq!(ended, ["no-row", "ended-row", "no-session"]);
    }
}
