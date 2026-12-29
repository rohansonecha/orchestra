// task.rs — Kanban tasks as units of work: roles of the sessions in a task,
// moves between phases, worker sessions, and the `orchestra task` CLI.

use std::path::{Path, PathBuf};

use crate::app::{pane_state, PaneState};
use crate::commands;
use crate::config::Config;
use crate::db::{Db, Mode, RohanMessage, TaskRecord, WorkerBrief};
use crate::docs::{self, DocSpec};
use crate::docwatch::{Wait, WaitState};
use crate::install_wait::{InstallState, InstallWait};
use crate::message::Message;
use crate::outbox::{self, Told};
use crate::paths;
use crate::phases::Phases;
use crate::promote;
use crate::repo;
use crate::session::{self, Session};
use crate::spawn;
use crate::switch::{self, Target};

/// The part a session plays in a Kanban task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    Orchestrator,
    Implementer,
    Tester,
    Reviewer,
}

impl Role {
    pub const ALL: [Role; 4] = [
        Role::Orchestrator,
        Role::Implementer,
        Role::Tester,
        Role::Reviewer,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Orchestrator => "orchestrator",
            Self::Implementer => "implementer",
            Self::Tester => "tester",
            Self::Reviewer => "reviewer",
        }
    }

    /// Exact role names only, ignoring case and surrounding spaces.
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim().to_ascii_lowercase();
        Self::ALL.into_iter().find(|r| r.as_str() == s)
    }

    /// The document that briefs a worker in this role.
    pub fn brief_doc(self) -> Option<&'static str> {
        match self {
            Self::Orchestrator => None,
            Self::Implementer => Some("impl-plan"),
            Self::Tester => Some("test-plan"),
            Self::Reviewer => Some("review"),
        }
    }

    /// The document this role works from: the plan for the orchestrator,
    /// else its brief. The only place that maps roles to documents; roles
    /// map to phases through the phases' `worker` attribute (Phases::of_role).
    pub fn doc(self) -> &'static DocSpec {
        let key = self.brief_doc().unwrap_or("plan");
        docs::spec(key).expect("every role's document exists")
    }
}

/// The two points where Rohan approves: after the plan, before merging.
/// Which phases need them is the `approval` attribute of each phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalPoint {
    Plan,
    Merge,
}

impl ApprovalPoint {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Merge => "merge",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "plan" => Some(Self::Plan),
            "merge" => Some(Self::Merge),
            _ => None,
        }
    }
}

/// How a piece of feedback could be right by default next time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixKind {
    Ci,
    Test,
    Template,
    Instruction,
    Design,
    None,
}

impl FixKind {
    pub const ALL: [FixKind; 6] = [
        FixKind::Ci,
        FixKind::Test,
        FixKind::Template,
        FixKind::Instruction,
        FixKind::Design,
        FixKind::None,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ci => "ci",
            Self::Test => "test",
            Self::Template => "template",
            Self::Instruction => "instruction",
            Self::Design => "design",
            Self::None => "none",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim().to_ascii_lowercase();
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }
}

/// Who asked for an action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Caller {
    /// Rohan, from "TUI", "PWA", "web GUI" or "shell".
    Human(&'static str),
    /// A session of the task, in this role.
    Member(Role),
    /// A project orchestrator (lead.rs), of any project; the String is its own project.
    Lead(String),
    /// The orchestrator of a task this one is a sub-task of, directly or
    /// further up; the String is that task's id. It moves and approves this
    /// task under the rules of its own card, and nothing else.
    Parent(String),
    /// A session that is not part of the task.
    Outsider,
}

/// The result of a move.
#[derive(Debug)]
pub struct Moved {
    /// The new phase's key.
    pub to: String,
    /// Phase labels at the time of the move.
    pub from_label: String,
    pub to_label: String,
    pub title: String,
    /// (orchestrator, text) to send when Rohan moved the task.
    pub notice: Option<(Session, String)>,
    /// (project orchestrator, text) to send when the task reached the last
    /// phase and its project has an orchestrator.
    pub lead_notice: Option<(Session, String)>,
    /// (the parent task's orchestrator, text) to send when a sub-task
    /// reached the last phase and its parent has not.
    pub parent_notice: Option<(Session, String)>,
    /// tmux names of agents stopped because their work is done (cleanup.rs).
    pub stopped: Vec<String>,
    /// The orchestrator of a task that left the last phase, when its agent
    /// does not run or a cleanup may stop it: start it (`wake`, or the board's
    /// own way) before the notices are sent.
    pub wake: Option<Session>,
}

/// Who may move a task's card and approve its gates: whoever drives it, and
/// the orchestrator of a task above it.
pub(crate) fn may_move(caller: &Caller, task_id: &str) -> Result<(), String> {
    match caller {
        Caller::Parent(_) => Ok(()),
        other => may_drive(other, task_id),
    }
}

/// Only Rohan and the orchestrator drive a task.
pub fn may_drive(caller: &Caller, task_id: &str) -> Result<(), String> {
    match caller {
        Caller::Human(_) | Caller::Member(Role::Orchestrator) => Ok(()),
        Caller::Member(r) => Err(format!("only the orchestrator can do that; this session is the task's {}", r.as_str())),
        Caller::Lead(_) => Err("the project orchestrator does not drive tasks; relay Rohan's words with: orchestra project tell <task> \"<his words>\"".into()),
        Caller::Parent(_) => Err("a parent task's orchestrator only moves and approves its sub-tasks; the sub-task's own orchestrator does the rest".into()),
        Caller::Outsider => Err(format!("this session is not part of task {task_id}")),
    }
}

/// Any member of the task, or Rohan. Used only by `feedback add`.
pub fn is_member(caller: &Caller, task_id: &str) -> Result<(), String> {
    match caller {
        Caller::Human(_) | Caller::Member(_) | Caller::Lead(_) => Ok(()),
        Caller::Parent(_) | Caller::Outsider => {
            Err(format!("this session is not part of task {task_id}"))
        }
    }
}

/// The message the orchestrator gets when someone else moves its task: Rohan,
/// himself or through the project orchestrator, or a parent task's orchestrator.
pub fn move_notice(
    from_label: &str,
    to_label: &str,
    caller: &Caller,
    said: Option<&str>,
    orchestrator: Option<&Session>,
) -> Option<(Session, String)> {
    match (caller, orchestrator) {
        (Caller::Human(_), Some(o)) => Some((
            o.clone_for_read(),
            format!(
                "[orchestra] Rohan moved this task from {from_label} to {to_label}. Run orchestra task status, then carry on from the {to_label} phase."
            ),
        )),
        (Caller::Lead(p), Some(o)) => Some((
            o.clone_for_read(),
            format!(
                "[orchestra] Rohan, via the {p} project orchestrator: \"{}\". He moved this task from {from_label} to {to_label}. Run orchestra task status, then carry on from the {to_label} phase.",
                said.unwrap_or("")
            ),
        )),
        (Caller::Parent(p), Some(o)) => Some((
            o.clone_for_read(),
            format!(
                "[orchestra] The orchestrator of the parent task {} moved this task from {from_label} to {to_label}. Run orchestra task status, then carry on from the {to_label} phase.",
                short_id(p)
            ),
        )),
        _ => None,
    }
}

/// Move a task to another phase. The TUI, the PWA and `orchestra task move`
/// all go through here. An orchestrator needs an unused approval for every
/// gate the move passes (`Phases::gates`); a move Rohan makes counts as his
/// approval.
pub fn move_task(db: &mut Db, task_id: &str, to: &str, caller: &Caller) -> Result<Moved, String> {
    move_task_said(db, task_id, to, caller, None)
}

/// `move_task` with Rohan's words (`said`). A project orchestrator may move
/// any task only with them, and is trusted to quote him. The task's
/// orchestrator passes a gate with an unused approval, on autopilot, or in
/// the loop when `said` equals a message Rohan sent to the task
/// (`rohans_words`). His words are recorded as the approval for every gate
/// passed with them, like a card he moves himself, so no separate
/// `orchestra task approve` is needed. The orchestrator of a parent task
/// follows the same rules, under the mode of the sub-task it moves; it may
/// also quote a message Rohan sent to its own task. Every gate is checked before the move.
pub fn move_task_said(
    db: &mut Db,
    task_id: &str,
    to: &str,
    caller: &Caller,
    said: Option<&str>,
) -> Result<Moved, String> {
    move_task_with(db, task_id, to, caller, said, commands::agent_alive)
}

/// `move_task_said`; `alive` as `commands::agent_alive` (tests).
fn move_task_with(
    db: &mut Db,
    task_id: &str,
    to: &str,
    caller: &Caller,
    said: Option<&str>,
    alive: impl Fn(&str) -> bool,
) -> Result<Moved, String> {
    let said = said.map(str::trim).filter(|s| !s.is_empty());
    let task = db
        .task(task_id)
        .ok_or_else(|| format!("no task {task_id}"))?;
    let phases = db.phases();
    let to = phases
        .get(to)
        .ok_or_else(|| format!("unknown phase: {to}"))?;
    if to.key == task.phase {
        return Err(format!("the task is already in {}", to.label));
    }
    match caller {
        Caller::Lead(_) if said.is_none() => {
            return Err("a project orchestrator moves a card only when Rohan asks: pass --said \"<his words, quoted exactly>\"".into())
        }
        Caller::Lead(_) => {}
        other => may_move(other, task_id)?,
    }
    let gates = phases.gates(&task.phase, &to.key);
    let mut approvals = Vec::new();
    let mut quoted: Vec<(ApprovalPoint, RohanMessage)> = Vec::new();
    if matches!(
        caller,
        Caller::Member(Role::Orchestrator) | Caller::Parent(_)
    ) {
        let mode = db.task_mode(task_id);
        for g in &gates {
            if let Some(a) = db.unused_approval(task_id, g.as_str()) {
                approvals.push(a.id);
            } else if mode.mode == Mode::Autopilot {
                // On autopilot the orchestrator passes the approval points
                // itself; the approval row records that, and the words that
                // set autopilot.
                let id = db
                    .record_approval(task_id, g.as_str(), &autopilot_said(&mode, caller), false)
                    .map_err(|e| format!("task DB write failed: {e}"))?;
                approvals.push(id);
            } else if said.is_some() {
                quoted.push((*g, rohans_words(db, task_id, *g, said, caller)?));
            } else {
                return Err(match g {
                    ApprovalPoint::Plan => "Rohan has not approved the plan. Ask him at approval point (a), then run: orchestra task approve plan --said \"<his words>\". If Rohan asked you to move the card, run: orchestra task move <phase> --said \"<his words, a whole message quoted exactly>\"".to_string(),
                    ApprovalPoint::Merge => "Rohan has not approved the merge. Ask him at approval point (b), then run: orchestra task approve merge --said \"<his words>\". If Rohan asked you to move the card, run: orchestra task move <phase> --said \"<his words, a whole message quoted exactly>\"".to_string(),
                });
            }
        }
    }
    let orch = db
        .orchestrator_of(task_id)
        .and_then(|id| spawn::find_session(&id));
    let label = orch.as_ref().map(|s| {
        Target {
            backend: s.backend,
            model: s.model.clone(),
        }
        .label()
    });
    let title = orch
        .as_ref()
        .map(|s| s.display_title())
        .unwrap_or_else(|| task_id.to_string());
    db.move_phase(task_id, &task.phase, &to.key, label.as_deref())
        .map_err(|e| format!("phase move failed: {e}"))?;
    for id in approvals {
        let _ = db.use_approval(id);
    }
    for (g, m) in &quoted {
        let by = match caller {
            Caller::Parent(_) => "the parent task's orchestrator",
            _ => "the orchestrator",
        };
        let said = format!("{} (moved by {by})", words_said(m));
        let _ = db.record_approval(task_id, g.as_str(), &said, true);
        let _ = db.use_rohan_message(m.id, g.as_str());
    }
    match caller {
        Caller::Human(src) => {
            for g in &gates {
                let _ = db.record_approval(
                    task_id,
                    g.as_str(),
                    &format!("moved by Rohan in the {src}"),
                    true,
                );
            }
        }
        Caller::Lead(p) => {
            for g in &gates {
                let _ = db.record_approval(
                    task_id,
                    g.as_str(),
                    &format!(
                        "\"{}\" (moved by the {p} project orchestrator)",
                        said.unwrap_or("")
                    ),
                    true,
                );
            }
        }
        _ => {}
    }
    let stopped = crate::cleanup::after_move(db, task_id, &to.key);
    let mut wake = None;
    if phases.is_last(&task.phase) {
        // Reopened: clean it again when it next reaches Done.
        let _ = db.clear_cleanup(task_id);
        // A cleanup at work may be about to stop an agent that still runs, or
        // have started its pane only to fetch files. One that starts from now
        // on finds the task moved.
        let cleaning = matches!(crate::folder::lock_task(task_id), Ok(None));
        wake = orch
            .as_ref()
            .filter(|o| cleaning || !alive(&o.name))
            .map(Session::clone_for_read);
    }
    let from_label = phases.label(&task.phase).to_string();
    let notice = move_notice(
        &from_label,
        &to.label,
        caller,
        said,
        // A finished task's stopped orchestrator has nothing left to do.
        orch.as_ref()
            .filter(|o| !phases.is_last(&to.key) || alive(&o.name)),
    );
    let lead_notice = if phases.is_last(&to.key) && lead_hears_done(caller, &task.project) {
        crate::lead::session(db, &task.project).map(|l| (l, crate::lead::done_text(&title)))
    } else {
        None
    };
    let parent_notice = task
        .parent_id
        .as_deref()
        .filter(|_| phases.is_last(&to.key))
        .and_then(|id| db.task(id))
        .filter(|parent| !phases.is_last(&parent.phase))
        .filter(|parent| parent_hears_done(caller, &parent.id))
        .and_then(|parent| orchestrator_session(db, &parent.id))
        .map(|o| (o, subtask_done_text(&title, task_id)));
    Ok(Moved {
        to: to.key.clone(),
        from_label,
        to_label: to.label.clone(),
        title,
        notice,
        lead_notice,
        parent_notice,
        stopped,
        wake,
    })
}

/// Start the orchestrator in `Moved::wake`, so that the notice reaches it.
/// Returns what Rohan should know when that fails; one that still runs is left
/// alone. Waits for a cleanup of its task and for git: not on the UI thread.
pub fn wake(orch: &mut Session) -> Option<String> {
    // Also waits for the end of its Sailbox.
    let _delivery = commands::delivery_lock(&orch.name);
    let e = session::resume(orch).err()?;
    Some(format!("the orchestrator is stopped ({e})"))
}

/// What a parent's orchestrator is told when a sub-task is done.
fn subtask_done_text(title: &str, task_id: &str) -> String {
    format!(
        "[orchestra] Your sub-task \"{title}\" ({}) reached Done. Run orchestra task status to see the others.",
        short_id(task_id)
    )
}

/// Whether two texts say the same, ignoring case, spacing, the kind of
/// quotes, and quotes, `.` and `!` around the whole text. A part of a message
/// is not the same: "merge" is in "do not merge yet". Images attached to a
/// message do not count.
fn same_words(a: &str, b: &str) -> bool {
    let norm = |s: &str| {
        let s = crate::uploads::without_images(s)
            .replace(['\u{201c}', '\u{201d}'], "\"")
            .replace(['\u{2018}', '\u{2019}'], "'")
            .to_lowercase();
        let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
        s.trim_matches([' ', '"', '\'', '.', '!']).to_string()
    };
    let a = norm(a);
    !a.is_empty() && a == norm(b)
}

/// The newest message Rohan sent to the task at or after `since` that reads
/// `said` and was not used for `point` yet; else the messages that count. A
/// parent task's orchestrator may also quote a message Rohan sent to its own task.
pub(crate) fn quoted_message(
    db: &Db,
    task_id: &str,
    point: &str,
    since: u64,
    said: Option<&str>,
    caller: &Caller,
) -> Result<RohanMessage, Vec<RohanMessage>> {
    let mut messages = db.rohan_messages(task_id, point);
    if let Caller::Parent(own) = caller {
        messages.extend(db.rohan_messages(own, point));
    }
    messages.retain(|m| m.at >= since);
    said.and_then(|s| messages.iter().find(|m| same_words(&m.text, s)))
        .cloned()
        .ok_or(messages)
}

/// The message that approves `point` in the words `said` (`quoted_message`);
/// else why the approval is refused.
fn rohans_words(
    db: &Db,
    task_id: &str,
    point: ApprovalPoint,
    said: Option<&str>,
    caller: &Caller,
) -> Result<RohanMessage, String> {
    quoted_message(db, task_id, point.as_str(), 0, said, caller)
        .map_err(|messages| not_rohans_words(point, said, &messages))
}

/// Why `said` does not approve `point`, and which messages would.
fn not_rohans_words(point: ApprovalPoint, said: Option<&str>, messages: &[RohanMessage]) -> String {
    refused_words(
        &format!(
            "This task is in the loop, so only Rohan approves the {}.",
            point.as_str()
        ),
        " He can move the card on the board, answer in this task's chat on the board or phone, or answer the project orchestrator, which relays it. Text typed straight into the terminal is not recorded.",
        said,
        messages,
    )
}

/// Why `said` is not Rohan's approval: `why`, then `how` he can give it, then
/// the newest `messages` that can be quoted.
pub(crate) fn refused_words(
    why: &str,
    how: &str,
    said: Option<&str>,
    messages: &[RohanMessage],
) -> String {
    const SHOWN: usize = 3;
    const MAX_CHARS: usize = 300;
    let mut out = why.to_string();
    if let Some(s) = said {
        out.push_str(&format!(
            " He sent no message that reads \"{s}\" (quote a whole message, not a part)."
        ));
    }
    out.push_str(how);
    if !messages.is_empty() {
        out.push_str("\nMessages from him that you can quote, if one is his approval:");
    }
    for m in messages.iter().take(SHOWN) {
        let line = m.text.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut text: String = line.chars().take(MAX_CHARS).collect();
        if text.len() < line.len() {
            text.push('…');
        }
        out.push_str(&format!("\n  \"{text}\" ({})", m.via));
    }
    out
}

/// A message as the `said` of an approval.
pub(crate) fn words_said(m: &RohanMessage) -> String {
    format!("\"{}\" ({})", m.text, m.via)
}

/// Record an approval at `point`, for a later move to use. Rohan needs no
/// `said`. For the task's orchestrator it must equal a message Rohan sent to
/// the task; on autopilot it is ignored, and the words that set autopilot are
/// recorded instead. A parent task's orchestrator approves in the same way.
pub fn approve(
    db: &Db,
    task_id: &str,
    point: ApprovalPoint,
    said: Option<&str>,
    caller: &Caller,
) -> Result<(), String> {
    may_move(caller, task_id)?;
    let said = said.map(str::trim).filter(|s| !s.is_empty());
    let record = |text: &str| {
        db.record_approval(task_id, point.as_str(), text, false)
            .map(|_| ())
            .map_err(|e| format!("task DB write failed: {e}"))
    };
    if let Caller::Human(src) = caller {
        return match said {
            Some(s) => record(s),
            None => record(&format!("approved by Rohan in the {src}")),
        };
    }
    let mode = db.task_mode(task_id);
    if mode.mode == Mode::Autopilot {
        if db.unused_approval(task_id, point.as_str()).is_some() {
            return Ok(());
        }
        return record(&autopilot_said(&mode, caller));
    }
    let m = rohans_words(db, task_id, point, said, caller)?;
    record(&words_said(&m))?;
    db.use_rohan_message(m.id, point.as_str())
        .map_err(|e| format!("task DB write failed: {e}"))
}

/// The `said` of an approval given on autopilot by the task's orchestrator,
/// or by a parent task's.
pub(crate) fn autopilot_said(mode: &crate::db::ModeRow, caller: &Caller) -> String {
    let when = if mode.set_at > 0 {
        format!(" at {}", local_time(mode.set_at))
    } else {
        String::new()
    };
    let by = match caller {
        Caller::Parent(_) => ", passed by the parent task's orchestrator",
        _ => "",
    };
    format!("autopilot (set{when}: \"{}\"){by}", mode.said)
}

/// Switch a task between in the loop and autopilot. Rohan may set either;
/// the task's orchestrator and its project's orchestrator may turn autopilot
/// on only by quoting him (`said`), and may always go back to the loop.
/// Returns what to print and, when Rohan or the project orchestrator made the
/// change, a notice for the task's orchestrator.
pub fn set_mode(
    db: &Db,
    task_id: &str,
    mode: Mode,
    said: Option<&str>,
    caller: &Caller,
) -> Result<(String, Option<(Session, String)>), String> {
    match caller {
        Caller::Human(_) | Caller::Member(Role::Orchestrator) | Caller::Lead(_) => {}
        other => may_drive(other, task_id)?,
    }
    let said = said.map(str::trim).filter(|s| !s.is_empty());
    let said = match (caller, said) {
        (_, Some(s)) => s.to_string(),
        (Caller::Human(src), None) => format!("set by Rohan in the {src}"),
        (Caller::Lead(p), None) if mode == Mode::Loop => {
            format!("the {p} project orchestrator went back to the loop")
        }
        (_, None) if mode == Mode::Loop => "the orchestrator went back to the loop".to_string(),
        _ => return Err("turning autopilot on needs --said \"<Rohan's words>\"".into()),
    };
    db.set_task_mode(task_id, mode, &said)
        .map_err(|e| format!("task DB write failed: {e}"))?;
    let who = match caller {
        Caller::Human(_) => Some("Rohan"),
        Caller::Lead(_) => Some("the project orchestrator"),
        _ => None,
    };
    let notice = who.and_then(|who| {
        orchestrator_session(db, task_id).map(|o| {
            let text = match mode {
                Mode::Autopilot => format!("[orchestra] {who} switched this task to autopilot: pass the approval points yourself (orchestra records the approval), tell him in one line at each, and carry on. Still stop for anything irreversible or outside the repo, and when a worker is blocked twice."),
                Mode::Loop => format!("[orchestra] {who} switched this task to in the loop: stop and ask him at each approval point again."),
            };
            (o, text)
        })
    });
    Ok((format!("This task is now {}.", mode.label()), notice))
}

/// Rohan, the task's orchestrator and a project orchestrator may set the
/// task's model.
fn may_set_model(caller: &Caller, task_id: &str) -> Result<(), String> {
    match caller {
        Caller::Human(_) | Caller::Lead(_) | Caller::Member(Role::Orchestrator) => Ok(()),
        other => may_drive(other, task_id),
    }
}

/// Set the model sessions of the task start on from now on (None: each
/// phase's model). Sessions already started keep theirs; the text to print
/// names them.
pub(crate) fn set_model(
    db: &Db,
    task_id: &str,
    target: Option<Target>,
    who: &Caller,
) -> Result<String, String> {
    may_set_model(who, task_id)?;
    db.set_task_target(task_id, target.as_ref())
        .map_err(|e| format!("task DB write failed: {e}"))?;
    let Some(target) = target else {
        return Ok(
            "Sessions of this task started from now on use their phase's model.".to_string(),
        );
    };
    let mut out = format!(
        "Sessions of this task started from now on use {}.",
        target.label()
    );
    if let Some(line) = keep_line(db, task_id, &target) {
        out.push_str(&format!("\n{line}"));
    }
    Ok(out)
}

/// The sessions of the task that run on another model than `target`, as one
/// line to print; None when there are none.
fn keep_line(db: &Db, task_id: &str, target: &Target) -> Option<String> {
    let keep: Vec<String> = db
        .members_of(task_id)
        .iter()
        .filter_map(|m| {
            let s = spawn::find_session(&m.session_id)?;
            let has = Target {
                backend: s.backend,
                model: s.model.clone(),
            };
            (has != *target).then(|| format!("{} {} ({})", m.role.as_str(), s.name, has.label()))
        })
        .collect();
    (!keep.is_empty()).then(|| {
        format!(
            "These keep their model: {}. A worker keeps it when it gets another brief; start a new one with --parallel, or change a session with /switch on the board.",
            keep.join(", ")
        )
    })
}

/// After a plan approval: when Rohan has approved several plans in a row
/// in `project` as they were, suggest making autopilot its default.
pub fn autopilot_suggestion(db: &Db, project: &str) -> Option<String> {
    const STREAK: usize = 3;
    if db.project_mode(project) == Mode::Autopilot {
        return None;
    }
    let n = db.unchanged_plan_streak(project);
    (n >= STREAK).then(|| {
        format!(
            "Rohan approved the last {n} plans in {project} without feedback. Suggest to him in one line: new {project} tasks could start on autopilot (he runs: orchestra task mode --project {project} autopilot)."
        )
    })
}

/// Send the task's orchestrator a notice; returns what to print.
fn tell_orchestrator(db: &Db, n: &(Session, String)) -> String {
    match outbox::notify(db, &n.0, &n.1) {
        Told::Sent => "Told the orchestrator.".into(),
        Told::Held => {
            "Held for the orchestrator (not running): it gets this when it next runs.".into()
        }
        Told::Failed(e) => format!("Not confirmed by the orchestrator: {e}"),
    }
}

/// What to print when `project`'s orchestrator runs but cannot take a notice.
pub fn held_on_question(project: &str) -> String {
    format!("Held for the {project} orchestrator: it is asking a question; it gets this once that is answered.")
}

/// `tell_orchestrator` for the orchestrator of `project`.
fn tell_project_orchestrator(db: &Db, project: &str, n: &(Session, String)) -> String {
    match outbox::notify(db, &n.0, &n.1) {
        Told::Sent => "Told the project orchestrator.".into(),
        Told::Held if commands::agent_alive(&n.0.name) => held_on_question(project),
        Told::Held => "Queued for the project orchestrator: orchestra is starting it.".into(),
        Told::Failed(e) => format!("Not confirmed by the project orchestrator: {e}"),
    }
}

/// `tell_orchestrator` for the orchestrator of the parent task.
fn tell_parent(db: &Db, n: &(Session, String)) -> String {
    match outbox::notify(db, &n.0, &n.1) {
        Told::Sent => "Told the parent task's orchestrator.".into(),
        Told::Held => {
            "Held for the parent task's orchestrator (not running): it gets this when it next runs."
                .into()
        }
        Told::Failed(e) => format!("Not confirmed by the parent task's orchestrator: {e}"),
    }
}

/// Instructions for the orchestrator, added to its system prompt.
pub const ORCHESTRATOR_NOTE: &str = include_str!("../templates/roles/orchestrator.md");

/// The orchestrator's instructions with the current phase table filled in.
pub fn orchestrator_note(phases: &Phases) -> String {
    ORCHESTRATOR_NOTE.replace("{{PHASES}}", &phases.flow_text())
}

/// Role instructions for a worker's first prompt.
pub fn worker_note(role: Role) -> &'static str {
    match role {
        Role::Orchestrator => "",
        Role::Implementer => include_str!("../templates/roles/implementer.md"),
        Role::Tester => include_str!("../templates/roles/tester.md"),
        Role::Reviewer => include_str!("../templates/roles/reviewer.md"),
    }
}

/// A worker's first prompt: its role note, then where its brief is.
pub fn worker_prompt(role: Role, title: &str, task_id: &str, brief: &Path) -> String {
    format!(
        "{}\n---\n\nYou are the {} of the orchestra task \"{title}\" (task id {task_id}).\nYour brief: {}\nTask documents: {}\nRead your brief in full before you start. You do not see the orchestrator's conversation.\n",
        worker_note(role),
        role.as_str(),
        brief.display(),
        paths::task_dir(task_id).display()
    )
}

/// A session that `start_worker` started, and its card when it has its own.
#[derive(Debug)]
pub struct Fresh {
    pub session: Session,
    pub card: Option<promote::Card>,
}

/// What `start_worker` did.
#[derive(Debug)]
pub enum Started {
    /// A new session was started with the brief in its first prompt.
    New(Fresh),
    /// The role's running agent was sent the brief.
    Sent(Session),
    /// The role's stopped agent was resumed and sent the brief.
    Resumed(Session),
    /// The role's stopped agent could not be resumed (`why`), so a new
    /// session, without its conversation, was started with the brief.
    Replaced {
        new: Fresh,
        old: Box<Session>,
        why: String,
    },
}

impl Started {
    /// The worker's session.
    pub fn session(&self) -> &Session {
        match self {
            Self::New(f) | Self::Replaced { new: f, .. } => &f.session,
            Self::Sent(s) | Self::Resumed(s) => s,
        }
    }
}

/// The message that hands a reused worker its (changed) brief. A worker with
/// a worktree of its own does not see the parent's new commits.
pub fn worker_message(role: Role, brief: &Path, own_worktree: bool) -> String {
    let mut text = format!(
        "[orchestra] New work for you as the {}. Your brief: {}. It has changed since you last read it: read it again in full, then follow it and report through its status line.",
        role.as_str(),
        brief.display()
    );
    if own_worktree {
        text.push_str(" First get the parent's last commit, as your plan.md says.");
    }
    text
}

/// The member of `role` a task's work goes to: its newest live session,
/// else its newest session.
pub fn pick_worker(db: &Db, task_id: &str, role: Role) -> Option<Session> {
    let mut agents: Vec<Session> = db
        .members_of(task_id)
        .into_iter()
        .filter(|m| m.role == role)
        .filter_map(|m| spawn::find_session(&m.session_id))
        .collect();
    let i = agents
        .iter()
        .rposition(|s| session::tmux_alive(&s.name))
        .or(agents.len().checked_sub(1))?;
    Some(agents.swap_remove(i))
}

/// The worker of `role` that `brief` goes to: the session it was last
/// handed to, else `pick_worker`.
pub fn worker_for(db: &Db, task_id: &str, role: Role, brief: &Path) -> Option<Session> {
    let brief = std::fs::canonicalize(brief).unwrap_or_else(|_| brief.to_path_buf());
    db.worker_briefs(task_id)
        .into_iter()
        .find(|b| b.role == role && Path::new(&b.path) == brief)
        .and_then(|b| spawn::find_session(&b.session_id))
        .or_else(|| pick_worker(db, task_id, role))
}

/// The folder a new worker runs in: the orchestrator's, which must exist
/// and, unless `no_repo`, be in a git repo.
fn worker_dir(orch: &Session, no_repo: bool) -> Result<String, String> {
    let dir = Path::new(&orch.worktree_path);
    if !dir.is_dir() {
        return Err(format!(
            "the orchestrator's directory {} is gone; send the orchestrator a message, \
             which makes it again, then start the worker",
            orch.worktree_path
        ));
    }
    if !no_repo && !repo::is_inside_repo(dir) {
        return Err(format!(
            "the orchestrator {} runs in {}, which is not in a git repository, so the \
             worker would have no worktree. Start the task again with \
             orchestra spawn --repo <dir>, or pass --no-repo to run the worker there",
            orch.name, orch.worktree_path
        ));
    }
    Ok(orch.worktree_path.clone())
}

/// What `orchestra task worker start` was asked for.
pub struct WorkerStart<'a> {
    pub role: Role,
    /// All that a new worker is briefed by.
    pub brief: &'a Path,
    /// The worker's part of its title; None: `worker_title` picks it.
    pub title: Option<&'a str>,
    /// The model of a new worker; None: the task's, else the phase's.
    pub model: Option<&'a Target>,
    /// Start a new worker even when the role has one: then the new one is a
    /// sub-task with its own card.
    pub parallel: bool,
    /// Keep an extra worker on the task's own card.
    pub same_card: bool,
    /// Allow a new worker's directory to be outside a git repo.
    pub no_repo: bool,
    /// Run a new worker on a Sailbox; None: where its orchestrator runs.
    pub remote: Option<bool>,
}

/// Give a worker the brief. Unless `parallel`, the agent `worker_for` picks
/// is sent it, resumed first when stopped; otherwise (or when resuming
/// fails: `Started::Replaced`) a new session starts. The first of a role runs
/// on the task's card, in the orchestrator's worktree. An extra one gets its
/// own card and worktree, on a Sailbox too, unless `same_card`; a replacement goes where the old
/// one was, and on from its last commit.
pub fn start_worker(db: &mut Db, task_id: &str, w: &WorkerStart) -> Result<Started, String> {
    let role = w.role;
    if role == Role::Orchestrator {
        return Err(
            "the orchestrator plans the task; start an implementer, tester or reviewer".into(),
        );
    }
    let missing = || format!("brief {} is missing or empty", w.brief.display());
    let brief = std::fs::canonicalize(w.brief).map_err(|_| missing())?;
    if std::fs::metadata(&brief)
        .map(|m| !m.is_file() || m.len() == 0)
        .unwrap_or(true)
    {
        return Err(missing());
    }
    let orch = db
        .orchestrator_of(task_id)
        .and_then(|id| spawn::find_session(&id))
        .ok_or("the task has no orchestrator session")?;
    if !w.parallel {
        if let Some(mut s) = worker_for(db, task_id, role, &brief) {
            if w.model.is_some() {
                println!("--model ignored: reusing {}", s.name);
            }
            if w.title.is_some() {
                println!("--title ignored: reusing {}", s.name);
            }
            let message =
                Message::pasted(&worker_message(role, &brief, s.owned_worktree().is_some()));
            if commands::agent_alive(&s.name) {
                commands::send_or_resume(&mut s, &message)?;
                return Ok(Started::Sent(s));
            }
            match commands::resume_ready(&mut s) {
                Ok(()) => {
                    let state = std::sync::atomic::AtomicU8::new(commands::SEND_PENDING);
                    commands::resume_and_send(&mut s, &message, &state)?;
                    return Ok(Started::Resumed(s));
                }
                Err(why) => {
                    let from = db
                        .task_for_session(&s.id)
                        .filter(|(t, _)| t.id != task_id)
                        .map(|_| start_point(Some(&s), &orch));
                    let new = new_worker(db, task_id, w, &brief, &orch, from.as_ref(), s.remote)
                        .map_err(|e| format!("{why}; a new agent did not start either: {e}"))?;
                    return Ok(Started::Replaced {
                        new,
                        old: Box::new(s),
                        why,
                    });
                }
            }
        }
    }
    let remote = w.remote.unwrap_or(orch.remote && !w.no_repo);
    if remote && w.no_repo {
        return Err("a remote agent needs a git repository: drop --no-repo".into());
    }
    let apart = w.parallel && !w.same_card && pick_worker(db, task_id, role).is_some();
    let from = apart.then(|| start_point(None, &orch));
    new_worker(db, task_id, w, &brief, &orch, from.as_ref(), remote).map(Started::New)
}

/// `brief`, a watched document of the task whose directory is `dir`, was
/// handed to `role` again: if its wait was given up as stuck, watch it from `now` like after a
/// first notice. The row is not deleted: an old document would be ignored.
fn watch_again(db: &Db, task_id: &str, dir: &Path, role: Role, brief: &Path, now: u64) {
    let Ok(brief) = std::fs::canonicalize(brief) else {
        return;
    };
    let Some(docs::Watched { key, .. }) = docs::watched(dir, &db.worker_briefs(task_id))
        .into_iter()
        .find(|d| std::fs::canonicalize(&d.path).is_ok_and(|p| p == brief))
    else {
        return;
    };
    if let Some(w) = db.doc_wait(task_id, &key) {
        if w.role == role && w.state == WaitState::Stuck {
            let told = Wait {
                state: WaitState::Told,
                at: now,
                ..w
            };
            if let Err(e) = db.set_doc_wait(task_id, &key, &told) {
                eprintln!("{} is not watched again: {e}", docs::label(&key));
            }
        }
    }
}

/// A new worker's title: the task's, then `title`, else the role for a
/// task document, else the brief's file name without its extension.
fn worker_title(task: &str, role: Role, brief: &Path, title: Option<&str>) -> String {
    let given = title.map(str::trim).filter(|t| !t.is_empty());
    let is_doc = docs::DOCS
        .iter()
        .any(|d| brief.file_name().is_some_and(|n| n == d.file));
    let part = match (given, brief.file_stem()) {
        (Some(t), _) => t.to_string(),
        (None, Some(stem)) if !is_doc => stem.to_string_lossy().into_owned(),
        _ => role.as_str().to_string(),
    };
    format!("{task} · {part}")
}

/// Where a worker with its own card starts: at the last commit of `old`, the
/// worker it replaces, also when only its branch is left, else at the
/// orchestrator's last commit.
fn start_point(old: Option<&Session>, orch: &Session) -> promote::Start {
    if let Some(dir) = old.map(|s| PathBuf::from(&s.worktree_path)) {
        if dir.is_dir() {
            return promote::Start { dir, commit: None };
        }
    }
    let dir = PathBuf::from(&orch.worktree_path);
    let commit = old.and_then(|s| branch_commit(&dir, s.branch.as_deref()?));
    promote::Start { dir, commit }
}

/// The last commit of the local `branch` in the repo of `dir`, if it exists.
fn branch_commit(dir: &Path, branch: &str) -> Option<String> {
    let branch = format!("refs/heads/{branch}");
    crate::repo::git(dir, &["rev-parse", "--verify", "--quiet", &branch])
}

/// What to print about `card`, that of the replacement of `old`: where its
/// worktree starts, and what is left of `old`.
fn replaced_lines(db: &Db, task_id: &str, card: &promote::Card, old: &Session) -> Vec<String> {
    let name = &old.name;
    let mut lines = Vec::new();
    // Without a branch, neither of them has a worktree.
    if old.branch.is_some() {
        let on = card.commit.is_some() || card.from == Path::new(&old.worktree_path);
        lines.push(if on {
            format!("It starts at the last commit of {name}.")
        } else {
            format!("The commits of {name} are gone or were merged; it starts at your last commit.")
        });
    }
    let Some((old_task, _)) = db.task_for_session(&old.id) else {
        return lines;
    };
    let branch = orchestrator_session(db, task_id)
        .zip(old.branch.as_ref())
        .filter(|(o, b)| branch_commit(Path::new(&o.worktree_path), b).is_some())
        .map(|(_, b)| format!(", with its branch {b}"))
        .unwrap_or_default();
    let close = if db.phases().is_last(&old_task.phase) {
        ".".to_string()
    } else {
        format!(
            "; close it when you no longer need it: orchestra task move done --task {}",
            short_id(&old_task.id)
        )
    };
    lines.push(format!("The card of {name} stays{branch}{close}"));
    lines
}

/// Start a new worker session: in the orchestrator's worktree, or, with
/// `from`, as a sub-task with its own card and a worktree that starts there. `brief` is the canonical path of `w.brief`.
fn new_worker(
    db: &mut Db,
    task_id: &str,
    w: &WorkerStart,
    brief: &Path,
    orch: &Session,
    from: Option<&promote::Start>,
    remote: bool,
) -> Result<Fresh, String> {
    let role = w.role;
    let dir = worker_dir(orch, w.no_repo)?;
    let phases = db.phases();
    let project = db.task(task_id).ok_or("the task was deleted")?.project;
    let target = switch::start_target(
        w.model,
        db.task_target(task_id).as_ref(),
        phases
            .for_worker(role)
            .and_then(|p| db.phase_target(&project, &p.key))
            .as_ref(),
        &Config::load(),
    );
    if let Some(e) = remote
        .then(|| crate::remote::setup::refusal_for(target.backend))
        .flatten()
    {
        return Err(e);
    }
    let docs = paths::task_dir(task_id);
    if remote && crate::remote::document_in(&docs, brief).is_none() {
        return Err(format!(
            "the brief of a worker on a Sailbox must be a file in {}: its box gets no other files",
            docs.display()
        ));
    }
    let title = orch.display_title();
    let name = session::generate_name(&format!("{} {title}", role.as_str()));
    let prompt = worker_prompt(role, &title, task_id, brief);
    // No repo_root or branch: deleting the worker never removes the shared
    // worktree. Its cargo setup comes from the path (cargo_share).
    let mut sess = Session::new(name, prompt, dir, target.backend);
    sess.model = target.model.clone();
    sess.title = Some(worker_title(&title, role, brief, w.title));
    sess.remote = remote;
    // Its base, for the box's copy of the repo.
    sess.base_ref = orch.base_ref.clone().filter(|_| remote);
    if let Some(from) = from {
        let task = db.task(task_id).ok_or("the task was deleted")?;
        let card = promote::start_apart(db, &task, role, &mut sess, brief, from)?;
        return Ok(Fresh {
            session: sess,
            card: Some(card),
        });
    }
    db.add_member(task_id, &sess.id, role)
        .map_err(|e| format!("task DB write failed: {e}"))?;
    if let Err(e) = session::spawn(&sess) {
        let _ = db.remote_want_end(&sess.id);
        let _ = db.forget_member(&sess.id);
        // Written by `session::spawn` before it starts tmux.
        let _ = std::fs::remove_file(paths::prompts_dir().join(format!("{}.md", sess.id)));
        return Err(format!("{} spawn failed: {e}", sess.backend.as_str()));
    }
    session::save_session(&sess);
    Ok(Fresh {
        session: sess,
        card: None,
    })
}

/// A session's own card, for a line of output: `sub-task "<title>" (<id>) in
/// <phase> · branch <branch>`.
fn card_line(db: &Db, task: &TaskRecord, sess: &Session) -> String {
    let place = match &sess.branch {
        Some(b) => format!("branch {b}"),
        None => format!("runs in {}", sess.worktree_path),
    };
    format!(
        "sub-task \"{}\" ({}) in {} · {place}",
        sess.display_title(),
        short_id(&task.id),
        db.phases().label(&task.phase)
    )
}

pub(crate) fn local_time(unix: u64) -> String {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_opt(unix as i64, 0)
        .single()
        .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

fn session_state(s: &Session, procs: &[session::ClaudeProc]) -> &'static str {
    if !commands::agent_alive(&s.name) {
        return "stopped";
    }
    match pane_state(&s.name) {
        PaneState::Working => "working",
        PaneState::Waiting => "waiting",
        PaneState::Idle if crate::switch::turn_error(s, procs).is_some() => "failing",
        PaneState::Idle => "ready",
    }
}

pub(crate) fn orchestrator_session(db: &Db, task_id: &str) -> Option<Session> {
    db.orchestrator_of(task_id)
        .and_then(|id| spawn::find_session(&id))
}

/// The last commit of the parent task's orchestrator. A box is sent it first.
fn parent_commit(db: &Db, task: &TaskRecord) -> Result<String, String> {
    let parent = task
        .parent_id
        .as_deref()
        .and_then(|id| db.task(id))
        .ok_or("this task has no parent")?;
    let theirs = orchestrator_session(db, &parent.id)
        .ok_or("the parent task has no orchestrator session")?;
    let own = orchestrator_session(db, &task.id).ok_or("this task has no orchestrator session")?;
    let dir = Path::new(&theirs.worktree_path);
    if !dir.is_dir() {
        return Err(format!("the parent's folder {} is gone", dir.display()));
    }
    if !same_repo(dir, Path::new(&own.worktree_path)) {
        return Err("the parent works in another repository".into());
    }
    if theirs.remote {
        // Its newest commits come here with a save of its box. One asleep with
        // all of it saved is not woken.
        let late = match crate::remote::save(db, &theirs) {
            Ok(crate::remote::Saved::Aside) => Some("it is not in its folder here".to_string()),
            Ok(_) => None,
            Err(e) => Some(e),
        };
        if let Some(why) = late {
            eprintln!(
                "The newest work of the parent's Sailbox could not be brought here ({why}); \
                 this is its last commit saved here."
            );
        }
    }
    let commit = repo::git(dir, &["rev-parse", "--verify", "HEAD^{commit}"])
        .ok_or("the parent has no commit")?;
    if own.remote {
        crate::remote::send_commit(db, &own, &commit)?;
    }
    Ok(commit)
}

/// Whether `a` and `b` are in worktrees of one repository. Not `repo::detect`:
/// it may use the network.
pub(crate) fn same_repo(a: &Path, b: &Path) -> bool {
    let common = |dir: &Path| {
        repo::git(
            dir,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
    };
    common(a).is_some_and(|c| Some(c) == common(b))
}

/// What a task is for, from its orchestrator's session: the first prompt. A
/// promoted worker's prompt is its instructions, so its title and brief.
fn goal_text(sess: &Session) -> String {
    match crate::promote::brief_in_prompt(&sess.prompt) {
        Some(brief) => format!("{}. Brief: {}", sess.display_title(), brief.display()),
        None => sess.prompt.clone(),
    }
}

/// The start of `prompt` for the status: its first line, up to 100
/// characters, and where to read the rest if anything is left out.
fn goal_line(prompt: &str, task_id: &str) -> Option<String> {
    let prompt = prompt.trim();
    let first = prompt.lines().next().filter(|l| !l.is_empty())?.trim_end();
    let shown: String = first.chars().take(100).collect();
    Some(if shown.len() == prompt.len() {
        shown
    } else {
        let short = &task_id[..task_id.len().min(8)];
        format!("{shown} [… cut; in full: orchestra task goal --task {short}]")
    })
}

/// A document's status line in words, or `missing` when there is no file.
fn doc_state(path: &Path, missing: String) -> String {
    if !path.exists() {
        return missing;
    }
    match docs::read_status(path) {
        Some(st) => format!(
            "{}, waiting for {}, round {}",
            st.state, st.waiting_for, st.round
        ),
        None => "no status line".into(),
    }
}

/// What `orchestra task status` says about the task's wait for a build.
fn install_line(w: &InstallWait) -> Option<String> {
    let pr = format!("{} (commit {})", w.url, w.short_commit());
    match w.state {
        InstallState::Waiting => Some(format!(
            "Install: waits for a build with {pr}; you get an [orchestra] notice when it runs\n"
        )),
        InstallState::Told => Some(format!(
            "Install: {pr} is in the build that runs; told {}\n",
            local_time(w.at)
        )),
        InstallState::Failed => Some(format!(
            "Install: {pr} is in the build that runs, but the orchestrator could not be told\n"
        )),
        InstallState::Closed => None,
    }
}

/// `orchestra task status`: phase, documents, sessions, approvals, phases.
pub fn status_text(db: &Db, task: &TaskRecord) -> String {
    let orch = orchestrator_session(db, &task.id);
    let title = orch
        .as_ref()
        .map(|s| s.display_title())
        .unwrap_or_else(|| "(no orchestrator)".into());
    let mut out = format!("Task {}  \"{title}\"\n", task.id);
    let phases = db.phases();
    out.push_str(&format!(
        "{} · {} · {}\n",
        task.project,
        task.kind.label(),
        phases.label(phases.column_of(&task.phase))
    ));
    if let Some(goal) = orch
        .as_ref()
        .and_then(|s| goal_line(&goal_text(s), &task.id))
    {
        out.push_str(&format!("Goal: {goal}\n"));
    }
    if let Some(parent) = task.parent_id.as_deref().and_then(|id| db.task(id)) {
        out.push_str(&format!(
            "Parent: {}  \"{}\"\n",
            short_id(&parent.id),
            crate::lead::task_title(db, &parent)
        ));
    }
    let mode = db.task_mode(&task.id);
    match mode.mode {
        Mode::Loop => {
            out.push_str("Mode: in the loop (stop and ask Rohan at each approval point)\n")
        }
        Mode::Autopilot => out.push_str(&format!(
            "Mode: autopilot (pass the approval points yourself and tell Rohan) · {}\n",
            mode.said
        )),
    }
    if let Some(t) = db.task_target(&task.id) {
        out.push_str(&format!(
            "Model: {} (new sessions of the task, workers too)\n",
            t.label()
        ));
    }
    for (key, role) in db.stuck_docs().remove(&task.id).unwrap_or_default() {
        let file = docs::label(&key);
        out.push_str(&format!(
            "Stuck: {file} has waited for the {} with no answer after one reminder\n",
            role.as_str()
        ));
    }
    if let Some(line) = db.install_wait(&task.id).as_ref().and_then(install_line) {
        out.push_str(&line);
    }
    out.push_str(&format!(
        "\nDocuments  {}/\n",
        paths::task_dir(&task.id).display()
    ));
    let mut rows: Vec<(String, String)> = docs::DOCS
        .iter()
        .map(|d| {
            let missing = format!("missing (written in {})", phases.label(d.written_in));
            let state = doc_state(&docs::path(&task.id, d), missing);
            (d.file.to_string(), state)
        })
        .collect();
    let briefs = db.worker_briefs(&task.id);
    let watched = docs::watched(&paths::task_dir(&task.id), &briefs);
    for d in &watched[docs::DOCS.len()..] {
        let mut state = doc_state(&d.path, "missing".into());
        let names: Vec<String> = briefs
            .iter()
            .filter(|b| b.path == d.key)
            .filter_map(|b| spawn::find_session(&b.session_id))
            .map(|s| s.name)
            .collect();
        if !names.is_empty() {
            state.push_str(&format!(" · {}", names.join(", ")));
        }
        rows.push((docs::label(&d.key), state));
    }
    let width = rows.iter().map(|(file, _)| file.chars().count() + 2);
    let width = width.max().unwrap_or(0).max(14);
    for (file, state) in &rows {
        out.push_str(&format!("  {file:<width$}{state}\n"));
    }
    // Every session that was ever part of the task, deleted ones included.
    out.push_str("Sessions\n");
    let log = db.session_log_for(&task.id);
    if log.is_empty() {
        out.push_str("  none\n");
    }
    let procs = session::claude_procs();
    for (id, role, _) in &log {
        match spawn::find_session(id) {
            Some(s) => {
                let target = Target {
                    backend: s.backend,
                    model: s.model.clone(),
                }
                .label();
                let state = session_state(&s, &procs);
                out.push_str(&format!(
                    "  {:<14}{}  {}  {target}{}\n",
                    role.as_str(),
                    s.name,
                    state,
                    crate::remote::status_words(db, &s)
                ));
                if state == "waiting" {
                    out.push_str(&format!(
                        "{:17}⚠ stopped at a prompt, needs Rohan: {}\n",
                        "",
                        crate::app::pane_prompt(&s.name)
                    ));
                }
                if state == "failing" {
                    if let Some(error) = crate::switch::turn_error(&s, &procs) {
                        out.push_str(&format!("{:17}⚠ its last turn failed: {error}\n", ""));
                    }
                }
                if s.backend == session::Backend::Claude {
                    if let Some(u) = crate::switch::native_transcript(&s)
                        .and_then(|p| crate::history::claude_usage(&p).ok())
                    {
                        out.push_str(&format!(
                            "                {} requests · tokens: {} input, {} cache write, {} cache read, {} output\n",
                            u.requests, u.input, u.cache_write, u.cache_read, u.output
                        ));
                    }
                }
            }
            None => out.push_str(&format!("  {:<14}{id}  deleted\n", role.as_str())),
        }
    }
    let subtasks = db.subtasks_of(&task.id);
    if !subtasks.is_empty() {
        out.push_str("Sub-tasks\n");
    }
    for t in &subtasks {
        let sess = orchestrator_session(db, &t.id);
        let state = sess
            .as_ref()
            .map_or("deleted", |s| session_state(s, &procs));
        out.push_str(&format!(
            "  {}  {:<16}{state:<9}\"{}\"",
            short_id(&t.id),
            phases.label(phases.column_of(&t.phase)),
            crate::lead::task_title(db, t)
        ));
        if let Some(branch) = sess.and_then(|s| s.branch) {
            out.push_str(&format!(" · branch {branch}"));
        }
        out.push('\n');
    }
    out.push_str("Approvals\n");
    let approvals = db.approvals_for(&task.id);
    if approvals.is_empty() {
        out.push_str("  none\n");
    }
    for a in &approvals {
        let used = if a.used_at.is_some() {
            "used"
        } else {
            "not used yet"
        };
        out.push_str(&format!(
            "  {:<6} {}  \"{}\"  {used}\n",
            a.point,
            local_time(a.created_at),
            a.said
        ));
    }
    let accepted = db.acceptances_for(&task.id);
    if !accepted.is_empty() {
        out.push_str("Accepted by Rohan\n");
    }
    for a in &accepted {
        out.push_str(&format!(
            "  {}  {}  {}: {}\n",
            docs::label(&a.doc),
            local_time(a.created_at),
            a.item,
            a.said
        ));
    }
    out.push_str("Phases\n");
    let moves = db.transitions_for(&task.id);
    if moves.is_empty() {
        out.push_str("  none\n");
    } else {
        let line = moves
            .iter()
            .map(|t| format!("{} {}", phases.label(&t.to_phase), local_time(t.created_at)))
            .collect::<Vec<_>>()
            .join(" → ");
        out.push_str(&format!("  {line}\n"));
    }
    out
}

/// `orchestra task list`: one line per task, newest first.
pub fn list_text(db: &Db) -> String {
    let mut tasks: Vec<TaskRecord> = db.load_tasks().into_values().collect();
    tasks.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| b.id.cmp(&a.id))
    });
    if tasks.is_empty() {
        return "No tasks.\n".into();
    }
    let mut out = String::new();
    for t in &tasks {
        let title = orchestrator_session(db, &t.id)
            .map(|s| s.display_title())
            .unwrap_or_else(|| "(no orchestrator)".into());
        let n = db.members_of(&t.id).len();
        let short = short_id(&t.id);
        out.push_str(&format!(
            "{short}  {:<14} {:<12} {title}  ({n} sessions)\n",
            t.phase, t.project
        ));
    }
    out
}

// ---------------------------------------------------------------------------
// `orchestra task`
// ---------------------------------------------------------------------------

pub const USAGE: &str = "\
usage: orchestra task <command> [--task <id>]

Drive the Kanban task this session belongs to (or --task).

  status                              phase, sessions and roles, documents, approvals
  goal                                the task's original prompt, in full
  list                                every task, one line each
  move <phase> [--said <text>]        a phase key, label or alias (orchestra phase list);
                                      when Rohan asked for the move, --said quotes him and
                                      counts as his approval for every gate it passes;
                                      from the task's orchestrator in the loop, --said must
                                      equal a message Rohan sent to the task;
                                      the project orchestrator must pass --said;
                                      a task's orchestrator may move and approve its
                                      sub-tasks (and theirs) with --task, by the same
                                      rules under the sub-task's mode; there --said may
                                      also quote a message Rohan sent to its own task
  approve <plan|merge> [--said <text>]
                                      record Rohan's approval; in the loop --said must
                                      equal a message he sent to this task; on autopilot
                                      orchestra records the words that set autopilot
  accept <test-plan|review> <case or issue id>... --said <text>
                                      record that Rohan accepted a failed test case or an
                                      open issue; --said must equal a message he sent since
                                      the task entered Testing (or Review), on autopilot too;
                                      then set its status to accepted: merge lets it pass
                                      and lists it
  merge <pr> --head <commit>          on autopilot: squash-merge the task's PR at the
                                      reviewed commit, once testing, review and CI passed
  mode [loop|autopilot] [--said <text>]
                                      show or set the task's mode; autopilot from
                                      the orchestrator needs --said quoting Rohan
  mode --project <name> <loop|autopilot>
                                      the mode new tasks in the project start in
  model [<target>|none]               show or set the model of the whole task
                                      (claude:opus, pi:<provider>/<model>); sessions
                                      started later use it, running ones keep theirs;
                                      none = each phase's model
  doc <plan|impl-plan|test-plan|review>
                                      print the document's path; write its template if missing
  worker start --role <implementer|tester|reviewer> --brief <file> [--title <text>] [--model <target>] [--parallel [--same-card]] [--no-repo] [--remote | --local]
    hand the brief to the worker that has it, else to the role's agent (message it, or resume it if stopped);
    --parallel starts another one; when the role has a worker already, the new one is a sub-task with its own
    card, worktree and branch (--same-card: a worker on this task's card, in its folder);
    --title names a new worker on the board (default: the brief's name);
    --no-repo allows a worker outside a git repo;
    --remote runs it on its own Sailbox, --local here (default: where the orchestrator runs)
  parent-commit                       print the last commit of the parent task's
                                      orchestrator; this task's repo has it then
  worker promote <session> [--title <text>] [--worktree <dir>]
    turn a worker into a sub-task with its own card, worktree and branch; its conversation goes on;
    --worktree takes over a worktree the worker made itself (not on a Sailbox)
  feedback add --kind <ci|test|template|instruction|design|none>
               --said <text> --proposal <text> [--phase <phase>]
                                      record feedback and how to make it the default;
                                      phase defaults to the task's phase now
  feedback list [--phase <phase>] [--limit <n>]
                                      recent feedback across all tasks (default 20)

  --task <key>    task id or its first 8+ characters, or the name or id of
                  any of the task's sessions (default: this tmux session's task)";

/// A parsed `orchestra task` command.
#[derive(Debug)]
pub enum Cmd {
    Status,
    /// Print the prompt the task was created with.
    Goal,
    List,
    /// Phase key, and Rohan's words when the project orchestrator moves the card.
    Move {
        to: String,
        said: Option<String>,
    },
    Approve {
        point: ApprovalPoint,
        said: Option<String>,
    },
    /// Record that Rohan accepted failed cases or open issues (accept.rs).
    Accept {
        doc: &'static DocSpec,
        names: Vec<String>,
        said: Option<String>,
    },
    /// Merge the task's PR; autopilot only (merge.rs).
    Merge {
        pr: u64,
        head: String,
    },
    /// Show (None) or set the task's mode.
    Mode {
        mode: Option<Mode>,
        said: Option<String>,
    },
    /// Set the mode new tasks in a project start in.
    ProjectMode {
        project: String,
        mode: Mode,
    },
    /// Show (None) or set the whole task's model; `none` clears it.
    Model {
        set: Option<String>,
    },
    Doc(&'static DocSpec),
    /// Print the last commit of the parent task's orchestrator.
    ParentCommit,
    WorkerStart {
        role: Role,
        brief: PathBuf,
        title: Option<String>,
        model: Option<String>,
        parallel: bool,
        same_card: bool,
        no_repo: bool,
        /// On a Sailbox or not; None: as the default says.
        remote: Option<bool>,
    },
    /// Turn a worker into a sub-task (promote.rs).
    WorkerPromote {
        session: String,
        title: Option<String>,
        worktree: Option<PathBuf>,
    },
    FeedbackAdd {
        phase: Option<String>,
        kind: FixKind,
        said: String,
        proposal: String,
    },
    FeedbackList {
        phase: Option<String>,
        limit: usize,
    },
}

/// The options a subcommand takes besides --task; None: no such subcommand.
fn options_of(words: &[&str]) -> Option<&'static [&'static str]> {
    Some(match words {
        ["status" | "goal" | "list" | "model" | "doc" | "parent-commit", ..] | ["mode"] => &[],
        ["move" | "approve" | "accept", ..] => &["--said"],
        ["merge", ..] => &["--head"],
        ["mode", ..] => &["--said", "--project"],
        ["worker", "start", ..] => &[
            "--role",
            "--brief",
            "--title",
            "--model",
            "--parallel",
            "--same-card",
            "--no-repo",
            "--remote",
            "--local",
        ],
        ["worker", "promote", ..] => &["--title", "--worktree"],
        ["feedback", "add", ..] => &["--kind", "--said", "--proposal", "--phase"],
        ["feedback", "list", ..] => &["--phase", "--limit"],
        _ => return None,
    })
}

/// Parse `orchestra task` arguments into a command and the `--task` key.
pub fn parse_cli(args: &[String], phases: &Phases) -> Result<(Cmd, Option<String>), String> {
    let mut words: Vec<String> = Vec::new();
    let mut flags: std::collections::HashMap<&'static str, String> =
        std::collections::HashMap::new();
    // Every option but --task, which every subcommand takes.
    let mut given: Vec<&'static str> = Vec::new();
    let mut parallel = false;
    let mut same_card = false;
    let mut no_repo = false;
    let mut remote = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let flag: &'static str = match arg.as_str() {
            "-h" | "--help" => return Err(USAGE.into()),
            "--parallel" => {
                parallel = true;
                given.push("--parallel");
                continue;
            }
            "--same-card" => {
                same_card = true;
                given.push("--same-card");
                continue;
            }
            "--no-repo" => {
                no_repo = true;
                given.push("--no-repo");
                continue;
            }
            "--remote" | "--local" => {
                remote = Some(arg == "--remote");
                given.push(if arg == "--remote" {
                    "--remote"
                } else {
                    "--local"
                });
                continue;
            }
            "--task" => "--task",
            "--said" => "--said",
            "--head" => "--head",
            "--role" => "--role",
            "--brief" => "--brief",
            "--title" => "--title",
            "--model" => "--model",
            "--kind" => "--kind",
            "--proposal" => "--proposal",
            "--phase" => "--phase",
            "--limit" => "--limit",
            "--project" => "--project",
            "--worktree" => "--worktree",
            s if s.starts_with("--") => return Err(format!("unknown option: {s}\n\n{USAGE}")),
            s => {
                words.push(s.to_string());
                continue;
            }
        };
        let v = it
            .next()
            .cloned()
            .ok_or_else(|| format!("{flag} needs a value"))?;
        flags.insert(flag, v);
        if flag != "--task" {
            given.push(flag);
        }
    }
    let key = flags.remove("--task");
    let need = |flags: &std::collections::HashMap<&str, String>, cmd: &str, flag: &str| {
        flags
            .get(flag)
            .cloned()
            .ok_or_else(|| format!("{cmd} needs {flag}"))
    };
    let find = |w: &str| -> Result<String, String> {
        phases
            .find(w)
            .map(|p| p.key.clone())
            .ok_or_else(|| format!("unknown phase: {w}"))
    };
    let phase_flag =
        |flags: &std::collections::HashMap<&str, String>| -> Result<Option<String>, String> {
            flags.get("--phase").map(|v| find(v)).transpose()
        };
    let w: Vec<&str> = words.iter().map(String::as_str).collect();
    if let Some(allowed) = options_of(&w) {
        if let Some(option) = given.iter().find(|o| !allowed.contains(o)) {
            let named = if matches!(w[0], "worker" | "feedback") {
                2
            } else {
                1
            };
            let command = w[..named].join(" ");
            return Err(format!("{option} does not go with {command}\n\n{USAGE}"));
        }
    }
    let cmd = match w.as_slice() {
        [] => return Err(USAGE.into()),
        ["status"] => Cmd::Status,
        ["goal"] => Cmd::Goal,
        ["list"] => Cmd::List,
        ["move", p] => Cmd::Move {
            to: find(p)?,
            said: flags.get("--said").cloned(),
        },
        ["move"] => return Err("move needs a phase".into()),
        ["approve", p] => {
            let point = ApprovalPoint::parse(p)
                .ok_or_else(|| format!("unknown approval point: {p}; use plan or merge"))?;
            Cmd::Approve {
                point,
                said: flags.get("--said").cloned(),
            }
        }
        ["accept", d, names @ ..] if !names.is_empty() => Cmd::Accept {
            doc: docs::spec(d)
                .filter(|s| matches!(s.key, "test-plan" | "review"))
                .ok_or_else(|| format!("unknown document: {d}; use test-plan or review"))?,
            names: names.iter().map(|n| n.to_string()).collect(),
            said: flags.get("--said").cloned(),
        },
        ["accept", ..] => return Err("accept needs a document and a case or issue id".into()),
        ["merge", n] => Cmd::Merge {
            pr: n
                .strip_prefix('#')
                .unwrap_or(n)
                .parse()
                .map_err(|_| format!("merge needs a PR number, not {n}"))?,
            head: need(&flags, "merge", "--head")?,
        },
        ["merge"] => return Err("merge needs a PR number".into()),
        ["mode"] => Cmd::Mode {
            mode: None,
            said: None,
        },
        ["mode", m] => {
            let mode = Mode::parse(m)
                .ok_or_else(|| format!("unknown mode: {m}; use loop or autopilot"))?;
            match flags.get("--project") {
                Some(p) => Cmd::ProjectMode {
                    project: p.clone(),
                    mode,
                },
                None => Cmd::Mode {
                    mode: Some(mode),
                    said: flags.get("--said").cloned(),
                },
            }
        }
        ["model"] => Cmd::Model { set: None },
        ["model", v] => Cmd::Model {
            set: Some(v.to_string()),
        },
        ["doc", d] => Cmd::Doc(docs::spec(d).ok_or_else(|| {
            format!("unknown document: {d}; use plan, impl-plan, test-plan or review")
        })?),
        ["parent-commit"] => Cmd::ParentCommit,
        ["worker", "start"] => {
            let r = need(&flags, "worker start", "--role")?;
            let role = Role::parse(&r).ok_or_else(|| format!("unknown role: {r}"))?;
            let brief = PathBuf::from(need(&flags, "worker start", "--brief")?);
            if same_card && !parallel {
                return Err("--same-card needs --parallel".into());
            }
            Cmd::WorkerStart {
                role,
                brief,
                title: flags.get("--title").cloned(),
                model: flags.get("--model").cloned(),
                parallel,
                same_card,
                no_repo,
                remote,
            }
        }
        ["worker", "promote", s] => Cmd::WorkerPromote {
            session: s.to_string(),
            title: flags.get("--title").cloned(),
            worktree: flags.get("--worktree").map(PathBuf::from),
        },
        ["worker", "promote"] => {
            return Err(
                "worker promote needs a session: its name or id (orchestra task status)".into(),
            )
        }
        ["feedback", "add"] => {
            let k = need(&flags, "feedback add", "--kind")?;
            let kind = FixKind::parse(&k).ok_or_else(|| format!("unknown kind: {k}"))?;
            let said = need(&flags, "feedback add", "--said")?;
            if said.trim().is_empty() {
                return Err("--said must quote Rohan".into());
            }
            let proposal = need(&flags, "feedback add", "--proposal")?;
            Cmd::FeedbackAdd {
                phase: phase_flag(&flags)?,
                kind,
                said,
                proposal,
            }
        }
        ["feedback", "list"] => {
            let limit = match flags.get("--limit") {
                Some(v) => v
                    .parse()
                    .map_err(|_| format!("--limit needs a number, not {v}"))?,
                None => 20,
            };
            Cmd::FeedbackList {
                phase: phase_flag(&flags)?,
                limit,
            }
        }
        _ => return Err(format!("unknown command: {}\n\n{USAGE}", words.join(" "))),
    };
    Ok((cmd, key))
}

/// Put the task in the phase of the worker the orchestrator hands work to,
/// so the board shows who has it: a review round sent back to the
/// implementer moves the card back to Implement, and the next review
/// round moves it to Review again. Moving forward still passes the
/// approval gates, so the implementer cannot start before the plan is
/// approved. Only the orchestrator's handoffs move the card.
fn follow_worker(
    db: &mut Db,
    task_id: &str,
    phase: &str,
    role: Role,
    who: &Caller,
) -> Result<Option<Moved>, String> {
    if *who != Caller::Member(Role::Orchestrator) {
        return Ok(None);
    }
    let to = match db.phases().all().iter().find(|p| p.worker == Some(role)) {
        Some(p) if p.key != phase => p.key.clone(),
        _ => return Ok(None),
    };
    move_task(db, task_id, &to, who).map(Some)
}

/// A task id as orchestra prints it: the first 13 characters. Ids start with
/// the time in ms, so 8 of them are shared by every task of the same minute.
pub fn short_id(id: &str) -> String {
    id.chars().take(13).collect()
}

/// The task named by `--task`, else the task of this tmux session.
pub(crate) fn resolve(db: &Db, key: Option<&str>) -> Result<TaskRecord, String> {
    match key {
        Some(k) => {
            if let Some(t) = db.task(k) {
                return Ok(t);
            }
            let mut found = db.find_tasks(k);
            if found.len() > 1 {
                let lines: Vec<String> = found
                    .iter()
                    .map(|t| format!("  {}  {}", short_id(&t.id), crate::lead::task_title(db, t)))
                    .collect();
                return Err(format!("{k} matches several tasks:\n{}", lines.join("\n")));
            }
            found
                .pop()
                .or_else(|| {
                    spawn::find_session(k)
                        .and_then(|s| db.task_for_session(&s.id))
                        .map(|(t, _)| t)
                })
                .ok_or_else(|| format!("no task or task session matches {k}"))
        }
        None => spawn::current_session()
            .and_then(|s| db.task_for_session(&s.id))
            .map(|(t, _)| t)
            .ok_or_else(|| "not inside an orchestra task session; pass --task <id>".into()),
    }
}

/// Who is running this command, relative to the task.
fn caller(db: &Db, task_id: &str) -> Caller {
    caller_for(
        db,
        task_id,
        spawn::current_session().map(|s| s.id).as_deref(),
    )
}

/// `caller` for the session `session_id` (None: Rohan's shell). A
/// session of the task is a member; a project orchestrator of any
/// project is `Lead` for every task (projects only group tasks for
/// Rohan); the orchestrator of a task above this one is `Parent`; any other
/// session is an outsider.
pub(crate) fn caller_for(db: &Db, task_id: &str, session_id: Option<&str>) -> Caller {
    let Some(id) = session_id else {
        return Caller::Human("shell");
    };
    match db.task_for_session(id) {
        Some((t, role)) if t.id == task_id => Caller::Member(role),
        Some((t, Role::Orchestrator)) if db.is_ancestor(&t.id, task_id) => Caller::Parent(t.id),
        _ => match db.lead_of_session(id) {
            Some(p) => Caller::Lead(p),
            None => Caller::Outsider,
        },
    }
}

/// Whether the task's project orchestrator is told the task reached the
/// last phase: always, except when that same orchestrator moved it.
fn lead_hears_done(caller: &Caller, task_project: &str) -> bool {
    !matches!(caller, Caller::Lead(p) if p == task_project)
}

/// Whether the orchestrator of the task `parent` is told its sub-task reached
/// the last phase: always, except when it moved the sub-task itself.
fn parent_hears_done(caller: &Caller, parent: &str) -> bool {
    !matches!(caller, Caller::Parent(id) if id == parent)
}

pub fn run_cli(args: &[String]) -> Result<(), String> {
    let mut db = Db::open_default()?;
    let (cmd, key) = parse_cli(args, &db.phases())?;
    crate::watch::ensure();
    match cmd {
        Cmd::List => {
            print!("{}", list_text(&db));
            return Ok(());
        }
        Cmd::ProjectMode { project, mode } => {
            if spawn::current_session().is_some() {
                return Err("only Rohan sets a project's default mode (run it from a shell, not a task session)".into());
            }
            db.set_project_mode(&project, mode)
                .map_err(|e| format!("task DB write failed: {e}"))?;
            println!(
                "New tasks in {project} start {}.",
                if mode == Mode::Autopilot {
                    "on autopilot"
                } else {
                    "in the loop"
                }
            );
            return Ok(());
        }
        Cmd::FeedbackList { phase, limit } => {
            let rows = db.recent_feedback(phase.as_deref(), limit);
            if rows.is_empty() {
                println!("No feedback yet.");
            }
            for f in rows {
                let short = short_id(&f.task_id);
                println!(
                    "#{} {} {} {} {} \"{}\" → {}  (task {short})",
                    f.id,
                    local_time(f.created_at),
                    f.phase,
                    f.role,
                    f.kind,
                    f.said,
                    f.proposal
                );
            }
            return Ok(());
        }
        _ => {}
    }
    let task = resolve(&db, key.as_deref())?;
    let who = caller(&db, &task.id);
    match cmd {
        Cmd::Status => print!("{}", status_text(&db, &task)),
        Cmd::Goal => {
            let orch = orchestrator_session(&db, &task.id)
                .ok_or("this task's orchestrator session was deleted, and its prompt with it")?;
            println!("{}", goal_text(&orch).trim());
        }
        Cmd::Move { to, said } => {
            let mut m = move_task_said(&mut db, &task.id, &to, &who, said.as_deref())?;
            println!(
                "Moved \"{}\" from {} to {}.",
                m.title, m.from_label, m.to_label
            );
            if !m.stopped.is_empty() {
                println!("Stopped finished agents: {}.", m.stopped.join(", "));
            }
            if let Some(n) = m.wake.as_mut().and_then(wake) {
                println!("Note: {n}.");
            }
            if let Some(n) = &m.notice {
                println!("{}", tell_orchestrator(&db, n));
            }
            if let Some(n) = &m.lead_notice {
                println!("{}", tell_project_orchestrator(&db, &task.project, n));
            }
            if let Some(n) = &m.parent_notice {
                println!("{}", tell_parent(&db, n));
            }
        }
        Cmd::Approve { point, said } => {
            approve(&db, &task.id, point, said.as_deref(), &who)?;
            println!("Recorded Rohan's approval for {}.", point.as_str());
            if let Some(s) = autopilot_suggestion(&db, &task.project) {
                println!("{s}");
            }
        }
        Cmd::Accept { doc, names, said } => println!(
            "{}",
            crate::accept::run(&db, &task, &who, doc, &names, said.as_deref())?
        ),
        Cmd::Merge { pr, head } => {
            println!("{}", crate::merge::run(&db, &task, &who, pr, &head)?)
        }
        Cmd::Mode { mode: None, .. } => {
            let m = db.task_mode(&task.id);
            println!("This task is {}.", m.mode.label());
        }
        Cmd::Mode {
            mode: Some(mode),
            said,
        } => {
            let (msg, notice) = set_mode(&db, &task.id, mode, said.as_deref(), &who)?;
            println!("{msg}");
            if let Some(n) = notice {
                println!("{}", tell_orchestrator(&db, &n));
            }
        }
        Cmd::Model { set: None } => match db.task_target(&task.id) {
            Some(t) => {
                println!("New sessions of this task start on {}.", t.label());
                if let Some(line) = keep_line(&db, &task.id, &t) {
                    println!("{line}");
                }
            }
            None => {
                println!("This task has no model of its own: each phase's model is used.")
            }
        },
        Cmd::Model { set: Some(spec) } => {
            // Before the model is looked up: a refusal needs no pi.
            may_set_model(&who, &task.id)?;
            let target = if spec.trim().eq_ignore_ascii_case("none") {
                None
            } else {
                Some(switch::resolve_target(&spec)?)
            };
            println!("{}", set_model(&db, &task.id, target, &who)?);
        }
        Cmd::Doc(spec) => {
            let title = orchestrator_session(&db, &task.id)
                .map(|s| s.display_title())
                .unwrap_or_else(|| task.id.clone());
            let p = docs::ensure(&task.id, spec, &title)
                .map_err(|e| format!("cannot write {}: {e}", spec.file))?;
            println!("{}", p.display());
        }
        Cmd::ParentCommit => {
            may_drive(&who, &task.id)?;
            println!("{}", parent_commit(&db, &task)?);
        }
        Cmd::WorkerStart {
            role,
            brief,
            title,
            model,
            parallel,
            same_card,
            no_repo,
            remote,
        } => {
            may_drive(&who, &task.id)?;
            let model = model.as_deref().map(switch::resolve_target).transpose()?;
            // Checked before the card moves: a refused start leaves it there.
            if parallel || pick_worker(&db, &task.id, role).is_none() {
                if let Some(orch) = orchestrator_session(&db, &task.id) {
                    worker_dir(&orch, no_repo)?;
                }
            }
            if let Some(mut m) = follow_worker(&mut db, &task.id, &task.phase, role, &who)? {
                if let Some(n) = m.wake.as_mut().and_then(wake) {
                    println!("Note: {n}.");
                }
                println!(
                    "Moved the task from {} to {}: the {} has the work now.",
                    m.from_label,
                    m.to_label,
                    role.as_str()
                );
            }
            let started = start_worker(
                &mut db,
                &task.id,
                &WorkerStart {
                    role,
                    brief: &brief,
                    title: title.as_deref(),
                    model: model.as_ref(),
                    parallel,
                    same_card,
                    no_repo,
                    remote,
                },
            )?;
            let brief = std::fs::canonicalize(&brief).unwrap_or(brief);
            let handed = WorkerBrief {
                path: brief.display().to_string(),
                role,
                session_id: started.session().id.clone(),
            };
            if let Err(e) = db.set_worker_brief(&task.id, &handed) {
                eprintln!("{} is not watched: {e}", brief.display());
            }
            let dir = paths::task_dir(&task.id);
            watch_again(&db, &task.id, &dir, role, &brief, session::unix_now());
            let s = started.session();
            match &started {
                Started::New(f) | Started::Replaced { new: f, .. } => {
                    let target = Target {
                        backend: s.backend,
                        model: s.model.clone(),
                    }
                    .label();
                    println!(
                        "Started {} {} on {target} with brief {}{}.",
                        role.as_str(),
                        s.name,
                        brief.display(),
                        crate::remote::on_a_box(s)
                    );
                    if let Some(card) = &f.card {
                        println!("It has its own card: {}", card_line(&db, &card.task, s));
                        if s.remote {
                            println!("Its Sailbox gets only the brief of this task's documents.");
                        }
                        if card.uncommitted > 0 {
                            let how = if s.remote {
                                "get your last commit; its plan.md says how"
                            } else {
                                "merge that commit"
                            };
                            println!(
                                "{} uncommitted file(s) in {} are not in its worktree; commit what it needs, then tell it to {how}.",
                                card.uncommitted,
                                card.from.display()
                            );
                        }
                    }
                    if let Started::Replaced { old, why, .. } = &started {
                        let name = &old.name;
                        println!(
                            "It is a new agent without the conversation of {name}, which could not be resumed: {why}. Put what it needs from {name} in the brief."
                        );
                        if let Some(card) = &f.card {
                            for line in replaced_lines(&db, &task.id, card, old) {
                                println!("{line}");
                            }
                        }
                    }
                }
                Started::Sent(_) => println!("Sent the brief to {} {}.", role.as_str(), s.name),
                Started::Resumed(_) => println!(
                    "Resumed {} {} and sent it the brief.",
                    role.as_str(),
                    s.name
                ),
            }
        }
        Cmd::WorkerPromote {
            session,
            title,
            worktree,
        } => {
            may_drive(&who, &task.id)?;
            let old_dir = spawn::find_session(&session).map(|s| s.worktree_path);
            let p = crate::promote::promote(
                &mut db,
                &task,
                &session,
                title.as_deref(),
                worktree.as_deref(),
            )?;
            let name = &p.session.name;
            println!("Promoted {name} to {}", card_line(&db, &p.task, &p.session));
            if p.uncommitted > 0 {
                let rest = if p.session.remote {
                    "its Sailbox has its own copy, so undo there what it made"
                } else {
                    "it was told to move its own"
                };
                println!(
                    "{} uncommitted file(s) stay in {}; {rest}.",
                    p.uncommitted,
                    old_dir.unwrap_or_default()
                );
            }
            if let Err(e) = &p.told {
                return Err(format!(
                    "the sub-task exists, but {name} was not told: {e}. Once it runs, send: orchestra resume {name} \"Read {} and carry on\"",
                    docs::path(&p.task.id, Role::Orchestrator.doc()).display()
                ));
            }
        }
        Cmd::FeedbackAdd {
            phase,
            kind,
            said,
            proposal,
        } => {
            is_member(&who, &task.id)?;
            let phase = phase.unwrap_or_else(|| task.phase.clone());
            let role = match &who {
                Caller::Member(r) => r.as_str(),
                Caller::Lead(_) => "project orchestrator",
                _ => "rohan",
            };
            let id = db
                .add_feedback(&task.id, &phase, role, kind.as_str(), &said, &proposal)
                .map_err(|e| format!("task DB write failed: {e}"))?;
            println!("Recorded feedback #{id} ({phase}, {role}).");
        }
        Cmd::List | Cmd::FeedbackList { .. } | Cmd::ProjectMode { .. } => {
            unreachable!("handled before resolving the task")
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::classify::IngestKind;

    fn task_in(db: &mut Db, phase: &str) -> String {
        db.create_task("o1", "default", IngestKind::Feature, phase, None)
            .unwrap()
            .id
    }

    #[test]
    fn the_card_follows_the_worker_the_orchestrator_hands_work_to() {
        let mut db = Db::open_in_memory().unwrap();
        let id = task_in(&mut db, "plan");
        let orch = Caller::Member(Role::Orchestrator);
        let phase = |db: &Db| db.task(&id).unwrap().phase;
        // Forward moves still pass the gates: no implementer before the plan is approved.
        assert!(
            follow_worker(&mut db, &id, "plan", Role::Implementer, &orch)
                .unwrap_err()
                .contains("has not approved")
        );
        assert_eq!(phase(&db), "plan");
        db.record_approval(&id, "plan", "go", false).unwrap();
        follow_worker(&mut db, &id, "plan", Role::Implementer, &orch)
            .unwrap()
            .unwrap();
        assert_eq!(phase(&db), "implementation");
        follow_worker(&mut db, &id, "implementation", Role::Tester, &orch)
            .unwrap()
            .unwrap();
        follow_worker(&mut db, &id, "testing", Role::Reviewer, &orch)
            .unwrap()
            .unwrap();
        assert_eq!(phase(&db), "review");
        // A review round sent back to the implementer moves the card back.
        let m = follow_worker(&mut db, &id, "review", Role::Implementer, &orch)
            .unwrap()
            .unwrap();
        assert_eq!(
            (m.from_label.as_str(), m.to.as_str()),
            ("Review", "implementation")
        );
        assert_eq!(phase(&db), "implementation");
        // Already there, or not the orchestrator: no move.
        assert!(
            follow_worker(&mut db, &id, "implementation", Role::Implementer, &orch)
                .unwrap()
                .is_none()
        );
        assert!(follow_worker(
            &mut db,
            &id,
            "implementation",
            Role::Reviewer,
            &Caller::Human("shell")
        )
        .unwrap()
        .is_none());
        assert_eq!(phase(&db), "implementation");
    }

    #[test]
    fn a_running_orchestrator_is_woken_only_during_a_cleanup() {
        let mut db = Db::open_in_memory().unwrap();
        let orch = Session::new(
            "reopened-orch".into(),
            String::new(),
            "/nowhere".into(),
            session::Backend::Claude,
        );
        session::save_session(&orch);
        let id = db
            .create_task(&orch.id, "default", IngestKind::Feature, "done", None)
            .unwrap()
            .id;
        let mut wakes = |alive: bool| {
            db.move_phase(&id, "review", "done", None).unwrap();
            let rohan = Caller::Human("shell");
            let moved = move_task_with(&mut db, &id, "review", &rohan, None, |_| alive).unwrap();
            moved.wake.map(|s| s.id)
        };
        assert_eq!(wakes(true), None);
        assert_eq!(wakes(false).as_ref(), Some(&orch.id));
        let cleanup = crate::folder::lock_task(&id).unwrap();
        assert!(cleanup.is_some(), "a move gives the lock back");
        assert_eq!(wakes(true).as_ref(), Some(&orch.id));
        drop(cleanup);
        let _ = std::fs::remove_dir_all(crate::paths::sessions_dir().join(&orch.name));
    }

    #[test]
    fn orchestrator_needs_approval() {
        let mut db = Db::open_in_memory().unwrap();
        let id = task_in(&mut db, "plan");
        let orch = Caller::Member(Role::Orchestrator);
        let e = move_task(&mut db, &id, "implementation", &orch).unwrap_err();
        assert!(e.contains("has not approved"), "{e}");
        db.record_approval(&id, "plan", "go", false).unwrap();
        move_task(&mut db, &id, "implementation", &orch).unwrap();
        assert_eq!(db.task(&id).unwrap().phase, "implementation");
        assert!(db.unused_approval(&id, "plan").is_none());
        move_task(&mut db, &id, "plan", &orch).unwrap();
        assert!(move_task(&mut db, &id, "implementation", &orch).is_err());
    }

    #[test]
    fn orchestrator_needs_merge_approval_for_done() {
        let mut db = Db::open_in_memory().unwrap();
        let id = task_in(&mut db, "review");
        let orch = Caller::Member(Role::Orchestrator);
        let e = move_task(&mut db, &id, "done", &orch).unwrap_err();
        assert!(e.contains("approval point (b)"), "{e}");
        db.record_approval(&id, "merge", "merge it", false).unwrap();
        move_task(&mut db, &id, "done", &orch).unwrap();
        assert!(db.unused_approval(&id, "merge").is_none());
    }

    #[test]
    fn investigate_to_done_needs_only_the_merge_approval() {
        let mut db = Db::open_in_memory().unwrap();
        let id = task_in(&mut db, "investigate");
        let orch = Caller::Member(Role::Orchestrator);
        let e = move_task(&mut db, &id, "done", &orch).unwrap_err();
        assert!(e.contains("approval point (b)"), "{e}");
        assert_eq!(db.task(&id).unwrap().phase, "investigate");
        db.record_approval(&id, "merge", "merge it", false).unwrap();
        move_task(&mut db, &id, "done", &orch).unwrap();
        assert_eq!(db.task(&id).unwrap().phase, "done");
        assert!(db.unused_approval(&id, "merge").is_none());
    }

    #[test]
    fn orchestrator_move_with_said_counts_as_rohans_approval() {
        let mut db = Db::open_in_memory().unwrap();
        let id = task_in(&mut db, "investigate");
        let orch = Caller::Member(Role::Orchestrator);
        // Without his words the gate holds, and a blank --said is none.
        for said in [None, Some("  ")] {
            let e = move_task_said(&mut db, &id, "done", &orch, said).unwrap_err();
            assert!(e.contains("approval point (b)"), "{e}");
            assert!(e.contains("orchestra task move <phase> --said"), "{e}");
        }
        // Words he never sent do not count.
        let words = Some("move this task to done");
        let e = move_task_said(&mut db, &id, "done", &orch, words).unwrap_err();
        assert!(e.contains("only Rohan approves the merge"), "{e}");
        assert_eq!(db.task(&id).unwrap().phase, "investigate");
        assert!(db.approvals_for(&id).is_empty());
        let chat = "in the task's chat";
        db.add_rohan_message(&id, "Move this task to done.", chat, "")
            .unwrap();
        db.add_rohan_message(&id, "skip to test", chat, "").unwrap();
        let m =
            move_task_said(&mut db, &id, "done", &orch, Some("move this task to done")).unwrap();
        assert_eq!(db.task(&id).unwrap().phase, "done");
        assert!(m.notice.is_none());
        let a = db.approvals_for(&id);
        assert_eq!(a.len(), 1, "{a:?}");
        assert_eq!(a[0].point, "merge");
        assert_eq!(
            a[0].said,
            "\"Move this task to done.\" (in the task's chat) (moved by the orchestrator)"
        );
        assert!(a[0].used_at.is_some());
        // The plan gate too.
        move_task_said(&mut db, &id, "plan", &orch, None).unwrap();
        move_task_said(&mut db, &id, "testing", &orch, Some("skip to test")).unwrap();
        let a = db.approvals_for(&id);
        assert_eq!(a.len(), 2, "{a:?}");
        assert_eq!(a[1].point, "plan");
        assert_eq!(
            a[1].said,
            "\"skip to test\" (in the task's chat) (moved by the orchestrator)"
        );
    }

    #[test]
    fn orchestrator_move_with_invented_words_is_refused() {
        let mut db = Db::open_in_memory().unwrap();
        let id = task_in(&mut db, "plan");
        let orch = Caller::Member(Role::Orchestrator);
        db.add_rohan_message(&id, "looks wrong to me", "in the task's chat", "")
            .unwrap();
        let said = Some("looks good");
        let e = move_task_said(&mut db, &id, "implementation", &orch, said).unwrap_err();
        assert!(e.contains("only Rohan approves the plan"), "{e}");
        assert!(e.contains("reads \"looks good\""), "{e}");
        assert!(
            e.ends_with("\n  \"looks wrong to me\" (in the task's chat)"),
            "{e}"
        );
        assert_eq!(db.task(&id).unwrap().phase, "plan");
        assert!(db.approvals_for(&id).is_empty());
        // The refused try used nothing up.
        assert_eq!(db.rohan_messages(&id, "plan").len(), 1);
        // A move that passes no gate needs no match.
        move_task_said(&mut db, &id, "investigate", &orch, said).unwrap();
    }

    #[test]
    fn same_words_ignores_case_quotes_and_spacing() {
        assert!(same_words("Merge  it,\nplease!", " \"merge it, please\" "));
        assert!(same_words("don\u{2019}t wait", "Don't wait."));
        assert!(same_words("\u{201c}go\u{201d}", "go"));
        assert!(!same_words("do not merge yet", "merge"));
        assert!(!same_words("", ""));
        assert!(!same_words("...", "!"));
    }

    #[test]
    fn same_words_ignores_attached_images() {
        let image = "[Attached image: /root/.orchestra/uploads/a.jpg]";
        let with_image = format!("approve\n{image}");
        assert!(same_words(&with_image, "approve"));
        assert!(same_words("approve", &with_image));
        assert!(same_words(&with_image, &with_image));
        assert!(!same_words(image, image));
    }

    #[test]
    fn quoting_part_of_a_message_is_not_an_approval() {
        let mut db = Db::open_in_memory().unwrap();
        let id = task_in(&mut db, "review");
        let orch = Caller::Member(Role::Orchestrator);
        db.add_rohan_message(&id, "do not merge yet", "in the task's chat", "")
            .unwrap();
        let e = approve(&db, &id, ApprovalPoint::Merge, Some("merge"), &orch).unwrap_err();
        assert!(e.contains("quote a whole message, not a part"), "{e}");
        assert!(db.approvals_for(&id).is_empty());
    }

    #[test]
    fn a_refusal_lists_three_short_messages() {
        let m = |text: String| RohanMessage {
            id: 1,
            text,
            via: "from his shell".into(),
            at: 0,
        };
        let all = [
            m("a\nb".into()),
            m("é".repeat(301)),
            m("c".into()),
            m("d".into()),
        ];
        let e = not_rohans_words(ApprovalPoint::Plan, None, &all);
        let lines: Vec<&str> = e.lines().collect();
        assert_eq!(lines.len(), 5, "{e}");
        assert!(!lines[0].contains("He sent no message"), "{e}");
        assert_eq!(lines[2], "  \"a b\" (from his shell)");
        let cut = format!("  \"{}…\" (from his shell)", "é".repeat(300));
        assert_eq!(lines[3], cut);
    }

    #[test]
    fn in_the_loop_an_agent_cannot_approve_with_its_own_words() {
        let mut db = Db::open_in_memory().unwrap();
        let id = task_in(&mut db, "plan");
        let orch = Caller::Member(Role::Orchestrator);
        for said in [None, Some(" "), Some("looks good")] {
            let e = approve(&db, &id, ApprovalPoint::Plan, said, &orch).unwrap_err();
            assert!(e.contains("only Rohan approves the plan"), "{e}");
        }
        assert!(db.approvals_for(&id).is_empty());
        db.add_rohan_message(&id, "Looks good", "in the task's chat", "")
            .unwrap();
        let said = Some("looks good");
        approve(&db, &id, ApprovalPoint::Plan, said, &orch).unwrap();
        let a = db.unused_approval(&id, "plan").unwrap();
        assert_eq!(a.said, "\"Looks good\" (in the task's chat)");
        assert!(approve(&db, &id, ApprovalPoint::Plan, said, &orch).is_err());
        assert_eq!(db.approvals_for(&id).len(), 1);
        approve(&db, &id, ApprovalPoint::Merge, said, &orch).unwrap();
    }

    #[test]
    fn on_autopilot_approve_records_the_words_that_set_it() {
        let mut db = Db::open_in_memory().unwrap();
        let id = task_in(&mut db, "plan");
        let orch = Caller::Member(Role::Orchestrator);
        set_mode(&db, &id, Mode::Autopilot, Some("run it on your own"), &orch).unwrap();
        for _ in 0..2 {
            approve(&db, &id, ApprovalPoint::Plan, Some("looks good"), &orch).unwrap();
        }
        let a = db.approvals_for(&id);
        assert_eq!(a.len(), 1, "{a:?}");
        assert!(a[0].said.starts_with("autopilot"), "{a:?}");
        assert!(a[0].said.contains("run it on your own"), "{a:?}");
        assert!(!a[0].said.contains("looks good"), "{a:?}");
    }

    #[test]
    fn rohan_approves_without_said() {
        let mut db = Db::open_in_memory().unwrap();
        let id = task_in(&mut db, "plan");
        let rohan = Caller::Human("shell");
        approve(&db, &id, ApprovalPoint::Plan, None, &rohan).unwrap();
        approve(&db, &id, ApprovalPoint::Merge, Some("ship it"), &rohan).unwrap();
        let said = |p: &str| db.unused_approval(&id, p).unwrap().said;
        assert_eq!(said("plan"), "approved by Rohan in the shell");
        assert_eq!(said("merge"), "ship it");
    }

    #[test]
    fn workers_and_leads_cannot_approve() {
        let mut db = Db::open_in_memory().unwrap();
        let id = task_in(&mut db, "plan");
        db.add_rohan_message(&id, "go", "in the task's chat", "")
            .unwrap();
        for who in [
            Caller::Member(Role::Implementer),
            Caller::Lead("default".into()),
            Caller::Outsider,
        ] {
            assert!(approve(&db, &id, ApprovalPoint::Plan, Some("go"), &who).is_err());
        }
        assert!(db.approvals_for(&id).is_empty());
    }

    #[test]
    fn workers_cannot_move_even_with_said() {
        let mut db = Db::open_in_memory().unwrap();
        let id = task_in(&mut db, "review");
        let e = move_task_said(
            &mut db,
            &id,
            "done",
            &Caller::Member(Role::Implementer),
            Some("move it"),
        )
        .unwrap_err();
        assert!(e.contains("only the orchestrator"), "{e}");
        assert!(db.approvals_for(&id).is_empty());
    }

    #[test]
    fn skipping_into_an_ungated_phase_still_needs_the_plan_approval() {
        let mut db = Db::open_in_memory().unwrap();
        let id = task_in(&mut db, "investigate");
        let orch = Caller::Member(Role::Orchestrator);
        // A merge approval does not stand in for the plan on the way to Test.
        db.record_approval(&id, "merge", "merge it", false).unwrap();
        let e = move_task(&mut db, &id, "testing", &orch).unwrap_err();
        assert!(e.contains("approval point (a)"), "{e}");
        let e = move_task(&mut db, &id, "implementation", &orch).unwrap_err();
        assert!(e.contains("approval point (a)"), "{e}");
    }

    #[test]
    fn autopilot_passes_the_gates_and_records_it() {
        let mut db = Db::open_in_memory().unwrap();
        let id = task_in(&mut db, "plan");
        let orch = Caller::Member(Role::Orchestrator);
        set_mode(&db, &id, Mode::Autopilot, Some("run it on your own"), &orch).unwrap();
        move_task(&mut db, &id, "implementation", &orch).unwrap();
        move_task(&mut db, &id, "review", &orch).unwrap();
        move_task(&mut db, &id, "done", &orch).unwrap();
        let a = db.approvals_for(&id);
        assert_eq!(a.len(), 2, "{a:?}");
        assert!(
            a.iter().all(|x| x.said.starts_with("autopilot")
                && x.said.contains("run it on your own")
                && x.used_at.is_some()),
            "{a:?}"
        );
        // Back in the loop, the gates hold again.
        set_mode(&db, &id, Mode::Loop, None, &orch).unwrap();
        move_task(&mut db, &id, "plan", &orch).unwrap();
        assert!(move_task(&mut db, &id, "implementation", &orch)
            .unwrap_err()
            .contains("has not approved"));
    }

    #[test]
    fn who_may_set_the_mode() {
        let db = Db::open_in_memory().unwrap();
        let mut db = db;
        let id = task_in(&mut db, "plan");
        let orch = Caller::Member(Role::Orchestrator);
        assert!(set_mode(&db, &id, Mode::Autopilot, None, &orch)
            .unwrap_err()
            .contains("--said"));
        assert!(set_mode(
            &db,
            &id,
            Mode::Autopilot,
            Some("go"),
            &Caller::Member(Role::Implementer)
        )
        .is_err());
        assert!(set_mode(&db, &id, Mode::Autopilot, Some("go"), &Caller::Outsider).is_err());
        let (msg, _) = set_mode(&db, &id, Mode::Autopilot, None, &Caller::Human("TUI")).unwrap();
        assert!(msg.contains("autopilot"));
        assert_eq!(db.task_mode(&id).said, "set by Rohan in the TUI");
        assert!(status_text(&db, &db.task(&id).unwrap()).contains("Mode: autopilot"));
    }

    #[test]
    fn project_default_mode_and_suggestion() {
        let mut db = Db::open_in_memory().unwrap();
        let mut n = 0;
        let mut new_task = |db: &mut Db| {
            n += 1;
            db.create_task(
                &format!("o{n}"),
                "default",
                IngestKind::Feature,
                "plan",
                None,
            )
            .unwrap()
            .id
        };
        for _ in 0..3 {
            let id = new_task(&mut db);
            db.record_approval(&id, "plan", "looks good", false)
                .unwrap();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(autopilot_suggestion(&db, "default")
            .unwrap()
            .contains("last 3 plans"));
        let fb = new_task(&mut db);
        db.record_approval(&fb, "plan", "ok after changes", false)
            .unwrap();
        db.add_feedback(
            &fb,
            "plan",
            "orchestrator",
            "template",
            "too long",
            "shorter",
        )
        .unwrap();
        assert!(
            autopilot_suggestion(&db, "default").is_none(),
            "the latest plan had feedback"
        );
        db.set_project_mode("default", Mode::Autopilot).unwrap();
        let id = new_task(&mut db);
        assert_eq!(
            db.task_mode(&id).mode,
            Mode::Autopilot,
            "new tasks take the project's mode"
        );
        assert!(autopilot_suggestion(&db, "default").is_none());
    }

    #[test]
    fn parses_merge() {
        let parse = |words: &[&str]| {
            let args: Vec<String> = words.iter().map(|w| w.to_string()).collect();
            parse_cli(&args, &Phases::seed()).map(|(cmd, _)| cmd)
        };
        for n in ["65", "#65"] {
            match parse(&["merge", n, "--head", "abc1234"]).unwrap() {
                Cmd::Merge { pr, head } => assert_eq!((pr, head.as_str()), (65, "abc1234")),
                other => panic!("{other:?}"),
            }
        }
        let error = |words: &[&str]| parse(words).unwrap_err();
        assert_eq!(error(&["merge"]), "merge needs a PR number");
        assert_eq!(
            error(&["merge", "x", "--head", "abc1234"]),
            "merge needs a PR number, not x"
        );
        assert_eq!(error(&["merge", "65"]), "merge needs --head");
    }

    #[test]
    fn parses_accept() {
        let parse = |words: &[&str]| {
            let args: Vec<String> = words.iter().map(|w| w.to_string()).collect();
            parse_cli(&args, &Phases::seed()).map(|(cmd, _)| cmd)
        };
        for (words, key, want) in [
            (
                vec!["accept", "test-plan", "slow start", "--said", "ok"],
                "test-plan",
                vec!["slow start"],
            ),
            (
                vec!["accept", "review", "R1", "R3", "--said", "ok"],
                "review",
                vec!["R1", "R3"],
            ),
        ] {
            match parse(&words).unwrap() {
                Cmd::Accept { doc, names, said } => {
                    assert_eq!(doc.key, key);
                    assert_eq!(names, want);
                    assert_eq!(said.as_deref(), Some("ok"));
                }
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(
            parse(&["accept", "plan", "R1"]).unwrap_err(),
            "unknown document: plan; use test-plan or review"
        );
        for words in [&["accept"][..], &["accept", "review"]] {
            assert_eq!(
                parse(words).unwrap_err(),
                "accept needs a document and a case or issue id"
            );
        }
    }

    #[test]
    fn install_line_per_state() {
        let line = |state| {
            install_line(&InstallWait {
                url: "https://github.com/o/r/pull/1".into(),
                commit: "0123456789abcdef".into(),
                merged_at: "2026-10-01T10:00:00Z".into(),
                state,
                tries: 0,
                at: 900,
            })
        };
        let pr = "https://github.com/o/r/pull/1 (commit 0123456789ab)";
        assert_eq!(
            line(InstallState::Waiting).unwrap(),
            format!("Install: waits for a build with {pr}; you get an [orchestra] notice when it runs\n")
        );
        assert_eq!(
            line(InstallState::Told).unwrap(),
            format!(
                "Install: {pr} is in the build that runs; told {}\n",
                local_time(900)
            )
        );
        assert_eq!(
            line(InstallState::Failed).unwrap(),
            format!(
                "Install: {pr} is in the build that runs, but the orchestrator could not be told\n"
            )
        );
        assert_eq!(line(InstallState::Closed), None);
    }

    #[test]
    fn status_text_lists_accepted() {
        let mut db = Db::open_in_memory().unwrap();
        let id = task_in(&mut db, "testing");
        let task = db.task(&id).unwrap();
        assert!(!status_text(&db, &task).contains("Accepted by Rohan"));
        db.record_acceptance(&id, "test-plan", "slow start", "3 s", "\"ok\" (in chat)")
            .unwrap();
        let text = status_text(&db, &task);
        let (_, list) = text.split_once("Accepted by Rohan\n").unwrap();
        let line = list.lines().next().unwrap();
        assert!(line.starts_with("  test-plan.md  20"), "{line}");
        assert!(line.ends_with("  slow start: \"ok\" (in chat)"), "{line}");
    }

    #[test]
    fn parses_mode_commands() {
        let p = Phases::seed();
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(matches!(
            parse_cli(&s(&["mode"]), &p).unwrap().0,
            Cmd::Mode { mode: None, .. }
        ));
        assert!(matches!(
            parse_cli(&s(&["mode", "auto", "--said", "go"]), &p)
                .unwrap()
                .0,
            Cmd::Mode {
                mode: Some(Mode::Autopilot),
                said: Some(_)
            }
        ));
        assert!(matches!(
            parse_cli(&s(&["mode", "--project", "Orchestra", "in-the-loop"]), &p)
                .unwrap()
                .0,
            Cmd::ProjectMode {
                mode: Mode::Loop,
                ..
            }
        ));
        assert!(parse_cli(&s(&["mode", "sometimes"]), &p).is_err());
    }

    #[test]
    fn lead_can_set_mode_and_move_only_with_said() {
        let mut db = Db::open_in_memory().unwrap();
        let id = task_in(&mut db, "plan");
        let lead = Caller::Lead("default".into());
        let e = move_task(&mut db, &id, "investigate", &lead).unwrap_err();
        assert!(e.contains("only when Rohan asks"), "{e}");
        assert!(may_drive(&lead, &id).is_err());
        assert!(is_member(&lead, &id).is_ok());
        assert!(set_mode(&db, &id, Mode::Autopilot, None, &lead)
            .unwrap_err()
            .contains("--said"));
        set_mode(&db, &id, Mode::Autopilot, Some("run it yourself"), &lead).unwrap();
        assert_eq!(db.task_mode(&id).said, "run it yourself");
        set_mode(&db, &id, Mode::Loop, None, &lead).unwrap();
        assert_eq!(
            db.task_mode(&id).said,
            "the default project orchestrator went back to the loop"
        );
    }

    #[test]
    fn lead_move_needs_said() {
        let mut db = Db::open_in_memory().unwrap();
        let id = task_in(&mut db, "review");
        let lead = Caller::Lead("default".into());
        for said in [None, Some("  ")] {
            let e = move_task_said(&mut db, &id, "done", &lead, said).unwrap_err();
            assert!(e.contains("only when Rohan asks"), "{e}");
        }
        assert_eq!(db.task(&id).unwrap().phase, "review");
        assert!(db.approvals_for(&id).is_empty());
    }

    #[test]
    fn lead_move_with_said_passes_gates_as_rohan() {
        let mut db = Db::open_in_memory().unwrap();
        let id = task_in(&mut db, "plan");
        let lead = Caller::Lead("default".into());
        move_task_said(&mut db, &id, "implementation", &lead, Some("move it on")).unwrap();
        let a = db.approvals_for(&id);
        assert_eq!(a.len(), 1, "{a:?}");
        assert_eq!(a[0].point, "plan");
        assert_eq!(
            a[0].said,
            "\"move it on\" (moved by the default project orchestrator)"
        );
        assert!(a[0].used_at.is_some());
        move_task_said(&mut db, &id, "review", &lead, Some("review it")).unwrap();
        assert_eq!(db.approvals_for(&id).len(), 1);
        db.set_lead("default", "no-such-session", "/r").unwrap();
        let m = move_task_said(&mut db, &id, "done", &lead, Some("close it, it's stale")).unwrap();
        assert_eq!(db.task(&id).unwrap().phase, "done");
        let a = db.approvals_for(&id);
        assert_eq!(a.len(), 2, "{a:?}");
        assert_eq!(a[1].point, "merge");
        assert!(m.lead_notice.is_none());
    }

    #[test]
    fn lead_cannot_approve_or_start_workers() {
        let mut db = Db::open_in_memory().unwrap();
        let id = task_in(&mut db, "plan");
        let e = may_drive(&Caller::Lead("default".into()), &id).unwrap_err();
        assert!(e.contains("does not drive tasks"), "{e}");
    }

    /// Tasks top (o1) > sub (o2) > leaf (o3) in `phase`; top also has the
    /// implementer w1.
    fn family(db: &mut Db, phase: &str) -> (String, String, String) {
        let top = task_in(db, phase);
        db.add_member(&top, "w1", Role::Implementer).unwrap();
        let mut child = |session: &str, parent: &str| {
            let id = db
                .create_task(session, "default", IngestKind::Feature, phase, None)
                .unwrap()
                .id;
            db.set_lineage(&id, Some(parent), None).unwrap();
            id
        };
        let sub = child("o2", &top);
        let leaf = child("o3", &sub);
        (top, sub, leaf)
    }

    #[test]
    fn only_orchestrators_above_a_task_are_its_parent() {
        let mut db = Db::open_in_memory().unwrap();
        let (top, sub, leaf) = family(&mut db, "review");
        let sibling = db
            .create_task("o4", "default", IngestKind::Feature, "review", None)
            .unwrap()
            .id;
        db.set_lineage(&sibling, Some(&top), None).unwrap();
        let who = |task: &str, session: &str| caller_for(&db, task, Some(session));
        assert_eq!(who(&sub, "o1"), Caller::Parent(top.clone()));
        assert_eq!(who(&leaf, "o1"), Caller::Parent(top.clone()));
        assert_eq!(who(&leaf, "o2"), Caller::Parent(sub.clone()));
        assert_eq!(who(&sub, "o2"), Caller::Member(Role::Orchestrator));
        // Not a worker of the parent, a sub-task of the task, or a sibling.
        assert_eq!(who(&sub, "w1"), Caller::Outsider);
        assert_eq!(who(&top, "o2"), Caller::Outsider);
        assert_eq!(who(&sub, "o4"), Caller::Outsider);
        // A loop in the lineage ends the search.
        db.set_lineage(&top, Some(&leaf), None).unwrap();
        assert_eq!(caller_for(&db, &sub, Some("o4")), Caller::Outsider);
    }

    #[test]
    fn a_parent_closes_a_sub_task_on_autopilot() {
        let mut db = Db::open_in_memory().unwrap();
        let (top, _, leaf) = family(&mut db, "plan");
        db.set_task_mode(&leaf, Mode::Autopilot, "run it").unwrap();
        let parent = Caller::Parent(top.clone());
        approve(&db, &leaf, ApprovalPoint::Plan, None, &parent).unwrap();
        move_task(&mut db, &leaf, "implementation", &parent).unwrap();
        move_task(&mut db, &leaf, "done", &parent).unwrap();
        assert_eq!(db.task(&leaf).unwrap().phase, "done");
        let a = db.approvals_for(&leaf);
        assert_eq!(a.len(), 2);
        for a in &a {
            assert!(a.said.starts_with("autopilot"), "{}", a.said);
            assert!(a.said.ends_with("by the parent task's orchestrator"));
            assert!(a.used_at.is_some());
        }
        assert_eq!(db.task(&top).unwrap().phase, "plan");
    }

    #[test]
    fn the_sub_tasks_mode_decides_not_the_parents() {
        let mut db = Db::open_in_memory().unwrap();
        let (top, sub, _) = family(&mut db, "review");
        db.set_task_mode(&top, Mode::Autopilot, "run it").unwrap();
        let parent = Caller::Parent(top);
        let e = move_task(&mut db, &sub, "done", &parent).unwrap_err();
        assert!(e.contains("has not approved the merge"), "{e}");
        assert!(approve(&db, &sub, ApprovalPoint::Merge, Some("ok"), &parent).is_err());
        assert!(db.approvals_for(&sub).is_empty());
        assert_eq!(db.task(&sub).unwrap().phase, "review");
    }

    #[test]
    fn in_the_loop_a_parent_needs_rohans_words() {
        let mut db = Db::open_in_memory().unwrap();
        let (top, sub, leaf) = family(&mut db, "review");
        let parent = Caller::Parent(top.clone());
        let close =
            |db: &mut Db, id: &str, said: &str| move_task_said(db, id, "done", &parent, Some(said));
        // A message to an unrelated task does not count.
        let other = db
            .create_task("o9", "default", IngestKind::Feature, "review", None)
            .unwrap()
            .id;
        db.add_rohan_message(&other, "close it", "chat", "")
            .unwrap();
        assert!(close(&mut db, &sub, "close it").is_err());
        // One to the parent does, once per approval point.
        db.add_rohan_message(&top, "close it", "chat", "").unwrap();
        close(&mut db, &sub, "close it").unwrap();
        let a = db.approvals_for(&sub);
        assert_eq!(a.len(), 1);
        assert!(
            a[0].said.contains("moved by the parent task's"),
            "{}",
            a[0].said
        );
        assert!(close(&mut db, &leaf, "close it").is_err());
        // So does one to the sub-task itself.
        db.add_rohan_message(&leaf, "done with this", "chat", "")
            .unwrap();
        close(&mut db, &leaf, "done with this").unwrap();
    }

    #[test]
    fn a_parent_only_moves_and_approves() {
        let mut db = Db::open_in_memory().unwrap();
        let (top, sub, _) = family(&mut db, "review");
        let parent = Caller::Parent(top);
        assert!(may_drive(&parent, &sub).is_err());
        assert!(may_set_model(&parent, &sub).is_err());
        assert!(is_member(&parent, &sub).is_err());
        assert!(set_mode(&db, &sub, Mode::Autopilot, Some("go"), &parent).is_err());
    }

    #[test]
    fn any_projects_lead_is_a_lead() {
        let mut db = Db::open_in_memory().unwrap();
        let id = task_in(&mut db, "review");
        db.set_lead("gpu", "s-gpu", "/r").unwrap();
        assert_eq!(
            caller_for(&db, &id, Some("s-gpu")),
            Caller::Lead("gpu".into())
        );
        assert_eq!(
            caller_for(&db, &id, Some("o1")),
            Caller::Member(Role::Orchestrator)
        );
        assert_eq!(caller_for(&db, &id, Some("stranger")), Caller::Outsider);
        assert_eq!(caller_for(&db, &id, None), Caller::Human("shell"));
        // Another task's orchestrator that leads nothing stays an outsider.
        let other = db
            .create_task("o2", "gpu", IngestKind::Feature, "plan", None)
            .unwrap()
            .id;
        assert_ne!(other, id);
        assert_eq!(caller_for(&db, &id, Some("o2")), Caller::Outsider);
        move_task_said(
            &mut db,
            &id,
            "done",
            &Caller::Lead("gpu".into()),
            Some("close it"),
        )
        .unwrap();
        assert_eq!(db.task(&id).unwrap().phase, "done");
        let a = db.approvals_for(&id);
        let merge = a.iter().find(|a| a.point == "merge").unwrap();
        assert_eq!(
            merge.said,
            "\"close it\" (moved by the gpu project orchestrator)"
        );
        let fresh = db
            .create_task("o3", "default", IngestKind::Feature, "review", None)
            .unwrap()
            .id;
        let e = move_task_said(&mut db, &fresh, "done", &Caller::Outsider, Some("x")).unwrap_err();
        assert!(e.contains("not part of task"), "{e}");
    }

    #[test]
    fn done_notice_skips_only_the_movers_own_lead() {
        assert!(!lead_hears_done(&Caller::Lead("default".into()), "default"));
        assert!(lead_hears_done(&Caller::Lead("gpu".into()), "default"));
        assert!(lead_hears_done(&Caller::Human("TUI"), "default"));
        assert!(lead_hears_done(
            &Caller::Member(Role::Orchestrator),
            "default"
        ));
    }

    #[test]
    fn subtask_done_text_names_the_task() {
        assert_eq!(
            subtask_done_text("chat", "01a2aa81-a15a-71d3-832f-75dae90bf27a"),
            "[orchestra] Your sub-task \"chat\" (01a2aa81-a15a) reached Done. Run orchestra task status to see the others."
        );
    }

    #[test]
    fn status_text_lists_subtasks() {
        let mut db = Db::open_in_memory().unwrap();
        let id = task_in(&mut db, "implementation");
        let parent = db.task(&id).unwrap();
        assert!(!status_text(&db, &parent).contains("Sub-tasks"));
        db.add_member(&id, "w1", Role::Implementer).unwrap();
        let sub = db
            .promote_member("w1", &parent, "implementation", None)
            .unwrap();
        let text = status_text(&db, &parent);
        let (_, list) = text.split_once("Sub-tasks\n").unwrap();
        let line = list.lines().next().unwrap();
        assert!(line.contains(&short_id(&sub.id)), "{line}");
        assert!(line.contains("deleted"), "{line}");
        assert!(!text.contains("Parent: "), "{text}");
        let text = status_text(&db, &sub);
        assert!(
            text.contains(&format!("Parent: {}", short_id(&id))),
            "{text}"
        );
        assert!(!text.contains("Sub-tasks"), "{text}");
    }

    #[test]
    fn done_notice_skips_the_parent_that_moved_it() {
        assert!(!parent_hears_done(&Caller::Parent("p1".into()), "p1"));
        // A task further up moved it: the direct parent still hears of it.
        assert!(parent_hears_done(&Caller::Parent("top".into()), "p1"));
        assert!(parent_hears_done(&Caller::Human("TUI"), "p1"));
        let own = Caller::Member(Role::Orchestrator);
        assert!(parent_hears_done(&own, "p1"));
    }

    #[test]
    fn move_to_done_notices_the_lead() {
        let mut db = Db::open_in_memory().unwrap();
        let id = task_in(&mut db, "review");
        // No lead for the project: no notice.
        let m = move_task(&mut db, &id, "done", &Caller::Human("TUI")).unwrap();
        assert!(m.lead_notice.is_none());
        assert!(m.parent_notice.is_none());
        // A lead row whose session is not on disk is not running either.
        db.set_lead("default", "no-such-session", "/r").unwrap();
        move_task(&mut db, &id, "review", &Caller::Human("TUI")).unwrap();
        let m = move_task(&mut db, &id, "done", &Caller::Human("TUI")).unwrap();
        assert!(m.lead_notice.is_none());
        assert_eq!(
            crate::lead::done_text(&m.title),
            format!("[orchestra] {} reached Done.", m.title)
        );
    }

    #[test]
    fn workers_and_outsiders_cannot_move() {
        let mut db = Db::open_in_memory().unwrap();
        let id = task_in(&mut db, "implementation");
        let e = move_task(&mut db, &id, "testing", &Caller::Member(Role::Implementer)).unwrap_err();
        assert!(e.contains("only the orchestrator"), "{e}");
        let e = move_task(&mut db, &id, "testing", &Caller::Outsider).unwrap_err();
        assert!(e.contains("not part of task"), "{e}");
        assert!(is_member(&Caller::Member(Role::Tester), &id).is_ok());
        assert!(is_member(&Caller::Outsider, &id).is_err());
    }

    #[test]
    fn human_move_records_approval() {
        let mut db = Db::open_in_memory().unwrap();
        let id = task_in(&mut db, "plan");
        move_task(&mut db, &id, "implementation", &Caller::Human("TUI")).unwrap();
        let a = db.approvals_for(&id);
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].said, "moved by Rohan in the TUI");
        assert!(a[0].used_at.is_some());
    }

    #[test]
    fn ambiguous_task_id_lists_matches() {
        let mut db = Db::open_in_memory().unwrap();
        let a = task_in(&mut db, "plan");
        let b = db
            .create_task("o2", "default", IngestKind::Feature, "plan", None)
            .unwrap()
            .id;
        // Ids made in the same minute share their first 8 characters.
        assert_eq!(a[..8], b[..8]);
        let e = resolve(&db, Some(&a[..8])).unwrap_err();
        assert!(
            e.starts_with(&format!("{} matches several tasks:\n", &a[..8])),
            "{e}"
        );
        for id in [&a, &b] {
            assert!(e.contains(&format!("\n  {}  ", short_id(id))), "{e}");
            assert_eq!(&resolve(&db, Some(id)).unwrap().id, id);
        }
        assert_eq!(e.lines().count(), 3, "{e}");
        assert!(resolve(&db, Some("zzzzzzzz"))
            .unwrap_err()
            .contains("no task or task session matches"));
    }

    #[test]
    fn reopening_done_clears_cleanup() {
        let mut db = Db::open_in_memory().unwrap();
        let id = task_in(&mut db, "done");
        db.record_cleanup(&id, "").unwrap();
        let m = move_task(&mut db, &id, "review", &Caller::Human("TUI")).unwrap();
        assert_eq!(db.cleanup_row(&id), None);
        assert!(m.stopped.is_empty());
    }

    #[test]
    fn notice_for_rohan_and_the_lead() {
        let orch = Session::new(
            "orch-1".into(),
            "p".into(),
            "/tmp".into(),
            session::Backend::Claude,
        );
        let n = move_notice(
            "Plan",
            "Implementation",
            &Caller::Human("TUI"),
            None,
            Some(&orch),
        )
        .unwrap();
        assert_eq!(n.0.id, orch.id);
        assert!(
            n.1.starts_with("[orchestra] Rohan moved this task from Plan to Implementation"),
            "{}",
            n.1
        );
        assert!(move_notice(
            "Plan",
            "Implementation",
            &Caller::Member(Role::Orchestrator),
            None,
            Some(&orch)
        )
        .is_none());
        assert!(move_notice("Plan", "Implementation", &Caller::Human("TUI"), None, None).is_none());
        let n = move_notice(
            "Review",
            "Done",
            &Caller::Lead("gpu".into()),
            Some("close it"),
            Some(&orch),
        )
        .unwrap();
        assert_eq!(n.0.id, orch.id);
        assert!(n.1.starts_with("[orchestra] Rohan, via the gpu project orchestrator: \"close it\". He moved this task from Review to Done."), "{}", n.1);
        assert!(move_notice("Review", "Done", &Caller::Outsider, Some("x"), Some(&orch)).is_none());
    }

    #[test]
    fn worker_prompt_names_brief() {
        let p = worker_prompt(Role::Implementer, "T", "abc", Path::new("/x/impl-plan.md"));
        assert!(p.starts_with(worker_note(Role::Implementer).lines().next().unwrap()));
        assert!(p.contains("You are the implementer of the orchestra task \"T\""));
        assert!(p.contains("/x/impl-plan.md"));
        assert!(!p.contains("only context"), "{p}");
    }

    #[test]
    fn role_prompts_forbid_own_subagents() {
        use crate::session::{system_prompt_text, PromptRole};
        // The templates wrap lines, so compare with single spaces.
        let flat = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
        let seed = Phases::seed();
        let sub_task = "A part of the work with its own scope becomes a sub-task (`orchestra spawn --sub`) with its own card.";
        let never = "Never use the agent program's own subagents";

        let orch = flat(&orchestrator_note(&seed));
        assert!(orch.contains(sub_task));
        assert!(orch.contains("are only for the roles within one task"));
        assert!(orch.contains(never));

        for role in [Role::Implementer, Role::Tester, Role::Reviewer] {
            let note = flat(worker_note(role));
            assert!(note.contains(sub_task), "{}", role.as_str());
            assert!(note.contains(never), "{}", role.as_str());
        }

        let lead = flat(&system_prompt_text(
            PromptRole::Lead("p".into()),
            &[],
            &seed,
            false,
        ));
        assert!(lead.contains(
            "Helpers are tasks (`orchestra spawn`), never the agent program's own subagents"
        ));
    }

    #[test]
    fn worker_message_names_brief() {
        let m = worker_message(Role::Reviewer, Path::new("/x/review.md"), false);
        assert!(m.contains("/x/review.md"), "{m}");
        assert!(m.contains("read it again in full"), "{m}");
        assert!(!m.contains("plan.md"), "{m}");
        let m = worker_message(Role::Reviewer, Path::new("/x/review.md"), true);
        assert!(m.ends_with("First get the parent's last commit, as your plan.md says."));
    }

    #[test]
    fn worker_titles() {
        let t = |role, brief: &str, title| worker_title("T", role, Path::new(brief), title);
        let implementer = Role::Implementer;
        assert_eq!(t(implementer, "/x/brief-chat.md", Some("Chat")), "T · Chat");
        for none in [None, Some(" ")] {
            assert_eq!(t(implementer, "/x/brief-chat.md", none), "T · brief-chat");
        }
        assert_eq!(t(implementer, "/x/impl-plan.md", None), "T · implementer");
        assert_eq!(t(Role::Reviewer, "/x/review.md", None), "T · reviewer");
    }

    /// `worker start` with only a role and a brief.
    fn start(role: Role, brief: &Path) -> WorkerStart<'_> {
        WorkerStart {
            role,
            brief,
            title: None,
            model: None,
            parallel: false,
            same_card: false,
            no_repo: false,
            remote: None,
        }
    }

    #[test]
    fn a_replacement_starts_at_the_old_workers_last_commit() {
        use crate::repo::tests::sh;
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("orch");
        std::fs::create_dir(&repo).unwrap();
        sh(&repo, &["init", "-q", "-b", "main"]);
        sh(&repo, &["commit", "-q", "--allow-empty", "-m", "x"]);
        sh(&repo, &["checkout", "-q", "-b", "worktree-old"]);
        sh(&repo, &["commit", "-q", "--allow-empty", "-m", "old"]);
        let tip = crate::repo::git(&repo, &["rev-parse", "HEAD"]);
        sh(&repo, &["checkout", "-q", "main"]);
        let at = |dir: &Path, branch: &str| {
            let dir = dir.display().to_string();
            let mut s = Session::new("s".into(), "p".into(), dir, session::Backend::Claude);
            s.branch = Some(branch.into());
            s
        };
        let start = |dir: &Path, commit: Option<String>| promote::Start {
            dir: dir.to_path_buf(),
            commit,
        };
        let orch = at(&repo, "main");
        let gone = tmp.path().join("gone");
        assert_eq!(start_point(None, &orch), start(&repo, None));
        let there = at(tmp.path(), "worktree-old");
        assert_eq!(start_point(Some(&there), &orch), start(tmp.path(), None));
        let kept = at(&gone, "worktree-old");
        assert!(tip.is_some());
        assert_eq!(start_point(Some(&kept), &orch), start(&repo, tip));
        let deleted = at(&gone, "worktree-merged");
        assert_eq!(start_point(Some(&deleted), &orch), start(&repo, None));
    }

    #[test]
    fn worktrees_of_one_repo_are_one_repo() {
        use crate::repo::tests::sh;
        let tmp = tempfile::tempdir().unwrap();
        let (a, tree, b) = (
            tmp.path().join("a"),
            tmp.path().join("tree"),
            tmp.path().join("b"),
        );
        for repo in [&a, &b] {
            std::fs::create_dir(repo).unwrap();
            sh(repo, &["init", "-q"]);
            sh(repo, &["commit", "-q", "--allow-empty", "-m", "x"]);
        }
        sh(&a, &["worktree", "add", "-q", tree.to_str().unwrap()]);
        assert!(same_repo(&a, &tree));
        assert!(!same_repo(&a, &b));
        assert!(!same_repo(tmp.path(), tmp.path()));
    }

    #[test]
    fn orchestrator_cannot_be_a_worker() {
        let mut db = Db::open_in_memory().unwrap();
        let id = task_in(&mut db, "plan");
        assert!(start_worker(&mut db, &id, &start(Role::Orchestrator, Path::new("/x"))).is_err());
    }

    #[test]
    fn a_worker_needs_a_repo() {
        let plain = tempfile::tempdir().unwrap();
        let git = tempfile::tempdir().unwrap();
        crate::repo::tests::sh(git.path(), &["init", "-q"]);
        let orch = |dir: &Path| {
            Session::new(
                "o".into(),
                "p".into(),
                dir.display().to_string(),
                session::Backend::Claude,
            )
        };
        let e = worker_dir(&orch(plain.path()), false).unwrap_err();
        assert!(e.contains("not in a git repository"), "{e}");
        let dir = |p: &Path| Ok(p.display().to_string());
        assert_eq!(worker_dir(&orch(plain.path()), true), dir(plain.path()));
        assert_eq!(worker_dir(&orch(git.path()), false), dir(git.path()));
        let e = worker_dir(&orch(&plain.path().join("missing")), true).unwrap_err();
        assert!(e.contains("is gone"), "{e}");
    }

    #[test]
    fn missing_brief_is_refused() {
        let mut db = Db::open_in_memory().unwrap();
        let id = task_in(&mut db, "plan");
        let dir = tempfile::tempdir().unwrap();
        let none = dir.path().join("none.md");
        let e = start_worker(&mut db, &id, &start(Role::Implementer, &none)).unwrap_err();
        assert!(e.contains("missing or empty"), "{e}");
        let empty = dir.path().join("empty.md");
        std::fs::write(&empty, "").unwrap();
        let e = start_worker(&mut db, &id, &start(Role::Implementer, &empty)).unwrap_err();
        assert!(e.contains("missing or empty"), "{e}");
    }

    #[test]
    fn a_stuck_brief_handed_over_again_is_watched_again() {
        let mut db = Db::open_in_memory().unwrap();
        let t = task_in(&mut db, "plan");
        let dir = tempfile::tempdir().unwrap();
        let brief = dir.path().join("review.md");
        std::fs::write(&brief, "x").unwrap();
        let other = dir.path().join("notes.md");
        std::fs::write(&other, "x").unwrap();
        let wait = |state, at| Wait {
            line: "ready; reviewer; 1".into(),
            role: Role::Reviewer,
            state,
            at,
        };
        let again = |role, brief: &Path| {
            watch_again(&db, &t, dir.path(), role, brief, 900);
            db.doc_wait(&t, "review").unwrap()
        };
        let stuck = wait(WaitState::Stuck, 5);
        db.set_doc_wait(&t, "review", &stuck).unwrap();
        assert_eq!(again(Role::Tester, &brief), stuck);
        assert_eq!(again(Role::Reviewer, &other), stuck);
        assert_eq!(again(Role::Reviewer, &brief), wait(WaitState::Told, 900));
        // Only a stuck row changes.
        let acked = wait(WaitState::Acked, 5);
        db.set_doc_wait(&t, "review", &acked).unwrap();
        assert_eq!(again(Role::Reviewer, &brief), acked);
        // A worker's own brief, once it is recorded.
        let key = std::fs::canonicalize(&other).unwrap().display().to_string();
        let handed = WorkerBrief {
            path: key.clone(),
            role: Role::Reviewer,
            session_id: "no-such-session".into(),
        };
        db.set_worker_brief(&t, &handed).unwrap();
        db.set_doc_wait(&t, &key, &stuck).unwrap();
        watch_again(&db, &t, dir.path(), Role::Reviewer, &other, 900);
        assert_eq!(db.doc_wait(&t, &key), Some(wait(WaitState::Told, 900)));
    }

    #[test]
    fn goal_text_of_a_promoted_worker_is_its_title_and_brief() {
        let session = |prompt: String| {
            Session::new("w".into(), prompt, "/r".into(), session::Backend::Claude)
        };
        let brief = Path::new("/x/brief-chat.md");
        let mut worker = session(worker_prompt(Role::Implementer, "GUI", "t1", brief));
        worker.title = Some("chat".into());
        assert_eq!(goal_text(&worker), "chat. Brief: /x/brief-chat.md");
        assert_eq!(goal_text(&session("fix it\nnow".into())), "fix it\nnow");
    }

    #[test]
    fn goal_line_says_when_it_is_cut() {
        let id = "aaaaaaaa-1111-2222-3333-444444444444";
        assert_eq!(goal_line("\n fix it \n", id), Some("fix it".into()));
        assert_eq!(goal_line(" \n", id), None);
        let marker = "[… cut; in full: orchestra task goal --task aaaaaaaa]";
        assert_eq!(goal_line("a\nb", id), Some(format!("a {marker}")));
        let long = goal_line(&"é".repeat(101), id).unwrap();
        assert_eq!(long, format!("{} {marker}", "é".repeat(100)));
    }

    #[test]
    fn status_text_lists_documents() {
        let mut db = Db::open_in_memory().unwrap();
        let mut task = db
            .create_task(
                "no-such-session",
                "default",
                IngestKind::Feature,
                "plan",
                None,
            )
            .unwrap();
        assert!(!status_text(&db, &task).contains("Model:"));
        db.set_task_target(&task.id, Target::parse("claude:opus").as_ref())
            .unwrap();
        let out = status_text(&db, &task);
        assert!(
            out.contains("\nModel: Claude Code (opus) (new sessions of the task, workers too)\n"),
            "{out}"
        );
        // Use an id with no documents on disk.
        task.id = format!("test-{}", uuid::Uuid::now_v7());
        let out = status_text(&db, &task);
        assert!(
            out.contains("impl-plan.md  missing (written in Plan)"),
            "{out}"
        );
        assert!(out.contains("Sessions\n  none"), "{out}");
    }

    #[test]
    fn status_text_lists_worker_briefs() {
        let mut db = Db::open_in_memory().unwrap();
        let id = task_in(&mut db, "plan");
        let task = db.task(&id).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let brief = std::fs::canonicalize(dir.path())
            .unwrap()
            .join("brief-chat.md");
        std::fs::write(
            &brief,
            "> status: done; waiting_for: orchestrator; round: 2\n",
        )
        .unwrap();
        let handed = WorkerBrief {
            path: brief.display().to_string(),
            role: Role::Implementer,
            session_id: "no-such-session".into(),
        };
        db.set_worker_brief(&id, &handed).unwrap();
        let out = status_text(&db, &task);
        let line = out
            .lines()
            .find(|l| l.contains("brief-chat.md"))
            .unwrap_or_else(|| panic!("{out}"));
        assert!(
            line.ends_with("  done, waiting for orchestrator, round 2"),
            "{line}"
        );
        std::fs::remove_file(&brief).unwrap();
        assert!(status_text(&db, &task).contains("brief-chat.md  missing\n"));
    }

    #[test]
    fn task_model_setting() {
        assert!(matches!(
            parse_cli(&args(&["model"]), &seed()).unwrap().0,
            Cmd::Model { set: None }
        ));
        assert!(matches!(
            parse_cli(&args(&["model", "claude:opus"]), &seed()).unwrap().0,
            Cmd::Model { set: Some(s) } if s == "claude:opus"
        ));
        let mut db = Db::open_in_memory().unwrap();
        let id = task_in(&mut db, "plan");
        let opus = Target::parse("claude:opus");
        for who in [
            Caller::Human("shell"),
            Caller::Lead("default".into()),
            Caller::Member(Role::Orchestrator),
        ] {
            assert_eq!(may_set_model(&who, &id), Ok(()), "{who:?}");
            assert_eq!(
                set_model(&db, &id, opus.clone(), &who).unwrap(),
                "Sessions of this task started from now on use Claude Code (opus)."
            );
            assert_eq!(db.task_target(&id), opus);
            assert_eq!(
                set_model(&db, &id, None, &who).unwrap(),
                "Sessions of this task started from now on use their phase's model."
            );
            assert_eq!(db.task_target(&id), None);
        }
        for who in [Caller::Member(Role::Implementer), Caller::Outsider] {
            let refused = may_drive(&who, &id);
            assert!(refused.is_err());
            assert_eq!(may_set_model(&who, &id), refused);
            assert!(set_model(&db, &id, opus.clone(), &who).is_err());
        }
        assert_eq!(db.task_target(&id), None);
    }

    fn seed() -> Phases {
        Phases::seed()
    }

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn an_option_of_another_command_is_refused() {
        let args = |a: &[&str]| a.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        for (given, error) in [
            (&["list", "--head", "x"][..], "--head does not go with list"),
            (
                &["move", "done", "--limit", "3"],
                "--limit does not go with move",
            ),
            (
                &["status", "--parallel"],
                "--parallel does not go with status",
            ),
            (
                &["mode", "--project", "web"],
                "--project does not go with mode",
            ),
            (
                &["worker", "promote", "s", "--model", "m"],
                "--model does not go with worker promote",
            ),
        ] {
            let e = parse_cli(&args(given), &Phases::seed()).unwrap_err();
            assert!(e.starts_with(error), "{given:?}: {e}");
        }
        for given in [
            &["move", "done", "--task", "abc12345", "--said", "ok"][..],
            &["mode", "loop", "--project", "web"],
        ] {
            assert!(
                parse_cli(&args(given), &Phases::seed()).is_ok(),
                "{given:?}"
            );
        }
    }

    #[test]
    fn parse_cli_commands() {
        assert!(
            matches!(parse_cli(&args(&["move", "impl"]), &seed()).unwrap().0, Cmd::Move { to: k, said: None } if k == "implementation")
        );
        assert!(matches!(
            parse_cli(&args(&["move", "done", "--said", "close it"]), &seed()).unwrap().0,
            Cmd::Move { to, said: Some(s) } if to == "done" && s == "close it"
        ));
        assert!(matches!(
            parse_cli(&args(&["approve", "plan"]), &seed()).unwrap().0,
            Cmd::Approve {
                point: ApprovalPoint::Plan,
                said: None
            }
        ));
        assert!(matches!(
            parse_cli(&args(&["approve", "merge", "--said", "go"]), &seed()).unwrap().0,
            Cmd::Approve { point: ApprovalPoint::Merge, said: Some(s) } if s == "go"
        ));
        let (c, k) = parse_cli(&args(&["status", "--task", "abc12345"]), &seed()).unwrap();
        assert!(matches!(c, Cmd::Status));
        assert_eq!(k.as_deref(), Some("abc12345"));
        assert!(
            matches!(parse_cli(&args(&["doc", "impl"]), &seed()).unwrap().0, Cmd::Doc(d) if d.key == "impl-plan")
        );
        assert!(matches!(
            parse_cli(
                &args(&["worker", "start", "--role", "orchestrator", "--brief", "x"]),
                &seed()
            )
            .unwrap()
            .0,
            Cmd::WorkerStart {
                role: Role::Orchestrator,
                ..
            }
        ));
        assert!(matches!(
            parse_cli(
                &args(&[
                    "worker",
                    "start",
                    "--role",
                    "implementer",
                    "--brief",
                    "x",
                    "--title",
                    "Chat",
                    "--parallel",
                    "--same-card",
                    "--no-repo"
                ]),
                &seed()
            )
            .unwrap()
            .0,
            Cmd::WorkerStart {
                role: Role::Implementer,
                title: Some(t),
                parallel: true,
                same_card: true,
                no_repo: true,
                ..
            } if t == "Chat"
        ));
        let start = "worker start --role implementer --brief x";
        let start = |more: &str| {
            let a: Vec<String> = start
                .split(' ')
                .chain(more.split_whitespace())
                .map(str::to_string)
                .collect();
            parse_cli(&a, &seed()).map(|(cmd, _)| cmd)
        };
        assert!(matches!(
            start("--parallel").unwrap(),
            Cmd::WorkerStart {
                parallel: true,
                same_card: false,
                ..
            }
        ));
        assert_eq!(
            start("--same-card").unwrap_err(),
            "--same-card needs --parallel"
        );
        assert!(matches!(
            parse_cli(&args(&["worker", "promote", "w-1"]), &seed()).unwrap().0,
            Cmd::WorkerPromote { session, title: None, worktree: None } if session == "w-1"
        ));
        let a = args(&[
            "worker",
            "promote",
            "w-1",
            "--title",
            "GUI: chat",
            "--worktree",
            "../mine",
        ]);
        assert!(matches!(
            parse_cli(&a, &seed()).unwrap().0,
            Cmd::WorkerPromote { session, title: Some(t), worktree: Some(w) }
                if session == "w-1" && t == "GUI: chat" && w == Path::new("../mine")
        ));
        assert!(matches!(
            parse_cli(&args(&["parent-commit"]), &seed()).unwrap().0,
            Cmd::ParentCommit
        ));
        // The removed flag, spelled in two parts so no "--" + "replace" stays in this file.
        let removed = ["--", "replace"].concat();
        assert!(parse_cli(
            &args(&[
                "worker",
                "start",
                "--role",
                "implementer",
                "--brief",
                "x",
                &removed
            ]),
            &seed()
        )
        .unwrap_err()
        .contains(&format!("unknown option: {removed}")));
        assert!(matches!(
            parse_cli(
                &args(&[
                    "feedback",
                    "add",
                    "--kind",
                    "test",
                    "--said",
                    "a",
                    "--proposal",
                    "b"
                ]),
                &seed()
            )
            .unwrap()
            .0,
            Cmd::FeedbackAdd {
                phase: None,
                kind: FixKind::Test,
                ..
            }
        ));
        assert!(matches!(
            parse_cli(&args(&["feedback", "list", "--phase", "testing"]), &seed()).unwrap().0,
            Cmd::FeedbackList { phase: Some(p), limit: 20 } if p == "testing"
        ));
    }

    #[test]
    fn parse_cli_errors() {
        let err = |a: &[&str]| parse_cli(&args(a), &seed()).unwrap_err();
        assert!(err(&["approve", "both"]).contains("unknown approval point"));
        assert!(err(&["worker", "start", "--brief", "x"]).contains("--role"));
        assert!(err(&[
            "feedback",
            "add",
            "--kind",
            "lint",
            "--said",
            "a",
            "--proposal",
            "b"
        ])
        .contains("unknown kind"));
        assert!(err(&["worker", "promote"]).contains("needs a session"));
        assert!(err(&["frobnicate"]).contains("unknown command"));
        assert!(err(&["status", "--bogus"]).contains("unknown option"));
        assert!(err(&[]).starts_with("usage:"));
    }

    #[test]
    fn role_roundtrip() {
        for r in Role::ALL {
            assert_eq!(Role::parse(r.as_str()), Some(r));
        }
        assert_eq!(Role::parse(" Implementer "), Some(Role::Implementer));
        assert_eq!(Role::parse("impl"), None);
        assert_eq!(Role::Implementer.doc().key, "impl-plan");
        assert_eq!(Role::Orchestrator.doc().key, "plan");
    }

    #[test]
    fn role_brief_docs() {
        assert_eq!(Role::Implementer.brief_doc(), Some("impl-plan"));
        assert_eq!(Role::Tester.brief_doc(), Some("test-plan"));
        assert_eq!(Role::Reviewer.brief_doc(), Some("review"));
        assert_eq!(Role::Orchestrator.brief_doc(), None);
        for r in Role::ALL {
            if let Some(d) = r.brief_doc() {
                assert!(docs::spec(d).is_some(), "{d}");
            }
        }
    }

    #[test]
    fn move_by_label_after_rename() {
        let mut db = Db::open_in_memory().unwrap();
        let mut p = db.phases().get("implementation").unwrap().clone();
        p.label = "Build".into();
        db.update_phase(&p).unwrap();
        let (cmd, _) = parse_cli(&args(&["move", "build"]), &db.phases()).unwrap();
        assert!(
            matches!(&cmd, Cmd::Move { to: k, .. } if k == "implementation"),
            "{cmd:?}"
        );
        let id = task_in(&mut db, "plan");
        let m = move_task(&mut db, &id, "implementation", &Caller::Human("shell")).unwrap();
        assert_eq!(
            (m.from_label.as_str(), m.to_label.as_str()),
            ("Plan", "Build")
        );
        assert_eq!(m.to, "implementation");
        assert!(move_task(&mut db, &id, "bogus", &Caller::Human("shell"))
            .unwrap_err()
            .contains("unknown phase"));
        let e = move_task(&mut db, &id, "implementation", &Caller::Human("shell")).unwrap_err();
        assert!(e.contains("already in Build"), "{e}");
    }
}
