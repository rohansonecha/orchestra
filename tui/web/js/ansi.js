// ansi.js — A captured terminal screen as styled runs of text. Pure: the
// terminal view turns the runs into spans, so nothing here is ever HTML.

// Everything that is not text: CSI (colours are the ones ending in "m"), OSC
// (titles, links) and the two-character sequences.
// eslint-disable-next-line no-control-regex
const ESCAPE = /\x1b\[([0-9:;<=>?]*)[ -/]*([@-~])|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[ -/]*[0-~]/g;

const LEVELS = [0, 95, 135, 175, 215, 255];
const hex = (r, g, b) => '#' + [r, g, b].map(n => n.toString(16).padStart(2, '0')).join('');

/// The colour of palette entry `n`: the first 16 follow the page's theme.
export function paletteColor(n) {
  if (n < 16) return `var(--ansi-${n})`;
  if (n < 232) {
    const i = n - 16;
    return hex(LEVELS[Math.floor(i / 36)], LEVELS[Math.floor(i / 6) % 6], LEVELS[i % 6]);
  }
  const grey = 8 + (n - 232) * 10;
  return hex(grey, grey, grey);
}

const byte = n => Number.isInteger(n) && n >= 0 && n <= 255;

/// The colour after a 38 or 48 at `codes[i]`, and how many codes it took.
function extended(codes, i) {
  if (codes[i + 1] === 5) return [byte(codes[i + 2]) ? paletteColor(codes[i + 2]) : null, 2];
  if (codes[i + 1] === 2) {
    const rgb = codes.slice(i + 2, i + 5);
    return [rgb.length === 3 && rgb.every(byte) ? hex(...rgb) : null, 4];
  }
  return [null, 0];
}

const FLAGS = {
  1: ['bold', true], 2: ['dim', true], 3: ['italic', true], 4: ['underline', true],
  7: ['inverse', true], 9: ['strike', true], 23: ['italic', false], 24: ['underline', false],
  27: ['inverse', false], 29: ['strike', false],
};

/// `style` after the codes of one `ESC[…m`.
export function applySgr(style, params) {
  let s = { ...style };
  // "4:3" is a curly underline and "38:2::r:g:b" a colour in one parameter.
  const codes = params.split(';').flatMap(p => {
    if (!p.includes(':')) return [p === '' ? 0 : Number(p)];
    const sub = p.split(':');
    if (sub[0] === '4') return [sub[1] === '0' ? 24 : 4];
    if (sub[1] === '2' && sub.length > 5) sub.splice(2, 1); // the colour space
    return sub.map(Number);
  });
  for (let i = 0; i < codes.length; i++) {
    const c = codes[i];
    if (c === 0) s = {};
    else if (c === 22) { delete s.bold; delete s.dim; }
    else if (FLAGS[c]) { const [k, on] = FLAGS[c]; if (on) s[k] = true; else delete s[k]; }
    else if (c === 38 || c === 48) {
      const [color, used] = extended(codes, i);
      if (color) s[c === 38 ? 'fg' : 'bg'] = color;
      i += used;
    }
    else if (c >= 30 && c <= 37) s.fg = paletteColor(c - 30);
    else if (c >= 90 && c <= 97) s.fg = paletteColor(c - 82);
    else if (c >= 40 && c <= 47) s.bg = paletteColor(c - 40);
    else if (c >= 100 && c <= 107) s.bg = paletteColor(c - 92);
    else if (c === 39) delete s.fg;
    else if (c === 49) delete s.bg;
  }
  return s;
}

const same = (a, b) => {
  const k = Object.keys(a);
  return k.length === Object.keys(b).length && k.every(x => a[x] === b[x]);
};

/// The screen as lines of `{text, style}` runs. Colours carry over a line end.
export function parseAnsi(text) {
  let style = {};
  return String(text || '').replace(/\r/g, '').split('\n').map(line => {
    const runs = [];
    const add = t => {
      // eslint-disable-next-line no-control-regex
      t = t.replace(/[\x00-\x08\x0b-\x1f\x7f]/g, '');
      if (!t) return;
      const last = runs[runs.length - 1];
      if (last && same(last.style, style)) last.text += t;
      else runs.push({ text: t, style });
    };
    let at = 0;
    for (const m of line.matchAll(ESCAPE)) {
      add(line.slice(at, m.index));
      at = m.index + m[0].length;
      if (m[2] === 'm' && !/[<=>?]/.test(m[1])) style = applySgr(style, m[1]);
    }
    add(line.slice(at));
    return runs;
  });
}

/// How many cells a character takes, near enough for a cursor.
export function cells(ch) {
  const c = ch.codePointAt(0);
  if (c === 0x200d || (c >= 0x300 && c <= 0x36f) || (c >= 0xfe00 && c <= 0xfe0f)) return 0;
  return (c >= 0x1100 && c <= 0x115f) || (c >= 0x2e80 && c <= 0xa4cf) || (c >= 0xac00 && c <= 0xd7a3)
    || (c >= 0xf900 && c <= 0xfaff) || (c >= 0xfe30 && c <= 0xfe6f) || (c >= 0xff00 && c <= 0xff60)
    || (c >= 0x1f300 && c <= 0x1faff) || (c >= 0x20000 && c <= 0x3fffd) ? 2 : 1;
}

/// `runs` with the cell at column `x` marked as the cursor.
export function withCursor(runs, x) {
  const out = [];
  let col = 0, done = false;
  for (const run of runs) {
    let from = 0, i = 0;
    for (const ch of run.text) {
      const w = cells(ch);
      if (!done && w && x < col + w) {
        if (i > from) out.push({ text: run.text.slice(from, i), style: run.style });
        out.push({ text: ch, style: run.style, cursor: true });
        from = i + ch.length;
        done = true;
      }
      i += ch.length;
      col += w;
    }
    if (from < run.text.length) out.push({ text: run.text.slice(from), style: run.style });
  }
  if (!done) {
    if (x > col) out.push({ text: ' '.repeat(x - col), style: {} });
    out.push({ text: ' ', style: {}, cursor: true });
  }
  return out;
}

// Agents pick exact colours for a dark or a light terminal; ours is the page's.
const GROUND = { light: '#fbfaf7', dark: '#171715' }; // --term-bg
const rgb = h => [1, 3, 5].map(i => parseInt(h.slice(i, i + 2), 16));
const light = h => {
  const [r, g, b] = rgb(h).map(n => n / 255).map(n => (n <= 0.04045 ? n / 12.92 : ((n + 0.055) / 1.055) ** 2.4));
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
};
export const contrast = (a, b) => {
  const [x, y] = [light(a), light(b)];
  return (Math.max(x, y) + 0.05) / (Math.min(x, y) + 0.05);
};

/// `color` moved to black or white until it can be read on that theme.
export function readable(color, theme) {
  const end = theme === 'light' ? 0 : 255;
  let c = color;
  for (let k = 0.1; k < 1 && contrast(c, GROUND[theme]) < 4.5; k += 0.1) c = hex(...rgb(color).map(n => Math.round(n + (end - n) * k)));
  return c;
}

/// The CSS of a run's style.
export function runCss(style) {
  let { fg, bg } = style;
  const exact = c => c && c[0] === '#';
  if (!style.inverse && !bg && exact(fg)) {
    const [l, d] = [readable(fg, 'light'), readable(fg, 'dark')];
    if (l !== d) fg = `light-dark(${l}, ${d})`;
  } else if (!style.inverse && !fg && exact(bg)) fg = light(bg) > 0.18 ? '#1b1b19' : '#f3f1ea';
  if (style.inverse) [fg, bg] = [bg || 'var(--term-bg)', fg || 'var(--term-fg)'];
  const css = {};
  if (fg) css.color = fg;
  if (bg) css.backgroundColor = bg;
  if (style.bold) css.fontWeight = 600;
  if (style.dim) css.opacity = 0.6;
  if (style.italic) css.fontStyle = 'italic';
  const line = [style.underline && 'underline', style.strike && 'line-through'].filter(Boolean);
  if (line.length) css.textDecoration = line.join(' ');
  return css;
}

// Keys of a laptop keyboard by the names the API takes.
const NAMED = {
  Enter: 'Enter', Escape: 'Escape', Tab: 'Tab', Backspace: 'BSpace', Delete: 'DC',
  ArrowUp: 'Up', ArrowDown: 'Down', ArrowLeft: 'Left', ArrowRight: 'Right',
  Home: 'Home', End: 'End', PageUp: 'PPage', PageDown: 'NPage', ' ': 'Space',
};

/// What a key press sends: `{keys}`, `{text}`, or null when it is the
/// browser's own (⌘ shortcuts, a lone Shift, letters being composed).
export function keyPress(e) {
  if (e.isComposing || e.metaKey) return null;
  if (e.key === 'Tab' && e.shiftKey) return { keys: ['BTab'] };
  if (NAMED[e.key] && !e.ctrlKey && !e.altKey) return { keys: [NAMED[e.key]] };
  if ([...e.key].length !== 1) return null;
  if (e.ctrlKey && !e.altKey) {
    return /^[a-z]$/i.test(e.key) && !e.shiftKey ? { keys: ['C-' + e.key.toLowerCase()] } : null;
  }
  return { text: e.key };
}
