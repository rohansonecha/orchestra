// web/pane.rs — What an agent's terminal shows: its state, the menu it is
// stopped at, and the reply it is writing, which its transcript gets only
// when it is complete.

use std::hash::{DefaultHasher, Hash, Hasher};

use serde_json::{json, Value};

use super::ask::Card;
use super::shell::{self, Shell};
use crate::app::{self, PaneState};
use crate::commands;
use crate::session::Backend;

/// Lines above the screen that are read with it, so a long reply is whole.
const BACK: usize = 300;
/// Lines above the screen that count for the agent's state, as in the TUI.
const STATE_BACK: usize = 12;
/// The longest text of a menu shown, in lines from its end.
const MENU_LINES: usize = 80;

/// An agent's screen as it is now, and what scrolled off it last.
#[derive(Debug, Default, PartialEq)]
pub struct Pane {
    /// The width of the screen, in characters.
    pub cols: usize,
    /// Its height, in lines.
    rows: usize,
    /// With escape codes, one for each line of `plain`.
    ansi: Vec<String>,
    plain: Vec<String>,
}

impl Pane {
    /// The pane of the session with exactly this name, in one tmux call.
    /// None when there is none.
    pub fn read(name: &str) -> Option<Pane> {
        let target = app::exact_pane(name);
        let back = format!("-{BACK}");
        let out = crate::tmux::cmd([
            "display-message",
            "-p",
            "-t",
            &target,
            "#{pane_width} #{pane_height}",
            ";",
            "capture-pane",
            "-p",
            "-e",
            "-t",
            &target,
            "-S",
            &back,
        ])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
        if !out.status.success() {
            return None;
        }
        Pane::parse(&String::from_utf8_lossy(&out.stdout))
    }

    /// `out` is the screen's width and height on a line of their own, then the
    /// lines.
    fn parse(out: &str) -> Option<Pane> {
        let (size, screen) = out.split_once('\n')?;
        let (cols, rows) = size.split_once(' ')?;
        Some(Pane {
            cols: cols.parse().ok()?,
            rows: rows.parse().ok()?,
            ..Pane::of(screen)
        })
    }

    fn of(screen: &str) -> Pane {
        Pane {
            ansi: screen.lines().map(str::to_string).collect(),
            plain: commands::strip_codes(screen)
                .lines()
                .map(str::to_string)
                .collect(),
            ..Pane::default()
        }
    }

    /// A screen in a test.
    #[cfg(test)]
    pub(super) fn sized(screen: &str, cols: usize, rows: usize) -> Pane {
        Pane {
            cols,
            rows,
            ..Pane::of(screen)
        }
    }

    /// The last `rows` lines and `back` before them.
    fn screen<'a>(&self, lines: &'a [String], back: usize) -> &'a [String] {
        &lines[lines.len().saturating_sub(self.rows + back)..]
    }

    pub fn state(&self) -> PaneState {
        app::classify_pane(&self.near())
    }

    /// Messages waiting in pi or Codex, which show them on the screen only.
    pub fn queued(&self) -> Vec<String> {
        app::screen_queue(&self.near())
    }

    /// The `!` command that Claude Code runs now.
    pub fn shell(&self) -> Option<Shell> {
        // Claude Code draws a non-breaking space after `⎿`.
        let text = self.near().replace('\u{a0}', " ");
        let mut lines = app::split_agent_list(&text).0;
        lines.truncate(input_rule(&lines)?);
        shell::on_screen(&lines)
    }

    /// Whether Claude Code's input box holds a `!` command.
    pub fn in_shell_mode(&self) -> bool {
        commands::in_shell_mode(&self.near())
    }

    fn near(&self) -> String {
        self.screen(&self.plain, STATE_BACK).join("\n")
    }

    pub fn menu(&self) -> Option<Menu> {
        let top = self.plain.len().saturating_sub(self.rows);
        Menu::read(&self.plain, top)
    }

    /// What a waiting agent asks: its menu, or the text on its screen, with
    /// no options, when none can be read there.
    pub fn asks(&self) -> Menu {
        self.menu()
            .filter(|m| !m.options.is_empty() && !self.has_panel())
            .unwrap_or_else(|| self.unread())
    }

    /// Whether the screen ends with a panel that has no cursor: a `❯` above
    /// its rule is then not a menu's. A menu can draw a rule too, but only
    /// options and hints stand under it.
    fn has_panel(&self) -> bool {
        let lines = self.screen(&self.plain, 0);
        let Some(rule) = lines.iter().rposition(|l| app::is_rule(l)) else {
            return false;
        };
        let below = &lines[rule + 1..];
        let is_text =
            |l: &&String| !l.trim().is_empty() && !is_hint(l) && numbered(l.trim()).is_none();
        below.iter().any(|l| is_hint(l))
            && !below.iter().any(|l| at_cursor(l).is_some())
            && below.iter().filter(is_text).count() >= 2
    }

    /// The screen as a menu without options: what stands under its last
    /// rule, unless that is only a line, such as a key hint.
    fn unread(&self) -> Menu {
        let mut lines = self.screen(&self.plain, 0);
        if let Some(rule) = lines.iter().rposition(|l| app::is_rule(l)) {
            let below = &lines[rule + 1..];
            if below.iter().filter(|l| !l.trim().is_empty()).count() >= 2 {
                lines = below;
            }
        }
        // A key must not leave the terminal. It can wrap to the next line, so
        // only what stands above it names the prompt.
        let names_key = |l: &String| {
            let low = l.to_lowercase();
            low.contains("api key") || low.contains("api_key")
        };
        let key = lines.iter().position(names_key);
        let mut text = menu_text(lines);
        if text.is_empty() || key.is_some() {
            text = app::prompt_name(&lines[..key.unwrap_or(lines.len())]);
        }
        Menu {
            text,
            options: Vec::new(),
            lines: Vec::new(),
            hidden: false,
            start: 0,
        }
    }

    /// The text the agent wrote last, as far as the screen shows it. None
    /// when its last step is not text, or it is not clear what is.
    /// `before` is what it showed of the text last time.
    pub fn reply(
        &self,
        backend: Backend,
        state: PaneState,
        before: &mut Option<Writing>,
    ) -> Option<String> {
        let text = self.plain.join("\n");
        // A menu takes the place of the input box.
        let menu = (state == PaneState::Waiting).then(|| self.menu());
        let reply = match (backend, menu) {
            (_, Some(None)) => None,
            (Backend::Claude, menu) => {
                let lines = match menu.flatten() {
                    Some(menu) => self.lines(menu.start.saturating_sub(1)),
                    None => {
                        let mut lines = app::split_agent_list(&text).0;
                        lines.truncate(input_rule(&lines)?);
                        lines
                    }
                };
                *before = match self.claude_reply(&lines) {
                    // Between turns nothing is being written.
                    Claude::Cut(_) if state == PaneState::Idle => None,
                    Claude::Cut(now) => before.take().map(|b| b.scrolled_to(now)),
                    Claude::Text(now) => Some(now),
                    Claude::Other => None,
                };
                before.as_ref().map(Writing::text)
            }
            (Backend::Codex, menu) => {
                let end = menu.flatten().map_or(self.plain.len(), |m| m.start);
                self.codex_reply(end)
            }
            // Between turns its errors look like text.
            (Backend::Pi, _) if state == PaneState::Working => {
                let now = self.pi_reply()?.after(before.take());
                let text = now.text();
                *before = Some(now);
                Some(text)
            }
            (Backend::Pi, _) => None,
        }?;
        (!reply.trim().is_empty()).then_some(reply)
    }

    /// What Claude Code ends `lines` with: the pane's first lines, up to its
    /// input box or menu.
    fn claude_reply(&self, lines: &[&str]) -> Claude {
        let from = lines
            .iter()
            .rposition(|l| l.starts_with("❯ "))
            .map_or(0, |i| i + 1);
        // What stands below the spinner is not part of the reply.
        let end = lines[from..]
            .iter()
            .rposition(|l| app::claude_spinner_line(l))
            .map_or(lines.len(), |i| from + i);
        let Some(last) = (from..end).rfind(|&i| lines[i].starts_with("● ")) else {
            // It draws on the alternate screen: what scrolls off is gone.
            return if from == 0 && !lines[..end].iter().any(|l| l.starts_with('●')) {
                Claude::Cut(unindented(&lines[..end]))
            } else {
                Claude::Other
            };
        };
        // A tool call has a grey, green or red dot. Its `⎿` line can come
        // later, so the text alone does not tell ("● Running 1 shell command…").
        if lines[last].contains("(ctrl+o to expand)") || marks(&self.ansi)[last].tinted {
            return Claude::Other;
        }
        let end = self.without_steps(lines, last, end);
        app::last_text_lines(&lines[from..end]).map_or(Claude::Other, |text| {
            Claude::Text(Writing {
                lines: text.into_iter().map(str::to_string).collect(),
                is_cut: false,
            })
        })
    }

    /// Where the text of `lines[start..end]` ends. Claude Code sums up the
    /// calls that ran in a grey line without a dot ("Ran 1 shell command").
    fn without_steps(&self, lines: &[&str], start: usize, end: usize) -> usize {
        let is_empty = |i: &usize| lines[*i].trim().is_empty();
        let Some(gap) = (start..end)
            .rfind(|i| !is_empty(i))
            .and_then(|last| (start..last).rfind(is_empty))
        else {
            return end;
        };
        let line = lines[gap + 1];
        let mut words = line.split_whitespace();
        let is_step = line.starts_with("  ")
            && !line.starts_with("   ")
            && styles(&self.ansi)[gap + 1].coloured
            && words.next().is_some_and(|w| {
                w.starts_with(char::is_uppercase) && w.chars().all(char::is_alphabetic)
            })
            && words.take(2).any(|w| w.chars().all(|c| c.is_ascii_digit()));
        if is_step {
            gap
        } else {
            end
        }
    }

    fn lines(&self, end: usize) -> Vec<&str> {
        self.plain[..end].iter().map(String::as_str).collect()
    }

    /// The text pi is writing. Its boxes (tools, the user's messages) have an
    /// empty line inside at both ends and one outside, whatever the theme, and
    /// its text has single ones: text comes after the last gap of two lines,
    /// and there is none when that gap is the end. pi has no scrollback:
    /// without a gap or a step on the screen, the text began above it.
    fn pi_reply(&self) -> Option<Writing> {
        let styles = styles(&self.ansi);
        let is_edge = |l: &String| l.starts_with("──");
        let bottom = self.plain.iter().rposition(is_edge)?;
        let top = self.plain[..bottom].iter().rposition(is_edge)?;
        let is_queue = |l: &String| l.starts_with(" Steering: ") || l.starts_with(" Follow-up: ");
        let end = self.plain[..top].iter().position(is_queue).unwrap_or(top);
        let is_empty = |i: usize| self.plain[i].trim().is_empty();
        let last = (0..end).rfind(|&i| !is_empty(i))? + 1;
        // Thinking, claude-look's tools, a message with a background.
        let is_step = |i: &usize| {
            let (l, s) = (&self.plain[*i], styles[*i]);
            l.starts_with('●')
                || l.starts_with("  ⎿")
                || l.trim_end() == " Thinking..."
                || (s.italic && s.coloured)
                || s.filled
        };
        let step = (0..last).rfind(is_step).map(|i| i + 1);
        let gap = (step.unwrap_or(0) + 1..last)
            .rfind(|&i| is_empty(i) && is_empty(i - 1))
            .map(|i| i + 1);
        match end - last {
            0 | 1 => {}
            // The end of a box.
            2 => return None,
            // Lines that are not used yet: all of the session is on the
            // screen. After a gap it can still be a box: its title is bold.
            _ if gap.is_some() => {
                let is_title =
                    |i: usize| !is_empty(i) && (i == 0 || is_empty(i - 1)) && styles[i].bold;
                if (step.unwrap_or(0)..last).any(is_title) || styles[gap?].coloured {
                    return None;
                }
            }
            _ => {}
        }
        let after = gap.or(step);
        let is_text = |l: &String| l.starts_with(' ') && !l[1..].starts_with(' ') && l.len() > 1;
        let start = after.unwrap_or(0);
        let from = start + self.plain[start..last].iter().position(is_text)?;
        let lines = self.plain[from..last]
            .iter()
            .map(|l| l.strip_prefix(' ').unwrap_or(l).trim_end().to_string())
            .collect();
        Some(Writing {
            lines,
            is_cut: after.is_none(),
        })
    }

    /// Codex starts each step with `•`, and its input box with `›`.
    fn codex_reply(&self, end: usize) -> Option<String> {
        let lines = self.lines(end);
        let is_box = |l: &&str| l.starts_with('›');
        let end = lines.iter().rposition(is_box).unwrap_or(end);
        let from = lines[..end].iter().rposition(is_box).map_or(0, |i| i + 1);
        let steps =
            || (from..end).filter(|&i| lines[i].starts_with("• ") || lines[i].starts_with("◦ "));
        let is_status = |i: &usize| {
            let t = &lines[*i]["• ".len()..];
            t.contains("esc to interrupt")
                || t.starts_with("Queued follow-up")
                || t.starts_with("Messages to be submitted")
        };
        let at = steps().rfind(|i| !is_status(i))?;
        let stop = steps().find(|&i| i > at).unwrap_or(end);
        let block = &lines[at..stop];
        let is_tool = block[1..].iter().any(|l| {
            let t = l.trim_start();
            t.starts_with('└') || t.starts_with('│')
        }) || CODEX_STEPS
            .iter()
            .any(|s| block[0]["• ".len()..].starts_with(s));
        // Its reasoning is in italics.
        if is_tool || styles(&self.ansi)[at].italic {
            return None;
        }
        let mut text = vec![block[0]["• ".len()..].trim_end()];
        for l in &block[1..] {
            if l.starts_with('─') {
                break;
            }
            text.push(l.strip_prefix("  ").unwrap_or(l).trim_end());
        }
        while text.last().is_some_and(|l| l.is_empty()) {
            text.pop();
        }
        Some(app::unwrap_pane_text(&text))
    }
}

/// What Claude Code's screen ends with.
enum Claude {
    Text(Writing),
    /// The end of a step that starts above the screen.
    Cut(Vec<String>),
    /// A tool call, or nothing yet.
    Other,
}

/// Claude Code's lines without its indent and the empty ones at the end.
fn unindented(lines: &[&str]) -> Vec<String> {
    let last = lines.iter().rposition(|l| !l.trim().is_empty());
    lines[..last.map_or(0, |i| i + 1)]
        .iter()
        .map(|l| l.strip_prefix("  ").unwrap_or(l).trim_end().to_string())
        .collect()
}

/// How Codex names what is not text.
const CODEX_STEPS: &[&str] = &[
    "Ran ",
    "Running ",
    "Explored",
    "Exploring",
    "Edited ",
    "Updated Plan",
    "Proposed Plan",
    "Called ",
    "Calling ",
    "Searched ",
    "Searching ",
    "Viewed Image",
    "Waited for",
    "Waiting for",
    "Interacted with",
    "Context compacted",
];

/// How a sign or a letter is drawn.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Style {
    bold: bool,
    italic: bool,
    /// Not in the colour of plain text.
    coloured: bool,
    /// In a colour other than black and white, which themes give plain text.
    tinted: bool,
    /// It has a background of its own.
    filled: bool,
}

/// How each line's first letter or digit is drawn, or its first sign when it
/// has none ("$ ...").
fn styles(ansi: &[String]) -> Vec<Style> {
    drawn(ansi).into_iter().map(|(_, text)| text).collect()
}

/// How each line's first sign is drawn, such as the dot before a step.
fn marks(ansi: &[String]) -> Vec<Style> {
    drawn(ansi).into_iter().map(|(mark, _)| mark).collect()
}

/// `marks` and `styles`; tmux writes only what changes, across lines too.
fn drawn(ansi: &[String]) -> Vec<(Style, Style)> {
    let mut now = Style::default();
    let mut out = Vec::with_capacity(ansi.len());
    for line in ansi {
        let (mut first, mut sign) = (None, None);
        let mut parts = line.split("\x1b[");
        let mut see = |text: &str, now: Style| {
            if first.is_none() && text.contains(char::is_alphanumeric) {
                first = Some(now);
            }
            if sign.is_none() && !text.trim().is_empty() {
                sign = Some(now);
            }
        };
        see(parts.next().unwrap_or(""), now);
        for part in parts {
            let Some(end) = part.find(|c: char| c.is_ascii_alphabetic()) else {
                continue;
            };
            if part[end..].starts_with('m') {
                now.apply(&part[..end]);
            }
            see(&part[end + 1..], now);
        }
        let mark = sign.unwrap_or_default();
        out.push((mark, first.unwrap_or(mark)));
    }
    out
}

impl Style {
    fn apply(&mut self, codes: &str) {
        let codes: Vec<&str> = codes.split(';').collect();
        let mut i = 0;
        while i < codes.len() {
            match codes[i] {
                "" | "0" => *self = Style::default(),
                "1" => self.bold = true,
                "22" => self.bold = false,
                "3" => self.italic = true,
                "23" => self.italic = false,
                "39" => (self.coloured, self.tinted) = (false, false),
                "49" => self.filled = false,
                // The terminal's own 16 colours.
                c if c.len() == 2 && (("30".."38").contains(&c) || ("90".."98").contains(&c)) => {
                    self.coloured = true;
                    self.tinted = !matches!(c, "30" | "97");
                }
                c if c.len() == 2 && ("40".."48").contains(&c) => self.filled = true,
                c if c.len() == 3 && ("100".."108").contains(&c) => self.filled = true,
                // A colour's own numbers follow it.
                c @ ("38" | "48") => {
                    self.filled |= c == "48";
                    let len = if codes.get(i + 1) == Some(&"2") { 4 } else { 2 };
                    if c == "38" {
                        self.coloured = true;
                        self.tinted = !is_black_or_white(codes.get(i + 2..=i + len));
                    }
                    i += len;
                }
                _ => {}
            }
            i += 1;
        }
    }
}

/// Whether a colour is black or white: `[n]` of the 256, or `[r, g, b]`.
fn is_black_or_white(colour: Option<&[&str]>) -> bool {
    match colour {
        Some([n]) => matches!(*n, "0" | "15" | "16" | "231"),
        Some(rgb) => rgb.iter().all(|c| *c == "0") || rgb.iter().all(|c| *c == "255"),
        None => false,
    }
}

/// The rule above Claude Code's input box.
fn input_rule(lines: &[&str]) -> Option<usize> {
    (1..lines.len()).rev().find_map(|i| {
        let above = lines[..i].iter().rposition(|l| !l.trim().is_empty())?;
        (lines[i].starts_with('❯') && lines[above].starts_with('─')).then_some(above)
    })
}

// ---------------------------------------------------------------------------
// A text longer than the screen
// ---------------------------------------------------------------------------

/// The lines of a text being written, as the screen wraps them.
#[derive(Debug, Clone, PartialEq)]
pub struct Writing {
    lines: Vec<String>,
    /// Its start is not known.
    is_cut: bool,
}

impl Writing {
    pub fn is_cut(&self) -> bool {
        self.is_cut
    }

    /// With the lines of `before` that have left the screen since.
    fn after(self, before: Option<Writing>) -> Writing {
        let Some(before) = before.filter(|_| self.is_cut) else {
            return self;
        };
        let Some(at) = before.goes_on_in(&self.lines) else {
            return self;
        };
        let mut lines = before.lines[..at].to_vec();
        lines.extend(self.lines);
        Writing {
            lines,
            is_cut: before.is_cut,
        }
    }

    /// This text once its start has left the screen, which now shows `now`.
    /// It stays as it was when it is not clear where `now` goes on.
    fn scrolled_to(mut self, now: Vec<String>) -> Writing {
        let mut known = 0;
        let top = now.iter().position(|l| {
            known += letters(l).len();
            known >= 20
        });
        // Lines drawn anew (a table) do not match to the end: then the first
        // ones must, in one place only.
        let only = || {
            let top = top?;
            let mut same = (0..self.lines.len().saturating_sub(top))
                .filter(|&at| self.lines[at..=at + top] == now[..=top]);
            same.next().filter(|_| same.next().is_none())
        };
        if let Some(at) = self.goes_on_in(&now).or_else(only) {
            self.lines.truncate(at);
            self.lines.extend(now);
        }
        self
    }

    /// The line of this text that is the first of `now`. Its own last line
    /// may have grown; one common line can be chance, unless it is long.
    fn goes_on_in(&self, now: &[String]) -> Option<usize> {
        (0..self.lines.len()).find(|&at| {
            let old = &self.lines[at..];
            let Some((last, full)) = old.split_last() else {
                return false;
            };
            let known: usize = full.iter().map(|l| l.len()).sum();
            old.len() <= now.len()
                && known >= 20
                && full == &now[..full.len()]
                && now[full.len()].starts_with(last.as_str())
        })
    }

    fn text(&self) -> String {
        let lines: Vec<&str> = self.lines.iter().map(String::as_str).collect();
        let text = app::unwrap_pane_text(&lines);
        if self.is_cut {
            format!("…\n\n{text}")
        } else {
            text
        }
    }
}

// ---------------------------------------------------------------------------
// What is said on the screen and in the transcript
// ---------------------------------------------------------------------------

/// Whether the transcript's `said` is the screen's `shown`, or its start or
/// end. The screen leaves out Markdown's marks, so only letters and digits
/// count. When in doubt, yes: a reply must not show twice.
pub fn is_said(shown: &str, said: &str) -> bool {
    let (a, b) = (letters(shown), letters(&without_links(said)));
    if a.is_empty() {
        return true;
    }
    let head = |s: &str| s.chars().take(40).collect::<String>();
    if head(&b).starts_with(&head(&a)) || (!b.is_empty() && head(&a).starts_with(&head(&b))) {
        return true;
    }
    // A table or a code block can come first and be drawn differently.
    let said: std::collections::HashSet<String> = words(said).collect();
    let (mut all, mut found) = (0, 0);
    for w in words(shown) {
        all += 1;
        found += usize::from(said.contains(&w));
    }
    all >= 5 && found * 10 >= all * 8
}

/// Whether the screen's `shown` is the message `said`.
pub fn is_same(shown: &str, said: &str) -> bool {
    letters(shown) == letters(&without_links(said))
}

pub(super) fn letters(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn words(s: &str) -> impl Iterator<Item = String> + '_ {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() > 2)
        .map(str::to_lowercase)
}

/// Markdown without the addresses of its links and the names of its code
/// blocks' languages.
pub(super) fn without_links(md: &str) -> String {
    let mut out = String::new();
    for line in md.lines() {
        if line.trim_start().starts_with("```") {
            continue;
        }
        let mut rest = line;
        while let Some((before, after)) = rest.split_once("](") {
            out.push_str(before);
            rest = after.split_once(')').map_or("", |(_, r)| r);
        }
        out.push_str(rest);
        out.push('\n');
    }
    out
}

// ---------------------------------------------------------------------------
// Menus
// ---------------------------------------------------------------------------

/// A question or permission prompt, and how to pick each answer.
#[derive(Debug, PartialEq)]
pub struct Menu {
    pub text: String,
    pub options: Vec<Choice>,
    /// The lines over the options as the screen has them.
    pub lines: Vec<String>,
    /// A part of it is out of sight.
    pub hidden: bool,
    /// The line it starts on.
    start: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    /// The number before its label.
    pub number: Option<usize>,
    /// Keys for `POST keys`, separated by spaces.
    pub key: String,
    pub label: String,
    pub description: String,
}

/// An option's line: where its label starts, its number, and the label.
struct Row {
    line: usize,
    label: String,
    description: Vec<String>,
}

const CURSORS: [char; 3] = ['❯', '›', '→'];

/// The text after the cursor of a menu, and the column it starts in.
fn at_cursor(l: &str) -> Option<(usize, &str)> {
    let t = l.trim_start();
    let rest = t.strip_prefix(CURSORS)?;
    let label = rest.trim_start();
    let col = l.chars().count() - label.chars().count();
    (rest.starts_with(' ') && !label.trim().is_empty()).then_some((col, label.trim_end()))
}

/// The column where `l`'s text starts, past the cursor, and the text.
fn row_text(l: &str) -> (usize, &str) {
    at_cursor(l).unwrap_or_else(|| {
        let t = l.trim_start();
        (l.chars().count() - t.chars().count(), t.trim_end())
    })
}

/// `2. Label` as its number and label.
pub(super) fn numbered(t: &str) -> Option<(usize, &str)> {
    let (n, label) = t.split_once(". ")?;
    let ok = !n.is_empty() && n.len() < 3 && n.bytes().all(|b| b.is_ascii_digit());
    ok.then(|| Some((n.parse().ok()?, label.trim())))?
}

/// A label without what a preview box beside it shows.
fn without_box(label: &str) -> &str {
    let end = ["  │", "  ┌", "  └", "  ├"]
        .iter()
        .filter_map(|b| label.find(b))
        .min();
    label[..end.unwrap_or(label.len())].trim_end()
}

/// The line Claude Code draws over and under a command, a file or a plan.
pub(super) fn is_dashes(l: &str) -> bool {
    let t = l.trim();
    t.chars().count() >= 10 && t.chars().all(|c| c == '╌')
}

pub(super) fn is_line(l: &str) -> bool {
    let t = l.trim();
    !t.is_empty() && t.chars().all(|c| matches!(c, '─' | '━' | '╌' | '┄' | '═'))
}

/// Claude Code's row of tabs over a form with several questions.
pub(super) fn is_tabs(l: &str) -> bool {
    let t = l.trim();
    t.starts_with('←')
        || t.starts_with("Ask · ")
        || (t.starts_with("Ask ") && t.ends_with("Submit"))
}

fn is_hint(l: &str) -> bool {
    let low = l.to_lowercase();
    [
        "esc to",
        "enter to",
        "enter select",
        "to navigate",
        "tab to",
    ]
    .iter()
    .any(|h| low.contains(h))
}

impl Menu {
    /// `top` is the first line of `lines` that is on the screen.
    fn read(lines: &[String], top: usize) -> Option<Menu> {
        let cursor = CURSORS.iter().find_map(|c| {
            lines
                .iter()
                .rposition(|l| l.trim_start().starts_with(*c) && at_cursor(l).is_some())
        })?;
        let end = lines[cursor + 1..]
            .iter()
            .position(|l| is_hint(l))
            .map_or(lines.len(), |i| cursor + 1 + i);
        let hint = lines[end..].join(" ").to_lowercase();
        let (rows, at) = numbered_rows(lines, cursor, end)
            .or_else(|| {
                // At the edge it is a message that was typed, not an option.
                let is_typed = lines[cursor].starts_with("❯ ");
                (!is_typed).then(|| plain_rows(lines, cursor, end))?
            })
            .unwrap_or_default();
        let first = rows.first().map_or(cursor, |r| r.line);
        let (start, is_cut) = menu_start(lines, first, top);
        let asks = hint.contains("to select") || lines[start..first].iter().any(|l| is_tabs(l));
        // With previews a digit only moves the cursor.
        let digits = !hint.contains("to add notes");
        let options: Vec<Choice> = rows
            .into_iter()
            .enumerate()
            .map(|(i, r)| {
                let number = numbered(row_text(&lines[r.line]).1).map(|(n, _)| n);
                let key = match number {
                    Some(n) if n < 10 && digits => n.to_string(),
                    _ => moves(at, i),
                };
                let more = r.description.join(" ");
                // A permission has no descriptions: its long labels wrap.
                let (label, description) = match asks || more.is_empty() {
                    true => (r.label, more),
                    false => (format!("{} {more}", r.label), String::new()),
                };
                Choice {
                    number,
                    key,
                    label,
                    description,
                }
            })
            .collect();
        let mut text = menu_text(&lines[start..first]);
        // `text` and the id leave a plan out.
        let (plan, is_plan_cut) = plan_lines(lines, start, first, top)
            .unwrap_or_else(|| (Vec::new(), asks_for_plan(&lines[start..first])));
        let over: Vec<String> = plan
            .iter()
            .chain(&lines[start..first])
            .map(|l| l.trim_end().to_string())
            .collect();
        if text.is_empty() || hides_key(&over) {
            text = app::prompt_name(&lines[start..end]);
        }
        Some(Menu {
            text,
            options,
            lines: over,
            hidden: is_cut
                || is_plan_cut
                || lines[start..].iter().any(|l| without_scroll_hint(l) != l),
            start,
        })
    }

    /// Names the question, the same while its boxes are ticked and while it
    /// counts down. Without options, when the text holds what the keys change
    /// and running times, only the letters of its title count.
    pub fn id(&self) -> String {
        let mut h = DefaultHasher::new();
        if self.options.is_empty() {
            let title = self.text.lines().find(|l| !l.trim().is_empty());
            let letters = title.unwrap_or("").chars().filter(|c| c.is_alphabetic());
            ("unread", letters.collect::<String>()).hash(&mut h);
            return format!("{:016x}", h.finish());
        }
        without_countdown(&self.text).hash(&mut h);
        for o in &self.options {
            let label = o.label.strip_prefix('[').and_then(|l| l.split_once("] "));
            label.map_or(o.label.as_str(), |(_, l)| l).hash(&mut h);
        }
        format!("{:016x}", h.finish())
    }

    /// The chat's `prompt`, with what `ask::card` made of it.
    pub fn json(&self, card: &Card, choices: &[Choice]) -> Value {
        let options: Vec<Value> = choices
            .iter()
            .map(|o| json!({"key": o.key, "label": o.label, "description": o.description}))
            .collect();
        json!({"id": self.id(), "text": self.text, "options": options, "card": card})
    }
}

/// Whether `text` is about an API key, which must not leave the terminal (as
/// in app::menu_text).
fn has_key(text: &str) -> bool {
    text.contains("API key") || text.contains("API_KEY")
}

/// Whether `lines`, which stand over the options, must not leave the terminal:
/// Claude Code's own question about an API key. A command or a file that only
/// names one has dashed lines around it, or "$ " before it in Codex.
pub(super) fn hides_key(lines: &[String]) -> bool {
    let is_shown = |l: &String| is_dashes(l) || l.trim_start().starts_with("$ ");
    has_key(&lines.join("\n")) && !lines.iter().any(is_shown)
}

/// `l` without the border Claude Code draws before wrapped text.
pub fn strip_bar(l: &str) -> &str {
    match l.trim_start().strip_prefix('│') {
        Some(rest) => rest.strip_prefix(' ').unwrap_or(rest),
        None => l,
    }
}

/// Where the time left stands in "Claude Code will automatically block this
/// request in 1:02". The last one: a command or a reason can quote these words.
fn countdown(words: &[&str]) -> Option<(usize, usize)> {
    let is_time = |w: &&&str| {
        w.starts_with(|c: char| c.is_ascii_digit())
            && w.chars()
                .all(|c| c.is_ascii_digit() || ":hms,.".contains(c))
    };
    let says = ["will", "automatically", "block", "this", "request", "in"];
    let from = words.windows(says.len()).rposition(|w| w == says)? + says.len();
    let times = words[from..].iter().take_while(is_time).count();
    Some((from, from + times))
}

/// `text` without the time left. Only that time: two commands can differ in
/// another one. The lines wrap elsewhere when it gets shorter.
pub(super) fn without_countdown(text: &str) -> String {
    let mut words: Vec<&str> = text.split_whitespace().collect();
    if let Some((from, to)) = countdown(&words) {
        words.drain(from..to);
    }
    words.join(" ")
}

/// The time left, in seconds.
pub fn seconds_left(text: &str) -> Option<u32> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let (from, to) = countdown(&words)?;
    seconds(&words[from..to].join(" "))
}

/// A time in seconds: "1:02", "1:00:00", "59s", "1m 2s" or "1d 2h 3m".
pub fn seconds(time: &str) -> Option<u32> {
    let time = time.trim_end_matches([',', '.']);
    if time.contains(':') {
        let parts: Vec<u32> = time
            .split(':')
            .map(str::parse)
            .collect::<Result<_, _>>()
            .ok()?;
        return match parts[..] {
            [m, s] => m.checked_mul(60)?.checked_add(s),
            [h, m, s] => h
                .checked_mul(3600)?
                .checked_add(m.checked_mul(60)?)?
                .checked_add(s),
            _ => None,
        };
    }
    let mut units = [('d', 86400), ('h', 3600), ('m', 60), ('s', 1)].into_iter();
    let mut all: u32 = 0;
    for w in time.split(' ') {
        // Each unit only after the larger ones.
        let (n, secs) = units.find_map(|(unit, secs)| Some((w.strip_suffix(unit)?, secs)))?;
        if !n.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        all = all.checked_add(n.parse::<u32>().ok()?.checked_mul(secs)?)?;
    }
    Some(all)
}

/// A line that says how much of a long prompt is out of sight: "↑ 34 more
/// lines".
fn is_scroll_hint(l: &str) -> bool {
    let rest = l.trim().strip_prefix(['↑', '↓']).unwrap_or("").trim_start();
    let word = rest.trim_start_matches(|c: char| c.is_ascii_digit());
    word.len() < rest.len() && word.trim_start().starts_with("more line")
}

/// `label` without a scroll hint drawn at its end.
fn without_scroll_hint(label: &str) -> &str {
    match label.rfind(['↑', '↓']) {
        Some(i) if is_scroll_hint(&label[i..]) => label[..i].trim_end(),
        _ => label,
    }
}

/// The keys that move the cursor from option `at` to option `to` and pick it.
fn moves(at: usize, to: usize) -> String {
    let step = if to < at { "Up " } else { "Down " };
    format!("{}Enter", step.repeat(to.abs_diff(at)))
}

/// The options `1.`, `2.`, … around the cursor, and which one it is on.
fn numbered_rows(lines: &[String], cursor: usize, end: usize) -> Option<(Vec<Row>, usize)> {
    let number = |i: usize| {
        let (col, t) = row_text(&lines[i]);
        numbered(t).map(|(n, label)| (n, col, label))
    };
    // The cursor can be on the row below the options ("Next", "Submit").
    let on = (cursor.saturating_sub(4)..=cursor)
        .rev()
        .find(|&i| number(i).is_some())?;
    if on != cursor && !is_send(row_text(&lines[cursor]).1) {
        return None;
    }
    let (n, col, _) = number(on)?;
    let mut found = vec![on];
    let (mut want, mut i) = (n, on);
    while want > 1 && i > 0 {
        i -= 1;
        if number(i).is_some_and(|(n, c, _)| n == want - 1 && c == col) {
            want -= 1;
            found.insert(0, i);
        }
    }
    want = n;
    for i in on + 1..end {
        if number(i).is_some_and(|(n, c, _)| n == want + 1 && c == col) {
            want += 1;
            found.push(i);
        }
    }
    let last = *found.last()?;
    let send = (last + 1..end).find(|&i| is_send(row_text(&lines[i]).1));
    let mut rows: Vec<Row> = found
        .iter()
        .enumerate()
        .map(|(k, &line)| {
            let stop = found.get(k + 1).copied().or(send).unwrap_or(end);
            Row {
                line,
                label: without_scroll_hint(without_box(number(line).map_or("", |(_, _, l)| l)))
                    .to_string(),
                description: description(lines, line + 1, stop),
            }
        })
        .collect();
    rows.extend(send.map(|line| Row {
        line,
        label: row_text(&lines[line]).1.to_string(),
        description: Vec::new(),
    }));
    let at = rows.iter().position(|r| r.line == cursor)?;
    Some((rows, at))
}

/// The row that ends a question with several answers.
fn is_send(t: &str) -> bool {
    matches!(t, "Next" | "Submit")
}

fn description(lines: &[String], from: usize, to: usize) -> Vec<String> {
    lines[from..to]
        .iter()
        .take_while(|l| !is_line(l) && !is_scroll_hint(l))
        .map(|l| without_box(l.trim()).to_string())
        .take_while(|l| !l.is_empty() && !l.starts_with(['│', '┌', '└', '├']))
        .collect()
}

/// Options without numbers: the lines around the cursor whose text starts in
/// the same column.
fn plain_rows(lines: &[String], cursor: usize, end: usize) -> Option<(Vec<Row>, usize)> {
    let (mut col, label) = at_cursor(&lines[cursor])?;
    // A tick before the chosen one moves its text.
    if label.starts_with("✔ ") {
        col += 2;
    }
    let is_row = |i: usize| i == cursor || row_text(&lines[i]).0 == col;
    let deeper = |i: usize| !lines[i].trim().is_empty() && row_text(&lines[i]).0 > col;
    let mut from = cursor;
    while from > 0 && (is_row(from - 1) || deeper(from - 1)) && !lines[from - 1].trim().is_empty() {
        from -= 1;
    }
    while !is_row(from) {
        from += 1;
    }
    let mut rows: Vec<Row> = Vec::new();
    for (i, l) in lines.iter().enumerate().take(end).skip(from) {
        if is_row(i) && !l.trim().is_empty() {
            rows.push(Row {
                line: i,
                label: row_text(l).1.trim_start_matches("✔ ").to_string(),
                description: Vec::new(),
            });
        } else if deeper(i) {
            if let Some(r) = rows.last_mut() {
                r.description.push(l.trim().to_string());
            }
        } else {
            break;
        }
    }
    let at = rows.iter().position(|r| r.line == cursor)?;
    Some((rows, at))
}

/// Where the menu with its first option on line `first` starts: under the
/// rule above it, else after what the agent did last (Codex draws no rule).
/// Also whether neither was found in `MENU_LINES`, so that its top is missing.
/// Claude Code says how many lines are missing when the prompt is taller than
/// the screen: what stands over the screen's `top` is then the chat.
fn menu_start(lines: &[String], first: usize, top: usize) -> (usize, bool) {
    let mut least = first.saturating_sub(MENU_LINES);
    let is_tall = lines[first..].iter().any(|l| without_scroll_hint(l) != l);
    if is_tall {
        least = least.max(top.min(first));
    }
    let rule = lines[least..first].iter().rposition(|l| app::is_rule(l));
    let step = lines[least..first]
        .iter()
        .rposition(|l| l.starts_with(['•', '›', '●', '⎿']));
    let start = match (rule, step) {
        (Some(r), _) => least + r + 1,
        // The step's own lines end with an empty one.
        (None, Some(s)) => lines[least + s..first]
            .iter()
            .position(|l| l.trim().is_empty())
            .map_or(first, |i| least + s + i),
        (None, None) => least,
    };
    (start, least > 0 && rule.is_none() && step.is_none())
}

/// Whether `lines`, which stand over the options, end with the question under
/// a plan.
pub(super) fn asks_for_plan(lines: &[String]) -> bool {
    let last = lines.iter().rfind(|l| !l.trim().is_empty());
    last.is_some_and(|l| l.trim() == "Would you like to proceed?")
}

/// `l` without the lone `arrow` at its end, with which Claude Code says that a
/// plan goes on there. An arrow of the plan's own text stays: that one has no
/// two spaces before it.
fn without_arrow(l: &str, arrow: char) -> Option<&str> {
    let text = l.trim_end().strip_suffix(arrow)?;
    (text.ends_with("  ") || is_dashes(text)).then(|| text.trim_end())
}

/// The lines of a plan, whose question at `start` has a rule of its own over
/// it, down to a dashed line, and whether a part of it is out of sight.
fn plan_lines(
    lines: &[String],
    start: usize,
    first: usize,
    top: usize,
) -> Option<(Vec<String>, bool)> {
    let above = &lines[top.min(start)..start.checked_sub(1)?.max(top.min(start))];
    let end = above.iter().rposition(|l| !l.trim().is_empty())?;
    // Of a whole plan the last row is a dashed line, so an arrow there is
    // never the plan's own.
    let last = above[end].trim_end();
    let arrow = last.strip_suffix('↓').map(str::trim_end);
    let is_whole = is_dashes(arrow.unwrap_or(last));
    if !asks_for_plan(&lines[start..first]) {
        return None;
    }
    let is_edge = |l: &String| l.starts_with("▔▔▔");
    let edge = above[..end].iter().rposition(is_edge).map(|i| i + 1);
    let dashes = || above[..end].iter().position(|l| is_dashes(l));
    let from = edge.or_else(dashes);
    if !is_whole && arrow.is_none() {
        // Only the lower dashed line can be missing, or more: the screen does
        // not tell. The rows are the plan's when its upper end is in sight.
        let is_text = |l: &String| !l.trim().is_empty();
        let is_upper = |i: usize| edge.is_some() || above[i + 1..end].iter().any(is_text);
        from.filter(|i| is_upper(*i))?;
    }
    // The first row in sight of a plan that was scrolled.
    let least = from.unwrap_or(0);
    let scrolled = above[least..end]
        .iter()
        .position(|l| without_arrow(l, '↑').is_some())
        .map(|i| least + i);
    let mut plan = above[scrolled.unwrap_or(least)..=end].to_vec();
    if let (Some(_), Some(row)) = (scrolled, plan.first_mut()) {
        *row = without_arrow(row, '↑').unwrap_or("").to_string();
    }
    if let (Some(text), Some(row)) = (arrow, plan.last_mut()) {
        *row = text.to_string();
    }
    if !is_whole {
        plan.push("╌".repeat(10));
    }
    let is_cut = from.is_none() || scrolled.is_some() || !is_whole;
    Some((plan, is_cut))
}

/// The lines over the options as text, without tabs, rules and their margin.
fn menu_text(lines: &[String]) -> String {
    let lines: Vec<&str> = lines
        .iter()
        .map(|l| strip_bar(l).trim_end())
        .filter(|l| !is_line(l) && !is_tabs(l))
        .collect();
    let margin = lines
        .iter()
        .filter(|l| !l.is_empty())
        .map(|l| l.len() - l.trim_start().len())
        .min()
        .unwrap_or(0);
    let mut out = String::new();
    for l in lines {
        let l = l.get(margin..).unwrap_or("");
        if !(l.is_empty() && (out.is_empty() || out.ends_with("\n\n"))) {
            out.push_str(l);
            out.push('\n');
        }
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const RULE: &str = "────────────────────────────────────────────────────────────";

    fn pane(screen: &str) -> Pane {
        Pane::sized(&screen.replace("RULE", RULE), 100, 40)
    }

    /// Each option as `key label` or `key label | description`.
    fn options(m: &Menu) -> Vec<String> {
        let one = |c: &Choice| match c.description.as_str() {
            "" => format!("{} {}", c.key, c.label),
            d => format!("{} {} | {d}", c.key, c.label),
        };
        m.options.iter().map(one).collect()
    }

    fn menu(screen: &str) -> Menu {
        let p = pane(screen);
        assert_eq!(p.state(), PaneState::Waiting);
        let menu = p.menu().unwrap();
        assert_eq!(p.asks(), menu);
        menu
    }

    // Screens of Claude Code 2.1.358.
    const PERMISSION: &str = "● I will list the file.

● Creating probe file in /tmp and listing it
  ⎿  $ touch /tmp/x && ls /tmp/x

RULE
 Bash command
 Create probe file in /tmp and list it
╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌
 touch /tmp/x && ls /tmp/x
 1. not an option
╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌

 Do you want to proceed?
 ❯ 1. Yes
   2. Yes, and allow access to /tmp and touch
      commands
   3. No

 tab to amend · ctrl+x r to report unwanted prompt · esc to cancel
";

    const TOPPINGS: &str = "❯ Use AskUserQuestion

RULE
  Ask  Color ✔   Toppings   Submit

  Which toppings?
  ❯ 1. [ ] Cheese
           Mozzarella cheese.
    2. [ ] Ham
    3. [ ] Type something else
       Next

  ↑/↓ to navigate · ←/→ to switch · space to toggle · esc to cancel
";

    #[test]
    fn permission_prompt() {
        let m = menu(PERMISSION);
        assert_eq!(
            m.text,
            "Bash command\nCreate probe file in /tmp and list it\ntouch /tmp/x && ls /tmp/x\n\
             1. not an option\n\nDo you want to proceed?"
        );
        assert_eq!(
            options(&m),
            [
                "1 Yes",
                "2 Yes, and allow access to /tmp and touch commands",
                "3 No"
            ]
        );
    }

    #[test]
    fn question_with_several_answers() {
        let m = menu(TOPPINGS);
        assert_eq!(m.text, "Which toppings?");
        assert_eq!(
            options(&m),
            [
                "1 [ ] Cheese | Mozzarella cheese.",
                "2 [ ] Ham",
                "3 [ ] Type something else",
                "Down Down Down Enter Next"
            ]
        );
        // Ticked, and the cursor on the last row: the same question.
        let ticked = TOPPINGS
            .replace("❯ 1. [ ]", "  1. [✔]")
            .replace("       Next", "  ❯    Next");
        let t = menu(&ticked);
        assert_eq!(t.id(), m.id());
        assert_eq!(options(&t)[0], "1 [✔] Cheese | Mozzarella cheese.");
        assert_eq!(options(&t)[3], "Enter Next");
        let hint = "↑/↓ to navigate · enter to confirm · esc to cancel";
        let confirm = ticked.replace(
            "↑/↓ to navigate · ←/→ to switch · space to toggle · esc to cancel",
            hint,
        );
        assert_eq!(menu(&confirm), t);
        assert_ne!(menu(PERMISSION).id(), m.id());
    }

    #[test]
    fn older_question_and_review() {
        let m = menu("old\n❯ 1. stale\nRULE\n  ⎿  Allowed\nRULE\n←  ☒ A  ☐ B  ✔ Submit  →\nHow should it work?\n❯ 1. Prompt (Recommended)\n     detail\n  2. Link only\nRULE\n  3. Chat about this\n\nEnter to select · Esc to cancel\n\n");
        assert_eq!(m.text, "How should it work?");
        assert_eq!(
            options(&m),
            [
                "1 Prompt (Recommended) | detail",
                "2 Link only",
                "3 Chat about this"
            ]
        );
        let m = menu("RULE\n←  ☒ Color  ✔ Submit  →\nReview your answers\n ● Which color?\n   → blue\n❯ 1. Submit answers\n  2. Cancel\n\n");
        assert_eq!(options(&m), ["1 Submit answers", "2 Cancel"]);
        assert_eq!(m.text, "Review your answers\n ● Which color?\n   → blue");
    }

    #[test]
    fn options_without_numbers_take_arrows() {
        let m = menu("RULE\n Trust this folder?\n\n /root/x\n\n Files here can run code.\n\n ❯ No, exit\n   Yes, I trust this folder\n\n enter to confirm · esc to cancel\n");
        assert_eq!(
            options(&m),
            ["Enter No, exit", "Down Enter Yes, I trust this folder"]
        );
        assert_eq!(
            m.text,
            "Trust this folder?\n\n/root/x\n\nFiles here can run code."
        );
        let m = menu("RULE\n Trust project folder?\n /tmp/x\n   Trust\n → Trust parent folder (/tmp)\n   Do not trust\n ↑↓ navigate  enter select  escape/ctrl+c cancel\nRULE\n");
        assert_eq!(
            options(&m),
            [
                "Up Enter Trust",
                "Enter Trust parent folder (/tmp)",
                "Down Enter Do not trust"
            ]
        );
        assert_eq!(m.text, "Trust project folder?\n/tmp/x");
        let m = menu(" Choose the text style\n ❯ ✔ Auto (match terminal)\n     Dark mode\n\n ↑/↓ to navigate · enter to continue\n");
        assert_eq!(
            options(&m),
            ["Enter Auto (match terminal)", "Down Enter Dark mode"]
        );
    }

    #[test]
    fn codex_approval() {
        let m = menu("› do it\n\n• I'll run it.\n\n\n  Would you like to run the following command?\n\n  $ touch foo\n\n› 1. Yes, proceed (y)\n  2. Yes, and don't ask again for commands that start with `touch` (p)\n  3. No, and tell Codex what to do differently (esc)\n\n  Press enter to confirm or esc to cancel\n");
        assert_eq!(
            m.text,
            "Would you like to run the following command?\n\n$ touch foo"
        );
        assert_eq!(m.options.len(), 3);
        assert_eq!(m.options[2].key, "3");
    }

    #[test]
    fn an_api_key_stays_in_the_terminal() {
        let m = menu("RULE\n Detected a custom API key in your environment\n ANTHROPIC_API_KEY: sk-ant-...secret\n Do you want to use this API key?\n   1. Yes\n ❯ 2. No (recommended)\n Enter to confirm · Esc to cancel\n");
        let json = m.json(&Card::default(), &m.options);
        assert!(!json.to_string().contains("secret"));
        assert_eq!(m.options[1].key, "2");
    }

    #[test]
    fn a_panel_without_options_is_shown_as_text() {
        let p = pane("❯ /cost\n\nRULE\n  Usage\n  Total cost: $0.00\n  esc to cancel\n");
        assert_eq!(p.state(), PaneState::Waiting);
        let asks = p.asks();
        assert!(asks.options.is_empty(), "{asks:?}");
        assert!(asks.text.contains("Total cost: $0.00"), "{asks:?}");
        assert!(!asks.text.contains("/cost"), "{asks:?}");
    }

    #[test]
    fn a_menu_with_options_is_not_replaced() {
        let p = pane(PERMISSION);
        assert_eq!(p.asks(), p.menu().unwrap());
    }

    #[test]
    fn an_unread_api_key_stays_in_the_terminal() {
        let asks = |panel: &str| {
            let asks = pane(&format!("❯ /config\n\nRULE\n{panel}\n  esc to cancel\n")).asks();
            assert!(asks.options.is_empty(), "{asks:?}");
            asks.text
        };
        assert_eq!(asks("  Settings\n  API key: sk-secret"), "Settings");
        for first in ["API key", "Api key", "ANTHROPIC_API_KEY", "api_key"] {
            assert_eq!(asks(&format!("  {first}: sk-secret\n  More")), "a prompt");
            assert_eq!(asks(&format!("  {first}:\n  sk-secret")), "a prompt");
        }
    }

    #[test]
    fn a_line_above_a_panel_is_not_its_option() {
        for above in [
            "❯ 1. fix the bug\n  2. add a test",
            "● Try:\n\n  ❯ npm test",
        ] {
            let p = pane(&format!(
                "{above}\n\nRULE\n  Paste the code\n  Code:\n  esc to cancel\n"
            ));
            assert_eq!(p.state(), PaneState::Waiting);
            let asks = p.asks();
            assert!(asks.options.is_empty(), "{asks:?}");
            assert!(asks.text.contains("Paste the code"), "{asks:?}");
        }
    }

    #[test]
    fn an_unread_prompt_keeps_its_id_while_it_changes() {
        let id = |panel: &str| {
            let asks = pane(&format!("RULE\n{panel}\n  esc to cancel\n")).asks();
            assert!(asks.options.is_empty(), "{asks:?}");
            asks.id()
        };
        let first = id("  Signing in (3s)\n  * one\n    two");
        assert_eq!(id("  Signing in (3s)\n    one\n  * two"), first);
        assert_eq!(id("  Signing in (4s)\n  * one\n    two"), first);
        assert_eq!(id("  Signing in (4s)\n  * one\n    two\n  abc"), first);
        assert_ne!(id("  Signing out (3s)\n  * one\n    two"), first);
    }

    #[test]
    fn borders_are_not_text() {
        let m = Pane::sized(include_str!("fixtures/rm.screen.txt"), 80, 40)
            .menu()
            .unwrap();
        assert!(m.lines.iter().any(|l| l.contains('│')));
        assert!(!m.text.contains('│'), "{}", m.text);
        assert!(m.text.contains("\nopen(p,\"w\").write(t)\n"), "{}", m.text);
        assert!(!m.hidden);
        assert_eq!(strip_bar("a │ b"), "a │ b");
        assert_eq!(strip_bar(" │   b"), "  b");
    }

    #[test]
    fn the_time_left() {
        let left = |time: &str| {
            seconds_left(&format!(
                "⚠ Claude Code will automatically block this request in {time} to avoid"
            ))
        };
        for (time, secs) in [
            ("1:02,", 62),
            ("10:00.", 600),
            ("1:00:00", 3600),
            ("59s", 59),
            ("1m 2s,", 62),
            ("1m", 60),
        ] {
            assert_eq!(left(time), Some(secs), "{time}");
        }
        for time in ["", "soon", "5", "1:", "1:2:3:4", "9999999999s"] {
            assert_eq!(left(time), None, "{time}");
        }
        assert_eq!(seconds_left("sleep 1:02"), None);
    }

    #[test]
    fn a_time() {
        for (time, secs) in [
            ("59s", 59),
            ("1m", 60),
            ("1m 2s", 62),
            ("1:02", 62),
            ("1:00:00", 3600),
            ("1h 2m", 3720),
            ("1h 2m 3s", 3723),
            ("1d 2h 3m", 93780),
        ] {
            assert_eq!(seconds(time), Some(secs), "{time}");
        }
        for time in ["", "3", "s", "2m 1h", "3s ago"] {
            assert_eq!(seconds(time), None, "{time}");
        }
    }

    #[test]
    fn a_command_in_shell_mode() {
        let screen = "● Old answer.

!  ./login.sh 40
  ⎿ \u{a0}2. Enter this one-time code (expires in 15 minutes)
        ABCD-12345

     Device codes are a common phishing target. Never share this code.
     … +9 lines (2s)
     (ctrl+b twice to run in background)

RULE
❯ 
RULE
  ⏵⏵ auto mode on (shift+tab to cycle) · esc to interrupt
";
        let p = pane(screen);
        assert_eq!(p.state(), PaneState::Working);
        assert_eq!(p.shell().unwrap().command, "./login.sh 40");
        assert_eq!(claude("● Text.").shell(), None);
    }

    /// Claude Code's screen after a prompt, `turn` being what it drew.
    fn claude(turn: &str) -> Pane {
        pane(&format!(
            "● Old answer.\n\n❯ my question\n  goes on\n\n{turn}\n\nRULE\n❯ \nRULE\n  ⏸ manual mode on · esc to interrupt\n"
        ))
    }

    #[test]
    fn claude_writes_a_reply() {
        let live = |turn: &str| {
            let p = claude(turn);
            p.reply(Backend::Claude, p.state(), &mut None)
        };
        let writing = "● Rivers are among the oldest\n  features.\n\n  - one\n\n· Seasoning… (3s · ↓ 336 tokens)\n  ⎿  Tip: Run /x";
        assert_eq!(
            live(writing).as_deref(),
            Some("Rivers are among the oldest features.\n\n- one")
        );
        for none in [
            "",
            "✻ Bootstrapping… (1s · ↓ 43 tokens · thinking)",
            "● Text.\n\n● Bash(ls)\n  ⎿  Running…\n\n· Seasoning… (3s)",
            "● Text.\n\n● Listing files\n  ⎿  $ ls",
            "● Text.\n\n● Reading 2 files… (ctrl+o to expand)",
        ] {
            assert_eq!(live(none), None, "{none:?}");
        }
        // The words before a question are not in the transcript either.
        let asks = pane("❯ go\n\n● Some thoughts first.\n\nRULE\n  Ask · Continue\n\n  Continue?\n  ❯ 1. Yes\n    2. No\n\n  ↑/↓ to navigate · enter to select · esc to cancel\n");
        assert_eq!(
            asks.reply(Backend::Claude, asks.state(), &mut None)
                .as_deref(),
            Some("Some thoughts first.")
        );
        assert_eq!(asks.menu().unwrap().text, "Continue?");
    }

    /// Claude Code 2.1.358 draws a tool call without its `⎿` line at first:
    /// only the colour of its dot says that it is not text.
    #[test]
    fn claude_starts_a_tool_call() {
        let live = |turn: &str| {
            let p = claude(turn);
            assert_eq!(p.state(), PaneState::Working);
            p.reply(Backend::Claude, p.state(), &mut None)
        };
        // Its themes: dark, light, dark-ansi, light-ansi, and one in RGB.
        for (text, tool) in [
            ("38;5;231", "38;5;248"),
            ("38;5;16", "38;5;240"),
            ("97", "2m\x1b[37"),
            ("30", "90"),
            ("38;2;255;255;255", "38;2;153;153;153"),
        ] {
            let said = format!("\x1b[{text}m● \x1b[39mI look first.");
            let spinner = "\x1b[38;5;174m✻ Doodling…\x1b[39m (47s · ↓ 3.5k tokens)";
            assert_eq!(
                live(&format!("{said}\n\n{spinner}")).as_deref(),
                Some("I look first."),
                "{text}"
            );
            for step in [
                "Running \x1b[1m1 \x1b[0m\x1b[39m\x1b[49mshell command…",
                "Reading the chat view",
            ] {
                let turn = format!("{said}\n\n\x1b[{tool}m● \x1b[0m\x1b[39m{step}\n\n{spinner}");
                assert_eq!(live(&turn), None, "{tool} {step}");
            }
        }
    }

    /// Claude Code draws on the alternate screen: what scrolls off is gone.
    #[test]
    fn claude_writes_more_than_fits() {
        let line = |i: usize| format!("Line number {i} of a long text about rivers.");
        let text = |from: usize, to: usize| {
            let lines: Vec<String> = (from..=to).map(|i| format!("  - {}", line(i))).collect();
            pane(&format!(
                "{}\n\nRULE\n❯ \nRULE\n  ⏸ manual mode on · esc to interrupt\n",
                lines.join("\n")
            ))
        };
        let mut before = None;
        let mut live = |p: Pane, state| p.reply(Backend::Claude, state, &mut before);
        let whole = |to: usize| {
            let lines: Vec<String> = (1..=to).map(|i| format!("\n- {}", line(i))).collect();
            Some(format!("I start.\n{}", lines.concat()))
        };
        let working = PaneState::Working;
        // Its start was never seen: it can be a tool's output.
        assert_eq!(live(text(5, 9), working), None);
        let start = "● I start.\n\n  - Line number 1 of a long text about rivers.\n  - Line number 2 of a long text about rivers.\n  - Line number 3 of a long text about rivers.";
        assert_eq!(live(claude(start), working), whole(3));
        assert_eq!(live(text(2, 6), working), whole(6));
        assert_eq!(live(text(5, 9), working), whole(9));
        // Nothing in common with what was seen: it stays as it was.
        assert_eq!(live(text(20, 24), working), whole(9));
        // A tool call ends it, also once that call's dot is out of sight.
        assert_eq!(live(claude("● Bash(ls)\n  ⎿  a"), working), None);
        assert_eq!(live(text(5, 9), working), None);
        // A line that is there twice: the same screen gives the same text.
        let twice = "  let total = price * count + tax;";
        let code = format!("● Code:\n\n  {twice}\n    a\n  {twice}\n    b");
        let text_of = |p: Pane, before: &mut _| p.reply(Backend::Claude, working, before);
        let mut code_before = None;
        text_of(claude(&code), &mut code_before);
        let cut = format!("  {twice}\n    a\n  {twice}\n    b\n    c\n\nRULE\n❯ \nRULE\n  ⏸ manual mode on · esc to interrupt\n");
        for _ in 0..3 {
            let now = text_of(pane(&cut), &mut code_before).unwrap();
            assert_eq!(now.matches("let total").count(), 2, "{now}");
            assert!(now.starts_with("Code:") && now.ends_with('c'), "{now}");
        }
        // Between turns nothing is being written.
        assert_eq!(live(claude(start), working), whole(3));
        assert_eq!(live(text(2, 6), PaneState::Idle), None);
    }

    #[test]
    fn codex_writes_a_reply() {
        let live = |turn: &str| {
            let p = pane(&format!(
                "› do it\n\n{turn}\n\n• Working (7s • esc to interrupt)\n\n\n› Ask Codex to do anything\n\n  gpt · /w\n"
            ));
            p.reply(Backend::Codex, p.state(), &mut None)
        };
        assert_eq!(
            live("• Ran ls\n  └ a\n\n• All is\n  well.").as_deref(),
            Some("All is well.")
        );
        assert_eq!(live("• Fine.\n\n• Ran ls\n  └ a"), None);
        assert_eq!(live("• \u{1b}[2;3mI think so\u{1b}[0m"), None);
        assert_eq!(live(""), None);
    }

    #[test]
    fn a_countdown_does_not_change_the_question() {
        let menu = |command: &str, left: &str, no: &str| {
            let screen = format!(
                "RULE\n Bash command\n\n   {command}\n\n ⚠ Claude Code will automatically block this request in {left}, to avoid\n holding up an unattended session\n\n Do you want to proceed?\n ❯ 1. Yes\n   {no}\n\n Esc to cancel · Tab to amend\n"
            );
            pane(&screen).menu().unwrap()
        };
        let first = menu("sleep 1:02", "1:02", "2. No");
        for left in ["10:00", "0:59", "59s", "1m 2s"] {
            assert_eq!(menu("sleep 1:02", left, "2. No").id(), first.id(), "{left}");
        }
        // Wrapped before the time.
        assert_eq!(menu("sleep 1:02", "\n 1:01", "2. No").id(), first.id());
        assert_ne!(menu("sleep 1:03", "1:02", "2. No").id(), first.id());
        // The hint below a long prompt is not part of its last option.
        for no in [
            "2. No\n   ↑ 34 more lines",
            "2. No\n ↑ 34 more lines",
            "2. No ↑ 34 more lines",
            "2. No   ↓ 1 more line",
        ] {
            let m = menu("sleep 1:02", "1:02", no);
            assert_eq!(m.options[1].label, "No", "{no}");
            assert_eq!(m.id(), first.id());
        }
    }

    /// Screens of a real pi with orchestra's dark theme, where nothing has a
    /// background.
    #[test]
    fn pi_boxes_are_not_its_text() {
        let live = |screen: &str, fill: usize| {
            let p = pane(&format!(
                "{screen}{}\u{1b}[38;2;129;162;190m── ⠼\u{1b}[39m Working ─────────────\n\u{1b}[7m \u{1b}[0m\nRULE\n ~/w\n 1.3%/100k (auto)\n",
                "\n".repeat(fill)
            ));
            p.reply(Backend::Pi, p.state(), &mut None)
        };
        let user = "\n\n please write a plan\n\n\n";
        let thinks = " \u{1b}[3m\u{1b}[38;5;244mThinking...\u{1b}[0m\n\n";
        let says = " I will write the plan first.\n\n";
        let write = "\n \u{1b}[1mwrite\u{1b}[0m \u{1b}[38;5;174mplan.md\u{1b}[39m\n\n > status: draft; waiting\u{1b}[3m_for: none\u{1b}[0m\n\n\n \u{1b}[3m# Impl plan: square(x)\u{1b}[0m\n \u{1b}[38;5;246m... (10 more lines, 20 total,\u{1b}[39m \u{1b}[38;5;244mctrl+o\u{1b}[38;5;246m to expand)\u{1b}[39m\n\n\n";
        let bash = "\n \u{1b}[1m$ seq 1 14\n\n\u{1b}[0m \u{1b}[38;5;246m... (10 earlier lines,\u{1b}[39m \u{1b}[38;5;244mctrl+o\u{1b}[38;5;246m to expand)\u{1b}[39m\n \u{1b}[38;5;246m14\u{1b}[39m\n\n \u{1b}[38;5;246mTook 0.1s\u{1b}[39m\n\n\n";
        let first = Some("I will write the plan first.".to_string());
        for fill in [0, 1, 5] {
            assert_eq!(live(&format!("{user}{thinks}"), fill), None);
            for boxes in [write.to_string(), bash.into(), format!("{write}{bash}")] {
                for before in [
                    format!("{user}{thinks}{says}"),
                    format!("{user}{says}"),
                    // Its start is above the screen.
                    String::new(),
                ] {
                    // Unused lines come only when nothing is above.
                    if before.is_empty() && fill > 0 {
                        continue;
                    }
                    let screen = format!("{before}{boxes}");
                    assert_eq!(live(&screen, fill), None, "{fill} {screen}");
                }
            }
        }
        // The tail of a box and nothing of its title.
        assert_eq!(live(&write[write.find("\n > ").unwrap() + 1..], 0), None);
        assert_eq!(live(&format!("{user}{thinks}{says}"), 0), first);
        assert_eq!(live(&format!("{user}{thinks}{says}"), 5), first);
        assert_eq!(live(&format!("{user}{says}"), 5), first);
        assert_eq!(live(&format!("{user}{write}{bash}{says}"), 0), first);
        let queue = " \u{1b}[38;5;244mSteering: and more\u{1b}[39m\n ↳ Alt+Up to edit all queued messages\n\n";
        assert_eq!(live(&format!("{user}{thinks}{says}{queue}"), 0), first);
        assert_eq!(live(&format!("{user}{thinks}{bash}{queue}"), 0), None);
        // A command that has not arrived yet.
        let title = "\n \u{1b}[1m$\u{1b}[0m \u{1b}[90m...\u{1b}[39m\n\n\n";
        for fill in [0, 1, 5] {
            assert_eq!(live(&format!("{user}{title}"), fill), None);
            assert_eq!(live(&format!("{user}{thinks}{says}{title}"), fill), None);
        }
        // Thinking in other colours, and thinking that is shown.
        for t in ["\u{1b}[3mThinking...", "\u{1b}[3m\u{1b}[90mI should look."] {
            let screen = format!("{user} {t}\u{1b}[0m\n\n{says}");
            assert_eq!(live(&screen, 0), first, "{t}");
            assert_eq!(live(&screen, 5), first, "{t}");
        }
        // Text that starts in italics is not thinking.
        let italic = format!("{user}{thinks}{says} \u{1b}[3mReally\u{1b}[0m, now.\n\n");
        assert_eq!(
            live(&italic, 0).as_deref(),
            Some("I will write the plan first.\n\nReally, now.")
        );
    }

    /// Prints what is read from pi's screens in the directory
    /// `ORCHESTRA_PI_FRAMES`.
    #[test]
    #[ignore]
    fn real_pi_frames() {
        let dir = std::env::var("ORCHESTRA_PI_FRAMES").unwrap();
        let mut files: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|f| f.unwrap().path())
            .collect();
        files.sort();
        let mut before = None;
        for f in files {
            let p = pane(&std::fs::read_to_string(&f).unwrap());
            let name = f.file_stem().unwrap().to_string_lossy();
            let live = p.reply(Backend::Pi, p.state(), &mut before);
            println!("{name} {:?} {live:?}", p.state());
        }
    }

    #[test]
    fn pi_writes_more_than_fits() {
        // pi on a screen of `rows` lines, which has no scrollback.
        let show = |written: &[String], before: &mut Option<Writing>| {
            let all = written.join("\n");
            let rows: Vec<&str> = all.lines().collect();
            let seen = rows[rows.len().saturating_sub(8)..].join("\n");
            let p = pane(&format!(
                "{seen}\n\n── ⠧ Working ─────────────\n\u{1b}[7m \u{1b}[0m\nRULE\n /w\n 1.9%/100k (auto)\n"
            ));
            p.reply(Backend::Pi, p.state(), before)
        };
        let asked = "\u{1b}[48;2;240;240;240m tell me about tar\u{1b}[49m\n".to_string();
        let mut written = vec![asked];
        let mut before = None;
        for i in 0..30 {
            written.push(format!(" - item {i} of the history of tar"));
            let live = show(&written, &mut before).unwrap();
            assert!(live.starts_with("- item 0 of"), "{live}");
            assert!(live.ends_with(&format!("- item {i} of the history of tar")));
            assert_eq!(live.matches("- item").count(), i + 1, "{live}");
        }
        // A page opened late, or a jump by more than a screen.
        let late = show(&written, &mut None).unwrap();
        assert!(late.starts_with("…\n\n- item 22 of"), "{late}");
        for i in 30..50 {
            written.push(format!(" - item {i} of the history of tar"));
        }
        let live = show(&written, &mut before).unwrap();
        assert!(live.starts_with("…\n\n- item 42 of"), "{live}");
    }

    #[test]
    fn pi_writes_a_reply() {
        let live = |turn: &str| {
            let p = pane(&format!(
                " Warning: old tmux\n\n\u{1b}[48;2;240;240;240m\n tell me about rivers\n\n\u{1b}[49m \u{1b}[3m\u{1b}[38;5;244mThinking...\u{1b}[0m\n\n{turn}\n\n── ⠧ Working ─────────────\n\u{1b}[7m \u{1b}[0m\nRULE\n /w\n 1.9%/100k (auto)\n"
            ));
            p.reply(Backend::Pi, p.state(), &mut None)
        };
        assert_eq!(live(""), None);
        assert_eq!(live(" I will list the").as_deref(), Some("I will list the"));
        let tool = " I will list.\n\n\u{1b}[32m●\u{1b}[39m \u{1b}[1mBash\u{1b}[0m(ls -a)\n  ⎿  .\n     ..\n";
        assert_eq!(live(tool), None);
        assert_eq!(
            live(&format!(
                "{tool}\n \u{1b}[1mResult\u{1b}[0m\n\n Rivers are the \u{1b}[3moldest\u{1b}[0m of\n them.\n\n Steering: hurry"
            ))
            .as_deref(),
            Some("Result\n\nRivers are the oldest of them.")
        );
    }

    #[test]
    fn a_reply_in_the_transcript_is_known() {
        let said = "## Result\n\nSee [the **docs**](https://x.y/z) for `more`.\n\n```rust\nfn main() {}\n```";
        assert!(is_said(
            "Result\n\nSee the docs for more.\n\nfn main() {}",
            said
        ));
        assert!(is_said("Result\n\nSee", said), "its start");
        assert!(is_said("", said));
        assert!(!is_said("Now something else is written.", said));
        let table = "| Name | Value |\n|---|---|\n| first one | alpha beta |\n| second | gamma |";
        let drawn = "│ Name │ Value │\n│ first │ alpha │\n│ one │ beta │\n│ second │ gamma │";
        assert!(is_said(drawn, table));
    }

    #[test]
    fn a_pane_is_parsed() {
        let p = Pane::parse("80 2\nold\n\u{1b}[31mred\u{1b}[0m\nlast\n").unwrap();
        assert_eq!((p.cols, p.rows), (80, 2));
        assert_eq!(p.ansi, ["old", "\u{1b}[31mred\u{1b}[0m", "last"]);
        assert_eq!(p.plain, ["old", "red", "last"]);
        assert_eq!(p.screen(&p.plain, 0), ["red", "last"]);
        assert!(Pane::parse("no pane\n").is_none());
    }

    /// Frames of a real session (`<name>.txt`, and its transcript then as
    /// `<name>.jsonl`), in the directory `ORCHESTRA_FRAMES`.
    #[test]
    #[ignore]
    fn real_frames() {
        let dir = std::env::var("ORCHESTRA_FRAMES").unwrap();
        let mut files: Vec<_> = crate::switch::jsonl_in(dir.as_ref()).collect();
        files.sort();
        for f in files {
            let screen = std::fs::read_to_string(f.with_extension("txt")).unwrap();
            let p = pane(&screen);
            let msgs = crate::history::read(Backend::Claude, &f, 0, crate::history::Reader::Human)
                .unwrap();
            let said: Vec<String> = msgs
                .iter()
                .filter(|m| m.role == crate::history::Role::Assistant)
                .flat_map(|m| &m.blocks)
                .filter_map(|b| match b {
                    crate::history::Block::Text(t) => Some(t.clone()),
                    _ => None,
                })
                .collect();
            let reply = p.reply(Backend::Claude, p.state(), &mut None);
            let known = reply
                .as_ref()
                .map(|r| said.iter().rev().take(8).any(|s| is_said(r, s)));
            println!(
                "{} {:?} reply {:?} known {known:?} options {:?}",
                f.file_stem().unwrap().to_string_lossy(),
                p.state(),
                reply.map(|r| r.len()),
                p.menu()
                    .filter(|_| p.state() == PaneState::Waiting)
                    .map(|m| options(&m)),
            );
        }
    }
}
