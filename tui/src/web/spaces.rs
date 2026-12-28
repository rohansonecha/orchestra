// web/spaces.rs — Spaces: apps on this machine that open as pages of the web
// GUI. The list is ~/.orchestra/spaces.json; gate.rs passes requests on to
// them. It is not in config.json: an open board of an older build writes that
// file anew and would drop the list.

use std::net::TcpListener;
use std::path::Path;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::auth;
use crate::{lead, paths};

/// The ports a gate may have.
const PORTS: std::ops::RangeInclusive<u16> = 8451..=8499;
const BAD_ADDRESS: &str = "Give an address on this machine, such as 127.0.0.1:8765.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Space {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub icon: String,
    /// Where the app listens on this machine: "127.0.0.1:8765".
    pub address: String,
    /// Where its gate listens, on 127.0.0.1 and on the tailnet.
    pub port: u16,
}

pub struct Added {
    pub space: Space,
    /// What Rohan has to do himself, if anything.
    pub note: Option<String>,
    /// Holds the gate's port until the gate takes it over.
    pub listener: TcpListener,
}

type Refused = (u16, String);

pub fn load() -> Result<Vec<Space>, String> {
    load_at(&paths::spaces_file())
}

fn load_at(path: &Path) -> Result<Vec<Space>, String> {
    let failed = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(failed(&e)),
    };
    let listed: Vec<Space> = serde_json::from_str(&text).map_err(|e| failed(&e))?;
    let mut spaces: Vec<Space> = Vec::new();
    for mut s in listed {
        let Ok(address) = parse_address(&s.address) else {
            continue;
        };
        s.address = address;
        let taken = spaces.iter().any(|o| o.id == s.id || o.port == s.port);
        if valid_id(&s.id) && !taken {
            spaces.push(s);
        }
    }
    Ok(spaces)
}

fn valid_id(id: &str) -> bool {
    let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
    !id.is_empty() && id.bytes().all(plain)
}

/// The list for the page.
pub fn json() -> Value {
    static LOGGED: Mutex<String> = Mutex::new(String::new());
    let spaces = load();
    let error = spaces.as_ref().err().cloned().unwrap_or_default();
    let mut logged = LOGGED.lock().unwrap_or_else(|e| e.into_inner());
    if *logged != error {
        if !error.is_empty() {
            eprintln!("no spaces: {error}");
        }
        *logged = error;
    }
    drop(logged);
    json!(spaces.unwrap_or_default())
}

/// `127.0.0.1:<port>` for an address on this machine, however it is written.
fn parse_address(s: &str) -> Result<String, String> {
    let s = s.trim();
    let s = s.strip_prefix("http://").unwrap_or(s);
    let s = s.strip_suffix('/').unwrap_or(s);
    let port = ["127.0.0.1:", "localhost:"]
        .iter()
        .find_map(|host| s.strip_prefix(host))
        .unwrap_or(s);
    // parse() alone would take "+80".
    let digits = port.bytes().all(|b| b.is_ascii_digit());
    match port.parse::<u16>() {
        Ok(port) if digits && port != 0 => Ok(format!("127.0.0.1:{port}")),
        _ => Err(BAD_ADDRESS.into()),
    }
}

/// The gate's ports in the order to try them. They begin at one that depends on
/// the app: a browser keeps what an app stores by port, so the next space must
/// not simply get the port of the one removed last.
fn ports_for(address: &str) -> impl Iterator<Item = u16> {
    let (first, count) = (*PORTS.start(), PORTS.len() as u16);
    let app: u16 = address
        .rsplit(':')
        .next()
        .and_then(|p| p.parse().ok())
        .unwrap_or(0);
    (0..count).map(move |n| first + (app % count + n) % count)
}

fn slug(name: &str) -> String {
    let name = name.to_lowercase();
    let words = name.split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit()));
    let words: Vec<&str> = words.filter(|w| !w.is_empty()).collect();
    match words.is_empty() {
        true => "space".into(),
        false => words.join("-"),
    }
}

pub fn add(name: &str, icon: &str, address: &str) -> Result<Added, Refused> {
    let taken = auth::tailscale_ports();
    let (space, listener) = add_at(
        &paths::spaces_file(),
        (name, icon, address),
        auth::port(),
        &taken,
    )?;
    let note = auth::expose(space.port);
    Ok(Added {
        space,
        note,
        listener,
    })
}

/// `own`: the port of orchestra itself. `taken`: ports a gate cannot have.
fn add_at(
    path: &Path,
    (name, icon, address): (&str, &str, &str),
    own: u16,
    taken: &[u16],
) -> Result<(Space, TcpListener), Refused> {
    let (name, icon) = (name.trim(), icon.trim());
    if name.is_empty() || name.chars().count() > 40 {
        return Err((400, "Give it a name of at most 40 characters.".into()));
    }
    if icon.len() > 16 {
        return Err((400, "The icon is one emoji.".into()));
    }
    let address = parse_address(address).map_err(|e| (400, e))?;
    let _lock = lock(path)?;
    // An unreadable file is left alone: writing over it would lose the others.
    let mut spaces = load_at(path).map_err(|e| (500, e))?;
    let is_port = |port: u16| address == format!("127.0.0.1:{port}");
    if is_port(own) || spaces.iter().any(|s| is_port(s.port)) {
        return Err((409, "That is orchestra's own address.".into()));
    }
    if let Some(s) = spaces.iter().find(|s| s.address == address) {
        return Err((409, format!("{} already shows that address.", s.name)));
    }
    let base = slug(name);
    let free = |id: &String| !spaces.iter().any(|s| s.id == *id);
    let id = std::iter::once(base.clone())
        .chain((2..).map(|n| format!("{base}-{n}")))
        .find(free)
        .unwrap_or(base);
    let (port, listener) = ports_for(&address)
        .filter(|p| !taken.contains(p) && !spaces.iter().any(|s| s.port == *p) && !is_port(*p))
        .find_map(|p| Some((p, TcpListener::bind(("127.0.0.1", p)).ok()?)))
        .ok_or_else(|| {
            let (first, last) = (PORTS.start(), PORTS.end());
            (500, format!("No free port from {first} to {last}."))
        })?;
    let space = Space {
        id,
        name: name.into(),
        icon: icon.into(),
        address,
        port,
    };
    spaces.push(space.clone());
    save(path, &spaces)?;
    Ok((space, listener))
}

pub fn remove(id: &str) -> Result<Option<String>, Refused> {
    let port = remove_at(&paths::spaces_file(), id)?;
    Ok(auth::unexpose(port))
}

/// Takes the space out of the file; answers its gate's port.
fn remove_at(path: &Path, id: &str) -> Result<u16, Refused> {
    let _lock = lock(path)?;
    let mut spaces = load_at(path).map_err(|e| (500, e))?;
    let at = spaces.iter().position(|s| s.id == id);
    let at = at.ok_or_else(|| (404, "No such space.".to_string()))?;
    let port = spaces.remove(at).port;
    save(path, &spaces)?;
    Ok(port)
}

fn lock(path: &Path) -> Result<lead::LockFile, Refused> {
    let dir = path.with_file_name("locks");
    let f = lead::open_lock(&dir, "spaces").map_err(|e| (500, e))?;
    f.0.lock()
        .map_err(|e| (500, format!("cannot lock spaces: {e}")))?;
    Ok(f)
}

fn save(path: &Path, spaces: &[Space]) -> Result<(), Refused> {
    let text = serde_json::to_string_pretty(spaces).map_err(|e| (500, e.to_string()))?;
    paths::write_atomic(path, &text).map_err(|e| (500, format!("{}: {e}", path.display())))
}

// ---------------------------------------------------------------------------
// `orchestra space`
// ---------------------------------------------------------------------------

pub const USAGE: &str = "usage: orchestra space list
       orchestra space add <name> <address> [--icon <emoji>]   e.g. add Finance 127.0.0.1:8765
       orchestra space remove <id>                             the app itself keeps running";

pub fn run_cli(args: &[String]) -> anyhow::Result<()> {
    let refused = |(_, why): Refused| anyhow::Error::msg(why);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["list"] => {
            for s in load().map_err(anyhow::Error::msg)? {
                let at = whereabouts(s.port);
                println!("{}  {} {}  {}  {at}", s.id, s.icon, s.name, s.address);
            }
        }
        ["add", name, address] if !name.starts_with('-') && !address.starts_with('-') => {
            added(add(name, "", address).map_err(refused)?)
        }
        ["add", name, address, "--icon", icon] | ["add", "--icon", icon, name, address]
            if !name.starts_with('-') && !address.starts_with('-') =>
        {
            added(add(name, icon, address).map_err(refused)?)
        }
        ["remove", id] => {
            let note = remove(id).map_err(refused)?;
            println!("Removed {id}");
            note.iter().for_each(|n| println!("{n}"));
        }
        ["help" | "--help" | "-h"] => println!("{USAGE}"),
        _ => anyhow::bail!("{USAGE}"),
    }
    Ok(())
}

fn added(a: Added) {
    println!("Added {}: {}", a.space.name, whereabouts(a.space.port));
    a.note.iter().for_each(|n| println!("{n}"));
}

fn whereabouts(port: u16) -> String {
    auth::served_address(port).unwrap_or_else(|| format!("http://127.0.0.1:{port}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_is_on_this_machine() {
        for host in ["", "127.0.0.1:", "localhost:"] {
            for (before, after) in [("", ""), ("http://", ""), ("", "/"), ("http://", "/")] {
                let given = format!("{before}{host}8765{after}");
                let read = parse_address(&given);
                assert_eq!(read.as_deref(), Ok("127.0.0.1:8765"), "{given}");
            }
        }
        for given in [
            "",
            "10.0.0.1:80",
            "127.0.0.1",
            "example.com:80",
            "127.0.0.1:0",
            "http://127.0.0.1:80/x",
            "127.0.0.1:80@evil:1",
            "https://127.0.0.1:80",
            "127.0.0.1:+80",
            "127.0.0.1:65536",
        ] {
            assert_eq!(parse_address(given), Err(BAD_ADDRESS.into()), "{given}");
        }
    }

    #[test]
    fn an_app_gets_its_own_port_again() {
        let first = |address| ports_for(address).next().unwrap();
        assert_eq!(first("127.0.0.1:8765"), 8494);
        assert_eq!(first("127.0.0.1:8430"), 8453);
        let mut all: Vec<u16> = ports_for("127.0.0.1:8765").collect();
        assert_eq!(all[5..7], [8499, 8451]);
        all.sort();
        assert_eq!(all, PORTS.collect::<Vec<_>>());
    }

    #[test]
    fn slugs() {
        for (name, id) in [
            ("Finance", "finance"),
            ("Chess coach", "chess-coach"),
            ("  A -- b_2! ", "a-b-2"),
            ("♟", "space"),
        ] {
            assert_eq!(slug(name), id);
            assert!(valid_id(id));
        }
    }

    #[test]
    fn a_bad_entry_is_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spaces.json");
        assert_eq!(load_at(&path), Ok(vec![]));
        let entry = |id: &str, address: &str, port: u16| json!({"id": id, "name": id, "address": address, "port": port});
        let list = json!([
            entry("a", "localhost:1000", 8451),
            entry("b", "10.0.0.1:1000", 8452),
            entry("B", "127.0.0.1:1001", 8453),
            entry("", "127.0.0.1:1001", 8453),
            entry("a", "127.0.0.1:1002", 8454),
            entry("c", "127.0.0.1:1003", 8451),
            entry("d", "127.0.0.1:1004", 8455),
        ]);
        std::fs::write(&path, list.to_string()).unwrap();
        let read = load_at(&path).unwrap();
        let ids: Vec<&str> = read.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["a", "d"]);
        assert_eq!(read[0].address, "127.0.0.1:1000");
    }

    #[test]
    fn spaces_come_and_go() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spaces.json");
        let add = |name: &str, address: &str| add_at(&path, (name, "", address), 8420, &[8451]);
        let status = |r: Result<(Space, TcpListener), Refused>| r.unwrap_err().0;
        let (a, _a) = add(" My app ", "1000").unwrap();
        let (b, _b) = add("My app", "1001").unwrap();
        assert_eq!((a.id.as_str(), b.id.as_str()), ("my-app", "my-app-2"));
        assert_eq!(a.name, "My app");
        assert!(a.port > 8451 && b.port > a.port, "{} {}", a.port, b.port);
        assert_eq!(status(add("", "1002")), 400);
        assert_eq!(status(add("x", "there")), 400);
        assert_eq!(status(add("x", "8420")), 409);
        let gate = a.port.to_string();
        assert_eq!(status(add("x", &gate)), 409);
        assert_eq!(status(add("x", "localhost:1000")), 409);
        assert_eq!(remove_at(&path, "my-app"), Ok(a.port));
        assert_eq!(remove_at(&path, "my-app").unwrap_err().0, 404);
        assert_eq!(load_at(&path), Ok(vec![b]));
        // A file that cannot be read is not written over.
        std::fs::write(&path, "[{").unwrap();
        assert_eq!(status(add("x", "1003")), 500);
        assert_eq!(remove_at(&path, "my-app-2").unwrap_err().0, 500);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[{");
    }
}
