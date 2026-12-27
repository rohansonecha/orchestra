// The service worker (tui/web/sw.js), with stand-ins for what a browser gives it.
//   node tests/web/push.mjs
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';

const CODE = readFileSync(new URL('../../tui/web/sw.js', import.meta.url), 'utf8');
const ROOT = 'https://box.ts.net:8443/';

/** A browser with sw.js in it. `offline`: requests get no answer. */
async function start({ windows = [], offline = false, closing = true } = {}) {
  const on = {}, stores = new Map([['orchestra-shell-0', new Map()], ['other', new Map()]]);
  const w = { shown: [], opened: [], badge: null, offline, stores };
  const key = r => (typeof r === 'string' ? r : r.url);
  const fetched = async r => {
    if (w.offline) throw new TypeError('no answer');
    return new Response(`from the server: ${key(r)}`, { status: w.status || 200 });
  };
  const cache = name => {
    if (!stores.has(name)) stores.set(name, new Map());
    const m = stores.get(name);
    return {
      put: async (k, v) => { m.set(key(k), v); },
      addAll: async list => { for (const r of list) m.set(key(r), await fetched(r)); },
    };
  };
  const self = {
    addEventListener: (name, f) => { on[name] = f; },
    skipWaiting: () => {},
    registration: {
      scope: ROOT,
      showNotification: async (title, o) => {
        w.shown = w.shown.filter(n => n.tag !== o.tag);
        w.shown.push({ title, ...o, close() { w.shown = w.shown.filter(n => n !== this); } });
      },
      getNotifications: async () => { if (!closing) throw new Error('not here'); return [...w.shown]; },
    },
    navigator: { setAppBadge: async n => { w.badge = n; } },
    clients: { claim: async () => {}, matchAll: async () => windows, openWindow: async url => { w.opened.push(url); } },
  };
  const caches = {
    open: async name => cache(name), keys: async () => [...stores.keys()], delete: async name => stores.delete(name),
    match: async (k, { cacheName }) => stores.get(cacheName).get(key(k))?.clone(),
  };
  vm.runInNewContext(CODE, { self, caches, URL, Request, Response, Error, setTimeout, clearTimeout, fetch: fetched });
  /** Sends an event; answers what the worker answered, if it did. */
  w.send = async (name, event = {}) => {
    const jobs = [];
    let answer = null;
    on[name]({ waitUntil: p => jobs.push(p), respondWith: p => { answer = p; }, ...event });
    await Promise.all(jobs);
    return answer;
  };
  w.push = data => w.send('push', { data: { json: () => JSON.parse(data) } });
  w.get = (path, more) => w.send('fetch', { request: { method: 'GET', mode: 'navigate', url: ROOT + path, ...more } });
  w.tap = async href => {
    let closed = false;
    await w.send('notificationclick', { notification: { data: { href }, close: () => { closed = true; } } });
    assert.ok(closed);
  };
  w.pending = async () => JSON.parse(await stores.get('orchestra-open').get(`${ROOT}orchestra-open`).clone().text());
  w.offline = false;
  await w.send('install');
  await w.send('activate');
  w.offline = offline;
  return w;
}
const need = (tag, more) => JSON.stringify({ title: 'Fix login', body: 'Approve the plan', tag, href: '#/chat/x', open: [tag], count: 1, ...more });
const tags = w => w.shown.map(n => n.tag);

// Its files are kept, those of an older version are not.
let w = await start();
assert.deepEqual([...w.stores.keys()].sort(), ['orchestra-shell-1', 'other']);
assert.deepEqual([...w.stores.get('orchestra-shell-1').keys()], [`${ROOT}offline.html`, `${ROOT}js/offline.js`]);

// A notification is shown, whatever came.
await w.push(need('need-1'));
assert.equal(w.shown[0].title, 'Fix login');
assert.equal(w.shown[0].body, 'Approve the plan');
assert.equal(w.shown[0].data.href, '#/chat/x');
assert.equal(w.shown[0].renotify, true);
assert.equal(w.badge, 1);
for (const broken of ['{', 'null', '[]', '{"title":5,"open":"x"}']) {
  w = await start();
  await w.push(broken);
  assert.deepEqual(w.shown.map(n => [n.title, n.body]), [['Orchestra', 'Something needs you.']], broken);
}
w = await start();
await w.send('push', { data: null });
assert.equal(w.shown.length, 1, 'a push without data');

// What was answered goes, and nothing else.
w = await start();
for (const tag of ['need-1', 'need-2', 'test', 'need-group']) await w.push(need(tag, { open: ['need-1', 'need-2'] }));
assert.deepEqual(tags(w), ['need-1', 'need-2', 'test', 'need-group']);
await w.push(need('need-3', { open: ['need-2', 'need-3'], count: 2 }));
assert.deepEqual(tags(w), ['need-2', 'test', 'need-group', 'need-3']);
await w.push(need('need-4', { open: ['need-4'], count: 60 }));
assert.deepEqual(tags(w), ['need-2', 'test', 'need-group', 'need-3', 'need-4'], 'the list is not complete');
await w.push(need('test', { open: undefined, count: undefined }));
assert.equal(tags(w).length, 5, 'a test says nothing about the others');
assert.equal(w.badge, 60);
await w.push(need('need-5', { open: [], count: 0 }));
assert.deepEqual(tags(w), ['test', 'need-5']);
w = await start({ closing: false });
await w.push(need('need-1'));
assert.equal(w.shown.length, 1, 'shown, though nothing could be closed');

// A tap: the running app opens it; without one, a window does.
const app = (url, visibilityState = 'hidden', focus = async () => {}) => ({ url, visibilityState, focus, got: [], postMessage(m) { this.got.push(m.type); } });
const [other, hidden, visible] = [app(`${ROOT}classic`, 'visible'), app(`${ROOT}#/board`), app(`${ROOT}#/chat/y`, 'visible', async () => { throw new Error('refused'); })];
w = await start({ windows: [other, hidden, visible] });
await w.tap('#/chat/x');
assert.deepEqual([other.got, hidden.got, visible.got, w.opened], [[], [], ['open'], []]);
const { href, at } = await w.pending();
assert.equal(href, '#/chat/x');
assert.ok(Math.abs(Date.now() - at) < 5000);
w = await start({ windows: [other] });
await w.tap('#/chat/x');
assert.deepEqual(w.opened, [`${ROOT}#/chat/x`]);
for (const bad of ['https://evil.com/', '//evil.com', 'javascript:alert(1)', undefined, 5]) {
  w = await start();
  await w.tap(bad);
  assert.deepEqual(w.opened, [`${ROOT}#/`], String(bad));
  assert.equal((await w.pending()).href, '#/');
}

// Without an answer the page is the kept one; an error of the server is an answer.
w = await start({ offline: true });
assert.equal(await (await w.get('')).text(), `from the server: ${ROOT}offline.html`);
assert.equal(await (await w.get('?x=1')).text(), `from the server: ${ROOT}offline.html`);
assert.equal(await (await w.get('js/offline.js', { mode: 'cors' })).text(), `from the server: ${ROOT}js/offline.js`);
w.offline = false;
w.status = 503;
assert.equal((await w.get('')).status, 503);
// Everything else goes past the worker.
for (const [path, more] of [['classic'], ['a/x'], ['', { mode: 'cors' }], ['api/v2/state', { mode: 'cors' }], ['js/main.js', { mode: 'no-cors' }], ['', { method: 'POST' }]]) {
  assert.equal(await w.get(path, more), null, path);
}

console.log('push: ok');
