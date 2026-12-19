// How the phone page tells typed from pasted text (tui/src/pwa.html).
//   node tests/pwa_paste.mjs
import assert from 'node:assert';
import { readFileSync } from 'node:fs';

const html = readFileSync(new URL('../tui/src/pwa.html', import.meta.url), 'utf8');
const [, rest] = html.split('// paste-ranges:start');
const [code] = rest.split('// paste-ranges:end');
const { editRanges, isPaste, messageParts } =
  new Function(code + '; return { editRanges, isPaste, messageParts };')();

// A text box: `edit` replaces [from, to) with `text`, as one input event.
function box() {
  return {
    text: '', ranges: [],
    edit(from, to, text, pasted = false) {
      const next = this.text.slice(0, from) + text + this.text.slice(to);
      this.ranges = editRanges(this.ranges, this.text, next, from + text.length, pasted);
      this.text = next;
      return this;
    },
    type(text) { for (const c of text) this.edit(this.text.length, this.text.length, c); return this; },
    paste(text) { return this.edit(this.text.length, this.text.length, text, true); },
    parts() { return messageParts(this.text, this.ranges).map(p => [p.text, p.pasted]); },
  };
}

assert.deepEqual(box().type('look: ').paste('a\nb').type(' ok').parts(),
  [['look: ', false], ['a\nb', true], [' ok', false]]);

// Typing in the middle of a paste splits it.
assert.deepEqual(box().paste('abcd').edit(2, 2, 'X').parts(),
  [['ab', true], ['X', false], ['cd', true]]);

// No range is left once the paste is gone.
assert.deepEqual(box().type('hi ').paste('abc').edit(3, 6, '').ranges, []);
assert.deepEqual(box().paste('abc').edit(0, 3, 'typed').ranges, []);

// A paste in front of typed text marks only the paste.
assert.deepEqual(box().type('tail').edit(0, 0, 'paste ', true).parts(),
  [['paste ', true], ['tail', false]]);
assert.deepEqual(editRanges([], 'aa', 'aaaa', 4, true), [[2, 4]]);

// Whitespace around the whole message is trimmed.
assert.deepEqual(box().type('  ').paste(' a ').type(' b ').parts(),
  [['a ', true], [' b', false]]);

assert.equal(isPaste('insertFromPaste', 'x'), true);
assert.equal(isPaste('insertText', 'x'.repeat(801)), true);
assert.equal(isPaste('insertDictationResult', 'x'.repeat(801)), false);
assert.equal(isPaste('insertText', 'hi'), false);

console.log('pwa_paste: ok');
