// cargo_trim.rs — keeps the build folder that a repo's worktrees share
// (cargo_share.rs) near `CAP`. `orchestra watch` runs it every minute (`tick`);
// by hand: `orchestra cargo-trim`.
//
// What goes, in this order:
//   1. the outputs of worktrees that no longer exist, whatever the size;
//   2. over the cap: those of the other worktrees, the longest unused first;
//   3. still over the cap, and no cargo runs in any worktree of the repo: the
//      dependencies, the oldest first.
//
// Two things protect a running cargo:
//   - cargo's own lock, held here while outputs are chosen and moved away:
//     cargo holds it while it compiles;
//   - the environment of every cargo (`/proc`): cargo frees its lock before
//     it runs the tests, whose programs lie in the shared folder. The launcher
//     puts the workspace and its key there.
//
// Outputs are first renamed to `TRASH` and deleted once the lock is free, so
// other builds wait for a rename, not for the deletion of gigabytes.
//
// Builds may follow each other without a gap, so the timer waits for a profile
// folder's lock as long as it takes, on one thread per folder: the pass itself
// goes on. By hand, a folder whose lock stays taken for `WAIT` is skipped.

use std::collections::{HashMap, HashSet};
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use crate::cargo_share;
use crate::session;
use crate::worktree::{self, dir_size};

/// The shared build dir is trimmed to this size.
pub const CAP: u64 = 4 << 30;
const EVERY_SECS: u64 = 60;
/// Cargo's lock file in each profile folder.
const LOCK: &str = ".cargo-build-lock";
/// The one of an older cargo.
const OLD_LOCK: &str = ".cargo-lock";
/// How long `orchestra cargo-trim` waits for one profile folder's lock.
const WAIT: Duration = Duration::from_secs(20);
/// Where outputs wait for their deletion, below the repo.
const TRASH: &str = ".orchestra/cargo-trash";
pub const USAGE: &str = "usage: orchestra cargo-trim [--repo DIR] [--cap MIB]";

/// Tells the keys of the workspaces that a cargo is running for; None: cannot
/// tell.
type InUse<'a> = &'a dyn Fn() -> Option<HashSet<String>>;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Owner {
    /// The key of a worktree's workspace.
    Worktree(String),
    Shared,
}

/// Outputs in one profile folder that are removed together.
struct Group {
    profile: PathBuf,
    owner: Owner,
    paths: Vec<PathBuf>,
    size: u64,
    used: SystemTime,
    /// Its worktree no longer exists.
    gone: bool,
}

/// The folders directly in `dir`, sorted; none when it cannot be read.
fn folders(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect();
    found.sort();
    found
}

/// Where profile folders can lie: `<dir>/debug`, `<dir>/<target>/debug`.
fn candidates(dir: &Path) -> Vec<PathBuf> {
    let children = folders(dir);
    let below: Vec<PathBuf> = children.iter().flat_map(|c| folders(c)).collect();
    children.into_iter().chain(below).collect()
}

/// The profile folders of the shared dir, in cargo's current layout.
fn profiles(dir: &Path) -> Vec<PathBuf> {
    let mut found = candidates(dir);
    found.retain(|p| p.join(LOCK).is_file() && !p.join(".fingerprint").is_dir());
    found.sort();
    found
}

/// An older cargo wrote here: its outputs cannot be told apart.
fn old_layout(dir: &Path) -> bool {
    candidates(dir)
        .iter()
        .any(|p| p.join(".fingerprint").is_dir())
}

/// What the launcher recorded: key -> the workspace's path and its last use.
fn records(dir: &Path) -> HashMap<String, (PathBuf, SystemTime)> {
    let Ok(entries) = std::fs::read_dir(dir.join("worktrees")) else {
        return HashMap::new();
    };
    entries
        .flatten()
        .filter_map(|e| {
            let content = std::fs::read_to_string(e.path()).ok()?;
            // Empty: it is being written.
            let path = Some(content.trim()).filter(|c| !c.is_empty())?;
            let used = e.metadata().and_then(|m| m.modified()).ok()?;
            let key = e.file_name().to_string_lossy().into_owned();
            Some((key, (PathBuf::from(path), used)))
        })
        .collect()
}

/// Only a path that is surely missing counts, not one that cannot be read.
fn is_gone(path: &Path) -> bool {
    path.is_absolute() && matches!(path.try_exists(), Ok(false))
}

fn is_key(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// The newest mtime of an output.
fn newest(path: &Path) -> SystemTime {
    [
        path.to_path_buf(),
        path.join("out"),
        path.join("fingerprint"),
    ]
    .iter()
    .filter_map(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
    .max()
    .unwrap_or(SystemTime::UNIX_EPOCH)
}

/// Every output in the shared dir, grouped by who owns it.
fn scan(dir: &Path) -> Vec<Group> {
    let records = records(dir);
    let mut groups = Vec::new();
    for profile in profiles(dir) {
        let mut outputs: Vec<(Owner, PathBuf)> = Vec::new();
        for unit in folders(&profile.join("build"))
            .iter()
            .flat_map(|p| folders(p))
        {
            let key = std::fs::read_to_string(unit.join("worktree-key")).unwrap_or_default();
            let owner = match key.trim() {
                key if is_key(key) => Owner::Worktree(key.into()),
                _ => Owner::Shared,
            };
            outputs.push((owner, unit));
        }
        for inc in folders(&profile.join("incremental")) {
            let owner = match inc.file_name().and_then(|n| n.to_str()) {
                Some(name) if is_key(name) => Owner::Worktree(name.into()),
                _ => Owner::Shared,
            };
            outputs.push((owner, inc));
        }
        let mut of_key: HashMap<String, usize> = HashMap::new();
        for (owner, path) in outputs {
            let (size, used) = (dir_size(&path), newest(&path));
            if let Owner::Worktree(key) = &owner {
                if let Some(&i) = of_key.get(key) {
                    let g: &mut Group = &mut groups[i];
                    g.paths.push(path);
                    g.size += size;
                    g.used = g.used.max(used);
                    continue;
                }
                of_key.insert(key.clone(), groups.len());
            }
            groups.push(Group {
                profile: profile.clone(),
                owner,
                paths: vec![path],
                size,
                used,
                gone: false,
            });
        }
    }
    for g in &mut groups {
        let Owner::Worktree(key) = &g.owner else {
            continue;
        };
        if let Some((path, used)) = records.get(key) {
            g.used = *used;
            g.gone = is_gone(path);
        }
    }
    groups
}

/// The groups to remove (see the header). `total` is the size of the shared
/// dir, `in_use` the keys of the workspaces that a cargo is running for.
fn plan(groups: &[Group], total: u64, cap: u64, in_use: &HashSet<String>) -> Vec<usize> {
    let free = |g: &Group| matches!(&g.owner, Owner::Worktree(key) if !in_use.contains(key));
    let oldest_first = |want: &dyn Fn(&Group) -> bool| {
        let mut found: Vec<usize> = (0..groups.len()).filter(|&i| want(&groups[i])).collect();
        found.sort_by_key(|&i| groups[i].used);
        found
    };
    let mut chosen = oldest_first(&|g| free(g) && g.gone);
    let mut left = total;
    for &i in &chosen {
        left = left.saturating_sub(groups[i].size);
    }
    let mut next = oldest_first(&|g| free(g) && !g.gone);
    if in_use.is_empty() {
        next.extend(oldest_first(&|g| g.owner == Owner::Shared));
    }
    for i in next {
        if left <= cap {
            break;
        }
        left = left.saturating_sub(groups[i].size);
        chosen.push(i);
    }
    chosen
}

/// The keys of the workspaces of `root`'s worktrees that a cargo is running
/// for. None: cannot tell. Only cargo itself counts (and tools like
/// cargo-nextest): it lives until its tests end, and a program that it left
/// behind may run for days. `cargo run` replaces itself with the program, but
/// that file is in the worktree's own `target`.
#[cfg(target_os = "linux")]
fn in_use(root: &Path) -> Option<HashSet<String>> {
    let worktrees = root.canonicalize().ok()?.join(".orchestra/worktrees");
    let worktrees = format!("{}/", worktrees.to_str()?);
    let mut keys = HashSet::new();
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        if !is_key(&entry.file_name().to_string_lossy()) {
            continue;
        }
        // `comm`: the name of the file it was started from.
        if !std::fs::read(entry.path().join("comm")).is_ok_and(|c| c.starts_with(b"cargo")) {
            continue;
        }
        // It ended, or it is another user's.
        let Ok(environ) = std::fs::read(entry.path().join("environ")) else {
            continue;
        };
        let var = |name: &str| {
            environ
                .split(|b| *b == 0)
                .find_map(|v| v.strip_prefix(name.as_bytes())?.strip_prefix(b"="))
                .map(|v| String::from_utf8_lossy(v).into_owned())
        };
        if var("ORCHESTRA_CARGO_WORKSPACE").is_some_and(|w| w.starts_with(&worktrees)) {
            keys.extend(var("CARGO_PROFILE_DEV_CODEGEN_UNITS"));
        }
    }
    Some(keys)
}

/// Without `/proc`: nothing is in use when no cargo runs at all, else it
/// cannot be told.
#[cfg(not(target_os = "linux"))]
fn in_use(_root: &Path) -> Option<HashSet<String>> {
    (!cargo_running()).then(HashSet::new)
}

/// Whether a `cargo` process may be running: false only when pgrep runs and
/// reports no match (exit 1). A missing pgrep or any other result counts as
/// running, so nothing is deleted under a build.
#[cfg(not(target_os = "linux"))]
fn cargo_running() -> bool {
    match std::process::Command::new("pgrep")
        .args(["-x", "cargo"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
    {
        Ok(st) => st.code() != Some(1),
        Err(_) => true,
    }
}

fn remove_dir(path: &Path) -> Result<(), String> {
    match std::fs::remove_dir_all(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("cannot delete {}: {e}", path.display()))
        }
        _ => Ok(()),
    }
}

fn open_lock(path: &Path) -> std::io::Result<File> {
    File::options().read(true).write(true).open(path)
}

fn lock_error(path: &Path, e: std::io::Error) -> String {
    format!("cannot lock {}: {e}", path.display())
}

/// Take cargo's lock `path`, waiting at most `limit`; None when it stays
/// taken. A thread waits for it in the kernel, in line with the cargos: a
/// poll would almost never win against them.
fn lock_within(path: &Path, limit: Duration) -> Result<Option<File>, String> {
    let (send, receive) = mpsc::channel();
    let wanted = path.to_path_buf();
    std::thread::spawn(move || {
        // When the caller gave up, this drops the file, which frees the lock.
        let _ = send.send(lock(&wanted));
    });
    match receive.recv_timeout(limit) {
        Ok(locked) => locked.map(Some),
        Err(_) => Ok(None),
    }
}

/// Take cargo's lock `path`, however long that takes.
fn lock(path: &Path) -> Result<File, String> {
    open_lock(path)
        .and_then(|f| f.lock().map(|()| f))
        .map_err(|e| lock_error(path, e))
}

/// Whether `lock` is still the file at `path`: during a long wait the folder
/// may have been removed and made again, with a lock file that a cargo holds.
fn is_current(lock: &File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let id = |m: &std::fs::Metadata| (m.dev(), m.ino());
    matches!(
        (lock.metadata(), std::fs::metadata(path)),
        (Ok(a), Ok(b)) if id(&a) == id(&b)
    )
}

/// What a trim did.
#[derive(Debug, Default, PartialEq)]
struct Trimmed {
    /// What was removed, with its size.
    removed: Vec<(String, u64)>,
    /// Profile folders left alone because a cargo holds their lock.
    skipped: Vec<PathBuf>,
}

/// Remove all of the build dir `dir`, unless a cargo uses it.
fn remove_whole(
    root: &Path,
    dir: &Path,
    idle: &dyn Fn() -> bool,
    done: &mut Trimmed,
) -> Result<(), String> {
    if !idle() {
        return Ok(());
    }
    // Several locks at once cannot deadlock here: this never waits.
    let mut locks = Vec::new();
    for profile in candidates(dir) {
        for path in [LOCK, OLD_LOCK].map(|name| profile.join(name)) {
            if !path.is_file() {
                continue;
            }
            let file = open_lock(&path).map_err(|e| lock_error(&path, e))?;
            match file.try_lock() {
                Ok(()) => locks.push(file),
                Err(TryLockError::WouldBlock) => {
                    done.skipped.push(profile);
                    return Ok(());
                }
                Err(TryLockError::Error(e)) => return Err(lock_error(&path, e)),
            }
        }
    }
    // Again: a build may have started meanwhile.
    if !idle() {
        return Ok(());
    }
    let trash = new_trash(root)?;
    let to = trash.join("whole");
    std::fs::rename(dir, &to).map_err(|e| format!("cannot move {}: {e}", dir.display()))?;
    drop(locks);
    done.removed
        .push((dir.display().to_string(), dir_size(&to)));
    remove_dir(&trash)
}

fn make_dir(path: &Path) -> Result<(), String> {
    std::fs::create_dir_all(path).map_err(|e| format!("cannot create {}: {e}", path.display()))
}

/// A new folder below `TRASH` for one removal: others may run beside it.
fn new_trash(root: &Path) -> Result<PathBuf, String> {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let count = COUNT.fetch_add(1, Ordering::Relaxed);
    let trash = root
        .join(TRASH)
        .join(format!("{}-{count}", std::process::id()));
    make_dir(&trash)?;
    Ok(trash)
}

/// The groups to remove from one profile folder.
fn planned(root: &Path, profile: &Path, cap: u64, in_use: InUse) -> Vec<Group> {
    let Some(keys) = in_use() else {
        return Vec::new();
    };
    let dir = root.join(cargo_share::DIR);
    let groups = scan(&dir);
    let chosen: HashSet<usize> = plan(&groups, dir_size(&dir), cap, &keys)
        .into_iter()
        .collect();
    groups
        .into_iter()
        .enumerate()
        .filter(|(i, g)| chosen.contains(i) && g.profile == profile)
        .map(|(_, g)| g)
        .collect()
}

/// Trim one profile folder, whose lock is `lock`. Returns what was removed,
/// with its size.
fn trim_locked(
    root: &Path,
    profile: &Path,
    cap: u64,
    in_use: InUse,
    lock: File,
) -> Result<Vec<(String, u64)>, String> {
    if !is_current(&lock, &profile.join(LOCK)) {
        return Ok(Vec::new());
    }
    // Again: a build may have started or ended while this waited.
    let groups = planned(root, profile, cap, in_use);
    if groups.is_empty() {
        return Ok(Vec::new());
    }
    let names = records(&root.join(cargo_share::DIR));
    let trash = new_trash(root)?;
    let mut moved: Vec<(String, PathBuf)> = Vec::new();
    for g in &groups {
        let name = match &g.owner {
            Owner::Shared => "shared dependencies".to_string(),
            Owner::Worktree(key) => match names.get(key) {
                Some((path, _)) => path.display().to_string(),
                None => format!("worktree {key}"),
            },
        };
        for path in &g.paths {
            let to = trash.join(moved.len().to_string());
            if std::fs::rename(path, &to).is_err() {
                continue;
            }
            moved.push((name.clone(), to));
            // The package's folder, when this was its last output.
            if let Some(package) = path.parent().filter(|p| !p.ends_with("incremental")) {
                let _ = std::fs::remove_dir(package);
            }
        }
    }
    drop(lock);
    let mut removed: Vec<(String, u64)> = Vec::new();
    for (name, path) in moved {
        let size = dir_size(&path);
        match removed.iter_mut().find(|(n, _)| *n == name) {
            Some((_, sum)) => *sum += size,
            None => removed.push((name, size)),
        }
    }
    remove_dir(&trash)?;
    Ok(removed)
}

/// Trim one profile folder on a thread of its own, as soon as its lock comes
/// free, and log it. Nothing when a thread already waits for that folder.
fn trim_later(
    root: &Path,
    profile: &Path,
    cap: u64,
    in_use: impl Fn() -> Option<HashSet<String>> + Send + 'static,
) {
    static WAITING: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    fn waiting() -> MutexGuard<'static, Vec<PathBuf>> {
        WAITING.lock().unwrap_or_else(|e| e.into_inner())
    }
    struct Waiting(PathBuf);
    impl Drop for Waiting {
        fn drop(&mut self) {
            waiting().retain(|p| *p != self.0);
        }
    }
    let me = {
        let mut waiting = waiting();
        if waiting.iter().any(|p| p == profile) {
            return;
        }
        waiting.push(profile.to_path_buf());
        Waiting(profile.to_path_buf())
    };
    let root = root.to_path_buf();
    std::thread::spawn(move || {
        let profile = &me.0;
        let trimmed = lock(&profile.join(LOCK))
            .and_then(|lock| trim_locked(&root, profile, cap, &in_use, lock));
        log_result(&root, trimmed);
    });
}

/// Trim the shared build dir of the repo `root` to `cap` bytes, with
/// `trim_profile` for each profile folder that has something to remove. The
/// caller holds the lock `cargo-trim`.
fn trim(
    root: &Path,
    cap: u64,
    in_use: InUse,
    trim_profile: &dyn Fn(&Path, &mut Trimmed) -> Result<(), String>,
) -> Result<Trimmed, String> {
    let idle = || in_use().is_some_and(|keys| keys.is_empty());
    let mut done = Trimmed::default();
    // A pass that was killed left it. When a thread still uses a folder there,
    // that is rubbish too, and a rename that fails is done by the next pass.
    let _ = std::fs::remove_dir_all(root.join(TRASH));
    for old in cargo_share::OLD_DIRS.map(|d| root.join(d)) {
        if old.exists() {
            remove_whole(root, &old, &idle, &mut done)?;
        }
    }
    let dir = root.join(cargo_share::DIR);
    if !dir.exists() {
        return Ok(done);
    }

    for profile in profiles(&dir) {
        if !planned(root, &profile, cap, in_use).is_empty() {
            trim_profile(&profile, &mut done)?;
        }
    }

    if old_layout(&dir) && dir_size(&dir) > cap {
        remove_whole(root, &dir, &idle, &mut done)?;
    }

    if let Some(keys) = in_use() {
        let left = scan(&dir);
        for (key, (path, _)) in records(&dir) {
            let owner = Owner::Worktree(key.clone());
            if is_gone(&path) && !keys.contains(&key) && !left.iter().any(|g| g.owner == owner) {
                let _ = std::fs::remove_file(dir.join("worktrees").join(&key));
            }
        }
    }
    Ok(done)
}

/// `trim` that waits at most `wait` for each profile folder.
fn trim_now(root: &Path, cap: u64, wait: Duration, in_use: InUse) -> Result<Trimmed, String> {
    trim(root, cap, in_use, &|profile, done| {
        let Some(lock) = lock_within(&profile.join(LOCK), wait)? else {
            done.skipped.push(profile.to_path_buf());
            return Ok(());
        };
        for (name, size) in trim_locked(root, profile, cap, in_use, lock)? {
            match done.removed.iter_mut().find(|(n, _)| *n == name) {
                Some((_, sum)) => *sum += size,
                None => done.removed.push((name, size)),
            }
        }
        Ok(())
    })
}

/// `trim` that leaves the profile folders to `trim_later`.
fn trim_behind(
    root: &Path,
    cap: u64,
    in_use: impl Fn() -> Option<HashSet<String>> + Clone + Send + 'static,
) -> Result<Trimmed, String> {
    trim(root, cap, &in_use, &|profile, _| {
        trim_later(root, profile, cap, in_use.clone());
        Ok(())
    })
}

/// Write the cargo setup, when the repo has one, before a trim: no cargo then
/// goes to an old folder.
fn update_setup(repo: &Path) -> Result<(), String> {
    if !has_setup(repo) {
        return Ok(());
    }
    cargo_share::write_setup(repo)
        .map_err(|e| format!("cannot write the cargo setup of {}: {e}", repo.display()))
}

fn has_setup(repo: &Path) -> bool {
    repo.join(".orchestra/bin/cargo").is_file()
}

static NEXT: AtomicU64 = AtomicU64::new(0);
static RUNNING: AtomicBool = AtomicBool::new(false);

/// Called by the watcher every 5 s: trims the shared build dir of every repo
/// each `EVERY_SECS`, on a thread of its own, since it reads whole folders.
pub fn tick(now: u64) {
    if now < NEXT.load(Ordering::SeqCst) || RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    NEXT.store(now + EVERY_SECS, Ordering::SeqCst);
    std::thread::spawn(|| {
        struct Done;
        impl Drop for Done {
            fn drop(&mut self) {
                RUNNING.store(false, Ordering::SeqCst);
            }
        }
        let _done = Done;
        if let Err(e) = trim_all() {
            crate::watch::log(&format!("shared cargo folders not trimmed: {e}"));
        }
    });
}

fn trim_all() -> Result<(), String> {
    let Some(_lock) = crate::lead::try_lock("cargo-trim")? else {
        return Ok(());
    };
    let mut repos: Vec<PathBuf> = Vec::new();
    for s in session::load_sessions_with(&HashMap::new()) {
        let of_worktree = worktree::enclosing(Path::new(&s.worktree_path)).map(|(repo, _)| repo);
        repos.extend(s.repo_root.map(PathBuf::from));
        repos.extend(of_worktree);
    }
    repos.sort();
    repos.dedup();
    for repo in repos {
        if !has_setup(&repo) {
            continue;
        }
        let root = repo.clone();
        let trimmed =
            update_setup(&repo).and_then(|()| trim_behind(&repo, CAP, move || in_use(&root)));
        log_result(&repo, trimmed.map(|done| done.removed));
    }
    Ok(())
}

fn log_result(repo: &Path, trimmed: Result<Vec<(String, u64)>, String>) {
    match trimmed {
        Ok(removed) if removed.is_empty() => {}
        Ok(removed) => crate::cleanup::log(&log_line(repo, &removed)),
        Err(e) => crate::watch::log(&format!(
            "shared cargo folder of {} not trimmed: {e}",
            repo.display()
        )),
    }
}

fn log_line(repo: &Path, removed: &[(String, u64)]) -> String {
    let gib = |bytes: u64| format!("{:.1}", bytes as f64 / (1u64 << 30) as f64);
    let items: Vec<String> = removed
        .iter()
        .map(|(name, size)| format!("{name} {}", gib(*size)))
        .collect();
    format!(
        "trimmed {}: {} GiB ({})",
        repo.join(cargo_share::DIR).display(),
        gib(removed.iter().map(|(_, size)| size).sum()),
        items.join(", ")
    )
}

/// `orchestra cargo-trim [--repo DIR] [--cap MIB]`
pub fn run_cli(args: &[String]) -> Result<(), String> {
    let mut repo: Option<PathBuf> = None;
    let mut cap = CAP;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value\n{USAGE}"));
        match arg.as_str() {
            "--repo" => repo = Some(value()?.into()),
            "--cap" => {
                let mib: u64 = value()?
                    .parse()
                    .map_err(|_| format!("--cap needs a whole number of MiB\n{USAGE}"))?;
                cap = mib.saturating_mul(1 << 20);
            }
            "--help" | "-h" => {
                println!("{USAGE}");
                return Ok(());
            }
            _ => return Err(format!("unknown argument {arg}\n{USAGE}")),
        }
    }
    let repo = match repo {
        Some(repo) => repo,
        None => {
            let cwd = std::env::current_dir().map_err(|e| format!("no current folder: {e}"))?;
            worktree::enclosing(&cwd).map_or(cwd, |(repo, _)| repo)
        }
    };
    let _lock = crate::lead::lock("cargo-trim")?;
    update_setup(&repo)?;
    let Trimmed { removed, skipped } = trim_now(&repo, cap, WAIT, &|| in_use(&repo))?;
    for profile in &skipped {
        println!("skipped {}: a cargo is compiling", profile.display());
    }
    if removed.is_empty() && skipped.is_empty() {
        println!("nothing to remove");
    }
    for (name, size) in removed {
        println!("removed {name} ({} MiB)", size >> 20);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    const SIZE: usize = 1000;

    /// A repo with a shared build dir that has one profile folder.
    struct Fixture {
        tmp: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let f = Fixture {
                tmp: tempfile::tempdir().unwrap(),
            };
            std::fs::create_dir_all(f.debug()).unwrap();
            std::fs::write(f.debug().join(LOCK), "").unwrap();
            f
        }
        fn root(&self) -> &Path {
            self.tmp.path()
        }
        fn dir(&self) -> PathBuf {
            self.root().join(cargo_share::DIR)
        }
        fn debug(&self) -> PathBuf {
            self.dir().join("debug")
        }
        fn record(&self, key: &str) -> PathBuf {
            self.dir().join("worktrees").join(key)
        }
        fn unit(&self, name: &str) -> PathBuf {
            self.debug().join("build").join(name).join("0123abcd")
        }
        fn incremental(&self, key: &str) -> PathBuf {
            self.debug().join("incremental").join(key)
        }
        /// A dependency's output.
        fn shared(&self, name: &str) -> PathBuf {
            let unit = self.unit(name);
            std::fs::create_dir_all(unit.join("out")).unwrap();
            std::fs::write(unit.join("out/lib"), [0; SIZE]).unwrap();
            unit
        }
        /// The outputs of the worktree `key`, last used `age` seconds ago;
        /// its folder exists unless `gone`.
        fn worktree(&self, key: &str, age: u64, gone: bool) -> PathBuf {
            let unit = self.shared(&format!("app-{key}"));
            std::fs::write(unit.join("worktree-key"), format!("{key}\n")).unwrap();
            std::fs::create_dir_all(self.incremental(key)).unwrap();
            std::fs::write(self.incremental(key).join("dep-graph"), [0; SIZE]).unwrap();
            let path = self.root().join(".orchestra/worktrees").join(key);
            if !gone {
                std::fs::create_dir_all(&path).unwrap();
            }
            let record = self.record(key);
            std::fs::create_dir_all(record.parent().unwrap()).unwrap();
            std::fs::write(&record, format!("{}\n", path.display())).unwrap();
            let used = SystemTime::now() - Duration::from_secs(age);
            std::fs::File::options()
                .write(true)
                .open(&record)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(used))
                .unwrap();
            unit
        }
        fn trim(&self, cap: u64, keys: &[&str]) -> Vec<(String, u64)> {
            run(self.root(), cap, &|| Some(set(keys)))
        }
    }

    /// `trim` that must find no lock taken.
    fn run(
        root: &Path,
        cap: u64,
        in_use: &dyn Fn() -> Option<HashSet<String>>,
    ) -> Vec<(String, u64)> {
        let done = trim_now(root, cap, WAIT, in_use).unwrap();
        assert_eq!(done.skipped, [] as [PathBuf; 0]);
        done.removed
    }

    fn set(keys: &[&str]) -> HashSet<String> {
        keys.iter().map(|k| k.to_string()).collect()
    }

    #[test]
    fn gone_worktrees_go_whatever_the_size() {
        let f = Fixture::new();
        let (kept, gone, dep) = (
            f.worktree("1", 0, false),
            f.worktree("2", 0, true),
            f.shared("dep"),
        );
        assert_eq!(f.trim(u64::MAX, &["2"]), [], "a cargo of it still runs");
        assert!(gone.exists() && f.record("2").exists());
        let removed = f.trim(u64::MAX, &[]);
        assert_eq!(removed.len(), 1);
        assert!(removed[0].0.ends_with("worktrees/2"), "{removed:?}");
        assert!(removed[0].1 >= 2 * SIZE as u64, "{removed:?}");
        assert!(!gone.exists() && !f.incremental("2").exists() && !f.record("2").exists());
        assert!(kept.exists() && f.incremental("1").exists() && f.record("1").exists());
        assert!(dep.exists());
        assert_eq!(dir_size(&f.root().join(TRASH)), 0);
    }

    #[test]
    fn over_the_cap_the_longest_unused_goes_first() {
        let f = Fixture::new();
        let units = [("1", 20), ("2", 30), ("3", 10)].map(|(k, age)| f.worktree(k, age, false));
        let total = dir_size(&f.dir());
        assert_eq!(f.trim(total, &[]), []);
        assert_eq!(f.trim(total - 1, &[]).len(), 1);
        assert_eq!(units.map(|u| u.exists()), [true, false, true]);
        assert!(!f.incremental("2").exists());
        assert!(f.record("2").exists(), "its worktree exists");
    }

    #[test]
    fn in_use_is_kept() {
        let f = Fixture::new();
        let (used, other, dep) = (
            f.worktree("1", 20, false),
            f.worktree("2", 10, false),
            f.shared("dep"),
        );
        assert_eq!(f.trim(0, &["1"]).len(), 1);
        assert!(used.exists() && f.incremental("1").exists() && dep.exists());
        assert!(!other.exists() && !f.incremental("2").exists());
        let removed = f.trim(0, &[]);
        assert_eq!(removed.len(), 2, "{removed:?}");
        assert_eq!(removed[1].0, "shared dependencies");
        assert!(!used.exists() && !f.incremental("1").exists());
        assert!(!dep.parent().unwrap().exists());
    }

    #[test]
    fn an_unreadable_process_list_removes_nothing() {
        let f = Fixture::new();
        let (gone, dep) = (f.worktree("1", 0, true), f.shared("dep"));
        let old = f.root().join(cargo_share::OLD_DIRS[0]);
        std::fs::create_dir_all(&old).unwrap();
        assert_eq!(run(f.root(), 0, &|| None), []);
        assert!(gone.exists() && dep.exists() && old.exists() && f.record("1").exists());
    }

    /// Hold cargo's lock, start a trim, run `meanwhile`, free the lock.
    fn trim_behind_a_lock(
        f: &Fixture,
        in_use: &(dyn Fn() -> Option<HashSet<String>> + Sync),
        meanwhile: impl FnOnce(),
    ) {
        let lock = std::fs::File::open(f.debug().join(LOCK)).unwrap();
        lock.lock().unwrap();
        std::thread::scope(|s| {
            let trimming = s.spawn(|| run(f.root(), 0, in_use));
            std::thread::sleep(Duration::from_millis(300));
            assert!(!trimming.is_finished());
            meanwhile();
            drop(lock);
            trimming.join().unwrap();
        });
    }

    #[test]
    fn waits_for_cargos_lock() {
        let f = Fixture::new();
        let unit = f.worktree("1", 0, false);
        trim_behind_a_lock(&f, &|| Some(set(&[])), || assert!(unit.exists()));
        assert!(!unit.exists());
    }

    #[test]
    fn use_is_read_again_under_the_lock() {
        let f = Fixture::new();
        let unit = f.worktree("1", 0, false);
        let keys = Mutex::new(set(&[]));
        trim_behind_a_lock(&f, &|| Some(keys.lock().unwrap().clone()), || {
            *keys.lock().unwrap() = set(&["1"])
        });
        assert!(unit.exists() && f.incremental("1").exists());
    }

    #[test]
    fn old_folders_go_when_no_cargo_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let old = cargo_share::OLD_DIRS.map(|d| tmp.path().join(d));
        for dir in &old {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("out"), [0; SIZE]).unwrap();
        }
        assert_eq!(run(tmp.path(), CAP, &|| Some(set(&["1"]))), []);
        assert!(old.iter().all(|d| d.exists()));
        let want = old.clone().map(|d| (d.display().to_string(), dir_size(&d)));
        assert_eq!(run(tmp.path(), CAP, &|| Some(set(&[]))), want);
        assert!(!old.iter().any(|d| d.exists()));
    }

    #[test]
    fn a_held_lock_keeps_an_old_folder() {
        for name in [LOCK, OLD_LOCK] {
            let tmp = tempfile::tempdir().unwrap();
            let old = tmp.path().join(cargo_share::OLD_DIRS[0]);
            let profile = old.join("x86_64-unknown-linux-gnu/debug");
            std::fs::create_dir_all(&profile).unwrap();
            let lock = File::create(profile.join(name)).unwrap();
            lock.lock().unwrap();
            let done = trim_now(tmp.path(), CAP, WAIT, &|| Some(set(&[]))).unwrap();
            assert_eq!(done.skipped, [profile], "{name}");
            assert!(done.removed.is_empty() && old.exists(), "{name}");
            drop(lock);
            assert_eq!(run(tmp.path(), CAP, &|| Some(set(&[]))).len(), 1, "{name}");
            assert!(!old.exists(), "{name}");
        }
    }

    #[test]
    fn a_compile_does_not_stop_the_trim_of_other_folders() {
        let f = Fixture::new();
        let unit = f.worktree("1", 0, false);
        let release = f.dir().join("release");
        let output = release.join("build/dep/0123abcd/out");
        std::fs::create_dir_all(&output).unwrap();
        std::fs::write(output.join("lib"), [0; SIZE]).unwrap();
        std::fs::write(release.join(LOCK), "").unwrap();
        let lock = File::open(f.debug().join(LOCK)).unwrap();
        lock.lock().unwrap();
        let short = Duration::from_millis(100);
        let done = trim_now(f.root(), 0, short, &|| Some(set(&[]))).unwrap();
        assert_eq!(done.skipped, [f.debug()]);
        assert!(unit.exists() && !output.exists());
    }

    fn poll(mut ready: impl FnMut() -> bool) -> bool {
        (0..500).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            ready()
        })
    }

    /// Two timer passes while a cargo compiles start one thread; it trims when
    /// the lock comes free, without another pass.
    #[test]
    fn the_timer_trims_once_the_lock_comes_free() {
        let f = Fixture::new();
        let unit = f.worktree("1", 0, true);
        let lock = File::open(f.debug().join(LOCK)).unwrap();
        lock.lock().unwrap();
        // Who asks what is in use: the passes, and later each thread once.
        let asked = Arc::new(AtomicU64::new(0));
        let in_use = {
            let asked = asked.clone();
            move || {
                asked.fetch_add(1, Ordering::SeqCst);
                Some(set(&[]))
            }
        };
        for _ in 0..2 {
            let done = trim_behind(f.root(), CAP, in_use.clone()).unwrap();
            assert_eq!(done, Trimmed::default());
        }
        std::thread::sleep(Duration::from_millis(300));
        assert!(unit.exists());
        let by_passes = asked.load(Ordering::SeqCst);
        drop(lock);
        assert!(poll(|| !unit.exists() && !f.incremental("1").exists()));
        // A second thread would take the lock next.
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(asked.load(Ordering::SeqCst) - by_passes, 1);
        // The thread is done, so the next pass starts a new one.
        let unit = f.worktree("2", 0, true);
        trim_behind(f.root(), CAP, in_use).unwrap();
        assert!(poll(|| !unit.exists()));
    }

    #[test]
    fn a_lock_of_a_replaced_folder_does_not_count() {
        let f = Fixture::new();
        let unit = f.worktree("1", 0, true);
        let stale = lock(&f.debug().join(LOCK)).unwrap();
        std::fs::remove_file(f.debug().join(LOCK)).unwrap();
        std::fs::write(f.debug().join(LOCK), "").unwrap();
        let removed = trim_locked(f.root(), &f.debug(), 0, &|| Some(set(&[])), stale);
        assert_eq!(removed.unwrap(), []);
        assert!(unit.exists());
    }

    #[test]
    fn old_layout_goes_whole() {
        let f = Fixture::new();
        std::fs::create_dir_all(f.debug().join(".fingerprint")).unwrap();
        f.shared("dep");
        let size = dir_size(&f.dir());
        assert_eq!(f.trim(size, &[]), []);
        assert_eq!(f.trim(0, &["1"]), []);
        assert!(f.dir().exists());
        assert_eq!(f.trim(0, &[]), [(f.dir().display().to_string(), size)]);
        assert!(!f.dir().exists());
    }

    /// A shell started from a file called `name`, with cargo's variables for a
    /// worktree of `root`. It ends when its input is closed.
    #[cfg(target_os = "linux")]
    fn start_as(root: &Path, name: &str) -> std::process::Child {
        let program = root.join(name);
        std::os::unix::fs::symlink("/bin/sh", &program).unwrap();
        std::process::Command::new(program)
            .args(["-c", "echo; read -r x; :"])
            .env(
                "ORCHESTRA_CARGO_WORKSPACE",
                root.join(".orchestra/worktrees/a"),
            )
            .env("CARGO_PROFILE_DEV_CODEGEN_UNITS", "1234567890")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn in_use_reads_the_environment_of_cargos_only() {
        use std::io::Read;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        for (name, want) in [
            ("cargo", set(&["1234567890"])),
            ("cargo-nextest", set(&["1234567890"])),
            ("daemon", set(&[])),
        ] {
            assert_eq!(in_use(&root), Some(set(&[])));
            let mut child = start_as(&root, name);
            // Its first output: it runs under its own name now.
            let out = child.stdout.as_mut().unwrap();
            out.read_exact(&mut [0]).unwrap();
            let found = in_use(&root);
            child.kill().unwrap();
            child.wait().unwrap();
            assert_eq!(found, Some(want), "{name}");
        }
    }
}
