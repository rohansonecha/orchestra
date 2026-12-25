// config.rs — Dispatch defaults set from the TUI (/backend, /model),
// persisted to ~/.orchestra/config.json.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::paths;
use crate::session::Backend;

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub default_backend: Backend,
    /// Default model per backend (keyed by `pi` / `claude` / `codex`). A
    /// missing entry means the backend's own default (for pi, that is
    /// ORCHESTRA_PROVIDER / ORCHESTRA_MODEL or pi's settings).
    #[serde(default)]
    pub models: BTreeMap<String, String>,
    /// "light" or "dark" (default): orchestra's list palette, and the pi
    /// theme new sessions use (orchestra-light / orchestra-dark).
    #[serde(default)]
    pub theme: Option<String>,
    /// Folded groups in the list ("claude", "codex").
    #[serde(default)]
    pub collapsed: Vec<String>,
    /// Stop sessions after this many idle minutes (not open, not working,
    /// no conversation writes); they stay listed and resume on Enter.
    /// Unset means 30; 0 turns it off.
    #[serde(default)]
    pub suspend_after_minutes: Option<u64>,
    /// Pinned rows, shown in their own group at the top: `session:<id>`
    /// for orchestra sessions, `<backend>:<id>` for outside ones (which
    /// stays pinned once adopted, since the session keeps that id).
    #[serde(default)]
    pub pinned: Vec<String>,
    /// Width of the Kanban RHS conversation pane in percent (20..=75).
    #[serde(default)]
    pub kanban_rhs_pct: Option<u16>,
    /// Tailscale logins that may use the web GUI. Unset: the owner of this
    /// Tailscale node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_users: Option<Vec<String>>,
    /// The web GUI's address, when `tailscale serve` does not tell it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_url: Option<String>,
}

impl Config {
    pub fn load() -> Self {
        Self::read().unwrap_or_default()
    }

    /// The defaults when there is no file; an error when there is one that
    /// cannot be read. Who may use the web GUI must not fall back to defaults.
    pub fn read() -> Result<Self, String> {
        Self::read_at(&paths::config_file())
    }

    fn read_at(path: &Path) -> Result<Self, String> {
        let failed = |e: String| format!("{}: {e}", path.display());
        match std::fs::read_to_string(path) {
            Ok(s) => serde_json::from_str(&s).map_err(|e| failed(e.to_string())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(failed(e.to_string())),
        }
    }

    pub fn save(&self) {
        let _ = std::fs::create_dir_all(paths::state_dir());
        let _ = self.save_at(&paths::config_file());
    }

    /// Leaves a file that cannot be read alone. `web_users` and `web_url` are
    /// only set by hand, so the file's are kept: `self` may be older than them.
    fn save_at(&self, path: &Path) -> Result<(), String> {
        let now = Self::read_at(path)?;
        let config = Self {
            web_users: now.web_users,
            web_url: now.web_url,
            ..self.clone()
        };
        let text = serde_json::to_string_pretty(&config).map_err(|e| e.to_string())?;
        // Through a link to the file itself. Nobody reads half a file.
        let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let tmp = path.with_extension(uuid::Uuid::new_v4().simple().to_string());
        let written = std::fs::write(&tmp, text).and_then(|()| {
            if let Ok(m) = std::fs::metadata(&path) {
                std::fs::set_permissions(&tmp, m.permissions())?;
            }
            std::fs::rename(&tmp, &path)
        });
        written.map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            e.to_string()
        })
    }

    pub fn suspend_after(&self) -> Option<std::time::Duration> {
        let test = std::env::var(TEST_SUSPEND_ENV).ok();
        if let Some(s) = test_suspend_secs(test.as_deref(), crate::tmux::test_mode()) {
            return Some(std::time::Duration::from_secs(s));
        }
        match self.suspend_after_minutes {
            Some(0) => None,
            Some(m) => Some(std::time::Duration::from_secs(m * 60)),
            None => Some(std::time::Duration::from_secs(30 * 60)),
        }
    }

    pub fn light(&self) -> bool {
        self.theme.as_deref() == Some("light")
    }

    pub fn model_for(&self, b: Backend) -> Option<String> {
        self.models.get(b.as_str()).cloned()
    }

    pub fn set_model(&mut self, b: Backend, model: Option<String>) {
        match model {
            Some(m) => self.models.insert(b.as_str().to_string(), m),
            None => self.models.remove(b.as_str()),
        };
    }

    pub fn kanban_rhs_pct(&self) -> u16 {
        self.kanban_rhs_pct.unwrap_or(42).clamp(20, 75)
    }
}

/// tests/delivery.sh sets it: the idle limit in seconds, for a test that
/// cannot wait a minute. Ignored outside test mode.
const TEST_SUSPEND_ENV: &str = "ORCHESTRA_TEST_SUSPEND_SECS";

fn test_suspend_secs(value: Option<&str>, test_mode: bool) -> Option<u64> {
    value.filter(|_| test_mode)?.parse().ok().filter(|&s| s > 0)
}

/// Check a pi model pattern against `pi --list-models` so a typo fails at
/// `/model` time instead of when a session starts. Returns the matching
/// `provider/id` lines (empty = unknown), or Err if pi couldn't be run.
pub fn pi_models_matching(pattern: &str) -> Result<Vec<String>, String> {
    let out = std::process::Command::new("pi")
        .args(["--offline", "--list-models", pattern])
        .output()
        .map_err(|e| format!("pi not runnable: {e}"))?;
    // Without a TTY on stdin pi runs in print mode, which redirects its
    // stdout to stderr — read both.
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(parse_list_models(&text))
}

/// pi's own directory: `$PI_CODING_AGENT_DIR`, else ~/.pi/agent.
pub fn pi_agent_dir() -> std::path::PathBuf {
    std::env::var_os("PI_CODING_AGENT_DIR")
        .filter(|d| !d.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| crate::paths::home().join(".pi").join("agent"))
}

/// pi's settings.json.
pub fn pi_settings() -> Option<serde_json::Value> {
    let file = pi_agent_dir().join("settings.json");
    serde_json::from_str(&std::fs::read_to_string(file).ok()?).ok()
}

/// pi's `enabledModels` patterns, if set and non-empty.
fn pi_enabled_models() -> Option<Vec<String>> {
    let v = pi_settings()?;
    let list: Vec<String> = v
        .get("enabledModels")?
        .as_array()?
        .iter()
        .filter_map(|p| p.as_str().map(str::to_string))
        .collect();
    (!list.is_empty()).then_some(list)
}

/// pi's thinking levels: `:<level>` may follow a model pattern.
const PI_THINKING_LEVELS: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

/// A pi model pattern without its `:<thinking>` suffix, and the level.
pub fn split_thinking(pattern: &str) -> Option<(&str, &str)> {
    pattern
        .rsplit_once(':')
        .filter(|(_, level)| PI_THINKING_LEVELS.contains(level))
}

/// Whether `provider/id` matches one of pi's `enabledModels` patterns.
/// Same rules as pi: case-insensitive; a pattern matches the full
/// `provider/id` or the bare id; `*` and `?` stay within one path segment,
/// `**` crosses `/`; a `:<thinking>` suffix is ignored. pi's fuzzy matching
/// is not reproduced, so a plain pattern must match exactly.
pub fn pi_model_enabled(patterns: &[String], provider: &str, id: &str) -> bool {
    let full = format!("{provider}/{id}").to_lowercase();
    let id = id.to_lowercase();
    patterns.iter().any(|p| {
        let p = p.trim().to_lowercase();
        let p = split_thinking(&p).map_or(p.as_str(), |(head, _)| head);
        glob_match(p.as_bytes(), full.as_bytes()) || glob_match(p.as_bytes(), id.as_bytes())
    })
}

fn glob_match(p: &[u8], s: &[u8]) -> bool {
    match p {
        [] => s.is_empty(),
        [b'*', b'*', rest @ ..] => (0..=s.len()).any(|i| glob_match(rest, &s[i..])),
        [b'*', rest @ ..] => {
            let seg = s.iter().position(|&c| c == b'/').unwrap_or(s.len());
            (0..=seg).any(|i| glob_match(rest, &s[i..]))
        }
        [b'?', rest @ ..] => {
            matches!(s.first(), Some(&c) if c != b'/') && glob_match(rest, &s[1..])
        }
        [c, rest @ ..] => s.first() == Some(c) && glob_match(rest, &s[1..]),
    }
}

/// The models pi offers: (provider, model id, context window as printed).
/// When pi's settings set `enabledModels`, only models in that scope.
pub fn pi_models_table() -> Vec<(String, String, String)> {
    let mut all = pi_models_all();
    if let Some(patterns) = pi_enabled_models() {
        all.retain(|(p, m, _)| pi_model_enabled(&patterns, p, m));
    }
    all
}

/// Every model pi knows: (provider, model id, context window as printed).
fn pi_models_all() -> Vec<(String, String, String)> {
    let Ok(out) = std::process::Command::new("pi")
        .args(["--offline", "--list-models"])
        .stdin(std::process::Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    text.lines()
        .skip_while(|l| !l.trim_start().starts_with("provider"))
        .skip(1)
        .filter_map(|l| {
            let mut c = l.split_whitespace();
            Some((
                c.next()?.to_string(),
                c.next()?.to_string(),
                c.next().unwrap_or("").to_string(),
            ))
        })
        .collect()
}

/// `pi --list-models` prints a table: provider, model, ... columns.
fn parse_list_models(text: &str) -> Vec<String> {
    text.lines()
        .skip_while(|l| !l.trim_start().starts_with("provider"))
        .skip(1)
        .filter_map(|l| {
            let mut cols = l.split_whitespace();
            Some(format!("{}/{}", cols.next()?, cols.next()?))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_idle_limit_only_in_test_mode() {
        assert_eq!(test_suspend_secs(Some("30"), true), Some(30));
        assert_eq!(test_suspend_secs(Some("30"), false), None);
        assert_eq!(test_suspend_secs(Some("0"), true), None);
        assert_eq!(test_suspend_secs(Some("x"), true), None);
        assert_eq!(test_suspend_secs(None, true), None);
    }

    #[test]
    fn enabled_model_patterns() {
        let pats: Vec<String> = [
            "google-vertex/gemini-4-*",
            "skypilot-tokens/**",
            "Kimi-K9:high",
        ]
        .map(String::from)
        .to_vec();
        assert!(pi_model_enabled(&pats, "google-vertex", "gemini-4-neon"));
        assert!(!pi_model_enabled(
            &pats,
            "google-vertex",
            "gemini-3.5-flash"
        ));
        assert!(!pi_model_enabled(&pats, "google", "gemini-4-neon"));
        assert!(pi_model_enabled(
            &pats,
            "skypilot-tokens",
            "zai-org/GLM-5.3"
        ));
        assert!(pi_model_enabled(&pats, "x", "kimi-k9"));
        let one: Vec<String> = vec!["skypilot-tokens/*".into()];
        assert!(!pi_model_enabled(
            &one,
            "skypilot-tokens",
            "zai-org/GLM-5.3"
        ));
        assert!(pi_model_enabled(
            &["*/gemini-?-neon".into()],
            "google-vertex",
            "gemini-4-neon"
        ));
    }

    #[test]
    fn a_broken_file_is_an_error_and_stays() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert_eq!(Config::read_at(&path), Ok(Config::default()));
        for broken in [
            "",
            r#"{"web_users": ["#,
            r#"{"web_users": ["a@b.c"], "kanban_rhs_pct": "x"}"#,
        ] {
            std::fs::write(&path, broken).unwrap();
            assert!(Config::read_at(&path).is_err(), "{broken}");
            assert!(Config::default().save_at(&path).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);
        }
    }

    #[test]
    fn saving_keeps_who_may_use_the_web_gui() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let old = Config {
            theme: Some("light".into()),
            ..Config::default()
        };
        old.save_at(&path).unwrap();
        std::fs::write(&path, r#"{"web_users": [], "web_url": "https://x"}"#).unwrap();
        old.save_at(&path).unwrap();
        let now = Config::read_at(&path).unwrap();
        assert_eq!(now.web_users, Some(vec![]));
        assert_eq!(now.web_url.as_deref(), Some("https://x"));
        assert_eq!(now.theme.as_deref(), Some("light"));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn roundtrip_and_defaults() {
        let c: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(c.default_backend, Backend::Pi);
        let mut c = c;
        c.default_backend = Backend::Codex;
        c.set_model(Backend::Pi, Some("openrouter/x".into()));
        let s = serde_json::to_string(&c).unwrap();
        assert!(s.contains("\"codex\""));
        let back: Config = serde_json::from_str(&s).unwrap();
        assert_eq!(back.model_for(Backend::Pi).as_deref(), Some("openrouter/x"));
        let mut back = back;
        back.set_model(Backend::Pi, None);
        assert!(back.model_for(Backend::Pi).is_none());
    }

    #[test]
    fn parses_list_models_table() {
        let t = "provider    model              context  max-out\n\
                 anthropic   claude-opus-5-5    1M       128K\n\
                 orchestra   glm-5              256K     8K\n";
        assert_eq!(
            parse_list_models(t),
            vec!["anthropic/claude-opus-5-5", "orchestra/glm-5"]
        );
    }
}
