// Which chat the page's event stream asks for: the one on screen, or none.
// The server keeps the agent of that chat running (tui/src/idle.rs).
//   node tests/web/stream.mjs
import assert from 'node:assert';

const streams = []; // every EventSource opened: {url, closed}
const timers = [];  // every setTimeout: {f, ms, cleared}
const on = {};      // what the page listens to on window and document
const listen = (name, f) => { on[name] = f; };

globalThis.window = { addEventListener: listen };
globalThis.document = { visibilityState: 'hidden', addEventListener: listen };
globalThis.location = { hash: '#/chat/C1' };
globalThis.EventSource = class {
  constructor(url) { this.url = url; this.closed = false; streams.push(this); }
  addEventListener() {}
  close() { this.closed = true; }
};
globalThis.fetch = () => new Promise(() => {}); // no answer
globalThis.setTimeout = (f, ms) => timers.push({ f, ms, cleared: false });
globalThis.clearTimeout = id => { if (id) timers[id - 1].cleared = true; };
globalThis.setInterval = () => 0;

const { start } = await import('../../tui/web/js/store.js');

/** The chat the one open stream asks for; null when it asks for none. */
function streamed(step) {
  const open = streams.filter(s => !s.closed);
  assert.equal(open.length, 1, `${step}: one open stream`);
  return new URL(open[0].url, 'http://x/').searchParams.get('chat');
}
function go(hash, chat) {
  location.hash = hash;
  on.hashchange();
  assert.equal(streamed(hash), chat, hash);
}

// Loaded in a background tab: the stream ends after a minute.
start();
assert.equal(streamed('start'), 'C1');
const minute = timers.filter(t => t.ms === 60000 && !t.cleared);
assert.equal(minute.length, 1, 'hidden from the start: a timer of a minute');
minute[0].f();
assert.ok(streams.every(s => s.closed), 'hidden for a minute: no stream');

document.visibilityState = 'visible';
on.visibilitychange();
assert.equal(streamed('visible'), 'C1');

go('#/board', null);
go('#/settings', null);
go('#/', null);
go('#/chat/C1', 'C1');
go('#/artifact/a1', 'C1'); // the chat stays beside it
go('#/chat/C2', 'C2');
go('#/board', null);
console.log('stream: ok');
