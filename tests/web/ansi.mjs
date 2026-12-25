// The terminal view's reading of a captured screen (tui/web/js/ansi.js).
//   node tests/web/ansi.mjs
import assert from 'node:assert';
import { applySgr, contrast, readable, keyPress, paletteColor, parseAnsi, runCss, withCursor } from '../../tui/web/js/ansi.js';

const E = '\x1b[';

// Plain text, and lines.
assert.deepEqual(parseAnsi('a\nb'), [[{ text: 'a', style: {} }], [{ text: 'b', style: {} }]]);
assert.deepEqual(parseAnsi(''), [[]]);
assert.deepEqual(parseAnsi(null), [[]]);

// Markup stays text: nothing here is ever HTML.
assert.equal(parseAnsi('<img src=x onerror=1>')[0][0].text, '<img src=x onerror=1>');

// Attributes on and off, and a colour that goes on over the line end.
assert.deepEqual(parseAnsi(`${E}1;31mred\nstill${E}22m thin${E}0m.`), [
  [{ text: 'red', style: { bold: true, fg: 'var(--ansi-1)' } }],
  [
    { text: 'still', style: { bold: true, fg: 'var(--ansi-1)' } },
    { text: ' thin', style: { fg: 'var(--ansi-1)' } },
    { text: '.', style: {} },
  ],
]);

// Runs with the same style are one run.
assert.equal(parseAnsi(`a${E}0mb${E}mc`)[0].length, 1);

// 16, 256 and RGB colours, with semicolons and with colons.
assert.equal(applySgr({}, '95').fg, 'var(--ansi-13)');
assert.equal(applySgr({}, '103').bg, 'var(--ansi-11)');
assert.equal(applySgr({}, '38;5;9').fg, 'var(--ansi-9)');
assert.equal(applySgr({}, '38;5;174').fg, '#d78787');
assert.equal(applySgr({}, '48;5;255').bg, '#eeeeee');
assert.equal(paletteColor(16), '#000000');
assert.equal(applySgr({}, '38;2;215;119;87').fg, '#d77757');
assert.equal(applySgr({}, '38:2::215:119:87').fg, '#d77757');
assert.equal(applySgr({}, '38:2:215:119:87').fg, '#d77757');
assert.deepEqual(applySgr({}, '38;2;1;2;3;1'), { fg: '#010203', bold: true });
assert.deepEqual(applySgr({}, '38;5;999'), {});
assert.deepEqual(applySgr({ underline: true }, '4:0'), {});
assert.deepEqual(applySgr({}, '4:3'), { underline: true });
assert.deepEqual(applySgr({ fg: 'x', bg: 'y' }, '39;49'), {});

// Other sequences and control characters are dropped, links keep their text.
assert.equal(parseAnsi(`${E}?25l${E}2Ka\x1b]8;;https://x\x1b\\link\x1b]8;;\x07\x1b(B\x0f!`)[0].map(r => r.text).join(''), 'alink!');

// Inverse swaps, with the terminal's own colours when none are set.
assert.deepEqual(runCss({ inverse: true }), { color: 'var(--term-bg)', backgroundColor: 'var(--term-fg)' });
assert.deepEqual(runCss({ inverse: true, fg: '#111111' }), { color: 'var(--term-bg)', backgroundColor: '#111111' });
// An exact colour is changed only for the theme it cannot be read on.
assert.deepEqual(runCss({ fg: '#777777', bg: '#000000' }), { color: '#777777', backgroundColor: '#000000' });
for (const c of ['#ffffff', '#ffd700', '#000000', '#0000d7', '#d77757']) {
  assert.ok(contrast(readable(c, 'light'), '#fbfaf7') >= 4.5, c);
  assert.ok(contrast(readable(c, 'dark'), '#171715') >= 4.5, c);
}
assert.match(runCss({ fg: '#ffffff' }).color, /^light-dark\(#[0-9a-f]{6}, #ffffff\)$/);
assert.equal(runCss({ bg: '#373737' }).color, '#f3f1ea');
assert.equal(runCss({ underline: true, strike: true }).textDecoration, 'underline line-through');

// The cursor: inside a run, after the text, behind a wide character.
const run = text => [{ text, style: {} }];
assert.deepEqual(withCursor(run('abc'), 1).map(r => [r.text, !!r.cursor]), [['a', false], ['b', true], ['c', false]]);
assert.deepEqual(withCursor(run('ab'), 4).map(r => [r.text, !!r.cursor]), [['ab', false], ['  ', false], [' ', true]]);
assert.deepEqual(withCursor(run('漢b'), 2).map(r => [r.text, !!r.cursor]), [['漢', false], ['b', true]]);
assert.deepEqual(withCursor([], 0).map(r => [r.text, !!r.cursor]), [[' ', true]]);

// Keys of the laptop's keyboard.
const key = (key, more = {}) => keyPress({ key, ...more });
assert.deepEqual(key('a'), { text: 'a' });
assert.deepEqual(key('Enter'), { keys: ['Enter'] });
assert.deepEqual(key(' '), { keys: ['Space'] });
assert.deepEqual(key('Tab', { shiftKey: true }), { keys: ['BTab'] });
assert.deepEqual(key('c', { ctrlKey: true }), { keys: ['C-c'] });
assert.deepEqual(key('@', { ctrlKey: true, altKey: true }), { text: '@' }); // AltGr
assert.equal(key('v', { metaKey: true }), null);
assert.equal(key('V', { ctrlKey: true, shiftKey: true }), null);
assert.equal(key('Shift', { shiftKey: true }), null);
assert.equal(key('a', { isComposing: true }), null);

console.log('ansi: ok');
