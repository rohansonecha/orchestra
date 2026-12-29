// Session management — each session is a coding agent (pi, Claude Code, or
// Codex) running inside a tmux session. tmux gives us attach/detach for free.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::paths;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionState {
    Initializing,
    Working,
    NeedsInput,
    Idle,
    Completed,
    Failed,
}

/// Which agent CLI runs in the session's tmux pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    #[default]
    Pi,
    Claude,
    Codex,
}

impl Backend {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "pi" => Some(Self::Pi),
            "claude" | "cc" | "claude-code" => Some(Self::Claude),
            "codex" | "cx" => Some(Self::Codex),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pi => "pi",
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }
}

/// How a session's conversation starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase", tag = "kind")]
pub enum Origin {
    /// Dispatched from orchestra with a fresh prompt.
    #[default]
    New,
    /// An existing Claude Code / Codex session, resumed with its own CLI.
    Resumed,
    /// A Claude Code / Codex transcript converted into a pi session.
    Forked { from: String },
}

/// Why orchestra stopped a session's agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StopReason {
    /// No use for Config::suspend_after (idle.rs).
    Idle,
    /// The /suspend command.
    Command,
    /// Its task moved past its phase and its document says done (cleanup.rs).
    Finished,
}

/// When and why orchestra stopped a session (session::stop).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stop {
    /// Unix seconds.
    pub at: u64,
    pub reason: StopReason,
    pub idle_minutes: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Session {
    pub name: String,
    pub prompt: String,
    /// The session's working directory. For dispatched sessions in a repo
    /// this is the orchestra-owned worktree.
    pub worktree_path: String,
    pub created_at: u64,
    pub last_activity: u64,
    pub state: SessionState,
    /// Stable id; never changes on rename. Keys the pi conversation dir and
    /// is the Claude Code session id for claude sessions orchestra starts.
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub backend: Backend,
    #[serde(default)]
    pub origin: Origin,
    /// Model to start with (`provider/id` for pi, `--model` for the others).
    #[serde(default)]
    pub model: Option<String>,
    /// Main checkout of the repo the worktree belongs to.
    #[serde(default)]
    pub repo_root: Option<String>,
    /// Ref the worktree branched from (for the "unmerged commits" check).
    #[serde(default)]
    pub base_ref: Option<String>,
    /// Branch orchestra created for this session, if it owns the worktree.
    /// Imported sessions run in someone else's directory and leave it alone.
    #[serde(default)]
    pub branch: Option<String>,
    /// Claude Code / Codex session id for resumed sessions.
    #[serde(default)]
    pub external_id: Option<String>,
    /// Claude Code session ids this session had before Claude Code moved it
    /// to `external_id` (it branches a session into a new id, e.g. when it
    /// resumes it under another account). Oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub former_ids: Vec<String>,
    /// Each agent this conversation has run in, oldest first (filled in on
    /// the first switch). See switch.rs.
    #[serde(default)]
    pub segments: Vec<Segment>,
    /// The text of the last message a switch handed to a new agent (`MOVED`
    /// in outbox.rs); a later switch looks whether it was answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carried: Option<String>,
    /// Display name shown in the list (Ctrl+R / /rename). Independent of
    /// `name`, which is the tmux session, worktree and branch identity.
    #[serde(default)]
    pub title: Option<String>,
    /// Set when orchestra stopped the agent; cleared on resume.
    #[serde(default)]
    pub stopped: Option<Stop>,
    /// The branch its worktree was on when the cleanup of its Done task
    /// removed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_branch: Option<String>,
    /// What was done to its missing folder at the last start, for the chat;
    /// cleared when it is stopped (folder.rs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_note: Option<String>,
    /// Its agent runs on its own Sailbox (remote/).
    #[serde(
        default,
        deserialize_with = "is_true",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub remote: bool,
}

/// True only for `true`: sessions from before /teleport was removed carry an
/// object under "remote".
fn is_true<'de, D: serde::Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    serde_json::Value::deserialize(d).map(|v| v == true)
}

/// One stretch of a conversation in one agent's own transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Segment {
    pub backend: Backend,
    #[serde(default)]
    pub model: Option<String>,
    /// The agent's transcript file.
    pub path: String,
    /// Where this segment's own turns start in that file: the history
    /// copied in from earlier segments comes first. Lines for Claude Code
    /// and Codex, messages on the active branch for pi.
    pub seed: usize,
}

impl Session {
    pub fn new(name: String, prompt: String, cwd: String, backend: Backend) -> Self {
        let now = unix_now();
        Self {
            name,
            prompt,
            worktree_path: cwd,
            created_at: now,
            last_activity: now,
            state: SessionState::Initializing,
            id: uuid::Uuid::new_v4().to_string(),
            backend,
            origin: Origin::New,
            model: None,
            repo_root: None,
            base_ref: None,
            branch: None,
            external_id: None,
            former_ids: Vec::new(),
            segments: Vec::new(),
            carried: None,
            title: None,
            stopped: None,
            left_branch: None,
            folder_note: None,
            remote: false,
        }
    }

    /// A copy for read-only work on another thread (/btw, /branch).
    pub fn clone_for_read(&self) -> Session {
        serde_json::from_value(serde_json::to_value(self).expect("session serializes"))
            .expect("session deserializes")
    }

    /// Set the name shown; an empty one goes back to the prompt's first line.
    pub fn set_title(&mut self, title: &str) {
        let title = title.trim();
        self.title = (!title.is_empty()).then(|| title.to_string());
    }

    /// What the list shows: the title if one was set, else the first line
    /// of the prompt (for adopted sessions, the title Claude Code / Codex
    /// gave them), tidied up.
    pub fn display_title(&self) -> String {
        if let Some(t) = self
            .title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            return t.to_string();
        }
        let from_prompt = humanize(&self.prompt);
        if from_prompt.is_empty() {
            self.name.clone()
        } else {
            from_prompt
        }
    }

    /// Short tag for the session list.
    pub fn tag(&self) -> String {
        crate::switch::Target {
            backend: self.backend,
            model: self.model.clone(),
        }
        .tag()
    }

    /// Whether deleting this session should remove its worktree + branch.
    /// Sessions from before per-repo worktrees don't record a branch but
    /// always owned `~/orchestra/worktrees/<name>`.
    pub fn owned_worktree(&self) -> Option<(PathBuf, PathBuf, String)> {
        let wt = PathBuf::from(&self.worktree_path);
        if let (Some(repo), Some(branch)) = (&self.repo_root, &self.branch) {
            return Some((PathBuf::from(repo), wt, branch.clone()));
        }
        if self.origin == Origin::New && wt.starts_with(paths::legacy_worktrees_dir()) {
            return Some((paths::legacy_repo(), wt, format!("worktree-{}", self.name)));
        }
        None
    }

    /// For a new session that failed to start: remove the worktree and
    /// branch made for it, and its system prompt file. Only a session given a new worktree records both
    /// `repo_root` and `branch`; one that runs in an existing folder keeps it.
    /// Returns `error`, with a note when the worktree could not be removed.
    pub fn discard_new_worktree(&self, error: String) -> String {
        let (Some(repo), Some(branch)) = (&self.repo_root, &self.branch) else {
            return error;
        };
        let _ = std::fs::remove_file(paths::prompts_dir().join(format!("{}.md", self.id)));
        let wt = Path::new(&self.worktree_path);
        match crate::worktree::remove_worktree(Path::new(repo), wt, branch) {
            Ok(()) => error,
            Err(e) => format!("{error} (its new worktree was not removed: {e})"),
        }
    }

    pub fn pi_session_dir(&self) -> PathBuf {
        paths::pi_sessions_dir().join(&self.id)
    }

    fn ready_path(&self) -> PathBuf {
        ready_marker(&self.name)
    }

    /// Check if the session is ready to attach (the agent UI has rendered).
    pub fn is_ready(&self) -> bool {
        self.ready_path().exists()
    }

    /// Refresh state by checking if the tmux session is still alive and
    /// whether the readiness marker exists.
    /// `live` is one `tmux_sessions()` snapshot shared by every session,
    /// so a refresh is one tmux call instead of one per session.
    pub fn refresh_state(&mut self, live: &HashMap<String, bool>) {
        if !live.contains_key(&self.name) {
            // tmux session ended — the process finished
            if self.state != SessionState::Failed {
                self.state = SessionState::Completed;
            }
            return;
        }
        let ready = self.is_ready()
            || !still_starting(tmux_session_created(&self.name), unix_now()) && {
                // Its marker never came (another spawn removed it, or its
                // watcher died): a session this old is not starting, and an
                // agent idle at its prompt would show "Starting…" for good.
                let _ = std::fs::write(self.ready_path(), "");
                true
            };
        self.set_state(live, ready);
    }

    /// Set the state from a `tmux_sessions()` snapshot and whether the
    /// agent is ready (read off the main loop, see poller::refresh).
    pub fn set_state(&mut self, live: &HashMap<String, bool>, ready: bool) {
        if !live.contains_key(&self.name) {
            if self.state != SessionState::Failed {
                self.state = SessionState::Completed;
            }
            return;
        }
        self.state = if ready {
            SessionState::Working
        } else {
            SessionState::Initializing
        };
    }
}

/// The marker spawn's watcher writes once session `name`'s agent is ready.
pub fn ready_marker(name: &str) -> PathBuf {
    paths::sessions_dir().join(format!("{name}.ready"))
}

/// Seconds after its tmux session is created that a session without a
/// ready marker still counts as starting. spawn's watcher writes the
/// marker within 15 s.
pub const START_GRACE_SECS: u64 = 60;

/// Whether a live session without a ready marker, created at `created`
/// (None: unknown), is still starting at `now`.
pub fn still_starting(created: Option<u64>, now: u64) -> bool {
    created.is_none_or(|c| now.saturating_sub(c) <= START_GRACE_SECS)
}

/// When tmux session `name` (exact name) was created, in unix seconds.
pub fn tmux_session_created(name: &str) -> Option<u64> {
    let out = crate::tmux::cmd([
        "display-message",
        "-p",
        "-t",
        &format!("={name}:"),
        "#{session_created}",
    ])
    .stderr(Stdio::null())
    .output()
    .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

/// When tmux session `name` (exact name) was last started or opened in a
/// terminal, in unix seconds. None while one has it open, or when tmux does
/// not say.
pub fn tmux_last_use(name: &str) -> Option<u64> {
    let out = crate::tmux::cmd([
        "display-message",
        "-p",
        "-t",
        &format!("={name}:"),
        "#{session_attached} #{session_created} #{session_last_attached}",
    ])
    .stderr(Stdio::null())
    .output()
    .ok()?;
    parse_last_use(&String::from_utf8_lossy(&out.stdout))
}

fn parse_last_use(out: &str) -> Option<u64> {
    let mut parts = out.split_whitespace();
    if parts.next()? != "0" {
        return None;
    }
    let created: u64 = parts.next()?.parse().ok()?;
    // Empty when no terminal ever had it open.
    let opened = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    Some(created.max(opened))
}

/// A prompt's first line as a readable name: whitespace collapsed, first
/// letter capitalized, trailing punctuation dropped, at most 60 chars.
pub fn humanize(prompt: &str) -> String {
    let line = prompt
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let line: String = line.split_whitespace().collect::<Vec<_>>().join(" ");
    let line = line.trim_end_matches(['.', ':', ';', ',', '!', '?']);
    let mut out: String = line.chars().take(60).collect();
    if line.chars().count() > 60 {
        out = out.trim_end().to_string();
        out.push('…');
    }
    let mut c = out.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

/// Single-quote a string for bash.
pub fn sq(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Tells agents where orchestra skills live. Replaces the AGENTS.md that
/// used to be written into every worktree (which showed up as an
/// untracked file and clobbered any AGENTS.md the repo already had).
const ORCHESTRA_NOTE: &str = "\
# Orchestra Session

You are running as an orchestra session. When asked to \"write a skill\",
write it to `~/.orchestra/skills/<name>.md` — the only location orchestra
loads skills from — then commit and push it:

    cd ~/orchestra && git add skills/ && git commit -m \"skill: <name>\" && git push origin main

Do not confuse these with any skills directory the current repo defines.

## Starting other tasks from this session

When the user asks you to start other tasks from this conversation (follow-ups,
sub-tasks, parallel plan or investigation sessions), run `orchestra spawn` once
per task instead of doing the work yourself:

    orchestra spawn --phase plan --repo ~/code/myrepo \"<self-contained prompt>\"
    orchestra spawn --sub \"<prompt>\"      # a sub-task of this session's Kanban task

Write each prompt so a new agent can start without this conversation: include
the findings, decisions and file paths it needs. Orchestra adds a pointer back
to this session. Pass --repo when this session is not in the target repo.
Only spawn tasks the user asked for. `orchestra spawn --help` lists every
option.

Sessions that belong to a Kanban task can see it with `orchestra task status`.
";

/// Instead of `ORCHESTRA_NOTE` for a session on a Sailbox.
const REMOTE_NOTE: &str = include_str!("../templates/roles/remote.md");

/// The system prompt of a project's orchestrator ("lead").
const LEAD_NOTE: &str = include_str!("../templates/roles/project-orchestrator.md");

/// Which role note a session's system prompt carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PromptRole {
    Plain,
    TaskOrchestrator,
    /// The orchestrator of this project.
    Lead(String),
}

/// The orchestra note, the role note (task or project orchestrator), then
/// one line per skill (see `skill_entry`).
pub(crate) fn system_prompt_text(
    role: PromptRole,
    skills: &[String],
    phases: &crate::phases::Phases,
    remote: bool,
) -> String {
    let note = if remote { REMOTE_NOTE } else { ORCHESTRA_NOTE };
    let mut parts: Vec<String> = vec![note.to_string()];
    match role {
        PromptRole::Plain => {}
        PromptRole::TaskOrchestrator => parts.push(crate::task::orchestrator_note(phases)),
        PromptRole::Lead(p) => parts.push(LEAD_NOTE.replace("{{project}}", &p)),
    }
    if !skills.is_empty() {
        parts.push(format!(
            "# Orchestra skills\n\nWhen a task matches a skill below, read its file in full \
             before you start; it holds the exact commands and rules.\n\n{}\n",
            skills.join("\n")
        ));
    }
    parts.join("\n---\n\n")
}

/// A skill in the system prompt: its title, its file, the first paragraph
/// under "## What it does", and all of "## Rules" if it has one, so its
/// safety rules hold before the file is read (skills/README.md's format).
fn skill_entry(path: &Path, text: &str) -> String {
    let title = text
        .lines()
        .find_map(|l| l.strip_prefix("# "))
        .unwrap_or("Untitled skill");
    let what = text
        .split_once("## What it does")
        .map(|(_, rest)| {
            rest.trim_start()
                .lines()
                .take_while(|l| !l.trim().is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    let rules = text
        .split_once("\n## Rules\n")
        .map(|(_, rest)| rest.split("\n## ").next().unwrap_or_default().trim())
        .filter(|r| !r.is_empty())
        .map(|r| format!("\n\nRules of {title}, always in force:\n\n{r}\n"))
        .unwrap_or_default();
    format!("- **{title}** (`{}`): {what}{rules}", path.display())
}

/// The role note session `id` gets.
fn prompt_role(db: &crate::db::Db, id: &str) -> PromptRole {
    if let Some(p) = db.lead_of_session(id) {
        PromptRole::Lead(p)
    } else if db
        .task_for_session(id)
        .is_some_and(|(_, r)| r == crate::task::Role::Orchestrator)
    {
        PromptRole::TaskOrchestrator
    } else {
        PromptRole::Plain
    }
}

/// Write the system prompt of `sess` into one file for
/// --append-system-prompt. Returns its path.
fn write_system_prompt(
    sess: &Session,
    role: PromptRole,
    phases: &crate::phases::Phases,
) -> Option<PathBuf> {
    let id = &sess.id;
    let mut skills = Vec::new();
    if let Ok(rd) = std::fs::read_dir(paths::skills_dir()) {
        let mut entries: Vec<_> = rd.flatten().map(|e| e.path()).collect();
        entries.sort();
        for path in entries {
            if path.extension().is_none_or(|ext| ext != "md")
                || path.file_name().is_some_and(|n| n == "README.md")
            {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(&path) {
                skills.push(skill_entry(&path, &text));
            }
        }
    }
    let content = system_prompt_text(role, &skills, phases, sess.remote);
    let dir = paths::prompts_dir();
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(format!("{id}.md"));
    std::fs::write(&path, content).ok()?;
    Some(path)
}

/// The shell commands tmux runs: `first` once, then `restart` in a loop
/// whenever the agent exits, so a crash or /exit resumes the same
/// conversation instead of starting over.
#[derive(Debug, PartialEq, Eq)]
pub struct Launch {
    pub first: String,
    pub restart: String,
}

/// Shell line that lets cargo share compiled dependencies between the repo's
/// worktrees and keeps each worktree's own crates apart (see cargo_share),
/// for every session in an orchestra worktree, workers included. Empty
/// otherwise.
pub fn cargo_env_line(sess: &Session) -> String {
    crate::cargo_share::env_line(Path::new(&sess.worktree_path)).unwrap_or_default()
}

/// The longest prompt an agent can be started with: Linux refuses a single
/// argument of 128 KB or more, and every agent takes its prompt as one.
const MAX_PROMPT_BYTES: usize = 128 * 1024 - 1;

/// The prompt `sess`'s agent is first started with; None when it has none
/// or continues a conversation.
fn first_prompt(sess: &Session) -> Option<&str> {
    // With an external id `launch_commands` only resumes.
    let has =
        !sess.prompt.trim().is_empty() && sess.origin == Origin::New && sess.external_id.is_none();
    has.then_some(sess.prompt.as_str())
}

/// Why no agent can be started with `prompt`, if so.
fn prompt_refusal(prompt: &str) -> Option<String> {
    if prompt.len() > MAX_PROMPT_BYTES {
        return Some(format!(
            "the prompt is {} KB and an agent can start with at most 128 KB; \
             save the text to a file and name that file in the prompt",
            prompt.len().div_ceil(1024)
        ));
    }
    prompt
        .contains('\0')
        .then(|| "the prompt contains a NUL byte".to_string())
}

/// The name of the file in a session's folder that holds its first prompt.
/// It has the session's id, so that the wrapper finds it after a rename.
pub(crate) fn prompt_file_name(id: &str) -> String {
    format!("prompt-{id}")
}

/// Write `prompt` to `path`, readable by this user only.
pub(crate) fn write_prompt(path: &Path, prompt: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // A leftover file keeps its own mode, so it is not reused.
    let _ = std::fs::remove_file(path);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?
        .write_all(prompt.as_bytes())
}

/// Remove the prompt file of a start that failed, and its folder.
fn discard_prompt(file: &Path) {
    let _ = std::fs::remove_file(file);
    // Only a folder made for the prompt is empty: a saved session's has state.json.
    if let Some(dir) = file.parent() {
        let _ = std::fs::remove_dir(dir);
    }
}

/// Delete the first prompt of the session with this id once its agent has
/// recorded a conversation: from then on the wrapper only resumes. True when
/// no prompt file is left.
pub fn forget_prompt(id: &str) -> bool {
    let started = crate::spawn::find_session(id).is_some() && !unstarted(id);
    forget_prompt_in(&paths::sessions_dir(), id, started)
}

fn forget_prompt_in(sessions: &Path, id: &str, started: bool) -> bool {
    let file = std::fs::read_dir(sessions)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path().join(prompt_file_name(id)))
        .find(|p| p.exists());
    match file {
        None => true,
        Some(p) => started && std::fs::remove_file(p).is_ok(),
    }
}

/// Claude Code's --settings for the session `id`: the hook that records what
/// it asks, for the web GUI, and for a task orchestrator the merge rule.
fn claude_settings(id: &str, role: &PromptRole) -> String {
    let mut settings = match role {
        PromptRole::TaskOrchestrator => {
            serde_json::from_str(crate::merge::CLAUDE_SETTINGS).unwrap_or_default()
        }
        _ => serde_json::json!({}),
    };
    let command = format!("{} ask-hook {}", sq(&orchestra_bin()), sq(id));
    settings["hooks"] = serde_json::json!({"PermissionRequest": [
        {"hooks": [{"type": "command", "command": command, "timeout": 5}]}
    ]});
    settings.to_string()
}

/// The commands that start `sess`. `claude_settings` is settings JSON for
/// Claude Code's --settings; Pi and Codex ignore it.
pub fn launch_commands(
    sess: &Session,
    system_prompt: Option<&Path>,
    claude_settings: Option<&str>,
) -> Launch {
    // `--` ends the options, so a prompt that starts with a dash (a
    // pasted checklist: "- [ ] ...") is the prompt, not an unknown option.
    // The wrapper's start_first reads the prompt from its file into
    // orchestra_prompt: tmux refuses a command over about 16 KB.
    let prompt_arg = match first_prompt(sess) {
        Some(_) => " -- \"$orchestra_prompt\"",
        None => "",
    };
    match sess.backend {
        Backend::Pi => {
            let dir = sq(&sess.pi_session_dir().to_string_lossy());
            let sp = system_prompt
                .map(|p| format!(" --append-system-prompt {}", sq(&p.to_string_lossy())))
                .unwrap_or_default();
            // An explicit model wins; otherwise ORCHESTRA_PROVIDER /
            // ORCHESTRA_MODEL from ~/.orchestra/env (set in the subshell the
            // agent starts in) pin the initial model, and with neither pi uses its own default. Restarts pass no
            // model so a /model switch inside pi survives them.
            let model = match &sess.model {
                Some(m) => format!(" --model {}", sq(m)),
                None => " ${ORCHESTRA_PROVIDER:+--provider \"$ORCHESTRA_PROVIDER\"} \
                         ${ORCHESTRA_MODEL:+--model \"$ORCHESTRA_MODEL\"}"
                    .to_string(),
            };
            // Continuing goes through `orchestra pi-open`: the worktree may
            // have moved since the conversation was saved.
            let open = format!("{} pi-open {dir} --continue", sq(&orchestra_bin()));
            Launch {
                first: if sess.origin == Origin::New {
                    format!("pi --session-dir {dir}{model}{sp}{prompt_arg}")
                } else {
                    format!("{open}{model}{sp}{prompt_arg}")
                },
                restart: format!("{open}{sp}"),
            }
        }
        Backend::Claude => {
            let model = sess
                .model
                .as_ref()
                .map(|m| format!(" --model {}", sq(m)))
                .unwrap_or_default();
            let sp = system_prompt
                .map(|p| {
                    format!(
                        " --append-system-prompt \"$(cat {})\"",
                        sq(&p.to_string_lossy())
                    )
                })
                .unwrap_or_default();
            let st = claude_settings
                .map(|s| format!(" --settings {}", sq(s)))
                .unwrap_or_default();
            // Reopening goes through `orchestra claude-open`, which attaches
            // instead when the session is running as a Claude Code
            // background session (`claude --resume` refuses those).
            // The system prompt goes along: Claude Code keeps the recorded
            // one until it compacts, then uses what this launch passed.
            let open = |id: &str| {
                format!(
                    "{} claude-open {}{model}{st}{sp}",
                    sq(&orchestra_bin()),
                    sq(id)
                )
            };
            match &sess.external_id {
                Some(ext) => Launch {
                    first: open(ext),
                    restart: open(ext),
                },
                None => Launch {
                    first: format!(
                        "{} claude-new --session-id {}{model}{st}{sp}{prompt_arg}",
                        sq(&orchestra_bin()),
                        sq(&sess.id)
                    ),
                    restart: open(&sess.id),
                },
            }
        }
        Backend::Codex => {
            let model = sess
                .model
                .as_ref()
                .map(|m| format!(" -m {}", sq(m)))
                .unwrap_or_default();
            match &sess.external_id {
                Some(ext) => {
                    // -C: after a rename Codex would ask which folder to use,
                    // and offer the old one first. `env pwd`, not bash's own
                    // `pwd`, which prints the old path when another session
                    // has taken the old name.
                    let resume = format!("codex resume {}{model} -C \"$(env pwd -P)\"", sq(ext));
                    Launch {
                        first: resume.clone(),
                        restart: resume,
                    }
                }
                // Codex picks its own session id; `orchestra codex-open`
                // finds and records it, then resumes that thread by id. It
                // gets the session's id: a rename changes the name while the
                // wrapper runs.
                None => {
                    let reopen = format!(
                        "{} codex-open {}{model}",
                        sq(&orchestra_bin()),
                        sq(&sess.id)
                    );
                    Launch {
                        // A resumed one whose thread is unclear: codex-open picks it.
                        first: if sess.origin == Origin::Resumed {
                            reopen.clone()
                        } else {
                            format!("codex{model}{prompt_arg}")
                        },
                        restart: reopen,
                    }
                }
            }
        }
    }
}

/// Scrolling puts the pane in tmux copy mode, where letters are copy-mode
/// commands (`f` waits for a character to "jump forward" to, and looks
/// frozen). Make every printable key, Space, Enter and Backspace leave copy
/// mode and go to the agent instead, so typing after scrolling just types.
/// Arrow and page keys still move in copy mode. Done once per tmux server,
/// in a single tmux call.
pub fn bind_typing_in_copy_mode() {
    const MARK: &str = "@orchestra_typing_keys";
    const VERSION: &str = "1";
    let current = crate::tmux::cmd(["show-options", "-gqv", MARK]).output();
    if current.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == VERSION) {
        return;
    }
    // tmux 3.6+ rejects very long command lists ("command too long"), so
    // bind in chunks of commands; the marker (the last command) is only
    // reached if every chunk succeeded, so a failure is retried next time.
    let args = typing_bind_args(VERSION);
    let commands: Vec<&[String]> = args.split(|a| a == ";").collect();
    for chunk in commands.chunks(24) {
        let mut call: Vec<&str> = Vec::new();
        for (i, cmd) in chunk.iter().enumerate() {
            if i > 0 {
                call.push(";");
            }
            call.extend(cmd.iter().map(String::as_str));
        }
        let ok = crate::tmux::cmd(&call)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if !ok.is_ok_and(|s| s.success()) {
            return;
        }
    }
}

/// Arguments for one tmux call that binds the typing keys in both copy-mode
/// tables and records the marker. Commands are separated by ";" arguments;
/// a literal semicolon is written "\\;".
fn typing_bind_args(version: &str) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    let mut push = |cmd: Vec<String>| {
        if !args.is_empty() {
            args.push(";".into());
        }
        args.extend(cmd);
    };
    let s = |x: &str| x.to_string();
    for table in ["copy-mode", "copy-mode-vi"] {
        for c in (0x21u8..=0x7e).map(char::from) {
            let lit = if c == ';' { s("\\;") } else { c.to_string() };
            push(vec![
                s("bind-key"),
                s("-T"),
                s(table),
                lit.clone(),
                s("send-keys"),
                s("-X"),
                s("cancel"),
                s("\\;"),
                s("send-keys"),
                s("-l"),
                lit,
            ]);
        }
        for k in ["Space", "Enter", "BSpace"] {
            push(vec![
                s("bind-key"),
                s("-T"),
                s(table),
                s(k),
                s("send-keys"),
                s("-X"),
                s("cancel"),
                s("\\;"),
                s("send-keys"),
                s(k),
            ]);
        }
    }
    push(vec![
        s("set-option"),
        s("-g"),
        s("@orchestra_typing_keys"),
        s(version),
    ]);
    args
}

/// A stable copy of this binary for commands tmux runs later (the Left
/// key, `claude-open`, /loop): ~/.orchestra/bin/orchestra, replaced by an
/// atomic rename, so rebuilding or upgrading orchestra never leaves tmux
/// pointing at a missing or half-written file.
pub fn orchestra_bin() -> String {
    let exe = std::env::current_exe().ok();
    // A test binary must never replace the real ~/.orchestra/bin/orchestra.
    if cfg!(test) {
        return exe
            .map(|e| e.to_string_lossy().to_string())
            .unwrap_or_else(|| "orchestra".into());
    }
    let dst = paths::state_dir().join("bin").join("orchestra");
    // Its file was replaced while it runs: what is installed now is newer.
    let replaced = |e: &PathBuf| e.to_string_lossy().ends_with(" (deleted)");
    if exe.as_ref().is_some_and(replaced) && dst.exists() {
        return dst.to_string_lossy().to_string();
    }
    if let Some(exe) = &exe {
        let bin = if install_copy(exe, &dst).is_ok() {
            &dst
        } else {
            exe
        };
        return bin.to_string_lossy().to_string();
    }
    "orchestra".to_string()
}

/// Make `dst` a copy of `exe`, unless it already is. One thread at a time:
/// two would write the same temp file, and one could still be writing it when
/// the other has renamed it to `dst` and runs it ("Text file busy").
fn install_copy(exe: &Path, dst: &Path) -> std::io::Result<()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let same = std::fs::metadata(exe)
        .ok()
        .zip(std::fs::metadata(dst).ok())
        .is_some_and(|(a, b)| a.len() == b.len() && a.modified().ok() <= b.modified().ok());
    if same {
        return Ok(());
    }
    // Other processes have a temp file of their own.
    let tmp = dst.with_extension(format!("tmp{}", std::process::id()));
    let done = std::fs::create_dir_all(dst.parent().unwrap_or(dst))
        .and_then(|()| std::fs::copy(exe, &tmp))
        .and_then(|_| std::fs::rename(&tmp, dst));
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

/// A Claude Code session that is currently running, per
/// `claude agents --json` (which lists interactive and background ones).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunningClaude {
    /// A background session; `claude attach <short_id>` opens it.
    Background { short_id: String },
    /// Open in a terminal somewhere else (listed with its pid, no short id).
    Interactive { pid: String },
}

pub fn running_claude(session_id: &str) -> Option<RunningClaude> {
    let out = Command::new("claude")
        .args(["agents", "--json"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    find_running(&String::from_utf8_lossy(&out.stdout), session_id)
}

fn find_running(json: &str, session_id: &str) -> Option<RunningClaude> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    v.as_array()?.iter().find_map(|a| {
        if a.get("sessionId")?.as_str()? != session_id {
            return None;
        }
        let field = |k: &str| {
            a.get(k).map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| v.to_string())
            })
        };
        match a.get("kind").and_then(|k| k.as_str()) {
            Some("background") => Some(RunningClaude::Background {
                short_id: field("id")?,
            }),
            _ => Some(RunningClaude::Interactive {
                pid: field("pid").unwrap_or_else(|| "?".to_string()),
            }),
        }
    })
}

/// One `~/.claude/sessions/<pid>.json` record.
pub(crate) struct ClaudeProc {
    pub(crate) pid: u32,
    pub(crate) proc_start: String,
    pub(crate) session_id: String,
    tmux: String,
    former: Vec<String>,
    updated: u64,
}

/// Claude Code's process records, read once per scan.
pub(crate) fn claude_procs() -> Vec<ClaudeProc> {
    read_claude_procs(&paths::claude_sessions_dir())
}

pub(crate) fn read_claude_procs(dir: &Path) -> Vec<ClaudeProc> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| {
            let text = std::fs::read_to_string(e.path()).ok()?;
            let v: serde_json::Value = serde_json::from_str(&text).ok()?;
            let pid = u32::try_from(v.get("pid")?.as_u64()?).ok()?;
            let session_id = v.get("sessionId")?.as_str()?.to_string();
            let proc_start = match v.get("procStart") {
                Some(serde_json::Value::String(s)) => s.clone(),
                Some(n @ serde_json::Value::Number(_)) => n.to_string(),
                _ => String::new(),
            };
            let tmux = v
                .get("tmux")
                .and_then(|t| t.as_str())
                .unwrap_or_default()
                .to_string();
            let former = v
                .get("formerNames")
                .and_then(|f| f.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|n| n.get("sessionId")?.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let num = |k: &str| v.get(k).and_then(|n| n.as_u64()).unwrap_or(0);
            let updated = num("updatedAt").max(num("startedAt"));
            Some(ClaudeProc {
                pid,
                proc_start,
                session_id,
                tmux,
                former,
                updated,
            })
        })
        .collect()
}

/// The start time of process `pid` (field 22 of /proc/<pid>/stat), None
/// when it is not running. One that ended but was not collected by its parent
/// yet (a zombie) is not running.
pub fn pid_start(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &stat[stat.rfind(')')? + 1..];
    if rest.trim_start().starts_with(['Z', 'X']) {
        return None;
    }
    rest.split_whitespace().nth(19).map(str::to_string)
}

/// This process as `<pid> <start>` (see `pid_start`), so others can tell
/// whether it still runs; empty when its start time is not known.
pub fn this_process() -> &'static str {
    static ME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ME.get_or_init(|| {
        let pid = std::process::id();
        pid_start(pid).map_or_else(String::new, |start| format!("{pid} {start}"))
    })
}

/// Whether process `pid` runs and started at `start` (not a reused pid).
pub fn pid_alive(pid: u32, start: &str) -> bool {
    pid_start(pid).as_deref() == Some(start)
}

#[cfg(test)]
pub(crate) fn rotated_claude_id_in(
    dir: &Path,
    name: &str,
    current: &str,
    alive: impl Fn(u32, &str) -> bool,
) -> Option<String> {
    rotated_claude_id_from(&read_claude_procs(dir), name, current, alive)
}

/// The Claude Code session id that session `current` of tmux session
/// `name` has moved to, if it moved. A live Claude process in that tmux
/// session decides; with none, follow Claude Code's record of earlier
/// ids (`formerNames`) from `current` among that tmux session's records.
pub(crate) fn rotated_claude_id_from(
    procs: &[ClaudeProc],
    name: &str,
    current: &str,
    alive: impl Fn(u32, &str) -> bool,
) -> Option<String> {
    let prefix = format!("{name}:");
    let ours: Vec<&ClaudeProc> = procs
        .iter()
        .filter(|p| p.tmux.starts_with(&prefix))
        .collect();
    let live: Vec<&ClaudeProc> = ours
        .iter()
        .copied()
        .filter(|p| !p.proc_start.is_empty() && alive(p.pid, &p.proc_start))
        .collect();
    let moved_to = |id: &str| (id != current).then(|| id.to_string());
    match live.as_slice() {
        [] => {}
        [one] => return moved_to(&one.session_id),
        _ => {
            // Another Claude in the same tmux session (a second window):
            // only one linked to `current` may move it.
            let linked: Vec<&&ClaudeProc> = live
                .iter()
                .filter(|p| p.session_id == current || p.former.iter().any(|f| f == current))
                .collect();
            return match linked.as_slice() {
                [one] => moved_to(&one.session_id),
                _ => None,
            };
        }
    }
    let mut cur = current.to_string();
    for _ in 0..8 {
        let next = ours
            .iter()
            .filter(|p| p.former.contains(&cur) && p.session_id != cur)
            .max_by_key(|p| p.updated);
        match next {
            Some(p) => cur = p.session_id.clone(),
            None => break,
        }
    }
    (cur != current).then_some(cur)
}

/// Whether Claude Code has written a transcript for `sess` under `id` (a
/// new id has none until its first write, e.g. right after /clear).
pub fn claude_transcript_exists(sess: &Session, id: &str) -> bool {
    let mut c = sess.clone_for_read();
    c.external_id = Some(id.to_string());
    crate::switch::native_transcript(&c).is_some()
}

/// Record that Claude Code moved `sess` to session id `new`.
pub fn adopt_claude_id(sess: &mut Session, new: &str) {
    let old = sess.external_id.clone().unwrap_or_else(|| sess.id.clone());
    if old == new {
        return;
    }
    if !sess.former_ids.contains(&old) {
        sess.former_ids.push(old);
    }
    sess.former_ids.retain(|f| f != new);
    sess.external_id = Some(new.to_string());
}

/// Follow a Claude session to the id Claude Code moved it to. True when
/// `sess` changed (the caller saves it).
pub fn follow_claude_rotation(sess: &mut Session) -> bool {
    sess.backend == Backend::Claude && follow_claude_rotation_in(&claude_procs(), sess)
}

/// `sess` at the id Claude Code may have moved it to: a copy to read with,
/// nothing is saved.
pub(crate) fn followed(sess: &Session, procs: &[ClaudeProc]) -> Session {
    let mut copy = sess.clone_for_read();
    follow_claude_rotation_in(procs, &mut copy);
    copy
}

fn follow_claude_rotation_in(procs: &[ClaudeProc], sess: &mut Session) -> bool {
    // The link follows a remote session (remote/link.rs).
    if sess.backend != Backend::Claude || sess.remote {
        return false;
    }
    let current = sess.external_id.clone().unwrap_or_else(|| sess.id.clone());
    match rotated_claude_id_from(procs, &sess.name, &current, pid_alive) {
        Some(new) if claude_transcript_exists(sess, &new) => {
            adopt_claude_id(sess, &new);
            true
        }
        _ => false,
    }
}

/// The Claude session id to open for `id`, the id the tmux wrapper was
/// started with: the current id of the orchestra session that has (or
/// had) `id`, following Claude Code's moves; `id` itself when no
/// orchestra session claims it. Saves the session when it moved.
pub fn current_claude_id(id: &str) -> String {
    let mut sessions = load_sessions();
    let Some(sess) = claimant(&mut sessions, id) else {
        return id.to_string();
    };
    if follow_claude_rotation(sess) {
        save_session(sess);
    }
    sess.external_id.clone().unwrap_or_else(|| sess.id.clone())
}

/// Whether the agent of the session with this id has recorded no
/// conversation yet, so that only its first command has its prompt.
pub fn unstarted(id: &str) -> bool {
    crate::spawn::find_session(id)
        .is_some_and(|s| s.external_id.is_none() && crate::switch::native_transcript(&s).is_none())
}

/// The Claude session whose id, external id or former id is `id`.
pub(crate) fn claimant<'a>(sessions: &'a mut [Session], id: &str) -> Option<&'a mut Session> {
    sessions.iter_mut().find(|s| {
        s.backend == Backend::Claude
            && (s.id == id
                || s.external_id.as_deref() == Some(id)
                || s.former_ids.iter().any(|f| f == id))
    })
}

/// Shell command tmux runs on Left (see `orchestra tmux-left`). If the
/// orchestra binary is gone the command fails and Left goes to the agent.
fn left_key_check() -> String {
    // Runs inside the tmux server, so bare tmux reaches that same server.
    format!(
        "{} tmux-left '#{{session_name}}' '#{{pane_id}}' '#{{cursor_x}}' '#{{cursor_y}}'",
        sq(&orchestra_bin())
    )
}

/// Whether Left should detach: nothing but blanks or a prompt symbol to the
/// left of the cursor. pi's input starts at column 0; Claude Code's and
/// Codex's start after a `❯` / `›` prompt, where Left on an empty input
/// would otherwise go to the agent (Claude Code opens its agents view).
pub fn at_input_start(line: &str, cursor_x: usize) -> bool {
    line.chars()
        .take(cursor_x)
        .all(|c| c.is_whitespace() || matches!(c, '❯' | '>' | '›' | '│' | '┃' | '|'))
}

/// An output as a terminal leaves it: without colours, and of a line that was
/// written over (a progress bar) only its last state.
pub(crate) fn plain_output(s: &str) -> String {
    let output = strip_ansi(s);
    let lines: Vec<&str> = output
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .map(|l| l.rsplit('\r').next().unwrap_or(l))
        .skip_while(|l| l.trim().is_empty())
        .collect();
    lines.join("\n").trim_end().to_string()
}

/// Strip ANSI CSI (`\x1b[...<final>`) and OSC (`\x1b]...\x07`/`\x1b\\`) escapes.
pub(crate) fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\x1b' {
            match it.peek() {
                Some('[') => {
                    it.next();
                    for ch in it.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    it.next();
                    while let Some(ch) = it.next() {
                        if ch == '\x07' || (ch == '\x1b' && it.peek() == Some(&'\\')) {
                            if ch == '\x1b' {
                                it.next();
                            }
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// If `ansi_line` contains an SGR reverse-video sequence (`\x1b[...7...m`),
/// return the plain text before that cursor cell.
fn reverse_cursor_prefix(ansi_line: &str) -> Option<String> {
    let bytes = ansi_line.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == 0x1b && bytes[i + 1] == b'[' {
            let mut j = i + 2;
            while j < bytes.len() && !(0x40..=0x7e).contains(&bytes[j]) {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'm' {
                let params = &ansi_line[i + 2..j];
                if params.split(';').any(|p| p == "7") {
                    return Some(strip_ansi(&ansi_line[..i]));
                }
            }
            i = j + 1;
        } else {
            i += 1;
        }
    }
    None
}

fn is_border_or_blank(ansi_line: &str) -> bool {
    let plain = strip_ansi(ansi_line);
    let trimmed = plain.trim();
    if trimmed.is_empty() {
        return true;
    }
    let rules = trimmed
        .chars()
        .filter(|&c| matches!(c, '─' | '━' | '═'))
        .count();
    rules >= 4
}

/// Check a pane captured with `-e` (ANSI escapes) for a software reverse-video
/// cursor (used by pi 1.x, which hides the hardware terminal cursor at x=0).
/// Returns `Some(true)` if the software cursor is at the very start of the
/// input, `Some(false)` if there is text before it (or a prior prompt line),
/// or `None` if no software cursor is present.
pub fn software_cursor_at_start(pane_ansi: &str) -> Option<bool> {
    let lines: Vec<&str> = pane_ansi.lines().collect();
    for i in (0..lines.len()).rev() {
        if let Some(prefix) = reverse_cursor_prefix(lines[i]) {
            if !at_input_start(&prefix, prefix.chars().count()) {
                return Some(false);
            }
            // Multi-line prompt: if the line directly above is prompt text
            // (not a horizontal rule or blank), Left should wrap up to it.
            if i > 0 && !is_border_or_blank(lines[i - 1]) {
                return Some(false);
            }
            return Some(true);
        }
    }
    None
}

/// `orchestra tmux-left <session> <pane> <x> <y>`: exit status for the Left
/// binding. Only orchestra's own sessions detach; the binding is global, so
/// any other tmux session gets its Left key unchanged.
pub fn tmux_left_should_detach(session: &str, pane: &str, x: usize, y: usize) -> bool {
    if !paths::sessions_dir()
        .join(session)
        .join("state.json")
        .exists()
    {
        return false;
    }
    // pi 1.x hides the hardware cursor (tmux reports cursor_x = 0) and draws
    // a reverse-video software cursor instead. Inspect the visible pane with
    // ANSI escapes when x == 0 so Left inside text moves the cursor instead
    // of detaching.
    if x == 0 {
        if let Ok(out) = crate::tmux::cmd(["capture-pane", "-p", "-e", "-t", pane])
            .stderr(Stdio::null())
            .output()
        {
            let pane_ansi = String::from_utf8_lossy(&out.stdout);
            if let Some(at_start) = software_cursor_at_start(&pane_ansi) {
                return at_start;
            }
        }
    }
    let y = y.to_string();
    let line = crate::tmux::cmd(["capture-pane", "-p", "-t", pane, "-S", &y, "-E", &y])
        .stderr(Stdio::null())
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default();
    at_input_start(&line, x)
}

/// The command that prints the session's part of ~/.orchestra/env
/// (agent_env.rs).
fn agent_env_command(sess: &Session) -> String {
    let mut out = format!(
        "{} agent-env {}",
        sq(&orchestra_bin()),
        sess.backend.as_str()
    );
    if sess.backend == Backend::Pi {
        out.push_str(&format!(
            " {}",
            sq(&sess.pi_session_dir().to_string_lossy())
        ));
        if let Some(m) = &sess.model {
            out.push_str(&format!(" {}", sq(m)));
        }
    }
    out
}

/// The shell pieces `wrapper_script` puts together.
#[derive(Clone, Copy)]
struct Wrapper<'a> {
    agent_env: &'a str,
    ready_check: &'a str,
    ready_marker: &'a str,
    cargo_env: &'a str,
    unstarted: &'a str,
    /// Reads the first prompt into `orchestra_prompt`; empty without one.
    read_prompt: &'a str,
    /// Deletes the prompt file once it is not needed; fails until then.
    forget_prompt: &'a str,
    first: &'a str,
    restart: &'a str,
}

/// The bash script tmux runs for a session: write the ready marker once
/// `ready_check` passes, run `first`, then `restart` whenever the agent
/// exits. An agent that exits right after starting is retried on a timer
/// (30 s doubling to 300 s), or at once on Enter.
///
/// Each start evaluates what `agent_env` prints in a subshell that becomes
/// the agent: the pane's shell never holds a secret, and a key changed in
/// ~/.orchestra/env is used when the agent restarts.
///
/// While `unstarted` succeeds, the agent has no conversation to reopen:
/// `first`, which has the prompt, runs again instead of `restart`.
///
/// The first prompt is read from its file at each start of `first`, and the
/// file is deleted in the background once the agent has a conversation.
///
/// Claude Code's feedback survey is off: a message that starts with a digit
/// could answer it.
fn wrapper_script(w: &Wrapper) -> String {
    let Wrapper {
        agent_env,
        ready_check,
        ready_marker,
        cargo_env,
        unstarted,
        read_prompt,
        forget_prompt,
        first,
        restart,
    } = w;
    // After the env file, which may set PATH: orchestra's cargo comes first.
    let cargo_env = match *cargo_env {
        "" => String::new(),
        line => format!("{line}; "),
    };
    format!(
        "export COLORTERM=truecolor PI_SKIP_VERSION_CHECK=1 CLAUDE_CODE_DISABLE_FEEDBACK_SURVEY=1
        (
            for i in $(seq 1 30); do
                if {ready_check}; then break; fi
                sleep 0.5
            done
            touch {ready_marker}
            until {forget_prompt}; do sleep 5; done
        ) &
        start_first() {{ {read_prompt} exec {first}; }}
        started=$(date +%s)
        delay=30
        ( eval \"$({agent_env})\"; {cargo_env}start_first )
        while true; do
            # An agent that exits right after starting would otherwise be
            # relaunched every second, flooding the pane with its error. Retry
            # on a timer (30 s doubling to 300 s) so it heals by itself.
            if [ $(( $(date +%s) - started )) -lt 5 ]; then
                printf '\n[orchestra] The agent exited right after starting. Retrying in %ss; press Enter to retry now.\n' \"$delay\"
                read -r -t \"$delay\" _
                delay=$(( delay * 2 > 300 ? 300 : delay * 2 ))
            else
                delay=30
                sleep 1
            fi
            if {unstarted}; then again=first; else again=restart; fi
            started=$(date +%s)
            if [ $again = first ]; then
                ( eval \"$({agent_env})\"; {cargo_env}start_first )
            else
                ( eval \"$({agent_env})\"; {cargo_env}exec {restart} )
            fi
        done"
    )
}

/// Start `script` in a detached tmux session; the error has tmux's reason.
fn new_tmux_session(name: &str, dir: &str, script: &str) -> std::io::Result<()> {
    let out = crate::tmux::cmd([
        "new-session",
        "-d",
        "-s",
        name,
        "-c",
        dir,
        "bash",
        "-c",
        script,
    ])
    .stdout(Stdio::null())
    .output()?;
    if out.status.success() {
        return Ok(());
    }
    let why = String::from_utf8_lossy(&out.stderr);
    Err(std::io::Error::other(
        format!("tmux new-session failed: {}", why.trim())
            .trim_end_matches([':', ' '])
            .to_string(),
    ))
}

/// Spawn the session's agent inside a detached tmux session.
///
/// A background subshell polls the pane until the agent UI has rendered,
/// then touches the ready marker so the TUI shows the session as
/// attachable. pi's footer shows context usage ("%/<ctx>" or "?/<ctx>");
/// Claude Code and Codex are considered up once the pane has content.
///
/// Left arrow (at column 0) and Ctrl+C are bound to detach-client so the
/// user can return to the orchestra TUI without killing the agent. Use
/// Escape to interrupt agent operations.
///
/// A new session on a Sailbox that does not start leaves nothing: its link
/// needed its files before the start.
pub fn spawn(sess: &Session) -> std::io::Result<()> {
    let dir = paths::sessions_dir().join(&sess.name);
    let new = sess.remote && !dir.join("state.json").exists();
    let started = spawn_agent(sess);
    if started.is_err() && new {
        let ours = std::fs::read_to_string(dir.join("state.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<Session>(&t).ok())
            .is_some_and(|s| s.id == sess.id);
        if ours {
            let _ = std::fs::remove_dir_all(&dir);
        }
        let _ = std::fs::remove_dir_all(crate::remote::dir(&sess.id));
        if let Ok(db) = crate::db::Db::open_default() {
            let _ = db.remote_want_end(&sess.id);
        }
    }
    started
}

/// Start only the pane of `sess`, to fetch what its agent on a Sailbox left
/// there: the agent gets no message, and the saved session stays as it is. The
/// worktree may be gone and is not made again: a cleanup may be removing it. So
/// this never goes through `resume`.
pub fn attach(sess: &Session) -> std::io::Result<()> {
    let mut resumed = sess.clone_for_read();
    // Never with its first prompt, also when no transcript came here.
    resumed.origin = Origin::Resumed;
    if resumed.backend == Backend::Claude {
        resumed.external_id.get_or_insert_with(|| sess.id.clone());
    }
    let there = |p: &&str| Path::new(p).is_dir();
    let repo = sess.repo_root.as_deref().unwrap_or_default();
    let dir = [sess.worktree_path.as_str(), repo].into_iter().find(there);
    let Some(dir) = dir else {
        return Err(std::io::Error::other("its repository is gone"));
    };
    spawn_in(&resumed, dir, Some(sess))
}

fn spawn_agent(sess: &Session) -> std::io::Result<()> {
    spawn_in(sess, &sess.worktree_path, None)
}

/// `spawn_agent` with the pane in `dir`. `fetch`: as `attach`, for this session
/// as it is saved.
fn spawn_in(sess: &Session, dir: &str, fetch: Option<&Session>) -> std::io::Result<()> {
    // tmux starts in another folder, without an error, when -c names a missing one.
    if !Path::new(dir).is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("the directory {dir} does not exist"),
        ));
    }
    let prompt = first_prompt(sess);
    if let Some(why) = prompt.and_then(prompt_refusal) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, why));
    }
    // Without the database the agent would start without its role.
    let db = crate::db::Db::open_default().map_err(std::io::Error::other)?;
    let role = prompt_role(&db, &sess.id);
    // A tmux session whose agent exited (wrapper at its retry prompt, or a
    // dead pane) is not running: replace it.
    crate::commands::clear_stale(&sess.name);
    // Two resumes at once (the board, orchestra watch, serve): the second
    // must not remove the first one's ready marker, or that session shows
    // "Starting…" until the grace in `refresh_state` runs out.
    if tmux_sessions().contains_key(&sess.name) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("{} is already running", sess.name),
        ));
    }
    // The agent's wrapper touches its ready marker in here once, maybe before
    // the caller saves the session: on a new install nothing else made it yet.
    std::fs::create_dir_all(paths::sessions_dir())?;
    // A marker left by an earlier run would say the new agent is ready
    // before it has drawn anything.
    let _ = std::fs::remove_file(sess.ready_path());
    let settings = claude_settings(&sess.id, &role);
    let system_prompt = match sess.backend {
        Backend::Pi | Backend::Claude => write_system_prompt(sess, role, &db.phases()),
        Backend::Codex => None,
    };
    let launch = launch_commands(sess, system_prompt.as_deref(), Some(&settings));
    let name = &sess.name;
    let ready_marker = sq(&sess.ready_path().to_string_lossy());
    // Runs inside the tmux server, so bare tmux reaches that same server.
    let ready_check = match sess.backend {
        Backend::Pi => format!("tmux capture-pane -t {name} -p 2>/dev/null | grep -qE '[%?]/'"),
        _ => format!("[ \"$(tmux capture-pane -t {name} -p 2>/dev/null | grep -c .)\" -ge 3 ]"),
    };
    // `*`: a rename moves the folder while the wrapper runs. A box does not
    // have this machine's file: its script brings the prompt.
    let read_prompt = match prompt {
        Some(text) if sess.remote => format!("orchestra_prompt={};", sq(text)),
        Some(_) => format!(
            "orchestra_prompt=\"$(cat {}/*/{})\" || exit 1;",
            sq(&paths::sessions_dir().to_string_lossy()),
            sq(&prompt_file_name(&sess.id))
        ),
        None => String::new(),
    };
    let forget_prompt = match prompt {
        Some(_) if !sess.remote => {
            format!("{} forget-prompt {}", sq(&orchestra_bin()), sq(&sess.id))
        }
        _ => "true".to_string(),
    };
    let wrapper = Wrapper {
        agent_env: &agent_env_command(sess),
        ready_check: &ready_check,
        ready_marker: &ready_marker,
        cargo_env: "",
        unstarted: &format!("{} unstarted {}", sq(&orchestra_bin()), sq(&sess.id)),
        read_prompt: &read_prompt,
        forget_prompt: &forget_prompt,
        first: &launch.first,
        restart: &launch.restart,
    };
    let cmd_str = if sess.remote {
        // The script runs in the box, which shares no cargo folder; the link
        // here touches the marker.
        let there = Wrapper {
            ready_check: "true",
            ready_marker: "/tmp/orchestra-ready",
            ..wrapper
        };
        // A conversation that has begun needs no prompt.
        let again = Wrapper {
            read_prompt: "",
            first: &launch.restart,
            ..there
        };
        let spec = crate::remote::StartSpec {
            run: crate::remote::run_name(sess),
            script: wrapper_script(&there),
            again: wrapper_script(&again),
            cwd: sess.worktree_path.clone(),
            env: crate::remote::link::agent_vars(),
            fetch: fetch.is_some(),
        };
        crate::remote::link::prepare(fetch.unwrap_or(sess), &spec)?
    } else {
        // Without its files PATH would name a folder that is missing.
        let cargo_env = match crate::worktree::enclosing(Path::new(&sess.worktree_path)) {
            Some((repo, _)) => match crate::cargo_share::write_setup(&repo) {
                Ok(()) => cargo_env_line(sess),
                Err(e) => {
                    eprintln!("cargo setup for {}: {e}", repo.display());
                    String::new()
                }
            },
            None => String::new(),
        };
        wrapper_script(&Wrapper {
            cargo_env: &cargo_env,
            ..wrapper
        })
    };

    // Write ~/.tmux.conf if it doesn't exist. The tmux server reads this
    // file on startup (before creating any sessions), so settings like
    // default-terminal are applied before the session's PTY is created.
    // Some hosts set TERM=dumb, so without this, tmux defaults to
    // "screen" (8 colors) causing weird highlighting in agent output.
    let left_check = left_key_check();
    let tmux_conf = paths::home().join(".tmux.conf");
    if !tmux_conf.exists() {
        paths::write_atomic(
            &tmux_conf,
            &format!(
                "\
set -g default-terminal \"screen-256color\"
set -ga terminal-overrides \",*256col*:Tc\"
set -g extended-keys on
set -g extended-keys-format csi-u
set -as terminal-features \",*:hyperlinks\"
set -g remain-on-exit on
# In orchestra sessions, Left detaches back to orchestra when the cursor is
# at the start of the agent's input; otherwise it goes to the agent.
bind-key -n Left if-shell \"{left_check}\" detach-client 'send-keys Left'
bind-key -n C-c detach-client
"
            ),
        )?;
    }

    let prompt_file = paths::sessions_dir()
        .join(name)
        .join(prompt_file_name(&sess.id));
    match prompt.filter(|_| !sess.remote) {
        Some(text) => {
            if let Err(e) = write_prompt(&prompt_file, text) {
                discard_prompt(&prompt_file);
                return Err(e);
            }
        }
        // Left by a start that was stopped before the file was deleted.
        None => {
            let _ = std::fs::remove_file(&prompt_file);
        }
    }

    // Long scrollback, so the whole conversation stays scrollable. It
    // applies to panes created after it is set, hence before new-session.
    let _ = crate::tmux::cmd(["set-option", "-g", "history-limit", "50000"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if let Err(e) = new_tmux_session(name, dir, &cmd_str) {
        discard_prompt(&prompt_file);
        return Err(e);
    }

    // Like the agent alone: no tmux status bar (as in Claude Code's own
    // agents view), mouse wheel scrolls the conversation (without mouse
    // mode tmux turns the wheel into Up/Down, which agents read as prompt
    // history), and tagged so orchestra's click rules apply.
    session_look(name);

    apply_tmux_setup(&left_check);
    Ok(())
}

/// Server-wide tmux settings orchestra relies on: Left returns to the
/// list, Ctrl+C detaches, mouse copy goes to the clipboard, typing after
/// scrolling types, and Left leaves copy mode. Run at every spawn and by
/// `orchestra tmux-setup` (to update a running tmux server in place).
pub fn apply_tmux_setup(left_check: &str) {
    // Set keybindings after session creation as a fallback, in case
    // the tmux server was already running without ~/.tmux.conf.
    let _ = crate::tmux::cmd([
        "bind-key",
        "-n",
        "Left",
        "if-shell",
        left_check,
        "detach-client",
        "send-keys Left",
    ])
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .status();
    let _ = crate::tmux::cmd(["bind-key", "-n", "C-c", "detach-client"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    // Mouse selection copies to your clipboard (OSC 52; allowed by most
    // terminals, iTerm2 needs "Applications in terminal may access
    // clipboard"; browsers usually refuse it). On release: copy, clear the
    // highlight (a kept one lingers while scrolling) and stay at the
    // scrolled position. No "Copied" message: tmux cannot know whether the
    // terminal accepted it.
    let _ = crate::tmux::cmd(["set-option", "-s", "set-clipboard", "on"]).status();
    // Modified keys (Shift+Enter, Shift+Tab, ...) reach the agents in the
    // CSI u encoding pi and Claude Code expect; tmux's default (xterm)
    // makes pi warn at startup. The format option is tmux 3.5+.
    // Agents print links as OSC 8 hyperlinks (text like "PR #5" that
    // points at a URL). tmux passes them to the terminal only if it is
    // told the terminal supports them; otherwise Cmd+click does nothing.
    let has_hyperlinks = crate::tmux::cmd(["show-options", "-sv", "terminal-features"])
        .output()
        .is_ok_and(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .any(|l| l.trim() == "*:hyperlinks")
        });
    if !has_hyperlinks {
        let _ = crate::tmux::cmd(["set-option", "-as", "terminal-features", ",*:hyperlinks"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = crate::tmux::cmd(["set-option", "-s", "extended-keys", "on"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if tmux_server_version().is_some_and(|v| v >= (3, 5)) {
        let _ = crate::tmux::cmd(["set-option", "-s", "extended-keys-format", "csi-u"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    // A "drag" that barely moved (same line, at most one column) is a
    // click: leave copy mode, back to the prompt. A real drag copies and
    // keeps the highlight so you can see what was copied; scrolling or
    // clicking clears it.
    let tiny = "#{&&:#{==:#{selection_start_y},#{selection_end_y}},#{&&:#{<=:#{e|-|:#{selection_end_x},#{selection_start_x}},1},#{>=:#{e|-|:#{selection_end_x},#{selection_start_x}},-1}}}";
    for table in ["copy-mode", "copy-mode-vi"] {
        let _ = crate::tmux::cmd([
            "bind-key",
            "-T",
            table,
            "MouseDragEnd1Pane",
            "if-shell",
            "-F",
            tiny,
            "send-keys -X cancel",
            "send-keys -X copy-pipe-no-clear",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
        for (key, dir) in [
            ("WheelUpPane", "scroll-up"),
            ("WheelDownPane", "scroll-down"),
        ] {
            let _ = crate::tmux::cmd([
                "bind-key",
                "-T",
                table,
                key,
                "select-pane",
                "\\;",
                "send-keys",
                "-X",
                "clear-selection",
                "\\;",
                "send-keys",
                "-X",
                "-N",
                "5",
                dir,
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        }
    }
    bind_typing_in_copy_mode();
    // Quiet copy mode: tmux draws the selection and its position counter
    // (top right) in mode-style, bright yellow by default. Use the theme's
    // selection color instead (tmux 3.4 cannot hide the counter), and a
    // muted style for tmux messages.
    let light = crate::config::Config::load().light();
    let (mode, msg) = if light {
        ("bg=#b4d5ff,fg=default", "bg=default,fg=#666666")
    } else {
        ("bg=#264f78,fg=default", "bg=default,fg=#999999")
    };
    for (opt, val) in [("mode-style", mode), ("message-style", msg)] {
        let _ = crate::tmux::cmd(["set-option", "-g", opt, val])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    // tmux 3.6+ can hide copy mode's position counter and style the
    // selection on its own.
    if tmux_server_version().is_some_and(|v| v >= (3, 6)) {
        for (opt, val) in [
            ("copy-mode-position-format", ""),
            ("copy-mode-selection-style", mode),
        ] {
            let _ = crate::tmux::cmd(["set-option", "-g", opt, val])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        // Copy mode (scrolling) draws its own cursor, which stays on the
        // same screen row while the text scrolls under it. tmux can't hide
        // it, but in 3.6+ it uses the window's cursor options: while an
        // orchestra pane is in copy mode, make it a bar in the terminal's
        // background colour (a block would blank the character under it),
        // and restore the normal cursor on leaving.
        let bg = if light { "colour231" } else { "colour234" };
        let hook = format!(
            "if-shell -F \"#{{&&:#{{@orchestra}},#{{pane_in_mode}}}}\" \"set -w cursor-colour {bg} ; set -w cursor-style bar\" \"set -wu cursor-colour ; set -wu cursor-style\""
        );
        let _ = crate::tmux::cmd(["set-hook", "-g", "pane-mode-changed", &hook])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    // Mouse clicks in orchestra sessions (tagged @orchestra): a click puts
    // you back at the agent's prompt — it leaves copy mode and is not
    // passed to the agent, so agents that track the mouse (Claude Code's
    // attach view, Codex) don't move their cursor onto output text. A drag
    // always makes a tmux selection, for copying. The wheel is unchanged.
    for (table, key, cmd) in [
        ("root", "MouseDown1Pane", ["if-shell", "-F", "#{@orchestra}", "select-pane -t =", "select-pane -t = ; send-keys -M"]),
        ("root", "MouseUp1Pane", ["if-shell", "-F", "#{@orchestra}", "select-pane -t =", "send-keys -M"]),
        ("root", "MouseDrag1Pane", ["if-shell", "-F", "#{@orchestra}", "copy-mode -M",
            "if-shell -F \"#{||:#{pane_in_mode},#{mouse_any_flag}}\" \"send-keys -M\" \"copy-mode -M\""]),
        ("copy-mode", "MouseUp1Pane", ["if-shell", "-F", "#{@orchestra}", "send-keys -X cancel", "send-keys -X clear-selection"]),
        ("copy-mode-vi", "MouseUp1Pane", ["if-shell", "-F", "#{@orchestra}", "send-keys -X cancel", "send-keys -X clear-selection"]),
    ] {
        let _ = crate::tmux::cmd(["bind-key", "-T", table, key].into_iter().chain(cmd))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    // After scrolling (tmux copy mode), Left should still mean "back to
    // orchestra", not "move the copy-mode cursor".
    let is_orch = format!("{} is-orchestra '#{{session_name}}'", sq(&orchestra_bin()));
    for table in ["copy-mode", "copy-mode-vi"] {
        let _ = crate::tmux::cmd([
            "bind-key",
            "-T",
            table,
            "Left",
            "if-shell",
            &is_orch,
            "send-keys -X cancel ; detach-client",
            "send-keys -X cursor-left",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    }
    let _ = bind_attach_keys();
}

/// How many screen rows Cmd+Delete clears on each side of the cursor.
const CLEAR_ROWS: usize = 40;

/// The tmux commands of `bind_attach_keys`, one entry each. `box_check` is
/// the shell command that tells whether the input box may be cleared.
fn attach_key_args(box_check: &str) -> Vec<Vec<String>> {
    // Forward to the end first, then back to the start. Ctrl+U alone removes
    // one screen row in Claude Code; Backspace and Delete join the rows and
    // remove pasted blocks.
    let clear = format!(
        "send-keys{}{}",
        " C-k DC".repeat(CLEAR_ROWS),
        " C-u BSpace".repeat(CLEAR_ROWS)
    );
    let in_orchestra = "#{@orchestra}";
    let commands: [&[&str]; 14] = [
        &["set-option", "-s", "user-keys[927]", "\x1b[27u"],
        &["bind-key", "-T", "root", "User927", "send-keys", "Escape"],
        &[
            "bind-key",
            "-T",
            "copy-mode",
            "User927",
            "send-keys",
            "-X",
            "cancel",
        ],
        &[
            "bind-key",
            "-T",
            "copy-mode-vi",
            "User927",
            "send-keys",
            "-X",
            "clear-selection",
        ],
        &[
            "bind-key",
            "-T",
            "root",
            "C-BSpace",
            "if-shell",
            "-F",
            in_orchestra,
            "send-keys M-BSpace",
            "send-keys C-BSpace",
        ],
        &[
            "bind-key",
            "-T",
            "root",
            "C-h",
            "if-shell",
            "-F",
            in_orchestra,
            "send-keys M-BSpace",
            "send-keys C-h",
        ],
        &[
            "bind-key",
            "-T",
            "root",
            "S-BSpace",
            "if-shell",
            "-F",
            in_orchestra,
            "send-keys BSpace",
            "send-keys S-BSpace",
        ],
        &[
            "bind-key",
            "-T",
            "root",
            "S-Space",
            "if-shell",
            "-F",
            in_orchestra,
            "send-keys Space",
            "send-keys S-Space",
        ],
        &[
            "bind-key",
            "-T",
            "root",
            "C-u",
            "if-shell",
            box_check,
            &clear,
            "send-keys C-u",
        ],
        &[
            "bind-key",
            "-T",
            "root",
            "S-Tab",
            "if-shell",
            "-F",
            in_orchestra,
            "send-keys BTab",
            "send-keys S-Tab",
        ],
        &[
            "bind-key",
            "-T",
            "root",
            "C-S--",
            "if-shell",
            "-F",
            in_orchestra,
            "send-keys -H 1f",
            "send-keys C-S--",
        ],
        &[
            "bind-key",
            "-T",
            "root",
            "C-_",
            "if-shell",
            "-F",
            in_orchestra,
            "send-keys -H 1f",
            "send-keys C-_",
        ],
        &[
            "bind-key",
            "-T",
            "root",
            "C-/",
            "if-shell",
            "-F",
            in_orchestra,
            "send-keys -H 1f",
            "send-keys C-/",
        ],
        // Ctrl+J adds a line in Claude Code, pi and codex.
        &[
            "bind-key",
            "-T",
            "root",
            "S-Enter",
            "if-shell",
            "-F",
            in_orchestra,
            "send-keys C-j",
            "send-keys S-Enter",
        ],
    ];
    let mut args: Vec<Vec<String>> = commands
        .iter()
        .map(|c| c.iter().map(|a| a.to_string()).collect())
        .collect();
    // Typing after scrolling up goes to the agent, as in typing_bind_args.
    for table in ["copy-mode", "copy-mode-vi"] {
        for (key, to) in [
            ("M-BSpace", "M-BSpace"),
            ("C-BSpace", "M-BSpace"),
            ("C-h", "M-BSpace"),
            ("S-BSpace", "BSpace"),
            ("S-Space", "Space"),
            ("S-Enter", "C-j"),
        ] {
            args.push(
                [
                    "bind-key",
                    "-T",
                    table,
                    key,
                    "send-keys",
                    "-X",
                    "cancel",
                    "\\;",
                    "send-keys",
                    to,
                ]
                .map(String::from)
                .to_vec(),
            );
        }
    }
    args
}

/// Bind the keys a terminal sends differently while the kitty protocol is on
/// (Esc; Delete, Space, Tab or Enter with a modifier; Ctrl+_ and Ctrl+/), plus
/// Cmd+Delete (Ctrl+U), for an attached session. tmux 3.3 does not decode
/// `CSI 27u`, so Esc needs a user key. True if tmux took them all.
pub fn bind_attach_keys() -> bool {
    let box_check = format!(
        "{} tmux-box '#{{session_name}}' '#{{pane_id}}'",
        sq(&orchestra_bin())
    );
    let args = attach_key_args(&box_check).join(&";".to_string());
    crate::tmux::cmd(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// The running tmux server's version as (major, minor), e.g. "3.7c" → (3, 7).
fn tmux_server_version() -> Option<(u32, u32)> {
    let out = crate::tmux::cmd(["display-message", "-p", "#{version}"])
        .output()
        .ok()?;
    parse_tmux_version(String::from_utf8_lossy(&out.stdout).trim())
}

fn parse_tmux_version(v: &str) -> Option<(u32, u32)> {
    let v = v.trim_start_matches("tmux ").trim_start_matches("next-");
    let (maj, rest) = v.split_once('.')?;
    let minor: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    Some((maj.parse().ok()?, minor.parse().ok()?))
}

/// `orchestra tmux-setup`: apply the settings above to the running tmux
/// server now (typing keys are re-bound even if already marked), and tag
/// and style every running orchestra session.
pub fn tmux_setup_now() {
    let _ = crate::tmux::cmd(["set-option", "-gu", "@orchestra_typing_keys"]).status();
    apply_tmux_setup(&left_key_check());
    let out = crate::tmux::cmd(["list-sessions", "-F", "#{session_name}"]).output();
    for name in out
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default()
        .lines()
    {
        if paths::sessions_dir().join(name).join("state.json").exists() {
            session_look(name);
        }
    }
}

/// Per-session tmux options for an orchestra session: tagged @orchestra
/// (mouse rules above apply only to these), no status bar, mouse on, and
/// key bindings also apply to keys that arrive in one burst (ssh lag);
/// otherwise Esc, bound for the kitty protocol, would be lost.
pub fn session_look(name: &str) {
    for (opt, val) in [
        ("@orchestra", "1"),
        ("status", "off"),
        ("mouse", "on"),
        ("assume-paste-time", "0"),
    ] {
        let _ = crate::tmux::cmd(["set-option", "-t", name, opt, val])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

pub fn load_sessions() -> Vec<Session> {
    let live = tmux_sessions();
    load_sessions_with(&live)
}

/// Load sessions from disk using an already-fetched `tmux_sessions()` map
/// (zero extra tmux subprocesses).
pub fn load_sessions_with(live: &HashMap<String, bool>) -> Vec<Session> {
    let mut sessions = Vec::new();
    if let Ok(entries) = std::fs::read_dir(paths::sessions_dir()) {
        for entry in entries.flatten() {
            let path = entry.path().join("state.json");
            if let Ok(content) = std::fs::read_to_string(&path) {
                if let Ok(mut sess) = serde_json::from_str::<Session>(&content) {
                    sess.state = if live.contains_key(&sess.name) {
                        sess.state
                    } else {
                        SessionState::Completed
                    };
                    if sess.id.is_empty() {
                        sess.id = uuid::Uuid::new_v4().to_string();
                    }
                    sessions.push(sess);
                }
            }
        }
    }
    // Sort by created_at descending (newest first).
    sessions.sort_by_key(|s| std::cmp::Reverse(s.created_at));
    sessions
}

/// On quit: nothing to write. Every change is saved when it happens, and
/// stopped sessions are kept so they can be resumed; only deleting a
/// session removes its state. (Rewriting here would also let a second
/// orchestra window overwrite newer state with its stale copy.)
pub fn save_sessions(_sessions: &[Session]) {}

/// Every tmux session, and whether a terminal has it open, from a single
/// `tmux list-sessions` call (empty when no tmux server is running).
pub fn tmux_sessions() -> HashMap<String, bool> {
    let Ok(out) = crate::tmux::cmd([
        "list-sessions",
        "-F",
        "#{session_name}\t#{session_attached}",
    ])
    .stderr(Stdio::null())
    .output() else {
        return HashMap::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .map(|(name, attached)| (name.to_string(), attached != "0"))
        .collect()
}

/// Kill tmux session `name`; true when it was there.
pub fn kill_tmux(name: &str) -> bool {
    // `=`: exact name; else tmux may kill one whose name starts with it.
    crate::tmux::cmd(["kill-session", "-t", &format!("={name}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Rename a tmux session; what runs in it and who is attached stay.
pub fn rename_tmux(old: &str, new: &str) -> bool {
    crate::tmux::cmd(["rename-session", "-t", &format!("={old}"), new])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Check if a tmux session is alive. A tmux that does not answer in time
/// counts as yes: only positive evidence makes a session gone.
pub fn tmux_alive(name: &str) -> bool {
    // `=`: exact name; without it tmux falls back to a prefix match.
    match crate::tmux::output(["has-session", "-t", &format!("={name}")]) {
        Ok(out) => out.status.success(),
        Err(e) => e.kind() == std::io::ErrorKind::TimedOut,
    }
}

/// Save a single session's state to disk. Called immediately after
/// dispatch so that the session survives TUI crashes/upgrades — the
/// TUI process is the control plane and can be killed at any time,
/// but the session state must persist so a restarted TUI can find it.
/// It writes the whole session; use `update` to change one that is saved.
pub fn save_session(sess: &Session) {
    let _lock = state_lock(&crate::lead::locks_dir(), &sess.id);
    let dir = paths::sessions_dir();
    std::fs::create_dir_all(dir.join(&sess.name)).ok();
    write_state(&dir, sess);
}

/// Held while a session's state.json is read, changed and written, or
/// written whole. Never hold it during a tmux call.
fn state_lock(locks: &Path, id: &str) -> Option<crate::lead::LockFile> {
    let lock = crate::lead::open_lock(locks, &format!("state-{id}")).ok()?;
    lock.0.lock().ok()?;
    Some(lock)
}

/// The caller holds `state_lock`.
fn write_state(sessions: &Path, sess: &Session) {
    if let Ok(json) = serde_json::to_string_pretty(sess) {
        paths::write_atomic(&sessions.join(&sess.name).join("state.json"), &json).ok();
    }
}

/// Make `change` to the session as it is saved now, and take the rest from
/// there: another process may have switched or renamed it since `sess` was
/// read. Only `state` stays as `sess` has it. False when the session was
/// deleted: then `sess` alone changes and nothing is written.
pub fn update(sess: &mut Session, change: impl FnOnce(&mut Session)) -> bool {
    update_in(
        &paths::sessions_dir(),
        &crate::lead::locks_dir(),
        sess,
        change,
    )
}

fn update_in(
    sessions: &Path,
    locks: &Path,
    sess: &mut Session,
    change: impl FnOnce(&mut Session),
) -> bool {
    let _lock = state_lock(locks, &sess.id);
    let saved = saved_in(sessions, sess);
    let found = saved.is_some();
    if let Some(saved) = saved {
        take_saved(sess, saved);
    }
    change(sess);
    if found {
        write_state(sessions, sess);
    }
    found
}

/// `sess` as it is saved now, also under another name; None when deleted.
fn saved_in(sessions: &Path, sess: &Session) -> Option<Session> {
    crate::spawn::find_session_in(sessions, &sess.name)
        .filter(|s| s.id == sess.id)
        .or_else(|| crate::spawn::find_session_in(sessions, &sess.id))
}

fn deleted_error(sess: &Session) -> String {
    format!("'{}' was deleted", sess.display_title())
}

/// Save what starting its agent decided about `sess`: the agent, its
/// conversation and that it runs. Its name, title and folder stay as saved,
/// since it may have been renamed meanwhile, and a session deleted meanwhile
/// is not written back: false, and the caller stops the agent it started.
#[must_use]
pub fn save_agent(sess: &mut Session) -> bool {
    save_agent_in(&paths::sessions_dir(), &crate::lead::locks_dir(), sess)
}

fn save_agent_in(sessions: &Path, locks: &Path, sess: &mut Session) -> bool {
    let started = sess.clone_for_read();
    update_in(sessions, locks, sess, |s| {
        s.backend = started.backend;
        s.model = started.model;
        s.origin = started.origin;
        s.external_id = started.external_id;
        s.former_ids = started.former_ids;
        s.segments = started.segments;
        s.carried = started.carried;
        s.state = started.state;
        s.stopped = started.stopped;
    })
}

/// Replace `sess` with `saved`, except its `state`, which comes from tmux.
fn take_saved(sess: &mut Session, saved: Session) {
    let state = sess.state;
    *sess = saved;
    sess.state = state;
}

fn local(at: u64) -> chrono::DateTime<chrono::Local> {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_opt(at as i64, 0)
        .single()
        .unwrap_or_else(chrono::Local::now)
}

/// One suspend.log line: local time, session, reason, idle minutes.
pub fn stop_log_line(name: &str, stop: &Stop) -> String {
    let reason = match stop.reason {
        StopReason::Idle => "idle",
        StopReason::Command => "/suspend",
        StopReason::Finished => "finished",
    };
    format!(
        "{}  session={name}  reason={reason}  idle_minutes={}",
        local(stop.at).format("%Y-%m-%d %H:%M:%S"),
        stop.idle_minutes
    )
}

/// Append `text` and a newline to `<logs_dir>/<file>`; errors are ignored. In
/// one write, so that the lines of two writers never mix.
pub fn append_log(logs_dir: &Path, file: &str, text: &str) {
    use std::io::Write;
    let _ = std::fs::create_dir_all(logs_dir);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(logs_dir.join(file))
    {
        let _ = f.write_all(format!("{text}\n").as_bytes());
    }
}

/// Append a stop to `<logs_dir>/suspend.log`; errors are ignored.
pub fn append_stop_log(logs_dir: &Path, name: &str, stop: &Stop) {
    append_log(logs_dir, "suspend.log", &stop_log_line(name, stop));
}

/// Lines of a failed resume's screen kept in resume.log.
const RESUME_LOG_LINES: usize = 40;

/// Above this size resume.log is cut to its last half before a new entry.
const RESUME_LOG_MAX: usize = 1_000_000;

/// Keep only the last `max / 2` bytes of `path`, from the start of a line,
/// when it is larger than `max`. Errors are ignored.
pub(crate) fn trim_log(path: &Path, max: usize) {
    if !std::fs::metadata(path).is_ok_and(|m| m.len() > max as u64) {
        return;
    }
    if let Ok(bytes) = std::fs::read(path) {
        let tail = &bytes[bytes.len().saturating_sub(max / 2)..];
        let start = tail.iter().position(|b| *b == b'\n').map_or(0, |i| i + 1);
        let _ = std::fs::write(path, &tail[start..]);
    }
}

/// Append a failed resume of session `name` to `<logs_dir>/resume.log`: the
/// time, which try it was ("1/3"), and the end of the agent's `screen`
/// (None: its tmux session was gone). Errors are ignored.
pub fn append_resume_log(logs_dir: &Path, name: &str, attempt: &str, screen: Option<&str>) {
    let mut text = format!(
        "{}  session={name}  try={attempt}  agent exited",
        local(unix_now()).format("%Y-%m-%d %H:%M:%S")
    );
    let screen = screen.unwrap_or("(no screen: the tmux session was gone)");
    let lines: Vec<&str> = screen.lines().filter(|l| !l.trim().is_empty()).collect();
    for l in &lines[lines.len().saturating_sub(RESUME_LOG_LINES)..] {
        text.push_str("\n    ");
        text.push_str(l.trim_end());
    }
    trim_log(&logs_dir.join("resume.log"), RESUME_LOG_MAX);
    append_log(logs_dir, "resume.log", &text);
}

/// "1 idle minute" or "<n> idle minutes".
pub fn idle_minutes_text(n: u64) -> String {
    if n == 1 {
        "1 idle minute".into()
    } else {
        format!("{n} idle minutes")
    }
}

/// Kanban RHS label for a stopped session, in local time.
pub fn stopped_label(stop: Option<&Stop>, now: u64) -> String {
    let Some(stop) = stop else {
        return "Stopped · reply or Enter restarts it with its conversation".into();
    };
    let at = local(stop.at);
    let when = if at.date_naive() == local(now).date_naive() {
        format!("at {}", at.format("%H:%M"))
    } else {
        format!("{} at {}", at.format("%b %-d"), at.format("%H:%M"))
    };
    if stop.reason == StopReason::Finished {
        return format!("Stopped {when} · work done · reply or Enter restarts it");
    }
    let by = if stop.reason == StopReason::Command {
        " by /suspend"
    } else {
        ""
    };
    let idle = match stop.idle_minutes {
        0 => String::new(),
        n => format!(" after {}", idle_minutes_text(n)),
    };
    format!("Stopped {when}{by}{idle} · reply or Enter restarts it")
}

/// Stop a session's agent: kill its tmux session, mark it Completed, record
/// the stop in Session.stopped and ~/.orchestra/logs/suspend.log, save it.
/// False, with nothing changed, when orchestra stops it on its own (Idle,
/// Finished) while a message is on its way to it or held for it, or when it
/// no longer runs.
pub fn stop(sess: &mut Session, reason: StopReason, idle_minutes: u64) -> bool {
    stop_unless(sess, reason, idle_minutes, |db, s| db.outbox_waits(&s.id))
}

/// `stop` for the cleanup of its Done task. A held notice does not keep a
/// session whose Sailbox was never filled: no agent runs that could take it.
/// The notice stays, for a chat that is taken up again.
pub fn stop_for_cleanup(sess: &mut Session) -> bool {
    stop_unless(sess, StopReason::Finished, 0, message_keeps)
}

fn message_keeps(db: &crate::db::Db, sess: &Session) -> bool {
    let filled = || {
        db.remote_of(&sess.id)
            .map_or(true, |b| b.is_some_and(|b| b.ready_at > 0))
    };
    if sess.remote && !filled() {
        db.outbox_sends(&sess.id)
    } else {
        db.outbox_waits(&sess.id)
    }
}

/// `stop`; `waits`: whether a message keeps the session.
fn stop_unless(
    sess: &mut Session,
    reason: StopReason,
    idle_minutes: u64,
    waits: impl Fn(&crate::db::Db, &Session) -> bool,
) -> bool {
    let _lock = if reason == StopReason::Command {
        None
    } else {
        match crate::commands::try_stop_lock(&sess.name) {
            Some(lock) => Some(lock),
            None => return false,
        }
    };
    if reason != StopReason::Command {
        match crate::db::Db::open_default() {
            Ok(db) if !waits(&db, sess) => {}
            Ok(_) => return false,
            // A message may be waiting for it.
            Err(e) => {
                crate::watch::log(&format!("{} not stopped: {e}", sess.name));
                return false;
            }
        }
    }
    if sess.remote && tmux_alive(&sess.name) {
        // Its work comes here first. One that fails is saved at the box's end.
        let slept = crate::remote::ask(sess, "sleep", std::time::Duration::from_secs(30));
        if let Err(e) = slept {
            crate::remote::log(&format!("{}: stopped without sleep: {e}", sess.name));
        }
    }
    // Until the stop is saved: see `resume`.
    let _stopping = stop_lock(sess);
    // Another board may have stopped it just before this one got the lock.
    if !crate::commands::end_agent(sess) && reason != StopReason::Command {
        return false;
    }
    let _ = std::fs::remove_file(paths::sessions_dir().join(format!("{}.ready", sess.name)));
    let stop = Stop {
        at: unix_now(),
        reason,
        idle_minutes,
    };
    append_stop_log(&paths::state_dir().join("logs"), &sess.name, &stop);
    update(sess, |s| {
        s.state = SessionState::Completed;
        s.stopped = Some(stop);
        s.folder_note = None;
    });
    true
}

/// Held while `sess` is being stopped. The end of its turn in Codex's daemon can
/// take seconds after its tmux session is gone. None when it cannot be made: a
/// stop goes on without it.
fn stop_lock(sess: &Session) -> Option<crate::lead::LockFile> {
    crate::lead::lock(&format!("stop-{}", sess.id)).ok()
}

/// Start a stopped session's agent again on its own transcript (pi
/// --continue, claude --resume, codex resume), in its directory, under the
/// same name, and save it. A missing directory is made again (folder.rs),
/// which runs git, and a cleanup of its task or a stop is waited for: not on the
/// UI thread. A session renamed or switched
/// since `sess` was read is started as it is saved; one deleted since is not
/// started. Returns whether it started the agent: false when it already ran.
pub fn resume(sess: &mut Session) -> Result<bool, String> {
    // Only waits: the stop would end the turn of the new agent too, and then
    // save the session as stopped.
    drop(stop_lock(sess));
    // Typing a reply starts the agent, and Enter must not start it a second
    // time; a cleanup of its task must not remove the folder under it.
    let _folder = crate::folder::lock(sess)?;
    let saved = saved_in(&paths::sessions_dir(), sess).ok_or_else(|| deleted_error(sess))?;
    take_saved(sess, saved);
    crate::folder::ensure(sess)
        .map_err(|e| format!("{} can't resume: {e}", sess.display_title()))?;
    // Claude Code may have moved the session to a new id (a branch, e.g.
    // after an account change): resume that one, not the old copy.
    follow_claude_rotation(sess);
    match (sess.backend, crate::switch::native_transcript(sess)) {
        (_, None) => {} // nothing recorded yet: start fresh with its prompt
        (Backend::Pi, Some(_)) => sess.origin = Origin::Resumed,
        (Backend::Claude, Some(_)) => {
            sess.origin = Origin::Resumed;
            if sess.external_id.is_none() {
                sess.external_id = Some(sess.id.clone());
            }
        }
        (Backend::Codex, Some(_)) => {
            sess.origin = Origin::Resumed;
            if sess.external_id.is_none() {
                // (unclear: codex-open picks one when it starts)
                sess.external_id = crate::codex_server::own_thread(sess).ok().flatten();
            }
        }
    }
    sess.stopped = None;
    // A tmux session whose agent exited (wrapper at its retry prompt, or a
    // dead pane) is not running: replace it.
    crate::commands::clear_stale(&sess.name);
    if tmux_sessions().contains_key(&sess.name) {
        // Already resumed by someone else: keep its agent and its marker. What
        // was read above may be older than a switch that started it.
        update(sess, |s| s.stopped = None);
        return Ok(false);
    }
    let _ = std::fs::remove_file(paths::sessions_dir().join(format!("{}.ready", sess.name)));
    sess.state = SessionState::Initializing;
    spawn(sess).map_err(|e| format!("Resume failed: {e}"))?;
    if !save_agent(sess) {
        // Deleted while it started: no list would show it.
        kill_tmux(&sess.name);
        let _ = std::fs::remove_file(ready_marker(&sess.name));
        return Err(deleted_error(sess));
    }
    Ok(true)
}

/// Words of a session name before its number, and their longest total length.
const NAME_WORDS: usize = 3;
const NAME_CHARS: usize = 32;

/// `word` as a part of a session name; None when it says nothing about the
/// task: a path or URL, an id (uuid, commit), an article, bare punctuation.
fn name_word(word: &str) -> Option<String> {
    let clean = crate::rename::sanitize_name(word);
    let is_id = |part: &str| {
        part.len() >= 7
            && part.chars().all(|c| c.is_ascii_hexdigit())
            && part.chars().any(|c| c.is_ascii_digit())
    };
    let noise = clean.is_empty()
        || word.contains('/')
        || clean.split('-').any(is_id)
        || matches!(clean.as_str(), "a" | "an" | "the");
    (!noise).then_some(clean)
}

/// The readable part of a session name, valid for tmux, git and a folder:
/// the first words of `text` that say something, cut to `NAME_CHARS`.
fn name_base(text: &str) -> String {
    let words: Vec<String> = text
        .split_whitespace()
        .filter_map(name_word)
        .take(NAME_WORDS)
        .collect();
    let mut base = String::new();
    for word in words {
        if base.is_empty() {
            base = word.chars().take(NAME_CHARS).collect();
        } else if base.chars().count() + 1 + word.chars().count() <= NAME_CHARS {
            base = format!("{base}-{word}");
        } else {
            break;
        }
    }
    match base.trim_end_matches('-') {
        "" => "task".to_string(),
        base => base.to_string(),
    }
}

/// A new session's name (tmux, worktree, branch) from its title or prompt.
pub fn generate_name(text: &str) -> String {
    let base = name_base(text);
    // Not the time: two agents can start in the same second.
    let mut name = String::new();
    for _ in 0..100 {
        let suffix = uuid::Uuid::new_v4().as_u128() % 10000;
        name = format!("{base}-{suffix:04}");
        if !paths::sessions_dir().join(&name).exists() {
            break;
        }
    }
    name
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::from_secs(0))
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn threads_that_install_the_copy_at_once_write_it_once() {
        use std::os::unix::fs::MetadataExt;
        let tmp = tempfile::tempdir().unwrap();
        let exe = tmp.path().join("exe");
        let dst = tmp.path().join("bin/orchestra");
        std::fs::write(&exe, vec![7; 4 << 20]).unwrap();
        let start = std::sync::Barrier::new(8);
        let inodes: Vec<u64> = std::thread::scope(|s| {
            let threads: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| {
                        start.wait();
                        install_copy(&exe, &dst).unwrap();
                        std::fs::metadata(&dst).unwrap().ino()
                    })
                })
                .collect();
            threads.into_iter().map(|t| t.join().unwrap()).collect()
        });
        assert!(inodes.iter().all(|i| *i == inodes[0]), "{inodes:?}");
        assert!(std::fs::read(&dst).unwrap() == std::fs::read(&exe).unwrap());
        assert_eq!(
            std::fs::read_dir(tmp.path().join("bin")).unwrap().count(),
            1
        );

        // Another binary replaces it, in a new file.
        std::fs::write(&exe, "newer").unwrap();
        install_copy(&exe, &dst).unwrap();
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), "newer");
    }

    #[test]
    fn an_update_keeps_a_switch_made_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let (sessions, locks) = (dir.path().join("sessions"), dir.path().join("locks"));
        let mut mine = Session::new("a".into(), "p".into(), "/tmp".into(), Backend::Claude);
        mine.state = SessionState::Working;
        let mut other = mine.clone_for_read();
        other.name = "a2".into();
        other.backend = Backend::Codex;
        other.model = Some("gpt-6".into());
        other.external_id = Some("thread-1".into());
        other.state = SessionState::Completed;
        std::fs::create_dir_all(sessions.join("a2")).unwrap();
        write_state(&sessions, &other);

        let title = |s: &mut Session| s.title = Some("new".into());
        assert!(update_in(&sessions, &locks, &mut mine, title));
        let saved = crate::spawn::find_session_in(&sessions, "a2").unwrap();
        for s in [&mine, &saved] {
            assert_eq!(s.name, "a2");
            assert_eq!(s.title.as_deref(), Some("new"));
            assert_eq!(s.backend, Backend::Codex);
            assert_eq!(s.model.as_deref(), Some("gpt-6"));
            assert_eq!(s.external_id.as_deref(), Some("thread-1"));
            assert_eq!(s.state, SessionState::Working);
        }
        assert!(!sessions.join("a").exists());
    }

    #[test]
    fn saving_a_started_agent_keeps_a_rename_made_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let (sessions, locks) = (dir.path().join("sessions"), dir.path().join("locks"));
        let mut mine = Session::new("a".into(), "p".into(), "/w/a".into(), Backend::Claude);
        let mut renamed = mine.clone_for_read();
        renamed.name = "a2".into();
        renamed.title = Some("new".into());
        renamed.worktree_path = "/w/a2".into();
        renamed.branch = Some("worktree-a2".into());
        std::fs::create_dir_all(sessions.join("a2")).unwrap();
        write_state(&sessions, &renamed);

        mine.backend = Backend::Codex;
        mine.model = Some("gpt-6".into());
        mine.state = SessionState::Initializing;
        mine.carried = Some("still waiting".into());
        assert!(save_agent_in(&sessions, &locks, &mut mine));
        let saved = crate::spawn::find_session_in(&sessions, "a2").unwrap();
        for s in [&mine, &saved] {
            assert_eq!(s.name, "a2");
            assert_eq!(s.title.as_deref(), Some("new"));
            assert_eq!(s.worktree_path, "/w/a2");
            assert_eq!(s.branch.as_deref(), Some("worktree-a2"));
            assert_eq!(s.backend, Backend::Codex);
            assert_eq!(s.model.as_deref(), Some("gpt-6"));
            assert_eq!(s.carried.as_deref(), Some("still waiting"));
            assert_eq!(s.state, SessionState::Initializing);
        }

        std::fs::remove_dir_all(sessions.join("a2")).unwrap();
        assert!(!save_agent_in(&sessions, &locks, &mut mine));
        assert_eq!(std::fs::read_dir(&sessions).unwrap().count(), 0);
    }

    #[test]
    fn a_deleted_session_is_not_resumed() {
        // Its folder exists: only the missing state.json stops it.
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().to_string_lossy().into_owned();
        let mut s = Session::new("gone-1".into(), "p".into(), folder, Backend::Claude);
        s.title = Some("Gone".into());
        assert_eq!(resume(&mut s), Err("'Gone' was deleted".into()));
        assert!(!paths::sessions_dir().join("gone-1").exists());
    }

    #[test]
    fn an_update_does_not_bring_back_a_deleted_session() {
        let dir = tempfile::tempdir().unwrap();
        let (sessions, locks) = (dir.path().join("sessions"), dir.path().join("locks"));
        std::fs::create_dir_all(&sessions).unwrap();
        let mut mine = Session::new("a".into(), "p".into(), "/tmp".into(), Backend::Claude);
        let title = |s: &mut Session| s.title = Some("new".into());
        assert!(!update_in(&sessions, &locks, &mut mine, title));
        assert_eq!(mine.title.as_deref(), Some("new"));
        assert_eq!(std::fs::read_dir(&sessions).unwrap().count(), 0);
    }

    #[test]
    fn names_made_in_the_same_second_differ() {
        let names: std::collections::HashSet<String> =
            (0..5).map(|_| generate_name("# You are the")).collect();
        assert!(names.len() > 1, "{names:?}");
        assert!(names.iter().all(|n| n.starts_with("you-are-")));
    }

    #[test]
    fn names_skip_paths_ids_and_noise() {
        for (text, want) in [
            (
                "Read /root/.orchestra/tasks/01a2aa71-8564-7a72/plan.md and fix it",
                "read-and-fix",
            ),
            (
                "Small bug: `orchestra spawn` names the session",
                "small-bug-orchestra",
            ),
            ("Add a collapsible sidebar", "add-collapsible-sidebar"),
            (
                "- (see https://x.io/a) revert 324dbce now",
                "see-revert-now",
            ),
            ("Fix SKY-1234 --title", "fix-sky-1234-title"),
            ("/root/a.md 01a2aa71-8564 — the", "task"),
            ("", "task"),
        ] {
            assert_eq!(name_base(text), want, "{text}");
        }
    }

    #[test]
    fn names_are_capped() {
        assert_eq!(name_base(&"x".repeat(90)), "x".repeat(NAME_CHARS));
        assert_eq!(
            name_base("internationalization configuration cleanup"),
            "internationalization"
        );
        let cut = format!("{}-tail", "x".repeat(NAME_CHARS - 1));
        assert_eq!(name_base(&cut), "x".repeat(NAME_CHARS - 1));
    }

    #[test]
    fn attach_keys_keep_escape_and_delete_words() {
        let args = attach_key_args("check");
        assert_eq!(args.len(), 26);
        assert_eq!(args[0], ["set-option", "-s", "user-keys[927]", "\x1b[27u"]);
        assert_eq!(
            args[1],
            ["bind-key", "-T", "root", "User927", "send-keys", "Escape"]
        );
        assert_eq!(
            args[4],
            [
                "bind-key",
                "-T",
                "root",
                "C-BSpace",
                "if-shell",
                "-F",
                "#{@orchestra}",
                "send-keys M-BSpace",
                "send-keys C-BSpace"
            ]
        );
        let clear = format!(
            "send-keys{}{}",
            " C-k DC".repeat(40),
            " C-u BSpace".repeat(40)
        );
        assert_eq!(
            args[8],
            [
                "bind-key",
                "-T",
                "root",
                "C-u",
                "if-shell",
                "check",
                &clear,
                "send-keys C-u"
            ]
        );
    }

    #[test]
    fn spawn_refuses_a_missing_directory() {
        let s = Session::new(
            "missing-dir".into(),
            "p".into(),
            "/nonexistent/x".into(),
            Backend::Claude,
        );
        let e = spawn(&s).unwrap_err().to_string();
        assert!(e.contains("/nonexistent/x does not exist"), "{e}");
    }

    #[test]
    fn spawn_refuses_a_prompt_no_agent_can_take() {
        let dir = tempfile::tempdir().unwrap();
        let s = Session::new(
            "long-prompt".into(),
            "x".repeat(200_000),
            dir.path().to_string_lossy().to_string(),
            Backend::Claude,
        );
        let e = spawn(&s).unwrap_err().to_string();
        assert!(e.contains("at most 128 KB"), "{e}");
        assert!(
            forget_prompt_in(&paths::sessions_dir(), &s.id, false),
            "a prompt file was left"
        );
    }

    #[test]
    fn a_session_with_a_conversation_has_no_first_prompt() {
        for backend in [Backend::Pi, Backend::Claude, Backend::Codex] {
            let mut s = sess(backend, "do x");
            assert_eq!(first_prompt(&s), Some("do x"));
            s.external_id = Some("abc".into());
            assert_eq!(first_prompt(&s), None);
        }
    }

    #[test]
    fn a_prompt_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("s").join(prompt_file_name("ID"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_prompt(&path, "new prompt").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new prompt");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn a_discarded_prompt_leaves_only_a_saved_session() {
        let tmp = tempfile::tempdir().unwrap();
        let new = tmp.path().join("new").join("prompt-A");
        let saved = tmp.path().join("saved").join("prompt-B");
        write_prompt(&new, "p").unwrap();
        write_prompt(&saved, "p").unwrap();
        let state = saved.with_file_name("state.json");
        std::fs::write(&state, "{}").unwrap();
        discard_prompt(&new);
        discard_prompt(&saved);
        assert!(!new.parent().unwrap().exists());
        assert!(!saved.exists());
        assert!(state.exists());
    }

    #[test]
    fn a_prompt_is_forgotten_once_the_agent_started() {
        let tmp = tempfile::tempdir().unwrap();
        let own = tmp.path().join("a").join("prompt-ID");
        let other = tmp.path().join("b").join("prompt-OTHER");
        write_prompt(&own, "p").unwrap();
        write_prompt(&other, "p").unwrap();
        assert!(!forget_prompt_in(tmp.path(), "ID", false));
        assert!(own.exists());
        assert!(forget_prompt_in(tmp.path(), "ID", true));
        assert!(!own.exists());
        assert!(other.exists());
        assert!(forget_prompt_in(tmp.path(), "ID", false));
    }

    #[test]
    fn prompts_no_agent_can_take_are_refused() {
        assert_eq!(prompt_refusal(&"x".repeat(MAX_PROMPT_BYTES)), None);
        let long = prompt_refusal(&"x".repeat(MAX_PROMPT_BYTES + 1)).unwrap();
        assert!(long.contains("at most 128 KB"), "{long}");
        let nul = prompt_refusal("a\0b").unwrap();
        assert!(nul.contains("NUL byte"), "{nul}");
    }

    fn wrapper() -> Wrapper<'static> {
        Wrapper {
            agent_env: "E",
            ready_check: "true",
            ready_marker: "M",
            cargo_env: "export CARGO_X=1",
            unstarted: "UNSTARTED",
            read_prompt: "READ_PROMPT;",
            forget_prompt: "FORGET",
            first: "FIRST",
            restart: "RESTART",
        }
    }

    #[test]
    fn the_wrapper_forgets_the_prompt_after_the_ready_marker() {
        let s = wrapper_script(&wrapper());
        let ready = s.find("touch M").unwrap();
        let forget = s.find("until FORGET; do sleep 5; done").unwrap();
        assert!(ready < forget, "{s}");
    }

    #[test]
    fn wrapper_retries_on_a_timer() {
        let s = wrapper_script(&wrapper());
        assert!(s.contains("read -r -t \"$delay\" _"), "{s}");
        assert!(!s.contains("read -r _"), "{s}");
        assert!(s.contains("exited right after starting"), "{s}");
        assert!(s.contains("FIRST"), "{s}");
        assert!(s.contains("RESTART"), "{s}");
        assert!(s.contains("export CARGO_X=1"), "{s}");
    }

    #[test]
    fn the_wrapper_never_sources_the_env_file() {
        let s = wrapper_script(&Wrapper {
            agent_env: "ENV_CMD",
            cargo_env: "",
            ..wrapper()
        });
        assert!(!s.contains("set -a"), "{s}");
        let first = "( eval \"$(ENV_CMD)\"; start_first )";
        assert_eq!(s.matches(first).count(), 2, "{s}");
        let restart = "( eval \"$(ENV_CMD)\"; exec RESTART )";
        assert_eq!(s.matches(restart).count(), 1, "{s}");
        assert!(
            s.contains("start_first() { READ_PROMPT; exec FIRST; }"),
            "{s}"
        );
        assert_eq!(s.matches("FIRST").count(), 1, "{s}");
        assert!(s.contains("if UNSTARTED; then again=first"), "{s}");
    }

    #[test]
    fn agent_env_command_names_the_agent() {
        let bin = sq(&orchestra_bin());
        let mut claude = sess(Backend::Claude, "p");
        claude.model = Some("opus".into());
        assert_eq!(
            agent_env_command(&claude),
            format!("{bin} agent-env claude")
        );
        let mut pi = sess(Backend::Pi, "p");
        let dir = sq(&pi.pi_session_dir().to_string_lossy());
        let base = format!("{bin} agent-env pi {dir}");
        assert_eq!(agent_env_command(&pi), base);
        pi.model = Some("sail/it's".into());
        assert_eq!(agent_env_command(&pi), format!("{base} 'sail/it'\\''s'"));
    }

    #[test]
    fn wrapper_script_is_valid_bash() {
        let s = wrapper_script(&wrapper());
        let path =
            std::env::temp_dir().join(format!("orchestra-wrapper-test-{}.sh", std::process::id()));
        std::fs::write(&path, &s).unwrap();
        let ok = Command::new("bash")
            .arg("-n")
            .arg(&path)
            .status()
            .unwrap()
            .success();
        let _ = std::fs::remove_file(&path);
        assert!(ok, "{s}");
        assert!(s.contains("CLAUDE_CODE_DISABLE_FEEDBACK_SURVEY=1"), "{s}");
    }

    fn ts(d: u32, h: u32, m: u32, sec: u32) -> u64 {
        use chrono::TimeZone;
        chrono::Local
            .with_ymd_and_hms(2026, 12, d, h, m, sec)
            .unwrap()
            .timestamp() as u64
    }

    fn stop(reason: StopReason, idle_minutes: u64) -> Stop {
        Stop {
            at: ts(3, 10, 40, 12),
            reason,
            idle_minutes,
        }
    }

    #[test]
    fn a_session_without_marker_stops_starting_after_the_grace() {
        let now = 10_000;
        assert!(still_starting(Some(now - 5), now), "just created");
        assert!(still_starting(Some(now - START_GRACE_SECS), now));
        assert!(
            !still_starting(Some(now - START_GRACE_SECS - 1), now),
            "idle at its prompt for an hour"
        );
        assert!(still_starting(None, now), "creation time unknown");
    }

    #[test]
    fn session_state_without_stopped_loads() {
        let mut s = sess(Backend::Pi, "p");
        s.stopped = Some(stop(StopReason::Idle, 3));
        let mut v = serde_json::to_value(&s).unwrap();
        assert!(v.as_object_mut().unwrap().remove("stopped").is_some());
        let back: Session = serde_json::from_value(v).unwrap();
        assert_eq!(back.stopped, None);
    }

    #[test]
    fn last_use_is_the_later_of_start_and_attach() {
        assert_eq!(parse_last_use("0 100 \n"), Some(100));
        assert_eq!(parse_last_use("0 100 250\n"), Some(250));
        assert_eq!(parse_last_use("1 100 250\n"), None);
        assert_eq!(parse_last_use(""), None);
    }

    #[test]
    fn stopped_label_idle_today() {
        assert_eq!(
            stopped_label(Some(&stop(StopReason::Idle, 30)), ts(3, 11, 0, 0)),
            "Stopped at 10:40 after 30 idle minutes · reply or Enter restarts it"
        );
    }

    #[test]
    fn stopped_label_suspend_command() {
        let now = ts(3, 11, 0, 0);
        assert_eq!(
            stopped_label(Some(&stop(StopReason::Command, 5)), now),
            "Stopped at 10:40 by /suspend after 5 idle minutes · reply or Enter restarts it"
        );
        assert_eq!(
            stopped_label(Some(&stop(StopReason::Command, 0)), now),
            "Stopped at 10:40 by /suspend · reply or Enter restarts it"
        );
    }

    #[test]
    fn idle_minutes_text_plural() {
        assert_eq!(idle_minutes_text(1), "1 idle minute");
        assert_eq!(idle_minutes_text(2), "2 idle minutes");
    }

    #[test]
    fn stopped_label_finished() {
        let l = stopped_label(Some(&stop(StopReason::Finished, 0)), ts(3, 11, 0, 0));
        assert!(l.contains("work done"), "{l}");
        assert!(!l.contains("idle"), "{l}");
    }

    #[test]
    fn stopped_label_one_minute() {
        assert!(
            stopped_label(Some(&stop(StopReason::Idle, 1)), ts(3, 11, 0, 0))
                .contains("after 1 idle minute ·")
        );
    }

    #[test]
    fn stopped_label_earlier_day() {
        assert!(
            stopped_label(Some(&stop(StopReason::Idle, 30)), ts(4, 9, 0, 0))
                .starts_with("Stopped Dec 3 at 10:40 after")
        );
    }

    #[test]
    fn stopped_label_without_record() {
        assert_eq!(
            stopped_label(None, ts(3, 11, 0, 0)),
            "Stopped · reply or Enter restarts it with its conversation"
        );
    }

    #[test]
    fn stop_log_line_fields() {
        assert_eq!(
            stop_log_line("s1", &stop(StopReason::Idle, 30)),
            "2026-12-03 10:40:12  session=s1  reason=idle  idle_minutes=30"
        );
    }

    #[test]
    fn append_stop_log_appends() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("logs");
        append_stop_log(&logs, "a", &stop(StopReason::Idle, 30));
        append_stop_log(&logs, "b", &stop(StopReason::Command, 0));
        let text = std::fs::read_to_string(logs.join("suspend.log")).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("session=a  reason=idle"));
        assert!(lines[1].contains("session=b  reason=/suspend"));
    }

    #[test]
    fn append_resume_log_keeps_the_end_of_the_screen() {
        let dir = tempfile::tempdir().unwrap();
        let screen: String = (1..=50).map(|i| format!("line {i}\n\n")).collect();
        append_resume_log(dir.path(), "a", "1/3", Some(&screen));
        append_resume_log(dir.path(), "b", "2/3", None);
        let text = std::fs::read_to_string(dir.path().join("resume.log")).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 1 + 40 + 2);
        assert!(lines[0].ends_with("session=a  try=1/3  agent exited"));
        assert_eq!(lines[1], "    line 11");
        assert_eq!(lines[40], "    line 50");
        assert!(lines[41].ends_with("session=b  try=2/3  agent exited"));
        assert!(lines[42].contains("no screen"));
    }

    #[test]
    fn trim_log_keeps_whole_lines_of_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.log");
        std::fs::write(&path, "aaaa\nbbbb\ncccc\ndddd\n").unwrap();
        trim_log(&path, 20);
        assert_eq!(std::fs::read_to_string(&path).unwrap().len(), 20);
        trim_log(&path, 19);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "dddd\n");
    }

    #[test]
    fn skill_entry_names_file_and_purpose() {
        let t =
            "# Linear\n\n## What it does\n\nList issues\nby project.\n\n## Steps\n\nsecret step\n";
        assert_eq!(
            skill_entry(Path::new("/s/linear.md"), t),
            "- **Linear** (`/s/linear.md`): List issues by project."
        );
    }

    #[test]
    fn skill_entry_keeps_the_rules() {
        let t = "# Prod\n\n## What it does\n\nRead logs.\n\n## Rules\n\n\
                 1. Never print a secret.\n2. Report a 403.\n\n## Notes\n\nmore\n";
        let e = skill_entry(Path::new("/s/prod.md"), t);
        assert!(e.contains("Read logs."), "{e}");
        assert!(
            e.contains("1. Never print a secret.\n2. Report a 403."),
            "{e}"
        );
        assert!(!e.contains("more"), "{e}");
    }

    #[test]
    fn system_prompt_role_notes() {
        let seed = crate::phases::Phases::seed();
        let with = system_prompt_text(PromptRole::TaskOrchestrator, &["S".into()], &seed, false);
        let note = with
            .find("# You are the orchestrator of this Kanban task")
            .unwrap();
        assert!(note < with.rfind('S').unwrap());
        assert!(with.starts_with("# Orchestra Session"));
        assert!(with.contains(
            "| implementation | Implementation | approval (a) plan | implementer | impl-plan |"
        ));
        assert!(!with.contains("{{PHASES}}"));
        assert!(with.contains("orchestra project notify"));
        assert!(with.contains("orchestra task merge <pr> --head"));
        let plain = system_prompt_text(PromptRole::Plain, &[], &seed, false);
        assert!(!plain.contains("You are the orchestrator"));
        assert!(!plain.contains("project orchestrator of"));
        let lead = system_prompt_text(PromptRole::Lead("orchestra".into()), &[], &seed, false);
        assert!(lead.contains("# You are the project orchestrator of orchestra"));
        assert!(lead.contains("any task of any project"));
        assert!(!lead.contains("never spawn tasks in another project"));
        assert!(!lead.contains("{{project}}"));
        assert!(!lead.contains("# You are the orchestrator of this Kanban task"));
    }

    fn sess(backend: Backend, prompt: &str) -> Session {
        let mut s = Session::new("n".into(), prompt.into(), "/w".into(), backend);
        s.id = "ID".into();
        s
    }

    #[test]
    fn legacy_state_json_still_loads() {
        let old = r#"{"name":"a","prompt":"p","worktree_path":"/home/sky/orchestra/worktrees/a",
            "created_at":1,"last_activity":1,"state":"Working"}"#;
        let s: Session = serde_json::from_str(old).unwrap();
        assert_eq!(s.backend, Backend::Pi);
        assert_eq!(s.origin, Origin::New);
        assert!(s.branch.is_none());
    }

    #[test]
    fn state_json_with_remote_still_loads() {
        // Sessions saved before /teleport was removed may carry "remote".
        let old = r#"{"name":"a","prompt":"p","worktree_path":"/tmp","created_at":1,"last_activity":1,
            "state":"Working","remote":{"cluster":"orch-a","infra":"k8s","endpoint":null}}"#;
        let s: Session = serde_json::from_str(old).unwrap();
        assert_eq!(s.name, "a");
        assert!(!s.remote);
    }

    #[test]
    fn remote_is_saved_only_when_set() {
        let mut s = sess(Backend::Claude, "p");
        assert!(!serde_json::to_string(&s).unwrap().contains("remote"));
        s.remote = true;
        assert!(s.clone_for_read().remote);
    }

    #[test]
    fn pi_uses_session_dir_not_name() {
        let l = launch_commands(
            &sess(Backend::Pi, "fix it's bug"),
            Some(Path::new("/sp.md")),
            None,
        );
        assert!(l.first.starts_with("pi --session-dir '"), "{}", l.first);
        assert!(l.first.contains("/pi-sessions/ID'"));
        assert!(
            l.first.ends_with(" -- \"$orchestra_prompt\""),
            "{}",
            l.first
        );
        assert!(!l.first.contains("fix it"), "{}", l.first);
        assert!(l.first.contains("--append-system-prompt '/sp.md'"));
        assert!(l.first.contains("ORCHESTRA_MODEL"));
        assert!(!l.first.contains("--continue"));
        assert!(l.restart.contains(" pi-open '"), "{}", l.restart);
        assert!(
            l.restart.contains("/pi-sessions/ID' --continue"),
            "{}",
            l.restart
        );
        assert!(!l.restart.contains("fix"));
        assert!(!l.first.contains("--name"));
    }

    #[test]
    fn pi_explicit_model_and_fork() {
        let mut s = sess(Backend::Pi, "hello");
        s.model = Some("openrouter/qwen/qwen3".into());
        s.origin = Origin::Forked {
            from: "claude:abc".into(),
        };
        let l = launch_commands(&s, None, None);
        assert!(l.first.contains(" pi-open '"), "{}", l.first);
        assert!(
            l.first
                .contains("--continue --model 'openrouter/qwen/qwen3'"),
            "{}",
            l.first
        );
        assert!(
            !l.first.contains("hello"),
            "forked sessions don't re-send the prompt"
        );
        assert!(!l.restart.contains("--model"));
    }

    #[test]
    fn claude_new_and_resumed() {
        let l = launch_commands(
            &sess(Backend::Claude, "do x"),
            Some(Path::new("/sp.md")),
            None,
        );
        assert_eq!(
            l.first,
            format!(
                "{} claude-new --session-id 'ID' --append-system-prompt \"$(cat '/sp.md')\" -- \"$orchestra_prompt\"",
                sq(&orchestra_bin())
            )
        );
        assert!(
            l.restart
                .ends_with(" claude-open 'ID' --append-system-prompt \"$(cat '/sp.md')\""),
            "{}",
            l.restart
        );

        let mut r = sess(Backend::Claude, "");
        r.origin = Origin::Resumed;
        r.external_id = Some("abc".into());
        r.model = Some("opus".into());
        let l = launch_commands(&r, None, None);
        assert!(
            l.first.ends_with(" claude-open 'abc' --model 'opus'"),
            "{}",
            l.first
        );
        assert_eq!(l.first, l.restart);
        let l = launch_commands(&r, Some(Path::new("/sp.md")), None);
        for cmd in [&l.first, &l.restart] {
            assert!(
                cmd.ends_with(
                    " claude-open 'abc' --model 'opus' --append-system-prompt \"$(cat '/sp.md')\""
                ),
                "{cmd}"
            );
        }
    }

    #[test]
    fn a_new_claude_starts_through_claude_new() {
        let l = launch_commands(&sess(Backend::Claude, "do x"), None, None);
        assert!(l.first.contains(" claude-new --session-id "), "{}", l.first);
        assert!(l.restart.contains(" claude-open "), "{}", l.restart);
        for cmd in [&l.first, &l.restart] {
            assert!(!cmd.contains("--managed-settings"), "{cmd}");
        }
        for backend in [Backend::Pi, Backend::Codex] {
            let l = launch_commands(&sess(backend, "do x"), None, None);
            for cmd in [&l.first, &l.restart] {
                assert!(!cmd.contains("claude-new"), "{cmd}");
            }
        }
    }

    #[test]
    fn every_claude_session_records_what_it_asks() {
        let read = |role: PromptRole| -> serde_json::Value {
            serde_json::from_str(&claude_settings("abc", &role)).unwrap()
        };
        let own = read(PromptRole::TaskOrchestrator);
        let rule: serde_json::Value = serde_json::from_str(crate::merge::CLAUDE_SETTINGS).unwrap();
        assert_eq!(own["permissions"], rule["permissions"]);
        let plain = read(PromptRole::Plain);
        let keys: Vec<&String> = plain.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["hooks"]);
        for settings in [own, plain] {
            let hook = &settings["hooks"]["PermissionRequest"][0]["hooks"][0];
            let command = hook["command"].as_str().unwrap();
            assert!(command.ends_with(" ask-hook 'abc'"), "{command}");
            assert_eq!(hook["type"], "command");
        }
    }

    #[test]
    fn claude_orchestrator_gets_the_merge_rule() {
        let settings = crate::merge::CLAUDE_SETTINGS;
        let want = format!(" --settings '{settings}'");
        let sp = Some(Path::new("/sp.md"));
        let new = sess(Backend::Claude, "do x");
        let mut resumed = sess(Backend::Claude, "");
        resumed.origin = Origin::Resumed;
        resumed.external_id = Some("abc".into());
        for s in [&new, &resumed] {
            let l = launch_commands(s, sp, Some(settings));
            for cmd in [&l.first, &l.restart] {
                assert!(cmd.contains(&want), "{cmd}");
            }
        }
        let first = launch_commands(&new, sp, Some(settings)).first;
        assert!(
            first.find(&want).unwrap() < first.find(" -- ").unwrap(),
            "{first}"
        );
        for backend in [Backend::Pi, Backend::Codex] {
            let l = launch_commands(&sess(backend, "do x"), sp, Some(settings));
            for cmd in [&l.first, &l.restart] {
                assert!(!cmd.contains("--settings"), "{cmd}");
            }
        }
    }

    #[test]
    fn prompt_role_by_membership() {
        let mut db = crate::db::Db::open_in_memory().unwrap();
        let task = db
            .create_task(
                "o1",
                "default",
                crate::classify::IngestKind::Feature,
                "plan",
                None,
            )
            .unwrap();
        db.add_member(&task.id, "i1", crate::task::Role::Implementer)
            .unwrap();
        assert_eq!(prompt_role(&db, "o1"), PromptRole::TaskOrchestrator);
        assert_eq!(prompt_role(&db, "i1"), PromptRole::Plain);
        assert_eq!(prompt_role(&db, "unknown"), PromptRole::Plain);
    }

    #[test]
    fn a_held_notice_keeps_only_a_session_with_an_agent() {
        use crate::outbox::{HELD, NOTICE, SENDING};
        // (remote, state of the message, filled when it has a box, kept)
        let cases = [
            (false, Some(HELD), None, true),
            (true, Some(HELD), None, false),
            (true, Some(HELD), Some(false), false),
            (true, Some(HELD), Some(true), true),
            (true, Some(SENDING), Some(false), true),
            (true, None, Some(true), false),
        ];
        for case in cases {
            let (remote, message, filled, kept) = case;
            let db = crate::db::Db::open_in_memory().unwrap();
            let mut s = sess(Backend::Claude, "do x");
            s.remote = remote;
            if let Some(state) = message {
                let row = crate::outbox::OutRow::new("m1".into(), &s.id, NOTICE, "moved", state);
                assert!(db.outbox_add(&row).unwrap());
            }
            if let Some(filled) = filled {
                db.remote_add(&crate::remote::RemoteBox {
                    external_id: "x:ID:1".into(),
                    session_id: s.id.clone(),
                    box_id: "sb_1".into(),
                    state: crate::remote::SLEEPING.into(),
                    ..Default::default()
                })
                .unwrap();
                if filled {
                    db.remote_set_ready("x:ID:1", 5).unwrap();
                }
            }
            assert_eq!(message_keeps(&db, &s), kept, "{case:?}");
        }
    }

    #[test]
    fn left_detaches_only_at_input_start() {
        // pi: input at column 0.
        assert!(at_input_start("hello", 0));
        // Claude Code empty prompt: cursor after "❯\u{a0}", placeholder after it.
        assert!(at_input_start("❯\u{a0}Try \"fix typecheck errors\"", 2));
        assert!(at_input_start("› ", 2));
        // Text before the cursor: Left moves the cursor instead.
        assert!(!at_input_start("❯ abc", 5));
        assert!(!at_input_start("❯ abc", 3));
        assert!(!at_input_start("hello", 2));
    }

    #[test]
    fn software_cursor_detection_for_pi() {
        // pi 1.x empty prompt under top border.
        let empty =
            "\x1b[38;2;0;102;102m━━ ⠏ Working ━━━━━━━━\n\x1b[7m\x1b[39m \x1b[0m\n━━━━━━━━━━━━";
        assert_eq!(software_cursor_at_start(empty), Some(true));

        // pi 1.x mid-sentence: text before reverse-video cursor.
        let mid = "━━━━━━━━━━━━\nhello \x1b[7mw\x1b[0morld\n━━━━━━━━━━━━";
        assert_eq!(software_cursor_at_start(mid), Some(false));

        // pi 1.x cursor at column 0 of a single-line prompt with text after it.
        let start_of_line = "━━━━━━━━━━━━\n\x1b[7mh\x1b[0mello\n━━━━━━━━━━━━";
        assert_eq!(software_cursor_at_start(start_of_line), Some(true));

        // pi 1.x cursor at column 0 of line 2 of a multi-line prompt.
        let multiline = "━━━━━━━━━━━━\nfirst line\n\x1b[7ms\x1b[0mecond line\n━━━━━━━━━━━━";
        assert_eq!(software_cursor_at_start(multiline), Some(false));

        // No software cursor at all (e.g., hardware cursor app).
        assert_eq!(software_cursor_at_start("❯ hello\n"), None);
    }

    #[test]
    fn typing_keys_cover_printables_in_both_tables() {
        let a = typing_bind_args("1");
        let binds = a.iter().filter(|x| *x == "bind-key").count();
        assert_eq!(binds, 2 * (94 + 3));
        assert!(a
            .windows(4)
            .any(|w| w == ["-T", "copy-mode", "f", "send-keys"]));
        assert!(a
            .windows(4)
            .any(|w| w == ["-T", "copy-mode-vi", "\\;", "send-keys"]));
        assert_eq!(a.last().map(String::as_str), Some("1"));
    }

    #[test]
    fn tmux_versions() {
        assert_eq!(parse_tmux_version("3.7c"), Some((3, 7)));
        assert_eq!(parse_tmux_version("tmux 3.4"), Some((3, 4)));
        assert_eq!(parse_tmux_version("next-3.8"), Some((3, 8)));
        assert!(parse_tmux_version("3.5a").is_some_and(|v| v < (3, 6)));
        assert_eq!(parse_tmux_version("garbage"), None);
    }

    #[test]
    fn finds_running_claude_session() {
        let json = r#"[
            {"id":"a4a20d11","sessionId":"a4a20d11-e247","kind":"background","state":"done"},
            {"pid":"859259","sessionId":"77aa0000-1111","kind":"interactive","status":"busy"}
        ]"#;
        assert_eq!(
            find_running(json, "a4a20d11-e247"),
            Some(RunningClaude::Background {
                short_id: "a4a20d11".into()
            })
        );
        assert_eq!(
            find_running(json, "77aa0000-1111"),
            Some(RunningClaude::Interactive {
                pid: "859259".into()
            })
        );
        assert_eq!(find_running(json, "nope"), None);
        assert_eq!(find_running("not json", "x"), None);
    }

    #[test]
    fn codex_new_and_resumed() {
        let mut s = sess(Backend::Codex, "do y");
        s.model = Some("gpt-6".into());
        let l = launch_commands(&s, None, None);
        assert_eq!(l.first, "codex -m 'gpt-6' -- \"$orchestra_prompt\"");
        assert!(
            l.restart.ends_with(" codex-open 'ID' -m 'gpt-6'"),
            "{}",
            l.restart
        );

        let mut r = sess(Backend::Codex, "");
        r.origin = Origin::Resumed;
        r.external_id = Some("019a".into());
        let l = launch_commands(&r, None, None);
        assert_eq!(l.first, "codex resume '019a' -C \"$(env pwd -P)\"");
        assert_eq!(l.restart, l.first);

        // Its thread is unclear.
        let mut u = sess(Backend::Codex, "do y");
        u.origin = Origin::Resumed;
        let l = launch_commands(&u, None, None);
        assert!(l.first.ends_with(" codex-open 'ID'"), "{}", l.first);
        assert_eq!(l.restart, l.first);
    }

    #[test]
    fn dash_leading_prompt_follows_end_of_options() {
        // A checklist pasted from Notion starts with "-"; without `--` the
        // agent's CLI reads it as an unknown option and exits.
        let p = "- [ ] Open the repo";
        let pi = launch_commands(&sess(Backend::Pi, p), None, None).first;
        assert!(pi.ends_with(" -- \"$orchestra_prompt\""), "{pi}");
        let claude = launch_commands(&sess(Backend::Claude, p), None, None).first;
        assert!(
            claude.ends_with(" claude-new --session-id 'ID' -- \"$orchestra_prompt\""),
            "{claude}"
        );
        let codex = launch_commands(&sess(Backend::Codex, p), None, None).first;
        assert_eq!(codex, "codex -- \"$orchestra_prompt\"");
    }

    #[test]
    fn empty_prompt_adds_no_end_of_options() {
        for b in [Backend::Pi, Backend::Claude, Backend::Codex] {
            let l = launch_commands(&sess(b, "  "), None, None);
            assert!(!l.first.split(' ').any(|w| w == "--"), "{}", l.first);
        }
    }

    #[test]
    fn owned_worktree_rules() {
        let mut s = sess(Backend::Pi, "p");
        assert!(s.owned_worktree().is_none(), "no repo, no branch");
        s.repo_root = Some("/r".into());
        s.branch = Some("worktree-n".into());
        assert_eq!(s.owned_worktree().unwrap().2, "worktree-n");

        let mut legacy = sess(Backend::Pi, "p");
        legacy.worktree_path = paths::legacy_worktrees_dir()
            .join("n")
            .to_string_lossy()
            .into();
        assert!(legacy.owned_worktree().is_some());
        legacy.origin = Origin::Resumed;
        assert!(legacy.owned_worktree().is_none());
    }

    #[test]
    fn a_failed_start_removes_the_prompt_file_of_a_new_worktree_only() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = sess(Backend::Pi, "p");
        s.id = uuid::Uuid::new_v4().to_string();
        s.worktree_path = tmp.path().join("gone").to_string_lossy().into();
        let file = paths::prompts_dir().join(format!("{}.md", s.id));
        std::fs::create_dir_all(paths::prompts_dir()).unwrap();
        std::fs::write(&file, "x").unwrap();
        s.discard_new_worktree("boom".into());
        assert!(file.exists(), "a session in an existing folder keeps it");
        s.repo_root = Some(tmp.path().to_string_lossy().into());
        s.branch = Some("worktree-n".into());
        s.discard_new_worktree("boom".into());
        assert!(!file.exists());
    }

    #[test]
    fn a_worktree_that_cannot_be_removed_is_named() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = sess(Backend::Pi, "p");
        s.worktree_path = tmp.path().join("gone").to_string_lossy().into();
        s.repo_root = Some(tmp.path().to_string_lossy().into());
        s.branch = Some("worktree-n".into());
        let msg = s.discard_new_worktree("boom".into());
        assert!(
            msg.starts_with("boom (its new worktree was not removed: "),
            "{msg}"
        );
        s.branch = None;
        assert_eq!(s.discard_new_worktree("boom".into()), "boom");
    }

    #[test]
    fn cargo_env_line_for_sessions_in_worktrees() {
        let mut s = sess(Backend::Pi, "p");
        assert_eq!(cargo_env_line(&s), "");
        s.repo_root = Some("/r".into());
        s.branch = Some("b".into());
        assert_eq!(cargo_env_line(&s), "");

        let mut worker = sess(Backend::Pi, "p");
        worker.worktree_path = "/r/.orchestra/worktrees/n".into();
        let line = cargo_env_line(&worker);
        assert!(line.contains("PATH='/r/.orchestra/bin':"), "{line}");
        assert!(worker.owned_worktree().is_none());
    }

    #[test]
    fn display_titles() {
        let mut s = sess(Backend::Pi, "fix the add function in calc.py.\nmore detail");
        assert_eq!(s.display_title(), "Fix the add function in calc.py");
        s.title = Some("Calc fix".into());
        assert_eq!(s.display_title(), "Calc fix");
        s.title = Some("  ".into());
        assert_eq!(s.display_title(), "Fix the add function in calc.py");
        let long = humanize(&"word ".repeat(30));
        assert!(long.ends_with('…') && long.chars().count() <= 61);
        let empty = sess(Backend::Pi, "");
        assert_eq!(empty.display_title(), "n");
    }

    #[test]
    fn tag_shows_backend_and_model() {
        let mut s = sess(Backend::Claude, "p");
        assert_eq!(s.tag(), "cc");
        s.model = Some("anthropic/claude-opus-5-5".into());
        assert_eq!(s.tag(), "cc:claude-opus-5-5");
    }

    #[test]
    fn former_ids_default_and_skipped() {
        let s = Session::new("n".into(), "p".into(), "/tmp".into(), Backend::Claude);
        let json = serde_json::to_string(&s).unwrap();
        assert!(!json.contains("former_ids"), "{json}");
        let back: Session = serde_json::from_str(&json).unwrap();
        assert!(back.former_ids.is_empty());
        let mut s = back;
        s.former_ids = vec!["a".into()];
        let json = serde_json::to_string(&s).unwrap();
        let back: Session = serde_json::from_str(&json).unwrap();
        assert_eq!(back.former_ids, vec!["a".to_string()]);
    }

    fn rot_dir(test: &str, records: &[(&str, &str)]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("orchestra-rot-{}-{test}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (file, body) in records {
            std::fs::write(dir.join(file), body).unwrap();
        }
        dir
    }

    const LIVE_NEW: (&str, &str) = (
        "1.json",
        r#"{"pid":1,"procStart":"10","sessionId":"NEW","tmux":"s1:@1.%1"}"#,
    );

    #[test]
    fn rotation_live_pane_wins() {
        let dir = rot_dir("live", &[LIVE_NEW]);
        let got = rotated_claude_id_in(&dir, "s1", "OLD", |_, _| true);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(got.as_deref(), Some("NEW"));
    }

    #[test]
    fn rotation_live_pane_same_id() {
        let dir = rot_dir(
            "same",
            &[
                (
                    "1.json",
                    r#"{"pid":1,"procStart":"10","sessionId":"OLD","tmux":"s1:@1.%1"}"#,
                ),
                (
                    "2.json",
                    r#"{"pid":2,"procStart":"20","sessionId":"X","formerNames":[{"sessionId":"OLD"}]}"#,
                ),
            ],
        );
        let got = rotated_claude_id_in(&dir, "s1", "OLD", |pid, _| pid == 1);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(got, None);
    }

    #[test]
    fn rotation_dead_pid_ignored() {
        let dir = rot_dir("dead", &[LIVE_NEW]);
        let got = rotated_claude_id_in(&dir, "s1", "OLD", |_, _| false);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(got, None);
    }

    #[test]
    fn rotation_other_tmux_ignored() {
        let dir = rot_dir(
            "other",
            &[(
                "1.json",
                r#"{"pid":1,"procStart":"10","sessionId":"NEW","tmux":"s10:@1.%1"}"#,
            )],
        );
        let got = rotated_claude_id_in(&dir, "s1", "OLD", |_, _| true);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(got, None);
    }

    #[test]
    fn rotation_follows_former_chain() {
        let dir = rot_dir(
            "chain",
            &[
                (
                    "2.json",
                    r#"{"pid":2,"sessionId":"B","tmux":"s1:@1.%1","formerNames":[{"sessionId":"A"}]}"#,
                ),
                (
                    "3.json",
                    r#"{"pid":3,"sessionId":"C","tmux":"s1:@1.%1","formerNames":[{"sessionId":"B"}]}"#,
                ),
            ],
        );
        let got = rotated_claude_id_in(&dir, "s1", "A", |_, _| false);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(got.as_deref(), Some("C"));
    }

    #[test]
    fn rotation_two_live_records_keep_current() {
        let dir = rot_dir(
            "two-keep",
            &[
                (
                    "1.json",
                    r#"{"pid":1,"procStart":"10","sessionId":"A","tmux":"s1:@1.%1","updatedAt":1}"#,
                ),
                (
                    "2.json",
                    r#"{"pid":2,"procStart":"20","sessionId":"B","tmux":"s1:@2.%2","updatedAt":9}"#,
                ),
            ],
        );
        let got = rotated_claude_id_in(&dir, "s1", "A", |_, _| true);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(got, None);
    }

    #[test]
    fn rotation_two_live_records_follow_linked() {
        let dir = rot_dir(
            "two-follow",
            &[
                (
                    "2.json",
                    r#"{"pid":2,"procStart":"20","sessionId":"B","tmux":"s1:@1.%1","updatedAt":1,"formerNames":[{"sessionId":"A"}]}"#,
                ),
                (
                    "3.json",
                    r#"{"pid":3,"procStart":"30","sessionId":"C","tmux":"s1:@2.%2","updatedAt":9}"#,
                ),
            ],
        );
        let got = rotated_claude_id_in(&dir, "s1", "A", |_, _| true);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(got.as_deref(), Some("B"));
    }

    #[test]
    fn rotation_chain_ignores_other_tmux() {
        let dir = rot_dir(
            "chain-other",
            &[(
                "2.json",
                r#"{"pid":2,"sessionId":"B","tmux":"other:@1.%1","formerNames":[{"sessionId":"A"}]}"#,
            )],
        );
        let got = rotated_claude_id_in(&dir, "s1", "A", |_, _| false);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(got, None);
    }

    #[test]
    fn claude_transcript_exists_false_without_file() {
        let wt = std::env::temp_dir().join(format!("orchestra-cte-{}", std::process::id()));
        std::fs::create_dir_all(&wt).unwrap();
        let s = Session::new(
            "n".into(),
            "p".into(),
            wt.to_string_lossy().into_owned(),
            Backend::Claude,
        );
        let id = uuid::Uuid::new_v4().to_string();
        let got = claude_transcript_exists(&s, &id);
        std::fs::remove_dir_all(&wt).unwrap();
        assert!(!got);
        assert_eq!(s.external_id, None);
    }

    #[test]
    fn rotation_skips_bad_files() {
        let dir = rot_dir(
            "bad",
            &[
                ("bad.json", "not json"),
                ("4.json", r#"{"pid":4,"procStart":"10","tmux":"s1:@1.%1"}"#),
                LIVE_NEW,
            ],
        );
        let got = rotated_claude_id_in(&dir, "s1", "OLD", |_, _| true);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(got.as_deref(), Some("NEW"));
    }

    #[test]
    fn adopt_claude_id_records_old() {
        let mut s = Session::new("n".into(), "p".into(), "/tmp".into(), Backend::Claude);
        s.id = "I".into();
        adopt_claude_id(&mut s, "N");
        assert_eq!(s.external_id.as_deref(), Some("N"));
        assert_eq!(s.former_ids, vec!["I"]);
        adopt_claude_id(&mut s, "M");
        assert_eq!(s.former_ids, vec!["I", "N"]);
        adopt_claude_id(&mut s, "I");
        assert_eq!(s.external_id.as_deref(), Some("I"));
        assert_eq!(s.former_ids, vec!["N", "M"]);
    }

    #[test]
    fn kill_tmux_spares_longer_names() {
        if crate::tmux::cmd(["-V"]).output().is_err() {
            return;
        }
        let long = "kill-test-gpu-manager";
        let new = ["new-session", "-d", "-s", long, "sleep", "60"];
        assert!(crate::tmux::cmd(new).status().unwrap().success());
        let show = ["display-message", "-p", "#{socket_path}"];
        let socket = crate::tmux::cmd(show).output().unwrap().stdout;
        assert!(!kill_tmux("kill-test-gpu"));
        assert!(tmux_alive(long));
        assert!(crate::commands::capture("kill-test-gpu").is_none());
        assert!(crate::commands::interrupt("kill-test-gpu").is_err());
        assert!(crate::commands::interrupt(long).is_ok());
        assert!(kill_tmux(long));
        assert!(!tmux_alive(long));
        // tmux leaves the private server's socket file behind.
        let _ = std::fs::remove_file(String::from_utf8_lossy(&socket).trim());
    }

    #[test]
    fn plain_text() {
        assert_eq!(plain_output("\u{1b}[31mred\u{1b}[0m\n"), "red");
        assert_eq!(plain_output("10%\r20%\r100%"), "100%");
        assert_eq!(plain_output("a\r\nb"), "a\nb");
        assert_eq!(plain_output("\n \n  a\n\nb \n\n"), "  a\n\nb");
    }

    #[test]
    fn pid_start_of_self() {
        assert!(pid_start(std::process::id()).is_some());
        assert!(pid_start(u32::MAX).is_none());
    }

    #[test]
    fn a_zombie_is_not_running() {
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let start = pid_start(child.id()).unwrap();
        child.kill().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while pid_alive(child.id(), &start) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!pid_alive(child.id(), &start), "not waited for yet");
        child.wait().unwrap();
    }

    #[test]
    fn claimant_matches_former_ids() {
        let new = |id: &str, backend| {
            let mut s = Session::new(id.into(), "p".into(), "/tmp".into(), backend);
            s.id = id.into();
            s
        };
        let mut b = new("b", Backend::Claude);
        b.external_id = Some("b2".into());
        let mut c = new("c", Backend::Claude);
        c.former_ids = vec!["c0".into()];
        let mut all = vec![new("a", Backend::Claude), b, c, new("x", Backend::Codex)];
        let who = |all: &mut Vec<Session>, id: &str| claimant(all, id).map(|s| s.id.clone());
        assert_eq!(who(&mut all, "b2").as_deref(), Some("b"));
        assert_eq!(who(&mut all, "c0").as_deref(), Some("c"));
        assert_eq!(who(&mut all, "a").as_deref(), Some("a"));
        assert_eq!(who(&mut all, "x"), None);
        assert_eq!(who(&mut all, "zz"), None);
    }
}
