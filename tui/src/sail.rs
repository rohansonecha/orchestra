// sail.rs — Keeps `providers.sail.models` in pi's models.json equal to what
// Sail's `GET /models` offers. `orchestra watch` runs it once a day,
// `orchestra models refresh` at once. It writes two files: models.json (the
// old one is kept as models.json.orchestra-backup) and
// ~/.orchestra/sail-models.json, which holds what Sail said last time.

use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::commands;
use crate::config::{self, Config};
use crate::db::Db;
use crate::lead;
use crate::paths;
use crate::session::{self, Backend};
use crate::watch::log;

const PROVIDER: &str = "sail";
const CHECK_EVERY: u64 = 24 * 3600;
const RETRY_AFTER: u64 = 3600;
const FIELDS: [&str; 6] = [
    "name",
    "reasoning",
    "input",
    "contextWindow",
    "maxTokens",
    "cost",
];
const USAGE: &str = "usage: orchestra models [refresh [--dry-run]]";

/// ~/.orchestra/sail-models.json
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct State {
    /// Last success, unix seconds.
    checked_at: u64,
    /// Last try, unix seconds.
    attempted_at: u64,
    /// Error of the last try.
    error: Option<String>,
    /// Model id → the entry Sail's data gave last time.
    synced: BTreeMap<String, Value>,
    /// Withdrawn ids still in use, already reported.
    kept: Vec<String>,
    /// Text not yet passed to the default orchestrator.
    notice: Option<String>,
}

#[derive(Debug)]
struct Offer {
    id: String,
    /// None: Sail left out a needed field.
    entry: Option<Value>,
}

#[derive(Debug)]
struct Offers {
    offers: Vec<Offer>,
    /// (id, reason)
    skipped: Vec<(String, String)>,
}

#[derive(Debug, Default)]
struct Changes {
    added: Vec<String>,
    /// (id, field names)
    updated: Vec<(String, Vec<String>)>,
    removed: Vec<String>,
    /// (id, what uses it)
    kept: Vec<(String, Vec<String>)>,
}

#[derive(Debug)]
struct Outcome {
    changes: Changes,
    skipped: Vec<(String, String)>,
    /// New models Sail gave incomplete data for; not added.
    incomplete: Vec<String>,
}

struct Files {
    models: PathBuf,
    state: PathBuf,
}

impl Files {
    fn real() -> Self {
        Self {
            models: config::pi_agent_dir().join("models.json"),
            state: paths::state_dir().join("sail-models.json"),
        }
    }
}

/// `deepseek-ai/DeepSeek-V4.1-Flash` → `DeepSeek V4.1 Flash`.
fn display_name(id: &str) -> String {
    id.rsplit('/').next().unwrap_or(id).replace('-', " ")
}

/// pi's model entry for Sail's model `m` at `tier`'s prices. None when a
/// field is missing or wrong: nothing is guessed.
fn entry(m: &Value, tier: &str) -> Option<Value> {
    let id = m["id"].as_str()?;
    let reasoning = m["reasoning"]["default_enabled"].as_bool()?;
    let input: Vec<&str> = m["input_modalities"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .filter(|s| ["text", "image"].contains(s))
        .collect();
    if input.is_empty() {
        return None;
    }
    let count = |key: &str| m[key].as_u64().filter(|n| *n > 0);
    let prices = &m["pricing_usd_per_million_tokens"][tier];
    let price = |key: &str| {
        Some(&prices[key])
            .filter(|v| v.as_f64().is_some_and(|n| n >= 0.0))
            .cloned()
    };
    Some(json!({
        "id": id,
        "name": display_name(id),
        "reasoning": reasoning,
        "input": input,
        "contextWindow": count("context_length")?,
        "maxTokens": count("max_completion_tokens")?,
        "cost": {
            "input": price("input")?,
            "output": price("output")?,
            "cacheRead": price("cached_input")?,
            // Sail returns no cache-write price
            "cacheWrite": 0,
        },
    }))
}

/// The models in Sail's reply that pi can use at `tier`.
fn parse_offers(body: &str, tier: &str) -> Result<Offers, String> {
    let reply: Value = serde_json::from_str(body).map_err(|_| "Sail's reply is not JSON")?;
    let data = reply["data"]
        .as_array()
        .filter(|d| !d.is_empty())
        .ok_or("Sail's reply has no model list")?;
    let mut seen = HashSet::new();
    let mut out = Offers {
        offers: Vec::new(),
        skipped: Vec::new(),
    };
    for m in data {
        let id = m["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("Sail's reply has a model without an id")?;
        if !seen.insert(id) {
            continue;
        }
        let sold = m["service_tiers"]
            .as_array()
            .is_none_or(|t| t.iter().any(|t| t.as_str() == Some(tier)));
        if !sold {
            let reason = format!("not sold on the {tier} tier");
            out.skipped.push((id.to_string(), reason));
        } else if m["supports_tools"] == Value::Bool(false) {
            let reason = "does not support tools".to_string();
            out.skipped.push((id.to_string(), reason));
        } else {
            out.offers.push(Offer {
                id: id.to_string(),
                entry: entry(m, tier),
            });
        }
    }
    if out.offers.is_empty() {
        return Err("Sail's reply has no usable model".into());
    }
    Ok(out)
}

/// Equal JSON, with `10` equal to `10.0` and key order ignored.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len() && a.iter().all(|(k, v)| b.get(k).is_some_and(|w| same(v, w)))
        }
        _ => a == b,
    }
}

/// Merge what Sail offers into the list `models`. `state_synced` is what
/// Sail said last time, so a field that differs from it was edited by hand.
/// Returns the new list, the new `synced` and what changed.
fn merge(
    models: &[Value],
    offers: &Offers,
    state_synced: &BTreeMap<String, Value>,
    users: &dyn Fn(&str) -> Vec<String>,
) -> (Vec<Value>, BTreeMap<String, Value>, Changes) {
    let mut synced = state_synced.clone();
    let mut changes = Changes::default();
    let mut list = Vec::new();
    let offer = |id: &str| offers.offers.iter().find(|o| o.id == id);
    for model in models {
        let mut model = model.clone();
        let Some(id) = model["id"].as_str().map(str::to_string) else {
            list.push(model);
            continue;
        };
        match offer(&id) {
            Some(Offer {
                entry: Some(entry), ..
            }) => {
                let before = state_synced.get(&id);
                let mut fields = Vec::new();
                for field in FIELDS {
                    let old = model.get(field);
                    let ours = old.is_none_or(|v| before.is_some_and(|b| same(v, &b[field])));
                    // An equal value keeps its spelling (10 or 10.0), so
                    // the file is not rewritten for it.
                    if !ours || old.is_some_and(|v| same(v, &entry[field])) {
                        continue;
                    }
                    if old.is_some() {
                        fields.push(field.to_string());
                    }
                    model[field] = entry[field].clone();
                }
                if !fields.is_empty() {
                    changes.updated.push((id.clone(), fields));
                }
                synced.insert(id, entry.clone());
            }
            Some(_) => {}
            None if state_synced.contains_key(&id) => {
                let used_by = users(&id);
                if used_by.is_empty() {
                    synced.remove(&id);
                    changes.removed.push(id);
                    continue;
                }
                changes.kept.push((id, used_by));
            }
            // Sail never listed it: added by hand, so it stays.
            None => {}
        }
        list.push(model);
    }
    let listed: HashSet<&str> = models.iter().filter_map(|m| m["id"].as_str()).collect();
    for o in &offers.offers {
        // Synced before but no longer listed: deleted by hand, so not added again.
        if listed.contains(o.id.as_str()) || state_synced.contains_key(&o.id) {
            continue;
        }
        if let Some(entry) = &o.entry {
            list.push(entry.clone());
            synced.insert(o.id.clone(), entry.clone());
            changes.added.push(o.id.clone());
        }
    }
    synced.retain(|id, _| listed.contains(id.as_str()) || offer(id).is_some());
    (list, synced, changes)
}

/// A value in models.json, by pi's syntax: `!command`, `$NAME`, `${NAME}`
/// or a literal.
fn resolve(v: &str) -> Result<String, String> {
    if let Some(cmd) = v.strip_prefix('!') {
        let out = Command::new("sh")
            .args(["-c", cmd])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .ok_or("the key command failed")?;
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
    }
    if !v.contains('$') {
        return Ok(v.to_string());
    }
    let name = v
        .strip_prefix("${")
        .and_then(|r| r.strip_suffix('}'))
        .or_else(|| v.strip_prefix('$'))
        .filter(|n| {
            !n.is_empty()
                && !n.starts_with(|c: char| c.is_ascii_digit())
                && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
        .ok_or("unsupported value syntax")?;
    std::env::var(name).map_err(|_| format!("{name} is not set"))
}

/// The service tier pi asks Sail for.
fn tier(provider: &Value) -> Result<String, String> {
    provider["headers"]
        .as_object()
        .and_then(|h| {
            h.iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("X-Sail-Service-Tier"))
        })
        .and_then(|(_, v)| v.as_str())
        .map_or_else(|| Ok("asap".to_string()), resolve)
}

/// The body of `GET <baseUrl>/models`.
fn fetch(provider: &Value) -> Result<String, String> {
    let base = provider["baseUrl"]
        .as_str()
        .ok_or("the sail provider has no baseUrl")?;
    let url = format!("{}/models", base.trim_end_matches('/'));
    let key = resolve(provider["apiKey"].as_str().unwrap_or(""))?;
    if key.is_empty() {
        return Err("the Sail API key is empty".into());
    }
    if key.contains(|c: char| c == '"' || c == '\\' || c.is_control()) {
        return Err("the Sail API key has unexpected characters".into());
    }
    let mut child = Command::new("curl")
        .args(["-q", "-sS", "--fail", "-m", "30", "-K", "-", &url])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to run curl: {e}"))?;
    // The key goes through stdin so that it does not show in `ps`.
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(format!("header = \"Authorization: Bearer {key}\"\n").as_bytes());
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("curl failed: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("Sail request failed: {}", err.trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

/// Replace `path`'s text in one step, keeping its permissions (0600 when
/// new) and, when it is a symlink, the link.
fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let path = if path.exists() {
        path.canonicalize()?
    } else {
        path.to_path_buf()
    };
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".orchestra-tmp");
    let tmp = path.with_file_name(name);
    let write = || {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)?;
        if path.exists() {
            f.set_permissions(std::fs::metadata(&path)?.permissions())?;
        }
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, &path)
    };
    let done = write();
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

/// The saved state; an unreadable or invalid file counts as none.
fn load_state(path: &Path) -> State {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_state(path: &Path, state: &State) -> Result<(), String> {
    let fail = |e: String| format!("cannot write {}: {e}", path.display());
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| fail(e.to_string()))?;
    }
    let text = serde_json::to_string_pretty(state).map_err(|e| fail(e.to_string()))?;
    write_atomic(path, &(text + "\n")).map_err(|e| fail(e.to_string()))
}

/// models.json, or None when it is missing or has no `sail` provider.
fn read_models(path: &Path) -> Result<Option<Value>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let doc: Value = serde_json::from_str(&text)
        .map_err(|e| format!("{} is not valid JSON: {e}", path.display()))?;
    Ok(doc["providers"][PROVIDER].is_object().then_some(doc))
}

/// A finished sync: what changed, and the new `State::synced`.
type Synced = (Outcome, BTreeMap<String, Value>);

/// Ask Sail and update models.json. Returns what changed and the new
/// `synced`; None without a `sail` provider.
fn sync(
    models: &Path,
    dry_run: bool,
    synced: &BTreeMap<String, Value>,
    fetch: &dyn Fn(&Value) -> Result<String, String>,
    users: &dyn Fn(&str) -> Vec<String>,
) -> Result<Option<Synced>, String> {
    let Some(doc) = read_models(models)? else {
        return Ok(None);
    };
    let provider = &doc["providers"][PROVIDER];
    let body = fetch(provider)?;
    let offers = parse_offers(&body, &tier(provider)?)?;
    // Read again, so that an edit made during the request is kept.
    let Some(mut doc) = read_models(models)? else {
        return Ok(None);
    };
    let current = match &doc["providers"][PROVIDER]["models"] {
        Value::Null => Vec::new(),
        Value::Array(list) => list.clone(),
        _ => return Err("the sail provider's models is not a list".into()),
    };
    let (list, synced, changes) = merge(&current, &offers, synced, users);
    let listed: HashSet<&str> = current.iter().filter_map(|m| m["id"].as_str()).collect();
    let incomplete = offers
        .offers
        .iter()
        .filter(|o| o.entry.is_none() && !listed.contains(o.id.as_str()))
        .map(|o| o.id.clone())
        .collect();
    if list != current && !dry_run {
        doc["providers"][PROVIDER]["models"] = Value::Array(list);
        let text = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?;
        std::fs::copy(
            models,
            models.with_file_name("models.json.orchestra-backup"),
        )
        .map_err(|e| format!("cannot back up {}: {e}", models.display()))?;
        write_atomic(models, &(text + "\n"))
            .map_err(|e| format!("cannot write {}: {e}", models.display()))?;
    }
    let outcome = Outcome {
        changes,
        skipped: offers.skipped,
        incomplete,
    };
    Ok(Some((outcome, synced)))
}

/// One sync, recorded in the state file. On an error models.json is as it
/// was. None: no models.json, or no `sail` provider in it.
fn refresh(
    files: &Files,
    now: u64,
    dry_run: bool,
    fetch: &dyn Fn(&Value) -> Result<String, String>,
    users: &dyn Fn(&str) -> Vec<String>,
) -> Result<Option<Outcome>, String> {
    let mut state = load_state(&files.state);
    state.attempted_at = now;
    match sync(&files.models, dry_run, &state.synced, fetch, users) {
        Ok(done) => {
            state.checked_at = now;
            state.error = None;
            let outcome = done.map(|(outcome, synced)| {
                state.synced = synced;
                state.kept = outcome.changes.kept.iter().map(|k| k.0.clone()).collect();
                outcome
            });
            if !dry_run {
                save_state(&files.state, &state)?;
            }
            Ok(outcome)
        }
        Err(e) => {
            state.error = Some(e.clone());
            if !dry_run {
                let _ = save_state(&files.state, &state);
            }
            Err(e)
        }
    }
}

/// What uses a Sail model now, by its id.
fn users_of(db: &Db) -> impl Fn(&str) -> Vec<String> {
    let mut used: Vec<(String, String)> = Vec::new();
    for p in db.phases().all() {
        if let Some(t) = p.model.as_ref().filter(|t| t.backend == Backend::Pi) {
            if let Some(m) = &t.model {
                used.push((m.clone(), format!("the {} phase default", p.label)));
            }
        }
    }
    if let Some(m) = Config::load().model_for(Backend::Pi) {
        used.push((m, "the /model default".into()));
    }
    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    if let Some(m) = env("ORCHESTRA_MODEL") {
        let m = match env("ORCHESTRA_PROVIDER") {
            Some(p) if !m.starts_with("sail/") => format!("{p}/{m}"),
            _ => m,
        };
        used.push((m, "ORCHESTRA_MODEL".into()));
    }
    if let Some(s) = config::pi_settings() {
        if let (Some(p), Some(m)) = (s["defaultProvider"].as_str(), s["defaultModel"].as_str()) {
            used.push((format!("{p}/{m}"), "pi's default".into()));
        }
    }
    for s in session::load_sessions() {
        if s.backend != Backend::Pi {
            continue;
        }
        if let Some(m) = s.model.clone().filter(|_| commands::agent_alive(&s.name)) {
            used.push((m, format!("session {}", s.display_title())));
        }
    }
    move |id| {
        let model = format!("{PROVIDER}/{id}");
        used.iter()
            .filter(|(m, _)| *m == model)
            .map(|(_, label)| label.clone())
            .collect()
    }
}

/// What changed, on one line; None when nothing did.
fn summary(c: &Changes) -> Option<String> {
    let mut parts = Vec::new();
    if !c.added.is_empty() {
        parts.push(format!("added {}", c.added.join(", ")));
    }
    if !c.updated.is_empty() {
        let list: Vec<String> = c
            .updated
            .iter()
            .map(|(id, fields)| format!("{id} ({})", fields.join(", ")))
            .collect();
        parts.push(format!("updated {}", list.join(", ")));
    }
    if !c.removed.is_empty() {
        parts.push(format!("removed {}", c.removed.join(", ")));
    }
    for (id, used_by) in &c.kept {
        parts.push(format!(
            "Sail withdrew {id}, still used by {}: pick another model",
            used_by.join(", ")
        ));
    }
    // It is typed into a session, where a newline would send it early.
    (!parts.is_empty()).then(|| parts.join("; ").replace(char::is_control, " "))
}

/// A day after the last success, and an hour after a failed try.
fn due(s: &State, now: u64) -> bool {
    now.saturating_sub(s.checked_at) >= CHECK_EVERY
        && now.saturating_sub(s.attempted_at) >= RETRY_AFTER
}

/// The default project's orchestrator, when its agent runs.
fn running_lead(db: &Db) -> Option<String> {
    lead::session(db, "default")
        .map(|s| s.name)
        .filter(|name| commands::agent_alive(name))
}

/// Whether a `tick` thread is running.
static RUNNING: AtomicBool = AtomicBool::new(false);

/// Clears `RUNNING` when the thread ends, also on a panic.
struct Running;

impl Drop for Running {
    fn drop(&mut self) {
        RUNNING.store(false, Ordering::SeqCst);
    }
}

/// Called by the watcher every 5 s: starts the daily sync when it is due,
/// and passes a waiting notice on once the default orchestrator runs.
pub fn tick(db: &Db, now: u64) {
    if RUNNING.load(Ordering::SeqCst) {
        return;
    }
    let state = load_state(&Files::real().state);
    let deliver = state.notice.is_some() && running_lead(db).is_some();
    if !due(&state, now) && !deliver {
        return;
    }
    RUNNING.store(true, Ordering::SeqCst);
    let running = Running;
    std::thread::spawn(move || {
        let _running = running;
        if let Err(e) = run(now) {
            log(&format!("sail models: {e}"));
        }
    });
}

/// The work of one `tick`, on its own thread.
fn run(now: u64) -> Result<(), String> {
    let files = Files::real();
    let lock = lead::lock("sail-models")?;
    let db = Db::open_default();
    let before = load_state(&files.state);
    if due(&before, now) {
        match refresh(&files, now, false, &fetch, &users_of(&db)) {
            Ok(Some(mut outcome)) => {
                outcome
                    .changes
                    .kept
                    .retain(|(id, _)| !before.kept.contains(id));
                if let Some(text) = summary(&outcome.changes) {
                    log(&format!("sail models: {text}"));
                    let mut state = load_state(&files.state);
                    state.notice = Some(match state.notice {
                        Some(old) => format!("{old}; {text}"),
                        None => text,
                    });
                    save_state(&files.state, &state)?;
                }
            }
            Ok(None) => {}
            Err(e) => log(&format!("sail models: {e}")),
        }
    }
    let mut state = load_state(&files.state);
    if state.notice.is_none() {
        return Ok(());
    }
    let Some(name) = running_lead(&db) else {
        return Ok(());
    };
    let text = state.notice.take().unwrap_or_default();
    // Cleared before sending, so a slow send is never repeated.
    save_state(&files.state, &state)?;
    drop(lock);
    commands::send_to_session(
        &name,
        &format!("[orchestra] Sail's model list changed: {text}. Tell Rohan in one line."),
    )
    .map_err(|e| format!("could not tell {name}: {e}"))
}

/// What `orchestra models refresh` prints.
fn report(o: &Outcome, dry_run: bool) -> String {
    let c = &o.changes;
    let mut lines: Vec<String> = Vec::new();
    lines.extend(c.added.iter().map(|id| format!("+ {id}")));
    lines.extend(
        c.updated
            .iter()
            .map(|(id, fields)| format!("~ {id}: {}", fields.join(", "))),
    );
    lines.extend(c.removed.iter().map(|id| format!("- {id}")));
    lines.extend(c.kept.iter().map(|(id, used_by)| {
        format!(
            "! {id}: withdrawn by Sail, still used by {}",
            used_by.join(", ")
        )
    }));
    if lines.is_empty() {
        lines.push("No changes.".into());
    }
    lines.extend(
        o.skipped
            .iter()
            .map(|(id, reason)| format!("  {id}: left out, {reason}")),
    );
    lines.extend(
        o.incomplete
            .iter()
            .map(|id| format!("  {id}: left out, Sail gave incomplete data")),
    );
    if dry_run {
        lines.push("Nothing was written.".into());
    }
    lines.join("\n")
}

/// `orchestra models [refresh [--dry-run]]`. Sets no notice: the person
/// who ran it sees the output.
pub fn run_cli(args: &[String]) -> Result<(), String> {
    let files = Files::real();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let dry_run = match args[..] {
        [] => {
            let s = load_state(&files.state);
            let checked = match s.checked_at {
                0 => "never".to_string(),
                t => lead::utc_time(t),
            };
            println!("Last checked: {checked}");
            if let Some(e) = &s.error {
                println!("Last error: {e}");
            }
            println!("Models from Sail: {}", s.synced.len());
            println!("{USAGE}");
            return Ok(());
        }
        ["refresh"] => false,
        ["refresh", "--dry-run"] => true,
        _ => return Err(USAGE.into()),
    };
    let _lock = lead::lock("sail-models")?;
    let users = users_of(&Db::open_default());
    match refresh(&files, session::unix_now(), dry_run, &fetch, &users)? {
        Some(outcome) => println!("{}", report(&outcome, dry_run)),
        None => println!("No sail provider in {}.", files.models.display()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    /// A model as Sail's API returns it.
    fn item(id: &str) -> Value {
        json!({
            "id": id,
            "object": "model",
            "context_length": 200000,
            "max_completion_tokens": 64000,
            "input_modalities": ["text", "image", "video"],
            "reasoning": {"default_enabled": true},
            "supports_tools": true,
            "service_tiers": ["asap", "flex"],
            "pricing_usd_per_million_tokens": {
                "asap": {"input": 0.9, "output": 2.7, "cached_input": 0.03},
                "flex": {"input": 0.4, "output": 1.2, "cached_input": 0.01},
            },
        })
    }

    fn body(items: &[Value]) -> String {
        json!({"object": "list", "data": items}).to_string()
    }

    /// A models.json with another provider before `sail`, whose keys are
    /// not in alphabetical order.
    fn models_json(models: Value) -> String {
        let doc = json!({
            "providers": {
                "vllm": {"baseUrl": "http://localhost/v1", "models": [{"id": "z", "a": 1}]},
                PROVIDER: {
                    "baseUrl": "https://sail.invalid/v1",
                    "apiKey": "!printf %s \"$SAIL_API_KEY\"",
                    "api": "openai-completions",
                    "headers": {"X-Sail-Service-Tier": "asap"},
                    "compat": {"supportsStore": false},
                    "models": models,
                },
            },
            "another": true,
        });
        serde_json::to_string_pretty(&doc).unwrap()
    }

    struct Env {
        dir: tempfile::TempDir,
        files: Files,
    }

    impl Env {
        fn new(models: Value) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let files = Files {
                models: dir.path().join("models.json"),
                state: dir.path().join("state/sail-models.json"),
            };
            std::fs::write(&files.models, models_json(models)).unwrap();
            Self { dir, files }
        }

        fn text(&self) -> String {
            std::fs::read_to_string(&self.files.models).unwrap()
        }

        fn doc(&self) -> Value {
            serde_json::from_str(&self.text()).unwrap()
        }

        fn models(&self) -> Vec<Value> {
            let list = &self.doc()["providers"][PROVIDER]["models"];
            list.as_array().unwrap().clone()
        }

        fn ids(&self) -> Vec<String> {
            let id = |m: &Value| m["id"].as_str().unwrap().to_string();
            self.models().iter().map(id).collect()
        }

        fn model(&self, id: &str) -> Value {
            self.models().into_iter().find(|m| m["id"] == id).unwrap()
        }

        /// Edit the sail provider by hand.
        fn edit(&self, f: impl Fn(&mut Vec<Value>)) {
            let mut doc = self.doc();
            f(doc["providers"][PROVIDER]["models"].as_array_mut().unwrap());
            let text = serde_json::to_string_pretty(&doc).unwrap();
            std::fs::write(&self.files.models, text).unwrap();
        }

        fn backup(&self) -> PathBuf {
            self.dir.path().join("models.json.orchestra-backup")
        }

        fn try_sync(&self, reply: Result<String, String>) -> Result<Option<Outcome>, String> {
            refresh(&self.files, 5, false, &|_| reply.clone(), &|_| vec![])
        }

        fn sync(&self, items: &[Value]) -> Changes {
            self.sync_used(items, &[])
        }

        /// A sync while `users` use every model.
        fn sync_used(&self, items: &[Value], users: &[&str]) -> Changes {
            let users: Vec<String> = users.iter().map(|u| u.to_string()).collect();
            let fetch = |_: &Value| Ok(body(items));
            refresh(&self.files, 5, false, &fetch, &|_| users.clone())
                .unwrap()
                .unwrap()
                .changes
        }
    }

    #[test]
    fn parse_maps_every_field() {
        let reply = body(&[item("Amazon-FMR/Ergo-2")]);
        let got = parse_offers(&reply, "flex").unwrap();
        assert!(got.skipped.is_empty());
        assert_eq!(got.offers.len(), 1);
        let entry = got.offers[0].entry.as_ref().unwrap();
        // As text: the key order counts too.
        assert_eq!(
            entry.to_string(),
            r#"{"id":"Amazon-FMR/Ergo-2","name":"Ergo 2","reasoning":true,"input":["text","image"],"contextWindow":200000,"maxTokens":64000,"cost":{"input":0.4,"output":1.2,"cacheRead":0.01,"cacheWrite":0}}"#
        );
    }

    #[test]
    fn flex_only_and_toolless_models_are_skipped() {
        let mut flex = item("a/flex");
        flex["service_tiers"] = json!(["flex"]);
        let mut toolless = item("a/toolless");
        toolless["supports_tools"] = json!(false);
        let reply = body(&[flex.clone(), toolless, item("a/ok"), item("a/ok")]);
        let got = parse_offers(&reply, "asap").unwrap();
        let ids: Vec<&str> = got.offers.iter().map(|o| o.id.as_str()).collect();
        assert_eq!(ids, ["a/ok"], "and a repeated id counts once");
        assert_eq!(
            got.skipped,
            [
                ("a/flex".into(), "not sold on the asap tier".into()),
                ("a/toolless".into(), "does not support tools".into()),
            ]
        );
        assert_eq!(
            parse_offers(&body(&[flex]), "asap").unwrap_err(),
            "Sail's reply has no usable model"
        );
    }

    #[test]
    fn incomplete_new_model_is_not_added() {
        let env = Env::new(json!([]));
        let mut bad = item("a/bad");
        bad["pricing_usd_per_million_tokens"] = json!({});
        let out = env.try_sync(Ok(body(&[bad, item("a/ok")]))).unwrap();
        assert_eq!(out.unwrap().incomplete, ["a/bad"]);
        assert_eq!(env.ids(), ["a/ok"]);
    }

    #[test]
    fn bad_replies_keep_the_file() {
        let env = Env::new(json!([{"id": "a/old"}]));
        let before = env.text();
        let cases = [
            (Ok("<html>secret</html>"), "Sail's reply is not JSON"),
            (Ok("{}"), "Sail's reply has no model list"),
            (Ok(r#"{"data":[]}"#), "Sail's reply has no model list"),
            (
                Ok(r#"{"data":[{"object":"model"}]}"#),
                "Sail's reply has a model without an id",
            ),
            (Err("Sail request failed: x"), "Sail request failed: x"),
        ];
        for (reply, want) in cases {
            let reply = reply.map(str::to_string).map_err(str::to_string);
            assert_eq!(env.try_sync(reply).unwrap_err(), want);
            assert_eq!(env.text(), before);
            assert!(!env.backup().exists());
            let state = load_state(&env.files.state);
            assert_eq!(state.error.as_deref(), Some(want));
            assert_eq!((state.attempted_at, state.checked_at), (5, 0));
        }
    }

    #[test]
    fn adds_new_models_and_touches_nothing_else() {
        let env = Env::new(json!([{"id": "a/old", "name": "Old", "x": 1}]));
        let before = env.text();
        let mode = std::fs::Permissions::from_mode(0o600);
        std::fs::set_permissions(&env.files.models, mode).unwrap();
        let changes = env.sync(&[item("a/old"), item("a/new")]);
        assert_eq!(changes.added, ["a/new"]);
        assert_eq!(env.ids(), ["a/old", "a/new"]);
        // With the old list put back, the text is as before: the other
        // keys, their values and their order are untouched.
        let old: Value = serde_json::from_str(&before).unwrap();
        let mut doc = env.doc();
        doc["providers"][PROVIDER]["models"] = old["providers"][PROVIDER]["models"].clone();
        assert_eq!(serde_json::to_string_pretty(&doc).unwrap(), before);
        assert_eq!(std::fs::read_to_string(env.backup()).unwrap(), before);
        for f in [&env.files.models, &env.backup()] {
            assert_eq!(std::fs::metadata(f).unwrap().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn first_sync_keeps_hand_written_names() {
        let env = Env::new(json!([{"id": "a/one", "name": "My One"}]));
        let changes = env.sync(&[item("a/one")]);
        assert!(changes.updated.is_empty());
        assert_eq!(env.model("a/one")["name"], "My One");
        assert_eq!(env.model("a/one")["maxTokens"], 64000, "a missing field");
    }

    #[test]
    fn price_change_updates_unless_hand_edited() {
        let env = Env::new(json!([]));
        env.sync(&[item("a/one"), item("a/two")]);
        env.edit(|models| models[1]["cost"]["input"] = json!(7));
        let mut items = [item("a/one"), item("a/two")];
        for m in &mut items {
            m["pricing_usd_per_million_tokens"]["asap"]["input"] = json!(1.5);
        }
        let changes = env.sync(&items);
        assert_eq!(changes.updated, [("a/one".into(), vec!["cost".into()])]);
        assert_eq!(summary(&changes).unwrap(), "updated a/one (cost)");
        assert_eq!(env.model("a/one")["cost"]["input"], 1.5);
        assert_eq!(env.model("a/two")["cost"]["input"], 7);
    }

    #[test]
    fn hand_deleted_model_stays_deleted() {
        let env = Env::new(json!([]));
        let items = [item("a/one"), item("a/two")];
        env.sync(&items);
        env.edit(|models| drop(models.remove(0)));
        for _ in 0..2 {
            assert!(env.sync(&items).added.is_empty());
            assert_eq!(env.ids(), ["a/two"]);
        }
    }

    #[test]
    fn hand_added_model_stays() {
        let env = Env::new(json!([{"id": "me/lora"}, {"name": "no id"}]));
        for _ in 0..2 {
            assert!(env.sync(&[item("a/one")]).removed.is_empty());
        }
        let models = env.models();
        assert_eq!(models[0], json!({"id": "me/lora"}));
        assert_eq!(models[1], json!({"name": "no id"}));
        assert_eq!(models.len(), 3);
    }

    #[test]
    fn withdrawn_model_removed_or_kept_when_used() {
        let env = Env::new(json!([]));
        env.sync(&[item("a/one"), item("a/two")]);
        let changes = env.sync(&[item("a/one")]);
        assert_eq!(changes.removed, ["a/two"]);
        assert_eq!(env.ids(), ["a/one"]);

        let changes = env.sync_used(&[item("a/three")], &["the Plan phase default"]);
        assert!(changes.removed.is_empty());
        assert_eq!(
            summary(&changes).unwrap(),
            "added a/three; Sail withdrew a/one, still used by the Plan phase default: \
             pick another model"
        );
        assert_eq!(env.ids(), ["a/one", "a/three"]);
        assert_eq!(load_state(&env.files.state).kept, ["a/one"]);

        assert_eq!(env.sync(&[item("a/three")]).removed, ["a/one"]);
        assert_eq!(env.ids(), ["a/three"]);
        assert!(load_state(&env.files.state).kept.is_empty());
    }

    #[test]
    fn second_sync_writes_nothing() {
        let env = Env::new(json!([]));
        env.sync(&[item("a/one")]);
        // The same numbers, spelled as another program would.
        env.edit(|models| models[0]["contextWindow"] = json!(200000.0));
        let stat = || {
            let m = std::fs::metadata(&env.files.models).unwrap();
            (m.ino(), m.modified().unwrap())
        };
        let before = (env.text(), stat());
        assert_eq!(summary(&env.sync(&[item("a/one")])), None);
        assert_eq!((env.text(), stat()), before);
    }

    #[test]
    fn dry_run_writes_nothing() {
        let env = Env::new(json!([]));
        let before = env.text();
        let fetch = |_: &Value| Ok(body(&[item("a/one")]));
        let out = refresh(&env.files, 5, true, &fetch, &|_| vec![]).unwrap();
        let text = report(&out.unwrap(), true);
        assert_eq!(text, "+ a/one\nNothing was written.");
        let fail = |_: &Value| Err("x".to_string());
        refresh(&env.files, 5, true, &fail, &|_| vec![]).unwrap_err();
        assert_eq!(env.text(), before);
        assert!(!env.backup().exists());
        assert!(!env.files.state.exists());
    }

    #[test]
    fn no_sail_provider_is_none() {
        let env = Env::new(json!([]));
        let fetch = |_: &Value| -> Result<String, String> { panic!("no request") };
        std::fs::write(&env.files.models, r#"{"providers":{}}"#).unwrap();
        let run = |now| refresh(&env.files, now, false, &fetch, &|_| vec![]).unwrap();
        assert!(run(5).is_none());
        std::fs::remove_file(&env.files.models).unwrap();
        assert!(run(6).is_none());
        let state = load_state(&env.files.state);
        assert_eq!((state.checked_at, state.attempted_at), (6, 6));
        assert!(!env.files.models.exists());
    }

    #[test]
    fn due_after_a_day_and_retry_after_an_hour() {
        let now = 10 * CHECK_EVERY;
        let at = |checked_at, attempted_at| State {
            checked_at,
            attempted_at,
            ..State::default()
        };
        assert!(due(&State::default(), now));
        let day_ago = now - CHECK_EVERY;
        assert!(due(&at(day_ago, day_ago), now));
        assert!(!due(&at(day_ago + 1, day_ago + 1), now));
        assert!(!due(&at(day_ago, now - RETRY_AFTER + 1), now));
        assert!(due(&at(day_ago, now - RETRY_AFTER), now));
        assert!(!due(&at(now + 9, now + 9), now), "the clock went back");
    }

    #[test]
    fn resolve_values() {
        assert_eq!(resolve("!printf abc").unwrap(), "abc");
        assert_eq!(resolve("!exit 3").unwrap_err(), "the key command failed");
        assert_eq!(resolve("literal").unwrap(), "literal");
        for v in ["$ORCH_TEST_UNSET", "${ORCH_TEST_UNSET}"] {
            assert_eq!(resolve(v).unwrap_err(), "ORCH_TEST_UNSET is not set");
        }
        for v in ["a$b", "$", "${a", "$a$b"] {
            assert_eq!(resolve(v).unwrap_err(), "unsupported value syntax");
        }
        assert_eq!(tier(&json!({})).unwrap(), "asap");
        let headers = json!({"headers": {"x-sail-service-tier": "flex"}});
        assert_eq!(tier(&headers).unwrap(), "flex");
    }

    #[test]
    fn symlinked_models_json_stays_a_symlink() {
        let env = Env::new(json!([]));
        let target = env.dir.path().join("dotfiles.json");
        std::fs::rename(&env.files.models, &target).unwrap();
        std::os::unix::fs::symlink(&target, &env.files.models).unwrap();
        env.sync(&[item("a/one")]);
        assert_eq!(std::fs::read_link(&env.files.models).unwrap(), target);
        assert!(std::fs::read_to_string(&target).unwrap().contains("a/one"));
    }
}
