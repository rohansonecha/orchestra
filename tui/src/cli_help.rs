// cli_help.rs — help and unknown arguments, checked before a command does anything.

use crate::{artifact, cargo_trim, lead, phases, remote, sail, spawn, task, web};

const USAGE: &str = "\
usage: orchestra [command]

Without a command, orchestra opens the board.

  spawn       start a task from a prompt
  task        show and drive a Kanban task
  project     talk to a project's orchestrator
  phase       edit the board's phases
  artifact    publish a page or small app
  send        type a message into a session
  resume      restart a stopped session
  interrupt   stop the agent's current turn
  rename      rename a session
  remote      manage the Sailboxes of remote sessions
  serve       serve the web GUI
  web         show where the web GUI is
  space       manage the web GUI's extra pages
  models      show or refresh Sail's models
  cargo-trim  trim the build folder that worktrees share
  tmux-setup  apply orchestra's tmux settings
  roi         report the tool calls a switch keeps
  watch       run the background process
  upgrade     install the latest orchestra
  version     print the version

orchestra <command> --help shows the usage of a command.";

pub enum Check {
    Run,
    Help(String),
    Refuse(String),
}

enum Args {
    /// Takes no arguments: any other than help is refused.
    None,
    /// Help anywhere. The first `n` arguments are names and may not start with `-`.
    Names(usize),
    /// Help anywhere; the command refuses the rest itself.
    Own,
    /// Help only as the first argument: what follows may be free text, and
    /// the command's own parser answers a later --help.
    Text,
    /// As `Text`, and help also directly after the subcommand.
    Sub,
}

/// What a command takes and its usage; None for a command that people do not run.
fn command(name: &str) -> Option<(Args, &'static str)> {
    Some(match name {
        "upgrade" => (
            Args::None,
            "usage: orchestra upgrade\n\nPull the latest code and build it. orchestra serve and orchestra watch switch to the new build by themselves. Sessions keep running.",
        ),
        "watch" => (
            Args::None,
            "usage: orchestra watch\n\nRun the background process that wakes agents and cleans up. The board, orchestra serve and orchestra task start it.",
        ),
        "tmux-setup" => (
            Args::None,
            "usage: orchestra tmux-setup\n\nApply orchestra's tmux settings to the running tmux server.",
        ),
        "roi" => (
            Args::None,
            "usage: orchestra roi\n\nReport how many tool calls a switch between agents keeps.",
        ),
        "version" | "--version" | "-V" => (Args::None, "usage: orchestra version"),
        "serve" => (Args::Own, crate::SERVE_USAGE),
        "rename" => (Args::Names(2), crate::RENAME_USAGE),
        "send" => (Args::Names(1), crate::SEND_USAGE),
        "resume" => (Args::Names(1), crate::RESUME_USAGE),
        "interrupt" => (Args::Names(1), crate::INTERRUPT_USAGE),
        "web" => (Args::Own, web::auth::USAGE),
        "space" => (Args::Own, web::spaces::USAGE),
        "remote" => (Args::Own, remote::upkeep::USAGE),
        "models" => (Args::Own, sail::USAGE),
        "cargo-trim" => (Args::Own, cargo_trim::USAGE),
        "spawn" => (Args::Text, spawn::USAGE),
        "task" => (Args::Sub, task::USAGE),
        "project" => (Args::Sub, lead::USAGE),
        "artifact" => (Args::Sub, artifact::USAGE),
        "phase" => (Args::Sub, phases::USAGE),
        _ => return None,
    })
}

/// What to do with a command line, given without the program name.
pub fn check(args: &[String]) -> Check {
    let is_help = |a: &String| a == "--help" || a == "-h";
    let Some((name, rest)) = args.split_first() else {
        return Check::Run;
    };
    if name == "help" || is_help(name) {
        return Check::Help(USAGE.into());
    }
    let Some((kind, usage)) = command(name) else {
        return Check::Run;
    };
    let first = rest.first();
    let asked = match kind {
        Args::Text => first.is_some_and(is_help),
        Args::Sub => {
            let words = match first.map(String::as_str) {
                Some("worker" | "feedback") => 2,
                _ => 1,
            };
            rest.iter().take(words + 1).any(is_help)
        }
        _ => rest.iter().any(is_help),
    };
    // A session may be called "help".
    let word = !matches!(kind, Args::Names(_)) && first.is_some_and(|a| a == "help");
    if asked || word {
        return Check::Help(usage.into());
    }
    match kind {
        Args::None => {
            if let Some(a) = first {
                return Check::Refuse(format!("unknown argument: {a}\n\n{usage}"));
            }
        }
        Args::Names(n) => {
            if let Some(a) = rest.iter().take(n).find(|a| a.starts_with('-')) {
                return Check::Refuse(format!("unknown option: {a}\n\n{usage}"));
            }
        }
        Args::Own | Args::Text | Args::Sub => {}
    }
    Check::Run
}

pub fn unknown(name: &str) -> String {
    format!("unknown command: {name}\n\n{USAGE}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMANDS: [&str; 20] = [
        "upgrade",
        "watch",
        "tmux-setup",
        "roi",
        "version",
        "serve",
        "rename",
        "send",
        "resume",
        "interrupt",
        "web",
        "space",
        "remote",
        "models",
        "cargo-trim",
        "spawn",
        "task",
        "project",
        "artifact",
        "phase",
    ];

    fn checked(args: &[&str]) -> Check {
        check(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>())
    }

    fn assert_help(args: &[&str]) {
        match checked(args) {
            Check::Help(text) => assert!(text.starts_with("usage: orchestra"), "{args:?}: {text}"),
            _ => panic!("{args:?} is not help"),
        }
    }

    #[test]
    fn help_is_never_a_run() {
        for cmd in COMMANDS.iter().chain(&["--version", "-V"]) {
            assert_help(&[cmd, "--help"]);
            assert_help(&[cmd, "-h"]);
        }
        for flag in ["help", "--help", "-h"] {
            assert_help(&[flag]);
        }
    }

    #[test]
    fn help_after_other_arguments() {
        for args in [
            &["rename", "a", "--help"][..],
            &["send", "a", "--help"],
            &["resume", "a", "-h"],
            &["interrupt", "a", "--help"],
            &["remote", "wake", "--help"],
            &["space", "add", "--help", "x"],
            &["serve", "127.0.0.1:1", "--help"],
            &["task", "move", "--help"],
            &["task", "worker", "start", "--help"],
            &["project", "status", "-h"],
            &["phase", "list", "--help"],
            &["artifact", "publish", "--help"],
        ] {
            assert_help(args);
        }
    }

    #[test]
    fn unknown_arguments_are_refused() {
        for args in [
            &["upgrade", "--x"][..],
            &["upgrade", "x"],
            &["watch", "--x"],
            &["tmux-setup", "x"],
            &["rename", "a", "--x"],
            &["rename", "--x", "a"],
            &["send", "--x", "a"],
            &["resume", "--x"],
            &["interrupt", "--x"],
        ] {
            assert!(matches!(checked(args), Check::Refuse(_)), "{args:?}");
        }
    }

    #[test]
    fn commands_still_run() {
        for args in [
            &[][..],
            &["upgrade"],
            &["watch"],
            &["serve", "127.0.0.1:8420"],
            &["send", "a", "- a list"],
            &["send", "help", "hi"],
            &["resume", "a"],
            &["task", "move", "done", "--said", "--help"],
            &["project", "notify", "hi", "--help"],
            &["claude-new", "--help"],
            &["nosuch"],
        ] {
            assert!(matches!(checked(args), Check::Run), "{args:?}");
        }
    }

    #[test]
    fn every_command_is_listed() {
        for cmd in COMMANDS {
            assert!(command(cmd).is_some(), "{cmd}");
            assert!(USAGE.contains(&format!("\n  {cmd} ")), "{cmd}");
        }
    }
}
