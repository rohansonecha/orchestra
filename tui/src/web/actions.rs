// web/actions.rs — The requests of /api/v2 that change something.

use super::{Req, Resp};

/// `parts`: the decoded path after /api/v2/.
pub fn route(_req: &Req, _parts: &[&str]) -> Resp {
    Resp::err(404, "not found")
}
