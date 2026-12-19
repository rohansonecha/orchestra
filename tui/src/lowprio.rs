//! Commands agents run (builds, tests) get the kernel's SCHED_IDLE class:
//! they use all free CPU time and yield to everything else. The agent itself
//! stays normal, so its chat stays responsive. Every agent starts commands in
//! a process group of their own; what stays in the agent's group (MCP
//! servers, hooks) belongs to the agent. Children inherit the class, so each
//! command is changed once. Linux only; elsewhere /proc is missing and nothing
//! happens.

use std::collections::{HashMap, HashSet};

use crate::commands::WRAPPER_PROCS;
use crate::paths;

/// One process.
#[derive(Debug, Clone)]
struct Proc {
    comm: String,
    ppid: u32,
    pgrp: u32,
    /// Start time; with the pid it names one process for good.
    start: u64,
}

/// By pid.
type Procs = HashMap<u32, Proc>;

const AGENTS: [&str; 3] = ["claude", "codex", "pi"];

/// Parse `/proc/<pid>/stat`. The name may hold spaces and parentheses, so it
/// ends at the last `)`.
fn parse_stat(stat: &str) -> Option<Proc> {
    let (open, close) = (stat.find('(')?, stat.rfind(')')?);
    let comm = stat.get(open + 1..close)?.to_string();
    let rest: Vec<&str> = stat[close + 1..].split_whitespace().collect();
    Some(Proc {
        comm,
        ppid: rest.get(1)?.parse().ok()?,
        pgrp: rest.get(2)?.parse().ok()?,
        start: rest.get(19)?.parse().ok()?,
    })
}

/// Every process that can be read; empty without `/proc`.
fn read_procs() -> Procs {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Procs::new();
    };
    dir.flatten()
        .filter_map(|e| {
            let pid: u32 = e.file_name().to_str()?.parse().ok()?;
            // Bytes: a process name need not be UTF-8.
            let stat = std::fs::read(e.path().join("stat")).ok()?;
            Some((pid, parse_stat(&String::from_utf8_lossy(&stat))?))
        })
        .collect()
}

/// Parent pid to child pids.
fn children(procs: &Procs) -> HashMap<u32, Vec<u32>> {
    let mut out: HashMap<u32, Vec<u32>> = HashMap::new();
    for (pid, p) in procs {
        out.entry(p.ppid).or_default().push(*pid);
    }
    out
}

/// The topmost process of each command an agent started. `panes` are the pids
/// of the wrapper shells; the agent is a pane's child.
fn commands(procs: &Procs, panes: &[u32]) -> Vec<u32> {
    let kids = children(procs);
    let below = |pid: u32| kids.get(&pid).into_iter().flatten().copied();
    let mut found = Vec::new();
    let mut todo: Vec<u32> = Vec::new();
    for agent in panes.iter().flat_map(|pane| below(*pane)) {
        if !WRAPPER_PROCS.contains(&procs[&agent].comm.as_str()) {
            todo.extend(below(agent));
        }
    }
    // A racy scan can hold a loop of reused pids: visit each pid once.
    let mut seen: HashSet<u32> = HashSet::new();
    while let Some(pid) = todo.pop() {
        if !seen.insert(pid) {
            continue;
        }
        let p = &procs[&pid];
        // Every agent starts a command in a process group of its own. What
        // stays in the agent's group is part of the agent, shells included:
        // `npx` starts an MCP server through `sh -c`.
        if !AGENTS.contains(&p.comm.as_str()) && p.pgrp == pid {
            found.push(pid);
        } else {
            todo.extend(below(pid));
        }
    }
    found
}

/// Lowers the commands of every orchestra session; call `sweep` each second.
#[derive(Default)]
pub struct Sweeper {
    panes: Vec<u32>,
    ticks: u32,
    /// (pid, start) of commands already lowered.
    done: HashSet<(u32, u64)>,
}

impl Sweeper {
    pub fn sweep(&mut self) {
        if self.ticks.is_multiple_of(5) {
            self.panes = session_panes();
        }
        self.ticks = self.ticks.wrapping_add(1);
        if self.panes.is_empty() {
            return;
        }
        let procs = read_procs();
        let mut now = HashSet::new();
        for pid in commands(&procs, &self.panes) {
            let key = (pid, procs[&pid].start);
            if !self.done.contains(&key) {
                lower_tree(pid);
            }
            now.insert(key);
        }
        // A command is lowered once, so one that sets itself back to normal
        // stays normal.
        self.done = now;
    }
}

/// Pane pids of the tmux sessions that are orchestra sessions.
fn session_panes() -> Vec<u32> {
    let out = crate::tmux::cmd(["list-panes", "-a", "-F", "#{session_name}\t#{pane_pid}"])
        .stderr(std::process::Stdio::null())
        .output();
    let Ok(out) = out else { return Vec::new() };
    if !out.status.success() {
        return Vec::new();
    }
    let sessions = paths::sessions_dir();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let (name, pid) = l.split_once('\t')?;
            let pid = pid.parse().ok()?;
            sessions
                .join(name)
                .join("state.json")
                .exists()
                .then_some(pid)
        })
        .collect()
}

/// Lower `root` and everything below it. Scans again until nothing new
/// shows up: a child started during a scan has the old class.
fn lower_tree(root: u32) {
    let mut handled: HashSet<u32> = HashSet::new();
    for _ in 0..5 {
        let procs = read_procs();
        let kids = children(&procs);
        let mut visited: HashSet<u32> = HashSet::new();
        let mut todo = vec![root];
        let mut new = false;
        while let Some(pid) = todo.pop() {
            if !visited.insert(pid) {
                continue;
            }
            if procs.contains_key(&pid) && handled.insert(pid) {
                set_idle(pid);
                new = true;
            }
            todo.extend(kids.get(&pid).into_iter().flatten());
        }
        if !new {
            return;
        }
    }
}

/// Move `pid` to SCHED_IDLE. The call is per thread, hence the loop. Lists
/// the threads again until none is new: one started during a pass by a
/// thread not yet lowered has the old class. Errors are ignored: the process
/// may be gone.
#[cfg(target_os = "linux")]
fn set_idle(pid: u32) {
    let mut handled: HashSet<libc::pid_t> = HashSet::new();
    for _ in 0..5 {
        let Ok(dir) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
            return;
        };
        let mut new = false;
        for tid in dir
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse::<libc::pid_t>().ok())
        {
            if !handled.insert(tid) {
                continue;
            }
            new = true;
            // SAFETY: a zeroed sched_param is valid, and priority 0 is the
            // only one SCHED_IDLE accepts.
            unsafe {
                let param: libc::sched_param = std::mem::zeroed();
                libc::sched_setscheduler(tid, libc::SCHED_IDLE, &param);
            }
        }
        if !new {
            return;
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn set_idle(_pid: u32) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(comm: &str, ppid: u32, pgrp: u32) -> Proc {
        Proc {
            comm: comm.into(),
            ppid,
            pgrp,
            start: 1,
        }
    }

    fn found(procs: Vec<(u32, Proc)>, panes: &[u32]) -> Vec<u32> {
        let mut v = commands(&procs.into_iter().collect(), panes);
        v.sort_unstable();
        v
    }

    #[test]
    fn stat_with_spaces_and_parens_in_the_name() {
        let s = "42 (a (b) c) S 7 40 40 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 1 0 987 0 0";
        let got = parse_stat(s).unwrap();
        assert_eq!(got.comm, "a (b) c");
        assert_eq!((got.ppid, got.pgrp, got.start), (7, 40, 987));
    }

    #[test]
    fn finds_commands_by_their_own_group() {
        let procs = vec![
            (10, p("bash", 1, 10)),
            (11, p("claude", 10, 10)),
            (12, p("bash", 11, 12)),
            (13, p("cargo", 12, 12)),
            (14, p("cargo", 11, 14)),
            (15, p("node", 11, 10)),
        ];
        assert_eq!(found(procs, &[10]), [12, 14]);
    }

    #[test]
    fn helpers_in_the_agents_group_stay_normal() {
        // An MCP server started with `npx`.
        let procs = vec![
            (10, p("bash", 1, 10)),
            (11, p("claude", 10, 10)),
            (12, p("npm", 11, 10)),
            (13, p("sh", 12, 10)),
            (14, p("node", 13, 10)),
        ];
        assert!(found(procs, &[10]).is_empty());
    }

    #[test]
    fn the_agent_and_its_wrapper_are_never_commands() {
        let procs = vec![
            (10, p("bash", 1, 10)),
            (16, p("bash", 10, 10)),
            (17, p("sleep", 16, 10)),
            (11, p("node", 10, 10)),
            (18, p("codex", 11, 18)),
            (19, p("bash", 18, 19)),
        ];
        assert_eq!(found(procs, &[10]), [19]);
    }

    #[test]
    fn other_panes_are_ignored() {
        let procs = vec![
            (10, p("bash", 1, 10)),
            (20, p("bash", 1, 20)),
            (21, p("claude", 20, 20)),
            (22, p("bash", 21, 22)),
        ];
        assert!(found(procs, &[10]).is_empty());
    }
}
