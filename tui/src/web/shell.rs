// web/shell.rs — The `!` command that Claude Code runs now. Its transcript
// gets the command and its output only when it ends, so until then the screen
// says that it runs, and the file its process writes to has the output. The
// screen shows only the last lines of it: they are used when there is no file.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::pane;
use crate::app;
use crate::commands;
use crate::session;

/// How much of an output is shown: its last bytes.
const TAIL: u64 = 16 * 1024;
/// A command that left the screen was interrupted when the agent is between
/// turns for this long and the transcript still does not have it.
const INTERRUPTED: Duration = Duration::from_millis(1500);
/// What stands before an output's first line; the others are indented as far.
const FIRST: &str = "  ⎿  ";

/// A running command.
#[derive(Debug, Clone, PartialEq)]
pub struct Shell {
    pub command: String,
    pub output: String,
    /// The output is from its file, not from the screen.
    whole: bool,
}

/// The command that runs in `lines`, the screen above the input box.
pub fn on_screen(lines: &[&str]) -> Option<Shell> {
    let (shell, end) = (0..lines.len())
        .rev()
        .filter(|&i| lines[i].starts_with("! "))
        .find_map(|i| {
            let end = lines[i + 1..]
                .iter()
                .position(|l| !l.is_empty() && !l.starts_with(' '))
                .map_or(lines.len(), |n| i + 1 + n);
            Some((running(&lines[i..end])?, end))
        })?;
    let is_answered = lines[end..]
        .iter()
        .any(|l| l.starts_with("● ") || app::claude_spinner_line(l));
    (!is_answered).then_some(shell)
}

/// `block`: a command's line and those that belong to it. None when it does
/// not run (it waits, or has ended).
fn running(block: &[&str]) -> Option<Shell> {
    let first = block.iter().position(|l| l.starts_with(FIRST))?;
    let command: Vec<&str> = block[..first].iter().map(|l| l.trim()).collect();
    let command = command.join(" ");
    let mut output: Vec<String> = block[first..]
        .iter()
        .map(|l| l.chars().skip(FIRST.chars().count()).collect())
        .collect();
    let is_after = |l: &String| l.trim().is_empty() || l.trim_start().starts_with("(ctrl+b ");
    while output.last().is_some_and(is_after) {
        output.pop();
    }
    if !is_status(output.pop()?.trim()) {
        return None;
    }
    Some(Shell {
        command: command.strip_prefix('!')?.trim().to_string(),
        output: session::plain_output(&output.join("\n")),
        whole: false,
    })
}

/// The line under the output of a running command: "Running…", "(3s)" or
/// "… +9 lines (2s)".
fn is_status(line: &str) -> bool {
    if line == "Running…" {
        return true;
    }
    let time = line.strip_suffix(')').and_then(|l| l.rsplit_once('('));
    let Some((before, time)) = time else {
        return false;
    };
    let is_count = |l: &str| {
        l.strip_prefix("… +")
            .and_then(|l| l.strip_suffix(" lines").or_else(|| l.strip_suffix(" line")))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    };
    let before = before.trim();
    pane::seconds(time).is_some() && (before.is_empty() || is_count(before))
}

/// `shell`, which runs in session `name`, with the output of its file.
pub fn read(name: &str, shell: Shell) -> Shell {
    match output_file(name, &shell.command).and_then(|f| tail(&f)) {
        Some(output) => Shell {
            output: session::plain_output(&output),
            whole: true,
            ..shell
        },
        None => shell,
    }
}

/// The file the process of `command` writes to.
fn output_file(name: &str, command: &str) -> Option<PathBuf> {
    let command = pane::letters(command);
    if command.is_empty() {
        return None;
    }
    let children = commands::proc_children_by_parent();
    let mut left = vec![commands::pane_pid(name)?];
    let mut newest: Option<(u64, PathBuf)> = None;
    while let Some(pid) = left.pop() {
        let below = children.get(&pid).into_iter().flatten();
        for &child in below {
            left.push(child);
            let Ok(file) = std::fs::read_link(format!("/proc/{child}/fd/1")) else {
                continue;
            };
            if !is_output(&file) {
                continue;
            }
            let line = std::fs::read(format!("/proc/{child}/cmdline")).unwrap_or_default();
            if !pane::letters(&String::from_utf8_lossy(&line)).contains(&command) {
                continue;
            }
            let start = session::pid_start(child).and_then(|s| s.parse().ok());
            if let Some(start) = start.filter(|s| newest.as_ref().is_none_or(|(n, _)| s > n)) {
                newest = Some((start, file));
            }
        }
    }
    newest.map(|(_, file)| file)
}

/// Whether Claude Code keeps a command's output in `path`.
fn is_output(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "output")
        && path
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|n| n == "tasks")
}

/// The last `TAIL` bytes of a file, from the start of a line.
fn tail(path: &Path) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let from = file.metadata().ok()?.len().saturating_sub(TAIL);
    file.seek(SeekFrom::Start(from)).ok()?;
    let mut bytes = Vec::new();
    file.take(TAIL).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    Some(match text.split_once('\n') {
        Some((_, rest)) if from > 0 => rest.to_string(),
        _ => text.into_owned(),
    })
}

/// The running command of a chat between two looks. It stays a moment after
/// it left the screen, until the transcript has it. The transcript never gets
/// one that was interrupted: that stays until the next message.
#[derive(Default)]
pub struct Running(Option<Seen>);

struct Seen {
    shell: Shell,
    /// How many commands the transcript had when this one was first seen.
    done: usize,
    /// How many messages and commands it had then.
    asks: usize,
    /// Since when the screen does not show it.
    gone: Option<Instant>,
    /// Since when the agent is between turns, too.
    idle: Option<Instant>,
    interrupted: bool,
}

/// What else one look at a chat found.
#[derive(Clone, Copy)]
pub struct Look {
    /// The agent is between turns.
    pub is_idle: bool,
    /// How many `!` commands the transcript has.
    pub done: usize,
    /// How many messages and commands of the user it has.
    pub asks: usize,
}

/// What the page shows of a command.
#[derive(Debug, PartialEq)]
pub struct Shown<'a> {
    shell: &'a Shell,
    running: bool,
    interrupted: bool,
}

impl Shown<'_> {
    pub fn json(&self) -> Value {
        json!({
            "command": self.shell.command,
            "output": self.shell.output,
            "running": self.running,
            "interrupted": self.interrupted,
        })
    }
}

impl Running {
    /// What to show, when the screen shows `now`. One that left the screen
    /// while the agent works is forgotten after `keep`.
    pub fn see(&mut self, now: Option<Shell>, look: Look, keep: Duration) -> Option<Shown<'_>> {
        if self.0.as_ref().is_some_and(|s| look.done > s.done) {
            // This look's screen can be older than the transcript.
            self.0 = None;
            return None;
        }
        let is_older = |s: &Seen| look.done < s.done || look.asks < s.asks;
        if self.0.as_ref().is_some_and(is_older) {
            // The conversation started over.
            self.0 = None;
        }
        match (now, &mut self.0) {
            (Some(now), Some(seen)) if seen.shell.command == now.command && !seen.interrupted => {
                if now.whole || !seen.shell.whole {
                    seen.shell = now;
                }
                seen.gone = None;
                seen.idle = None;
            }
            (Some(shell), seen) => {
                *seen = Some(Seen {
                    shell,
                    done: look.done,
                    asks: look.asks,
                    gone: None,
                    idle: None,
                    interrupted: false,
                })
            }
            (None, Some(seen)) => {
                let gone = seen.gone.get_or_insert_with(Instant::now).elapsed();
                if look.is_idle {
                    let idle = seen.idle.get_or_insert_with(Instant::now).elapsed();
                    seen.interrupted |= idle >= INTERRUPTED;
                } else {
                    seen.idle = None;
                }
                let is_late = !look.is_idle && !seen.interrupted && gone >= keep;
                if is_late || look.asks > seen.asks {
                    self.0 = None;
                }
            }
            (None, None) => {}
        }
        self.0.as_ref().map(|s| Shown {
            shell: &s.shell,
            running: !s.interrupted && (s.gone.is_none() || !look.is_idle),
            interrupted: s.interrupted,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RECORDED: &str = "!  ./login.sh 40
  ⎿  2. Enter this one-time code (expires in 15 minutes)
        ABCD-12345

     Device codes are a common phishing target. Never share this code.
     … +9 lines (2s)
     (ctrl+b twice to run in background)
";

    fn screen(text: &str) -> Option<Shell> {
        on_screen(&text.lines().collect::<Vec<_>>())
    }

    fn shell(command: &str, output: &str, whole: bool) -> Shell {
        Shell {
            command: command.into(),
            output: output.into(),
            whole,
        }
    }

    #[test]
    fn a_running_command() {
        let recorded = shell(
            "./login.sh 40",
            "2. Enter this one-time code (expires in 15 minutes)\n   ABCD-12345\n\n\
             Device codes are a common phishing target. Never share this code.",
            false,
        );
        assert_eq!(screen(RECORDED), Some(recorded.clone()));
        let is = |text: &str, command: &str, output: &str| {
            assert_eq!(screen(text), Some(shell(command, output, false)), "{text}");
        };
        is("! ls\n  ⎿  Running…\n", "ls", "");
        is("! ls\n  ⎿  a\n     b\n     (3s)\n", "ls", "a\nb");
        is("! ls\n  ⎿  a\n     … +1 line (1h 2m 3s)\n", "ls", "a");
        is(
            "● Done.\n\n! echo one\n  two\n  three\n  ⎿  Running…",
            "echo one two three",
            "",
        );
        let queued = "  ⎿  Queued · ctrl+x ctrl+s to send now\n";
        for below in ["❯ say hi", "! ls"] {
            let text = format!("{RECORDED}\n{below}\n{queued}");
            assert_eq!(screen(&text), Some(recorded.clone()), "{below}");
        }
    }

    #[test]
    fn an_ended_command_does_not_run() {
        for text in [
            "! ls\n  ⎿  a\n     b\n",
            "! ls\n  ⎿  a\n     (3s)\n\n● Done\n",
            "! ls\n  ⎿  a\n     (3s)\n\n✢ Nucleating… (7s · ↓ 91 tokens)\n",
            "! ls\n  ⎿  Queued · ctrl+x ctrl+s to send now\n",
            "! ls\n",
            "● Done (3s)\n  ⎿  a\n     (3s)\n",
            "",
        ] {
            assert_eq!(screen(text), None, "{text}");
        }
    }

    #[test]
    fn the_whole_output_is_in_its_file() {
        assert!(is_output("/tmp/claude-0/-w/id/tasks/b1.output".as_ref()));
        for other in ["/tmp/tasks/b1.txt", "/tmp/b1.output", "/dev/null", ""] {
            assert!(!is_output(other.as_ref()), "{other}");
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("x.output");
        std::fs::write(&file, "one\ntwo\n").unwrap();
        assert_eq!(tail(&file).as_deref(), Some("one\ntwo\n"));
        let long: String = (0..4000).map(|n| format!("line {n}\n")).collect();
        std::fs::write(&file, &long).unwrap();
        let end = tail(&file).unwrap();
        assert!(end.starts_with("line ") && end.len() <= TAIL as usize);
        assert!(long.ends_with(&format!("\n{end}")));
        assert_eq!(tail(&dir.path().join("none")), None);
    }

    const KEEP: Duration = Duration::from_secs(60);

    fn look(is_idle: bool, done: usize, asks: usize) -> Look {
        Look {
            is_idle,
            done,
            asks,
        }
    }

    fn shown(shell: &Shell, running: bool, interrupted: bool) -> Option<Shown<'_>> {
        Some(Shown {
            shell,
            running,
            interrupted,
        })
    }

    /// `r`, with `by` more time since the last look.
    fn later(r: &mut Running, by: Duration) {
        let seen = r.0.as_mut().unwrap();
        for at in [&mut seen.gone, &mut seen.idle].into_iter().flatten() {
            *at -= by;
        }
    }

    #[test]
    fn it_stays_until_the_transcript_has_it() {
        let (cut, whole) = (shell("ls", "b", false), shell("ls", "a\nb", true));
        let works = |done| look(false, done, 5);
        let mut r = Running::default();
        assert_eq!(r.see(None, works(2), KEEP), None);
        for (now, is) in [(&cut, &cut), (&whole, &whole), (&cut, &whole)] {
            let is = shown(is, true, false);
            assert_eq!(r.see(Some(now.clone()), works(2), KEEP), is);
        }
        assert_eq!(r.see(None, works(2), KEEP), shown(&whole, true, false));
        assert_eq!(r.see(Some(cut.clone()), works(3), KEEP), None);
        assert_eq!(r.see(None, works(3), KEEP), None);
        // The same command again.
        let again = r.see(Some(cut.clone()), works(3), KEEP);
        assert_eq!(again, shown(&cut, true, false));
        assert_eq!(r.see(None, works(3), Duration::ZERO), None);
        let other = shell("pwd", "", false);
        r.see(Some(whole), works(3), KEEP);
        let now = r.see(Some(other.clone()), works(3), KEEP);
        assert_eq!(now, shown(&other, true, false));
    }

    #[test]
    fn an_interrupted_command_stays_until_the_next_message() {
        let (ls, cut) = (shell("ls", "a\nb", true), shell("ls", "", false));
        let (works, idle) = (look(false, 2, 5), look(true, 2, 5));
        let interrupted = || {
            let mut r = Running::default();
            r.see(Some(ls.clone()), works, KEEP);
            assert_eq!(r.see(None, idle, KEEP), shown(&ls, false, false));
            later(&mut r, Duration::from_millis(1000));
            assert_eq!(r.see(None, idle, KEEP), shown(&ls, false, false));
            later(&mut r, Duration::from_millis(600));
            assert_eq!(r.see(None, idle, KEEP), shown(&ls, false, true));
            later(&mut r, KEEP);
            assert_eq!(r.see(None, idle, KEEP), shown(&ls, false, true));
            r
        };
        // The agent has the next message, the transcript not yet.
        let mut r = interrupted();
        assert_eq!(r.see(None, works, KEEP), shown(&ls, false, true));
        assert_eq!(r.see(None, look(false, 2, 6), KEEP), None);
        // The same command again: nothing is left of the first one.
        let mut r = interrupted();
        let again = r.see(Some(cut.clone()), works, KEEP);
        assert_eq!(again, shown(&cut, true, false));
        // The conversation started over.
        for (done, asks) in [(2, 4), (1, 5), (0, 1)] {
            assert_eq!(interrupted().see(None, look(true, done, asks), KEEP), None);
        }
        let mut r = interrupted();
        let new = r.see(Some(cut.clone()), look(false, 0, 0), KEEP);
        assert_eq!(new, shown(&cut, true, false));
        // Interrupted with a message in the queue: the transcript has it.
        assert_eq!(interrupted().see(None, look(true, 3, 6), KEEP), None);
    }

    #[test]
    fn an_ended_command_is_not_interrupted() {
        let ls = shell("ls", "a", true);
        let (works, idle) = (look(false, 2, 5), look(true, 2, 5));
        let mut r = Running::default();
        r.see(Some(ls.clone()), works, KEEP);
        for _ in 0..2 {
            assert_eq!(r.see(None, idle, KEEP), shown(&ls, false, false));
        }
        later(&mut r, KEEP);
        assert_eq!(r.see(None, look(true, 3, 6), KEEP), None);
        // A look between that shows work starts the time again.
        r.see(Some(ls.clone()), works, KEEP);
        r.see(None, idle, KEEP);
        later(&mut r, Duration::from_secs(2));
        assert_eq!(r.see(None, works, KEEP), shown(&ls, true, false));
        assert_eq!(r.see(None, idle, KEEP), shown(&ls, false, false));
    }

    // LIVE_SHELL=<tmux session with a real Claude Code that runs "!" and a long command>
    #[test]
    #[ignore]
    fn live_shell() {
        let name = std::env::var("LIVE_SHELL").unwrap();
        let shell = pane::Pane::read(&name).unwrap().shell().unwrap();
        let shell = read(&name, shell);
        println!("! {}\n{}", shell.command, shell.output);
        assert!(shell.whole);
    }
}
