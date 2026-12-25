// web/ask.rs — The card for a question an agent stops at: what it asks, from Claude Code's PermissionRequest hook where it fits the screen, else from the screen.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{json, Value};
use unicode_width::UnicodeWidthStr;

use super::pane::{self, hides_key, is_dashes, is_line, is_tabs, letters, strip_bar, Choice, Menu};
use crate::paths;

// ---------------------------------------------------------------------------
// What the hook records
// ---------------------------------------------------------------------------

/// How many inputs are kept for a session: more than one message has calls.
const KEPT: usize = 32;

/// `orchestra ask-hook <session id>`: Claude Code runs it when it is about to
/// ask, with the tool and its input on stdin. Prints nothing and never fails:
/// output or an error could change what Claude Code does.
pub fn hook_cli() {
    let id = std::env::args().nth(2).unwrap_or_default();
    let is_id = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    if id.is_empty() || !id.chars().all(is_id) {
        return;
    }
    let mut input = String::new();
    if std::io::stdin().read_to_string(&mut input).is_ok() {
        let _ = record(&paths::asks_dir().join(id), &input);
    }
}

fn record(dir: &Path, input: &str) -> std::io::Result<()> {
    let Ok(Value::Object(mut all)) = serde_json::from_str::<Value>(input) else {
        return Ok(());
    };
    if !all.get("tool_name").is_some_and(Value::is_string) {
        return Ok(());
    }
    let kept = ["tool_name", "tool_input", "agent_type", "agent_id"];
    all.retain(|k, _| kept.contains(&k.as_str()));
    std::fs::create_dir_all(dir)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let file = dir.join(format!("{now:020}.json"));
    let tmp = file.with_extension("tmp");
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?
        .write_all(Value::Object(all).to_string().as_bytes())?;
    std::fs::rename(&tmp, &file)?;
    for old in files(dir).iter().rev().skip(KEPT) {
        let _ = std::fs::remove_file(old);
    }
    Ok(())
}

/// The recorded inputs, oldest first.
fn files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|f| Some(f.ok()?.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .collect();
    files.sort();
    files
}

/// A tool Claude Code asked about, with its complete input.
#[derive(Debug, PartialEq)]
pub struct Ask {
    tool: String,
    input: Value,
    /// The subagent that asks.
    agent: Option<String>,
    /// Which one: Claude Code sends it for subagents only.
    id: Option<String>,
}

impl Ask {
    fn parse(text: &str) -> Option<Ask> {
        let v: Value = serde_json::from_str(text).ok()?;
        Some(Ask {
            tool: v["tool_name"].as_str()?.to_string(),
            input: v["tool_input"].clone(),
            agent: v["agent_type"].as_str().map(str::to_string),
            id: v["agent_id"].as_str().map(str::to_string),
        })
    }

    /// Whether "Yes" runs the same. A description runs nothing.
    fn is_same(&self, other: &Ask) -> bool {
        self.tool == other.tool
            && match self.tool.as_str() {
                "Bash" => self.input["command"] == other.input["command"],
                _ => self.input == other.input,
            }
    }
}

/// What the session `id` asked last, newest first. All of it can be open:
/// Claude Code runs the hook for read-only calls of one message at once. Only
/// of plans an agent has one open at a time, the newest.
pub fn recent(id: &str) -> Vec<Ask> {
    recent_in(&paths::asks_dir().join(id))
}

fn recent_in(dir: &Path) -> Vec<Ask> {
    let mut agents = HashSet::new();
    files(dir)
        .iter()
        .rev()
        .filter_map(|f| Ask::parse(&std::fs::read_to_string(f).ok()?))
        .filter(|a| a.tool != "ExitPlanMode" || agents.insert(a.id.clone()))
        .collect()
}

// ---------------------------------------------------------------------------
// The card
// ---------------------------------------------------------------------------

/// The longest body, in characters.
const BODY: usize = 20_000;

/// What the page draws over the options. All text is ready to show.
#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Card {
    /// "Run this command?", or the question itself.
    pub title: String,
    /// The agent's own words for it.
    pub note: String,
    /// "general-purpose": the subagent that asks.
    pub agent: String,
    /// command | file | diff | text | plan; "" without a body.
    pub kind: &'static str,
    /// The file's path, over the body.
    pub path: String,
    /// The command, the file's text, the change with "-" and "+" before its
    /// lines, or the plan in Markdown.
    pub body: String,
    /// Why Claude Code asks.
    pub reasons: Vec<String>,
    /// Seconds until it is blocked by itself.
    pub left: Option<u32>,
    /// The form has a question before this one: Left goes there.
    pub back: bool,
    /// A part is out of sight, and is not known.
    pub cut: bool,
}

/// The card for `menu`, on a screen `cols` wide, and its options. `asks` is
/// what the hook recorded, newest first; it counts only when what the screen
/// shows is part of it: the card must not show another command than the one
/// "Yes" runs.
pub fn card(menu: &Menu, cols: usize, asks: &[Ask]) -> (Card, Vec<Choice>) {
    let seen = Seen::of(menu, cols);
    if hides_key(&menu.lines) {
        let card = Card {
            title: menu.text.clone(),
            ..Card::default()
        };
        return (card, menu.options.clone());
    }
    // Two calls can wait at the same time: the very command goes first, and of
    // two inputs that fit neither is known to be the one on the screen.
    let ask = asks.iter().find(|a| a.is_command(&seen)).or_else(|| {
        let mut fit = asks.iter().filter(|a| a.fits(menu, &seen));
        let newest = fit.next()?;
        fit.all(|a| a.is_same(newest)).then_some(newest)
    });
    let (mut card, choices) = match ask {
        Some(a) => a.card(menu, &seen),
        None => (seen.card(menu), menu.options.clone()),
    };
    card.body = shortened(card.body);
    (card, choices)
}

fn shortened(mut body: String) -> String {
    let count = body.chars().count();
    if let Some((end, _)) = body.char_indices().nth(BODY) {
        body.truncate(end);
        body.push_str(&format!("\n… {} more characters", count - BODY));
    }
    body
}

// ---------------------------------------------------------------------------
// From the screen
// ---------------------------------------------------------------------------

/// The lines over the options, in their parts.
#[derive(Debug, Default)]
struct Seen {
    cols: usize,
    /// What it is, over the first dashed line.
    head: Vec<String>,
    /// Between the dashed lines, as it was before the terminal wrapped it.
    body: Vec<String>,
    /// Why it asks, and the question.
    below: Vec<String>,
    tabs: Option<String>,
    /// There is a dashed line.
    parted: bool,
    /// The top is out of sight.
    hidden: bool,
}

/// In characters, as `without_margin` counts them.
fn indent(l: &str) -> usize {
    l.chars().count() - l.trim_start().chars().count()
}

/// `l` without its first `margin` characters.
fn without_margin(l: &str, margin: usize) -> &str {
    l.char_indices().nth(margin).map_or("", |(i, _)| &l[i..])
}

/// Without the empty lines at both ends.
fn trimmed(lines: &[String]) -> Vec<String> {
    let is_text = |l: &String| !l.trim().is_empty();
    match (
        lines.iter().position(is_text),
        lines.iter().rposition(is_text),
    ) {
        (Some(a), Some(b)) => lines[a..=b].to_vec(),
        _ => Vec::new(),
    }
}

/// Undoes the terminal's wrap of code. Only lines with Claude Code's border:
/// it wraps those between words, and the space goes to the next line. Only a
/// word that is wider than a line is broken itself.
fn rejoin(lines: &[String], cols: usize) -> Vec<String> {
    let has_bar = |l: &str| l.trim_start().starts_with('│');
    let mut out: Vec<String> = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        let text = strip_bar(l);
        let goes_on = i > 0 && cols > 0 && has_bar(l) && has_bar(&lines[i - 1]) && {
            let width = lines[i - 1].width();
            let word = text
                .strip_prefix(' ')
                .filter(|t| t.starts_with(|c: char| !c.is_whitespace()))
                .and_then(|t| t.split_whitespace().next());
            let before = strip_bar(&lines[i - 1]);
            let line = (cols - 1).saturating_sub(width - before.width());
            let last = before.rsplit(char::is_whitespace).next().unwrap_or("");
            let next = text.split(char::is_whitespace).next().unwrap_or("");
            let is_word = !last.is_empty() && !next.is_empty();
            (width + 1 >= cols && is_word && last.width() + next.width() > line)
                || word.is_some_and(|w| width + 1 + w.width() > cols - 1)
        };
        match out.last_mut() {
            Some(last) if goes_on => last.push_str(text),
            _ => out.push(text.to_string()),
        }
    }
    out
}

/// Undoes the terminal's wrap of text: one entry for each line as it was.
fn prose(lines: &[String], cols: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    // The width of the row before, unless that one was empty.
    let mut before: Option<usize> = None;
    for l in lines {
        let text = strip_bar(l).trim();
        let Some(word) = text.split_whitespace().next() else {
            before = None;
            continue;
        };
        let goes_on = before.is_some_and(|width| {
            let warns = out.last().is_some_and(|l| l.starts_with('⚠'));
            !text.starts_with('⚠') && (warns || width + 1 + word.width() > cols.saturating_sub(1))
        });
        match out.last_mut() {
            Some(last) if goes_on => {
                last.push(' ');
                last.push_str(text);
            }
            _ => out.push(text.to_string()),
        }
        before = Some(l.width());
    }
    out
}

impl Seen {
    fn of(menu: &Menu, cols: usize) -> Seen {
        let (tabs, lines): (Vec<String>, Vec<String>) =
            menu.lines.iter().cloned().partition(|l| is_tabs(l));
        let first = lines.iter().position(|l| is_dashes(l));
        let last = lines.iter().rposition(|l| is_dashes(l));
        let (head, body, below) = match (first, last) {
            (Some(a), Some(b)) if a < b => (&lines[..a], &lines[a + 1..b], &lines[b + 1..]),
            // The top is out of sight.
            (Some(a), _) => (&lines[..0], &lines[..a], &lines[a + 1..]),
            _ => (&lines[..0], &lines[..0], &lines[..]),
        };
        let body = rejoin(body, cols);
        let margin = body
            .iter()
            .filter(|l| !l.trim().is_empty())
            .map(|l| indent(l))
            .min()
            .unwrap_or(0);
        let body: Vec<String> = body
            .iter()
            .map(|l| without_margin(l, margin).to_string())
            .collect();
        let below: Vec<String> = below.iter().filter(|l| !is_line(l)).cloned().collect();
        Seen {
            cols,
            head: trimmed(head),
            body: trimmed(&body),
            below: trimmed(&below),
            tabs: tabs.into_iter().next(),
            parted: first.is_some(),
            hidden: menu.hidden || (first.is_some() && first == last),
        }
    }

    /// What `below` says, without the time left, which has its own field.
    fn says(&self) -> Vec<String> {
        without_time(prose(&self.below, self.cols))
    }

    fn question(&self) -> Option<String> {
        question_in(&self.says())
    }

    fn left(&self) -> Option<u32> {
        pane::seconds_left(&self.below.join(" "))
    }

    /// Why it asks. Only a prompt with dashed lines tells that apart.
    fn reasons(&self) -> Vec<String> {
        if !self.parted {
            return Vec::new();
        }
        let mut says = self.says();
        if let Some(i) = says.iter().rposition(|l| l.ends_with('?')) {
            says.remove(i);
        }
        says.iter()
            .map(|l| l.strip_prefix('⚠').unwrap_or(l).trim().to_string())
            .collect()
    }

    /// The form has a question before this one.
    fn back(&self) -> bool {
        self.tabs.as_ref().is_some_and(|t| t.contains(['✔', '☒']))
    }

    /// The card when only the screen is known.
    fn card(&self, menu: &Menu) -> Card {
        let mut card = Card {
            reasons: self.reasons(),
            left: self.left(),
            back: self.back(),
            cut: self.hidden,
            ..Card::default()
        };
        let title = match self.parted {
            true => self.fill_parted(&mut card),
            false => self.fill_plain(&mut card),
        };
        let first = || menu.text.lines().find(|l| !l.trim().is_empty());
        card.title = title
            .or_else(|| first().map(|l| l.trim().to_string()))
            .unwrap_or_else(|| "The agent asks something".to_string());
        card
    }

    /// A prompt with dashed lines around a command or a file.
    fn fill_parted(&self, card: &mut Card) -> Option<String> {
        let head = self.head.first().map_or("", |l| strip_bar(l).trim());
        let (title, kind) = match head {
            h if h.starts_with("Bash command") => (Some("Run this command?"), "command"),
            h if h.starts_with("Edit file") => (Some("Edit this file?"), "diff"),
            h if h.starts_with("Create file") || h.starts_with("Write file") => {
                (Some("Create this file?"), "file")
            }
            h if h.starts_with("Fetch") => (Some("Fetch this page?"), "text"),
            _ => (None, "text"),
        };
        card.body = self.body.join("\n");
        if !card.body.is_empty() {
            card.kind = kind;
        }
        card.agent = head
            .split_once("from the ")
            .and_then(|(_, rest)| rest.split_once(" agent"))
            .map_or(String::new(), |(name, _)| name.to_string());
        let rest = self.head.get(1..).unwrap_or_default();
        match kind {
            "diff" | "file" => {
                card.path = rest
                    .first()
                    .map_or(String::new(), |l| strip_bar(l).trim().to_string());
            }
            _ => card.note = prose(rest, self.cols).join(" "),
        }
        title.map(str::to_string).or_else(|| self.question())
    }

    /// Codex, pi, and forms.
    fn fill_plain(&self, card: &mut Card) -> Option<String> {
        let mut lines = self.below.clone();
        let is_command = |l: &String| l.trim_start().starts_with("$ ");
        if let Some(from) = lines.iter().position(is_command) {
            let margin = indent(&lines[from]) + "$ ".len();
            let mut body = Vec::new();
            for l in lines[from..]
                .iter_mut()
                .take_while(|l| !l.trim().is_empty())
            {
                let l = std::mem::take(l);
                let text = match l.trim_start().strip_prefix("$ ") {
                    Some(t) => t,
                    None => without_margin(&l, indent(&l).min(margin)),
                };
                body.push(text.to_string());
            }
            card.kind = "command";
            card.body = body.join("\n");
        }
        let mut says = without_time(prose(&lines, self.cols));
        let title = question_in(&says).or_else(|| says.first().cloned());
        if let Some(i) = says.iter().rposition(|l| Some(l) == title.as_ref()) {
            says.remove(i);
        }
        card.note = says.join("\n");
        title
    }
}

fn question_in(says: &[String]) -> Option<String> {
    says.iter().rfind(|l| l.ends_with('?')).cloned()
}

fn without_time(mut says: Vec<String>) -> Vec<String> {
    // The last one: a reason can quote these words.
    let time = says.iter().rposition(|l| pane::seconds_left(l).is_some());
    if let Some(i) = time {
        says.remove(i);
    }
    says
}

// ---------------------------------------------------------------------------
// From the hook's input
// ---------------------------------------------------------------------------

/// Whether the screen's `part` is in `whole`. Nothing proves nothing.
fn within(part: &str, whole: &str) -> bool {
    !part.is_empty() && whole.contains(part)
}

/// Whether `shown` is all of `whole`, or its end when the top is `hidden`.
fn is_all_or_end(shown: &str, whole: &str, hidden: bool) -> bool {
    !shown.is_empty() && (shown == whole || (hidden && whole.ends_with(shown)))
}

/// `s` without white space, which the terminal's wrap changes.
fn signs(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

/// A line of a file or a change, without white space.
struct Row {
    /// '-', '+', or ' ' for a line that stays as it is.
    sign: char,
    text: String,
}

/// The numbered rows of a file or a change, each with the rows the terminal
/// wrapped it to. In a `change` Claude Code repeats the sign on each of those.
/// The rows before the first number are left out: their number is out of sight.
fn rows(body: &[String], change: bool) -> Vec<Row> {
    // Where a line's number starts and ends. The text can start with one too,
    // but that stands to the right of them.
    let number = |l: &str| {
        let from = indent(l);
        let digits = l.trim_start().bytes().take_while(u8::is_ascii_digit);
        let digits = digits.count();
        (digits > 0).then_some((from, from + digits))
    };
    let from = body.iter().filter_map(|l| Some(number(l)?.0)).min();
    let to = body.iter().filter_map(|l| Some(number(l)?.1)).min();
    let mut out: Vec<Row> = Vec::new();
    for l in body {
        let line = number(l).filter(|(a, b)| Some(*a) == from || Some(*b) == to);
        if let Some((_, end)) = line {
            let text = without_margin(l, end);
            let text = text.strip_prefix(' ').unwrap_or(text);
            let sign = text.chars().next().filter(|c| matches!(c, '-' | '+'));
            let sign = sign.filter(|_| change);
            out.push(Row {
                sign: sign.unwrap_or(' '),
                text: signs(&text[sign.map_or(0, char::len_utf8)..]),
            });
        } else if let Some(row) = out.last_mut() {
            let text = l.trim_start();
            let sign = Some(row.sign).filter(|s| *s != ' ');
            let text = sign.and_then(|s| text.strip_prefix(s)).unwrap_or(text);
            row.text.push_str(&signs(text));
        }
    }
    out
}

/// Whether putting `new` in the place of `old`, once or everywhere (`all`),
/// makes `now` of `was`.
fn is_replaced(was: &str, now: &str, old: &str, new: &str, all: bool) -> bool {
    if old.is_empty() {
        return was.is_empty() && now == new;
    }
    if all {
        return was.contains(old) && was.replace(old, new) == now;
    }
    was.len() + new.len() == now.len() + old.len()
        && was.char_indices().any(|(i, _)| {
            was[i..].starts_with(old)
                && now.get(..i) == Some(&was[..i])
                && now[i..].starts_with(new)
                && now[i + new.len()..] == was[i + old.len()..]
        })
}

/// Whether `rows`, the end of a change whose top is out of sight, are the end
/// of putting `new` in the place of `old`.
fn is_end_of(rows: &[Row], was: &str, now: &str, old: &str, new: &str) -> bool {
    let same: usize = was
        .chars()
        .rev()
        .zip(now.chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a.len_utf8())
        .sum();
    let first = rows.first().map_or(' ', |r| r.sign);
    // What both have after the change, which can start with a part of it.
    (0..=same).any(|after| {
        let (Some(a), Some(b)) = (was.get(..was.len() - after), now.get(..now.len() - after))
        else {
            return false;
        };
        // "+" rows follow their "-" rows: without any "+" there is none, and
        // without any "-" they are out of sight only when a "+" row is first.
        b.is_empty() == new.is_empty()
            && !(a.is_empty() && b.is_empty())
            && new.ends_with(b)
            && old.ends_with(a)
            && (!a.is_empty() || first == '+')
            && (a != old || b == new || first != '-')
    })
}

/// An option's label as its tick mark ("[✔] ") and the rest.
fn ticked(label: &str) -> (&str, &str) {
    let mark = label
        .strip_prefix('[')
        .and_then(|l| l.split_once("] "))
        .filter(|(mark, _)| mark.chars().count() == 1);
    match mark {
        Some((_, rest)) => label.split_at(label.len() - rest.len()),
        None => ("", label),
    }
}

/// `letters` of the names and texts in `v`, one after the other.
fn all_letters(v: &Value, out: &mut String) {
    match v {
        Value::String(s) => out.push_str(&letters(s)),
        Value::Array(list) => list.iter().for_each(|v| all_letters(v, out)),
        Value::Object(map) => {
            for (k, v) in map {
                out.push_str(&letters(k));
                all_letters(v, out);
            }
        }
        _ => {}
    }
}

fn list<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v[key].as_array().map_or(&[], Vec::as_slice)
}

impl Ask {
    fn text(&self, key: &str) -> &str {
        self.input[key].as_str().unwrap_or("")
    }

    /// The file it is about.
    fn path(&self) -> &str {
        match self.text("file_path") {
            "" => self.text("notebook_path"),
            p => p,
        }
    }

    /// Whether the screen shows exactly this command, all of it.
    fn is_command(&self, seen: &Seen) -> bool {
        let shown = signs(&seen.body.concat());
        self.tool == "Bash"
            && !seen.hidden
            && !shown.is_empty()
            && shown == signs(self.text("command"))
    }

    /// Whether the file or the change on the screen is what this input makes.
    /// The screen has whole lines; an edit can replace a part of one.
    fn has_rows(&self, seen: &Seen) -> bool {
        let is_file = self.tool == "Write";
        let rows = rows(&seen.body, !is_file);
        let side = |not: char| -> String {
            let side = rows.iter().filter(|r| r.sign != not);
            side.map(|r| r.text.as_str()).collect()
        };
        let (was, now) = (side('+'), side('-'));
        if is_file {
            return is_all_or_end(&now, &signs(self.text("content")), seen.hidden);
        }
        let edits = match self.tool.as_str() {
            "Edit" => std::slice::from_ref(&self.input),
            "MultiEdit" => list(&self.input, "edits"),
            // A cell's old text is not in the input: only a new cell is sure.
            _ => {
                let new = signs(self.text("new_source"));
                return rows.iter().all(|r| r.sign == '+')
                    && is_all_or_end(&now, &new, seen.hidden);
            }
        };
        let edits: Vec<(String, String, bool)> = edits
            .iter()
            .map(|e| {
                let text = |key: &str| signs(e[key].as_str().unwrap_or(""));
                let all = e["replace_all"] == json!(true);
                (text("old_string"), text("new_string"), all)
            })
            .collect();
        // Nothing but white space changes: which line it is cannot be told.
        if rows.iter().all(|r| r.sign == ' ') || edits.iter().any(|(old, new, _)| old == new) {
            return false;
        }
        match &edits[..] {
            [(old, new, all)] => {
                is_replaced(&was, &now, old, new, *all)
                    || (seen.hidden && !all && is_end_of(&rows, &was, &now, old, new))
            }
            _ => {
                let mut text = was;
                for (old, new, all) in &edits {
                    if old.is_empty() || !text.contains(old) {
                        return false;
                    }
                    text = text.replacen(old, new, if *all { usize::MAX } else { 1 });
                }
                text == now
            }
        }
    }

    /// Whether this is what the screen asks about.
    fn fits(&self, menu: &Menu, seen: &Seen) -> bool {
        match self.tool.as_str() {
            "Bash" => {
                let shown = signs(&seen.body.concat());
                let command = signs(self.text("command"));
                self.is_command(seen) || (seen.hidden && is_all_or_end(&shown, &command, true))
            }
            "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => {
                let name = self.path().rsplit('/').next().unwrap_or("");
                let asks = seen.question().unwrap_or_default();
                !name.is_empty()
                    && menu.lines.iter().any(|l| l.contains(name))
                    && [
                        "Do you want to make this edit",
                        "Do you want to create",
                        "Do you want to overwrite",
                    ]
                    .iter()
                    .any(|q| asks.starts_with(q))
                    && self.has_rows(seen)
            }
            "AskUserQuestion" => self.question(menu, seen).is_some(),
            "ExitPlanMode" => {
                let plan = self.text("plan");
                let plan = [letters(plan), letters(&pane::without_links(plan))];
                let body = seen.body.iter().map(|l| letters(l));
                let mut body = body.filter(|l| !l.is_empty()).peekable();
                pane::asks_for_plan(&menu.lines)
                    && body.peek().is_some()
                    && body.all(|l| plan.iter().any(|p| p.contains(&l)))
            }
            _ => {
                let mut all = String::new();
                all_letters(&self.input, &mut all);
                let mut lines = seen.body.iter().filter(|l| !l.trim().is_empty());
                !seen.body.is_empty() && lines.all(|l| within(&letters(l), &all))
            }
        }
    }

    /// Which question of the form is on the screen.
    fn question(&self, menu: &Menu, seen: &Seen) -> Option<usize> {
        let says = letters(&seen.says().join(" "));
        list(&self.input, "questions").iter().position(|q| {
            let options = list(q, "options");
            let mut shown = menu
                .options
                .iter()
                .filter_map(|c| Some((options.get(c.number?.checked_sub(1)?)?, c)))
                .peekable();
            let asked = letters(q["question"].as_str().unwrap_or(""));
            shown.peek().is_some()
                && (says.is_empty() || asked.contains(&says))
                && shown.all(|(o, c)| {
                    let label = letters(o["label"].as_str().unwrap_or(""));
                    let on_screen = letters(ticked(&c.label).1);
                    !label.is_empty()
                        && !on_screen.is_empty()
                        && (on_screen.starts_with(&label) || label.starts_with(&on_screen))
                })
        })
    }

    fn card(&self, menu: &Menu, seen: &Seen) -> (Card, Vec<Choice>) {
        let mut choices = menu.options.clone();
        let mut card = Card {
            agent: self.agent.clone().unwrap_or_default(),
            reasons: seen.reasons(),
            left: seen.left(),
            back: seen.back(),
            ..Card::default()
        };
        let input = || serde_json::to_string_pretty(&self.input).unwrap_or_default();
        let asks = seen.question();
        let own = |key: &str| self.text(key).to_string();
        match self.tool.as_str() {
            "Bash" => {
                card.title = "Run this command?".into();
                card.note = own("description");
                (card.kind, card.body) = ("command", own("command"));
            }
            "Edit" => {
                card.title = "Edit this file?".into();
                if self.input["replace_all"] == json!(true) {
                    card.note = "Every place in the file".into();
                }
                let old = self.text("old_string").lines().map(|l| format!("-{l}"));
                let new = self.text("new_string").lines().map(|l| format!("+{l}"));
                card.path = self.path().into();
                card.kind = "diff";
                card.body = old.chain(new).collect::<Vec<_>>().join("\n");
            }
            "Write" => {
                let over = asks.is_some_and(|q| q.contains("overwrite"));
                card.title = match over {
                    true => "Overwrite this file?".into(),
                    false => "Create this file?".into(),
                };
                card.path = self.path().into();
                (card.kind, card.body) = ("file", own("content"));
            }
            "WebFetch" => {
                card.title = "Fetch this page?".into();
                card.note = own("prompt");
                (card.kind, card.body) = ("text", own("url"));
            }
            "ExitPlanMode" => {
                card.title = "Go ahead with this plan?".into();
                (card.kind, card.body) = ("plan", own("plan"));
            }
            "AskUserQuestion" => {
                if let Some(at) = self.question(menu, seen) {
                    let question = &list(&self.input, "questions")[at];
                    card.title = question["question"].as_str().unwrap_or("").into();
                    card.back = at > 0;
                    choices = whole_choices(question, &menu.options);
                }
            }
            tool => {
                let of_server = tool
                    .strip_prefix("mcp__")
                    .and_then(|t| t.split_once("__"))
                    .map(|(server, name)| format!("Use {name} of {server}?"));
                if of_server.is_none() {
                    card.path = self.path().into();
                    card.note = own("description");
                }
                card.title = of_server.or(asks).unwrap_or_else(|| format!("Use {tool}?"));
                (card.kind, card.body) = ("text", input());
            }
        }
        (card, choices)
    }
}

/// The options of `question` with their whole text, with the keys and ticks of
/// those on the screen, then what the form adds to them.
fn whole_choices(question: &Value, shown: &[Choice]) -> Vec<Choice> {
    let options = list(question, "options");
    let text = |o: &Value, key: &str| o[key].as_str().unwrap_or("").to_string();
    let mut out: Vec<Choice> = Vec::new();
    for (i, o) in options.iter().enumerate() {
        let n = i + 1;
        let on_screen = shown.iter().find(|c| c.number == Some(n));
        let (key, tick) = match on_screen {
            Some(c) => (c.key.clone(), ticked(&c.label).0),
            // Out of sight.
            None if n < 10 => (n.to_string(), ""),
            None => continue,
        };
        let description = text(o, "description");
        let is_unknown = on_screen.is_none() && question["multiSelect"] == json!(true);
        out.push(Choice {
            number: Some(n),
            key,
            label: format!("{tick}{}", text(o, "label")),
            description: match is_unknown {
                true => format!("May be ticked already. {description}")
                    .trim_end()
                    .to_string(),
                false => description,
            },
        });
    }
    let is_added = |c: &&Choice| c.number.is_none_or(|n| n > options.len());
    out.extend(shown.iter().filter(is_added).cloned());
    out
}

#[cfg(test)]
mod tests {
    use super::super::pane::Pane;
    use super::*;

    macro_rules! fixture {
        ($name:literal) => {
            (
                include_str!(concat!("fixtures/", $name, ".screen.txt")),
                include_str!(concat!("fixtures/", $name, ".hook.json")),
            )
        };
    }

    fn menu_of(screen: &str, cols: usize) -> Menu {
        Pane::sized(screen, cols, 40).menu().unwrap()
    }

    fn ask(hook: &str) -> Ask {
        Ask::parse(hook).unwrap()
    }

    /// The card of an 80 columns wide screen.
    fn card_of(screen: &str, hooks: &[&str]) -> (Card, Vec<Choice>) {
        let asks: Vec<Ask> = hooks.iter().map(|h| ask(h)).collect();
        card(&menu_of(screen, 80), 80, &asks)
    }

    fn command(hook: &str) -> String {
        ask(hook).text("command").to_string()
    }

    /// The question of Rohan's report.
    fn sample() -> String {
        r#"RULE
 Bash command
 Write the test plan
DASH
 │ open(p,"w").write(t)
 │ EOF
 │ cat /root/.orchestra/tasks/01a2ab05-fbd8-7c22-b8fa-8c9349b6d28a/test-plan.md
 │  | sed -n '1p;25,60p'; git worktree list | grep -c test-main
DASH

 │ Dangerous rm operation on possibly-empty variable path: $SP/*.sh in `rm -rf
 │ tui/target $SP/tests-copy $SP/*.sh` (rewrite it as "${SP:?}"/*.sh or use a
 │ literal path)
 ⚠ Claude Code will automatically block this request in 1:00, to avoid holding
 up an unattended session

 Do you want to proceed?
 ❯ 1. Yes
   2. No

 tab to amend · ctrl+x r to report unwanted prompt · esc to cancel
"#
        .replace("RULE", &"─".repeat(80))
        .replace("DASH", &"╌".repeat(80))
    }

    const CODEX: &str = "› do it\n\n• I'll run it.\n\n\n  Would you like to run the following command?\n\n  $ touch foo\n\n› 1. Yes, proceed (y)\n  2. Yes, and don't ask again for commands that start with `touch` (p)\n  3. No, and tell Codex what to do differently (esc)\n\n  Press enter to confirm or esc to cancel\n";

    fn pi_trust() -> String {
        let rule = "─".repeat(80);
        format!("{rule}\n Trust project folder?\n /tmp/x\n   Trust\n → Trust parent folder (/tmp)\n   Do not trust\n ↑↓ navigate  enter select  escape/ctrl+c cancel\n{rule}\n")
    }

    #[test]
    fn every_real_prompt_keeps_its_buttons() {
        let (sample, pi) = (sample(), pi_trust());
        for (screen, cols, rows) in [
            (fixture!("rm").0, 80, 40),
            (fixture!("rmw").0, 160, 40),
            (fixture!("edit").0, 80, 40),
            (fixture!("write").0, 80, 40),
            (fixture!("ask").0, 80, 40),
            (fixture!("web").0, 80, 40),
            (fixture!("plan").0, 80, 40),
            (fixture!("sub").0, 80, 40),
            (fixture!("long").0, 80, 24),
            (fixture!("longask").0, 80, 24),
            (fixture!("longedit").0, 80, 40),
            (include_str!("fixtures/twocalls.screen.txt"), 80, 24),
            (fixture!("tallplan").0, 80, 24),
            (fixture!("longplan1").0, 80, 24),
            (fixture!("longplan2").0, 80, 24),
            (fixture!("longplan3").0, 80, 24),
            (fixture!("plandashes").0, 80, 24),
            (fixture!("planjust").0, 80, 24),
            (&sample, 80, 40),
            (CODEX, 80, 40),
            (&pi, 80, 40),
        ] {
            let pane = Pane::sized(screen, cols, rows);
            let options = pane.asks().options;
            assert!(!options.is_empty(), "{screen}");
            assert_eq!(options, pane.menu().unwrap().options, "{screen}");
        }
    }

    #[test]
    fn the_newest_inputs_are_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("asks");
        for bad in ["", "no json", "[1]", r#"{"tool_name": 1}"#] {
            record(&dir, bad).unwrap();
        }
        assert!(!dir.exists());
        for i in 0..KEPT + 2 {
            let input = json!({"tool_name": "Bash", "tool_input": {"command": format!("c{i}")},
                "agent_type": "x", "agent_id": format!("a{i}"), "cwd": "/secret"});
            record(&dir, &input.to_string()).unwrap();
        }
        let asks = recent_in(&dir);
        let commands: Vec<&str> = asks.iter().map(|a| a.text("command")).collect();
        let newest: Vec<String> = (2..KEPT + 2).rev().map(|i| format!("c{i}")).collect();
        assert_eq!(commands, newest);
        assert_eq!(asks[0].agent.as_deref(), Some("x"));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), KEPT);
        for f in files(&dir) {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&f).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            assert!(!std::fs::read_to_string(&f).unwrap().contains("secret"));
        }
    }

    /// `hook` as the subagent `id` sends it.
    fn of_agent(hook: &str, id: &str) -> String {
        let mut hook: Value = serde_json::from_str(hook).unwrap();
        hook["agent_id"] = json!(id);
        hook.to_string()
    }

    /// The card when `hooks` were recorded in this order, the newest last.
    fn recorded(screen: &str, hooks: &[&str]) -> Card {
        let tmp = tempfile::tempdir().unwrap();
        for h in hooks {
            record(tmp.path(), h).unwrap();
        }
        card(&menu_of(screen, 80), 80, &recent_in(tmp.path())).0
    }

    #[test]
    fn every_input_counts_but_of_plans_the_newest() {
        let tmp = tempfile::tempdir().unwrap();
        let plan = |text: &str| {
            json!({"tool_name": "ExitPlanMode", "tool_input": {"plan": text}}).to_string()
        };
        let (a1, a2) = (of_agent(&plan("a1"), "a"), of_agent(&plan("a2"), "a"));
        for h in [&bash("m1"), &a1, &plan("p1"), &bash("m2"), &plan("p2"), &a2] {
            record(tmp.path(), h).unwrap();
        }
        let asks = recent_in(tmp.path());
        let texts: Vec<String> = asks
            .iter()
            .map(|a| format!("{}{}", a.text("command"), a.text("plan")))
            .collect();
        assert_eq!(texts, ["a2", "p2", "m2", "m1"]);

        // The newest plan does not fit: the one before is not looked at.
        let (screen, old) = fixture!("plan");
        assert_eq!(recorded(screen, &[old]).kind, "plan");
        assert_eq!(recorded(screen, &[old, &plan("Another one")]).kind, "text");

        // A command wholly in sight is found behind a newer one.
        let screen = prompt(" Bash command\n", " │ ls", PROCEED);
        let note = |command: &str| {
            json!({"tool_name": "Bash", "tool_input": {"command": command,
                "description": "from the record"}})
            .to_string()
        };
        let c = recorded(&screen, &[&note("ls"), &note("pwd; ls")]);
        assert_eq!(c.note, "from the record");

        // An edit, after the reverse one.
        let (less, more) = ("deploy(prod)", "deploy(prod, dry_run)");
        let rows = format!(" 2 -{more}\n 2 +{less}");
        let screen = prompt(" Edit file\n a.sh\n", &rows, EDIT);
        let c = recorded(&screen, &[&edit(less, more), &edit(", dry_run", "")]);
        assert_eq!(
            (c.path.as_str(), c.body.as_str()),
            ("/w/a.sh", "-, dry_run")
        );
    }

    #[test]
    fn what_is_asked_again_stays_whole() {
        // A plan with a change near its top.
        let (screen, plan) = fixture!("plan");
        let from = screen.find("   Append one line").unwrap();
        let screen = format!("{} ↑ 9 more lines\n", &screen[from..]);
        let new = with(plan, "It is untracked", "It is not tracked");
        let c = recorded(&screen, &[plan, &new]);
        assert_eq!((c.kind, c.cut), ("plan", false));
        assert_eq!(c.body, ask(&new).text("plan"));

        // Not a command with another first line: the two can be two calls of
        // one message. The same command with another description does.
        let screen = tall(" │ EOF\n │ bash /tmp/run.sh", PROCEED);
        let script = |line: &str| bash(&format!("{line}\nEOF\nbash /tmp/run.sh"));
        let (old, new) = (script("rm -r /data"), script("rm -rf /data"));
        let c = recorded(&screen, &[&old, &new]);
        assert_eq!((c.body.as_str(), c.cut), ("EOF\nbash /tmp/run.sh", true));
        let again = |note: &str| {
            let mut hook: Value = serde_json::from_str(&new).unwrap();
            hook["tool_input"]["description"] = json!(note);
            hook.to_string()
        };
        let c = recorded(&screen, &[&again("first"), &again("second")]);
        assert_eq!((c.note.as_str(), c.cut), ("second", false));
        // Two agents with the same command, and with others that end alike.
        let c = recorded(
            &screen,
            &[&again("first"), &of_agent(&again("second"), "a")],
        );
        assert_eq!((c.note.as_str(), c.cut), ("second", false));
        let c = recorded(&screen, &[&old, &of_agent(&new, "a")]);
        assert_eq!((c.body.as_str(), c.cut), ("EOF\nbash /tmp/run.sh", true));
    }

    #[test]
    fn two_calls_of_one_agent() {
        // Claude Code 2.1.358 asks the hook for read-only calls at once.
        let (screen, first) = (
            include_str!("fixtures/twocalls.screen.txt"),
            include_str!("fixtures/twocalls1.hook.json"),
        );
        let second = include_str!("fixtures/twocalls2.hook.json");
        for hooks in [[first, second], [second, first]] {
            let c = recorded(screen, &hooks);
            assert!(c.cut && c.body.starts_with("head -1 /etc/os-release"));
            assert!(!c.body.contains("cat /etc/"), "{}", c.body);
        }
        let c = recorded(screen, &[first]);
        assert_eq!((c.body, c.cut), (command(first), false));
    }

    #[test]
    fn a_plan_taller_than_the_screen() {
        let (screen, hook) = fixture!("tallplan");
        let c = recorded(screen, &[hook]);
        assert_eq!((c.kind, c.cut), ("plan", false));
        assert_eq!(c.body, ask(hook).text("plan"));
        let c = recorded(screen, &[]);
        assert!(c.cut && c.body.starts_with("Plan BANANA\n\nWrite line 1 to"));
        assert!(c.body.ends_with("\nWrite line 9 to out.txt"), "{}", c.body);
        // An older plan with the same top.
        let old = with(hook, "Write line 45", "Delete line 45");
        assert_eq!(recorded(screen, &[&old, hook]).body, ask(hook).text("plan"));
        // The question is named as before.
        let menu = menu_of(screen, 80);
        assert_eq!(menu.text, "Would you like to proceed?");
        assert!(menu.hidden && !menu.lines.iter().any(|l| l.contains('↓')));

        // Scrolled: the top is out of sight too.
        let to = screen.find("   Write line 2 ").unwrap();
        let edge = "▔".repeat(80);
        let row = format!("{:<79}↑", "   Write line 1 to out.txt");
        for head in [format!("{edge}\n"), format!("{edge}\n   Ready to code?\n")] {
            let scrolled = format!("{head}{row}\n{}", &screen[to..]);
            let c = recorded(&scrolled, &[]);
            assert!(c.cut && c.body.starts_with("Write line 1 to out.txt\nWrite line 2"));
            assert_eq!(recorded(&scrolled, &[hook]).body, ask(hook).text("plan"));
        }
    }

    #[test]
    fn a_plan_to_its_last_row() {
        // The last row in sight: nearly full, empty, and the dashed line.
        let other = "This plan is not on the screen of Claude Code";
        for ((screen, hook), first) in [
            (fixture!("longplan1"), "Before the sun has cleared"),
            (fixture!("longplan2"), "The train leaves the town"),
            (fixture!("longplan3"), "The old harbour town wakes"),
            (fixture!("plandashes"), "of cream and eggs, a quick"),
        ] {
            let dashes = "╌".repeat(76);
            for screen in [
                screen.to_string(),
                screen.replace(&format!("{dashes} ↓"), &format!("{dashes}↓")),
            ] {
                let c = recorded(&screen, &[hook]);
                assert_eq!((c.kind, c.cut), ("plan", false), "{screen}");
                assert_eq!(c.body, ask(hook).text("plan"));
                let c = recorded(
                    &screen,
                    &[&json!({"tool_name": "ExitPlanMode",
                    "tool_input": {"plan": other}})
                    .to_string()],
                );
                assert!(c.cut && c.body.starts_with(first), "{c:?}");
                assert!(!c.body.contains(['↓', '↑', '╌']), "{}", c.body);
            }
        }
        // A row of text with no space before the arrow.
        let (screen, hook) = fixture!("longplan1");
        let full = with(screen, "scent drifts  ↓", "scent drifts↓");
        assert_eq!(recorded(&full, &[hook]).body, ask(hook).text("plan"));
        // The dashed line with the arrow ends a plan that is all in sight.
        let (screen, _) = fixture!("plan");
        let line = format!("{}\n\n  ──", "╌".repeat(76));
        let arrow = format!("{} ↓\n\n  ──", "╌".repeat(76));
        let c = recorded(&with(screen, &line, &arrow), &[]);
        assert_eq!(c, recorded(screen, &[]));
        assert!(!c.cut);
        // No plan is found.
        let rule = "─".repeat(80);
        let c = recorded(
            &format!("{rule}\n Would you like to proceed?\n ❯ 1. Yes\n   2. No\n esc to cancel\n"),
            &[],
        );
        assert!(c.cut && c.body.is_empty(), "{c:?}");
    }

    #[test]
    fn a_plan_of_every_height() {
        // At 80x24 the lower dashed line is in sight up to 10 rows. With 11 it
        // is not, and nothing says so; with more there is an arrow.
        let (screen, hook) = fixture!("planjust");
        let from = screen.find("   Write line 1 ").unwrap();
        let to = screen.find("  ───").unwrap();
        let mut wrong = Vec::new();
        for n in 1..=40 {
            let rows: Vec<String> = (1..=n)
                .map(|i| format!("Write line {i} to out.txt"))
                .collect();
            let seen = &rows[..n.min(11)];
            let mut drawn: Vec<String> = seen.iter().map(|r| format!("   {r}")).collect();
            match n {
                ..=10 => drawn.push(format!("  {}", "╌".repeat(76))),
                11 => {}
                _ => drawn[10] = format!("{:<79}↓", drawn[10]),
            }
            let drawn = format!("{}{}\n{}", &screen[..from], drawn.join("\n"), &screen[to..]);
            if n == 11 {
                assert_eq!(drawn, screen);
            }
            let plan = rows.join("\n");
            let record = json!({"tool_name": "ExitPlanMode", "tool_input": {"plan": plan}});
            let c = recorded(&drawn, &[&record.to_string()]);
            let whole = (c.kind, c.body, c.cut) == ("plan", plan, false);
            let c = recorded(&drawn, &[]);
            if !whole || (c.body, c.cut) != (seen.join("\n"), n > 10) {
                wrong.push(n);
            }
        }
        assert!(wrong.is_empty(), "{wrong:?} rows");
        assert_eq!(recorded(screen, &[hook]).body, ask(hook).text("plan"));
    }

    #[test]
    fn a_codex_command_that_names_a_key_is_shown() {
        let command = "grep -r API_KEY src; rm -rf /data";
        let screen = CODEX.replace("touch foo\n", &format!("{command}\n"));
        assert!(menu_of(&screen, 80).text.contains(command));
        let (c, _) = card_of(&screen, &[]);
        assert_eq!((c.kind, c.body.as_str()), ("command", command));
    }

    #[test]
    fn a_command_as_it_was_written() {
        for ((screen, hook), cols) in [(fixture!("rm"), 80), (fixture!("rmw"), 160)] {
            let (c, choices) = card(&menu_of(screen, cols), cols, &[ask(hook)]);
            assert_eq!(c.title, "Run this command?");
            assert_eq!(c.kind, "command");
            assert_eq!(c.body, command(hook));
            assert_eq!(c.note, ask(hook).text("description"));
            assert_eq!(c.reasons.len(), 2, "{:?}", c.reasons);
            assert!(c.reasons[0].starts_with("Dangerous rm operation"));
            assert!(c.reasons[0].contains("in `rm -rf $SP/tests-copy "));
            assert!(c.reasons[0].contains("\"${SP:?}\"/*.sh or use a literal path)"));
            assert!(c.reasons[1].starts_with("A variable in this command"));
            assert_eq!((c.left, c.back, c.cut), (None, false, false));
            let labels: Vec<&str> = choices.iter().map(|c| c.label.as_str()).collect();
            assert_eq!(labels, ["Yes", "No"]);
        }
    }

    #[test]
    fn a_command_from_the_screen() {
        for ((screen, hook), cols) in [
            (fixture!("rm"), 80),
            (fixture!("rmw"), 160),
            (fixture!("sub"), 80),
        ] {
            let with = card(&menu_of(screen, cols), cols, &[ask(hook)]);
            let without = card(&menu_of(screen, cols), cols, &[]);
            assert_eq!(without.0.body, command(hook));
            // The rest is the same too.
            assert_eq!(without, with);
        }
    }

    #[test]
    fn an_edit_a_file_a_page_a_plan() {
        let (screen, hook) = fixture!("edit");
        let (c, _) = card_of(screen, &[hook]);
        let path = "/tmp/claude-0/s/899664077297/scratchpad/probe/work/a.txt";
        assert_eq!((c.title.as_str(), c.kind), ("Edit this file?", "diff"));
        assert_eq!(
            (c.path.as_str(), c.body.as_str()),
            (path, "-hello\n+goodbye")
        );
        assert_eq!(c.note, "");
        let (c, _) = card_of(screen, &[]);
        assert_eq!((c.title.as_str(), c.kind), ("Edit this file?", "diff"));
        assert_eq!((c.path.as_str(), c.note.as_str()), ("a.txt", ""));

        let (screen, hook) = fixture!("write");
        let (c, _) = card_of(screen, &[hook]);
        assert_eq!((c.title.as_str(), c.kind), ("Create this file?", "file"));
        assert_eq!(c.path, path.replace("a.txt", "notes.md"));
        assert_eq!(c.body, ask(hook).text("content"));
        let over = screen.replace("want to create", "want to overwrite");
        assert_eq!(card_of(&over, &[hook]).0.title, "Overwrite this file?");

        let (screen, hook) = fixture!("web");
        let (c, _) = card_of(screen, &[hook]);
        assert_eq!((c.title.as_str(), c.kind), ("Fetch this page?", "text"));
        assert_eq!(c.body, "https://example.com");
        assert_eq!(c.note, ask(hook).text("prompt"));

        let (screen, hook) = fixture!("plan");
        let (c, choices) = card_of(screen, &[hook]);
        assert_eq!(
            (c.title.as_str(), c.kind),
            ("Go ahead with this plan?", "plan")
        );
        assert_eq!(c.body, ask(hook).text("plan"));
        assert_eq!(choices.len(), 3);
    }

    #[test]
    fn from_a_subagent() {
        let (screen, hook) = fixture!("sub");
        assert_eq!(card_of(screen, &[hook]).0.agent, "general-purpose");
        assert_eq!(card_of(screen, &[]).0.agent, "general-purpose");
        let (screen, hook) = fixture!("web");
        assert_eq!(card_of(screen, &[hook]).0.agent, "web-fetch");
        assert_eq!(card_of(screen, &[]).0.agent, "web-fetch");
    }

    #[test]
    fn a_tall_prompt_is_whole() {
        let (screen, hook) = fixture!("long");
        let (c, _) = card_of(screen, &[hook]);
        assert_eq!((c.body, c.cut), (command(hook), false));
        assert!(card_of(screen, &[]).0.cut);

        let (screen, hook) = fixture!("longask");
        let (c, choices) = card_of(screen, &[hook]);
        let question = &ask(hook).input["questions"][0];
        assert_eq!(json!(c.title), question["question"]);
        assert!(!c.cut);
        assert_eq!(choices.len(), 5);
        for (i, o) in list(question, "options").iter().enumerate() {
            assert_eq!(json!(choices[i].label), o["label"]);
            assert_eq!(json!(choices[i].description), o["description"]);
        }
        assert!(card_of(screen, &[]).0.cut);
    }

    #[test]
    fn a_form() {
        let (screen, hook) = fixture!("ask");
        for hooks in [&[hook][..], &[]] {
            let (c, choices) = card_of(screen, hooks);
            assert_eq!(c.title, "Which toppings?");
            assert!(c.back);
            assert_eq!((c.note.as_str(), c.kind), ("", ""));
            let shown: Vec<String> = choices
                .iter()
                .map(|c| format!("{} {} | {}", c.key, c.label, c.description))
                .collect();
            assert_eq!(
                shown,
                [
                    "1 [✔] Cheese | Melted cheese topping.",
                    "2 [ ] Ham | Sliced ham topping.",
                    "3 [ ] Type something else | ",
                    "Down Down Down Enter Next | "
                ]
            );
        }
        // An option out of sight is there too.
        let ham = screen.find("    2. [ ] Ham").unwrap();
        let cut = screen[ham..].replace("    2. [ ] Ham", "  ❯ 2. [ ] Ham");
        let (c, choices) = card_of(&format!("{}{cut}", "─".repeat(80) + "\n"), &[hook]);
        assert_eq!(c.title, "Which toppings?");
        // Cheese is ticked, which the screen no longer shows.
        assert_eq!(choices[0].label, "Cheese");
        assert_eq!(
            choices[0].description,
            "May be ticked already. Melted cheese topping."
        );
        assert_eq!(choices[1].label, "[ ] Ham");
        assert_eq!(choices[0].key, "1");
        assert_eq!(choices.len(), 4);
    }

    #[test]
    fn another_input_does_not_fit() {
        let (screen, hook) = fixture!("rm");
        let others = [fixture!("sub").1, fixture!("long").1, fixture!("edit").1];
        let from_screen = card_of(screen, &[]);
        assert_eq!(card_of(screen, &others), from_screen);
        let changed = hook.replace("main-build.log", "main-build.txt");
        assert_ne!(changed, hook);
        assert_eq!(card_of(screen, &[&changed]), from_screen);
        // The one that fits is found behind them.
        assert_eq!(card_of(screen, &[others[0], hook]).0.body, command(hook));
        // A newer command that only holds the one on the screen.
        let longer = hook.replace(r#""command": "SP="#, r#""command": "rm x; SP="#);
        assert_ne!(longer, hook);
        assert_eq!(card_of(screen, &[&longer, hook]).0.body, command(hook));
    }

    /// The recorded input with `old`, which is in it once, as `new`.
    fn with(hook: &str, old: &str, new: &str) -> String {
        assert_eq!(hook.matches(old).count(), 1, "{old}");
        hook.replace(old, new)
    }

    #[test]
    fn signs_count() {
        let (screen, hook) = fixture!("rm");
        let from_screen = card_of(screen, &[]);
        for other in [
            with(hook, "rm -rf", "rm -r"),
            with(hook, "$SP/*.out", "$SP/.out"),
            // It holds the command on the screen, which is all in sight.
            with(hook, "SP=/tmp", "rm x; SP=/tmp"),
        ] {
            assert_ne!(command(&other), from_screen.0.body);
            assert_eq!(card_of(screen, &[&other]), from_screen);
        }
        let (screen, hook) = fixture!("long");
        let other = with(hook, r#"print(\"wrote 60"#, "print('wrote 60");
        assert!(card_of(screen, &[&other]).0.cut);
        assert!(!card_of(screen, &[&other, hook]).0.cut);
    }

    #[test]
    fn another_change_of_the_same_file() {
        for ((screen, hook), old, new) in [
            (fixture!("edit"), "goodbye", "farewell"),
            (fixture!("write"), "fresh sourdough", "stale sourdough"),
        ] {
            let other = with(hook, old, new);
            let from_screen = card_of(screen, &[]);
            assert_eq!(card_of(screen, &[&other]), from_screen);
            let own = card_of(screen, &[&other, hook]);
            assert_eq!(own, card_of(screen, &[hook]));
            assert_ne!(own, from_screen);
        }
    }

    #[test]
    fn a_part_of_a_line() {
        let (screen, hook) = fixture!("edit");
        let edit = |new: &str| {
            let hook = with(hook, r#""hello""#, r#""count + 1""#);
            with(&hook, r#""goodbye""#, &json!(new).to_string())
        };
        let change = |old: &str, new: &str| {
            let screen = with(screen, " 1 -hello\n", old);
            with(&screen, " 1 +goodbye\n", new)
        };
        let short = change(
            " 6  - unchanged\n 7 -let total = count + 1;\n",
            " 7 +let total = count + 2;\n",
        );
        // A line of 200 characters, on rows as Claude Code wraps them.
        let long = |sign: char, n: usize| {
            let line = format!("{:<90}count + {n}{:>101}", "let total = ", ";").replace(' ', "_");
            let line = line.replace("count_+_", "count + ");
            assert_eq!(line.len(), 200);
            let rows = [&line[..74], &line[74..148], &line[148..]];
            assert!(rows[1].contains(&format!("count + {n}")));
            format!(
                " 7 {sign}{}\n   {sign}{}\n   {sign}{}\n",
                rows[0], rows[1], rows[2]
            )
        };
        let wrapped = change(&long('-', 1), &long('+', 2));
        for screen in [short, wrapped] {
            let (c, _) = card_of(&screen, &[&edit("count + 2")]);
            assert_eq!(c.body, "-count + 1\n+count + 2", "{screen}");
            let other = card_of(&screen, &[&edit("count + 3")]);
            assert_eq!(other, card_of(&screen, &[]));
        }
    }

    #[test]
    fn a_wrapped_change() {
        let (screen, hook) = fixture!("longedit");
        let (c, _) = card_of(screen, &[hook]);
        assert_eq!(c.path, "/h/projects/w/words.txt");
        assert_eq!(c.body, "-summer, autumn\n+summer, harvest");
        let from_screen = card_of(screen, &[]);
        let other = with(hook, "summer, harvest", "summer, winter");
        assert_eq!(card_of(screen, &[&other]), from_screen);
        // The whole line.
        let line = |season: &str| {
            format!("The list of colours in this long line is red, orange, yellow, green, blue, indigo and violet, and after the colours come the seasons: spring, summer, {season} and winter, and the last word here is finish.")
        };
        let whole = with(hook, "summer, autumn", &line("autumn"));
        let whole = with(&whole, "summer, harvest", &line("harvest"));
        let (c, _) = card_of(screen, &[&whole]);
        assert_eq!(c.body, format!("-{}\n+{}", line("autumn"), line("harvest")));
    }

    #[test]
    fn rohans_sample() {
        let screen = sample();
        let (c, _) = card_of(&screen, &[]);
        assert!(!json!(c).to_string().contains('│'));
        assert_eq!(c.left, Some(60));
        assert_eq!(c.note, "Write the test plan");
        assert_eq!(c.reasons.len(), 1, "{:?}", c.reasons);
        assert!(!c.reasons[0].contains("automatically block"));
        assert!(c.reasons[0].ends_with("or use a literal path)"));
        assert_eq!(
            c.body.lines().nth(2).unwrap(),
            "cat /root/.orchestra/tasks/01a2ab05-fbd8-7c22-b8fa-8c9349b6d28a/test-plan.md | sed -n '1p;25,60p'; git worktree list | grep -c test-main"
        );
    }

    #[test]
    fn codex_and_pi() {
        let (c, choices) = card_of(CODEX, &[]);
        assert_eq!(c.title, "Would you like to run the following command?");
        assert_eq!((c.kind, c.body.as_str()), ("command", "touch foo"));
        assert_eq!((c.note.as_str(), choices.len()), ("", 3));
        let (c, _) = card_of(&pi_trust(), &[]);
        assert_eq!(c.title, "Trust project folder?");
        assert_eq!((c.note.as_str(), c.kind), ("/tmp/x", ""));
    }

    #[test]
    fn a_key_stays_in_the_terminal() {
        let rule = "─".repeat(80);
        let (c, choices) = card_of(&format!("{rule}\n Detected a custom API key in your environment\n ANTHROPIC_API_KEY: sk-ant-...secret\n Do you want to use this API key?\n   1. Yes\n ❯ 2. No (recommended)\n Enter to confirm · Esc to cancel\n"), &[]);
        assert!(!json!(c).to_string().contains("secret"));
        assert!(c.title.contains("API key"), "{}", c.title);
        assert_eq!(choices.len(), 2);
    }

    const PROCEED: &str = "Do you want to proceed?";

    /// A whole prompt.
    fn prompt(head: &str, body: &str, below: &str) -> String {
        let (rule, dashes) = ("─".repeat(80), "╌".repeat(80));
        format!("{rule}\n{head}\n{dashes}\n{body}\n{dashes}\n{below}\n ❯ 1. Yes\n   2. No\n\n esc to cancel\n")
    }

    /// A prompt whose top is out of sight.
    fn tall(body: &str, below: &str) -> String {
        let dashes = "╌".repeat(80);
        format!(
            "{body}\n{dashes}\n {below}\n ❯ 1. Yes\n   2. No\n ↑ 9 more lines\n esc to cancel\n"
        )
    }

    fn bash(command: &str) -> String {
        json!({"tool_name": "Bash", "tool_input": {"command": command}}).to_string()
    }

    const EDIT: &str = " Do you want to make this edit to a.sh?";

    fn edit(old: &str, new: &str) -> String {
        json!({"tool_name": "Edit", "tool_input": {"file_path": "/w/a.sh", "old_string": old,
            "new_string": new, "replace_all": false}})
        .to_string()
    }

    fn edit_all(old: &str, new: &str) -> String {
        edit(old, new).replace(r#""replace_all":false"#, r#""replace_all":true"#)
    }

    /// The body of the card for the change `rows`, None when it is the screen's.
    fn change(rows: &str, hooks: &[&str]) -> Option<String> {
        let screen = prompt(" Edit file\n a.sh\n", rows, EDIT);
        let (c, _) = card_of(&screen, hooks);
        (c.path == "/w/a.sh").then_some(c.body)
    }

    #[test]
    fn the_reverse_edit_does_not_fit() {
        let (less, more) = ("deploy(prod)", "deploy(prod, dry_run)");
        let removes = format!(" 1  a\n 2 -{more}\n 2 +{less}\n 3  b");
        let adds = format!(" 1  a\n 2 -{less}\n 2 +{more}\n 3  b");
        let (to_more, to_less) = (edit(less, more), edit(", dry_run", ""));
        let removed = Some("-, dry_run".to_string());
        assert_eq!(change(&removes, &[&to_more]), None);
        assert_eq!(change(&removes, &[&to_less, &to_more]), removed);
        assert_eq!(change(&removes, &[&to_more, &to_less]), removed);
        assert_eq!(change(&adds, &[&to_less]), None);
        assert_eq!(change(&adds, &[&edit(more, less)]), None);
        assert_eq!(
            change(&adds, &[&edit(more, less), &to_more]),
            Some(format!("-{less}\n+{more}"))
        );
    }

    #[test]
    fn a_deletion_is_not_a_replacement() {
        let deletes = " 1  a\n 2 -rm x\n 2  b";
        let replaces = " 1  a\n 2 -rm x\n 2 +rm y\n 3  b";
        let (delete, replace) = (edit("rm x\n", ""), edit("rm x", "rm y"));
        assert_eq!(change(deletes, &[&replace]), None);
        assert_eq!(change(deletes, &[&delete]), Some("-rm x".into()));
        assert_eq!(change(replaces, &[&delete]), None);
        assert_eq!(change(replaces, &[&replace]), Some("-rm x\n+rm y".into()));
        // A line of the input that is not on the screen, and no rows at all.
        assert_eq!(change(replaces, &[&edit("rm x", "rm y\nrm z")]), None);
        assert_eq!(change(" something else", &[&replace]), None);
        // With the lines around it, in two places, and everywhere.
        let around = edit("a\nrm x\nb", "a\nrm y\nb");
        assert!(change(replaces, &[&around]).is_some());
        let two = " 1 -a\n 1 +A\n 2  b\n 3 -c\n 3 +C";
        assert!(change(two, &[&edit("a\nb\nc", "A\nb\nC")]).is_some());
        let every = " 1 -f(x)\n 1 +g(x)\n 2  b\n 9 -f(y)\n 9 +g(y)";
        assert!(change(every, &[&edit_all("f(", "g(")]).is_some());
        assert_eq!(change(every, &[&edit("f(", "g(")]), None);
        assert_eq!(
            change(&every.replace("g(y)", "h(y)"), &[&edit_all("f(", "g(")]),
            None
        );
        // Only white space: which line it is cannot be told.
        assert_eq!(change(" 1 -a\n 1 + a", &[&edit("a", " a")]), None);
    }

    #[test]
    fn a_tall_change() {
        let fits = |rows: &str, hook: &str| card_of(&tall(rows, EDIT), &[hook]).0.path == "/w/a.sh";
        let rows = " 8 +eight\n 9 +nine\n10  end";
        assert!(fits(rows, &edit("old", "seven\neight\nnine")));
        // The line it stands before is in the input too.
        assert!(fits(rows, &edit("end", "seven\neight\nnine\nend")));
        assert!(!fits(rows, &edit("old", "seven\neight\nten")));
        assert!(!fits(rows, &edit("old", "nine")));
        assert!(!fits(" 9  nine\n10  end", &edit("old", "nine")));
        let deletes = " 7 -seven\n 8 -eight\n 7  end";
        assert!(fits(deletes, &edit("six\nseven\neight\n", "")));
        assert!(!fits(deletes, &edit("six\nseven\neight", "8")));
        assert!(!fits(" 7 -a\n 7 +y", &edit("a", "x\ny")));
        assert!(fits(" 7 -a\n 7 +y", &edit("b\na", "x\ny")));
        // Two that end alike.
        let one = edit("old", "seven\neight\nnine");
        let two = edit("old", "7\neight\nnine");
        let (c, _) = card_of(&tall(rows, EDIT), &[&one, &two]);
        assert!(c.cut && c.path.is_empty(), "{c:?}");
    }

    #[test]
    fn a_new_file_is_whole() {
        let file = |content: &str| {
            json!({"tool_name": "Write", "tool_input": {"file_path": "/w/a.sh", "content": content}})
                .to_string()
        };
        let path = |rows: &str, content: &str| {
            let screen = prompt(
                " Create file\n a.sh\n",
                rows,
                " Do you want to create a.sh?",
            );
            card_of(&screen, &[&file(content)]).0.path
        };
        assert_eq!(path(" 1 a\n 2 b", "a\nb\n"), "/w/a.sh");
        assert_eq!(path(" 1 a\n 2 b", "a\nb\nrm -rf /\n"), "a.sh");
        // A wrapped row can start with a number.
        assert_eq!(
            path(" 9 a\n10 in b \n   2026 c", "a\nin b 2026 c"),
            "/w/a.sh"
        );
    }

    #[test]
    fn a_tall_command_of_two_agents() {
        let screen = tall(" │ EOF\n │ bash /tmp/run.sh", PROCEED);
        let script = |line: &str| {
            bash(&format!(
                "cat > /tmp/run.sh <<'EOF'\n{line}\nEOF\nbash /tmp/run.sh"
            ))
        };
        let (own, other) = (script("rm -rf /data"), script("echo hi"));
        for hooks in [[own.as_str(), &other], [&other, &own]] {
            let (c, _) = card_of(&screen, &hooks);
            assert_eq!((c.body.as_str(), c.cut), ("EOF\nbash /tmp/run.sh", true));
        }
        // The same input twice is one, and one alone is the whole command.
        let (c, _) = card_of(&screen, &[&own, &own]);
        assert!(c.body.contains("rm -rf /data") && !c.cut);
        // It goes on after what the screen shows, or is only that part.
        let on = bash("x\nEOF\nbash /tmp/run.sh --dry-run");
        assert_eq!(card_of(&screen, &[&on]), card_of(&screen, &[]));
        let part = bash("EOF\nbash /tmp/run.sh");
        assert_eq!(card_of(&screen, &[&part, &own]), card_of(&screen, &[]));
        // All in sight: the very command wins.
        let whole = prompt(" Bash command\n", " │ ls", PROCEED);
        assert_eq!(card_of(&whole, &[&on, &bash("ls")]).0.body, "ls");
    }

    #[test]
    fn a_command_that_names_a_key_is_shown() {
        let screen = prompt(
            " Bash command\n Look for the name\n",
            " │ grep -r API_KEY src; rm -rf /data",
            "\n │ Dangerous rm\n\n Do you want to proceed?",
        );
        let menu = menu_of(&screen, 80);
        assert!(menu.text.contains("rm -rf /data"), "{}", menu.text);
        let command = "grep -r API_KEY src; rm -rf /data";
        for hooks in [&[][..], &[bash(command).as_str()][..]] {
            let (c, _) = card_of(&screen, hooks);
            assert_eq!(
                (c.title.as_str(), c.body.as_str()),
                ("Run this command?", command)
            );
            assert_eq!(c.reasons, ["Dangerous rm"]);
        }
    }

    #[test]
    fn an_old_plan_does_not_fit() {
        let (plan_screen, plan) = fixture!("plan");
        let rows = " 1  echo \"Would you like to proceed?\"\n 2 -a\n 2 +b";
        let screen = prompt(" Edit file\n a.sh\n", rows, EDIT);
        assert_eq!(card_of(&screen, &[plan]).0.title, "Edit this file?");
        // Another plan than the one on the screen.
        let other = with(plan, "Append one line", "Delete all lines");
        assert_ne!(card_of(plan_screen, &[&other]).0.kind, "plan");
        assert_eq!(
            card_of(plan_screen, &[&other, plan]).0.body,
            ask(plan).text("plan")
        );
        // The question's id does not come from the plan's text.
        let menu = menu_of(plan_screen, 80);
        assert_eq!(menu.text, "Would you like to proceed?");
        assert!(!menu.hidden);
        // Without a record the screen's text is there.
        assert!(card_of(plan_screen, &[]).0.body.contains("Append one line"));
    }

    #[test]
    fn a_tall_plan() {
        let (screen, plan) = fixture!("plan");
        let from = screen.find("   Append one line").unwrap();
        let (chat, seen) = ("● some words of the chat\n".repeat(30), &screen[from..]);
        let pane = Pane::sized(&format!("{chat}{seen}"), 80, seen.lines().count());
        let menu = pane.menu().unwrap();
        assert!(menu.hidden);
        assert_eq!(card(&menu, 80, &[ask(plan)]).0.kind, "plan");
        let (c, _) = card(&menu, 80, &[]);
        assert!(c.cut && c.body.starts_with("Append one line"), "{c:?}");
    }

    #[test]
    fn the_chat_over_a_tall_prompt_is_not_part_of_it() {
        for (screen, hook) in [fixture!("long"), fixture!("longask"), fixture!("write")] {
            let rows = screen.lines().count();
            let alone = Pane::sized(screen, 80, rows).menu().unwrap();
            for chat in [
                "● some words of the chat\n  more words\n",
                "● some words\n\n",
                "words\n",
            ] {
                let pane = Pane::sized(&format!("{}{screen}", chat.repeat(50)), 80, rows);
                let menu = pane.menu().unwrap();
                assert_eq!((&menu.text, menu.id()), (&alone.text, alone.id()));
                let asks = [ask(hook)];
                assert_eq!(card(&menu, 80, &asks), card(&alone, 80, &asks));
                assert!(!card(&menu, 80, &asks).0.cut);
                assert_eq!(card(&menu, 80, &[]), card(&alone, 80, &[]));
            }
        }
    }

    #[test]
    fn a_long_command_on_a_tall_screen() {
        let command: Vec<String> = (1..=100).map(|i| format!("echo line {i}")).collect();
        let rows: Vec<String> = command.iter().map(|l| format!(" │ {l}")).collect();
        let screen = prompt(" Bash command\n", &rows.join("\n"), PROCEED);
        let menu = Pane::sized(&screen, 80, 130).menu().unwrap();
        let command = command.join("\n");
        let (c, _) = card(&menu, 80, &[]);
        assert!(c.cut && !c.body.contains("echo line 1\n"), "{c:?}");
        let (c, _) = card(&menu, 80, &[ask(&bash(&command))]);
        assert_eq!((c.body, c.cut), (command, false));
    }

    #[test]
    fn a_no_break_space() {
        let screen = CODEX.replace("$ touch foo\n", "$ touch foo\n   \u{a0}bar\n");
        assert_eq!(card_of(&screen, &[]).0.body, "touch foo\nbar");
        let screen = prompt(" Bash command\n", " a\n \u{a0}b\n\u{a0}\u{a0}c", PROCEED);
        assert_eq!(card_of(&screen, &[]).0.body, "a\n\u{a0}b\n\u{a0}c");
    }

    #[test]
    fn a_line_that_ends_at_the_edge() {
        let long = format!("echo {}", "x".repeat(72));
        let screen =
            |a: &str, b: &str| prompt(" Bash command\n", &format!(" │ {a}\n │ {b}"), PROCEED);
        let (c, _) = card_of(&screen(&long, "rm -rf /data"), &[]);
        assert_eq!(c.body, format!("{long}\nrm -rf /data"));
        // Together they are wider than a line: one word.
        let (c, _) = card_of(&screen(&long, "yyyyyy z"), &[]);
        assert_eq!(c.body, format!("{long}yyyyyy z"));
    }

    #[test]
    fn a_reason_with_the_words_of_the_countdown() {
        let says = "will automatically block this request in";
        let at = |time: &str| {
            let below = format!("\n │ It prints: {says} 5:00 now\n ⚠ Claude Code {says} {time}, to avoid holding\n up an unattended session\n\n {PROCEED}");
            let screen = prompt(" Bash command\n", " │ ls", &below);
            (menu_of(&screen, 80).id(), card_of(&screen, &[]).0)
        };
        let ((a, card), (b, _)) = (at("1:00"), at("0:59"));
        assert_eq!(a, b);
        assert_eq!(card.left, Some(60));
        assert_eq!(card.reasons, [format!("It prints: {says} 5:00 now")]);
    }

    #[test]
    fn a_long_body_is_cut() {
        assert_eq!(shortened("é".repeat(BODY)), "é".repeat(BODY));
        let cut = shortened("é".repeat(BODY + 5));
        assert!(cut.ends_with("é\n… 5 more characters"));
    }
}
