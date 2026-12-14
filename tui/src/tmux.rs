//! Every tmux call orchestra makes goes through `cmd`, so tests can never
//! reach the real tmux server. Shell tests use tests/lib/tmux-isolation.sh.

use std::ffi::{OsStr, OsString};
use std::process::Command;

/// Names a private tmux socket (`tmux -L <name>`).
pub const SOCKET_ENV: &str = "ORCHESTRA_TMUX_SOCKET";
/// Set to 1 by test scripts; with no ORCHESTRA_TMUX_SOCKET, every tmux call is refused.
pub const TEST_ENV: &str = "ORCHESTRA_TEST";

/// The socket orchestra uses; None means tmux's default (or `$TMUX`'s).
/// Unit tests always get a private one.
pub fn socket() -> Option<String> {
    let env = std::env::var(SOCKET_ENV).ok().filter(|s| !s.is_empty());
    if cfg!(test) {
        return Some(env.unwrap_or_else(|| format!("orchestra-test-{}", std::process::id())));
    }
    env
}

fn test_mode() -> bool {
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
    build(args, socket(), test_mode(), std::env::var("TMUX").ok())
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
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut bad = Vec::new();
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if !name.ends_with(".rs") || name == "tmux.rs" {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            for (i, line) in text.lines().enumerate() {
                if needles.iter().any(|n| line.contains(n)) {
                    bad.push(format!("{name}:{}", i + 1));
                }
            }
        }
        assert!(bad.is_empty(), "tmux calls outside tmux::cmd: {bad:?}");
    }

    /// Kills the outer test server however the test ends.
    struct Outer(String);
    impl Drop for Outer {
        fn drop(&mut self) {
            let _ = Command::new("tmux")
                .args(["-L", &self.0])
                .arg(concat!("kill-", "server"))
                .output();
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
        let _outer = Outer(name.clone());
        assert!(started.status.success(), "{started:?}");
        let out = raw(&["display-message", "-p", "-t", "=victim:", "#{socket_path}"]).unwrap();
        let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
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
