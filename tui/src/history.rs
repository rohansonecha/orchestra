// history.rs — Move a conversation between agents (Claude Code, Codex, pi)
// without losing what happened in it.
//
// Every transcript is read into one neutral form (`Msg` / `Block`), and
// written back out in the target agent's own session format, so the target
// resumes it natively (`claude --resume`, `codex resume`, `pi --continue`).
//
// Tool calls are the hard part (see README "Switching agents"):
//   - The four tools that make up nearly all real use — run a shell
//     command, read, write, and edit a file — are mapped to the target's
//     own tool names and argument shapes (`Tool`), so the target model sees
//     calls it could have made itself.
//   - Anything else (web fetch, MCP tools, Codex's JavaScript `exec` cells)
//     has no safe equivalent and is kept as text describing the call.
//   - Every call is paired with a result, and every result with a call:
//     APIs reject orphans, and transcripts often contain them (interrupted
//     turns, compaction, a crash between call and result).
//   - Tool output is capped; reasoning is dropped (it is encrypted or
//     signed per provider and can't be replayed elsewhere).

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::commands::squash;
use crate::import::{claude_user_text, codex_content_text, codex_user_text, strip_tagged};
use crate::message::Message;
use crate::session::{self, Backend};

/// Per tool-result text cap when translating.
const TOOL_OUTPUT_MAX: usize = 4000;
/// Per tool-call argument cap when a call is kept as text.
const TOOL_INPUT_MAX: usize = 1500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

/// The tools every coding agent has, in neutral form.
#[derive(Debug, Clone, PartialEq)]
pub enum Tool {
    Shell {
        command: String,
    },
    Read {
        path: String,
        offset: Option<u64>,
        limit: Option<u64>,
    },
    Write {
        path: String,
        content: String,
    },
    Edit {
        path: String,
        edits: Vec<(String, String)>,
    },
    /// No neutral equivalent; `name`/`args` are the source agent's own.
    Other {
        name: String,
        args: Value,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Block {
    Text(String),
    Call {
        id: String,
        tool: Tool,
    },
    Result {
        id: String,
        output: String,
        is_error: bool,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Msg {
    pub role: Role,
    pub blocks: Vec<Block>,
}

// ---------------------------------------------------------------------------
// Tool mapping
// ---------------------------------------------------------------------------

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(Value::as_str).map(str::to_string)
}
fn n(v: &Value, k: &str) -> Option<u64> {
    v.get(k).and_then(Value::as_u64)
}

pub fn from_claude_tool(name: &str, input: &Value) -> Tool {
    let other = || Tool::Other {
        name: name.to_string(),
        args: input.clone(),
    };
    match name {
        "Bash" => s(input, "command")
            .map(|command| Tool::Shell { command })
            .unwrap_or_else(other),
        "Read" => match s(input, "file_path") {
            Some(path) => Tool::Read {
                path,
                offset: n(input, "offset"),
                limit: n(input, "limit"),
            },
            None => other(),
        },
        "Write" => match (s(input, "file_path"), s(input, "content")) {
            (Some(path), Some(content)) => Tool::Write { path, content },
            _ => other(),
        },
        "Edit" => match (
            s(input, "file_path"),
            s(input, "old_string"),
            s(input, "new_string"),
        ) {
            // replace_all has no equivalent elsewhere; keep it as-is.
            (Some(path), Some(o), Some(nw))
                if input.get("replace_all").and_then(Value::as_bool) != Some(true) =>
            {
                Tool::Edit {
                    path,
                    edits: vec![(o, nw)],
                }
            }
            _ => other(),
        },
        _ => other(),
    }
}

pub fn to_claude_tool(t: &Tool) -> (String, Value) {
    match t {
        Tool::Shell { command } => ("Bash".into(), json!({"command": command})),
        Tool::Read {
            path,
            offset,
            limit,
        } => {
            let mut v = json!({"file_path": path});
            if let Some(o) = offset {
                v["offset"] = json!(o);
            }
            if let Some(l) = limit {
                v["limit"] = json!(l);
            }
            ("Read".into(), v)
        }
        Tool::Write { path, content } => (
            "Write".into(),
            json!({"file_path": path, "content": content}),
        ),
        // Multi-edit calls are split into one Edit per change by the writer.
        Tool::Edit { path, edits } => (
            "Edit".into(),
            json!({"file_path": path, "old_string": edits[0].0, "new_string": edits[0].1}),
        ),
        Tool::Other { name, args } => (name.clone(), args.clone()),
    }
}

pub fn from_pi_tool(name: &str, args: &Value) -> Tool {
    let other = || Tool::Other {
        name: name.to_string(),
        args: args.clone(),
    };
    match name {
        "bash" => s(args, "command")
            .map(|command| Tool::Shell { command })
            .unwrap_or_else(other),
        "read" => match s(args, "path") {
            Some(path) => Tool::Read {
                path,
                offset: n(args, "offset"),
                limit: n(args, "limit"),
            },
            None => other(),
        },
        "write" => match (s(args, "path"), s(args, "content")) {
            (Some(path), Some(content)) => Tool::Write { path, content },
            _ => other(),
        },
        "edit" => {
            let edits: Option<Vec<(String, String)>> =
                args.get("edits").and_then(Value::as_array).map(|a| {
                    a.iter()
                        .filter_map(|e| Some((s(e, "oldText")?, s(e, "newText")?)))
                        .collect()
                });
            match (s(args, "path"), edits) {
                (Some(path), Some(edits)) if !edits.is_empty() => Tool::Edit { path, edits },
                _ => other(),
            }
        }
        _ => other(),
    }
}

pub fn to_pi_tool(t: &Tool) -> (String, Value) {
    match t {
        Tool::Shell { command } => ("bash".into(), json!({"command": command})),
        Tool::Read {
            path,
            offset,
            limit,
        } => {
            let mut v = json!({"path": path});
            if let Some(o) = offset {
                v["offset"] = json!(o);
            }
            if let Some(l) = limit {
                v["limit"] = json!(l);
            }
            ("read".into(), v)
        }
        Tool::Write { path, content } => {
            ("write".into(), json!({"path": path, "content": content}))
        }
        Tool::Edit { path, edits } => (
            "edit".into(),
            json!({"path": path, "edits": edits.iter().map(|(o, n)| json!({"oldText": o, "newText": n})).collect::<Vec<_>>()}),
        ),
        Tool::Other { name, args } => (name.clone(), args.clone()),
    }
}

/// Codex's `exec` tool takes JavaScript (`text(await tools.exec_command({cmd:
/// "ls"}))`). A cell that is just one exec_command call is a shell command;
/// anything else stays as code.
pub fn from_codex_call(name: &str, raw: &str) -> Tool {
    if name == "exec" {
        if let Some(cmd) = single_exec_command(raw) {
            return Tool::Shell { command: cmd };
        }
        return Tool::Other {
            name: "codex_exec".into(),
            args: json!({"code": raw}),
        };
    }
    let args: Value = serde_json::from_str(raw).unwrap_or_else(|_| json!({"input": raw}));
    match name {
        "shell" | "exec_command" | "container.exec" => {
            let cmd = match args.get("command").or_else(|| args.get("cmd")) {
                Some(Value::String(c)) => Some(c.clone()),
                // ["bash", "-lc", "ls"] → the script part.
                Some(Value::Array(a)) => {
                    let parts: Vec<&str> = a.iter().filter_map(Value::as_str).collect();
                    match parts.as_slice() {
                        [sh, flag, script] if sh.ends_with("sh") && flag.starts_with('-') => {
                            Some(script.to_string())
                        }
                        _ => Some(parts.join(" ")),
                    }
                }
                _ => None,
            };
            cmd.map(|command| Tool::Shell { command })
                .unwrap_or(Tool::Other {
                    name: name.to_string(),
                    args,
                })
        }
        _ => Tool::Other {
            name: name.to_string(),
            args,
        },
    }
}

/// `cmd` of a JS cell that contains exactly one `tools.exec_command({...})`.
fn single_exec_command(code: &str) -> Option<String> {
    if code.matches("tools.").count() != 1 {
        return None;
    }
    let rest = &code[code.find("tools.exec_command(")?..];
    // `cmd:` or `"cmd":`, then the string literal.
    let after = &rest[rest.find("cmd")? + 3..];
    let after = after.strip_prefix('"').unwrap_or(after).trim_start();
    let after = after.strip_prefix(':')?.trim_start();
    parse_js_string(after)
}

/// Parse a leading JS/JSON string literal ("..", '..' or `..`).
fn parse_js_string(s: &str) -> Option<String> {
    let mut chars = s.chars();
    let quote = chars.next()?;
    if !matches!(quote, '"' | '\'' | '`') {
        return None;
    }
    let mut out = String::new();
    let mut esc = false;
    for c in chars {
        if esc {
            out.push(match c {
                'n' => '\n',
                't' => '\t',
                'r' => '\r',
                other => other,
            });
            esc = false;
        } else if c == '\\' {
            esc = true;
        } else if c == quote {
            return Some(out);
        } else {
            out.push(c);
        }
    }
    None
}

/// A call rendered as text, for targets that can't take it as a real call.
fn call_as_text(t: &Tool, source_name: impl Fn(&Tool) -> String) -> String {
    let (name, args) = match t {
        Tool::Other { name, args } => (name.clone(), args.clone()),
        other => (source_name(other), to_claude_tool(other).1),
    };
    let args = match &args {
        Value::Object(m) if m.len() == 1 && m.contains_key("code") => {
            m["code"].as_str().unwrap_or("").to_string()
        }
        Value::Object(m) if m.len() == 1 && m.contains_key("command") => {
            m["command"].as_str().unwrap_or("").to_string()
        }
        v => v.to_string(),
    };
    format!("[called {name}] {}", cap(&args, TOOL_INPUT_MAX))
}

fn neutral_name(t: &Tool) -> String {
    match t {
        Tool::Shell { .. } => "shell".into(),
        Tool::Read { .. } => "read_file".into(),
        Tool::Write { .. } => "write_file".into(),
        Tool::Edit { .. } => "edit_file".into(),
        Tool::Other { name, .. } => name.clone(),
    }
}

pub fn cap(s: &str, max: usize) -> String {
    let s = s.trim_end();
    if s.chars().count() <= max {
        return s.to_string();
    }
    // Keep head and tail: errors and summaries tend to be at the end.
    let head: String = s.chars().take(max * 2 / 3).collect();
    let tail: String = s
        .chars()
        .rev()
        .take(max / 3)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!(
        "{head}\n… [{} chars omitted] …\n{tail}",
        s.chars().count() - head.chars().count() - tail.chars().count()
    )
}

// ---------------------------------------------------------------------------
// Building + cleaning a history
// ---------------------------------------------------------------------------

fn push(msgs: &mut Vec<Msg>, role: Role, block: Block) {
    if let Block::Text(t) = &block {
        if t.trim().is_empty() {
            return;
        }
    }
    match msgs.last_mut() {
        Some(m) if m.role == role => m.blocks.push(block),
        _ => msgs.push(Msg {
            role,
            blocks: vec![block],
        }),
    }
}

/// Make the history valid for any API: every call answered, every result
/// preceded by its call, results directly after the assistant turn that
/// made the calls, and strict user/assistant alternation starting with a
/// user turn.
pub fn normalize(msgs: Vec<Msg>) -> Vec<Msg> {
    let mut out: Vec<Msg> = Vec::new();
    let mut pending: Vec<String> = Vec::new();
    let mut known: HashSet<String> = HashSet::new();
    for m in msgs {
        match m.role {
            Role::Assistant => {
                // Calls left unanswered by the previous assistant turn.
                if !pending.is_empty() {
                    for id in pending.drain(..) {
                        push(
                            &mut out,
                            Role::User,
                            Block::Result {
                                id,
                                output: "[no result recorded]".into(),
                                is_error: true,
                            },
                        );
                    }
                }
                for b in m.blocks {
                    if let Block::Call { id, .. } = &b {
                        known.insert(id.clone());
                        pending.push(id.clone());
                    }
                    if matches!(b, Block::Result { .. }) {
                        continue;
                    }
                    push(&mut out, Role::Assistant, b);
                }
            }
            Role::User => {
                let (results, rest): (Vec<Block>, Vec<Block>) = m
                    .blocks
                    .into_iter()
                    .partition(|b| matches!(b, Block::Result { .. }));
                let mut answered = Vec::new();
                for r in results {
                    let Block::Result {
                        id,
                        output,
                        is_error,
                    } = r
                    else {
                        continue;
                    };
                    if pending.contains(&id) {
                        answered.push(id.clone());
                        push(
                            &mut out,
                            Role::User,
                            Block::Result {
                                id,
                                output,
                                is_error,
                            },
                        );
                    } else if !known.contains(&id) {
                        // A result whose call was lost (compaction cut):
                        // keep what it said, as text.
                        push(
                            &mut out,
                            Role::User,
                            Block::Text(format!("[tool result] {}", cap(&output, TOOL_OUTPUT_MAX))),
                        );
                    }
                }
                pending.retain(|p| !answered.contains(p));
                if !rest.is_empty() {
                    for id in pending.drain(..) {
                        push(
                            &mut out,
                            Role::User,
                            Block::Result {
                                id,
                                output: "[no result recorded]".into(),
                                is_error: true,
                            },
                        );
                    }
                    for b in rest {
                        push(&mut out, Role::User, b);
                    }
                }
            }
        }
    }
    for id in pending.drain(..) {
        push(
            &mut out,
            Role::User,
            Block::Result {
                id,
                output: "[no result recorded]".into(),
                is_error: true,
            },
        );
    }
    // Must start on a user turn with text.
    while out.first().is_some_and(|m| m.role != Role::User) {
        out.remove(0);
    }
    out
}

fn msg_chars(m: &Msg) -> usize {
    m.blocks
        .iter()
        .map(|b| match b {
            Block::Text(t) => t.len(),
            Block::Result { output, .. } => output.len().min(TOOL_OUTPUT_MAX),
            Block::Call { tool, .. } => to_claude_tool(tool)
                .1
                .to_string()
                .len()
                .min(TOOL_INPUT_MAX * 4),
        })
        .sum()
}

fn is_prompt(m: &Msg) -> bool {
    m.role == Role::User && m.blocks.iter().any(|b| matches!(b, Block::Text(_)))
}

/// Keep the first prompt plus the latest turns that fit `max_chars`,
/// cutting only at a user prompt so no call loses its result.
pub fn fit_budget(msgs: Vec<Msg>, max_chars: usize) -> Vec<Msg> {
    let total: usize = msgs.iter().map(msg_chars).sum();
    if total <= max_chars || msgs.len() < 4 {
        return msgs;
    }
    let first_len = msg_chars(&msgs[0]);
    let mut budget = max_chars.saturating_sub(first_len);
    let mut start = msgs.len();
    let mut i = msgs.len();
    while i > 1 {
        i -= 1;
        let c = msg_chars(&msgs[i]);
        if c > budget {
            break;
        }
        budget -= c;
        if is_prompt(&msgs[i]) {
            start = i;
        }
    }
    if start >= msgs.len() {
        // Even the last exchange doesn't fit; keep the last prompt onward.
        start = msgs
            .iter()
            .rposition(is_prompt)
            .unwrap_or(msgs.len() - 1)
            .max(1);
    }
    let dropped = start - 1;
    let mut out = vec![msgs[0].clone()];
    out.push(Msg {
        role: Role::Assistant,
        blocks: vec![Block::Text(format!(
            "[… {dropped} earlier messages omitted to fit this model's context]"
        ))],
    });
    out.extend(msgs.into_iter().skip(start));
    out
}

// ---------------------------------------------------------------------------
// Readers
// ---------------------------------------------------------------------------

fn read_lines(path: &Path) -> std::io::Result<Vec<Value>> {
    let f = std::fs::File::open(path)?;
    Ok(BufReader::new(f)
        .lines()
        .map_while(Result::ok)
        .map(|l| serde_json::from_str(&l).unwrap_or(Value::Null))
        .collect())
}

/// Number of lines, counting newline bytes (no per-line allocation; fast
/// on the 100 MB transcripts long Claude Code sessions reach).
pub fn line_count(path: &Path) -> usize {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(path) else {
        return 0;
    };
    let mut buf = vec![0u8; 1 << 20];
    let mut n = 0;
    while let Ok(k) = f.read(&mut buf) {
        if k == 0 {
            break;
        }
        n += buf[..k].iter().filter(|&&b| b == b'\n').count();
    }
    n
}

/// The last lines of a file as JSON, reading only its final `bytes`.
fn tail_values(path: &Path, bytes: u64) -> Vec<Value> {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(bytes);
    if f.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut data = Vec::new();
    let _ = f.read_to_end(&mut data);
    let text = String::from_utf8_lossy(&data);
    let mut lines: Vec<&str> = text.lines().collect();
    if start > 0 && !lines.is_empty() {
        lines.remove(0); // partial first line
    }
    lines
        .iter()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

fn result_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .map(|p| match p.get("type").and_then(Value::as_str) {
                Some("image") | Some("input_image") => "[image omitted]".to_string(),
                _ => p
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Who a transcript is read for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reader {
    /// Another agent (model switch, side question): only what the agent
    /// still has in context, so after a compaction the summary and later.
    Agent,
    /// A person (Kanban preview, PWA): every message, with each compaction
    /// shown as a `COMPACTED` marker instead of the summary text.
    Human,
}

/// Text of the user message `Reader::Human` puts where a compaction was.
pub const COMPACTED: &str = "[orchestra: conversation compacted]";

/// Claude Code transcript, from line `from` on (0 = everything; earlier
/// lines are a segment that was already translated in).
#[cfg(test)]
pub fn read_claude(path: &Path, from: usize) -> std::io::Result<Vec<Msg>> {
    read_claude_for(path, from, Reader::Agent)
}

pub fn read_claude_for(path: &Path, from: usize, reader: Reader) -> std::io::Result<Vec<Msg>> {
    let mut claude = ClaudeLog::new(reader, None);
    for e in read_lines(path)?.iter().skip(from) {
        claude.line(e, 0);
    }
    claude.log.take(&mut claude.held);
    Ok(claude.log.msgs)
}

/// Where a block stands in its transcript.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mark {
    /// What the caller passed with the line, such as where it starts.
    pub line: u64,
    /// When the line was written, unix seconds.
    pub at: Option<u64>,
}

/// A conversation read line by line, so a reader that follows a growing
/// transcript need not start over.
#[derive(Default)]
pub struct Log {
    pub msgs: Vec<Msg>,
    /// One for each block of `msgs`.
    pub marks: Vec<Vec<Mark>>,
    now: Mark,
    /// The longest text kept of a call or its output; None keeps it all.
    max: Option<usize>,
}

impl Log {
    fn at_line(&mut self, e: &Value, line: u64) {
        let at = e
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            .map(|d| d.timestamp().max(0) as u64);
        self.now = Mark { line, at };
    }

    fn push(&mut self, role: Role, mut block: Block) {
        if let Some(max) = self.max {
            shorten(&mut block, max);
        }
        push(&mut self.msgs, role, block);
        self.marks.resize(self.msgs.len(), Vec::new());
        if let (Some(m), Some(marks)) = (self.msgs.last(), self.marks.last_mut()) {
            marks.resize(m.blocks.len(), self.now);
        }
    }

    /// The messages `held` back, now in their place.
    fn take(&mut self, held: &mut Vec<(Mark, String)>) {
        let now = self.now;
        for (mark, text) in held.drain(..) {
            self.now = mark;
            self.push(Role::User, Block::Text(text));
        }
        self.now = now;
    }

    fn cut(&mut self, cut: Cut) {
        cut_at(&mut self.msgs, cut);
        self.marks.truncate(cut.0);
        if let Some(m) = self.marks.last_mut() {
            m.truncate(cut.1);
        }
    }

    fn clear(&mut self) {
        self.cut((0, 0));
    }
}

/// Cut the long texts of a call or a result to `max` characters.
fn shorten(block: &mut Block, max: usize) {
    let short = |t: &mut String| {
        if t.len() > max {
            *t = cap(t, max);
        }
    };
    match block {
        Block::Result { output, .. } => short(output),
        Block::Call { tool, .. } => match tool {
            Tool::Shell { command } => short(command),
            Tool::Write { content, .. } => short(content),
            Tool::Edit { edits, .. } => edits.iter_mut().for_each(|(old, new)| {
                short(old);
                short(new);
            }),
            Tool::Read { .. } | Tool::Other { .. } => {}
        },
        Block::Text(_) => {}
    }
}

/// The row of a `!` command's output with what is between its tags as a
/// terminal leaves it. The tags are cut off first: a `\r` would take the one
/// on its line away.
fn plain_command_output(row: &str) -> String {
    const TAGS: [&str; 4] = [
        "<bash-stdout>",
        "</bash-stdout>",
        "<bash-stderr>",
        "</bash-stderr>",
    ];
    let mut out = String::new();
    let mut rest = row;
    while let Some((at, tag)) = TAGS
        .iter()
        .filter_map(|tag| Some((rest.find(tag)?, tag)))
        .min()
    {
        out.push_str(&session::plain_output(&rest[..at]));
        out.push_str(tag);
        rest = &rest[at + tag.len()..];
    }
    out + &session::plain_output(rest)
}

/// Reads a Claude Code transcript.
pub struct ClaudeLog {
    pub log: Log,
    /// Messages typed while the agent was mid-turn. Claude Code records them
    /// as attachments just before the tool result they rode in with; hold
    /// them until that result is placed so calls stay next to their results.
    pub held: Vec<(Mark, String)>,
    /// Where each prompt's text began, keyed by its parent row. A second
    /// prompt with the same parent replaces the first: Esc before any reply
    /// (or /rewind) puts the prompt back in the box, and what is sent next
    /// forks from the same parent. Only the newest branch is the
    /// conversation, so the old one is cut.
    forks: HashMap<String, Cut>,
    reader: Reader,
}

impl ClaudeLog {
    pub fn new(reader: Reader, max: Option<usize>) -> Self {
        Self {
            log: Log {
                max,
                ..Log::default()
            },
            held: Vec::new(),
            forks: HashMap::new(),
            reader,
        }
    }

    /// The paste tags are for the model; a person sees the text.
    fn user_text(&self, t: String) -> String {
        match self.reader {
            Reader::Agent => t,
            // A command's output: without colours, and of a progress bar its end.
            Reader::Human if t.starts_with("<bash-std") => plain_command_output(&t),
            Reader::Human => Message::from_transcript(&t).plain().trim().to_string(),
        }
    }

    /// Take in the next line, `line` being its mark.
    pub fn line(&mut self, e: &Value, line: u64) {
        let kind = e.get("type").and_then(Value::as_str);
        if !matches!(kind, Some("user" | "assistant" | "attachment"))
            || e.get("isSidechain").and_then(Value::as_bool) == Some(true)
        {
            return;
        }
        self.log.at_line(e, line);
        let content = e.pointer("/message/content").unwrap_or(&Value::Null);
        match kind {
            Some("attachment") => {
                if let Some(t) = queued_prompt(e) {
                    self.held.push((self.log.now, self.user_text(t)));
                }
            }
            Some("user") => self.user(e, content),
            _ => {
                self.log.take(&mut self.held);
                self.assistant(content);
            }
        }
    }

    fn user(&mut self, e: &Value, content: &Value) {
        if e.get("isCompactSummary").and_then(Value::as_bool) == Some(true) {
            let text = match self.reader {
                Reader::Agent => {
                    // What came before is no longer in its context.
                    self.log.clear();
                    self.held.clear();
                    self.forks.clear();
                    result_text(content)
                }
                Reader::Human => COMPACTED.to_string(),
            };
            self.log.push(Role::User, Block::Text(text));
            return;
        }
        if let Some(t) = claude_user_text(e) {
            let parent = e
                .get("parentUuid")
                .and_then(Value::as_str)
                .filter(|_| !has_tool_result(content));
            if let Some(parent) = parent {
                if let Some(&cut) = self.forks.get(parent) {
                    self.log.cut(cut);
                    self.held.clear();
                    self.forks.retain(|_, c| *c <= cut);
                } else {
                    let cut = cut_point(&self.log.msgs);
                    self.forks.insert(parent.to_string(), cut);
                }
            }
            let t = self.user_text(t);
            self.log.push(Role::User, Block::Text(t));
        }
        for p in content.as_array().into_iter().flatten() {
            match p.get("type").and_then(Value::as_str) {
                Some("tool_result") => {
                    let output = strip_tagged(
                        &result_text(p.get("content").unwrap_or(&Value::Null)),
                        "system-reminder",
                    );
                    self.log.push(
                        Role::User,
                        Block::Result {
                            id: s(p, "tool_use_id").unwrap_or_default(),
                            output,
                            is_error: p.get("is_error").and_then(Value::as_bool) == Some(true),
                        },
                    );
                }
                Some("image") => self
                    .log
                    .push(Role::User, Block::Text("[image omitted]".into())),
                _ => {}
            }
        }
        self.log.take(&mut self.held);
    }

    fn assistant(&mut self, content: &Value) {
        for p in content.as_array().into_iter().flatten() {
            match p.get("type").and_then(Value::as_str) {
                Some("text") => self.log.push(
                    Role::Assistant,
                    Block::Text(s(p, "text").unwrap_or_default()),
                ),
                Some("tool_use") => {
                    let name = s(p, "name").unwrap_or_default();
                    let tool = from_claude_tool(&name, p.get("input").unwrap_or(&Value::Null));
                    self.log.push(
                        Role::Assistant,
                        Block::Call {
                            id: s(p, "id").unwrap_or_default(),
                            tool,
                        },
                    );
                }
                _ => {}
            }
        }
    }
}

/// A position in a message list: how many messages, and how many blocks
/// of the last one.
type Cut = (usize, usize);

fn has_tool_result(content: &Value) -> bool {
    content.as_array().is_some_and(|a| {
        a.iter()
            .any(|p| p.get("type").and_then(Value::as_str) == Some("tool_result"))
    })
}

fn cut_point(msgs: &[Msg]) -> Cut {
    (msgs.len(), msgs.last().map_or(0, |m| m.blocks.len()))
}

/// Drop everything after `cut` (see `cut_point`).
fn cut_at(msgs: &mut Vec<Msg>, (n, blocks): Cut) {
    msgs.truncate(n);
    if let Some(m) = msgs.last_mut() {
        m.blocks.truncate(blocks);
    }
}

/// The start of the prompt that names a file with the lost messages, for
/// messages too long for an argument.
pub const QUEUE_FILE: &str = "My messages that waited when you were restarted are in the file ";

/// How old a lost message may be to be sent again, as in the outbox.
const UNSENT_SECS: u64 = 7 * 24 * 3600;

/// Messages the user sent to a busy Claude Code session that it has not
/// taken in yet, oldest first. Claude Code logs each as an `enqueue` when
/// it is sent and closes it with a `remove` (taken in, or taken back for
/// editing), `popAll`, or a `dequeue` and then the prompt's own row. Its queue
/// is only in memory: a message still here when it ends is lost, until
/// `orchestra claude-open` sends it again, or a switch hands it to the next
/// agent (`claude_unsent`).
pub fn claude_pending(path: &Path) -> Vec<String> {
    claude_queue(path, 0).pending()
}

/// `claude_pending` of a Claude Code that has ended, to send again: only what
/// was sent after the first `from` lines and in the 7 days before `now` (unix
/// seconds).
pub fn claude_unsent(path: &Path, from: usize, now: u64) -> Vec<String> {
    let recent = |q: &&Queued| {
        chrono::DateTime::parse_from_rfc3339(&q.at)
            .is_ok_and(|t| t.timestamp() >= now.saturating_sub(UNSENT_SECS) as i64)
    };
    let queue = claude_queue(path, from);
    queue
        .typed()
        .filter(recent)
        .map(|q| q.text.clone())
        .collect()
}

/// The text of a `user` row of pi or Codex, its text blocks joined with a
/// newline; None for any other row.
pub fn user_row_text(row: &Value) -> Option<String> {
    let (message, block) = match row.get("type")?.as_str()? {
        "message" => (row.get("message")?, "text"),
        "response_item" => {
            let payload = row.get("payload")?;
            if payload.get("type")?.as_str()? != "message" {
                return None;
            }
            (payload, "input_text")
        }
        _ => return None,
    };
    if message.get("role")?.as_str()? != "user" {
        return None;
    }
    match message.get("content")? {
        Value::String(text) => Some(text.clone()),
        Value::Array(blocks) => {
            let texts = blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some(block))
                .filter_map(|b| b.get("text").and_then(Value::as_str));
            Some(texts.collect::<Vec<_>>().join("\n"))
        }
        _ => None,
    }
}

/// What a row of Claude Code's transcript says about messages typed into it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Told {
    /// It has this text, in its conversation or by name in its queue.
    Has(String),
    /// Up put all of its queue back into the input box.
    TakenBack,
}

/// `Told` of one row of Claude Code's transcript; None when it says nothing.
pub fn claude_row(row: &Value) -> Option<Told> {
    let field = |k: &str| row.get(k).and_then(Value::as_str);
    match (field("type")?, field("operation")) {
        ("user", _) => prompt_text(row).map(Told::Has),
        ("queue-operation", Some("enqueue")) => {
            let text = field("content").filter(|t| !t.trim().is_empty())?;
            Some(Told::Has(text.into()))
        }
        ("queue-operation", Some("popAll")) => Some(Told::TakenBack),
        ("attachment", _) => queued_prompt(row).map(Told::Has),
        _ => None,
    }
}

/// Whether the row puts a message in Claude Code's queue without its text, as
/// for one sent while a `!` command or `/compact` runs.
pub fn queued_without_text(row: &Value) -> bool {
    let field = |k: &str| row.get(k).and_then(Value::as_str);
    field("type") == Some("queue-operation")
        && field("operation") == Some("enqueue")
        && field("content").is_none_or(|t| t.trim().is_empty())
}

/// The prompt that sends `texts` again: one message, a blank line between
/// them. Several never start with a command, which would take the rest as its
/// arguments.
pub fn resend_text(texts: &[String]) -> String {
    let joined = texts.join("\n\n");
    if texts.len() > 1 && joined.starts_with(['/', '!']) {
        return format!("Sent before you were restarted:\n\n{joined}");
    }
    joined
}

fn claude_queue(path: &Path, from: usize) -> ClaudeQueue {
    let mut queue = ClaudeQueue::default();
    for e in read_lines(path).unwrap_or_default().iter().skip(from) {
        queue.line(e);
    }
    queue
}

/// `claude_pending`, line by line. It takes every row of the transcript: a
/// prompt's row says which messages Claude Code took in, also the ones that
/// orchestra sent again after a restart.
#[derive(Default)]
pub struct ClaudeQueue {
    /// Also what the user did not type (task notifications).
    open: Vec<Queued>,
    /// A `dequeue` whose prompt row has not come yet.
    dequeued: bool,
}

struct Queued {
    text: String,
    /// The row's `timestamp`; empty when it has none.
    at: String,
}

impl ClaudeQueue {
    pub fn line(&mut self, e: &Value) {
        match e.get("type").and_then(Value::as_str) {
            Some("queue-operation") => self.operation(e),
            Some("user") => {
                if let Some(text) = prompt_text(e) {
                    self.prompt(&text, &timestamp(e));
                }
            }
            _ => {}
        }
    }

    fn operation(&mut self, e: &Value) {
        let content = e
            .get("content")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        match e.get("operation").and_then(Value::as_str) {
            Some("enqueue") => self.open.push(Queued {
                text: content.to_string(),
                at: timestamp(e),
            }),
            Some("remove") => {
                let same = self.open.iter().position(|q| q.text == content);
                let other = || self.open.iter().position(|q| !is_typed(&q.text));
                if let Some(p) = same.or_else(other) {
                    self.open.remove(p);
                }
            }
            // The prompt's row says which entry it was.
            Some("dequeue") => self.dequeued = true,
            Some("popAll") => self.open.clear(),
            _ => {}
        }
    }

    /// Close what the prompt `text`, written at `at`, took in.
    fn prompt(&mut self, text: &str, at: &str) {
        let dequeued = std::mem::take(&mut self.dequeued);
        let got = squash(text);
        let typed = self.pending();
        // Messages over 7 days old are not sent again, so it can hold only
        // the last ones.
        let resent = || {
            got.starts_with(&squash(QUEUE_FILE))
                || (0..typed.len()).any(|from| got == squash(&resend_text(&typed[from..])))
        };
        // A command's row names it. One sent again often has no `dequeue`.
        let command = text
            .split_once("<command-name>")
            .and_then(|(_, rest)| rest.split_once("</command-name>"))
            .map(|(name, _)| name.trim());
        let ran = |q: &Queued| {
            command.is_some() && is_typed(&q.text) && q.text.split_whitespace().next() == command
        };
        if let Some(p) = self.open.iter().position(|q| squash(&q.text) == got) {
            let closed = self.open.remove(p);
            if dequeued && is_typed(&closed.text) {
                self.close_empty();
            }
        } else if let Some(p) = self.open.iter().position(ran) {
            self.open.remove(p);
            if dequeued {
                self.close_empty();
            }
        } else if !typed.is_empty() && resent() {
            self.open.retain(|q| !is_typed(&q.text));
            if dequeued {
                self.close_empty();
            }
        } else if dequeued {
            // A slash command's row differs from what was typed.
            if !self.open.is_empty() {
                self.open.remove(0);
            }
        } else if !text.starts_with('<') {
            // Lost at an earlier restart: a live queue goes in first.
            self.open.retain(|q| q.at.as_str() >= at);
        }
    }

    /// Close the entry of a prompt that was an argument: Claude Code logs its
    /// `enqueue` without the text.
    fn close_empty(&mut self) {
        if let Some(p) = self.open.iter().position(|q| q.text.is_empty()) {
            self.open.remove(p);
        }
    }

    fn typed(&self) -> impl Iterator<Item = &Queued> {
        self.open.iter().filter(|q| is_typed(&q.text))
    }

    pub fn pending(&self) -> Vec<String> {
        self.typed().map(|q| q.text.clone()).collect()
    }
}

fn timestamp(e: &Value) -> String {
    s(e, "timestamp").unwrap_or_default()
}

/// The text of a `user` row that is a prompt: not a tool's result, nor a row
/// Claude Code adds itself, such as `[Request interrupted by user]` after Esc,
/// which comes between a `dequeue` and the row of its prompt.
fn prompt_text(e: &Value) -> Option<String> {
    let is = |k: &str| e.get(k).and_then(Value::as_bool) == Some(true);
    if is("isMeta") || is("isSidechain") || is("isCompactSummary") {
        return None;
    }
    let content = e.pointer("/message/content")?;
    if has_tool_result(content) {
        return None;
    }
    let text = match content {
        Value::String(t) => t.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    let text = text.trim();
    (!text.starts_with(CLAUDE_INTERRUPT)).then(|| text.to_string())
}

/// The `operation` of the newest queue-operation entry in a Claude Code
/// transcript ("enqueue", "remove", "dequeue", "popAll"), if any.
pub fn claude_last_queue_op(path: &Path) -> Option<String> {
    let lines = read_lines(path).ok()?;
    lines
        .iter()
        .rev()
        .find(|e| e.get("type").and_then(Value::as_str) == Some("queue-operation"))
        .and_then(|e| e.get("operation").and_then(Value::as_str))
        .map(str::to_string)
}

/// Whether the user typed this text of an `enqueue` (it is not a task
/// notification or agent message, which also pass through the queue, nor a
/// `!` command that ran or the note of an interrupt, which Claude Code queues
/// itself when a message waited at an interrupt).
fn is_typed(text: &str) -> bool {
    !(text.is_empty()
        || text.starts_with("<task-notification")
        || text.starts_with("<agent-message")
        || text.starts_with("<system")
        || text.starts_with("<bash-")
        || text.starts_with(CLAUDE_INTERRUPT))
}

/// The text of a message the user typed while Claude Code was mid-turn
/// (an `attachment` of type `queued_command` in prompt mode).
fn queued_prompt(e: &Value) -> Option<String> {
    let a = e.get("attachment")?;
    if a.get("type").and_then(Value::as_str) != Some("queued_command") {
        return None;
    }
    if a.get("commandMode")
        .and_then(Value::as_str)
        .is_some_and(|m| m != "prompt")
    {
        return None;
    }
    let t = a.get("prompt").and_then(Value::as_str)?.trim();
    (!t.is_empty()).then(|| t.to_string())
}

pub fn read_codex(path: &Path, from: usize) -> std::io::Result<Vec<Msg>> {
    let mut codex = CodexLog::new(false, None);
    for e in read_lines(path)?.iter().skip(from) {
        codex.line(e, 0);
    }
    Ok(codex.log.msgs)
}

/// Reads a Codex transcript.
pub struct CodexLog {
    pub log: Log,
    /// Keep what came before a compaction, with `COMPACTED` where it was.
    whole: bool,
}

impl CodexLog {
    pub fn new(whole: bool, max: Option<usize>) -> Self {
        Self {
            log: Log {
                max,
                ..Log::default()
            },
            whole,
        }
    }

    /// Take in the next line, `line` being its mark.
    pub fn line(&mut self, e: &Value, line: u64) {
        self.log.at_line(e, line);
        match e.get("type").and_then(Value::as_str) {
            Some("response_item") => {
                if let Some(p) = e.get("payload") {
                    self.item(p);
                }
            }
            Some("compacted") if self.whole => {
                self.log
                    .push(Role::User, Block::Text(COMPACTED.to_string()));
            }
            Some("compacted") => {
                self.log.clear();
                self.log.push(Role::User, Block::Text(
                    "[Earlier conversation was compacted by Codex; its summary is not readable outside Codex.]".into(),
                ));
                for p in e
                    .pointer("/payload/replacement_history")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    self.item(p);
                }
            }
            _ => {}
        }
    }

    fn item(&mut self, p: &Value) {
        let wrapper = json!({"type": "response_item", "payload": p});
        let id = s(p, "call_id").unwrap_or_default();
        match p.get("type").and_then(Value::as_str) {
            Some("message") => match p.get("role").and_then(Value::as_str) {
                Some("user") => {
                    if let Some(t) = codex_user_text(&wrapper) {
                        self.log.push(Role::User, Block::Text(t));
                    }
                }
                Some("assistant") => self
                    .log
                    .push(Role::Assistant, Block::Text(codex_content_text(p))),
                _ => {}
            },
            Some(kind @ ("function_call" | "custom_tool_call")) => {
                let raw = match kind {
                    "function_call" => "arguments",
                    _ => "input",
                };
                let tool = from_codex_call(
                    &s(p, "name").unwrap_or_default(),
                    &s(p, raw).unwrap_or_default(),
                );
                self.log.push(Role::Assistant, Block::Call { id, tool });
            }
            Some("function_call_output" | "custom_tool_call_output") => {
                let output = result_text(p.get("output").unwrap_or(&Value::Null));
                self.log.push(
                    Role::User,
                    Block::Result {
                        id,
                        output,
                        is_error: false,
                    },
                );
            }
            _ => {}
        }
    }
}

/// The active branch of a pi session (pi sessions are trees: /tree can
/// branch): the indexes of its entries in `lines`, in order.
fn pi_branch(lines: &[Value]) -> Vec<usize> {
    let is_entry = |e: &Value| e.get("type").and_then(Value::as_str) != Some("session");
    let by_id: HashMap<&str, usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, e)| is_entry(e))
        .filter_map(|(i, e)| Some((e.get("id")?.as_str()?, i)))
        .collect();
    let Some(mut cur) = lines
        .iter()
        .rposition(|e| is_entry(e) && e.get("id").is_some())
    else {
        return Vec::new();
    };
    let mut path = vec![cur];
    while let Some(&p) = lines[cur]
        .get("parentId")
        .and_then(Value::as_str)
        .and_then(|p| by_id.get(p))
    {
        cur = p;
        path.push(cur);
    }
    path.reverse();
    path
}

fn is_pi_message(e: &Value) -> bool {
    e.get("type").and_then(Value::as_str) == Some("message")
}

/// The message entries of `pi_branch`.
fn pi_path(lines: &[Value]) -> Vec<&Value> {
    pi_branch(lines)
        .into_iter()
        .map(|i| &lines[i])
        .filter(|e| is_pi_message(e))
        .collect()
}

pub fn pi_entry_count(path: &Path) -> usize {
    read_lines(path).map(|l| pi_path(&l).len()).unwrap_or(0)
}

/// pi session file, skipping the first `from` messages of the active branch.
pub fn read_pi(path: &Path, from: usize) -> std::io::Result<Vec<Msg>> {
    let lines = read_lines(path)?;
    let mut pi = PiLog::new(from, false, None);
    pi.branch(&lines, |_| 0);
    Ok(pi.log.msgs)
}

/// Reads a pi session.
pub struct PiLog {
    pub log: Log,
    /// Messages still to skip.
    skip: usize,
    /// Show compactions, as `COMPACTED`.
    whole: bool,
    /// The entry the next one must follow.
    leaf: Option<String>,
}

impl PiLog {
    pub fn new(from: usize, whole: bool, max: Option<usize>) -> Self {
        Self {
            log: Log {
                max,
                ..Log::default()
            },
            skip: from,
            whole,
            leaf: None,
        }
    }

    /// Take in the active branch of a whole file; `mark` gives a line's mark.
    pub fn branch(&mut self, lines: &[Value], mark: impl Fn(usize) -> u64) {
        for i in pi_branch(lines) {
            self.entry(&lines[i], mark(i));
        }
    }

    /// Take in the next line. False when it starts another branch: then the
    /// file must be read again with a new `PiLog::branch`.
    pub fn line(&mut self, e: &Value, line: u64) -> bool {
        let is_session = e.get("type").and_then(Value::as_str) == Some("session");
        if is_session || e.get("id").is_none() {
            return true;
        }
        if s(e, "parentId") != self.leaf {
            return false;
        }
        self.entry(e, line);
        true
    }

    fn entry(&mut self, e: &Value, line: u64) {
        self.leaf = s(e, "id");
        self.log.at_line(e, line);
        if !is_pi_message(e) {
            let compacted = e.get("type").and_then(Value::as_str) == Some("compaction");
            if compacted && self.whole && self.skip == 0 {
                self.log
                    .push(Role::User, Block::Text(COMPACTED.to_string()));
            }
            return;
        }
        if self.skip > 0 {
            self.skip -= 1;
            return;
        }
        let m = &e["message"];
        let content = m.get("content").unwrap_or(&Value::Null);
        match m.get("role").and_then(Value::as_str) {
            Some("user") => self.log.push(Role::User, Block::Text(result_text(content))),
            Some("assistant") => {
                for b in content.as_array().into_iter().flatten() {
                    match b.get("type").and_then(Value::as_str) {
                        Some("text") => self.log.push(
                            Role::Assistant,
                            Block::Text(s(b, "text").unwrap_or_default()),
                        ),
                        Some("toolCall") => {
                            let tool = from_pi_tool(
                                &s(b, "name").unwrap_or_default(),
                                b.get("arguments").unwrap_or(&Value::Null),
                            );
                            self.log.push(
                                Role::Assistant,
                                Block::Call {
                                    id: s(b, "id").unwrap_or_default(),
                                    tool,
                                },
                            );
                        }
                        _ => {}
                    }
                }
            }
            Some("toolResult") => self.log.push(
                Role::User,
                Block::Result {
                    id: s(m, "toolCallId").unwrap_or_default(),
                    output: result_text(content),
                    is_error: m.get("isError").and_then(Value::as_bool) == Some(true),
                },
            ),
            _ => {}
        }
    }
}

/// The latest assistant text in a transcript, reading only its tail, for
/// the one-line summary in the session list.
pub fn last_assistant_text(backend: Backend, path: &Path) -> Option<String> {
    last_assistant_text_at(backend, path).map(|(t, _)| t)
}

/// [`last_assistant_text`] with the time its line was written (Unix
/// seconds), from the line's top-level RFC 3339 `"timestamp"`; `None` when
/// the line has none.
pub fn last_assistant_text_at(backend: Backend, path: &Path) -> Option<(String, Option<u64>)> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(256 * 1024);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    f.read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<&str> = text.lines().collect();
    if start > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    for l in lines.iter().rev() {
        let Ok(v) = serde_json::from_str::<Value>(l) else {
            continue;
        };
        let found = match backend {
            Backend::Claude => (v.get("type").and_then(Value::as_str) == Some("assistant")
                && v.get("isSidechain").and_then(Value::as_bool) != Some(true))
            .then(|| {
                v.pointer("/message/content")?
                    .as_array()?
                    .iter()
                    .rev()
                    .find_map(|b| {
                        (b.get("type").and_then(Value::as_str) == Some("text"))
                            .then(|| s(b, "text"))
                            .flatten()
                    })
            })
            .flatten(),
            Backend::Codex => (v.pointer("/payload/type").and_then(Value::as_str)
                == Some("message")
                && v.pointer("/payload/role").and_then(Value::as_str) == Some("assistant"))
            .then(|| codex_content_text(&v["payload"]))
            .filter(|t| !t.trim().is_empty()),
            Backend::Pi => (v.pointer("/message/role").and_then(Value::as_str)
                == Some("assistant"))
            .then(|| {
                v.pointer("/message/content")?
                    .as_array()?
                    .iter()
                    .rev()
                    .find_map(|b| {
                        (b.get("type").and_then(Value::as_str) == Some("text"))
                            .then(|| s(b, "text"))
                            .flatten()
                    })
            })
            .flatten(),
        };
        if let Some(t) = found.filter(|t| !t.trim().is_empty()) {
            // First non-empty line, stripped of markdown formatting noise.
            let line = t
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty() && !l.starts_with("```"))
                .unwrap_or("");
            let at = v
                .get("timestamp")
                .and_then(Value::as_str)
                .and_then(|ts| chrono::DateTime::parse_from_rfc3339(ts).ok())
                .map(|d| d.timestamp().max(0) as u64);
            return Some((strip_markdown_line(line), at));
        }
    }
    None
}

/// The API error the conversation's last turn ended on, in one line; None
/// when it ended well, was interrupted, or a newer prompt follows.
pub fn turn_error(backend: Backend, path: &Path) -> Option<String> {
    let text_at = |v: &Value, at: &str| v.pointer(at).and_then(Value::as_str).map(str::to_string);
    // Each line that counts gives Some(its error, if any); the last decides.
    let outcome = |v: &Value| -> Option<Option<String>> {
        let kind = v.get("type").and_then(Value::as_str)?;
        let (failed, text) = match backend {
            Backend::Pi => {
                if kind != "message" {
                    return None;
                }
                let is = |at: &str, want: &str| v.pointer(at).and_then(Value::as_str) == Some(want);
                (
                    is("/message/role", "assistant") && is("/message/stopReason", "error"),
                    text_at(v, "/message/errorMessage"),
                )
            }
            Backend::Claude => {
                let flag = |key: &str| v.get(key).and_then(Value::as_bool) == Some(true);
                if !matches!(kind, "user" | "assistant") || flag("isSidechain") {
                    return None;
                }
                let text = v
                    .pointer("/message/content")
                    .and_then(Value::as_array)
                    .and_then(|blocks| {
                        blocks
                            .iter()
                            .find(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                    })
                    .and_then(|b| text_at(b, "/text"));
                (kind == "assistant" && flag("isApiErrorMessage"), text)
            }
            Backend::Codex => {
                if kind != "event_msg" {
                    return None;
                }
                let ended = match v.pointer("/payload/type").and_then(Value::as_str)? {
                    "task_complete" | "turn_complete" => true,
                    "task_started" | "turn_started" => false,
                    _ if is_interrupt(backend, v) => false,
                    _ => return None,
                };
                (
                    ended && v.pointer("/payload/error").is_some_and(Value::is_object),
                    text_at(v, "/payload/error/message"),
                )
            }
        };
        Some(failed.then(|| text.unwrap_or_else(|| "unknown error".into())))
    };
    let error = tail_values(path, 64 * 1024)
        .iter()
        .rev()
        .find_map(outcome)??;
    Some(error_line(&error))
}

/// How the row starts that Claude Code writes when a turn is stopped with Esc.
const CLAUDE_INTERRUPT: &str = "[Request interrupted by user";

/// Whether the row `e` says that the user stopped a turn.
fn is_interrupt(backend: Backend, e: &Value) -> bool {
    let is = |at: &str, want: &str| e.pointer(at).and_then(Value::as_str) == Some(want);
    match backend {
        Backend::Pi => {
            is("/type", "message")
                && is("/message/role", "assistant")
                && is("/message/stopReason", "aborted")
        }
        Backend::Claude => {
            is("/type", "user")
                && e.get("isSidechain").and_then(Value::as_bool) != Some(true)
                && result_text(&e["message"]["content"])
                    .trim_start()
                    .starts_with(CLAUDE_INTERRUPT)
        }
        Backend::Codex => is("/type", "event_msg") && is("/payload/type", "turn_aborted"),
    }
}

/// The text of the row `e` when it is a message of the user, as `read` gives it.
fn row_user_text(backend: Backend, e: &Value) -> Option<String> {
    let is = |at: &str, want: &str| e.pointer(at).and_then(Value::as_str) == Some(want);
    match backend {
        Backend::Pi => (is("/type", "message") && is("/message/role", "user"))
            .then(|| result_text(&e["message"]["content"])),
        Backend::Claude if e.get("isSidechain").and_then(Value::as_bool) == Some(true) => None,
        Backend::Claude if is("/type", "attachment") => queued_prompt(e),
        Backend::Claude => is("/type", "user").then(|| claude_user_text(e)).flatten(),
        Backend::Codex => (is("/type", "response_item")
            && is("/payload/type", "message")
            && is("/payload/role", "user"))
        .then(|| codex_user_text(e))
        .flatten(),
    }
}

/// Whether the user stopped a turn after the newest message `text`. `read`
/// leaves out the rows that say so.
pub fn interrupted_after(backend: Backend, path: &Path, text: &str) -> bool {
    let plain = |t: &str| crate::commands::squash(&crate::message::without_tags(t));
    let text = plain(text);
    let mut interrupted = false;
    for e in read_lines(path).unwrap_or_default() {
        if is_interrupt(backend, &e) {
            interrupted = true;
        } else if row_user_text(backend, &e).is_some_and(|t| plain(&t) == text) {
            interrupted = false;
        }
    }
    interrupted
}

/// An API error's text as one line of at most 200 chars. An error body in
/// JSON is replaced by the message in it.
fn error_line(text: &str) -> String {
    const MAX_CHARS: usize = 200;
    let message = text.find('{').and_then(|at| {
        let body: Value = serde_json::from_str(&text[at..]).ok()?;
        let message = ["/error/message", "/message"]
            .iter()
            .find_map(|p| body.pointer(p)?.as_str())?;
        Some(format!("{}{message}", &text[..at]))
    });
    let line = message
        .as_deref()
        .unwrap_or(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if line.chars().count() <= MAX_CHARS {
        return line;
    }
    line.chars().take(MAX_CHARS - 1).chain(['…']).collect()
}

/// Strip common Markdown syntax from a single summary line for plain-text list display.
pub fn strip_markdown_line(line: &str) -> String {
    let mut s = line.trim();
    // Strip leading heading hashes, blockquote markers, and list bullets.
    loop {
        let before = s;
        s = s.trim_start_matches(['#', '>', ' ']);
        if let Some(rest) = s.strip_prefix("- ").or_else(|| s.strip_prefix("* ")) {
            s = rest;
        }
        if s == before {
            break;
        }
    }
    // Strip inline **bold**, *italic*, and `code` markers (preserving spaced `a * b`).
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    let mut italic = false;
    while i < chars.len() {
        if chars[i] == '`' {
            i += 1;
            continue;
        }
        if i + 1 < chars.len() && chars[i] == '*' && chars[i + 1] == '*' {
            i += 2;
            continue;
        }
        if chars[i] == '*' && (i + 1 >= chars.len() || chars[i + 1] != '*') {
            if italic && i > 0 && !chars[i - 1].is_whitespace() {
                italic = false;
                i += 1;
                continue;
            } else if !italic && i + 1 < chars.len() && !chars[i + 1].is_whitespace() {
                let has_close = (i + 1..chars.len()).any(|j| {
                    chars[j] == '*'
                        && !chars[j - 1].is_whitespace()
                        && (j + 1 >= chars.len() || chars[j + 1] != '*')
                });
                if has_close {
                    italic = true;
                    i += 1;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out.trim().to_string()
}

pub fn read(
    backend: Backend,
    path: &Path,
    from: usize,
    reader: Reader,
) -> std::io::Result<Vec<Msg>> {
    match backend {
        Backend::Claude => read_claude_for(path, from, reader),
        Backend::Codex => read_codex(path, from),
        Backend::Pi => read_pi(path, from),
    }
}

// ---------------------------------------------------------------------------
// Writers
// ---------------------------------------------------------------------------

fn now_ts() -> (String, i64) {
    let now = chrono::Utc::now();
    (
        now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        now.timestamp_millis(),
    )
}

/// Tool call ids must be `[A-Za-z0-9_-]` for the Anthropic API.
fn clean_id(id: &str, i: usize) -> String {
    let c: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    if c.is_empty() {
        format!("call_{i}")
    } else {
        c
    }
}

/// Append `msgs` to a pi session file (creating it with a header when
/// `parent` is None). Returns the new leaf id.
pub fn append_pi(
    file: &Path,
    msgs: &[Msg],
    cwd: &str,
    parent: Option<String>,
    model: Option<&str>,
) -> std::io::Result<Option<String>> {
    let (ts, ms) = now_ts();
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)?;
    if parent.is_none() {
        let id = uuid::Uuid::new_v4().to_string();
        writeln!(
            f,
            "{}",
            json!({"type": "session", "version": 3, "id": id, "timestamp": ts, "cwd": cwd})
        )?;
    }
    let mut parent = parent;
    let mut emit = |f: &mut std::fs::File, message: Value| -> std::io::Result<()> {
        let id = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
        writeln!(
            f,
            "{}",
            json!({"type": "message", "id": id, "parentId": parent, "timestamp": ts, "message": message})
        )?;
        parent = Some(id);
        Ok(())
    };
    let usage = json!({"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0,
                       "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}});
    let mut names: HashMap<String, String> = HashMap::new();
    for (i, m) in msgs.iter().enumerate() {
        match m.role {
            Role::Assistant => {
                let mut content = Vec::new();
                for b in &m.blocks {
                    match b {
                        Block::Text(t) => content.push(json!({"type": "text", "text": t})),
                        Block::Call { id, tool } => {
                            let (name, args) = to_pi_tool(tool);
                            names.insert(id.clone(), name.clone());
                            content.push(json!({"type": "toolCall", "id": clean_id(id, i), "name": name, "arguments": args}));
                        }
                        Block::Result { .. } => {}
                    }
                }
                let has_calls = content.iter().any(|c| c["type"] == "toolCall");
                // provider "imported": pi then treats these as another
                // model's turns and re-normalizes call ids per provider.
                emit(
                    &mut f,
                    json!({"role": "assistant", "content": content, "api": "openai-completions",
                    "provider": "imported", "model": "imported", "usage": usage,
                    "stopReason": if has_calls { "toolUse" } else { "stop" }, "timestamp": ms}),
                )?;
            }
            Role::User => {
                let mut text = Vec::new();
                for b in &m.blocks {
                    match b {
                        Block::Result {
                            id,
                            output,
                            is_error,
                        } => emit(
                            &mut f,
                            json!({"role": "toolResult",
                            "toolCallId": clean_id(id, i), "toolName": names.get(id).cloned().unwrap_or_default(),
                            "content": [{"type": "text", "text": cap(output, TOOL_OUTPUT_MAX)}],
                            "isError": is_error, "timestamp": ms}),
                        )?,
                        Block::Text(t) => text.push(t.clone()),
                        Block::Call { .. } => {}
                    }
                }
                if !text.is_empty() {
                    emit(
                        &mut f,
                        json!({"role": "user", "content": [{"type": "text", "text": text.join("\n\n")}], "timestamp": ms}),
                    )?;
                }
            }
        }
    }
    if let Some((provider, model_id)) = model.and_then(|m| m.split_once('/')) {
        let id = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
        writeln!(
            f,
            "{}",
            json!({"type": "model_change", "id": id, "parentId": parent, "timestamp": ts,
            "provider": provider, "modelId": model_id})
        )?;
        parent = Some(id);
    }
    Ok(parent)
}

/// Last entry id of a pi session file (to append after it).
pub fn pi_leaf(file: &Path) -> Option<String> {
    let lines = read_lines(file).ok()?;
    lines.iter().rev().find_map(|e| {
        (e.get("type").and_then(Value::as_str) != Some("session"))
            .then(|| s(e, "id"))
            .flatten()
    })
}

/// Record `cwd` as the folder of the pi conversation in `file`: `pi
/// --continue` skips a conversation of another folder and starts an empty
/// one. Only the header (the first line) changes. pi must not be running.
pub fn set_pi_cwd(file: &Path, cwd: &str) -> std::io::Result<()> {
    let text = std::fs::read_to_string(file)?;
    let (first, rest) = text.split_once('\n').unwrap_or((text.as_str(), ""));
    let mut header =
        pi_header(first).ok_or_else(|| std::io::Error::other("not a pi conversation"))?;
    header["cwd"] = json!(cwd);
    let part = part_path(file);
    std::fs::write(&part, format!("{header}\n{rest}"))?;
    std::fs::rename(&part, file)
}

/// `line` as the header of a pi conversation, if it is one.
fn pi_header(line: &str) -> Option<Value> {
    serde_json::from_str::<Value>(line)
        .ok()
        .filter(|h| h.get("type").and_then(Value::as_str) == Some("session"))
}

/// Before pi starts in `cwd`: make every conversation in `dir`, one
/// session's own pi folder, belong to `cwd`. Its worktree may have moved
/// (`orchestra rename`). File times are kept: pi continues the newest.
pub fn claim_pi_dir(dir: &Path, cwd: &str) -> std::io::Result<()> {
    let claim = |file: &Path| -> std::io::Result<()> {
        let mut first = String::new();
        BufReader::new(std::fs::File::open(file)?).read_line(&mut first)?;
        let moved =
            pi_header(&first).is_some_and(|h| h.get("cwd").and_then(Value::as_str) != Some(cwd));
        if !moved {
            return Ok(());
        }
        let modified = std::fs::metadata(file)?.modified()?;
        set_pi_cwd(file, cwd)?;
        std::fs::File::options()
            .write(true)
            .open(file)?
            .set_modified(modified)
    };
    let mut result = Ok(());
    for file in crate::switch::jsonl_in(dir) {
        // One bad file does not stop the others.
        result = result.and(claim(&file));
    }
    result
}

/// ~/.claude/projects/<cwd with every non-alphanumeric char as '-'>/
pub fn claude_project_dir(cwd: &str) -> PathBuf {
    let enc: String = cwd
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    crate::paths::claude_projects_dir().join(enc)
}

/// Append `msgs` to a Claude Code transcript for `session_id`. Returns the
/// last entry uuid.
/// `model` goes on the written assistant turns: Claude Code restores the
/// session's model from them, and warns on a name it doesn't know.
pub fn append_claude(
    file: &Path,
    msgs: &[Msg],
    cwd: &str,
    session_id: &str,
    parent: Option<String>,
    model: Option<&str>,
) -> std::io::Result<Option<String>> {
    let model = model
        .map(str::to_string)
        .or_else(|| claude_last_model(file));
    if let Some(d) = file.parent() {
        std::fs::create_dir_all(d)?;
    }
    let (ts, _) = now_ts();
    let branch = crate::repo::git(Path::new(cwd), &["rev-parse", "--abbrev-ref", "HEAD"])
        .unwrap_or_else(|| "HEAD".into());
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)?;
    let mut parent = parent;
    for (i, m) in msgs.iter().enumerate() {
        let uuid = uuid::Uuid::new_v4().to_string();
        let mut content = Vec::new();
        for b in &m.blocks {
            match (m.role, b) {
                (_, Block::Text(t)) => content.push(json!({"type": "text", "text": t})),
                (Role::Assistant, Block::Call { id, tool }) => match tool {
                    // One Edit per change: Claude's Edit takes a single pair.
                    Tool::Edit { path, edits } if edits.len() > 1 => {
                        for (k, (o, nw)) in edits.iter().enumerate() {
                            content.push(json!({"type": "tool_use", "id": format!("{}_{k}", clean_id(id, i)), "name": "Edit",
                                "input": {"file_path": path, "old_string": o, "new_string": nw}}));
                        }
                    }
                    Tool::Other { .. } => content
                        .push(json!({"type": "text", "text": call_as_text(tool, neutral_name)})),
                    _ => {
                        let (name, input) = to_claude_tool(tool);
                        content.push(json!({"type": "tool_use", "id": clean_id(id, i), "name": name, "input": input}));
                    }
                },
                (
                    Role::User,
                    Block::Result {
                        id,
                        output,
                        is_error,
                    },
                ) => {
                    content.push(
                        json!({"type": "tool_result", "tool_use_id": clean_id(id, i),
                        "content": cap(output, TOOL_OUTPUT_MAX), "is_error": is_error}),
                    );
                }
                _ => {}
            }
        }
        if content.is_empty() {
            continue;
        }
        let entry = match m.role {
            Role::User => json!({"parentUuid": parent, "isSidechain": false, "type": "user",
                "message": {"role": "user", "content": content}, "uuid": uuid, "timestamp": ts,
                "userType": "external", "entrypoint": "cli", "cwd": cwd, "sessionId": session_id, "gitBranch": branch}),
            Role::Assistant => {
                let calls = content.iter().any(|c| c["type"] == "tool_use");
                json!({"parentUuid": parent, "isSidechain": false, "type": "assistant",
                    "message": {"id": format!("{IMPORTED_ID}{i}"), "type": "message", "role": "assistant",
                        "model": model, "content": content,
                        "stop_reason": if calls { "tool_use" } else { "end_turn" }, "stop_sequence": null,
                        "usage": {"input_tokens": 0, "output_tokens": 0}},
                    "uuid": uuid, "timestamp": ts, "userType": "external", "entrypoint": "cli",
                    "cwd": cwd, "sessionId": session_id, "gitBranch": branch})
            }
        };
        writeln!(f, "{entry}")?;
        parent = Some(uuid);
    }
    Ok(parent)
}

/// Fixup for a Claude Code call-pairing rule: foreign (`Other`) calls are
/// written as text, so their results must be text too. Apply before
/// `append_claude`.
pub fn claude_ready(msgs: Vec<Msg>) -> Vec<Msg> {
    let mut other_ids = HashSet::new();
    let mut out = Vec::new();
    for m in msgs {
        let blocks = m
            .blocks
            .into_iter()
            .map(|b| match b {
                Block::Call {
                    id,
                    tool: t @ Tool::Other { .. },
                } => {
                    other_ids.insert(id);
                    Block::Text(call_as_text(&t, neutral_name))
                }
                Block::Result { id, output, .. } if other_ids.contains(&id) => {
                    Block::Text(format!("[result]\n{}", cap(&output, TOOL_OUTPUT_MAX)))
                }
                other => other,
            })
            .collect();
        out.push(Msg {
            role: m.role,
            blocks,
        });
    }
    out
}

/// Model of the last assistant turn in a Claude transcript.
pub fn claude_last_model(file: &Path) -> Option<String> {
    let lines = tail_values(file, 4 << 20);
    lines.iter().rev().find_map(|e| {
        (e.get("type").and_then(Value::as_str) == Some("assistant"))
            .then(|| {
                e.pointer("/message/model")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .flatten()
            .filter(|m| m != "imported" && m != "<synthetic>")
    })
}

/// Start of the message ids orchestra gives replies it writes into a Claude
/// transcript.
const IMPORTED_ID: &str = "msg_orchestra_";

/// Tokens a Claude transcript was billed for, by billing class. Sub-agents
/// write their own files, which are not counted.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    pub requests: u64,
    pub input: u64,
    pub cache_write: u64,
    pub cache_read: u64,
    pub output: u64,
}

/// The `Usage` of the Claude transcript at `path`. One reply is written as
/// several rows with the same message id: its last row counts. Replies that
/// `append_claude` imported from another agent were not billed: skipped.
pub fn claude_usage(path: &Path) -> std::io::Result<Usage> {
    let mut replies: HashMap<String, Value> = HashMap::new();
    for line in BufReader::new(std::fs::File::open(path)?).lines() {
        let line = line?;
        if !line.contains("\"usage\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if v.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        if let (Some(id), Some(u)) = (
            v.pointer("/message/id").and_then(Value::as_str),
            v.pointer("/message/usage"),
        ) {
            if !id.starts_with(IMPORTED_ID) {
                replies.insert(id.to_string(), u.clone());
            }
        }
    }
    let mut total = Usage::default();
    for u in replies.values() {
        let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
        total.requests += 1;
        total.input += n("input_tokens");
        total.cache_write += n("cache_creation_input_tokens");
        total.cache_read += n("cache_read_input_tokens");
        total.output += n("output_tokens");
    }
    Ok(total)
}

/// Last uuid of a Claude transcript.
pub fn claude_leaf(file: &Path) -> Option<String> {
    let lines = tail_values(file, 4 << 20);
    lines.iter().rev().find_map(|e| s(e, "uuid"))
}

/// Copy a Claude transcript under a new session id (a fork), so appending
/// never touches the original (it may still be open somewhere). Streams
/// the file once, replacing the old session id (the file name) byte for
/// byte — no JSON re-encoding, so an 83 MB transcript copies in about a
/// second instead of minutes. The rows of the queue stay behind: the messages
/// in the original's queue are the original's.
pub fn fork_claude(src: &Path, dst: &Path, new_id: &str) -> std::io::Result<()> {
    use std::io::{BufRead, Write};
    if let Some(d) = dst.parent() {
        std::fs::create_dir_all(d)?;
    }
    let old_id = src
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let (old, new) = (old_id.as_bytes(), new_id.as_bytes());
    let mut input = BufReader::with_capacity(1 << 20, std::fs::File::open(src)?);
    let mut out = std::io::BufWriter::with_capacity(1 << 20, std::fs::File::create(dst)?);
    let mut line = Vec::new();
    loop {
        line.clear();
        if input.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        if line.starts_with(br#"{"type":"queue-operation""#) {
            continue;
        }
        if old.is_empty() || !line.windows(old.len()).any(|w| w == old) {
            out.write_all(&line)?;
            continue;
        }
        let mut i = 0;
        while i < line.len() {
            if line[i..].starts_with(old) {
                out.write_all(new)?;
                i += old.len();
            } else {
                out.write_all(&line[i..i + 1])?;
                i += 1;
            }
        }
    }
    if !line.ends_with(b"\n") && !line.is_empty() {
        out.write_all(b"\n")?;
    }
    out.flush()
}

/// Path for building a transcript before it appears under its real name:
/// `x.jsonl` → `x.jsonl.part` (not a `.jsonl`, so nothing lists it).
pub fn part_path(file: &Path) -> PathBuf {
    let mut p = file.as_os_str().to_owned();
    p.push(".part");
    PathBuf::from(p)
}

/// Codex rollouts can't take foreign tool calls (its tools are JavaScript
/// cells run in its own harness), so everything becomes text. Returns the
/// thread id; Codex indexes the file on its next start. The row names no
/// `model_provider`: Codex then uses the one from its config, and `openai` only
/// when none is set.
pub fn write_codex(msgs: &[Msg], cwd: &str) -> std::io::Result<(String, PathBuf)> {
    let now = chrono::Utc::now();
    let id = uuid::Uuid::now_v7().to_string();
    let dir = crate::paths::codex_dir()
        .join("sessions")
        .join(now.format("%Y/%m/%d").to_string());
    std::fs::create_dir_all(&dir)?;
    let file = dir.join(format!(
        "rollout-{}-{id}.jsonl",
        now.format("%Y-%m-%dT%H-%M-%S")
    ));
    let ts = now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let mut f = std::fs::File::create(&file)?;
    writeln!(
        f,
        "{}",
        json!({"timestamp": ts, "type": "session_meta", "payload": {
        "id": id, "session_id": id, "timestamp": ts, "cwd": cwd, "originator": "orchestra",
        "cli_version": "0.0.0", "source": "cli", "thread_source": "user"}})
    )?;
    for m in msgs {
        let (role, kind) = match m.role {
            Role::User => ("user", "input_text"),
            Role::Assistant => ("assistant", "output_text"),
        };
        let text: Vec<String> = m
            .blocks
            .iter()
            .map(|b| match b {
                Block::Text(t) => t.clone(),
                Block::Call { tool, .. } => call_as_text(tool, neutral_name),
                Block::Result {
                    output, is_error, ..
                } => {
                    format!(
                        "[result{}]\n{}",
                        if *is_error { " (error)" } else { "" },
                        cap(output, TOOL_OUTPUT_MAX)
                    )
                }
            })
            .collect();
        writeln!(
            f,
            "{}",
            json!({"timestamp": ts, "type": "response_item", "payload": {
            "type": "message", "role": role, "content": [{"type": kind, "text": text.join("\n\n")}]}})
        )?;
    }
    Ok((id, file))
}

/// A note telling the model what just happened, as a user turn plus a
/// short acknowledgement (keeps alternation, and keeps the model from
/// answering the note on its first real turn).
pub fn handoff_note(from: &str, to: &str) -> Vec<Msg> {
    vec![
        Msg {
            role: Role::User,
            blocks: vec![Block::Text(format!(
                "[orchestra] This conversation was moved from {from} to {to}. The history above came \
                 from {from}: its shell, read, write and edit tool calls were converted to your tools; \
                 other tool calls are shown as text, and long tool output was shortened. The files on \
                 disk are the current state — re-read a file before editing it."
            ))],
        },
        Msg { role: Role::Assistant, blocks: vec![Block::Text("Understood — continuing from here.".into())] },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_row_reads_what_was_typed() {
        let row = |row: &str| serde_json::from_str::<Value>(row).unwrap();
        let has = |text: &str| Some(Told::Has(text.into()));
        for (text, want) in [
            (
                r#"{"type":"user","message":{"role":"user","content":"a"},"promptSource":"queued"}"#,
                has("a"),
            ),
            (
                r#"{"type":"queue-operation","operation":"enqueue","content":"b"}"#,
                has("b"),
            ),
            (r#"{"type":"queue-operation","operation":"enqueue"}"#, None),
            (
                r#"{"type":"queue-operation","operation":"enqueue","content":" "}"#,
                None,
            ),
            (
                r#"{"type":"queue-operation","operation":"popAll"}"#,
                Some(Told::TakenBack),
            ),
            (r#"{"type":"queue-operation","operation":"dequeue"}"#, None),
            (
                r#"{"type":"attachment","attachment":{"type":"queued_command","prompt":"c"}}"#,
                has("c"),
            ),
            (
                r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"d"}]}}"#,
                None,
            ),
            (
                r#"{"type":"user","isMeta":true,"message":{"role":"user","content":"e"}}"#,
                None,
            ),
            (
                r#"{"type":"assistant","message":{"role":"assistant","content":"f"}}"#,
                None,
            ),
        ] {
            assert_eq!(claude_row(&row(text)), want, "{text}");
        }
        for (text, want) in [
            (r#"{"type":"queue-operation","operation":"enqueue"}"#, true),
            (
                r#"{"type":"queue-operation","operation":"enqueue","content":"b"}"#,
                false,
            ),
            (r#"{"type":"queue-operation","operation":"dequeue"}"#, false),
        ] {
            assert_eq!(queued_without_text(&row(text)), want, "{text}");
        }
    }

    #[test]
    fn user_row_text_reads_pi_and_codex() {
        let text = |row: &str| user_row_text(&serde_json::from_str(row).unwrap());
        for (row, want) in [
            (
                r#"{"type":"message","message":{"role":"user","content":[{"type":"text","text":"a"},{"type":"image","data":""},{"type":"text","text":"b"}]}}"#,
                Some("a\nb"),
            ),
            (
                r#"{"type":"message","message":{"role":"user","content":"plain"}}"#,
                Some("plain"),
            ),
            (
                r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"c"}]}}"#,
                Some("c"),
            ),
            (
                r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"a"}]}}"#,
                None,
            ),
            (
                r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"c"}]}}"#,
                None,
            ),
            (
                r#"{"type":"event_msg","payload":{"type":"user_message","message":"c"}}"#,
                None,
            ),
        ] {
            assert_eq!(text(row).as_deref(), want, "{row}");
        }
    }

    #[test]
    fn set_pi_cwd_changes_only_the_header() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("a.jsonl");
        let rest = "{\"type\":\"message\", \"id\":\"m1\"}\n{\"type\":\"message\",\"id\":\"m2\"}\n";
        let header = r#"{"type":"session","version":3,"id":"s1","cwd":"/old"}"#;
        std::fs::write(&file, format!("{header}\n{rest}")).unwrap();
        set_pi_cwd(&file, "/new").unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        let (first, after) = text.split_once('\n').unwrap();
        let h: Value = serde_json::from_str(first).unwrap();
        assert_eq!(h["cwd"], "/new");
        assert_eq!(h["id"], "s1");
        assert_eq!(after, rest);

        std::fs::write(&file, rest).unwrap();
        assert!(set_pi_cwd(&file, "/new").is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), rest);
    }

    #[test]
    fn claim_pi_dir_takes_over_moved_conversations() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let time = |secs| std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs);
        let write = |name: &str, text: &str, secs: u64| {
            let file = dir.join(name);
            std::fs::write(&file, text).unwrap();
            let f = std::fs::File::options().write(true).open(&file).unwrap();
            f.set_modified(time(secs)).unwrap();
        };
        let conversation = |id: &str, cwd: &str| {
            format!(
                "{{\"type\":\"session\", \"id\":\"{id}\",\"cwd\":\"{cwd}\"}}\n{{\"id\":\"m\"}}\n"
            )
        };
        let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
        write("a.jsonl", &conversation("a", "/old"), 1000);
        write("b.jsonl", &conversation("b", "/old"), 2000);
        write("c.jsonl", &conversation("c", "/new"), 3000);
        write("x.jsonl", "not pi\n", 4000);
        claim_pi_dir(dir, "/new").unwrap();
        for (name, secs) in [("a.jsonl", 1000), ("b.jsonl", 2000)] {
            let text = read(name);
            let h: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
            assert_eq!(h["cwd"], "/new", "{name}");
            let modified = dir.join(name).metadata().unwrap().modified().unwrap();
            assert_eq!(modified, time(secs), "{name}");
        }
        assert_eq!(read("c.jsonl"), conversation("c", "/new"));
        assert_eq!(read("x.jsonl"), "not pi\n");

        assert!(claim_pi_dir(&dir.join("missing"), "/new").is_ok());
    }

    #[test]
    fn a_claimed_copy_stays_a_beginning_of_the_whole_file() {
        let tmp = tempfile::tempdir().unwrap();
        let (whole, copy) = (tmp.path().join("box"), tmp.path().join("here"));
        let lines = [
            r#"{"type":"session", "version":3,"id":"s1","cwd":"/a/folder"}"#,
            r#"{"type":"message", "id":"m1"}"#,
            r#"{"type":"message", "id":"m2"}"#,
            r#"{"type":"message", "id":"m3"}"#,
        ];
        for (dir, n) in [(&whole, 4), (&copy, 3)] {
            std::fs::create_dir(dir).unwrap();
            std::fs::write(dir.join("a.jsonl"), lines[..n].join("\n") + "\n").unwrap();
        }
        for cwd in ["/a/much/longer/folder", "/b"] {
            for dir in [&whole, &copy] {
                claim_pi_dir(dir, cwd).unwrap();
            }
            let read = |dir: &Path| std::fs::read_to_string(dir.join("a.jsonl")).unwrap();
            assert!(read(&whole).contains(&format!("\"cwd\":\"{cwd}\"")));
            assert_eq!(read(&whole), read(&copy) + lines[3] + "\n");
        }
    }

    fn text(role: Role, t: &str) -> Msg {
        Msg {
            role,
            blocks: vec![Block::Text(t.into())],
        }
    }
    fn write_jsonl(p: &Path, lines: &[Value]) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(
            p,
            lines.iter().map(|l| format!("{l}\n")).collect::<String>(),
        )
        .unwrap();
    }

    #[test]
    fn claude_usage_counts_a_reply_once() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("t.jsonl");
        let reply = |id: &str, out: u64| {
            json!({"type": "assistant", "message": {"id": id, "usage": {"input_tokens": 1,
                "cache_creation_input_tokens": 2, "cache_read_input_tokens": 3, "output_tokens": out}}})
        };
        write_jsonl(
            &p,
            &[
                reply("msg_orchestra_0", 0),
                reply("a", 4),
                reply("a", 9),
                reply("b", 1),
            ],
        );
        assert_eq!(
            claude_usage(&p).unwrap(),
            Usage {
                requests: 2,
                input: 2,
                cache_write: 4,
                cache_read: 6,
                output: 10
            }
        );
    }

    #[test]
    fn tool_mapping_roundtrips() {
        let cases = [
            ("Bash", json!({"command": "ls -la", "description": "list"})),
            (
                "Read",
                json!({"file_path": "/a.rs", "offset": 10, "limit": 5}),
            ),
            ("Write", json!({"file_path": "/a.rs", "content": "x"})),
            (
                "Edit",
                json!({"file_path": "/a.rs", "old_string": "a", "new_string": "b"}),
            ),
        ];
        for (name, input) in cases {
            let t = from_claude_tool(name, &input);
            assert!(!matches!(t, Tool::Other { .. }), "{name} should map");
            let (pn, pa) = to_pi_tool(&t);
            assert_eq!(from_pi_tool(&pn, &pa), t, "pi roundtrip for {name}");
            let (cn, _) = to_claude_tool(&t);
            assert_eq!(cn, name);
        }
        let t = from_claude_tool(
            "Edit",
            &json!({"file_path": "/a", "old_string": "a", "new_string": "b", "replace_all": true}),
        );
        assert!(
            matches!(t, Tool::Other { .. }),
            "replace_all has no equivalent"
        );
        assert!(matches!(
            from_claude_tool("WebFetch", &json!({"url": "x"})),
            Tool::Other { .. }
        ));
    }

    #[test]
    fn codex_exec_cells() {
        assert_eq!(
            from_codex_call(
                "exec",
                r#"text(await tools.exec_command({cmd:"pwd && rg --files -g \"AGENTS.md\"","max_output_tokens":2000}));"#
            ),
            Tool::Shell {
                command: "pwd && rg --files -g \"AGENTS.md\"".into()
            }
        );
        assert!(matches!(
            from_codex_call("exec", "const a = await tools.exec_command({cmd:'ls'}); const b = await tools.exec_command({cmd:'pwd'});"),
            Tool::Other { .. }
        ));
        assert_eq!(
            from_codex_call(
                "shell",
                r#"{"command":["bash","-lc","cargo test"],"workdir":"/r"}"#
            ),
            Tool::Shell {
                command: "cargo test".into()
            }
        );
        assert!(matches!(
            from_codex_call("wait", r#"{"cell_id":"1"}"#),
            Tool::Other { .. }
        ));
    }

    #[test]
    fn normalize_pairs_calls_and_results() {
        let call = |id: &str| Block::Call {
            id: id.into(),
            tool: Tool::Shell {
                command: "ls".into(),
            },
        };
        let res = |id: &str| Block::Result {
            id: id.into(),
            output: "ok".into(),
            is_error: false,
        };
        let msgs = vec![
            text(Role::Assistant, "leading assistant turn is dropped"),
            text(Role::User, "go"),
            Msg {
                role: Role::Assistant,
                blocks: vec![call("a"), call("b")],
            },
            Msg {
                role: Role::User,
                blocks: vec![res("a"), res("zzz")],
            }, // b orphaned, zzz unknown
            Msg {
                role: Role::Assistant,
                blocks: vec![Block::Text("done".into())],
            },
            Msg {
                role: Role::Assistant,
                blocks: vec![call("c")],
            }, // merged, never answered
        ];
        let out = normalize(msgs);
        assert_eq!(out[0].role, Role::User);
        for w in out.windows(2) {
            assert_ne!(w[0].role, w[1].role, "strict alternation");
        }
        let results: Vec<&str> = out
            .iter()
            .flat_map(|m| &m.blocks)
            .filter_map(|b| {
                if let Block::Result { id, .. } = b {
                    Some(id.as_str())
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(
            results,
            vec!["a", "b", "c"],
            "b and c get synthesized results; zzz becomes text"
        );
        assert!(out
            .iter()
            .flat_map(|m| &m.blocks)
            .any(|b| matches!(b, Block::Text(t) if t.starts_with("[tool result]"))));
    }

    #[test]
    fn budget_cuts_at_prompts_only() {
        let mut msgs = vec![text(Role::User, "first")];
        for i in 0..6 {
            msgs.push(Msg {
                role: Role::Assistant,
                blocks: vec![Block::Call {
                    id: format!("c{i}"),
                    tool: Tool::Shell {
                        command: "x".repeat(50),
                    },
                }],
            });
            msgs.push(Msg {
                role: Role::User,
                blocks: vec![
                    Block::Result {
                        id: format!("c{i}"),
                        output: "y".repeat(100),
                        is_error: false,
                    },
                    Block::Text(format!("prompt {i}")),
                ],
            });
        }
        let out = normalize(fit_budget(normalize(msgs), 500));
        assert!(matches!(&out[0].blocks[0], Block::Text(t) if t == "first"));
        assert!(matches!(&out[1].blocks[0], Block::Text(t) if t.contains("omitted")));
        // Every call still has its result.
        let calls = out
            .iter()
            .flat_map(|m| &m.blocks)
            .filter(|b| matches!(b, Block::Call { .. }))
            .count();
        let results = out
            .iter()
            .flat_map(|m| &m.blocks)
            .filter(|b| matches!(b, Block::Result { .. }))
            .count();
        assert_eq!(calls, results);
    }

    #[test]
    fn claude_mid_turn_messages_show_after_their_result() {
        let tmp = tempfile::tempdir().unwrap();
        let cc = tmp.path().join("cc.jsonl");
        write_jsonl(
            &cc,
            &[
                json!({"type":"user","message":{"content":"fix it"}}),
                json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"ls"}}]}}),
                json!({"type":"attachment","attachment":{"type":"queued_command","prompt":"also check tests","commandMode":"prompt"}}),
                json!({"type":"attachment","attachment":{"type":"queued_command","prompt":"<task-notification>","commandMode":"task-notification"}}),
                json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"a b"}]}}),
                json!({"type":"assistant","message":{"content":[{"type":"text","text":"ok"}]}}),
            ],
        );
        let msgs = read_claude(&cc, 0).unwrap();
        assert_eq!(msgs.len(), 4);
        assert!(matches!(&msgs[2].blocks[0], Block::Result { .. }));
        assert!(matches!(&msgs[2].blocks[1], Block::Text(t) if t == "also check tests"));
        assert_eq!(msgs[2].blocks.len(), 2);
    }

    #[test]
    fn compaction_cut_is_for_agents_only() {
        let tmp = tempfile::tempdir().unwrap();
        let cc = tmp.path().join("cc.jsonl");
        write_jsonl(
            &cc,
            &[
                json!({"type":"user","message":{"content":"write plan.md"}}),
                json!({"type":"assistant","message":{"content":[{"type":"text","text":"plan.md is written"}]}}),
                json!({"type":"user","isCompactSummary":true,"message":{"content":"This session is being continued..."}}),
                json!({"type":"user","message":{"content":"next"}}),
            ],
        );
        let texts = |r: Reader| -> Vec<String> {
            read_claude_for(&cc, 0, r)
                .unwrap()
                .iter()
                .flat_map(|m| m.blocks.clone())
                .filter_map(|b| match b {
                    Block::Text(t) => Some(t),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(
            texts(Reader::Agent),
            vec!["This session is being continued...", "next"]
        );
        assert_eq!(
            texts(Reader::Human),
            vec!["write plan.md", "plan.md is written", COMPACTED, "next"]
        );
        let lines = crate::kanban_view::format_conversation(
            &read_claude_for(&cc, 0, Reader::Human).unwrap(),
        );
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[2].kind, crate::kanban_view::PreviewKind::Muted);
    }

    #[test]
    fn pasted_tags_are_for_agents_only() {
        let tmp = tempfile::tempdir().unwrap();
        let cc = tmp.path().join("cc.jsonl");
        let tagged = "look:\n\n<pasted_content id=\"62b5\">\na\nb\n</pasted_content id=\"62b5\">\n";
        write_jsonl(&cc, &[json!({"type":"user","message":{"content":tagged}})]);
        let text = |r: Reader| match &read_claude_for(&cc, 0, r).unwrap()[0].blocks[0] {
            Block::Text(t) => t.clone(),
            b => panic!("{b:?}"),
        };
        assert_eq!(text(Reader::Human), "look:a\nb");
        assert_eq!(text(Reader::Agent), tagged.trim());
    }

    #[test]
    fn claude_last_queue_op_is_the_newest() {
        let tmp = tempfile::tempdir().unwrap();
        let cc = tmp.path().join("cc.jsonl");
        let op = |o: &str| json!({"type":"queue-operation","operation":o,"content":"x"});
        write_jsonl(
            &cc,
            &[
                json!({"type":"user","message":{"content":"fix it"}}),
                op("enqueue"),
                op("enqueue"),
                op("popAll"),
                op("popAll"),
                json!({"type":"assistant","message":{"content":"ok"}}),
            ],
        );
        assert_eq!(claude_last_queue_op(&cc).as_deref(), Some("popAll"));
        let none = tmp.path().join("none.jsonl");
        write_jsonl(
            &none,
            &[json!({"type":"user","message":{"content":"fix it"}})],
        );
        assert_eq!(claude_last_queue_op(&none), None);
    }

    #[test]
    fn claude_pending_lists_sent_but_not_taken_in() {
        let tmp = tempfile::tempdir().unwrap();
        let cc = tmp.path().join("cc.jsonl");
        let op = |o: &str, c: Option<&str>, r: Option<&str>| {
            let mut v = json!({"type":"queue-operation","operation":o});
            if let Some(c) = c {
                v["content"] = json!(c);
            }
            if let Some(r) = r {
                v["reason"] = json!(r);
            }
            v
        };
        write_jsonl(
            &cc,
            &[
                json!({"type":"user","message":{"content":"fix it"}}),
                op("enqueue", Some("taken in"), None),
                op(
                    "enqueue",
                    Some("<task-notification>x</task-notification>"),
                    None,
                ),
                op("enqueue", Some("typo"), None),
                op("remove", Some("typo"), None),
                op("remove", Some("taken in"), Some("absorbed_mid_turn")),
                op("enqueue", Some("still waiting"), None),
                op("enqueue", Some("and this"), None),
            ],
        );
        // The task notification is never shown; it stays open but empty.
        assert_eq!(claude_pending(&cc), vec!["still waiting", "and this"]);
        // Taken in mid-turn: no longer pending, and it shows in the thread.
        let mut all = read_lines(&cc).unwrap();
        all.push(op(
            "remove",
            Some("still waiting"),
            Some("absorbed_mid_turn"),
        ));
        all.push(json!({"type":"attachment","attachment":{"type":"queued_command","prompt":"still waiting","commandMode":"prompt"}}));
        write_jsonl(&cc, &all);
        assert_eq!(claude_pending(&cc), vec!["and this"]);
        let texts: Vec<String> = read_claude(&cc, 0)
            .unwrap()
            .iter()
            .flat_map(|m| &m.blocks)
            .filter_map(|b| match b {
                Block::Text(t) => Some(t.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, vec!["fix it", "still waiting"]);
    }

    /// Rows of a transcript, `minute` minutes after the first.
    fn queue_row(operation: &str, content: Option<&str>, minute: u32) -> Value {
        let mut v = json!({"type":"queue-operation","operation":operation,
            "timestamp":format!("2026-12-20T10:{minute:02}:00.000Z")});
        if let Some(c) = content {
            v["content"] = json!(c);
        }
        v
    }
    fn user_row(content: &str, minute: u32) -> Value {
        json!({"type":"user","timestamp":format!("2026-12-20T10:{minute:02}:00.000Z"),
            "message":{"role":"user","content":content}})
    }
    fn pending_after(rows: &[Value]) -> Vec<String> {
        let mut queue = ClaudeQueue::default();
        rows.iter().for_each(|r| queue.line(r));
        queue.pending()
    }

    #[test]
    fn a_resent_queue_is_closed_by_its_prompt() {
        let sent = ["/compact".to_string(), "and\nthis".to_string()];
        let mut rows = vec![
            queue_row("enqueue", Some(&sent[0]), 1),
            queue_row("enqueue", Some(&sent[1]), 2),
            queue_row("enqueue", None, 3),
            queue_row("dequeue", None, 3),
        ];
        assert_eq!(pending_after(&rows), sent);
        rows.push(user_row(&resend_text(&sent), 3));
        assert!(pending_after(&rows).is_empty());
        *rows.last_mut().unwrap() = user_row(&format!("{QUEUE_FILE}/q.md. Read it."), 3);
        assert!(pending_after(&rows).is_empty());
    }

    #[test]
    fn a_notification_dequeued_first_leaves_the_lost_messages() {
        let note = "<task-notification>x</task-notification>";
        let rows = [
            queue_row("enqueue", Some("a"), 1),
            queue_row("enqueue", Some(note), 2),
            queue_row("dequeue", None, 3),
            user_row(note, 3),
        ];
        assert_eq!(pending_after(&rows), ["a"]);
    }

    #[test]
    fn a_commands_output_is_plain() {
        let read = |reader, text: &str| {
            let mut log = ClaudeLog::new(reader, None);
            log.line(&user_row(text, 1), 0);
            match &log.log.msgs[0].blocks[0] {
                Block::Text(t) => t.clone(),
                other => panic!("{other:?}"),
            }
        };
        let end = "</bash-stdout><bash-stderr></bash-stderr>";
        for (output, plain) in [
            ("\u{1b}[31mred\u{1b}[0m\n10%\r100%", "red\n100%"),
            ("10%\r100%", "100%"),
            ("100%\r", "100%"),
        ] {
            let row = format!("<bash-stdout>{output}{end}");
            let want = format!("<bash-stdout>{plain}{end}");
            assert_eq!(read(Reader::Human, &row), want);
            assert_eq!(read(Reader::Agent, &row), row);
        }
    }

    #[test]
    fn an_interrupted_command_is_not_queued() {
        let own = [
            "<bash-input>ls</bash-input>",
            "[Request interrupted by user]",
        ];
        let mut rows: Vec<Value> = own
            .iter()
            .map(|t| queue_row("enqueue", Some(t), 1))
            .collect();
        assert!(pending_after(&rows).is_empty());
        rows.push(queue_row("enqueue", Some("say hi"), 1));
        rows.extend(own.iter().map(|t| queue_row("remove", Some(t), 2)));
        assert_eq!(pending_after(&rows), ["say hi"]);
    }

    #[test]
    fn messages_dequeued_one_by_one_close_one_by_one() {
        let rows = [
            queue_row("enqueue", Some("a"), 1),
            queue_row("enqueue", Some("b"), 1),
            queue_row("enqueue", Some("c"), 1),
            queue_row("dequeue", None, 2),
            queue_row("dequeue", None, 2),
            user_row("a", 2),
            json!({"type":"user","timestamp":"2026-12-20T10:02:00.000Z",
                "message":{"content":[{"type":"text","text":"b"}]}}),
        ];
        assert_eq!(pending_after(&rows), ["c"]);
    }

    #[test]
    fn a_later_prompt_closes_a_lost_message() {
        let lost = queue_row("enqueue", Some("lost"), 5);
        let after = |row: Value| pending_after(&[lost.clone(), row]);
        assert!(after(user_row("something else", 6)).is_empty());
        assert_eq!(after(user_row("something else", 4)), ["lost"]);
        assert_eq!(after(user_row("<bash-input>ls</bash-input>", 6)), ["lost"]);
        let mut result = user_row("", 6);
        result["message"]["content"] = json!([{"type":"tool_result","content":"ok"}]);
        assert_eq!(after(result), ["lost"]);
        for flag in ["isMeta", "isSidechain", "isCompactSummary"] {
            let mut row = user_row("something else", 6);
            row[flag] = json!(true);
            assert_eq!(after(row), ["lost"], "{flag}");
        }
    }

    #[test]
    fn a_dequeued_command_is_closed_by_its_row() {
        let rows = [
            queue_row("enqueue", Some("/compact"), 1),
            queue_row("dequeue", None, 2),
            user_row("<command-name>/compact</command-name>", 2),
        ];
        assert!(pending_after(&rows).is_empty());
    }

    #[test]
    fn a_command_after_a_resent_message_is_closed() {
        let rows = [
            queue_row("enqueue", Some("lost"), 1),
            queue_row("enqueue", None, 2),
            queue_row("dequeue", None, 2),
            user_row("lost", 2),
            queue_row("enqueue", Some("/compact"), 3),
            queue_row("dequeue", None, 4),
            user_row("<command-name>/compact</command-name>", 4),
        ];
        assert!(pending_after(&rows).is_empty());
    }

    #[test]
    fn an_interrupt_leaves_a_waiting_command() {
        // Esc with both queued: Claude Code takes in the text first.
        let rows = [
            queue_row("enqueue", Some("Write a story"), 1),
            queue_row("enqueue", Some("/compact"), 2),
            queue_row("dequeue", None, 3),
            user_row("[Request interrupted by user]", 3),
            user_row("Write a story", 3),
        ];
        assert_eq!(pending_after(&rows), ["/compact"]);
    }

    #[test]
    fn an_interrupt_is_not_a_prompt() {
        for row in [
            "[Request interrupted by user]",
            "[Request interrupted by user for tool use]",
        ] {
            let rows = [queue_row("enqueue", Some("waits"), 1), user_row(row, 2)];
            assert_eq!(pending_after(&rows), ["waits"], "{row}");
        }
    }

    #[test]
    fn a_resent_command_is_closed_by_its_row() {
        // As Claude Code writes it for a prompt given at the start.
        let row = "<command-message>compact</command-message>\n\
                   <command-name>/compact</command-name>";
        let after = |queued: &str| {
            pending_after(&[queue_row("enqueue", Some(queued), 1), user_row(row, 2)])
        };
        assert!(after("/compact").is_empty());
        assert!(after("/compact keep the names").is_empty());
        assert_eq!(after("/clear"), ["/clear"]);
    }

    #[test]
    fn a_resend_without_the_old_messages_closes_all() {
        let rows = [
            queue_row("enqueue", Some("old"), 1),
            queue_row("enqueue", Some("b"), 2),
            queue_row("enqueue", Some("c"), 3),
            queue_row("enqueue", None, 4),
            queue_row("dequeue", None, 4),
            user_row(&resend_text(&["b".to_string(), "c".to_string()]), 4),
        ];
        assert!(pending_after(&rows).is_empty());
    }

    #[test]
    fn unsent_messages_are_at_most_a_week_old() {
        let tmp = tempfile::tempdir().unwrap();
        let cc = tmp.path().join("cc.jsonl");
        let mut undated = queue_row("enqueue", Some("undated"), 0);
        undated.as_object_mut().unwrap().remove("timestamp");
        write_jsonl(&cc, &[queue_row("enqueue", Some("dated"), 0), undated]);
        let sent = chrono::DateTime::parse_from_rfc3339("2026-12-20T10:00:00Z")
            .unwrap()
            .timestamp() as u64;
        let day = 24 * 3600;
        assert_eq!(claude_unsent(&cc, 0, sent + 6 * day), ["dated"]);
        assert!(claude_unsent(&cc, 1, sent + 6 * day).is_empty());
        assert!(claude_unsent(&cc, 0, sent + 8 * day).is_empty());
        assert_eq!(claude_pending(&cc), ["dated", "undated"]);
    }

    #[test]
    fn several_texts_never_start_a_command() {
        let texts = ["/compact".to_string(), "x".to_string()];
        assert_eq!(resend_text(&texts[..1]), "/compact");
        assert!(resend_text(&texts).starts_with("Sent before"));
    }

    #[test]
    fn a_fork_leaves_the_queue_behind() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, dst) = (tmp.path().join("old.jsonl"), tmp.path().join("new.jsonl"));
        // Claude Code writes `type` first.
        let queued = r#"{"type":"queue-operation","operation":"enqueue","timestamp":"2026-12-20T10:03:00.000Z","content":"waits"}"#;
        let rows = [
            user_row("one", 1).to_string(),
            user_row("two", 2).to_string(),
        ];
        std::fs::write(&src, format!("{}\n{queued}\n{}\n", rows[0], rows[1])).unwrap();
        assert_eq!(claude_pending(&src), ["waits"]);
        fork_claude(&src, &dst, "new").unwrap();
        assert!(claude_pending(&dst).is_empty());
        assert_eq!(
            std::fs::read_to_string(&dst).unwrap(),
            format!("{}\n", rows.join("\n"))
        );
    }

    #[test]
    fn claude_rewound_prompt_is_drawn_once() {
        // Esc before any reply put the prompt back in the box, a queued
        // message was joined to it, and the box was sent again: two rows with
        // the same parent (seen in lead-personal-site on 2026-12-08).
        let tmp = tempfile::tempdir().unwrap();
        let cc = tmp.path().join("cc.jsonl");
        let first = "try to match the formatting here for each blog https://taruntrivedi3.github.io/writing.html where each blog has a bounding box, the way there is a title first at the left an dthe image on the right";
        let again = format!("{first}auto taks ^");
        write_jsonl(
            &cc,
            &[
                json!({"type":"user","uuid":"u1","parentUuid":null,"message":{"content":"hi"}}),
                json!({"type":"assistant","uuid":"a1","parentUuid":"u1","message":{"content":[{"type":"text","text":"hello"}]}}),
                json!({"type":"user","uuid":"u2","parentUuid":"a1","message":{"content":first}}),
                json!({"type":"user","uuid":"u3","parentUuid":"a1","message":{"content":again}}),
                json!({"type":"assistant","uuid":"a2","parentUuid":"u3","message":{"content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}]}}),
                json!({"type":"user","uuid":"u4","parentUuid":"a2","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"x"}]}}),
                json!({"type":"user","uuid":"u5","parentUuid":"u4","message":{"content":[{"type":"text","text":"[Request interrupted by user for tool use]"}]}}),
                json!({"type":"user","uuid":"u6","parentUuid":"u5","message":{"content":"next"}}),
            ],
        );
        for reader in [Reader::Human, Reader::Agent] {
            let texts: Vec<String> = read_claude_for(&cc, 0, reader)
                .unwrap()
                .iter()
                .flat_map(|m| &m.blocks)
                .filter_map(|b| match b {
                    Block::Text(t) => Some(t.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                texts,
                vec![
                    "hi".to_string(),
                    "hello".into(),
                    again.clone(),
                    "[Request interrupted by user for tool use]".into(),
                    "next".into(),
                ]
            );
        }
    }

    #[test]
    fn claude_rewound_prompt_after_a_result_keeps_the_result() {
        // The replaced prompt joined the user turn holding a tool result:
        // only the prompt is cut, the result stays.
        let tmp = tempfile::tempdir().unwrap();
        let cc = tmp.path().join("cc.jsonl");
        write_jsonl(
            &cc,
            &[
                json!({"type":"user","uuid":"u1","parentUuid":null,"message":{"content":"go"}}),
                json!({"type":"assistant","uuid":"a1","parentUuid":"u1","message":{"content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}]}}),
                json!({"type":"user","uuid":"u2","parentUuid":"a1","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"x"}]}}),
                json!({"type":"user","uuid":"u3","parentUuid":"u2","message":{"content":"old"}}),
                json!({"type":"user","uuid":"u4","parentUuid":"u2","message":{"content":"new"}}),
            ],
        );
        let msgs = read_claude_for(&cc, 0, Reader::Human).unwrap();
        let last = &msgs.last().unwrap().blocks;
        assert!(matches!(&last[0], Block::Result { id, .. } if id == "t1"));
        assert!(matches!(&last[1], Block::Text(t) if t == "new"));
        assert_eq!(last.len(), 2);
    }

    #[test]
    fn claude_to_pi_to_claude_keeps_tools() {
        let tmp = tempfile::tempdir().unwrap();
        let cc = tmp.path().join("cc.jsonl");
        write_jsonl(
            &cc,
            &[
                json!({"type":"user","message":{"content":"fix it"}}),
                json!({"type":"assistant","message":{"content":[{"type":"thinking","thinking":"","signature":"s"},
                {"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"cargo test"}}]}}),
                json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"1 failed"}]}}),
                json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_2","name":"mcp__x__y","input":{"q":1}}]}}),
                json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_2","content":"mcp out"}]}}),
                json!({"type":"assistant","message":{"content":[{"type":"text","text":"fixed"}]}}),
            ],
        );
        let msgs = normalize(read_claude(&cc, 0).unwrap());
        assert_eq!(msgs.len(), 6);

        // → pi: real toolCall with pi's name, toolResult entries.
        let pi = tmp.path().join("pi.jsonl");
        append_pi(&pi, &msgs, "/w", None, Some("openrouter/qwen/qwen3")).unwrap();
        let lines: Vec<Value> = read_lines(&pi).unwrap();
        let call = lines
            .iter()
            .find(|l| l["message"]["content"][0]["type"] == "toolCall")
            .unwrap();
        assert_eq!(call["message"]["content"][0]["name"], "bash");
        assert_eq!(
            call["message"]["content"][0]["arguments"]["command"],
            "cargo test"
        );
        assert!(lines
            .iter()
            .any(|l| l["message"]["role"] == "toolResult" && l["message"]["toolName"] == "bash"));
        assert_eq!(lines.last().unwrap()["type"], "model_change");

        // pi → neutral again: same calls.
        let back = normalize(read_pi(&pi, 0).unwrap());
        assert_eq!(back, msgs);

        // → Claude: Bash stays a tool_use, the MCP call becomes text.
        let out = tmp.path().join("out.jsonl");
        append_claude(&out, &claude_ready(msgs), "/w", "SID", None, None).unwrap();
        let lines = read_lines(&out).unwrap();
        let kinds: Vec<String> = lines
            .iter()
            .flat_map(|l| {
                l["message"]["content"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            })
            .map(|c| c["type"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            kinds,
            vec!["text", "tool_use", "tool_result", "text", "text", "text"]
        );
        assert!(lines.iter().all(|l| l["sessionId"] == "SID"));
        assert_eq!(lines[1]["parentUuid"], lines[0]["uuid"]);
        // And it reads back to the same text-for-foreign-tools history.
        let reread = normalize(read_claude(&out, 0).unwrap());
        assert_eq!(reread.len(), 6);
    }

    #[test]
    fn read_from_offset_skips_seed() {
        let tmp = tempfile::tempdir().unwrap();
        let cc = tmp.path().join("cc.jsonl");
        write_jsonl(
            &cc,
            &[
                json!({"type":"user","message":{"content":"seeded"}}),
                json!({"type":"assistant","message":{"content":[{"type":"text","text":"seeded reply"}]}}),
                json!({"type":"user","message":{"content":"new"}}),
                json!({"type":"assistant","message":{"content":[{"type":"text","text":"new reply"}]}}),
            ],
        );
        let delta = read_claude(&cc, 2).unwrap();
        assert_eq!(
            delta,
            vec![text(Role::User, "new"), text(Role::Assistant, "new reply")]
        );
    }

    #[test]
    fn pi_follows_active_branch_and_multi_edit_splits() {
        let tmp = tempfile::tempdir().unwrap();
        let pi = tmp.path().join("pi.jsonl");
        write_jsonl(
            &pi,
            &[
                json!({"type":"session","id":"S"}),
                json!({"type":"message","id":"a","parentId":null,"message":{"role":"user","content":"q"}}),
                json!({"type":"message","id":"b","parentId":"a","message":{"role":"assistant","content":[{"type":"text","text":"abandoned"}]}}),
                json!({"type":"message","id":"c","parentId":"a","message":{"role":"assistant","content":[
                {"type":"toolCall","id":"t1","name":"edit","arguments":{"path":"/f","edits":[{"oldText":"1","newText":"2"},{"oldText":"3","newText":"4"}]}}]}}),
                json!({"type":"message","id":"d","parentId":"c","message":{"role":"toolResult","toolCallId":"t1","toolName":"edit","content":[{"type":"text","text":"ok"}]}}),
            ],
        );
        let msgs = normalize(read_pi(&pi, 0).unwrap());
        assert!(
            !format!("{msgs:?}").contains("abandoned"),
            "off-branch entry skipped"
        );
        let out = tmp.path().join("cc.jsonl");
        append_claude(&out, &claude_ready(msgs), "/w", "SID", None, None).unwrap();
        let s = std::fs::read_to_string(out).unwrap();
        assert_eq!(s.matches("\"name\":\"Edit\"").count(), 2);
    }

    #[test]
    fn codex_writer_is_text_only() {
        let msgs = normalize(vec![
            text(Role::User, "go"),
            Msg {
                role: Role::Assistant,
                blocks: vec![Block::Call {
                    id: "1".into(),
                    tool: Tool::Shell {
                        command: "ls".into(),
                    },
                }],
            },
            Msg {
                role: Role::User,
                blocks: vec![Block::Result {
                    id: "1".into(),
                    output: "a.rs".into(),
                    is_error: false,
                }],
            },
        ]);
        let (id, file) = write_codex(&msgs, "/w").unwrap();
        let lines = read_lines(&file).unwrap();
        let back = read_codex(&file, 0).unwrap();
        std::fs::remove_file(&file).unwrap();
        assert_eq!(lines[0]["payload"]["id"], id);
        assert!(lines[0]["payload"].get("model_provider").is_none());
        assert!(lines[2]["payload"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("[called shell] ls"));
        assert_eq!(back.len(), 3);
    }

    #[test]
    fn last_assistant_text_at_reads_the_time() {
        let tmp = tempfile::tempdir().unwrap();
        let cc = tmp.path().join("cc.jsonl");
        write_jsonl(
            &cc,
            &[
                json!({"type":"assistant","timestamp":"2026-12-09T02:14:47.307Z","message":{"content":[{"type":"text","text":"old"}]}}),
                json!({"type":"assistant","timestamp":"2026-12-09T20:35:00.000Z","message":{"content":[{"type":"text","text":"new"}]}}),
                json!({"type":"user","timestamp":"2026-12-09T20:36:00.000Z","message":{"content":"thanks"}}),
            ],
        );
        let want = chrono::DateTime::parse_from_rfc3339("2026-12-09T20:35:00Z")
            .unwrap()
            .timestamp() as u64;
        assert_eq!(
            last_assistant_text_at(Backend::Claude, &cc),
            Some(("new".into(), Some(want)))
        );
    }

    #[test]
    fn turn_error_per_agent() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("t.jsonl");
        let read = |backend, lines: &[Value]| {
            write_jsonl(&file, lines);
            turn_error(backend, &file)
        };
        let pi = json!({"type":"message","message":{"role":"assistant","content":[],"stopReason":"error","errorMessage":"400: {\"message\":\"input (7474 tokens) + max_output_tokens (1037036) exceeds safe limit\",\"type\":\"invalid_request_error\"}"}});
        let claude = json!({"type":"assistant","isSidechain":false,"isApiErrorMessage":true,"error":"billing_error","message":{"model":"<synthetic>","content":[{"type":"text","text":"Credit balance is too low"}]}});
        let codex = json!({"type":"event_msg","payload":{"type":"task_complete","last_agent_message":null,"error":{"message":"{\"type\": \"error\", \"error\": {\"message\": \"stub: too long\"}}","codex_error_info":"other"}}});
        for (backend, mut lines, want, newer) in [
            (
                Backend::Pi,
                vec![pi, json!({"type":"context_edit"})],
                "400: input (7474 tokens) + max_output_tokens (1037036) exceeds safe limit",
                json!({"type":"message","message":{"role":"user","content":[{"type":"text","text":"again"}]}}),
            ),
            (
                Backend::Claude,
                vec![claude.clone(), json!({"type":"last-prompt"})],
                "Credit balance is too low",
                json!({"type":"user","message":{"content":"again"}}),
            ),
            (
                Backend::Codex,
                vec![codex],
                "stub: too long",
                json!({"type":"event_msg","payload":{"type":"task_started"}}),
            ),
        ] {
            assert_eq!(read(backend, &lines).as_deref(), Some(want));
            lines.push(newer);
            assert_eq!(read(backend, &lines), None, "a newer prompt: {backend:?}");
        }
        let aborted = json!({"type":"message","message":{"role":"assistant","content":[],"stopReason":"aborted"}});
        assert_eq!(read(Backend::Pi, &[aborted]), None);
        let good =
            json!({"type":"assistant","message":{"content":[{"type":"text","text":"done"}]}});
        let mut side = claude;
        side["isSidechain"] = json!(true);
        assert_eq!(read(Backend::Claude, &[good, side]), None);
        for payload in [
            json!({"type":"turn_aborted"}),
            json!({"type":"task_complete","last_agent_message":"done"}),
        ] {
            let line = json!({"type":"event_msg","payload":payload});
            assert_eq!(read(Backend::Codex, &[line]), None);
        }
        assert_eq!(turn_error(Backend::Pi, &tmp.path().join("none")), None);
    }

    #[test]
    fn error_line_is_one_short_line() {
        assert_eq!(error_line(" a\n\n  b\tc\n"), "a b c");
        let long = error_line(&"x".repeat(300));
        assert_eq!(long.chars().count(), 200);
        assert!(long.ends_with('…'));
        assert_eq!(error_line("500: {not json}"), "500: {not json}");
    }

    #[test]
    fn last_assistant_text_per_agent() {
        let tmp = tempfile::tempdir().unwrap();
        let cc = tmp.path().join("cc.jsonl");
        write_jsonl(
            &cc,
            &[
                json!({"type":"assistant","message":{"content":[{"type":"text","text":"old"}]}}),
                json!({"type":"assistant","message":{"content":[{"type":"text","text":"## Fixed the bug\nmore"}]}}),
                json!({"type":"user","message":{"content":"thanks"}}),
            ],
        );
        assert_eq!(
            last_assistant_text(Backend::Claude, &cc).as_deref(),
            Some("Fixed the bug")
        );
        let pi = tmp.path().join("pi.jsonl");
        write_jsonl(
            &pi,
            &[
                json!({"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"pi says"}]}}),
            ],
        );
        assert_eq!(
            last_assistant_text(Backend::Pi, &pi).as_deref(),
            Some("pi says")
        );
        let cx = tmp.path().join("cx.jsonl");
        write_jsonl(
            &cx,
            &[
                json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"codex says"}]}}),
            ],
        );
        assert_eq!(
            last_assistant_text(Backend::Codex, &cx).as_deref(),
            Some("codex says")
        );
    }

    #[test]
    fn fork_replaces_id_and_keeps_lines() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("11111111-aaaa.jsonl");
        std::fs::write(&src, "{\"sessionId\":\"11111111-aaaa\",\"uuid\":\"u1\",\"type\":\"user\"}\n{\"type\":\"assistant\",\"uuid\":\"u2\",\"sessionId\":\"11111111-aaaa\",\"message\":{\"model\":\"claude-x\"}}\n").unwrap();
        let dst = tmp.path().join("new.jsonl");
        fork_claude(&src, &dst, "22222222-bbbb").unwrap();
        let out = std::fs::read_to_string(&dst).unwrap();
        assert!(!out.contains("11111111-aaaa") && out.matches("22222222-bbbb").count() == 2);
        assert_eq!(line_count(&dst), 2);
        assert_eq!(claude_leaf(&dst).as_deref(), Some("u2"));
        assert_eq!(claude_last_model(&dst).as_deref(), Some("claude-x"));
        assert!(part_path(&dst)
            .to_string_lossy()
            .ends_with("new.jsonl.part"));
    }

    #[test]
    fn cap_keeps_head_and_tail() {
        let s = format!("{}END", "a".repeat(100));
        let c = cap(&s, 30);
        assert!(c.starts_with("aaaa") && c.ends_with("END") && c.contains("omitted"));
    }

    #[test]
    fn claude_project_dir_encoding() {
        let d = claude_project_dir("/home/sky/sky_workdir/feature-plugin/.claude/worktrees/x");
        assert!(d.ends_with("-home-sky-sky-workdir-feature-plugin--claude-worktrees-x"));
    }
}
