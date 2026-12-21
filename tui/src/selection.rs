//! Drag-to-copy in the TUI. Mouse capture hands every mouse event to
//! orchestra, so the terminal cannot select text itself: a left drag
//! highlights text, and on release it goes to the clipboard as OSC 52,
//! like tmux's copy-pipe in agent sessions (session.rs). The selection is
//! linewise, clipped to the pane where the drag started (plan D1).

use std::io::Write;

use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::Modifier;
use unicode_width::UnicodeWidthStr;

use crate::kanban_view::KanbanLayout;

/// A drag in progress or a released one still highlighted.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Selection {
    /// (column, row) where the button went down.
    pub(crate) anchor: (u16, u16),
    /// (column, row) of the pointer now, clamped to `region`.
    pub(crate) head: (u16, u16),
    /// The pane the drag started in; the selection never leaves it.
    pub(crate) region: Rect,
    /// The button was released and the text copied.
    pub(crate) released: bool,
    /// The frame on screen at the press: what the drag shows and copies.
    pub(crate) frozen: Option<Buffer>,
}

impl Selection {
    pub(crate) fn new(col: u16, row: u16, region: Rect) -> Self {
        let at = clamp(region, col, row);
        Self {
            anchor: at,
            head: at,
            region,
            released: false,
            frozen: None,
        }
    }

    pub(crate) fn drag_to(&mut self, col: u16, row: u16) {
        self.head = clamp(self.region, col, row);
    }

    /// Same row, at most one column moved: a click, not a selection
    /// (the rule orchestra's tmux binding uses).
    pub(crate) fn is_click(&self) -> bool {
        self.anchor.1 == self.head.1 && self.anchor.0.abs_diff(self.head.0) <= 1
    }

    /// Selected cells per row as (row, first column, last column),
    /// inclusive, top to bottom, inside both `region` and `area`.
    pub(crate) fn rows(&self, area: Rect) -> Vec<(u16, u16, u16)> {
        let r = self.region.intersection(area);
        if r.width == 0 || r.height == 0 {
            return Vec::new();
        }
        let (a, h) = (self.anchor, self.head);
        let (start, end) = if (a.1, a.0) <= (h.1, h.0) {
            (a, h)
        } else {
            (h, a)
        };
        let mut out = Vec::new();
        for y in start.1.max(r.y)..=end.1.min(r.bottom() - 1) {
            let first = if y == start.1 { start.0 } else { r.x };
            let last = if y == end.1 { end.0 } else { r.right() - 1 };
            let (first, last) = (first.max(r.x), last.min(r.right() - 1));
            if first <= last {
                out.push((y, first, last));
            }
        }
        out
    }
}

fn clamp(region: Rect, col: u16, row: u16) -> (u16, u16) {
    let right = region.right().saturating_sub(1).max(region.x);
    let bottom = region.bottom().saturating_sub(1).max(region.y);
    (col.clamp(region.x, right), row.clamp(region.y, bottom))
}

/// The pane a drag starting at (col, row) selects in, on the board:
/// document text, conversation, rest of the side panel, one Kanban
/// column, rest of the board, else the whole `screen`.
pub(crate) fn region_at(lay: &KanbanLayout, col: u16, row: u16, screen: Rect) -> Rect {
    let hit = |r: &Rect| r.contains(Position::new(col, row));
    let last = lay.columns.len().saturating_sub(1);
    // The line between two columns belongs to the one on its left.
    let column = lay.columns.iter().enumerate().find(|&(i, r)| {
        let line = u16::from(i < last);
        hit(&Rect {
            width: r.width + line,
            ..*r
        })
    });
    [lay.doc_area, lay.convo_area, lay.rhs_area]
        .into_iter()
        .find(hit)
        .or(column.map(|(_, r)| *r))
        .or(Some(lay.board_area).filter(hit))
        .unwrap_or(screen)
}

/// `first`, or the cell before it when that one holds a wide character
/// whose right half is `first`.
fn first_cell(buf: &Buffer, y: u16, first: u16, region_x: u16) -> u16 {
    if first > region_x
        && buf
            .cell(Position::new(first - 1, y))
            .is_some_and(|c| c.symbol().width() == 2)
    {
        first - 1
    } else {
        first
    }
}

/// A copy of `buf` to select in, without REVERSED: an earlier highlight
/// may still be drawn there.
pub(crate) fn freeze(buf: &Buffer) -> Buffer {
    let mut out = buf.clone();
    for cell in &mut out.content {
        cell.modifier.remove(Modifier::REVERSED);
    }
    out
}

/// Put the frozen frame's cells back over the selection's pane. A drag
/// that is still a click shows live content.
pub(crate) fn draw_frozen(buf: &mut Buffer, sel: &Selection) {
    let Some(frozen) = sel.frozen.as_ref().filter(|_| !sel.is_click()) else {
        return;
    };
    for at in sel
        .region
        .intersection(buf.area)
        .intersection(frozen.area)
        .positions()
    {
        buf[at] = frozen[at].clone();
    }
}

/// Whether the selected cells of `live` still show the frozen text.
pub(crate) fn still_matches(live: &Buffer, sel: &Selection) -> bool {
    let Some(frozen) = &sel.frozen else {
        return true;
    };
    sel.rows(frozen.area).into_iter().all(|(y, first, last)| {
        (first_cell(frozen, y, first, sel.region.x)..=last).all(|x| {
            let at = Position::new(x, y);
            live.cell(at).map(|c| c.symbol()) == frozen.cell(at).map(|c| c.symbol())
        })
    })
}

/// The selected text of `buf`: each row's cells, trailing spaces
/// trimmed, rows joined with '\n'. A wide character is copied once
/// (ratatui keeps a blank cell after it).
pub(crate) fn selected_text(buf: &Buffer, sel: &Selection) -> String {
    let mut lines = Vec::new();
    for (y, first, last) in sel.rows(buf.area) {
        let first = first_cell(buf, y, first, sel.region.x);
        let mut line = String::new();
        let mut skip = 0;
        for x in first..=last {
            if skip > 0 {
                skip -= 1;
                continue;
            }
            if let Some(cell) = buf.cell(Position::new(x, y)) {
                let s = cell.symbol();
                line.push_str(s);
                skip = s.width().saturating_sub(1);
            }
        }
        lines.push(line.trim_end_matches(' ').to_string());
    }
    lines.join("\n")
}

/// Show the selection by flipping REVERSED on its cells. A drag that is
/// still a click shows nothing.
pub(crate) fn highlight(buf: &mut Buffer, sel: &Selection) {
    if sel.is_click() {
        return;
    }
    for (y, first, last) in sel.rows(buf.area) {
        for x in first_cell(buf, y, first, sel.region.x)..=last {
            if let Some(cell) = buf.cell_mut(Position::new(x, y)) {
                cell.modifier.toggle(Modifier::REVERSED);
            }
        }
    }
}

/// Standard base64 (RFC 4648) with padding.
pub(crate) fn base64(bytes: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The OSC 52 sequence that puts `text` on the clipboard. Plain, never
/// wrapped for tmux: tmux with set-clipboard on accepts it and passes it
/// on to the terminal (plan D6).
pub(crate) fn osc52(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", base64(text.as_bytes()))
}

/// Send `text` to the terminal's clipboard. Errors are ignored: a
/// terminal that refuses OSC 52 just keeps its clipboard.
pub(crate) fn send_to_clipboard(text: &str) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(osc52(text).as_bytes());
    let _ = out.flush();
}

/// Inside orchestra's own tmux server, make sure tmux accepts OSC 52 from
/// the TUI and forwards it (agent sessions set the same in
/// session::apply_tmux_setup). Runs in a thread: tmux may be slow.
pub(crate) fn ensure_tmux_clipboard() {
    if std::env::var_os("TMUX").is_none() || !crate::tmux::env_matches_socket() {
        return;
    }
    std::thread::spawn(|| {
        let _ = crate::tmux::cmd(["set-option", "-s", "set-clipboard", "on"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The text of a drag from `from` to `to` over the whole of `lines`.
    fn drag_text(lines: &[&str], from: (u16, u16), to: (u16, u16)) -> String {
        let buf = Buffer::with_lines(lines.iter().copied());
        let mut sel = Selection::new(from.0, from.1, buf.area);
        sel.drag_to(to.0, to.1);
        selected_text(&buf, &sel)
    }

    #[test]
    fn base64_matches_rfc4648_vectors() {
        for (plain, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
            ("héllo\n", "aMOpbGxvCg=="),
        ] {
            assert_eq!(base64(plain.as_bytes()), encoded, "{plain:?}");
        }
    }

    #[test]
    fn osc52_is_plain_and_bel_terminated() {
        let s = osc52("hi");
        assert_eq!(s, "\x1b]52;c;aGk=\x07");
        assert!(!s.starts_with("\x1bP"));
    }

    #[test]
    fn single_row_selection_trims_trailing_spaces() {
        let text = drag_text(&["hello world   ", "second"], (6, 0), (13, 0));
        assert_eq!(text, "world");
    }

    #[test]
    fn multi_row_selection_is_linewise() {
        let text = drag_text(&["abc def", "ghi jkl", "mno pqr"], (4, 0), (2, 2));
        assert_eq!(text, "def\nghi jkl\nmno");
    }

    #[test]
    fn backwards_drag_selects_the_same_text() {
        let text = drag_text(&["abc def", "ghi jkl", "mno pqr"], (2, 2), (4, 0));
        assert_eq!(text, "def\nghi jkl\nmno");
    }

    #[test]
    fn selection_is_clipped_to_its_region() {
        let buf = Buffer::with_lines(["left | right", "LEFT | RIGHT"]);
        let mut sel = Selection::new(7, 0, Rect::new(7, 0, 5, 2));
        sel.drag_to(0, 1);
        assert_eq!(sel.head, (7, 1));
        assert_eq!(selected_text(&buf, &sel), "right\nR");
        sel.drag_to(40, 1);
        assert_eq!(selected_text(&buf, &sel), "right\nRIGHT");
    }

    #[test]
    fn wide_characters_are_copied_once() {
        assert_eq!(drag_text(&["日本語 ok"], (0, 0), (8, 0)), "日本語 ok");
    }

    #[test]
    fn right_half_of_a_wide_character_selects_all_of_it() {
        assert_eq!(drag_text(&["日本 ok"], (1, 0), (6, 0)), "日本 ok");
        // The same for a backwards drag that ends there.
        assert_eq!(drag_text(&["日本 ok"], (6, 0), (1, 0)), "日本 ok");
        let mut buf = Buffer::with_lines(["日本 ok"]);
        let mut sel = Selection::new(1, 0, buf.area);
        sel.drag_to(6, 0);
        highlight(&mut buf, &sel);
        assert!(buf[(0, 0)].modifier.contains(Modifier::REVERSED));
        // A character that starts outside the pane stays out.
        let mut sel = Selection::new(1, 0, Rect::new(1, 0, 6, 1));
        sel.drag_to(6, 0);
        assert_eq!(selected_text(&buf, &sel), " 本 ok");
    }

    #[test]
    fn still_matches_compares_only_the_selected_cells() {
        let pressed = Buffer::with_lines(["abcdef", "ghijkl"]);
        let mut sel = Selection::new(2, 0, pressed.area);
        sel.drag_to(4, 0);
        assert!(still_matches(&pressed, &sel), "nothing frozen");
        sel.frozen = Some(freeze(&pressed));
        assert!(still_matches(
            &Buffer::with_lines(["XbcdeX", "XXXXXX"]),
            &sel
        ));
        assert!(!still_matches(
            &Buffer::with_lines(["abcXef", "ghijkl"]),
            &sel
        ));
        assert!(!still_matches(&Buffer::with_lines(["abc"]), &sel));
    }

    #[test]
    fn frozen_frame_drops_the_old_highlight_and_stays_in_its_pane() {
        let mut old = Buffer::with_lines(["abcdef"]);
        let mut sel = Selection::new(0, 0, old.area);
        sel.drag_to(5, 0);
        highlight(&mut old, &sel);
        let mut sel = Selection::new(0, 0, Rect::new(0, 0, 3, 1));
        sel.frozen = Some(freeze(&old));
        let mut live = Buffer::with_lines(["uvwxyz"]);
        draw_frozen(&mut live, &sel);
        assert_eq!(live, Buffer::with_lines(["uvwxyz"]), "still a click");
        sel.drag_to(2, 0);
        draw_frozen(&mut live, &sel);
        assert_eq!(live, Buffer::with_lines(["abcxyz"]));
    }

    #[test]
    fn tiny_drag_is_a_click() {
        let mut sel = Selection::new(5, 3, Rect::new(0, 0, 80, 24));
        sel.drag_to(6, 3);
        assert!(sel.is_click());
        sel.drag_to(7, 3);
        assert!(!sel.is_click());
        sel.drag_to(5, 4);
        assert!(!sel.is_click());
    }

    #[test]
    fn highlight_flips_reversed_only_on_selected_cells() {
        let mut buf = Buffer::with_lines(["abcdef", "ghijkl"]);
        let plain = buf.clone();
        let mut sel = Selection::new(2, 0, buf.area);
        highlight(&mut buf, &sel);
        assert_eq!(buf, plain);
        sel.drag_to(1, 1);
        highlight(&mut buf, &sel);
        for y in 0..2 {
            for x in 0..6 {
                let selected = if y == 0 { x >= 2 } else { x <= 1 };
                assert_eq!(
                    buf[(x, y)].modifier.contains(Modifier::REVERSED),
                    selected,
                    "({x},{y})"
                );
            }
        }
    }

    #[test]
    fn region_at_prefers_the_innermost_pane() {
        let lay = KanbanLayout {
            board_area: Rect::new(0, 0, 40, 20),
            columns: vec![Rect::new(0, 0, 19, 20), Rect::new(20, 0, 20, 20)],
            rhs_area: Rect::new(41, 0, 39, 20),
            convo_area: Rect::new(42, 2, 37, 10),
            doc_area: Rect::default(),
            ..Default::default()
        };
        let screen = Rect::new(0, 0, 80, 24);
        assert_eq!(region_at(&lay, 10, 5, screen), lay.columns[0]);
        assert_eq!(region_at(&lay, 20, 5, screen), lay.columns[1]);
        // The line between two columns goes to the one on its left.
        assert_eq!(region_at(&lay, 19, 5, screen), lay.columns[0]);
        // Right of the last column there is no such line.
        assert_eq!(region_at(&lay, 40, 5, screen), screen);
        assert_eq!(region_at(&lay, 50, 4, screen), lay.convo_area);
        assert_eq!(region_at(&lay, 50, 15, screen), lay.rhs_area);
        assert_eq!(region_at(&lay, 10, 22, screen), screen);
    }
}
