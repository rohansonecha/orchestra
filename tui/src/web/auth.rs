// web/auth.rs — Who may use the server.

use super::{Req, Resp};

/// `None` when `req` may go on; else the answer that refuses it.
pub fn refuse(_req: &Req) -> Option<Resp> {
    None
}

/// The GUI's address on the tailnet, without a slash at the end.
pub fn base_url() -> Option<String> {
    None
}

/// The Tailscale login this machine belongs to.
pub fn owner() -> Option<String> {
    None
}
