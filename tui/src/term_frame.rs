//! Each frame is written to the terminal as one unit.
//!
//! ratatui writes a frame's changed cells first and moves the cursor to
//! its place (the reply box or prompt) afterwards. With the cursor visible,
//! it sits for a moment on the cell after the last one written: during a
//! spinner tick, the gap between the spinner and its label. iTerm2 paints
//! that moment, and the gap flickers. `begin` hides the cursor and starts a
//! synchronized update (DEC mode 2026); `end` finishes it, so the terminal
//! paints only the finished frame. Terminals without mode 2026 ignore it,
//! and the cursor is hidden for the whole frame except the few bytes
//! between ratatui showing it and moving it.

use std::io::{self, Write};

use crossterm::cursor::Hide;
use crossterm::queue;
use crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};

/// Start a frame: synchronized update on, cursor hidden. ratatui's
/// `Terminal::draw` shows the cursor again once it is in place.
pub(crate) fn begin<W: Write>(w: &mut W) -> io::Result<()> {
    queue!(w, BeginSynchronizedUpdate, Hide)
}

/// End a frame started with `begin` and send it.
pub(crate) fn end<W: Write>(w: &mut W) -> io::Result<()> {
    queue!(w, EndSynchronizedUpdate)?;
    w.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::CrosstermBackend;
    use ratatui::layout::Rect;
    use ratatui::style::Style;
    use ratatui::{Frame, Terminal, TerminalOptions, Viewport};
    use std::cell::RefCell;
    use std::rc::Rc;

    /// A writer whose bytes the test can read back: ratatui 0.28 keeps
    /// `CrosstermBackend::writer` private.
    #[derive(Clone, Default)]
    struct Shared(Rc<RefCell<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn draw(f: &mut Frame, glyph: &str) {
        f.buffer_mut()
            .set_string(0, 0, format!(" {glyph} Working…"), Style::default());
        f.set_cursor_position((2, 2));
    }

    #[test]
    fn spinner_tick_hides_cursor_inside_one_synchronized_frame() {
        let out = Shared::default();
        let mut term = Terminal::with_options(
            CrosstermBackend::new(out.clone()),
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, 20, 3)),
            },
        )
        .unwrap();
        term.draw(|f| draw(f, "⠋")).unwrap();
        out.0.borrow_mut().clear();

        begin(term.backend_mut()).unwrap();
        term.draw(|f| draw(f, "⠙")).unwrap();
        end(term.backend_mut()).unwrap();

        let out = String::from_utf8(out.0.borrow().clone()).unwrap();
        assert!(out.starts_with("\x1b[?2026h\x1b[?25l"), "{out:?}");
        assert!(out.ends_with("\x1b[?2026l"), "{out:?}");
        assert!(out.find("⠙").unwrap() < out.find("\x1b[?25h").unwrap());
        assert!(out.find("\x1b[?25l").unwrap() < out.find("⠙").unwrap());
        assert!(!out.contains("Working"), "{out:?}");
    }
}
