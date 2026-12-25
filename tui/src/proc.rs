// proc.rs — run a program with a time limit. Code on the UI thread must use
// it for every program that can hang (an agent's CLI, `gh`, `git fetch`).

use std::io::{Error, ErrorKind, Read, Write};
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
    run(cmd, None, limit, |exited| exited + PIPE_WAIT).map(|(out, _)| out)
}

/// `output_within` for a program that leaves no helper running: the output is
/// complete, or the result is `ErrorKind::TimedOut`, never a success with only
/// a part. The program reads `input` on its stdin, when there is one.
pub fn whole_output_within(
    cmd: &mut Command,
    input: Option<&[u8]>,
    limit: Duration,
) -> std::io::Result<Output> {
    let end = Instant::now() + limit;
    let (out, complete) = run(cmd, input, limit, |_| end)?;
    match complete {
        true => Ok(out),
        false => Err(timed_out(limit)),
    }
}

fn timed_out(limit: Duration) -> Error {
    Error::new(
        ErrorKind::TimedOut,
        format!("no answer in {} s", limit.as_secs()),
    )
}

/// Run `cmd`, at most for `limit`, and read its output until its end or until
/// `read_until`, given when the program exited. Also whether the end was
/// reached.
fn run(
    cmd: &mut Command,
    input: Option<&[u8]>,
    limit: Duration,
    read_until: impl FnOnce(Instant) -> Instant,
) -> std::io::Result<(Output, bool)> {
    let mut child = cmd
        .stdin(match input {
            Some(_) => Stdio::piped(),
            None => Stdio::null(),
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()?;
    let pid = child.id();
    if let (Some(mut stdin), Some(input)) = (child.stdin.take(), input) {
        let input = input.to_vec();
        // On a thread: a program that does not read must not outlast `limit`.
        // A write error is ignored: the exit status tells.
        std::thread::spawn(move || {
            let _ = stdin.write_all(&input);
        });
    }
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
        return Err(timed_out(limit));
    };
    let status = status?;
    let ([stdout, stderr], complete) = collect(&chunks, read_until(Instant::now()));
    let out = Output {
        status,
        stdout,
        stderr,
    };
    Ok((out, complete))
}

/// The most chunks `collect` takes after its time, so that a helper that
/// writes without end cannot hold it.
const LATE_CHUNKS: usize = 4096;

/// The text of both pipes from `chunks`, until both readers are done (then
/// true) or `end` has passed. What has arrived by then is taken in any case:
/// this process itself may have been paused past `end`.
fn collect(chunks: &mpsc::Receiver<(usize, Vec<u8>)>, end: Instant) -> ([Vec<u8>; 2], bool) {
    let mut text = [Vec::new(), Vec::new()];
    let mut late = 0;
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            late += 1;
        }
        match chunks.recv_timeout(left) {
            Ok((i, chunk)) => text[i].extend(chunk),
            Err(mpsc::RecvTimeoutError::Disconnected) => return (text, true),
            // One more look when the wait ended just now.
            Err(mpsc::RecvTimeoutError::Timeout) if late == 0 => {}
            Err(mpsc::RecvTimeoutError::Timeout) => return (text, false),
        }
        if late > LATE_CHUNKS {
            return (text, false);
        }
    }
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
    fn late_output_is_complete_or_an_error() {
        // The program exits at once; the rest of its output comes later.
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "(sleep 0.6; echo late) & echo early"]);
        let out = whole_output_within(&mut cmd, None, Duration::from_secs(20)).unwrap();
        assert_eq!(out.stdout, b"early\nlate\n");
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "(sleep 3; echo late) & echo early"]);
        let e = whole_output_within(&mut cmd, None, Duration::from_millis(500)).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::TimedOut);
    }

    #[test]
    fn output_that_arrived_is_taken_after_the_time() {
        let past = Instant::now() - Duration::from_secs(1);
        let (tx, rx) = mpsc::channel();
        for i in 0..1000 {
            tx.send((i % 2, vec![b'x'; 3])).unwrap();
        }
        let (text, complete) = collect(&rx, past);
        assert_eq!((text[0].len(), text[1].len()), (1500, 1500));
        assert!(!complete, "a writer is still there");
        tx.send((0, vec![b'y'])).unwrap();
        drop(tx);
        assert_eq!(collect(&rx, past), ([vec![b'y'], vec![]], true));
    }

    #[test]
    fn long_output_is_read_in_full() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "head -c 3000000 /dev/zero"]);
        let out = output_within(&mut cmd, Duration::from_secs(20)).unwrap();
        assert_eq!(out.stdout.len(), 3_000_000);
    }

    #[test]
    fn input_is_written_in_full() {
        let input: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let mut cmd = Command::new("cat");
        let out = whole_output_within(&mut cmd, Some(&input), Duration::from_secs(20)).unwrap();
        assert!(out.status.success());
        assert!(out.stdout == input, "{} bytes came back", out.stdout.len());
    }

    #[test]
    fn a_program_that_does_not_read_its_input_times_out() {
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let start = Instant::now();
        let input = vec![b'x'; 200_000];
        let e =
            whole_output_within(&mut cmd, Some(&input), Duration::from_millis(200)).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(5));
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
