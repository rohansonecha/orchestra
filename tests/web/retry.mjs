// A request without an answer is sent again (retryLost in tui/web/js/api.js).
//   node tests/web/retry.mjs
import assert from 'node:assert';
import { ApiError, retryLost } from '../../tui/web/js/api.js';

const lost = () => new ApiError('No answer', 0);
// Runs retryLost with `answers` in turn (the last one again and again); an
// Error is thrown. Each call takes `ms`, each wait as long as asked.
async function run(answers, ms = 0) {
  let time = 1e12, calls = 0;
  const waits = [];
  const send = async () => {
    const a = answers[Math.min(calls++, answers.length - 1)];
    time += ms;
    if (a instanceof Error) throw a;
    return a;
  };
  const wait = async n => { waits.push(n); time += n; };
  const got = await retryLost(send, { wait, now: () => time }).catch(e => e);
  return { got, calls, waits };
}

// Lost twice, then answered.
assert.deepEqual(await run([lost(), lost(), 'ok']), { got: 'ok', calls: 3, waits: [500, 1500] });

// Never answered: the error, after 4 calls.
{
  const r = await run([lost()]);
  assert.equal(r.got.status, 0);
  assert.equal(r.calls, 4);
  assert.deepEqual(r.waits, [500, 1500, 3000]);
}

// orchestra answered with an error: not again.
{
  const r = await run([new ApiError('x', 500)]);
  assert.equal(r.got.status, 500);
  assert.equal(r.calls, 1);
}

// A call that took 15 s already: not again.
{
  const r = await run([lost()], 15000);
  assert.equal(r.got.status, 0);
  assert.equal(r.calls, 1);
}

console.log('web retry: ok');
