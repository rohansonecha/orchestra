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

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use crate::commands;
use crate::config::{self, Config};
use crate::history::{self, Block, Msg, Reader, Role};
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
/// model, then the phase's, then the default.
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
pub fn discover_codex_thread(cwd: &str, created_at: u64) -> Option<(String, PathBuf)> {
    discover_codex_thread_in(&paths::codex_dir(), cwd, created_at)
}

fn discover_codex_thread_in(
    codex_home: &Path,
    cwd: &str,
    created_at: u64,
) -> Option<(String, PathBuf)> {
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
            // A little slack: the session's clock starts just before codex.
            let id = m.get("id")?.as_str()?.to_string();
            (ts + 5 >= created_at as i64).then_some((ts, id, p))
        })
        .min_by_key(|(ts, _, _)| *ts)
        .map(|(_, id, p)| (id, p))
}

fn codex_id(p: &Path) -> Option<String> {
    codex_meta(p, "/payload/id")
}

fn codex_meta(p: &Path, ptr: &str) -> Option<String> {
    use std::io::BufRead;
    let f = std::fs::File::open(p).ok()?;
    let line = std::io::BufReader::new(f).lines().next()?.ok()?;
    let v: serde_json::Value = serde_json::from_str(&line).ok()?;
    v.pointer(ptr)?.as_str().map(str::to_string)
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

/// The whole conversation so far, in order, from every segment,
/// with the messages an earlier Claude Code left in its queue. The last
/// segment is the agent in use, whose queue `switch` adds itself.
fn gather(segments: &[Segment], reader: Reader) -> std::io::Result<Vec<Msg>> {
    let mut all = Vec::new();
    for (i, seg) in segments.iter().enumerate() {
        let path = Path::new(&seg.path);
        if path.exists() {
            all.extend(history::read(seg.backend, path, seg.seed, reader)?);
            if i + 1 < segments.len() && seg.backend == Backend::Claude {
                all.extend(still_queued(path, Some(seg)));
            }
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
pub fn try_lock(id: &str) -> Result<Option<crate::lead::LockFile>, String> {
    crate::lead::try_lock(&format!("switch-{id}"))
}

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

/// Save a switched session and restart it on its new agent.
fn restart(sess: &mut Session) -> Result<(), RestartError> {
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
    session::kill_tmux(&sess.name);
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
/// agent gets that message with the history. `waits` is called once, when it
/// has to wait. A session stopped meanwhile stays stopped, on the new agent.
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
    let _lock = loop {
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
    let summary = switch(sess, target).map_err(SwitchError::Failed)?;
    // After the time limit nothing holds the lock: it may have changed again.
    let now = saved()?;
    keep_name(sess, &now);
    // `orchestra rename` moves the worktree and its branch too.
    sess.worktree_path = now.worktree_path;
    sess.branch = now.branch;
    if now.stopped.is_some() && now.stopped != stopped {
        sess.stopped = now.stopped;
        sess.state = session::SessionState::Completed;
        if !session::save_agent(sess) {
            return Err(SwitchError::Deleted);
        }
        return Ok(format!("{summary} (stopped, as you asked)"));
    }
    match restart(sess) {
        Ok(()) => Ok(summary),
        Err(RestartError::Deleted) => Err(SwitchError::Deleted),
        Err(RestartError::NotStarted(error)) => Err(SwitchError::NotStarted { summary, error }),
    }
}

/// The messages that wait in the queue of a busy Claude Code, whose transcript
/// is `path`: its history does not have them. `segment` is the part of the
/// conversation that is in it; what was queued before that part began went
/// along with an earlier switch.
fn still_queued(path: &Path, segment: Option<&Segment>) -> Vec<Msg> {
    let from = segment
        .filter(|s| s.backend == Backend::Claude)
        .map_or(0, |s| s.seed);
    history::claude_pending_from(path, from)
        .into_iter()
        .map(|text| Msg {
            role: Role::User,
            blocks: vec![Block::Text(text)],
        })
        .collect()
}

/// Switch `sess` (state only — the caller restarts its tmux session).
/// Returns a one-line summary for the status bar.
pub fn switch(sess: &mut Session, target: &Target) -> Result<String, String> {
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
        if let Some(p) = native_transcript(sess) {
            // Resume the transcript instead of starting a new one.
            sess.origin = Origin::Resumed;
            if sess.external_id.is_none() {
                sess.external_id = match sess.backend {
                    Backend::Claude => Some(sess.id.clone()),
                    Backend::Codex => codex_id(&p),
                    Backend::Pi => None,
                };
            }
        }
        sess.model = target.model.clone();
        return Ok(format!(
            "{from} → {}: same conversation, new model",
            target.label()
        ));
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

    let queued = match &current {
        Some(p) if sess.backend == Backend::Claude => still_queued(p, sess.segments.last()),
        _ => Vec::new(),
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
    // `fork_claude` leaves the queue of the transcript it copies behind.
    let mut msgs = match &base {
        Some(b) if b.backend == Backend::Claude => still_queued(Path::new(&b.path), Some(b)),
        _ => Vec::new(),
    };
    msgs.extend(gather(later, Reader::Agent).map_err(|e| format!("reading history: {e}"))?);
    if base.is_none() {
        msgs = history::fit_budget(history::normalize(msgs), budget_chars(target));
    }
    // After the cut to size, which must not take them.
    msgs.extend(queued.iter().cloned());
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
                all.extend(queued);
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
    Ok(format!(
        "{from} → {}: {n_msgs} messages ({how})",
        target.label()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deleted_session_is_not_restarted() {
        let mut s = Session::new("gone-2".into(), "p".into(), "/tmp".into(), Backend::Claude);
        assert_eq!(restart(&mut s), Err(RestartError::Deleted));
        assert!(!paths::sessions_dir().join("gone-2").exists());
    }

    #[test]
    fn messages_queued_in_claude_go_along_once() {
        let tmp = tempfile::tempdir().unwrap();
        // A folder of its own under the tests' home.
        let cwd = tmp.path().to_string_lossy().to_string();
        let dir = history::claude_project_dir(&cwd);
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = Session::new("queued-1".into(), "p".into(), cwd, Backend::Claude);
        let row = |v: serde_json::Value| format!("{v}\n");
        let user = |uuid: &str, text: &str| {
            row(serde_json::json!({"type": "user", "uuid": uuid,
                "message": {"role": "user", "content": text}}))
        };
        let queue = |operation: &str, text: &str| {
            row(serde_json::json!({"type": "queue-operation",
                "operation": operation, "content": text}))
        };
        let rows = [
            user("u1", "start"),
            queue("enqueue", "taken in"),
            queue("enqueue", "still waiting"),
            queue("remove", "taken in"),
            user("u2", "taken in"),
        ];
        std::fs::write(dir.join(format!("{}.jsonl", s.id)), rows.concat()).unwrap();

        let pi = Target::parse("pi").unwrap();
        switch(&mut s, &pi).unwrap();
        let first = std::fs::read_to_string(&s.segments.last().unwrap().path).unwrap();
        // The copy that Claude gets back has it as a message, not in a queue.
        switch(&mut s, &Target::parse("claude").unwrap()).unwrap();
        switch(&mut s, &pi).unwrap();
        let again = std::fs::read_to_string(&s.segments.last().unwrap().path).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(s.pi_session_dir()).unwrap();

        let count = |text: &str, what: &str| text.matches(what).count();
        assert_eq!(count(&first, "taken in"), 1);
        assert_eq!(count(&first, "still waiting"), 1);
        let at = |what: &str| first.find(what).unwrap();
        assert!(at("taken in") < at("still waiting"));
        assert!(at("still waiting") < at("This conversation was moved"));
        assert_eq!(count(&again, "taken in"), 1);
        assert_eq!(count(&again, "still waiting"), 1);
    }

    /// A Claude session in `tmp` with "still waiting" in its queue.
    fn claude_with_a_queue(name: &str, tmp: &Path) -> Session {
        let cwd = tmp.to_string_lossy().to_string();
        let dir = history::claude_project_dir(&cwd);
        std::fs::create_dir_all(&dir).unwrap();
        let s = Session::new(name.into(), "p".into(), cwd, Backend::Claude);
        let rows = [
            serde_json::json!({"type": "user", "uuid": "u1",
                "message": {"role": "user", "content": "start"}}),
            serde_json::json!({"type": "queue-operation",
                "operation": "enqueue", "content": "still waiting"}),
        ];
        let text: String = rows.iter().map(|r| format!("{r}\n")).collect();
        std::fs::write(dir.join(format!("{}.jsonl", s.id)), text).unwrap();
        s
    }

    /// Switch `s` to `target`; the new agent's file.
    fn switched(s: &mut Session, target: &str) -> PathBuf {
        switch(s, &Target::parse(target).unwrap()).unwrap();
        PathBuf::from(&s.segments.last().unwrap().path)
    }

    fn times_waiting(file: &Path) -> usize {
        let text = std::fs::read_to_string(file).unwrap();
        text.matches("still waiting").count()
    }

    #[test]
    fn a_queued_message_reaches_a_third_agent() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = claude_with_a_queue("queued-2", tmp.path());
        switched(&mut s, "pi");
        let codex = switched(&mut s, "codex");
        let times = times_waiting(&codex);
        std::fs::remove_file(&codex).unwrap();
        std::fs::remove_dir_all(history::claude_project_dir(&s.worktree_path)).unwrap();
        std::fs::remove_dir_all(s.pi_session_dir()).unwrap();
        assert_eq!(times, 1);
    }

    #[test]
    fn a_queued_message_comes_back_to_claude() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = claude_with_a_queue("queued-3", tmp.path());
        switched(&mut s, "pi");
        let claude = switched(&mut s, "claude");
        let rows = std::fs::read_to_string(&claude).unwrap();
        let types: Vec<_> = rows
            .lines()
            .filter(|l| l.contains("still waiting"))
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()["type"].clone())
            .collect();
        let pending = history::claude_pending(&claude);
        let again = times_waiting(&switched(&mut s, "pi"));
        std::fs::remove_dir_all(history::claude_project_dir(&s.worktree_path)).unwrap();
        std::fs::remove_dir_all(s.pi_session_dir()).unwrap();
        assert_eq!(types, ["user"]);
        assert_eq!(rows.matches("still waiting").count(), 1);
        assert!(pending.is_empty(), "{pending:?}");
        assert_eq!(again, 1);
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
