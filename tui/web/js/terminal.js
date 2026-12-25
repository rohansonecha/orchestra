// terminal.js — An agent's own screen, live, with its keys.
import { html, useState, useEffect, useLayoutEffect, useRef, useCallback } from '../vendor/preact-htm.js';
import { get, post, path } from './api.js';
import { chatById, useStore } from './store.js';
import { Button, EmptyState, IconButton, PHONE, Spinner, StatusDot, local, toast, useMedia } from './ui.js';
import { keyPress, parseAnsi, runCss, withCursor } from './ansi.js';
import { ChatBack, PageHead } from './widgets.js';

const EVERY = 1000;
const MIN_FONT = 5, MAX_FONT = 20;
const LINE = 1.3;
// The width of one character at 1 px font size; measured once.
let charWidth = 0;

function measure(el) {
  if (charWidth) return charWidth;
  const probe = document.createElement('span');
  probe.className = 'term-probe';
  probe.textContent = 'M'.repeat(100);
  el.appendChild(probe);
  charWidth = probe.getBoundingClientRect().width / 100 / 100;
  probe.remove();
  return charWidth || 0.6;
}

const Run = ({ run }) => run.cursor
  ? html`<span class="term-cursor" style=${runCss(run.style)}>${run.text}</span>`
  : Object.keys(run.style).length
    ? html`<span style=${runCss(run.style)}>${run.text}</span>` : run.text;

/// The keys go out one request after the other, so they arrive in order.
/// Letters typed meanwhile travel together.
function useKeys(chat, sent) {
  const queue = useRef([]);
  const busy = useRef(false);
  return useCallback(async what => {
    const last = queue.current[queue.current.length - 1];
    if (last && what.text && last.text) last.text += what.text;
    else if (last && what.keys && last.keys) last.keys.push(...what.keys);
    else queue.current.push(what.text ? { text: what.text } : { keys: [...what.keys] });
    if (busy.current) return;
    busy.current = true;
    try {
      while (queue.current.length) await post(`${path('chats', chat)}/keys`, queue.current.shift());
    } catch (e) {
      queue.current = [];
      toast(e.message);
    } finally {
      busy.current = false;
    }
    sent();
  }, [chat]);
}

/// The screen, asked for every second while the page is visible.
function useScreen(chat) {
  const [screen, setScreen] = useState(null);
  const [error, setError] = useState(null);
  const ask = useRef(() => {});
  useEffect(() => {
    let on = true, timer = null, running = false;
    setScreen(null);
    setError(null);
    const load = async () => {
      clearTimeout(timer);
      if (running) return;
      running = true;
      try {
        const s = await get(`${path('chats', chat)}/screen`);
        if (!on) return;
        setScreen(old => (old && JSON.stringify(old) === JSON.stringify(s) ? old : s));
        setError(null);
      } catch (e) {
        if (on) setError(e.message);
      } finally {
        running = false;
        if (on && document.visibilityState !== 'hidden') timer = setTimeout(load, EVERY);
      }
    };
    ask.current = () => { clearTimeout(timer); timer = setTimeout(load, 80); };
    const seen = () => { if (document.visibilityState !== 'hidden') load(); };
    document.addEventListener('visibilitychange', seen);
    load();
    return () => {
      on = false;
      clearTimeout(timer);
      document.removeEventListener('visibilitychange', seen);
    };
  }, [chat]);
  return { screen, error, refresh: () => ask.current() };
}

// What answers a question comes first: a phone shows about seven.
const KEYS = [
  ['Esc', 'Escape'], ['↑', 'Up'], ['↓', 'Down'], ['←', 'Left'], ['→', 'Right'], ['Enter', 'Enter', 'Enter'],
  ['Tab', 'Tab'], ['⇧Tab', 'BTab'], ['Ctrl+C', 'C-c'], ['1', '1'], ['2', '2'], ['3', '3'], ['4', '4'], ['5', '5'],
  ['Space', 'Space'], ['⌫', 'BSpace'],
];
const SPOKEN = { '←': 'Left', '↑': 'Up', '↓': 'Down', '→': 'Right', '⌫': 'Backspace', '⇧Tab': 'Shift Tab' };

export function TerminalView({ chat: id }) {
  const chat = useStore(s => chatById(s.state, id));
  const loaded = useStore(s => !!s.state);
  const phone = useMedia(`${PHONE}, (pointer: coarse)`);
  const { screen, error, refresh } = useScreen(id);
  const send = useKeys(id, refresh);
  const [font, keepFont] = useState(() => local.get('terminal.font')); // null: fitted to the width
  const setFont = size => { keepFont(size); local.set('terminal.font', size); };
  const [fit, setFit] = useState(12);
  const [focused, setFocused] = useState(false);
  const [line, setLine] = useState('');
  const box = useRef(null);
  const cols = screen ? screen.cols : 0;

  // The font at which every column fits.
  useLayoutEffect(() => {
    const el = box.current;
    if (!el || !cols) return;
    const w = measure(el);
    const work = () => {
      const style = getComputedStyle(el);
      const room = el.clientWidth - parseFloat(style.paddingLeft) - parseFloat(style.paddingRight);
      setFit(Math.max(MIN_FONT - 2, Math.min(14, Math.floor(room / cols / w * 20) / 20)));
    };
    work();
    const seen = new ResizeObserver(work);
    seen.observe(el);
    return () => seen.disconnect();
  }, [cols]);

  // Start at the end of the screen, where the agent writes.
  const first = useRef(true);
  useLayoutEffect(() => { first.current = true; }, [id]);
  useLayoutEffect(() => {
    if (!screen || !box.current || !first.current) return;
    first.current = false;
    box.current.scrollTop = box.current.scrollHeight;
  }, [screen, fit]);

  // Pinch: the font follows the fingers.
  const size = font || fit;
  const now = useRef(size);
  now.current = size;
  useEffect(() => {
    const el = box.current;
    if (!el) return;
    let from = 0, base = 0;
    const gap = t => Math.hypot(t[0].clientX - t[1].clientX, t[0].clientY - t[1].clientY);
    const start = e => { if (e.touches.length === 2) { from = gap(e.touches); base = now.current; } };
    const move = e => {
      if (e.touches.length !== 2 || !from) return;
      e.preventDefault();
      setFont(Math.min(MAX_FONT, Math.max(MIN_FONT - 2, base * gap(e.touches) / from)));
    };
    const end = () => { from = 0; };
    el.addEventListener('touchstart', start, { passive: true });
    el.addEventListener('touchmove', move, { passive: false });
    el.addEventListener('touchend', end, { passive: true });
    return () => {
      el.removeEventListener('touchstart', start);
      el.removeEventListener('touchmove', move);
      el.removeEventListener('touchend', end);
    };
  }, [!!screen]);

  const zoom = by => setFont(Math.min(MAX_FONT, Math.max(MIN_FONT, by > 0 ? Math.ceil(size * 1.2) : Math.floor(size / 1.2))));
  const onKey = e => {
    const what = keyPress(e);
    if (!what) return;
    // Copying a selection is not Ctrl+C for the agent.
    if (what.keys && what.keys[0] === 'C-c' && String(getSelection())) return;
    e.preventDefault();
    e.stopPropagation();
    send(what);
  };
  const onPaste = e => {
    const text = e.clipboardData.getData('text');
    if (!text) return;
    e.preventDefault();
    send({ text });
  };
  const sendLine = e => {
    e.preventDefault();
    if (line) send({ text: line });
    send({ keys: ['Enter'] });
    setLine('');
  };

  if (loaded && !chat) {
    return html`<div class="pn-page"><${PageHead} title="Terminal" />
      <${EmptyState} icon="terminal" title="This session is gone" /></div>`;
  }
  const lines = screen ? parseAnsi(screen.text) : [];
  const cur = screen && screen.cursor;
  // tmux leaves the empty lines at the end out or in; the cursor's must be there.
  while (cur && lines.length <= cur[1]) lines.push([]);

  return html`<div class="pn-page term-page">
    <${PageHead} title=${chat ? chat.title || chat.name : 'Terminal'}
      lead=${html`<${ChatBack} chat=${id} />`}
      sub=${chat && html`<${StatusDot} status=${chat.status} /><span>Terminal</span>${cols ? html`<span class="pn-quiet">${cols} × ${screen.rows}</span>` : null}`}>
      <${IconButton} icon="minus" label="Smaller text" onClick=${() => zoom(-1)} />
      <button type="button" class=${`term-fit ${font ? '' : 'on'}`} onClick=${() => setFont(null)}>Fit</button>
      <${IconButton} icon="plus" label="Larger text" onClick=${() => zoom(1)} />
    <//>
    <div class=${`term-screen ${focused ? 'focused' : ''}`} ref=${box} tabindex="0" data-keys role="textbox"
      aria-label="The agent's terminal" aria-multiline="true"
      onFocus=${() => setFocused(true)} onBlur=${() => setFocused(false)}
      onKeyDown=${onKey} onPaste=${onPaste}>
      ${screen
        ? html`<pre style=${{ fontSize: `${size}px`, lineHeight: LINE }}>${lines.map((runs, y) => {
            const shown = cur && cur[1] === y ? withCursor(runs, cur[0]) : runs;
            return html`<div key=${y}>${shown.length ? shown.map((r, i) => html`<${Run} key=${i} run=${r} />`) : '\n'}</div>`;
          })}</pre>`
        : html`<div class="term-wait">${error || html`<${Spinner} />`}</div>`}
    </div>
    ${screen && error && html`<div class="term-stale">${error}. Showing the last screen.</div>`}
    ${phone
      ? html`<div class="term-pad">
          <div class="term-keys">${KEYS.map(([label, key, wide]) => html`
            <button type="button" key=${key} class=${wide ? 'wide' : ''} aria-label=${SPOKEN[label] || label}
              onPointerDown=${e => e.preventDefault()} onClick=${() => send({ keys: [key] })}>${label}</button>`)}
          </div>
          <form class="term-line" onSubmit=${sendLine}>
            <input value=${line} onInput=${e => setLine(e.target.value)} placeholder="Type to the terminal"
              autocapitalize="off" autocomplete="off" autocorrect="off" spellcheck="false" enterkeyhint="send" />
            <${Button} type="submit" kind="primary">Send<//>
          </form>
        </div>`
      : html`<div class="term-hint">${focused
          ? html`Typing goes to the agent. Click outside to stop.`
          : html`Click the screen to type.`}
          <span class="term-hint-keys">${KEYS.slice(0, 9).filter(k => k[0] !== '⇧Tab').map(([label, key]) => html`
            <button type="button" key=${key} aria-label=${SPOKEN[label] || label} onMouseDown=${e => e.preventDefault()}
              onClick=${() => send({ keys: [key] })}>${label}</button>`)}</span>
        </div>`}
  </div>`;
}
