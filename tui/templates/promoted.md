> status: in_progress; waiting_for: none; round: 1

# {{title}}

**Goal:** the work in your brief, now on its own card: a sub-task of "{{parent}}" (task {{parent_id}}).

You were a worker of that task; orchestra made you a sub-task (`orchestra task worker promote`). Your conversation and your brief stay the same.

## What changed

- **Folder:** {{folder}}
- **Brief:** {{brief}}
- **Role:** you still do the work yourself. Leave out the usual task flow: no plan documents, no plan approval, no workers, no PR and no merge, unless your brief asks for them. The parent task does those.

{{edits}}## How to report

- {{report}}
- To ask or tell the parent's orchestrator something: `orchestra resume {{parent_session}} "<text>"`. It arrives even when that session is stopped.
- When the work is finished, also set line 1 of plan.md, the file you are reading, to `> status: done; waiting_for: none; round: 1`. Leave the card where it is: fixes may come back to you.
- When the parent says your work is merged, run `orchestra task move done`. The parent is told. If that is refused, the task is in the loop and the move needs Rohan: ask him to move the card to Done.
