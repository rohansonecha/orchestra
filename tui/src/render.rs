// render.rs — drawing: the Agent View list, Kanban View, overlays and
// view_model(), which turns App state into what gets drawn.

use std::collections::HashMap;
use std::path::PathBuf;

use ratatui::layout::Rect;

use crate::agent_view;
use crate::app::*;
use crate::classify::IngestKind;
use crate::commands;
use crate::import::ExternalSession;
use crate::kanban_view;
use crate::phases::{Phase, ORCHESTRATE_KEY};
use crate::session::{self, Backend, Session};
use crate::switch;
use crate::task::Role;

pub(crate) fn ui(f: &mut ratatui::Frame, app: &mut App) {
    // Some terminals reserve the last row for the cursor.
    let area = f.area();
    let area = Rect::new(area.x, area.y, area.width, area.height.saturating_sub(1));

    match app.mode {
        ViewMode::Agent => ui_agent(f, app, area),
        ViewMode::Kanban => ui_kanban(f, app, area),
    }

    // Drag-to-copy highlight on top of everything (selection.rs).
    // While dragging, the pane shows the frame of the press; after release,
    // live content, highlighted only while it is still what was copied.
    if let Some(sel) = &app.selection {
        let buf = f.buffer_mut();
        if !sel.released {
            crate::selection::draw_frozen(buf, sel);
        } else if !crate::selection::still_matches(buf, sel) {
            app.selection = None;
            return;
        }
        crate::selection::highlight(buf, sel);
    }
}

/// "3m" / "5h" / "2d" since a unix timestamp.
pub(crate) fn ago(ts: u64) -> String {
    let d = session::unix_now().saturating_sub(ts);
    match d {
        0..=59 => format!("{d}s"),
        60..=3599 => format!("{}m", d / 60),
        3600..=86399 => format!("{}h", d / 3600),
        _ => format!("{}d", d / 86400),
    }
}

/// The footer while an overlay is open: what its keys do.
fn overlay_hint(o: &Overlay) -> &'static str {
    match o {
        Overlay::Picker(_) => "enter to select · 1–9 to pick · type to filter · esc to cancel",
        Overlay::Bug { .. } => "enter to file this issue (public) · esc to cancel",
        Overlay::Text { .. } | Overlay::Help => "any key to close",
    }
}

fn build_overlay(app: &App) -> Option<agent_view::Overlay> {
    match &app.overlay {
        None => None,
        Some(Overlay::Help) => {
            let items: &[(&str, &str)] = if app.mode == ViewMode::Kanban {
                &[
                    ("← → ↑ ↓", "select phase / task (updates preview)"),
                    ("shift+↑ / shift+↓", "select a task one screenful up / down"),
                    ("wheel over a column", "scroll its cards; ↑ 3 more / ↓ 4 more count the hidden ones, ▸ marks the side the selected card is on"),
                    ("enter", "open selected task full-screen"),
                    ("click RHS", "reply to selected task inline, or answer its question (↑↓ Enter, 1–9, esc goes to the agent)"),
                    ("ctrl+g in reply", "leave the reply box, back to the board (esc goes to the agent while it shows a question)"),
                    ("ctrl+f", "focus view: conversation left, documents right; esc back"),
                    ("tab / shift+tab / ctrl+d", "show the task's documents next to the chat; × closes them"),
                    ("< > / tab in reply", "previous / next document: plan, implementation, testing, review"),
                    ("click / ↑↓ in reply", "choose the agent the chat shows: orchestrator, implementer, tester, reviewer"),
                    ("↑ in reply", "with messages queued for the agent: take them back into the reply box to edit, as in Claude Code; enter sends them"),
                    ("shift+→ / click", "focus the documents: ↑↓ PgUp PgDn scroll, tab next, shift+← back to the chat, esc closes them"),
                    ("opt+← / opt+→", "move task to prev / next phase"),
                    ("ctrl+o / click Done chip", "show or hide hidden columns (Done)"),
                    ("Orchestrate column", "one project orchestrator per project; enter or click to talk to it"),
                    ("prompt", "classified to a project and sent to its orchestrator, on any tab"),
                    ("/task [!] [--model M] [phase] <prompt>", "start a task directly; ! = autopilot; --model runs the whole task on M (◆ on its card)"),
                    ("ctrl+s", "switch the task's orchestrator to another model"),
                    ("click claude · opus", "under a column name: pick that column's default agent and model"),
                    ("ctrl+p", "move task to another project"),
                    ("ctrl+n", "create a new project (or ask in the bar: \"create a project for …\")"),
                    ("1–9 / click tab", "filter by project (1 = All)"),
                    ("[ ] / drag │", "resize conversation pane"),
                    ("PgUp / PgDn", "scroll conversation preview"),
                    ("ctrl+r", "rename task; on an Orchestrate card, its project"),
                    ("ctrl+x×2", "delete task"),
                    ("/feature /review /qq", "force work type (otherwise auto-classified)"),
                    ("/report <what went wrong>", "save the screen and logs and send them to the project's orchestrator"),
                    ("/spawn /subtask [--model M] [phase] <prompt>", "start a follow-up or sub-task from the selected task"),
                    ("/phase", "add, rename, move, set or delete a phase"),
                    ("tab", "switch to Sessions list"),
                    ("ctrl+c", "quit"),
                    ("drag", "copy text to the clipboard"),
                ]
            } else {
                &[
                    ("enter", "open / adopt"),
                    ("ctrl+s", "switch agent or model"),
                    ("ctrl+f", "fork to another agent/model"),
                    ("ctrl+x ×2", "delete session"),
                    ("/import all", "all directories"),
                    ("ctrl+r", "rename session"),
                    ("ctrl+p", "pin / unpin"),
                    ("← → on a group", "collapse / expand"),
                    ("/model", "default for new sessions"),
                    ("← (in session)", "back to this list"),
                    (
                        "/feature /review /qq",
                        "force work type (otherwise auto-classified)",
                    ),
                    (
                        "/report <what went wrong>",
                        "save the screen and logs and send them to the project's orchestrator",
                    ),
                    ("tab", "complete / Kanban view"),
                    ("esc", "clear the prompt"),
                    ("ctrl+c", "quit"),
                    ("drag", "copy text to the clipboard"),
                ]
            };
            Some(agent_view::Overlay::Help(
                items
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            ))
        }
        Some(Overlay::Text {
            title,
            subtitle,
            body,
        }) => Some(agent_view::Overlay::Text {
            title: title.clone(),
            subtitle: subtitle.clone(),
            body: body.clone(),
        }),
        Some(Overlay::Bug(draft)) => Some(agent_view::Overlay::Text {
            title: format!("File a GitHub issue on {}", commands::BUG_REPO),
            subtitle: format!("Title: {}", draft.title),
            body: draft.body(),
        }),
        Some(Overlay::Picker(p)) => {
            let vis = p.visible();
            let current = app.picker_current(
                &p.purpose,
                &vis.iter().map(|o| (*o).clone()).collect::<Vec<_>>(),
            );
            let (title, subtitle) = match &p.purpose {
                PickPurpose::Switch(name) => (
                    format!("Switch {name}"),
                    "Moves this conversation to another agent or model. History and tool calls carry over.".to_string(),
                ),
                PickPurpose::ForkSession(name) => (
                    format!("Fork {name}"),
                    "Starts a new session with a copy of this conversation and work on the chosen agent or model.".to_string(),
                ),
                PickPurpose::ForkExternal { title, .. } => (
                    format!("Fork {title}"),
                    "Starts a new session with a copy of this conversation on the chosen agent or model.".to_string(),
                ),
                PickPurpose::PhaseDefault(phase) => (
                    format!("Default model for {} phase", app.phases.label(phase)),
                    "New tasks and tasks moving into this phase use this model (unless overridden).".to_string(),
                ),
                PickPurpose::ProjectPhase { project, phase } => (
                    format!("Model for {} in {project}", app.phases.label(phase)),
                    "Only for this project's new sessions. The All tab sets it for every project."
                        .to_string(),
                ),
                PickPurpose::MoveProject(name) => (
                    format!("Move {name} to project"),
                    "Pick a project for this task.".to_string(),
                ),
                PickPurpose::Default => (
                    "Select agent and model".to_string(),
                    "Used for new sessions. Change a running session with ctrl+s or /switch.".to_string(),
                ),
            };
            Some(agent_view::Overlay::Picker {
                title,
                subtitle,
                options: vis
                    .iter()
                    .map(|o| (o.name.clone(), o.desc.clone()))
                    .collect(),
                current,
                selected: p.selected,
                filter: p.filter.clone(),
            })
        }
    }
}

/// The counts in the Sessions header. Each session is counted once, under
/// its one status, so the numbers add up to the number of sessions.
/// `working` and `ready` always show; the others only when non-zero.
fn status_counts(statuses: impl Iterator<Item = agent_view::Status>) -> String {
    use agent_view::Status;
    let (mut working, mut waiting, mut failing) = (0, 0, 0);
    let (mut starting, mut ready, mut stopped) = (0, 0, 0);
    for status in statuses {
        match status {
            Status::Working => working += 1,
            Status::Waiting => waiting += 1,
            Status::Failing => failing += 1,
            Status::Starting => starting += 1,
            Status::Ready => ready += 1,
            Status::Stopped => stopped += 1,
            // Not in orchestra: listed in its own groups.
            Status::Elsewhere => {}
        }
    }
    [
        (working, "working", true),
        (waiting, "need input", false),
        (failing, "failing", false),
        (starting, "starting", false),
        (ready, "ready", true),
        (stopped, "stopped", false),
    ]
    .into_iter()
    .filter(|&(n, _, always)| always || n > 0)
    .map(|(n, word, _)| format!("{n} {word}"))
    .collect::<Vec<_>>()
    .join(" · ")
}

/// Build what the main list shows this frame.
pub(crate) fn view_model(app: &App) -> agent_view::ViewModel {
    use agent_view::{Group, Row, Status};
    let session_row = |s: &Session| -> Row {
        let act = app.activity.get(&s.name);
        let switching = app.switching.get(&s.name);
        let status = app.status_of(s);
        let agent = switch::Target {
            backend: s.backend,
            model: s
                .model
                .as_ref()
                .map(|m| m.rsplit('/').next().unwrap_or(m).to_string()),
        };
        let badge = app
            .task_of(s)
            .map(
                |t| match app.role_of(s).filter(|r| *r != Role::Orchestrator) {
                    Some(r) => format!("[{} · {} · {}] ", t.kind.label(), t.project, r.as_str()),
                    None => format!("[{} · {}] ", t.kind.label(), t.project),
                },
            )
            .unwrap_or_default();
        Row {
            status,
            name: format!("{badge}{}", s.display_title()),
            label: switching.map(|_| "Switching".to_string()),
            summary: match switching {
                Some(t) => format!("switching to {t}…"),
                None if status == Status::Stopped => "enter resumes the conversation".to_string(),
                None => act
                    .and_then(|a| match status {
                        Status::Failing => a.error.clone(),
                        _ => a.summary.clone(),
                    })
                    .unwrap_or_else(|| s.prompt.clone()),
            },
            meta: {
                let mut m = agent.label();
                if let Some(r) = act.and_then(|a| a.remote.as_ref()) {
                    m = format!("{r} · {m}");
                }
                if act.is_some_and(|a| a.looping) {
                    m = format!("↻ {m}");
                }
                m
            },
            age: ago(act.and_then(|a| a.last_active).unwrap_or(s.created_at)),
        }
    };
    let root = app.repo.as_ref().map(|r| r.root.clone());
    let ext_row = |e: &ExternalSession, pinned: bool| -> Row {
        // Worktree sessions: just the worktree's name.
        let short = |c: &str| -> Option<String> {
            let (_, rest) = c
                .split_once("/.claude/worktrees/")
                .or_else(|| c.split_once("/.orchestra/worktrees/"))?;
            Some(format!("⎇ {}", rest.split('/').next().unwrap_or(rest)))
        };
        let dir = if let Some(wt) = short(&e.cwd) {
            wt
        } else {
            match &root {
                Some(r) if !app.import.all_repos => std::path::Path::new(&e.cwd)
                    .strip_prefix(r)
                    .map(|p| {
                        if p.as_os_str().is_empty() {
                            ".".to_string()
                        } else {
                            p.display().to_string()
                        }
                    })
                    .unwrap_or_else(|_| tilde(std::path::Path::new(&e.cwd))),
                _ => tilde(std::path::Path::new(&e.cwd)),
            }
        };
        Row {
            status: Status::Elsewhere,
            name: e.title.clone(),
            label: None,
            summary: app
                .summaries
                .get(&e.path)
                .and_then(|(_, s)| s.clone())
                .unwrap_or_default(),
            // In the pinned group, say which agent it belongs to.
            meta: if pinned {
                format!("{} · {dir}", backend_name(e.backend))
            } else {
                dir
            },
            age: ago(e.modified),
        }
    };
    // Place each row in its group, in the order rows() gives (selection
    // indexes follow it).
    let (mut pinned_rows, mut session_rows) = (Vec::new(), Vec::new());
    let mut ext_rows: HashMap<Backend, Vec<Row>> = HashMap::new();
    for r in app.rows() {
        match r {
            RowRef::Session(i) => {
                let s = &app.sessions[i];
                if app.session_pinned(s) {
                    pinned_rows.push(session_row(s))
                } else {
                    session_rows.push(session_row(s))
                }
            }
            RowRef::External(i) => {
                let e = &app.import.items[i];
                if app.external_pinned(e) {
                    pinned_rows.push(ext_row(e, true));
                } else {
                    ext_rows
                        .entry(e.backend)
                        .or_default()
                        .push(ext_row(e, false));
                }
            }
            RowRef::Group(_) => {}
        }
    }
    let mut external_group = |backend: Backend, name: &str| {
        let total = app
            .import
            .items
            .iter()
            .filter(|e| {
                e.backend == backend && app.managing(e).is_none() && !app.external_pinned(e)
            })
            .count();
        let collapsed = app.is_collapsed(GroupKey::Outside(backend));
        Group {
            title: if collapsed {
                format!("{name} · not in orchestra")
            } else {
                format!("{name} · not in orchestra — enter adopts, ctrl+f forks")
            },
            rows: if collapsed {
                Vec::new()
            } else {
                ext_rows.remove(&backend).unwrap_or_default()
            },
            collapsible: total > 0,
            collapsed,
            hidden: if collapsed { total } else { 0 },
        }
    };
    // Counted here because rows() leaves out a folded group's rows.
    let qq_sessions: Vec<&Session> = app.sessions.iter().filter(|s| !app.is_task(s)).collect();
    let n_pinned = qq_sessions.iter().filter(|s| app.session_pinned(s)).count()
        + app
            .import
            .items
            .iter()
            .filter(|e| app.managing(e).is_none() && app.external_pinned(e))
            .count();
    let n_unpinned =
        qq_sessions.len() - qq_sessions.iter().filter(|s| app.session_pinned(s)).count();
    let own_group = |key: GroupKey, title: &str, rows: Vec<Row>, total: usize| {
        let collapsed = app.is_collapsed(key);
        Group {
            title: title.to_string(),
            rows: if collapsed { Vec::new() } else { rows },
            collapsible: total > 0,
            collapsed,
            hidden: if collapsed { total } else { 0 },
        }
    };
    let groups = vec![
        own_group(GroupKey::Pinned, "Pinned", pinned_rows, n_pinned),
        own_group(GroupKey::Sessions, "Sessions", session_rows, n_unpinned),
        external_group(Backend::Claude, "Claude Code"),
        external_group(Backend::Codex, "Codex"),
        external_group(Backend::Pi, "pi"),
    ];
    let counts = status_counts(qq_sessions.iter().map(|s| app.status_of(s)));
    let task_count = app.sessions.iter().filter(|s| app.is_task(s)).count();
    let default = switch::Target {
        backend: app.config.default_backend,
        model: app.config.model_for(app.config.default_backend),
    };
    let (title, place) = match &app.repo {
        Some(r) => (
            tilde(&r.root),
            format!("new sessions get a worktree off {}", r.base_ref),
        ),
        None => (
            tilde(&app.launch_dir),
            "not a git repo — new sessions run here without a worktree".into(),
        ),
    };
    let overlay = build_overlay(app);
    // An open overlay has the keys, so the footer names those.
    let renaming = app.rename_session.is_some()
        && app.input_mode == InputMode::Rename
        && app.overlay.is_none();
    let status = app.footer_status().filter(|_| !renaming);
    let footer_is_status = status.is_some();
    let footer = if renaming {
        "rename — enter to save · esc to cancel · empty resets to the default name".into()
    } else if let Some(status) = status {
        status
    } else if let Some(o) = &app.overlay {
        overlay_hint(o).into()
    } else {
        format!("⏵ {} · / for commands · ? for shortcuts", default.label())
    };
    let suggestions = if app.input.starts_with('/') && !app.input.contains(' ') {
        SLASH_COMMANDS
            .iter()
            .filter(|(c, _)| c.starts_with(app.input.as_str()))
            .map(|(c, d)| (c.to_string(), d.to_string()))
            .collect()
    } else {
        Vec::new()
    };
    agent_view::ViewModel {
        title,
        new_build: app.new_build,
        subtitle: format!("{counts} · {place}"),
        hint: format!(
            "enter opens · ctrl+s switches · tab → kanban ({task_count} items) · ? for shortcuts"
        ),
        groups,
        selected: (!app.rows().is_empty())
            .then_some(app.sel.min(app.rows().len().saturating_sub(1))),
        input: app.input.replace('\n', "↵"),
        cursor: app.cursor_pos,
        placeholder: if renaming {
            "new name".into()
        } else {
            "Let's get back to work then!".into()
        },
        footer,
        footer_is_status,
        overlay,
        empty_text: "No bugs or questions yet — type below (routed automatically)".into(),
        suggestions,
    }
}

pub(crate) fn ui_agent(f: &mut ratatui::Frame, app: &mut App, area: Rect) {
    // The visible adopted sessions: the activity scan reads their
    // summaries (no I/O while drawing).
    let ext: Vec<(Backend, PathBuf)> = app
        .rows()
        .into_iter()
        .filter_map(|r| match r {
            RowRef::External(i) => Some((
                app.import.items[i].backend,
                app.import.items[i].path.clone(),
            )),
            _ => None,
        })
        .take(area.height as usize)
        .collect();
    app.externals_shown = ext;
    let t0 = std::time::Instant::now();
    let vm = view_model(app);
    crate::health::profile("view model", t0);
    let (cx, cy) = agent_view::render(f.buffer_mut(), area, &vm);
    f.set_cursor_position((cx, cy));
}

/// The task counts on a project orchestrator's card: the tasks that need
/// Rohan and those running, each only when non-zero; `None` when neither.
pub(crate) fn lead_note(need: usize, running: usize) -> Option<String> {
    let mut parts = Vec::new();
    if need > 0 {
        parts.push(format!("{need} need you"));
    }
    if running > 0 {
        parts.push(format!("{running} running"));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" · "))
    }
}

/// The second line of a project orchestrator's card. It describes the
/// project's tasks only; the status dot shows the orchestrator's own state,
/// so the text never says `idle` or `working`.
pub(crate) fn lead_card_note(need: usize, running: usize, started: bool) -> String {
    match (lead_note(need, running), started) {
        (None, true) => "no tasks running".into(),
        (Some(n), true) => n,
        (None, false) => "not started".into(),
        (Some(n), false) => format!("{n} · not started"),
    }
}

/// The line on a card for `s` when it is stopped at a prompt.
fn ask_of(app: &App, s: &Session, role: Role) -> Option<String> {
    let act = app.activity.get(&s.name).filter(|a| a.waiting)?;
    if app.status_of(s) != agent_view::Status::Waiting {
        return None;
    }
    let prompt = act
        .menu
        .as_deref()
        .map(prompt_name)
        .unwrap_or_else(|| "a prompt".into());
    Some(format!("{} asks: {prompt}", role.as_str()))
}

/// The line on a card for `s` when its last turn ended in an API error.
fn fail_of(app: &App, s: &Session, role: Role) -> Option<String> {
    if app.status_of(s) != agent_view::Status::Failing {
        return None;
    }
    let error = app.activity.get(&s.name)?.error.as_deref()?;
    Some(format!("{} failing: {error}", role.as_str()))
}

pub(crate) fn ui_kanban(f: &mut ratatui::Frame, app: &mut App, area: Rect) {
    use agent_view::Status;

    let status_for = |s: &Session| -> Status { app.status_of(s) };

    let short_target = |t: &switch::Target| -> String {
        match &t.model {
            Some(m) => format!(
                "{} · {}",
                t.backend.as_str(),
                m.rsplit('/').next().unwrap_or(m)
            ),
            None => t.backend.as_str().to_string(),
        }
    };

    let make_col = |p: &Phase| -> kanban_view::Column {
        let indices = app.kanban_column_indices(&p.key);
        let cards = indices
            .into_iter()
            .map(|i| {
                let s = &app.sessions[i];
                let t = app.task_of(s);
                let ts = app
                    .activity
                    .get(&s.name)
                    .and_then(|a| a.last_active)
                    .unwrap_or(s.last_activity);
                let mut card = kanban_view::TaskCard {
                    title: s.display_title(),
                    status: status_for(s),
                    model: match t.and_then(|r| app.task_models.get(&r.id)) {
                        // What it runs on, and the task's model when that differs.
                        Some(m) if (m.backend, &m.model) != (s.backend, &s.model) => {
                            format!("{} · task {}", s.tag(), m.tag())
                        }
                        _ => s.tag(),
                    },
                    // One entry per role, in phase order: "implementer" or "tester ×2".
                    workers: t
                        .map(|r| {
                            let members = app.task_sessions(&r.id);
                            let mut roles: Vec<Role> = Role::ALL
                                .into_iter()
                                .filter(|&role| role != Role::Orchestrator)
                                .collect();
                            roles.sort_by_key(|&role| {
                                app.phases
                                    .of_role(role)
                                    .and_then(|p| app.phases.index(&p.key))
                                    .unwrap_or(usize::MAX)
                            });
                            roles
                                .into_iter()
                                .filter_map(|role| {
                                    let sts: Vec<(String, Status)> = members
                                        .iter()
                                        .filter(|&&j| app.role_of(&app.sessions[j]) == Some(role))
                                        .map(|&j| (String::new(), status_for(&app.sessions[j])))
                                        .collect();
                                    let (first, rest) = sts.split_first()?;
                                    let label = if sts.len() > 1 {
                                        format!("{} ×{}", role.as_str(), sts.len())
                                    } else {
                                        role.as_str().to_string()
                                    };
                                    Some((label, kanban_view::task_status(first.1, rest)))
                                })
                                .collect()
                        })
                        .unwrap_or_default(),
                    project: t
                        .map(|r| r.project.clone())
                        .unwrap_or_else(|| "default".into()),
                    age: ago(ts),
                    remote: s.remote
                        || t.is_some_and(|r| {
                            let agents = app.task_sessions(&r.id);
                            agents.iter().any(|&j| app.sessions[j].remote)
                        }),
                    parent: t
                        .and_then(|r| r.parent_id.as_deref())
                        .and_then(|pid| app.orchestrator_index(pid))
                        .map(|p| app.sessions[p].display_title()),
                    subtasks: t
                        .map(|r| {
                            app.tasks
                                .values()
                                .filter(|c| c.parent_id.as_deref() == Some(r.id.as_str()))
                                .count()
                        })
                        .unwrap_or(0),
                    autopilot: t.is_some_and(|r| app.autopilot.contains(&r.id)),
                    own_model: t.is_some_and(|r| app.task_models.contains_key(&r.id)),
                    stuck: t
                        .and_then(|r| app.stuck.get(&r.id))
                        .and_then(|v| crate::docwatch::stuck_text(v)),
                    asks: t
                        .map(|r| {
                            app.task_sessions(&r.id)
                                .into_iter()
                                .filter_map(|j| {
                                    let s = &app.sessions[j];
                                    ask_of(app, s, app.role_of(s)?)
                                })
                                .collect()
                        })
                        .unwrap_or_default(),
                    errors: t
                        .map(|r| {
                            app.task_sessions(&r.id)
                                .into_iter()
                                .filter_map(|j| {
                                    let s = &app.sessions[j];
                                    fail_of(app, s, app.role_of(s)?)
                                })
                                .collect()
                        })
                        .unwrap_or_default(),
                    note: None,
                };
                // The card's glyph is the whole task's: busy while any
                // worker is, failing or asking while any session is.
                card.status = kanban_view::task_status(card.status, &card.workers);
                // A document waiting for Rohan asks for him even while idle.
                if t.is_some_and(|r| app.needs_rohan.contains(&r.id))
                    && card.status != Status::Working
                {
                    card.status = Status::Waiting;
                }
                card
            })
            .collect();
        kanban_view::Column {
            key: p.key.clone(),
            label: p.label.clone(),
            default_model: if app.phases.is_last(&p.key) {
                "finished".into()
            } else {
                let project = app.kanban_project.as_deref();
                let own = app.own_model(project, &p.key).is_some();
                let model = short_target(&app.phase_target(project, &p.key));
                format!("{}{model}", if own { "◆ " } else { "" })
            },
            model_pick: !app.phases.is_last(&p.key),
            cards,
            empty_hint: None,
        }
    };

    // The Orchestrate column: one card per project orchestrator.
    let lead_col = || -> kanban_view::Column {
        let cards = app
            .orchestrate_slots()
            .into_iter()
            .map(|(project, slot)| {
                let open: Vec<&crate::db::TaskRecord> = app
                    .tasks
                    .values()
                    .filter(|t| t.project == project && !app.phases.is_last(&t.phase))
                    .collect();
                let running = open
                    .iter()
                    .filter(|t| {
                        app.task_sessions(&t.id)
                            .iter()
                            .any(|&j| status_for(&app.sessions[j]) == Status::Working)
                    })
                    .count();
                let need = open
                    .iter()
                    .filter(|t| {
                        app.needs_rohan.contains(&t.id)
                            || app.task_sessions(&t.id).iter().any(|&j| {
                                matches!(
                                    status_for(&app.sessions[j]),
                                    Status::Waiting | Status::Failing
                                )
                            })
                    })
                    .count();
                let Some(i) = slot else {
                    let note = lead_card_note(need, running, false);
                    return kanban_view::TaskCard {
                        title: project.clone(),
                        status: Status::Stopped,
                        model: String::new(),
                        workers: Vec::new(),
                        project,
                        age: String::new(),
                        remote: false,
                        parent: None,
                        subtasks: 0,
                        autopilot: false,
                        own_model: false,
                        stuck: None,
                        asks: Vec::new(),
                        errors: Vec::new(),
                        note: Some(note),
                    };
                };
                let s = &app.sessions[i];
                let ts = app
                    .activity
                    .get(&s.name)
                    .and_then(|a| a.last_active)
                    .unwrap_or(s.last_activity);
                kanban_view::TaskCard {
                    title: project.clone(),
                    status: status_for(s),
                    model: s.tag(),
                    workers: Vec::new(),
                    project,
                    age: ago(ts),
                    remote: s.remote,
                    parent: None,
                    subtasks: 0,
                    autopilot: false,
                    own_model: false,
                    stuck: None,
                    asks: ask_of(app, s, Role::Orchestrator).into_iter().collect(),
                    errors: fail_of(app, s, Role::Orchestrator).into_iter().collect(),
                    note: Some(lead_card_note(need, running, true)),
                }
            })
            .collect();
        kanban_view::Column {
            key: ORCHESTRATE_KEY.into(),
            label: "Orchestrate".into(),
            default_model: "project leads".into(),
            model_pick: false,
            cards,
            empty_hint: Some("type below; the classifier picks the project's orchestrator".into()),
        }
    };

    let t0 = std::time::Instant::now();
    let columns: Vec<_> = app
        .board_columns()
        .iter()
        .map(|k| match app.phases.get(k) {
            Some(p) => make_col(p),
            None => lead_col(),
        })
        .collect();
    // One chip per hidden phase; the count follows the project filter.
    let hidden_chips: Vec<(String, usize)> = app
        .phases
        .all()
        .iter()
        .filter(|p| p.hidden)
        .map(|p| {
            let n = app
                .tasks
                .values()
                .filter(|t| app.phases.column_of(&t.phase) == p.key)
                .filter(|t| app.kanban_project.as_ref().is_none_or(|k| &t.project == k))
                .count();
            (p.label.clone(), n)
        })
        .collect();

    crate::health::profile("columns", t0);
    let t0 = std::time::Instant::now();
    // Slow on purpose: each step is a frame sent over the user's link, and
    // moves the cursor there and back.
    let tick = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| (d.as_millis() / 400) as u64)
        .unwrap_or(0);

    // The panel's document, read from disk when it changed; a document
    // other than the last one starts at the top.
    let view = app.rhs_view();
    let task_id = app.rhs_task_id();
    let doc = task_id.as_ref().map(|t| {
        let spec = &crate::docs::DOCS[view.doc.min(crate::docs::DOCS.len() - 1)];
        let path = app.doc_path(t, spec);
        let text = app.doc_shown_text(&path);
        kanban_view::DocView {
            name: spec.file.to_string(),
            path: tilde(&path),
            text,
            missing: format!(
                "{} is written in the {} phase; there is none yet.",
                spec.file,
                app.phases.label(spec.written_in)
            ),
        }
    });
    let owner = task_id.clone().map(|t| (t, view.doc));
    if owner != app.doc_scroll_owner {
        app.doc_scroll = 0;
        app.doc_scroll_owner = owner;
    }

    crate::health::profile("doc", t0);
    let t0 = std::time::Instant::now();
    let preview = app.rhs_session().map(|idx| {
        let card = app.rhs_card().unwrap_or(idx);
        // The thread (with a reply read from the pane when the transcript
        // lacks it), then pi/Codex's on-screen queue, replies still being
        // delivered and replies just delivered, each shown once (see
        // App::rhs_chat_lines).
        let lines = app.rhs_chat_lines(idx);
        let s = &app.sessions[idx];
        let t = app.task_of(s);
        let lead = app.leads.get(&s.id);
        let proj = t.map(|r| r.project.as_str()).or(lead.map(String::as_str)).unwrap_or("default");
        let phase_lbl = if lead.is_some() {
            "Orchestrate".to_string()
        } else {
            t.map(|r| app.phases.label(&r.phase).to_string())
                .unwrap_or_else(|| app.phases.for_kind(IngestKind::Feature).label.clone())
        };
        let role = if lead.is_some() { "project orchestrator" } else { app.role_of(s).map(|r| r.as_str()).unwrap_or("orchestrator") };
        let status = app.status_of(s);
        let status_label = if let Some(target) = app.switching.get(&s.name) {
            Some(format!("Switching to {target}…"))
        } else if status == Status::Working {
            Some("Working…".into())
        } else if status == Status::Starting {
            Some("Starting… replies sent now are delivered once it is ready".into())
        } else if status == Status::Stopped {
            Some(crate::session::stopped_label(s.stopped.as_ref(), crate::session::unix_now()))
        } else if status == Status::Waiting {
            Some(if app.input_mode == InputMode::RhsReply {
                "Needs input: ↑↓ and Enter, or a number, to choose".into()
            } else {
                "Needs input: click here to answer with ↑↓ Enter or a number · Enter opens the session".into()
            })
        } else if status == Status::Failing {
            app.activity
                .get(&s.name)
                .and_then(|a| a.error.as_deref())
                .map(|e| format!("Failing: {e} · a reply tries again, /switch changes the model"))
        } else {
            s.folder_note.clone()
        };
        // Agents: orchestrator first, then workers in phase order,
        // numbered from the second agent of a role.
        let agent_list = app.rhs_agents();
        let mut seen: HashMap<&str, usize> = HashMap::new();
        let agents: Vec<kanban_view::AgentChip> = agent_list
            .iter()
            .map(|&j| {
                let r = app.role_of(&app.sessions[j]).map(|r| r.as_str()).unwrap_or("orchestrator");
                let n = seen.entry(r).or_insert(0);
                *n += 1;
                let label = if *n > 1 { format!("{r} {n}") } else { r.to_string() };
                kanban_view::AgentChip { label, status: app.status_of(&app.sessions[j]) }
            })
            .collect();
        let agent_sel = agent_list.iter().position(|&j| j == idx).unwrap_or(0);
        // Document tabs: one per phase document; the glyph is the combined
        // status of that phase's agents.
        let doc_tabs: Vec<kanban_view::RhsTab> = match &task_id {
            None => Vec::new(),
            Some(t) => crate::docs::DOCS
                .iter()
                .map(|spec| {
                    let sts: Vec<(String, Status)> = agent_list
                        .iter()
                        .filter(|&&j| app.role_of(&app.sessions[j]).unwrap_or(Role::Orchestrator).doc().key == spec.key)
                        .map(|&j| (String::new(), app.status_of(&app.sessions[j])))
                        .collect();
                    let status = sts.split_first().map(|(first, rest)| kanban_view::task_status(first.1, rest));
                    kanban_view::RhsTab { label: spec.tab_label(&app.phases), status, exists: app.doc_exists(&app.doc_path(t, spec)) }
                })
                .collect(),
        };
        let reply_to = format!("{} in {}", agents.get(agent_sel).map(|a| a.label.clone()).unwrap_or_else(|| role.to_string()), s.name);
        let held = app.rhs_hold.as_deref() == Some(app.sessions[card].id.as_str());
        let others = if idx == card { String::new() } else { format!(" · task: {}", app.sessions[card].display_title()) };
        let tag = match app.activity.get(&s.name).and_then(|a| a.remote.as_ref()) {
            Some(r) => format!("{} · {r}", s.tag()),
            None => s.tag(),
        };
        kanban_view::TaskPreview {
            title: app.sessions[card].display_title(),
            meta: panel_meta(proj, &phase_lbl, role, &tag, &s.name, &others, held),
            status,
            status_label,
            tick,
            lines,
            menu: if status == Status::Waiting { app.selected_menu().cloned() } else { None },
            agents,
            agent_sel,
            doc_sel: view.doc.min(crate::docs::DOCS.len() - 1),
            doc_open: app.focus_task.is_some() || (view.doc_open && doc_tabs.iter().any(|t| t.exists)),
            doc_tabs,
            doc: doc.clone(),
            reply_to,
            autopilot: task_id.as_ref().map(|t| app.autopilot.contains(t)),
            background: app.activity.get(&s.name).and_then(|a| a.background.clone()),
            queued_editable: app.rhs_has_queued(),
        }
    });
    // A project orchestrator that has not started: an empty chat whose
    // first message starts it.
    let preview = preview.or_else(|| {
        app.selected_unstarted_lead().map(|project| {
            let target = short_target(&app.phase_target(Some(&project), "plan"));
            kanban_view::TaskPreview {
                title: format!("{project} orchestrator"),
                meta: format!("{project} · Orchestrate · not started · {target}"),
                status: Status::Stopped,
                status_label: None,
                tick,
                lines: vec![kanban_view::PreviewLine {
                    kind: kanban_view::PreviewKind::Muted,
                    text: format!(
                        "The {project} orchestrator has not started. Type a message below to start it: it starts tasks for {project}, tracks them and tells you when one needs you."
                    ),
                }],
                menu: None,
                agents: Vec::new(),
                agent_sel: 0,
                doc_sel: 0,
                doc_open: false,
                doc_tabs: Vec::new(),
                doc: None,
                reply_to: format!("{project} orchestrator"),
                autopilot: None,
                background: None,
                queued_editable: false,
            }
        })
    });

    crate::health::profile("preview", t0);
    let t0 = std::time::Instant::now();
    let repo_label = match &app.repo {
        Some(r) => tilde(&r.root),
        None => tilde(&app.launch_dir),
    };
    let qq_count = app
        .sessions
        .iter()
        .filter(|s| !app.is_task(s) && !app.is_lead(s))
        .count();
    let placeholder = match app.input_mode {
        InputMode::Rename if app.rename_project.is_some() => "new project name".into(),
        InputMode::Rename => "new task title".into(),
        InputMode::NewProject => "new project name".into(),
        InputMode::Dispatch | InputMode::RhsReply | InputMode::DocFocus => {
            "Tell an orchestrator… (the classifier picks the project)  · /task starts a task".into()
        }
    };
    let arrows = if app.rhs_has_queued() {
        "↑ edits the queued messages · ↓ agent"
    } else {
        "↑↓ agent"
    };
    let footer = if let Some(status) = app.footer_status() {
        status
    } else if let Some(o) = &app.overlay {
        overlay_hint(o).into()
    } else if app.input_mode == InputMode::Rename {
        "rename — enter to save · esc to cancel".into()
    } else if app.input_mode == InputMode::NewProject {
        "new project — enter to create · esc to cancel".into()
    } else if app.input_mode == InputMode::DocFocus {
        if app.focus_task.is_some() {
            "documents — ↑↓ PgUp PgDn scroll · tab / shift+tab next / previous · esc back to the chat".into()
        } else {
            "documents — ↑↓ PgUp PgDn scroll · tab / shift+tab next / previous · shift+← chat · esc closes".into()
        }
    } else if app.focus_task.is_some()
        && (app.selected_menu().is_none() || !app.rhs_input.is_empty())
    {
        let esc = match app.rhs_esc_action() {
            EscAction::SendQueue => "esc interrupts and sends the queued messages",
            EscAction::Interrupt => "esc interrupts the agent",
            EscAction::Hold => "ctrl+g back to board",
            EscAction::Leave => "esc back to board",
        };
        format!("focus — enter sends to the {} · {arrows} · tab / shift+tab document · shift+→ documents · PgUp PgDn scroll · {esc}",
            app.rhs_session().and_then(|i| app.role_of(&app.sessions[i])).map(|r| r.as_str()).unwrap_or("orchestrator"))
    } else if app.input_mode == InputMode::RhsReply {
        if app.selected_menu().is_some() && app.rhs_input.is_empty() {
            if app.doc_shown() {
                "answering — ↑↓ move · enter selects · 1–9 picks · esc goes to the agent · ctrl+g closes the documents".into()
            } else {
                "answering — ↑↓ move · enter selects · 1–9 picks · esc goes to the agent · ctrl+g back to board".into()
            }
        } else if app.rhs_esc_action() == EscAction::SendQueue {
            "replying — enter to send · ↑ edits the queued messages · tab document · esc interrupts the agent and sends the queued messages".into()
        } else if app.rhs_esc_action() == EscAction::Interrupt {
            if app.doc_shown() {
                format!("replying — enter to send · {arrows} · tab / shift+tab document · esc interrupts the agent · shift+→ then esc closes the documents")
            } else {
                format!("replying — enter to send · {arrows} · tab / shift+tab document · shift+→ documents · esc interrupts the agent")
            }
        } else if app.rhs_esc_action() == EscAction::Hold {
            let next = if app.doc_shown() {
                "closes the documents"
            } else {
                "back to board"
            };
            format!(
                "replying — enter to send · {arrows} · tab / shift+tab document · ctrl+g {next}"
            )
        } else if app.doc_shown() {
            format!("replying — enter to send · {arrows} · tab / shift+tab document · shift+→ documents · esc closes the documents")
        } else {
            format!("replying — enter to send · {arrows} · tab / shift+tab document · ctrl+d documents · esc back to board")
        }
    } else {
        "↑↓←→ nav · Enter open · ctrl+f focus · < > doc tabs · opt+←→ move phase · ctrl+r rename · ctrl+s model · ctrl+p project · ctrl+o hidden · ? help".into()
    };

    let vm = kanban_view::KanbanViewModel {
        repo_label,
        new_build: app.new_build,
        qq_count,
        projects: app.projects.clone(),
        active_project: app.kanban_project.clone(),
        columns,
        hidden_chips,
        show_hidden: app.show_hidden,
        selected_phase: app.kanban_phase.clone(),
        selected_index: app.col_sel(),
        col_scroll: app.kanban_col_scroll.clone(),
        follow_selection: app.kanban_scrolled_off.as_ref() != Some(&app.selection_key()),
        rhs_pct: app.config.kanban_rhs_pct(),
        dragging_divider: app.dragging_divider,
        preview,
        preview_scroll: app.preview_scroll,
        rhs_focused: app.input_mode == InputMode::RhsReply,
        focus: app.focus_task.is_some(),
        rhs_hidden: app.rhs_hidden,
        doc_scroll: app.doc_scroll,
        doc_focused: app.input_mode == InputMode::DocFocus,
        rhs_input: app.rhs_input.replace('\n', "↵"),
        rhs_cursor: app.rhs_cursor,
        overlay: build_overlay(app),
        input: app.input.replace('\n', "↵"),
        cursor: app.cursor_pos,
        placeholder,
        footer,
    };

    crate::health::profile("footer", t0);
    let t0 = std::time::Instant::now();
    let layout = kanban_view::render(f.buffer_mut(), area, &vm);
    crate::health::profile("render", t0);
    f.set_cursor_position(layout.cursor);
    app.doc_scroll = app.doc_scroll.min(layout.doc_max_scroll);
    for v in &layout.column_views {
        app.kanban_col_scroll.insert(v.key.clone(), v.first);
        if v.key == app.kanban_phase && v.selected_visible {
            app.kanban_scrolled_off = None;
        }
    }
    app.kanban_drawn_selection = Some(app.selection_key());
    app.kanban_layout = layout;
}

fn backend_name(b: Backend) -> &'static str {
    match b {
        Backend::Claude => "Claude Code",
        Backend::Codex => "Codex",
        Backend::Pi => "pi",
    }
}

/// The chat's meta line: where the shown session lives and its tmux
/// session name, so the target of a reply is always on screen.
pub(crate) fn panel_meta(
    proj: &str,
    phase: &str,
    role: &str,
    tag: &str,
    name: &str,
    others: &str,
    held: bool,
) -> String {
    let off = if held { " · off the board" } else { "" };
    format!("{proj} · {phase} · {role} · {tag} · {name}{others}{off}")
}

#[cfg(test)]
mod tests {
    #[test]
    fn status_counts_counts_each_session_once() {
        use crate::agent_view::Status::*;
        let counts = |s: &[crate::agent_view::Status]| super::status_counts(s.iter().copied());
        assert_eq!(counts(&[]), "0 working · 0 ready");
        assert_eq!(counts(&[Stopped]), "0 working · 0 ready · 1 stopped");
        assert_eq!(
            counts(&[Working, Waiting, Failing, Starting, Ready, Ready, Stopped]),
            "1 working · 1 need input · 1 failing · 1 starting · 2 ready · 1 stopped"
        );
    }

    #[test]
    fn panel_meta_names_the_tmux_session() {
        let m = |held| {
            super::panel_meta(
                "Personal Site",
                "Orchestrate",
                "project orchestrator",
                "claude (opus)",
                "lead-personal-site",
                "",
                held,
            )
        };
        assert_eq!(
            m(false),
            "Personal Site · Orchestrate · project orchestrator · claude (opus) · lead-personal-site"
        );
        assert_eq!(
            m(true),
            "Personal Site · Orchestrate · project orchestrator · claude (opus) · lead-personal-site · off the board"
        );
    }

    #[test]
    fn lead_note_drops_zero_counts() {
        assert_eq!(super::lead_note(0, 0), None);
        assert_eq!(
            super::lead_note(1, 3).as_deref(),
            Some("1 need you · 3 running")
        );
        assert_eq!(super::lead_note(0, 2).as_deref(), Some("2 running"));
        assert_eq!(super::lead_note(2, 0).as_deref(), Some("2 need you"));
    }

    // An orchestrator that is generating with no tasks running had an orange
    // dot and the text `idle`. The card text describes tasks only, so it never
    // names the orchestrator's state, started or not.
    #[test]
    fn lead_card_note_never_names_orchestrator_state() {
        use super::lead_card_note;
        assert_eq!(lead_card_note(0, 0, true), "no tasks running");
        assert_eq!(lead_card_note(1, 3, true), "1 need you · 3 running");
        assert_eq!(lead_card_note(0, 0, false), "not started");
        assert_eq!(lead_card_note(0, 2, false), "2 running · not started");
        for (need, running) in [(0, 0), (1, 0), (0, 1), (2, 3)] {
            for started in [true, false] {
                let n = lead_card_note(need, running, started);
                assert!(!n.contains("idle") && !n.contains("working"), "{n}");
            }
        }
    }
}
