// view_state.rs — Where the user was when orchestra last closed: list or
// board, the board's project and column, and the selected task or row.
// Saved to ~/.orchestra/view.json whenever it changes, restored on start.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::paths;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ViewState {
    /// "kanban" or "agent".
    #[serde(default)]
    pub mode: String,
    /// Board project filter; None = all projects.
    #[serde(default)]
    pub project: Option<String>,
    /// Board column (phase key).
    #[serde(default)]
    pub phase: Option<String>,
    /// Selected board task (session id).
    #[serde(default)]
    pub task: Option<String>,
    /// Selected list row: `session:<id>` or `<backend>:<id>`.
    #[serde(default)]
    pub row: Option<String>,
    /// Task open in the focus view (task id).
    #[serde(default)]
    pub focus: Option<String>,
    /// The chosen agent of the selected task: `session:<id>`. Older files
    /// may hold `doc:<key>`.
    #[serde(default)]
    pub tab: Option<String>,
    /// Key of the document open in the task's document viewer; None when closed.
    #[serde(default)]
    pub doc: Option<String>,
    /// Hidden columns (such as Done) are shown on the board.
    #[serde(default)]
    pub show_hidden: bool,
}

pub fn file() -> std::path::PathBuf {
    paths::state_dir().join("view.json")
}

pub fn load_from(path: &Path) -> ViewState {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Write atomically, so a crash mid-write never leaves a broken file.
pub fn save_to(path: &Path, v: &ViewState) {
    let Ok(s) = serde_json::to_string_pretty(v) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, s).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

/// Start a thread that writes each view it is sent to `path`, skipping
/// to the newest when several are queued, so moving around the board
/// never waits on the disk (home is NFS).
pub fn spawn_saver(path: std::path::PathBuf) -> std::sync::mpsc::Sender<ViewState> {
    let (tx, rx) = std::sync::mpsc::channel::<ViewState>();
    std::thread::spawn(move || {
        while let Ok(mut v) = rx.recv() {
            while let Ok(newer) = rx.try_recv() {
                v = newer;
            }
            save_to(&path, &v);
        }
    });
    tx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_tolerates_missing_or_bad_files() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("view.json");
        assert_eq!(load_from(&f), ViewState::default());
        let v = ViewState {
            mode: "kanban".into(),
            project: Some("Orchestra".into()),
            phase: Some("plan".into()),
            task: Some("840ff29f".into()),
            row: None,
            focus: Some("t1".into()),
            tab: Some("session:s1".into()),
            doc: Some("plan".into()),
            show_hidden: true,
        };
        save_to(&f, &v);
        assert_eq!(load_from(&f), v);
        std::fs::write(&f, "{not json").unwrap();
        assert_eq!(load_from(&f), ViewState::default());
    }
}
