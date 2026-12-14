//! /bug: a ring of the last drawn frames (with styles and timings), secret
//! redaction, and the bug bundle written to ~/.orchestra/bugs/<time>/ for the
//! project's orchestrator to read.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::ops::Range;
use std::path::{Path, PathBuf};

use ratatui::buffer::{Buffer, Cell};
use ratatui::style::{Color, Modifier};

pub(crate) const RING_LEN: usize = 40;
pub(crate) const MAX_CHANGED_CELLS: usize = 4000;

pub(crate) struct FrameRecord {
    pub(crate) at: chrono::DateTime<chrono::Local>,
    pub(crate) total_ms: u128,
    /// `health::FrameTimer::summary()` of the frame.
    pub(crate) timing: String,
    /// `describe_view(app)` when the frame was drawn.
    pub(crate) view: String,
    /// First frame or a resize: no diff, the whole screen was redrawn.
    pub(crate) full_redraw: bool,
    /// (x, y, cell) that differ from the previous frame, at most MAX_CHANGED_CELLS.
    pub(crate) changed: Vec<(u16, u16, Cell)>,
    /// Changed cells left out past MAX_CHANGED_CELLS.
    pub(crate) dropped: usize,
}

#[derive(Default)]
pub(crate) struct FrameRing {
    frames: VecDeque<FrameRecord>,
    last: Option<Buffer>,
}

impl FrameRing {
    /// Record a drawn frame: its cells that changed since the last one.
    pub(crate) fn record(&mut self, buf: &Buffer, total_ms: u128, timing: String, view: String) {
        let (changed, dropped, full_redraw) = match self.last.as_mut() {
            Some(prev) if prev.area == buf.area => {
                let diff = prev.diff(buf);
                let dropped = diff.len().saturating_sub(MAX_CHANGED_CELLS);
                let changed: Vec<(u16, u16, Cell)> = diff
                    .into_iter()
                    .take(MAX_CHANGED_CELLS)
                    .map(|(x, y, c)| (x, y, c.clone()))
                    .collect();
                prev.content.clone_from(&buf.content);
                (changed, dropped, false)
            }
            _ => {
                self.last = Some(buf.clone());
                (Vec::new(), 0, true)
            }
        };
        self.frames.push_back(FrameRecord {
            at: chrono::Local::now(),
            total_ms,
            timing,
            view,
            full_redraw,
            changed,
            dropped,
        });
        while self.frames.len() > RING_LEN {
            self.frames.pop_front();
        }
    }

    /// The last drawn frame.
    pub(crate) fn current(&self) -> Option<&Buffer> {
        self.last.as_ref()
    }

    /// The recorded frames, oldest first.
    pub(crate) fn frames(&self) -> impl Iterator<Item = &FrameRecord> {
        self.frames.iter()
    }
}

// ---------------------------------------------------------------- redaction

const SECRET_NAME_WORDS: &[&str] = &[
    "TOKEN",
    "KEY",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "CREDENTIAL",
    "AUTH",
    "COOKIE",
];

const TOKEN_PREFIXES: &[&str] = &[
    "sk-ant-",
    "sk-",
    "lin_api_",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "sky_cp_",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xapp-",
    "glpat-",
    "AKIA",
    "AIza",
];

const VALUE_KEYWORDS: &[&str] = &[
    "api_key",
    "api-key",
    "apikey",
    "password",
    "passwd",
    "secret",
    "token",
    "authorization",
];

/// Secret values to mask: every value of the env file, and environment
/// variables whose name looks like a secret. Longest first.
pub(crate) fn secret_literals_from(
    env_file: &str,
    vars: impl IntoIterator<Item = (String, String)>,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in env_file.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((_, value)) = line.split_once('=') else {
            continue;
        };
        let mut v = value.trim();
        for q in ['"', '\''] {
            if v.len() >= 2 && v.starts_with(q) && v.ends_with(q) {
                v = &v[1..v.len() - 1];
                break;
            }
        }
        if v.chars().count() >= 8 {
            out.push(v.to_string());
        }
    }
    for (name, value) in vars {
        let upper = name.to_uppercase();
        if value.chars().count() >= 8 && SECRET_NAME_WORDS.iter().any(|w| upper.contains(w)) {
            out.push(value);
        }
    }
    out.sort();
    out.dedup();
    out.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    out
}

/// `secret_literals_from` the orchestra env file and this process's environment.
pub(crate) fn secret_literals() -> Vec<String> {
    secret_literals_from(
        &std::fs::read_to_string(crate::paths::env_file()).unwrap_or_default(),
        std::env::vars(),
    )
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

/// Byte ranges of `s` that hold a secret: known literals, known token
/// prefixes, and values after secret-looking keys. Sorted; may overlap.
pub(crate) fn secret_spans(s: &str, literals: &[String]) -> Vec<Range<usize>> {
    let bytes = s.as_bytes();
    let mut spans = Vec::new();
    // 1. Literals.
    for lit in literals {
        if lit.is_empty() {
            continue;
        }
        for (i, _) in s.match_indices(lit.as_str()) {
            spans.push(i..i + lit.len());
        }
    }
    // 2. Token prefixes followed by 8+ token chars.
    for p in TOKEN_PREFIXES {
        for (i, _) in s.match_indices(p) {
            if i > 0 && bytes[i - 1].is_ascii_alphanumeric() {
                continue;
            }
            let start = i + p.len();
            let run = bytes[start..]
                .iter()
                .take_while(|b| is_token_char(**b))
                .count();
            if run >= 8 {
                spans.push(i..start + run);
            }
        }
    }
    // 3. key=value / key: value, and "bearer <value>".
    let lower = s.to_ascii_lowercase();
    let value_end = |from: usize| -> usize {
        s[from..]
            .char_indices()
            .find(|(_, c)| c.is_whitespace() || matches!(c, '"' | '\'' | ','))
            .map(|(k, _)| from + k)
            .unwrap_or(s.len())
    };
    for kw in VALUE_KEYWORDS {
        for (i, _) in lower.match_indices(kw) {
            let mut j = i + kw.len();
            while j < bytes.len() && matches!(bytes[j], b'"' | b'\'' | b' ') {
                j += 1;
            }
            if j >= bytes.len() || !matches!(bytes[j], b'=' | b':') {
                continue;
            }
            j += 1;
            while j < bytes.len() && matches!(bytes[j], b'"' | b'\'' | b' ') {
                j += 1;
            }
            let end = value_end(j);
            if s[j..end].chars().count() >= 6 {
                spans.push(j..end);
            }
        }
    }
    for (i, _) in lower.match_indices("bearer") {
        let mut j = i + "bearer".len();
        let spaces = bytes[j..].iter().take_while(|b| **b == b' ').count();
        if spaces == 0 {
            continue;
        }
        j += spaces;
        let end = value_end(j);
        if s[j..end].chars().count() >= 6 {
            spans.push(j..end);
        }
    }
    spans.sort_by_key(|r| (r.start, r.end));
    spans
}

/// `s` with every char of a secret replaced by `*` (char count unchanged).
pub(crate) fn redact(s: &str, literals: &[String]) -> String {
    let spans = secret_spans(s, literals);
    if spans.is_empty() {
        return s.to_string();
    }
    let mut masked = vec![false; s.len()];
    for r in &spans {
        for m in &mut masked[r.clone()] {
            *m = true;
        }
    }
    s.char_indices()
        .map(|(i, c)| if masked[i] { '*' } else { c })
        .collect()
}

/// Mask secrets in a drawn frame, one row at a time; styles are kept.
pub(crate) fn redact_buffer(buf: &mut Buffer, literals: &[String]) {
    let area = buf.area;
    for y in area.top()..area.bottom() {
        let mut row = String::new();
        let mut cell_at: Vec<u16> = Vec::new();
        for x in area.left()..area.right() {
            let sym = buf[(x, y)].symbol();
            row.push_str(sym);
            cell_at.extend(std::iter::repeat_n(x, sym.len()));
        }
        for span in secret_spans(&row, literals) {
            for &x in &cell_at[span] {
                buf[(x, y)].set_symbol("*");
            }
        }
    }
}

// ---------------------------------------------------------------- writers

type Style3 = (Color, Color, Modifier);

fn style_of(c: &Cell) -> Style3 {
    (c.fg, c.bg, c.modifier)
}

fn style_desc(cell: &Cell) -> String {
    let mut s = format!("fg={:?} bg={:?}", cell.fg, cell.bg);
    if !cell.modifier.is_empty() {
        let _ = write!(s, " mods={:?}", cell.modifier);
    }
    s
}

fn run_line(y: u16, x0: u16, x1: u16, cell: &Cell, text: &str) -> String {
    format!("y={y} x={x0}..{x1} {} \"{text}\"", style_desc(cell))
}

/// The frame as runs of equally styled cells, one line per run.
pub(crate) fn style_runs(buf: &Buffer) -> String {
    let area = buf.area;
    let mut out = String::new();
    for y in area.top()..area.bottom() {
        let mut x = area.left();
        while x < area.right() {
            let first = &buf[(x, y)];
            let style = style_of(first);
            let x0 = x;
            let mut text = String::new();
            while x < area.right() && style_of(&buf[(x, y)]) == style {
                text.push_str(buf[(x, y)].symbol());
                x += 1;
            }
            let blank = text.chars().all(|c| c == ' ')
                && style == (Color::Reset, Color::Reset, Modifier::empty());
            if !blank {
                out.push_str(&run_line(y, x0, x, first, &text));
                out.push('\n');
            }
        }
    }
    out
}

/// The frame as plain text, trailing spaces trimmed.
pub(crate) fn plain_text(buf: &Buffer) -> String {
    let area = buf.area;
    (area.top()..area.bottom())
        .map(|y| {
            let row: String = (area.left()..area.right())
                .map(|x| buf[(x, y)].symbol())
                .collect();
            row.trim_end().to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn colour_code(c: Color, fg: bool) -> String {
    let (base, bright, ext, reset) = if fg {
        (30, 90, 38, 39)
    } else {
        (40, 100, 48, 49)
    };
    match c {
        Color::Reset => reset.to_string(),
        Color::Black => base.to_string(),
        Color::Red => (base + 1).to_string(),
        Color::Green => (base + 2).to_string(),
        Color::Yellow => (base + 3).to_string(),
        Color::Blue => (base + 4).to_string(),
        Color::Magenta => (base + 5).to_string(),
        Color::Cyan => (base + 6).to_string(),
        Color::Gray => (base + 7).to_string(),
        Color::DarkGray => bright.to_string(),
        Color::LightRed => (bright + 1).to_string(),
        Color::LightGreen => (bright + 2).to_string(),
        Color::LightYellow => (bright + 3).to_string(),
        Color::LightBlue => (bright + 4).to_string(),
        Color::LightMagenta => (bright + 5).to_string(),
        Color::LightCyan => (bright + 6).to_string(),
        Color::White => (bright + 7).to_string(),
        Color::Rgb(r, g, b) => format!("{ext};2;{r};{g};{b}"),
        Color::Indexed(n) => format!("{ext};5;{n}"),
    }
}

const MODIFIER_CODES: &[(Modifier, u8)] = &[
    (Modifier::BOLD, 1),
    (Modifier::DIM, 2),
    (Modifier::ITALIC, 3),
    (Modifier::UNDERLINED, 4),
    (Modifier::SLOW_BLINK, 5),
    (Modifier::RAPID_BLINK, 6),
    (Modifier::REVERSED, 7),
    (Modifier::HIDDEN, 8),
    (Modifier::CROSSED_OUT, 9),
];

/// The frame with ANSI colours and modifiers, for `cat` in a terminal.
pub(crate) fn ansi_text(buf: &Buffer) -> String {
    let area = buf.area;
    let mut out = String::new();
    for y in area.top()..area.bottom() {
        let mut prev: Option<Style3> = None;
        for x in area.left()..area.right() {
            let cell = &buf[(x, y)];
            let style = style_of(cell);
            if prev != Some(style) {
                out.push_str("\x1b[0m");
                if style != (Color::Reset, Color::Reset, Modifier::empty()) {
                    let mut codes = vec![colour_code(style.0, true), colour_code(style.1, false)];
                    for (m, code) in MODIFIER_CODES {
                        if style.2.contains(*m) {
                            codes.push(code.to_string());
                        }
                    }
                    let _ = write!(out, "\x1b[{}m", codes.join(";"));
                }
                prev = Some(style);
            }
            out.push_str(cell.symbol());
        }
        out.push_str("\x1b[0m\n");
    }
    out
}

/// The recorded frames, oldest first: time, render ms, view and changed
/// cells as style runs.
pub(crate) fn frames_text(ring: &FrameRing, literals: &[String]) -> String {
    let mut out = String::new();
    for (n, r) in ring.frames().enumerate() {
        if n > 0 {
            out.push('\n');
        }
        let _ = writeln!(
            out,
            "#{} {} total {} ms · {} · view: {}",
            n + 1,
            r.at.format("%H:%M:%S%.3f"),
            r.total_ms,
            redact(&r.timing, literals),
            redact(&r.view, literals),
        );
        if r.full_redraw {
            out.push_str("full redraw\n");
        } else {
            let _ = write!(out, "{} cells changed", r.changed.len());
            if r.dropped > 0 {
                let _ = write!(out, " ({} not kept)", r.dropped);
            }
            out.push('\n');
        }
        let mut i = 0;
        while i < r.changed.len() {
            let (x0, y, ref first) = r.changed[i];
            let mut text = first.symbol().to_string();
            let mut x1 = x0 + 1;
            let mut j = i + 1;
            while j < r.changed.len() {
                let (x, yy, ref c) = r.changed[j];
                if yy != y || x != x1 || style_of(c) != style_of(first) {
                    break;
                }
                text.push_str(c.symbol());
                x1 += 1;
                j += 1;
            }
            out.push_str(&run_line(y, x0, x1, first, &redact(&text, literals)));
            out.push('\n');
            i = j;
        }
    }
    out
}

// ---------------------------------------------------------------- bundle

pub(crate) struct SessionRow {
    pub name: String,
    pub id: String,
    pub backend: String,
    pub model: String,
    pub state: String,
    pub project: String,
    pub phase: String,
    pub selected: bool,
}

pub(crate) struct BugInput<'a> {
    pub description: String,
    /// describe_view(app)
    pub view: String,
    /// Board project.
    pub project: String,
    /// Focused column key.
    pub phase: String,
    /// "<session name> · task <id8> · <phase>" or "<session name>".
    pub selected: Option<String>,
    /// app.status_message
    pub status: String,
    pub sessions: Vec<SessionRow>,
    /// From terminal_info().
    pub terminal: Vec<(String, String)>,
    pub ring: &'a FrameRing,
    /// paths::state_dir().join("logs")
    pub logs_dir: PathBuf,
    pub pid: u32,
    /// HEAD of the orchestra checkout, or "unknown".
    pub checkout_head: String,
    pub literals: Vec<String>,
}

const TERMINAL_VARS: &[&str] = &[
    "TERM",
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "LC_TERMINAL",
    "LC_TERMINAL_VERSION",
    "COLORTERM",
    "TMUX",
];

/// The terminal's identifying variables that are set. TMUX is reported as
/// "set", never its socket path.
pub(crate) fn terminal_info() -> Vec<(String, String)> {
    TERMINAL_VARS
        .iter()
        .filter_map(|name| {
            let v = std::env::var(name).ok()?;
            let v = if *name == "TMUX" {
                "set".to_string()
            } else {
                v
            };
            Some((name.to_string(), v))
        })
        .collect()
}

fn log_tails(logs_dir: &Path, pid: u32) -> String {
    let names = [
        "hangs.log".to_string(),
        format!("{pid}.status"),
        "cleanup.log".to_string(),
        "watch.log".to_string(),
        "suspend.log".to_string(),
        "resource.log".to_string(),
    ];
    let mut out = String::new();
    for name in names {
        let _ = writeln!(out, "==> {name} <==");
        match std::fs::read(logs_dir.join(&name)) {
            Ok(bytes) => {
                let text = String::from_utf8_lossy(&bytes);
                let lines: Vec<&str> = text.lines().collect();
                for l in &lines[lines.len().saturating_sub(100)..] {
                    out.push_str(l);
                    out.push('\n');
                }
            }
            Err(_) => out.push_str("(missing)\n"),
        }
        out.push('\n');
    }
    out
}

fn summary(name: &str, input: &BugInput) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "# Bug report {name}\n");
    let _ = writeln!(s, "**Description:** {}\n", input.description);
    let _ = writeln!(s, "## Build and terminal");
    let _ = writeln!(
        s,
        "- orchestra {}, built from {}; checkout HEAD {}",
        env!("CARGO_PKG_VERSION"),
        env!("ORCHESTRA_GIT_COMMIT"),
        input.checkout_head
    );
    let _ = writeln!(s, "- OS: {}", std::env::consts::OS);
    let term = input
        .terminal
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(", ");
    let size = input
        .ring
        .current()
        .map(|b| format!("{}x{}", b.area.width, b.area.height))
        .unwrap_or_else(|| "unknown".into());
    let _ = writeln!(s, "- Terminal: {term} · size {size}\n");
    let _ = writeln!(s, "## View");
    let _ = writeln!(s, "- {}", input.view);
    let _ = writeln!(
        s,
        "- Board project: {} · focused column: {}",
        input.project, input.phase
    );
    let _ = writeln!(
        s,
        "- Selected: {}",
        input.selected.as_deref().unwrap_or("nothing")
    );
    let status = if input.status.is_empty() {
        "(empty)"
    } else {
        input.status.as_str()
    };
    let _ = writeln!(s, "- Status line: {status}\n");
    let frames: Vec<&FrameRecord> = input.ring.frames().collect();
    let secs = match (frames.first(), frames.last()) {
        (Some(a), Some(b)) => (b.at - a.at).num_milliseconds() as f64 / 1000.0,
        _ => 0.0,
    };
    let slowest = frames.iter().map(|f| f.total_ms).max().unwrap_or(0);
    let full = frames.iter().filter(|f| f.full_redraw).count();
    let _ = writeln!(s, "## Frames");
    let _ = writeln!(
        s,
        "- {} frames over {secs:.1} s (first to last record); slowest {slowest} ms; {full} full redraws\n",
        frames.len()
    );
    let _ = writeln!(s, "## Sessions");
    let _ = writeln!(
        s,
        "| Name | Id | Agent | Model | State | Project | Phase | Selected |"
    );
    let _ = writeln!(s, "|---|---|---|---|---|---|---|---|");
    for r in &input.sessions {
        let id: String = r.id.chars().take(8).collect();
        let _ = writeln!(
            s,
            "| {} | {id} | {} | {} | {} | {} | {} | {} |",
            r.name,
            r.backend,
            r.model,
            r.state,
            r.project,
            r.phase,
            if r.selected { "◀" } else { "" }
        );
    }
    s.push('\n');
    let _ = writeln!(s, "## Files");
    let _ = writeln!(s, "| File | Holds |");
    let _ = writeln!(s, "|---|---|");
    let _ = writeln!(s, "| frame.txt | current screen, plain text |");
    let _ = writeln!(
        s,
        "| frame.ansi | current screen with colours and bold; `cat` it in a terminal |"
    );
    let _ = writeln!(
        s,
        "| frame-styles.txt | current screen as style runs: fg, bg, modifiers, text |"
    );
    let _ = writeln!(
        s,
        "| frames.txt | last frames: time, render ms, view, changed cells with styles |"
    );
    let _ = writeln!(s, "| logs.txt | tails of ~/.orchestra/logs |");
    s
}

/// Write the bug bundle into a new `root/<timestamp>` dir and return it.
pub(crate) fn write_bundle(root: &Path, input: &BugInput) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(root)?;
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let mut n = 1;
    let (name, dir) = loop {
        let name = if n == 1 {
            stamp.clone()
        } else {
            format!("{stamp}-{n}")
        };
        let dir = root.join(&name);
        match std::fs::create_dir(&dir) {
            Ok(()) => break (name, dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
            Err(e) => return Err(e),
        }
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let lit = &input.literals;
    match input.ring.current() {
        Some(b) => {
            let mut b = b.clone();
            redact_buffer(&mut b, lit);
            std::fs::write(dir.join("frame.txt"), plain_text(&b) + "\n")?;
            std::fs::write(dir.join("frame.ansi"), ansi_text(&b))?;
            std::fs::write(dir.join("frame-styles.txt"), style_runs(&b))?;
        }
        None => {
            for f in ["frame.txt", "frame.ansi", "frame-styles.txt"] {
                std::fs::write(dir.join(f), "(no frame drawn yet)\n")?;
            }
        }
    }
    std::fs::write(dir.join("frames.txt"), frames_text(input.ring, lit))?;
    std::fs::write(
        dir.join("logs.txt"),
        redact(&log_tails(&input.logs_dir, input.pid), lit),
    )?;
    std::fs::write(dir.join("summary.md"), redact(&summary(&name, input), lit))?;
    Ok(dir)
}

/// The message /bug sends to the project's orchestrator.
pub(crate) fn lead_message(description: &str, bundle: Option<&str>, error: Option<&str>) -> String {
    let first = format!("Rohan filed a bug from the orchestra TUI with /bug: {description}");
    let decide =
        "Decide: start an investigate task for it, add it to an existing task, or answer Rohan.";
    match bundle {
        Some(b) => format!(
            "{first}\n\nBug bundle: {b} (read summary.md first; frame-styles.txt and frames.txt hold the styled screen and the last frames).\n\n{decide}"
        ),
        None => format!(
            "{first}\n\nThe bug bundle could not be written: {}.\n\n{decide}",
            error.unwrap_or("unknown error")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;
    use ratatui::style::Style;

    fn buf(w: u16, h: u16) -> Buffer {
        Buffer::empty(Rect::new(0, 0, w, h))
    }

    fn rec(ring: &mut FrameRing, b: &Buffer) {
        ring.record(b, 1, "draw 1".into(), "kanban".into());
    }

    fn put(b: &mut Buffer, x: u16, y: u16, text: &str) {
        for (k, c) in text.chars().enumerate() {
            b[(x + k as u16, y)].set_symbol(&c.to_string());
        }
    }

    #[test]
    fn ring_first_frame_is_full_redraw() {
        let mut ring = FrameRing::default();
        let mut b = buf(10, 3);
        put(&mut b, 0, 0, "hello");
        rec(&mut ring, &b);
        let r = ring.frames().next().unwrap();
        assert!(r.full_redraw);
        assert!(r.changed.is_empty());
        assert_eq!(ring.current(), Some(&b));
    }

    #[test]
    fn ring_records_style_only_change() {
        let mut ring = FrameRing::default();
        let mut a = buf(10, 3);
        put(&mut a, 0, 1, "abcde");
        rec(&mut ring, &a);
        let mut b = a.clone();
        b[(2, 1)].set_style(Style::default().add_modifier(Modifier::BOLD));
        rec(&mut ring, &b);
        let r = ring.frames().nth(1).unwrap();
        assert!(!r.full_redraw);
        assert_eq!(r.changed.len(), 1);
        let (x, y, c) = &r.changed[0];
        assert_eq!((*x, *y), (2, 1));
        assert!(c.modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn ring_keeps_last_40() {
        let mut ring = FrameRing::default();
        let b = buf(10, 3);
        for _ in 0..45 {
            rec(&mut ring, &b);
        }
        assert_eq!(ring.frames().count(), 40);
    }

    #[test]
    fn ring_resize_is_full_redraw() {
        let mut ring = FrameRing::default();
        rec(&mut ring, &buf(10, 3));
        rec(&mut ring, &buf(12, 3));
        assert!(ring.frames().nth(1).unwrap().full_redraw);
        assert_eq!(ring.current().unwrap().area.width, 12);
    }

    #[test]
    fn ring_caps_changed_cells() {
        let mut ring = FrameRing::default();
        rec(&mut ring, &buf(100, 50));
        let mut b = buf(100, 50);
        for y in 0..50 {
            for x in 0..100 {
                b[(x, y)].set_symbol("x");
            }
        }
        rec(&mut ring, &b);
        let r = ring.frames().nth(1).unwrap();
        assert_eq!(r.changed.len(), 4000);
        assert_eq!(r.dropped, 1000);
    }

    #[test]
    fn redact_masks_token_prefixes() {
        let s = "key lin_api_ABCDEFGH12345 end";
        let r = redact(s, &[]);
        assert!(!r.contains("lin_api_"));
        assert!(r.starts_with("key "));
        assert!(r.ends_with(" end"));
        assert_eq!(r.chars().count(), s.chars().count());
        assert_eq!(redact("task-abcdefghijk", &[]), "task-abcdefghijk");
        assert_eq!(redact("ghp_short", &[]), "ghp_short");
    }

    #[test]
    fn redact_masks_key_values() {
        assert!(!redact("TOKEN=abcdef123", &[]).contains("abcdef123"));
        let r = redact(r#""password": "hunter22x""#, &[]);
        assert!(!r.contains("hunter22x"));
        let r = redact("Authorization: Bearer abc.def.ghi", &[]);
        assert!(!r.contains("abc.def.ghi"));
        assert_eq!(redact("token count: 3", &[]), "token count: 3");
    }

    #[test]
    fn redact_masks_literals() {
        let lit = vec!["s3cr3t-value".to_string()];
        let r = redact("the value is s3cr3t-value here", &lit);
        assert!(!r.contains("s3cr3t-value"));
        assert!(r.starts_with("the value is "));
        assert!(r.ends_with(" here"));
    }

    #[test]
    fn secret_literals_parse_env_file_and_vars() {
        let env = "export LINEAR_TOKEN=\"lin_api_xyz12345\"\n# c\nFOO=short\n";
        let vars = vec![
            ("GH_TOKEN".to_string(), "abcdefgh9".to_string()),
            ("HOME".to_string(), "/home/someone".to_string()),
        ];
        let l = secret_literals_from(env, vars);
        assert!(l.contains(&"lin_api_xyz12345".to_string()));
        assert!(l.contains(&"abcdefgh9".to_string()));
        assert!(!l.contains(&"/home/someone".to_string()));
        assert!(!l.contains(&"short".to_string()));
    }

    #[test]
    fn redact_buffer_masks_cells() {
        let text = "x ghp_ABCDEFGH1234 y";
        let mut b = buf(text.len() as u16, 1);
        put(&mut b, 0, 0, text);
        redact_buffer(&mut b, &[]);
        assert_eq!(b[(0, 0)].symbol(), "x");
        assert_eq!(b[(text.len() as u16 - 1, 0)].symbol(), "y");
        for x in 2..text.len() as u16 - 2 {
            assert_eq!(b[(x, 0)].symbol(), "*", "cell {x}");
        }
    }

    #[test]
    fn ansi_has_bold_and_colour() {
        let mut b = buf(2, 2);
        b[(0, 0)].set_symbol("A").set_style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        );
        let a = ansi_text(&b);
        assert!(a.contains("\x1b[0m\x1b[33;49;1mA"), "{a:?}");
        for line in a.split_inclusive('\n') {
            assert!(line.ends_with("\x1b[0m\n"));
        }
    }

    #[test]
    fn style_runs_split_on_style() {
        let mut b = buf(2, 1);
        put(&mut b, 0, 0, "ab");
        b[(1, 0)].set_style(Style::default().add_modifier(Modifier::BOLD));
        let s = style_runs(&b);
        let lines: Vec<&str> = s.lines().collect();
        assert_eq!(lines.len(), 2, "{s}");
        assert!(lines[1].contains("mods="));
        assert!(lines[1].contains("\"b\""));
    }

    #[test]
    fn frames_text_shows_style_flip() {
        let mut ring = FrameRing::default();
        for bold in [true, false, true] {
            let mut b = buf(10, 1);
            b[(0, 0)].set_symbol("⠋");
            if bold {
                b[(0, 0)].set_style(Style::default().add_modifier(Modifier::BOLD));
            }
            rec(&mut ring, &b);
        }
        let t = frames_text(&ring, &[]);
        assert_eq!(t.matches("1 cells changed").count(), 2, "{t}");
        assert_eq!(t.lines().filter(|l| l.contains("BOLD")).count(), 1, "{t}");
    }

    fn input<'a>(ring: &'a FrameRing, logs: &Path) -> BugInput<'a> {
        BugInput {
            description: "the spinner flickers".into(),
            view: "kanban".into(),
            project: "proj".into(),
            phase: "feature".into(),
            selected: Some("sess-one".into()),
            status: String::new(),
            sessions: vec![SessionRow {
                name: "sess-one".into(),
                id: "0123456789abcdef".into(),
                backend: "claude".into(),
                model: String::new(),
                state: "Running".into(),
                project: "proj".into(),
                phase: "feature".into(),
                selected: true,
            }],
            terminal: vec![("TERM".into(), "xterm-256color".into())],
            ring,
            logs_dir: logs.to_path_buf(),
            pid: 1,
            checkout_head: "unknown".into(),
            literals: Vec::new(),
        }
    }

    #[test]
    fn bundle_writes_all_files() {
        let root = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        std::fs::write(logs.path().join("hangs.log"), "a hang\n").unwrap();
        let mut ring = FrameRing::default();
        let mut b = buf(20, 2);
        put(&mut b, 0, 0, "board");
        rec(&mut ring, &b);
        let dir = write_bundle(root.path(), &input(&ring, logs.path())).unwrap();
        for f in [
            "summary.md",
            "frame.txt",
            "frame.ansi",
            "frame-styles.txt",
            "frames.txt",
            "logs.txt",
        ] {
            assert!(dir.join(f).exists(), "{f}");
        }
        let s = std::fs::read_to_string(dir.join("summary.md")).unwrap();
        assert!(s.contains("the spinner flickers"));
        assert!(s.contains("Board project: proj"));
        assert!(s.contains("sess-one"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
    }

    #[test]
    fn bundle_has_no_secrets() {
        let root = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        std::fs::write(
            logs.path().join("hangs.log"),
            "x lin_api_PLANTED12345 y\nvalue PLANTEDVALUE99 here\n",
        )
        .unwrap();
        let mut ring = FrameRing::default();
        let mut b = buf(40, 2);
        put(&mut b, 0, 0, "tok lin_api_PLANTED12345 end");
        rec(&mut ring, &b);
        let mut inp = input(&ring, logs.path());
        inp.status = "saw lin_api_PLANTED12345".into();
        inp.description = "leak lin_api_PLANTED12345 please".into();
        inp.literals = vec!["PLANTEDVALUE99".into()];
        let dir = write_bundle(root.path(), &inp).unwrap();
        for e in std::fs::read_dir(&dir).unwrap() {
            let p = e.unwrap().path();
            let text = std::fs::read_to_string(&p).unwrap();
            assert!(!text.contains("lin_api_PLANTED12345"), "{}", p.display());
            assert!(!text.contains("PLANTEDVALUE99"), "{}", p.display());
        }
    }

    #[test]
    fn bundle_dir_name_is_unique() {
        let root = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let ring = FrameRing::default();
        let a = write_bundle(root.path(), &input(&ring, logs.path())).unwrap();
        let b = write_bundle(root.path(), &input(&ring, logs.path())).unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn terminal_info_never_reads_other_vars() {
        for (name, value) in terminal_info() {
            assert!(TERMINAL_VARS.contains(&name.as_str()), "{name}");
            if name == "TMUX" {
                assert_eq!(value, "set");
            }
        }
    }

    #[test]
    fn lead_message_names_bundle() {
        let m = lead_message("it froze", Some("~/.orchestra/bugs/x"), None);
        assert!(m.contains("it froze"));
        assert!(m.contains("~/.orchestra/bugs/x"));
        assert!(m.contains("Decide:"));
        let m = lead_message("it froze", None, Some("disk full"));
        assert!(m.contains("disk full"));
        assert!(m.contains("Decide:"));
    }
}
