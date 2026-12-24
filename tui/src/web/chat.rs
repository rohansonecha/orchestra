// web/chat.rs — One chat: what was said, what its terminal shows, and keys
// typed into it.

use serde_json::Value;

use super::{Req, Resp};

pub fn get(_req: &Req, _id: &str) -> Resp {
    Resp::err(501, "not built yet")
}

/// The body of `GET chats/<id>`; events send it too.
pub fn value(_id: &str, _limit: usize) -> Option<Value> {
    None
}

pub fn screen(_id: &str) -> Resp {
    Resp::err(501, "not built yet")
}

pub fn keys(_req: &Req, _id: &str) -> Resp {
    Resp::err(501, "not built yet")
}

pub fn interrupt(_id: &str) -> Resp {
    Resp::err(501, "not built yet")
}
