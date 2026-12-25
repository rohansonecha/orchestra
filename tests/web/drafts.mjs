// Drafts of the web GUI (tui/web/js/drafts.js): one per chat, and a message
// goes to the chat it was written for, once.
//   node tests/web/drafts.mjs
import assert from 'node:assert';
import { createDrafts, editRanges, failureText, fitWithin, isPaste, messageParts } from '../../tui/web/js/drafts.js';

const DAY = 24 * 3600 * 1000;
function memory() {
  const m = new Map();
  return {
    m, get length() { return m.size; }, key: i => [...m.keys()][i] ?? null,
    getItem: k => m.get(k) ?? null, setItem: (k, v) => m.set(k, String(v)), removeItem: k => m.delete(k),
  };
}
// A page over `disk`: a reload is a new page over the same disk.
function page({ disk = memory(), upload, toJpeg = async f => f, time = { now: 1e12 } } = {}) {
  let n = 0;
  const p = createDrafts({ storage: () => disk, toJpeg, upload: upload || (async () => ({ id: `img${++n}` })), now: () => time.now });
  return Object.assign(p, { disk, time });
}
const gate = () => { let open, fail; const wait = new Promise((a, b) => { open = a; fail = b; }); return { wait, open, fail }; };
const fail = async () => { throw new Error('No answer'); };

// Each chat has its own text and images.
{
  const p = page();
  p.edit('A', 'for A');
  p.addImages('A', ['photo']);
  assert.equal(p.get('B').text, '');
  assert.equal(p.get('B').images.length, 0);
  p.edit('B', 'for B');
  assert.equal(p.get('A').text, 'for A');
}

// Sent to A while the view goes to B: A's message is A's, B's draft stays.
{
  const p = page();
  p.edit('A', ' for A ');
  const net = gate();
  const got = [];
  const sending = p.send('A', async msg => { got.push(msg); await net.wait; });
  p.edit('B', 'approve (for B)');
  assert.equal(p.get('A').sending, true);
  assert.equal(p.get('B').sending, false);
  assert.equal(await p.send('B', async msg => got.push(msg)), true); // B need not wait for A
  net.open();
  assert.equal(await sending, true);
  assert.deepEqual(got.map(m => m.text), ['for A', 'approve (for B)']);
  assert.equal(p.get('A').text, '');
  assert.equal(p.disk.m.size, 0);
}

// What is sent is what was there at the press, also when an upload takes long.
{
  const up = gate();
  const p = page({ upload: async () => { await up.wait; return { id: 'i1' }; } });
  p.edit('A', 'look');
  p.addImages('A', ['photo']);
  let got;
  const sending = p.send('A', async msg => { got = msg; });
  p.edit('A', 'look and more');
  p.addImages('A', ['second']);
  up.open();
  await sending;
  assert.equal(got.text, 'look');
  assert.deepEqual(got.images, ['i1']);
  assert.equal(p.get('A').text, ' and more'); // the words written since stay
  assert.equal(p.get('A').images.length, 1);
}

// A second press while sending does nothing.
{
  const p = page();
  p.edit('A', 'once');
  const net = gate();
  let calls = 0;
  const first = p.send('A', async () => { calls++; await net.wait; });
  assert.equal(await p.send('A', async () => { calls++; }), false);
  net.open();
  await first;
  assert.equal(calls, 1);
}

// No answer: the text is kept, and the same message keeps its id, also after a reload.
{
  const p = page();
  p.edit('A', 'approve');
  const ids = [];
  const note = msg => { ids.push(msg.msg_id); };
  await assert.rejects(p.send('A', async msg => { note(msg); await fail(); }), /No answer/);
  assert.equal(p.get('A').text, 'approve');
  assert.equal(p.get('A').sending, false);
  await assert.rejects(p.send('A', async msg => { note(msg); await fail(); }));
  const again = page({ disk: p.disk });
  assert.equal(again.get('A').text, 'approve');
  await again.send('A', async msg => note(msg));
  assert.equal(new Set(ids).size, 1);
  // Sent: the same words later are a new message.
  again.edit('A', 'approve');
  await again.send('A', async msg => note(msg));
  assert.equal(new Set(ids).size, 2);
}

// The page is closed while the request runs: the id is on disk already.
{
  const p = page();
  p.edit('A', 'go');
  let id;
  const net = gate();
  p.send('A', async msg => { id = msg.msg_id; await net.wait; });
  await new Promise(r => setTimeout(r, 0));
  const again = page({ disk: p.disk });
  await again.send('A', async msg => assert.equal(msg.msg_id, id));
}

// An edited text is another message, even when it is typed back.
{
  const p = page();
  const ids = [];
  p.edit('A', 'ok');
  await assert.rejects(p.send('A', async msg => { ids.push(msg.msg_id); await fail(); }));
  p.edit('A', '');
  p.edit('A', 'ok');
  await p.send('A', async msg => { ids.push(msg.msg_id); });
  assert.notEqual(ids[0], ids[1]);
}

// Paste marks survive a reload and a send that left words behind.
{
  const p = page();
  p.edit('A', 'see: ');
  p.edit('A', 'see: a\nb', { inputType: 'insertFromPaste' });
  const again = page({ disk: p.disk });
  let got;
  const net = gate();
  const sending = again.send('A', async msg => { got = msg; await net.wait; });
  again.edit('A', 'see: a\nb\npasted', { pasted: true });
  net.open();
  await sending;
  assert.deepEqual(got.parts, [{ text: 'see: ', pasted: false }, { text: 'a\nb', pasted: true }]);
  assert.equal(again.get('A').text, '\npasted');
  assert.deepEqual(messageParts('\npasted', again.get('A').ranges), [{ text: 'pasted', pasted: true }]);
}

// Images: removed while uploading, failed and tried again, unreadable, too many.
{
  const up = gate();
  const p = page({ upload: async () => { await up.wait; return { id: 'x' }; } });
  p.edit('A', 'hi');
  p.addImages('A', ['photo']);
  let got;
  const sending = p.send('A', async msg => { got = msg; });
  p.removeImages('A', [...p.get('A').images]);
  up.open();
  await sending;
  assert.deepEqual(got.images, []);
}
{
  let tries = 0;
  const p = page({ upload: async () => { if (++tries < 3) throw new Error('lost'); return { id: 'late' }; } });
  p.edit('A', 'hi');
  p.addImages('A', ['photo']);
  await assert.rejects(p.send('A', async () => assert.fail('sent without its image')), /not uploaded/);
  assert.equal(p.get('A').text, 'hi');
  await p.send('A', async msg => assert.deepEqual(msg.images, ['late']));
}
{
  const p = page({ toJpeg: async f => { if (f === 'bad') throw new Error('?'); return f; } });
  let told = 0;
  assert.match(p.addImages('A', ['bad', ...Array(10).fill('ok')], () => { told++; }), /At most 10/);
  await Promise.all(p.get('A').images.map(i => i.uploaded));
  assert.equal(told, 1);
  assert.equal(p.get('A').images.length, 9);
  await p.send('A', async msg => { assert.equal(msg.text, ''); assert.equal(msg.images.length, 9); });
}

// 30 days without an edit, broken entries, storage that is off.
{
  const p = page();
  p.edit('old', 'x');
  p.time.now += 29 * DAY;
  p.edit('new', 'y');
  p.disk.setItem('orchestra.draft.broken', '{');
  p.disk.setItem('orchestra.theme', 'dark');
  p.time.now += 2 * DAY;
  p.sweep();
  assert.deepEqual([...p.disk.m.keys()].sort(), ['orchestra.draft.new', 'orchestra.theme']);
  assert.equal(page({ disk: p.disk, time: p.time }).get('old').text, '');
}
{
  const p = createDrafts({ storage: () => { throw new Error('off'); }, toJpeg: null, upload: null });
  p.sweep();
  p.edit('A', 'kept in memory');
  await p.send('A', async msg => assert.equal(msg.text, 'kept in memory'));
}

// Another tab sent or edited the draft.
{
  const p = page();
  p.edit('A', 'two tabs');
  let told = 0;
  p.subscribe('A', () => { told++; });
  p.changedElsewhere('orchestra.draft.A', null);
  assert.equal(p.get('A').text, '');
  assert.equal(told, 1);
  p.changedElsewhere('orchestra.theme', 'dark');
}

// A message that was not sent is marked, also after a reload, until it is
// edited or sent again.
{
  const p = page();
  const failed = async () => { p.edit('A', 'go'); await assert.rejects(p.send('A', fail)); };
  await failed();
  assert.equal(p.notSent('A'), 'No answer');
  assert.equal(p.notSent('B'), '');
  assert.equal(page({ disk: p.disk }).notSent('A'), 'No answer');
  p.edit('A', 'go on');
  assert.equal(p.notSent('A'), '');
  assert.equal(page({ disk: p.disk }).notSent('A'), '');
  await failed();
  const net = gate();
  const sending = p.send('A', () => net.wait);
  assert.equal(p.notSent('A'), '');
  net.open();
  await sending;
  assert.equal(p.notSent('A'), '');
  assert.equal(page({ disk: p.disk }).notSent('A'), '');
}

// Other images make it another message: adding one and removing one each clear
// the mark, also after a reload.
{
  const p = page();
  p.edit('A', 'go');
  const now = () => [p.notSent('A'), page({ disk: p.disk }).notSent('A')];
  const failed = async () => { await assert.rejects(p.send('A', fail)); assert.deepEqual(now(), ['No answer', 'No answer']); };
  await failed();
  p.addImages('A', ['photo']);
  assert.deepEqual(now(), ['', '']);
  await failed();
  p.removeImages('A', [...p.get('A').images]);
  assert.deepEqual(now(), ['', '']);
}
// The message is unchanged when an image came and went: it keeps its id, or it
// would arrive twice if the first request did arrive.
{
  const cases = {
    'added and removed': async p => { p.addImages('A', ['photo']); p.removeImages('A', [...p.get('A').images]); return p; },
    'cannot be read': async p => { p.addImages('A', ['bad']); await p.get('A').images[0].uploaded; return p; },
    'added, page reloaded': async p => { p.addImages('A', ['photo']); return page({ disk: p.disk }); },
  };
  for (const [name, change] of Object.entries(cases)) {
    let p = page({ toJpeg: async f => { if (f === 'bad') throw new Error('?'); return f; } });
    const ids = [];
    p.edit('A', 'go');
    await assert.rejects(p.send('A', async msg => { ids.push(msg.msg_id); await fail(); }));
    p = await change(p);
    assert.equal(p.get('A').images.length, 0, name);
    assert.equal(p.notSent('A'), '', name);
    assert.equal(await p.send('A', async msg => { ids.push(msg.msg_id); }), true);
    assert.equal(ids[0], ids[1], name);
  }
}
// The same while the request still runs and the page is closed: also marked.
{
  const p = page();
  const ids = [];
  p.edit('A', 'go');
  p.send('A', msg => { ids.push(msg.msg_id); return new Promise(() => {}); });
  await new Promise(r => setTimeout(r, 0));
  p.addImages('A', ['photo']);
  const again = page({ disk: p.disk });
  assert.equal(again.notSent('A'), 'No answer came');
  await again.send('A', async msg => { ids.push(msg.msg_id); });
  assert.equal(ids[0], ids[1]);
}
// A message of one image: the next image is not marked with its failure.
{
  const p = page();
  p.addImages('A', ['photo']);
  await assert.rejects(p.send('A', fail));
  assert.equal(p.notSent('A'), 'No answer');
  p.removeImages('A', [...p.get('A').images]);
  p.addImages('A', ['another']);
  assert.equal(p.notSent('A'), '');
}
// "Not sent" is said once.
assert.equal(failureText('not sent: database is locked'), 'Not sent: database is locked');
assert.equal(failureText('Not sent: x.'), 'Not sent: x');
assert.equal(failureText('No answer from orchestra'), 'Not sent: No answer from orchestra');

// The page is closed while the request runs: nobody knows whether it arrived.
{
  const p = page();
  p.edit('A', 'go');
  p.send('A', () => new Promise(() => {}));
  await new Promise(r => setTimeout(r, 0));
  assert.equal(page({ disk: p.disk }).notSent('A'), 'No answer came');
}

// Another tab is sending the draft: not a failure.
{
  const p = page(), other = page();
  p.edit('A', 'go');
  other.edit('A', 'go');
  other.send('A', () => new Promise(() => {}));
  await new Promise(r => setTimeout(r, 0));
  const raw = other.disk.getItem('orchestra.draft.A');
  assert.ok(JSON.parse(raw).unsent);
  p.changedElsewhere('orchestra.draft.A', raw);
  assert.equal(p.get('A').text, 'go');
  assert.equal(p.notSent('A'), '');
}

// Paste marking, as on the phone page (tests/pwa_paste.mjs has the rest).
assert.deepEqual(editRanges([], 'aa', 'aaaa', 4, true), [[2, 4]]);
assert.equal(isPaste('insertText', 'x'.repeat(801)), true);
assert.equal(isPaste('insertDictationResult', 'x'.repeat(801)), false);
assert.deepEqual(fitWithin(4032, 3024, 2000), [2000, 1500]);

console.log('web drafts: ok');
