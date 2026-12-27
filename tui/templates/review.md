> status: draft; waiting_for: reviewer; round: 1

# Review: {{title}}

**Goal:** <one line, the task's original goal>

**Reviewed commit:** <full 40-character id of the PR's head you reviewed>

## Overview

<two or three lines: the feature or bug, and the PR (number and link)>

## Approach

<how the PR solves it, as read from plan.md and the diff; a diagram when the flow changed>

```text
<diagram>
```

## Issues

| Id | Severity | Status | Title |
|---|---|---|---|
| R1 | high | open | |

Severity: high (wrong result, data loss, broken flow), medium (wrong in an edge case, missing test), low (readability, naming).
Status: open, resolved, withdrawn, needs-you, accepted. `orchestra task merge` refuses until every issue is resolved, withdrawn or accepted. `accepted` is an open issue that Rohan accepted: only the orchestrator sets it, after `orchestra task accept`.
Only issues go in "Issues", each with an id, a table row and a **Status:** line. Notes, such as what was checked and is fine, go under a "## Notes" heading after it.

### R1: <title>

- **Severity:** high
- **Status:** open
- **Where it fits in the goal:** <which part of the goal it affects>
- **What is wrong:** <file:line, function; what it does now>
- **Trigger and likelihood:** <input or state that triggers it; how often>
- **Fix:** <what the fix looks like>

**Thread**

- reviewer (round 1): <the issue as raised>
- implementer (round 1): <fix with commit, or reason to disagree>

## Decision summary

Decisions made or changed during the review rounds, for Rohan at the merge approval.

| Decision | Before | After | Why |
|---|---|---|---|
| | | | |
