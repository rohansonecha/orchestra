// push/send.rs — One notification to one device, through the push service of
// its browser. The endpoint comes from a page, so only the known services are
// asked: a made-up one must not reach an address inside this network. Logs
// name the service and the device's id, never the endpoint: whoever has it
// can send to the device.

use std::io::Write;
use std::process::{Command, Stdio};
use std::time::Duration;

use ring::digest::{digest, SHA256};
use serde_json::Value;

use super::crypto::{b64url, encrypt, unb64url, Vapid};
use super::Device;
use crate::db::Db;
use crate::sailbox::{quoted, Private};
use crate::session::unix_now;

const HOSTS: &[&str] = &["fcm.googleapis.com", "updates.push.services.mozilla.com"];
const DOMAINS: &[&str] = &[".push.apple.com", ".notify.windows.com"];
/// The push service of the Chromium that Playwright installs.
const TEST_HOST: &str = "jmt17.google.com";
/// The push service of a test, such as `http://127.0.0.1:1234`.
const TEST_ORIGIN: &str = "ORCHESTRA_PUSH_TEST_ORIGIN";
const MAX_ENDPOINT: usize = 1024;

/// How long a push service keeps a message for a device that is off.
const TTL_SECS: u32 = 43_200;
/// Seconds before the second and the third try.
const WAITS: &[u64] = &[5, 30];
/// The longest wait that a push service may ask for, in seconds.
const MAX_WAIT: u64 = 60;

/// Where an endpoint is.
#[derive(Debug, PartialEq, Eq)]
pub struct Origin {
    /// `https://<host>`
    pub origin: String,
    pub host: String,
    /// A test's own server, without https.
    plain: bool,
}

pub fn check_endpoint(url: &str) -> Result<Origin, String> {
    let test = std::env::var(TEST_ORIGIN)
        .ok()
        .filter(|_| crate::tmux::test_mode());
    check(url, crate::tmux::test_mode(), test.as_deref())
}

fn check(url: &str, test_mode: bool, test_origin: Option<&str>) -> Result<Origin, String> {
    let no = |why: &str| Err(format!("not a push address: {why}"));
    if url.len() > MAX_ENDPOINT {
        return no("too long");
    }
    if !url
        .chars()
        .all(|c| c.is_ascii_graphic() && !matches!(c, '"' | '\'' | '\\'))
    {
        return no("characters that do not belong in one");
    }
    if let Some(origin) = test_origin.filter(|o| {
        url.strip_prefix(o)
            .is_some_and(|path| path.starts_with('/'))
    }) {
        return Ok(Origin {
            origin: origin.into(),
            host: origin.trim_start_matches("http://").into(),
            plain: true,
        });
    }
    let Some(rest) = url.strip_prefix("https://") else {
        return no("it must begin with https://");
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return no("it has a user name");
    }
    let host = match authority.split_once(':') {
        Some((host, "443")) => host,
        Some(_) => return no("it has a port"),
        None => authority,
    };
    if !host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
    {
        return no("characters that do not belong in a host name");
    }
    let known = HOSTS.contains(&host)
        || DOMAINS.iter().any(|d| host.ends_with(d))
        || (test_mode && host == TEST_HOST);
    if !known {
        return no("not a push service that orchestra knows");
    }
    Ok(Origin {
        origin: format!("https://{host}"),
        host: host.into(),
        plain: false,
    })
}

/// The browser's public key and its secret, decoded.
pub fn check_keys(p256dh: &str, auth: &str) -> Result<(Vec<u8>, Vec<u8>), String> {
    let public = unb64url(p256dh).filter(|k| k.len() == 65 && k[0] == 4);
    let auth = unb64url(auth).filter(|a| a.len() == 16);
    public
        .zip(auth)
        .ok_or_else(|| "not the keys of a push subscription".into())
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Sent,
    /// The subscription has expired, or the user took the permission away.
    Gone,
    /// Why not now, and after how many seconds the service wants the next try.
    Later(String, Option<u64>),
    Refused(String),
}

/// The `Topic` header for `tag`: the same for the same tag. Apple refused the
/// tag itself, `need-` and 16 hex digits, with 400 BadWebPushTopic: 21
/// characters, which are not the base64url of anything. This is always 32, the
/// most that RFC 8030 allows, and can be decoded.
fn topic(tag: &str) -> String {
    b64url(&digest(&SHA256, tag.as_bytes()).as_ref()[..24])
}

/// Send `payload` once. A later message with the same `tag` replaces one
/// that the device has not got yet.
fn post(device: &Device, payload: &[u8], tag: &str) -> Outcome {
    request(device, payload, tag).unwrap_or_else(Outcome::Refused)
}

fn request(device: &Device, payload: &[u8], tag: &str) -> Result<Outcome, String> {
    let to = check_endpoint(&device.endpoint)?;
    let (p256dh, auth) = check_keys(&device.p256dh, &device.auth)?;
    let body = encrypt(&p256dh, &auth, payload)?;
    let vapid = Vapid::load().map_err(|e| format!("the key of the notifications: {e}"))?;
    let signature = vapid.header(&to.origin, unix_now())?;
    // Lives until curl has read it.
    let file = Private::new(&body).map_err(|e| format!("no temporary file: {e}"))?;
    let mut config = format!(
        "url = {}\nrequest = POST\ngloboff\ninclude\nmax-time = 20\nconnect-timeout = 10\n\
         proto = {}\nmax-redirs = 0\nmax-filesize = 65536\ndata-binary = {}\n\
         write-out = \"\\n%{{http_code}}\"\n",
        quoted(&device.endpoint),
        quoted(if to.plain { "=http,https" } else { "=https" }),
        quoted(&format!("@{}", file.0.to_string_lossy())),
    );
    for header in [
        &format!("Authorization: {signature}"),
        &format!("TTL: {TTL_SECS}"),
        "Urgency: high",
        &format!("Topic: {}", topic(tag)),
        "Content-Encoding: aes128gcm",
        "Content-Type: application/octet-stream",
    ] {
        config += &format!("header = {}\n", quoted(header));
    }
    // What curl says about a failure can hold the address: it is not used.
    let mut child = Command::new("curl")
        .args(["-q", "-sS", "-K", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to run curl: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(config.as_bytes());
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("curl failed: {e}"))?;
    drop(file);
    let text = String::from_utf8_lossy(&out.stdout);
    let (answer, status) = text.rsplit_once('\n').unwrap_or(("", "0"));
    Ok(outcome(
        &to.host,
        status.trim().parse().unwrap_or(0),
        answer,
    ))
}

/// What an answer means; `answer` is its head and body.
fn outcome(host: &str, status: u16, answer: &str) -> Outcome {
    let (head, body) = answer.rsplit_once("\r\n\r\n").unwrap_or((answer, ""));
    match status {
        200..=202 => Outcome::Sent,
        404 | 410 => Outcome::Gone,
        0 => Outcome::Later(format!("{host} did not answer"), None),
        429 | 500..=599 => {
            let after = head.lines().find_map(|l| {
                let (name, value) = l.split_once(':')?;
                let ours = name.eq_ignore_ascii_case("retry-after");
                ours.then(|| value.trim().parse::<u64>().ok())?
            });
            Outcome::Later(
                format!("{host} answered {status}"),
                after.map(|s| s.min(MAX_WAIT)),
            )
        }
        _ => {
            let said: Value = serde_json::from_str(body).unwrap_or_default();
            let reason: String = said["reason"]
                .as_str()
                .unwrap_or("")
                .chars()
                .filter(|c| !c.is_control())
                .take(60)
                .collect();
            let text = format!("{host} answered {status} {reason}");
            Outcome::Refused(text.trim_end().into())
        }
    }
}

/// What a push service gets for a device.
pub struct Message {
    pub payload: Vec<u8>,
    /// The tag it is about; the header gets a hash of it.
    pub topic: String,
}

/// Send `first` to `device`, again after a while when its push service is
/// busy, and record the result. `tried` is called after the first try, when
/// others need not wait any longer. `again` gives what a later try sends: none
/// when it is over by then; the same as before when that cannot be read.
pub fn deliver(
    db: &Db,
    device: &Device,
    first: Message,
    tried: impl FnOnce(),
    again: &dyn Fn() -> Result<Option<Message>, String>,
) -> Result<(), String> {
    let post = |m: &Message| post(device, &m.payload, &m.topic);
    tries(db, device, first, WAITS, &post, tried, again)
}

/// `deliver` with one try, for someone who waits for the result.
pub fn deliver_now(db: &Db, device: &Device, message: Message) -> Result<(), String> {
    let post = |m: &Message| post(device, &m.payload, &m.topic);
    tries(db, device, message, &[], &post, || (), &|| Ok(None))
}

fn tries(
    db: &Db,
    device: &Device,
    mut message: Message,
    waits: &[u64],
    post: &dyn Fn(&Message) -> Outcome,
    tried: impl FnOnce(),
    again: &dyn Fn() -> Result<Option<Message>, String>,
) -> Result<(), String> {
    let log = |topic: &str, why: &str| {
        crate::watch::log(&format!("notification {topic} to {}: {why}", device.id));
    };
    let mut tried = Some(tried);
    let mut waits = waits.iter();
    let result = loop {
        let outcome = post(&message);
        if let Some(tried) = tried.take() {
            tried();
        }
        let topic = &message.topic;
        match outcome {
            Outcome::Sent => break Ok(()),
            Outcome::Gone => {
                let why = "The subscription of this device has expired.";
                log(topic, "expired");
                if let Err(e) = db.expire_push_device(&device.id, &device.endpoint, unix_now()) {
                    log(topic, &format!("not recorded: {e}"));
                }
                return Err(why.into());
            }
            Outcome::Refused(why) => {
                log(topic, &why);
                break Err(why);
            }
            Outcome::Later(why, after) => {
                log(topic, &why);
                let Some(wait) = waits.next() else {
                    break Err(why);
                };
                std::thread::sleep(Duration::from_secs(after.unwrap_or(*wait)));
                match again() {
                    Ok(Some(next)) => message = next,
                    Ok(None) => {
                        log(topic, "no longer needed");
                        return Err(why);
                    }
                    Err(e) => log(topic, &format!("not looked at again: {e}")),
                }
            }
        }
    };
    let sent_at = result.is_ok().then(unix_now);
    let error = result.as_ref().err().map_or("", String::as_str);
    if let Err(e) = db.set_push_result(&device.id, sent_at, error) {
        log(&message.topic, &format!("not recorded: {e}"));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn only_known_push_services() {
        let long = format!("https://fcm.googleapis.com/{}", "a".repeat(2000));
        for (url, host) in [
            (
                "https://fcm.googleapis.com/fcm/send/a:b-c",
                Some("fcm.googleapis.com"),
            ),
            ("https://web.push.apple.com/QAb", Some("web.push.apple.com")),
            (
                "https://web.push.apple.com:443/QAb",
                Some("web.push.apple.com"),
            ),
            (
                "https://updates.push.services.mozilla.com/wpush/v2/gA",
                Some("updates.push.services.mozilla.com"),
            ),
            (
                "https://wns2-db5p.notify.windows.com/w/?token=B%2b",
                Some("wns2-db5p.notify.windows.com"),
            ),
            ("http://fcm.googleapis.com/a", None),
            ("https://127.0.0.1/a", None),
            ("https://localhost/a", None),
            ("https://[::1]/a", None),
            ("https://fcm.googleapis.com.evil.com/a", None),
            ("https://fcm.googleapis.com@10.0.0.1/", None),
            ("https://10.0.0.1?@fcm.googleapis.com/", None),
            ("https://10.0.0.1#.push.apple.com/", None),
            ("https://10.0.0.1\\.push.apple.com/", None),
            ("https://evilpush.apple.com/a", None),
            ("https://127.0.0.1%20.push.apple.com/", None),
            ("https://127.0.0.1%00.push.apple.com/", None),
            ("https://fcm.googleapis.com:8443/a", None),
            ("https://fcm.googleapis.com/a b", None),
            ("https://fcm.googleapis.com/a\nproto = \"=file\"", None),
            ("https://fcm.googleapis.com/é", None),
            ("https://jmt17.google.com/a", None),
            ("http://127.0.0.1:99/a", None),
            (&long, None),
            ("", None),
        ] {
            let got = check(url, false, None).ok().map(|o| o.host);
            assert_eq!(got.as_deref(), host, "{url}");
        }
        let port = check("https://web.push.apple.com:443/a", false, None).unwrap();
        assert_eq!(port.origin, "https://web.push.apple.com");
    }

    #[test]
    fn a_test_has_its_own_push_service() {
        let own = |url: &str| check(url, true, Some("http://127.0.0.1:99")).is_ok();
        assert!(own("http://127.0.0.1:99/a") && own("https://jmt17.google.com/a"));
        assert!(!own("http://127.0.0.1:999/a") && !own("http://127.0.0.1:99@10.0.0.1/a"));
    }

    #[test]
    fn keys_of_a_subscription() {
        let (p256dh, auth) = super::super::crypto::tests::browser_keys();
        assert!(check_keys(&p256dh, &auth).is_ok());
        for (p, a) in [("", ""), (&*p256dh, "AAAA"), (&*auth, &*auth), ("*", "*")] {
            assert!(check_keys(p, a).is_err());
        }
    }

    #[test]
    fn every_topic_is_one_for_apple() {
        let long = "é".repeat(100);
        for tag in ["test", "need-group", "need-34d92ab0dffa6cca", "", &long] {
            assert_eq!(topic(tag).len(), 32, "{tag}");
            assert_eq!(unb64url(&topic(tag)).map(|t| t.len()), Some(24), "{tag}");
            assert_eq!(topic(tag), topic(tag));
        }
        assert_ne!(topic("need-a"), topic("need-b"));
    }

    #[test]
    fn what_an_answer_means() {
        let of = |status, answer: &str| outcome("h", status, answer);
        for status in [200, 201, 202] {
            assert_eq!(of(status, ""), Outcome::Sent);
        }
        assert_eq!(of(404, ""), Outcome::Gone);
        assert_eq!(of(410, ""), Outcome::Gone);
        let later = |why: &str, after| Outcome::Later(why.into(), after);
        assert_eq!(of(0, ""), later("h did not answer", None));
        assert_eq!(of(503, "HTTP/2 503\r\n\r\n"), later("h answered 503", None));
        let asked = |secs: &str| format!("HTTP/2 429\r\nRetry-After: {secs}\r\n\r\nslow down");
        assert_eq!(of(429, &asked("7")), later("h answered 429", Some(7)));
        assert_eq!(of(429, &asked("9999")), later("h answered 429", Some(60)));
        let refused = |why: &str| Outcome::Refused(why.into());
        let body = "HTTP/2 403\r\na: b\r\n\r\n{\"reason\":\"BadJwtToken\"}";
        assert_eq!(of(403, body), refused("h answered 403 BadJwtToken"));
        assert_eq!(of(400, "x\r\n\r\n<html>"), refused("h answered 400"));
        assert_eq!(of(302, ""), refused("h answered 302"));
    }

    #[test]
    fn a_busy_service_is_asked_again() {
        let db = Db::open_in_memory().unwrap();
        let device = Device {
            id: "d".into(),
            endpoint: "e".into(),
            ..Default::default()
        };
        db.add_push_device(&device).unwrap();
        let stored = || db.push_devices().unwrap().remove(0);
        let message = |topic: &str| Message {
            payload: Vec::new(),
            topic: topic.into(),
        };
        let needed = Cell::new(true);
        let run = |waits: &[u64], answers: &[u8]| {
            let nr = Cell::new(0);
            let first_over = Cell::new(false);
            let post = |m: &Message| {
                assert_eq!(first_over.get(), nr.get() > 0);
                assert_eq!(m.topic, if nr.get() == 0 { "first" } else { "again" });
                nr.set(nr.get() + 1);
                match answers[nr.get() - 1] {
                    0 => Outcome::Later("busy".into(), Some(0)),
                    1 => Outcome::Sent,
                    2 => Outcome::Refused("no".into()),
                    _ => Outcome::Gone,
                }
            };
            let tried = || first_over.set(true);
            let again = || Ok(needed.get().then(|| message("again")));
            let result = tries(&db, &device, message("first"), waits, &post, tried, &again);
            (result, nr.get())
        };
        assert_eq!(run(&[0, 0], &[0, 0, 0]), (Err("busy".into()), 3));
        assert_eq!((stored().sent_at, stored().error.as_str()), (0, "busy"));
        assert_eq!(run(&[0, 0], &[0, 0, 1]), (Ok(()), 3));
        assert!(stored().sent_at > 0 && stored().error.is_empty());
        assert_eq!(run(&[0, 0], &[2]), (Err("no".into()), 1));
        assert_eq!(run(&[], &[0]), (Err("busy".into()), 1));
        // Answered while it waited for the next try.
        needed.set(false);
        assert_eq!(run(&[0, 0], &[0]).1, 1);
        assert_eq!(run(&[0, 0], &[3]).1, 1);
        assert_eq!(stored().endpoint, "");
    }
}
