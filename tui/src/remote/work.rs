// work.rs — Git work between a box and here, as bundles. A snapshot is the
// commit checked out plus one commit of everything uncommitted; taking it
// changes neither the files nor the index. The box's branches and stashes
// travel with it. Both sides run this code.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

const LIMIT: Duration = Duration::from_secs(120);
const OUT: &str = "refs/orchestra/out";
const WIP_MESSAGE: &str = "orchestra: uncommitted work";
/// Branches, and stashes, that travel at most.
const MAX_REFS: usize = 200;

/// The state of a worktree.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snap {
    pub branch: Option<String>,
    pub head: String,
    /// The tree of all files, uncommitted ones included.
    pub tree: String,
    /// A commit of `tree` on top of `head`, or `head` when all is committed.
    pub wip: String,
}

impl Snap {
    /// The same commit and the same files.
    pub fn same_work(&self, head: &str, tree: &str) -> bool {
        self.head == head && self.tree == tree
    }

    /// Only hashes, as git prints them: this comes from the box.
    pub fn check(&self) -> Result<(), String> {
        for h in [&self.head, &self.tree, &self.wip] {
            if !is_hash(h) {
                return Err("the Sailbox sent a bad snapshot".into());
            }
        }
        Ok(())
    }
}

/// The branches and stashes of a repo, as commits. Under `<ns>` they are
/// `<ns>/heads/<name>` and `<ns>/stash/<n>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Refs {
    pub heads: BTreeMap<String, String>,
    /// The newest first, as `git stash list` has them.
    pub stash: Vec<String>,
}

impl Refs {
    /// Those of the repo `dir`, the newest `MAX_REFS`.
    pub fn of(dir: &Path) -> Result<Self, String> {
        let count = format!("--count={MAX_REFS}");
        let heads = git(
            dir,
            &[
                "for-each-ref",
                "--sort=-committerdate",
                &count,
                "--format=%(objectname) %(refname)",
                "refs/heads",
            ],
        )?;
        let limit = format!("-n{MAX_REFS}");
        let stash = git(dir, &["stash", "list", &limit, "--format=%H"])?;
        Ok(Self {
            heads: ref_lines(&heads, "refs/heads/").collect(),
            stash: stash.lines().map(str::to_string).collect(),
        })
    }

    /// Those kept under `ns`.
    pub fn under(repo: &Path, ns: &str) -> Result<Self, String> {
        let all = git(
            repo,
            &["for-each-ref", "--format=%(objectname) %(refname)", ns],
        )?;
        let mut stash: Vec<(usize, String)> = ref_lines(&all, &format!("{ns}/stash/"))
            .filter_map(|(n, h)| Some((n.parse().ok()?, h)))
            .collect();
        stash.sort();
        Ok(Self {
            heads: ref_lines(&all, &format!("{ns}/heads/")).collect(),
            stash: stash.into_iter().map(|(_, h)| h).collect(),
        })
    }

    /// The names under `ns`, and what they name.
    fn named(&self, ns: &str) -> BTreeMap<String, String> {
        let heads = self.heads.iter();
        let heads = heads.map(|(n, h)| (format!("{ns}/heads/{n}"), h.clone()));
        let stash = self.stash.iter().enumerate();
        heads
            .chain(stash.map(|(n, h)| (format!("{ns}/stash/{n}"), h.clone())))
            .collect()
    }

    /// Only names and hashes git itself would give: this comes from the box.
    fn check(&self, repo: &Path) -> Result<(), String> {
        let bad = || "the Sailbox sent a bad branch".to_string();
        if self.heads.len() > MAX_REFS || self.stash.len() > MAX_REFS {
            return Err("the Sailbox sent too many branches".into());
        }
        if !self.heads.values().chain(&self.stash).all(|h| is_hash(h)) {
            return Err(bad());
        }
        for name in self.heads.keys() {
            // It prints another name for one like `@{-1}`.
            let same = git(repo, &["check-ref-format", "--branch", name]).is_ok_and(|n| n == *name);
            if !same || name.len() > 200 {
                return Err(bad());
            }
        }
        Ok(())
    }

    /// Make the refs under `ns` these.
    fn store(&self, repo: &Path, ns: &str) -> Result<(), String> {
        let (want, have) = (self.named(ns), Self::under(repo, ns)?.named(ns));
        // Of more branches than travel, those left out are not gone.
        let full = self.heads.len() >= MAX_REFS;
        let gone = have
            .keys()
            .filter(|n| !want.contains_key(*n) && !(full && n.starts_with(&format!("{ns}/heads/"))))
            .map(|n| format!("delete {n}\n"))
            .collect::<String>();
        let new = want
            .iter()
            .filter(|(n, h)| have.get(*n) != Some(h))
            .map(|(n, h)| format!("update {n} {h}\n"))
            .collect::<String>();
        // First what is gone: `a` may have become `a/b`.
        for lines in [gone, new].iter().filter(|l| !l.is_empty()) {
            git_in(repo, &["update-ref", "--stdin"], &[], lines)?;
        }
        Ok(())
    }
}

/// `<hash> <prefix><name>` lines as (name, hash).
fn ref_lines<'a>(text: &'a str, prefix: &'a str) -> impl Iterator<Item = (String, String)> + 'a {
    text.lines().filter_map(move |l| {
        let (hash, name) = l.split_once(' ')?;
        Some((name.strip_prefix(prefix)?.to_string(), hash.to_string()))
    })
}

pub fn is_hash(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applied {
    Done,
    /// The worktree has this work already.
    Same,
    /// The worktree was left alone: somebody changed it meanwhile, or, with
    /// their paths, ignored files there are in the way.
    Changed(Vec<String>),
}

impl Applied {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Same => "same",
            Self::Changed(_) => "changed",
        }
    }
}

/// Options for every git call on files that came from the other side: nothing
/// in them may run.
pub const SAFE: [&str; 6] = [
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "protocol.file.allow=user",
];

/// `git <args>` in `dir`, its output without the last newline.
pub fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    git_env(dir, args, &[])
}

fn git_env(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Result<String, String> {
    git_in(dir, args, env, "")
}

/// `git_env` with `input` on its standard input.
fn git_in(dir: &Path, args: &[&str], env: &[(&str, &str)], input: &str) -> Result<String, String> {
    use std::io::{Read, Write};
    use std::os::unix::process::CommandExt;
    let what = args
        .iter()
        .find(|a| !a.starts_with('-') && !a.contains('='))
        .unwrap_or(&"");
    let mut child = Command::new("git")
        .args(SAFE)
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .envs(env.iter().copied())
        // A pane that closes must not stop it halfway.
        .process_group(0)
        .stdin(if input.is_empty() {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("git {what}: {e}"))?;
    if let Some(mut to) = child.stdin.take() {
        // git reads it before it says anything, and its exit tells of errors.
        let _ = to.write_all(input.as_bytes());
    }
    let read = |from: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut b = Vec::new();
            if let Some(mut f) = from {
                let _ = f.read_to_end(&mut b);
            }
            b
        })
    };
    let out = read(child.stdout.take().map(|s| Box::new(s) as _));
    let err = read(child.stderr.take().map(|s| Box::new(s) as _));
    let started = Instant::now();
    let status = loop {
        match child.try_wait().map_err(|e| format!("git {what}: {e}"))? {
            Some(s) => break s,
            None if started.elapsed() > LIMIT => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("git {what} took more than {} s", LIMIT.as_secs()));
            }
            None => std::thread::sleep(Duration::from_millis(3)),
        }
    };
    let out = String::from_utf8_lossy(&out.join().unwrap_or_default())
        .trim_end()
        .to_string();
    if status.success() {
        return Ok(out);
    }
    let err = String::from_utf8_lossy(&err.join().unwrap_or_default()).into_owned();
    let line = err.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    Err(format!("git {what} failed: {line}"))
}

/// A path in the temp directory, removed when dropped.
pub struct Temp(pub PathBuf);

impl Temp {
    pub fn new(ext: &str) -> Self {
        let name = format!("orchestra-{}.{ext}", uuid::Uuid::new_v4());
        Self(std::env::temp_dir().join(name))
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The work in the worktree `dir` now.
pub fn snapshot(dir: &Path) -> Result<Snap, String> {
    let head = git(dir, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    snapshot_on(dir, head)
}

/// `snapshot` with `head` as the commit checked out. HEAD is not read again:
/// an agent may commit meanwhile.
fn snapshot_on(dir: &Path, head: String) -> Result<Snap, String> {
    let branch = git(dir, &["symbolic-ref", "--quiet", "--short", "HEAD"]).ok();
    let index = git(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
    )?;
    let temp = Temp::new("index");
    if Path::new(&index).exists() {
        // With its time: git looks twice at files as new as the index, which
        // may have changed without a change of size or second.
        std::fs::copy(&index, &temp.0)
            .and_then(|_| std::fs::metadata(&index)?.modified())
            .and_then(|t| {
                let copy = std::fs::OpenOptions::new().write(true).open(&temp.0)?;
                copy.set_modified(t)
            })
            .map_err(|e| format!("cannot copy the index: {e}"))?;
    }
    let file = temp.0.to_string_lossy().into_owned();
    let env = [("GIT_INDEX_FILE", file.as_str())];
    git_env(dir, &["add", "-A"], &env)?;
    let tree = git_env(dir, &["write-tree"], &env)?;
    let wip = if tree == git(dir, &["rev-parse", &format!("{head}^{{tree}}")])? {
        head.clone()
    } else {
        // A fixed author and time: the same files give the same commit.
        let who = |k: &'static str, v: &'static str| (k, v);
        git_env(
            dir,
            &["commit-tree", &tree, "-p", &head, "-m", WIP_MESSAGE],
            &[
                who("GIT_AUTHOR_NAME", "orchestra"),
                who("GIT_AUTHOR_EMAIL", "orchestra@localhost"),
                who("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z"),
                who("GIT_COMMITTER_NAME", "orchestra"),
                who("GIT_COMMITTER_EMAIL", "orchestra@localhost"),
                who("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z"),
            ],
        )?
    };
    Ok(Snap {
        branch,
        head,
        tree,
        wip,
    })
}

/// Write what `snap` and `refs` have and `have` has not to the file `out`,
/// with the refs `also`. False, and no file, when there is nothing new.
pub fn bundle(
    dir: &Path,
    snap: &Snap,
    refs: &Refs,
    have: &[String],
    also: &[&str],
    out: &Path,
) -> Result<bool, String> {
    let (head, wip) = (format!("{OUT}/head"), format!("{OUT}/wip"));
    git(dir, &["update-ref", &head, &snap.head])?;
    git(dir, &["update-ref", &wip, &snap.wip])?;
    refs.store(dir, OUT)?;
    let named = refs.named(OUT);
    let have: Vec<&str> = have
        .iter()
        .filter(|h| is_hash(h))
        .map(String::as_str)
        .collect();
    // Those of them this repo has.
    let known = if have.is_empty() {
        String::new()
    } else {
        git(
            dir,
            &[&["rev-list", "--no-walk", "--ignore-missing"], &have[..]].concat(),
        )?
    };
    let mut wanted: Vec<&str> = vec![&head, &wip];
    wanted.extend(named.keys().map(String::as_str));
    wanted.extend(also);
    if !known.is_empty() {
        wanted.push("--not");
        wanted.extend(known.lines());
    }
    if git(dir, &[&["rev-list", "-n", "1"], &wanted[..]].concat())?.is_empty() {
        return Ok(false);
    }
    let file = out.to_string_lossy();
    git(
        dir,
        &[&["bundle", "create", "--quiet", &file], &wanted[..]].concat(),
    )?;
    Ok(true)
}

/// What `import` must not lose: work that its refs name and nothing else has.
pub struct Keep<'a> {
    /// The refs such work gets: `<under>/<unix time>/head` and `/wip`.
    pub under: String,
    /// The tree both sides had last.
    pub agreed: &'a str,
}

impl Keep<'_> {
    /// Keep what `<ns>/head` and `<ns>/wip` name now, unless it is part of
    /// `new` or of another ref kept here, or both sides went on from it. The
    /// worktree does not count: it is about to get `new`.
    fn old(&self, repo: &Path, ns: &str, new: &Snap) -> Result<(), String> {
        let find = |name: String| git(repo, &["rev-parse", "--verify", "--quiet", &name]).ok();
        let (Some(head), Some(wip)) = (find(format!("{ns}/head")), find(format!("{ns}/wip")))
        else {
            return Ok(());
        };
        let within = |a: &str, b: &str| git(repo, &["merge-base", "--is-ancestor", a, b]).is_ok();
        let (heads, stash) = (format!("{ns}/heads"), format!("{ns}/stash"));
        let safe = |commit: &str| -> Result<bool, String> {
            let tree = git(repo, &["rev-parse", &format!("{commit}^{{tree}}")])?;
            if within(commit, &new.wip) || tree == new.tree || tree == self.agreed {
                return Ok(true);
            }
            let kept = git(
                repo,
                &[
                    "for-each-ref",
                    "--count=1",
                    "--contains",
                    commit,
                    &heads,
                    &stash,
                    &self.under,
                ],
            )?;
            Ok(!kept.is_empty())
        };
        if safe(&wip)? && safe(&head)? {
            return Ok(());
        }
        self.put(repo, &head, &wip)
    }

    /// Keep the commits `head` and `wip`.
    pub fn put(&self, repo: &Path, head: &str, wip: &str) -> Result<(), String> {
        let find = |name: String| git(repo, &["rev-parse", "--verify", "--quiet", &name]).ok();
        let mut at = crate::session::unix_now();
        while find(format!("{}/{at}/wip", self.under)).is_some() {
            at += 1;
        }
        for (name, hash) in [("head", head), ("wip", wip)] {
            let to = format!("{}/{at}/{name}", self.under);
            git(repo, &["update-ref", &to, hash])?;
        }
        Ok(())
    }
}

/// Take `snap` into `repo` as `<ns>/head` and `<ns>/wip`, and `refs`, unless
/// None, under `ns` too. `bundle` is None when it held nothing new. `keep`:
/// what head and wip named must stay.
pub fn import(
    repo: &Path,
    bundle: Option<&Path>,
    ns: &str,
    snap: &Snap,
    refs: Option<&Refs>,
    keep: Option<&Keep>,
) -> Result<(), String> {
    snap.check()?;
    if let Some(r) = refs {
        r.check(repo)?;
    }
    if let Some(b) = bundle {
        let file = b.to_string_lossy();
        // A ref the other side knew we have is left out of the bundle.
        let heads = git(repo, &["bundle", "list-heads", &file])?;
        let sent: HashSet<&str> = heads
            .lines()
            .filter_map(|l| Some(l.split_once(' ')?.1))
            .collect();
        let mut specs = vec![format!("{OUT}/head"), format!("{OUT}/wip")];
        specs.extend(refs.iter().flat_map(|r| r.named(OUT).into_keys()));
        specs.retain(|s| sent.contains(s.as_str()));
        let mut args = vec![
            "-c",
            "transfer.fsckObjects=true",
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-auto-gc",
            &file,
        ];
        args.extend(specs.iter().map(String::as_str));
        git(repo, &args)?;
    }
    if git(repo, &["rev-parse", &format!("{}^{{tree}}", snap.wip)])? != snap.tree {
        return Err("the Sailbox sent a bad snapshot".into());
    }
    // The branches first: what they have is not lost.
    if let Some(r) = refs {
        r.store(repo, ns)?;
    }
    if let Some(k) = keep {
        k.old(repo, ns, snap)?;
    }
    for (name, hash) in [("head", &snap.head), ("wip", &snap.wip)] {
        git(repo, &["update-ref", &format!("{ns}/{name}"), hash])?;
    }
    Ok(())
}

/// Give the new repo `dir` the other refs of `bundle`: the base, and the
/// branches and stashes an earlier box had.
pub fn unpack_refs(dir: &Path, bundle: &Path) -> Result<(), String> {
    let file = bundle.to_string_lossy();
    let sent = git(dir, &["bundle", "list-heads", &file])?;
    let stash = format!("{OUT}/stash");
    let mut args = vec!["fetch", "--quiet", "--no-tags", "--update-head-ok", &file];
    let to = [
        ("refs/remotes", "refs/remotes"),
        (&format!("{OUT}/heads"), "refs/heads"),
        (&stash, &stash),
    ]
    .into_iter()
    .filter(|(from, _)| sent.contains(&format!(" {from}/")))
    .map(|(from, to)| format!("+{from}/*:{to}/*"))
    .collect::<Vec<_>>();
    if to.is_empty() {
        return Ok(());
    }
    args.extend(to.iter().map(String::as_str));
    git(dir, &args)?;
    for commit in Refs::under(dir, OUT)?.stash.iter().rev() {
        let title = git(dir, &["log", "-1", "--format=%s", commit])?;
        git(dir, &["stash", "store", "-q", "-m", &title, commit])?;
    }
    Ok(())
}

/// Give `repo` the box's branches `refs`, stored under `ns`, as branches of its
/// own, as if the agent had made them here. One that is there already is left
/// alone, unless it came from this box, is still as it came and is checked out
/// nowhere. What each was given is `<ns>/made/<name>`.
pub fn branches(repo: &Path, ns: &str, refs: &Refs) -> Result<(), String> {
    let all = git(
        repo,
        &[
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            "refs/heads",
            "refs/remotes",
            &format!("{ns}/made"),
        ],
    )?;
    let of = |prefix: &str| ref_lines(&all, prefix).collect::<HashMap<_, _>>();
    let (here, remote) = (of("refs/heads/"), of("refs/remotes/"));
    let made = of(&format!("{ns}/made/"));
    let used = git(repo, &["worktree", "list", "--porcelain"])?;
    for (name, new) in &refs.heads {
        let full = format!("refs/heads/{name}");
        let last = made.get(name);
        let was = here.get(name);
        let ours = match was {
            // Not again when a person deleted it, nor over `origin/main`.
            None => last != Some(new) && !remote.contains_key(name),
            Some(h) => {
                last == Some(h) && h != new && !used.lines().any(|l| l == format!("branch {full}"))
            }
        };
        if !ours {
            continue;
        }
        let none = "0".repeat(new.len());
        let was = was.unwrap_or(&none);
        let lines = format!("update {full} {new} {was}\nupdate {ns}/made/{name} {new}\n");
        // A branch `a` here leaves no room for `a/b`.
        if let Err(e) = git_in(repo, &["update-ref", "--stdin"], &[], &lines) {
            super::log(&format!("branch {name} of a Sailbox not made here: {e}"));
        }
    }
    Ok(())
}

/// More files in the way than this are not looked for.
const MAX_IN_THE_WAY: usize = 100;

/// The files that `new` adds to the worktree `dir` and that would replace one
/// that is there and not in `now`: an ignored file, which nobody else has.
fn in_the_way(dir: &Path, now: &str, new: &str) -> Result<Vec<String>, String> {
    let added = git(
        dir,
        &[
            "diff-tree",
            "-r",
            "-z",
            "--diff-filter=A",
            "--no-renames",
            now,
            new,
        ],
    )?;
    let mut found = Vec::new();
    let mut known: Option<HashSet<String>> = None;
    // `:<mode> <mode> <hash> <hash> A`, then the path.
    let mut parts = added.split('\0');
    while let (Some(head), Some(path)) = (parts.next(), parts.next()) {
        if found.len() == MAX_IN_THE_WAY {
            break;
        }
        let want = head.split(' ').nth(3).unwrap_or_default();
        // The path itself, or a file where it needs a folder.
        let there = Path::new(path)
            .ancestors()
            .filter(|p| !p.as_os_str().is_empty())
            .find_map(|p| Some((p, std::fs::symlink_metadata(dir.join(p)).ok()?)));
        let Some((at, meta)) = there else { continue };
        let itself = at == Path::new(path);
        if meta.is_dir() && !itself {
            continue;
        }
        if known.is_none() {
            let all = git(dir, &["ls-tree", "-r", "-z", "--name-only", now])?;
            known = Some(all.split('\0').map(str::to_string).collect());
        }
        let ours = |p: &Path| {
            let name = p.to_string_lossy();
            known.as_ref().is_some_and(|k| k.contains(name.as_ref()))
        };
        if meta.is_dir() {
            if files_under(&dir.join(at)).any(|f| f.strip_prefix(dir).is_ok_and(|p| !ours(p))) {
                found.push(path.to_string());
            }
        } else if !ours(at) {
            let same = itself
                && meta.is_file()
                && git(dir, &["hash-object", "--no-filters", "--", path]).is_ok_and(|h| h == want);
            if !same {
                found.push(path.to_string());
            }
        }
    }
    Ok(found)
}

/// Everything below `dir` that is no folder.
fn files_under(dir: &Path) -> impl Iterator<Item = PathBuf> {
    let mut todo = vec![dir.to_path_buf()];
    std::iter::from_fn(move || loop {
        let p = todo.pop()?;
        if !std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir()) {
            return Some(p);
        }
        todo.extend(
            std::fs::read_dir(&p)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path()),
        );
    })
}

/// Put the imported `snap` in the worktree `dir`, when that is still as both
/// sides had it (`last`: head and tree). None: whatever is there. The local
/// branch keeps its name and moves to `snap.head`.
pub fn apply(dir: &Path, snap: &Snap, last: Option<(&str, &str)>) -> Result<Applied, String> {
    snap.check()?;
    let now = snapshot(dir)?;
    if now.same_work(&snap.head, &snap.tree) {
        return Ok(Applied::Same);
    }
    if let Some((head, tree)) = last {
        // Work that `snap` was merged with is in it: nothing is lost.
        let within = |a: &str, b: &str| git(dir, &["merge-base", "--is-ancestor", a, b]).is_ok();
        let merged = within(&now.wip, &snap.wip) && !within(&now.wip, head);
        if !now.same_work(head, tree) && !merged {
            return Ok(Applied::Changed(Vec::new()));
        }
    }
    let blocked = in_the_way(dir, &now.tree, &snap.tree)?;
    if !blocked.is_empty() {
        return Ok(Applied::Changed(blocked));
    }
    // With every file in the index, those `snap` does not have are removed.
    // The branch goes straight to `snap.head`: others may look at it, and
    // this may be cut short.
    git(dir, &["read-tree", &now.tree])?;
    git(dir, &["read-tree", "--reset", "-u", &snap.tree])?;
    git(dir, &["reset", "--quiet", "--mixed", &snap.head])?;
    Ok(Applied::Done)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::tests::sh;

    /// A repo with one commit, and a copy of it as the other side.
    fn two() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
        std::fs::create_dir(&a).unwrap();
        sh(&a, &["init", "-q", "-b", "main"]);
        std::fs::write(a.join(".gitignore"), "ignored\n").unwrap();
        for f in ["keep", "edit", "gone"] {
            std::fs::write(a.join(f), f).unwrap();
        }
        sh(&a, &["add", "."]);
        sh(&a, &["commit", "-q", "-m", "one"]);
        let p = |p: &Path| p.to_string_lossy().into_owned();
        sh(tmp.path(), &["clone", "-q", &p(&a), &p(&b)]);
        (tmp, a, b)
    }

    const NS: &str = "refs/orchestra/remote/x";

    /// Move the work of `from` to `to`, which both had as `last`.
    fn carry(from: &Path, to: &Path, last: &Snap) -> (Snap, Applied) {
        let snap = snapshot(from).unwrap();
        let f = Temp::new("bundle");
        let have = [last.head.clone(), last.wip.clone(), "f".repeat(40)];
        let new = bundle(from, &snap, &Refs::default(), &have, &[], &f.0).unwrap();
        assert_eq!(new, f.0.exists());
        import(to, new.then_some(&f.0), NS, &snap, None, None).unwrap();
        let applied = apply(to, &snap, Some((&last.head, &last.tree))).unwrap();
        (snap, applied)
    }

    fn status(dir: &Path) -> String {
        git(dir, &["status", "--porcelain"]).unwrap()
    }

    #[test]
    fn work_travels_both_ways() {
        let (_tmp, a, b) = two();
        let start = snapshot(&a).unwrap();
        assert_eq!(start.head, start.wip);
        assert_eq!(start.branch.as_deref(), Some("main"));

        std::fs::write(b.join("new"), "committed").unwrap();
        sh(&b, &["add", "new"]);
        sh(&b, &["commit", "-q", "-m", "two"]);
        std::fs::write(b.join("edit"), "changed").unwrap();
        std::fs::write(b.join("untracked"), "u").unwrap();
        std::fs::write(b.join("ignored"), "i").unwrap();
        std::fs::remove_file(b.join("gone")).unwrap();
        let before = status(&b);
        let (one, applied) = carry(&b, &a, &start);
        assert_eq!(applied, Applied::Done);
        // Neither the box's index nor its files changed, and here they are the same.
        assert_eq!(status(&b), before);
        assert_eq!(status(&a), before);
        assert_eq!(std::fs::read_to_string(a.join("edit")).unwrap(), "changed");
        assert!(!a.join("gone").exists() && !a.join("ignored").exists());
        assert_eq!(snapshot(&a).unwrap(), one);
        // The branch was never at the commit that carries the loose files.
        assert_ne!(one.wip, one.head);
        let been = git(&a, &["reflog", "--format=%H"]).unwrap();
        assert!(!been.contains(&one.wip), "{been}");

        // Back: an untracked file deleted, the rest committed.
        std::fs::remove_file(a.join("untracked")).unwrap();
        sh(&a, &["add", "-A"]);
        sh(&a, &["commit", "-q", "-m", "three"]);
        let (two, applied) = carry(&a, &b, &one);
        assert_eq!(applied, Applied::Done);
        assert!(!b.join("untracked").exists());
        assert_eq!(std::fs::read_to_string(b.join("ignored")).unwrap(), "i");
        assert_eq!(status(&b), "");
        // Nothing new: no bundle, and nothing to do.
        assert_eq!(carry(&a, &b, &two).1, Applied::Same);
    }

    #[test]
    fn a_changed_worktree_is_left_alone() {
        let (_tmp, a, b) = two();
        let start = snapshot(&a).unwrap();
        std::fs::write(b.join("edit"), "theirs").unwrap();
        std::fs::write(a.join("edit"), "ours").unwrap();
        let (snap, applied) = carry(&b, &a, &start);
        assert_eq!(applied, Applied::Changed(vec![]));
        assert_eq!(std::fs::read_to_string(a.join("edit")).unwrap(), "ours");
        assert_eq!(
            git(&a, &["show", &format!("{NS}/wip:edit")]).unwrap(),
            "theirs"
        );
        assert_eq!(
            git(&a, &["rev-parse", &format!("{NS}/head")]).unwrap(),
            snap.head
        );
        // Merged by hand here, it goes back and nothing is left to do.
        sh(&a, &["commit", "-q", "-am", "ours"]);
        sh(&a, &["merge", "-q", "-X", "ours", "-m", "both", &snap.wip]);
        assert_eq!(carry(&a, &b, &start).1, Applied::Done);
        assert_eq!(status(&b), "");
        assert_eq!(std::fs::read_to_string(b.join("edit")).unwrap(), "ours");
    }

    #[test]
    fn an_ignored_file_here_is_not_replaced() {
        let (_tmp, a, b) = two();
        let start = snapshot(&a).unwrap();
        let force = |dir: &Path, f: &str| sh(dir, &["add", "-f", f]);
        std::fs::write(b.join("ignored"), "theirs").unwrap();
        force(&b, "ignored");
        std::fs::write(a.join("ignored"), "ours").unwrap();
        assert_eq!(
            carry(&b, &a, &start).1,
            Applied::Changed(vec!["ignored".into()])
        );
        assert_eq!(std::fs::read_to_string(a.join("ignored")).unwrap(), "ours");
        // The same file is no conflict.
        std::fs::write(a.join("ignored"), "theirs").unwrap();
        assert_eq!(carry(&b, &a, &start).1, Applied::Done);

        // A folder where the box has a file, and the other way round.
        let (_tmp, a, b) = two();
        let start = snapshot(&a).unwrap();
        std::fs::create_dir(a.join("d")).unwrap();
        std::fs::write(a.join("d/ignored"), "ours").unwrap();
        std::fs::write(b.join("d"), "theirs").unwrap();
        assert_eq!(carry(&b, &a, &start).1, Applied::Changed(vec!["d".into()]));
        assert!(a.join("d/ignored").exists());
        std::fs::remove_file(b.join("d")).unwrap();
        std::fs::write(a.join("ignored"), "ours").unwrap();
        std::fs::create_dir(b.join("ignored")).unwrap();
        std::fs::write(b.join("ignored/x"), "theirs").unwrap();
        force(&b, "ignored/x");
        assert_eq!(
            carry(&b, &a, &start).1,
            Applied::Changed(vec!["ignored/x".into()])
        );
        assert!(a.join("ignored").is_file());

        // Tracked files make room as always.
        let (_tmp, a, b) = two();
        let start = snapshot(&a).unwrap();
        std::fs::remove_file(b.join("edit")).unwrap();
        std::fs::create_dir(b.join("edit")).unwrap();
        std::fs::write(b.join("edit/x"), "x").unwrap();
        let (one, applied) = carry(&b, &a, &start);
        assert_eq!(applied, Applied::Done);
        std::fs::remove_dir_all(b.join("edit")).unwrap();
        std::fs::write(b.join("edit"), "a file again").unwrap();
        assert_eq!(carry(&b, &a, &one).1, Applied::Done);
        assert!(a.join("edit").is_file());
    }

    #[test]
    fn a_branch_moved_back_here_is_left_alone() {
        let (_tmp, a, b) = two();
        std::fs::write(a.join("x"), "x").unwrap();
        sh(&a, &["add", "."]);
        sh(&a, &["commit", "-q", "-m", "x"]);
        let start = snapshot(&b).unwrap();
        let (one, _) = carry(&a, &b, &start);
        sh(&a, &["reset", "-q", "--hard", "HEAD~1"]);
        std::fs::write(b.join("edit"), "more").unwrap();
        assert_eq!(carry(&b, &a, &one).1, Applied::Changed(vec![]));
    }

    #[test]
    fn a_rebased_branch_is_applied() {
        let (_tmp, a, b) = two();
        commit(&b, "x");
        let (one, _) = carry(&b, &a, &snapshot(&a).unwrap());
        sh(&b, &["checkout", "-q", "-b", "other", "HEAD~1"]);
        commit(&b, "y");
        sh(&b, &["cherry-pick", &one.head]);
        let (two, applied) = carry(&b, &a, &one);
        assert_eq!(applied, Applied::Done);
        let here = snapshot(&a).unwrap();
        assert_eq!(
            (&here.head, here.branch.as_deref()),
            (&two.head, Some("main"))
        );
        // A branch moved back has nothing new to send, and still moves.
        sh(&b, &["reset", "-q", "--hard", "HEAD~2"]);
        assert_eq!(carry(&b, &a, &two).1, Applied::Done);
        assert!(!a.join("x").exists());
    }

    #[test]
    fn a_commit_during_a_snapshot_leaves_it_whole() {
        let (_tmp, a, b) = two();
        let before = snapshot(&a).unwrap();
        std::fs::write(a.join("new"), "new").unwrap();
        sh(&a, &["add", "."]);
        sh(&a, &["commit", "-q", "-m", "two"]);
        let snap = snapshot_on(&a, before.head.clone()).unwrap();
        assert_ne!(snap.wip, before.head);
        let f = Temp::new("bundle");
        assert!(bundle(&a, &snap, &Refs::default(), &[before.head], &[], &f.0).unwrap());
        import(&b, Some(&f.0), NS, &snap, None, None).unwrap();
    }

    #[test]
    fn work_that_is_nowhere_else_is_kept() {
        let (_tmp, a, b) = two();
        let kept = |agreed: &str, new: &Snap| {
            let k = Keep {
                under: "refs/orchestra/kept/x".into(),
                agreed,
            };
            import(&b, None, NS, new, None, Some(&k)).unwrap();
            let refs = git(&b, &["for-each-ref", "--format=%(objectname)", &k.under]).unwrap();
            refs.lines().map(str::to_string).collect::<Vec<_>>()
        };
        let first = snapshot(&b).unwrap();
        std::fs::write(a.join("edit"), "from the box").unwrap();
        let aside = snapshot(&a).unwrap();
        let f = Temp::new("bundle");
        bundle(&a, &aside, &Refs::default(), &[], &[], &f.0).unwrap();
        import(&b, Some(&f.0), NS, &aside, None, None).unwrap();
        // The same again, or what both sides had: nothing to keep.
        assert!(kept("", &aside).is_empty());
        assert!(kept(&aside.tree, &first).is_empty());
        // Refs that name the older work now: it is part of the new.
        assert!(kept("", &aside).is_empty());
        std::fs::write(b.join("edit"), "from here").unwrap();
        let here = snapshot(&b).unwrap();
        assert_eq!(kept("", &here), [aside.head.clone(), aside.wip.clone()]);
        // Kept already.
        import(&b, None, NS, &aside, None, None).unwrap();
        assert_eq!(kept("", &here).len(), 2);
    }

    /// `carry` for the branches and stashes too, as a box's work comes here.
    fn bring(from: &Path, to: &Path) -> Refs {
        let (snap, refs) = (snapshot(from).unwrap(), Refs::of(from).unwrap());
        let mut have: Vec<String> = Refs::under(to, NS)
            .unwrap()
            .named(NS)
            .into_values()
            .collect();
        have.push(git(to, &["rev-parse", "HEAD"]).unwrap());
        let f = Temp::new("bundle");
        let new = bundle(from, &snap, &refs, &have, &[], &f.0).unwrap();
        import(to, new.then_some(&f.0), NS, &snap, Some(&refs), None).unwrap();
        branches(to, NS, &refs).unwrap();
        assert_eq!(Refs::under(to, NS).unwrap(), refs);
        refs
    }

    fn commit(dir: &Path, f: &str) -> String {
        std::fs::write(dir.join(f), f).unwrap();
        sh(dir, &["add", "."]);
        sh(dir, &["commit", "-q", "-m", f]);
        git(dir, &["rev-parse", "HEAD"]).unwrap()
    }

    fn at(dir: &Path, name: &str) -> Option<String> {
        git(dir, &["rev-parse", "--verify", "--quiet", name]).ok()
    }

    #[test]
    fn branches_and_stashes_travel() {
        let (_tmp, a, b) = two();
        sh(&a, &["branch", "taken"]);
        let taken = at(&a, "taken");
        sh(&b, &["checkout", "-q", "-b", "feat/a"]);
        let one = commit(&b, "x");
        for n in ["s1", "s2"] {
            std::fs::write(b.join("edit"), n).unwrap();
            sh(&b, &["stash"]);
        }
        sh(&b, &["checkout", "-q", "-b", "feat/b", "main"]);
        let two = commit(&b, "y");
        sh(&b, &["branch", "taken"]);
        let refs = bring(&b, &a);
        assert_eq!(refs.stash.len(), 2);
        assert_eq!(
            git(&a, &["show", &format!("{NS}/stash/0:edit")]).unwrap(),
            "s2"
        );
        assert_eq!((at(&a, "feat/a"), at(&a, "feat/b")), (Some(one), Some(two)));
        // Only under the box's own name.
        assert_eq!(at(&a, "taken"), taken);
        assert_ne!(at(&a, &format!("{NS}/heads/taken")), taken);

        // Moved in the box: moved here, unless it changed or is in use here.
        let two = commit(&b, "z");
        bring(&b, &a);
        assert_eq!(at(&a, "feat/b"), Some(two.clone()));
        sh(&a, &["checkout", "-q", "feat/b"]);
        commit(&b, "z2");
        bring(&b, &a);
        assert_eq!(at(&a, "feat/b"), Some(two));
        sh(&a, &["checkout", "-q", "main"]);
        sh(&a, &["branch", "-f", "feat/b", "main"]);
        let mine = at(&a, "feat/b");
        commit(&b, "z3");
        bring(&b, &a);
        assert_eq!(at(&a, "feat/b"), mine);

        // Deleted there: the branch here stays. `a` can become `a/b`.
        sh(&b, &["branch", "-q", "-D", "feat/a"]);
        sh(&b, &["branch", "feat/a/c"]);
        sh(&b, &["stash", "drop", "-q"]);
        assert_eq!(bring(&b, &a).stash.len(), 1);
        assert!(at(&a, "feat/a").is_some() && at(&a, "feat/a/c").is_none());
        // Deleted here: it does not come back by itself.
        sh(&a, &["branch", "-q", "-D", "feat/a"]);
        sh(&b, &["branch", "-q", "-D", "feat/a/c"]);
        sh(
            &b,
            &["branch", "feat/a", &format!("{}~0", refs.heads["feat/a"])],
        );
        bring(&b, &a);
        assert_eq!(at(&a, "feat/a"), None);
    }

    #[test]
    fn bad_branches_are_refused() {
        let (_tmp, a, _) = two();
        let snap = snapshot(&a).unwrap();
        let with = |name: &str, hash: &str| Refs {
            heads: [(name.to_string(), hash.to_string())].into(),
            stash: Vec::new(),
        };
        let taken = |r: &Refs| import(&a, None, NS, &snap, Some(r), None).is_ok();
        assert!(taken(&with("good/name", &snap.head)));
        for bad in [
            "-d", "@{-1}", "a b", "a:b", "../x", "a..b", "x.lock", "", "a\nb",
        ] {
            assert!(!taken(&with(bad, &snap.head)), "{bad}");
        }
        assert!(!taken(&with("x", "HEAD")));
        let many = (0..=MAX_REFS).map(|n| (format!("b{n}"), snap.head.clone()));
        assert!(!taken(&Refs {
            heads: many.collect(),
            stash: Vec::new()
        }));
        // It would be taken for the remote's.
        sh(&a, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        branches(&a, NS, &with("origin/main", &snap.head)).unwrap();
        assert_eq!(at(&a, "refs/heads/origin/main"), None);
    }

    #[test]
    fn work_left_for_another_branch_is_kept() {
        let (_tmp, a, b) = two();
        let keep = Keep {
            under: "refs/orchestra/kept/x".into(),
            agreed: "",
        };
        let kept = || git(&a, &["for-each-ref", &keep.under]).unwrap();
        let bring = |refs: bool| {
            let (snap, r) = (snapshot(&b).unwrap(), Refs::of(&b).unwrap());
            let f = Temp::new("bundle");
            bundle(&b, &snap, &r, &[], &[], &f.0).unwrap();
            import(&a, Some(&f.0), NS, &snap, refs.then_some(&r), Some(&keep)).unwrap();
            apply(&a, &snap, None).unwrap();
        };
        commit(&b, "x");
        bring(true);
        // The branch still has the commit.
        sh(&b, &["checkout", "-q", "-b", "other", "HEAD~1"]);
        commit(&b, "y");
        bring(true);
        assert_eq!(kept(), "");
        // Only the worktree has it, and that moves on.
        sh(&b, &["reset", "-q", "--hard", "HEAD~1"]);
        commit(&b, "z");
        bring(true);
        assert_eq!(kept().lines().count(), 2);
    }

    #[test]
    fn hooks_in_the_tree_do_not_run() {
        use std::os::unix::fs::PermissionsExt;
        let (tmp, a, b) = two();
        let start = snapshot(&a).unwrap();
        sh(&a, &["config", "core.hooksPath", "hooks"]);
        std::fs::create_dir(b.join("hooks")).unwrap();
        let ran = tmp.path().join("ran");
        for hook in [
            "post-checkout",
            "reference-transaction",
            "post-index-change",
        ] {
            let h = b.join("hooks").join(hook);
            std::fs::write(&h, format!("#!/bin/sh\ntouch {}\n", ran.display())).unwrap();
            std::fs::set_permissions(&h, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let (one, applied) = carry(&b, &a, &start);
        assert_eq!(applied, Applied::Done);
        std::fs::write(b.join("edit"), "more").unwrap();
        assert_eq!(carry(&b, &a, &one).1, Applied::Done);
        assert!(!ran.exists());
    }

    #[test]
    fn a_bad_snapshot_is_refused() {
        let (_tmp, a, _) = two();
        let good = snapshot(&a).unwrap();
        for bad in ["--upload-pack=x", "HEAD", ""] {
            let snap = Snap {
                wip: bad.into(),
                ..good.clone()
            };
            assert!(import(&a, None, NS, &snap, None, None).is_err());
            assert!(apply(&a, &snap, None).is_err());
        }
        // Hashes that do not belong together.
        let snap = Snap {
            tree: "a".repeat(40),
            ..good
        };
        assert!(import(&a, None, NS, &snap, None, None).is_err());
    }
}
