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
    /// The text may hold what a box said.
    fn new(status: u16, text: impl AsRef<str>) -> Self {
        let text = crate::remote::plain(text.as_ref());
        Self { status, text }
    }

    /// No answer came: no network, or Sail is down.
    pub fn unreachable(&self) -> bool {
        self.status == 0
    }

    /// Sail was busy or did not answer: the same call may work in a moment.
    pub fn passing(&self) -> bool {
        matches!(self.status, 0 | 429 | 500 | 502 | 503 | 504)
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
    /// Seconds after its creation at which Sail terminates it, whatever it does.
    pub max_lifetime: Option<u32>,
    /// The id of a saved egress policy.
    pub policy: Option<String>,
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
            max_lifetime: None,
            policy: None,
        }
    }

    fn body(&self) -> Value {
        let mut b = json!({
            "app_id": self.app_id,
            "name": self.name,
            "external_id": self.external_id,
            "image": {"base": self.image, "architecture": "IMAGE_ARCHITECTURE_AMD64"},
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
        if let Some(s) = self.max_lifetime {
            b["max_lifetime_seconds"] = json!(s);
        }
        if let Some(p) = &self.policy {
            b["egress_policy"] = json!(p);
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

    /// Copy the file `from` in the box to `to`, which only this user can read.
    /// A file of more than `max_bytes` is an error.
    pub fn get_file(&self, id: &str, from: &str, to: &Path, max_bytes: u64) -> Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        let failed = |e: std::io::Error| SailError::new(0, format!("{}: {e}", to.display()));
        let url = self.at(id, &format!("/files?path={}", encode(from)));
        let mut tries = 0;
        loop {
            tries += 1;
            let _ = std::fs::remove_file(to);
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(to)
                .map_err(failed)?;
            let got = self.call_to("GET", &url, &Body::None, None, 300, Some((to, max_bytes)));
            let size = std::fs::metadata(to).map_or(0, |m| m.len());
            let e = match got {
                Ok(_) if size <= max_bytes => return Ok(()),
                Ok(_) => SailError::new(200, format!("{from} in the Sailbox is too large")),
                Err(e) => e,
            };
            let _ = std::fs::remove_file(to);
            if tries >= TRIES || !e.passing() {
                return Err(e);
            }
            std::thread::sleep(Duration::from_secs(u64::from(tries) * 2 - 1));
        }
    }

    /// Store the personal secret `name`; an existing one gets the new value.
    pub fn set_secret(&self, name: &str, value: &str) -> Result<()> {
        let url = format!("{}/user/secrets/{}", self.boxes, encode(name));
        let body = json!({"value": value});
        self.retried("PUT", &url, &Body::Json(&body), None, QUICK)
            .map(|_| ())
            .map_err(|e| SailError::new(e.status, e.text.replace(value, "***")))
    }

    /// Delete a personal secret; one that is not there counts as deleted.
    pub fn delete_secret(&self, name: &str) -> Result<()> {
        self.delete(&format!("{}/user/secrets/{}", self.boxes, encode(name)))
    }

    /// The id of the egress policy `name`, saved with `document` if there is none.
    pub fn policy(&self, name: &str, document: &Value) -> Result<String> {
        let url = format!("{}/egress-policies", self.boxes);
        let find = format!("{url}?name={}", encode(name));
        let v = self.retried("GET", &find, &Body::None, None, QUICK)?;
        if let Some(id) = v["data"][0]["id"].as_str() {
            return Ok(id.to_string());
        }
        let body = json!({"name": name, "document": document});
        let v = self.retried("POST", &url, &Body::Json(&body), None, QUICK)?;
        v["id"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| SailError::new(200, "Sail gave no policy id"))
    }

    /// Every saved policy as (id, name).
    pub fn policies(&self) -> Result<Vec<(String, String)>> {
        let mut all = Vec::new();
        for page in 0..50 {
            let url = format!(
                "{}/egress-policies?limit=100&offset={}",
                self.boxes,
                page * 100
            );
            let v = self.retried("GET", &url, &Body::None, None, QUICK)?;
            for p in v["data"].as_array().into_iter().flatten() {
                if let (Some(id), Some(name)) = (p["id"].as_str(), p["name"].as_str()) {
                    all.push((id.to_string(), name.to_string()));
                }
            }
            if v["has_more"] != true {
                break;
            }
        }
        Ok(all)
    }

    /// Delete a policy. Sail refuses one that a box still uses.
    pub fn delete_policy(&self, id: &str) -> Result<()> {
        self.delete(&format!("{}/egress-policies/{}", self.boxes, encode(id)))
    }

    /// Put box `id` under a saved policy.
    pub fn set_policy(&self, id: &str, policy_id: &str) -> Result<()> {
        let body = json!({"policy_id": policy_id});
        let url = self.at(id, "/egress-policy");
        self.retried("PUT", &url, &Body::Json(&body), None, QUICK)
            .map(|_| ())
    }

    fn delete(&self, url: &str) -> Result<()> {
        match self.retried("DELETE", url, &Body::None, None, QUICK) {
            Err(e) if !e.not_found() => Err(e),
            _ => Ok(()),
        }
    }

    /// Open a connection to `port` on the box's 127.0.0.1. Wakes the box.
    pub fn tunnel(&self, id: &str, port: u16) -> Result<Tunnel> {
        Tunnel::open(self, &self.at(id, &format!("/tunnel?port={port}")))
    }

    /// Publish `port` over HTTPS and wait at most `secs` for its address.
    #[allow(dead_code)]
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
    #[allow(dead_code)]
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
    #[allow(dead_code)]
    pub fn cost_nanos(&self, id: &str) -> Result<u64> {
        let url = format!("{}/sailboxes/spend?sailbox_id={id}&limit=0", self.boxes);
        let v = self.retried("GET", &url, &Body::None, None, QUICK)?;
        Ok(v["cost_usd_nanos"].as_u64().unwrap_or(0))
    }

    /// What the box has cost since `from` (unix seconds), as `cost_nanos`.
    pub fn cost_nanos_since(&self, id: &str, from: u64) -> Result<u64> {
        let from = chrono::DateTime::from_timestamp(from as i64, 0)
            .unwrap_or_default()
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let url = format!(
            "{}/sailboxes/spend?sailbox_id={id}&limit=0&from={}",
            self.boxes,
            encode(&from)
        );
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
                Err(e) if tries < TRIES && e.passing() => {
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
        self.call_to(method, url, body, idem, secs, None)
    }

    /// `call`; with `to`, the answer goes to that file, at most so many bytes.
    fn call_to(
        &self,
        method: &str,
        url: &str,
        body: &Body,
        idem: Option<&str>,
        secs: u64,
        to: Option<(&Path, u64)>,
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
        if let Some((path, max)) = to {
            config += &format!(
                "output = {}\nmax-filesize = {max}\n",
                quoted(&path.to_string_lossy())
            );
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
        let answer = match to {
            Some((path, _)) => {
                use std::io::Read;
                let mut said = Vec::new();
                let _ = std::fs::File::open(path).map(|f| f.take(65536).read_to_end(&mut said));
                String::from_utf8_lossy(&said).into_owned()
            }
            None => answer.to_string(),
        };
        Err(SailError::new(
            status,
            self.clean(&error_text(status, &answer)),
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

/// The largest message a tunnel sends.
const MESSAGE: usize = 256 * 1024;
const TUNNEL_CONNECT: Duration = Duration::from_secs(15);
/// Sail wakes the box before it answers.
const TUNNEL_ANSWER: Duration = Duration::from_secs(60);

/// One TCP connection to a port in a box, carried by a WebSocket. It does
/// not block: `recv` takes what is there, `send` queues what does not fit.
pub struct Tunnel {
    ws: tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>>,
    unsent: bool,
    /// When anything last came from Sail, its pings included.
    pub last_heard: Instant,
    /// Why it ended, once `recv` said so.
    pub ended: String,
}

impl Tunnel {
    fn open(sail: &Sail, url: &str) -> Result<Self> {
        use tungstenite::client::IntoClientRequest;
        use tungstenite::http::HeaderValue;
        let failed = |e: String| SailError::new(0, sail.clean(&format!("cannot reach Sail: {e}")));
        // Fails when it was installed already. rustls marks ring as deprecated
        // for its lack of post-quantum key exchange, which Sail does not ask
        // for; the other provider needs a C toolchain to build.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let url = url.replacen("http", "ws", 1);
        let mut request = url
            .as_str()
            .into_client_request()
            .map_err(|e| failed(e.to_string()))?;
        let mut auth = HeaderValue::from_str(&format!("Bearer {}", sail.key))
            .map_err(|_| failed("the API key has unexpected characters".into()))?;
        auth.set_sensitive(true);
        request.headers_mut().insert("Authorization", auth);
        let host = request.uri().host().unwrap_or_default().to_string();
        let tls = request.uri().scheme_str() == Some("wss");
        let port = request
            .uri()
            .port_u16()
            .unwrap_or(if tls { 443 } else { 80 });
        let tcp = connect(&host, port).map_err(|e| failed(e.to_string()))?;
        tcp.set_nodelay(true)
            .and_then(|()| tcp.set_read_timeout(Some(TUNNEL_ANSWER)))
            .and_then(|()| tcp.set_write_timeout(Some(TUNNEL_ANSWER)))
            .map_err(|e| failed(e.to_string()))?;
        let raw = tcp.try_clone().map_err(|e| failed(e.to_string()))?;
        let (ws, _) = tungstenite::client_tls(request, tcp).map_err(|e| match e {
            tungstenite::HandshakeError::Failure(tungstenite::Error::Http(answer)) => {
                let status = answer.status().as_u16();
                // Only what came together with the head: callers go by the
                // status.
                let body = answer.body().as_deref().unwrap_or_default();
                let text = error_text(status, &String::from_utf8_lossy(body));
                SailError::new(status, sail.clean(&text))
            }
            tungstenite::HandshakeError::Failure(e) => failed(e.to_string()),
            tungstenite::HandshakeError::Interrupted(_) => failed("no answer".into()),
        })?;
        // The clone shares its flags with the socket inside `ws`.
        raw.set_nonblocking(true)
            .map_err(|e| failed(e.to_string()))?;
        Ok(Self {
            ws,
            unsent: false,
            last_heard: Instant::now(),
            ended: String::new(),
        })
    }

    pub fn fd(&self) -> std::os::fd::RawFd {
        use std::os::fd::AsRawFd;
        match self.ws.get_ref() {
            tungstenite::stream::MaybeTlsStream::Rustls(s) => s.sock.as_raw_fd(),
            tungstenite::stream::MaybeTlsStream::Plain(s) => s.as_raw_fd(),
            _ => -1,
        }
    }

    /// Send `data`, or queue what the socket does not take now.
    pub fn send(&mut self, data: &[u8]) -> Result<()> {
        for part in data.chunks(MESSAGE) {
            let sent = self.ws.write(tungstenite::Message::Binary(part.to_vec()));
            self.sent(sent)?;
        }
        self.flush()
    }

    /// Send what is queued, as far as the socket takes it.
    pub fn flush(&mut self) -> Result<()> {
        self.unsent = false;
        let flushed = self.ws.flush();
        self.sent(flushed)
    }

    /// Something is queued: call `flush` when the socket can be written.
    pub fn wants_write(&self) -> bool {
        self.unsent
    }

    fn sent(&mut self, r: tungstenite::Result<()>) -> Result<()> {
        match r {
            Ok(()) => Ok(()),
            Err(e) if would_block(&e) => {
                self.unsent = true;
                Ok(())
            }
            Err(e) => Err(SailError::new(0, format!("the tunnel ended: {e}"))),
        }
    }

    /// Append everything that has arrived to `into`; false when the
    /// connection has ended (`ended` says why).
    pub fn recv(&mut self, into: &mut Vec<u8>) -> Result<bool> {
        use tungstenite::Message;
        let mut open = true;
        loop {
            match self.ws.read() {
                Ok(m) => {
                    self.last_heard = Instant::now();
                    match m {
                        Message::Binary(b) => into.extend_from_slice(&b),
                        Message::Close(why) => {
                            self.ended = why.map(|w| w.to_string()).unwrap_or_default();
                            open = false;
                            break;
                        }
                        // The program in the box closed its side.
                        Message::Text(_) => {
                            self.ended = "the program in the Sailbox closed it".into();
                            open = false;
                            break;
                        }
                        _ => {}
                    }
                }
                Err(e) if would_block(&e) => break,
                Err(e) => {
                    self.ended = e.to_string();
                    return Ok(false);
                }
            }
        }
        // Answers a ping; one that fails shows at the next read.
        let _ = self.flush();
        Ok(open)
    }
}

fn would_block(e: &tungstenite::Error) -> bool {
    matches!(e, tungstenite::Error::Io(e) if e.kind() == std::io::ErrorKind::WouldBlock)
}

/// A TCP connection to the first address of `host` that answers.
fn connect(host: &str, port: u16) -> std::io::Result<std::net::TcpStream> {
    use std::net::ToSocketAddrs;
    let mut last = std::io::Error::other("no address");
    for a in (host, port).to_socket_addrs()? {
        match std::net::TcpStream::connect_timeout(&a, TUNNEL_CONNECT) {
            Ok(s) => return Ok(s),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// The key as the env file has it now; a value that needs a shell comes from
/// this process, which loaded the file at its start.
pub(crate) fn api_key() -> Option<String> {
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
    fn a_new_box_can_have_a_policy_and_an_end() {
        let mut n = NewBox::new("app_1", "x", "x");
        let b = n.body();
        assert_eq!(b["image"]["architecture"], "IMAGE_ARCHITECTURE_AMD64");
        assert!(b.get("egress_policy").is_none() && b.get("max_lifetime_seconds").is_none());
        n.max_lifetime = Some(14400);
        n.policy = Some("ep_1".into());
        let b = n.body();
        assert_eq!(b["egress_policy"], "ep_1");
        assert_eq!(b["max_lifetime_seconds"], 14400);
    }

    /// A Sail that serves one connection with `serve`.
    fn sail_with(serve: impl FnOnce(std::net::TcpStream) + Send + 'static) -> Sail {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        std::thread::spawn(move || serve(l.accept().unwrap().0));
        Sail {
            key: "sk_secret".into(),
            boxes: url.clone(),
            apps: url,
        }
    }

    fn recv_until(t: &mut Tunnel, want: &[u8]) -> bool {
        let (mut got, until) = (Vec::new(), Instant::now() + Duration::from_secs(10));
        while got != want && Instant::now() < until {
            assert!(t.recv(&mut got).unwrap());
            std::thread::sleep(Duration::from_millis(5));
        }
        got == want
    }

    #[test]
    fn a_tunnel_carries_bytes_and_answers_pings() {
        use tungstenite::Message;
        let (tx, rx) = std::sync::mpsc::channel();
        let sail = sail_with(move |s| {
            let mut ws = tungstenite::accept(s).unwrap();
            let got = ws.read().unwrap().into_data();
            ws.send(Message::Binary(got.iter().rev().copied().collect()))
                .unwrap();
            ws.send(Message::Ping(b"p".to_vec())).unwrap();
            tx.send(ws.read().unwrap()).unwrap();
            let mut n = 0;
            while n < 3_000_000 {
                n += ws.read().unwrap().len();
            }
            ws.send(Message::Binary(b"all".to_vec())).unwrap();
            ws.close(None).unwrap();
            while ws.read().is_ok() {}
        });
        let mut t = sail.tunnel("sb_1", 7391).unwrap();
        t.send(b"abc").unwrap();
        assert!(recv_until(&mut t, b"cba"));
        let until = Instant::now() + Duration::from_secs(10);
        let pong = loop {
            t.recv(&mut Vec::new()).unwrap();
            if let Ok(m) = rx.try_recv() {
                break m;
            }
            assert!(Instant::now() < until);
        };
        assert_eq!(pong, Message::Pong(b"p".to_vec()));
        t.send(&vec![7; 3_000_000]).unwrap();
        while t.wants_write() {
            t.flush().unwrap();
        }
        let mut got = Vec::new();
        while t.recv(&mut got).unwrap() {
            assert!(Instant::now() < until);
        }
        assert_eq!(got, b"all");
    }

    #[test]
    fn a_refused_tunnel_keeps_its_status() {
        let sail = sail_with(|mut s| {
            use std::io::Read;
            let _ = s.read(&mut [0; 4096]);
            let body = r#"{"error":{"message":"it is paused sk_secret"}}"#;
            let answer = format!(
                "HTTP/1.1 409 Conflict\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = s.write_all(answer.as_bytes());
        });
        let e = sail.tunnel("sb_1", 7391).err().unwrap();
        assert_eq!(e.status, 409);
        assert_eq!(e.text, "Sail answered 409: it is paused ***");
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
    fn an_error_holds_no_control_characters() {
        let e = SailError::new(200, "bad \x1b]52;c;aGk=\x07 news");
        assert_eq!(e.text, "bad ]52;c;aGk= news");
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
