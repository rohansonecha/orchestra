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

const JPEG_START: [u8; 3] = [0xFF, 0xD8, 0xFF];

const LINE_START: &str = "[Attached image: ";
const LINE_DIR: &str = "/.orchestra/uploads/";

/// Store a JPEG in `dir` and return its id.
pub fn save(dir: &Path, jpeg: &[u8]) -> Result<String, String> {
    if !jpeg.starts_with(&JPEG_START) {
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

/// Image `id` in `dir`: a JPEG as `save` writes it, never what a link points
/// to.
pub fn read(dir: &Path, id: &str) -> Option<Vec<u8>> {
    let path = file(dir, id)?;
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_BYTES as u64 {
        return None;
    }
    std::fs::read(path)
        .ok()
        .filter(|b| b.starts_with(&JPEG_START))
}

/// The ids of the images that the lines of `attach` in `text` name.
pub fn ids(text: &str) -> Vec<String> {
    text.split(LINE_START)
        .skip(1)
        .filter_map(|rest| {
            let (_, name) = rest.split_once(']')?.0.rsplit_once(LINE_DIR)?;
            let id = name.strip_suffix(".jpg")?;
            (uuid::Uuid::parse_str(id).ok()?.to_string() == id).then(|| id.to_string())
        })
        .collect()
}

/// Delete the images in `dir`, and the files with queued messages that
/// `orchestra claude-open` puts there (`queued-*.md`), last written more than
/// `KEEP` before `now`.
pub fn forget_old(dir: &Path, now: SystemTime) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let queued = name.starts_with("queued-") && name.ends_with(".md");
        if !queued && !name.ends_with(".jpg") {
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

/// The files that the lines `attach` adds to `text` name.
pub fn attached(text: &str) -> Vec<PathBuf> {
    text.lines()
        .filter_map(|l| l.trim().strip_prefix(LINE_START)?.strip_suffix(']'))
        .map(PathBuf::from)
        .collect()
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

    #[test]
    fn only_stored_images_are_read() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(".orchestra/uploads");
        let id = save(&dir, &[0xFF, 0xD8, 0xFF, 1]).unwrap();
        assert_eq!(read(&dir, &id), Some(vec![0xFF, 0xD8, 0xFF, 1]));
        let text = attach(&Message::typed("look"), &[file(&dir, &id).unwrap()]).plain();
        assert_eq!(ids(&text), std::slice::from_ref(&id));
        assert!(ids("[Attached image: /x/.orchestra/uploads/../../etc/passwd]").is_empty());
        assert!(ids(&format!("[Attached image: /elsewhere/{id}.jpg]")).is_empty());

        let secret = tmp.path().join("secret.jpg");
        std::fs::write(&secret, [0xFF, 0xD8, 0xFF, 9]).unwrap();
        let other = uuid::Uuid::new_v4().to_string();
        std::os::unix::fs::symlink(&secret, dir.join(format!("{other}.jpg"))).unwrap();
        assert_eq!(read(&dir, &other), None);
        std::fs::write(dir.join(format!("{id}.jpg")), "<html>").unwrap();
        assert_eq!(read(&dir, &id), None);
        assert_eq!(read(&dir, "../../secret"), None);
    }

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
        let days = |n: u64| SystemTime::now() + Duration::from_secs(n * 24 * 3600);
        let write = |name: &str| {
            let path = tmp.path().join(name);
            std::fs::write(&path, "x").unwrap();
            path
        };
        let (note, other) = (write("note.txt"), write("other.md"));
        let (queued, new) = (write("queued-x.md"), write("queued-new.md"));
        let new_file = std::fs::File::options().write(true).open(&new).unwrap();
        new_file.set_modified(days(30)).unwrap();
        forget_old(tmp.path(), days(29));
        assert!(file(tmp.path(), &id).is_some() && queued.exists());
        forget_old(tmp.path(), days(31));
        assert!(file(tmp.path(), &id).is_none() && !queued.exists());
        assert!(note.exists() && other.exists() && new.exists());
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
