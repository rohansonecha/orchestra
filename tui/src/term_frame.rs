//! Each frame reaches the terminal as one write, and a visible cursor is
//! always at the input.
//!
//! ratatui's own order is: changed cells, show the cursor, move the cursor,
//! with a separate write for the last two. In between, the cursor is visible
//! after the last cell drawn: beside the spinner, or several columns past
//! the input after deleting a word. A slow link can stop right there.
//!
//! `FrameBackend` collects the whole frame in memory instead. When ratatui
//! flushes it, at the end of `Terminal::draw`, it is sent in this order:
//!
//! ```text
//! begin sync · hide · cells · move · show · end sync
//! ```
//!
//! So wherever the bytes stop, the cursor is hidden or at the input. The
//! synchronized update (DEC mode 2026) makes the terminal paint only the
//! finished frame. iTerm2 gives up on an update after one second, so it is
//! opened only around bytes that are ready to go. A frame that changes
//! nothing writes nothing.

use std::cell::RefCell;
use std::io::{self, Write};
use std::rc::Rc;

use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::queue;
use crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};
use ratatui::backend::{Backend, ClearType, CrosstermBackend, WindowSize};
use ratatui::buffer::Cell;
use ratatui::layout::{Position, Size};

/// The frame being built. Shared because `CrosstermBackend` keeps its
/// writer private.
#[derive(Clone, Default)]
struct Pending(Rc<RefCell<Vec<u8>>>);

impl Write for Pending {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Cursor {
    visible: bool,
    at: Position,
}

/// A ratatui backend that sends each frame to `out` as one write.
pub(crate) struct FrameBackend<W: Write> {
    /// Encodes cells into `pending`.
    encoder: CrosstermBackend<Pending>,
    pending: Pending,
    out: W,
    cursor: Cursor,
    /// The cursor as last sent; None before the first frame.
    sent_cursor: Option<Cursor>,
}

impl<W: Write> FrameBackend<W> {
    /// `out` should be unbuffered: a buffer smaller than a frame splits it.
    pub(crate) fn new(out: W) -> Self {
        let pending = Pending::default();
        Self {
            encoder: CrosstermBackend::new(pending.clone()),
            pending,
            out,
            cursor: Cursor {
                visible: true,
                at: Position::ORIGIN,
            },
            sent_cursor: None,
        }
    }
}

/// Standard output without Rust's 1 KB line buffer, which would cut larger
/// frames into several writes.
pub(crate) fn unbuffered_stdout() -> io::Result<std::fs::File> {
    use std::os::fd::AsFd;
    Ok(io::stdout().as_fd().try_clone_to_owned()?.into())
}

impl<W: Write> Backend for FrameBackend<W> {
    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        // The encoder writes color resets even for no cells at all.
        let mut content = content.peekable();
        if content.peek().is_none() {
            return Ok(());
        }
        self.encoder.draw(content)
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        self.cursor.visible = false;
        Ok(())
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        self.cursor.visible = true;
        Ok(())
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        Ok(self.cursor.at)
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        self.cursor.at = position.into();
        Ok(())
    }

    fn clear(&mut self) -> io::Result<()> {
        self.clear_region(ClearType::All)
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        // Some clears start at the cursor, whose moves are not in `pending`.
        self.encoder.set_cursor_position(self.cursor.at)?;
        self.encoder.clear_region(clear_type)
    }

    fn size(&self) -> io::Result<Size> {
        self.encoder.size()
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        self.encoder.window_size()
    }

    /// Send the frame. `Terminal::draw` calls this last, once the cursor is
    /// in place; nothing else does.
    fn flush(&mut self) -> io::Result<()> {
        let cells = std::mem::take(&mut *self.pending.0.borrow_mut());
        if cells.is_empty() && self.sent_cursor == Some(self.cursor) {
            return Ok(());
        }
        let mut frame = Vec::with_capacity(cells.len() + 40);
        queue!(frame, BeginSynchronizedUpdate, Hide)?;
        frame.extend_from_slice(&cells);
        if self.cursor.visible {
            queue!(frame, MoveTo(self.cursor.at.x, self.cursor.at.y), Show)?;
        }
        queue!(frame, EndSynchronizedUpdate)?;
        self.out.write_all(&frame)?;
        self.out.flush()?;
        self.sent_cursor = Some(self.cursor);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;
    use ratatui::style::Style;
    use ratatui::{Terminal, TerminalOptions, Viewport};

    /// Keeps every write apart, to see what reaches the terminal together.
    #[derive(Clone, Default)]
    struct Writes(Rc<RefCell<Vec<String>>>);

    impl Write for Writes {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let s = String::from_utf8(buf.to_vec()).unwrap();
            self.0.borrow_mut().push(s);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct Screen {
        term: Terminal<FrameBackend<Writes>>,
        writes: Writes,
    }

    impl Screen {
        fn new() -> Self {
            let writes = Writes::default();
            let viewport = Viewport::Fixed(Rect::new(0, 0, 60, 3));
            let term = Terminal::with_options(
                FrameBackend::new(writes.clone()),
                TerminalOptions { viewport },
            )
            .unwrap();
            Self { term, writes }
        }

        /// Draw a spinner line and a reply box holding `reply`, with the
        /// cursor at `cursor` (hidden when None); returns the writes.
        fn draw(&mut self, glyph: &str, reply: &str, cursor: Option<u16>) -> Vec<String> {
            self.term
                .draw(|f| {
                    let b = f.buffer_mut();
                    b.set_string(0, 0, format!(" {glyph} Working…"), Style::default());
                    b.set_string(0, 2, reply, Style::default());
                    if let Some(x) = cursor {
                        f.set_cursor_position((x, 2));
                    }
                })
                .unwrap();
            std::mem::take(&mut self.writes.0.borrow_mut())
        }
    }

    const BEGIN: &str = "\x1b[?2026h\x1b[?25l";
    const END: &str = "\x1b[?25h\x1b[?2026l";

    /// One write that shows the cursor only after moving it to `col`
    /// (1-based) on the reply row, with nothing drawn in between.
    #[track_caller]
    fn assert_frame(writes: &[String], col: u16) {
        assert_eq!(writes.len(), 1, "{writes:?}");
        let w = &writes[0];
        assert!(w.starts_with(BEGIN), "{w:?}");
        assert!(w.ends_with(&format!("\x1b[3;{col}H{END}")), "{w:?}");
        assert_eq!(w.matches("\x1b[?25h").count(), 1, "{w:?}");
    }

    #[test]
    fn a_frame_is_one_write_that_shows_the_cursor_only_at_the_input() {
        let mut s = Screen::new();
        assert_frame(&s.draw("⠋", "fix the glitch", Some(14)), 15);
        // A spinner tick alone.
        let w = s.draw("⠙", "fix the glitch", Some(14));
        assert_frame(&w, 15);
        assert!(w[0].contains('⠙') && !w[0].contains("Working"), "{w:?}");
        // Deleting a word: the last cell drawn is past the input.
        assert_frame(&s.draw("⠙", "fix the       ", Some(8)), 9);
        // Inserting mid-line redraws the text after the input.
        assert_frame(&s.draw("⠙", "fix a the     ", Some(5)), 6);
        // Only the cursor moves.
        assert_frame(&s.draw("⠙", "fix a the     ", Some(2)), 3);
    }

    #[test]
    fn a_frame_larger_than_a_line_buffer_is_one_write() {
        let mut s = Screen::new();
        // Alternating colors cost several bytes a cell.
        s.term
            .draw(|f| {
                for (i, c) in f.buffer_mut().content.iter_mut().enumerate() {
                    c.set_symbol("x")
                        .set_fg(ratatui::style::Color::Indexed(i as u8));
                }
                f.set_cursor_position((1, 2));
            })
            .unwrap();
        let w = s.writes.0.borrow();
        assert!(w[0].len() > 1024, "{}", w[0].len());
        assert_frame(&w, 2);
    }

    #[test]
    fn an_unchanged_frame_writes_nothing() {
        let mut s = Screen::new();
        s.draw("⠋", "hi", Some(2));
        assert!(s.draw("⠋", "hi", Some(2)).is_empty());
        // Hiding the cursor is a change; staying hidden is not.
        let w = s.draw("⠋", "hi", None);
        assert_eq!(w, [format!("{BEGIN}\x1b[?2026l")]);
        assert!(s.draw("⠋", "hi", None).is_empty());
    }

    #[test]
    fn a_clear_goes_out_with_the_redraw() {
        let mut s = Screen::new();
        s.draw("⠋", "hi", Some(2));
        s.term.clear().unwrap();
        assert!(s.writes.0.borrow().is_empty());
        let w = s.draw("⠋", "hi", Some(2));
        assert_frame(&w, 3);
        assert!(w[0].contains("\x1b[J") && w[0].contains("Working"), "{w:?}");
    }
}
