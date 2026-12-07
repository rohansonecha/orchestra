// docwatch.rs — Tell a task's orchestrator when a worker hands a document
// back. Workers report by rewriting their document's status line
// (`> status: done; waiting_for: orchestrator; round: 1`); without a
// notice the orchestrator, idle between turns, never looks.
//
// The TUI checks every few seconds. A status line that waits for the
// orchestrator, or says blocked, is sent once (db doc_notices remembers
// the line told), and a stopped orchestrator is resumed to receive it.

use std::path::Path;

use crate::docs::{self, DocStatus};

/// Documents whose status lines changed less than this long ago may be
/// told about on first sight (a TUI that was not running missed them);
/// older ones are taken as already handled.
pub const FRESH_SECS: u64 = 24 * 3600;

/// The notice for a document's status, or None when it is not for the
/// orchestrator or was already told (`told` is the line last sent).
pub fn notice_for(file: &str, st: &DocStatus, told: Option<&str>) -> Option<(String, String)> {
    let line = format!("{}; {}; {}", st.state, st.waiting_for, st.round);
    let for_orchestrator = st.waiting_for == "orchestrator" || st.state == "blocked";
    if !for_orchestrator || told == Some(line.as_str()) {
        return None;
    }
    let what = if st.state == "blocked" {
        format!("{file} says blocked (waiting for {}, round {})", st.waiting_for, st.round)
    } else {
        format!("{file} is {} and waiting for you (round {})", st.state, st.round)
    };
    Some((line, format!("[orchestra] {what}. Run orchestra task status, read {file}, and carry on.")))
}

/// Whether a file changed within `FRESH_SECS` of `now`.
pub fn fresh(path: &Path, now: u64) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .is_some_and(|d| now.saturating_sub(d.as_secs()) < FRESH_SECS)
}

/// Every notice due for `task_id`'s documents in `dir`: (doc key, line,
/// notice text).
pub fn due(dir: &Path, told: impl Fn(&str) -> Option<String>, now: u64) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    for d in &docs::DOCS {
        let p = dir.join(d.file);
        let Some(st) = docs::read_status(&p) else { continue };
        let prev = told(d.key);
        // Never told about this document: only if it changed recently.
        if prev.is_none() && !fresh(&p, now) {
            continue;
        }
        if let Some((line, text)) = notice_for(d.file, &st, prev.as_deref()) {
            out.push((d.key.to_string(), line, text));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(state: &str, w: &str, round: u32) -> DocStatus {
        DocStatus { state: state.into(), waiting_for: w.into(), round }
    }

    #[test]
    fn only_hand_backs_and_blocks_are_told_once() {
        assert!(notice_for("impl-plan.md", &st("in_progress", "implementer", 1), None).is_none());
        assert!(notice_for("plan.md", &st("ready", "rohan", 0), None).is_none());
        let (line, text) = notice_for("impl-plan.md", &st("done", "orchestrator", 1), None).unwrap();
        assert!(text.contains("impl-plan.md is done and waiting for you (round 1)"), "{text}");
        assert!(notice_for("impl-plan.md", &st("done", "orchestrator", 1), Some(&line)).is_none());
        assert!(notice_for("review.md", &st("done", "orchestrator", 2), Some(&line)).is_some(), "a new round is told again");
        assert!(notice_for("test-plan.md", &st("blocked", "tester", 1), None).unwrap().1.contains("says blocked"));
    }

    #[test]
    fn due_reads_the_documents() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("impl-plan.md"), "> status: done; waiting_for: orchestrator; round: 1\n# x\n").unwrap();
        std::fs::write(d.path().join("plan.md"), "> status: ready; waiting_for: rohan; round: 0\n").unwrap();
        let now = crate::session::unix_now();
        let got = due(d.path(), |_| None, now);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "impl-plan");
        // Already told: nothing.
        assert!(due(d.path(), |k| (k == "impl-plan").then(|| got[0].1.clone()), now).is_empty());
        // Stale and never told: taken as handled.
        assert!(due(d.path(), |_| None, now + FRESH_SECS + 10).is_empty());
    }
}
