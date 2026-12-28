// web/gate.rs — The gate of a space: a port on 127.0.0.1 that asks for
// orchestra's sign-in and passes the rest on to the app (spaces.rs).
//
// One HTTP request per connection. Its head is checked and cleaned, and
// everything after it is copied as it is, so uploads, event streams and
// websockets work. Each app has an origin of its own that way: its page cannot
// use orchestra's API.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Error, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::fd::RawFd;
use std::sync::{mpsc, Mutex, MutexGuard};
use std::time::Duration;

use super::auth::{self, Access};
use super::spaces::{self, Space};
use super::{Req, Resp};
use crate::handover::{self, Work};
use crate::serve::{self, Head};

/// The ports with a listener, and its descriptor.
static LISTENING: Mutex<Option<HashMap<u16, RawFd>>> = Mutex::new(None);

/// Tailscale adds it to what comes from the public internet.
const FUNNEL: &str = "tailscale-funnel-request";
const HTML: &str = "text/html; charset=utf-8";
const CSP: &str = "content-security-policy";

/// How long an app may go on answering a client that has closed its side.
const ANSWER_TIME: Duration = Duration::from_secs(60);

/// How long a switch waits for a request to a space.
const REQUEST_WORK: Duration = Duration::from_secs(60);
/// The same for a websocket or an event stream, which may never end.
const STREAM_WORK: Duration = Duration::from_secs(2);

type Check<'a> = &'a dyn Fn(&Req, bool) -> Result<Access, Resp>;

// ---------------------------------------------------------------------------
// The listeners
// ---------------------------------------------------------------------------

/// Listen for every space, also for one added or removed later. `passed`: the
/// listeners of the build before a switch (handover.rs).
pub fn start(passed: Vec<TcpListener>) {
    for listener in passed {
        if let Ok(address) = listener.local_addr() {
            adopt(address.port(), listener);
        }
    }
    std::thread::spawn(|| loop {
        sync();
        std::thread::sleep(Duration::from_secs(2));
    });
}

/// The descriptors of the listeners.
pub fn fds() -> Vec<RawFd> {
    with_ports(|ports| ports.values().copied().collect())
}

fn with_ports<T>(f: impl FnOnce(&mut HashMap<u16, RawFd>) -> T) -> T {
    let mut ports: MutexGuard<_> = LISTENING.lock().unwrap_or_else(|e| e.into_inner());
    f(ports.get_or_insert_default())
}

fn sync() {
    static FAILED: Mutex<Vec<u16>> = Mutex::new(Vec::new());
    let Ok(spaces) = spaces::load() else {
        return;
    };
    let listening = with_ports(|ports| ports.clone());
    for s in spaces.iter().filter(|s| !listening.contains_key(&s.port)) {
        match TcpListener::bind(("127.0.0.1", s.port)) {
            Ok(listener) => adopt(s.port, listener),
            Err(e) => {
                let mut failed = FAILED.lock().unwrap_or_else(|e| e.into_inner());
                // One just added holds its port for a moment itself.
                if !failed.contains(&s.port) && !with_ports(|ports| ports.contains_key(&s.port)) {
                    eprintln!("space {}: port {}: {e}", s.id, s.port);
                    failed.push(s.port);
                }
            }
        }
    }
    for port in listening.keys().copied() {
        if !spaces.iter().any(|s| s.port == port) {
            // Wakes its loop, which finds no space and ends.
            let _ = TcpStream::connect(("127.0.0.1", port));
        }
    }
}

/// Answer on `listener` until no space has `port`.
pub fn adopt(port: u16, listener: TcpListener) {
    with_ports(|ports| ports.insert(port, handover::fd_of(&listener)));
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let work = handover::gate_connection();
            let Ok(spaces) = spaces::load() else {
                continue;
            };
            let Some(space) = spaces.into_iter().find(|s| s.port == port) else {
                break;
            };
            std::thread::spawn(move || {
                let _ = handle(stream, &space, &auth::space_access, ANSWER_TIME, &work);
            });
        }
        // In this order, so that `fds` never gives a closed descriptor.
        with_ports(|ports| {
            ports.remove(&port);
            drop(listener);
        });
    });
}

// ---------------------------------------------------------------------------
// One connection
// ---------------------------------------------------------------------------

fn handle(
    client: TcpStream,
    space: &Space,
    check: Check,
    limit: Duration,
    work: &Work,
) -> std::io::Result<()> {
    client.set_read_timeout(Some(Duration::from_secs(10)))?;
    client.set_nodelay(true)?;
    let mut from_client = BufReader::new(client.try_clone()?);
    let (raw, req) = match read_request(&mut from_client, &client)? {
        Ok(read) => read,
        Err(refused) => return refuse(client, from_client, &refused),
    };
    if req.header(FUNNEL).is_some() {
        let refused = Resp::new(403, "text/plain", "A space is not open to the internet.");
        return refuse(client, from_client, &refused);
    }
    let upgrade = req.header("upgrade").is_some()
        && req
            .header("connection")
            .is_some_and(|c| c.to_ascii_lowercase().contains("upgrade"));
    work.asked(if upgrade { STREAM_WORK } else { REQUEST_WORK });
    let access = match check(&req, upgrade) {
        Ok(access) => access,
        Err(refused) => return refuse(client, from_client, &refused),
    };
    let Ok(app) = connect(&space.address) else {
        let why = format!("Nothing answers at {} on this machine.", space.address);
        let refused = problem(space, "is not running", &why);
        return refuse(client, from_client, &refused);
    };
    app.set_nodelay(true)?;
    let to = Target::new(space, &req, access, upgrade);
    // An app that is gone already shows when its answer is read.
    let _ = (&app).write_all(request_head(&raw, &to).as_bytes());
    client.set_read_timeout(None)?;

    let up_app = app.try_clone()?;
    // Each side drops its sender when it is done.
    let (sending, sent) = mpsc::channel::<()>();
    let (_answering, answered) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        // From the reader: it may hold the start of the body.
        send_up(from_client, &up_app);
        drop(sending);
        // A client may be done sending and still wait for its answer, but it
        // may as well be gone, and the app may never notice. A websocket has
        // no answer to wait for.
        if !upgrade {
            let _ = up_app.shutdown(Shutdown::Write);
            let _ = answered.recv_timeout(limit);
        }
        // Wakes the reader of the answer, which a read timeout would not.
        let _ = up_app.shutdown(Shutdown::Both);
    });
    let mut from_app = BufReader::new(&app);
    let passed = match answer_head(&mut from_app) {
        Ok(head) => {
            if is_event_stream(&head) {
                work.at_most(STREAM_WORK);
            }
            pass_answer(&head, from_app, &client, &to)
        }
        // Nothing went to the client yet, so it can still be told.
        Err(_) => {
            let refused = if upgrade {
                Resp::new(502, "text/plain", "")
            } else {
                let why = format!("The app at {} closed the connection.", space.address);
                problem(space, "did not answer", &why)
            };
            let _ = app.shutdown(Shutdown::Both);
            let told = tell(&client, &refused);
            // Until the client is done: closing earlier can cut the page off.
            let _ = sent.recv_timeout(Duration::from_secs(10));
            told
        }
    };
    let _ = client.shutdown(Shutdown::Both);
    let _ = app.shutdown(Shutdown::Both);
    passed
}

/// Copy what the client sends to the app, until one of them ends.
fn send_up(mut client: impl BufRead, mut app: &TcpStream) {
    loop {
        let n = match client.fill_buf() {
            Ok([]) => return,
            Ok(bytes) if app.write_all(bytes).is_err() => {
                // The app takes no more, and may have answered: read on, or
                // the client gets a closed connection instead of the answer.
                let _ = std::io::copy(&mut client.take(serve::MAX_DRAIN), &mut std::io::sink());
                return;
            }
            Ok(bytes) => bytes.len(),
            Err(e) if e.kind() == ErrorKind::Interrupted => 0,
            Err(_) => {
                // The client is gone: nobody waits for the answer.
                let _ = app.shutdown(Shutdown::Both);
                return;
            }
        };
        client.consume(n);
    }
}

fn connect(address: &str) -> std::io::Result<TcpStream> {
    let address: SocketAddr = address.parse().map_err(Error::other)?;
    TcpStream::connect_timeout(&address, Duration::from_secs(5))
}

/// The head as it came and as read, or the answer that refuses it.
#[allow(clippy::type_complexity)]
fn read_request(
    from: &mut impl BufRead,
    client: &TcpStream,
) -> std::io::Result<Result<(String, Req), Resp>> {
    let Some(bytes) = head_bytes(from)? else {
        let refused = Resp::new(431, "text/plain", "The headers are too large.");
        return Ok(Err(refused));
    };
    match serve::read_head(&bytes[..], client.peer_addr()?.ip())? {
        Head::Req(req) => {
            let raw = String::from_utf8(bytes).map_err(Error::other)?;
            Ok(Ok((raw, req)))
        }
        Head::Bad(refused) => Ok(Err(refused)),
        Head::Nothing => Err(ErrorKind::UnexpectedEof.into()),
    }
}

/// The bytes up to and including the empty line; None when they are too many.
fn head_bytes(from: &mut impl BufRead) -> std::io::Result<Option<Vec<u8>>> {
    let mut from = from.take(serve::MAX_HEAD);
    let mut head = Vec::new();
    loop {
        let start = head.len();
        from.read_until(b'\n', &mut head)?;
        let line = &head[start..];
        if line == b"\r\n" || line == b"\n" {
            return Ok(Some(head));
        }
        if !line.ends_with(b"\n") {
            return match from.limit() {
                0 => Ok(None),
                _ => Err(ErrorKind::UnexpectedEof.into()),
            };
        }
    }
}

/// Each byte is one char (Latin-1), and `latin1` turns it back: a header may
/// hold bytes that are not UTF-8.
fn answer_head(from_app: &mut impl BufRead) -> std::io::Result<String> {
    loop {
        let head = head_bytes(from_app)?.ok_or(ErrorKind::InvalidData)?;
        let raw: String = head.into_iter().map(char::from).collect();
        // "100 Continue" and the like come before the answer itself.
        if !(100..200).contains(&status(&raw)) || status(&raw) == 101 {
            return Ok(raw);
        }
    }
}

fn latin1(head: &str) -> Vec<u8> {
    head.chars()
        .map(|c| u8::try_from(c).unwrap_or(b'?'))
        .collect()
}

/// Send on what the app answers, until it ends.
fn pass_answer(
    raw: &str,
    mut from_app: impl Read,
    mut client: &TcpStream,
    to: &Target,
) -> std::io::Result<()> {
    client.write_all(&latin1(&response_head(raw, to, &ancestors())))?;
    std::io::copy(&mut from_app, &mut client)?;
    Ok(())
}

fn is_event_stream(head: &str) -> bool {
    head.lines()
        .filter_map(|l| l.split_once(':'))
        .any(|(k, v)| {
            k.eq_ignore_ascii_case("content-type")
                && v.trim()
                    .to_ascii_lowercase()
                    .starts_with("text/event-stream")
        })
}

fn status(head: &str) -> u16 {
    let code = head.split_whitespace().nth(1);
    code.and_then(|c| c.parse().ok()).unwrap_or(0)
}

/// Who may show a space in a frame: orchestra's page and no other site.
fn ancestors() -> String {
    let port = auth::port();
    ancestors_at(auth::base_url(), auth::served_address(port), port)
}

/// `web_url` in config.json can name another address than the tailnet has.
fn ancestors_at(base: Option<String>, served: Option<String>, port: u16) -> String {
    let served = served.filter(|url| base.as_ref() != Some(url));
    let here = ["127.0.0.1", "localhost"].map(|host| format!("http://{host}:{port}"));
    let all = base.into_iter().chain(served).chain(here);
    all.collect::<Vec<_>>().join(" ")
}

// ---------------------------------------------------------------------------
// The gate's own answers
// ---------------------------------------------------------------------------

/// The page for an app that gives none, such as "Finance is not running".
fn problem(space: &Space, what: &str, why: &str) -> Resp {
    let (name, why) = (auth::escape(&space.name), auth::escape(why));
    let page = format!(
        "<!doctype html><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\">\
         <title>{name}</title><style>:root {{ color-scheme: light dark }} \
         body {{ font: 16px system-ui; margin: 20vh 24px; text-align: center }}</style>\
         <h1>{name} {what}</h1><p>{why}</p>\
         <p><a href=\"\">Try again</a></p>"
    );
    Resp::new(502, HTML, page)
}

/// Answer without the app.
fn refuse(client: TcpStream, rest: impl Read, resp: &Resp) -> std::io::Result<()> {
    tell(&client, resp)?;
    // Read on, so the browser gets the answer and not a closed connection.
    let _ = std::io::copy(&mut rest.take(serve::MAX_DRAIN), &mut std::io::sink());
    Ok(())
}

/// Not with `serve::write_resp`: its X-Frame-Options would keep the page out
/// of orchestra's frame.
fn tell(mut client: &TcpStream, resp: &Resp) -> std::io::Result<()> {
    let reason = match resp.status {
        401 => "Unauthorized",
        403 => "Forbidden",
        431 => "Request Header Fields Too Large",
        502 => "Bad Gateway",
        _ => "Bad Request",
    };
    let head = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\n\
         Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; frame-ancestors {}\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n",
        resp.status,
        resp.content_type,
        resp.body.len(),
        ancestors(),
    );
    client.write_all(head.as_bytes())?;
    client.write_all(&resp.body)?;
    client.shutdown(Shutdown::Write)
}

// ---------------------------------------------------------------------------
// The heads
// ---------------------------------------------------------------------------

/// How one request goes to the app, and its answer back.
struct Target {
    space_id: String,
    /// Where the gate reaches the app: "127.0.0.1:8765".
    address: String,
    /// What the app is told its address is.
    host: String,
    origin: String,
    /// The origins the gate has for the browser.
    own_origins: Vec<String>,
    access: Access,
    upgrade: bool,
}

impl Target {
    fn new(space: &Space, req: &Req, access: Access, upgrade: bool) -> Self {
        // An app on the tailnet may accept only its address there.
        let port = space
            .address
            .rsplit(':')
            .next()
            .and_then(|p| p.parse().ok());
        let origin = port
            .filter(|_| access.by_tailscale)
            .and_then(auth::served_address)
            .unwrap_or_else(|| format!("http://{}", space.address));
        let host = origin.split_once("://").map_or("", |(_, host)| host);
        let asked = ["host", "x-forwarded-host"].iter();
        let asked = asked
            .filter_map(|h| req.header(h))
            .filter(|h| !h.is_empty());
        Self {
            space_id: space.id.clone(),
            address: space.address.clone(),
            host: host.to_string(),
            own_origins: asked
                .flat_map(|h| [format!("http://{h}"), format!("https://{h}")])
                .collect(),
            origin,
            access,
            upgrade,
        }
    }

    /// Before the names of the app's cookies: a browser shares cookies between
    /// all ports of a host, orchestra's sign-in included.
    fn cookie_prefix(&self) -> String {
        format!("space_{}_", self.space_id)
    }
}

/// Not trim(): in an answer's head, a char such as U+00A0 is part of a word.
const BLANK: [char; 3] = [' ', '\t', '\r'];

/// The header lines of a head as (name in lower case, name, value).
fn headers(raw: &str) -> impl Iterator<Item = (String, &str, &str)> {
    raw.lines()
        .skip(1)
        .filter(|l| !l.starts_with([' ', '\t']))
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| {
            (
                k.trim().to_ascii_lowercase(),
                k.trim(),
                v.trim_matches(BLANK),
            )
        })
}

fn request_head(raw: &str, to: &Target) -> String {
    let line = raw.lines().next().unwrap_or_default();
    let line: Vec<&str> = line.split_whitespace().take(2).collect();
    let mut head = format!("{} HTTP/1.1\r\nHost: {}\r\n", line.join(" "), to.host);
    let mut put = |name: &str, value: &str| head.push_str(&format!("{name}: {value}\r\n"));
    let prefix = to.cookie_prefix();
    let mut cookies: Vec<&str> = Vec::new();
    for (key, name, value) in headers(raw) {
        match key.as_str() {
            "host" | "connection" | "x-forwarded-host" | "expect" | "keep-alive" => {}
            "origin" => {
                let own = to.own_origins.iter().any(|o| o.eq_ignore_ascii_case(value));
                put(name, if own { &to.origin } else { value });
            }
            "referer" => {
                let mut own = to.own_origins.iter();
                let path = own.find_map(|o| value.strip_prefix(o.as_str())?.strip_prefix('/'));
                if let Some(path) = path {
                    put(name, &format!("{}/{path}", to.origin));
                }
            }
            "cookie" => {
                let all = value.split(';').map(str::trim);
                cookies.extend(all.filter_map(|c| c.strip_prefix(prefix.as_str())));
            }
            "authorization" if to.access.by_token_header => {}
            k if k.starts_with("proxy-") => {}
            k if k.starts_with("tailscale-") && !to.access.by_tailscale => {}
            _ => put(name, value),
        }
    }
    if !cookies.is_empty() {
        put("Cookie", &cookies.join("; "));
    }
    put("Connection", if to.upgrade { "Upgrade" } else { "close" });
    head.push_str("\r\n");
    head
}

fn response_head(raw: &str, to: &Target, ancestors: &str) -> String {
    let line = raw.lines().next().unwrap_or_default();
    let rest = line.split_once(' ').map_or("", |(_, rest)| rest);
    let mut head = format!("HTTP/1.1 {rest}\r\n");
    let mut put = |name: &str, value: &str| head.push_str(&format!("{name}: {value}\r\n"));
    for (key, name, value) in headers(raw) {
        match key.as_str() {
            "x-frame-options" | "connection" | "keep-alive" => {}
            CSP => {
                let policy = without_ancestors(value);
                if !policy.is_empty() {
                    put(name, &policy);
                }
            }
            "set-cookie" => {
                let is_domain = |part: &str| {
                    let name = part.split('=').next().unwrap_or_default();
                    name.trim().eq_ignore_ascii_case("domain")
                };
                let mut parts = value.split(';');
                let cookie = parts.next().unwrap_or_default();
                let attributes: Vec<&str> = parts.filter(|p| !is_domain(p)).collect();
                let all = std::iter::once(cookie).chain(attributes);
                let all: Vec<&str> = all.collect();
                put(name, &format!("{}{}", to.cookie_prefix(), all.join(";")));
            }
            "location" => put(name, &location(value, to)),
            _ => put(name, value),
        }
    }
    put(
        "Content-Security-Policy",
        &format!("frame-ancestors {ancestors}"),
    );
    let switches = status(raw) == 101;
    put("Connection", if switches { "Upgrade" } else { "close" });
    head.push_str("\r\n");
    head
}

/// One header can hold several policies, with commas between them.
fn without_ancestors(value: &str) -> String {
    let rest = |policy: &str| {
        let parts = policy.split(';').map(str::trim).filter(|part| {
            let name = part.split_whitespace().next().unwrap_or_default();
            !name.is_empty() && !name.eq_ignore_ascii_case("frame-ancestors")
        });
        parts.collect::<Vec<_>>().join("; ")
    };
    let policies = value.split(',').map(rest).filter(|p| !p.is_empty());
    policies.collect::<Vec<_>>().join(", ")
}

/// A redirect to the app's own address stays at the gate.
fn location(value: &str, to: &Target) -> String {
    let direct = format!("http://{}", to.address);
    let own = [to.origin.as_str(), direct.as_str()];
    let path = own.iter().find_map(|o| {
        let rest = value.strip_prefix(o)?;
        // "http://127.0.0.1:87651" is another address than "…:8765".
        (rest.is_empty() || rest.starts_with(['/', '?', '#'])).then_some(rest)
    });
    match path {
        None => value.to_string(),
        // Alone, "//x" would name another host.
        Some(path) if path.starts_with("//") => format!("/.{path}"),
        Some(path) if path.starts_with('/') => path.to_string(),
        Some(path) => format!("/{path}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const COOKIE: Access = Access {
        by_tailscale: false,
        by_token_header: false,
    };
    const TAILSCALE: Access = Access {
        by_tailscale: true,
        by_token_header: false,
    };

    fn target(access: Access) -> Target {
        Target {
            space_id: "app".into(),
            address: "127.0.0.1:8765".into(),
            host: "box.ts.net:9443".into(),
            origin: "https://box.ts.net:9443".into(),
            own_origins: vec![
                "http://box.ts.net:8451".into(),
                "https://box.ts.net:8451".into(),
            ],
            access,
            upgrade: false,
        }
    }

    fn sent(access: Access, lines: &[&str]) -> String {
        let raw = format!("GET /x?y=1 HTTP/1.0\r\n{}\r\n\r\n", lines.join("\r\n"));
        request_head(&raw, &target(access))
    }

    fn got(lines: &[&str]) -> String {
        let raw = format!("HTTP/1.0 200 OK\r\n{}\r\n\r\n", lines.join("\r\n"));
        response_head(&raw, &target(COOKIE), "https://box.ts.net:8443")
    }

    fn lines<'a>(head: &'a str, name: &str) -> Vec<&'a str> {
        let named = headers(head).filter(|(k, _, _)| *k == name.to_ascii_lowercase());
        named.map(|(_, _, v)| v).collect()
    }

    #[test]
    fn the_app_gets_no_sign_in_of_orchestra() {
        let forged = [
            "Host: box.ts.net:8451",
            "Host: evil",
            "Cookie: orchestra_token=ab12; space_app_sid=1; space_other_sid=2; sid=3",
            "cookie : space_app_b=2; space_app-2_c=3",
            "Tailscale-User-Login: x@evil",
            "Proxy-Authorization: x",
            "X-Forwarded-Host: box.ts.net:8451",
            " folded: orchestra_token=ab12",
            "no colon orchestra_token",
            "Accept: */*",
        ];
        let head = sent(COOKIE, &forged);
        assert_eq!(
            head,
            "GET /x?y=1 HTTP/1.1\r\nHost: box.ts.net:9443\r\nAccept: */*\r\n\
             Cookie: sid=1; b=2\r\nConnection: close\r\n\r\n"
        );
        assert!(lines(&sent(COOKIE, &["Cookie: orchestra_token=ab12"]), "cookie").is_empty());
        let bearer = ["Authorization: Bearer ab12"];
        let by_header = Access {
            by_token_header: true,
            ..COOKIE
        };
        assert!(lines(&sent(by_header, &bearer), "authorization").is_empty());
        // Else it is the app's own.
        assert_eq!(lines(&sent(COOKIE, &bearer), "authorization").len(), 1);
        let login = ["Tailscale-User-Login: me@example.com"];
        let head = sent(TAILSCALE, &login);
        assert_eq!(lines(&head, "tailscale-user-login"), ["me@example.com"]);
    }

    #[test]
    fn the_app_sees_its_own_address() {
        let head = sent(
            TAILSCALE,
            &[
                "Host: box.ts.net:8451",
                "Origin: https://box.ts.net:8451",
                "Referer: https://box.ts.net:8451/a?b",
                "Connection: keep-alive",
                "Keep-Alive: 5",
                "Expect: 100-continue",
                "Transfer-Encoding: chunked",
                "Content-Length: 3",
            ],
        );
        assert_eq!(lines(&head, "host"), ["box.ts.net:9443"]);
        assert_eq!(lines(&head, "origin"), ["https://box.ts.net:9443"]);
        assert_eq!(lines(&head, "referer"), ["https://box.ts.net:9443/a?b"]);
        assert_eq!(lines(&head, "connection"), ["close"]);
        assert_eq!(lines(&head, "transfer-encoding"), ["chunked"]);
        assert_eq!(lines(&head, "content-length"), ["3"]);
        for gone in ["keep-alive", "expect"] {
            assert!(lines(&head, gone).is_empty(), "{gone}");
        }
        // Not known on the tailnet: the address on this machine.
        let space = Space {
            id: "app".into(),
            name: "App".into(),
            icon: String::new(),
            address: "127.0.0.1:8765".into(),
            port: 8451,
        };
        let raw = "GET / HTTP/1.1\r\nHost: a:1\r\nX-Forwarded-Host: b:2\r\n\r\n";
        let Ok(Head::Req(req)) = serve::read_head(raw.as_bytes(), "127.0.0.1".parse().unwrap())
        else {
            panic!("not read");
        };
        let to = Target::new(&space, &req, TAILSCALE, true);
        assert_eq!(to.host, "127.0.0.1:8765");
        assert_eq!(to.origin, "http://127.0.0.1:8765");
        assert_eq!(
            to.own_origins,
            ["http://a:1", "https://a:1", "http://b:2", "https://b:2"]
        );
        assert_eq!(lines(&request_head(raw, &to), "connection"), ["Upgrade"]);
    }

    #[test]
    fn another_sites_origin_stays() {
        for origin in ["https://evil.example", "null", "https://box.ts.net:8443"] {
            let origin_line = format!("Origin: {origin}");
            let referer = format!("Referer: {origin}/x");
            let head = sent(TAILSCALE, &[&origin_line, &referer]);
            assert_eq!(lines(&head, "origin"), [origin]);
            assert!(lines(&head, "referer").is_empty());
        }
        let near = ["Referer: https://box.ts.net:84510/x"];
        assert!(lines(&sent(TAILSCALE, &near), "referer").is_empty());
    }

    #[test]
    fn an_answer_can_be_framed_by_orchestra_only() {
        let ours = "frame-ancestors https://box.ts.net:8443";
        let head = got(&[
            "X-Frame-Options: DENY",
            "Content-Security-Policy: default-src 'self'; Frame-Ancestors 'none'; img-src *",
            "content-security-policy: frame-ancestors 'none'",
            "Content-Security-Policy: a b, frame-ancestors *",
            "Content-Type: text/html",
            "Connection: keep-alive",
            "Keep-Alive: timeout=5",
        ]);
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
        assert_eq!(
            lines(&head, CSP),
            ["default-src 'self'; img-src *", "a b", ours]
        );
        assert!(lines(&head, "x-frame-options").is_empty());
        assert!(lines(&head, "keep-alive").is_empty());
        assert_eq!(lines(&head, "connection"), ["close"]);
        assert_eq!(lines(&head, "content-type"), ["text/html"]);
        assert_eq!(lines(&got(&[]), CSP), [ours]);
        let raw =
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: upgrade\r\n\r\n";
        let head = response_head(raw, &target(COOKIE), "x");
        assert_eq!(lines(&head, "connection"), ["Upgrade"]);
        assert_eq!(lines(&head, "upgrade"), ["websocket"]);
    }

    #[test]
    fn cookies_of_an_app_are_its_own() {
        let head = got(&[
            "Set-Cookie: sid=1; Path=/; Domain=ts.net; HttpOnly",
            "Set-Cookie: orchestra_token=x; domain = ts.net",
            "Set-Cookie: plain",
        ]);
        assert_eq!(
            lines(&head, "set-cookie"),
            [
                "space_app_sid=1; Path=/; HttpOnly",
                "space_app_orchestra_token=x",
                "space_app_plain"
            ]
        );
    }

    #[test]
    fn redirects_stay_in_the_space() {
        for (from, to) in [
            ("https://box.ts.net:9443/a?b", "/a?b"),
            ("https://box.ts.net:9443", "/"),
            ("http://127.0.0.1:8765/a", "/a"),
            ("http://127.0.0.1:8765?q", "/?q"),
            ("http://127.0.0.1:8765//evil.example/", "/.//evil.example/"),
            ("http://127.0.0.1:87651/a", "http://127.0.0.1:87651/a"),
            ("/a", "/a"),
            ("https://example.com/", "https://example.com/"),
        ] {
            let line = format!("Location: {from}");
            assert_eq!(lines(&got(&[&line]), "location"), [to], "{from}");
        }
    }

    fn space_at(app: &TcpListener) -> Space {
        Space {
            id: "app".into(),
            name: "My <app>".into(),
            icon: String::new(),
            address: app.local_addr().unwrap().to_string(),
            port: 0,
        }
    }

    /// What `app` makes of one connection, and what a client gets that sends
    /// `request` through the gate.
    fn through(
        request: &[u8],
        app: impl FnOnce(TcpStream) + Send + 'static,
        check: Check,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let space = space_at(&listener);
        let app = std::thread::spawn(move || app(listener.accept().unwrap().0));
        let answer = pass(request, &space, check);
        app.join().unwrap();
        answer
    }

    fn pass(request: &[u8], space: &Space, check: Check) -> String {
        String::from_utf8(pass_bytes(request, space, check)).unwrap()
    }

    fn pass_bytes(request: &[u8], space: &Space, check: Check) -> Vec<u8> {
        let gate = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(gate.local_addr().unwrap()).unwrap();
        client.write_all(request).unwrap();
        // The client is done sending, and still gets its answer. A websocket
        // that closes gets none.
        if !request.windows(8).any(|w| w == b"Upgrade:") {
            client.shutdown(Shutdown::Write).unwrap();
        }
        let reading = std::thread::spawn(move || {
            let mut answer = Vec::new();
            client.read_to_end(&mut answer).unwrap();
            answer
        });
        let _ = handle(
            gate.accept().unwrap().0,
            space,
            check,
            LIMIT,
            &handover::gate_connection(),
        );
        reading.join().unwrap()
    }

    #[test]
    fn an_event_stream_is_told_by_its_type() {
        for (head, is) in [
            (
                "HTTP/1.1 200 OK\r\ncontent-type: Text/Event-Stream; charset=utf-8\r\n\r\n",
                true,
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nX: text/event-stream\r\n\r\n",
                false,
            ),
        ] {
            assert_eq!(is_event_stream(head), is, "{head}");
        }
    }

    const LIMIT: Duration = Duration::from_secs(20);
    const ANYONE: Check = &|_, _| Ok(COOKIE);

    #[test]
    fn a_body_and_a_stream_pass_unchanged() {
        const BODY: &str = "5\r\nhello\r\n0\r\n\r\n";
        const ANSWER: &str = "3\r\none\r\n3\r\ntwo\r\n0\r\n\r\n";
        let request =
            format!("POST /up HTTP/1.1\r\nHost: a:1\r\nTransfer-Encoding: chunked\r\n\r\n{BODY}");
        let app = |app: TcpStream| {
            let mut reader = BufReader::new(&app);
            let head = String::from_utf8(head_bytes(&mut reader).unwrap().unwrap()).unwrap();
            assert!(head.starts_with("POST /up HTTP/1.1\r\n"));
            assert_eq!(lines(&head, "transfer-encoding"), ["chunked"]);
            let mut body = String::new();
            reader.read_to_string(&mut body).unwrap();
            assert_eq!(body, BODY);
            let head = "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
            (&app).write_all(head.as_bytes()).unwrap();
            let (first, rest) = ANSWER.split_at(8);
            (&app).write_all(first.as_bytes()).unwrap();
            std::thread::sleep(Duration::from_millis(20));
            (&app).write_all(rest.as_bytes()).unwrap();
        };
        let answer = through(request.as_bytes(), app, ANYONE);
        let (head, body) = answer.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
        assert_eq!(body, ANSWER);
    }

    #[test]
    fn an_upgrade_passes_bytes_both_ways() {
        let request = b"GET /ws HTTP/1.1\r\nHost: a:1\r\nUpgrade: websocket\r\n\
            Connection: keep-alive, Upgrade\r\n\r\nping";
        let app = |mut app: TcpStream| {
            let mut reader = BufReader::new(app.try_clone().unwrap());
            let head = String::from_utf8(head_bytes(&mut reader).unwrap().unwrap()).unwrap();
            assert_eq!(lines(&head, "connection"), ["Upgrade"]);
            assert_eq!(lines(&head, "upgrade"), ["websocket"]);
            let head = "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n";
            app.write_all(head.as_bytes()).unwrap();
            let mut ping = [0; 4];
            reader.read_exact(&mut ping).unwrap();
            assert_eq!(&ping, b"ping");
            app.write_all(b"pong").unwrap();
        };
        let check = |_: &Req, upgrade: bool| {
            assert!(upgrade);
            Ok(COOKIE)
        };
        let answer = through(request, app, &check);
        assert!(answer.starts_with("HTTP/1.1 101 "), "{answer}");
        assert!(answer.ends_with("\r\n\r\npong"), "{answer}");
    }

    #[test]
    fn a_header_that_is_not_utf8_passes_unchanged() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let space = space_at(&listener);
        // "é" in Latin-1, and "à" in UTF-8 at the end, whose last byte is A0.
        let line = b"\r\nContent-Disposition: filename=\"caf\xe9.csv\"\r\nX-Name: \xc3\xa0\r\n";
        let app = std::thread::spawn(move || {
            let mut app = listener.accept().unwrap().0;
            head_bytes(&mut BufReader::new(&app)).unwrap();
            app.write_all(&[b"HTTP/1.1 200 OK", &line[..], b"\r\n"].concat())
                .unwrap();
        });
        let answer = pass_bytes(b"GET / HTTP/1.1\r\nHost: a:1\r\n\r\n", &space, ANYONE);
        app.join().unwrap();
        assert!(answer.windows(line.len()).any(|w| w == line), "{answer:?}");
    }

    #[test]
    fn a_connection_ends_after_its_client() {
        let get = "GET / HTTP/1.1\r\nHost: a:1\r\n\r\n";
        let upgrade = "GET / HTTP/1.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n";
        let short = Duration::from_millis(100);
        for (request, answer, limit) in [
            (get, "", short),
            (get, "HTTP/1.1 200 OK\r\n\r\ndata: one\n\n", short),
            // At once, however long an answer may take.
            (upgrade, "HTTP/1.1 101 Switching Protocols\r\n\r\n", LIMIT),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let gate = TcpListener::bind("127.0.0.1:0").unwrap();
            let space = space_at(&listener);
            let mut client = TcpStream::connect(gate.local_addr().unwrap()).unwrap();
            client.write_all(request.as_bytes()).unwrap();
            let stream = gate.accept().unwrap().0;
            let (done, ended) = mpsc::channel();
            std::thread::spawn(move || {
                let _ = handle(stream, &space, ANYONE, limit, &handover::gate_connection());
                let _ = done.send(());
            });
            // The app stays silent from here on, and never closes.
            let mut app = listener.accept().unwrap().0;
            app.write_all(answer.as_bytes()).unwrap();
            assert!(
                ended.recv_timeout(short * 3).is_err(),
                "the client is there"
            );
            drop(client);
            let ended = ended.recv_timeout(Duration::from_secs(10));
            assert!(ended.is_ok(), "{request} {answer}");
        }
    }

    #[test]
    fn every_address_of_orchestra_may_frame_a_space() {
        let url = |s: &str| Some(s.to_string());
        let here = "http://127.0.0.1:8420 http://localhost:8420";
        let (a, b) = ("https://a.example", "https://b.ts.net:8443");
        assert_eq!(ancestors_at(None, None, 8420), here);
        assert_eq!(ancestors_at(url(b), url(b), 8420), format!("{b} {here}"));
        assert_eq!(
            ancestors_at(url(a), url(b), 8420),
            format!("{a} {b} {here}")
        );
        assert_eq!(ancestors_at(url(a), None, 8420), format!("{a} {here}"));
    }

    #[test]
    fn an_app_that_hangs_up_says_so() {
        fn read_then(app: TcpStream, answer: &str) {
            head_bytes(&mut BufReader::new(&app)).unwrap();
            (&app).write_all(answer.as_bytes()).unwrap();
        }
        let get: &[u8] = b"GET / HTTP/1.1\r\nHost: a:1\r\n\r\n";
        let mut upload = b"POST / HTTP/1.1\r\nHost: a:1\r\nContent-Length: 200000\r\n\r\n".to_vec();
        upload.resize(upload.len() + 200_000, b'x');
        let half = |app| read_then(app, "HTTP/1.1 200 OK\r\nContent-Type: te");
        for answer in [
            through(get, drop, ANYONE),
            through(&upload, drop, ANYONE),
            through(get, half, ANYONE),
        ] {
            assert!(answer.starts_with("HTTP/1.1 502 "), "{answer}");
            assert!(answer.contains("My &lt;app&gt; did not answer"));
            assert!(answer.contains("The app at 127.0.0.1:"));
            assert!(answer.contains(" closed the connection."));
            assert!(answer.contains("Try again"));
            assert!(lines(&answer, "x-frame-options").is_empty());
        }
        let upgrade = b"GET / HTTP/1.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n";
        let answer = through(upgrade, drop, ANYONE);
        assert!(answer.starts_with("HTTP/1.1 502 "), "{answer}");
        assert!(answer.ends_with("\r\n\r\n"), "{answer}");
        // Once the answer has begun, nothing is added.
        let cut = |app| read_then(app, "HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc");
        let answer = through(get, cut, ANYONE);
        assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
        assert!(answer.ends_with("\r\n\r\nabc"), "{answer}");
    }

    #[test]
    fn an_app_that_is_off_says_so() {
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let space = space_at(&closed);
        drop(closed);
        let request = b"GET / HTTP/1.1\r\nHost: a:1\r\n\r\n";
        let answer = pass(request, &space, ANYONE);
        assert!(answer.starts_with("HTTP/1.1 502 "), "{answer}");
        assert!(answer.contains("My &lt;app&gt; is not running"));
        assert!(lines(&answer, "x-frame-options").is_empty());
        assert!(lines(&answer, CSP)[0].contains("frame-ancestors http://127.0.0.1:"));
        let refused = pass(request, &space, &|_, _| {
            Err(Resp::new(401, HTML, "sign in"))
        });
        assert!(refused.starts_with("HTTP/1.1 401 "), "{refused}");
        let funnel = b"GET / HTTP/1.1\r\nTailscale-Funnel-Request: ?1\r\n\r\n";
        assert!(pass(funnel, &space, ANYONE).starts_with("HTTP/1.1 403 "));
        let long = format!("GET / HTTP/1.1\r\nA: {}\r\n\r\n", "x".repeat(70_000));
        assert!(pass(long.as_bytes(), &space, ANYONE).starts_with("HTTP/1.1 431 "));
    }
}
