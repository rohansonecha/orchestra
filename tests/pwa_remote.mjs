// The label of a session on a Sailbox (tui/src/pwa.html).
//   node tests/pwa_remote.mjs
import assert from 'node:assert';
import { readFileSync } from 'node:fs';

const html = readFileSync(new URL('../tui/src/pwa.html', import.meta.url), 'utf8');
const code = html.split('// box-label:start')[1].split('// box-label:end')[0];
const boxLabel = new Function(code + '; return boxLabel;')();
assert.equal(boxLabel({ state: 'sleeping', cost_usd: 0.123 }), '☁ asleep · $0.12');
assert.equal(boxLabel({ state: 'starting', cost_usd: null }), '☁ starting');
console.log('pwa_remote: ok');
