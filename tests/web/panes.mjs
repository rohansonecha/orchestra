// How the chats share the screen (tui/web/js/panetree.js).
//   node tests/web/panes.mjs
import assert from 'node:assert/strict';
import { chatsOf, closePane, dropAt, evenOut, focusedPane, layout, linesOf, moveLine, panesOf, prune, readView, showChat, viewFor } from '../../tui/web/js/panetree.js';

const W = 1000, H = 800;
const drop = (view, chat, x, y, w = W, h = H) => dropAt(view, chat, x, y, w, h);
/** Each chat with its rectangle, in reading order. */
const at = (view, w = W, h = H) => {
  const { panes } = layout(view.tree, w, h);
  return panesOf(view.tree).map(p => { const r = panes.get(p.id); return `${p.chat} ${[r.x, r.y, r.w, r.h].map(Math.round)}`; });
};
const focus = view => focusedPane(view).chat;

// One pane: each side splits it, the middle replaces its chat.
const one = showChat(null, 'a');
assert.deepEqual(at(drop(one, 'b', 50, 400).view), ['b 0,0,500,800', 'a 500,0,500,800']);
assert.deepEqual(at(drop(one, 'b', 950, 400).view), ['a 0,0,500,800', 'b 500,0,500,800']);
assert.deepEqual(at(drop(one, 'b', 500, 30).view), ['b 0,0,1000,400', 'a 0,400,1000,400']);
assert.deepEqual(at(drop(one, 'b', 500, 770).view), ['a 0,0,1000,400', 'b 0,400,1000,400']);
assert.deepEqual(at(drop(one, 'b', 500, 400).view), ['b 0,0,1000,800']);
assert.equal(drop(one, 'a', 50, 400), null, 'onto itself');
assert.equal(drop(one, 'b', -5, 400), null, 'outside');
assert.deepEqual(at(one), ['a 0,0,1000,800'], 'a drop changes nothing of the view before it');

// Two stacked, and a third beside both: the rim of the screen. The outline is where it lands.
const stacked = drop(one, 'b', 500, 770).view;
const right = drop(stacked, 'c', 995, 200);
assert.deepEqual(at(right.view), ['a 0,0,500,400', 'b 0,400,500,400', 'c 500,0,500,800']);
assert.deepEqual(right.rect, { x: 500, y: 0, w: 500, h: 800 });
assert.equal(focus(right.view), 'c');
assert.deepEqual(at(drop(stacked, 'c', 900, 200).view), ['a 0,0,500,400', 'c 500,0,500,400', 'b 0,400,1000,400'], 'inside the rim it splits one pane');

// Four at most: then every place replaces.
const four = drop(right.view, 'd', 750, 740).view;
assert.deepEqual(at(four), ['a 0,0,500,400', 'b 0,400,500,400', 'c 500,0,500,400', 'd 500,400,500,400']);
for (const [x, y] of [[2, 2], [30, 200], [250, 200], [480, 200]]) {
  const r = drop(four, 'e', x, y);
  assert.deepEqual(chatsOf(r.view), ['e', 'b', 'c', 'd']);
  assert.deepEqual(r.rect, { x: 0, y: 0, w: 500, h: 400 });
}
// An open chat still moves, or trades places.
assert.deepEqual(chatsOf(drop(four, 'd', 250, 200).view), ['d', 'b', 'c', 'a']);
assert.deepEqual(at(drop(four, 'd', 480, 200, W + 200).view, W + 200), ['a 0,0,300,400', 'd 300,0,300,400', 'b 0,400,600,400', 'c 600,0,600,800']);
const panel = showChat(four, 'd', '#/doc/t/plan');
assert.equal(focusedPane(drop(panel, 'd', 250, 200).view).panel, '#/doc/t/plan', 'its document moves along');

// No room for one more: replace. A third column fits by pushing the others.
assert.deepEqual(chatsOf(drop(one, 'b', 10, 100, 400, 390).view), ['b']);
const cols = drop(drop(one, 'b', 950, 400).view, 'c', 950, 400).view;
assert.deepEqual(at(cols), ['a 0,0,440,800', 'b 440,0,280,800', 'c 720,0,280,800']);

// Lines: the neighbour gives way first, then the one behind it; none under its least.
assert.deepEqual(linesOf(four.tree), [{ key: '0.1', dir: 'col' }, { key: '1', dir: 'row' }, { key: '1.1', dir: 'col' }]);
assert.deepEqual([...layout(four.tree, W, H).lines.keys()].sort(), ['0.1', '1', '1.1']);
const moved = (view, key, by, w) => at({ ...view, tree: moveLine(view.tree, key, by, w || W, H) }, w);
assert.deepEqual(moved(four, '1', 100), ['a 0,0,600,400', 'b 0,400,600,400', 'c 600,0,400,400', 'd 600,400,400,400']);
assert.deepEqual(moved(four, '1.1', -900), ['a 0,0,500,400', 'b 0,400,500,400', 'c 500,0,500,200', 'd 500,200,500,600']);
const three = { ...cols, tree: evenOut(cols.tree, '1') };
assert.deepEqual(at(three, 1200), ['a 0,0,400,800', 'b 400,0,400,800', 'c 800,0,400,800']);
assert.deepEqual(moved(three, '1', 200, 1200), ['a 0,0,600,800', 'b 600,0,280,800', 'c 880,0,320,800']);
assert.deepEqual(moved(three, '2', -9999, 1200), ['a 0,0,280,800', 'b 280,0,280,800', 'c 560,0,640,800']);

// Closing: the neighbour takes the space and the focus.
assert.deepEqual(at(closePane(four, panesOf(four.tree)[3].id)), ['a 0,0,500,400', 'b 0,400,500,400', 'c 500,0,500,800']);
assert.equal(focus(closePane(four, four.focus)), 'c');
assert.equal(closePane(one, 'p1'), one, 'the last one stays');
assert.deepEqual(chatsOf(prune(four, c => c === 'a')), ['a', 'd'], 'the one in focus stays');

// A chat opened by its address.
assert.equal(showChat(four, 'd'), four, 'nothing to do: the same view');
assert.equal(focus(showChat(four, 'b')), 'b');
assert.deepEqual(chatsOf(showChat(four, 'b')), ['a', 'b', 'c', 'd']);
assert.deepEqual(chatsOf(showChat(four, 'e')), ['a', 'b', 'c', 'e']);

// Documents and artifacts go over a chat of their task.
const state = { artifacts: [{ id: 'x', chat_id: 'b', task_id: 't' }], tasks: [{ id: 't', chats: ['b', 'w'] }, { id: 'u', chats: ['z'] }] };
const route = (name, ...args) => ({ name, args, hash: `#/${name}/${args.join('/')}` });
const over = (view, r, s = state) => { const v = viewFor(view, r, s); return `${focus(v)} ${focusedPane(v).panel}`; };
assert.equal(over(four, route('doc', 't', 'plan')), 'b #/doc/t/plan');
assert.equal(over(four, route('artifact', 'x')), 'b #/artifact/x');
assert.equal(over(four, route('artifact', 'gone')), 'd #/artifact/gone');
assert.deepEqual(chatsOf(viewFor(four, route('doc', 'u', 'plan'), state)), ['a', 'b', 'c', 'z']);
assert.equal(viewFor(null, route('doc', 't', 'plan'), null), null);
assert.equal(viewFor(four, route('artifact', 'x'), null), four, 'not known yet');
assert.equal(viewFor(four, route('board'), state), four);
const covered = showChat(four, 'd', '#/artifact/x');
assert.equal(viewFor(covered, route('artifact', 'x'), state), covered, 'it stays where it is');
assert.equal(focusedPane(viewFor(covered, route('chat', 'd'), state)).panel, null, 'its chat closes it');

// What the browser kept.
assert.deepEqual(readView(JSON.parse(JSON.stringify(four))), four);
const broken = f => { const v = JSON.parse(JSON.stringify(four)); f(v); return readView(v); };
for (const bad of [null, 1, {}, { tree: {}, focus: 'p1' }]) assert.equal(readView(bad), null);
assert.equal(broken(v => { v.focus = 'p9'; }), null);
assert.equal(broken(v => { v.tree.sizes = [1]; }), null);
assert.equal(broken(v => { v.tree.kids[0].kids[0].chat = 'd'; }), null, 'one chat twice');
console.log('panes: ok');
