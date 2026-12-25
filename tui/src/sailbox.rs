// sailbox.rs — A small client for Sail's Sailbox API
// (https://docs.sailresearch.com/sailboxes-http-api.md), over `curl`.
//
// The API key and every body go to curl on stdin or in a private file, never
// in its arguments, where `ps` shows them. No error text contains the key.
//
// Tests must not reach Sail: with ORCHESTRA_TEST=1 a call is refused unless
// ORCHESTRA_SAIL_API names a server (`real` for Sail's own).

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::{paths, repo};

const BOXES: &str = "https://sailbox-api.sailresearch.com/v1";
const APPS: &str = "https://api.sailresearch.com/v1";
const API_ENV: &str = "ORCHESTRA_SAIL_API";

/// Seconds for a call that only reads or changes a record.
const QUICK: u64 = 60;
/// Seconds for a create, which waits for a machine.
const CREATE: u64 = 300;
const TRIES: u32 = 3;
/// curl refuses very long config lines; a longer body goes in a file.
const MAX_INLINE_BODY: usize = 60_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SailError {
    /// The HTTP status; 0 when there was no answer.
    pub status: u16,
    pub text: String,
}

impl SailError {
    fn new(status: u16, text: impl Into<String>) -> Self {
        let text = text.into();
        Self { status, text }
    }

    /// No answer came: no network, or Sail is down.
    pub fn unreachable(&self) -> bool {
        self.status == 0
    }

    /// Sail does not know this box.
    pub fn not_found(&self) -> bool {
        self.status == 404
    }
}

impl std::fmt::Display for SailError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl From<SailError> for String {
    fn from(e: SailError) -> String {
        e.text
    }
}

pub type Result<T> = std::result::Result<T, SailError>;

/// What a new Sailbox is made of.
#[derive(Debug, Clone)]
pub struct NewBox {
    pub app_id: String,
    pub name: String,
    /// Your own id for it: a create with the id of a live box returns that box.
    pub external_id: String,
    /// `BASE_IMAGE_DEBIAN` or `BASE_IMAGE_DEVBOX`.
    pub image: &'static str,
    /// The smallest limits by default: 1 vCPU, 2 GiB, 8 GiB.
    pub vcpus: u32,
    pub memory_gib: u32,
    pub disk_gib: u32,
    /// Seconds without work before it sleeps; `None`: it never sleeps by itself.
    pub sleep_after: Option<u32>,
    /// Seconds without work (sleep counts) before Sail terminates it.
    pub terminate_after_idle: Option<u32>,
    /// Ports published over HTTPS from the start.
    pub http_ports: Vec<u16>,
}

impl NewBox {
    pub fn new(app_id: &str, name: &str, external_id: &str) -> Self {
        Self {
            app_id: app_id.into(),
            name: name.into(),
            external_id: external_id.into(),
            image: "BASE_IMAGE_DEBIAN",
            vcpus: 1,
            memory_gib: 2,
            disk_gib: 8,
            sleep_after: Some(30),
            terminate_after_idle: None,
            http_ports: Vec::new(),
        }
    }

    fn body(&self) -> Value {
        let mut b = json!({
            "app_id": self.app_id,
            "name": self.name,
            "external_id": self.external_id,
            "image": {"base": self.image},
            "vcpu_count": self.vcpus,
            "memory_limit_gib": self.memory_gib,
            "state_disk_limit_gib": self.disk_gib,
            // Others in the organisation cannot operate it.
            "visibility": "private",
            "auto_sleep": match self.sleep_after {
                Some(s) => json!({"automatic": true, "min_seconds_before_sleep": s}),
                None => json!({"automatic": false}),
            },
        });
        if let Some(s) = self.terminate_after_idle {
            b["terminate_after_idle_seconds"] = json!(s);
        }
        if !self.http_ports.is_empty() {
            b["ingress_ports"] = self
                .http_ports
                .iter()
                .map(|p| json!({"guest_port": p, "protocol": "http"}))
                .collect();
        }
        b
    }
}

/// A Sailbox as Sail describes it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BoxInfo {
    pub id: String,
    pub name: String,
    pub app_id: String,
    pub external_id: String,
    /// creating, running, pausing, paused, sleeping, resuming, terminating,
    /// terminated or failed; new values can appear.
    pub status: String,
    pub error: String,
    /// Unix seconds; 0 when Sail did not say.
    pub created_at: u64,
}

impl BoxInfo {
    fn from(v: &Value) -> Self {
        let s = |k: &str| v[k].as_str().unwrap_or_default().to_string();
        Self {
            id: s("sailbox_id"),
            name: s("name"),
            app_id: s("app_id"),
            external_id: s("external_id"),
            status: s("status"),
            error: s("error_message"),
            created_at: unix_time(&v["created_at"]),
        }
    }

    /// It ended for good.
    pub fn ended(&self) -> bool {
        matches!(
            self.status.as_str(),
            "terminating" | "terminated" | "failed"
        )
    }
}

/// A time as RFC 3339 text or unix seconds.
fn unix_time(v: &Value) -> u64 {
    v.as_u64().unwrap_or_else(|| {
        v.as_str()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map_or(0, |t| t.timestamp().max(0) as u64)
    })
}

/// How a command in a box ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExecOut {
    pub code: i64,
    pub stdout: String,
    pub stderr: String,
}

enum Body<'a> {
    None,
    Json(&'a Value),
    File(&'a Path),
}

/// A connection to Sail with the key of ~/.orchestra/env.
pub struct Sail {
    key: String,
    boxes: String,
    apps: String,
}

impl Sail {
    pub fn open() -> Result<Self> {
        let refuse = |text: &str| SailError::new(0, text);
        let api = std::env::var(API_ENV).ok().filter(|s| !s.is_empty());
        let (boxes, apps) = match api.as_deref().filter(|_| crate::tmux::test_mode()) {
            Some("real") => (BOXES, APPS),
            Some(url) => (url, url),
            None if crate::tmux::test_mode() => {
                return Err(refuse(
                    "a test must name a Sail server in ORCHESTRA_SAIL_API",
                ))
            }
            None => (BOXES, APPS),
        };
        let key = api_key().ok_or_else(|| refuse("SAIL_API_KEY is not in ~/.orchestra/env"))?;
        if key.contains(|c: char| c == '"' || c == '\\' || c.is_control()) {
            return Err(refuse("the Sail API key has unexpected characters"));
        }
        Ok(Self {
            key,
            boxes: boxes.trim_end_matches('/').into(),
            apps: apps.trim_end_matches('/').into(),
        })
    }

    /// The id of the app `name`, made if it does not exist.
    pub fn app_id(&self, name: &str) -> Result<String> {
        let url = format!("{}/apps/find", self.apps);
        let body = json!({"name": name, "mint_if_missing": true});
        let v = self.retried("POST", &url, &Body::Json(&body), None, QUICK)?;
        v["id"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| SailError::new(200, "Sail gave no app id"))
    }

    /// Make a box and wait until it runs. `attempt` is the idempotency key:
    /// the same one returns the first answer again. An existing live box with
    /// the same external id is returned as it is, perhaps asleep.
    pub fn create(&self, new: &NewBox, attempt: &str) -> Result<BoxInfo> {
        let url = format!("{}/sailboxes", self.boxes);
        let body = new.body();
        let v = self.retried("POST", &url, &Body::Json(&body), Some(attempt), CREATE)?;
        let mut info = BoxInfo::from(&v);
        if info.id.is_empty() {
            return Err(SailError::new(200, "Sail gave no Sailbox id"));
        }
        let until = Instant::now() + Duration::from_secs(CREATE);
        while info.status == "creating" && Instant::now() < until {
            std::thread::sleep(Duration::from_secs(1));
            info = self.get(&info.id)?;
        }
        if info.ended() {
            let why = format!("the Sailbox did not start: {}", info.error);
            return Err(SailError::new(200, why));
        }
        Ok(info)
    }

    pub fn get(&self, id: &str) -> Result<BoxInfo> {
        self.retried("GET", &self.at(id, ""), &Body::None, None, QUICK)
            .map(|v| BoxInfo::from(&v))
    }

    /// Every box of the app that has not ended.
    pub fn list(&self, app_id: &str) -> Result<Vec<BoxInfo>> {
        let mut all: Vec<BoxInfo> = Vec::new();
        for page in 0..50 {
            let url = format!(
                "{}/sailboxes?app={app_id}&exclude_status=terminating,terminated&order=newest_created&limit=100&offset={}",
                self.boxes,
                page * 100
            );
            let v = self.retried("GET", &url, &Body::None, None, QUICK)?;
            let data = v["data"]
                .as_array()
                .ok_or_else(|| SailError::new(200, "Sail gave no list of Sailboxes"))?;
            all.extend(data.iter().map(BoxInfo::from));
            if v["has_more"] != true {
                break;
            }
        }
        Ok(all)
    }

    /// End the box for good. One that is already gone counts as ended.
    pub fn terminate(&self, id: &str) -> Result<()> {
        let url = self.at(id, "/terminate?wait=false");
        match self.retried("POST", &url, &Body::None, None, QUICK) {
            Err(e) if !e.not_found() => Err(e),
            _ => Ok(()),
        }
    }

    /// Wake a sleeping or paused box, and wait until it runs.
    pub fn resume(&self, id: &str) -> Result<()> {
        let url = self.at(id, "/resume");
        let v = self.retried("POST", &url, &Body::None, None, CREATE)?;
        match v["resume_state"].as_str() {
            Some("terminal_unavailable") => Err(SailError::new(
                404,
                format!(
                    "the Sailbox cannot come back: {}",
                    v["error_message"].as_str().unwrap_or("no reason given")
                ),
            )),
            _ => Ok(()),
        }
    }

    /// Put the box to sleep now. Traffic, a command or `resume` wakes it.
    #[allow(dead_code)] // for remote agents (task "Remote agents on Sailboxes")
    pub fn sleep(&self, id: &str) -> Result<()> {
        self.retried("POST", &self.at(id, "/sleep"), &Body::None, None, CREATE)
            .map(|_| ())
    }

    /// Run a program in the box as root, `args` being passed as they are, for
    /// at most `secs` seconds. Wakes the box. An exit code other than 0 is
    /// not an error here.
    pub fn exec(&self, id: &str, args: &[&str], secs: u64) -> Result<ExecOut> {
        let body = json!({"command": args, "timeout": secs});
        let url = self.at(id, "/exec");
        let text = self.call("POST", &url, &Body::Json(&body), None, secs + 30)?;
        exec_result(&text)
    }

    /// `exec` of a shell script; an exit code other than 0 is an error.
    pub fn sh(&self, id: &str, script: &str, secs: u64) -> Result<String> {
        let out = self.exec(id, &["sh", "-c", script], secs)?;
        if out.code == 0 {
            return Ok(out.stdout);
        }
        let said: Vec<&str> = out.stderr.trim().lines().rev().take(3).collect();
        let said: Vec<&str> = said.into_iter().rev().collect();
        Err(SailError::new(
            200,
            format!("a command in the Sailbox failed: {}", said.join(" ")),
        ))
    }

    /// Copy the file `from` to the absolute path `to` in the box; missing
    /// directories are made. `mode` such as 0o644.
    pub fn put_file(&self, id: &str, from: &Path, to: &str, mode: u32) -> Result<()> {
        let url = self.at(id, &format!("/files?path={}&mode={mode}", encode(to)));
        self.retried("PUT", &url, &Body::File(from), None, 180)
            .map(|_| ())
    }

    /// Publish `port` over HTTPS and wait at most `secs` for its address.
    #[allow(dead_code)] // for remote agents (task "Remote agents on Sailboxes")
    pub fn expose(&self, id: &str, port: u16, secs: u64) -> Result<String> {
        let body = json!({"guest_port": port, "protocol": "http"});
        let url = self.at(id, "/listeners");
        let v = self.retried("POST", &url, &Body::Json(&body), None, QUICK)?;
        match v["public_url"].as_str().filter(|u| !u.is_empty()) {
            Some(u) => Ok(u.trim_end_matches('/').to_string()),
            None => self.address(id, port, secs),
        }
    }

    /// The HTTPS address of a published port, waiting at most `secs` until
    /// Sail routes to it.
    pub fn address(&self, id: &str, port: u16, secs: u64) -> Result<String> {
        let until = Instant::now() + Duration::from_secs(secs);
        loop {
            let url = self.at(id, &format!("/listeners/{port}"));
            let v = self.retried("GET", &url, &Body::None, None, QUICK)?;
            let address = v["public_url"].as_str().unwrap_or_default();
            if !address.is_empty() && v["route_status"] != "LISTENER_ROUTE_STATUS_PENDING" {
                return Ok(address.trim_end_matches('/').to_string());
            }
            if Instant::now() >= until {
                return Err(SailError::new(0, "Sail gave no address for the port"));
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    /// What the box has cost this month, in billionths of a dollar. An
    /// estimate that lags a few minutes.
    #[allow(dead_code)] // for remote agents (task "Remote agents on Sailboxes")
    pub fn cost_nanos(&self, id: &str) -> Result<u64> {
        let url = format!("{}/sailboxes/spend?sailbox_id={id}&limit=0", self.boxes);
        let v = self.retried("GET", &url, &Body::None, None, QUICK)?;
        Ok(v["cost_usd_nanos"].as_u64().unwrap_or(0))
    }

    fn at(&self, id: &str, rest: &str) -> String {
        format!("{}/sailboxes/{}{rest}", self.boxes, encode(id))
    }

    /// `call` for JSON, tried again when Sail was busy or did not answer.
    fn retried(
        &self,
        method: &str,
        url: &str,
        body: &Body,
        idem: Option<&str>,
        secs: u64,
    ) -> Result<Value> {
        let mut tries = 0;
        loop {
            tries += 1;
            match self.call(method, url, body, idem, secs) {
                Ok(text) if text.trim().is_empty() => return Ok(json!({})),
                Ok(text) => {
                    return serde_json::from_str(&text)
                        .map_err(|_| SailError::new(200, "Sail's answer is not JSON"))
                }
                Err(e) if tries < TRIES && matches!(e.status, 0 | 429 | 500 | 502 | 503 | 504) => {
                    std::thread::sleep(Duration::from_secs(u64::from(tries) * 2 - 1));
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// One request; the body of a 2xx answer.
    fn call(
        &self,
        method: &str,
        url: &str,
        body: &Body,
        idem: Option<&str>,
        secs: u64,
    ) -> Result<String> {
        let failed = |e: String| SailError::new(0, e);
        let mut config = format!(
            "url = {}\nrequest = {method}\nmax-time = {secs}\nconnect-timeout = 15\n\
             header = {}\nwrite-out = \"\\n%{{http_code}}\"\n",
            quoted(url),
            quoted(&format!("Authorization: Bearer {}", self.key)),
        );
        if let Some(k) = idem {
            config += &format!("header = {}\n", quoted(&format!("Idempotency-Key: {k}")));
        }
        // Lives until curl has read it.
        let mut held: Option<Private> = None;
        match body {
            Body::None if method == "GET" => {}
            Body::None => config += "data-binary = \"\"\n",
            Body::File(p) => {
                config += "header = \"Content-Type: application/octet-stream\"\n";
                config += &format!("upload-file = {}\n", quoted(&p.to_string_lossy()));
            }
            Body::Json(v) => {
                config += "header = \"Content-Type: application/json\"\n";
                let text = v.to_string();
                if text.len() <= MAX_INLINE_BODY {
                    config += &format!("data-binary = {}\n", quoted(&text));
                } else {
                    let f = Private::new(text.as_bytes()).map_err(|e| failed(e.to_string()))?;
                    let from = format!("@{}", f.0.to_string_lossy());
                    config += &format!("data-binary = {}\n", quoted(&from));
                    held = Some(f);
                }
            }
        }
        let mut child = Command::new("curl")
            .args(["-q", "-sS", "-K", "-"])
            .env_remove("SAIL_API_KEY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| failed(format!("failed to run curl: {e}")))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(config.as_bytes());
        }
        let out = child
            .wait_with_output()
            .map_err(|e| failed(format!("curl failed: {e}")))?;
        drop(held);
        let text = String::from_utf8_lossy(&out.stdout);
        let (answer, status) = text.rsplit_once('\n').unwrap_or(("", "0"));
        let status: u16 = status.trim().parse().unwrap_or(0);
        if !out.status.success() {
            let said = String::from_utf8_lossy(&out.stderr);
            let line = said.lines().next().unwrap_or("no answer").trim();
            return Err(failed(self.clean(&format!("cannot reach Sail: {line}"))));
        }
        if (200..300).contains(&status) {
            return Ok(answer.to_string());
        }
        Err(SailError::new(
            status,
            self.clean(&error_text(status, answer)),
        ))
    }

    /// `text` without the key, should an answer repeat it.
    fn clean(&self, text: &str) -> String {
        text.replace(&self.key, "***")
    }
}

/// The body at `url` when it answers 200 within `secs` seconds. The address may
/// hold a secret: it stays out of curl's arguments and out of every error.
pub fn fetch(url: &str, secs: u64) -> Option<String> {
    let mut child = Command::new("curl")
        .args(["-q", "-s", "-f", "-K", "-"])
        .env_remove("SAIL_API_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(format!("url = {}\nmax-time = {secs}\n", quoted(url)).as_bytes());
    }
    let out = child.wait_with_output().ok()?;
    (out.status.success()).then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The key as the env file has it now; a value that needs a shell comes from
/// this process, which loaded the file at its start.
fn api_key() -> Option<String> {
    let text = std::fs::read_to_string(paths::env_file()).unwrap_or_default();
    repo::env_file_entries(&text)
        .into_iter()
        .rev()
        .find(|(k, v)| k == "SAIL_API_KEY" && !v.contains(['$', '`', '#']))
        .map(|(_, v)| v)
        .or_else(|| std::env::var("SAIL_API_KEY").ok())
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
}

/// A file only this user can read, removed when dropped.
struct Private(std::path::PathBuf);

impl Private {
    fn new(bytes: &[u8]) -> std::io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let path = std::env::temp_dir().join(format!("orchestra-{}", uuid::Uuid::new_v4()));
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        let held = Self(path);
        f.write_all(bytes)?;
        Ok(held)
    }
}

impl Drop for Private {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A value in a curl config file.
fn quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Percent-encode a query value or path segment.
pub(crate) fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn error_text(status: u16, body: &str) -> String {
    let said = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v["error"]["message"].as_str().map(str::to_string));
    match said {
        Some(m) => format!("Sail answered {status}: {m}"),
        None => format!("Sail answered {status}"),
    }
}

/// The result in an exec's stream of events, one JSON object a line.
fn exec_result(text: &str) -> Result<ExecOut> {
    let mut out = ExecOut::default();
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let mut ended = false;
    for e in text
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
    {
        let data = || unbase64(e["data"].as_str().unwrap_or_default());
        match e["type"].as_str() {
            Some("stdout") => stdout.extend(data()),
            Some("stderr") => stderr.extend(data()),
            Some("exit") => {
                ended = true;
                out.code = e["return_code"].as_i64().unwrap_or(-1);
            }
            Some("error") => {
                let why = e["message"].as_str().or(e["error_code"].as_str());
                let why = why.unwrap_or("no reason given");
                return Err(SailError::new(
                    200,
                    format!("a command in the Sailbox failed: {why}"),
                ));
            }
            _ => {}
        }
    }
    if !ended {
        return Err(SailError::new(
            200,
            "the connection ended before the command in the Sailbox did",
        ));
    }
    out.stdout = String::from_utf8_lossy(&stdout).into_owned();
    out.stderr = String::from_utf8_lossy(&stderr).into_owned();
    Ok(out)
}

/// Standard base64; characters outside its alphabet are skipped.
fn unbase64(s: &str) -> Vec<u8> {
    let (mut bits, mut n, mut out) = (0u32, 0, Vec::with_capacity(s.len() / 4 * 3));
    for b in s.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => continue,
        };
        bits = bits << 6 | u32::from(v);
        n += 6;
        if n >= 8 {
            n -= 8;
            out.push((bits >> n) as u8);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_test_cannot_reach_sail() {
        // No test sets the variable in this process.
        assert!(Sail::open().is_err());
    }

    #[test]
    fn base64_round_trips() {
        for plain in ["", "f", "fo", "foo", "output\n", "é€"] {
            let encoded = crate::selection::base64(plain.as_bytes());
            assert_eq!(unbase64(&encoded), plain.as_bytes());
        }
    }

    #[test]
    fn exec_streams_are_put_together() {
        let text = "{\"type\":\"started\",\"exec_request_id\":\"e\"}\n\
            {\"type\":\"stdout\",\"data\":\"b3V0cHV0\",\"seq\":1}\n\
            {\"type\":\"heartbeat\"}\n\
            {\"type\":\"stderr\",\"data\":\"ZXJyb3I=\",\"seq\":1}\n\
            {\"type\":\"exit\",\"status\":\"failed\",\"return_code\":3}\n";
        let out = exec_result(text).unwrap();
        assert_eq!(
            (out.code, &*out.stdout, &*out.stderr),
            (3, "output", "error")
        );
        assert!(exec_result("{\"type\":\"started\"}\n").is_err());
        let e = exec_result("{\"type\":\"error\",\"error_code\":\"unavailable\"}\n").unwrap_err();
        assert!(e.text.contains("unavailable"));
    }

    #[test]
    fn curl_config_values_are_quoted() {
        assert_eq!(quoted("a\"b\\c\nd"), "\"a\\\"b\\\\c\\nd\"");
        assert_eq!(encode("/srv/a b?.html"), "%2Fsrv%2Fa%20b%3F.html");
    }

    #[test]
    fn a_new_box_is_private_and_small() {
        let mut n = NewBox::new("app_1", "m-artifact-x", "m-artifact-x");
        n.terminate_after_idle = Some(60);
        n.http_ports = vec![8080];
        let b = n.body();
        assert_eq!(b["visibility"], "private");
        assert_eq!(b["vcpu_count"], 1);
        assert_eq!(b["auto_sleep"]["min_seconds_before_sleep"], 30);
        assert_eq!(b["terminate_after_idle_seconds"], 60);
        assert_eq!(b["ingress_ports"][0]["guest_port"], 8080);
    }

    #[test]
    fn box_info_reads_sails_answer() {
        let v = json!({"sailbox_id": "sb_1", "name": "n", "status": "sleeping",
            "external_id": null, "created_at": "2026-07-20T18:04:19.262Z"});
        let b = BoxInfo::from(&v);
        assert_eq!((b.id.as_str(), b.external_id.as_str()), ("sb_1", ""));
        assert_eq!(b.created_at, 1784570659);
        assert!(!b.ended());
    }

    #[test]
    fn errors_quote_sail_but_never_the_key() {
        let s = Sail {
            key: "sk_secret".into(),
            boxes: String::new(),
            apps: String::new(),
        };
        let body = r#"{"error":{"message":"bad key sk_secret"}}"#;
        assert_eq!(
            s.clean(&error_text(401, body)),
            "Sail answered 401: bad key ***"
        );
        assert_eq!(error_text(502, "<html>"), "Sail answered 502");
    }
}
