#!/bin/bash
# tests/task_cli.sh — orchestra task CLI against a migrated v1 database.
# Uses a temporary HOME and a private tmux socket; starts no agent.
set -euo pipefail
BIN="${BIN:-$(cd "$(dirname "$0")/.." && pwd)/tui/target/debug/orchestra}"
source "$(cd "$(dirname "$0")" && pwd)/lib/tmux-isolation.sh"
T=$(orch_test_mktemp); trap 'orch_test_cleanup; rm -rf "$T"' EXIT
export HOME="$T"
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }
mkdir -p "$T/.orchestra/sessions/orch-1"
sqlite3 "$T/.orchestra/orchestra.db" <<'SQL'
CREATE TABLE projects (name TEXT PRIMARY KEY, created_at INTEGER NOT NULL);
CREATE TABLE tasks (session_id TEXT PRIMARY KEY, project TEXT NOT NULL REFERENCES projects(name), kind TEXT NOT NULL DEFAULT 'feature', phase TEXT NOT NULL, model_override INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, parent_id TEXT, spawned_from TEXT);
CREATE TABLE phase_transitions (id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL REFERENCES tasks(session_id) ON DELETE CASCADE, from_phase TEXT, to_phase TEXT NOT NULL, model TEXT, created_at INTEGER NOT NULL);
CREATE TABLE phase_defaults (phase TEXT PRIMARY KEY, target_spec TEXT NOT NULL, updated_at INTEGER NOT NULL);
INSERT INTO projects VALUES ('orchestra', 1);
INSERT INTO tasks VALUES ('aaaaaaaa-1111-2222-3333-444444444444', 'orchestra', 'feature', 'plan', 0, 1, 1, NULL, NULL);
INSERT INTO phase_transitions (session_id, from_phase, to_phase, model, created_at) VALUES ('aaaaaaaa-1111-2222-3333-444444444444', NULL, 'plan', 'claude', 1);
SQL
cat > "$T/.orchestra/sessions/orch-1/state.json" <<'JSON'
{"name":"orch-1","prompt":"Make the widget faster","worktree_path":"/tmp","created_at":1,"last_activity":1,"state":"Completed","id":"aaaaaaaa-1111-2222-3333-444444444444","backend":"claude"}
JSON
PASS=0; FAIL=0
check() { if grep -qF -- "$3" <<<"$2"; then PASS=$((PASS+1)); echo "  PASS: $1"; else FAIL=$((FAIL+1)); echo "  FAIL: $1"; echo "$2" | head -20; fi; }
K="--task aaaaaaaa"
DB="$T/.orchestra/orchestra.db"
sql() { sqlite3 -cmd '.timeout 5000' "$DB" "$@"; } # waits when a watcher or orchestra writes
check "list shows migrated task" "$("$BIN" task list)" "aaaaaaaa-1111  plan"
check "schema is v4" "$(sql 'PRAGMA user_version')" "4"
check "backup written" "$(ls "$T/.orchestra")" "orchestra.db.v1-backup"
check "session log backfilled" "$(sql 'select role from session_log')" "orchestrator"
check "status names orchestrator" "$("$BIN" task status $K)" "orchestrator  orch-1"
check "goal prints the prompt" "$("$BIN" task goal $K)" "Make the widget faster"
check "doc writes template" "$("$BIN" task doc plan $K)" "/.orchestra/tasks/aaaaaaaa-1111-2222-3333-444444444444/plan.md"
check "template has goal" "$(cat "$T/.orchestra/tasks/aaaaaaaa-1111-2222-3333-444444444444/plan.md")" "**Goal:**"
check "status shows missing doc" "$("$BIN" task status $K)" "impl-plan.md  missing (written in Plan)"
check "human move" "$("$BIN" task move implementation $K)" "from Plan to Implementation"
check "human move recorded as approval" "$("$BIN" task status $K)" "moved by Rohan in the shell"
check "move accepts --said" "$("$BIN" task move testing $K --said "go on")" "from Implementation to Testing"
check "move back" "$("$BIN" task move implementation $K)" "from Testing to Implementation"
check "feedback add" "$("$BIN" task feedback add $K --kind template --said "tables please" --proposal "templates use tables")" "Recorded feedback #1 (implementation, rohan)."
check "feedback list" "$("$BIN" task feedback list)" "\"tables please\" → templates use tables"
check "feedback list by phase" "$("$BIN" task feedback list --phase testing)" "No feedback yet."
check "worker refuses orchestrator role" "$("$BIN" task worker start $K --role orchestrator --brief /etc/hostname 2>&1 || true)" "the orchestrator plans the task"
check "unknown task" "$("$BIN" task status --task zzzzzzzz 2>&1 || true)" "no task"
check "phase list" "$("$BIN" phase list)" "implementation"
check "phase list shows approval" "$("$BIN" phase list | grep '^3 ')" " plan "
check "phase rename" "$("$BIN" phase rename implementation Build)" "Renamed implementation from Implementation to Build."
check "status uses new label" "$("$BIN" task status $K)" "· Build"
check "move back to plan" "$("$BIN" task move plan $K)" "from Build to Plan"
check "move by new label" "$("$BIN" task move build $K)" "from Plan to Build"
check "second phase with same worker refused" "$("$BIN" phase add qa QA --after testing --worker tester 2>&1 || true)" "tester already works in phase testing"
check "phase add" "$("$BIN" phase add qa QA --after testing)" "Added phase qa (QA) at position 5."
check "phase move" "$("$BIN" phase move qa --before testing)" "implementation, qa, testing"
check "delete refused with tasks" "$("$BIN" phase delete build 2>&1 || true)" "has 1 task"
check "phase delete" "$("$BIN" phase delete qa)" "Deleted phase qa."
# As the task's orchestrator: only Rohan's own words, or autopilot, approve.
as_orch() { CLAUDE_CODE_SESSION_ID=aaaaaaaa-1111-2222-3333-444444444444 "$BIN" "$@"; }
approvals() { sql 'select count(*) from approvals'; }
N=$(approvals)
check "invented words are refused" "$(as_orch task approve plan $K --said "looks good" 2>&1 || true)" "only Rohan approves the plan"
check "the refused approval is not recorded" "=$(approvals)=" "=$N="
"$BIN" task mode autopilot $K >/dev/null
check "autopilot approve" "$(as_orch task approve plan $K --said "looks good" 2>&1 || true)" "Recorded Rohan's approval for plan."
SAID=$(sql 'select said from approvals order by id desc limit 1')
check "autopilot approval names autopilot" "^$SAID" "^autopilot"
check "autopilot ignores --said" "$(grep -c "looks good" <<<"$SAID" || true)" "0"
"$BIN" task mode loop $K >/dev/null
check "human approve" "$("$BIN" task approve plan $K)" "Recorded Rohan's approval for plan."
# The model of the whole task.
check "no model by default" "$("$BIN" task model $K)" "no model of its own"
OUT="$("$BIN" task model claude:opus $K)"
check "model set" "$OUT" "started from now on use Claude Code (opus)"
check "model set: names who keeps theirs" "$OUT" "These keep their model: orchestrator orch-1"
check "status shows the model" "$("$BIN" task status $K)" "Model: Claude Code (opus) (new sessions of the task, workers too)"
OUT="$("$BIN" task model $K)"
check "model shown" "$OUT" "New sessions of this task start on Claude Code (opus)."
check "model shown: names who keeps theirs" "$OUT" "These keep their model: orchestrator orch-1"
check "unknown model" "$("$BIN" task model gpt:x $K 2>&1 || true)" "unknown model gpt:x"
check "model cleared" "$("$BIN" task model none $K)" "their phase's model"
# orchestra task merge: refused before it reaches gh.
mkdir "$T/bin"
cat > "$T/bin/gh" <<SH
#!/bin/bash
echo "\$*" >> "$T/gh.log"
SH
chmod +x "$T/bin/gh"; touch "$T/gh.log"
export PATH="$T/bin:$PATH"
check "merge refused from a shell" "$("$BIN" task merge 65 --head abc1234 $K 2>&1 || true)" "only the task's own orchestrator"
check "merge refused in the loop" "$(CLAUDE_CODE_SESSION_ID=aaaaaaaa-1111-2222-3333-444444444444 "$BIN" task merge 65 --head abc1234 2>&1 || true)" "in the loop"
# On autopilot with finished documents, a commit review.md does not name is refused.
"$BIN" task move review $K >/dev/null
"$BIN" task mode autopilot $K >/dev/null
DOCS="$T/.orchestra/tasks/aaaaaaaa-1111-2222-3333-444444444444"
printf '> status: done\n\n## Cases\n\n| Case | Status |\n|---|---|\n| a | pass |\n' > "$DOCS/test-plan.md"
printf '> status: done\n\n**Reviewed commit:** %040d\n\n## Issues\n\nNone.\n' 1 > "$DOCS/review.md"
check "merge refused at an unreviewed commit" "$(CLAUDE_CODE_SESSION_ID=aaaaaaaa-1111-2222-3333-444444444444 "$BIN" task merge 65 --head abc1234 2>&1 || true)" "not abc1234; have the reviewer review the new commit"
check "merge never reached gh" "$(grep -c 'pr merge' "$T/gh.log" || true)" "0"
# A failed case passes only with Rohan's words.
cp "$DOCS/test-plan.md" "$T/test-plan.bak"
printf '> status: done\n\n## Cases\n\n| Case | Status | Result |\n|---|---|---|\n| slow start | fail | 3 s |\n' > "$DOCS/test-plan.md"
accept_slow() { as_orch task accept test-plan "slow start" --said "fine by me" 2>&1 || true; }
merge_65() { as_orch task merge 65 --head abc1234 2>&1 || true; }
check "invented words accept nothing" "$(accept_slow)" "Only Rohan accepts"
sql "INSERT INTO rohan_messages (task_id, text, via, created_at) VALUES ('aaaaaaaa-1111-2222-3333-444444444444', 'Fine by me', 'in the task''s chat', strftime('%s','now'))"
check "Rohan's words accept a failed case" "$(accept_slow)" "Recorded that Rohan accepted in test-plan.md: slow start."
check "merge refused while the case is fail" "$(merge_65)" "did not pass: slow start"
sed -i 's/| fail |/| accepted |/' "$DOCS/test-plan.md"
check "merge lets the accepted case pass" "$(merge_65)" "have the reviewer review the new commit"
sed -i 's/| 3 s |/| 30 s |/' "$DOCS/test-plan.md"
check "another result needs a new answer" "$(merge_65)" "what Rohan has not accepted as it is now"
check "status lists what he accepted" "$("$BIN" task status $K)" "Accepted by Rohan"
mv "$T/test-plan.bak" "$DOCS/test-plan.md"
# A task's orchestrator moves its own sub-task; an unrelated session does not.
SUB=bbbbbbbb-1111-2222-3333-444444444444; OTHER=cccccccc-1111-2222-3333-444444444444
sql <<SQL
INSERT INTO tasks (id, project, kind, phase, created_at, updated_at, parent_id) VALUES
  ('$SUB', 'orchestra', 'feature', 'review', 1, 1, 'aaaaaaaa-1111-2222-3333-444444444444'),
  ('$OTHER', 'orchestra', 'feature', 'review', 1, 1, NULL);
INSERT INTO task_sessions (session_id, task_id, role, created_at) VALUES
  ('$SUB', '$SUB', 'orchestrator', 1), ('$OTHER', '$OTHER', 'orchestrator', 1);
SQL
for i in "$SUB" "$OTHER"; do
  mkdir -p "$T/.orchestra/sessions/${i%%-*}"
  sed "s/orch-1/${i%%-*}/; s/aaaaaaaa-1111-2222-3333-444444444444/$i/" "$T/.orchestra/sessions/orch-1/state.json" > "$T/.orchestra/sessions/${i%%-*}/state.json"
done
check "unrelated session refused" "$(CLAUDE_CODE_SESSION_ID=$OTHER "$BIN" task move done --task $SUB 2>&1 || true)" "not part of task"
check "parent refused in the loop" "$(as_orch task move done --task $SUB 2>&1 || true)" "has not approved the merge"
check "parent cannot set the mode" "$(as_orch task mode autopilot --said go --task $SUB 2>&1 || true)" "only moves and approves its sub-tasks"
"$BIN" task mode autopilot --task $SUB >/dev/null
check "parent closes the sub-task on autopilot" "$(as_orch task move done --task $SUB 2>&1 || true)" "from Review to Done"
echo "task_cli: $PASS passed, $FAIL failed"; [ "$FAIL" -eq 0 ]
