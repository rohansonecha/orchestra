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

const groups = [
  { label: 'Claude Code', models: [{ spec: 'claude', label: 'Default' }, { spec: 'claude:opus', label: 'opus' }] },
  { label: 'Codex', models: [{ spec: 'codex', label: 'Default' }] },
];
const shown = (query, recent) => modelGroups(groups, query, recent).map(g => [g.label, ...g.models.map(m => m.label)]);
assert.deepEqual(shown('', []), [['Claude Code', 'Claude Code default', 'opus'], ['Codex', 'Codex default']]);
assert.deepEqual(shown('', ['codex', 'claude:opus']), [['Recent', 'Codex default', 'opus'], ['Claude Code', 'Claude Code default']]);
assert.deepEqual(shown('opus', ['claude:opus']), [['Claude Code', 'opus']]);
console.log('pending: ok');
