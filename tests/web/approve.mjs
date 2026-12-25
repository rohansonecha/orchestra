// An approval pressed again after no answer is the same message, and one of a
// later round is not (tui/web/js/api.js).
//   node tests/web/approve.mjs
import assert from 'node:assert';
import { sendApproval } from '../../tui/web/js/api.js';

const ids = [];
let reply = null; // null: no answer comes
globalThis.fetch = async (url, { body }) => {
  assert.equal(url, 'api/v2/tasks/t1/approve');
  ids.push(JSON.parse(body).msg_id);
  if (!reply) throw new TypeError('network');
  return { ok: reply < 400, status: reply, text: async () => '{}' };
};
const press = () => sendApproval('t1', 'plan').catch(e => e.status);
let now = 1e12;
Date.now = () => now;

await press(); await press();
assert.equal(ids[0], ids[1], 'no answer: the same message');
assert.match(ids[0], /^[A-Za-z0-9-]{8,64}$/); // serve::message_id
reply = 200; await press();
assert.equal(ids[2], ids[0]);
await press();
assert.notEqual(ids[3], ids[2], 'answered: the next one is new');
reply = 409; await press(); await press();
assert.notEqual(ids[5], ids[4], 'refused: the next one is new');
reply = null; await press(); now += 3 * 60 * 1000; await press();
assert.notEqual(ids[7], ids[6], 'a later round is not swallowed');
console.log('approve: ok');
