// The phone page when the server refuses a request, e.g. because its database
// cannot be opened: it says why, and never that something was moved, created
// or loaded (tui/src/pwa.html).
//   node tests/pwa_errors.mjs [page.html]
import assert from 'node:assert';
import { readFileSync } from 'node:fs';

const html = readFileSync(process.argv[2] || new URL('../tui/src/pwa.html', import.meta.url), 'utf8');
const fn = name => {
  const at = html.search(new RegExp(`^(async )?function ${name}\\(`, 'm'));
  assert.notEqual(at, -1, `pwa.html has no function ${name}`);
  return html.slice(at, html.indexOf('\n}\n', at) + 3);
};
const names = ['fetchBoard', 'movePhase', 'moveProject', 'createProject', 'openTask', 'loadMessages'];
const code = names.map(fn).join('\n');
const WHY = 'cannot open the database /x/orchestra.db: disk I/O error';

// The page with `answer(url)` as its server: [status, JSON body].
function page(answer) {
  const els = {};
  const getElementById = id => els[id] ??= { textContent: '', innerHTML: '', value: '', style: {}, dataset: {}, classList: { add() {} } };
  const state = { project: 'a', projects: ['a'], tasks: [{ id: 't1' }], phase: 'plan', openId: null };
  const p = { state, els, toasts: [], draws: 0 };
  const scope = {
    state,
    PHASES: [{ id: 'plan', label: 'Plan' }, { id: 'done', label: 'Done' }],
    document: { getElementById },
    fetch: async url => { const [status, body] = answer(url); return { ok: status < 300, status, json: async () => body }; },
    toast: text => p.toasts.push(text),
    visibleTabs: () => [{ id: 'plan' }, { id: 'done' }],
    renderBoard: () => { p.draws++; },
    setHtml: (el, text) => { const changed = el.innerHTML !== text; el.innerHTML = text; return changed; },
    esc: String, userHtml: String, renderMd: String, outboxHtml: () => '',
  };
  return Object.assign(p, new Function(...Object.keys(scope), `${code}; return { ${names} };`)(...Object.values(scope)));
}
const down = () => [500, { error: WHY }];
const chat = { title: 'First', model: 'm', phase: 'plan', project: 'a', status: 'ready', messages: [{ role: 'user', text: 'hello' }] };
const up = url => [200, url.endsWith('/messages') ? chat : url === 'api/board' ? { projects: ['a', 'b'], tasks: [] } : { ok: true }];

// The board stays as it was.
{
  const p = page(down);
  await p.fetchBoard();
  assert.deepEqual([p.toasts, p.draws, p.state.tasks], [[WHY], 0, [{ id: 't1' }]]);
}
// A refused move or project changes nothing.
{
  const p = page(down);
  assert.equal(await p.movePhase('t1', 'done'), false);
  assert.equal(await p.moveProject('t1', 'b'), false);
  await p.createProject('new');
  assert.deepEqual(p.toasts, [WHY, WHY, WHY]);
  assert.deepEqual([p.state.phase, p.state.project], ['plan', 'a']);
}
// The pickers of an open task go back to what is stored.
{
  let server = up;
  const p = page(url => server(url));
  await p.openTask('t1');
  assert.equal(p.els.detailTitle.textContent, 'First');
  server = down;
  p.els.detailPhase.value = 'done';
  await p.els.detailPhase.onchange();
  p.els.detailProject.value = 'b';
  await p.els.detailProject.onchange();
  assert.deepEqual([p.els.detailPhase.value, p.els.detailProject.value], ['plan', 'a']);
  assert.deepEqual(p.toasts, [WHY, WHY]);
  // Another task that does not load shows nothing of the first one.
  await p.openTask('t2');
  assert.equal(p.els.detailTitle.textContent, '');
  assert.ok(!p.els.chatScroll.innerHTML.includes('hello'));
  assert.equal(p.els.detailPhase.style.display, 'none');
  assert.equal(p.toasts.at(-1), WHY);
}
// What works still says so.
{
  const p = page(up);
  assert.equal(await p.movePhase('t1', 'done'), true);
  assert.equal(await p.moveProject('t1', 'b'), true);
  await p.createProject('b');
  assert.deepEqual(p.toasts, ['Moved to done', 'Moved to b', 'Created project b']);
  assert.deepEqual([p.state.phase, p.state.project], ['done', 'b']);
}
console.log('PASS pwa_errors');
