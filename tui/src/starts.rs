// starts.rs — sessions are started on a thread of their own, since git can
// take long; the main loop shows the progress and applies the result.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::Instant;

use crate::app::{App, InputMode, ReplyOrigin, ViewMode};
use crate::message::Message;
use crate::session::{self, Session};
use crate::spawn;

/// Where the text that asked for a start goes back to when it fails.
pub(crate) enum Typed {
    Bar(Message),
    Reply(ReplyOrigin),
}

/// What the user looks at; unchanged means they wait for the new session.
#[derive(PartialEq)]
struct Place {
    mode: ViewMode,
    input_mode: InputMode,
    /// The selected session's id.
    selected: Option<String>,
    project: Option<String>,
    phase: String,
}

/// A session being started on a thread.
pub(crate) struct Starting {
    name: String,
    what: String,
    since: Instant,
    place: Place,
    /// The prompt bar's and the reply box's text once the command that asked
    /// for the start is cleared; None until then.
    boxes: Option<(String, String)>,
    typed: Option<Typed>,
    to_board: bool,
}

pub(crate) struct StartDone {
    pub name: String,
    pub result: Result<Started, String>,
}

/// A started and saved session, and what the status line says about it.
pub(crate) struct Started {
    pub session: Session,
    pub said: String,
}

/// What to start: see `App::start_on_thread`.
pub(crate) struct Start {
    /// Unique among the running starts.
    pub name: String,
    /// The progress line, without its seconds.
    pub what: String,
    pub typed: Option<Typed>,
    /// Show the new session on the board, whatever view is open.
    pub to_board: bool,
}

/// Start the agent of `sess` and save it; on failure the worktree made for it
/// is removed.
pub(crate) fn launch(sess: &Session) -> Result<(), String> {
    session::spawn(sess).map_err(|e| {
        sess.discard_new_worktree(format!("{} spawn failed: {e}", sess.backend.as_str()))
    })?;
    session::save_session(sess);
    Ok(())
}

pub(crate) fn with_warnings(said: String, warnings: &[String]) -> String {
    if warnings.is_empty() {
        said
    } else {
        format!("{said} — {}", warnings.join("; "))
    }
}

impl App {
    /// The prompt bar's text, to put back when what it starts fails.
    pub(crate) fn typed_in_bar(&self) -> Option<Typed> {
        let blank = self.input.trim().is_empty();
        (!blank).then(|| Typed::Bar(Message::from_box(&self.input, &self.pastes)))
    }

    pub(crate) fn is_starting(&self, name: &str) -> bool {
        self.starting.iter().any(|s| s.name == name)
    }

    fn place(&self) -> Place {
        Place {
            mode: self.mode,
            input_mode: self.input_mode,
            selected: self.selected().map(|i| self.sessions[i].id.clone()),
            project: self.kanban_project.clone(),
            phase: self.kanban_phase.clone(),
        }
    }

    /// Run `work`, which starts and saves a session, on a new thread;
    /// `finish_starts` applies its result. False when one of that name is
    /// already starting.
    pub(crate) fn start_on_thread(
        &mut self,
        start: Start,
        work: impl FnOnce() -> Result<Started, String> + Send + 'static,
    ) -> bool {
        let name = start.name;
        if self.is_starting(&name) {
            self.status_message = format!("{name} is already starting");
            return false;
        }
        self.starting.push(Starting {
            name: name.clone(),
            what: start.what,
            since: Instant::now(),
            place: self.place(),
            boxes: None,
            typed: start.typed,
            to_board: start.to_board,
        });
        self.status_message.clear();
        let tx = self.starts_tx.clone();
        std::thread::spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(work))
                .unwrap_or_else(|_| Err("orchestra crashed while starting it".into()));
            let _ = tx.send(StartDone { name, result });
        });
        true
    }

    fn take_starting(&mut self, name: &str) -> Option<Starting> {
        let i = self.starting.iter().position(|s| s.name == name)?;
        Some(self.starting.remove(i))
    }

    /// Apply finished starts (called every frame).
    pub(crate) fn finish_starts(&mut self) {
        // The bottom input holds a name being edited: wait until it is free.
        if matches!(self.input_mode, InputMode::Rename | InputMode::NewProject) {
            return;
        }
        for s in self.starting.iter_mut().filter(|s| s.boxes.is_none()) {
            s.boxes = Some((self.input.clone(), self.rhs_input.clone()));
        }
        while let Ok(done) = self.starts_rx.try_recv() {
            let Some(starting) = self.take_starting(&done.name) else {
                continue;
            };
            // Before the new session joins the lists, which can move rows.
            let place = self.place();
            let row = self.row_id();
            self.reload_tasks();
            self.projects = self.db.list_projects();
            self.activity_scanned = None;
            match done.result {
                Ok(started) => {
                    if let Some(idx) = self.add_started(started) {
                        self.select_row_id(row);
                        self.follow_started(idx, &starting, place);
                    }
                }
                Err(e) => {
                    self.status_message = e;
                    self.give_back(starting.typed);
                }
            }
        }
    }

    /// Put a started session on the lists; None when it was deleted already.
    fn add_started(&mut self, started: Started) -> Option<usize> {
        let id = started.session.id.clone();
        // As saved now: it may have its title already.
        let Some(saved) = spawn::find_session(&id) else {
            self.status_message = format!(
                "'{}' was deleted while it started",
                started.session.display_title()
            );
            return None;
        };
        self.status_message = started.said;
        // The poller may have added it already.
        let known = self.sessions.iter().position(|s| s.id == id);
        Some(known.unwrap_or_else(|| {
            self.sessions.push(saved);
            self.sessions.len() - 1
        }))
    }

    /// Select the started session `idx`, unless the user went elsewhere or
    /// typed something meanwhile.
    fn follow_started(&mut self, idx: usize, starting: &Starting, mut place: Place) {
        // In an empty list the poller's new entry is selected by itself.
        if place.selected.as_ref() == Some(&self.sessions[idx].id) {
            place.selected = starting.place.selected.clone();
        }
        let same_boxes = starting
            .boxes
            .as_ref()
            .is_some_and(|(bar, reply)| *bar == self.input && *reply == self.rhs_input);
        if place == starting.place && same_boxes && self.overlay.is_none() {
            self.show_started(idx, starting.to_board);
        }
    }

    fn show_started(&mut self, idx: usize, to_board: bool) {
        self.list_state.select(Some(idx));
        self.select_session(idx);
        if to_board {
            self.mode = ViewMode::Kanban;
        }
        if self.mode == ViewMode::Kanban {
            self.select_on_board(idx);
        }
        self.preview_scroll = 0;
    }

    /// Put the text of a failed start back where it was typed.
    fn give_back(&mut self, typed: Option<Typed>) {
        match typed {
            Some(Typed::Bar(m)) => {
                self.keep_in_bar(&m);
                self.status_message.push_str(" — it is back in the prompt");
            }
            // Without its session no reply box would show the text.
            Some(Typed::Reply(o)) if !self.sessions.iter().any(|s| s.id == o.sid) => {
                self.give_back(Some(Typed::Bar(o.text)));
            }
            Some(Typed::Reply(o)) => {
                self.restore_rhs_text(o.sid, &o.text);
                self.status_message
                    .push_str(" — it is back in the reply box");
            }
            None => {}
        }
    }

    /// The oldest running start, for the footer.
    pub(crate) fn starting_line(&self) -> Option<String> {
        let editing = matches!(self.input_mode, InputMode::Rename | InputMode::NewProject);
        if editing || self.overlay.is_some() {
            return None;
        }
        let s = self.starting.first()?;
        let more = match self.starting.len() - 1 {
            0 => String::new(),
            k => format!(" (+{k} more)"),
        };
        Some(format!(
            "{}… {} s{more}",
            s.what,
            s.since.elapsed().as_secs()
        ))
    }

    /// The status message and the running starts; None when there are neither.
    pub(crate) fn footer_status(&self) -> Option<String> {
        let status = Some(self.status_message.clone()).filter(|s| !s.is_empty());
        let parts: Vec<String> = status.into_iter().chain(self.starting_line()).collect();
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    /// On quitting, with the terminal back in the shell's hands: a start cut
    /// off half-way would leave a worktree without a session.
    pub(crate) fn wait_for_starts(&mut self) {
        use std::io::Write;
        if self.starting.is_empty() {
            return;
        }
        // The terminal may be gone; the starts still have to finish.
        let say = |line: String| {
            let _ = writeln!(std::io::stdout(), "{line}");
        };
        let what: Vec<&str> = self.starting.iter().map(|s| s.what.as_str()).collect();
        say(format!(
            "Waiting for {} session(s) to start: {} (Ctrl+C stops waiting)",
            what.len(),
            what.join(", ")
        ));
        while !self.starting.is_empty() {
            let Ok(done) = self.starts_rx.recv() else {
                return;
            };
            let starting = self.take_starting(&done.name);
            match done.result {
                Ok(started) => say(started.said),
                Err(e) => {
                    say(e);
                    match starting.and_then(|s| s.typed) {
                        Some(Typed::Bar(m)) => say(m.plain()),
                        Some(Typed::Reply(o)) => say(o.text.plain()),
                        None => {}
                    }
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::app::tests::{board_app, select_in_plan};
    use crate::paths;
    use crate::session::Backend;
    use std::time::Duration;

    /// Apply finished starts until none is left.
    pub(crate) fn settle(app: &mut App) {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            app.finish_starts();
            if app.starting.is_empty() {
                return;
            }
            assert!(Instant::now() < end, "a start did not finish");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn start(name: &str, typed: Option<Typed>) -> Start {
        Start {
            name: name.into(),
            what: format!("Starting “{name}”"),
            typed,
            to_board: false,
        }
    }

    fn fail(app: &mut App, typed: Typed) {
        assert!(app.start_on_thread(start("x", Some(typed)), || Err("no luck".into())));
        settle(app);
    }

    /// A saved session; its folder is removed when this is dropped.
    struct Saved(Session);

    impl Saved {
        fn new(name: &str) -> Saved {
            let name = session::generate_name(name);
            let s = Session::new(name, "p".into(), "/tmp".into(), Backend::Pi);
            session::save_session(&s);
            Saved(s)
        }

        fn started(&self) -> Result<Started, String> {
            Ok(Started {
                session: self.0.clone_for_read(),
                said: "Started it".into(),
            })
        }
    }

    impl Drop for Saved {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(paths::sessions_dir().join(&self.0.name));
        }
    }

    fn selected_id(app: &App) -> Option<&str> {
        app.selected().map(|i| app.sessions[i].id.as_str())
    }

    #[test]
    fn a_start_does_not_hold_the_ui_thread() {
        let (mut app, _) = board_app();
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        // Returning at all is the point: the work waits for `tx`.
        assert!(app.start_on_thread(start("x", None), move || {
            rx.recv().unwrap();
            Err("released".into())
        }));
        app.finish_starts();
        assert!(app.starting_line().is_some());
        tx.send(()).unwrap();
        settle(&mut app);
        assert_eq!(app.starting_line(), None);
        assert_eq!(app.status_message, "released");
    }

    #[test]
    fn a_failed_start_gives_the_text_back() {
        let (mut app, _) = board_app();
        fail(&mut app, Typed::Bar(Message::typed("/task fix it")));
        assert_eq!(app.input, "/task fix it");
        assert_eq!(app.status_message, "no luck — it is back in the prompt");

        let (mut app, _) = board_app();
        select_in_plan(&mut app, 0);
        app.focus_orchestrator_reply();
        app.sync_rhs_draft();
        let sid = app.sessions[app.rhs_session().unwrap()].id.clone();
        let text = Message::typed("/feature x");
        fail(&mut app, Typed::Reply(ReplyOrigin { sid, text }));
        assert_eq!(app.rhs_input, "/feature x");
        assert!(app.input.is_empty());
        assert_eq!(app.status_message, "no luck — it is back in the reply box");
    }

    #[test]
    fn a_failed_start_of_a_deleted_session_gives_the_text_to_the_prompt() {
        let (mut app, _) = board_app();
        let sid = app.sessions.remove(0).id;
        let text = Message::typed("/feature x");
        fail(&mut app, Typed::Reply(ReplyOrigin { sid, text }));
        assert_eq!(app.input, "/feature x");
        assert_eq!(app.status_message, "no luck — it is back in the prompt");
    }

    #[test]
    fn a_failed_start_keeps_what_is_typed_meanwhile() {
        let (mut app, _) = board_app();
        app.input = "then".into();
        app.cursor_pos = 4;
        fail(&mut app, Typed::Bar(Message::typed("first")));
        assert_eq!((app.input.as_str(), app.cursor_pos), ("first then", 10));
    }

    #[test]
    fn a_start_that_panics_is_reported() {
        let (mut app, _) = board_app();
        assert!(app.start_on_thread(start("x", None), || panic!("on purpose")));
        settle(&mut app);
        assert!(
            app.status_message.contains("crashed"),
            "{}",
            app.status_message
        );
    }

    #[test]
    fn a_second_start_of_a_name_is_refused() {
        let (mut app, _) = board_app();
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        assert!(app.start_on_thread(start("x", None), move || {
            rx.recv().unwrap();
            Err("released".into())
        }));
        assert!(!app.start_on_thread(start("x", None), || Err("ran twice".into())));
        assert_eq!(app.status_message, "x is already starting");
        assert_eq!(app.starting.len(), 1);
        tx.send(()).unwrap();
        settle(&mut app);
        assert_eq!(app.status_message, "released");
    }

    #[test]
    fn a_started_session_is_selected_only_when_nothing_moved() {
        let saved = Saved::new("only-when-nothing-moved");
        // What happens while it starts, and whether it is then selected.
        type Meanwhile = fn(&mut App);
        let nothing: Meanwhile = |_| {};
        let cases: [(&str, (&str, &str), Meanwhile, bool); 6] = [
            ("nothing", ("", ""), nothing, true),
            (
                "another card",
                ("", ""),
                |app| select_in_plan(app, 1),
                false,
            ),
            ("typing", ("", ""), |app| app.input = "abc".into(), false),
            ("a draft in the bar", ("draft", ""), nothing, true),
            ("a draft in the reply box", ("", "draft"), nothing, true),
            (
                "typing after a draft",
                ("", "draft"),
                |app| app.rhs_input.push('s'),
                false,
            ),
        ];
        for (what, (bar, reply), meanwhile, selected) in cases {
            let (mut app, _) = board_app();
            // Its card, so that the board can select it.
            app.db
                .create_task(
                    &saved.0.id,
                    "default",
                    crate::classify::IngestKind::Feature,
                    "plan",
                    None,
                )
                .unwrap();
            select_in_plan(&mut app, 0);
            (app.input, app.rhs_input) = (bar.into(), reply.into());
            let started = saved.started();
            let (tx, rx) = std::sync::mpsc::channel::<()>();
            assert!(app.start_on_thread(start("x", None), move || {
                rx.recv().unwrap();
                started
            }));
            app.finish_starts();
            meanwhile(&mut app);
            tx.send(()).unwrap();
            settle(&mut app);
            assert_eq!(app.sessions.len(), 4, "{what}");
            assert_eq!(app.status_message, "Started it", "{what}");
            let is = selected_id(&app) == Some(saved.0.id.as_str());
            assert_eq!(is, selected, "{what}");
        }
    }

    #[test]
    fn a_started_session_the_poller_added_is_not_added_twice() {
        let saved = Saved::new("poller-added");
        let (mut app, _) = board_app();
        let started = saved.started();
        assert!(app.start_on_thread(start("x", None), move || started));
        app.merge_disk_sessions(vec![saved.0.clone_for_read()]);
        settle(&mut app);
        let same = app.sessions.iter().filter(|s| s.id == saved.0.id);
        assert_eq!(same.count(), 1);
    }

    #[test]
    fn a_session_deleted_while_it_started_is_not_added() {
        let saved = Saved::new("deleted-meanwhile");
        let (mut app, _) = board_app();
        let started = saved.started();
        drop(saved);
        assert!(app.start_on_thread(start("x", None), move || started));
        settle(&mut app);
        assert_eq!(app.sessions.len(), 3);
        assert!(
            app.status_message.contains("was deleted"),
            "{}",
            app.status_message
        );
    }

    #[test]
    fn a_start_waits_while_a_name_is_edited() {
        let (mut app, _) = board_app();
        app.input_mode = InputMode::Rename;
        assert!(app.start_on_thread(start("x", None), || Err("no luck".into())));
        std::thread::sleep(Duration::from_millis(100));
        app.finish_starts();
        assert_eq!(app.starting.len(), 1);
        assert!(app.status_message.is_empty());
        app.input_mode = InputMode::Dispatch;
        settle(&mut app);
        assert_eq!(app.status_message, "no luck");
    }

    #[test]
    fn the_footer_counts_the_seconds_of_a_start() {
        let (mut app, _) = board_app();
        assert_eq!(app.footer_status(), None);
        let running = |name: &str, secs| Starting {
            name: name.into(),
            what: format!("Starting “{name}”"),
            since: Instant::now() - Duration::from_secs(secs),
            place: board_app().0.place(),
            boxes: None,
            typed: None,
            to_board: false,
        };
        app.starting.push(running("x", 12));
        assert_eq!(app.footer_status().as_deref(), Some("Starting “x”… 12 s"));
        app.status_message = "Sent".into();
        assert_eq!(
            app.footer_status().as_deref(),
            Some("Sent · Starting “x”… 12 s")
        );
        app.starting.push(running("y", 1));
        assert_eq!(
            app.footer_status().as_deref(),
            Some("Sent · Starting “x”… 12 s (+1 more)")
        );
        app.status_message.clear();
        app.input_mode = InputMode::Rename;
        assert_eq!(app.footer_status(), None);
    }
}
