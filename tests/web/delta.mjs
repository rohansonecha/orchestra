// What an `event: chat_delta` does to the chat on the page
// (tui/web/js/store.js, docs/web-gui.md).
//   node tests/web/delta.mjs
import assert from 'node:assert';
import { applyDelta } from '../../tui/web/js/store.js';

const item = (id, text = id) => ({ id, type: 'assistant', text });
const chat = { id: 'c' };
const prev = { chat, live: 'wri', earlier: 5, items: [item('a'), item('b'), item('c')] };

const next = applyDelta(prev, { chat, live: null, after: 'b', total: 9, items: [item('c', 'more'), item('d')] });
assert.deepEqual(next.items.map(i => i.text), ['a', 'b', 'more', 'd']);
assert.equal(next.live, null);
assert.equal(next.earlier, 5);
assert.ok(!('after' in next) && !('total' in next));
assert.equal(next.items[0], prev.items[0], 'what stays is the same object');

assert.equal(applyDelta(prev, { chat, after: 'c', total: 8, items: [] }).items.length, 3);
// The page lacks what it builds on: it asks for the whole chat.
assert.equal(applyDelta(prev, { chat, after: 'x', total: 9, items: [] }), null);
assert.equal(applyDelta(null, { chat, after: 'a', total: 9, items: [] }), null);
assert.equal(applyDelta(prev, { chat: { id: 'other' }, after: 'a', total: 9, items: [] }), null);
console.log('delta: ok');
