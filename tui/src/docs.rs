// docs.rs — The four documents of a Kanban task in ~/.orchestra/tasks/<task id>/:
// their templates and the status line on line 1.

use std::path::{Path, PathBuf};

use crate::paths;
use crate::session::Phase;

/// One kind of task document.
#[derive(Debug)]
pub struct DocSpec {
    /// Name used on the command line: "plan", "impl-plan", "test-plan", "review".
    pub key: &'static str,
    /// File name in the task's directory.
    pub file: &'static str,
    /// Phase in which the document is written.
    pub written_in: Phase,
    /// Starting content; `{{title}}` is replaced with the task's title.
    pub template: &'static str,
}

/// Every task document, in the order they are written.
pub const DOCS: [DocSpec; 4] = [
    DocSpec {
        key: "plan",
        file: "plan.md",
        written_in: Phase::Plan,
        template: include_str!("../templates/plan.md"),
    },
    DocSpec {
        key: "impl-plan",
        file: "impl-plan.md",
        written_in: Phase::Plan,
        template: include_str!("../templates/impl-plan.md"),
    },
    DocSpec {
        key: "test-plan",
        file: "test-plan.md",
        written_in: Phase::Plan,
        template: include_str!("../templates/test-plan.md"),
    },
    DocSpec {
        key: "review",
        file: "review.md",
        written_in: Phase::Review,
        template: include_str!("../templates/review.md"),
    },
];

/// Look a document up by key, file name, or the aliases "impl" and "test".
pub fn spec(key: &str) -> Option<&'static DocSpec> {
    let k = key.trim().to_ascii_lowercase();
    let k = match k.as_str() {
        "impl" => "impl-plan",
        "test" => "test-plan",
        other => other,
    };
    DOCS.iter().find(|d| d.key == k || d.file == k)
}

/// Where a task's document lives.
pub fn path(task_id: &str, spec: &DocSpec) -> PathBuf {
    paths::task_dir(task_id).join(spec.file)
}

/// The document's path; writes its template first when the file is missing.
pub fn ensure(task_id: &str, spec: &DocSpec, title: &str) -> std::io::Result<PathBuf> {
    ensure_in(&paths::task_dir(task_id), spec, title)
}

/// `ensure` for a given directory. Never overwrites an existing file.
fn ensure_in(dir: &Path, spec: &DocSpec, title: &str) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let p = dir.join(spec.file);
    if !p.exists() {
        std::fs::write(&p, spec.template.replace("{{title}}", title))?;
    }
    Ok(p)
}

/// A document's status line:
/// `> status: <state>; waiting_for: <who>; round: <n>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocStatus {
    pub state: String,
    pub waiting_for: String,
    pub round: u32,
}

/// Parse the status line from the first three non-empty lines of `text`.
pub fn parse_status(text: &str) -> Option<DocStatus> {
    let line = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(3)
        .find(|l| l.starts_with("> status:"))?;
    let body = line.trim_start_matches('>').trim();
    let (mut state, mut waiting_for, mut round) = (None, "none".to_string(), 0);
    for part in body.split(';') {
        let Some((k, v)) = part.trim().split_once(':') else { continue };
        let v = v.trim();
        match k.trim() {
            "status" => state = Some(v.to_string()),
            "waiting_for" => waiting_for = v.to_string(),
            "round" => round = v.parse().unwrap_or(0),
            _ => {}
        }
    }
    Some(DocStatus { state: state.filter(|s| !s.is_empty())?, waiting_for, round })
}

/// The status line of the document at `path`, if it exists and has one.
pub fn read_status(path: &Path) -> Option<DocStatus> {
    parse_status(&std::fs::read_to_string(path).ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(state: &str, waiting_for: &str, round: u32) -> Option<DocStatus> {
        Some(DocStatus { state: state.into(), waiting_for: waiting_for.into(), round })
    }

    #[test]
    fn parses_status_line() {
        assert_eq!(
            parse_status("> status: done; waiting_for: orchestrator; round: 2\n# x"),
            st("done", "orchestrator", 2)
        );
        assert_eq!(parse_status("> status: draft"), st("draft", "none", 0));
        assert_eq!(parse_status("# no status"), None);
        assert_eq!(parse_status("a\nb\nc\nd\n> status: done"), None);
    }

    #[test]
    fn templates_parse() {
        for d in &DOCS {
            assert!(parse_status(d.template).is_some(), "{}", d.file);
            assert!(d.template.contains("**Goal:**"), "{}", d.file);
            assert!(d.template.contains("{{title}}"), "{}", d.file);
        }
    }

    #[test]
    fn spec_aliases() {
        assert_eq!(spec("impl").unwrap().key, "impl-plan");
        assert_eq!(spec("impl-plan.md").unwrap().key, "impl-plan");
        assert_eq!(spec("Test").unwrap().key, "test-plan");
        assert!(spec("design").is_none());
    }

    #[test]
    fn ensure_writes_once() {
        let dir = tempfile::tempdir().unwrap();
        let d = spec("plan").unwrap();
        let p = ensure_in(dir.path(), d, "Add a flag").unwrap();
        assert!(std::fs::read_to_string(&p).unwrap().contains("# Plan: Add a flag"));
        std::fs::write(&p, "mine").unwrap();
        ensure_in(dir.path(), d, "Other").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "mine");
    }
}
