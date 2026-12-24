// web/events.rs — `GET /api/v2/events`: the state and one chat, sent when
// they change (server-sent events).

use std::net::TcpStream;

use super::Req;

/// Writes to `stream` until the page goes away.
pub fn stream(_req: &Req, _stream: TcpStream) -> std::io::Result<()> {
    Ok(())
}
