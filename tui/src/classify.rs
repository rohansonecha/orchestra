// classify.rs — Fast decision-model classification via SubQ Snap 1.2
// (POST https://api.subq.ai/v1/systemone) for Orchestra's universal prompt bar.
//
// Uses `curl` via std::process::Command (run off the UI thread) so we add
// zero extra HTTP/TLS crates to Cargo.toml.

use std::io::Write;
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::phases::Phases;

const SYSTEMONE_URL: &str = "https://api.subq.ai/v1/systemone";
const DEFAULT_MODEL: &str = "subq-snap-1.2";

/// What kind of work item an ingested prompt represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IngestKind {
    Feature,
    Bug,
    Review,
    Qq,
}

impl IngestKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Feature => "feature",
            Self::Bug => "bug",
            Self::Review => "review",
            Self::Qq => "qq",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Feature => "Feature",
            Self::Bug => "Bug",
            Self::Review => "Review",
            Self::Qq => "QQ",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "feature" | "task" => Some(Self::Feature),
            "bug" | "investigate" | "investigation" => Some(Self::Bug),
            "review" | "pr" => Some(Self::Review),
            "qq" | "question" => Some(Self::Qq),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Classification {
    pub kind: IngestKind,
    pub kind_confidence: f64,
    /// Phase key.
    pub phase: String,
    pub project: String,
}

pub fn has_subq_key() -> bool {
    std::env::var("SUBQ_API_KEY").is_ok_and(|k| !k.trim().is_empty())
}

/// Build the SubQ System One request payload.
pub fn build_request(prompt: &str, projects: &[String], active_project: Option<&str>, phases: &Phases) -> Value {
    let mut questions = Map::new();
    questions.insert(
        "kind".into(),
        json!({
            "type": "choice",
            "instructions": "Classify this software engineering prompt into one work type.",
            "criteria": {
                "feature": "Design, plan, build, refactor, or implement a new feature or code change",
                "bug": "Investigate, diagnose, debug, or fix a bug, crash, failure, error, or unexpected behavior",
                "review": "Review a pull request, diff, commit, code change, or design document",
                "qq": "Quick question, codebase lookup, explanation, or exploratory question with no code change requested"
            }
        }),
    );
    let choices = phases.classifier_choices();
    if !choices.is_empty() {
        let mut crit = Map::new();
        for (key, hint) in choices {
            crit.insert(key.to_string(), json!(hint));
        }
        questions.insert(
            "phase".into(),
            json!({
                "type": "choice",
                "instructions": "If this is a feature or code change, which Kanban phase should it start in?",
                "criteria": crit
            }),
        );
    }

    // Only ask Snap to pick a project when the user is viewing "All" and
    // has multiple projects to choose from.
    if active_project.is_none() && projects.len() > 1 {
        let mut crit = Map::new();
        for p in projects {
            if p == "default" {
                crit.insert(p.clone(), json!("General or does not clearly match another named project"));
            } else {
                crit.insert(p.clone(), json!(format!("Relates to project '{p}'")));
            }
        }
        questions.insert(
            "project".into(),
            json!({
                "type": "choice",
                "instructions": "Which project does this prompt belong to?",
                "criteria": crit
            }),
        );
    }

    let model = std::env::var("SUBQ_MODEL").ok().filter(|m| !m.trim().is_empty()).unwrap_or_else(|| DEFAULT_MODEL.to_string());
    json!({
        "model": model,
        "state": prompt,
        "questions": questions,
    })
}

/// Parse a SubQ System One JSON response into a `Classification`.
pub fn parse_response(
    body: &str,
    active_project: Option<&str>,
    fallback_phase: &str,
    phases: &Phases,
) -> Result<Classification, String> {
    let v: Value = serde_json::from_str(body).map_err(|e| format!("bad JSON from SubQ: {e}"))?;
    if let Some(detail) = v.get("detail") {
        let msg = detail.get("message").and_then(Value::as_str).unwrap_or("API error");
        return Err(format!("SubQ error: {msg}"));
    }
    let answers = v.get("answers").ok_or("missing answers in SubQ response")?;

    let kind_ans = answers.get("kind").ok_or("missing kind answer")?;
    let kind_str = kind_ans.get("choice").and_then(Value::as_str).ok_or("missing kind.choice")?;
    let kind = IngestKind::parse(kind_str).ok_or_else(|| format!("unknown kind '{kind_str}'"))?;
    let kind_confidence = kind_ans.get("confidence").and_then(Value::as_f64).unwrap_or(0.0);

    let phase = if kind != IngestKind::Feature {
        phases.for_kind(kind).key.clone()
    } else {
        let phase_ans = answers.get("phase");
        let conf = phase_ans.and_then(|a| a.get("confidence")).and_then(Value::as_f64).unwrap_or(0.0);
        let picked = if conf >= 0.6 {
            phase_ans
                .and_then(|a| a.get("choice"))
                .and_then(Value::as_str)
                .and_then(|c| phases.find(c))
                .filter(|p| !p.hint.is_empty())
        } else {
            None
        };
        picked.map(|p| p.key.clone()).unwrap_or_else(|| fallback_phase.to_string())
    };

    let project = if let Some(p) = active_project {
        p.to_string()
    } else {
        answers
            .get("project")
            .and_then(|a| {
                let conf = a.get("confidence").and_then(Value::as_f64).unwrap_or(0.0);
                if conf >= 0.55 {
                    a.get("choice").and_then(Value::as_str).map(str::to_string)
                } else {
                    None
                }
            })
            .unwrap_or_else(|| "default".to_string())
    };

    Ok(Classification { kind, kind_confidence, phase, project })
}

/// Classify `prompt` synchronously using SubQ Snap 1.2 (call from a worker thread).
pub fn classify_prompt(
    prompt: &str,
    projects: &[String],
    active_project: Option<&str>,
    fallback_phase: &str,
    phases: &Phases,
) -> Result<Classification, String> {
    let key = std::env::var("SUBQ_API_KEY").map_err(|_| "SUBQ_API_KEY not set".to_string())?;
    let key = key.trim();
    if key.is_empty() {
        return Err("SUBQ_API_KEY is empty".into());
    }
    let payload = build_request(prompt, projects, active_project, phases);
    let body_bytes = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;

    let mut child = Command::new("curl")
        .args([
            "-sS",
            "-m",
            "5",
            "-X",
            "POST",
            SYSTEMONE_URL,
            "-H",
            &format!("Authorization: Bearer {key}"),
            "-H",
            "Content-Type: application/json",
            "--data-binary",
            "@-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to run curl: {e}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&body_bytes);
    }
    let out = child.wait_with_output().map_err(|e| format!("curl failed: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("SubQ request failed: {}", err.trim()));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    parse_response(&text, active_project, fallback_phase, phases)
}

/// Ask Claude Haiku for a 2–4 word title for `prompt` (run on a worker thread).
pub fn short_title(prompt: &str) -> Option<String> {
    let snippet: String = prompt.trim().chars().take(600).collect();
    if snippet.is_empty() {
        return None;
    }
    let ask = format!(
        "Reply with ONLY a very short 2-4 word title (no quotes, no markdown, no trailing punctuation) summarizing this engineering task:\n\n{snippet}"
    );
    let out = Command::new("claude")
        .args(["-p", "--model", "haiku", "--no-session-persistence", "--tools", "", "--", &ask])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    clean_title(&String::from_utf8_lossy(&out.stdout))
}

fn clean_title(raw: &str) -> Option<String> {
    let line = raw.lines().map(str::trim).find(|l| !l.is_empty())?;
    let t = line
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | '*' | '#' | ' '))
        .trim_end_matches(|c: char| matches!(c, '.' | ':' | ';' | '!' | '?'))
        .trim();
    if t.is_empty() {
        return None;
    }
    let capped: String = t.chars().take(48).collect();
    Some(capped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_review_classification_straight_to_review_phase() {
        let raw = r#"{
            "model": "subq-snap-1.2",
            "answers": {
                "kind": {"type": "choice", "choice": "review", "confidence": 0.99},
                "phase": {"type": "choice", "choice": "plan", "confidence": 0.8}
            }
        }"#;
        let c = parse_response(raw, None, "plan", &Phases::seed()).unwrap();
        assert_eq!(c.kind, IngestKind::Review);
        assert_eq!(c.phase, "review");
        assert_eq!(c.project, "default");
    }

    #[test]
    fn parses_bug_and_project_when_confident() {
        let raw = r#"{
            "model": "subq-snap-1.2",
            "answers": {
                "kind": {"type": "choice", "choice": "bug", "confidence": 0.94},
                "phase": {"type": "choice", "choice": "plan", "confidence": 0.5},
                "project": {"type": "choice", "choice": "gpu-manager", "confidence": 0.88}
            }
        }"#;
        let c = parse_response(raw, None, "plan", &Phases::seed()).unwrap();
        assert_eq!(c.kind, IngestKind::Bug);
        assert_eq!(c.phase, "investigate");
        assert_eq!(c.project, "gpu-manager");
    }

    #[test]
    fn active_project_overrides_classifier_project() {
        let raw = r#"{
            "model": "subq-snap-1.2",
            "answers": {
                "kind": {"type": "choice", "choice": "qq", "confidence": 0.91},
                "project": {"type": "choice", "choice": "other", "confidence": 0.95}
            }
        }"#;
        let c = parse_response(raw, Some("gpu-manager"), "plan", &Phases::seed()).unwrap();
        assert_eq!(c.kind, IngestKind::Qq);
        assert_eq!(c.project, "gpu-manager");
    }

    fn answer(kind: &str, phase: &str, conf: f64) -> String {
        format!(
            r#"{{"answers": {{"kind": {{"choice": "{kind}", "confidence": 0.9}}, "phase": {{"choice": "{phase}", "confidence": {conf}}}}}}}"#
        )
    }

    #[test]
    fn bug_and_qq_route_by_intake() {
        let s = Phases::seed();
        assert_eq!(parse_response(&answer("bug", "plan", 0.9), None, "plan", &s).unwrap().phase, "investigate");
        assert_eq!(parse_response(&answer("qq", "plan", 0.9), None, "plan", &s).unwrap().phase, "investigate");
        assert_eq!(parse_response(&answer("feature", "testing", 0.9), None, "plan", &s).unwrap().phase, "testing");
        assert_eq!(parse_response(&answer("feature", "testing", 0.5), None, "plan", &s).unwrap().phase, "plan");
    }

    #[test]
    fn phase_answer_without_hint_falls_back() {
        let s = Phases::seed();
        assert_eq!(parse_response(&answer("feature", "done", 0.9), None, "plan", &s).unwrap().phase, "plan");
        assert_eq!(parse_response(&answer("feature", "investigate", 0.9), None, "testing", &s).unwrap().phase, "testing");
    }

    #[test]
    fn build_request_lists_hinted_phases() {
        let v = build_request("x", &[], None, &Phases::seed());
        let mut keys: Vec<&String> = v["questions"]["phase"]["criteria"].as_object().unwrap().keys().collect();
        keys.sort();
        assert_eq!(keys, vec!["implementation", "plan", "review", "testing"]);
        assert!(v["questions"]["phase"]["criteria"]["plan"].as_str().unwrap().starts_with("Needs design"));
    }

    #[test]
    fn cleans_haiku_short_title() {
        assert_eq!(clean_title("\"Review SGLang PD PR.\"\n"), Some("Review SGLang PD PR".into()));
        assert_eq!(clean_title("**Fix Auth Race**"), Some("Fix Auth Race".into()));
        assert_eq!(clean_title("   \n  "), None);
    }
}
