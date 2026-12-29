// A stand-in for `orchestra serve`, to work on the GUI without agents: serves
// tui/web/ from disk and fakes the API of docs/web-gui.md with data that moves.
//   node tests/web/mock.mjs [port]
// Knobs for tests, all under /mock/:
//   POST /mock/fail   {times, status?}   the next writes get no answer (or `status`)
//   POST /mock/slow   {ms}               writes answer after `ms`
//   POST /mock/calm   {on}               nothing moves by itself
//   POST /mock/drop   {}                 every event stream ends
//   GET  /mock/log                       the writes received so far
import http from 'node:http';
import { readFile } from 'node:fs/promises';
import { randomUUID } from 'node:crypto';
import { extname, join, normalize } from 'node:path';
import { fileURLToPath } from 'node:url';

const PORT = Number(process.argv[2] || 18440);
const WEB = process.env.MOCK_WEB_DIR || fileURLToPath(new URL('../../tui/web/', import.meta.url));
const now = () => Math.floor(Date.now() / 1000);
const ago = min => now() - min * 60;

const TYPES = {
  '.html': 'text/html; charset=utf-8', '.js': 'text/javascript; charset=utf-8', '.css': 'text/css; charset=utf-8',
  '.svg': 'image/svg+xml', '.png': 'image/png', '.webmanifest': 'application/manifest+json',
};
// As in web/mod.rs, but artifacts come from this server.
const CSP = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; "
  + `connect-src 'self'; frame-src https://*.sail.box ${[0, 1, 2].map(n => `http://127.0.0.1:${PORT + n} http://localhost:${PORT + n}`).join(' ')}; `
  + "frame-ancestors 'none'; base-uri 'none'; form-action 'self'";

// ---- the data ----

const phase = (key, label, over) => ({ key, label, hidden: false, gate: null, worker: null, model: null, ...over });
const phases = [
  phase('investigate', 'Investigate'),
  phase('plan', 'Plan'),
  phase('implementation', 'Implementation', { gate: 'plan', worker: 'implementer', model: 'claude:opus' }),
  phase('testing', 'Testing', { worker: 'tester' }),
  phase('review', 'Review', { worker: 'reviewer', model: 'codex:gpt-5-codex' }),
  phase('done', 'Done', { hidden: true, gate: 'merge' }),
];

const models = { groups: [
  { backend: 'claude', label: 'Claude Code', models: [
    { spec: 'claude:fable', label: 'fable', note: 'Fable 5.2' }, { spec: 'claude:opus', label: 'opus', note: 'Opus 5.6' },
    { spec: 'claude:sonnet', label: 'sonnet', note: 'Sonnet 5.6' }, { spec: 'claude:haiku', label: 'haiku', note: 'Haiku 5.5' }] },
  { backend: 'codex', label: 'Codex', models: [
    { spec: 'codex', label: 'Codex default', note: null }, { spec: 'codex:gpt-5-codex', label: 'gpt-5-codex', note: null }] },
  { backend: 'pi', label: 'pi', models: Array.from({ length: 14 }, (_, i) => (
    { spec: `pi:sail/open-model-${i + 1}`, label: `open-model-${i + 1}`, note: 'Sail' })) },
] };
const label = spec => (models.groups.flatMap(g => g.models).find(m => m.spec === spec) || { label: spec }).label;
let modelsAsked = 0;
let defaultModel = 'claude:opus';

const projects = [
  { name: 'default', repo: null, mode: 'loop', lead: null, models: {} },
  { name: 'orchestra', repo: '/root/orchestra', mode: 'loop', lead: 'lead-orchestra', models: {} },
  { name: 'finance', repo: '/root/code/finance-tracker', mode: 'autopilot', lead: 'lead-finance', models: { plan: 'claude:sonnet' } },
  { name: 'website', repo: '/root/code/website', mode: 'loop', lead: null, models: {} },
];

let spaces = [
  { id: 'finance', name: 'Finance', icon: '💰', address: '127.0.0.1:8765', port: PORT + 1 },
  { id: 'chess-coach', name: 'Chess coach', icon: '♟️', address: '127.0.0.1:8430', port: PORT + 2 },
];

let chats = [];
let tasks = [];
const threads = new Map(); // chat id: {items, live, shell, activity, prompt, queued, outbox}

function chat(id, over = {}) {
  const model = over.model || 'claude:opus';
  const c = {
    id, name: id, title: over.title || id, role: 'orchestrator', task_id: null, project: 'default',
    backend: model.split(':')[0], model, model_label: label(model), status: 'ready', switching: null, switch_waits: false, switch_error: null, folder_note: null,
    last_activity: ago(3), cwd: '/root/orchestra/.orchestra/worktrees/' + id, remote: null, ...over,
  };
  chats.push(c);
  threads.set(id, { items: [], live: null, shell: null, activity: null, prompt: null, queued: [], outbox: [] });
  return c;
}

const DOCS = [['plan', 'Plan'], ['impl-plan', 'Implementation plan'], ['test-plan', 'Test plan'], ['review', 'Review']];
const docs = have => DOCS.map(([key, l]) => ({
  key, label: l, exists: key in have,
  status: have[key] ? { state: have[key][0], waiting_for: have[key][1], round: have[key][2] || 1 } : null,
}));

function task(id, title, phaseKey, over = {}, workers = []) {
  const { chat: own = {}, ...rest } = over;
  const t = {
    id, project: 'default', kind: 'feature', title, phase: phaseKey, parent_id: null, mode: 'loop', model: null, status: 'ready',
    chats: [], needs_rohan: null, asks: [], stuck: null, docs: docs({}), created_at: ago(900), updated_at: ago(8), ...rest,
  };
  tasks.push(t);
  t.chats.push(chat(`o-${id}`, { title, task_id: id, project: t.project, status: t.status, last_activity: t.updated_at, ...own }).id);
  for (const [role, w] of workers) {
    t.chats.push(chat(`${role}-${id}`, { title: `${role} ${title}`, role, task_id: id, project: t.project, status: 'stopped', ...w }).id);
  }
  return t;
}

// 12 lines, one of them 200 characters long.
const COMMAND = ['set -euo pipefail', 'cd /root/orchestra/tui', 'OUT=target/debug', 'git status --short', 'df -h /',
  'echo '.padEnd(200, 'long-word '), 'for d in incremental deps build; do', '  du -sh "$OUT/$d"', 'done', 'rm -rf $OUT/*.o', 'cargo build', 'ls -la $OUT'].join('\n');
const LONG = Array.from({ length: 60 }, (_, i) =>
  `[2026-12-24 09:${String(i).padStart(2, '0')}:12] worker ${i % 4}: retry ${i} of request /v1/orders?page=${i}`).join('\n');

chat('lead-orchestra', { title: 'orchestra orchestrator', role: 'lead', project: 'orchestra', status: 'working' });
chat('lead-finance', { title: 'finance orchestrator', role: 'lead', project: 'finance', last_activity: ago(190) });

task('t-login', 'Fix login redirect loop on Safari', 'plan', {
  project: 'website', kind: 'bug', needs_rohan: { doc: 'plan', gate: 'plan' }, updated_at: ago(4),
  docs: docs({ plan: ['ready', 'rohan'], 'impl-plan': ['ready', 'none'], 'test-plan': ['draft', 'none'] }),
});
task('t-gui', 'Rich web GUI', 'implementation', {
  project: 'orchestra', status: 'working', updated_at: ago(0), docs: docs({ plan: ['done', 'none'], 'impl-plan': ['in_progress', 'none', 2] }),
}, [
  ['implementer', { status: 'working', last_activity: ago(0) }],
  ['tester', { status: 'starting', model: 'codex:gpt-5-codex', switching: 'gpt-5-codex', switch_waits: true }]]);
task('t-gui-shell', 'GUI: page, sidebar and chat view', 'implementation', { project: 'orchestra', parent_id: 't-gui', status: 'working', mode: 'autopilot' });
task('t-gui-panels', 'GUI: board, documents, settings', 'implementation', { project: 'orchestra', parent_id: 't-gui', status: 'waiting', mode: 'autopilot' });
task('t-sail', 'Remote agents on Sailboxes', 'testing', {
  project: 'orchestra', stuck: 'the tester did not act for 25 minutes',
  chat: { remote: { box: 'sb_7f3a91', state: 'sleeping', cost_usd: 0.38 } },
}, [
  ['implementer', { remote: { box: 'sb_19ac02', state: 'running', cost_usd: 1.12 }, status: 'ready' }],
  ['tester', { remote: { box: 'sb_55d1e0', state: 'lost', cost_usd: null } }]]);
task('t-cash', 'Cash flow: a very long title that says exactly what should happen with 401k and investment transfers', 'review', {
  project: 'finance', mode: 'autopilot', needs_rohan: { doc: 'review', gate: 'merge' }, updated_at: ago(22),
  docs: docs({ plan: ['done', 'none'], 'impl-plan': ['done', 'none'], 'test-plan': ['done', 'none'], review: ['ready', 'rohan', 2] }),
}, [['implementer', {}], ['tester', {}], ['reviewer', { model: 'codex:gpt-5-codex', status: 'ready' }]]);
task('t-qq', 'Why is the watch loop slow?', 'investigate', { kind: 'qq', updated_at: ago(65) });
task('t-ask', 'Chess.com connection and game analysis', 'implementation', {
  asks: ['implementer asks: which rating should the analysis use, blitz or rapid?'],
}, [['implementer', { status: 'ready' }]]);
task('t-empty', 'Tidy the reading list', 'investigate', { status: 'starting', updated_at: ago(0) });
['Esc sends the queued message', 'Paste marking bug', 'Laggy cursor', 'Sail model list sync', 'Role prompts',
  'Show available cash', 'Fix minus signs', 'Split savings', 'Investments page'].forEach((title, i) => {
  task(`t-done-${i}`, title, 'done', { project: i > 4 ? 'finance' : 'orchestra', status: 'stopped', updated_at: ago(1440 * (i + 1)) });
});
chat('scratch-1', { title: 'Scratch: try the new pricing page', role: 'session', project: null, status: 'stopped', last_activity: ago(3000), model: 'pi:sail/open-model-3' });
chat('scratch-2', { title: 'scratch-2', role: 'session', project: null, last_activity: ago(400) });

const artifact = (id, title, taskId, chatId, project, over) => ({
  id, title, kind: 'page', task_id: taskId, chat_id: chatId, project, status: 'live', error: null, version: 1,
  created_at: ago(300), updated_at: ago(40), ...over,
});
const artifacts = [
  artifact('a-sales', 'Sales chart, last 12 months', 't-gui', 'o-t-gui', 'orchestra', { version: 3, updated_at: ago(2) }),
  artifact('a-app', 'Budget planner', 't-cash', 'o-t-cash', 'finance', { kind: 'app' }),
  artifact('a-pub', 'Mockup of the settings page', 't-gui', 'implementer-t-gui', 'orchestra', { status: 'publishing' }),
  artifact('a-err', 'Redirect diagram', 't-login', 'o-t-login', 'website', { status: 'error', error: 'The folder has no index.html' }),
];

// ---- threads ----

const RICH = `The sidebar now follows the tasks. **Three things** changed:

1. \`sidebar.js\` groups by project, *default* first
2. Workers nest under their task
3. Done tasks fold, with a count

| Part | State | Tests | Note |
|---|---|---:|---|
| Sidebar | done | 12 | keyboard friendly |
| Chat | in progress | 31 | waits for the event stream, which is the piece that takes longest |
| Composer | done | 18 | drafts per chat |

\`\`\`js
export function projectTasks(state, project) {
  // default comes first
  return state.tasks.filter(t => t.project === project).sort((a, b) => b.updated_at - a.updated_at || a.title.localeCompare(b.title));
}
\`\`\`

The plan is in ~/.orchestra/tasks/t-gui/plan.md and the chart is [here](/a/a-sales). See also [the Preact docs](https://preactjs.com) and ![a picture](https://example.com/x.png).

> Autopilot is off, so I stop at the two approval points.

- [x] Contract
- [ ] Merge

\`\`\`text
 laptop ┌ sidebar ┬ chat ───────────────┬ artifact ┐
        │ tasks   │ messages            │ page     │
        └─────────┴─────────────────────┴──────────┘
\`\`\``;

const DIFF = `--- a/tui/web/js/sidebar.js
+++ b/tui/web/js/sidebar.js
@@ -12,6 +12,7 @@
 const open = tasks.filter(t => !done(t));
-const rows = open;
+const rows = open.sort(byActivity);
+const count = tasks.length - open.length;
 return rows;`;
const call = (tool, title, input, output, is_error = false) => ({ id: randomUUID(), tool, title, input, output, is_error });
const tools = () => ({ id: randomUUID(), type: 'tools', calls: [
  call('read', 'tui/src/web/mod.rs', '/root/orchestra/tui/src/web/mod.rs', '     1\t// web/mod.rs — The web GUI\n     2\t\n     3\tuse std::collections::HashMap;'),
  call('shell', 'cargo test --quiet web::', 'cargo test --quiet web::', 'running 14 tests\n..............\ntest result: ok. 14 passed; 0 failed; finished in 0.31s'),
  call('edit', 'tui/web/js/sidebar.js', DIFF, 'The file was updated.'),
  call('write', 'tui/web/css/shell.css', '.side { display: flex; }\n.side-row { min-height: 32px; }', 'Created.'),
  call('shell', 'node tests/web/drafts.mjs', 'node tests/web/drafts.mjs', 'AssertionError [ERR_ASSERTION]: Expected values to be strictly equal', true),
] });
const say = (type, text, min) => ({ id: randomUUID(), type, text, at: min === undefined ? now() : ago(min) });
const note = text => ({ id: randomUUID(), type: 'note', text });
const ask = (question, options, answer) => ({ id: randomUUID(), type: 'question', answer,
  questions: [{ question, options: options.map(([l, description]) => ({ label: l, description })) }] });
const fill = (id, items, over = {}) => Object.assign(threads.get(id), { items }, over);

fill('o-t-gui', [
  say('user', 'i want to build a more rich web gui for laptop and mobile, like claude and codex', 190),
  say('assistant', 'I read the code of the phone page and `serve.rs`. Before planning, one question.', 188),
  ask('Should the new GUI replace the phone page?', [['Replace it', 'The Home Screen icon opens the new GUI'], ['Keep both', 'Two apps side by side']], 'Replace it'),
  tools(), say('assistant', RICH, 120),
  say('user', `this log looks wrong, can you check\n${LONG}`, 60),
  tools(), say('assistant', 'The retries come from the same worker. It has no backoff, so it asks again at once.', 58),
  note('Conversation compacted'),
  Object.assign(say('user', '[Attached image: /root/.orchestra/uploads/0a1b2c.jpg]\nmake the sidebar look like this', 12), { images: ['/icons/icon-512.png'] }),
  say('assistant', 'Working on it now.', 11), tools(),
], { activity: 'cargo test · 4 steps', queued: ['and keep the old page at /classic'], long: true });
fill('o-t-login', [
  say('user', 'safari loops between /login and /home', 30),
  say('assistant', 'The cookie is set with `SameSite=Strict`, and Safari drops it after the redirect from the sign-in provider.\n\nThe plan is ready:\n\n- ~/.orchestra/tasks/t-login/plan.md\n- ~/.orchestra/tasks/t-login/impl-plan.md\n\nTell me if I may go on.', 4),
]);
fill('o-t-gui-panels', [say('user', 'build the panels', 40), tools(), say('assistant', 'I need a permission to go on.', 1)], {
  prompt: { id: 'p1', text: 'Bash command\nRemove the old build files\n\nDo you want to proceed?', options: [
    { key: '1', label: 'Yes' }, { key: '2', label: "Yes, and don't ask again for rm commands in this folder" },
    { key: '3', label: 'No, and tell Claude what to do differently (esc)' }],
  card: { title: 'Run this command?', note: 'Remove the old build files', agent: 'general-purpose', kind: 'command',
    path: '/root/orchestra/tui/clean.sh', body: COMMAND,
    reasons: ['Dangerous rm operation on possibly-empty variable path: $OUT/*.o in `rm -rf $OUT/*.o` (rewrite it as "${OUT:?}"/*.o or use a literal path)',
      "A variable in this command can't be checked before it runs"],
    left: 60, back: true, cut: true } },
});
fill('o-t-cash', [say('user', 'transfers to my 401k should not count as spending', 200), tools(),
  say('assistant', 'PR #41 is ready to merge. See ~/.orchestra/tasks/t-cash/review.md', 22)]);
fill('o-t-sail', [say('user', 'can agents run on their own box?', 500), say('assistant', 'Yes: each agent gets its own Sailbox. It sleeps when idle.', 480)], { outbox: [
  { id: 'ob-1', kind: 'reply', text: 'use the small size for the tests', state: 'failed', error: 'the box did not answer in 60 s' },
  { id: 'ob-2', kind: 'reply', text: 'and end the box when the task is done', state: 'held', error: null },
  { id: 'ob-3', kind: 'reply', text: 'thanks', state: 'sending', error: null }] });
fill('o-t-ask', [say('user', 'analyse my chess games', 90), say('assistant', 'The implementer has a question about ratings.', 80)]);
fill('implementer-t-ask', [say('user', 'Your brief: ~/.orchestra/tasks/t-ask/impl-plan.md', 85),
  ask('Which rating should the analysis use?', [['Blitz', 'Most of the games'], ['Rapid', 'Fewer, longer games']], null)]);
fill('o-t-qq', [say('user', 'why is the watch loop slow?', 70),
  say('assistant', 'It lists all tmux sessions once per task. One listing is enough: **0.9 s** becomes **0.1 s**.', 65)]);
fill('lead-orchestra', [say('user', 'what is going on in this project?', 9),
  say('assistant', 'Three tasks are open. The GUI is being built, *Remote agents* is stuck in testing.', 8)], { activity: 'orchestra task list · 2 steps' });
fill('lead-finance', [say('user', 'show me the open pull requests', 200), say('assistant', 'One: #41, ready to merge.', 190)]);
fill('scratch-2', Array.from({ length: 150 }, (_, i) => (i % 3 === 0 ? say('user', `Question ${i / 3 + 1}: how does part ${i} work?`, 400 - i)
  : i % 3 === 1 ? tools() : say('assistant', i % 2 ? RICH : `Answer ${i}: it works by **reading** the file and \`parsing\` it.`, 400 - i))));
for (const [id, t] of threads) {
  if (!t.items.length && id !== 'o-t-empty' && id !== 'scratch-1') {
    fill(id, [say('user', 'Your brief is in the task folder.', 30), tools(), say('assistant', 'Done. All tests pass.', 20)]);
  }
}
const OLDER = Array.from({ length: 260 }, (_, i) => ({
  ...say(i % 2 ? 'assistant' : 'user', i % 2 ? `Older answer ${i}, with a \`detail\`.` : `Older question ${i}`, 3000 - i), id: `old-${i}` }));

const docBody = (t, key) => `# ${DOCS.find(d => d[0] === key)[1]}: ${t.title}

**Goal:** ${t.title}, without breaking what works today.

## How it works

\`\`\`text
 browser ──▶ /login ──▶ provider ──▶ /callback ──▶ /home
                                          │
                                          └─ cookie lost ✗ (Safari) ──▶ /login …
\`\`\`

## Decisions

| # | Decision | Reason | Rejected |
|---|---|---|---|
| D1 | \`SameSite=Lax\` | Safari keeps it after the redirect | a token in the address |
| D2 | One PR | small change | two PRs |

## Risks

- Old sessions end once.
`;

// ---- what the API answers ----

const taskOf = id => tasks.find(t => t.id === id);
const chatOf = id => chats.find(c => c.id === id);
/** In short what `Facts::needs` in src/web/state.rs does. */
function needs() {
  const need = (id, title, why, kind, taskId, chatId) => ({ id, title, why, kind, task_id: taskId, chat_id: chatId, push: kind !== 'stuck', tag: `need-${id}` });
  const open = tasks.filter(t => !phases.find(p => p.key === t.phase).hidden).map(t => {
    const asking = t.chats.map(chatOf).find(c => c.status === 'waiting');
    const n = t.needs_rohan;
    if (n) return need(t.id, t.title, `Approve the ${n.gate}`, 'approve', t.id, t.chats[0]);
    if (asking || t.asks.length) return need(t.id, t.title, t.asks[0] || 'Asks a question', 'answer', t.id, asking ? asking.id : t.chats[0]);
    return t.stuck && need(t.id, t.title, `Stuck: ${t.stuck}`, 'stuck', t.id, t.chats[0]);
  });
  const alone = chats.filter(c => !c.task_id && c.status === 'waiting').map(c => need(c.id, c.title, 'Asks a question', 'answer', null, c.id));
  return [...open.filter(Boolean), ...alone];
}
const state = () => ({ needs: needs(), user: 'rohan', host: 'mock', default_model: defaultModel, pi_model: 'sail/open-model-1',
  repos: projects.map(p => p.repo).filter(Boolean), phases, projects, tasks, chats, artifacts, spaces });

function chatBody(id, limit = 150) {
  const c = chatOf(id);
  if (!c) return null;
  const t = threads.get(id);
  const all = t.long ? OLDER.concat(t.items) : t.items;
  const items = all.slice(-limit);
  return { chat: c, task: taskOf(c.task_id) || null, earlier: all.length - items.length, items,
    live: t.live, shell: t.shell, activity: t.activity, prompt: c.status === 'waiting' ? t.prompt : null, queued: t.queued, outbox: t.outbox };
}

// ---- events ----

const streams = new Set();
function push(s) {
  const send = (event, body, key = event) => {
    const text = JSON.stringify(body);
    if (s.last[key] === text) return;
    s.last[key] = text;
    s.res.write(`event: ${event}\ndata: ${text}\n\n`);
  };
  send('state', state());
  for (const id of s.chats) {
    const body = chatBody(id);
    if (body) send('chat', body, `chat ${id}`);
  }
}
const changed = () => streams.forEach(push);

// ---- agents that answer ----

const later = (ms, f) => setTimeout(() => { f(); changed(); }, ms);
const ANSWER = `Good question. I looked at it, and here is what I found:

- The **event stream** sends the whole chat when it changed
- The page keeps every part that stayed the same

\`\`\`rust
fn route(req: &Req) -> Resp {
    match req.method.as_str() { "GET" => get(req), _ => post(req) }
}
\`\`\`

So nothing blinks while I am writing this.`;

function setStatus(id, status) {
  const c = chatOf(id);
  if (!c) return;
  c.status = status;
  c.last_activity = now();
  const t = taskOf(c.task_id);
  if (!t) return;
  const all = t.chats.map(x => chatOf(x).status);
  t.status = ['waiting', 'working', 'starting', 'ready'].find(s => all.includes(s)) || 'stopped';
  t.updated_at = now();
}

const turns = new Map();
function turn(id) {
  if (turns.has(id)) return;
  const th = threads.get(id);
  const me = { stop: false };
  turns.set(id, me);
  setStatus(id, 'working');
  th.activity = 'Reading files · 1 step';
  const item = { id: randomUUID(), type: 'tools', calls: [call('read', 'docs/web-gui.md', 'docs/web-gui.md', null)] };
  const steps = [
    () => th.items.push(item),
    () => { item.calls[0].output = '# The web GUI'; item.calls.push(call('shell', 'cargo check', 'cargo check', null)); th.activity = 'cargo check · 2 steps'; },
    () => { item.calls[1].output = 'Finished in 2.1s'; th.activity = 'Writing · 2 steps'; },
    ...ANSWER.match(/[\s\S]{1,24}/g).map((_, i) => () => { th.live = ANSWER.slice(0, (i + 1) * 24); }),
  ];
  const end = last => {
    th.live = null;
    th.activity = null;
    th.items.push(last);
    turns.delete(id);
    setStatus(id, 'ready');
  };
  const go = () => {
    const step = steps.shift();
    if (me.stop) end(note('Interrupted'));
    else if (step) { step(); setTimeout(go, 160); } else {
      end(say('assistant', ANSWER));
      if (th.queued.length) { th.items.push(...th.queued.splice(0).map(q => say('user', q))); turn(id); }
    }
    changed();
  };
  setTimeout(go, 400);
}

/** A `!` command: its output while it runs, then an item. */
function runShell(id, command) {
  const th = threads.get(id);
  const output = 'Open https://example.com/device?code=1\nCode: ABCD-1234';
  th.shell = { command, output, running: true, interrupted: false };
  setStatus(id, 'working');
  later(3000, () => {
    th.shell = null;
    th.items.push({ id: randomUUID(), type: 'shell', command, output: `${output}\nSigned in`, at: now() });
    setStatus(id, 'ready');
  });
}

const taken = new Map(); // msg_id: answer. A message is taken once.
function once(id, make) {
  if (id && taken.has(id)) return taken.get(id);
  const answer = make();
  if (id) taken.set(id, answer);
  return answer;
}

function message(id, b) {
  const th = threads.get(id);
  const text = [b.text, ...(b.images || []).map(i => `[Attached image: /root/.orchestra/uploads/${i}.jpg]`)].filter(Boolean).join('\n');
  const row = { id: randomUUID(), kind: 'reply', text, state: 'sending', error: null, at: Math.floor(Date.now() / 1000) };
  th.outbox.push(row);
  later(500, () => {
    if (/please fail/.test(text)) { row.state = 'failed'; row.error = 'the agent did not take it in 30 s'; return; }
    later(700, () => { th.outbox = th.outbox.filter(o => o !== row); }); // the real one goes late too
    if (chatOf(id).status === 'working') th.queued.push(text);
    else if (/^!\s*\S/.test(text)) runShell(id, text.slice(1).trim());
    else { th.items.push(say('user', text)); turn(id); }
  });
}

// Something moves in the background, as on a real day.
let calm = process.env.MOCK_CALM === '1';
let beat = 0;
setInterval(() => {
  if (calm) return;
  beat++;
  const th = threads.get('implementer-t-gui');
  if (th.items.length > 40) th.items.splice(0, 20);
  if (beat % 6 === 0) th.items.push(say('assistant', `Step ${beat}: the module compiles, now the tests.`));
  else if (beat % 3 === 0) th.items.push(tools());
  th.activity = `cargo test · ${beat} steps`;
  threads.get('o-t-gui').activity = `${['cargo test', 'Reading sidebar.js', 'node tests/web/drafts.mjs'][beat % 3]} · ${4 + beat} steps`;
  changed();
}, 2000);

// ---- the API ----

class Bad extends Error { constructor(status, text) { super(text); this.status = status; } }
const need = (x, what) => { if (!x) throw new Bad(404, `no such ${what}`); return x; };
const ok = message_ => ({ ok: true, ...(message_ && { message: message_ }) });
const APPROVED = { plan: 'Approved: go ahead with the plan.', merge: 'Approved: merge it.' };
const force = query => query.get('force') === '1';

function dropTask(t) {
  tasks = tasks.filter(x => x !== t);
  chats = chats.filter(x => x.task_id !== t.id);
}

const API = {
  'GET state': state,
  // pi's list is not there at the first question.
  'GET push': () => ({ key: '', renew: false, devices: [{ id: 'd1', name: 'iPhone', created_at: ago(9000), sent_at: ago(42), error: '' }] }),
  'GET models': () => ({ groups: modelsAsked++ ? models.groups : models.groups.slice(0, 2), loading: modelsAsked === 1 }),
  'PUT default-model': (_, b) => { defaultModel = b.model; return ok(); },
  'PUT phases/model': (key, b) => { need(phases.find(p => p.key === key), 'phase').model = b.model; return ok(); },
  'GET chats': (id, _, q) => need(chatBody(id, Number(q.get('limit')) || 150), 'chat'),
  'DELETE chats': (id, _, q) => {
    const c = need(chatOf(id), 'chat');
    if (id === 'scratch-2' && !force(q)) throw new Bad(409, 'It has 3 changed files that are not committed.');
    if (c.role === 'orchestrator') dropTask(taskOf(c.task_id));
    chats = chats.filter(x => x !== c);
    tasks.forEach(t => { t.chats = t.chats.filter(x => x !== id); });
    projects.forEach(p => { if (p.lead === id) p.lead = null; });
    return ok('Deleted');
  },
  'POST chats/messages': (id, b) => { need(chatOf(id), 'chat'); return once(b.msg_id, () => { message(id, b); return { ok: true, id: b.msg_id }; }); },
  'POST chats/interrupt': id => {
    if (turns.has(id)) turns.get(id).stop = true;
    else { threads.get(id).activity = null; setStatus(id, 'ready'); }
    return ok();
  },
  'POST chats/keys': (id, b) => {
    const th = need(threads.get(id), 'chat');
    if (th.prompt && b.keys) {
      const o = th.prompt.options.find(x => x.key === b.keys[0]);
      later(300, () => { th.prompt = null; th.items.push(note(`Answered: ${o ? o.label : b.keys.join(' ')}`)); turn(id); });
    }
    return ok();
  },
  'POST chats/model': (id, b) => {
    const c = need(chatOf(id), 'chat');
    c.switching = label(b.model);
    c.switch_error = null;
    if (/model-13$/.test(b.model)) { later(2500, () => Object.assign(c, { switching: null, switch_error: 'Sail does not know this model.' })); return ok(`Switching to ${label(b.model)}`); }
    later(2500, () => Object.assign(c, { switching: null, model: b.model, model_label: label(b.model), backend: b.model.split(':')[0] }));
    return ok(`Switching to ${label(b.model)}`);
  },
  'POST chats/rename': (id, b) => {
    need(chatOf(id), 'chat').title = b.title;
    const t = tasks.find(x => x.chats[0] === id);
    if (t) t.title = b.title;
    return ok();
  },
  'POST chats/stop': id => { setStatus(id, 'stopped'); return ok(); },
  'POST chats/resume': id => { setStatus(id, 'starting'); later(1500, () => setStatus(id, 'ready')); return ok(); },
  'POST tasks': (_, b) => once(b.msg_id, () => {
    const id = 't-' + randomUUID().slice(0, 8);
    const title = b.title || (b.text || 'New task').split('\n')[0].slice(0, 60);
    const t = task(id, title, b.phase || 'plan', { project: b.project || 'default', mode: b.mode || 'loop', model: b.model || null,
      status: 'starting', updated_at: now(), created_at: now(), chat: { status: 'starting', model: b.model || defaultModel } });
    threads.get(t.chats[0]).items = [say('user', b.text || '')];
    later(1200, () => turn(t.chats[0]));
    return { ok: true, task_id: id, chat_id: t.chats[0] };
  }),
  'POST tasks/move': (id, b) => { Object.assign(need(taskOf(id), 'task'), { phase: b.phase, needs_rohan: null }); return ok(`Moved to ${phases.find(p => p.key === b.phase).label}`); },
  'POST tasks/approve': (id, b) => {
    const t = need(taskOf(id), 'task');
    if (!t.needs_rohan || t.needs_rohan.gate !== b.gate) throw new Bad(409, 'This task does not wait for an approval.');
    message(t.chats[0], { text: APPROVED[b.gate] });
    later(1500, () => Object.assign(t, { needs_rohan: null, phase: b.gate === 'plan' ? 'implementation' : 'done' }));
    return ok();
  },
  'POST tasks/mode': (id, b) => { need(taskOf(id), 'task').mode = b.mode; return ok(`Mode: ${b.mode}`); },
  'POST tasks/model': (id, b) => { need(taskOf(id), 'task').model = b.model; return ok(b.model ? `Later sessions use ${label(b.model)}` : 'Later sessions use the defaults'); },
  'POST tasks/project': (id, b) => {
    need(taskOf(id), 'task').project = b.project;
    chats.forEach(c => { if (c.task_id === id) c.project = b.project; });
    return ok();
  },
  'DELETE tasks': (id, _, q) => {
    const t = need(taskOf(id), 'task');
    if (t.status === 'working' && !force(q)) throw new Bad(409, 'Its branch has 2 commits that are not merged.');
    dropTask(t);
    return ok('Deleted');
  },
  'POST lead': (_, b) => once(b.msg_id, () => {
    const p = need(projects.find(x => x.name === b.project), 'project');
    const started = !p.lead;
    if (started) { p.lead = `lead-${p.name}`; chat(p.lead, { title: `${p.name} orchestrator`, role: 'lead', project: p.name }); }
    message(p.lead, b);
    return { ok: true, chat_id: p.lead, started };
  }),
  'POST projects': (_, b) => {
    if (projects.some(p => p.name === b.name)) throw new Bad(409, 'There is a project of that name.');
    projects.push({ name: b.name, repo: b.repo || null, mode: 'loop', lead: null, models: {} });
    return { ok: true, name: b.name };
  },
  'PATCH projects': (name, b) => {
    const p = need(projects.find(x => x.name === name), 'project');
    if (b.name) for (const x of [...tasks, ...chats, ...artifacts]) if (x.project === name) x.project = b.name;
    Object.assign(p, b);
    return { ok: true, name: p.name };
  },
  'DELETE projects': name => {
    const at = projects.findIndex(p => p.name === name);
    need(at > 0, 'project');
    if (tasks.some(t => t.project === name && t.phase !== 'done')) throw new Bad(409, 'It has open tasks. Finish, move or delete them first.');
    projects.splice(at, 1);
    tasks.forEach(t => { if (t.project === name) t.project = 'default'; });
    return ok('Deleted');
  },
  // A new one shows the page of the first port.
  'POST spaces': (_, b) => {
    const id = b.name.toLowerCase().replace(/[^a-z0-9]+/g, '-');
    if (spaces.some(s => s.id === id)) throw new Bad(409, `${b.name} already shows that address.`);
    spaces.push({ id, name: b.name, icon: b.icon || '', address: b.address, port: PORT + 1 });
    return { ok: true, id, port: PORT + 1, note: null };
  },
  'DELETE spaces': id => { need(spaces.find(s => s.id === id), 'space'); spaces = spaces.filter(s => s.id !== id); return { ok: true, note: null }; },
  'POST artifacts/open': id => { need(artifacts.find(x => x.id === id), 'artifact'); return { url: `http://127.0.0.1:${PORT}/mock/page/${id}`, status: 'live' }; },
  'DELETE artifacts': id => { artifacts.splice(artifacts.findIndex(x => x.id === id), 1); return ok(); },
};

function api(method, [first, id, act, ...rest], b, query) {
  if (method === 'PUT' && first === 'projects' && act === 'phases' && rest[1] === 'model') {
    const { models: own } = need(projects.find(p => p.name === id), 'project');
    const { key } = need(phases.find(p => p.key === rest[0]), 'phase');
    if (b.model) own[key] = b.model;
    else delete own[key];
    return ok();
  }
  if (method === 'GET' && first === 'docs') {
    const t = need(taskOf(id), 'task');
    const d = need(t.docs.find(x => x.key === act), 'document');
    if (!d.exists) throw new Bad(404, 'this document is not written yet');
    return { key: act, label: d.label, title: t.title, status: d.status, body: docBody(t, act) };
  }
  const f = need(API[`${method} ${first}${act ? '/' + act : ''}`], 'address');
  return f(id, b, query);
}

function outbox(id, act) {
  for (const th of threads.values()) {
    const m = th.outbox.find(o => o.id === id);
    if (!m) continue;
    const drop = () => { th.outbox = th.outbox.filter(o => o !== m); };
    if (act === 'discard') drop();
    else { Object.assign(m, { state: 'sending', error: null }); later(900, () => { drop(); th.items.push(say('user', m.text)); }); }
    return ok();
  }
  throw new Bad(404, 'this message is gone');
}

function page(id) {
  const a = artifacts.find(x => x.id === id) || { title: id, version: 0 };
  const bars = [40, 55, 48, 70, 62, 80, 76, 90, 84, 60, 95, 100].map(h => `<i style="height:${h}%"></i>`).join('');
  return `<!doctype html><meta charset=utf-8><meta name=viewport content="width=device-width"><title>${a.title}</title>
<style>body{font:16px system-ui;margin:32px;color:#223;background:#fff}div{display:flex;align-items:flex-end;gap:10px;height:240px;margin:24px 0}
i{flex:1;background:#d77757;border-radius:6px 6px 0 0}</style><h1>${a.title}</h1><p>Version ${a.version}</p><div>${bars}</div>`;
}

// ---- HTTP ----

const knobs = { fail: 0, status: 0, slow: 0 };
const log = [];
const wait = ms => new Promise(r => setTimeout(r, ms));
function json(res, status, body) {
  res.writeHead(status, { 'Content-Type': 'application/json; charset=utf-8', 'Cache-Control': 'no-store' });
  res.end(JSON.stringify(body));
}

function mock(name, b, res) {
  if (name === 'fail') { knobs.fail = b.times; knobs.status = b.status || 0; }
  else if (name === 'slow') knobs.slow = b.ms;
  else if (name === 'calm') calm = b.on;
  else if (name === 'drop') streams.forEach(s => s.res.destroy());
  else if (name === 'log') return json(res, 200, log);
  else if (name.startsWith('page/')) { res.writeHead(200, { 'Content-Type': TYPES['.html'] }); return res.end(page(name.slice(5))); }
  json(res, 200, {});
}

function events(ids, res) {
  res.writeHead(200, { 'Content-Type': 'text/event-stream', 'Cache-Control': 'no-store' });
  const s = { res, chats: (ids || '').split(',').filter(Boolean), last: {} };
  streams.add(s);
  const alive = setInterval(() => res.write(': \n\n'), 15000);
  res.on('close', () => { streams.delete(s); clearInterval(alive); });
  push(s);
}

async function file(name, res) {
  if (name.startsWith('..')) throw new Bad(404, 'not found');
  let body;
  try { body = await readFile(join(WEB, name)); } catch (e) {
    if (!name.endsWith('.css')) throw new Bad(404, 'not found');
    body = ''; // another part's sheet, not merged yet
  }
  res.writeHead(200, { 'Content-Type': TYPES[extname(name)] || 'application/octet-stream', 'Cache-Control': 'no-store',
    'Content-Security-Policy': CSP, 'X-Content-Type-Options': 'nosniff' });
  res.end(body);
}

http.createServer(async (req, res) => {
  const url = new URL(req.url, `http://localhost:${PORT}`);
  const chunks = [];
  for await (const x of req) chunks.push(x);
  const isJson = /json/.test(req.headers['content-type'] || '');
  const p = url.pathname;
  try {
    let b = {};
    if (isJson) try { b = JSON.parse(Buffer.concat(chunks).toString() || '{}'); } catch (e) { throw new Bad(400, 'invalid json'); }
    if (p.startsWith('/mock/')) return mock(p.slice(6), b, res);
    if (p.startsWith('/a/')) { res.writeHead(302, { Location: `/mock/page/${p.slice(3)}` }); return res.end(); }
    if (p === '/api/v2/events') return events(url.searchParams.get('chat'), res);
    if (!p.startsWith('/api/')) return await file(normalize(p === '/' ? 'index.html' : p.slice(1)), res);
    const write = req.method !== 'GET';
    if (write) {
      log.push({ method: req.method, path: decodeURIComponent(p), body: b });
      if (knobs.slow) await wait(knobs.slow);
      if (knobs.fail > 0) {
        knobs.fail--;
        if (knobs.status) throw new Bad(knobs.status, 'the test asked for this error');
        return req.socket.destroy();
      }
    }
    const parts = p.split('/').slice(2).map(decodeURIComponent);
    let answer;
    if (parts[0] === 'uploads') answer = { id: randomUUID().slice(0, 12) };
    else if (parts[0] === 'outbox') answer = outbox(parts[1], parts[2]);
    else if (parts[0] === 'v2') answer = api(req.method, parts.slice(1), b, url.searchParams);
    else throw new Bad(404, 'not found');
    json(res, 200, answer);
    if (write) changed();
  } catch (e) {
    json(res, e.status || 500, { error: e.message });
  }
}).listen(PORT, '127.0.0.1', () => console.log(`mock orchestra on http://127.0.0.1:${PORT}`));

// The apps of the two spaces.
for (const n of [1, 2]) {
  http.createServer((req, res) => {
    const space = spaces.find(s => s.port === PORT + n) || { name: 'Removed' };
    res.writeHead(200, { 'Content-Type': TYPES['.html'] });
    res.end(`<!doctype html><meta charset=utf-8><meta name=viewport content="width=device-width"><title>${space.name}</title>
<style>body{font:16px system-ui;margin:32px;color:#223;background:#fff}</style><h1>${space.name}</h1><p>A small app on its own port.</p><input placeholder="Type here">`);
  }).listen(PORT + n, '127.0.0.1');
}
