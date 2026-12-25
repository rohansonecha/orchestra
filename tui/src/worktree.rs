// Git worktree management — each dispatched session gets its own worktree.
//
// Layout mirrors Claude Code's `.claude/worktrees/`:
//
//   <repo>/.orchestra/worktrees/<name>/   on branch worktree-<name>
//
// branched from origin/<default-branch> after a fetch (Claude Code's
// `fresh` baseRef). The main checkout is never touched — no pull, no
// checkout — so a dirty or feature-branch main checkout is fine.
//
// `.orchestra/` is added to the repo's .git/info/exclude (not .gitignore,
// which is tracked) so worktrees never show up as untracked files.
//
// Gitignored files listed in `.worktreeinclude` (e.g. `.env`) are copied
// into each new worktree, same file format and semantics as Claude Code.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::repo::{git, Repo};
use crate::session::Session;

pub struct Worktree {
    pub path: PathBuf,
    pub branch: String,
    /// Non-fatal problems (fetch failed, include file skipped, ...).
    pub warnings: Vec<String>,
}

pub fn branch_name(name: &str) -> String {
    format!("worktree-{name}")
}

/// The orchestra worktree `dir` is in: (`<repo>`, `<repo>/.orchestra/worktrees/<name>`).
pub fn enclosing(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    dir.ancestors().find_map(|wt| {
        let parent = wt.parent()?;
        if !parent.ends_with(".orchestra/worktrees") {
            return None;
        }
        let repo = parent.parent()?.parent()?;
        Some((repo.to_path_buf(), wt.to_path_buf()))
    })
}

/// The error is one short line: it is shown in the TUI's footer.
fn run(dir: &Path, args: &[&str]) -> Result<String, String> {
    run_git(Command::new("git").current_dir(dir), args)
}

/// `run` in a worktree, never in the repo around it: a worktree lies inside
/// the main checkout, which git would use when the worktree's `.git` is gone.
fn run_inside(worktree: &Path, args: &[&str]) -> Result<String, String> {
    let mut git = Command::new("git");
    if let Some(parent) = worktree.parent() {
        git.env("GIT_CEILING_DIRECTORIES", parent);
    }
    run_git(git.current_dir(worktree), args)
}

/// How often, and how long apart, git runs again while another worktree is
/// half made or half removed.
const HALF_MADE_TRIES: u32 = 10;
const HALF_MADE_PAUSE: std::time::Duration = std::time::Duration::from_millis(50);

/// Whether git died because another process was just adding or removing a
/// worktree. `git worktree add` creates `.git/worktrees/<name>/commondir`
/// empty and fills it a moment later; `remove` can delete the folder after
/// git listed it. Any git command that goes through the worktrees in between
/// dies. Tasks started at once hit that.
fn half_made(error: &str) -> bool {
    error.contains("/worktrees/")
        && (error.contains("/commondir") || error.contains("Invalid path '"))
}

/// Run `git` again while it fails for the reason `half_made` finds.
fn past_half_made<T>(mut git: impl FnMut() -> Result<T, String>) -> Result<T, String> {
    for _ in 1..HALF_MADE_TRIES {
        match git() {
            Err(e) if half_made(&e) => std::thread::sleep(HALF_MADE_PAUSE),
            done => return done,
        }
    }
    git()
}

fn run_git(git: &mut Command, args: &[&str]) -> Result<String, String> {
    // The subcommand, without `-c` settings before it, or its options and
    // what follows them, such as a long path.
    let name = || {
        let settings = args.chunks(2).take_while(|a| a[0] == "-c").count();
        let words = args.iter().skip(2 * settings);
        let words = words.take_while(|a| !a.starts_with('-'));
        words.copied().collect::<Vec<_>>().join(" ")
    };
    git.args(args).stdin(Stdio::null());
    past_half_made(|| {
        let out = git.output().map_err(|e| format!("git {}: {e}", name()))?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).to_string())
        } else {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let reason: Vec<&str> = stderr.split_whitespace().collect();
            Err(format!("git {} failed: {}", name(), reason.join(" ")))
        }
    })
}

/// How long the fetch before a new worktree may take.
const FETCH_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// `git fetch --quiet <remote> <branch>`, killed after `limit`.
/// Never prompts for credentials.
pub fn fetch(
    dir: &Path,
    remote: &str,
    branch: &str,
    limit: std::time::Duration,
) -> Result<(), String> {
    let mut cmd = Command::new("git");
    cmd.args(["fetch", "--quiet", remote, branch])
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0");
    past_half_made(|| {
        let out = crate::proc::output_within(&mut cmd, limit).map_err(|e| match e.kind() {
            std::io::ErrorKind::TimedOut => format!("git fetch {remote} {branch} timed out"),
            _ => format!("git fetch: {e}"),
        })?;
        if out.status.success() {
            return Ok(());
        }
        Err(format!(
            "git fetch {remote} {branch} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    })
}

/// Fetch the branch behind a remote-tracking `base_ref` (`origin/main` →
/// `git fetch origin main`), so a merge made on GitHub is seen. A local
/// base ref is left alone. Failures are ignored by callers.
pub fn fetch_base(
    repo_root: &Path,
    base_ref: &str,
    timeout: std::time::Duration,
) -> Result<(), String> {
    let Some((remote, branch)) = base_ref.split_once('/') else {
        return Ok(());
    };
    let remotes = run(repo_root, &["remote"])?;
    if !remotes.lines().any(|r| r.trim() == remote) {
        return Ok(());
    }
    fetch(repo_root, remote, branch, timeout)
}

/// `create_worktree_from` the repo's default base.
#[cfg(test)]
pub fn create_worktree(repo: &Repo, name: &str) -> Result<Worktree, String> {
    create_worktree_from(repo, name, None)
}

/// A committed symlink at .orchestra or .orchestra/worktrees could point
/// worktree creation outside the repo. Refuse, like Claude Code does.
fn refuse_symlinks(root: &Path) -> Result<(), String> {
    let dot = root.join(".orchestra");
    for p in [&dot, &dot.join("worktrees")] {
        if p.symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink())
        {
            return Err(format!("{} is a symlink; remove it and retry", p.display()));
        }
    }
    Ok(())
}

/// Create `<repo>/.orchestra/worktrees/<name>` on branch `worktree-<name>`,
/// branched from the commit or ref `base` (no fetch; a fork starts from the
/// code the conversation was about), else from the repo's default base
/// (origin/<default>, fetched first).
pub fn create_worktree_from(
    repo: &Repo,
    name: &str,
    base: Option<&str>,
) -> Result<Worktree, String> {
    let mut warnings = Vec::new();
    let branch = branch_name(name);
    let parent = repo.worktrees_dir();
    refuse_symlinks(&repo.root)?;
    std::fs::create_dir_all(&parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    ensure_excluded(&repo.root);

    let base_ref = base.unwrap_or(&repo.base_ref);
    if let (None, Some(b)) = (base, repo.remote_branch()) {
        if let Err(e) = fetch(&repo.root, "origin", b, FETCH_WAIT) {
            // Offline or auth trouble: branch from the last-fetched ref.
            warnings.push(format!("fetch failed, using cached {}: {e}", repo.base_ref));
        }
    }

    let path = parent.join(name);
    let path_s = path.to_string_lossy().to_string();
    if path.exists() {
        return Err(format!("{} exists", path.display()));
    }
    // Not `git worktree add -b`: when that fails halfway it leaves the branch,
    // and could not run again. This fails if the branch was here before.
    run(&repo.root, &["branch", "--no-track", &branch, base_ref])?;
    if let Err(e) = run(
        &repo.root,
        &["worktree", "add", "--quiet", &path_s, &branch],
    ) {
        // It can also fail (a hook, a filter) after it made the folder.
        let _ = remove_worktree(&repo.root, &path, &branch);
        return Err(e);
    }

    warnings.extend(copy_worktree_includes(&repo.root, &path));
    Ok(Worktree {
        path,
        branch,
        warnings,
    })
}

/// Create a worktree for the new session `sess` and record it there. Returns warnings. Runs git, maybe over the network: never on the UI thread.
pub fn give_worktree(
    sess: &mut Session,
    repo: &Repo,
    base: Option<&str>,
) -> Result<Vec<String>, String> {
    let wt = create_worktree_from(repo, &sess.name, base)?;
    sess.worktree_path = wt.path.to_string_lossy().to_string();
    sess.repo_root = Some(repo.root.to_string_lossy().to_string());
    sess.base_ref = Some(base.unwrap_or(&repo.base_ref).to_string());
    sess.branch = Some(wt.branch);
    Ok(wt.warnings)
}

/// How `make_again` made a worktree.
#[derive(Debug, PartialEq, Eq)]
pub enum Made {
    /// On this branch, which was kept.
    On(String),
    /// At this kept branch, but detached: it is checked out elsewhere.
    Detached(String),
    /// On `branch`, new, from `base`: no branch was left.
    New { branch: String, base: String },
}

/// What git still knows of a worktree.
struct Entry {
    /// None on an unborn branch.
    head: Option<String>,
    branch: Option<String>,
}

/// The entry of `path` in `git worktree list`; it stays when the folder is
/// deleted by hand.
fn entry(root: &Path, path: &Path) -> Result<Option<Entry>, String> {
    // Git lists real paths.
    let real = path
        .parent()
        .and_then(|p| p.canonicalize().ok())
        .zip(path.file_name())
        .map(|(parent, name)| parent.join(name));
    let list = run(root, &["worktree", "list", "--porcelain"])?;
    let found = list.split("\n\n").find(|e| {
        let at = e.lines().find_map(|l| l.strip_prefix("worktree "));
        at.is_some_and(|at| Path::new(at) == path || real.as_deref() == Some(Path::new(at)))
    });
    Ok(found.map(|e| {
        let value = |key: &str| e.lines().find_map(|l| l.strip_prefix(key));
        let head = value("HEAD ").filter(|h| h.chars().any(|c| c != '0'));
        Entry {
            branch: value("branch refs/heads/")
                .filter(|_| head.is_some())
                .map(str::to_string),
            head: head.map(str::to_string),
        }
    }))
}

/// The first of `<base>-saved`, `<base>-saved-2`, `-3`, … that does not exist.
pub fn free_branch(root: &Path, base: &str) -> Result<String, String> {
    let mut name = format!("{base}-saved");
    let mut n = 1;
    while branch_tip(root, &name)?.is_some() {
        n += 1;
        name = format!("{base}-saved-{n}");
    }
    Ok(name)
}

/// Make the removed worktree `path` of `root` again: on the branch git still
/// lists for it, else on the first of `branches` that exists, else on a new
/// `branch` from `base`. Commits it had on no branch get one first. Never
/// deletes a branch. Also returns warnings. `received`: a branch may hold files
/// from a Sailbox, so none may run as a hook. Runs git, without the network:
/// not on the UI thread.
pub fn make_again(
    root: &Path,
    path: &Path,
    branches: &[String],
    branch: &str,
    base: &str,
    received: bool,
) -> Result<(Made, Vec<String>), String> {
    if path.exists() {
        return Err(format!("{} exists", path.display()));
    }
    refuse_symlinks(root)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    ensure_excluded(root);
    let path_s = path.to_string_lossy();
    let entry = entry(root, path)?;
    let mut first = None;
    if let Some(e) = &entry {
        first.clone_from(&e.branch);
        if let (None, Some(head)) = (&e.branch, &e.head) {
            if commits_only_on(root, std::slice::from_ref(head), &[])? > 0 {
                let saved = free_branch(root, branch)?;
                run(root, &["branch", &saved, head])?;
                first = Some(saved);
            }
        }
    }
    let mut kept = None;
    for b in first.iter().chain(branches) {
        if branch_tip(root, b)?.is_some() {
            kept = Some(b);
            break;
        }
    }
    if entry.is_some() {
        // Git refuses to add a folder it still lists.
        let _ = run(root, &["worktree", "remove", "--force", &path_s]);
    }
    let add = |args: &[&str]| {
        run(
            root,
            &[hooks(received), &["worktree", "add", "--quiet"], args].concat(),
        )
    };
    let (made, added) = if let Some(b) = kept {
        let line = format!("branch refs/heads/{b}");
        let elsewhere = run(root, &["worktree", "list", "--porcelain"])?
            .lines()
            .any(|l| l == line);
        if elsewhere {
            let at = format!("refs/heads/{b}");
            (Made::Detached(b.clone()), add(&["--detach", &path_s, &at]))
        } else {
            (Made::On(b.clone()), add(&[&path_s, b]))
        }
    } else {
        let commit = format!("{base}^{{commit}}");
        let found = git(root, &["rev-parse", "--verify", "--quiet", &commit]);
        let base = found.map_or("HEAD", |_| base);
        let made = Made::New {
            branch: branch.to_string(),
            base: base.to_string(),
        };
        // In two steps, as in `create_worktree_from`.
        let new = ["branch", "--no-track", branch, base];
        let added = run(root, &[hooks(received), &new].concat());
        (made, added.and_then(|_| add(&[&path_s, branch])))
    };
    if let Err(e) = added {
        let _ = remove_worktree_keep_branch(root, path);
        return Err(e);
    }
    Ok((made, copy_worktree_includes(root, path)))
}

/// Add `/.orchestra/` to the repo's info/exclude once.
fn ensure_excluded(root: &Path) {
    let Some(common) = git(
        root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    ) else {
        return;
    };
    let info = PathBuf::from(common).join("info");
    let exclude = info.join("exclude");
    let current = std::fs::read_to_string(&exclude).unwrap_or_default();
    if current
        .lines()
        .any(|l| l.trim() == "/.orchestra/" || l.trim() == ".orchestra/")
    {
        return;
    }
    let _ = std::fs::create_dir_all(&info);
    let mut next = current;
    if !next.is_empty() && !next.ends_with('\n') {
        next.push('\n');
    }
    next.push_str("# orchestra session worktrees\n/.orchestra/\n");
    // Two tasks may start at once: neither may read half of the file.
    let _ = crate::paths::write_atomic(&exclude, &next);
}

/// Copy gitignored files matching `.worktreeinclude` (gitignore syntax) from
/// the main checkout into a new worktree. Tracked files are already there;
/// symlinks and anything resolving outside the worktree are skipped.
fn copy_worktree_includes(root: &Path, worktree: &Path) -> Vec<String> {
    let mut warnings = Vec::new();
    let include = root.join(".worktreeinclude");
    if !include.is_file() {
        return warnings;
    }
    let include_s = include.to_string_lossy().to_string();
    let listed = match run(
        root,
        &[
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-from",
            &include_s,
            "-z",
        ],
    ) {
        Ok(s) => s,
        Err(e) => {
            warnings.push(format!(".worktreeinclude skipped: {e}"));
            return warnings;
        }
    };
    for rel in listed.split('\0').filter(|s| !s.is_empty()) {
        // Never copy our own worktrees into each other.
        if rel.starts_with(".orchestra/") || rel.starts_with(".claude/worktrees/") {
            continue;
        }
        let src = root.join(rel);
        if src
            .symlink_metadata()
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(true)
        {
            warnings.push(format!("skipped symlink in .worktreeinclude: {rel}"));
            continue;
        }
        let dst = worktree.join(rel);
        if !dst.starts_with(worktree) || rel.split('/').any(|c| c == "..") {
            continue;
        }
        if let Some(parent) = dst.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Err(e) = std::fs::copy(&src, &dst) {
            warnings.push(format!("copy {rel}: {e}"));
        }
    }
    warnings
}

/// Copy `src`'s uncommitted work (staged, unstaged and untracked files)
/// into `dst`, a worktree created at `src`'s HEAD. Used by /branch.
pub fn carry_changes(src: &Path, dst: &Path) -> Result<usize, String> {
    let diff = Command::new("git")
        .args(["diff", "HEAD", "--binary"])
        .current_dir(src)
        .output()
        .map_err(|e| e.to_string())?;
    let mut n = 0;
    if !diff.stdout.is_empty() {
        use std::io::Write;
        let mut apply = Command::new("git")
            .args(["apply", "--whitespace=nowarn", "-"])
            .current_dir(dst)
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        apply
            .stdin
            .take()
            .ok_or("no stdin")?
            .write_all(&diff.stdout)
            .map_err(|e| e.to_string())?;
        let out = apply.wait_with_output().map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(format!(
                "git apply: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        n += 1;
    }
    let untracked = run(src, &["ls-files", "--others", "--exclude-standard", "-z"])?;
    for rel in untracked.split('\0').filter(|s| !s.is_empty()) {
        let from = src.join(rel);
        if from
            .symlink_metadata()
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(true)
        {
            continue;
        }
        let to = dst.join(rel);
        if let Some(p) = to.parent() {
            let _ = std::fs::create_dir_all(p);
        }
        std::fs::copy(&from, &to).map_err(|e| format!("copy {rel}: {e}"))?;
        n += 1;
    }
    Ok(n)
}

/// What is lost when the worktree is removed and `branch` deleted, in a few
/// words; None when nothing is. Lost are uncommitted files, and commits of
/// the worktree's HEAD (it may be on another branch, or on none) or of
/// `branch` that no remote, tag or other branch has. `going`: the branches
/// deleted at the same time, which save nothing. A check git cannot make
/// counts as lost work.
pub fn lost_with(
    repo_root: &Path,
    worktree: &Path,
    branch: &str,
    going: &[&str],
) -> Option<String> {
    let unchecked = |what: &str, e: String| format!("could not check {what} ({e})");
    let mut parts = Vec::new();
    let mut tips = Vec::new();
    if worktree.exists() {
        // Also when the user's git config hides untracked files.
        match run(
            worktree,
            &["status", "--porcelain", "--untracked-files=normal"],
        ) {
            Ok(s) if s.is_empty() => {}
            Ok(s) => parts.push(format!("{} uncommitted file(s)", s.lines().count())),
            Err(e) => parts.push(unchecked("for uncommitted files", e)),
        }
        match run(worktree, &["rev-parse", "--verify", "HEAD^{commit}"]) {
            Ok(tip) => tips.push(tip.trim().to_string()),
            Err(e) => parts.push(unchecked("the worktree's commits", e)),
        }
    }
    match branch_tip(repo_root, branch) {
        Ok(tip) => tips.extend(tip),
        Err(e) => parts.push(unchecked("the branch", e)),
    }
    let mut leaving = vec![branch];
    leaving.extend(going);
    match commits_only_on(repo_root, &tips, &leaving) {
        Ok(0) => {}
        Ok(n) => parts.push(format!("{n} commit(s) on no other branch")),
        Err(e) => parts.push(unchecked("for unmerged commits", e)),
    }
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// The commit `branch` is at; None when there is no such branch.
fn branch_tip(repo_root: &Path, branch: &str) -> Result<Option<String>, String> {
    // Unlike rev-parse, this succeeds for a branch that is not there.
    let refname = format!("refs/heads/{branch}");
    let out = run(
        repo_root,
        &["for-each-ref", "--format=%(objectname)", &refname],
    )?;
    Ok(out.lines().next().map(str::to_string))
}

/// How many commits of `tips` nothing else has once the branches `leaving`
/// are gone: no other branch, remote or tag, nor the main checkout.
fn commits_only_on(repo_root: &Path, tips: &[String], leaving: &[&str]) -> Result<u64, String> {
    if tips.is_empty() {
        return Ok(0);
    }
    let excludes: Vec<String> = leaving.iter().map(|b| format!("--exclude={b}")).collect();
    let mut args = vec!["rev-list", "--count"];
    args.extend(tips.iter().map(String::as_str));
    args.push("--not");
    args.extend(excludes.iter().map(String::as_str));
    // The excludes are for --branches only.
    args.extend(["--branches", "--remotes", "--tags", "HEAD"]);
    let out = run(repo_root, &args)?;
    out.trim()
        .parse()
        .map_err(|_| format!("git rev-list printed {out:?}"))
}

/// Remove a worktree and delete its branch.
pub fn remove_worktree(repo_root: &Path, worktree_path: &Path, branch: &str) -> Result<(), String> {
    let wt = worktree_path.to_string_lossy().to_string();
    let removed = run(repo_root, &["worktree", "remove", "--force", &wt]);
    // Branch delete is best-effort: it may already be gone or renamed.
    let _ = run(repo_root, &["branch", "-D", branch]);
    removed.map(|_| ())
}

/// Remove a worktree but keep its branch (it holds unmerged work).
pub fn remove_worktree_keep_branch(repo_root: &Path, worktree_path: &Path) -> Result<(), String> {
    let wt = worktree_path.to_string_lossy().to_string();
    run(repo_root, &["worktree", "remove", "--force", &wt]).map(|_| ())
}

/// `git branch -D <branch>`.
pub fn delete_branch(repo_root: &Path, branch: &str) -> Result<(), String> {
    run(repo_root, &["branch", "-D", branch]).map(|_| ())
}

/// The branch checked out in the worktree; `None` on a detached HEAD or
/// any git failure.
pub fn current_branch(worktree: &Path) -> Option<String> {
    run_inside(worktree, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Whether `branch` has the commit the worktree is at. False when git cannot
/// tell.
pub fn head_is_on(worktree: &Path, branch: &str) -> bool {
    let at = format!("refs/heads/{branch}");
    run_inside(worktree, &["merge-base", "--is-ancestor", "HEAD", &at]).is_ok()
}

/// git options that keep the repo's own hooks from running, for `received`
/// files.
fn hooks(received: bool) -> &'static [&'static str] {
    if received {
        &["-c", "core.hooksPath=/dev/null"]
    } else {
        &[]
    }
}

/// Put a detached worktree on a new `branch` at its HEAD (`git switch -c`),
/// keeping uncommitted changes, so a later commit lands on that branch.
/// Fails when `branch` already exists.
/// `received` as for `commit_wip`.
pub fn save_detached(worktree: &Path, branch: &str, received: bool) -> Result<(), String> {
    let mut args = hooks(received).to_vec();
    args.extend(["switch", "--quiet", "-c", branch]);
    run_inside(worktree, &args).map(|_| ())
}

/// Commit every change in the worktree, untracked files included. Uses the
/// configured identity; falls back to an orchestra one when none is set.
/// `received`: the files came from a Sailbox, so none may run as a hook.
pub fn commit_wip(worktree: &Path, task_short: &str, received: bool) -> Result<(), String> {
    run_inside(worktree, &["add", "-A"])?;
    let msg = format!("orchestra: WIP saved when task {task_short} moved to Done");
    // A WIP save must not fail on a signing setup with no agent reachable.
    let mut args: Vec<&str> = hooks(received).to_vec();
    args.extend(["-c", "commit.gpgsign=false"]);
    if run_inside(worktree, &["config", "user.email"]).is_err() {
        args.extend([
            "-c",
            "user.name=orchestra",
            "-c",
            "user.email=orchestra@localhost",
        ]);
    }
    args.extend(["commit", "--quiet", "--no-verify", "-m", &msg]);
    run_inside(worktree, &args).map(|_| ())
}

/// Delete cargo target dirs (any directory holding a `CACHEDIR.TAG`) up to
/// three levels below `worktree`, skipping `.git`. Returns how many were
/// removed.
pub fn remove_cargo_targets(worktree: &Path) -> u64 {
    fn walk(dir: &Path, depth: u32) -> u64 {
        if depth > 3 {
            return 0;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return 0;
        };
        let mut n = 0;
        for e in entries.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if !ft.is_dir() || e.file_name() == ".git" {
                continue;
            }
            let p = e.path();
            if p.join("CACHEDIR.TAG").is_file() {
                if std::fs::remove_dir_all(&p).is_ok() {
                    n += 1;
                }
            } else {
                n += walk(&p, depth + 1);
            }
        }
        n
    }
    walk(worktree, 1)
}

/// Total bytes of regular files under `path`, not following symlinks. 0 if
/// missing; unreadable entries are skipped.
pub fn dir_size(path: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    entries.flatten().map(|e| dir_size(&e.path())).sum()
}

/// True when the worktree has no uncommitted or untracked files. A missing
/// directory counts as clean.
pub fn is_clean(worktree: &Path) -> bool {
    if !worktree.exists() {
        return true;
    }
    run_inside(worktree, &["status", "--porcelain"]).is_ok_and(|s| s.trim().is_empty())
}

/// True when `branch` is merged into `base_ref`: it is an ancestor of it, or
/// its whole diff, squashed into one commit, is already on it (squash merge).
/// Any git failure counts as not merged.
pub fn is_merged(repo_root: &Path, branch: &str, base_ref: &str) -> bool {
    if run(
        repo_root,
        &["merge-base", "--is-ancestor", branch, base_ref],
    )
    .is_ok()
    {
        return true;
    }
    let Ok(base) = run(repo_root, &["merge-base", base_ref, branch]) else {
        return false;
    };
    let tree = format!("{branch}^{{tree}}");
    // Identity only for this throwaway commit object; nothing points at it.
    let Ok(squash) = run(
        repo_root,
        &[
            "-c",
            "user.name=orchestra",
            "-c",
            "user.email=orchestra@localhost",
            "commit-tree",
            &tree,
            "-p",
            base.trim(),
            "-m",
            "squash",
        ],
    ) else {
        return false;
    };
    let Ok(cherry) = run(repo_root, &["cherry", base_ref, squash.trim()]) else {
        return false;
    };
    let lines: Vec<&str> = cherry.lines().filter(|l| !l.trim().is_empty()).collect();
    lines.len() == 1 && lines[0].starts_with('-')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::{
        detect,
        tests::{clone_fixture, orchestra_worktrees},
    };

    #[test]
    fn a_hung_fetch_times_out() {
        use crate::repo::tests::sh;
        let tmp = tempfile::tempdir().unwrap();
        sh(tmp.path(), &["init", "-q"]);
        sh(
            tmp.path(),
            &["remote", "add", "origin", "ssh://nowhere.invalid/x"],
        );
        sh(tmp.path(), &["config", "core.sshCommand", "sleep 600 #"]);
        let start = std::time::Instant::now();
        let limit = std::time::Duration::from_millis(500);
        let e = fetch(tmp.path(), "origin", "main", limit).unwrap_err();
        assert!(e.contains("timed out"), "{e}");
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn an_error_starts_with_its_reason() {
        let tmp = tempfile::tempdir().unwrap();
        crate::repo::tests::sh(tmp.path(), &["init", "-q"]);
        let path = tmp.path().join("long".repeat(20));
        let path = path.to_str().unwrap();
        let args = ["worktree", "add", "--quiet", "-b", "x", path, "nowhere"];
        let e = run(tmp.path(), &args).unwrap_err();
        assert!(e.starts_with("git worktree add failed: "), "{e}");
        assert!(!e.contains('\n'), "{e}");
        assert!(!e.contains("--quiet"), "{e}");
        let e = run(tmp.path(), &["-c", "a.b=c", "commit", "-qm", "x"]).unwrap_err();
        assert!(e.starts_with("git commit failed: "), "{e}");
    }

    /// Another worktree of `clone` as `git worktree add` leaves it for a
    /// moment: its `commondir` is still empty. Returns that file.
    fn half_made_worktree(clone: &Path) -> PathBuf {
        let dir = clone.join(".git/worktrees/other");
        std::fs::create_dir_all(&dir).unwrap();
        // git's own mark, so that nothing prunes it meanwhile.
        std::fs::write(dir.join("locked"), "initializing").unwrap();
        std::fs::write(dir.join("HEAD"), "ref: refs/heads/other\n").unwrap();
        std::fs::write(dir.join("gitdir"), "/nowhere/other/.git\n").unwrap();
        std::fs::write(dir.join("commondir"), "").unwrap();
        dir.join("commondir")
    }

    #[test]
    fn only_a_worktree_in_between_makes_git_run_again() {
        for e in [
            "fatal: failed to read .git/worktrees/a/commondir: Success",
            "fatal: Invalid path '/r/.git/worktrees/a': No such file or directory",
        ] {
            assert!(half_made(e), "{e}");
        }
        let e = "fatal: '/r/.orchestra/worktrees/a' already exists";
        assert!(!half_made(e), "{e}");
    }

    #[test]
    fn a_worktree_is_made_while_another_is_half_made() {
        let tmp = tempfile::tempdir().unwrap();
        let clone = clone_fixture(tmp.path());
        let repo = detect(&clone).unwrap();
        let commondir = half_made_worktree(&clone);
        let e = run_git(
            Command::new("git").current_dir(&clone),
            &["worktree", "list"],
        );
        assert!(e.unwrap_err().contains("commondir"), "git reads the file");
        let other = std::thread::spawn(move || {
            std::thread::sleep(3 * HALF_MADE_PAUSE);
            std::fs::write(commondir, "../..\n").unwrap();
        });
        let wt = create_worktree(&repo, "a").unwrap();
        other.join().unwrap();
        assert!(wt.path.join("README").exists());
        assert_eq!(wt.warnings, Vec::<String>::new());
        assert_eq!(current_branch(&wt.path).as_deref(), Some("worktree-a"));
    }

    #[test]
    fn a_worktree_that_stays_half_made_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let clone = clone_fixture(tmp.path());
        half_made_worktree(&clone);
        let made = create_worktree(&detect(&clone).unwrap(), "a");
        let e = made.err().expect("refused");
        assert!(e.contains("commondir"), "{e}");
        assert!(!clone.join(".orchestra/worktrees/a").exists());
    }

    #[test]
    fn a_failed_add_leaves_no_worktree_or_branch() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let clone = clone_fixture(tmp.path());
        let hook = clone.join(".git/hooks/post-checkout");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(create_worktree(&detect(&clone).unwrap(), "a").is_err());
        assert_eq!(orchestra_worktrees(&clone), Vec::<String>::new());
    }

    #[test]
    fn give_worktree_records_it_on_the_session() {
        let tmp = tempfile::tempdir().unwrap();
        let clone = clone_fixture(tmp.path());
        let repo = detect(&clone).unwrap();
        let head = git(&clone, &["rev-parse", "HEAD"]).unwrap();
        for (name, base, want) in [
            ("a", None, "origin/trunk"),
            ("b", Some(head.as_str()), head.as_str()),
        ] {
            let backend = crate::session::Backend::Claude;
            let mut sess = Session::new(name.into(), "p".into(), String::new(), backend);
            let warnings = give_worktree(&mut sess, &repo, base).unwrap();
            assert_eq!(warnings, Vec::<String>::new());
            let path = repo.worktrees_dir().join(name);
            assert!(path.join("README").exists());
            assert_eq!(sess.worktree_path, path.to_string_lossy());
            assert_eq!(sess.repo_root.as_deref(), repo.root.to_str());
            assert_eq!(sess.base_ref.as_deref(), Some(want));
            assert_eq!(sess.branch, Some(format!("worktree-{name}")));
        }
    }

    #[test]
    fn a_taken_name_keeps_the_worktree_that_has_it() {
        let tmp = tempfile::tempdir().unwrap();
        let clone = clone_fixture(tmp.path());
        let repo = detect(&clone).unwrap();
        let first = create_worktree(&repo, "a").unwrap();
        assert!(create_worktree(&repo, "a").is_err());
        assert!(first.path.join("README").exists());
        assert_eq!(orchestra_worktrees(&clone), ["worktree-a", "a"]);
    }

    #[test]
    fn enclosing_worktree_paths() {
        let want = Some(("/r".into(), "/r/.orchestra/worktrees/n".into()));
        for dir in ["/r/.orchestra/worktrees/n", "/r/.orchestra/worktrees/n/tui"] {
            assert_eq!(enclosing(Path::new(dir)), want, "{dir}");
        }
        for dir in ["/r", "/r/.orchestra/worktrees", "/r/worktrees/n"] {
            assert_eq!(enclosing(Path::new(dir)), None, "{dir}");
        }
    }

    #[test]
    fn creates_nested_worktree_off_default_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let clone = clone_fixture(tmp.path());
        // Main checkout on some other branch with a dirty file: must be
        // left alone.
        crate::repo::tests::sh(&clone, &["checkout", "-q", "-b", "feature"]);
        std::fs::write(clone.join("dirty"), "x").unwrap();

        let repo = detect(&clone).unwrap();
        let wt = create_worktree(&repo, "fix-bug").unwrap();
        assert!(wt.path.ends_with(".orchestra/worktrees/fix-bug"));
        assert_eq!(wt.branch, "worktree-fix-bug");
        assert_eq!(
            git(&wt.path, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap(),
            "worktree-fix-bug"
        );
        assert_eq!(
            git(&wt.path, &["rev-parse", "HEAD"]),
            git(&clone, &["rev-parse", "origin/trunk"])
        );
        // Main checkout untouched and .orchestra/ hidden from status.
        assert_eq!(
            git(&clone, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap(),
            "feature"
        );
        let status = git(&clone, &["status", "--porcelain"]).unwrap();
        assert_eq!(status, "?? dirty");
        // Exclude line is written once.
        create_worktree(&repo, "second").unwrap();
        let excl = std::fs::read_to_string(clone.join(".git/info/exclude")).unwrap();
        assert_eq!(excl.matches("/.orchestra/").count(), 1);
    }

    #[test]
    fn copies_worktreeinclude_files() {
        let tmp = tempfile::tempdir().unwrap();
        let clone = clone_fixture(tmp.path());
        std::fs::write(clone.join(".gitignore"), ".env\nsecrets/\nbuild/\n").unwrap();
        std::fs::write(clone.join(".worktreeinclude"), ".env\nsecrets/\n").unwrap();
        std::fs::write(clone.join(".env"), "A=1").unwrap();
        std::fs::create_dir_all(clone.join("secrets")).unwrap();
        std::fs::write(clone.join("secrets/key"), "k").unwrap();
        std::fs::create_dir_all(clone.join("build")).unwrap();
        std::fs::write(clone.join("build/out"), "big").unwrap();

        let repo = detect(&clone).unwrap();
        let wt = create_worktree(&repo, "inc").unwrap();
        assert_eq!(
            std::fs::read_to_string(wt.path.join(".env")).unwrap(),
            "A=1"
        );
        assert!(wt.path.join("secrets/key").exists());
        assert!(
            !wt.path.join("build/out").exists(),
            "not listed in .worktreeinclude"
        );
    }

    #[test]
    fn refuses_symlinked_dot_orchestra() {
        let tmp = tempfile::tempdir().unwrap();
        let clone = clone_fixture(tmp.path());
        std::os::unix::fs::symlink(tmp.path(), clone.join(".orchestra")).unwrap();
        let repo = detect(&clone).unwrap();
        let err = create_worktree(&repo, "x").err().unwrap();
        assert!(err.contains("symlink"), "{err}");
    }

    #[test]
    fn carries_uncommitted_and_untracked() {
        let tmp = tempfile::tempdir().unwrap();
        let clone = clone_fixture(tmp.path());
        let repo = detect(&clone).unwrap();
        let a = create_worktree(&repo, "a").unwrap();
        std::fs::write(a.path.join("README"), "changed").unwrap();
        std::fs::write(a.path.join("new.txt"), "new").unwrap();
        let head = git(&a.path, &["rev-parse", "HEAD"]).unwrap();
        let b = create_worktree_from(&repo, "b", Some(&head)).unwrap();
        carry_changes(&a.path, &b.path).unwrap();
        assert_eq!(
            std::fs::read_to_string(b.path.join("README")).unwrap(),
            "changed"
        );
        assert_eq!(
            std::fs::read_to_string(b.path.join("new.txt")).unwrap(),
            "new"
        );
    }

    #[test]
    fn lost_work_and_remove() {
        let tmp = tempfile::tempdir().unwrap();
        let clone = clone_fixture(tmp.path());
        let repo = detect(&clone).unwrap();
        let wt = create_worktree(&repo, "w").unwrap();
        let lost = || lost_with(&repo.root, &wt.path, &wt.branch, &[]);
        assert_eq!(lost(), None);
        std::fs::write(wt.path.join("new"), "x").unwrap();
        assert_eq!(lost().as_deref(), Some("1 uncommitted file(s)"));
        remove_worktree(&repo.root, &wt.path, &wt.branch).unwrap();
        assert!(!wt.path.exists());
        assert!(git(
            &clone,
            &["rev-parse", "--verify", "--quiet", "refs/heads/worktree-w"]
        )
        .is_none());
    }

    fn commit(dir: &Path, file: &str) {
        std::fs::write(dir.join(file), file).unwrap();
        crate::repo::tests::sh(dir, &["add", "."]);
        crate::repo::tests::sh(dir, &["commit", "-q", "-m", file]);
    }

    /// A worktree `w` with one commit, and `make_again` for it.
    fn committed(clone: &Path) -> (Repo, Worktree, String) {
        let repo = detect(clone).unwrap();
        let wt = create_worktree(&repo, "w").unwrap();
        commit(&wt.path, "one");
        let tip = git(&wt.path, &["rev-parse", "HEAD"]).unwrap();
        (repo, wt, tip)
    }

    fn again(repo: &Repo, wt: &Worktree) -> Result<(Made, Vec<String>), String> {
        let branches = ["no-such-branch".to_string(), wt.branch.clone()];
        make_again(
            &repo.root,
            &wt.path,
            &branches,
            &wt.branch,
            "origin/trunk",
            false,
        )
    }

    #[test]
    fn makes_a_worktree_again_on_its_kept_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, wt, _) = committed(&clone_fixture(tmp.path()));
        remove_worktree_keep_branch(&repo.root, &wt.path).unwrap();
        assert!(!wt.path.exists());
        let made = again(&repo, &wt).unwrap();
        assert_eq!(made, (Made::On(wt.branch.clone()), Vec::new()));
        assert!(wt.path.join("one").exists());
        assert_eq!(current_branch(&wt.path), Some(wt.branch));
    }

    #[test]
    fn makes_a_worktree_again_from_the_base_when_its_branch_is_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, wt, _) = committed(&clone_fixture(tmp.path()));
        for (base, want) in [("origin/trunk", "origin/trunk"), ("no-such-ref", "HEAD")] {
            remove_worktree(&repo.root, &wt.path, &wt.branch).unwrap();
            let branches = std::slice::from_ref(&wt.branch);
            let (made, _) =
                make_again(&repo.root, &wt.path, branches, &wt.branch, base, false).unwrap();
            let new = Made::New {
                branch: wt.branch.clone(),
                base: want.into(),
            };
            assert_eq!(made, new);
            assert!(wt.path.join("README").exists());
            assert!(!wt.path.join("one").exists());
            assert_eq!(current_branch(&wt.path).as_ref(), Some(&wt.branch));
        }
    }

    #[test]
    fn a_kept_branch_that_is_checked_out_elsewhere_is_not_taken() {
        let tmp = tempfile::tempdir().unwrap();
        let clone = clone_fixture(tmp.path());
        let (repo, wt, tip) = committed(&clone);
        remove_worktree_keep_branch(&repo.root, &wt.path).unwrap();
        crate::repo::tests::sh(&clone, &["checkout", "-q", &wt.branch]);
        let (made, _) = again(&repo, &wt).unwrap();
        assert_eq!(made, Made::Detached(wt.branch.clone()));
        assert_eq!(git(&wt.path, &["rev-parse", "HEAD"]), Some(tip));
        assert_eq!(current_branch(&wt.path), None);
        assert_eq!(current_branch(&clone), Some(wt.branch));
    }

    #[test]
    fn a_worktree_deleted_by_hand_is_made_again() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, wt, _) = committed(&clone_fixture(tmp.path()));
        std::fs::remove_dir_all(&wt.path).unwrap();
        assert_eq!(again(&repo, &wt).unwrap().0, Made::On(wt.branch.clone()));
        assert!(wt.path.join("one").exists());
    }

    #[test]
    fn a_worktree_deleted_by_hand_comes_back_on_the_branch_it_was_on() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, wt, _) = committed(&clone_fixture(tmp.path()));
        crate::repo::tests::sh(&wt.path, &["checkout", "-q", "-b", "mine"]);
        commit(&wt.path, "two");
        std::fs::remove_dir_all(&wt.path).unwrap();
        assert_eq!(again(&repo, &wt).unwrap().0, Made::On("mine".into()));
        assert!(wt.path.join("two").exists());
    }

    #[test]
    fn commits_on_no_branch_get_one() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, wt, _) = committed(&clone_fixture(tmp.path()));
        for (file, saved) in [("two", "worktree-w-saved"), ("three", "worktree-w-saved-2")] {
            crate::repo::tests::sh(&wt.path, &["checkout", "-q", "--detach"]);
            commit(&wt.path, file);
            std::fs::remove_dir_all(&wt.path).unwrap();
            assert_eq!(again(&repo, &wt).unwrap().0, Made::On(saved.into()));
            assert!(wt.path.join(file).exists());
        }
        // A detached commit that a branch has needs none.
        crate::repo::tests::sh(&wt.path, &["checkout", "-q", "--detach"]);
        std::fs::remove_dir_all(&wt.path).unwrap();
        again(&repo, &wt).unwrap();
        assert_eq!(branch_tip(&repo.root, "worktree-w-saved-3"), Ok(None));
    }

    /// Make every checkout fail, after git made the folder.
    fn post_checkout(clone: &Path, does: &str) {
        use std::os::unix::fs::PermissionsExt;
        let hook = clone.join(".git/hooks/post-checkout");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(&hook, format!("#!/bin/sh\n{does}\n")).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_failed_add_never_deletes_a_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let clone = clone_fixture(tmp.path());
        let (repo, wt, tip) = committed(&clone);
        remove_worktree_keep_branch(&repo.root, &wt.path).unwrap();
        // It exists, but is not among the branches to look for.
        let e = make_again(&repo.root, &wt.path, &[], &wt.branch, "HEAD", false).unwrap_err();
        assert!(e.contains("already exists"), "{e}");
        assert_eq!(branch_tip(&repo.root, &wt.branch), Ok(Some(tip.clone())));
        post_checkout(&clone, "exit 1");
        assert!(again(&repo, &wt).is_err());
        assert!(!wt.path.exists());
        assert_eq!(branch_tip(&repo.root, &wt.branch), Ok(Some(tip)));
    }

    #[test]
    fn a_git_error_is_not_a_missing_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, wt, tip) = committed(&clone_fixture(tmp.path()));
        remove_worktree_keep_branch(&repo.root, &wt.path).unwrap();
        // No program can be given a NUL byte.
        let branches = ["no\0name".to_string(), wt.branch.clone()];
        assert!(branch_tip(&repo.root, &branches[0]).is_err());
        let made = make_again(&repo.root, &wt.path, &branches, &wt.branch, "HEAD", false);
        assert!(made.is_err(), "{made:?}");
        assert!(!wt.path.exists());
        assert_eq!(branch_tip(&repo.root, &wt.branch), Ok(Some(tip)));
    }

    #[test]
    fn no_hook_runs_in_a_worktree_with_received_files() {
        let tmp = tempfile::tempdir().unwrap();
        let clone = clone_fixture(tmp.path());
        let repo = detect(&clone).unwrap();
        post_checkout(&clone, "touch hooked");
        let path = clone.join(".orchestra/worktrees/w");
        // On a new branch, and on one that is there.
        for branches in [vec![], vec!["w".to_string()]] {
            for received in [true, false] {
                let made = make_again(&clone, &path, &branches, "w", &repo.base_ref, received);
                assert!(made.is_ok(), "{made:?}");
                assert_eq!(path.join("hooked").exists(), !received);
                remove_worktree_keep_branch(&clone, &path).unwrap();
                if branches.is_empty() {
                    delete_branch(&clone, "w").unwrap();
                }
            }
            crate::repo::tests::sh(&clone, &["branch", "-f", "w"]);
        }
    }

    #[test]
    fn a_failed_try_keeps_the_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, wt, tip) = committed(&clone_fixture(tmp.path()));
        remove_worktree_keep_branch(&repo.root, &wt.path).unwrap();
        std::fs::create_dir_all(&wt.path).unwrap();
        std::fs::write(wt.path.join("mine"), "x").unwrap();
        let e = again(&repo, &wt).unwrap_err();
        assert_eq!(e, format!("{} exists", wt.path.display()));
        assert!(wt.path.join("mine").exists());
        assert_eq!(branch_tip(&repo.root, &wt.branch), Ok(Some(tip)));
    }

    #[test]
    fn is_merged_ancestor() {
        let tmp = tempfile::tempdir().unwrap();
        let clone = clone_fixture(tmp.path());
        let sh = crate::repo::tests::sh;
        sh(&clone, &["branch", "b"]);
        assert!(is_merged(&clone, "b", "trunk"));
        sh(&clone, &["checkout", "-q", "b"]);
        commit(&clone, "one");
        assert!(!is_merged(&clone, "b", "trunk"));
        sh(&clone, &["checkout", "-q", "trunk"]);
        sh(&clone, &["merge", "-q", "--ff-only", "b"]);
        assert!(is_merged(&clone, "b", "trunk"));
    }

    #[test]
    fn is_merged_squash() {
        let tmp = tempfile::tempdir().unwrap();
        let clone = clone_fixture(tmp.path());
        let sh = crate::repo::tests::sh;
        sh(&clone, &["checkout", "-q", "-b", "s"]);
        commit(&clone, "one");
        commit(&clone, "two");
        sh(&clone, &["checkout", "-q", "trunk"]);
        assert!(!is_merged(&clone, "s", "trunk"));
        sh(&clone, &["merge", "-q", "--squash", "s"]);
        sh(&clone, &["commit", "-q", "-m", "squashed"]);
        assert!(is_merged(&clone, "s", "trunk"));
    }

    #[test]
    fn is_clean_sees_untracked() {
        let tmp = tempfile::tempdir().unwrap();
        let clone = clone_fixture(tmp.path());
        assert!(is_clean(&clone));
        std::fs::write(clone.join("new"), "x").unwrap();
        assert!(!is_clean(&clone));
        std::fs::remove_file(clone.join("new")).unwrap();
        assert!(is_clean(&clone));
        assert!(is_clean(&clone.join("missing")));
    }

    #[test]
    fn current_branch_and_detached() {
        let tmp = tempfile::tempdir().unwrap();
        let clone = clone_fixture(tmp.path());
        let repo = detect(&clone).unwrap();
        let wt = create_worktree(&repo, "cb").unwrap();
        assert_eq!(current_branch(&wt.path).as_deref(), Some("worktree-cb"));
        crate::repo::tests::sh(&wt.path, &["checkout", "-q", "--detach"]);
        assert_eq!(current_branch(&wt.path), None);
    }

    #[test]
    fn commit_wip_commits_untracked_files() {
        let tmp = tempfile::tempdir().unwrap();
        let clone = clone_fixture(tmp.path());
        let repo = detect(&clone).unwrap();
        let wt = create_worktree(&repo, "wip").unwrap();
        // Signing that cannot work must not stop the WIP save (review R3).
        crate::repo::tests::sh(&clone, &["config", "commit.gpgsign", "true"]);
        crate::repo::tests::sh(&clone, &["config", "gpg.program", "false"]);
        std::fs::write(wt.path.join("untracked"), "x").unwrap();
        assert!(!is_clean(&wt.path));
        commit_wip(&wt.path, "abcd1234", false).unwrap();
        assert!(is_clean(&wt.path));
        let subject = git(&wt.path, &["log", "-1", "--format=%s"]).unwrap();
        assert!(subject.starts_with("orchestra: WIP saved"), "{subject}");
    }

    #[test]
    fn a_worktree_without_git_is_not_the_main_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let clone = clone_fixture(tmp.path());
        let repo = detect(&clone).unwrap();
        let wt = create_worktree(&repo, "half").unwrap().path;
        std::fs::write(clone.join("README"), "changed").unwrap();
        std::fs::write(clone.join("new"), "x").unwrap();
        std::fs::remove_file(wt.join(".git")).unwrap();
        let main = || {
            let state = [&["rev-parse", "HEAD"][..], &["status", "--porcelain"]];
            state.map(|args| git(&clone, args).unwrap())
        };
        let before = main();
        assert!(before[1].contains("README") && before[1].contains("new"));
        assert_eq!(current_branch(&wt), None);
        assert!(!is_clean(&wt));
        assert!(commit_wip(&wt, "abcd1234", false).is_err());
        assert!(save_detached(&wt, "saved", false).is_err());
        assert_eq!(main(), before);
    }

    #[test]
    fn remove_cargo_targets_only_tagged_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("tui/target/debug")).unwrap();
        std::fs::write(root.join("tui/target/CACHEDIR.TAG"), "tag").unwrap();
        std::fs::write(root.join("tui/target/debug/x"), "x").unwrap();
        std::fs::create_dir_all(root.join("tui/src")).unwrap();
        std::fs::write(root.join("tui/src/a.rs"), "fn a() {}").unwrap();
        assert_eq!(remove_cargo_targets(root), 1);
        assert!(!root.join("tui/target").exists());
        assert!(root.join("tui/src/a.rs").exists());
    }

    #[test]
    fn dir_size_counts_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a/three"), "123").unwrap();
        std::fs::write(root.join("a/b/five"), "12345").unwrap();
        assert_eq!(dir_size(root), 8);
        assert_eq!(dir_size(&root.join("missing")), 0);
    }
}
