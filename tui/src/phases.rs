// phases.rs — Kanban phases as data: ordered rows of the `phases` table,
// each with a stable key, a label that can be renamed, and the attributes
// code checks instead of phase names. Also `orchestra phase` and `/phase`.

use std::collections::{BTreeMap, HashMap};

use crate::classify::IngestKind;
use crate::db::Db;
use crate::switch::Target;
use crate::task::{ApprovalPoint, Role};

#[derive(Debug, Clone, PartialEq)]
pub struct Phase {
    /// Stable id stored on tasks, e.g. "plan".
    pub key: String,
    /// Shown on the board, renameable.
    pub label: String,
    /// Approval needed to enter or pass this phase.
    pub approval: Option<ApprovalPoint>,
    /// Worker role that works in this phase.
    pub worker: Option<Role>,
    /// Kinds routed here; first = kind when a caller names only this phase.
    pub intake: Vec<IngestKind>,
    /// Classifier criterion; "" = the classifier never picks it.
    pub hint: String,
    /// Extra lowercase words that name it.
    pub aliases: Vec<String>,
    /// Default agent/model; None = global default.
    pub model: Option<Target>,
    /// Left off the board unless Rohan shows hidden columns.
    pub hidden: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Phases(Vec<Phase>);

/// Key of the board's fixed first column (project orchestrators); never a phase.
pub const ORCHESTRATE_KEY: &str = "orchestrate";

/// The spec a target is stored as: `claude`, `claude:opus`, `pi:<provider>/<model>`.
pub fn target_spec(t: &Target) -> String {
    match &t.model {
        Some(m) if !m.is_empty() => format!("{}:{m}", t.backend.as_str()),
        _ => t.backend.as_str().to_string(),
    }
}

fn seed_row(
    key: &str,
    label: &str,
    approval: Option<ApprovalPoint>,
    worker: Option<Role>,
    intake: &[IngestKind],
    hint: &str,
    aliases: &[&str],
) -> Phase {
    Phase {
        key: key.into(),
        label: label.into(),
        approval,
        worker,
        intake: intake.to_vec(),
        hint: hint.into(),
        aliases: aliases.iter().map(|a| a.to_string()).collect(),
        model: None,
        hidden: false,
    }
}

impl Phases {
    /// The six phases a new database starts with.
    pub fn seed() -> Phases {
        let mut done = seed_row(
            "done",
            "Done",
            Some(ApprovalPoint::Merge),
            None,
            &[],
            "",
            &["finished", "merged"],
        );
        done.hidden = true;
        Phases(vec![
            seed_row("investigate", "Investigate", None, None, &[IngestKind::Bug, IngestKind::Qq], "", &["investigation", "triage"]),
            seed_row(
                "plan",
                "Plan",
                None,
                None,
                &[IngestKind::Feature],
                "Needs design, architecture, scoping, or planning before writing code (default for most new features)",
                &["planning"],
            ),
            seed_row(
                "implementation",
                "Implementation",
                Some(ApprovalPoint::Plan),
                Some(Role::Implementer),
                &[],
                "Small, clear, well-specified change ready to implement immediately",
                &["impl", "implement"],
            ),
            seed_row(
                "testing",
                "Testing",
                None,
                Some(Role::Tester),
                &[],
                "Writing or running tests, benchmarks, or verification for existing code",
                &["test"],
            ),
            seed_row(
                "review",
                "Review",
                None,
                Some(Role::Reviewer),
                &[IngestKind::Review],
                "Reviewing an existing PR, diff, or completed implementation",
                &["reviewing"],
            ),
            done,
        ])
    }

    /// Wrap `v`; an empty list gives the seed.
    pub fn new(v: Vec<Phase>) -> Phases {
        if v.is_empty() {
            Self::seed()
        } else {
            Phases(v)
        }
    }

    pub fn all(&self) -> &[Phase] {
        &self.0
    }

    /// The phases the board shows: every phase when `show_hidden`, else
    /// those not hidden.
    pub fn visible(&self, show_hidden: bool) -> Vec<&Phase> {
        self.0.iter().filter(|p| show_hidden || !p.hidden).collect()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn first(&self) -> &Phase {
        &self.0[0]
    }

    pub fn get(&self, key: &str) -> Option<&Phase> {
        self.0.iter().find(|p| p.key == key)
    }

    pub fn index(&self, key: &str) -> Option<usize> {
        self.0.iter().position(|p| p.key == key)
    }

    /// The phase named by `word`: its key, then its label, then an alias,
    /// ignoring case and surrounding spaces.
    pub fn find(&self, word: &str) -> Option<&Phase> {
        let w = word.trim().to_lowercase();
        if w.is_empty() {
            return None;
        }
        self.0
            .iter()
            .find(|p| p.key == w)
            .or_else(|| self.0.iter().find(|p| p.label.to_lowercase() == w))
            .or_else(|| {
                self.0
                    .iter()
                    .find(|p| p.aliases.iter().any(|a| a.to_lowercase() == w))
            })
    }

    /// The phase whose key or alias is `word` (labels do not count), ignoring
    /// case and surrounding spaces. For a word that may be ordinary text, such
    /// as the first word of a `/spawn` prompt.
    pub fn find_word(&self, word: &str) -> Option<&Phase> {
        let w = word.trim().to_lowercase();
        if w.is_empty() {
            return None;
        }
        self.0.iter().find(|p| p.key == w).or_else(|| {
            self.0
                .iter()
                .find(|p| p.aliases.iter().any(|a| a.to_lowercase() == w))
        })
    }

    /// The column a task stored in phase `key` shows in: `key` itself when
    /// the phase exists, else the phase features start in.
    pub fn column_of<'a>(&'a self, key: &'a str) -> &'a str {
        if self.get(key).is_some() {
            key
        } else {
            &self.for_kind(IngestKind::Feature).key
        }
    }

    /// The label of `key`, or `key` itself when no phase has it.
    pub fn label<'a>(&'a self, key: &'a str) -> &'a str {
        self.get(key).map(|p| p.label.as_str()).unwrap_or(key)
    }

    pub fn next(&self, key: &str) -> Option<&Phase> {
        self.index(key).and_then(|i| self.0.get(i + 1))
    }

    pub fn prev(&self, key: &str) -> Option<&Phase> {
        self.index(key)
            .and_then(|i| i.checked_sub(1))
            .map(|i| &self.0[i])
    }

    pub fn is_last(&self, key: &str) -> bool {
        self.0.last().is_some_and(|p| p.key == key)
    }

    /// The approvals a move from `from` to `to` needs. A move into a phase
    /// with its own approval needs only that one: a task that never entered
    /// the phases it skips (e.g. Investigate straight to Done) needs only the
    /// merge approval. A move into a phase without one needs the approvals
    /// of every phase after `from` up to `to`, in order, so skipping into
    /// Test still needs the plan approval. Backward moves and moves to an
    /// unknown phase need none.
    pub fn gates(&self, from: &str, to: &str) -> Vec<ApprovalPoint> {
        let f = self.index(from).map(|i| i as isize).unwrap_or(-1);
        let Some(t) = self.index(to) else {
            return Vec::new();
        };
        let t = t as isize;
        let mut out = Vec::new();
        if t <= f {
            return out;
        }
        if let Some(a) = self.0[t as usize].approval {
            return vec![a];
        }
        for p in &self.0[(f + 1) as usize..=t as usize] {
            if let Some(a) = p.approval {
                if !out.contains(&a) {
                    out.push(a);
                }
            }
        }
        out
    }

    /// Where work of `kind` starts.
    pub fn for_kind(&self, kind: IngestKind) -> &Phase {
        self.0
            .iter()
            .find(|p| p.intake.contains(&kind))
            .or_else(|| {
                self.0
                    .iter()
                    .find(|p| p.intake.contains(&IngestKind::Feature))
            })
            .unwrap_or_else(|| self.first())
    }

    /// The kind of a task started by naming only this phase.
    pub fn default_kind(&self, key: &str) -> IngestKind {
        self.get(key)
            .and_then(|p| p.intake.first().copied())
            .unwrap_or(IngestKind::Feature)
    }

    /// The kind of a prompt typed into this phase's column without a classifier.
    pub fn typed_kind(&self, key: &str) -> IngestKind {
        if self
            .get(key)
            .is_some_and(|p| p.intake.contains(&IngestKind::Qq))
        {
            IngestKind::Qq
        } else {
            self.default_kind(key)
        }
    }

    pub fn for_worker(&self, role: Role) -> Option<&Phase> {
        self.0.iter().find(|p| p.worker == Some(role))
    }

    /// The phase a role belongs to: a worker's first phase with
    /// `worker == Some(role)`; the orchestrator's is the phase the plan is
    /// written in. Used for the stop rule (cleanup.rs), agent order and
    /// document tabs.
    pub fn of_role(&self, role: Role) -> Option<&Phase> {
        match role {
            Role::Orchestrator => crate::docs::spec("plan").and_then(|d| self.get(d.written_in)),
            _ => self.for_worker(role),
        }
    }

    /// (key, hint) of every phase the classifier may pick, in order.
    pub fn classifier_choices(&self) -> Vec<(&str, &str)> {
        self.0
            .iter()
            .filter(|p| !p.hint.is_empty())
            .map(|p| (p.key.as_str(), p.hint.as_str()))
            .collect()
    }

    /// The orchestrator's phase diagram and table.
    pub fn flow_text(&self) -> String {
        let mut diagram = String::new();
        for (i, p) in self.0.iter().enumerate() {
            if i > 0 {
                diagram.push_str(match p.approval {
                    Some(ApprovalPoint::Plan) => " ──(a)──▶ ",
                    Some(ApprovalPoint::Merge) => " ──(b)──▶ ",
                    None => " ──▶ ",
                });
            }
            diagram.push_str(&p.label);
        }
        let mut out = String::from(
            "Phases, in order (`orchestra phase list`). Move with the key; labels can change.\n\n",
        );
        out.push_str(&format!("```text\n {diagram}\n```\n\n"));
        out.push_str("| Key | Label | To enter | Worker | Brief |\n|---|---|---|---|---|");
        for p in &self.0 {
            let enter = match p.approval {
                Some(ApprovalPoint::Plan) => "approval (a) plan",
                Some(ApprovalPoint::Merge) => "approval (b) merge",
                None => "—",
            };
            let worker = p.worker.map(Role::as_str).unwrap_or("—");
            let brief = p.worker.and_then(Role::brief_doc).unwrap_or("—");
            out.push_str(&format!(
                "\n| {} | {} | {enter} | {worker} | {brief} |",
                p.key, p.label
            ));
        }
        out
    }
}

// ---------------------------------------------------------------------------
// `orchestra phase` and `/phase`
// ---------------------------------------------------------------------------

fn check_key(key: &str) -> Result<(), String> {
    let ok = !key.is_empty()
        && key.chars().count() <= 24
        && key.starts_with(|c: char| c.is_ascii_lowercase())
        && key
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if ok {
        Ok(())
    } else {
        Err(format!(
            "phase key must be lowercase letters, digits and '-', starting with a letter (at most 24 characters): {key}"
        ))
    }
}

/// `word` must not name any phase other than `own_key`.
fn check_name(phases: &Phases, own_key: Option<&str>, word: &str) -> Result<(), String> {
    let w = word.trim().to_lowercase();
    if w.is_empty() {
        return Err("a phase name cannot be empty".into());
    }
    if w == ORCHESTRATE_KEY {
        return Err("\"orchestrate\" names the board's Orchestrate column".into());
    }
    for p in phases.all() {
        if Some(p.key.as_str()) == own_key {
            continue;
        }
        if p.key == w
            || p.label.to_lowercase() == w
            || p.aliases.iter().any(|a| a.to_lowercase() == w)
        {
            return Err(format!("\"{}\" already names phase {}", word.trim(), p.key));
        }
    }
    Ok(())
}

fn check_label(phases: &Phases, own_key: Option<&str>, label: &str) -> Result<(), String> {
    if label.chars().count() > 32 {
        return Err("phase label is longer than 32 characters".into());
    }
    check_name(phases, own_key, label)
}

pub const USAGE: &str = "\
usage: orchestra phase <command>

Edit the Kanban board's phases. <phase> is a key, label or alias.

  list                                     every phase in order with its attributes
  add <key> <label…> [--after <phase>]     add a phase (default: at the end)
      [--approval none|plan|merge] [--worker none|implementer|tester|reviewer]
      [--intake <kinds>] [--hint <text>]
  rename <phase> <label…>                  change the label; the key stays
  move <phase> --after <phase> | --before <phase> | --first
  set <phase> <attribute> <value…>         attribute: label, approval, worker,
                                           intake, hint, aliases, model, hidden
  delete <phase>                           refused while any task is in it

  <kinds> is a comma list of feature, bug, review, qq, or none.
  model takes a target such as claude:opus or pi:<provider>/<model>, or none.
  One project's own model for a phase: orchestra project model.
  hidden takes yes or no; a hidden phase is left off the board until shown.";

/// Positional words, and each `--flag` with the words after it up to the
/// next flag (joined by one space).
fn split_args(args: &[String]) -> (Vec<String>, HashMap<String, String>) {
    let mut words = Vec::new();
    let mut flags: HashMap<String, String> = HashMap::new();
    let mut cur: Option<(String, Vec<String>)> = None;
    for a in args {
        if a.starts_with("--") {
            if let Some((f, v)) = cur.take() {
                flags.insert(f, v.join(" "));
            }
            cur = Some((a.clone(), Vec::new()));
        } else if let Some((_, v)) = cur.as_mut() {
            v.push(a.clone());
        } else {
            words.push(a.clone());
        }
    }
    if let Some((f, v)) = cur {
        flags.insert(f, v.join(" "));
    }
    (words, flags)
}

/// Refuse any flag not in `allowed`.
fn only_flags(flags: &HashMap<String, String>, allowed: &[&str]) -> Result<(), String> {
    let mut bad: Vec<&String> = flags
        .keys()
        .filter(|f| !allowed.contains(&f.as_str()))
        .collect();
    bad.sort();
    match bad.first() {
        Some(f) => Err(format!("unknown option: {f}\n\n{USAGE}")),
        None => Ok(()),
    }
}

pub(crate) fn resolve<'a>(phases: &'a Phases, word: &str) -> Result<&'a Phase, String> {
    phases
        .find(word)
        .ok_or_else(|| format!("unknown phase: {word}"))
}

fn parse_approval(v: &str) -> Result<Option<ApprovalPoint>, String> {
    if v.trim().eq_ignore_ascii_case("none") {
        return Ok(None);
    }
    ApprovalPoint::parse(v)
        .map(Some)
        .ok_or_else(|| format!("unknown approval: {v}; use none, plan or merge"))
}

/// Parse a worker role and check no other phase has it.
fn parse_worker(phases: &Phases, own_key: Option<&str>, v: &str) -> Result<Option<Role>, String> {
    if v.trim().eq_ignore_ascii_case("none") {
        return Ok(None);
    }
    let role = Role::parse(v)
        .ok_or_else(|| format!("unknown worker: {v}; use none, implementer, tester or reviewer"))?;
    if role == Role::Orchestrator {
        return Err("the orchestrator is not a phase worker".into());
    }
    if let Some(p) = phases.for_worker(role) {
        if Some(p.key.as_str()) != own_key {
            return Err(format!(
                "{} already works in phase {}",
                role.as_str(),
                p.key
            ));
        }
    }
    Ok(Some(role))
}

fn parse_intake(v: &str) -> Result<Vec<IngestKind>, String> {
    if v.trim().eq_ignore_ascii_case("none") {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for w in v.split(',').map(str::trim).filter(|w| !w.is_empty()) {
        let k = IngestKind::parse(w)
            .ok_or_else(|| format!("unknown kind: {w}; use feature, bug, review or qq"))?;
        if !out.contains(&k) {
            out.push(k);
        }
    }
    Ok(out)
}

fn parse_model(v: &str) -> Result<Option<Target>, String> {
    if v.trim().eq_ignore_ascii_case("none") {
        return Ok(None);
    }
    Target::parse(v).map(Some).ok_or_else(|| {
        format!("unknown model {v}; use forms like claude:opus or pi:<provider>/<model>")
    })
}

fn dash(s: &str) -> &str {
    if s.is_empty() {
        "-"
    } else {
        s
    }
}

/// A project's own models as `<key> <spec>, …`, in the order of the phases.
pub(crate) fn own_models(phases: &Phases, models: &BTreeMap<String, Target>) -> String {
    phases
        .all()
        .iter()
        .filter_map(|p| Some(format!("{} {}", p.key, target_spec(models.get(&p.key)?))))
        .collect::<Vec<_>>()
        .join(", ")
}

fn list_text(db: &Db, phases: &Phases) -> String {
    let counts = db.phase_task_counts();
    let mut out = format!(
        "{:<3}{:<16}{:<18}{:<10}{:<13}{:<15}{:<12}{:<7}{:<8}{:<24}{}\n",
        "#",
        "key",
        "label",
        "to enter",
        "worker",
        "intake",
        "classifier",
        "tasks",
        "hidden",
        "model",
        "aliases"
    );
    for (i, p) in phases.all().iter().enumerate() {
        let intake = p
            .intake
            .iter()
            .map(|k| k.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let model = p.model.as_ref().map(target_spec).unwrap_or_default();
        let line = format!(
            "{:<3}{:<16}{:<18}{:<10}{:<13}{:<15}{:<12}{:<7}{:<8}{:<24}{}",
            i + 1,
            p.key,
            p.label,
            p.approval.map(ApprovalPoint::as_str).unwrap_or("-"),
            p.worker.map(Role::as_str).unwrap_or("-"),
            dash(&intake),
            if p.hint.is_empty() { "-" } else { "yes" },
            counts.get(&p.key).copied().unwrap_or(0),
            if p.hidden { "yes" } else { "-" },
            dash(&model),
            dash(&p.aliases.join(",")),
        );
        out.push_str(line.trim_end());
        out.push('\n');
    }
    let models = db.project_models();
    let mut projects: Vec<&String> = models.keys().collect();
    projects.sort();
    for name in projects {
        out.push_str(&format!(
            "Own models of {name} (orchestra project model): {}\n",
            own_models(phases, &models[name])
        ));
    }
    out
}

/// Run one `orchestra phase` subcommand; returns the text to print.
pub fn exec(db: &Db, args: &[String]) -> Result<String, String> {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        return Err(USAGE.into());
    }
    let phases = db.phases();
    let (words, flags) = split_args(args);
    let w: Vec<&str> = words.iter().map(String::as_str).collect();
    let db_err = |e: rusqlite::Error| format!("phase DB write failed: {e}");
    match w.as_slice() {
        [] | ["list"] => {
            only_flags(&flags, &[])?;
            Ok(list_text(db, &phases))
        }
        ["add", key, label @ ..] => {
            if label.is_empty() {
                return Err("add needs a key and a label".into());
            }
            only_flags(
                &flags,
                &["--after", "--approval", "--worker", "--intake", "--hint"],
            )?;
            let key = key.trim().to_string();
            check_key(&key)?;
            check_name(&phases, None, &key)?;
            let label = label.join(" ");
            check_label(&phases, None, &label)?;
            let index = match flags.get("--after") {
                Some(a) => {
                    let after = resolve(&phases, a)?;
                    phases.index(&after.key).unwrap_or(phases.len() - 1) + 1
                }
                None => phases.len(),
            };
            let p = Phase {
                key: key.clone(),
                label: label.clone(),
                approval: flags
                    .get("--approval")
                    .map(|v| parse_approval(v))
                    .transpose()?
                    .flatten(),
                worker: flags
                    .get("--worker")
                    .map(|v| parse_worker(&phases, None, v))
                    .transpose()?
                    .flatten(),
                intake: flags
                    .get("--intake")
                    .map(|v| parse_intake(v))
                    .transpose()?
                    .unwrap_or_default(),
                hint: flags
                    .get("--hint")
                    .cloned()
                    .filter(|h| h != "none")
                    .unwrap_or_default(),
                aliases: Vec::new(),
                model: None,
                hidden: false,
            };
            db.insert_phase(&p, index).map_err(db_err)?;
            Ok(format!(
                "Added phase {key} ({label}) at position {}.\n",
                index + 1
            ))
        }
        ["add"] => Err("add needs a key and a label".into()),
        ["rename", phase, label @ ..] if !label.is_empty() => {
            only_flags(&flags, &[])?;
            let mut p = resolve(&phases, phase)?.clone();
            let new = label.join(" ");
            check_label(&phases, Some(&p.key), &new)?;
            let old = std::mem::replace(&mut p.label, new.clone());
            db.update_phase(&p).map_err(db_err)?;
            Ok(format!("Renamed {} from {old} to {new}.\n", p.key))
        }
        ["rename", ..] => Err("rename needs a phase and a new label".into()),
        ["move", phase] => {
            only_flags(&flags, &["--after", "--before", "--first"])?;
            if flags.len() > 1 {
                return Err("move takes one of --first, --after, --before".into());
            }
            let p = resolve(&phases, phase)?;
            let mut keys: Vec<String> = phases
                .all()
                .iter()
                .map(|q| q.key.clone())
                .filter(|k| *k != p.key)
                .collect();
            let other = |flag: &str| -> Result<usize, String> {
                let o = resolve(&phases, &flags[flag])?;
                if o.key == p.key {
                    return Err("a phase cannot move relative to itself".into());
                }
                Ok(keys.iter().position(|k| *k == o.key).unwrap_or(0))
            };
            let at = if flags.contains_key("--first") {
                0
            } else if flags.contains_key("--after") {
                other("--after")? + 1
            } else if flags.contains_key("--before") {
                other("--before")?
            } else {
                return Err("move needs --after <phase>, --before <phase> or --first".into());
            };
            keys.insert(at, p.key.clone());
            db.save_phase_order(&keys).map_err(db_err)?;
            Ok(format!("Moved {}. Order: {}\n", p.key, keys.join(", ")))
        }
        ["move", ..] => {
            Err("move needs a phase and --after <phase>, --before <phase> or --first".into())
        }
        ["set", phase, attr, value @ ..] if !value.is_empty() => {
            only_flags(&flags, &[])?;
            let mut p = resolve(&phases, phase)?.clone();
            let own = p.key.clone();
            let v = value.join(" ");
            match attr.to_ascii_lowercase().as_str() {
                "label" => {
                    check_label(&phases, Some(&own), &v)?;
                    p.label = v.clone();
                }
                "approval" => p.approval = parse_approval(&v)?,
                "worker" => p.worker = parse_worker(&phases, Some(&own), &v)?,
                "intake" => p.intake = parse_intake(&v)?,
                "hint" => p.hint = if v.trim().eq_ignore_ascii_case("none") { String::new() } else { v.clone() },
                "aliases" => {
                    let mut aliases = Vec::new();
                    if !v.trim().eq_ignore_ascii_case("none") {
                        for a in v.split(',').map(|a| a.trim().to_lowercase()).filter(|a| !a.is_empty()) {
                            check_name(&phases, Some(&own), &a)?;
                            if !aliases.contains(&a) {
                                aliases.push(a);
                            }
                        }
                    }
                    p.aliases = aliases;
                }
                "model" => p.model = parse_model(&v)?,
                "hidden" => {
                    p.hidden = match v.trim().to_ascii_lowercase().as_str() {
                        "yes" | "true" | "on" => true,
                        "no" | "false" | "off" => false,
                        _ => return Err("hidden takes yes or no".into()),
                    }
                }
                other => {
                    return Err(format!(
                        "unknown attribute: {other}; use label, approval, worker, intake, hint, aliases, model or hidden"
                    ))
                }
            }
            db.update_phase(&p).map_err(db_err)?;
            Ok(format!(
                "Set {} of {own} to {v}.\n",
                attr.to_ascii_lowercase()
            ))
        }
        ["set", ..] => Err("set needs a phase, an attribute and a value".into()),
        ["delete", phase] => {
            only_flags(&flags, &[])?;
            let p = resolve(&phases, phase)?;
            db.delete_phase(&p.key)?;
            Ok(format!("Deleted phase {}.\n", p.key))
        }
        ["delete", ..] => Err("delete needs one phase".into()),
        _ => Err(format!("unknown command: {}\n\n{USAGE}", words.join(" "))),
    }
}

/// `orchestra phase …`
pub fn run_cli(args: &[String]) -> Result<(), String> {
    let db = Db::open_default()?;
    let out = exec(&db, args)?;
    print!("{out}");
    if !out.ends_with('\n') {
        println!();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Backend;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    fn keys(p: &Phases) -> Vec<&str> {
        p.all().iter().map(|p| p.key.as_str()).collect()
    }

    #[test]
    fn seed_shape() {
        let s = Phases::seed();
        assert_eq!(
            keys(&s),
            vec![
                "investigate",
                "plan",
                "implementation",
                "testing",
                "review",
                "done"
            ]
        );
        let labels: Vec<&str> = s.all().iter().map(|p| p.label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "Investigate",
                "Plan",
                "Implementation",
                "Testing",
                "Review",
                "Done"
            ]
        );
        let approvals: Vec<Option<ApprovalPoint>> = s.all().iter().map(|p| p.approval).collect();
        assert_eq!(
            approvals,
            vec![
                None,
                None,
                Some(ApprovalPoint::Plan),
                None,
                None,
                Some(ApprovalPoint::Merge)
            ]
        );
        let workers: Vec<Option<Role>> = s.all().iter().map(|p| p.worker).collect();
        assert_eq!(
            workers,
            vec![
                None,
                None,
                Some(Role::Implementer),
                Some(Role::Tester),
                Some(Role::Reviewer),
                None
            ]
        );
        assert_eq!(
            s.get("investigate").unwrap().intake,
            vec![IngestKind::Bug, IngestKind::Qq]
        );
        assert_eq!(s.get("plan").unwrap().intake, vec![IngestKind::Feature]);
        assert_eq!(s.get("review").unwrap().intake, vec![IngestKind::Review]);
        assert!(s.get("implementation").unwrap().intake.is_empty());
        assert_eq!(s.get("done").unwrap().aliases, vec!["finished", "merged"]);
        assert!(s.all().iter().all(|p| p.model.is_none()));
        let hidden: Vec<&str> = s
            .all()
            .iter()
            .filter(|p| p.hidden)
            .map(|p| p.key.as_str())
            .collect();
        assert_eq!(hidden, vec!["done"]);
        assert_eq!(s.first().key, "investigate");
        assert_eq!(Phases::new(Vec::new()), s);
        assert!(s.is_last("done") && !s.is_last("review"));
        assert_eq!(s.label("testing"), "Testing");
        assert_eq!(s.label("bogus"), "bogus");
    }

    #[test]
    fn find_by_key_label_alias_and_case() {
        let s = Phases::seed();
        assert_eq!(s.find("impl").unwrap().key, "implementation");
        assert_eq!(s.find("Planning").unwrap().key, "plan");
        assert_eq!(s.find("merged").unwrap().key, "done");
        assert_eq!(s.find(" TESTING ").unwrap().key, "testing");
        assert_eq!(s.find("Investigate").unwrap().key, "investigate");
        assert!(s.find("bogus").is_none());
        assert!(s.find("").is_none());
    }

    #[test]
    fn find_word_skips_labels() {
        let mut s = Phases::seed();
        s.0[2].label = "Build".into();
        assert!(s.find_word("build").is_none());
        assert_eq!(s.find("build").unwrap().key, "implementation");
        assert_eq!(s.find_word("impl").unwrap().key, "implementation");
        assert_eq!(s.find_word(" Review ").unwrap().key, "review");
        assert!(s.find_word("").is_none());
    }

    #[test]
    fn unknown_phase_shows_in_feature_column() {
        let s = Phases::seed();
        assert_eq!(s.column_of("testing"), "testing");
        assert_eq!(s.column_of("bogus"), "plan");
    }

    #[test]
    fn next_and_prev() {
        let s = Phases::seed();
        assert!(s.prev("investigate").is_none());
        assert_eq!(s.next("investigate").unwrap().key, "plan");
        assert_eq!(s.next("plan").unwrap().key, "implementation");
        assert_eq!(s.prev("plan").unwrap().key, "investigate");
        assert_eq!(s.next("review").unwrap().key, "done");
        assert_eq!(s.prev("review").unwrap().key, "testing");
        assert!(s.next("done").is_none());
        assert!(s.next("bogus").is_none() && s.prev("bogus").is_none());
    }

    #[test]
    fn gate_boundaries() {
        use ApprovalPoint::{Merge, Plan};
        let s = Phases::seed();
        assert_eq!(s.gates("plan", "implementation"), vec![Plan]);
        assert_eq!(s.gates("investigate", "review"), vec![Plan]);
        assert_eq!(s.gates("plan", "testing"), vec![Plan]);
        assert!(s.gates("implementation", "testing").is_empty());
        assert!(s.gates("review", "plan").is_empty());
        assert!(s.gates("investigate", "plan").is_empty());
        assert_eq!(s.gates("review", "done"), vec![Merge]);
        assert_eq!(s.gates("plan", "done"), vec![Merge]);
        assert_eq!(s.gates("investigate", "done"), vec![Merge]);
        assert!(s.gates("done", "review").is_empty());
        assert_eq!(s.gates("bogus", "implementation"), vec![Plan]);
        assert!(s.gates("plan", "bogus").is_empty());
    }

    #[test]
    fn gates_follow_an_added_phase() {
        let db = Db::open_in_memory().unwrap();
        exec(
            &db,
            &args(&[
                "add",
                "qa",
                "QA",
                "--after",
                "testing",
                "--approval",
                "plan",
            ]),
        )
        .unwrap();
        let s = db.phases();
        assert_eq!(s.gates("testing", "qa"), vec![ApprovalPoint::Plan]);
        assert_eq!(s.gates("plan", "review"), vec![ApprovalPoint::Plan]);
    }

    #[test]
    fn routing_by_kind() {
        let s = Phases::seed();
        assert_eq!(s.for_kind(IngestKind::Feature).key, "plan");
        assert_eq!(s.for_kind(IngestKind::Bug).key, "investigate");
        assert_eq!(s.for_kind(IngestKind::Qq).key, "investigate");
        assert_eq!(s.for_kind(IngestKind::Review).key, "review");
        assert_eq!(s.default_kind("investigate"), IngestKind::Bug);
        assert_eq!(s.default_kind("review"), IngestKind::Review);
        for k in ["plan", "implementation", "testing", "done", "bogus"] {
            assert_eq!(s.default_kind(k), IngestKind::Feature, "{k}");
        }
        assert_eq!(s.typed_kind("investigate"), IngestKind::Qq);
        assert_eq!(s.typed_kind("review"), IngestKind::Review);
        for k in ["plan", "implementation", "testing", "done"] {
            assert_eq!(s.typed_kind(k), IngestKind::Feature, "{k}");
        }
    }

    #[test]
    fn workers() {
        let s = Phases::seed();
        assert_eq!(
            s.for_worker(Role::Implementer).unwrap().key,
            "implementation"
        );
        assert_eq!(s.for_worker(Role::Tester).unwrap().key, "testing");
        assert_eq!(s.for_worker(Role::Reviewer).unwrap().key, "review");
        assert!(s.for_worker(Role::Orchestrator).is_none());
    }

    #[test]
    fn of_role_uses_worker_attribute() {
        let s = Phases::seed();
        assert_eq!(s.of_role(Role::Orchestrator).unwrap().key, "plan");
        assert_eq!(s.of_role(Role::Tester).unwrap().key, "testing");
        let mut v = s.all().to_vec();
        v.iter_mut().find(|p| p.key == "testing").unwrap().worker = None;
        v.iter_mut().find(|p| p.key == "review").unwrap().worker = Some(Role::Tester);
        let moved = Phases::new(v);
        assert_eq!(moved.of_role(Role::Tester).unwrap().key, "review");
        assert!(moved.of_role(Role::Reviewer).is_none());
    }

    #[test]
    fn classifier_choices_are_hinted_phases() {
        let s = Phases::seed();
        let k: Vec<&str> = s.classifier_choices().iter().map(|c| c.0).collect();
        assert_eq!(k, vec!["plan", "implementation", "testing", "review"]);
    }

    #[test]
    fn flow_text_seed() {
        let want =
            "Phases, in order (`orchestra phase list`). Move with the key; labels can change.

```text
 Investigate ──▶ Plan ──(a)──▶ Implementation ──▶ Testing ──▶ Review ──(b)──▶ Done
```

| Key | Label | To enter | Worker | Brief |
|---|---|---|---|---|
| investigate | Investigate | — | — | — |
| plan | Plan | — | — | — |
| implementation | Implementation | approval (a) plan | implementer | impl-plan |
| testing | Testing | — | tester | test-plan |
| review | Review | — | reviewer | review |
| done | Done | approval (b) merge | — | — |";
        assert_eq!(Phases::seed().flow_text(), want);
    }

    #[test]
    fn exec_list() {
        let db = Db::open_in_memory().unwrap();
        let out = exec(&db, &[]).unwrap();
        assert_eq!(out, exec(&db, &args(&["list"])).unwrap());
        assert_eq!(out.lines().count(), 7);
        let impl_line = out.lines().find(|l| l.contains("implementation")).unwrap();
        assert!(
            impl_line.contains("Implementation")
                && impl_line.contains(" plan ")
                && impl_line.contains("implementer"),
            "{impl_line}"
        );
        assert!(out.lines().next().unwrap().starts_with("#"));
        assert!(out.lines().next().unwrap().contains("hidden"));
        let col = out.lines().next().unwrap().find("hidden").unwrap();
        let done_line = out.lines().find(|l| l.contains("Done")).unwrap();
        assert_eq!(&done_line[col..col + 3], "yes", "{done_line}");
        assert_eq!(&impl_line[col..col + 1], "-", "{impl_line}");
        db.ensure_project("web").unwrap();
        for (phase, spec) in [("review", "codex"), ("plan", "claude:opus")] {
            db.set_project_model("web", phase, Target::parse(spec).as_ref())
                .unwrap();
        }
        let out = exec(&db, &[]).unwrap();
        assert_eq!(out.lines().count(), 8);
        assert_eq!(
            out.lines().last().unwrap(),
            "Own models of web (orchestra project model): plan claude:opus, review codex"
        );
    }

    #[test]
    fn set_hidden_and_visible() {
        let db = Db::open_in_memory().unwrap();
        assert_eq!(db.phases().visible(false).len(), 5);
        assert_eq!(db.phases().visible(true).len(), 6);
        assert_eq!(
            exec(&db, &args(&["set", "done", "hidden", "no"])).unwrap(),
            "Set hidden of done to no.\n"
        );
        assert_eq!(db.phases().visible(false).len(), 6);
        exec(&db, &args(&["set", "done", "hidden", "yes"])).unwrap();
        assert_eq!(db.phases().visible(false).len(), 5);
        assert!(exec(&db, &args(&["set", "done", "hidden", "maybe"]))
            .unwrap_err()
            .contains("hidden takes yes or no"));
    }

    #[test]
    fn orchestrate_is_reserved() {
        let db = Db::open_in_memory().unwrap();
        for a in [
            &["add", "orchestrate", "X"][..],
            &["add", "qa", "Orchestrate"],
            &["rename", "plan", "orchestrate"],
            &["set", "plan", "aliases", "orchestrate"],
            &["set", "plan", "label", "Orchestrate"],
        ] {
            let e = exec(&db, &args(a)).unwrap_err();
            assert!(
                e.contains("names the board's Orchestrate column"),
                "{a:?}: {e}"
            );
        }
    }

    #[test]
    fn exec_add_rename_move_set_delete() {
        let db = Db::open_in_memory().unwrap();
        let ok = |a: &[&str]| exec(&db, &args(a)).unwrap();
        assert_eq!(
            ok(&["add", "qa", "QA", "--after", "testing"]),
            "Added phase qa (QA) at position 5.\n"
        );
        assert_eq!(
            keys(&db.phases()),
            vec![
                "investigate",
                "plan",
                "implementation",
                "testing",
                "qa",
                "review",
                "done"
            ]
        );
        assert_eq!(
            ok(&[
                "add", "ship", "Ship", "It", "--intake", "bug,qq", "--hint", "Ready", "to", "ship"
            ]),
            "Added phase ship (Ship It) at position 8.\n"
        );
        let ship = db.phases().get("ship").unwrap().clone();
        assert_eq!(ship.intake, vec![IngestKind::Bug, IngestKind::Qq]);
        assert_eq!(ship.hint, "Ready to ship");

        assert_eq!(
            ok(&["rename", "implementation", "Build"]),
            "Renamed implementation from Implementation to Build.\n"
        );
        assert_eq!(db.phases().find("build").unwrap().key, "implementation");

        assert_eq!(
            ok(&["move", "qa", "--before", "testing"]),
            "Moved qa. Order: investigate, plan, implementation, qa, testing, review, done, ship\n"
        );
        assert_eq!(
            ok(&["move", "ship", "--first"]),
            "Moved ship. Order: ship, investigate, plan, implementation, qa, testing, review, done\n"
        );
        assert_eq!(
            ok(&["move", "ship", "--after", "done"]),
            "Moved ship. Order: investigate, plan, implementation, qa, testing, review, done, ship\n"
        );

        assert_eq!(
            ok(&["set", "qa", "approval", "merge"]),
            "Set approval of qa to merge.\n"
        );
        let p = db.phases();
        assert_eq!(p.get("qa").unwrap().approval, Some(ApprovalPoint::Merge));
        assert_eq!(
            ok(&["set", "qa", "intake", "review"]),
            "Set intake of qa to review.\n"
        );
        assert_eq!(
            ok(&["set", "qa", "hint", "Quality", "checks"]),
            "Set hint of qa to Quality checks.\n"
        );
        assert_eq!(
            ok(&["set", "qa", "aliases", "Quality,check"]),
            "Set aliases of qa to Quality,check.\n"
        );
        assert_eq!(
            ok(&["set", "qa", "model", "claude:opus"]),
            "Set model of qa to claude:opus.\n"
        );
        assert_eq!(
            ok(&["set", "qa", "label", "Quality", "Assurance"]),
            "Set label of qa to Quality Assurance.\n"
        );
        let qa = db.phases().get("qa").unwrap().clone();
        assert_eq!(qa.intake, vec![IngestKind::Review]);
        assert_eq!(qa.hint, "Quality checks");
        assert_eq!(qa.aliases, vec!["quality", "check"]);
        assert_eq!(
            qa.model,
            Some(Target {
                backend: Backend::Claude,
                model: Some("opus".into())
            })
        );
        assert_eq!(qa.label, "Quality Assurance");
        ok(&["set", "qa", "hint", "none"]);
        ok(&["set", "qa", "model", "none"]);
        ok(&["set", "qa", "aliases", "none"]);
        ok(&["set", "qa", "intake", "none"]);
        ok(&["set", "qa", "approval", "none"]);
        let qa = db.phases().get("qa").unwrap().clone();
        assert!(
            qa.hint.is_empty()
                && qa.model.is_none()
                && qa.aliases.is_empty()
                && qa.intake.is_empty()
                && qa.approval.is_none()
        );

        assert_eq!(ok(&["delete", "Quality Assurance"]), "Deleted phase qa.\n");
        assert!(db.phases().get("qa").is_none());
    }

    #[test]
    fn exec_set_worker() {
        let db = Db::open_in_memory().unwrap();
        exec(&db, &args(&["add", "qa", "QA"])).unwrap();
        assert!(exec(&db, &args(&["set", "qa", "worker", "tester"]))
            .unwrap_err()
            .contains("tester already works in phase testing"));
        exec(&db, &args(&["set", "testing", "worker", "none"])).unwrap();
        assert_eq!(
            exec(&db, &args(&["set", "qa", "worker", "tester"])).unwrap(),
            "Set worker of qa to tester.\n"
        );
        assert_eq!(db.phases().for_worker(Role::Tester).unwrap().key, "qa");
        // Setting a phase's own worker again is fine.
        exec(&db, &args(&["set", "qa", "worker", "tester"])).unwrap();
    }

    #[test]
    fn exec_refusals() {
        let db = Db::open_in_memory().unwrap();
        let err = |a: &[&str]| exec(&db, &args(a)).unwrap_err();
        assert!(err(&["add", "Bad", "X"]).contains("phase key must be lowercase"));
        assert!(err(&["add", "1x", "X"]).contains("phase key must be lowercase"));
        assert!(err(&["add", &"a".repeat(25), "X"]).contains("at most 24"));
        assert!(err(&["add", "plan", "Other"]).contains("\"plan\" already names phase plan"));
        assert!(err(&["add", "impl", "Other"]).contains("already names phase implementation"));
        assert!(err(&["add", "qa", "Testing"]).contains("\"Testing\" already names phase testing"));
        assert!(err(&["add", "qa", &"x".repeat(33)]).contains("longer than 32"));
        assert!(err(&["add", "qa", "QA", "--after", "bogus"]).contains("unknown phase: bogus"));
        assert!(err(&["add", "qa", "QA", "--worker", "tester"])
            .contains("tester already works in phase testing"));
        assert!(err(&["add", "qa", "QA", "--worker", "orchestrator"])
            .contains("the orchestrator is not a phase worker"));
        assert!(err(&["add", "qa", "QA", "--approval", "maybe"]).contains("unknown approval"));
        assert!(
            err(&["add", "qa", "QA", "--intake", "feature,lint"]).contains("unknown kind: lint")
        );
        assert!(err(&["add", "qa"]).contains("needs a key and a label"));
        assert!(err(&["rename", "bogus", "X"]).contains("unknown phase: bogus"));
        assert!(err(&["rename", "plan", "Review"]).contains("already names phase review"));
        assert!(
            err(&["set", "plan", "aliases", "impl"]).contains("already names phase implementation")
        );
        assert!(err(&["set", "plan", "model", "gpt:x"]).contains("unknown model gpt:x"));
        assert!(err(&["set", "plan", "colour", "red"]).contains("unknown attribute"));
        assert!(err(&["set", "plan", "worker", "orchestrator"])
            .contains("the orchestrator is not a phase worker"));
        assert!(err(&["move", "plan", "--after", "planning"])
            .contains("a phase cannot move relative to itself"));
        assert!(err(&["move", "plan"]).contains("needs --after"));
        assert!(err(&["move", "plan", "--first", "--after", "review"])
            .contains("move takes one of --first, --after, --before"));
        assert!(err(&["move", "plan", "--afer", "review"]).contains("unknown option: --afer"));
        assert!(err(&["set", "plan", "hint", "Ready", "--now"]).contains("unknown option: --now"));
        assert!(err(&["rename", "plan", "X", "--y"]).contains("unknown option: --y"));
        assert!(err(&["delete", "plan", "--force"]).contains("unknown option: --force"));
        assert!(err(&["list", "--all"]).contains("unknown option: --all"));
        assert!(err(&["add", "qa", "QA", "--aftr", "plan"]).contains("unknown option: --aftr"));
        assert!(err(&["frobnicate"]).contains("unknown command"));
        assert!(err(&["--help"]).starts_with("usage: orchestra phase"));
        // Renaming to its own alias is allowed.
        exec(&db, &args(&["rename", "plan", "Planning"])).unwrap();

        let mut db2 = Db::open_in_memory().unwrap();
        db2.create_task("o1", "default", IngestKind::Feature, "plan", None)
            .unwrap();
        let e = exec(&db2, &args(&["delete", "plan"])).unwrap_err();
        assert!(
            e.contains("phase plan has 1 task(s); move them to another phase first"),
            "{e}"
        );
        for k in ["investigate", "implementation", "testing", "review", "done"] {
            exec(&db2, &args(&["delete", k])).unwrap();
        }
        db2.delete_task(&db2.load_tasks().into_keys().next().unwrap())
            .unwrap();
        assert!(exec(&db2, &args(&["delete", "plan"]))
            .unwrap_err()
            .contains("cannot delete the last phase"));
    }
}
