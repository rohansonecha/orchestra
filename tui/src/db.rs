// db.rs — Lightweight local SQLite store (~/.orchestra/orchestra.db) for
// Kanban projects, tasks, phase state transitions, and per-phase default
// models. Structured state lives here; human-readable artifacts (designs,
// test plans, review notes) stay separate.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::{
    params, Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior,
};

use crate::artifact::Artifact;
use crate::classify::IngestKind;
use crate::docwatch::{Wait, WaitState};
use crate::install_wait::{InstallState, InstallWait};
use crate::outbox::{IfGone, OutRow};
use crate::paths;
use crate::phases::{target_spec, Phase, Phases};
use crate::push::{Device, Item};
use crate::question::Ask;
use crate::remote::RemoteBox;
use crate::session;
use crate::switch::Target;
use crate::task::{ApprovalPoint, Role};

/// Current database layout. Version 1 keyed tasks by session id; version 2
/// gives each task its own id and records each session's role in it.
/// Version 3 adds the `phases` table.
/// Version 4 adds `phases.hidden` and `project_leads`.
pub const SCHEMA_VERSION: i64 = 4;

/// Version 3: the Kanban phases, in order. Empty text = none.
const PHASES_TABLE: &str = "
CREATE TABLE IF NOT EXISTS phases (
    key      TEXT PRIMARY KEY,
    label    TEXT NOT NULL,
    position INTEGER NOT NULL,
    approval TEXT NOT NULL DEFAULT '',
    worker   TEXT NOT NULL DEFAULT '',
    intake   TEXT NOT NULL DEFAULT '',
    hint     TEXT NOT NULL DEFAULT '',
    aliases  TEXT NOT NULL DEFAULT '',
    model    TEXT,
    hidden   INTEGER NOT NULL DEFAULT 0
);
";

/// Version 4: each project's orchestrator ("lead") session and the repo it
/// starts in.
const LEADS_TABLE: &str = "CREATE TABLE IF NOT EXISTS project_leads (project TEXT PRIMARY KEY, session_id TEXT NOT NULL, repo TEXT NOT NULL, created_at INTEGER NOT NULL);";

/// Messages on their way to an agent, or not delivered (outbox.rs).
const OUTBOX_TABLE: &str = "
CREATE TABLE IF NOT EXISTS outbox (
    id TEXT PRIMARY KEY, session_id TEXT NOT NULL,
    kind TEXT NOT NULL,   -- reply | notice
    text TEXT NOT NULL,
    state TEXT NOT NULL,  -- sending | failed | held | queued
    error TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL, tried_at INTEGER NOT NULL DEFAULT 0,
    tries INTEGER NOT NULL DEFAULT 0,
    owner TEXT NOT NULL DEFAULT '',  -- the process sending it, `<pid> <start>`
    -- queued: where the transcript ended and which process has it, as JSON
    typed TEXT NOT NULL DEFAULT ''
);
-- Ids of delivered messages, so one sent again is not delivered again.
CREATE TABLE IF NOT EXISTS outbox_done (id TEXT PRIMARY KEY, at INTEGER NOT NULL);
";

/// Pages and apps the agents published (artifact.rs). A row is written before
/// its Sailbox is made and stays after it ended, so no Sailbox is unknown.
const ARTIFACTS_TABLE: &str = "
CREATE TABLE IF NOT EXISTS artifacts (
    id         TEXT PRIMARY KEY,
    title      TEXT NOT NULL,
    session_id TEXT NOT NULL,           -- who published it
    task_id    TEXT,                    -- that session's task
    is_lead    INTEGER NOT NULL,        -- published by a project orchestrator
    app        TEXT NOT NULL,           -- the start command; empty for a page
    secret     TEXT NOT NULL,
    status     TEXT NOT NULL,           -- publishing | live | error | ended
    error      TEXT NOT NULL DEFAULT '',
    version    INTEGER NOT NULL,
    box_id     TEXT NOT NULL DEFAULT '',  -- its Sailbox; empty: none to end
    url        TEXT NOT NULL DEFAULT '',  -- the Sailbox's address
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    started_at INTEGER NOT NULL         -- when the last publishing began
);
";

const ARTIFACT_COLUMNS: &str = "id, title, session_id, task_id, is_lead, app, secret, status, \
     error, version, box_id, url, created_at, updated_at, started_at";

fn artifact_from_row(r: &rusqlite::Row) -> rusqlite::Result<Artifact> {
    Ok(Artifact {
        id: r.get(0)?,
        title: r.get(1)?,
        session_id: r.get(2)?,
        task_id: r.get(3)?,
        is_lead: r.get(4)?,
        app: r.get(5)?,
        secret: r.get(6)?,
        status: r.get(7)?,
        error: r.get(8)?,
        version: r.get(9)?,
        box_id: r.get(10)?,
        url: r.get(11)?,
        created_at: r.get::<_, i64>(12)? as u64,
        updated_at: r.get::<_, i64>(13)? as u64,
        started_at: r.get::<_, i64>(14)? as u64,
    })
}

/// The Sailbox of each remote session (remote/). A session can have had
/// several; the live one has `ended_at` 0.
const REMOTE_TABLE: &str = "
CREATE TABLE IF NOT EXISTS remote_boxes (
    external_id TEXT PRIMARY KEY, session_id TEXT NOT NULL,
    box_id TEXT NOT NULL DEFAULT '',   -- empty until Sail made it
    state TEXT NOT NULL,               -- remote::STARTING ...
    error TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL, ended_at INTEGER NOT NULL DEFAULT 0,
    cost_nanos INTEGER NOT NULL DEFAULT 0,
    cost_at INTEGER NOT NULL DEFAULT 0, -- 0: never read
    ran_at INTEGER NOT NULL DEFAULT 0,  -- last known awake
    policy_id TEXT NOT NULL DEFAULT '',
    repo_root TEXT NOT NULL DEFAULT '', worktree TEXT NOT NULL DEFAULT '',
    branch TEXT NOT NULL DEFAULT '',
    -- The work both sides had last, and when it was saved here.
    last_head TEXT NOT NULL DEFAULT '', last_tree TEXT NOT NULL DEFAULT '',
    saved_at INTEGER NOT NULL DEFAULT 0,
    end_wanted INTEGER NOT NULL DEFAULT 0,
    note TEXT NOT NULL DEFAULT '',
    ready_at INTEGER NOT NULL DEFAULT 0, -- filled, so an agent may have run in it
    -- Asleep, with every transcript and document of it here; 0: some may be missing.
    files_at INTEGER NOT NULL DEFAULT 0,
    files_tries INTEGER NOT NULL DEFAULT 0 -- failed tries to fetch them at its end
);
";

const REMOTE_COLUMNS: &str = "external_id, session_id, box_id, state, error, created_at, \
    ended_at, cost_nanos, cost_at, ran_at, policy_id, repo_root, worktree, branch, last_head, \
    last_tree, saved_at, end_wanted, note, ready_at, files_at, files_tries";

fn remote_from_row(r: &rusqlite::Row) -> rusqlite::Result<RemoteBox> {
    let num = |i: usize| r.get::<_, i64>(i).map(|n| n.max(0) as u64);
    Ok(RemoteBox {
        external_id: r.get(0)?,
        session_id: r.get(1)?,
        box_id: r.get(2)?,
        state: r.get(3)?,
        error: crate::remote::plain(&r.get::<_, String>(4)?),
        created_at: num(5)?,
        ended_at: num(6)?,
        cost_nanos: num(7)?,
        cost_at: num(8)?,
        ran_at: num(9)?,
        policy_id: r.get(10)?,
        repo_root: r.get(11)?,
        worktree: r.get(12)?,
        branch: r.get(13)?,
        last_head: r.get(14)?,
        last_tree: r.get(15)?,
        saved_at: num(16)?,
        end_wanted: num(17)?,
        note: crate::remote::plain(&r.get::<_, String>(18)?),
        ready_at: num(19)?,
        files_at: num(20)?,
        files_tries: num(21)?,
    })
}

const OUTBOX_COLUMNS: &str =
    "id, session_id, kind, text, state, error, created_at, tried_at, tries, owner, typed";

fn out_from_row(r: &rusqlite::Row) -> rusqlite::Result<OutRow> {
    Ok(OutRow {
        id: r.get(0)?,
        session_id: r.get(1)?,
        kind: r.get(2)?,
        text: r.get(3)?,
        state: r.get(4)?,
        error: r.get(5)?,
        created_at: r.get::<_, i64>(6)? as u64,
        tried_at: r.get::<_, i64>(7)? as u64,
        tries: r.get::<_, i64>(8)? as u64,
        owner: r.get(9)?,
        typed: r.get(10)?,
    })
}

/// Version 2 task tables. Every statement is idempotent.
const V2_TABLES: &str = "
CREATE TABLE IF NOT EXISTS tasks (
    id           TEXT PRIMARY KEY,
    project      TEXT NOT NULL REFERENCES projects(name),
    kind         TEXT NOT NULL DEFAULT 'feature',
    phase        TEXT NOT NULL,
    created_at   INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL,
    parent_id    TEXT,
    spawned_from TEXT
);
CREATE TABLE IF NOT EXISTS task_sessions (
    session_id TEXT PRIMARY KEY,
    task_id    TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    role       TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS one_orchestrator_per_task
    ON task_sessions(task_id) WHERE role = 'orchestrator';
CREATE TABLE IF NOT EXISTS phase_transitions (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id    TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    from_phase TEXT,
    to_phase   TEXT NOT NULL,
    model      TEXT,
    created_at INTEGER NOT NULL
);
";

/// Tables added in build step 2: Rohan's approvals, his feedback, and a
/// permanent log of every session that was part of a task. `feedback` and
/// `session_log` have no foreign key, so they outlive deleted tasks.
const V2_EXTRA_TABLES: &str = "
CREATE TABLE IF NOT EXISTS approvals (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id    TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    point      TEXT NOT NULL,
    said       TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    used_at    INTEGER
);
CREATE TABLE IF NOT EXISTS feedback (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id    TEXT NOT NULL,
    phase      TEXT NOT NULL,
    role       TEXT NOT NULL,
    kind       TEXT NOT NULL,
    said       TEXT NOT NULL,
    proposal   TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS session_log (
    session_id TEXT PRIMARY KEY,
    task_id    TEXT NOT NULL,
    role       TEXT NOT NULL,
    transcript TEXT,
    added_at   INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS cleanups (
    task_id    TEXT PRIMARY KEY,
    checked_at INTEGER NOT NULL,
    kept       TEXT NOT NULL DEFAULT ''
);
-- unused since doc_waits (kept: existing DBs have it)
CREATE TABLE IF NOT EXISTS doc_notices (
    task_id    TEXT NOT NULL,
    doc        TEXT NOT NULL,
    line       TEXT NOT NULL,
    at         INTEGER NOT NULL,
    PRIMARY KEY (task_id, doc)
);
CREATE TABLE IF NOT EXISTS doc_waits (
    task_id TEXT NOT NULL, doc TEXT NOT NULL, line TEXT NOT NULL,
    role TEXT NOT NULL, state TEXT NOT NULL, at INTEGER NOT NULL,
    PRIMARY KEY (task_id, doc)
);
-- The session each brief was last handed to (`orchestra task worker start`).
CREATE TABLE IF NOT EXISTS worker_briefs (
    task_id    TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    path       TEXT NOT NULL,
    role       TEXT NOT NULL,
    session_id TEXT NOT NULL,
    PRIMARY KEY (task_id, path, role)
);
CREATE TABLE IF NOT EXISTS watcher_lease (
    id INTEGER PRIMARY KEY CHECK (id = 1), pid INTEGER NOT NULL, beat INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS task_modes (
    task_id    TEXT PRIMARY KEY,
    mode       TEXT NOT NULL,
    said       TEXT NOT NULL,
    set_at     INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS task_models (
    task_id    TEXT PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE,
    spec       TEXT NOT NULL,
    set_at     INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS project_modes (
    project    TEXT PRIMARY KEY,
    mode       TEXT NOT NULL,
    set_at     INTEGER NOT NULL
);
-- A project's own model for a phase, before the phase's own (phases.model).
CREATE TABLE IF NOT EXISTS project_phase_models (
    project    TEXT NOT NULL REFERENCES projects(name) ON DELETE CASCADE,
    phase      TEXT NOT NULL REFERENCES phases(key) ON DELETE CASCADE,
    spec       TEXT NOT NULL,
    set_at     INTEGER NOT NULL,
    PRIMARY KEY (project, phase)
);
-- What Rohan sent to a task's orchestrator: the only words an approval in the
-- loop may quote. used_for: the approval points it was used for, separated by
-- spaces. outbox_id: the outbox row that carries it; empty when it was not
-- sent through the outbox.
CREATE TABLE IF NOT EXISTS rohan_messages (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id    TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    text       TEXT NOT NULL,
    via        TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    used_for   TEXT NOT NULL DEFAULT '',
    outbox_id  TEXT NOT NULL DEFAULT ''
);
-- Failed test cases and open review issues that Rohan accepted
-- (`orchestra task accept`). doc: the document's key; detail: the case's
-- Result when he accepted it, empty for an issue.
CREATE TABLE IF NOT EXISTS acceptances (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id    TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    doc        TEXT NOT NULL,
    item       TEXT NOT NULL,
    detail     TEXT NOT NULL,
    said       TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
-- Requests of the web GUI to start a task, by the page's id for them, so one
-- sent again starts nothing. session_id: the new task's orchestrator; empty
-- while owner (session::this_process) still starts it.
CREATE TABLE IF NOT EXISTS task_requests (
    id         TEXT PRIMARY KEY,
    owner      TEXT NOT NULL,
    session_id TEXT NOT NULL DEFAULT '',
    at         INTEGER NOT NULL
);
-- Questions an orchestrator asked with `orchestra project ask`, until Rohan
-- answers (question.rs).
CREATE TABLE IF NOT EXISTS asks (
    session_id TEXT PRIMARY KEY,
    text       TEXT NOT NULL,
    at         INTEGER NOT NULL
);
-- Browsers that get notifications (push/). endpoint is empty once the push
-- service said it expired.
CREATE TABLE IF NOT EXISTS push_devices (
    id         TEXT PRIMARY KEY,
    name       TEXT NOT NULL,
    endpoint   TEXT NOT NULL,
    p256dh     TEXT NOT NULL,
    auth       TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    sent_at    INTEGER NOT NULL DEFAULT 0,
    error      TEXT NOT NULL DEFAULT '',
    expired_at INTEGER NOT NULL DEFAULT 0
);
-- What needs Rohan now and whether he was notified, so a restart repeats nothing.
CREATE TABLE IF NOT EXISTS push_items (
    key     TEXT PRIMARY KEY,
    seen_at INTEGER NOT NULL,
    sent_at INTEGER NOT NULL DEFAULT 0,
    gone_at INTEGER NOT NULL DEFAULT 0
);
-- A task's merged PR of orchestra's own repository, until a build with it
-- runs and the task's orchestrator was told (install_wait.rs). state:
-- InstallState; tries: failed sends; at: when the row last changed.
CREATE TABLE IF NOT EXISTS install_waits (
    task_id     TEXT PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE,
    url         TEXT NOT NULL,
    merge_commit TEXT NOT NULL,
    merged_at   TEXT NOT NULL,
    state       TEXT NOT NULL,
    tries       INTEGER NOT NULL DEFAULT 0,
    at          INTEGER NOT NULL
);
";

/// Days a `task_requests` row is kept.
const KEEP_REQUEST_DAYS: u64 = 7;

/// What `Db::claim_task_request` found.
#[derive(Debug, PartialEq, Eq)]
pub enum TaskRequest {
    /// The caller starts the task, then calls `end_task_request`.
    New,
    /// Another request with this id starts it now.
    Starting,
    /// It was started; its orchestrator's session id.
    Started(String),
}

/// A message Rohan sent to a task (`rohan_messages`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RohanMessage {
    pub id: i64,
    pub text: String,
    /// How it reached the task, e.g. "in the task's chat".
    pub via: String,
    /// When he sent it.
    pub at: u64,
}

/// Whether a task's orchestrator stops at the approval points (Loop, the
/// default) or approves them itself and tells Rohan (Autopilot).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Loop,
    Autopilot,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Loop => "loop",
            Mode::Autopilot => "autopilot",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Mode::Loop => "in the loop",
            Mode::Autopilot => "autopilot",
        }
    }

    pub fn parse(s: &str) -> Option<Mode> {
        match s
            .trim()
            .to_ascii_lowercase()
            .replace(['-', '_', ' '], "")
            .as_str()
        {
            "loop" | "intheloop" | "manual" => Some(Mode::Loop),
            "autopilot" | "auto" => Some(Mode::Autopilot),
            _ => None,
        }
    }
}

/// A task's mode and the words that set it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModeRow {
    pub mode: Mode,
    pub said: String,
    pub set_at: u64,
}

/// A task's Done cleanup (cleanup.rs): when it last ran, and the worktrees
/// it kept then, one per line ('' when none).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupRow {
    pub checked_at: u64,
    pub kept: String,
}

/// Rohan's go-ahead at an approval point ("plan" or "merge"), in his words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Approval {
    pub id: i64,
    pub task_id: String,
    pub point: String,
    pub said: String,
    pub created_at: u64,
    /// When a move consumed it; an approval allows one move.
    pub used_at: Option<u64>,
}

/// A failed test case or an open review issue that Rohan accepted (`acceptances`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Acceptance {
    /// The document's key: "test-plan" or "review".
    pub doc: String,
    /// The case's text or the issue's id.
    pub item: String,
    /// The case's Result when he accepted it; empty for an issue.
    pub detail: String,
    pub said: String,
    pub created_at: u64,
}

/// Feedback from Rohan and how to make it the default next time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Feedback {
    pub id: i64,
    pub task_id: String,
    pub phase: String,
    /// Role of the session that recorded it, or "rohan".
    pub role: String,
    pub kind: String,
    pub said: String,
    pub proposal: String,
    pub created_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRecord {
    pub id: String,
    pub project: String,
    pub kind: IngestKind,
    /// Key of the task's phase.
    pub phase: String,
    pub created_at: u64,
    pub updated_at: u64,
    /// Parent task id when this task is a sub-task.
    pub parent_id: Option<String>,
    /// Session id this task was spawned from (sub-tasks and follow-ups).
    pub spawned_from: Option<String>,
}

/// A session's place in a task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub session_id: String,
    pub task_id: String,
    pub role: Role,
    pub created_at: u64,
}

/// A brief handed to a worker of a task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerBrief {
    /// Canonical path of the brief.
    pub path: String,
    pub role: Role,
    /// The session it was last handed to.
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhaseTransition {
    pub task_id: String,
    pub from_phase: Option<String>,
    pub to_phase: String,
    pub model: Option<String>,
    pub created_at: u64,
}

const TASK_COLUMNS: &str =
    "id, project, kind, phase, created_at, updated_at, parent_id, spawned_from";

fn task_from_row(r: &rusqlite::Row) -> rusqlite::Result<TaskRecord> {
    let kind_str: String = r.get(2)?;
    Ok(TaskRecord {
        id: r.get(0)?,
        project: r.get(1)?,
        kind: IngestKind::parse(&kind_str).unwrap_or(IngestKind::Feature),
        phase: r.get(3)?,
        created_at: r.get::<_, i64>(4)? as u64,
        updated_at: r.get::<_, i64>(5)? as u64,
        parent_id: r.get(6)?,
        spawned_from: r.get(7)?,
    })
}

fn member_from_row(r: &rusqlite::Row) -> rusqlite::Result<Member> {
    let role: String = r.get(2)?;
    Ok(Member {
        session_id: r.get(0)?,
        task_id: r.get(1)?,
        // Orchestra only writes valid roles; an unknown one still loads.
        role: Role::parse(&role).unwrap_or(Role::Implementer),
        created_at: r.get::<_, i64>(3)? as u64,
    })
}

/// Move a version 1 database (tasks keyed by session id) to version 2.
/// Every existing task keeps id = its session id, and that session becomes
/// its orchestrator.
fn migrate_v1(tx: &Transaction) -> rusqlite::Result<()> {
    // Older version 1 databases lack these columns; the error when one
    // already exists is expected.
    let _ = tx.execute(
        "ALTER TABLE tasks ADD COLUMN kind TEXT NOT NULL DEFAULT 'feature'",
        [],
    );
    let _ = tx.execute("ALTER TABLE tasks ADD COLUMN parent_id TEXT", []);
    let _ = tx.execute("ALTER TABLE tasks ADD COLUMN spawned_from TEXT", []);
    tx.execute_batch(
        "UPDATE tasks SET phase = 'investigate' WHERE kind IN ('bug', 'qq') AND phase = 'plan';
         ALTER TABLE tasks RENAME TO tasks_v1;
         ALTER TABLE phase_transitions RENAME TO phase_transitions_v1;",
    )?;
    tx.execute_batch(V2_TABLES)?;
    tx.execute_batch(
        "INSERT INTO tasks (id, project, kind, phase, created_at, updated_at, parent_id, spawned_from)
             SELECT session_id, project, kind, phase, created_at, updated_at, parent_id, spawned_from FROM tasks_v1;
         INSERT INTO task_sessions (session_id, task_id, role, created_at)
             SELECT session_id, session_id, 'orchestrator', created_at FROM tasks_v1;
         INSERT INTO phase_transitions (id, task_id, from_phase, to_phase, model, created_at)
             SELECT id, session_id, from_phase, to_phase, model, created_at FROM phase_transitions_v1
             WHERE session_id IN (SELECT session_id FROM tasks_v1);
         DROP TABLE phase_transitions_v1;
         DROP TABLE tasks_v1;",
    )
}

/// Version 2 → 3: add the `phases` table with the seed rows, take the
/// default models from `phase_defaults` (left in place), and put tasks in an
/// unknown phase into `plan`.
fn migrate_v2(tx: &Transaction) -> rusqlite::Result<()> {
    tx.execute_batch(PHASES_TABLE)?;
    for (i, p) in Phases::seed().all().iter().enumerate() {
        tx.execute(
            "INSERT OR IGNORE INTO phases (key, label, position, approval, worker, intake, hint, aliases, model, hidden)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                p.key,
                p.label,
                i as i64,
                p.approval.map(ApprovalPoint::as_str).unwrap_or(""),
                p.worker.map(Role::as_str).unwrap_or(""),
                p.intake.iter().map(|k| k.as_str()).collect::<Vec<_>>().join(","),
                p.hint,
                p.aliases.join(","),
                p.model.as_ref().map(target_spec),
                p.hidden as i64,
            ],
        )?;
    }
    tx.execute_batch(
        "UPDATE phases SET model = (SELECT target_spec FROM phase_defaults d WHERE d.phase = phases.key)
             WHERE key IN (SELECT phase FROM phase_defaults);
         UPDATE tasks SET phase = 'plan' WHERE phase NOT IN (SELECT key FROM phases);",
    )
}

/// Version 3 → 4: add `phases.hidden` and hide Done.
fn migrate_v3(tx: &Transaction) -> rusqlite::Result<()> {
    let has: i64 = tx.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('phases') WHERE name = 'hidden'",
        [],
        |r| r.get(0),
    )?;
    if has == 0 {
        tx.execute_batch("ALTER TABLE phases ADD COLUMN hidden INTEGER NOT NULL DEFAULT 0")?;
    }
    tx.execute_batch("UPDATE phases SET hidden = 1 WHERE key = 'done'")
}

fn phase_from_row(r: &rusqlite::Row) -> rusqlite::Result<Phase> {
    let approval: String = r.get(2)?;
    let worker: String = r.get(3)?;
    let intake: String = r.get(4)?;
    let aliases: String = r.get(6)?;
    let model: Option<String> = r.get(7)?;
    Ok(Phase {
        key: r.get(0)?,
        label: r.get(1)?,
        approval: ApprovalPoint::parse(&approval),
        worker: Role::parse(&worker),
        intake: intake.split(',').filter_map(IngestKind::parse).collect(),
        hint: r.get(5)?,
        aliases: aliases
            .split(',')
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(str::to_string)
            .collect(),
        model: model.as_deref().and_then(Target::parse),
        hidden: r.get::<_, i64>(8)? != 0,
    })
}

/// A project's orchestrator session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeadRow {
    pub project: String,
    pub session_id: String,
    pub repo: String,
}

fn lead_from_row(r: &rusqlite::Row) -> rusqlite::Result<LeadRow> {
    Ok(LeadRow {
        project: r.get(0)?,
        session_id: r.get(1)?,
        repo: r.get(2)?,
    })
}

pub struct Db {
    conn: Connection,
    /// The database file; None in memory.
    path: Option<PathBuf>,
    /// Device and inode of `path` when it was opened.
    file_id: Option<(u64, u64)>,
}

/// Projects' own models: project → phase key → model.
pub type ProjectModels = HashMap<String, BTreeMap<String, Target>>;

/// Everything the board shows, as `Db::read_board` read it.
#[derive(Debug)]
pub struct BoardRead {
    pub tasks: HashMap<String, TaskRecord>,
    pub members: HashMap<String, Member>,
    pub autopilot: std::collections::HashSet<String>,
    /// The tasks with a model of their own, by task id.
    pub models: HashMap<String, Target>,
    pub project_models: ProjectModels,
    pub leads: Vec<LeadRow>,
    pub projects: Vec<String>,
    pub phases: Phases,
    /// Every Sailbox a session has had, oldest first, by session id.
    pub boxes: HashMap<String, Vec<RemoteBox>>,
}

/// Collect a query's rows. A row that does not decode (a value this
/// version does not know) is skipped, as before; an error from SQLite
/// itself (busy, I/O) fails the whole read instead of cutting it short.
fn collect_rows<T>(rows: impl Iterator<Item = rusqlite::Result<T>>) -> rusqlite::Result<Vec<T>> {
    let mut out = Vec::new();
    for row in rows {
        match row {
            Ok(v) => out.push(v),
            Err(e @ rusqlite::Error::SqliteFailure(..)) => return Err(e),
            Err(_) => {}
        }
    }
    Ok(out)
}

/// Sync the write-ahead log of the database at `path` to the disk. Without
/// one there is nothing to do: SQLite wrote it into the database, and synced
/// that itself.
fn sync_wal(path: &Path) -> std::io::Result<()> {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    match std::fs::File::open(wal) {
        Ok(file) => file.sync_data(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// The file that says there was a database at `path`: from then on a missing
/// one is lost, not new.
fn created_marker(path: &Path) -> PathBuf {
    let mut marker = path.as_os_str().to_owned();
    marker.push(".created");
    marker.into()
}

/// Device and inode of the file at `path`.
fn file_id(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.dev(), meta.ino()))
}

impl Db {
    /// Open `~/.orchestra/orchestra.db`, creating parent dirs and tables as
    /// needed. The error names the file and the reason. Callers report it:
    /// working on an empty database instead would show no tasks and lose
    /// every write.
    pub fn open_default() -> Result<Self, String> {
        Self::open_or_explain(&paths::db_file())
    }

    /// `open_default` for the database at `path`.
    fn open_or_explain(path: &Path) -> Result<Self, String> {
        Self::open_retrying(path, Duration::from_secs(5))
    }

    /// `open_default` for the database at `path`. Two processes that create
    /// it at the same moment can get "database is locked" at once, whatever
    /// the busy timeout is: tries again while it is locked, for up to `wait`.
    fn open_retrying(path: &Path, wait: Duration) -> Result<Self, String> {
        let explain =
            |e: &dyn std::fmt::Display| format!("cannot open the database {}: {e}", path.display());
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| explain(&e))?;
        }
        let deadline = Instant::now() + wait;
        loop {
            match Self::open(path) {
                Err(e)
                    if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(50));
                }
                opened => return opened.map_err(|e| explain(&e)),
            }
        }
    }

    /// Open the database at `path`. Creates it only the first time: when a
    /// database that was there is gone, an empty one in its place would show
    /// no tasks and take every new write.
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let marker = created_marker(path);
        let known = marker.exists();
        let mut flags = OpenFlags::default();
        if known {
            flags.remove(OpenFlags::SQLITE_OPEN_CREATE);
        }
        let conn = Connection::open_with_flags(path, flags).map_err(|e| match e {
            rusqlite::Error::SqliteFailure(code, _)
                if known && matches!(path.try_exists(), Ok(false)) =>
            {
                let why = format!(
                    "the file is gone. Put it back, or delete {} to start with an empty one. \
                     Before you restore a backup, stop orchestra and delete {path}-wal and {path}-shm",
                    marker.display(),
                    path = path.display()
                );
                rusqlite::Error::SqliteFailure(code, Some(why))
            }
            e => e,
        })?;
        let file_id = file_id(path);
        conn.busy_timeout(Duration::from_secs(5))?;
        let mut db = Self {
            conn,
            path: Some(path.into()),
            file_id,
        };
        db.init(Some(path))?;
        // A commit then does not wait for the disk while it holds the write
        // lock. A power loss can undo the last commits, a crash of orchestra
        // cannot.
        db.conn.execute_batch("PRAGMA synchronous = NORMAL")?;
        if !known {
            // The database works without it; the next open tries again.
            let _ = std::fs::File::create(&marker);
        }
        Ok(db)
    }

    /// The database file is gone or another one took its place: this
    /// connection still works, on a file nobody else sees.
    pub fn file_lost(&self) -> bool {
        self.path
            .as_deref()
            .is_some_and(|p| file_id(p) != self.file_id)
    }

    /// An empty database for tests.
    #[cfg(test)]
    pub fn open_in_memory() -> rusqlite::Result<Self> {
        let conn = Connection::open_in_memory()?;
        let mut db = Self {
            conn,
            path: None,
            file_id: None,
        };
        db.init(None)?;
        Ok(db)
    }

    /// Create tables and migrate an older layout. `path` is the database
    /// file, used to write `<path>.v1-backup` before a version 1 migration.
    /// On an up-to-date file it only reads: it runs at every open, and must
    /// not wait for another process that writes (CREATE ... IF NOT EXISTS
    /// takes no write lock when the table is there).
    fn init(&mut self, path: Option<&Path>) -> rusqlite::Result<()> {
        self.conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS projects (
                 name       TEXT PRIMARY KEY,
                 created_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS phase_defaults (
                 phase       TEXT PRIMARY KEY,
                 target_spec TEXT NOT NULL,
                 updated_at  INTEGER NOT NULL
             );",
        )?;
        let v1 = self.user_version()? < 2 && self.has_column("tasks", "session_id")?;
        if v1 {
            if let Some(p) = path {
                // Another process may have written the backup already.
                let backup = format!("{}.v1-backup", p.display());
                let _ = self.conn.execute("VACUUM INTO ?1", params![backup]);
            }
        }
        if self.user_version()? == 2 {
            if let Some(p) = path {
                let backup = format!("{}.v2-backup", p.display());
                let _ = self.conn.execute("VACUUM INTO ?1", params![backup]);
            }
        }
        if self.user_version()? == 3 {
            if let Some(p) = path {
                let backup = format!("{}.v3-backup", p.display());
                let _ = self.conn.execute("VACUUM INTO ?1", params![backup]);
            }
        }
        if self.user_version()? < SCHEMA_VERSION {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            // Another process may have migrated it meanwhile.
            let version: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            if version < 2 {
                let has_v1: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM pragma_table_info('tasks') WHERE name = 'session_id'",
                    [],
                    |r| r.get(0),
                )?;
                if has_v1 > 0 {
                    migrate_v1(&tx)?;
                } else {
                    tx.execute_batch(V2_TABLES)?;
                }
                tx.execute_batch("PRAGMA user_version = 2")?;
            }
            if version < 3 {
                migrate_v2(&tx)?;
                tx.execute_batch("PRAGMA user_version = 3")?;
            }
            if version < SCHEMA_VERSION {
                migrate_v3(&tx)?;
                tx.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))?;
            }
            tx.commit()?;
        }
        self.conn.execute_batch(V2_TABLES)?;
        // A pre-release build made `cleanups` with only `done_at`; its rows
        // just mean "checked once", so start the table again.
        let old_cleanups: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('cleanups') WHERE name = 'done_at'",
            [],
            |r| r.get(0),
        )?;
        if old_cleanups > 0 {
            self.conn.execute_batch("DROP TABLE cleanups")?;
        }
        self.conn.execute_batch(V2_EXTRA_TABLES)?;
        // Task sessions from before `session_log` was there.
        let unlogged: bool = self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM task_sessions
                 WHERE session_id NOT IN (SELECT session_id FROM session_log))",
            [],
            |r| r.get(0),
        )?;
        if unlogged {
            self.conn.execute_batch(
                "INSERT OR IGNORE INTO session_log (session_id, task_id, role, added_at)
                     SELECT session_id, task_id, role, created_at FROM task_sessions",
            )?;
        }
        self.conn.execute_batch(LEADS_TABLE)?;
        self.conn.execute_batch(OUTBOX_TABLE)?;
        // Together: each write of a first start waits for the disk.
        let tx = self.conn.unchecked_transaction()?;
        tx.execute_batch(ARTIFACTS_TABLE)?;
        tx.execute_batch(REMOTE_TABLE)?;
        tx.commit()?;
        self.add_column("outbox", "owner", "TEXT NOT NULL DEFAULT ''")?;
        self.add_column("outbox", "typed", "TEXT NOT NULL DEFAULT ''")?;
        self.add_remote_columns()?;
        self.conn.execute_batch("PRAGMA foreign_keys = ON")?;
        self.ensure_project("default")?;
        Ok(())
    }

    pub fn artifact_add(&self, a: &Artifact) -> rusqlite::Result<()> {
        self.conn.execute(
            &format!(
                "INSERT INTO artifacts ({ARTIFACT_COLUMNS}) VALUES
                 (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)"
            ),
            params![
                a.id,
                a.title,
                a.session_id,
                a.task_id,
                a.is_lead,
                a.app,
                a.secret,
                a.status,
                a.error,
                a.version,
                a.box_id,
                a.url,
                a.created_at as i64,
                a.updated_at as i64,
                a.started_at as i64,
            ],
        )?;
        Ok(())
    }

    /// Every artifact, ended ones too, the latest first. Fails when SQLite
    /// does: an empty list would read as "all are gone".
    pub fn artifacts(&self) -> rusqlite::Result<Vec<Artifact>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {ARTIFACT_COLUMNS} FROM artifacts ORDER BY updated_at DESC, id"
        ))?;
        let rows = stmt.query_map([], artifact_from_row)?;
        rows.collect()
    }

    pub fn artifact(&self, id: &str) -> rusqlite::Result<Option<Artifact>> {
        self.conn
            .query_row(
                &format!("SELECT {ARTIFACT_COLUMNS} FROM artifacts WHERE id = ?1"),
                params![id],
                artifact_from_row,
            )
            .optional()
    }

    /// A new version is being published. False when the artifact has ended.
    pub fn artifact_new_version(
        &self,
        id: &str,
        title: &str,
        app: &str,
        now: u64,
    ) -> rusqlite::Result<bool> {
        let n = self.conn.execute(
            "UPDATE artifacts SET title = ?2, app = ?3, version = version + 1,
                 status = 'publishing', error = '', started_at = ?4
             WHERE id = ?1 AND status != 'ended'",
            params![id, title, app, now as i64],
        )?;
        Ok(n > 0)
    }

    /// The same version is being put on a Sailbox again.
    pub fn artifact_restart(&self, id: &str, now: u64) -> rusqlite::Result<bool> {
        let n = self.conn.execute(
            "UPDATE artifacts SET status = 'publishing', error = '', started_at = ?2
             WHERE id = ?1 AND status != 'ended'",
            params![id, now as i64],
        )?;
        Ok(n > 0)
    }

    /// Record the artifact's Sailbox. False when the artifact has ended, and
    /// the caller must end the Sailbox.
    pub fn artifact_set_box(&self, id: &str, box_id: &str) -> rusqlite::Result<bool> {
        let n = self.conn.execute(
            "UPDATE artifacts SET box_id = ?2 WHERE id = ?1 AND status != 'ended'",
            params![id, box_id],
        )?;
        Ok(n > 0)
    }

    pub fn artifact_live(&self, id: &str, url: &str, now: u64) -> rusqlite::Result<bool> {
        let n = self.conn.execute(
            "UPDATE artifacts SET status = 'live', error = '', url = ?2, updated_at = ?3
             WHERE id = ?1 AND status != 'ended'",
            params![id, url, now as i64],
        )?;
        Ok(n > 0)
    }

    pub fn artifact_failed(&self, id: &str, error: &str, now: u64) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE artifacts SET status = 'error', error = ?2, updated_at = ?3
             WHERE id = ?1 AND status != 'ended'",
            params![id, error, now as i64],
        )?;
        Ok(())
    }

    /// End the artifact; its Sailbox stays recorded until it is gone too.
    /// False when it had ended already or is unknown.
    pub fn artifact_end(&self, id: &str, now: u64) -> rusqlite::Result<bool> {
        let n = self.conn.execute(
            "UPDATE artifacts SET status = 'ended', secret = '', url = '', error = '',
                 updated_at = ?2
             WHERE id = ?1 AND status != 'ended'",
            params![id, now as i64],
        )?;
        Ok(n > 0)
    }

    /// The Sailbox `box_id` has ended.
    pub fn artifact_box_gone(&self, id: &str, box_id: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE artifacts SET box_id = '' WHERE id = ?1 AND box_id = ?2",
            params![id, box_id],
        )?;
        Ok(())
    }

    /// Add a message. False when its id is known already, waiting or
    /// delivered (nothing changed).
    ///
    /// An accepted message is on the disk before the sender is told so: one
    /// commit, then a sync of the write-ahead log. The sync comes after the
    /// commit, so that others can write during it. A checkpoint in between is
    /// safe: SQLite syncs the log before it copies it.
    ///
    /// A failed sync is only logged. The message is stored and will be typed;
    /// after an error the page would send it again, and find its id known.
    pub fn outbox_add(&self, r: &OutRow) -> rusqlite::Result<bool> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let added = self.outbox_insert(r)?;
        tx.commit()?;
        if added {
            self.sync(&format!("message {}", r.id));
        }
        Ok(added)
    }

    /// Put what was committed so far on the disk; commits alone do not wait
    /// for it. An error is only logged, with `what` was to be synced.
    pub fn sync(&self, what: &str) {
        if let Some(Err(e)) = self.path.as_deref().map(sync_wal) {
            crate::watch::log(&format!("{what} not synced to disk: {e}"));
        }
    }

    /// `session` asks Rohan `text`; it replaces its question from before.
    pub fn set_ask(&self, session: &str, text: &str, now: u64) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO asks (session_id, text, at) VALUES (?1, ?2, ?3)",
            params![session, text, now as i64],
        )?;
        Ok(())
    }

    /// The questions that wait for Rohan, by session id.
    pub fn asks(&self) -> rusqlite::Result<HashMap<String, Ask>> {
        let mut stmt = self.conn.prepare("SELECT session_id, text, at FROM asks")?;
        let rows = stmt.query_map([], |r| {
            let ask = Ask {
                text: r.get(1)?,
                at: r.get::<_, i64>(2)? as u64,
            };
            Ok((r.get(0)?, ask))
        })?;
        rows.collect()
    }

    pub fn remove_ask(&self, session: &str) -> rusqlite::Result<()> {
        self.conn
            .execute("DELETE FROM asks WHERE session_id = ?1", params![session])?;
        Ok(())
    }

    /// Remove the question asked at `at`, not one that came after it.
    pub fn remove_ask_at(&self, session: &str, at: u64) -> rusqlite::Result<()> {
        self.conn.execute(
            "DELETE FROM asks WHERE session_id = ?1 AND at = ?2",
            params![session, at as i64],
        )?;
        Ok(())
    }

    /// Every device, expired ones too, the oldest first.
    pub fn push_devices(&self) -> rusqlite::Result<Vec<Device>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, endpoint, p256dh, auth, created_at, sent_at, error, expired_at
             FROM push_devices ORDER BY created_at, id",
        )?;
        let rows = stmt.query_map([], |r| {
            let num = |i: usize| r.get::<_, i64>(i).map(|n| n as u64);
            Ok(Device {
                id: r.get(0)?,
                name: r.get(1)?,
                endpoint: r.get(2)?,
                p256dh: r.get(3)?,
                auth: r.get(4)?,
                created_at: num(5)?,
                sent_at: num(6)?,
                error: r.get(7)?,
                expired_at: num(8)?,
            })
        })?;
        rows.collect()
    }

    pub fn add_push_device(&self, d: &Device) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT INTO push_devices (id, name, endpoint, p256dh, auth, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                d.id,
                d.name,
                d.endpoint,
                d.p256dh,
                d.auth,
                d.created_at as i64
            ],
        )?;
        Ok(())
    }

    /// The device `d.id` subscribed again. False when it was removed. Its page
    /// sends the subscription at every start: why the last notification failed
    /// stays unless that is another one.
    pub fn renew_push_device(&self, d: &Device) -> rusqlite::Result<bool> {
        let n = self.conn.execute(
            "UPDATE push_devices SET name = ?2, endpoint = ?3, p256dh = ?4, auth = ?5,
                 error = CASE WHEN endpoint = ?3 AND p256dh = ?4 AND auth = ?5
                     THEN error ELSE '' END,
                 expired_at = 0
             WHERE id = ?1",
            params![d.id, d.name, d.endpoint, d.p256dh, d.auth],
        )?;
        Ok(n > 0)
    }

    pub fn remove_push_device(&self, id: &str) -> rusqlite::Result<()> {
        self.conn
            .execute("DELETE FROM push_devices WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// The push service said that `endpoint` of device `id` is gone. One that
    /// the device renewed meanwhile stays.
    pub fn expire_push_device(&self, id: &str, endpoint: &str, now: u64) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE push_devices SET endpoint = '', p256dh = '', auth = '', expired_at = ?3
             WHERE id = ?1 AND endpoint = ?2",
            params![id, endpoint, now as i64],
        )?;
        Ok(())
    }

    /// The result of sending to device `id`: when it arrived (None keeps the
    /// last time), or why not.
    pub fn set_push_result(
        &self,
        id: &str,
        sent_at: Option<u64>,
        error: &str,
    ) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE push_devices SET sent_at = COALESCE(?2, sent_at), error = ?3 WHERE id = ?1",
            params![id, sent_at.map(|n| n as i64), error],
        )?;
        Ok(())
    }

    pub fn push_items(&self) -> rusqlite::Result<HashMap<String, Item>> {
        let mut stmt = self
            .conn
            .prepare("SELECT key, seen_at, sent_at, gone_at FROM push_items")?;
        let rows = stmt.query_map([], |r| {
            let num = |i: usize| r.get::<_, i64>(i).map(|n| n as u64);
            let item = Item {
                seen_at: num(1)?,
                sent_at: num(2)?,
                gone_at: num(3)?,
            };
            Ok((r.get(0)?, item))
        })?;
        rows.collect()
    }

    /// Store and remove items together, so a pass is recorded in full or not.
    pub fn update_push_items(
        &self,
        put: &[(String, Item)],
        remove: &[String],
    ) -> rusqlite::Result<()> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        for (key, i) in put {
            tx.execute(
                "INSERT OR REPLACE INTO push_items (key, seen_at, sent_at, gone_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![key, i.seen_at as i64, i.sent_at as i64, i.gone_at as i64],
            )?;
        }
        for key in remove {
            tx.execute("DELETE FROM push_items WHERE key = ?1", params![key])?;
        }
        tx.commit()
    }

    /// `outbox_add` inside its transaction.
    fn outbox_insert(&self, r: &OutRow) -> rusqlite::Result<bool> {
        let n = self.conn.execute(
            &format!(
                "INSERT OR IGNORE INTO outbox ({OUTBOX_COLUMNS})
                 SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11
                 WHERE NOT EXISTS (SELECT 1 FROM outbox_done WHERE id = ?1)"
            ),
            params![
                r.id,
                r.session_id,
                r.kind,
                r.text,
                r.state,
                r.error,
                r.created_at as i64,
                r.tried_at as i64,
                r.tries as i64,
                r.owner,
                r.typed
            ],
        )?;
        // Only Rohan's board and phone messages are `REPLY` rows.
        if n > 0 && r.kind == crate::outbox::REPLY {
            if let Err(e) = self.record_reply(r) {
                crate::watch::log(&format!("reply {} not recorded for approvals: {e}", r.id));
            }
            self.remove_ask(&r.session_id)?;
        }
        Ok(n > 0)
    }

    /// Record a reply sent to a task's orchestrator as Rohan's words.
    fn record_reply(&self, r: &OutRow) -> rusqlite::Result<()> {
        let task: Option<String> = self
            .conn
            .query_row(
                "SELECT task_id FROM task_sessions WHERE session_id = ?1 AND role = 'orchestrator'",
                params![r.session_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(task) = task else {
            return Ok(());
        };
        let text = r.message().plain();
        // An id that was taken back and sent again is still one message.
        let known = self.conn.execute(
            "UPDATE rohan_messages SET text = ?2 WHERE outbox_id = ?1",
            params![r.id, text],
        )?;
        if known == 0 {
            self.add_rohan_message(&task, &text, "in the task's chat", &r.id)?;
        }
        Ok(())
    }

    /// Move a message from state `from` to `to`, owned by this process; true
    /// when this call did it.
    pub fn outbox_claim(&self, id: &str, from: &str, to: &str, now: u64) -> bool {
        self.conn
            .execute(
                "UPDATE outbox SET state = ?3, tried_at = ?4, owner = ?5
                 WHERE id = ?1 AND state = ?2",
                params![id, from, to, now as i64, session::this_process()],
            )
            .is_ok_and(|n| n > 0)
    }

    pub fn outbox_fail(&self, id: &str, error: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE outbox SET state = 'failed', error = ?2 WHERE id = ?1",
            params![id, error],
        )?;
        Ok(())
    }

    /// Hold a notice that could not be typed, for another try; `failed` at
    /// the third.
    pub fn outbox_hold_again(&self, id: &str, error: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE outbox SET tries = tries + 1, error = ?2,
                 state = CASE WHEN tries + 1 >= 3 THEN 'failed' ELSE 'held' END
             WHERE id = ?1",
            params![id, error],
        )?;
        Ok(())
    }

    pub fn outbox_remove(&self, id: &str) -> rusqlite::Result<()> {
        self.conn
            .execute("DELETE FROM outbox WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// The agent has message `id`: remove it and remember its id.
    pub fn outbox_delivered(&self, id: &str, now: u64) -> rusqlite::Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO outbox_done (id, at) VALUES (?1, ?2)",
            params![id, now as i64],
        )?;
        tx.execute("DELETE FROM outbox WHERE id = ?1", params![id])?;
        tx.commit()
    }

    /// Forget the ids of messages delivered before `before`.
    pub fn outbox_forget(&self, before: u64) -> rusqlite::Result<()> {
        self.conn.execute(
            "DELETE FROM outbox_done WHERE at < ?1",
            params![before as i64],
        )?;
        Ok(())
    }

    /// Remove a message nobody is sending; true when it was there.
    pub fn outbox_discard(&self, id: &str) -> bool {
        self.conn
            .execute(
                "DELETE FROM outbox WHERE id = ?1 AND state IN ('failed', 'held')",
                params![id],
            )
            .is_ok_and(|n| n > 0)
    }

    pub fn outbox_remove_session(&self, session_id: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "DELETE FROM outbox WHERE session_id = ?1",
            params![session_id],
        )?;
        Ok(())
    }

    pub fn outbox_row(&self, id: &str) -> Option<OutRow> {
        self.outbox_read(id).ok().flatten()
    }

    /// `outbox_row`, telling a failed read from a message that is not there.
    pub fn outbox_read(&self, id: &str) -> rusqlite::Result<Option<OutRow>> {
        self.conn
            .query_row(
                &format!("SELECT {OUTBOX_COLUMNS} FROM outbox WHERE id = ?1"),
                params![id],
                out_from_row,
            )
            .optional()
    }

    /// Every message in the outbox, oldest first.
    pub fn outbox_rows(&self) -> Vec<OutRow> {
        let read = || -> rusqlite::Result<Vec<OutRow>> {
            let mut stmt = self.conn.prepare(&format!(
                "SELECT {OUTBOX_COLUMNS} FROM outbox ORDER BY created_at, rowid"
            ))?;
            let rows = stmt.query_map([], out_from_row)?;
            collect_rows(rows)
        };
        read().unwrap_or_default()
    }

    /// What was typed into this session's busy agent and is not known to be in
    /// its conversation yet, oldest first.
    pub fn outbox_queued(&self, session_id: &str) -> Vec<OutRow> {
        let mut rows = self.outbox_rows();
        rows.retain(|r| r.session_id == session_id && r.state == crate::outbox::QUEUED);
        rows
    }

    /// Remove the queued rows `gone`, and set `typed` of the rows `left`, each
    /// only while it is still the value that was read.
    pub fn outbox_settle(
        &self,
        gone: &[&OutRow],
        left: &[(&OutRow, String)],
    ) -> rusqlite::Result<()> {
        if gone.is_empty() && left.is_empty() {
            return Ok(());
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        for r in gone {
            tx.execute(
                "DELETE FROM outbox WHERE id = ?1 AND state = 'queued'",
                params![r.id],
            )?;
        }
        for (r, typed) in left {
            tx.execute(
                "UPDATE outbox SET typed = ?3 WHERE id = ?1 AND typed = ?2",
                params![r.id, r.typed, typed],
            )?;
        }
        tx.commit()
    }

    /// Put the rows `add` in place of the queued rows `remove`, and on the
    /// disk. When one of those is not there any more, because another process
    /// has moved or settled it, `if_gone` decides: false, with nothing changed,
    /// for `Refuse`.
    pub fn outbox_replace(
        &self,
        remove: &[String],
        add: &[OutRow],
        if_gone: IfGone,
    ) -> rusqlite::Result<bool> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        for id in remove {
            let gone = tx.execute(
                "DELETE FROM outbox WHERE id = ?1 AND state = 'queued'",
                params![id],
            )?;
            if gone == 0 && if_gone == IfGone::Refuse {
                // Dropped without a commit: rolled back.
                return Ok(false);
            }
        }
        for r in add {
            self.outbox_insert(r)?;
        }
        tx.commit()?;
        self.sync("moved messages");
        Ok(true)
    }

    /// What was moved to this session's agent, from the queue of the one before
    /// it, and is still to be sent, oldest first. Not a queued row: the agent
    /// has that one.
    pub fn outbox_moved(&self, session_id: &str) -> Vec<OutRow> {
        let mut rows = self.outbox_rows();
        rows.retain(|r| {
            r.session_id == session_id
                && r.kind == crate::outbox::MOVED
                && [crate::outbox::SENDING, crate::outbox::HELD].contains(&r.state.as_str())
        });
        rows
    }

    /// Whether a message to this session is being sent or held for it. True
    /// when it cannot be read: a session is not stopped on a guess.
    pub fn outbox_waits(&self, session_id: &str) -> bool {
        self.conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM outbox WHERE session_id = ?1 AND state <> ?2)",
                params![session_id, crate::outbox::FAILED],
                |r| r.get(0),
            )
            .unwrap_or(true)
    }

    /// Whether a message to this session is being sent now. True when it cannot be read.
    pub fn outbox_sends(&self, session_id: &str) -> bool {
        self.conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM outbox WHERE session_id = ?1 AND state = ?2)",
                params![session_id, crate::outbox::SENDING],
                |r| r.get(0),
            )
            .unwrap_or(true)
    }

    /// Fail a message still being sent by `owner`, not one that another
    /// process has claimed since.
    pub fn outbox_fail_owned(&self, id: &str, owner: &str, error: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE outbox SET state = 'failed', error = ?3
             WHERE id = ?1 AND owner = ?2 AND state = 'sending'",
            params![id, owner, error],
        )?;
        Ok(())
    }

    /// Record a box that is about to be made.
    pub fn remote_add(&self, b: &RemoteBox) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT INTO remote_boxes (external_id, session_id, box_id, state, created_at,
                 ran_at, repo_root, worktree, branch, last_head, last_tree)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                b.external_id,
                b.session_id,
                b.box_id,
                b.state,
                b.created_at as i64,
                b.repo_root,
                b.worktree,
                b.branch,
                b.last_head,
                b.last_tree
            ],
        )?;
        Ok(())
    }

    /// An error is never "no box": a box nobody seems to use is ended.
    fn remote_rows(
        &self,
        rest: &str,
        args: impl rusqlite::Params,
    ) -> Result<Vec<RemoteBox>, String> {
        self.conn
            .prepare(&format!("SELECT {REMOTE_COLUMNS} FROM remote_boxes {rest}"))
            .and_then(|mut q| q.query_map(args, remote_from_row)?.collect())
            .map_err(|e| format!("cannot read the list of Sailboxes: {e}"))
    }

    /// The live box of a session.
    pub fn remote_of(&self, session_id: &str) -> Result<Option<RemoteBox>, String> {
        let all = self.remote_all_of(session_id)?;
        Ok(all.into_iter().rev().find(|b| b.ended_at == 0))
    }

    /// Every box a session has had, oldest first.
    pub fn remote_all_of(&self, session_id: &str) -> Result<Vec<RemoteBox>, String> {
        self.remote_rows(
            "WHERE session_id = ?1 ORDER BY created_at, rowid",
            params![session_id],
        )
    }

    /// Every box, ended ones too, oldest first.
    pub fn remote_all(&self) -> Result<Vec<RemoteBox>, String> {
        self.remote_rows("ORDER BY created_at, rowid", [])
    }

    fn remote_by_session(&self) -> Result<HashMap<String, Vec<RemoteBox>>, String> {
        let mut all: HashMap<String, Vec<RemoteBox>> = HashMap::new();
        for b in self.remote_all()? {
            all.entry(b.session_id.clone()).or_default().push(b);
        }
        Ok(all)
    }

    /// Every box that has not ended.
    pub fn remote_live(&self) -> Result<Vec<RemoteBox>, String> {
        self.remote_rows("WHERE ended_at = 0 ORDER BY created_at, rowid", [])
    }

    /// A box seen in `state` now. One that ended keeps its state. `ran_at`
    /// is after every save so far while it runs, and when it is found asleep
    /// without us: then it ran until some time we do not know.
    pub fn remote_set_state(
        &self,
        external_id: &str,
        state: &str,
        error: &str,
    ) -> rusqlite::Result<()> {
        let awake = state == crate::remote::RUNNING;
        self.conn.execute(
            "UPDATE remote_boxes SET state = ?2, error = ?3,
                 files_at = CASE WHEN ?4 THEN 0 ELSE files_at END,
                 ran_at = CASE WHEN ?4 OR (?2 = ?6 AND state <> ?6) THEN ?5 ELSE ran_at END
             WHERE external_id = ?1 AND ended_at = 0",
            params![
                external_id,
                state,
                error,
                awake,
                session::unix_now() as i64 + 1,
                crate::remote::SLEEPING
            ],
        )?;
        Ok(())
    }

    /// `remote_set_state` for what a list shows, unless the row has changed
    /// from `was` since that list was asked for.
    pub fn remote_seen(&self, external_id: &str, was: &str, state: &str) -> rusqlite::Result<()> {
        let now_is: Option<String> = self
            .conn
            .query_row(
                "SELECT state FROM remote_boxes WHERE external_id = ?1",
                params![external_id],
                |r| r.get(0),
            )
            .optional()?;
        if now_is.as_deref() == Some(was) {
            self.remote_set_state(external_id, state, "")?;
        }
        Ok(())
    }

    /// The box was put to sleep right after its work was saved: there is
    /// nothing to save until it runs again.
    pub fn remote_slept(&self, external_id: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE remote_boxes SET state = ?2, error = '', ran_at = MIN(ran_at, saved_at)
             WHERE external_id = ?1 AND ended_at = 0",
            params![external_id, crate::remote::SLEEPING],
        )?;
        Ok(())
    }

    pub fn remote_set_box(
        &self,
        external_id: &str,
        box_id: &str,
        policy_id: &str,
    ) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE remote_boxes SET box_id = ?2, policy_id = ?3 WHERE external_id = ?1",
            params![external_id, box_id, policy_id],
        )?;
        Ok(())
    }

    /// The folder and branch of the session in the box.
    pub fn remote_set_place(
        &self,
        external_id: &str,
        worktree: &str,
        branch: &str,
    ) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE remote_boxes SET worktree = ?2, branch = ?3 WHERE external_id = ?1",
            params![external_id, worktree, branch],
        )?;
        Ok(())
    }

    /// Both sides have this work now.
    pub fn remote_set_saved(
        &self,
        external_id: &str,
        head: &str,
        tree: &str,
        now: u64,
    ) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE remote_boxes SET last_head = ?2, last_tree = ?3, saved_at = ?4
             WHERE external_id = ?1",
            params![external_id, head, tree, now as i64],
        )?;
        Ok(())
    }

    /// The box sleeps, and its transcripts and documents are all here.
    pub fn remote_files_here(&self, external_id: &str, now: u64) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE remote_boxes SET files_at = ?2 WHERE external_id = ?1",
            params![external_id, now as i64],
        )?;
        Ok(())
    }

    /// They could not be fetched; how often that was tried by now.
    pub fn remote_files_failed(&self, external_id: &str) -> rusqlite::Result<u64> {
        self.conn.query_row(
            "UPDATE remote_boxes SET files_tries = files_tries + 1 WHERE external_id = ?1
             RETURNING files_tries",
            params![external_id],
            |r| r.get::<_, i64>(0).map(|n| n as u64),
        )
    }

    /// The box is filled: an agent may start in it.
    pub fn remote_set_ready(&self, external_id: &str, now: u64) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE remote_boxes SET ready_at = ?2 WHERE external_id = ?1",
            params![external_id, now as i64],
        )?;
        Ok(())
    }

    /// The box's work is here, but not in the worktree.
    pub fn remote_kept_aside(
        &self,
        external_id: &str,
        now: u64,
        note: &str,
    ) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE remote_boxes SET saved_at = ?2, note = ?3 WHERE external_id = ?1",
            params![external_id, now as i64, note],
        )?;
        Ok(())
    }

    pub fn remote_set_note(&self, external_id: &str, note: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE remote_boxes SET note = ?2 WHERE external_id = ?1",
            params![external_id, note],
        )?;
        Ok(())
    }

    pub fn remote_set_cost(&self, external_id: &str, nanos: u64, now: u64) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE remote_boxes SET cost_nanos = ?2, cost_at = ?3 WHERE external_id = ?1",
            params![external_id, nanos as i64, now as i64],
        )?;
        Ok(())
    }

    /// Ask `orchestra watch` to save the work of a session's box and end it.
    pub fn remote_want_end(&self, session_id: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE remote_boxes SET end_wanted = 1 WHERE session_id = ?1 AND ended_at = 0",
            params![session_id],
        )?;
        Ok(())
    }

    /// The box is gone: ended by orchestra, or lost (its state stays LOST).
    pub fn remote_ended(&self, external_id: &str, now: u64) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE remote_boxes SET ended_at = ?2, end_wanted = 0,
                 state = CASE WHEN state = ?3 THEN state ELSE ?4 END
             WHERE external_id = ?1 AND ended_at = 0",
            params![
                external_id,
                now as i64,
                crate::remote::LOST,
                crate::remote::ENDED
            ],
        )?;
        Ok(())
    }

    /// `PRAGMA user_version`: the schema version this file was written with.
    pub fn user_version(&self) -> rusqlite::Result<i64> {
        self.conn.query_row("PRAGMA user_version", [], |r| r.get(0))
    }

    fn add_column(&self, table: &str, column: &str, kind: &str) -> rusqlite::Result<()> {
        if self.has_column(table, column)? {
            return Ok(());
        }
        let added = self
            .conn
            .execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {kind}"));
        // Another process may have added it at the same moment.
        match self.has_column(table, column)? {
            true => Ok(()),
            false => added,
        }
    }

    /// Add the columns that `remote_boxes`, made by another version, lacks.
    fn add_remote_columns(&self) -> rusqlite::Result<()> {
        let all = format!("SELECT {REMOTE_COLUMNS} FROM remote_boxes");
        if self.conn.prepare(&all).is_ok() {
            return Ok(());
        }
        let new = Connection::open_in_memory()?;
        new.execute_batch(REMOTE_TABLE)?;
        let mut q = new.prepare(
            "SELECT name, type || ' NOT NULL DEFAULT ' ||
                 COALESCE(dflt_value, CASE type WHEN 'TEXT' THEN '''''' ELSE '0' END)
             FROM pragma_table_info('remote_boxes')",
        )?;
        let columns = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        for c in columns.collect::<rusqlite::Result<Vec<(String, String)>>>()? {
            self.add_column("remote_boxes", &c.0, &c.1)?;
        }
        Ok(())
    }

    /// As after a disk error.
    #[cfg(test)]
    pub fn break_remote(&self) {
        self.conn.execute_batch("DROP TABLE remote_boxes").unwrap();
    }

    fn has_column(&self, table: &str, column: &str) -> rusqlite::Result<bool> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name = ?2",
            params![table, column],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }

    pub fn ensure_project(&self, name: &str) -> rusqlite::Result<String> {
        let n = name.trim();
        let n = if n.is_empty() { "default" } else { n };
        // Even an insert that is ignored waits for the write lock.
        let there: bool = self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM projects WHERE name = ?1)",
            params![n],
            |r| r.get(0),
        )?;
        if !there {
            self.conn.execute(
                "INSERT OR IGNORE INTO projects (name, created_at) VALUES (?1, ?2)",
                params![n, session::unix_now() as i64],
            )?;
        }
        Ok(n.to_string())
    }

    /// All projects, with `"default"` always first and the rest alphabetical.
    pub fn list_projects(&self) -> Vec<String> {
        self.try_list_projects()
            .unwrap_or_else(|_| vec!["default".into()])
    }

    /// `list_projects`, failing when SQLite does (see `read_board`).
    pub fn try_list_projects(&self) -> rusqlite::Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT name FROM projects ORDER BY CASE WHEN name = 'default' THEN 0 ELSE 1 END, name ASC",
        )?;
        let rows = collect_rows(stmt.query_map([], |r| r.get::<_, String>(0))?)?;
        Ok(if rows.is_empty() {
            vec!["default".into()]
        } else {
            rows
        })
    }

    /// All tasks, keyed by task id.
    pub fn load_tasks(&self) -> HashMap<String, TaskRecord> {
        self.try_load_tasks().unwrap_or_default()
    }

    /// `load_tasks`, failing when SQLite does (see `read_board`).
    pub fn try_load_tasks(&self) -> rusqlite::Result<HashMap<String, TaskRecord>> {
        let mut stmt = self
            .conn
            .prepare(&format!("SELECT {TASK_COLUMNS} FROM tasks"))?;
        let rows = collect_rows(stmt.query_map([], task_from_row)?)?;
        Ok(rows.into_iter().map(|r| (r.id.clone(), r)).collect())
    }

    /// The task with exactly this id.
    pub fn task(&self, id: &str) -> Option<TaskRecord> {
        self.conn
            .query_row(
                &format!("SELECT {TASK_COLUMNS} FROM tasks WHERE id = ?1"),
                params![id],
                task_from_row,
            )
            .optional()
            .ok()
            .flatten()
    }

    /// Every task whose id starts with `prefix`, oldest first; none when
    /// `prefix` has fewer than 8 characters.
    pub fn find_tasks(&self, prefix: &str) -> Vec<TaskRecord> {
        if prefix.len() < 8 {
            return Vec::new();
        }
        let mut matches: Vec<TaskRecord> = self
            .load_tasks()
            .into_values()
            .filter(|t| t.id.starts_with(prefix))
            .collect();
        matches.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
        matches
    }

    /// Every session's task and role, keyed by session id.
    pub fn load_members(&self) -> HashMap<String, Member> {
        self.try_load_members().unwrap_or_default()
    }

    /// `load_members`, failing when SQLite does (see `read_board`).
    pub fn try_load_members(&self) -> rusqlite::Result<HashMap<String, Member>> {
        let mut stmt = self
            .conn
            .prepare("SELECT session_id, task_id, role, created_at FROM task_sessions")?;
        let rows = collect_rows(stmt.query_map([], member_from_row)?)?;
        Ok(rows
            .into_iter()
            .map(|m| (m.session_id.clone(), m))
            .collect())
    }

    /// The sessions of one task, oldest first; none when they cannot be read.
    pub fn members_of(&self, task_id: &str) -> Vec<Member> {
        self.try_members_of(task_id).unwrap_or_default()
    }

    /// `members_of`, or why they cannot be read.
    pub fn try_members_of(&self, task_id: &str) -> rusqlite::Result<Vec<Member>> {
        let mut stmt = self.conn.prepare(
            "SELECT session_id, task_id, role, created_at FROM task_sessions
             WHERE task_id = ?1 ORDER BY created_at ASC, session_id ASC",
        )?;
        let rows = stmt.query_map(params![task_id], member_from_row)?;
        rows.collect()
    }

    /// The sub-tasks of a task, oldest first.
    pub fn subtasks_of(&self, task_id: &str) -> Vec<TaskRecord> {
        let Ok(mut stmt) = self.conn.prepare(&format!(
            "SELECT {TASK_COLUMNS} FROM tasks WHERE parent_id = ?1 ORDER BY created_at ASC, id ASC"
        )) else {
            return Vec::new();
        };
        stmt.query_map(params![task_id], task_from_row)
            .and_then(collect_rows)
            .unwrap_or_default()
    }

    /// Session id of the task's orchestrator.
    pub fn orchestrator_of(&self, task_id: &str) -> Option<String> {
        self.conn
            .query_row(
                "SELECT session_id FROM task_sessions WHERE task_id = ?1 AND role = 'orchestrator'",
                params![task_id],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten()
    }

    /// The task a session belongs to, and its role in it.
    pub fn task_for_session(&self, session_id: &str) -> Option<(TaskRecord, Role)> {
        let m = self
            .conn
            .query_row(
                "SELECT session_id, task_id, role, created_at FROM task_sessions WHERE session_id = ?1",
                params![session_id],
                member_from_row,
            )
            .optional()
            .ok()
            .flatten()?;
        Some((self.task(&m.task_id)?, m.role))
    }

    /// Add a session to a task. A second orchestrator is refused by the
    /// `one_orchestrator_per_task` index.
    pub fn add_member(
        &mut self,
        task_id: &str,
        session_id: &str,
        role: Role,
    ) -> rusqlite::Result<()> {
        let now = session::unix_now() as i64;
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO task_sessions (session_id, task_id, role, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![session_id, task_id, role.as_str(), now],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO session_log (session_id, task_id, role, added_at) VALUES (?1, ?2, ?3, ?4)",
            params![session_id, task_id, role.as_str(), now],
        )?;
        tx.commit()
    }

    /// Undo `add_member` for a session that never started: unlike
    /// `remove_member`, it leaves no trace in `session_log`.
    pub fn forget_member(&mut self, session_id: &str) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "DELETE FROM task_sessions WHERE session_id = ?1",
            params![session_id],
        )?;
        tx.execute(
            "DELETE FROM session_log WHERE session_id = ?1",
            params![session_id],
        )?;
        tx.commit()
    }

    /// Take a session out of its task. `session_log` still lists it.
    pub fn remove_member(&self, session_id: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "DELETE FROM task_sessions WHERE session_id = ?1",
            params![session_id],
        )?;
        Ok(())
    }

    /// Create a task with a new id, its orchestrator and its first phase
    /// transition, in one transaction.
    pub fn create_task(
        &mut self,
        orchestrator_session: &str,
        project: &str,
        kind: IngestKind,
        phase: &str,
        model: Option<&str>,
    ) -> rusqlite::Result<TaskRecord> {
        let proj = self.ensure_project(project)?;
        let now = session::unix_now() as i64;
        let id = uuid::Uuid::now_v7().to_string();
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO tasks (id, project, kind, phase, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
            params![id, proj, kind.as_str(), phase, now],
        )?;
        tx.execute(
            "INSERT INTO task_sessions (session_id, task_id, role, created_at) VALUES (?1, ?2, 'orchestrator', ?3)",
            params![orchestrator_session, id, now],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO session_log (session_id, task_id, role, added_at) VALUES (?1, ?2, 'orchestrator', ?3)",
            params![orchestrator_session, id, now],
        )?;
        tx.execute(
            "INSERT INTO phase_transitions (task_id, from_phase, to_phase, model, created_at)
             VALUES (?1, NULL, ?2, ?3, ?4)",
            params![id, phase, model, now],
        )?;
        // A new task starts in its project's default mode.
        let default: Option<String> = tx
            .query_row(
                "SELECT mode FROM project_modes WHERE project = ?1",
                params![proj],
                |r| r.get(0),
            )
            .ok();
        if default.as_deref().and_then(Mode::parse) == Some(Mode::Autopilot) {
            tx.execute(
                "INSERT OR REPLACE INTO task_modes (task_id, mode, said, set_at) VALUES (?1, 'autopilot', ?2, ?3)",
                params![id, format!("{proj}'s default mode"), now],
            )?;
        }
        tx.commit()?;
        Ok(TaskRecord {
            id,
            project: proj,
            kind,
            phase: phase.to_string(),
            created_at: now as u64,
            updated_at: now as u64,
            parent_id: None,
            spawned_from: None,
        })
    }

    /// Turn the worker `session_id` of `parent` into the orchestrator of a new
    /// sub-task in `phase`, in one transaction. The sub-task gets the parent's
    /// project, kind, mode and model. `model` is the label of what it runs on.
    pub fn promote_member(
        &mut self,
        session_id: &str,
        parent: &TaskRecord,
        phase: &str,
        model: Option<&str>,
    ) -> rusqlite::Result<TaskRecord> {
        let id = uuid::Uuid::now_v7().to_string();
        let now = session::unix_now() as i64;
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO tasks (id, project, kind, phase, created_at, updated_at, parent_id, spawned_from)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6,
                     (SELECT session_id FROM task_sessions WHERE task_id = ?6 AND role = 'orchestrator'))",
            params![id, parent.project, parent.kind.as_str(), phase, now, parent.id],
        )?;
        let changed = tx.execute(
            "UPDATE task_sessions SET task_id = ?1, role = 'orchestrator', created_at = ?2
             WHERE session_id = ?3 AND task_id = ?4 AND role != 'orchestrator'",
            params![id, now, session_id, parent.id],
        )?;
        if changed == 0 {
            // Not a worker of `parent`: the dropped transaction undoes the insert.
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        tx.execute(
            "INSERT OR REPLACE INTO session_log (session_id, task_id, role, added_at)
             VALUES (?1, ?2, 'orchestrator', ?3)",
            params![session_id, id, now],
        )?;
        tx.execute(
            "INSERT INTO phase_transitions (task_id, from_phase, to_phase, model, created_at)
             VALUES (?1, NULL, ?2, ?3, ?4)",
            params![id, phase, model, now],
        )?;
        tx.execute(
            "INSERT INTO task_modes (task_id, mode, said, set_at)
             SELECT ?1, mode, said, ?2 FROM task_modes WHERE task_id = ?3",
            params![id, now, parent.id],
        )?;
        tx.execute(
            "INSERT INTO task_models (task_id, spec, set_at)
             SELECT ?1, spec, ?2 FROM task_models WHERE task_id = ?3",
            params![id, now, parent.id],
        )?;
        tx.commit()?;
        self.task(&id).ok_or(rusqlite::Error::QueryReturnedNoRows)
    }

    /// Remove the sub-task `task_id` that `promote_member` made, for a worker
    /// deleted meanwhile. Its log entry goes back to `parent_id`, which then
    /// lists it as after any other delete.
    pub fn undo_promote_member(
        &mut self,
        task_id: &str,
        parent_id: &str,
        role: Role,
    ) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE session_log SET task_id = ?1, role = ?2 WHERE task_id = ?3",
            params![parent_id, role.as_str(), task_id],
        )?;
        tx.execute("DELETE FROM tasks WHERE id = ?1", params![task_id])?;
        tx.commit()
    }

    /// Transition a task to `to_phase` atomically, appending to `phase_transitions`.
    pub fn move_phase(
        &mut self,
        task_id: &str,
        from_phase: &str,
        to_phase: &str,
        model: Option<&str>,
    ) -> rusqlite::Result<()> {
        let now = session::unix_now() as i64;
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE tasks SET phase = ?1, updated_at = ?2 WHERE id = ?3",
            params![to_phase, now, task_id],
        )?;
        tx.execute(
            "INSERT INTO phase_transitions (task_id, from_phase, to_phase, model, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![task_id, from_phase, to_phase, model, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Delete project `name`: move its finished tasks (in the last phase) to
    /// `default`, then drop its lead row, mode and project row, in one
    /// transaction. Its own models go with it (`ON DELETE CASCADE`).
    /// Refuses `default` and a project with open tasks. Returns the number of
    /// tasks moved.
    pub fn delete_project(&mut self, name: &str) -> Result<usize, String> {
        if name == "default" {
            return Err("the default project cannot be deleted".into());
        }
        let last = self
            .phases()
            .all()
            .last()
            .map(|p| p.key.clone())
            .unwrap_or_default();
        let db_err = |e: rusqlite::Error| format!("project DB write failed: {e}");
        let tx = self.conn.transaction().map_err(db_err)?;
        let exists: bool = tx
            .query_row(
                "SELECT 1 FROM projects WHERE name = ?1",
                params![name],
                |_| Ok(()),
            )
            .is_ok();
        if !exists {
            return Err(format!("no project named {name}"));
        }
        let open: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM tasks WHERE project = ?1 AND phase != ?2",
                params![name, last],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        if open > 0 {
            return Err(format!("project {name} has {open} open task(s); finish or move them first (ctrl+p on the card)"));
        }
        let now = session::unix_now() as i64;
        tx.execute(
            "INSERT OR IGNORE INTO projects (name, created_at) VALUES ('default', ?1)",
            params![now],
        )
        .map_err(db_err)?;
        let moved = tx
            .execute(
                "UPDATE tasks SET project = 'default', updated_at = ?2 WHERE project = ?1",
                params![name, now],
            )
            .map_err(db_err)?;
        tx.execute(
            "DELETE FROM project_leads WHERE project = ?1",
            params![name],
        )
        .map_err(db_err)?;
        tx.execute(
            "DELETE FROM project_modes WHERE project = ?1",
            params![name],
        )
        .map_err(db_err)?;
        tx.execute("DELETE FROM projects WHERE name = ?1", params![name])
            .map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        Ok(moved)
    }

    /// Rename project `old` to `new` in one transaction: its tasks, lead
    /// row, default mode, models and project row. When `new` exists this is refused,
    /// unless `merge`: then `new` keeps its tasks and gets `old`'s, and
    /// `old`'s lead row, mode and models replace its own where `old` has them.
    /// `move_session` runs before the commit; its error undoes everything.
    /// Returns the number of tasks that changed project.
    pub fn rename_project(
        &mut self,
        old: &str,
        new: &str,
        merge: bool,
        move_session: impl FnOnce() -> Result<(), String>,
    ) -> Result<usize, String> {
        if old == "default" || new == "default" {
            return Err("the default project cannot be renamed or replaced".into());
        }
        let db_err = |e: rusqlite::Error| format!("project DB write failed: {e}");
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let exists = |name: &str| -> Result<bool, String> {
            tx.query_row(
                "SELECT COUNT(*) FROM projects WHERE name = ?1",
                params![name],
                |r| r.get::<_, i64>(0),
            )
            .map(|n| n > 0)
            .map_err(db_err)
        };
        if !exists(old)? {
            return Err(format!("no project named {old}"));
        }
        if exists(new)? && !merge {
            return Err(format!("project {new} already exists; to move {old}'s tasks and orchestrator into it, run: orchestra project rename \"{old}\" \"{new}\" --merge"));
        }
        tx.execute(
            "INSERT OR IGNORE INTO projects (name, created_at)
             SELECT ?2, created_at FROM projects WHERE name = ?1",
            params![old, new],
        )
        .map_err(db_err)?;
        let moved = tx
            .execute(
                "UPDATE tasks SET project = ?2 WHERE project = ?1",
                params![old, new],
            )
            .map_err(db_err)?;
        for table in ["project_leads", "project_modes", "project_phase_models"] {
            // OR REPLACE: on a merge, `old`'s row replaces `new`'s.
            tx.execute(
                &format!("UPDATE OR REPLACE {table} SET project = ?2 WHERE project = ?1"),
                params![old, new],
            )
            .map_err(db_err)?;
        }
        tx.execute("DELETE FROM projects WHERE name = ?1", params![old])
            .map_err(db_err)?;
        move_session()?;
        tx.commit().map_err(db_err)?;
        Ok(moved)
    }

    /// Claim request `id` to start a task (see `task_requests`).
    pub fn claim_task_request(&self, id: &str) -> rusqlite::Result<TaskRequest> {
        let (me, now) = (session::this_process(), session::unix_now());
        self.conn.execute(
            "DELETE FROM task_requests WHERE at < ?1",
            params![now.saturating_sub(KEEP_REQUEST_DAYS * 24 * 3600) as i64],
        )?;
        let added = self.conn.execute(
            "INSERT OR IGNORE INTO task_requests (id, owner, at) VALUES (?1, ?2, ?3)",
            params![id, me, now as i64],
        )?;
        if added > 0 {
            return Ok(TaskRequest::New);
        }
        let row: Option<(String, String)> = self
            .conn
            .query_row(
                "SELECT owner, session_id FROM task_requests WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((owner, session_id)) = row else {
            // It failed just now; the page may send it again.
            return Ok(TaskRequest::Starting);
        };
        if !session_id.is_empty() {
            return Ok(TaskRequest::Started(session_id));
        }
        let alive = owner
            .split_once(' ')
            .is_some_and(|(pid, start)| pid.parse().is_ok_and(|p| session::pid_alive(p, start)));
        // The server that started it is gone: one caller takes over.
        let taken = !alive
            && self.conn.execute(
                "UPDATE task_requests SET owner = ?3 WHERE id = ?1 AND owner = ?2 AND session_id = ''",
                params![id, owner, me],
            )? > 0;
        Ok(if taken {
            TaskRequest::New
        } else {
            TaskRequest::Starting
        })
    }

    /// Record how a claimed request ended: the new session, or None when it
    /// failed and may be sent again.
    pub fn end_task_request(&self, id: &str, session_id: Option<&str>) -> rusqlite::Result<()> {
        match session_id {
            Some(s) => self.conn.execute(
                "UPDATE task_requests SET session_id = ?2 WHERE id = ?1",
                params![id, s],
            )?,
            None => self
                .conn
                .execute("DELETE FROM task_requests WHERE id = ?1", params![id])?,
        };
        Ok(())
    }

    /// Move a task to another project (creating the project if needed).
    pub fn move_project(&self, task_id: &str, project: &str) -> rusqlite::Result<String> {
        let proj = self.ensure_project(project)?;
        let now = session::unix_now() as i64;
        self.conn.execute(
            "UPDATE tasks SET project = ?1, updated_at = ?2 WHERE id = ?3",
            params![proj, now, task_id],
        )?;
        Ok(proj)
    }

    /// Record where a task came from: its parent task (sub-tasks only) and
    /// the session it was spawned from.
    pub fn set_lineage(
        &self,
        task_id: &str,
        parent_id: Option<&str>,
        spawned_from: Option<&str>,
    ) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE tasks SET parent_id = ?1, spawned_from = ?2 WHERE id = ?3",
            params![parent_id, spawned_from, task_id],
        )?;
        Ok(())
    }

    /// Whether `task_id` is a sub-task of `ancestor`, directly or further down.
    pub fn is_ancestor(&self, ancestor: &str, task_id: &str) -> bool {
        // UNION drops repeated rows, so a loop in the lineage ends.
        self.conn
            .query_row(
                "WITH RECURSIVE up(id) AS (
                     SELECT parent_id FROM tasks WHERE id = ?2
                     UNION
                     SELECT t.parent_id FROM tasks t JOIN up ON t.id = up.id
                 )
                 SELECT EXISTS (SELECT 1 FROM up WHERE id = ?1)",
                params![ancestor, task_id],
                |r| r.get(0),
            )
            .unwrap_or(false)
    }

    /// Delete a task with its members and transitions.
    pub fn delete_task(&self, task_id: &str) -> rusqlite::Result<()> {
        self.conn
            .execute("DELETE FROM tasks WHERE id = ?1", params![task_id])?;
        Ok(())
    }

    /// The project's model for the phase `key`, else `phases.model`.
    pub fn phase_target(&self, project: &str, key: &str) -> Option<Target> {
        let spec: Option<String> = self
            .conn
            .query_row(
                "SELECT COALESCE(
                     (SELECT spec FROM project_phase_models WHERE project = ?1 AND phase = ?2),
                     (SELECT model FROM phases WHERE key = ?2))",
                params![project, key],
                |r| r.get(0),
            )
            .ok()?;
        Target::parse(&spec?)
    }

    pub fn set_phase_target(&self, key: &str, target: &Target) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE phases SET model = ?1 WHERE key = ?2",
            params![target_spec(target), key],
        )?;
        Ok(())
    }

    /// Set `project`'s own model for `phase`; None = the phase's again.
    pub fn set_project_model(
        &self,
        project: &str,
        phase: &str,
        target: Option<&Target>,
    ) -> rusqlite::Result<()> {
        match target {
            Some(t) => self.conn.execute(
                "INSERT OR REPLACE INTO project_phase_models (project, phase, spec, set_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![project, phase, target_spec(t), session::unix_now() as i64],
            )?,
            None => self.conn.execute(
                "DELETE FROM project_phase_models WHERE project = ?1 AND phase = ?2",
                params![project, phase],
            )?,
        };
        Ok(())
    }

    /// Every project's own models; empty when they cannot be read.
    pub fn project_models(&self) -> ProjectModels {
        self.try_project_models().unwrap_or_default()
    }

    /// `project_models`, failing when SQLite does (see `read_board`).
    pub fn try_project_models(&self) -> rusqlite::Result<ProjectModels> {
        let mut stmt = self
            .conn
            .prepare("SELECT project, phase, spec FROM project_phase_models")?;
        let rows = collect_rows(stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?)?;
        let mut out = ProjectModels::new();
        for (project, phase, spec) in rows {
            if let Some(t) = Target::parse(&spec) {
                out.entry(project).or_default().insert(phase, t);
            }
        }
        Ok(out)
    }

    /// The Kanban phases in order; the seed when the table is empty.
    pub fn phases(&self) -> Phases {
        self.try_phases()
            .unwrap_or_else(|_| Phases::new(Vec::new()))
    }

    /// `phases`, failing when SQLite does (see `read_board`).
    pub fn try_phases(&self) -> rusqlite::Result<Phases> {
        let mut stmt = self.conn.prepare(
            "SELECT key, label, approval, worker, intake, hint, aliases, model, hidden FROM phases ORDER BY position, key",
        )?;
        let rows = collect_rows(stmt.query_map([], phase_from_row)?)?;
        Ok(Phases::new(rows))
    }

    /// Add a phase at position `index` (0-based).
    pub fn insert_phase(&self, p: &Phase, index: usize) -> rusqlite::Result<()> {
        let mut keys: Vec<String> = self.phases().all().iter().map(|q| q.key.clone()).collect();
        self.conn.execute(
            "INSERT INTO phases (key, label, position, approval, worker, intake, hint, aliases, model, hidden)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                p.key,
                p.label,
                keys.len() as i64,
                p.approval.map(ApprovalPoint::as_str).unwrap_or(""),
                p.worker.map(Role::as_str).unwrap_or(""),
                p.intake.iter().map(|k| k.as_str()).collect::<Vec<_>>().join(","),
                p.hint,
                p.aliases.join(","),
                p.model.as_ref().map(target_spec),
                p.hidden as i64,
            ],
        )?;
        keys.insert(index.min(keys.len()), p.key.clone());
        self.save_phase_order(&keys)
    }

    /// Write every attribute of `p` except its key and position.
    pub fn update_phase(&self, p: &Phase) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE phases SET label = ?2, approval = ?3, worker = ?4, intake = ?5, hint = ?6, aliases = ?7, model = ?8,
                 hidden = ?9
             WHERE key = ?1",
            params![
                p.key,
                p.label,
                p.approval.map(ApprovalPoint::as_str).unwrap_or(""),
                p.worker.map(Role::as_str).unwrap_or(""),
                p.intake.iter().map(|k| k.as_str()).collect::<Vec<_>>().join(","),
                p.hint,
                p.aliases.join(","),
                p.model.as_ref().map(target_spec),
                p.hidden as i64,
            ],
        )?;
        Ok(())
    }

    /// Set each phase's position to its index in `keys`.
    pub fn save_phase_order(&self, keys: &[String]) -> rusqlite::Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        for (i, k) in keys.iter().enumerate() {
            tx.execute(
                "UPDATE phases SET position = ?1 WHERE key = ?2",
                params![i as i64, k],
            )?;
        }
        tx.commit()
    }

    /// Delete a phase that no task is in. The last phase stays. The models
    /// projects have for it go with it (`ON DELETE CASCADE`).
    pub fn delete_phase(&self, key: &str) -> Result<(), String> {
        let n = self.phase_task_counts().get(key).copied().unwrap_or(0);
        if n > 0 {
            return Err(format!(
                "phase {key} has {n} task(s); move them to another phase first"
            ));
        }
        let total: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM phases", [], |r| r.get(0))
            .map_err(|e| format!("phase DB read failed: {e}"))?;
        if total <= 1 {
            return Err("cannot delete the last phase".into());
        }
        self.conn
            .execute("DELETE FROM phases WHERE key = ?1", params![key])
            .map_err(|e| format!("phase DB write failed: {e}"))?;
        Ok(())
    }

    /// Number of tasks in each phase, by key.
    pub fn phase_task_counts(&self) -> HashMap<String, usize> {
        let Ok(mut stmt) = self
            .conn
            .prepare("SELECT phase, COUNT(*) FROM tasks GROUP BY phase")
        else {
            return HashMap::new();
        };
        stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize))
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
    }

    /// The doc_waits row of a task's document (docwatch.rs).
    pub fn doc_wait(&self, task_id: &str, doc: &str) -> Option<Wait> {
        self.conn
            .query_row(
                "SELECT line, role, state, at FROM doc_waits WHERE task_id = ?1 AND doc = ?2",
                params![task_id, doc],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                },
            )
            .ok()
            .and_then(|(line, role, state, at)| {
                Some(Wait {
                    line,
                    role: Role::parse(&role)?,
                    state: WaitState::parse(&state)?,
                    at: at as u64,
                })
            })
    }

    pub fn set_doc_wait(&self, task_id: &str, doc: &str, w: &Wait) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO doc_waits (task_id, doc, line, role, state, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![task_id, doc, w.line, w.role.as_str(), w.state.as_str(), w.at as i64],
        )?;
        Ok(())
    }

    pub fn clear_doc_wait(&self, task_id: &str, doc: &str) {
        let _ = self.conn.execute(
            "DELETE FROM doc_waits WHERE task_id = ?1 AND doc = ?2",
            params![task_id, doc],
        );
    }

    /// The task's row in install_waits (install_wait.rs).
    pub fn install_wait(&self, task_id: &str) -> Option<InstallWait> {
        let mut found = self.install_waits_where("task_id = ?1", task_id);
        found.pop().map(|(_, w)| w)
    }

    /// The tasks whose row has `state`; empty on an error.
    pub fn install_waits(&self, state: InstallState) -> Vec<(String, InstallWait)> {
        self.install_waits_where("state = ?1", state.as_str())
    }

    fn install_waits_where(&self, filter: &str, value: &str) -> Vec<(String, InstallWait)> {
        let Ok(mut stmt) = self.conn.prepare(&format!(
            "SELECT task_id, url, merge_commit, merged_at, state, tries, at FROM install_waits
             WHERE {filter} ORDER BY task_id"
        )) else {
            return Vec::new();
        };
        let rows = stmt.query_map(params![value], |r| {
            let state = InstallState::parse(&r.get::<_, String>(4)?);
            let wait = state.map(|state| {
                Ok::<_, rusqlite::Error>(InstallWait {
                    url: r.get(1)?,
                    commit: r.get(2)?,
                    merged_at: r.get(3)?,
                    state,
                    tries: r.get(5)?,
                    at: r.get::<_, i64>(6)? as u64,
                })
            });
            Ok((r.get::<_, String>(0)?, wait.transpose()?))
        });
        rows.into_iter()
            .flatten()
            .flatten()
            .filter_map(|(id, w)| Some((id, w?)))
            .collect()
    }

    pub fn set_install_wait(&self, task_id: &str, w: &InstallWait) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO install_waits (task_id, url, merge_commit, merged_at, state, tries, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![task_id, w.url, w.commit, w.merged_at, w.state.as_str(), w.tries, w.at as i64],
        )?;
        Ok(())
    }

    /// Record the session a brief was handed to, in place of an earlier one
    /// of the same role.
    pub fn set_worker_brief(&self, task_id: &str, b: &WorkerBrief) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO worker_briefs (task_id, path, role, session_id) VALUES (?1, ?2, ?3, ?4)",
            params![task_id, b.path, b.role.as_str(), b.session_id],
        )?;
        Ok(())
    }

    /// The briefs handed to workers of a task; empty on an error.
    pub fn worker_briefs(&self, task_id: &str) -> Vec<WorkerBrief> {
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT path, role, session_id FROM worker_briefs WHERE task_id = ?1 ORDER BY path, role",
        ) else {
            return Vec::new();
        };
        let rows = stmt.query_map(params![task_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        });
        rows.into_iter()
            .flatten()
            .flatten()
            .filter_map(|(path, role, session_id)| {
                Some(WorkerBrief {
                    path,
                    role: Role::parse(&role)?,
                    session_id,
                })
            })
            .collect()
    }

    /// Stuck documents by task id: (doc key, role waited on).
    pub fn stuck_docs(&self) -> HashMap<String, Vec<(String, Role)>> {
        let mut out: HashMap<String, Vec<(String, Role)>> = HashMap::new();
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT task_id, doc, role FROM doc_waits WHERE state = 'stuck' ORDER BY task_id, doc",
        ) else {
            return out;
        };
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        });
        for (task, doc, role) in rows.into_iter().flatten().flatten() {
            if let Some(role) = Role::parse(&role) {
                out.entry(task).or_default().push((doc, role));
            }
        }
        out
    }

    /// Take or renew the single watcher's lease (watch.rs). True when `pid`
    /// holds it: it held it already, or the holder's beat is over 30 s old.
    pub fn take_watcher_lease(&self, pid: u32, now: u64) -> rusqlite::Result<bool> {
        self.conn
            .execute(
                "INSERT INTO watcher_lease (id, pid, beat) VALUES (1, ?1, ?2) \
                 ON CONFLICT(id) DO UPDATE SET pid = excluded.pid, beat = excluded.beat \
                 WHERE watcher_lease.pid = excluded.pid OR watcher_lease.beat < ?2 - 30",
                params![pid as i64, now as i64],
            )
            .map(|n| n == 1)
    }

    /// Every task set to autopilot.
    pub fn try_autopilot_tasks(&self) -> rusqlite::Result<std::collections::HashSet<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT task_id FROM task_modes WHERE mode = 'autopilot'")?;
        let rows = collect_rows(stmt.query_map([], |r| r.get::<_, String>(0))?)?;
        Ok(rows.into_iter().collect())
    }

    /// A task's mode; Loop when it was never set.
    pub fn task_mode(&self, task_id: &str) -> ModeRow {
        self.conn
            .query_row(
                "SELECT mode, said, set_at FROM task_modes WHERE task_id = ?1",
                params![task_id],
                |r| {
                    let m: String = r.get(0)?;
                    Ok(ModeRow {
                        mode: Mode::parse(&m).unwrap_or_default(),
                        said: r.get(1)?,
                        set_at: r.get::<_, i64>(2)? as u64,
                    })
                },
            )
            .unwrap_or(ModeRow {
                mode: Mode::Loop,
                said: String::new(),
                set_at: 0,
            })
    }

    /// Make every write to task_modes fail, to test the error path.
    #[cfg(test)]
    pub fn break_task_modes_for_test(&self) {
        self.conn.execute_batch("DROP TABLE task_modes").unwrap();
    }

    pub fn set_task_mode(&self, task_id: &str, mode: Mode, said: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO task_modes (task_id, mode, said, set_at) VALUES (?1, ?2, ?3, ?4)",
            params![task_id, mode.as_str(), said, session::unix_now() as i64],
        )?;
        Ok(())
    }

    /// The model of the whole task, if it has one of its own.
    pub fn task_target(&self, task_id: &str) -> Option<Target> {
        let spec: String = self
            .conn
            .query_row(
                "SELECT spec FROM task_models WHERE task_id = ?1",
                params![task_id],
                |r| r.get(0),
            )
            .ok()?;
        Target::parse(&spec)
    }

    /// Set the model of the whole task; None = each phase's model again.
    pub fn set_task_target(&self, task_id: &str, target: Option<&Target>) -> rusqlite::Result<()> {
        match target {
            Some(t) => self.conn.execute(
                "INSERT OR REPLACE INTO task_models (task_id, spec, set_at) VALUES (?1, ?2, ?3)",
                params![task_id, target_spec(t), session::unix_now() as i64],
            )?,
            None => self.conn.execute(
                "DELETE FROM task_models WHERE task_id = ?1",
                params![task_id],
            )?,
        };
        Ok(())
    }

    /// Every task with a model of its own.
    pub fn try_task_targets(&self) -> rusqlite::Result<HashMap<String, Target>> {
        let mut stmt = self.conn.prepare("SELECT task_id, spec FROM task_models")?;
        let rows = collect_rows(
            stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?,
        )?;
        Ok(rows
            .into_iter()
            .filter_map(|(id, spec)| Some((id, Target::parse(&spec)?)))
            .collect())
    }

    /// The mode new tasks in `project` start in.
    pub fn project_mode(&self, project: &str) -> Mode {
        self.conn
            .query_row(
                "SELECT mode FROM project_modes WHERE project = ?1",
                params![project],
                |r| r.get::<_, String>(0),
            )
            .ok()
            .and_then(|m| Mode::parse(&m))
            .unwrap_or_default()
    }

    pub fn set_project_mode(&self, project: &str, mode: Mode) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO project_modes (project, mode, set_at) VALUES (?1, ?2, ?3)",
            params![project, mode.as_str(), session::unix_now() as i64],
        )?;
        Ok(())
    }

    /// How many of `project`'s most recent plan approvals in a row Rohan
    /// gave on a task in the loop with no feedback recorded on it: plans
    /// he approved as they were. Used to suggest autopilot as the default.
    pub fn unchanged_plan_streak(&self, project: &str) -> usize {
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT a.task_id,
                    (SELECT COUNT(*) FROM feedback f WHERE f.task_id = a.task_id)
             FROM approvals a JOIN tasks t ON t.id = a.task_id
             WHERE t.project = ?1 AND a.point = 'plan' AND a.said NOT LIKE 'autopilot%'
             ORDER BY a.created_at DESC, a.id DESC",
        ) else {
            return 0;
        };
        let rows: Vec<(String, i64)> = stmt
            .query_map(params![project], |r| Ok((r.get(0)?, r.get(1)?)))
            .map(|it| it.flatten().collect())
            .unwrap_or_default();
        let mut seen = std::collections::HashSet::new();
        rows.into_iter()
            .filter(|(t, _)| seen.insert(t.clone()))
            .take_while(|(_, fb)| *fb == 0)
            .count()
    }

    /// Record Rohan's approval at `point`. `used` marks it consumed at once
    /// (a move Rohan made himself).
    pub fn record_approval(
        &self,
        task_id: &str,
        point: &str,
        said: &str,
        used: bool,
    ) -> rusqlite::Result<i64> {
        let now = session::unix_now() as i64;
        self.conn.execute(
            "INSERT INTO approvals (task_id, point, said, created_at, used_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![task_id, point, said, now, used.then_some(now)],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Record a message Rohan sent to the task and return its id; an empty
    /// one is ignored. `outbox_id`: the outbox row that carries it, or empty.
    pub fn add_rohan_message(
        &self,
        task_id: &str,
        text: &str,
        via: &str,
        outbox_id: &str,
    ) -> rusqlite::Result<Option<i64>> {
        if text.trim().is_empty() {
            return Ok(None);
        }
        self.conn.execute(
            "INSERT INTO rohan_messages (task_id, text, via, created_at, outbox_id)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![task_id, text, via, session::unix_now() as i64, outbox_id],
        )?;
        Ok(Some(self.conn.last_insert_rowid()))
    }

    /// Forget a message that did not reach the task.
    pub fn remove_rohan_message(&self, id: i64) -> rusqlite::Result<()> {
        self.conn
            .execute("DELETE FROM rohan_messages WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// Rohan's messages to the task that were not used for `point` yet,
    /// newest first. One sent through the outbox counts only while it is
    /// being sent or once it is delivered, not when it failed or he took it
    /// back. `outbox_done` forgets delivered ids after 7 days, so a chat
    /// message can be quoted for 7 days.
    pub fn rohan_messages(&self, task_id: &str, point: &str) -> Vec<RohanMessage> {
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT id, text, via, used_for, created_at FROM rohan_messages WHERE task_id = ?1
             AND (outbox_id = ''
                  OR outbox_id IN (SELECT id FROM outbox_done)
                  OR outbox_id IN (SELECT id FROM outbox WHERE state = 'sending'))
             ORDER BY id DESC",
        ) else {
            return Vec::new();
        };
        let rows = stmt.query_map(params![task_id], |r| {
            let m = RohanMessage {
                id: r.get(0)?,
                text: r.get(1)?,
                via: r.get(2)?,
                at: r.get::<_, i64>(4)? as u64,
            };
            Ok((m, r.get::<_, String>(3)?))
        });
        rows.map(|rows| {
            rows.flatten()
                .filter(|(_, used)| !used.split_whitespace().any(|p| p == point))
                .map(|(m, _)| m)
                .collect()
        })
        .unwrap_or_default()
    }

    /// Mark a message as used for the approval at `point`.
    pub fn use_rohan_message(&self, id: i64, point: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE rohan_messages SET used_for = TRIM(used_for || ' ' || ?2) WHERE id = ?1",
            params![id, point],
        )?;
        Ok(())
    }

    fn approvals_where(&self, sql_tail: &str, p: &[&dyn rusqlite::ToSql]) -> Vec<Approval> {
        let sql = format!(
            "SELECT id, task_id, point, said, created_at, used_at FROM approvals {sql_tail}"
        );
        let Ok(mut stmt) = self.conn.prepare(&sql) else {
            return Vec::new();
        };
        stmt.query_map(p, |r| {
            Ok(Approval {
                id: r.get(0)?,
                task_id: r.get(1)?,
                point: r.get(2)?,
                said: r.get(3)?,
                created_at: r.get::<_, i64>(4)? as u64,
                used_at: r.get::<_, Option<i64>>(5)?.map(|t| t as u64),
            })
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
    }

    /// The newest approval at `point` that no move has used yet.
    pub fn unused_approval(&self, task_id: &str, point: &str) -> Option<Approval> {
        self.approvals_where(
            "WHERE task_id = ?1 AND point = ?2 AND used_at IS NULL ORDER BY id DESC LIMIT 1",
            &[&task_id, &point],
        )
        .pop()
    }

    /// Mark an approval as used by a move.
    pub fn use_approval(&self, id: i64) -> rusqlite::Result<()> {
        let now = session::unix_now() as i64;
        self.conn.execute(
            "UPDATE approvals SET used_at = ?1 WHERE id = ?2",
            params![now, id],
        )?;
        Ok(())
    }

    /// The newest approval time per (task id, point), used or not.
    pub fn last_approvals(&self) -> std::collections::HashMap<(String, String), u64> {
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT task_id, point, MAX(created_at) FROM approvals GROUP BY task_id, point",
        ) else {
            return Default::default();
        };
        stmt.query_map([], |r| {
            Ok(((r.get(0)?, r.get(1)?), r.get::<_, i64>(2)? as u64))
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
    }

    /// A task's approvals, oldest first.
    pub fn approvals_for(&self, task_id: &str) -> Vec<Approval> {
        self.approvals_where("WHERE task_id = ?1 ORDER BY id ASC", &[&task_id])
    }

    /// Record that Rohan accepted `item` of the document `doc`.
    pub fn record_acceptance(
        &self,
        task_id: &str,
        doc: &str,
        item: &str,
        detail: &str,
        said: &str,
    ) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT INTO acceptances (task_id, doc, item, detail, said, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![task_id, doc, item, detail, said, session::unix_now() as i64],
        )?;
        Ok(())
    }

    /// What Rohan accepted in a task, oldest first.
    pub fn acceptances_for(&self, task_id: &str) -> Vec<Acceptance> {
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT doc, item, detail, said, created_at FROM acceptances
             WHERE task_id = ?1 ORDER BY id ASC",
        ) else {
            return Vec::new();
        };
        stmt.query_map(params![task_id], |r| {
            Ok(Acceptance {
                doc: r.get(0)?,
                item: r.get(1)?,
                detail: r.get(2)?,
                said: r.get(3)?,
                created_at: r.get::<_, i64>(4)? as u64,
            })
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
    }

    /// Change when Rohan sent the message `id`.
    #[cfg(test)]
    pub fn date_rohan_message(&self, id: i64, at: u64) {
        self.conn
            .execute(
                "UPDATE rohan_messages SET created_at = ?2 WHERE id = ?1",
                params![id, at as i64],
            )
            .unwrap();
    }

    /// Record feedback. Kept when the task is deleted.
    pub fn add_feedback(
        &self,
        task_id: &str,
        phase: &str,
        role: &str,
        kind: &str,
        said: &str,
        proposal: &str,
    ) -> rusqlite::Result<i64> {
        let now = session::unix_now() as i64;
        self.conn.execute(
            "INSERT INTO feedback (task_id, phase, role, kind, said, proposal, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![task_id, phase, role, kind, said, proposal, now],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Feedback across all tasks, newest first, optionally for one phase.
    pub fn recent_feedback(&self, phase: Option<&str>, limit: usize) -> Vec<Feedback> {
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT id, task_id, phase, role, kind, said, proposal, created_at FROM feedback
             WHERE ?1 IS NULL OR phase = ?1 ORDER BY id DESC LIMIT ?2",
        ) else {
            return Vec::new();
        };
        stmt.query_map(params![phase, limit as i64], |r| {
            Ok(Feedback {
                id: r.get(0)?,
                task_id: r.get(1)?,
                phase: r.get(2)?,
                role: r.get(3)?,
                kind: r.get(4)?,
                said: r.get(5)?,
                proposal: r.get(6)?,
                created_at: r.get::<_, i64>(7)? as u64,
            })
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
    }

    /// Remember where a session's transcript is, before its state is removed.
    pub fn set_transcript(&self, session_id: &str, path: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE session_log SET transcript = ?1 WHERE session_id = ?2",
            params![path, session_id],
        )?;
        Ok(())
    }

    /// Every session that was ever part of a task: (session id, role,
    /// transcript path), oldest first.
    pub fn session_log_for(&self, task_id: &str) -> Vec<(String, Role, Option<String>)> {
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT session_id, role, transcript FROM session_log WHERE task_id = ?1 ORDER BY added_at ASC, session_id ASC",
        ) else {
            return Vec::new();
        };
        stmt.query_map(params![task_id], |r| {
            let role: String = r.get(1)?;
            Ok((
                r.get(0)?,
                Role::parse(&role).unwrap_or(Role::Implementer),
                r.get(2)?,
            ))
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
    }

    /// The task's Done cleanup row, if it has been cleaned up.
    pub fn cleanup_row(&self, task_id: &str) -> Option<CleanupRow> {
        self.conn
            .query_row(
                "SELECT checked_at, kept FROM cleanups WHERE task_id = ?1",
                params![task_id],
                |r| {
                    Ok(CleanupRow {
                        checked_at: r.get::<_, i64>(0)? as u64,
                        kept: r.get(1)?,
                    })
                },
            )
            .optional()
            .ok()
            .flatten()
    }

    /// Record that the task's Done cleanup ran now and kept `kept`.
    pub fn record_cleanup(&self, task_id: &str, kept: &str) -> rusqlite::Result<()> {
        let now = session::unix_now() as i64;
        self.conn.execute(
            "INSERT OR REPLACE INTO cleanups (task_id, checked_at, kept) VALUES (?1, ?2, ?3)",
            params![task_id, now, kept],
        )?;
        Ok(())
    }

    /// Forget a task's cleanup (it left Done), so reaching Done again cleans it again.
    pub fn clear_cleanup(&self, task_id: &str) -> rusqlite::Result<()> {
        self.conn
            .execute("DELETE FROM cleanups WHERE task_id = ?1", params![task_id])?;
        Ok(())
    }

    /// The orchestrator of `project`, if it has one.
    pub fn lead(&self, project: &str) -> Option<LeadRow> {
        self.conn
            .query_row(
                "SELECT project, session_id, repo FROM project_leads WHERE project = ?1",
                params![project],
                lead_from_row,
            )
            .optional()
            .ok()
            .flatten()
    }

    /// Every project orchestrator, by project.
    pub fn leads(&self) -> Vec<LeadRow> {
        self.try_leads().unwrap_or_default()
    }

    /// `leads`, failing when SQLite does (see `read_board`).
    pub fn try_leads(&self) -> rusqlite::Result<Vec<LeadRow>> {
        let mut stmt = self
            .conn
            .prepare("SELECT project, session_id, repo FROM project_leads ORDER BY project")?;
        let rows = collect_rows(stmt.query_map([], lead_from_row)?)?;
        Ok(rows)
    }

    /// Everything the board shows, read in one transaction (one snapshot).
    /// Any SQLite error (busy, I/O) fails the whole read, so the caller
    /// keeps what it has: an empty board read as "every task is gone"
    /// would close the focus view and move the reply box's keys to the bar.
    pub fn read_board(&self) -> rusqlite::Result<BoardRead> {
        let tx = self.conn.unchecked_transaction()?;
        let board = BoardRead {
            tasks: self.try_load_tasks()?,
            members: self.try_load_members()?,
            autopilot: self.try_autopilot_tasks()?,
            models: self.try_task_targets()?,
            project_models: self.try_project_models()?,
            leads: self.try_leads()?,
            projects: self.try_list_projects()?,
            phases: self.try_phases()?,
            boxes: self
                .remote_by_session()
                .map_err(|e| rusqlite::Error::ToSqlConversionFailure(e.into()))?,
        };
        tx.commit()?;
        Ok(board)
    }

    /// The project whose orchestrator is `session_id`.
    pub fn lead_of_session(&self, session_id: &str) -> Option<String> {
        self.conn
            .query_row(
                "SELECT project FROM project_leads WHERE session_id = ?1",
                params![session_id],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten()
    }

    /// Make `session_id` the orchestrator of `project`, replacing any other.
    pub fn set_lead(&self, project: &str, session_id: &str, repo: &str) -> rusqlite::Result<()> {
        let proj = self.ensure_project(project)?;
        self.conn.execute(
            "INSERT OR REPLACE INTO project_leads (project, session_id, repo, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![proj, session_id, repo, session::unix_now() as i64],
        )?;
        Ok(())
    }

    /// Change the directory `project`'s orchestrator starts in.
    pub fn set_lead_repo(&self, project: &str, repo: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE project_leads SET repo = ?2 WHERE project = ?1",
            params![project, repo],
        )?;
        Ok(())
    }

    /// Delete `project`'s lead row only while it still names `session_id`.
    pub fn delete_lead_if(&self, project: &str, session_id: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "DELETE FROM project_leads WHERE project = ?1 AND session_id = ?2",
            params![project, session_id],
        )?;
        Ok(())
    }

    /// Ids of the tasks spawned from `session_id`.
    pub fn tasks_spawned_from(&self, session_id: &str) -> Vec<String> {
        let Ok(mut stmt) = self
            .conn
            .prepare("SELECT id FROM tasks WHERE spawned_from = ?1 ORDER BY created_at")
        else {
            return Vec::new();
        };
        stmt.query_map(params![session_id], |r| r.get::<_, String>(0))
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    }

    /// When `task_id` last entered `phase`.
    pub fn entered_at(&self, task_id: &str, phase: &str) -> Option<u64> {
        self.conn
            .query_row(
                "SELECT created_at FROM phase_transitions WHERE task_id = ?1 AND to_phase = ?2 ORDER BY id DESC LIMIT 1",
                params![task_id, phase],
                |r| r.get::<_, i64>(0),
            )
            .optional()
            .ok()
            .flatten()
            .map(|t| t as u64)
    }

    /// A task's phase transitions, oldest first.
    pub fn transitions_for(&self, task_id: &str) -> Vec<PhaseTransition> {
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT task_id, from_phase, to_phase, model, created_at
             FROM phase_transitions WHERE task_id = ?1 ORDER BY id ASC",
        ) else {
            return Vec::new();
        };
        stmt.query_map(params![task_id], |r| {
            let from: Option<String> = r.get(1)?;
            let to: String = r.get(2)?;
            Ok(PhaseTransition {
                task_id: r.get(0)?,
                from_phase: from,
                to_phase: to,
                model: r.get(3)?,
                created_at: r.get::<_, i64>(4)? as u64,
            })
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Backend;
    use rusqlite::Connection;

    #[test]
    fn opening_does_not_wait_for_a_writer() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("o.db");
        Db::open(&path).unwrap();
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        // Taking the write lock would fail after the 5 s of busy_timeout.
        let db = Db::open(&path).unwrap();
        assert_eq!(db.try_list_projects().unwrap(), ["default"]);
        writer.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn a_failed_board_read_is_an_error_not_an_empty_board() {
        let mut db = Db::open_in_memory().unwrap();
        let t = db
            .create_task("s1", "default", IngestKind::Feature, "plan", None)
            .unwrap();
        let b = db.read_board().unwrap();
        assert!(b.tasks.contains_key(&t.id));
        assert_eq!(b.members["s1"].task_id, t.id);
        // Any SQLite error stands in for busy or I/O errors.
        db.conn.execute_batch("DROP TABLE task_sessions").unwrap();
        assert!(db.read_board().is_err());
        assert!(db.try_load_members().is_err());
        assert!(
            db.load_members().is_empty(),
            "the old reader still reads empty"
        );
        assert!(db.try_load_tasks().unwrap().contains_key(&t.id));
    }

    #[test]
    fn an_older_outbox_gets_the_owner_column() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.db");
        drop(Db::open(&path).unwrap());
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "ALTER TABLE outbox DROP COLUMN owner;
             ALTER TABLE outbox DROP COLUMN typed;
             INSERT INTO outbox (id, session_id, kind, text, state, created_at)
             VALUES ('m1', 's1', 'reply', 'hello', 'failed', 1);",
        )
        .unwrap();
        drop(conn);
        let row = Db::open(&path).unwrap().outbox_row("m1").unwrap();
        assert_eq!((row.text.as_str(), row.owner.as_str()), ("hello", ""));
    }

    #[test]
    fn rohans_chat_messages_are_recorded() {
        use crate::outbox::{NOTICE, REPLY, SENDING};
        let mut db = Db::open_in_memory().unwrap();
        let t = db
            .create_task("o1", "default", IngestKind::Feature, "plan", None)
            .unwrap();
        db.add_member(&t.id, "w1", Role::Implementer).unwrap();
        let add = |id: &str, sid: &str, kind: &str, text: &str| {
            db.outbox_add(&OutRow::new(id.into(), sid, kind, text, SENDING))
                .unwrap()
        };
        assert!(add("m1", "o1", REPLY, "go ahead"));
        assert!(!add("m1", "o1", REPLY, "go ahead"));
        assert!(add("m2", "o1", NOTICE, "a notice"));
        assert!(add("m3", "w1", REPLY, "to a worker"));
        assert!(add("m4", "nobody", REPLY, "to no task"));
        let m = db.rohan_messages(&t.id, "plan");
        assert_eq!(m.len(), 1, "{m:?}");
        assert_eq!(m[0].text, "go ahead");
        assert_eq!(m[0].via, "in the task's chat");
    }

    #[test]
    fn queued_rows_move_once() {
        use crate::outbox::{HELD, MOVED, QUEUED};
        let db = Db::open_in_memory().unwrap();
        let row = |id: &str, state: &str| OutRow {
            typed: "a".into(),
            ..OutRow::new(id.into(), "s", MOVED, id, state)
        };
        for id in ["q1", "q2", "q3"] {
            db.outbox_add(&row(id, QUEUED)).unwrap();
        }
        assert!(db.outbox_moved("s").is_empty(), "the agent has them");

        let queued = db.outbox_queued("s");
        db.outbox_settle(&[], &[(&queued[2], "b".into())]).unwrap();
        // Read before that: neither is changed on what is old by now.
        db.outbox_settle(&[], &[(&queued[2], "c".into())]).unwrap();
        assert_eq!(db.outbox_row("q3").unwrap().typed, "b");
        db.outbox_settle(&[&queued[2]], &[]).unwrap();
        assert!(db.outbox_row("q3").is_none());

        let ids = ["q1".to_string(), "q2".to_string()];
        assert!(db
            .outbox_replace(&ids, &[row("m1", HELD)], IfGone::Refuse)
            .unwrap());
        assert!(!db
            .outbox_replace(&ids, &[row("m2", HELD)], IfGone::Refuse)
            .unwrap());
        let left: Vec<_> = db.outbox_rows().into_iter().map(|r| r.id).collect();
        assert_eq!(left, ["m1"]);
        // One of two is gone: the other one stays.
        db.outbox_add(&row("q4", QUEUED)).unwrap();
        let ids = ["q4".to_string(), "q1".to_string()];
        assert!(!db
            .outbox_replace(&ids, &[row("m3", HELD)], IfGone::Refuse)
            .unwrap());
        assert!(db.outbox_row("q4").is_some() && db.outbox_row("m3").is_none());
    }

    #[test]
    fn a_moved_message_is_not_rohans_word() {
        use crate::outbox::{FAILED, HELD, MOVED, SENDING};
        let mut db = Db::open_in_memory().unwrap();
        let t = db
            .create_task("o1", "default", IngestKind::Feature, "plan", None)
            .unwrap();
        let row = OutRow::new("m1".into(), "o1", MOVED, "go ahead", SENDING);
        assert!(db.outbox_add(&row).unwrap());
        assert!(db.rohan_messages(&t.id, "plan").is_empty());
        assert_eq!(db.outbox_moved("o1"), [row]);
        assert!(db.outbox_moved("o2").is_empty());
        assert!(db.outbox_claim("m1", SENDING, HELD, 0));
        assert_eq!(db.outbox_moved("o1").len(), 1);
        assert!(db.outbox_claim("m1", HELD, FAILED, 0));
        assert!(db.outbox_moved("o1").is_empty());
    }

    #[test]
    fn only_a_message_that_arrives_can_be_quoted() {
        use crate::outbox::{FAILED, REPLY, SENDING};
        let mut db = Db::open_in_memory().unwrap();
        let t = db
            .create_task("o1", "default", IngestKind::Feature, "plan", None)
            .unwrap();
        let send = |id: &str, text: &str| {
            let row = OutRow::new(id.into(), "o1", REPLY, text, SENDING);
            assert!(db.outbox_add(&row).unwrap());
        };
        let texts = || -> Vec<String> {
            let m = db.rohan_messages(&t.id, "merge");
            m.into_iter().map(|m| m.text).collect()
        };
        send("m1", "merge it");
        assert_eq!(texts(), ["merge it"], "being sent");
        db.outbox_fail("m1", "no pane").unwrap();
        assert!(texts().is_empty(), "failed");
        assert!(db.outbox_claim("m1", FAILED, SENDING, 5));
        assert_eq!(texts(), ["merge it"], "sent again");
        db.outbox_delivered("m1", 100).unwrap();
        assert_eq!(texts(), ["merge it"], "delivered");
        db.outbox_forget(101).unwrap();
        assert!(texts().is_empty(), "delivered long ago");

        send("m2", "ship it");
        db.outbox_fail("m2", "no pane").unwrap();
        assert!(db.outbox_discard("m2"));
        assert!(texts().is_empty(), "discarded");
        send("m3", "go");
        let id = db.rohan_messages(&t.id, "merge")[0].id;
        db.use_rohan_message(id, "merge").unwrap();
        db.outbox_remove("m3").unwrap();
        assert!(db.rohan_messages(&t.id, "plan").is_empty(), "taken back");
        // Sent again under the same id: the new text, and still used.
        send("m3", "wait");
        assert!(texts().is_empty());
        let m = db.rohan_messages(&t.id, "plan");
        assert_eq!(m.len(), 1, "{m:?}");
        assert_eq!(m[0].text, "wait");
    }

    #[test]
    fn a_message_is_used_once_per_point() {
        let mut db = Db::open_in_memory().unwrap();
        let t = db
            .create_task("o1", "default", IngestKind::Feature, "plan", None)
            .unwrap();
        db.add_rohan_message(&t.id, "  ", "x", "").unwrap();
        db.add_rohan_message(&t.id, "older", "x", "").unwrap();
        db.add_rohan_message(&t.id, "newer", "x", "").unwrap();
        let texts = |point: &str| -> Vec<String> {
            let m = db.rohan_messages(&t.id, point);
            m.into_iter().map(|m| m.text).collect()
        };
        assert_eq!(texts("plan"), ["newer", "older"]);
        let id = db.rohan_messages(&t.id, "plan")[0].id;
        db.use_rohan_message(id, "plan").unwrap();
        assert_eq!(texts("plan"), ["older"]);
        assert_eq!(texts("merge"), ["newer", "older"]);
        db.use_rohan_message(id, "merge").unwrap();
        assert_eq!(texts("plan"), ["older"]);
        assert_eq!(texts("merge"), ["older"]);
    }

    #[test]
    fn an_accepted_message_is_one_commit_and_a_sync() {
        use crate::outbox::{REPLY, SENDING};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let mut db = Db::open(&path).unwrap();
        let synchronous = |db: &Db| -> i64 {
            db.conn
                .query_row("PRAGMA synchronous", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(synchronous(&db), 1, "after open");
        let t = db
            .create_task("o1", "default", IngestKind::Feature, "plan", None)
            .unwrap();
        let row = OutRow::new("m1".into(), "o1", REPLY, "go ahead", SENDING);
        assert!(db.outbox_add(&row).unwrap());
        assert_eq!(synchronous(&db), 1, "after a message");
        assert_eq!(db.outbox_rows(), [row]);
        assert_eq!(db.rohan_messages(&t.id, "plan").len(), 1);
        assert!(dir.path().join("t.db-wal").exists());
        sync_wal(&path).unwrap();
        sync_wal(&dir.path().join("no-log.db")).unwrap();
        // The log cannot be synced: the message is still accepted.
        db.path = Some(dir.path().join("t.db/no-folder"));
        assert!(sync_wal(db.path.as_ref().unwrap()).is_err());
        let row = OutRow::new("m3".into(), "s1", REPLY, "hello", SENDING);
        assert!(db.outbox_add(&row).unwrap());

        db.conn.execute_batch("DROP TABLE outbox").unwrap();
        let row = OutRow::new("m2".into(), "o1", REPLY, "again", SENDING);
        assert!(db.outbox_add(&row).is_err());
        assert_eq!(synchronous(&db), 1, "after a failed one");
        assert!(db.conn.is_autocommit(), "the transaction ended");
    }

    #[test]
    fn a_delivered_id_is_refused() {
        use crate::outbox::{REPLY, SENDING};
        let db = Db::open_in_memory().unwrap();
        let row = OutRow::new("m1".into(), "s1", REPLY, "hello", SENDING);
        assert!(db.outbox_add(&row).unwrap());
        db.outbox_delivered("m1", 100).unwrap();
        assert!(db.outbox_rows().is_empty());
        assert!(!db.outbox_add(&row).unwrap(), "delivered");
        db.outbox_forget(100).unwrap();
        assert!(!db.outbox_add(&row).unwrap(), "not old enough");
        db.outbox_forget(101).unwrap();
        assert!(db.outbox_add(&row).unwrap());
    }

    #[test]
    fn outbox_round_trip() {
        use crate::outbox::{FAILED, HELD, NOTICE, REPLY, SENDING};
        let db = Db::open_in_memory().unwrap();
        let row = OutRow::new("m1".into(), "s1", REPLY, "hello", SENDING);
        assert!(db.outbox_add(&row).unwrap());
        let again = OutRow::new("m1".into(), "s1", REPLY, "other", SENDING);
        assert!(!db.outbox_add(&again).unwrap(), "the id is known");
        assert_eq!(db.outbox_rows(), [row]);
        assert!(db.outbox_waits("s1") && !db.outbox_waits("s2"));
        assert!(!db.outbox_discard("m1"), "being sent");

        db.outbox_fail("m1", "no pane").unwrap();
        assert!(!db.outbox_waits("s1"));
        assert_eq!(db.outbox_row("m1").unwrap().error, "no pane");
        assert!(db.outbox_claim("m1", FAILED, SENDING, 5));
        assert!(!db.outbox_claim("m1", FAILED, SENDING, 6), "won once");
        assert_eq!(db.outbox_row("m1").unwrap().tried_at, 5);
        let me = session::this_process();
        assert_eq!(db.outbox_row("m1").unwrap().owner, me);
        db.outbox_fail_owned("m1", "1 2", "gone").unwrap();
        assert_eq!(db.outbox_row("m1").unwrap().state, SENDING, "not its owner");
        db.outbox_fail_owned("m1", me, "gone").unwrap();
        assert_eq!(db.outbox_row("m1").unwrap().state, FAILED);
        assert!(db.outbox_discard("m1") && !db.outbox_discard("m1"));

        let notice = OutRow::new("n1".into(), "s1", NOTICE, "moved", HELD);
        assert!(db.outbox_add(&notice).unwrap());
        for want in [HELD, HELD, FAILED] {
            db.outbox_hold_again("n1", "busy").unwrap();
            assert_eq!(db.outbox_row("n1").unwrap().state, want);
        }
        db.outbox_remove("n1").unwrap();
        assert!(db.outbox_add(&notice).unwrap());
        db.outbox_remove_session("s1").unwrap();
        assert!(db.outbox_rows().is_empty());
    }

    #[test]
    fn a_reply_answers_the_question() {
        use crate::outbox::{NOTICE, REPLY, SENDING};
        let db = Db::open_in_memory().unwrap();
        db.set_ask("s1", "Which?", 5).unwrap();
        db.set_ask("s1", "Which one?", 6).unwrap();
        let row = |id: &str, kind| OutRow::new(id.into(), "s1", kind, "x", SENDING);
        db.outbox_add(&row("n", NOTICE)).unwrap();
        assert_eq!(db.asks().unwrap()["s1"].text, "Which one?");
        db.remove_ask_at("s1", 5).unwrap();
        assert_eq!(db.asks().unwrap().len(), 1, "asked again since");
        db.outbox_add(&row("r", REPLY)).unwrap();
        assert!(db.asks().unwrap().is_empty());
        // The same message sent once more answers no later question.
        db.set_ask("s1", "And now?", 7).unwrap();
        db.outbox_add(&row("r", REPLY)).unwrap();
        assert_eq!(db.asks().unwrap().len(), 1);
        db.remove_ask_at("s1", 7).unwrap();
        assert!(db.asks().unwrap().is_empty());
    }

    #[test]
    fn a_push_device_expires_and_comes_back() {
        let db = Db::open_in_memory().unwrap();
        let mut d = Device {
            id: "d1".into(),
            name: "iPhone".into(),
            endpoint: "https://web.push.apple.com/a".into(),
            p256dh: "k".into(),
            auth: "a".into(),
            created_at: 3,
            ..Default::default()
        };
        assert!(!db.renew_push_device(&d).unwrap(), "no such device");
        db.add_push_device(&d).unwrap();
        db.set_push_result("d1", Some(9), "").unwrap();
        db.set_push_result("d1", None, "refused").unwrap();
        db.expire_push_device("d1", "https://web.push.apple.com/old", 10)
            .unwrap();
        assert_eq!(db.push_devices().unwrap()[0].expired_at, 0, "renewed since");
        db.expire_push_device("d1", &d.endpoint, 10).unwrap();
        let gone = db.push_devices().unwrap().remove(0);
        assert_eq!((gone.endpoint.as_str(), gone.expired_at), ("", 10));
        assert_eq!((gone.sent_at, gone.error.as_str()), (9, "refused"));
        d.endpoint = "https://web.push.apple.com/b".into();
        assert!(db.renew_push_device(&d).unwrap());
        d.sent_at = 9;
        assert_eq!(db.push_devices().unwrap(), [d.clone()]);
        // Its page starts: the same subscription again.
        db.set_push_result("d1", None, "refused").unwrap();
        db.renew_push_device(&d).unwrap();
        assert_eq!(db.push_devices().unwrap()[0].error, "refused");
        db.remove_push_device("d1").unwrap();
        assert!(db.push_devices().unwrap().is_empty());
    }

    #[test]
    fn doc_waits_round_trip() {
        let db = Db::open_in_memory().unwrap();
        assert!(db.doc_wait("t1", "review").is_none());
        let w = Wait {
            line: "ready; reviewer; 1".into(),
            role: Role::Reviewer,
            state: WaitState::Told,
            at: 5,
        };
        db.set_doc_wait("t1", "review", &w).unwrap();
        assert_eq!(db.doc_wait("t1", "review"), Some(w.clone()));
        assert!(db.stuck_docs().is_empty());
        db.set_doc_wait(
            "t1",
            "review",
            &Wait {
                state: WaitState::Stuck,
                ..w.clone()
            },
        )
        .unwrap();
        db.set_doc_wait(
            "t1",
            "plan",
            &Wait {
                role: Role::Orchestrator,
                ..w.clone()
            },
        )
        .unwrap();
        let stuck = db.stuck_docs();
        assert_eq!(stuck.len(), 1);
        assert_eq!(stuck["t1"], vec![("review".to_string(), Role::Reviewer)]);
        db.clear_doc_wait("t1", "review");
        assert!(db.doc_wait("t1", "review").is_none());
        assert!(db.stuck_docs().is_empty());
    }

    #[test]
    fn install_waits_round_trip() {
        let mut db = Db::open_in_memory().unwrap();
        let id = db
            .create_task("s", "default", IngestKind::Feature, "review", None)
            .unwrap()
            .id;
        assert!(db.install_wait(&id).is_none());
        let w = InstallWait {
            url: "https://github.com/o/r/pull/1".into(),
            commit: "abc".into(),
            merged_at: "2026-10-01T10:00:00Z".into(),
            state: InstallState::Waiting,
            tries: 2,
            at: 5,
        };
        db.set_install_wait(&id, &w).unwrap();
        assert_eq!(db.install_wait(&id), Some(w.clone()));
        assert_eq!(
            db.install_waits(InstallState::Waiting),
            [(id.clone(), w.clone())]
        );
        let told = InstallWait {
            state: InstallState::Told,
            ..w
        };
        db.set_install_wait(&id, &told).unwrap();
        assert!(db.install_waits(InstallState::Waiting).is_empty());
        assert_eq!(db.install_wait(&id), Some(told));
        db.delete_task(&id).unwrap();
        assert!(db.install_wait(&id).is_none());
    }

    #[test]
    fn watcher_lease_is_exclusive() {
        let db = Db::open_in_memory().unwrap();
        let now = 1000;
        assert!(db.take_watcher_lease(1, now).unwrap());
        assert!(
            !db.take_watcher_lease(2, now + 10).unwrap(),
            "beat is fresh"
        );
        assert!(db.take_watcher_lease(2, now + 31).unwrap(), "beat is stale");
        assert!(
            !db.take_watcher_lease(1, now + 32).unwrap(),
            "pid 1 renews only while it holds it"
        );
        assert!(
            db.take_watcher_lease(2, now + 33).unwrap(),
            "the holder renews"
        );
    }

    #[test]
    fn projects_tasks_and_transitions() {
        let mut db = Db::open_in_memory().unwrap();
        assert_eq!(db.list_projects(), vec!["default"]);

        db.ensure_project("gpu-manager").unwrap();
        assert_eq!(db.list_projects(), vec!["default", "gpu-manager"]);

        let rec = db
            .create_task(
                "s1",
                "default",
                IngestKind::Feature,
                "plan",
                Some("claude (opus)"),
            )
            .unwrap();
        assert_eq!(rec.project, "default");
        assert_eq!(rec.kind, IngestKind::Feature);
        assert_eq!(rec.phase, "plan");
        let id = rec.id.clone();
        assert_ne!(id, "s1");

        db.move_phase(&id, "plan", "implementation", Some("pi (gemini-4-neon)"))
            .unwrap();
        db.move_project(&id, "gpu-manager").unwrap();

        let tasks = db.load_tasks();
        let t = tasks.get(&id).unwrap();
        assert_eq!(t.phase, "implementation");
        assert_eq!(t.project, "gpu-manager");

        let log = db.transitions_for(&id);
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].from_phase, None);
        assert_eq!(log[0].to_phase, "plan");
        assert_eq!(log[1].from_phase, Some("plan".to_string()));
        assert_eq!(log[1].to_phase, "implementation");

        db.delete_task(&id).unwrap();
        assert!(db.load_tasks().is_empty());
        assert!(db.transitions_for(&id).is_empty());
    }

    #[test]
    fn cleanups_roundtrip() {
        let db = Db::open_in_memory().unwrap();
        assert_eq!(db.cleanup_row("t1"), None);
        db.record_cleanup("t1", "a (b): dirty").unwrap();
        assert_eq!(db.cleanup_row("t1").unwrap().kept, "a (b): dirty");
        db.clear_cleanup("t1").unwrap();
        assert_eq!(db.cleanup_row("t1"), None);
    }

    #[test]
    fn lineage() {
        let mut db = Db::open_in_memory().unwrap();
        let parent = db
            .create_task("parent", "orchestra", IngestKind::Qq, "investigate", None)
            .unwrap()
            .id;
        let child = db
            .create_task("child", "orchestra", IngestKind::Feature, "plan", None)
            .unwrap()
            .id;
        db.set_lineage(&child, Some(&parent), Some("parent"))
            .unwrap();
        let tasks = db.load_tasks();
        assert_eq!(tasks[&child].parent_id.as_deref(), Some(parent.as_str()));
        assert_eq!(tasks[&child].spawned_from.as_deref(), Some("parent"));
        assert_eq!(tasks[&parent].parent_id, None);
    }

    #[test]
    fn promote_member_makes_a_subtask() {
        let mut db = Db::open_in_memory().unwrap();
        let parent = db
            .create_task("o1", "gpu", IngestKind::Bug, "plan", None)
            .unwrap();
        db.add_member(&parent.id, "w1", Role::Implementer).unwrap();
        db.set_task_mode(&parent.id, Mode::Autopilot, "go").unwrap();
        let model = Target::parse("claude:opus");
        db.set_task_target(&parent.id, model.as_ref()).unwrap();

        let t = db
            .promote_member("w1", &parent, "implementation", Some("Claude Code (opus)"))
            .unwrap();
        assert_ne!(t.id, parent.id);
        assert_eq!(t.parent_id.as_deref(), Some(parent.id.as_str()));
        assert_eq!((t.project.as_str(), t.kind), ("gpu", IngestKind::Bug));
        assert_eq!(t.spawned_from.as_deref(), Some("o1"));
        assert_eq!(t.phase, "implementation");
        let moves = db.transitions_for(&t.id);
        assert_eq!(moves.len(), 1);
        assert_eq!(moves[0].from_phase, None);
        assert_eq!(moves[0].model.as_deref(), Some("Claude Code (opus)"));

        assert_eq!(db.orchestrator_of(&t.id).as_deref(), Some("w1"));
        let left: Vec<String> = db
            .members_of(&parent.id)
            .into_iter()
            .map(|m| m.session_id)
            .collect();
        assert_eq!(left, ["o1"]);
        assert!(db.session_log_for(&parent.id).iter().all(|l| l.0 != "w1"));
        assert_eq!(
            db.session_log_for(&t.id),
            [("w1".to_string(), Role::Orchestrator, None)]
        );
        let mode = db.task_mode(&t.id);
        assert_eq!((mode.mode, mode.said.as_str()), (Mode::Autopilot, "go"));
        assert_eq!(db.task_target(&t.id), model);
        assert_eq!(db.subtasks_of(&parent.id), std::slice::from_ref(&t));

        // The orchestrator, or a session that already left, is no worker.
        for id in ["o1", "w1"] {
            assert!(db.promote_member(id, &parent, "plan", None).is_err());
            assert_eq!(db.load_tasks().len(), 2);
        }
    }

    #[test]
    fn undo_promote_member_leaves_a_deleted_worker() {
        let mut db = Db::open_in_memory().unwrap();
        let parent = db
            .create_task("o1", "gpu", IngestKind::Bug, "plan", None)
            .unwrap();
        db.add_member(&parent.id, "w1", Role::Implementer).unwrap();
        let t = db
            .promote_member("w1", &parent, "implementation", None)
            .unwrap();
        db.undo_promote_member(&t.id, &parent.id, Role::Implementer)
            .unwrap();
        assert!(db.task(&t.id).is_none());
        assert!(db.members_of(&t.id).is_empty());
        assert!(db.transitions_for(&t.id).is_empty());
        assert!(db.subtasks_of(&parent.id).is_empty());
        assert!(db.session_log_for(&parent.id).contains(&(
            "w1".to_string(),
            Role::Implementer,
            None
        )));
    }

    #[test]
    fn fresh_db_is_v4() {
        let db = Db::open_in_memory().unwrap();
        assert_eq!(db.user_version().unwrap(), 4);
        assert_eq!(db.phases(), Phases::seed());
        assert!(db.has_column("tasks", "id").unwrap());
        assert!(!db.has_column("tasks", "session_id").unwrap());
    }

    #[test]
    fn a_table_of_another_version_gets_its_columns() {
        let mut db = Db::open_in_memory().unwrap();
        db.conn
            .execute_batch(
                "DROP TABLE remote_boxes;
                 CREATE TABLE remote_boxes (external_id TEXT PRIMARY KEY, state TEXT NOT NULL);
                 INSERT INTO remote_boxes VALUES ('i:s:1', 'running')",
            )
            .unwrap();
        assert!(db.remote_live().is_err());
        db.init(None).unwrap();
        let all = db.remote_live().unwrap();
        assert_eq!((all[0].state.as_str(), all[0].saved_at), ("running", 0));
        db.init(None).unwrap();
    }

    /// The version 1 layout, as the last version 1 `init` left it.
    const V1_DDL: &str = "
        CREATE TABLE projects (name TEXT PRIMARY KEY, created_at INTEGER NOT NULL);
        CREATE TABLE tasks (
            session_id     TEXT PRIMARY KEY,
            project        TEXT NOT NULL REFERENCES projects(name),
            kind           TEXT NOT NULL DEFAULT 'feature',
            phase          TEXT NOT NULL,
            model_override INTEGER NOT NULL DEFAULT 0,
            created_at     INTEGER NOT NULL,
            updated_at     INTEGER NOT NULL,
            parent_id      TEXT,
            spawned_from   TEXT
        );
        CREATE TABLE phase_transitions (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id  TEXT NOT NULL REFERENCES tasks(session_id) ON DELETE CASCADE,
            from_phase  TEXT,
            to_phase    TEXT NOT NULL,
            model       TEXT,
            created_at  INTEGER NOT NULL
        );
        CREATE TABLE phase_defaults (phase TEXT PRIMARY KEY, target_spec TEXT NOT NULL, updated_at INTEGER NOT NULL);
        INSERT INTO projects VALUES ('default', 1), ('orchestra', 1);
        INSERT INTO tasks VALUES ('s1', 'orchestra', 'feature', 'plan', 1, 10, 20, NULL, NULL);
        INSERT INTO tasks VALUES ('s2', 'orchestra', 'bug', 'plan', 0, 11, 21, 's1', 's1');
        INSERT INTO phase_transitions (session_id, from_phase, to_phase, model, created_at)
            VALUES ('s1', NULL, 'plan', 'claude', 10), ('s1', 'plan', 'implementation', 'pi', 15);
        PRAGMA foreign_keys = OFF;
        INSERT INTO phase_transitions (session_id, from_phase, to_phase, model, created_at)
            VALUES ('gone', NULL, 'plan', NULL, 5);
    ";

    #[test]
    fn a_database_that_cannot_open_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let a_dir = dir.path().join("a/orchestra.db");
        std::fs::create_dir_all(&a_dir).unwrap();
        std::fs::write(dir.path().join("b"), "").unwrap();
        let under_a_file = dir.path().join("b/orchestra.db");
        let garbage = dir.path().join("orchestra.db");
        std::fs::write(&garbage, [b'x'; 4096]).unwrap();
        for path in [a_dir, under_a_file, garbage] {
            let e = Db::open_or_explain(&path).err().expect("an error");
            assert!(e.starts_with("cannot open the database "), "{e}");
            assert!(e.contains(&path.display().to_string()), "{e}");
        }
    }

    #[test]
    fn a_lost_database_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("orchestra.db");
        let kept = dir.path().join("kept");
        Db::open(&path).unwrap().ensure_project("mine").unwrap();
        std::fs::rename(&path, &kept).unwrap();
        for _ in 0..2 {
            let e = Db::open_or_explain(&path).err().expect("an error");
            assert!(e.starts_with("cannot open the database "), "{e}");
            assert!(e.contains("the file is gone"), "{e}");
            assert!(!path.exists());
        }
        std::fs::rename(&kept, &path).unwrap();
        let back = Db::open(&path).unwrap().try_list_projects().unwrap();
        assert!(back.contains(&"mine".to_string()), "{back:?}");

        std::fs::remove_file(&path).unwrap();
        std::fs::remove_file(created_marker(&path)).unwrap();
        let new = Db::open(&path).unwrap().try_list_projects().unwrap();
        assert_eq!(new, ["default"]);
    }

    #[test]
    fn an_open_database_knows_its_file_is_lost() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("orchestra.db");
        let kept = dir.path().join("kept");
        let copy = dir.path().join("copy");
        let db = Db::open(&path).unwrap();
        assert!(!db.file_lost());
        std::fs::rename(&path, &kept).unwrap();
        assert!(db.file_lost());
        std::fs::rename(&kept, &path).unwrap();
        assert!(!db.file_lost());
        std::fs::copy(&path, &copy).unwrap();
        std::fs::rename(&copy, &path).unwrap();
        assert!(db.file_lost());
    }

    #[test]
    fn a_database_from_before_the_marker_gets_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("orchestra.db");
        Db::open(&path).unwrap();
        std::fs::remove_file(created_marker(&path)).unwrap();
        Db::open(&path).unwrap();
        assert!(created_marker(&path).exists());
    }

    #[test]
    fn opening_a_new_database_at_once_works() {
        let dir = tempfile::tempdir().unwrap();
        for round in 0..20 {
            let path = dir.path().join(format!("{round}/orchestra.db"));
            let barrier = std::sync::Barrier::new(4);
            std::thread::scope(|s| {
                for _ in 0..4 {
                    s.spawn(|| {
                        barrier.wait();
                        // Longer than open_default waits: a slow disk is not a lock bug.
                        // A lock that is never released still fails.
                        if let Err(e) = Db::open_retrying(&path, Duration::from_secs(60)) {
                            panic!("round {round}: {e}");
                        }
                    });
                }
            });
        }
    }

    #[test]
    fn an_unreadable_outbox_counts_as_waiting() {
        let db = Db::open_in_memory().unwrap();
        assert!(!db.outbox_waits("s1"));
        db.conn.execute_batch("DROP TABLE outbox").unwrap();
        assert!(db.outbox_waits("s1"));
    }

    #[test]
    fn migrates_v1() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("orchestra.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(V1_DDL).unwrap();
        }
        let db = Db::open(&path).unwrap();
        let tasks = db.load_tasks();
        let mut ids: Vec<&String> = tasks.keys().collect();
        ids.sort();
        assert_eq!(ids, vec!["s1", "s2"]);
        assert_eq!(tasks["s1"].phase, "plan");
        assert_eq!(tasks["s2"].phase, "investigate");
        assert_eq!(tasks["s2"].parent_id.as_deref(), Some("s1"));
        assert_eq!(tasks["s2"].spawned_from.as_deref(), Some("s1"));
        assert_eq!(
            db.task_for_session("s1"),
            Some((tasks["s1"].clone(), Role::Orchestrator))
        );
        assert_eq!(db.transitions_for("s1").len(), 2);
        assert!(db.transitions_for("gone").is_empty());
        assert_eq!(db.user_version().unwrap(), 4);
        assert!(dir.path().join("orchestra.db.v1-backup").exists());
        drop(db);

        let again = Db::open(&path).unwrap();
        assert_eq!(again.load_tasks().len(), 2);
        assert_eq!(again.load_members().len(), 2);
    }

    #[test]
    fn migrates_v2_to_v3() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("orchestra.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE projects (name TEXT PRIMARY KEY, created_at INTEGER NOT NULL);",
            )
            .unwrap();
            conn.execute_batch(V2_TABLES).unwrap();
            conn.execute_batch(
                "CREATE TABLE phase_defaults (phase TEXT PRIMARY KEY, target_spec TEXT NOT NULL, updated_at INTEGER NOT NULL);
                 INSERT INTO phase_defaults VALUES ('plan', 'claude:opus', 1);
                 INSERT INTO projects VALUES ('default', 1);
                 INSERT INTO tasks (id, project, kind, phase, created_at, updated_at) VALUES
                     ('t1', 'default', 'feature', 'plan', 1, 1),
                     ('t2', 'default', 'feature', 'done', 2, 2),
                     ('t3', 'default', 'feature', 'bogus', 3, 3);
                 PRAGMA user_version = 2;",
            )
            .unwrap();
        }
        let db = Db::open(&path).unwrap();
        assert_eq!(db.user_version().unwrap(), 4);
        assert_eq!(db.phases().len(), 6);
        assert!(db.phases().get("done").unwrap().hidden);
        assert_eq!(
            db.phase_target("default", "plan"),
            Target::parse("claude:opus")
        );
        let tasks = db.load_tasks();
        assert_eq!(tasks["t1"].phase, "plan");
        assert_eq!(tasks["t2"].phase, "done");
        assert_eq!(tasks["t3"].phase, "plan");
        assert!(dir.path().join("orchestra.db.v2-backup").exists());
        let kept: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM phase_defaults", [], |r| r.get(0))
            .unwrap();
        assert_eq!(kept, 1);
        drop(db);

        let again = Db::open(&path).unwrap();
        assert_eq!(again.user_version().unwrap(), 4);
        assert_eq!(again.load_tasks().len(), 3);
        assert_eq!(again.phases().len(), 6);
        assert_eq!(
            again.phase_target("default", "plan"),
            Target::parse("claude:opus")
        );
    }

    #[test]
    fn v3_database_migrates_to_v4() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("orchestra.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE projects (name TEXT PRIMARY KEY, created_at INTEGER NOT NULL);",
            )
            .unwrap();
            conn.execute_batch(V2_TABLES).unwrap();
            conn.execute_batch(
                "CREATE TABLE phases (
                     key TEXT PRIMARY KEY, label TEXT NOT NULL, position INTEGER NOT NULL,
                     approval TEXT NOT NULL DEFAULT '', worker TEXT NOT NULL DEFAULT '',
                     intake TEXT NOT NULL DEFAULT '', hint TEXT NOT NULL DEFAULT '',
                     aliases TEXT NOT NULL DEFAULT '', model TEXT);
                 INSERT INTO phases (key, label, position) VALUES ('plan', 'Plan', 0), ('done', 'Done', 1);
                 INSERT INTO projects VALUES ('default', 1);
                 INSERT INTO tasks (id, project, kind, phase, created_at, updated_at) VALUES
                     ('t1', 'default', 'feature', 'done', 1, 1);
                 PRAGMA user_version = 3;",
            )
            .unwrap();
        }
        let db = Db::open(&path).unwrap();
        assert_eq!(db.user_version().unwrap(), 4);
        assert!(db.phases().get("done").unwrap().hidden);
        assert!(!db.phases().get("plan").unwrap().hidden);
        assert_eq!(db.load_tasks().len(), 1);
        assert!(dir.path().join("orchestra.db.v3-backup").exists());
        assert!(db.leads().is_empty());
        drop(db);
        let again = Db::open(&path).unwrap();
        assert_eq!(again.user_version().unwrap(), 4);
        assert!(again.phases().get("done").unwrap().hidden);
    }

    #[test]
    fn a_task_request_starts_one_task() {
        let db = Db::open_in_memory().unwrap();
        let claim = || db.claim_task_request("m1").unwrap();
        assert_eq!(claim(), TaskRequest::New);
        assert_eq!(claim(), TaskRequest::Starting);
        // It failed: the page may send it again.
        db.end_task_request("m1", None).unwrap();
        assert_eq!(claim(), TaskRequest::New);
        // Its server died.
        db.conn
            .execute("UPDATE task_requests SET owner = '4294967295 1'", [])
            .unwrap();
        assert_eq!(claim(), TaskRequest::New);
        assert_eq!(claim(), TaskRequest::Starting);
        db.end_task_request("m1", Some("s1")).unwrap();
        assert_eq!(claim(), TaskRequest::Started("s1".into()));
    }

    #[test]
    fn leads_roundtrip() {
        let db = Db::open_in_memory().unwrap();
        assert!(db.lead("orchestra").is_none());
        db.set_lead("orchestra", "s1", "/repo").unwrap();
        db.set_lead("gpu", "s2", "/gpu").unwrap();
        assert_eq!(
            db.lead("orchestra"),
            Some(LeadRow {
                project: "orchestra".into(),
                session_id: "s1".into(),
                repo: "/repo".into()
            })
        );
        assert!(db.list_projects().contains(&"orchestra".to_string()));
        let projects: Vec<String> = db.leads().into_iter().map(|l| l.project).collect();
        assert_eq!(projects, vec!["gpu", "orchestra"]);
        assert_eq!(db.lead_of_session("s2").as_deref(), Some("gpu"));
        assert!(db.lead_of_session("nope").is_none());
        db.set_lead_repo("orchestra", "/other").unwrap();
        assert_eq!(db.lead("orchestra").unwrap().repo, "/other");
        db.set_lead("orchestra", "s3", "/repo").unwrap();
        assert_eq!(db.lead("orchestra").unwrap().session_id, "s3");
        assert!(db.lead_of_session("s1").is_none());
        db.delete_lead_if("gpu", "other").unwrap();
        assert_eq!(db.leads().len(), 2, "another session's row stays");
        db.delete_lead_if("gpu", "s2").unwrap();
        assert_eq!(db.leads().len(), 1);
    }

    #[test]
    fn spawned_from_and_entered_at() {
        let mut db = Db::open_in_memory().unwrap();
        let a = db
            .create_task("a", "default", IngestKind::Feature, "plan", None)
            .unwrap()
            .id;
        db.set_lineage(&a, None, Some("lead1")).unwrap();
        assert_eq!(db.tasks_spawned_from("lead1"), vec![a.clone()]);
        assert!(db.entered_at(&a, "done").is_none());
        db.move_phase(&a, "plan", "done", None).unwrap();
        assert!(db.entered_at(&a, "done").is_some());
    }

    #[test]
    fn phase_rows_roundtrip() {
        let db = Db::open_in_memory().unwrap();
        let mut p = db.phases().get("testing").unwrap().clone();
        p.label = "QA".into();
        p.aliases = vec!["qa-check".into()];
        p.hidden = true;
        db.update_phase(&p).unwrap();
        assert_eq!(db.phases().get("testing"), Some(&p));
        let keys = [
            "done",
            "review",
            "testing",
            "implementation",
            "plan",
            "investigate",
        ]
        .map(String::from);
        db.save_phase_order(&keys).unwrap();
        assert_eq!(db.phases().first().key, "done");
        let mut db = db;
        db.create_task("o1", "default", IngestKind::Feature, "plan", None)
            .unwrap();
        assert_eq!(db.phase_task_counts().get("plan"), Some(&1));
    }

    #[test]
    fn members_and_roles() {
        let mut db = Db::open_in_memory().unwrap();
        let id = db
            .create_task("o1", "default", IngestKind::Feature, "plan", None)
            .unwrap()
            .id;
        db.add_member(&id, "w1", Role::Implementer).unwrap();
        let roles: Vec<Role> = db.members_of(&id).iter().map(|m| m.role).collect();
        assert_eq!(roles, vec![Role::Orchestrator, Role::Implementer]);
        assert_eq!(db.orchestrator_of(&id).as_deref(), Some("o1"));
        assert_eq!(db.task_for_session("w1").unwrap().1, Role::Implementer);
        assert!(db.add_member(&id, "o2", Role::Orchestrator).is_err());
        db.remove_member("w1").unwrap();
        assert_eq!(db.members_of(&id).len(), 1);
        db.delete_task(&id).unwrap();
        assert!(db.load_members().is_empty());
    }

    #[test]
    fn forget_member_leaves_no_trace() {
        let mut db = Db::open_in_memory().unwrap();
        let id = db
            .create_task("o1", "default", IngestKind::Feature, "plan", None)
            .unwrap()
            .id;
        db.add_member(&id, "w1", Role::Implementer).unwrap();
        db.add_member(&id, "w2", Role::Implementer).unwrap();
        db.remove_member("w1").unwrap();
        db.forget_member("w2").unwrap();
        let members: Vec<String> = db
            .members_of(&id)
            .into_iter()
            .map(|m| m.session_id)
            .collect();
        assert_eq!(members, ["o1"]);
        let mut logged: Vec<String> = db.session_log_for(&id).into_iter().map(|l| l.0).collect();
        logged.sort();
        assert_eq!(logged, ["o1", "w1"]);
    }

    #[test]
    fn worker_briefs_round_trip() {
        let mut db = Db::open_in_memory().unwrap();
        let id = db
            .create_task("o1", "default", IngestKind::Feature, "plan", None)
            .unwrap()
            .id;
        let brief = |role, session: &str| WorkerBrief {
            path: "/t/a.md".into(),
            role,
            session_id: session.into(),
        };
        assert!(db.worker_briefs(&id).is_empty());
        db.set_worker_brief(&id, &brief(Role::Implementer, "w1"))
            .unwrap();
        db.set_worker_brief(&id, &brief(Role::Implementer, "w2"))
            .unwrap();
        db.set_worker_brief(&id, &brief(Role::Reviewer, "r1"))
            .unwrap();
        assert_eq!(
            db.worker_briefs(&id),
            [brief(Role::Implementer, "w2"), brief(Role::Reviewer, "r1")]
        );
        db.delete_task(&id).unwrap();
        assert!(db.worker_briefs(&id).is_empty());
    }

    #[test]
    fn approvals_are_used_once() {
        let mut db = Db::open_in_memory().unwrap();
        let id = db
            .create_task("o1", "default", IngestKind::Feature, "plan", None)
            .unwrap()
            .id;
        let a = db.record_approval(&id, "plan", "go", false).unwrap();
        assert_eq!(db.unused_approval(&id, "plan").unwrap().id, a);
        db.use_approval(a).unwrap();
        assert!(db.unused_approval(&id, "plan").is_none());
        let all = db.approvals_for(&id);
        assert_eq!(all.len(), 1);
        assert!(all[0].used_at.is_some());
    }

    #[test]
    fn feedback_survives_task_delete() {
        let mut db = Db::open_in_memory().unwrap();
        let id = db
            .create_task("o1", "default", IngestKind::Feature, "plan", None)
            .unwrap()
            .id;
        db.add_feedback(
            &id,
            "plan",
            "orchestrator",
            "template",
            "tables please",
            "templates use tables",
        )
        .unwrap();
        db.delete_task(&id).unwrap();
        assert_eq!(db.recent_feedback(None, 10).len(), 1);
        db.add_feedback(&id, "testing", "tester", "test", "x", "y")
            .unwrap();
        let testing = db.recent_feedback(Some("testing"), 10);
        assert_eq!(testing.len(), 1);
        assert_eq!(testing[0].role, "tester");
        assert_eq!(db.recent_feedback(None, 10)[0].phase, "testing");
    }

    #[test]
    fn session_log_survives_task_delete() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("orchestra.db");
        let mut db = Db::open(&path).unwrap();
        let id = db
            .create_task("o1", "default", IngestKind::Feature, "plan", None)
            .unwrap()
            .id;
        db.add_member(&id, "w1", Role::Implementer).unwrap();
        db.set_transcript("w1", "/x.jsonl").unwrap();
        db.delete_task(&id).unwrap();
        let want = vec![
            ("o1".to_string(), Role::Orchestrator, None),
            (
                "w1".to_string(),
                Role::Implementer,
                Some("/x.jsonl".to_string()),
            ),
        ];
        assert_eq!(db.session_log_for(&id), want);
        drop(db);
        assert_eq!(Db::open(&path).unwrap().session_log_for(&id), want);
    }

    #[test]
    fn find_tasks_by_prefix() {
        let mut db = Db::open_in_memory().unwrap();
        let a = db
            .create_task("a", "default", IngestKind::Feature, "plan", None)
            .unwrap()
            .id;
        let b = db
            .create_task("b", "default", IngestKind::Feature, "plan", None)
            .unwrap()
            .id;
        assert_eq!(db.find_tasks(&a)[0].id, a);
        // UUID v7 ids made in the same millisecond share their first 8
        // characters, so use the distinct tail of each id's prefix.
        let prefix = |id: &str, other: &str| {
            let n = id
                .chars()
                .zip(other.chars())
                .take_while(|(x, y)| x == y)
                .count();
            id[..(n + 1).max(8)].to_string()
        };
        let found = db.find_tasks(&prefix(&b, &a));
        assert_eq!((found.len(), &found[0].id), (1, &b));
        assert!(db.find_tasks("abc").is_empty());
    }

    #[test]
    fn phase_defaults_roundtrip() {
        let db = Db::open_in_memory().unwrap();
        assert!(db.phase_target("default", "plan").is_none());
        let t = Target {
            backend: Backend::Pi,
            model: Some("google-vertex/gemini-4-neon".into()),
        };
        db.set_phase_target("plan", &t).unwrap();
        assert_eq!(db.phase_target("default", "plan"), Some(t));
    }

    #[test]
    fn project_models_win_over_the_phase() {
        let db = Db::open_in_memory().unwrap();
        db.ensure_project("web").unwrap();
        let (shared, own) = (Target::parse("claude:opus"), Target::parse("claude:haiku"));
        db.set_phase_target("plan", shared.as_ref().unwrap())
            .unwrap();
        assert_eq!(db.phase_target("web", "plan"), shared);
        db.set_project_model("web", "plan", own.as_ref()).unwrap();
        assert_eq!(db.phase_target("web", "plan"), own);
        assert_eq!(db.phase_target("web", "testing"), None);
        assert_eq!(db.phase_target("default", "plan"), shared);
        assert_eq!(
            db.read_board().unwrap().project_models,
            HashMap::from([(
                "web".to_string(),
                BTreeMap::from([("plan".to_string(), own.clone().unwrap())])
            )])
        );
        db.set_project_model("web", "plan", None).unwrap();
        assert_eq!(db.phase_target("web", "plan"), shared);
        assert!(db.project_models().is_empty());
        assert!(db.set_project_model("gone", "plan", own.as_ref()).is_err());
        assert!(db.set_project_model("web", "gone", own.as_ref()).is_err());
        assert!(db.project_models().is_empty());
    }

    #[test]
    fn deleting_a_project_or_phase_drops_its_models() {
        let mut db = Db::open_in_memory().unwrap();
        let own = Target::parse("claude:haiku");
        db.ensure_project("web").unwrap();
        db.set_project_model("web", "plan", own.as_ref()).unwrap();
        db.delete_project("web").unwrap();
        db.ensure_project("web").unwrap();
        assert!(db.project_models().is_empty());
        let testing = db.phases().get("testing").unwrap().clone();
        db.set_project_model("web", "testing", own.as_ref())
            .unwrap();
        db.delete_phase("testing").unwrap();
        db.insert_phase(&testing, 3).unwrap();
        assert!(db.project_models().is_empty());
    }

    #[test]
    fn an_older_database_gets_project_models() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("orchestra.db");
        let opus = Target::parse("claude:opus");
        let id = {
            let mut db = Db::open(&path).unwrap();
            db.set_phase_target("plan", opus.as_ref().unwrap()).unwrap();
            db.set_project_mode("default", Mode::Autopilot).unwrap();
            let t = db
                .create_task("s1", "default", IngestKind::Feature, "plan", None)
                .unwrap();
            db.conn
                .execute_batch("DROP TABLE project_phase_models")
                .unwrap();
            t.id
        };
        let db = Db::open(&path).unwrap();
        assert_eq!(db.phase_target("default", "plan"), opus);
        assert_eq!(db.project_mode("default"), Mode::Autopilot);
        assert!(db.load_tasks().contains_key(&id));
        assert!(db.try_project_models().unwrap().is_empty());
        let own = Target::parse("codex");
        db.set_project_model("default", "plan", own.as_ref())
            .unwrap();
        assert_eq!(db.phase_target("default", "plan"), own);
    }

    #[test]
    fn task_target_roundtrip() {
        let mut db = Db::open_in_memory().unwrap();
        let id = db
            .create_task("s1", "default", IngestKind::Feature, "plan", None)
            .unwrap()
            .id;
        assert_eq!(db.task_target(&id), None);
        for spec in ["pi:sail/deepseek-ai/X", "claude:opus"] {
            let t = Target::parse(spec).unwrap();
            db.set_task_target(&id, Some(&t)).unwrap();
            assert_eq!(db.task_target(&id), Some(t.clone()));
            assert_eq!(
                db.read_board().unwrap().models,
                HashMap::from([(id.clone(), t)])
            );
        }
        db.set_task_target(&id, None).unwrap();
        assert_eq!(db.task_target(&id), None);
        db.set_task_target(&id, Target::parse("claude").as_ref())
            .unwrap();
        db.delete_task(&id).unwrap();
        assert_eq!(db.task_target(&id), None);
    }

    #[test]
    fn rename_project_moves_everything() {
        let mut db = Db::open_in_memory().unwrap();
        let mut ids = Vec::new();
        for s in ["o1", "o2"] {
            let t = db
                .create_task(s, "web", IngestKind::Feature, "plan", None)
                .unwrap();
            ids.push(t.id);
        }
        db.move_phase(&ids[1], "plan", "done", None).unwrap();
        db.conn
            .execute("UPDATE tasks SET updated_at = 7", [])
            .unwrap();
        db.set_lead("web", "s1", "/r").unwrap();
        db.set_project_mode("web", Mode::Autopilot).unwrap();
        let own = Target::parse("claude:haiku");
        db.set_project_model("web", "plan", own.as_ref()).unwrap();
        assert_eq!(db.rename_project("web", "site", false, || Ok(())), Ok(2));
        assert_eq!(db.list_projects(), ["default", "site"]);
        let tasks = db.load_tasks();
        for id in &ids {
            assert_eq!(tasks[id].project, "site");
            assert_eq!(tasks[id].updated_at, 7);
        }
        let lead = db.lead("site").unwrap();
        assert_eq!((lead.session_id.as_str(), lead.repo.as_str()), ("s1", "/r"));
        assert!(db.lead("web").is_none());
        assert_eq!(db.lead_of_session("s1").as_deref(), Some("site"));
        assert_eq!(db.project_mode("site"), Mode::Autopilot);
        assert_eq!(db.phase_target("site", "plan"), own);
        assert!(!db.project_models().contains_key("web"));
    }

    #[test]
    fn rename_project_refusals() {
        let mut db = Db::open_in_memory().unwrap();
        let id = db
            .create_task("o1", "web", IngestKind::Feature, "plan", None)
            .unwrap()
            .id;
        db.set_lead("web", "s1", "/r").unwrap();
        db.set_project_mode("web", Mode::Autopilot).unwrap();
        db.ensure_project("site").unwrap();
        let mut refused = |old: &str, new: &str| {
            db.rename_project(old, new, false, || panic!("the session must not move"))
                .unwrap_err()
        };
        assert!(refused("nope", "x").contains("no project named"));
        assert!(refused("default", "x").contains("cannot be renamed"));
        assert!(refused("web", "default").contains("cannot be renamed"));
        let err = refused("web", "site");
        assert!(
            err.contains("already exists") && err.contains("--merge"),
            "{err}"
        );
        let err = db.rename_project("web", "new", false, || Err("boom".into()));
        assert_eq!(err, Err("boom".into()));
        assert_eq!(db.list_projects(), ["default", "site", "web"]);
        assert_eq!(db.load_tasks()[&id].project, "web");
        assert_eq!(db.lead("web").unwrap().session_id, "s1");
        assert_eq!(db.project_mode("web"), Mode::Autopilot);
    }

    #[test]
    fn rename_project_merges() {
        let mut db = Db::open_in_memory().unwrap();
        for (s, p) in [("o1", "web"), ("o2", "site")] {
            db.create_task(s, p, IngestKind::Feature, "plan", None)
                .unwrap();
        }
        db.set_lead("web", "s1", "/r").unwrap();
        db.set_lead("site", "", "/other").unwrap();
        db.set_project_mode("site", Mode::Autopilot).unwrap();
        for (project, phase, spec) in [
            ("web", "plan", "claude:opus"),
            ("site", "plan", "claude:haiku"),
            ("site", "review", "codex"),
        ] {
            db.set_project_model(project, phase, Target::parse(spec).as_ref())
                .unwrap();
        }
        assert_eq!(db.rename_project("web", "site", true, || Ok(())), Ok(1));
        assert_eq!(db.load_tasks().len(), 2);
        assert!(db.load_tasks().values().all(|t| t.project == "site"));
        let lead = db.lead("site").unwrap();
        assert_eq!((lead.session_id.as_str(), lead.repo.as_str()), ("s1", "/r"));
        assert_eq!(db.project_mode("site"), Mode::Autopilot);
        assert_eq!(db.list_projects(), ["default", "site"]);
        assert_eq!(
            db.phase_target("site", "plan"),
            Target::parse("claude:opus")
        );
        assert_eq!(db.phase_target("site", "review"), Target::parse("codex"));
        assert!(!db.project_models().contains_key("web"));
    }

    #[test]
    fn tables_with_a_project_column() {
        let db = Db::open_in_memory().unwrap();
        let mut stmt = db
            .conn
            .prepare(
                "SELECT m.name FROM sqlite_master m JOIN pragma_table_info(m.name) c
                 WHERE m.type = 'table' AND c.name = 'project' ORDER BY m.name",
            )
            .unwrap();
        let tables: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            tables,
            [
                "project_leads",
                "project_modes",
                "project_phase_models",
                "tasks"
            ],
            "a new table names projects: handle it in rename_project and delete_project"
        );
    }
}
