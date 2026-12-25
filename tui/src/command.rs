// command.rs — Parse slash-commands from the dispatch input.
//
// The Agent View dispatch input accepts either a plain prompt (dispatch a
// new session with the default backend) or a `/`-command (Design §9):
//
//   /pi|/claude|/codex <prompt>   dispatch with that backend, once
//   /backend <pi|claude|codex>    set the default backend
//   /model [<model>]              set (or show) the default model for the
//                                 default backend; `/model -` clears it
//   /import                       browse Claude Code / Codex sessions
//   /switch <target>              move the selected session to another
//                                 agent/model, keeping the conversation
//   /rename <name>
//   (the RHS reply box runs only REPLY_BOX_COMMANDS and /switch; see
//   parse_reply)
//
// Parsing is intentionally strict: a `/rename` command must have a name.
// Anything else falls through to `Other` so the caller can show an error
// or treat it as a plain prompt.

use crate::session::Backend;

/// A parsed dispatch command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchCommand {
    /// `/rename <new name>` — rename the selected node (alternative to `n`).
    Rename { new_name: String },
    /// `/pi|/claude|/codex <prompt>` — dispatch with a specific backend.
    DispatchWith { backend: Backend, text: String },
    /// `/backend <name>` — change the default backend.
    SetBackend { backend: Backend },
    /// `/model [<model>]` — None shows the current default.
    Model { model: Option<String> },
    /// `/import` — open the session importer.
    Import,
    /// `/import all` — toggle listing sessions from every directory.
    ImportAll,
    /// `/switch <target>` — move the selected session to another agent or
    /// model, keeping its conversation (`claude`, `codex:gpt-6`,
    /// `pi:provider/model`, or a bare pi model name).
    Switch { target: String },
    /// `/theme light|dark`.
    Theme { theme: String },
    /// A session command (/code-review, /simplify, /loop, /btw, ...): see
    /// commands.rs. `args` is everything after the command word.
    Session { name: String, args: String },
    /// `/task [!] [--model M] [phase] <prompt>` — start a task directly
    /// instead of telling a project orchestrator.
    Task { text: String },
    /// A `/`-prefixed command we don't recognize. The raw text is kept so
    /// the caller can surface "unknown command: /foo".
    Unknown { raw: String },
    /// Not a command — a plain prompt to dispatch as a new session.
    PlainPrompt { text: String },
}

/// Parse a line of dispatch input into a command.
pub fn parse(input: &str) -> DispatchCommand {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return DispatchCommand::PlainPrompt {
            text: String::new(),
        };
    }
    if !trimmed.starts_with('/') {
        return DispatchCommand::PlainPrompt {
            text: trimmed.to_string(),
        };
    }
    // Split into command word + rest.
    let (cmd, rest) = match trimmed[1..].split_once(char::is_whitespace) {
        Some((c, r)) => (c, r.trim()),
        None => (&trimmed[1..], ""),
    };
    match cmd {
        "rename" => {
            if rest.is_empty() {
                DispatchCommand::Unknown {
                    raw: trimmed.to_string(),
                }
            } else {
                DispatchCommand::Rename {
                    new_name: rest.to_string(),
                }
            }
        }
        "pi" | "claude" | "codex" if !rest.is_empty() => DispatchCommand::DispatchWith {
            backend: Backend::parse(cmd).unwrap_or_default(),
            text: rest.to_string(),
        },
        "backend" => match Backend::parse(rest) {
            Some(backend) => DispatchCommand::SetBackend { backend },
            None => DispatchCommand::Unknown {
                raw: trimmed.to_string(),
            },
        },
        "model" => DispatchCommand::Model {
            model: (!rest.is_empty()).then(|| rest.to_string()),
        },
        "import" if rest == "all" => DispatchCommand::ImportAll,
        "import" => DispatchCommand::Import,
        "theme" => match rest {
            "light" | "dark" => DispatchCommand::Theme {
                theme: rest.to_string(),
            },
            _ => DispatchCommand::Unknown {
                raw: trimmed.to_string(),
            },
        },
        "code-review" | "simplify" | "autofix-pr" | "loop" | "background" | "branch" | "btw"
        | "recap" | "issue" | "feature" | "review" | "report" | "qq" | "suspend" | "spawn"
        | "subtask" | "phase" => DispatchCommand::Session {
            name: cmd.to_string(),
            args: rest.to_string(),
        },
        "task" if !rest.is_empty() => DispatchCommand::Task {
            text: rest.to_string(),
        },
        // No target: open the picker.
        "switch" => DispatchCommand::Switch {
            target: rest.to_string(),
        },
        _ => DispatchCommand::Unknown {
            raw: trimmed.to_string(),
        },
    }
}

/// Orchestra commands the RHS reply box runs itself; every other
/// `/`-text goes to the agent. Only names no agent (Claude Code, Codex,
/// pi) has as a built-in: see the task plan's D1 before adding one.
pub const REPLY_BOX_COMMANDS: &[&str] = &[
    "report", "spawn", "subtask", "phase", "suspend", "issue", "feature", "qq",
];

/// A reply-box line that is one of `REPLY_BOX_COMMANDS`, or `/switch`, which
/// no agent has as a built-in either: (name, args).
/// None for anything else, which the caller sends to the agent.
pub fn parse_reply(input: &str) -> Option<(String, String)> {
    match parse(input) {
        DispatchCommand::Session { name, args } if REPLY_BOX_COMMANDS.contains(&name.as_str()) => {
            Some((name, args))
        }
        DispatchCommand::Switch { target } => Some(("switch".into(), target)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_is_a_session_command() {
        assert_eq!(
            parse("/phase list"),
            DispatchCommand::Session {
                name: "phase".into(),
                args: "list".into()
            }
        );
    }

    #[test]
    fn reply_box_catches_orchestra_commands() {
        for (input, name, args) in [
            ("/report it froze", "report", "it froze"),
            ("/spawn do x", "spawn", "do x"),
            ("/subtask impl do x", "subtask", "impl do x"),
            ("/phase list", "phase", "list"),
            ("/suspend", "suspend", ""),
            ("/issue x", "issue", "x"),
            ("/feature x", "feature", "x"),
            ("/qq x", "qq", "x"),
            ("/switch", "switch", ""),
            ("/switch claude:opus", "switch", "claude:opus"),
        ] {
            assert_eq!(
                parse_reply(input),
                Some((name.to_string(), args.to_string())),
                "{input}"
            );
        }
    }

    #[test]
    fn reply_box_passes_agent_commands_through() {
        for input in [
            "/model opus",
            "/loop 5m check",
            "/btw why",
            "/branch",
            "/recap",
            "/review",
            "/rename x",
            "/theme dark",
            "/code-review",
            "/simplify",
            "/bug x",
            "/compact",
            "/foo bar",
            "/claude hi",
            "/task x",
            "hello",
            "",
        ] {
            assert_eq!(parse_reply(input), None, "{input}");
        }
    }

    #[test]
    fn report_is_a_session_command() {
        assert_eq!(
            parse("/report it froze"),
            DispatchCommand::Session {
                name: "report".into(),
                args: "it froze".into()
            }
        );
    }

    #[test]
    fn bug_is_not_an_orchestra_command() {
        assert!(matches!(
            parse("/bug it froze"),
            DispatchCommand::Unknown { .. }
        ));
    }

    #[test]
    fn plain_prompt() {
        assert_eq!(
            parse("fix the login bug"),
            DispatchCommand::PlainPrompt {
                text: "fix the login bug".to_string()
            }
        );
    }

    #[test]
    fn parses_task_command() {
        assert_eq!(
            parse("/task plan add a flag"),
            DispatchCommand::Task {
                text: "plan add a flag".into()
            }
        );
        assert_eq!(
            parse("/task !fix it"),
            DispatchCommand::Task {
                text: "!fix it".into()
            }
        );
        assert_eq!(
            parse("/task"),
            DispatchCommand::Unknown {
                raw: "/task".into()
            }
        );
        assert_eq!(
            parse("/task   "),
            DispatchCommand::Unknown {
                raw: "/task".into()
            }
        );
    }

    #[test]
    fn empty_is_plain() {
        assert_eq!(
            parse(""),
            DispatchCommand::PlainPrompt {
                text: String::new()
            }
        );
        assert_eq!(
            parse("   "),
            DispatchCommand::PlainPrompt {
                text: String::new()
            }
        );
    }

    #[test]
    fn teleport_is_unknown() {
        assert!(matches!(
            parse("/teleport k8s"),
            DispatchCommand::Unknown { .. }
        ));
    }

    #[test]
    fn agent_command_is_now_unknown() {
        assert!(matches!(
            parse("/agent research-box"),
            DispatchCommand::Unknown { .. }
        ));
    }

    #[test]
    fn rename_command() {
        assert_eq!(
            parse("/rename My Researcher"),
            DispatchCommand::Rename {
                new_name: "My Researcher".to_string()
            }
        );
    }

    #[test]
    fn unknown_command_keeps_raw() {
        match parse("/frobnicate foo") {
            DispatchCommand::Unknown { raw } => assert_eq!(raw, "/frobnicate foo"),
            other => panic!("expected Unknown, got {other:?}"),
        }
    }

    #[test]
    fn backend_commands() {
        assert_eq!(
            parse("/claude fix the bug"),
            DispatchCommand::DispatchWith {
                backend: Backend::Claude,
                text: "fix the bug".into()
            }
        );
        assert_eq!(
            parse("/codex  review"),
            DispatchCommand::DispatchWith {
                backend: Backend::Codex,
                text: "review".into()
            }
        );
        assert!(matches!(parse("/claude"), DispatchCommand::Unknown { .. }));
        assert_eq!(
            parse("/backend cc"),
            DispatchCommand::SetBackend {
                backend: Backend::Claude
            }
        );
        assert!(matches!(
            parse("/backend vim"),
            DispatchCommand::Unknown { .. }
        ));
    }

    #[test]
    fn model_and_import() {
        assert_eq!(parse("/model"), DispatchCommand::Model { model: None });
        assert_eq!(
            parse("/model openrouter/qwen/qwen3-coder"),
            DispatchCommand::Model {
                model: Some("openrouter/qwen/qwen3-coder".into())
            }
        );
        assert_eq!(parse("/import"), DispatchCommand::Import);
        assert_eq!(
            parse("/switch claude:opus"),
            DispatchCommand::Switch {
                target: "claude:opus".into()
            }
        );
        assert_eq!(
            parse("/switch"),
            DispatchCommand::Switch {
                target: String::new()
            }
        );
        assert_eq!(
            parse("/loop 5m check CI"),
            DispatchCommand::Session {
                name: "loop".into(),
                args: "5m check CI".into()
            }
        );
        assert_eq!(
            parse("/recap"),
            DispatchCommand::Session {
                name: "recap".into(),
                args: String::new()
            }
        );
    }
}
