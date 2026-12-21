// keyboard.rs — the kitty keyboard protocol in orchestra's own screens.
//
// iTerm2 with Option set to "Normal" sends Option+Delete as a plain DEL,
// the same byte as Delete. With the kitty protocol's first flag
// ("disambiguate escape codes") it sends CSI 127;3u, which crossterm reads
// as Backspace + Alt, so Option+Delete deletes a word (line_edit.rs).
// The flag is popped while tmux owns the terminal and when orchestra exits.

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};

/// Push flag 1 (disambiguate escape codes).
pub const PUSH: &[u8] = b"\x1b[>1u";
/// Pop one entry off the terminal's flag stack.
pub const POP: &[u8] = b"\x1b[<1u";

static ON: AtomicBool = AtomicBool::new(false);

/// Turn the protocol on when the terminal supports it.
pub fn enable(out: &mut impl Write, supported: bool) -> io::Result<()> {
    if !supported || std::env::var_os("ORCHESTRA_NO_KITTY_KEYS").is_some() {
        return Ok(());
    }
    out.write_all(PUSH)?;
    out.flush()?;
    ON.store(true, Ordering::SeqCst);
    Ok(())
}

/// Before handing the terminal to another program (tmux attach).
pub fn suspend(out: &mut impl Write) -> io::Result<()> {
    if ON.load(Ordering::SeqCst) {
        out.write_all(POP)?;
        out.flush()?;
    }
    Ok(())
}

/// After getting the terminal back (and after re-entering the alternate screen).
pub fn resume(out: &mut impl Write) -> io::Result<()> {
    if ON.load(Ordering::SeqCst) {
        out.write_all(PUSH)?;
        out.flush()?;
    }
    Ok(())
}

/// On exit or panic, before leaving the alternate screen.
pub fn disable(out: &mut impl Write) -> io::Result<()> {
    if ON.swap(false, Ordering::SeqCst) {
        out.write_all(POP)?;
        out.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(f: impl FnOnce(&mut Vec<u8>) -> io::Result<()>) -> Vec<u8> {
        let mut out = Vec::new();
        f(&mut out).unwrap();
        out
    }

    // One test: the flag is global, so separate tests would race.
    #[test]
    fn push_and_pop_in_order() {
        std::env::remove_var("ORCHESTRA_NO_KITTY_KEYS");
        assert_eq!(written(suspend), b"", "suspend before enable");
        assert_eq!(written(|o| enable(o, false)), b"", "unsupported");
        assert_eq!(written(resume), b"", "resume while off");
        assert_eq!(written(|o| enable(o, true)), PUSH);
        assert_eq!(written(suspend), POP);
        assert_eq!(written(resume), PUSH);
        assert_eq!(written(disable), POP);
        assert_eq!(written(disable), b"", "disable twice");
        assert_eq!(written(resume), b"", "resume after disable");
    }
}
