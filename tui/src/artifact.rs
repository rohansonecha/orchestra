// artifact.rs — Pages and small apps that agents publish, each on its own
// Sailbox (docs/web-gui.md, skills/artifacts.md).

use serde_json::Value;

use crate::db::Db;

/// The artifacts that have not ended, as docs/web-gui.md's `Artifact`.
pub fn list(_db: &Db) -> Vec<Value> {
    Vec::new()
}

/// `{url, status}` of an artifact, its Sailbox started again if it ended.
pub fn open(_db: &Db, _id: &str) -> Result<Value, String> {
    Err("not built yet".into())
}

/// End the artifact and its Sailbox.
pub fn delete(_db: &Db, _id: &str) -> Result<(), String> {
    Err("not built yet".into())
}
