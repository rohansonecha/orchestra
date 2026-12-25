// proto.rs — What the link here and the host in the box say to each other
// over the tunnel. A frame is a u32 (big-endian) length of what follows, a u8
// type and the payload. Output and input carry absolute offsets, so either
// side continues after a new connection.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The longest frame, type included.
pub const MAX_FRAME: usize = 1 << 20;
/// How much of a file or of the screen goes in one frame.
pub const CHUNK: usize = 128 * 1024;
/// The port the host listens on, on the box's 127.0.0.1.
pub const PORT: u16 = 7391;

/// Which program this is; a box whose program differs gets this one when no
/// agent runs there.
pub fn version() -> String {
    let size = std::fs::metadata(super::own_exe()).map_or(0, |m| m.len());
    format!("{}-{size}", env!("ORCHESTRA_GIT_COMMIT"))
}

/// The link's first frame.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LinkHello {
    pub version: String,
    /// The run the link wants (see `Start`).
    pub run: String,
    /// The first byte of output the link has not got.
    pub out_from: u64,
    pub cols: u16,
    pub rows: u16,
    /// How much of each `log/` file the link has.
    pub files: BTreeMap<String, u64>,
}

/// The host's answer.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HostHello {
    pub version: String,
    /// The run of the agent it holds; None when no agent runs.
    pub run: Option<String>,
    /// The first byte of output it will send, and the end of what it holds now.
    pub out_from: u64,
    #[serde(default)]
    pub out_to: u64,
    /// The first byte of input it has not got.
    pub in_from: u64,
    pub claude_id: Option<String>,
}

/// Which session a host serves.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionRef {
    pub id: String,
    pub name: String,
    pub backend: String,
    /// Its task, whose documents it may read and write.
    #[serde(default)]
    pub task: Option<String>,
}

/// Start an agent, replacing one of another run.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Start {
    /// Names backend, model and conversation: the same run is attached to.
    pub run: String,
    pub script: String,
    pub cwd: String,
    pub env: BTreeMap<String, String>,
    pub cols: u16,
    pub rows: u16,
    pub session: SessionRef,
}

/// The header of a `File` frame.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FileHead {
    pub key: String,
    pub offset: u64,
    pub total: u64,
    /// Milliseconds since 1970.
    pub mtime: u64,
    /// Start the file again (`log/`), or replace a newer one (`doc/`).
    pub reset: bool,
}

/// `orchestra <args>` run in the box, to be run here.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Call {
    pub id: String,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CallReply {
    pub id: String,
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Status {
    /// 0, 5, 25 or 100: at most that much of one processor.
    pub cpu_percent: u32,
    pub claude_id: Option<String>,
    pub agent_alive: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Exit {
    pub text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Frame {
    LinkHello(LinkHello),
    HostHello(HostHello),
    Start(Start),
    Input(u64, Vec<u8>),
    InputAck(u64),
    Output(u64, Vec<u8>),
    OutputAck(u64),
    Resize(u16, u16),
    File(FileHead, Vec<u8>),
    Call(Call),
    CallReply(CallReply),
    Ping(u64),
    Pong(u64),
    Status(Status),
    Exit(Exit),
}

/// Which side a frame comes from: `Hello` has another content each way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum From {
    Link,
    Host,
}

fn json<T: Serialize>(v: &T) -> Vec<u8> {
    serde_json::to_vec(v).unwrap_or_default()
}

fn at(offset: u64, bytes: &[u8]) -> Vec<u8> {
    [&offset.to_be_bytes(), bytes].concat()
}

impl Frame {
    pub fn encode(&self) -> Vec<u8> {
        let (kind, payload) = match self {
            Frame::LinkHello(v) => (1, json(v)),
            Frame::HostHello(v) => (1, json(v)),
            Frame::Start(v) => (2, json(v)),
            Frame::Input(o, b) => (3, at(*o, b)),
            Frame::InputAck(o) => (4, at(*o, &[])),
            Frame::Output(o, b) => (5, at(*o, b)),
            Frame::OutputAck(o) => (6, at(*o, &[])),
            Frame::Resize(c, r) => (7, [c.to_be_bytes(), r.to_be_bytes()].concat()),
            Frame::File(h, b) => (8, [&json(h)[..], b"\n", b].concat()),
            Frame::Call(v) => (9, json(v)),
            Frame::CallReply(v) => (10, json(v)),
            Frame::Ping(n) => (11, at(*n, &[])),
            Frame::Pong(n) => (12, at(*n, &[])),
            Frame::Status(v) => (13, json(v)),
            Frame::Exit(v) => (14, json(v)),
        };
        let mut out = Vec::with_capacity(payload.len() + 5);
        out.extend((payload.len() as u32 + 1).to_be_bytes());
        out.push(kind);
        out.extend(payload);
        out
    }

    fn decode(kind: u8, p: &[u8], from: From) -> Result<Frame, String> {
        fn read<'a, T: Deserialize<'a>>(p: &'a [u8]) -> Result<T, String> {
            serde_json::from_slice(p).map_err(|e| format!("bad frame: {e}"))
        }
        let num = || -> Result<u64, String> {
            let b = p.get(..8).ok_or("short frame")?;
            Ok(u64::from_be_bytes(b.try_into().map_err(|_| "short frame")?))
        };
        let alone = || -> Result<u64, String> {
            if p.len() == 8 {
                num()
            } else {
                Err("bad frame length".into())
            }
        };
        Ok(match kind {
            1 if from == From::Link => Frame::LinkHello(read(p)?),
            1 => Frame::HostHello(read(p)?),
            2 => Frame::Start(read(p)?),
            3 => Frame::Input(num()?, p[8..].to_vec()),
            4 => Frame::InputAck(alone()?),
            5 => Frame::Output(num()?, p[8..].to_vec()),
            6 => Frame::OutputAck(alone()?),
            7 => match p {
                [a, b, c, d] => {
                    Frame::Resize(u16::from_be_bytes([*a, *b]), u16::from_be_bytes([*c, *d]))
                }
                _ => return Err("bad frame length".into()),
            },
            8 => {
                let end = p.iter().position(|&b| b == b'\n').ok_or("bad file frame")?;
                Frame::File(read(&p[..end])?, p[end + 1..].to_vec())
            }
            9 => Frame::Call(read(p)?),
            10 => Frame::CallReply(read(p)?),
            11 => Frame::Ping(alone()?),
            12 => Frame::Pong(alone()?),
            13 => Frame::Status(read(p)?),
            14 => Frame::Exit(read(p)?),
            k => return Err(format!("unknown frame type {k}")),
        })
    }
}

/// Puts frames together from the chunks a connection brings.
pub struct Decoder {
    from: From,
    pub buf: Vec<u8>,
    at: usize,
}

impl Decoder {
    pub fn new(from: From) -> Self {
        Self {
            from,
            buf: Vec::new(),
            at: 0,
        }
    }

    /// The next whole frame in `buf`. After an error the connection is of no
    /// use any more.
    pub fn next(&mut self) -> Result<Option<Frame>, String> {
        let rest = &self.buf[self.at..];
        let Some(head) = rest.get(..4) else {
            self.compact();
            return Ok(None);
        };
        let len = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
        if len == 0 || len > MAX_FRAME {
            return Err(format!("a frame of {len} bytes"));
        }
        let Some(body) = rest.get(4..4 + len) else {
            self.compact();
            return Ok(None);
        };
        let frame = Frame::decode(body[0], &body[1..], self.from)?;
        self.at += 4 + len;
        Ok(Some(frame))
    }

    fn compact(&mut self) {
        self.buf.drain(..self.at);
        self.at = 0;
    }
}

/// Puts whole files together from their frames.
#[derive(Default)]
pub struct Assembler(BTreeMap<String, Vec<u8>>);

impl Assembler {
    /// The file, once its last part is there; None before, and for one of
    /// more than `max` bytes.
    pub fn add(&mut self, head: &FileHead, bytes: &[u8], max: usize) -> Option<Vec<u8>> {
        if head.offset == 0 {
            self.0.insert(head.key.clone(), Vec::new());
        }
        let have = self.0.get_mut(&head.key)?;
        if have.len() as u64 != head.offset || have.len() + bytes.len() > max {
            self.0.remove(&head.key);
            return None;
        }
        have.extend_from_slice(bytes);
        if (have.len() as u64) < head.total {
            return None;
        }
        self.0.remove(&head.key)
    }
}

/// The frames of a whole file.
pub fn file_frames(key: &str, bytes: &[u8], mtime: u64, reset: bool) -> Vec<Frame> {
    let head = |offset: usize| FileHead {
        key: key.to_string(),
        offset: offset as u64,
        total: bytes.len() as u64,
        mtime,
        reset,
    };
    if bytes.is_empty() {
        return vec![Frame::File(head(0), Vec::new())];
    }
    bytes
        .chunks(CHUNK)
        .enumerate()
        .map(|(i, c)| Frame::File(head(i * CHUNK), c.to_vec()))
        .collect()
}

/// A file's time of change in milliseconds since 1970.
pub fn mtime_ms(m: &std::fs::Metadata) -> u64 {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as u64)
}

/// Whether `key` may name a file: `doc/<name>`, `push/<name>`,
/// `brief/<task>/<name>`, or `log/` and at most four parts.
pub fn safe_key(key: &str) -> bool {
    let mut parts = key.split('/');
    let kind = parts.next();
    let names: Vec<&str> = parts.collect();
    let count = match kind {
        Some("doc" | "push") => 1..=1,
        Some("brief") => 2..=2,
        Some("log") => 1..=4,
        _ => return false,
    };
    key.len() <= 200 && count.contains(&names.len()) && names.iter().all(|n| safe_name(n))
}

/// One part of a key.
pub fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all() -> Vec<(From, Frame)> {
        use self::From::{Host, Link};
        let hello = LinkHello {
            run: "r".into(),
            out_from: 7,
            files: [("log/a.jsonl".to_string(), 5)].into(),
            ..Default::default()
        };
        let head = FileHead {
            key: "doc/plan.md".into(),
            total: 3,
            ..Default::default()
        };
        vec![
            (Link, Frame::LinkHello(hello)),
            (Host, Frame::HostHello(HostHello::default())),
            (Link, Frame::Start(Start::default())),
            (Link, Frame::Input(u64::MAX, b"a\0\n".to_vec())),
            (Host, Frame::InputAck(3)),
            (Host, Frame::Output(9, vec![])),
            (Link, Frame::OutputAck(1 << 40)),
            (Link, Frame::Resize(200, 50)),
            (Host, Frame::File(head, b"x\ny".to_vec())),
            (Host, Frame::Call(Call::default())),
            (Link, Frame::CallReply(CallReply::default())),
            (Link, Frame::Ping(1)),
            (Host, Frame::Pong(1)),
            (Host, Frame::Status(Status::default())),
            (Host, Frame::Exit(Exit { text: "é".into() })),
        ]
    }

    #[test]
    fn frames_round_trip() {
        for (from, f) in all() {
            let mut d = Decoder::new(from);
            d.buf = f.encode();
            assert_eq!(d.next().unwrap(), Some(f));
            assert_eq!(d.next().unwrap(), None);
        }
    }

    #[test]
    fn chunks_may_split_and_join_frames() {
        let frames: Vec<Frame> = all()
            .into_iter()
            .filter(|(from, _)| *from == From::Host)
            .map(|(_, f)| f)
            .collect();
        let bytes: Vec<u8> = frames.iter().flat_map(Frame::encode).collect();
        for size in [1, 3, 7, bytes.len()] {
            let mut d = Decoder::new(From::Host);
            let mut got = Vec::new();
            for c in bytes.chunks(size) {
                d.buf.extend(c);
                while let Some(f) = d.next().unwrap() {
                    got.push(f);
                }
            }
            assert_eq!(got, frames, "chunks of {size}");
        }
    }

    #[test]
    fn bad_frames_are_errors() {
        for bytes in [
            &((MAX_FRAME + 1) as u32).to_be_bytes()[..],
            &[0, 0, 0, 0],
            &[0, 0, 0, 1, 99],
            &[0, 0, 0, 2, 3, 1],
            &[0, 0, 0, 2, 7, 1],
            &[0, 0, 0, 2, 2, b'{'],
            &[0, 0, 0, 3, 8, b'{', b'}'],
        ] {
            let mut d = Decoder::new(From::Link);
            d.buf = bytes.to_vec();
            assert!(d.next().is_err(), "{bytes:?}");
        }
    }

    #[test]
    fn files_are_put_together() {
        let bytes = vec![5; CHUNK * 2 + 1];
        let mut a = Assembler::default();
        let mut got = None;
        for f in file_frames("doc/a", &bytes, 1, false) {
            assert!(got.is_none());
            let Frame::File(h, b) = f else { panic!() };
            got = a.add(&h, &b, bytes.len());
        }
        assert_eq!(got.unwrap(), bytes);
        let Frame::File(h, b) = &file_frames("doc/a", &bytes, 1, false)[1] else {
            panic!()
        };
        assert!(a.add(h, b, 10).is_none());
        let Frame::File(h, b) = &file_frames("doc/a", b"", 1, false)[0] else {
            panic!()
        };
        assert_eq!(a.add(h, b, 10), Some(Vec::new()));
    }

    #[test]
    fn only_plain_names_are_keys() {
        for good in [
            "doc/plan.md",
            "push/a-b_c.jpg",
            "log/x.jsonl",
            "log/id/subagents/w/agent.jsonl",
            "brief/t-1/impl-plan.md",
        ] {
            assert!(safe_key(good), "{good}");
        }
        let long = format!("doc/{}", "a".repeat(200));
        for bad in [
            "",
            "doc",
            "doc/",
            "doc/../x",
            "doc/a/b",
            "doc/.hidden",
            "doc/a b",
            "doc/a\nb",
            "/doc/a",
            "/etc/passwd",
            "log//x",
            "log/a/b/c/d/e",
            "log/a/../b",
            "other/x",
            "brief/x",
            "brief/a/b/c",
            "brief/../x",
            "brief/t/.hidden",
            &long,
        ] {
            assert!(!safe_key(bad), "{bad}");
        }
    }
}
