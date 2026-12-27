// calls.rs — Which `orchestra` commands an agent in a box may run here, and
// running them. A box is not trusted: it acts on its own task only, and a
// brief it names must be a document of that task. The box of a sub-task also
// has the brief its parent task gave it (`remote::briefs`).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::host::write_whole;
use super::proto::{CallReply, MAX_FRAME};
use crate::db::{Db, TaskRecord};
use crate::phases::Phases;
use crate::session::Session;
use crate::task::{Cmd, Role};
use crate::{lead, paths, spawn, task};

const LIMIT: Duration = Duration::from_secs(600);
/// How long the answer to a call is kept.
const KEPT: Duration = Duration::from_secs(3600);
const MAX_NOTICE: usize = 2000;
/// Characters in one argument of any other call.
const MAX_ARG: usize = 100_000;
/// Output that fits in a frame with its JSON escapes.
const MAX_OUTPUT: usize = MAX_FRAME / 8;

/// The arguments to run for `args`, or why they are refused. `is_local`:
/// whether the brief would go to a worker that runs here. `on_a_box`: whether
/// the session of this name or id runs on a Sailbox.
pub fn check(
    args: &[String],
    task: Option<&TaskRecord>,
    phases: &Phases,
    docs_dir: &Path,
    is_local: &dyn Fn(Role, &Path) -> bool,
    on_a_box: &dyn Fn(&str) -> bool,
) -> Result<Vec<String>, String> {
    // Its texts are shown here.
    let longest = args.iter().map(|a| a.chars().count()).max().unwrap_or(0);
    let args: Vec<String> = args
        .iter()
        .map(|a| super::without_controls(a).collect())
        .collect();
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let shown: Vec<String> = words.iter().take(2).map(|w| super::plain(w)).collect();
    let refused = || {
        format!(
            "not available from a Sailbox: {}. Ask the task's orchestrator or Rohan.",
            shown.join(" ")
        )
    };
    if words.first() == Some(&"project") && longest > MAX_NOTICE {
        return Err(format!("a notice has at most {MAX_NOTICE} characters"));
    }
    if longest > MAX_ARG {
        return Err(format!("an argument has at most {MAX_ARG} characters"));
    }
    match words.as_slice() {
        ["phase", "list"] | ["version" | "--version" | "-V" | "help" | "--help" | "-h"] => Ok(args),
        ["project", "notify" | "ask", ..] => match lead::parse_cli(&args[1..])? {
            lead::Cmd::Notify { .. } | lead::Cmd::Ask { .. } => Ok(args),
            _ => Err(refused()),
        },
        ["task", ..] => {
            let (cmd, key) = task::parse_cli(&args[1..], phases)?;
            let own = task.ok_or("this session has no task")?;
            if key.is_some_and(|k| k != own.id && k != task::short_id(&own.id)) {
                return Err("a Sailbox can only act on its own task".into());
            }
            let mut out = without_task(&args);
            match cmd {
                Cmd::Status
                | Cmd::Goal
                | Cmd::Move { .. }
                | Cmd::Approve { .. }
                | Cmd::Merge { .. }
                | Cmd::Mode { .. }
                | Cmd::Model { .. }
                | Cmd::Doc(_)
                | Cmd::ParentCommit
                | Cmd::FeedbackAdd { .. } => {}
                Cmd::WorkerStart {
                    role,
                    brief,
                    parallel,
                    no_repo,
                    remote,
                    ..
                } => {
                    if no_repo || remote == Some(false) {
                        return Err(
                            "a worker started from a Sailbox runs on one too: leave out --no-repo and --local"
                                .into(),
                        );
                    }
                    let brief = own_document(&brief, docs_dir)?;
                    if !parallel && is_local(role, &brief) {
                        return Err(format!(
                            "the {} of this task runs on the main machine; ask its orchestrator there or Rohan",
                            role.as_str()
                        ));
                    }
                    for i in 1..out.len() {
                        if out[i - 1] == "--brief" {
                            out[i] = brief.to_string_lossy().into_owned();
                        }
                    }
                    if remote.is_none() {
                        out.push("--remote".into());
                    }
                }
                Cmd::WorkerPromote {
                    session, worktree, ..
                } => {
                    if worktree.is_some() {
                        return Err("--worktree is for a worker on the main machine".into());
                    }
                    if !on_a_box(&session) {
                        return Err("only a worker on a Sailbox can be promoted from one".into());
                    }
                }
                _ => return Err(refused()),
            }
            // Its own id, whatever the pane or the environment would say.
            out.extend(["--task".into(), own.id.clone()]);
            Ok(out)
        }
        _ => Err(refused()),
    }
}

/// `args` without `--task <key>`; a quoted text that reads `--task` stays.
fn without_task(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let alone = [
            "--parallel",
            "--same-card",
            "--no-repo",
            "--remote",
            "--local",
        ]
        .contains(&a.as_str());
        let value = (a.starts_with("--") && !alone).then(|| it.next()).flatten();
        if a != "--task" {
            out.push(a.clone());
            out.extend(value.cloned());
        }
    }
    out
}

/// `brief` when it is a file, not a link, right in the task's directory.
fn own_document(brief: &Path, docs_dir: &Path) -> Result<PathBuf, String> {
    super::document_in(docs_dir, brief)
        .filter(|file| file == brief)
        .ok_or_else(|| format!("--brief must name a document in {}", docs_dir.display()))
}

fn stored(sess: &Session, id: &str) -> PathBuf {
    super::dir(&sess.id)
        .join("calls")
        .join(format!("{id}.json"))
}

/// A box asks again within minutes, or not at all.
fn forget_old(replies: Option<&Path>) {
    for e in replies
        .and_then(|d| std::fs::read_dir(d).ok())
        .into_iter()
        .flatten()
        .flatten()
    {
        let time = e.metadata().and_then(|m| m.modified());
        let age = time.ok().and_then(|t| t.elapsed().ok());
        if age.is_some_and(|a| a > KEPT) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Run a call of the agent of `sess`. A call that ran already, sent again
/// after a lost connection, is answered as before.
pub fn run(sess: &Session, id: &str, args: &[String]) -> CallReply {
    let reply = |code, stdout, stderr| CallReply {
        id: id.to_string(),
        code,
        stdout,
        stderr,
    };
    if uuid::Uuid::parse_str(id).is_err() {
        return reply(1, String::new(), "a bad call\n".into());
    }
    let file = stored(sess, id);
    forget_old(file.parent());
    let before = std::fs::read_to_string(&file).ok();
    if let Some(r) = before.and_then(|t| serde_json::from_str(&t).ok()) {
        return r;
    }
    let db = match Db::open_default() {
        Ok(db) => db,
        Err(e) => return reply(1, String::new(), format!("orchestra: {e}\n")),
    };
    let own = db.task_for_session(&sess.id).map(|(t, _)| t);
    let docs = own.as_ref().map(|t| paths::task_dir(&t.id));
    let checked = check(
        args,
        own.as_ref(),
        &db.phases(),
        docs.as_deref().unwrap_or(Path::new("/nonexistent")),
        &|role, brief| {
            let worker = |t: &TaskRecord| task::worker_for(&db, &t.id, role, brief);
            own.as_ref().and_then(worker).is_some_and(|s| !s.remote)
        },
        &|s| spawn::find_session(s).is_some_and(|s| s.remote),
    );
    drop(db);
    let words: Vec<&str> = args
        .iter()
        .take(2)
        .map(String::as_str)
        .filter(|w| super::proto::safe_name(w))
        .collect();
    let r = match checked {
        Ok(a) => {
            super::log(&format!("{} calls {}", sess.name, words.join(" ")));
            let (code, out, err) = execute(sess, &a);
            reply(code, out, err)
        }
        Err(e) => {
            super::log(&format!("{} refused: {}", sess.name, words.join(" ")));
            reply(1, String::new(), format!("{e}\n"))
        }
    };
    let _ = write_whole(&file, &serde_json::to_vec(&r).unwrap_or_default());
    r
}

fn execute(sess: &Session, args: &[String]) -> (i32, String, String) {
    use std::os::unix::process::CommandExt;
    let failed = |e: String| (1, String::new(), format!("orchestra: {e}\n"));
    let tmp = super::work::Temp::new("out");
    let tmp_err = super::work::Temp::new("err");
    let files = std::fs::File::create(&tmp.0)
        .and_then(|a| std::fs::File::create(&tmp_err.0).map(|b| (a, b)));
    let (out, err) = match files {
        Ok(f) => f,
        Err(e) => return failed(e.to_string()),
    };
    let mut c = Command::new(crate::session::orchestra_bin());
    c.args(args)
        .current_dir(&sess.worktree_path)
        // How orchestra knows who asks (`spawn::current_session`).
        .env("CLAUDE_CODE_SESSION_ID", &sess.id)
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        // It goes on when it stops this session.
        .process_group(0);
    let mut child = match c.spawn() {
        Ok(c) => c,
        Err(e) => return failed(e.to_string()),
    };
    let started = Instant::now();
    let code = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s.code().unwrap_or(1),
            Ok(None) if started.elapsed() < LIMIT => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return failed("the command took more than 10 minutes".into());
            }
        }
    };
    (code, cut(&tmp.0), cut(&tmp_err.0))
}

/// The first `MAX_OUTPUT` bytes of a file as text.
fn cut(file: &Path) -> String {
    use std::io::Read;
    let mut b = Vec::new();
    if let Ok(f) = std::fs::File::open(file) {
        let _ = f.take(MAX_OUTPUT as u64 + 1).read_to_end(&mut b);
    }
    let more = b.len() > MAX_OUTPUT;
    b.truncate(MAX_OUTPUT);
    let mut s = String::from_utf8_lossy(&b).into_owned();
    if more {
        s.push_str("\n[cut]\n");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::IngestKind;

    #[test]
    fn old_replies_are_forgotten() {
        let tmp = tempfile::tempdir().unwrap();
        for (name, secs) in [("old", 3700), ("new", 100)] {
            let f = std::fs::File::create(tmp.path().join(name)).unwrap();
            let then = std::time::SystemTime::now() - Duration::from_secs(secs);
            f.set_modified(then).unwrap();
        }
        forget_old(Some(tmp.path()));
        assert!(!tmp.path().join("old").exists() && tmp.path().join("new").exists());
    }

    #[test]
    fn a_box_acts_on_its_own_task_only() {
        let mut db = Db::open_in_memory().unwrap();
        let id = db
            .create_task("t", "default", IngestKind::Feature, "plan", None)
            .unwrap()
            .id;
        let task = db.task(&id).unwrap();
        let phases = db.phases();
        let tmp = tempfile::tempdir().unwrap();
        let docs = tmp.path();
        std::fs::write(docs.join("impl-plan.md"), "x").unwrap();
        std::fs::write(docs.join(".hidden"), "x").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", docs.join("link.md")).unwrap();
        let split = |line: &str| -> Vec<String> {
            line.replace("$D", &docs.to_string_lossy())
                .split('|')
                .map(String::from)
                .collect()
        };
        let local = |role: Role, _: &Path| role == Role::Reviewer;
        let boxed = |s: &str| s == "w-1";
        let run = |line: &str| check(&split(line), Some(&task), &phases, docs, &local, &boxed);
        let own = format!("--task|{id}");
        let short = task::short_id(&id);
        let same_card = format!(
            "task|worker|start|--parallel|--same-card|{own}|--role|tester|--brief|$D/impl-plan.md"
        );
        for (line, want) in [
            ("task|status", format!("task|status|{own}")),
            (
                &*format!("task|status|--task|{short}"),
                format!("task|status|{own}"),
            ),
            (
                &*format!("task|--task|{id}|goal"),
                format!("task|goal|{own}"),
            ),
            ("task|move|review", format!("task|move|review|{own}")),
            ("task|doc|plan", format!("task|doc|plan|{own}")),
            ("task|parent-commit", format!("task|parent-commit|{own}")),
            (
                "task|worker|promote|w-1",
                format!("task|worker|promote|w-1|{own}"),
            ),
            ("task|mode", format!("task|mode|{own}")),
            (
                "task|approve|plan|--said|--task",
                format!("task|approve|plan|--said|--task|{own}"),
            ),
            (
                "task|worker|start|--role|implementer|--brief|$D/impl-plan.md",
                format!(
                    "task|worker|start|--role|implementer|--brief|$D/impl-plan.md|--remote|{own}"
                ),
            ),
            (
                same_card.as_str(),
                format!(
                    "task|worker|start|--parallel|--same-card|--role|tester|--brief|$D/impl-plan.md|--remote|{own}"
                ),
            ),
            // A title that reads like an option is no option.
            (
                "task|worker|start|--role|tester|--title|--remote|--brief|$D/impl-plan.md",
                format!(
                    "task|worker|start|--role|tester|--title|--remote|--brief|$D/impl-plan.md|--remote|{own}"
                ),
            ),
            (
                "task|worker|start|--role|reviewer|--parallel|--brief|$D/impl-plan.md|--remote",
                format!(
                    "task|worker|start|--role|reviewer|--parallel|--brief|$D/impl-plan.md|--remote|{own}"
                ),
            ),
            (
                "task|approve|plan|--said|a\x1b]52;c;aGk=\x07b",
                format!("task|approve|plan|--said|a]52;c;aGk=b|{own}"),
            ),
            ("project|notify|he\x1b[2Jllo", "project|notify|he[2Jllo".into()),
            ("project|notify|hello", "project|notify|hello".into()),
            ("project|ask|which one?", "project|ask|which one?".into()),
            ("project|ask|--clear", "project|ask|--clear".into()),
            ("phase|list", "phase|list".into()),
            ("version", "version".into()),
        ] {
            assert_eq!(run(line).unwrap(), split(&want), "{line}");
        }
        let whole = format!("task|approve|plan|--said|{}", "é".repeat(MAX_ARG));
        assert_eq!(run(&whole).unwrap(), split(&format!("{whole}|{own}")));
        let longer = format!("{whole}é");
        let long = format!("project|notify|{}", "a".repeat(2001));
        for (line, why) in [
            ("task|status|--task|other", "own task"),
            ("task|status|--task|t", "own task"),
            ("task|status|--task", "needs a value"),
            ("task|status|--task=x", "unknown option"),
            ("task|list", "not available"),
            ("task|feedback|list", "not available"),
            ("task|mode|autopilot|--project|x", "not available"),
            (
                "task|worker|start|--role|tester|--brief|/etc/passwd",
                "--brief must",
            ),
            (
                "task|worker|start|--role|tester|--brief|$D/link.md",
                "--brief must",
            ),
            (
                "task|worker|start|--role|tester|--brief|$D/../x.md",
                "--brief must",
            ),
            (
                "task|worker|start|--role|tester|--brief|$D/.hidden",
                "--brief must",
            ),
            (
                "task|worker|start|--role|tester|--brief|$D/none.md",
                "--brief must",
            ),
            (
                "task|worker|start|--role|tester|--brief|$D/impl-plan.md|--no-repo",
                "--no-repo",
            ),
            (
                "task|worker|start|--role|tester|--brief|$D/impl-plan.md|--local",
                "--local",
            ),
            (
                "task|worker|start|--role|reviewer|--brief|$D/impl-plan.md",
                "the reviewer of this task runs on the main machine; ask",
            ),
            ("spawn|x", "not available from a Sailbox: spawn x"),
            ("send|a|b", "not available"),
            ("artifact|publish|x.html", "not available"),
            ("resume|x|y", "not available"),
            (
                "task|worker|promote|w-2",
                "only a worker on a Sailbox can be promoted",
            ),
            (
                "task|worker|promote|w-1|--worktree|/x",
                "--worktree is for a worker on the main machine",
            ),
            ("project|delete|x", "not available"),
            ("phase|remove|x", "not available"),
            ("prod-access|x", "not available"),
            ("upgrade", "not available"),
            (&long, "at most 2000"),
            (&longer, "at most 100000"),
        ] {
            let e = run(line).unwrap_err();
            assert!(e.contains(why), "{line}: {e}");
        }
        let e = check(&split("task|status"), None, &phases, docs, &local, &boxed).unwrap_err();
        assert_eq!(e, "this session has no task");
    }
}
