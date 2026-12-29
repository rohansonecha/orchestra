// commands.rs — Session commands that work the same on every agent
// (Claude Code, Codex, pi): prompts to send into a session, side
// questions that leave its conversation untouched, recurring prompts, and
// the GitHub issue draft for /issue.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::delivery_log;
use crate::history;
use crate::lead::LockFile;
use crate::message::{without_tags, Message};
use crate::paths;
use crate::proc;
use crate::session::{self, sq, Backend, Session};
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

/// One typist at a time per session, across every orchestra process (TUI,
/// serve, watch), so two quick replies can't interleave or land in the same
/// input box. Held only while typing, never while waiting for the agent.
fn send_lock(name: &str) -> Option<LockFile> {
    crate::lead::lock(&format!("send-{name}")).ok()
}

fn delivery_file(dir: &Path, name: &str) -> Option<LockFile> {
    crate::lead::open_lock(dir, &format!("deliver-{name}")).ok()
}

fn delivery_lock_in(dir: &Path, name: &str) -> Option<LockFile> {
    let f = delivery_file(dir, name)?;
    f.0.lock_shared().ok()?;
    Some(f)
}

fn try_delivery_lock_in(dir: &Path, name: &str) -> Option<LockFile> {
    let f = delivery_file(dir, name)?;
    f.0.try_lock_shared().ok()?;
    Some(f)
}

fn try_stop_lock_in(dir: &Path, name: &str) -> Option<LockFile> {
    let f = delivery_file(dir, name)?;
    f.0.try_lock().ok()?;
    Some(f)
}

/// Held (shared) while a message is on its way to session `name`: orchestra
/// does not stop the session meanwhile (see `try_stop_lock`). Released on
/// drop, so a crash frees it.
pub fn delivery_lock(name: &str) -> Option<LockFile> {
    delivery_lock_in(&crate::lead::locks_dir(), name)
}

/// `delivery_lock` without waiting: None while the session is being stopped,
/// renamed or promoted.
pub fn try_delivery_lock(name: &str) -> Option<LockFile> {
    try_delivery_lock_in(&crate::lead::locks_dir(), name)
}

/// The right to stop session `name`, held until dropped; None while any
/// delivery to it runs. Never take it while holding `delivery_lock`.
pub fn try_stop_lock(name: &str) -> Option<LockFile> {
    try_stop_lock_in(&crate::lead::locks_dir(), name)
}

/// tmux target of the active pane of the session with exactly this name
/// (a bare name also matches a longer one that starts with it).
fn pane_target(name: &str) -> String {
    format!("={name}:")
}

/// The pane a message is typed into. Unlike the session's name, it never means
/// an agent that was started later.
struct Pane {
    /// A tmux target: the pane's id.
    target: String,
    /// The pane's process. None for a Sailbox session: its agent does not live
    /// in the pane, so a pane that is gone says nothing about it.
    pid: Option<String>,
}

impl Pane {
    /// The pane session `name` has now.
    fn of(name: &str, remote: bool) -> Result<Pane, SendError> {
        let target = pane_target(name);
        if remote {
            return Ok(Pane { target, pid: None });
        }
        let asked = ["display-message", "-p", "-t", &target];
        let reply = match crate::tmux::output([&asked[..], &["#{pane_id} #{pane_pid}"]].concat()) {
            Err(e) if e.kind() == ErrorKind::TimedOut => return Err(no_tmux_answer()),
            Err(_) => return Err(no_pane(name)),
            Ok(out) => String::from_utf8_lossy(&out.stdout).into_owned(),
        };
        let (target, pid) = parse_pane(&reply).ok_or_else(|| no_pane(name))?;
        Ok(Pane {
            target,
            pid: Some(pid),
        })
    }

    /// Whether its process is no longer there. Only a clear answer from tmux
    /// makes it gone.
    fn gone(&self) -> bool {
        let Some(pid) = &self.pid else {
            return false;
        };
        crate::tmux::output(["display-message", "-p", "-t", &self.target, "#{pane_pid}"])
            .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).trim() != pid)
    }
}

/// The pane id and pid in tmux's answer to `Pane::of`.
fn parse_pane(reply: &str) -> Option<(String, String)> {
    let mut words = reply.split_whitespace();
    let pane = (words.next()?.to_string(), words.next()?.to_string());
    words.next().is_none().then_some(pane)
}

pub fn capture(name: &str) -> Option<String> {
    capture_at(&pane_target(name))
}

/// `capture` of a tmux target.
fn capture_at(target: &str) -> Option<String> {
    pane_text(crate::tmux::output(["capture-pane", "-p", "-t", target]).ok()?)
}

fn capture_e(name: &str) -> Option<String> {
    capture_e_at(&pane_target(name))
}

/// `capture_e` of a tmux target.
fn capture_e_at(target: &str) -> Option<String> {
    pane_text(read_pane_e_at(target).ok()?)
}

fn read_pane_e(name: &str) -> std::io::Result<Output> {
    read_pane_e_at(&pane_target(name))
}

/// `read_pane_e` of a tmux target.
fn read_pane_e_at(target: &str) -> std::io::Result<Output> {
    crate::tmux::output(["capture-pane", "-p", "-e", "-t", target])
}

/// What `capture-pane` printed; None when tmux has no such pane.
fn pane_text(out: Output) -> Option<String> {
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).to_string())
}

/// `capture_e` for a send that has typed nothing yet: why it cannot go on
/// when the screen cannot be read.
fn look(name: &str) -> Result<String, SendError> {
    match read_pane_e(name) {
        Err(e) if e.kind() == ErrorKind::TimedOut => Err(no_tmux_answer()),
        out => out.ok().and_then(pane_text).ok_or_else(|| no_pane(name)),
    }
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

/// How often, and how far apart, `resume_ready` starts an agent that exits
/// right away. While Claude Code updates itself, `claude` is missing for
/// some seconds.
const RESUME_TRIES: u32 = 3;
const RESUME_PAUSE: Duration = Duration::from_secs(10);

/// What the wrapper prints when the agent exits at once (`wrapper_script`).
const EXITED: &str = "exited right after starting";

/// How one try to resume an agent ended.
enum Resume {
    Ready,
    /// The agent exited; its last screen, if tmux still had it.
    Exited(Option<String>),
}

/// Resume `sess` if its tmux session is gone and wait until its agent can
/// take input. An agent that exits right away is started again, up to
/// `RESUME_TRIES` times; each failed try's screen goes to logs/resume.log.
/// On an error the session is saved as stopped, so the next resume starts
/// it afresh.
pub fn resume_ready(sess: &mut Session) -> Result<(), String> {
    let _delivery = delivery_lock(&sess.name);
    if agent_alive(&sess.name) {
        return Ok(());
    }
    let stopped = sess.stopped.clone();
    let result = resume_tries(sess);
    // Alive: another process resumed it meanwhile. What is on disk wins: the
    // session may have been deleted, stopped or renamed during the tries.
    if result.is_err() && !agent_alive(&sess.name) {
        if let Some(mut now) = crate::spawn::find_session(&sess.id) {
            if now.stopped.is_none() {
                now.state = crate::session::SessionState::Completed;
                now.stopped = stopped;
                crate::session::save_session(&now);
            }
            *sess = now;
        }
    }
    result
}

fn resume_tries(sess: &mut Session) -> Result<(), String> {
    let logs = paths::state_dir().join("logs");
    let mut reason = String::new();
    for attempt in 1..=RESUME_TRIES {
        if attempt > 1 {
            std::thread::sleep(RESUME_PAUSE);
            // `resume` saved it without a stop record, so one that is there
            // now is newer.
            match crate::spawn::find_session(&sess.id) {
                None => return Err(format!("{} was deleted meanwhile", sess.name)),
                Some(s) if s.stopped.is_some() => {
                    return Err(format!("{} was stopped meanwhile", s.name))
                }
                Some(s) => *sess = s,
            }
        }
        let screen = match resume_once(sess)? {
            Resume::Ready => return Ok(()),
            Resume::Exited(screen) => screen,
        };
        let count = format!("{attempt}/{RESUME_TRIES}");
        crate::session::append_resume_log(&logs, &sess.name, &count, screen.as_deref());
        reason = exit_reason(screen.as_deref().unwrap_or_default());
    }
    Err(format!(
        "resume failed: the agent of {} exited {RESUME_TRIES} times: {reason} (see {})",
        sess.name,
        logs.join("resume.log").display()
    ))
}

/// Start the agent of `sess` and wait until it can take input or has exited
/// (its tmux session is then killed). Does not wait for an agent that someone
/// else started meanwhile: sending waits for the input box.
fn resume_once(sess: &mut Session) -> Result<Resume, String> {
    let started = Instant::now();
    match crate::session::resume(sess) {
        Ok(true) => {}
        Ok(false) => return Ok(Resume::Ready),
        Err(e) => return Err(format!("could not resume {}: {e}", sess.name)),
    }
    // An agent that exits within 5 s leaves the wrapper's "Press Enter"
    // prompt; typing there would restart it and drop the text.
    wait_until_ready(&sess.name);
    std::thread::sleep(Duration::from_secs(6).saturating_sub(started.elapsed()));
    let mut screen = capture(&sess.name);
    if screen.is_none() {
        std::thread::sleep(Duration::from_secs(1));
        screen = capture(&sess.name);
    }
    // A running agent may show these words in its conversation. Not
    // `agent_alive`: it counts every young tmux session as alive.
    let running = || {
        let procs = pane_reply(&sess.name).and_then(|r| procs_from_reply(&r));
        agent_state(procs.as_ref()) == Some(true)
    };
    let exited = screen.as_ref().is_some_and(|t| t.contains(EXITED)) && !running();
    if exited || !crate::session::tmux_alive(&sess.name) {
        crate::session::kill_tmux(&sess.name);
        return Ok(Resume::Exited(screen));
    }
    Ok(Resume::Ready)
}

/// The last line the agent printed before the wrapper said that it exited.
fn exit_reason(screen: &str) -> String {
    screen
        .lines()
        .take_while(|l| !l.contains(EXITED))
        .filter(|l| !l.trim().is_empty())
        .last()
        .map_or_else(|| "it printed nothing".into(), |l| l.trim().to_string())
}

/// Whether `l` is a horizontal rule as the agents draw them.
fn is_rule(l: &str) -> bool {
    let t = l.trim();
    t.chars().count() >= 20 && t.starts_with("──") && t.ends_with('─')
}

/// The text of the agent's input box, when the screen has one: the lines
/// between the last two horizontal rules. Claude Code draws its box between
/// two rules; pi's top rule may carry a label, e.g. `── ⠏ Working ───`.
fn input_box(screen: &str) -> Option<String> {
    let lines: Vec<&str> = screen.lines().collect();
    let rules: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| is_rule(l))
        .map(|(i, _)| i)
        .collect();
    let (&a, &b) = (rules.get(rules.len().checked_sub(2)?)?, rules.last()?);
    Some(lines[a + 1..b].join("\n"))
}

/// Whether Claude Code's input box is in shell mode: `!` stands there in place
/// of `❯`, and Enter runs its text as a command.
pub(crate) fn in_shell_mode(screen: &str) -> bool {
    input_box(&strip_codes(screen)).is_some_and(|b| b.trim_start().starts_with('!'))
}

/// Whether `text` is still sitting unsent in the input box on `screen`.
/// None when the screen has no recognisable box.
fn still_in_box(screen: &str, text: &str) -> Option<bool> {
    let input = input_box(screen).or_else(|| tall_box(screen))?;
    Some(box_holds(&input, text))
}

/// The visible text of an input box taller than the screen, which shows only
/// its lower rule. A permission prompt has a single rule too, with the
/// conversation above it, so anything that may be one gives None.
fn tall_box(screen: &str) -> Option<String> {
    let lines: Vec<&str> = screen.lines().collect();
    let rule = lines.iter().position(|l| is_rule(l))?;
    let below = lines[rule + 1..].iter().filter(|l| !l.trim().is_empty());
    // Below the box: the status line. The box's own `❯` is off the screen, so
    // one that shows is a menu's or the conversation's.
    let a_box = (1..=3).contains(&below.count())
        && !may_hold_menu(screen)
        && !lines.iter().any(|l| l.trim_start().starts_with('❯'));
    a_box.then(|| lines[..rule].join("\n"))
}

/// Whether the screen may show a question, which Enter would answer.
fn may_hold_menu(screen: &str) -> bool {
    let below = after_last_rule(screen).unwrap_or_default();
    crate::app::classify_pane(screen) == crate::app::PaneState::Waiting
        || asks_to_confirm(screen)
        || below.iter().any(|l| {
            let l = l.trim_start();
            l.starts_with("❯ ") || l.to_lowercase().contains("esc to cancel")
        })
}

/// `s` without whitespace: panes and transcripts wrap text differently.
pub(crate) fn squash(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Whether the input box content `input` ends with `text`, or holds a paste.
/// Claude Code shows a long paste as `[Pasted text …]`, Codex as
/// `[Pasted Content 1650 chars]`.
fn box_holds(input: &str, text: &str) -> bool {
    if input.contains("[Pasted text") || input.contains("[Pasted Content ") {
        return true;
    }
    let want = squash(text);
    let tail: String = want
        .chars()
        .rev()
        .take(20)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    !tail.is_empty() && squash(input).contains(&tail)
}

/// `strip_escapes` without dim text (hints and suggestions).
fn strip_dim(screen_e: &str) -> String {
    strip_escapes(screen_e, true)
}

/// `strip_escapes` with dim text kept.
pub(crate) fn strip_codes(screen_e: &str) -> String {
    strip_escapes(screen_e, false)
}

/// A screen captured with escape codes (`-e`), without the codes and, with
/// `drop_dim`, without dim text; newlines are kept. Colour codes
/// (`38;2;r;g;b`, `38;5;n`) are skipped whole, so their numbers are not read
/// as attributes.
fn strip_escapes(screen_e: &str, drop_dim: bool) -> String {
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
        if c == '\n' || !dim || !drop_dim {
            plain.push(c);
        }
    }
    plain
}

/// Claude Code's placeholder in its input box while messages are queued.
const CLAUDE_QUEUE_PLACEHOLDER: &str = "Press up to edit queued messages";

/// Whether Claude Code's input box says that messages wait in its queue.
pub(crate) fn shows_claude_queue(screen: &str) -> bool {
    input_box(&strip_codes(screen)).is_some_and(|b| b.contains(CLAUDE_QUEUE_PLACEHOLDER))
}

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

/// The lines of `plain` after its last horizontal rule; None without one.
fn after_last_rule(plain: &str) -> Option<Vec<&str>> {
    let lines: Vec<&str> = plain.lines().collect();
    let i = lines.iter().rposition(|l| is_rule(l))?;
    Some(lines[i + 1..].to_vec())
}

/// Whether one of the last 3 non-blank lines says "enter to confirm".
fn asks_to_confirm(plain: &str) -> bool {
    plain
        .lines()
        .rev()
        .filter(|l| !l.trim().is_empty())
        .take(3)
        .any(|l| l.to_lowercase().contains("enter to confirm"))
}

/// Whether `plain` shows Claude Code's question about resuming an old, long
/// session, with "Resume from summary" highlighted: Enter then picks it.
fn summary_highlighted(plain: &str) -> bool {
    let Some(menu) = after_last_rule(plain) else {
        return false;
    };
    menu.iter()
        .any(|l| l.trim().starts_with('❯') && l.contains("Resume from summary"))
        && menu.iter().any(|l| l.contains("Resume full session"))
        && asks_to_confirm(plain)
}

/// What an agent's screen can take right now.
#[derive(Debug, PartialEq, Eq)]
pub enum Screen {
    /// An input box: text can be typed.
    Box,
    /// Claude Code's resume question, with the summary highlighted.
    SummaryMenu,
    /// Claude Code recommends a plugin (see `dismiss_offer`), named by its title.
    Offer(String),
    /// A question or permission menu, named by its first line.
    Menu(String),
    /// None of these: the agent is starting, or something else runs.
    NotReady,
}

/// The titles of Claude Code's plugin recommendations. Only these are
/// declined for the user; every other question waits for an answer.
const OFFERS: [&str; 2] = ["LSP plugin recommendation", "Plugin recommendation"];

/// The title of the plugin recommendation `plain` shows, if it shows one.
fn plugin_offer(plain: &str) -> Option<&'static str> {
    let menu = after_last_rule(plain)?;
    let title = menu.iter().map(|l| l.trim()).find(|l| !l.is_empty())?;
    let offer = OFFERS.into_iter().find(|o| *o == title)?;
    asks_to_confirm(plain).then_some(offer)
}

/// Read a screen captured with escape codes (`-e`).
pub fn read_screen(screen_e: &str, backend: Backend) -> Screen {
    let plain = strip_codes(screen_e);
    if backend == Backend::Claude && summary_highlighted(&plain) {
        return Screen::SummaryMenu;
    }
    if backend == Backend::Claude {
        if let Some(title) = plugin_offer(&plain) {
            return Screen::Offer(title.into());
        }
    }
    if crate::app::classify_pane(&plain) == crate::app::PaneState::Waiting
        || asks_to_confirm(&plain)
    {
        let title = after_last_rule(&plain)
            .unwrap_or_else(|| plain.lines().collect())
            .into_iter()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(|l| l.chars().take(80).collect())
            .unwrap_or_else(|| "a question".to_string());
        return Screen::Menu(title);
    }
    let has_box = match backend {
        Backend::Claude => input_box(&plain).is_some_and(|b| {
            b.lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .is_some_and(|l| l.starts_with(['❯', '>', '!']))
        }),
        Backend::Pi => input_box(&plain).is_some(),
        Backend::Codex => plain.lines().any(|l| {
            l.trim().strip_prefix('›').is_some_and(|rest| {
                let rest = rest.trim_start();
                let after = rest.trim_start_matches(|c: char| c.is_ascii_digit());
                after.len() == rest.len() || !after.starts_with(". ")
            })
        }),
    };
    if has_box {
        Screen::Box
    } else {
        Screen::NotReady
    }
}

/// `orchestra tmux-box <session> <pane>`: whether an orchestra session shows
/// its agent's input box, so Cmd+Delete (Ctrl+U) may clear it. False in
/// menus, transcript views and tmux sessions that are not orchestra's.
pub fn shows_input_box(session: &str, pane: &str) -> bool {
    let state = paths::sessions_dir().join(session).join("state.json");
    let Some(sess) = std::fs::read_to_string(state)
        .ok()
        .and_then(|s| serde_json::from_str::<Session>(&s).ok())
    else {
        return false;
    };
    crate::tmux::cmd(["capture-pane", "-p", "-e", "-t", pane])
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|o| {
            o.status.success()
                && read_screen(&String::from_utf8_lossy(&o.stdout), sess.backend) == Screen::Box
        })
}

/// Wake the Sailbox of the session named `name`, if it has one, before keys go
/// to its pane.
fn wake_for_keys(name: &str) -> Result<(), String> {
    crate::remote::wake_named(name).map_err(did_not_wake)
}

fn did_not_wake(e: String) -> String {
    format!("not sent: the Sailbox did not wake: {e}")
}

/// Stop what a session's agent is doing: Esc, the interrupt key of both
/// Claude Code and pi.
pub fn interrupt(name: &str) -> Result<(), String> {
    interrupt_then(name, || ())
}

/// `interrupt`, then `wait`; no message is typed before it returns.
pub fn interrupt_then(name: &str, wait: impl FnOnce()) -> Result<(), String> {
    wake_for_keys(name)?;
    let _guard = send_lock(name);
    let ok = crate::tmux::output(["send-keys", "-t", &pane_target(name), "Escape"])
        .map_err(|e| e.to_string())?
        .status
        .success();
    if ok {
        wait();
        Ok(())
    } else {
        Err(format!("no tmux session named {name}"))
    }
}

/// What `send_keys` sends.
pub enum Keys<'a> {
    /// tmux key names, such as "Enter".
    Named(&'a [&'a str]),
    /// Typed as it is; text with line breaks is pasted.
    Text(&'a str),
    /// `Text`, then Enter.
    Answer(&'a str),
}

/// Types `text` as it is; with line breaks it is pasted.
fn enter_text(name: &str, text: &str) -> bool {
    let target = pane_target(name);
    if text.contains('\n') {
        return paste_text(&target, text) == Typed::Yes;
    }
    typed_chunks(text)
        .iter()
        .all(|chunk| type_text(&target, chunk, false) == Typed::Yes)
}

/// Keys pressed by a person who looks at session `name`'s terminal. They
/// never land in the middle of a message being typed. `still` is asked just
/// before: false when the terminal shows something else by now, and then
/// nothing is sent and the answer is false. A Sailbox is woken first: only
/// then the terminal is as it is now, and keys arrive.
pub fn send_keys(name: &str, keys: Keys, still: impl Fn() -> bool) -> Result<bool, String> {
    wake_for_keys(name)?;
    let _stay = delivery_lock(name);
    let _guard = send_lock(name);
    if !still() {
        return Ok(false);
    }
    let ok = match keys {
        // An agent can miss a key that comes together with the one before.
        Keys::Named(keys) => keys.iter().enumerate().all(|(i, k)| {
            if i > 0 {
                std::thread::sleep(std::time::Duration::from_millis(40));
            }
            press(&pane_target(name), &[k]) == Typed::Yes
        }),
        Keys::Text(text) => enter_text(name, text),
        Keys::Answer(text) => {
            enter_text(name, text) && {
                // Together with the text, Enter would be part of a paste.
                std::thread::sleep(std::time::Duration::from_millis(300));
                press(&pane_target(name), &["Enter"]) == Typed::Yes
            }
        }
    };
    match ok {
        true => Ok(true),
        false => Err(format!("no tmux session named {name}")),
    }
}

/// Interrupt a working agent so the messages queued for it go in now.
/// Claude Code has a key for exactly that (Ctrl+X Ctrl+S, "send now"): it
/// stops the turn and sends the queue as the next one. pi and Codex get
/// Esc, then Enter if the queued text comes back to the input box.
pub fn interrupt_and_send_queued(name: &str, backend: Backend) -> Result<(), String> {
    wake_for_keys(name)?;
    let _guard = send_lock(name);
    let key = |k: &str| -> Result<(), String> {
        let ok = crate::tmux::output(["send-keys", "-t", &pane_target(name), k])
            .map_err(|e| e.to_string())?
            .status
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
        let Ok(out) = read_pane_e(name) else { break };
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

/// Why a message was not delivered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendError {
    /// Taken back by Up before it was typed.
    Cancelled,
    /// Nothing was typed: safe to send again.
    NotTyped(String),
    /// Typed, but the agent did not show that it took it: sending again may repeat it.
    Unconfirmed(String),
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str(SEND_CANCELLED_ERR),
            Self::NotTyped(e) | Self::Unconfirmed(e) => f.write_str(e),
        }
    }
}

impl From<SendError> for String {
    fn from(e: SendError) -> Self {
        e.to_string()
    }
}

/// Claim a pending reply for the sender or for Up; true if this call won.
pub fn claim_send(state: &AtomicU8, to: u8) -> bool {
    state
        .compare_exchange(SEND_PENDING, to, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
}

/// Where a transcript ended before a message was typed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Mark {
    path: Option<PathBuf>,
    len: u64,
    /// UTC time in the transcript's format.
    since: String,
}

impl Mark {
    /// Whether both are at the same byte of the same file.
    pub(crate) fn same_place(&self, other: &Mark) -> bool {
        self.path == other.path && self.len == other.len
    }
}

/// The transcript of `sess` as it is now, at the id Claude Code may have
/// moved it to (nothing is saved).
pub(crate) fn current_transcript(sess: &Session) -> Option<PathBuf> {
    switch::native_transcript(&session::followed(sess, &session::claude_procs()))
}

fn mark(sess: &Session) -> Mark {
    mark_at(current_transcript(sess))
}

pub(crate) fn mark_at(path: Option<PathBuf>) -> Mark {
    let len = path
        .as_ref()
        .and_then(|p| std::fs::metadata(p).ok())
        .map_or(0, |m| m.len());
    Mark {
        path,
        len,
        since: chrono::Utc::now()
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string(),
    }
}

/// The complete rows of the transcript at `path` written after `m`.
fn rows_after(path: &Path, m: &Mark) -> Vec<Value> {
    rows_since(path, m).map_or_else(Vec::new, |(rows, _)| rows)
}

/// `rows_after`, and a mark at the end of the last complete line, with the
/// same `since`; None when the file cannot be read.
pub(crate) fn rows_since(path: &Path, m: &Mark) -> Option<(Vec<Value>, Mark)> {
    use std::io::{Read, Seek, SeekFrom};
    let same = m.path.as_deref() == Some(path);
    let start = if same { m.len } else { 0 };
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|mut f| {
            f.seek(SeekFrom::Start(start))?;
            f.read_to_end(&mut bytes)
        })
        .ok()?;
    // A row still being written has no line end: the next read has it.
    bytes.truncate(bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1));
    let rows = String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|r| {
            same || r
                .get("timestamp")
                .and_then(Value::as_str)
                .is_some_and(|t| t >= m.since.as_str())
        })
        .collect();
    let end = Mark {
        path: Some(path.into()),
        len: start + bytes.len() as u64,
        since: m.since.clone(),
    };
    Some((rows, end))
}

fn new_rows(sess: &Session, m: &Mark) -> Vec<Value> {
    current_transcript(sess)
        .map(|p| rows_after(&p, m))
        .unwrap_or_default()
}

/// Whether Claude Code has written its summary of the conversation since `m`.
fn compacted(sess: &Session, m: &Mark) -> bool {
    new_rows(sess, m).iter().any(|r| {
        r.get("type").and_then(Value::as_str) == Some("system")
            && r.get("subtype").and_then(Value::as_str) == Some("compact_boundary")
    })
}

/// Whether Claude Code may write no transcript row for `text`: a `!` shell
/// line, or a slash command (`/name`, `/plugin:name`), but not a path.
pub(crate) fn leaves_no_row(text: &str) -> bool {
    let first = text.split_whitespace().next().unwrap_or("");
    first.starts_with('!')
        || first.strip_prefix('/').is_some_and(|name| {
            name.starts_with(|c: char| c.is_ascii_alphabetic())
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_:".contains(c))
        })
}

/// The pure part: whether one of `rows` is the message `text`. A row counts
/// when it contains the text, since text already in the box joins it. Claude
/// Code's paste tags do not count: they may sit in the middle of a message.
fn row_is(rows: &[Value], text: &str) -> bool {
    let want = squash(&without_tags(text));
    let command = text
        .split_whitespace()
        .next()
        .filter(|w| w.starts_with('/'));
    rows.iter().any(|r| {
        let field = |k: &str| r.get(k).and_then(Value::as_str);
        let got = match field("type") {
            Some("user") => match r.pointer("/message/content") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Array(blocks)) => blocks
                    .iter()
                    .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                    .filter_map(|b| b.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => return false,
            },
            Some("queue-operation") if field("operation") == Some("enqueue") => {
                field("content").unwrap_or_default().to_string()
            }
            _ => return false,
        };
        squash(&without_tags(&got)).contains(&want)
            || command.is_some_and(|c| {
                got.split_once("<command-name>")
                    .and_then(|(_, rest)| rest.split_once("</command-name>"))
                    .is_some_and(|(name, _)| name.trim() == c)
            })
    })
}

/// How long a send waits for the agent's input box.
const BOX_WAIT: Duration = Duration::from_secs(60);
/// How long a menu must stay on the screen before a send gives up.
const MENU_WAIT: Duration = Duration::from_secs(3);
/// How long Claude Code may take to summarize an old conversation.
const SUMMARY_WAIT: Duration = Duration::from_secs(300);
/// How long a typed message may take to show in Claude's transcript.
const RECEIPT_WAIT: Duration = Duration::from_secs(15);
/// The same two for a session on a Sailbox: it may be starting, and its
/// transcript comes over the network.
const REMOTE_BOX_WAIT: Duration = Duration::from_secs(180);
const REMOTE_RECEIPT_WAIT: Duration = Duration::from_secs(45);
/// No input box for this long after a command: the command opened a panel.
const PANEL_WAIT: Duration = Duration::from_millis(1500);
/// How long Claude Code's input box must say that messages wait before that
/// alone counts: a turn's own queue row, with the text, comes sooner.
const QUEUED_WAIT: Duration = Duration::from_secs(2);
/// How long pi or Codex may take to show that it took a typed message.
const BOX_CLEAR_WAIT: Duration = Duration::from_secs(3);
/// How long a typed message may stand in the input box after the last Enter.
/// An agent that is frozen, e.g. by a slow disk, still reads the text and the
/// Enters when it goes on.
const FROZEN_WAIT: Duration = Duration::from_secs(60);
/// How long the transcript is still read after the agent's pane is gone.
const GONE_WAIT: Duration = Duration::from_secs(1);

/// Claude Code marks text as pasted when one read brings more than 800
/// characters. Typed text goes in chunks below that, with the End key
/// between them: the key splits them even when Claude Code is busy and reads
/// several at once.
const TYPED_CHUNK: usize = 400;

/// Type `message` into a session's agent and submit it, and check that the
/// agent took it. Waits for an agent that is still starting, never types
/// into a menu, and presses Enter again if the text is still in the input
/// box (an agent busy loading or treating a fast Enter as part of a paste
/// drops it).
pub fn send_to_session(name: &str, message: &Message) -> Result<(), SendError> {
    send_to_session_claimed(name, message, &AtomicU8::new(SEND_PENDING))
}

/// `send_to_session` for a reply whose send `state` Up may claim first
/// (see `claim_send`): then nothing is typed and it returns `Cancelled`.
pub fn send_to_session_claimed(
    name: &str,
    message: &Message,
    state: &AtomicU8,
) -> Result<(), SendError> {
    send_checked(name, None, message, state)
}

/// `send_to_session_claimed` to `sess`'s tmux session, refusing when its
/// pane does not run `sess`'s agent (see `pane_runs`).
pub fn send_to_session_as(
    sess: &Session,
    message: &Message,
    state: &AtomicU8,
) -> Result<(), SendError> {
    send_checked(&sess.name, Some(sess), message, state)
}

/// `saved`, the session as it is on disk, when it was renamed since `sess`
/// was read.
fn renamed_since(sess: &Session, saved: Option<Session>) -> Option<Session> {
    saved.filter(|s| s.name != sess.name)
}

/// Take the name, title, folder and branch of `saved` when `sess` was renamed
/// since it was read, and the agent's own id when `sess` has none; true when
/// it was.
pub(crate) fn take_rename(sess: &mut Session, saved: Option<Session>) -> bool {
    let Some(s) = renamed_since(sess, saved) else {
        return false;
    };
    sess.name = s.name;
    sess.title = s.title;
    sess.worktree_path = s.worktree_path;
    sess.branch = s.branch;
    if sess.external_id.is_none() {
        sess.external_id = s.external_id;
    }
    true
}

/// Resume `sess` when it is stopped, then send it `message`. A session renamed
/// since `sess` was read is followed to its new name. Orchestra does not
/// stop the session in between, but Rohan may: that stop stays. When something
/// else ended the agent before it took the message, it does both once more.
///
/// A message that a switch moved to this agent goes first.
pub fn resume_and_send(
    sess: &mut Session,
    message: &Message,
    state: &AtomicU8,
) -> Result<(), SendError> {
    // A switch that runs now holds this lock until its message is stored.
    drop(delivery_lock(&sess.name));
    crate::outbox::moved_first(sess);
    resume_and_send_only(sess, message, state)
}

/// Resume `sess` when it is stopped, then send it `message`. A session renamed
/// or switched since `sess` was read is followed. Orchestra does not stop the
/// session in between, but Rohan may: that stop stays. When something else
/// ended the agent before it took the message, it does both once more.
pub(crate) fn resume_and_send_only(
    sess: &mut Session,
    message: &Message,
    state: &AtomicU8,
) -> Result<(), SendError> {
    let name = sess.name.clone();
    logged(&name, || resume_and_send_now(sess, message, state))
}

/// `send`, with a line of its own in the delivery log unless it is part of a
/// delivery that has one.
fn logged(name: &str, send: impl FnOnce() -> Result<(), SendError>) -> Result<(), SendError> {
    let log = delivery_log::start_if_none("direct", "-", name);
    let sent = send();
    if log.is_some() {
        delivery_log::end_with(&sent);
    }
    sent
}

fn resume_and_send_now(
    sess: &mut Session,
    message: &Message,
    state: &AtomicU8,
) -> Result<(), SendError> {
    let mut _delivery = delivery_lock(&sess.name);
    // A rename holds the lock too, so the name is settled once it is ours.
    while take_rename(sess, crate::spawn::find_session(&sess.id)) {
        _delivery = delivery_lock(&sess.name);
    }
    // Its pane runs another agent when it was switched since.
    let switched =
        |s: &Session| s.backend != sess.backend || s.segments.len() != sess.segments.len();
    if let Some(now) = crate::spawn::find_session(&sess.id).filter(switched) {
        *sess = now;
    }
    delivery_log::step("lock");
    let alive = |sess: &mut Session| {
        let resumed = resume_ready(sess).map_err(SendError::NotTyped);
        delivery_log::step("alive");
        resumed
    };
    alive(sess)?;
    match send_to_session_as(sess, message, state) {
        Err(SendError::NotTyped(e)) if !agent_alive(&sess.name) => {
            // A stop by Rohan is not undone by a message that waited.
            if crate::spawn::find_session(&sess.id).is_some_and(|s| s.stopped.is_some()) {
                return Err(SendError::NotTyped(e));
            }
            alive(sess)?;
            send_to_session_as(sess, message, state)
        }
        sent => sent,
    }
}

/// `send_to_session`, for a caller that has the session. The pane of a remote
/// one may end just then, when it ran only to fetch the last files of a box
/// (`remote::upkeep`): the message then starts the session again.
pub fn send_or_resume(sess: &mut Session, message: &Message) -> Result<(), SendError> {
    let name = sess.name.clone();
    logged(&name, || match send_to_session(&name, message) {
        Err(SendError::NotTyped(_)) if sess.remote && !crate::session::tmux_alive(&name) => {
            resume_and_send(sess, message, &AtomicU8::new(SEND_PENDING))
        }
        sent => sent,
    })
}

/// What `wait_for_box` saw.
#[derive(PartialEq, Eq)]
enum Ready {
    Box,
    /// The resume menu with the summary highlighted (see `accept_summary`).
    Summary,
    /// No box, in a session orchestra does not know: typed into as it is.
    Unknown,
}

fn no_pane(name: &str) -> SendError {
    SendError::NotTyped(format!("not sent: no pane for tmux session {name}"))
}

fn no_tmux_answer() -> SendError {
    SendError::NotTyped("not sent: tmux did not answer".into())
}

fn not_taken(name: &str) -> SendError {
    SendError::Unconfirmed(format!(
        "typed into {name}, but it did not take the message; open the session and press Enter"
    ))
}

/// The agent was stopped with a message in its box, and its transcript does not
/// have it. Without an Enter the text went with the box: safe to send again.
fn stopped_while_typing(name: &str, entered: bool) -> SendError {
    if entered {
        SendError::Unconfirmed(format!(
            "{name} was stopped while it took the message; check the chat before sending it again"
        ))
    } else {
        SendError::NotTyped(format!(
            "not sent: {name} was stopped while the message was typed"
        ))
    }
}

fn no_box(name: &str) -> SendError {
    SendError::NotTyped(format!(
        "not sent: {name} shows no input box; if a panel is open there, close it with Esc and send again"
    ))
}

/// Read the screen until `name` can take text, or say why it cannot.
/// `may_accept`: the resume menu may be answered (see `accept_summary`).
fn wait_for_box(
    name: &str,
    sess: Option<&Session>,
    state: &AtomicU8,
    deadline: Instant,
    may_accept: bool,
) -> Result<Ready, SendError> {
    let backend = sess.map_or(Backend::Claude, |s| s.backend);
    let mut one_is_enough = crate::session::ready_marker(name).exists();
    let (mut boxes, mut summaries) = (0, 0);
    let mut menu_since: Option<Instant> = None;
    loop {
        if state.load(Ordering::SeqCst) == SEND_CANCELLED {
            return Err(SendError::Cancelled);
        }
        let mut screen = read_screen(&look(name)?, backend);
        if screen == Screen::SummaryMenu && !may_accept {
            screen = Screen::Menu("resume from summary?".into());
        }
        if let Screen::Offer(title) = screen {
            // Only in a session orchestra knows: others are the user's own.
            if sess.is_some() && dismiss_offer(name) {
                continue;
            }
            screen = Screen::Menu(title);
        }
        boxes = if screen == Screen::Box { boxes + 1 } else { 0 };
        summaries = if screen == Screen::SummaryMenu {
            summaries + 1
        } else {
            0
        };
        match screen {
            Screen::Box if boxes >= 2 || one_is_enough => return Ok(Ready::Box),
            Screen::SummaryMenu if summaries >= 2 => return Ok(Ready::Summary),
            Screen::NotReady if sess.is_none() => return Ok(Ready::Unknown),
            Screen::Menu(menu) => {
                if menu_since.get_or_insert_with(Instant::now).elapsed() >= MENU_WAIT {
                    return Err(SendError::NotTyped(format!(
                        "not sent: {name} is asking a question (\"{menu}\"); answer it first"
                    )));
                }
            }
            _ => menu_since = None,
        }
        one_is_enough = false;
        if Instant::now() >= deadline {
            return Err(no_box(name));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Pick the highlighted "Resume from summary" and wait until Claude Code has
/// written the summary. False when the menu was gone by then (no key sent).
fn accept_summary(name: &str, sess: &Session, state: &AtomicU8) -> Result<bool, SendError> {
    let (m, pane) = {
        let _guard = send_lock(name);
        let pane = Pane::of(name, sess.remote)?;
        if read_screen(&look(name)?, sess.backend) != Screen::SummaryMenu {
            return Ok(false);
        }
        let m = mark(sess);
        if press(&pane.target, &["Enter"]) != Typed::Yes {
            return Err(no_pane(name));
        }
        (m, pane)
    };
    let started = Instant::now();
    while started.elapsed() < SUMMARY_WAIT {
        if compacted(sess, &m) {
            return Ok(true);
        }
        if state.load(Ordering::SeqCst) == SEND_CANCELLED {
            return Err(SendError::Cancelled);
        }
        if pane.gone() {
            return Err(SendError::NotTyped(format!(
                "not sent: {name} was stopped while it prepared its summary"
            )));
        }
        look(name)?;
        std::thread::sleep(Duration::from_millis(500));
    }
    Err(SendError::NotTyped(format!(
        "not sent: {name} is still preparing its summary"
    )))
}

/// How long a plugin recommendation may take to close after Esc.
const OFFER_CLOSE_WAIT: Duration = Duration::from_secs(2);

/// Decline a plugin recommendation in `name`'s pane; true when one was open
/// and has closed. Esc means "Not now" whichever option is highlighted. Left
/// alone it closes after 30 s, but counts as ignored in ~/.claude.json, and
/// five of those turn recommendations off for every session.
pub fn dismiss_offer(name: &str) -> bool {
    let _guard = send_lock(name);
    let open = || capture_e(name).is_some_and(|s| plugin_offer(&strip_codes(&s)).is_some());
    if !open() || press(&pane_target(name), &["Escape"]) != Typed::Yes {
        return false;
    }
    let pressed = Instant::now();
    while pressed.elapsed() < OFFER_CLOSE_WAIT {
        std::thread::sleep(Duration::from_millis(100));
        if !open() {
            return true;
        }
    }
    false
}

/// Whether tmux put input into a pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Typed {
    Yes,
    /// tmux refused, or could not be started.
    No,
    /// tmux did not answer in time, and may still do it.
    Maybe,
}

/// Run a tmux command that puts input into the pane `target`. A pane left
/// scrolled up, or showing tmux's own messages, is in a tmux mode that
/// swallows typed text: leave it first, in the same call.
fn tmux_input(target: &str, command: &[&str]) -> Typed {
    // With its own target: without one tmux takes the newest session.
    let leave = format!("copy-mode -q -t {}", sq(target));
    let mut args = vec!["if-shell", "-F", "-t", target, "#{pane_in_mode}"];
    args.extend([leave.as_str(), ";"]);
    args.extend(command);
    match crate::tmux::output(args) {
        Ok(out) if out.status.success() => Typed::Yes,
        Err(e) if e.kind() == ErrorKind::TimedOut => Typed::Maybe,
        _ => Typed::No,
    }
}

/// `tmux send-keys` to the pane `target`.
fn press(target: &str, keys: &[&str]) -> Typed {
    let mut command = vec!["send-keys", "-t", target];
    command.extend(keys);
    tmux_input(target, &command)
}

/// `text` in pieces of at most `TYPED_CHUNK` characters.
fn typed_chunks(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    chars
        .chunks(TYPED_CHUNK)
        .map(|c| c.iter().collect())
        .collect()
}

/// Type `text` as it is. `after_text`: something was typed before it, so End
/// goes first (see `TYPED_CHUNK`).
fn type_text(target: &str, text: &str, after_text: bool) -> Typed {
    if after_text {
        let end = press(target, &["End"]);
        if end != Typed::Yes {
            return end;
        }
    }
    // `--`: a text may start with a dash. tmux reads a last `;` as the end
    // of its command and drops it, unless it is escaped.
    let escaped = text.strip_suffix(';').map(|t| format!("{t}\\;"));
    press(target, &["-l", "--", escaped.as_deref().unwrap_or(text)])
}

/// Paste `text` as a terminal does: `-p` sends a bracketed paste, `-r` keeps
/// line breaks as they are.
fn paste_text(target: &str, text: &str) -> Typed {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let buffer = format!("orchestra-{}-{n}", std::process::id());
    let load = ["load-buffer", "-b", &buffer, "-"];
    let loaded = crate::tmux::output_with_input(load, text.as_bytes());
    // A time-out too: nothing reaches the pane without the paste below.
    if !loaded.is_ok_and(|out| out.status.success()) {
        return Typed::No;
    }
    let paste = ["paste-buffer", "-p", "-r", "-d", "-b", &buffer];
    tmux_input(target, &[&paste[..], &["-t", target]].concat())
}

/// A line that may be the path of an image. Codex takes more forms than a
/// plain path (quoted, escaped, `file://`), so it decides; a paste that is not
/// a path stays text.
pub(crate) fn ends_in_image(line: &str) -> bool {
    let line = line.trim_end();
    let line = line.strip_suffix(['\'', '"']).unwrap_or(line);
    let lower = line.to_lowercase();
    [".png", ".jpg", ".jpeg", ".gif", ".webp"]
        .iter()
        .any(|end| lower.ends_with(end))
}

/// `text` as Codex gets it. Codex attaches an image when a paste is nothing
/// but its path, so a line that may be one (see `ends_in_image`) is a paste of
/// its own, unchanged. The space at the end of the text closes the list of
/// suggestions that a last word such as `$x` or `@file` opens: that list would
/// take the Enter. Codex removes the space.
fn codex_pastes(text: &str) -> Vec<String> {
    let mut pastes = Vec::new();
    let mut current = String::new();
    for line in text.split_inclusive('\n') {
        let content = line.strip_suffix('\n').unwrap_or(line);
        if ends_in_image(content) {
            pastes.push(std::mem::take(&mut current));
            pastes.push(content.to_string());
            current.push_str(&line[content.len()..]);
        } else {
            current.push_str(line);
        }
    }
    current.push(' ');
    pastes.push(current);
    pastes.retain(|p| !p.is_empty());
    pastes
}

/// What to put into the agent's input box, in order: each text and whether it
/// goes in as a paste. Only Claude Code tells its model what was pasted. pi
/// gets all of it typed. Codex gets all of it as pastes (see `codex_pastes`):
/// Codex 0.180.0 draws its box before it is ready and until then loses every
/// typed `?`, for 0.3 s or, when its background server has to start, over 2 s.
/// It also ignores the Enter after a long typed line.
fn pieces(backend: Backend, message: &Message) -> Vec<(String, bool)> {
    match backend {
        Backend::Claude => message
            .parts()
            .iter()
            .flat_map(|p| match p.pasted {
                true => vec![(p.text.clone(), true)],
                false => typed_chunks(&p.text)
                    .into_iter()
                    .map(|c| (c, false))
                    .collect(),
            })
            .collect(),
        Backend::Pi => vec![(message.plain(), false)],
        Backend::Codex => codex_pastes(&message.plain())
            .into_iter()
            .map(|t| (t, true))
            .collect(),
    }
}

/// Put `message` into the agent's input box, without Enter (see `pieces`).
fn type_message(
    name: &str,
    pane: &Pane,
    backend: Backend,
    message: &Message,
) -> Result<(), SendError> {
    for (i, (text, pasted)) in pieces(backend, message).iter().enumerate() {
        let typed = if *pasted {
            paste_text(&pane.target, text)
        } else {
            type_text(&pane.target, text, i > 0)
        };
        match typed {
            Typed::Yes => {}
            Typed::Maybe => {
                return Err(SendError::Unconfirmed(format!(
                    "tmux did not answer while the message was typed into {name}; check its input box before sending it again"
                )))
            }
            Typed::No if i == 0 => {
                return Err(SendError::NotTyped(format!("could not type into {name}")))
            }
            Typed::No => {
                return Err(SendError::Unconfirmed(format!(
                    "only part of the message was typed into {name}; open the session and check its input box"
                )))
            }
        }
    }
    Ok(())
}

/// Whether `text` stands in the input box of the pane `target` and Enter is
/// safe to press. A screen without a box is neither sent nor unsent: no more
/// Enter, the receipt decides. The same for one that may ask something.
fn unsent(target: &str, text: &str) -> bool {
    capture_at(target)
        .is_some_and(|screen| still_in_box(&screen, text) == Some(true) && !may_hold_menu(&screen))
}

/// How long to try to clear a shell command from the input box.
const SHELL_MODE_WAIT: Duration = Duration::from_secs(3);

/// Clears Claude Code's input box on `screen_e` (`capture_e`) when it is in
/// shell mode, where a message would run as a command: Claude Code puts a `!`
/// command back there when it is interrupted. Returns the screen to type on.
/// The caller holds the send lock.
fn leave_shell_mode(name: &str, target: &str, screen_e: String) -> Result<String, SendError> {
    if !in_shell_mode(&screen_e) {
        return Ok(screen_e);
    }
    let end = Instant::now() + SHELL_MODE_WAIT;
    while Instant::now() < end {
        // C-u clears one line, BSpace the line break before it. In an empty
        // box BSpace ends shell mode.
        for key in ["C-u", "BSpace"] {
            if press(target, &[key]) != Typed::Yes {
                return Err(SendError::NotTyped(format!("could not type into {name}")));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(50));
        let screen = capture_e_at(target).unwrap_or_default();
        if !in_shell_mode(&screen) && read_screen(&screen, Backend::Claude) == Screen::Box {
            return Ok(screen);
        }
    }
    Err(SendError::NotTyped(format!(
        "not sent: a shell command stands in {name}'s input box; clear it there"
    )))
}

/// Type `message` and press Enter until the box no longer holds it, at most
/// five times. The box may still hold it then: the caller finds out whether
/// the agent took it. The caller holds the send lock and has claimed the send.
/// `before`: the screen with the input box (`capture_e`) just before; as long
/// as it stays the same, the agent has not read the text. Returns how many
/// Enters were pressed: after none, the text still waits in the box.
fn type_and_enter(
    name: &str,
    pane: &Pane,
    backend: Backend,
    message: &Message,
    state: &AtomicU8,
    before: Option<&str>,
) -> Result<u32, SendError> {
    let typed = type_message(name, pane, backend, message);
    let typed_at = Instant::now();
    delivery_log::step("type");
    if let Err(e) = typed {
        if matches!(e, SendError::NotTyped(_)) {
            // Nothing was typed: another try may claim it again.
            state.store(SEND_PENDING, Ordering::SeqCst);
        }
        return Err(e);
    }
    // A short pause so the agent's input box has taken the paste before Enter
    // arrives.
    let pause = Duration::from_millis(300);
    std::thread::sleep(pause);
    let (drawn, screen) = wait_until_drawn(&pane.target, before, typed_at);
    if drawn != Drawn::AtOnce {
        delivery_log::step("drawn");
    }
    let screen = match drawn {
        Drawn::AtOnce => screen,
        // A question may have opened during the wait.
        Drawn::Later => {
            std::thread::sleep(pause);
            capture_e_at(&pane.target)
        }
        Drawn::Never => {
            delivery_log::note("enters", 0);
            return Err(not_taken(name));
        }
    };
    let text = message.plain();
    let enters = match may_enter(drawn, screen.as_deref(), &text, backend) {
        true => press_enter(&pane.target, &text),
        false => 0,
    };
    delivery_log::note("enters", enters);
    delivery_log::step("enter");
    Ok(enters)
}

/// Whether the first Enter after typing `text` is safe on `screen_e`
/// (`capture_e`): never on one that could not be read or that asks something.
fn may_enter(drawn: Drawn, screen_e: Option<&str>, text: &str, backend: Backend) -> bool {
    let Some(screen_e) = screen_e else {
        return false;
    };
    let screen = without_typed(&strip_codes(screen_e), text, backend);
    match drawn {
        // Not `may_hold_menu`: the list under a typed `/command` may match it.
        Drawn::AtOnce => !matches!(
            read_screen(&screen, backend),
            Screen::Menu(_) | Screen::SummaryMenu | Screen::Offer(_)
        ),
        Drawn::Later => !may_hold_menu(&screen),
        Drawn::Never => false,
    }
}

/// `screen` with an empty input box where it holds the typed `text`: a message
/// such as "1. yes" would look like a menu there. pi draws its questions
/// between two rules too, so there only the message and nothing else counts.
fn without_typed(screen: &str, text: &str, backend: Backend) -> String {
    let lines: Vec<&str> = screen.lines().collect();
    let rules: Vec<usize> = (0..lines.len()).filter(|i| is_rule(lines[*i])).collect();
    let [.., a, b] = rules[..] else {
        return screen.into();
    };
    let input = lines[a + 1..b].join("\n");
    let typed = match backend {
        Backend::Pi => squash(&input) == squash(text),
        _ => input.trim_start().starts_with(['❯', '>', '!']) && box_holds(&input, text),
    };
    if !typed {
        return screen.into();
    }
    [&lines[..=a], &["❯ "], &lines[b..]].concat().join("\n")
}

/// When the agent's screen changed after a message was typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Drawn {
    /// At the first look, or it is not known.
    AtOnce,
    /// At a later look.
    Later,
    /// Not within `FROZEN_WAIT`.
    Never,
}

/// Wait while the pane `target` still shows exactly the screen `before`: its
/// agent, e.g. one frozen by a slow disk, has not read anything yet. Text and
/// Enter would then arrive in one read, which an agent may take as a paste.
/// Also the last screen (`capture_e`); None when it could not be read, which
/// ends the wait.
fn wait_until_drawn(
    target: &str,
    before: Option<&str>,
    typed_at: Instant,
) -> (Drawn, Option<String>) {
    let mut drawn = Drawn::AtOnce;
    loop {
        let screen = capture_e_at(target);
        // The whole screen: the box may show the text in another form.
        if screen.is_none() || screen.as_deref() != before {
            return (drawn, screen);
        }
        if typed_at.elapsed() >= FROZEN_WAIT {
            return (Drawn::Never, screen);
        }
        drawn = Drawn::Later;
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The Enters of `type_and_enter`, the first one at once; how many were
/// pressed.
fn press_enter(target: &str, text: &str) -> u32 {
    for attempt in 0..5 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(700));
            // A question may have opened during the pause.
            if !unsent(target, text) {
                return attempt;
            }
        }
        if press(target, &["Enter"]) == Typed::No {
            return attempt;
        }
        std::thread::sleep(Duration::from_millis(400));
        if !unsent(target, text) {
            return attempt + 1;
        }
    }
    5
}

/// The send behind `send_to_session_claimed`; with `expect`, it also checks
/// that the pane runs that session's agent.
fn send_checked(
    name: &str,
    expect: Option<&Session>,
    message: &Message,
    state: &AtomicU8,
) -> Result<(), SendError> {
    logged(name, || send_checked_now(name, expect, message, state))
}

fn send_checked_now(
    name: &str,
    expect: Option<&Session>,
    message: &Message,
    state: &AtomicU8,
) -> Result<(), SendError> {
    let text = message.plain();
    let text = text.as_str();
    let _delivery = delivery_lock(name);
    let sess = expect
        .map(Session::clone_for_read)
        .or_else(|| crate::spawn::find_session(name));
    let sess = sess.as_ref();
    let backend = sess.map_or(Backend::Claude, |s| s.backend);
    if sess.is_none() {
        wait_until_ready(name);
    }
    let (box_wait, receipt_wait) = if sess.is_some_and(|s| s.remote) {
        (REMOTE_BOX_WAIT, REMOTE_RECEIPT_WAIT)
    } else {
        (BOX_WAIT, RECEIPT_WAIT)
    };
    if let Some(s) = sess.filter(|s| s.remote) {
        crate::remote::send_images(s, text);
        let woken = crate::remote::wake(s);
        delivery_log::step("wake");
        woken.map_err(|e| SendError::NotTyped(did_not_wake(e)))?;
    }
    let mut deadline = Instant::now() + box_wait;
    let mut accepted = false;
    let (m, ready, entered, pane) = loop {
        let ready = wait_for_box(name, sess, state, deadline, sess.is_some() && !accepted);
        delivery_log::step("box");
        let ready = ready?;
        if let (Ready::Summary, Some(s)) = (&ready, sess) {
            let summary = accept_summary(name, s, state);
            delivery_log::step("summary");
            if summary? {
                accepted = true;
                deadline = Instant::now() + box_wait;
            }
            continue;
        }
        let guard = send_lock(name);
        // Before the look at it: a pane replaced in between refuses the text.
        let pane = Pane::of(name, sess.is_some_and(|s| s.remote))?;
        let takes = takes_text(name, expect, sess.is_some(), backend);
        delivery_log::step("guard");
        let Some(shown) = takes? else {
            drop(guard);
            if Instant::now() >= deadline {
                return Err(no_box(name));
            }
            std::thread::sleep(Duration::from_millis(500));
            continue;
        };
        let shown = match shown {
            Shown::Box(screen) if backend == Backend::Claude => {
                Shown::Box(leave_shell_mode(name, &pane.target, screen)?)
            }
            shown => shown,
        };
        if !claim_send(state, SEND_TYPING) {
            return Err(SendError::Cancelled);
        }
        let m = sess.map(mark);
        let before = match &shown {
            Shown::Box(screen) => Some(screen.as_str()),
            Shown::Unknown => None,
        };
        let enters = match type_and_enter(name, &pane, backend, message, state, before) {
            // Typed at most in part, without Enter, into a pane that is gone:
            // the transcript decides.
            Err(SendError::Unconfirmed(_))
                if sess.is_some() && backend == Backend::Claude && pane.gone() =>
            {
                0
            }
            sent => sent?,
        };
        break (m, ready, enters > 0, pane);
    };
    let taken = match (sess, &m, backend) {
        (Some(s), Some(m), Backend::Claude) => {
            wait_for_receipt(name, &pane, s, m, text, entered, receipt_wait).map(|receipt| {
                if receipt == Receipt::Queued {
                    crate::outbox::keep_typed(s, m.clone(), message);
                }
            })
        }
        // Not an agent orchestra can read: only its box can tell.
        _ if ready == Ready::Unknown => match !entered || unsent(&pane.target, text) {
            true => Err(not_taken(name)),
            false => Ok(()),
        },
        (Some(s), Some(m), _) if !leaves_no_row(text) => {
            let taken = wait_for_empty_box(name, &pane, backend, text);
            if taken.is_ok() && !crate::outbox::has_taken(s, m, text) {
                crate::outbox::keep_typed(s, m.clone(), message);
            }
            taken
        }
        _ => wait_for_empty_box(name, &pane, backend, text),
    };
    delivery_log::step("receipt");
    if matches!(taken, Err(SendError::NotTyped(_))) {
        // Nothing reached the agent: another try may claim it again.
        state.store(SEND_PENDING, Ordering::SeqCst);
    }
    taken
}

/// What a pane that takes text shows.
enum Shown {
    /// The input box, on this screen (`capture_e`).
    Box(String),
    /// No box, in a session orchestra does not know.
    Unknown,
}

/// Just before typing, under the send lock: what `name` shows, or None when
/// it does not take text any more. An error when its pane does not run
/// `expect`'s agent. `known`: orchestra has a session of this name.
fn takes_text(
    name: &str,
    expect: Option<&Session>,
    known: bool,
    backend: Backend,
) -> Result<Option<Shown>, SendError> {
    if let Some(s) = expect {
        let reply = pane_reply(name).ok_or_else(no_tmux_answer)?;
        let procs = procs_from_reply(&reply).ok_or_else(|| no_pane(name))?;
        pane_runs(s, &procs).map_err(|e| SendError::NotTyped(format!("not sent: {e}")))?;
    }
    let screen = look(name)?;
    Ok(match read_screen(&screen, backend) {
        Screen::Box => Some(Shown::Box(screen)),
        Screen::NotReady if !known => Some(Shown::Unknown),
        _ => None,
    })
}

/// Why a send stopped waiting for the agent to take the typed text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GaveUp {
    /// The text still stands in the input box.
    InBox,
    /// The text left the box, but nothing shows that the agent took it.
    NoReceipt,
}

impl GaveUp {
    fn error(self, name: &str) -> SendError {
        match self {
            Self::InBox => not_taken(name),
            Self::NoReceipt => SendError::Unconfirmed(format!(
                "typed into {name}, but it is not in its conversation; check the chat before sending it again"
            )),
        }
    }
}

/// Whether to stop waiting for the agent to take the typed text. `in_box`:
/// the box holds it now; `since_in_box`: since it was last seen there.
fn gave_up(
    in_box: bool,
    since_typed: Duration,
    since_in_box: Duration,
    receipt_wait: Duration,
) -> Option<GaveUp> {
    if in_box {
        return (since_typed >= FROZEN_WAIT).then_some(GaveUp::InBox);
    }
    (since_typed.min(since_in_box) >= receipt_wait).then_some(GaveUp::NoReceipt)
}

/// The typed text in the input box, as the screens read since the last Enter
/// show it.
struct TypedText {
    typed_at: Instant,
    in_box: bool,
    last_in_box: Instant,
}

impl TypedText {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            typed_at: now,
            in_box: false,
            last_in_box: now,
        }
    }

    /// A screen was read. `in_box` is false too when it could not tell.
    fn seen(&mut self, in_box: bool) {
        self.in_box = in_box;
        if in_box {
            self.last_in_box = Instant::now();
        }
    }

    fn gave_up(&self, receipt_wait: Duration) -> Option<GaveUp> {
        gave_up(
            self.in_box,
            self.typed_at.elapsed(),
            self.last_in_box.elapsed(),
            receipt_wait,
        )
    }
}

/// How Claude Code took a typed message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Receipt {
    /// Its transcript has the text, or it was a command.
    Taken,
    /// It waits in the queue, and the transcript does not have its text.
    Queued,
}

/// Wait until the transcript of `sess` holds `text`, written after `m`, or
/// Claude Code says that the message waits in its queue.
/// Presses no key: a question may have opened. Unless Enter was pressed
/// (`entered`), only the transcript counts: a screen without the text may be
/// that question, not a command that ran. Once `pane` is gone it waits only
/// `GONE_WAIT`.
fn wait_for_receipt(
    name: &str,
    pane: &Pane,
    sess: &Session,
    m: &Mark,
    text: &str,
    entered: bool,
    receipt_wait: Duration,
) -> Result<Receipt, SendError> {
    let no_receipt = entered && leaves_no_row(text);
    let mut typed = TypedText::new();
    let mut read_at: Option<Instant> = None;
    let mut covered_since: Option<Instant> = None;
    let mut gone_since: Option<Instant> = None;
    let (mut left_box, mut says_queued) = (false, false);
    loop {
        // The screen first: reading it can take long, and the transcript has
        // the last word.
        if no_receipt || read_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
            read_at = Some(Instant::now());
            if gone_since.is_none() && pane.gone() {
                gone_since = Some(Instant::now());
            }
            let screen = capture_at(&pane.target);
            let seen = screen.as_ref().map(|s| still_in_box(s, text));
            typed.seen(seen == Some(Some(true)));
            left_box = seen == Some(Some(false));
            says_queued = screen.is_some_and(|s| shows_claude_queue(&s));
            match seen.filter(|_| no_receipt) {
                Some(Some(false)) => return Ok(Receipt::Taken),
                // A panel the command opened covers the box.
                Some(None) => {
                    if covered_since.get_or_insert_with(Instant::now).elapsed() >= PANEL_WAIT {
                        return Ok(Receipt::Taken);
                    }
                }
                Some(Some(true)) | None => covered_since = None,
            }
        }
        let rows = new_rows(sess, m);
        if row_is(&rows, text) {
            return Ok(Receipt::Taken);
        }
        let without_text = rows.iter().any(history::queued_without_text);
        let says_so = says_queued && typed.typed_at.elapsed() >= QUEUED_WAIT;
        if entered && left_box && (without_text || says_so) {
            return Ok(Receipt::Queued);
        }
        if gone_since.is_some_and(|t| t.elapsed() >= GONE_WAIT) {
            return Err(stopped_while_typing(name, entered));
        }
        if let Some(why) = typed.gave_up(receipt_wait) {
            return Err(why.error(name));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Wait until the input box of pi or Codex no longer holds `text`. Presses no
/// key: a question may have opened.
fn wait_for_empty_box(
    name: &str,
    pane: &Pane,
    backend: Backend,
    text: &str,
) -> Result<(), SendError> {
    let mut typed = TypedText::new();
    loop {
        let screen = capture_e_at(&pane.target);
        // Neither pi nor Codex has a receipt to check.
        if screen.is_none() && pane.gone() {
            return Err(stopped_while_typing(name, true));
        }
        let taken = screen.as_ref().is_some_and(|screen| {
            read_screen(screen, backend) == Screen::Box
                && !box_holds(&box_text(screen, backend), text)
        });
        if taken {
            return Ok(());
        }
        typed.seen(screen.is_some_and(|s| still_in_box(&strip_codes(&s), text) == Some(true)));
        if let Some(why) = typed.gave_up(BOX_CLEAR_WAIT) {
            return Err(why.error(name));
        }
        std::thread::sleep(Duration::from_millis(400));
    }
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
    /// The agent's own process: the first one below the pane's for which
    /// `is_agent` holds.
    pub agent: Option<u32>,
}

/// The pane fields of `pane_reply`'s display-message line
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

/// tmux's `display-message` reply for session `name`'s pane (the line
/// `parse_pane_line` reads); empty when no session has that exact name,
/// None when tmux could not be run or did not answer.
fn pane_reply(name: &str) -> Option<String> {
    let out = crate::tmux::output([
        "display-message",
        "-p",
        "-t",
        &format!("={name}:"),
        "#{pane_pid} #{pane_dead} #{session_created} #{session_id}",
    ])
    .ok()?;
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The process of session `name`'s pane.
pub(crate) fn pane_pid(name: &str) -> Option<u32> {
    parse_pane_line(&pane_reply(name)?).map(|(pid, ..)| pid)
}

/// `PaneProcs` from a `pane_reply` line and /proc; None without a pane pid.
pub(crate) fn procs_from_reply(reply: &str) -> Option<PaneProcs> {
    let (pid, dead, created, session_id) = parse_pane_line(reply)?;
    let mut procs = PaneProcs {
        cwd: std::fs::read_link(format!("/proc/{pid}/cwd")).ok(),
        argv: Vec::new(),
        dead,
        pane_read: false,
        created,
        session_id,
        agent: None,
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
            } else if procs.agent.is_none() && is_agent(&args) {
                procs.agent = Some(p);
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

/// Commands the tmux wrapper (see `session::spawn`) runs itself; any other
/// process under the pane is the agent, except orchestra running one of
/// `WRAPPER_COMMANDS`.
pub(crate) const WRAPPER_PROCS: &[&str] = &[
    "bash", "sh", "sleep", "seq", "date", "tmux", "grep", "touch", "cat",
];

/// Subcommands of orchestra that the wrapper runs as helpers. The others
/// it runs (`claude-open`, …) become the agent.
const WRAPPER_COMMANDS: &[&str] = &["agent-env", "unstarted", "forget-prompt"];

/// Seconds after its tmux session is created that a session counts as
/// running its agent even when none shows yet (two resumes at once must
/// not kill each other's fresh session).
pub const AGENT_START_SECS: u64 = 10;

/// Whether the pane in `procs` runs an agent: the pane is not dead and a
/// process below the pane's own (the wrapper) is not a wrapper helper: one
/// of `WRAPPER_PROCS`, or orchestra running one of `WRAPPER_COMMANDS`.
/// For a remote session the pane's own process is the link.
pub fn runs_agent(procs: &PaneProcs) -> bool {
    if !procs.dead && procs.pane_read && procs.argv.first().is_some_and(|a| is_link(a, None)) {
        return true;
    }
    !procs.dead && procs.argv.iter().skip(1).any(|argv| is_agent(argv))
}

/// Whether a process below the pane's own is the agent, or was started by it:
/// not a wrapper helper.
fn is_agent(argv: &[String]) -> bool {
    argv.first()
        .and_then(|a0| Path::new(a0).file_name())
        .and_then(|f| f.to_str())
        .is_some_and(|name| {
            let helper = name == "orchestra"
                && argv
                    .get(1)
                    .is_some_and(|c| WRAPPER_COMMANDS.contains(&c.as_str()));
            !helper && !WRAPPER_PROCS.contains(&name)
        })
}

/// The agent's process in tmux session `name` as `<pid> <start>`
/// (`session::pid_start`); empty when it is not known.
pub(crate) fn agent_process(name: &str) -> String {
    pane_reply(name)
        .and_then(|r| procs_from_reply(&r))
        .and_then(|p| p.agent)
        .and_then(|pid| Some(format!("{pid} {}", session::pid_start(pid)?)))
        .unwrap_or_default()
}

/// Stop the agent of `sess`: its tmux session, and what Codex's own daemon
/// would go on with. True when the tmux session was there.
pub fn end_agent(sess: &Session) -> bool {
    let killed = session::kill_tmux(&sess.name);
    crate::codex_server::end_session(sess);
    killed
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
    let killed = crate::tmux::cmd(["kill-session", "-t", &id])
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
pub(crate) fn proc_children_by_parent() -> std::collections::HashMap<u32, Vec<u32>> {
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

/// Whether `argv` is `orchestra remote-link <id>`, of this session if one is
/// given.
fn is_link(argv: &[String], id: Option<&str>) -> bool {
    argv.get(1).is_some_and(|a| a == "remote-link")
        && id.is_none_or(|id| argv.get(2).is_some_and(|a| a == id))
}

/// Whether the pane described by `procs` runs `sess`'s agent. Remote
/// sessions: their link. Claude
/// sessions: a `claude` process (argv[0]'s file name) or a process with a
/// `claude-open` or `claude-new` argument names the session's id (or an id it had before
/// Claude Code moved it: `former_ids`) right after `--resume`,
/// `--session-id` or `claude-open`, or names at least its first 8
/// characters right after `attach` (`claude attach <a>`). Other arguments,
/// such as a prompt that mentions an id, do not count. pi and Codex
/// sessions: the pane's working directory is the session's directory.
pub fn pane_runs(sess: &Session, procs: &PaneProcs) -> Result<(), String> {
    if sess.remote {
        if procs.argv.iter().any(|a| is_link(a, Some(&sess.id))) {
            return Ok(());
        }
        return Err(format!(
            "tmux session {} does not run the link to the Sailbox of '{}'",
            sess.name,
            sess.display_title()
        ));
    }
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
                }) || argv.iter().any(|a| a == "claude-open" || a == "claude-new");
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
    pub texts: Vec<Message>,
    pub count: usize,
    pub error: Option<String>,
}

/// A message read off the screen, which wraps it: one space between words.
fn from_screen(text: &str) -> Message {
    Message::typed(&crate::app::flat(text))
}

/// Take the messages queued for a working agent back out of its queue,
/// oldest first, leaving its input box empty and the turn running.
/// Claude Code: Up; pi: Alt+Up; Codex: Shift+← once per message. The
/// agent's box is then cleared with Ctrl+U and Backspace (never Esc,
/// which interrupts). Nothing in `texts` when nothing is queued any more.
pub fn pull_queued(name: &str, backend: Backend, transcript: Option<&Path>) -> Pulled {
    let mut out = Pulled::default();
    if let Err(e) = crate::remote::wake_named(name) {
        out.error = Some(e);
        return out;
    }
    let _guard = send_lock(name);
    if let Err(e) = pull_queued_into(name, backend, transcript, &mut out) {
        out.error = Some(e);
    }
    crate::outbox::taken_back(name, &out.texts);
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
        let ok = crate::tmux::cmd(["send-keys", "-t", &pane_target(name), k])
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
            // The exact texts, from the outbox and the transcript: the screen
            // shows only what fits, wrapped, with pastes collapsed.
            let kept = crate::outbox::queued_messages(name);
            let logged = transcript.map(history::claude_pending).unwrap_or_default();
            let pending: Vec<String> = kept
                .iter()
                .map(Message::plain)
                .chain(logged.iter().cloned())
                .collect();
            if pending.is_empty() {
                return Ok(());
            }
            key("Up")?;
            let text = wait_box()?;
            let mut popped = false;
            for _ in 0..transcript.map_or(0, |_| 20) {
                if transcript
                    .and_then(history::claude_last_queue_op)
                    .as_deref()
                    == Some("popAll")
                {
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
                out.texts = kept;
                out.texts
                    .extend(logged.iter().map(|t| Message::from_transcript(t)));
            } else {
                // Up recalled something else (or the queue went in): keep
                // what came back rather than delete it.
                out.texts.push(from_screen(&text));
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
            out.texts.push(from_screen(&text));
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
                out.texts.insert(0, from_screen(&t));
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
    let _ = crate::tmux::cmd(["kill-session", "-t", &loop_tmux_target(session)])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let bin = sq(&crate::session::orchestra_bin());
    // Runs inside the tmux server, so bare tmux reaches that same server.
    // Without the session id, so `send` does not take the loop for an agent.
    let script = format!(
        "while tmux has-session -t {s} 2>/dev/null; do sleep {secs}; \
         {bin} tmux-idle {s} && env -u CLAUDE_CODE_SESSION_ID {bin} send {s} {p}; done",
        s = sq(session),
        p = sq(prompt),
    );
    let ok = crate::tmux::cmd(["new-session", "-d", "-s", &runner, "bash", "-c", &script])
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
    crate::tmux::cmd(["kill-session", "-t", &loop_tmux_target(session)])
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
/// own default, else the first of `loaded`, the models pi listed so far
/// (provider, id, context). Never runs pi.
pub fn side_model(
    configured: Option<String>,
    loaded: &[(String, String, String)],
) -> Option<String> {
    configured
        .or_else(pi_settings_default)
        .or_else(|| loaded.first().map(|(p, m, _)| format!("{p}/{m}")))
}

/// The model pi's own settings name, as `provider/id`.
pub(crate) fn pi_settings_default() -> Option<String> {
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
                // A question that starts with a dash is not an option.
                "--",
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

/// How long a program may take to print its version.
const VERSION_WAIT: Duration = Duration::from_secs(3);
/// How long `gh` may take to file an issue.
const FILE_WAIT: Duration = Duration::from_secs(60);

fn version_of(cmd: &str, args: &[&str], limit: Duration) -> String {
    let out = match proc::output_within(Command::new(cmd).args(args), limit) {
        Ok(out) => out,
        Err(e) if e.kind() == ErrorKind::NotFound => return "not installed".into(),
        Err(_) => return "unknown".into(),
    };
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    text.lines()
        .find(|l| !l.contains("WARNING") && !l.trim().is_empty())
        .map_or_else(|| "unknown".into(), |l| l.trim().to_string())
}

/// The version lines of an issue. The programs run at the same time.
fn versions() -> String {
    let programs = [
        ("pi", "--version"),
        ("claude", "--version"),
        ("codex", "--version"),
        ("tmux", "-V"),
    ];
    std::thread::scope(|s| {
        programs
            .map(|(cmd, arg)| (cmd, s.spawn(move || version_of(cmd, &[arg], VERSION_WAIT))))
            .into_iter()
            .map(|(cmd, t)| {
                let version = t.join().unwrap_or_else(|_| "unknown".into());
                format!("- {cmd}: {version}\n")
            })
            .collect()
    })
}

/// An /issue draft. The versions are read on a thread: an agent's CLI can hang.
#[derive(Debug, Clone)]
pub struct BugDraft {
    pub title: String,
    description: String,
    /// The "Selected session" line, or empty.
    session: String,
    versions: Arc<OnceLock<String>>,
}

impl BugDraft {
    /// The draft for `/issue <description>`. Contains no paths under $HOME
    /// beyond the repo name and no environment values. Runs no program.
    pub fn new(description: &str, selected: Option<&Session>) -> Self {
        let description = description.trim();
        let title = description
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
        Self {
            title,
            description: description.to_string(),
            session,
            versions: Arc::default(),
        }
    }

    /// Read the versions on a thread; `body` shows them when they are known.
    pub fn read_versions(&self) {
        let cell = self.versions.clone();
        std::thread::spawn(move || {
            cell.get_or_init(versions);
        });
    }

    /// The issue's text as far as it is known. Never waits.
    pub fn body(&self) -> String {
        let versions = self.versions.get().map_or(
            "- pi: checking…\n- claude: checking…\n- codex: checking…\n- tmux: checking…\n",
            String::as_str,
        );
        format!(
            "{}\n\n## Environment\n\n- orchestra {}\n- {}\n{versions}{}\n_Filed from orchestra with /issue._\n",
            self.description,
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            self.session,
        )
    }

    /// The issue's text with the versions. Waits for them: call it off the
    /// UI thread.
    pub fn full_body(&self) -> String {
        self.versions.get_or_init(versions);
        self.body()
    }
}

/// Where the text of a new issue is kept until it is filed.
pub fn issue_file() -> PathBuf {
    paths::state_dir()
        .join("tmp")
        .join(format!("bug-{}.md", uuid::Uuid::new_v4().simple()))
}

/// Write an issue's text to `file`. A failed write leaves the text that was
/// there before.
pub fn write_issue(file: &Path, body: &str) -> Result<(), String> {
    let new = file.with_extension("new");
    let written = file
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(&new, body))
        .and_then(|()| std::fs::rename(&new, file));
    written.map_err(|e| {
        let _ = std::fs::remove_file(&new);
        e.to_string()
    })
}

/// The status line for an issue that was not filed. The path comes first:
/// the line is cut at its end, and the path is the way back to the text.
pub fn not_filed(file: &Path, error: &str) -> String {
    let error = error.lines().find(|l| !l.trim().is_empty());
    format!(
        "not filed, text kept in {}: {}",
        crate::app::tilde(file),
        error.unwrap_or("no reason given").trim()
    )
}

/// The status line when gh hung: the issue may be on GitHub.
pub fn no_answer(file: &Path) -> String {
    format!(
        "no answer from gh in {} s, text kept in {}; check GitHub before filing again",
        FILE_WAIT.as_secs(),
        crate::app::tilde(file)
    )
}

/// File the issue in `file` with gh. Returns its URL, or a status line. The
/// file goes away only when the issue is filed. Blocking; run it off the UI
/// thread.
pub fn file_bug(title: &str, file: &Path) -> Result<String, String> {
    let mut cmd = Command::new("gh");
    cmd.args([
        "issue",
        "create",
        "-R",
        BUG_REPO,
        "--title",
        title,
        "--body-file",
    ])
    .arg(file);
    match proc::output_within(&mut cmd, FILE_WAIT) {
        Ok(out) if out.status.success() => {
            let _ = std::fs::remove_file(file);
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
        }
        Ok(out) => Err(not_filed(file, &String::from_utf8_lossy(&out.stderr))),
        Err(e) if e.kind() == ErrorKind::TimedOut => Err(no_answer(file)),
        Err(e) => Err(not_filed(file, &format!("gh: {e}"))),
    }
}

#[cfg(test)]
mod tests {
    const PI_EDITOR: &str = " Restored 2 queued messages to editor\n── ⠏ Working ──────────────────────────────────────────\npi one\npi two\n───────────────────────────────────────────────────────\n/tmp/cc\n0.2%/1.0M (auto)                        zai-org/GLM-5.3\n";
    const CODEX_COMPOSER: &str = "\x1b[1m›\x1b[0m tab three is a longer line that should wrap\n  on\n  \x1b[38;2;246;226;183mGPT-6-Astra high\x1b[39m · /tmp/cc\n  \x1b[1mtab\x1b[0m to queue message\n";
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
            agent: None,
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
    fn runs_agent_ignores_orchestras_own_helpers() {
        for command in ["agent-env", "unstarted", "forget-prompt"] {
            assert!(
                !runs_agent(&procs(&[
                    &["bash", "-c", "…"],
                    &["/root/.orchestra/bin/orchestra", command, "x"]
                ])),
                "{command}"
            );
        }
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
    fn exit_reason_is_the_agents_last_line() {
        let wrapper = "[orchestra] The agent exited right after starting. Retrying in 30s";
        let screen = format!("starting\nError: cannot run claude\n\n{wrapper}\n\n");
        assert_eq!(exit_reason(&screen), "Error: cannot run claude");
        assert_eq!(exit_reason(wrapper), "it printed nothing");
        assert_eq!(exit_reason(""), "it printed nothing");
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
    fn pane_runs_claude_by_claude_new() {
        let s = claude_sess();
        let runs = |id: &str| {
            let bin = "/root/.orchestra/bin/orchestra";
            pane_runs(&s, &procs(&[&[bin, "claude-new", "--session-id", id]]))
        };
        assert_eq!(runs(&s.id), Ok(()));
        assert!(runs("76569aae-ad9e-47fd-af04-119508e6c427").is_err());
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
            agent: None,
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
    fn codex_gets_everything_pasted() {
        let message = Message::from_parts([("why? ".into(), false), ("a\nb?".into(), true)]);
        let whole = "why? a\nb?".to_string();
        assert_eq!(
            pieces(Backend::Codex, &message),
            [("why? a\nb? ".to_string(), true)]
        );
        assert_eq!(pieces(Backend::Pi, &message), [(whole, false)]);
        assert_eq!(
            pieces(Backend::Claude, &message),
            [("why? ".to_string(), false), ("a\nb?".to_string(), true)]
        );
    }

    #[test]
    fn an_image_path_is_a_paste_of_its_own() {
        let cases: [(&str, &[&str]); 13] = [
            ("why?", &["why? "]),
            ("a\nb", &["a\nb "]),
            ("/w/x.png", &["/w/x.png", " "]),
            ("see?\n/w/x.PNG", &["see?\n", "/w/x.PNG", " "]),
            (
                "/w/x.png\n/w/y.jpg\nend",
                &["/w/x.png", "\n", "/w/y.jpg", "\nend "],
            ),
            ("see /w/x.png", &["see /w/x.png", " "]),
            ("/w/a b.png", &["/w/a b.png", " "]),
            ("see\n  /w/x.png", &["see\n", "  /w/x.png", " "]),
            ("see\n/w/x.png ", &["see\n", "/w/x.png ", " "]),
            ("see\n/w/a\\ b.png", &["see\n", "/w/a\\ b.png", " "]),
            ("see\n'/w/a b.png'", &["see\n", "'/w/a b.png'", " "]),
            ("see\nfile:///w/x.png", &["see\n", "file:///w/x.png", " "]),
            ("x.png is old", &["x.png is old "]),
        ];
        for (text, pastes) in cases {
            assert_eq!(codex_pastes(text), pastes, "{text:?}");
        }
    }

    #[test]
    fn box_holds_knows_a_folded_paste() {
        let text = "some long text";
        assert!(box_holds("[Pasted text #1 +20 lines]", text));
        assert!(box_holds("[Pasted Content 1650 chars]", text));
        assert!(!box_holds("Ask Codex to do anything", text));
    }

    #[test]
    fn detects_text_left_in_the_input_box() {
        assert_eq!(still_in_box(SENT, "what are these templates?"), Some(false));
        assert_eq!(still_in_box(STUCK, "what are these templates?"), Some(true));
        assert_eq!(
            still_in_box(WRAPPED, "drop doc, keep approve and feedback please"),
            Some(true)
        );
        assert_eq!(
            still_in_box(
                "no box at all\nwhat are these templates?",
                "what are these templates?"
            ),
            None
        );
        assert_eq!(still_in_box("──────────────────────────────\n❯ [Pasted text #1 +12 lines]\n──────────────────────────────\n", "x"), Some(true));
    }

    #[test]
    fn still_in_box_reads_a_box_taller_than_the_screen() {
        let tall = "of a long text\n  that ends here, at last\n──────────────────────────────\n  ⏵⏵ auto mode on\n";
        assert_eq!(
            still_in_box(tall, "start of a long text that ends here, at last"),
            Some(true)
        );
        assert_eq!(still_in_box(SENT, "that ends here, at last"), Some(false));
        assert_eq!(still_in_box("that ends here, at last", "at last"), None);
    }

    #[test]
    fn a_box_in_shell_mode() {
        let rule = "─".repeat(30);
        let is = |input: &str| {
            in_shell_mode(&format!(
                "! ls\n  ⎿  a\n{rule}\n{input}\n{rule}\n  ⏵⏵ auto mode on\n"
            ))
        };
        for input in [
            "!\u{a0} ./login.sh 43",
            "\x1b[38;5;211m!\u{a0} \x1b[39mls",
            "! ls",
            "!\u{a0}",
            "!\u{a0} ./login.sh 44\n  echo \"two\"",
        ] {
            assert!(is(input), "{input}");
        }
        for input in ["❯\u{a0}", "❯ wait! stop", "❯ !ls", "❯ look:\n  ! ls", ""] {
            assert!(!is(input), "{input}");
        }
        assert!(!in_shell_mode("! ls\n"));
    }

    #[test]
    fn a_permission_prompt_is_not_an_unsent_message() {
        let rule = "──────────────────────────────";
        let hint = " Esc to cancel · Tab to amend\n";
        let prompt =
            " Bash command\n   rm -rf build\n Do you want to proceed?\n ❯ 1. Yes\n   2. No\n";
        let queued = "⏺ Working…\n  ❯ clean up, please\n";
        for screen in [
            format!("{queued}{rule}\n{prompt}{hint}"),
            // Half drawn, and without the marker on the queued message.
            format!("{queued}{rule}\n Bash command\n"),
            format!("  clean up, please\n{rule}\n{prompt}"),
            format!("  clean up, please\n{rule}\n ❯ 1. Yes\n   2. No\n"),
            format!("  clean up, please\n{rule}\n"),
        ] {
            assert_eq!(still_in_box(&screen, "clean up, please"), None, "{screen}");
        }
        // Between two rules a short text may match the question itself.
        assert!(may_hold_menu(&format!(
            "{rule}\n Clean up?\n{rule}\n{prompt}{hint}"
        )));
        assert!(!may_hold_menu(STUCK) && !may_hold_menu(WRAPPED));
    }

    #[test]
    fn enter_needs_a_screen_that_asks_nothing() {
        let claude =
            |drawn, screen: &str, text: &str| may_enter(drawn, Some(screen), text, Backend::Claude);
        let boxed =
            |text: &str, below: &str| format!("⏺ done\n{RULE30}\n❯ {text}\n{RULE30}\n{below}\n");
        let prompt = format!(
            "⏺ Working…\n  ❯ clean up\n{RULE30}\n Bash command\n   rm -rf build\n \
             Do you want to proceed?\n ❯ 1. Yes\n   2. No\n Esc to cancel · Tab to amend\n"
        );
        let status = "  ⏵⏵ auto mode on";
        for drawn in [Drawn::AtOnce, Drawn::Later] {
            assert!(!may_enter(drawn, None, "clean up", Backend::Claude));
            assert!(!claude(drawn, &prompt, "clean up"), "{drawn:?}");
            assert!(!claude(drawn, &resume_menu(1), "clean up"), "{drawn:?}");
            assert!(claude(drawn, &boxed("clean up", status), "clean up"));
            // Messages that look like a menu, or name a key.
            for text in [
                "1. yes",
                "1. fix it\n  2. test it",
                "press Enter to confirm",
            ] {
                assert!(
                    claude(drawn, &boxed(text, status), text),
                    "{drawn:?} {text}"
                );
            }
            assert!(matches!(
                read_screen(&boxed("1. yes", status), Backend::Claude),
                Screen::Menu(_)
            ));
            // The box above does not hide a question below it.
            let asks = boxed("1. yes", " Proceed?\n ❯ 1. Yes\n   2. No\n Esc to cancel");
            assert!(!claude(drawn, &asks, "1. yes"), "{drawn:?}");
        }
        let list = "  /simplify   Review the changed code\n  /simplify-all   Every file";
        assert!(claude(
            Drawn::AtOnce,
            &boxed("/simplify", list),
            "/simplify"
        ));
        assert!(!claude(
            Drawn::Never,
            &boxed("clean up", status),
            "clean up"
        ));
    }

    #[test]
    fn a_short_message_does_not_hide_a_pi_question() {
        let trust = format!(
            "{RULE30}\n Trust project folder?\n /tmp/x/repo\n → Trust\n   Do not trust\n \
             ↑↓ navigate  enter select  escape/ctrl+c cancel\n{RULE30}\n"
        );
        let boxed = format!("{RULE30}\n1. yes\n{RULE30}\n ~/repo (main)\n");
        for drawn in [Drawn::AtOnce, Drawn::Later] {
            for text in ["no", "Trust"] {
                assert!(!may_enter(drawn, Some(&trust), text, Backend::Pi), "{text}");
            }
            assert!(may_enter(drawn, Some(&boxed), "1. yes", Backend::Pi));
        }
    }

    #[test]
    fn parse_pane_needs_an_id_and_a_pid() {
        let pane = Some(("%3".to_string(), "412".to_string()));
        assert_eq!(parse_pane("%3 412\n"), pane);
        assert_eq!(parse_pane(""), None);
        assert_eq!(parse_pane("%3"), None);
    }

    #[test]
    fn a_stop_before_enter_is_safe_to_send_again() {
        let not_typed = stopped_while_typing("a", false);
        assert!(matches!(&not_typed, SendError::NotTyped(e) if e.contains("a was stopped")));
        let unconfirmed = stopped_while_typing("a", true);
        assert!(matches!(&unconfirmed, SendError::Unconfirmed(e) if e.contains("check the chat")));
    }

    #[test]
    fn a_send_gives_up_only_when_the_agent_had_its_time() {
        let s = Duration::from_secs;
        let at = |in_box, typed, seen| gave_up(in_box, s(typed), s(seen), RECEIPT_WAIT);
        // In the box all the time.
        assert_eq!(at(true, 59, 0), None);
        assert_eq!(at(true, 61, 0), Some(GaveUp::InBox));
        // Left the box after 40 s.
        assert_eq!(at(false, 41, 1), None);
        assert_eq!(at(false, 54, 14), None);
        assert_eq!(at(false, 55, 15), Some(GaveUp::NoReceipt));
        // Never seen in the box.
        assert_eq!(at(false, 14, 14), None);
        assert_eq!(at(false, 15, 15), Some(GaveUp::NoReceipt));
    }

    #[test]
    fn typed_chunks_keep_every_character() {
        let text: String = "aé日😀 ".chars().cycle().take(1000).collect();
        let chunks = typed_chunks(&text);
        assert_eq!(chunks.concat(), text);
        assert_eq!(chunks.len(), 3);
        assert!(chunks.iter().all(|c| c.chars().count() <= 400));
    }

    /// Claude Code's resume menu with the cursor on option `at` (1 to 3).
    fn resume_menu(at: usize) -> String {
        let rule = "─".repeat(60);
        let options = [
            "Resume from summary (instant, recommended)",
            "Resume full session as-is",
            "Don't ask again",
        ];
        let options: String = options
            .iter()
            .enumerate()
            .map(|(i, o)| {
                let cursor = if i + 1 == at { "❯" } else { " " };
                format!("  {cursor} {}. {o}\n", i + 1)
            })
            .collect();
        format!(
            "{rule}\n  This session is 18h 40m old and 350k tokens.\n  Resuming the full session uses a lot of your usage limits. Resuming from a summary uses less.\n{options}  enter to confirm · esc to cancel\n"
        )
    }

    fn trust_question() -> String {
        format!(
            "{}\n Accessing workspace:\n /tmp/x\n ❯ No, exit\n   Yes, I trust this folder\n enter to confirm · esc to cancel\n",
            "─".repeat(60)
        )
    }

    /// Claude Code's plugin recommendation, with `title` as its first line.
    fn lsp_offer(title: &str) -> String {
        format!(
            "● All done.\n\n{}\n  {title}

  LSP provides code intelligence like go-to-definition and error checking

  Plugin: rust-analyzer-lsp
  Marketplace: claude-plugins-official
  Triggered by: .rs files

  Install this LSP plugin?
  ❯ 1. Not now
    2. Yes, install
    3. Never for this plugin
    4. Disable all LSP recommendations

  enter to confirm · esc to cancel\n",
            "─".repeat(60)
        )
    }

    #[test]
    fn only_plugin_offers_are_declined() {
        for title in OFFERS {
            assert_eq!(
                read_screen(&lsp_offer(title), Backend::Claude),
                Screen::Offer(title.into())
            );
        }
        assert_eq!(
            read_screen(&lsp_offer("Bash command"), Backend::Claude),
            Screen::Menu("Bash command".into())
        );
        let quoted = format!(
            "{}{RULE30}\n❯ \n{RULE30}\n  auto mode on\n",
            lsp_offer(OFFERS[0])
        );
        for other in [resume_menu(1), resume_menu(2), trust_question(), quoted] {
            assert_eq!(plugin_offer(&other), None, "{other}");
        }
    }

    #[test]
    fn only_a_highlighted_summary_is_accepted() {
        assert!(summary_highlighted(&resume_menu(1)));
        assert!(!summary_highlighted(&resume_menu(2)));
        assert!(!summary_highlighted(&resume_menu(3)));
        assert!(!summary_highlighted(&trust_question()));
        let quoted = format!("{}{RULE30}\n❯ \n{RULE30}\n  auto mode on\n", resume_menu(1));
        assert!(!summary_highlighted(&quoted));
    }

    #[test]
    fn read_screen_tells_menus_from_the_box() {
        let claude = |s: &str| read_screen(s, Backend::Claude);
        assert_eq!(claude(&resume_menu(1)), Screen::SummaryMenu);
        let above = format!("{}\n⏺ an answer\n{}", "─".repeat(60), resume_menu(1));
        assert_eq!(claude(&above), Screen::SummaryMenu);
        assert_eq!(
            claude(&resume_menu(2)),
            Screen::Menu("This session is 18h 40m old and 350k tokens.".into())
        );
        assert_eq!(
            claude(&trust_question()),
            Screen::Menu("Accessing workspace:".into())
        );
        assert_eq!(claude(SENT), Screen::Box);
        assert_eq!(claude(STUCK), Screen::Box);
        assert_eq!(claude("\n\n\n"), Screen::NotReady);
        assert_eq!(
            claude("[orchestra] The agent exited right after starting."),
            Screen::NotReady
        );
        assert_eq!(read_screen(PI_EDITOR, Backend::Pi), Screen::Box);
        assert_eq!(read_screen(CODEX_COMPOSER, Backend::Codex), Screen::Box);
        assert_eq!(
            read_screen("› 1. Yes, proceed\n  2. No\n", Backend::Codex),
            Screen::NotReady
        );
    }

    fn rows(lines: &[&str]) -> Vec<Value> {
        lines
            .iter()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn only_commands_need_no_row() {
        for text in ["/cost", "/plugin:name x", "!ls"] {
            assert!(leaves_no_row(text), "{text}");
        }
        for text in ["/root/x is broken", "/ ", "hello"] {
            assert!(!leaves_no_row(text), "{text}");
        }
    }

    #[test]
    fn receipt_reads_user_queue_and_command_rows() {
        let text = "check the\n  tests";
        for row in [
            r#"{"type":"user","message":{"role":"user","content":"check the tests"}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"a draft, check the tests"}]}}"#,
            r#"{"type":"queue-operation","operation":"enqueue","content":"check the tests"}"#,
        ] {
            assert!(row_is(&rows(&[row]), text), "{row}");
        }
        let command = r#"{"type":"user","message":{"role":"user","content":"<command-name>/simplify</command-name>\n<command-args>the parser</command-args>"}}"#;
        assert!(row_is(&rows(&[command]), "/simplify the parser"));
        assert!(!row_is(&rows(&[command]), "/compact"));
        for row in [
            r#"{"type":"queue-operation","operation":"remove","content":"check the tests"}"#,
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"check the tests"}]}}"#,
            r#"{"type":"last-prompt","lastPrompt":"check the tests"}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"check the tests"}]}}"#,
        ] {
            assert!(!row_is(&rows(&[row]), text), "{row}");
        }
    }

    #[test]
    fn receipt_ignores_paste_tags() {
        for row in [
            r#"{"type":"user","message":{"role":"user","content":"look:\n\n<pasted_content id=\"62b5\">\na\nb\n</pasted_content id=\"62b5\">\nthanks"}}"#,
            r#"{"type":"queue-operation","operation":"enqueue","content":"look:\n\n<pasted_content id=\"62b5\">\na\nb\n</pasted_content id=\"62b5\">\nthanks"}"#,
        ] {
            assert!(row_is(&rows(&[row]), "look:a\nbthanks"), "{row}");
        }
    }

    #[test]
    fn receipt_ignores_rows_before_the_mark() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        let yes = |at: &str| {
            format!(
                "{{\"type\":\"user\",\"timestamp\":\"{at}\",\"message\":{{\"role\":\"user\",\"content\":\"yes\"}}}}\n"
            )
        };
        std::fs::write(&path, yes("2026-12-01T00:00:00.000Z")).unwrap();
        let m = mark_at(Some(path.clone()));
        assert!(!row_is(&rows_after(&path, &m), "yes"));
        let mut f = std::fs::File::options().append(true).open(&path).unwrap();
        let new = yes("2999-01-01T00:00:00.000Z");
        f.write_all(&new.as_bytes()[..30]).unwrap();
        assert!(!row_is(&rows_after(&path, &m), "yes"), "half a row");
        f.write_all(&new.as_bytes()[30..]).unwrap();
        assert!(row_is(&rows_after(&path, &m), "yes"));
        // Claude Code moved the session: the new file repeats the old rows.
        let moved = dir.path().join("b.jsonl");
        std::fs::write(&moved, yes("2026-12-01T00:00:00.000Z")).unwrap();
        assert!(!row_is(&rows_after(&moved, &m), "yes"));
        std::fs::write(&moved, new).unwrap();
        assert!(row_is(&rows_after(&moved, &m), "yes"));
    }

    #[test]
    fn rows_since_ends_at_a_complete_line() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        std::fs::write(&path, "{\"n\":0}\n").unwrap();
        let read = |m: &Mark| {
            let (rows, end) = rows_since(&path, m).unwrap();
            let rows: Vec<_> = rows.iter().map(|r| r["n"].as_u64().unwrap()).collect();
            (rows, end)
        };
        let m = mark_at(Some(path.clone()));
        let mut f = std::fs::File::options().append(true).open(&path).unwrap();
        f.write_all(b"{\"n\":1}\n{\"n\"").unwrap();
        let (rows, end) = read(&m);
        assert_eq!((rows, &end.since), (vec![1], &m.since));
        assert_eq!(read(&end).0, [0; 0]);
        f.write_all(b":2}\n").unwrap();
        assert_eq!(read(&end).0, [2]);
        assert!(rows_since(&dir.path().join("none"), &m).is_none());
    }

    #[test]
    fn a_sender_follows_a_renamed_session() {
        let mut sess = Session::new(
            "lead-web".into(),
            String::new(),
            "/r".into(),
            Backend::Claude,
        );
        assert!(renamed_since(&sess, None).is_none());
        assert!(renamed_since(&sess, Some(sess.clone_for_read())).is_none());
        let mut saved = sess.clone_for_read();
        saved.name = "lead-site".into();
        saved.title = Some("site orchestrator".into());
        saved.worktree_path = "/w/lead-site".into();
        saved.branch = Some("worktree-lead-site".into());
        saved.external_id = Some("e1".into());
        assert!(!take_rename(&mut sess, None));
        assert_eq!(sess.name, "lead-web");
        assert!(take_rename(&mut sess, Some(saved.clone_for_read())));
        assert_eq!(sess.name, "lead-site");
        assert_eq!(sess.title.as_deref(), Some("site orchestrator"));
        assert_eq!(sess.worktree_path, "/w/lead-site");
        assert_eq!(sess.branch.as_deref(), Some("worktree-lead-site"));
        assert_eq!(sess.external_id.as_deref(), Some("e1"));
        assert!(!take_rename(&mut sess, Some(saved)), "once");
    }

    #[test]
    fn stop_lock_is_refused_during_a_delivery() {
        let dir = tempfile::tempdir().unwrap();
        let first = delivery_lock_in(dir.path(), "s").unwrap();
        let second = delivery_lock_in(dir.path(), "s").unwrap();
        assert!(try_stop_lock_in(dir.path(), "s").is_none());
        drop(first);
        assert!(try_stop_lock_in(dir.path(), "s").is_none());
        assert!(try_stop_lock_in(dir.path(), "other").is_some());
        // A child being started has a copy of the open file until it execs.
        let _child = second.0.try_clone().unwrap();
        drop(second);
        assert!(try_stop_lock_in(dir.path(), "s").is_some());
    }

    #[test]
    fn a_delivery_that_does_not_wait_is_refused_during_a_stop() {
        let dir = tempfile::tempdir().unwrap();
        let stop = try_stop_lock_in(dir.path(), "s").unwrap();
        assert!(try_delivery_lock_in(dir.path(), "s").is_none());
        assert!(try_delivery_lock_in(dir.path(), "other").is_some());
        drop(stop);
        let _delivery = delivery_lock_in(dir.path(), "s").unwrap();
        assert!(try_delivery_lock_in(dir.path(), "s").is_some());
    }

    use super::*;

    const RULE30: &str = "──────────────────────────────";

    #[test]
    fn input_box_reads_pi_editor_under_a_labelled_rule() {
        assert_eq!(input_box(PI_EDITOR).as_deref(), Some("pi one\npi two"));
    }

    #[test]
    fn typed_in_box_drops_claude_queue_placeholder() {
        let screen = format!("{RULE30}\n❯ Press up to edit queued messages\n{RULE30}\n");
        assert_eq!(typed_in_box(&screen), "");
    }

    #[test]
    fn the_box_says_that_messages_wait() {
        let screen = |above: &str, input: &str| {
            format!("! sleep 15\n  ⎿  Running… (3s)\n{above}\n{RULE30}\n❯ {input}\n{RULE30}\n  ⏵⏵ auto mode on (shift+tab to cycle) · esc to interrupt\n")
        };
        let queued = "❯ say the word apple\n  ⎿  Queued · ctrl+x ctrl+s to send now";
        assert!(shows_claude_queue(&screen(
            queued,
            CLAUDE_QUEUE_PLACEHOLDER
        )));
        assert!(!shows_claude_queue(&screen(queued, "")));
        assert!(!shows_claude_queue(&screen(CLAUDE_QUEUE_PLACEHOLDER, "")));
    }

    #[test]
    fn codex_box_reads_wrapped_text() {
        assert_eq!(
            codex_box(CODEX_COMPOSER),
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
    fn issue_draft_has_versions_and_no_home_paths() {
        let draft = BugDraft::new("Left arrow does not detach from codex\nmore detail", None);
        assert_eq!(draft.title, "Left arrow does not detach from codex");
        assert!(draft.body().contains("- pi: checking…"));
        let body = draft.full_body();
        assert!(body.contains("## Environment") && body.contains("- tmux:"));
        assert!(!body.contains("checking…"), "{body}");
        assert!(!body.contains(&paths::home().display().to_string()));
    }

    #[test]
    fn a_failed_write_keeps_the_first_issue_text() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("tmp/bug-1.md");
        write_issue(&file, "first").unwrap();
        // A folder in the place of the temporary file: the write fails.
        std::fs::create_dir(file.with_extension("new")).unwrap();
        assert!(write_issue(&file, "second").is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "first");
        std::fs::remove_dir(file.with_extension("new")).unwrap();
        write_issue(&file, "second").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "second");
    }

    #[test]
    fn issue_errors_name_the_file_first() {
        let file = paths::state_dir().join("tmp/bug-1.md");
        assert_eq!(
            not_filed(&file, "\nnot logged in\nrun gh auth login"),
            "not filed, text kept in ~/.orchestra/tmp/bug-1.md: not logged in"
        );
        assert_eq!(
            no_answer(&file),
            "no answer from gh in 60 s, text kept in ~/.orchestra/tmp/bug-1.md; check GitHub before filing again"
        );
    }

    #[test]
    fn a_hung_version_command_is_unknown() {
        let start = Instant::now();
        let hung = version_of("sh", &["-c", "sleep 600"], Duration::from_millis(300));
        assert_eq!(hung, "unknown");
        assert!(start.elapsed() < Duration::from_secs(5));
        assert_eq!(
            version_of("orchestra-no-such-program", &[], VERSION_WAIT),
            "not installed"
        );
        assert_eq!(version_of("true", &[], VERSION_WAIT), "unknown");
    }

    // Live checks of `pull_queued` against a real agent in a scratch tmux
    // session. Run with `QTEST_SESSION=<tmux session> cargo test --release
    // -- --ignored live_pull_queued_<agent> --nocapture`. Optional:
    // QTEST_TRANSCRIPT (Claude's transcript; default: the newest
    // ~/.claude/projects/*qtest*/*.jsonl) and QTEST_EXPECT: `empty`, `err`
    // or the number of messages expected back.
    // Set ORCHESTRA_TMUX_SOCKET to the socket that holds QTEST_SESSION (`default` for the box's default socket); unit tests otherwise use a private socket.
    fn live_pull(backend: Backend) {
        let name = std::env::var("QTEST_SESSION").expect("set QTEST_SESSION");
        let transcript = std::env::var("QTEST_TRANSCRIPT")
            .ok()
            .map(std::path::PathBuf::from)
            .or_else(|| {
                if backend != Backend::Claude {
                    return None;
                }
                let projects =
                    std::path::PathBuf::from(std::env::var_os("HOME")?).join(".claude/projects");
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
