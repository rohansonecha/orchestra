// store.js — what the page knows: the last state and chats from the server,
// the connection to it, the route, and which chats are on screen.
import { useState, useLayoutEffect, useRef } from '../vendor/preact-htm.js';
import { get as apiGet, path } from './api.js';
import { chatsOf, closePane, focusedPane, panesOf, prune, readView, viewFor } from './panetree.js';

// ---- values ----

const values = {
  state: null,        // the last GET /state
  view: null,         // which chats share the screen (panetree.js); kept while another page is open
  openChats: [],      // the ids of the chats on screen: all of the view, on a phone the one in focus
  chats: {},          // of each, the last GET /chats/<id>
  chatErrors: {},     // of each, why it could not be read
  openChat: null,     // the id of the chat in focus
  connected: false,
  route: null,
};
const listeners = new Set();

/** Join `next` to `prev`, keeping every part that did not change, so that
 *  only what changed is drawn again. Lists of things with an id are matched
 *  by id. */
export function reuse(prev, next) {
  if (prev === next || prev === null || next === null) return next;
  if (typeof prev !== 'object' || typeof next !== 'object') return next;
  if (Array.isArray(prev) !== Array.isArray(next)) return next;
  if (Array.isArray(next)) {
    let byId = null;
    let same = prev.length === next.length;
    const out = next.map((v, i) => {
      let old = prev[i];
      if (v && typeof v === 'object' && v.id !== undefined && !(old && old.id === v.id)) {
        byId = byId || new Map(prev.map(p => [p && p.id, p]));
        old = byId.get(v.id);
      }
      const kept = old === undefined ? v : reuse(old, v);
      if (kept !== prev[i]) same = false;
      return kept;
    });
    return same ? prev : out;
  }
  const keys = Object.keys(next);
  let same = keys.length === Object.keys(prev).length;
  const out = {};
  for (const k of keys) {
    out[k] = k in prev ? reuse(prev[k], next[k]) : next[k];
    if (out[k] !== prev[k] || !(k in prev)) same = false;
  }
  return same ? prev : out;
}

function shallowEqual(a, b) {
  if (Object.is(a, b)) return true;
  if (!a || !b || typeof a !== 'object' || typeof b !== 'object') return false;
  if (Array.isArray(a) !== Array.isArray(b)) return false;
  const ka = Object.keys(a);
  return ka.length === Object.keys(b).length && ka.every(k => Object.is(a[k], b[k]));
}

export const store = {
  get: () => values,
  set(patch) {
    let changed = false;
    for (const [k, v] of Object.entries(patch)) {
      if (!Object.is(values[k], v)) { values[k] = v; changed = true; }
    }
    if (changed) [...listeners].forEach(f => f());
  },
  subscribe(f) {
    listeners.add(f);
    return () => listeners.delete(f);
  },
};

/** The selected part of the store; draws again when it changed (compared one
 *  level deep, so a selector may build a list or an object). */
export function useStore(selector) {
  const [, redraw] = useState(0);
  const ref = useRef({});
  const value = selector(values);
  if (!('value' in ref.current) || !shallowEqual(ref.current.value, value)) ref.current.value = value;
  ref.current.selector = selector;
  useLayoutEffect(() => {
    const check = () => {
      if (!shallowEqual(ref.current.value, ref.current.selector(values))) redraw(n => n + 1);
    };
    check(); // it can have changed between drawing and now
    return store.subscribe(check);
  }, []);
  return ref.current.value;
}

// ---- selectors: each takes the state (GET /state), which may be null ----

export const chatById = (state, id) => (state && state.chats.find(c => c.id === id)) || null;
export const taskById = (state, id) => (state && state.tasks.find(t => t.id === id)) || null;
export const projectTasks = (state, project) =>
  state ? state.tasks.filter(t => t.project === project) : [];
export const artifactById = (state, id) =>
  (state && state.artifacts.find(a => a.id === id)) || null;
export const phaseOf = (state, key) => (state && state.phases.find(p => p.key === key)) || null;
/** A task in a hidden phase (Done) is finished. */
export const isDone = (state, task) => { const p = phaseOf(state, task.phase); return !!(p && p.hidden); };

/** What waits for Rohan, one entry per task or chat, as the server decides it
 *  (src/web/state.rs): {id, title, why, kind: "approve"|"answer"|"stuck", push,
 *  tag, behind, task, chat, href}. `push`: it notifies, under the name `tag`.
 *  `behind`: the tags of what comes up once this is answered. */
export function needsRohan(state) {
  return ((state && state.needs) || []).map(({ id, title, why, kind, push, tag, behind = [], task_id: taskId, chat_id: chatId }) => {
    const task = taskById(state, taskId);
    return { id, title, why, kind, push, tag, behind, task, chat: chatById(state, chatId),
      href: chatId ? `#/chat/${chatId}` : task ? `#/board/${encodeURIComponent(task.project)}` : '#/needs' };
  });
}

// ---- routes ----

/** `#/doc/x/plan?a=b` as {name: "doc", args: ["x", "plan"], query: {a: "b"}}. */
export function parseRoute(hash) {
  const [p, q = ''] = hash.replace(/^#\/?/, '').split('?');
  const parts = p.split('/').filter(Boolean).map(s => { try { return decodeURIComponent(s); } catch (e) { return s; } });
  return { name: parts[0] || 'home', args: parts.slice(1), query: Object.fromEntries(new URLSearchParams(q)), hash: hash || '#/' };
}

/** Go to a route: "#/board" or "/board". With `replace`, Back skips the present one. */
export function navigate(route, { replace = false } = {}) {
  const hash = route.startsWith('#') ? route : '#' + route;
  if (hash === location.hash) { onRoute(); return; } // a visit all the same: the phone's menu closes
  if (replace) {
    history.replaceState(history.state, '', hash);
    replaced(hash);
    onRoute();
  } else {
    location.hash = hash;
  }
}

export const useRoute = () => useStore(s => s.route);

// The addresses visited on this page, to know what Back leads to.
const trail = [];
function follow(hash) {
  if (trail[trail.length - 1] === hash) return;
  if (trail[trail.length - 2] === hash) trail.pop(); // went back
  else trail.push(hash);
  if (trail.length > 50) trail.shift();
}
/** The present address became `hash`. Equal neighbours stay, as in the browser's history. */
function replaced(hash) { if (trail.length) trail[trail.length - 1] = hash; }
/** The address Back leads to, or null when it is not one of this page. */
export const previousRoute = () => trail[trail.length - 2] || null;

function onRoute() {
  follow(location.hash || '#/');
  const route = parseRoute(location.hash);
  store.set({ route, ...patchOf(viewFor(values.view, route, values.state)) });
  followShown();
}

// ---- the chats on screen ----

let many = false; // room for several, set by main.js
/** The chats the event stream asks for, whose agents the server keeps running:
 *  none on pages without one, such as the board. */
const shownChats = () => (values.route && ['chat', 'artifact', 'doc'].includes(values.route.name) ? values.openChats : []);
const streamKey = () => [...shownChats()].sort().join(',');
// What the event stream was opened for; undefined before the first one.
let streamChats;
/** After a change of page or chats: a new stream when it shows others. */
function followShown() { if (streamKey() !== streamChats) connect(); }

const VIEW = 'orchestra.panes';
/** This tab's own view after a reload, else the last one of any tab. */
function keptView() {
  for (const where of ['sessionStorage', 'localStorage']) {
    try {
      const view = readView(JSON.parse(globalThis[where].getItem(VIEW)));
      if (view) return view;
    } catch (e) { /* storage is off, or holds something else */ }
  }
  return null;
}
function keepView(view) {
  for (const where of ['sessionStorage', 'localStorage']) {
    try { globalThis[where].setItem(VIEW, JSON.stringify(view)); } catch (e) { /* kept until a reload */ }
  }
}

/** What the store holds for `view`. */
function patchOf(view) {
  if (!view) return {};
  if (view !== values.view) keepView(view);
  const { chat } = focusedPane(view);
  const openChats = many ? chatsOf(view) : [chat];
  const of = get => Object.fromEntries(openChats.map(id => [id, get(id)]).filter(([, v]) => v));
  return { view, openChat: chat, openChats, chats: of(id => seenChats.get(id)), chatErrors: of(id => values.chatErrors[id]) };
}

const hrefOf = ({ chat, panel }) => panel || `#/chat/${encodeURIComponent(chat)}`;
/** Show `view`; the address becomes that of the pane in focus. With `visit`,
 *  Back returns to the one before it. Both change at once: nothing is drawn between. */
export function applyView(view, { visit = false } = {}) {
  store.set(patchOf(view));
  const hash = hrefOf(focusedPane(view));
  if (hash !== location.hash) {
    history[visit ? 'pushState' : 'replaceState'](null, '', hash);
    if (!visit) replaced(hash);
    onRoute();
  }
  followShown();
}
export const focusPane = id => applyView({ ...values.view, focus: id });

/** Is there room for several chats? */
export function setMany(on) {
  if (many === on) return;
  many = on;
  store.set(patchOf(values.view));
  if (source) followShown();
}

/** Close the panes of chats that were deleted; without another one, go to the first page. */
export function closeChats(ids) {
  const { view } = values;
  if (!view) return;
  const next = panesOf(view.tree).filter(p => ids.includes(p.chat)).reduce((v, p) => closePane(v, p.id), view);
  const here = shownChats().length > 0;
  const lost = ids.includes(focusedPane(next).chat) || (!many && ids.includes(focusedPane(view).chat));
  if (here && !lost) { applyView(next); return; }
  store.set(patchOf(next));
  if (here) navigate('#/', { replace: true });
}

// Chats seen before, so that going back to one shows it at once.
const seenChats = new Map();
const KEPT_CHATS = 12;

/** Join a chat from the server to what is shown: items that fell out of the
 *  server's window stay on the page. */
export function joinChat(prev, next) {
  if (!prev || prev.chat.id !== next.chat.id) return next;
  let { items, earlier } = next;
  const first = items[0];
  const at = first ? prev.items.findIndex(i => i.id === first.id) : -1;
  if (at > 0) {
    items = prev.items.slice(0, at).concat(items);
    earlier = Math.max(0, earlier - at);
  }
  return reuse(prev, { ...next, items, earlier });
}

/** A chat with what an `event: chat_delta` changes; null when it does not fit. */
export function applyDelta(prev, { after, total, items, ...rest }) {
  if (!prev || prev.chat.id !== rest.chat.id) return null;
  const at = prev.items.findIndex(i => i.id === after);
  if (at < 0) return null;
  const all = prev.items.slice(0, at + 1).concat(items);
  return reuse(prev, { ...rest, items: all, earlier: Math.max(0, total - all.length) });
}

function gotDelta(delta) {
  const id = delta.chat.id;
  const next = applyDelta(seenChats.get(id), delta);
  if (!next) { apiGet(path('chats', id)).then(gotChat, () => {}); return; }
  seenChats.set(id, next);
  if (values.openChats.includes(id)) store.set({ chats: { ...values.chats, [id]: next }, chatErrors: { ...values.chatErrors, [id]: undefined } });
}

function gotChat(chat) {
  const id = chat.chat.id;
  const joined = joinChat(seenChats.get(id), chat);
  seenChats.delete(id);
  seenChats.set(id, joined);
  if (seenChats.size > KEPT_CHATS) seenChats.delete([...seenChats.keys()].find(k => !values.openChats.includes(k)));
  if (values.openChats.includes(id)) store.set({ chats: { ...values.chats, [id]: joined }, chatErrors: { ...values.chatErrors, [id]: undefined } });
}

/** Load `more` items before the first one shown. */
export async function loadEarlier(id, more = 200) {
  const now = seenChats.get(id);
  const limit = (now ? now.items.length : 150) + more;
  const older = await apiGet(`${path('chats', id)}?limit=${limit}`);
  const cur = seenChats.get(id);
  // The longer list becomes the base; what is shown joins its end.
  if (cur && cur.items.length) {
    const at = older.items.findIndex(i => i.id === cur.items[0].id);
    if (at < 0) { seenChats.delete(id); gotChat(older); return; }
    const joined = { ...cur, items: older.items.slice(0, at).concat(cur.items), earlier: older.earlier };
    seenChats.set(id, joined);
    if (values.openChats.includes(id)) store.set({ chats: { ...values.chats, [id]: joined } });
  } else gotChat(older);
}

// ---- messages on their way ----
// The outbox row of a message goes a moment after the agent took it, so for
// that moment both are there.

const seen = new Map(); // outbox id: the last item when the row was first seen
const MAX_SEEN = 200;
const words = text => (text || '').replace(/\s+/g, ' ').trim();
/** To compare what was said: "! ls" and "!ls" are one command. */
const said = text => words(text).replace(/^!\s+/, '!');
const saidIn = item => (item.type === 'user' ? said(item.text) : item.type === 'shell' ? said('!' + item.command) : null);

/** `outbox` without the rows being sent, or in the agent's queue, that the
 *  agent has already: a message of the user (or a `!` command, an item of its
 *  own type) with the same text, newer than the row, or one in `queued`. An
 *  equal text from before does not count ("yes", sent twice), nor one that
 *  another row took. Newer: it came after the row was first seen, or its time
 *  says so, as when the page sees both for the first time at once. A message
 *  that the agent queued has a moment two rows: the one being sent is left out. */
export function undelivered(outbox, items, queued = []) {
  const taken = new Set();
  const waiting = queued.map(said);
  const kept = outbox.filter(row => row.state === 'queued');
  const out = outbox.filter(row => {
    if (!seen.has(row.id)) seen.set(row.id, items.length ? items[items.length - 1].id : null);
    if (row.state !== 'sending' && row.state !== 'queued') return true;
    const mark = seen.get(row.id), text = said(row.text);
    if (row.state === 'sending') {
      // Before the items: the queued row needs the message's own.
      const twin = kept.findIndex(k => said(k.text) === text && (k.at || 0) >= (row.at || 0));
      if (twin >= 0) { kept.splice(twin, 1); return false; }
    }
    const at = items.findIndex(i => i.id === mark);
    // Without its mark (that item is gone) only the times tell.
    const from = mark === null ? 0 : at < 0 ? items.length : at + 1;
    const newer = (item, n) => n >= from || (row.at && item.at >= row.at);
    const item = items.find((i, n) => newer(i, n) && !taken.has(i.id) && saidIn(i) === text);
    if (item) { taken.add(item.id); return false; }
    const place = waiting.indexOf(text);
    if (place >= 0) waiting.splice(place, 1);
    return place < 0;
  });
  while (seen.size > MAX_SEEN) seen.delete(seen.keys().next().value);
  return out.length === outbox.length ? outbox : out;
}

// ---- live events ----

let source = null;
let sourceUrl = '';
let lastEvent = 0;
let events = 0; // how many came: an answer asked for before the last one is old
let retry = null;
let retryMs = 1000;

function gotState(state) {
  const first = !values.state;
  store.set({ state: reuse(values.state, state) });
  const { route, view } = values;
  // A kept view can hold chats deleted since; an address can need the state to find its chat.
  const kept = first && view ? prune(view, id => !!chatById(values.state, id)) : view;
  const next = route ? viewFor(kept, route, values.state) : kept;
  if (next !== view) { store.set(patchOf(next)); followShown(); }
}

function up() {
  lastEvent = Date.now();
  retryMs = 1000;
  store.set({ connected: true });
}

function connect() {
  clearTimeout(retry);
  if (source) source.close();
  streamChats = streamKey();
  sourceUrl = 'api/v2/events' + (streamChats ? `?delta=1&chat=${streamChats.split(',').map(encodeURIComponent).join(',')}` : '');
  const es = new EventSource(sourceUrl);
  source = es;
  const on = (name, f) => es.addEventListener(name, e => {
    if (source !== es) return;
    up();
    events++;
    let data;
    try { data = JSON.parse(e.data); } catch (err) { return; }
    f(data);
  });
  on('state', gotState);
  on('chat', d => { if (d && d.chat) gotChat(d); });
  on('chat_delta', d => { if (d && d.chat) gotDelta(d); });
  es.onopen = () => { if (source === es) up(); };
  es.onerror = () => {
    if (source !== es) return;
    // The browser's own retry gives up on an HTTP error and can hang after
    // sleep, so the page connects again itself, and asks once meanwhile.
    es.close();
    source = null;
    if (document.visibilityState === 'hidden') return; // wake() connects again
    retry = setTimeout(connect, retryMs);
    retryMs = Math.min(retryMs * 1.7, 10000);
    refresh();
  };
}

/** Ask for the state and the chats on screen now, without the event stream. */
export async function refresh() {
  const before = events;
  const jobs = [apiGet('state').then(s => {
    if (events !== before) return;
    const old = values.state;
    gotState(s);
    // The stream sends a state only when it differs from the last one it sent.
    // That is now not the page's: a change back to it would never come.
    if (source && old && values.state !== old) connect();
  })];
  for (const id of shownChats()) {
    jobs.push(apiGet(path('chats', id)).then(c => { if (events === before || !values.chats[id]) gotChat(c); }, e => {
      if (e.status && values.openChats.includes(id) && !values.chats[id]) store.set({ chatErrors: { ...values.chatErrors, [id]: e.message } });
    }));
  }
  try {
    await jobs[0];
    store.set({ connected: true });
    if (source) lastEvent = Date.now();
  } catch (e) {
    store.set({ connected: false });
  }
  await Promise.allSettled(jobs);
}

/** Is the event stream alive? A quiet one is normal (nothing changed), so ask:
 *  when the answer shows a change that no event brought, the stream is dead. */
function probe() {
  const before = [values.state, values.chats, events];
  return refresh().then(() => {
    if (before[2] === events && (before[0] !== values.state || !shallowEqual(before[1], values.chats))) connect();
  });
}

/** Back from the background or from sleep: the stream can be dead without an
 *  error, so start a new one. */
function wake() {
  clearTimeout(hidden);
  if (document.visibilityState === 'hidden') { hidden = setTimeout(sleep, 60000); return; }
  if (source && Date.now() - lastEvent < 5000) { probe(); return; }
  retryMs = 1000;
  connect();
  refresh();
}

/** Hidden for a minute: end the stream, since without https a browser opens
 *  only six connections to one server, for all its tabs. The interval in
 *  `start` asks for the state instead, so that the notifications of what was
 *  answered go (push.js). */
let hidden = null;
function sleep() {
  if (document.visibilityState !== 'hidden') return;
  clearTimeout(retry);
  if (source) source.close();
  source = null;
}

/** Called once by main.js. */
export function start() {
  values.view = keptView();
  window.addEventListener('hashchange', onRoute);
  document.addEventListener('visibilitychange', wake);
  window.addEventListener('pageshow', e => { if (e.persisted) wake(); });
  window.addEventListener('online', wake);
  onRoute();
  if (!source && !retry) connect();
  refresh();
  setInterval(() => {
    if (document.visibilityState === 'hidden') { if (!source) refresh(); return; }
    if (!source || Date.now() - lastEvent < 25000) return;
    probe();
  }, 10000);
  // Loaded in a background tab: no visibilitychange comes.
  if (document.visibilityState === 'hidden') hidden = setTimeout(sleep, 60000);
}
