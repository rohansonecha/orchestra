// merge.rs — `orchestra task merge`: merges the PR of a task on autopilot.
// Claude Code orchestrators are started with an allow rule for this command
// (`CLAUDE_SETTINGS`), so auto mode does not judge it: every check that keeps
// a wrong merge out must be made in this file.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::Deserialize;

use crate::db::{Acceptance, Db, Mode, TaskRecord};
use crate::docs::{self, DocSpec};
use crate::install_wait::{self, MergedPr};
use crate::paths;
use crate::phases::Phases;
use crate::repo;
use crate::session;
use crate::spawn;
use crate::task::{self, ApprovalPoint, Caller, Role};

/// Passed with --settings to a task orchestrator on Claude Code.
pub const CLAUDE_SETTINGS: &str = r#"{"permissions":{"allow":["Bash(orchestra task merge *)"]}}"#;

/// Only the task's orchestrator, and only while the task is on autopilot.
/// A recorded approval does not help a task in the loop: agents record those.
fn may_merge(caller: &Caller, mode: Mode) -> Result<(), String> {
    if *caller != Caller::Member(Role::Orchestrator) {
        return Err("only the task's own orchestrator runs orchestra task merge".into());
    }
    if mode != Mode::Autopilot {
        return Err("this task is in the loop: ask Rohan at approval point (b); after he approves, merge with gh pr merge".into());
    }
    Ok(())
}

/// A small fix made straight from Investigate: it has no plan, test or review.
fn is_small_fix(dir: &Path, phases: &Phases, phase: &str) -> bool {
    phase == phases.first().key && !dir.join("plan.md").exists()
}

/// What `Unsettled::name` says for a case or issue without one.
pub(crate) const NO_ID: &str = "an issue without an id";
pub(crate) const NO_HEADING: &str = "an issue without a heading";
const NO_NAME: &str = "a case without a name";

/// A test case that did not pass, or a review issue that is not settled.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Unsettled {
    pub is_issue: bool,
    /// The case's text or the issue's id.
    pub name: String,
    /// The case's number in a "#" or "Id" column; empty without one.
    pub number: String,
    /// The case's Result; empty for an issue.
    pub detail: String,
    /// Its row has more cells than the header, so a bar in a cell is not
    /// escaped. False for an issue.
    pub extra_cells: bool,
    /// Its status is exactly "accepted", in any case, and `new` lets it count.
    pub accepted: bool,
}

impl Unsettled {
    /// `item`, accepted only if a record can tell it from every other: it is
    /// named, and its row was read whole.
    fn new(item: Self) -> Self {
        Self {
            accepted: item.accepted && item.is_named() && !item.extra_cells,
            ..item
        }
    }

    /// Whether the document names it. An issue's id has a digit, such as R1;
    /// without one, its name is only the first word of a heading.
    pub(crate) fn is_named(&self) -> bool {
        if self.is_issue {
            self.name.contains(|c: char| c.is_ascii_digit())
        } else {
            self.name != NO_NAME
        }
    }
}

/// Refuse a `name` that more than one of `items` has: a record of one would
/// cover them all.
pub(crate) fn check_unique(file: &str, items: &[Unsettled], name: &str) -> Result<(), String> {
    let same = |i: &&Unsettled| i.name.eq_ignore_ascii_case(name);
    match items.iter().filter(same).count() {
        0 | 1 => Ok(()),
        n => Err(format!(
            "{file} has {n} named \"{name}\"; give them different names"
        )),
    }
}

/// What did not pass in the text of the document `doc`, a `DocSpec::key`.
pub(crate) fn unsettled(doc: &str, text: &str) -> Result<Vec<Unsettled>, String> {
    match doc {
        "test-plan" => cases_not_passed(text),
        "review" => open_issues(text),
        _ => Err(format!(
            "nothing to accept in {doc}; use test-plan or review"
        )),
    }
}

/// Refuse `items` of the document `doc` unless Rohan accepted each one.
/// Returns a line for each accepted one, for the merge output.
fn only_accepted(
    doc: &DocSpec,
    items: &[Unsettled],
    accepted: &[Acceptance],
) -> Result<Vec<String>, String> {
    let (file, key) = (doc.file, doc.key);
    let open: Vec<&str> = items
        .iter()
        .filter(|i| !i.accepted)
        .map(|i| i.name.as_str())
        .collect();
    if !open.is_empty() {
        let what = if key == "review" {
            "issues that are not settled"
        } else {
            "cases that did not pass"
        };
        return Err(format!("{file} has {what}: {}", open.join(", ")));
    }
    for i in items {
        check_unique(file, items, &i.name)?;
    }
    let mut lines = Vec::new();
    let mut unrecorded = Vec::new();
    for i in items {
        let record = accepted
            .iter()
            .rev()
            .find(|a| a.doc == key && a.item == i.name && a.detail == i.detail);
        match record {
            Some(a) => lines.push(format!(
                "{file}: {}: {} ({})",
                i.name,
                a.said,
                task::local_time(a.created_at)
            )),
            None => unrecorded.push(i.name.as_str()),
        }
    }
    if !unrecorded.is_empty() {
        return Err(format!(
            "{file} marks as accepted what Rohan has not accepted as it is now: {}. Ask him, then run: orchestra task accept {key} \"<case or issue id>\" --said \"<his words>\"",
            unrecorded.join(", ")
        ));
    }
    Ok(lines)
}

/// Whether the documents in `dir`, the task's document folder, say that
/// testing and review are finished. `accepted`: what Rohan accepted in the
/// task. Returns a line for each failed case and open issue it lets pass.
fn docs_ready(
    dir: &Path,
    phases: &Phases,
    phase: &str,
    accepted: &[Acceptance],
) -> Result<Vec<String>, String> {
    if is_small_fix(dir, phases, phase) {
        return Ok(Vec::new());
    }
    if phases.next(phase).and_then(|p| p.approval) != Some(ApprovalPoint::Merge) {
        return Err(format!(
            "the task is in {}; it merges from the phase before the merge approval",
            phases.label(phase)
        ));
    }
    if !docs::read_status(&dir.join("test-plan.md")).is_some_and(|s| s.state == "done") {
        return Err("test-plan.md is not done".into());
    }
    let text = std::fs::read_to_string(dir.join("test-plan.md"))
        .map_err(|e| format!("test-plan.md: {e}"))?;
    let mut lines = only_accepted(
        Role::Tester.doc(),
        &unsettled("test-plan", &text)?,
        accepted,
    )?;
    let review = dir.join("review.md");
    let status = docs::read_status(&review)
        .filter(|s| s.state == "ready" || s.state == "done")
        .ok_or("review.md is not finished")?;
    if status.waiting_for == "reviewer" || status.waiting_for == "implementer" {
        return Err(format!(
            "review.md still waits for the {}",
            status.waiting_for
        ));
    }
    let text = std::fs::read_to_string(&review).map_err(|e| format!("review.md: {e}"))?;
    lines.extend(only_accepted(
        Role::Reviewer.doc(),
        &unsettled("review", &text)?,
        accepted,
    )?);
    Ok(lines)
}

/// Refuse a `head` that is not the commit review.md says was reviewed, such
/// as one pushed after the last round. `check_pr` ties `head` to the PR.
fn check_reviewed_commit(review: &str, head: &str) -> Result<(), String> {
    let reviewed = review
        .lines()
        .find_map(|l| l.trim().strip_prefix("**Reviewed commit:**"))
        .map(|id| id.trim().trim_matches('`'))
        .filter(|id| id.len() == 40 && id.bytes().all(|b| b.is_ascii_hexdigit()));
    if reviewed.is_some_and(|id| id.starts_with(head)) {
        return Ok(());
    }
    Err(format!(
        "review.md says the reviewed commit is {}, not {head}; have the reviewer review the new commit",
        reviewed.unwrap_or("missing")
    ))
}

/// The lines of `text` outside code blocks. A block that is never closed is
/// an error: it would hide the rest of the document.
fn outside_code(text: &str) -> Result<Vec<&str>, String> {
    let mut out = Vec::new();
    // The fence that opened the block being skipped, such as "```".
    let mut open: Option<&str> = None;
    for line in text.lines() {
        let l = line.trim();
        let mark = l.chars().next().filter(|c| matches!(c, '`' | '~'));
        let rest = mark.map_or(l, |c| l.trim_start_matches(c));
        let fence = &l[..l.len() - rest.len()];
        match open {
            Some(o) if rest.is_empty() && fence.starts_with(o) => open = None,
            Some(_) => {}
            // "```x```" on one line is text, not a fence.
            None if fence.len() >= 3 && !rest.contains('`') => open = Some(fence),
            None => out.push(line),
        }
    }
    match open {
        Some(_) => Err("a code block that is never closed".into()),
        None => Ok(out),
    }
}

/// The lines between `heading` ("## ...") and the next "## " heading.
fn section<'a>(lines: &[&'a str], heading: &str) -> Option<Vec<&'a str>> {
    let start = lines.iter().position(|l| l.trim_end() == heading)? + 1;
    let body = lines[start..].iter().copied();
    Some(body.take_while(|l| !l.starts_with("## ")).collect())
}

/// A Markdown table: its header, empty when it has no separator row (then no
/// row is known to be a header, and all are in `rows`), and its other rows.
struct Table {
    header: Vec<String>,
    rows: Vec<Vec<String>>,
}

/// The tables in `lines`. A table may be indented. Rows after a blank line
/// that do not start a table with a header belong to the table before, so none
/// is missed.
fn tables(lines: &[&str]) -> Vec<Table> {
    let is_separator = |row: &Vec<String>| {
        row.iter()
            .all(|c| c.contains("--") && c.chars().all(|c| matches!(c, '-' | ':')))
    };
    let lines: Vec<&str> = lines.iter().map(|l| l.trim()).collect();
    let mut all = Vec::new();
    for group in lines.split(|l| !l.is_empty() && !l.starts_with('|')) {
        let mut tables: Vec<Table> = Vec::new();
        for block in group.split(|l| l.is_empty()).filter(|b| !b.is_empty()) {
            let mut rows: Vec<Vec<String>> = block.iter().map(|l| cells(l)).collect();
            if rows.get(1).is_some_and(is_separator) {
                let below = rows.split_off(2);
                tables.push(Table {
                    header: rows.swap_remove(0),
                    rows: below,
                });
            } else if let Some(table) = tables.last_mut() {
                table.rows.extend(rows);
            } else {
                tables.push(Table {
                    header: Vec::new(),
                    rows,
                });
            }
        }
        all.extend(tables);
    }
    all
}

/// The trimmed cells of a table row; `\|` is a bar inside a cell.
fn cells(row: &str) -> Vec<String> {
    const BAR: &str = "\u{0}";
    let row = row.replace("\\|", BAR);
    let row = row.strip_prefix('|').unwrap_or(&row);
    row.strip_suffix('|')
        .unwrap_or(row)
        .split('|')
        .map(|c| c.trim().replace(BAR, "|"))
        .collect()
}

/// Whether a table cell says "nothing here".
fn is_blank(cell: &str) -> bool {
    matches!(cell.to_lowercase().as_str(), "" | "-" | "—" | "none")
}

/// The status in an issue's line "- **Status:** open", with or without the
/// bold and the dash.
fn status_line(line: &str) -> Option<&str> {
    let status = line.trim_start_matches(['-', '*', ' ']);
    let status = status.strip_prefix("Status")?.trim_start_matches('*');
    Some(status.strip_prefix(':')?.trim_matches(['*', ' ']))
}

/// Whether a status says that Rohan accepted the case or issue.
fn is_accepted(status: &str) -> bool {
    status.trim().eq_ignore_ascii_case("accepted")
}

/// Issues under "## Issues" that are not resolved or withdrawn, from its
/// tables and its "### " headings. One counts as accepted only when every
/// status it has that is not settled says so. An issue whose status cannot be read
/// counts as open, so it is refused rather than merged. Other rows and
/// headings are notes.
fn open_issues(review: &str) -> Result<Vec<Unsettled>, String> {
    let lines = outside_code(review).map_err(|e| format!("review.md has {e}"))?;
    let lines = section(&lines, "## Issues").ok_or("review.md has no \"## Issues\" section")?;
    let settled = |status: &str| {
        matches!(
            status.trim().to_lowercase().as_str(),
            "resolved" | "withdrawn"
        )
    };
    let mut ids: Vec<String> = Vec::new();
    let mut open: Vec<Unsettled> = Vec::new();
    let mut add = |name: &str, accepted: bool| match open.iter_mut().find(|i| i.name == name) {
        Some(existing) => existing.accepted &= accepted,
        None => open.push(Unsettled::new(Unsettled {
            is_issue: true,
            name: name.to_string(),
            accepted,
            ..Default::default()
        })),
    };
    for table in tables(&lines) {
        let column = |name: &str| {
            let is_name = |h: &String| h.trim_matches('*').eq_ignore_ascii_case(name);
            table.header.iter().position(is_name)
        };
        let is_issues =
            table.header.is_empty() || column("Id").is_some() || column("Severity").is_some();
        let status = column("Status").unwrap_or(2);
        for row in &table.rows {
            let mut id = row[0].clone();
            // Whether the issue is accepted; None when it is settled.
            let accepted = if is_issues {
                let status = row.get(status);
                // A review without issues fills the table with one blank row.
                if is_blank(&id) && status.is_none_or(|s| is_blank(s)) {
                    continue;
                }
                match status {
                    Some(s) if settled(s) => None,
                    s => Some(s.is_some_and(|s| is_accepted(s))),
                }
            } else {
                // Another table, such as a list of checks: only a row that
                // says so is an open or accepted issue.
                let has = |statuses: &[&str]| {
                    row.iter().any(|c| {
                        let cell = c.trim_matches(['*', '`']).to_lowercase();
                        statuses.contains(&cell.as_str())
                    })
                };
                if has(&["open", "needs-you"]) {
                    Some(false)
                } else {
                    has(&["accepted"]).then_some(true)
                }
            };
            if is_blank(&id) {
                id = NO_ID.to_string();
            }
            if let Some(accepted) = accepted {
                add(&id, accepted);
            }
            if is_issues {
                ids.push(id);
            }
        }
    }
    // The part above the first heading, then one part for each heading: its
    // name, the statuses given in it, and whether it gives a severity.
    let mut parts = vec![(NO_HEADING.to_string(), Vec::new(), false)];
    for l in lines.iter().map(|l| l.trim()) {
        if let Some(title) = l.strip_prefix("### ") {
            // The id: "R1", or the two words "Issue 1".
            let words = if title.to_lowercase().starts_with("issue ") {
                2
            } else {
                1
            };
            let name: Vec<&str> = title.split_whitespace().take(words).collect();
            let name = name.join(" ").trim_end_matches(':').to_string();
            parts.push((name, Vec::new(), false));
            continue;
        }
        // The template explains "Status:" and "Severity:" above the headings.
        if parts.len() == 1 && !l.contains("**") {
            continue;
        }
        let part = parts.last_mut().unwrap();
        part.1.extend(status_line(l));
        part.2 |= l
            .trim_start_matches(['-', '*', ' '])
            .starts_with("Severity");
    }
    for (name, statuses, has_severity) in parts {
        if statuses.is_empty() {
            let is_issue = has_severity || name.contains(|c: char| c.is_ascii_digit());
            if is_issue && !ids.contains(&name) {
                add(&name, false);
            }
        }
        for status in statuses.into_iter().filter(|s| !settled(s)) {
            add(&name, is_accepted(status));
        }
    }
    Ok(open)
}

/// Cases in the tables under "## Cases" whose status is not a pass. A
/// "done" test plan only says that the tester finished.
fn cases_not_passed(test_plan: &str) -> Result<Vec<Unsettled>, String> {
    let lines = outside_code(test_plan).map_err(|e| format!("test-plan.md has {e}"))?;
    let lines = section(&lines, "## Cases").ok_or("test-plan.md has no \"## Cases\" section")?;
    let tables: Vec<Table> = tables(&lines);
    if tables.is_empty() {
        return Err("test-plan.md has no table of cases".into());
    }
    if tables.iter().all(|t| t.rows.is_empty()) {
        return Err("test-plan.md has no cases".into());
    }
    let mut not_passed = Vec::new();
    for table in &tables {
        let column = |name: &str| {
            table
                .header
                .iter()
                .position(|h| h.eq_ignore_ascii_case(name))
        };
        let status =
            column("Status").ok_or("test-plan.md has a table of cases without a Status column")?;
        let name = column("Case").unwrap_or(0);
        let number = column("#").or_else(|| column("Id"));
        let result = column("Result");
        for row in &table.rows {
            let cell = |column: Option<usize>| {
                let cell = column.and_then(|c| row.get(c));
                cell.cloned().unwrap_or_default()
            };
            let status = cell(Some(status)).to_lowercase();
            if matches!(status.as_str(), "pass" | "passed") {
                continue;
            }
            let mut name = cell(Some(name));
            if name.is_empty() {
                name = NO_NAME.to_string();
            }
            not_passed.push(Unsettled::new(Unsettled {
                is_issue: false,
                name,
                number: cell(number),
                detail: cell(result),
                extra_cells: row.len() > table.header.len(),
                accepted: is_accepted(&status),
            }));
        }
    }
    Ok(not_passed)
}

/// What `gh pr view --json PR_FIELDS` prints.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pr {
    number: u64,
    url: String,
    state: String,
    is_draft: bool,
    is_cross_repository: bool,
    base_ref_name: String,
    head_ref_name: String,
    head_ref_oid: String,
    review_decision: Option<String>,
    mergeable: String,
    status_check_rollup: Option<Vec<Check>>,
    /// Both once it is merged.
    merge_commit: Option<MergeCommit>,
    merged_at: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MergeCommit {
    oid: String,
}

/// GitHub sends a `CheckRun` (name, status, conclusion) or a
/// `StatusContext` (context, state).
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Check {
    name: Option<String>,
    context: Option<String>,
    status: Option<String>,
    conclusion: Option<String>,
    state: Option<String>,
}

const PR_FIELDS: &str = "number,url,state,isDraft,isCrossRepository,baseRefName,headRefName,headRefOid,reviewDecision,mergeable,statusCheckRollup,mergeCommit,mergedAt";

#[derive(Debug, PartialEq, Eq)]
enum CheckResult {
    Passed,
    Running,
    Failed,
}

impl Check {
    fn label(&self) -> &str {
        self.name
            .as_deref()
            .or(self.context.as_deref())
            .unwrap_or("unnamed check")
    }

    fn result(&self) -> CheckResult {
        match self.status.as_deref() {
            Some("COMPLETED") => match self.conclusion.as_deref() {
                Some("SUCCESS" | "NEUTRAL" | "SKIPPED") => CheckResult::Passed,
                _ => CheckResult::Failed,
            },
            Some(_) => CheckResult::Running,
            None => match self.state.as_deref() {
                Some("SUCCESS") => CheckResult::Passed,
                Some("PENDING" | "EXPECTED") => CheckResult::Running,
                _ => CheckResult::Failed,
            },
        }
    }
}

/// Whether `pr` can be merged at `head`, the commit that was reviewed.
/// `has_ci`: the repo has CI workflows, so a PR without checks waits for them.
fn check_pr(pr: &Pr, head: &str, has_ci: bool) -> Result<(), String> {
    let n = pr.number;
    if pr.state != "OPEN" {
        return Err(format!("PR #{n} is {}, not open", pr.state.to_lowercase()));
    }
    if pr.is_draft {
        return Err(format!("PR #{n} is a draft"));
    }
    if head.len() < 7 || !pr.head_ref_oid.starts_with(head) {
        return Err(format!(
            "PR #{n} is now at {}, not at the reviewed commit {head}",
            pr.head_ref_oid
        ));
    }
    if pr.review_decision.as_deref() == Some("CHANGES_REQUESTED") {
        return Err(format!("changes were requested on PR #{n}"));
    }
    if pr.mergeable == "CONFLICTING" {
        return Err(format!("PR #{n} conflicts with its base branch; rebase it"));
    }
    // Right after a push GitHub lists no checks yet.
    if has_ci && pr.status_check_rollup.iter().flatten().next().is_none() {
        return Err(format!(
            "PR #{n} has no checks yet, and the repo has CI workflows; run the same command when they finish"
        ));
    }
    let names = |result: CheckResult| -> Option<String> {
        let names: Vec<&str> = pr
            .status_check_rollup
            .iter()
            .flatten()
            .filter(|c| c.result() == result)
            .map(Check::label)
            .collect();
        (!names.is_empty()).then(|| names.join(", "))
    };
    if let Some(failed) = names(CheckResult::Failed) {
        return Err(format!("PR #{n} has failed checks: {failed}"));
    }
    if let Some(running) = names(CheckResult::Running) {
        return Err(format!(
            "PR #{n} has checks still running: {running}; run the same command when they finish"
        ));
    }
    Ok(())
}

/// Whether the repo checked out at `worktree` has GitHub Actions workflows.
/// A check that has not been listed yet is noticed only when no other check
/// is listed; required checks in branch protection close that gap.
fn has_ci(worktree: &Path) -> bool {
    let top = repo::git(worktree, &["rev-parse", "--show-toplevel"])
        .map_or_else(|| worktree.to_path_buf(), PathBuf::from);
    std::fs::read_dir(top.join(".github/workflows")).is_ok_and(|files| {
        files.flatten().any(|f| {
            f.path()
                .extension()
                .is_some_and(|e| e == "yml" || e == "yaml")
        })
    })
}

/// Runs `gh` in a folder; returns its stdout, or its trimmed stderr as the error.
pub(crate) type Gh<'a> = &'a dyn Fn(&Path, &[&str]) -> Result<String, String>;

/// The real `Gh`.
pub(crate) fn run_gh(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("gh")
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("gh: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

fn view_pr(dir: &Path, number: u64, gh: Gh) -> Result<Pr, String> {
    let json = gh(
        dir,
        &["pr", "view", &number.to_string(), "--json", PR_FIELDS],
    )?;
    serde_json::from_str(&json).map_err(|e| format!("gh pr view: {e}"))
}

/// Refuse a PR into any branch but the repo's default one: its work would
/// count as done without being there.
fn check_base(dir: &Path, pr: &Pr, gh: Gh) -> Result<(), String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Repo {
        default_branch_ref: Branch,
    }
    #[derive(Deserialize)]
    struct Branch {
        name: String,
    }
    let json = gh(dir, &["repo", "view", "--json", "defaultBranchRef"])
        .map_err(|e| format!("gh repo view failed: {e}"))?;
    let repo: Repo = serde_json::from_str(&json).map_err(|e| format!("gh repo view: {e}"))?;
    let default = repo.default_branch_ref.name;
    if pr.base_ref_name != default {
        return Err(format!(
            "PR #{} targets {}, not the default branch {default}",
            pr.number, pr.base_ref_name
        ));
    }
    Ok(())
}

/// The PR, if its head is the branch checked out in one of `worktrees`
/// (folder, branch), and that folder. Keeps other tasks' PRs out.
fn find_pr(worktrees: &[(PathBuf, String)], number: u64, gh: Gh) -> Result<(PathBuf, Pr), String> {
    let mut last_error = None;
    for (dir, branch) in worktrees {
        match view_pr(dir, number, gh) {
            Ok(pr) if pr.head_ref_name == *branch && !pr.is_cross_repository => {
                return Ok((dir.clone(), pr));
            }
            Ok(_) => {}
            Err(e) => last_error = Some(e),
        }
    }
    let why = last_error.map(|e| format!(": {e}")).unwrap_or_default();
    Err(format!(
        "PR #{number} is not from a branch of this task's worktrees{why}"
    ))
}

/// A PR that `merge_pr` merged.
#[derive(Debug)]
struct Merged {
    url: String,
    /// The worktree it was merged from.
    dir: PathBuf,
    /// None when GitHub did not give its merge commit.
    pr: Option<MergedPr>,
}

/// Check the PR and squash-merge exactly the commit checked.
fn merge_pr(
    worktrees: &[(PathBuf, String)],
    number: u64,
    head: &str,
    gh: Gh,
) -> Result<Merged, String> {
    let (dir, pr) = find_pr(worktrees, number, gh)?;
    check_pr(&pr, head, has_ci(&dir))?;
    check_base(&dir, &pr, gh)?;
    gh(
        &dir,
        &[
            "pr",
            "merge",
            &number.to_string(),
            "--squash",
            "--match-head-commit",
            &pr.head_ref_oid,
        ],
    )
    .map_err(|e| format!("gh pr merge failed: {e}"))?;
    // With a merge queue, gh succeeds before the PR is merged.
    let after = view_pr(&dir, number, gh).map_err(|e| {
        format!("GitHub accepted the merge of PR #{number}, but reading it back failed: {e}")
    })?;
    if after.state != "MERGED" {
        return Err(format!(
            "GitHub accepted the merge of PR #{number} but has not merged it yet; check it before moving the card"
        ));
    }
    let merged = after.merge_commit.zip(after.merged_at);
    Ok(Merged {
        pr: merged.map(|(commit, merged_at)| MergedPr {
            url: pr.url.clone(),
            commit: commit.oid,
            merged_at,
        }),
        url: pr.url,
        dir,
    })
}

/// The PR from `branch` that was merged last, in the repo at `dir`.
pub(crate) fn merged_pr(dir: &Path, branch: &str, gh: Gh) -> Result<Option<MergedPr>, String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Row {
        url: String,
        is_cross_repository: bool,
        merge_commit: Option<MergeCommit>,
        merged_at: String,
    }
    let json = gh(
        dir,
        &[
            "pr",
            "list",
            "--head",
            branch,
            "--state",
            "merged",
            "--limit",
            "20",
            "--json",
            "url,isCrossRepository,mergeCommit,mergedAt",
        ],
    )?;
    let rows: Vec<Row> = serde_json::from_str(&json).map_err(|e| format!("gh pr list: {e}"))?;
    let merged = rows.into_iter().filter(|r| !r.is_cross_repository);
    let merged = merged.filter_map(|r| {
        Some(MergedPr {
            url: r.url,
            commit: r.merge_commit?.oid,
            merged_at: r.merged_at,
        })
    });
    Ok(merged.max_by(|a, b| a.merged_at.cmp(&b.merged_at)))
}

/// The worktree and checked-out branch of each session of the task.
pub(crate) fn worktrees_of(db: &Db, task_id: &str) -> Vec<(PathBuf, String)> {
    let mut out: Vec<(PathBuf, String)> = Vec::new();
    for m in db.members_of(task_id) {
        let Some(s) = spawn::find_session(&m.session_id) else {
            continue;
        };
        let dir = PathBuf::from(&s.worktree_path);
        if !dir.is_dir() || out.iter().any(|(d, _)| *d == dir) {
            continue;
        }
        if let Some(branch) =
            repo::git(&dir, &["branch", "--show-current"]).filter(|b| !b.is_empty())
        {
            out.push((dir, branch));
        }
    }
    out
}

/// What `run` adds for a PR of orchestra's own repository; `recorded` says
/// whether the task now waits for the build.
fn install_lines(url: &str, recorded: Result<(), String>) -> String {
    match recorded {
        Ok(()) => format!(
            "\nThis is orchestra's own repository: the change works once a build with it runs. \
             Run orchestra upgrade. If you may not, tell the project orchestrator \
             (orchestra project notify \"merged, needs orchestra upgrade: {url}\"), leave the \
             card where it is and end your turn: you get an [orchestra] notice when the build runs."
        ),
        Err(why) => format!(
            "\nThis is orchestra's own repository: run orchestra upgrade. The wait for the build \
             was not recorded: {why}."
        ),
    }
}

/// `orchestra task merge <number> --head <head>`; returns what to print.
pub fn run(
    db: &Db,
    task: &TaskRecord,
    caller: &Caller,
    number: u64,
    head: &str,
) -> Result<String, String> {
    let mode = db.task_mode(&task.id);
    may_merge(caller, mode.mode)?;
    let (dir, phases) = (paths::task_dir(&task.id), db.phases());
    let accepted = docs_ready(&dir, &phases, &task.phase, &db.acceptances_for(&task.id))?;
    if !is_small_fix(&dir, &phases, &task.phase) {
        let review = std::fs::read_to_string(dir.join("review.md"))
            .map_err(|e| format!("review.md: {e}"))?;
        check_reviewed_commit(&review, head)?;
    }
    let merged = merge_pr(&worktrees_of(db, &task.id), number, head, &run_gh)?;
    let url = &merged.url;
    let point = ApprovalPoint::Merge.as_str();
    if db.unused_approval(&task.id, point).is_none() {
        db.record_approval(&task.id, point, &task::autopilot_said(&mode, caller), false)
            .map_err(|e| format!("merged {url}, but the approval was not recorded: {e}"))?;
    }
    let mut out = format!("Merged {url}.");
    if install_wait::is_own_repo(&merged.dir) {
        let recorded = match &merged.pr {
            Some(pr) => install_wait::record(db, &task.id, pr, session::unix_now())
                .map(|_| ())
                .map_err(|e| e.to_string()),
            None => Err("GitHub did not give its merge commit".into()),
        };
        out.push_str(&install_lines(url, recorded));
    }
    if !accepted.is_empty() {
        out.push_str("\nNot passed or not resolved, but accepted by Rohan (tell him so when you report the merge):");
    }
    for line in &accepted {
        out.push_str(&format!("\n  {line}"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::cell::RefCell;

    use serde_json::{json, Value};

    use crate::classify::IngestKind;

    const OID: &str = "abc1234def5678abc1234def5678abc1234def56";

    fn pr_json(changes: Value) -> Value {
        let mut pr = json!({
            "number": 65,
            "url": "https://github.com/o/r/pull/65",
            "state": "OPEN",
            "isDraft": false,
            "isCrossRepository": false,
            "baseRefName": "main",
            "headRefName": "fix/x",
            "headRefOid": OID,
            "reviewDecision": "",
            "mergeable": "MERGEABLE",
            "statusCheckRollup": [
                {"__typename": "CheckRun", "name": "test", "status": "COMPLETED", "conclusion": "SUCCESS"},
                {"__typename": "StatusContext", "context": "lint", "state": "SUCCESS"},
            ],
        });
        for (k, v) in changes.as_object().unwrap() {
            pr[k] = v.clone();
        }
        pr
    }

    fn worktrees() -> Vec<(PathBuf, String)> {
        vec![(PathBuf::from("/w"), "fix/x".to_string())]
    }

    #[test]
    fn claude_settings_is_one_narrow_rule() {
        let v: Value = serde_json::from_str(CLAUDE_SETTINGS).unwrap();
        assert_eq!(
            v,
            json!({"permissions": {"allow": ["Bash(orchestra task merge *)"]}})
        );
    }

    #[test]
    fn only_an_autopilot_orchestrator_may_merge() {
        let orch = Caller::Member(Role::Orchestrator);
        assert_eq!(may_merge(&orch, Mode::Autopilot), Ok(()));
        let e = may_merge(&orch, Mode::Loop).unwrap_err();
        assert!(e.contains("in the loop"), "{e}");
        for caller in [
            Caller::Member(Role::Implementer),
            Caller::Human("shell"),
            Caller::Lead("p".into()),
            Caller::Parent("t".into()),
            Caller::Outsider,
        ] {
            let e = may_merge(&caller, Mode::Autopilot).unwrap_err();
            assert!(e.contains("only the task's own orchestrator"), "{e}");
        }
    }

    #[test]
    fn in_the_loop_is_refused_even_with_an_approval() {
        let mut db = Db::open_in_memory().unwrap();
        let task = db
            .create_task("o1", "default", IngestKind::Feature, "review", None)
            .unwrap();
        db.record_approval(&task.id, "merge", "merge it", false)
            .unwrap();
        let orch = Caller::Member(Role::Orchestrator);
        let e = run(&db, &task, &orch, 65, "abc1234").unwrap_err();
        assert!(e.contains("in the loop"), "{e}");
        assert!(db.unused_approval(&task.id, "merge").is_some());
    }

    fn names(items: Vec<Unsettled>) -> Vec<String> {
        items.into_iter().map(|i| i.name).collect()
    }

    fn acceptance(doc: &str, item: &str, detail: &str) -> Acceptance {
        Acceptance {
            doc: doc.into(),
            item: item.into(),
            detail: detail.into(),
            said: "\"Accept it\" (in the task's chat)".into(),
            created_at: 1_760_000_000,
        }
    }

    /// A finished test plan with one case.
    fn test_plan(status: &str) -> String {
        format!(
            "> status: done\n\n## Cases\n\n| Area | Case | How it runs | Status | Result |\n|---|---|---|---|---|\n| a | it works | `x \\| y` | {status} | |\n"
        )
    }

    #[test]
    fn every_case_must_pass() {
        let not_passed = |text: &str| names(cases_not_passed(text).unwrap());
        for status in ["pass", "Passed"] {
            assert!(not_passed(&test_plan(status)).is_empty(), "{status}");
        }
        for status in ["fail", "planned", "", "pass, but slow"] {
            assert_eq!(not_passed(&test_plan(status)), ["it works"], "{status}");
        }
        // Every case is read, also after a blank line or with cells missing.
        let more = test_plan("pass") + "| a | second | x | pass | |\n\n| a | third |\n| |\n";
        assert_eq!(not_passed(&more), ["third", "a case without a name"]);

        let error = |text: &str| cases_not_passed(text).unwrap_err();
        assert!(error("# Test plan\n").contains("no \"## Cases\" section"));
        assert_eq!(
            error("## Cases\n\nAll passed.\n"),
            "test-plan.md has no table of cases"
        );
        for body in [
            "| Area | Case |\n|---|---|\n| a | b |\n",
            "| a | b | c | pass | |\n",
        ] {
            let e = error(&format!("## Cases\n\n{body}"));
            assert!(
                e.contains("a table of cases without a Status column"),
                "{e}"
            );
        }
        assert_eq!(
            error("## Cases\n\n| Case | Status |\n|---|---|\n"),
            "test-plan.md has no cases"
        );
        // Every table is read, whether text or a blank line separates them.
        for between in ["\n", "\n### Round 2\n\n"] {
            let two = |table: &str| test_plan("pass") + between + table;
            let second = |status: &str| {
                two(&format!(
                    "| Case | Status |\n|---|---|\n| again | {status} |\n"
                ))
            };
            assert!(not_passed(&second("pass")).is_empty());
            assert_eq!(not_passed(&second("fail")), ["again"]);
            assert_eq!(
                error(&two("| Case | Result |\n|---|---|\n| again | ok |\n")),
                "test-plan.md has a table of cases without a Status column"
            );
        }
        let template = docs::spec("test-plan").unwrap().template;
        assert_eq!(not_passed(template), ["<one behaviour>"]);
    }

    #[test]
    fn accepted_cases_need_rohans_record() {
        let doc = docs::spec("test-plan").unwrap();
        let check = |status: &str, records: &[Acceptance]| {
            only_accepted(doc, &cases_not_passed(&test_plan(status)).unwrap(), records)
        };
        let good = acceptance("test-plan", "it works", "");
        for records in [
            vec![],
            vec![acceptance("test-plan", "it works", "3 s")],
            vec![acceptance("test-plan", "it", "")],
            vec![acceptance("review", "it works", "")],
        ] {
            assert_eq!(
                check("accepted", &records).unwrap_err(),
                "test-plan.md marks as accepted what Rohan has not accepted as it is now: it works. Ask him, then run: orchestra task accept test-plan \"<case or issue id>\" --said \"<his words>\""
            );
        }
        for status in ["accepted", "Accepted"] {
            let lines = check(status, std::slice::from_ref(&good)).unwrap();
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(
                lines[0].starts_with(
                    "test-plan.md: it works: \"Accept it\" (in the task's chat) (2025-10-"
                ),
                "{lines:?}"
            );
        }
        for status in ["fail", "FAIL, accepted", "accepted?"] {
            assert_eq!(
                check(status, std::slice::from_ref(&good)).unwrap_err(),
                "test-plan.md has cases that did not pass: it works",
                "{status}"
            );
        }
        // His newest words are shown.
        let newer = Acceptance {
            said: "\"fine\"".into(),
            ..good.clone()
        };
        let lines = check("accepted", &[good, newer]).unwrap();
        assert!(lines[0].contains(": \"fine\" ("), "{lines:?}");
    }

    #[test]
    fn cases_in_the_shapes_testers_write() {
        let read = |body: &str| cases_not_passed(&format!("## Cases\n\n{body}")).unwrap();
        let case = |name: &str, number: &str, detail: &str, accepted: bool| Unsettled {
            name: name.into(),
            number: number.into(),
            detail: detail.into(),
            accepted,
            ..Default::default()
        };
        const HEAD: &str =
            "| # | Area | Case | How it runs | Status | Result |\n|---|---|---|---|---|---|\n";
        assert_eq!(
            read(&format!(
                "{HEAD}| 1 | a | ok | x | pass | |\n| 2 | a | `a \\| b` is read | x | accepted | `x \\| y` fails |\n"
            )),
            [case("`a | b` is read", "2", "`x | y` fails", true)]
        );
        assert_eq!(
            read("| Id | Case | Status |\n|---|---|---|\n| T1 | slow | accepted |\n"),
            [case("slow", "T1", "", true)]
        );
        let two = read(&format!(
            "{HEAD}| 1 | a | one | x | accepted | 3 s |\n\n### Round 2\n\n{HEAD}| 1 | a | two | x | fail | 4 s |\n"
        ));
        assert_eq!(
            two,
            [
                case("one", "1", "3 s", true),
                case("two", "1", "4 s", false)
            ]
        );
        let records = [acceptance("test-plan", "one", "3 s")];
        assert_eq!(
            only_accepted(docs::spec("test-plan").unwrap(), &two, &records).unwrap_err(),
            "test-plan.md has cases that did not pass: two"
        );
    }

    #[test]
    fn one_record_covers_one_case() {
        let doc = docs::spec("test-plan").unwrap();
        let records = [acceptance("test-plan", "page loads", "error 500")];
        let check = |rows: &str| {
            let text =
                format!("## Cases\n\n| # | Case | Status | Result |\n|---|---|---|---|\n{rows}");
            only_accepted(doc, &cases_not_passed(&text).unwrap(), &records)
        };
        let first = "| 1 | page loads | accepted | error 500 |\n";
        assert_eq!(check(first).unwrap().len(), 1);
        for name in ["page loads", "Page loads"] {
            let second = |status: &str| format!("{first}| 2 | {name} | {status} | error 500 |\n");
            assert_eq!(
                check(&second("accepted")).unwrap_err(),
                "test-plan.md has 2 named \"page loads\"; give them different names"
            );
            let e = check(&second("fail")).unwrap_err();
            assert!(e.contains("cases that did not pass"), "{e}");
        }
    }

    #[test]
    fn a_row_with_an_unescaped_bar_is_not_accepted() {
        let read = |result: &str| {
            let text = format!("## Cases\n\n| Case | Status | Result |\n|---|---|---|\n| slow | accepted | {result} |\n");
            cases_not_passed(&text).unwrap().remove(0)
        };
        let cut = read("grep a | b shows 3");
        assert!(cut.extra_cells && !cut.accepted, "{cut:?}");
        let whole = read("grep a \\| b shows 3");
        assert!(!whole.extra_cells && whole.accepted, "{whole:?}");
        assert_eq!(whole.detail, "grep a | b shows 3");
    }

    #[test]
    fn accepted_issues() {
        const HEAD: &str = "| Id | Severity | Status | Title |\n|---|---|---|---|\n";
        let row = |status: &str| format!("{HEAD}| R1 | low | {status} | a |\n");
        let both = |status: &str, heading: &str| {
            format!("{}\n### R1: a\n\n- **Status:** {heading}\n", row(status))
        };
        for (body, want) in [
            (row("accepted"), true),
            (row("accepted, later"), false),
            (both("accepted", "accepted"), true),
            (both("accepted", "open"), false),
            (both("accepted", "needs-you"), false),
            (both("open", "accepted"), false),
            (both("resolved", "accepted"), true),
            (both("accepted", "resolved"), true),
            ("### R1: a\n\n- **Status:** Accepted\n".to_string(), true),
            (
                "### R1: a\n\n- **Status:** accepted\n- **Status:** open\n".to_string(),
                false,
            ),
            ("### R1: a\n".to_string(), false),
            (
                "| Issue | Status |\n|---|---|\n| R1 | accepted |\n".to_string(),
                true,
            ),
            (
                "| Issue | Status | Now |\n|---|---|---|\n| R1 | accepted | open |\n".to_string(),
                false,
            ),
        ] {
            let issues = open_issues(&format!("## Issues\n\n{body}")).unwrap();
            let want = Unsettled {
                is_issue: true,
                name: "R1".into(),
                accepted: want,
                ..Default::default()
            };
            assert_eq!(issues, [want], "{body}");
        }
        // Without a name, an item never counts as accepted.
        for (items, name) in [
            (
                open_issues(&format!("## Issues\n\n{HEAD}| | high | accepted | y |\n")),
                NO_ID,
            ),
            (
                open_issues("## Issues\n\n**Status:** accepted\n"),
                NO_HEADING,
            ),
            (
                open_issues("## Issues\n\n### Data race in log\n\n- **Status:** accepted\n\n### Data loss on restart\n\n- **Status:** accepted\n"),
                "Data",
            ),
            (
                open_issues("## Issues\n\n| Issue | Status |\n|---|---|\n| Race in stop | accepted |\n"),
                "Race in stop",
            ),
            (
                cases_not_passed(
                    "## Cases\n\n| Case | Status | Result |\n|---|---|---|\n| | accepted | 3 s |\n",
                ),
                NO_NAME,
            ),
        ] {
            let items = items.unwrap();
            assert_eq!(items.len(), 1, "{items:?}");
            assert_eq!((items[0].name.as_str(), items[0].accepted), (name, false));
        }
    }

    #[test]
    fn docs_must_be_finished() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let phases = Phases::seed();
        let write = |file: &str, text: &str| std::fs::write(dir.join(file), text).unwrap();
        let ready = |phase: &str| docs_ready(dir, &phases, phase, &[]);
        let refused = |want: &str| {
            let e = ready("review").unwrap_err();
            assert!(e.contains(want), "{e}");
        };

        assert_eq!(ready("investigate"), Ok(vec![]));
        write("plan.md", "> status: done\n");
        assert!(ready("investigate")
            .unwrap_err()
            .contains("the task is in Investigate"));
        assert!(ready("testing")
            .unwrap_err()
            .contains("the task is in Testing"));

        refused("test-plan.md is not done");
        write("test-plan.md", "> status: in_progress\n");
        refused("test-plan.md is not done");
        write("test-plan.md", "> status: done\n");
        refused("test-plan.md has no \"## Cases\" section");
        write("test-plan.md", &test_plan("fail"));
        refused("test-plan.md has cases that did not pass: it works");
        write("test-plan.md", &test_plan("pass"));
        refused("review.md is not finished");
        write("review.md", "> status: draft; waiting_for: none\n");
        refused("review.md is not finished");
        for who in ["reviewer", "implementer"] {
            write(
                "review.md",
                &format!("> status: done; waiting_for: {who}\n"),
            );
            refused(&format!("review.md still waits for the {who}"));
        }
        let table = |state: &str, r1: &str| {
            format!(
                "> status: {state}; waiting_for: rohan; round: 1\n\n## Issues\n\n| Id | Severity | Status | Title |\n|---|---|---|---|\n| R1 | low | {r1} | a |\n| R3 | low | {r1} | b |\n"
            )
        };
        write("review.md", "> status: done\n\nAll good.\n");
        refused("review.md has no \"## Issues\" section");
        write("review.md", &table("done", "open"));
        refused("review.md has issues that are not settled: R1, R3");
        for state in ["ready", "done"] {
            write("review.md", &table(state, "resolved"));
            assert_eq!(ready("review"), Ok(vec![]));
        }

        write("test-plan.md", &test_plan("accepted"));
        write("review.md", &table("done", "accepted"));
        refused("test-plan.md marks as accepted");
        let records = [
            acceptance("review", "R1", ""),
            acceptance("review", "R3", ""),
            acceptance("test-plan", "it works", ""),
        ];
        let e = docs_ready(dir, &phases, "review", &records[1..]).unwrap_err();
        assert!(e.contains("as it is now: R1."), "{e}");
        let lines = docs_ready(dir, &phases, "review", &records).unwrap();
        let starts = [
            "test-plan.md: it works: ",
            "review.md: R1: ",
            "review.md: R3: ",
        ];
        assert_eq!(lines.len(), starts.len(), "{lines:?}");
        for (line, start) in lines.iter().zip(starts) {
            assert!(line.starts_with(start), "{line}");
        }
    }

    #[test]
    fn head_must_be_the_reviewed_commit() {
        for line in [OID.to_string(), format!("`{OID}`")] {
            let review = format!("# Review\n\n**Reviewed commit:** {line}\n");
            assert_eq!(check_reviewed_commit(&review, "abc1234"), Ok(()));
            assert_eq!(check_reviewed_commit(&review, OID), Ok(()));
            assert_eq!(
                check_reviewed_commit(&review, "fff1234").unwrap_err(),
                format!("review.md says the reviewed commit is {OID}, not fff1234; have the reviewer review the new commit")
            );
        }
        let template = docs::spec("review").unwrap().template;
        assert!(template.contains("**Reviewed commit:**"));
        for review in ["# Review\n", "**Reviewed commit:** abc1234\n", template] {
            let e = check_reviewed_commit(review, "abc1234").unwrap_err();
            assert!(
                e.contains("the reviewed commit is missing, not abc1234"),
                "{e}"
            );
        }
    }

    #[test]
    fn open_issues_reads_the_issues_section() {
        let review = "\
## Overview

| R9 | high | open | before |

## Issues

| Id | Severity | Status | Title |
|---|---|---|---|
| R1 | high | resolved | a |
| R2 | low | Withdrawn | b |
| R3 | low | open | c |
| R10 | low | needs-you | d |
| Issue 1 | low | open | e |
| none | | | |
| — | | | |
| | | | |
| R11 | low |

### R3: c

| R12 | low | open | in a later table |

## Decision summary

| R9 | high | open | after |
";
        let open = |text: &str| names(open_issues(text).unwrap());
        assert_eq!(open(review), ["R3", "R10", "Issue 1", "R11", "R12"]);
        assert!(open("## Issues\n\nNo issues found.\n\n## Decision summary\n").is_empty());
        assert_eq!(open("## Issues\n| R1 | low | open | no header |\n"), ["R1"]);
        assert_eq!(
            open_issues("# Review\n\nAll good.\n").unwrap_err(),
            "review.md has no \"## Issues\" section"
        );
        assert_eq!(
            open_issues("## Issues\n\n```text\n### R1\n").unwrap_err(),
            "review.md has a code block that is never closed"
        );
        let template = docs::spec("review").unwrap().template;
        assert_eq!(open(template), ["R1"]);
    }

    #[test]
    fn open_issues_finds_what_the_table_leaves_out() {
        const HEAD: &str = "| Id | Severity | Status | Title |\n|---|---|---|---|\n";
        let open = |body: &str| names(open_issues(&format!("## Issues\n\n{body}")).unwrap());
        let resolved = format!("{HEAD}| R1 | low | resolved | a |\n");

        // No table.
        assert_eq!(open("### R1: a\n\n- **Status:** open\n"), ["R1"]);
        // An indented table.
        assert_eq!(
            open("  | Id | Severity | Status |\n  |---|---|---|\n  | R1 | low | open |\n"),
            ["R1"]
        );
        // A row after a blank line.
        assert_eq!(
            open(&format!("{resolved}\n| R2 | low | open | b |\n")),
            ["R2"]
        );
        // A second table directly below, and a separator row in the wrong place.
        assert_eq!(
            open(&format!("{resolved}\n{HEAD}| R2 | low | open | b |\n")),
            ["R2"]
        );
        assert!(open(&format!(
            "{resolved}\n| R2 | low | open | b |\n| R3 | low | open | c |\n|---|---|---|---|\n"
        ))
        .starts_with(&["R2".to_string(), "R3".to_string()]));
        // A row without an id, unless it has no status either.
        for id in ["", "-", "—", "None"] {
            assert_eq!(
                open(&format!("{HEAD}| {id} | high | open | y |\n")),
                ["an issue without an id"]
            );
            assert!(open(&format!("{HEAD}| {id} | - | {id} | |\n")).is_empty());
        }
        // An id without a row counts by its status, and is open without one.
        for (status, want) in [
            ("- **Status:** open", vec!["R2"]),
            ("- **Status:** fixed", vec!["R2"]),
            ("", vec!["R2"]),
            ("- **Status:** resolved", vec![]),
        ] {
            assert_eq!(
                open(&format!("{resolved}\n### R2: b\n\n{status}\n")),
                want,
                "{status}"
            );
        }
        // The row and the issue's own status line disagree.
        assert_eq!(
            open(&format!("{resolved}\n### R1: a\n\n- **Status:** open\n")),
            ["R1"]
        );
        assert_eq!(
            open(&format!("{resolved}\n**Status:** needs-you\n")),
            ["an issue without a heading"]
        );
        // Settled, with headings and status lines quoted in code blocks, and
        // a bar inside a cell.
        assert!(open(&format!(
            "{HEAD}| R1 | a \\| b | Resolved | a |\n\n### R1 a\n\n- **Status:** Resolved\n\n````text\n```\n### R7: x\n- **Status:** open\n````\n"
        ))
        .is_empty());
    }

    /// Shapes of review.md files that reviewers wrote.
    #[test]
    fn open_issues_ignores_notes() {
        const HEAD: &str = "| Id | Severity | Status | Title |\n|---|---|---|---|\n";
        const CHECKS: &str = "| Check | Result |\n|---|---|\n| `npm test` | pass |\n";
        let open = |body: &str| names(open_issues(&format!("## Issues\n\n{body}")).unwrap());
        for note in [
            "Checked, no issue",
            "Checked and fine (no issue)",
            "Round 2 result",
            "What was checked (round 1)",
            "Verify (implementer, round 1)",
        ] {
            let issue = |status: &str| {
                format!("{HEAD}| O1 | low | {status} | a |\n\n### O1: a\n\n- **Status:** {status}\n\n### {note}\n\n{CHECKS}")
            };
            assert!(open(&issue("resolved")).is_empty(), "{note}");
            assert_eq!(open(&issue("open")), ["O1"], "{note}");
            assert_eq!(open(&issue("needs-you")), ["O1"], "{note}");
            // No issues table, only a table of checks below the note.
            assert!(open(&format!("None.\n\n### {note}\n\n{CHECKS}")).is_empty());
            // An issue after the note.
            assert_eq!(
                open(&format!(
                    "### {note}\n\n{CHECKS}\n### R1: a\n\n- **Status:** open\n"
                )),
                ["R1"]
            );
            // The issues table below the note.
            assert_eq!(
                open(&format!(
                    "### {note}\n\n{CHECKS}\n{HEAD}| R1 | low | open | a |\n"
                )),
                ["R1"]
            );
            assert_eq!(
                open(&format!(
                    "### {note}\n\nText.\n\n{HEAD}| R1 | low | open | a |\n"
                )),
                ["R1"]
            );
        }
        // A table of checks before any heading, alone or above the issues.
        assert!(open(&format!("No issues.\n\n{CHECKS}")).is_empty());
        assert_eq!(
            open(&format!(
                "{CHECKS}\nText.\n\n{HEAD}| R1 | low | open | a |\n"
            )),
            ["R1"]
        );
        // An issues table without a status cannot be read.
        assert_eq!(open("| Id | Title |\n|---|---|\n| R1 | a |\n"), ["R1"]);
        // A heading without an id is an issue when it has a status.
        assert_eq!(open("### Race in stop\n\n- **Status:** open\n"), ["Race"]);
    }

    /// Issues that do not follow the template are refused, not missed.
    #[test]
    fn open_issues_finds_other_formats() {
        const HEAD: &str = "| Id | Severity | Status | Title |\n|---|---|---|---|\n";
        let open = |body: &str| names(open_issues(&format!("## Issues\n\n{body}\n")).unwrap());
        for (body, want) in [
            // Other column names, a bold header, a row below a table of checks.
            (
                "| # | Severity | State | Title |\n|---|---|---|---|\n| R1 | high | open | a |",
                "R1",
            ),
            (
                "| **Id** | **Severity** | **Status** |\n|---|---|---|\n| R1 | high | open |",
                "R1",
            ),
            (
                "| Check | Result |\n|---|---|\n| t | pass |\n\n| R1 | low | open | a |",
                "R1",
            ),
            // No id and no severity column, or no header.
            (
                "| # | Issue | Status |\n|---|---|---|\n| 1 | Race in stop | open |",
                "1",
            ),
            (
                "| Issue | Status |\n|---|---|\n| Race in stop | open |",
                "Race in stop",
            ),
            ("| Race in stop | high | open |", "Race in stop"),
            // Other spellings of the status line, or none.
            ("### Race in stop\n\n- **Status**: open", "Race"),
            ("### Race in stop\n\nStatus: open", "Race"),
            ("### Race in stop\n\n- **Severity:** high", "Race"),
            ("### Issue 2: b", "Issue 2"),
        ] {
            assert_eq!(open(body), [want], "{body}");
        }
        // A second issues table below a note.
        assert_eq!(
            open(&format!("{HEAD}| R1 | low | resolved | a |\n\n### Round 2\n\n{HEAD}| R2 | high | open | b |")),
            ["R2"]
        );
        // Still notes: a table of checks with a status, the template's line
        // of statuses, and a later table that names a settled issue.
        assert!(open(&format!(
            "{HEAD}| R1 | low | resolved | a |\n\n| Check | Status |\n|---|---|\n| t | pass |\n\nStatus: open, resolved, withdrawn, needs-you.\n\n### Fixed\n\n| Issue | Commit |\n|---|---|\n| R1 | abc |"
        ))
        .is_empty());
        // A table of test cases inside a settled issue.
        assert!(open(&format!(
            "{HEAD}| R1 | low | resolved | a |\n\n### R1: a\n\n- **Status:** resolved\n\n| Case | Result |\n|---|---|\n| T1 | pass |"
        ))
        .is_empty());
    }

    #[test]
    fn check_pr_refusals() {
        let check_with = |changes: Value, head: &str, has_ci: bool| {
            let pr: Pr = serde_json::from_value(pr_json(changes)).unwrap();
            check_pr(&pr, head, has_ci)
        };
        let check = |changes: Value, head: &str| check_with(changes, head, false);
        let run = |status: &str, conclusion: &str| json!({"statusCheckRollup": [{"name": "ci", "status": status, "conclusion": conclusion}]});
        let context =
            |state: &str| json!({"statusCheckRollup": [{"context": "ext", "state": state}]});

        for ok in [
            json!({}),
            json!({"statusCheckRollup": []}),
            json!({"statusCheckRollup": null, "reviewDecision": null}),
            run("COMPLETED", "NEUTRAL"),
            run("COMPLETED", "SKIPPED"),
        ] {
            assert_eq!(check(ok, "abc1234"), Ok(()));
        }
        assert_eq!(check(json!({}), OID), Ok(()));
        assert_eq!(check_with(json!({}), OID, true), Ok(()));
        for none in [json!([]), json!(null)] {
            assert_eq!(
                check_with(json!({"statusCheckRollup": none}), OID, true).unwrap_err(),
                "PR #65 has no checks yet, and the repo has CI workflows; run the same command when they finish"
            );
        }

        let moved = format!("PR #65 is now at {OID}, not at the reviewed commit ");
        for (changes, head, want) in [
            (
                json!({"state": "MERGED"}),
                "abc1234",
                "PR #65 is merged, not open".to_string(),
            ),
            (
                json!({"isDraft": true}),
                "abc1234",
                "PR #65 is a draft".into(),
            ),
            (json!({}), "abc123", format!("{moved}abc123")),
            (json!({}), "", moved.clone()),
            (json!({}), "fff1234", format!("{moved}fff1234")),
            (
                json!({"reviewDecision": "CHANGES_REQUESTED"}),
                "abc1234",
                "changes were requested on PR #65".into(),
            ),
            (
                json!({"mergeable": "CONFLICTING"}),
                "abc1234",
                "PR #65 conflicts with its base branch; rebase it".into(),
            ),
            (
                run("COMPLETED", "FAILURE"),
                "abc1234",
                "PR #65 has failed checks: ci".into(),
            ),
            (
                run("COMPLETED", "CANCELLED"),
                "abc1234",
                "PR #65 has failed checks: ci".into(),
            ),
            (
                context("ERROR"),
                "abc1234",
                "PR #65 has failed checks: ext".into(),
            ),
            (
                run("IN_PROGRESS", ""),
                "abc1234",
                "PR #65 has checks still running: ci; run the same command when they finish".into(),
            ),
            (
                context("PENDING"),
                "abc1234",
                "PR #65 has checks still running: ext; run the same command when they finish"
                    .into(),
            ),
            (
                context("EXPECTED"),
                "abc1234",
                "PR #65 has checks still running: ext; run the same command when they finish"
                    .into(),
            ),
        ] {
            assert_eq!(check(changes, head), Err(want));
        }
    }

    #[test]
    fn has_ci_needs_a_workflow_file() {
        let tmp = tempfile::tempdir().unwrap();
        let workflows = tmp.path().join(".github/workflows");
        assert!(!has_ci(tmp.path()));
        std::fs::create_dir_all(&workflows).unwrap();
        assert!(!has_ci(tmp.path()));
        for name in ["ci.yml", "ci.yaml"] {
            let file = workflows.join(name);
            std::fs::write(&file, "").unwrap();
            assert!(has_ci(tmp.path()), "{name}");
            std::fs::remove_file(&file).unwrap();
        }
    }

    #[test]
    fn another_tasks_pr_is_refused() {
        for changes in [
            json!({"headRefName": "fix/other"}),
            json!({"isCrossRepository": true}),
        ] {
            let gh = |_: &Path, args: &[&str]| {
                assert_eq!(args[..2], ["pr", "view"]);
                Ok(pr_json(changes.clone()).to_string())
            };
            assert_eq!(
                merge_pr(&worktrees(), 65, "abc1234", &gh).unwrap_err(),
                "PR #65 is not from a branch of this task's worktrees"
            );
        }
        let gh = |_: &Path, _: &[&str]| Err("no such PR".to_string());
        assert_eq!(
            merge_pr(&worktrees(), 65, "abc1234", &gh).unwrap_err(),
            "PR #65 is not from a branch of this task's worktrees: no such PR"
        );
    }

    /// What `gh repo view --json defaultBranchRef` prints.
    const DEFAULT_BRANCH: &str = r#"{"defaultBranchRef":{"name":"main"}}"#;

    #[test]
    fn only_a_pr_into_the_default_branch() {
        let merge = |base: &str, repo: Result<String, String>| {
            let gh = |_: &Path, args: &[&str]| match args[..2] {
                ["pr", "view"] => Ok(pr_json(json!({"baseRefName": base})).to_string()),
                ["repo", "view"] => repo.clone(),
                _ => panic!("{args:?}"),
            };
            merge_pr(&worktrees(), 65, "abc1234", &gh).unwrap_err()
        };
        assert_eq!(
            merge("fix/base", Ok(DEFAULT_BRANCH.into())),
            "PR #65 targets fix/base, not the default branch main"
        );
        assert_eq!(
            merge("main", Err("no network".into())),
            "gh repo view failed: no network"
        );
        let e = merge("main", Ok("{}".into()));
        assert!(e.starts_with("gh repo view: "), "{e}");
    }

    /// A `gh` call: its folder and arguments.
    type Call = (PathBuf, Vec<String>);

    /// Merge PR 65 with a fake gh that says it is `after` once merged.
    /// Returns the result and the merge calls made.
    fn merge_with(after: &str) -> (Result<Merged, String>, Vec<Call>) {
        let merges = RefCell::new(Vec::new());
        let gh = |dir: &Path, args: &[&str]| {
            if args[1] == "merge" {
                merges.borrow_mut().push((
                    dir.to_path_buf(),
                    args.iter().map(|a| a.to_string()).collect(),
                ));
                return Ok(String::new());
            }
            if args[0] == "repo" {
                return Ok(DEFAULT_BRANCH.to_string());
            }
            assert_eq!(args, ["pr", "view", "65", "--json", PR_FIELDS]);
            let state = if merges.borrow().is_empty() {
                "OPEN"
            } else {
                after
            };
            let merged = json!({
                "state": state,
                "mergeCommit": {"oid": "fedcba"},
                "mergedAt": "2026-10-01T10:00:00Z",
            });
            Ok(pr_json(merged).to_string())
        };
        let result = merge_pr(&worktrees(), 65, "abc1234", &gh);
        (result, merges.into_inner())
    }

    #[test]
    fn merges_the_commit_it_checked() {
        let (result, merges) = merge_with("MERGED");
        let merged = result.unwrap();
        let url = "https://github.com/o/r/pull/65";
        assert_eq!(merged.url, url);
        assert_eq!(merged.dir, Path::new("/w"));
        assert_eq!(
            merged.pr,
            Some(MergedPr {
                url: url.into(),
                commit: "fedcba".into(),
                merged_at: "2026-10-01T10:00:00Z".into(),
            })
        );
        assert_eq!(merges.len(), 1);
        assert_eq!(merges[0].0, Path::new("/w"));
        assert_eq!(
            merges[0].1,
            ["pr", "merge", "65", "--squash", "--match-head-commit", OID]
        );

        // The repo has CI, and it has not reported any check yet.
        let tmp = tempfile::tempdir().unwrap();
        let workflows = tmp.path().join(".github/workflows");
        std::fs::create_dir_all(&workflows).unwrap();
        std::fs::write(workflows.join("ci.yml"), "").unwrap();
        let gh = |_: &Path, args: &[&str]| {
            assert_eq!(args[..2], ["pr", "view"]);
            Ok(pr_json(json!({"statusCheckRollup": []})).to_string())
        };
        let worktrees = [(tmp.path().to_path_buf(), "fix/x".to_string())];
        let e = merge_pr(&worktrees, 65, "abc1234", &gh).unwrap_err();
        assert!(e.contains("has no checks yet"), "{e}");
    }

    #[test]
    fn merged_pr_takes_the_newest() {
        let ask = |json: &str| {
            let gh = |dir: &Path, args: &[&str]| {
                assert_eq!(dir, Path::new("/w"));
                assert_eq!(args[..4], ["pr", "list", "--head", "fix/x"]);
                Ok(json.to_string())
            };
            merged_pr(Path::new("/w"), "fix/x", &gh)
        };
        let pr = |n: u32, day: u32, fork: bool| {
            json!({
                "url": format!("u{n}"),
                "isCrossRepository": fork,
                "mergeCommit": {"oid": format!("c{n}")},
                "mergedAt": format!("2026-10-0{day}T10:00:00Z"),
            })
        };
        let mut no_commit = pr(4, 5, false);
        no_commit["mergeCommit"] = Value::Null;
        let all = json!([pr(1, 1, false), pr(2, 3, false), pr(3, 4, true), no_commit]);
        assert_eq!(
            ask(&all.to_string()).unwrap(),
            Some(MergedPr {
                url: "u2".into(),
                commit: "c2".into(),
                merged_at: "2026-10-03T10:00:00Z".into(),
            })
        );
        assert_eq!(ask("[]"), Ok(None));
        assert!(ask("{").unwrap_err().starts_with("gh pr list: "));
    }

    #[test]
    fn a_pr_of_orchestra_says_that_it_needs_an_install() {
        let lines = install_lines("u1", Ok(()));
        assert!(lines.contains("needs orchestra upgrade: u1\")"), "{lines}");
        assert!(!lines.contains("not recorded"), "{lines}");
        let lines = install_lines("u1", Err("disk full".into()));
        assert!(lines.ends_with("was not recorded: disk full."), "{lines}");
    }

    #[test]
    fn a_queued_merge_is_not_reported_as_merged() {
        let (result, merges) = merge_with("OPEN");
        assert_eq!(merges.len(), 1);
        assert_eq!(
            result.unwrap_err(),
            "GitHub accepted the merge of PR #65 but has not merged it yet; check it before moving the card"
        );
    }
}
