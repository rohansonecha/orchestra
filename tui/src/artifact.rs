// artifact.rs — Pages and small apps that agents publish, each on its own
// Sailbox (docs/web-gui.md, skills/artifacts.md).
//
//   ~/.orchestra/artifacts/<id>/files   the published files, kept so the
//                                       artifact can be started again
//   artifacts table                     one row each, written before the Sailbox
//   artifact_gate.py                    the web server on the Sailbox: it lets
//                                       in only requests with the row's secret
//
// Nothing may leak: `orchestra watch` ends an artifact when its task is done or
// gone (`tick`), and compares Sail's list of our Sailboxes with the table.
// Whoever publishes or starts an artifact holds its lock, so a row that says
// "publishing" with a free lock was left by a process that died.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::db::Db;
use crate::lead;
use crate::paths;
use crate::repo;
use crate::sailbox::{self, BoxInfo, NewBox, Sail, SailError};
use crate::session::{self, unix_now, Session};
use crate::spawn;
use crate::watch::log;
use crate::web::Resp;

const GATE: &str = include_str!("artifact_gate.py");
const APP: &str = "orchestra-artifacts";
/// Where an artifact lives on its Sailbox, and the port of its gate.
const DIR: &str = "/srv/artifact";
const PORT: u16 = 8080;
/// Sail ends a Sailbox nobody visited for this long; `open` starts a new one.
const IDLE_SECS: u32 = 14 * 24 * 3600;

const MAX_BYTES: u64 = 25 * 1024 * 1024;
const MAX_FILES: usize = 2000;

const PUBLISHING: &str = "publishing";
const LIVE: &str = "live";
const ERROR: &str = "error";
const ENDED: &str = "ended";

/// A row of the artifacts table.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Artifact {
    pub id: String,
    pub title: String,
    /// The session that published it.
    pub session_id: String,
    pub task_id: Option<String>,
    /// Published by a project orchestrator.
    pub is_lead: bool,
    /// The start command; empty for a page.
    pub app: String,
    pub secret: String,
    /// publishing, live, error or ended.
    pub status: String,
    pub error: String,
    pub version: u32,
    /// Its Sailbox; empty when there is none to end.
    pub box_id: String,
    /// The Sailbox's address, without the secret.
    pub url: String,
    pub created_at: u64,
    pub updated_at: u64,
    /// When the last publishing began.
    pub started_at: u64,
}

impl Artifact {
    fn ended(&self) -> bool {
        self.status == ENDED
    }

    fn address(&self) -> String {
        format!("{}/~{}/", self.url, self.secret)
    }
}

// ---- for the web GUI ----

/// The artifacts that have not ended, as docs/web-gui.md's `Artifact`.
pub fn list(db: &Db) -> Vec<Value> {
    db.artifacts()
        .unwrap_or_default()
        .iter()
        .filter(|a| !a.ended())
        .map(|a| describe(db, a))
        .collect()
}

fn describe(db: &Db, a: &Artifact) -> Value {
    let project = match &a.task_id {
        Some(t) => db.task(t).map(|t| t.project),
        None => db.lead_of_session(&a.session_id),
    };
    json!({
        "id": a.id,
        "title": a.title,
        "kind": if a.app.is_empty() { "page" } else { "app" },
        "task_id": a.task_id,
        "chat_id": a.session_id,
        "project": project.unwrap_or_else(|| "default".into()),
        "status": a.status,
        "error": Some(&a.error).filter(|e| !e.is_empty()),
        "version": a.version,
        "created_at": a.created_at,
        "updated_at": a.updated_at,
    })
}

const HAS_ENDED: &str = "this artifact has ended";
/// How long `open` waits for a sleeping Sailbox to answer, and then for a new
/// one to start.
const WAKE_SECS: u64 = 10;
const START_SECS: u64 = 10;

/// `{url, status}` of an artifact, its Sailbox started again if it ended.
/// While that takes longer than some seconds: status "publishing", url null.
pub fn open(db: &Db, id: &str) -> Result<Value, String> {
    let opened = |a: &Artifact| Ok(json!({"url": a.address(), "status": LIVE}));
    let publishing = Ok(json!({"url": null, "status": PUBLISHING}));
    let a = row(db, id)?;
    if a.status != PUBLISHING {
        let up = Some(&a).filter(|a| !a.url.is_empty());
        if let Some(gate) = up.and_then(|a| health(a, WAKE_SECS)) {
            if a.status == ERROR {
                if gate["app"]["state"] == "stopped" {
                    return Err(a.error);
                }
                // It was only Sail that did not answer.
                let _ = db.artifact_live(id, &a.url, unix_now());
            }
            return opened(&a);
        }
        // Its files on a new Sailbox, or its gate started again. Whoever has
        // the lock is doing that already.
        let Some(lock) = lead::try_lock(&lock_name(id))? else {
            return publishing;
        };
        let _ = db.artifact_restart(id, unix_now());
        let id = id.to_string();
        std::thread::spawn(move || {
            let _lock = lock;
            let db = match Db::open_default() {
                Ok(db) => db,
                Err(e) => return log(&format!("artifact {id}: not started: {e}")),
            };
            if let Err(Failure::Unreachable(e)) = start(&db, &id) {
                let _ = db.artifact_failed(&id, &e, unix_now());
            }
        });
    }
    let until = Instant::now() + Duration::from_secs(START_SECS);
    loop {
        let a = row(db, id)?;
        match a.status.as_str() {
            LIVE => return opened(&a),
            ERROR => return Err(a.error),
            _ if Instant::now() >= until => return publishing,
            _ => std::thread::sleep(Duration::from_millis(200)),
        }
    }
}

/// End the artifact. `orchestra watch` ends its Sailbox some seconds later.
pub fn delete(db: &Db, id: &str) -> Result<(), String> {
    row(db, id)?;
    end(db, id, "deleted").map_err(|e| format!("could not delete it: {e}"))
}

/// `GET /a/<id>`: on to the artifact, or a page that says why not.
pub fn page(id: &str) -> Resp {
    match Db::open_default().and_then(|db| open(&db, id)) {
        Ok(v) => match v["url"].as_str() {
            Some(url) => Resp::redirect(url).with("Referrer-Policy", "no-referrer"),
            None => note(200, "Starting…", "This takes a few seconds.", true),
        },
        Err(e) if e == HAS_ENDED => note(
            410,
            "This artifact has ended",
            "Artifacts end when their task is done or deleted. Ask the agent to publish it again if you need it.",
            false,
        ),
        Err(e) => note(502, "This artifact did not start", &e, false),
    }
}

fn note(status: u16, title: &str, text: &str, again: bool) -> Resp {
    let escaped = text
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let refresh = if again {
        "<meta http-equiv=\"refresh\" content=\"1\">"
    } else {
        ""
    };
    let html = format!(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\">{refresh}\
         <meta name=\"viewport\" content=\"width=device-width\">\
         <meta name=\"color-scheme\" content=\"light dark\"><title>{title}</title>\
         <style>body{{font:16px/1.5 system-ui,sans-serif;max-width:30rem;margin:20vh auto;\
         padding:0 1.25rem}}h1{{font-size:1.25rem}}p{{white-space:pre-wrap;overflow-wrap:anywhere}}\
         </style><h1>{title}</h1><p>{escaped}</p></html>"
    );
    Resp::new(status, "text/html; charset=utf-8", html)
}

/// The row of an artifact that has not ended.
fn row(db: &Db, id: &str) -> Result<Artifact, String> {
    db.artifact(id)
        .map_err(|e| format!("cannot read the database: {e}"))?
        .filter(|a| !a.ended())
        .ok_or_else(|| HAS_ENDED.into())
}

/// End what task `task_id` published. The watcher finds it too, some seconds
/// later; this is so that the GUI shows it at once.
pub fn end_of_task(db: &Db, task_id: &str, why: &str) {
    end_where(db, why, |a| a.task_id.as_deref() == Some(task_id));
}

/// End what a session in no task published; a task's artifacts outlive the
/// worker that made them.
pub fn end_of_session(db: &Db, session_id: &str, why: &str) {
    end_where(db, why, |a| {
        a.task_id.is_none() && a.session_id == session_id
    });
}

fn end_where(db: &Db, why: &str, over: impl Fn(&Artifact) -> bool) {
    for a in db.artifacts().unwrap_or_default() {
        if !a.ended() && over(&a) {
            if let Err(e) = end(db, &a.id, why) {
                log(&format!("artifact {} not ended: {e}", a.id));
            }
        }
    }
}

fn end(db: &Db, id: &str, why: &str) -> rusqlite::Result<()> {
    if db.artifact_end(id, unix_now())? {
        log(&format!("artifact {id} ended: {why}"));
    }
    // A unit test runs with the real HOME.
    if !cfg!(test) {
        let _ = std::fs::remove_dir_all(dir(id));
    }
    Ok(())
}

// ---- starting one on Sail ----

fn dir(id: &str) -> PathBuf {
    paths::artifacts_dir().join(id)
}

fn lock_name(id: &str) -> String {
    format!("artifact-{id}")
}

/// What the names of this machine's Sailboxes start with.
fn prefix() -> Result<String, String> {
    let own = own_box()?;
    Ok(format!(
        "{}-artifact-",
        machine_id(&paths::state_dir(), &own)?
    ))
}

/// Where Sail writes a box's own id.
const IDENTITY: &[&str] = &[
    "/run/sailbox/identity.env",
    "/run/sailbox/identity-public.env",
];

/// The Sailbox this runs on; empty when it is none. Read each time: a copy of
/// this box goes on with this process and its environment, where SAILBOX_ID is
/// still the original's.
fn own_box() -> Result<String, String> {
    let env = std::env::var("SAILBOX_ID").unwrap_or_default();
    let test = std::env::var("ORCHESTRA_SAIL_IDENTITY").ok();
    match test.filter(|_| crate::tmux::test_mode()) {
        Some(file) => own_box_in(&[&file], &env),
        None => own_box_in(IDENTITY, &env),
    }
}

/// `env` counts only when no file is there. A file that does not tell is an
/// error: with a wrong id the original's artifacts could be ended.
fn own_box_in(files: &[&str], env: &str) -> Result<String, String> {
    let mut there = false;
    for f in files {
        match std::fs::read_to_string(f) {
            Ok(text) => {
                there = true;
                let id = repo::env_file_entries(&text)
                    .into_iter()
                    .find(|(k, _)| k == "SAILBOX_ID");
                if let Some((_, id)) = id {
                    return Ok(id);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => there = true,
        }
    }
    if there {
        return Err(format!("cannot read this Sailbox's id in {}", files[0]));
    }
    Ok(env.to_string())
}

/// An id for this ~/.orchestra, kept in a file: `<id> <Sailbox or -> <path>`.
/// `own_box`: the Sailbox this runs on, if known. A copy of the Sailbox or of
/// the folder gets an id of its own, or the two would end each other's
/// artifacts. After a move, the old Sailboxes are left to Sail's idle end.
fn machine_id(state_dir: &Path, own_box: &str) -> Result<String, String> {
    let path = state_dir.join("machine-id");
    let failed = |e: std::io::Error| format!("cannot write {}: {e}", path.display());
    let here = std::fs::canonicalize(state_dir).map_err(failed)?;
    let here = here.to_string_lossy();
    let read = || std::fs::read_to_string(&path).unwrap_or_default();
    let write = |id: &str| {
        let new = state_dir.join(format!("machine-id.{}", random_hex(8)));
        let own = if own_box.is_empty() { "-" } else { own_box };
        std::fs::write(&new, format!("{id} {own} {here}\n")).map_err(failed)?;
        std::fs::rename(&new, &path).map_err(failed)
    };
    let kept = read();
    // The path comes last: it may hold spaces.
    let mut parts = kept.trim_end_matches('\n').splitn(3, ' ');
    let mut part = || parts.next().filter(|p| !p.is_empty() && *p != "-");
    if let Some(id) = part() {
        let (made_on, made_in) = (part(), part());
        let same_box = own_box.is_empty() || made_on.is_none_or(|b| b == own_box);
        if same_box && made_in.is_none_or(|p| p == here) {
            // Note what was not known, so that a later copy differs.
            if made_in.is_none() || (made_on.is_none() && !own_box.is_empty()) {
                write(id)?;
            }
            return Ok(id.to_string());
        }
    }
    write(&random_hex(8))?;
    // Another process may have made one at the same moment: the file decides.
    let kept = read();
    kept.split(' ')
        .next()
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("cannot read {}", path.display()))
}

/// `n` random hex digits. A v4 UUID has 122 random bits; the fixed digits are
/// left out.
fn random_hex(n: usize) -> String {
    let mut out = String::new();
    while out.len() < n {
        let u = uuid::Uuid::new_v4().simple().to_string();
        out.extend(
            u.char_indices()
                .filter(|(i, _)| *i != 12 && *i != 16)
                .map(|(_, c)| c),
        );
    }
    out.truncate(n);
    out
}

/// Put the kept files of artifact `id` on its Sailbox, made if there is none,
/// and wait until they are served. The caller holds the artifact's lock. The
/// row says how it went, unless Sail did not answer: then it stays
/// "publishing" and `orchestra watch` tries again.
fn start(db: &Db, id: &str) -> Result<(), Failure> {
    let result = start_on_sail(db, id);
    match &result {
        Err(Failure::Unreachable(_)) | Ok(()) => {}
        Err(Failure::Other(e)) => {
            log(&format!("artifact {id} did not start: {e}"));
            let _ = db.artifact_failed(id, e, unix_now());
        }
    }
    result
}

#[derive(Debug)]
enum Failure {
    /// Sail did not answer; trying again may help.
    Unreachable(String),
    Other(String),
}

impl Failure {
    fn text(&self) -> &str {
        match self {
            Failure::Unreachable(s) | Failure::Other(s) => s,
        }
    }
}

impl From<SailError> for Failure {
    fn from(e: SailError) -> Self {
        if e.unreachable() {
            Failure::Unreachable(e.text)
        } else {
            Failure::Other(e.text)
        }
    }
}

impl From<String> for Failure {
    fn from(e: String) -> Self {
        Failure::Other(e)
    }
}

impl From<rusqlite::Error> for Failure {
    fn from(e: rusqlite::Error) -> Self {
        Failure::Other(format!("database: {e}"))
    }
}

fn start_on_sail(db: &Db, id: &str) -> Result<(), Failure> {
    let a = row(db, id)?;
    let sail = Sail::open()?;
    let name = format!("{}{id}", prefix()?);
    let mut new = NewBox::new(&sail.app_id(APP)?, &name, &name);
    new.terminate_after_idle = Some(IDLE_SECS);
    new.http_ports = vec![PORT];
    // The external id makes this return the artifact's Sailbox if it lives.
    let info = sail.create(&new, &uuid::Uuid::new_v4().to_string())?;
    if !db.artifact_set_box(id, &info.id)? {
        sail.terminate(&info.id)?;
        return Err(Failure::Other(HAS_ENDED.into()));
    }
    if matches!(info.status.as_str(), "paused" | "pausing") {
        sail.resume(&info.id)?;
    }
    let bundle = bundle(&a)?;
    let sent = sail.put_file(&info.id, &bundle, &format!("{DIR}/bundle.tgz"), 0o600);
    let _ = std::fs::remove_file(&bundle);
    sent?;
    sail.sh(&info.id, &deploy_script(), 60)?;
    let mut a = a;
    a.url = sail.address(&info.id, PORT, 60)?;
    let served = wait_until_served(&a);
    if let Err(why) = served {
        // What the app said last is what its agent needs.
        let said = app_log(&sail, &info.id, 1500).unwrap_or_default();
        return Err(Failure::Other(format!("{why}\n{said}").trim().to_string()));
    }
    if !db.artifact_live(id, &a.url, unix_now())? {
        // Deleted meanwhile: the watcher ends the recorded Sailbox.
        return Err(Failure::Other(HAS_ENDED.into()));
    }
    log(&format!(
        "artifact {id} version {} is live on {}",
        a.version, info.id
    ));
    Ok(())
}

/// The gate, its configuration and the files in one archive.
fn bundle(a: &Artifact) -> Result<PathBuf, String> {
    let dir = dir(&a.id);
    let failed = |e: std::io::Error| format!("cannot write in {}: {e}", dir.display());
    let app = Some(&a.app).filter(|c| !c.is_empty());
    let config = json!({"secret": a.secret, "version": a.version, "app": app});
    write_private(&dir.join("gate.py"), GATE.as_bytes()).map_err(failed)?;
    write_private(&dir.join("config.json"), config.to_string().as_bytes()).map_err(failed)?;
    let archive = dir.join("bundle.tgz");
    write_private(&archive, b"").map_err(failed)?;
    let out = std::process::Command::new("tar")
        .args(["--owner=0", "--group=0", "--numeric-owner", "-czf"])
        .arg(&archive)
        .arg("-C")
        .arg(&dir)
        .args(["gate.py", "config.json", "files"])
        .output()
        .map_err(|e| format!("cannot run tar: {e}"))?;
    let _ = std::fs::remove_file(dir.join("config.json"));
    if !out.status.success() {
        let said = String::from_utf8_lossy(&out.stderr);
        return Err(format!("tar failed: {}", said.trim()));
    }
    Ok(archive)
}

/// Write a file only this user can read.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let _ = std::fs::remove_file(path);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?
        .write_all(bytes)
}

/// Run on the Sailbox: replace what is there by the uploaded bundle. The app
/// runs as `nobody` and keeps what it wrote to data/. tests/artifacts.sh runs
/// this script with another folder, port and user (`-`: whoever runs it).
fn deploy_script() -> String {
    format!(
        r#"set -e
dir={DIR} port={PORT} user=nobody
cd $dir
rm -rf new && mkdir new && tar -xzf bundle.tgz -C new && rm bundle.tgz
if [ -f gate.pid ]; then
    pid=$(cat gate.pid)
    kill $pid 2>/dev/null || true
    for i in $(seq 50); do kill -0 $pid 2>/dev/null || break; sleep 0.1; done
    kill -9 $pid 2>/dev/null || true
    [ $user = - ] || pkill -9 -u $user || true
fi
rm -rf files gate.pid app.log app.log.old
mv new/* . && rmdir new
mkdir -p data
chmod -R u+rwX,go+rX files
[ $user = - ] || chown -R $user files data
setsid python3 gate.py $port $user >gate.log 2>&1 </dev/null &
for i in $(seq 100); do [ -s gate.pid ] && exit 0; sleep 0.1; done
cat gate.log >&2
echo "the gate did not start" >&2
exit 1
"#
    )
}

/// What the gate says about itself, when it serves the row's version.
fn health(a: &Artifact, secs: u64) -> Option<Value> {
    let text = sailbox::fetch(&format!("{}.orchestra/health", a.address()), secs)?;
    let v: Value = serde_json::from_str(&text).ok()?;
    (v["version"] == a.version).then_some(v)
}

/// How long an app may take until it listens on $PORT.
const APP_SECS: u64 = 60;

fn wait_until_served(a: &Artifact) -> Result<(), String> {
    let until = Instant::now() + Duration::from_secs(APP_SECS);
    let mut answered = false;
    while Instant::now() < until {
        if let Some(v) = health(a, 10) {
            answered = true;
            match v["app"]["state"].as_str() {
                None | Some("running") => return Ok(()),
                Some("stopped") => {
                    return Err(format!(
                        "the app ended with code {}. Its log:",
                        v["app"]["exit"]
                    ))
                }
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    Err(if answered {
        format!("the app did not listen on 127.0.0.1:$PORT within {APP_SECS} s. Its log:")
    } else {
        "the Sailbox did not answer at its address".into()
    })
}

/// The last `bytes` of the app's log.
fn app_log(sail: &Sail, box_id: &str, bytes: u32) -> sailbox::Result<String> {
    let script = format!("cat {DIR}/app.log.old {DIR}/app.log 2>/dev/null | tail -c {bytes}");
    sail.sh(box_id, &script, 30)
}

// ---- which files ----

/// Folders and files left out without a word.
const SKIPPED: &[&str] = &[".git", ".DS_Store", "__pycache__", ".gitignore"];

/// Names that hold credentials.
fn is_secret_name(name: &str) -> bool {
    let n = name.to_lowercase();
    let example = ["example", "sample", "template"]
        .iter()
        .any(|e| n.ends_with(e));
    let env = n == ".env" || n.starts_with(".env.") || n.ends_with(".env");
    (env && !example)
        || [
            "id_rsa",
            "id_dsa",
            "id_ecdsa",
            "id_ed25519",
            ".netrc",
            ".npmrc",
            ".pypirc",
            ".git-credentials",
            ".ssh",
            ".aws",
            ".gnupg",
            ".kube",
            ".orchestra",
            "web-token",
            "credentials",
            "credentials.json",
            ".credentials.json",
            "auth.json",
            "hosts.yml",
            ".claude",
            ".codex",
            ".config",
            ".docker",
            "service-account.json",
        ]
        .contains(&n.as_str())
        || [".pem", ".key", ".p12", ".pfx", ".keystore", ".jks"]
            .iter()
            .any(|e| n.ends_with(e))
}

/// Credentials of this machine that no published file may hold: where each is
/// from (the only part an error may name) and its value.
fn machine_secrets() -> Vec<(String, String)> {
    let read = |p: &Path| std::fs::read_to_string(p).unwrap_or_default();
    let gh = std::env::var_os("GH_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(std::env::var_os("XDG_CONFIG_HOME")?).join("gh")))
        .unwrap_or_else(|| paths::home().join(".config/gh"));
    let mut all = known_secrets(&read(&paths::env_file()));
    all.extend(long_enough(
        "~/.orchestra/web-token",
        vec![read(&paths::state_dir().join("web-token"))],
    ));
    let claude = read(&paths::home().join(".claude/.credentials.json"));
    all.extend(long_enough("Claude Code's sign-in", json_tokens(&claude)));
    let codex = read(&paths::codex_dir().join("auth.json"));
    all.extend(long_enough("Codex's sign-in", json_tokens(&codex)));
    let gh = read(&gh.join("hosts.yml"));
    all.extend(long_enough("gh's sign-in", yaml_tokens(&gh)));
    all
}

/// Shorter values could be ordinary words.
const SECRET_LEN: usize = 12;

fn long_enough(name: &str, values: Vec<String>) -> Vec<(String, String)> {
    values
        .iter()
        .map(|v| v.trim())
        .filter(|v| v.len() >= SECRET_LEN)
        .map(|v| (name.to_string(), v.to_string()))
        .collect()
}

/// Whether a field called `key` holds a credential.
fn is_token_field(key: &str) -> bool {
    let k = key.to_lowercase();
    ["token", "secret", "key", "password"]
        .iter()
        .any(|e| k.ends_with(e))
}

/// The credentials anywhere in a JSON file, such as `accessToken`.
fn json_tokens(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut left = vec![serde_json::from_str::<Value>(text).unwrap_or_default()];
    while let Some(v) = left.pop() {
        match v {
            Value::Array(items) => left.extend(items),
            Value::Object(fields) => {
                for (k, v) in fields {
                    match v {
                        Value::String(s) if is_token_field(&k) => found.push(s),
                        v => left.push(v),
                    }
                }
            }
            _ => {}
        }
    }
    found
}

/// The credentials in gh's hosts.yml: lines like `oauth_token: gho_…`.
fn yaml_tokens(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| l.split_once(':'))
        .filter(|(k, _)| is_token_field(k.trim()))
        .map(|(_, v)| v.trim().trim_matches(['"', '\'']).to_string())
        .collect()
}

/// The credentials of ~/.orchestra/env: name and value.
fn known_secrets(env: &str) -> Vec<(String, String)> {
    const PARTS: &[&str] = &[
        "KEY",
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASS",
        "CREDENTIALS",
        "AUTH",
    ];
    repo::env_file_entries(env)
        .into_iter()
        .filter(|(k, v)| v.len() >= SECRET_LEN && k.split('_').any(|p| PARTS.contains(&p)))
        .collect()
}

/// Copy what is published from `from` (an HTML file or a folder) to `to`,
/// refusing what must not leave this machine. `private`: ~/.orchestra;
/// `secrets`: values no file may hold.
fn copy_files(
    from: &Path,
    to: &Path,
    private: &Path,
    secrets: &[(String, String)],
) -> Result<(), String> {
    let at = |p: &Path, e: std::io::Error| format!("{}: {e}", p.display());
    let root = std::fs::canonicalize(from).map_err(|e| at(from, e))?;
    if let Ok(private) = std::fs::canonicalize(private) {
        if root.starts_with(&private) || private.starts_with(&root) {
            return Err(format!(
                "{} is or holds orchestra's own files; publish from another folder",
                root.display()
            ));
        }
    }
    std::fs::create_dir_all(to).map_err(|e| at(to, e))?;
    let mut files: Vec<(PathBuf, PathBuf)> = Vec::new();
    if root.is_dir() {
        let mut dirs = vec![PathBuf::new()];
        while let Some(rel) = dirs.pop() {
            let here = root.join(&rel);
            for e in std::fs::read_dir(&here).map_err(|e| at(&here, e))? {
                let e = e.map_err(|e| at(&here, e))?;
                let name = e.file_name().to_string_lossy().into_owned();
                if SKIPPED.contains(&name.as_str()) {
                    continue;
                }
                let rel = rel.join(e.file_name());
                if is_secret_name(&name) {
                    return Err(format!(
                        "{} looks like a secret; take it out of the folder",
                        rel.display()
                    ));
                }
                let real = std::fs::canonicalize(e.path()).map_err(|e| at(&rel, e))?;
                if !real.starts_with(&root) {
                    return Err(format!("{} is a link out of the folder", rel.display()));
                }
                let kind = e.file_type().map_err(|e| at(&rel, e))?;
                if kind.is_dir() {
                    std::fs::create_dir_all(to.join(&rel)).map_err(|e| at(&rel, e))?;
                    dirs.push(rel);
                } else if real.is_file() {
                    // What a link inside the folder points at was not checked
                    // under its own name.
                    let own = real.file_name().unwrap_or_default().to_string_lossy();
                    if is_secret_name(&own) {
                        return Err(format!("{} links to a secret", rel.display()));
                    }
                    files.push((real, rel));
                } else {
                    return Err(format!("{} is not a plain file or folder", rel.display()));
                }
                if files.len() > MAX_FILES {
                    return Err(format!(
                        "more than {MAX_FILES} files; publish only what the page needs"
                    ));
                }
            }
        }
    } else {
        files.push((root, "index.html".into()));
    }
    let mut total = 0;
    for (real, rel) in files {
        total += std::fs::metadata(&real).map_err(|e| at(&rel, e))?.len();
        if total > MAX_BYTES {
            return Err(format!(
                "more than {} MB; publish only what the page needs",
                MAX_BYTES >> 20
            ));
        }
        let copy = to.join(&rel);
        std::fs::copy(&real, &copy).map_err(|e| at(&rel, e))?;
        let bytes = std::fs::read(&copy).map_err(|e| at(&rel, e))?;
        let text = String::from_utf8_lossy(&bytes);
        if text.contains(concat!("PRIVATE", " KEY-----")) {
            return Err(format!("{} holds a private key", rel.display()));
        }
        if let Some((name, _)) = secrets.iter().find(|(_, v)| text.contains(v.as_str())) {
            return Err(format!("{} holds the value of {name}", rel.display()));
        }
    }
    Ok(())
}

/// The `<title>` of a page.
fn html_title(html: &str) -> Option<String> {
    // ASCII only, so positions in both texts are the same.
    let low = html.to_ascii_lowercase();
    let open = low.find("<title")?;
    let start = open + low[open..].find('>')? + 1;
    let end = start + low[start..].find("</title")?;
    let text = html[start..end]
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&");
    clean_title(&text)
}

/// One line of at most 100 characters; None when nothing is left.
fn clean_title(s: &str) -> Option<String> {
    let line = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut: String = line.chars().take(100).collect();
    (!cut.is_empty()).then_some(cut)
}

// ---- cleaning up ----

/// Who is still there, to tell whose artifacts are over.
#[derive(Debug, Default)]
struct Owners {
    /// Every task, and whether it is done.
    tasks: HashMap<String, bool>,
    /// The task of each session that is in one.
    members: HashMap<String, String>,
    /// The sessions of the project orchestrators.
    leads: HashSet<String>,
    /// Every session. None: they could not all be read.
    sessions: Option<HashSet<String>>,
}

/// Why the artifact's owner is no more; None while it is there or unknown.
fn owner_gone(a: &Artifact, o: &Owners) -> Option<&'static str> {
    // A session without a task may have become part of one since.
    let task = a.task_id.as_ref().or_else(|| o.members.get(&a.session_id));
    if let Some(t) = task {
        return match o.tasks.get(t) {
            None => Some("its task was deleted"),
            Some(true) => Some("its task is done"),
            Some(false) => None,
        };
    }
    if a.is_lead {
        return (!o.leads.contains(&a.session_id)).then_some("its orchestrator was forgotten");
    }
    let gone = o
        .sessions
        .as_ref()
        .is_some_and(|s| !s.contains(&a.session_id));
    gone.then_some("its session was deleted")
}

/// What marks a Sailbox as an artifact of this machine.
#[derive(Debug, Clone)]
struct Ours {
    app_id: String,
    prefix: String,
    /// The Sailbox this runs on, if any.
    own_box: String,
}

/// Whether orchestra may end `b` at all. Everything that ends a Sailbox here
/// asks this first.
fn is_ours(b: &BoxInfo, ours: &Ours) -> bool {
    !b.id.is_empty()
        && b.id != ours.own_box
        && !ours.app_id.is_empty()
        && b.app_id == ours.app_id
        && !ours.prefix.is_empty()
        && b.name.starts_with(&ours.prefix)
}

/// A Sailbox without a row is left alone while it is younger than this.
const UNKNOWN_SECS: u64 = 600;

/// The Sailboxes of Sail's list to end: ours whose artifact has ended, or has
/// no row. Without a single row the database is new or lost, not the
/// Sailboxes: nothing is ended then.
fn leftovers(boxes: &[BoxInfo], rows: &[Artifact], ours: &Ours, now: u64) -> Vec<String> {
    if rows.is_empty() {
        return Vec::new();
    }
    boxes
        .iter()
        .filter(|b| is_ours(b, ours) && !b.ended())
        .filter(
            |b| match rows.iter().find(|a| b.name[ours.prefix.len()..] == a.id) {
                Some(a) => a.ended(),
                None => b.created_at > 0 && now.saturating_sub(b.created_at) > UNKNOWN_SECS,
            },
        )
        .map(|b| b.id.clone())
        .collect()
}

/// Every session's id; None when one of their files cannot be read, which
/// also happens for a moment while it is written.
fn session_ids(dir: &Path) -> Option<HashSet<String>> {
    let mut ids = HashSet::new();
    for e in std::fs::read_dir(dir).ok()? {
        let state = e.ok()?.path().join("state.json");
        match std::fs::read_to_string(state) {
            Ok(text) => {
                let v: Value = serde_json::from_str(&text).ok()?;
                ids.insert(v["id"].as_str()?.to_string());
            }
            // Not a session: a `<name>.ready` file or an empty folder.
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) => {}
            Err(_) => return None,
        }
    }
    Some(ids)
}

fn owners(db: &Db) -> rusqlite::Result<Owners> {
    let b = db.read_board()?;
    Ok(Owners {
        tasks: b
            .tasks
            .iter()
            .map(|(id, t)| (id.clone(), b.phases.is_last(&t.phase)))
            .collect(),
        members: b
            .members
            .iter()
            .map(|(s, m)| (s.clone(), m.task_id.clone()))
            .collect(),
        leads: b.leads.into_iter().map(|l| l.session_id).collect(),
        sessions: session_ids(&paths::sessions_dir()),
    })
}

/// Sail's list is compared with the table this often, and after a failure
/// Sail is asked again after RETRY_SECS.
const LIST_SECS: u64 = 600;
const RETRY_SECS: u64 = 60;
/// Without a running artifact the list stops being asked for this long after
/// the last one ended.
const LIST_AFTER_END_SECS: u64 = 24 * 3600;

static BUSY: AtomicBool = AtomicBool::new(false);
static NEXT_LIST: AtomicU64 = AtomicU64::new(0);
static NEXT_TRY: AtomicU64 = AtomicU64::new(0);
/// Artifacts whose owner was gone at the last tick. They end when it is still
/// gone at the next one: a session's folder is away for a moment on a rename.
static MISSING: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// Called by the watcher every 5 s: ends the artifacts whose owner is gone,
/// and on a thread of its own their Sailboxes and what a crash left behind.
/// An error reading the database ends nothing.
pub fn tick(db: &Db, now: u64) {
    let Ok(rows) = db.artifacts() else { return };
    if rows.is_empty() {
        return;
    }
    if rows.iter().any(|a| !a.ended()) {
        if let Ok(owners) = owners(db) {
            end_ownerless(db, &rows, &owners);
        }
    }
    let Ok(rows) = db.artifacts() else { return };
    let to_end = rows.iter().any(|a| a.ended() && !a.box_id.is_empty());
    let left = rows.iter().any(is_left_publishing);
    let recent =
        |a: &Artifact| !a.ended() || now.saturating_sub(a.updated_at) < LIST_AFTER_END_SECS;
    let list = now >= NEXT_LIST.load(Ordering::SeqCst) && rows.iter().any(recent);
    if !(to_end || left || list) || now < NEXT_TRY.load(Ordering::SeqCst) {
        return;
    }
    if BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        struct Done;
        impl Drop for Done {
            fn drop(&mut self) {
                BUSY.store(false, Ordering::SeqCst);
            }
        }
        let _done = Done;
        let db = match Db::open_default() {
            Ok(db) => db,
            Err(e) => {
                log(&format!("artifacts: cleaning up failed, trying again: {e}"));
                NEXT_TRY.store(unix_now() + RETRY_SECS, Ordering::SeqCst);
                return;
            }
        };
        finish_publishing(&db);
        match clean_up(&db, list) {
            Ok(_) if list => NEXT_LIST.store(now + LIST_SECS, Ordering::SeqCst),
            Ok(_) => {}
            Err(e) => {
                log(&format!("artifacts: cleaning up failed, trying again: {e}"));
                NEXT_TRY.store(unix_now() + RETRY_SECS, Ordering::SeqCst);
            }
        }
    });
}

fn end_ownerless(db: &Db, rows: &[Artifact], owners: &Owners) {
    let mut missing = HashSet::new();
    let mut before = MISSING.lock().unwrap_or_else(|e| e.into_inner());
    for a in rows.iter().filter(|a| !a.ended()) {
        let Some(why) = owner_gone(a, owners) else {
            continue;
        };
        let seen = before.as_ref().is_some_and(|m| m.contains(&a.id));
        if seen {
            if let Err(e) = end(db, &a.id, why) {
                log(&format!("artifact {} not ended: {e}", a.id));
            }
        } else {
            missing.insert(a.id.clone());
        }
    }
    *before = Some(missing);
}

/// Being published, but nobody holds its lock: that process died, or could
/// not reach Sail.
fn is_left_publishing(a: &Artifact) -> bool {
    a.status == PUBLISHING && matches!(lead::try_lock(&lock_name(&a.id)), Ok(Some(_)))
}

fn finish_publishing(db: &Db) {
    for a in db.artifacts().unwrap_or_default() {
        if a.status != PUBLISHING {
            continue;
        }
        let Ok(Some(_lock)) = lead::try_lock(&lock_name(&a.id)) else {
            continue;
        };
        // Published by another process since the list was read?
        if !row(db, &a.id).is_ok_and(|a| a.status == PUBLISHING) {
            continue;
        }
        if let Err(Failure::Unreachable(e)) = start(db, &a.id) {
            let _ = db.artifact_failed(&a.id, &e, unix_now());
        }
    }
}

/// End the Sailboxes of ended artifacts; with `list`, also those Sail lists
/// that no running artifact has.
/// Returns the artifacts whose Sailbox was left alone.
fn clean_up(db: &Db, list: bool) -> Result<Vec<String>, String> {
    let rows = db.artifacts().map_err(|e| e.to_string())?;
    let sail = Sail::open()?;
    let ours = Ours {
        app_id: sail.app_id(APP)?,
        prefix: prefix()?,
        own_box: own_box()?,
    };
    let mut failed = None;
    let mut left = Vec::new();
    for a in rows.iter().filter(|a| a.ended() && !a.box_id.is_empty()) {
        match end_box(db, &sail, &ours, a) {
            Ok(true) => {}
            Ok(false) => left.push(a.id.clone()),
            Err(e) => failed = Some(e.text),
        }
    }
    if list {
        let boxes = sail.list(&ours.app_id)?;
        // Read again: a row is written before its Sailbox is made.
        let rows = db.artifacts().map_err(|e| e.to_string())?;
        for id in leftovers(&boxes, &rows, &ours, unix_now()) {
            log(&format!("artifacts: ending the leftover Sailbox {id}"));
            if let Err(e) = sail.terminate(&id) {
                failed = Some(e.text);
            }
        }
    }
    failed.map_or(Ok(left), Err)
}

/// End the Sailbox recorded for an ended artifact, after looking at what it
/// is. False when it is not this machine's and was left alone.
fn end_box(db: &Db, sail: &Sail, ours: &Ours, a: &Artifact) -> sailbox::Result<bool> {
    let mut gone = true;
    match sail.get(&a.box_id) {
        Ok(b) if b.ended() => {}
        Ok(b) if is_ours(&b, ours) => {
            sail.terminate(&b.id)?;
            log(&format!("artifact {}: Sailbox {} ended", a.id, b.id));
        }
        Ok(b) => {
            gone = false;
            log(&format!(
                "artifact {}: Sailbox {} ({}) is not this machine's; left alone",
                a.id, b.id, b.name
            ));
        }
        Err(e) if e.not_found() => {}
        Err(e) => return Err(e),
    }
    let _ = db.artifact_box_gone(&a.id, &a.box_id);
    Ok(gone)
}

// ---- orchestra artifact ----

pub const USAGE: &str = "usage: orchestra artifact <command>

  publish <file.html | folder> [--title T] [--update <id>] [--app \"<command>\"]
      Put a page or a small app on its own Sailbox and print its link.
      A folder needs an index.html, or --app: a command, run in the folder,
      that serves HTTP on 127.0.0.1:$PORT (Python 3.11 is there).
      --update <id>: a new version under the same link.
  list [--all]    this task's artifacts (--all: every one)
  open <id>       its link and whether it works, started again if it ended
  logs <id>       what the app wrote
  delete <id>     end it

An artifact ends with its task: when the task is Done or deleted.";

#[derive(Debug, PartialEq, Eq)]
enum Cmd {
    Publish {
        from: PathBuf,
        title: Option<String>,
        update: Option<String>,
        app: Option<String>,
    },
    List {
        all: bool,
    },
    Open(String),
    Logs(String),
    Delete(String),
}

fn parse_cli(args: &[String]) -> Result<Cmd, String> {
    let usage = |why: &str| format!("{why}\n\n{USAGE}");
    let mut words = Vec::new();
    let (mut title, mut update, mut app, mut all) = (None, None, None, false);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = || {
            it.next()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .ok_or_else(|| usage(&format!("{a} needs a value")))
        };
        match a.as_str() {
            "--title" => title = Some(value()?),
            "--update" => update = Some(id_of(&value()?)),
            "--app" => app = Some(value()?),
            "--all" => all = true,
            "-h" | "--help" => return Err(USAGE.into()),
            f if f.starts_with('-') => return Err(usage(&format!("unknown option {f}"))),
            w => words.push(w),
        }
    }
    let options = title.is_some() || update.is_some() || app.is_some();
    match words.as_slice() {
        ["publish", from] if !all => Ok(Cmd::Publish {
            from: from.into(),
            title,
            update,
            app,
        }),
        ["list"] if !options => Ok(Cmd::List { all }),
        ["open", id] if !options && !all => Ok(Cmd::Open(id_of(id))),
        ["logs", id] if !options && !all => Ok(Cmd::Logs(id_of(id))),
        ["delete", id] if !options && !all => Ok(Cmd::Delete(id_of(id))),
        [] => Err(USAGE.into()),
        _ => Err(usage("unknown command")),
    }
}

/// An artifact's id, also from its link.
fn id_of(s: &str) -> String {
    let s = s.split(['?', '#']).next().unwrap_or(s);
    let s = s.trim_end_matches('/');
    s.rsplit('/').next().unwrap_or(s).to_string()
}

fn link(a: &Artifact) -> String {
    let base = crate::web::auth::base_url().unwrap_or_else(|| "http://localhost:8420".into());
    let title: String = a.title.replace(['[', ']'], " ");
    format!("[{}]({base}/a/{})", title.trim(), a.id)
}

/// Whether session `s` may change `a`: it published it, or is in its task.
fn may_change(db: &Db, a: &Artifact, s: Option<&Session>) -> bool {
    // No session: Rohan's own shell.
    s.is_none_or(|s| {
        a.session_id == s.id
            || (a.task_id.is_some() && a.task_id == db.task_for_session(&s.id).map(|(t, _)| t.id))
    })
}

fn row_to_change(db: &Db, id: &str, s: Option<&Session>) -> Result<Artifact, String> {
    let a = row(db, id).map_err(|e| format!("{id}: {e}, or there is none with this id"))?;
    if may_change(db, &a, s) {
        Ok(a)
    } else {
        Err(format!("{id} belongs to another task"))
    }
}

pub fn run_cli(args: &[String]) -> Result<(), String> {
    let cmd = parse_cli(args)?;
    crate::watch::ensure();
    let current = spawn::current_session();
    let current = current.as_ref();
    let db = Db::open(&paths::db_file()).map_err(|e| {
        format!(
            "cannot open {}: {e}. If you run in a sandbox, run this command outside it.",
            paths::db_file().display()
        )
    })?;
    match cmd {
        Cmd::Publish {
            from,
            title,
            update,
            app,
        } => publish(&db, current, &from, title, update, app),
        Cmd::List { all } => {
            let rows = db.artifacts().map_err(|e| e.to_string())?;
            let shown: Vec<&Artifact> = rows
                .iter()
                .filter(|a| !a.ended() && (all || may_change(&db, a, current)))
                .collect();
            for a in &shown {
                println!("{}  {}  version {}  {}", a.id, a.status, a.version, link(a));
            }
            if shown.is_empty() {
                println!("No artifacts.");
            }
            Ok(())
        }
        Cmd::Open(id) => {
            let v = open(&db, &id)?;
            println!(
                "{}  {}",
                link(&row(&db, &id)?),
                v["status"].as_str().unwrap_or("")
            );
            Ok(())
        }
        Cmd::Logs(id) => {
            let a = row_to_change(&db, &id, current)?;
            if a.app.is_empty() {
                return Err(format!("{id} is a page; only apps have a log"));
            }
            if a.box_id.is_empty() {
                return Err(format!("{id} has no Sailbox yet"));
            }
            print!("{}", app_log(&Sail::open()?, &a.box_id, 20_000)?);
            Ok(())
        }
        Cmd::Delete(id) => {
            row_to_change(&db, &id, current)?;
            delete(&db, &id)?;
            // The watcher would do it some seconds later.
            match clean_up(&db, false) {
                Ok(left) if left.contains(&id) => println!(
                    "Deleted {id} here. Its Sailbox was made by another copy of orchestra and was left running."
                ),
                Ok(_) => println!("Deleted {id}; its Sailbox has ended."),
                Err(e) => println!("Deleted {id}. orchestra ends its Sailbox shortly ({e})."),
            }
            Ok(())
        }
    }
}

fn publish(
    db: &Db,
    current: Option<&Session>,
    from: &Path,
    title: Option<String>,
    update: Option<String>,
    app: Option<String>,
) -> Result<(), String> {
    let began = Instant::now();
    let meta = std::fs::metadata(from).map_err(|e| format!("{}: {e}", from.display()))?;
    let old = match &update {
        Some(id) => Some(row_to_change(db, id, current)?),
        None => None,
    };
    let app = app
        .or_else(|| old.as_ref().map(|a| a.app.clone()))
        .unwrap_or_default();
    let ext = from.extension().unwrap_or_default().to_ascii_lowercase();
    if meta.is_dir() {
        if app.is_empty() && !from.join("index.html").is_file() {
            return Err(format!(
                "{} has no index.html; add one, or give --app \"<start command>\"",
                from.display()
            ));
        }
    } else if !app.is_empty() {
        return Err("an app needs its folder, not a file".into());
    } else if ext != "html" && ext != "htm" {
        return Err("publish an .html file or a folder with an index.html".into());
    }
    let mut a = match old {
        Some(a) => a,
        None => new_row(db, current)?,
    };
    a.app = app;

    let _lock = lead::lock(&lock_name(&a.id))?;
    let dir = dir(&a.id);
    let staged = dir.join("files.new");
    let _ = std::fs::remove_dir_all(&staged);
    let copied = copy_files(from, &staged, &paths::state_dir(), &machine_secrets());
    if let Err(e) = copied {
        let _ = std::fs::remove_dir_all(if update.is_some() { &staged } else { &dir });
        return Err(format!("not published: {e}"));
    }
    a.title = title
        .as_deref()
        .and_then(clean_title)
        .or_else(|| Some(a.title.clone()).filter(|t| !t.is_empty()))
        .or_else(|| html_title(&std::fs::read_to_string(staged.join("index.html")).ok()?))
        .or_else(|| {
            let full = std::fs::canonicalize(from).ok()?;
            clean_title(&full.file_stem()?.to_string_lossy())
        })
        .unwrap_or_else(|| "Artifact".into());

    // The row comes before the files are swapped and before the Sailbox: an
    // artifact deleted meanwhile must not come back.
    let db_err = |e: rusqlite::Error| format!("not published: database: {e}");
    if update.is_some() {
        if !db
            .artifact_new_version(&a.id, &a.title, &a.app, unix_now())
            .map_err(db_err)?
        {
            return Err(format!("not published: {HAS_ENDED}"));
        }
        a.version += 1;
    } else {
        db.artifact_add(&a).map_err(db_err)?;
    }
    let files = dir.join("files");
    let _ = std::fs::remove_dir_all(&files);
    std::fs::rename(&staged, &files).map_err(|e| format!("{}: {e}", files.display()))?;

    match start(db, &a.id) {
        Ok(()) => println!(
            "Published version {} in {:.1} s. Put this line in your reply to Rohan:\n\n{}\n\nTo change it: orchestra artifact publish <file or folder> --update {}",
            a.version,
            began.elapsed().as_secs_f32(),
            link(&a),
            a.id
        ),
        // No network here (a sandbox) or Sail is away: the watcher goes on.
        Err(e @ Failure::Unreachable(_)) => println!(
            "Not up yet ({}); orchestra goes on publishing in the background. Check it with: orchestra artifact open {}\nIts link:\n\n{}",
            e.text(),
            a.id,
            link(&a)
        ),
        Err(e) => {
            return Err(format!(
                "{} was not published: {}\n\nFix it and run: orchestra artifact publish <file or folder> --update {}",
                a.id,
                e.text(),
                a.id
            ))
        }
    }
    Ok(())
}

/// The row of a new artifact of the calling session, not yet in the database.
fn new_row(db: &Db, current: Option<&Session>) -> Result<Artifact, String> {
    let s =
        current.ok_or("run this inside an orchestra session: an artifact ends with its task")?;
    let task = db.task_for_session(&s.id).map(|(t, _)| t);
    if task.as_ref().is_some_and(|t| db.phases().is_last(&t.phase)) {
        return Err("this task is done, and artifacts end with their task".into());
    }
    let now = session::unix_now();
    Ok(Artifact {
        id: random_hex(12),
        session_id: s.id.clone(),
        task_id: task.map(|t| t.id),
        is_lead: db.lead_of_session(&s.id).is_some(),
        secret: random_hex(64),
        status: PUBLISHING.into(),
        version: 1,
        created_at: now,
        updated_at: now,
        started_at: now,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::IngestKind;

    fn artifact(id: &str, status: &str) -> Artifact {
        Artifact {
            id: id.into(),
            title: "T".into(),
            session_id: "s1".into(),
            secret: "x".repeat(64),
            status: status.into(),
            version: 1,
            created_at: 1000,
            updated_at: 1000,
            started_at: 1000,
            ..Default::default()
        }
    }

    fn ours() -> Ours {
        Ours {
            app_id: "app_a".into(),
            prefix: "m1-artifact-".into(),
            own_box: "sb_self".into(),
        }
    }

    fn sailbox(id: &str, name: &str) -> BoxInfo {
        BoxInfo {
            id: id.into(),
            name: name.into(),
            app_id: "app_a".into(),
            status: "sleeping".into(),
            created_at: 1000,
            ..Default::default()
        }
    }

    #[test]
    fn only_our_own_boxes_can_be_ended() {
        let good = sailbox("sb_1", "m1-artifact-a");
        assert!(is_ours(&good, &ours()));
        let other = |f: fn(&mut BoxInfo)| {
            let mut b = good.clone();
            f(&mut b);
            is_ours(&b, &ours())
        };
        assert!(!other(|b| b.app_id = "app_b".into()));
        assert!(!other(|b| b.app_id.clear()));
        assert!(!other(|b| b.name = "m2-artifact-a".into()));
        assert!(!other(|b| b.name = "a m1-artifact-a".into()));
        assert!(!other(|b| b.id = "sb_self".into()));
        assert!(!other(|b| b.id.clear()));
        // Nothing is ours when we do not know who we are.
        for f in [
            |o: &mut Ours| o.app_id.clear(),
            |o: &mut Ours| o.prefix.clear(),
        ] {
            let mut o = ours();
            f(&mut o);
            let mut b = good.clone();
            b.app_id = o.app_id.clone();
            assert!(!is_ours(&b, &o));
        }
    }

    #[test]
    fn leftovers_are_ended_and_unknown_young_boxes_are_not() {
        let rows = [
            artifact("live", LIVE),
            artifact("over", ENDED),
            artifact("new", PUBLISHING),
        ];
        let mut young = sailbox("sb_young", "m1-artifact-who");
        young.created_at = 9_900;
        let mut undated = sailbox("sb_undated", "m1-artifact-when");
        undated.created_at = 0;
        let mut ended = sailbox("sb_ended", "m1-artifact-over");
        ended.status = "terminated".into();
        let boxes = [
            sailbox("sb_live", "m1-artifact-live"),
            sailbox("sb_new", "m1-artifact-new"),
            sailbox("sb_over", "m1-artifact-over"),
            sailbox("sb_unknown", "m1-artifact-who"),
            young,
            undated,
            ended,
            sailbox("sb_other", "m2-artifact-over"),
            sailbox("sb_self", "m1-artifact-over"),
        ];
        assert_eq!(
            leftovers(&boxes, &rows, &ours(), 10_000),
            ["sb_over", "sb_unknown"]
        );
        // A database without artifacts is a new one.
        assert!(leftovers(&boxes, &[], &ours(), 10_000).is_empty());
    }

    #[test]
    fn an_artifact_ends_with_its_owner() {
        let mut o = Owners {
            tasks: [("open".to_string(), false), ("done".to_string(), true)].into(),
            ..Default::default()
        };
        let mut a = artifact("a", LIVE);
        let mut in_task = |t: &str| {
            a.task_id = Some(t.into());
            owner_gone(&a, &o).is_some()
        };
        assert!(!in_task("open"));
        assert!(in_task("done"));
        assert!(in_task("deleted"));

        let mut a = artifact("a", LIVE);
        assert_eq!(owner_gone(&a, &o), None, "sessions could not be read");
        o.sessions = Some(["s1".to_string()].into());
        assert_eq!(owner_gone(&a, &o), None);
        o.members.insert("s1".into(), "done".into());
        assert!(owner_gone(&a, &o).is_some(), "it became part of a task");
        o.members.clear();
        a.is_lead = true;
        assert!(owner_gone(&a, &o).is_some());
        o.leads.insert("s1".into());
        assert_eq!(owner_gone(&a, &o), None);
        a.is_lead = false;
        a.session_id = "s2".into();
        assert!(owner_gone(&a, &o).is_some());
    }

    #[test]
    fn a_session_file_that_cannot_be_read_hides_no_owner() {
        let t = tempfile::tempdir().unwrap();
        let write = |n: &str, text: &str| {
            std::fs::create_dir_all(t.path().join(n)).unwrap();
            std::fs::write(t.path().join(n).join("state.json"), text).unwrap();
        };
        write("a", "{\"id\": \"s1\"}");
        std::fs::write(t.path().join("a.ready"), "").unwrap();
        std::fs::create_dir(t.path().join("empty")).unwrap();
        assert_eq!(session_ids(t.path()), Some(["s1".to_string()].into()));
        write("b", "{\"id\":");
        assert_eq!(session_ids(t.path()), None);
        assert_eq!(session_ids(&t.path().join("none")), None);
    }

    #[test]
    fn rows_follow_the_artifact() {
        let mut db = Db::open_in_memory().unwrap();
        let t = db
            .create_task("s1", "web", IngestKind::Feature, "plan", None)
            .unwrap();
        let mut a = artifact("a", PUBLISHING);
        a.task_id = Some(t.id.clone());
        db.artifact_add(&a).unwrap();
        assert_eq!(db.artifact("a").unwrap(), Some(a));
        assert!(db.artifact_set_box("a", "sb_1").unwrap());
        assert!(db.artifact_live("a", "https://x.sail.box", 5).unwrap());
        let v = &list(&db)[0];
        assert_eq!(
            (&v["status"], &v["project"], &v["kind"]),
            (&json!("live"), &json!("web"), &json!("page"))
        );
        assert_eq!((&v["error"], &v["chat_id"]), (&Value::Null, &json!("s1")));
        assert!(!v.to_string().contains("xxxx"), "the secret stays here");
        assert!(db.artifact_new_version("a", "New", "run", 6).unwrap());
        let a = db.artifact("a").unwrap().unwrap();
        assert_eq!(
            (a.version, a.status.as_str(), a.app.as_str()),
            (2, PUBLISHING, "run")
        );

        assert!(db.artifact_end("a", 7).unwrap());
        assert!(list(&db).is_empty());
        let a = db.artifact("a").unwrap().unwrap();
        assert_eq!((a.secret.as_str(), a.box_id.as_str()), ("", "sb_1"));
        // Whoever was still publishing it finds out.
        assert!(!db.artifact_set_box("a", "sb_2").unwrap());
        assert!(!db.artifact_live("a", "u", 8).unwrap());
        assert!(!db.artifact_new_version("a", "", "", 8).unwrap());
        db.artifact_failed("a", "late", 8).unwrap();
        assert_eq!(db.artifact("a").unwrap().unwrap().status, ENDED);
        db.artifact_box_gone("a", "sb_1").unwrap();
        assert_eq!(db.artifact("a").unwrap().unwrap().box_id, "");
        assert_eq!(open(&db, "a").unwrap_err(), HAS_ENDED);
        assert_eq!(open(&db, "b").unwrap_err(), HAS_ENDED);
    }

    #[test]
    fn a_task_or_a_session_ends_only_its_own() {
        let db = Db::open_in_memory().unwrap();
        for (id, session, task) in [
            ("a", "s1", Some("t1")),
            ("b", "s2", Some("t2")),
            ("c", "s1", None),
        ] {
            let mut a = artifact(id, LIVE);
            a.session_id = session.into();
            a.task_id = task.map(str::to_string);
            db.artifact_add(&a).unwrap();
        }
        let left = || {
            let mut ids: Vec<String> = db
                .artifacts()
                .unwrap()
                .into_iter()
                .filter(|a| !a.ended())
                .map(|a| a.id)
                .collect();
            ids.sort();
            ids.join("")
        };
        end_of_session(&db, "s2", "");
        assert_eq!(left(), "abc", "a worker's artifacts stay with the task");
        end_of_session(&db, "s1", "");
        assert_eq!(left(), "ab");
        end_of_task(&db, "t1", "");
        assert_eq!(left(), "b");
    }

    #[test]
    fn a_fork_of_the_machine_gets_its_own_id() {
        let t = tempfile::tempdir().unwrap();
        let id = |own: &str| machine_id(t.path(), own).unwrap();
        let first = id("sb_1");
        assert_eq!(first.len(), 8);
        assert_eq!(id("sb_1"), first);
        assert_eq!(id(""), first, "a process without the variable");
        let fork = id("sb_2");
        assert_ne!(fork, first);
        assert_eq!(id("sb_2"), fork);
    }

    #[test]
    fn an_id_without_a_machine_is_noted_down() {
        let t = tempfile::tempdir().unwrap();
        let id = |own: &str| machine_id(t.path(), own).unwrap();
        let first = id("");
        assert_eq!(id("sb_1"), first);
        assert_ne!(id("sb_2"), first);
    }

    #[test]
    fn a_copy_of_the_folder_gets_its_own_id() {
        let t = tempfile::tempdir().unwrap();
        let (a, b) = (t.path().join("home a"), t.path().join("home b"));
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        let first = machine_id(&a, "sb_1").unwrap();
        std::fs::copy(a.join("machine-id"), b.join("machine-id")).unwrap();
        let copy = machine_id(&b, "sb_1").unwrap();
        assert_ne!(copy, first);
        for own in ["sb_1", ""] {
            assert_eq!(machine_id(&b, own).unwrap(), copy);
            assert_eq!(machine_id(&a, own).unwrap(), first);
        }
        // Another way to the same folder is no copy.
        std::os::unix::fs::symlink(&a, t.path().join("link")).unwrap();
        assert_eq!(machine_id(&t.path().join("link"), "sb_1").unwrap(), first);
        // A file from before the path was noted keeps its id.
        for old in ["0ld1d123 sb_1\n", "0ld1d123 \n"] {
            std::fs::write(a.join("machine-id"), old).unwrap();
            assert_eq!(machine_id(&a, "sb_1").unwrap(), "0ld1d123");
            std::fs::copy(a.join("machine-id"), b.join("machine-id")).unwrap();
            assert_ne!(machine_id(&b, "sb_1").unwrap(), "0ld1d123");
        }
    }

    #[test]
    fn the_box_is_what_sail_wrote_not_the_environment() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("identity.env");
        let own = || own_box_in(&[path.to_str().unwrap()], "sb_original");
        assert_eq!(
            own().unwrap(),
            "sb_original",
            "no file: not on Sail, or old"
        );
        std::fs::write(&path, "SAILBOX_ID=sb_original\nX=1\n").unwrap();
        assert_eq!(own().unwrap(), "sb_original");
        // The same process goes on in a copy of the box.
        std::fs::write(&path, "X=1\nSAILBOX_ID=\"sb_copy\"\n").unwrap();
        assert_eq!(own().unwrap(), "sb_copy");
        std::fs::write(&path, "X=1\n").unwrap();
        assert!(own().is_err());
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(own().is_err(), "there, but unreadable");
        let second = t.path().join("public.env");
        std::fs::write(&second, "SAILBOX_ID=sb_copy\n").unwrap();
        let both = [path.to_str().unwrap(), second.to_str().unwrap()];
        assert_eq!(own_box_in(&both, "sb_original").unwrap(), "sb_copy");
    }

    #[test]
    fn sign_ins_are_found_in_their_files() {
        let claude = r#"{"claudeAiOauth": {"accessToken": "sk-ant-1", "refreshToken": "sk-ant-2",
            "expiresAt": 1, "scopes": ["user"]}, "mcpOAuth": {"x|1": {"serverUrl": "https://x", "accessToken": "m"}}}"#;
        let mut t = json_tokens(claude);
        t.sort();
        assert_eq!(t, ["m", "sk-ant-1", "sk-ant-2"]);
        let codex = r#"{"OPENAI_API_KEY": null, "tokens": {"id_token": "a", "account_id": "no"}}"#;
        assert_eq!(json_tokens(codex), ["a"]);
        assert!(json_tokens("not json").is_empty());
        let gh = "github.com:\n    users:\n        me:\n            oauth_token: gho_1\n    user: me\n    oauth_token: \"gho_2\"\n";
        assert_eq!(yaml_tokens(gh), ["gho_1", "gho_2"]);
        assert!(long_enough("n", vec!["short".into(), " ".into()]).is_empty());
        assert_eq!(
            long_enough("n", vec!["long enough 1\n".into()])[0].1,
            "long enough 1"
        );
    }

    #[test]
    fn secrets_are_random() {
        let (a, b) = (random_hex(64), random_hex(64));
        assert_eq!(a.len(), 64);
        assert!(a != b && a.chars().all(|c| c.is_ascii_hexdigit()));
    }

    /// `copy_files` of a folder made by `make`; what arrived, sorted.
    fn copied(make: impl Fn(&Path)) -> Result<Vec<String>, String> {
        let t = tempfile::tempdir().unwrap();
        let (from, to) = (t.path().join("from"), t.path().join("to"));
        std::fs::create_dir_all(&from).unwrap();
        std::fs::write(from.join("index.html"), "hi").unwrap();
        make(&from);
        let secrets =
            known_secrets("A_KEY=abcdefghijklmnop\nNAME=index.html is fine\nB_TOKEN=short");
        copy_files(&from, &to, &t.path().join("private"), &secrets)?;
        let mut found = Vec::new();
        let mut dirs = vec![to.clone()];
        while let Some(d) = dirs.pop() {
            for e in std::fs::read_dir(d).unwrap().flatten() {
                if e.path().is_dir() {
                    dirs.push(e.path());
                } else {
                    found.push(
                        e.path()
                            .strip_prefix(&to)
                            .unwrap()
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
            }
        }
        found.sort();
        Ok(found)
    }

    fn put(dir: &Path, name: &str, text: &str) {
        let p = dir.join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    #[test]
    fn files_are_copied_and_secrets_refused() {
        let ok = copied(|d| {
            put(d, "a/b.js", "let short = 1");
            put(d, ".git/config", "x");
            put(d, ".env.example", "A=");
            std::os::unix::fs::symlink("a/b.js", d.join("c.js")).unwrap();
        });
        assert_eq!(
            ok.unwrap(),
            [".env.example", "a/b.js", "c.js", "index.html"]
        );
        for (name, text, why) in [
            (".env", "A=1", ".env looks like a secret"),
            ("sub/server.pem", "x", "server.pem looks like a secret"),
            (".ssh/config", "x", ".ssh looks like a secret"),
            (
                ".credentials.json",
                "{}",
                ".credentials.json looks like a secret",
            ),
            ("a/auth.json", "{}", "auth.json looks like a secret"),
            ("gh/hosts.yml", "x", "hosts.yml looks like a secret"),
            (".claude/x", "x", ".claude looks like a secret"),
            (".codex/x", "x", ".codex looks like a secret"),
            (".config/x", "x", ".config looks like a secret"),
            (".docker/x", "x", ".docker looks like a secret"),
            (
                "key.txt",
                concat!("-----BEGIN RSA PRIVATE", " KEY-----"),
                "private key",
            ),
            (
                "app.js",
                "k = 'abcdefghijklmnop'",
                "app.js holds the value of A_KEY",
            ),
        ] {
            let e = copied(|d| put(d, name, text)).unwrap_err();
            assert!(e.contains(why), "{name}: {e}");
            assert!(!e.contains("abcdefghijklmnop"));
        }
    }

    #[test]
    fn links_out_of_the_folder_and_too_much_are_refused() {
        let link = |to: &'static str| {
            copied(move |d| {
                put(d.parent().unwrap(), "outside.txt", "x");
                std::os::unix::fs::symlink(to, d.join("l")).unwrap();
            })
            .unwrap_err()
        };
        assert!(link("../outside.txt").contains("link out of the folder"));
        assert!(link("/etc/hostname").contains("link out of the folder"));
        assert!(link(".").contains("not a plain file"));
        let big = |d: &Path| {
            let f = std::fs::File::create(d.join("big.bin")).unwrap();
            f.set_len(MAX_BYTES + 1).unwrap();
        };
        assert!(copied(big).unwrap_err().contains("more than 25 MB"));
        let many = |d: &Path| (0..=MAX_FILES).for_each(|i| put(d, &format!("{i}"), ""));
        assert!(copied(many).unwrap_err().contains("more than 2000 files"));
    }

    #[test]
    fn orchestras_own_folder_is_refused() {
        let t = tempfile::tempdir().unwrap();
        let private = t.path().join("home/.orchestra");
        put(&private, "tasks/x/index.html", "x");
        for from in [
            private.join("tasks/x"),
            t.path().join("home"),
            private.clone(),
        ] {
            let e = copy_files(&from, &t.path().join("to"), &private, &[]).unwrap_err();
            assert!(e.contains("orchestra's own files"), "{e}");
        }
    }

    #[test]
    fn titles() {
        let t = |h: &str| html_title(h);
        assert_eq!(
            t("<Title lang=x>\n A &amp;  B </TITLE>").as_deref(),
            Some("A & B")
        );
        assert_eq!(t("<title></title>"), None);
        assert_eq!(t("é <title>é</title>").as_deref(), Some("é"));
        assert_eq!(t("<title"), None);
        let mut a = artifact("a1", LIVE);
        a.title = "A [b]".into();
        assert!(link(&a).starts_with("[A  b]("), "{}", link(&a));
        assert!(link(&a).ends_with("/a/a1)"));
    }

    #[test]
    fn cli_arguments() {
        let parse = |s: &str| parse_cli(&s.split(' ').map(str::to_string).collect::<Vec<_>>());
        assert_eq!(
            parse("publish x --title T --update https://h/a/a1?x=1 --app run"),
            Ok(Cmd::Publish {
                from: "x".into(),
                title: Some("T".into()),
                update: Some("a1".into()),
                app: Some("run".into()),
            })
        );
        assert_eq!(parse("list --all"), Ok(Cmd::List { all: true }));
        assert_eq!(parse("delete a1"), Ok(Cmd::Delete("a1".into())));
        for bad in [
            "publish",
            "publish x --title",
            "open",
            "open a --app x",
            "rm a",
            "publish x --port 1",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn only_its_own_task_changes_an_artifact() {
        let mut db = Db::open_in_memory().unwrap();
        let t = db
            .create_task("s1", "web", IngestKind::Feature, "plan", None)
            .unwrap();
        let mut a = artifact("a", LIVE);
        a.task_id = Some(t.id.clone());
        let session = |id: &str| {
            let mut s = Session::new("n".into(), "n".into(), "/tmp".into(), session::Backend::Pi);
            s.id = id.into();
            s
        };
        db.add_member(&t.id, "w", crate::task::Role::Implementer)
            .unwrap();
        assert!(may_change(&db, &a, None));
        assert!(may_change(&db, &a, Some(&session("s1"))));
        assert!(may_change(&db, &a, Some(&session("w"))));
        assert!(!may_change(&db, &a, Some(&session("x"))));
        a.task_id = None;
        assert!(!may_change(&db, &a, Some(&session("x"))));
    }

    #[test]
    fn pages_that_are_no_artifact_quote_errors_safely() {
        let r = note(502, "T", "<script>", false);
        let html = String::from_utf8(r.body).unwrap();
        assert!(html.contains("&lt;script&gt;") && !html.contains("<script>"));
        assert!(!html.contains("refresh"));
    }
}
