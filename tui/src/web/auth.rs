// web/auth.rs — Who may use the server: the owner of this Tailscale node,
// through `tailscale serve`, or whoever has the token in
// ~/.orchestra/web-token. Everything else is refused.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::{Req, Resp};
use crate::config::Config;
use crate::paths;

const COOKIE: &str = "orchestra_token";
const COOKIE_SECS: u64 = 180 * 24 * 3600;
const LOGIN_PATH: &str = "/api/v2/login";
/// What `tailscale serve` calls the person at the other end.
const TAILSCALE_LOGIN: &str = "tailscale-user-login";
/// The port `orchestra serve` listens on unless told otherwise.
const DEFAULT_PORT: u16 = 8420;

/// Files anyone may read: the sign-in page and what a Home Screen icon needs.
const PUBLIC: &[&str] = &[
    "/js/login.js",
    "/manifest.json",
    "/manifest.webmanifest",
    "/icon.svg",
    "/favicon.ico",
];

/// `None` when `req` may go on; else the answer that refuses it.
pub fn refuse(req: &Req) -> Option<Resp> {
    let reads = matches!(req.method.as_str(), "GET" | "HEAD");
    let icon = req.path.starts_with("/icons/") && !req.path.contains("..");
    if reads && (PUBLIC.contains(&req.path.as_str()) || icon) {
        return None;
    }
    if req.method == "POST" && req.path == LOGIN_PATH {
        return None;
    }
    match decide(req, &users, stored_token().as_deref()) {
        Verdict::Allow => None,
        Verdict::OtherOrigin => Some(other_origin()),
        Verdict::Unknown => Some(sign_in(req)),
    }
}

fn other_origin() -> Resp {
    Resp::err(
        403,
        "refused: this request did not come from the orchestra page",
    )
}

/// How someone who may use a space got in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Access {
    pub by_tailscale: bool,
    /// The Authorization header is orchestra's token, not the app's.
    pub by_token_header: bool,
}

/// Whether `req` may go on to the app of a space (see gate.rs). Unlike
/// orchestra's own page, an app has no files that anyone may read.
pub fn space_access(req: &Req, upgrade: bool) -> Result<Access, Resp> {
    access(req, upgrade, &users, stored_token().as_deref())
}

fn access(
    req: &Req,
    upgrade: bool,
    users: &dyn Fn() -> Vec<String>,
    token: Option<&str>,
) -> Result<Access, Resp> {
    match decide(req, users, token) {
        Verdict::Unknown => {
            let page = "<!doctype html><meta charset=\"utf-8\"><title>Sign in</title>\
                <p style=\"font: 16px system-ui; margin: 32px\">Sign in to orchestra first, then reload.</p>";
            return Err(Resp::new(401, "text/html; charset=utf-8", page));
        }
        Verdict::OtherOrigin => return Err(other_origin()),
        Verdict::Allow => {}
    }
    // A websocket starts as a GET, and the browser lets any website open and
    // read one.
    if upgrade && !same_origin(req) {
        return Err(other_origin());
    }
    let is_token = |given: &str| token.is_some_and(|t| same(given, t));
    Ok(Access {
        by_tailscale: by_tailscale(req, users),
        by_token_header: bearer(req).is_some_and(is_token),
    })
}

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Allow,
    /// Known, but the request may come from another website.
    OtherOrigin,
    Unknown,
}

/// The rules, with who may come in passed in. `users` is asked only for a
/// request that came through Tailscale.
fn decide(req: &Req, users: &dyn Fn() -> Vec<String>, token: Option<&str>) -> Verdict {
    let is_token = |given: Option<&str>| match (given, token) {
        (Some(given), Some(token)) => same(given, token),
        _ => false,
    };
    // A browser never adds this header by itself, so no Origin is needed.
    if is_token(bearer(req)) {
        return Verdict::Allow;
    }
    if !by_tailscale(req, users) && !is_token(cookie(req, COOKIE)) {
        return Verdict::Unknown;
    }
    let reads = matches!(req.method.as_str(), "GET" | "HEAD");
    if reads || same_origin(req) {
        Verdict::Allow
    } else {
        Verdict::OtherOrigin
    }
}

/// Only `tailscale serve`, on this machine, may say who is calling.
fn by_tailscale(req: &Req, users: &dyn Fn() -> Vec<String>) -> bool {
    if !req.peer.to_canonical().is_loopback() {
        return false;
    }
    let Some(login) = req.header(TAILSCALE_LOGIN).filter(|l| !l.is_empty()) else {
        return false;
    };
    users().iter().any(|u| u.eq_ignore_ascii_case(login))
}

fn bearer(req: &Req) -> Option<&str> {
    let (scheme, token) = req.header("authorization")?.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| token.trim())
        .filter(|t| !t.is_empty())
}

fn cookie<'a>(req: &'a Req, name: &str) -> Option<&'a str> {
    req.header("cookie")?
        .split(';')
        .filter_map(|c| c.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v)
}

/// Whether the page that sent `req` is ours. Without an Origin, only the
/// browser's own word (Sec-Fetch-Site) counts.
fn same_origin(req: &Req) -> bool {
    let Some(origin) = req.header("origin") else {
        return req.header("sec-fetch-site") == Some("same-origin");
    };
    let Some((_, host)) = origin.split_once("://").filter(|(_, h)| !h.is_empty()) else {
        return false;
    };
    ["host", "x-forwarded-host"]
        .iter()
        .filter_map(|h| req.header(h))
        .any(|h| h.eq_ignore_ascii_case(host))
}

/// Equal, taking as long for a wrong guess as for a right one.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

/// The answer to someone unknown: JSON for the API, else the sign-in page.
fn sign_in(req: &Req) -> Resp {
    if req.path.starts_with("/api/") || !matches!(req.method.as_str(), "GET" | "HEAD") {
        return Resp::err(401, "sign in first");
    }
    let Some(mut page) = super::file("login.html") else {
        return Resp::err(401, "sign in first");
    };
    page.status = 401;
    let link = base_url().map_or(String::new(), |url| {
        let url = escape(&url);
        format!("<p>Open it over Tailscale; no token is needed there:</p><a class=\"open\" href=\"{url}/\">{url}</a><p class=\"or\">or</p>")
    });
    page.body = String::from_utf8_lossy(&page.body)
        .replace("<!--address-->", &link)
        .into_bytes();
    page
}

pub(super) fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// `POST /api/v2/login {token}`: the cookie, for the right token.
pub fn login(req: &Req) -> Resp {
    // One wrong token a second, for everyone together.
    static WRONG: Mutex<()> = Mutex::new(());
    if req.header("origin").is_some() && !same_origin(req) {
        return other_origin();
    }
    let body = match req.json() {
        Ok(v) => v,
        Err(e) => return e,
    };
    let given = body
        .get("token")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if let Some(token) = stored_token().filter(|t| same(given, t)) {
        return Resp::json(&json!({ "ok": true })).with("Set-Cookie", &set_cookie(req, &token));
    }
    let Ok(_one) = WRONG.try_lock() else {
        return Resp::err(429, "too many wrong tokens; try again in a moment");
    };
    std::thread::sleep(Duration::from_secs(1));
    Resp::err(401, "That is not the token.")
}

fn set_cookie(req: &Req, token: &str) -> String {
    let secure = match req.header("x-forwarded-proto") {
        Some(p) if p.eq_ignore_ascii_case("https") => "; Secure",
        _ => "",
    };
    format!("{COOKIE}={token}; Path=/; Max-Age={COOKIE_SECS}; HttpOnly; SameSite=Strict{secure}")
}

// ---------------------------------------------------------------------------
// The token
// ---------------------------------------------------------------------------

fn token_file() -> PathBuf {
    paths::state_dir().join("web-token")
}

/// The token, made on first need. None (nobody gets in with one) when the
/// file cannot be read or written.
fn stored_token() -> Option<String> {
    // Unit tests run with the real home.
    if cfg!(test) {
        return None;
    }
    match token_at(&token_file()) {
        Ok(t) => Some(t),
        Err(e) => {
            eprintln!("web-token: {e}");
            None
        }
    }
}

fn read_token(path: &Path) -> std::io::Result<String> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path)?.permissions().mode();
    if mode & 0o077 != 0 {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    let token = std::fs::read_to_string(path)?.trim().to_string();
    if token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(token)
    } else {
        Err(std::io::Error::other(
            "not a token; `orchestra web token --new` writes a new one",
        ))
    }
}

fn token_at(path: &Path) -> std::io::Result<String> {
    match read_token(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        read => return read,
    }
    let tmp = write_token(path)?;
    // Another process may have made one meanwhile: a link never replaces it.
    let made = std::fs::hard_link(&tmp, path);
    let _ = std::fs::remove_file(&tmp);
    match made {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => Err(e),
        _ => read_token(path),
    }
}

/// A new token, in place of the one at `path`.
fn replace_token(path: &Path) -> std::io::Result<String> {
    std::fs::rename(write_token(path)?, path)?;
    read_token(path)
}

/// A new token in a file next to `path`, readable by this user only.
fn write_token(path: &Path) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(uuid::Uuid::new_v4().simple().to_string());
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    writeln!(f, "{hex}")?;
    Ok(tmp)
}

// ---------------------------------------------------------------------------
// Tailscale
// ---------------------------------------------------------------------------

/// A value read from another program, which can hang: a thread reads it, and
/// whoever asks gets the last one meanwhile.
struct Kept<T> {
    now: Mutex<Now<T>>,
    read: Condvar,
}

struct Now<T> {
    value: Option<T>,
    /// The end of the last read, and whether it gave a value.
    last: Option<(Instant, bool)>,
    reading: bool,
}

impl<T: Clone + Send + 'static> Kept<T> {
    const fn new() -> Self {
        Self {
            now: Mutex::new(Now {
                value: None,
                last: None,
                reading: false,
            }),
            read: Condvar::new(),
        }
    }

    /// The value, read again when it is older than `fresh`, or 5 s after a
    /// read that failed. Waits at most `wait`, and only for the first value.
    fn get(&'static self, fresh: Duration, wait: Duration, read: fn() -> Option<T>) -> Option<T> {
        let mut now = self.now.lock().unwrap_or_else(|e| e.into_inner());
        let is_fresh = now
            .last
            .is_some_and(|(at, ok)| at.elapsed() < if ok { fresh } else { Duration::from_secs(5) });
        if !is_fresh && !now.reading {
            now.reading = true;
            std::thread::spawn(move || self.put(read()));
        }
        if now.value.is_none() && now.reading {
            let waiting = |now: &mut Now<T>| now.value.is_none() && now.reading;
            let waited = self.read.wait_timeout_while(now, wait, waiting);
            now = waited.unwrap_or_else(|e| e.into_inner()).0;
        }
        now.value.clone()
    }

    fn put(&self, value: Option<T>) {
        let mut now = self.now.lock().unwrap_or_else(|e| e.into_inner());
        now.last = Some((Instant::now(), value.is_some()));
        now.reading = false;
        if value.is_some() {
            now.value = value;
        }
        self.read.notify_all();
    }
}

/// A little longer than `tailscale` gets.
const TAILSCALE_WAIT: Duration = Duration::from_secs(6);

/// The Tailscale logins that may use the GUI: `web_users` in config.json,
/// else the owner of this node. Nobody when config.json cannot be read: it
/// may say that the owner is not one of them.
fn users() -> Vec<String> {
    static LOGGED: Mutex<String> = Mutex::new(String::new());
    let config = Config::load_strict();
    let error = config.as_ref().err().cloned().unwrap_or_default();
    let mut logged = LOGGED.lock().unwrap_or_else(|e| e.into_inner());
    if *logged != error {
        if !error.is_empty() {
            eprintln!("nobody may sign in through Tailscale: {error}");
        }
        *logged = error;
    }
    drop(logged);
    users_in(config, || owner_within(TAILSCALE_WAIT))
}

fn users_in(config: Result<Config, String>, owner: impl Fn() -> Option<String>) -> Vec<String> {
    match config.map(|c| c.web_users) {
        Ok(Some(users)) => users,
        Ok(None) => owner().into_iter().collect(),
        Err(_) => Vec::new(),
    }
}

/// The Tailscale login this node belongs to, as far as it is known now: this
/// never waits for `tailscale`.
pub fn owner() -> Option<String> {
    owner_within(Duration::ZERO)
}

fn owner_within(wait: Duration) -> Option<String> {
    static OWNER: Kept<String> = Kept::new();
    OWNER.get(Duration::from_secs(600), wait, || {
        login_of(&tailscale(&["status", "--json"])?)
    })
}

/// The login this node belongs to. A tagged node belongs to nobody.
fn login_of(status: &Value) -> Option<String> {
    let id = status.pointer("/Self/UserID")?.to_string();
    let login = status.get("User")?.get(id)?.get("LoginName")?.as_str()?;
    (login.contains('@')).then(|| login.to_string())
}

/// What `tailscale <args>` prints, as JSON. A hanging daemon must not hold
/// every request, so it gets 5 seconds.
fn tailscale(args: &[&str]) -> Option<Value> {
    let mut c = Command::new("tailscale");
    c.args(args).stdin(Stdio::null()).stderr(Stdio::null());
    let mut child = c.stdout(Stdio::piped()).spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = tx.send(stdout.read_to_end(&mut out).map(|_| out));
    });
    let out = rx.recv_timeout(Duration::from_secs(5));
    // Done by now, or hanging: it must not stay either way.
    let _ = child.kill();
    let _ = child.wait();
    serde_json::from_slice(&out.ok()?.ok()?).ok()
}

fn port_file() -> PathBuf {
    paths::state_dir().join("web-port")
}

/// Record where the server listens, for `base_url` in other processes.
pub fn listening(port: u16) {
    if let Err(e) = std::fs::write(port_file(), port.to_string()) {
        eprintln!("web-port: {e}");
    }
}

/// Whether a server ever ran in this home.
pub fn has_served() -> bool {
    port_file().exists()
}

pub fn port() -> u16 {
    std::fs::read_to_string(port_file())
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(DEFAULT_PORT)
}

/// The GUI's address on the tailnet, without a slash at the end: `web_url` in
/// config.json, else what `tailscale serve` says.
pub fn base_url() -> Option<String> {
    if let Some(url) = Config::load().web_url.filter(|u| !u.trim().is_empty()) {
        return Some(url.trim().trim_end_matches('/').to_string());
    }
    served_address(port())
}

static STATUS: Kept<Value> = Kept::new();

/// What `tailscale serve` passes on, as it was at most a minute ago.
fn serve_status() -> Option<Value> {
    STATUS.get(Duration::from_secs(60), TAILSCALE_WAIT, read_serve_status)
}

fn read_serve_status() -> Option<Value> {
    // Unit tests do not depend on this machine's tailnet.
    if cfg!(test) {
        return None;
    }
    tailscale(&["serve", "status", "--json"])
}

/// The address on the tailnet of what listens on local port `port`.
pub fn served_address(port: u16) -> Option<String> {
    served_url(&serve_status()?, port)
}

/// The ports `tailscale serve` has taken on the tailnet.
pub fn tailscale_ports() -> Vec<u16> {
    serve_status().map_or_else(Vec::new, |serve| ports_in(&serve))
}

fn ports_in(serve: &Value) -> Vec<u16> {
    let foreground = serve.get("Foreground").and_then(Value::as_object);
    std::iter::once(serve)
        .chain(foreground.into_iter().flat_map(|f| f.values()))
        .filter_map(|c| c.get("TCP")?.as_object())
        .flat_map(|tcp| tcp.keys().filter_map(|port| port.parse().ok()))
        .collect()
}

/// Put the gate of a space on the tailnet, at the same port, when orchestra
/// itself is there. The answer tells Rohan what is left to do, if anything.
pub fn expose(port: u16) -> Option<String> {
    // A test's home must not change what the real machine serves.
    if !has_served() {
        return None;
    }
    served_address(self::port())?;
    let https = format!("--https={port}");
    let to = format!("http://127.0.0.1:{port}");
    let args = ["serve", "--bg", &https, &to];
    (!tailscale_does(&args)).then(|| {
        format!(
            "It is not on the tailnet yet. Run: tailscale {}",
            args.join(" ")
        )
    })
}

/// Take the gate of a removed space off the tailnet, when it is there.
pub fn unexpose(port: u16) -> Option<String> {
    served_url(&read_serve_status()?, port)?;
    let https = format!("--https={port}");
    let args = ["serve", &https, "off"];
    (!tailscale_does(&args)).then(|| format!("Run: tailscale {}", args.join(" ")))
}

/// Run a `tailscale serve` that changes something; whether it worked.
fn tailscale_does(args: &[&str]) -> bool {
    let mut c = Command::new("tailscale");
    let done = crate::proc::output_within(c.args(args), Duration::from_secs(10));
    STATUS.put(read_serve_status());
    done.is_ok_and(|out| out.status.success())
}

/// The address whose `/` `tailscale serve` passes on to local port `port`.
fn served_url(serve: &Value, port: u16) -> Option<String> {
    // `tailscale serve` without --bg puts its config under "Foreground".
    let foreground = serve.get("Foreground").and_then(Value::as_object);
    let configs = std::iter::once(serve).chain(foreground.into_iter().flat_map(|f| f.values()));
    for c in configs {
        for (host, site) in c
            .get("Web")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            let to_us = site
                .get("Handlers")
                .and_then(|h| h.get("/"))
                .and_then(|h| h.get("Proxy"))
                .and_then(Value::as_str)
                .is_some_and(|p| {
                    p.trim_end_matches('/').rsplit(':').next() == Some(&port.to_string())
                });
            if !to_us {
                continue;
            }
            let (name, at) = host.rsplit_once(':').unwrap_or((host, "443"));
            let https = c
                .pointer(&format!("/TCP/{at}/HTTPS"))
                .and_then(Value::as_bool)
                == Some(true);
            return Some(match (https, at) {
                (true, "443") => format!("https://{name}"),
                (true, _) => format!("https://{name}:{at}"),
                (false, "80") => format!("http://{name}"),
                (false, _) => format!("http://{name}:{at}"),
            });
        }
    }
    None
}

// ---------------------------------------------------------------------------
// `orchestra web`
// ---------------------------------------------------------------------------

pub const USAGE: &str = "usage: orchestra web             where the GUI is and who may use it
       orchestra web token       the token for signing in without Tailscale
       orchestra web token --new a new token; the old one stops working";

pub fn run_cli(args: &[String]) -> anyhow::Result<()> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        [] => println!("{}", about(base_url(), port(), &users())),
        ["token"] => println!("{}", token_at(&token_file())?),
        ["token", "--new"] => println!("{}", replace_token(&token_file())?),
        ["help" | "--help" | "-h"] => println!("{USAGE}"),
        _ => anyhow::bail!("{USAGE}"),
    }
    Ok(())
}

fn about(url: Option<String>, port: u16, users: &[String]) -> String {
    let at = url.unwrap_or_else(|| {
        format!("http://127.0.0.1:{port} (not on the tailnet: tailscale serve --bg {port})")
    });
    let who = if users.is_empty() {
        "nobody through Tailscale".to_string()
    } else {
        format!("{} through Tailscale", users.join(", "))
    };
    format!("{at}\nAllowed: {who}, and anyone with the token (orchestra web token)")
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "ab12";
    const TAILNET: &str = "100.64.0.7";

    fn req(method: &str, peer: &str, headers: &[(&str, &str)]) -> Req {
        Req {
            method: method.into(),
            path: "/api/board".into(),
            query: Default::default(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: Vec::new(),
            peer: peer.parse().unwrap(),
        }
    }

    fn verdict(method: &str, peer: &str, headers: &[(&str, &str)]) -> Verdict {
        let users = || vec!["me@example.com".to_string()];
        decide(&req(method, peer, headers), &users, Some(TOKEN))
    }

    const ME: (&str, &str) = (TAILSCALE_LOGIN, "me@example.com");
    const COOKIE_OK: (&str, &str) = ("cookie", "a=b; orchestra_token=ab12");
    const HOST: (&str, &str) = ("host", "box.ts.net:8443");
    const OURS: (&str, &str) = ("origin", "https://box.ts.net:8443");
    const THEIRS: (&str, &str) = ("origin", "https://evil.example");

    #[test]
    fn nobody_gets_in_without_a_login_or_token() {
        for peer in ["127.0.0.1", "::1", TAILNET] {
            for method in ["GET", "HEAD", "POST", "DELETE", "OPTIONS"] {
                assert_eq!(verdict(method, peer, &[HOST, OURS]), Verdict::Unknown);
            }
        }
    }

    #[test]
    fn the_tailscale_header_counts_only_from_this_machine() {
        for peer in ["127.0.0.1", "::1", "::ffff:127.0.0.1"] {
            assert_eq!(verdict("GET", peer, &[ME]), Verdict::Allow, "{peer}");
        }
        for peer in [TAILNET, "192.168.1.4", "::ffff:100.64.0.7", "fd7a::1"] {
            assert_eq!(verdict("GET", peer, &[ME]), Verdict::Unknown, "{peer}");
            assert_eq!(verdict("POST", peer, &[ME, HOST, OURS]), Verdict::Unknown);
        }
        for login in ["", "you@example.com", "me@example.com.evil", "me"] {
            let given = [(TAILSCALE_LOGIN, login)];
            assert_eq!(verdict("GET", "127.0.0.1", &given), Verdict::Unknown);
        }
    }

    #[test]
    fn no_known_user_lets_nobody_in() {
        let r = req("GET", "127.0.0.1", &[ME]);
        assert_eq!(decide(&r, &Vec::new, Some(TOKEN)), Verdict::Unknown);
        // A token that could not be read matches nothing, not even nothing.
        for h in [("cookie", "orchestra_token="), ("authorization", "Bearer ")] {
            let r = req("GET", "127.0.0.1", &[h]);
            assert_eq!(decide(&r, &Vec::new, None), Verdict::Unknown);
            assert_eq!(decide(&r, &Vec::new, Some(TOKEN)), Verdict::Unknown);
        }
    }

    #[test]
    fn the_token_works_from_anywhere() {
        for peer in ["127.0.0.1", TAILNET] {
            assert_eq!(verdict("GET", peer, &[COOKIE_OK]), Verdict::Allow);
            let bearer = [("authorization", "Bearer ab12")];
            assert_eq!(verdict("GET", peer, &bearer), Verdict::Allow);
            // Scripts send no Origin.
            assert_eq!(verdict("POST", peer, &bearer), Verdict::Allow);
        }
        for h in [
            ("cookie", "orchestra_token=ab13"),
            ("cookie", "xorchestra_token=ab12"),
            ("authorization", "Bearer ab1"),
            ("authorization", "Basic ab12"),
            ("authorization", "ab12"),
        ] {
            assert_eq!(verdict("GET", "127.0.0.1", &[h]), Verdict::Unknown, "{h:?}");
        }
    }

    #[test]
    fn writes_need_our_own_page() {
        for who in [ME, COOKIE_OK] {
            let post = |h: &[(&str, &str)]| {
                let all: Vec<_> = [who].iter().chain(h).copied().collect();
                verdict("POST", "127.0.0.1", &all)
            };
            assert_eq!(post(&[HOST, OURS]), Verdict::Allow);
            let behind_proxy = ("x-forwarded-host", "box.ts.net:8443");
            let inner = ("host", "127.0.0.1:8420");
            assert_eq!(post(&[inner, behind_proxy, OURS]), Verdict::Allow);
            assert_eq!(
                post(&[HOST, ("sec-fetch-site", "same-origin")]),
                Verdict::Allow
            );
            for h in [
                vec![HOST],
                vec![HOST, THEIRS],
                vec![HOST, ("origin", "null")],
                vec![HOST, ("origin", "https://")],
                // Another port of this host is another site.
                vec![HOST, ("origin", "https://box.ts.net:9443")],
                vec![HOST, ("origin", "https://box.ts.net")],
                vec![HOST, ("sec-fetch-site", "same-site")],
                vec![HOST, ("sec-fetch-site", "cross-site")],
                // The Origin decides when both are there.
                vec![HOST, THEIRS, ("sec-fetch-site", "same-origin")],
            ] {
                assert_eq!(post(&h), Verdict::OtherOrigin, "{h:?}");
            }
        }
        for method in ["PUT", "PATCH", "DELETE", "OPTIONS", "get"] {
            let h = [ME, HOST, THEIRS];
            assert_eq!(verdict(method, "127.0.0.1", &h), Verdict::OtherOrigin);
        }
        // Another site cannot read an answer, so a GET needs no Origin.
        assert_eq!(verdict("GET", "127.0.0.1", &[ME, THEIRS]), Verdict::Allow);
    }

    fn space(
        method: &str,
        path: &str,
        upgrade: bool,
        headers: &[(&str, &str)],
    ) -> Result<Access, u16> {
        let mut r = req(method, "127.0.0.1", headers);
        r.path = path.into();
        let users = || vec!["me@example.com".to_string()];
        access(&r, upgrade, &users, Some(TOKEN)).map_err(|refused| refused.status)
    }

    #[test]
    fn a_space_has_no_public_files() {
        for (method, path) in [
            ("GET", "/"),
            ("GET", "/favicon.ico"),
            ("GET", "/icons/x.png"),
            ("POST", LOGIN_PATH),
        ] {
            assert_eq!(
                space(method, path, false, &[HOST, OURS]),
                Err(401),
                "{path}"
            );
            let forged = [HOST, OURS, (TAILSCALE_LOGIN, "x@evil")];
            assert_eq!(space(method, path, false, &forged), Err(401), "{path}");
        }
        let way = |by_tailscale, by_token_header| {
            Ok(Access {
                by_tailscale,
                by_token_header,
            })
        };
        assert_eq!(space("GET", "/", false, &[ME]), way(true, false));
        assert_eq!(space("GET", "/", false, &[COOKIE_OK]), way(false, false));
        let bearer = ("authorization", "Bearer ab12");
        assert_eq!(space("POST", "/", false, &[bearer]), way(false, true));
        // The app's own token stays the app's.
        let theirs = ("authorization", "Bearer other");
        assert_eq!(space("GET", "/", false, &[ME, theirs]), way(true, false));
        let post = [COOKIE_OK, HOST, THEIRS];
        assert_eq!(space("POST", "/", false, &post), Err(403));
    }

    #[test]
    fn a_websocket_needs_its_own_page() {
        for who in [ME, COOKIE_OK] {
            assert!(space("GET", "/ws", true, &[who, HOST, OURS]).is_ok());
            assert_eq!(space("GET", "/ws", true, &[who, HOST, THEIRS]), Err(403));
            assert_eq!(space("GET", "/ws", true, &[who, HOST]), Err(403));
        }
        assert_eq!(space("GET", "/ws", true, &[HOST, OURS]), Err(401));
    }

    #[test]
    fn the_cookie_is_secure_over_https() {
        let plain = set_cookie(&req("POST", "127.0.0.1", &[]), TOKEN);
        assert_eq!(
            plain,
            "orchestra_token=ab12; Path=/; Max-Age=15552000; HttpOnly; SameSite=Strict"
        );
        let https = [("x-forwarded-proto", "https")];
        assert!(set_cookie(&req("POST", "127.0.0.1", &https), TOKEN).ends_with("; Secure"));
    }

    #[test]
    fn the_token_is_made_once_and_private() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("state").join("web-token");
        let first = token_at(&file).unwrap();
        assert_eq!(first.len(), 64);
        assert_eq!(token_at(&file).unwrap(), first);
        let mode = || std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(), 0o600);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(token_at(&file).unwrap(), first);
        assert_eq!(mode(), 0o600);
        let second = replace_token(&file).unwrap();
        assert_ne!(second, first);
        assert_eq!(token_at(&file).unwrap(), second);
        // An empty or cut file lets nobody in.
        std::fs::write(&file, "").unwrap();
        assert!(token_at(&file).is_err());
        let left = std::fs::read_dir(file.parent().unwrap()).unwrap().count();
        assert_eq!(left, 1, "no temporary file stays");
    }

    #[test]
    fn owner_of_the_node() {
        let status = json!({
            "Self": {"UserID": 7},
            "User": {"7": {"LoginName": "me@example.com"}, "8": {"LoginName": "you@example.com"}},
        });
        assert_eq!(login_of(&status).as_deref(), Some("me@example.com"));
        let tagged = json!({"Self": {"UserID": 9}, "User": {"9": {"LoginName": "tagged-devices"}}});
        assert_eq!(login_of(&tagged), None);
        assert_eq!(login_of(&json!({})), None);
    }

    #[test]
    fn address_from_tailscale_serve() {
        let site = |p: &str| json!({"Handlers": {"/": {"Proxy": p}}});
        let serve = json!({
            "TCP": {"443": {"HTTPS": true}, "8443": {"HTTPS": true}},
            "Web": {
                "box.ts.net:443": site("http://127.0.0.1:8787"),
                "box.ts.net:8443": site("http://127.0.0.1:8420"),
            },
            "Foreground": {"x": {
                "TCP": {"80": {"HTTP": true}}, "Web": {"box.ts.net:80": site("http://localhost:3000/")},
            }},
        });
        let url = |port| served_url(&serve, port);
        assert_eq!(url(8420).as_deref(), Some("https://box.ts.net:8443"));
        assert_eq!(url(8787).as_deref(), Some("https://box.ts.net"));
        assert_eq!(url(3000).as_deref(), Some("http://box.ts.net"));
        assert_eq!(url(420), None);
        assert_eq!(served_url(&json!({}), 8420), None);
        assert_eq!(ports_in(&serve), [443, 8443, 80]);
    }

    #[test]
    fn an_unreadable_config_lets_nobody_in() {
        let owner = || Some("me@example.com".to_string());
        let config = |web_users| Config {
            web_users,
            ..Config::default()
        };
        assert_eq!(users_in(Ok(config(None)), owner), ["me@example.com"]);
        assert!(users_in(Ok(config(Some(vec![]))), owner).is_empty());
        assert!(users_in(Err("cut short".into()), owner).is_empty());
    }

    #[test]
    fn a_failed_read_is_tried_again_soon() {
        static KEPT: Kept<u8> = Kept::new();
        let hour = Duration::from_secs(3600);
        let get = |read| KEPT.get(hour, TAILSCALE_WAIT, read);
        let later = |by| {
            if let Some((at, _)) = &mut KEPT.now.lock().unwrap().last {
                *at -= by;
            }
        };
        assert_eq!(get(|| None), None);
        assert_eq!(get(|| Some(1)), None);
        later(Duration::from_secs(6));
        assert_eq!(get(|| Some(1)), Some(1));
        assert_eq!(get(|| Some(2)), Some(1));
        // An old value is better than none while the new one is read.
        later(hour);
        assert_eq!(get(|| None), Some(1));
    }

    #[test]
    fn a_hanging_program_holds_nobody() {
        static KEPT: Kept<u8> = Kept::new();
        let slow = || {
            std::thread::sleep(Duration::from_millis(400));
            Some(1)
        };
        let hour = Duration::from_secs(3600);
        let start = Instant::now();
        assert_eq!(KEPT.get(hour, Duration::ZERO, slow), None);
        assert!(start.elapsed() < Duration::from_millis(200));
        // Someone who can wait gets the value of the read under way.
        assert_eq!(KEPT.get(hour, TAILSCALE_WAIT, || None), Some(1));
        assert_eq!(KEPT.get(hour, Duration::ZERO, || None), Some(1));
    }
}
