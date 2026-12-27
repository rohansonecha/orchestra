// question.rs — A question an orchestrator asked Rohan with `orchestra
// project ask`. It is open until he writes to that orchestrator. What he
// sends through orchestra removes it at once (Db::outbox_add, `orchestra
// project tell`); what he types in its terminal is found in the transcript.

use std::collections::HashMap;
use std::io::{BufRead, Read, Seek, SeekFrom};
use std::path::Path;
use std::time::UNIX_EPOCH;

use serde_json::Value;

use crate::db::Db;
use crate::history::{Block, ClaudeLog, CodexLog, Log, Mark, PiLog, Reader, Role};
use crate::session::{Backend, Segment, Session};
use crate::switch;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub text: String,
    /// When it was asked, unix seconds.
    pub at: u64,
}

/// How much of a transcript's end is read for an answer.
const TAIL: u64 = 256 * 1024;

/// The open questions of `sessions`, by session id. Answered ones are removed.
pub fn open(db: &Db, sessions: &[Session]) -> rusqlite::Result<HashMap<String, Ask>> {
    let mut asks = db.asks()?;
    asks.retain(|id, ask| {
        let Some(s) = sessions.iter().find(|s| &s.id == id) else {
            return false;
        };
        if !answered_since(s, ask.at) {
            return true;
        }
        let _ = db.remove_ask_at(id, ask.at);
        false
    });
    Ok(asks)
}

/// Whether Rohan wrote to the agent of `sess` after `at`.
fn answered_since(sess: &Session, at: u64) -> bool {
    let Some(path) = switch::native_transcript(sess) else {
        return false;
    };
    // After a model switch it begins with what was said before.
    let copied = sess.segments.last().map_or(0, |seg: &Segment| seg.seed);
    answered_in(sess.backend, &path, copied, at).unwrap_or(false)
}

fn answered_in(backend: Backend, path: &Path, copied: usize, at: u64) -> std::io::Result<bool> {
    let mut f = std::fs::File::open(path)?;
    let meta = f.metadata()?;
    let written = meta.modified()?.duration_since(UNIX_EPOCH);
    if written.is_ok_and(|w| w.as_secs() < at) {
        return Ok(false);
    }
    let tail = meta.len().saturating_sub(TAIL);
    let own = copied_end(backend, path, copied)?;
    f.seek(SeekFrom::Start(tail.max(own)))?;
    let mut bytes = Vec::new();
    f.read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    // The first line is cut off, unless the copied ones end right before it.
    let lines: Vec<Value> = text
        .lines()
        .skip(usize::from(tail > own))
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let (log, held) = read(backend, &lines);
    let later = |m: &Mark| m.at.is_some_and(|t| t > at);
    let said = log.msgs.iter().zip(&log.marks).any(|(msg, marks)| {
        msg.role == Role::User
            && msg
                .blocks
                .iter()
                .zip(marks)
                .any(|(b, m)| matches!(b, Block::Text(t) if later(m) && is_rohans(t)))
    });
    Ok(said || held.iter().any(|(m, t)| later(m) && is_rohans(t)))
}

/// Where the first `copied` messages (pi) or lines of `path` end.
fn copied_end(backend: Backend, path: &Path, copied: usize) -> std::io::Result<u64> {
    let (mut end, mut found) = (0, 0);
    if copied == 0 {
        return Ok(end);
    }
    let mut lines = std::io::BufReader::new(std::fs::File::open(path)?);
    let mut line = Vec::new();
    while found < copied && lines.read_until(b'\n', &mut line)? > 0 {
        end += line.len() as u64;
        let counts = backend != Backend::Pi
            || serde_json::from_slice::<Value>(&line).is_ok_and(|v| v["type"] == "message");
        found += usize::from(counts);
        line.clear();
    }
    Ok(end)
}

/// The conversation in `lines`, and the messages Claude Code took in whose
/// place is not known yet.
fn read(backend: Backend, lines: &[Value]) -> (Log, Vec<(Mark, String)>) {
    match backend {
        Backend::Claude => {
            let mut log = ClaudeLog::new(Reader::Human, None);
            lines.iter().for_each(|l| log.line(l, 0));
            (log.log, log.held)
        }
        Backend::Codex => {
            let mut log = CodexLog::new(true, None);
            lines.iter().for_each(|l| log.line(l, 0));
            (log.log, Vec::new())
        }
        Backend::Pi => {
            let mut log = PiLog::new(0, true, None);
            log.branch(lines, |_| 0);
            (log.log, Vec::new())
        }
    }
}

/// Whether a user message is from Rohan, not a notice of orchestra or of the
/// agent program itself.
fn is_rohans(text: &str) -> bool {
    let t = text.trim_start();
    if t.starts_with("[orchestra") {
        // As `lead::relay_text` writes them.
        return t.starts_with("[orchestra] Rohan:") || t.starts_with("[orchestra] Rohan, via ");
    }
    // Claude Code writes the last one when a turn is stopped with Esc.
    !(t.is_empty() || t.starts_with('<') || t.starts_with("[Request interrupted by user"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 2026-01-02T03:04:05Z.
    const AT: u64 = 1767323045;

    fn time(at: u64) -> String {
        chrono::DateTime::from_timestamp(at as i64, 0)
            .unwrap()
            .to_rfc3339()
    }

    fn line(backend: Backend, nr: usize, role: &str, text: &str, at: u64) -> Value {
        let ts = time(at);
        match backend {
            Backend::Claude => json!({"type": role, "timestamp": ts, "uuid": format!("u{nr}"),
                "message": {"role": role, "content": [{"type": "text", "text": text}]}}),
            Backend::Codex => json!({"type": "response_item", "timestamp": ts,
                "payload": {"type": "message", "role": role,
                    "content": [{"type": "input_text", "text": text}]}}),
            Backend::Pi => {
                let parent = nr.checked_sub(1).map(|n| n.to_string());
                json!({"type": "message", "id": nr.to_string(), "parentId": parent,
                    "timestamp": ts,
                    "message": {"role": role, "content": [{"type": "text", "text": text}]}})
            }
        }
    }

    /// Whether `said` (role, text, seconds after the question) answers it.
    fn answers(backend: Backend, copied: usize, said: &[(&str, &str, i64)]) -> bool {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("t.jsonl");
        let text: String = said
            .iter()
            .enumerate()
            .map(|(i, (role, text, after))| {
                let at = AT.checked_add_signed(*after).unwrap();
                format!("{}\n", line(backend, i, role, text, at))
            })
            .collect();
        std::fs::write(&path, text).unwrap();
        answered_in(backend, &path, copied, AT).unwrap()
    }

    #[test]
    fn only_rohans_words_answer() {
        for (text, his) in [
            ("yes", true),
            ("[orchestra] Rohan: \"yes\"", true),
            (
                "[orchestra] Rohan, via the web project orchestrator: \"yes\"",
                true,
            ),
            ("[orchestra] plan.md waits for you", false),
            ("[orchestra] Rohan moved the card", false),
            (crate::history::COMPACTED, false),
            ("<task-notification>done</task-notification>", false),
            ("[Request interrupted by user]", false),
            ("", false),
        ] {
            assert_eq!(is_rohans(text), his, "{text}");
        }
    }

    #[test]
    fn an_old_message_is_no_answer() {
        let b = Backend::Claude;
        assert!(!answers(
            b,
            0,
            &[("user", "go", -9), ("assistant", "Which?", 1)]
        ));
        assert!(!answers(b, 0, &[("user", "in the same second", 0)]));
        assert!(answers(b, 0, &[("user", "go", -9), ("user", "red", 5)]));
        // Not written to since the question.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("t.jsonl");
        std::fs::write(&path, format!("{}\n", line(b, 0, "user", "x", AT + 5))).unwrap();
        let later = crate::session::unix_now() + 60;
        assert!(!answered_in(b, &path, 0, later).unwrap());
    }

    #[test]
    fn each_backend() {
        for b in [Backend::Claude, Backend::Codex, Backend::Pi] {
            let ask = ("assistant", "Which?", 0);
            assert!(answers(b, 0, &[ask, ("user", "red", 5)]), "{b:?}");
            assert!(!answers(b, 0, &[ask, ("assistant", "red", 5)]), "{b:?}");
            assert!(!answers(b, 0, &[ask, ("user", "[orchestra] moved", 5)]));
            // Copied in by a model switch, which stamps it with its own time.
            let copied = [("user", "go", 5), ("assistant", "Which?", 5)];
            assert!(!answers(b, 2, &copied), "{b:?}");
            // A long transcript is read from its end.
            let long = "x".repeat(200_000);
            let mut said = vec![("assistant", long.as_str(), 1), ("assistant", &long, 2)];
            assert!(!answers(b, 0, &said), "{b:?}");
            said.push(("user", "red", 5));
            assert!(answers(b, 0, &said), "{b:?}");
        }
    }
}
