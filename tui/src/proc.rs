// proc.rs — run a program with a time limit. Code on the UI thread must use
// it for every program that can hang (an agent's CLI, `gh`, `git fetch`).

use std::io::{Error, ErrorKind};
use std::os::unix::process::CommandExt;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::Duration;

/// Run `cmd` and collect its stdout and stderr. It gets its own process
/// group, so a timeout (`ErrorKind::TimedOut`) kills it and anything it started.
pub fn output_within(cmd: &mut Command, limit: Duration) -> std::io::Result<Output> {
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()?;
    let pid = child.id();
    let (tx, rx) = mpsc::channel();
    // wait_with_output drains both pipes while waiting, so long output never blocks.
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    rx.recv_timeout(limit).unwrap_or_else(|_| {
        unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
        Err(Error::new(
            ErrorKind::TimedOut,
            format!("no answer in {} s", limit.as_secs()),
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_os = "linux")]
    fn timeout_kills_the_whole_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30 & echo $! > \"$0\"; wait"])
            .arg(&pid_file);
        let e = output_within(&mut cmd, Duration::from_secs(1)).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::TimedOut);
        let pid = std::fs::read_to_string(&pid_file).unwrap();
        let stat = format!("/proc/{}/stat", pid.trim());
        // An unreaped zombie counts as gone.
        let gone = || match std::fs::read_to_string(&stat) {
            Ok(s) => s
                .rsplit_once(") ")
                .is_some_and(|(_, rest)| rest.starts_with('Z')),
            Err(_) => true,
        };
        let start = std::time::Instant::now();
        while !gone() && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(gone(), "process {} still runs", pid.trim());
    }

    #[test]
    fn a_missing_program_is_not_found() {
        let mut cmd = Command::new("orchestra-no-such-program");
        let e = output_within(&mut cmd, Duration::from_secs(1)).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::NotFound);
    }

    #[test]
    fn output_has_both_streams() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo a; echo b >&2"]);
        let out = output_within(&mut cmd, Duration::from_secs(10)).unwrap();
        assert_eq!(
            (&out.stdout[..], &out.stderr[..]),
            (&b"a\n"[..], &b"b\n"[..])
        );
    }
}
