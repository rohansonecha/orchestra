# orchestra

orchestra is an agent orchestration platform for coding agents. It runs Claude Code, Codex and pi sessions side by side from one terminal UI, gives each session its own git worktree, and moves work between them. You can adopt a session you started in Claude Code, switch a running session to Codex or to any model pi supports, fork it, or get a second opinion from a different model, without losing the conversation or the tool calls in it.

## What it does

- **One list for every agent.** Your orchestra sessions, plus the Claude Code, Codex and pi sessions you started elsewhere, in a list styled after Claude Code's agents view: what each one is doing, its latest reply, its agent and model, and how long ago it was active.
- **Cross-harness interoperability.** Move a session between Claude Code, Codex and pi, or between models within one of them. The conversation is rewritten into the target agent's own session format, with shell, read, write and edit tool calls carried over as real tool calls, and the target agent resumes it natively.
- **Any model through pi.** Built-in providers (Anthropic, OpenAI, OpenRouter, Gemini and more) and any OpenAI-compatible endpoint you add to `~/.pi/agent/models.json`.
- **Isolation.** Each session works in its own git worktree and branch, so sessions running in parallel never touch each other's files or your main checkout.
- **Session commands that work with any agent:** a read-only review by a different model, side questions that don't interrupt the session, recaps, recurring prompts, branching a session, and more.
- **Light on the machine.** Sessions nobody is using are stopped after 30 minutes and resume on Enter with their conversation intact.

## Quick start

```bash
curl -fsSL https://raw.githubusercontent.com/rohansonecha/orchestra/main/install.sh | bash
cd ~/code/my-repo
orchestra
```

Type what you want done and press Enter. A pi session starts in a fresh worktree of `my-repo` (start the prompt with `/claude` or `/codex` to use those agents instead). Press Enter on the session to watch it work, and press ← on an empty prompt to come back to the list.

## A walkthrough

### 1. Start orchestra in a repo

Run `orchestra` inside any git repo. It opens on the session list:

```
 orchestra  ~/code/shop-api
 1 working · 2 ready · new sessions get a worktree off origin/main

 enter opens · ← inside a session comes back here · ctrl+s switches agent/model · ? for shortcuts

 Sessions
 ● Fix flaky checkout test        Working · Running the checkout suite again with -count=5    pi · GLM-5.3      2m
 ✻ Add rate limiting to /login    Ready · Added a token bucket per IP and tests; ready for…   Claude Code      14m
 ✻ Review: Add rate limiting      Ready · 2 findings: the bucket map is never pruned, and…    Codex             9m

 ▾ Claude Code · not in orchestra — enter adopts, ctrl+f forks
 ∙ Migrate payments to v2 API     Done with the client; the webhook handler still uses v1…    ⎇ payments-v2     1d

────────────────────────────────────────────────────────────────────────────────────────────────
❯ describe a task for a new session
────────────────────────────────────────────────────────────────────────────────────────────────
  ⏵ pi (skypilot-tokens/zai-org/GLM-5.3) · / for commands · ? for shortcuts
```

The first group is your orchestra sessions. Below it are the Claude Code, Codex and pi sessions you started outside orchestra in this repo.

### 2. Talk to the project orchestrator

The board's first column, **Orchestrate**, holds one long-lived orchestrator per project. Type in the bottom bar and press Enter: a classifier picks the project from your text, on any tab, and sends it to that project's orchestrator. The orchestrator is started on the first message, in the project's repo root (the repo of its newest task, else orchestra's repo; `orchestra project repo <dir>` changes it for the next orchestrator; `orchestra project forget` stops the current one so the next message starts a new one), with the Plan phase's agent and model (the project's own, if it has one). It starts tasks with `orchestra spawn` (Investigate for questions, Plan for changes), sets their mode from what you said, tracks them with `orchestra project status`, tells you when a task needs your approval or reached Done, and passes your answers to the task's orchestrator. Each question gets one answer from one session: a question about a live task's subject or work (findings, progress, decisions) is relayed to that task's orchestrator, whose `orchestra project notify` reply the project orchestrator passes on without answering it too; a question about the board or orchestra itself, or a subject no live task owns, it answers itself. It acts on tasks of any project: projects only group the board for you. It never edits code or approves, and moves a card only when you ask.

Done is hidden: ctrl+o, or a click on the `Done 12 ▸` chip, shows it as the last column.

```text
 Projects: All  default  orchestra  gpu-manager                          Done 12 ▸
 ───────────────────────────────────────────────────────────────────────────────────
  Orchestrate (1) │ Investigate (3) │ Plan (4)  │ Implement (1) │ Test (0) │ Review (6)
  project lead    │ claude          │ opus      │ claude        │ claude   │ claude
 ─────────────────│─────────────────│───────────│───────────────│──────────│───────────
 ▸● orchestra     │ ● Why does …    │ ? Hidden  │ ● Attach …    │ —        │ …
    opus · 3 run- │                 │   columns │               │          │
    ning · 1 needs│                 │           │               │          │
 ───────────────────────────────────────────────────────────────────────────────────
 ❯ Tell an orchestrator… (the classifier picks the project)  · /task starts a task
```

A task whose plan or review waits for you shows `?` and counts in its orchestrator card's "need you". So does a session stopped at a prompt (a folder trust question, a permission prompt, a question from the agent): the card shows which one asks and what, and `orchestra project status` names the session. After 2 minutes the project's orchestrator is told, once.

Every project has a card in Orchestrate, even before its orchestrator starts. Such a card says `not started`; select it and press Enter (or click it), and your first message there starts the orchestrator.

#### Using the bottom bar

```text
 ❯ <text>                      → classifier picks the project → that project's orchestrator (started if needed)
 ❯ /task <prompt>              → a task, phase picked by the classifier or the focused column
 ❯ /task plan <prompt>         → a task in Plan
 ❯ /task !<prompt>             → a task on autopilot
 ❯ /spawn, /subtask, /model …  → unchanged slash commands
```

| You want to | Type in the bottom bar |
|---|---|
| Ask a question, start an investigation | `why do Codex sessions lose their title?` → the orchestrator starts an Investigate session |
| Get a change made | `add a dark theme to the phone page, run it yourself` → a task in Plan, on autopilot |
| Check progress | `what's waiting on me?` → it runs `orchestra project status` and answers |
| Ask about one task's work | `how's the TPU serving work going?` → it relays your words to that task; the task's orchestrator answers |
| Approve without opening the card | `approve the dark theme plan` → it passes your words to that task's orchestrator |
| Create, rename or delete a project | `create a project for the website in ~/src/web` → the default project's orchestrator runs `orchestra project create`; deleting asks you to confirm first and needs the project's tasks finished or moved; "rename web to site" runs `orchestra project rename`, and the project's orchestrator keeps its conversation |
| Skip the orchestrator | `/task plan <prompt>` |

- The status line says where the text went: `classified · sent to the orchestra orchestrator`.
- The classifier is SubQ Snap when `SUBQ_API_KEY` is set and answers, else Claude Haiku (`claude -p --model haiku`). When both fail, the text goes to the open tab's project, else `default`.
- Wrong project: tell that orchestrator "this is for gpu-manager"; it acts on it in gpu-manager itself (`orchestra spawn --project gpu-manager …`, or `orchestra project tell <task>` for an existing task).
- Talking to one task is unchanged: click its card and type in the reply box on the right.
- In the web GUI, **New task** starts a task and **Orchestrator** beside it messages the project's orchestrator.
- A message from the web GUI stays in the chat, as `Sending…`, until the agent has it. One that did not get through stays there in red as `Not delivered: <reason>`, there and in the board's chat. `~/.orchestra/logs/deliver.log` says how long each step of a delivery took, without the message's text.
- The image button in the web GUI's message box adds photos (up to 10) to the next message. The page turns them into JPEGs of at most 2000 px; they are stored in `~/.orchestra/uploads` for 30 days, and the message names each file for the agent to read. A model without image input gets only the text.
- **Resend** sends it again and **Discard** drops it; on the board, ↑ in the reply box takes it back for editing. A reason that says to check the chat first means the agent may have it already.

#### Project orchestrator vs task orchestrator

| | Task orchestrator | Project orchestrator |
|---|---|---|
| Scope | one task | its project's tasks; may act on any project's task |
| Lifetime | until the task is Done | long-lived; one per project |
| Worktree | its own branch | none; the repo root |
| Writes | plan documents, briefs | nothing in the repo |
| Starts | workers (`orchestra task worker start`) | tasks (`orchestra spawn`) |
| Moves cards | yes | only when Rohan asks, quoting him |
| Approves, starts workers | yes | no |
| Sets task mode | its own task | any task |
| Talks to Rohan about | its task | what to start, progress, approvals waiting, what finished |

### 3. Start a task

Type `/task <prompt>` and press Enter (a plain prompt goes to the project orchestrator, above). orchestra creates a worktree at `.orchestra/worktrees/<name>` on a new branch off the latest `origin/main`, starts the agent there in its own tmux session, and gives it your prompt. The new row shows **Starting**, then **Working** while the agent runs, and **Ready** when it is waiting for you.

- `/claude <prompt>` or `/codex <prompt>` starts that agent for one task; `/backend codex` makes it the default.
- `/model` opens a picker for the default agent and model of new sessions.
- A multi-line paste stays in the prompt as a `[Pasted text #1 +12 lines]` token and is sent in full. The reply box does the same. Claude Code gets your typed words as typed and your pastes as pasted; text sent with the CLI (`orchestra send`, `resume`, `project tell`) counts as pasted.
- Claude Code's plugin recommendations are off in the sessions orchestra starts, and orchestra answers "Not now" if one still appears; your own Claude Code sessions keep them. To use a plugin from the official marketplace, install it from a normal terminal: sessions started or restarted after that load it.

### 4. Watch and steer a session

Press Enter on a session to open it full screen. It looks exactly like the agent on its own, and you talk to it as usual. Press ← on an empty prompt to come back to the list; the session keeps running. Scroll with the mouse wheel, and start typing to jump back to the prompt.

### 5. Pick up work from another agent

Select a session under "Claude Code · not in orchestra" (or Codex, or pi) and press Enter. It resumes in its own agent and its own directory, and is now one of your sessions. Press Ctrl+F instead to pick any agent or model (Claude Code, Codex, or any pi model) and fork a copy into a new worktree started from the commit the original is on. You continue the same conversation on another model while the original stays untouched. Ctrl+F also works on any of your own sessions: it makes a branch of the session, with its conversation and uncommitted work, running on the agent or model you pick.

### 6. Move a session to another agent or model

Select a session and press Ctrl+S:

```
  Switch Add rate limiting to /login
  Moves this conversation to another agent or model. History and tool calls carry over.
  ❯ 1. Claude Code ✔                          its default model
    2. Claude Code · opus                     Anthropic's most capable everyday model
    3. Claude Code · sonnet                   faster, cheaper
    4. Codex                                  its default model
    5. pi · deepseek-ai/DeepSeek-V4.1-Flash    skypilot-tokens · 1.0M context
    6. pi · zai-org/GLM-5.3                    skypilot-tokens · 1.0M context
```

Pick one (number keys work, and typing filters the list). The row shows **Switching** for a moment, then the session continues in the new agent with its whole conversation: what you asked, what the agent did, which commands it ran and what they printed. If you later switch back, the first agent gets its own original transcript back, plus only the turns that happened since.

### 7. Ask without interrupting, or get a second opinion

- `/btw what did the last test run print?` answers from a copy of the session's conversation and leaves the session alone.
- `/recap` gives a one-line summary of where a session stands.
- `/code-review` starts a separate, read-only reviewer on the session's worktree using your default agent. Codex or a pi model can review work Claude Code did, or the other way round.

### 8. Branch, repeat, clean up

- `/spawn plan look into the flaky upgrade test` starts a new task from the selected session in the same Kanban project. `/subtask` does the same but links the new task under the selected one, so its card shows `↳ <parent>` and the parent shows how many sub-tasks it has. A leading phase word (a phase key or alias, e.g. `impl`) picks the column; Plan is the default. Before starting, orchestra asks a side model to pull the context the new task needs out of the parent conversation, and adds a pointer to the parent's transcript.
- Agents can do the same from inside a session with `orchestra spawn`, so you can say "start a plan session for each of these issues" and keep working. A prompt can be up to 128 KB; put longer text in a file and name it in the prompt.
- Each card is a task with its own id. The session that plans it is the task's orchestrator; workers it starts (implementer, tester, reviewer) are listed under Sessions with their role and shown on the card with their status, e.g. `· ● implementer`. Moving a card never switches its model: a phase's default model is the model its worker starts on. The task's documents live in `~/.orchestra/tasks/<task id>/`.
- **Tasks driven by an orchestrator.** The session that plans a task is its orchestrator. It writes `plan.md`, `impl-plan.md` and `test-plan.md` in `~/.orchestra/tasks/<task id>/`, stops for your approval, then moves the card with `orchestra task move` and starts worker sessions (implementer, tester, reviewer) briefed only by those documents. `orchestra task worker start` reuses the role's agent across rounds: a running one is sent the new brief, a stopped one is resumed with its conversation and sent it (if its agent exits three times in a row, a new agent starts without that conversation, and the command says so); `--parallel` starts a second agent of the role as a sub-task with its own card, worktree and branch (`--same-card` keeps it on the task's card, in its folder), named on the board by `--title` or its brief's file name; the status line of its own brief is watched like those of the four documents. A worker is stopped once the task has moved past its phase, its document says done, no document is waiting for it, and it is idle (not on a question, not open in tmux, no `/loop`); it stays listed and can be resumed. The orchestrator stops again before merging, and after the merge moves the card to **Done**; orchestra refuses that move until you have approved the merge. A move into a phase that has its own approval needs only that one, so a small fix made straight from Investigate reaches Done with only your merge approval; a move into a phase without one (e.g. Investigate to Test) still needs every approval it passes. At Done, orchestra stops the task's workers; about two minutes later, once the orchestrator is idle, it stops the orchestrator too, fetches the base branch, and removes the task's worktrees. Uncommitted work is first committed to the worktree's branch; merged branches are deleted and unmerged ones kept, so nothing is lost. A message to the chat of a Done task, or Enter on it, makes its worktree again at the same path, from the kept branch, or from the base when the branch was merged, and the conversation goes on; the chat says which. It is removed again once none of the task's sessions runs, at the earliest an hour after it was made. Everything is logged in `~/.orchestra/logs/cleanup.log`. Moving a card out of Done wakes its orchestrator. No records are deleted. Moving a card yourself counts as approval and tells the orchestrator. When you ask a task's orchestrator or any project orchestrator to move a card ("move this task to done"), it runs one command, `orchestra task move <phase> [--task <id>] --said "<your words>"`: the move records your words as your approval for every gate it passes, like a card you move yourself, so no separate `orchestra task approve` is needed. In the loop, a task's orchestrator can approve or pass a gate only by quoting, in full, a message you sent to that task from the board, the phone, `orchestra project tell` or a project orchestrator; each message counts once per approval point, a chat message for 7 days, and one that failed or that you took back does not count. Anything else is refused, and so is text you typed straight into its terminal, which orchestra does not record. A project orchestrator refuses to move a card without `--said`; a task orchestrator without `--said` still needs a recorded approval for each gate (or autopilot). You can also type into a worker directly. When you correct any session of the task, in any phase, that session records it with `orchestra task feedback add` and proposes how to make it the default next time (a CI check, a test, a template or instruction change). Agents test orchestra against a temporary HOME (`HOME=$(mktemp -d)`), not your `~/.orchestra`; when a test needs real sessions, the agent moves each test task it created to Done, stops its other test sessions, deletes any test project, and lists them in its report.
- **A worker becomes a sub-task.** `orchestra task worker promote <session>` gives a worker its own card under its task. The agent restarts in its own worktree and branch and goes on with the same conversation (a turn in progress is cut short); commits come along, uncommitted edits stay in the shared folder and the agent moves its own. Its brief still reports to the parent's orchestrator, which is also told when any sub-task reaches Done. A worker on a Sailbox keeps its box, and its new worktree has its uncommitted edits too. Not for Codex workers.
- **In the loop or autopilot.** Each task has a mode. In the loop (the default), the orchestrator stops and asks you at the two approval points. On autopilot it passes them itself: it tells you in one line, merges, and moves the card to Done; `orchestra task move` records each approval as "autopilot" with the words that set it. `orchestra task approve` does the same on autopilot and ignores its `--said`; in the loop it accepts only a message you sent. It merges with `orchestra task merge <pr> --head <commit>`, which refuses unless the task is on autopilot, every case in test-plan.md passed or was accepted by you, review.md is finished with every issue settled or accepted by you, the PR comes from one of the task's worktrees and is still at the commit review.md names as reviewed, it targets the repo's default branch, and CI passed. Orchestra starts Claude Code orchestrators with a permission rule for only that command, so auto mode does not stop an autopilot merge; in the loop the command refuses. A failed case or an open issue passes as `accepted` only after `orchestra task accept <test-plan|review> <case or issue id> --said "<your words>"`: on autopilot too, the words must be a whole message you sent since the task last entered Test (or Review), a message counts for one such command, and a case whose Result changes needs a new answer. The merge output and `orchestra task status` list what you accepted, with your words and the date. A task's orchestrator may also move and approve its sub-tasks (and theirs) with `--task <id>`, by the same rules: the sub-task's own mode decides, and in the loop it needs a message you sent to the sub-task or to the parent task. Autopilot still stops before anything irreversible or outside the repo, and when a worker is blocked twice. Switch a task by clicking the mode chip at the right of the chat's second line (`◉ in the loop` / `⏵⏵ autopilot`), by telling the orchestrator ("run it on your own"), or with `orchestra task mode loop|autopilot`. Start a task on autopilot with a leading `!` in the board prompt or `orchestra spawn --autopilot`. `orchestra task mode --project <name> autopilot` makes it a project's default for new tasks; after you approve three plans in a row in a project without feedback, the orchestrator suggests it. Cards on autopilot show `⏵⏵`.
- **One model for a whole task.** `orchestra spawn --model pi:<provider>/<model> <prompt>` or `/task --model claude:opus <prompt>` runs a task's orchestrator and all its workers on that model. `orchestra task model <target>` sets it for an existing task, `orchestra task model none` goes back to each phase's model, and `orchestra task model` shows it; the card shows `◆` at the start of its second line, before the project and model, e.g. `◆ smoke · pi:DeepSeek-V4.1-Flash-1214`; when the orchestrator runs on another model, it shows both, e.g. `◆ smoke · cc:opus · task pi:DeepSeek-V4.1-Flash-1214`. A session starts on the first of these that is set: `orchestra task worker start --model`, the task's model, the project's model for the phase, the phase's model, the default. Sessions already running keep their model, also when a worker gets another brief: start a new one with `--parallel` (a sub-task with its own card; `--same-card` keeps it on this one), or change one with `/switch`. pi asks once to trust a repo that has a `.pi/` folder; orchestra shows it as a question on the card. Choose "Trust parent folder" on the worktrees folder to cover later tasks too.
- Phases are data: `orchestra phase list|add|rename|move|set|delete` (or `/phase …` in the TUI) edits them. Each phase has a key that tasks store, a label you can rename, and attributes: the approval needed to enter it, the worker role that works in it, which work kinds are routed to it, a classifier hint, aliases and a default model.
- **A project's own model for a phase.** `orchestra project model plan claude:opus --project web` makes new Plan sessions of the project `web`, its orchestrator too, start on that model; other projects keep the phase's. `orchestra project model plan none --project web` goes back to the phase's model, and `orchestra project model --project web` shows what each phase starts on and where that is set. You can also set it on the project's page in the web GUI, or on the board: open the project's tab and click the model in a column's header (`◆` marks the project's own; on the All tab the click sets the model of all projects). Running sessions keep their model. Renaming a project keeps its models; in a merge, those of the renamed project replace the other's for the same phase; deleting a project deletes them.
- **Watching a task.** The board's right-hand panel shows the chat with the selected task's orchestrator. Clicking a card puts the cursor in the orchestrator's reply box. The chat shows your messages and the agent's text, not its tool calls; while the agent works, the line at the bottom names its current step and counts the turn's steps, e.g. `⠋ Running: cargo test · 7 steps` or `Thinking… · 7 steps`. The × at the top right of the chat hides the panel so the board takes the full width (in the focus view it goes back to the board); clicking a card, replying, or opening the documents brings the panel back. The × on the document viewer closes it. When the task has workers, an agents line lists them (orchestrator first, then implementer, tester, reviewer, each with its status); a click, or ↑↓ in an empty reply box, picks the agent the chat shows, and replies, Esc to interrupt, and Enter to open go to that agent, so you can redirect a worker without the orchestrator. Above the agents line, a docs line lists the four documents, each named after its role's phase (`plan`, `implementation`, `testing`, `review` by default; renaming a phase renames its tab; dim until written). Ctrl+D (on the board or in the reply box) opens the document viewer next to the chat (below it when the panel is narrower than 70 columns); a task with no documents yet keeps it closed. `<` `>` on the board, or Tab and Shift+Tab in the reply box, step through the documents and wrap around; from closed, Tab opens the first document and Shift+Tab the last. They never close the viewer; only Esc does. A click on a tab works too. Esc in the reply box interrupts the agent the chat shows while it is working (and sends any queued messages), as Esc does in the agent's own terminal. The cursor stays in the reply box, and another Esc within 5 seconds does nothing; Ctrl+G leaves the box at any time (it closes an open document viewer first). When the agent is idle, Esc closes an open document viewer, and the next Esc goes back to the board's prompt. To close the viewer without interrupting a working agent, press Shift+→ (or click the document) and then Esc. Shift+→ (or a click in the document) moves keyboard focus into the viewer: ↑↓ and PgUp PgDn scroll, Tab steps, Shift+← goes back to the chat, and Esc closes the viewer. Ctrl+F opens the selected task full screen: the chat on the left, the documents on the right. Forking a task is not on the board for now; Ctrl+F forks only in the Sessions list. Documents reload when their file changes, tables are laid out, and code blocks are cut at the edge, not wrapped, so text diagrams stay readable. The mouse wheel scrolls the pane or board column under it. A column with more cards than fit says how many are hidden, e.g. `↑ 3 more` and `↓ 4 more`; a `▸` on that line means the selected card is on that side. On the board (not in the reply box), ↑↓ bring the selected card into view, and Shift+↑ Shift+↓ move the selection by a screenful. Esc returns to the board. Cards show one entry per role with its status, e.g. `· ● implementer · ∙ tester ×2`, and the card's own glyph covers the whole task: yellow while any of its sessions works, ◆ while any asks a question.
- `/branch` forks a session into a new one: a copy of its conversation, and a new worktree with its uncommitted work, so you can try another approach.
- `/loop 10m check CI and fix failures` resends a prompt whenever the session is idle; `/loop stop` ends it.
- Ctrl+P pins a session, yours or one from outside orchestra, to a Pinned group at the top of the list; Ctrl+P again unpins it. An outside session stays pinned after you adopt it.
- Ctrl+R renames a session. Ctrl+X twice deletes it along with its worktree and branch; you are told first if it has uncommitted work. On an Orchestrate card, Ctrl+R renames the project.
- `orchestra rename <old> <new>` also renames the session's worktree and branch. The conversation continues at the next start.
- Sessions you haven't used for 30 minutes are stopped to free memory and CPU. They stay in the list as **Stopped**, and Enter resumes them where they left off.

## How cross-harness interoperability works

Each session runs one agent through that agent's own CLI (`pi`, `claude` or `codex`), with its own login and provider. orchestra never sits between an agent and its model. Each agent keeps its own transcript, and that file is the source of truth.

- **Changing the model within one agent** restarts the agent on its own transcript with the new model (`pi --continue --model …`, `claude --resume <id> --model …`, `codex resume <id> -m …`). Nothing is converted, because each agent knows how to replay its own history to another model.
- **A message being typed goes first.** A switch waits up to a minute for a message that is being typed into the old agent, and says so.
- **Queued messages are answered by the new agent.** On a switch to another agent the messages in Claude Code's queue are sent to the new agent as soon as it runs; queued commands such as `/compact` are listed as not run. Messages that wait in a busy pi or Codex are kept too: orchestra compares what it typed with the agent's conversation, and gives what is missing to the agent that runs next. Text typed straight into pi or Codex in tmux is not covered. If you switch again before the answer is complete, or because it ended in an error, the next agent is asked to give it.
- **Moving to another agent** converts the conversation. orchestra reads the transcript into one neutral form and maps the four tools every agent has (run a shell command, read, write and edit a file) to the target's own tool names and arguments. Every other tool call is kept as text describing the call. It then makes sure every call has its result and that turns alternate correctly, fits the history to the target model's context window, writes it in the target's own session format, and resumes it there. Codex receives text only, because its tool calls are small JavaScript programs.
- **Going back** to an agent the session used before restores that agent's own transcript and appends only what happened since, so a session that moves back and forth doesn't degrade.

| Carries over | Doesn't carry over |
|---|---|
| Every message, in order | The model's hidden reasoning (signed or encrypted by each provider) |
| Shell, read, write and edit calls, as real tool calls | Codex's compaction summaries (encrypted) |
| Every other tool call, as text | The middle of very long tool output (the start and end are kept) |
| Tool output | Images (replaced by a placeholder) |
| Claude Code's compaction summaries | |

[docs/switching-agents.md](docs/switching-agents.md) explains each of these, why it is hard, and how it is handled. `orchestra roi` measures it on your own transcripts: the share of tool calls a switch keeps as real tool calls, by week and by agent, what each of your switches carried, and the most common calls that fall back to text.

## Reference

### Keys

| Key | Action |
|---|---|
| ↑ / ↓ | Move through the list |
| Enter | Open the selected session, adopt an outside one, or resume a stopped one |
| ← (inside a session, on an empty prompt) | Back to the list |
| Ctrl+S | Switch the selected session to another agent or model |
| Ctrl+F | Fork the selected session to another agent or model (yours or one not in orchestra) |
| Ctrl+P | Pin the selected session to the Pinned group at the top, or unpin it |
| Ctrl+R | Rename the selected session; on an Orchestrate card, its project |
| Ctrl+X twice | Delete the selected session |
| Ctrl+O on the board, or a click on the `Done 12 ▸` chip | Show or hide hidden columns (Done) |
| Enter with text in the bottom bar | Send it to the project orchestrator the classifier picks |
| ← / → on a group heading | Collapse or expand the group (remembered) |
| / | Commands, with completions (Tab completes) |
| ? on an empty prompt | Shortcuts |
| Esc | Clear the prompt |
| Tab | Kanban board |
| Ctrl+C | Quit |

Letters always go into the prompt; shortcuts use Ctrl. The prompt has the usual editing keys: Option+Delete, Ctrl+W or Ctrl+Backspace delete a word; Cmd+Delete or Ctrl+U clear the whole text; Ctrl+K deletes to the end; Ctrl+A / Ctrl+E or Home / End jump; Option or Ctrl with ← / → move by word. iTerm2 sends nothing for Cmd+Delete until you map ⌘⌫ to Send Hex Codes `0x15` (Profiles → Keys → Key Mappings). The same keys work inside a session opened from the board: Option+Delete and Ctrl+Delete delete a word, Cmd+Delete clears the agent's input. Orchestra binds these keys in tmux's root table for the whole tmux server: Left, Ctrl+C, Ctrl+H, Ctrl+U, Ctrl+_, Ctrl+/, and Backspace, Space, Tab and Enter with Shift or Ctrl where needed. They replace your own bindings of those keys; outside orchestra's sessions the key goes to the program, except Ctrl+C, which detaches there too.

### Commands

| Command | What it does |
|---|---|
| `/task [!] [--model M] [phase] <prompt>` | Start a task directly instead of telling a project orchestrator; `!` = autopilot; `--model` runs the whole task on that model |
| `/claude`, `/codex`, `/pi <prompt>` | Start a session on that agent |
| `/background <prompt>` | Start a session without opening it |
| `/backend <pi\|claude\|codex>` | Default agent for new sessions |
| `/model [name]` | Default model for new sessions (no name opens the picker; `-` resets) |
| `/switch [target]` | Move the selected session to another agent or model (no target opens the picker); in the reply box, the agent the chat shows. Targets look like `claude`, `claude:opus`, `codex`, `pi:<provider>/<model>` or a pi model name |
| `/code-review [target]` | A separate, read-only reviewer on the selected session's worktree, using your default agent |
| `/simplify` | Ask the session to clean up its own changes and apply the fixes |
| `/autofix-pr [pr]` | Ask the session to fix its PR's failing checks and review comments, then push |
| `/loop [5m] <prompt>` | Resend a prompt whenever the session is idle (`↻` in the list); `/loop stop` ends it |
| `/branch [name]` | Fork the session: its conversation, and a new worktree with its uncommitted work |
| `/btw <question>` | A side question answered from a copy of the session's conversation |
| `/spawn [--model M] [phase] <prompt>` | Start a follow-up task from the selected session, in its project, with context from its conversation |
| `/subtask [--model M] [phase] <prompt>` | Like `/spawn`, but the new task is a sub-task of the selected Kanban task |
| `/recap` | A one-line recap of the session |
| `/rename <name>` | Rename the selected session |
| `/suspend` | Stop the selected session now to free resources; Enter resumes it |
| `/import`, `/import all` | Jump to outside sessions; show them from every directory |
| `/theme <light\|dark>` | Colors for orchestra and new pi sessions |
| `/report <what went wrong>` | Save the screen (with styles), the last frames, sessions and logs to `~/.orchestra/bugs/<time>/` and send it to the project's orchestrator |
| `/issue <what went wrong>` | Draft a GitHub issue for orchestra; Enter files it (publicly), Esc cancels |

On the command line: `orchestra spawn [--sub] [--phase P] [--project P] [--repo DIR] [--no-repo] [--remote|--local] [--autopilot|--loop [--said TEXT]] [--model M] <prompt>` (start a task from the session it runs in; `--loop` and `--autopilot` set its mode instead of the project default, `--said` records your words that asked for it; `--model` runs the whole task on one model; see `orchestra spawn --help`; a task with no git repo is refused unless `--no-repo` is given; `--remote` runs the agent on its own [Sailbox](#agents-on-sailboxes)), `orchestra remote list|wake|sleep|save|end|sweep` (the Sailboxes of remote sessions), `orchestra project status|start|notify|tell|repo|model|forget|create|rename|delete` (talk to a project's orchestrator; `create <name> [--repo DIR]`, `rename <old> <new> [--merge]` and `delete <name>` add, rename and remove projects; see `orchestra project --help`), `orchestra task status|goal|list|move|approve|accept|merge|mode|model|doc|parent-commit|worker start|promote|feedback` (drive the Kanban task the session belongs to; see `orchestra task --help`), `orchestra phase list|add|rename|move|set|delete` (edit the board's phases; `orchestra phase set <phase> hidden yes|no` hides a column; see `orchestra phase --help`), `orchestra artifact publish|list|open|logs|delete` (a page or small app on a Sailbox of its own, behind a private link; it ends with its task; needs `SAIL_API_KEY` in `~/.orchestra/env`; see `orchestra artifact --help`), `orchestra space list|add|remove` (apps on this machine that open as pages in the web GUI; `add <name> <address> [--icon E]`), `orchestra models [refresh [--dry-run]]` (show or run the sync of Sail's model list), `orchestra send <session> <text>` (type a message into a session and submit it), `orchestra resume <session> [text]` (restart a stopped session, such as an orchestrator stopped for being idle, on its own transcript, then send it the text), `orchestra interrupt <session>` (stop the agent's current turn and send the messages queued for it now), `orchestra roi` (the interoperability report), `orchestra rename <old> <new>` (also renames the tmux session, worktree and branch), `orchestra cargo-trim [--repo DIR] [--cap MIB]` (trims the build folder that worktrees share, see [Worktrees](#worktrees)), `orchestra tmux-setup` (reapplies orchestra's tmux settings to a running tmux server) and `orchestra upgrade`. Every command prints its usage with `--help` and then does nothing else.

### Worktrees

Worktrees follow the layout Claude Code uses for `.claude/worktrees/`:

```
<repo>/.orchestra/worktrees/<name>/    branch worktree-<name>
```

- The repo is the git repo containing the directory you run `orchestra` from; from inside a worktree, it is the main checkout. Outside a git repo, orchestra uses `ORCHESTRA_WORK_REPO` from the environment or `~/.orchestra/env`. With neither, plain sessions and quick questions run in the launch directory without a worktree; a task uses its project's repo, and is refused when there is none.
- New worktrees branch from `origin/<default-branch>` (detected from the remote, not assumed) after a `git fetch`. Your main checkout is never pulled or switched, so it can be dirty or on a feature branch.
- `.orchestra/` is added to the repo's `.git/info/exclude`, so worktrees never show up in `git status`.
- Gitignored files listed in a `.worktreeinclude` file at the repo root (for example `.env`) are copied into each new worktree. The format is the same as Claude Code's.
- Agent sessions in orchestra worktrees, a task's workers included, share compiled dependencies in `<repo>/.orchestra/cargo-cache`, so each is compiled once. The crates of the workspace itself get their own outputs per worktree, so a worktree never runs another's code.
- `<repo>/.orchestra/bin/cargo`, first on the PATH of those sessions, keeps them apart. In a worktree, cargo run without it is refused: your own shell, a session started before the update, or a login shell (`bash -l`), which can drop it from PATH (Codex may run commands that way). Use `<repo>/.orchestra/bin/cargo` there.
- Also refused: a path dependency or a workspace member outside the workspace's folder. Build with `CARGO_BUILD_BUILD_DIR="$PWD/target" cargo ...`.
- A program started by cargo that runs the real cargo by its full path (`$CARGO`, `~/.cargo/bin/cargo`) on another workspace can get the first one's output: it must run `cargo` from PATH.
- A cargo alias of your own that builds another workspace, or `cargo -Zscript` on another worktree's manifest, can get the wrong worktree's output: the launcher does not see what an alias stands for. Ordinary aliases such as `t = "test"` are fine.
- A `rustc-wrapper` from a cargo config file is not used in worktrees: set `RUSTC_WRAPPER` in `~/.orchestra/env` to keep it.
- `CARGO_TARGET_TMPDIR` is one folder for all worktrees: integration tests that write fixed file names there can clash.
- Every minute orchestra trims the shared folder: outputs of worktrees that no longer exist go, and above 4 GiB those of the worktrees unused for longest, then the oldest dependencies (only while no cargo runs in the repo's worktrees). Outputs that a running cargo or its tests may use stay. Trim by hand with `orchestra cargo-trim [--repo DIR] [--cap MIB]`.
- Deleting a session removes its worktree and branch, and the confirmation tells you first if it has uncommitted files or commits not on the base branch. Deleting an adopted session only stops it; its directory and its Claude Code or Codex transcript are left alone.

### Agents on Sailboxes

An agent can run on a [Sailbox](https://docs.sailresearch.com), a cloud machine of its own, instead of on this one:

```
orchestra spawn --remote "Fix the flaky upload test"
orchestra task worker start --role tester --brief test-plan.md --remote
```

It needs `SAIL_API_KEY` in `~/.orchestra/env` and a git repo, and works for Claude Code and pi. A worker runs where its orchestrator runs unless you pass `--remote` or `--local`.

The session behaves like a local one: the same pane, board, messages, approvals and phone page. Paths in the box are the same as here. Around it:

- **Work comes back by itself.** Commits, uncommitted and untracked files arrive in the session's worktree after every turn, and before a document or an `orchestra task` command of the agent takes effect. Files you change here are sent before the next message; an agent that is at work gets them with its next message after the turn.
- **When both sides changed, nothing is overwritten.** The agent is given your version to merge in its box, and its own is also kept here under `refs/orchestra/remote/<id>/` until then. When it commits a file that is ignored here and exists with other content, yours stays, its work waits in the same place, and the agent is asked to take the file out of its commits.
- **Branches and stashes come along.** A branch the agent makes is a branch here too, unless that name is taken. All of them, and the stashes, are under `refs/orchestra/remote/<id>/heads/` and `stash/`, and a new box of the session gets them back.
- **It sleeps while it waits.** A minute after the agent stopped to wait, its box sleeps, and a message, a key in the pane or an answer to its question wakes it within a few seconds. Looking at the board or the pane does not. While the agent has not reacted to typed text, for example because it hangs, the box stays awake for up to 5 minutes. When its pane is gone, `orchestra watch` puts the box to sleep once the agent has been quiet for two minutes; a box whose setup was cut short ends instead. The row, the card and `orchestra task status` show `☁ asleep · $0.12`; the cost is Sail's estimate and lags a few minutes.
- **It ends with the task.** Moving a task to Done, or deleting the session, saves the work and ends the box; no board needs to be open. At Done the box ends in the cleanup of the task, two minutes after the move at the earliest: that waits for workers that are mid-turn, on a question, in a /loop or running background work, for up to 30 minutes each, and for a session you have open in tmux until you close it. A session whose box could not be filled is cleaned up too, although it never got its last notices. The last messages and documents of an agent whose pane is gone are fetched first. You can take up the chat of a Done task again: its worktree is made again, and it gets a new box, which ends when it has slept for an hour. `orchestra watch` also ends boxes of this machine that no session uses. A box that is lost is replaced, with the work and the conversation as they were at the last save.
- **`orchestra watch` looks after boxes**: it reads costs, renews tokens, and ends what nobody uses. Seconds after the last box ended it removes orchestra's tokens and egress policies from Sail, and tries again until Sail's own lists no longer show them; `~/.orchestra/logs/watch.log` says when. `orchestra spawn --remote`, `orchestra remote` and `orchestra task` start it, like the board and `orchestra serve`.
- **A copy runs where the original runs.** `/branch`, a fork, `/spawn` and `/subtask` of a session on a Sailbox start one on its own Sailbox, with the work so far.

| A box | |
|---|---|
| holds | the repo with its history, the session's transcript, its task's documents and the brief its parent task gave it, your skills and `CLAUDE.md` |
| can use, but not read | the Claude token, only for `api.anthropic.com`; the GitHub token, only for the session's own repo; for pi, the Sail key, only for models. Sail adds them to requests on their way out, and the box sees placeholders |
| never gets | `~/.orchestra/env`, ignored files (also those in `.worktreeinclude`), other tasks' documents, the Claude refresh token |
| can ask this machine | `orchestra task` for its own task, `orchestra project notify` and `orchestra project ask`; anything else, such as `orchestra spawn` or `orchestra artifact`, is refused |

Outbound internet is open, and an agent can push to its own repo and use your Claude subscription while its box lives.

**Tools.** A new box has git, gh, node and python. To install more, write `~/.orchestra/remote-setup.sh` for every box, or `~/.orchestra/remote-setup/<repo directory name>.sh` for one repo; they run in the worktree of a new box, for at most 10 minutes each. For Rust:

```bash
curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal -c clippy,rustfmt
ln -sf ~/.cargo/bin/* /usr/local/bin/
```

**Settings**, under `remote` in `~/.orchestra/config.json`, with their defaults:

| Key | Default | What it does |
|---|---|---|
| `projects` | `[]` | New tasks of these projects run on Sailboxes unless you pass `--local` |
| `vcpus`, `memory_gib`, `disk_gib` | 4, 8, 32 | Limits of a new box; you pay for what it uses |
| `sleep_after_secs` | 60 | How long an agent waits before its box sleeps (at least 20) |
| `github` | `"repo"` | `"none"` gives boxes no use of the GitHub token |

`orchestra remote list` shows every box and, when none is left, what of orchestra's is still at Sail; `wake`, `sleep`, `save` and `end <session>` act on one, and `sweep` ends unused ones now and, when no box is left, also removes that.

**Limits.** No Codex. An agent on a Sailbox cannot publish artifacts (`orchestra artifact`), and an orchestrator on one cannot start tasks with `orchestra spawn`; it can start and promote workers, and an extra worker gets its own card. In the web GUI, a question of a remote agent is read from its screen, so a long command in its card can be cut. The agent's own timers stop while its box sleeps; `/loop` runs here and wakes it. GitHub's GraphQL API is refused, and with it `gh pr create`; agents are told to use the REST API.

### Sessions from outside orchestra

The list shows Claude Code sessions (`~/.claude/projects/`), Codex sessions (`~/.codex/sessions/`) and pi sessions (`~/.pi/agent/sessions/`, plus orchestra's own pi conversations that no session tracks) whose directory is inside the current repo, including its worktrees. Titles come from the agent (Claude Code's `/rename` or generated title, Codex's thread name), falling back to the first prompt. Subagent and reviewer threads are skipped. Enter adopts a session in its own agent, and a `●` marks the ones already open in orchestra.

### Stopped and idle sessions

A session whose tmux session is gone (tmux restarted, or the machine rebooted) stays in the list as **Stopped**, and so does one stopped for being idle. Enter resumes it: its agent starts again on its own conversation (`pi --continue`, `claude --resume`, `codex resume`) in the same directory. Only the running process and its screen are lost; the conversation, the worktree and the session's settings are kept.

`orchestra watch` stops a session after 30 minutes when it is not open in tmux or in the web GUI, not working, not waiting on a question, has no `/loop`, and has written nothing to its conversation; no board needs to be open. A session on a Sailbox is not stopped; its box sleeps. A session whose last turn ended in an API error shows as **Failing**, with the error, on the board, the phone and in `orchestra task status`; it is not stopped for being idle, and after 2 minutes the project's orchestrator is told. `/suspend` stops one right away. Stopping or switching a Codex session also ends its turn, its commands and its subagents in Codex's background server. A stopped task says so in the board's right-hand panel. Starting to type a reply restarts its agent, and the reply shows as sending until the agent takes it. An agent that exits as soon as it is restarted, for example while Claude Code updates itself, is tried three times; `~/.orchestra/logs/resume.log` keeps its last screen each time. Replies sent while an agent is working wait in its queue; Esc in the reply box stops the agent's turn and sends them now (the cursor stays in the reply box; Ctrl+G leaves it). A message still in Claude Code's queue when its agent ends is sent again when the chat starts again. Set `"suspend_after_minutes"` in `~/.orchestra/config.json` to change the limit (`0` turns it off). Claude Code's own background sessions are managed by Claude Code, not orchestra.

`orchestra watch` runs in the tmux session `orchestra-watch` (the TUI, `orchestra serve` and `orchestra task` start it). Every 5 seconds it reads each open task's documents; when a status line waits on a role (`waiting_for: <role>`, or `blocked` for the orchestrator), it resumes that role's session if stopped and sends it an `[orchestra]` notice. If that session never starts a turn, it sends one reminder after 10 idle minutes, then marks the card stuck. It logs to `~/.orchestra/logs/watch.log`. Once a day it also updates Sail's model list (see Models and providers), and it ends the artifacts, with their Sailboxes, of tasks that are Done or deleted. Every 15 seconds it stops the finished workers of open tasks, stops idle sessions (see `~/.orchestra/logs/suspend.log`) and cleans up a task that is Done (see `~/.orchestra/logs/cleanup.log`), so none of these needs an open board. The cleanup of a Done task waits for workers that are mid-turn, on a question, in a /loop or running background work, for up to 30 minutes, and for a session you have open in tmux until you close it; then uncommitted work is committed to the branch and the worktree is removed; one made again for a message to a Done task goes once none of its sessions runs, at the earliest an hour after it was made. A document waiting for you (`waiting_for: rohan`) is not sent to any session: the task's orchestrator runs `orchestra project notify` at each approval point, the project orchestrator tells you, and the card counts in its lead's "need you". When a project orchestrator relays your words with `orchestra project tell`, the task's orchestrator owes a `notify`; if it goes quiet for 60 seconds without one, `orchestra watch` sends the project orchestrator its last message instead.
A session that a document of its open task waits on is never stopped as idle.

On Linux, `orchestra watch` also gives the commands agents run (builds, tests) the kernel's idle CPU priority within about a second, in every session, running ones included. They use all free CPU time but yield to the TUI, the phone server and the agents' chats. The priority is inherited, so a server that an agent leaves running from its shell keeps it: start long-lived servers in tmux, or put one back with `chrt -a -o -p 0 <pid>` (needs root). Where `sysctl kernel.sched_autogroup_enabled` prints 1, set it to 0, or the kernel gives each command its own share of the CPU regardless of priority. It does not limit memory.

### Look and feel

- Sessions look like the agent on its own: no tmux status bar, the mouse wheel scrolls the conversation, a click returns to the prompt, and typing after scrolling jumps back to the prompt. With tmux 3.6 or newer, copy mode's position counter and cursor are hidden too.
- Links open with Cmd+click (Ctrl+click on Linux and Windows), including links the agent shows as text such as "PR #5", which tmux passes on as terminal hyperlinks.
- pi is set up to look like Claude Code. `pi/extensions/claude-look.ts` draws tool calls as `● Bash(command)` with a status-colored dot and gray, collapsed output under `⎿`. The `orchestra-light` and `orchestra-dark` themes use Claude Code's palettes, reasoning is hidden, and the startup notices are off. `install.sh` installs all of this, `/theme` switches orchestra and pi together, and a running pi session picks changes up with `/reload`.
- **Copying text:** drag over it with the mouse, in agent sessions and in orchestra's own board and list. On release it is sent to your clipboard through the terminal's clipboard support (OSC 52). iTerm2 needs Settings → General → Selection → "Applications in terminal may access clipboard". macOS Terminal.app and browser terminals such as code-server usually block it. There, use the terminal's own selection instead: Option+drag on a Mac (in VS Code, with `terminal.integrated.macOptionClickForcesSelection` on) or Shift+drag elsewhere, and turn on `terminal.integrated.copyOnSelection` to copy on release. On the board a drag stays inside the pane it started in (a board column, the conversation or the document), and the highlight stays until the next click or key. If orchestra runs inside a tmux server it did not set up, run `tmux set -s set-clipboard on` there.

### Renaming

Sessions are listed by a readable name: the title Claude Code or Codex gave an adopted session, or else the first line of the prompt. Ctrl+R or `/rename <name>` changes only the name shown, which is safe while the agent is working; an empty name goes back to the default. `orchestra rename <old> <new>` on the command line also renames the tmux session, the worktree directory and branch, and the state directory.

## Web GUI (laptop and phone)

`orchestra serve 127.0.0.1:8420` serves it; `tailscale serve --bg --https=8443 http://127.0.0.1:8420` puts it on your tailnet with HTTPS. Open the address `orchestra web` prints. On an iPhone: Safari, Share, **Add to Home Screen**.

- **Who gets in:** the Tailscale account this machine belongs to, without a password. Anyone else, and any other way in, needs the token from `orchestra web token` (`--new` replaces it and ends every sign-in made with the old one; Tailscale accounts stay in, so remove a lost phone from your tailnet as well). `web_users` in `~/.orchestra/config.json` names other Tailscale accounts instead.
- **Sidebar:** New task, Search, Spaces, Board. **Spaces** opens the page of spaces; its arrow folds the list under it, and with a space open the folded row is highlighted. **Needs you** shows only when an approval or a question waits. **Projects** opens the list of projects, and each project its orchestrator and tasks; this browser remembers what is open, the list of spaces too. A closed project shows how many open tasks it has, and a dot when one waits for you. A task is one row, with a number when it or something in it waits for you; its sub-tasks show under it while you are in it, and its agents (implementer, tester, reviewer) are tabs in the header of its chat. Ctrl+B or the button folds it; on the phone it is a drawer. Ctrl+K searches.
- **Chat:** replies appear as they are written. Questions, permission prompts and approvals are answered with buttons. Each chat keeps its own draft. A prompt it cannot read as options shows as text, with keys and a field to answer.
- **Models:** the button at the top of a chat switches that chat and keeps the conversation. **Settings** has the default and one model per phase; a project's page has the project's own.
- **Artifacts:** ask any agent for a page, chart or small app ("make me an artifact of ..."). It opens beside the chat (drag the edge to resize it), on the phone over the chat; find it again at the top of that chat, on its project's page and on its board card. Each runs on its own small Sailbox, sleeps when nobody looks, and ends when its task is done or deleted, or its orchestrator is forgotten. The link orchestra shows (`/a/<id>`) asks for the sign-in. Whoever has the Sailbox address that opens behind it can see the page until it ends, so do not pass that one on.
- **Spaces:** apps that run on this machine and open as pages in orchestra, such as a finance tracker on port 8765. Add one with **Create a space** (Spaces page or Settings) or `orchestra space add Finance 127.0.0.1:8765 --icon 💰`. Only people who can sign in to orchestra can open it, and the app itself needs no change. Each gets a port of its own between 8451 and 8499, which orchestra also puts on your tailnet when orchestra itself is there. Removing a space leaves the app running. Keyboard shortcuts of orchestra do nothing while the cursor is in a space.
- **Notifications:** Settings, **Notifications on this device**, on each device that should get them, also with orchestra closed or the phone locked. On an iPhone (iOS 16.4 or later) this works only in the app on the Home Screen: Safari, Share, **Add to Home Screen**, open it from there, then turn it on. On a laptop use the browser you keep open. You are notified when an orchestrator needs you: a plan or merge that waits for your approval, a question, or a permission prompt. It comes after 30 seconds, so what you answer at once stays quiet, and several at a time come as one. Progress, workers, stuck and failing tasks do not notify; they show under **Needs you**. A notification shows only the title and what kind of answer is wanted. A tap opens the chat. Without Tailscale on the phone notifications still arrive, and the page asks you to turn it on.
- **The old phone page** is at `/classic`.

The API is in [docs/web-gui.md](docs/web-gui.md).

## Models and providers

Claude Code and Codex use their own logins and models (for example `/switch claude:opus`). pi works with any provider:

- **Built-in providers** (Anthropic, OpenAI, OpenRouter, Gemini, Groq, Mistral and more), through their usual API key environment variables or pi's `/login`.
- **Custom providers** in `~/.pi/agent/models.json`: any OpenAI-compatible endpoint, such as vLLM, OpenRouter, or a token proxy or gateway. See `pi/models.json.example`. Keep keys out of the file with pi's command syntax, for example `"apiKey": "!printf %s \"$MY_API_KEY\""`.

The models of a provider named `sail` in that file are kept up to date: `orchestra watch` asks Sail once a day, `orchestra models refresh [--dry-run]` does it at once, and `orchestra models` shows the last check. `maxTokens` is capped at 131072 and at a quarter of the context window, because Sail refuses a request whose input and output together reach the window. Fields you edited and models you deleted by hand stay as you left them; delete `~/.orchestra/sail-models.json` to have deleted ones added again. The previous file is kept as `models.json.orchestra-backup`. A model Sail withdraws goes away once nothing uses it, and comes back with your edits if Sail offers it again. Your default project's orchestrator tells you what changed, which new models lack data and so were not added, and when the sync has failed for more than 3 days. A key changed in `~/.orchestra/env` is used at the next sync.

Some models accept only a few images per request (GLM-5.3-Flash: 8), counting those of earlier turns. `pi/extensions/image-limit.js` leaves the oldest ones out of the request, so the conversation goes on; the conversation itself keeps them. For a model whose limit it does not know, one turn fails and the next message goes through.

A new pi session starts on the model set with `/model`, or else `ORCHESTRA_PROVIDER` / `ORCHESTRA_MODEL` from `~/.orchestra/env`, or else pi's own default. You can also switch inside a pi session with pi's `/model`, and the change survives restarts.

Global instructions can be shared across agents: pi reads `~/.pi/agent/AGENTS.md` and Codex reads `~/.codex/AGENTS.md`. Make both symlinks to your `~/.claude/CLAUDE.md` and every agent follows the same rules.

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/rohansonecha/orchestra/main/install.sh | bash
```

This installs the dependencies (Node, Rust, tmux and pi), clones the repo to `~/orchestra`, builds the `orchestra` binary, puts it on your PATH, and installs the pi look (extension, themes and settings). Install Claude Code and Codex separately if you want to use them. pi needs Node 22.19 or newer (24 recommended); the installer stops with a message if your Node is older. tmux 3.6 or newer is recommended. Re-running the command upgrades everything, and `orchestra upgrade` does the same from an existing install. Existing config in `~/.orchestra` is never overwritten.

After `orchestra upgrade`, `orchestra serve` and `orchestra watch` switch to the new build by themselves, however they were started: same process, same command, same PATH. The new build must first start and open the database; if it cannot, the old one keeps running, and `orchestra upgrade` says why and exits with 1. The web server keeps its port open meanwhile, so no request is refused, and it first finishes the requests and messages it is working on (a request to a space for at most a minute; its websockets and event streams are cut once). The watcher first finishes a cleanup or its work on a Sailbox. Any other build of `~/orchestra` switches them too. An open board keeps running the old build and says so in its header (`new version installed, restart orchestra`): press Ctrl+C and run `orchestra` again. After an upgrade that changes the database, an older TUI still running cannot read the new tables. orchestra keeps a copy of the old database as `~/.orchestra/orchestra.db.v1-backup`. It repoints the `orchestra` command only if that already points into `~/orchestra` or your home; otherwise it leaves it and prints the `ln` command to run. A task whose merged PR waited for the build gets a notice from `orchestra watch`, which also resumes its orchestrator if it was stopped. Until then `orchestra task status` shows what the task waits for.

When `~/.orchestra/orchestra.db` cannot be opened (a full disk, for example), every command, `orchestra serve`, `orchestra watch` and the board say why and exit with an error. A running `serve` answers requests with the error until the database opens again. The same happens when the file is gone: orchestra does not start over with an empty database. To get going again, put the same file back (leave `orchestra.db-wal` as it is), or restore a backup: stop `orchestra serve`, `orchestra watch` and every board, delete `orchestra.db-wal` and `orchestra.db-shm`, then copy the backup to `orchestra.db`. To start with an empty database, delete `~/.orchestra/orchestra.db.created`. Restart a board that was open meanwhile: it still works on the lost file.

## Running on a devbox

orchestra runs on one machine and orchestrates many agents there. A typical setup is a remote devbox you SSH into:

1. Install orchestra on the devbox with the command above.
2. Put endpoints and tokens in `~/.orchestra/env` (for example `ORCHESTRA_WORK_REPO`, the repo new sessions get worktrees in when you start orchestra outside a git repo). (install.sh creates it from `env.example`.) An agent gets only its part of the file:

   | Agent | From `~/.orchestra/env` |
   |---|---|
   | every agent | `PATH`, `HOME`, locale, certificate and proxy variables, and `ORCHESTRA_*` settings that are not secret (no `KEY`, `TOKEN`, `SECRET`, … in the name) |
   | Claude Code | `ANTHROPIC_*`, `CLAUDE_*` |
   | Codex | `OPENAI_*`, `CODEX_*` |
   | pi | `PI_*`, and the variables of the provider in use: those its entry in `models.json` names, or a built-in provider's own (e.g. `OPENROUTER_*`) |

   - Everything else in the file is left out of the agent's environment. A skill that needs another token sources the file in the one command that uses it.
   - GitHub: put `GH_TOKEN` in the file. `install.sh` adds a `gh` wrapper (`setup/gh.sh`) that reads it on each call and is also git's credential helper, so `gh` and `git push` work in agent sessions.
   - Codex with a custom provider (`env_key` in `~/.codex/config.toml`) and Claude Code on Bedrock or Vertex do not get that provider's variables from this file. Log the agent in with its own command, or set the variable in the agent's own config.
   - A session that is already running changes at its next start.
   - This is not a sandbox: agents run as root and can still read the file.
   - Inside pi, `/model` to another provider lacks that provider's key when the key is only in this file. Switch with orchestra's `/model` instead, which restarts pi with it.
   - `orchestra watch` keeps the last good copy as `~/.orchestra/env.bak`. When the file loses a variable, the copy stays as it is and `~/.orchestra/logs/watch.log` names what is missing. Restore: `cp -p ~/.orchestra/env.bak ~/.orchestra/env`. If you removed it on purpose: `cp -p ~/.orchestra/env ~/.orchestra/env.bak`.
3. SSH in, start or attach a tmux session, and run `orchestra`. Agent sessions keep running in their own tmux sessions when you disconnect; run `orchestra` again to pick them up.

Remote agents (the OpenClaw gateway, SkyPilot sub-agent boxes and main box, and `/teleport`) were removed in the commit "Remove /teleport" and the three after it. The parent of "Remove /teleport" (`git log --grep="Remove /teleport"`) still has them.

## Architecture

```
orchestra (terminal UI, Rust + ratatui)
  │  session list · picker · commands · interoperability (history.rs, switch.rs)
  │
  ├── one tmux session per agent session (no status bar, mouse scrolling)
  │     ├── claude   → ~/.claude/projects/<dir>/<id>.jsonl
  │     ├── codex    → ~/.codex/sessions/…/rollout-…-<id>.jsonl
  │     └── pi       → ~/.orchestra/pi-sessions/<id>/   (any provider via models.json)
  │
  ├── one git worktree per session: <repo>/.orchestra/worktrees/<name>  (branch worktree-<name>)
  │
  └── state: ~/.orchestra/  (sessions/, pi-sessions/, prompts/, tasks/, orchestra.db, config.json, view.json, env)
```

## Repository layout

```
orchestra/
├── tui/src/
│   ├── main.rs          # startup, terminal setup, CLI subcommands
│   ├── cli_help.rs      # --help and unknown arguments, before a command runs
│   ├── app.rs           # application state: sessions, pickers, dispatch, commands
│   ├── keys.rs          # key handling for every view and input mode
│   ├── render.rs        # drawing: list, board, overlays, footer
│   ├── agent_view.rs    # the session list, picker and panels
│   ├── session.rs       # sessions, agent launch commands, tmux setup
│   ├── history.rs       # reads and writes each agent's transcript format; tool mapping
│   ├── switch.rs        # switching sessions between agents and models
│   ├── import.rs        # finds Claude Code, Codex and pi sessions on disk
│   ├── commands.rs      # session commands (/btw, /loop, /code-review, /issue, …)
│   ├── bugreport.rs     # /report: frame ring, redaction, bug bundle
│   ├── spawn.rs         # orchestra spawn, /spawn, /subtask
│   ├── starts.rs        # starts sessions on a thread: progress line, result, failures
│   ├── task.rs          # Kanban tasks: roles, moves and approvals, workers, orchestra task
│   ├── promote.rs       # orchestra task worker promote
│   ├── docs.rs          # task documents: templates and status lines
│   ├── db.rs            # ~/.orchestra/orchestra.db: projects, tasks, task sessions, phase moves
│   ├── phases.rs        # Kanban phases as data; orchestra phase
│   ├── coverage.rs      # orchestra roi
│   ├── cargo_share.rs   # worktrees share compiled dependencies
│   ├── cargo_trim.rs    # keeps that shared folder small
│   ├── worktree.rs      # worktrees, .worktreeinclude
│   ├── repo.rs          # finds the repo and its default branch
│   ├── line_edit.rs     # prompt editing keys
│   ├── proc.rs          # run a program with a time limit
│   ├── handover.rs      # serve and watch switch to a new build
│   ├── config.rs        # ~/.orchestra/config.json
│   ├── sail.rs          # daily sync of Sail's models into pi's models.json; orchestra models
│   ├── artifact.rs      # orchestra artifact: pages and apps on Sailboxes; artifact_gate.py serves them there
│   ├── sailbox.rs       # Sail's Sailbox API: boxes, files, tunnels, secrets, egress policies
│   ├── remote/          # agents on Sailboxes: the link in the pane, the host in the box, work, setup, upkeep
│   ├── selection.rs     # drag-to-copy in the TUI: highlight, OSC 52
│   ├── uploads.rs       # images sent from the phone page
│   ├── view_state.rs    # ~/.orchestra/view.json: the view, board project, selection, focus and panel tab, restored on start
│   ├── env_backup.rs    # ~/.orchestra/env.bak, and the warning when env loses a variable
│   └── …                # rename, paths, cleanup, serve
├── tui/templates/       # task document templates and role notes (built into the binary)
├── pi/
│   ├── extensions/claude-look.ts   # Claude Code-style tool rendering for pi
│   ├── extensions/image-limit.js   # leaves old images out for models that limit them
│   ├── themes/                     # orchestra-dark and orchestra-light pi themes
│   └── models.json.example         # OpenAI-compatible provider template
├── docs/switching-agents.md        # what carries over in a switch, and why
├── skills/              # orchestra skills, listed in every session's prompt
├── env.example         # template for ~/.orchestra/env
├── setup/gh.sh         # gh wrapper and git credential helper for agent sessions
├── tests/
└── install.sh
```

## Future directions

- **Better Codex coverage:** translate Codex's multi-step `exec` programs into individual tool calls instead of text. `orchestra roi` lists which calls fall back to text most often.
- **Handoff summaries:** have an agent summarize its decisions before a switch, to carry over what hidden reasoning and encrypted compaction can't.
- **Chat entrypoints:** dispatch and check on sessions from Slack or Telegram.

## License

MIT
