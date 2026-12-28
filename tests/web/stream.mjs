// Which chats the page's event stream asks for: those on screen, or none.
// The server keeps the agents of these chats running (tui/src/idle.rs).
//   node tests/web/stream.mjs
import assert from 'node:assert';

const streams = []; // every EventSource opened: {url, closed, on}
const timers = [];  // every setTimeout: {f, ms, cleared}
const on = {};      // what the page listens to on window and document
const listen = (name, f) => { on[name] = f; };

globalThis.window = { addEventListener: listen };
globalThis.document = { visibilityState: 'hidden', addEventListener: listen };
globalThis.location = { hash: '#/chat/C1' };
const setHash = (state, title, hash) => { location.hash = hash; };
globalThis.history = { state: null, pushState: setHash, replaceState: setHash };
globalThis.EventSource = class {
  constructor(url) { this.url = url; this.closed = false; this.on = {}; streams.push(this); }
  addEventListener(name, f) { this.on[name] = f; }
  close() { this.closed = true; }
};
globalThis.fetch = () => new Promise(() => {}); // no answer
globalThis.setTimeout = (f, ms) => timers.push({ f, ms, cleared: false });
globalThis.clearTimeout = id => { if (id) timers[id - 1].cleared = true; };
globalThis.setInterval = () => 0;

const { applyView, focusPane, setMany, start, store } = await import('../../tui/web/js/store.js');
const { dropAt, panesOf, showChat } = await import('../../tui/web/js/panetree.js');

/** The chats the one open stream asks for; null when it asks for none. */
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

const chats = ['C1', 'C2'].map(id => ({ id }));
const state = { chats, tasks: [], artifacts: [{ id: 'a1', chat_id: 'C1', task_id: null }], needs: [], phases: [], projects: [], spaces: [] };
streams.at(-1).on.state({ data: JSON.stringify(state) });
assert.equal(store.get().state.chats.length, 2);

go('#/board', null);
go('#/settings', null);
go('#/', null);
go('#/chat/C1', 'C1');
go('#/artifact/a1', 'C1'); // the chat stays beside it
go('#/chat/C2', 'C2');
go('#/board', null);

// Two chats side by side: one stream for both, whichever has the focus.
setMany(true);
applyView(dropAt(showChat(null, 'C1'), 'C2', 950, 300, 1000, 600).view);
assert.equal(streamed('two panes'), 'C1,C2');
assert.equal(location.hash, '#/chat/C2', 'the address of the one in focus');
const opened = streams.length;
focusPane(panesOf(store.get().view.tree).find(p => p.chat === 'C1').id);
assert.equal(location.hash, '#/chat/C1');
assert.equal(streams.length, opened, 'the focus opens no stream');
go('#/board', null);
go('#/chat/C1', 'C1,C2');
setMany(false);
assert.equal(streamed('no room for two'), 'C1');
console.log('stream: ok');
