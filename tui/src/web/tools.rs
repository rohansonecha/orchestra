// web/tools.rs — A tool call for a person to read: what kind it is, a title
// of one line, and its input as text.

use std::path::Path;

use serde_json::Value;

use crate::history::{cap, Tool};

/// The longest input shown, without the note `cap` adds.
const MAX: usize = 3950;
const TITLE_MAX: usize = 160;

#[derive(Debug, PartialEq)]
pub struct Shown {
    /// "shell", "read", "write", "edit" or "other".
    pub kind: &'static str,
    pub title: String,
    pub input: String,
}

/// `cwd`: the session's directory; paths in it are shown from there.
pub fn show(tool: &Tool, cwd: &str) -> Shown {
    let (kind, title, input) = match tool {
        Tool::Shell { command } => ("shell", without_cd(&first_line(command)), command.clone()),
        Tool::Read {
            path,
            offset,
            limit,
        } => {
            let from = offset.unwrap_or(1);
            let lines = match (offset, limit) {
                (None, None) => String::new(),
                (_, Some(n)) => format!(":{from}-{}", (from + n).saturating_sub(1)),
                (_, None) => format!(":{from}-"),
            };
            ("read", short(path, cwd) + &lines, format!("{path}{lines}"))
        }
        Tool::Write { path, content } => ("write", short(path, cwd), content.clone()),
        Tool::Edit { path, edits } => ("edit", short(path, cwd), changes(edits)),
        Tool::Other { name, args } => other(name, args, cwd),
    };
    Shown {
        kind,
        title: one_line(&title),
        input: cap(&input, MAX),
    }
}

fn other(name: &str, args: &Value, cwd: &str) -> (&'static str, String, String) {
    let arg = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or("");
    let about = |what: &str, k: &str| match first_line(arg(k)) {
        t if t.is_empty() => what.to_string(),
        t => format!("{what}: {t}"),
    };
    let text = |t: &str| t.to_string();
    let (title, input) = match name {
        // One with `replace_all`.
        "Edit" | "MultiEdit" | "NotebookEdit" => {
            let path = [arg("file_path"), arg("notebook_path")].concat();
            let pair = |v: &Value| {
                let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                (s("old_string"), s("new_string") + &s("new_source"))
            };
            let edits: Vec<_> = match args.get("edits").and_then(Value::as_array) {
                Some(edits) => edits.iter().map(pair).collect(),
                None => vec![pair(args)],
            };
            return ("edit", short(&path, cwd), changes(&edits));
        }
        "apply_patch" => {
            let patch = [arg("input"), arg("patch")].concat();
            return ("edit", patched(&patch, cwd), patch);
        }
        // A cell of Codex's JavaScript.
        "codex_exec" => {
            let code = arg("code");
            if let Some(at) = code.find("*** Begin Patch") {
                return ("edit", patched(&code[at..], cwd), text(code));
            }
            return ("shell", first_line(code), text(code));
        }
        "WebSearch" | "web_search" => (about("Search the web", "query"), text(arg("query"))),
        "WebFetch" | "web_fetch" => (about("Fetch", "url"), fields(args)),
        "Agent" | "Task" | "spawn_agent" => {
            let what = match arg("description") {
                "" => [arg("prompt"), arg("message")].concat(),
                d => text(d),
            };
            let title = format!("Subagent: {}", first_line(&what));
            (title, [arg("prompt"), arg("message")].concat())
        }
        "Grep" | "Glob" | "grep" | "find" => {
            let title = about("Search files", "pattern");
            let title = match arg("path") {
                "" => title,
                p => format!("{title} in {}", short(p, cwd)),
            };
            (title, fields(args))
        }
        "ls" => (format!("List {}", short(arg("path"), cwd)), fields(args)),
        "ToolSearch" => (text("Load tools"), text(arg("query"))),
        "TodoWrite" => (text("To-do list"), steps(args, "todos", "content")),
        "update_plan" => (text("Plan"), steps(args, "plan", "step")),
        "TaskCreate" => (about("New to-do", "subject"), fields(args)),
        "TaskUpdate" => (about("Update to-do", "subject"), fields(args)),
        "ExitPlanMode" => (text("Plan ready"), text(arg("plan"))),
        "EnterPlanMode" => (text("Start planning"), String::new()),
        "Skill" => (about("Skill", "skill"), fields(args)),
        "BashOutput" | "TaskOutput" => (text("Read a background command"), fields(args)),
        "KillShell" | "TaskStop" => (text("Stop a background command"), fields(args)),
        "Monitor" => (about("Monitor", "description"), fields(args)),
        "write_stdin" => (text("Type into a running command"), text(arg("chars"))),
        "view_image" => (format!("Look at {}", short(arg("path"), cwd)), fields(args)),
        _ => (named(name, args), fields(args)),
    };
    ("other", title, input)
}

/// A tool nothing is known about: its name and its most telling argument.
fn named(name: &str, args: &Value) -> String {
    // MCP: mcp__<server>__<tool>
    let name = match name.strip_prefix("mcp__").and_then(|n| n.split_once("__")) {
        Some((server, tool)) => format!("{}: {}", words(server), words(tool)),
        None => words(name),
    };
    const TELLING: [&str; 12] = [
        "description",
        "title",
        "query",
        "command",
        "path",
        "file_path",
        "url",
        "name",
        "text",
        "message",
        "prompt",
        "id",
    ];
    let arg = TELLING
        .iter()
        .find_map(|k| args.get(*k)?.as_str().map(first_line))
        .filter(|a| !a.is_empty());
    match arg {
        Some(a) => format!("{name} · {a}"),
        None => name,
    }
}

fn words(s: &str) -> String {
    s.trim_matches('_').replace('_', " ")
}

/// Arguments as `name: value` lines; a lone text as it is.
fn fields(args: &Value) -> String {
    let Some(map) = args.as_object() else {
        return match args {
            Value::Null => String::new(),
            Value::String(s) => s.clone(),
            v => v.to_string(),
        };
    };
    let value = |v: &Value| match v {
        Value::String(s) => s.clone(),
        v @ (Value::Array(_) | Value::Object(_)) => {
            serde_json::to_string_pretty(v).unwrap_or_default()
        }
        v => v.to_string(),
    };
    if let (1, Some(Value::String(s))) = (map.len(), map.values().next()) {
        return s.clone();
    }
    let lines: Vec<String> = map
        .iter()
        .map(|(k, v)| match value(v) {
            v if v.contains('\n') => format!("{k}:\n{v}"),
            v => format!("{k}: {v}"),
        })
        .collect();
    lines.join("\n")
}

/// A to-do list or plan with a mark for each step.
fn steps(args: &Value, list: &str, text: &str) -> String {
    let lines: Vec<String> = args
        .get(list)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|s| {
            let mark = match s.get("status").and_then(Value::as_str) {
                Some("completed") => "☑",
                Some("in_progress") => "▸",
                _ => "☐",
            };
            format!(
                "{mark} {}",
                s.get(text).and_then(Value::as_str).unwrap_or("")
            )
        })
        .collect();
    lines.join("\n")
}

/// Edits as removed (`-`) and added (`+`) lines.
fn changes(edits: &[(String, String)]) -> String {
    let mark =
        |sign: &str, t: &str| -> String { t.lines().map(|l| format!("{sign}{l}\n")).collect() };
    let parts: Vec<String> = edits
        .iter()
        .map(|(old, new)| mark("-", old) + &mark("+", new))
        .collect();
    parts.join("\n")
}

/// The files a Codex patch changes.
fn patched(patch: &str, cwd: &str) -> String {
    let files: Vec<String> = patch
        .split('\n')
        // In a cell the patch can be one string with escaped line ends.
        .flat_map(|l| l.split("\\n"))
        .filter_map(|l| {
            ["*** Update File: ", "*** Add File: ", "*** Delete File: "]
                .iter()
                .find_map(|p| l.strip_prefix(p))
        })
        .map(|p| short(p.trim(), cwd))
        .collect();
    match files.is_empty() {
        true => "Edit files".to_string(),
        false => files.join(", "),
    }
}

fn short(path: &str, cwd: &str) -> String {
    let p = Path::new(path);
    match p.strip_prefix(cwd) {
        Ok(rest) if !cwd.is_empty() && rest.as_os_str().is_empty() => ".".to_string(),
        Ok(rest) if !cwd.is_empty() => rest.to_string_lossy().into_owned(),
        _ => crate::app::tilde(p),
    }
}

fn first_line(s: &str) -> String {
    let mut lines = s.lines().map(str::trim).filter(|l| !l.is_empty());
    lines.next().unwrap_or("").to_string()
}

/// `cd <dir> && cmd` starts many commands and says little.
fn without_cd(command: &str) -> String {
    match command
        .strip_prefix("cd ")
        .and_then(|c| c.split_once(" && "))
    {
        Some((_, rest)) if !rest.trim().is_empty() => rest.trim().to_string(),
        _ => command.to_string(),
    }
}

fn one_line(s: &str) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() <= TITLE_MAX {
        return s;
    }
    s.chars().take(TITLE_MAX - 1).chain(['…']).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::{from_claude_tool, from_codex_call};
    use serde_json::json;

    fn claude(name: &str, args: Value) -> (&'static str, String, String) {
        let s = show(&from_claude_tool(name, &args), "/w");
        (s.kind, s.title, s.input)
    }

    #[test]
    fn known_tools() {
        assert_eq!(
            claude("Bash", json!({"command": "\ncargo test\nls"})),
            ("shell", "cargo test".into(), "\ncargo test\nls".into())
        );
        assert_eq!(claude("Bash", json!({"command": "cd /w && ls"})).1, "ls");
        let read = json!({"file_path": "/w/src/a.rs", "offset": 10, "limit": 5});
        assert_eq!(claude("Read", read).1, "src/a.rs:10-14");
        let edit = json!({"file_path": "/w/a", "old_string": "x\ny", "new_string": "z",
            "replace_all": true});
        assert_eq!(
            claude("Edit", edit),
            ("edit", "a".into(), "-x\n-y\n+z".into())
        );
        let todo = json!({"todos": [{"content": "a", "status": "completed"}, {"content": "b"}]});
        assert_eq!(claude("TodoWrite", todo).2, "☑ a\n☐ b");
        let agent = json!({"description": "Find it", "prompt": "Look\nwell"});
        let (_, title, input) = claude("Agent", agent);
        assert_eq!(
            (title.as_str(), input.as_str()),
            ("Subagent: Find it", "Look\nwell")
        );
        assert_eq!(
            claude("WebSearch", json!({"query": "tmux"})).1,
            "Search the web: tmux"
        );
    }

    #[test]
    fn unknown_tools_get_a_readable_title() {
        let args = json!({"query": "in:inbox", "max": 5});
        let (kind, title, input) = claude("mcp__claude_ai_Gmail__search_threads", args);
        assert_eq!(kind, "other");
        assert_eq!(title, "claude ai Gmail: search threads · in:inbox");
        assert_eq!(input, "query: in:inbox\nmax: 5");
        assert_eq!(claude("Whatever", json!({})).1, "Whatever");
        assert_eq!(claude("Whatever", Value::Null).2, "");
        let long = claude("X", json!({"text": "a".repeat(9000)}));
        assert_eq!(long.1.chars().count(), TITLE_MAX);
        assert!(long.2.chars().count() <= 4000);
    }

    #[test]
    fn codex_patches_name_their_files() {
        let patch = "*** Begin Patch\n*** Update File: /w/a.rs\n@@\n-x\n+y\n*** Add File: b.rs\n+z\n*** End Patch";
        let s = show(&from_codex_call("apply_patch", patch), "/w");
        assert_eq!((s.kind, s.title.as_str()), ("edit", "a.rs, b.rs"));
        assert_eq!(s.input, patch);
        let cell = r#"tools.apply_patch("*** Begin Patch\n*** Update File: a.rs\n@@\n*** End Patch"); tools.x()"#;
        let s = show(&from_codex_call("exec", cell), "/w");
        assert_eq!((s.kind, s.title.as_str()), ("edit", "a.rs"));
        let plan = r#"{"plan":[{"step":"one","status":"in_progress"}]}"#;
        assert_eq!(
            show(&from_codex_call("update_plan", plan), "/w").input,
            "▸ one"
        );
    }
}
