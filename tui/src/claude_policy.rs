// claude_policy.rs — Keeps Claude Code from recommending plugins in the
// sessions orchestra starts: the "LSP plugin recommendation" prompt covers
// the input box, and no setting turns it off for one session. A policy that
// blocks the official marketplace does. `--managed-settings` is not in
// `claude --help`, so it is passed only to a Claude Code that knows it.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::paths;

const FLAG: &str = "--managed-settings";
const POLICY: &str =
    r#"{"blockedMarketplaces":[{"source":"github","repo":"anthropics/claude-plugins-official"}]}"#;
const OFFICIAL: &str = "claude-plugins-official";
/// Claude Code runs its session hooks before it reports the missing prompt.
const PROBE_POLICY: &str = r#"{"disableAllHooks":true}"#;
/// How long Claude Code may take to say whether it knows `FLAG`.
const PROBE_WAIT: Duration = Duration::from_secs(5);

/// The arguments that turn plugin recommendations off for one session;
/// empty when they would do harm or this Claude Code does not know them.
pub fn args() -> Vec<String> {
    let plugins = paths::home().join(".claude").join("plugins");
    let read = |f: &str| std::fs::read_to_string(plugins.join(f)).unwrap_or_default();
    let block = should_block(
        &read("known_marketplaces.json"),
        &read("installed_plugins.json"),
        Path::new("/etc/claude-code").exists(),
    );
    if block && knows_flag() {
        vec![FLAG.into(), POLICY.into()]
    } else {
        Vec::new()
    }
}

/// `known` and `installed` are Claude Code's lists of marketplaces and
/// installed plugins. The policy would stop installed plugins from loading,
/// and could get in the way of the machine's own policy (`managed`).
fn should_block(known: &str, installed: &str, managed: bool) -> bool {
    known.contains(&format!("\"{OFFICIAL}\""))
        && !installed.contains(&format!("@{OFFICIAL}\""))
        && !managed
}

/// Whether `claude` accepts `FLAG`: with `-p` and no prompt it stops before
/// any request, and its error is about the flag or about the prompt.
fn knows_flag() -> bool {
    let Ok(mut child) = Command::new("claude")
        .args([FLAG, PROBE_POLICY, "-p"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    else {
        return false;
    };
    let started = Instant::now();
    while matches!(child.try_wait(), Ok(None)) {
        if started.elapsed() >= PROBE_WAIT {
            let _ = child.kill();
            let _ = child.wait();
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child
        .wait_with_output()
        .is_ok_and(|o| accepted(&String::from_utf8_lossy(&o.stderr)))
}

/// Whether the probe's error is about the missing prompt.
fn accepted(stderr: &str) -> bool {
    stderr.contains("Input must be provided")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_only_without_official_plugins() {
        let known = r#"{"claude-plugins-official":{}}"#;
        assert!(should_block(known, "", false));
        assert!(should_block(known, r#"{"plugins":{"x@other":[]}}"#, false));
        let installed = r#"{"plugins":{"rust-analyzer-lsp@claude-plugins-official":[]}}"#;
        assert!(!should_block(known, installed, false));
        assert!(!should_block("", "", false));
        assert!(!should_block(known, "", true));
    }

    #[test]
    fn only_a_claude_that_knows_the_flag() {
        assert!(accepted(
            "Error: Input must be provided either through stdin or as a prompt argument when using --print"
        ));
        assert!(!accepted("error: unknown option '--managed-settings'"));
        assert!(!accepted(""));
    }

    #[test]
    fn policy_is_json() {
        let policy: serde_json::Value = serde_json::from_str(POLICY).unwrap();
        assert_eq!(
            policy["blockedMarketplaces"][0]["repo"],
            "anthropics/claude-plugins-official"
        );
    }
}
