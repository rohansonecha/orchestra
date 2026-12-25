// setup.rs — Make a Sailbox for a session and fill it: this binary, the repo
// at the same path, the files its agent needs, and access to the services it
// uses. No token goes into the box: Sail holds them and adds them to requests
// that the box's egress policy names (`policy_document`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use super::proto::safe_name;
use super::{host, work, RemoteBox};
use crate::config::Config;
use crate::db::Db;
use crate::sailbox::{NewBox, Sail, SailError};
use crate::session::{sq, Backend, Session};
use crate::{history, paths, repo, session, switch};

const CLAUDE_SECRET: &str = "CLAUDE_TOKEN";
const GITHUB_SECRET: &str = "GITHUB_TOKEN";
const SAIL_SECRET: &str = "SAIL_KEY";
const SECRETS: [&str; 3] = [CLAUDE_SECRET, GITHUB_SECRET, SAIL_SECRET];
/// In Stored: egress policies of ours may be at Sail.
const POLICIES: &str = "POLICIES";

/// What tells this installation's secrets and policies from those of another
/// one with the same Sail account.
fn short_install_id() -> Result<String, String> {
    Ok(super::install_id()?.chars().take(8).collect())
}

/// The name at Sail of one of `SECRETS`.
fn secret_name(install: &str, secret: &str) -> String {
    format!("ORCHESTRA_{install}_{secret}")
}

/// How the names of our egress policies start.
fn policy_prefix(install: &str) -> String {
    format!("orchestra-{install}-")
}

/// Asked of Sail: sleep after this long without traffic. A real box did not
/// do it within 20 minutes, so do not count on it: the link puts a box to
/// sleep, and the watcher one without a link (upkeep.rs).
const AUTO_SLEEP: u32 = 600;
/// Sail ends a box nobody used for this long; its work was saved here.
const IDLE_END: u32 = 14 * 24 * 3600;
const TEST_LIFETIME: u32 = 4 * 3600;
const MAX_BUNDLE: u64 = 1 << 30;
/// Boxes of one session that may be lost within an hour before we stop
/// making new ones.
const MAX_LOST: usize = 3;
const PI_PACKAGE: &str = "@earendil-works/pi-coding-agent";

/// What a person should read about a failed call.
pub fn said(e: SailError) -> String {
    if e.status == 402 {
        return "Sail: out of credits; add some, then press Enter".into();
    }
    e.text
}

/// A box that is ready for an agent.
pub struct Ready {
    pub row: RemoteBox,
    /// It is new.
    pub new: bool,
    /// It replaces one that was lost, whose work was saved here at this time.
    pub replaced: Option<u64>,
}

/// Why no agent of this kind can run on a Sailbox.
pub fn refusal_for(backend: Backend) -> Option<String> {
    if backend == Backend::Codex {
        return Some("Codex cannot run on a Sailbox yet: use claude or pi".into());
    }
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return Some("remote agents need orchestra on Linux x86_64".into());
    }
    Sail::open().err().map(said)
}

/// Why `sess` cannot run on a Sailbox; checked before anything is made.
pub fn refusal(sess: &Session) -> Option<String> {
    if let Some(e) = refusal_for(sess.backend) {
        return Some(e);
    }
    if !repo::is_inside_repo(Path::new(&sess.worktree_path)) {
        return Some(format!(
            "{} is not in a git repository; a remote agent needs one",
            sess.worktree_path
        ));
    }
    None
}

/// The box of `sess`, made and filled if there is none. `say` gets a line for
/// each step.
pub fn ensure_box(db: &Db, sess: &Session, say: &dyn Fn(&str)) -> Result<Ready, String> {
    if let Some(e) = refusal(sess) {
        return Err(e);
    }
    let sail = Sail::open().map_err(said)?;
    if let Some(row) = db.remote_of(&sess.id)?.filter(|r| !r.box_id.is_empty()) {
        let (known, status) = match sail.get(&row.box_id) {
            Ok(b) => (!b.ended(), b.status),
            Err(e) if e.not_found() => (false, String::new()),
            Err(e) => return Err(said(e)),
        };
        if known && row.ready_at > 0 {
            let row = if row.worktree == sess.worktree_path {
                row
            } else {
                let sleeping = matches!(status.as_str(), "sleeping" | "paused" | "pausing");
                move_box(&sail, db, sess, &row, sleeping, say)?;
                db.remote_of(&sess.id)?.ok_or("the Sailbox was ended")?
            };
            let replaced = lost_before(db, &row)?.map(|r| r.saved_at);
            let new = false;
            return Ok(Ready { row, new, replaced });
        }
        if !known {
            super::lost(db, &row, "Sail no longer has it");
        }
    }
    let before = db.remote_all_of(&sess.id)?;
    let row = match db.remote_of(&sess.id)? {
        // One whose making was cut short; `make` fills it at the folder of now.
        Some(row) if row.worktree != sess.worktree_path => {
            set_place(db, sess, &row)?;
            db.remote_of(&sess.id)?.ok_or("the Sailbox was ended")?
        }
        Some(row) => row,
        None => {
            let recent = session::unix_now().saturating_sub(3600);
            let lost = before
                .iter()
                .filter(|r| r.state == super::LOST && r.ended_at > recent)
                .count();
            if lost > MAX_LOST {
                return Err(format!(
                    "{lost} Sailboxes were lost within an hour; not making another one yet"
                ));
            }
            let wt = Path::new(&sess.worktree_path);
            let root = sess
                .repo_root
                .clone()
                .or_else(|| repo::detect(wt).map(|r| r.root.to_string_lossy().into_owned()));
            let n = before.len() + 1;
            let row = RemoteBox {
                external_id: format!("{}:{}:{n}", super::install_id()?, sess.id),
                session_id: sess.id.clone(),
                state: super::STARTING.into(),
                created_at: session::unix_now(),
                repo_root: root.unwrap_or_default(),
                worktree: sess.worktree_path.clone(),
                branch: sess.branch.clone().unwrap_or_default(),
                ..Default::default()
            };
            // Before the create: a box is never without a row.
            db.remote_add(&row)
                .map_err(|e| format!("DB write failed: {e}"))?;
            row
        }
    };
    let replaced = lost_before(db, &row)?;
    // Asleep since a try that failed: this one wakes it.
    let _ = db.remote_set_state(&row.external_id, super::STARTING, "");
    let made = make(&sail, db, sess, &row, replaced.as_ref(), say).and_then(|()| {
        db.remote_set_ready(&row.external_id, session::unix_now())
            .map_err(|e| format!("DB write failed: {e}"))
    });
    match made {
        Ok(()) => {
            let _ = db.remote_set_state(&row.external_id, super::RUNNING, "");
            let row = db.remote_of(&sess.id)?.ok_or("the Sailbox was ended")?;
            Ok(Ready {
                row,
                new: true,
                replaced: replaced.map(|r| r.saved_at),
            })
        }
        Err(e) => {
            let slept = rest(&sail, db, &row);
            if let Err(why) = &slept {
                super::log(&format!("{}: its Sailbox does not sleep: {why}", sess.name));
            }
            let asleep = slept == Ok(true);
            let state = if asleep {
                super::SLEEPING
            } else {
                super::STARTING
            };
            let _ = db.remote_set_state(&row.external_id, state, &e);
            Err(e)
        }
    }
}

fn set_place(db: &Db, sess: &Session, row: &RemoteBox) -> Result<(), String> {
    let branch = sess.branch.as_deref().unwrap_or_default();
    db.remote_set_place(&row.external_id, &sess.worktree_path, branch)
        .map_err(|e| format!("DB write failed: {e}"))
}

/// Bring a box to the folder, branch and task its session has now
/// (`worker promote`). Every step may run twice.
fn move_box(
    sail: &Sail,
    db: &Db,
    sess: &Session,
    row: &RemoteBox,
    sleeping: bool,
    say: &dyn Fn(&str),
) -> Result<(), String> {
    say("Moving its repo to a worktree of its own …");
    let id = &row.box_id;
    if sleeping {
        sail.resume(id).map_err(said)?;
    }
    stop_host(sail, id)?;
    let log = |dir: &str| {
        let dir = history::claude_project_dir(dir);
        dir.to_string_lossy().into_owned()
    };
    let task = db.task_for_session(&sess.id).map(|(t, _)| t.id);
    let briefs: Vec<String> = brief_paths(db, sess);
    let script = move_script(&Move {
        old: &row.worktree,
        new: &sess.worktree_path,
        branch: sess.branch.as_deref().unwrap_or_default(),
        old_log: &log(&row.worktree),
        new_log: &log(&sess.worktree_path),
        tasks: &paths::tasks_dir().to_string_lossy(),
        former: &paths::state_dir().join("former-tasks").to_string_lossy(),
        own_task: &task.unwrap_or_default(),
        briefs: &briefs,
    });
    run(sail, id, &script, 180)?;
    put_binary(sail, id)?;
    if sess.backend == Backend::Pi {
        claim_here(sess)?;
        let claim = format!(
            "{} remote-claim {} {}",
            sq(&super::box_bin()),
            sq(&sess.pi_session_dir().to_string_lossy()),
            sq(&sess.worktree_path)
        );
        run(sail, id, &claim, 60)?;
    }
    start_host(sail, id)?;
    db.remote_set_state(&row.external_id, super::RUNNING, "")
        .map_err(|e| format!("DB write failed: {e}"))?;
    set_place(db, sess, row)
}

/// Write the folder of `sess` into its pi conversation here, as `pi-open` does
/// in the box. The link appends by offset: this copy must stay a beginning of
/// the box's file, so both change while nothing is connected.
fn claim_here(sess: &Session) -> Result<(), String> {
    if sess.backend != Backend::Pi {
        return Ok(());
    }
    history::claim_pi_dir(&sess.pi_session_dir(), &sess.worktree_path)
        .map_err(|e| format!("cannot update the pi conversation: {e}"))
}

/// The briefs of its parent task that a box has.
fn brief_paths(db: &Db, sess: &Session) -> Vec<String> {
    let briefs = super::briefs(db, sess).into_iter();
    briefs
        .map(|(_, p)| p.to_string_lossy().into_owned())
        .collect()
}

/// What `move_script` moves: paths in the box.
struct Move<'a> {
    old: &'a str,
    new: &'a str,
    branch: &'a str,
    /// The folders of Claude Code's transcripts for `old` and `new`.
    old_log: &'a str,
    new_log: &'a str,
    tasks: &'a str,
    /// Where the documents of other tasks go.
    former: &'a str,
    own_task: &'a str,
    /// Files in `tasks` that stay: the agent wrote them until its host was
    /// stopped, so the box may have the only copy of the last lines.
    briefs: &'a [String],
}

/// Deletes nothing, and goes on where an earlier run was cut short. The repo
/// goes through `$old.moving`: the new folder can be inside the old one.
const MOVE: &str = r#"
has_brief() {
  for f in "$1"/*; do
    if [ -e "$f" ] && is_brief "$f"; then return 0; fi
  done
  return 1
}
if [ ! -e "$new/.git" ]; then
  [ -e "$old.moving/.git" ] || mv -T "$old" "$old.moving"
  mkdir -p "$(dirname "$new")"
  mv -T "$old.moving" "$new"
fi
[ -e "$old" ] || ln -s "$new" "$old"
cd "$new"
if [ "$(git symbolic-ref -q --short HEAD || true)" != "$branch" ]; then
  if git symbolic-ref -q HEAD > /dev/null; then
    git branch -M "$branch"
    git branch --unset-upstream 2> /dev/null || true
  else
    git checkout -q -b "$branch"
  fi
fi
if [ -d "$old_log" ] && [ ! -e "$new_log" ]; then mv -T "$old_log" "$new_log"; fi
mkdir -p "$former"
for d in "$tasks"/*/; do
  [ -d "$d" ] || continue
  n="$(basename "$d")"
  [ "$n" != "$own_task" ] || continue
  to="$former/$n.$(date +%s%N)"
  if ! has_brief "$tasks/$n"; then
    mv -T "$tasks/$n" "$to"
    continue
  fi
  for f in "$tasks/$n"/* "$tasks/$n"/.[!.]* "$tasks/$n"/..?*; do
    [ -e "$f" ] || [ -L "$f" ] || continue
    if ! is_brief "$f"; then
      mkdir -p "$to"
      mv -T "$f" "$to/$(basename "$f")"
    fi
  done
done
"#;

fn move_script(m: &Move) -> String {
    let values = [
        ("old", m.old),
        ("new", m.new),
        ("branch", m.branch),
        ("old_log", m.old_log),
        ("new_log", m.new_log),
        ("tasks", m.tasks),
        ("former", m.former),
        ("own_task", m.own_task),
    ];
    let set: String = values
        .iter()
        .map(|(name, v)| format!("{name}={}\n", sq(v)))
        .collect();
    // As literal patterns; the empty one stands for no brief.
    let briefs: String = m.briefs.iter().map(|b| format!("|{}", sq(b))).collect();
    set + &format!("is_brief() {{ case \"$1\" in ''{briefs}) ;; *) return 1 ;; esac; }}\n") + MOVE
}

/// The box that `row` replaces: the last one an agent ran in, if it was lost.
/// Tries that did not get that far do not count.
fn lost_before(db: &Db, row: &RemoteBox) -> Result<Option<RemoteBox>, String> {
    let all = db.remote_all_of(&row.session_id)?;
    let last = all
        .into_iter()
        .rev()
        .find(|r| r.ready_at > 0 && r.external_id != row.external_id);
    Ok(last.filter(|r| r.state == super::LOST))
}

/// Put a box that could not be filled to sleep, so that it costs nothing until
/// the next try, whose first call wakes it. False when there is none.
fn rest(sail: &Sail, db: &Db, row: &RemoteBox) -> Result<bool, String> {
    // `make` noted its id.
    let now = db.remote_of(&row.session_id)?;
    let made = now.filter(|r| r.external_id == row.external_id && !r.box_id.is_empty());
    let Some(id) = made.map(|r| r.box_id) else {
        return Ok(false);
    };
    let status = sail.get(&id).map_err(said)?.status;
    if super::state_of(&status) != Some(super::SLEEPING) {
        sail.sleep(&id).map_err(said)?;
    }
    Ok(true)
}

fn make(
    sail: &Sail,
    db: &Db,
    sess: &Session,
    row: &RemoteBox,
    replaced: Option<&RemoteBox>,
    say: &dyn Fn(&str),
) -> Result<(), String> {
    let wt = Path::new(&sess.worktree_path);
    // First what can fail here, before a machine is started.
    claim_here(sess)?;
    // Work of the lost box that is not in the worktree goes on, not what is.
    let aside = replaced.filter(|_| super::kept_aside(&sess.id));
    let keep = work::Keep {
        under: super::kept_namespace(&sess.id),
        agreed: "",
    };
    let (snap, refs, bundle) = {
        let _lock = super::lock_worktree(wt)?;
        pack_repo(sess, aside.is_some(), &keep)?
    };
    let files = pack_files(sess)?;
    let c = Config::load().remote;
    say(&format!(
        "Creating a Sailbox (up to {} vCPU, {} GiB memory) …",
        c.vcpus, c.memory_gib
    ));
    let policy = access(sail, sess)?;
    let app = sail.app_id(super::app_name()).map_err(said)?;
    let mut new = NewBox::new(&app, &format!("orchestra-{}", sess.name), &row.external_id);
    new.image = "BASE_IMAGE_DEVBOX";
    (new.vcpus, new.memory_gib, new.disk_gib) = (c.vcpus, c.memory_gib, c.disk_gib);
    new.sleep_after = Some(AUTO_SLEEP);
    new.terminate_after_idle = Some(IDLE_END);
    new.policy = Some(policy.clone());
    if crate::tmux::test_mode() {
        new.max_lifetime = Some(TEST_LIFETIME);
    }
    let made = sail.create(&new, &row.external_id).map_err(said)?;
    let id = made.id.as_str();
    db.remote_set_box(&row.external_id, id, &policy)
        .map_err(|e| format!("DB write failed: {e}"))?;

    say("Copying orchestra, the repo and the agent's files …");
    // A box whose filling was cut short starts again from nothing.
    let clear = format!(
        "rm -rf {}; mkdir -p {}",
        sq(&sess.worktree_path),
        sq(&home())
    );
    run(sail, id, &clear, 60)?;
    put_binary(sail, id)?;
    let state = paths::state_dir();
    let there = |name: &str| state.join(name).to_string_lossy().into_owned();
    put(sail, id, &bundle.0, &there("setup.bundle"), 0o600)?;
    put(sail, id, &files.0, &there("setup.tar"), 0o600)?;
    let snap_json = serde_json::to_string(&snap).map_err(|e| e.to_string())?;
    let mut script = format!(
        "{unpack}\n{bin} remote-apply {dir} {bundle} {snap} '' ''\nrm -f {bundle}\ncd {dir}\n",
        unpack = unpack(&there("setup.tar")),
        bin = sq(&there("bin/orchestra")),
        dir = sq(&sess.worktree_path),
        bundle = sq(&there("setup.bundle")),
        snap = sq(&snap_json),
    );
    let excluded = work::git(
        wt,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "info/exclude",
        ],
    )
    .ok()
    .and_then(|p| std::fs::read_to_string(p).ok())
    .unwrap_or_default();
    script += &format!("printf %s {} > .git/info/exclude\n", sq(&excluded));
    for key in ["user.name", "user.email"] {
        if let Ok(v) = work::git(wt, &["config", key]) {
            script += &format!("git config {key} {}\n", sq(&v));
        }
    }
    let origin = origin_of(wt);
    if let Some(url) = origin.as_deref().and_then(https_origin) {
        script += &format!("git remote add origin {}\n", sq(&url));
    }
    if github(sess).is_some() {
        script += &format!(
            "git config credential.https://github.com.helper {}\n",
            sq(CREDENTIAL_HELPER)
        );
    }
    run(sail, id, &script, 180)?;
    if sess.backend == Backend::Pi {
        say("Installing pi …");
        install_pi(sail, id)?;
    }
    setup_scripts(sail, id, sess, row, say)?;
    start_host(sail, id)?;
    let ns = super::namespace(&sess.id);
    work::import(wt, None, &ns, &snap, Some(&refs), Some(&keep))?;
    // Both sides have this work now. With work kept aside it is what they had
    // before each changed it: so the agent is given our version to merge.
    let (head, tree) = match aside {
        Some(r) => (&r.last_head, &r.last_tree),
        None => {
            super::settle_aside(db, row);
            (&snap.head, &snap.tree)
        }
    };
    db.remote_set_saved(&row.external_id, head, tree, session::unix_now())
        .map_err(|e| format!("DB write failed: {e}"))
}

/// git asks it for a password; the box has only a placeholder for one.
const CREDENTIAL_HELPER: &str =
    "!f() { echo username=x-access-token; echo \"password=$ORCHESTRA_GIT_TOKEN\"; }; f";

fn home() -> String {
    paths::home().to_string_lossy().into_owned()
}

/// Run a shell script in the box, its home the same path as here. Tried again
/// when Sail was busy: every script here may run twice.
pub fn run(sail: &Sail, id: &str, script: &str, secs: u64) -> Result<String, String> {
    let script = format!(
        "export HOME={} {}=1\nset -e\n{script}",
        sq(&home()),
        host::IN_BOX
    );
    let mut tries = 0;
    loop {
        tries += 1;
        match sail.sh(id, &script, secs) {
            Err(e) if e.passing() && tries < 3 => std::thread::sleep(Duration::from_secs(tries)),
            r => return r.map_err(said),
        }
    }
}

fn put(sail: &Sail, id: &str, from: &Path, to: &str, mode: u32) -> Result<(), String> {
    sail.put_file(id, from, to, mode).map_err(said)
}

/// The script line that unpacks what `pack` made, at the same paths.
fn unpack(tar: &str) -> String {
    let tar = sq(tar);
    format!("tar -C / --no-overwrite-dir -xf {tar}; rm -f {tar}")
}

/// Put this program in the box.
pub fn put_binary(sail: &Sail, id: &str) -> Result<(), String> {
    let here = super::own_exe();
    let to = paths::state_dir().join("bin/orchestra");
    let to = to.to_string_lossy();
    // Renamed into place: the old one may be running.
    let tmp = format!("{to}.new");
    put(sail, id, &here, &tmp, 0o755)?;
    let script = format!(
        "mv -f {} {}; ln -sf {} /usr/local/bin/orchestra",
        sq(&tmp),
        sq(&to),
        sq(&to)
    );
    run(sail, id, &script, 60).map(|_| ())
}

/// Start the host unless it runs. Started through Sail's exec, it has the
/// variables of the egress policy.
pub fn start_host(sail: &Sail, id: &str) -> Result<(), String> {
    let bin = paths::state_dir().join("bin/orchestra");
    let script = format!("{} remote-host", sq(&bin.to_string_lossy()));
    run(sail, id, &script, 30).map(|_| ())
}

/// End the host, and its agent with it.
pub fn stop_host(sail: &Sail, id: &str) -> Result<(), String> {
    let script = "pkill -f '[r]emote-host --serve' || true; \
        for i in 1 2 3 4 5 6 7 8 9 10; do pgrep -f '[r]emote-host --serve' >/dev/null || exit 0; \
        sleep 0.2; done; pkill -9 -f '[r]emote-host --serve' || true";
    run(sail, id, script, 30).map(|_| ())
}

fn install_pi(sail: &Sail, id: &str) -> Result<(), String> {
    let out = Command::new("pi")
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("pi not runnable: {e}"))?;
    let both = [out.stdout, out.stderr].concat();
    let version = String::from_utf8_lossy(&both).trim().to_string();
    if version.is_empty()
        || !version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
    {
        return Err("cannot tell which version of pi runs here".into());
    }
    let script = format!(
        "[ \"$(pi --version 2>&1)\" = {version} ] || npm install -g --silent {PI_PACKAGE}@{version}"
    );
    run(sail, id, &script, 300).map(|_| ())
}

/// ~/.orchestra/remote-setup.sh and the repo's own script, run in the
/// worktree. One that fails does not stop the start.
fn setup_scripts(
    sail: &Sail,
    id: &str,
    sess: &Session,
    row: &RemoteBox,
    say: &dyn Fn(&str),
) -> Result<(), String> {
    let repo = Path::new(&row.repo_root)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let state = paths::state_dir();
    for file in [
        state.join("remote-setup.sh"),
        state.join("remote-setup").join(format!("{repo}.sh")),
    ] {
        if !file.is_file() {
            continue;
        }
        let path = file.to_string_lossy();
        let name = file.file_name().unwrap_or_default().to_string_lossy();
        say(&format!("Running {name} …"));
        put(sail, id, &file, &path, 0o755)?;
        let script = format!(
            "cd {}; bash {} 2>&1 || echo \"{name} failed ($?)\"",
            sq(&sess.worktree_path),
            sq(&path)
        );
        match run(sail, id, &script, 600) {
            Ok(out) => {
                let lines: Vec<&str> = out.lines().collect();
                for l in &lines[lines.len().saturating_sub(100)..] {
                    say(&format!("  {l}"));
                }
            }
            Err(e) => say(&format!("  {name}: {e}")),
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The repo
// ---------------------------------------------------------------------------

/// The session's work and the history under it, as a bundle, with the branches
/// and stashes of an earlier box. `aside`: the work kept aside, in place of
/// what is in the worktree.
fn pack_repo(
    sess: &Session,
    aside: bool,
    keep: &work::Keep,
) -> Result<(work::Snap, work::Refs, work::Temp), String> {
    let wt = Path::new(&sess.worktree_path);
    if work::git(wt, &["rev-parse", "--is-shallow-repository"])? == "true" {
        return Err("this repo is a shallow clone; run git fetch --unshallow first".into());
    }
    let mut snap = work::snapshot(wt)?;
    let ns = super::namespace(&sess.id);
    if aside {
        let rev = |r: &str| work::git(wt, &["rev-parse", "--verify", &format!("{ns}/{r}")]);
        snap.head = rev("head")?;
        snap.wip = rev("wip")?;
        snap.tree = rev("wip^{tree}")?;
    }
    let mut refs = work::Refs::under(wt, &ns)?;
    on_branch(wt, &mut snap, &mut refs, keep)?;
    // The base of a branched session is a commit, not a branch of the remote.
    let base = [sess.base_ref.clone(), repo::detect(wt).map(|r| r.base_ref)]
        .into_iter()
        .flatten()
        .map(|b| format!("refs/remotes/{b}"))
        .find(|b| work::git(wt, &["rev-parse", "--verify", "--quiet", b]).is_ok());
    let also: Vec<&str> = base.as_deref().into_iter().collect();
    let out = work::Temp::new("bundle");
    {
        // The refs a bundle names are the whole repo's.
        let _lock = crate::lead::lock("remote-bundle")?;
        work::bundle(wt, &snap, &refs, &[], &also, &out.0)?;
    }
    let size = std::fs::metadata(&out.0).map_or(0, |m| m.len());
    if size > MAX_BUNDLE {
        return Err(format!(
            "the repo is too large for a Sailbox: {:.1} GiB, at most 1",
            size as f64 / (1u64 << 30) as f64
        ));
    }
    Ok((snap, refs, out))
}

/// Choose the branch a new box is on. The worktree here keeps its own branch
/// when the agent goes to another one, so that branch may have other work in
/// `refs`, what the earlier box had.
fn on_branch(
    wt: &Path,
    snap: &mut work::Snap,
    refs: &mut work::Refs,
    keep: &work::Keep,
) -> Result<(), String> {
    let Some(own) = snap.branch.clone() else {
        return Ok(());
    };
    if let Some(old) = refs.heads.get(&own).filter(|h| **h != snap.head) {
        if let Some((there, _)) = refs.heads.iter().find(|(_, h)| **h == snap.head) {
            snap.branch = Some(there.clone());
            return Ok(());
        }
        if work::git(wt, &["merge-base", "--is-ancestor", old, &snap.wip]).is_err() {
            keep.put(wt, old, old)?;
        }
    }
    refs.heads.insert(own, snap.head.clone());
    Ok(())
}

fn origin_of(wt: &Path) -> Option<String> {
    work::git(wt, &["remote", "get-url", "origin"]).ok()
}

/// (host, path) of a remote's address, without credentials; None for a local
/// one.
fn remote_parts(url: &str) -> Option<(String, String)> {
    let url = url.trim();
    let (host, path) = match url.split_once("://") {
        Some(("https" | "http" | "ssh" | "git", rest)) => rest.split_once('/')?,
        Some(_) => return None,
        // git@github.com:owner/repo.git
        None => url
            .split_once(':')
            .filter(|(h, p)| !h.contains('/') && !p.starts_with('/'))?,
    };
    let host = host.rsplit('@').next()?.split(':').next()?;
    let path = path.trim_matches('/');
    (!host.is_empty() && !path.is_empty()).then(|| (host.to_lowercase(), path.to_string()))
}

/// The https form of a remote's address, without credentials.
fn https_origin(url: &str) -> Option<String> {
    remote_parts(url).map(|(h, p)| format!("https://{h}/{p}"))
}

/// The owner and name of a GitHub remote.
fn github_repo(url: &str) -> Option<(String, String)> {
    let (host, path) = remote_parts(url)?;
    let (owner, name) = path.split_once('/')?;
    let name = name.strip_suffix(".git").unwrap_or(name);
    (host == "github.com" && safe_name(owner) && safe_name(name))
        .then(|| (owner.to_string(), name.to_string()))
}

/// The GitHub repo the box of `sess` may use.
fn github(sess: &Session) -> Option<(String, String)> {
    if Config::load().remote.github != "repo" || github_token().is_none() {
        return None;
    }
    github_repo(&origin_of(Path::new(&sess.worktree_path))?)
}

// ---------------------------------------------------------------------------
// Files
// ---------------------------------------------------------------------------

/// A folder that is removed when dropped.
struct Stage(PathBuf);

impl Stage {
    fn new() -> std::io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        let dir = std::env::temp_dir().join(format!("orchestra-{}", uuid::Uuid::new_v4()));
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        Ok(Self(dir))
    }

    /// Where the file that will be `path` in the box is put together.
    fn at(&self, path: &Path) -> std::io::Result<PathBuf> {
        let to = self.0.join(path.strip_prefix("/").unwrap_or(path));
        if let Some(d) = to.parent() {
            std::fs::create_dir_all(d)?;
        }
        Ok(to)
    }

    fn text(&self, path: &Path, text: &str) -> std::io::Result<()> {
        std::fs::write(self.at(path)?, text)
    }

    /// The file as it is here, if it is one.
    fn copy(&self, path: &Path) -> std::io::Result<()> {
        self.copy_as(path, path)
    }

    fn copy_as(&self, from: &Path, path: &Path) -> std::io::Result<()> {
        if from.is_file() {
            std::fs::copy(from, self.at(path)?)?;
        }
        Ok(())
    }

    /// Every file of it as a tar, readable only by its owner.
    fn tar(&self) -> Result<work::Temp, String> {
        let out = work::Temp::new("tar");
        let list = Command::new("find")
            .args([".", "-type", "f", "-print0"])
            .current_dir(&self.0)
            .stdout(Stdio::piped())
            .spawn()
            .and_then(|mut find| {
                let from = find.stdout.take().map_or(Stdio::null(), Stdio::from);
                let done = Command::new("tar")
                    .args(["--null", "-T", "-", "--owner=0", "--group=0", "--mode=go="])
                    .arg("-cf")
                    .arg(&out.0)
                    .current_dir(&self.0)
                    .stdin(from)
                    .output();
                find.wait()?;
                done
            });
        match list {
            Ok(o) if o.status.success() => Ok(out),
            Ok(o) => Err(format!(
                "tar: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            )),
            Err(e) => Err(format!("tar: {e}")),
        }
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn pack_files(sess: &Session) -> Result<work::Temp, String> {
    pack_files_in(sess).map_err(|e| format!("cannot collect the agent's files: {e}"))
}

fn pack_files_in(sess: &Session) -> Result<work::Temp, String> {
    let s = Stage::new().map_err(|e| e.to_string())?;
    stage_agent(&s, sess)
        .and_then(|()| stage_session(&s, sess))
        .map_err(|e| e.to_string())?;
    s.tar()
}

/// The agent's own settings.
fn stage_agent(s: &Stage, sess: &Session) -> std::io::Result<()> {
    let home = paths::home();
    let read = |p: PathBuf| std::fs::read_to_string(p).unwrap_or_default();
    let claude = home.join(".claude");
    match sess.backend {
        Backend::Claude => {
            s.text(
                &home.join(".claude.json"),
                &claude_json(&read(home.join(".claude.json")), &sess.worktree_path),
            )?;
            let settings = claude.join("settings.json");
            s.text(&settings, &claude_settings(&read(settings.clone())))?;
            s.copy(&claude.join("CLAUDE.md"))?;
        }
        _ => {
            let dir = crate::config::pi_agent_dir();
            // pi reads its default folder in the box.
            let there = home.join(".pi/agent");
            s.text(
                &there.join("models.json"),
                &pi_models(&read(dir.join("models.json"))),
            )?;
            s.copy_as(&dir.join("settings.json"), &there.join("settings.json"))?;
            for e in std::fs::read_dir(dir.join("themes")).into_iter().flatten() {
                let e = e?;
                s.copy_as(&e.path(), &there.join("themes").join(e.file_name()))?;
            }
        }
    }
    for e in std::fs::read_dir(paths::skills_dir()).into_iter().flatten() {
        let path = e?.path();
        if path.extension().is_some_and(|x| x == "md") {
            s.copy(&path)?;
        }
    }
    Ok(())
}

/// The session: its state, prompt, documents and conversation.
fn stage_session(s: &Stage, sess: &Session) -> std::io::Result<()> {
    let state = paths::sessions_dir().join(&sess.name).join("state.json");
    s.text(&state, &serde_json::to_string_pretty(sess)?)?;
    s.copy(&paths::prompts_dir().join(format!("{}.md", sess.id)))?;
    let db = Db::open_default().map_err(std::io::Error::other)?;
    if let Some((t, _)) = db.task_for_session(&sess.id) {
        for (_, path, _) in host::documents(&paths::task_dir(&t.id)) {
            s.copy(&path)?;
        }
    }
    for (_, path) in super::briefs(&db, sess) {
        s.copy(&path)?;
    }
    let Some(log) = switch::native_transcript(sess) else {
        return Ok(());
    };
    let name = log.file_name().unwrap_or_default();
    if sess.backend == Backend::Pi {
        return s.copy(&log);
    }
    let dir = history::claude_project_dir(&sess.worktree_path);
    s.copy_as(&log, &dir.join(name))?;
    let id = log.with_extension("");
    let sub = PathBuf::from(id.file_name().unwrap_or_default()).join("subagents");
    for e in std::fs::read_dir(id.join("subagents"))
        .into_iter()
        .flatten()
    {
        let e = e?;
        s.copy_as(&e.path(), &dir.join(&sub).join(e.file_name()))?;
    }
    Ok(())
}

/// Unpacks `tar`, but not over a transcript or one of `briefs`. All quoted.
/// `tar` takes no `--no-overwrite-dir` with `--skip-old-files`; the names there
/// are only files.
fn restart_script(tar: &str, briefs: &[String]) -> String {
    let names: String = briefs.iter().map(|b| format!(" {b}")).collect();
    let but: String = briefs.iter().map(|b| format!(" --exclude={b}")).collect();
    format!(
        "tar -C / --skip-old-files -xf {tar} --wildcards '*.jsonl' --no-wildcards{names} 2>/dev/null || true\n\
         tar -C / --no-overwrite-dir --exclude='*.jsonl' --no-wildcards{but} -xf {tar}; rm -f {tar}"
    )
}

/// Give a box that has run already what changed for another start of its
/// agent: another model, or another agent on the same conversation.
pub fn prepare_restart(
    sail: &Sail,
    db: &Db,
    sess: &Session,
    row: &RemoteBox,
) -> Result<(), String> {
    let policy = access(sail, sess)?;
    let id = &row.box_id;
    let files = pack_files(sess)?;
    let tar = paths::state_dir().join("setup.tar");
    let tar = tar.to_string_lossy();
    put(sail, id, &files.0, &tar, 0o600)?;
    // The box may have more of its conversation than has arrived here, and a
    // newer brief: its agent may write that until its host is stopped. The
    // link knows which one is newer.
    let briefs: Vec<String> = brief_paths(db, sess)
        .iter()
        .map(|p| sq(&format!(".{p}")))
        .collect();
    let script = restart_script(&sq(&tar), &briefs);
    run(sail, id, &script, 60)?;
    if policy != row.policy_id {
        // Another agent: other variables, which only a new host gets.
        sail.set_policy(id, &policy).map_err(said)?;
        db.remote_set_box(&row.external_id, id, &policy)
            .map_err(|e| format!("DB write failed: {e}"))?;
        if sess.backend == Backend::Pi {
            install_pi(sail, id)?;
        }
        stop_host(sail, id)?;
        start_host(sail, id)?;
    }
    Ok(())
}

/// The keys of `text`, a JSON object, that are in `keep`.
fn only(text: &str, keep: &[&str]) -> Map<String, Value> {
    let all: Map<String, Value> = serde_json::from_str(text).unwrap_or_default();
    all.into_iter()
        .filter(|(k, _)| keep.contains(&k.as_str()))
        .collect()
}

/// ~/.claude.json for the box: no question at its first start, and nothing
/// about other projects or the account.
fn claude_json(text: &str, worktree: &str) -> String {
    let mut o = only(
        text,
        &[
            "hasCompletedOnboarding",
            "lastOnboardingVersion",
            "theme",
            "hasSeenAutoDefaultNotice",
            "autoDefaultNoticeOnAccount",
            "hasSeenAutoModeOutsideReadPrompt",
            "hasResetAutoModeOptInForDefaultOffer",
        ],
    );
    o.insert("hasCompletedOnboarding".into(), json!(true));
    o.insert(
        "projects".into(),
        json!({worktree: {"hasTrustDialogAccepted": true}}),
    );
    Value::Object(o).to_string()
}

fn claude_settings(text: &str) -> String {
    Value::Object(only(text, &["theme", "autoMode", "permissions"])).to_string()
}

/// Whether a setting names where a key is, and does not hold one.
fn names_a_key(v: &str) -> bool {
    let is_var = |s: &str| {
        s.contains('_')
            && s.starts_with(|c: char| c.is_ascii_uppercase() || c == '_')
            && s.bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    };
    match v.strip_prefix('!') {
        Some(command) => command.contains('$'),
        None => is_var(v.strip_prefix('$').unwrap_or(v)),
    }
}

/// pi's models.json with every key written in it replaced by the name of the
/// variable that holds Sail's.
fn pi_models(text: &str) -> String {
    fn walk(v: &mut Value) {
        match v {
            Value::Object(o) => {
                for (k, v) in o.iter_mut() {
                    let k = k.to_lowercase();
                    let secret = ["key", "token", "secret", "authorization", "password"]
                        .iter()
                        .any(|w| k.ends_with(w));
                    match v {
                        Value::String(s) if secret && !names_a_key(s) => {
                            *v = json!("$SAIL_API_KEY")
                        }
                        v => walk(v),
                    }
                }
            }
            Value::Array(a) => a.iter_mut().for_each(walk),
            _ => {}
        }
    }
    let mut v: Value = serde_json::from_str(text).unwrap_or_else(|_| json!({}));
    walk(&mut v);
    v.to_string()
}

// ---------------------------------------------------------------------------
// Access
// ---------------------------------------------------------------------------

/// FNV-1a: the same on every machine and in every version.
pub fn stable_hash(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Which requests of a box get which token. The box itself has placeholders.
fn policy_document(install: &str, backend: Backend, github: Option<&(String, String)>) -> Value {
    let secret = |name: &str| format!("${{secrets.{}}}", secret_name(install, name));
    let (mut credentials, mut rules) = (Map::new(), Map::new());
    if backend == Backend::Pi {
        credentials.insert(
            "SAIL".into(),
            json!({"type": "bearer", "token": secret(SAIL_SECRET),
                "env": ["SAIL_API_KEY", "ORCHESTRA_API_KEY"]}),
        );
        let models = [
            "/v1/chat/completions",
            "/v1/responses",
            "/v1/messages",
            "/v1/models",
        ];
        rules.insert(
            "api.sailresearch.com".into(),
            json!([{"match": {"path": {"one_of": models}}, "credential": "SAIL"}]),
        );
    } else {
        credentials.insert(
            "CLAUDE".into(),
            json!({"type": "bearer", "token": secret(CLAUDE_SECRET),
                "env": "CLAUDE_CODE_OAUTH_TOKEN", "placeholder_prefix": "sk-ant-oat01-"}),
        );
        rules.insert(
            "api.anthropic.com".into(),
            json!([{"credential": "CLAUDE"}]),
        );
    }
    if let Some((owner, name)) = github {
        let repo = format!("/{owner}/{name}");
        credentials.insert(
            "GH".into(),
            json!({"type": "bearer", "token": secret(GITHUB_SECRET), "env": "GH_TOKEN"}),
        );
        credentials.insert(
            "GHGIT".into(),
            json!({"type": "basic", "username": "x-access-token",
                "password": secret(GITHUB_SECRET), "env": "ORCHESTRA_GIT_TOKEN"}),
        );
        rules.insert(
            "github.com".into(),
            json!([
                {"match": {"path": {"prefix": format!("{repo}.git/")}}, "credential": "GHGIT"},
                {"match": {"path": {"prefix": format!("{repo}/")}}, "credential": "GHGIT"},
            ]),
        );
        rules.insert(
            "api.github.com".into(),
            json!([
                {"match": {"path": {"prefix": format!("/repos{repo}/")}}, "credential": "GH"},
                {"match": {"method": "GET", "path": format!("/repos{repo}")}, "credential": "GH"},
            ]),
        );
    }
    json!({"credentials": credentials, "rules": rules})
}

/// Store the tokens `sess` needs at Sail and return the id of its policy.
fn access(sail: &Sail, sess: &Session) -> Result<String, String> {
    let github = github(sess);
    let mut needed = match sess.backend {
        Backend::Pi => vec![SAIL_SECRET],
        _ => vec![CLAUDE_SECRET],
    };
    if github.is_some() {
        needed.push(GITHUB_SECRET);
    }
    let _lock = crate::lead::lock("remote-tokens")?;
    let _ = std::fs::remove_file(failure_path());
    if needed.contains(&CLAUDE_SECRET) {
        renew_claude_login();
    }
    let mut stored = Stored::load();
    for name in needed {
        let value = token(name).ok_or_else(|| {
            format!(
                "no {} here for the Sailbox",
                match name {
                    CLAUDE_SECRET => "Claude login",
                    GITHUB_SECRET => "GitHub token",
                    _ => "Sail key",
                }
            )
        })?;
        stored.put(sail, name, &value)?;
    }
    if !stored.0.contains_key(POLICIES) {
        stored.0.insert(POLICIES.into(), String::new());
        stored.save()?;
    }
    let install = short_install_id()?;
    let document = policy_document(&install, sess.backend, github.as_ref());
    let hash = format!("{:016x}", stable_hash(&document.to_string()));
    let name = format!("{}{}", policy_prefix(&install), &hash[..12]);
    sail.policy(&name, &document).map_err(said)
}

/// What of ours may be at Sail: each of `SECRETS` with a hash of its value
/// (empty: not sure which value), and `POLICIES`.
struct Stored(BTreeMap<String, String>);

impl Stored {
    fn path() -> PathBuf {
        paths::state_dir().join("remote/tokens.json")
    }

    fn load() -> Self {
        let text = std::fs::read_to_string(Self::path()).unwrap_or_default();
        Self(serde_json::from_str(&text).unwrap_or_default())
    }

    fn put(&mut self, sail: &Sail, name: &str, value: &str) -> Result<(), String> {
        let hash = format!("{:016x}", stable_hash(value));
        if self.0.get(name) == Some(&hash) {
            return Ok(());
        }
        // Noted first: a crash must not leave a token at Sail that nobody knows of.
        self.0.insert(name.into(), String::new());
        self.save()?;
        sail.set_secret(&secret_name(&short_install_id()?, name), value)
            .map_err(said)?;
        self.0.insert(name.into(), hash);
        self.save()
    }

    /// Without entries there is no file, and no failure to tell of.
    fn save(&self) -> Result<(), String> {
        if self.0.is_empty() {
            for path in [Self::path(), failure_path()] {
                match std::fs::remove_file(&path) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                        return Err(format!("cannot remove {}: {e}", path.display()));
                    }
                    _ => {}
                }
            }
            return Ok(());
        }
        let text = serde_json::to_string(&self.0).unwrap_or_default();
        host::write_whole(&Self::path(), text.as_bytes())
            .map_err(|e| format!("cannot write tokens.json: {e}"))
    }
}

fn env_token(names: &[&str]) -> Option<String> {
    let text = std::fs::read_to_string(paths::env_file()).unwrap_or_default();
    let entries = repo::env_file_entries(&text);
    names.iter().find_map(|n| {
        entries
            .iter()
            .rev()
            .find(|(k, v)| k == n && !v.contains(['$', '`']))
            .map(|(_, v)| v.clone())
    })
}

fn github_token() -> Option<String> {
    env_token(&["GH_TOKEN", "GITHUB_TOKEN"])
}

/// Claude Code's login on this machine: the token, and when it ends (ms).
fn claude_login() -> Option<(String, u64)> {
    let text = std::fs::read_to_string(paths::home().join(".claude/.credentials.json")).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    let o = &v["claudeAiOauth"];
    let ends = o["expiresAt"].as_u64().unwrap_or(u64::MAX);
    Some((o["accessToken"].as_str()?.to_string(), ends))
}

const CLAUDE_ENV: [&str; 1] = ["CLAUDE_CODE_OAUTH_TOKEN"];

fn token(secret: &str) -> Option<String> {
    match secret {
        CLAUDE_SECRET => env_token(&CLAUDE_ENV).or_else(|| claude_login().map(|(t, _)| t)),
        GITHUB_SECRET => github_token(),
        _ => crate::sailbox::api_key(),
    }
}

/// Seconds between two tries to renew Claude Code's login.
const RENEW_EVERY: u64 = 300;

/// Claude Code's token is about to end: run it once, so that it gets a new
/// one. Only it can: the refresh token stays its own.
fn renew_claude_login() {
    if env_token(&CLAUDE_ENV).is_some() {
        return;
    }
    let now = session::unix_now();
    let ending = claude_login().is_some_and(|(_, ends)| ends / 1000 < now + 600);
    let tried = paths::state_dir().join("remote/renewed-at");
    let last: u64 = std::fs::read_to_string(&tried)
        .ok()
        .and_then(|t| t.trim().parse().ok())
        .unwrap_or(0);
    if !ending || now.saturating_sub(last) < RENEW_EVERY {
        return;
    }
    let _ = host::write_whole(&tried, now.to_string().as_bytes());
    super::log("renewing Claude Code's login");
    let child = Command::new("claude")
        .args(["-p", "ok", "--model", "haiku"])
        .current_dir(paths::home())
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else { return };
    let started = Instant::now();
    while child.try_wait().is_ok_and(|s| s.is_none()) {
        if started.elapsed() > Duration::from_secs(60) {
            let _ = child.kill();
            let _ = child.wait();
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Give Sail the tokens that changed here since they were stored. Called by
/// `orchestra watch` and before a box wakes.
pub fn refresh_tokens(db: &Db) -> Result<(), String> {
    // First: no token is sent again while our access is being withdrawn.
    let _lock = crate::lead::lock("remote-tokens")?;
    let live = db.remote_live()?;
    if live.is_empty() {
        return Ok(());
    }
    let mut stored = Stored::load();
    if stored.0.contains_key(CLAUDE_SECRET) && live.iter().any(|r| r.state != super::SLEEPING) {
        renew_claude_login();
    }
    for name in SECRETS {
        if stored.0.contains_key(name) {
            if let Some(value) = token(name) {
                stored.put(&Sail::open().map_err(said)?, name, &value)?;
            }
        }
    }
    Ok(())
}

/// Whether tokens or egress policies of this machine may be at Sail.
pub fn has_access() -> bool {
    !Stored::load().0.is_empty()
}

/// Remove our tokens and egress policies from Sail, unless a box lives (then
/// false). An error says why some are left. The tokens go first: Sail deletes
/// a personal secret at any time, but refuses to delete a policy while a box
/// that uses it is ending, which takes about a second.
pub fn withdraw_access(sail: &Sail, db: &Db) -> Result<bool, String> {
    let _lock = crate::lead::lock("remote-tokens")?;
    if !db.remote_live()?.is_empty() {
        return Ok(false);
    }
    let install = short_install_id()?;
    let mut stored = Stored::load();
    let lost = stored.0.is_empty();
    // After a failed delete nobody knows whether the token is there, so the
    // next box must store it again.
    for hash in stored.0.values_mut() {
        hash.clear();
    }
    stored.0.insert(POLICIES.into(), String::new());
    stored.save()?;

    let mut why: Vec<String> = Vec::new();
    for name in SECRETS {
        if let Err(e) = sail.delete_secret(&secret_name(&install, name)) {
            // Without a note any of them may be there.
            if lost {
                stored.0.insert(name.into(), String::new());
            }
            why.push(said(e));
        }
    }
    match sail.secrets() {
        Ok(there) => {
            for name in SECRETS {
                if there.contains(&secret_name(&install, name)) {
                    stored.0.insert(name.into(), String::new());
                } else {
                    stored.0.remove(name);
                }
            }
        }
        Err(e) => why.push(said(e)),
    }
    let prefix = policy_prefix(&install);
    let ours = || -> Result<Vec<String>, String> {
        let all = sail.policies().map_err(said)?;
        let mine = all.into_iter().filter(|(_, n)| n.starts_with(&prefix));
        Ok(mine.map(|(id, _)| id).collect())
    };
    match ours() {
        Ok(ids) => {
            for id in ids {
                if let Err(e) = sail.delete_policy(&id) {
                    why.push(said(e));
                }
            }
        }
        Err(e) => why.push(e),
    }
    match ours() {
        Ok(left) if left.is_empty() => {
            stored.0.remove(POLICIES);
        }
        Ok(_) => {}
        Err(e) => why.push(e),
    }
    stored.save()?;
    if stored.0.is_empty() {
        return Ok(true);
    }
    let mut once: Vec<String> = Vec::new();
    for w in why {
        if !once.contains(&w) {
            once.push(w);
        }
    }
    if once.is_empty() {
        return Err("Sail still lists them".into());
    }
    Err(once.join("; "))
}

/// What of ours may be at Sail, by the names it has there.
pub fn left_at_sail() -> Vec<String> {
    let stored = Stored::load().0;
    let install = short_install_id().unwrap_or_else(|_| "?".into());
    let mut left: Vec<String> = SECRETS
        .iter()
        .filter(|name| stored.contains_key(**name))
        .map(|name| secret_name(&install, name))
        .collect();
    if stored.contains_key(POLICIES) {
        left.push(format!("egress policies {}*", policy_prefix(&install)));
    }
    left
}

fn failure_path() -> PathBuf {
    paths::state_dir().join("remote/withdraw-failed.json")
}

/// Keep why `withdraw_access` failed, for `orchestra remote list`.
pub fn note_failure(why: &str) {
    let v = json!({"at": session::unix_now(), "why": why});
    let _ = host::write_whole(&failure_path(), v.to_string().as_bytes());
}

/// When `withdraw_access` last failed (unix seconds), and why.
pub fn last_failure() -> Option<(u64, String)> {
    let text = std::fs::read_to_string(failure_path()).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    Some((v["at"].as_u64()?, v["why"].as_str()?.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lost_box_is_replaced_over_failed_tries() {
        let db = Db::open_in_memory().unwrap();
        let add = |n: u32| {
            let r = RemoteBox {
                external_id: format!("i:s:{n}"),
                session_id: "s".into(),
                state: crate::remote::STARTING.into(),
                created_at: 100 + u64::from(n),
                ..Default::default()
            };
            db.remote_add(&r).unwrap();
            r
        };
        let lost = |x: &str| {
            db.remote_set_state(x, crate::remote::LOST, "").unwrap();
            db.remote_ended(x, 200).unwrap();
        };
        let one = add(1);
        assert_eq!(lost_before(&db, &one).unwrap(), None);
        db.remote_set_ready(&one.external_id, 150).unwrap();
        db.remote_set_saved(&one.external_id, "h", "t", 160)
            .unwrap();
        lost(&one.external_id);
        // Never filled, and lost too.
        let two = add(2);
        assert_eq!(lost_before(&db, &two).unwrap().unwrap().saved_at, 160);
        lost(&two.external_id);
        let three = add(3);
        assert_eq!(
            lost_before(&db, &three).unwrap().unwrap().external_id,
            one.external_id
        );
        db.remote_set_ready(&three.external_id, 300).unwrap();
        assert!(lost_before(&db, &three).unwrap().is_some());
        // Ended by us: the next one replaces nothing.
        db.remote_ended(&three.external_id, 400).unwrap();
        assert_eq!(lost_before(&db, &add(4)).unwrap(), None);
    }

    /// Runs `move_script` twice in `tmp`, from its folder `old` to `new`.
    fn moves(tmp: &Path, old: &str, new: &str, detached: bool) {
        use crate::repo::tests::sh;
        let at = |p: &str| tmp.join(p).to_string_lossy().into_owned();
        let (from, to) = (tmp.join(old), tmp.join(new));
        std::fs::create_dir_all(&from).unwrap();
        sh(&from, &["init", "-q", "-b", "shared"]);
        std::fs::write(from.join(".gitignore"), "ignored\n").unwrap();
        sh(&from, &["add", "."]);
        sh(&from, &["commit", "-q", "-m", "one"]);
        if detached {
            sh(&from, &["checkout", "-q", "--detach"]);
        }
        for f in ["loose", "ignored"] {
            std::fs::write(from.join(f), f).unwrap();
        }
        for (dir, file) in [
            ("log-a", "x.jsonl"),
            ("tasks/p", "a.md"),
            ("tasks/p", ".hidden"),
            ("tasks/p", "it's.md"),
            ("tasks/q", "c.md"),
            ("tasks/s", "b.md"),
        ] {
            std::fs::create_dir_all(tmp.join(dir)).unwrap();
            std::fs::write(tmp.join(dir).join(file), file).unwrap();
        }
        let head = work::git(&from, &["rev-parse", "HEAD"]).unwrap();
        let script = move_script(&Move {
            old: &at(old),
            new: &at(new),
            branch: "mine",
            old_log: &at("log-a"),
            new_log: &at("log-b"),
            tasks: &at("tasks"),
            former: &at("former"),
            own_task: "s",
            briefs: &[at("tasks/p/it's.md"), at("tasks/p/gone.md")],
        });
        for _ in 0..2 {
            let out = Command::new("sh")
                .args(["-e", "-c", &script])
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        }
        let git = |args: &[&str]| work::git(&to, args).unwrap();
        assert_eq!(git(&["branch", "--show-current"]), "mine");
        assert_eq!(git(&["rev-parse", "HEAD"]), head);
        assert_eq!(git(&["status", "--short"]), "?? loose");
        assert!(to.join("ignored").exists() && !tmp.join(format!("{old}.moving")).exists());
        assert!(tmp.join("log-b/x.jsonl").exists() && !tmp.join("log-a").exists());
        // The brief stays; what else its task had, and other tasks, do not.
        let names = |dir: &Path| {
            let mut all: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            all.sort();
            all
        };
        assert_eq!(names(&tmp.join("tasks")), ["p", "s"]);
        assert_eq!(names(&tmp.join("tasks/s")), ["b.md"]);
        assert_eq!(names(&tmp.join("tasks/p")), ["it's.md"]);
        let brief = std::fs::read_to_string(tmp.join("tasks/p/it's.md"));
        assert_eq!(brief.unwrap(), "it's.md");
        let former = names(&tmp.join("former"));
        assert_eq!(former.len(), 2, "{former:?}");
        assert!(former[0].starts_with("p.") && former[1].starts_with("q."));
        let at = |i: usize| names(&tmp.join("former").join(&former[i]));
        assert_eq!(
            (at(0), at(1)),
            (
                vec![".hidden".into(), "a.md".into()],
                vec!["c.md".to_string()]
            )
        );
    }

    #[test]
    fn a_box_moves_to_the_new_folder() {
        for detached in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            moves(tmp.path(), "it's a", "trees/b", detached);
            let old = tmp.path().join("it's a");
            assert_eq!(std::fs::read_link(old).unwrap(), tmp.path().join("trees/b"));
        }
        // Its orchestrator worked in the main checkout.
        let tmp = tempfile::tempdir().unwrap();
        moves(tmp.path(), "a", "a/.orchestra/worktrees/b", false);
        assert!(!tmp.path().join("a/.git").exists());
    }

    #[test]
    fn a_box_goes_on_moving_after_a_crash() {
        let tmp = tempfile::tempdir().unwrap();
        moves(tmp.path(), "a", "b", false);
        // As if it had stopped after the first step.
        std::fs::remove_file(tmp.path().join("a")).unwrap();
        std::fs::rename(tmp.path().join("b"), tmp.path().join("a.moving")).unwrap();
        let at = |p: &str| tmp.path().join(p).to_string_lossy().into_owned();
        let script = move_script(&Move {
            old: &at("a"),
            new: &at("b"),
            branch: "mine",
            old_log: &at("log-a"),
            new_log: &at("log-b"),
            tasks: &at("tasks"),
            former: &at("former"),
            own_task: "s",
            briefs: &[at("tasks/p/it's.md"), at("tasks/p/gone.md")],
        });
        let done = Command::new("sh").args(["-e", "-c", &script]).status();
        assert!(done.unwrap().success() && tmp.path().join("b/loose").exists());
        assert!(tmp.path().join("a").is_symlink());
    }

    #[test]
    fn a_restart_keeps_the_newer_files_of_the_box() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("box");
        let s = Stage::new().unwrap();
        let all = ["x.jsonl", "[b].md", "new.md", "other.md"];
        for f in all {
            s.text(&dir.join(f), "from here").unwrap();
        }
        std::fs::create_dir(&dir).unwrap();
        for f in ["x.jsonl", "[b].md", "other.md"] {
            std::fs::write(dir.join(f), "in the box").unwrap();
        }
        let tar = s.tar().unwrap();
        let name = |f: &str| sq(&format!(".{}", dir.join(f).display()));
        let script = restart_script(
            &sq(&tar.0.to_string_lossy()),
            &[name("[b].md"), name("new.md"), name("none.md")],
        );
        let done = Command::new("sh").args(["-e", "-c", &script]).status();
        assert!(done.unwrap().success());
        let got = all.map(|f| std::fs::read_to_string(dir.join(f)).unwrap());
        assert_eq!(got, ["in the box", "in the box", "from here", "from here"]);
    }

    #[test]
    fn policy_for_claude_with_github() {
        let repo = ("o".to_string(), "r".to_string());
        let d = policy_document("0a1b2c3d", Backend::Claude, Some(&repo));
        let names: Vec<&String> = d["credentials"].as_object().unwrap().keys().collect();
        assert_eq!(names, ["CLAUDE", "GH", "GHGIT"]);
        assert_eq!(
            d["credentials"]["CLAUDE"]["token"],
            "${secrets.ORCHESTRA_0a1b2c3d_CLAUDE_TOKEN}"
        );
        assert_eq!(
            d["rules"],
            json!({
                "api.anthropic.com": [{"credential": "CLAUDE"}],
                "github.com": [
                    {"match": {"path": {"prefix": "/o/r.git/"}}, "credential": "GHGIT"},
                    {"match": {"path": {"prefix": "/o/r/"}}, "credential": "GHGIT"}],
                "api.github.com": [
                    {"match": {"path": {"prefix": "/repos/o/r/"}}, "credential": "GH"},
                    {"match": {"method": "GET", "path": "/repos/o/r"}, "credential": "GH"}],
            })
        );
    }

    #[test]
    fn policy_for_pi_without_github() {
        let d = policy_document("0a1b2c3d", Backend::Pi, None);
        assert_eq!(d["credentials"].as_object().unwrap().len(), 1);
        assert_eq!(d["rules"].as_object().unwrap().len(), 1);
        assert_eq!(
            d["credentials"]["SAIL"]["env"],
            json!(["SAIL_API_KEY", "ORCHESTRA_API_KEY"])
        );
        assert_eq!(stable_hash("a"), 0xaf63_dc4c_8601_ec8c);
    }

    #[test]
    fn origins() {
        for (url, https, repo) in [
            (
                "https://github.com/o/r.git",
                "https://github.com/o/r.git",
                true,
            ),
            (
                "https://x:ghp_secret@github.com/o/r",
                "https://github.com/o/r",
                true,
            ),
            ("git@github.com:o/r.git", "https://github.com/o/r.git", true),
            (
                "ssh://git@github.com:22/o/r.git",
                "https://github.com/o/r.git",
                true,
            ),
            (
                "https://gitlab.com/o/r.git",
                "https://gitlab.com/o/r.git",
                false,
            ),
            (
                "https://github.com.evil.com/o/r",
                "https://github.com.evil.com/o/r",
                false,
            ),
            (
                "https://github.com/o/r/x",
                "https://github.com/o/r/x",
                false,
            ),
        ] {
            assert_eq!(https_origin(url).as_deref(), Some(https), "{url}");
            let want = repo.then(|| ("o".to_string(), "r".to_string()));
            assert_eq!(github_repo(url), want, "{url}");
        }
        for local in ["/srv/repo.git", "../x", "file:///srv/x", ""] {
            assert_eq!(https_origin(local), None, "{local}");
        }
    }

    #[test]
    fn claude_files_keep_only_what_is_named() {
        let text = r#"{"theme":"dark","oauthAccount":{"x":1},"projects":{"/a":{}},
            "mcpServers":{"s":{}},"lastOnboardingVersion":"2"}"#;
        let v: Value = serde_json::from_str(&claude_json(text, "/w")).unwrap();
        assert_eq!(
            v,
            json!({"theme": "dark", "lastOnboardingVersion": "2",
                "hasCompletedOnboarding": true,
                "projects": {"/w": {"hasTrustDialogAccepted": true}}})
        );
        let text = r#"{"env":{"KEY":"x"},"permissions":{"allow":["a"]},"hooks":{}}"#;
        assert_eq!(claude_settings(text), r#"{"permissions":{"allow":["a"]}}"#);
        assert_eq!(claude_settings("not json"), "{}");
    }

    #[test]
    fn pi_models_hold_no_key() {
        let text = r#"{"providers":{
            "a":{"apiKey":"sk-literal","headers":{"Authorization":"Bearer abc","X-Tier":"asap"}},
            "b":{"apiKey":"$SOME_KEY"},"c":{"apiKey":"!printf %s $X"},
            "d":{"apiKey":"SOME_KEY","models":[{"id":"m"}]},"e":{"apiKey":"!echo sk-1"}}}"#;
        let v: Value = serde_json::from_str(&pi_models(text)).unwrap();
        let p = &v["providers"];
        assert_eq!(p["a"]["apiKey"], "$SAIL_API_KEY");
        assert_eq!(p["a"]["headers"]["Authorization"], "$SAIL_API_KEY");
        assert_eq!(p["a"]["headers"]["X-Tier"], "asap");
        assert_eq!(p["b"]["apiKey"], "$SOME_KEY");
        assert_eq!(p["c"]["apiKey"], "!printf %s $X");
        assert_eq!(p["d"]["apiKey"], "SOME_KEY");
        assert_eq!(p["e"]["apiKey"], "$SAIL_API_KEY");
    }

    #[test]
    fn a_stage_becomes_a_tar_of_whole_paths() {
        let s = Stage::new().unwrap();
        s.text(Path::new("/x/y/z.txt"), "z").unwrap();
        s.copy(Path::new("/nonexistent/file")).unwrap();
        let tar = s.tar().unwrap();
        let out = Command::new("tar")
            .arg("-tvf")
            .arg(&tar.0)
            .output()
            .unwrap();
        let list = String::from_utf8_lossy(&out.stdout).into_owned();
        assert_eq!(list.lines().count(), 1, "{list}");
        assert!(list.starts_with("-rw-------") && list.trim().ends_with("./x/y/z.txt"));
    }

    #[test]
    fn codex_is_refused() {
        let s = Session::new("n".into(), "p".into(), "/".into(), Backend::Codex);
        assert_eq!(
            refusal(&s).unwrap(),
            "Codex cannot run on a Sailbox yet: use claude or pi"
        );
    }

    #[test]
    fn no_credits_says_what_to_do() {
        let e = SailError {
            status: 402,
            text: "x".into(),
        };
        assert!(said(e).contains("press Enter"));
    }
}
