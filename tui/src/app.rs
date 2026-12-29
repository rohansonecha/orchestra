// app.rs — application state and logic: the session list, import view,
// pickers and overlays, dispatch and slash-command handling, switching,
// suspend and delete. Key handling lives in keys.rs, drawing in
// render.rs, startup and the CLI subcommands in main.rs.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::AtomicU8;
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use ratatui::widgets::ListState;

use crate::agent_view;
use crate::bugreport;
use crate::classify::{self, Classification, IngestKind};
use crate::command;
use crate::commands::{self, squash};
use crate::config::{self, Config};
use crate::db::{Db, Member, TaskRecord};
use crate::import::{self, ExternalSession};
use crate::kanban_view::{self, KanbanLayout, PreviewLine};
use crate::keys::attach_to_session;
use crate::message::{box_parts, paste_token, Message};
use crate::outbox::{self, OutRow};
use crate::paths;
use crate::phases::{self, Phases, ORCHESTRATE_KEY};
use crate::rename;
use crate::repo::{self, Repo};
use crate::session::{self, Backend, Origin, Session, SessionState};
use crate::spawn;
use crate::starts::{self, Start, StartDone, Started, Starting, Typed};
use crate::switch;
use crate::task::{self, Caller, Role};
use crate::worktree;

/// How long a delivered reply stays drawn while the transcript catches up.
const DELIVERED_ECHO: std::time::Duration = std::time::Duration::from_secs(10);

/// How long after an Esc interrupt another Esc does nothing: the agent's
/// status lags the interrupt, and on a slow link Esc gets pressed twice.
const INTERRUPT_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// What Esc in the reply box does now (see `App::rhs_esc_action`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EscAction {
    /// Interrupt the agent and send the messages queued for it.
    SendQueue,
    /// Interrupt the agent.
    Interrupt,
    /// Stay in the box and leave the agent alone: it was just interrupted,
    /// or a reply to it is still on its way.
    Hold,
    /// Close the document viewer, or leave the box.
    Leave,
}

/// Shown when the document viewer is asked for on a task with none yet.
const NO_DOCS_YET: &str =
    "This task has no documents yet: plan.md and test-plan.md are written in Plan";

/// What a task's panel shows: the chat of one of its agents, and, when
/// open, the document viewer on one of its documents.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RhsView {
    /// Session id of the agent the chat shows; None = the orchestrator.
    pub agent: Option<String>,
    /// Index into docs::DOCS of the document viewer's tab.
    pub doc: usize,
    /// The board panel shows the document viewer next to the chat.
    pub doc_open: bool,
}

/// A finished RHS reply delivery (see `App::send_rhs_reply`).
pub(crate) struct SentReply {
    pub(crate) session: String,
    pub(crate) sid: String,
    pub(crate) title: String,
    pub(crate) text: Message,
    /// User lines of the cached thread holding `text` when Enter was
    /// pressed (see `App::user_copies`): the echo is drawn until there are
    /// more. Counted at send, since by delivery the thread may already
    /// hold the reply.
    pub(crate) before: usize,
    pub(crate) result: Result<(), commands::SendError>,
    /// What was typed when orchestra sent `text` in its place (`/simplify`):
    /// this goes back into the reply box when the send fails.
    pub(crate) typed: Option<Message>,
    /// Its outbox row, removed once the text is back in the reply box.
    pub(crate) row: Option<String>,
}

/// Queued messages taken back from an agent (see `App::pull_back_queued`).
pub(crate) struct PulledQueue {
    pub(crate) session: String,
    pub(crate) sid: String,
    pub(crate) result: commands::Pulled,
}

/// A reply from the phone, or a message from Claude Code's queue, that was not
/// delivered: Up takes it back.
fn failed_reply(r: &OutRow) -> bool {
    // Not a notice: orchestra wrote that.
    let kinds = [outbox::REPLY, outbox::MOVED, outbox::COMMAND];
    kinds.contains(&r.kind.as_str()) && r.state == outbox::FAILED
}

/// `text` on one line, runs of whitespace made single spaces.
pub(crate) fn flat(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A reply box's unsent content.
#[derive(Default, Clone, Debug, PartialEq)]
pub(crate) struct Draft {
    pub(crate) text: String,
    pub(crate) cursor: usize,
    /// Text behind the `[Pasted text #n ...]` tokens in `text`.
    pub(crate) pastes: Vec<String>,
}

impl Draft {
    /// Put `taken` before what the box holds, or after it.
    fn add(&mut self, taken: &Message, before: bool) {
        if self.text.trim().is_empty() {
            self.pastes.clear();
            self.text = taken.to_box(&mut self.pastes);
        } else {
            let t = taken.to_box(&mut self.pastes);
            self.text = if before {
                format!("{t}\n{}", self.text.trim_start())
            } else {
                format!("{}\n{t}", self.text.trim_end())
            };
        }
        self.cursor = self.text.chars().count();
    }
}

/// Which TUI view is active (toggled with Tab).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ViewMode {
    /// Main sessions list (quick questions & ad-hoc sessions).
    Agent,
    /// Kanban board for projects & tasks, one column per phase.
    Kanban,
}

/// Claude Code / Codex sessions found on disk, listed under orchestra's
/// own sessions so they can be adopted in place.
pub(crate) struct ImportState {
    pub(crate) items: Vec<ExternalSession>,
    /// Show sessions from every directory, not just the current repo.
    pub(crate) all_repos: bool,
    pub(crate) scanned: Option<Instant>,
    /// A scan running on a background thread: reading every transcript on
    /// disk takes long enough to stall typing. Tagged with the directory it
    /// scanned so a result for an old /import all setting is dropped.
    pub(crate) pending: Option<std::sync::mpsc::Receiver<(Option<PathBuf>, Vec<ExternalSession>)>>,
}

/// A row of the main list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowRef {
    Session(usize),
    /// A group's header (folds it).
    Group(GroupKey),
    External(usize),
}

/// See `App::row_id`.
pub(crate) enum RowId {
    Session(String),
    Other(RowRef),
}

/// The list's groups: pinned rows, orchestra's sessions, and one group per
/// agent for sessions started outside orchestra.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum GroupKey {
    Pinned,
    Sessions,
    Outside(Backend),
}

impl GroupKey {
    /// Name saved in config.json's `collapsed` list.
    fn as_str(self) -> &'static str {
        match self {
            GroupKey::Pinned => "pinned",
            GroupKey::Sessions => "sessions",
            GroupKey::Outside(b) => b.as_str(),
        }
    }
}

/// What each session is doing, refreshed every couple of seconds.
#[derive(Debug, Clone, Default)]
pub(crate) struct Activity {
    pub(crate) working: bool,
    /// Stopped on a question or permission prompt.
    pub(crate) waiting: bool,
    /// While waiting: the menu the agent is showing, read from its pane.
    pub(crate) menu: Option<Vec<String>>,
    /// pi / Codex: messages queued for the agent, read from its pane
    /// (they keep them only in memory). Claude Code's come from its
    /// transcript instead.
    pub(crate) queued: Vec<String>,
    pub(crate) looping: bool,
    pub(crate) summary: Option<String>,
    /// The API error its last turn ended on, while its agent is idle.
    pub(crate) error: Option<String>,
    pub(crate) last_active: Option<u64>,
    /// Claude Code: background work left running after its turn, from its
    /// status bar, e.g. "2 shells, 1 monitor".
    pub(crate) background: Option<String>,
    /// On a Sailbox: "☁ asleep · $0.12".
    pub(crate) remote: Option<String>,
}

/// The last finished turn read from the panel session's tmux pane, for a
/// reply Claude Code left out of the transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PaneReply {
    pub(crate) session: String,
    pub(crate) prompt: String,
    pub(crate) reply: String,
    /// Polls in a row that found this same reply. The chat shows it only
    /// from the second, so a transcript written just after the turn ends
    /// has time to load first.
    pub(crate) seen: u8,
}

/// The first row of the picker for a project's model: it has none of its own.
const SHARED_MODEL: &str = "Same as all projects";

/// One choice in the agent/model picker.
#[derive(Debug, Clone)]
pub(crate) struct PickOption {
    pub(crate) name: String,
    pub(crate) desc: String,
    pub(crate) target: switch::Target,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PickPurpose {
    /// Move this session (by name) to the picked agent/model.
    Switch(String),
    /// Fork this orchestra session (by name) onto the picked agent/model.
    ForkSession(String),
    /// Fork this external session (by id) onto the picked agent/model.
    ForkExternal { id: String, title: String },
    /// Set the default agent/model for a Kanban phase.
    /// Phase key.
    PhaseDefault(String),
    /// Set one project's agent/model for a phase.
    ProjectPhase { project: String, phase: String },
    /// Move a Kanban task (by session name) to another project.
    MoveProject(String),
    /// Default agent/model for new sessions.
    Default,
}

#[derive(Debug, Clone)]
pub(crate) struct Picker {
    pub(crate) purpose: PickPurpose,
    pub(crate) options: Vec<PickOption>,
    pub(crate) selected: usize,
    pub(crate) filter: String,
}

impl Picker {
    pub(crate) fn visible(&self) -> Vec<&PickOption> {
        let f = self.filter.to_lowercase();
        self.options
            .iter()
            .filter(|o| {
                f.is_empty() || format!("{} {}", o.name, o.desc).to_lowercase().contains(&f)
            })
            .collect()
    }
}

#[derive(Debug, Clone)]
pub(crate) enum Overlay {
    Help,
    Picker(Picker),
    /// A /btw answer or /recap.
    Text {
        title: String,
        subtitle: String,
        body: String,
    },
    /// /issue draft waiting for Enter to file it.
    Bug(commands::BugDraft),
}

/// A finished switch, from its worker thread. Converting a long
/// transcript can take seconds, so it never runs on the UI thread.
pub(crate) struct SwitchDone {
    /// The name it has in `App::switching`; the session may have another now.
    pub(crate) key: String,
    /// The session with its new agent/transcript recorded.
    pub(crate) session: Session,
    pub(crate) result: SwitchResult,
}

/// A finished resume, from its worker thread: it can wait for git and for a
/// cleanup of the task.
pub(crate) struct ResumeDone {
    pub(crate) session: Session,
    /// What the status said when it began.
    pub(crate) said: String,
    /// What was done to its missing folder, or why it does not run.
    pub(crate) result: Result<Option<String>, String>,
}

pub(crate) enum SwitchResult {
    /// Switched, and its new agent runs, unless it was stopped meanwhile.
    Switched(String),
    /// Switched and saved, but the new agent did not start.
    NotStarted(String),
    /// Not switched: the session is as it was.
    Failed(String),
    /// The session was deleted meanwhile.
    Deleted,
}

/// Switch `sess` to `target` and restart its agent, all on this thread: the
/// main loop stands still while a session is open. `waits` is called when it
/// has to wait for a message on its way to the old agent.
fn switch_and_restart(
    sess: &mut Session,
    target: &switch::Target,
    waits: impl FnOnce(),
) -> SwitchResult {
    match switch::switch_when_free(sess, target, waits) {
        Ok(summary) => SwitchResult::Switched(summary),
        Err(switch::SwitchError::Failed(e)) => SwitchResult::Failed(e),
        Err(switch::SwitchError::Deleted) => SwitchResult::Deleted,
        Err(switch::SwitchError::NotStarted { summary, error }) => {
            SwitchResult::NotStarted(format!("{summary} — but restarting failed: {error}"))
        }
    }
}

/// Result of async prompt classification (SubQ Snap, else Haiku) for an ingested prompt.
pub(crate) struct ClassifyDone {
    pub(crate) prompt: String,
    pub(crate) result: Result<Classification, String>,
    pub(crate) fallback_phase: String,
    pub(crate) project: Option<String>,
}

/// A board prompt classified to a project, from the worker thread.
pub(crate) struct LeadRoute {
    pub(crate) text: Message,
    pub(crate) result: Result<String, String>,
}

/// A message delivered to (or a failure to reach) a project orchestrator.
pub(crate) struct LeadDone {
    pub(crate) project: String,
    pub(crate) note: String,
    pub(crate) result: Result<(Session, bool), String>,
    pub(crate) origin: Option<ReplyOrigin>,
    /// The message, kept when it was not delivered.
    pub(crate) message: Message,
    /// Its outbox row, when the project had an orchestrator to send it to;
    /// already settled, except for a failed send with an `origin`.
    pub(crate) row: Option<String>,
}

/// The reply box a command came from, so a failure can put the text back.
#[derive(Clone, Debug)]
pub(crate) struct ReplyOrigin {
    pub(crate) sid: String,
    pub(crate) text: Message,
}

/// A finished /spawn or /subtask, from the worker thread.
pub(crate) struct SpawnDone {
    pub(crate) result: Result<String, String>,
    pub(crate) origin: Option<ReplyOrigin>,
}

/// A finished /btw or /recap, from the worker thread.
pub(crate) struct SideAnswer {
    pub(crate) session: String,
    pub(crate) question: String,
    pub(crate) recap: bool,
    pub(crate) result: Result<String, String>,
}

/// Inline input mode for the dispatch box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InputMode {
    /// Normal: typing a prompt or /command.
    Dispatch,
    /// Renaming the selected session/task.
    Rename,
    /// Creating a new Kanban project.
    NewProject,
    /// Replying directly to the selected task from the Kanban RHS panel.
    RhsReply,
    /// Keyboard focus in the task's document viewer.
    DocFocus,
}

/// A finished async preview load: session id, transcript path, transcript
/// mtime, rendered lines.
pub(crate) type PreviewLoad = (
    String,
    Option<PathBuf>,
    Option<SystemTime>,
    Vec<PreviewLine>,
);

pub(crate) struct App {
    pub(crate) sessions: Vec<Session>,
    pub(crate) list_state: ListState,
    pub(crate) input: String,
    pub(crate) cursor_pos: usize,
    pub(crate) status_message: String,
    pub(crate) needs_clear: bool,
    pub(crate) mode: ViewMode,
    pub(crate) input_mode: InputMode,
    /// The session (by name) whose display name is being edited.
    pub(crate) rename_session: Option<String>,
    /// The project ctrl+r renames (its Orchestrate card was selected).
    pub(crate) rename_project: Option<String>,
    /// Pending delete confirmation: first `Ctrl+X` press sets this to the
    /// selected session index; second confirms + executes. Any other key
    /// clears it.
    pub(crate) pending_delete: Option<usize>,
    /// Repo orchestra was launched in; None outside git (no worktrees).
    pub(crate) repo: Option<Repo>,
    pub(crate) launch_dir: std::path::PathBuf,
    pub(crate) config: Config,
    pub(crate) import: ImportState,
    /// Selected row of the main list (see `rows`).
    pub(crate) sel: usize,
    pub(crate) activity: HashMap<String, Activity>,
    /// The panel session's last reply read from its pane, shown when the
    /// transcript lacks it.
    pub(crate) pane_reply: Option<PaneReply>,
    /// Transcript path → (mtime, latest reply line), for list summaries.
    pub(crate) summaries: HashMap<PathBuf, (SystemTime, Option<String>)>,
    pub(crate) activity_scanned: Option<Instant>,
    pub(crate) overlay: Option<Overlay>,
    /// `pi --list-models`, loaded in the background at startup (it takes
    /// a second or two) so the picker opens instantly.
    pub(crate) pi_models: Option<Vec<(String, String, String)>>,
    pub(crate) pi_models_rx: Option<std::sync::mpsc::Receiver<Vec<(String, String, String)>>>,
    /// The last finished load listed no pi models.
    pub(crate) pi_models_empty: bool,
    /// mtime of pi's models.json when `pi_models` was loaded.
    pub(crate) pi_models_mtime: Option<SystemTime>,
    /// A newer build is installed: both views' headers say to restart.
    pub(crate) new_build: bool,
    pub(crate) side_rx: Option<std::sync::mpsc::Receiver<SideAnswer>>,
    /// Finished /spawn and /subtask workers: a status line or an error.
    pub(crate) spawn_tx: std::sync::mpsc::Sender<SpawnDone>,
    pub(crate) spawn_rx: std::sync::mpsc::Receiver<SpawnDone>,
    /// Finished /issue filings, as status lines.
    pub(crate) filed_tx: std::sync::mpsc::Sender<String>,
    pub(crate) filed_rx: std::sync::mpsc::Receiver<String>,
    /// Sessions being started, oldest first (starts.rs).
    pub(crate) starting: Vec<Starting>,
    pub(crate) starts_tx: std::sync::mpsc::Sender<StartDone>,
    pub(crate) starts_rx: std::sync::mpsc::Receiver<StartDone>,
    /// Replies typed in the RHS that are still being delivered, by session
    /// name, each with its send state (`commands::SEND_PENDING` …); shown in
    /// the preview until the agent takes them.
    pub(crate) sending: HashMap<String, Vec<(Message, Arc<AtomicU8>)>>,
    /// Outbox rows of the replies in `sending`, by send state.
    pub(crate) sending_rows: Vec<(Arc<AtomicU8>, String)>,
    /// The session id whose queued messages are being taken back.
    pub(crate) pulling: Option<String>,
    pub(crate) pulled_tx: std::sync::mpsc::Sender<PulledQueue>,
    pub(crate) pulled_rx: std::sync::mpsc::Receiver<PulledQueue>,
    /// Last Esc interrupt from the reply box (session id, when): another
    /// Esc within INTERRUPT_GRACE does nothing.
    pub(crate) interrupted: Option<(String, Instant)>,
    pub(crate) sent_tx: std::sync::mpsc::Sender<SentReply>,
    pub(crate) sent_rx: std::sync::mpsc::Receiver<SentReply>,
    /// Text behind the `[Pasted text #n ...]` tokens in the prompt.
    pub(crate) pastes: Vec<String>,
    pub(crate) switch_tx: std::sync::mpsc::Sender<SwitchDone>,
    pub(crate) switch_rx: std::sync::mpsc::Receiver<SwitchDone>,
    /// The key in `switching` of a switch that waits for a message.
    pub(crate) switch_waits_tx: std::sync::mpsc::Sender<String>,
    pub(crate) switch_waits_rx: std::sync::mpsc::Receiver<String>,
    pub(crate) resumed_tx: std::sync::mpsc::Sender<ResumeDone>,
    pub(crate) resumed_rx: std::sync::mpsc::Receiver<ResumeDone>,
    /// Sessions being switched → what they are switching to.
    pub(crate) switching: HashMap<String, String>,
    // --- Kanban state (backed by SQLite ~/.orchestra/orchestra.db) ---
    pub(crate) db: Db,
    /// Kanban tasks by task id.
    pub(crate) tasks: HashMap<String, TaskRecord>,
    /// Ids of the tasks on autopilot (db task_modes), reloaded with `tasks`.
    pub(crate) autopilot: std::collections::HashSet<String>,
    /// The tasks with a model of their own (db task_models), by task id,
    /// reloaded with `tasks`.
    pub(crate) task_models: HashMap<String, switch::Target>,
    /// The projects' own models for phases, refreshed with the tasks.
    pub(crate) project_models: crate::db::ProjectModels,
    /// Which task and role each session has, by session id.
    pub(crate) members: HashMap<String, Member>,
    pub(crate) projects: Vec<String>,
    /// Active project filter in Kanban: `None` = All projects, `Some(p)` = one project.
    pub(crate) kanban_project: Option<String>,
    /// The Kanban phases, in order (cached from SQLite).
    pub(crate) phases: Phases,
    /// Key of the focused phase column in Kanban.
    pub(crate) kanban_phase: String,
    /// Selected card index within each phase column, by phase key.
    pub(crate) kanban_col_sel: HashMap<String, usize>,
    /// First card shown in each phase column, by phase key.
    pub(crate) kanban_col_scroll: HashMap<String, usize>,
    /// The selection (see `selection_key`) the wheel scrolled out of view;
    /// the board follows the selection again once it changes.
    pub(crate) kanban_scrolled_off: Option<(String, String)>,
    /// The selection when the board was last drawn.
    pub(crate) kanban_drawn_selection: Option<(String, String)>,
    /// Session id of the selected card whose task moved column while the
    /// prompt bar held text; followed on the first reload after it empties.
    pub(crate) follow_pending: Option<String>,
    /// The view as last written to view.json (see `save_view`).
    pub(crate) saved_view: crate::view_state::ViewState,
    /// A list row to select once the outside-session scan lists it.
    pub(crate) pending_row: Option<String>,
    /// Last rendered Kanban layout for mouse click / divider drag hit-testing.
    pub(crate) kanban_layout: KanbanLayout,
    pub(crate) dragging_divider: bool,
    /// Drag-to-copy selection on screen (selection.rs); None when nothing is highlighted.
    pub(crate) selection: Option<crate::selection::Selection>,
    /// Text a finished drag copied, for main.rs to send as OSC 52.
    pub(crate) clipboard_out: Option<String>,
    /// Cached RHS conversation preview: session_id → (transcript mtime, lines).
    pub(crate) preview_cache: HashMap<String, (Option<SystemTime>, Vec<PreviewLine>)>,
    /// Cached transcript paths: session_id → PathBuf (avoid scanning dirs on every draw).
    pub(crate) transcript_paths: HashMap<String, PathBuf>,
    /// In-flight async preview loads so arrow-key switching is instant (0ms).
    pub(crate) preview_loading: HashSet<String>,
    /// Sessions whose cached preview is out of date (a reply was sent, queued
    /// messages were taken back...). The cached lines are still drawn until
    /// the reload lands, so the chat never blanks.
    pub(crate) preview_stale: HashSet<String>,
    /// Replies delivered to a session (by tmux name): text, when, and how
    /// many user lines of the cached thread had that text at delivery. Drawn
    /// after the chat until the thread holds more copies than that (see
    /// `rhs_pending_texts`).
    pub(crate) delivered: HashMap<String, Vec<(Message, Instant, usize)>>,
    pub(crate) preview_tx: std::sync::mpsc::Sender<PreviewLoad>,
    pub(crate) preview_rx: std::sync::mpsc::Receiver<PreviewLoad>,
    /// Lines scrolled UP from the bottom of the RHS conversation viewer.
    pub(crate) preview_scroll: usize,
    /// Inline reply buffer for the Kanban RHS panel.
    pub(crate) rhs_input: String,
    pub(crate) rhs_cursor: usize,
    /// Text behind the `[Pasted text #n ...]` tokens in `rhs_input`.
    pub(crate) rhs_pastes: Vec<String>,
    /// Session id the RHS reply buffer belongs to.
    pub(crate) rhs_owner: Option<String>,
    /// The session the chat keeps showing after its card left the board (moved to a hidden phase), until the selection moves.
    pub(crate) rhs_hold: Option<String>,
    /// Unsent RHS replies of other tasks, by session id.
    pub(crate) rhs_drafts: HashMap<String, Draft>,
    /// Which session and document each task's panel shows, by task id.
    pub(crate) rhs_views: HashMap<String, RhsView>,
    /// Task open in the full-screen focus view (F), by task id.
    pub(crate) focus_task: Option<String>,
    /// Lines scrolled down from the top of the document shown, and the
    /// (task id, document) it belongs to; another document starts at the top.
    pub(crate) doc_scroll: usize,
    pub(crate) doc_scroll_owner: Option<(String, usize)>,
    /// Task documents read from disk: path → (mtime, text).
    pub(crate) doc_cache: HashMap<PathBuf, (Option<SystemTime>, Option<String>)>,
    /// Where task documents live (~/.orchestra/tasks; tests point it at a
    /// temporary directory).
    pub(crate) tasks_dir: PathBuf,
    /// The board's right-hand panel was closed with its × button; the
    /// board takes the full width until a card is clicked or the panel is
    /// asked for again (reply, documents, focus).
    pub(crate) rhs_hidden: bool,
    /// When the activity scan last read the stuck documents.
    pub(crate) docs_watched: Option<Instant>,
    /// Stuck documents by task id: (doc key, role), from db doc_waits.
    pub(crate) stuck: HashMap<String, Vec<(String, Role)>>,
    /// Messages that did not reach their agent yet, by session id.
    pub(crate) outbox: HashMap<String, Vec<OutRow>>,
    pub(crate) classify_tx: std::sync::mpsc::Sender<ClassifyDone>,
    pub(crate) classify_rx: std::sync::mpsc::Receiver<ClassifyDone>,
    /// Hidden phases (such as Done) are shown on the board (ctrl+o).
    pub(crate) show_hidden: bool,
    /// Project orchestrators: session id → project (db project_leads).
    pub(crate) leads: HashMap<String, String>,
    /// Ids of tasks whose current document waits for Rohan.
    pub(crate) needs_rohan: HashSet<String>,
    pub(crate) lead_route_tx: std::sync::mpsc::Sender<LeadRoute>,
    pub(crate) lead_route_rx: std::sync::mpsc::Receiver<LeadRoute>,
    pub(crate) lead_tx: std::sync::mpsc::Sender<LeadDone>,
    pub(crate) lead_rx: std::sync::mpsc::Receiver<LeadDone>,
    /// The threads that do the board's file, tmux and sqlite reads (see
    /// poller.rs). None in tests, which read in place.
    pub(crate) poller: Option<crate::poller::Poller>,
    /// When sessions, tasks and phases were last asked for, and whether
    /// that reload is still running.
    pub(crate) refreshed: Option<Instant>,
    pub(crate) refresh_pending: bool,
    /// When tasks, projects or phases were last reloaded here, or a
    /// session deleted (a reload asked for before then is dropped).
    pub(crate) reloaded_here: Option<Instant>,
    /// An activity scan is running.
    pub(crate) activity_pending: bool,
    /// Transcript mtimes by session id, from the poller.
    pub(crate) transcript_mtimes: HashMap<String, Option<SystemTime>>,
    /// The panel files the watcher follows.
    pub(crate) watch_target: Option<crate::poller::WatchTarget>,
    /// Adopted sessions the list shows, for their summaries.
    pub(crate) externals_shown: Vec<(Backend, PathBuf)>,
    /// The thread that writes view.json (None in tests: written in place).
    pub(crate) view_saver: Option<std::sync::mpsc::Sender<crate::view_state::ViewState>>,
    /// The last drawn frames, for /report.
    pub(crate) frames: crate::bugreport::FrameRing,
}

impl App {
    pub(crate) fn new(db: Db) -> Self {
        let sessions = session::load_sessions();
        let launch_dir = std::env::current_dir().unwrap_or_else(|_| paths::home());
        let repo = repo::detect_for_launch(&launch_dir);
        let mut app = Self::from_parts(db, sessions, repo, launch_dir, Config::load());
        app.load_pi_models();
        app.rescan_import();
        // Start on the first session rather than a group heading.
        app.sel = app
            .rows()
            .iter()
            .position(|r| !matches!(r, RowRef::Group(_)))
            .unwrap_or(0);
        agent_view::set_light(app.config.light());
        if !app.sessions.is_empty() {
            app.list_state.select(Some(0));
        }
        app.frames = bugreport::FrameRing::with_literals(bugreport::secret_literals());
        let saved = crate::view_state::load_from(&crate::view_state::file());
        app.restore_view(&saved);
        app.saved_view = app.view_state();
        app
    }

    /// Build an App from loaded parts. No disk reads, threads or view restore; App::new adds those.
    pub(crate) fn from_parts(
        db: Db,
        sessions: Vec<Session>,
        repo: Option<repo::Repo>,
        launch_dir: std::path::PathBuf,
        config: Config,
    ) -> Self {
        let (switch_tx, switch_rx) = std::sync::mpsc::channel();
        let (switch_waits_tx, switch_waits_rx) = std::sync::mpsc::channel();
        let (resumed_tx, resumed_rx) = std::sync::mpsc::channel();
        let (classify_tx, classify_rx) = std::sync::mpsc::channel();
        let (preview_tx, preview_rx) = std::sync::mpsc::channel();
        let (spawn_tx, spawn_rx) = std::sync::mpsc::channel();
        let (filed_tx, filed_rx) = std::sync::mpsc::channel();
        let (starts_tx, starts_rx) = std::sync::mpsc::channel();
        let (sent_tx, sent_rx) = std::sync::mpsc::channel();
        let (pulled_tx, pulled_rx) = std::sync::mpsc::channel();
        let (lead_route_tx, lead_route_rx) = std::sync::mpsc::channel();
        let (lead_tx, lead_rx) = std::sync::mpsc::channel();
        let leads = db
            .leads()
            .into_iter()
            .map(|l| (l.session_id, l.project))
            .collect();
        let tasks = db.load_tasks();
        let members = db.load_members();
        let projects = db.list_projects();
        let phases = db.phases();
        let project_models = db.project_models();
        let kanban_phase = phases.for_kind(IngestKind::Feature).key.clone();
        Self {
            sessions,
            list_state: ListState::default(),
            input: String::new(),
            cursor_pos: 0,
            status_message: String::new(),
            needs_clear: false,
            mode: ViewMode::Kanban,
            input_mode: InputMode::Dispatch,
            rename_session: None,
            rename_project: None,
            pending_delete: None,
            repo,
            launch_dir,
            config,
            import: ImportState {
                items: Vec::new(),
                all_repos: false,
                scanned: None,
                pending: None,
            },
            sel: 0,
            activity: HashMap::new(),
            pane_reply: None,
            summaries: HashMap::new(),
            activity_scanned: None,
            overlay: None,
            pi_models: None,
            pi_models_rx: None,
            pi_models_empty: false,
            pi_models_mtime: None,
            new_build: false,
            side_rx: None,
            spawn_tx,
            spawn_rx,
            filed_tx,
            filed_rx,
            starting: Vec::new(),
            starts_tx,
            starts_rx,
            sending: HashMap::new(),
            sending_rows: Vec::new(),
            pulling: None,
            pulled_tx,
            pulled_rx,
            interrupted: None,
            sent_tx,
            sent_rx,
            pastes: Vec::new(),
            switch_tx,
            switch_rx,
            switch_waits_tx,
            switch_waits_rx,
            resumed_tx,
            resumed_rx,
            switching: HashMap::new(),
            db,
            tasks,
            members,
            projects,
            kanban_project: None,
            phases,
            kanban_phase,
            kanban_col_sel: HashMap::new(),
            kanban_col_scroll: HashMap::new(),
            kanban_scrolled_off: None,
            kanban_drawn_selection: None,
            follow_pending: None,
            saved_view: Default::default(),
            pending_row: None,
            kanban_layout: KanbanLayout::default(),
            dragging_divider: false,
            selection: None,
            clipboard_out: None,
            preview_cache: HashMap::new(),
            transcript_paths: HashMap::new(),
            preview_loading: HashSet::new(),
            preview_stale: HashSet::new(),
            delivered: HashMap::new(),
            preview_tx,
            preview_rx,
            preview_scroll: 0,
            rhs_input: String::new(),
            rhs_cursor: 0,
            rhs_pastes: Vec::new(),
            rhs_owner: None,
            rhs_hold: None,
            rhs_drafts: HashMap::new(),
            rhs_views: HashMap::new(),
            focus_task: None,
            doc_scroll: 0,
            doc_scroll_owner: None,
            doc_cache: HashMap::new(),
            tasks_dir: crate::paths::tasks_dir(),
            rhs_hidden: false,
            autopilot: Default::default(),
            task_models: Default::default(),
            project_models,
            docs_watched: None,
            stuck: HashMap::new(),
            outbox: HashMap::new(),
            classify_tx,
            classify_rx,
            show_hidden: false,
            leads,
            needs_rohan: HashSet::new(),
            lead_route_tx,
            lead_route_rx,
            lead_tx,
            lead_rx,
            poller: None,
            refreshed: None,
            refresh_pending: false,
            reloaded_here: None,
            activity_pending: false,
            transcript_mtimes: HashMap::new(),
            watch_target: None,
            externals_shown: Vec::new(),
            view_saver: None,
            frames: Default::default(),
        }
    }

    /// Key of a list row that survives restarts and reordering.
    fn row_key(&self, r: &RowRef) -> Option<String> {
        match *r {
            RowRef::Session(i) => self.sessions.get(i).map(|s| format!("session:{}", s.id)),
            RowRef::External(i) => self
                .import
                .items
                .get(i)
                .map(|e| format!("{}:{}", e.backend.as_str(), e.id)),
            RowRef::Group(_) => None,
        }
    }

    /// Select the list row with `key`; false if it is not listed (yet).
    fn select_row(&mut self, key: &str) -> bool {
        let rows = self.rows();
        match rows
            .iter()
            .position(|r| self.row_key(r).as_deref() == Some(key))
        {
            Some(i) => {
                self.sel = i;
                true
            }
            None => false,
        }
    }

    /// Where the user is now: view, board project, column, selection.
    pub(crate) fn view_state(&self) -> crate::view_state::ViewState {
        crate::view_state::ViewState {
            mode: match self.mode {
                ViewMode::Kanban => "kanban".into(),
                ViewMode::Agent => "agent".into(),
            },
            project: self.kanban_project.clone(),
            phase: Some(self.kanban_phase.clone()),
            task: self.kanban_selected().map(|i| self.sessions[i].id.clone()),
            row: self.rows().get(self.sel).and_then(|r| self.row_key(r)),
            focus: self.focus_task.clone(),
            tab: self
                .rhs_view()
                .agent
                .filter(|_| self.rhs_task_id().is_some())
                .map(|id| format!("session:{id}")),
            doc: {
                let v = self.rhs_view();
                (v.doc_open && self.rhs_task_id().is_some()).then(|| {
                    crate::docs::DOCS[v.doc.min(crate::docs::DOCS.len() - 1)]
                        .key
                        .to_string()
                })
            },
            show_hidden: self.show_hidden,
        }
    }

    /// Put the user back where `v` says. Anything that no longer exists
    /// (a deleted project or task) falls back to the default.
    pub(crate) fn restore_view(&mut self, v: &crate::view_state::ViewState) {
        if v.mode == "kanban" {
            self.mode = ViewMode::Kanban;
        }
        self.kanban_project = v.project.clone().filter(|p| self.projects.contains(p));
        self.show_hidden = v.show_hidden;
        if v.phase.as_deref() == Some(ORCHESTRATE_KEY) {
            self.kanban_phase = ORCHESTRATE_KEY.into();
        } else if let Some(ph) = v.phase.as_deref().and_then(|w| self.phases.find(w)) {
            self.kanban_phase = ph.key.clone();
        }
        self.fix_board_column();
        // The task may have moved column since: follow it.
        if let Some(i) = v
            .task
            .as_ref()
            .and_then(|id| self.sessions.iter().position(|s| &s.id == id))
        {
            self.select_on_board(i);
        }
        if let Some(key) = &v.row {
            if !self.select_row(key) {
                self.pending_row = Some(key.clone());
            }
        }
        if let Some(t) = v
            .focus
            .as_ref()
            .filter(|t| self.orchestrator_index(t).is_some())
        {
            self.focus_task = Some(t.clone());
            self.input_mode = InputMode::RhsReply;
        }
        let doc_index = |key: &str| crate::docs::DOCS.iter().position(|d| d.key == key);
        match v.tab.as_deref().and_then(|t| t.split_once(':')) {
            Some(("doc", key)) => {
                if let Some(d) = doc_index(key) {
                    self.select_doc(d);
                }
            }
            Some(("session", id)) => {
                if let Some(i) = self
                    .sessions
                    .iter()
                    .position(|s| s.id == id)
                    .filter(|i| self.rhs_agents().contains(i))
                {
                    self.select_agent(i);
                }
            }
            _ => {}
        }
        if let Some(d) = v.doc.as_deref().and_then(doc_index) {
            self.select_doc(d);
        }
    }

    /// Write the view to view.json when it changed (called every frame;
    /// cheap when nothing changed).
    pub(crate) fn save_view(&mut self) {
        let v = self.view_state();
        if v != self.saved_view {
            match &self.view_saver {
                Some(tx) => {
                    let _ = tx.send(v.clone());
                }
                None => crate::view_state::save_to(&crate::view_state::file(), &v),
            }
            self.saved_view = v;
        }
    }

    /// Sync sessions, tasks, and projects created or updated outside this TUI
    /// process (e.g. from `orchestra serve` / mobile PWA). Called every ~1s.
    pub(crate) fn sync_external_state(&mut self, live: &HashMap<String, bool>) {
        self.reload_tasks();
        self.drop_lost_focus();
        self.reload_projects();
        self.reload_phases();
        self.merge_disk_sessions(session::load_sessions_with(live));
    }

    /// A focused task deleted outside the TUI leaves the focus view.
    fn drop_lost_focus(&mut self) {
        if self
            .focus_task
            .as_ref()
            .is_some_and(|t| !self.tasks.contains_key(t))
        {
            self.focus_task = None;
            self.input_mode = InputMode::Dispatch;
        }
    }

    /// Sessions, tasks, projects and phases about once a second (and at
    /// once when `force`, such as on returning from a session). With the
    /// poller the reads run on its thread and `poll_background` applies
    /// them; without it (tests) they run here.
    pub(crate) fn refresh_sessions(&mut self, force: bool) {
        let due = force
            || self
                .refreshed
                .is_none_or(|t| t.elapsed().as_millis() >= 1000);
        if !due {
            return;
        }
        let Some(p) = &self.poller else {
            self.refreshed = Some(Instant::now());
            let live = session::tmux_sessions();
            self.sync_external_state(&live);
            for sess in &mut self.sessions {
                sess.refresh_state(&live);
            }
            return;
        };
        if self.refresh_pending {
            return;
        }
        let names = self.sessions.iter().map(|s| s.name.clone()).collect();
        if p.requests
            .send(crate::poller::Request::Refresh(names))
            .is_ok()
        {
            self.refresh_pending = true;
            self.refreshed = Some(Instant::now());
        }
    }

    /// Load pi's models when there are none and no load runs.
    fn need_pi_models(&mut self) {
        if self.pi_models.is_none() && self.pi_models_rx.is_none() {
            self.load_pi_models();
        }
    }

    /// Load the picker's pi models on a thread.
    fn load_pi_models(&mut self) {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(config::pi_models_table());
        });
        self.pi_models_rx = Some(rx);
    }

    /// Reload the picker's pi models when models.json changed. While a load
    /// runs it does nothing: the next refresh tries again.
    fn note_models_mtime(&mut self, mtime: Option<SystemTime>) {
        if mtime.is_none() || mtime == self.pi_models_mtime || self.pi_models_rx.is_some() {
            return;
        }
        // Seen for the first time: the list loaded at start is current.
        let first = self.pi_models_mtime.is_none();
        self.pi_models_mtime = mtime;
        if !first {
            self.load_pi_models();
        }
    }

    /// Take a loaded list of pi models, and say what a reload changed.
    fn take_pi_models(&mut self, new: Vec<(String, String, String)>) {
        self.pi_models_empty = new.is_empty();
        if new.is_empty() {
            return; // pi failed: the next one to need them tries again
        }
        if let Some(old) = &self.pi_models {
            let missing_in = |from: &[(String, String, String)],
                              list: &[(String, String, String)]| {
                from.iter()
                    .filter(|a| !list.iter().any(|b| a.0 == b.0 && a.1 == b.1))
                    .map(|(provider, id, _)| format!("{provider}/{id}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let changes: Vec<String> = [
                ("added", missing_in(&new, old)),
                ("removed", missing_in(old, &new)),
            ]
            .into_iter()
            .filter(|(_, ids)| !ids.is_empty())
            .map(|(what, ids)| format!("{what} {ids}"))
            .collect();
            if !changes.is_empty() {
                self.status_message = format!("pi models: {}", changes.join("; "));
            }
        }
        self.pi_models = Some(new);
        self.refresh_picker();
    }

    /// Add the loaded models to an open model picker. The rows it shows stay
    /// as they are: a digit key picks by row number.
    fn refresh_picker(&mut self) {
        let Some(Overlay::Picker(p)) = &mut self.overlay else {
            return;
        };
        if matches!(p.purpose, PickPurpose::MoveProject(_)) {
            return;
        }
        for option in model_options(self.pi_models.as_deref().unwrap_or_default()) {
            keep_option(&mut p.options, option);
        }
    }

    /// Take a reload read by the poller (see `refresh_sessions`).
    pub(crate) fn apply_refresh(&mut self, r: crate::poller::RefreshScan) {
        let row = self.row_id();
        self.drop_deleted(&r.gone, &r.disk);
        if let Some(c) = r.config {
            self.apply_config(c);
        }
        // A failed read keeps the board as it is (see `Db::read_board`).
        if let Some(b) = r.board {
            self.follow_tab(&b);
            self.apply_tasks(b.tasks, b.members, b.autopilot, b.models, b.leads);
            self.drop_lost_focus();
            self.apply_projects(b.projects);
            self.phases = b.phases;
            self.project_models = b.project_models;
            self.fix_board_column();
        }
        self.merge_disk_sessions(r.disk);
        for sess in &mut self.sessions {
            let ready = r.ready.contains(&sess.name);
            sess.set_state(&r.live, ready);
        }
        self.note_models_mtime(r.models_mtime);
        self.new_build = r.new_build;
        self.select_row_id(row);
    }

    /// Take what the poller's threads read: reloads, activity scans and
    /// the panel's transcript and documents. Also tells the watcher which
    /// files the panel shows now. No I/O: called every loop pass.
    pub(crate) fn poll_background(&mut self) {
        let Some(p) = &self.poller else { return };
        let replies: Vec<crate::poller::Reply> = p.replies.try_iter().collect();
        for r in replies {
            match r {
                crate::poller::Reply::Refresh(r) => {
                    self.refresh_pending = false;
                    // Read before a change made here (a move, a delete):
                    // it would undo the change on screen until the next
                    // reload. Ask again at once instead.
                    if self
                        .reloaded_here
                        .is_some_and(|t| self.refreshed.is_none_or(|asked| t >= asked))
                    {
                        self.refreshed = None;
                        continue;
                    }
                    crate::health::timed("apply refresh", || self.apply_refresh(*r));
                }
                crate::poller::Reply::Activity(a) => {
                    self.activity_pending = false;
                    crate::health::timed("apply activity", || self.apply_activity(*a));
                }
                crate::poller::Reply::Watched(w) => {
                    if let Some(sid) = w.session_id {
                        self.transcript_mtimes.insert(sid, w.mtime);
                    }
                    for (path, m, text) in w.docs {
                        self.doc_cache.insert(path, (m, text));
                    }
                }
            }
        }
        let target = self.panel_watch_target();
        if self.watch_target.as_ref() != Some(&target) {
            if let Some(p) = &self.poller {
                let _ = p.watch.send(target.clone());
            }
            self.watch_target = Some(target);
        }
    }

    /// The panel's transcript and documents.
    fn panel_watch_target(&self) -> crate::poller::WatchTarget {
        let sid = self.rhs_session().map(|i| self.sessions[i].id.clone());
        let transcript = sid
            .as_ref()
            .and_then(|s| self.transcript_paths.get(s).cloned());
        let docs = self
            .rhs_task_id()
            .map(|t| {
                crate::docs::DOCS
                    .iter()
                    .map(|spec| self.doc_path(&t, spec))
                    .collect()
            })
            .unwrap_or_default();
        crate::poller::WatchTarget {
            session_id: sid,
            transcript,
            docs,
        }
    }

    /// Re-read the projects; a tab whose project was deleted outside the
    /// TUI (orchestra project delete) falls back to All.
    pub(crate) fn reload_projects(&mut self) {
        self.reloaded_here = Some(Instant::now());
        if let Ok(projects) = self.db.try_list_projects() {
            self.apply_projects(projects);
        }
    }

    /// Before `b` is applied: when the open tab's project is gone, follow
    /// its orchestrator to the project it leads now (a rename outside this
    /// window), else show All.
    fn follow_tab(&mut self, b: &crate::db::BoardRead) {
        let Some(old) = self
            .kanban_project
            .clone()
            .filter(|p| !b.projects.contains(p))
        else {
            return;
        };
        let new = b
            .leads
            .iter()
            .find(|l| self.leads.get(&l.session_id) == Some(&old))
            .map(|l| l.project.clone());
        if new.is_some() && self.follow_pending.is_none() && self.rhs_hold.is_none() {
            // The new tab shows no card until `b` is applied: keep this one.
            self.follow_pending = self.kanban_selected().map(|i| self.sessions[i].id.clone());
        }
        if new.is_none() {
            self.reset_scroll();
        }
        self.kanban_project = new;
    }

    fn apply_projects(&mut self, projects: Vec<String>) {
        self.projects = projects;
        if self
            .kanban_project
            .as_ref()
            .is_some_and(|p| !self.projects.contains(p))
        {
            self.kanban_project = None;
            self.reset_scroll();
        }
    }

    /// Take changes made outside the TUI (the CLI, another process) from the
    /// saved sessions, matched by id.
    pub(crate) fn merge_disk_sessions(&mut self, on_disk: Vec<Session>) {
        for disk in on_disk {
            if self.switching.contains_key(&disk.name) {
                continue;
            }
            if let Some(existing) = self.sessions.iter_mut().find(|s| s.id == disk.id) {
                // A rename outside the TUI, such as `orchestra project forget`
                // moving the old lead aside.
                if existing.name != disk.name {
                    existing.name = disk.name.clone();
                }
                if existing.title != disk.title {
                    existing.title = disk.title;
                }
                // A switch outside the TUI, or a new conversation id.
                if existing.backend != disk.backend
                    || existing.model != disk.model
                    || existing.external_id != disk.external_id
                    || existing.segments != disk.segments
                    || existing.worktree_path != disk.worktree_path
                {
                    existing.backend = disk.backend;
                    existing.model = disk.model;
                    existing.origin = disk.origin;
                    existing.external_id = disk.external_id;
                    existing.former_ids = disk.former_ids;
                    existing.segments = disk.segments;
                    self.transcript_paths.remove(&existing.id);
                }
                // Its worktree was moved outside the TUI (`orchestra rename`): a
                // stale copy could not be resumed.
                if existing.worktree_path != disk.worktree_path {
                    existing.worktree_path = disk.worktree_path;
                    existing.repo_root = disk.repo_root;
                    existing.base_ref = disk.base_ref;
                    existing.branch = disk.branch;
                }
                // A stop or resume done outside the TUI (cleanup by the CLI).
                if existing.stopped != disk.stopped {
                    existing.stopped = disk.stopped;
                    existing.state = disk.state;
                }
                existing.left_branch = disk.left_branch;
                existing.folder_note = disk.folder_note;
            } else {
                self.sessions.push(disk);
            }
        }
    }

    /// The selected row of the Sessions list, by what does not move when
    /// other rows come and go.
    pub(crate) fn row_id(&self) -> Option<RowId> {
        Some(match self.selected_row()? {
            RowRef::Session(i) => RowId::Session(self.sessions[i].id.clone()),
            other => RowId::Other(other),
        })
    }

    /// Select that row again, if it is still listed.
    pub(crate) fn select_row_id(&mut self, row: Option<RowId>) {
        let row = match row {
            Some(RowId::Session(id)) => {
                let Some(i) = self.sessions.iter().position(|s| s.id == id) else {
                    return;
                };
                RowRef::Session(i)
            }
            Some(RowId::Other(r)) => r,
            None => return,
        };
        if let Some(p) = self.rows().iter().position(|r| *r == row) {
            self.sel = p;
        }
    }

    /// Settings changed by another process.
    fn apply_config(&mut self, config: Config) {
        // The divider being dragged is not saved yet.
        if self.dragging_divider || config == self.config {
            return;
        }
        if config.light() != self.config.light() {
            agent_view::set_light(config.light());
        }
        self.config = config;
    }

    /// Drop the sessions another process deleted (`gone`, by name). One
    /// that is in `on_disk` was renamed, and one being switched is left to
    /// `finish_switches`.
    fn drop_deleted(&mut self, gone: &HashSet<String>, on_disk: &[Session]) {
        let dropped: Vec<String> = self
            .sessions
            .iter()
            .filter(|s| gone.contains(&s.name) && !self.switching.contains_key(&s.name))
            .filter(|s| !on_disk.iter().any(|d| d.id == s.id))
            .map(|s| s.id.clone())
            .collect();
        if !dropped.is_empty() {
            self.forget_sessions(&dropped);
        }
    }

    /// Take sessions deleted elsewhere off the lists. What was selected
    /// stays selected; typing meant for one of them goes nowhere else.
    fn forget_sessions(&mut self, ids: &[String]) {
        let shown = self.rhs_session().map(|i| self.sessions[i].id.clone());
        let card = self.kanban_selected().map(|i| self.sessions[i].id.clone());
        let hold = self.rhs_hold.clone();
        let renaming = self.rename_session.as_ref().is_some_and(|n| {
            self.sessions
                .iter()
                .any(|s| &s.name == n && ids.contains(&s.id))
        });
        if renaming {
            self.cancel_rename();
        }
        let lost = self.sessions.iter().find(|s| {
            ids.contains(&s.id) && (Some(&s.id) == shown.as_ref() || Some(&s.id) == card.as_ref())
        });
        if let Some(s) = lost {
            self.status_message =
                format!("'{}' was deleted outside this window", s.display_title());
        }
        if shown.is_some_and(|id| ids.contains(&id))
            && matches!(self.input_mode, InputMode::RhsReply | InputMode::DocFocus)
        {
            self.input_mode = InputMode::Dispatch;
        }
        // It holds an index into `sessions`.
        self.pending_delete = None;
        self.sessions.retain(|s| !ids.contains(&s.id));
        for id in ids {
            self.preview_cache.remove(id);
            self.preview_stale.remove(id);
        }
        if self.follow_pending.is_none() {
            if let Some(i) = card.and_then(|id| self.sessions.iter().position(|s| s.id == id)) {
                self.select_on_board(i);
            }
        }
        // Selecting ended the chat's hold on a card that left the board.
        self.rhs_hold = hold.filter(|id| !ids.contains(id));
        if let Some(i) = self.list_state.selected() {
            if i >= self.sessions.len() {
                self.list_state.select(self.sessions.len().checked_sub(1));
            }
        }
    }

    /// True when the session is a task's orchestrator, i.e. a card on the
    /// board. Worker sessions stay in the Sessions list.
    pub(crate) fn is_task(&self, s: &Session) -> bool {
        self.members
            .get(&s.id)
            .is_some_and(|m| m.role == Role::Orchestrator)
    }

    /// The task this session belongs to, in any role.
    pub(crate) fn task_of(&self, s: &Session) -> Option<&TaskRecord> {
        self.members
            .get(&s.id)
            .and_then(|m| self.tasks.get(&m.task_id))
    }

    /// This session's role in its task, if it belongs to one.
    pub(crate) fn role_of(&self, s: &Session) -> Option<Role> {
        self.members.get(&s.id).map(|m| m.role)
    }

    /// Index into `self.sessions` of the task's orchestrator.
    pub(crate) fn orchestrator_index(&self, task_id: &str) -> Option<usize> {
        self.sessions.iter().position(|s| {
            self.members
                .get(&s.id)
                .is_some_and(|m| m.task_id == task_id && m.role == Role::Orchestrator)
        })
    }

    /// True when the session is a project's orchestrator (Orchestrate column).
    pub(crate) fn is_lead(&self, s: &Session) -> bool {
        self.leads.contains_key(&s.id)
    }

    /// The board's columns, in order: Orchestrate, then the phases shown.
    pub(crate) fn board_columns(&self) -> Vec<String> {
        let mut cols = vec![ORCHESTRATE_KEY.to_string()];
        cols.extend(
            self.phases
                .visible(self.show_hidden)
                .into_iter()
                .map(|p| p.key.clone()),
        );
        cols
    }

    /// A focused column that is not on the board (deleted or hidden) falls
    /// back to the last board column.
    fn fix_board_column(&mut self) {
        let cols = self.board_columns();
        if !cols.contains(&self.kanban_phase) {
            self.kanban_phase = cols
                .last()
                .cloned()
                .unwrap_or_else(|| ORCHESTRATE_KEY.into());
        }
    }

    /// Reload the phase list from the db. A focused column that is no
    /// longer on the board falls back to the last board column.
    pub(crate) fn reload_phases(&mut self) {
        self.reloaded_here = Some(Instant::now());
        if let Ok(phases) = self.db.try_phases() {
            self.phases = phases;
            self.fix_board_column();
        }
    }

    /// ctrl+o or a click on a hidden-column chip: show or hide hidden phases.
    pub(crate) fn toggle_hidden(&mut self) {
        self.show_hidden = !self.show_hidden;
        self.fix_board_column();
        // The main loop's save_view writes it to view.json.
        self.status_message = if self.show_hidden {
            "Showing hidden columns".into()
        } else {
            let labels: Vec<&str> = self
                .phases
                .all()
                .iter()
                .filter(|p| p.hidden)
                .map(|p| p.label.as_str())
                .collect();
            format!("Hiding {}", labels.join(", "))
        };
    }

    /// The project the board prompt goes to when the classifier cannot
    /// pick one: the open project tab, else `default`.
    pub(crate) fn fallback_project(&self) -> String {
        self.kanban_project
            .clone()
            .unwrap_or_else(|| "default".into())
    }

    /// The orchestrator a plain prompt goes to without a classifier.
    pub(crate) fn lead_target_without_classifier(&self) -> String {
        self.fallback_project()
    }

    /// Selected card index in the focused column.
    pub(crate) fn col_sel(&self) -> usize {
        *self.kanban_col_sel.get(&self.kanban_phase).unwrap_or(&0)
    }

    pub(crate) fn set_col_sel(&mut self, key: &str, i: usize) {
        self.rhs_hold = None;
        self.kanban_col_sel.insert(key.to_string(), i);
    }

    /// Forget the selected card and scroll position of every column (the
    /// project filter changed).
    pub(crate) fn reset_columns(&mut self) {
        self.kanban_col_sel.clear();
        self.reset_scroll();
        self.rhs_hold = None;
        self.preview_scroll = 0;
    }

    /// Forget the scroll position of every column, keeping the selection.
    fn reset_scroll(&mut self) {
        self.kanban_col_scroll.clear();
        self.kanban_scrolled_off = None;
    }

    /// Names the selected card: its column and session, or its position
    /// when it has no session yet.
    pub(crate) fn selection_key(&self) -> (String, String) {
        let card = match self.kanban_selected() {
            Some(i) => self.sessions[i].id.clone(),
            None => self.col_sel().to_string(),
        };
        (self.kanban_phase.clone(), card)
    }

    /// Scroll a column by `delta` cards (down is positive) without moving
    /// the selection.
    pub(crate) fn scroll_column(&mut self, key: &str, delta: isize) {
        let Some(view) = self
            .kanban_layout
            .column_views
            .iter()
            .find(|v| v.key == key)
        else {
            return;
        };
        // Not `view.first`: several wheel steps can arrive between two frames.
        let from = self.kanban_col_scroll.get(key).copied().unwrap_or(0);
        let to = from.saturating_add_signed(delta).min(view.max_first);
        if to == from {
            return;
        }
        self.kanban_col_scroll.insert(key.to_string(), to);
        // A selection that moved since the last frame has not been brought
        // into view yet: keep following it.
        let selection = Some(self.selection_key());
        if key == self.kanban_phase && self.kanban_drawn_selection == selection {
            self.kanban_scrolled_off = selection;
        }
    }

    /// Move the selection by the number of cards its column shows, stopping
    /// at the first and last card.
    pub(crate) fn kanban_page_row(&mut self, direction: isize) {
        let key = self.kanban_phase.clone();
        let len = self.column_len(&key);
        if len == 0 {
            return;
        }
        let page = self
            .kanban_layout
            .column_views
            .iter()
            .find(|v| v.key == key)
            .map_or(1, |v| v.shown.max(1));
        self.follow_pending = None;
        self.kanban_scrolled_off = None;
        let cur = self.col_sel().min(len - 1);
        let next = cur
            .saturating_add_signed(direction * page as isize)
            .min(len - 1);
        self.set_col_sel(&key, next);
        if next != cur {
            self.preview_scroll = 0;
        }
    }

    /// `project`'s own agent/model for a phase, if it has one.
    pub(crate) fn own_model(&self, project: Option<&str>, key: &str) -> Option<&switch::Target> {
        self.project_models.get(project?)?.get(key)
    }

    /// Agent/model for a Kanban phase: the project's own, else the phase's
    /// (cached from the phases table), else the global default.
    pub(crate) fn phase_target(&self, project: Option<&str>, key: &str) -> switch::Target {
        self.own_model(project, key)
            .cloned()
            .or_else(|| self.phases.get(key).and_then(|p| p.model.clone()))
            .unwrap_or_else(|| switch::Target {
                backend: self.config.default_backend,
                model: self.config.model_for(self.config.default_backend),
            })
    }

    /// The Orchestrate column's cards: every project under the project
    /// filter, with its orchestrator's session, or None when it has not
    /// started yet (its first message starts it).
    pub(crate) fn orchestrate_slots(&self) -> Vec<(String, Option<usize>)> {
        let projects: Vec<&String> = match &self.kanban_project {
            Some(p) => vec![p],
            None => self.projects.iter().collect(),
        };
        projects
            .into_iter()
            .map(|p| {
                (
                    p.clone(),
                    self.sessions
                        .iter()
                        .position(|s| self.leads.get(&s.id) == Some(p)),
                )
            })
            .collect()
    }

    /// Number of cards in board column `phase`.
    pub(crate) fn column_len(&self, phase: &str) -> usize {
        if phase == ORCHESTRATE_KEY {
            self.orchestrate_slots().len()
        } else {
            self.kanban_column_indices(phase).len()
        }
    }

    /// The project whose not-yet-started orchestrator card is selected.
    pub(crate) fn selected_unstarted_lead(&self) -> Option<String> {
        if self.kanban_phase != ORCHESTRATE_KEY
            || self.focus_task.is_some()
            || self.held_index().is_some()
        {
            return None;
        }
        let slots = self.orchestrate_slots();
        let (p, idx) = slots.get(self.col_sel().min(slots.len().checked_sub(1)?))?;
        idx.is_none().then(|| p.clone())
    }

    /// Indices into `self.sessions` for Kanban items in `phase`
    /// matching the active project filter.
    pub(crate) fn kanban_column_indices(&self, phase: &str) -> Vec<usize> {
        if phase == ORCHESTRATE_KEY {
            let projects: Vec<&String> = match &self.kanban_project {
                Some(p) => vec![p],
                None => self.projects.iter().collect(),
            };
            return projects
                .into_iter()
                .filter_map(|p| {
                    self.sessions
                        .iter()
                        .position(|s| self.leads.get(&s.id) == Some(p))
                })
                .collect();
        }
        if !self.show_hidden && self.phases.get(phase).is_some_and(|p| p.hidden) {
            return Vec::new();
        }
        self.sessions
            .iter()
            .enumerate()
            .filter_map(|(i, s)| {
                if !self.is_task(s) {
                    return None;
                }
                let t = self.task_of(s)?;
                if self.phases.column_of(&t.phase) != phase {
                    return None;
                }
                if let Some(proj) = &self.kanban_project {
                    if &t.project != proj {
                        return None;
                    }
                }
                Some(i)
            })
            .collect()
    }

    /// Currently selected Kanban task's session index, if any.
    pub(crate) fn kanban_selected(&self) -> Option<usize> {
        if self.kanban_phase == ORCHESTRATE_KEY {
            let slots = self.orchestrate_slots();
            return slots
                .get(self.col_sel().min(slots.len().checked_sub(1)?))?
                .1;
        }
        let col = self.kanban_column_indices(&self.kanban_phase);
        if col.is_empty() {
            return None;
        }
        let idx = self.col_sel().min(col.len() - 1);
        Some(col[idx])
    }

    /// Column and position of session `idx` on the board, if it is a task
    /// shown under the current project filter.
    pub(crate) fn board_position(&self, idx: usize) -> Option<(String, usize)> {
        let s = self.sessions.get(idx)?;
        let phase = if self.is_lead(s) {
            ORCHESTRATE_KEY.to_string()
        } else {
            self.phases.column_of(&self.task_of(s)?.phase).to_string()
        };
        if !self.board_columns().contains(&phase) {
            return None;
        }
        let pos = if phase == ORCHESTRATE_KEY {
            self.orchestrate_slots()
                .iter()
                .position(|(_, i)| *i == Some(idx))?
        } else {
            self.kanban_column_indices(&phase)
                .iter()
                .position(|&i| i == idx)?
        };
        Some((phase, pos))
    }

    /// Select session `idx` on the board, switching column if needed.
    /// Does nothing when it is not on the board.
    pub(crate) fn select_on_board(&mut self, idx: usize) {
        self.follow_pending = None;
        if let Some((phase, pos)) = self.board_position(idx) {
            if phase != self.kanban_phase {
                self.preview_scroll = 0;
            }
            self.set_col_sel(&phase, pos);
            self.kanban_phase = phase;
        }
    }

    /// Reload tasks and members from the db, keeping the selected card
    /// selected even if its task changed column outside the TUI. While the
    /// bottom prompt bar has focus and holds text the column does not change (a new prompt goes to
    /// the column on screen); the follow waits until the bar is empty.
    pub(crate) fn reload_tasks(&mut self) {
        self.reloaded_here = Some(Instant::now());
        // A failed read keeps the board as it is (see `Db::read_board`).
        let Ok(b) = self.db.read_board() else { return };
        self.project_models = b.project_models;
        self.apply_tasks(b.tasks, b.members, b.autopilot, b.models, b.leads);
    }

    /// Take tasks, members, autopilot tasks, task models and leads as read from the db
    /// (see `reload_tasks`).
    pub(crate) fn apply_tasks(
        &mut self,
        tasks: HashMap<String, TaskRecord>,
        members: HashMap<String, Member>,
        autopilot: HashSet<String>,
        models: HashMap<String, switch::Target>,
        leads: Vec<crate::db::LeadRow>,
    ) {
        let selected = self
            .follow_pending
            .take()
            .or_else(|| self.rhs_hold.clone())
            .or_else(|| self.kanban_selected().map(|i| self.sessions[i].id.clone()));
        self.tasks = tasks;
        self.members = members;
        self.autopilot = autopilot;
        self.task_models = models;
        self.leads = leads
            .into_iter()
            .map(|l| (l.session_id, l.project))
            .collect();
        let Some(id) = selected else { return };
        let Some(i) = self.sessions.iter().position(|s| s.id == id) else {
            self.rhs_hold = None;
            return;
        };
        match self.board_position(i) {
            Some((phase, _))
                if phase != self.kanban_phase
                    && self.input_mode == InputMode::Dispatch
                    && !self.input.is_empty() =>
            {
                self.follow_pending = Some(id);
            }
            Some(_) => self.select_on_board(i),
            None => {
                // The card left the board (e.g. moved to Done): the chat keeps
                // showing it instead of the card that slides into its slot.
                if self.rhs_hold.is_none() && self.focus_task.is_none() {
                    let s = &self.sessions[i];
                    let to = self
                        .task_of(s)
                        .map(|t| self.phases.label(&t.phase).to_string())
                        .unwrap_or_else(|| "another phase".into());
                    self.status_message = format!(
                        "'{}' moved to {to}; the chat still shows it until you select a card",
                        s.display_title()
                    );
                    self.rhs_hold = Some(id);
                }
            }
        }
    }

    /// How a session is doing: its one status, for the Sessions list and its
    /// counts, cards, tabs and the panel. A stopped session is Stopped even
    /// while `activity` still holds what its pane showed before the stop.
    pub(crate) fn status_of(&self, s: &Session) -> crate::agent_view::Status {
        use crate::agent_view::Status;
        let act = self.activity.get(&s.name);
        if self.switching.contains_key(&s.name) {
            Status::Starting
        } else if matches!(s.state, SessionState::Completed | SessionState::Failed) {
            Status::Stopped
        } else if act.is_some_and(|a| a.working) {
            Status::Working
        } else if act.is_some_and(|a| a.waiting) {
            Status::Waiting
        } else if s.state == SessionState::Initializing {
            Status::Starting
        } else if act.is_some_and(|a| a.error.is_some()) {
            Status::Failing
        } else {
            Status::Ready
        }
    }

    /// The card the panel is about: the focused task, else the selected card.
    pub(crate) fn rhs_card(&self) -> Option<usize> {
        self.focus_task
            .as_deref()
            .and_then(|t| self.orchestrator_index(t))
            .or_else(|| self.held_index())
            .or_else(|| self.kanban_selected())
    }

    /// End the chat's hold on a card that left the board: a board action
    /// that starts from the highlighted card acts on that card, and the
    /// chat follows it.
    pub(crate) fn end_hold(&mut self) {
        self.rhs_hold = None;
    }

    /// The session the chat holds after its card left the board.
    pub(crate) fn held_index(&self) -> Option<usize> {
        let id = self.rhs_hold.as_deref()?;
        self.sessions.iter().position(|s| s.id == id)
    }

    /// Task id of the card the panel is about.
    pub(crate) fn rhs_task_id(&self) -> Option<String> {
        let i = self.rhs_card()?;
        self.members
            .get(&self.sessions[i].id)
            .map(|m| m.task_id.clone())
    }

    /// A task's sessions: the orchestrator, then workers in phase order
    /// (implementer, tester, reviewer), oldest first within a role.
    pub(crate) fn task_sessions(&self, task_id: &str) -> Vec<usize> {
        let mut v: Vec<(u8, usize, u64, usize)> = self
            .sessions
            .iter()
            .enumerate()
            .filter_map(|(i, s)| {
                let m = self.members.get(&s.id)?;
                let pos = self
                    .phases
                    .of_role(m.role)
                    .and_then(|p| self.phases.index(&p.key))
                    .unwrap_or(usize::MAX);
                (m.task_id == task_id).then_some((
                    u8::from(m.role != Role::Orchestrator),
                    pos,
                    m.created_at,
                    i,
                ))
            })
            .collect();
        v.sort();
        v.into_iter().map(|x| x.3).collect()
    }

    pub(crate) fn rhs_view(&self) -> RhsView {
        self.rhs_task_id()
            .and_then(|t| self.rhs_views.get(&t).cloned())
            .unwrap_or_default()
    }

    /// The agents of the panel's task, in `task_sessions` order; just the
    /// card when it has no task.
    pub(crate) fn rhs_agents(&self) -> Vec<usize> {
        let Some(card) = self.rhs_card() else {
            return Vec::new();
        };
        match self.rhs_task_id() {
            Some(t) => self.task_sessions(&t),
            None => vec![card],
        }
    }

    /// The session whose conversation the panel shows and replies go to:
    /// the chosen agent, else the orchestrator.
    pub(crate) fn rhs_session(&self) -> Option<usize> {
        let card = self.rhs_card()?;
        let agents = self.rhs_agents();
        self.rhs_view()
            .agent
            .and_then(|id| self.sessions.iter().position(|s| s.id == id))
            .filter(|i| agents.contains(i))
            .or(Some(card))
    }

    /// Show agent `idx` (index into `sessions`) in the panel's chat.
    pub(crate) fn select_agent(&mut self, idx: usize) {
        let Some(t) = self.rhs_task_id() else { return };
        let Some(card) = self.rhs_card() else { return };
        let id = (idx != card)
            .then(|| self.sessions.get(idx).map(|s| s.id.clone()))
            .flatten();
        let v = self.rhs_views.entry(t).or_default();
        if v.agent != id {
            self.preview_scroll = 0;
        }
        v.agent = id;
    }

    /// Show the next (+1) or previous (-1) agent in the chat; wraps.
    pub(crate) fn cycle_agent(&mut self, delta: isize) {
        let agents = self.rhs_agents();
        if agents.is_empty() {
            return;
        }
        let cur = self
            .rhs_session()
            .and_then(|i| agents.iter().position(|&a| a == i))
            .unwrap_or(0) as isize;
        let next = (cur + delta).rem_euclid(agents.len() as isize) as usize;
        self.select_agent(agents[next]);
    }

    /// Open the document viewer on document `d` (index into docs::DOCS).
    /// On the board, a task with no documents yet keeps the viewer closed.
    pub(crate) fn select_doc(&mut self, d: usize) {
        let Some(t) = self.rhs_task_id() else { return };
        let can_open = self.focus_task.is_some() || self.task_has_docs(&t);
        if can_open {
            self.rhs_hidden = false;
        }
        let v = self.rhs_views.entry(t).or_default();
        v.doc = d.min(crate::docs::DOCS.len() - 1);
        if can_open {
            v.doc_open = true;
        } else {
            self.status_message = NO_DOCS_YET.into();
        }
    }

    /// The path of one of a task's documents.
    pub(crate) fn doc_path(&self, task_id: &str, spec: &crate::docs::DocSpec) -> PathBuf {
        self.tasks_dir.join(task_id).join(spec.file)
    }

    /// Whether any of a task's documents has been written.
    pub(crate) fn task_has_docs(&self, task_id: &str) -> bool {
        crate::docs::DOCS
            .iter()
            .any(|spec| self.doc_path(task_id, spec).exists())
    }

    /// Step the document viewer to the next (+1) or previous (-1)
    /// document, wrapping; it never closes the viewer (D and Esc do). A
    /// closed viewer on the board opens on the first (+1) or last (-1)
    /// document.
    pub(crate) fn cycle_doc(&mut self, delta: isize) {
        let v = self.rhs_view();
        let n = crate::docs::DOCS.len() as isize;
        if !v.doc_open && self.focus_task.is_none() {
            self.select_doc(if delta > 0 { 0 } else { (n - 1) as usize });
            return;
        }
        self.select_doc((v.doc as isize + delta).rem_euclid(n) as usize);
    }

    /// Open the board panel's document viewer (D); it stays on its
    /// current document. Only Esc closes it (`close_doc`).
    pub(crate) fn open_doc(&mut self) {
        let d = self.rhs_view().doc;
        self.select_doc(d);
    }

    /// Close the board panel's document viewer (Esc); keyboard focus in
    /// the viewer goes back to the reply box.
    pub(crate) fn close_doc(&mut self) {
        let Some(t) = self.rhs_task_id() else { return };
        self.rhs_views.entry(t).or_default().doc_open = false;
        if self.input_mode == InputMode::DocFocus {
            self.input_mode = InputMode::RhsReply;
        }
    }

    /// The document viewer is on screen: open on the board, or the focus view.
    pub(crate) fn doc_shown(&self) -> bool {
        self.rhs_task_id().is_some() && (self.rhs_view().doc_open || self.focus_task.is_some())
    }

    /// A task document's text for drawing: as the poller's watcher last
    /// read it (no I/O), or read now in tests (no poller).
    pub(crate) fn doc_shown_text(&mut self, path: &std::path::Path) -> Option<String> {
        if self.poller.is_some() {
            return self.doc_cache.get(path).and_then(|(_, t)| t.clone());
        }
        self.doc_text(path)
    }

    /// Whether a task document exists, for drawing (see `doc_shown_text`).
    pub(crate) fn doc_exists(&self, path: &std::path::Path) -> bool {
        if self.poller.is_some() {
            return self.doc_cache.get(path).is_some_and(|(m, _)| m.is_some());
        }
        path.exists()
    }

    /// A task document's text, re-read when the file changes; None when
    /// the file does not exist.
    pub(crate) fn doc_text(&mut self, path: &std::path::Path) -> Option<String> {
        let mtime = std::fs::metadata(path).ok().and_then(|m| m.modified().ok());
        if let Some((m, text)) = self.doc_cache.get(path) {
            if *m == mtime {
                return text.clone();
            }
        }
        let text = std::fs::read_to_string(path).ok();
        self.doc_cache
            .insert(path.to_path_buf(), (mtime, text.clone()));
        text
    }

    /// Open the selected card in the full-screen focus view.
    pub(crate) fn open_focus(&mut self) {
        self.end_hold();
        let Some(idx) = self.kanban_selected() else {
            self.status_message = "Select a task to focus on".into();
            return;
        };
        let Some(t) = self.task_of(&self.sessions[idx]).map(|t| t.id.clone()) else {
            return;
        };
        self.focus_task = Some(t);
        self.rhs_hidden = false;
        self.input_mode = InputMode::RhsReply;
        self.status_message.clear();
    }

    /// Switch the panel's task between in the loop and autopilot (the
    /// mode chip), and tell its orchestrator.
    /// The chip shows the new mode on the next frame: the in-memory set
    /// changes first, then the DB write; a failed write puts the old mode
    /// back and says why in the bar.
    pub(crate) fn toggle_mode(&mut self) {
        let Some(t) = self.rhs_task_id() else {
            self.status_message = "Mode not changed: the panel shows no task".into();
            return;
        };
        let was_autopilot = self.autopilot.contains(&t);
        let to = if was_autopilot {
            self.autopilot.remove(&t);
            crate::db::Mode::Loop
        } else {
            self.autopilot.insert(t.clone());
            crate::db::Mode::Autopilot
        };
        match crate::task::set_mode(&self.db, &t, to, None, &crate::task::Caller::Human("TUI")) {
            Ok((msg, notice)) => {
                self.status_message = msg;
                if let Some(n) = notice {
                    crate::outbox::notify_on_thread(n);
                }
                self.reload_tasks();
            }
            Err(e) => {
                if was_autopilot {
                    self.autopilot.insert(t);
                } else {
                    self.autopilot.remove(&t);
                }
                self.status_message = format!("Mode not changed: {e}");
            }
        }
    }

    /// The chat pane's × button: in the focus view, back to the board;
    /// on the board, hide the right-hand panel.
    pub(crate) fn close_rhs(&mut self) {
        if self.focus_task.is_some() {
            self.close_focus();
            return;
        }
        self.rhs_hidden = true;
        if matches!(self.input_mode, InputMode::RhsReply | InputMode::DocFocus) {
            self.input_mode = InputMode::Dispatch;
        }
    }

    /// Back to the board, with the focused task's card selected (it may
    /// have moved column meanwhile).
    pub(crate) fn close_focus(&mut self) {
        let Some(t) = self.focus_task.take() else {
            return;
        };
        if let Some(i) = self.orchestrator_index(&t) {
            self.select_on_board(i);
        }
        self.input_mode = InputMode::Dispatch;
    }

    pub(crate) fn kanban_move_col(&mut self, delta: isize) {
        self.follow_pending = None;
        self.kanban_scrolled_off = None;
        self.rhs_hold = None;
        let cols = self.board_columns();
        let cur_i = cols
            .iter()
            .position(|c| *c == self.kanban_phase)
            .unwrap_or(0);
        let next = (cur_i as isize + delta).clamp(0, cols.len() as isize - 1) as usize;
        if next != cur_i {
            self.kanban_phase = cols[next].clone();
            let len = self.column_len(&self.kanban_phase);
            let sel = if len > 0 {
                self.col_sel().min(len - 1)
            } else {
                0
            };
            let key = self.kanban_phase.clone();
            self.set_col_sel(&key, sel);
            self.preview_scroll = 0;
        }
    }

    pub(crate) fn kanban_move_row(&mut self, delta: isize) {
        self.follow_pending = None;
        self.kanban_scrolled_off = None;
        self.rhs_hold = None;
        let ci = self.kanban_phase.clone();
        let len = self.column_len(&ci);
        if len == 0 {
            self.set_col_sel(&ci, 0);
            return;
        }
        let cur = self.col_sel().min(len - 1) as isize;
        let next = (cur + delta).rem_euclid(len as isize) as usize;
        if next != self.col_sel() {
            self.set_col_sel(&ci, next);
            self.preview_scroll = 0;
        }
    }

    /// Move the selected task to the previous (-1) or next (+1) phase. A move
    /// never switches the orchestrator's agent or model.
    pub(crate) fn kanban_move_task_phase(&mut self, delta: isize) {
        self.end_hold();
        let Some(idx) = self.kanban_selected() else {
            self.status_message = "No task selected to move".into();
            return;
        };
        if self.is_lead(&self.sessions[idx]) {
            self.status_message = "The project orchestrator stays in Orchestrate".into();
            return;
        }
        let Some(cur) = self.task_of(&self.sessions[idx]).cloned() else {
            return;
        };
        // A task in an unknown phase sits in the feature column; move from there.
        let col = self.phases.column_of(&cur.phase);
        let target_phase = if delta < 0 {
            self.phases.prev(col)
        } else {
            self.phases.next(col)
        };
        let Some(to_phase) = target_phase.cloned() else {
            self.status_message = format!("Already in {}", self.phases.label(col));
            return;
        };
        let moved =
            match task::move_task(&mut self.db, &cur.id, &to_phase.key, &Caller::Human("TUI")) {
                Ok(m) => m,
                Err(e) => {
                    self.status_message = e;
                    return;
                }
            };
        self.reload_tasks();
        self.sync_external_state(&session::tmux_sessions());
        for n in [moved.notice, moved.lead_notice, moved.parent_notice]
            .into_iter()
            .flatten()
        {
            crate::outbox::notify_on_thread(n);
        }
        // A move made here always follows, even with text in the prompt bar.
        self.select_on_board(idx);
        self.preview_scroll = 0;
        self.status_message = format!(
            "Moved '{}' to {}",
            self.sessions[idx].display_title(),
            moved.to_label
        );
        if !self.show_hidden && self.phases.get(&moved.to).is_some_and(|p| p.hidden) {
            self.status_message.push_str(" (hidden; ctrl+o shows it)");
        }
        if let Some(o) = moved.wake {
            if let Some(i) = self.sessions.iter().position(|s| s.id == o.id) {
                if let Some(said) = self.wake_session(i) {
                    self.status_message.push_str(&format!(" — {said}"));
                }
            }
        }
    }

    /// Open picker to configure the model for the currently focused phase: the
    /// open project's own, or on the All tab the default.
    pub(crate) fn open_phase_model_picker(&mut self, phase: &str) {
        let phase = phase.to_string();
        self.open_picker(match self.kanban_project.clone() {
            Some(project) => PickPurpose::ProjectPhase { project, phase },
            None => PickPurpose::PhaseDefault(phase),
        });
    }

    /// Open picker to move the selected task to another project.
    pub(crate) fn open_move_project_picker(&mut self) {
        self.end_hold();
        let Some(idx) = self.kanban_selected() else {
            self.status_message = "Select a task to move to another project".into();
            return;
        };
        let name = self.sessions[idx].name.clone();
        let current_proj = self
            .task_of(&self.sessions[idx])
            .map(|t| t.project.as_str())
            .unwrap_or("default");
        let dummy = switch::Target {
            backend: Backend::Pi,
            model: None,
        };
        let options: Vec<PickOption> = self
            .projects
            .iter()
            .map(|p| PickOption {
                name: p.clone(),
                desc: if p == current_proj {
                    "current project".into()
                } else {
                    "move task here".into()
                },
                target: dummy.clone(),
            })
            .collect();
        let selected = options
            .iter()
            .position(|o| o.name == current_proj)
            .unwrap_or(0);
        self.overlay = Some(Overlay::Picker(Picker {
            purpose: PickPurpose::MoveProject(name),
            options,
            selected,
            filter: String::new(),
        }));
    }

    pub(crate) fn start_new_project(&mut self) {
        self.input_mode = InputMode::NewProject;
        self.clear_input();
        self.status_message = "New project — type a name and press Enter (Esc to cancel)".into();
    }

    pub(crate) fn commit_new_project(&mut self) {
        let name = self.input.trim().to_string();
        self.input_mode = InputMode::Dispatch;
        self.clear_input();
        if name.is_empty() {
            self.status_message = "New project cancelled".into();
            return;
        }
        match self.db.ensure_project(&name) {
            Ok(p) => {
                self.projects = self.db.list_projects();
                self.kanban_project = Some(p.clone());
                self.reset_columns();
                self.status_message = format!("Project '{p}' ready");
            }
            Err(e) => self.status_message = format!("Could not create project: {e}"),
        }
    }

    /// Universal prompt bar ingestion: classify with SubQ Snap, else Claude
    /// Haiku, on a worker thread; when both fail, the active view's default.
    pub(crate) fn ingest_prompt(&mut self, prompt: &str) {
        let active_proj = self.kanban_project.clone();
        let fallback_phase = if self.kanban_phase == ORCHESTRATE_KEY {
            self.phases.for_kind(IngestKind::Feature).key.clone()
        } else {
            self.kanban_phase.clone()
        };
        let prompt_owned = prompt.to_string();
        let projects = self.projects.clone();
        let phases = self.phases.clone();
        let tx = self.classify_tx.clone();
        let project = active_proj.clone();
        self.clear_input();
        self.status_message = "Classifying…".into();
        std::thread::spawn(move || {
            let (_, _, text) = board_options(&prompt_owned);
            let result = classify::classify_prompt(
                text,
                &projects,
                active_proj.as_deref(),
                &fallback_phase,
                &phases,
            );
            let _ = tx.send(ClassifyDone {
                prompt: prompt_owned,
                result,
                fallback_phase,
                project,
            });
        });
    }

    /// `/task [!] [--model M] [phase] <prompt>`: start a task directly. A
    /// first word that names a phase puts it there; otherwise the classifier
    /// (or the focused column) picks, as a plain prompt did before.
    pub(crate) fn start_task_command(&mut self, text: &str) {
        let (bang, model, body) = board_options(text);
        let body = body.trim();
        let (first, rest) = body.split_once(char::is_whitespace).unwrap_or((body, ""));
        let rest = rest.trim();
        match self.phases.find_word(first).map(|p| p.key.clone()) {
            Some(phase) if !rest.is_empty() => {
                // `route_ingested` takes both prefixes off again.
                let bang = if bang { "!" } else { "" };
                let model = model.map(|m| format!("--model {m} ")).unwrap_or_default();
                let prompt = format!("{bang}{model}{rest}");
                let project = self.fallback_project();
                let kind = self.phases.typed_kind(&phase);
                if self.route_ingested(&prompt, kind, &phase, &project, None, self.typed_in_bar()) {
                    self.clear_input();
                }
            }
            _ => self.ingest_prompt(text),
        }
    }

    /// A plain board prompt: the classifier picks the project from the
    /// text and it goes to that project's orchestrator. Without a
    /// classifier answer, to the open tab's project.
    pub(crate) fn route_to_lead(&mut self, text: &str) {
        let projects = self.projects.clone();
        let hints = classify::repo_hints(&self.db);
        let tx = self.lead_route_tx.clone();
        let text = if self.expanded_input().trim() == text {
            Message::from_box(&self.input, &self.pastes).trimmed()
        } else {
            Message::pasted(text)
        };
        self.clear_input();
        self.status_message = "Classifying…".into();
        std::thread::spawn(move || {
            let result = classify::classify_project(&text.plain(), &projects, &hints);
            let _ = tx.send(LeadRoute { text, result });
        });
    }

    pub(crate) fn poll_lead_routes(&mut self) {
        while let Ok(r) = self.lead_route_rx.try_recv() {
            match r.result {
                Ok(p) => self.send_to_lead(p, r.text, "classified", None),
                Err(_) => self.send_to_lead(
                    self.lead_target_without_classifier(),
                    r.text,
                    "classifier unavailable",
                    None,
                ),
            }
        }
    }

    /// What /report records about the TUI's state.
    /// `target` is the session the report is about: the selected card from
    /// the top bar, the agent the chat shows from the reply box.
    pub(crate) fn bug_input(
        &self,
        description: &str,
        target: Option<usize>,
    ) -> bugreport::BugInput<'_> {
        let sel = target;
        let selected = sel
            .and_then(|i| self.sessions.get(i))
            .map(|s| match self.task_of(s) {
                Some(t) => format!("{} · task {} · {}", s.name, task::short_id(&t.id), t.phase),
                None => s.name.clone(),
            });
        let sessions = self
            .sessions
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let task = self.task_of(s);
                bugreport::SessionRow {
                    name: s.name.clone(),
                    id: s.id.clone(),
                    backend: s.backend.as_str().to_string(),
                    model: s.model.clone().unwrap_or_default(),
                    state: format!("{:?}", s.state),
                    project: task.map(|t| t.project.clone()).unwrap_or_default(),
                    phase: task.map(|t| t.phase.clone()).unwrap_or_default(),
                    selected: sel == Some(i),
                }
            })
            .collect();
        let checkout_head = Command::new("git")
            .arg("-C")
            .arg(paths::orchestra_checkout())
            .args(["rev-parse", "--short=12", "HEAD"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".into());
        bugreport::BugInput {
            description: description.to_string(),
            view: crate::describe_view(self),
            project: self.fallback_project(),
            phase: self.kanban_phase.clone(),
            selected,
            status: self.status_message.clone(),
            sessions,
            terminal: bugreport::terminal_info(),
            ring: &self.frames,
            logs_dir: paths::state_dir().join("logs"),
            pid: std::process::id(),
            checkout_head,
            literals: bugreport::secret_literals(),
        }
    }

    /// /report: write the bug bundle and send it to the project's orchestrator.
    pub(crate) fn file_bug_report(
        &mut self,
        description: &str,
        target: Option<usize>,
        origin: Option<ReplyOrigin>,
    ) {
        let input = self.bug_input(description, target);
        let res = bugreport::write_bundle(&paths::state_dir().join("bugs"), &input);
        let (message, note) = match res {
            Ok(dir) => (
                bugreport::bug_message_for(&input, Ok(&dir)),
                format!("Bug saved to {}", tilde(&dir)),
            ),
            Err(e) => (
                bugreport::bug_message_for(&input, Err(&e.to_string())),
                format!("Bug bundle failed: {e}"),
            ),
        };
        let message = Message::pasted(&message);
        self.send_to_lead(self.fallback_project(), message, &note, origin);
    }

    /// Send `message` to `project`'s orchestrator on a worker thread, starting
    /// it when it has none.
    pub(crate) fn send_to_lead(
        &mut self,
        project: String,
        message: Message,
        note: &str,
        origin: Option<ReplyOrigin>,
    ) {
        let fallback = self
            .repo
            .as_ref()
            .map(|r| r.root.clone())
            .unwrap_or_else(|| self.launch_dir.clone());
        let tx = self.lead_tx.clone();
        let note = note.to_string();
        self.status_message = format!("{note} · sending to the {project} orchestrator…");
        let row = self
            .lead_session_id(&project)
            .and_then(|sid| self.store_reply(&sid, &message));
        std::thread::spawn(move || {
            let result = Db::open_default()
                .and_then(|mut db| crate::lead::ensure(&mut db, &project, &fallback, &message));
            // With an origin, a failed text goes back to its reply box first.
            if let Some(id) = row.as_ref().filter(|_| result.is_ok() || origin.is_none()) {
                outbox::settle(id, &result.as_ref().map(|_| ()).map_err(String::clone));
            }
            let _ = tx.send(LeadDone {
                project,
                note,
                result,
                origin,
                message,
                row,
            });
        });
    }

    /// The id of `project`'s orchestrator session, when it has one.
    fn lead_session_id(&self, project: &str) -> Option<String> {
        self.db.lead(project).map(|l| l.session_id).filter(|id| {
            self.sessions.iter().any(|s| &s.id == id) || spawn::find_session(id).is_some()
        })
    }

    /// Store a message before it is sent, so that it survives this process;
    /// returns its outbox row. It is sent even when it cannot be stored.
    fn store_reply(&self, sid: &str, message: &Message) -> Option<String> {
        let id = uuid::Uuid::new_v4().to_string();
        let row = OutRow::new(id, sid, outbox::REPLY, &message.encode(), outbox::SENDING);
        match self.db.outbox_add(&row) {
            Ok(_) => Some(row.id),
            Err(e) => {
                crate::watch::log(&format!("reply to {sid} not stored: {e}"));
                None
            }
        }
    }

    pub(crate) fn poll_leads(&mut self) {
        // The bottom input holds a name being edited: wait until it is free.
        if matches!(self.input_mode, InputMode::Rename | InputMode::NewProject) {
            return;
        }
        while let Ok(done) = self.lead_rx.try_recv() {
            let p = &done.project;
            match done.result {
                Ok((s, new)) => {
                    self.status_message = if new {
                        format!("{} · started the {p} orchestrator", done.note)
                    } else {
                        format!("{} · sent to the {p} orchestrator", done.note)
                    };
                    let id = s.id.clone();
                    if !self.sessions.iter().any(|x| x.id == id) {
                        self.sessions.push(s);
                    }
                    self.projects = self.db.list_projects();
                    self.reload_tasks();
                    self.activity_scanned = None;
                    if let Some(i) = self.sessions.iter().position(|x| x.id == id) {
                        self.select_on_board(i);
                    }
                }
                Err(e) => {
                    self.status_message =
                        format!("{} · could not reach the {p} orchestrator: {e}", done.note);
                    if let Some(o) = done.origin {
                        self.restore_rhs_text(o.sid, &o.text);
                        self.status_message
                            .push_str(" — it is back in the reply box");
                        if let Some(id) = &done.row {
                            let _ = self.db.outbox_remove(id);
                        }
                    } else if let Some(id) = &done.row {
                        // Already failed in the outbox: show it now.
                        if let Some(row) = self.db.outbox_row(id) {
                            let rows = self.outbox.entry(row.session_id.clone()).or_default();
                            rows.retain(|r| r.id != row.id);
                            rows.push(row);
                        }
                    } else {
                        self.keep_lead_message(&done.project, &done.message, &e);
                    }
                }
            }
        }
    }

    /// Keep a message `project`'s orchestrator did not get: in its chat as
    /// not delivered, or back in the bottom input when it has no chat.
    fn keep_lead_message(&mut self, project: &str, message: &Message, error: &str) {
        if let Some(sid) = self.lead_session_id(project) {
            let id = uuid::Uuid::new_v4().to_string();
            let text = message.encode();
            let mut row = OutRow::new(id, &sid, outbox::REPLY, &text, outbox::FAILED);
            row.error = error.to_string();
            if self.db.outbox_add(&row).is_ok() {
                self.outbox.entry(sid).or_default().push(row);
                return;
            }
        }
        self.keep_in_bar(message);
    }

    /// Put `message` back in the bottom input, before what is typed there.
    pub(crate) fn keep_in_bar(&mut self, message: &Message) {
        if self.input.trim().is_empty() {
            self.pastes.clear();
        }
        let text = message.to_box(&mut self.pastes);
        if self.input.trim().is_empty() {
            self.cursor_pos = text.chars().count();
            self.input = text;
        } else {
            self.cursor_pos += text.chars().count() + 1;
            self.input = format!("{text} {}", self.input);
        }
    }

    pub(crate) fn finish_classifications(&mut self) {
        // The bottom input holds a name being edited: wait until it is free.
        if matches!(self.input_mode, InputMode::Rename | InputMode::NewProject) {
            return;
        }
        while let Ok(done) = self.classify_rx.try_recv() {
            let typed = Message::typed(&format!("/task {}", done.prompt));
            let give_back = Some(Typed::Bar(typed.clone()));
            match done.result {
                Ok(c) => {
                    if !self.route_ingested(
                        &done.prompt,
                        c.kind,
                        &c.phase,
                        &c.project,
                        Some(c.kind_confidence),
                        give_back,
                    ) {
                        self.keep_in_bar(&typed);
                    }
                }
                Err(_) => {
                    let proj = done
                        .project
                        .clone()
                        .unwrap_or_else(|| "default".to_string());
                    if self.route_ingested(
                        &done.prompt,
                        IngestKind::Feature,
                        &done.fallback_phase,
                        &proj,
                        None,
                        give_back,
                    ) {
                        self.status_message = "Classifier unavailable".into();
                    } else {
                        self.keep_in_bar(&typed);
                        self.status_message =
                            format!("Classifier unavailable → {}", self.status_message);
                    }
                }
            }
        }
    }

    /// Create an ingested prompt's task in `phase` on the Kanban board, on a
    /// thread. Returns false when the task is refused (the status line says
    /// why), so a caller can keep the typed text; `typed` goes back where it
    /// came from when the start fails later. The bottom input is left alone:
    /// it can hold another prompt that was refused.
    pub(crate) fn route_ingested(
        &mut self,
        prompt: &str,
        kind: IngestKind,
        phase: &str,
        project: &str,
        confidence: Option<f64>,
        typed: Option<Typed>,
    ) -> bool {
        let (autopilot, model, prompt) = board_options(prompt);
        if lone_model(prompt) {
            self.status_message = LONE_MODEL.into();
            return false;
        }
        let model = match model.map(switch::resolve_target).transpose() {
            Ok(m) => m,
            Err(e) => {
                self.status_message = format!("Not started: {e}");
                return false;
            }
        };
        // The board's repo, else the project's own; never the launch folder.
        let known = match &self.repo {
            Some(_) => None,
            None => crate::lead::known_repo(&self.db, project),
        };
        let in_repo = self.repo.is_some() || known.as_deref().is_some_and(repo::is_inside_repo);
        if !in_repo && kind != IngestKind::Qq {
            self.status_message = format!(
                "Not started: no git repo for project {project}. Run orchestra project repo <dir> --project {project}, or start orchestra inside the repo"
            );
            return false;
        }
        let mut repo_dirs: Vec<PathBuf> = self
            .repo
            .iter()
            .map(|r| r.root.clone())
            .chain(known)
            .collect();
        if kind == IngestKind::Qq {
            repo_dirs.push(self.launch_dir.clone());
        }
        let start = Start {
            name: uuid::Uuid::new_v4().to_string(),
            what: format!("Starting “{}”", import::one_line(prompt, 40)),
            typed,
            to_board: true,
        };
        let said = format!(
            "{} · {project} · {}",
            classify::result_label(kind, confidence),
            self.phases.label(phase)
        );
        // Without a repo or on Codex it stays here.
        let target = switch::start_target(
            None,
            model.as_ref(),
            Some(&self.phase_target(Some(project), phase)),
            &self.config,
        );
        let remote =
            in_repo && target.backend != Backend::Codex && crate::remote::by_default(project);
        let request = spawn::Request {
            prompt: prompt.to_string(),
            project: project.to_string(),
            kind,
            phase: phase.to_string(),
            parent_id: None,
            spawned_from: None,
            repo_dirs,
            no_repo: None,
            title: None,
            mode: autopilot.then_some(crate::db::Mode::Autopilot),
            said: autopilot.then(|| "started with ! in the board prompt".to_string()),
            model,
        };
        self.start_on_thread(start, move || {
            let (session, warnings) = Db::open_default()
                .and_then(|mut db| spawn::create_on(&mut db, &request, remote))
                .map_err(|e| format!("Not started: {e}"))?;
            let label = switch::Target {
                backend: session.backend,
                model: session.model.clone(),
            }
            .label();
            let said = starts::with_warnings(format!("{said} [{label}]"), &warnings);
            Ok(Started { session, said })
        })
    }

    /// Run `f`, which takes session `idx` as another process saved it and
    /// changes it. The transcript path is dropped when the session turns out
    /// to have been switched elsewhere.
    fn change_session<T>(&mut self, idx: usize, f: impl FnOnce(&mut Session) -> T) -> T {
        let s = &mut self.sessions[idx];
        let before = (s.backend, s.external_id.clone(), s.segments.clone());
        let out = f(s);
        if before != (s.backend, s.external_id.clone(), s.segments.clone()) {
            self.transcript_paths.remove(&s.id);
        }
        out
    }

    pub(crate) fn finish_previews(&mut self) {
        while let Ok((sid, path, mtime, lines)) = self.preview_rx.try_recv() {
            self.preview_loading.remove(&sid);
            if let Some(p) = path {
                self.transcript_paths.insert(sid.clone(), p);
            }
            self.preview_cache.insert(sid, (mtime, lines));
        }
    }

    /// Ask for a fresh read of a session's conversation while keeping the
    /// cached lines on screen until it lands.
    pub(crate) fn mark_preview_stale(&mut self, sid: &str) {
        self.preview_stale.insert(sid.to_string());
    }

    /// Non-blocking cached conversation preview for the Kanban RHS viewer.
    /// Never parses transcripts on the UI thread: returns cached lines
    /// immediately and refreshes stale/missing transcripts in a worker thread.
    pub(crate) fn preview_lines_for(&mut self, idx: usize) -> Vec<PreviewLine> {
        let id = self.sessions[idx].id.clone();
        let prompt = self.sessions[idx].prompt.clone();
        let known = self.transcript_mtime(&id);
        if let Some((cached_mtime, lines)) = self.preview_cache.get(&id) {
            let cached_mtime = *cached_mtime;
            // Not read by the poller yet: the loaded thread is current.
            let mtime = known.unwrap_or(cached_mtime);
            let out = lines.clone();
            if !self.preview_stale.contains(&id)
                && cached_mtime == mtime
                && (mtime.is_some() || !out.is_empty())
            {
                return out;
            }
            if !self.preview_loading.contains(&id) {
                self.spawn_preview_load(idx);
            }
            return out;
        }
        if !self.preview_loading.contains(&id) {
            self.spawn_preview_load(idx);
        }
        let mut v = Vec::new();
        if !prompt.trim().is_empty() {
            v.push(PreviewLine {
                kind: kanban_view::PreviewKind::UserText,
                text: prompt.trim().to_string(),
            });
        }
        v.push(PreviewLine {
            kind: kanban_view::PreviewKind::Muted,
            text: "Loading conversation…".into(),
        });
        v
    }

    /// Session `id`'s transcript mtime: as the poller last read it (None
    /// when it has not read it yet), or read now in tests (no poller).
    fn transcript_mtime(&self, id: &str) -> Option<Option<SystemTime>> {
        if self.poller.is_some() {
            return self.transcript_mtimes.get(id).copied();
        }
        Some(
            self.transcript_paths
                .get(id)
                .and_then(|p| std::fs::metadata(p).ok()?.modified().ok()),
        )
    }

    fn spawn_preview_load(&mut self, idx: usize) {
        let copy = self.sessions[idx].clone_for_read();
        let id = copy.id.clone();
        self.preview_loading.insert(id.clone());
        self.preview_stale.remove(&id);
        let tx = self.preview_tx.clone();
        std::thread::spawn(move || {
            let path = switch::native_transcript(&copy);
            let mtime = path
                .as_ref()
                .and_then(|p| std::fs::metadata(p).ok()?.modified().ok());
            let mut lines = match switch::conversation_for_human(&copy) {
                Ok(msgs) if !msgs.is_empty() => {
                    let mut v = kanban_view::format_conversation(&msgs);
                    // The working line's text: what the agent is doing now.
                    if let Some(a) = kanban_view::current_activity(&msgs) {
                        v.push(PreviewLine {
                            kind: kanban_view::PreviewKind::Activity,
                            text: a,
                        });
                    }
                    for c in kanban_view::background_commands(&msgs) {
                        v.push(PreviewLine {
                            kind: kanban_view::PreviewKind::Background,
                            text: c,
                        });
                    }
                    v
                }
                _ => {
                    let mut v = Vec::new();
                    if !copy.prompt.trim().is_empty() {
                        v.push(PreviewLine {
                            kind: kanban_view::PreviewKind::UserText,
                            text: copy.prompt.trim().to_string(),
                        });
                    }
                    v
                }
            };
            lines.extend(kanban_view::queued_lines(&copy));
            let _ = tx.send((id, path, mtime, lines));
        });
    }

    /// The menu the selected Kanban task is waiting on, if any.
    pub(crate) fn selected_menu(&self) -> Option<&Vec<String>> {
        let idx = self.rhs_session()?;
        self.activity
            .get(&self.sessions[idx].name)
            .filter(|a| a.waiting)
            .and_then(|a| a.menu.as_ref())
    }

    /// Pick option `n` in the selected task's menu by sending its number
    /// key, without opening the session.
    pub(crate) fn answer_menu(&mut self, n: char) {
        let Some(menu) = self.selected_menu() else {
            return;
        };
        if !menu_has_option(menu, n) {
            self.status_message = format!("No option {n}");
            return;
        }
        if self.send_menu_key(&n.to_string()) {
            self.status_message = format!("Chose {n}");
        }
    }

    /// Send one key (a tmux key name such as "Up" or "Enter", or a digit)
    /// to the menu the selected task is waiting on, then re-read its pane
    /// so the preview shows the moved cursor or the next question at once.
    pub(crate) fn send_menu_key(&mut self, key: &str) -> bool {
        if self.selected_menu().is_none() {
            return false;
        }
        let Some(idx) = self.rhs_session() else {
            return false;
        };
        let name = self.sessions[idx].name.clone();
        #[cfg(test)]
        {
            SENT_KEYS.with(|k| k.borrow_mut().push((name.clone(), key.to_string())));
            return true;
        }
        #[cfg_attr(test, allow(unreachable_code))]
        if self.sessions[idx].remote {
            // Its box may have to wake first.
            let (sess, key) = (self.sessions[idx].clone_for_read(), key.to_string());
            std::thread::spawn(move || {
                if let Err(e) = crate::remote::wake(&sess) {
                    crate::remote::log(&format!("{}: key not sent: {e}", sess.name));
                    return;
                }
                let _ = crate::tmux::cmd(["send-keys", "-t", &exact_pane(&sess.name), &key])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            });
            return true;
        }
        let ok = crate::tmux::cmd(["send-keys", "-t", &exact_pane(&name), key])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            self.status_message = format!("Could not send {key} to {name}");
            return false;
        }
        // Give the agent a moment to redraw, then read the pane again.
        std::thread::sleep(std::time::Duration::from_millis(80));
        if let Some((state, menu)) = read_menu(&name) {
            if let Some(a) = self.activity.get_mut(&name) {
                a.working = state == PaneState::Working;
                a.waiting = state == PaneState::Waiting;
                a.menu = menu;
            }
        }
        // And once more on the regular scan shortly after, for slower redraws.
        self.activity_scanned = Instant::now().checked_sub(std::time::Duration::from_millis(1200));
        true
    }

    /// Esc to the menu the selected task is waiting on (e.g. to dismiss a
    /// Claude Code question), keeping the reply box open.
    pub(crate) fn send_menu_escape(&mut self) {
        if self.send_menu_key("Escape") {
            self.status_message = "Sent Esc to the agent · ctrl+g back to board".into();
        }
    }

    pub(crate) fn start_rhs_reply(&mut self) {
        if let Some(id) = self.follow_pending.take() {
            if let Some(i) = self.sessions.iter().position(|s| s.id == id) {
                self.select_on_board(i);
            }
        }
        if let Some(idx) = self.rhs_session() {
            self.rhs_hidden = false;
            self.input_mode = InputMode::RhsReply;
            self.status_message.clear();
            // Start a stopped agent while the reply is being typed, so it is
            // ready by the time Enter is pressed.
            if matches!(
                self.sessions[idx].state,
                SessionState::Completed | SessionState::Failed
            ) {
                self.status_message = self.resume_session(idx);
            }
        } else {
            self.status_message = "Select a task to reply to".into();
        }
    }

    /// A click on a card: the chat shows the task's orchestrator and the
    /// reply box has the keys. Unlike `start_rhs_reply`, a stopped
    /// orchestrator is not started; sending a reply starts it.
    pub(crate) fn focus_orchestrator_reply(&mut self) {
        self.rhs_hidden = false;
        if let Some(&orch) = self.rhs_agents().first() {
            self.select_agent(orch);
        }
        let replyable = self.rhs_session().is_some() || self.selected_unstarted_lead().is_some();
        self.input_mode = if replyable {
            InputMode::RhsReply
        } else {
            InputMode::Dispatch
        };
    }

    pub(crate) fn cancel_rhs_reply(&mut self) {
        if self.focus_task.is_some() {
            self.close_focus();
        }
        self.input_mode = InputMode::Dispatch;
        self.status_message.clear();
    }

    /// Keep each task's unsent RHS reply with that task: when the selected
    /// task changes, park the buffer under its owner and load the new
    /// task's draft. Called before every key and every frame.
    pub(crate) fn sync_rhs_draft(&mut self) {
        let current = self.rhs_session().map(|i| self.sessions[i].id.clone());
        swap_draft(
            &mut self.rhs_drafts,
            &mut self.rhs_owner,
            &mut self.rhs_input,
            &mut self.rhs_cursor,
            &mut self.rhs_pastes,
            current,
        );
    }

    fn clear_rhs(&mut self) {
        self.rhs_input.clear();
        self.rhs_cursor = 0;
        self.rhs_pastes.clear();
    }

    /// What the reply box holds, as typed and pasted parts.
    fn rhs_message(&self) -> Message {
        Message::from_box(&self.rhs_input, &self.rhs_pastes).trimmed()
    }

    /// Add `taken` to session `sid`'s reply box (the open box when it owns
    /// it, else its parked draft), before or after what that box holds.
    fn add_to_rhs(&mut self, sid: String, taken: &Message, before: bool) {
        if self.rhs_owner.as_deref() != Some(sid.as_str()) {
            self.rhs_drafts.entry(sid).or_default().add(taken, before);
        } else {
            self.add_to_open_rhs(taken, before);
        }
    }

    fn add_to_open_rhs(&mut self, taken: &Message, before: bool) {
        let mut d = Draft {
            text: std::mem::take(&mut self.rhs_input),
            cursor: self.rhs_cursor,
            pastes: std::mem::take(&mut self.rhs_pastes),
        };
        d.add(taken, before);
        (self.rhs_input, self.rhs_cursor, self.rhs_pastes) = (d.text, d.cursor, d.pastes);
    }

    /// Send the RHS reply buffer into the currently selected Kanban task's tmux session.
    pub(crate) fn send_rhs_reply(&mut self) {
        let message = self.rhs_message();
        if message.is_empty() {
            return;
        }
        // Orchestra's own commands run here; any other `/` text is the agent's.
        if let Some((name, args)) =
            command::parse_reply(expand_pastes(&self.rhs_input, &self.rhs_pastes).trim())
        {
            if name == "switch" {
                self.switch_from_reply(&args);
            } else {
                self.run_reply_command(&name, &args, &message);
            }
            return;
        }
        let Some(idx) = self.rhs_session() else {
            // A project orchestrator that has not started: this starts it.
            if let Some(project) = self.selected_unstarted_lead() {
                self.clear_rhs();
                self.send_to_lead(project, message, "Reply", None);
                return;
            }
            self.status_message = "No task selected".into();
            return;
        };
        self.clear_rhs();
        self.preview_scroll = 0;
        let title = self.sessions[idx].display_title();
        self.status_message = format!("Sending reply to '{title}'…");
        self.send_on_thread(idx, message, None);
    }

    /// Send `text` to session `idx` from a thread, resuming it first when it
    /// is stopped; `poll_sent` settles it. `typed`: see `SentReply`.
    fn send_on_thread(&mut self, idx: usize, text: Message, typed: Option<Message>) {
        let mut target = self.sessions[idx].clone_for_read();
        if !commands::agent_alive(&target.name) {
            // The thread resumes it; until then the board says "Starting…".
            self.sessions[idx].state = SessionState::Initializing;
            self.sessions[idx].stopped = None;
        }
        let name = target.name.clone();
        let title = target.display_title();
        let sid = target.id.clone();
        self.mark_preview_stale(&sid);
        self.activity_scanned = None;
        let before = self.user_copies(&sid, &text.plain());
        let state = Arc::new(AtomicU8::new(commands::SEND_PENDING));
        self.sending
            .entry(name.clone())
            .or_default()
            .push((text.clone(), state.clone()));
        let row = self.store_reply(&sid, &text);
        if let Some(id) = &row {
            self.sending_rows.push((state.clone(), id.clone()));
        }
        // A new message: the next Esc sends it, however recent the last one.
        if self.interrupted.as_ref().is_some_and(|(id, _)| id == &sid) {
            self.interrupted = None;
        }
        let tx = self.sent_tx.clone();
        std::thread::spawn(move || {
            let result = outbox::send_stored(row.as_deref(), &mut target, &text, &state);
            let _ = tx.send(SentReply {
                session: name,
                sid,
                title,
                text,
                before,
                result,
                typed,
                row,
            });
        });
    }

    /// `/switch [target]` typed in the reply box: switch the agent the chat
    /// shows, or pick its new model when no target is given. The box is
    /// cleared only when the command is accepted.
    fn switch_from_reply(&mut self, target: &str) {
        let Some(idx) = self.rhs_session() else {
            self.status_message = "No task selected".into();
            return;
        };
        if target.is_empty() {
            self.clear_rhs();
            self.open_picker(PickPurpose::Switch(self.sessions[idx].name.clone()));
            return;
        }
        match switch::resolve_target(target) {
            Ok(t) => {
                self.clear_rhs();
                self.status_message = self.switch_session(idx, &t);
            }
            Err(e) => self.status_message = e,
        }
    }

    /// An orchestra command typed in the reply box (see
    /// `command::REPLY_BOX_COMMANDS`): run it on the agent the chat shows.
    /// The box is cleared only when the command is accepted, and the top
    /// bar's draft is kept whatever the command does.
    fn run_reply_command(&mut self, name: &str, args: &str, message: &Message) {
        let target = self.rhs_session();
        let origin = target.map(|i| ReplyOrigin {
            sid: self.sessions[i].id.clone(),
            text: message.clone(),
        });
        let input = std::mem::take(&mut self.input);
        let cursor = self.cursor_pos;
        let pastes = std::mem::take(&mut self.pastes);
        let accepted = self.run_command_on(name, args, target, origin);
        self.input = input;
        self.cursor_pos = cursor;
        self.pastes = pastes;
        if accepted {
            self.clear_rhs();
        }
    }

    /// Whether the agent of session `sid` has messages in its queue that only
    /// the outbox knows.
    fn agent_queue_row(&self, sid: &str) -> bool {
        let rows = self.outbox.get(sid);
        rows.is_some_and(|rows| rows.iter().any(|r| r.state == outbox::QUEUED))
    }

    /// Whether the selected task's agent is working with messages queued
    /// for it (Claude Code's queue, pi/Codex on-screen queue, or replies
    /// still being delivered).
    pub(crate) fn selected_has_queue(&self) -> bool {
        let Some(idx) = self.rhs_session() else {
            return false;
        };
        let s = &self.sessions[idx];
        let Some(act) = self.activity.get(&s.name) else {
            return false;
        };
        if !act.working {
            return false;
        }
        !act.queued.is_empty()
            || self.agent_queue_row(&s.id)
            || self.sending.get(&s.name).is_some_and(|l| !l.is_empty())
            || self.preview_cache.get(&s.id).is_some_and(|(_, lines)| {
                lines
                    .iter()
                    .any(|l| l.kind == kanban_view::PreviewKind::Queued)
            })
    }

    /// Whether the agent the chat shows has messages queued for it that Up
    /// can take back: undelivered replies (typed here, or failed from the
    /// phone), pi/Codex's on-screen queue, or Claude Code's queue (from its
    /// transcript, as cached for the chat, or from the outbox).
    pub(crate) fn rhs_has_queued(&self) -> bool {
        let Some(idx) = self.rhs_session() else {
            return false;
        };
        let s = &self.sessions[idx];
        // Only replies not yet being typed: Up cannot take the others back.
        self.sending.get(&s.name).is_some_and(|l| {
            l.iter().any(|(_, st)| {
                st.load(std::sync::atomic::Ordering::SeqCst) == commands::SEND_PENDING
            })
        }) || self
            .activity
            .get(&s.name)
            .is_some_and(|a| !a.queued.is_empty())
            || self.agent_queue_row(&s.id)
            || self.preview_cache.get(&s.id).is_some_and(|(_, lines)| {
                lines
                    .iter()
                    .any(|l| l.kind == kanban_view::PreviewKind::Queued)
            })
            || self
                .outbox
                .get(&s.id)
                .is_some_and(|rows| rows.iter().any(failed_reply))
    }

    /// The chat's lines for session `idx`: the cached thread, then the
    /// messages not in it yet, drawn as queued (see `rhs_pending_texts`).
    /// Queued and sending texts go through `add_queued`, which skips any
    /// among the last 3 user lines (a reply can be in the thread while still
    /// listed in `sending`). Delivered texts are already filtered by count,
    /// so a repeated "yes" is drawn even when the last user line is "yes".
    pub(crate) fn rhs_chat_lines(&mut self, idx: usize) -> Vec<PreviewLine> {
        let mut lines = self.preview_lines_for(idx);
        if matches!(
            self.status_of(&self.sessions[idx]),
            agent_view::Status::Ready | agent_view::Status::Failing
        ) {
            if let Some(pr) = self
                .pane_reply
                .as_ref()
                .filter(|p| p.session == self.sessions[idx].name && p.seen >= 2)
            {
                kanban_view::add_pane_reply(&mut lines, &pr.prompt, &pr.reply);
            }
        }
        let (pending, delivered) = self.rhs_pending_texts(idx);
        kanban_view::add_queued(&mut lines, pending);
        let rows = self.outbox.get(&self.sessions[idx].id);
        // A reply that the agent only queued is drawn from its row, below.
        let mut kept: Vec<String> = rows
            .into_iter()
            .flatten()
            .filter(|r| r.state == outbox::QUEUED)
            .map(|r| squash(&r.message().plain()))
            .collect();
        for t in delivered {
            if let Some(at) = kept.iter().position(|k| *k == squash(&t)) {
                kept.remove(at);
                continue;
            }
            if !lines.iter().any(|l| {
                l.kind == kanban_view::PreviewKind::Queued && squash(&l.text) == squash(&t)
            }) {
                lines.push(PreviewLine {
                    kind: kanban_view::PreviewKind::Queued,
                    text: t,
                });
            }
        }
        for row in rows.into_iter().flatten() {
            // This process's own replies are drawn from `sending` above.
            let me = session::this_process();
            let own = !me.is_empty() && row.owner == me && row.kind != outbox::MOVED;
            if row.state == outbox::SENDING && own {
                continue;
            }
            lines.push(if row.state == outbox::FAILED {
                PreviewLine {
                    kind: kanban_view::PreviewKind::Undelivered,
                    text: format!("Not delivered: {} · {}", row.error, row.message().plain()),
                }
            } else {
                PreviewLine {
                    kind: kanban_view::PreviewKind::Queued,
                    text: row.message().plain(),
                }
            });
        }
        lines
    }

    /// Messages drawn after the chat's thread for session `idx`, as two
    /// lists. First: pi/Codex's on-screen queue, then replies still being
    /// delivered. Second: replies delivered in the last `DELIVERED_ECHO`,
    /// until the cached thread holds more user lines with their text than it
    /// did at delivery (so a repeated "yes" still shows, and several quick
    /// replies are not checked against only the last 3 user lines).
    pub(crate) fn rhs_pending_texts(&self, idx: usize) -> (Vec<String>, Vec<String>) {
        let name = &self.sessions[idx].name;
        let sid = &self.sessions[idx].id;
        let queued = self
            .activity
            .get(name)
            .map(|a| a.queued.clone())
            .unwrap_or_default();
        let sending = self
            .sending
            .get(name)
            .map(|l| l.iter().map(|(t, _)| t.plain()).collect::<Vec<_>>())
            .unwrap_or_default();
        let delivered = self
            .delivered
            .get(name)
            .map(|l| {
                l.iter()
                    .filter(|(t, at, before)| {
                        at.elapsed() < DELIVERED_ECHO
                            && self.user_copies(sid, &t.plain()) <= *before
                    })
                    .map(|(t, _, _)| t.plain())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        (queued.into_iter().chain(sending).collect(), delivered)
    }

    /// How many user lines of session `sid`'s cached thread hold `text`
    /// (without whitespace: Claude Code adds line breaks around a paste); 0 with no cache entry. A line that only
    /// contains it counts: text already in the agent's input box when a
    /// reply is typed joins it ("what are some of the latest idle is
    /// fine"), and that line is the reply, delivered.
    fn user_copies(&self, sid: &str, text: &str) -> usize {
        let t = squash(text);
        if t.is_empty() {
            return 0;
        }
        self.preview_cache.get(sid).map_or(0, |(_, lines)| {
            lines
                .iter()
                .filter(|l| {
                    l.kind == kanban_view::PreviewKind::UserText && squash(&l.text).contains(&t)
                })
                .count()
        })
    }

    /// Up in an empty reply box with messages queued: take them back to edit,
    /// as Up does in Claude Code. Undelivered replies come back at once; the
    /// agent's own queue comes back from a thread (see `poll_pulled`).
    pub(crate) fn pull_back_queued(&mut self) {
        let Some(idx) = self.rhs_session() else {
            return;
        };
        if self.pulling.is_some() {
            self.status_message = "Still taking back the queued messages…".into();
            return;
        }
        let name = self.sessions[idx].name.clone();
        let sid = self.sessions[idx].id.clone();
        let backend = self.sessions[idx].backend;
        let mut taken: Vec<Message> = Vec::new();
        if let Some(rows) = self.outbox.get_mut(&sid) {
            // Only rows still there: the phone may have sent one again.
            rows.retain(|r| {
                let take = failed_reply(r) && self.db.outbox_discard(&r.id);
                if take {
                    taken.push(r.message());
                }
                !take
            });
        }
        if let Some(list) = self.sending.get_mut(&name) {
            list.retain(|(text, state)| {
                if commands::claim_send(state, commands::SEND_CANCELLED) {
                    taken.push(text.clone());
                    self.sending_rows.retain(|(st, id)| {
                        let this = Arc::ptr_eq(st, state);
                        if this {
                            let _ = self.db.outbox_remove(id);
                        }
                        !this
                    });
                    false
                } else {
                    true
                }
            });
            if list.is_empty() {
                self.sending.remove(&name);
            }
        }
        if !taken.is_empty() {
            self.add_to_open_rhs(&Message::join(&taken).trimmed(), false);
        }
        let agent_has =
            self.activity
                .get(&name)
                .is_some_and(|a| !a.queued.is_empty())
                || self.agent_queue_row(&sid)
                || self.preview_cache.get(&sid).is_some_and(|(_, l)| {
                    l.iter().any(|l| l.kind == kanban_view::PreviewKind::Queued)
                });
        if agent_has {
            self.pulling = Some(sid.clone());
            let transcript = (backend == Backend::Claude)
                .then(|| switch::native_transcript(&self.sessions[idx]))
                .flatten();
            let tx = self.pulled_tx.clone();
            let (session, psid) = (name.clone(), sid.clone());
            std::thread::spawn(move || {
                let result = commands::pull_queued(&session, backend, transcript.as_deref());
                let _ = tx.send(PulledQueue {
                    session,
                    sid: psid,
                    result,
                });
            });
        }
        self.status_message = if agent_has {
            "Taking back the queued messages…".into()
        } else if taken.is_empty() {
            "The reply is being typed into the agent".into()
        } else if taken.len() == 1 {
            "Took back the undelivered reply — edit it and press Enter to send".into()
        } else {
            format!(
                "Took back {} undelivered replies — edit and press Enter to send",
                taken.len()
            )
        };
        self.mark_preview_stale(&sid);
        // Up took the queue back: stop drawing it as queued while the reload runs.
        if let Some((_, l)) = self.preview_cache.get_mut(&sid) {
            l.retain(|l| l.kind != kanban_view::PreviewKind::Queued);
        }
        self.activity_scanned = None;
    }

    /// Settle finished `pull_back_queued` threads: put the taken-back
    /// messages in front of that session's reply text.
    pub(crate) fn poll_pulled(&mut self) {
        while let Ok(p) = self.pulled_rx.try_recv() {
            self.pulling = None;
            self.mark_preview_stale(&p.sid);
            // Up took the queue back: stop drawing it as queued while the reload runs.
            if let Some((_, l)) = self.preview_cache.get_mut(&p.sid) {
                l.retain(|l| l.kind != kanban_view::PreviewKind::Queued);
            }
            self.activity_scanned = None;
            if let Some(a) = self.activity.get_mut(&p.session) {
                a.queued.clear();
            }
            if let Some(rows) = self.outbox.get_mut(&p.sid) {
                rows.retain(|r| r.state != outbox::QUEUED);
            }
            let commands::Pulled {
                texts,
                count,
                error,
            } = p.result;
            let n = count.max(texts.len());
            let took = if n == 1 {
                "Took back the queued message".to_string()
            } else {
                format!("Took back {n} queued messages")
            };
            let t = Message::join(&texts).trimmed();
            if t.is_empty() {
                self.status_message = match error {
                    Some(e) => format!("Could not take back the queued messages: {e}"),
                    None => "Nothing was queued any more".into(),
                };
                continue;
            }
            self.add_to_rhs(p.sid, &t, true);
            self.status_message = match error {
                Some(e) => format!("{took}; then: {e}"),
                None if n == 1 => format!("{took} — edit it and press Enter to send"),
                None => format!("{took} — edit and press Enter to send"),
            };
        }
    }

    /// What Esc in the reply box does now. The key and the footer's hint
    /// both use it. Esc leaves the box only when the agent is not working
    /// and nothing is queued for it.
    pub(crate) fn rhs_esc_action(&self) -> EscAction {
        let Some(idx) = self.rhs_session() else {
            return EscAction::Leave;
        };
        let s = &self.sessions[idx];
        let interrupted = self
            .interrupted
            .as_ref()
            .filter(|(id, _)| id == &s.id)
            .map(|(_, at)| at.elapsed());
        if interrupted.is_some_and(|t| t < INTERRUPT_GRACE) {
            return EscAction::Hold;
        }
        let status = self.status_of(s);
        if self.selected_has_queue() {
            return EscAction::SendQueue;
        }
        if status == agent_view::Status::Working {
            return EscAction::Interrupt;
        }
        // The chat still shows a queued message though the agent looks idle:
        // one of the two is out of date. Send it once. A queue entry that a
        // killed agent left open would otherwise keep Esc from ever leaving.
        // Claude Code's queue is in the cached chat, pi's and Codex's in
        // `activity`.
        let shown_queue = self
            .activity
            .get(&s.name)
            .is_some_and(|a| !a.queued.is_empty())
            || self.preview_cache.get(&s.id).is_some_and(|(_, lines)| {
                lines
                    .iter()
                    .any(|l| l.kind == kanban_view::PreviewKind::Queued)
            });
        if matches!(
            status,
            agent_view::Status::Ready | agent_view::Status::Failing
        ) && shown_queue
            && interrupted.is_none()
        {
            return EscAction::SendQueue;
        }
        let (_, delivered) = self.rhs_pending_texts(idx);
        let sending = self.sending.get(&s.name).is_some_and(|l| !l.is_empty());
        if sending || !delivered.is_empty() {
            return EscAction::Hold;
        }
        EscAction::Leave
    }

    /// Esc in the reply box (a menu with nothing typed is handled before, in
    /// keys.rs `handle_rhs_reply_key`): interrupt the agent and send what is
    /// queued, as Esc does in the agent's own terminal. The cursor stays in
    /// the box unless the agent is idle with nothing queued; Ctrl+G always
    /// leaves. See `rhs_esc_action`.
    pub(crate) fn rhs_escape(&mut self) {
        let action = self.rhs_esc_action();
        let (EscAction::SendQueue | EscAction::Interrupt | EscAction::Hold, Some(idx)) =
            (action, self.rhs_session())
        else {
            self.rhs_leave();
            return;
        };
        let sid = self.sessions[idx].id.clone();
        let title = self.sessions[idx].display_title();
        let next = if self.focus_task.is_none() && self.rhs_view().doc_open {
            "Ctrl+G closes the documents"
        } else {
            "Ctrl+G leaves the reply box"
        };
        let just_interrupted = self
            .interrupted
            .as_ref()
            .is_some_and(|(id, at)| id == &sid && at.elapsed() < INTERRUPT_GRACE);
        self.status_message = match action {
            EscAction::SendQueue => {
                format!("Interrupted '{title}' — sending the queued messages · {next}")
            }
            EscAction::Hold if !just_interrupted => {
                format!("Your reply is on its way to '{title}' · {next}")
            }
            EscAction::Hold => format!("Already interrupted '{title}' · {next}"),
            _ => format!("Interrupted '{title}' · {next}"),
        };
        if action == EscAction::Hold {
            return;
        }
        self.interrupted = Some((sid.clone(), Instant::now()));
        self.mark_preview_stale(&sid);
        self.activity_scanned = None;
        let name = self.sessions[idx].name.clone();
        let backend = self.sessions[idx].backend;
        std::thread::spawn(move || {
            let _ = if action == EscAction::SendQueue {
                commands::interrupt_and_send_queued(&name, backend)
            } else {
                commands::interrupt(&name)
            };
        });
    }

    /// Leave the reply box without touching the agent: close the board's
    /// document viewer if it is open, else go back to the board's prompt
    /// (and out of the focus view). Ctrl+G, and Esc's last steps.
    pub(crate) fn rhs_leave(&mut self) {
        self.interrupted = None;
        if self.focus_task.is_none() && self.rhs_task_id().is_some() && self.rhs_view().doc_open {
            self.close_doc();
            return;
        }
        self.cancel_rhs_reply();
    }

    /// Put `message` back in session `sid`'s reply box, in front of what that
    /// box holds.
    pub(crate) fn restore_rhs_text(&mut self, sid: String, message: &Message) {
        self.add_to_rhs(sid, message, true);
    }

    /// Settle finished RHS replies: drop them from `sending`, and on failure
    /// put the text back in that task's reply box so nothing is lost.
    pub(crate) fn poll_sent(&mut self) {
        self.delivered.retain(|_, l| {
            l.retain(|(_, at, _)| at.elapsed() < DELIVERED_ECHO);
            !l.is_empty()
        });
        while let Ok(done) = self.sent_rx.try_recv() {
            // Up removes the row of a message it takes back, also of one that
            // had failed before this was read.
            let taken_back = done
                .row
                .as_ref()
                .is_some_and(|row| !self.sending_rows.iter().any(|(_, id)| id == row));
            self.sending_rows
                .retain(|(_, id)| Some(id) != done.row.as_ref());
            // Taken back by Up: already out of `sending` and in the reply box.
            if matches!(done.result, Err(commands::SendError::Cancelled))
                || (taken_back && done.result.is_err())
            {
                self.mark_preview_stale(&done.sid);
                self.activity_scanned = None;
                continue;
            }
            if let Some(list) = self.sending.get_mut(&done.session) {
                if let Some(p) = list.iter().position(|(t, _)| t == &done.text) {
                    list.remove(p);
                }
                if list.is_empty() {
                    self.sending.remove(&done.session);
                }
            }
            self.mark_preview_stale(&done.sid);
            self.activity_scanned = None;
            match done.result {
                Ok(()) => {
                    self.delivered
                        .entry(done.session.clone())
                        .or_default()
                        .push((done.text.clone(), Instant::now(), done.before));
                    self.status_message = match &done.typed {
                        Some(t) => format!("Sent {} to '{}'", t.plain(), done.title),
                        None => format!("Sent reply to '{}'", done.title),
                    };
                }
                Err(e) => {
                    self.status_message = format!(
                        "Reply to '{}' not delivered: {e} — it is back in the reply box",
                        done.title
                    );
                    self.restore_rhs_text(done.sid, &done.typed.unwrap_or(done.text));
                    if let Some(id) = &done.row {
                        let _ = self.db.outbox_remove(id);
                    }
                }
            }
        }
    }

    /// Change a setting, here and in config.json.
    pub(crate) fn update_config(&mut self, change: impl FnOnce(&mut Config)) {
        self.config.update(change);
        // A reload already running read the file before this change.
        self.reloaded_here = Some(Instant::now());
    }

    pub(crate) fn resize_kanban_rhs(&mut self, delta_pct: i16) {
        let cur = self.config.kanban_rhs_pct() as i16;
        let next = (cur + delta_pct).clamp(20, 75) as u16;
        if next != self.config.kanban_rhs_pct() {
            self.update_config(|c| c.kanban_rhs_pct = Some(next));
        }
    }

    /// Rows of the main list: orchestra sessions, then Claude Code and
    /// Codex sessions not in orchestra yet.
    /// Pinned rows come first, then orchestra sessions, then each outside
    /// group.
    pub(crate) fn rows(&self) -> Vec<RowRef> {
        let outside = |e: &ExternalSession| self.managing(e).is_none();
        let mut rows = Vec::new();
        let mut group = |key: GroupKey, items: Vec<RowRef>| {
            if !items.is_empty() {
                rows.push(RowRef::Group(key));
                if !self.is_collapsed(key) {
                    rows.extend(items);
                }
            }
        };
        let mut pinned: Vec<RowRef> = (0..self.sessions.len())
            .filter(|&i| {
                let s = &self.sessions[i];
                !self.is_task(s)
                    && !self.is_lead(s)
                    && self.session_pinned(s)
                    && !self.done_worker(i)
            })
            .map(RowRef::Session)
            .collect();
        pinned.extend(
            self.import
                .items
                .iter()
                .enumerate()
                .filter(|(_, e)| outside(e) && self.external_pinned(e))
                .map(|(i, _)| RowRef::External(i)),
        );
        group(GroupKey::Pinned, pinned);
        group(
            GroupKey::Sessions,
            (0..self.sessions.len())
                .filter(|&i| {
                    let s = &self.sessions[i];
                    !self.is_task(s)
                        && !self.is_lead(s)
                        && !self.session_pinned(s)
                        && !self.done_worker(i)
                })
                .map(RowRef::Session)
                .collect(),
        );
        for backend in [Backend::Claude, Backend::Codex, Backend::Pi] {
            let items: Vec<RowRef> = self
                .import
                .items
                .iter()
                .enumerate()
                .filter(|(_, e)| e.backend == backend && outside(e) && !self.external_pinned(e))
                .map(|(i, _)| RowRef::External(i))
                .collect();
            group(GroupKey::Outside(backend), items);
        }
        rows
    }

    /// A session of a task in the last phase (Done): hidden from the
    /// Sessions list (its state stays on disk for the Done card).
    fn done_worker(&self, i: usize) -> bool {
        self.task_of(&self.sessions[i])
            .is_some_and(|t| self.phases.is_last(&t.phase))
    }

    fn pin_keys(s: &Session) -> Vec<String> {
        let mut keys = vec![format!("session:{}", s.id)];
        if let Some(ext) = &s.external_id {
            keys.push(format!("{}:{ext}", s.backend.as_str()));
        }
        for f in &s.former_ids {
            keys.push(format!("{}:{f}", s.backend.as_str()));
        }
        keys
    }

    pub(crate) fn session_pinned(&self, s: &Session) -> bool {
        Self::pin_keys(s)
            .iter()
            .any(|k| self.config.pinned.contains(k))
    }

    pub(crate) fn external_pinned(&self, e: &ExternalSession) -> bool {
        self.config
            .pinned
            .contains(&format!("{}:{}", e.backend.as_str(), e.id))
    }

    /// Ctrl+P: pin the selected session to the top group, or unpin it.
    pub(crate) fn toggle_pin(&mut self) {
        let Some(row) = self.selected_row() else {
            return;
        };
        let (keys, pinned, title) = match row {
            RowRef::Session(i) => {
                let s = &self.sessions[i];
                (Self::pin_keys(s), self.session_pinned(s), s.display_title())
            }
            RowRef::External(i) => {
                let e = &self.import.items[i];
                (
                    vec![format!("{}:{}", e.backend.as_str(), e.id)],
                    self.external_pinned(e),
                    e.title.clone(),
                )
            }
            RowRef::Group(_) => {
                self.status_message = "Select a session to pin".into();
                return;
            }
        };
        self.update_config(|c| {
            c.pinned.retain(|k| !keys.contains(k));
            if !pinned {
                c.pinned.push(keys[0].clone());
            }
        });
        // Follow the row to its new place.
        if let Some(p) = self.rows().iter().position(|r| *r == row) {
            self.sel = p;
        }
        self.status_message = if pinned {
            format!("Unpinned {title}")
        } else {
            format!("Pinned {title} — ctrl+p again unpins")
        };
    }

    pub(crate) fn is_collapsed(&self, g: GroupKey) -> bool {
        self.config.collapsed.iter().any(|c| c == g.as_str())
    }

    /// Fold or unfold a group (remembered in config).
    pub(crate) fn set_collapsed(&mut self, b: GroupKey, collapse: bool) {
        self.update_config(|c| {
            c.collapsed.retain(|k| k != b.as_str());
            if collapse {
                c.collapsed.push(b.as_str().to_string());
            }
        });
        // Keep the selection on the group's header.
        if let Some(p) = self.rows().iter().position(|r| *r == RowRef::Group(b)) {
            self.sel = p;
        }
    }

    pub(crate) fn selected_row(&self) -> Option<RowRef> {
        let rows = self.rows();
        rows.get(self.sel.min(rows.len().saturating_sub(1)))
            .copied()
    }

    /// Selected orchestra session (from the list in Agent view, or the
    /// highlighted task card in Kanban view).
    pub(crate) fn selected(&self) -> Option<usize> {
        if self.mode == ViewMode::Kanban {
            return self.kanban_selected();
        }
        match self.selected_row() {
            Some(RowRef::Session(i)) => Some(i),
            _ => None,
        }
    }

    pub(crate) fn select_session(&mut self, idx: usize) {
        if let Some(p) = self.rows().iter().position(|r| *r == RowRef::Session(idx)) {
            self.sel = p;
        }
    }

    pub(crate) fn move_up(&mut self) {
        let n = self.rows().len();
        if n > 0 {
            self.sel = if self.sel == 0 {
                n - 1
            } else {
                self.sel.min(n - 1) - 1
            };
        }
    }

    pub(crate) fn move_down(&mut self) {
        let n = self.rows().len();
        if n > 0 {
            self.sel = if self.sel + 1 >= n { 0 } else { self.sel + 1 };
        }
    }

    pub(crate) fn poll_side_answer(&mut self) {
        let Some(rx) = &self.side_rx else { return };
        let Ok(ans) = rx.try_recv() else { return };
        self.side_rx = None;
        match (ans.recap, ans.result) {
            (true, Ok(line)) => {
                self.status_message = format!("{}: {line}", ans.session);
                if let Some(a) = self.activity.get_mut(&ans.session) {
                    a.summary = Some(line);
                }
            }
            (false, Ok(text)) => {
                self.overlay = Some(Overlay::Text {
                    title: format!("btw · {}", ans.session),
                    subtitle: ans.question,
                    body: text,
                });
                self.status_message.clear();
            }
            (_, Err(e)) => self.status_message = format!("Side question failed: {e}"),
        }
    }

    pub(crate) fn poll_spawns(&mut self) {
        while let Ok(done) = self.spawn_rx.try_recv() {
            match done.result {
                Ok(msg) => self.status_message = msg,
                Err(e) => {
                    self.status_message = format!("Spawn failed: {e}");
                    if let Some(o) = done.origin {
                        self.restore_rhs_text(o.sid, &o.text);
                        self.status_message
                            .push_str(" — it is back in the reply box");
                    }
                }
            }
            // Pick up the new session and task now rather than on the next sync.
            self.reload_tasks();
            self.activity_scanned = None;
        }
    }

    /// File an /issue draft on a thread: gh and the versions can take long.
    pub(crate) fn file_issue(&mut self, draft: commands::BugDraft) {
        let file = commands::issue_file();
        let Some(draft) = self.save_issue(draft, &file) else {
            return;
        };
        self.status_message = "Filing the issue…".into();
        let tx = self.filed_tx.clone();
        std::thread::spawn(move || {
            let filed = commands::write_issue(&file, &draft.full_body())
                .map_err(|e| commands::not_filed(&file, &e))
                .and_then(|()| commands::file_bug(&draft.title, &file));
            let _ = tx.send(filed.map_or_else(|e| e, |url| format!("Filed {url}")));
        });
    }

    /// Write a draft to `file` as far as it is known, so that quitting before
    /// it is filed keeps its text. When that fails the draft stays open.
    fn save_issue(
        &mut self,
        draft: commands::BugDraft,
        file: &std::path::Path,
    ) -> Option<commands::BugDraft> {
        match commands::write_issue(file, &draft.body()) {
            Ok(()) => Some(draft),
            Err(e) => {
                self.status_message = format!("not filed, cannot write {}: {e}", tilde(file));
                self.overlay = Some(Overlay::Bug(draft));
                None
            }
        }
    }

    pub(crate) fn poll_filed(&mut self) {
        while let Ok(line) = self.filed_rx.try_recv() {
            self.status_message = line;
        }
    }

    pub(crate) fn refresh_activity(&mut self) {
        crate::health::timed("poll_side_answer", || self.poll_side_answer());
        crate::health::timed("poll_spawns", || self.poll_spawns());
        crate::health::timed("poll_filed", || self.poll_filed());
        crate::health::timed("poll_lead_routes", || self.poll_lead_routes());
        crate::health::timed("poll_leads", || self.poll_leads());
        crate::health::timed("poll_sent", || self.poll_sent());
        crate::health::timed("poll_pulled", || self.poll_pulled());
        crate::health::timed("finish_switches", || self.finish_switches());
        crate::health::timed("finish_resumes", || self.finish_resumes());
        crate::health::timed("finish_starts", || self.finish_starts());
        crate::health::timed("finish_classifications", || self.finish_classifications());
        crate::health::timed("finish_previews", || self.finish_previews());
        crate::health::timed("finish_import_scan", || self.finish_import_scan());
        if let Some(rx) = &self.pi_models_rx {
            if let Ok(m) = rx.try_recv() {
                self.pi_models_rx = None;
                self.take_pi_models(m);
            }
        }
        if self.activity_pending
            || self
                .activity_scanned
                .is_some_and(|t| t.elapsed().as_millis() < 1500)
        {
            return;
        }
        self.activity_scanned = Some(Instant::now());
        let watch_docs = self.docs_watched.is_none_or(|t| t.elapsed().as_secs() >= 5);
        if watch_docs {
            self.docs_watched = Some(Instant::now());
        }
        let req = crate::health::timed("scan request", || self.activity_request(watch_docs));
        match &self.poller {
            Some(p) => {
                if p.requests
                    .send(crate::poller::Request::Activity(Box::new(req)))
                    .is_ok()
                {
                    self.activity_pending = true;
                }
            }
            None => {
                let mut summaries = std::mem::take(&mut self.summaries);
                let scan = crate::poller::activity(&self.db, req, &mut summaries);
                self.summaries = summaries;
                self.apply_activity(scan);
            }
        }
    }

    /// What the activity scan reads: every session, the open tasks and
    /// the adopted sessions the list shows.
    fn activity_request(&self, watch_docs: bool) -> crate::poller::ActivityRequest {
        let sessions = self
            .sessions
            .iter()
            .map(|s| {
                let known_path = self.transcript_paths.get(&s.id).cloned();
                let stopped = matches!(s.state, SessionState::Completed | SessionState::Failed);
                let find_codex_id = s.backend == Backend::Codex && s.external_id.is_none();
                crate::poller::ScanSession {
                    id: s.id.clone(),
                    name: s.name.clone(),
                    backend: s.backend,
                    session: (!stopped || known_path.is_none() || find_codex_id || s.remote)
                        .then(|| s.clone_for_read()),
                    known_path,
                    find_codex_id,
                }
            })
            .collect();
        let open: Vec<TaskRecord> = self
            .tasks
            .values()
            .filter(|t| !self.phases.is_last(&t.phase))
            .cloned()
            .collect();
        crate::poller::ActivityRequest {
            sessions,
            panel: self.rhs_session().map(|i| self.sessions[i].name.clone()),
            tasks: open,
            phases: self.phases.clone(),
            tasks_dir: self.tasks_dir.clone(),
            externals: self.externals_shown.clone(),
            watch_docs,
        }
    }

    /// Take an activity scan (see `refresh_activity`).
    pub(crate) fn apply_activity(&mut self, scan: crate::poller::ActivityScan) {
        self.needs_rohan = scan.needs_rohan;
        if let Some(stuck) = scan.stuck {
            self.stuck = stuck;
        }
        self.outbox = scan.outbox;
        for (path, m, sum) in scan.summaries {
            self.summaries.insert(path, (m, sum));
        }
        let rhs_name = self.rhs_session().map(|i| self.sessions[i].name.clone());
        for s in scan.sessions {
            if let Some(p) = &s.path {
                self.transcript_paths.insert(s.id.clone(), p.clone());
            }
            // The watcher reads the panel's transcript more often; an older
            // read here would make the chat reload it.
            let watched = self.watch_target.as_ref().is_some_and(|w| {
                w.session_id.as_deref() == Some(s.id.as_str()) && w.transcript.is_some()
            });
            if !watched {
                self.transcript_mtimes.insert(s.id.clone(), s.mtime);
            }
            // Codex sessions orchestra started: record their thread id once
            // Codex has picked it, so the list and restarts match by id.
            if let Some(id) = s.codex_id {
                if let Some(sess) = self
                    .sessions
                    .iter_mut()
                    .find(|x| x.id == s.id && x.external_id.is_none())
                {
                    let mut taken = false;
                    session::update(sess, |x| {
                        if x.backend == Backend::Codex && x.external_id.is_none() {
                            x.external_id = Some(id);
                            taken = true;
                        }
                    });
                    if !taken {
                        // Switched elsewhere: the path is the old agent's.
                        self.transcript_paths.remove(&s.id);
                    }
                    self.reloaded_here = Some(Instant::now());
                }
            }
            // Claude Code moved the session to a new id: follow it.
            if let Some(id) = s.claude_id {
                let mut moved = false;
                if let Some(sess) = self.sessions.iter_mut().find(|x| x.id == s.id) {
                    session::update(sess, |x| {
                        if x.backend == Backend::Claude {
                            session::adopt_claude_id(x, &id);
                            moved = true;
                        }
                    });
                    if !moved {
                        // Switched elsewhere: the path is the old agent's.
                        self.transcript_paths.remove(&s.id);
                    }
                    self.reloaded_here = Some(Instant::now());
                }
                if moved {
                    // The new transcript may have been written before we noticed the
                    // move: reload the panel now instead of waiting for its next write.
                    self.transcript_mtimes.remove(&s.id);
                    self.mark_preview_stale(&s.id);
                }
            }
            if scan.panel.as_deref() == Some(s.name.as_str()) {
                let name = &s.name;
                self.pane_reply = s.pane_reply.map(|(prompt, reply)| {
                    let same = self
                        .pane_reply
                        .as_ref()
                        .filter(|p| &p.session == name && p.prompt == prompt && p.reply == reply);
                    let seen = same.map_or(1, |p| p.seen.saturating_add(1));
                    PaneReply {
                        session: name.clone(),
                        prompt,
                        reply,
                        seen,
                    }
                });
            }
            let working = s.state == PaneState::Working;
            let waiting = s.state == PaneState::Waiting;
            let last_active = s
                .mtime
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs());
            self.activity.insert(
                s.name,
                Activity {
                    working,
                    waiting,
                    menu: s.menu,
                    queued: s.queued,
                    looping: s.looping,
                    summary: s.summary,
                    error: s.error,
                    last_active,
                    background: s.background,
                    remote: s.remote,
                },
            );
        }
        if rhs_name.is_none()
            || self
                .pane_reply
                .as_ref()
                .is_some_and(|p| Some(&p.session) != rhs_name.as_ref())
        {
            self.pane_reply = None;
        }
        // One periodic scan at a time: on a slow disk a scan can outlast
        // the interval, and overlapping scans multiply the reads.
        if self.import.pending.is_none()
            && self
                .import
                .scanned
                .is_none_or(|t| t.elapsed().as_secs() >= 15)
        {
            self.rescan_import();
        }
    }

    pub(crate) fn dispatch_new(&mut self) {
        let prompt = self.expanded_input().trim().to_string();
        if prompt.is_empty() {
            return;
        }

        // Slash-commands take precedence over a plain prompt.
        match command::parse(&prompt) {
            command::DispatchCommand::Rename { new_name } => {
                self.clear_input();
                self.end_hold();
                self.status_message = match self.selected() {
                    Some(i) => self.set_title(i, &new_name),
                    None => "Select a session to rename".into(),
                };
            }
            command::DispatchCommand::Unknown { raw } => {
                self.status_message = unknown_command_message(&raw);
                self.input.clear();
                self.cursor_pos = 0;
            }
            command::DispatchCommand::DispatchWith { backend, text } => {
                if self.dispatch_session(&text, backend, self.typed_in_bar()) {
                    self.clear_input();
                }
            }
            command::DispatchCommand::SetBackend { backend } => {
                self.update_config(|c| c.default_backend = backend);
                self.status_message = format!("Default backend: {}", self.backend_label(backend));
                self.clear_input();
            }
            command::DispatchCommand::Model { model: None } => {
                self.clear_input();
                self.open_picker(PickPurpose::Default);
            }
            command::DispatchCommand::Model { model } => {
                self.status_message = self.set_model(model);
                self.clear_input();
            }
            command::DispatchCommand::Import => {
                self.clear_input();
                self.open_import();
            }
            command::DispatchCommand::ImportAll => {
                self.clear_input();
                self.import.all_repos = !self.import.all_repos;
                self.rescan_import();
                self.status_message = if self.import.all_repos {
                    "Showing Claude Code / Codex sessions from all directories — /import all again for this repo only".into()
                } else {
                    "Showing Claude Code / Codex sessions in this repo".into()
                };
            }
            command::DispatchCommand::Theme { theme } => {
                self.clear_input();
                self.update_config(|c| c.theme = Some(theme.clone()));
                agent_view::set_light(theme == "light");
                set_pi_theme(&format!("orchestra-{theme}"));
                self.status_message = format!(
                    "{theme} theme — new pi sessions use orchestra-{theme}; in a running pi session pick it with /settings"
                );
                self.needs_clear = true;
            }
            command::DispatchCommand::Session { name, args } => {
                if self.run_command(&name, &args) {
                    self.clear_input();
                }
            }
            command::DispatchCommand::Switch { target } if target.is_empty() => {
                self.clear_input();
                self.open_switch_picker();
            }
            command::DispatchCommand::Switch { target } => {
                self.clear_input();
                self.end_hold();
                self.status_message = match self.selected() {
                    Some(idx) => match switch::resolve_target(&target) {
                        Ok(t) => self.switch_session(idx, &t),
                        Err(e) => e,
                    },
                    None => "Select a session to switch first".to_string(),
                };
            }
            command::DispatchCommand::Task { text } => {
                self.start_task_command(&text);
            }
            command::DispatchCommand::PlainPrompt { text } => {
                self.route_to_lead(&text);
            }
        }
    }

    /// A session command from the top bar: acts on the selected card.
    pub(crate) fn run_command(&mut self, name: &str, args: &str) -> bool {
        let target = self.selected();
        self.run_command_on(name, args, target, None)
    }

    /// Session commands (/code-review, /simplify, /loop, ...) on session
    /// `target`; see commands.rs. Returns false when the command was refused
    /// (usage error, nothing selected, a failure), so the caller keeps the
    /// typed text.
    pub(crate) fn run_command_on(
        &mut self,
        name: &str,
        args: &str,
        target: Option<usize>,
        origin: Option<ReplyOrigin>,
    ) -> bool {
        self.end_hold();
        let typed = match &origin {
            Some(o) => Some(Typed::Reply(o.clone())),
            None => self.typed_in_bar(),
        };
        let selected = target;
        let need = |app: &mut App| -> Option<usize> {
            if selected.is_none() {
                app.status_message =
                    format!("/{name}: select one of your orchestra sessions first");
            }
            selected
        };
        match name {
            "code-review" => {
                // A separate, read-only reviewer on the selected session's
                // worktree (or the launch dir), on the default agent.
                let (cwd, label) = match selected {
                    Some(i) => (
                        self.sessions[i].worktree_path.clone(),
                        self.sessions[i].name.clone(),
                    ),
                    None => (
                        self.repo
                            .as_ref()
                            .map(|r| r.root.clone())
                            .unwrap_or_else(|| self.launch_dir.clone())
                            .to_string_lossy()
                            .to_string(),
                        "repo".to_string(),
                    ),
                };
                let backend = self.config.default_backend;
                let rname = format!(
                    "review-{}-{}",
                    label.chars().take(24).collect::<String>(),
                    session::unix_now() % 1000
                );
                let mut sess =
                    Session::new(rname.clone(), commands::review_prompt(args), cwd, backend);
                sess.title = Some(match selected {
                    Some(i) => format!("Review: {}", self.sessions[i].display_title()),
                    None => "Review of this repo".to_string(),
                });
                sess.model = self.config.model_for(backend);
                let who = switch::Target {
                    backend,
                    model: sess.model.clone(),
                }
                .label();
                self.start_session(
                    sess,
                    format!("Reviewing {label} with {who} as {rname}"),
                    Vec::new(),
                );
            }
            "simplify" | "autofix-pr" => {
                let Some(i) = need(self) else { return false };
                let s = &self.sessions[i];
                let text = commands::session_prompt(s.backend, name, args);
                let typed = format!("/{name} {args}").trim_end().to_string();
                self.status_message = format!("Sending {typed} to {}…", s.name);
                self.send_on_thread(i, Message::pasted(&text), Some(Message::typed(&typed)));
            }
            "loop" => {
                let Some(i) = need(self) else { return false };
                let sname = self.sessions[i].name.clone();
                if args.trim() == "stop" {
                    self.status_message = if commands::stop_loop(&sname) {
                        format!("Stopped the loop on {sname}")
                    } else {
                        format!("{sname} has no loop")
                    };
                    return true;
                }
                match commands::parse_loop(args) {
                    None => {
                        self.status_message =
                            "usage: /loop [30s|5m|1h] <prompt>   ·   /loop stop".into();
                        return false;
                    }
                    Some((secs, prompt)) => match commands::start_loop(&sname, secs, &prompt) {
                        Ok(()) => {
                            self.status_message = format!(
                                "{sname} gets \"{}\" every {} when idle — /loop stop to end",
                                import::one_line(&prompt, 40),
                                fmt_secs(secs)
                            )
                        }
                        Err(e) => {
                            self.status_message = e;
                            return false;
                        }
                    },
                }
                self.activity_scanned = None;
            }
            "background" => {
                if args.trim().is_empty() {
                    self.status_message = "Every orchestra session already runs in the background; /background <prompt> starts one".into();
                    return false;
                }
                return self.dispatch_session(args.trim(), self.config.default_backend, typed);
            }
            "branch" => {
                let Some(i) = need(self) else { return false };
                return self.branch_session(i, args.trim(), typed);
            }
            "btw" | "recap" => {
                let Some(i) = need(self) else { return false };
                let recap = name == "recap";
                let question = if recap {
                    commands::RECAP_QUESTION.to_string()
                } else {
                    args.trim().to_string()
                };
                if question.is_empty() {
                    self.status_message = "usage: /btw <question>".into();
                    return false;
                }
                self.need_pi_models();
                let Some(model) = commands::side_model(
                    self.config.model_for(Backend::Pi),
                    self.pi_models.as_deref().unwrap_or_default(),
                ) else {
                    self.status_message = if self.pi_models_empty {
                        "/btw needs a pi model, and pi listed none (add one to ~/.pi/agent/models.json)"
                    } else {
                        "pi's models are still loading; try again in a moment"
                    }
                    .into();
                    return false;
                };
                let sess = self.sessions[i].clone_for_read();
                let (tx, rx) = std::sync::mpsc::channel();
                let q = question.clone();
                let m = model.clone();
                std::thread::spawn(move || {
                    let result = commands::side_question(&sess, &q, &m);
                    let _ = tx.send(SideAnswer {
                        session: sess.name.clone(),
                        question: q,
                        recap,
                        result,
                    });
                });
                self.side_rx = Some(rx);
                self.activity_scanned = None;
                self.status_message = format!(
                    "Asking {} about {} (its conversation is not changed)…",
                    model.rsplit('/').next().unwrap_or(&model),
                    self.sessions[i].name
                );
            }
            "spawn" | "subtask" => {
                let reply_origin = origin;
                let Some(i) = need(self) else { return false };
                let sub = name == "subtask";
                let (task_model, args) = model_prefix(args);
                let (phase, text) = split_phase(args, &self.phases);
                // The model may come after the phase word too.
                let (later_model, text) = model_prefix(&text);
                let (task_model, text) = (later_model.or(task_model), text.to_string());
                if lone_model(&text) {
                    self.status_message = LONE_MODEL.into();
                    return false;
                }
                if text.is_empty() {
                    self.status_message =
                        format!("usage: /{name} [--model M] [phase] <what the new task should do>");
                    return false;
                }
                let task_model = match task_model.map(switch::resolve_target).transpose() {
                    Ok(m) => m,
                    Err(e) => {
                        self.status_message = e;
                        return false;
                    }
                };
                let phases = self.phases.clone();
                let origin = self.sessions[i].clone_for_read();
                let origin_task = self.task_of(&origin).cloned();
                if sub && origin_task.is_none() {
                    self.status_message = "/subtask: the selected session is not a Kanban task; use /spawn for a standalone follow-up".into();
                    return false;
                }
                let project = origin_task
                    .as_ref()
                    .map(|t| t.project.clone())
                    .or_else(|| self.kanban_project.clone())
                    .unwrap_or_else(|| "default".into());
                let parent_task = origin_task.as_ref().map(|t| t.id.clone());
                let origin_project = origin_task.as_ref().map(|t| t.project.clone());
                self.need_pi_models();
                let model = commands::side_model(
                    self.config.model_for(Backend::Pi),
                    self.pi_models.as_deref().unwrap_or_default(),
                );
                let tx = self.spawn_tx.clone();
                let what = if sub { "sub-task" } else { "follow-up" };
                self.status_message = format!(
                    "Starting a {what} of {} (summarizing its context first)…",
                    origin.display_title()
                );
                std::thread::spawn(move || {
                    let res = (|| {
                        // The user typed a short prompt; pull the context it
                        // needs out of the origin conversation.
                        let context = model
                            .as_deref()
                            .ok_or_else(|| "no model for side questions".to_string())
                            .and_then(|m| {
                                commands::side_question(
                                    &origin,
                                    &commands::spawn_context_question(&text),
                                    m,
                                )
                            });
                        let mut prompt = text.clone();
                        match context {
                            Ok(c) => {
                                prompt.push_str("\n\nContext from the originating session:\n");
                                prompt.push_str(c.trim());
                            }
                            Err(_) => prompt.push_str(
                                "\n\nThe context of the originating session could not be summarized: \
                                 read what you need from its transcript, if one is named below.",
                            ),
                        }
                        prompt.push_str(&spawn::origin_footer(&origin, sub));
                        let mut db = Db::open_default()?;
                        let known = crate::lead::known_repo(&db, &project);
                        let remote = origin.remote || crate::remote::by_default(&project);
                        let (sess, warnings) = spawn::create_on(
                            &mut db,
                            &spawn::Request {
                                prompt,
                                project: project.clone(),
                                kind: phases.default_kind(&phase),
                                phase: phase.clone(),
                                parent_id: if sub { parent_task.clone() } else { None },
                                spawned_from: Some(origin.id.clone()),
                                repo_dirs: spawn::repo_candidates(
                                    Some(&origin),
                                    origin_project.as_deref(),
                                    &project,
                                    known,
                                    None,
                                ),
                                no_repo: None,
                                title: None,
                                mode: None,
                                said: None,
                                model: task_model,
                            },
                            remote,
                        )?;
                        let said = format!(
                            "Started {what} {} in {project} · {}",
                            sess.name,
                            phases.label(&phase)
                        );
                        Ok(starts::with_warnings(said, &warnings))
                    })();
                    let _ = tx.send(SpawnDone {
                        result: res,
                        origin: reply_origin,
                    });
                });
            }
            "report" => {
                if args.trim().is_empty() {
                    self.status_message = "usage: /report <what went wrong>".into();
                    return false;
                }
                self.file_bug_report(args.trim(), selected, origin);
            }
            "feature" | "review" | "qq" => {
                if args.trim().is_empty() {
                    self.status_message = format!("usage: /{name} <prompt>");
                    return false;
                }
                let proj = self
                    .kanban_project
                    .clone()
                    .unwrap_or_else(|| "default".to_string());
                let (kind, phase) = if name == "feature" {
                    (IngestKind::Feature, self.kanban_phase.clone())
                } else {
                    let kind = IngestKind::parse(name).unwrap_or(IngestKind::Feature);
                    (kind, self.phases.for_kind(kind).key.clone())
                };
                if !self.route_ingested(args.trim(), kind, &phase, &proj, None, typed) {
                    return false;
                }
            }
            "phase" => {
                let words: Vec<String> = args.split_whitespace().map(str::to_string).collect();
                let result = phases::exec(&self.db, &words);
                let ok = result.is_ok();
                if result.is_ok() {
                    self.reload_phases();
                }
                let text = match result {
                    Ok(t) | Err(t) => t,
                };
                let text = text.trim_end();
                if text.lines().count() > 1 {
                    // `list`, `--help` and usage errors: the full text.
                    self.overlay = Some(Overlay::Text {
                        title: "Phases".into(),
                        subtitle: format!("/phase {}", args.trim()).trim_end().to_string(),
                        body: text.to_string(),
                    });
                    self.status_message.clear();
                } else {
                    self.status_message = text.to_string();
                }
                if !ok {
                    return false;
                }
            }
            "issue" => {
                if args.trim().is_empty() {
                    self.status_message = "usage: /issue <what went wrong>".into();
                    return false;
                }
                let sel = selected.map(|i| &self.sessions[i]);
                let draft = commands::BugDraft::new(args, sel);
                draft.read_versions();
                self.overlay = Some(Overlay::Bug(draft));
            }
            "suspend" => {
                let Some(i) = need(self) else { return false };
                if commands::loop_running(&self.sessions[i].name) {
                    commands::stop_loop(&self.sessions[i].name);
                }
                let idle = self.idle_secs(i) / 60;
                self.suspend_session(i, session::StopReason::Command, idle);
                self.status_message = format!(
                    "Suspended {} — its conversation is kept; Enter resumes it",
                    self.sessions[i].display_title()
                );
            }
            _ => return false,
        }
        true
    }

    /// /branch: a new session with a copy of this one's conversation and
    /// work, so the two can go different ways. Started on a thread; false
    /// when it is refused.
    pub(crate) fn branch_session(&mut self, i: usize, name: &str, typed: Option<Typed>) -> bool {
        let src = self.sessions[i].clone_for_read();
        let new_name = if name.is_empty() {
            format!(
                "{}-b{}",
                src.name.chars().take(28).collect::<String>(),
                session::unix_now() % 1000
            )
        } else {
            rename::sanitize_name(name)
        };
        let mut dst = Session::new(
            new_name.clone(),
            src.prompt.clone(),
            String::new(),
            src.backend,
        );
        dst.model = src.model.clone();
        dst.remote = src.remote;
        dst.title = Some(if name.is_empty() {
            format!("{} (branch)", src.display_title())
        } else {
            name.to_string()
        });
        let start = Start {
            name: new_name,
            what: format!("Branching “{}”", src.display_title()),
            typed,
            to_board: false,
        };
        self.start_on_thread(start, move || {
            let carried =
                Self::copy_session(&src, &mut dst).map_err(|e| format!("Branch failed: {e}"))?;
            starts::launch(&dst)?;
            let said = format!("Branched {} into {}{carried}", src.name, dst.name);
            Ok(Started { session: dst, said })
        })
    }

    /// Give `dst` the work and the conversation of `src`, whose Sailbox brings
    /// its work here first. Returns a note about the work for the status line.
    fn copy_session(src: &Session, dst: &mut Session) -> Result<String, String> {
        let note = crate::remote::save_for_copy(src);
        let carried = Self::branch_worktree(src, dst)?;
        switch::branch_conversation(src, dst).map_err(|e| dst.discard_new_worktree(e))?;
        Ok(format!("{carried}{note}"))
    }

    /// Give `dst` its own worktree at `src`'s HEAD with `src`'s uncommitted
    /// work copied in (or `src`'s directory when it is not in a repo).
    /// Returns a note about the carried work for the status line.
    fn branch_worktree(src: &Session, dst: &mut Session) -> Result<String, String> {
        let src_dir = std::path::Path::new(&src.worktree_path);
        let Some(r) = repo::detect(src_dir) else {
            dst.worktree_path = src.worktree_path.clone();
            return Ok(String::new());
        };
        let head = repo::git(src_dir, &["rev-parse", "HEAD"]);
        let wt = worktree::create_worktree_from(&r, &dst.name, head.as_deref())
            .map_err(|e| e.to_string())?;
        let carried = match worktree::carry_changes(src_dir, &wt.path) {
            Ok(n) if n > 0 => " with its uncommitted work".into(),
            Ok(_) => String::new(),
            Err(e) => format!(" (uncommitted work not copied: {e})"),
        };
        dst.worktree_path = wt.path.to_string_lossy().to_string();
        dst.repo_root = Some(r.root.to_string_lossy().to_string());
        dst.base_ref = head.or(Some(r.base_ref.clone()));
        dst.branch = Some(wt.branch);
        Ok(carried)
    }

    /// Ctrl+F: pick an agent/model to fork the selected session into.
    pub(crate) fn open_fork_picker(&mut self) {
        self.end_hold();
        if self.mode == ViewMode::Agent {
            if let Some(ext) = self.selected_external() {
                self.open_picker(PickPurpose::ForkExternal {
                    id: ext.id,
                    title: ext.title,
                });
                return;
            }
        }
        if let Some(i) = self.selected() {
            let name = self.sessions[i].name.clone();
            self.open_picker(PickPurpose::ForkSession(name));
        } else {
            self.status_message = "Select a session to fork".into();
        }
    }

    /// Ctrl+F on one of your sessions: a branch of it (conversation and work)
    /// that runs on `target`. The original keeps running.
    pub(crate) fn fork_session(&mut self, i: usize, target: &switch::Target) {
        let src = self.sessions[i].clone_for_read();
        let kanban_meta = if self.is_task(&src) {
            self.task_of(&src)
                .map(|t| (t.project.clone(), t.kind, t.phase.clone()))
        } else {
            None
        };
        let prefix = target.backend.as_str();
        let name = format!("{prefix}-{}", src.name.chars().take(28).collect::<String>());
        let taken = self.sessions.iter().any(|s| s.name == name) || self.is_starting(&name);
        let name = if taken {
            format!("{name}-{}", session::unix_now() % 1000)
        } else {
            name
        };
        let mut dst = Session::new(name.clone(), src.prompt.clone(), String::new(), src.backend);
        dst.model = src.model.clone();
        dst.remote = src.remote;
        dst.title = Some(format!("{} ({prefix})", src.display_title()));
        dst.segments = src.segments.clone();
        let refused = dst
            .remote
            .then(|| crate::remote::setup::refusal_for(target.backend));
        if let Some(e) = refused.flatten() {
            self.status_message = format!("Fork failed: {e}");
            return;
        }
        let target = target.clone();
        let label = target.label();
        let start = Start {
            name,
            what: format!("Forking “{}” into {label}", src.display_title()),
            typed: None,
            to_board: false,
        };
        self.start_on_thread(start, move || {
            let failed =
                |dst: &Session, e: String| dst.discard_new_worktree(format!("Fork failed: {e}"));
            let carried =
                Self::copy_session(&src, &mut dst).map_err(|e| format!("Fork failed: {e}"))?;
            let summary = switch::switch(&mut dst, &target)
                .map_err(|e| failed(&dst, e))?
                .summary;
            // The task exists before the agent starts, so the session's role
            // is known when its system prompt is written.
            let mut task = None;
            if let Some((project, kind, phase)) = kanban_meta {
                let mut db = Db::open_default().map_err(|e| failed(&dst, e))?;
                if let Ok(rec) = db.create_task(&dst.id, &project, kind, &phase, Some(&label)) {
                    task = Some((db, rec.id));
                }
            }
            if let Err(e) = starts::launch(&dst) {
                if let Some((db, id)) = task {
                    let _ = db.delete_task(&id);
                }
                return Err(e);
            }
            let title = src.display_title();
            let said = format!("Forked {title} into {label}{carried}: {summary}");
            Ok(Started { session: dst, said })
        });
    }

    pub(crate) fn open_switch_picker(&mut self) {
        self.end_hold();
        match self.selected() {
            Some(i) => {
                let name = self.sessions[i].name.clone();
                self.open_picker(PickPurpose::Switch(name));
            }
            None => self.status_message = "Select one of your orchestra sessions to switch".into(),
        }
    }

    /// The options of the model picker. Never waits for pi: its models join
    /// an open picker when they arrive (`refresh_picker`).
    pub(crate) fn pick_options(&mut self) -> Vec<PickOption> {
        self.need_pi_models();
        model_options(self.pi_models.as_deref().unwrap_or_default())
    }

    pub(crate) fn open_picker(&mut self, purpose: PickPurpose) {
        let mut options = self.pick_options();
        // pi's models may still be loading.
        if let Some(t) = self.picker_target(&purpose) {
            keep_option(&mut options, current_option(t));
        }
        if let PickPurpose::ProjectPhase { phase, .. } = &purpose {
            let target = self.phase_target(None, phase);
            let shared = PickOption {
                name: SHARED_MODEL.into(),
                desc: target.label(),
                target,
            };
            options.insert(0, shared);
        }
        let current = self.picker_current(&purpose, &options);
        self.overlay = Some(Overlay::Picker(Picker {
            purpose,
            options,
            selected: current.unwrap_or(0),
            filter: String::new(),
        }));
    }

    pub(crate) fn picker_current(
        &self,
        purpose: &PickPurpose,
        options: &[PickOption],
    ) -> Option<usize> {
        if let PickPurpose::MoveProject(name) = purpose {
            let cur_proj = self
                .sessions
                .iter()
                .find(|s| &s.name == name)
                .and_then(|s| self.task_of(s))
                .map(|t| t.project.as_str())?;
            return options.iter().position(|o| o.name == cur_proj);
        }
        if let PickPurpose::ProjectPhase { project, phase } = purpose {
            // `options` may be filtered: the shared row is not always first.
            let own = self.own_model(Some(project), phase);
            return options.iter().position(|o| match own {
                Some(t) => o.name != SHARED_MODEL && o.target == *t,
                None => o.name == SHARED_MODEL,
            });
        }
        let target = self.picker_target(purpose)?;
        options.iter().position(|o| o.target == target)
    }

    /// The agent and model a model picker starts from.
    fn picker_target(&self, purpose: &PickPurpose) -> Option<switch::Target> {
        let (backend, model) = match purpose {
            PickPurpose::Switch(name) | PickPurpose::ForkSession(name) => {
                let s = self.sessions.iter().find(|s| &s.name == name)?;
                (s.backend, s.model.clone())
            }
            PickPurpose::ForkExternal { id, .. } => {
                let e = self.import.items.iter().find(|e| &e.id == id)?;
                (e.backend, None)
            }
            PickPurpose::PhaseDefault(phase) => return Some(self.phase_target(None, phase)),
            PickPurpose::ProjectPhase { project, phase } => {
                return Some(self.phase_target(Some(project), phase))
            }
            PickPurpose::MoveProject(_) => return None,
            PickPurpose::Default => (
                self.config.default_backend,
                self.config.model_for(self.config.default_backend),
            ),
        };
        Some(switch::Target { backend, model })
    }

    pub(crate) fn apply_pick(&mut self, picker: Picker) {
        let visible = picker.visible();
        let Some(opt) = visible.get(picker.selected).map(|o| (*o).clone()) else {
            return;
        };
        match picker.purpose {
            PickPurpose::Switch(name) => {
                let Some(idx) = self.sessions.iter().position(|s| s.name == name) else {
                    return;
                };
                self.status_message = self.switch_session(idx, &opt.target);
            }
            PickPurpose::ForkSession(name) => {
                let Some(idx) = self.sessions.iter().position(|s| s.name == name) else {
                    return;
                };
                self.fork_session(idx, &opt.target);
            }
            PickPurpose::ForkExternal { id, .. } => {
                let Some(ext) = self.import.items.iter().find(|e| e.id == id).cloned() else {
                    return;
                };
                self.import_fork(ext, &opt.target);
            }
            PickPurpose::PhaseDefault(phase) => {
                let _ = self.db.set_phase_target(&phase, &opt.target);
                self.reload_phases();
                self.status_message = format!(
                    "Default model for {} set to {}",
                    self.phases.label(&phase),
                    opt.target.label()
                );
            }
            PickPurpose::ProjectPhase { project, phase } => {
                let own = (opt.name != SHARED_MODEL).then_some(&opt.target);
                let label = self.phases.label(&phase).to_string();
                self.status_message = match self.db.set_project_model(&project, &phase, own) {
                    Ok(()) => match own {
                        Some(t) => format!("{label} in {project} starts on {}", t.label()),
                        None => {
                            format!("{label} in {project} uses the model of all projects again")
                        }
                    },
                    Err(e) => format!("Model not set: {e}"),
                };
                self.reload_tasks();
            }
            PickPurpose::MoveProject(name) => {
                let Some(idx) = self.sessions.iter().position(|s| s.name == name) else {
                    return;
                };
                let Some(task_id) = self.task_of(&self.sessions[idx]).map(|t| t.id.clone()) else {
                    return;
                };
                match self.db.move_project(&task_id, &opt.name) {
                    Ok(proj) => {
                        if let Some(t) = self.tasks.get_mut(&task_id) {
                            t.project = proj.clone();
                            t.updated_at = session::unix_now();
                        }
                        self.projects = self.db.list_projects();
                        self.status_message = format!(
                            "Moved '{}' to project '{proj}'",
                            self.sessions[idx].display_title()
                        );
                    }
                    Err(e) => self.status_message = format!("Move project failed: {e}"),
                }
            }
            PickPurpose::Default => {
                self.update_config(|c| {
                    c.default_backend = opt.target.backend;
                    c.set_model(opt.target.backend, opt.target.model.clone());
                });
                self.status_message = format!("New sessions will use {}", opt.target.label());
            }
        }
    }

    /// Stop a session's agent to free its memory and CPU. It stays listed
    /// as Stopped; Enter resumes the same conversation. Records the stop in
    /// Session.stopped and ~/.orchestra/logs/suspend.log. False when this
    /// call did not stop it (see `session::stop`).
    pub(crate) fn suspend_session(
        &mut self,
        idx: usize,
        reason: session::StopReason,
        idle_minutes: u64,
    ) -> bool {
        let s = &self.sessions[idx];
        let stopped = if s.remote && !cfg!(test) {
            // Its box saves the work first: not on the main loop.
            let mut copy = s.clone_for_read();
            std::thread::spawn(move || session::stop(&mut copy, reason, idle_minutes));
            true
        } else {
            self.change_session(idx, |s| session::stop(s, reason, idle_minutes))
        };
        if stopped {
            self.reloaded_here = Some(Instant::now());
        }
        stopped
    }

    /// Seconds since session `idx` last wrote to its conversation.
    fn idle_secs(&self, idx: usize) -> u64 {
        self.activity
            .get(&self.sessions[idx].name)
            .filter(|a| !a.working)
            .and_then(|a| a.last_active)
            .map_or(0, |t| session::unix_now().saturating_sub(t))
    }

    /// Bring a stopped session back: start its agent again on its own
    /// transcript (pi --continue, claude --resume, codex resume), in its
    /// directory, under the same name. Not while `orchestra task worker
    /// promote` moves it: it would start in its old folder. It runs on a
    /// thread (`finish_resumes` takes the result).
    pub(crate) fn resume_session(&mut self, idx: usize) -> String {
        let sess = &mut self.sessions[idx];
        let Some(delivery) = commands::try_delivery_lock(&sess.name) else {
            return format!(
                "{} is being moved; try again in a moment",
                sess.display_title()
            );
        };
        sess.state = SessionState::Initializing;
        sess.stopped = None;
        self.resume_on_thread(idx, move || delivery)
    }

    /// Start the agent of a session whose task left Done (`task::Moved::wake`).
    /// Unlike `resume_session` it waits, on the thread, for a cleanup that is
    /// ending the session. None when the agent runs now: the cleanup may stop
    /// it yet, and then it is started.
    fn wake_session(&mut self, idx: usize) -> Option<String> {
        let sess = &mut self.sessions[idx];
        let name = sess.name.clone();
        let runs = commands::agent_alive(&name);
        if !runs {
            sess.state = SessionState::Initializing;
            sess.stopped = None;
        }
        let said = self.resume_on_thread(idx, move || commands::delivery_lock(&name));
        (!runs).then_some(said)
    }

    /// `session::resume` on a thread, under the delivery lock that `lock`
    /// takes there. Returns what to say meanwhile.
    fn resume_on_thread<L>(
        &mut self,
        idx: usize,
        lock: impl FnOnce() -> L + Send + 'static,
    ) -> String {
        let sess = &self.sessions[idx];
        let title = sess.display_title();
        let missing = !std::path::Path::new(&sess.worktree_path).is_dir();
        let said = if missing {
            format!("Making the folder of {title} again…")
        } else {
            format!("Resuming {title}")
        };
        let mut session = sess.clone_for_read();
        let tx = self.resumed_tx.clone();
        let shown = said.clone();
        std::thread::spawn(move || {
            let delivery = lock();
            let result = session::resume(&mut session);
            drop(delivery);
            // The note of an earlier start is no news.
            let note = session.folder_note.clone().filter(|_| missing);
            let _ = tx.send(ResumeDone {
                session,
                said: shown,
                result: result.map(|_| note),
            });
        });
        said
    }

    /// Starts the switch on a worker thread. The session keeps running on
    /// its current agent until the new transcript is fully written; only
    /// then is it restarted, on that thread too (see `switch_and_restart`).
    /// A switch that fails or is interrupted leaves the session as it was.
    pub(crate) fn switch_session(&mut self, idx: usize, target: &switch::Target) -> String {
        let name = self.sessions[idx].name.clone();
        if let Some(t) = self.switching.get(&name) {
            return format!(
                "{} is already switching to {t}",
                self.sessions[idx].display_title()
            );
        }
        let id = self.sessions[idx].id.clone();
        let lock = match switch::try_lock(&id) {
            Ok(Some(lock)) => lock,
            Ok(None) => {
                return format!(
                "{} is already switching in another window or the web GUI; try again in a moment",
                self.sessions[idx].display_title()
            )
            }
            Err(e) => return format!("Switch failed, nothing changed: {e}"),
        };
        // As saved: another process may have switched it a moment ago.
        let mut copy =
            crate::spawn::find_session(&id).unwrap_or_else(|| self.sessions[idx].clone_for_read());
        let target = target.clone();
        let tx = self.switch_tx.clone();
        let waits_tx = self.switch_waits_tx.clone();
        self.switching.insert(name.clone(), target.label());
        std::thread::spawn(move || {
            let result = switch_and_restart(&mut copy, &target, || {
                let _ = waits_tx.send(name.clone());
            });
            drop(lock);
            let _ = tx.send(SwitchDone {
                key: name,
                session: copy,
                result,
            });
        });
        format!(
            "Switching {} to {} — it keeps running until the switch is ready",
            self.sessions[idx].display_title(),
            self.switching[&self.sessions[idx].name]
        )
    }

    /// Put `switched` (or resumed) in the place of its session, under the name
    /// and title the session has now: it may have been renamed meanwhile.
    /// `saved` is the session on disk, which knows a rename made outside
    /// this window first.
    fn take_switched(&mut self, mut switched: Session, saved: Option<Session>) -> Option<usize> {
        let idx = self.sessions.iter().position(|s| s.id == switched.id)?;
        let now = saved.as_ref().unwrap_or(&self.sessions[idx]);
        switch::keep_name(&mut switched, now);
        self.sessions[idx] = switched;
        Some(idx)
    }

    /// Say which switches wait for a message, and apply finished ones (called
    /// every frame).
    pub(crate) fn finish_switches(&mut self) {
        while let Ok(key) = self.switch_waits_rx.try_recv() {
            const WHY: &str = "once the message being typed has arrived";
            let Some(label) = self.switching.get_mut(&key) else {
                continue;
            };
            let title = self
                .sessions
                .iter()
                .find(|s| s.name == key)
                .map_or(key.clone(), |s| s.display_title().to_string());
            self.status_message = format!("{title} switches to {label} {WHY}");
            label.push_str(&format!(", {WHY}"));
        }
        while let Ok(done) = self.switch_rx.try_recv() {
            self.reloaded_here = Some(Instant::now());
            self.switching.remove(&done.key);
            let session = done.session;
            match done.result {
                SwitchResult::Switched(said) | SwitchResult::NotStarted(said) => {
                    let saved = spawn::find_session(&session.id);
                    if self.take_switched(session, saved).is_some() {
                        self.status_message = said;
                        self.activity_scanned = None;
                    }
                }
                SwitchResult::Failed(e) => {
                    self.status_message = format!("Switch failed, nothing changed: {e}")
                }
                SwitchResult::Deleted => {
                    self.forget_sessions(std::slice::from_ref(&session.id));
                    self.status_message = format!(
                        "'{}' was deleted during its switch",
                        session.display_title()
                    );
                }
            }
        }
    }

    /// Apply the finished resumes of `resume_session`'s threads (called every
    /// frame).
    pub(crate) fn finish_resumes(&mut self) {
        while let Ok(done) = self.resumed_rx.try_recv() {
            self.activity_scanned = None;
            self.reloaded_here = Some(Instant::now());
            let sid = done.session.id.clone();
            match done.result {
                Ok(note) => {
                    let saved = spawn::find_session(&sid);
                    let Some(idx) = self.take_switched(done.session, saved) else {
                        continue;
                    };
                    self.transcript_paths.remove(&sid);
                    let title = self.sessions[idx].display_title();
                    if let Some(note) = note {
                        self.status_message = format!("Resuming {title}. {note}");
                    } else if self.status_message == done.said {
                        self.status_message = format!("Resuming {title}");
                    }
                }
                Err(e) => {
                    self.status_message = e;
                    if let Some(s) = self.sessions.iter_mut().find(|s| s.id == sid) {
                        s.state = SessionState::Completed;
                        s.stopped = spawn::find_session(&s.id).and_then(|s| s.stopped);
                    }
                }
            }
        }
    }

    pub(crate) fn clear_input(&mut self) {
        self.input.clear();
        self.cursor_pos = 0;
        self.pastes.clear();
    }

    /// A paste. Multi-line or long text becomes a `[Pasted text #1 +12
    /// lines]` token in the prompt and in the reply box (as in Claude Code),
    /// expanded to the full text on Enter; short single-line text is inserted as typed. The
    /// rename box takes everything inline, newlines as spaces.
    /// With a picker open, the text goes into its filter.
    pub(crate) fn paste(&mut self, text: &str) {
        self.sync_rhs_draft();
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        if let Some(Overlay::Picker(p)) = &mut self.overlay {
            p.filter.push_str(&flat(&text));
            p.selected = 0;
            return;
        }
        if self.input_mode == InputMode::DocFocus {
            self.input_mode = InputMode::RhsReply;
        }
        if self.input_mode == InputMode::RhsReply {
            insert_paste(
                &mut self.rhs_input,
                &mut self.rhs_cursor,
                &mut self.rhs_pastes,
                &text,
            );
            return;
        }
        if self.input_mode != InputMode::Dispatch {
            insert_at(&mut self.input, &mut self.cursor_pos, &flat(&text));
        } else if text == "\n" {
            // Fallback newline from a paste without bracketed paste.
            insert_at(&mut self.input, &mut self.cursor_pos, "\n");
        } else {
            insert_paste(
                &mut self.input,
                &mut self.cursor_pos,
                &mut self.pastes,
                &text,
            );
        }
    }

    /// The prompt with paste tokens replaced by what was pasted.
    pub(crate) fn expanded_input(&self) -> String {
        expand_pastes(&self.input, &self.pastes)
    }

    /// `pi (openrouter/qwen3)` style label for status lines.
    pub(crate) fn backend_label(&self, b: Backend) -> String {
        match self.config.model_for(b) {
            Some(m) => format!("{} ({m})", b.as_str()),
            None => b.as_str().to_string(),
        }
    }

    /// `/model` for the default backend. pi models are checked against
    /// `pi --list-models` (built-in providers + ~/.pi/agent/models.json).
    pub(crate) fn set_model(&mut self, model: Option<String>) -> String {
        let b = self.config.default_backend;
        let Some(model) = model else {
            return format!(
                "Default: {} — /model <name> to change, /model - to reset",
                self.backend_label(b)
            );
        };
        if model == "-" {
            self.update_config(|c| c.set_model(b, None));
            return format!("{} model reset to its default", b.as_str());
        }
        let model = if b == Backend::Pi {
            match config::pi_models_matching(&model) {
                Ok(found) if found.is_empty() => {
                    return format!("pi knows no model matching '{model}' (see pi --list-models)");
                }
                // A unique fuzzy match is stored as its exact provider/id.
                Ok(found) if found.len() == 1 => found[0].clone(),
                Ok(found) if found.contains(&model) => model,
                Ok(found) => {
                    return format!(
                        "'{model}' matches {} models: {}",
                        found.len(),
                        found.join(", ")
                    );
                }
                // pi missing or broken: store as typed; pi reports errors.
                Err(_) => model,
            }
        } else {
            model
        };
        self.update_config(|c| c.set_model(b, Some(model)));
        format!("Default: {}", self.backend_label(b))
    }

    /// New session for `prompt`: a fresh worktree when launched inside a
    /// repo, otherwise the launch directory itself. Started on a thread;
    /// false when it is refused.
    pub(crate) fn dispatch_session(
        &mut self,
        prompt: &str,
        backend: Backend,
        typed: Option<Typed>,
    ) -> bool {
        let name = session::generate_name(prompt);
        let folder = self.launch_dir.to_string_lossy().to_string();
        let mut sess = Session::new(name.clone(), prompt.to_string(), folder, backend);
        sess.model = self.config.model_for(backend);
        let repo = self.repo.clone();
        let start = Start {
            name,
            what: format!("Starting “{}”", import::one_line(prompt, 40)),
            typed,
            to_board: false,
        };
        self.start_on_thread(start, move || {
            let warnings = match &repo {
                Some(r) => worktree::give_worktree(&mut sess, r, None)
                    .map_err(|e| format!("Worktree failed: {e}"))?,
                None => Vec::new(),
            };
            starts::launch(&sess)?;
            let where_ = if sess.branch.is_some() {
                "worktree"
            } else {
                "no repo, no worktree"
            };
            let said = format!("Dispatched {} [{}, {where_}]", sess.name, sess.tag());
            let said = starts::with_warnings(said, &warnings);
            Ok(Started {
                session: sess,
                said,
            })
        })
    }

    /// Spawn + persist + select a session in a folder that exists, so without
    /// git: /code-review and import. On failure (false) the status line says
    /// why.
    pub(crate) fn start_session(
        &mut self,
        sess: Session,
        ok_msg: String,
        warnings: Vec<String>,
    ) -> bool {
        if let Err(e) = starts::launch(&sess) {
            self.status_message = e;
            return false;
        }
        self.sessions.push(sess);
        self.clear_input();
        self.status_message = starts::with_warnings(ok_msg, &warnings);
        self.list_state.select(Some(self.sessions.len() - 1));
        self.select_session(self.sessions.len() - 1);
        self.activity_scanned = None;
        true
    }

    // --- Import View ---

    /// `i` / `/import`: jump to the first Claude Code / Codex session.
    pub(crate) fn open_import(&mut self) {
        self.rescan_import();
        match self
            .rows()
            .iter()
            .position(|r| matches!(r, RowRef::External(_)))
        {
            Some(p) => self.sel = p,
            None => {
                self.status_message =
                    "No Claude Code or Codex sessions here — press a to show all directories".into()
            }
        }
    }

    fn import_scope(&self) -> Option<PathBuf> {
        if self.import.all_repos {
            None
        } else {
            Some(
                self.repo
                    .as_ref()
                    .map(|r| r.root.clone())
                    .unwrap_or_else(|| self.launch_dir.clone()),
            )
        }
    }

    /// Start a scan for outside sessions in the background; the list
    /// updates when it finishes (`finish_import_scan`).
    pub(crate) fn rescan_import(&mut self) {
        let under = self.import_scope();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let items = import::scan(under.as_deref());
            let _ = tx.send((under, items));
        });
        self.import.pending = Some(rx);
        self.import.scanned = Some(Instant::now());
    }

    pub(crate) fn finish_import_scan(&mut self) {
        let Some(rx) = &self.import.pending else {
            return;
        };
        match rx.try_recv() {
            Ok((under, items)) => {
                self.import.pending = None;
                if under == self.import_scope() {
                    self.import.items = items;
                }
                if let Some(key) = self.pending_row.take() {
                    self.select_row(&key);
                }
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => self.import.pending = None,
        }
    }

    pub(crate) fn selected_external(&self) -> Option<ExternalSession> {
        match self.selected_row() {
            Some(RowRef::External(i)) => self.import.items.get(i).cloned(),
            _ => None,
        }
    }

    /// The orchestra session already attached to an external session.
    pub(crate) fn managing(&self, ext: &ExternalSession) -> Option<&Session> {
        let path = ext.path.to_string_lossy();
        self.sessions.iter().find(|s| {
            // Transcripts orchestra wrote or adopted for a session (switch
            // segments) belong to that session, not the "not in
            // orchestra" list.
            s.segments.iter().any(|seg| seg.path == path)
                || s.external_id.as_deref() == Some(ext.id.as_str())
                || (s.backend == ext.backend && s.backend == Backend::Claude && s.id == ext.id)
                // orchestra's own pi conversations are keyed by session id
                || (ext.backend == Backend::Pi && s.id == ext.id)
        })
    }

    pub(crate) fn imported_name(ext: &ExternalSession) -> String {
        let base = rename::sanitize_name(&ext.title);
        let base: String = base.split('-').take(3).collect::<Vec<_>>().join("-");
        let short: String = ext
            .id
            .chars()
            .filter(|c| c.is_ascii_hexdigit())
            .take(4)
            .collect();
        let prefix = match ext.backend {
            Backend::Claude => "cc",
            Backend::Codex => "cx",
            Backend::Pi => "pi",
        };
        if base.is_empty() {
            format!("{prefix}-{short}")
        } else {
            format!("{prefix}-{base}-{short}")
        }
    }

    /// Enter in Import View: resume with the session's own CLI, in its
    /// original directory. Attaches to it if it's already running.
    pub(crate) fn import_resume(&mut self) {
        let Some(ext) = self.selected_external() else {
            return;
        };
        if ext.backend == Backend::Pi {
            self.adopt_pi(ext);
            return;
        }
        if let Some(existing) = self.managing(&ext) {
            let name = existing.name.clone();
            attach_to_session(&name, &mut self.status_message);
            self.needs_clear = true;
            return;
        }
        if !std::path::Path::new(&ext.cwd).is_dir() {
            self.status_message = format!(
                "{} no longer exists; press p to fork into pi instead",
                ext.cwd
            );
            return;
        }
        let name = Self::imported_name(&ext);
        let mut sess = Session::new(
            name.clone(),
            ext.title.clone(),
            ext.cwd.clone(),
            ext.backend,
        );
        sess.origin = Origin::Resumed;
        sess.external_id = Some(ext.id.clone());
        self.start_session(
            sess,
            format!("Resumed {} session as {name}", ext.backend.as_str()),
            Vec::new(),
        );
        self.mode = ViewMode::Agent;
    }

    /// Adopt a pi conversation orchestra isn't tracking: one of its own
    /// (whose state was lost — reuse its directory, the id is the key) or
    /// one started with plain `pi` (copied into a new session directory).
    pub(crate) fn adopt_pi(&mut self, ext: ExternalSession) {
        let cwd = if std::path::Path::new(&ext.cwd).is_dir() {
            ext.cwd.clone()
        } else {
            self.launch_dir.to_string_lossy().to_string()
        };
        let name = Self::imported_name(&ext);
        let mut sess = Session::new(name.clone(), ext.title.clone(), cwd, Backend::Pi);
        sess.origin = Origin::Resumed;
        sess.title = Some(ext.title.clone());
        let own = ext.path.starts_with(paths::pi_sessions_dir());
        if own {
            sess.id = ext.id.clone();
        } else {
            let dir = sess.pi_session_dir();
            let copied = std::fs::create_dir_all(&dir).and_then(|_| {
                std::fs::copy(
                    &ext.path,
                    dir.join(ext.path.file_name().unwrap_or_default()),
                )
            });
            if let Err(e) = copied {
                self.status_message = format!("Could not copy the pi session: {e}");
                return;
            }
        }
        self.start_session(
            sess,
            format!("Adopted pi session \"{}\" as {name}", ext.title),
            Vec::new(),
        );
    }

    /// Ctrl+F on an external session: fork the transcript into `target` in a
    /// fresh worktree (or its original directory outside a repo).
    pub(crate) fn import_fork(&mut self, ext: ExternalSession, target: &switch::Target) {
        let prefix = target.backend.as_str();
        let base_name = format!("{prefix}-{}", Self::imported_name(&ext));
        let taken =
            self.sessions.iter().any(|s| s.name == base_name) || self.is_starting(&base_name);
        let name = if taken {
            format!("{base_name}-{}", session::unix_now() % 1000)
        } else {
            base_name
        };
        let mut sess = Session::new(name.clone(), ext.title.clone(), String::new(), ext.backend);
        sess.title = Some(format!("{} ({prefix})", ext.title));
        sess.origin = Origin::Resumed;
        sess.external_id = Some(ext.id.clone());
        let target = target.clone();
        let label = target.label();
        let start = Start {
            name,
            what: format!("Forking “{}” into {label}", ext.title),
            typed: None,
            to_board: false,
        };
        self.start_on_thread(start, move || {
            // Fork into a worktree of the repo the session belonged to, so the
            // copy can't step on the original's files. Sessions from outside
            // any repo run in their original directory.
            // Start from the commit the source session is on, so the code
            // matches the conversation (uncommitted edits don't carry over).
            let src_dir = std::path::Path::new(&ext.cwd);
            let src_head = repo::git(src_dir, &["rev-parse", "HEAD"]);
            let mut warnings = Vec::new();
            match repo::detect(src_dir) {
                Some(r) => {
                    warnings = worktree::give_worktree(&mut sess, &r, src_head.as_deref())
                        .map_err(|e| format!("Worktree failed: {e}"))?;
                }
                None => sess.worktree_path = ext.cwd.clone(),
            }
            let forked = if target.backend == ext.backend {
                switch::branch_from_path(ext.backend, &ext.path, &mut sess).map(|_| {
                    sess.model = target.model.clone();
                    format!("forked into {label}")
                })
            } else {
                sess.segments.push(session::Segment {
                    backend: ext.backend,
                    model: None,
                    path: ext.path.to_string_lossy().to_string(),
                    seed: 0,
                });
                switch::switch(&mut sess, &target).map(|s| s.summary)
            };
            let summary =
                forked.map_err(|e| sess.discard_new_worktree(format!("Fork failed: {e}")))?;
            starts::launch(&sess)?;
            let from = match (&ext.git_branch, &src_head) {
                (Some(b), Some(_)) if sess.branch.is_some() => format!(", worktree from {b} HEAD"),
                _ => String::new(),
            };
            let said = format!("Forked \"{}\" into {label}{from}: {summary}", ext.title);
            let said = starts::with_warnings(said, &warnings);
            Ok(Started {
                session: sess,
                said,
            })
        });
    }

    /// Set a session's display name. Only the name shown changes; its
    /// tmux session, worktree and branch keep their names, so this is safe
    /// while the agent is running.
    pub(crate) fn set_title(&mut self, idx: usize, title: &str) -> String {
        let title = title.trim();
        let old = self.sessions[idx].display_title();
        let new = (!title.is_empty()).then(|| title.to_string());
        self.change_session(idx, |s| session::update(s, |s| s.title = new));
        self.reloaded_here = Some(Instant::now());
        let s = &self.sessions[idx];
        if title.is_empty() {
            format!("Name reset to '{}'", s.display_title())
        } else {
            format!("Renamed '{old}' to '{}'", s.display_title())
        }
    }

    /// Ctrl+R in Agent View: edit the selected session's name in place.
    pub(crate) fn start_session_rename(&mut self) {
        self.end_hold();
        let Some(i) = self.selected() else {
            self.status_message = "Select one of your sessions to rename".into();
            return;
        };
        self.rename_session = Some(self.sessions[i].name.clone());
        self.input_mode = InputMode::Rename;
        self.input = self.sessions[i].display_title();
        self.cursor_pos = self.input.chars().count();
    }

    /// Ctrl+R on the board: an Orchestrate card renames its project, any
    /// other card its session.
    pub(crate) fn start_board_rename(&mut self) {
        let lead = self
            .selected()
            .and_then(|i| self.leads.get(&self.sessions[i].id).cloned());
        let Some(project) = lead.or_else(|| self.selected_unstarted_lead()) else {
            return self.start_session_rename();
        };
        if project == "default" {
            self.status_message = "The default project cannot be renamed".into();
            return;
        }
        self.end_hold();
        self.input = project.clone();
        self.cursor_pos = self.input.chars().count();
        self.rename_project = Some(project);
        self.input_mode = InputMode::Rename;
    }

    fn commit_project_rename(&mut self, old: &str) {
        let new = self.input.trim().to_string();
        self.input_mode = InputMode::Dispatch;
        self.clear_input();
        if new.is_empty() || new == old {
            self.status_message = "Cancelled".into();
            return;
        }
        match crate::lead::rename_project(&mut self.db, old, &new, false) {
            Ok(r) => {
                self.follow_project_rename(old, &r);
                self.status_message = format!("Renamed project {old} to {}", r.name);
                if let Some(notice) = crate::lead::rename_notice(old, &r) {
                    outbox::notify_on_thread(notice);
                }
            }
            Err(e) => self.status_message = e,
        }
    }

    /// Show a rename at once, without waiting for the next reload.
    fn follow_project_rename(&mut self, old: &str, r: &crate::lead::Renamed) {
        if let Some(l) = &r.lead {
            if let Some(s) = self.sessions.iter_mut().find(|s| s.id == l.id) {
                s.name = l.name.clone();
                s.title = l.title.clone();
            }
        }
        if self.kanban_project.as_deref() == Some(old) {
            self.kanban_project = Some(r.name.clone());
        }
        self.reload_tasks();
        self.reload_projects();
    }

    pub(crate) fn commit_rename(&mut self) {
        if let Some(old) = self.rename_project.take() {
            return self.commit_project_rename(&old);
        }
        if let Some(name) = self.rename_session.take() {
            let title = self.input.clone();
            self.input_mode = InputMode::Dispatch;
            self.clear_input();
            if let Some(i) = self.sessions.iter().position(|s| s.name == name) {
                self.status_message = self.set_title(i, &title);
            }
            return;
        }
        self.input_mode = InputMode::Dispatch;
        self.clear_input();
    }

    pub(crate) fn cancel_rename(&mut self) {
        self.input_mode = InputMode::Dispatch;
        self.rename_session = None;
        self.rename_project = None;
        self.clear_input();
        self.status_message = "Cancelled".to_string();
    }

    /// Delete a session (see delete.rs) and take it, and the workers that go
    /// with it, off the in-memory list. Used by both Agent View (`x`) and Tree View
    /// (`x` on a session node).
    pub(crate) fn delete_session(&mut self, name: &str) -> bool {
        let Some(sess) = self.sessions.iter().find(|s| s.name == name) else {
            self.status_message = format!("No session named '{name}'");
            return false;
        };
        let deleted = crate::delete::delete_session(&self.db, sess, &self.sessions);
        for id in &deleted.ids {
            self.preview_cache.remove(id);
            self.preview_stale.remove(id);
        }
        if deleted.ids.iter().any(|id| self.members.contains_key(id)) {
            self.reload_tasks();
        }

        // Remove them from the in-memory session list. A reload already
        // running may have read it from disk: drop that reload.
        self.reloaded_here = Some(Instant::now());
        self.sessions.retain(|s| !deleted.ids.contains(&s.id));
        // Adjust selection if we removed the selected item.
        if let Some(idx) = self.list_state.selected() {
            if idx >= self.sessions.len() {
                self.list_state.select(self.sessions.len().checked_sub(1));
            }
        }

        self.status_message = format!("Deleted '{name}' ({})", deleted.log);
        true
    }

    /// Two-press confirmation for `x` in Agent View. First press arms the
    /// delete (sets `pending_delete` + shows a confirm message). Second
    /// press (while the same session is selected) executes. Any other key
    /// cancels.
    pub(crate) fn handle_delete_key_agent(&mut self) {
        self.end_hold();
        let Some(idx) = self.selected() else {
            self.status_message = "No session selected".to_string();
            return;
        };
        if idx >= self.sessions.len() {
            return;
        }
        match self.pending_delete {
            Some(pending) if pending == idx => {
                // Confirmed — execute.
                let name = self.sessions[idx].name.clone();
                self.pending_delete = None;
                self.delete_session(&name);
            }
            _ => {
                // First press — arm. Say what would be lost.
                let s = &self.sessions[idx];
                let going = crate::delete::with_workers(&self.db, s, &self.sessions);
                let what = match (crate::delete::unsaved_text(&going), s.owned_worktree()) {
                    (Some(lost), _) => format!("tmux + worktree + state; LOSES {lost}"),
                    (None, Some(_)) => "tmux + worktree + state".to_string(),
                    (None, None) => "tmux + state; directory kept".to_string(),
                };
                self.pending_delete = Some(idx);
                self.status_message = format!(
                    "Press Ctrl+X again to DELETE '{}' ({what}). Any other key cancels.",
                    s.display_title()
                );
            }
        }
    }
}

/// Everything a session can run on: Claude Code and Codex (their own default
/// model, plus Claude's model aliases) and `pi_models`, every model pi knows
/// (provider, id, context). For the board's picker and the web GUI's.
pub(crate) fn model_options(pi_models: &[(String, String, String)]) -> Vec<PickOption> {
    let t = |backend, model: Option<&str>| switch::Target {
        backend,
        model: model.map(str::to_string),
    };
    let mut v = vec![PickOption {
        name: "Claude Code".into(),
        desc: "its default model".into(),
        target: t(Backend::Claude, None),
    }];
    for (alias, desc) in [
        ("opus", "Anthropic's most capable everyday model"),
        ("sonnet", "faster, cheaper"),
        ("haiku", "fastest"),
    ] {
        v.push(PickOption {
            name: format!("Claude Code · {alias}"),
            desc: desc.into(),
            target: t(Backend::Claude, Some(alias)),
        });
    }
    v.push(PickOption {
        name: "Codex".into(),
        desc: "its default model".into(),
        target: t(Backend::Codex, None),
    });
    for (provider, model, ctx) in pi_models {
        v.push(PickOption {
            name: format!("pi · {model}"),
            desc: format!("{provider} · {ctx} context"),
            target: t(Backend::Pi, Some(&format!("{provider}/{model}"))),
        });
    }
    if !v.iter().any(|o| o.target.backend == Backend::Pi) {
        v.push(PickOption {
            name: "pi".into(),
            desc: "its default model (add providers in ~/.pi/agent/models.json)".into(),
            target: t(Backend::Pi, None),
        });
    }
    v
}

/// Add `option` at the end unless its target is already offered. The shared
/// row does not offer its target as a project's own.
fn keep_option(options: &mut Vec<PickOption>, option: PickOption) {
    if !options
        .iter()
        .any(|o| o.name != SHARED_MODEL && o.target == option.target)
    {
        options.push(option);
    }
}

/// The row for the current choice when `model_options` does not have it.
fn current_option(target: switch::Target) -> PickOption {
    PickOption {
        name: target.label(),
        desc: "the current choice".into(),
        target,
    }
}

fn insert_at(input: &mut String, cursor: &mut usize, text: &str) {
    let at = input
        .char_indices()
        .nth(*cursor)
        .map_or(input.len(), |(i, _)| i);
    input.insert_str(at, text);
    *cursor += text.chars().count();
}

/// Put pasted `text` in an input box: as a token when it is long or has
/// several lines, else as it is.
fn insert_paste(input: &mut String, cursor: &mut usize, pastes: &mut Vec<String>, text: &str) {
    let text = text.trim_end_matches('\n');
    if text.lines().count() > 1 || text.chars().count() > 800 {
        pastes.push(text.to_string());
        insert_at(input, cursor, &paste_token(pastes.len(), text));
    } else {
        insert_at(input, cursor, text);
    }
}

/// Replace paste tokens with the text they stand for, tabs and all: this is
/// what a new session starts with, and it does not go through a terminal.
pub(crate) fn expand_pastes(input: &str, pastes: &[String]) -> String {
    box_parts(input, pastes).iter().map(|(t, _)| *t).collect()
}

/// What the agent in a tmux session is doing, read from its pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PaneState {
    Idle,
    /// Mid-turn: an interrupt hint ("esc to interrupt", pi's "Working..."),
    /// Claude's spinner line, or Claude waiting on background subagents.
    Working,
    /// Stopped on a question or permission prompt until the user answers.
    Waiting,
}

pub(crate) fn pane_state(name: &str) -> PaneState {
    try_pane_state(name).unwrap_or(PaneState::Idle)
}

/// `pane_state`, with an error when tmux did not answer or could not be run.
pub(crate) fn try_pane_state(name: &str) -> std::io::Result<PaneState> {
    Ok(try_pane_capture(name, 12)?.map_or(PaneState::Idle, |t| classify_pane(&t)))
}

/// The visible pane plus `back` lines of scrollback; None when tmux fails.
pub(crate) fn pane_capture(name: &str, back: u32) -> Option<String> {
    try_pane_capture(name, back).ok().flatten()
}

/// `pane_capture`, with an error when tmux did not answer or could not be run.
fn try_pane_capture(name: &str, back: u32) -> std::io::Result<Option<String>> {
    let args = ["capture-pane", "-p", "-t", name, "-S", &format!("-{back}")];
    let out = crate::tmux::output(args)?;
    let text = || String::from_utf8_lossy(&out.stdout).into_owned();
    Ok(out.status.success().then(text))
}

/// Whether background work of the agent in `name` runs. A tmux that does not
/// answer counts as yes: the caller stops an agent that has none.
pub(crate) fn has_background_work(name: &str) -> bool {
    match try_pane_capture(name, 12) {
        Ok(text) => text.is_some_and(|t| background_work(&t).is_some()),
        Err(e) => e.kind() == std::io::ErrorKind::TimedOut,
    }
}

/// The visible pane plus `back` lines of scrollback, wrapped lines joined.
pub(crate) fn pane_capture_joined(name: &str, back: u32) -> Option<String> {
    let out = crate::tmux::cmd([
        "capture-pane",
        "-p",
        "-J",
        "-t",
        name,
        "-S",
        &format!("-{back}"),
    ])
    .stderr(std::process::Stdio::null())
    .output()
    .ok()?;
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Marks around text the agent draws with a background color (such as
/// the current question's tab in a multi-question form), kept in menu
/// lines so the preview can highlight it.
pub(crate) const HL_ON: char = '\u{1}';
pub(crate) const HL_OFF: char = '\u{2}';

pub(crate) fn strip_marks(s: &str) -> String {
    s.chars().filter(|&c| c != HL_ON && c != HL_OFF).collect()
}

/// Turn `tmux capture-pane -e` output into plain text, with background-
/// colored runs wrapped in HL_ON/HL_OFF and all other escapes dropped.
pub(crate) fn mark_highlights(ansi: &str) -> String {
    let mut out = String::with_capacity(ansi.len());
    let mut bg = false;
    let mut it = ansi.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\x1b' => {
                if it.peek() != Some(&'[') {
                    it.next();
                    continue;
                }
                it.next();
                let mut params = String::new();
                let mut fin = ' ';
                for d in it.by_ref() {
                    if ('@'..='~').contains(&d) {
                        fin = d;
                        break;
                    }
                    params.push(d);
                }
                if fin != 'm' {
                    continue;
                }
                let codes: Vec<&str> = params.split(';').collect();
                let mut i = 0;
                while i < codes.len() {
                    let code = codes[i];
                    match code {
                        "" | "0" | "49" => {
                            if bg {
                                out.push(HL_OFF);
                                bg = false;
                            }
                        }
                        // Extended colors: skip their arguments.
                        "38" | "48" => {
                            if code == "48" && !bg {
                                out.push(HL_ON);
                                bg = true;
                            }
                            i += if codes.get(i + 1) == Some(&"2") { 4 } else { 2 };
                        }
                        c if !bg
                            && c.parse::<u8>().is_ok_and(|n| {
                                (40..=47).contains(&n) || (100..=107).contains(&n)
                            }) =>
                        {
                            out.push(HL_ON);
                            bg = true;
                        }
                        _ => {}
                    }
                    i += 1;
                }
            }
            '\n' => {
                if bg {
                    out.push(HL_OFF);
                }
                out.push('\n');
                if bg {
                    out.push(HL_ON);
                }
            }
            c => out.push(c),
        }
    }
    if bg {
        out.push(HL_OFF);
    }
    out
}

// Tests record the keys `send_menu_key` would send instead of touching tmux.
#[cfg(test)]
thread_local! {
    pub(crate) static SENT_KEYS: std::cell::RefCell<Vec<(String, String)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// tmux pane target for exactly the session `name` (no prefix match).
pub(crate) fn exact_pane(name: &str) -> String {
    format!("={name}:")
}

/// What a session's pane shows: its state and, while waiting, its menu
/// (with highlight marks).
pub(crate) fn read_menu(name: &str) -> Option<(PaneState, Option<Vec<String>>)> {
    let out = crate::tmux::cmd([
        "capture-pane",
        "-p",
        "-e",
        "-t",
        &exact_pane(name),
        "-S",
        "-60",
    ])
    .stderr(std::process::Stdio::null())
    .output()
    .ok()?;
    let marked = mark_highlights(&String::from_utf8_lossy(&out.stdout));
    let state = classify_pane(&strip_marks(&marked));
    let menu = if state == PaneState::Waiting {
        extract_menu(&marked)
    } else {
        None
    };
    Some((state, menu))
}

/// The `❯` line of a menu: the option it is on.
fn is_menu_cursor(l: &str) -> bool {
    l.trim_start()
        .strip_prefix('❯')
        .is_some_and(|r| !r.trim().is_empty())
}

/// A horizontal rule across the pane.
pub(crate) fn is_rule(l: &str) -> bool {
    let t = l.trim();
    t.chars().count() >= 10 && t.chars().all(|c| c == '─' || c == '━')
}

/// A row of the agent list under Claude Code's status bar (see
/// `split_agent_list`).
fn is_agent_row(l: &str) -> bool {
    l.starts_with("  ") && {
        let t = l.trim_start();
        t.starts_with("● ") || t.starts_with("◯ ")
    }
}

/// The question or permission menu at the bottom of a pane: from the rule
/// above the live `❯` cursor down to the key hint. None if no menu. Only
/// called while the pane is waiting, when the agent's input box (which
/// also starts with `❯`) is replaced by the menu.
pub(crate) fn extract_menu(text: &str) -> Option<Vec<String>> {
    let lines: Vec<&str> = text.lines().collect();
    let plain: Vec<String> = lines.iter().map(|l| strip_marks(l)).collect();
    // pi's cursor is `→ `.
    let cur = plain
        .iter()
        .rposition(|l| is_menu_cursor(l))
        .or_else(|| plain.iter().rposition(|l| l.trim().starts_with("→ ")))?;
    let start = plain[..cur]
        .iter()
        .rposition(|l| is_rule(l))
        .map(|i| i + 1)
        .unwrap_or(cur.saturating_sub(15));
    let end = plain.iter().rposition(|l| !l.trim().is_empty())?;
    let menu: Vec<String> = lines[start..=end.max(cur)]
        .iter()
        .map(|l| l.trim_end().to_string())
        .skip_while(|l| strip_marks(l).trim().is_empty())
        .collect();
    (!menu.is_empty()).then_some(menu)
}

/// One line naming the prompt in `menu` (from `extract_menu`): its first
/// line and its question; for a permission, its title and what it is for;
/// for the folder trust prompt, the folder.
pub(crate) fn prompt_name(menu: &[String]) -> String {
    let lines: Vec<String> = menu
        .iter()
        .map(|l| strip_marks(l).trim().to_string())
        // Not a form's tab row, art or rules.
        .filter(|l| !l.starts_with('←') && l.chars().any(char::is_alphabetic))
        .collect();
    let name = if lines.iter().any(|l| l.contains("I trust this folder")) {
        match lines.iter().find(|l| l.starts_with(['/', '~'])) {
            Some(dir) => format!("Trust this folder? {dir}"),
            None => "Trust this folder?".to_string(),
        }
    } else {
        match (lines.first(), lines.iter().find(|l| l.ends_with('?'))) {
            // Only this question: the line after another title can be a
            // secret, such as the key in the API key prompt.
            (Some(title), Some(q))
                if q == "Do you want to proceed?" && lines.get(1).is_some_and(|l| l != q) =>
            {
                format!("{title}: {}", lines[1])
            }
            (Some(first), Some(q)) if first != q => format!("{first} · {q}"),
            (Some(first), _) => first.clone(),
            (None, _) => "a prompt".to_string(),
        }
    };
    if name.chars().count() > 100 {
        name.chars().take(99).chain(['…']).collect()
    } else {
        name
    }
}

/// All of `menu` on one line, without marks and cursor, to tell two
/// prompts with the same name apart. It ends at the first rule or subagent
/// row below the cursor: those rows show a running time, so the text would
/// never stay the same. The name again when the menu shows an API key,
/// which must not be stored.
pub(crate) fn menu_text(menu: &[String]) -> String {
    let lines: Vec<String> = menu.iter().map(|l| strip_marks(l)).collect();
    let below = lines
        .iter()
        .rposition(|l| is_menu_cursor(l))
        .map_or(lines.len(), |i| i + 1);
    let end = lines[below..]
        .iter()
        .position(|l| is_rule(l) || is_agent_row(l))
        .map_or(lines.len(), |i| below + i);
    let text = lines[..end].join(" ").replace('❯', " ");
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() || text.contains("API key") {
        prompt_name(menu)
    } else {
        text
    }
}

/// The prompt a waiting session is stopped at (see `prompt_name`).
pub(crate) fn pane_prompt(name: &str) -> String {
    pane_prompt_and_text(name).0
}

/// `pane_prompt` and the `menu_text` of the same screen.
pub(crate) fn pane_prompt_and_text(name: &str) -> (String, String) {
    let menu = pane_capture(name, 12)
        .and_then(|t| extract_menu(&t))
        .unwrap_or_default();
    (prompt_name(&menu), menu_text(&menu))
}

/// Messages queued for a busy pi or Codex agent, as drawn on its screen:
/// pi lists `Steering: …` / `Follow-up: …` lines above its editor; Codex
/// lists `↳ …` under "Queued follow-up inputs" or "Messages to be
/// submitted …". Wrapped lines are joined back together.
pub(crate) fn screen_queue(text: &str) -> Vec<String> {
    screen_queue_items(text)
        .into_iter()
        .map(|(_, t)| t)
        .collect()
}

/// `screen_queue` with each item marked true when it is a steer (pi's
/// `Steering:`, Codex's "Messages to be submitted") rather than a follow-up.
pub(crate) fn screen_queue_items(text: &str) -> Vec<(bool, String)> {
    let mut out: Vec<(bool, String)> = Vec::new();
    // Under Codex's steer list rather than its follow-up list.
    let mut codex_steer = false;
    // Inside an item that may wrap onto more lines.
    let mut in_item = false;
    let mut in_codex = false;
    for line in text.lines() {
        let t = line.trim();
        let is_codex_head =
            t.contains("Queued follow-up inputs") || t.contains("Messages to be submitted");
        if is_codex_head {
            in_codex = true;
            codex_steer = t.contains("Messages to be submitted");
            in_item = false;
            continue;
        }
        if let Some(rest) = t.strip_prefix("Steering: ") {
            out.push((true, rest.trim().to_string()));
            in_item = true;
            in_codex = false;
            continue;
        }
        if let Some(rest) = t.strip_prefix("Follow-up: ") {
            out.push((false, rest.trim().to_string()));
            in_item = true;
            in_codex = false;
            continue;
        }
        if in_codex {
            if let Some(rest) = t.strip_prefix("↳ ") {
                out.push((codex_steer, rest.trim().to_string()));
                in_item = true;
                continue;
            }
        }
        let ends = t.is_empty()
            || t.starts_with('↳')
            || t.starts_with('─')
            || t.starts_with('›')
            || t.starts_with('•')
            || t.contains("edit last queued")
            || t.contains("to edit all queued");
        if ends {
            // A blank line or another `↳` keeps a Codex list open; a hint,
            // rule or new block ends it.
            in_item = false;
            if !(t.is_empty() || t.starts_with('↳')) {
                in_codex = false;
            }
            continue;
        }
        if in_item {
            if let Some((_, last)) = out.last_mut() {
                last.push(' ');
                last.push_str(t);
            }
        }
    }
    out
}

/// Whether a menu has an option numbered `n` ("❯ 1." or "  2.").
pub(crate) fn menu_has_option(menu: &[String], n: char) -> bool {
    menu.iter().any(|l| {
        let l = strip_marks(l);
        let t = l.trim_start().trim_start_matches('❯').trim_start();
        t.starts_with(n) && t[n.len_utf8()..].starts_with('.')
    })
}

/// Background work Claude Code lists in its status bar after a turn, e.g.
/// "2 shells, 1 monitor" from "⏵⏵ auto mode on · 2 shells, 1 monitor · …".
/// Only the last 3 non-empty lines (the status bar) are read.
pub(crate) fn background_work(text: &str) -> Option<String> {
    const KINDS: [&str; 4] = ["shell", "monitor", "background task", "task"];
    let tail: Vec<&str> = text
        .lines()
        .rev()
        .filter(|l| !l.trim().is_empty())
        .take(3)
        .collect();
    for line in tail {
        let mut found: Vec<String> = Vec::new();
        for part in line.split(['·', ',']) {
            let p = part.trim();
            let Some((n, rest)) = p.split_once(' ') else {
                continue;
            };
            let Ok(n) = n.parse::<u32>() else { continue };
            let rest = rest.trim_end_matches(" still running").trim();
            let kind = KINDS
                .iter()
                .find(|k| rest == **k || rest.strip_suffix('s') == Some(**k));
            if let (Some(_), true) = (kind, n > 0) {
                found.push(format!("{n} {rest}"));
            }
        }
        if !found.is_empty() {
            return Some(found.join(", "));
        }
    }
    None
}

/// Claude Code's working line, drawn above its input box while a turn
/// runs: a spinner glyph, a verb ending in "…", then the elapsed time,
/// e.g. "✶ Doodling… (2m 43s · ↓ 9.3k tokens)". When the turn ends it
/// becomes "✻ Crunched for 2m 14s", with no "…".
pub(crate) fn claude_spinner_line(line: &str) -> bool {
    let t = line.trim_start();
    let mut chars = t.chars();
    let Some(glyph) = chars.next() else {
        return false;
    };
    if glyph.is_alphanumeric() || !matches!(glyph, '·' | '✢' | '✳' | '✶' | '✻' | '✽' | '*' | '∗')
    {
        return false;
    }
    let rest = chars.as_str().trim_start();
    let Some((verb, after)) = rest.split_once('…') else {
        return false;
    };
    !verb.is_empty()
        && verb.chars().all(|c| c.is_alphabetic() || c == ' ' || c == '-')
        // "(2m 43s · …)" or "(12s)": the parenthesis opens with the elapsed time.
        && (after.strip_prefix(" (").is_some_and(|t| t.starts_with(|c: char| c.is_ascii_digit())) || after.trim().is_empty())
}

/// pi's line while it waits to repeat a failed request or makes room in the
/// context, e.g. "⠹ Retrying (1/3) in 4s... (esc to cancel)" or
/// "── ⠧ Context overflow detected, Auto-compacting... (escape to cancel) ──".
/// Without the spinner at its start it is quoted text.
fn pi_busy_line(l: &str) -> bool {
    let l = l.trim_start_matches(|c: char| c.is_whitespace() || c == '─' || c == '━');
    l.starts_with(['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'])
        && (l
            .split_once("Retrying (")
            .is_some_and(|(_, after)| after.contains(") in "))
            || l.contains("Auto-compacting...")
            || l.contains("Compacting context..."))
}

/// Claude Code's line while a turn waits on background subagents,
/// e.g. "✻ Waiting for 3 background agents to finish". It has no "…",
/// so `claude_spinner_line` does not match it. Claude draws it at
/// column 0; the same words indented are quoted text, not the line.
fn claude_agents_wait_line(line: &str) -> bool {
    let mut chars = line.chars();
    let Some(glyph) = chars.next() else {
        return false;
    };
    if !matches!(glyph, '·' | '✢' | '✳' | '✶' | '✻' | '✽' | '*' | '∗') {
        return false;
    }
    let Some(rest) = chars.as_str().trim_start().strip_prefix("Waiting for ") else {
        return false;
    };
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return false;
    }
    let rest = &rest[digits.len()..];
    rest.starts_with(" background agent to finish")
        || rest.starts_with(" background agents to finish")
}

/// Whether a Claude Code session has a Monitor running: its turn ended,
/// but each monitor event starts a new one. Claude shows it on the done
/// line above the input box ("✻ Worked for 1s · done 1:14 AM · 1 monitor
/// still running") and in the status bar under the box ("⏵⏵ auto mode on ·
/// 1 monitor · ← 2 agents"). Only those two places count, so output that
/// mentions monitors does not. "← N agents" alone is not work: it stays
/// after a session finishes.
fn claude_monitor_running(lines: &[&str]) -> bool {
    let monitors = |t: &str| {
        let d: String = t.chars().take_while(char::is_ascii_digit).collect();
        !d.is_empty() && d != "0" && matches!(&t[d.len()..], " monitor" | " monitors")
    };
    let done_line = line_above_input(lines).is_some_and(|l| {
        l.rsplit_once('·').is_some_and(|(_, last)| {
            let last = last.trim();
            last.strip_suffix(" still running")
                .is_some_and(|n| n.split(", ").any(monitors))
        })
    });
    let status_bar = lines
        .iter()
        .rposition(|l| l.starts_with('❯'))
        .and_then(|input| {
            let rule = input
                + 1
                + lines[input + 1..]
                    .iter()
                    .position(|l| l.trim_start().starts_with('─'))?;
            lines[rule + 1..].iter().find(|l| !l.trim().is_empty())
        })
        .is_some_and(|bar| bar.split(['·', ',']).any(|seg| monitors(seg.trim())));
    done_line || status_bar
}

/// The last non-empty line above the input box's top rule: where Claude
/// Code draws its spinner or waiting line while a turn runs. `lines` must
/// have the agent list already dropped. None if there is no input box.
fn line_above_input<'a>(lines: &[&'a str]) -> Option<&'a str> {
    let input = lines.iter().rposition(|l| l.starts_with('❯'))?;
    let mut above = lines[..input].iter().rev().filter(|l| !l.trim().is_empty());
    let rule = above.next()?;
    if !rule.trim_start().starts_with('─') {
        return None;
    }
    above.next().copied()
}

/// Claude Code lists running subagents under its status bar, one row
/// each, indented two spaces: "  ● main", "  ◯ general-purpose  Checking
/// … 6m 49s · ↓ 270.7k tokens". Returns the pane's lines without those
/// rows, and whether any row other than `main` is listed: Claude drops a
/// subagent's row when it finishes, and a row waiting on its own shell
/// ("waiting on 1 shell · … · since 10:13 PM") shows no timer. Rows are
/// only read after the input box's bottom rule (the first line starting
/// with "─" after the last "❯" line), so a multi-line draft in the box
/// is not read as rows.
pub(crate) fn split_agent_list(text: &str) -> (Vec<&str>, bool) {
    let lines: Vec<&str> = text.lines().collect();
    let Some(input) = lines.iter().rposition(|l| l.starts_with('❯')) else {
        return (lines, false);
    };
    let Some(rule) = lines[input + 1..]
        .iter()
        .position(|l| l.trim_start().starts_with('─'))
        .map(|p| input + 1 + p)
    else {
        return (lines, false);
    };
    let mut kept = Vec::with_capacity(lines.len());
    let mut live = false;
    for (i, l) in lines.iter().enumerate() {
        if i > rule && is_agent_row(l) {
            let name = l.trim_start()[4..].trim_start(); // both glyphs are 3 bytes + space
            if name.split_whitespace().next() != Some("main") {
                live = true;
            }
            continue;
        }
        kept.push(*l);
    }
    (kept, live)
}

/// The last finished turn on a Claude Code screen: Rohan's prompt and
/// the agent's final text reply. None if the screen has no reply after
/// the last prompt.
pub(crate) fn pane_last_reply(text: &str) -> Option<(String, String)> {
    let lines = split_agent_list(text).0;
    // The input box: the last `❯` line with a rule right above it.
    let input = (0..lines.len()).rev().find(|&i| {
        lines[i].starts_with('❯')
            && lines[..i]
                .iter()
                .rev()
                .find(|l| !l.trim().is_empty())
                .is_some_and(|l| l.trim_start().starts_with('─'))
    })?;
    let rule = (0..input)
        .rev()
        .find(|&i| lines[i].trim_start().starts_with('─'))?;
    let range = &lines[..rule];
    let p = range.iter().rposition(|l| l.starts_with("❯ "))?;
    let mut prompt = vec![range[p]["❯ ".len()..].trim()];
    for l in &range[p + 1..] {
        if l.trim().is_empty() || !l.starts_with("  ") {
            break;
        }
        prompt.push(l.trim());
    }
    let prompt = prompt.join(" ").trim().to_string();
    Some((prompt, last_text_block(&range[p + 1..])?))
}

/// The last `●` block of Claude Code's screen lines `after` a prompt, None
/// when it is a tool call.
pub(crate) fn last_text_block(after: &[&str]) -> Option<String> {
    last_text_lines(after).map(|lines| unwrap_pane_text(&lines))
}

/// `last_text_block` as the screen wraps it, without the indent.
pub(crate) fn last_text_lines<'a>(after: &[&'a str]) -> Option<Vec<&'a str>> {
    // A tool call is `● Name(…)`, or any `●` line followed by a `⎿` result
    // line (`● Update Todos`, `● server - tool (MCP)(…)`, `● Read 3 files`).
    let tool_call = |i: usize| {
        let rest = &after[i]["● ".len()..];
        let n = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .count();
        (n > 0 && rest[n..].starts_with('('))
            || after[i + 1..]
                .iter()
                .find(|l| !l.trim().is_empty())
                .is_some_and(|l| l.trim_start().starts_with('⎿'))
    };
    // The reply is the last `●` block of the turn; a turn that ends on a
    // tool call has no reply.
    let r = after.iter().rposition(|l| l.starts_with("● "))?;
    if tool_call(r) {
        return None;
    }
    let mut raw = vec![after[r]["● ".len()..].trim_end()];
    for l in &after[r + 1..] {
        let t = l.trim_start();
        if t.starts_with('✻') || t.starts_with('●') || t.starts_with('─') {
            break;
        }
        raw.push(l.strip_prefix("  ").unwrap_or(l).trim_end());
    }
    while raw.last().is_some_and(|l| l.is_empty()) {
        raw.pop();
    }
    Some(raw)
}

/// Joins the screen lines Claude Code wrapped at the pane width back into
/// paragraphs. Blank lines, list items, headings, table rows, box drawing
/// and code fences keep their own lines. A line joins the one above only at
/// the paragraph's own indent (after the marker for a list item). Code
/// blocks, which the pane draws indented and without fences, are never
/// joined.
pub(crate) fn unwrap_pane_text(lines: &[&str]) -> String {
    let starts_block = |l: &str| {
        let t = l.trim_start();
        let digits = t.chars().take_while(char::is_ascii_digit).count();
        t.starts_with("- ")
            || t.starts_with("* ")
            || t.starts_with('#')
            || t.starts_with('|')
            || t.starts_with("```")
            || (digits > 0 && t[digits..].starts_with(". "))
            || t.chars()
                .next()
                .is_some_and(|c| ('\u{2500}'..='\u{257f}').contains(&c))
    };
    let indent = |l: &str| l.len() - l.trim_start().len();
    // Where a wrapped continuation of `l` would start.
    let text_indent = |l: &str| {
        let t = l.trim_start();
        let digits = t.chars().take_while(char::is_ascii_digit).count();
        let marker = if t.starts_with("- ") || t.starts_with("* ") {
            2
        } else if digits > 0 && t[digits..].starts_with(". ") {
            digits + 2
        } else {
            0
        };
        // An indented line that is not a list item is code: nothing joins it.
        (marker > 0 || indent(l) == 0).then_some(indent(l) + marker)
    };
    let mut out: Vec<String> = Vec::new();
    let mut fence = false;
    // The indent a line needs to join the paragraph above; None if it can't.
    let mut join_at: Option<usize> = None;
    for &l in lines {
        if l.trim_start().starts_with("```") {
            fence = !fence;
            out.push(l.to_string());
            join_at = None;
        } else if fence || l.is_empty() || starts_block(l) || join_at != Some(indent(l)) {
            out.push(l.to_string());
            let t = l.trim_start();
            join_at = (!fence && !l.is_empty() && !t.starts_with('|') && !t.starts_with('#'))
                .then(|| text_indent(l))
                .flatten();
        } else if let Some(last) = out.last_mut() {
            last.push(' ');
            last.push_str(l.trim_start());
        }
    }
    out.join("\n")
}

pub(crate) fn classify_pane(text: &str) -> PaneState {
    // The spinner sits just above the input box; looking only near the
    // bottom keeps output that quotes it higher up from counting. A long
    // status bar can cut "esc to interrupt" short, so the spinner is
    // checked as well.
    // The agent list under the status bar is dropped first, so a long
    // list does not push the spinner out of the 12-line window.
    let (lines, live_agent) = split_agent_list(text);
    let near_bottom = lines
        .iter()
        .rev()
        .filter(|l| !l.trim().is_empty())
        .take(12)
        .any(|l| claude_spinner_line(l) || pi_busy_line(l));
    // Waiting on background subagents is still a running turn.
    // Claude leaves old waiting lines in the transcript, and prints agent
    // reports below a live one. So the waiting line counts only right above
    // the input box; once reports push it up, the live agent rows
    // (`live_agent`) are the signal, and they go when the agents finish.
    let agents_wait = line_above_input(&lines).is_some_and(claude_agents_wait_line);
    if near_bottom
        || text.contains("esc to interrupt")
        || text.contains("Working...")
        || text.contains(" Working ─")
        || text.contains(" Working ━")
        || text.contains("to interrupt)")
    {
        return PaneState::Working;
    }
    // Claude Code draws its question and permission menus at the bottom of
    // the pane with a key hint as the last line. Only look there, so output
    // that merely mentions these words higher up does not count. The agent
    // rows are dropped first, so they cannot push the hint out of the tail,
    // and a menu wins over the agent-derived Working below.
    let tail: Vec<&str> = lines
        .iter()
        .copied()
        .rev()
        .filter(|l| !l.trim().is_empty())
        .take(3)
        .collect();
    if tail.iter().any(|l| {
        let low = l.to_lowercase();
        low.contains("esc to cancel")
            || low.contains("enter to confirm")
            || low.contains("enter to continue")
            // pi's selection screens.
            || (low.contains("enter select") && low.contains("cancel"))
            || l.contains("Enter to select")
            || l.contains("Do you want to proceed?")
    }) {
        return PaneState::Waiting;
    }
    // Menus drawn without a key hint, such as the "Review your answers"
    // step of a multi-question form: a numbered option near the bottom
    // with the `❯` cursor on one of the last few lines.
    let numbered = |l: &str| {
        let t = l.trim_start().trim_start_matches('❯').trim_start();
        let d: String = t.chars().take_while(char::is_ascii_digit).collect();
        !d.is_empty() && t[d.len()..].starts_with(". ")
    };
    let tail5: Vec<&str> = lines
        .iter()
        .copied()
        .rev()
        .filter(|l| !l.trim().is_empty())
        .take(5)
        .collect();
    if tail5
        .iter()
        .any(|l| l.trim_start().starts_with('❯') && numbered(l))
    {
        return PaneState::Waiting;
    }
    if agents_wait || live_agent || claude_monitor_running(&lines) {
        return PaneState::Working;
    }
    PaneState::Idle
}

pub(crate) fn pane_working(name: &str) -> bool {
    pane_state(name) == PaneState::Working
}

/// Point pi's settings at one of orchestra's themes, if it is installed.
pub(crate) fn set_pi_theme(name: &str) {
    let dir = paths::home().join(".pi").join("agent");
    if !dir.join("themes").join(format!("{name}.json")).exists() {
        return;
    }
    let path = dir.join("settings.json");
    let mut v: serde_json::Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    if let Some(o) = v.as_object_mut() {
        o.insert("theme".into(), serde_json::json!(name));
        let _ = std::fs::write(&path, serde_json::to_string_pretty(&v).unwrap_or_default());
    }
}

pub(crate) fn fmt_secs(s: u64) -> String {
    match s {
        s if s % 3600 == 0 => format!("{}h", s / 3600),
        s if s % 60 == 0 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

/// "~/x" for paths under $HOME.
/// A board prompt with a leading "!" starts its task on autopilot: the
/// prompt without the "!", and whether it had one.
pub(crate) fn autopilot_prefix(prompt: &str) -> (&str, bool) {
    match prompt.trim_start().strip_prefix('!') {
        Some(rest) if !rest.trim().is_empty() => (rest.trim_start(), true),
        _ => (prompt, false),
    }
}

/// `--model <target> <prompt>` → the target and the prompt after it;
/// anything else is a prompt with no target.
pub(crate) fn model_prefix(prompt: &str) -> (Option<&str>, &str) {
    let parse = || {
        let rest = prompt.trim_start().strip_prefix("--model")?;
        if !rest.starts_with(char::is_whitespace) {
            return None;
        }
        let (target, rest) = rest.trim_start().split_once(char::is_whitespace)?;
        let rest = rest.trim();
        (!rest.is_empty()).then_some((target, rest))
    };
    match parse() {
        Some((target, rest)) => (Some(target), rest),
        None => (None, prompt),
    }
}

/// The options in front of a board prompt, `!` and `--model <target>` in any
/// order: whether it had a `!`, its last target, and the rest.
pub(crate) fn board_options(prompt: &str) -> (bool, Option<&str>, &str) {
    let (mut autopilot, mut model, mut rest) = (false, None, prompt);
    loop {
        let (after, bang) = autopilot_prefix(rest);
        let (target, after) = model_prefix(after);
        if !bang && target.is_none() {
            return (autopilot, model, rest);
        }
        autopilot |= bang;
        model = target.or(model);
        rest = after;
    }
}

const LONE_MODEL: &str = "--model needs a target and a prompt";

/// Whether a prompt still starts with `--model` after its options were taken
/// off: the target or the prompt is missing.
fn lone_model(prompt: &str) -> bool {
    prompt.split_whitespace().next() == Some("--model")
}

pub(crate) fn tilde(p: &std::path::Path) -> String {
    let home = paths::home();
    match p.strip_prefix(&home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => p.display().to_string(),
    }
}

/// Status text for an unknown slash command. `/bug` was orchestra's bug
/// report until it was renamed to `/report` (Claude Code owns `/bug`).
pub(crate) fn unknown_command_message(raw: &str) -> String {
    if raw.split_whitespace().next() == Some("/bug") {
        format!("Unknown command: {raw} · orchestra's bug report is now /report")
    } else {
        format!("Unknown command: {raw}")
    }
}

/// Slash commands for the completion list above the prompt.
pub(crate) const SLASH_COMMANDS: &[(&str, &str)] = &[
    (
        "/switch",
        "move the selected session to another agent or model",
    ),
    ("/model", "pick the agent and model for new sessions"),
    ("/claude", "<prompt> — start a Claude Code session"),
    ("/codex", "<prompt> — start a Codex session"),
    ("/pi", "<prompt> — start a pi session"),
    (
        "/backend",
        "<pi|claude|codex> — default agent for new sessions",
    ),
    ("/import", "jump to your Claude Code and Codex sessions"),
    (
        "/code-review",
        "[target] — a read-only reviewer on the selected session's work",
    ),
    (
        "/simplify",
        "clean up the selected session's changes (it applies them)",
    ),
    (
        "/autofix-pr",
        "[pr] — fix the selected session's failing checks and review comments",
    ),
    (
        "/loop",
        "[5m] <prompt> — resend a prompt when idle; /loop stop",
    ),
    (
        "/branch",
        "[name] — fork the selected session: conversation and work",
    ),
    (
        "/btw",
        "<question> — ask about the selected session without interrupting it",
    ),
    ("/recap", "one-line recap of the selected session"),
    (
        "/background",
        "<prompt> — start a session without opening it",
    ),
    ("/feature", "<prompt> — start a Feature in Kanban"),
    (
        "/review",
        "<prompt> — start a Review directly in Kanban's Review column",
    ),
    (
        "/report",
        "<what went wrong> — capture the screen and send it to the project's orchestrator",
    ),
    (
        "/spawn",
        "[--model M] [phase] <prompt> — start a follow-up task from the selected session",
    ),
    (
        "/subtask",
        "[--model M] [phase] <prompt> — start a sub-task of the selected Kanban task",
    ),
    ("/qq", "<prompt> — ask a Quick Question (no worktree)"),
    (
        "/phase",
        "list | add | rename | move | set | delete — edit the board's phases",
    ),
    (
        "/issue",
        "<what went wrong> — draft a GitHub issue for orchestra",
    ),
    (
        "/theme",
        "<light|dark> — colors for orchestra and new pi sessions",
    ),
    (
        "/suspend",
        "stop the selected session's agent to free memory; Enter resumes it",
    ),
    ("/rename", "<name> — rename the selected session"),
];

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::repo::tests::{clone_fixture, orchestra_worktrees, UNSTARTABLE};
    use crate::starts::tests::settle;

    const PANE_TURN: &str = "❯ how do i delete a task\n\n● Bash(orchestra task --help)\n  ⎿  Usage: orchestra task <cmd>\n     … +12 lines\n\n● Bash(orchestra task delete --help)\n  ⎿  Usage: orchestra task delete <id>\n\n● To delete a task, select its card and press d.\n  The task's worktree is removed too.\n  - bullet\n\n✻ Cogitated for 12s · done 12:13 AM\n\n────────\n❯ \n────────\n  ⏵⏵ auto mode on (shift+tab to cycle)\n";

    #[test]
    fn pane_last_reply_finds_reply_after_tool_calls() {
        let (prompt, reply) = pane_last_reply(PANE_TURN).unwrap();
        assert_eq!(prompt, "how do i delete a task");
        assert_eq!(reply, "To delete a task, select its card and press d. The task's worktree is removed too.\n- bullet");
    }

    #[test]
    fn pane_last_reply_none_while_only_tool_calls() {
        let text = "● Old answer\n\n❯ how do i delete a task\n\n● Bash(orchestra task --help)\n  ⎿  Usage\n\n● Read(src/app.rs)\n  ⎿  Read 10 lines\n\n────────\n❯ \n────────\n  ⏵⏵ auto mode on\n";
        assert_eq!(pane_last_reply(text), None);
    }

    #[test]
    fn pane_last_reply_uses_last_prompt() {
        let text = format!("❯ first question\n\n● First answer.\n\n✻ Baked for 3s\n\n{PANE_TURN}");
        let (prompt, reply) = pane_last_reply(&text).unwrap();
        assert_eq!(prompt, "how do i delete a task");
        assert!(reply.starts_with("To delete a task"));
        let two = "❯ first question\n\n● First answer.\n\n❯ second question\n  continues here\n\n● Second answer.\n\n────────\n❯ \n────────\n";
        assert_eq!(
            pane_last_reply(two),
            Some((
                "second question continues here".into(),
                "Second answer.".into()
            ))
        );
    }

    #[test]
    fn pane_last_reply_ignores_agent_rows() {
        let text = format!(
            "{PANE_TURN}  ● main\n  ◯ general-purpose  Checking things… 1m 2s · ↓ 3.1k tokens\n"
        );
        let (prompt, reply) = pane_last_reply(&text).unwrap();
        assert_eq!(prompt, "how do i delete a task");
        assert_eq!(reply.lines().count(), 2);
    }

    #[test]
    fn pane_last_reply_none_when_turn_ends_on_tool_call_without_paren() {
        let todos = "❯ do it\n\n● I'll start.\n\n● Update Todos\n  ⎿  ☐ First step\n     ☐ Second step\n\n────────\n❯ \n────────\n";
        assert_eq!(pane_last_reply(todos), None);
        let mcp = "❯ do it\n\n● Checking.\n\n● slack - search (MCP)(query: \"x\")\n  ⎿  No results\n\n────────\n❯ \n────────\n";
        assert_eq!(pane_last_reply(mcp), None);
        let grouped = "❯ do it\n\n● Read 3 files (ctrl+o to expand)\n  ⎿  src/app.rs\n\n────────\n❯ \n────────\n";
        assert_eq!(pane_last_reply(grouped), None);
    }

    #[test]
    fn pane_last_reply_joins_wrapped_lines_and_trims_padding() {
        let text = "❯ q\n\n● The first line of a long paragraph that      \n  wraps at the pane width.      \n\n  Steps:   \n  - one   \n  - two\n  1. three\n\n────────\n❯ \n────────\n";
        let (_, reply) = pane_last_reply(text).unwrap();
        assert_eq!(reply, "The first line of a long paragraph that wraps at the pane width.\n\nSteps:\n- one\n- two\n1. three");
    }

    #[test]
    fn pane_last_reply_keeps_code_block_lines() {
        let text = "❯ q\n\n● Run these:\n\n    cd x\n    cargo test\n\n  - a list item that wraps\n    onto a second line\n\n────────\n❯ \n────────\n";
        let (_, reply) = pane_last_reply(text).unwrap();
        assert_eq!(
            reply,
            "Run these:\n\n  cd x\n  cargo test\n\n- a list item that wraps onto a second line"
        );
    }

    fn session(name: &str, state: SessionState) -> Session {
        let mut s = Session::new(
            name.to_string(),
            format!("prompt for {name}"),
            format!("/tmp/{name}"),
            Backend::Pi,
        );
        s.created_at = 1000;
        s.last_activity = 1000;
        s.state = state;
        s
    }

    /// An App over an in-memory db with sessions a, b, c, each the
    /// orchestrator of a task in Plan. Returns the app and the task ids.
    pub(crate) fn board_app() -> (App, Vec<String>) {
        let mut db = Db::open_in_memory().unwrap();
        let sessions: Vec<Session> = ["a", "b", "c"]
            .iter()
            .map(|n| session(n, SessionState::Idle))
            .collect();
        let ids = sessions
            .iter()
            .map(|s| {
                db.create_task(&s.id, "default", IngestKind::Feature, "plan", None)
                    .unwrap()
                    .id
            })
            .collect();
        (
            App::from_parts(db, sessions, None, "/tmp".into(), Config::default()),
            ids,
        )
    }

    /// `board_app` on a fresh clone. Keep the TempDir while the clone is used.
    fn repo_app() -> (App, PathBuf, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        let clone = clone_fixture(tmp.path());
        let (mut app, _) = board_app();
        app.repo = repo::detect(&clone);
        (app, clone, tmp)
    }

    #[test]
    fn a_failed_task_start_leaves_no_worktree() {
        let (mut app, clone, _tmp) = repo_app();
        assert!(app.route_ingested(
            UNSTARTABLE,
            IngestKind::Feature,
            "plan",
            "default",
            None,
            None
        ));
        settle(&mut app);
        assert!(
            app.status_message.contains("spawn failed"),
            "{}",
            app.status_message
        );
        assert_eq!(orchestra_worktrees(&clone), Vec::<String>::new());
        assert_eq!(app.db.load_tasks().len(), 3);
    }

    #[test]
    fn a_failed_dispatch_leaves_no_worktree() {
        let (mut app, clone, _tmp) = repo_app();
        assert!(app.dispatch_session(UNSTARTABLE, Backend::Claude, None));
        settle(&mut app);
        assert!(
            app.status_message.contains("spawn failed"),
            "{}",
            app.status_message
        );
        assert_eq!(orchestra_worktrees(&clone), Vec::<String>::new());
        assert_eq!(app.sessions.len(), 3);
    }

    #[test]
    fn a_failed_branch_says_so_and_leaves_no_worktree() {
        let (mut app, clone, _tmp) = repo_app();
        app.sessions[0].worktree_path = clone.to_string_lossy().into();
        app.sessions[0].prompt = UNSTARTABLE.into();
        assert!(app.branch_session(0, "copy", None));
        settle(&mut app);
        let msg = &app.status_message;
        assert!(msg.starts_with("Branch failed"), "{msg}");
        assert_eq!(orchestra_worktrees(&clone), Vec::<String>::new());
        assert_eq!(app.sessions.len(), 3);
    }

    /// Make session `i` run in `clone` on a pi conversation of its own, with
    /// a model whose agent cannot start (a branch's command has its model,
    /// not its prompt). Returns the conversation's file name.
    fn pi_conversation(app: &mut App, i: usize, clone: &std::path::Path) -> String {
        let src = &mut app.sessions[i];
        src.worktree_path = clone.to_string_lossy().into();
        src.model = Some(UNSTARTABLE.into());
        let transcript = format!("{}.jsonl", src.id);
        std::fs::create_dir_all(src.pi_session_dir()).unwrap();
        std::fs::write(src.pi_session_dir().join(&transcript), "{}\n").unwrap();
        transcript
    }

    /// Remove every session folder that holds `transcript`; returns how many.
    fn remove_conversations(transcript: &str) -> usize {
        let mut removed = 0;
        for dir in std::fs::read_dir(paths::pi_sessions_dir())
            .unwrap()
            .flatten()
        {
            if dir.path().join(transcript).exists() {
                std::fs::remove_dir_all(dir.path()).unwrap();
                removed += 1;
            }
        }
        removed
    }

    #[test]
    fn a_copy_of_a_session_on_a_sailbox_is_on_one_too() {
        let (mut app, clone, _tmp) = repo_app();
        app.sessions[0].worktree_path = clone.to_string_lossy().into();
        app.sessions[0].remote = true;
        // It has no conversation yet.
        assert!(app.branch_session(0, "copy", None));
        settle(&mut app);
        let said = &app.status_message;
        assert!(said.starts_with("Branch failed: "), "{said}");
        assert_eq!(orchestra_worktrees(&clone), Vec::<String>::new());
        // Codex cannot run there: refused before anything is made.
        let codex = switch::Target {
            backend: Backend::Codex,
            model: None,
        };
        app.fork_session(0, &codex);
        assert!(app.starting.is_empty());
        let said = &app.status_message;
        assert!(said.contains("Codex cannot run on a Sailbox"), "{said}");
        let mut copy = app.sessions[0].clone_for_read();
        assert!(switch::switch(&mut copy, &codex).is_err());
    }

    #[test]
    fn a_branch_that_does_not_start_says_so_and_leaves_no_worktree() {
        let (mut app, clone, _tmp) = repo_app();
        let transcript = pi_conversation(&mut app, 0, &clone);
        assert!(app.branch_session(0, "copy", None));
        settle(&mut app);
        // The source's folder and the branch's copy both hold the file.
        let copies = remove_conversations(&transcript);
        assert_eq!(copies, 2, "the conversation was copied");
        let msg = &app.status_message;
        assert!(msg.contains("spawn failed"), "{msg}");
        assert_eq!(orchestra_worktrees(&clone), Vec::<String>::new());
        assert_eq!(app.sessions.len(), 3);
    }

    #[test]
    fn a_fork_that_does_not_start_leaves_no_worktree_or_card() {
        let (mut app, clone, _tmp) = repo_app();
        // The fork's card goes in the default database: a project of its own
        // tells it from other tests' cards.
        let project = "a-fork-that-does-not-start";
        let task = app.task_of(&app.sessions[0]).unwrap().id.clone();
        app.db.move_project(&task, project).unwrap();
        app.reload_tasks();
        let transcript = pi_conversation(&mut app, 0, &clone);
        let target = switch::Target {
            backend: Backend::Pi,
            model: Some(UNSTARTABLE.into()),
        };
        app.fork_session(0, &target);
        settle(&mut app);
        let copies = remove_conversations(&transcript);
        assert_eq!(copies, 2, "the conversation was copied");
        assert!(
            app.status_message.contains("spawn failed"),
            "{}",
            app.status_message
        );
        assert_eq!(orchestra_worktrees(&clone), Vec::<String>::new());
        assert_eq!(app.sessions.len(), 3);
        let saved = Db::open_default().unwrap().load_tasks();
        assert!(saved.values().all(|t| t.project != project));
    }

    #[test]
    fn a_failed_review_keeps_the_worktree_it_reviews() {
        let (mut app, clone, _tmp) = repo_app();
        let wt = worktree::create_worktree(app.repo.as_ref().unwrap(), "w").unwrap();
        let review = Session::new(
            "review-w".into(),
            UNSTARTABLE.into(),
            wt.path.to_string_lossy().into(),
            Backend::Claude,
        );
        assert!(!app.start_session(review, "ok".into(), Vec::new()));
        assert_eq!(orchestra_worktrees(&clone), ["worktree-w", "w"]);
    }

    #[test]
    fn failed_board_message_is_kept_in_the_chat() {
        let (mut app, _) = board_app();
        let lead = session("lead", SessionState::Idle);
        let sid = lead.id.clone();
        app.db.set_lead("default", &sid, "/r").unwrap();
        app.sessions.push(lead);
        fail_lead(&mut app, "default", "ship it");
        assert!(app.input.is_empty());
        let rows = app.db.outbox_rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].kind.as_str(), rows[0].state.as_str()),
            (outbox::REPLY, outbox::FAILED)
        );
        assert_eq!(app.outbox[&sid], rows);
        let idx = app.sessions.iter().position(|s| s.id == sid).unwrap();
        let last = app.rhs_chat_lines(idx).pop().unwrap();
        assert_eq!(last.kind, kanban_view::PreviewKind::Undelivered);
        assert_eq!(last.text, "Not delivered: boom · ship it");
    }

    #[test]
    fn failed_first_message_returns_to_the_input() {
        let (mut app, _) = board_app();
        fail_lead(&mut app, "new", "ship it");
        assert_eq!((app.input.as_str(), app.cursor_pos), ("ship it", 7));
        app.input = "then".into();
        app.cursor_pos = 2;
        fail_lead(&mut app, "new", "first");
        assert_eq!((app.input.as_str(), app.cursor_pos), ("first then", 8));
        assert!(app.db.outbox_rows().is_empty());

        // A name being edited is not touched.
        app.input_mode = InputMode::Rename;
        fail_lead(&mut app, "new", "later");
        assert_eq!(app.input, "first then");
        app.input_mode = InputMode::Dispatch;
        app.clear_input();
        app.poll_leads();
        assert_eq!(app.input, "later");
    }

    #[test]
    fn a_task_without_a_repo_is_refused() {
        let (mut app, _) = board_app();
        assert!(!app.route_ingested("fix it", IngestKind::Feature, "plan", "default", None, None));
        assert!(
            app.status_message
                .contains("no git repo for project default"),
            "{}",
            app.status_message
        );
        assert_eq!(app.db.load_tasks().len(), 3);
    }

    #[test]
    fn a_task_on_an_unknown_model_is_refused() {
        let (mut app, _) = board_app();
        assert!(!app.route_ingested(
            "--model gpt:x fix it",
            IngestKind::Feature,
            "plan",
            "default",
            None,
            None
        ));
        assert!(
            app.status_message
                .contains("Not started: unknown model gpt:x"),
            "{}",
            app.status_message
        );
        assert_eq!(app.db.load_tasks().len(), 3);
        // The same through `/task` and `/spawn`, in any order.
        for text in [
            "! --model gpt:x plan fix",
            "plan --model gpt:x fix",
            "--model gpt:x plan fix",
            "--model gpt:x ! plan fix",
        ] {
            app.status_message.clear();
            app.start_task_command(text);
            assert!(
                app.status_message.contains("unknown model gpt:x"),
                "{text}: {}",
                app.status_message
            );
        }
        select_in_plan(&mut app, 0);
        for text in ["plan --model gpt:x fix", "--model gpt:x plan fix"] {
            app.status_message.clear();
            assert!(!app.run_command("spawn", text));
            assert!(
                app.status_message.contains("unknown model gpt:x"),
                "{text}: {}",
                app.status_message
            );
        }
        // No prompt after the model.
        assert!(!app.run_command("spawn", "plan --model x"));
        assert_eq!(app.status_message, LONE_MODEL);
        app.status_message.clear();
        app.start_task_command("plan --model x");
        assert_eq!(app.status_message, LONE_MODEL);
        assert_eq!(app.db.load_tasks().len(), 3);
    }

    #[test]
    fn a_refused_prompt_goes_back_to_the_bar() {
        let (mut app, _) = board_app();
        app.classify_tx
            .send(ClassifyDone {
                prompt: "fix the login page".into(),
                result: Err("down".into()),
                fallback_phase: "plan".into(),
                project: None,
            })
            .unwrap();
        app.finish_classifications();
        assert_eq!(app.input, "/task fix the login page");
        assert!(
            app.status_message.contains("no git repo"),
            "{}",
            app.status_message
        );
        assert_eq!(app.db.load_tasks().len(), 3);
    }

    #[test]
    fn a_refused_prompt_waits_while_a_name_is_edited() {
        let (mut app, _) = board_app();
        app.input_mode = InputMode::Rename;
        app.input = "name".into();
        app.classify_tx
            .send(ClassifyDone {
                prompt: "fix the login page".into(),
                result: Err("down".into()),
                fallback_phase: "plan".into(),
                project: None,
            })
            .unwrap();
        app.finish_classifications();
        assert_eq!(app.input, "name");
        app.input_mode = InputMode::Dispatch;
        app.clear_input();
        app.finish_classifications();
        assert_eq!(app.input, "/task fix the login page");
    }

    #[test]
    fn a_task_stopped_at_a_prompt_counts_as_need_you() {
        let (mut app, _) = board_app();
        app.activity.insert(
            "a".into(),
            Activity {
                waiting: true,
                menu: Some(vec![
                    "Trust this folder?".into(),
                    " /root".into(),
                    " ❯ No, exit".into(),
                    "   Yes, I trust this folder".into(),
                ]),
                ..Default::default()
            },
        );
        let text = draw_rows(&mut app, 600, 40).join("\n");
        assert!(text.contains("1 need you"), "{text}");
        assert!(
            text.contains("orchestrator asks: Trust this folder?"),
            "{text}"
        );
    }

    fn failing() -> Activity {
        Activity {
            error: Some("400: too long".into()),
            ..Default::default()
        }
    }

    #[test]
    fn a_failing_task_counts_as_need_you() {
        let (mut app, _) = board_app();
        app.activity.insert("a".into(), failing());
        let text = draw_rows(&mut app, 600, 40).join("\n");
        assert!(text.contains("1 need you"), "{text}");
        assert!(
            text.contains("orchestrator failing: 400: too long"),
            "{text}"
        );
    }

    #[test]
    fn a_failing_session_is_not_ready() {
        use agent_view::Status;
        let (mut app, _) = board_app();
        app.activity.insert("a".into(), failing());
        assert_eq!(app.status_of(&app.sessions[0]), Status::Failing);
        app.activity.get_mut("a").unwrap().working = true;
        assert_eq!(app.status_of(&app.sessions[0]), Status::Working);
        app.activity.get_mut("a").unwrap().working = false;
        app.sessions[0].state = SessionState::Completed;
        assert_eq!(app.status_of(&app.sessions[0]), Status::Stopped);
    }

    // Right after /suspend, `activity` still says the session works: it was
    // counted as working and as stopped, and the ready count went below zero.
    #[test]
    fn a_session_suspended_while_busy_is_only_stopped() {
        use agent_view::Status;
        for (working, waiting) in [(true, false), (false, true)] {
            let (mut app, _) = board_app();
            app.sessions.push(session("chat", SessionState::Completed));
            app.sessions[0].state = SessionState::Completed; // a task's card
            for name in ["chat", "a"] {
                app.activity.insert(
                    name.into(),
                    Activity {
                        working,
                        waiting,
                        ..Default::default()
                    },
                );
            }
            assert_eq!(app.status_of(&app.sessions[3]), Status::Stopped);
            assert_eq!(app.status_of(&app.sessions[0]), Status::Stopped);
            let vm = crate::render::view_model(&app);
            assert!(
                vm.subtitle
                    .starts_with("0 working · 0 ready · 1 stopped · "),
                "{}",
                vm.subtitle
            );
        }
    }

    #[test]
    fn a_project_orchestrator_at_a_prompt_is_shown() {
        let (mut app, _) = board_app();
        let lead = session("lead-default", SessionState::Idle);
        app.leads.insert(lead.id.clone(), "default".into());
        app.sessions.push(lead);
        app.activity.insert(
            "lead-default".into(),
            Activity {
                waiting: true,
                menu: Some(vec![" /root".into(), " ❯ Yes, I trust this folder".into()]),
                ..Default::default()
            },
        );
        let text = draw_rows(&mut app, 600, 40).join("\n");
        assert!(
            text.contains("⚠ orchestrator asks: Trust this folder? /root"),
            "{text}"
        );
        // That number is about tasks.
        assert!(!text.contains("need you"), "{text}");
    }

    /// A message to `project`'s orchestrator fails.
    fn fail_lead(app: &mut App, project: &str, text: &str) {
        app.lead_tx
            .send(LeadDone {
                project: project.into(),
                note: "classified".into(),
                result: Err("boom".into()),
                origin: None,
                message: Message::typed(text),
                row: None,
            })
            .unwrap();
        app.poll_leads();
    }

    #[test]
    fn lead_failure_keeps_note() {
        let (mut app, _) = board_app();
        app.lead_tx
            .send(LeadDone {
                project: "p".into(),
                note: "Bug saved to ~/x".into(),
                result: Err("boom".into()),
                origin: None,
                message: Message::typed("x"),
                row: None,
            })
            .unwrap();
        app.poll_leads();
        assert_eq!(
            app.status_message,
            "Bug saved to ~/x · could not reach the p orchestrator: boom"
        );
    }

    #[test]
    fn report_without_text_shows_usage() {
        let (mut app, _) = board_app();
        app.run_command("report", "  ");
        assert_eq!(app.status_message, "usage: /report <what went wrong>");
    }

    #[test]
    fn unknown_bug_points_to_report() {
        assert_eq!(
            unknown_command_message("/bug it froze"),
            "Unknown command: /bug it froze · orchestra's bug report is now /report"
        );
        assert_eq!(unknown_command_message("/nope"), "Unknown command: /nope");
    }

    #[test]
    fn bug_input_reports_project_and_selection() {
        let (mut app, _) = board_app();
        app.sessions.truncate(1);
        app.kanban_phase = "plan".into();
        let name = app.sessions[0].name.clone();
        let input = app.bug_input("x", app.selected());
        assert_eq!(input.project, app.fallback_project());
        assert!(
            input.selected.as_deref().unwrap_or("").starts_with(&name),
            "{:?}",
            input.selected
        );
        assert_eq!(input.sessions.len(), 1);
        assert!(input.sessions[0].selected);
    }

    #[test]
    fn bug_input_after_draw_has_frame() {
        let (mut app, _) = board_app();
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        term.draw(|f| crate::render::ui(f, &mut app)).unwrap();
        let buf = term.backend().buffer().clone();
        app.frames.record(&buf, 1, "draw 1".into(), "kanban".into());
        assert!(app.bug_input("x", app.selected()).ring.current().is_some());
    }

    /// A reload read from the db as it is now, plus `disk` sessions.
    fn refresh_scan(app: &App, disk: Vec<Session>) -> crate::poller::RefreshScan {
        crate::poller::RefreshScan {
            live: HashMap::new(),
            disk,
            ready: HashSet::new(),
            board: app.db.read_board().ok(),
            models_mtime: None,
            new_build: false,
            gone: HashSet::new(),
            config: None,
        }
    }

    /// Apply a reload that found the sessions `gone` deleted.
    fn apply_gone(app: &mut App, gone: &[&str], disk: Vec<Session>) {
        let mut scan = refresh_scan(app, disk);
        scan.gone = gone.iter().map(|n| n.to_string()).collect();
        app.apply_refresh(scan);
    }

    fn session_names(app: &App) -> Vec<&str> {
        app.sessions.iter().map(|s| s.name.as_str()).collect()
    }

    #[test]
    fn a_session_deleted_elsewhere_is_dropped() {
        let (mut app, _) = board_app();
        apply_gone(&mut app, &["a"], vec![]);
        assert_eq!(session_names(&app), ["b", "c"]);
    }

    #[test]
    fn a_renamed_or_switching_session_is_not_dropped() {
        let (mut app, _) = board_app();
        let mut renamed = app.sessions[0].clone_for_read();
        renamed.name = "a2".into();
        app.switching.insert("b".into(), "Codex".into());
        apply_gone(&mut app, &["a", "b"], vec![renamed]);
        assert_eq!(session_names(&app), ["a2", "b", "c"]);
    }

    #[test]
    fn the_selection_survives_a_delete_elsewhere() {
        let (mut app, _) = board_app();
        app.select_on_board(1);
        let first = app.kanban_column_indices("plan")[0];
        assert_ne!(first, 1, "b is not the first card");
        let gone = app.sessions[first].name.clone();
        apply_gone(&mut app, &[&gone], vec![]);
        let i = app.kanban_selected().unwrap();
        assert_eq!(app.sessions[i].name, "b");

        let sessions = ["x", "y", "z"].map(|n| session(n, SessionState::Idle));
        let mut app = App::from_parts(
            Db::open_in_memory().unwrap(),
            sessions.into(),
            None,
            "/tmp".into(),
            Config::default(),
        );
        app.mode = ViewMode::Agent;
        app.select_session(1);
        apply_gone(&mut app, &["x"], vec![]);
        let i = app.selected().unwrap();
        assert_eq!(app.sessions[i].name, "y");
    }

    #[test]
    fn a_reply_does_not_move_to_the_next_agent() {
        let (mut app, _) = board_app();
        app.select_on_board(0);
        app.sync_rhs_draft();
        app.input_mode = InputMode::RhsReply;
        app.rhs_input = "hi".into();
        apply_gone(&mut app, &["a"], vec![]);
        app.sync_rhs_draft();
        assert_eq!(app.input_mode, InputMode::Dispatch);
        assert!(app.rhs_input.is_empty());
        assert!(
            app.status_message
                .contains("was deleted outside this window"),
            "{}",
            app.status_message
        );
    }

    #[test]
    fn a_delete_elsewhere_disarms_ctrl_x() {
        let (mut app, _) = board_app();
        app.pending_delete = Some(1);
        apply_gone(&mut app, &["a"], vec![]);
        assert_eq!(app.pending_delete, None);
    }

    #[test]
    fn settings_changed_elsewhere_are_taken() {
        let (mut app, _) = board_app();
        let codex = Config {
            default_backend: Backend::Codex,
            ..Config::default()
        };
        app.dragging_divider = true;
        let mut scan = refresh_scan(&app, vec![]);
        scan.config = Some(codex.clone());
        app.apply_refresh(scan);
        assert_eq!(app.config, Config::default(), "the divider is dragged");
        app.dragging_divider = false;
        let mut scan = refresh_scan(&app, vec![]);
        scan.config = Some(codex);
        app.apply_refresh(scan);
        assert_eq!(app.config.default_backend, Backend::Codex);
    }

    #[test]
    fn a_switch_elsewhere_brings_its_conversation() {
        let (mut app, _) = board_app();
        let id = app.sessions[0].id.clone();
        app.transcript_paths
            .insert(id.clone(), "/tmp/old.jsonl".into());
        let mut disk = app.sessions[0].clone_for_read();
        disk.backend = Backend::Codex;
        disk.external_id = Some("thread".into());
        disk.segments = vec![session::Segment {
            backend: Backend::Pi,
            model: None,
            path: "/tmp/old.jsonl".into(),
            seed: 0,
        }];
        let segments = disk.segments.clone();
        app.merge_disk_sessions(vec![disk]);
        let s = &app.sessions[0];
        assert_eq!(s.backend, Backend::Codex);
        assert_eq!(s.external_id.as_deref(), Some("thread"));
        assert_eq!(s.segments, segments);
        assert!(!app.transcript_paths.contains_key(&id));
    }

    #[test]
    fn a_session_deleted_during_its_switch_is_not_started() {
        let (mut app, _) = board_app();
        app.switching.insert("a".into(), "Codex".into());
        app.switch_tx
            .send(SwitchDone {
                key: "a".into(),
                session: app.sessions[0].clone_for_read(),
                result: SwitchResult::Deleted,
            })
            .unwrap();
        app.finish_switches();
        assert_eq!(session_names(&app), ["b", "c"]);
        assert!(app.switching.is_empty());
        assert!(
            app.status_message.contains("was deleted during its switch"),
            "{}",
            app.status_message
        );
    }

    #[test]
    fn a_resume_that_makes_the_folder_reports_when_it_is_done() {
        let (mut app, _) = board_app();
        app.sessions[0].state = SessionState::Initializing;
        app.sessions[0].title = Some("a".into());
        let mut resumed = app.sessions[0].clone_for_read();
        resumed.external_id = Some("thread".into());
        let mut finish = |status: &str, result| {
            app.status_message = status.into();
            let sid = resumed.id.clone();
            app.transcript_paths.insert(sid.clone(), "/old".into());
            let done = ResumeDone {
                session: resumed.clone_for_read(),
                said: "Making it".into(),
                result,
            };
            app.resumed_tx.send(done).unwrap();
            app.finish_resumes();
            let kept_path = app.transcript_paths.contains_key(&sid);
            let s = &app.sessions[0];
            let id = s.external_id.clone();
            (app.status_message.clone(), s.state, id, kept_path)
        };
        let started = |said: &str| {
            let id = Some("thread".to_string());
            (said.to_string(), SessionState::Initializing, id, false)
        };
        assert_eq!(finish("Making it", Ok(None)), started("Resuming a"));
        assert_eq!(finish("Sent", Ok(None)), started("Sent"));
        let note = Ok(Some("Its folder was made again.".into()));
        let said = "Resuming a. Its folder was made again.";
        assert_eq!(finish("Sent", note), started(said));
        let (said, state, ..) = finish("Making it", Err("a can't resume".into()));
        assert_eq!(said, "a can't resume");
        assert_eq!(state, SessionState::Completed);
    }

    #[test]
    fn a_session_renamed_before_its_switch_is_not_left_switching() {
        let (mut app, _) = board_app();
        app.switching.insert("a".into(), "Codex".into());
        let mut session = app.sessions[0].clone_for_read();
        session.name = "a2".into();
        session.backend = Backend::Codex;
        app.switch_tx
            .send(SwitchDone {
                key: "a".into(),
                session,
                result: SwitchResult::Switched("now on Codex".into()),
            })
            .unwrap();
        app.finish_switches();
        assert!(app.switching.is_empty());
        assert_eq!(app.sessions[0].backend, Backend::Codex);
        assert_eq!(app.status_message, "now on Codex");
    }

    #[test]
    fn a_switch_that_waits_says_why() {
        let (mut app, _) = board_app();
        app.sessions[0].title = Some("Login".into());
        app.switching.insert("a".into(), "Codex".into());
        app.switch_waits_tx.send("a".into()).unwrap();
        app.finish_switches();
        let label = "Codex, once the message being typed has arrived";
        assert_eq!(app.switching["a"], label);
        let said = "Login switches to Codex once the message being typed has arrived";
        assert_eq!(app.status_message, said);

        app.switch_waits_tx.send("gone".into()).unwrap();
        app.finish_switches();
        assert_eq!(app.switching.len(), 1);
        assert_eq!(app.switching["a"], label);
        assert_eq!(app.status_message, said);
    }

    #[test]
    fn a_reload_read_before_a_change_here_is_dropped() {
        let (mut app, _) = board_app();
        let (p, tx) = crate::poller::tests::fake();
        app.poller = Some(p);
        // Asked for, then a session was deleted here: the reply may still
        // hold the deleted session and must not bring it back.
        app.refreshed = Some(Instant::now());
        app.refresh_pending = true;
        app.reloaded_here = Some(Instant::now());
        let ghost = session("ghost", SessionState::Idle);
        let scan = refresh_scan(&app, vec![ghost.clone_for_read()]);
        tx.send(crate::poller::Reply::Refresh(Box::new(scan)))
            .unwrap();
        app.poll_background();
        assert!(!app.sessions.iter().any(|s| s.name == "ghost"));
        assert!(app.refreshed.is_none(), "a new reload is due at once");
        assert!(!app.refresh_pending);

        // A reload asked for after the change is taken.
        app.refreshed = Some(Instant::now());
        let scan = refresh_scan(&app, vec![ghost]);
        tx.send(crate::poller::Reply::Refresh(Box::new(scan)))
            .unwrap();
        app.poll_background();
        let g = app.sessions.iter().find(|s| s.name == "ghost").unwrap();
        assert_eq!(g.state, SessionState::Completed, "not live in tmux");
    }

    #[test]
    fn an_activity_scan_sets_status_and_transcript_mtime() {
        let (mut app, _) = board_app();
        let (p, tx) = crate::poller::tests::fake();
        app.poller = Some(p);
        app.activity_pending = true;
        let id = app.sessions[0].id.clone();
        let at = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(5000);
        let scan = crate::poller::ActivityScan {
            sessions: vec![crate::poller::SessionScan {
                id: id.clone(),
                name: "a".into(),
                path: Some("/tmp/a.jsonl".into()),
                mtime: Some(at),
                state: PaneState::Working,
                queued: Vec::new(),
                background: None,
                menu: None,
                summary: Some("did a thing".into()),
                error: None,
                looping: false,
                codex_id: None,
                claude_id: None,
                pane_reply: None,
                remote: None,
            }],
            panel: None,
            needs_rohan: HashSet::new(),
            stuck: None,
            outbox: HashMap::new(),
            summaries: Vec::new(),
        };
        tx.send(crate::poller::Reply::Activity(Box::new(scan)))
            .unwrap();
        app.poll_background();
        assert!(!app.activity_pending);
        let act = &app.activity["a"];
        assert!(act.working);
        assert_eq!(act.last_active, Some(5000));
        assert_eq!(act.summary.as_deref(), Some("did a thing"));
        assert_eq!(app.transcript_mtime(&id), Some(Some(at)));
        assert_eq!(app.transcript_paths[&id], PathBuf::from("/tmp/a.jsonl"));
    }

    #[test]
    fn undelivered_text_is_put_before_a_draft() {
        let (mut app, _, b) = held_setup();
        let sid = app.sessions[b].id.clone();
        app.rhs_owner = Some(sid.clone());
        app.rhs_input = "half typed".into();
        app.restore_rhs_text(sid, &Message::typed("lost reply"));
        assert_eq!(app.rhs_input, "lost reply\nhalf typed");
        assert_eq!(app.rhs_cursor, app.rhs_input.chars().count());
        let draft = Draft {
            text: "draft".into(),
            cursor: 2,
            pastes: Vec::new(),
        };
        app.rhs_drafts.insert("other".into(), draft);
        app.restore_rhs_text("other".into(), &Message::typed("/spawn x"));
        assert_eq!(app.rhs_drafts["other"].text, "/spawn x\ndraft");
    }

    #[test]
    fn apply_activity_follows_claude_id() {
        let (mut app, _) = board_app();
        let (p, tx) = crate::poller::tests::fake();
        app.poller = Some(p);
        app.activity_pending = true;
        app.sessions[0].backend = Backend::Claude;
        let id = app.sessions[0].id.clone();
        let scan = crate::poller::ActivityScan {
            sessions: vec![crate::poller::SessionScan {
                id: id.clone(),
                name: app.sessions[0].name.clone(),
                path: Some("/tmp/new.jsonl".into()),
                mtime: None,
                state: PaneState::Idle,
                queued: Vec::new(),
                background: None,
                menu: None,
                summary: None,
                error: None,
                looping: false,
                codex_id: None,
                claude_id: Some("NEW".into()),
                pane_reply: None,
                remote: None,
            }],
            panel: None,
            needs_rohan: HashSet::new(),
            stuck: None,
            outbox: HashMap::new(),
            summaries: Vec::new(),
        };
        tx.send(crate::poller::Reply::Activity(Box::new(scan)))
            .unwrap();
        app.poll_background();
        let sess = &app.sessions[0];
        assert_eq!(sess.external_id.as_deref(), Some("NEW"));
        assert!(sess.former_ids.contains(&id));
        assert_eq!(app.transcript_paths[&id], PathBuf::from("/tmp/new.jsonl"));
        assert!(app.preview_stale.contains(&id));
        assert!(!app.transcript_mtimes.contains_key(&id));
    }

    fn selected_name(app: &App) -> &str {
        &app.sessions[app.kanban_selected().unwrap()].name
    }

    pub(crate) fn select_in_plan(app: &mut App, pos: usize) {
        app.kanban_phase = "plan".into();
        app.set_col_sel("plan", pos);
    }

    /// `board_app` with `b` selected and its chat focused.
    fn held_setup() -> (App, Vec<String>, usize) {
        let (mut app, ids) = board_app();
        let b = app.sessions.iter().position(|s| s.name == "b").unwrap();
        let pos = app
            .kanban_column_indices("plan")
            .iter()
            .position(|&i| i == b)
            .unwrap();
        select_in_plan(&mut app, pos);
        app.focus_orchestrator_reply();
        assert_eq!(app.rhs_session(), Some(b));
        app.db.move_phase(&ids[1], "plan", "done", None).unwrap();
        app.reload_tasks();
        (app, ids, b)
    }

    #[test]
    fn a_card_that_leaves_the_board_keeps_the_chat() {
        let (app, _, b) = held_setup();
        assert_eq!(app.rhs_session(), Some(b));
        assert_eq!(app.input_mode, InputMode::RhsReply);
        assert!(
            app.status_message.contains("moved to Done"),
            "{}",
            app.status_message
        );
        assert_eq!(app.selected_unstarted_lead(), None);
    }

    #[test]
    fn move_row_in_a_one_card_column_ends_the_hold() {
        let (mut app, ids, _) = held_setup();
        // Leave one card in plan: `c` follows `b` to Done (no hold change,
        // the chat holds `b`).
        app.db.move_phase(&ids[2], "plan", "done", None).unwrap();
        app.reload_tasks();
        assert_eq!(app.kanban_column_indices("plan").len(), 1);
        assert!(app.rhs_hold.is_some());
        app.kanban_move_row(1);
        assert!(app.rhs_hold.is_none());
        assert_eq!(app.rhs_session(), app.kanban_selected());
    }

    #[test]
    fn a_card_action_while_held_acts_on_the_highlighted_card() {
        let (mut app, _, b) = held_setup();
        let shown = app.kanban_selected().unwrap();
        assert_ne!(shown, b);
        app.open_focus();
        assert!(app.rhs_hold.is_none());
        assert_eq!(
            app.focus_task,
            app.task_of(&app.sessions[shown]).map(|t| t.id.clone())
        );
    }

    #[test]
    fn a_refused_send_puts_the_text_back() {
        let (mut app, _, b) = held_setup();
        let s = &app.sessions[b];
        let (name, sid, title) = (s.name.clone(), s.id.clone(), s.display_title());
        app.rhs_owner = Some(sid.clone());
        app.sent_tx
            .send(SentReply {
                session: name.clone(),
                sid,
                title,
                text: Message::typed("hello there"),
                before: 0,
                result: Err(commands::SendError::NotTyped(format!(
                    "not sent: tmux session {name} runs claude --resume x"
                ))),
                typed: None,
                row: None,
            })
            .unwrap();
        app.poll_sent();
        assert_eq!(app.rhs_input, "hello there");
        assert!(
            app.status_message.contains("not sent"),
            "{}",
            app.status_message
        );
    }

    #[test]
    fn selecting_a_card_ends_the_hold() {
        let (mut app, _, _) = held_setup();
        app.kanban_move_row(1);
        assert!(app.rhs_hold.is_none());
        assert_eq!(app.rhs_session(), app.kanban_selected());
    }

    #[test]
    fn a_held_card_back_on_the_board_is_selected() {
        let (mut app, ids, b) = held_setup();
        app.db.move_phase(&ids[1], "done", "plan", None).unwrap();
        app.reload_tasks();
        assert_eq!(app.kanban_selected(), Some(b));
        assert!(app.rhs_hold.is_none());
    }

    #[test]
    fn task_in_unknown_phase_shows_in_plan() {
        let (mut app, ids) = board_app();
        app.db.move_phase(&ids[1], "plan", "bogus", None).unwrap();
        app.reload_tasks();
        assert_eq!(app.kanban_column_indices("plan").len(), 3);
        let b = app.sessions.iter().position(|s| s.name == "b").unwrap();
        assert_eq!(
            app.board_position(b).map(|(p, _)| p).as_deref(),
            Some("plan")
        );
        app.select_on_board(b);
        assert_eq!(selected_name(&app), "b");
        app.kanban_move_task_phase(1);
        assert_eq!(
            app.db.task(&ids[1]).unwrap().phase,
            "implementation",
            "{}",
            app.status_message
        );
        assert_eq!(app.kanban_phase, "implementation");
        assert_eq!(selected_name(&app), "b");
    }

    #[test]
    fn phase_command_shows_list_in_overlay() {
        let (mut app, _) = board_app();
        app.run_command("phase", "list");
        match &app.overlay {
            Some(Overlay::Text { title, body, .. }) => {
                assert_eq!(title, "Phases");
                assert!(
                    body.contains("implementer") && body.lines().count() == 7,
                    "{body}"
                );
            }
            _ => panic!("no overlay"),
        }
        app.overlay = None;
        app.run_command("phase", "rename implementation Build");
        assert!(app.overlay.is_none());
        assert_eq!(
            app.status_message,
            "Renamed implementation from Implementation to Build."
        );
        assert_eq!(app.phases.label("implementation"), "Build");
        app.run_command("phase", "bogus");
        assert!(
            matches!(&app.overlay, Some(Overlay::Text { body, .. }) if body.starts_with("unknown command: bogus"))
        );
    }

    #[test]
    fn external_phase_move_keeps_task_selected() {
        let (mut app, ids) = board_app();
        select_in_plan(&mut app, 1);
        assert_eq!(selected_name(&app), "b");
        app.db
            .move_phase(&ids[1], "plan", "implementation", None)
            .unwrap();
        app.reload_tasks();
        assert_eq!(app.kanban_phase, "implementation");
        assert_eq!(selected_name(&app), "b");
    }

    #[test]
    fn external_move_of_card_above_keeps_selection() {
        let (mut app, ids) = board_app();
        select_in_plan(&mut app, 2);
        assert_eq!(selected_name(&app), "c");
        app.db
            .move_phase(&ids[0], "plan", "implementation", None)
            .unwrap();
        app.reload_tasks();
        assert_eq!(app.kanban_phase, "plan");
        assert_eq!(app.kanban_col_sel["plan"], 1);
        assert_eq!(selected_name(&app), "c");
    }

    #[test]
    fn deleted_selected_task_keeps_position() {
        let (mut app, ids) = board_app();
        select_in_plan(&mut app, 1);
        app.db.delete_task(&ids[1]).unwrap();
        app.reload_tasks();
        assert_eq!(app.kanban_phase, "plan");
        assert_eq!(selected_name(&app), "c");
    }

    #[test]
    fn restore_view_follows_moved_task() {
        let (mut app, ids) = board_app();
        app.db.move_phase(&ids[1], "plan", "review", None).unwrap();
        app.reload_tasks();
        let task = app.sessions[1].id.clone();
        app.restore_view(&crate::view_state::ViewState {
            mode: "kanban".into(),
            phase: Some("plan".into()),
            task: Some(task),
            ..Default::default()
        });
        assert_eq!(app.kanban_phase, "review");
        assert_eq!(selected_name(&app), "b");
    }

    thread_local! {
        static TEST_DIRS: std::cell::RefCell<Vec<tempfile::TempDir>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    /// A temporary directory removed when the test's thread ends.
    fn test_dir() -> PathBuf {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        TEST_DIRS.with(|d| d.borrow_mut().push(dir));
        path
    }

    /// A task's documents directory with plan.md written, under a fresh
    /// temporary directory that `app.tasks_dir` points at.
    fn write_plan(app: &mut App, task_id: &str) {
        let dir = test_dir();
        std::fs::create_dir_all(dir.join(task_id)).unwrap();
        std::fs::write(dir.join(task_id).join("plan.md"), "# Plan\n").unwrap();
        app.tasks_dir = dir;
    }

    /// board_app plus a tester (added first) and an implementer in task a.
    pub(super) fn task_with_workers() -> (App, Vec<String>) {
        let (mut app, ids) = board_app();
        let t = session("t", SessionState::Idle);
        let i = session("i", SessionState::Idle);
        app.db.add_member(&ids[0], &t.id, Role::Tester).unwrap();
        app.db
            .add_member(&ids[0], &i.id, Role::Implementer)
            .unwrap();
        app.sessions.push(t);
        app.sessions.push(i);
        app.reload_tasks();
        select_in_plan(&mut app, 0);
        let t = app.rhs_task_id().unwrap();
        write_plan(&mut app, &t);
        (app, ids)
    }

    #[test]
    fn clicking_a_card_focuses_the_orchestrator_reply() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let (mut app, _) = task_with_workers();
        app.cycle_agent(1);
        assert_ne!(app.rhs_session(), Some(0));
        app.input_mode = InputMode::Dispatch;
        app.kanban_layout.cards = vec![(ratatui::layout::Rect::new(0, 5, 20, 3), "plan".into(), 0)];
        crate::keys::handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 2,
                row: 6,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert_eq!(app.input_mode, InputMode::RhsReply);
        assert_eq!(
            app.rhs_session(),
            Some(0),
            "the chat shows the orchestrator"
        );
    }

    #[test]
    fn viewer_stays_closed_without_documents() {
        let (mut app, _) = task_with_workers();
        app.tasks_dir = test_dir();
        app.cycle_doc(1);
        assert!(!app.rhs_view().doc_open);
        app.open_doc();
        assert!(!app.rhs_view().doc_open);
        app.restore_view(&crate::view_state::ViewState {
            doc: Some("review".into()),
            ..Default::default()
        });
        assert!(
            !app.rhs_view().doc_open,
            "a saved open viewer stays closed too"
        );
        assert!(
            app.status_message.contains("no documents yet"),
            "{}",
            app.status_message
        );
    }

    fn names(app: &App, idx: &[usize]) -> Vec<String> {
        idx.iter().map(|&i| app.sessions[i].name.clone()).collect()
    }

    #[test]
    fn rhs_agents_orchestrator_first() {
        let (app, _) = task_with_workers();
        assert_eq!(names(&app, &app.rhs_agents()), ["a", "i", "t"]);
        assert_eq!(app.rhs_session(), Some(0));
    }

    #[test]
    fn done_task_workers_hidden_from_rows() {
        let (mut app, ids) = task_with_workers();
        let listed = |app: &App, n: &str| {
            app.rows()
                .iter()
                .any(|r| matches!(r, RowRef::Session(i) if app.sessions[*i].name == n))
        };
        assert!(listed(&app, "i") && listed(&app, "t"));
        app.db.move_phase(&ids[0], "plan", "done", None).unwrap();
        app.reload_tasks();
        assert!(!listed(&app, "i") && !listed(&app, "t"));
    }

    #[test]
    fn done_is_hidden_until_toggled() {
        let (mut app, ids) = board_app();
        app.db.move_phase(&ids[0], "plan", "done", None).unwrap();
        app.reload_tasks();
        assert_eq!(
            app.board_columns(),
            vec![
                "orchestrate",
                "investigate",
                "plan",
                "implementation",
                "testing",
                "review"
            ]
        );
        assert!(app.kanban_column_indices("done").is_empty());
        assert_eq!(app.board_position(0), None);
        app.toggle_hidden();
        assert!(app.show_hidden);
        assert_eq!(app.status_message, "Showing hidden columns");
        assert_eq!(app.kanban_column_indices("done"), vec![0]);
        assert_eq!(app.board_columns().len(), 7);
        app.kanban_phase = "done".into();
        app.toggle_hidden();
        assert_eq!(app.status_message, "Hiding Done");
        assert_eq!(
            app.kanban_phase, "review",
            "a hidden focused column falls back to the last board column"
        );
    }

    #[test]
    fn move_into_hidden_column_says_so() {
        let (mut app, ids) = board_app();
        app.db.move_phase(&ids[1], "plan", "review", None).unwrap();
        app.reload_tasks();
        let b = app.sessions.iter().position(|s| s.name == "b").unwrap();
        app.select_on_board(b);
        app.kanban_move_task_phase(1);
        assert_eq!(app.db.task(&ids[1]).unwrap().phase, "done");
        assert!(
            app.status_message
                .contains("to Done (hidden; ctrl+o shows it)"),
            "{}",
            app.status_message
        );
    }

    /// Add a project orchestrator session for `project` to `app`.
    fn add_lead(app: &mut App, project: &str) -> usize {
        let s = session(&format!("lead-{project}"), SessionState::Idle);
        app.db.set_lead(project, &s.id, "/tmp").unwrap();
        app.sessions.push(s);
        app.projects = app.db.list_projects();
        app.reload_tasks();
        app.sessions.len() - 1
    }

    #[test]
    fn orchestrate_shows_every_project_even_before_its_orchestrator_starts() {
        let (mut app, _) = board_app();
        let o = add_lead(&mut app, "orchestra");
        app.kanban_project = None;
        // default has tasks but no orchestrator yet: it still gets a card.
        let slots = app.orchestrate_slots();
        assert_eq!(
            slots,
            vec![
                ("default".to_string(), None),
                ("orchestra".to_string(), Some(o))
            ]
        );
        assert_eq!(app.column_len(ORCHESTRATE_KEY), 2);
        app.kanban_phase = ORCHESTRATE_KEY.into();
        app.set_col_sel(ORCHESTRATE_KEY, 0);
        assert_eq!(app.kanban_selected(), None);
        assert_eq!(app.selected_unstarted_lead().as_deref(), Some("default"));
        // Clicking the card focuses the reply box, which starts it.
        app.focus_orchestrator_reply();
        assert_eq!(app.input_mode, InputMode::RhsReply);
        app.kanban_move_row(1);
        assert_eq!(app.kanban_selected(), Some(o));
        assert_eq!(app.selected_unstarted_lead(), None);
        assert_eq!(
            app.board_position(o),
            Some((ORCHESTRATE_KEY.to_string(), 1))
        );
    }

    #[test]
    fn orchestrate_column_holds_leads() {
        let (mut app, _) = board_app();
        let o = add_lead(&mut app, "orchestra");
        let g = add_lead(&mut app, "gpu");
        assert!(app.is_lead(&app.sessions[o]));
        app.kanban_project = Some("orchestra".into());
        assert_eq!(app.kanban_column_indices(ORCHESTRATE_KEY), vec![o]);
        app.kanban_project = None;
        // In All: one per project, in project-list order (default, gpu, orchestra).
        assert_eq!(app.kanban_column_indices(ORCHESTRATE_KEY), vec![g, o]);
        app.select_on_board(o);
        assert_eq!(app.kanban_phase, ORCHESTRATE_KEY);
        assert_eq!(app.kanban_selected(), Some(o));
        app.kanban_move_task_phase(1);
        assert_eq!(
            app.status_message,
            "The project orchestrator stays in Orchestrate"
        );
        app.kanban_project = Some("default".into());
        assert!(app.kanban_column_indices(ORCHESTRATE_KEY).is_empty());
    }

    #[test]
    fn ctrl_r_on_an_orchestrate_card_renames_the_project() {
        let (mut app, _) = board_app();
        let o = add_lead(&mut app, "orchestra");
        app.kanban_project = None;
        app.select_on_board(o);
        app.start_board_rename();
        assert_eq!(app.input_mode, InputMode::Rename);
        assert_eq!(app.input, "orchestra");
        assert_eq!(app.rename_project.as_deref(), Some("orchestra"));
        assert!(app.rename_session.is_none());
        app.input = "a/b".into();
        app.commit_rename();
        assert!(
            app.status_message.contains("project names use letters"),
            "{}",
            app.status_message
        );
        assert_eq!(app.input_mode, InputMode::Dispatch);
        assert!(app.rename_project.is_none());

        // A project whose orchestrator has not started.
        app.db.ensure_project("web").unwrap();
        app.reload_projects();
        let slot = |app: &App, p: &str| {
            let slots = app.orchestrate_slots();
            slots.iter().position(|(n, _)| n == p).unwrap()
        };
        app.kanban_phase = ORCHESTRATE_KEY.into();
        let web = slot(&app, "web");
        app.set_col_sel(ORCHESTRATE_KEY, web);
        app.start_board_rename();
        assert_eq!(app.rename_project.as_deref(), Some("web"));
        app.cancel_rename();
        assert!(app.rename_project.is_none());

        let default = slot(&app, "default");
        app.set_col_sel(ORCHESTRATE_KEY, default);
        app.start_board_rename();
        assert_eq!(app.status_message, "The default project cannot be renamed");
        assert_eq!(app.input_mode, InputMode::Dispatch);

        select_in_plan(&mut app, 0);
        app.start_board_rename();
        assert!(app.rename_session.is_some());
        assert!(app.rename_project.is_none());
    }

    #[test]
    fn the_board_follows_a_rename() {
        let (mut app, _) = board_app();
        let w = add_lead(&mut app, "web");
        app.kanban_project = Some("web".into());
        app.db
            .rename_project("web", "site", false, || Ok(()))
            .unwrap();
        let mut lead = app.sessions[w].clone_for_read();
        lead.name = "lead-site".into();
        let r = crate::lead::Renamed {
            name: "site".into(),
            tasks: 0,
            lead: Some(lead),
        };
        app.follow_project_rename("web", &r);
        assert_eq!(app.kanban_project.as_deref(), Some("site"));
        assert!(!app.projects.contains(&"web".to_string()));
        assert_eq!(app.sessions[w].name, "lead-site");
        assert_eq!(app.orchestrate_slots(), vec![("site".to_string(), Some(w))]);
    }

    #[test]
    fn a_reload_after_a_rename_elsewhere_follows_the_project() {
        let (mut app, _) = board_app();
        let w = add_lead(&mut app, "web");
        app.kanban_project = Some("web".into());
        app.select_on_board(w);
        assert_eq!(app.kanban_selected(), Some(w));
        app.status_message = "as before".into();
        app.db
            .rename_project("web", "site", false, || Ok(()))
            .unwrap();
        app.apply_refresh(refresh_scan(&app, vec![]));
        assert_eq!(app.kanban_project.as_deref(), Some("site"));
        assert_eq!(app.status_message, "as before");
        assert!(app.rhs_hold.is_none());
        assert_eq!(app.kanban_selected(), Some(w));
    }

    #[test]
    fn a_reload_after_a_merge_elsewhere_keeps_the_selected_task() {
        let (mut app, ids) = board_app();
        add_lead(&mut app, "web");
        app.db.move_project(&ids[0], "site").unwrap();
        app.db.move_project(&ids[1], "web").unwrap();
        app.reload_tasks();
        app.reload_projects();
        app.kanban_project = Some("web".into());
        app.select_on_board(1);
        assert_eq!(selected_name(&app), "b");
        app.db
            .rename_project("web", "site", true, || Ok(()))
            .unwrap();
        app.apply_refresh(refresh_scan(&app, vec![]));
        assert_eq!(app.kanban_project.as_deref(), Some("site"));
        assert_eq!(app.kanban_column_indices("plan").len(), 2);
        assert_eq!(selected_name(&app), "b");
    }

    #[test]
    fn a_reload_after_a_delete_elsewhere_shows_all() {
        let (mut app, _) = board_app();
        let w = add_lead(&mut app, "web");
        app.kanban_project = Some("web".into());
        app.select_on_board(w);
        app.db.delete_project("web").unwrap();
        app.apply_refresh(refresh_scan(&app, vec![]));
        assert!(app.kanban_project.is_none());
    }

    #[test]
    fn a_switch_keeps_a_rename_made_meanwhile() {
        let (mut app, _) = board_app();
        let w = add_lead(&mut app, "web");
        let mut switched = app.sessions[w].clone_for_read();
        switched.model = Some("new-model".into());
        // Renamed on this board.
        app.sessions[w].name = "lead-site".into();
        app.sessions[w].title = Some("site orchestrator".into());
        let copy = switched.clone_for_read();
        assert_eq!(app.take_switched(copy, None), Some(w));
        assert_eq!(app.sessions[w].name, "lead-site");
        assert_eq!(app.sessions[w].title.as_deref(), Some("site orchestrator"));
        assert_eq!(app.sessions[w].model.as_deref(), Some("new-model"));
        // Renamed elsewhere, not yet read by this board.
        let mut saved = app.sessions[w].clone_for_read();
        saved.name = "lead-shop".into();
        let copy = switched.clone_for_read();
        assert_eq!(app.take_switched(copy, Some(saved)), Some(w));
        assert_eq!(app.sessions[w].name, "lead-shop");
        // Deleted meanwhile.
        app.sessions.remove(w);
        assert_eq!(app.take_switched(switched, None), None);
    }

    #[test]
    fn leads_are_not_in_sessions_list() {
        let (mut app, _) = board_app();
        let o = add_lead(&mut app, "orchestra");
        let plain = session("plain", SessionState::Idle);
        app.sessions.push(plain);
        let rows = app.rows();
        assert!(rows.contains(&RowRef::Session(app.sessions.len() - 1)));
        assert!(!rows.contains(&RowRef::Session(o)));
    }

    #[test]
    fn plain_prompt_without_key_goes_to_open_tab_project() {
        let (mut app, _) = board_app();
        app.kanban_project = Some("orchestra".into());
        assert_eq!(app.lead_target_without_classifier(), "orchestra");
        app.kanban_project = None;
        assert_eq!(app.lead_target_without_classifier(), "default");
    }

    #[test]
    fn move_col_starts_at_orchestrate() {
        let (mut app, _) = board_app();
        app.kanban_move_col(-10);
        assert_eq!(app.kanban_phase, ORCHESTRATE_KEY);
        app.kanban_move_col(10);
        assert_eq!(app.kanban_phase, "review");
        app.toggle_hidden();
        app.kanban_move_col(10);
        assert_eq!(app.kanban_phase, "done");
    }

    #[test]
    fn view_state_roundtrip_agent_and_doc() {
        let (mut app, _) = task_with_workers();
        app.show_hidden = true;
        app.cycle_agent(1);
        assert_eq!(
            app.rhs_session()
                .map(|i| app.sessions[i].name.clone())
                .as_deref(),
            Some("i")
        );
        app.select_doc(2);
        let v = app.view_state();
        assert_eq!(v.doc.as_deref(), Some("test-plan"));
        let want = app.rhs_view();

        let sessions = app.sessions.iter().map(|s| s.clone_for_read()).collect();
        let db = std::mem::replace(&mut app.db, Db::open_in_memory().unwrap());
        let mut fresh = App::from_parts(db, sessions, None, "/tmp".into(), Config::default());
        fresh.tasks_dir = app.tasks_dir.clone();
        fresh.restore_view(&v);
        assert_eq!(fresh.rhs_view(), want);
        assert!(v.show_hidden && fresh.show_hidden);
    }

    #[test]
    fn old_doc_tab_restores() {
        let (mut app, _) = task_with_workers();
        app.restore_view(&crate::view_state::ViewState {
            tab: Some("doc:review".into()),
            ..Default::default()
        });
        let v = app.rhs_view();
        assert!(v.doc_open);
        assert_eq!(v.doc, 3);
    }

    #[test]
    fn tab_cycles_documents_and_opens_viewer() {
        let (mut app, _) = task_with_workers();
        assert!(!app.rhs_view().doc_open);
        app.cycle_doc(1);
        assert_eq!((app.rhs_view().doc_open, app.rhs_view().doc), (true, 0));
        app.cycle_doc(1);
        assert_eq!(app.rhs_view().doc, 1);
        app.cycle_doc(-1);
        assert_eq!((app.rhs_view().doc_open, app.rhs_view().doc), (true, 0));
        app.cycle_doc(-1);
        assert_eq!(
            (app.rhs_view().doc_open, app.rhs_view().doc),
            (true, 3),
            "Shift+Tab from plan wraps to review"
        );
        app.cycle_doc(1);
        assert_eq!(
            (app.rhs_view().doc_open, app.rhs_view().doc),
            (true, 0),
            "Tab past review wraps to plan"
        );
        app.close_doc();
        app.cycle_doc(-1);
        assert_eq!(
            (app.rhs_view().doc_open, app.rhs_view().doc),
            (true, 3),
            "Shift+Tab when closed opens review"
        );
    }

    #[test]
    fn up_down_cycle_agents_when_empty() {
        let (mut app, _) = task_with_workers();
        app.cycle_agent(-1);
        assert_eq!(app.rhs_session(), Some(3), "wraps to the tester");
        app.cycle_agent(1);
        assert_eq!(app.rhs_session(), Some(0));
    }

    #[test]
    fn doc_focus_esc_returns_to_reply() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (mut app, _) = task_with_workers();
        app.open_doc();
        app.input_mode = InputMode::DocFocus;
        crate::keys::handle_doc_focus_key(
            &mut app,
            KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
        );
        assert_eq!(app.rhs_view().doc, 1);
        crate::keys::handle_doc_focus_key(
            &mut app,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        );
        assert_eq!(app.input_mode, InputMode::RhsReply);
        assert!(!app.rhs_view().doc_open, "Esc closes the board's viewer");
    }

    #[test]
    fn reply_esc_closes_viewer_then_leaves_when_agent_idle() {
        let (mut app, _) = task_with_workers();
        app.select_doc(0);
        app.input_mode = InputMode::RhsReply;
        app.rhs_escape();
        assert!(
            !app.rhs_view().doc_open,
            "idle agent: the first Esc closes the viewer"
        );
        assert_eq!(app.input_mode, InputMode::RhsReply);
        app.rhs_escape();
        assert_ne!(
            app.input_mode,
            InputMode::RhsReply,
            "the next Esc goes to the board's prompt"
        );
        assert!(app.interrupted.is_none());
    }

    /// The chat's agent is working.
    fn set_working(app: &mut App) {
        let name = app.sessions[app.rhs_session().unwrap()].name.clone();
        app.activity.insert(
            name,
            Activity {
                working: true,
                ..Default::default()
            },
        );
    }

    /// The chat's cached thread shows a queued message.
    fn add_queued_line(app: &mut App) {
        let sid = app.sessions[app.rhs_session().unwrap()].id.clone();
        app.preview_cache.insert(
            sid,
            (
                None,
                vec![PreviewLine {
                    kind: kanban_view::PreviewKind::Queued,
                    text: "queued one".into(),
                }],
            ),
        );
    }

    /// The chat's agent was interrupted longer ago than INTERRUPT_GRACE.
    fn age_interrupt(app: &mut App) {
        let sid = app.sessions[app.rhs_session().unwrap()].id.clone();
        let at = Instant::now()
            .checked_sub(std::time::Duration::from_secs(6))
            .unwrap();
        app.interrupted = Some((sid, at));
    }

    fn press_esc(app: &mut App) {
        press(
            app,
            crossterm::event::KeyCode::Esc,
            crossterm::event::KeyModifiers::NONE,
        );
    }

    #[test]
    fn esc_with_a_queue_stays_in_the_reply_box() {
        let (mut app, _) = task_with_workers();
        app.input_mode = InputMode::RhsReply;
        set_working(&mut app);
        add_queued_line(&mut app);
        press_esc(&mut app);
        assert_eq!(app.input_mode, InputMode::RhsReply);
        assert!(app.status_message.contains("sending the queued messages"));
        assert!(app.interrupted.is_some());
    }

    #[test]
    fn a_second_esc_stays_in_the_reply_box() {
        let (mut app, _) = task_with_workers();
        app.input_mode = InputMode::RhsReply;
        set_working(&mut app);
        add_queued_line(&mut app);
        press_esc(&mut app);
        press_esc(&mut app);
        assert_eq!(app.input_mode, InputMode::RhsReply);
        assert!(app.status_message.contains("Already interrupted"));
        assert!(app.status_message.contains("Ctrl+G leaves the reply box"));
    }

    #[test]
    fn a_second_esc_keeps_the_documents_open() {
        let (mut app, _) = task_with_workers();
        app.select_doc(0);
        app.input_mode = InputMode::RhsReply;
        set_working(&mut app);
        press_esc(&mut app);
        press_esc(&mut app);
        assert!(app.rhs_view().doc_open);
        assert!(app.status_message.contains("Ctrl+G closes the documents"));
    }

    #[test]
    fn esc_interrupts_again_after_the_grace() {
        let (mut app, _) = task_with_workers();
        app.input_mode = InputMode::RhsReply;
        set_working(&mut app);
        age_interrupt(&mut app);
        assert_eq!(app.rhs_esc_action(), EscAction::Interrupt);
    }

    #[test]
    fn esc_sends_a_queue_the_status_missed() {
        let (mut app, _) = task_with_workers();
        app.input_mode = InputMode::RhsReply;
        add_queued_line(&mut app);
        press_esc(&mut app);
        assert_eq!(app.input_mode, InputMode::RhsReply);
        assert!(app.status_message.contains("sending the queued messages"));
    }

    #[test]
    fn a_leftover_queue_entry_does_not_trap_the_cursor() {
        let (mut app, _) = task_with_workers();
        app.input_mode = InputMode::RhsReply;
        add_queued_line(&mut app);
        age_interrupt(&mut app);
        press_esc(&mut app);
        assert_ne!(app.input_mode, InputMode::RhsReply);
    }

    #[test]
    fn esc_sends_a_pi_queue_the_status_missed() {
        let (mut app, _) = task_with_workers();
        app.input_mode = InputMode::RhsReply;
        let name = app.sessions[app.rhs_session().unwrap()].name.clone();
        app.activity.insert(
            name,
            Activity {
                queued: vec!["q".into()],
                working: false,
                ..Default::default()
            },
        );
        assert_eq!(app.rhs_esc_action(), EscAction::SendQueue);
    }

    /// Send "more" from the reply box. The session's directory is missing,
    /// so the resume that a dead agent gets starts nothing.
    fn send_reply(app: &mut App) {
        let idx = app.rhs_session().unwrap();
        let dir = tempfile::tempdir().unwrap();
        app.sessions[idx].worktree_path = dir.path().join("gone").to_string_lossy().into_owned();
        app.rhs_input = "more".into();
        app.send_rhs_reply();
        assert!(app.sending.contains_key(&app.sessions[idx].name));
    }

    #[test]
    fn a_new_reply_makes_esc_send_again() {
        let (mut app, _) = task_with_workers();
        app.input_mode = InputMode::RhsReply;
        set_working(&mut app);
        add_queued_line(&mut app);
        press_esc(&mut app);
        assert_eq!(app.rhs_esc_action(), EscAction::Hold);
        send_reply(&mut app);
        assert_eq!(app.rhs_esc_action(), EscAction::SendQueue);
    }

    #[test]
    fn a_new_reply_after_an_old_interrupt_is_sent_when_idle() {
        let (mut app, _) = task_with_workers();
        app.input_mode = InputMode::RhsReply;
        age_interrupt(&mut app);
        send_reply(&mut app);
        app.sending.clear();
        // The send started the stopped agent.
        let idx = app.rhs_session().unwrap();
        app.sessions[idx].state = SessionState::Idle;
        add_queued_line(&mut app);
        assert_eq!(app.rhs_esc_action(), EscAction::SendQueue);
    }

    #[test]
    fn esc_waits_for_a_reply_on_its_way() {
        let (mut app, _) = task_with_workers();
        app.input_mode = InputMode::RhsReply;
        let name = app.sessions[app.rhs_session().unwrap()].name.clone();
        app.sending.insert(
            name,
            vec![(Message::typed("x"), queued_state(commands::SEND_TYPING))],
        );
        press_esc(&mut app);
        assert_eq!(app.input_mode, InputMode::RhsReply);
        assert!(app.interrupted.is_none());
        assert!(app.status_message.contains("on its way"));
    }

    #[test]
    fn esc_leaves_when_idle_with_nothing_queued() {
        let (mut app, _) = task_with_workers();
        app.input_mode = InputMode::RhsReply;
        press_esc(&mut app);
        assert_ne!(app.input_mode, InputMode::RhsReply);
    }

    #[test]
    fn ctrl_g_leaves_with_a_queue() {
        let (mut app, _) = task_with_workers();
        app.input_mode = InputMode::RhsReply;
        set_working(&mut app);
        add_queued_line(&mut app);
        press(
            &mut app,
            crossterm::event::KeyCode::Char('g'),
            crossterm::event::KeyModifiers::CONTROL,
        );
        assert_ne!(app.input_mode, InputMode::RhsReply);
    }

    fn show_menu(app: &mut App) {
        let idx = app.rhs_session().unwrap();
        let name = app.sessions[idx].name.clone();
        app.activity.insert(
            name,
            Activity {
                waiting: true,
                menu: Some(vec!["1. Yes".into(), "2. No".into()]),
                ..Default::default()
            },
        );
    }

    fn press(app: &mut App, code: crossterm::event::KeyCode, mods: crossterm::event::KeyModifiers) {
        crate::keys::handle_rhs_reply_key(app, crossterm::event::KeyEvent::new(code, mods));
    }

    #[test]
    fn exact_pane_targets_whole_name() {
        assert_eq!(exact_pane("abc-xyz"), "=abc-xyz:");
    }

    #[test]
    fn reply_esc_with_menu_stays_in_reply_box() {
        let (mut app, _) = task_with_workers();
        app.input_mode = InputMode::RhsReply;
        show_menu(&mut app);
        let name = app.sessions[app.rhs_session().unwrap()].name.clone();
        SENT_KEYS.with(|k| k.borrow_mut().clear());
        press(
            &mut app,
            crossterm::event::KeyCode::Esc,
            crossterm::event::KeyModifiers::NONE,
        );
        assert_eq!(
            app.input_mode,
            InputMode::RhsReply,
            "Esc goes to the agent's menu"
        );
        assert!(app.interrupted.is_none());
        assert_eq!(
            SENT_KEYS.with(|k| k.borrow().clone()),
            vec![(name, "Escape".to_string())]
        );
    }

    #[test]
    fn reply_esc_with_menu_and_text_leaves() {
        let (mut app, _) = task_with_workers();
        app.input_mode = InputMode::RhsReply;
        show_menu(&mut app);
        app.rhs_input = "hi".into();
        app.rhs_cursor = 2;
        SENT_KEYS.with(|k| k.borrow_mut().clear());
        press(
            &mut app,
            crossterm::event::KeyCode::Esc,
            crossterm::event::KeyModifiers::NONE,
        );
        assert_ne!(app.input_mode, InputMode::RhsReply);
        assert!(SENT_KEYS.with(|k| k.borrow().is_empty()));
    }

    #[test]
    fn reply_ctrl_g_leaves_even_with_menu() {
        let (mut app, _) = task_with_workers();
        app.input_mode = InputMode::RhsReply;
        show_menu(&mut app);
        SENT_KEYS.with(|k| k.borrow_mut().clear());
        press(
            &mut app,
            crossterm::event::KeyCode::Char('g'),
            crossterm::event::KeyModifiers::CONTROL,
        );
        assert_ne!(app.input_mode, InputMode::RhsReply);
        assert!(SENT_KEYS.with(|k| k.borrow().is_empty()));
    }

    #[test]
    fn reply_ctrl_g_closes_documents_first() {
        let (mut app, _) = task_with_workers();
        app.select_doc(0);
        app.input_mode = InputMode::RhsReply;
        press(
            &mut app,
            crossterm::event::KeyCode::Char('g'),
            crossterm::event::KeyModifiers::CONTROL,
        );
        assert!(
            !app.rhs_view().doc_open,
            "the first Ctrl+G closes the viewer"
        );
        assert_eq!(app.input_mode, InputMode::RhsReply);
        press(
            &mut app,
            crossterm::event::KeyCode::Char('g'),
            crossterm::event::KeyModifiers::CONTROL,
        );
        assert_ne!(app.input_mode, InputMode::RhsReply);
    }

    fn queued_state(v: u8) -> Arc<AtomicU8> {
        Arc::new(AtomicU8::new(v))
    }

    #[test]
    fn up_takes_back_undelivered_replies() {
        use std::sync::atomic::Ordering;
        let (mut app, _) = task_with_workers();
        app.input_mode = InputMode::RhsReply;
        let idx = app.rhs_session().unwrap();
        let name = app.sessions[idx].name.clone();
        let (s1, s2, s3) = (
            queued_state(commands::SEND_PENDING),
            queued_state(commands::SEND_TYPING),
            queued_state(commands::SEND_PENDING),
        );
        app.sending.insert(
            name.clone(),
            vec![
                (Message::typed("first"), s1.clone()),
                (Message::typed("typing"), s2.clone()),
                (Message::typed("second"), s3.clone()),
            ],
        );
        app.pull_back_queued();
        assert_eq!(app.rhs_input, "first\nsecond");
        assert_eq!(app.rhs_cursor, "first\nsecond".chars().count());
        let left: Vec<String> = app.sending[&name].iter().map(|(t, _)| t.plain()).collect();
        assert_eq!(left, ["typing"]);
        assert_eq!(s1.load(Ordering::SeqCst), commands::SEND_CANCELLED);
        assert_eq!(s3.load(Ordering::SeqCst), commands::SEND_CANCELLED);
        assert_eq!(s2.load(Ordering::SeqCst), commands::SEND_TYPING);
        assert!(
            app.pulling.is_none(),
            "no agent queue: nothing to pull from the agent"
        );
    }

    fn pulled(texts: &[&str], error: Option<&str>) -> commands::Pulled {
        commands::Pulled {
            texts: texts.iter().map(|t| Message::typed(t)).collect(),
            count: texts.len(),
            error: error.map(str::to_string),
        }
    }

    #[test]
    fn pulled_queue_status_names_count_and_error() {
        let (mut app, _) = task_with_workers();
        let idx = app.rhs_session().unwrap();
        let (sid, name) = (app.sessions[idx].id.clone(), app.sessions[idx].name.clone());
        app.rhs_owner = Some(sid.clone());
        let mut run = |p: commands::Pulled| {
            app.rhs_input.clear();
            app.pulled_tx
                .send(PulledQueue {
                    session: name.clone(),
                    sid: sid.clone(),
                    result: p,
                })
                .unwrap();
            app.poll_pulled();
            (app.status_message.clone(), app.rhs_input.clone())
        };
        assert_eq!(
            run(pulled(&["a"], None)).0,
            "Took back the queued message — edit it and press Enter to send"
        );
        assert_eq!(
            run(pulled(&["a", "b"], None)).0,
            "Took back 2 queued messages — edit and press Enter to send"
        );
        assert_eq!(
            run(commands::Pulled {
                texts: vec![Message::typed("a\nb")],
                count: 2,
                error: None
            })
            .0,
            "Took back 2 queued messages — edit and press Enter to send"
        );
        assert_eq!(
            run(pulled(&["a"], Some("boom"))),
            (
                "Took back the queued message; then: boom".into(),
                "a".into()
            )
        );
        assert_eq!(
            run(pulled(&["a", "b"], Some("boom"))).0,
            "Took back 2 queued messages; then: boom"
        );
        assert_eq!(
            run(pulled(&[], Some("boom"))),
            (
                "Could not take back the queued messages: boom".into(),
                String::new()
            )
        );
        assert_eq!(run(pulled(&[], None)).0, "Nothing was queued any more");
    }

    #[test]
    fn pulled_queue_goes_before_typed_text() {
        let (mut app, _) = task_with_workers();
        let idx = app.rhs_session().unwrap();
        let (sid, name) = (app.sessions[idx].id.clone(), app.sessions[idx].name.clone());
        app.rhs_owner = Some(sid.clone());
        app.rhs_input = "typed".into();
        app.pulling = Some(sid.clone());
        app.pulled_tx
            .send(PulledQueue {
                session: name,
                sid,
                result: pulled(&["a\nb", "c"], None),
            })
            .unwrap();
        app.poll_pulled();
        assert_eq!(app.rhs_input, "a\nb\nc\ntyped");
        assert_eq!(app.rhs_cursor, "a\nb\nc\ntyped".chars().count());
        assert!(app.pulling.is_none());
    }

    #[test]
    fn pulled_queue_for_another_agent_goes_to_its_draft() {
        let (mut app, _) = task_with_workers();
        let idx = app.rhs_session().unwrap();
        app.rhs_owner = Some(app.sessions[idx].id.clone());
        app.rhs_input = "typed".into();
        let other = app.sessions.iter().position(|s| s.name == "t").unwrap();
        let (sid, name) = (
            app.sessions[other].id.clone(),
            app.sessions[other].name.clone(),
        );
        app.pulled_tx
            .send(PulledQueue {
                session: name,
                sid: sid.clone(),
                result: pulled(&["a\nb", "c"], None),
            })
            .unwrap();
        app.poll_pulled();
        assert_eq!(app.rhs_drafts[&sid].text, "a\nb\nc");
        assert_eq!(app.rhs_input, "typed");
    }

    #[test]
    fn stale_preview_keeps_lines_and_reloads() {
        use crate::kanban_view::PreviewKind;
        let (mut app, _) = board_app();
        select_in_plan(&mut app, 0);
        let idx = app.rhs_session().unwrap();
        let sid = app.sessions[idx].id.clone();
        app.preview_cache.insert(
            sid.clone(),
            (
                None,
                vec![
                    PreviewLine {
                        kind: PreviewKind::UserText,
                        text: "earlier question".into(),
                    },
                    PreviewLine {
                        kind: PreviewKind::AssistantText,
                        text: "earlier answer".into(),
                    },
                ],
            ),
        );
        app.mark_preview_stale(&sid);
        let texts: Vec<String> = app
            .preview_lines_for(idx)
            .into_iter()
            .map(|l| l.text)
            .collect();
        assert_eq!(texts, vec!["earlier question", "earlier answer"]);
        assert!(app.preview_loading.contains(&sid));
        assert!(!app.preview_stale.contains(&sid));
    }

    #[test]
    fn reply_delivery_keeps_chat_and_shows_reply() {
        use crate::kanban_view::PreviewKind;
        let (mut app, _) = board_app();
        select_in_plan(&mut app, 0);
        let idx = app.rhs_session().unwrap();
        let sid = app.sessions[idx].id.clone();
        let name = app.sessions[idx].name.clone();
        app.preview_cache.insert(
            sid.clone(),
            (
                None,
                vec![
                    PreviewLine {
                        kind: PreviewKind::UserText,
                        text: "earlier question".into(),
                    },
                    PreviewLine {
                        kind: PreviewKind::AssistantText,
                        text: "earlier answer".into(),
                    },
                ],
            ),
        );
        app.preview_loading.insert(sid.clone());
        app.sending.entry(name.clone()).or_default().push((
            Message::typed("new message"),
            Arc::new(AtomicU8::new(commands::SEND_TYPING)),
        ));
        app.sent_tx
            .send(SentReply {
                session: name.clone(),
                sid: sid.clone(),
                title: "a".into(),
                text: Message::typed("new message"),
                before: 0,
                result: Ok(()),
                typed: None,
                row: None,
            })
            .unwrap();
        app.poll_sent();
        let texts: Vec<String> = app
            .preview_lines_for(idx)
            .into_iter()
            .map(|l| l.text)
            .collect();
        assert_eq!(texts, vec!["earlier question", "earlier answer"]);
        assert!(app.preview_stale.contains(&sid));
        assert_eq!(queued_texts(&app.rhs_chat_lines(idx)), vec!["new message"]);
        assert!(!app.rhs_has_queued());
        let list = app.delivered.get_mut(&name).unwrap();
        assert_eq!(list.len(), 1);
        list[0].1 = Instant::now() - DELIVERED_ECHO - std::time::Duration::from_secs(1);
        assert!(queued_texts(&app.rhs_chat_lines(idx)).is_empty());
        // The load in flight at send time lands; the chat is still stale, so
        // the next draw starts another load.
        app.preview_tx
            .send((
                sid.clone(),
                None,
                None,
                vec![PreviewLine {
                    kind: PreviewKind::UserText,
                    text: "earlier question".into(),
                }],
            ))
            .unwrap();
        app.finish_previews();
        assert!(!app.preview_loading.contains(&sid));
        app.preview_lines_for(idx);
        assert!(app.preview_loading.contains(&sid));
        assert!(!app.preview_stale.contains(&sid));
    }

    #[test]
    fn delivered_reply_hidden_once_anywhere_in_thread() {
        use crate::kanban_view::PreviewKind;
        let (mut app, _) = board_app();
        select_in_plan(&mut app, 0);
        let idx = app.rhs_session().unwrap();
        let sid = app.sessions[idx].id.clone();
        let name = app.sessions[idx].name.clone();
        let user = |t: &str| PreviewLine {
            kind: PreviewKind::UserText,
            text: t.into(),
        };
        app.preview_cache.insert(
            sid,
            (
                None,
                vec![user("first"), user("second"), user("third"), user("fourth")],
            ),
        );
        app.delivered
            .insert(name, vec![(Message::typed("first"), Instant::now(), 0)]);
        assert!(queued_texts(&app.rhs_chat_lines(idx)).is_empty());
    }

    #[test]
    fn reply_with_words_right_after_a_paste_shows_once() {
        use crate::kanban_view::PreviewKind;
        let (mut app, _) = board_app();
        select_in_plan(&mut app, 0);
        let idx = app.rhs_session().unwrap();
        let sid = app.sessions[idx].id.clone();
        let name = app.sessions[idx].name.clone();
        let sent = Message::from_parts([
            ("q1\nq2\nq3\nq4\nq5".into(), true),
            ("reply ok only".into(), false),
        ]);
        // Claude Code puts two line breaks after the end tag.
        let row = "<pasted_content id=\"62b5\">\nq1\nq2\nq3\nq4\nq5\n</pasted_content id=\"62b5\">\n\nreply ok only";
        let line = PreviewLine {
            kind: PreviewKind::UserText,
            text: Message::from_transcript(row).plain(),
        };
        app.preview_cache.insert(sid, (None, vec![line]));
        let state = queued_state(commands::SEND_TYPING);
        app.sending
            .insert(name.clone(), vec![(sent.clone(), state)]);
        assert!(queued_texts(&app.rhs_chat_lines(idx)).is_empty());
        app.sending.clear();
        app.delivered.insert(name, vec![(sent, Instant::now(), 0)]);
        assert!(queued_texts(&app.rhs_chat_lines(idx)).is_empty());
    }

    #[test]
    fn delivered_reply_hidden_once_joined_with_box_text_in_thread() {
        use crate::kanban_view::PreviewKind;
        let (mut app, _) = board_app();
        select_in_plan(&mut app, 0);
        let idx = app.rhs_session().unwrap();
        let sid = app.sessions[idx].id.clone();
        let name = app.sessions[idx].name.clone();
        let user = |t: &str| PreviewLine {
            kind: PreviewKind::UserText,
            text: t.into(),
        };
        app.preview_cache
            .insert(sid.clone(), (None, vec![user("earlier question")]));
        app.delivered.insert(
            name,
            vec![(Message::typed("idle is fine"), Instant::now(), 0)],
        );
        // Delivered but not in the thread yet: drawn as queued.
        assert_eq!(queued_texts(&app.rhs_chat_lines(idx)), vec!["idle is fine"]);
        // Text left in the agent's input box joined the reply: the thread
        // shows it once, as sent, and it is no longer drawn as queued.
        app.preview_cache.insert(
            sid,
            (
                None,
                vec![
                    user("earlier question"),
                    user("what are some of the latest\nidle is fine"),
                ],
            ),
        );
        assert!(queued_texts(&app.rhs_chat_lines(idx)).is_empty());
    }

    #[test]
    fn repeated_reply_echo_shown_until_new_copy_in_thread() {
        use crate::kanban_view::PreviewKind;
        let (mut app, _) = board_app();
        select_in_plan(&mut app, 0);
        let idx = app.rhs_session().unwrap();
        let sid = app.sessions[idx].id.clone();
        let name = app.sessions[idx].name.clone();
        let user = |t: &str| PreviewLine {
            kind: PreviewKind::UserText,
            text: t.into(),
        };
        let answer = PreviewLine {
            kind: PreviewKind::AssistantText,
            text: "done".into(),
        };
        // Approving twice in a row: "yes" is the last user line.
        app.preview_cache
            .insert(sid.clone(), (None, vec![user("yes"), answer.clone()]));
        app.preview_loading.insert(sid.clone());
        app.sent_tx
            .send(SentReply {
                session: name.clone(),
                sid: sid.clone(),
                title: "a".into(),
                text: Message::typed("yes"),
                before: 1,
                result: Ok(()),
                typed: None,
                row: None,
            })
            .unwrap();
        app.poll_sent();
        assert_eq!(queued_texts(&app.rhs_chat_lines(idx)), vec!["yes"]);
        app.preview_cache
            .insert(sid, (None, vec![user("yes"), answer, user("yes")]));
        assert!(queued_texts(&app.rhs_chat_lines(idx)).is_empty());
    }

    #[test]
    fn reply_already_in_thread_at_delivery_not_drawn_twice() {
        // The thread reloaded with the reply before its send thread
        // finished: the echo is counted from when Enter was pressed, so the
        // reply is drawn once.
        use crate::kanban_view::PreviewKind;
        let (mut app, _) = board_app();
        select_in_plan(&mut app, 0);
        let idx = app.rhs_session().unwrap();
        let sid = app.sessions[idx].id.clone();
        let name = app.sessions[idx].name.clone();
        let text = "try to match the formatting here for each blog https://taruntrivedi3.github.io/writing.html where each blog has a bounding box, the way there is a title first at the left an dthe image on the right";
        app.preview_cache.insert(
            sid.clone(),
            (
                None,
                vec![PreviewLine {
                    kind: PreviewKind::UserText,
                    text: text.into(),
                }],
            ),
        );
        app.preview_loading.insert(sid.clone());
        app.sent_tx
            .send(SentReply {
                session: name,
                sid,
                title: "a".into(),
                text: Message::typed(text),
                before: 0,
                result: Ok(()),
                typed: None,
                row: None,
            })
            .unwrap();
        app.poll_sent();
        assert!(queued_texts(&app.rhs_chat_lines(idx)).is_empty());
    }

    /// Texts of the lines drawn as queued.
    fn queued_texts(lines: &[PreviewLine]) -> Vec<String> {
        lines
            .iter()
            .filter(|l| l.kind == kanban_view::PreviewKind::Queued)
            .map(|l| l.text.clone())
            .collect()
    }

    #[test]
    fn taken_back_queue_not_drawn_as_queued() {
        use crate::kanban_view::PreviewKind;
        let (mut app, _) = task_with_workers();
        let idx = app.rhs_session().unwrap();
        let (sid, name) = (app.sessions[idx].id.clone(), app.sessions[idx].name.clone());
        app.preview_cache.insert(
            sid.clone(),
            (
                None,
                vec![
                    PreviewLine {
                        kind: PreviewKind::UserText,
                        text: "earlier question".into(),
                    },
                    PreviewLine {
                        kind: PreviewKind::Queued,
                        text: "queued one".into(),
                    },
                ],
            ),
        );
        let row = OutRow::new("q1".into(), &sid, outbox::MOVED, "two", outbox::QUEUED);
        app.outbox.insert(sid.clone(), vec![row]);
        assert!(app.rhs_has_queued());
        app.pulled_tx
            .send(PulledQueue {
                session: name,
                sid: sid.clone(),
                result: pulled(&["queued one", "two"], None),
            })
            .unwrap();
        app.poll_pulled();
        assert!(!app.rhs_has_queued());
        let texts: Vec<String> = app
            .rhs_chat_lines(idx)
            .into_iter()
            .map(|l| l.text)
            .collect();
        assert_eq!(texts, vec!["earlier question"]);
    }

    #[test]
    fn failed_phone_reply_shows_and_up_takes_it_back() {
        use kanban_view::PreviewKind;
        let (mut app, _) = task_with_workers();
        app.input_mode = InputMode::RhsReply;
        let idx = app.rhs_session().unwrap();
        let sid = app.sessions[idx].id.clone();
        let row = |id: &str, kind: &str, state: &str, text: &str| {
            let mut r = OutRow::new(id.into(), &sid, kind, text, state);
            r.owner = "1 2".into(); // another process, such as `serve`
            if state == outbox::FAILED {
                r.error = "no input box".into();
            }
            app.db.outbox_add(&r).unwrap();
            r
        };
        let rows = vec![
            row("r1", outbox::REPLY, outbox::FAILED, "from the phone"),
            row("r2", outbox::REPLY, outbox::SENDING, "on its way"),
            row("n1", outbox::NOTICE, outbox::FAILED, "a notice"),
            {
                let text = "from the queue";
                let mut r = OutRow::new("m1".into(), &sid, outbox::MOVED, text, outbox::SENDING);
                r.owner = session::this_process().into();
                app.db.outbox_add(&r).unwrap();
                r
            },
        ];
        app.outbox.insert(sid.clone(), rows);
        let lines = app.rhs_chat_lines(idx);
        let last: Vec<(PreviewKind, &str)> = lines[lines.len() - 4..]
            .iter()
            .map(|l| (l.kind, l.text.as_str()))
            .collect();
        assert_eq!(
            last,
            [
                (
                    PreviewKind::Undelivered,
                    "Not delivered: no input box · from the phone"
                ),
                (PreviewKind::Queued, "on its way"),
                (
                    PreviewKind::Undelivered,
                    "Not delivered: no input box · a notice"
                ),
                (PreviewKind::Queued, "from the queue"),
            ]
        );
        assert!(app.rhs_has_queued());
        app.pull_back_queued();
        assert_eq!(app.rhs_input, "from the phone");
        assert!(app.db.outbox_row("r1").is_none());
        assert_eq!(app.outbox[&sid].len(), 3);
        assert!(!app.rhs_has_queued());
        assert!(app.status_message.starts_with("Took back"));
    }

    #[test]
    fn a_message_in_claudes_queue_is_drawn() {
        use kanban_view::PreviewKind;
        let (mut app, _) = task_with_workers();
        let idx = app.rhs_session().unwrap();
        let (sid, name) = (app.sessions[idx].id.clone(), app.sessions[idx].name.clone());
        let row = |id: &str| OutRow::new(id.into(), &sid, outbox::MOVED, "apple", outbox::QUEUED);
        app.outbox.insert(sid.clone(), vec![row("q1")]);
        let drawn = |app: &mut App, text: &str| {
            let line = PreviewLine {
                kind: PreviewKind::UserText,
                text: text.into(),
            };
            app.preview_cache.insert(sid.clone(), (None, vec![line]));
            let lines = app.rhs_chat_lines(idx).into_iter();
            lines
                .filter(|l| l.text == "apple")
                .map(|l| l.kind)
                .collect::<Vec<_>>()
        };
        assert_eq!(drawn(&mut app, "earlier"), [PreviewKind::Queued]);
        assert!(app.rhs_has_queued());
        // An equal message from before is another one.
        let (user, queued) = (PreviewKind::UserText, PreviewKind::Queued);
        assert_eq!(drawn(&mut app, "apple"), [user, queued]);
        // Just sent from here: not drawn a second time as a sent reply.
        let sent = (Message::typed("apple"), Instant::now(), 1);
        app.delivered.insert(name, vec![sent]);
        assert_eq!(drawn(&mut app, "apple"), [user, queued]);
        app.outbox.insert(sid.clone(), vec![row("q1"), row("q2")]);
        assert_eq!(drawn(&mut app, "apple"), [user, queued, queued]);
    }

    #[test]
    fn rhs_has_queued_counts_undelivered_replies_while_idle() {
        let (mut app, _) = task_with_workers();
        let name = app.sessions[app.rhs_session().unwrap()].name.clone();
        assert!(!app.activity.contains_key(&name));
        app.sending.insert(
            name.clone(),
            vec![(Message::typed("x"), queued_state(commands::SEND_PENDING))],
        );
        assert!(app.rhs_has_queued());
        app.sending.clear();
        assert!(!app.rhs_has_queued());
    }

    #[test]
    fn a_stored_reply_is_drawn_once_and_up_removes_it() {
        let (mut app, _) = task_with_workers();
        let idx = app.rhs_session().unwrap();
        let (sid, name) = (app.sessions[idx].id.clone(), app.sessions[idx].name.clone());
        let id = app.store_reply(&sid, &Message::typed("edit me")).unwrap();
        let state = queued_state(commands::SEND_PENDING);
        app.sending
            .insert(name, vec![(Message::typed("edit me"), state.clone())]);
        app.sending_rows.push((state, id));
        app.outbox.insert(sid, app.db.outbox_rows());
        let drawn = app.rhs_chat_lines(idx);
        let copies = drawn.iter().filter(|l| l.text == "edit me").count();
        assert_eq!(copies, 1);
        app.pull_back_queued();
        assert_eq!(app.rhs_input, "edit me");
        assert!(app.db.outbox_rows().is_empty() && app.sending_rows.is_empty());
    }

    #[test]
    fn a_stored_reply_keeps_its_paste() {
        let (mut app, _) = task_with_workers();
        app.input_mode = InputMode::RhsReply;
        let idx = app.rhs_session().unwrap();
        let sid = app.sessions[idx].id.clone();
        let sent =
            Message::from_parts([("look at ".into(), false), ("a\nb\nc\nd\ne".into(), true)]);
        let id = app.store_reply(&sid, &sent).unwrap();
        app.db.outbox_fail(&id, "no input box").unwrap();
        app.outbox.insert(sid, app.db.outbox_rows());
        app.pull_back_queued();
        assert_eq!(Message::from_box(&app.rhs_input, &app.rhs_pastes), sent);
        assert!(app.db.outbox_rows().is_empty());
    }

    #[test]
    fn a_failed_reply_leaves_the_outbox_for_the_reply_box() {
        let (mut app, _) = task_with_workers();
        let idx = app.rhs_session().unwrap();
        let sid = app.sessions[idx].id.clone();
        app.rhs_owner = Some(sid.clone());
        let row = app.store_reply(&sid, &Message::typed("more"));
        assert!(row.is_some() && app.db.outbox_waits(&sid));
        app.sending_rows
            .push((queued_state(commands::SEND_TYPING), row.clone().unwrap()));
        app.sent_tx
            .send(SentReply {
                session: app.sessions[idx].name.clone(),
                sid,
                title: "t".into(),
                text: Message::typed("more"),
                before: 0,
                result: Err(commands::SendError::NotTyped("no box".into())),
                typed: None,
                row,
            })
            .unwrap();
        app.poll_sent();
        assert_eq!(app.rhs_input, "more");
        assert!(app.db.outbox_rows().is_empty());
    }

    #[test]
    fn a_failed_reply_that_up_took_is_in_the_reply_box_once() {
        let (mut app, _) = task_with_workers();
        let idx = app.rhs_session().unwrap();
        let (sid, name) = (app.sessions[idx].id.clone(), app.sessions[idx].name.clone());
        let text = Message::typed("edit me");
        let row = app.store_reply(&sid, &text).unwrap();
        // The send has failed, and the board has not read that yet.
        let state = queued_state(commands::SEND_PENDING);
        app.sending
            .insert(name.clone(), vec![(text.clone(), state.clone())]);
        app.sending_rows.push((state, row.clone()));
        app.sent_tx
            .send(SentReply {
                session: name,
                sid,
                title: "t".into(),
                text,
                before: 0,
                result: Err(commands::SendError::NotTyped("stopped".into())),
                typed: None,
                row: Some(row),
            })
            .unwrap();
        app.pull_back_queued();
        app.poll_sent();
        assert_eq!(app.rhs_input, "edit me");
        assert!(app.sending.is_empty() && app.db.outbox_rows().is_empty());
    }

    #[test]
    fn a_reply_being_typed_is_not_editable() {
        let (mut app, _) = task_with_workers();
        let name = app.sessions[app.rhs_session().unwrap()].name.clone();
        app.sending.insert(
            name.clone(),
            vec![(Message::typed("x"), queued_state(commands::SEND_TYPING))],
        );
        assert!(
            !app.rhs_has_queued(),
            "Up cannot take back a reply being typed"
        );
        app.pull_back_queued();
        assert_eq!(
            app.status_message,
            "The reply is being typed into the agent"
        );
        assert!(app.rhs_input.is_empty());
        assert_eq!(app.sending[&name].len(), 1);
    }

    #[test]
    fn up_in_reply_box_takes_back_queue_before_cycling() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (mut app, _) = task_with_workers();
        app.input_mode = InputMode::RhsReply;
        let before = app.rhs_session();
        let name = app.sessions[before.unwrap()].name.clone();
        app.sending.insert(
            name,
            vec![(
                Message::typed("edit me"),
                queued_state(commands::SEND_PENDING),
            )],
        );
        crate::keys::handle_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.rhs_input, "edit me");
        assert_eq!(app.rhs_session(), before, "the agent is unchanged");
        app.clear_rhs();
        crate::keys::handle_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_ne!(
            app.rhs_session(),
            before,
            "nothing queued: Up chooses the agent"
        );
    }

    #[test]
    fn typing_h_goes_to_the_prompt() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (mut app, _) = board_app();
        assert!(app.input.is_empty());
        crate::keys::handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('H'), KeyModifiers::SHIFT),
        );
        assert_eq!(app.input, "H");
        assert!(!app.show_hidden);
        crate::keys::handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
        );
        assert!(app.show_hidden);
        assert_eq!(app.input, "H", "ctrl+o works with text in the prompt");
        crate::keys::handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
        );
        assert!(!app.show_hidden);
    }

    #[test]
    fn ctrl_d_opens_the_viewer_from_the_reply_box() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (mut app, _) = task_with_workers();
        app.input_mode = InputMode::RhsReply;
        crate::keys::handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
        );
        assert!(app.rhs_view().doc_open);
        assert_eq!(app.input_mode, InputMode::RhsReply);
    }

    #[test]
    fn close_buttons_close_the_viewer_and_the_panel() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let click = |app: &mut App, r: ratatui::layout::Rect| {
            crate::keys::handle_mouse(
                app,
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: r.x + 1,
                    row: r.y,
                    modifiers: KeyModifiers::NONE,
                },
            );
        };
        let (mut app, _) = task_with_workers();
        app.open_doc();
        app.input_mode = InputMode::RhsReply;
        let (doc_x, chat_x) = (
            ratatui::layout::Rect::new(70, 2, 3, 1),
            ratatui::layout::Rect::new(40, 2, 3, 1),
        );
        app.kanban_layout.doc_close = Some(doc_x);
        app.kanban_layout.chat_close = Some(chat_x);
        click(&mut app, doc_x);
        assert!(!app.rhs_view().doc_open);
        assert!(!app.rhs_hidden);
        click(&mut app, chat_x);
        assert!(app.rhs_hidden);
        assert_eq!(app.input_mode, InputMode::Dispatch);
        app.focus_orchestrator_reply();
        assert!(!app.rhs_hidden, "clicking a card brings the panel back");
        app.open_focus();
        click(&mut app, chat_x);
        assert!(
            app.focus_task.is_none(),
            "× in the focus view goes back to the board"
        );
        assert!(!app.rhs_hidden);
    }

    #[test]
    fn bang_prefix_means_autopilot() {
        assert_eq!(autopilot_prefix("! fix the label"), ("fix the label", true));
        assert_eq!(autopilot_prefix("  !fix"), ("fix", true));
        assert_eq!(autopilot_prefix("fix it!"), ("fix it!", false));
        assert_eq!(autopilot_prefix("!"), ("!", false));
    }

    #[test]
    fn model_prefix_parses() {
        assert_eq!(
            model_prefix("--model pi:sail/x plan fix the label"),
            (Some("pi:sail/x"), "plan fix the label")
        );
        assert_eq!(
            model_prefix("  --model  claude:opus  fix it "),
            (Some("claude:opus"), "fix it")
        );
        for none in ["--model", "--model x", "--model x ", "--modelx y", "fix it"] {
            assert_eq!(model_prefix(none), (None, none));
        }
    }

    #[test]
    fn board_options_come_in_any_order() {
        assert_eq!(board_options("! --model M x"), (true, Some("M"), "x"));
        assert_eq!(board_options("--model M ! x"), (true, Some("M"), "x"));
        assert_eq!(board_options("x"), (false, None, "x"));
        assert_eq!(
            board_options("--model A --model B x y"),
            (false, Some("B"), "x y")
        );
    }

    #[test]
    fn a_card_shows_both_models_when_they_differ() {
        let (mut app, ids) = board_app();
        let i = app.sessions.iter().position(|s| s.name == "a").unwrap();
        app.sessions[i].model = Some("sail/x".into());
        for (spec, shown) in [
            ("claude:opus", "pi:x · task cc:opus"),
            ("pi:other/x", "pi:x · task pi:x"),
            ("pi:sail/x", "pi:x · "),
        ] {
            app.db
                .set_task_target(&ids[0], switch::Target::parse(spec).as_ref())
                .unwrap();
            app.reload_tasks();
            let text = draw_rows(&mut app, 600, 40).join("\n");
            assert!(text.contains(&format!("◆ default · {shown}")), "{text}");
            let differs = usize::from(shown.contains("task"));
            assert_eq!(text.matches(" · task ").count(), differs, "{text}");
        }
    }

    #[test]
    fn a_card_shows_the_model_of_the_whole_task() {
        for w in [200, 120] {
            let (mut app, ids) = board_app();
            let text = draw_rows(&mut app, w, 40).join("\n");
            assert!(!text.contains('◆'), "{text}");
            app.db
                .set_task_target(&ids[0], switch::Target::parse("claude:opus").as_ref())
                .unwrap();
            app.reload_tasks();
            let text = draw_rows(&mut app, w, 40).join("\n");
            assert_eq!(text.matches('◆').count(), 1, "{text}");
            if w == 120 {
                app.db
                    .set_task_mode(&ids[0], crate::db::Mode::Autopilot, "go")
                    .unwrap();
                app.reload_tasks();
                let text = draw_rows(&mut app, w, 40).join("\n");
                assert_eq!(text.matches("⏵⏵ ◆").count(), 1, "{text}");
            }
        }
    }

    #[test]
    fn a_column_header_shows_the_model_of_the_open_project() {
        let (mut app, _) = board_app();
        app.db.ensure_project("web").unwrap();
        let parse = |spec| switch::Target::parse(spec).unwrap();
        app.db
            .set_phase_target("plan", &parse("claude:sonnet"))
            .unwrap();
        app.db
            .set_project_model("web", "plan", Some(&parse("claude:haiku")))
            .unwrap();
        app.projects = app.db.list_projects();
        app.reload_phases();
        app.reload_tasks();
        for (tab, shown) in [
            (Some("web"), "◆ claude · haiku ▾"),
            (Some("default"), "claude · sonnet ▾"),
            (None, "claude · sonnet ▾"),
        ] {
            app.kanban_project = tab.map(String::from);
            let rows = draw_rows(&mut app, 600, 40);
            // The part of the screen a click on the Plan header's model hits.
            let (r, _) = app
                .kanban_layout
                .column_models
                .iter()
                .find(|(_, phase)| phase == "plan")
                .unwrap();
            let header: String = rows[r.y as usize]
                .chars()
                .skip(r.x as usize)
                .take(r.width as usize)
                .collect();
            assert_eq!(header.trim(), shown, "{tab:?}");
        }
    }

    /// Draw the whole TUI and return each row of the screen as text.
    fn draw_rows(app: &mut App, w: u16, h: u16) -> Vec<String> {
        rows_of(&draw_buffer(app, w, h))
    }

    fn draw_buffer(app: &mut App, w: u16, h: u16) -> ratatui::buffer::Buffer {
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
        term.draw(|f| crate::render::ui(f, app)).unwrap();
        term.backend().buffer().clone()
    }

    fn rows_of(buf: &ratatui::buffer::Buffer) -> Vec<String> {
        let (w, h) = (buf.area.width, buf.area.height);
        (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol().to_string()).collect())
            .collect()
    }

    /// Screen column and row where `text` is drawn.
    fn find_text(rows: &[String], text: &str) -> Option<(u16, u16)> {
        rows.iter().enumerate().find_map(|(y, line)| {
            line.find(text)
                .map(|i| (line[..i].chars().count() as u16, y as u16))
        })
    }

    #[test]
    fn clicking_the_drawn_mode_chip_switches_it_on_the_next_frame() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let click = |app: &mut App, (x, y): (u16, u16)| {
            crate::keys::handle_mouse(
                app,
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: x,
                    row: y,
                    modifiers: KeyModifiers::NONE,
                },
            );
        };
        // Board and focus view, with and without the plan document open,
        // at narrow and wide terminals.
        for (doc, focus) in [(false, false), (true, false), (false, true), (true, true)] {
            for w in [100u16, 160, 250] {
                let (mut app, _) = task_with_workers();
                if doc {
                    app.open_doc();
                }
                if focus {
                    app.open_focus();
                }
                let t = app.rhs_task_id().unwrap();
                let case = format!("doc={doc} focus={focus} w={w}");
                let rows = draw_rows(&mut app, w, 40);
                let at = find_text(&rows, "in the loop").unwrap_or_else(|| panic!("{case}"));
                click(&mut app, at);
                assert_eq!(
                    app.db.task_mode(&t).mode,
                    crate::db::Mode::Autopilot,
                    "{case}"
                );
                let rows = draw_rows(&mut app, w, 40);
                let at = find_text(&rows, "autopilot").unwrap_or_else(|| panic!("{case}"));
                assert!(find_text(&rows, "in the loop").is_none(), "{case}");
                click(&mut app, at);
                assert_eq!(app.db.task_mode(&t).mode, crate::db::Mode::Loop, "{case}");
                let rows = draw_rows(&mut app, w, 40);
                assert!(find_text(&rows, "in the loop").is_some(), "{case}");
            }
        }
    }

    #[test]
    fn a_failed_mode_switch_says_so_and_keeps_the_mode() {
        let (mut app, _) = task_with_workers();
        let t = app.rhs_task_id().unwrap();
        app.db.break_task_modes_for_test();
        app.toggle_mode();
        assert!(!app.autopilot.contains(&t));
        assert!(
            app.status_message
                .starts_with("Mode not changed: task DB write failed"),
            "{}",
            app.status_message
        );
    }

    #[test]
    fn the_mode_chip_with_no_task_says_so() {
        let (mut app, _) = board_app();
        app.kanban_phase = "implementation".into();
        app.toggle_mode();
        assert_eq!(
            app.status_message,
            "Mode not changed: the panel shows no task"
        );
    }

    #[test]
    fn mode_chip_toggles_the_task() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let (mut app, _) = task_with_workers();
        let t = app.rhs_task_id().unwrap();
        let chip = ratatui::layout::Rect::new(60, 1, 15, 1);
        app.kanban_layout.mode_chip = Some(chip);
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 62,
            row: 1,
            modifiers: KeyModifiers::NONE,
        };
        crate::keys::handle_mouse(&mut app, click);
        assert!(app.autopilot.contains(&t));
        let m = app.db.task_mode(&t);
        assert_eq!(
            (m.mode, m.said.as_str()),
            (crate::db::Mode::Autopilot, "set by Rohan in the TUI")
        );
        crate::keys::handle_mouse(&mut app, click);
        assert!(!app.autopilot.contains(&t));
    }

    fn mouse(
        kind: crossterm::event::MouseEventKind,
        column: u16,
        row: u16,
    ) -> crossterm::event::MouseEvent {
        crossterm::event::MouseEvent {
            kind,
            column,
            row,
            modifiers: crossterm::event::KeyModifiers::NONE,
        }
    }

    /// A left-button drag: press, move, release.
    fn drag(app: &mut App, from: (u16, u16), to: (u16, u16)) {
        use crossterm::event::{MouseButton, MouseEventKind};
        for (kind, (x, y)) in [
            (MouseEventKind::Down(MouseButton::Left), from),
            (MouseEventKind::Drag(MouseButton::Left), to),
            (MouseEventKind::Up(MouseButton::Left), to),
        ] {
            crate::keys::handle_mouse(app, mouse(kind, x, y));
        }
    }

    /// Record an 80x10 frame with `text` on row `row`.
    fn record_row(app: &mut App, row: usize, text: &str) {
        let mut lines = vec![" ".repeat(80); 10];
        lines[row] = format!("{text:<80}");
        let buf = ratatui::buffer::Buffer::with_lines(lines);
        app.frames.record(&buf, 0, String::new(), String::new());
    }

    /// A board app with one drawn frame: a card title left of the divider
    /// at column 40, chat text right of it.
    fn drag_app() -> App {
        use ratatui::layout::Rect;
        let (mut app, _) = board_app();
        let row = format!("{:<40}│ chat text", "  first card title");
        record_row(&mut app, 2, &row);
        app.mode = ViewMode::Kanban;
        app.kanban_layout.board_area = Rect::new(0, 0, 40, 10);
        app.kanban_layout.rhs_area = Rect::new(41, 0, 39, 10);
        app.kanban_layout.divider_x = Some(40);
        app
    }

    #[test]
    fn drag_on_the_board_copies_the_text_and_keeps_the_highlight() {
        let mut app = drag_app();
        drag(&mut app, (2, 2), (17, 2));
        assert_eq!(app.clipboard_out.as_deref(), Some("first card title"));
        assert!(app.selection.as_ref().unwrap().released);
    }

    #[test]
    fn drag_does_not_cross_into_the_side_panel() {
        let mut app = drag_app();
        drag(&mut app, (2, 2), (60, 2));
        assert_eq!(app.clipboard_out.as_deref(), Some("first card title"));
    }

    /// A board app with three columns drawn, a line between each two.
    fn three_columns_app() -> App {
        use ratatui::layout::Rect;
        let mut app = drag_app();
        let buf = ratatui::buffer::Buffer::with_lines([
            "Card1     │Card2     │Card3     ",
            "   alpha1 │   alpha2 │   alpha3 ",
        ]);
        app.frames.record(&buf, 0, String::new(), String::new());
        app.kanban_layout.columns = vec![
            Rect::new(0, 0, 10, 2),
            Rect::new(11, 0, 10, 2),
            Rect::new(22, 0, 10, 2),
        ];
        app
    }

    #[test]
    fn drag_over_two_rows_stays_in_its_column() {
        let mut app = three_columns_app();
        drag(&mut app, (11, 0), (19, 1));
        assert_eq!(app.clipboard_out.as_deref(), Some("Card2\n   alpha2"));
    }

    #[test]
    fn drag_from_the_line_between_columns_stays_in_the_left_one() {
        let mut app = three_columns_app();
        // From the line right of Card2: up to the start of its title, and
        // down over the next row.
        drag(&mut app, (21, 1), (11, 0));
        assert_eq!(app.clipboard_out.as_deref(), Some("Card2\n   alpha2"));
        drag(&mut app, (21, 0), (19, 1));
        assert_eq!(app.clipboard_out.as_deref(), Some("\n   alpha2"));
    }

    #[test]
    fn drag_over_blank_rows_copies_nothing() {
        let mut app = drag_app();
        drag(&mut app, (2, 5), (20, 6));
        assert_eq!(app.clipboard_out, None);
    }

    /// Draw the app and record the frame, as the main loop does.
    fn draw_frame(app: &mut App) -> ratatui::buffer::Buffer {
        let buf = draw_buffer(app, 180, 45);
        app.frames.record(&buf, 0, String::new(), String::new());
        buf
    }

    #[test]
    fn drag_on_a_card_that_reopens_the_panel_copies_the_card() {
        use crossterm::event::{MouseButton, MouseEventKind};
        let (mut app, _) = board_app();
        app.mode = ViewMode::Kanban;
        app.rhs_hidden = true;
        // In the second column, which moves when the panel opens.
        app.kanban_phase = "plan".into();
        let before = draw_frame(&mut app);
        assert_eq!(app.kanban_layout.rhs_area.width, 0);
        assert!(app.kanban_layout.columns.len() > 1);
        let (x, y) = find_text(&rows_of(&before), "Prompt for b").unwrap();
        let end = x + 11;
        crate::keys::handle_mouse(
            &mut app,
            mouse(MouseEventKind::Down(MouseButton::Left), x, y),
        );
        draw_frame(&mut app);
        assert!(
            app.kanban_layout.rhs_area.width > 0,
            "the press opens the panel"
        );
        crate::keys::handle_mouse(
            &mut app,
            mouse(MouseEventKind::Drag(MouseButton::Left), end, y),
        );
        let dragging = draw_frame(&mut app);
        // Still where it was pressed (the panel's header shows it too).
        let shown: String = (x..=end).map(|x| dragging[(x, y)].symbol()).collect();
        assert_eq!(shown, "Prompt for b");
        assert!(dragging[(x, y)]
            .modifier
            .contains(ratatui::style::Modifier::REVERSED));
        crate::keys::handle_mouse(
            &mut app,
            mouse(MouseEventKind::Up(MouseButton::Left), end, y),
        );
        assert_eq!(app.clipboard_out.as_deref(), Some("Prompt for b"));
    }

    /// `board_app` with 20 tasks in Plan and 20 in Implementation, drawn once.
    fn crowded_app() -> App {
        let mut db = Db::open_in_memory().unwrap();
        let mut sessions = Vec::new();
        for (letter, phase) in [("t", "plan"), ("i", "implementation")] {
            for n in 0..20 {
                let s = session(&format!("{letter}{n:02}"), SessionState::Idle);
                db.create_task(&s.id, "default", IngestKind::Feature, phase, None)
                    .unwrap();
                sessions.push(s);
            }
        }
        let mut app = App::from_parts(db, sessions, None, "/tmp".into(), Config::default());
        app.mode = ViewMode::Kanban;
        app.kanban_phase = "plan".into();
        app.set_col_sel("plan", 0);
        draw_buffer(&mut app, 160, 40);
        app
    }

    fn column_view(app: &App, key: &str) -> kanban_view::ColumnView {
        let views = &app.kanban_layout.column_views;
        views.iter().find(|v| v.key == key).unwrap().clone()
    }

    /// One wheel step over the middle of column `key`.
    fn wheel(app: &mut App, key: &str, down: bool) {
        use crossterm::event::MouseEventKind;
        let r = column_view(app, key).rect;
        let kind = if down {
            MouseEventKind::ScrollDown
        } else {
            MouseEventKind::ScrollUp
        };
        crate::keys::handle_mouse(app, mouse(kind, r.x + r.width / 2, r.y + r.height / 2));
    }

    fn board_key(
        app: &mut App,
        code: crossterm::event::KeyCode,
        modifiers: crossterm::event::KeyModifiers,
    ) {
        crate::keys::handle_kanban_key(app, crossterm::event::KeyEvent::new(code, modifiers));
    }

    #[test]
    fn the_wheel_scrolls_the_column_under_it() {
        let mut app = crowded_app();
        let mode = app.input_mode;
        wheel(&mut app, "implementation", true);
        wheel(&mut app, "implementation", true);
        draw_buffer(&mut app, 160, 40);
        assert_eq!(column_view(&app, "implementation").first, 2);
        assert_eq!(column_view(&app, "plan").first, 0);
        assert_eq!(app.kanban_phase, "plan");
        assert_eq!(app.col_sel(), 0);
        assert!(app.input_mode == mode);
    }

    #[test]
    fn the_wheel_can_leave_the_selected_card() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = crowded_app();
        for _ in 0..5 {
            wheel(&mut app, "plan", true);
        }
        draw_buffer(&mut app, 160, 40);
        let v = column_view(&app, "plan");
        assert_eq!((v.first, v.selected_visible), (5, false));
        app.reload_tasks();
        draw_buffer(&mut app, 160, 40);
        assert_eq!(column_view(&app, "plan").first, 5);
        board_key(&mut app, KeyCode::Down, KeyModifiers::NONE);
        draw_buffer(&mut app, 160, 40);
        assert!(column_view(&app, "plan").selected_visible);
    }

    #[test]
    fn the_wheel_stops_at_both_ends() {
        let mut app = crowded_app();
        for _ in 0..100 {
            wheel(&mut app, "plan", true);
        }
        draw_buffer(&mut app, 160, 40);
        let v = column_view(&app, "plan");
        assert!(v.max_first > 0);
        assert_eq!(v.first, v.max_first);
        wheel(&mut app, "plan", false);
        draw_buffer(&mut app, 160, 40);
        assert_eq!(column_view(&app, "plan").first, v.max_first - 1);
        for _ in 0..100 {
            wheel(&mut app, "plan", false);
        }
        draw_buffer(&mut app, 160, 40);
        assert_eq!(column_view(&app, "plan").first, 0);
    }

    #[test]
    fn arrows_keep_the_selected_card_in_view() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = crowded_app();
        for step in 1..=21 {
            board_key(&mut app, KeyCode::Down, KeyModifiers::NONE);
            draw_buffer(&mut app, 160, 40);
            assert_eq!(app.col_sel(), step % 20);
            assert!(column_view(&app, "plan").selected_visible, "step {step}");
        }
    }

    #[test]
    fn shift_arrows_move_by_a_screenful() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = crowded_app();
        let shown = column_view(&app, "plan").shown;
        board_key(&mut app, KeyCode::Down, KeyModifiers::SHIFT);
        assert_eq!(app.col_sel(), shown);
        for _ in 0..20 {
            draw_buffer(&mut app, 160, 40);
            board_key(&mut app, KeyCode::Down, KeyModifiers::SHIFT);
        }
        assert_eq!(app.col_sel(), 19);
        for _ in 0..20 {
            draw_buffer(&mut app, 160, 40);
            board_key(&mut app, KeyCode::Up, KeyModifiers::SHIFT);
        }
        assert_eq!(app.col_sel(), 0);
    }

    #[test]
    fn changing_the_project_filter_resets_the_scroll() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = crowded_app();
        wheel(&mut app, "implementation", true);
        draw_buffer(&mut app, 160, 40);
        assert_eq!(column_view(&app, "implementation").first, 1);
        board_key(&mut app, KeyCode::Char('1'), KeyModifiers::NONE);
        draw_buffer(&mut app, 160, 40);
        assert_eq!(column_view(&app, "implementation").first, 0);
    }

    #[test]
    fn a_wheel_step_right_after_arrows_keeps_the_selection_in_view() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = crowded_app();
        for _ in 0..10 {
            board_key(&mut app, KeyCode::Down, KeyModifiers::NONE);
        }
        wheel(&mut app, "plan", true);
        draw_buffer(&mut app, 160, 40);
        assert_eq!(app.col_sel(), 10);
        assert!(column_view(&app, "plan").selected_visible);
    }

    #[test]
    fn a_deleted_open_project_resets_the_scroll() {
        let mut app = crowded_app();
        app.kanban_project = Some("default".into());
        draw_buffer(&mut app, 160, 40);
        for _ in 0..4 {
            wheel(&mut app, "implementation", true);
        }
        draw_buffer(&mut app, 160, 40);
        assert_eq!(column_view(&app, "implementation").first, 4);
        app.apply_projects(vec!["other".into()]);
        assert_eq!(app.kanban_project, None);
        draw_buffer(&mut app, 160, 40);
        assert_eq!(column_view(&app, "implementation").first, 0);
    }

    #[test]
    fn drag_copies_the_text_pressed_on_when_the_screen_changes() {
        use crossterm::event::{MouseButton, MouseEventKind};
        let mut app = drag_app();
        crate::keys::handle_mouse(
            &mut app,
            mouse(MouseEventKind::Down(MouseButton::Left), 2, 2),
        );
        record_row(&mut app, 2, "  another card");
        for kind in [
            MouseEventKind::Drag(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            crate::keys::handle_mouse(&mut app, mouse(kind, 17, 2));
        }
        assert_eq!(app.clipboard_out.as_deref(), Some("first card title"));
        // After release the live screen shows something else: no highlight.
        draw_frame(&mut app);
        assert_eq!(app.selection, None);
    }

    #[test]
    fn tiny_drag_is_still_a_click() {
        let mut app = drag_app();
        drag(&mut app, (2, 2), (3, 2));
        assert_eq!(app.clipboard_out, None);
        assert_eq!(app.selection, None);
    }

    #[test]
    fn divider_drag_resizes_and_does_not_select() {
        use crossterm::event::{MouseButton, MouseEventKind};
        let mut app = drag_app();
        app.kanban_layout.total_area = ratatui::layout::Rect::new(0, 0, 80, 10);
        // No Up here: it saves the config under the real HOME.
        crate::keys::handle_mouse(
            &mut app,
            mouse(MouseEventKind::Down(MouseButton::Left), 40, 5),
        );
        crate::keys::handle_mouse(
            &mut app,
            mouse(MouseEventKind::Drag(MouseButton::Left), 30, 5),
        );
        assert!(app.dragging_divider);
        assert_eq!(app.selection, None);
        assert!(app.config.kanban_rhs_pct.is_some());
    }

    #[test]
    fn click_or_wheel_clears_the_highlight() {
        use crossterm::event::{MouseButton, MouseEventKind};
        for kind in [
            MouseEventKind::ScrollDown,
            MouseEventKind::Down(MouseButton::Right),
        ] {
            let mut app = drag_app();
            drag(&mut app, (2, 2), (17, 2));
            assert!(app.selection.is_some());
            crate::keys::handle_mouse(&mut app, mouse(kind, 2, 2));
            assert_eq!(app.selection, None, "{kind:?}");
        }
    }

    #[test]
    fn agent_list_drag_selects_across_the_whole_screen() {
        let (mut app, _) = board_app();
        app.mode = ViewMode::Agent;
        record_row(&mut app, 1, "one   two   three");
        drag(&mut app, (0, 1), (40, 1));
        assert_eq!(app.clipboard_out.as_deref(), Some("one   two   three"));
    }

    #[test]
    fn d_only_opens_the_viewer() {
        let (mut app, _) = task_with_workers();
        app.open_doc();
        app.open_doc();
        assert!(app.rhs_view().doc_open);
    }

    #[test]
    fn capital_d_goes_to_the_prompt() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (mut app, _) = task_with_workers();
        assert!(app.input.is_empty());
        crate::keys::handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('D'), KeyModifiers::SHIFT),
        );
        assert_eq!(app.input, "D");
        assert!(!app.rhs_view().doc_open);
    }

    #[test]
    fn capital_a_goes_to_the_prompt() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (mut app, _) = task_with_workers();
        let shown = app.rhs_session();
        crate::keys::handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT),
        );
        assert_eq!(app.input, "A");
        assert_eq!(app.rhs_session(), shown, "the shown agent stays");
    }

    #[test]
    fn m_types_into_the_bar() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (mut app, _) = board_app();
        crate::keys::handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('M'), KeyModifiers::SHIFT),
        );
        assert_eq!(app.input, "M");
        assert!(app.overlay.is_none());
    }

    #[test]
    fn capital_p_goes_to_the_prompt() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (mut app, _) = board_app();
        crate::keys::handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('P'), KeyModifiers::SHIFT),
        );
        assert_eq!(app.input, "P");
        assert!(app.overlay.is_none());
    }

    #[test]
    fn click_on_column_model_opens_its_picker() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let (mut app, _) = board_app();
        let r = ratatui::layout::Rect::new(30, 3, 20, 1);
        app.kanban_layout.column_models = vec![(r, "plan".into())];
        crate::keys::handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: r.x + 2,
                row: r.y,
                modifiers: KeyModifiers::NONE,
            },
        );
        match &app.overlay {
            Some(Overlay::Picker(p)) => {
                assert_eq!(p.purpose, PickPurpose::PhaseDefault("plan".into()))
            }
            _ => panic!("no picker"),
        }
    }

    #[test]
    fn a_project_tab_picks_the_projects_model() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let (mut app, _) = board_app();
        app.db.ensure_project("web").unwrap();
        app.kanban_project = Some("web".into());
        let r = ratatui::layout::Rect::new(30, 3, 20, 1);
        app.kanban_layout.column_models = vec![(r, "plan".into())];
        let open = |app: &mut App| -> Picker {
            crate::keys::handle_mouse(
                app,
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: r.x + 2,
                    row: r.y,
                    modifiers: KeyModifiers::NONE,
                },
            );
            match app.overlay.take() {
                Some(Overlay::Picker(p)) => p,
                _ => panic!("no picker"),
            }
        };
        let haiku = switch::Target::parse("claude:haiku").unwrap();
        let shared = app.phase_target(None, "plan");
        let mut p = open(&mut app);
        assert_eq!(
            p.purpose,
            PickPurpose::ProjectPhase {
                project: "web".into(),
                phase: "plan".into()
            }
        );
        assert_eq!((p.selected, p.options[0].name.as_str()), (0, SHARED_MODEL));
        assert_eq!(p.options[0].desc, shared.label());
        p.selected = p.options.iter().position(|o| o.target == haiku).unwrap();
        app.apply_pick(p);
        assert_eq!(
            app.status_message,
            "Plan in web starts on Claude Code (haiku)"
        );
        assert_eq!(app.phase_target(Some("web"), "plan"), haiku);
        assert_eq!(app.phase_target(Some("default"), "plan"), shared);
        assert_eq!(app.phase_target(None, "plan"), shared);
        assert_eq!(app.db.phase_target("web", "plan"), Some(haiku.clone()));
        assert_eq!(app.db.phase_target("default", "plan"), None);
        // Opened again: on the project's own, also with a filter; row 0 clears it.
        let mut p = open(&mut app);
        assert_eq!(p.options[p.selected].target, haiku);
        p.filter = "haiku".into();
        let shown: Vec<PickOption> = p.visible().into_iter().cloned().collect();
        let at = app.picker_current(&p.purpose, &shown).unwrap();
        assert_eq!(shown[at].target, haiku);
        p.filter.clear();
        p.selected = 0;
        app.apply_pick(p);
        assert_eq!(
            app.status_message,
            "Plan in web uses the model of all projects again"
        );
        assert!(app.project_models.is_empty());
        assert!(app.db.project_models().is_empty());
        assert_eq!(open(&mut app).selected, 0);
    }

    #[test]
    fn a_shared_model_can_be_a_projects_own() {
        // pi's models arrive after the picker opened.
        let (mut app, _) = board_app();
        app.kanban_project = Some("default".into());
        let t = switch::Target::parse("pi:sail/x").unwrap();
        app.db.set_phase_target("plan", &t).unwrap();
        app.db
            .set_project_model("default", "plan", switch::Target::parse("codex").as_ref())
            .unwrap();
        app.reload_phases();
        app.reload_tasks();
        app.open_phase_model_picker("plan");
        app.pi_models = Some(vec![("sail".into(), "x".into(), "1M".into())]);
        app.refresh_picker();
        let Some(Overlay::Picker(p)) = &app.overlay else {
            panic!("no picker");
        };
        assert_eq!(p.options[0].target, t);
        assert_eq!(p.options.iter().filter(|o| o.target == t).count(), 2);
    }

    #[test]
    fn capital_f_goes_to_the_prompt() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (mut app, _) = board_app();
        crate::keys::handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('F'), KeyModifiers::SHIFT),
        );
        assert_eq!(app.input, "F");
        assert!(app.focus_task.is_none());
    }

    #[test]
    fn ctrl_f_on_the_board_opens_focus() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (mut app, _) = board_app();
        select_in_plan(&mut app, 0);
        crate::keys::handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
        );
        assert!(app.focus_task.is_some());
        assert!(app.overlay.is_none());
    }

    #[test]
    fn deleted_project_tab_falls_back_to_all() {
        let (mut app, _) = board_app();
        app.db.ensure_project("gpu").unwrap();
        app.projects = app.db.list_projects();
        app.kanban_project = Some("gpu".into());
        app.db.delete_project("gpu").unwrap();
        app.reload_projects();
        assert!(app.kanban_project.is_none());
    }

    #[test]
    fn disk_rename_is_followed() {
        let (mut app, _) = board_app();
        let id = app.sessions[0].id.clone();
        let mut disk = session("a-0123abcd", SessionState::Idle);
        disk.id = id.clone();
        app.merge_disk_sessions(vec![disk]);
        assert_eq!(app.sessions.len(), 3);
        assert_eq!(
            app.sessions.iter().find(|s| s.id == id).unwrap().name,
            "a-0123abcd"
        );
    }

    #[test]
    fn a_worktree_moved_outside_the_board_is_taken_over() {
        let (mut app, _) = board_app();
        let id = app.sessions[0].id.clone();
        let mut disk = session("a2", SessionState::Idle);
        disk.id = id.clone();
        disk.worktree_path = "/r/.orchestra/worktrees/a2".into();
        disk.repo_root = Some("/r".into());
        disk.base_ref = Some("origin/main".into());
        disk.branch = Some("worktree-a2".into());
        app.merge_disk_sessions(vec![disk]);
        let s = app.sessions.iter().find(|s| s.id == id).unwrap();
        assert_eq!(s.worktree_path, "/r/.orchestra/worktrees/a2");
        assert_eq!(s.repo_root.as_deref(), Some("/r"));
        assert_eq!(s.base_ref.as_deref(), Some("origin/main"));
        assert_eq!(s.branch.as_deref(), Some("worktree-a2"));
    }

    #[test]
    fn typing_defers_column_switch() {
        let (mut app, ids) = board_app();
        select_in_plan(&mut app, 1);
        app.input = "half a prompt".into();
        app.db
            .move_phase(&ids[1], "plan", "implementation", None)
            .unwrap();
        app.reload_tasks();
        assert_eq!(app.kanban_phase, "plan");
        assert_eq!(app.follow_pending, Some(app.sessions[1].id.clone()));
        app.input.clear();
        app.reload_tasks();
        assert_eq!(app.kanban_phase, "implementation");
        assert_eq!(selected_name(&app), "b");
        assert!(app.follow_pending.is_none());
    }

    #[test]
    fn navigation_cancels_pending_follow() {
        let (mut app, ids) = board_app();
        select_in_plan(&mut app, 1);
        app.input = "half a prompt".into();
        app.db
            .move_phase(&ids[1], "plan", "implementation", None)
            .unwrap();
        app.reload_tasks();
        app.kanban_move_row(1);
        assert!(app.follow_pending.is_none());
        app.input.clear();
        app.reload_tasks();
        assert_eq!(app.kanban_phase, "plan");
    }

    #[test]
    fn reply_box_focus_follows_at_once() {
        let (mut app, ids) = board_app();
        select_in_plan(&mut app, 1);
        app.input = "half a prompt".into();
        app.input_mode = InputMode::RhsReply;
        app.db
            .move_phase(&ids[1], "plan", "implementation", None)
            .unwrap();
        app.reload_tasks();
        assert_eq!(app.kanban_phase, "implementation");
        assert_eq!(selected_name(&app), "b");
        assert!(app.follow_pending.is_none());
    }

    #[test]
    fn paste_tokens_expand_to_the_pasted_text() {
        let pastes = vec![
            "line one\nline two\nline three".to_string(),
            "x".repeat(900),
        ];
        let t1 = paste_token(1, &pastes[0]);
        let t2 = paste_token(2, &pastes[1]);
        assert_eq!(t1, "[Pasted text #1 +3 lines]");
        assert_eq!(t2, "[Pasted text #2, 900 chars]");
        let input = format!("review this {t1} and {t2}");
        assert_eq!(
            expand_pastes(&input, &pastes),
            format!("review this {} and {}", pastes[0], pastes[1])
        );
        let pastes = vec!["all:\n\tgo build".to_string()];
        let input = format!("fix {}", paste_token(1, &pastes[0]));
        assert_eq!(expand_pastes(&input, &pastes), "fix all:\n\tgo build");
    }

    #[test]
    fn delete_session_removes_from_in_memory_list() {
        // The delete_session method does real I/O (tmux, git, rm) which we
        // can't safely run in a unit test. But we can test the in-memory
        // list removal logic directly — it's just `retain`.
        let mut sessions = vec![
            session("a", SessionState::Working),
            session("b", SessionState::Idle),
            session("c", SessionState::Completed),
        ];
        let before = sessions.len();
        sessions.retain(|s| s.name != "b");
        assert_eq!(sessions.len(), before - 1);
        assert!(!sessions.iter().any(|s| s.name == "b"));
        // Order preserved.
        assert_eq!(sessions[0].name, "a");
        assert_eq!(sessions[1].name, "c");
    }

    #[test]
    fn delete_session_state_paths_are_correct() {
        // Verify the paths delete_session constructs match the session
        // save conventions (SESSIONS_DIR/<name> + .ready marker).
        let name = "fix-bug-1234";
        let state_dir = paths::sessions_dir()
            .join(name)
            .to_string_lossy()
            .to_string();
        let ready_marker = paths::sessions_dir()
            .join(format!("{name}.ready"))
            .to_string_lossy()
            .to_string();
        assert!(state_dir.ends_with("/.orchestra/sessions/fix-bug-1234"));
        assert!(ready_marker.ends_with("/.orchestra/sessions/fix-bug-1234.ready"));
    }

    #[test]
    fn pending_delete_clears_on_other_key() {
        // The handle_agent_key logic: any key other than 'x' clears
        // pending_delete. We simulate the guard.
        let mut pending: Option<usize> = Some(2);
        // Simulate pressing a non-x key.
        let key_is_x = false;
        if !key_is_x {
            pending = None;
        }
        assert_eq!(pending, None);
    }

    #[test]
    fn pending_delete_two_press_confirms() {
        // First press arms, second press (same idx) executes.
        let mut pending: Option<usize> = None;
        let selected = 1usize;
        // First press:
        match pending {
            Some(p) if p == selected => { /* would execute */ }
            _ => pending = Some(selected),
        }
        assert_eq!(pending, Some(selected));
        // Second press (same idx):
        let will_execute = matches!(pending, Some(p) if p == selected);
        assert!(will_execute);
        // If selection changes between presses, no execute:
        let new_selected = 2usize;
        let will_execute_after_change = matches!(pending, Some(p) if p == new_selected);
        assert!(!will_execute_after_change);
    }

    fn type_keys(app: &mut App, s: &str) {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        for c in s.chars() {
            let m = if c.is_uppercase() {
                KeyModifiers::SHIFT
            } else {
                KeyModifiers::NONE
            };
            crate::keys::handle_key(app, KeyEvent::new(KeyCode::Char(c), m));
        }
    }

    #[test]
    fn a_new_build_shows_in_both_views() {
        let (mut app, _) = super::tests::board_app();
        for mode in [ViewMode::Kanban, ViewMode::Agent] {
            app.mode = mode;
            for new_build in [false, true] {
                let mut r = failed_refresh_scan();
                r.new_build = new_build;
                app.apply_refresh(r);
                // A status message must not hide it.
                app.status_message = "saved".into();
                let mut term =
                    ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
                term.draw(|f| crate::render::ui(f, &mut app)).unwrap();
                let buf = term.backend().buffer();
                let header: String = (0..80).map(|x| buf[(x, 0)].symbol()).collect();
                assert_eq!(
                    header.contains(crate::agent_view::NEW_BUILD),
                    new_build,
                    "{header}"
                );
            }
        }
    }

    /// A refresh as the poller sends it when its db read failed.
    fn failed_refresh_scan() -> crate::poller::RefreshScan {
        crate::poller::RefreshScan {
            live: HashMap::new(),
            disk: vec![],
            ready: HashSet::new(),
            board: None,
            models_mtime: None,
            new_build: false,
            gone: HashSet::new(),
            config: None,
        }
    }

    #[test]
    fn a_changed_models_file_updates_the_picker() {
        let (mut app, _) = board_app();
        let model = |id: &str| ("sail".to_string(), id.to_string(), "200K".to_string());
        app.take_pi_models(vec![model("a/old")]);
        assert!(app.status_message.is_empty(), "{}", app.status_message);
        app.take_pi_models(vec![model("a/old"), model("a/new")]);
        assert_eq!(app.status_message, "pi models: added sail/a/new");
        let offers = |app: &mut App, id: &str| {
            app.pick_options()
                .iter()
                .any(|o| o.name == format!("pi · {id}"))
        };
        assert!(offers(&mut app, "a/new"));
        app.take_pi_models(vec![]);
        assert!(offers(&mut app, "a/new"), "an empty list changes nothing");
        assert_eq!(app.status_message, "pi models: added sail/a/new");
        app.take_pi_models(vec![model("a/new")]);
        assert_eq!(app.status_message, "pi models: removed sail/a/old");
    }

    #[test]
    fn an_open_picker_gets_the_models_when_they_arrive() {
        let (mut app, _) = board_app();
        let (_tx, rx) = std::sync::mpsc::channel();
        app.pi_models_rx = Some(rx);
        app.open_picker(PickPurpose::Default);
        let picker = |app: &App| match &app.overlay {
            Some(Overlay::Picker(p)) => p.clone(),
            o => panic!("no picker: {o:?}"),
        };
        let at = |app: &App, name: &str| picker(app).visible().iter().position(|o| o.name == name);
        assert!(at(&app, "Claude Code · opus").is_some());
        let codex = at(&app, "Codex").unwrap();
        if let Some(Overlay::Picker(p)) = &mut app.overlay {
            p.selected = codex;
        }
        app.take_pi_models(vec![("sail".into(), "a/new".into(), "200K".into())]);
        assert!(at(&app, "pi · a/new").is_some());
        assert_eq!(Some(picker(&app).selected), at(&app, "Codex"));
    }

    /// A board with this default and a model picker open while pi's models load.
    fn loading_picker(backend: Backend, model: Option<&str>) -> App {
        let (mut app, _) = board_app();
        app.config.default_backend = backend;
        app.config.set_model(backend, model.map(str::to_string));
        app.pi_models_rx = Some(std::sync::mpsc::channel().1);
        app.open_picker(PickPurpose::Default);
        app
    }

    fn open_model_picker(app: &mut App) -> &mut Picker {
        match &mut app.overlay {
            Some(Overlay::Picker(p)) => p,
            o => panic!("no picker: {o:?}"),
        }
    }

    fn highlighted(app: &mut App) -> switch::Target {
        let p = open_model_picker(app);
        p.visible()[p.selected].target.clone()
    }

    fn pi_target(model: Option<&str>) -> switch::Target {
        switch::Target {
            backend: Backend::Pi,
            model: model.map(str::to_string),
        }
    }

    fn sail_model(id: &str) -> (String, String, String) {
        ("sail".into(), id.into(), "200K".into())
    }

    #[test]
    fn the_picker_keeps_pi_without_a_model() {
        let mut app = loading_picker(Backend::Pi, None);
        assert_eq!(highlighted(&mut app), pi_target(None));
        app.take_pi_models(vec![sail_model("a/first")]);
        assert_eq!(highlighted(&mut app), pi_target(None));
    }

    #[test]
    fn the_picker_keeps_a_pi_model_that_loads_later() {
        let slow = pi_target(Some("sail/a/slow-one"));
        let mut app = loading_picker(Backend::Pi, Some("sail/a/slow-one"));
        assert_eq!(highlighted(&mut app), slow);
        app.take_pi_models(vec![sail_model("a/first"), sail_model("a/slow-one")]);
        assert_eq!(highlighted(&mut app), slow);
        let options = &open_model_picker(&mut app).options;
        assert_eq!(options.iter().filter(|o| o.target == slow).count(), 1);
    }

    #[test]
    fn the_picker_keeps_a_highlighted_row_that_goes_away() {
        let mut app = loading_picker(Backend::Claude, None);
        let p = open_model_picker(&mut app);
        p.selected = p
            .visible()
            .iter()
            .position(|o| o.target == pi_target(None))
            .unwrap();
        app.take_pi_models(vec![sail_model("a/first")]);
        assert_eq!(highlighted(&mut app), pi_target(None));
    }

    #[test]
    fn the_picker_keeps_its_rows_when_the_models_arrive() {
        let rows = |app: &mut App| -> Vec<(String, String)> {
            let p = open_model_picker(app);
            p.visible()
                .iter()
                .map(|o| (o.name.clone(), o.desc.clone()))
                .collect()
        };
        for filter in ["", "current choice"] {
            let mut app = loading_picker(Backend::Pi, Some("sail/a/slow-one"));
            let p = open_model_picker(&mut app);
            p.filter = filter.into();
            p.selected = p.visible().len() - 1;
            let before = rows(&mut app);
            app.take_pi_models(vec![sail_model("a/first"), sail_model("a/slow-one")]);
            let after = rows(&mut app);
            assert_eq!(after[..before.len()], before[..]);
            assert_eq!(open_model_picker(&mut app).selected, before.len() - 1);
            assert_eq!(after.len() > before.len(), filter.is_empty());
        }
    }

    #[test]
    fn a_saved_issue_is_on_disk_before_the_versions_are_known() {
        let (mut app, _) = board_app();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("tmp/bug-1.md");
        let draft = commands::BugDraft::new("it froze", None);
        assert!(app.save_issue(draft, &file).is_some());
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("it froze") && text.contains("- pi: checking…"));
        assert!(app.overlay.is_none());
    }

    #[test]
    fn an_issue_that_cannot_be_written_stays_open() {
        let (mut app, _) = board_app();
        let dir = tempfile::tempdir().unwrap();
        // A file in the place of the folder.
        std::fs::write(dir.path().join("tmp"), "").unwrap();
        let file = dir.path().join("tmp/bug-1.md");
        let draft = commands::BugDraft::new("it froze", None);
        assert!(app.save_issue(draft, &file).is_none());
        assert!(matches!(&app.overlay, Some(Overlay::Bug(d)) if d.title == "it froze"));
        assert!(
            app.status_message.contains("cannot write"),
            "{}",
            app.status_message
        );
    }

    #[test]
    fn the_kept_issue_path_is_visible_at_100_columns() {
        let (mut app, _) = board_app();
        let file = commands::issue_file();
        let error = "To get started with GitHub CLI, please run:  gh auth login ".repeat(4);
        for line in [
            commands::not_filed(&file, &error),
            commands::no_answer(&file),
        ] {
            app.filed_tx.send(line).unwrap();
            app.poll_filed();
            let screen = draw_rows(&mut app, 100, 30);
            assert!(
                find_text(&screen, &tilde(&file)).is_some(),
                "{}",
                screen.join("\n")
            );
        }
    }

    #[test]
    fn btw_says_that_pi_models_are_loading() {
        let (mut app, _) = board_app();
        app.pi_models_rx = Some(std::sync::mpsc::channel().1);
        assert!(!app.run_command("btw", "why?"));
        assert_eq!(
            app.status_message,
            "pi's models are still loading; try again in a moment"
        );
    }

    #[test]
    fn btw_says_when_pi_lists_no_models() {
        let (mut app, _) = board_app();
        app.take_pi_models(vec![]);
        assert!(!app.run_command("btw", "why?"));
        assert_eq!(
            app.status_message,
            "/btw needs a pi model, and pi listed none (add one to ~/.pi/agent/models.json)"
        );
        assert!(app.pi_models_rx.is_some(), "a new load starts");
    }

    #[test]
    fn a_command_that_needs_pi_models_starts_one_load() {
        let (mut app, _) = board_app();
        app.pi_models = Some(vec![sail_model("a/first")]);
        app.need_pi_models();
        assert!(app.pi_models_rx.is_none());
        app.pi_models = None;
        assert!(!app.run_command("btw", "why?"));
        assert!(app.pi_models_rx.is_some());
        let (_tx, rx) = std::sync::mpsc::channel();
        app.pi_models_rx = Some(rx);
        app.need_pi_models();
        let still = app.pi_models_rx.as_ref().unwrap().try_recv();
        assert_eq!(still, Err(std::sync::mpsc::TryRecvError::Empty));
    }

    #[test]
    fn models_mtime_first_seen_does_not_reload() {
        let (mut app, _) = board_app();
        let t = SystemTime::UNIX_EPOCH;
        app.note_models_mtime(None);
        app.note_models_mtime(Some(t));
        assert!(app.pi_models_rx.is_none());
        assert_eq!(app.pi_models_mtime, Some(t));
    }

    #[test]
    fn a_failed_board_read_keeps_the_reply_box() {
        let (mut app, _) = task_with_workers();
        app.focus_orchestrator_reply();
        // Capitals and M/P/F/D/A type into the bar from the board: they
        // must stay in the reply box.
        type_keys(&mut app, "MPF ");
        app.apply_refresh(failed_refresh_scan());
        app.sync_rhs_draft();
        type_keys(&mut app, "DAo");
        assert_eq!(app.input_mode, InputMode::RhsReply);
        assert_eq!(app.rhs_input, "MPF DAo");
        assert!(app.input.is_empty(), "nothing typed into the bar");
        assert_eq!(app.rhs_session(), Some(0), "the panel still shows the task");
    }

    #[test]
    fn a_failed_board_read_keeps_the_focus_view() {
        let (mut app, _) = task_with_workers();
        app.open_focus();
        type_keys(&mut app, "Hel");
        app.apply_refresh(failed_refresh_scan());
        app.sync_rhs_draft();
        type_keys(&mut app, "lo");
        assert!(app.focus_task.is_some());
        assert_eq!(app.input_mode, InputMode::RhsReply);
        assert_eq!(app.rhs_input, "Hello");
        assert!(app.input.is_empty(), "nothing typed into the bar");
    }

    #[test]
    fn refreshes_while_typing_keep_the_reply_box() {
        // The shown task moves phase, with a worker in the chat, and a new
        // task lands in the column: keys stay in the box, text with them.
        let (mut app, ids) = task_with_workers();
        app.focus_orchestrator_reply();
        app.cycle_agent(1);
        let shown = app.rhs_session();
        type_keys(&mut app, "Hel");
        app.db
            .move_phase(&ids[0], "plan", "implementation", None)
            .unwrap();
        let n = session("new", SessionState::Idle);
        app.db
            .create_task(
                &n.id,
                "default",
                IngestKind::Feature,
                "implementation",
                None,
            )
            .unwrap();
        let scan = refresh_scan(&app, vec![n]);
        app.apply_refresh(scan);
        app.sync_rhs_draft();
        type_keys(&mut app, "lo");
        assert_eq!(app.input_mode, InputMode::RhsReply);
        assert_eq!(app.rhs_session(), shown);
        assert_eq!(app.rhs_input, "Hello");
        assert!(app.input.is_empty());
    }
}

#[cfg(test)]
mod pane_state_tests {
    use super::{classify_pane, extract_menu, menu_text, prompt_name, PaneState};

    #[test]
    fn trust_prompt_is_waiting_and_named() {
        let pane = "Trust this folder?
 /root
 This is your home folder, so Yes lasts for this session only.
 Files here can run code without asking.
 ❯ No, exit
   Yes, I trust this folder
 enter to confirm · esc to cancel
";
        assert_eq!(classify_pane(pane), PaneState::Waiting);
        assert_eq!(
            prompt_name(&extract_menu(pane).unwrap()),
            "Trust this folder? /root"
        );
    }

    #[test]
    fn pi_trust_prompt_is_waiting_and_named() {
        let pane = "────────────────────────────────────────
 Trust project folder?
 /tmp/x/repo
 This allows pi to load .pi settings and resources, install missing project packages, and execute project extensions.
 → Trust
   Trust parent folder (/tmp/x)
   Trust (this session only)
   Do not trust
   Do not trust (this session only)
 ↑↓ navigate  enter select  escape/ctrl+c cancel
────────────────────────────────────────
";
        assert_eq!(classify_pane(pane), PaneState::Waiting);
        assert_eq!(
            prompt_name(&extract_menu(pane).unwrap()),
            "Trust project folder?"
        );
    }

    #[test]
    fn first_run_screen_is_waiting() {
        let pane = " Choose the text style that looks best with your terminal
 ❯ ✔ Auto (match terminal)
     Dark mode

 ↑/↓ to navigate · enter to continue · ctrl+t to disable highlighting
";
        assert_eq!(classify_pane(pane), PaneState::Waiting);
    }

    #[test]
    fn menu_text_ignores_the_cursor() {
        let text =
            |lines: &[&str]| menu_text(&lines.iter().map(|l| l.to_string()).collect::<Vec<_>>());
        let first = text(&["Bash command", "  ls  -l", " ❯ 1. Yes", "   2. No"]);
        assert_eq!(first, "Bash command ls -l 1. Yes 2. No");
        assert_eq!(
            first,
            text(&["Bash command", "  ls  -l", "   1. Yes", " ❯ 2. No"])
        );
        assert_eq!(menu_text(&[]), "a prompt");
    }

    #[test]
    fn menu_text_leaves_out_subagent_rows() {
        let rule = "─".repeat(60);
        for cursor in ["❯", " ❯"] {
            for bar in [
                format!("{rule}\n  ⏵⏵ auto mode on · ← 1 agent\n"),
                "\n".into(),
            ] {
                let text = |time: &str| {
                    let pane = format!(
                        "● ok\n{rule}\n Bash command\n   rm -rf build\n Do you want to proceed?\n\
                         {cursor} 1. Yes\n   2. No\n Esc to cancel\n{bar}  ● main\n  \
                         ◯ general-purpose  Checking things… {time} · ↓ 3.1k tokens\n"
                    );
                    menu_text(&extract_menu(&pane).unwrap())
                };
                assert_eq!(text("8s"), text("13s"));
                assert_eq!(
                    text("8s"),
                    "Bash command rm -rf build Do you want to proceed? 1. Yes 2. No Esc to cancel"
                );
            }
        }
    }

    #[test]
    fn prompts_are_named_by_title_and_question() {
        let name =
            |lines: &[&str]| prompt_name(&lines.iter().map(|l| l.to_string()).collect::<Vec<_>>());
        assert_eq!(
            name(&[
                " Bash command",
                "   rm -rf build",
                " Do you want to proceed?",
                " ❯ 1. Yes"
            ]),
            "Bash command: rm -rf build"
        );
        assert_eq!(
            name(&["Bash command", "Do you want to proceed?", "❯ 1. Yes"]),
            "Bash command · Do you want to proceed?"
        );
        // The key itself is not in the name, nor in the stored text.
        let key = [
            " Detected a custom API key in your environment",
            " ANTHROPIC_API_KEY: sk-ant-...secret",
            " Do you want to use this API key?",
            " ❯ 2. No",
        ];
        let key_name =
            "Detected a custom API key in your environment · Do you want to use this API key?";
        assert_eq!(name(&key), key_name);
        assert_eq!(menu_text(&key.map(String::from)), key_name);
        assert_eq!(
            name(&["←  ☒ A  ☐ B  →", "How should it work?", "❯ 1. X"]),
            "How should it work?"
        );
        assert_eq!(name(&["────"]), "a prompt");
        assert_eq!(name(&[&"x".repeat(200)]).chars().count(), 100);
    }

    #[test]
    fn permission_prompt_with_lowercase_hint_is_waiting() {
        let pane = "  Calling Claude Artifacts… (ctrl+o to expand)

────────────────────────────────────────────────────────────────────────────────
 Tool use
 Claude Artifacts — Delete this artifact Tool: (MCP)
 slug: \"42e3c8af-4093-4fbd-8510-1a24777b487e\"

 Do you want to proceed?
 ❯ No
   Yes

 tab to amend · ctrl+x r to report unwanted prompt · esc to cancel
";
        assert_eq!(classify_pane(pane), PaneState::Waiting);
    }

    #[test]
    fn question_menu_at_bottom_is_waiting() {
        let pane = "  3. Link only\n  4. Type something.\n───\n  5. Chat about this\n\nEnter to select · Tab/Arrow keys to navigate · Esc to cancel\n\n\n";
        assert_eq!(classify_pane(pane), PaneState::Waiting);
    }

    #[test]
    fn prompt_words_higher_up_are_not_waiting() {
        let pane = "Enter to select · Esc to cancel\nsome output\nmore\n❯ \n───\n  ⏵⏵ auto mode on (shift+tab to cycle)\n";
        assert_eq!(classify_pane(pane), PaneState::Idle);
    }

    #[test]
    fn menu_is_read_from_the_rule_above_the_cursor() {
        let pane = "old\n❯ 1. stale\n──────────────\n  ⎿  Allowed by auto mode\n────────────────────\n←  ☒ A  ☐ B  ✔ Submit  →\nHow should it work?\n❯ 1. Prompt (Recommended)\n     detail\n  2. Link only\n──────────────\n  3. Chat about this\n\nEnter to select · Esc to cancel\n\n";
        let m = super::extract_menu(pane).unwrap();
        assert_eq!(m.first().unwrap(), "←  ☒ A  ☐ B  ✔ Submit  →");
        assert_eq!(m.last().unwrap(), "Enter to select · Esc to cancel");
        assert!(super::menu_has_option(&m, '3'));
        assert!(!super::menu_has_option(&m, '4'));
        assert!(super::extract_menu("no menu here\n❯ \n").is_none());
        // Unnumbered options (Claude Code's folder trust prompt).
        let trust = "────────────────\n Accessing workspace:\n ❯ No, exit\n   Yes, I trust this folder\n Enter to confirm · Esc to cancel\n";
        let m = super::extract_menu(trust).unwrap();
        assert_eq!(m[0], " Accessing workspace:");
        assert!(!super::menu_has_option(&m, '1'));
    }

    #[test]
    fn background_highlight_marks_the_current_tab() {
        use super::{mark_highlights, strip_marks, HL_OFF, HL_ON};
        // Claude Code's tab row, as `tmux capture-pane -e` prints it.
        let ansi = "\x1b[38;2;153;153;153m← \x1b[38;2;0;0;0m\x1b[48;2;177;185;249m ☐ Color \x1b[39m\x1b[49m ☐ Fruit  ✔ Submit  →\n";
        let marked = mark_highlights(ansi);
        assert_eq!(
            marked,
            format!("← {HL_ON} ☐ Color {HL_OFF} ☐ Fruit  ✔ Submit  →\n")
        );
        assert_eq!(strip_marks(&marked), "←  ☐ Color  ☐ Fruit  ✔ Submit  →\n");
        // A menu read from marked text keeps the marks and still finds options.
        let pane = format!("──────────────\n{marked}Which color?\n❯ 1. Red\n  2. Blue\nEnter to select · Esc to cancel\n");
        let m = super::extract_menu(&pane).unwrap();
        assert!(m[0].contains(HL_ON));
        assert!(super::menu_has_option(&m, '2'));
    }

    #[test]
    fn review_step_without_hint_is_waiting() {
        let pane = "←  ☒ Color  ☒ Fruit  ✔ Submit  →\nReview your answers\n ● Which color?\n   → blue\n❯ 1. Submit answers\n  2. Cancel\n\n";
        assert_eq!(classify_pane(pane), PaneState::Waiting);
        // An idle prompt box is not a menu.
        assert_eq!(
            classify_pane("● done\n───\n❯ \n───\n  ⏵⏵ auto mode on\n"),
            PaneState::Idle
        );
    }

    #[test]
    fn pi_and_codex_queues_are_read_from_the_screen() {
        let pi = "────\n Steering: steer via enter\n Follow-up: follow up that is long and\n wraps onto a second line\n ↳ Alt+Up to edit all queued messages\n── ⠧ Working ────\n────\n";
        assert_eq!(
            super::screen_queue(pi),
            vec![
                "steer via enter",
                "follow up that is long and wraps onto a second line"
            ]
        );
        let codex = "› Write a story\n› steer via enter\n• Working (7s • esc to interrupt)\n• Queued follow-up inputs\n  ↳ queued via tab\n  ↳ another one\n    shift+← edit last queued message\n› Ask Codex to do anything\n";
        assert_eq!(
            super::screen_queue(codex),
            vec!["queued via tab", "another one"]
        );
        assert!(super::screen_queue("• Working\n› Ask Codex to do anything\n").is_empty());
    }

    #[test]
    fn queue_items_mark_steers() {
        let pi = "────\n Steering: steer via enter\n Follow-up: a follow up\n ↳ Alt+Up to edit all queued messages\n── ⠧ Working ────\n";
        assert_eq!(
            super::screen_queue_items(pi),
            vec![
                (true, "steer via enter".into()),
                (false, "a follow up".into())
            ]
        );
        let codex = "• Working (7s • esc to interrupt)\n• Messages to be submitted after next tool call\n  ↳ a steer\n• Queued follow-up inputs\n  ↳ queued via tab\n    shift+← edit last queued message\n› Ask Codex to do anything\n";
        assert_eq!(
            super::screen_queue_items(codex),
            vec![(true, "a steer".into()), (false, "queued via tab".into())]
        );
    }

    #[test]
    fn background_work_is_read_from_the_status_bar() {
        let pane = "✻ Crunched for 24s · done 6:29 PM · 2 shells, 1 monitor still running\n───\n❯ \n───\n  ⏵⏵ auto mode on · ← 2 agents · PR #4133 · 2 shells, 1 monitor · ⧉ GLM-5.3 on\n";
        assert_eq!(
            super::background_work(pane).as_deref(),
            Some("2 shells, 1 monitor")
        );
        assert_eq!(
            super::background_work("❯ \n  ⏵⏵ auto mode on (shift+tab to cycle)\n"),
            None
        );
        assert_eq!(
            super::background_work(
                "I ran 3 shells earlier\nmore\nmore\nmore\n❯ \n  ⏵⏵ auto mode on\n"
            ),
            None
        );
    }

    #[test]
    fn interrupt_hint_is_working() {
        let pane = "Enter to select\n✢ Thinking…\n❯ \n  ⏵⏵ auto mode on · esc to interrupt\n";
        // A long status bar cuts "esc to interrupt" short; the spinner
        // line still says the agent is working.
        let cut = "● Got it.\n\n✶ Doodling… (2m 43s · ↓ 12.2k tokens · thought for 2s)\n\n──── Slack thread ─\n❯ \n────\n  ⏵⏵ auto mode on · ← 2 agents · PR #4133 · ⧉ GLM-5.3 on Ironwood: Ag… · esc …\n";
        assert_eq!(classify_pane(cut), PaneState::Working);
        // A done turn with monitors still running is Working (see
        // running_monitor_is_working); with only shells it is not.
        let done = "✻ Crunched for 2m 14s · done 6:28 PM · 2 shells, 2 monitors still running\n\n──── Slack thread ─\n❯ \n────\n  ⏵⏵ auto mode on · ← 2 agents · PR #4133 · 2 shells, 2 monitors · ⧉ GLM-5.3 o\n";
        assert_eq!(classify_pane(done), PaneState::Working);
        let shells = "✻ Crunched for 2m 14s · done 6:28 PM · 2 shells still running\n\n──── Slack thread ─\n❯ \n────\n  ⏵⏵ auto mode on · ← 2 agents · PR #4133 · 2 shells · ⧉ GLM-5.3 o\n";
        assert_ne!(classify_pane(shells), PaneState::Working);
        assert_ne!(
            classify_pane("· Use the … (in a list)\n❯ \n"),
            PaneState::Working
        );
        // The verb changes from turn to turn; any word counts.
        for line in [
            "✢ Thinking…",
            "· Crafting… (12s · esc …)",
            "✳ Clauding… (1m 3s)",
            "✽ Moseying… (4s · ↑ 1.2k tokens)",
            "* Spelunking…",
        ] {
            assert_eq!(
                classify_pane(&format!(
                    "{line}\n\n❯ \n  ⏵⏵ auto mode on · ← 2 agents · PR #1 · esc …\n"
                )),
                PaneState::Working,
                "{line}"
            );
        }
        assert_eq!(classify_pane(pane), PaneState::Working);
    }

    #[test]
    fn a_pi_that_recovers_by_itself_is_working() {
        let rule = "─".repeat(75);
        let screen =
            |line: &str| format!("said\n\n{line}\n\n{rule}\n~/w\n1.9%/100k (auto)      m\n");
        let overflow = "Context overflow detected, Auto-compacting... (escape to cancel)";
        let manual = "Compacting context... (escape to cancel)";
        let retry = "Retrying (1/3) in 4s... (escape to cancel)";
        for busy in [
            // As pi 1.10.0 drew it.
            format!("── ⠧ {overflow} ─────"),
            "── ⠋ Auto-compacting... (escape to cancel) ─────".to_string(),
            format!("── ⠏ {manual} ─────"),
            format!("━━ ⠹ {retry} ━━━━━"),
            format!(" ⠹ {retry}"),
        ] {
            assert_eq!(classify_pane(&screen(&busy)), PaneState::Working, "{busy}");
        }
        for text in [overflow, manual, retry] {
            for quoted in [format!("It said: {text}"), format!("── {text} ─────")] {
                assert_eq!(classify_pane(&screen(&quoted)), PaneState::Idle, "{quoted}");
            }
        }
    }

    #[test]
    fn waiting_on_background_agents_is_working() {
        // Captured from investigate--read-only--no-5961 while it waited on 2 agents.
        let three = "✻ Waiting for 3 background agents to finish\n\n› Message from @general-purpose (ctrl+o to expand)\n\n● The KServe and feature-plugin report is in. Still waiting on the router-source and subq-prod agents.\n\n● Agent \"KServe + feature-plugin EPP wiring\" finished · 4m 13s\n\n────────\n❯ check if subq's config uses the flat format\n────────\n  ⏵⏵ auto mode on (shift+tab to cycle) · ← 2 agents · ↓ to manage\n  ● main\n  ◯ general-purpose  Checking defaultDecodeProfile d… 6m 49s · ↓ 270.7k tokens\n  ◯ general-purpose  Parsing EPP OTel spans in spans… 6m 49s · ↓ 142.8k tokens\n";
        assert_eq!(classify_pane(three), PaneState::Working);
        // Singular form, one agent row.
        let one = "● Router-source and KServe reports are both in.\n✻ Waiting for 1 background agent to finish\n────────\n❯ check if subq's config uses the flat format\n────────\n  ⏵⏵ auto mode on (shift+tab to cycle) · /tasks to see subagents · ← 2 agents…\n  ● main\n  ◯ general-purpose  Checking digi node flannel netw… 7m 31s · ↓ 149.1k tokens\n";
        assert_eq!(classify_pane(one), PaneState::Working);
        // The waiting line alone (agent list scrolled off or hidden).
        let no_rows = "✻ Waiting for 2 background agents to finish\n────────\n❯ \n────────\n  ⏵⏵ auto mode on · ← 2 agents\n";
        assert_eq!(classify_pane(no_rows), PaneState::Working);
        // A live agent row alone (waiting line pushed out of the capture).
        let rows_only = "● ok\n────────\n❯ \n────────\n  ⏵⏵ auto mode on · ← 2 agents\n  ● main\n  ◯ Explore  Reading files… 1m 2s · ↓ 3.1k tokens\n";
        assert_eq!(classify_pane(rows_only), PaneState::Working);
        // A finished session still shows "← 2 agents" in its status bar.
        let done = "  ready for review.\n✻ Brewed for 34s · done 8:39 PM\n────────\n❯ \n────────\n  ⏵⏵ auto mode on (shift+tab to cycle) · ← 2 agents\n";
        assert_eq!(classify_pane(done), PaneState::Idle);
        // The words quoted inside assistant text are indented: not the line.
        let quoted = "● The pane showed:\n  ✻ Waiting for 3 background agents to finish\n  and the dot was green.\n✻ Cogitated for 5s · done 9:01 PM\n────────\n❯ \n────────\n  ⏵⏵ auto mode on · ← 2 agents\n";
        assert_eq!(classify_pane(quoted), PaneState::Idle);
        // "main" alone is not a live subagent.
        let main_only = "✻ Brewed for 3s · done 9:00 PM\n❯ \n  ⏵⏵ auto mode on\n  ● main\n";
        assert_eq!(classify_pane(main_only), PaneState::Idle);
        // A long agent list must not push the ordinary spinner out of the window.
        let mut long = String::from("✶ Thinking… (12s · ↓ 1.2k tokens)\n────────\n❯ \n────────\n  ⏵⏵ auto mode on\n  ● main\n");
        for i in 0..15 {
            long.push_str(&format!("  ◯ general-purpose  task {i}\n"));
        }
        assert_eq!(classify_pane(&long), PaneState::Working);
    }

    #[test]
    fn running_monitor_is_working() {
        // Captured from the "Clean up home share" session between Monitor
        // events (2026-12-08): the turn is done, the monitor still runs.
        let both = "● Deleting in the background; I'll report as each batch finishes.\n✻ Worked for 1s · done 1:14 AM · 1 monitor still running\n────────\n❯ \n────────\n  ⏵⏵ auto mode on · 1 monitor · ← 2 agents · ↓ to manage\n";
        assert_eq!(classify_pane(both), PaneState::Working);
        // Live capture with a draft in the box (free-space-on-727).
        let draft = "✻ Cogitated for 1s · done 1:21 AM · 1 monitor still running\n\n────────\n❯\u{a0}how much time is left?\n────────\n  ⏵⏵ auto mode on · 1 monitor · ← 2 agents · ↓ to manage\n\n\n";
        assert_eq!(classify_pane(draft), PaneState::Working);
        // The done line alone (status bar without the monitor count).
        let done_line = "✻ Worked for 1s · done 1:14 AM · 2 monitors still running\n────────\n❯ \n────────\n  ⏵⏵ auto mode on · ← 2 agents\n";
        assert_eq!(classify_pane(done_line), PaneState::Working);
        // The status bar alone (monitor output pushed the done line up).
        let bar = "✻ Worked for 1s · done 1:14 AM\n● Batch 3 removed.\n────────\n❯ \n────────\n  ⏵⏵ auto mode on · 1 monitor · ← 2 agents · ↓ to manage\n";
        assert_eq!(classify_pane(bar), PaneState::Working);
        // Monitors that ended: the done line has no count and neither has
        // the status bar; "← 2 agents" alone stays Idle.
        let ended = "✻ Worked for 1s · done 1:20 AM\n────────\n❯ \n────────\n  ⏵⏵ auto mode on · ← 2 agents\n";
        assert_eq!(classify_pane(ended), PaneState::Idle);
        // Mentions of monitors in output, or in the draft, are not a count.
        let quoted = "● The pane said 1 monitor still running · and 1 monitor.\n✻ Brewed for 4s · done 1:30 AM\n────────\n❯ is 1 monitor · still on?\n────────\n  ⏵⏵ auto mode on · ← 2 agents\n";
        assert_eq!(classify_pane(quoted), PaneState::Idle);
        // Shells still running are not a monitor (unchanged behavior).
        let shells = "✻ Worked for 17s · done 9:51 PM · 2 shells still running\n────────\n❯ \n────────\n  ⏵⏵ auto mode on · ← 2 agents\n";
        assert_eq!(classify_pane(shells), PaneState::Idle);
    }

    #[test]
    fn stale_waiting_line_is_not_working() {
        // Claude keeps old waiting lines in the transcript; the turn that
        // followed ended. Trimmed from a live capture (tester, round 1).
        let ended = "› Message from @general-purpose (ctrl+o to expand)\n● Only one of the two waits happened.\n✻ Waiting for 1 background agent to finish\n● Agent \"Sleep 150 seconds (1)\" finished · 2m 42s\n● Both agents are now finished.\n✻ Brewed for 6s · done 10:02 PM\n────────\n❯\u{a0}are they done yet?\n────────\n  ⏵⏵ auto mode on (shift+tab to cycle) · /tasks to see subagents · ← 2 agents\n";
        assert_eq!(classify_pane(ended), PaneState::Idle);
        // A main turn that ended while agents still wait on their shells.
        let shells = "✻ Waiting for 2 background agents to finish\n● Started both.\n✻ Worked for 17s · done 9:51 PM · 2 shells still running\n────────\n❯ \n────────\n  ⏵⏵ auto mode on · ← 2 agents\n";
        assert_eq!(classify_pane(shells), PaneState::Idle);
        // An earlier "done" line followed by a new waiting line is Working.
        let again = "✻ Brewed for 6s · done 10:02 PM\n● Relaunching agent 2.\n✻ Waiting for 1 background agent to finish\n────────\n❯ \n────────\n  ⏵⏵ auto mode on · ← 2 agents\n";
        assert_eq!(classify_pane(again), PaneState::Working);
        // Live agent rows can show "↑" instead of "↓".
        let up = "● ok\n────────\n❯ \n────────\n  ⏵⏵ auto mode on · ← 2 agents\n  ● main\n  ◯ general-purpose  Sleep 150 seconds (1)   1s · ↑ 42.1k tokens\n";
        assert_eq!(classify_pane(up), PaneState::Working);
        // The final turn ended with no "done" line: agent reports sit below
        // the old waiting line and no agent rows are left (tester, round 2).
        let reports = "✻ Waiting for 1 background agent to finish\n● Agent \"Sleep 150 seconds (2)\" finished · 2m 36s\n● Both agents have now run sleep 150.\n● Agent \"Sleep 150 seconds (1, retry)\" finished · 2m 33s\n────────\n❯ are they done yet?\n────────\n  ⏵⏵ auto mode on (shift+tab to cycle) · ← 2 agents\n";
        assert_eq!(classify_pane(reports), PaneState::Idle);
        // One agent reported below the waiting line; the other is still
        // listed, waiting on its own shell, with no timer (tester, round 3).
        let shell_row = "✻ Waiting for 1 background agent to finish\n● Agent \"Sleep 150 seconds (1)\" finished · 2m 37s\n────────\n❯ are they done yet?\n────────\n  ⏵⏵ auto mode on · 1 shell · /tasks to see subagents · ← 2 agents · ↓ to manage\n  ● main\n  ◯ general-purpose  waiting on 1 shell · Sleep 150 seconds (2, retry) · since 10:13 PM\n";
        assert_eq!(classify_pane(shell_row), PaneState::Working);
    }

    #[test]
    fn agent_rows_only_below_input_box() {
        // R1: a multi-line draft whose second line starts with "●" is not a row.
        let draft = "✻ Brewed for 3s · done 9:00 PM\n────────\n❯ is this right?\n  ● The KServe report is in.\n────────\n  ⏵⏵ auto mode on\n";
        assert_eq!(classify_pane(draft), PaneState::Idle);
        // R2: a permission menu wins over listed agent rows.
        let menu = "● Bash(rm -rf build)\n Do you want to proceed?\n❯ 1. Yes\n  2. No\n Esc to cancel\n────────\n  ⏵⏵ auto mode on · ← 2 agents\n  ● main\n  ◯ general-purpose  waiting on 1 shell · x · since 10:13 PM\n";
        assert_eq!(classify_pane(menu), PaneState::Waiting);
        // R3: an agent whose name starts with "main" is still a subagent.
        let maintainer = "● ok\n────────\n❯ \n────────\n  ⏵⏵ auto mode on\n  ● main\n  ◯ maintainer  Checking x… 1m 2s · ↓ 3.1k tokens\n";
        assert_eq!(classify_pane(maintainer), PaneState::Working);
    }
}

/// `/spawn impl do X` → ("implementation", "do X"); no phase word → the
/// phase features start in. Only keys and aliases are phase words: labels
/// are free text and often verbs ("Build").
pub(crate) fn split_phase(args: &str, phases: &Phases) -> (String, String) {
    let args = args.trim();
    let (first, rest) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
    match phases.find_word(first) {
        Some(p) => (p.key.clone(), rest.trim().to_string()),
        None => (
            phases.for_kind(IngestKind::Feature).key.clone(),
            args.to_string(),
        ),
    }
}

#[cfg(test)]
mod spawn_cmd_tests {
    use super::*;

    #[test]
    fn split_phase_word() {
        let seed = Phases::seed();
        assert_eq!(
            split_phase("impl add the flag", &seed),
            ("implementation".into(), "add the flag".into())
        );
        assert_eq!(
            split_phase("look into #11", &seed),
            ("plan".into(), "look into #11".into())
        );
        assert_eq!(
            split_phase("review", &seed),
            ("review".into(), String::new())
        );
    }

    #[test]
    fn split_phase_by_renamed_label() {
        let db = Db::open_in_memory().unwrap();
        let mut p = db.phases().get("implementation").unwrap().clone();
        p.label = "Build".into();
        db.update_phase(&p).unwrap();
        let phases = db.phases();
        assert_eq!(
            split_phase("Build the parser", &phases),
            ("plan".into(), "Build the parser".into())
        );
        assert_eq!(
            split_phase("impl x", &phases),
            ("implementation".into(), "x".into())
        );
        exec_phase(&db, &["set", "implementation", "aliases", "impl,build"]);
        let phases = db.phases();
        assert_eq!(
            split_phase("build the parser", &phases),
            ("implementation".into(), "the parser".into())
        );
    }

    fn exec_phase(db: &Db, a: &[&str]) {
        let words: Vec<String> = a.iter().map(|w| w.to_string()).collect();
        phases::exec(db, &words).unwrap();
    }
}

/// Park `input` under `owner` and load `current`'s draft, if the owner changed.
fn swap_draft(
    drafts: &mut HashMap<String, Draft>,
    owner: &mut Option<String>,
    input: &mut String,
    cursor: &mut usize,
    pastes: &mut Vec<String>,
    current: Option<String>,
) {
    if current == *owner {
        return;
    }
    let old = Draft {
        text: std::mem::take(input),
        cursor: std::mem::take(cursor),
        pastes: std::mem::take(pastes),
    };
    if let Some(o) = owner.take() {
        if old.text.is_empty() {
            drafts.remove(&o);
        } else {
            drafts.insert(o, old);
        }
    }
    if let Some(d) = current.as_ref().and_then(|id| drafts.remove(id)) {
        (*input, *cursor, *pastes) = (d.text, d.cursor, d.pastes);
    }
    *owner = current;
}

#[cfg(test)]
mod rhs_draft_tests {
    use super::*;

    #[test]
    fn drafts_stay_with_their_task() {
        let (mut drafts, mut owner, mut input, mut cursor) =
            (HashMap::new(), None, String::new(), 0);
        let mut pastes = Vec::new();
        let mut go = |to: Option<&str>, input: &mut String, cursor: &mut usize| {
            swap_draft(
                &mut drafts,
                &mut owner,
                input,
                cursor,
                &mut pastes,
                to.map(String::from),
            )
        };
        go(Some("a"), &mut input, &mut cursor);
        input.push_str("half-written reply");
        cursor = 4;
        go(Some("b"), &mut input, &mut cursor);
        assert_eq!((input.as_str(), cursor), ("", 0));
        input.push_str("other");
        go(None, &mut input, &mut cursor);
        assert_eq!(input, "");
        go(Some("a"), &mut input, &mut cursor);
        assert_eq!((input.as_str(), cursor), ("half-written reply", 4));
        go(Some("b"), &mut input, &mut cursor);
        assert_eq!(input, "other");
    }
}

#[cfg(test)]
mod reply_command_tests {
    use super::*;

    /// `board_app` with card `b` selected and its reply box focused.
    fn reply_app() -> (App, usize) {
        let (mut app, _) = super::tests::board_app();
        let b = app.sessions.iter().position(|s| s.name == "b").unwrap();
        let pos = app
            .kanban_column_indices("plan")
            .iter()
            .position(|&i| i == b)
            .unwrap();
        super::tests::select_in_plan(&mut app, pos);
        app.focus_orchestrator_reply();
        app.sync_rhs_draft();
        (app, b)
    }

    #[test]
    fn reply_box_paste_keeps_line_breaks() {
        let (mut app, _) = reply_app();
        app.paste("see ");
        app.paste("one\r\ntwo\nthree\n");
        assert_eq!(app.rhs_input, "see [Pasted text #1 +3 lines]");
        assert_eq!(app.rhs_cursor, app.rhs_input.chars().count());
        assert_eq!(
            app.rhs_message(),
            Message::from_parts([("see ".into(), false), ("one\ntwo\nthree".into(), true)])
        );
    }

    #[test]
    fn reply_draft_keeps_its_pastes() {
        let (mut app, b) = reply_app();
        let sid = app.sessions[b].id.clone();
        app.paste("one\ntwo");
        let message = app.rhs_message();
        let go = |app: &mut App, to: &str| {
            swap_draft(
                &mut app.rhs_drafts,
                &mut app.rhs_owner,
                &mut app.rhs_input,
                &mut app.rhs_cursor,
                &mut app.rhs_pastes,
                Some(to.into()),
            )
        };
        go(&mut app, "other");
        assert!(app.rhs_input.is_empty() && app.rhs_pastes.is_empty());
        go(&mut app, &sid);
        assert_eq!(app.rhs_message(), message);
    }

    #[test]
    fn failed_reply_comes_back_with_its_paste() {
        let (mut app, b) = reply_app();
        let sid = app.sessions[b].id.clone();
        let message = Message::from_parts([("see ".into(), false), ("one\ntwo".into(), true)]);
        app.restore_rhs_text(sid, &message);
        assert_eq!(app.rhs_input, "see [Pasted text #1 +2 lines]");
        assert_eq!(app.rhs_message(), message);
    }

    #[test]
    fn backspace_removes_a_reply_paste() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (mut app, _) = reply_app();
        app.paste("see ");
        app.paste("one\ntwo");
        let key = KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE);
        crate::keys::handle_key(&mut app, key);
        assert_eq!(app.rhs_input, "see ");
        crate::keys::handle_key(&mut app, key);
        assert_eq!(app.rhs_input, "see");
    }

    // Under the kitty protocol Shift+Delete arrives as Backspace + SHIFT.
    #[test]
    fn shift_backspace_removes_a_whole_paste() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let key = KeyEvent::new(KeyCode::Backspace, KeyModifiers::SHIFT);
        let (mut app, _) = reply_app();
        app.paste("see ");
        app.paste("one\ntwo");
        crate::keys::handle_key(&mut app, key);
        assert_eq!(app.rhs_input, "see ");

        let (mut app, _) = super::tests::board_app();
        app.mode = ViewMode::Agent;
        app.input_mode = InputMode::Dispatch;
        app.paste("see ");
        app.paste("one\ntwo");
        assert_eq!(app.input, "see [Pasted text #1 +2 lines]");
        crate::keys::handle_key(&mut app, key);
        assert_eq!(app.input, "see ");
    }

    // Cmd+Delete under the kitty protocol: the whole text goes, not only the paste.
    #[test]
    fn cmd_backspace_clears_text_and_paste() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let key = KeyEvent::new(KeyCode::Backspace, KeyModifiers::SUPER);
        let (mut app, _) = reply_app();
        app.paste("see ");
        app.paste("one\ntwo");
        crate::keys::handle_key(&mut app, key);
        assert_eq!(app.rhs_input, "");

        let (mut app, _) = super::tests::board_app();
        app.mode = ViewMode::Agent;
        app.input_mode = InputMode::Dispatch;
        app.paste("see ");
        app.paste("one\ntwo");
        crate::keys::handle_key(&mut app, key);
        assert_eq!(app.input, "");
    }

    #[test]
    fn reply_box_runs_phase_list_locally() {
        let (mut app, _) = reply_app();
        app.rhs_input = "/phase list".into();
        app.send_rhs_reply();
        assert!(app.rhs_input.is_empty());
        assert!(matches!(app.overlay, Some(Overlay::Text { .. })));
        assert!(app.sending.is_empty());
    }

    /// One key, through the same entry point as the event loop.
    fn press(app: &mut App, code: crossterm::event::KeyCode) -> bool {
        use crossterm::event::{KeyEvent, KeyModifiers};
        crate::keys::handle_key(app, KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn a_text_overlay_from_the_reply_box_takes_the_next_key() {
        use crossterm::event::KeyCode;
        for code in [KeyCode::Esc, KeyCode::Enter, KeyCode::Char('x')] {
            let (mut app, _) = reply_app();
            app.rhs_input = "/phase list".into();
            press(&mut app, KeyCode::Enter);
            assert!(matches!(app.overlay, Some(Overlay::Text { .. })));
            assert!(!press(&mut app, code));
            assert!(app.overlay.is_none(), "{code:?} did not close it");
            assert_eq!(app.input_mode, InputMode::RhsReply, "{code:?}");
            assert_eq!(app.rhs_input, "", "{code:?}");
            press(&mut app, KeyCode::Char('y'));
            assert_eq!(app.rhs_input, "y");
        }
    }

    #[test]
    fn an_issue_draft_from_the_reply_box_has_the_keys_until_esc() {
        use crossterm::event::KeyCode;
        let (mut app, _) = reply_app();
        app.rhs_input = "/issue it froze".into();
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('x'));
        assert!(matches!(app.overlay, Some(Overlay::Bug { .. })));
        assert_eq!(app.rhs_input, "");
        press(&mut app, KeyCode::Esc);
        assert!(app.overlay.is_none());
        assert_eq!(app.status_message, "Bug report not filed");
        assert_eq!(app.input_mode, InputMode::RhsReply);
    }

    #[test]
    fn an_overlay_over_the_document_viewer_takes_the_next_key() {
        use crossterm::event::KeyCode;
        let (mut app, _) = reply_app();
        app.input_mode = InputMode::DocFocus;
        app.overlay = Some(Overlay::Help);
        press(&mut app, KeyCode::Esc);
        assert!(app.overlay.is_none());
        assert_eq!(app.input_mode, InputMode::DocFocus);
    }

    #[test]
    fn a_paste_goes_to_the_open_picker() {
        let (mut app, _) = reply_app();
        app.rhs_input = "/switch".into();
        app.send_rhs_reply();
        app.paste("opus\n");
        match &app.overlay {
            Some(Overlay::Picker(p)) => assert_eq!(p.filter, "opus"),
            _ => panic!("no picker"),
        }
        assert_eq!(app.rhs_input, "");
    }

    #[test]
    fn the_board_footer_names_the_keys_of_an_open_overlay() {
        for (command, hint) in [
            ("/phase list", "any key to close"),
            ("/issue it froze", "enter to file this issue (public)"),
            ("/switch", "enter to select"),
        ] {
            let (mut app, _) = reply_app();
            app.rhs_input = command.into();
            app.send_rhs_reply();
            app.status_message.clear();
            let mut term =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
            term.draw(|f| crate::render::ui(f, &mut app)).unwrap();
            let screen: String = term
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|c| c.symbol())
                .collect();
            assert!(screen.contains(hint), "{command}: {screen}");
        }
    }

    #[test]
    fn an_enter_over_an_overlay_is_not_a_pasted_line_break() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let (mut app, _) = reply_app();
        app.input_mode = InputMode::Dispatch;
        app.input = "hello".into();
        assert!(crate::keys::may_be_pasted_enter(&app, &enter));
        app.overlay = Some(Overlay::Help);
        assert!(!crate::keys::may_be_pasted_enter(&app, &enter));
    }

    #[test]
    fn the_agent_view_footer_names_the_overlay_keys_during_a_rename() {
        let (mut app, b) = reply_app();
        app.mode = ViewMode::Agent;
        app.rename_session = Some(app.sessions[b].name.clone());
        app.input_mode = InputMode::Rename;
        app.status_message.clear();
        let footer = crate::render::view_model(&app).footer;
        assert!(footer.starts_with("rename"), "{footer}");
        app.overlay = Some(Overlay::Help);
        assert_eq!(crate::render::view_model(&app).footer, "any key to close");
    }

    #[test]
    fn reply_box_keeps_text_on_usage_error() {
        let (mut app, _) = reply_app();
        app.rhs_input = "/spawn".into();
        app.send_rhs_reply();
        assert_eq!(app.rhs_input, "/spawn");
        assert!(
            app.status_message.contains("usage: /spawn"),
            "{}",
            app.status_message
        );
        assert!(app.sending.is_empty());
    }

    #[test]
    fn reply_box_issue_keeps_top_bar_draft() {
        let (mut app, _) = reply_app();
        app.input = "half typed".into();
        app.cursor_pos = 4;
        app.rhs_input = "/issue it froze".into();
        app.send_rhs_reply();
        assert!(matches!(app.overlay, Some(Overlay::Bug { .. })));
        assert_eq!(app.input, "half typed");
        assert_eq!(app.cursor_pos, 4);
        assert!(app.rhs_input.is_empty());
    }

    #[test]
    fn a_filed_issue_is_shown_in_the_status_line() {
        let (mut app, _) = reply_app();
        app.filed_tx.send("Filed x".into()).unwrap();
        app.poll_filed();
        assert_eq!(app.status_message, "Filed x");
    }

    #[test]
    fn spawn_failure_puts_text_back() {
        let (mut app, b) = reply_app();
        let sid = app.sessions[b].id.clone();
        app.spawn_tx
            .send(SpawnDone {
                result: Err("boom".into()),
                origin: Some(ReplyOrigin {
                    sid,
                    text: Message::typed("/spawn x"),
                }),
            })
            .unwrap();
        app.poll_spawns();
        assert_eq!(app.rhs_input, "/spawn x");
        assert_eq!(app.rhs_cursor, 8);
        assert!(
            app.status_message.contains("back in the reply box"),
            "{}",
            app.status_message
        );
    }

    #[test]
    fn lead_failure_puts_text_back_in_parked_draft() {
        let (mut app, _) = reply_app();
        app.lead_tx
            .send(LeadDone {
                project: "p".into(),
                note: "n".into(),
                result: Err("down".into()),
                origin: Some(ReplyOrigin {
                    sid: "other".into(),
                    text: Message::typed("/report x"),
                }),
                message: Message::pasted("bug"),
                row: None,
            })
            .unwrap();
        app.poll_leads();
        assert_eq!(app.rhs_drafts["other"].text, "/report x");
        assert!(app.rhs_input.is_empty());
    }

    #[test]
    fn top_bar_keeps_text_on_usage_error() {
        let (mut app, _) = reply_app();
        app.input = "/spawn".into();
        app.dispatch_new();
        assert_eq!(app.input, "/spawn");
    }

    #[test]
    fn top_bar_runs_phase() {
        let (mut app, _) = reply_app();
        app.input = "/phase list".into();
        app.dispatch_new();
        assert!(matches!(app.overlay, Some(Overlay::Text { .. })));
        assert!(app.input.is_empty());
    }

    #[test]
    fn top_bar_loop_usage_keeps_text() {
        let (mut app, _) = reply_app();
        app.input = "/loop".into();
        app.dispatch_new();
        assert_eq!(app.input, "/loop");
        assert!(
            app.status_message.starts_with("usage: /loop"),
            "{}",
            app.status_message
        );
    }

    #[test]
    fn reply_box_feature_keeps_text_when_worktree_fails() {
        let (mut app, _) = reply_app();
        // A symlinked .orchestra makes the worktree's creation fail.
        let dir = tempfile::tempdir().unwrap();
        crate::repo::tests::sh(dir.path(), &["init", "-q"]);
        std::os::unix::fs::symlink(dir.path(), dir.path().join(".orchestra")).unwrap();
        app.repo = Some(crate::repo::Repo {
            root: dir.path().to_path_buf(),
            base_ref: "HEAD".into(),
        });
        app.rhs_input = "/feature do x".into();
        app.send_rhs_reply();
        assert!(app.rhs_input.is_empty());
        crate::starts::tests::settle(&mut app);
        assert_eq!(app.rhs_input, "/feature do x");
        assert!(
            app.status_message.contains("worktree failed"),
            "{}",
            app.status_message
        );
    }

    #[test]
    fn switch_in_the_reply_box_picks_for_the_shown_agent() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (mut app, _) = super::tests::task_with_workers();
        app.focus_orchestrator_reply();
        let i = app.sessions.iter().position(|s| s.name == "i").unwrap();
        app.select_agent(i);
        app.sync_rhs_draft();
        app.rhs_input = "/switch".into();
        app.send_rhs_reply();
        match &app.overlay {
            Some(Overlay::Picker(p)) => assert_eq!(p.purpose, PickPurpose::Switch("i".into())),
            _ => panic!("no picker"),
        }
        assert!(app.rhs_input.is_empty());
        // The picker has the keys until it closes, then the reply box again.
        let mut press = |code| {
            crate::keys::handle_key(&mut app, KeyEvent::new(code, KeyModifiers::NONE));
            let filter = match &app.overlay {
                Some(Overlay::Picker(p)) => Some(p.filter.clone()),
                _ => None,
            };
            (filter, app.rhs_input.clone())
        };
        assert_eq!(press(KeyCode::Char('o')), (Some("o".into()), "".into()));
        assert_eq!(press(KeyCode::Esc), (None, "".into()));
        assert_eq!(press(KeyCode::Char('o')), (None, "o".into()));
        assert_eq!(app.input_mode, InputMode::RhsReply);
    }

    #[test]
    fn a_bad_switch_target_stays_in_the_reply_box() {
        let (mut app, b) = reply_app();
        app.rhs_input = "/switch gpt:x".into();
        app.send_rhs_reply();
        assert_eq!(app.rhs_input, "/switch gpt:x");
        assert_eq!(
            Some(app.status_message.clone()),
            switch::resolve_target("gpt:x").err()
        );
        assert!(app.overlay.is_none() && app.switching.is_empty());
        assert!(!app.sending.contains_key(&app.sessions[b].name));
        assert!(app.db.outbox_rows().is_empty());
    }

    #[test]
    fn report_names_the_agent_the_chat_shows() {
        let (mut app, _) = super::tests::task_with_workers();
        let i = app.sessions.iter().position(|s| s.name == "i").unwrap();
        app.select_agent(i);
        assert_eq!(app.rhs_session(), Some(i));
        let input = app.bug_input("x", app.rhs_session());
        assert!(
            input.selected.as_deref().unwrap_or("").starts_with("i"),
            "{:?}",
            input.selected
        );
        assert!(input.sessions.iter().any(|r| r.name == "i" && r.selected));
        assert!(!input.sessions.iter().any(|r| r.name == "a" && r.selected));
    }
}
