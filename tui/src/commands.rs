// commands.rs — Session commands that work the same on every agent
// (Claude Code, Codex, pi): prompts to send into a session, side
// questions that leave its conversation untouched, recurring prompts, and
// the GitHub issue draft for /issue.

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU8, Ordering};

use crate::history;
use crate::paths;
use crate::session::{sq, Backend, Session};
use crate::switch;

pub const CODE_REVIEW: &str = "\
Review the changes in this worktree for real bugs. Find the diff under review: \
`git diff @{upstream}...HEAD` (or the branch's merge base with the default \
branch), plus `git diff HEAD` for uncommitted work. {TARGET}\
Read every hunk and the surrounding code as needed, and look for correctness \
problems: wrong or inverted conditions, off-by-one errors, missing error \
handling, removed checks, broken callers of changed functions, races. Prefer \
real failure modes over style; every finding needs a concrete scenario in \
which the code misbehaves. Do not edit any files. Finish with at most 15 \
findings, one line each: file:line — the problem — the scenario.";

pub const SIMPLIFY: &str = "\
Review the code you changed in this worktree (`git diff` against the base \
branch, plus uncommitted work) for reuse, simplification and efficiency: \
duplicated logic that existing helpers already cover, needless abstraction \
or indirection, dead code, wasted work in loops. Apply the cleanups that \
clearly improve the code without changing behavior, run the relevant tests, \
and list what you changed.";

pub const AUTOFIX_PR: &str = "\
Check the pull request for this branch{TARGET} with `gh pr view` and `gh pr \
checks`. For every failing check, read its log and fix the cause; for every \
unresolved review comment, address it or explain why not. Run the relevant \
tests locally, commit the fixes as new commits, push, and summarize what \
you fixed and what still needs a human.";

/// Asked of the origin conversation when /spawn or /subtask starts a task
/// from it, so the new agent does not start cold.
pub fn spawn_context_question(task: &str) -> String {
    format!(
        "A new task is being started from this conversation: \"{task}\". \
         Write the context that task needs from this conversation: relevant findings, \
         decisions, file paths and constraints, in at most 200 words. Do not restate \
         the task. Reply with the context only."
    )
}

pub const RECAP_QUESTION: &str = "\
In one line of at most 25 words, recap this session: what has been done, \
its current state, and the next step. Reply with the line only.";

/// Text to type into a session for a command. Claude Code has its own
/// /simplify and /code-review, so those are passed through natively.
pub fn session_prompt(backend: Backend, command: &str, args: &str) -> String {
    let target = |s: &str| {
        if s.trim().is_empty() {
            String::new()
        } else {
            format!(" ({})", s.trim())
        }
    };
    match (backend, command) {
        (Backend::Claude, "simplify") => format!("/simplify {args}").trim_end().to_string(),
        (_, "simplify") => format!(
            "{SIMPLIFY}{}",
            if args.trim().is_empty() {
                String::new()
            } else {
                format!(" Focus: {}", args.trim())
            }
        ),
        (_, "autofix-pr") => AUTOFIX_PR.replace("{TARGET}", &target(args)),
        _ => args.to_string(),
    }
}

pub fn review_prompt(target: &str) -> String {
    let t = if target.trim().is_empty() {
        String::new()
    } else {
        format!(
            "If \"{}\" names a PR, branch or path, review that instead. ",
            target.trim()
        )
    };
    CODE_REVIEW.replace("{TARGET}", &t)
}

/// One send at a time, so two quick replies to a session can't interleave
/// or land in the same input box.
static SEND_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn capture(name: &str) -> Option<String> {
    let out = Command::new("tmux")
        .args(["capture-pane", "-p", "-t", name])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).to_string())
}

fn capture_e(name: &str) -> Option<String> {
    let out = Command::new("tmux")
        .args(["capture-pane", "-p", "-e", "-t", name])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).to_string())
}

/// Wait until a session that is still starting can take input: its ready
/// marker exists, then its screen stops changing (Claude Code resuming a
/// long transcript keeps redrawing for a few seconds). Returns at once for
/// a session that was already running.
pub fn wait_until_ready(name: &str) {
    let marker = paths::sessions_dir().join(format!("{name}.ready"));
    if marker.exists() {
        return;
    }
    // No marker on a tmux session older than a minute: not one orchestra is
    // starting (an outside session, or one whose marker was removed).
    let created = crate::session::tmux_session_created(name);
    if created.is_some() && !crate::session::still_starting(created, crate::session::unix_now()) {
        return;
    }
    let pause = std::time::Duration::from_millis(500);
    for _ in 0..60 {
        if marker.exists() {
            break;
        }
        std::thread::sleep(pause);
    }
    let mut last = capture(name);
    for _ in 0..30 {
        std::thread::sleep(pause);
        let now = capture(name);
        if now.is_some() && now == last {
            return;
        }
        last = now;
    }
}

/// Resume `sess` if its tmux session is gone and wait until its agent can
/// take input. Errors when the agent could not start or exited right away
/// (its tmux session is then killed, so the next try resumes it afresh).
pub fn resume_ready(sess: &mut Session) -> Result<(), String> {
    if agent_alive(&sess.name) {
        return Ok(());
    }
    let started = std::time::Instant::now();
    if let Err(e) = crate::session::resume(sess) {
        return Err(format!("could not resume {}: {e}", sess.name));
    }
    // An agent that exits within 5 s leaves the wrapper's "Press Enter"
    // prompt; typing there would restart it and drop the text.
    wait_until_ready(&sess.name);
    std::thread::sleep(std::time::Duration::from_secs(6).saturating_sub(started.elapsed()));
    let mut screen = capture(&sess.name);
    if screen.is_none() {
        std::thread::sleep(std::time::Duration::from_secs(1));
        screen = capture(&sess.name);
    }
    let exited = screen.is_some_and(|t| t.contains("exited right after starting"));
    if exited || !crate::session::tmux_alive(&sess.name) {
        // Stopped again, so the next try resumes it afresh.
        let _ = Command::new("tmux")
            .args(["kill-session", "-t", &sess.name])
            .status();
        return Err(format!("resume failed: agent exited ({})", sess.name));
    }
    Ok(())
}

/// The text of the agent's input box, when the screen has one: the lines
/// between the last two horizontal rules. Claude Code draws its box between
/// two rules; pi's top rule may carry a label, e.g. `── ⠏ Working ───`.
fn input_box(screen: &str) -> Option<String> {
    let lines: Vec<&str> = screen.lines().collect();
    let is_rule = |l: &str| {
        let t = l.trim();
        t.chars().count() >= 20 && t.starts_with("──") && t.ends_with('─')
    };
    let rules: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| is_rule(l))
        .map(|(i, _)| i)
        .collect();
    let (&a, &b) = (rules.get(rules.len().checked_sub(2)?)?, rules.last()?);
    Some(lines[a + 1..b].join("\n"))
}

/// Whether `text` is still sitting unsent in the input box on `screen`.
/// Screens without a recognisable box count as sent.
fn still_in_box(screen: &str, text: &str) -> bool {
    let Some(input) = input_box(screen) else {
        return false;
    };
    if input.contains("[Pasted text") {
        return true;
    }
    let squash = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
    let want = squash(text);
    let tail: String = want
        .chars()
        .rev()
        .take(20)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    !tail.is_empty() && squash(&input).contains(&tail)
}

/// A screen captured with escape codes (`-e`), without dim text and
/// without escape codes; newlines are kept. Colour codes (`38;2;r;g;b`,
/// `38;5;n`) are skipped whole, so their numbers are not read as attributes.
fn strip_dim(screen_e: &str) -> String {
    let mut plain = String::new();
    let mut dim = false;
    let mut chars = screen_e.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            let mut code = String::new();
            for d in chars.by_ref() {
                if d.is_ascii_alphabetic() {
                    if d == 'm' {
                        let parts: Vec<&str> = code.split(';').collect();
                        let mut i = 0;
                        while i < parts.len() {
                            match parts[i] {
                                "38" | "48" if parts.get(i + 1) == Some(&"5") => i += 2,
                                "38" | "48" if parts.get(i + 1) == Some(&"2") => i += 4,
                                "2" => dim = true,
                                "" | "0" | "22" => dim = false,
                                _ => {}
                            }
                            i += 1;
                        }
                    }
                    break;
                }
                code.push(d);
            }
            continue;
        }
        if c == '\n' || !dim {
            plain.push(c);
        }
    }
    plain
}

/// Claude Code's placeholder in its input box while messages are queued.
const CLAUDE_QUEUE_PLACEHOLDER: &str = "Press up to edit queued messages";

/// The input box text on a screen captured with escape codes (`-e`),
/// without dim text (Claude Code's suggested next prompt, which is not
/// something the user typed) and without the prompt marker.
fn typed_in_box(screen_e: &str) -> String {
    let text = input_box(&strip_dim(screen_e))
        .unwrap_or_default()
        .replace('❯', "")
        .trim()
        .to_string();
    if text == CLAUDE_QUEUE_PLACEHOLDER {
        String::new()
    } else {
        text
    }
}

/// The text in Codex's composer, on a screen captured with `-e`: the last
/// line starting with `›` (dim placeholder dropped), plus the lines that
/// continue it (two-space indent, no escape codes), joined with spaces.
fn codex_box(screen_e: &str) -> String {
    let lines: Vec<&str> = screen_e.lines().collect();
    let Some(i) = lines
        .iter()
        .rposition(|l| strip_dim(l).trim_start().starts_with('›'))
    else {
        return String::new();
    };
    let first = strip_dim(lines[i]);
    let mut text = first
        .trim_start()
        .trim_start_matches('›')
        .trim()
        .to_string();
    for raw in &lines[i + 1..] {
        if raw.trim().is_empty() || !raw.starts_with("  ") || raw.contains('\x1b') {
            break;
        }
        text.push(' ');
        text.push_str(raw.trim());
    }
    text.trim().to_string()
}

/// The text in an agent's input box, on a screen captured with `-e`.
fn box_text(screen_e: &str, backend: Backend) -> String {
    match backend {
        Backend::Codex => codex_box(screen_e),
        _ => typed_in_box(screen_e),
    }
}

/// Stop what a session's agent is doing: Esc, the interrupt key of both
/// Claude Code and pi.
pub fn interrupt(name: &str) -> Result<(), String> {
    let _guard = SEND_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let ok = Command::new("tmux")
        .args(["send-keys", "-t", name, "Escape"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| e.to_string())?
        .success();
    if ok {
        Ok(())
    } else {
        Err(format!("no tmux session named {name}"))
    }
}

/// Interrupt a working agent so the messages queued for it go in now.
/// Claude Code has a key for exactly that (Ctrl+X Ctrl+S, "send now"): it
/// stops the turn and sends the queue as the next one. pi and Codex get
/// Esc, then Enter if the queued text comes back to the input box.
pub fn interrupt_and_send_queued(name: &str, backend: Backend) -> Result<(), String> {
    let _guard = SEND_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let key = |k: &str| -> Result<(), String> {
        let ok = Command::new("tmux")
            .args(["send-keys", "-t", name, k])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| e.to_string())?
            .success();
        if ok {
            Ok(())
        } else {
            Err(format!("no tmux session named {name}"))
        }
    };
    if backend == Backend::Claude {
        key("C-x")?;
        std::thread::sleep(std::time::Duration::from_millis(150));
        return key("C-s");
    }
    key("Escape")?;
    for _ in 0..6 {
        std::thread::sleep(std::time::Duration::from_millis(500));
        let out = Command::new("tmux")
            .args(["capture-pane", "-p", "-e", "-t", name])
            .stderr(Stdio::null())
            .output();
        let Ok(out) = out else { break };
        if !typed_in_box(&String::from_utf8_lossy(&out.stdout)).is_empty() {
            return key("Enter");
        }
    }
    // Nothing came back to the box: the agent took the queue in itself.
    Ok(())
}

/// The state of a reply on its way to an agent. The send thread claims
/// TYPING before it types; Up claims CANCELLED. Only one claim wins.
pub const SEND_PENDING: u8 = 0;
pub const SEND_CANCELLED: u8 = 1;
pub const SEND_TYPING: u8 = 2;
/// The error a cancelled send returns.
pub const SEND_CANCELLED_ERR: &str = "taken back before it was typed";

/// Claim a pending reply for the sender or for Up; true if this call won.
pub fn claim_send(state: &AtomicU8, to: u8) -> bool {
    state
        .compare_exchange(SEND_PENDING, to, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
}

/// Type `text` into a session's agent and submit it. Waits for an agent
/// that is still starting, and presses Enter again if the text is still
/// in the input box (an agent busy loading or treating a fast Enter as
/// part of a paste drops it).
pub fn send_to_session(name: &str, text: &str) -> Result<(), String> {
    send_to_session_claimed(name, text, &AtomicU8::new(SEND_PENDING))
}

/// `send_to_session` for a reply whose send `state` Up may claim first
/// (see `claim_send`): then nothing is typed and it returns
/// `SEND_CANCELLED_ERR`.
pub fn send_to_session_claimed(name: &str, text: &str, state: &AtomicU8) -> Result<(), String> {
    send_checked(name, None, text, state)
}

/// `send_to_session_claimed` to `sess`'s tmux session, refusing when its
/// pane does not run `sess`'s agent (see `pane_runs`).
pub fn send_to_session_as(sess: &Session, text: &str, state: &AtomicU8) -> Result<(), String> {
    send_checked(&sess.name, Some(sess), text, state)
}

/// The send behind `send_to_session_claimed`; with `expect`, it first
/// checks that the pane runs that session's agent.
fn send_checked(
    name: &str,
    expect: Option<&Session>,
    text: &str,
    state: &AtomicU8,
) -> Result<(), String> {
    let _guard = SEND_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    wait_until_ready(name);
    if let Some(s) = expect {
        let procs =
            pane_procs(name).ok_or_else(|| format!("not sent: no pane for tmux session {name}"))?;
        pane_runs(s, &procs).map_err(|e| format!("not sent: {e}"))?;
    }
    if !claim_send(state, SEND_TYPING) {
        return Err(SEND_CANCELLED_ERR.into());
    }
    let ok = Command::new("tmux")
        .args(["send-keys", "-t", name, "-l", text])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success());
    if !ok.unwrap_or(false) {
        return Err(format!("could not type into {name}"));
    }
    for attempt in 0..5 {
        // A short pause so the agent's input box has taken the paste before
        // Enter arrives.
        std::thread::sleep(std::time::Duration::from_millis(if attempt == 0 {
            300
        } else {
            700
        }));
        Command::new("tmux")
            .args(["send-keys", "-t", name, "Enter"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| e.to_string())?;
        std::thread::sleep(std::time::Duration::from_millis(400));
        match capture(name) {
            Some(screen) if still_in_box(&screen, text) => continue,
            _ => return Ok(()),
        }
    }
    Err(format!(
        "typed into {name}, but it did not take the message; open the session and press Enter"
    ))
}

/// What runs in a tmux session's pane: the pane process's working
/// directory and the arguments of it and of every process under it.
#[derive(Debug, Default)]
pub struct PaneProcs {
    pub cwd: Option<std::path::PathBuf>,
    pub argv: Vec<Vec<String>>,
    /// tmux reports the pane as dead (its wrapper exited; remain-on-exit kept it).
    pub dead: bool,
    /// The pane process's own /proc/<pid>/cmdline was read (its argv is
    /// `argv[0]`).
    pub pane_read: bool,
    /// The tmux session's creation time, in unix seconds.
    pub created: Option<u64>,
    /// The tmux session's id (e.g. `$12`), read with the pane: a session
    /// created later under the same name has another id.
    pub session_id: Option<String>,
}

/// The pane fields of `pane_procs`'s display-message line
/// (`#{pane_pid} #{pane_dead} #{session_created} #{session_id}`):
/// pid, dead, created, session id. None without a pid.
fn parse_pane_line(line: &str) -> Option<(u32, bool, Option<u64>, Option<String>)> {
    let mut fields = line.split_whitespace();
    let pid: u32 = fields.next()?.parse().ok()?;
    let dead = fields.next() == Some("1");
    let created = fields.next().and_then(|c| c.parse().ok());
    let id = fields
        .next()
        .filter(|i| i.starts_with('$'))
        .map(str::to_string);
    Some((pid, dead, created, id))
}

/// Read `PaneProcs` for tmux session `name` from /proc; None when tmux
/// reports no pane pid.
pub fn pane_procs(name: &str) -> Option<PaneProcs> {
    procs_from_reply(&pane_reply(name)?)
}

/// tmux's `display-message` reply for session `name`'s pane (the line
/// `parse_pane_line` reads); empty when no session has that exact name,
/// None when tmux could not be run.
fn pane_reply(name: &str) -> Option<String> {
    let out = Command::new("tmux")
        .args([
            "display-message",
            "-p",
            "-t",
            &format!("={name}:"),
            "#{pane_pid} #{pane_dead} #{session_created} #{session_id}",
        ])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `PaneProcs` from a `pane_reply` line and /proc; None without a pane pid.
fn procs_from_reply(reply: &str) -> Option<PaneProcs> {
    let (pid, dead, created, session_id) = parse_pane_line(reply)?;
    let mut procs = PaneProcs {
        cwd: std::fs::read_link(format!("/proc/{pid}/cwd")).ok(),
        argv: Vec::new(),
        dead,
        pane_read: false,
        created,
        session_id,
    };
    // Build a parent→children map from /proc/*/stat (field 4 is ppid, and
    // /proc/<pid>/stat is in every Linux /proc). The /proc/<pid>/task/<tid>/children
    // file is only present when the kernel is built with CONFIG_CHECKPOINT_RESTORE,
    // which some sandboxed kernels (e.g., Sail sailboxes) do not enable; in that
    // case children walks turn up empty and `pane_runs` cannot find the agent.
    let children_by_parent = proc_children_by_parent();
    let mut stack = vec![pid];
    let mut seen = std::collections::HashSet::new();
    seen.insert(pid);
    while let Some(p) = stack.pop() {
        if let Ok(raw) = std::fs::read(format!("/proc/{p}/cmdline")) {
            let args: Vec<String> = raw
                .split(|b| *b == 0u8)
                .filter(|a| !a.is_empty())
                .map(|a| String::from_utf8_lossy(a).into_owned())
                .collect();
            if p == pid {
                procs.pane_read = true;
            }
            procs.argv.push(args);
        }
        if let Some(children) = children_by_parent.get(&p) {
            for &c in children {
                if seen.len() < 256 && seen.insert(c) {
                    stack.push(c);
                }
            }
        }
    }
    Some(procs)
}

/// Commands the tmux wrapper (see `session::spawn`) runs itself; any
/// other process under the pane is the agent.
const WRAPPER_PROCS: &[&str] = &[
    "bash", "sh", "sleep", "seq", "date", "tmux", "grep", "touch",
];

/// Seconds after its tmux session is created that a session counts as
/// running its agent even when none shows yet (two resumes at once must
/// not kill each other's fresh session).
pub const AGENT_START_SECS: u64 = 10;

/// Whether the pane in `procs` runs an agent: the pane is not dead and a
/// process below the pane's own (the wrapper) is not a wrapper helper.
pub fn runs_agent(procs: &PaneProcs) -> bool {
    !procs.dead
        && procs.argv.iter().skip(1).any(|argv| {
            argv.first()
                .and_then(|a0| Path::new(a0).file_name())
                .and_then(|f| f.to_str())
                .is_some_and(|name| !WRAPPER_PROCS.contains(&name))
        })
}

/// Whether the pane in `procs` runs an agent, from a scan where /proc was
/// readable (`proc_ok`): Some(true) runs one, Some(false) positively runs
/// none (a dead pane, or a readable wrapper with no agent below it), None
/// when the scan cannot tell.
pub fn agent_verdict(procs: &PaneProcs, proc_ok: bool) -> Option<bool> {
    if procs.dead {
        return Some(false);
    }
    if !proc_ok || !procs.pane_read {
        return None;
    }
    Some(runs_agent(procs))
}

/// Whether the pane read in `procs` runs its agent: None (unknown) when
/// tmux reported no pane or /proc cannot be read (e.g. macOS, hidepid).
pub fn agent_state(procs: Option<&PaneProcs>) -> Option<bool> {
    let proc_ok = std::fs::metadata("/proc/self/stat").is_ok();
    agent_verdict(procs?, proc_ok)
}

/// `agent_alive` for tmux session `name` from one read of its pane, and
/// the id of the session that read saw.
fn liveness(name: &str) -> (bool, Option<String>) {
    let reply = pane_reply(name);
    let procs = reply.as_deref().and_then(procs_from_reply);
    let alive = alive_from_reply(reply.as_deref(), procs.as_ref(), crate::session::unix_now());
    (alive, procs.and_then(|p| p.session_id))
}

/// `liveness`'s verdict from the tmux reply (None: tmux could not be run)
/// and the pane read from it. An empty reply means no session has the
/// exact name: stopped, not unknown.
fn alive_from_reply(reply: Option<&str>, procs: Option<&PaneProcs>, now: u64) -> bool {
    if reply.is_some_and(|r| r.trim().is_empty()) {
        return false;
    }
    agent_alive_at(procs.and_then(|p| p.created), now, agent_state(procs))
}

/// `agent_alive` from its parts: the tmux session's creation time
/// (None: unknown), now, and the `agent_state` verdict. Unknown counts as
/// alive: only positive evidence makes a session agentless.
pub fn agent_alive_at(created: Option<u64>, now: u64, agent: Option<bool>) -> bool {
    created.is_some_and(|c| now.saturating_sub(c) < AGENT_START_SECS) || agent.unwrap_or(true)
}

/// Whether tmux session `name` exists and runs its agent (or was
/// created moments ago, or we cannot tell). A wrapper whose agent exited
/// (at its retry prompt, or a dead pane) is not alive.
pub fn agent_alive(name: &str) -> bool {
    crate::session::tmux_alive(name) && liveness(name).0
}

/// Kill tmux session `name` when it exists but positively runs no agent,
/// and remove its ready marker, so a resume starts it afresh. True when
/// it killed it. It kills the session it inspected (by id), so a session
/// another resume created under the name meanwhile survives.
pub fn clear_stale(name: &str) -> bool {
    if !crate::session::tmux_alive(name) {
        return false;
    }
    let (alive, id) = liveness(name);
    let Some(id) = id.filter(|_| !alive) else {
        return false;
    };
    let killed = Command::new("tmux")
        .args(["kill-session", "-t", &id])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if killed {
        let _ = std::fs::remove_file(crate::session::ready_marker(name));
    }
    killed
}

/// All processes on the host indexed by their parent pid, read from
/// `/proc/<pid>/stat`. Field layout is `pid (comm) state ppid …`, where
/// `comm` can contain spaces or parens, so we locate the rightmost `)`
/// and parse ppid as the second whitespace-separated field after it.
fn proc_children_by_parent() -> std::collections::HashMap<u32, Vec<u32>> {
    let mut map: std::collections::HashMap<u32, Vec<u32>> = std::collections::HashMap::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return map;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some(rparen) = stat.rfind(')') else {
            continue;
        };
        let mut fields = stat[rparen + 1..].split_whitespace();
        let _state = fields.next();
        let Some(ppid) = fields.next().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        map.entry(ppid).or_default().push(pid);
    }
    map
}

/// Whether the pane described by `procs` runs `sess`'s agent. Claude
/// sessions: a `claude` process (argv[0]'s file name) or a process with a
/// `claude-open` argument names the session's id (or an id it had before
/// Claude Code moved it: `former_ids`) right after `--resume`,
/// `--session-id` or `claude-open`, or names at least its first 8
/// characters right after `attach` (`claude attach <a>`). Other arguments,
/// such as a prompt that mentions an id, do not count. pi and Codex
/// sessions: the pane's working directory is the session's directory.
pub fn pane_runs(sess: &Session, procs: &PaneProcs) -> Result<(), String> {
    match sess.backend {
        Backend::Claude => {
            let ids: Vec<&str> = sess
                .external_id
                .as_deref()
                .into_iter()
                .chain(std::iter::once(sess.id.as_str()))
                .chain(sess.former_ids.iter().map(String::as_str))
                .collect();
            let names_id = |argv: &Vec<String>| {
                let is_claude = argv.first().is_some_and(|a0| {
                    Path::new(a0).file_name().and_then(|f| f.to_str()) == Some("claude")
                }) || argv.iter().any(|a| a == "claude-open");
                is_claude
                    && argv.windows(2).any(|w| match w[0].as_str() {
                        "--resume" | "--session-id" | "claude-open" => {
                            ids.iter().any(|id| w[1] == *id)
                        }
                        "attach" => {
                            w[1].len() >= 8 && ids.iter().any(|id| id.starts_with(w[1].as_str()))
                        }
                        _ => false,
                    })
            };
            if procs.argv.iter().any(names_id) {
                return Ok(());
            }
            let want = sess.external_id.as_deref().unwrap_or(&sess.id);
            let found = procs
                .argv
                .iter()
                .find(|argv| argv.iter().any(|a| a.ends_with("claude")))
                .map(|argv| argv.join(" ").chars().take(80).collect::<String>())
                .unwrap_or_else(|| "no Claude process".into());
            Err(format!(
                "tmux session {} runs {}, not the Claude session of '{}' ({})",
                sess.name,
                found,
                sess.display_title(),
                want
            ))
        }
        _ => {
            let want = Path::new(&sess.worktree_path);
            let same = procs.cwd.as_deref().is_some_and(|cwd| {
                match (cwd.canonicalize(), want.canonicalize()) {
                    (Ok(a), Ok(b)) => a == b,
                    _ => cwd == want,
                }
            });
            if same {
                return Ok(());
            }
            let cwd_display = procs
                .cwd
                .as_ref()
                .map(|c| c.display().to_string())
                .unwrap_or_else(|| "an unknown directory".into());
            Err(format!(
                "tmux session {} runs in {}, not in the directory of '{}' ({})",
                sess.name,
                cwd_display,
                sess.display_title(),
                sess.worktree_path
            ))
        }
    }
}

/// Whether an input box's `text` holds every one of `pending`, ignoring
/// whitespace (the box wraps lines and joins messages with newlines).
fn box_holds_all(text: &str, pending: &[String]) -> bool {
    let squash = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
    let got = squash(text);
    pending.iter().all(|p| got.contains(&squash(p)))
}

/// What `pull_queued` took back: the texts, oldest first; how many queued
/// messages they hold (pi returns all of them as one text); and the error
/// that stopped it, if any. Texts that came back before an error are kept,
/// since they are no longer in the agent's queue.
#[derive(Debug, Default, PartialEq)]
pub struct Pulled {
    pub texts: Vec<String>,
    pub count: usize,
    pub error: Option<String>,
}

/// Take the messages queued for a working agent back out of its queue,
/// oldest first, leaving its input box empty and the turn running.
/// Claude Code: Up; pi: Alt+Up; Codex: Shift+← once per message. The
/// agent's box is then cleared with Ctrl+U and Backspace (never Esc,
/// which interrupts). Nothing in `texts` when nothing is queued any more.
pub fn pull_queued(name: &str, backend: Backend, transcript: Option<&Path>) -> Pulled {
    let _guard = SEND_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = Pulled::default();
    if let Err(e) = pull_queued_into(name, backend, transcript, &mut out) {
        out.error = Some(e);
    }
    out
}

/// `pull_queued` without the lock: each text goes into `out` as soon as it
/// is out of the agent's queue, so an error later keeps it.
fn pull_queued_into(
    name: &str,
    backend: Backend,
    transcript: Option<&Path>,
    out: &mut Pulled,
) -> Result<(), String> {
    let pause = |ms: u64| std::thread::sleep(std::time::Duration::from_millis(ms));
    let key = |k: &str| -> Result<(), String> {
        let ok = Command::new("tmux")
            .args(["send-keys", "-t", name, k])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| e.to_string())?
            .success();
        if ok {
            Ok(())
        } else {
            Err(format!("no tmux session named {name}"))
        }
    };
    let read = || -> Result<String, String> {
        capture_e(name)
            .map(|s| box_text(&s, backend))
            .ok_or_else(|| format!("no tmux session named {name}"))
    };
    if !read()?.is_empty() {
        return Err("the agent's input box already has text in it".into());
    }
    let wait_box = || -> Result<String, String> {
        for _ in 0..14 {
            pause(150);
            let t = read()?;
            if !t.is_empty() {
                return Ok(t);
            }
        }
        Err("the queued messages did not come back to the agent's input box".into())
    };
    let clear_box = || -> Result<(), String> {
        for _ in 0..60 {
            key("C-u")?;
            key("BSpace")?;
            pause(80);
            if read()?.is_empty() {
                return Ok(());
            }
        }
        Err("could not clear the agent's input box".into())
    };
    match backend {
        Backend::Claude => {
            let Some(path) = transcript else {
                return Ok(());
            };
            // The exact texts, from the transcript: the screen shows only
            // what fits, wrapped, with pastes collapsed.
            let pending = history::claude_pending(path);
            if pending.is_empty() {
                return Ok(());
            }
            key("Up")?;
            let text = wait_box()?;
            let mut popped = false;
            for _ in 0..20 {
                if history::claude_last_queue_op(path).as_deref() == Some("popAll") {
                    popped = true;
                    break;
                }
                pause(150);
            }
            // A late transcript write is not a failed pull: the box holding
            // every pending text shows the queue came back too.
            let taken = popped || box_holds_all(&text, &pending);
            if taken {
                out.count = pending.len();
                out.texts = pending;
            } else {
                // Up recalled something else (or the queue went in): keep
                // what came back rather than delete it.
                out.texts.push(text);
                out.count = 1;
            }
            clear_box()?;
            if !taken {
                return Err(
                    "the queued messages may have gone in already; check before sending".into(),
                );
            }
            Ok(())
        }
        Backend::Pi => {
            // Alt+Up brings every queued message back as one box of text.
            let queued = crate::app::screen_queue(&capture(name).unwrap_or_default()).len();
            if queued == 0 {
                return Ok(());
            }
            key("M-Up")?;
            let text = wait_box()?;
            out.texts.push(text);
            out.count = queued;
            clear_box()
        }
        Backend::Codex => {
            for _ in 0..10 {
                let items = crate::app::screen_queue_items(&capture(name).unwrap_or_default());
                let Some(&(steer, _)) = items.last() else {
                    break;
                };
                // Shift+← brings back only Tab-queued follow-ups, newest
                // first; a steer goes in at Codex's next step.
                if steer {
                    if out.texts.is_empty() {
                        return Err(
                            "Codex takes steers in at its next step; they cannot be taken back"
                                .into(),
                        );
                    }
                    break;
                }
                key("S-Left")?;
                let t = wait_box()?;
                // Newest comes back first.
                out.texts.insert(0, t);
                out.count += 1;
                clear_box()?;
            }
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// /loop
// ---------------------------------------------------------------------------

/// "30s" / "5m" / "2h" → seconds.
pub fn parse_interval(s: &str) -> Option<u64> {
    let s = s.trim();
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit())?);
    let n: u64 = num.parse().ok()?;
    match unit {
        "s" => Some(n),
        "m" => Some(n * 60),
        "h" => Some(n * 3600),
        _ => None,
    }
    .filter(|&v| v >= 10)
}

/// `/loop [interval] <prompt>` → (seconds, prompt). Default 10 minutes.
pub fn parse_loop(args: &str) -> Option<(u64, String)> {
    let args = args.trim();
    let (first, rest) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
    match parse_interval(first) {
        Some(secs) if !rest.trim().is_empty() => Some((secs, rest.trim().to_string())),
        Some(_) => None,
        None if !args.is_empty() => Some((600, args.to_string())),
        None => None,
    }
}

pub fn loop_tmux_name(session: &str) -> String {
    format!("loop-{session}")
}

/// The exact-match tmux target for a loop runner: a bare `-t loop-x`
/// would also match a session whose name only starts with `loop-x`.
fn loop_tmux_target(session: &str) -> String {
    format!("={}", loop_tmux_name(session))
}

/// Start (or replace) the loop runner: its own tmux session that waits,
/// and types the prompt only when the agent is idle.
pub fn start_loop(session: &str, secs: u64, prompt: &str) -> Result<(), String> {
    let runner = loop_tmux_name(session);
    let _ = Command::new("tmux")
        .args(["kill-session", "-t", &loop_tmux_target(session)])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let bin = sq(&crate::session::orchestra_bin());
    let script = format!(
        "while tmux has-session -t {s} 2>/dev/null; do sleep {secs}; \
         {bin} tmux-idle {s} && {bin} send {s} {p}; done",
        s = sq(session),
        p = sq(prompt),
    );
    let ok = Command::new("tmux")
        .args(["new-session", "-d", "-s", &runner, "bash", "-c", &script])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok {
        Ok(())
    } else {
        Err("could not start the loop runner".into())
    }
}

pub fn stop_loop(session: &str) -> bool {
    Command::new("tmux")
        .args(["kill-session", "-t", &loop_tmux_target(session)])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub fn loop_running(session: &str) -> bool {
    crate::session::tmux_alive(&loop_tmux_target(session))
}

// ---------------------------------------------------------------------------
// /btw and /recap: side questions
// ---------------------------------------------------------------------------

/// The pi model side questions use: the configured pi default, else pi's
/// own default, else the first model pi lists.
pub fn side_model(configured: Option<String>) -> Option<String> {
    configured.or_else(pi_settings_default).or_else(|| {
        crate::config::pi_models_table()
            .into_iter()
            .next()
            .map(|(p, m, _)| format!("{p}/{m}"))
    })
}

fn pi_settings_default() -> Option<String> {
    let v = crate::config::pi_settings()?;
    Some(format!(
        "{}/{}",
        v.get("defaultProvider")?.as_str()?,
        v.get("defaultModel")?.as_str()?
    ))
}

/// Ask `question` about a session's conversation without touching it: a
/// throwaway pi session gets a copy of the history, answers once with no
/// tools, and is deleted. Blocking; run it off the UI thread.
pub fn side_question(sess: &Session, question: &str, model: &str) -> Result<String, String> {
    let msgs = switch::conversation(sess).map_err(|e| format!("reading history: {e}"))?;
    if msgs.is_empty() {
        return Err("this session has no conversation yet".into());
    }
    let msgs = history::fit_budget(history::normalize(msgs), 300_000);
    let dir = paths::state_dir()
        .join("tmp")
        .join(format!("side-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let file = dir.join("side.jsonl");
    let result = (|| {
        history::append_pi(&file, &msgs, &sess.worktree_path, None, Some(model))
            .map_err(|e| e.to_string())?;
        let out = Command::new("pi")
            .arg("--session-dir")
            .arg(&dir)
            .args([
                "--continue",
                "--tools",
                "read,grep,find,ls",
                "--no-extensions",
                "--no-skills",
                "-p",
                "--model",
                model,
                question,
            ])
            .current_dir(if Path::new(&sess.worktree_path).is_dir() {
                sess.worktree_path.as_str()
            } else {
                "/"
            })
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("pi: {e}"))?;
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !out.status.success() || text.is_empty() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(format!(
                "pi failed: {}",
                err.lines()
                    .rev()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("no output")
            ));
        }
        Ok(text)
    })();
    let _ = std::fs::remove_dir_all(&dir);
    result
}

// ---------------------------------------------------------------------------
// /issue
// ---------------------------------------------------------------------------

pub const BUG_REPO: &str = "rohansonecha/orchestra";

fn version_of(cmd: &str, args: &[&str]) -> String {
    Command::new(cmd)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .ok()
        .map(|o| {
            let t = format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            );
            t.lines()
                .find(|l| !l.contains("WARNING") && !l.trim().is_empty())
                .unwrap_or("")
                .trim()
                .to_string()
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "not installed".into())
}

/// Issue title and body for `/issue <description>`. Contains no paths under
/// $HOME beyond the repo name and no environment values.
pub fn bug_draft(
    description: &str,
    selected: Option<&Session>,
    last_status: &str,
) -> (String, String) {
    let title: String = description
        .trim()
        .lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(80)
        .collect();
    let session = match selected {
        Some(s) => format!(
            "- Selected session: {} on {}{} ({} segment(s))\n",
            s.name,
            s.backend.as_str(),
            s.model
                .as_ref()
                .map(|m| format!(" · {m}"))
                .unwrap_or_default(),
            s.segments.len().max(1)
        ),
        None => String::new(),
    };
    let body = format!(
        "{description}\n\n## Environment\n\n- orchestra {}\n- {}\n- pi: {}\n- claude: {}\n- codex: {}\n- tmux: {}\n{session}{}\n_Filed from orchestra with /issue._\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        version_of("pi", &["--version"]),
        version_of("claude", &["--version"]),
        version_of("codex", &["--version"]),
        version_of("tmux", &["-V"]),
        if last_status.is_empty() { String::new() } else { format!("- Last status line: {last_status}\n") },
        description = description.trim(),
    );
    (title, body)
}

/// File the issue with gh. Returns its URL.
pub fn file_bug(title: &str, body: &str) -> Result<String, String> {
    let dir = paths::state_dir().join("tmp");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let body_file = dir.join(format!("bug-{}.md", uuid::Uuid::new_v4()));
    std::fs::write(&body_file, body).map_err(|e| e.to_string())?;
    let out = Command::new("gh")
        .args([
            "issue",
            "create",
            "-R",
            BUG_REPO,
            "--title",
            title,
            "--body-file",
        ])
        .arg(&body_file)
        .stdin(Stdio::null())
        .output();
    let _ = std::fs::remove_file(&body_file);
    let out = out.map_err(|e| format!("gh: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

#[cfg(test)]
mod tests {
    const SENT: &str = "❯ what are these templates?\n\n⏺ Working…\n──────────────────────────────\n❯ \n──────────────────────────────\n  ⏵⏵ auto mode on\n";
    const STUCK: &str = "⏺ done\n──────────────────────────────\n❯ what are these templates?\n──────────────────────────────\n  ⏵⏵ auto mode on\n";
    const WRAPPED: &str = "──────────────────────────────\n❯ drop doc, keep approve\n  and feedback please\n──────────────────────────────\n";

    fn claude_sess() -> Session {
        let mut s = Session::new(
            "lead-personal-site".into(),
            "build the personal site".into(),
            "/tmp".into(),
            Backend::Claude,
        );
        s.title = Some("Personal Site".into());
        s
    }

    fn procs(argv: &[&[&str]]) -> PaneProcs {
        PaneProcs {
            cwd: None,
            argv: argv
                .iter()
                .map(|a| a.iter().map(|s| s.to_string()).collect())
                .collect(),
            dead: false,
            pane_read: !argv.is_empty(),
            created: None,
            session_id: None,
        }
    }

    #[test]
    fn empty_pane_reply_is_not_alive() {
        // No session has the exact name: stopped.
        assert!(!alive_from_reply(Some(""), None, 500));
        assert!(!alive_from_reply(Some("\n"), None, 500));
        // tmux could not be run: unknown, counts as alive.
        assert!(alive_from_reply(None, None, 500));
        // A reply tmux gave but that has no pid: unknown.
        assert!(alive_from_reply(Some("garbage"), None, 500));
    }

    #[test]
    fn parse_pane_line_reads_session_id() {
        assert_eq!(
            parse_pane_line("4242 0 1700000000 $12\n"),
            Some((4242, false, Some(1_700_000_000), Some("$12".to_string())))
        );
        assert_eq!(parse_pane_line("7 1"), Some((7, true, None, None)));
        assert_eq!(parse_pane_line(""), None);
        assert_eq!(parse_pane_line("x 0 1 $1"), None);
    }

    #[test]
    fn runs_agent_with_claude_child() {
        assert!(runs_agent(&procs(&[
            &["bash", "-c", "…"],
            &["claude", "--resume", "x"]
        ])));
    }

    #[test]
    fn runs_agent_with_claude_open_child() {
        assert!(runs_agent(&procs(&[
            &["bash", "-c", "…"],
            &["/root/.orchestra/bin/orchestra", "claude-open", "x"]
        ])));
    }

    #[test]
    fn runs_agent_with_pi_node_child() {
        assert!(runs_agent(&procs(&[
            &["bash", "-c", "…"],
            &["node", "/usr/lib/pi/cli.js"]
        ])));
    }

    #[test]
    fn runs_agent_ignores_wrapper_helpers() {
        assert!(!runs_agent(&procs(&[
            &["bash", "-c", "claude …"],
            &["bash", "-c", "…"],
            &["sleep", "1"],
            &["/usr/bin/tmux", "capture-pane"]
        ])));
    }

    #[test]
    fn runs_agent_false_when_pane_only() {
        assert!(!runs_agent(&procs(&[&["bash", "-c", "…"]])));
        assert!(!runs_agent(&procs(&[])));
    }

    #[test]
    fn runs_agent_false_when_dead() {
        let mut p = procs(&[&["bash", "-c", "…"], &["claude", "--resume", "x"]]);
        p.dead = true;
        assert!(!runs_agent(&p));
    }

    #[test]
    fn agent_alive_at_grace() {
        let wrapper_only = procs(&[&["bash", "-c", "…"]]);
        let with_claude = procs(&[&["bash", "-c", "…"], &["claude"]]);
        let v = |p: &PaneProcs| agent_verdict(p, true);
        assert!(agent_alive_at(Some(100), 105, None));
        assert!(agent_alive_at(Some(100), 105, Some(false)));
        // Unknown (no pane, or /proc unreadable) counts as alive.
        assert!(agent_alive_at(Some(100), 111, None));
        assert!(agent_alive_at(None, 111, None));
        assert!(!agent_alive_at(Some(100), 111, Some(false)));
        assert!(!agent_alive_at(None, 111, v(&wrapper_only)));
        assert!(agent_alive_at(Some(100), 500, v(&with_claude)));
    }

    #[test]
    fn agent_verdict_unknown_without_proc() {
        let wrapper_only = procs(&[&["bash", "-c", "…"]]);
        // Empty argv: the pane's own cmdline could not be read.
        assert_eq!(agent_verdict(&procs(&[]), true), None);
        assert_eq!(agent_verdict(&wrapper_only, false), None);
        assert_eq!(agent_verdict(&wrapper_only, true), Some(false));
        let mut dead = procs(&[]);
        dead.dead = true;
        assert_eq!(agent_verdict(&dead, false), Some(false));
    }

    #[test]
    fn pane_runs_claude_by_resume_id() {
        let s = claude_sess();
        let p = procs(&[
            &["bash", "-c", "claude --resume"],
            &["claude", "--resume", &s.id, "--model", "opus"],
        ]);
        assert_eq!(pane_runs(&s, &p), Ok(()));
    }

    #[test]
    fn pane_runs_claude_by_claude_open() {
        let s = claude_sess();
        let p = procs(&[&["/usr/bin/orchestra", "claude-open", &s.id]]);
        assert_eq!(pane_runs(&s, &p), Ok(()));
    }

    #[test]
    fn pane_runs_ignores_a_bash_wrapper() {
        let s = claude_sess();
        let cmd = format!("claude --resume {}", s.id);
        let p = procs(&[&["bash", "-c", &cmd]]);
        assert!(pane_runs(&s, &p).is_err());
    }

    #[test]
    fn pane_runs_ignores_id_in_a_prompt() {
        let s = claude_sess();
        let prompt = format!("look at {}", s.id);
        let p = procs(&[&[
            "claude",
            "--session-id",
            "76569aae-ad9e-47fd-af04-119508e6c427",
            &prompt,
        ]]);
        assert!(pane_runs(&s, &p).is_err());
    }

    #[test]
    fn pane_runs_claude_by_external_id() {
        let mut s = claude_sess();
        s.external_id = Some("ext-1234-5678".into());
        let p = procs(&[&["claude", "--resume", "ext-1234-5678"]]);
        assert_eq!(pane_runs(&s, &p), Ok(()));
    }

    #[test]
    fn pane_runs_claude_by_attach_prefix() {
        let s = claude_sess();
        let p = procs(&[&["claude", "attach", &s.id[..8]]]);
        assert_eq!(pane_runs(&s, &p), Ok(()));
    }

    #[test]
    fn pane_runs_refuses_short_attach_prefix() {
        let s = claude_sess();
        let p = procs(&[&["claude", "attach", &s.id[..4]]]);
        assert!(pane_runs(&s, &p).is_err());
    }

    #[test]
    fn pane_runs_refuses_another_claude_session() {
        let s = claude_sess();
        let p = procs(&[&["claude", "--resume", "76569aae-ad9e-47fd-af04-119508e6c427"]]);
        let e = pane_runs(&s, &p).unwrap_err();
        assert!(
            e.contains("tmux session lead-personal-site runs claude --resume 76569aae"),
            "{e}"
        );
        assert!(e.contains(&s.display_title()), "{e}");
    }

    #[test]
    fn pane_runs_refuses_no_claude() {
        let s = claude_sess();
        let e = pane_runs(&s, &procs(&[&["bash"]])).unwrap_err();
        assert!(e.contains("no Claude process"), "{e}");
    }

    #[test]
    fn pane_runs_pi_by_cwd() {
        let tmp = std::env::temp_dir();
        let s = Session::new(
            "pi-1".into(),
            "p".into(),
            tmp.to_string_lossy().into_owned(),
            Backend::Pi,
        );
        let mut p = PaneProcs {
            cwd: Some(tmp.clone()),
            argv: vec![],
            dead: false,
            pane_read: false,
            created: None,
            session_id: None,
        };
        assert_eq!(pane_runs(&s, &p), Ok(()));
        p.cwd = Some("/".into());
        let e = pane_runs(&s, &p).unwrap_err();
        assert!(e.contains("runs in /"), "{e}");
    }

    #[test]
    fn typed_text_ignores_dim_suggestions() {
        let rule = "──────────────────────────────";
        let suggestion =
            format!("{rule}\n\x1b[39m❯ \x1b[2mdrop doc, keep approve\x1b[0m\n{rule}\n");
        assert_eq!(typed_in_box(&suggestion), "");
        let popped = format!("{rule}\n\x1b[39m❯ also check the tests\x1b[0m\n{rule}\n");
        assert_eq!(typed_in_box(&popped), "also check the tests");
    }

    #[test]
    fn detects_text_left_in_the_input_box() {
        assert!(!still_in_box(SENT, "what are these templates?"));
        assert!(still_in_box(STUCK, "what are these templates?"));
        assert!(still_in_box(
            WRAPPED,
            "drop doc, keep approve and feedback please"
        ));
        assert!(!still_in_box(
            "no box at all\nwhat are these templates?",
            "what are these templates?"
        ));
        assert!(still_in_box("──────────────────────────────\n❯ [Pasted text #1 +12 lines]\n──────────────────────────────\n", "x"));
    }

    use super::*;

    const RULE30: &str = "──────────────────────────────";

    #[test]
    fn input_box_reads_pi_editor_under_a_labelled_rule() {
        let pi = " Restored 2 queued messages to editor\n── ⠏ Working ──────────────────────────────────────────\npi one\npi two\n───────────────────────────────────────────────────────\n/tmp/cc\n0.2%/1.0M (auto)                        zai-org/GLM-5.3\n";
        assert_eq!(input_box(pi).as_deref(), Some("pi one\npi two"));
    }

    #[test]
    fn typed_in_box_drops_claude_queue_placeholder() {
        let screen = format!("{RULE30}\n❯ Press up to edit queued messages\n{RULE30}\n");
        assert_eq!(typed_in_box(&screen), "");
    }

    #[test]
    fn codex_box_reads_wrapped_text() {
        let screen = "\x1b[1m›\x1b[0m tab three is a longer line that should wrap\n  on\n  \x1b[38;2;246;226;183mGPT-6-Astra high\x1b[39m · /tmp/cc\n  \x1b[1mtab\x1b[0m to queue message\n";
        assert_eq!(
            codex_box(screen),
            "tab three is a longer line that should wrap on"
        );
    }

    #[test]
    fn codex_box_is_empty_on_placeholder() {
        let screen = "\x1b[1m›\x1b[0m \x1b[2mAsk Codex to do anything\x1b[0m\n  \x1b[38;2;246;226;183mGPT-6-Astra high\x1b[39m · /tmp/cc\n";
        assert_eq!(codex_box(screen), "");
    }

    #[test]
    fn strip_dim_keeps_truecolor_text() {
        assert!(strip_dim("\x1b[38;2;215;119;87m────\x1b[39m\n").contains("────"));
    }

    #[test]
    fn strip_dim_keeps_256_colour_2() {
        assert_eq!(strip_dim("\x1b[38;5;2mgreen\x1b[39m"), "green");
    }

    #[test]
    fn strip_dim_still_drops_dim() {
        assert_eq!(strip_dim("a\x1b[2mb\x1b[0mc"), "ac");
    }

    #[test]
    fn typed_in_box_reads_pi_editor_with_colours() {
        let screen = "\x1b[38;2;215;119;87m── ⠏ Working ──────────────────────────\x1b[39m\n\x1b[39mpi one\npi two\x1b[7m \x1b[0m\n\x1b[38;2;215;119;87m──────────────────────────────\x1b[39m\n";
        assert_eq!(typed_in_box(screen), "pi one\npi two");
    }

    #[test]
    fn box_holds_all_ignores_wrapping() {
        let pending = vec![
            "first queued: also mention the moon".to_string(),
            "second: see https://example.com/a/very/long/path".to_string(),
        ];
        assert!(box_holds_all("first queued: also\n  mention the moon\n  second: see https://example.com/a/very/lo\n  ng/path", &pending));
        assert!(!box_holds_all(
            "first queued: also mention the moon",
            &pending
        ));
        assert!(!box_holds_all("an old prompt from history", &pending));
    }

    #[test]
    fn claim_send_has_one_winner() {
        let s = AtomicU8::new(SEND_PENDING);
        assert!(claim_send(&s, SEND_CANCELLED));
        assert!(!claim_send(&s, SEND_TYPING));
        let s = AtomicU8::new(SEND_PENDING);
        assert!(claim_send(&s, SEND_TYPING));
        assert!(!claim_send(&s, SEND_CANCELLED));
    }

    #[test]
    fn intervals_and_loop_args() {
        assert_eq!(parse_interval("30s"), Some(30));
        assert_eq!(parse_interval("5m"), Some(300));
        assert_eq!(parse_interval("2h"), Some(7200));
        assert_eq!(parse_interval("5s"), None, "too fast");
        assert_eq!(parse_interval("five"), None);
        assert_eq!(parse_loop("5m check CI"), Some((300, "check CI".into())));
        assert_eq!(parse_loop("check CI"), Some((600, "check CI".into())));
        assert_eq!(parse_loop("5m"), None);
        assert_eq!(parse_loop(""), None);
    }

    #[test]
    fn prompts_per_agent() {
        assert_eq!(session_prompt(Backend::Claude, "simplify", ""), "/simplify");
        assert!(session_prompt(Backend::Pi, "simplify", "the parser").contains("Focus: the parser"));
        assert!(session_prompt(Backend::Codex, "autofix-pr", "#12").contains("branch (#12)"));
        assert!(review_prompt("").contains("Do not edit any files"));
        assert!(review_prompt("#42").contains("\"#42\""));
    }

    #[test]
    fn bug_draft_has_versions_and_no_home_paths() {
        let (title, body) = bug_draft(
            "Left arrow does not detach from codex\nmore detail",
            None,
            "Switch failed: x",
        );
        assert_eq!(title, "Left arrow does not detach from codex");
        assert!(body.contains("## Environment") && body.contains("- tmux:"));
        assert!(body.contains("Last status line: Switch failed: x"));
        assert!(!body.contains(&paths::home().display().to_string()));
    }

    // Live checks of `pull_queued` against a real agent in a scratch tmux
    // session. Run with `QTEST_SESSION=<tmux session> cargo test --release
    // -- --ignored live_pull_queued_<agent> --nocapture`. Optional:
    // QTEST_TRANSCRIPT (Claude's transcript; default: the newest
    // ~/.claude/projects/*qtest*/*.jsonl) and QTEST_EXPECT: `empty`, `err`
    // or the number of messages expected back.
    fn live_pull(backend: Backend) {
        let name = std::env::var("QTEST_SESSION").expect("set QTEST_SESSION");
        let transcript = std::env::var("QTEST_TRANSCRIPT")
            .ok()
            .map(std::path::PathBuf::from)
            .or_else(|| {
                if backend != Backend::Claude {
                    return None;
                }
                let projects = paths::home().join(".claude/projects");
                let mut newest: Option<(std::time::SystemTime, std::path::PathBuf)> = None;
                for d in std::fs::read_dir(projects).ok()?.flatten() {
                    if !d.file_name().to_string_lossy().contains("qtest") {
                        continue;
                    }
                    for f in std::fs::read_dir(d.path()).ok()?.flatten() {
                        let p = f.path();
                        if p.extension().is_some_and(|e| e == "jsonl") {
                            let t = f.metadata().ok()?.modified().ok()?;
                            if newest.as_ref().is_none_or(|(n, _)| t > *n) {
                                newest = Some((t, p));
                            }
                        }
                    }
                }
                newest.map(|(_, p)| p)
            });
        eprintln!("transcript: {transcript:?}");
        let got = pull_queued(&name, backend, transcript.as_deref());
        eprintln!("pull_queued: {got:?}");
        match std::env::var("QTEST_EXPECT").ok().as_deref() {
            Some("empty") => assert_eq!(got, Pulled::default()),
            Some("err") => assert!(got.error.is_some(), "{got:?}"),
            Some(n) => {
                let n: usize = n.parse().expect("QTEST_EXPECT: empty, err or a count");
                assert_eq!((got.count, &got.error), (n, &None), "{got:?}");
            }
            None => {}
        }
    }

    #[test]
    #[ignore]
    fn live_pull_queued_claude() {
        live_pull(Backend::Claude);
    }

    #[test]
    #[ignore]
    fn live_pull_queued_pi() {
        live_pull(Backend::Pi);
    }

    #[test]
    #[ignore]
    fn live_pull_queued_codex() {
        live_pull(Backend::Codex);
    }

    #[test]
    fn pane_runs_claude_by_former_id() {
        let mut s = claude_sess();
        s.external_id = Some("new-id-1234".into());
        s.former_ids = vec!["old-id-5678".into()];
        assert_eq!(
            pane_runs(&s, &procs(&[&["claude", "--resume", "old-id-5678"]])),
            Ok(())
        );
    }
}
