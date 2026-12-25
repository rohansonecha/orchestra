// docs.rs — The four documents of a Kanban task in ~/.orchestra/tasks/<task id>/:
// their templates and the status line on line 1. Also lists the workers' own
// briefs, whose status lines are watched like those of the four.

use std::path::{Path, PathBuf};

use crate::db::WorkerBrief;
use crate::paths;

/// One kind of task document.
#[derive(Debug)]
pub struct DocSpec {
    /// Name used on the command line: "plan", "impl-plan", "test-plan", "review".
    pub key: &'static str,
    /// File name in the task's directory.
    pub file: &'static str,
    /// Key of the phase in which the document is written.
    pub written_in: &'static str,
    /// Starting content; `{{title}}` is replaced with the task's title.
    pub template: &'static str,
}

impl DocSpec {
    /// The role that works from this document (`Role::doc`), if any.
    pub fn role(&self) -> Option<crate::task::Role> {
        crate::task::Role::ALL
            .into_iter()
            .find(|r| r.doc().key == self.key)
    }

    /// Tab label in the TUI: the lowercase label of its role's phase
    /// (`Phases::of_role`), else the document key. Renaming a phase renames
    /// its tab.
    pub fn tab_label(&self, phases: &crate::phases::Phases) -> String {
        self.role()
            .and_then(|r| phases.of_role(r))
            .map(|p| p.label.to_lowercase())
            .unwrap_or_else(|| self.key.to_string())
    }
}

/// Every task document, in the order they are written.
pub const DOCS: [DocSpec; 4] = [
    DocSpec {
        key: "plan",
        file: "plan.md",
        written_in: "plan",
        template: include_str!("../templates/plan.md"),
    },
    DocSpec {
        key: "impl-plan",
        file: "impl-plan.md",
        written_in: "plan",
        template: include_str!("../templates/impl-plan.md"),
    },
    DocSpec {
        key: "test-plan",
        file: "test-plan.md",
        written_in: "plan",
        template: include_str!("../templates/test-plan.md"),
    },
    DocSpec {
        key: "review",
        file: "review.md",
        written_in: "review",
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

/// A document whose status line is watched: one of `DOCS`, or a worker's own brief.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Watched {
    /// Its key in db doc_waits: `DocSpec::key`, or the brief's full path.
    pub key: String,
    pub path: PathBuf,
}

/// The file name to show for a `Watched::key`.
pub fn label(key: &str) -> String {
    if let Some(d) = DOCS.iter().find(|d| d.key == key) {
        return d.file.to_string();
    }
    Path::new(key)
        .file_name()
        .map_or_else(|| key.to_string(), |n| n.to_string_lossy().into_owned())
}

/// The documents to watch for the task whose directory is `dir`: `DOCS`, then each brief that is not one of them, once.
pub fn watched(dir: &Path, briefs: &[WorkerBrief]) -> Vec<Watched> {
    let mut out: Vec<Watched> = DOCS
        .iter()
        .map(|d| Watched {
            key: d.key.to_string(),
            path: dir.join(d.file),
        })
        .collect();
    let canonical = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    for b in briefs {
        let path = PathBuf::from(&b.path);
        if DOCS.iter().any(|d| canonical.join(d.file) == path) || out.iter().any(|w| w.path == path)
        {
            continue;
        }
        out.push(Watched {
            key: b.path.clone(),
            path,
        });
    }
    out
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
        let Some((k, v)) = part.trim().split_once(':') else {
            continue;
        };
        let v = v.trim();
        match k.trim() {
            "status" => state = Some(v.to_string()),
            "waiting_for" => waiting_for = v.to_string(),
            "round" => round = v.parse().unwrap_or(0),
            _ => {}
        }
    }
    Some(DocStatus {
        state: state.filter(|s| !s.is_empty())?,
        waiting_for,
        round,
    })
}

/// The status line of the document at `path`, if it exists and has one.
pub fn read_status(path: &Path) -> Option<DocStatus> {
    parse_status(&std::fs::read_to_string(path).ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(state: &str, waiting_for: &str, round: u32) -> Option<DocStatus> {
        Some(DocStatus {
            state: state.into(),
            waiting_for: waiting_for.into(),
            round,
        })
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
    fn tab_labels_follow_phases() {
        let seed = crate::phases::Phases::seed();
        let labels: Vec<String> = DOCS.iter().map(|d| d.tab_label(&seed)).collect();
        assert_eq!(labels, ["plan", "implementation", "testing", "review"]);
    }

    #[test]
    fn tab_label_follows_renamed_phase() {
        let mut v = crate::phases::Phases::seed().all().to_vec();
        v.iter_mut().find(|p| p.key == "testing").unwrap().label = "QA".into();
        let phases = crate::phases::Phases::new(v);
        assert_eq!(spec("test-plan").unwrap().tab_label(&phases), "qa");
    }

    #[test]
    fn spec_aliases() {
        assert_eq!(spec("impl").unwrap().key, "impl-plan");
        assert_eq!(spec("impl-plan.md").unwrap().key, "impl-plan");
        assert_eq!(spec("Test").unwrap().key, "test-plan");
        assert!(spec("design").is_none());
    }

    #[test]
    fn watched_adds_briefs_once() {
        use crate::task::Role;
        let dir = tempfile::tempdir().unwrap();
        let real = std::fs::canonicalize(dir.path()).unwrap();
        let brief = |path: PathBuf, role| WorkerBrief {
            path: path.display().to_string(),
            role,
            session_id: "s".into(),
        };
        let chat = real.join("brief-chat.md");
        let briefs = [
            brief(real.join("impl-plan.md"), Role::Implementer),
            brief(chat.clone(), Role::Implementer),
            brief(chat.clone(), Role::Reviewer),
            brief("/elsewhere/x.md".into(), Role::Implementer),
        ];
        let got = watched(dir.path(), &briefs);
        let keys: Vec<&str> = got.iter().map(|w| w.key.as_str()).collect();
        let chat = chat.display().to_string();
        assert_eq!(
            keys,
            [
                "plan",
                "impl-plan",
                "test-plan",
                "review",
                chat.as_str(),
                "/elsewhere/x.md"
            ]
        );
        assert_eq!(got[0].path, dir.path().join("plan.md"));
        assert_eq!(got[4].path, Path::new(&chat));
        assert_eq!(label("review"), "review.md");
        assert_eq!(label("/a/b/brief-chat.md"), "brief-chat.md");
    }

    #[test]
    fn ensure_writes_once() {
        let dir = tempfile::tempdir().unwrap();
        let d = spec("plan").unwrap();
        let p = ensure_in(dir.path(), d, "Add a flag").unwrap();
        assert!(std::fs::read_to_string(&p)
            .unwrap()
            .contains("# Plan: Add a flag"));
        std::fs::write(&p, "mine").unwrap();
        ensure_in(dir.path(), d, "Other").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "mine");
    }
}
