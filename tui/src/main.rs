// orchestra — Terminal UI for managing parallel coding agent sessions
// (pi, Claude Code, Codex), each in its own git worktree.
//
// Views (Tab switches between the first two):
//   - Agent View (default): the session list and the prompt.
//   - Kanban View: the task board.
//   - Import View: Claude Code / Codex / pi sessions not in orchestra.
// Key handling lives in keys.rs; README.md lists the shortcuts.
//
// Sessions dispatched inside a git repo get a worktree at
// <repo>/.orchestra/worktrees/<name> (see worktree.rs). The repo is the one
// orchestra was launched from.

use std::io;
use std::process::Command;
use std::time::Instant;

use crossterm::event::{self, Event};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::Terminal;

mod accept;
mod agent_env;
mod agent_view;
mod app;
mod artifact;
mod bugreport;
mod cargo_share;
mod cargo_trim;
mod classify;
mod claude_policy;
mod cleanup;
mod cli_help;
mod codex_server;
mod command;
mod commands;
mod config;
mod coverage;
mod db;
mod delete;
mod delivery_log;
mod docs;
mod docwatch;
mod env_backup;
mod folder;
mod health;
mod history;
mod idle;
mod import;
mod kanban_view;
mod keyboard;
mod keys;
mod lead;
mod line_edit;
mod lowprio;
mod merge;
mod message;
mod outbox;
mod paths;
mod phases;
mod poller;
mod proc;
mod promote;
mod push;
mod question;
mod relink;
mod remote;
mod rename;
mod render;
mod repo;
mod sail;
mod sailbox;
mod selection;
mod serve;
mod session;
mod spawn;
mod starts;
mod switch;
mod task;
mod term_frame;
mod tmux;
mod uploads;
mod view_state;
mod watch;
mod web;
mod worktree;

use app::{pane_working, App};
use keys::{handle_key, handle_mouse, may_be_pasted_enter};
use render::ui;

const RENAME_USAGE: &str = "usage: orchestra rename <old-name> <new-name>";
const SEND_USAGE: &str = "usage: orchestra send <session> <text>";
const RESUME_USAGE: &str = "usage: orchestra resume <session> [text]\n\nRestart a stopped session (e.g. an orchestrator stopped for being idle) on its own transcript, then send it the text, if given.";
const INTERRUPT_USAGE: &str = "usage: orchestra interrupt <session>\n\nStop the agent's current turn and send the messages queued for it now.";
const SERVE_USAGE: &str = "usage: orchestra serve [<address>]\n\nServe the web GUI, at 127.0.0.1:8420 unless an address is given.";

/// The address `orchestra serve` listens on, from its arguments.
fn serve_address(args: &[String]) -> Result<String, String> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        [] => Ok("127.0.0.1:8420".into()),
        [a] | ["--bind" | "-b", a] if !a.starts_with('-') => Ok(a.to_string()),
        _ => Err(SERVE_USAGE.into()),
    }
}

/// `orchestra rename <old> <new>` — rename a session from the CLI.
/// Uses the same logic as the TUI's rename, so it's scriptable and
/// testable without the interactive UI.
fn rename_cli() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(2).collect();
    if args.len() != 2 {
        eprintln!("{RENAME_USAGE}");
        std::process::exit(2);
    }
    let (old, display) = (&args[0], &args[1]);
    // Not while a message is on its way to it, or a promote moves it. Held
    // until the rename is done, and taken before its folder is read.
    let mut names = vec![old.clone(), rename::sanitize_name(display)];
    names.dedup();
    let mut locks = Vec::new();
    for n in &names {
        let Some(lock) = commands::try_stop_lock(n) else {
            eprintln!(
                "rename failed: {n} is being moved or gets a message; try again in a few seconds"
            );
            std::process::exit(1);
        };
        locks.push(lock);
    }
    let paths = rename::paths_for_session(old);
    let out = rename::rename_session(old, display, &paths);
    if out.new_name.is_empty() {
        eprintln!("rename failed: {}", out.logs.join("; "));
        std::process::exit(1);
    }
    for line in &out.logs {
        println!("  {line}");
    }
    println!("renamed '{old}' -> '{}'", out.new_name);
    Ok(())
}

/// `orchestra claude-new [claude args...]`: what an orchestra pane runs to
/// start a new Claude Code session. The wrapper may run it again after a
/// Claude Code update, so the policy is decided each time.
fn claude_new_cli() -> anyhow::Result<()> {
    use std::os::unix::process::CommandExt;
    let err = Command::new("claude")
        .args(claude_policy::args())
        .args(std::env::args().skip(2))
        .exec();
    // exec only returns on failure.
    Err(anyhow::anyhow!("cannot run claude: {err}"))
}

/// `orchestra claude-open <session-id> [claude args...]` — what an
/// orchestra tmux pane runs to reopen a Claude Code session. `claude
/// --resume` refuses a session that is running as a Claude Code background
/// session, so attach to those instead; a session open in another terminal
/// is reported rather than resumed twice. Messages that waited in the queue of
/// a Claude Code that ended are its first prompt.
fn claude_open_cli() -> anyhow::Result<()> {
    use std::os::unix::process::CommandExt;
    let args: Vec<String> = std::env::args().skip(2).collect();
    let Some((id, extra)) = args.split_first() else {
        eprintln!("usage: orchestra claude-open <session-id> [claude args...]");
        std::process::exit(2);
    };
    // The wrapper keeps the id it was started with; Claude Code may have
    // moved the session since.
    let id = &session::current_claude_id(id);
    let err = match session::running_claude(id) {
        Some(session::RunningClaude::Background { short_id }) => {
            Command::new("claude").args(["attach", &short_id]).exec()
        }
        Some(session::RunningClaude::Interactive { pid }) => {
            eprintln!(
                "[orchestra] This Claude Code session is open in another terminal (pid {pid}). \
                 Exit it there, then start it again here."
            );
            std::process::exit(1);
        }
        None => Command::new("claude")
            .arg("--resume")
            .arg(id)
            .args(claude_policy::args())
            .args(extra)
            .args(unsent_args(id))
            .exec(),
    };
    // exec only returns on failure.
    Err(anyhow::anyhow!("cannot run claude: {err}"))
}

/// The arguments that send the messages lost with the last Claude Code of
/// session `id` again. Its transcript closes them once they are in it.
fn unsent_args(id: &str) -> Vec<String> {
    let cwd = std::env::current_dir().unwrap_or_default();
    let texts = switch::claude_transcript(&cwd.to_string_lossy(), id)
        .map(|path| history::claude_unsent(&path, 0, session::unix_now()))
        .unwrap_or_default();
    if texts.is_empty() {
        return Vec::new();
    }
    match resend_prompt(&texts, &paths::uploads_dir()) {
        Ok(prompt) => {
            eprintln!(
                "[orchestra] Sending {} queued message(s) again.",
                texts.len()
            );
            vec!["--".into(), prompt]
        }
        Err(e) => {
            eprintln!("[orchestra] could not send the queued messages again: {e}");
            Vec::new()
        }
    }
}

/// The longest prompt passed as an argument, in bytes: Linux allows 131,072.
const MAX_PROMPT_ARG: usize = 100_000;

/// The prompt that sends `texts` again. A longer one goes in a file in `dir`,
/// which the prompt names.
fn resend_prompt(texts: &[String], dir: &std::path::Path) -> std::io::Result<String> {
    let text = history::resend_text(texts);
    if text.len() <= MAX_PROMPT_ARG {
        return Ok(text);
    }
    let path = dir.join(format!("queued-{}.md", uuid::Uuid::new_v4()));
    session::write_prompt(&path, &text)?;
    let (start, path) = (history::QUEUE_FILE, path.display());
    Ok(format!("{start}{path}. Read it and answer them."))
}

/// `orchestra pi-open <session-dir> [pi args...]` — what the pane runs to
/// reopen a pi session: `pi --continue` skips conversations of another
/// folder, and the session's worktree may have been renamed.
fn pi_open_cli() -> anyhow::Result<()> {
    use std::os::unix::process::CommandExt;
    let args: Vec<String> = std::env::args().skip(2).collect();
    let Some((dir, extra)) = args.split_first() else {
        eprintln!("usage: orchestra pi-open <session-dir> [pi args...]");
        std::process::exit(2);
    };
    let cwd = std::env::current_dir()?;
    if let Err(e) = history::claim_pi_dir(std::path::Path::new(dir), &cwd.to_string_lossy()) {
        eprintln!("[orchestra] could not update the pi conversation: {e}");
    }
    let err = Command::new("pi")
        .arg("--session-dir")
        .arg(dir)
        .args(extra)
        .exec();
    // exec only returns on failure.
    Err(anyhow::anyhow!("cannot run pi: {err}"))
}

/// `orchestra codex-open <session> [codex args...]` — what the pane runs to
/// reopen a Codex session orchestra started: resume its own thread by id
/// (recording it once it is surely its own), never "the latest in this directory".
fn codex_open_cli() -> anyhow::Result<()> {
    use std::os::unix::process::CommandExt;
    let args: Vec<String> = std::env::args().skip(2).collect();
    let Some((key, extra)) = args.split_first() else {
        eprintln!("usage: orchestra codex-open <session> [codex args...]");
        std::process::exit(2);
    };
    let mut sess = spawn::find_session(key);
    let id = sess
        .as_ref()
        .and_then(|s| s.external_id.clone())
        .or_else(|| {
            let s = sess.as_mut()?;
            match codex_server::own_thread(s) {
                Ok(id) => {
                    let id = id?;
                    codex_server::save_thread_id(s, &id);
                    Some(id)
                }
                Err(_) => codex_server::thread_to_open(s),
            }
        });
    let err = match id {
        Some(id) => Command::new("codex")
            .arg("resume")
            .arg(&id)
            .arg("-C")
            .arg(std::env::current_dir()?)
            .args(extra)
            .exec(),
        None => {
            eprintln!("[orchestra] Codex has not recorded this session yet; starting it again.");
            Command::new("codex").args(extra).exec()
        }
    };
    Err(anyhow::anyhow!("cannot run codex: {err}"))
}

/// Themes moved from skypilot/ to pi/themes/; repoint symlinks an older
/// install.sh made. Runs on every start, so the first run after
/// `orchestra upgrade` fixes them.
fn relink_pi_themes(themes_dir: &std::path::Path, checkout: &std::path::Path) {
    for t in ["orchestra-light", "orchestra-dark"] {
        let l = themes_dir.join(format!("{t}.json"));
        let is_link = std::fs::symlink_metadata(&l).is_ok_and(|m| m.file_type().is_symlink());
        let old = is_link
            && std::fs::read_link(&l)
                .is_ok_and(|target| target.to_string_lossy().contains("skypilot/pi-theme"));
        if old && std::fs::remove_file(&l).is_ok() {
            let _ = std::os::unix::fs::symlink(
                checkout.join("pi/themes").join(format!("{t}.json")),
                &l,
            );
        }
    }
}

/// Installs from before image-limit.js get its link on the first start after
/// `orchestra upgrade`. Only where install.sh linked claude-look.ts, and
/// never over a file that is there.
fn link_pi_image_limit(extensions_dir: &std::path::Path, checkout: &std::path::Path) {
    let installed = std::fs::symlink_metadata(extensions_dir.join("claude-look.ts"))
        .is_ok_and(|m| m.file_type().is_symlink());
    let target = checkout.join("pi/extensions/image-limit.js");
    let link = extensions_dir.join("image-limit.js");
    if installed && target.exists() && std::fs::symlink_metadata(&link).is_err() {
        let _ = std::os::unix::fs::symlink(target, link);
    }
}

fn main() -> anyhow::Result<()> {
    if let Some(why) = paths::test_mode_refusal() {
        eprintln!("{why}");
        std::process::exit(2);
    }
    // Before anything is read, linked or started.
    match cli_help::check(&std::env::args().skip(1).collect::<Vec<_>>()) {
        cli_help::Check::Run => {}
        cli_help::Check::Help(text) => {
            println!("{text}");
            return Ok(());
        }
        cli_help::Check::Refuse(text) => {
            eprintln!("{text}");
            std::process::exit(2);
        }
    }
    let subcommand = std::env::args().nth(1);
    if remote::host::must_forward(subcommand.as_deref()) {
        std::process::exit(remote::host::forward(std::env::args().skip(1).collect()));
    }
    // These become an agent, or print for one: with the whole env file loaded
    // they would hand it every credential.
    let for_agent = [
        "agent-env",
        "pi-open",
        "ask-hook",
        "claude-new",
        "claude-open",
        "codex-open",
        "remote-host",
    ];
    if !subcommand
        .as_deref()
        .is_some_and(|c| for_agent.contains(&c))
    {
        repo::load_env_file();
    }
    relink_pi_themes(
        &paths::home().join(".pi/agent/themes"),
        &paths::orchestra_checkout(),
    );
    link_pi_image_limit(
        &paths::home().join(".pi/agent/extensions"),
        &paths::orchestra_checkout(),
    );
    // Subcommands
    if let Some(cmd) = subcommand {
        match cmd.as_str() {
            "upgrade" => return upgrade(),
            "serve" => {
                let a: Vec<String> = std::env::args().skip(2).collect();
                match serve_address(&a) {
                    Ok(bind) => return serve::run(&bind),
                    Err(e) => {
                        eprintln!("{e}");
                        std::process::exit(2);
                    }
                }
            }
            "web" => {
                return web::auth::run_cli(&std::env::args().skip(2).collect::<Vec<_>>());
            }
            "space" => {
                return web::spaces::run_cli(&std::env::args().skip(2).collect::<Vec<_>>());
            }
            "version" | "--version" | "-V" => {
                println!(
                    "orchestra {} ({})",
                    env!("CARGO_PKG_VERSION"),
                    env!("ORCHESTRA_GIT_COMMIT")
                );
                return Ok(());
            }
            // The box's side of a remote session (remote/host.rs).
            "remote-host" => {
                return remote::host::run_cli(&std::env::args().skip(2).collect::<Vec<_>>())
            }
            "remote" => {
                let a: Vec<String> = std::env::args().skip(2).collect();
                if let Err(e) = remote::upkeep::run_cli(&a) {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
                return Ok(());
            }
            "remote-link" => {
                return remote::link::run_cli(&std::env::args().skip(2).collect::<Vec<_>>())
            }
            "remote-snapshot" | "remote-apply" | "remote-claim" | "remote-status" => {
                let a: Vec<String> = std::env::args().skip(2).collect();
                let done = match cmd.as_str() {
                    "remote-apply" => remote::host::apply_cli(&a),
                    "remote-claim" => remote::host::claim_cli(&a),
                    "remote-snapshot" => remote::host::snapshot_cli(&a),
                    _ => remote::host::status_cli(),
                };
                if let Err(e) = done {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
                return Ok(());
            }
            "rename" => return rename_cli(),
            // Used by the session wrapper (session::wrapper_script).
            "agent-env" => {
                agent_env::run_cli(&std::env::args().skip(2).collect::<Vec<_>>());
                return Ok(());
            }
            // Exit status for the wrapper: 0 when the session must be
            // started with its first command.
            "unstarted" => {
                let id = std::env::args().nth(2).unwrap_or_default();
                std::process::exit(i32::from(!session::unstarted(&id)));
            }
            // Exit status for the wrapper: 0 when no prompt file is left.
            "forget-prompt" => {
                let id = std::env::args().nth(2).unwrap_or_default();
                std::process::exit(i32::from(!session::forget_prompt(&id)));
            }
            "pi-open" => return pi_open_cli(),
            // Claude Code's PermissionRequest hook (session::claude_settings).
            "ask-hook" => {
                web::ask::hook_cli();
                return Ok(());
            }
            "claude-new" => return claude_new_cli(),
            "claude-open" => return claude_open_cli(),
            "codex-open" => return codex_open_cli(),
            "roi" => {
                coverage::run();
                return Ok(());
            }
            "tmux-setup" => {
                session::tmux_setup_now();
                println!("orchestra tmux settings applied");
                return Ok(());
            }
            // Used by the copy-mode Left binding.
            "is-orchestra" => {
                let name = std::env::args().nth(2).unwrap_or_default();
                std::process::exit(
                    if paths::sessions_dir()
                        .join(&name)
                        .join("state.json")
                        .exists()
                    {
                        0
                    } else {
                        1
                    },
                );
            }
            // Used by /loop's runner.
            "tmux-idle" => {
                let name = std::env::args().nth(2).unwrap_or_default();
                std::process::exit(if commands::agent_alive(&name) && !pane_working(&name) {
                    0
                } else {
                    1
                });
            }
            // Prints the tmux socket orchestra uses; for tests.
            "tmux-socket" => {
                println!("{}", tmux::socket().unwrap_or_else(|| "default".into()));
                std::process::exit(0);
            }
            "spawn" => {
                let a: Vec<String> = std::env::args().skip(2).collect();
                if let Err(e) = spawn::run_cli(&a) {
                    eprintln!("{e}");
                    std::process::exit(2);
                }
                return Ok(());
            }
            "cargo-trim" => {
                let a: Vec<String> = std::env::args().skip(2).collect();
                if let Err(e) = cargo_trim::run_cli(&a) {
                    eprintln!("{e}");
                    std::process::exit(2);
                }
                return Ok(());
            }
            "watch" => return watch::run(),
            "task" => {
                let a: Vec<String> = std::env::args().skip(2).collect();
                if let Err(e) = task::run_cli(&a) {
                    eprintln!("{e}");
                    std::process::exit(2);
                }
                return Ok(());
            }
            "project" => {
                let a: Vec<String> = std::env::args().skip(2).collect();
                if let Err(e) = lead::run_cli(&a) {
                    eprintln!("{e}");
                    std::process::exit(2);
                }
                return Ok(());
            }
            "artifact" => {
                let a: Vec<String> = std::env::args().skip(2).collect();
                if let Err(e) = artifact::run_cli(&a) {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
                return Ok(());
            }
            "phase" => {
                let a: Vec<String> = std::env::args().skip(2).collect();
                if let Err(e) = phases::run_cli(&a) {
                    eprintln!("{e}");
                    std::process::exit(2);
                }
                return Ok(());
            }
            "models" => {
                let a: Vec<String> = std::env::args().skip(2).collect();
                if let Err(e) = sail::run_cli(&a) {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
                return Ok(());
            }
            "interrupt" => {
                let a: Vec<String> = std::env::args().skip(2).collect();
                if a.len() != 1 {
                    eprintln!("{INTERRUPT_USAGE}");
                    std::process::exit(2);
                }
                let backend = spawn::find_session(&a[0])
                    .map(|s| s.backend)
                    .unwrap_or(session::Backend::Claude);
                if let Err(e) = commands::interrupt_and_send_queued(&a[0], backend) {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
                return Ok(());
            }
            "resume" => {
                let a: Vec<String> = std::env::args().skip(2).collect();
                if a.is_empty() || a.len() > 2 {
                    eprintln!("{RESUME_USAGE}");
                    std::process::exit(2);
                }
                let Some(mut s) = spawn::find_session(&a[0]) else {
                    eprintln!("no session named {}", a[0]);
                    std::process::exit(1);
                };
                // An agentless session (agent exited, wrapper waiting) is
                // stopped: resume_ready restarts it and reports an agent
                // that exits again instead of typing into its prompt.
                let running = commands::agent_alive(&s.name);
                if let Err(e) = commands::resume_ready(&mut s) {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
                if running {
                    println!("{} is already running.", s.name);
                } else {
                    println!("Resumed {}.", s.name);
                }
                if let Some(text) = a.get(1) {
                    let message = spawn::cli_message(spawn::current_session().as_ref(), text);
                    let state = std::sync::atomic::AtomicU8::new(commands::SEND_PENDING);
                    if let Err(e) = commands::resume_and_send(&mut s, &message, &state) {
                        eprintln!("{e}");
                        std::process::exit(1);
                    }
                }
                return Ok(());
            }
            "send" => {
                let a: Vec<String> = std::env::args().skip(2).collect();
                if a.len() != 2 {
                    eprintln!("{SEND_USAGE}");
                    std::process::exit(2);
                }
                let message = spawn::cli_message(spawn::current_session().as_ref(), &a[1]);
                let sent = match spawn::find_session(&a[0]) {
                    Some(mut s) if s.remote => commands::send_or_resume(&mut s, &message),
                    _ => commands::send_to_session(&a[0], &message),
                };
                if let Err(e) = sent {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
                return Ok(());
            }
            "tmux-left" => {
                // Called by the tmux Left binding; exit 0 means detach.
                let a: Vec<String> = std::env::args().skip(2).collect();
                let num = |i: usize| a.get(i).and_then(|v| v.parse().ok()).unwrap_or(usize::MAX);
                let detach =
                    a.len() == 4 && session::tmux_left_should_detach(&a[0], &a[1], num(2), num(3));
                std::process::exit(if detach { 0 } else { 1 });
            }
            "tmux-box" => {
                // Called by the tmux Ctrl+U binding; exit 0 means clear the input box.
                let a: Vec<String> = std::env::args().skip(2).collect();
                let clear = a.len() == 2 && commands::shows_input_box(&a[0], &a[1]);
                std::process::exit(if clear { 0 } else { 1 });
            }
            other => {
                eprintln!("{}", cli_help::unknown(other));
                std::process::exit(2);
            }
        }
    }

    std::fs::create_dir_all(paths::sessions_dir()).ok();

    // Before the screen is taken over, so the error stays in the shell.
    let open_db = || db::Db::open_default().map_err(anyhow::Error::msg);
    let (board_db, poller_db) = (open_db()?, open_db()?);

    // Put the terminal back even if orchestra panics. A panic on another
    // thread does not end it, and must not touch the screen it still draws.
    let main_thread = std::thread::current().id();
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if !health::log_thread_panic(
            main_thread,
            &paths::state_dir().join("logs"),
            &info.to_string(),
        ) {
            restore_terminal();
            default_hook(info);
        }
    }));
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    // Bracketed paste + mouse capture (divider drag-to-resize, clicks, scroll, drag-to-copy in selection.rs).
    execute!(
        stdout,
        EnterAlternateScreen,
        event::EnableBracketedPaste,
        event::EnableMouseCapture
    )?;
    // Option+Delete as Alt+Backspace in iTerm2 and others (keyboard.rs).
    let kitty = crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false);
    keyboard::enable(&mut io::stdout(), kitty).ok();
    let backend = term_frame::FrameBackend::new(term_frame::unbuffered_stdout()?);
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::new(board_db);
    // File, tmux and sqlite reads run on the poller's threads; the loop
    // only applies their results, so a slow read never holds up a key.
    app.poller = Some(poller::start(poller_db));
    app.view_saver = Some(view_state::spawn_saver(view_state::file()));
    health::start();
    selection::ensure_tmux_clipboard();

    let frame_log = std::env::var_os("ORCHESTRA_FRAME_LOG");
    // A frame is timed from the input that started it (or the loop pass
    // when none did) to the end of its draw: the lag Rohan sees.
    let mut input_frame: Option<health::FrameTimer> = None;
    'main: loop {
        let typed = input_frame.is_some();
        let mut frame = input_frame.take().unwrap_or_default();
        let returned = app.needs_clear;
        if app.needs_clear {
            terminal.clear()?;
            app.needs_clear = false;
        }
        // Input is drawn before anything else runs, so applying a reload
        // never delays the echo of a key. Other passes draw what they load.
        if !typed {
            refresh(&mut app, returned, &mut frame);
        }
        health::phase(health::DRAW);
        app.sync_rhs_draft();
        let mut built = None;
        // Also sends the frame to the terminal, as one write (term_frame.rs).
        let completed = terminal.draw(|f| {
            ui(f, &mut app);
            built = Some(Instant::now());
        })?;
        if let Some(b) = built {
            frame.mark("draw");
            health::profile("flush", b);
        }
        let view = describe_view(&app);
        app.frames.record(
            completed.buffer,
            frame.total_ms(),
            frame.summary(),
            view.clone(),
        );
        frame.mark("bug ring");
        app.save_view();
        frame.mark("save view");
        if typed {
            refresh(&mut app, returned, &mut frame);
        }
        frame.finish(&view);
        if let Some(p) = &frame_log {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(p)
            {
                let _ = writeln!(f, "{}", frame.summary());
            }
        }
        health::loop_done(view);
        health::phase(health::IDLE);

        // Wait for input, then handle everything already queued before the
        // next redraw, so fast typing and pastes land at once.
        // Poll faster while an async preview or classification is in flight so
        // the RHS pane updates promptly without blocking arrow keys.
        let poll_ms = if typed {
            // The refresh above may have changed the screen: draw it soon.
            15
        } else if !app.preview_loading.is_empty() {
            40
        } else {
            200
        };
        if event::poll(std::time::Duration::from_millis(poll_ms))? {
            let mut f = health::FrameTimer::new();
            loop {
                let ev = event::read()?;
                if let Event::Resize(..) = ev {
                    app.selection = None;
                }
                if let Event::Paste(text) = &ev {
                    app.selection = None;
                    app.paste(text);
                }
                if let Event::Mouse(mouse) = ev {
                    handle_mouse(&mut app, mouse);
                    if let Some(text) = app.clipboard_out.take() {
                        selection::send_to_clipboard(&text);
                    }
                    // Show what a click did now: mouse capture also reports
                    // pointer motion, which would keep this batch going.
                    if matches!(mouse.kind, event::MouseEventKind::Down(_)) {
                        break;
                    }
                }
                if let Event::Key(key) = ev {
                    if key.kind != event::KeyEventKind::Release {
                        app.selection = None;
                    }
                    health::key(format!("{:?} {:?} {:?}", key.code, key.modifiers, key.kind));
                    health::phase(health::KEY);
                    // Without bracketed paste, a pasted newline arrives as
                    // Enter in the same burst as more text: keep it as a
                    // newline instead of submitting each line.
                    let more =
                        may_be_pasted_enter(&app, &key) && event::poll(std::time::Duration::ZERO)?;
                    if more {
                        app.paste("\n");
                    } else if key.kind != event::KeyEventKind::Release && handle_key(&mut app, key)
                    {
                        break 'main;
                    }
                    if app.needs_clear {
                        // Just came back from a session: redraw first.
                        break;
                    }
                }
                if !event::poll(std::time::Duration::ZERO)? {
                    break;
                }
            }
            // Time spent in a session is not lag.
            if !app.needs_clear {
                f.mark("input");
                input_frame = Some(f);
            }
        }
    }

    restore_terminal();
    health::stop();
    // The saver thread may not have written the last view yet.
    view_state::save_to(&view_state::file(), &app.view_state());
    session::save_sessions(&app.sessions);
    app.wait_for_starts();
    Ok(())
}

/// Apply what the background threads loaded and ask for the next loads.
/// Session state is reloaded about once a second, and at once when
/// `returned` from a session, on the poller's thread.
fn refresh(app: &mut App, returned: bool, frame: &mut health::FrameTimer) {
    health::phase(health::REFRESH);
    app.poll_background();
    app.refresh_sessions(returned);
    frame.mark("refresh");
    health::phase(health::ACTIVITY);
    app.refresh_activity();
    frame.mark("activity");
}

/// What the screen shows, for the health status file.
pub(crate) fn describe_view(app: &App) -> String {
    let overlay = match &app.overlay {
        None => "none",
        Some(app::Overlay::Help) => "help",
        Some(app::Overlay::Picker(_)) => "picker",
        Some(app::Overlay::Text { .. }) => "text",
        Some(app::Overlay::Bug { .. }) => "bug report",
    };
    format!(
        "{:?} view, input mode {:?}, overlay {overlay}, row {} of {}, prompt {} chars",
        app.mode,
        app.input_mode,
        app.sel,
        app.rows().len(),
        app.input.chars().count(),
    )
}

/// Leave raw mode, any synchronized update and the alternate screen, and show the cursor again, so
/// the shell is exactly as it was before orchestra started.
fn restore_terminal() {
    crate::keyboard::disable(&mut io::stdout()).ok();
    disable_raw_mode().ok();
    execute!(
        io::stdout(),
        crossterm::terminal::EndSynchronizedUpdate,
        event::DisableMouseCapture,
        event::DisableBracketedPaste,
        LeaveAlternateScreen,
        crossterm::cursor::Show
    )
    .ok();
}

/// Pull latest code and rebuild the binary, then restart `orchestra serve`
/// and `orchestra watch` if they run in tmux. Agent sessions are separate
/// tmux sessions and survive; the user restarts the TUI.
fn upgrade() -> anyhow::Result<()> {
    println!("Upgrading orchestra...");

    let status = Command::new("bash")
        .arg("-c")
        .arg(format!(
            "cd {} && git pull origin main && cd tui && source ~/.cargo/env && cargo build --release",
            paths::orchestra_checkout().display()
        ))
        .status()?;

    if !status.success() {
        eprintln!("\nUpgrade failed. Check errors above.");
        std::process::exit(1);
    }

    let (checkout, home) = (paths::orchestra_checkout(), paths::home());
    // An install from before the binary was renamed links to
    // target/release/orchestra-tui, which a build no longer updates.
    let bin_dir = std::env::var_os("ORCHESTRA_BIN_DIR").filter(|d| !d.is_empty());
    let links = relink::links(bin_dir.map(Into::into), &home, tmux::test_mode());
    for line in relink::relink(&links, &checkout, &home) {
        println!("{line}");
    }

    println!("\nOrchestra upgraded successfully.");
    for name in restart_background_services() {
        println!("Restarted {name} on the new build.");
    }
    println!("Your sessions are preserved in tmux — they are unaffected.");
    println!("Run 'orchestra' to start the TUI with the new version.");
    Ok(())
}

/// tmux sessions that run orchestra's background processes. `upgrade`
/// restarts them so they stop running the old build.
const BACKGROUND_SERVICES: [&str; 2] = ["orchestra-serve", "orchestra-watch"];

/// A lock that the watcher holds while it works, so that a restart does not
/// end that work halfway: tried every `every`, 1200 times. None when it stays
/// held or cannot be read; the restart then goes ahead.
fn watcher_lock<T>(
    what: &str,
    mut try_lock: impl FnMut() -> Result<Option<T>, String>,
    every: std::time::Duration,
) -> Option<T> {
    for i in 0..1200 {
        if let Some(lock) = try_lock().ok()? {
            return Some(lock);
        }
        if i == 0 {
            println!("Waiting for orchestra watch to finish {what} (at most 10 minutes)...");
        }
        std::thread::sleep(every);
    }
    None
}

/// The first of the two PATHs that has tmux: that of a service's pane, else
/// that of the tmux server.
fn service_path(pane: Option<String>, server: Option<String>) -> Option<String> {
    let has_tmux = |path: &String| std::env::split_paths(path).any(|d| d.join("tmux").is_file());
    pane.filter(has_tmux).or(server.filter(has_tmux))
}

/// The PATH that the process of a pane was started with; None without /proc
/// (macOS).
fn pane_path(target: &str) -> Option<String> {
    let format = "#{pane_dead} #{pane_pid}";
    let out = crate::tmux::cmd(["display-message", "-p", "-t", target, format])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    // A dead pane keeps its pid, which another process may have now.
    let (dead, pid) = text.trim().split_once(' ')?;
    if dead == "1" {
        return None;
    }
    let pid: u32 = pid.parse().ok()?;
    let env = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    let path = env
        .split(|b| *b == 0)
        .find_map(|e| e.strip_prefix(b"PATH="))?;
    String::from_utf8(path.to_vec()).ok()
}

/// The PATH in the tmux server's global environment.
fn server_path() -> Option<String> {
    let out = crate::tmux::cmd(["show-environment", "-g", "PATH"])
        .output()
        .ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    Some(text.strip_prefix("PATH=")?.trim().to_string())
}

/// Restart each background service that runs in tmux, with the command and
/// the PATH its pane was started with (`respawn-pane -k` without a command
/// reuses it).
/// Returns the sessions it restarted.
fn restart_background_services() -> Vec<&'static str> {
    BACKGROUND_SERVICES
        .into_iter()
        .filter(|name| {
            let target = format!("={name}");
            let running = crate::tmux::cmd(["has-session", "-t", &target])
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if !running {
                return false;
            }
            let half_second = std::time::Duration::from_millis(500);
            let works: &[(&str, &str)] = if *name == "orchestra-watch" {
                &[
                    ("a cleanup", "tidy"),
                    ("work on a Sailbox", remote::upkeep::LOCK),
                ]
            } else {
                &[]
            };
            // Held until the pane has been respawned.
            let _locks: Vec<_> = works
                .iter()
                .filter_map(|(what, lock)| watcher_lock(what, || lead::try_lock(lock), half_second))
                .collect();
            let pane = format!("{target}:");
            let mut respawn = crate::tmux::cmd(["respawn-pane", "-k", "-t", &pane]);
            // tmux gives the new process the PATH of the client that asks,
            // and ignores `-e PATH=`.
            if let Some(path) = service_path(pane_path(&pane), server_path()) {
                respawn.env("PATH", path);
            }
            let ok = respawn.status().is_ok_and(|s| s.success());
            if !ok {
                eprintln!("Could not restart {name}; restart it by hand.");
            }
            ok
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serve_takes_one_address() {
        let address =
            |args: &[&str]| serve_address(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>());
        assert_eq!(address(&[]).unwrap(), "127.0.0.1:8420");
        for args in [&["a"][..], &["--bind", "a"], &["-b", "a"]] {
            assert_eq!(address(args).unwrap(), "a", "{args:?}");
        }
        for args in [
            &["--bind"][..],
            &["--x"],
            &["a", "b"],
            &["--bind", "a", "b"],
        ] {
            assert_eq!(address(args).unwrap_err(), SERVE_USAGE, "{args:?}");
        }
    }

    #[test]
    fn a_restart_waits_for_a_cleanup_but_not_forever() {
        let lock = |free_at: u32| {
            let mut tries = 0;
            let got = watcher_lock(
                "a test",
                || {
                    tries += 1;
                    Ok((tries >= free_at).then_some(()))
                },
                std::time::Duration::ZERO,
            );
            (got, tries)
        };
        assert_eq!(lock(1), (Some(()), 1));
        assert_eq!(lock(3), (Some(()), 3));
        assert_eq!(lock(5000), (None, 1200));
        let broken = || Err::<Option<()>, _>("no such directory".to_string());
        assert_eq!(
            watcher_lock("a test", broken, std::time::Duration::ZERO),
            None
        );
    }

    #[test]
    fn a_restart_keeps_the_path_of_the_pane() {
        let tmp = tempfile::tempdir().unwrap();
        let folder = |name: &str, tmux: bool| {
            let dir = tmp.path().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            if tmux {
                std::fs::write(dir.join("tmux"), "").unwrap();
            }
            dir.to_string_lossy().into_owned()
        };
        let none = folder("none", false);
        let pane = format!("{none}:{}", folder("pane", true));
        let server = folder("server", true);
        let some = |s: &String| Some(s.clone());
        assert_eq!(service_path(some(&pane), some(&server)), some(&pane));
        assert_eq!(service_path(some(&none), some(&server)), some(&server));
        assert_eq!(service_path(None, some(&server)), some(&server));
        assert_eq!(service_path(some(&none), some(&none)), None);
        assert_eq!(service_path(None, None), None);
    }

    #[test]
    fn relink_pi_themes_repoints_old_links() {
        let tmp = tempfile::tempdir().unwrap();
        let co = tmp.path().join("co");
        let themes = tmp.path().join("themes");
        std::fs::create_dir_all(&themes).unwrap();
        let dark = themes.join("orchestra-dark.json");
        std::os::unix::fs::symlink(co.join("skypilot/pi-theme.json"), &dark).unwrap();
        let light = themes.join("orchestra-light.json");
        std::fs::write(&light, "{}").unwrap();

        relink_pi_themes(&themes, &co);

        assert_eq!(
            std::fs::read_link(&dark).unwrap(),
            co.join("pi/themes/orchestra-dark.json")
        );
        assert!(!std::fs::symlink_metadata(&light)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read_to_string(&light).unwrap(), "{}");
    }

    #[test]
    fn a_long_queue_goes_through_a_file() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("uploads");
        assert_eq!(resend_prompt(&["short".into()], &dir).unwrap(), "short");
        assert!(!dir.exists());

        let long = "x".repeat(100_001);
        let prompt = resend_prompt(std::slice::from_ref(&long), &dir).unwrap();
        assert!(prompt.starts_with(history::QUEUE_FILE), "{prompt}");
        let files: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
        assert_eq!(files.len(), 1);
        assert!(prompt.contains(&*files[0].path().to_string_lossy()));
        assert_eq!(std::fs::read_to_string(files[0].path()).unwrap(), long);
    }

    #[test]
    fn an_older_install_gets_the_image_limit_link() {
        let tmp = tempfile::tempdir().unwrap();
        let co = tmp.path().join("co");
        let target = co.join("pi/extensions/image-limit.js");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        let ext = tmp.path().join("extensions");
        std::fs::create_dir_all(&ext).unwrap();
        let link = ext.join("image-limit.js");
        let nothing = || std::fs::symlink_metadata(&link).is_err();

        std::fs::write(&target, "").unwrap();
        link_pi_image_limit(&ext, &co);
        assert!(nothing(), "install.sh did not set pi up");

        std::os::unix::fs::symlink(co.join("x"), ext.join("claude-look.ts")).unwrap();
        std::fs::remove_file(&target).unwrap();
        link_pi_image_limit(&ext, &co);
        assert!(nothing(), "the checkout does not have it");

        std::fs::write(&target, "").unwrap();
        for _ in 0..2 {
            link_pi_image_limit(&ext, &co);
            assert_eq!(std::fs::read_link(&link).unwrap(), target);
        }

        std::fs::remove_file(&link).unwrap();
        std::fs::write(&link, "mine").unwrap();
        link_pi_image_limit(&ext, &co);
        assert_eq!(std::fs::read_link(&link).ok(), None);
        assert_eq!(std::fs::read_to_string(&link).unwrap(), "mine");
    }
}
