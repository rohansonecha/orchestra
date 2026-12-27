// accept.rs — orchestra task accept: records that Rohan accepted a failed test
// case or an open review issue, so that orchestra task merge lets it pass.

use crate::db::{Db, TaskRecord};
use crate::docs::{self, DocSpec};
use crate::merge::{self, Unsettled, NO_HEADING, NO_ID};
use crate::task::{self, Caller};

/// The key in `rohan_messages.used_for`: a message accepts things once.
const POINT: &str = "accept";

/// Record that Rohan accepted `names` in the document `doc`; returns what to print.
pub fn run(
    db: &Db,
    task: &TaskRecord,
    caller: &Caller,
    doc: &DocSpec,
    names: &[String],
    said: Option<&str>,
) -> Result<String, String> {
    let text = std::fs::read_to_string(docs::path(&task.id, doc))
        .map_err(|e| format!("{}: {e}", doc.file))?;
    accept(db, task, caller, doc, &text, names, said)
}

/// `run` on `text`, the document's content.
fn accept(
    db: &Db,
    task: &TaskRecord,
    caller: &Caller,
    doc: &DocSpec,
    text: &str,
    names: &[String],
    said: Option<&str>,
) -> Result<String, String> {
    task::may_move(caller, &task.id)?;
    let unsettled = merge::unsettled(doc.key, text)?;
    let mut items: Vec<Unsettled> = Vec::new();
    for name in names {
        let item = find(&unsettled, name, doc.file)?;
        merge::check_unique(doc.file, &unsettled, &item.name)?;
        if !items.contains(&item) {
            items.push(item);
        }
    }
    let file = doc.file;
    if let Some(i) = items.iter().find(|i| !i.is_named()) {
        let name = i.name.as_str();
        return Err(if i.is_issue && ![NO_ID, NO_HEADING].contains(&name) {
            format!("{file} has an issue without an id (\"{name}\"); give it one, such as R1, then ask Rohan")
        } else {
            format!("{file} has {name}; give it one, then ask Rohan")
        });
    }
    if let Some(i) = items.iter().find(|i| i.extra_cells) {
        return Err(format!(
            "{file}: the row of \"{}\" has more cells than its header; write \\| for a bar inside a cell",
            i.name
        ));
    }
    let is_review = doc.key == "review";
    if let Some(i) = items.iter().find(|i| !is_review && i.detail.is_empty()) {
        return Err(format!(
            "\"{}\" has no Result; the tester writes there what failed, and Rohan accepts that",
            i.name
        ));
    }
    let hint = if is_review {
        format!(
            "Now set the status of each to accepted in {file}, in the table and under its heading."
        )
    } else {
        format!("Now set the status of each to accepted in {file}, and leave its Result as it is: another Result needs a new answer from him.")
    };
    let records = db.acceptances_for(&task.id);
    let is_recorded = |i: &Unsettled| {
        records
            .iter()
            .any(|a| a.doc == doc.key && a.item == i.name && a.detail == i.detail)
    };
    let new: Vec<Unsettled> = items.iter().filter(|i| !is_recorded(i)).cloned().collect();
    if new.is_empty() {
        return Ok(format!(
            "Rohan has accepted that already: {}.\n{hint}",
            names_of(&items)
        ));
    }

    let said = said.map(str::trim).filter(|s| !s.is_empty());
    let (words, message) = match caller {
        Caller::Human(src) => {
            let words =
                said.map_or_else(|| format!("accepted by Rohan in the {src}"), String::from);
            (words, None)
        }
        _ => {
            let (since, label) = phase_start(db, task, doc)?;
            let m = task::quoted_message(db, &task.id, POINT, since, said, caller)
                .map_err(|messages| refused(label.as_deref(), said, &messages))?;
            (task::words_said(&m), Some(m.id))
        }
    };
    let db_err = |e| format!("task DB write failed: {e}");
    for i in &new {
        db.record_acceptance(&task.id, doc.key, &i.name, &i.detail, &words)
            .map_err(db_err)?;
    }
    if let Some(id) = message {
        db.use_rohan_message(id, POINT).map_err(db_err)?;
    }
    Ok(format!(
        "Recorded that Rohan accepted in {file}: {}.\n{hint}",
        names_of(&new)
    ))
}

/// When the task last entered the phase that `doc` is worked on in, and that
/// phase's label; 0 and None when no phase has the document's role.
fn phase_start(db: &Db, task: &TaskRecord, doc: &DocSpec) -> Result<(u64, Option<String>), String> {
    let phases = db.phases();
    let Some(phase) = doc.role().and_then(|r| phases.of_role(r)) else {
        return Ok((0, None));
    };
    db.transitions_for(&task.id)
        .iter()
        .filter(|t| t.to_phase == phase.key)
        .map(|t| t.created_at)
        .max()
        .map(|at| (at, Some(phase.label.clone())))
        .ok_or_else(|| {
            format!(
                "the task has not been in {} yet, so there is nothing to accept",
                phase.label
            )
        })
}

/// Why `said` accepts nothing. `label`: the phase since which messages count.
fn refused(
    label: Option<&str>,
    said: Option<&str>,
    messages: &[crate::db::RohanMessage],
) -> String {
    let since = label.map_or_else(String::new, |l| format!(" since the task last entered {l}"));
    task::refused_words(
        "Only Rohan accepts a failed case or an open issue, on autopilot too.",
        &format!(" He can answer in this task's chat on the board or phone, or answer the project orchestrator, which relays it. Only a message he sent{since} counts, and only for one orchestra task accept; name every case in it. Text typed straight into the terminal is not recorded."),
        said,
        messages,
    )
}

fn names_of(items: &[Unsettled]) -> String {
    let names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
    names.join(", ")
}

/// The one item that `wanted` names: by its text or number, or by the first
/// 8 or more characters of its text.
fn find(items: &[Unsettled], wanted: &str, file: &str) -> Result<Unsettled, String> {
    let wanted = wanted.trim();
    let mut found: Vec<&Unsettled> = items
        .iter()
        .filter(|i| {
            i.name.eq_ignore_ascii_case(wanted)
                || (!i.number.is_empty() && i.number.eq_ignore_ascii_case(wanted))
        })
        .collect();
    if found.is_empty() && wanted.chars().count() >= 8 {
        found = items
            .iter()
            .filter(|i| i.name.starts_with(wanted))
            .collect();
    }
    match found.as_slice() {
        [one] => Ok((*one).clone()),
        [] => {
            let names = if items.is_empty() {
                "none".to_string()
            } else {
                names_of(items)
            };
            Err(format!(
                "{file} has no failed case or open issue \"{wanted}\"; it has: {names}"
            ))
        }
        many => Err(format!(
            "{file} has {} that match \"{wanted}\"; give them different names",
            many.len()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::classify::IngestKind;
    use crate::db::Mode;
    use crate::session;
    use crate::task::Role;

    const CHAT: &str = "in the task's chat";
    const ORCH: Caller = Caller::Member(Role::Orchestrator);
    const CASES: &str = "## Cases\n\n| # | Case | Status | Result |\n|---|---|---|---|\n| 1 | slow start | fail | 3 s |\n| 2 | slow stop | fail | 4 s |\n| 3 | it works | pass | ok |\n| 4 | no result | fail | |\n";

    /// A task that is in Testing.
    fn testing() -> (Db, TaskRecord) {
        let mut db = Db::open_in_memory().unwrap();
        let id = db
            .create_task("o1", "default", IngestKind::Feature, "plan", None)
            .unwrap()
            .id;
        db.move_phase(&id, "plan", "testing", None).unwrap();
        let task = db.task(&id).unwrap();
        (db, task)
    }

    fn sent(db: &Db, task: &TaskRecord, text: &str) -> i64 {
        db.add_rohan_message(&task.id, text, CHAT, "")
            .unwrap()
            .unwrap()
    }

    /// Accept `names` in the test plan `text`.
    fn accept_in(
        db: &Db,
        task: &TaskRecord,
        caller: &Caller,
        text: &str,
        names: &[&str],
        said: Option<&str>,
    ) -> Result<String, String> {
        let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
        let doc = docs::spec("test-plan").unwrap();
        accept(db, task, caller, doc, text, &names, said)
    }

    #[test]
    fn an_agent_cannot_accept_on_its_own() {
        let (db, task) = testing();
        sent(&db, &task, "is it done?");
        for mode in [Mode::Loop, Mode::Autopilot] {
            task::set_mode(&db, &task.id, mode, Some("run it on your own"), &ORCH).unwrap();
            for said in [
                None,
                Some("  "),
                Some("accept it"),
                Some("run it on your own"),
            ] {
                let e = accept_in(&db, &task, &ORCH, CASES, &["1"], said).unwrap_err();
                assert!(e.starts_with("Only Rohan accepts"), "{e}");
                assert!(e.contains("since the task last entered Testing"), "{e}");
                assert!(
                    e.ends_with("\n  \"is it done?\" (in the task's chat)"),
                    "{e}"
                );
            }
        }
        assert!(db.acceptances_for(&task.id).is_empty());
    }

    #[test]
    fn rohans_words_are_recorded_and_used_once() {
        let (db, task) = testing();
        sent(&db, &task, "Accept it");
        let said = Some("accept it");
        let out = accept_in(&db, &task, &ORCH, CASES, &["slow start"], said).unwrap();
        assert_eq!(
            out,
            "Recorded that Rohan accepted in test-plan.md: slow start.\nNow set the status of each to accepted in test-plan.md, and leave its Result as it is: another Result needs a new answer from him."
        );
        let a = db.acceptances_for(&task.id);
        assert_eq!(a.len(), 1, "{a:?}");
        assert_eq!(
            (a[0].doc.as_str(), a[0].item.as_str(), a[0].detail.as_str()),
            ("test-plan", "slow start", "3 s")
        );
        assert_eq!(a[0].said, "\"Accept it\" (in the task's chat)");
        let e = accept_in(&db, &task, &ORCH, CASES, &["slow stop"], said).unwrap_err();
        assert!(e.starts_with("Only Rohan accepts"), "{e}");
        let again = accept_in(&db, &task, &ORCH, CASES, &["slow start"], None).unwrap();
        assert!(
            again.starts_with("Rohan has accepted that already: slow start.\nNow set"),
            "{again}"
        );
        assert_eq!(db.acceptances_for(&task.id).len(), 1);
    }

    #[test]
    fn one_message_accepts_several() {
        let (db, task) = testing();
        sent(&db, &task, "both are fine");
        let names = ["slow start", "2", "1"];
        accept_in(&db, &task, &ORCH, CASES, &names, Some("both are fine")).unwrap();
        let a = db.acceptances_for(&task.id);
        let items: Vec<&str> = a.iter().map(|a| a.item.as_str()).collect();
        assert_eq!(items, ["slow start", "slow stop"]);
    }

    #[test]
    fn words_from_before_testing_do_not_count() {
        let (db, task) = testing();
        let id = sent(&db, &task, "accept it");
        db.date_rohan_message(id, session::unix_now() - 60);
        let said = Some("accept it");
        let e = accept_in(&db, &task, &ORCH, CASES, &["1"], said).unwrap_err();
        assert!(e.starts_with("Only Rohan accepts"), "{e}");
        assert!(!e.contains("that you can quote"), "{e}");
        // The task was never in Review.
        let review =
            "## Issues\n\n| Id | Severity | Status |\n|---|---|---|\n| R1 | low | open |\n";
        let doc = docs::spec("review").unwrap();
        let e = accept(&db, &task, &ORCH, doc, review, &["R1".into()], said).unwrap_err();
        assert_eq!(
            e,
            "the task has not been in Review yet, so there is nothing to accept"
        );
        assert!(db.acceptances_for(&task.id).is_empty());
    }

    #[test]
    fn workers_leads_and_outsiders_cannot_accept() {
        let (db, task) = testing();
        sent(&db, &task, "accept it");
        for who in [
            Caller::Member(Role::Implementer),
            Caller::Member(Role::Tester),
            Caller::Member(Role::Reviewer),
            Caller::Lead("default".into()),
            Caller::Outsider,
        ] {
            assert!(accept_in(&db, &task, &who, CASES, &["1"], Some("accept it")).is_err());
        }
        assert!(db.acceptances_for(&task.id).is_empty());
    }

    #[test]
    fn rohan_accepts_from_his_shell() {
        let (db, task) = testing();
        let rohan = Caller::Human("shell");
        accept_in(&db, &task, &rohan, CASES, &["1"], None).unwrap();
        accept_in(&db, &task, &rohan, CASES, &["2"], Some(" fine ")).unwrap();
        let a = db.acceptances_for(&task.id);
        assert_eq!(a[0].said, "accepted by Rohan in the shell");
        assert_eq!(a[1].said, "fine");
    }

    #[test]
    fn finds_a_case_by_text_number_or_start() {
        let item = |name: &str, number: &str| Unsettled {
            name: name.into(),
            number: number.into(),
            ..Default::default()
        };
        let items = [
            item("slow start on a phone", "1"),
            item("slow start on a laptop", "2"),
            item("R10", ""),
        ];
        let name = |wanted: &str| find(&items, wanted, "test-plan.md").map(|i| i.name);
        for wanted in [" Slow start on a Phone ", "1", "slow start on a p"] {
            assert_eq!(name(wanted).unwrap(), "slow start on a phone", "{wanted}");
        }
        assert_eq!(name("r10").unwrap(), "R10");
        assert_eq!(
            name("slow start").unwrap_err(),
            "test-plan.md has 2 that match \"slow start\"; give them different names"
        );
        // Too short for the start of a name.
        for wanted in ["R1", "slow", ""] {
            assert_eq!(
                name(wanted).unwrap_err(),
                format!("test-plan.md has no failed case or open issue \"{wanted}\"; it has: slow start on a phone, slow start on a laptop, R10")
            );
        }
        assert!(find(&[], "R1", "review.md")
            .unwrap_err()
            .ends_with("it has: none"));
    }

    #[test]
    fn a_case_that_passed_or_has_no_result_cannot_be_accepted() {
        let (db, task) = testing();
        let rohan = Caller::Human("shell");
        let e = accept_in(&db, &task, &rohan, CASES, &["it works"], None).unwrap_err();
        assert!(
            e.contains("no failed case or open issue \"it works\""),
            "{e}"
        );
        // Nothing is recorded when one of the names is refused.
        let e = accept_in(&db, &task, &rohan, CASES, &["1", "no result"], None).unwrap_err();
        assert!(e.starts_with("\"no result\" has no Result;"), "{e}");
        assert!(db.acceptances_for(&task.id).is_empty());
    }

    #[test]
    fn an_item_without_a_name_cannot_be_accepted() {
        let (mut db, task) = testing();
        db.move_phase(&task.id, "testing", "review", None).unwrap();
        sent(&db, &task, "accept it");
        for (key, text, name) in [
            (
                "test-plan",
                "## Cases\n\n| Case | Status | Result |\n|---|---|---|\n| | fail | 3 s |\n",
                "a case without a name",
            ),
            (
                "review",
                "## Issues\n\n| Id | Severity | Status |\n|---|---|---|\n| | low | open |\n",
                "an issue without an id",
            ),
            (
                "review",
                "## Issues\n\n**Status:** open\n",
                "an issue without a heading",
            ),
        ] {
            let doc = docs::spec(key).unwrap();
            let said = Some("accept it");
            let e = accept(&db, &task, &ORCH, doc, text, &[name.into()], said).unwrap_err();
            assert_eq!(
                e,
                format!("{key}.md has {name}; give it one, then ask Rohan")
            );
        }
        assert!(db.acceptances_for(&task.id).is_empty());
    }

    #[test]
    fn an_issue_named_by_its_heading_cannot_be_accepted() {
        let (db, task) = testing();
        let text = "## Issues\n\n### Data race in log\n\n- **Status:** open\n\n### Data loss on restart\n\n- **Status:** open\n";
        let doc = docs::spec("review").unwrap();
        let rohan = Caller::Human("shell");
        let e = accept(&db, &task, &rohan, doc, text, &["Data".into()], None).unwrap_err();
        assert_eq!(
            e,
            "review.md has an issue without an id (\"Data\"); give it one, such as R1, then ask Rohan"
        );
        assert!(db.acceptances_for(&task.id).is_empty());
    }

    #[test]
    fn cases_with_the_same_text_cannot_be_accepted_by_number() {
        let (db, task) = testing();
        sent(&db, &task, "accept the web one");
        let text = "## Cases\n\n| # | Area | Case | Status | Result |\n|---|---|---|---|---|\n| 1 | web | page loads | fail | error 500 |\n| 2 | phone | Page loads | fail | error 500 |\n";
        let said = Some("accept the web one");
        let e = accept_in(&db, &task, &ORCH, text, &["1"], said).unwrap_err();
        assert_eq!(
            e,
            "test-plan.md has 2 named \"page loads\"; give them different names"
        );
        assert!(db.acceptances_for(&task.id).is_empty());
    }

    #[test]
    fn a_result_with_a_bar_must_be_escaped() {
        let (db, task) = testing();
        let rohan = Caller::Human("shell");
        let cut = CASES.replace("3 s", "grep a | b shows 3");
        let e = accept_in(&db, &task, &rohan, &cut, &["1"], None).unwrap_err();
        assert_eq!(
            e,
            "test-plan.md: the row of \"slow start\" has more cells than its header; write \\| for a bar inside a cell"
        );
        assert!(db.acceptances_for(&task.id).is_empty());
        let whole = CASES.replace("3 s", "grep a \\| b shows 3");
        accept_in(&db, &task, &rohan, &whole, &["1"], None).unwrap();
        assert_eq!(db.acceptances_for(&task.id)[0].detail, "grep a | b shows 3");
    }

    #[test]
    fn a_new_result_needs_a_new_answer() {
        let (db, task) = testing();
        sent(&db, &task, "accept it");
        let said = Some("accept it");
        accept_in(&db, &task, &ORCH, CASES, &["1"], said).unwrap();
        let worse = CASES.replace("3 s", "30 s");
        let e = accept_in(&db, &task, &ORCH, &worse, &["1"], said).unwrap_err();
        assert!(e.starts_with("Only Rohan accepts"), "{e}");
        assert_eq!(db.acceptances_for(&task.id).len(), 1);
    }
}
