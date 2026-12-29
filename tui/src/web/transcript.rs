// web/transcript.rs — A session's transcripts, followed as they grow. They
// reach tens of MB and an open chat asks twice a second, so only what was
// added since the last look is read.

use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::history::{ClaudeLog, ClaudeQueue, CodexLog, Log, Mark, PiLog, Reader};
use crate::message::Message;
use crate::session::{Backend, Segment, Session};
use crate::switch;

/// The longest text kept of a call or its output, in characters. The note
/// `history::cap` puts in the middle comes on top.
const MAX: usize = 3950;
/// How much before the end of what was read must be the same as before.
const TAIL: usize = 256;

enum Reading {
    Claude(Box<ClaudeLog>, ClaudeQueue),
    Codex(CodexLog),
    Pi(PiLog),
}

impl Reading {
    fn new(seg: &Segment) -> Self {
        match seg.backend {
            Backend::Claude => Reading::Claude(
                Box::new(ClaudeLog::new(Reader::Human, Some(MAX))),
                ClaudeQueue::default(),
            ),
            Backend::Codex => Reading::Codex(CodexLog::new(true, Some(MAX))),
            Backend::Pi => Reading::Pi(PiLog::new(seg.seed, true, Some(MAX))),
        }
    }
}

/// One transcript file, read up to `end`.
pub struct File {
    path: PathBuf,
    backend: Backend,
    seed: usize,
    log: Reading,
    /// Where the next line starts; a line without its end is not read yet.
    end: u64,
    /// Lines read.
    lines: usize,
    /// The last bytes before `end`.
    tail: Vec<u8>,
    /// Inode, size and time of the last change when it was read.
    seen: Option<(u64, u64, i64, i64)>,
}

impl File {
    fn new(seg: &Segment) -> Self {
        Self {
            path: PathBuf::from(&seg.path),
            backend: seg.backend,
            seed: seg.seed,
            log: Reading::new(seg),
            end: 0,
            lines: 0,
            tail: Vec::new(),
            seen: None,
        }
    }

    fn is(&self, seg: &Segment) -> bool {
        self.path.as_os_str() == seg.path.as_str()
            && self.backend == seg.backend
            && self.seed == seg.seed
    }

    fn start_over(&mut self) {
        *self = File::new(&Segment {
            backend: self.backend,
            model: None,
            path: self.path.to_string_lossy().into_owned(),
            seed: self.seed,
        });
    }

    /// Read what is new; true when there was something.
    fn follow(&mut self) -> std::io::Result<bool> {
        let mut f = match std::fs::File::open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let had = self.seen.is_some();
                self.start_over();
                return Ok(had);
            }
            Err(e) => return Err(e),
        };
        let m = f.metadata()?;
        let now = (m.ino(), m.len(), m.mtime(), m.mtime_nsec());
        if self.seen == Some(now) {
            return Ok(false);
        }
        // Agents only add lines. Anything else is another conversation.
        let same_file = self.seen.is_none_or(|s| s.0 == now.0) && m.len() >= self.end;
        if !same_file || !self.same_tail(&mut f)? {
            self.start_over();
        }
        f.seek(SeekFrom::Start(self.end))?;
        let mut new = Vec::new();
        f.read_to_end(&mut new)?;
        // Only whole lines; the rest comes with the next look.
        new.truncate(new.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1));
        if !self.take(&new) {
            // A new branch of a pi session: read the whole file as a tree.
            self.start_over();
            f.seek(SeekFrom::Start(0))?;
            let mut all = Vec::new();
            f.read_to_end(&mut all)?;
            all.truncate(all.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1));
            self.take(&all);
        }
        self.seen = Some(now);
        Ok(true)
    }

    fn same_tail(&self, f: &mut std::fs::File) -> std::io::Result<bool> {
        let mut now = vec![0; self.tail.len()];
        f.seek(SeekFrom::Start(self.end - self.tail.len() as u64))?;
        f.read_exact(&mut now)?;
        Ok(now == self.tail)
    }

    /// Take in whole lines that start at `end`. False: see `PiLog::line`.
    fn take(&mut self, new: &[u8]) -> bool {
        let mut at = self.end;
        let mut whole: Vec<(u64, Value)> = Vec::new();
        // The first read of a pi session looks at all its lines together.
        let first_pi = self.end == 0 && self.backend == Backend::Pi;
        for l in new.split_inclusive(|b| *b == b'\n') {
            let start = at;
            at += l.len() as u64;
            let own = self.lines >= self.seed;
            self.lines += 1;
            let v: Value = serde_json::from_slice(l).unwrap_or(Value::Null);
            match &mut self.log {
                Reading::Claude(log, queue) => {
                    queue.line(&v);
                    if own {
                        log.line(&v, start);
                    }
                }
                Reading::Codex(log) if own => log.line(&v, start),
                Reading::Codex(_) => {}
                Reading::Pi(_) if first_pi => whole.push((start, v)),
                Reading::Pi(log) => {
                    if !log.line(&v, start) {
                        return false;
                    }
                }
            }
        }
        if let (Reading::Pi(log), true) = (&mut self.log, first_pi) {
            let (starts, lines): (Vec<u64>, Vec<Value>) = whole.into_iter().unzip();
            log.branch(&lines, |i| starts[i]);
        }
        self.end = at;
        self.tail
            .extend_from_slice(&new[new.len().saturating_sub(TAIL)..]);
        let extra = self.tail.len().saturating_sub(TAIL);
        self.tail.drain(..extra);
        true
    }

    pub fn log(&self) -> &Log {
        match &self.log {
            Reading::Claude(c, _) => &c.log,
            Reading::Codex(c) => &c.log,
            Reading::Pi(p) => &p.log,
        }
    }

    /// Messages the agent took in whose place is not known yet.
    pub fn held(&self) -> &[(Mark, String)] {
        match &self.log {
            Reading::Claude(c, _) => &c.held,
            _ => &[],
        }
    }
}

/// Every transcript of one session.
#[derive(Default)]
pub struct Transcript {
    pub files: Vec<File>,
}

impl Transcript {
    /// Look at the files again; true when something changed.
    pub fn follow(&mut self, sess: &Session) -> bool {
        self.follow_segments(&switch::transcripts(sess))
    }

    fn follow_segments(&mut self, segs: &[Segment]) -> bool {
        let mut changed = self.files.len() > segs.len();
        self.files.truncate(segs.len());
        for (i, seg) in segs.iter().enumerate() {
            match self.files.get(i) {
                Some(f) if f.is(seg) => {}
                Some(_) => {
                    self.files[i] = File::new(seg);
                    changed = true;
                }
                None => self.files.push(File::new(seg)),
            }
            match self.files[i].follow() {
                Ok(new) => changed |= new,
                Err(e) => eprintln!("{}: {e}", seg.path),
            }
        }
        changed
    }

    /// The file that the agent writes to now.
    pub fn path(&self) -> Option<&Path> {
        self.files.last().map(|f| f.path.as_path())
    }

    /// What the user sent that Claude Code has not taken in yet.
    pub fn queued(&self) -> Vec<String> {
        match self.files.last().map(|f| &f.log) {
            Some(Reading::Claude(_, queue)) => queue
                .pending()
                .iter()
                .map(|t| Message::from_transcript(t).plain().trim().to_string())
                .collect(),
            _ => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::{self, Block, Msg, COMPACTED};
    use serde_json::json;
    use std::io::Write;

    fn seg(path: &Path, backend: Backend, seed: usize) -> Segment {
        Segment {
            backend,
            model: None,
            path: path.to_string_lossy().into_owned(),
            seed,
        }
    }

    fn add(path: &Path, lines: &[Value]) {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        for l in lines {
            writeln!(f, "{l}").unwrap();
        }
    }

    fn texts(t: &Transcript) -> Vec<String> {
        t.files
            .iter()
            .flat_map(|f| &f.log().msgs)
            .flat_map(|m| &m.blocks)
            .map(|b| match b {
                Block::Text(t) => t.clone(),
                Block::Call { id, .. } => format!("call {id}"),
                Block::Result { id, .. } => format!("result {id}"),
            })
            .collect()
    }

    fn says(role: &str, text: &str) -> Value {
        json!({"type": role, "timestamp": "2026-01-02T03:04:05.678Z",
            "message": {"role": role, "content": [{"type": "text", "text": text}]}})
    }

    #[test]
    fn only_new_lines_are_read() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.jsonl");
        let segs = [seg(&p, Backend::Claude, 1)];
        let mut t = Transcript::default();
        assert!(!t.follow_segments(&segs), "no file yet");
        add(&p, &[says("user", "copied in"), says("user", "one")]);
        assert!(t.follow_segments(&segs));
        assert!(!t.follow_segments(&segs));
        let first = t.files[0].log().marks[0][0];
        assert_eq!(first.at, Some(1767323045));
        add(&p, &[says("assistant", "two")]);
        assert!(t.follow_segments(&segs));
        assert_eq!(texts(&t), ["one", "two"]);
        let marks = &t.files[0].log().marks;
        assert_eq!(marks[0][0], first);
        assert!(marks[1][0].line > first.line);
        // Half a line waits for its other half.
        let line = says("user", "three").to_string();
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        f.write_all(&line.as_bytes()[..20]).unwrap();
        t.follow_segments(&segs);
        assert_eq!(texts(&t).len(), 2);
        f.write_all(&line.as_bytes()[20..]).unwrap();
        f.write_all(b"\n").unwrap();
        t.follow_segments(&segs);
        assert_eq!(texts(&t), ["one", "two", "three"]);
    }

    #[test]
    fn another_conversation_in_the_file_starts_over() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.jsonl");
        let segs = [seg(&p, Backend::Claude, 0)];
        let mut t = Transcript::default();
        add(&p, &[says("user", "aaa"), says("assistant", "bbb")]);
        t.follow_segments(&segs);
        // Written again in place, longer than before.
        std::fs::write(&p, "").unwrap();
        add(
            &p,
            &[
                says("user", "ccc"),
                says("user", "ddd"),
                says("user", "eee"),
            ],
        );
        assert!(t.follow_segments(&segs));
        assert_eq!(texts(&t), ["ccc", "ddd", "eee"]);
        std::fs::remove_file(&p).unwrap();
        assert!(t.follow_segments(&segs));
        assert!(texts(&t).is_empty());
        // The session moved to another file.
        let q = tmp.path().join("b.jsonl");
        add(&q, &[says("user", "fff")]);
        assert!(t.follow_segments(&[seg(&q, Backend::Claude, 0)]));
        assert_eq!(texts(&t), ["fff"]);
    }

    #[test]
    fn a_pi_branch_replaces_the_old_one() {
        let msg = |id: &str, parent: Option<&str>, text: &str| {
            json!({"type": "message", "id": id, "parentId": parent,
                "message": {"role": "user", "content": text}})
        };
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.jsonl");
        let segs = [seg(&p, Backend::Pi, 1)];
        let mut t = Transcript::default();
        add(
            &p,
            &[
                json!({"type": "session", "id": "s"}),
                msg("1", None, "copied in"),
                msg("2", Some("1"), "two"),
            ],
        );
        t.follow_segments(&segs);
        add(
            &p,
            &[json!({"type": "compaction", "id": "c", "parentId": "2"})],
        );
        add(&p, &[msg("3", Some("c"), "three")]);
        t.follow_segments(&segs);
        assert_eq!(texts(&t), ["two", COMPACTED, "three"]);
        let two = t.files[0].log().marks[0][0];
        add(&p, &[msg("4", Some("2"), "four")]);
        t.follow_segments(&segs);
        assert_eq!(texts(&t), ["two", "four"]);
        assert_eq!(t.files[0].log().marks[0][0], two);
        add(&p, &[msg("5", Some("4"), "five")]);
        t.follow_segments(&segs);
        assert_eq!(texts(&t), ["two", "four", "five"]);
    }

    #[test]
    fn codex_keeps_what_came_before_a_compaction() {
        let says = |role: &str, text: &str| {
            json!({"type": "response_item", "payload": {"type": "message", "role": role,
                "content": [{"type": "input_text", "text": text}]}})
        };
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.jsonl");
        add(&p, &[says("user", "one"), says("assistant", "two")]);
        let again = json!([says("user", "one")["payload"]]);
        add(
            &p,
            &[json!({"type": "compacted", "payload": {"replacement_history": again}})],
        );
        add(&p, &[says("assistant", "three")]);
        let mut t = Transcript::default();
        t.follow_segments(&[seg(&p, Backend::Codex, 0)]);
        assert_eq!(texts(&t), ["one", "two", COMPACTED, "three"]);
    }

    /// Read line by line or at once, every real transcript gives the same.
    /// `ORCHESTRA_TRANSCRIPTS=<dir>` names them; nothing of them is printed.
    #[test]
    #[ignore]
    fn real_transcripts() {
        let dir = std::env::var("ORCHESTRA_TRANSCRIPTS").unwrap();
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .flat_map(|d| switch::jsonl_in(&d.path()).collect::<Vec<_>>())
            .collect();
        files.sort_by_key(|p| std::cmp::Reverse(p.metadata().map_or(0, |m| m.len())));
        for p in files.iter().take(12) {
            let segs = [seg(p, Backend::Claude, 0)];
            let mut t = Transcript::default();
            let clock = std::time::Instant::now();
            t.follow_segments(&segs);
            let first = clock.elapsed();
            let clock = std::time::Instant::now();
            assert!(!t.follow_segments(&segs));
            let again = clock.elapsed();
            let whole: Vec<Msg> = history::read(Backend::Claude, p, 0, Reader::Human).unwrap();
            let held = t.files[0].held().len();
            let count = |m: &[Msg]| m.iter().map(|m| m.blocks.len()).sum::<usize>();
            assert_eq!(count(&t.files[0].log().msgs) + held, count(&whole));
            println!(
                "{:>5.1} MB: first {first:?}, unchanged {again:?}, {} blocks",
                p.metadata().unwrap().len() as f64 / 1e6,
                count(&whole)
            );
        }
    }
}
