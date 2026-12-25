//! Every tmux call orchestra makes goes through `cmd`, so tests can never
//! reach the real tmux server. Shell tests use tests/lib/tmux-isolation.sh.

use std::ffi::{OsStr, OsString};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use crate::{delivery_log, proc};

/// Names a private tmux socket (`tmux -L <name>`).
pub const SOCKET_ENV: &str = "ORCHESTRA_TMUX_SOCKET";
/// Set to 1 by test scripts; with no ORCHESTRA_TMUX_SOCKET, every tmux call is refused.
pub const TEST_ENV: &str = "ORCHESTRA_TEST";
/// How long `output` waits for tmux.
const LIMIT: Duration = Duration::from_secs(20);
/// `LIMIT` in whole seconds, for tests only.
const LIMIT_ENV: &str = "ORCHESTRA_TEST_TMUX_SECS";

/// The socket orchestra uses; None means tmux's default (or `$TMUX`'s).
/// Unit tests always get a private one.
pub fn socket() -> Option<String> {
    let env = std::env::var(SOCKET_ENV).ok().filter(|s| !s.is_empty());
    if cfg!(test) {
        return Some(env.unwrap_or_else(|| format!("orchestra-test-{}", std::process::id())));
    }
    env
}

pub fn test_mode() -> bool {
    cfg!(test) || std::env::var(TEST_ENV).is_ok_and(|v| v == "1")
}

/// Which guarded tmux command `arg` names. tmux accepts unique prefixes,
/// so `kill-ser` is `kill-server`; the ambiguous `kill-s`/`kill-se` count
/// as `kill-server`, the stricter one.
fn kill_kind(arg: &str) -> Option<&'static str> {
    if arg.len() < 6 {
        return None;
    }
    ["kill-server", "kill-session"]
        .into_iter()
        .find(|full| full.starts_with(arg))
}

/// Why tmux must not run `args`, or None.
fn refusal(args: &[OsString], socket: Option<&str>, test_mode: bool) -> Option<String> {
    if socket.is_none() && test_mode {
        return Some(
            "ORCHESTRA_TEST=1 needs ORCHESTRA_TMUX_SOCKET; refusing the default tmux socket".into(),
        );
    }
    for a in args.iter().filter_map(|a| a.to_str()) {
        if kill_kind(a) == Some("kill-server") {
            return Some("orchestra never runs kill-server".into());
        }
    }
    None
}

/// Whether `$TMUX` (`<socket path>,<pid>,<index>`) names socket `name`.
fn tmux_env_names(tmux: &str, name: &str) -> bool {
    let path = tmux.split(',').next().unwrap_or("");
    std::path::Path::new(path).file_name() == Some(OsStr::new(name))
}

/// False when orchestra uses its own socket and `$TMUX` names another
/// server: then this process is not inside one of orchestra's sessions.
pub fn env_matches_socket() -> bool {
    env_matches(socket().as_deref(), std::env::var("TMUX").ok().as_deref())
}

fn env_matches(socket: Option<&str>, tmux_env: Option<&str>) -> bool {
    match socket {
        None => true,
        Some(s) => tmux_env.is_some_and(|t| tmux_env_names(t, s)),
    }
}

/// `tmux <args>` on orchestra's socket. Pass every argument here, never
/// with a later `.arg`/`.args`, so the guard sees them. A refused call
/// becomes `false` (fails, prints nothing on stdout) and is reported on stderr.
pub fn cmd<I, S>(args: I) -> Command
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args: Vec<OsString> = args
        .into_iter()
        .map(|a| a.as_ref().to_os_string())
        .collect();
    let c = build(args, socket(), test_mode(), std::env::var("TMUX").ok());
    without(c, crate::repo::file_names())
}

/// Run `tmux <args>` and collect its whole output; `ErrorKind::TimedOut` when
/// tmux does not answer within `limit()`. tmux may still run a command whose
/// caller was killed at the limit, so a timed-out call that types may have
/// typed.
pub fn output<I, S>(args: I) -> std::io::Result<Output>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    timed(args, |c| proc::whole_output_within(c, None, limit()))
}

/// `output` for a command that reads `input` on its stdin.
pub fn output_with_input<I, S>(args: I, input: &[u8]) -> std::io::Result<Output>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    timed(args, |c| proc::whole_output_within(c, Some(input), limit()))
}

/// `run` on `tmux <args>`, with its duration in the delivery log.
fn timed<I, S>(
    args: I,
    run: impl FnOnce(&mut Command) -> std::io::Result<Output>,
) -> std::io::Result<Output>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args: Vec<OsString> = args
        .into_iter()
        .map(|a| a.as_ref().to_os_string())
        .collect();
    let start = Instant::now();
    let out = run(&mut cmd(&args));
    let first = args.first().map(|a| a.to_string_lossy());
    delivery_log::tmux(first.as_deref().unwrap_or_default(), start.elapsed());
    out
}

fn limit() -> Duration {
    limit_from(std::env::var(LIMIT_ENV).ok().as_deref(), test_mode())
}

fn limit_from(secs: Option<&str>, test_mode: bool) -> Duration {
    secs.filter(|_| test_mode)
        .and_then(|s| s.parse().ok())
        .map_or(LIMIT, Duration::from_secs)
}

/// `c` without the variables `names`. A tmux server started by
/// orchestra keeps the environment of the call that started it and gives it
/// to every pane, so the secrets of ~/.orchestra/env must not be in it.
fn without(mut c: Command, names: &[String]) -> Command {
    for name in names {
        c.env_remove(name);
    }
    c
}

fn build(
    args: Vec<OsString>,
    socket: Option<String>,
    test_mode: bool,
    tmux_env: Option<String>,
) -> Command {
    if let Some(why) = refusal(&args, socket.as_deref(), test_mode) {
        let shown: Vec<_> = args.iter().map(|a| a.to_string_lossy()).collect();
        eprintln!("orchestra: refused `tmux {}`: {why}", shown.join(" "));
        return Command::new("false");
    }
    let mut c = Command::new("tmux");
    if let Some(s) = &socket {
        c.arg("-L").arg(s);
        if !tmux_env.as_deref().is_some_and(|t| tmux_env_names(t, s)) {
            c.env_remove("TMUX");
        }
    }
    c.args(args);
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    fn has_tmux_env(c: &Command) -> Option<Option<&OsStr>> {
        c.get_envs()
            .find(|(k, _)| *k == OsStr::new("TMUX"))
            .map(|(_, v)| v)
    }

    #[test]
    fn env_file_names_are_removed() {
        let c = without(Command::new("true"), &["A_KEY".into()]);
        let envs: Vec<_> = c.get_envs().collect();
        assert_eq!(envs, [(OsStr::new("A_KEY"), None)]);
    }

    #[test]
    fn only_tests_shorten_the_limit() {
        assert_eq!(limit_from(Some("2"), true), Duration::from_secs(2));
        assert_eq!(limit_from(Some("2"), false), LIMIT);
        assert_eq!(limit_from(Some("soon"), true), LIMIT);
        assert_eq!(limit_from(None, true), LIMIT);
    }

    #[test]
    fn kill_server_refused_everywhere() {
        let cases: [&[&str]; 4] = [
            &["kill-server"],
            &["kill-ser"],
            &["kill-s"],
            &["new-session", "-d", ";", "kill-server"],
        ];
        for args in cases {
            for sock in [Some("x"), None] {
                for tm in [true, false] {
                    assert!(
                        refusal(&v(args), sock, tm).is_some(),
                        "{args:?} {sock:?} {tm}"
                    );
                }
            }
        }
    }

    #[test]
    fn default_socket_refused_in_test_mode() {
        let ls = v(&["ls"]);
        let a = v(&["kill-session", "-t", "a"]);
        assert!(refusal(&ls, None, true).is_some());
        assert!(refusal(&a, None, true).is_some());
        assert!(refusal(&a, Some("x"), true).is_none());
        assert!(refusal(&ls, None, false).is_none());
    }

    #[test]
    fn other_commands_pass() {
        for args in [
            &["has-session", "-t", "a"][..],
            &["kill-pane", "-t", "a"],
            &["kill-window"],
        ] {
            assert!(refusal(&v(args), Some("x"), true).is_none(), "{args:?}");
        }
    }

    #[test]
    fn build_uses_socket_and_drops_foreign_tmux() {
        let c = build(
            v(&["ls"]),
            Some("s1".into()),
            true,
            Some("/tmp/tmux-0/default,1,0".into()),
        );
        assert_eq!(c.get_program(), "tmux");
        let args: Vec<_> = c.get_args().collect();
        assert_eq!(args, ["-L", "s1", "ls"]);
        assert_eq!(has_tmux_env(&c), Some(None));
    }

    #[test]
    fn build_keeps_tmux_naming_same_socket() {
        let c = build(
            v(&["ls"]),
            Some("s1".into()),
            true,
            Some("/tmp/tmux-0/s1,1,0".into()),
        );
        assert_eq!(has_tmux_env(&c), None);
    }

    #[test]
    fn build_without_socket_is_plain() {
        let c = build(
            v(&["ls"]),
            None,
            false,
            Some("/tmp/tmux-0/default,1,0".into()),
        );
        let args: Vec<_> = c.get_args().collect();
        assert_eq!(args, ["ls"]);
        assert_eq!(c.get_envs().count(), 0);
    }

    #[test]
    fn env_matches_socket_rules() {
        assert!(env_matches(None, None));
        assert!(env_matches(None, Some("/tmp/tmux-0/default,1,0")));
        assert!(env_matches(Some("s1"), Some("/tmp/tmux-0/s1,1,0")));
        assert!(!env_matches(Some("s1"), Some("/tmp/tmux-0/default,1,0")));
        assert!(!env_matches(Some("s1"), None));
    }

    #[test]
    fn refused_call_runs_false() {
        let c = build(v(&["kill-server"]), Some("s1".into()), false, None);
        assert_eq!(c.get_program(), "false");
    }

    #[test]
    fn unit_tests_get_private_socket() {
        if std::env::var(SOCKET_ENV).is_ok() {
            return;
        }
        assert!(socket().unwrap().starts_with("orchestra-test-"));
        assert_eq!(cmd(["ls"]).get_args().next(), Some(OsStr::new("-L")));
    }

    #[test]
    fn every_tmux_call_goes_through_cmd() {
        let needles = [
            concat!("Command::new(", "\"tmux\")"),
            concat!(".arg(", "\"kill-"),
            concat!(".args([", "\"kill-"),
            concat!(".args(&[", "\"kill-"),
        ];
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        let mut dirs = vec![src.clone()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|e| e == "rs") && path != src.join("tmux.rs")
                {
                    files.push(path);
                }
            }
        }
        let mut bad = Vec::new();
        for path in files {
            let name = path.strip_prefix(&src).unwrap().display().to_string();
            let text = std::fs::read_to_string(&path).unwrap();
            for (i, line) in text.lines().enumerate() {
                if needles.iter().any(|n| line.contains(n)) {
                    bad.push(format!("{name}:{}", i + 1));
                }
            }
            // Catches a call that rustfmt split over lines; reports the file.
            let flat: String = text.chars().filter(|c| !c.is_whitespace()).collect();
            if flat.contains(needles[0]) && !bad.iter().any(|b| b.starts_with(&format!("{name}:")))
            {
                bad.push(name);
            }
        }
        assert!(bad.is_empty(), "tmux calls outside tmux::cmd: {bad:?}");
    }

    /// Kills the outer test server and removes its socket file (tmux
    /// leaves it behind) however the test ends.
    struct Outer(String, Option<String>);
    impl Drop for Outer {
        fn drop(&mut self) {
            let _ = Command::new("tmux")
                .args(["-L", &self.0])
                .arg(concat!("kill-", "server"))
                .output();
            if let Some(path) = &self.1 {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    #[test]
    fn outer_server_survives() {
        if Command::new("tmux").arg("-V").output().is_err() {
            return;
        }
        let name = format!("orchestra-outer-{}", std::process::id());
        let raw = |args: &[&str]| Command::new("tmux").args(["-L", &name]).args(args).output();
        let started = raw(&["new-session", "-d", "-s", "victim", "sleep", "300"]).unwrap();
        let mut outer = Outer(name.clone(), None);
        assert!(started.status.success(), "{started:?}");
        let out = raw(&["display-message", "-p", "-t", "=victim:", "#{socket_path}"]).unwrap();
        let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
        outer.1 = Some(path.clone());
        assert!(!path.is_empty());

        let mut kill = build(
            v(&["kill-session", "-t", "=victim"]),
            socket(),
            true,
            Some(format!("{path},1,0")),
        );
        assert_eq!(has_tmux_env(&kill), Some(None));
        let _ = kill.output();

        assert!(!cmd(["kill-server"]).status().unwrap().success());
        assert!(!crate::session::tmux_alive("victim"));
        assert!(raw(&["has-session", "-t", "=victim"])
            .unwrap()
            .status
            .success());
    }
}
