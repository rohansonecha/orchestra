// db.rs — Lightweight local SQLite store (~/.orchestra/orchestra.db) for
// Kanban projects, tasks, phase state transitions, and per-phase default
// models. Structured state lives here; human-readable artifacts (designs,
// test plans, review notes) stay separate.

use std::collections::HashMap;
use std::path::Path;

use rusqlite::{params, Connection};

use crate::classify::IngestKind;
use crate::paths;
use crate::session::{self, Phase};
use crate::switch::Target;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRecord {
    pub session_id: String,
    pub project: String,
    pub kind: IngestKind,
    pub phase: Phase,
    pub model_override: bool,
    pub created_at: u64,
    pub updated_at: u64,
    /// Parent task (session id) when this task is a sub-task.
    pub parent_id: Option<String>,
    /// Session this task was spawned from, for sub-tasks and standalone
    /// follow-ups alike.
    pub spawned_from: Option<String>,
}

/// A task an agent suggested with `orchestra spawn --propose`. Nothing runs
/// until the user accepts it in the Kanban TUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposal {
    pub id: i64,
    pub prompt: String,
    pub project: String,
    pub kind: IngestKind,
    pub phase: Phase,
    pub parent_id: Option<String>,
    pub spawned_from: Option<String>,
    /// Directory to create the task's worktree from.
    pub repo_dir: Option<String>,
    pub created_at: u64,
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhaseTransition {
    pub session_id: String,
    pub from_phase: Option<Phase>,
    pub to_phase: Phase,
    pub model: Option<String>,
    pub created_at: u64,
}

pub struct Db {
    conn: Connection,
}

impl Db {
    /// Open `~/.orchestra/orchestra.db`, creating parent dirs and tables as needed.
    /// Falls back to an in-memory DB if disk open fails so the TUI never panics.
    pub fn open_default() -> Self {
        let _ = std::fs::create_dir_all(paths::state_dir());
        Self::open(&paths::db_file()).unwrap_or_else(|_| Self::open_in_memory().expect("in-memory sqlite"))
    }

    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let conn = Connection::open(path)?;
        let db = Self { conn };
        db.init()?;
        Ok(db)
    }

    pub fn open_in_memory() -> rusqlite::Result<Self> {
        let conn = Connection::open_in_memory()?;
        let db = Self { conn };
        db.init()?;
        Ok(db)
    }

    fn init(&self) -> rusqlite::Result<()> {
        self.conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS projects (
                 name       TEXT PRIMARY KEY,
                 created_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS tasks (
                 session_id     TEXT PRIMARY KEY,
                 project        TEXT NOT NULL REFERENCES projects(name),
                 kind           TEXT NOT NULL DEFAULT 'feature',
                 phase          TEXT NOT NULL,
                 model_override INTEGER NOT NULL DEFAULT 0,
                 created_at     INTEGER NOT NULL,
                 updated_at     INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS phase_transitions (
                 id          INTEGER PRIMARY KEY AUTOINCREMENT,
                 session_id  TEXT NOT NULL REFERENCES tasks(session_id) ON DELETE CASCADE,
                 from_phase  TEXT,
                 to_phase    TEXT NOT NULL,
                 model       TEXT,
                 created_at  INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS phase_defaults (
                 phase       TEXT PRIMARY KEY,
                 target_spec TEXT NOT NULL,
                 updated_at  INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS proposals (
                 id           INTEGER PRIMARY KEY AUTOINCREMENT,
                 prompt       TEXT NOT NULL,
                 project      TEXT NOT NULL,
                 kind         TEXT NOT NULL,
                 phase        TEXT NOT NULL,
                 parent_id    TEXT,
                 spawned_from TEXT,
                 repo_dir     TEXT,
                 created_at   INTEGER NOT NULL
             );",
        )?;
        // Backwards-compatible migration for DBs created before `kind` existed
        // or before `investigate` became its own Kanban column.
        let _ = self.conn.execute(
            "ALTER TABLE tasks ADD COLUMN kind TEXT NOT NULL DEFAULT 'feature'",
            [],
        );
        // Columns added for spawned follow-ups and sub-tasks (#13).
        let _ = self.conn.execute("ALTER TABLE tasks ADD COLUMN parent_id TEXT", []);
        let _ = self.conn.execute("ALTER TABLE tasks ADD COLUMN spawned_from TEXT", []);
        let _ = self.conn.execute(
            "UPDATE tasks SET phase = 'investigate' WHERE kind IN ('bug', 'qq') AND phase = 'plan'",
            [],
        );
        self.ensure_project("default")?;
        Ok(())
    }

    pub fn ensure_project(&self, name: &str) -> rusqlite::Result<String> {
        let n = name.trim();
        let n = if n.is_empty() { "default" } else { n };
        let now = session::unix_now() as i64;
        self.conn.execute(
            "INSERT OR IGNORE INTO projects (name, created_at) VALUES (?1, ?2)",
            params![n, now],
        )?;
        Ok(n.to_string())
    }

    /// All projects, with `"default"` always first and the rest alphabetical.
    pub fn list_projects(&self) -> Vec<String> {
        let mut stmt = match self
            .conn
            .prepare("SELECT name FROM projects ORDER BY CASE WHEN name = 'default' THEN 0 ELSE 1 END, name ASC")
        {
            Ok(s) => s,
            Err(_) => return vec!["default".into()],
        };
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .collect::<Vec<_>>();
        if rows.is_empty() { vec!["default".into()] } else { rows }
    }

    /// Load all tasks indexed by `session_id`.
    pub fn load_tasks(&self) -> HashMap<String, TaskRecord> {
        let mut out = HashMap::new();
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT session_id, project, kind, phase, model_override, created_at, updated_at, parent_id, spawned_from FROM tasks",
        ) else {
            return out;
        };
        let Ok(rows) = stmt.query_map([], |r| {
            let kind_str: String = r.get(2)?;
            let phase_str: String = r.get(3)?;
            Ok(TaskRecord {
                session_id: r.get(0)?,
                project: r.get(1)?,
                kind: IngestKind::parse(&kind_str).unwrap_or(IngestKind::Feature),
                phase: Phase::parse(&phase_str).unwrap_or(Phase::Plan),
                model_override: r.get::<_, i64>(4)? != 0,
                created_at: r.get::<_, i64>(5)? as u64,
                updated_at: r.get::<_, i64>(6)? as u64,
                parent_id: r.get(7)?,
                spawned_from: r.get(8)?,
            })
        }) else {
            return out;
        };
        for rec in rows.flatten() {
            out.insert(rec.session_id.clone(), rec);
        }
        out
    }

    /// Create a task record and log its initial phase transition atomically.
    pub fn create_task(
        &mut self,
        session_id: &str,
        project: &str,
        kind: IngestKind,
        phase: Phase,
        model: Option<&str>,
    ) -> rusqlite::Result<TaskRecord> {
        let proj = self.ensure_project(project)?;
        let now = session::unix_now() as i64;
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO tasks (session_id, project, kind, phase, model_override, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, 0, ?5, ?5)",
            params![session_id, proj, kind.as_str(), phase.as_str(), now],
        )?;
        tx.execute(
            "INSERT INTO phase_transitions (session_id, from_phase, to_phase, model, created_at)
             VALUES (?1, NULL, ?2, ?3, ?4)",
            params![session_id, phase.as_str(), model, now],
        )?;
        tx.commit()?;
        Ok(TaskRecord {
            session_id: session_id.to_string(),
            project: proj,
            kind,
            phase,
            model_override: false,
            created_at: now as u64,
            updated_at: now as u64,
            parent_id: None,
            spawned_from: None,
        })
    }

    /// Transition a task to `to_phase` atomically, appending to `phase_transitions`.
    pub fn move_phase(
        &mut self,
        session_id: &str,
        from_phase: Phase,
        to_phase: Phase,
        model: Option<&str>,
    ) -> rusqlite::Result<()> {
        let now = session::unix_now() as i64;
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE tasks SET phase = ?1, updated_at = ?2 WHERE session_id = ?3",
            params![to_phase.as_str(), now, session_id],
        )?;
        tx.execute(
            "INSERT INTO phase_transitions (session_id, from_phase, to_phase, model, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![session_id, from_phase.as_str(), to_phase.as_str(), model, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Move a task to another project (creating the project if needed).
    pub fn move_project(&self, session_id: &str, project: &str) -> rusqlite::Result<String> {
        let proj = self.ensure_project(project)?;
        let now = session::unix_now() as i64;
        self.conn.execute(
            "UPDATE tasks SET project = ?1, updated_at = ?2 WHERE session_id = ?3",
            params![proj, now, session_id],
        )?;
        Ok(proj)
    }

    pub fn set_model_override(&self, session_id: &str, overrode: bool) -> rusqlite::Result<()> {
        let now = session::unix_now() as i64;
        self.conn.execute(
            "UPDATE tasks SET model_override = ?1, updated_at = ?2 WHERE session_id = ?3",
            params![if overrode { 1i64 } else { 0i64 }, now, session_id],
        )?;
        Ok(())
    }

    /// Record where a task came from: its parent (sub-tasks only) and the
    /// session it was spawned from.
    pub fn set_lineage(&self, session_id: &str, parent_id: Option<&str>, spawned_from: Option<&str>) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE tasks SET parent_id = ?1, spawned_from = ?2 WHERE session_id = ?3",
            params![parent_id, spawned_from, session_id],
        )?;
        Ok(())
    }

    pub fn add_proposal(&self, p: &Proposal) -> rusqlite::Result<i64> {
        self.ensure_project(&p.project)?;
        self.conn.execute(
            "INSERT INTO proposals (prompt, project, kind, phase, parent_id, spawned_from, repo_dir, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                p.prompt,
                p.project,
                p.kind.as_str(),
                p.phase.as_str(),
                p.parent_id,
                p.spawned_from,
                p.repo_dir,
                session::unix_now() as i64
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Pending proposals, oldest first.
    pub fn list_proposals(&self) -> Vec<Proposal> {
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT id, prompt, project, kind, phase, parent_id, spawned_from, repo_dir, created_at
             FROM proposals ORDER BY id ASC",
        ) else {
            return Vec::new();
        };
        stmt.query_map([], |r| {
            let kind: String = r.get(3)?;
            let phase: String = r.get(4)?;
            Ok(Proposal {
                id: r.get(0)?,
                prompt: r.get(1)?,
                project: r.get(2)?,
                kind: IngestKind::parse(&kind).unwrap_or(IngestKind::Feature),
                phase: Phase::parse(&phase).unwrap_or(Phase::Plan),
                parent_id: r.get(5)?,
                spawned_from: r.get(6)?,
                repo_dir: r.get(7)?,
                created_at: r.get::<_, i64>(8)? as u64,
            })
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
    }

    /// Remove a proposal (accepted or dismissed). False if it was already gone.
    pub fn remove_proposal(&self, id: i64) -> bool {
        self.conn.execute("DELETE FROM proposals WHERE id = ?1", params![id]).map(|n| n > 0).unwrap_or(false)
    }

    pub fn delete_task(&self, session_id: &str) -> rusqlite::Result<()> {
        self.conn.execute("DELETE FROM tasks WHERE session_id = ?1", params![session_id])?;
        Ok(())
    }

    /// Default agent/model configured for `phase`, if any.
    pub fn phase_target(&self, phase: Phase) -> Option<Target> {
        let spec: String = self
            .conn
            .query_row(
                "SELECT target_spec FROM phase_defaults WHERE phase = ?1",
                params![phase.as_str()],
                |r| r.get(0),
            )
            .ok()?;
        Target::parse(&spec)
    }

    pub fn set_phase_target(&self, phase: Phase, target: &Target) -> rusqlite::Result<()> {
        let spec = match &target.model {
            Some(m) if !m.is_empty() => format!("{}:{m}", target.backend.as_str()),
            _ => target.backend.as_str().to_string(),
        };
        let now = session::unix_now() as i64;
        self.conn.execute(
            "INSERT INTO phase_defaults (phase, target_spec, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(phase) DO UPDATE SET target_spec = excluded.target_spec, updated_at = excluded.updated_at",
            params![phase.as_str(), spec, now],
        )?;
        Ok(())
    }

    #[cfg(test)]
    pub fn transitions_for(&self, session_id: &str) -> Vec<PhaseTransition> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT session_id, from_phase, to_phase, model, created_at
                 FROM phase_transitions WHERE session_id = ?1 ORDER BY id ASC",
            )
            .unwrap();
        stmt.query_map(params![session_id], |r| {
            let from: Option<String> = r.get(1)?;
            let to: String = r.get(2)?;
            Ok(PhaseTransition {
                session_id: r.get(0)?,
                from_phase: from.as_deref().and_then(Phase::parse),
                to_phase: Phase::parse(&to).unwrap_or(Phase::Plan),
                model: r.get(3)?,
                created_at: r.get::<_, i64>(4)? as u64,
            })
        })
        .unwrap()
        .flatten()
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Backend;

    #[test]
    fn projects_tasks_and_transitions() {
        let mut db = Db::open_in_memory().unwrap();
        assert_eq!(db.list_projects(), vec!["default"]);

        db.ensure_project("gpu-manager").unwrap();
        assert_eq!(db.list_projects(), vec!["default", "gpu-manager"]);

        let rec = db.create_task("s1", "default", IngestKind::Feature, Phase::Plan, Some("claude (opus)")).unwrap();
        assert_eq!(rec.project, "default");
        assert_eq!(rec.kind, IngestKind::Feature);
        assert_eq!(rec.phase, Phase::Plan);
        assert!(!rec.model_override);

        db.move_phase("s1", Phase::Plan, Phase::Implementation, Some("pi (gemini-4-neon)")).unwrap();
        db.move_project("s1", "gpu-manager").unwrap();
        db.set_model_override("s1", true).unwrap();

        let tasks = db.load_tasks();
        let t = tasks.get("s1").unwrap();
        assert_eq!(t.phase, Phase::Implementation);
        assert_eq!(t.project, "gpu-manager");
        assert!(t.model_override);

        let log = db.transitions_for("s1");
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].from_phase, None);
        assert_eq!(log[0].to_phase, Phase::Plan);
        assert_eq!(log[1].from_phase, Some(Phase::Plan));
        assert_eq!(log[1].to_phase, Phase::Implementation);

        db.delete_task("s1").unwrap();
        assert!(db.load_tasks().is_empty());
        assert!(db.transitions_for("s1").is_empty());
    }

    #[test]
    fn lineage_and_proposals() {
        let mut db = Db::open_in_memory().unwrap();
        db.create_task("parent", "orchestra", IngestKind::Qq, Phase::Investigate, None).unwrap();
        db.create_task("child", "orchestra", IngestKind::Feature, Phase::Plan, None).unwrap();
        db.set_lineage("child", Some("parent"), Some("parent")).unwrap();
        let tasks = db.load_tasks();
        assert_eq!(tasks["child"].parent_id.as_deref(), Some("parent"));
        assert_eq!(tasks["parent"].parent_id, None);

        let id = db
            .add_proposal(&Proposal {
                id: 0,
                prompt: "plan #11".into(),
                project: "orchestra".into(),
                kind: IngestKind::Feature,
                phase: Phase::Plan,
                parent_id: None,
                spawned_from: Some("parent".into()),
                repo_dir: Some("/repo".into()),
                created_at: 0,
            })
            .unwrap();
        let ps = db.list_proposals();
        assert_eq!(ps.len(), 1);
        assert_eq!(ps[0].prompt, "plan #11");
        assert_eq!(ps[0].spawned_from.as_deref(), Some("parent"));
        assert!(db.remove_proposal(id));
        assert!(!db.remove_proposal(id));
        assert!(db.list_proposals().is_empty());
    }

    #[test]
    fn phase_defaults_roundtrip() {
        let db = Db::open_in_memory().unwrap();
        assert!(db.phase_target(Phase::Plan).is_none());
        let t = Target { backend: Backend::Pi, model: Some("google-vertex/gemini-4-neon".into()) };
        db.set_phase_target(Phase::Plan, &t).unwrap();
        assert_eq!(db.phase_target(Phase::Plan), Some(t));
    }
}
