// kanban_view.rs — Kanban board + resizable RHS conversation viewer.
//
// Styled to match agent_view.rs (light/dark palette, clean rules, minimal
// chrome). Renders from a plain `KanbanViewModel` so layout and hit-testing
// can be unit-tested without a terminal.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};

use crate::agent_view::{
    self, accent, bright, dim, fit, green, grey, render_overlay, rule, selected_bg, text,
    title_color, wrap_prompt, Overlay, Status,
};
use crate::session::Phase;

const MAX_PROMPT_LINES: usize = 6;

#[derive(Debug, Clone)]
pub struct TaskCard {
    pub title: String,
    pub status: Status,
    pub model: String,
    pub model_override: bool,
    pub project: String,
    pub age: String,
}

#[derive(Debug, Clone)]
pub struct Column {
    pub phase: Phase,
    /// Short label for this phase's default agent/model.
    pub default_model: String,
    pub cards: Vec<TaskCard>,
}

#[derive(Debug, Clone)]
pub struct PreviewLine {
    pub kind: PreviewKind,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewKind {
    UserHeader,
    AssistantHeader,
    Tool,
    Body,
    Muted,
}

#[derive(Debug, Clone)]
pub struct TaskPreview {
    pub title: String,
    pub meta: String,
    pub lines: Vec<PreviewLine>,
}

pub struct KanbanViewModel {
    pub repo_label: String,
    pub qq_count: usize,
    /// All known project names (always starts with "default").
    pub projects: Vec<String>,
    /// Active project filter: `None` = All projects, `Some(name)` = one project.
    pub active_project: Option<String>,
    /// Four columns in `Phase::ALL` order.
    pub columns: [Column; 4],
    pub selected_phase: Phase,
    pub selected_index: usize,
    /// RHS pane width as a percentage of total width (20..=75).
    pub rhs_pct: u16,
    pub dragging_divider: bool,
    pub preview: Option<TaskPreview>,
    /// Lines scrolled UP from the bottom of the RHS conversation (0 = pinned to bottom).
    pub preview_scroll: usize,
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
    pub rhs_area: Rect,
    pub project_tabs: Vec<(Rect, Option<String>)>,
    pub cards: Vec<(Rect, Phase, usize)>,
}

pub fn render(buf: &mut Buffer, area: Rect, vm: &KanbanViewModel) -> KanbanLayout {
    let mut layout = KanbanLayout { total_area: area, ..Default::default() };
    if area.width < 20 || area.height < 8 {
        return layout;
    }

    let w = area.width as usize;
    let mut y = area.y;

    // Row 0: title bar + Tab hint on right.
    let tab_hint = format!("Tab → Sessions ({}) ", vm.qq_count);
    let left_title = format!(" orchestra · kanban  {}", vm.repo_label);
    let pad_len = w.saturating_sub(left_title.chars().count() + tab_hint.chars().count());
    let header_line = Line::from(vec![
        Span::styled(" orchestra", Style::default().fg(accent()).add_modifier(Modifier::BOLD)),
        Span::styled(" · kanban  ", Style::default().fg(title_color()).add_modifier(Modifier::BOLD)),
        Span::styled(
            fit(&vm.repo_label, w.saturating_sub(24 + tab_hint.chars().count())),
            Style::default().fg(grey()),
        ),
        Span::raw(" ".repeat(pad_len)),
        Span::styled(tab_hint, Style::default().fg(grey())),
    ]);
    Paragraph::new(header_line).render(Rect::new(area.x, y, area.width, 1), buf);
    y += 1;

    // Row 1: project filter tabs (clickable).
    let mut tab_spans: Vec<Span<'static>> = vec![Span::styled(" Projects: ", Style::default().fg(grey()))];
    let mut tx = area.x + 11;
    let tab_items: Vec<(Option<String>, String)> = std::iter::once((None, "All".to_string()))
        .chain(vm.projects.iter().map(|p| (Some(p.clone()), p.clone())))
        .collect();
    for (proj_opt, label) in tab_items {
        let active = vm.active_project == proj_opt;
        let text_str = format!(" {label} ");
        let tw = text_str.chars().count() as u16;
        if tx + tw >= area.right().saturating_sub(10) {
            break;
        }
        let style = if active {
            Style::default().fg(bright()).bg(selected_bg()).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(grey())
        };
        tab_spans.push(Span::styled(text_str, style));
        tab_spans.push(Span::raw(" "));
        layout.project_tabs.push((Rect::new(tx, y, tw, 1), proj_opt));
        tx += tw + 1;
    }
    Paragraph::new(Line::from(tab_spans)).render(Rect::new(area.x, y, area.width, 1), buf);
    y += 1;

    // Row 2: top rule.
    Paragraph::new(rule(area.width)).render(Rect::new(area.x, y, area.width, 1), buf);
    y += 1;

    // Bottom block: rule, prompt (wrapped), rule, footer.
    let text_w = w.saturating_sub(2).max(1);
    let (prompt_lines, (cur_line, cur_col)) = wrap_prompt(&vm.input, text_w, vm.cursor);
    let shown = prompt_lines.len().min(MAX_PROMPT_LINES);
    let first = (cur_line + 1).saturating_sub(shown).min(prompt_lines.len() - shown);
    let bottom_h = 3 + shown as u16;
    let body_top = y;
    let body_bottom = area.bottom().saturating_sub(bottom_h);
    let body_h = body_bottom.saturating_sub(body_top);
    let body_area = Rect::new(area.x, body_top, area.width, body_h);

    if let Some(o) = &vm.overlay {
        render_overlay(buf, body_area, o);
    } else if body_h > 0 {
        // Split body into Left (4 Kanban columns) | 1-col divider | Right (RHS conversation viewer).
        let rhs_w = ((area.width as u32 * vm.rhs_pct as u32) / 100)
            .clamp(20, area.width.saturating_sub(28).max(20) as u32) as u16;
        let show_rhs = area.width >= 56;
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

        render_board(buf, board_area, vm, &mut layout.cards);

        if let Some(dx) = divider_x {
            let div_style = if vm.dragging_divider {
                Style::default().fg(accent()).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(dim())
            };
            let ch = if vm.dragging_divider { "┃" } else { "│" };
            for dy in body_top..body_bottom {
                Paragraph::new(Span::styled(ch, div_style))
                    .render(Rect::new(dx, dy, 1, 1), buf);
            }
            render_rhs(buf, rhs_area, vm);
        }
    }

    // Prompt + footer at bottom.
    let mut py = body_bottom;
    Paragraph::new(rule(area.width)).render(Rect::new(area.x, py, area.width, 1), buf);
    py += 1;
    let prompt_top = py;
    if vm.input.is_empty() {
        let line = Line::from(vec![
            Span::styled("❯ ", Style::default().fg(accent())),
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
                Span::styled(prefix, Style::default().fg(accent())),
                Span::styled(text_part, Style::default().fg(text())),
            ]);
            Paragraph::new(line).render(Rect::new(area.x, py, area.width, 1), buf);
            py += 1;
        }
    }
    Paragraph::new(rule(area.width)).render(Rect::new(area.x, py, area.width, 1), buf);
    py += 1;
    if py < area.bottom() {
        Paragraph::new(Line::from(Span::styled(
            format!(" {}", fit(&vm.footer, w.saturating_sub(1))),
            Style::default().fg(grey()),
        )))
        .render(Rect::new(area.x, py, area.width, 1), buf);
    }

    layout.cursor = (area.x + 2 + cur_col as u16, prompt_top + (cur_line - first) as u16);
    layout
}

fn render_board(
    buf: &mut Buffer,
    area: Rect,
    vm: &KanbanViewModel,
    card_hits: &mut Vec<(Rect, Phase, usize)>,
) {
    if area.width < 12 || area.height < 3 {
        return;
    }
    // 4 columns with 1-char vertical separators between them (3 separators total).
    let usable_w = area.width.saturating_sub(3);
    let base_w = usable_w / 4;
    let rem = usable_w % 4;
    let mut cx = area.x;
    for (ci, col) in vm.columns.iter().enumerate() {
        let col_w = base_w + if (ci as u16) < rem { 1 } else { 0 };
        let col_rect = Rect::new(cx, area.y, col_w, area.height);
        let is_active_col = col.phase == vm.selected_phase;
        render_column(buf, col_rect, col, is_active_col, vm, card_hits);
        cx += col_w;
        if ci < 3 && cx < area.right() {
            for dy in area.y..area.bottom() {
                Paragraph::new(Span::styled("│", Style::default().fg(dim())))
                    .render(Rect::new(cx, dy, 1, 1), buf);
            }
            cx += 1;
        }
    }
}

fn render_column(
    buf: &mut Buffer,
    area: Rect,
    col: &Column,
    active_col: bool,
    vm: &KanbanViewModel,
    card_hits: &mut Vec<(Rect, Phase, usize)>,
) {
    let w = area.width as usize;
    if w < 4 || area.height < 3 {
        return;
    }
    let mut y = area.y;

    // Column header: phase name + count.
    let header_text = format!(" {} ({})", col.phase.label(), col.cards.len());
    let header_style = if active_col {
        Style::default().fg(title_color()).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(bright()).add_modifier(Modifier::BOLD)
    };
    Paragraph::new(Line::from(Span::styled(fit(&header_text, w), header_style)))
        .render(Rect::new(area.x, y, area.width, 1), buf);
    y += 1;

    // Column subheader: phase default model.
    let model_text = format!(" {}", col.default_model);
    Paragraph::new(Line::from(Span::styled(fit(&model_text, w), Style::default().fg(dim()))))
        .render(Rect::new(area.x, y, area.width, 1), buf);
    y += 1;

    // Thin underline.
    let rule_color = if active_col { accent() } else { dim() };
    Paragraph::new(Line::from(Span::styled("─".repeat(w), Style::default().fg(rule_color))))
        .render(Rect::new(area.x, y, area.width, 1), buf);
    y += 1;

    if col.cards.is_empty() {
        if y < area.bottom() {
            let empty_msg = if active_col { " (empty)" } else { " —" };
            Paragraph::new(Line::from(Span::styled(fit(empty_msg, w), Style::default().fg(dim()))))
                .render(Rect::new(area.x, y, area.width, 1), buf);
        }
        return;
    }

    // Each card takes 3 rows (title, model/age, blank separator).
    let card_h: u16 = 3;
    let visible_slots = (area.bottom().saturating_sub(y) / card_h).max(1) as usize;
    let sel_idx = if active_col { vm.selected_index.min(col.cards.len().saturating_sub(1)) } else { 0 };
    let scroll = if active_col && sel_idx >= visible_slots {
        sel_idx + 1 - visible_slots
    } else {
        0
    };

    for (idx, card) in col.cards.iter().enumerate().skip(scroll) {
        if y + 1 >= area.bottom() {
            break;
        }
        let selected = active_col && idx == sel_idx;
        let bg = if selected { selected_bg() } else { ratatui::style::Color::Reset };
        let (glyph, gcol) = card.status.glyph();
        let marker = if selected { "▸" } else { " " };

        let title_w = w.saturating_sub(4);
        let line1 = Line::from(vec![
            Span::styled(marker, Style::default().fg(accent()).bg(bg)),
            Span::styled(format!("{glyph} "), Style::default().fg(gcol).bg(bg)),
            Span::styled(
                fit(&card.title, title_w),
                Style::default()
                    .fg(if selected { bright() } else { text() })
                    .bg(bg)
                    .add_modifier(if selected { Modifier::BOLD } else { Modifier::empty() }),
            ),
        ])
        .style(Style::default().bg(bg));
        Paragraph::new(line1).render(Rect::new(area.x, y, area.width, 1), buf);

        let override_mark = if card.model_override { "*" } else { "" };
        let proj_part = if vm.active_project.is_none() {
            format!("{} · ", card.project)
        } else {
            String::new()
        };
        let sub = format!("   {proj_part}{}{override_mark} · {}", card.model, card.age);
        let line2 = Line::from(Span::styled(fit(&sub, w), Style::default().fg(grey()).bg(bg)))
            .style(Style::default().bg(bg));
        Paragraph::new(line2).render(Rect::new(area.x, y + 1, area.width, 1), buf);

        let hit_h = if y + 2 < area.bottom() { 2 } else { area.bottom().saturating_sub(y) };
        card_hits.push((Rect::new(area.x, y, area.width, hit_h), col.phase, idx));
        y += card_h;
    }
}

fn render_rhs(buf: &mut Buffer, area: Rect, vm: &KanbanViewModel) {
    let w = area.width as usize;
    if w < 8 || area.height < 3 {
        return;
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
        return;
    };

    let mut y = area.y;
    Paragraph::new(Line::from(Span::styled(
        fit(&format!(" {}", prev.title), w),
        Style::default().fg(title_color()).add_modifier(Modifier::BOLD),
    )))
    .render(Rect::new(area.x, y, area.width, 1), buf);
    y += 1;

    Paragraph::new(Line::from(Span::styled(
        fit(&format!(" {}", prev.meta), w),
        Style::default().fg(grey()),
    )))
    .render(Rect::new(area.x, y, area.width, 1), buf);
    y += 1;

    Paragraph::new(rule(area.width)).render(Rect::new(area.x, y, area.width, 1), buf);
    y += 1;

    let body_h = area.bottom().saturating_sub(y) as usize;
    if body_h == 0 {
        return;
    }

    // Wrap preview lines to the RHS pane width.
    let inner_w = w.saturating_sub(2).max(1);
    let mut rendered: Vec<Line<'static>> = Vec::new();
    for pl in &prev.lines {
        let style = match pl.kind {
            PreviewKind::UserHeader => Style::default().fg(accent()).add_modifier(Modifier::BOLD),
            PreviewKind::AssistantHeader => Style::default().fg(green()).add_modifier(Modifier::BOLD),
            PreviewKind::Tool => Style::default().fg(dim()),
            PreviewKind::Body => Style::default().fg(text()),
            PreviewKind::Muted => Style::default().fg(grey()),
        };
        if pl.text.is_empty() {
            rendered.push(Line::raw(""));
            continue;
        }
        for chunk in wrap_text(&pl.text, inner_w) {
            rendered.push(Line::from(Span::styled(format!(" {chunk}"), style)));
        }
    }

    if rendered.is_empty() {
        rendered.push(Line::from(Span::styled(" (no messages yet)", Style::default().fg(dim()))));
    }

    let total = rendered.len();
    let max_scroll = total.saturating_sub(body_h);
    let scroll_up = vm.preview_scroll.min(max_scroll);
    let start = max_scroll.saturating_sub(scroll_up);
    for (i, line) in rendered.into_iter().skip(start).take(body_h).enumerate() {
        Paragraph::new(line).render(Rect::new(area.x, y + i as u16, area.width, 1), buf);
    }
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

/// Format a `Vec<history::Msg>` into compact preview lines for the RHS viewer.
pub fn format_conversation(msgs: &[crate::history::Msg]) -> Vec<PreviewLine> {
    use crate::history::{Block, Role, Tool};
    let mut out = Vec::new();
    // Show the last 40 messages so very long conversations stay snappy.
    let start = msgs.len().saturating_sub(40);
    if start > 0 {
        out.push(PreviewLine {
            kind: PreviewKind::Muted,
            text: format!("… {start} earlier messages …"),
        });
        out.push(PreviewLine { kind: PreviewKind::Body, text: String::new() });
    }
    for m in &msgs[start..] {
        match m.role {
            Role::User => out.push(PreviewLine { kind: PreviewKind::UserHeader, text: "You".into() }),
            Role::Assistant => out.push(PreviewLine { kind: PreviewKind::AssistantHeader, text: "Assistant".into() }),
        }
        for b in &m.blocks {
            match b {
                Block::Text(t) => {
                    let t = t.trim();
                    if !t.is_empty() {
                        out.push(PreviewLine { kind: PreviewKind::Body, text: t.to_string() });
                    }
                }
                Block::Call { tool, .. } => {
                    let summary = match tool {
                        Tool::Shell { command } => format!("bash {}", fit(command.lines().next().unwrap_or(""), 52)),
                        Tool::Read { path, .. } => format!("read {}", fit(path, 52)),
                        Tool::Write { path, .. } => format!("write {}", fit(path, 52)),
                        Tool::Edit { path, .. } => format!("edit {}", fit(path, 52)),
                        Tool::Other { name, .. } => name.clone(),
                    };
                    out.push(PreviewLine { kind: PreviewKind::Tool, text: format!("▸ {summary}") });
                }
                Block::Result { is_error, output, .. } => {
                    if *is_error {
                        let first = output.lines().next().unwrap_or("error");
                        out.push(PreviewLine { kind: PreviewKind::Tool, text: format!("✗ {}", fit(first, 60)) });
                    }
                }
            }
        }
        out.push(PreviewLine { kind: PreviewKind::Body, text: String::new() });
    }
    // Keep agent_view referenced for consistency.
    let _ = agent_view::fit("", 0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_vm() -> KanbanViewModel {
        let mk = |phase: Phase, cards: Vec<TaskCard>| Column {
            phase,
            default_model: "pi · gemini-4-neon".into(),
            cards,
        };
        KanbanViewModel {
            repo_label: "~/orchestra".into(),
            qq_count: 2,
            projects: vec!["default".into(), "gpu-manager".into()],
            active_project: Some("default".into()),
            columns: [
                mk(
                    Phase::Plan,
                    vec![TaskCard {
                        title: "Fix auth race".into(),
                        status: Status::Working,
                        model: "pi · gemini-4-neon".into(),
                        model_override: false,
                        project: "default".into(),
                        age: "2m".into(),
                    }],
                ),
                mk(Phase::Implementation, Vec::new()),
                mk(Phase::Testing, Vec::new()),
                mk(Phase::Review, Vec::new()),
            ],
            selected_phase: Phase::Plan,
            selected_index: 0,
            rhs_pct: 40,
            dragging_divider: false,
            preview: Some(TaskPreview {
                title: "Fix auth race".into(),
                meta: "default · Plan · pi (gemini-4-neon)".into(),
                lines: vec![
                    PreviewLine { kind: PreviewKind::UserHeader, text: "You".into() },
                    PreviewLine { kind: PreviewKind::Body, text: "Fix the race condition".into() },
                ],
            }),
            preview_scroll: 0,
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
        assert_eq!(layout.project_tabs.len(), 3); // All, default, gpu-manager
        assert_eq!(layout.cards.len(), 1);
        assert_eq!(layout.cards[0].1, Phase::Plan);
        assert_eq!(layout.cards[0].2, 0);
        assert!(layout.rhs_area.width >= 20);
    }

    #[test]
    fn wrap_text_handles_long_words_and_lines() {
        let lines = wrap_text("hello world foo bar", 10);
        assert_eq!(lines, vec!["hello", "world foo", "bar"]);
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
}
