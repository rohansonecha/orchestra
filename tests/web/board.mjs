// What the board shows (tui/web/js/boardlogic.js).
//   node tests/web/board.mjs
import assert from 'node:assert';
import { LEADS, boxLabel, cardFacts, columns, count, docChips, gatesPassed, messageId, phaseModel, shownRows, startsAs, taskRows } from '../../tui/web/js/boardlogic.js';
import { needsRohan } from '../../tui/web/js/store.js';

const phases = [
  { key: 'investigate', label: 'Investigate', gate: null },
  { key: 'plan', label: 'Plan', gate: null },
  { key: 'implementation', label: 'Implementation', gate: 'plan' },
  { key: 'testing', label: 'Testing', gate: null },
  { key: 'done', label: 'Done', gate: 'merge', hidden: true },
];
const task = (id, phase, more = {}) => ({ id, phase, project: 'default', created_at: 1, chats: [], asks: [], ...more });
const state = {
  phases,
  projects: [{ name: 'default', lead: 'L1' }, { name: 'web', lead: null }, { name: 'old', lead: 'gone' }],
  chats: [
    { id: 'L1', role: 'lead', status: 'ready' },
    { id: 'o1', role: 'orchestrator', model_label: 'opus' },
    { id: 'w1', role: 'implementer', remote: { state: 'sleeping' } },
  ],
  tasks: [
    task('a', 'plan', { created_at: 5 }),
    task('b', 'plan', { created_at: 9, chats: ['o1', 'w1', 'missing'] }),
    task('c', 'plan', { created_at: 2, needs_rohan: { doc: 'plan', gate: 'plan' } }),
    task('d', 'plan', { created_at: 20, parent_id: 'a' }),
    task('e', 'implementation', { project: 'web', parent_id: 'a' }),
    task('f', 'removed-phase'),
  ],
  artifacts: [{ id: 'x', task_id: 'b' }, { id: 'y', task_id: null }],
};
const ids = (cols, key) => cols.find(c => c.key === key).tasks.map(t => t.id);

// What waits for Rohan first, then the newest; a sub-task follows its parent.
const all = columns(state, null);
assert.deepEqual(all.map(c => c.key), [LEADS, 'investigate', 'plan', 'implementation', 'testing', 'done', '']);
assert.deepEqual(ids(all, 'plan'), ['c', 'b', 'a', 'd']);
assert.deepEqual(ids(all, 'implementation'), ['e']);
assert.deepEqual(ids(all, ''), ['f']);
assert.equal(count(all[0]), 1);
assert.equal(count(all[2]), 4);

// So does a task with a session that is failing.
const failing = state.tasks.map(t => (t.id === 'a' ? { ...t, errors: ['failing: 400: too long'] } : t));
assert.deepEqual(ids(columns({ ...state, tasks: failing }, null), 'plan'), ['a', 'd', 'c', 'b']);

// One project only.
const web = columns({ ...state, tasks: state.tasks.filter(t => t.id !== 'f') }, 'web');
assert.equal(web.length, 6);
assert.equal(count(web[0]), 0);
assert.deepEqual(ids(web, 'plan'), []);
assert.deepEqual(ids(web, 'implementation'), ['e']);

// Nothing loaded yet.
assert.equal(columns({}, null).length, 1);

// Approvals a move passes: only forward, also over several phases.
assert.deepEqual(gatesPassed(phases, 'plan', 'implementation'), ['plan']);
assert.deepEqual(gatesPassed(phases, 'investigate', 'done'), ['plan', 'merge']);
assert.deepEqual(gatesPassed(phases, 'implementation', 'testing'), []);
assert.deepEqual(gatesPassed(phases, 'testing', 'plan'), []);

// A card's facts.
const b = cardFacts(state, state.tasks[1]);
assert.equal(b.model, 'opus');
assert.deepEqual(b.workers.map(c => c.id), ['w1']);
assert.deepEqual(b.artifacts.map(a => a.id), ['x']);
assert.equal(boxLabel(b.boxes[0].remote), 'asleep');
assert.deepEqual(cardFacts(state, state.tasks[0]).subtasks.map(t => t.id), ['d', 'e']);
assert.equal(cardFacts(state, state.tasks[3]).parent.id, 'a');

// Status lines.
assert.deepEqual(docChips({ state: 'in_review', waiting_for: 'rohan', round: 2 }).map(c => c.text),
  ['In review', 'Waiting for you', 'Round 2']);
assert.deepEqual(docChips({ state: 'done', waiting_for: 'none', round: 1 }).map(c => c.text), ['Done']);
assert.deepEqual(docChips(null), []);

// The same thing sent again keeps its id; anything else gets a new one.
let n = 0;
const fresh = () => `id-${++n}`;
const first = messageId(null, 'hello', fresh);
assert.equal(messageId(first, 'hello', fresh).id, first.id);
assert.notEqual(messageId(first, 'hello!', fresh).id, first.id);

// What the new task page promises.
assert.match(startsAs(phases[1], 'loop'), /asks you before/);
assert.match(startsAs(phases[1], 'autopilot'), /by itself/);
assert.equal(startsAs(phases[2], 'loop'), 'An agent starts on it in Implementation.');

// The sidebar: a task is one row until one of its chats is open.
const nested = {
  phases,
  chats: [{ id: 'cp', status: 'ready' }, { id: 'wp', status: 'waiting' }, { id: 'cs', status: 'ready' }, { id: 'cg', status: 'ready' }, { id: 'cq', status: 'ready' }],
  tasks: [
    task('p', 'plan', { created_at: 9, chats: ['cp', 'wp'] }),
    task('s', 'plan', { created_at: 8, chats: ['cs'], parent_id: 'p' }),
    task('g', 'plan', { created_at: 7, chats: ['cg'], parent_id: 's', needs_rohan: { doc: 'plan', gate: 'plan' } }),
    task('q', 'plan', { created_at: 6, chats: ['cq'] }),
    task('z', 'done', { created_at: 5, chats: ['cz'] }),
    task('o', 'plan', { created_at: 4, chats: ['co'], parent_id: 'z', stuck: 'no answer' }),
  ],
  // What the server decides (src/web/state.rs).
  needs: [
    { id: 'p', title: 'P', why: 'Asks a question', kind: 'answer', task_id: 'p', chat_id: 'wp', push: false, tag: 'need-1' },
    { id: 'g', title: 'G', why: 'Approve the plan', kind: 'approve', task_id: 'g', chat_id: 'cg', push: true, tag: 'need-2' },
    { id: 'o', title: 'O', why: 'Stuck: no answer', kind: 'stuck', task_id: 'o', chat_id: null, push: false, tag: 'need-3' },
  ],
};
const asks = new Set(needsRohan(nested).map(n => n.id));
assert.deepEqual(needsRohan(nested).map(n => n.href), ['#/chat/wp', '#/chat/cg', '#/board/default']);
assert.equal(needsRohan(nested)[0].chat.id, 'wp');
assert.equal(needsRohan(nested)[1].task.id, 'g');
assert.deepEqual([needsRohan(null), needsRohan({})], [[], []]);
const { rows: every } = taskRows(nested, 'default');
const side = (...chats) => shownRows(nested, every, chats, asks).map(r => `${r.task.id}${r.depth}${r.waits ? ` ${r.waits}` : ''}`);
assert.deepEqual(side(), ['p0 2', 'q0', 'o0 1'], 'one row each; a sub-task of a finished task stands alone');
assert.deepEqual(side('cq'), ['p0 2', 'q0', 'o0 1']);
assert.deepEqual(side('cp'), ['p0 1', 's1 1', 'q0', 'o0 1'], 'the number goes to the row that hides it');
assert.deepEqual(side('wp'), side('cp'), 'a worker is in its task');
assert.deepEqual(side('cg'), ['p0 1', 's1', 'g2 1', 'q0', 'o0 1'], 'the tasks above stay open');
const two = { ...nested, tasks: [...nested.tasks, task('r', 'plan', { created_at: 3, chats: ['cr'], parent_id: 'q' })] };
const both = chats => shownRows(two, taskRows(two, 'default').rows, chats, asks).map(r => `${r.task.id}${r.depth}`);
assert.deepEqual(both(['cp', 'cq']), ['p0', 's1', 'q0', 'r1', 'o0'], 'two open chats: the sub-tasks of both');
assert.deepEqual(both(['cq']), ['p0', 'q0', 'r1', 'o0']);

// The chats whose unsent messages a row marks: its workers' too, which have no row.
const marks = (...chats) => shownRows(nested, every, chats, asks).map(r => `${r.task.id}: ${r.chats.join(' ')}`);
assert.deepEqual(marks(), ['p: cp wp cs cg', 'q: cq', 'o: co'], 'also those of hidden sub-tasks');
assert.deepEqual(marks('cp'), ['p: cp wp', 's: cs cg', 'q: cq', 'o: co'], 'an open row leaves only its sub-tasks to the rows below it');
assert.deepEqual(marks('cg'), ['p: cp wp', 's: cs', 'g: cg', 'q: cq', 'o: co']);
assert.deepEqual(nested.tasks[0].chats, ['cp', 'wp'], 'the state is not changed');

// A project's own model, the phase's, the default.
const own = { default_model: 'claude:opus' };
const [mine, codex] = [{ name: 'web', models: { plan: 'claude:haiku' } }, { key: 'plan', model: 'codex' }];
assert.equal(phaseModel(own, mine, codex), 'claude:haiku');
assert.equal(phaseModel(own, { name: 'x', models: {} }, codex), 'codex');
assert.equal(phaseModel(own, mine, { key: 'testing', model: null }), 'claude:opus');

console.log('board: ok');
