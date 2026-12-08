> status: draft; waiting_for: orchestrator; round: 1

# Implementation plan: {{title}}

**Goal:** <one line, same as plan.md>

## Rules for the implementer

- Make only the edits below, in order. Do not choose between alternatives; every choice is made here.
- If an edit cannot be made as written, set the status line to `status: blocked; waiting_for: orchestrator` and write the reason under "Blocked" below.
- After each edit, run its test. After all edits, run "Verify".
- When done, set the status line to `status: done; waiting_for: orchestrator`.

## Edits

### 1. <file>: <function or item>

- **Change:** <exact change: signature, behaviour, error text, names>
- **Test:** <test name, file, what it asserts>

### 2. <file>: <function or item>

- **Change:**
- **Test:**

## Verify

Include the repo's formatter, linter and tests (for Rust: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`). Each must pass in full: no exception for findings already on main.

```bash
<exact commands, from the repo root; each must pass>
```

## Commit

- <branch and push rule for the repo; commit message written to a file and passed with `git commit -F`>

## Blocked

_none_
