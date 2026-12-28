// kanban_view.rs — Kanban board + resizable RHS conversation viewer with
// session-style Markdown rendering and an inline reply box.
//
// Styled to match agent_view.rs and pi's claude-look theme. Renders from a
// plain `KanbanViewModel` so layout and hit-testing can be unit-tested
// without a terminal.

use std::collections::HashMap;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};

use crate::agent_view::{
    accent, bright, dim, fit, grey, red, render_overlay, rule, selected_bg, text, title_color,
    wrap_prompt, yellow, Overlay, Status, NEW_BUILD,
};
use crate::commands::squash;
use crate::message::Message;

const MAX_PROMPT_LINES: usize = 6;
const MAX_REPLY_LINES: usize = 4;

#[derive(Debug, Clone)]
pub struct TaskCard {
    pub title: String,
    pub status: Status,
    pub model: String,
    /// The task's worker sessions: role and status, e.g. ("implementer", Working).
    pub workers: Vec<(String, Status)>,
    pub project: String,
    pub age: String,
    /// The task has an agent on a Sailbox: `☁` before the age.
    pub remote: bool,
    /// Title of the parent task, for sub-tasks.
    pub parent: Option<String>,
    /// Number of sub-tasks under this task.
    pub subtasks: usize,
    /// The task is on autopilot: its orchestrator passes the approval points.
    pub autopilot: bool,
    /// The task has a model of its own: `◆` before the card's line.
    pub own_model: bool,
    /// Documents stuck waiting on a role, e.g. "review.md → reviewer".
    pub stuck: Option<String>,
    /// Sessions stopped at a prompt, e.g. "implementer asks: Trust this folder? /root".
    pub asks: Vec<String>,
    /// Sessions whose last turn failed, e.g. "implementer failing: 400: …".
    pub errors: Vec<String>,
    /// Drawn in grey in place of the project/model/age/workers line.
    pub note: Option<String>,
}

/// A task's status from its orchestrator's and its workers': needs input
/// if any session asks, failing if any failed, working if any works, else
/// the orchestrator's.
pub fn task_status(own: Status, workers: &[(String, Status)]) -> Status {
    let any = |st: Status| own == st || workers.iter().any(|(_, w)| *w == st);
    if any(Status::Waiting) {
        Status::Waiting
    } else if any(Status::Failing) {
        Status::Failing
    } else if any(Status::Working) {
        Status::Working
    } else {
        own
    }
}

#[derive(Debug, Clone)]
pub struct Column {
    /// Phase key.
    pub key: String,
    /// Phase label shown in the header.
    pub label: String,
    /// Short label for this phase's default agent/model.
    pub default_model: String,
    /// A click on the model line picks the phase's default agent and model.
    pub model_pick: bool,
    pub cards: Vec<TaskCard>,
    /// Drawn (dim, wrapped) in place of "(empty)" when there are no cards.
    pub empty_hint: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PreviewLine {
    pub kind: PreviewKind,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewKind {
    UserText,
    AssistantText,
    Muted,
    /// Sent to a busy agent and not taken in yet; drawn at the bottom,
    /// below the working line, until it shows up in the thread.
    Queued,
    /// Not delivered, with the reason; drawn like `Queued`, in red.
    Undelivered,
    /// What the agent is doing in its current turn ("Running: ls · 3
    /// steps"); never drawn in the thread, only as the working line.
    Activity,
    /// A command the agent left running in the background (not shown as
    /// a conversation line; it names the background work).
    Background,
}

/// The messages a session's agent has not taken in yet, as preview lines:
/// Claude Code's from its transcript (Claude sessions only).
pub fn queued_lines(sess: &crate::session::Session) -> Vec<PreviewLine> {
    if sess.backend != crate::session::Backend::Claude {
        return Vec::new();
    }
    let Some(path) = crate::switch::native_transcript(sess) else {
        return Vec::new();
    };
    let texts = crate::history::claude_pending(&path)
        .iter()
        .map(|t| Message::from_transcript(t).plain().trim().to_string())
        .collect();
    to_queued(texts)
}

/// pi and Codex keep queued messages in memory; read them off the pane.
pub fn screen_queued_lines(sess: &crate::session::Session) -> Vec<PreviewLine> {
    if !matches!(
        sess.backend,
        crate::session::Backend::Pi | crate::session::Backend::Codex
    ) {
        return Vec::new();
    }
    crate::app::pane_capture(&sess.name, 12)
        .map(|t| to_queued(crate::app::screen_queue(&t)))
        .unwrap_or_default()
}

/// Add queued messages not shown yet: a text already queued, or among
/// the last user messages of the thread, is skipped (compared without
/// whitespace differences, since panes and transcripts wrap text).
pub fn add_queued(lines: &mut Vec<PreviewLine>, texts: Vec<String>) {
    let mut seen: std::collections::HashSet<String> = lines
        .iter()
        .filter(|l| l.kind == PreviewKind::Queued)
        .map(|l| squash(&l.text))
        .chain(
            lines
                .iter()
                .rev()
                .filter(|l| l.kind == PreviewKind::UserText)
                .take(3)
                .map(|l| squash(&l.text)),
        )
        .collect();
    for t in texts {
        if seen.insert(squash(&t)) {
            lines.push(PreviewLine {
                kind: PreviewKind::Queued,
                text: t,
            });
        }
    }
}

/// When the transcript has no assistant text after the last prompt and
/// the pane's prompt matches it, append the pane's reply. Returns true if
/// it added lines.
pub fn add_pane_reply(lines: &mut Vec<PreviewLine>, prompt: &str, reply: &str) -> bool {
    let Some(last_user) = lines.iter().rposition(|l| l.kind == PreviewKind::UserText) else {
        return false;
    };
    if lines[last_user + 1..]
        .iter()
        .any(|l| l.kind == PreviewKind::AssistantText)
    {
        return false;
    }
    let head = |t: &str| {
        t.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(40)
            .collect::<String>()
    };
    let (a, b) = (head(&lines[last_user].text), head(prompt));
    if a.is_empty() || b.is_empty() || !(a.starts_with(&b) || b.starts_with(&a)) {
        return false;
    }
    lines.push(PreviewLine {
        kind: PreviewKind::Muted,
        text: "From the agent's terminal (missing from its transcript):".into(),
    });
    lines.push(PreviewLine {
        kind: PreviewKind::AssistantText,
        text: reply.to_string(),
    });
    true
}

fn to_queued(texts: Vec<String>) -> Vec<PreviewLine> {
    texts
        .into_iter()
        .map(|text| PreviewLine {
            kind: PreviewKind::Queued,
            text,
        })
        .collect()
}

/// One document tab of a task's document viewer.
#[derive(Debug, Clone)]
pub struct RhsTab {
    /// Phase name: "plan", "implementation", "testing", "review".
    pub label: String,
    /// Combined status of the agents of that phase; None when it has none.
    pub status: Option<Status>,
    /// Whether the file exists yet.
    pub exists: bool,
}

/// One agent on the chat pane's agents line.
#[derive(Debug, Clone)]
pub struct AgentChip {
    /// Role, numbered from the second agent of a role ("implementer 2").
    pub label: String,
    pub status: Status,
}

/// The document the panel shows.
#[derive(Debug, Clone)]
pub struct DocView {
    /// File name, e.g. "plan.md".
    pub name: String,
    /// Where it lives, for the meta line.
    pub path: String,
    /// None when the file does not exist yet.
    pub text: Option<String>,
    /// Shown instead of a missing file, e.g. which phase writes it.
    pub missing: String,
}

#[derive(Debug, Clone)]
pub struct TaskPreview {
    pub title: String,
    pub meta: String,
    pub status: Status,
    /// Optional status detail while active (e.g. "Working…" or "Switching to Claude Code (opus)…").
    pub status_label: Option<String>,
    /// Animation tick (2.5 steps a second) for the spinner.
    pub tick: u64,
    pub lines: Vec<PreviewLine>,
    /// While the task needs input: the menu its agent is showing.
    pub menu: Option<Vec<String>>,
    /// The task's agents: orchestrator first, then workers in phase order.
    pub agents: Vec<AgentChip>,
    /// Index in `agents` of the agent the chat shows.
    pub agent_sel: usize,
    /// The document viewer's tabs, one per phase document; empty without a task.
    pub doc_tabs: Vec<RhsTab>,
    /// Index in `doc_tabs` of the document shown.
    pub doc_sel: usize,
    /// The document viewer is shown (always in the focus view).
    pub doc_open: bool,
    pub doc: Option<DocView>,
    /// Who replies go to, e.g. "orchestrator" or "implementer".
    pub reply_to: String,
    /// The task's mode chip: Some(true) on autopilot, Some(false) in the
    /// loop, None for a session that is not a task.
    pub autopilot: Option<bool>,
    /// Background work the agent left running after its turn ("2 shells,
    /// 1 monitor"), shown under the thread while it is not working.
    pub background: Option<String>,
    /// Messages are queued for the agent that Up in the reply box takes
    /// back to edit.
    pub queued_editable: bool,
}

pub struct KanbanViewModel {
    pub repo_label: String,
    /// Show `NEW_BUILD` in place of the repo.
    pub new_build: bool,
    pub qq_count: usize,
    /// All known project names (always starts with "default").
    pub projects: Vec<String>,
    /// Active project filter: `None` = All projects, `Some(name)` = one project.
    pub active_project: Option<String>,
    /// One column per phase, in board order.
    pub columns: Vec<Column>,
    /// (label, task count) of each hidden phase, for the chips on the
    /// Projects row.
    pub hidden_chips: Vec<(String, usize)>,
    /// Hidden phases are shown (the chips read ◂).
    pub show_hidden: bool,
    /// Key of the focused column.
    pub selected_phase: String,
    pub selected_index: usize,
    /// First card drawn in each column, by phase key (missing = 0).
    pub col_scroll: HashMap<String, usize>,
    /// Keep the selected card in view. False after the wheel scrolled it
    /// out, until the selection moves.
    pub follow_selection: bool,
    /// RHS pane width as a percentage of total width (20..=75).
    pub rhs_pct: u16,
    pub dragging_divider: bool,
    pub preview: Option<TaskPreview>,
    /// Lines scrolled UP from the bottom of the RHS conversation (0 = pinned to bottom).
    pub preview_scroll: usize,
    /// Inline reply box at the bottom of the RHS panel.
    pub rhs_focused: bool,
    /// Full-screen focus view: conversation left, documents right.
    pub focus: bool,
    /// The board's right-hand panel is closed (its × was clicked).
    pub rhs_hidden: bool,
    /// Lines scrolled down from the top of the document shown.
    pub doc_scroll: usize,
    /// Keyboard focus is in the document viewer.
    pub doc_focused: bool,
    pub rhs_input: String,
    pub rhs_cursor: usize,
    pub overlay: Option<Overlay>,
    pub input: String,
    pub cursor: usize,
    pub placeholder: String,
    pub footer: String,
}

/// Screen regions produced by rendering, used for mouse hit-testing.
#[derive(Debug, Default, Clone)]
pub struct KanbanLayout {
    pub cursor: (u16, u16),
    pub total_area: Rect,
    pub divider_x: Option<u16>,
    pub board_area: Rect,
    /// Each Kanban column on the board, header included.
    pub columns: Vec<Rect>,
    /// What each drawn column shows (for the wheel and Shift+↑↓).
    pub column_views: Vec<ColumnView>,
    pub rhs_area: Rect,
    pub project_tabs: Vec<(Rect, Option<String>)>,
    /// The hidden-column chips at the right end of the Projects row.
    pub hidden_chip: Option<Rect>,
    pub cards: Vec<(Rect, String, usize)>,
    /// Each column's model line that a click opens the model picker from:
    /// (rect, phase key).
    pub column_models: Vec<(Rect, String)>,
    /// Document tabs: (rect, index into `TaskPreview::doc_tabs`).
    pub rhs_tabs: Vec<(Rect, usize)>,
    /// The × buttons at the top right of the chat pane and the document pane.
    pub chat_close: Option<Rect>,
    /// The mode chip ("◉ in the loop" / "⏵⏵ autopilot"); a click switches it.
    pub mode_chip: Option<Rect>,
    pub doc_close: Option<Rect>,
    /// Agents on the agents line: (rect, index into `TaskPreview::agents`).
    pub rhs_agents: Vec<(Rect, usize)>,
    /// Where the conversation and the document are drawn (for the wheel).
    pub convo_area: Rect,
    pub doc_area: Rect,
    /// Largest useful `doc_scroll` for the document drawn.
    pub doc_max_scroll: usize,
}

/// The cards a column shows, and where it can scroll.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnView {
    pub key: String,
    pub rect: Rect,
    /// Index of the first card drawn.
    pub first: usize,
    /// Number of cards drawn.
    pub shown: usize,
    /// Largest useful `first`.
    pub max_first: usize,
    /// False when this is the focused column and its selected card is
    /// scrolled out of view.
    pub selected_visible: bool,
}

/// Which part of the task a panel draws.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pane {
    /// The chosen agent's conversation and the reply box.
    Chat,
    /// The document viewer: document tabs and the document.
    Docs,
}

pub fn render(buf: &mut Buffer, area: Rect, vm: &KanbanViewModel) -> KanbanLayout {
    let mut layout = KanbanLayout {
        total_area: area,
        ..Default::default()
    };
    if area.width < 20 || area.height < 8 {
        return layout;
    }

    let w = area.width as usize;
    let mut y = area.y;

    // Row 0: title bar + Tab hint on right.
    let tab_hint = if vm.focus {
        "Esc → board ".to_string()
    } else {
        format!("Tab → Sessions ({}) ", vm.qq_count)
    };
    let view_name = if vm.focus {
        " · focus  "
    } else {
        " · kanban  "
    };
    let used = " orchestra".len() + view_name.chars().count() + tab_hint.chars().count();
    let (label, label_color) = if vm.new_build {
        (fit(NEW_BUILD, w.saturating_sub(used)), yellow())
    } else {
        (fit(&vm.repo_label, w.saturating_sub(used + 3)), grey())
    };
    let pad_len = w.saturating_sub(used + label.chars().count());
    let header_line = Line::from(vec![
        Span::styled(
            " orchestra",
            Style::default().fg(accent()).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            view_name,
            Style::default()
                .fg(title_color())
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(label, Style::default().fg(label_color)),
        Span::raw(" ".repeat(pad_len)),
        Span::styled(tab_hint, Style::default().fg(grey())),
    ]);
    Paragraph::new(header_line).render(Rect::new(area.x, y, area.width, 1), buf);
    y += 1;

    // Row 1: project filter tabs (clickable); the focus view has none.
    if !vm.focus {
        let mut tab_spans: Vec<Span<'static>> =
            vec![Span::styled(" Projects: ", Style::default().fg(grey()))];
        let mut tx = area.x + 11;
        // Hidden-column chips, right-aligned; the project tabs stop before them.
        let arrow = if vm.show_hidden { "◂" } else { "▸" };
        let chips = vm
            .hidden_chips
            .iter()
            .map(|(label, n)| format!(" {label} {n} {arrow} "))
            .collect::<Vec<_>>()
            .join(" ");
        let chips_w = chips.chars().count() as u16;
        let chips_x = area.right().saturating_sub(chips_w + 1);
        let tabs_end = if chips.is_empty() {
            area.right()
        } else {
            chips_x
        };
        let tab_items: Vec<(Option<String>, String)> = std::iter::once((None, "All".to_string()))
            .chain(vm.projects.iter().map(|p| (Some(p.clone()), p.clone())))
            .collect();
        for (proj_opt, label) in tab_items {
            let active = vm.active_project == proj_opt;
            let text_str = format!(" {label} ");
            let tw = text_str.chars().count() as u16;
            if tx + tw >= tabs_end.saturating_sub(2) {
                break;
            }
            let style = if active {
                Style::default()
                    .fg(bright())
                    .bg(selected_bg())
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(grey())
            };
            tab_spans.push(Span::styled(text_str, style));
            tab_spans.push(Span::raw(" "));
            layout
                .project_tabs
                .push((Rect::new(tx, y, tw, 1), proj_opt));
            tx += tw + 1;
        }
        Paragraph::new(Line::from(tab_spans)).render(Rect::new(area.x, y, area.width, 1), buf);
        if !chips.is_empty() && chips_x > area.x + 11 {
            let style = if vm.show_hidden {
                Style::default().fg(bright()).bg(selected_bg())
            } else {
                Style::default().fg(grey())
            };
            Paragraph::new(Line::from(Span::styled(chips, style)))
                .render(Rect::new(chips_x, y, chips_w, 1), buf);
            layout.hidden_chip = Some(Rect::new(chips_x, y, chips_w, 1));
        }
        y += 1;
    }

    // Row 2: top rule.
    Paragraph::new(rule(area.width)).render(Rect::new(area.x, y, area.width, 1), buf);
    y += 1;

    // Bottom block: rule, prompt (wrapped), rule, footer.
    let text_w = w.saturating_sub(2).max(1);
    let (prompt_lines, (cur_line, cur_col)) = wrap_prompt(&vm.input, text_w, vm.cursor);
    let shown = prompt_lines.len().min(MAX_PROMPT_LINES);
    let first = (cur_line + 1)
        .saturating_sub(shown)
        .min(prompt_lines.len() - shown);
    // The focus view has no new-task prompt: rule + footer only.
    let bottom_h = if vm.focus { 2 } else { 3 + shown as u16 };
    let body_top = y;
    let body_bottom = area.bottom().saturating_sub(bottom_h);
    let body_h = body_bottom.saturating_sub(body_top);
    let body_area = Rect::new(area.x, body_top, area.width, body_h);

    let mut rhs_cursor_pos: Option<(u16, u16)> = None;

    if let Some(o) = &vm.overlay {
        render_overlay(buf, body_area, o);
    } else if vm.focus && body_h > 0 {
        let left_w = area.width / 2;
        let left = Rect::new(area.x, body_top, left_w, body_h);
        let div_x = area.x + left_w;
        let right = Rect::new(
            div_x + 1,
            body_top,
            area.width.saturating_sub(left_w + 1),
            body_h,
        );
        for dy in body_top..body_bottom {
            Paragraph::new(Span::styled("│", Style::default().fg(dim())))
                .render(Rect::new(div_x, dy, 1, 1), buf);
        }
        layout.rhs_area = left;
        rhs_cursor_pos = render_rhs(buf, left, vm, Pane::Chat, &mut layout);
        render_rhs(buf, right, vm, Pane::Docs, &mut layout);
    } else if body_h > 0 {
        let rhs_w = ((area.width as u32 * vm.rhs_pct as u32) / 100)
            .clamp(20, area.width.saturating_sub(28).max(20) as u32) as u16;
        let show_rhs = area.width >= 56 && !vm.rhs_hidden;
        let (board_area, divider_x, rhs_area) = if show_rhs {
            let board_w = area.width.saturating_sub(rhs_w + 1);
            let div_x = area.x + board_w;
            (
                Rect::new(area.x, body_top, board_w, body_h),
                Some(div_x),
                Rect::new(div_x + 1, body_top, rhs_w, body_h),
            )
        } else {
            (body_area, None, Rect::default())
        };
        layout.board_area = board_area;
        layout.divider_x = divider_x;
        layout.rhs_area = rhs_area;

        render_board(buf, board_area, vm, &mut layout);

        if let Some(dx) = divider_x {
            let div_style = if vm.dragging_divider || vm.rhs_focused {
                Style::default().fg(accent()).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(dim())
            };
            let ch = if vm.dragging_divider { "┃" } else { "│" };
            for dy in body_top..body_bottom {
                Paragraph::new(Span::styled(ch, div_style)).render(Rect::new(dx, dy, 1, 1), buf);
            }
            rhs_cursor_pos = render_panel(buf, rhs_area, vm, &mut layout);
        }
    }

    // Bottom new-task prompt + footer.
    let mut py = body_bottom;
    Paragraph::new(rule(area.width)).render(Rect::new(area.x, py, area.width, 1), buf);
    py += 1;
    let prompt_top = py;
    let prompt_glyph_color = if vm.rhs_focused { dim() } else { accent() };
    if vm.focus {
        // No new-task prompt in the focus view.
    } else if vm.input.is_empty() {
        let line = Line::from(vec![
            Span::styled("❯ ", Style::default().fg(prompt_glyph_color)),
            Span::styled(fit(&vm.placeholder, text_w), Style::default().fg(dim())),
        ]);
        Paragraph::new(line).render(Rect::new(area.x, py, area.width, 1), buf);
        py += 1;
    } else {
        let chars: Vec<char> = vm.input.chars().collect();
        for (i, &(a, b)) in prompt_lines[first..first + shown].iter().enumerate() {
            let prefix = if first + i == 0 { "❯ " } else { "  " };
            let text_part: String = chars[a..b].iter().collect();
            let line = Line::from(vec![
                Span::styled(prefix, Style::default().fg(prompt_glyph_color)),
                Span::styled(text_part, Style::default().fg(text())),
            ]);
            Paragraph::new(line).render(Rect::new(area.x, py, area.width, 1), buf);
            py += 1;
        }
    }
    if !vm.focus {
        Paragraph::new(rule(area.width)).render(Rect::new(area.x, py, area.width, 1), buf);
        py += 1;
    }
    if py < area.bottom() {
        Paragraph::new(Line::from(Span::styled(
            format!(" {}", fit(&vm.footer, w.saturating_sub(1))),
            Style::default().fg(grey()),
        )))
        .render(Rect::new(area.x, py, area.width, 1), buf);
    }

    layout.cursor = if vm.rhs_focused {
        rhs_cursor_pos.unwrap_or((
            area.x + 2 + cur_col as u16,
            prompt_top + (cur_line - first) as u16,
        ))
    } else {
        (
            area.x + 2 + cur_col as u16,
            prompt_top + (cur_line - first) as u16,
        )
    };
    layout
}

fn render_board(buf: &mut Buffer, area: Rect, vm: &KanbanViewModel, layout: &mut KanbanLayout) {
    if area.width < 12 || area.height < 3 {
        return;
    }
    let n_cols = vm.columns.len() as u16;
    if n_cols == 0 {
        return;
    }
    let usable_w = area.width.saturating_sub(n_cols.saturating_sub(1));
    let base_w = usable_w / n_cols;
    let rem = usable_w % n_cols;
    let mut cx = area.x;
    for (ci, col) in vm.columns.iter().enumerate() {
        let col_w = base_w + if (ci as u16) < rem { 1 } else { 0 };
        let col_rect = Rect::new(cx, area.y, col_w, area.height);
        let is_active_col = col.key == vm.selected_phase;
        layout.columns.push(col_rect);
        render_column(buf, col_rect, col, is_active_col, vm, layout);
        cx += col_w;
        if ci + 1 < vm.columns.len() && cx < area.right() {
            for dy in area.y..area.bottom() {
                Paragraph::new(Span::styled("│", Style::default().fg(dim())))
                    .render(Rect::new(cx, dy, 1, 1), buf);
            }
            cx += 1;
        }
    }
}

/// A card's note, wrapped to the column (`w` wide) in at most 2 lines.
/// Breaks between its ` · ` parts first, so "3 running" stays together.
fn note_lines(note: &str, w: usize) -> Vec<String> {
    let nw = w.saturating_sub(3).max(1);
    let mut lines: Vec<String> = Vec::new();
    for part in note.split(" · ") {
        match lines.last_mut() {
            Some(last) if last.chars().count() + 3 + part.chars().count() <= nw => {
                last.push_str(" · ");
                last.push_str(part);
            }
            _ if part.chars().count() <= nw => lines.push(part.to_string()),
            _ => lines.extend(wrap_text(part, nw)),
        }
    }
    if lines.len() > 2 {
        lines.truncate(2);
        if let Some(last) = lines.last_mut() {
            *last = fit(&format!("{last}…"), nw);
        }
    }
    lines
}

/// A session's prompt or error on a card, wrapped to the column (`w` wide)
/// in at most 4 lines. A very narrow card leaves out whose it is, or that
/// would use up the lines; the worker dots and the panel show it.
fn ask_lines(ask: &str, w: usize) -> Vec<String> {
    let aw = w.saturating_sub(3).max(1);
    // The first one: the text itself may hold the other.
    let split = [" asks: ", " failing: "]
        .iter()
        .filter_map(|by| ask.split_once(by))
        .min_by_key(|(who, _)| who.len());
    let ask = match split {
        Some((_, prompt)) if aw < 24 => prompt,
        _ => ask,
    };
    let mut lines = wrap_text(&format!("⚠ {ask}"), aw);
    if lines.len() > 4 {
        lines.truncate(4);
        if let Some(last) = lines.last_mut() {
            *last = fit(&format!("{last}…"), aw);
        }
    }
    lines
}

/// Card rows a column needs before it gives up any to "↑ 3 more" lines.
const MIN_ROWS_FOR_MARKS: u16 = 4;

/// Which cards of a column to draw: `first..end`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ColumnWindow {
    first: usize,
    end: usize,
    max_first: usize,
    /// The top / bottom row says how many cards are hidden there.
    mark_above: bool,
    mark_below: bool,
}

/// The whole cards that fit in `rows` rows from card `first` on, moved so
/// that card `keep` is among them. `heights` (not empty) include the blank
/// row after each card. A card taller than the column is drawn alone, cut.
fn column_window(heights: &[u16], rows: u16, first: usize, keep: Option<usize>) -> ColumnWindow {
    let n = heights.len();
    let marks = rows >= MIN_ROWS_FOR_MARKS;
    // The blank row after the last card drawn may be cut.
    let fits = |from: usize, to: usize, room: u16| {
        let used: usize = heights[from..to].iter().map(|h| *h as usize).sum();
        used.saturating_sub(1) <= room as usize
    };
    let end_of = |first: usize| {
        let room = rows - u16::from(marks && first > 0);
        if fits(first, n, room) {
            return n;
        }
        let room = room - u16::from(marks);
        let mut end = first + 1;
        while end < n && fits(first, end + 1, room) {
            end += 1;
        }
        end
    };
    let mut max_first = n - 1;
    while max_first > 0 && end_of(max_first - 1) == n {
        max_first -= 1;
    }
    let mut first = first.min(max_first);
    if let Some(k) = keep {
        first = first.min(k);
        while end_of(first) <= k {
            first += 1;
        }
    }
    let end = end_of(first);
    ColumnWindow {
        first,
        end,
        max_first,
        mark_above: marks && first > 0,
        mark_below: marks && end < n,
    }
}

fn render_column(
    buf: &mut Buffer,
    area: Rect,
    col: &Column,
    active_col: bool,
    vm: &KanbanViewModel,
    layout: &mut KanbanLayout,
) {
    let w = area.width as usize;
    if w < 4 || area.height < 3 {
        return;
    }
    let mut y = area.y;

    let header_text = format!(" {} ({})", col.label, col.cards.len());
    let header_style = if active_col {
        Style::default()
            .fg(title_color())
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(bright()).add_modifier(Modifier::BOLD)
    };
    Paragraph::new(Line::from(Span::styled(fit(&header_text, w), header_style)))
        .render(Rect::new(area.x, y, area.width, 1), buf);
    y += 1;

    let model_rect = Rect::new(area.x, y, area.width, 1);
    if col.model_pick {
        // Keep the ▾ visible when the label is cut.
        let model_text = format!(
            "{} ▾",
            fit(&format!(" {}", col.default_model), w.saturating_sub(2))
        );
        Paragraph::new(Line::from(Span::styled(
            model_text,
            Style::default().fg(grey()),
        )))
        .render(model_rect, buf);
        layout.column_models.push((model_rect, col.key.clone()));
    } else {
        let model_text = format!(" {}", col.default_model);
        Paragraph::new(Line::from(Span::styled(
            fit(&model_text, w),
            Style::default().fg(dim()),
        )))
        .render(model_rect, buf);
    }
    y += 1;

    let rule_color = if active_col { accent() } else { dim() };
    Paragraph::new(Line::from(Span::styled(
        "─".repeat(w),
        Style::default().fg(rule_color),
    )))
    .render(Rect::new(area.x, y, area.width, 1), buf);
    y += 1;

    if col.cards.is_empty() {
        layout.column_views.push(ColumnView {
            key: col.key.clone(),
            rect: area,
            first: 0,
            shown: 0,
            max_first: 0,
            selected_visible: true,
        });
        if let Some(hint) = &col.empty_hint {
            for line in wrap_text(hint, w.saturating_sub(2).max(1)) {
                if y >= area.bottom() {
                    break;
                }
                Paragraph::new(Line::from(Span::styled(
                    fit(&format!(" {line}"), w),
                    Style::default().fg(dim()),
                )))
                .render(Rect::new(area.x, y, area.width, 1), buf);
                y += 1;
            }
            return;
        }
        if y < area.bottom() {
            let empty_msg = if active_col { " (empty)" } else { " —" };
            Paragraph::new(Line::from(Span::styled(
                fit(empty_msg, w),
                Style::default().fg(dim()),
            )))
            .render(Rect::new(area.x, y, area.width, 1), buf);
        }
        return;
    }

    let title_w = w.saturating_sub(3).max(1);
    let max_title_lines = 4usize;

    // Pre-wrap card titles so we know each card's height for scrolling & hit-testing.
    let wrapped_cards: Vec<(Vec<String>, u16)> = col
        .cards
        .iter()
        .map(|card| {
            let mut tlines = wrap_text(&card.title, title_w);
            if tlines.len() > max_title_lines {
                tlines.truncate(max_title_lines);
                if let Some(last) = tlines.last_mut() {
                    *last = fit(&format!("{last}…"), title_w);
                }
            }
            // title lines + optional parent line + meta line (or note
            // lines) + the prompts' and errors' lines + 1 blank separator
            let meta_h = card
                .note
                .as_ref()
                .map(|n| note_lines(n, w).len().max(1))
                .unwrap_or(1) as u16;
            let h = (tlines.len() as u16)
                + 1
                + meta_h
                + u16::from(card.parent.is_some())
                + card
                    .asks
                    .iter()
                    .chain(&card.errors)
                    .map(|a| ask_lines(a, w).len())
                    .sum::<usize>() as u16;
            (tlines, h)
        })
        .collect();

    let heights: Vec<u16> = wrapped_cards.iter().map(|(_, h)| *h).collect();
    let sel_idx = active_col.then(|| vm.selected_index.min(col.cards.len() - 1));
    let win = column_window(
        &heights,
        area.bottom().saturating_sub(y),
        vm.col_scroll.get(&col.key).copied().unwrap_or(0),
        sel_idx.filter(|_| vm.follow_selection),
    );
    let selected_above = sel_idx.is_some_and(|s| s < win.first);
    let selected_below = sel_idx.is_some_and(|s| s >= win.end);
    layout.column_views.push(ColumnView {
        key: col.key.clone(),
        rect: area,
        first: win.first,
        shown: win.end - win.first,
        max_first: win.max_first,
        selected_visible: !selected_above && !selected_below,
    });
    let mut mark = |y: u16, arrow: &str, hidden: usize, has_selected: bool| {
        let (lead, color) = if has_selected {
            ("▸", accent())
        } else {
            (" ", grey())
        };
        Paragraph::new(Line::from(Span::styled(
            fit(&format!("{lead}{arrow} {hidden} more"), w),
            Style::default().fg(color),
        )))
        .render(Rect::new(area.x, y, area.width, 1), buf);
    };
    // Cards are drawn above this row.
    let mut bottom = area.bottom();
    if win.mark_below {
        bottom -= 1;
        mark(bottom, "↓", col.cards.len() - win.end, selected_below);
    }
    if win.mark_above {
        mark(y, "↑", win.first, selected_above);
        y += 1;
    }

    for (idx, (card, (tlines, _))) in col
        .cards
        .iter()
        .zip(wrapped_cards.iter())
        .enumerate()
        .take(win.end)
        .skip(win.first)
    {
        if y >= bottom {
            break;
        }
        let card_top = y;
        let selected = sel_idx == Some(idx);
        let bg = if selected {
            selected_bg()
        } else {
            Color::Reset
        };
        let (glyph, gcol) = card.status.glyph();
        let marker = if selected { "▸" } else { " " };
        let title_style = Style::default()
            .fg(if selected { bright() } else { text() })
            .bg(bg)
            .add_modifier(if selected {
                Modifier::BOLD
            } else {
                Modifier::empty()
            });

        for (li, tline) in tlines.iter().enumerate() {
            if y >= bottom {
                break;
            }
            let line = if li == 0 {
                Line::from(vec![
                    Span::styled(marker, Style::default().fg(accent()).bg(bg)),
                    Span::styled(format!("{glyph} "), Style::default().fg(gcol).bg(bg)),
                    Span::styled(fit(tline, title_w), title_style),
                ])
            } else {
                Line::from(vec![
                    Span::styled("   ", Style::default().bg(bg)),
                    Span::styled(fit(tline, title_w), title_style),
                ])
            }
            .style(Style::default().bg(bg));
            Paragraph::new(line).render(Rect::new(area.x, y, area.width, 1), buf);
            y += 1;
        }

        if let (Some(parent), true) = (&card.parent, y < bottom) {
            let line = Line::from(Span::styled(
                fit(&format!("   ↳ {parent}"), w),
                Style::default().fg(dim()).bg(bg),
            ))
            .style(Style::default().bg(bg));
            Paragraph::new(line).render(Rect::new(area.x, y, area.width, 1), buf);
            y += 1;
        }

        if let Some(note) = &card.note {
            for nl in note_lines(note, w) {
                if y >= bottom {
                    break;
                }
                let line = Line::from(vec![
                    Span::styled("   ", Style::default().bg(bg)),
                    Span::styled(
                        fit(&nl, w.saturating_sub(3)),
                        Style::default().fg(grey()).bg(bg),
                    ),
                ])
                .style(Style::default().bg(bg));
                Paragraph::new(line).render(Rect::new(area.x, y, area.width, 1), buf);
                y += 1;
            }
        } else if y < bottom {
            let proj_part = if vm.active_project.is_none() {
                format!("{} · ", card.project)
            } else {
                String::new()
            };
            let kids = match card.subtasks {
                0 => String::new(),
                1 => " · 1 sub-task".to_string(),
                n => format!(" · {n} sub-tasks"),
            };
            let cloud = if card.remote { "☁ " } else { "" };
            let sub = format!("{proj_part}{} · {cloud}{}{kids}", card.model, card.age);
            let lead = match (card.autopilot, card.own_model) {
                (true, true) => " ⏵⏵ ◆ ",
                (true, false) => " ⏵⏵ ",
                (false, true) => " ◆ ",
                (false, false) => "   ",
            };
            let mut spans = vec![
                Span::styled(lead, Style::default().fg(accent()).bg(bg)),
                Span::styled(
                    fit(&sub, w.saturating_sub(lead.chars().count().max(4))),
                    Style::default().fg(grey()).bg(bg),
                ),
            ];
            for (role, st) in &card.workers {
                let (g, c) = st.glyph();
                spans.push(Span::styled(" · ", Style::default().fg(grey()).bg(bg)));
                spans.push(Span::styled(format!("{g} "), Style::default().fg(c).bg(bg)));
                spans.push(Span::styled(
                    role.clone(),
                    Style::default().fg(grey()).bg(bg),
                ));
            }
            if let Some(stuck) = &card.stuck {
                spans.push(Span::styled(" · ", Style::default().fg(grey()).bg(bg)));
                spans.push(Span::styled(
                    format!("⚠ stuck: {stuck}"),
                    Style::default().fg(Color::Red).bg(bg),
                ));
            }
            let line2 = Line::from(spans).style(Style::default().bg(bg));
            Paragraph::new(line2).render(Rect::new(area.x, y, area.width, 1), buf);
            y += 1;
        }

        let asks = card.asks.iter().map(|a| (a, title_color()));
        let errors = card.errors.iter().map(|e| (e, Color::Red));
        for (al, color) in asks
            .chain(errors)
            .flat_map(|(a, color)| ask_lines(a, w).into_iter().map(move |l| (l, color)))
        {
            if y >= bottom {
                break;
            }
            let line = Line::from(Span::styled(
                fit(&format!("   {al}"), w),
                Style::default().fg(color).bg(bg),
            ))
            .style(Style::default().bg(bg));
            Paragraph::new(line).render(Rect::new(area.x, y, area.width, 1), buf);
            y += 1;
        }

        let hit_h = y.saturating_sub(card_top);
        if hit_h > 0 {
            layout.cards.push((
                Rect::new(area.x, card_top, area.width, hit_h),
                col.key.clone(),
                idx,
            ));
        }
        // 1 blank row between cards.
        y = y.saturating_add(1);
    }
}

/// Render a task panel: title, tabs, then the conversation of the chosen
/// session with the reply box, or the chosen document (`pane` says which
/// tabs and contents; see `Pane`). Returns the reply box cursor position.
/// The board's panel: the chat, with the document viewer beside it (panel
/// at least 70 columns wide) or below it when it is open.
fn render_panel(
    buf: &mut Buffer,
    area: Rect,
    vm: &KanbanViewModel,
    layout: &mut KanbanLayout,
) -> Option<(u16, u16)> {
    if !vm.preview.as_ref().is_some_and(|p| p.doc_open) {
        return render_rhs(buf, area, vm, Pane::Chat, layout);
    }
    if area.width >= 70 {
        let left_w = area.width / 2;
        let left = Rect::new(area.x, area.y, left_w, area.height);
        let div_x = area.x + left_w;
        let right = Rect::new(
            div_x + 1,
            area.y,
            area.width.saturating_sub(left_w + 1),
            area.height,
        );
        for dy in area.y..area.bottom() {
            Paragraph::new(Span::styled("│", Style::default().fg(dim())))
                .render(Rect::new(div_x, dy, 1, 1), buf);
        }
        let cur = render_rhs(buf, left, vm, Pane::Chat, layout);
        render_rhs(buf, right, vm, Pane::Docs, layout);
        cur
    } else {
        let top_h = area.height / 2;
        let top = Rect::new(area.x, area.y, area.width, top_h);
        let rule_y = area.y + top_h;
        let bottom = Rect::new(
            area.x,
            rule_y + 1,
            area.width,
            area.height.saturating_sub(top_h + 1),
        );
        Paragraph::new(Line::from(Span::styled(
            "─".repeat(area.width as usize),
            Style::default().fg(dim()),
        )))
        .render(Rect::new(area.x, rule_y, area.width, 1), buf);
        let cur = render_rhs(buf, top, vm, Pane::Chat, layout);
        render_rhs(buf, bottom, vm, Pane::Docs, layout);
        cur
    }
}

fn render_rhs(
    buf: &mut Buffer,
    area: Rect,
    vm: &KanbanViewModel,
    pane: Pane,
    layout: &mut KanbanLayout,
) -> Option<(u16, u16)> {
    let w = area.width as usize;
    if w < 8 || area.height < 5 {
        return None;
    }
    let Some(prev) = &vm.preview else {
        Paragraph::new(Line::from(Span::styled(
            " No task selected",
            Style::default().fg(grey()).add_modifier(Modifier::BOLD),
        )))
        .render(Rect::new(area.x, area.y, area.width, 1), buf);
        if area.height > 2 {
            Paragraph::new(Line::from(Span::styled(
                fit(" Type a prompt below to create a task in this phase.", w),
                Style::default().fg(dim()),
            )))
            .render(Rect::new(area.x, area.y + 2, area.width, 1), buf);
        }
        return None;
    };
    let mut y = area.y;
    let (title, meta) = match (pane, &prev.doc) {
        (Pane::Docs, Some(d)) => (d.name.clone(), d.path.clone()),
        (Pane::Docs, None) => (
            "Documents".to_string(),
            "this task has no documents".to_string(),
        ),
        (Pane::Chat, _) => {
            let badge = if vm.preview_scroll > 0 {
                " · ↑ scrolled"
            } else {
                ""
            };
            (prev.title.clone(), format!("{}{badge}", prev.meta))
        }
    };
    Paragraph::new(Line::from(Span::styled(
        fit(&format!(" {title}"), w.saturating_sub(3)),
        Style::default()
            .fg(title_color())
            .add_modifier(Modifier::BOLD),
    )))
    .render(Rect::new(area.x, y, area.width.saturating_sub(3), 1), buf);
    // The × button closes this pane.
    let close = Rect::new(area.right().saturating_sub(2), y, 1, 1);
    Paragraph::new(Span::styled(
        "×",
        Style::default().fg(grey()).add_modifier(Modifier::BOLD),
    ))
    .render(close, buf);
    let hit = Rect::new(close.x.saturating_sub(1), y, 3, 1);
    if pane == Pane::Docs {
        layout.doc_close = Some(hit);
    } else {
        layout.chat_close = Some(hit);
    }
    y += 1;
    // The chat's meta line ends with the task's mode chip.
    let chip = match (pane, prev.autopilot) {
        (Pane::Chat, Some(true)) => Some((" ⏵⏵ autopilot ", accent())),
        (Pane::Chat, Some(false)) => Some((" ◉ in the loop ", grey())),
        _ => None,
    };
    let chip_w = chip.map(|(c, _)| c.chars().count()).unwrap_or(0);
    let meta_w = if chip_w + 12 < w { w - chip_w - 1 } else { w };
    Paragraph::new(Line::from(Span::styled(
        fit(&format!(" {meta}"), meta_w),
        Style::default().fg(grey()),
    )))
    .render(Rect::new(area.x, y, meta_w as u16, 1), buf);
    if let Some((c, color)) = chip.filter(|_| meta_w < w) {
        let r = Rect::new(
            area.right().saturating_sub(chip_w as u16 + 1),
            y,
            chip_w as u16,
            1,
        );
        Paragraph::new(Span::styled(
            c,
            Style::default()
                .fg(color)
                .add_modifier(Modifier::BOLD)
                .bg(selected_bg()),
        ))
        .render(r, buf);
        layout.mode_chip = Some(r);
    }
    y += 1;

    if pane == Pane::Docs {
        if !prev.doc_tabs.is_empty() {
            y = render_doc_tabs(
                buf,
                Rect::new(area.x, y, area.width, area.bottom().saturating_sub(y)),
                prev,
                None,
                &mut layout.rhs_tabs,
            );
        }
        let rule_color = if vm.doc_focused { accent() } else { dim() };
        Paragraph::new(Line::from(Span::styled(
            "─".repeat(w),
            Style::default().fg(rule_color),
        )))
        .render(Rect::new(area.x, y, area.width, 1), buf);
        y += 1;
        let body_h = area.bottom().saturating_sub(y) as usize;
        let inner_w = w.saturating_sub(2).max(1);
        let lines = match &prev.doc {
            Some(DocView { text: Some(t), .. }) => render_document(t, inner_w),
            Some(d) => vec![Line::from(Span::styled(
                format!(" {}", d.missing),
                Style::default().fg(grey()),
            ))],
            None => Vec::new(),
        };
        let max_scroll = lines.len().saturating_sub(body_h);
        let start = vm.doc_scroll.min(max_scroll);
        layout.doc_area = Rect::new(area.x, y, area.width, body_h as u16);
        layout.doc_max_scroll = max_scroll;
        for (i, line) in lines.into_iter().skip(start).take(body_h).enumerate() {
            Paragraph::new(line).render(Rect::new(area.x, y + i as u16, area.width, 1), buf);
        }
        return None;
    }

    // The documents line first, then the agents line.
    if !prev.doc_open && !vm.focus && !prev.doc_tabs.is_empty() {
        y = render_doc_tabs(
            buf,
            Rect::new(area.x, y, area.width, 1),
            prev,
            Some(" docs: "),
            &mut layout.rhs_tabs,
        );
    }
    if prev.agents.len() > 1 {
        y = render_agents(
            buf,
            Rect::new(area.x, y, area.width, area.bottom().saturating_sub(y)),
            prev,
            &mut layout.rhs_agents,
        );
    }

    Paragraph::new(rule(area.width)).render(Rect::new(area.x, y, area.width, 1), buf);
    y += 1;

    // Reserve space at the bottom of the panel for the inline reply box:
    // 1 rule + N wrapped reply lines.
    let reply_text_w = w.saturating_sub(3).max(1);
    let (reply_lines, (rcur_line, rcur_col)) =
        wrap_prompt(&vm.rhs_input, reply_text_w, vm.rhs_cursor);
    let reply_shown = reply_lines.len().min(MAX_REPLY_LINES);
    let reply_first = (rcur_line + 1)
        .saturating_sub(reply_shown)
        .min(reply_lines.len() - reply_shown);
    let reply_h = 1 + reply_shown as u16;
    let body_bottom = area.bottom().saturating_sub(reply_h);
    let body_h = body_bottom.saturating_sub(y) as usize;

    if body_h > 0 {
        layout.convo_area = Rect::new(area.x, y, area.width, body_h as u16);
        let inner_w = w.saturating_sub(2).max(1);
        let activity = prev
            .lines
            .iter()
            .find(|l| l.kind == PreviewKind::Activity)
            .map(|l| l.text.clone());
        let bg_cmds: Vec<String> = prev
            .lines
            .iter()
            .filter(|l| l.kind == PreviewKind::Background)
            .map(|l| l.text.clone())
            .collect();
        let (queued, convo): (Vec<&PreviewLine>, Vec<&PreviewLine>) = prev
            .lines
            .iter()
            .filter(|l| !matches!(l.kind, PreviewKind::Activity | PreviewKind::Background))
            .partition(|l| matches!(l.kind, PreviewKind::Queued | PreviewKind::Undelivered));
        // The lines after the conversation: status, menu, queued messages.
        let mut rendered: Vec<Line<'static>> = Vec::new();
        if matches!(prev.status, Status::Working | Status::Starting) {
            const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            let frame = SPINNER[(prev.tick as usize) % SPINNER.len()];
            let color = if prev.status == Status::Working {
                yellow()
            } else {
                accent()
            };
            // While working, the line names the agent's current step.
            let label = match (
                prev.status,
                prev.status_label.as_deref(),
                activity.as_deref(),
            ) {
                (Status::Working, None | Some("Working…"), Some(a)) => a,
                (_, Some(l), _) => l,
                (Status::Working, None, None) => "Working…",
                _ => "Starting…",
            };
            rendered.push(Line::from(vec![
                // Not bold: iTerm2 draws Braille from a fallback font and its
                // synthesized bold spills into the next cell, which flickers
                // as the frame changes.
                Span::styled(format!(" {frame} "), Style::default().fg(color)),
                Span::styled(
                    fit(label, inner_w.saturating_sub(3)),
                    Style::default().fg(color),
                ),
            ]));
        } else if let (Some(bg), false) = (
            &prev.background,
            matches!(prev.status, Status::Waiting | Status::Failing),
        ) {
            rendered.push(Line::from(vec![
                Span::styled(" ◌ ", Style::default().fg(accent())),
                Span::styled(
                    fit(
                        &format!("Running in the background: {bg}"),
                        inner_w.saturating_sub(3),
                    ),
                    Style::default().fg(grey()),
                ),
            ]));
            // What each background command is, newest first. The pane's
            // count caps the list: an ended command may still look running
            // in the transcript.
            let count: usize = bg
                .split(|c: char| !c.is_ascii_digit())
                .filter_map(|n| n.parse::<usize>().ok())
                .sum();
            for c in bg_cmds.iter().rev().take(count.min(3)) {
                rendered.push(Line::from(vec![
                    Span::raw("   "),
                    Span::styled(
                        fit(&format!("$ {c}"), inner_w.saturating_sub(3)),
                        Style::default().fg(grey()),
                    ),
                ]));
            }
        } else if prev.status == Status::Waiting {
            let label = prev.status_label.as_deref().unwrap_or("Needs input");
            rendered.push(Line::from(vec![
                Span::styled(
                    " ◆ ",
                    Style::default()
                        .fg(title_color())
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    fit(label, inner_w.saturating_sub(3)),
                    Style::default().fg(title_color()),
                ),
            ]));
            if let Some(menu) = &prev.menu {
                rendered.push(Line::from(""));
                for l in menu {
                    let plain = crate::app::strip_marks(l);
                    let style = if plain.trim_start().starts_with('❯') {
                        Style::default()
                            .fg(title_color())
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(text())
                    };
                    // (char, highlighted) so wrapping keeps the agent's
                    // background highlight, e.g. the current question tab.
                    let mut cells: Vec<(char, bool)> = Vec::new();
                    let mut hl = false;
                    for c in l.chars() {
                        match c {
                            crate::app::HL_ON => hl = true,
                            crate::app::HL_OFF => hl = false,
                            c => cells.push((c, hl)),
                        }
                    }
                    // A highlight that is only spaces carries no meaning here.
                    let any_hl = cells.iter().any(|&(c, h)| h && !c.is_whitespace());
                    if cells.is_empty() {
                        rendered.push(Line::from(""));
                    }
                    let w = inner_w.saturating_sub(1).max(1);
                    for chunk in cells.chunks(w) {
                        let mut spans = vec![Span::raw(" ")];
                        let mut run = String::new();
                        let mut run_hl = false;
                        for &(c, h) in chunk {
                            let h = h && any_hl;
                            if h != run_hl && !run.is_empty() {
                                let st = if run_hl {
                                    style.add_modifier(Modifier::REVERSED | Modifier::BOLD)
                                } else {
                                    style
                                };
                                spans.push(Span::styled(std::mem::take(&mut run), st));
                            }
                            run_hl = h;
                            run.push(c);
                        }
                        if !run.is_empty() {
                            let st = if run_hl {
                                style.add_modifier(Modifier::REVERSED | Modifier::BOLD)
                            } else {
                                style
                            };
                            spans.push(Span::styled(run, st));
                        }
                        rendered.push(Line::from(spans));
                    }
                }
            }
        } else {
            let (glyph, color) = if prev.status == Status::Failing {
                (" ✗ ", Color::Red)
            } else {
                (" ∙ ", grey())
            };
            if let Some(label) = prev.status_label.as_deref() {
                for (i, l) in wrap_text(label, inner_w.saturating_sub(3))
                    .into_iter()
                    .enumerate()
                {
                    rendered.push(Line::from(vec![
                        Span::styled(
                            if i == 0 { glyph } else { "   " },
                            Style::default().fg(color),
                        ),
                        Span::styled(l, Style::default().fg(color)),
                    ]));
                }
            }
        }
        if !queued.is_empty() {
            rendered.push(Line::raw(""));
            rendered.extend(render_conversation_lines(&queued, inner_w));
            if queued.iter().any(|l| l.kind == PreviewKind::Queued) {
                rendered.push(Line::from(Span::styled(
                    " ⎿ Queued · ↑ to edit · esc to send now",
                    Style::default().fg(dim()),
                )));
            }
        }
        // Lay out only the turns that can be on screen: the newest ones,
        // back to the scroll position (a long transcript is thousands of
        // lines; laying it all out every frame made drawing slow).
        let need = (body_h + vm.preview_scroll).saturating_sub(rendered.len());
        let mut all = render_conversation_tail(&convo, inner_w, need);
        all.append(&mut rendered);
        let rendered = all;
        let total = rendered.len();
        let max_scroll = total.saturating_sub(body_h);
        let scroll_up = vm.preview_scroll.min(max_scroll);
        let start = max_scroll.saturating_sub(scroll_up);
        for (i, line) in rendered.into_iter().skip(start).take(body_h).enumerate() {
            Paragraph::new(line).render(Rect::new(area.x, y + i as u16, area.width, 1), buf);
        }
    }

    // Inline reply box at bottom of RHS panel.
    let mut ry = body_bottom;
    let reply_rule_color = if vm.rhs_focused { accent() } else { dim() };
    Paragraph::new(Line::from(Span::styled(
        "─".repeat(w),
        Style::default().fg(reply_rule_color),
    )))
    .render(Rect::new(area.x, ry, area.width, 1), buf);
    ry += 1;
    let reply_top = ry;
    let prompt_style = Style::default()
        .fg(if vm.rhs_focused { accent() } else { dim() })
        .add_modifier(if vm.rhs_focused {
            Modifier::BOLD
        } else {
            Modifier::empty()
        });
    if vm.rhs_input.is_empty() {
        let ph = if vm.rhs_focused && prev.queued_editable {
            "Press up to edit queued messages".to_string()
        } else if vm.rhs_focused {
            format!("reply to {}… (Enter send · Esc back)", prev.reply_to)
        } else {
            format!("click here to reply to {}…", prev.reply_to)
        };
        Paragraph::new(Line::from(vec![
            Span::styled(" ❯ ", prompt_style),
            Span::styled(fit(&ph, reply_text_w), Style::default().fg(dim())),
        ]))
        .render(Rect::new(area.x, ry, area.width, 1), buf);
    } else {
        let chars: Vec<char> = vm.rhs_input.chars().collect();
        for (i, &(a, b)) in reply_lines[reply_first..reply_first + reply_shown]
            .iter()
            .enumerate()
        {
            let prefix = if reply_first + i == 0 { " ❯ " } else { "   " };
            let part: String = chars[a..b].iter().collect();
            Paragraph::new(Line::from(vec![
                Span::styled(prefix, prompt_style),
                Span::styled(part, Style::default().fg(text())),
            ]))
            .render(Rect::new(area.x, ry, area.width, 1), buf);
            ry += 1;
        }
    }

    Some((
        area.x + 3 + rcur_col as u16,
        reply_top + (rcur_line - reply_first) as u16,
    ))
}

/// The agents line: " agents: ● orchestrator · ∙ implementer · …", the
/// chosen agent highlighted, wrapped onto more lines when it does not fit.
/// Records each name's rect for clicks; returns the next free row.
fn render_agents(
    buf: &mut Buffer,
    area: Rect,
    prev: &TaskPreview,
    hits: &mut Vec<(Rect, usize)>,
) -> u16 {
    const LEAD: &str = " agents: ";
    let lead_w = LEAD.chars().count() as u16;
    let mut rows: Vec<Vec<Span<'static>>> =
        vec![vec![Span::styled(LEAD, Style::default().fg(grey()))]];
    let mut x = area.x + lead_w;
    let mut row = 0u16;
    for (i, a) in prev.agents.iter().enumerate() {
        let sel = i == prev.agent_sel;
        let base = if sel {
            Style::default()
                .fg(bright())
                .bg(selected_bg())
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(grey())
        };
        let (g, c) = a.status.glyph();
        let tw = 2 + a.label.chars().count() as u16;
        let sep = if i == 0 { 0 } else { 3 };
        if i > 0 && x + sep + tw > area.right() && row + 1 < area.height.saturating_sub(1) {
            row += 1;
            rows.push(vec![Span::raw(" ".repeat(lead_w as usize))]);
            x = area.x + lead_w;
        } else if i > 0 {
            rows[row as usize].push(Span::styled(" · ", Style::default().fg(dim())));
            x += sep;
        }
        rows[row as usize].push(Span::styled(format!("{g} "), base.fg(c)));
        rows[row as usize].push(Span::styled(a.label.clone(), base));
        hits.push((
            Rect::new(x, area.y + row, tw.min(area.right().saturating_sub(x)), 1),
            i,
        ));
        x += tw;
    }
    for (r, spans) in rows.into_iter().enumerate() {
        Paragraph::new(Line::from(spans))
            .render(Rect::new(area.x, area.y + r as u16, area.width, 1), buf);
    }
    area.y + row + 1
}

/// The document tabs: glyph from the phase's agents, label dim until the
/// document exists, the shown one highlighted when the viewer is open.
/// `lead` (" docs: ") marks the line in the chat pane. Records each tab's
/// rect for clicks; returns the next free row.
fn render_doc_tabs(
    buf: &mut Buffer,
    area: Rect,
    prev: &TaskPreview,
    lead: Option<&str>,
    hits: &mut Vec<(Rect, usize)>,
) -> u16 {
    let lead = lead.unwrap_or(" ");
    let mut spans: Vec<Span<'static>> =
        vec![Span::styled(lead.to_string(), Style::default().fg(grey()))];
    let mut x = area.x + lead.chars().count() as u16;
    for (i, tab) in prev.doc_tabs.iter().enumerate() {
        let sel = prev.doc_open && i == prev.doc_sel;
        let base = if sel {
            Style::default()
                .fg(bright())
                .bg(selected_bg())
                .add_modifier(Modifier::BOLD)
        } else if !tab.exists {
            Style::default().fg(dim())
        } else {
            Style::default().fg(grey())
        };
        let mut part: Vec<Span<'static>> = Vec::new();
        let mut tw = 0u16;
        if let Some(st) = tab.status {
            let (g, c) = st.glyph();
            part.push(Span::styled(format!("{g} "), base.fg(c)));
            tw += 2;
        }
        part.push(Span::styled(tab.label.clone(), base));
        tw += tab.label.chars().count() as u16;
        if x + tw > area.right() {
            break;
        }
        hits.push((Rect::new(x, area.y, tw, 1), i));
        spans.extend(part);
        spans.push(Span::raw("  "));
        x += tw + 2;
    }
    Paragraph::new(Line::from(spans)).render(Rect::new(area.x, area.y, area.width, 1), buf);
    area.y + 1
}

/// A task document as styled lines: Markdown with tables laid out and
/// code blocks cut at the pane edge rather than wrapped.
pub fn render_document(md: &str, inner_w: usize) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    render_markdown_block(md, inner_w, &mut out);
    out
}

/// Render conversation items in session / claude-look style (tinted user prompts,
/// green bullet tool calls, Markdown-styled assistant text).
fn render_conversation_lines(items: &[&PreviewLine], inner_w: usize) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = Vec::new();
    for pl in items {
        render_conversation_item(pl, inner_w, &mut out);
    }
    if out.is_empty() {
        out.push(no_messages());
    }
    out
}

/// The last conversation items, laid out, back to at least `min_lines`
/// lines (all of them when they make fewer).
fn render_conversation_tail(
    items: &[&PreviewLine],
    inner_w: usize,
    min_lines: usize,
) -> Vec<Line<'static>> {
    let mut chunks: Vec<Vec<Line<'static>>> = Vec::new();
    let mut n = 0;
    for pl in items.iter().rev() {
        if n >= min_lines && n > 0 {
            break;
        }
        let mut v = Vec::new();
        render_conversation_item(pl, inner_w, &mut v);
        n += v.len();
        chunks.push(v);
    }
    let out: Vec<Line<'static>> = chunks.into_iter().rev().flatten().collect();
    if out.is_empty() {
        return vec![no_messages()];
    }
    out
}

fn no_messages() -> Line<'static> {
    Line::from(Span::styled(
        " (no messages yet)",
        Style::default().fg(dim()),
    ))
}

/// One conversation item, laid out into `out`.
fn render_conversation_item(pl: &PreviewLine, inner_w: usize, out: &mut Vec<Line<'static>>) {
    {
        match pl.kind {
            PreviewKind::UserText => {
                let bg = selected_bg();
                let mut first = true;
                for chunk in wrap_text(&pl.text, inner_w.saturating_sub(2).max(1)) {
                    let lead = if first { "❯ " } else { "  " };
                    first = false;
                    out.push(
                        Line::from(vec![
                            Span::styled(format!(" {lead}"), Style::default().fg(accent()).bg(bg)),
                            Span::styled(chunk, Style::default().fg(bright()).bg(bg)),
                        ])
                        .style(Style::default().bg(bg)),
                    );
                }
                out.push(Line::raw(""));
            }
            PreviewKind::Muted => {
                out.push(Line::from(Span::styled(
                    format!(" {}", fit(&pl.text, inner_w)),
                    Style::default().fg(grey()),
                )));
                out.push(Line::raw(""));
            }
            PreviewKind::AssistantText => {
                render_markdown_block(&pl.text, inner_w, out);
                out.push(Line::raw(""));
            }
            PreviewKind::Activity | PreviewKind::Background => {}
            PreviewKind::Queued | PreviewKind::Undelivered => {
                let color = if pl.kind == PreviewKind::Undelivered {
                    red()
                } else {
                    grey()
                };
                let mut first = true;
                for chunk in wrap_text(&pl.text, inner_w.saturating_sub(2).max(1)) {
                    let lead = if first { "❯ " } else { "  " };
                    first = false;
                    out.push(Line::from(vec![
                        Span::styled(format!(" {lead}"), Style::default().fg(dim())),
                        Span::styled(
                            chunk,
                            Style::default().fg(color).add_modifier(Modifier::ITALIC),
                        ),
                    ]));
                }
            }
        }
    }
}

/// Render an assistant Markdown block into styled, wrapped `Line`s.
fn render_markdown_block(md: &str, inner_w: usize, out: &mut Vec<Line<'static>>) {
    let mut in_code = false;
    let all: Vec<&str> = md.lines().collect();
    let mut li = 0;
    while li < all.len() {
        let raw = all[li];
        li += 1;
        let trimmed = raw.trim();
        if trimmed.starts_with("```") {
            in_code = !in_code;
            continue;
        }
        if in_code {
            // Cut, never wrap: wrapped lines break text diagrams.
            let code = raw.replace('\t', "    ");
            let room = inner_w.saturating_sub(3).max(1);
            let shown = if code.chars().count() > room {
                let mut c: String = code.chars().take(room.saturating_sub(1)).collect();
                c.push('›');
                c
            } else {
                code
            };
            out.push(Line::from(vec![
                Span::styled(" │ ", Style::default().fg(dim())),
                Span::styled(shown, Style::default().fg(grey())),
            ]));
            continue;
        }
        // A table: this line and the following ones that start with `|`.
        if trimmed.starts_with('|') {
            let mut rows = vec![trimmed];
            while li < all.len() && all[li].trim().starts_with('|') {
                rows.push(all[li].trim());
                li += 1;
            }
            render_table(&rows, inner_w, out);
            continue;
        }
        if trimmed.is_empty() {
            out.push(Line::raw(""));
            continue;
        }
        if trimmed.len() >= 3 && trimmed.chars().all(|c| c == '-' || c == '*' || c == '─') {
            out.push(Line::from(Span::styled(
                format!(" {}", "─".repeat(inner_w.min(48))),
                Style::default().fg(dim()),
            )));
            continue;
        }
        // Headings (# through ######)
        let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) {
            if let Some(rest) = trimmed[hashes..].strip_prefix(' ') {
                let plain: String = parse_inline_md(rest)
                    .into_iter()
                    .map(|s| s.content.into_owned())
                    .collect();
                for chunk in wrap_text(&plain, inner_w) {
                    out.push(Line::from(Span::styled(
                        format!(" {chunk}"),
                        Style::default()
                            .fg(title_color())
                            .add_modifier(Modifier::BOLD),
                    )));
                }
                continue;
            }
        }
        // Blockquotes (> ...)
        if let Some(quote) = trimmed
            .strip_prefix("> ")
            .or_else(|| (trimmed == ">").then_some(""))
        {
            let styled = parse_inline_md(quote);
            for line_spans in wrap_spans(&styled, inner_w.saturating_sub(3).max(1)) {
                let mut spans = vec![Span::styled(" │ ", Style::default().fg(dim()))];
                spans.extend(line_spans);
                out.push(Line::from(spans));
            }
            continue;
        }
        // Bullet list (- item / * item)
        let indent = raw.chars().take_while(|&c| c == ' ').count().min(6);
        let rest_after_indent = &raw[indent..];
        if let Some(item) = rest_after_indent
            .strip_prefix("- ")
            .or_else(|| rest_after_indent.strip_prefix("* "))
        {
            let lead_spaces = " ".repeat(indent + 1);
            let cont_spaces = " ".repeat(indent + 3);
            let avail = inner_w.saturating_sub(indent + 3).max(1);
            let styled = parse_inline_md(item);
            for (li, line_spans) in wrap_spans(&styled, avail).into_iter().enumerate() {
                let mut spans = if li == 0 {
                    vec![
                        Span::raw(lead_spaces.clone()),
                        Span::styled("• ", Style::default().fg(grey())),
                    ]
                } else {
                    vec![Span::raw(cont_spaces.clone())]
                };
                spans.extend(line_spans);
                out.push(Line::from(spans));
            }
            continue;
        }
        // Normal paragraph line: parse inline **bold** / `code` BEFORE wrapping
        // so formatting that spans a line break stays styled on both lines.
        let styled = parse_inline_md(trimmed);
        for line_spans in wrap_spans(&styled, inner_w) {
            let mut spans = vec![Span::raw(" ")];
            spans.extend(line_spans);
            out.push(Line::from(spans));
        }
    }
}

/// Cells of a Markdown table row; `\|` is a literal bar.
fn table_cells(row: &str) -> Vec<String> {
    let inner = row.trim().trim_start_matches('|');
    let inner = inner
        .strip_suffix('|')
        .filter(|r| !r.ends_with('\\'))
        .unwrap_or(inner);
    let mut cells = vec![String::new()];
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'|') => {
                cells.last_mut().unwrap().push('|');
                chars.next();
            }
            '|' => cells.push(String::new()),
            c => cells.last_mut().unwrap().push(c),
        }
    }
    cells.into_iter().map(|c| c.trim().to_string()).collect()
}

/// Lay out a Markdown table: columns sized to their content, shrunk to fit
/// `inner_w` (widest first), cells wrapped inside their column.
fn render_table(rows: &[&str], inner_w: usize, out: &mut Vec<Line<'static>>) {
    let is_rule = |cells: &[String]| {
        cells
            .iter()
            .all(|c| !c.is_empty() && c.chars().all(|ch| matches!(ch, '-' | ':' | ' ')))
    };
    let parsed: Vec<Vec<String>> = rows.iter().map(|r| table_cells(r)).collect();
    let has_header = parsed.len() > 1 && is_rule(&parsed[1]);
    let body: Vec<Vec<Vec<Span<'static>>>> = parsed
        .iter()
        .filter(|cells| !is_rule(cells))
        .map(|cells| cells.iter().map(|c| parse_inline_md(c)).collect())
        .collect();
    let ncols = body.iter().map(|r| r.len()).max().unwrap_or(0);
    if ncols == 0 {
        return;
    }
    let span_w = |spans: &[Span<'static>]| {
        spans
            .iter()
            .map(|s| s.content.chars().count())
            .sum::<usize>()
    };
    // A cell is as wide as its longest line.
    let cell_w = |spans: &[Span<'static>]| {
        let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
        text.split('\n')
            .map(|l| l.chars().count())
            .max()
            .unwrap_or(0)
    };
    let mut widths = vec![1usize; ncols];
    for r in &body {
        for (i, c) in r.iter().enumerate() {
            widths[i] = widths[i].max(cell_w(c));
        }
    }
    // One leading space, " │ " between columns.
    let avail = inner_w.saturating_sub(1 + 3 * (ncols - 1));
    while widths.iter().sum::<usize>() > avail {
        let (i, &m) = widths.iter().enumerate().max_by_key(|(_, w)| **w).unwrap();
        if m <= 4 {
            break;
        }
        widths[i] -= 1;
    }
    let sep = || Span::styled(" │ ", Style::default().fg(dim()));
    for (ri, r) in body.iter().enumerate() {
        let header = has_header && ri == 0;
        let wrapped: Vec<Vec<Vec<Span<'static>>>> = (0..ncols)
            .map(|i| {
                let cell = r.get(i).cloned().unwrap_or_default();
                let cell: Vec<Span<'static>> = if header {
                    cell.into_iter()
                        .map(|s| {
                            s.patch_style(
                                Style::default().fg(bright()).add_modifier(Modifier::BOLD),
                            )
                        })
                        .collect()
                } else {
                    cell
                };
                wrap_spans(&cell, widths[i])
            })
            .collect();
        let height = wrapped.iter().map(|c| c.len()).max().unwrap_or(1);
        for k in 0..height {
            let mut spans = vec![Span::raw(" ")];
            for (i, cell) in wrapped.iter().enumerate() {
                if i > 0 {
                    spans.push(sep());
                }
                let part = cell.get(k).cloned().unwrap_or_default();
                let pw = span_w(&part);
                spans.extend(part);
                if i + 1 < ncols && pw < widths[i] {
                    spans.push(Span::raw(" ".repeat(widths[i] - pw)));
                }
            }
            out.push(Line::from(spans));
        }
        if header {
            let rule: Vec<String> = widths.iter().map(|w| "─".repeat(*w)).collect();
            out.push(Line::from(Span::styled(
                format!(" {}", rule.join("─┼─")),
                Style::default().fg(dim()),
            )));
        } else if ri + 1 < body.len() && height > 1 {
            // Rows that wrap get a gap so they stay apart.
            out.push(Line::raw(""));
        }
    }
}

/// Word-wrap styled `Span`s to `max_w` display columns, preserving each span's style.
/// A `\n` in a span always starts a new line.
fn wrap_spans(spans: &[Span<'static>], max_w: usize) -> Vec<Vec<Span<'static>>> {
    if max_w == 0 {
        return vec![Vec::new()];
    }
    let mut lines: Vec<Vec<Span<'static>>> = Vec::new();
    let mut cur_line: Vec<Span<'static>> = Vec::new();
    let mut cur_w = 0usize;

    let push_styled = |line: &mut Vec<Span<'static>>, style: Style, piece: &str| {
        if piece.is_empty() {
            return;
        }
        if let Some(last) = line.last_mut() {
            if last.style == style {
                last.content.to_mut().push_str(piece);
                return;
            }
        }
        line.push(Span::styled(piece.to_string(), style));
    };

    for sp in spans {
        let style = sp.style;
        for word in sp.content.split_inclusive([' ', '\n']) {
            let (word, ends_line) = match word.strip_suffix('\n') {
                Some(w) => (w, true),
                None => (word, false),
            };
            let ww = word.chars().count();
            if cur_w > 0 && cur_w + ww > max_w {
                lines.push(std::mem::take(&mut cur_line));
                cur_w = 0;
            }
            if ww > max_w {
                let mut chunk = String::new();
                for ch in word.chars() {
                    if cur_w >= max_w {
                        push_styled(&mut cur_line, style, &chunk);
                        chunk.clear();
                        lines.push(std::mem::take(&mut cur_line));
                        cur_w = 0;
                    }
                    chunk.push(ch);
                    cur_w += 1;
                }
                push_styled(&mut cur_line, style, &chunk);
            } else {
                let trimmed_lead = if cur_w == 0 {
                    word.trim_start_matches(' ')
                } else {
                    word
                };
                let tw = trimmed_lead.chars().count();
                push_styled(&mut cur_line, style, trimmed_lead);
                cur_w += tw;
            }
            if ends_line {
                lines.push(std::mem::take(&mut cur_line));
                cur_w = 0;
            }
        }
    }
    if !cur_line.is_empty() || lines.is_empty() {
        lines.push(cur_line);
    }
    lines
}

/// Length of the `<br>`, `<br/>` or `<br />` that `chars` starts with, if any.
fn br_len(chars: &[char]) -> Option<usize> {
    let end = chars.iter().position(|&c| c == '>')?;
    let tag: String = chars[..end].iter().collect::<String>().to_lowercase();
    let name = tag.strip_suffix('/').unwrap_or(&tag).trim_end();
    (name == "<br").then_some(end + 1)
}

/// Parse inline `**bold**`, `*italic*`, `` `code` ``, and nested `` **`bold code`** `` into styled `Span`s.
/// `<br>` outside code becomes a `\n`, which `wrap_spans` and `wrap_text` turn into a new line.
fn parse_inline_md(s: &str) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    let mut bold = false;
    let mut italic = false;
    let mut buf = String::new();

    let style_for = |is_bold: bool, is_italic: bool, is_code: bool| -> Style {
        let mut st = if is_code {
            Style::default().fg(accent())
        } else if is_bold {
            Style::default().fg(bright())
        } else {
            Style::default().fg(text())
        };
        if is_bold {
            st = st.add_modifier(Modifier::BOLD);
        }
        if is_italic {
            st = st.add_modifier(Modifier::ITALIC);
        }
        st
    };

    let flush = |buf: &mut String, spans: &mut Vec<Span<'static>>, st: Style| {
        if !buf.is_empty() {
            spans.push(Span::styled(std::mem::take(buf), st));
        }
    };

    while i < chars.len() {
        // Inline code: one or more backticks (`code` or ``code``)
        if chars[i] == '`' {
            let ticks = chars[i..].iter().take_while(|&&c| c == '`').count();
            let mut j = i + ticks;
            let mut found = None;
            while j + ticks <= chars.len() {
                if chars[j..j + ticks].iter().all(|&c| c == '`')
                    && (j + ticks == chars.len() || chars[j + ticks] != '`')
                {
                    found = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(end) = found {
                flush(&mut buf, &mut spans, style_for(bold, italic, false));
                let code: String = chars[i + ticks..end].iter().collect();
                let code = code.trim();
                if !code.is_empty() {
                    spans.push(Span::styled(
                        code.to_string(),
                        style_for(bold, italic, true),
                    ));
                }
                i = end + ticks;
                continue;
            }
        }
        if let Some(len) = (chars[i] == '<').then(|| br_len(&chars[i..])).flatten() {
            buf.truncate(buf.trim_end_matches(' ').len());
            buf.push('\n');
            i += len;
            while chars.get(i) == Some(&' ') {
                i += 1;
            }
            continue;
        }
        // Bold toggle: ** (only open if a closing ** exists later on the line)
        if i + 1 < chars.len() && chars[i] == '*' && chars[i + 1] == '*' {
            if bold {
                flush(&mut buf, &mut spans, style_for(true, italic, false));
                bold = false;
                i += 2;
                continue;
            } else if (i + 2..chars.len().saturating_sub(1))
                .any(|j| chars[j] == '*' && chars[j + 1] == '*')
            {
                flush(&mut buf, &mut spans, style_for(false, italic, false));
                bold = true;
                i += 2;
                continue;
            }
        }
        // Italic toggle: single * (not surrounded by spaces, so `a * b` stays literal)
        if chars[i] == '*' && (i + 1 >= chars.len() || chars[i + 1] != '*') {
            if italic && i > 0 && !chars[i - 1].is_whitespace() {
                flush(&mut buf, &mut spans, style_for(bold, true, false));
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
                    flush(&mut buf, &mut spans, style_for(bold, false, false));
                    italic = true;
                    i += 1;
                    continue;
                }
            }
        }
        buf.push(chars[i]);
        i += 1;
    }
    flush(&mut buf, &mut spans, style_for(bold, italic, false));
    spans
}

/// Simple word-aware line wrapper for the RHS conversation pane.
fn wrap_text(s: &str, max_w: usize) -> Vec<String> {
    if max_w == 0 {
        return vec![String::new()];
    }
    let mut out = Vec::new();
    for raw in s.lines() {
        if raw.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut cur = String::new();
        let mut cur_w = 0usize;
        for word in raw.split_inclusive(' ') {
            let ww = word.chars().count();
            if cur_w > 0 && cur_w + ww > max_w {
                out.push(cur.trim_end().to_string());
                cur = String::new();
                cur_w = 0;
            }
            if ww > max_w {
                for ch in word.chars() {
                    if cur_w >= max_w {
                        out.push(std::mem::take(&mut cur));
                        cur_w = 0;
                    }
                    cur.push(ch);
                    cur_w += 1;
                }
            } else {
                cur.push_str(word);
                cur_w += ww;
            }
        }
        if !cur.is_empty() {
            out.push(cur.trim_end().to_string());
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// What the agent is doing in its latest turn, for the working line:
/// the tool call still waiting for its result ("Running: cargo test"), or
/// "Thinking…" between calls, with the number of steps (tool calls) the
/// turn has taken. A turn starts at the latest message the user typed.
/// None when the turn has made no tool calls yet.
pub fn current_activity(msgs: &[crate::history::Msg]) -> Option<String> {
    use crate::history::{Block, Role};
    let start = msgs
        .iter()
        .rposition(|m| {
            m.role == Role::User
                && m.blocks
                    .iter()
                    .any(|b| matches!(b, Block::Text(t) if !t.trim().is_empty()))
        })
        .map(|i| i + 1)
        .unwrap_or(0);
    let mut steps = 0usize;
    let mut open: Vec<&crate::history::Tool> = Vec::new();
    let mut open_ids: Vec<&str> = Vec::new();
    for m in &msgs[start..] {
        for b in &m.blocks {
            match b {
                Block::Call { id, tool } => {
                    steps += 1;
                    open.push(tool);
                    open_ids.push(id);
                }
                Block::Result { id, .. } => {
                    if let Some(p) = open_ids.iter().position(|o| o == id) {
                        open.remove(p);
                        open_ids.remove(p);
                    }
                }
                Block::Text(_) => {}
            }
        }
    }
    if steps == 0 {
        return None;
    }
    let now = match open.last() {
        Some(t) => {
            let more = if open.len() > 1 {
                format!(" (+{} more)", open.len() - 1)
            } else {
                String::new()
            };
            format!("{}{more}", describe_tool(t))
        }
        None => "Thinking…".to_string(),
    };
    // Long commands are shortened so the step count stays on screen.
    const MAX: usize = 70;
    let now = if now.chars().count() > MAX {
        format!("{}…", now.chars().take(MAX - 1).collect::<String>())
    } else {
        now
    };
    let plural = if steps == 1 { "" } else { "s" };
    Some(format!("{now} · {steps} step{plural}"))
}

/// One line saying what a tool call does, e.g. "Reading src/app.rs".
/// Commands the agent started in the background that have not reported
/// back yet, oldest first. Claude Code answers such a call with "Command
/// running in background with ID: <id>", and later sends a
/// <task-notification> naming the id when it ends.
pub fn background_commands(msgs: &[crate::history::Msg]) -> Vec<String> {
    use crate::history::{Block, Tool};
    const MARK: &str = "running in background with ID: ";
    let mut calls: Vec<(&str, &str)> = Vec::new();
    let mut running: Vec<(String, String)> = Vec::new();
    for m in msgs {
        for b in &m.blocks {
            match b {
                Block::Call {
                    id,
                    tool: Tool::Shell { command },
                } => calls.push((id, command)),
                Block::Result { id, output, .. } => {
                    let Some(at) = output.find(MARK) else {
                        continue;
                    };
                    let bg: String = output[at + MARK.len()..]
                        .chars()
                        .take_while(|c| c.is_alphanumeric())
                        .collect();
                    if let Some((_, cmd)) = calls.iter().find(|(c, _)| c == id) {
                        let first = cmd
                            .lines()
                            .find(|l| !l.trim().is_empty())
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        running.push((bg, first));
                    }
                }
                Block::Text(t) if t.contains("task-notification") => {
                    running.retain(|(bg, _)| !t.contains(bg.as_str()))
                }
                _ => {}
            }
        }
    }
    running.into_iter().map(|(_, c)| c).collect()
}

fn describe_tool(t: &crate::history::Tool) -> String {
    use crate::history::Tool;
    let first_line = |s: &str| {
        s.lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let arg = |args: &serde_json::Value, keys: &[&str]| {
        keys.iter()
            .find_map(|k| args.get(*k).and_then(|v| v.as_str()).map(first_line))
            .unwrap_or_default()
    };
    match t {
        Tool::Shell { command } => format!("Running: {}", first_line(command)),
        Tool::Read { path, .. } => {
            format!("Reading {}", crate::app::tilde(std::path::Path::new(path)))
        }
        Tool::Write { path, .. } => {
            format!("Writing {}", crate::app::tilde(std::path::Path::new(path)))
        }
        Tool::Edit { path, .. } => {
            format!("Editing {}", crate::app::tilde(std::path::Path::new(path)))
        }
        Tool::Other { name, args } => match name.as_str() {
            "WebSearch" => format!("Searching the web: {}", arg(args, &["query"])),
            "WebFetch" => format!("Fetching {}", arg(args, &["url"])),
            "Agent" | "Task" => format!(
                "Running a subagent: {}",
                arg(args, &["description", "prompt"])
            ),
            "Grep" | "Glob" => format!("Searching files: {}", arg(args, &["pattern"])),
            "ToolSearch" => "Loading tools".to_string(),
            "TodoWrite" => "Updating its to-do list".to_string(),
            "AskUserQuestion" => "Asking you a question".to_string(),
            _ => {
                let a = arg(
                    args,
                    &[
                        "description",
                        "command",
                        "query",
                        "path",
                        "file_path",
                        "url",
                    ],
                );
                if a.is_empty() {
                    format!("Using {name}")
                } else {
                    format!("Using {name}: {a}")
                }
            }
        },
    }
}

/// Format a `Vec<history::Msg>` into structured preview items for the RHS viewer.
/// Shows user prompts and assistant text (hiding tool calls and command
/// outputs), uniformly across Claude Code, Codex, and pi.
pub fn format_conversation(msgs: &[crate::history::Msg]) -> Vec<PreviewLine> {
    use crate::history::{Block, Role};

    // User prompts, every assistant message with text, and questions the
    // agent asked (AskUserQuestion) with the user's answers. Tool calls and
    // their output stay hidden.
    let mut turns: Vec<PreviewLine> = Vec::new();
    let mut asks: std::collections::HashSet<String> = std::collections::HashSet::new();

    for m in msgs {
        match m.role {
            Role::User => {
                for b in &m.blocks {
                    if let Block::Result { id, output, .. } = b {
                        if asks.remove(id) {
                            turns.push(PreviewLine {
                                kind: PreviewKind::UserText,
                                text: format_answers(output),
                            });
                        }
                    }
                }
                // Text blocks, split where a compaction marker sits (merged
                // user messages can put it between two prompts).
                let mut parts: Vec<&str> = Vec::new();
                let flush = |parts: &mut Vec<&str>, turns: &mut Vec<PreviewLine>| {
                    if !parts.is_empty() {
                        turns.push(PreviewLine {
                            kind: PreviewKind::UserText,
                            text: parts.join("\n\n"),
                        });
                        parts.clear();
                    }
                };
                for b in &m.blocks {
                    let Block::Text(t) = b else { continue };
                    let t = t.trim();
                    if t == crate::history::COMPACTED {
                        flush(&mut parts, &mut turns);
                        turns.push(PreviewLine {
                            kind: PreviewKind::Muted,
                            text:
                                "── conversation compacted; the agent continues from a summary ──"
                                    .into(),
                        });
                    } else if !t.is_empty() {
                        parts.push(t);
                    }
                }
                flush(&mut parts, &mut turns);
            }
            Role::Assistant => {
                // Every assistant message with text is kept, so progress
                // notes written during a long turn stay in the thread
                // instead of each one replacing the last.
                let mut parts: Vec<&str> = Vec::new();
                for b in &m.blocks {
                    match b {
                        Block::Text(t) if !t.trim().is_empty() => parts.push(t.trim()),
                        Block::Call {
                            id,
                            tool: crate::history::Tool::Other { name, args },
                        } if name == "AskUserQuestion" => {
                            if !parts.is_empty() {
                                turns.push(PreviewLine {
                                    kind: PreviewKind::AssistantText,
                                    text: parts.join("\n\n"),
                                });
                                parts.clear();
                            }
                            turns.push(PreviewLine {
                                kind: PreviewKind::AssistantText,
                                text: format_questions(args),
                            });
                            asks.insert(id.clone());
                        }
                        _ => {}
                    }
                }
                if !parts.is_empty() {
                    turns.push(PreviewLine {
                        kind: PreviewKind::AssistantText,
                        text: parts.join("\n\n"),
                    });
                }
            }
        }
    }

    let mut out = Vec::new();
    let start = turns.len().saturating_sub(120);
    if start > 0 {
        out.push(PreviewLine {
            kind: PreviewKind::Muted,
            text: format!("… {start} earlier turns …"),
        });
    }
    out.extend(turns.into_iter().skip(start));
    out
}

/// An AskUserQuestion call as thread text: each question and its options.
fn format_questions(args: &serde_json::Value) -> String {
    let mut out = Vec::new();
    for q in args
        .get("questions")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        let mut block = vec![q
            .get("question")
            .and_then(|v| v.as_str())
            .unwrap_or("Question")
            .to_string()];
        for (i, o) in q
            .get("options")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .enumerate()
        {
            block.push(format!(
                "{}. {}",
                i + 1,
                o.get("label").and_then(|v| v.as_str()).unwrap_or("")
            ));
        }
        out.push(block.join("\n"));
    }
    if out.is_empty() {
        "Asked a question".into()
    } else {
        out.join("\n\n")
    }
}

/// The user's answers from an AskUserQuestion result
/// (`... "question"="answer", "question"="answer". ...`).
pub(crate) fn format_answers(output: &str) -> String {
    let mut pairs = Vec::new();
    let mut rest = output;
    while let Some(i) = rest.find("\"=\"") {
        let q = rest[..i].rsplit('"').next().unwrap_or("").to_string();
        let after = &rest[i + 3..];
        let Some(j) = after.find('"') else { break };
        pairs.push((q, after[..j].to_string()));
        rest = &after[j + 1..];
    }
    match pairs.len() {
        0 => output.trim().to_string(),
        1 => pairs.remove(0).1,
        _ => pairs
            .into_iter()
            .map(|(q, a)| format!("{q} → {a}"))
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pl(kind: PreviewKind, text: &str) -> PreviewLine {
        PreviewLine {
            kind,
            text: text.into(),
        }
    }

    #[test]
    fn add_pane_reply_appends_when_transcript_lacks_reply() {
        let mut lines = vec![
            pl(PreviewKind::UserText, "how do i  delete\na task"),
            pl(PreviewKind::Muted, "Bash: orchestra task --help"),
        ];
        assert!(add_pane_reply(
            &mut lines,
            "how do i delete a task",
            "Select its card and press d."
        ));
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[2].kind, PreviewKind::Muted);
        assert_eq!(lines[3].kind, PreviewKind::AssistantText);
        assert_eq!(lines[3].text, "Select its card and press d.");
    }

    #[test]
    fn add_pane_reply_skips_when_transcript_has_reply() {
        let mut lines = vec![
            pl(PreviewKind::UserText, "how do i delete a task"),
            pl(PreviewKind::AssistantText, "Press d."),
        ];
        assert!(!add_pane_reply(
            &mut lines,
            "how do i delete a task",
            "Press d."
        ));
        assert_eq!(lines.len(), 2);
    }

    #[test]
    fn add_pane_reply_skips_on_prompt_mismatch() {
        let mut lines = vec![pl(PreviewKind::UserText, "how do i delete a task")];
        assert!(!add_pane_reply(&mut lines, "what is the weather", "Sunny."));
        assert_eq!(lines.len(), 1);
    }

    #[test]
    fn add_pane_reply_skips_on_empty_prompt() {
        let mut lines = vec![pl(PreviewKind::UserText, "how do i delete a task")];
        assert!(!add_pane_reply(&mut lines, "  ", "Sunny."));
        let mut lines = vec![pl(PreviewKind::UserText, "")];
        assert!(!add_pane_reply(
            &mut lines,
            "how do i delete a task",
            "Sunny."
        ));
        assert_eq!(lines.len(), 1);
    }

    #[test]
    fn questions_and_answers_show_in_the_thread() {
        use crate::history::{Block, Msg, Role, Tool};
        let args = serde_json::json!({"questions": [{"question": "Which color?", "options": [{"label": "Red"}, {"label": "Blue"}]}]});
        let msgs = vec![
            Msg { role: Role::User, blocks: vec![Block::Text("ask me".into())] },
            Msg { role: Role::Assistant, blocks: vec![
                Block::Text("Here is a question.".into()),
                Block::Call { id: "t1".into(), tool: Tool::Other { name: "AskUserQuestion".into(), args } },
            ] },
            Msg { role: Role::User, blocks: vec![Block::Result { id: "t1".into(), output: "User has answered your questions: \"Which color?\"=\"Blue\". You can now continue.".into(), is_error: false }] },
            Msg { role: Role::Assistant, blocks: vec![Block::Text("Blue it is.".into())] },
        ];
        let texts: Vec<String> = format_conversation(&msgs)
            .into_iter()
            .map(|l| l.text)
            .collect();
        assert_eq!(
            texts,
            vec![
                "ask me",
                "Here is a question.",
                "Which color?\n1. Red\n2. Blue",
                "Blue",
                "Blue it is."
            ]
        );
    }

    #[test]
    fn two_answers_show_with_their_questions() {
        let out = format_answers(
            "User has answered your questions: \"A?\"=\"x\", \"B?\"=\"y\". You can now continue.",
        );
        assert_eq!(out, "A? → x\nB? → y");
    }

    #[test]
    fn background_commands_are_named_until_they_report() {
        use crate::history::{Block, Msg, Role, Tool};
        let call = |id: &str, c: &str| Block::Call {
            id: id.into(),
            tool: Tool::Shell { command: c.into() },
        };
        let bg = |id: &str, b: &str| Block::Result {
            id: id.into(),
            output: format!(
                "Command running in background with ID: {b}. Output is being written to: /tmp/x"
            ),
            is_error: false,
        };
        let mut msgs = vec![
            Msg {
                role: Role::Assistant,
                blocks: vec![
                    call("1", "until done; do sleep 30; done\necho ok"),
                    call("2", "cargo watch"),
                ],
            },
            Msg {
                role: Role::User,
                blocks: vec![bg("1", "b8gzyx86b"), bg("2", "q1")],
            },
        ];
        assert_eq!(
            background_commands(&msgs),
            vec!["until done; do sleep 30; done", "cargo watch"]
        );
        msgs.push(Msg {
            role: Role::User,
            blocks: vec![Block::Text(
                "<task-notification><task-id>b8gzyx86b</task-id><status>completed</status>".into(),
            )],
        });
        assert_eq!(background_commands(&msgs), vec!["cargo watch"]);
    }

    #[test]
    fn progress_notes_in_one_turn_are_all_kept() {
        use crate::history::{Block, Msg, Role, Tool};
        let call = |id: &str| Block::Call {
            id: id.into(),
            tool: Tool::Shell {
                command: "ls".into(),
            },
        };
        let res = |id: &str| Block::Result {
            id: id.into(),
            output: "x".into(),
            is_error: false,
        };
        let msgs = vec![
            Msg {
                role: Role::User,
                blocks: vec![Block::Text("q".into())],
            },
            Msg {
                role: Role::Assistant,
                blocks: vec![Block::Text("Checking A.".into()), call("1")],
            },
            Msg {
                role: Role::User,
                blocks: vec![res("1")],
            },
            Msg {
                role: Role::Assistant,
                blocks: vec![Block::Text("Checking B.".into()), call("2")],
            },
            Msg {
                role: Role::User,
                blocks: vec![res("2")],
            },
            Msg {
                role: Role::Assistant,
                blocks: vec![Block::Text("Done.".into())],
            },
        ];
        let texts: Vec<String> = format_conversation(&msgs)
            .into_iter()
            .map(|l| l.text)
            .collect();
        assert_eq!(texts, vec!["q", "Checking A.", "Checking B.", "Done."]);
    }

    #[test]
    fn mid_turn_message_keeps_text_before_it() {
        use crate::history::{Block, Msg, Role};
        let msgs = vec![
            Msg {
                role: Role::User,
                blocks: vec![Block::Text("q".into())],
            },
            Msg {
                role: Role::Assistant,
                blocks: vec![Block::Text("before".into())],
            },
            Msg {
                role: Role::User,
                blocks: vec![Block::Text("interject".into())],
            },
            Msg {
                role: Role::Assistant,
                blocks: vec![Block::Text("after".into())],
            },
        ];
        let texts: Vec<String> = format_conversation(&msgs)
            .into_iter()
            .map(|l| l.text)
            .collect();
        assert_eq!(texts, vec!["q", "before", "interject", "after"]);
    }

    #[test]
    fn activity_names_the_current_step() {
        use crate::history::{Block, Msg, Role, Tool};
        let user = |t: &str| Msg {
            role: Role::User,
            blocks: vec![Block::Text(t.into())],
        };
        let call = |id: &str, tool: Tool| Msg {
            role: Role::Assistant,
            blocks: vec![Block::Call {
                id: id.into(),
                tool,
            }],
        };
        let result = |id: &str| Msg {
            role: Role::User,
            blocks: vec![Block::Result {
                id: id.into(),
                output: "ok".into(),
                is_error: false,
            }],
        };
        let mut msgs = vec![
            user("old"),
            call(
                "0",
                Tool::Shell {
                    command: "x".into(),
                },
            ),
            result("0"),
            user("go"),
        ];
        assert_eq!(
            current_activity(&msgs),
            None,
            "no steps in the new turn yet"
        );
        msgs.push(call(
            "1",
            Tool::Read {
                path: "/tmp/a.rs".into(),
                offset: None,
                limit: None,
            },
        ));
        assert_eq!(
            current_activity(&msgs).as_deref(),
            Some("Reading /tmp/a.rs · 1 step")
        );
        msgs.push(result("1"));
        assert_eq!(
            current_activity(&msgs).as_deref(),
            Some("Thinking… · 1 step")
        );
        msgs.push(call(
            "2",
            Tool::Shell {
                command: "cargo test\n--release".into(),
            },
        ));
        msgs.push(call(
            "3",
            Tool::Other {
                name: "WebSearch".into(),
                args: serde_json::json!({"query": "tpu"}),
            },
        ));
        assert_eq!(
            current_activity(&msgs).as_deref(),
            Some("Searching the web: tpu (+1 more) · 3 steps")
        );
        msgs.push(call(
            "4",
            Tool::Shell {
                command: "x".repeat(200),
            },
        ));
        let a = current_activity(&msgs).unwrap();
        assert!(a.ends_with("… · 4 steps"), "{a}");
        assert!(a.chars().count() < 90, "{a}");
    }

    #[test]
    fn working_line_shows_the_activity_and_thread_hides_it() {
        let mut vm = sample_vm();
        let p = vm.preview.as_mut().unwrap();
        p.status = Status::Working;
        p.status_label = Some("Working…".into());
        p.lines.insert(
            0,
            PreviewLine {
                kind: PreviewKind::Activity,
                text: "Running: cargo test · 4 steps".into(),
            },
        );
        let area = Rect::new(0, 0, 160, 40);
        let mut buf = Buffer::empty(area);
        render(&mut buf, area, &vm);
        let text = screen(&buf, area);
        assert_eq!(
            text.matches("Running: cargo test · 4 steps").count(),
            1,
            "{text}"
        );
        assert!(!text.contains("Working…"), "{text}");

        vm.preview.as_mut().unwrap().status = Status::Ready;
        vm.preview.as_mut().unwrap().status_label = None;
        let mut buf = Buffer::empty(area);
        render(&mut buf, area, &vm);
        assert!(
            !screen(&buf, area).contains("Running: cargo test"),
            "idle: no activity line"
        );
    }

    pub(crate) fn sample_vm() -> KanbanViewModel {
        let mk = |p: &crate::phases::Phase, cards: Vec<TaskCard>| Column {
            key: p.key.clone(),
            label: p.label.clone(),
            default_model: "pi · gemini-4-neon".into(),
            model_pick: p.key != "done",
            cards,
            empty_hint: None,
        };
        KanbanViewModel {
            repo_label: "~/orchestra".into(),
            new_build: false,
            qq_count: 2,
            projects: vec!["default".into(), "gpu-manager".into()],
            active_project: Some("default".into()),
            columns: crate::phases::Phases::seed()
                .all()
                .iter()
                .map(|p| {
                    let cards = if p.key == "plan" {
                        vec![TaskCard {
                            title: "Fix auth race".into(),
                            status: Status::Working,
                            model: "pi · gemini-4-neon".into(),
                            workers: vec![("implementer".into(), Status::Working)],
                            project: "default".into(),
                            age: "2m".into(),
                            remote: false,
                            parent: Some("Open tickets".into()),
                            subtasks: 0,
                            autopilot: true,
                            own_model: false,
                            stuck: None,
                            asks: Vec::new(),
                            errors: Vec::new(),
                            note: None,
                        }]
                    } else {
                        Vec::new()
                    };
                    mk(p, cards)
                })
                .collect(),
            hidden_chips: Vec::new(),
            show_hidden: false,
            selected_phase: "plan".into(),
            selected_index: 0,
            col_scroll: HashMap::new(),
            follow_selection: true,
            rhs_pct: 40,
            rhs_hidden: false,
            dragging_divider: false,
            preview: Some(TaskPreview {
                menu: None,
                title: "Fix auth race".into(),
                meta: "default · Plan · pi (gemini-4-neon)".into(),
                status: Status::Working,
                status_label: Some("Working…".into()),
                tick: 0,
                lines: vec![
                    PreviewLine { kind: PreviewKind::UserText, text: "Fix the race condition".into() },
                    PreviewLine { kind: PreviewKind::AssistantText, text: "## Plan\n- Fix **mutex** in `auth.rs`".into() },
                ],
                agents: vec![
                    AgentChip { label: "orchestrator".into(), status: Status::Working },
                    AgentChip { label: "implementer".into(), status: Status::Ready },
                ],
                agent_sel: 0,
                doc_tabs: vec![
                    RhsTab { label: "plan".into(), status: Some(Status::Working), exists: true },
                    RhsTab { label: "implementation".into(), status: Some(Status::Ready), exists: false },
                    RhsTab { label: "testing".into(), status: None, exists: false },
                    RhsTab { label: "review".into(), status: None, exists: false },
                ],
                doc_sel: 0,
                doc_open: false,
                doc: Some(DocView {
                    name: "plan.md".into(),
                    path: "~/.orchestra/tasks/t1/plan.md".into(),
                    text: Some("# Plan: Fix auth race\n\n| Option | Why |\n|---|---|\n| mutex | simple |\n| channel | no shared state |\n\n```\n[a] ---> [b] ---> [c] ---> [d] ---> [e] ---> [f] ---> [g] ---> [h]\n```".into()),
                    missing: "plan.md is written in the Plan phase".into(),
                }),
                reply_to: "orchestrator".into(),
                autopilot: Some(false),
                background: None,
                queued_editable: false,
            }),
            preview_scroll: 0,
            rhs_focused: false,
            focus: false,
            doc_scroll: 0,
            doc_focused: false,
            rhs_input: String::new(),
            rhs_cursor: 0,
            overlay: None,
            input: String::new(),
            cursor: 0,
            placeholder: "describe a new task".into(),
            footer: "hints".into(),
        }
    }

    #[test]
    fn renders_board_divider_and_rhs_with_hit_rects() {
        let vm = sample_vm();
        let area = Rect::new(0, 0, 120, 30);
        let mut buf = Buffer::empty(area);
        let layout = render(&mut buf, area, &vm);
        assert!(layout.divider_x.is_some());
        assert_eq!(layout.project_tabs.len(), 3);
        assert_eq!(layout.cards.len(), 1);
        assert_eq!(layout.cards[0].1, "plan");
        assert_eq!(layout.cards[0].2, 0);
        assert!(layout.rhs_area.width >= 20);
    }

    #[test]
    fn working_spinner_is_not_bold() {
        // sample_vm's preview is Working at tick 0: frame "⠋".
        let vm = sample_vm();
        let area = Rect::new(0, 0, 120, 30);
        let mut buf = Buffer::empty(area);
        render(&mut buf, area, &vm);
        let cell = (0..area.height)
            .flat_map(|y| (0..area.width).map(move |x| (x, y)))
            .map(|(x, y)| buf[(x, y)].clone())
            .find(|c| c.symbol() == "⠋")
            .expect("spinner drawn");
        assert_eq!(cell.fg, crate::agent_view::yellow());
        assert!(!cell.modifier.contains(Modifier::BOLD));
    }

    fn render_vm(vm: &KanbanViewModel, w: u16) -> (String, KanbanLayout) {
        let area = Rect::new(0, 0, w, 30);
        let mut buf = Buffer::empty(area);
        let layout = render(&mut buf, area, vm);
        let text = (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        (text, layout)
    }

    #[test]
    fn column_model_line_is_a_hit_target() {
        let mut vm = sample_vm();
        vm.columns.insert(
            0,
            Column {
                key: crate::phases::ORCHESTRATE_KEY.into(),
                label: "Orchestrate".into(),
                default_model: "project leads".into(),
                model_pick: false,
                cards: Vec::new(),
                empty_hint: None,
            },
        );
        vm.show_hidden = true;
        let (text, layout) = render_vm(&vm, 200);
        assert!(text.contains("pi · gemini-… ▾"), "{text}");
        assert!(!text.contains("project leads ▾"), "{text}");
        let keys: Vec<&str> = layout
            .column_models
            .iter()
            .map(|(_, k)| k.as_str())
            .collect();
        assert!(keys.contains(&"plan"), "{keys:?}");
        assert!(!keys.contains(&crate::phases::ORCHESTRATE_KEY), "{keys:?}");
        assert!(!keys.contains(&"done"), "{keys:?}");
        let plan = layout
            .column_models
            .iter()
            .find(|(_, k)| k == "plan")
            .unwrap()
            .0;
        assert_eq!(plan.height, 1);
    }

    #[test]
    fn hidden_chip_is_drawn_and_hit() {
        let mut vm = sample_vm();
        vm.hidden_chips = vec![("Done".into(), 12)];
        let (text, layout) = render_vm(&vm, 160);
        assert!(text.contains("Done 12 ▸"), "{text}");
        let chip = layout.hidden_chip.unwrap();
        assert_eq!(chip.y, 1);
        assert!(chip.right() <= 160 && chip.x > 100, "{chip:?}");
        vm.show_hidden = true;
        assert!(render_vm(&vm, 160).0.contains("Done 12 ◂"));
        vm.hidden_chips.clear();
        assert!(render_vm(&vm, 160).1.hidden_chip.is_none());
    }

    #[test]
    fn empty_hint_shows() {
        let mut vm = sample_vm();
        vm.columns[0].empty_hint = Some("type below to start".into());
        vm.rhs_hidden = true;
        let (text, _) = render_vm(&vm, 200);
        assert!(text.contains("type below to start"), "{text}");
    }

    #[test]
    fn card_note_replaces_meta_line() {
        let mut vm = sample_vm();
        vm.columns[1].cards[0].note = Some("opus · 3 running · 1 need you".into());
        vm.rhs_hidden = true;
        let (text, _) = render_vm(&vm, 300);
        assert!(text.contains("opus · 3 running · 1 need you"), "{text}");
        assert!(!text.contains("implementer"), "{text}");
        // A narrow column wraps the note instead of cutting it.
        vm.columns[1].cards[0].note = Some("1 need you · 3 running".into());
        let (text, _) = render_vm(&vm, 6 * 20 + 5);
        assert!(
            text.contains("1 need you") && text.contains("3 running"),
            "{text}"
        );
    }

    #[test]
    fn card_shows_worker_roles() {
        let mut vm = sample_vm();
        vm.columns[1].cards[0].model = "pi".into();
        let area = Rect::new(0, 0, 400, 30);
        let mut buf = Buffer::empty(area);
        render(&mut buf, area, &vm);
        let text: String = (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("· ● implementer"), "{text}");
    }

    #[test]
    fn a_card_with_a_remote_agent_has_a_cloud() {
        let area = Rect::new(0, 0, 400, 30);
        let text = |vm: &KanbanViewModel| {
            let mut buf = Buffer::empty(area);
            render(&mut buf, area, vm);
            screen(&buf, area)
        };
        let mut vm = sample_vm();
        assert!(!text(&vm).contains('☁'));
        vm.columns[1].cards[0].remote = true;
        assert!(text(&vm).contains("☁ 2m"), "{}", text(&vm));
    }

    #[test]
    fn wrap_text_handles_long_words_and_lines() {
        let lines = wrap_text("hello world foo bar", 10);
        assert_eq!(lines, vec!["hello", "world foo", "bar"]);
    }

    #[test]
    fn queued_messages_sit_below_the_working_line() {
        let mut vm = sample_vm();
        let prev = vm.preview.as_mut().unwrap();
        prev.status = Status::Working;
        prev.lines.push(PreviewLine {
            kind: PreviewKind::Queued,
            text: "also check the tests".into(),
        });
        let area = Rect::new(0, 0, 160, 40);
        let mut buf = Buffer::empty(area);
        let _ = render(&mut buf, area, &vm);
        let rows: Vec<String> = (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect();
        let find = |needle: &str| {
            rows.iter()
                .position(|r| r.contains(needle))
                .unwrap_or_else(|| panic!("missing {needle:?}"))
        };
        assert!(find("Working…") < find("also check the tests"));
        assert!(find("also check the tests") < find("Queued · ↑ to edit · esc to send now"));
        assert!(!rows
            .iter()
            .any(|r| r.contains("taken in at the agent's next step")));
    }

    #[test]
    fn reply_placeholder_offers_queue_edit() {
        let mut vm = sample_vm();
        vm.rhs_focused = true;
        vm.rhs_input = String::new();
        vm.preview.as_mut().unwrap().queued_editable = true;
        let area = Rect::new(0, 0, 160, 40);
        let mut buf = Buffer::empty(area);
        let _ = render(&mut buf, area, &vm);
        let text: String = (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Press up to edit queued messages"), "{text}");
    }

    #[test]
    fn waiting_task_shows_its_menu_in_the_preview() {
        let mut vm = sample_vm();
        let prev = vm.preview.as_mut().unwrap();
        prev.status = Status::Waiting;
        prev.status_label = Some("Needs input: press a number to choose".into());
        prev.menu = Some(vec![
            "How should a spawned task get context?".into(),
            "❯ 1. Prompt + parent link (Recommended)".into(),
            "  2. Link only".into(),
            "Enter to select · Esc to cancel".into(),
        ]);
        let area = Rect::new(0, 0, 160, 40);
        let mut buf = Buffer::empty(area);
        let _ = render(&mut buf, area, &vm);
        let screen: String = (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
                    + "\n"
            })
            .collect();
        for want in [
            "Needs input: press a number",
            "How should a spawned task",
            "❯ 1. Prompt + parent link",
            "2. Link only",
        ] {
            assert!(screen.contains(want), "missing {want:?} in:\n{screen}");
        }
    }

    #[test]
    fn a_ready_session_shows_its_label() {
        // The chat panel: what is right of the last column separator.
        let panel = |label: Option<&str>| -> Vec<String> {
            let mut vm = sample_vm();
            let prev = vm.preview.as_mut().unwrap();
            prev.status = Status::Ready;
            prev.status_label = label.map(String::from);
            let area = Rect::new(0, 0, 100, 40);
            let mut buf = Buffer::empty(area);
            let _ = render(&mut buf, area, &vm);
            screen(&buf, area)
                .lines()
                .map(|l| l.rsplit('│').next().unwrap_or(l).trim_end().to_string())
                .collect()
        };
        let label = format!("Firstword {}lastword", "made again ".repeat(12));
        assert_eq!(label.len(), 150);
        let shown = panel(Some(&label));
        let first = shown.iter().position(|l| l.starts_with(" ∙ Firstword"));
        let last = shown.iter().position(|l| l.contains("lastword"));
        assert!(first.is_some() && first < last, "{}", shown.join("\n"));
        let plain = panel(None);
        assert!(
            !plain.iter().any(|l| l.starts_with(" ∙ ")),
            "{}",
            plain.join("\n")
        );
    }

    #[test]
    fn stopped_task_says_how_to_restart_and_shows_sending_replies() {
        let mut vm = sample_vm();
        let prev = vm.preview.as_mut().unwrap();
        prev.status = Status::Stopped;
        let label =
            "Stopped Dec 2 at 10:40 by /suspend after 30 idle minutes · reply or Enter restarts it";
        prev.status_label = Some(label.into());
        prev.lines.push(PreviewLine {
            kind: PreviewKind::Queued,
            text: "drop doc".into(),
        });
        let area = Rect::new(0, 0, 100, 40);
        let mut buf = Buffer::empty(area);
        let _ = render(&mut buf, area, &vm);
        let lines: Vec<String> = (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect();
        // Join only the RHS pane: the text after the last column separator.
        let rhs: Vec<&str> = lines
            .iter()
            .map(|l| l.rsplit('│').next().unwrap_or(l))
            .collect();
        let joined = rhs
            .join(" ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            joined.contains(label),
            "missing full label in:\n{}",
            lines.join("\n")
        );
        assert!(
            joined.contains("drop doc"),
            "missing drop doc in:\n{}",
            lines.join("\n")
        );
        let first = lines
            .iter()
            .position(|l| l.contains("Stopped Dec 2"))
            .expect("label start");
        let last = lines
            .iter()
            .position(|l| l.contains("restarts it"))
            .expect("label end");
        for l in &lines[first..=last] {
            assert!(!l.contains('…'), "label cut off: {l:?}");
        }
    }

    #[test]
    fn prompt_with_multibyte_utf8_does_not_panic() {
        let mut vm = sample_vm();
        vm.input = "take over /home/sky/gpu-auto-remediation-design.md and finish…".into();
        vm.cursor = vm.input.chars().count();
        let area = Rect::new(0, 0, 80, 24);
        let mut buf = Buffer::empty(area);
        let _ = render(&mut buf, area, &vm);
    }

    #[test]
    fn inline_markdown_strips_markers() {
        let spans = parse_inline_md("Fix **mutex** in `auth.rs` now");
        let combined: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(combined, "Fix mutex in auth.rs now");
        assert!(spans.len() >= 4);
    }

    #[test]
    fn bold_spanning_line_wrap_stays_bold_without_literal_asterisks() {
        let mut out = Vec::new();
        render_markdown_block(
            "Check **this very long bold phrase** carefully",
            20,
            &mut out,
        );
        let rendered: String = out
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!rendered.contains("**"), "literal ** leaked: {rendered}");
        assert!(out.len() >= 2);
    }

    #[test]
    fn headings_h4_and_nested_bold_code_strip_markers() {
        let mut out = Vec::new();
        render_markdown_block(
            "#### Fix `foo` bug\n- **`bar_baz`** and ``double``\n```rust\nlet x = 1;\n```",
            40,
            &mut out,
        );
        let rendered: String = out
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!rendered.contains("####"), "#### leaked: {rendered}");
        assert!(!rendered.contains('`'), "backtick leaked: {rendered}");
        assert!(!rendered.contains("**"), "** leaked: {rendered}");
        assert!(rendered.contains("Fix foo bug"));
        assert!(rendered.contains("bar_baz"));

        // Single-asterisk italics stripped while `a * b` math stays intact.
        let it_spans = parse_inline_md("for *any* value of a * b");
        let it_text: String = it_spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(it_text, "for any value of a * b");
    }

    #[test]
    fn format_conversation_keeps_prompts_and_all_assistant_text() {
        use crate::history::{Block, Msg, Role, Tool};
        let msgs = vec![
            Msg {
                role: Role::User,
                blocks: vec![Block::Text("Fix auth".into())],
            },
            Msg {
                role: Role::Assistant,
                blocks: vec![
                    Block::Text("Let me inspect auth.rs".into()),
                    Block::Call {
                        id: "1".into(),
                        tool: Tool::Read {
                            path: "auth.rs".into(),
                            offset: None,
                            limit: None,
                        },
                    },
                ],
            },
            Msg {
                role: Role::User,
                blocks: vec![Block::Result {
                    id: "1".into(),
                    output: "fn auth() {}".into(),
                    is_error: false,
                }],
            },
            Msg {
                role: Role::Assistant,
                blocks: vec![Block::Text("Fixed the race condition.".into())],
            },
        ];
        let lines = format_conversation(&msgs);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].kind, PreviewKind::UserText);
        assert_eq!(lines[0].text, "Fix auth");
        assert_eq!(lines[1].kind, PreviewKind::AssistantText);
        assert_eq!(lines[1].text, "Let me inspect auth.rs");
        assert_eq!(lines[2].text, "Fixed the race condition.");
    }

    fn screen(buf: &Buffer, area: Rect) -> String {
        (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
                    + "\n"
            })
            .collect()
    }

    #[test]
    fn card_shows_stuck() {
        let mut vm = sample_vm();
        vm.rhs_hidden = true;
        vm.columns
            .iter_mut()
            .find(|c| c.key == "plan")
            .unwrap()
            .cards[0]
            .stuck = Some("review.md → reviewer".into());
        let area = Rect::new(0, 0, 900, 30);
        let mut buf = Buffer::empty(area);
        render(&mut buf, area, &vm);
        let text = screen(&buf, area);
        assert!(text.contains("⚠ stuck: review.md → reviewer"), "{text}");
    }

    #[test]
    fn card_shows_the_prompt_a_session_is_stopped_at() {
        let mut vm = sample_vm();
        vm.rhs_hidden = true;
        vm.columns
            .iter_mut()
            .find(|c| c.key == "plan")
            .unwrap()
            .cards[0]
            .asks = vec!["implementer asks: Trust this folder? /root".into()];
        let area = Rect::new(0, 0, 900, 30);
        let mut buf = Buffer::empty(area);
        render(&mut buf, area, &vm);
        let text = screen(&buf, area);
        assert!(
            text.contains("⚠ implementer asks: Trust this folder? /root"),
            "{text}"
        );
    }

    #[test]
    fn card_shows_the_error_a_session_failed_on() {
        let mut vm = sample_vm();
        vm.rhs_hidden = true;
        vm.columns
            .iter_mut()
            .find(|c| c.key == "plan")
            .unwrap()
            .cards[0]
            .errors = vec!["implementer failing: 400: too long".into()];
        let area = Rect::new(0, 0, 900, 30);
        let mut buf = Buffer::empty(area);
        render(&mut buf, area, &vm);
        let text = screen(&buf, area);
        assert!(
            text.contains("⚠ implementer failing: 400: too long"),
            "{text}"
        );
        let narrow = ask_lines("implementer failing: 400: it asks: no", 26).join(" ");
        assert_eq!(narrow, "⚠ 400: it asks: no");
    }

    #[test]
    fn a_narrow_card_wraps_the_prompt() {
        let ask = "orchestrator asks: Trust this folder? /root";
        let whole = format!("⚠ {ask}");
        // (column width, what the lines say)
        for (w, want) in [
            (27, whole.as_str()),
            (26, "⚠ Trust this folder? /root"),
            (23, "⚠ Trust this folder? /root"),
        ] {
            let lines = ask_lines(ask, w);
            assert!((2..=4).contains(&lines.len()), "{lines:?}");
            assert!(
                lines.iter().all(|l| l.chars().count() <= w - 3),
                "{lines:?}"
            );
            assert_eq!(lines.join(" "), want);
        }
        let joined = ask_lines(ask, 11).join(" ");
        for word in ["Trust", "this", "folder?"] {
            assert!(joined.contains(word), "{joined}");
        }
        for long in ["x".repeat(300), "word ".repeat(60)] {
            let lines = ask_lines(&long, 23);
            assert_eq!(lines.len(), 4);
            assert!(lines[3].ends_with('…'), "{lines:?}");
            assert!(lines.iter().all(|l| l.chars().count() <= 20), "{lines:?}");
        }
    }

    #[test]
    fn panel_shows_tabs_and_clicks_hit_them() {
        let vm = sample_vm();
        let area = Rect::new(0, 0, 160, 40);
        let mut buf = Buffer::empty(area);
        let layout = render(&mut buf, area, &vm);
        let text = screen(&buf, area);
        for want in [
            "agents: ",
            "orchestrator",
            "implementer",
            " docs: ",
            "review",
            "reply to orchestrator",
        ] {
            assert!(text.contains(want), "missing {want:?} in:\n{text}");
        }
        assert_eq!(
            layout.rhs_tabs.iter().map(|(_, i)| *i).collect::<Vec<_>>(),
            vec![0, 1, 2, 3]
        );
        assert_eq!(
            layout
                .rhs_agents
                .iter()
                .map(|(_, i)| *i)
                .collect::<Vec<_>>(),
            vec![0, 1]
        );
        let row = |needle: &str| text.lines().position(|l| l.contains(needle)).unwrap();
        assert!(
            row(" docs: ") < row("agents: "),
            "the documents line comes first:\n{text}"
        );
        assert!(text.contains("◉ in the loop"), "{text}");
        assert!(layout.mode_chip.is_some());
        assert!(text.contains("⏵⏵"), "the autopilot card is marked:\n{text}");
        let x = layout.chat_close.expect("chat × recorded");
        assert_eq!(buf[(x.x + 1, x.y)].symbol(), "×");
        assert!(
            layout.doc_close.is_none(),
            "no document pane, no document ×"
        );

        let mut vm = vm;
        vm.rhs_hidden = true;
        let mut buf = Buffer::empty(area);
        let layout = render(&mut buf, area, &vm);
        assert_eq!(layout.rhs_area, Rect::default());
        assert!(layout.chat_close.is_none());
    }

    #[test]
    fn panel_shows_the_chosen_document_with_its_table() {
        let mut vm = sample_vm();
        vm.preview.as_mut().unwrap().doc_open = true;
        let area = Rect::new(0, 0, 160, 40);
        let mut buf = Buffer::empty(area);
        let layout = render(&mut buf, area, &vm);
        let text = screen(&buf, area);
        assert!(text.contains("Option  │ Why"), "{text}");
        assert!(text.contains("channel │ no shared state"), "{text}");
        assert!(!text.contains("|---|"), "{text}");
        assert!(text.contains("reply to orchestrator"), "{text}");
        assert!(layout.doc_area.height > 0);
    }

    #[test]
    fn missing_document_says_which_phase_writes_it() {
        let mut vm = sample_vm();
        let prev = vm.preview.as_mut().unwrap();
        prev.doc_open = true;
        prev.doc.as_mut().unwrap().text = None;
        let area = Rect::new(0, 0, 160, 40);
        let mut buf = Buffer::empty(area);
        render(&mut buf, area, &vm);
        assert!(screen(&buf, area).contains("plan.md is written in the Plan phase"));
    }

    #[test]
    fn focus_view_puts_conversation_left_and_document_right() {
        let mut vm = sample_vm();
        vm.focus = true;
        vm.rhs_focused = true;
        let area = Rect::new(0, 0, 160, 40);
        let mut buf = Buffer::empty(area);
        let layout = render(&mut buf, area, &vm);
        let text = screen(&buf, area);
        let row = |needle: &str| {
            text.lines()
                .find(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("missing {needle:?} in:\n{text}"))
                .to_string()
        };
        // Agents on the left half, document tabs on the right half.
        let tabs = row("orchestrator");
        assert!(
            tabs.find("orchestrator").unwrap() < 80 && tabs.find("plan").unwrap() > 80,
            "{tabs}"
        );
        assert!(row("Fix the race condition").find("Fix the race").unwrap() < 80);
        assert!(row("no shared state").find("no shared").unwrap() > 80);
        assert!(text.contains("orchestra · focus"), "{text}");
        assert!(!text.contains("Projects:"), "{text}");
        assert!(layout.cards.is_empty());
    }

    #[test]
    fn chat_is_default() {
        let vm = sample_vm();
        let area = Rect::new(0, 0, 160, 40);
        let mut buf = Buffer::empty(area);
        render(&mut buf, area, &vm);
        let text = screen(&buf, area);
        assert!(text.contains("Fix the race condition"), "{text}");
        assert!(text.contains(" docs: ● plan"), "{text}");
        assert!(!text.contains("no shared state"), "{text}");
    }

    #[test]
    fn doc_viewer_beside_chat() {
        let mut vm = sample_vm();
        vm.rhs_pct = 75;
        vm.preview.as_mut().unwrap().doc_open = true;
        let area = Rect::new(0, 0, 120, 40);
        let mut buf = Buffer::empty(area);
        let layout = render(&mut buf, area, &vm);
        let text = screen(&buf, area);
        let col = |needle: &str| {
            text.lines()
                .find_map(|l| l.find(needle))
                .unwrap_or_else(|| panic!("missing {needle:?} in:\n{text}"))
        };
        assert!(col("no shared") > col("Fix the race"), "{text}");
        assert!(text.contains("implementation"), "{text}");
        assert!(!text.contains(" docs: "), "{text}");
        assert!(layout.doc_area.x > layout.convo_area.x);
    }

    #[test]
    fn doc_viewer_below_when_narrow() {
        let mut vm = sample_vm();
        vm.rhs_pct = 75;
        vm.preview.as_mut().unwrap().doc_open = true;
        let area = Rect::new(0, 0, 60, 40);
        let mut buf = Buffer::empty(area);
        let layout = render(&mut buf, area, &vm);
        assert!(layout.rhs_area.width < 70);
        assert!(layout.convo_area.height > 0 && layout.doc_area.height > 0);
        assert!(
            layout.doc_area.y > layout.convo_area.y + layout.convo_area.height,
            "{layout:?}"
        );
        assert_eq!(layout.doc_area.x, layout.convo_area.x);
        assert!(screen(&buf, area).contains("Plan: Fix"));
    }

    #[test]
    fn agents_line_lists_agents() {
        let mut vm = sample_vm();
        let prev = vm.preview.as_mut().unwrap();
        prev.agents.push(AgentChip {
            label: "implementer 2".into(),
            status: Status::Stopped,
        });
        prev.agent_sel = 2;
        let area = Rect::new(0, 0, 160, 40);
        let mut buf = Buffer::empty(area);
        let layout = render(&mut buf, area, &vm);
        let text = screen(&buf, area);
        for want in ["agents:", "orchestrator", "implementer 2"] {
            assert!(text.contains(want), "missing {want:?} in:\n{text}");
        }
        assert_eq!(layout.rhs_agents.len(), 3);
    }

    #[test]
    fn focus_view_tabs_on_right() {
        let mut vm = sample_vm();
        vm.focus = true;
        vm.preview.as_mut().unwrap().doc_open = true;
        let area = Rect::new(0, 0, 160, 40);
        let mut buf = Buffer::empty(area);
        let layout = render(&mut buf, area, &vm);
        let text = screen(&buf, area);
        let row = text
            .lines()
            .find(|l| l.contains("implementation"))
            .unwrap_or_else(|| panic!("{text}"));
        assert!(row.find("implementation").unwrap() > 80, "{row}");
        assert!(!text.contains(" docs: "), "{text}");
        assert!(layout.rhs_tabs.iter().all(|(r, _)| r.x > 80));
    }

    #[test]
    fn code_blocks_are_cut_not_wrapped() {
        let out = render_document("```\n[a] ---> [b] ---> [c] ---> [d]\n```", 20);
        assert_eq!(out.len(), 1);
        let line: String = out[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(line.ends_with('›'), "{line}");
    }

    #[test]
    fn wide_tables_wrap_inside_their_columns() {
        let md = "| Area | Case |\n|---|---|\n| board | a long case that cannot fit in the narrow pane at all |";
        let out = render_document(md, 30);
        let rows: Vec<String> = out
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert!(rows.len() > 3, "{rows:?}");
        for r in &rows {
            assert!(r.chars().count() <= 30, "{r:?} is wider than the pane");
        }
        assert!(rows[2].starts_with(" board │ a long"), "{rows:?}");
        assert_eq!(table_cells("| a \\| b | c |"), vec!["a | b", "c"]);
    }

    /// The lines `render_document` draws for `md`, without styles.
    fn drawn(md: &str, width: usize) -> Vec<String> {
        render_document(md, width)
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn br_breaks_the_line_in_a_table_cell() {
        let md = "| Lead | Clusters |\n|---|---|\n| ann | ensoul (1 of 1)<br>proximal (16 of 16) |\n| bob | x |";
        assert_eq!(
            drawn(md, 80),
            [
                " Lead │ Clusters",
                " ─────┼────────────────────",
                " ann  │ ensoul (1 of 1)",
                "      │ proximal (16 of 16)",
                "",
                " bob  │ x",
            ]
        );
    }

    #[test]
    fn br_breaks_the_line_in_text() {
        assert_eq!(drawn("a<br>b<br/>c <BR /> d", 40), [" a", " b", " c", " d"]);
        assert_eq!(drawn("- a<br>b", 40), [" • a", "   b"]);
        assert_eq!(drawn("> a<br>b", 40), [" │ a", " │ b"]);
        assert_eq!(drawn("# a<br>b", 40), [" a", " b"]);
        assert_eq!(drawn("**a<br>b**", 40), [" a", " b"]);
        assert_eq!(drawn("a<br><br>b", 40), [" a", " ", " b"]);
        assert_eq!(drawn("a<br>", 40), [" a"]);
    }

    #[test]
    fn a_space_before_br_adds_no_empty_line() {
        // "proximal" fills its column, so the space after it does not fit.
        let md = "| Lead | Clusters |\n|---|---|\n| proximal <br>x | ensoul (1 of 1)<br>proximal |";
        assert_eq!(
            drawn(md, 20),
            [
                " Lead     │ Clusters",
                " ─────────┼─────────",
                " proximal │ ensoul ",
                " x        │ (1 of 1)",
                "          │ proximal",
            ]
        );
    }

    #[test]
    fn br_in_code_and_other_tags_stay_as_written() {
        assert_eq!(drawn("use `a<br>b`", 40), [" use a<br>b"]);
        assert_eq!(drawn("```\na<br>b\n```", 40), [" │ a<br>b"]);
        let tags = "<b>x</b> <brx> <br class=y> 1 < 2 <br";
        assert_eq!(drawn(tags, 60), [format!(" {tags}")]);
    }

    #[test]
    fn a_queued_message_shows_once() {
        let mut lines = vec![
            PreviewLine {
                kind: PreviewKind::UserText,
                text: "first".into(),
            },
            PreviewLine {
                kind: PreviewKind::Queued,
                text: "also check  the tests".into(),
            },
        ];
        add_queued(
            &mut lines,
            vec![
                "also check the tests".into(),
                "first".into(),
                "new one".into(),
                "new one".into(),
            ],
        );
        let q: Vec<&str> = lines
            .iter()
            .filter(|l| l.kind == PreviewKind::Queued)
            .map(|l| l.text.as_str())
            .collect();
        assert_eq!(q, vec!["also check  the tests", "new one"]);
    }

    #[test]
    fn delivered_echo_hidden_once_in_thread() {
        let mut lines = vec![PreviewLine {
            kind: PreviewKind::UserText,
            text: "new message".into(),
        }];
        add_queued(&mut lines, vec!["new  message".into()]);
        assert!(lines.iter().all(|l| l.kind != PreviewKind::Queued));
    }

    #[test]
    fn a_working_worker_makes_the_card_working() {
        let w = |st| vec![("implementer".to_string(), st)];
        assert_eq!(
            task_status(Status::Ready, &w(Status::Working)),
            Status::Working
        );
        assert_eq!(
            task_status(Status::Stopped, &w(Status::Working)),
            Status::Working
        );
        assert_eq!(
            task_status(Status::Working, &w(Status::Waiting)),
            Status::Waiting
        );
        assert_eq!(
            task_status(Status::Working, &w(Status::Failing)),
            Status::Failing
        );
        assert_eq!(
            task_status(Status::Failing, &w(Status::Waiting)),
            Status::Waiting
        );
        assert_eq!(
            task_status(Status::Ready, &w(Status::Stopped)),
            Status::Ready
        );
        assert_eq!(task_status(Status::Starting, &[]), Status::Starting);
    }

    #[test]
    fn column_window_shows_whole_cards_and_counts_the_rest() {
        let heights = [3u16; 10];
        let win = column_window(&heights, 12, 0, None);
        assert_eq!((win.first, win.end), (0, 4));
        assert!(!win.mark_above && win.mark_below);
        let win = column_window(&heights, 12, 2, None);
        assert_eq!((win.first, win.end), (2, 5));
        assert!(win.mark_above && win.mark_below);
        let win = column_window(&heights, 12, 99, None);
        assert_eq!((win.first, win.end), (win.max_first, 10));
        assert!(win.mark_above && !win.mark_below);
    }

    #[test]
    fn column_window_keeps_the_selected_card_in_view() {
        let heights = [3u16, 7, 4, 13, 5, 3, 6, 4];
        for rows in 0..40u16 {
            for first in 0..8 {
                for keep in 0..8 {
                    let win = column_window(&heights, rows, first, Some(keep));
                    let at = format!("rows {rows} first {first} keep {keep}: {win:?}");
                    assert!(win.first <= keep && keep < win.end, "{at}");
                    assert!(win.first <= win.max_first, "{at}");
                    if win.end - win.first > 1 {
                        let used = heights[win.first..win.end].iter().sum::<u16>() - 1
                            + u16::from(win.mark_above)
                            + u16::from(win.mark_below);
                        assert!(used <= rows, "{at}");
                    }
                }
            }
        }
    }

    #[test]
    fn column_window_without_overflow_has_no_marks() {
        let win = column_window(&[3, 3], 5, 0, None);
        assert_eq!((win.first, win.end, win.max_first), (0, 2, 0));
        assert!(!win.mark_above && !win.mark_below);
    }

    /// `sample_vm` with `n` cards in both Plan and Implementation.
    fn crowded_vm(n: usize) -> KanbanViewModel {
        let mut vm = sample_vm();
        let card = vm.columns.iter().find(|c| c.key == "plan").unwrap().cards[0].clone();
        for (key, letter) in [("plan", "P"), ("implementation", "I")] {
            let col = vm.columns.iter_mut().find(|c| c.key == key).unwrap();
            col.cards = (0..n)
                .map(|i| TaskCard {
                    title: format!("{letter}{i}"),
                    parent: (i % 2 == 1).then(|| "Open tickets".into()),
                    ..card.clone()
                })
                .collect();
        }
        vm
    }

    fn draw_crowded(vm: &KanbanViewModel) -> (Buffer, KanbanLayout) {
        let area = Rect::new(0, 0, 160, 40);
        let mut buf = Buffer::empty(area);
        let layout = render(&mut buf, area, vm);
        (buf, layout)
    }

    fn view<'a>(layout: &'a KanbanLayout, key: &str) -> &'a ColumnView {
        layout.column_views.iter().find(|v| v.key == key).unwrap()
    }

    /// The text of row `y` inside `rect`.
    fn row_in(buf: &Buffer, rect: Rect, y: u16) -> String {
        (rect.x..rect.right())
            .map(|x| buf[(x, y)].symbol())
            .collect()
    }

    fn card_rect(layout: &KanbanLayout, key: &str, idx: usize) -> Option<Rect> {
        layout
            .cards
            .iter()
            .find(|(_, k, i)| k == key && *i == idx)
            .map(|(r, _, _)| *r)
    }

    #[test]
    fn a_crowded_column_says_how_many_cards_are_below() {
        let (buf, layout) = draw_crowded(&crowded_vm(30));
        for key in ["plan", "implementation"] {
            let v = view(&layout, key);
            assert!(v.shown < 30);
            let last = row_in(&buf, v.rect, v.rect.bottom() - 1);
            assert!(
                last.contains(&format!("↓ {} more", 30 - v.shown)),
                "{key}: {last}"
            );
            let hits = layout.cards.iter().filter(|(_, k, _)| k == key).count();
            assert_eq!(hits, v.shown);
            for y in v.rect.y..v.rect.bottom() {
                assert!(!row_in(&buf, v.rect, y).contains("↑ "), "{key} row {y}");
            }
        }
    }

    #[test]
    fn an_unfocused_column_scrolls_on_its_own() {
        let mut vm = crowded_vm(30);
        vm.col_scroll.insert("implementation".into(), 3);
        let (buf, layout) = draw_crowded(&vm);
        let first = layout
            .cards
            .iter()
            .find(|(_, k, _)| k == "implementation")
            .unwrap();
        assert_eq!(first.2, 3);
        let rect = view(&layout, "implementation").rect;
        // Under the title, the model line and the rule.
        let top = row_in(&buf, rect, rect.y + 3);
        assert!(top.contains("↑ 3 more"), "{top}");
        assert_eq!(view(&layout, "plan").first, 0);
    }

    #[test]
    fn the_selected_card_is_drawn_whole() {
        let mut vm = crowded_vm(30);
        let max_first = view(&draw_crowded(&vm).1, "plan").max_first;
        for i in 0..30 {
            vm.selected_index = i;
            vm.follow_selection = true;
            vm.col_scroll.clear();
            let (_, layout) = draw_crowded(&vm);
            assert!(view(&layout, "plan").selected_visible, "card {i}");
            let drawn = card_rect(&layout, "plan", i).unwrap();
            vm.follow_selection = false;
            vm.col_scroll.insert("plan".into(), i.min(max_first));
            let (_, layout) = draw_crowded(&vm);
            let whole = card_rect(&layout, "plan", i).unwrap();
            assert_eq!(drawn.height, whole.height, "card {i}");
        }
    }

    #[test]
    fn the_mark_points_to_a_selection_scrolled_away() {
        let mut vm = crowded_vm(30);
        vm.follow_selection = false;
        vm.col_scroll.insert("plan".into(), 5);
        let (buf, layout) = draw_crowded(&vm);
        let v = view(&layout, "plan");
        assert!(row_in(&buf, v.rect, v.rect.y + 3).contains("▸↑ 5 more"));
        assert!(!v.selected_visible);
    }

    #[test]
    fn small_boards_do_not_panic() {
        let mut vm = crowded_vm(30);
        for w in [20, 40, 80, 160] {
            for h in 8..=40 {
                for hidden in [false, true] {
                    vm.rhs_hidden = hidden;
                    let area = Rect::new(0, 0, w, h);
                    let mut buf = Buffer::empty(area);
                    let layout = render(&mut buf, area, &vm);
                    for (r, key, i) in &layout.cards {
                        let col = view(&layout, key).rect;
                        assert_eq!(col.intersection(*r), *r, "{w}x{h} {key} {i}");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod render_budget {
    use super::*;

    /// A long conversation: `turns` prompts, each answered with Markdown
    /// (paragraphs, a list, a table, a code block).
    pub(crate) fn long_conversation(turns: usize) -> Vec<PreviewLine> {
        let mut v = Vec::new();
        for i in 0..turns {
            v.push(PreviewLine {
                kind: PreviewKind::UserText,
                text: format!("question {i}: why is the board slow when the chat panel is open on a long transcript?"),
            });
            v.push(PreviewLine {
                kind: PreviewKind::AssistantText,
                text: format!(
                    "Answer {i}. The **draw** reads nothing from disk; it lays out `lines` that are already cached.\n\n\
                     - first point, long enough to wrap across the panel more than once when the panel is narrow\n\
                     - second point\n\n\
                     | Step | Before | After |\n|---|---|---|\n| scan | 900 ms | 0 ms |\n| draw | 2 ms | 1 ms |\n\n\
                     ```text\nmain loop ──▶ poller ──▶ main loop\n```\n\nDone."
                ),
            });
        }
        v
    }

    fn vm_with(lines: Vec<PreviewLine>) -> KanbanViewModel {
        let mut vm = super::tests::sample_vm();
        if let Some(p) = vm.preview.as_mut() {
            p.lines = lines;
        }
        vm.rhs_pct = 60;
        vm
    }

    /// Median time to draw the board with the chat panel open, in ms.
    pub(crate) fn median_draw_ms(vm: &KanbanViewModel, frames: usize) -> f64 {
        let area = Rect::new(0, 0, 200, 55);
        let mut ms: Vec<f64> = (0..frames)
            .map(|_| {
                let mut buf = Buffer::empty(area);
                let t = std::time::Instant::now();
                render(&mut buf, area, vm);
                t.elapsed().as_secs_f64() * 1000.0
            })
            .collect();
        ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
        ms[ms.len() / 2]
    }

    #[test]
    fn chat_panel_draws_a_long_conversation_within_budget() {
        let vm = vm_with(long_conversation(2000));
        let ms = median_draw_ms(&vm, 5);
        eprintln!("chat panel, 2000 turns: {ms:.1} ms per frame");
        // Debug builds are ~10x slower than release; the release target is 16 ms.
        let budget = if cfg!(debug_assertions) { 160.0 } else { 16.0 };
        assert!(ms < budget, "{ms:.1} ms per frame (budget {budget} ms)");
    }

    #[test]
    fn the_tail_is_the_end_of_the_full_layout() {
        let items = long_conversation(30);
        let refs: Vec<&PreviewLine> = items.iter().collect();
        let full = render_conversation_lines(&refs, 60);
        for need in [0, 1, 7, 40, 200, full.len(), full.len() + 50] {
            let tail = render_conversation_tail(&refs, 60, need);
            assert!(tail.len() >= need.min(full.len()), "need {need}");
            assert_eq!(tail[..], full[full.len() - tail.len()..], "need {need}");
        }
        assert_eq!(render_conversation_tail(&[], 60, 10), vec![no_messages()]);
    }

    /// A real transcript: ORCHESTRA_BENCH_TRANSCRIPT=<claude .jsonl>
    /// cargo test --release bench_real_transcript -- --nocapture --ignored
    #[test]
    #[ignore]
    fn bench_real_transcript() {
        let Some(path) = std::env::var_os("ORCHESTRA_BENCH_TRANSCRIPT") else {
            return;
        };
        let msgs = crate::history::read_claude(std::path::Path::new(&path), 0).unwrap();
        let lines = format_conversation(&msgs);
        eprintln!("{} messages, {} chat items", msgs.len(), lines.len());
        let ms = median_draw_ms(&vm_with(lines), 9);
        eprintln!("chat panel on a real transcript: {ms:.1} ms per frame");
    }
}
