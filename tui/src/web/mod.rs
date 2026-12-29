// web/mod.rs — The web GUI (docs/web-gui.md): the routes of /api/v2 and the
// page's files, which are embedded in the binary. serve.rs owns the sockets.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::net::IpAddr;

use serde_json::{json, Value};

pub mod actions;
pub mod ask;
pub mod auth;
pub mod chat;
pub mod events;
pub mod gate;
mod pane;
pub mod push;
mod shell;
pub mod spaces;
pub mod state;
mod tools;
mod transcript;

/// One HTTP request, read in full.
pub struct Req {
    pub method: String,
    /// Without the query, still percent-encoded.
    pub path: String,
    pub query: HashMap<String, String>,
    /// Names in lower case.
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
    pub peer: IpAddr,
}

impl Req {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }

    pub fn json(&self) -> Result<Value, Resp> {
        if self.body.is_empty() {
            return Ok(json!({}));
        }
        serde_json::from_slice(&self.body).map_err(|_| Resp::err(400, "invalid json"))
    }
}

pub struct Resp {
    pub status: u16,
    pub content_type: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Resp {
    pub fn new(status: u16, content_type: &str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            content_type: content_type.into(),
            headers: Vec::new(),
            body: body.into(),
        }
    }

    pub fn json(v: &Value) -> Self {
        Self::new(200, JSON, serde_json::to_vec(v).unwrap_or_default())
    }

    pub fn err(status: u16, msg: &str) -> Self {
        let body = serde_json::to_vec(&json!({ "error": msg })).unwrap_or_default();
        Self::new(status, JSON, body)
    }

    pub fn redirect(to: &str) -> Self {
        Self::new(302, "text/plain", "").with("Location", to)
    }

    pub fn with(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

pub(crate) const JSON: &str = "application/json; charset=utf-8";

macro_rules! files {
    ($($path:literal),* $(,)?) => {
        /// The page's files: path under tui/web/ and content.
        const FILES: &[(&str, &[u8])] = &[
            $(($path, include_bytes!(concat!("../../web/", $path)))),*
        ];
    };
}

files![
    "index.html",
    "login.html",
    "js/login.js",
    "offline.html",
    "sw.js",
    "manifest.webmanifest",
    "icons/icon.svg",
    "icons/icon-192.png",
    "icons/icon-512.png",
    "icons/icon-maskable-512.png",
    "icons/apple-touch-icon.png",
    "css/base.css",
    "css/shell.css",
    "css/chat.css",
    "js/actions.js",
    "js/api.js",
    "js/chat.js",
    "js/composer.js",
    "js/drafts.js",
    "js/main.js",
    "js/md.js",
    "js/modelpicker.js",
    "js/needs.js",
    "js/offline.js",
    "js/panes.js",
    "js/panetree.js",
    "js/push.js",
    "js/sidebar.js",
    "js/store.js",
    "js/theme.js",
    "js/thread.js",
    "js/ui.js",
    "js/views.js",
    "css/panels.css",
    "js/artifacts.js",
    "js/board.js",
    "js/boardlogic.js",
    "js/docs.js",
    "js/newtask.js",
    "js/prefs.js",
    "js/project.js",
    "js/settings.js",
    "js/spaces.js",
    "js/widgets.js",
    "vendor/preact-htm.js",
    "vendor/marked.js",
    "vendor/purify.js",
    "vendor/highlight.js",
];

fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("webmanifest") => "application/manifest+json",
        _ => "application/octet-stream",
    }
}

const CSP: &str = "Content-Security-Policy";

/// What the page may load. Artifacts are shown in a frame from their own
/// Sailbox, spaces from another port of `host`, which the page came from;
/// nothing else comes from outside.
fn csp(host: Option<&str>) -> String {
    let spaces = host.map_or(String::new(), |h| format!(" {h}:*"));
    format!(
        "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
         img-src 'self' data: blob:; connect-src 'self'; frame-src https://*.sail.box{spaces}; \
         frame-ancestors 'none'; base-uri 'none'; form-action 'self'"
    )
}

/// The host the browser asked, without its port; None when it is not a plain
/// name or address, which must not get into a policy.
fn page_host(req: &Req) -> Option<&str> {
    let host = req
        .header("x-forwarded-host")
        .or_else(|| req.header("host"))?;
    let name = host.rsplit_once(':').map_or(host, |(name, _)| name);
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-');
    (!name.is_empty() && name.chars().all(plain)).then_some(name)
}

/// The page's file at `path` (no leading slash).
pub fn file(path: &str) -> Option<Resp> {
    let (name, embedded) = FILES.iter().find(|(p, _)| *p == path)?;
    let body = dev_file(name).unwrap_or_else(|| embedded.to_vec());
    Some(
        Resp::new(200, content_type(name), body)
            .with(CSP, &csp(None))
            .with("X-Content-Type-Options", "nosniff")
            .with("Referrer-Policy", "no-referrer"),
    )
}

/// `file` for a browser that may have it from last time: it asks each time,
/// and gets the file only when it changed.
pub fn file_once(req: &Req, path: &str) -> Option<Resp> {
    let mut resp = file(path)?;
    let policy = csp(page_host(req));
    resp.headers.retain(|(name, _)| name != CSP);
    let mut h = DefaultHasher::new();
    resp.body.hash(&mut h);
    // WebKit keeps the old policy of a page answered with 304.
    policy.hash(&mut h);
    let tag = format!("\"{:016x}\"", h.finish());
    // A proxy may have put `W/` before it.
    if req
        .header("if-none-match")
        .is_some_and(|t| t.contains(&tag))
    {
        resp.status = 304;
        resp.body.clear();
    }
    Some(
        resp.with(CSP, &policy)
            .with("ETag", &tag)
            .with("Cache-Control", "no-cache"),
    )
}

/// The file from `$ORCHESTRA_WEB_DIR`, so a test sees an edit without a build.
fn dev_file(name: &str) -> Option<Vec<u8>> {
    let dir = std::env::var_os("ORCHESTRA_WEB_DIR").filter(|_| crate::tmux::test_mode())?;
    std::fs::read(std::path::Path::new(&dir).join(name)).ok()
}

/// A request under `/api/v2/`, `rest` being the path after it.
pub fn route(req: &Req, rest: &str) -> Resp {
    let parts: Vec<String> = rest.split('/').map(crate::serve::percent_decode).collect();
    let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
    match (req.method.as_str(), parts.as_slice()) {
        ("POST", ["login"]) => auth::login(req),
        ("GET", ["state"]) => state::get(),
        ("GET", ["chats", id]) => chat::get(req, id),
        ("GET", ["chats", id, "images", image]) => chat::image(id, image),
        ("POST", ["chats", id, "keys"]) => chat::keys(req, id),
        ("POST", ["chats", id, "interrupt"]) => chat::interrupt(id),
        (_, ["push", rest @ ..]) => push::route(req, rest),
        _ => actions::route(req, &parts),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_may_frame_ports_of_its_own_host() {
        let page = |headers: &[(&str, &str)]| {
            let req = Req {
                method: "GET".into(),
                path: "/".into(),
                query: Default::default(),
                headers: headers
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
                body: Vec::new(),
                peer: "127.0.0.1".parse().unwrap(),
            };
            let resp = file_once(&req, "index.html").unwrap();
            let all = |name: &str| -> Vec<String> {
                let of = resp.headers.iter().filter(|(k, _)| k == name);
                of.map(|(_, v)| v.clone()).collect()
            };
            assert_eq!(all(CSP).len(), 1);
            (all(CSP).remove(0), all("ETag").remove(0))
        };
        let frames = |host: &str| {
            let (policy, _) = page(&[("host", host)]);
            let part = policy.split("; ").find(|p| p.starts_with("frame-src"));
            part.unwrap().to_string()
        };
        let none = "frame-src https://*.sail.box";
        assert_eq!(
            frames("life.x.ts.net:8443"),
            format!("{none} life.x.ts.net:*")
        );
        assert_eq!(frames("localhost"), format!("{none} localhost:*"));
        for host in ["", ":80", "a;script-src *:80", "a b:80", "[::1]:80", "*:80"] {
            assert_eq!(frames(host), none, "{host}");
        }
        assert_eq!(page(&[]).0, csp(None));
        let behind = [("host", "127.0.0.1:8420"), ("x-forwarded-host", "a.b:8443")];
        assert!(page(&behind).0.contains(" a.b:*;"));
        assert_ne!(page(&[("host", "a")]).1, page(&[("host", "b")]).1);
    }

    #[test]
    fn every_file_of_the_page_is_embedded() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("web");
        let mut dirs = vec![root.clone()];
        while let Some(dir) = dirs.pop() {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let path = e.path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                let name = path.strip_prefix(&root).unwrap().to_string_lossy();
                assert!(
                    name.ends_with(".md") || FILES.iter().any(|(p, _)| *p == name),
                    "add {name} to FILES"
                );
            }
        }
    }
}
