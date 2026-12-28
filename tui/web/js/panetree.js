// panetree.js — How the chats share the screen: a tree of splits, and what a
// drop, a resize or a route does to it. Pure: every function gives a new tree.
//
// A view is {tree, focus}; `focus` is the id of a pane. A pane is {id, chat,
// panel}: `panel` is the address of the document or artifact over the chat, or
// null. A split is {dir, kids, sizes}: "row" puts its kids side by side, "col"
// one under the other; `sizes` are their shares, which add up to 1.

export const MAX_PANES = 4;
const MIN_W = 280, MIN_W_SMALL = 220, SMALL = 900, MIN_H = 200;
const RIM = 22;   // px at the edge of the screen that split all of it
const EDGE = 0.3; // the part of a pane at each side that splits it; the rest replaces

const copy = n => JSON.parse(JSON.stringify(n));
const split = (dir, kids, sizes) => ({ dir, kids, sizes: sizes || kids.map(() => 1 / kids.length) });

/** The panes, in reading order. */
export const panesOf = n => (n.kids ? n.kids.flatMap(panesOf) : [n]);
export const paneById = (view, id) => panesOf(view.tree).find(p => p.id === id) || null;
export const focusedPane = view => (view ? paneById(view, view.focus) : null);
export const chatsOf = view => (view ? panesOf(view.tree).map(p => p.chat) : []);
const freshId = tree => `p${1 + Math.max(0, ...panesOf(tree).map(p => Number(p.id.slice(1))))}`;

// ---- changing the tree ----

/** Without splits of one kid, and with a split of its parent's direction joined to it. */
function tidy(n) {
  if (!n.kids) return n;
  const kids = [], sizes = [];
  n.kids.map(tidy).forEach((k, i) => {
    if (k.kids && k.dir === n.dir) k.kids.forEach((x, j) => { kids.push(x); sizes.push(n.sizes[i] * k.sizes[j]); });
    else { kids.push(k); sizes.push(n.sizes[i]); }
  });
  return kids.length === 1 ? kids[0] : split(n.dir, kids, sizes);
}

/** {n, i}: the split that holds pane `id`, and at which place. */
function parentOf(n, id) {
  if (!n.kids) return null;
  const i = n.kids.findIndex(k => k.id === id);
  if (i >= 0) return { n, i };
  for (const k of n.kids) { const p = parentOf(k, id); if (p) return p; }
  return null;
}

/** `tree` without pane `id`; its neighbour takes the space. */
function without(tree, id) {
  const root = copy(tree), p = parentOf(root, id);
  if (!p) return root;
  const [share] = p.n.sizes.splice(p.i, 1);
  p.n.kids.splice(p.i, 1);
  p.n.sizes[Math.max(0, p.i - 1)] += share;
  return tidy(root);
}

/** `tree` with `pane` at `side` of pane `id`, or of everything when `id` is null. */
function insert(tree, pane, id, side) {
  const root = copy(tree), dir = side === 'left' || side === 'right' ? 'row' : 'col';
  const first = side === 'left' || side === 'top';
  if (!id) {
    const share = 1 / ((root.dir === dir ? root.kids.length : 1) + 1);
    return tidy(split(dir, first ? [pane, root] : [root, pane], first ? [share, 1 - share] : [1 - share, share]));
  }
  const p = parentOf(root, id), old = p ? p.n.kids[p.i] : root;
  const both = split(dir, first ? [pane, old] : [old, pane]);
  if (!p) return both;
  p.n.kids[p.i] = both;
  return tidy(root);
}

/** The view after pane `id` closed; the last one stays. */
export function closePane(view, id) {
  const p = parentOf(view.tree, id);
  if (!p) return view;
  const near = panesOf(p.n.kids[p.i ? p.i - 1 : 1])[0].id;
  return { tree: without(view.tree, id), focus: view.focus === id ? near : view.focus };
}

/** The view with `chat` on screen and in focus: in its pane, else in the one that has the focus. */
export function showChat(view, chat, panel = null) {
  if (!view) return { tree: { id: 'p1', chat, panel }, focus: 'p1' };
  const at = panesOf(view.tree).find(p => p.chat === chat) || focusedPane(view);
  if (at.id === view.focus && at.chat === chat && at.panel === panel) return view;
  const tree = copy(view.tree);
  Object.assign(panesOf(tree).find(p => p.id === at.id), { chat, panel });
  return { tree, focus: at.id };
}

/** The view for a route; the same one when the route shows no chat. A document
 *  or an artifact goes over a chat of its task. */
export function viewFor(view, route, state) {
  const [a] = route.args;
  if (route.name === 'chat') return showChat(view, a);
  if (route.name !== 'artifact' && route.name !== 'doc') return view;
  const now = focusedPane(view);
  if (now && now.panel === route.hash) return view;
  if (!state) return view; // not known yet: asked again with the next state
  const art = route.name === 'artifact' && state.artifacts.find(x => x.id === a);
  const task = state.tasks.find(t => t.id === (route.name === 'doc' ? a : art && art.task_id));
  const own = [...(art ? [art.chat_id] : []), ...(task ? task.chats : [])];
  const open = [...(now ? [now.chat] : []), ...chatsOf(view)].find(c => own.includes(c));
  const chat = open || (route.name === 'artifact' && now && now.chat) || own[0];
  return chat ? showChat(view, chat, route.hash) : view;
}

/** The view without the panes whose chat is gone; the one in focus stays. */
export const prune = (view, exists) => panesOf(view.tree)
  .filter(p => p.id !== view.focus && !exists(p.chat)).reduce((v, p) => closePane(v, p.id), view);

/** A view from the browser's storage, or null when it is not one. */
export function readView(v) {
  const good = n => (n && n.kids
    ? (n.dir === 'row' || n.dir === 'col') && Array.isArray(n.kids) && n.kids.length > 1 && Array.isArray(n.sizes) && n.sizes.length === n.kids.length
      && n.sizes.every(s => typeof s === 'number' && s > 0) && n.kids.every(good)
    : !!n && /^p\d+$/.test(n.id) && typeof n.chat === 'string' && (n.panel === null || typeof n.panel === 'string'));
  if (!v || !good(v.tree)) return null;
  const all = panesOf(v.tree), one = key => new Set(all.map(p => p[key])).size === all.length;
  return all.length <= MAX_PANES && one('id') && one('chat') && all.some(p => p.id === v.focus) ? { tree: v.tree, focus: v.focus } : null;
}

// ---- pixels ----

/** The least a part of the tree needs along `dir`, on a screen `width` wide. */
function least(n, dir, width) {
  if (!n.kids) return dir === 'col' ? MIN_H : width >= SMALL ? MIN_W : MIN_W_SMALL;
  const all = n.kids.map(k => least(k, dir, width));
  return n.dir === dir ? all.reduce((a, b) => a + b, 0) : Math.max(...all);
}

/** Pixels for shares of `total`: none under its least, the others give way. */
function fit(sizes, mins, total) {
  const need = mins.reduce((a, b) => a + b, 0);
  if (need >= total) return mins.map(m => m * total / need);
  const held = new Set();
  for (;;) {
    let room = total, sum = 0;
    sizes.forEach((s, i) => { if (held.has(i)) room -= mins[i]; else sum += s; });
    const px = sizes.map((s, i) => (held.has(i) ? mins[i] : room * s / sum));
    const small = px.findIndex((p, i) => !held.has(i) && p < mins[i] - 0.01);
    if (small < 0) return px;
    px.forEach((p, i) => { if (p < mins[i] - 0.01) held.add(i); });
  }
}

/** The lines between panes, [{key, dir}]: `key` names the split and the place in it. */
export function linesOf(n, path = '') {
  if (!n.kids) return [];
  return n.kids.flatMap((k, i) => [...(i ? [{ key: `${path}${i}`, dir: n.dir }] : []), ...linesOf(k, `${path}${i}.`)]);
}

/** Where everything is: {panes: Map of id to {x, y, w, h}, lines: Map of key to
 *  {x, y, w, h, dir, at}}. `at`: how far along the split the line is, in %. */
export function layout(tree, width, height) {
  const panes = new Map(), lines = new Map();
  const go = (n, x, y, w, h, path) => {
    if (!n.kids) { panes.set(n.id, { x, y, w, h }); return; }
    const row = n.dir === 'row', total = row ? w : h;
    const px = fit(n.sizes, n.kids.map(k => least(k, n.dir, width)), total);
    let at = 0;
    n.kids.forEach((k, i) => {
      const box = row ? { x: x + at, y, w: px[i], h } : { x, y: y + at, w, h: px[i] };
      if (i) lines.set(`${path}${i}`, { ...box, ...(row ? { w: 0 } : { h: 0 }), dir: n.dir, at: Math.round(at / total * 100) });
      go(k, box.x, box.y, box.w, box.h, `${path}${i}.`);
      at += px[i];
    });
  };
  go(tree, 0, 0, width, height, '');
  return { panes, lines };
}

/** The split of the line `key` in `tree`, and the kid after the line. */
function splitAt(tree, key) {
  const steps = key.split('.').map(Number), i = steps.pop();
  return { n: steps.reduce((n, s) => n.kids[s], tree), i };
}

/** `tree` with the line `key` moved by `by` px: its neighbour gives way, then the ones behind it. */
export function moveLine(tree, key, by, width, height) {
  const next = copy(tree), { n, i } = splitAt(next, key);
  const first = panesOf(n.kids[0])[0].id, last = panesOf(n).pop().id;
  const { panes } = layout(tree, width, height), a = panes.get(first), b = panes.get(last);
  const total = n.dir === 'row' ? b.x + b.w - a.x : b.y + b.h - a.y;
  const mins = n.kids.map(k => least(k, n.dir, width)), px = fit(n.sizes, mins, total);
  const back = by < 0;
  let left = Math.abs(by);
  for (let j = back ? i - 1 : i; j >= 0 && j < px.length && left > 0; j += back ? -1 : 1) {
    const take = Math.min(left, Math.max(0, px[j] - mins[j]));
    px[j] -= take;
    px[back ? i : i - 1] += take;
    left -= take;
  }
  n.sizes = px.map(p => p / total);
  return next;
}

/** `tree` with equal shares in the split of the line `key`. */
export function evenOut(tree, key) {
  const next = copy(tree), { n } = splitAt(next, key);
  n.sizes = n.kids.map(() => 1 / n.kids.length);
  return next;
}

// ---- dropping ----

/** What dropping `chat` at x, y does: {rect, view}, or null for nothing. A chat
 *  that is open moves, or trades places in the middle of a pane; another one
 *  gets a new pane, or replaces the chat there in the middle, and anywhere when
 *  there is no place for one more. */
export function dropAt(view, chat, x, y, width, height) {
  const { tree } = view, { panes } = layout(tree, width, height);
  const hit = [...panes].find(([, r]) => x >= r.x && x <= r.x + r.w && y >= r.y && y <= r.y + r.h);
  if (!hit) return null;
  const [over, r] = hit, from = panesOf(tree).find(p => p.chat === chat);
  const nearest = list => list.sort((a, b) => a[1] - b[1])[0];
  // The rim, where that is not the same as splitting the one pane there.
  const rim = nearest([['left', x, r.h < height - 1], ['right', width - x, r.h < height - 1],
    ['top', y, r.w < width - 1], ['bottom', height - y, r.w < width - 1]].filter(e => e[2] && e[1] < RIM));
  const near = nearest([['left', (x - r.x) / r.w], ['right', (r.x + r.w - x) / r.w], ['top', (y - r.y) / r.h], ['bottom', (r.y + r.h - y) / r.h]]);
  const id = rim ? null : over, side = rim ? rim[0] : near[1] < EDGE ? near[0] : null;
  if (from && id === from.id) return null; // onto itself

  const middle = () => {
    if (from && over === from.id) return null;
    const next = copy(tree), to = panesOf(next).find(p => p.id === over);
    if (!from) { Object.assign(to, { chat, panel: null }); return { rect: r, view: { tree: next, focus: over } }; }
    const other = panesOf(next).find(p => p.id === from.id), was = { ...to };
    Object.assign(to, other);
    Object.assign(other, was);
    return { rect: r, view: { tree: next, focus: from.id } };
  };
  if (!side || (!from && panes.size >= MAX_PANES)) return middle();

  const pane = from ? { ...from } : { id: freshId(tree), chat, panel: null };
  const next = insert(from ? without(tree, from.id) : tree, pane, id, side);
  if (least(next, 'row', width) > width || least(next, 'col', width) > height) return middle();
  const done = { tree: next, focus: pane.id };
  if (!from) return { rect: layout(next, width, height).panes.get(pane.id), view: done };
  // Its old place closes up as well: show the part it is aimed at.
  const all = id ? r : { x: 0, y: 0, w: width, h: height }, part = id ? 1 / 2 : 1 / 3;
  const rect = side === 'left' || side === 'right' ? { ...all, w: all.w * part } : { ...all, h: all.h * part };
  if (side === 'right') rect.x += all.w - rect.w;
  if (side === 'bottom') rect.y += all.h - rect.h;
  return { rect, view: done };
}
