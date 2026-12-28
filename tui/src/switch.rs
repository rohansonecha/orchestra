// switch.rs — Move a running session to another agent or model, keeping
// its conversation.
//
//   Same agent, new model: restart the agent on its own transcript with
//   the new model (pi --continue --model, claude --resume --model,
//   codex resume -m). Nothing is converted; each agent already knows how
//   to replay its own history to a different model.
//
//   Different agent: read every segment of the conversation into the
//   neutral form (history.rs) and write it as the target agent's own
//   transcript. If the session already ran in the target agent earlier,
//   that agent's original transcript is copied and only what happened
//   since is appended — so switching Claude → pi → Claude gives Claude its
//   own untouched history back, plus the pi turns translated.
//
//   What waited in the old agent's queue is not part of the history: the new
//   agent would not answer it. It goes through the outbox (outbox.rs, `MOVED`)
//   and is typed into the new agent first of all. When a later switch cuts off
//   the answer to such a message, or the answer failed, the next agent is asked
//   to give it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use crate::codex_server;
use crate::commands;
use crate::config::{self, Config};
use crate::db::Db;
use crate::history::{self, Block, Msg, Reader, Role};
use crate::message::without_tags;
use crate::outbox;
use crate::paths;
use crate::session::{self, Backend, ClaudeProc, Origin, Segment, Session};
use crate::spawn;

/// What the user asked to switch to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub backend: Backend,
    pub model: Option<String>,
}

impl Target {
    /// `pi`, `pi:openrouter/x`, `claude`, `claude:opus`, `codex:gpt-6`.
    pub fn parse(spec: &str) -> Option<Self> {
        let spec = spec.trim();
        let (b, m) = match spec.split_once(':') {
            Some((b, m)) => (b, Some(m.trim().to_string()).filter(|m| !m.is_empty())),
            None => (spec, None),
        };
        Some(Self {
            backend: Backend::parse(b)?,
            model: m,
        })
    }

    pub fn label(&self) -> String {
        let name = match self.backend {
            Backend::Pi => "pi",
            Backend::Claude => "Claude Code",
            Backend::Codex => "Codex",
        };
        match &self.model {
            Some(m) => format!("{name} ({m})"),
            None => name.to_string(),
        }
    }

    /// Short tag for lists and cards.
    pub fn tag(&self) -> String {
        let b = match self.backend {
            Backend::Pi => "pi",
            Backend::Claude => "cc",
            Backend::Codex => "cx",
        };
        match &self.model {
            Some(m) => format!("{b}:{}", m.rsplit('/').next().unwrap_or(m)),
            None => b.to_string(),
        }
    }
}

/// A pi model pattern → its exact `provider/id` (must match one model),
/// with the pattern's `:<thinking>` suffix if it has one.
pub fn resolve_pi_model(pattern: &str) -> Result<String, String> {
    resolve_pi_model_with(pattern, &config::pi_models_matching)
}

/// `resolve_pi_model` with pi's model lookup passed in.
fn resolve_pi_model_with(
    pattern: &str,
    lookup: &dyn Fn(&str) -> Result<Vec<String>, String>,
) -> Result<String, String> {
    let mut found = lookup(pattern)?;
    let (mut name, mut suffix) = (pattern, String::new());
    // pi lists nothing for a pattern with a thinking level.
    if let Some((head, level)) = config::split_thinking(pattern).filter(|_| found.is_empty()) {
        found = lookup(head)?;
        (name, suffix) = (head, format!(":{level}"));
    }
    match found.as_slice() {
        [] => Err(format!(
            "pi knows no model matching '{pattern}' (see pi --list-models)"
        )),
        [one] => Ok(format!("{one}{suffix}")),
        many if many.iter().any(|f| f == name) => Ok(format!("{name}{suffix}")),
        many => Err(format!(
            "'{pattern}' matches {} pi models: {}",
            many.len(),
            many.join(", ")
        )),
    }
}

/// Text Rohan or an agent gave for a model → target. `claude`,
/// `codex:gpt-6` and `pi:provider/id` are explicit; anything else is looked
/// up as a pi model (fuzzy, like /model).
pub fn resolve_target(spec: &str) -> Result<Target, String> {
    resolve_target_with(spec, &resolve_pi_model)
}

/// `resolve_target` with the pi model lookup passed in.
fn resolve_target_with(
    spec: &str,
    pi_model: &dyn Fn(&str) -> Result<String, String>,
) -> Result<Target, String> {
    const FORMS: &str = "use forms like claude:opus or pi:<provider>/<model>";
    let spec = spec.trim();
    if spec.is_empty() {
        return Err(format!("no model given; {FORMS}"));
    }
    if let Some(mut t) = Target::parse(spec) {
        if t.backend == Backend::Pi {
            if let Some(m) = &t.model {
                t.model = Some(pi_model(m)?);
            }
        }
        return Ok(t);
    }
    // A pi model id can hold a `:` too, but only after its provider.
    if spec.split_once(':').is_some_and(|(b, _)| !b.contains('/')) {
        return Err(format!("unknown model {spec}; {FORMS}"));
    }
    Ok(Target {
        backend: Backend::Pi,
        model: Some(pi_model(spec)?),
    })
}

/// The model a session of a task starts on: worker --model, then the task's
/// model, then the phase's (`Db::phase_target`: the project's own for it
/// first), then the default.
pub fn start_target(
    explicit: Option<&Target>,
    task: Option<&Target>,
    phase: Option<&Target>,
    config: &Config,
) -> Target {
    explicit
        .or(task)
        .or(phase)
        .cloned()
        .unwrap_or_else(|| Target {
            backend: config.default_backend,
            model: config.model_for(config.default_backend),
        })
}

pub(crate) fn newest(files: impl Iterator<Item = PathBuf>) -> Option<PathBuf> {
    files
        .filter_map(|p| Some((std::fs::metadata(&p).ok()?.modified().ok()?, p)))
        .max_by_key(|(t, _)| *t)
        .map(|(_, p)| p)
}

pub(crate) fn jsonl_in(dir: &Path) -> impl Iterator<Item = PathBuf> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
}

/// The current agent's own transcript for this session, if it has one yet.
pub fn native_transcript(sess: &Session) -> Option<PathBuf> {
    match sess.backend {
        Backend::Pi => newest(jsonl_in(&sess.pi_session_dir())),
        Backend::Claude => {
            let id = sess.external_id.as_ref().unwrap_or(&sess.id);
            claude_transcript(&sess.worktree_path, id)
        }
        Backend::Codex => {
            let mut files = Vec::new();
            codex_rollouts(&paths::codex_dir().join("sessions"), 4, &mut files);
            match &sess.external_id {
                Some(id) => files
                    .into_iter()
                    .find(|p| p.to_string_lossy().contains(id.as_str())),
                None => discover_codex_thread(&sess.worktree_path, sess.created_at).map(|(_, p)| p),
            }
        }
    }
}

/// The transcript of the Claude Code session `id`: in the folder of `cwd`, or
/// of any other directory.
pub fn claude_transcript(cwd: &str, id: &str) -> Option<PathBuf> {
    let direct = history::claude_project_dir(cwd).join(format!("{id}.jsonl"));
    if direct.exists() {
        return Some(direct);
    }
    std::fs::read_dir(paths::claude_projects_dir())
        .ok()?
        .flatten()
        .map(|d| d.path().join(format!("{id}.jsonl")))
        .find(|p| p.exists())
}

/// Seconds before a transcript that was not found is looked for again.
const LOOK_AGAIN_SECS: u64 = 30;

/// Where a transcript was found, or when it was not.
type Found = Result<PathBuf, u64>;

/// `native_transcript`, remembered: Codex's needs a walk through all
/// its files, and Claude Code's can need one through every project. A new
/// transcript can be missed for `LOOK_AGAIN_SECS`.
pub(crate) fn transcript(s: &Session) -> Option<PathBuf> {
    if s.backend == Backend::Pi {
        return native_transcript(s);
    }
    static FOUND: Mutex<Option<HashMap<String, Found>>> = Mutex::new(None);
    let lock = || FOUND.lock().unwrap_or_else(|e| e.into_inner());
    let key = format!(
        "{} {} {}",
        s.backend.as_str(),
        s.id,
        s.external_id.as_deref().unwrap_or("")
    );
    let now = session::unix_now();
    match lock().get_or_insert_default().get(&key) {
        Some(Ok(p)) if p.exists() => return Some(p.clone()),
        Some(Err(at)) if now.saturating_sub(*at) < LOOK_AGAIN_SECS => return None,
        _ => {}
    }
    let found = native_transcript(s);
    lock()
        .get_or_insert_default()
        .insert(key, found.clone().ok_or(now));
    found
}

/// The API error the session's last turn ended on. Only for a session whose
/// agent runs and whose pane is idle: an agent that is retrying also has the
/// error as its last line. `procs`: `session::claude_procs`, read once for
/// all the sessions of a board.
pub(crate) fn turn_error(sess: &Session, procs: &[ClaudeProc]) -> Option<String> {
    turn_error_at(sess.backend, &transcript(&session::followed(sess, procs))?)
}

/// What `turn_error_at` read: each transcript's error, and its mtime then.
type Errors = HashMap<PathBuf, (SystemTime, Option<String>)>;

/// `history::turn_error`, remembered: a transcript that did not change is
/// read once.
pub(crate) fn turn_error_at(backend: Backend, path: &Path) -> Option<String> {
    static ERRORS: Mutex<Option<Errors>> = Mutex::new(None);
    let lock = || ERRORS.lock().unwrap_or_else(|e| e.into_inner());
    let written = std::fs::metadata(path).ok()?.modified().ok()?;
    if let Some((at, error)) = lock().get_or_insert_default().get(path) {
        if *at == written {
            return error.clone();
        }
    }
    let error = history::turn_error(backend, path);
    lock()
        .get_or_insert_default()
        .insert(path.into(), (written, error.clone()));
    error
}

fn codex_rollouts(dir: &Path, depth: u32, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() && depth > 0 {
            codex_rollouts(&p, depth - 1, out);
        } else if p.extension().is_some_and(|x| x == "jsonl") {
            out.push(p);
        }
    }
}

/// The Codex thread a session orchestra started belongs to: Codex picks
/// its own id, so this is the first top-level thread started in the
/// session's directory after the session was created. Several sessions can
/// share a directory (everything started from ~), so "newest in this
/// directory" would pick the wrong one.
/// Only a guess, for what orchestra shows; `codex_server::own_thread` says what may be saved.
fn discover_codex_thread(cwd: &str, created_at: u64) -> Option<(String, PathBuf)> {
    discover_codex_thread_in(&paths::codex_dir(), cwd, created_at)
}

fn discover_codex_thread_in(
    codex_home: &Path,
    cwd: &str,
    created_at: u64,
) -> Option<(String, PathBuf)> {
    codex_threads_in(codex_home, cwd)
        .into_iter()
        .filter(|(ts, _, _)| may_have_started(created_at, *ts))
        .min_by_key(|(ts, _, _)| *ts)
        .map(|(_, id, p)| (id, p))
}

/// Whether a session made at `created_at` can have started a thread at `ts`. A
/// little slack: the session's clock starts just before codex.
pub(crate) fn may_have_started(created_at: u64, ts: i64) -> bool {
    ts + 5 >= created_at as i64
}

/// The top-level Codex threads started in `cwd`: when, id and file.
pub(crate) fn codex_threads(cwd: &str) -> Vec<(i64, String, PathBuf)> {
    codex_threads_in(&paths::codex_dir(), cwd)
}

fn codex_threads_in(codex_home: &Path, cwd: &str) -> Vec<(i64, String, PathBuf)> {
    // Codex may record the real path of a folder reached through a symlink.
    let real = |p: &str| std::fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p));
    let real_cwd = real(cwd);
    let mut files = Vec::new();
    codex_rollouts(&codex_home.join("sessions"), 4, &mut files);
    files
        .into_iter()
        .filter_map(|p| {
            use std::io::BufRead;
            let line = std::io::BufReader::new(std::fs::File::open(&p).ok()?)
                .lines()
                .next()?
                .ok()?;
            let v: serde_json::Value = serde_json::from_str(&line).ok()?;
            let m = v.get("payload")?;
            let recorded = m.get("cwd")?.as_str()?;
            if (recorded != cwd && real(recorded) != real_cwd)
                || m.get("parent_thread_id").is_some_and(|x| !x.is_null())
                || m.get("source").is_some_and(|x| x.is_object())
            {
                return None;
            }
            let ts = chrono::DateTime::parse_from_rfc3339(m.get("timestamp")?.as_str()?)
                .ok()?
                .timestamp();
            let id = m.get("id")?.as_str()?.to_string();
            Some((ts, id, p))
        })
        .collect()
}

/// Rough character budget for a model's context: pi's model table gives
/// the window; leave room for the system prompt, tools and the reply.
fn budget_chars(t: &Target) -> usize {
    let tokens = match t.backend {
        Backend::Pi => t
            .model
            .as_deref()
            .and_then(pi_context_window)
            .unwrap_or(128_000),
        Backend::Claude => 200_000,
        Backend::Codex => 200_000,
    };
    tokens * 3 / 2 // ≈ 0.5 of the window at ~3 chars/token
}

/// Context window (tokens) of a pi model, from `pi --list-models`.
fn pi_context_window(model: &str) -> Option<usize> {
    let text = config::pi_list_models(Some(model)).ok()?;
    let (provider, id) = model.split_once('/')?;
    text.lines().find_map(|l| {
        let cols: Vec<&str> = l.split_whitespace().collect();
        (cols.len() > 2 && cols[0] == provider && cols[1] == id)
            .then(|| parse_tokens(cols[2]))
            .flatten()
    })
}

/// "131.1K" / "1M" / "32768" → tokens.
fn parse_tokens(s: &str) -> Option<usize> {
    let (num, mul) = match s.chars().last()? {
        'K' | 'k' => (&s[..s.len() - 1], 1_000.0),
        'M' | 'm' => (&s[..s.len() - 1], 1_000_000.0),
        _ => (s, 1.0),
    };
    num.parse::<f64>().ok().map(|n| (n * mul) as usize)
}

/// The whole conversation so far, in order, from every segment. What waited in
/// a Claude Code's queue is not in it (see `Switched::queued`).
fn gather(segments: &[Segment], reader: Reader) -> std::io::Result<Vec<Msg>> {
    let mut all = Vec::new();
    for seg in segments {
        let path = Path::new(&seg.path);
        if path.exists() {
            all.extend(history::read(seg.backend, path, seg.seed, reader)?);
        }
    }
    Ok(all)
}

/// The session's conversation as its agent sees it (all segments, or just
/// the current agent's transcript if it never switched; a compacted Claude
/// transcript from its summary on). Read-only.
pub fn conversation(sess: &Session) -> std::io::Result<Vec<Msg>> {
    conversation_for(sess, Reader::Agent)
}

/// The session's whole conversation for a person to read, including what
/// came before any compaction. Read-only.
pub fn conversation_for_human(sess: &Session) -> std::io::Result<Vec<Msg>> {
    conversation_for(sess, Reader::Human)
}

fn conversation_for(sess: &Session, reader: Reader) -> std::io::Result<Vec<Msg>> {
    gather(&transcripts(sess), reader)
}

/// The files the session's conversation is in, in order. The last one is
/// its current agent's.
pub fn transcripts(sess: &Session) -> Vec<Segment> {
    let mut segs = sess.segments.clone();
    match (native_transcript(sess), segs.last_mut()) {
        (Some(p), Some(last)) if last.backend == sess.backend => {
            last.path = p.to_string_lossy().to_string()
        }
        (Some(p), None) => segs.push(Segment {
            backend: sess.backend,
            model: None,
            path: p.to_string_lossy().to_string(),
            seed: 0,
        }),
        _ => {}
    }
    segs
}

/// Give `dst` (a new session on the same agent) a copy of `src`'s
/// conversation, so the two can diverge: pi and Claude Code get a copy of
/// the agent's own transcript; Codex a rewritten one.
pub fn branch_conversation(src: &Session, dst: &mut Session) -> Result<usize, String> {
    let native = native_transcript(src).ok_or("the session has no conversation yet")?;
    if src.backend == Backend::Codex {
        dst.origin = Origin::Resumed;
        let msgs = history::normalize(conversation(src).map_err(|e| e.to_string())?);
        let n = msgs.len();
        let (id, _) = history::write_codex(&msgs, &dst.worktree_path).map_err(|e| e.to_string())?;
        dst.external_id = Some(id);
        return Ok(n);
    }
    branch_from_path(src.backend, &native, dst)
}

/// Fork a single transcript file at `native` into `dst` on the same agent.
pub fn branch_from_path(
    backend: Backend,
    native: &Path,
    dst: &mut Session,
) -> Result<usize, String> {
    dst.origin = Origin::Resumed;
    match backend {
        Backend::Pi => {
            let dir = dst.pi_session_dir();
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let file = dir.join(native.file_name().ok_or("bad transcript path")?);
            std::fs::copy(native, &file).map_err(|e| e.to_string())?;
            dst.external_id = None;
            Ok(history::pi_entry_count(&file))
        }
        Backend::Claude => {
            let id = uuid::Uuid::new_v4().to_string();
            let file = history::claude_project_dir(&dst.worktree_path).join(format!("{id}.jsonl"));
            history::fork_claude(native, &file, &id).map_err(|e| e.to_string())?;
            dst.external_id = Some(id);
            Ok(history::line_count(&file))
        }
        Backend::Codex => {
            let seg = Segment {
                backend: Backend::Codex,
                model: None,
                path: native.to_string_lossy().to_string(),
                seed: 0,
            };
            let msgs =
                history::normalize(gather(&[seg], Reader::Agent).map_err(|e| e.to_string())?);
            let n = msgs.len();
            let (id, _) =
                history::write_codex(&msgs, &dst.worktree_path).map_err(|e| e.to_string())?;
            dst.external_id = Some(id);
            Ok(n)
        }
    }
}

/// The right to switch session `id`, held until dropped; None while any
/// process (another window, the web GUI) switches it. Hold it from before
/// the session is read until its agent is restarted and saved.
///
/// Tried for `LOCK_WAIT`: `outbox::requeue` holds it for a moment too.
pub fn try_lock(id: &str) -> Result<Option<crate::lead::LockFile>, String> {
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        let lock = crate::lead::try_lock(&format!("switch-{id}"))?;
        if lock.is_some() || Instant::now() >= deadline {
            return Ok(lock);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// How long `try_lock` waits before it takes the lock as held by a switch.
const LOCK_WAIT: Duration = Duration::from_millis(200);

/// Give `switched` the name and title its session has now (`now`): it may
/// have been renamed during the switch.
pub fn keep_name(switched: &mut Session, now: &Session) {
    switched.name = now.name.clone();
    switched.title = now.title.clone();
}

/// Why `restart` left no agent running.
#[derive(Debug, PartialEq, Eq)]
enum RestartError {
    /// The session was deleted meanwhile.
    Deleted,
    /// Saved on its new agent, which did not start.
    NotStarted(String),
}

/// Save a switched session, end the agent of `old`, the session before the
/// switch, and start the new one.
fn restart(sess: &mut Session, old: &Session) -> Result<(), RestartError> {
    sess.state = session::SessionState::Initializing;
    sess.stopped = None;
    // Before the old agent stops: whoever resumes the session in between
    // then starts the new one.
    if !session::save_agent(sess) {
        return Err(RestartError::Deleted);
    }
    let not_started = |sess: &mut Session, e| {
        sess.state = session::SessionState::Completed;
        if !session::save_agent(sess) {
            return RestartError::Deleted;
        }
        RestartError::NotStarted(e)
    };
    let _folder = match crate::folder::lock(sess) {
        Ok(lock) => lock,
        Err(e) => return Err(not_started(sess, e)),
    };
    // A cleanup that was waited for stopped it, and saved the branch its
    // folder was on (`left_branch`).
    if !session::update(sess, |s| s.stopped = None) {
        return Err(RestartError::Deleted);
    }
    if let Err(e) = crate::folder::ensure(sess) {
        return Err(not_started(sess, e));
    }
    commands::end_agent(old);
    let _ = std::fs::remove_file(session::ready_marker(&sess.name));
    let started = session::spawn(sess);
    if !session::save_agent(sess) {
        // Deleted while it started: no list would show it.
        session::kill_tmux(&sess.name);
        let _ = std::fs::remove_file(session::ready_marker(&sess.name));
        return Err(RestartError::Deleted);
    }
    started.map_err(|e| RestartError::NotStarted(e.to_string()))
}

/// How long a switch waits for a message on its way to the old agent.
const MESSAGE_WAIT: Duration = Duration::from_secs(60);

/// Why `switch_when_free` did not end with the new agent running.
#[derive(Debug, PartialEq, Eq)]
pub enum SwitchError {
    /// Not switched: the session is as it was.
    Failed(String),
    /// The session was deleted meanwhile.
    Deleted,
    /// Switched and saved, but the new agent did not start.
    NotStarted { summary: String, error: String },
}

/// `switch` the saved session of `sess` and restart its agent, but not while a
/// message is on its way to the old one, for at most `MESSAGE_WAIT`: the new
/// agent gets that message with the history, or, when it waited in the queue
/// of the old one, as its first message, sent on a thread of its own. The same
/// for a prompt to answer such a message when this switch cuts off its answer,
/// or its answer failed.
/// `waits` is called once, when it has to wait. A session stopped meanwhile
/// stays stopped, on the new agent; its messages are held until it runs.
/// Returns a one-line summary.
pub fn switch_when_free(
    sess: &mut Session,
    target: &Target,
    waits: impl FnOnce(),
) -> Result<String, SwitchError> {
    let id = sess.id.clone();
    let saved = || spawn::find_session(&id).ok_or(SwitchError::Deleted);
    let stopped = saved()?.stopped;
    let deadline = Instant::now() + MESSAGE_WAIT;
    let mut waits = Some(waits);
    let lock = loop {
        // By its name now: it may be renamed meanwhile.
        let name = saved()?.name;
        let lock = commands::try_stop_lock(&name);
        if lock.is_some() && saved()?.name != name {
            // Renamed in between: this lock is on the old name.
            continue;
        }
        if lock.is_some() || Instant::now() >= deadline {
            break lock;
        }
        if let Some(waits) = waits.take() {
            waits();
        }
        std::thread::sleep(Duration::from_millis(250));
    };
    *sess = saved()?;
    let cut = cut_off(sess);
    let mut old = sess.clone_for_read();
    // Its thread is unclear: its turn is not ended, and Codex goes on to what is
    // in its queue.
    let goes_on = codex_server::own_thread(sess).is_err();
    let done = switch(sess, target).map_err(SwitchError::Failed)?;
    let Switched {
        summary,
        queued,
        from,
    } = done;
    // After the time limit nothing holds the lock: it may have changed again.
    let now = saved()?;
    keep_name(sess, &now);
    keep_name(&mut old, &now);
    // `orchestra rename` moves the worktree and its branch too.
    sess.worktree_path = now.worktree_path;
    sess.branch = now.branch;
    let not_kept =
        |e: String| SwitchError::Failed(format!("could not keep the queued messages: {e}"));
    let db = Db::open_default().map_err(not_kept)?;
    if cut {
        // The agent had that message: only its answer is missing.
        forget_failed(&db, sess);
    }
    // Before the session is saved and the old agent stops, whose queue ends
    // with it.
    let prompt = (sess.carried.as_deref())
        .filter(|_| cut)
        .map(continue_prompt);
    let store = |queued: &[String], from: &[outbox::OutRow], prompt: Option<&str>, state: &str| {
        let insert = outbox::IfGone::Insert;
        outbox::store_moved(&db, &sess.id, queued, from, prompt, state, insert)
            .map_err(|e| not_kept(e.to_string()))
    };
    let moved = if goes_on && !from.is_empty() {
        store(&queued, &from, None, outbox::FAILED)?;
        store(&[], &[], prompt.as_deref(), outbox::SENDING)?
    } else {
        store(&queued, &from, prompt.as_deref(), outbox::SENDING)?
    };
    let moved = moved.map(|(id, text)| {
        sess.carried = Some(text);
        id
    });
    let hold = || {
        if let Some(id) = &moved {
            outbox::hold_moved(&db, id);
        }
    };
    let deleted = || {
        let _ = db.outbox_remove_session(&id);
        SwitchError::Deleted
    };
    if now.stopped.is_some() && now.stopped != stopped {
        sess.stopped = now.stopped;
        sess.state = session::SessionState::Completed;
        if !session::save_agent(sess) {
            return Err(deleted());
        }
        hold();
        return Ok(format!("{summary} (stopped, as you asked)"));
    }
    match restart(sess, &old) {
        Ok(()) => {}
        Err(RestartError::Deleted) => return Err(deleted()),
        Err(RestartError::NotStarted(error)) => {
            hold();
            return Err(SwitchError::NotStarted { summary, error });
        }
    }
    if sess.remote {
        // The local transcript can lag: it does not say what the agent had.
        outbox::fail_queued(&db, sess);
    }
    // One that the agent before did not take goes before the new one: also
    // what waited in the queue of a pi or Codex that is the same agent now.
    let older = (db.outbox_moved(&id).iter()).any(|r| moved.as_deref() != Some(r.id.as_str()))
        || !db.outbox_queued(&id).is_empty();
    if older {
        hold();
    }
    // Sending takes this lock too.
    drop(lock);
    match moved {
        Some(row) if !older => {
            let work = crate::handover::work();
            std::thread::spawn(move || {
                let _work = work;
                outbox::send_moved(&id, &row)
            });
        }
        _ if older => {
            let mut sess = sess.clone_for_read();
            let work = crate::handover::work();
            std::thread::spawn(move || {
                let _work = work;
                outbox::moved_first(&mut sess)
            });
        }
        _ => {}
    }
    Ok(summary)
}

/// How `continue_prompt` starts.
const CUT_OFF: &str = "[orchestra] A switch cut off the answer";
/// How many characters of the message it names.
const NAMED_CHARS: usize = 100;

/// What the next agent is told when a switch cut off the answer to the moved
/// message `carried`, which its history has: one line. When `carried` is such
/// a prompt itself, the same one: it names the message that has no answer.
fn continue_prompt(carried: &str) -> String {
    if carried.starts_with(CUT_OFF) {
        return carried.lines().next().unwrap_or_default().to_string();
    }
    let text = crate::app::flat(carried);
    let mut start: String = text.chars().take(NAMED_CHARS).collect();
    if start.len() < text.len() {
        start.push('…');
    }
    format!(
        "{CUT_OFF} to my message that begins \"{start}\". Answer it now, and anything I wrote \
         after it that has no answer yet; do not repeat work that is already done."
    )
}

/// What an agent did with the message that a switch handed to it.
#[derive(Debug, PartialEq, Eq)]
enum Turn {
    /// Its conversation has no message of the user yet.
    NoPrompt,
    /// The last message is another one.
    Other,
    /// It has the message, and nothing after it.
    Untouched,
    /// It wrote something after the message.
    Begun,
    /// It took in a newer message before it had answered.
    Steered,
}

fn turn_of(msgs: &[Msg], carried: &str) -> Turn {
    // Every text of the user, by message and block, newest first.
    let mut texts = msgs.iter().enumerate().rev().flat_map(|(m, msg)| {
        let blocks = msg.blocks.iter().enumerate().rev();
        blocks.filter_map(move |(b, block)| match block {
            Block::Text(t) if msg.role == Role::User => Some((m, b, t)),
            _ => None,
        })
    });
    let same = |t: &str| commands::squash(&without_tags(t));
    let carried = same(carried);
    let Some((last, b, text)) = texts.next() else {
        return Turn::NoPrompt;
    };
    if same(text) == carried {
        let nothing_after = last + 1 == msgs.len() && b + 1 == msgs[last].blocks.len();
        return match nothing_after {
            true => Turn::Untouched,
            false => Turn::Begun,
        };
    }
    let Some((first, ..)) = texts.find(|(_, _, t)| same(t) == carried) else {
        return Turn::Other;
    };
    // An answer that ends in text ended the turn; before a tool call it goes on.
    let answered = msgs[first..last]
        .iter()
        .any(|m| m.role == Role::Assistant && matches!(m.blocks.last(), Some(Block::Text(_))));
    match answered {
        true => Turn::Other,
        false => Turn::Steered,
    }
}

/// How long `cut_off` waits for an agent that just got the message.
const TURN_WAIT: Duration = Duration::from_secs(3);

/// Whether stopping the agent of `sess` now leaves the message that a switch
/// handed to it without an answer: it is at work on it, or it failed on it.
fn cut_off(sess: &Session) -> bool {
    let Some(carried) = &sess.carried else {
        return false;
    };
    // Not typed yet: the next agent gets the message itself.
    let waits = Db::open_default().is_ok_and(|db| !db.outbox_moved(&sess.id).is_empty());
    if waits || !commands::agent_alive(&sess.name) {
        return false;
    }
    let seed = (sess.segments.last())
        .filter(|s| s.backend == sess.backend)
        .map_or(0, |s| s.seed);
    let deadline = Instant::now() + TURN_WAIT;
    loop {
        let path = native_transcript(sess);
        let idle = || crate::app::pane_state(&sess.name) == crate::app::PaneState::Idle;
        let cut = path.and_then(|p| cut_off_at(sess.backend, &p, seed, carried, idle));
        if let Some(cut) = cut {
            return cut;
        }
        // Its transcript or its screen may be a moment behind.
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// `cut_off` by the transcript at `path`, whose own turns start at `seed`, and
/// by whether the agent is `idle`, asked after the transcript was read. None
/// when it cannot be told yet.
fn cut_off_at(
    backend: Backend,
    path: &Path,
    seed: usize,
    carried: &str,
    idle: impl FnOnce() -> bool,
) -> Option<bool> {
    let msgs = history::read(backend, path, seed, Reader::Agent).ok()?;
    let turn = turn_of(&msgs, carried);
    match turn {
        Turn::NoPrompt => return None,
        Turn::Other => return Some(false),
        // Rohan stopped the answer, then wrote the newer message.
        Turn::Steered if history::interrupted_after(backend, path, carried) => {
            return Some(false);
        }
        Turn::Untouched | Turn::Begun | Turn::Steered => {}
    }
    // Not after an interrupt of Rohan: that is no error.
    if !idle() || history::turn_error(backend, path).is_some() {
        return Some(true);
    }
    (turn != Turn::Untouched).then_some(false)
}

/// Drop the rows of the message that `sess`'s agent had although orchestra
/// could not see that it took it.
fn forget_failed(db: &Db, sess: &Session) {
    for r in db.outbox_rows() {
        let had = r.session_id == sess.id
            && r.kind == outbox::MOVED
            && r.state == outbox::FAILED
            && Some(r.message().plain()) == sess.carried;
        if had {
            let _ = db.outbox_remove(&r.id);
        }
    }
}

/// The messages that wait in the queue of a busy Claude Code, whose transcript
/// is `path`: its history does not have them. `segment` is the part of the
/// conversation that is in it; what was queued before that part began went
/// along with an earlier switch.
fn still_queued(path: &Path, segment: Option<&Segment>) -> Vec<String> {
    let from = segment
        .filter(|s| s.backend == Backend::Claude)
        .map_or(0, |s| s.seed);
    history::claude_unsent(path, from, session::unix_now())
}

/// What `switch` did.
pub struct Switched {
    /// One line for the status bar.
    pub summary: String,
    /// What waited in the queue of the agent that is left, oldest first: not in
    /// the new history. Empty for the same agent, which gets it when it starts
    /// again (`orchestra claude-open`, `outbox::requeue`).
    pub queued: Vec<String>,
    /// The `QUEUED` rows whose texts are in `queued`.
    pub from: Vec<outbox::OutRow>,
}

/// Switch `sess` (state only — the caller restarts its tmux session).
pub fn switch(sess: &mut Session, target: &Target) -> Result<Switched, String> {
    let refused = sess
        .remote
        .then(|| crate::remote::setup::refusal_for(target.backend));
    if let Some(e) = refused.flatten() {
        return Err(e);
    }
    let from = Target {
        backend: sess.backend,
        model: sess.model.clone(),
    }
    .label();

    // Same agent: just a model change on the agent's own transcript.
    if target.backend == sess.backend {
        if native_transcript(sess).is_some() {
            // Resume the transcript instead of starting a new one.
            sess.origin = Origin::Resumed;
            if sess.external_id.is_none() {
                sess.external_id = match sess.backend {
                    Backend::Claude => Some(sess.id.clone()),
                    Backend::Codex => codex_server::own_thread(sess).ok().flatten(),
                    Backend::Pi => None,
                };
            }
        }
        sess.model = target.model.clone();
        return Ok(Switched {
            summary: format!("{from} → {}: same conversation, new model", target.label()),
            queued: Vec::new(),
            from: Vec::new(),
        });
    }

    let current = native_transcript(sess);
    // Record where we are before leaving.
    if sess.segments.is_empty() {
        if let Some(p) = &current {
            sess.segments.push(Segment {
                backend: sess.backend,
                model: sess.model.clone(),
                path: p.to_string_lossy().to_string(),
                seed: 0,
            });
        }
    } else if let (Some(last), Some(p)) = (sess.segments.last_mut(), &current) {
        // pi may have started a new file in its dir; follow it.
        if last.backend == sess.backend {
            last.path = p.to_string_lossy().to_string();
        }
    }

    let (queued, waiting) = match (&current, sess.backend) {
        (Some(p), Backend::Claude) => (still_queued(p, sess.segments.last()), Vec::new()),
        (None, Backend::Claude) => (Vec::new(), Vec::new()),
        _ => {
            let rows = outbox::settle_queued(&Db::open_default()?, sess);
            (rows.iter().map(|r| r.message().plain()).collect(), rows)
        }
    };

    let cwd = sess.worktree_path.clone();
    // Reuse the target agent's own earlier transcript if there is one.
    let reuse = sess
        .segments
        .iter()
        .rposition(|s| s.backend == target.backend && Path::new(&s.path).exists());
    let (base, later): (Option<Segment>, &[Segment]) = match reuse {
        Some(i) => (Some(sess.segments[i].clone()), &sess.segments[i + 1..]),
        None => (None, &sess.segments[..]),
    };
    let mut msgs = gather(later, Reader::Agent).map_err(|e| format!("reading history: {e}"))?;
    if base.is_none() {
        msgs = history::fit_budget(history::normalize(msgs), budget_chars(target));
    }
    msgs.extend(history::handoff_note(&from, &target.label()));
    let msgs = history::normalize(msgs);
    let n_msgs = msgs.len();

    let new_seg = match target.backend {
        Backend::Pi => {
            let dir = sess.pi_session_dir();
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let ts = chrono::Utc::now().format("%Y-%m-%dT%H-%M-%S-%3fZ");
            let file = dir.join(format!("{ts}_{}.jsonl", uuid::Uuid::new_v4()));
            // Built under .part and renamed when complete, so an interrupted
            // switch never leaves a half-written session behind.
            let part = history::part_path(&file);
            let parent = match &base {
                Some(b) => {
                    std::fs::copy(&b.path, &part).map_err(|e| e.to_string())?;
                    history::pi_leaf(&part)
                }
                None => None,
            };
            history::append_pi(&part, &msgs, &cwd, parent, target.model.as_deref())
                .map_err(|e| e.to_string())?;
            std::fs::rename(&part, &file).map_err(|e| e.to_string())?;
            let seed = history::pi_entry_count(&file);
            sess.origin = Origin::Resumed;
            sess.external_id = None;
            Segment {
                backend: Backend::Pi,
                model: target.model.clone(),
                path: file.to_string_lossy().to_string(),
                seed,
            }
        }
        Backend::Claude => {
            let id = uuid::Uuid::new_v4().to_string();
            let file = history::claude_project_dir(&cwd).join(format!("{id}.jsonl"));
            let part = history::part_path(&file);
            let parent = match &base {
                Some(b) => {
                    history::fork_claude(Path::new(&b.path), &part, &id)
                        .map_err(|e| e.to_string())?;
                    history::claude_leaf(&part)
                }
                None => None,
            };
            history::append_claude(
                &part,
                &history::claude_ready(msgs),
                &cwd,
                &id,
                parent,
                target.model.as_deref(),
            )
            .map_err(|e| e.to_string())?;
            std::fs::rename(&part, &file).map_err(|e| e.to_string())?;
            let seed = history::line_count(&file);
            sess.origin = Origin::Resumed;
            sess.external_id = Some(id);
            Segment {
                backend: Backend::Claude,
                model: target.model.clone(),
                path: file.to_string_lossy().to_string(),
                seed,
            }
        }
        Backend::Codex => {
            // Codex rollouts are rewritten in full each time (their
            // metadata ties a file to one thread id).
            let msgs = if base.is_some() {
                let mut all = gather(&sess.segments, Reader::Agent).map_err(|e| e.to_string())?;
                all = history::fit_budget(history::normalize(all), budget_chars(target));
                all.extend(history::handoff_note(&from, &target.label()));
                history::normalize(all)
            } else {
                msgs
            };
            let (id, file) = history::write_codex(&msgs, &cwd).map_err(|e| e.to_string())?;
            let seed = history::line_count(&file);
            sess.origin = Origin::Resumed;
            sess.external_id = Some(id);
            Segment {
                backend: Backend::Codex,
                model: target.model.clone(),
                path: file.to_string_lossy().to_string(),
                seed,
            }
        }
    };
    let how = if base.is_some() {
        "its own earlier transcript + new turns"
    } else {
        "converted history"
    };
    sess.segments.push(new_seg);
    sess.backend = target.backend;
    sess.model = target.model.clone();
    Ok(Switched {
        summary: format!("{from} → {}: {n_msgs} messages ({how})", target.label()),
        queued,
        from: waiting,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deleted_session_is_not_restarted() {
        let mut s = Session::new("gone-2".into(), "p".into(), "/tmp".into(), Backend::Claude);
        let old = s.clone_for_read();
        assert_eq!(restart(&mut s, &old), Err(RestartError::Deleted));
        assert!(!paths::sessions_dir().join("gone-2").exists());
    }

    /// A row of Claude Code's queue, written now.
    fn queue_row(operation: &str, text: &str) -> serde_json::Value {
        serde_json::json!({"type": "queue-operation", "operation": operation,
            "timestamp": chrono::Utc::now().to_rfc3339(), "content": text})
    }

    fn user_row(uuid: &str, text: &str) -> serde_json::Value {
        serde_json::json!({"type": "user", "uuid": uuid,
            "message": {"role": "user", "content": text}})
    }

    /// A Claude session in `tmp`, a folder of its own under the tests' home.
    fn claude_with(name: &str, tmp: &Path, rows: &[serde_json::Value]) -> Session {
        let cwd = tmp.to_string_lossy().to_string();
        let dir = history::claude_project_dir(&cwd);
        std::fs::create_dir_all(&dir).unwrap();
        let s = Session::new(name.into(), "p".into(), cwd, Backend::Claude);
        let text: String = rows.iter().map(|r| format!("{r}\n")).collect();
        std::fs::write(dir.join(format!("{}.jsonl", s.id)), text).unwrap();
        s
    }

    /// One with "still waiting" in its queue.
    fn claude_with_a_queue(name: &str, tmp: &Path) -> Session {
        let rows = [
            user_row("u1", "start"),
            queue_row("enqueue", "still waiting"),
        ];
        claude_with(name, tmp, &rows)
    }

    /// Switch `s` to `target`: what was queued, the new agent's file and what
    /// is in it.
    fn switched(s: &mut Session, target: &str) -> (Vec<String>, PathBuf, String) {
        let done = switch(s, &Target::parse(target).unwrap()).unwrap();
        let path = PathBuf::from(&s.segments.last().unwrap().path);
        let text = std::fs::read_to_string(&path).unwrap();
        (done.queued, path, text)
    }

    fn remove_files(s: &Session) {
        std::fs::remove_dir_all(history::claude_project_dir(&s.worktree_path)).unwrap();
        std::fs::remove_dir_all(s.pi_session_dir()).unwrap();
    }

    #[test]
    fn messages_queued_in_claude_go_along_once() {
        let tmp = tempfile::tempdir().unwrap();
        let rows = [
            user_row("u1", "start"),
            queue_row("enqueue", "taken in"),
            queue_row("enqueue", "still waiting"),
            queue_row("remove", "taken in"),
            user_row("u2", "taken in"),
        ];
        let mut s = claude_with("queued-1", tmp.path(), &rows);
        // `user_row` has no time, so it does not close the later message.
        let (first, _, pi) = switched(&mut s, "pi");
        let (second, _, claude) = switched(&mut s, "claude");
        let (third, _, again) = switched(&mut s, "pi");
        remove_files(&s);
        assert_eq!(first, ["still waiting"]);
        assert!(second.is_empty() && third.is_empty());
        for text in [&pi, &claude, &again] {
            assert_eq!(text.matches("still waiting").count(), 0);
        }
        assert_eq!(pi.matches("taken in").count(), 1);
        assert_eq!(again.matches("taken in").count(), 1);
    }

    #[test]
    fn a_queued_message_reaches_a_third_agent() {
        // Through the outbox, not through the histories.
        let tmp = tempfile::tempdir().unwrap();
        let mut s = claude_with_a_queue("queued-2", tmp.path());
        let (first, _, pi) = switched(&mut s, "pi");
        let (second, file, codex) = switched(&mut s, "codex");
        std::fs::remove_file(&file).unwrap();
        remove_files(&s);
        assert_eq!(first, ["still waiting"]);
        assert!(second.is_empty());
        assert!(!pi.contains("still waiting") && !codex.contains("still waiting"));
    }

    #[test]
    fn a_queued_message_comes_back_to_claude() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = claude_with_a_queue("queued-3", tmp.path());
        let (first, _, _) = switched(&mut s, "pi");
        let (second, file, claude) = switched(&mut s, "claude");
        let pending = history::claude_pending(&file);
        let (third, _, pi) = switched(&mut s, "pi");
        remove_files(&s);
        assert_eq!(first, ["still waiting"]);
        assert!(second.is_empty() && third.is_empty());
        assert!(!claude.contains("still waiting") && !pi.contains("still waiting"));
        assert!(pending.is_empty(), "{pending:?}");
    }

    #[test]
    fn what_became_of_a_moved_message() {
        let text = |role, t: &str| Msg {
            role,
            blocks: vec![Block::Text(t.into())],
        };
        let user = |t: &str| text(Role::User, t);
        let agent = |t: &str| text(Role::Assistant, t);
        let result = Msg {
            role: Role::User,
            blocks: vec![Block::Result {
                id: "c".into(),
                output: "ok".into(),
                is_error: false,
            }],
        };
        let two = |first: &str, second: &str| Msg {
            role: Role::User,
            blocks: vec![Block::Text(first.into()), Block::Text(second.into())],
        };
        let call = |t: &str| Msg {
            role: Role::Assistant,
            blocks: vec![
                Block::Text(t.into()),
                Block::Call {
                    id: "c".into(),
                    tool: history::Tool::Shell {
                        command: "ls".into(),
                    },
                },
            ],
        };
        let steered = Msg {
            role: Role::User,
            blocks: vec![result.blocks[0].clone(), Block::Text("two".into())],
        };
        let tagged = "see\n\n<pasted_content id=\"f00d\">\na\nb\n</pasted_content id=\"f00d\">\n";
        let prompt = continue_prompt("one");
        for (msgs, carried, want) in [
            (vec![], "one", Turn::NoPrompt),
            (vec![agent("hello")], "one", Turn::NoPrompt),
            (vec![user("two")], "one", Turn::Other),
            (
                vec![user("one"), agent("ok"), user("two")],
                "one",
                Turn::Other,
            ),
            (vec![user("one\n\ntwo")], "one\ntwo", Turn::Untouched),
            (vec![two("cut", "one")], "one", Turn::Untouched),
            (vec![two("one", "two")], "one", Turn::Steered),
            (
                vec![user("one"), call("I look"), steered.clone()],
                "one",
                Turn::Steered,
            ),
            (
                vec![user("one"), call("I look"), steered.clone(), agent("so")],
                "one",
                Turn::Steered,
            ),
            (
                vec![
                    user("one"),
                    call("I look"),
                    result.clone(),
                    agent("done"),
                    user("two"),
                ],
                "one",
                Turn::Other,
            ),
            (vec![user(tagged)], "seea\nb", Turn::Untouched),
            (vec![user("one"), agent("wo")], "one", Turn::Begun),
            (vec![user("one"), agent(""), result], "one", Turn::Begun),
            (vec![user(&prompt), agent("wo")], &prompt, Turn::Begun),
        ] {
            assert_eq!(turn_of(&msgs, carried), want, "{msgs:?}");
        }
    }

    #[test]
    fn the_prompt_names_the_message() {
        let rest = "Answer it now, and anything I wrote after it that has no answer yet; \
                    do not repeat work that is already done.";
        let naming = |start: &str| {
            format!("[orchestra] A switch cut off the answer to my message that begins \"{start}\". {rest}")
        };
        assert_eq!(continue_prompt("fix it"), naming("fix it"));
        assert_eq!(continue_prompt("fix\n\n  it"), naming("fix it"));
        assert_eq!(continue_prompt(&"é".repeat(100)), naming(&"é".repeat(100)));
        let long = format!("{}…", "é".repeat(100));
        assert_eq!(continue_prompt(&"é".repeat(101)), naming(&long));
        // Cut off again, with a queued message behind it.
        let again = format!("{}\n\nand this", naming("fix it"));
        assert_eq!(continue_prompt(&again), naming("fix it"));
    }

    #[test]
    fn a_failed_answer_is_cut_off_and_an_interrupted_one_is_not() {
        use serde_json::json;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("t.jsonl");
        let pi = |stop: &str| {
            json!({"type": "message", "id": "b", "parentId": "a", "message": {"role": "assistant",
                "content": [], "stopReason": stop, "errorMessage": "429 limit"}})
        };
        let pi_user = json!({"type": "message", "id": "a", "parentId": null,
            "message": {"role": "user", "content": [{"type": "text", "text": "one"}]}});
        let claude_user = user_row("u1", "one");
        let codex_user = json!({"type": "response_item", "payload": {"type": "message",
            "role": "user", "content": [{"type": "input_text", "text": "one"}]}});
        let codex = |payload: serde_json::Value| json!({"type": "event_msg", "payload": payload});
        let failed = json!({"type": "task_complete", "error": {"message": "limit"}});
        for (backend, user, end, error) in [
            (Backend::Pi, &pi_user, pi("error"), true),
            (Backend::Pi, &pi_user, pi("aborted"), false),
            (
                Backend::Claude,
                &claude_user,
                serde_json::from_str(FAILED).unwrap(),
                true,
            ),
            (
                Backend::Claude,
                &claude_user,
                user_row("u2", "[Request interrupted by user]"),
                false,
            ),
            (Backend::Codex, &codex_user, codex(failed), true),
            (
                Backend::Codex,
                &codex_user,
                codex(json!({"type": "turn_aborted"})),
                false,
            ),
        ] {
            std::fs::write(&path, format!("{user}\n{end}\n")).unwrap();
            let cut = |idle: bool| cut_off_at(backend, &path, 0, "one", || idle);
            assert_eq!(cut(true) == Some(true), error, "{end}");
            // Claude Code's row of an interrupt counts at once, whatever its
            // screen still shows.
            let stopped = backend == Backend::Claude && !error;
            assert_eq!(cut(false), Some(!stopped), "at work: {end}");
            // Another message is not continued.
            assert_eq!(cut_off_at(backend, &path, 0, "two", || true), Some(false));
        }
    }

    #[test]
    fn an_answer_that_rohan_stopped_is_not_asked_for_again() {
        use serde_json::{json, Value};
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("t.jsonl");
        // Rows of each agent: a user's message, a text and a tool call of the
        // agent, the call's result, and the rows of an interrupt.
        type Rows = Vec<Value>;
        let pi = |role: &str, content: Value, stop: &str| {
            vec![json!({"type": "message", "message":
                {"role": role, "content": content, "stopReason": stop, "toolCallId": "c"}})]
        };
        let claude = |kind: &str, content: Value| {
            vec![json!({"type": kind, "message": {"role": kind, "content": content}})]
        };
        let item = |payload: Value| vec![json!({"type": "response_item", "payload": payload})];
        let text = |t: &str| json!([{"type": "text", "text": t}]);
        let user = |b: Backend, t: &str| -> Rows {
            match b {
                Backend::Pi => pi("user", text(t), ""),
                Backend::Claude => claude("user", json!(t)),
                Backend::Codex => item(json!({"type": "message", "role": "user",
                    "content": [{"type": "input_text", "text": t}]})),
            }
        };
        let says = |b: Backend, t: &str| -> Rows {
            match b {
                Backend::Pi => pi("assistant", text(t), "stop"),
                Backend::Claude => claude("assistant", text(t)),
                Backend::Codex => item(json!({"type": "message", "role": "assistant",
                    "content": [{"type": "output_text", "text": t}]})),
            }
        };
        let call = |b: Backend| -> Rows {
            match b {
                Backend::Pi => pi(
                    "assistant",
                    json!([{"type": "toolCall", "id": "c", "name": "bash",
                        "arguments": {"command": "ls"}}]),
                    "toolUse",
                ),
                Backend::Claude => claude(
                    "assistant",
                    json!([{"type": "tool_use", "id": "c", "name": "Bash",
                        "input": {"command": "ls"}}]),
                ),
                Backend::Codex => item(json!({"type": "function_call", "call_id": "c",
                    "name": "shell", "arguments": "{\"command\":\"ls\"}"})),
            }
        };
        let result = |b: Backend| -> Rows {
            match b {
                Backend::Pi => pi("toolResult", text("out"), ""),
                Backend::Claude => claude(
                    "user",
                    json!([{"type": "tool_result", "tool_use_id": "c", "content": "out"}]),
                ),
                Backend::Codex => item(json!({"type": "function_call_output", "call_id": "c",
                    "output": "out"})),
            }
        };
        let esc = |b: Backend, tool: bool| -> Rows {
            match b {
                Backend::Pi => pi("assistant", json!([]), "aborted"),
                Backend::Claude if tool => {
                    claude("user", text("[Request interrupted by user for tool use]"))
                }
                Backend::Claude => claude("user", text("[Request interrupted by user]")),
                Backend::Codex => {
                    vec![json!({"type": "event_msg", "payload": {"type": "turn_aborted"}})]
                }
            }
        };
        for b in [Backend::Pi, Backend::Claude, Backend::Codex] {
            let (one, two) = (|| user(b, "one"), || user(b, "two"));
            let tool = || [call(b), result(b)].concat();
            for (what, rows, want) in [
                ("before text", vec![one(), esc(b, false), two()], false),
                (
                    "at a tool call",
                    vec![one(), tool(), esc(b, true), two()],
                    false,
                ),
                (
                    "after text",
                    vec![one(), says(b, "I"), esc(b, false), two()],
                    false,
                ),
                (
                    "at work on the newer one",
                    vec![one(), esc(b, false), two(), tool()],
                    false,
                ),
                ("steered", vec![one(), tool(), two()], true),
                (
                    "stopped before the message",
                    vec![user(b, "zero"), esc(b, false), one(), tool(), two()],
                    true,
                ),
                (
                    "sent again after the stop",
                    vec![one(), esc(b, false), one(), tool(), two()],
                    true,
                ),
            ] {
                let mut rows = rows.concat();
                if b == Backend::Pi {
                    for (i, row) in rows.iter_mut().enumerate() {
                        row["id"] = json!(i.to_string());
                        row["parentId"] = i.checked_sub(1).map(|p| p.to_string()).into();
                    }
                }
                let lines: Vec<String> = rows.iter().map(Value::to_string).collect();
                std::fs::write(&path, lines.join("\n") + "\n").unwrap();
                let cut = |idle: bool| cut_off_at(b, &path, 0, "one", || idle);
                assert_eq!(cut(false), Some(want), "{b:?}, at work: {what}");
                assert_eq!(cut(true), Some(false), "{b:?}, idle: {what}");
            }
        }
    }

    const FAILED: &str = r#"{"type":"assistant","isApiErrorMessage":true,"message":{"role":"assistant","content":[{"type":"text","text":"API Error: 400"}]}}"#;
    const ASKED: &str = r#"{"type":"user","message":{"role":"user","content":"again"}}"#;

    #[test]
    fn a_moved_claude_session_is_judged_by_its_new_transcript() {
        let tmp = tempfile::tempdir().unwrap();
        // A folder of its own under the tests' home.
        let cwd = tmp.path().to_string_lossy().to_string();
        let dir = history::claude_project_dir(&cwd);
        std::fs::create_dir_all(&dir).unwrap();
        let s = Session::new("moved-1".into(), "p".into(), cwd, Backend::Claude);
        std::fs::write(dir.join(format!("{}.jsonl", s.id)), FAILED).unwrap();
        let new = format!("{}-new", s.id);
        let record = serde_json::json!({
            "pid": 1, "sessionId": new, "tmux": "moved-1:@1.%1",
            "formerNames": [{"sessionId": s.id}],
        });
        std::fs::write(tmp.path().join("1.json"), record.to_string()).unwrap();
        let procs = session::read_claude_procs(tmp.path());

        let before = turn_error(&s, &procs);
        std::fs::write(dir.join(format!("{new}.jsonl")), ASKED).unwrap();
        let after = turn_error(&s, &procs);
        let unmoved = turn_error(&s, &[]);
        std::fs::remove_dir_all(&dir).unwrap();
        // The new id counts once it has a transcript.
        assert_eq!(before.as_deref(), Some("API Error: 400"));
        assert_eq!(after, None);
        assert_eq!(unmoved.as_deref(), Some("API Error: 400"));
        assert_eq!(s.external_id, None);
    }

    #[test]
    fn a_transcript_is_read_again_only_when_it_changed() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("t.jsonl");
        let write = |text: &str, secs| {
            let at = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs);
            std::fs::write(&path, text).unwrap();
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(at).unwrap();
        };
        let error = || turn_error_at(Backend::Claude, &path);
        write(FAILED, 1000);
        assert_eq!(error().as_deref(), Some("API Error: 400"));
        // The same mtime: what was read before.
        write(ASKED, 1000);
        assert_eq!(error().as_deref(), Some("API Error: 400"));
        write(ASKED, 1001);
        assert_eq!(error(), None);
        write(FAILED, 1002);
        assert_eq!(error().as_deref(), Some("API Error: 400"));
    }

    #[test]
    fn parses_targets() {
        assert_eq!(
            Target::parse("claude"),
            Some(Target {
                backend: Backend::Claude,
                model: None
            })
        );
        assert_eq!(
            Target::parse("pi:openrouter/qwen/qwen3"),
            Some(Target {
                backend: Backend::Pi,
                model: Some("openrouter/qwen/qwen3".into())
            })
        );
        assert_eq!(
            Target::parse("codex: gpt-6 ").unwrap().model.as_deref(),
            Some("gpt-6")
        );
        assert_eq!(Target::parse("vim"), None);
    }

    #[test]
    fn resolves_targets() {
        let known = "sail/deepseek-ai/X";
        let resolve = |spec: &str| {
            resolve_target_with(spec, &|m| {
                if m == known {
                    Ok(m.to_string())
                } else {
                    Err(format!("pi knows no model matching '{m}'"))
                }
            })
        };
        for spec in ["claude:opus", "codex", "pi"] {
            assert_eq!(resolve(spec).ok(), Target::parse(spec), "{spec}");
        }
        assert_eq!(resolve("pi").unwrap().model, None);
        let pi = Target {
            backend: Backend::Pi,
            model: Some(known.into()),
        };
        assert_eq!(resolve(&format!("pi:{known}")), Ok(pi.clone()));
        assert_eq!(resolve(known), Ok(pi));
        assert!(resolve("pi:sail/nope").is_err());
        assert!(resolve(" ").unwrap_err().contains("no model given"));
        let e = resolve("gpt:x").unwrap_err();
        assert!(e.contains("unknown model gpt:x"), "{e}");
    }

    #[test]
    fn a_pi_model_keeps_its_thinking_level() {
        // Like pi: a pattern matches the models whose name contains it.
        let resolve = |pattern: &str| {
            resolve_pi_model_with(pattern, &|p| {
                Ok(["sail/x", "sail/y", "sail/y-2"]
                    .into_iter()
                    .filter(|m| m.contains(p))
                    .map(str::to_string)
                    .collect())
            })
        };
        assert_eq!(resolve("x"), Ok("sail/x".into()));
        assert_eq!(resolve("x:high"), Ok("sail/x:high".into()));
        assert_eq!(resolve("sail/y:high"), Ok("sail/y:high".into()));
        for (pattern, why) in [
            ("x:loud", "matching 'x:loud'"),
            ("nope:high", "matching 'nope:high'"),
            ("y:high", "matches 2 pi models"),
        ] {
            let e = resolve(pattern).unwrap_err();
            assert!(e.contains(why), "{e}");
        }
    }

    #[test]
    fn start_target_precedence() {
        let t = |spec: &str| Target::parse(spec).unwrap();
        let (explicit, task, phase) = (t("claude:opus"), t("pi:sail/x"), t("claude:haiku"));
        let mut config = Config {
            default_backend: Backend::Codex,
            ..Default::default()
        };
        config.set_model(Backend::Codex, Some("gpt-6".into()));
        let start = |e, t, p| start_target(e, t, p, &config);
        assert_eq!(start(Some(&explicit), Some(&task), Some(&phase)), explicit);
        assert_eq!(start(None, Some(&task), Some(&phase)), task);
        assert_eq!(start(None, None, Some(&phase)), phase);
        assert_eq!(start(None, None, None), t("codex:gpt-6"));
    }

    #[test]
    fn codex_thread_is_first_after_creation_in_that_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let day = tmp.path().join("sessions/2026/09/29");
        std::fs::create_dir_all(&day).unwrap();
        let meta = |id: &str, cwd: &str, ts: &str, sub: bool| {
            let mut p = serde_json::json!({"id": id, "cwd": cwd, "timestamp": ts, "source": "cli"});
            if sub {
                p["parent_thread_id"] = serde_json::json!("x");
            }
            std::fs::write(
                day.join(format!("rollout-{id}.jsonl")),
                format!(
                    "{}\n",
                    serde_json::json!({"type":"session_meta","payload":p})
                ),
            )
            .unwrap();
        };
        let created = chrono::DateTime::parse_from_rfc3339("2026-09-29T17:00:00Z")
            .unwrap()
            .timestamp() as u64;
        meta("older", "/home/u", "2026-09-29T16:00:00Z", false); // before the session
        meta("mine", "/home/u", "2026-09-29T17:00:02Z", false);
        meta("later", "/home/u", "2026-09-29T17:30:00Z", false); // another session in ~
        meta("sub", "/home/u", "2026-09-29T17:00:01Z", true); // a subagent thread
        meta("elsewhere", "/r", "2026-09-29T17:00:01Z", false);
        let found = discover_codex_thread_in(tmp.path(), "/home/u", created).map(|(id, _)| id);
        assert_eq!(found.as_deref(), Some("mine"));
    }

    #[test]
    fn a_model_change_saves_only_a_thread_that_is_surely_its_own() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().to_string_lossy().to_string();
        let day = paths::codex_dir().join("sessions/2026/09/30");
        std::fs::create_dir_all(&day).unwrap();
        let thread = uuid::Uuid::new_v4().to_string();
        let file = day.join(format!("rollout-{thread}.jsonl"));
        let row = serde_json::json!({"type": "session_meta", "payload": {
            "id": thread, "cwd": cwd, "timestamp": chrono::Utc::now().to_rfc3339(), "source": "cli"
        }});
        std::fs::write(&file, format!("{row}\n")).unwrap();
        let codex = |name: &str| {
            let s = Session::new(name.into(), "p".into(), cwd.clone(), Backend::Codex);
            crate::session::save_session(&s);
            s
        };
        let (a, mut b) = (codex("model-change-a"), codex("model-change-b"));
        let target = Target::parse("codex:gpt-6").unwrap();
        switch(&mut b, &target).unwrap();
        let unclear = (b.external_id.clone(), b.origin.clone());
        std::fs::remove_dir_all(paths::sessions_dir().join(&a.name)).unwrap();
        switch(&mut b, &target).unwrap();
        std::fs::remove_dir_all(paths::sessions_dir().join(&b.name)).unwrap();
        std::fs::remove_file(&file).unwrap();
        assert_eq!(unclear, (None, Origin::Resumed));
        assert_eq!(b.external_id, Some(thread));
    }

    #[test]
    fn a_codex_thread_is_found_through_a_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let real = std::fs::canonicalize(tmp.path()).unwrap().join("real");
        let link = tmp.path().join("link");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let day = tmp.path().join("sessions/2026/09/29");
        std::fs::create_dir_all(&day).unwrap();
        let row = serde_json::json!({"type": "session_meta", "payload": {
            "id": "t", "cwd": real, "timestamp": "2026-09-29T17:00:02Z", "source": "cli"
        }});
        std::fs::write(day.join("rollout-t.jsonl"), format!("{row}\n")).unwrap();
        let found = discover_codex_thread_in(tmp.path(), &link.to_string_lossy(), 0);
        assert_eq!(found.map(|(id, _)| id).as_deref(), Some("t"));
    }

    #[test]
    fn token_parsing() {
        assert_eq!(parse_tokens("131.1K"), Some(131_100));
        assert_eq!(parse_tokens("1M"), Some(1_000_000));
        assert_eq!(parse_tokens("32768"), Some(32_768));
        assert_eq!(parse_tokens("x"), None);
    }
}
