// What the phone page sends when its text box changes during an upload
// (tui/src/pwa.html).
//   node tests/pwa_send.mjs
import assert from 'node:assert';
import { readFileSync } from 'node:fs';

const html = readFileSync(new URL('../tui/src/pwa.html', import.meta.url), 'utf8');
const cut = name => html.split(`// ${name}:start`)[1].split(`// ${name}:end`)[0];
const code = cut('paste-ranges') + cut('send-box');

const BOX = 'replyInput';
// The page around one text box. `upload` stands in for one upload try.
function page(value, picked, upload = async () => {}) {
  const el = { value };
  const p = { el, images: { [BOX]: [...picked] }, boxes: { [BOX]: { ranges: [] } }, toasts: [] };
  p.remove = (box, gone) => { p.images[box] = p.images[box].filter(img => !gone.includes(img)); };
  const clearBox = box => { el.value = ''; p.boxes[box].ranges = []; };
  const names = ['document', 'images', 'boxes', 'uploadImage', 'toast', 'removeImages', 'clearBox'];
  const make = new Function(...names, code + '; return { takeBox, uploadedImages, clearSent };');
  return Object.assign(p, make({ getElementById: () => el }, p.images, p.boxes,
    (box, img) => upload(img, p), text => p.toasts.push(text), p.remove, clearBox));
}
const image = (id, uploaded = Promise.resolve()) => ({ blob: {}, id, uploaded });

// Another chat's text and image, put in the box while the first upload runs.
{
  let done;
  const first = image(undefined, new Promise(resolve => { done = resolve; }));
  const p = page(' for A ', [first]);
  p.boxes[BOX].ranges = [[1, 4]];
  const msg = p.takeBox(BOX);
  const waiting = p.uploadedImages(BOX, msg.picked);
  p.el.value = 'approve (for B)';
  p.boxes[BOX].ranges = [];
  const second = image('2');
  p.images[BOX].push(second);
  first.id = '1';
  done();
  const sent = await waiting;
  assert.deepEqual(sent, [first]);
  assert.equal(msg.text, 'for A');
  assert.deepEqual(msg.parts, [{ text: 'for', pasted: true }, { text: ' A', pasted: false }]);
  p.clearSent(BOX, msg, sent);
  assert.equal(p.el.value, 'approve (for B)');
  assert.deepEqual(p.images[BOX], [second]);
}

// Nothing changed meanwhile: the box is emptied.
{
  const p = page('hi ', [image('1')]);
  const msg = p.takeBox(BOX);
  p.clearSent(BOX, msg, await p.uploadedImages(BOX, msg.picked));
  assert.equal(p.el.value, '');
  assert.deepEqual(p.images[BOX], []);
}

// Removed during the first upload.
{
  let done;
  const p = page('hi', [image(undefined, new Promise(resolve => { done = resolve; }))]);
  const { picked } = p.takeBox(BOX);
  const waiting = p.uploadedImages(BOX, picked);
  p.remove(BOX, picked);
  done();
  assert.deepEqual(await waiting, []);
  assert.deepEqual(p.toasts, []);
}

// Removed while Send tries it again: not sent, and not in the way.
for (const works of [true, false]) {
  const p = page('hi', [image(undefined), image('2')], async (img, page) => {
    page.remove(BOX, [img]);
    if (works) img.id = '1';
  });
  const { picked } = p.takeBox(BOX);
  assert.deepEqual(await p.uploadedImages(BOX, picked), [picked[1]], `retry works: ${works}`);
  assert.deepEqual(p.toasts, []);
}

// An image that stays and fails again holds the message back.
{
  const p = page('hi', [image(undefined)]);
  assert.equal(await p.uploadedImages(BOX, p.takeBox(BOX).picked), null);
  assert.equal(p.toasts.length, 1);
}

console.log('pwa_send: ok');
