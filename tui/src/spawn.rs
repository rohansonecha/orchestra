// spawn.rs — Create Kanban tasks from an existing session (#13): sub-tasks
// linked to it, or standalone follow-ups in a chosen project. Shared by
// `orchestra spawn` (run by agents inside a session) and the TUI's /spawn and
// /subtask.

use std::path::{Path, PathBuf};

use crate::classify::{self, IngestKind};
use crate::config::Config;
use crate::db::Db;
use crate::message::Message;
use crate::paths;
use crate::phases::Phases;
use crate::remote;
use crate::repo;
use crate::session::{self, Session};
use crate::switch::{self, Target};
use crate::worktree;

/// Everything needed to start one task.
#[derive(Debug, Clone)]
pub struct Request {
    /// Final prompt, including any origin footer.
    pub prompt: String,
    pub project: String,
    pub kind: IngestKind,
    /// Phase key.
    pub phase: String,
    /// Parent task id when this is a sub-task.
    pub parent_id: Option<String>,
    /// Session id this task was spawned from.
    pub spawned_from: Option<String>,
    /// Folders to look in, in order, for the git repo to branch a worktree from.
    pub repo_dirs: Vec<PathBuf>,
    /// Run in this folder without a repo or worktree (--no-repo).
    pub no_repo: Option<PathBuf>,
    /// Display title. None = generate one with Haiku in the background.
    pub title: Option<String>,
    /// The task's mode; None = the project's default mode.
    pub mode: Option<crate::db::Mode>,
    /// Rohan's words that asked for `mode` (recorded with it).
    pub said: Option<String>,
    /// The whole task's model; None = each phase's.
    pub model: Option<Target>,
}

/// Footer appended to a spawned task's prompt so the new agent knows where
/// it came from and where to read more.
pub fn origin_footer(origin: &Session, sub: bool) -> String {
    let rel = if sub {
        "a sub-task of"
    } else {
        "a follow-up from"
    };
    let mut s = format!(
        "\n\n---\nThis task is {rel} the orchestra session \"{}\".",
        origin.display_title()
    );
    if let Some(t) = switch::native_transcript(origin) {
        s.push_str(&format!(
            " Its conversation transcript is at {}; read it only if you need more context than the above.",
            t.display()
        ));
    }
    s
}

/// Load an orchestra session by tmux name or by id.
pub fn find_session(key: &str) -> Option<Session> {
    find_session_in(&paths::sessions_dir(), key)
}

pub(crate) fn find_session_in(dir: &Path, key: &str) -> Option<Session> {
    let key = key.trim();
    if key.is_empty() {
        return None;
    }
    let read = |p: &Path| {
        std::fs::read_to_string(p)
            .ok()
            .and_then(|c| serde_json::from_str::<Session>(&c).ok())
    };
    if let Some(s) = read(&dir.join(key).join("state.json")) {
        return Some(s);
    }
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|e| read(&e.path().join("state.json")))
        .find(|s| s.id == key)
}

/// The orchestra session whose Claude Code conversation is `claude_id`:
/// its own id (sessions orchestra started) or its external id (resumed or
/// imported ones).
fn find_by_claude_id(claude_id: &str) -> Option<Session> {
    let claude_id = claude_id.trim();
    if claude_id.is_empty() {
        return None;
    }
    std::fs::read_dir(paths::sessions_dir())
        .ok()?
        .flatten()
        .filter_map(|e| {
            std::fs::read_to_string(e.path().join("state.json"))
                .ok()
                .and_then(|c| serde_json::from_str::<Session>(&c).ok())
        })
        .find(|s| s.id == claude_id || s.external_id.as_deref() == Some(claude_id))
}

/// The orchestra session this process runs inside: from the Claude Code
/// session id Claude sets for its tools, else from the tmux session name.
/// The first also works in a Claude Code background session the pane
/// only attaches to, whose tools run outside the pane's tmux session.
pub fn current_session() -> Option<Session> {
    if let Some(s) = std::env::var("CLAUDE_CODE_SESSION_ID")
        .ok()
        .and_then(|id| find_by_claude_id(&id))
    {
        return Some(s);
    }
    std::env::var_os("TMUX")?;
    if !crate::tmux::env_matches_socket() {
        return None;
    }
    let out = crate::tmux::cmd(["display-message", "-p", "#S"])
        .output()
        .ok()?;
    find_session(String::from_utf8_lossy(&out.stdout).trim())
}

/// `text` as the CLI sends it: from inside a session it says so, since
/// Claude Code does not mark a short paste and an agent's words must not
/// read as Rohan's. A `/command` stays as it is, or it would not run.
pub fn cli_message(from: Option<&Session>, text: &str) -> Message {
    // `/compact` or `/plugin:skill`, but not a path like `/root/x.md`.
    let command = text
        .split_whitespace()
        .next()
        .filter(|_| text.starts_with('/'))
        .and_then(|word| word.strip_prefix('/'))
        .is_some_and(|name| {
            !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_:".contains(c))
        });
    match from {
        Some(s) if !command => Message::pasted(&format!(
            "[orchestra] From session \"{}\" (not typed by Rohan):\n{text}",
            s.display_title()
        )),
        _ => Message::pasted(text),
    }
}

/// Where a task spawned from `origin` should branch its worktree from.
pub fn origin_repo_dir(origin: &Session) -> PathBuf {
    PathBuf::from(
        origin
            .repo_root
            .clone()
            .unwrap_or_else(|| origin.worktree_path.clone()),
    )
}

/// Folders to look in for the repo of a task in `project`, best first. The
/// origin's own repo comes first only for its own project (or when it has
/// none): for another project it is the wrong repo.
pub fn repo_candidates(
    origin: Option<&Session>,
    origin_project: Option<&str>,
    project: &str,
    known: Option<PathBuf>,
    cwd: Option<PathBuf>,
) -> Vec<PathBuf> {
    let origin = origin.map(origin_repo_dir);
    let order = if origin_project.is_none_or(|p| p == project) {
        [origin, known, cwd]
    } else {
        [known, cwd, origin]
    };
    let mut dirs: Vec<PathBuf> = Vec::new();
    for d in order.into_iter().flatten() {
        if !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    dirs
}

/// Why a task of `project` is refused when none of `tried` is in a repo.
pub fn no_repo_error(project: &str, tried: &[PathBuf]) -> String {
    let tried = if tried.is_empty() {
        "nothing".to_string()
    } else {
        tried
            .iter()
            .map(|d| d.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!(
        "no git repository for this task (looked in {tried}), so it would have no worktree. \
         Pass --repo <dir>, or record the project's repo with: \
         orchestra project repo <dir> --project {project}. \
         A task that needs no code can run in the current folder with --no-repo."
    )
}

/// `create_on`, on a Sailbox when the project's tasks run there by default.
pub fn create(db: &mut Db, req: &Request) -> Result<(Session, Vec<String>), String> {
    let remote = req.no_repo.is_none() && remote::by_default(&req.project);
    create_on(db, req, remote)
}

/// Create the session (worktree, tmux, agent) and its Kanban task. Also
/// returns the worktree's warnings. `remote`: run its agent on a Sailbox.
pub fn create_on(
    db: &mut Db,
    req: &Request,
    remote: bool,
) -> Result<(Session, Vec<String>), String> {
    let prompt = req.prompt.trim();
    if prompt.is_empty() {
        return Err("empty prompt".into());
    }
    let config = Config::load();
    let target = switch::start_target(
        None,
        req.model.as_ref(),
        db.phase_target(&req.project, &req.phase).as_ref(),
        &config,
    );
    if remote {
        if req.no_repo.is_some() {
            return Err("a remote agent needs a git repository: drop --no-repo".into());
        }
        if let Some(e) = remote::setup::refusal_for(target.backend) {
            return Err(e);
        }
    }
    let title = req.title.clone().filter(|t| !t.trim().is_empty());
    let name = session::generate_name(title.as_deref().unwrap_or(prompt));
    let mut sess = Session::new(name, prompt.to_string(), String::new(), target.backend);
    sess.model = target.model.clone();
    sess.remote = remote;
    sess.title = title;

    let repo = match &req.no_repo {
        Some(_) => None,
        None => repo::first_repo(&req.repo_dirs),
    };
    // Quick questions skip the worktree so they start fast.
    let quick = req.kind == IngestKind::Qq;
    let mut warnings = Vec::new();
    match (repo, &req.no_repo) {
        (Some(r), _) if !quick => {
            warnings = worktree::give_worktree(&mut sess, &r, None)
                .map_err(|e| format!("worktree failed: {e}"))?;
        }
        (Some(r), _) => sess.worktree_path = r.root.to_string_lossy().to_string(),
        (None, Some(dir)) => sess.worktree_path = dir.to_string_lossy().to_string(),
        // A quick question gets no worktree anyway; its folder is printed.
        (None, None) if quick => {
            let dir = req
                .repo_dirs
                .iter()
                .find(|d| d.is_dir())
                .cloned()
                .unwrap_or_else(paths::home);
            sess.worktree_path = dir.to_string_lossy().to_string();
        }
        (None, None) => return Err(no_repo_error(&req.project, &req.repo_dirs)),
    }

    if let Err(e) = start(db, req, &sess, &target.label()) {
        return Err(sess.discard_new_worktree(e));
    }
    session::save_session(&sess);

    if sess.title.is_none() {
        let sess_name = sess.name.clone();
        let p = prompt.to_string();
        let work = crate::handover::work();
        std::thread::spawn(move || {
            let _work = work;
            if let Some(title) = classify::short_title(&p) {
                set_title_if_unset(&sess_name, title);
            }
        });
    }
    Ok((sess, warnings))
}

/// Create the task of `sess` and start its agent; no task is left on failure.
fn start(db: &mut Db, req: &Request, sess: &Session, label: &str) -> Result<(), String> {
    // The task exists before the agent starts, so the session's role is
    // known when its system prompt is written.
    let rec = db
        .create_task(&sess.id, &req.project, req.kind, &req.phase, Some(label))
        .map_err(|e| format!("task DB write failed: {e}"))?;
    let started = set_task_options(db, req, &rec.id)
        .map_err(|e| format!("task DB write failed: {e}"))
        .and_then(|()| {
            session::spawn(sess).map_err(|e| format!("{} spawn failed: {e}", sess.backend.as_str()))
        });
    if started.is_err() {
        let _ = db.remote_want_end(&sess.id);
        let _ = db.delete_task(&rec.id);
    }
    started
}

/// Record the mode, model and lineage `req` asks for.
fn set_task_options(db: &Db, req: &Request, task_id: &str) -> rusqlite::Result<()> {
    if let Some(mode) = req.mode {
        let flag = match mode {
            crate::db::Mode::Autopilot => "started with orchestra spawn --autopilot",
            crate::db::Mode::Loop => "started with orchestra spawn --loop",
        };
        let said = req
            .said
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(flag);
        db.set_task_mode(task_id, mode, said)?;
    }
    if req.model.is_some() {
        db.set_task_target(task_id, req.model.as_ref())?;
    }
    if req.parent_id.is_some() || req.spawned_from.is_some() {
        db.set_lineage(
            task_id,
            req.parent_id.as_deref(),
            req.spawned_from.as_deref(),
        )?;
    }
    Ok(())
}

/// Write a generated title into a session's state.json unless the user or
/// caller already named it.
pub fn set_title_if_unset(sess_name: &str, title: String) {
    let path = paths::sessions_dir().join(sess_name).join("state.json");
    if let Ok(raw) = std::fs::read_to_string(&path) {
        if let Ok(mut s) = serde_json::from_str::<Session>(&raw) {
            if s.title.is_none() {
                s.title = Some(title);
                session::save_session(&s);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// `orchestra spawn`
// ---------------------------------------------------------------------------

pub const USAGE: &str = "\
usage: orchestra spawn [options] <prompt>

Start a Kanban task from the current orchestra session (or --from).

  --sub               make it a sub-task of the origin session (default: a
                      standalone follow-up in the same project)
  --phase <phase>     a phase key, label or alias (orchestra phase list)
                      (default: plan)
  --kind <kind>       feature | bug | review | qq (default: from the phase)
  --project <name>    Kanban project (default: the origin's project)
  --repo <dir>        git repo to branch the worktree from (default: the
                      origin's repo, the project's repo, the current
                      directory; for another project than the origin's,
                      the origin's repo comes last)
  --no-repo           run in the current directory without a repo or
                      worktree; without it, a task with no repo is refused
  --remote            run the agent on its own Sailbox, which sleeps while it
                      waits; needs a repo and SAIL_API_KEY (claude or pi)
  --local             run it here (default, unless the project is in
                      remote.projects of ~/.orchestra/config.json)
  --title <title>     card title, and the session's name from its first words
                      (default: generated; the name from the prompt)
  --autopilot         the orchestrator passes the approval points itself
  --loop              the orchestrator waits for Rohan at the approval points
                      (default for both: the project's mode; orchestra task mode)
  --model <target>    run the whole task on this model, its workers too:
                      claude:opus, pi:<provider>/<model> (default: each
                      phase's model; pi --list-models)
  --said <text>       Rohan's words that asked for the mode (recorded with
                      --autopilot or --loop)
  --from <session>    origin session name or id (default: this tmux session)";

#[derive(Debug, Default, PartialEq)]
pub struct CliArgs {
    pub sub: bool,
    /// Phase key.
    pub phase: Option<String>,
    pub kind: Option<IngestKind>,
    pub project: Option<String>,
    pub repo: Option<PathBuf>,
    pub no_repo: bool,
    /// --remote or --local; None: as the project says.
    pub remote: Option<bool>,
    pub title: Option<String>,
    pub from: Option<String>,
    pub autopilot: bool,
    pub r#loop: bool,
    pub said: Option<String>,
    /// The whole task's model, as typed.
    pub model: Option<String>,
    pub prompt: String,
}

impl CliArgs {
    /// The mode the flags ask for; None = the project's default.
    pub fn mode(&self) -> Option<crate::db::Mode> {
        if self.autopilot {
            Some(crate::db::Mode::Autopilot)
        } else if self.r#loop {
            Some(crate::db::Mode::Loop)
        } else {
            None
        }
    }
}

pub fn parse_cli(args: &[String], phases: &Phases) -> Result<CliArgs, String> {
    let mut a = CliArgs::default();
    let mut words = Vec::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut val = |flag: &str| {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match arg.as_str() {
            "--sub" => a.sub = true,
            "--autopilot" => a.autopilot = true,
            "--loop" => a.r#loop = true,
            "--no-repo" => a.no_repo = true,
            "--remote" => a.remote = Some(true),
            "--local" => a.remote = Some(false),
            "--phase" => {
                let v = val("--phase")?;
                a.phase = Some(
                    phases
                        .find(&v)
                        .map(|p| p.key.clone())
                        .ok_or_else(|| format!("unknown phase: {v}"))?,
                );
            }
            "--kind" => {
                let v = val("--kind")?;
                a.kind = Some(IngestKind::parse(&v).ok_or_else(|| format!("unknown kind: {v}"))?);
            }
            "--project" => a.project = Some(val("--project")?),
            "--repo" => a.repo = Some(PathBuf::from(val("--repo")?)),
            "--title" => a.title = Some(val("--title")?),
            "--from" => a.from = Some(val("--from")?),
            "--said" => a.said = Some(val("--said")?),
            "--model" => a.model = Some(val("--model")?),
            "-h" | "--help" => return Err(USAGE.into()),
            s if s.starts_with('-') && s.len() > 1 && !s.contains(char::is_whitespace) => {
                return Err(format!("unknown option: {s}\n\n{USAGE}"))
            }
            s => words.push(s.to_string()),
        }
    }
    a.prompt = words.join(" ").trim().to_string();
    if a.prompt.is_empty() {
        return Err(USAGE.into());
    }
    if a.autopilot && a.r#loop {
        return Err("pick one of --loop and --autopilot".into());
    }
    if a.said.is_some() && !a.autopilot && !a.r#loop {
        return Err("--said goes with --autopilot or --loop".into());
    }
    if a.no_repo && a.repo.is_some() {
        return Err("pick one of --repo and --no-repo".into());
    }
    if a.no_repo && a.remote == Some(true) {
        return Err("a remote agent needs a git repository: drop --no-repo".into());
    }
    Ok(a)
}

pub fn run_cli(args: &[String]) -> Result<(), String> {
    let mut db = Db::open_default()?;
    let phases = db.phases();
    let a = parse_cli(args, &phases)?;
    let model = a.model.as_deref().map(switch::resolve_target).transpose()?;
    let origin = match &a.from {
        Some(k) => Some(find_session(k).ok_or_else(|| format!("no orchestra session named {k}"))?),
        None => current_session(),
    };
    if a.sub && origin.is_none() {
        return Err(
            "--sub needs an origin session: run inside an orchestra session or pass --from".into(),
        );
    }
    let origin_task = origin
        .as_ref()
        .and_then(|o| db.task_for_session(&o.id))
        .map(|(t, _)| t);
    let project = a
        .project
        .clone()
        .or_else(|| origin_task.as_ref().map(|t| t.project.clone()))
        .or_else(|| origin.as_ref().and_then(|o| db.lead_of_session(&o.id)))
        .unwrap_or_else(|| "default".into());
    let phase = a
        .phase
        .clone()
        .unwrap_or_else(|| phases.for_kind(IngestKind::Feature).key.clone());
    let kind = a.kind.unwrap_or_else(|| phases.default_kind(&phase));
    let mut prompt = a.prompt.clone();
    if let Some(o) = &origin {
        prompt.push_str(&origin_footer(o, a.sub));
    }
    // A sub-task's parent must be on the board; an origin that is not a
    // Kanban task still gets recorded as where the task came from.
    let parent_id = if a.sub {
        if origin_task.is_none() {
            return Err(
                "the origin session is not a Kanban task, so it cannot have sub-tasks; drop --sub"
                    .into(),
            );
        }
        origin_task.as_ref().map(|t| t.id.clone())
    } else {
        None
    };
    let spawned_from = origin.as_ref().map(|o| o.id.clone());
    let cwd = std::env::current_dir().ok();
    let repo_dirs = match &a.repo {
        Some(given) => {
            let dir = std::fs::canonicalize(given)
                .ok()
                .filter(|d| repo::is_inside_repo(d))
                .ok_or_else(|| {
                    format!("--repo {} is not inside a git repository", given.display())
                })?;
            vec![dir]
        }
        None => {
            let origin_project = origin_task
                .as_ref()
                .map(|t| t.project.clone())
                .or_else(|| origin.as_ref().and_then(|o| db.lead_of_session(&o.id)));
            repo_candidates(
                origin.as_ref(),
                origin_project.as_deref(),
                &project,
                crate::lead::known_repo(&db, &project),
                cwd.clone(),
            )
        }
    };
    let no_repo = a.no_repo.then(|| cwd.unwrap_or_else(paths::home));
    // Checked before the title is generated, so a refusal is immediate.
    if !a.no_repo && kind != IngestKind::Qq && repo::first_repo(&repo_dirs).is_none() {
        return Err(no_repo_error(&project, &repo_dirs));
    }
    let what = if a.sub { "sub-task" } else { "task" };

    let remote = a
        .remote
        .unwrap_or_else(|| !a.no_repo && remote::by_default(&project));

    let title = a.title.clone().or_else(|| classify::short_title(&a.prompt));
    let (sess, warnings) = create_on(
        &mut db,
        &Request {
            prompt,
            project: project.clone(),
            kind,
            phase: phase.clone(),
            parent_id,
            spawned_from,
            repo_dirs,
            no_repo,
            title,
            mode: a.mode(),
            said: a.said.clone(),
            model,
        },
        remote,
    )?;
    for w in &warnings {
        eprintln!("warning: {w}");
    }
    let mode = db
        .task_for_session(&sess.id)
        .map(|(t, _)| db.task_mode(&t.id).mode)
        .unwrap_or_default();
    println!(
        "Started {what} \"{}\" ({}) in {project} · {} · {} · {}{}{}",
        sess.display_title(),
        sess.name,
        phases.label(&phase),
        mode.label(),
        Target {
            backend: sess.backend,
            model: sess.model.clone(),
        }
        .label(),
        sess.branch
            .as_deref()
            .map(|b| format!(" · branch {b}"))
            .unwrap_or_else(|| format!(" · no worktree, runs in {}", sess.worktree_path)),
        remote::on_a_box(&sess),
    );
    if sess.remote {
        // It reads costs, renews tokens and ends boxes nobody uses.
        crate::watch::ensure();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::tests::{clone_fixture, orchestra_worktrees, UNSTARTABLE};

    /// A request whose agent cannot start, in a worktree of `repo`.
    fn request(repo: &Path) -> Request {
        Request {
            prompt: UNSTARTABLE.into(),
            project: "default".into(),
            kind: IngestKind::Feature,
            phase: "plan".into(),
            parent_id: None,
            spawned_from: None,
            repo_dirs: vec![repo.to_path_buf()],
            no_repo: None,
            title: Some("t".into()),
            mode: None,
            said: None,
            model: None,
        }
    }

    #[test]
    fn a_failed_start_leaves_no_worktree_or_task() {
        let tmp = tempfile::tempdir().unwrap();
        let clone = clone_fixture(tmp.path());
        let mut db = Db::open_in_memory().unwrap();
        let err = create(&mut db, &request(&clone)).unwrap_err();
        assert!(err.contains("spawn failed"), "{err}");
        assert_eq!(orchestra_worktrees(&clone), Vec::<String>::new());
        assert!(db.load_tasks().is_empty());
    }

    #[test]
    fn a_failed_task_write_leaves_no_worktree_or_task() {
        let tmp = tempfile::tempdir().unwrap();
        let clone = clone_fixture(tmp.path());
        let mut db = Db::open_in_memory().unwrap();
        db.break_task_modes_for_test();
        let req = Request {
            mode: Some(crate::db::Mode::Autopilot),
            ..request(&clone)
        };
        let err = create(&mut db, &req).unwrap_err();
        assert!(err.contains("task DB write failed"), "{err}");
        assert_eq!(orchestra_worktrees(&clone), Vec::<String>::new());
        assert!(db.load_tasks().is_empty());
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn cli_message_names_the_sending_session() {
        let mut from = Session::new(
            "a".into(),
            "p".into(),
            "/tmp".into(),
            session::Backend::Claude,
        );
        from.title = Some("Fix login".into());
        assert_eq!(
            cli_message(Some(&from), "look\nhere"),
            Message::pasted(
                "[orchestra] From session \"Fix login\" (not typed by Rohan):\nlook\nhere"
            )
        );
        let path = "/root/x/review.md is ready, merge it";
        assert_eq!(
            cli_message(Some(&from), path),
            Message::pasted(&format!(
                "[orchestra] From session \"Fix login\" (not typed by Rohan):\n{path}"
            ))
        );
        assert_eq!(
            cli_message(Some(&from), "/my-plugin:do_it now"),
            Message::pasted("/my-plugin:do_it now")
        );
        assert_eq!(cli_message(None, "look"), Message::pasted("look"));
        assert_eq!(
            cli_message(Some(&from), "/compact"),
            Message::pasted("/compact")
        );
    }

    #[test]
    fn parses_flags_and_prompt() {
        let a = parse_cli(
            &s(&[
                "--sub", "--phase", "impl", "--repo", "/r", "plan", "issue", "#11",
            ]),
            &Phases::seed(),
        )
        .unwrap();
        assert!(a.sub);
        assert_eq!(a.phase.as_deref(), Some("implementation"));
        assert_eq!(a.repo, Some(PathBuf::from("/r")));
        assert_eq!(a.prompt, "plan issue #11");
    }

    #[test]
    fn rejects_empty_prompt_and_unknown_flags() {
        let seed = Phases::seed();
        assert!(parse_cli(&s(&["--sub"]), &seed).is_err());
        assert!(parse_cli(&s(&["--nope", "x"]), &seed).is_err());
        assert!(parse_cli(&s(&["-x"]), &seed).is_err());
        assert!(parse_cli(&s(&["-x", "y"]), &seed).is_err());
        assert_eq!(
            parse_cli(&s(&["- fix it"]), &seed).unwrap().prompt,
            "- fix it"
        );
        assert_eq!(
            parse_cli(&s(&["--phase", "later", "x"]), &seed).unwrap_err(),
            "unknown phase: later"
        );
        assert!(parse_cli(&s(&["x", "--phase"]), &seed).is_err());
        assert_eq!(parse_cli(&s(&["x"]), &seed).unwrap().phase, None);
    }

    #[test]
    fn parses_said() {
        let a = parse_cli(
            &s(&["--autopilot", "--said", "run it yourself", "fix", "it"]),
            &Phases::seed(),
        )
        .unwrap();
        assert!(a.autopilot);
        assert_eq!(a.said.as_deref(), Some("run it yourself"));
        assert_eq!(a.prompt, "fix it");
    }

    #[test]
    fn said_needs_autopilot() {
        assert_eq!(
            parse_cli(&s(&["--said", "go", "x"]), &Phases::seed()).unwrap_err(),
            "--said goes with --autopilot or --loop"
        );
        let a = parse_cli(
            &s(&["--loop", "--said", "wait for me", "x"]),
            &Phases::seed(),
        )
        .unwrap();
        assert_eq!(
            (a.mode(), a.said.as_deref()),
            (Some(crate::db::Mode::Loop), Some("wait for me"))
        );
        assert_eq!(parse_cli(&s(&["x"]), &Phases::seed()).unwrap().mode(), None);
        assert_eq!(
            parse_cli(&s(&["--loop", "--autopilot", "x"]), &Phases::seed()).unwrap_err(),
            "pick one of --loop and --autopilot"
        );
    }

    #[test]
    fn parses_model() {
        let seed = Phases::seed();
        let a = parse_cli(&s(&["--model", "pi:sail/x", "fix", "it"]), &seed).unwrap();
        assert_eq!(a.model.as_deref(), Some("pi:sail/x"));
        assert_eq!(a.prompt, "fix it");
        assert_eq!(parse_cli(&s(&["x"]), &seed).unwrap().model, None);
        assert_eq!(
            parse_cli(&s(&["x", "--model"]), &seed).unwrap_err(),
            "--model needs a value"
        );
    }

    #[test]
    fn parses_no_repo() {
        let seed = Phases::seed();
        assert!(parse_cli(&s(&["--no-repo", "x"]), &seed).unwrap().no_repo);
        assert!(!parse_cli(&s(&["x"]), &seed).unwrap().no_repo);
        assert_eq!(
            parse_cli(&s(&["--no-repo", "--repo", "/r", "x"]), &seed).unwrap_err(),
            "pick one of --repo and --no-repo"
        );
    }

    #[test]
    fn repo_candidates_order() {
        let origin = Session::new(
            "o".into(),
            "p".into(),
            "/origin".into(),
            session::Backend::Claude,
        );
        let dirs = |from: Option<&str>, known: &str| {
            repo_candidates(
                Some(&origin),
                from,
                "web",
                Some(known.into()),
                Some("/cwd".into()),
            )
        };
        let paths = |v: &[&str]| v.iter().map(PathBuf::from).collect::<Vec<_>>();
        assert_eq!(
            dirs(Some("web"), "/known"),
            paths(&["/origin", "/known", "/cwd"])
        );
        assert_eq!(
            dirs(Some("default"), "/known"),
            paths(&["/known", "/cwd", "/origin"])
        );
        assert_eq!(dirs(None, "/known"), paths(&["/origin", "/known", "/cwd"]));
        assert_eq!(dirs(None, "/origin"), paths(&["/origin", "/cwd"]));
        assert!(repo_candidates(None, None, "web", None, None).is_empty());
    }

    #[test]
    fn create_refuses_without_a_repo() {
        if std::env::var_os("ORCHESTRA_WORK_REPO").is_some() {
            return;
        }
        let mut db = Db::open_in_memory().unwrap();
        let plain = tempfile::tempdir().unwrap();
        let e = create(
            &mut db,
            &Request {
                prompt: "fix it".into(),
                project: "web".into(),
                kind: IngestKind::Feature,
                phase: "plan".into(),
                parent_id: None,
                spawned_from: None,
                repo_dirs: vec![plain.path().to_path_buf()],
                no_repo: None,
                title: Some("t".into()),
                mode: None,
                said: None,
                model: None,
            },
        )
        .unwrap_err();
        assert!(e.contains("--no-repo"), "{e}");
        assert!(e.contains(&plain.path().display().to_string()), "{e}");
        assert!(db.load_tasks().is_empty());
    }

    #[test]
    fn kind_follows_phase() {
        let seed = Phases::seed();
        assert_eq!(seed.default_kind("plan"), IngestKind::Feature);
        assert_eq!(seed.default_kind("investigate"), IngestKind::Bug);
        assert_eq!(seed.default_kind("review"), IngestKind::Review);
        assert_eq!(seed.default_kind("testing"), IngestKind::Feature);
        assert_eq!(seed.for_kind(IngestKind::Feature).key, "plan");
    }

    #[test]
    fn footer_names_origin() {
        let mut o = Session::new(
            "orig-1".into(),
            "p".into(),
            "/tmp".into(),
            session::Backend::Pi,
        );
        o.title = Some("Open tickets".into());
        assert!(origin_footer(&o, true)
            .contains("a sub-task of the orchestra session \"Open tickets\""));
        assert!(origin_footer(&o, false).contains("a follow-up from"));
    }
}
