// How the phone page sizes and labels images (tui/src/pwa.html).
//   node tests/pwa_images.mjs
import assert from 'node:assert';
import { readFileSync } from 'node:fs';

const html = readFileSync(new URL('../tui/src/pwa.html', import.meta.url), 'utf8');
const [, rest] = html.split('// images:start');
const [code] = rest.split('// images:end');
const { fitWithin, labelImages } =
  new Function(code + '; return { fitWithin, labelImages };')();

assert.deepEqual(fitWithin(4032, 3024, 2000), [2000, 1500]);
assert.deepEqual(fitWithin(3024, 4032, 2000), [1500, 2000]);
assert.deepEqual(fitWithin(800, 600, 2000), [800, 600]);
assert.deepEqual(fitWithin(10000, 1, 2000), [2000, 1]);

const line = id => `[Attached image: /root/.orchestra/uploads/${id}.jpg]`;
assert.equal(labelImages(`look\n${line('0a-1')}\n${line('0b-2')}`), 'look\n🖼 image\n🖼 image');
assert.equal(labelImages('[Attached image: /etc/x.jpg]'), '[Attached image: /etc/x.jpg]');

console.log('pwa_images: ok');
