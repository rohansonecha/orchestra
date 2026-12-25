// web/state.rs — `GET /api/v2/state`: every project, task and chat.

use serde_json::{json, Value};

use super::Resp;

pub fn get() -> Resp {
    Resp::json(&value())
}

/// The body of `GET state`. Events send it too, so it is shared for a second.
pub fn value() -> Value {
    json!({})
}

/// The next `value` is read afresh.
pub fn invalidate() {}
