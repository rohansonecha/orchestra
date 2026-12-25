# crossterm 0.28.1, patched for orchestra

This is crossterm 0.28.1 from crates.io with one file changed, `src/event/source/unix/mio.rs` (plus the rustix `event` feature in `Cargo.toml`). It is used through `[patch.crates-io]` in `tui/Cargo.toml`.

It is a member of the workspace in `tui/Cargo.toml`, so `Cargo.toml` also turns clippy off (`[lints.clippy.all]`) and `rustfmt.toml` turns formatting off. Its dev dependencies, its `[[example]]` entries and the `examples` folder are removed: nothing here builds them, and they would fill `tui/Cargo.lock`.

## The bug

The Unix event reader reads the terminal in a loop until a read fails with `WouldBlock`. The terminal file descriptor is blocking, so that never happens: once the bytes read so far don't make a complete event, the next `read()` blocks until more input arrives, ignoring the poll timeout. The program's main loop stops, so nothing is redrawn and no keys are handled.

Usually each keypress completes an event, so this goes unnoticed. But after a bracketed-paste start (`ESC[200~`) without its end marker (`ESC[201~`), the parser treats all further input as part of the paste, and the reader blocks on every read. orchestra's session list froze this way until the user pasted something, which supplied the missing end marker.

## The patch

1. The read loop only reads again when `poll()` says the terminal has bytes waiting, so it returns to the caller's poll timeout instead of blocking.
2. If an escape sequence is still incomplete 500 ms after its last byte, the parser gives up on it: a bracketed paste is delivered as received, and anything else (a mouse report cut off after `ESC[<`, for example) is dropped. Otherwise a lost end would swallow all later input, including arrows and Ctrl+C. It does not give up while more bytes are already waiting, because the program may have been stalled. It asks the terminal for them after it finds the time is up: an answer from before its wait can be out of date. Test: `tests/key_burst.sh`.
3. When the terminal has hung up, reading events returns an error. Before, the read loop spun at full CPU for ever if SIGHUP did not end the process.
4. Before it waits, the reader asks the terminal whether bytes are already there. mio reports the terminal only when new bytes arrive, and the reader returns after one read of at most 1,024 bytes, so the rest of a larger burst of keys stayed unread until the next key. The terminal is also handled after the resize signal, so neither hides the other. Test: `tests/key_burst.sh`.

To update crossterm, replace this directory with the new version and reapply all four changes, or drop the patch once upstream fixes the reader.
