// keys.rs — key & mouse handling for Agent View and Kanban View,
// inline input modes (dispatch, rename, new project), plus tmux attach.

use std::io;

use crossterm::event::{self, KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, Clear, ClearType, EnterAlternateScreen,
};
use ratatui::layout::Rect;

use crate::app::*;
use crate::commands;
use crate::kanban_view::KanbanLayout;
use crate::line_edit;
use crate::message::paste_token;
use crate::session::{self, SessionState};

/// Ctrl+[, Ctrl+I and Ctrl+M as Esc, Tab and Enter, which is what they are
/// without the kitty protocol (keyboard.rs).
fn legacy_ctrl(key: event::KeyEvent) -> event::KeyEvent {
    let code = match key.code {
        KeyCode::Char('[') => KeyCode::Esc,
        KeyCode::Char('i') => KeyCode::Tab,
        KeyCode::Char('m') => KeyCode::Enter,
        _ => return key,
    };
    if key.modifiers != KeyModifiers::CONTROL {
        return key;
    }
    event::KeyEvent {
        code,
        modifiers: KeyModifiers::NONE,
        ..key
    }
}

/// Whether this key can be the line break of a paste without bracketed
/// paste: Enter in the bottom box with text typed and no overlay open. It
/// is one only if more input is already waiting.
pub(crate) fn may_be_pasted_enter(app: &App, key: &event::KeyEvent) -> bool {
    key.code == KeyCode::Enter
        && key.modifiers.is_empty()
        && app.input_mode == InputMode::Dispatch
        && !app.input.is_empty()
        && app.overlay.is_none()
}

pub(crate) fn handle_key(app: &mut App, key: event::KeyEvent) -> bool {
    let key = legacy_ctrl(key);
    app.sync_rhs_draft();
    // The user has moved on; a late outside-session scan must not jump the selection.
    app.pending_row = None;
    // Clear status message on any key press — it's transient.
    app.status_message.clear();
    // An open overlay covers the board, so it has the keys before any box.
    if handle_overlay_key(app, key) {
        return false;
    }

    // --- Inline modal input modes capture all keys ---
    if app.input_mode == InputMode::Rename {
        return handle_inline_key(app, key, |a| a.commit_rename(), |a| a.cancel_rename());
    }
    if app.input_mode == InputMode::NewProject {
        return handle_inline_key(app, key, |a| a.commit_new_project(), |a| a.cancel_rename());
    }
    if app.input_mode == InputMode::RhsReply {
        return handle_rhs_reply_key(app, key);
    }
    if app.input_mode == InputMode::DocFocus {
        return handle_doc_focus_key(app, key);
    }

    match app.mode {
        ViewMode::Agent => handle_agent_key(app, key),
        ViewMode::Kanban => handle_kanban_key(app, key),
    }
}

fn handle_inline_key(
    app: &mut App,
    key: event::KeyEvent,
    commit: impl FnOnce(&mut App),
    cancel: impl FnOnce(&mut App),
) -> bool {
    match key.code {
        KeyCode::Enter => commit(app),
        KeyCode::Esc => cancel(app),
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => cancel(app),
        _ => {
            if line_edit::apply(&mut app.input, &mut app.cursor_pos, key)
                == line_edit::Edit::NotHandled
            {
                match key.code {
                    KeyCode::Left => app.cursor_pos = app.cursor_pos.saturating_sub(1),
                    KeyCode::Right => {
                        app.cursor_pos = (app.cursor_pos + 1).min(app.input.chars().count())
                    }
                    _ => {}
                }
            }
        }
    }
    false
}

/// Keys while the document viewer has keyboard focus.
pub(crate) fn handle_doc_focus_key(app: &mut App, key: event::KeyEvent) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    match key.code {
        KeyCode::Char('c') if ctrl => return true,
        KeyCode::Up => scroll_doc(app, -1),
        KeyCode::Down => scroll_doc(app, 1),
        KeyCode::PageUp => scroll_doc(app, -8),
        KeyCode::PageDown => scroll_doc(app, 8),
        KeyCode::Home => app.doc_scroll = 0,
        KeyCode::Tab => app.cycle_doc(1),
        KeyCode::BackTab => app.cycle_doc(-1),
        // Esc closes the board's document viewer; in the focus view, where
        // the documents always show, it hands the keys back to the reply box.
        KeyCode::Esc if app.focus_task.is_none() => app.close_doc(),
        KeyCode::Esc => app.input_mode = InputMode::RhsReply,
        KeyCode::Left if shift => app.input_mode = InputMode::RhsReply,
        _ => {}
    }
    false
}

/// Backspace right after a paste token removes the whole token; false when
/// the cursor is not after one.
pub(crate) fn delete_token(input: &mut String, cursor: &mut usize, pastes: &[String]) -> bool {
    let end = input
        .char_indices()
        .nth(*cursor)
        .map_or(input.len(), |(i, _)| i);
    let Some(token) = pastes
        .iter()
        .enumerate()
        .map(|(i, t)| paste_token(i + 1, t))
        .find(|token| input[..end].ends_with(token.as_str()))
    else {
        return false;
    };
    input.replace_range(end - token.len()..end, "");
    *cursor -= token.chars().count();
    true
}

pub(crate) fn handle_rhs_reply_key(app: &mut App, key: event::KeyEvent) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    match key.code {
        // Answering a menu with nothing typed: Esc goes to the agent (e.g. to
        // dismiss a Claude Code question); Ctrl+G leaves the reply box.
        KeyCode::Esc if app.rhs_input.is_empty() && app.selected_menu().is_some() => {
            app.send_menu_escape()
        }
        KeyCode::Esc => app.rhs_escape(),
        KeyCode::Char('g') if ctrl => app.rhs_leave(),
        KeyCode::Char('c') if ctrl => return true,
        // D would be typed into the box: Ctrl+D opens the document viewer.
        KeyCode::Char('d') if ctrl => app.open_doc(),
        // Into the document viewer, when it is on screen.
        KeyCode::Right if shift && app.rhs_input.is_empty() => {
            if app.doc_shown() {
                app.input_mode = InputMode::DocFocus;
            }
        }
        // Answering a menu with nothing typed: keys drive the agent's menu.
        KeyCode::Up if app.rhs_input.is_empty() && app.selected_menu().is_some() => {
            app.send_menu_key("Up");
        }
        KeyCode::Down if app.rhs_input.is_empty() && app.selected_menu().is_some() => {
            app.send_menu_key("Down");
        }
        KeyCode::Left if app.rhs_input.is_empty() && app.selected_menu().is_some() => {
            app.send_menu_key("Left");
        }
        KeyCode::Right if app.rhs_input.is_empty() && app.selected_menu().is_some() => {
            app.send_menu_key("Right");
        }
        KeyCode::Tab if app.rhs_input.is_empty() && app.selected_menu().is_some() => {
            app.send_menu_key("Tab");
        }
        // The document viewer's tabs.
        KeyCode::Tab => app.cycle_doc(1),
        KeyCode::BackTab => app.cycle_doc(-1),
        // Messages queued for the agent: Up takes them back to edit, as in
        // Claude Code. With nothing queued, Up and Down choose the agent.
        KeyCode::Up if app.rhs_input.is_empty() && app.rhs_has_queued() => app.pull_back_queued(),
        // The agent the chat shows.
        KeyCode::Up if app.rhs_input.is_empty() => app.cycle_agent(-1),
        KeyCode::Down if app.rhs_input.is_empty() => app.cycle_agent(1),
        KeyCode::Enter if app.rhs_input.trim().is_empty() && app.selected_menu().is_some() => {
            app.send_menu_key("Enter");
        }
        KeyCode::Enter => {
            // Nothing typed: open the session, as Enter does from the
            // bottom box (e.g. to answer a question the agent is showing).
            if app.rhs_input.trim().is_empty() {
                if let Some(idx) = app.rhs_session() {
                    // The focus view stays open around the visit.
                    if app.focus_task.is_none() {
                        app.cancel_rhs_reply();
                    }
                    open_session_idx(app, idx);
                }
            } else {
                app.send_rhs_reply();
            }
        }
        KeyCode::PageUp => scroll_panel(app, -8),
        KeyCode::PageDown => scroll_panel(app, 8),
        // A digit in an empty reply box picks that option in the menu the
        // task is waiting on.
        KeyCode::Char(c @ '1'..='9')
            if app.rhs_input.is_empty() && app.selected_menu().is_some() =>
        {
            app.answer_menu(c)
        }
        _ => {
            if key.code == KeyCode::Backspace
                && !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
                && delete_token(&mut app.rhs_input, &mut app.rhs_cursor, &app.rhs_pastes)
            {
                return false;
            }
            if line_edit::apply(&mut app.rhs_input, &mut app.rhs_cursor, key)
                == line_edit::Edit::NotHandled
            {
                match key.code {
                    KeyCode::Left => app.rhs_cursor = app.rhs_cursor.saturating_sub(1),
                    KeyCode::Right => {
                        app.rhs_cursor = (app.rhs_cursor + 1).min(app.rhs_input.chars().count())
                    }
                    _ => {}
                }
            }
        }
    }
    false
}

/// Scroll by `lines` (down is positive): the document when it has keyboard
/// focus, else the conversation (whose scroll counts up from the bottom).
pub(crate) fn scroll_panel(app: &mut App, lines: isize) {
    if app.input_mode == InputMode::DocFocus {
        scroll_doc(app, lines);
    } else {
        scroll_convo(app, lines);
    }
}

fn scroll_doc(app: &mut App, lines: isize) {
    app.doc_scroll = (app.doc_scroll as isize + lines).max(0) as usize;
    app.doc_scroll = app.doc_scroll.min(app.kanban_layout.doc_max_scroll);
}

fn scroll_convo(app: &mut App, lines: isize) {
    app.preview_scroll = (app.preview_scroll as isize - lines).max(0) as usize;
}

fn inside(r: ratatui::layout::Rect, col: u16, row: u16) -> bool {
    col >= r.x && col < r.right() && row >= r.y && row < r.bottom()
}

/// Whether (col, row) grabs the Kanban divider (drag to resize).
fn on_divider(lay: &KanbanLayout, col: u16, row: u16) -> bool {
    lay.divider_x.is_some_and(|dx| {
        (col as i32 - dx as i32).abs() <= 1
            && row >= lay.board_area.y
            && row < lay.board_area.bottom()
    })
}

/// Drag-to-copy (selection.rs). Runs before the click handling and never
/// consumes the event: a press still clicks, a drag that barely moved
/// stays a click, a real drag highlights and on release copies.
fn track_selection(app: &mut App, mouse: &MouseEvent) {
    let (col, row) = (mouse.column, mouse.row);
    let board = app.mode == ViewMode::Kanban && app.overlay.is_none();
    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            app.selection = None;
            if board && on_divider(&app.kanban_layout, col, row) {
                return;
            }
            let screen =
                app.frames
                    .current()
                    .map(|b| b.area)
                    .unwrap_or(Rect::new(0, 0, u16::MAX, u16::MAX));
            let region = if board {
                crate::selection::region_at(&app.kanban_layout, col, row, screen)
            } else {
                screen
            };
            let mut sel = crate::selection::Selection::new(col, row, region);
            // The press may redraw the screen (a click opens the panel or
            // scrolls a column): the drag selects in the frame pressed on.
            sel.frozen = app.frames.current().map(crate::selection::freeze);
            app.selection = Some(sel);
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            if let Some(s) = app.selection.as_mut().filter(|s| !s.released) {
                s.drag_to(col, row);
            }
        }
        MouseEventKind::Up(MouseButton::Left) => {
            let Some(s) = app.selection.as_mut().filter(|s| !s.released) else {
                return;
            };
            if s.is_click() {
                app.selection = None;
                return;
            }
            s.released = true;
            if let Some(buf) = s.frozen.as_ref().or(app.frames.current()) {
                let text = crate::selection::selected_text(buf, s);
                if !text.trim().is_empty() {
                    app.clipboard_out = Some(text);
                }
            }
        }
        MouseEventKind::Down(_)
        | MouseEventKind::ScrollUp
        | MouseEventKind::ScrollDown
        | MouseEventKind::ScrollLeft
        | MouseEventKind::ScrollRight => app.selection = None,
        _ => {}
    }
}

/// Mouse handling (Kanban divider drag-to-resize, card/tab click, RHS focus & scroll).
pub(crate) fn handle_mouse(app: &mut App, mouse: MouseEvent) {
    track_selection(app, &mouse);
    if app.mode != ViewMode::Kanban || app.overlay.is_some() {
        app.dragging_divider = false;
        return;
    }
    let col = mouse.column;
    let row = mouse.row;
    let lay = app.kanban_layout.clone();

    // The wheel scrolls what it is over: the document, the conversation or a column.
    if matches!(
        mouse.kind,
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
    ) {
        let down = if mouse.kind == MouseEventKind::ScrollDown {
            3
        } else {
            -3
        };
        if lay.doc_area.width > 0 && inside(lay.doc_area, col, row) {
            scroll_doc(app, down);
            return;
        }
        if lay.convo_area.width > 0 && inside(lay.convo_area, col, row) {
            scroll_convo(app, down);
            return;
        }
        if let Some(v) = lay.column_views.iter().find(|v| inside(v.rect, col, row)) {
            app.scroll_column(&v.key, down.signum());
            return;
        }
    }
    if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
        if lay.doc_close.is_some_and(|r| inside(r, col, row)) {
            if app.focus_task.is_some() {
                app.close_focus();
            } else {
                app.close_doc();
            }
            return;
        }
        if lay.mode_chip.is_some_and(|r| inside(r, col, row)) {
            app.toggle_mode();
            return;
        }
        if lay.chat_close.is_some_and(|r| inside(r, col, row)) {
            app.close_rhs();
            return;
        }
        if let Some(&(_, i)) = lay.rhs_agents.iter().find(|(r, _)| inside(*r, col, row)) {
            if let Some(&a) = app.rhs_agents().get(i) {
                app.select_agent(a);
            }
            app.input_mode = InputMode::RhsReply;
            return;
        }
        if let Some(&(_, i)) = lay.rhs_tabs.iter().find(|(r, _)| inside(*r, col, row)) {
            app.select_doc(i);
            return;
        }
        if lay.doc_area.width > 0 && inside(lay.doc_area, col, row) {
            app.input_mode = InputMode::DocFocus;
            return;
        }
        if lay.convo_area.width > 0 && inside(lay.convo_area, col, row) {
            app.input_mode = InputMode::RhsReply;
            return;
        }
        // The focus view has no board: a click anywhere keeps the reply box.
        if app.focus_task.is_some() {
            app.input_mode = InputMode::RhsReply;
            return;
        }
    }

    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            if on_divider(&lay, col, row) {
                app.dragging_divider = true;
                return;
            }
            if lay
                .hidden_chip
                .is_some_and(|r| col >= r.x && col < r.right() && row >= r.y && row < r.bottom())
            {
                app.toggle_hidden();
                return;
            }
            if let Some((_, phase)) = lay
                .column_models
                .iter()
                .find(|(r, _)| col >= r.x && col < r.right() && row >= r.y && row < r.bottom())
            {
                app.open_phase_model_picker(phase);
                return;
            }
            for (rect, proj) in &lay.project_tabs {
                if col >= rect.x && col < rect.right() && row >= rect.y && row < rect.bottom() {
                    app.follow_pending = None;
                    app.input_mode = InputMode::Dispatch;
                    app.kanban_project = proj.clone();
                    app.reset_columns();
                    return;
                }
            }
            for (rect, phase, idx) in &lay.cards {
                if col >= rect.x && col < rect.right() && row >= rect.y && row < rect.bottom() {
                    app.follow_pending = None;
                    app.kanban_phase = phase.clone();
                    app.set_col_sel(phase, *idx);
                    app.preview_scroll = 0;
                    app.focus_orchestrator_reply();
                    return;
                }
            }
            if col >= lay.rhs_area.x
                && col < lay.rhs_area.right()
                && row >= lay.rhs_area.y
                && row < lay.rhs_area.bottom()
            {
                app.start_rhs_reply();
                return;
            }
            // Clicking anywhere outside the RHS panel returns focus to the bottom box.
            app.input_mode = InputMode::Dispatch;
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            if app.dragging_divider && lay.total_area.width > 0 {
                let rhs_w = lay.total_area.right().saturating_sub(col);
                let pct = ((rhs_w as u32 * 100) / lay.total_area.width as u32).clamp(20, 75) as u16;
                app.config.kanban_rhs_pct = Some(pct);
            }
        }
        MouseEventKind::Up(MouseButton::Left) => {
            if app.dragging_divider {
                app.dragging_divider = false;
                let pct = app.config.kanban_rhs_pct;
                app.update_config(|c| c.kanban_rhs_pct = pct);
            }
        }
        MouseEventKind::ScrollUp
            if col >= lay.rhs_area.x
                && col < lay.rhs_area.right()
                && row >= lay.rhs_area.y
                && row < lay.rhs_area.bottom() =>
        {
            app.preview_scroll = app.preview_scroll.saturating_add(3);
        }
        MouseEventKind::ScrollDown
            if col >= lay.rhs_area.x
                && col < lay.rhs_area.right()
                && row >= lay.rhs_area.y
                && row < lay.rhs_area.bottom() =>
        {
            app.preview_scroll = app.preview_scroll.saturating_sub(3);
        }
        _ => {}
    }
}

/// Keys while an overlay is open. Returns true if the key was consumed.
pub(crate) fn handle_overlay_key(app: &mut App, key: event::KeyEvent) -> bool {
    let Some(overlay) = app.overlay.take() else {
        return false;
    };
    let mut p = match overlay {
        Overlay::Picker(p) => p,
        Overlay::Bug { title, body } => {
            match key.code {
                KeyCode::Enter => {
                    app.status_message = match commands::file_bug(&title, &body) {
                        Ok(url) => format!("Filed {url}"),
                        Err(e) => format!("gh issue create failed: {e}"),
                    };
                }
                KeyCode::Esc => app.status_message = "Bug report not filed".into(),
                _ => app.overlay = Some(Overlay::Bug { title, body }),
            }
            return true;
        }
        // Shortcut list and answers: any key closes them.
        _ => return true,
    };
    let n = p.visible().len();
    match key.code {
        KeyCode::Esc => return true,
        KeyCode::Enter => {
            app.apply_pick(p);
            return true;
        }
        KeyCode::Up if n > 0 => p.selected = (p.selected + n - 1) % n,
        KeyCode::Down if n > 0 => p.selected = (p.selected + 1) % n,
        KeyCode::Backspace => {
            p.filter.pop();
            p.selected = 0;
        }
        // Number keys pick directly, like Claude Code's /model.
        KeyCode::Char(c @ '1'..='9') if p.filter.is_empty() && (c as usize - '0' as usize) <= n => {
            p.selected = c as usize - '1' as usize;
            app.apply_pick(p);
            return true;
        }
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return true,
        KeyCode::Char(c)
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            p.filter.push(c);
            p.selected = 0;
        }
        _ => {}
    }
    app.overlay = Some(Overlay::Picker(p));
    true
}

fn open_session_idx(app: &mut App, idx: usize) {
    if matches!(
        app.sessions[idx].state,
        SessionState::Completed | SessionState::Failed
    ) {
        app.status_message = app.resume_session(idx);
    } else if app.sessions[idx].state == SessionState::Initializing {
        app.status_message = format!("{} is still starting…", app.sessions[idx].name);
    } else {
        let name = app.sessions[idx].name.clone();
        attach_to_session(&name, &mut app.status_message);
        app.needs_clear = true;
        app.activity_scanned = None;
    }
}

pub(crate) fn open_selected(app: &mut App) {
    match app.selected_row() {
        Some(RowRef::Session(idx)) => open_session_idx(app, idx),
        Some(RowRef::External(_)) => app.import_resume(),
        Some(RowRef::Group(b)) => {
            let c = app.is_collapsed(b);
            app.set_collapsed(b, !c);
        }
        None => {}
    }
}

pub(crate) fn handle_kanban_key(app: &mut App, key: event::KeyEvent) -> bool {
    let empty = app.input.is_empty();
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    // Ctrl+D opens the document viewer even with a prompt typed.
    if ctrl && key.code == KeyCode::Char('d') {
        app.open_doc();
        return false;
    }

    // Option+← / Option+→ (including macOS Meta+b / Meta+f) moves the
    // selected task between phases when not editing a prompt.
    if empty && alt {
        match key.code {
            KeyCode::Left | KeyCode::Char('b') => {
                app.kanban_move_task_phase(-1);
                return false;
            }
            KeyCode::Right | KeyCode::Char('f') => {
                app.kanban_move_task_phase(1);
                return false;
            }
            _ => {}
        }
    }

    if ctrl {
        if key.code != KeyCode::Char('x') {
            app.pending_delete = None;
        }
        match key.code {
            KeyCode::Char('c') => return true,
            KeyCode::Char('s') => {
                app.open_switch_picker();
                return false;
            }
            KeyCode::Char('f') => {
                app.open_focus();
                return false;
            }
            KeyCode::Char('p') => {
                app.open_move_project_picker();
                return false;
            }
            KeyCode::Char('n') => {
                app.start_new_project();
                return false;
            }
            // Show or hide hidden columns (Done), with or without a prompt.
            KeyCode::Char('o') => {
                app.toggle_hidden();
                return false;
            }
            KeyCode::Char('r') => {
                app.start_board_rename();
                return false;
            }
            KeyCode::Char('x') => {
                if app.selected().is_some() {
                    app.handle_delete_key_agent();
                } else {
                    app.status_message = "Select a task to delete".into();
                }
                return false;
            }
            _ => {}
        }
    }

    app.pending_delete = None;

    // Single-key shortcuts when the prompt is empty.
    if empty && !ctrl {
        match key.code {
            KeyCode::Char('?') => {
                app.overlay = Some(Overlay::Help);
                return false;
            }
            KeyCode::Char('[') => {
                app.resize_kanban_rhs(4);
                return false;
            }
            KeyCode::Char('<') => {
                app.cycle_doc(-1);
                return false;
            }
            KeyCode::Char('>') => {
                app.cycle_doc(1);
                return false;
            }
            KeyCode::Char(']') => {
                app.resize_kanban_rhs(-4);
                return false;
            }
            KeyCode::Char(c @ '1'..='9') => {
                let idx = (c as usize) - ('1' as usize);
                if idx == 0 {
                    app.kanban_project = None;
                    app.reset_columns();
                    return false;
                } else if let Some(proj) = app.projects.get(idx - 1).cloned() {
                    app.kanban_project = Some(proj);
                    app.reset_columns();
                    return false;
                }
            }
            _ => {}
        }
    }

    if line_edit::apply(&mut app.input, &mut app.cursor_pos, key) != line_edit::Edit::NotHandled {
        return false;
    }

    match key.code {
        KeyCode::Esc => app.clear_input(),
        KeyCode::Tab => {
            app.mode = ViewMode::Agent;
            app.clear_input();
        }
        KeyCode::Up if key.modifiers.contains(KeyModifiers::SHIFT) => app.kanban_page_row(-1),
        KeyCode::Down if key.modifiers.contains(KeyModifiers::SHIFT) => app.kanban_page_row(1),
        KeyCode::Up => app.kanban_move_row(-1),
        KeyCode::Down => app.kanban_move_row(1),
        KeyCode::Left => {
            if empty {
                app.kanban_move_col(-1);
            } else if app.cursor_pos > 0 {
                app.cursor_pos -= 1;
            }
        }
        KeyCode::Right => {
            if empty {
                app.kanban_move_col(1);
            } else if app.cursor_pos < app.input.chars().count() {
                app.cursor_pos += 1;
            }
        }
        KeyCode::PageUp => scroll_panel(app, -8),
        KeyCode::PageDown => scroll_panel(app, 8),
        KeyCode::Enter => {
            if app.input.trim().is_empty() {
                app.end_hold();
                if let Some(idx) = app.kanban_selected() {
                    open_session_idx(app, idx);
                } else if app.selected_unstarted_lead().is_some() {
                    // Nothing to open yet: type its first message.
                    app.focus_orchestrator_reply();
                }
            } else {
                app.dispatch_new();
            }
        }
        _ => {}
    }
    false
}

pub(crate) fn handle_agent_key(app: &mut App, key: event::KeyEvent) -> bool {
    // Letters always go into the prompt (a prompt may start with any
    // letter); shortcuts use Ctrl, like Claude Code's agents view. The one
    // exception is `?` on an empty prompt.
    let empty = app.input.is_empty();
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if ctrl {
        match key.code {
            KeyCode::Char('r') => {
                app.start_session_rename();
                return false;
            }
            KeyCode::Char('s') => {
                app.open_switch_picker();
                return false;
            }
            KeyCode::Char('p') => {
                app.toggle_pin();
                return false;
            }
            KeyCode::Char('f') => {
                app.open_fork_picker();
                return false;
            }
            KeyCode::Char('x') => {
                if app.selected().is_some() {
                    app.handle_delete_key_agent();
                } else {
                    app.status_message = "Select one of your sessions to delete".into();
                }
                return false;
            }
            _ => {}
        }
    }
    if let (true, Some(RowRef::Group(b))) = (empty, app.selected_row()) {
        match key.code {
            KeyCode::Left => {
                app.set_collapsed(b, true);
                return false;
            }
            KeyCode::Right => {
                app.set_collapsed(b, false);
                return false;
            }
            _ => {}
        }
    }
    if empty {
        if let KeyCode::Char('?') = key.code {
            app.overlay = Some(Overlay::Help);
            return false;
        }
    }
    // Tab completes a slash command while typing one.
    if key.code == KeyCode::Tab && app.input.starts_with('/') && !app.input.contains(' ') {
        if let Some((cmd, _)) = SLASH_COMMANDS
            .iter()
            .find(|(c, _)| c.starts_with(app.input.as_str()))
        {
            app.input = format!("{cmd} ");
            app.cursor_pos = app.input.chars().count();
        }
        return false;
    }
    // Any key other than Ctrl+X cancels a pending delete.
    app.pending_delete = None;
    if ctrl && key.code == KeyCode::Char('c') {
        return true;
    }
    if key.code == KeyCode::Backspace
        && !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        && delete_token(&mut app.input, &mut app.cursor_pos, &app.pastes)
    {
        return false;
    }
    // Typing and line editing (Ctrl+W, Option+Delete, Ctrl+U, Ctrl+A/E, ...).
    if line_edit::apply(&mut app.input, &mut app.cursor_pos, key) != line_edit::Edit::NotHandled {
        return false;
    }
    match key.code {
        KeyCode::Esc => app.clear_input(),
        KeyCode::Tab => {
            app.mode = ViewMode::Kanban;
            app.clear_input();
        }
        KeyCode::Up => app.move_up(),
        KeyCode::Down => app.move_down(),
        KeyCode::Enter => {
            if app.input.trim().is_empty() {
                open_selected(app);
            } else {
                app.dispatch_new();
            }
        }
        KeyCode::Left => {
            if app.cursor_pos > 0 {
                app.cursor_pos -= 1;
            }
        }
        KeyCode::Right => {
            if app.cursor_pos < app.input.chars().count() {
                app.cursor_pos += 1;
            } else if app.input.trim().is_empty() {
                open_selected(app);
            }
        }
        _ => {}
    }
    false
}

pub(crate) fn attach_to_session(name: &str, status_message: &mut String) {
    // The kitty protocol stays on, so Option+Delete keeps its modifier.
    // Without tmux's bindings for it Esc would be lost: turn it off then.
    if !session::bind_attach_keys() {
        crate::keyboard::suspend(&mut io::stdout()).ok();
    }
    // Disable mouse capture while tmux owns the terminal; re-enable on return.
    execute!(io::stdout(), event::DisableMouseCapture).ok();
    disable_raw_mode().ok();

    session::session_look(name);
    crate::health::phase(crate::health::ATTACHED);
    let status = crate::tmux::cmd(["attach", "-t", name])
        .env("TERM", "xterm-256color")
        .status();

    enable_raw_mode().ok();
    execute!(
        io::stdout(),
        EnterAlternateScreen,
        event::EnableBracketedPaste,
        event::EnableMouseCapture,
        Clear(ClearType::All)
    )
    .ok();
    crate::keyboard::resume(&mut io::stdout()).ok();

    match status {
        Ok(s) if !s.success() => {
            *status_message = format!("Session '{name}' not found or ended");
        }
        Err(e) => {
            *status_message = format!("tmux attach failed: {e}");
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;

    #[test]
    fn legacy_ctrl_keys_keep_their_meaning() {
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        for (c, code) in [
            ('[', KeyCode::Esc),
            ('i', KeyCode::Tab),
            ('m', KeyCode::Enter),
        ] {
            assert_eq!(
                legacy_ctrl(ctrl(c)),
                KeyEvent::new(code, KeyModifiers::NONE)
            );
        }
        assert_eq!(legacy_ctrl(ctrl('w')), ctrl('w'));
        let plain = KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE);
        assert_eq!(legacy_ctrl(plain), plain);
    }
}
