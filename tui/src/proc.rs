// proc.rs — run a program with a time limit. Code on the UI thread must use
// it for every program that can hang (an agent's CLI, `gh`, `git fetch`).

use std::io::{Error, ErrorKind, Read};
use std::os::unix::process::CommandExt;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How long the pipes are read after the program itself has exited. A helper
/// it left running can hold them open for as long as it likes.
const PIPE_WAIT: Duration = Duration::from_millis(200);

/// Run `cmd` and collect its stdout and stderr. It gets its own process
/// group, so a timeout (`ErrorKind::TimedOut`) kills it and anything it
/// started. What a program that exits in time leaves running is not killed.
pub fn output_within(cmd: &mut Command, limit: Duration) -> std::io::Result<Output> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()?;
    let pid = child.id();
    // Both pipes are drained while waiting, so long output never blocks.
    let (chunk_tx, chunks) = mpsc::channel();
    let pipes: [Option<Box<dyn Read + Send>>; 2] = [
        child.stdout.take().map(|p| Box::new(p) as _),
        child.stderr.take().map(|p| Box::new(p) as _),
    ];
    for (i, pipe) in pipes.into_iter().enumerate() {
        if let Some(pipe) = pipe {
            let tx = chunk_tx.clone();
            std::thread::spawn(move || read_chunks(pipe, i, &tx));
        }
    }
    drop(chunk_tx);
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait());
    });
    let Ok(status) = rx.recv_timeout(limit) else {
        unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
        return Err(Error::new(
            ErrorKind::TimedOut,
            format!("no answer in {} s", limit.as_secs()),
        ));
    };
    let status = status?;
    let mut text = [Vec::new(), Vec::new()];
    let end = Instant::now() + PIPE_WAIT;
    // Ends early when both readers are done.
    while let Some(left) = end.checked_duration_since(Instant::now()) {
        let Ok((i, chunk)) = chunks.recv_timeout(left) else {
            break;
        };
        let chunk: Vec<u8> = chunk;
        text[i].extend(chunk);
    }
    let [stdout, stderr] = text;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// Send what `pipe` gives, as `(i, bytes)`, until its end. It reads on when
/// nobody listens any more, so a helper that still writes is not stopped.
fn read_chunks(mut pipe: Box<dyn Read + Send>, i: usize, tx: &mpsc::Sender<(usize, Vec<u8>)>) {
    let mut buf = [0; 8192];
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                let _ = tx.send((i, buf[..n].to_vec()));
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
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
    fn a_helper_left_running_does_not_count_as_hung() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo a; sleep 30 & echo $!; exit 3"]);
        let start = Instant::now();
        let out = output_within(&mut cmd, Duration::from_secs(20)).unwrap();
        assert!(start.elapsed() < Duration::from_secs(10));
        assert_eq!(out.status.code(), Some(3));
        let text = String::from_utf8(out.stdout).unwrap();
        let (a, helper) = text.trim().split_once('\n').unwrap();
        assert_eq!(a, "a");
        // Still there: kill returns 0 for a process that runs.
        assert_eq!(
            unsafe { libc::kill(helper.parse().unwrap(), libc::SIGKILL) },
            0
        );
    }

    #[test]
    fn long_output_is_read_in_full() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "head -c 3000000 /dev/zero"]);
        let out = output_within(&mut cmd, Duration::from_secs(20)).unwrap();
        assert_eq!(out.stdout.len(), 3_000_000);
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
