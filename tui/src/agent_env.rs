// agent_env.rs — Which variables of ~/.orchestra/env an agent gets.
//
// The file holds the credentials of every tool on the box. An agent, and with
// it every command it runs, gets the basics, orchestra's own settings and the
// credentials its own program needs; everything else in the file is unset. The
// session wrapper (session::wrapper_script) evaluates what
// `orchestra agent-env` prints in the subshell that becomes the agent, so a
// changed key is used at the next start of the agent.
//
// This limits what leaks by accident (a printed environment, a tool that sends
// it along). It is not a sandbox: agents run as root and can read the file.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::Value;

use crate::config;
use crate::repo;
use crate::session::{sq, Backend};
use crate::switch;

const USAGE: &str = "usage: orchestra agent-env <claude|codex|pi> [<pi session dir> [<model>]]\n\n\
     Print the shell commands that give an agent its part of ~/.orchestra/env.";

/// Not secret and needed by any program; never unset.
const BASICS: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TERM",
    "COLORTERM",
    "LANG",
    "TZ",
    "TMPDIR",
    "EDITOR",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
];

const PROXIES: &[&str] = &["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"];

/// Parts of a name that mark an `ORCHESTRA_*` variable as secret.
const SECRET_PARTS: &[&str] = &[
    "KEY",
    "KEYS",
    "TOKEN",
    "TOKENS",
    "SECRET",
    "SECRETS",
    "PASSWORD",
    "PASS",
    "CREDENTIAL",
    "CREDENTIALS",
    "AUTH",
];

/// Variables bash itself sets or changes.
const SHELL_OWN: &[&str] = &["_", "PWD", "OLDPWD", "SHLVL"];

/// The first part of the names of pi's built-in providers.
const BUILTIN: &[&str] = &[
    "anthropic",
    "openai",
    "openrouter",
    "google",
    "groq",
    "mistral",
    "xai",
    "deepseek",
    "cerebras",
    "zai",
    "together",
    "fireworks",
    "nvidia",
    "minimax",
    "moonshotai",
    "kimi",
    "opencode",
    "vercel",
    "huggingface",
    "amazon",
    "azure",
    "cloudflare",
    "github",
    "baseten",
    "meta",
    "qwen",
    "xiaomi",
    "ant",
];

/// Whether `name` is not secret and needed by any program.
pub(crate) fn is_basic(name: &str) -> bool {
    BASICS.contains(&name) || name.starts_with("LC_")
}

/// Whether an agent on `backend` gets the variable `name`. `provider_vars`
/// says whether pi's provider in use reads it.
fn wanted(name: &str, backend: Backend, provider_vars: &dyn Fn(&str) -> bool) -> bool {
    let starts = |prefixes: &[&str]| prefixes.iter().any(|p| name.starts_with(p));
    let basic = is_basic(name) || PROXIES.iter().any(|p| name.eq_ignore_ascii_case(p));
    let setting =
        name.starts_with("ORCHESTRA_") && !name.split('_').any(|p| SECRET_PARTS.contains(&p));
    basic
        || setting
        || match backend {
            Backend::Claude => starts(&["ANTHROPIC_", "CLAUDE_"]),
            Backend::Codex => starts(&["OPENAI_", "CODEX_"]),
            Backend::Pi => starts(&["PI_"]) || provider_vars(name),
        }
}

/// Whether `text` has `word` with no letter, digit or `_` next to it.
fn has_word(text: &str, word: &str) -> bool {
    let part = |c: char| c.is_ascii_alphanumeric() || c == '_';
    text.match_indices(word)
        .any(|(at, _)| !text[..at].ends_with(part) && !text[at + word.len()..].starts_with(part))
}

/// The prefixes of the variables pi's built-in `provider` reads.
fn builtin_prefixes(provider: &str) -> Vec<String> {
    let first = provider.split('-').next().unwrap_or_default();
    match first {
        "" => vec![],
        "google" => vec!["GOOGLE_".into(), "GEMINI_".into()],
        "amazon" => vec!["AWS_".into()],
        "huggingface" => vec!["HF_".into()],
        "vercel" => vec!["AI_GATEWAY_".into()],
        "moonshotai" => vec!["MOONSHOT_".into()],
        "github" => vec!["COPILOT_".into()],
        p => vec![format!("{}_", p.to_uppercase())],
    }
}

/// Whether `provider` reads the variable `name`: its entry in pi's
/// models.json mentions it, or it is one of a built-in provider's.
fn provider_wants(provider: &str, models_json: &Value, name: &str) -> bool {
    let mut entry = models_json["providers"][provider].clone();
    if let Some(o) = entry.as_object_mut() {
        o.remove("models");
    }
    has_word(&entry.to_string(), name)
        || builtin_prefixes(provider)
            .iter()
            .any(|p| name.starts_with(p.as_str()))
}

/// `provider_wants` for any of `providers`; with none known, for any provider
/// in models.json and any built-in one.
fn any_provider_wants(providers: &[String], models_json: &Value, name: &str) -> bool {
    if !providers.is_empty() {
        return providers
            .iter()
            .any(|p| provider_wants(p, models_json, name));
    }
    let custom = models_json["providers"].as_object();
    custom
        .into_iter()
        .flat_map(|o| o.keys().map(String::as_str))
        .chain(BUILTIN.iter().copied())
        .any(|p| provider_wants(p, models_json, name))
}

/// The part of a pi model name before the first `/`.
fn provider_of(model: &str) -> Option<String> {
    model
        .split_once('/')
        .map(|(p, _)| p.to_string())
        .filter(|p| !p.is_empty())
}

/// The provider of the last model a pi session was switched to.
fn last_provider(session_dir: &Path) -> Option<String> {
    let text = std::fs::read(switch::newest(switch::jsonl_in(session_dir))?).ok()?;
    String::from_utf8_lossy(&text)
        .lines()
        .rev()
        .filter(|l| l.contains("model_change"))
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["type"] == "model_change")
        .filter_map(|v| v["provider"].as_str().map(str::to_string))
        // What orchestra writes into a conversation it converted for pi.
        .find(|p| p != "imported")
}

/// The providers a pi session uses: its model's and the one it was last
/// switched to, else the default one. Empty: unknown, also when a model is
/// named without its provider, as any provider may serve it.
fn pi_providers(
    session_dir: Option<&Path>,
    model: Option<&str>,
    file: &BTreeMap<String, String>,
) -> Vec<String> {
    let last = session_dir.and_then(last_provider);
    if let Some(m) = model {
        return match provider_of(m) {
            Some(p) => [p].into_iter().chain(last).collect(),
            None => Vec::new(),
        };
    }
    if last.is_some() {
        return last.into_iter().collect();
    }
    let set = |k: &str| file.get(k).filter(|v| !v.is_empty());
    let default = match (set("ORCHESTRA_PROVIDER"), set("ORCHESTRA_MODEL")) {
        (Some(p), _) => Some(p.clone()),
        (None, Some(m)) => provider_of(m),
        (None, None) => {
            config::pi_settings().and_then(|s| s["defaultProvider"].as_str().map(str::to_string))
        }
    };
    default.into_iter().collect()
}

/// What bash makes of the env file: the variables it sets with their values,
/// and the names of all of them (also of those without a value).
fn sourced(path: &Path) -> (BTreeMap<String, String>, BTreeSet<String>) {
    let content = std::fs::read(path).unwrap_or_default();
    let mut names: BTreeSet<String> = repo::env_file_entries(&String::from_utf8_lossy(&content))
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    // Without the names the file sets, so that a value this process already
    // has is not taken for the file's. The basics stay: PATH=$PATH:/x.
    let before: BTreeMap<String, String> = std::env::vars_os()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })
        .filter(|(k, _)| BASICS.contains(&k.as_str()) || !names.contains(k))
        .collect();
    let mut bash = Command::new("bash");
    bash.args([
        "--norc",
        "--noprofile",
        "-c",
        "set -a; . \"$1\" >/dev/null 2>&1; /usr/bin/env -0",
        "_",
    ])
    .arg(path)
    .stdin(Stdio::null())
    .stderr(Stdio::null());
    for name in names.iter().filter(|n| !BASICS.contains(&n.as_str())) {
        bash.env_remove(name);
    }
    let out = bash.output().map(|o| o.stdout).unwrap_or_default();
    let after: BTreeMap<String, String> = String::from_utf8_lossy(&out)
        .split('\0')
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    for (k, v) in &after {
        let changed = before.get(k) != Some(v);
        if changed && is_name(k) && !SHELL_OWN.contains(&k.as_str()) {
            names.insert(k.clone());
        }
    }
    let values = after
        .into_iter()
        .filter(|(k, _)| names.contains(k))
        .collect();
    (values, names)
}

/// Whether bash can `export` and `unset` it.
fn is_name(s: &str) -> bool {
    !s.starts_with(|c: char| c.is_ascii_digit())
        && !s.is_empty()
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The shell commands that export the wanted variables and unset the others.
fn script(
    values: &BTreeMap<String, String>,
    names: &BTreeSet<String>,
    wanted: &dyn Fn(&str) -> bool,
) -> String {
    let mut out = String::new();
    for name in names.iter().filter(|n| is_name(n)) {
        if wanted(name) {
            if let Some(v) = values.get(name) {
                out.push_str(&format!("export {name}={}\n", sq(v)));
            }
        } else if !BASICS.contains(&name.as_str()) {
            out.push_str(&format!("unset {name}\n"));
        }
    }
    out
}

/// `orchestra agent-env <agent> [<pi session dir> [<model>]]`
pub fn run_cli(args: &[String]) {
    let backend = match args.first().map(String::as_str) {
        Some("claude") => Backend::Claude,
        Some("codex") => Backend::Codex,
        Some("pi") => Backend::Pi,
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    };
    let file = crate::paths::env_file();
    if !file.exists() {
        return;
    }
    let (values, names) = sourced(&file);
    // pi will read its files where the env file says: look there too.
    if let Some(dir) = values.get("PI_CODING_AGENT_DIR") {
        std::env::set_var("PI_CODING_AGENT_DIR", dir);
    }
    let (providers, models) = if backend == Backend::Pi {
        let models = std::fs::read_to_string(config::pi_agent_dir().join("models.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or(Value::Null);
        let dir = args.get(1).map(Path::new);
        let model = args.get(2).map(String::as_str);
        (pi_providers(dir, model, &values), models)
    } else {
        (Vec::new(), Value::Null)
    };
    let provider_vars = |name: &str| any_provider_wants(&providers, &models, name);
    print!(
        "{}",
        script(&values, &names, &|n| wanted(n, backend, &provider_vars))
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn models() -> Value {
        json!({"providers": {"sail": {
            "apiKey": "!printf %s \"$SAIL_API_KEY\"",
            "models": [{"id": "x", "note": "LINEAR_TOKEN"}]
        }}})
    }

    fn pi_wants(providers: &[&str], name: &str) -> bool {
        let providers: Vec<String> = providers.iter().map(|p| p.to_string()).collect();
        let models = models();
        wanted(name, Backend::Pi, &|n| {
            any_provider_wants(&providers, &models, n)
        })
    }

    fn map(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        entries
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn claude_and_codex_get_only_their_own_credentials() {
        let none = |_: &str| false;
        let claude = |n: &str| wanted(n, Backend::Claude, &none);
        for n in [
            "SAIL_API_KEY",
            "LINEAR_TOKEN",
            "OPENAI_API_KEY",
            "ORCHESTRA_API_KEY",
        ] {
            assert!(!claude(n), "{n}");
        }
        for n in [
            "ORCHESTRA_MODEL",
            "ANTHROPIC_API_KEY",
            "CLAUDE_CODE_X",
            "PATH",
            "LC_ALL",
            "https_proxy",
            "NO_PROXY",
        ] {
            assert!(claude(n), "{n}");
        }
        assert!(wanted("OPENAI_API_KEY", Backend::Codex, &none));
        assert!(!wanted("ANTHROPIC_API_KEY", Backend::Codex, &none));
    }

    #[test]
    fn pi_gets_the_key_of_the_provider_in_use() {
        assert!(pi_wants(&["sail"], "SAIL_API_KEY"));
        assert!(!pi_wants(&["sail"], "OPENROUTER_API_KEY"));
        assert!(pi_wants(&["openrouter"], "OPENROUTER_API_KEY"));
        assert!(!pi_wants(&["openrouter"], "SAIL_API_KEY"));
        assert!(pi_wants(&["google-vertex"], "GEMINI_API_KEY"));
        assert!(pi_wants(&["sail"], "PI_CODING_AGENT_DIR"));
        // Unknown: what any provider reads, but nothing else.
        assert!(pi_wants(&[], "SAIL_API_KEY"));
        assert!(pi_wants(&[], "OPENROUTER_API_KEY"));
        assert!(!pi_wants(&[], "LINEAR_TOKEN"));
    }

    #[test]
    fn names_match_as_whole_words() {
        assert!(has_word("a $KEY b", "KEY"));
        assert!(!has_word("$MY_KEY $KEY2", "KEY"));
    }

    #[test]
    fn pi_providers_from_the_model_and_the_last_switch() {
        let dir = tempfile::tempdir().unwrap();
        let line = |p: &str| {
            json!({"type": "model_change", "provider": p, "modelId": "m"}).to_string() + "\n"
        };
        std::fs::write(
            dir.path().join("a.jsonl"),
            [
                line("openai"),
                line("groq"),
                "{\"type\":\"message\"}\n".into(),
                line("imported"),
            ]
            .concat(),
        )
        .unwrap();
        let file = map(&[("ORCHESTRA_PROVIDER", "xai"), ("ORCHESTRA_MODEL", "a/b")]);
        let d = Some(dir.path());
        assert_eq!(pi_providers(d, Some("sail/z/m"), &file), ["sail", "groq"]);
        assert_eq!(pi_providers(d, None, &file), ["groq"]);
        assert_eq!(pi_providers(None, None, &file), ["xai"]);
        let file = map(&[("ORCHESTRA_MODEL", "a/b")]);
        assert_eq!(pi_providers(None, None, &file), ["a"]);
        // A model without its provider: unknown, whatever was used before.
        assert!(pi_providers(None, Some("no-slash"), &file).is_empty());
        assert!(pi_providers(d, Some("no-slash"), &file).is_empty());
        let file = map(&[("ORCHESTRA_MODEL", "no-slash")]);
        assert!(pi_providers(None, None, &file).is_empty());
    }

    #[test]
    fn sourced_reads_the_file_as_bash_does() {
        let dir = tempfile::tempdir().unwrap();
        let env = dir.path().join("env");
        std::fs::write(
            &env,
            "# c\nPATH=$PATH:/x\nexport A_Q=\"it's a value\"\nA_ONE=1 A_TWO=2\nA_EMPTY=\necho noise\n",
        )
        .unwrap();
        let (values, names) = sourced(&env);
        let path = std::env::var("PATH").unwrap();
        assert_eq!(values["PATH"], format!("{path}:/x"));
        assert_eq!(values["A_Q"], "it's a value");
        assert_eq!((&*values["A_ONE"], &*values["A_TWO"]), ("1", "2"));
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        assert_eq!(names, ["A_EMPTY", "A_ONE", "A_Q", "A_TWO", "PATH"]);
    }

    #[test]
    fn the_script_sets_the_wanted_and_unsets_the_rest() {
        let values = map(&[("HOME", "/h"), ("KEEP", "it's; $x"), ("DROP", "secret")]);
        let names: BTreeSet<String> = ["HOME", "KEEP", "DROP", "GONE"]
            .iter()
            .map(|n| n.to_string())
            .collect();
        let s = script(&values, &names, &|n| n == "KEEP");
        assert_eq!(s, "unset DROP\nunset GONE\nexport KEEP='it'\\''s; $x'\n");
        assert!(!s.contains("secret") && !s.contains("HOME"), "{s}");
        let out = Command::new("bash")
            .args([
                "--norc",
                "--noprofile",
                "-c",
                "eval \"$1\"; echo \"$KEEP|${DROP-none}|${GONE-none}\"",
                "_",
                &s,
            ])
            .env("DROP", "old")
            .env("GONE", "old")
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "it's; $x|none|none\n");
    }
}
