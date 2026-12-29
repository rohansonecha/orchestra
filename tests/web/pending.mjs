// A message is shown once: on its way, or in the conversation
// (tui/web/js/store.js); a model stands in the list once (modelpicker.js).
//   node tests/web/pending.mjs
import assert from 'node:assert';
import { undelivered } from '../../tui/web/js/store.js';

globalThis.document = { addEventListener() {} }; // ui.js listens for keys
const { modelGroups } = await import('../../tui/web/js/modelpicker.js');

const user = (id, text) => ({ id, type: 'user', text });
const row = (id, text, state = 'sending') => ({ id, text, state });
const ids = rows => rows.map(r => r.id);

const old = [user('1', 'yes'), { id: '2', type: 'assistant', text: 'ok' }];
const a = row('a', 'yes');
assert.deepEqual(ids(undelivered([a], old)), ['a'], 'an equal text from before is another message');
assert.deepEqual(ids(undelivered([a], [...old, user('3', 'yes\n')])), [], 'it arrived');
const b = row('b', 'go on'), c = row('c', 'go on');
undelivered([b, c], old);
assert.deepEqual(ids(undelivered([b, c], [...old, user('4', 'go on')])), ['c'], 'one item is one message');
undelivered([row('d', 'hm')], old);
assert.deepEqual(ids(undelivered([row('d', 'hm', 'failed')], [...old, user('5', 'hm')])), ['d'], 'a failed one stays');
undelivered([row('e', 'first')], []);
assert.deepEqual(ids(undelivered([row('e', 'first')], [user('1', 'first')])), [], 'the first message of a chat');
undelivered([row('f', 'x')], old);
assert.deepEqual(ids(undelivered([row('f', 'x')], [user('9', 'x')])), ['f'], 'the item it was seen at is gone');

const timed = [...old, { ...user('3', 'yes'), at: 100 }];
const at = (id, text, time, state) => ({ ...row(id, text, state), at: time });
assert.deepEqual(ids(undelivered([at('g', 'yes', 100)], timed)), [], 'seen together with its item');
assert.deepEqual(ids(undelivered([at('h', 'yes', 101)], timed)), ['h'], 'an equal text from before, by its time');
assert.deepEqual(ids(undelivered([at('i', 'yes', 100, 'failed')], timed)), ['i'], 'a failed one stays, whatever the time');
undelivered([at('j', 'x', 100)], old);
assert.deepEqual(ids(undelivered([at('j', 'x', 100)], [{ ...user('9', 'x'), at: 100 }])), [], 'its mark is gone, the time tells');
assert.deepEqual(ids(undelivered([row('k', 'go on')], old, ['go on'])), [], 'the agent has it in its queue');
assert.deepEqual(ids(undelivered([row('l', 'go on'), row('m', 'go on')], old, ['go on'])), ['m'], 'one queued text is one message');

const q = at('n', 'apple', 105, 'queued');
assert.deepEqual(ids(undelivered([q], old)), ['n'], 'in the queue: it stays while nothing has its text');
assert.deepEqual(ids(undelivered([q], [...old, user('6', 'apple')])), [], 'taken in: its row goes a moment later');
assert.deepEqual(ids(undelivered([at('o', 'pear', 105, 'queued')], old, ['pear'])), [], 'the agent lists it itself');
const s1 = at('p', 'plum', 100), s2 = at('r', 'plum', 101), q1 = at('s', 'plum', 105, 'queued');
assert.deepEqual(ids(undelivered([s1, q1], old)), ['s'], 'queued now: no longer being sent');
assert.deepEqual(ids(undelivered([s1, s2, q1], old)), ['r', 's'], 'one queued row is one message');
assert.deepEqual(ids(undelivered([s1, q1], [...old, user('7', 'plum')])), [], 'taken in while both rows are there');
assert.deepEqual(ids(undelivered([at('t', 'plum', 106), q1], old)), ['t', 's'], 'sent again later');

const shell = { id: '3', type: 'shell', command: 'ls -la', output: '' };
undelivered([row('sh1', '! ls -la')], old);
assert.deepEqual(ids(undelivered([row('sh1', '! ls -la')], [...old, shell])), [], 'a command that ended');
assert.deepEqual(ids(undelivered([row('sh2', '! ls -la')], old, ['!ls -la'])), [], 'a command that runs');
assert.deepEqual(ids(undelivered([row('sh3', '! ls')], old, ['!ls -la'])), ['sh3'], 'another command');

const groups = [
  { label: 'Claude Code', models: [{ spec: 'claude', label: 'Default' }, { spec: 'claude:opus', label: 'opus' }] },
  { label: 'Codex', models: [{ spec: 'codex', label: 'Default' }] },
];
const shown = (query, recent) => modelGroups(groups, query, recent).map(g => [g.label, ...g.models.map(m => m.label)]);
assert.deepEqual(shown('', []), [['Claude Code', 'Claude Code default', 'opus'], ['Codex', 'Codex default']]);
assert.deepEqual(shown('', ['codex', 'claude:opus']), [['Recent', 'Codex default', 'opus'], ['Claude Code', 'Claude Code default']]);
assert.deepEqual(shown('opus', ['claude:opus']), [['Claude Code', 'opus']]);
console.log('pending: ok');
