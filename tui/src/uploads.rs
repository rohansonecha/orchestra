// uploads.rs — Images sent from the phone page. Each is a file in
// ~/.orchestra/uploads named by an id made here; a message to an agent
// names the file, and the agent reads it.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::message::Message;

/// The largest image taken. The page shrinks photos well below it.
pub const MAX_BYTES: usize = 5 * 1024 * 1024;
pub const MAX_PER_MESSAGE: usize = 10;
/// An agent resumed days later may read an image again.
const KEEP: Duration = Duration::from_secs(30 * 24 * 3600);

const LINE_START: &str = "[Attached image: ";
const LINE_DIR: &str = "/.orchestra/uploads/";

/// Store a JPEG in `dir` and return its id.
pub fn save(dir: &Path, jpeg: &[u8]) -> Result<String, String> {
    if !jpeg.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Err("only JPEG images are accepted".into());
    }
    let id = uuid::Uuid::new_v4().to_string();
    std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::write(dir.join(format!("{id}.jpg")), jpeg))
        .map_err(|e| format!("cannot store the image: {e}"))?;
    Ok(id)
}

/// The file of image `id` in `dir`, if it is there. Only an id as `save`
/// writes it is looked up, so it cannot name another file.
pub fn file(dir: &Path, id: &str) -> Option<PathBuf> {
    if uuid::Uuid::parse_str(id).ok()?.to_string() != id {
        return None;
    }
    Some(dir.join(format!("{id}.jpg"))).filter(|p| p.is_file())
}

/// Delete the images in `dir` last written more than `KEEP` before `now`.
pub fn forget_old(dir: &Path, now: SystemTime) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "jpg") {
            continue;
        }
        let age = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|written| now.duration_since(written).ok());
        if age.is_some_and(|age| age > KEEP) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// `message` with a typed line for each image after it.
pub fn attach(message: &Message, files: &[PathBuf]) -> Message {
    let lines: Vec<String> = files
        .iter()
        .map(|f| format!("{LINE_START}{}]", f.display()))
        .collect();
    let mut lines = lines.join("\n");
    if !message.is_empty() {
        lines.insert(0, '\n');
    }
    let parts = message.parts().iter().map(|p| (p.text.clone(), p.pasted));
    Message::from_parts(parts.chain([(lines, false)]))
}

/// `text` without the lines `attach` adds.
pub fn without_images(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find(LINE_START) {
        let inside = at + LINE_START.len();
        let end = rest[inside..].find(']').map(|i| inside + i);
        match end.filter(|end| rest[inside..*end].contains(LINE_DIR)) {
            Some(end) => {
                out.push_str(&rest[..at]);
                rest = &rest[end + 1..];
            }
            None => {
                out.push_str(&rest[..inside]);
                rest = &rest[inside..];
            }
        }
    }
    out.push_str(rest);
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const JPEG: &[u8] = &[0xFF, 0xD8, 0xFF, 0x00];

    #[test]
    fn save_takes_only_jpeg() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("uploads");
        let id = save(&dir, JPEG).unwrap();
        assert_eq!(std::fs::read(file(&dir, &id).unwrap()).unwrap(), JPEG);
        for bytes in [&b"\x89PNG\r\n\x1a\n"[..], b"<svg></svg>", b""] {
            assert_eq!(
                save(&dir, bytes).unwrap_err(),
                "only JPEG images are accepted"
            );
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[test]
    fn file_refuses_anything_but_its_ids() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("uploads");
        let id = save(&dir, JPEG).unwrap();
        std::fs::write(tmp.path().join("x.jpg"), JPEG).unwrap();
        let upper = "ABCDEFAB-1111-4222-8333-444444444444";
        std::fs::write(dir.join(format!("{upper}.jpg")), JPEG).unwrap();
        let braces = format!("{{{id}}}");
        std::fs::write(dir.join(format!("{braces}.jpg")), JPEG).unwrap();
        let unknown = uuid::Uuid::new_v4().to_string();
        for bad in ["../x", "a/b", "", upper, &braces, &unknown] {
            assert_eq!(file(&dir, bad), None, "{bad}");
        }
        assert!(file(&dir, &id).is_some());
    }

    #[test]
    fn forget_old_keeps_new_and_other_files() {
        let tmp = tempfile::tempdir().unwrap();
        let id = save(tmp.path(), JPEG).unwrap();
        let note = tmp.path().join("note.txt");
        std::fs::write(&note, "x").unwrap();
        let days = |n: u64| SystemTime::now() + Duration::from_secs(n * 24 * 3600);
        forget_old(tmp.path(), days(29));
        assert!(file(tmp.path(), &id).is_some());
        forget_old(tmp.path(), days(31));
        assert!(file(tmp.path(), &id).is_none());
        assert!(note.exists());
    }

    #[test]
    fn attach_adds_typed_lines() {
        let files = [
            PathBuf::from("/h/.orchestra/uploads/a.jpg"),
            PathBuf::from("/h/.orchestra/uploads/b.jpg"),
        ];
        let lines = "[Attached image: /h/.orchestra/uploads/a.jpg]\n\
                     [Attached image: /h/.orchestra/uploads/b.jpg]";
        let m = Message::from_parts([("see ".into(), false), ("a\nb".into(), true)]);
        assert_eq!(
            attach(&m, &files),
            Message::from_parts([
                ("see ".into(), false),
                ("a\nb".into(), true),
                (format!("\n{lines}"), false),
            ])
        );
        assert_eq!(attach(&Message::default(), &files), Message::typed(lines));
    }

    #[test]
    fn without_images_undoes_attach() {
        let files = [
            PathBuf::from("/h/.orchestra/uploads/a.jpg"),
            PathBuf::from("/h/.orchestra/uploads/b.jpg"),
        ];
        let with_text = attach(&Message::typed("look at this"), &files).plain();
        assert_eq!(without_images(&with_text), "look at this");
        assert_eq!(
            without_images(&with_text.replace('\n', " ")),
            "look at this"
        );
        let alone = attach(&Message::default(), &files).plain();
        assert_eq!(without_images(&alone), "");
        let other = "see [Attached image: /etc/x.jpg]";
        assert_eq!(without_images(other), other);
    }
}
