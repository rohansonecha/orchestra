# The web GUI

`orchestra serve` serves the GUI at `/`, the old phone page at `/classic`, the
old API at `/api/` and the GUI's API at `/api/v2/`.

## Code

| Path | What |
|---|---|
| `tui/src/serve.rs` | the HTTP server and the old API |
| `tui/src/handover.rs` | the switch to a new build with the ports kept open |
| `tui/src/web/mod.rs` | routes of `/api/v2`, the embedded files |
| `tui/src/web/auth.rs` | who may use the server |
| `tui/src/web/spaces.rs` | the list of spaces, `orchestra space` |
| `tui/src/web/gate.rs` | the port of each space: sign-in, then on to the app |
| `tui/src/web/state.rs` | `GET state`: projects, tasks, chats |
| `tui/src/web/chat.rs` | one chat: items, keys |
| `tui/src/web/transcript.rs` | follows a session's transcripts as they grow |
| `tui/src/web/pane.rs` | reads an agent's screen: state, menu, the reply being written |
| `tui/src/web/shell.rs` | the `!` command that Claude Code runs now, and its output |
| `tui/src/web/push.rs` | `/push`: the devices that get notifications |
| `tui/src/push/` | when to notify (`mod.rs`), encryption and signing (`crypto.rs`), sending (`send.rs`) |
| `tui/src/question.rs` | what an orchestrator asked with `orchestra project ask`, and whether it is answered |
| `tui/src/web/tools.rs` | titles of tool calls |
| `tui/src/web/events.rs` | the event stream |
| `tui/src/web/actions.rs` | everything that changes something |
| `tui/src/delete.rs` | where a deleted session or task ends, for the TUI and the GUI |
| `tui/src/artifact.rs` | artifacts on Sailboxes, `orchestra artifact` |
| `tui/src/artifact_gate.py` | the web server on an artifact's Sailbox |
| `tui/src/sailbox.rs` | a client for Sail's Sailbox API |
| `tui/web/` | the page: Preact + htm modules, no build step |
| `tui/web/sw.js` | the page's service worker: shows notifications, and `offline.html` when orchestra cannot be reached |

A file added to `tui/web/` must be added to `FILES` in `web/mod.rs`. With
`ORCHESTRA_WEB_DIR=<dir>` (test mode only) files are read from disk instead.

## API

All paths below are under `/api/v2`. Bodies and answers are JSON. An error is
`{"error": "<text for Rohan>"}` with status 4xx or 5xx. Writes need the page's
own `Origin`. Times are unix seconds. Unknown fields are ignored.

### `GET /state`

```jsonc
{
  "user": "rohan@…",
  "host": "life",
  "default_model": "claude:opus",       // what "Default" means, a spec
  "pi_model": "sail/zai-org/GLM-5.3"|null,  // what the spec "pi" starts on now; null: not known
  "repos": ["/path"],                   // git repositories of projects and sessions, to choose from
  "phases": [{"key", "label", "hidden", "gate": "plan"|"merge"|null,   // approval needed to enter
              "worker": "implementer"|null, "model": "claude:opus"|null}],
  "projects": [{"name", "repo": "/path"|null, "mode": "loop"|"autopilot",
                "lead": "<chat id>"|null,              // default is always there, first
                "models": {"plan": "claude:opus"}}],   // its own per phase, only those it has
  "tasks": [{
    "id", "project", "kind": "feature|bug|review|qq", "title", "phase",
    "parent_id": null, "mode": "loop"|"autopilot", "model": "<spec>"|null,
    "status": "working|waiting|failing|ready|starting|stopped",   // over all its sessions
    "chats": ["<chat id>"],                                // its orchestrator first
    "needs_rohan": {"doc": "plan", "gate": "plan"|"merge"|null} | null,
    "asks": ["Which color?", "implementer asks: …"],       // its orchestrator's question has no name before it
    "errors": ["failing: 400: …", "implementer failing: …"],   // its failing sessions, named like those in asks
    "stuck": "…"|null,
    "docs": [{"key", "label", "exists", "status": {"state","waiting_for","round"}|null}],
    "created_at", "updated_at"
  }],
  "chats": [{
    "id", "name", "title",
    "role": "lead|orchestrator|implementer|tester|reviewer|session",  // session: in no task
    "task_id": null, "project": "default"|null,
    "backend": "claude|codex|pi", "model": "<spec>", "model_label": "opus",
    "status": "working|waiting|failing|ready|starting|stopped", "switching": "<label>"|null,
    "switch_waits": false,                              // the switch waits for a message being typed, at most a minute
    "error": "400: too long"|null,                      // status failing: the API error its last turn ended on
    "switch_error": "<why the last switch failed>"|null,  // until the next one
    "last_activity", "cwd",                             // last_activity: to the minute
    "remote": {"box": "sb_…", "state": "starting|running|sleeping|waking|lost|ended",
               "cost_usd": 0.12|null} | null            // the agent runs on a Sailbox
  }],
  "needs": [{                             // what waits for Rohan; "Needs you" shows it
    "id": "<task or chat id>", "title", "why": "Approve the plan",
    "kind": "approve|answer|stuck",
    "task_id": null, "chat_id": null,     // the chat to answer in
    "push": true,                         // it notifies
    "tag": "need-…",                      // the name of its notification
    "behind": ["need-…"]                  // the same of what its orchestrator waits with after this
  }],
  "artifacts": [Artifact],
  "spaces": [{"id": "finance", "name": "Finance", "icon": "💰",   // icon: may be ""
              "address": "127.0.0.1:8765", "port": 8451}]         // the app; its gate, which the page frames
}
```

A model spec is `claude`, `claude:opus`, `codex`, `codex:<model>`, `pi:<provider>/<model>`.

`Artifact`: `{"id", "title", "kind": "page"|"app", "task_id": null, "chat_id",
"project", "status": "publishing|live|error", "error": null, "version": 1,
"created_at", "updated_at"}`. Artifacts that ended are not listed.

### `GET /events?chat=<chat id>[,<chat id>…]` (server-sent events)

`event: state` with the `GET /state` body, and with `chat` also `event: chat`
with the `GET /chats/<id>` body: at most 4 chats, an event for each, told apart
by `chat.id`. Each is sent once at the start and then when it changed. A comment
line every 15 s keeps the connection open. `limit` works as in `GET /chats/<id>`.
While the stream is open, the agents of its chats are not stopped for being idle.

With `delta=1` a chat that changed comes as `event: chat_delta` where possible
(a long chat is hundreds of kB, and a reply being written changes it twice a
second): the same body without `earlier`, and with `"after"`: keep your items up
to and with this id, and put `items` in place of the rest. `"total"` counts all
items of the chat, so what comes before your first one is `total` minus yours.

The stream also ends when the server switches to a new build; connect again.

### Chats

| Request | Body | Answer |
|---|---|---|
| `GET /chats/<id>?limit=150` | | `Chat`, see below |
| `POST /chats/<id>/messages` | `{text, parts:[{text,pasted}], images:[id], msg_id}` | `{ok, id}`; same as the old `/api/tasks/<id>/reply`. 503: not stored, send it again |
| `POST /chats/<id>/interrupt` | | `{ok}` Esc: stops the turn |
| `POST /chats/<id>/keys` | `{keys:["1","Enter","Up","Down","Left","Right","Escape","Tab","Space"]}`, also any single letter or digit, or `{text}`, with `enter: true` to press Enter after it | `{ok}` for questions |
| `GET /chats/<id>/images/<image>` | | the JPEG; 404 when no message of this chat carries it, or it was deleted (after 30 days) |
| `POST /chats/<id>/model` | `{model:"<spec>"}` | `{ok, message}`; the switch runs in the background, `switching` shows it |
| `POST /chats/<id>/rename` | `{title}` | `{ok}` |
| `POST /chats/<id>/stop`, `/resume` | | `{ok}` |
| `DELETE /chats/<id>` | | `{ok, message}`; an orchestrator deletes its task and workers, a lead is forgotten; see "Deleting" |

The page sends a chat message that got no answer, or 502, 503 or 504, again for up
to 15 s, with the same `msg_id`. One that fails is marked in its box, in the
sidebar and on its agent's tab until it is sent or edited.

```jsonc
// Chat
{
  "chat": { …one of state.chats… },
  "task": { …its state.tasks entry… } | null,
  "earlier": 0,                      // items left out before the first
  "items": [
    {"id": "<stable>", "type": "user", "text", "at": 0|null,
        "images": ["/api/v2/chats/<id>/images/<image>"]},  // only when it carries some; `text` keeps their lines
    {"id", "type": "assistant", "text", "at"},             // markdown
    {"id", "type": "tools", "calls": [{"id", "tool": "shell|read|write|edit|other",
        "title": "cargo test", "input": "<text>", "output": "<text>"|null,   // null: still running
        "is_error": false}]},
    {"id", "type": "question", "questions": [{"question", "options": [{"label","description"}]}],
        "answer": "<text>"|null},
    {"id", "type": "shell", "command", "output": "<text>"|null, "at"},   // a `!` command; null: it was interrupted
    {"id", "type": "note", "text"}                          // e.g. conversation compacted
  ],
  "live": "text the agent is writing now, not yet in items"|null,
  "shell": {"command", "output", "running", "interrupted"}|null,   // a `!` command of Claude Code, not yet in items
  "activity": "cargo test · 4 steps"|null,
  "prompt": {"id", "text", "options": [{"key": "1", "label", "description": ""}],   // never null while status is waiting
      "card": {"title", "note", "agent", "kind": "command|file|diff|text|plan|", "path", "body", "reasons": [],
          "left": 60|null, "back": false, "cut": false}} | null,
  "queued": ["text"],                                     // the agent takes these at its next step
  "outbox": [{"id","kind":"reply|notice|moved|command","text","state":"sending|failed|held|queued","error","at"}]   // at: when the last try to send it began
}
```

**Deleting** a chat or a task removes its worktree and branch. When that loses
uncommitted files, or commits that no other branch, remote or tag has, the
answer is 409 with an `error` that names it; so it is when git cannot tell. The
same request with `?force=1` deletes anyway. While a chat switches to
another model, `stop`, `resume` and deleting it answer 409.

`needs_rohan.gate` is null when the document asks something else than its
approval: its state is not `ready`, or the task has passed that point. A task
with no session left is not listed.

`options` is empty when the page cannot read the prompt; `text` is then what the
screen shows, and `id` stands for its title only. Answer it with
`{"text", "enter": true, "prompt": id}`: the prompt is checked once, before the text.

A `prompt` option's `key` is what `POST keys` takes to pick it: `{"keys": [key],
"prompt": id}`. It can hold several keys ("Down Down Enter"). With `prompt`, a
409 says that the agent asks something else by now, and nothing was sent. An
option `[ ] …` is ticked by its key; "Next" or "Submit" ends the question. For
"Type something else" send its key, then `{text}`, then `Enter`. A question of
Claude Code is in `items` only once it is answered; until then it is only here.

`card` is what the page draws over the options. Its content comes from the
`PermissionRequest` hook that orchestra gives each Claude Code session
(`orchestra ask-hook`, files in `~/.orchestra/asks/<session id>/`), and only
when what the screen shows is part of it. Else it comes from the screen,
without borders and with wrapped lines joined. It is empty when `options` is.
An input counts only when it makes what the screen shows (white space aside).
When two different ones fit, the card is the screen's: Claude Code asks for
read-only calls of one message at once. Of plans only an agent's newest counts.

`shell.output` is the end of the command's output file, at most 16 KiB, or what
the screen shows for a remote session. Claude Code's transcript never gets a
command that was interrupted with no message waiting: `shell` then keeps it, as
`interrupted`, until the next message or a new conversation (`/clear`). When
another `!` command waited, the stopped one goes as soon as that one is in the
transcript. Only the web server's memory has it: it is gone after a restart of
the server.

`tools` items hold consecutive calls. `input` and `output` are cut at 4000
characters each. Outbox: `POST /api/outbox/<id>/resend|discard`. A `moved`
message waited in the agent's queue when the chat switched to another agent, or
when pi or Codex ended; a `command` from Claude Code's queue is always `failed`,
and `resend` answers 409. A message queued in a busy pi or Codex is not in
`outbox` while its agent runs, and shows as `held` once it does not. A message
that Claude Code queued without its text (during a `!` command or `/compact`) is
in `outbox` as `queued` until its text is in the conversation, and as `held`
once its agent does not run. Images:
`POST /api/uploads` (JPEG body, header `X-Orchestra-Page: 1`) answers `{id}`.

### Models

`GET /models` answers `{"groups": [{"backend", "label", "models": [{"spec",
"label", "note"}]}], "loading"}`; `loading`: pi's models are not known yet, ask
again. `PUT /default-model {model}` sets what new work starts on
when nothing else is set. `PUT /phases/<key>/model {model|null}`.
`PUT /projects/<name>/phases/<key>/model {model|null}` sets a project's own
model for a phase; null: the phase's again.

### Tasks and projects

| Request | Body | Answer |
|---|---|---|
| `POST /tasks` | `{project, phase, text, parts, images, title?, model?, mode?, repo?, msg_id?}` | `{ok, task_id, chat_id}`; `phase` null: `plan`. The same `msg_id` again answers the same and starts nothing; 409 while the first is still starting |
| `POST /tasks/<id>/move` | `{phase}` | `{ok, message}` |
| `POST /tasks/<id>/approve` | `{gate:"plan"|"merge"}` | `{ok}` sends "Approved: go ahead with the plan." or "Approved: merge it." to its orchestrator as Rohan; 409 when `needs_rohan.gate` is not that gate |
| `POST /tasks/<id>/mode` | `{mode}` | `{ok, message}` |
| `POST /tasks/<id>/model` | `{model|null}` | `{ok, message}`; for its later sessions |
| `POST /tasks/<id>/project` | `{project}` | `{ok}` |
| `DELETE /tasks/<id>` | | `{ok, message}`; see "Deleting" |
| `GET /docs/<task id>/<key>` | | as the old `/api/docs/…` |
| `POST /lead` | `{project, text, parts, images, msg_id}` | `{ok, chat_id, started}` to that project's orchestrator, started if needed; nothing is classified |
| `POST /projects` | `{name, repo?}` | `{ok, name}` |
| `PATCH /projects/<name>` | `{name?, repo?, mode?}` | `{ok, name}`; `repo` "" clears it. A running orchestrator stays in its directory until it is forgotten |
| `DELETE /projects/<name>` | | `{ok, message}`; 409 while it has open tasks, `force` or not |

### Artifacts

| Request | Answer |
|---|---|
| `POST /artifacts/<id>/open` | `{url, status}`: the address to put in a frame, with its secret; starts the Sailbox again if Sail ended it. When that takes long: `{url: null, status: "publishing"}`; ask again once the state says `live`. Can take 20 s |
| `DELETE /artifacts/<id>` | `{ok}` |

`GET /a/<id>` (not under `/api`) redirects to that address: agents put
`<GUI address>/a/<id>` in their replies, and the GUI opens such links in its viewer.

An artifact ends when its task is Done or deleted, its session (when in no task)
is deleted, or its project orchestrator is forgotten: `orchestra watch` checks
every 5 s. A task moved back from Done does not bring it back; the agent
publishes again. Each has its own Sailbox, whose web server
(`tui/src/artifact_gate.py`) answers only requests with the artifact's secret.

### Spaces

A space is an app on this machine that opens as a page of the GUI.

| Request | Body | Answer |
|---|---|---|
| `POST /spaces` | `{name, icon?, address}` | `{ok, id, port, note}`; `address`: `8765`, `127.0.0.1:8765` or `localhost:8765`. `note`: what Rohan has to do himself, or null. 409: the address is orchestra's own or has a space |
| `DELETE /spaces/<id>` | | `{ok, note}`; the app keeps running |

The list is `~/.orchestra/spaces.json`; `orchestra space list|add|remove` changes
it too, and a running server follows within 2 s. An entry that is not valid is
left out, and a file that cannot be read is never written over.

**The gate.** Each space has a port from 8451 to 8499, on 127.0.0.1 only
(`web/gate.rs`). The page frames `<its own host>:<port>`: another origin than
orchestra's, so an app cannot use orchestra's API. The gate takes the same
sign-in as orchestra, with no public files; a write and a websocket need the
app's own `Origin`. When orchestra is on the tailnet, adding a space runs
`tailscale serve --bg --https=<port> http://127.0.0.1:<port>`, and removing it
turns that off.

After the check, everything passes unchanged but these headers:

| Header | What the gate does |
|---|---|
| `Host`, `Origin`, `Referer` | name the app's own address: the one `tailscale serve` has for it when the caller came through Tailscale, else `http://<address>`. An `Origin` of another site stays, so that the app can refuse it |
| `Cookie`, `Set-Cookie` | the app's cookies have the prefix `space_<id>_` in the browser, which shares cookies between the ports of a host. The app gets only its own, without the prefix |
| `Authorization` | dropped when it is orchestra's token |
| `Tailscale-*` | dropped unless the caller came in with them |
| `X-Frame-Options`, `frame-ancestors` | replaced: only orchestra's page may frame a space |
| `Location` | the app's own address becomes a path |

An app that is off, or that hangs up before it answers, gives a 502 page that
says so (a websocket: 502 without a page). One connection carries one request.
Once the client has closed its side, the app has 60 s to finish the answer; a
websocket ends at once. A cookie that an app's own script sets
(`document.cookie`) has no prefix, so it does not reach the app.

The search for a free port begins at `8451 + <the app's port> % 49`, so an app
added again gets its old port if that is free. Another app can still get the
port of a removed one, and with it what the browser stored for that port: local
storage, databases, a service worker.

### Notifications

| Request | Body | Answer |
|---|---|---|
| `GET /push?id=<device id>` | | `{key, devices: [{id, name, created_at, sent_at, error}], renew}`; `key`: the server's public key, to subscribe with. `renew`: the subscription of device `id` has expired, make a new one |
| `POST /push/devices` | `{name, subscription}`; `subscription`: what the browser's `PushSubscription.toJSON()` gives | `{id}`; the same subscription again keeps its id. 400: not a push service orchestra knows. 409: 20 devices already |
| `PUT /push/devices/<id>` | the same | `{ok}`; 404: it was removed |
| `DELETE /push/devices/<id>` | | `{ok}` |
| `POST /push/devices/<id>/test` | | `{ok}`; 502 with the reason when the push service did not take it |

`orchestra watch` looks every 10 s at the `needs` with `push` and sends (Web
Push: RFC 8291 and 8292). Each is sent once, after 30 s, or 5 minutes while its
chat is on screen; what comes within 60 s of a notification waits, and then comes
together. The tables `push_items` and `push_devices` keep that over restarts.
A prompt with a countdown ("will automatically block this request in 0:59") is
sent after 5 s and does not wait for others, so that there is time to answer it.
What waits when the first device is added does not notify. When a push service
does not answer or is busy, there are two more tries within about 3 minutes, for
that device alone, and only as long as the thing still waits.

- **Addresses:** a subscription's endpoint is an address the server sends to, so
  only those of Google (`fcm.googleapis.com`), Mozilla
  (`updates.push.services.mozilla.com`), Apple (`*.push.apple.com`) and
  Microsoft (`*.notify.windows.com`) are taken, over https and without redirects.
- **Privacy:** the text is encrypted for the browser and has only the title and
  the kind of answer. An answer of the API or a log line never has an endpoint
  or its keys.
- **Topic:** a newer message about the same thing replaces one the device has not
  got yet. The header is a hash of the notification's tag, 32 characters of
  base64url: Apple refuses a topic that cannot be decoded (400 BadWebPushTopic).
- **The server's key** is `~/.orchestra/push/vapid.pk8`. Without it, every
  device has to be turned on again; the page does that on its next visit.
- **An expired device** (404 or 410 from its push service) leaves the list and
  comes back when the page is opened there within 90 days.

**The question of an orchestrator.** `orchestra project ask "<question>"` puts it
under "Needs you" and notifies. It is over with Rohan's next message to that
orchestrator, wherever he writes it, or with `orchestra project ask --clear`.

**The service worker** keeps only `offline.html` and its script. It answers the
page's own address from the server, and with the kept page when no answer comes
in 8 s; every other request goes past it. A tap on a notification leaves the
address for the page in the browser's cache storage, because an iPhone may start
the app without it. The service worker of a space is that of its app, on another port.

### Signing in

Any path without permission answers 401; a page request gets `login.html`.
`POST /api/v2/login {token}` sets the cookie. `orchestra web` prints the
address and who may use it, `orchestra web token` the token (`--new` replaces
it). Scripts send `Authorization: Bearer <token>`.

Without a token only the owner of this Tailscale node gets in, through
`tailscale serve`. In `~/.orchestra/config.json`, `web_users` (a list of
Tailscale logins) names others instead, and `web_url` the address when
`tailscale serve` does not tell it.

## Several chats

On a laptop up to four chats share the screen (`js/panes.js`; where things go is
worked out in `js/panetree.js`). A chat is dragged from the sidebar, from "Needs
you", or by its agent's tab in a header; a pane by its header.

| Where a chat is dropped | What happens |
|---|---|
| Left, right, top or bottom part of a pane | that pane splits |
| Outer rim of the chat area | the whole area splits |
| Middle of a pane | replaces its chat; an open chat trades places |
| Anywhere, with 4 panes or no room | replaces the chat of the pane under the pointer |

- The address is that of the pane in focus. A link to a chat that is open moves
  the focus to its pane; another chat replaces the one in focus.
- A document or an artifact covers the chat of its pane. With a single chat it
  stands beside it.
- The name of an artifact in the chat's header opens it, switches to it, or
  closes it when it is the one shown.
- The browser keeps the layout as `orchestra.panes`: in session storage for the
  tab, and in local storage for the next new tab.
- A phone shows only the pane in focus.
