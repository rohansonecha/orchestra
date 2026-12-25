// ui.js — The controls every part of the page uses.
import { h, html, render, Component, useState, useEffect, useLayoutEffect, useRef } from '../vendor/preact-htm.js';

// ---- icons: 24x24, drawn with lines ----

const P = d => `<path d="${d}"/>`;
const ICONS = {
  plus: P('M12 5v14M5 12h14'),
  minus: P('M5 12h14'),
  close: P('M6 6l12 12M18 6L6 18'),
  check: P('M5 12.5l4.5 4.5L19 7.5'),
  more: '<g fill="currentColor" stroke="none"><circle cx="5.5" cy="12" r="1.6"/><circle cx="12" cy="12" r="1.6"/><circle cx="18.5" cy="12" r="1.6"/></g>',
  menu: P('M4 8h16M4 16h11'),
  sidebar: '<rect x="3.5" y="4.5" width="17" height="15" rx="3"/>' + P('M9.5 4.5v15'),
  search: '<circle cx="11" cy="11" r="6.5"/>' + P('M16 16l4.5 4.5'),
  board: '<rect x="3.5" y="4.5" width="4.6" height="15" rx="1.4"/><rect x="9.8" y="4.5" width="4.6" height="10" rx="1.4"/><rect x="16.1" y="4.5" width="4.6" height="12.5" rx="1.4"/>',
  artifact: P('M12 3.5l8 4.5v8l-8 4.5L4 16V8z') + P('M4.3 8.2L12 12.5l7.7-4.3M12 12.5v7.8'),
  page: '<rect x="3.5" y="4.5" width="17" height="15" rx="2.5"/>' + P('M3.5 9h17M6.5 6.8h.01M9 6.8h.01'),
  app: '<rect x="4" y="4" width="6.5" height="6.5" rx="1.6"/><rect x="13.5" y="4" width="6.5" height="6.5" rx="1.6"/><rect x="4" y="13.5" width="6.5" height="6.5" rx="1.6"/><rect x="13.5" y="13.5" width="6.5" height="6.5" rx="1.6"/>',
  doc: P('M13.5 3.5h-6a2 2 0 00-2 2v13a2 2 0 002 2h9a2 2 0 002-2v-10z') + P('M13.5 3.5v5h5M8.8 13h6.4M8.8 16.4h4.4'),
  folder: P('M3.5 7.5a2 2 0 012-2h3.6l2 2.4h7.4a2 2 0 012 2v7.6a2 2 0 01-2 2h-13a2 2 0 01-2-2z'),
  chat: P('M20.5 11.5c0 4.1-3.8 7.4-8.5 7.4-1 0-2-.15-2.9-.43L4.5 20l1.3-3.600c-1.450-1.3-2.3-3-2.3-4.9 0-4.1 3.8-7.4 8.5-7.400s8.5 3.3 8.5 7.400z'),
  terminal: '<rect x="3.5" y="4.5" width="17" height="15" rx="2.5"/>' + P('M7.5 9.500l3 2.5-3 2.500M13 15h3.5'),
  settings: P('M4 7.500h9M18.5 7.500H20M4 16.500h1.500M11 16.500h9') + '<circle cx="15.7" cy="7.5" r="2.5"/><circle cx="8.3" cy="16.5" r="2.5"/>',
  edit: P('M14.8 5.200l4 4L8.5 19.500l-4.7.7.7-4.700z') + P('M12.8 7.200l4 4'),
  trash: P('M4.5 7h15M9.5 7V4.800h5V7M6.5 7l.8 11.300a1.8 1.8 0 001.8 1.700h5.800a1.8 1.8 0 001.8-1.700L17.5 7M10.2 11v5M13.8 11v5'),
  copy: '<rect x="8.5" y="8.5" width="11.5" height="11.5" rx="2.3"/>' + P('M15.5 8.500V6.300A2.3 2.3 0 0013.2 4H6.300A2.3 2.3 0 004 6.300v6.900a2.3 2.3 0 002.3 2.300h2.2'),
  link: P('M10 14a4 4 0 005.7 0l3-3A4 4 0 0013 5.300l-1 1M14 10a4 4 0 00-5.7 0l-3 3a4 4 0 005.7 5.700l1-1'),
  external: P('M13.5 4.500h6v6M19.5 4.500l-8.5 8.500M10 5.500H6.500a2 2 0 00-2 2v10a2 2 0 002 2h10a2 2 0 002-2V14'),
  refresh: P('M19.5 12a7.5 7.5 0 11-2.3-5.400M19.5 3.800v4h-4'),
  send: P('M12 19V5.500M6 11.300l6-6 6 6'),
  stop: '<rect x="7" y="7" width="10" height="10" rx="2" fill="currentColor" stroke="none"/>',
  image: '<rect x="3.5" y="4.5" width="17" height="15" rx="2.8"/><circle cx="8.7" cy="9.7" r="1.5"/>' + P('M4 17l4.8-4.8 4 4 2.8-2.8 4.7 4.5'),
  play: P('M8 5.500l10.5 6.500L8 18.500z'),
  pause: P('M9 6v12M15 6v12'),
  move: P('M4.5 12h14M13 6.500l5.5 5.5-5.5 5.5'),
  'chevron-down': P('M6.5 9.500l5.5 5.5 5.5-5.5'),
  'chevron-up': P('M6.5 14.5L12 9l5.5 5.5'),
  'chevron-right': P('M9.5 6.500l5.5 5.5-5.5 5.5'),
  'chevron-left': P('M14.5 6.500L9 12l5.5 5.5'),
  'arrow-down': P('M12 5v13.500M6 12.700l6 6 6-6'),
  warning: P('M12 4.500l8.5 15h-17z') + P('M12 10.500v4M12 17h.01'),
  question: '<circle cx="12" cy="12" r="8.5"/>' + P('M9.7 9.700a2.4 2.4 0 114 1.900c-.9.7-1.7 1.2-1.7 2.300M12 16.700h.01'),
  info: '<circle cx="12" cy="12" r="8.5"/>' + P('M12 11.200v5M12 7.900h.01'),
  read: P('M2.8 12S6 5.8 12 5.8 21.2 12 21.2 12 18 18.2 12 18.2 2.8 12 2.8 12z') + '<circle cx="12" cy="12" r="2.7"/>',
  tool: P('M14.5 6.200a4 4 0 00-5 5L4.3 16.400a2.3 2.3 0 003.3 3.300l5.2-5.200a4 4 0 005-5l-2.5 2.5-2.6-.7-.7-2.600z'),
  box: '<rect x="4" y="5" width="16" height="6" rx="1.8"/><rect x="4" y="13" width="16" height="6" rx="1.8"/>' + P('M7.5 8h.01M7.5 16h.01'),
  user: '<circle cx="12" cy="8.5" r="3.7"/>' + P('M5 19.500c.8-3.3 3.6-5 7-5s6.2 1.7 7 5'),
  sun: '<circle cx="12" cy="12" r="3.7"/>' + P('M12 3.500v2M12 18.500v2M3.5 12h2M18.5 12h2M6 6l1.4 1.400M16.6 16.600L18 18M18 6l-1.4 1.400M7.4 16.600L6 18'),
  moon: P('M19.5 14.300A8 8 0 019.7 4.500a8 8 0 109.8 9.800z'),
  spark: P('M12 4c.8 5 3 7.2 8 8-5 .8-7.2 3-8 8-.8-5-3-7.2-8-8 5-.8 7.2-3 8-8z'),
  keyboard: '<rect x="3" y="6.5" width="18" height="11" rx="2.3"/>' + P('M6.5 10h.01M10 10h.01M14 10h.01M17.5 10h.01M8.5 14h7'),
  cloud: P('M7.5 18.5a4 4 0 01-.6-7.95 5.3 5.3 0 0110.2-.9 4.450 4.450 0 01-.6 8.850z'),
  fold: P('M12 3.5V9M9 6.5l3 3 3-3M12 20.5V15M9 17.500l3-3 3 3M4.500 12h15'),
  mode: P('M13 3.5l-7.500 10H12l-1 7 7.500-10H12z'),
  model: '<rect x="6.5" y="6.5" width="11" height="11" rx="2.5"/>' + P('M10 3.5v3M14 3.5v3M10 17.5v3M14 17.5v3M3.500 10h3M3.500 14h3M17.5 10h3M17.5 14h3'),
  clock: '<circle cx="12" cy="12" r="8.5"/>' + P('M12 7.500V12l3 2'),
};

export const Icon = ({ name, size = 18, class: cls = '' }) => html`<svg class=${`icon ${cls}`}
  viewBox="0 0 24 24" width=${size} height=${size} aria-hidden="true"
  dangerouslySetInnerHTML=${{ __html: ICONS[name] || ICONS.info }} />`;

// ---- helpers ----

export const cx = (...names) => names.filter(Boolean).join(' ');

function sameProps(a, b) {
  const ka = Object.keys(a);
  return ka.length === Object.keys(b).length && ka.every(k => Object.is(a[k], b[k]));
}

/** `C`, drawn again only when a prop changed. */
export function memo(C, same = sameProps) {
  return class extends Component {
    shouldComponentUpdate(next) { return !same(this.props, next); }
    render(props) { return h(C, props); }
  };
}

export function useMedia(query) {
  const [on, set] = useState(() => matchMedia(query).matches);
  useEffect(() => {
    const m = matchMedia(query);
    const f = () => set(m.matches);
    f();
    m.addEventListener('change', f);
    return () => m.removeEventListener('change', f);
  }, [query]);
  return on;
}

/** Also a phone on its side, which is as wide as a small laptop's window. */
export const PHONE = '(max-width: 767px), (max-height: 500px) and (pointer: coarse)';
export const usePhone = () => useMedia(PHONE);
/** A finger, not a mouse: Enter breaks the line, nothing shows on hover. */
export const isTouch = () => matchMedia('(pointer: coarse)').matches;

/** `unix` seconds as "now", "5m", "3h", "2d", "14 Oct". */
export function timeAgo(unix) {
  if (!unix) return '';
  const s = Math.max(0, Date.now() / 1000 - unix);
  if (s < 60) return 'now';
  if (s < 3600) return `${Math.floor(s / 60)}m`;
  if (s < 86400) return `${Math.floor(s / 3600)}h`;
  if (s < 86400 * 14) return `${Math.floor(s / 86400)}d`;
  return new Date(unix * 1000).toLocaleDateString('en-GB', { day: 'numeric', month: 'short' });
}

/** Draws again every `ms`, for text such as "5m". */
export function useTick(ms = 30000) {
  const [, tick] = useState(0);
  useEffect(() => {
    const t = setInterval(() => tick(n => n + 1), ms);
    return () => clearInterval(t);
  }, [ms]);
}

/** Copy `text`; also on a plain http address, where the clipboard API is absent. */
export async function copyText(text) {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch (e) {
    const el = document.createElement('textarea');
    el.value = text;
    el.style.cssText = 'position:fixed;opacity:0;font-size:16px';
    document.body.append(el);
    el.select();
    let ok = false;
    try { ok = document.execCommand('copy'); } catch (err) { /* not allowed */ }
    el.remove();
    return ok;
  }
}

/** The page's settings in the browser; storage can be off or full. */
export const local = {
  get(key, otherwise = null) {
    try {
      const v = localStorage.getItem('orchestra.' + key);
      return v === null ? otherwise : JSON.parse(v);
    } catch (e) { return otherwise; }
  },
  set(key, value) {
    try { localStorage.setItem('orchestra.' + key, JSON.stringify(value)); } catch (e) { /* kept until a reload */ }
  },
};

/** Useful in lists: a press that is a key too. */
export const pressable = f => ({
  role: 'button',
  tabIndex: 0,
  onClick: f,
  onKeyDown: e => {
    if (e.target === e.currentTarget && (e.key === 'Enter' || e.key === ' ')) { e.preventDefault(); f(e); }
  },
});

// ---- small controls ----

export const Spinner = ({ size = 16 }) => html`<span class="spinner" style=${`width:${size}px;height:${size}px`} role="status" aria-label="Loading" />`;

export function Button({ kind, size, disabled, busy, onClick, type = 'button', icon, class: cls, children, ...rest }) {
  return html`<button ...${rest} type=${type} disabled=${disabled || busy} aria-busy=${busy ? 'true' : undefined}
    class=${cx('btn', kind, size, busy && 'busy', cls)} onClick=${onClick}>
    ${icon && html`<${Icon} name=${icon} size=${size === 'small' ? 15 : 17} />`}
    <span class="btn-label">${children}</span>
    ${busy && html`<${Spinner} size=${14} />`}
  </button>`;
}

export function IconButton({ icon, label, onClick, disabled, size = 18, class: cls, active, ...rest }) {
  return html`<button ...${rest} type="button" class=${cx('icon-btn', active && 'active', cls)} title=${label}
    aria-label=${label} disabled=${disabled} onClick=${onClick}><${Icon} name=${icon} size=${size} /></button>`;
}

export const STATUS = {
  working: 'Working', waiting: 'Waiting for an answer', failing: 'Failing', ready: 'Ready', starting: 'Starting', stopped: 'Stopped',
};
export const StatusDot = ({ status }) =>
  html`<span class=${`dot ${status}`} role="img" aria-label=${STATUS[status] || status} title=${STATUS[status] || status} />`;

export const Badge = ({ tone, children }) => html`<span class=${cx('badge', tone)}>${children}</span>`;

export const EmptyState = ({ icon, title, text, action }) => html`<div class="empty">
  ${icon && html`<div class="empty-icon"><${Icon} name=${icon} size=${22} /></div>`}
  <div class="empty-title">${title}</div>
  ${text && html`<div class="empty-text">${text}</div>`}
  ${action && html`<div class="empty-action">${action}</div>`}
</div>`;

export const Toggle = ({ checked, onChange, label, disabled }) => html`<label class=${cx('toggle', disabled && 'disabled')}>
  <input type="checkbox" role="switch" checked=${checked} disabled=${disabled} onChange=${e => onChange(e.currentTarget.checked)} />
  <span class="toggle-track" /><span class="toggle-label">${label}</span>
</label>`;

/** The browser's own list: the best one on a phone. */
export function Select({ value, onChange, options, label, disabled }) {
  const ref = useRef(null);
  // A refused choice goes back to the value.
  useLayoutEffect(() => { ref.current.value = value; });
  return html`<span class="select"><select ref=${ref} aria-label=${label} title=${label} disabled=${disabled}
    onChange=${e => onChange(e.currentTarget.value)}>
    ${options.map(o => html`<option key=${o.value} value=${o.value}>${o.label}</option>`)}
  </select><${Icon} name="chevron-down" size=${14} /></span>`;
}

// ---- layers: menus, sheets, dialogs, toasts ----

/** Draws its children at the end of <body>, above and outside everything. */
export function Layer({ children }) {
  const ref = useRef(null);
  if (!ref.current) {
    ref.current = document.createElement('div');
    ref.current.className = 'layer';
  }
  useLayoutEffect(() => {
    const el = ref.current;
    document.body.append(el);
    return () => { render(null, el); el.remove(); };
  }, []);
  useLayoutEffect(() => { render(html`<div class="layer-in">${children}</div>`, ref.current); });
  return null;
}

/** Draw `make(close)` in a layer until it is closed. */
export function openLayer(make) {
  const el = document.createElement('div');
  el.className = 'layer';
  document.body.append(el);
  let open = true;
  const close = () => {
    if (!open) return;
    open = false;
    render(null, el);
    el.remove();
  };
  render(make(close), el);
  return close;
}

// Escape goes to what opened last.
const escapes = [];
document.addEventListener('keydown', e => {
  if (e.key !== 'Escape' || e.isComposing || !escapes.length) return;
  e.preventDefault();
  e.stopPropagation();
  escapes[escapes.length - 1].current(e);
}, true);

export function useEscape(f, on = true) {
  const ref = useRef(f);
  ref.current = f;
  useEffect(() => {
    if (!on) return;
    escapes.push(ref);
    return () => { escapes.splice(escapes.lastIndexOf(ref), 1); };
  }, [on]);
}
/** Calls `f` when the page moves on, as with Back: what was asked about is gone.
 *  A dialog opened together with a move belongs to the new address and stays. */
function useLeave(f) {
  const ref = useRef(f);
  ref.current = f;
  const [at] = useState(() => location.hash);
  useEffect(() => {
    const onMove = () => { if (location.hash !== at) ref.current(); };
    addEventListener('hashchange', onMove);
    return () => removeEventListener('hashchange', onMove);
  }, []);
}
/** Whether a menu or dialog is open, so that page shortcuts keep still. */
export const layerOpen = () => !!document.querySelector('.layer .backdrop');

const FOCUSABLE = 'a[href], button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex="0"]';

/** Keeps Tab inside `ref` and gives the focus back at the end. */
function useFocusTrap(ref) {
  useLayoutEffect(() => {
    const before = document.activeElement;
    const el = ref.current;
    const first = el.querySelector('[data-autofocus]');
    // On a phone the keyboard would cover the sheet: only where text is asked for.
    (first || el).focus({ preventScroll: true });
    const onKey = e => {
      if (e.key !== 'Tab') return;
      const all = [...el.querySelectorAll(FOCUSABLE)].filter(x => x.offsetParent !== null);
      if (!all.length) { e.preventDefault(); return; }
      const at = document.activeElement;
      if (e.shiftKey && (at === all[0] || at === el)) { e.preventDefault(); all[all.length - 1].focus(); }
      else if (!e.shiftKey && at === all[all.length - 1]) { e.preventDefault(); all[0].focus(); }
    };
    el.addEventListener('keydown', onKey);
    return () => {
      el.removeEventListener('keydown', onKey);
      // A menu item can have opened a dialog, which has the focus by now.
      const now = document.activeElement;
      if (now && now !== document.body && !el.contains(now)) return;
      if (before && before.isConnected && !isTouch()) before.focus({ preventScroll: true });
    };
  }, []);
}

/** The bar on top of a sheet: pulling it down closes the sheet. */
function Grabber({ sheet, onClose }) {
  const start = useRef(null);
  const move = e => {
    if (start.current === null) return;
    sheet.current.style.transform = `translateY(${Math.max(0, e.clientY - start.current)}px)`;
  };
  const end = e => {
    if (start.current === null) return;
    const by = e.clientY - start.current;
    start.current = null;
    sheet.current.style.transition = '';
    sheet.current.style.transform = '';
    if (by > 70) onClose();
  };
  return html`<div class="grabber" onPointerDown=${e => {
    start.current = e.clientY;
    sheet.current.style.transition = 'none';
    e.currentTarget.setPointerCapture(e.pointerId);
  }} onPointerMove=${move} onPointerUp=${end} onPointerCancel=${end}><span /></div>`;
}

/** A dialog in the middle of a laptop's window, a sheet on a phone. */
export function Modal(props) {
  return html`<${Layer}><${ModalBox} ...${props} /><//>`;
}

function ModalBox({ title, label, onClose, footer, children, wide, class: cls }) {
  const ref = useRef(null);
  const phone = usePhone();
  useEscape(onClose);
  useLeave(onClose);
  useFocusTrap(ref);
  return html`<div class="backdrop" onPointerDown=${e => { if (e.target === e.currentTarget) { e.preventDefault(); onClose(); } }}>
    <div ref=${ref} class=${cx('modal', wide && 'wide', cls)} role="dialog" aria-modal="true" aria-label=${title || label} tabindex="-1">
      ${phone && html`<${Grabber} sheet=${ref} onClose=${onClose} />`}
      ${title && html`<div class="modal-head"><h2>${title}</h2>
        <${IconButton} icon="close" label="Close" onClick=${onClose} /></div>`}
      <div class="modal-body">${children}</div>
      ${footer && html`<div class="modal-foot">${footer}</div>`}
    </div>
  </div>`;
}

/** Asks first; answers whether Rohan agreed. */
export function confirmDialog({ title, text, confirm = 'OK', cancel = 'Cancel', danger = false }) {
  return new Promise(answer => {
    const close = openLayer(end => {
      const say = v => { end(); answer(v); };
      return html`<${ModalBox} title=${title} class="small" onClose=${() => say(false)} footer=${html`
        <${Button} onClick=${() => say(false)}>${cancel}<//>
        <${Button} kind=${danger ? 'danger' : 'primary'} data-autofocus onClick=${() => say(true)}>${confirm}<//>`}>
        <div class="dialog-text">${text}</div>
      <//>`;
    });
    void close;
  });
}

/** Asks for one line of text; answers it, or null. */
export function promptDialog({ title, value = '', placeholder = '', confirm = 'Save' }) {
  return new Promise(answer => {
    openLayer(end => {
      const say = v => { end(); answer(v); };
      const submit = e => {
        e.preventDefault();
        const text = document.getElementById('prompt-text').value.trim();
        if (text) say(text);
      };
      return html`<${ModalBox} title=${title} class="small" onClose=${() => say(null)} footer=${html`
        <${Button} onClick=${() => say(null)}>Cancel<//>
        <${Button} kind="primary" type="submit" form="prompt-form">${confirm}<//>`}>
        <form id="prompt-form" onSubmit=${submit}>
          <input id="prompt-text" class="input" data-autofocus defaultValue=${value} placeholder=${placeholder}
            aria-label=${title} autocomplete="off" onFocus=${e => e.currentTarget.select()} />
        </form>
      <//>`;
    });
  });
}

/** A menu under `trigger`; on a phone a sheet from the bottom. `items`: a list
 *  (or a function giving one) of {label, icon, note, checked, danger, disabled,
 *  onClick}, {heading} and {divider: true}. Or `children(close)` for other content. */
export function Menu({ trigger, items, children, title, align = 'start', width, class: cls }) {
  const [open, setOpen] = useState(false);
  const ref = useRef(null);
  useLayoutEffect(() => {
    const b = ref.current.querySelector('button');
    if (b) { b.setAttribute('aria-haspopup', 'true'); b.setAttribute('aria-expanded', String(open)); }
  });
  const close = () => setOpen(false);
  return html`<span ref=${ref} class=${cx('menu-anchor', open && 'open', cls)} onClick=${e => {
    if (e.target.closest('button:disabled')) return;
    e.preventDefault();
    e.stopPropagation();
    setOpen(o => !o);
  }}>${trigger}</span>
  ${open && html`<${Layer}><${Popup} anchor=${() => ref.current.getBoundingClientRect()} title=${title} align=${align}
    width=${width} onClose=${close} items=${items}>${children && children(close)}<//><//>`}`;
}

/** The same menu at a point, for a right click or a long press. */
export function openMenuAt(x, y, items, title) {
  openLayer(close => html`<${Popup} anchor=${() => ({ left: x, right: x, top: y, bottom: y })} title=${title}
    align="start" onClose=${close} items=${items} />`);
}

// The open menus. Unlike a dialog, a menu holds nothing that closing could lose.
const menus = new Set();
export const closeMenus = () => [...menus].forEach(close => close());
export const dialogOpen = () => !!document.querySelector('.layer .modal');

function Popup({ anchor, title, align, width, onClose, items, children }) {
  useLeave(onClose);
  useEffect(() => { menus.add(onClose); return () => menus.delete(onClose); }, [onClose]);
  const ref = useRef(null);
  const phone = usePhone();
  useEscape(onClose);
  useFocusTrap(ref);
  useLayoutEffect(() => {
    const el = ref.current;
    if (phone) { el.style.cssText = ''; return; }
    const place = () => {
      const a = anchor();
      const w = el.offsetWidth, tall = el.scrollHeight + 2;
      const below = innerHeight - a.bottom - 14, above = a.top - 14;
      const up = tall > below && above > below;
      const x = align === 'end' ? a.right - w : a.left;
      el.style.left = `${Math.max(8, Math.min(x, innerWidth - w - 8))}px`;
      el.style.maxHeight = `${Math.max(140, Math.min(up ? above : below, 560))}px`;
      el.style.top = up ? '' : `${a.bottom + 6}px`;
      el.style.bottom = up ? `${innerHeight - a.top + 6}px` : '';
    };
    place();
    // Content that arrives later (the list of models) changes the size.
    const seen = new ResizeObserver(place);
    seen.observe(el);
    addEventListener('resize', place);
    return () => { seen.disconnect(); removeEventListener('resize', place); };
  }, [phone]);
  const onKey = e => {
    if (e.key !== 'ArrowDown' && e.key !== 'ArrowUp') return;
    const all = [...ref.current.querySelectorAll('.menu-item:not([disabled])')];
    if (!all.length) return;
    e.preventDefault();
    const at = all.indexOf(document.activeElement);
    all[(at + (e.key === 'ArrowDown' ? 1 : at < 0 ? 0 : -1) + all.length) % all.length].focus();
  };
  const list = typeof items === 'function' ? items() : items;
  return html`<div class=${cx('backdrop', !phone && 'clear')}
    onPointerDown=${e => { if (e.target === e.currentTarget) { e.preventDefault(); onClose(); } }}
    onClick=${e => e.stopPropagation()} onContextMenu=${e => e.preventDefault()}>
    <div ref=${ref} class=${phone ? 'modal sheet' : 'popover'} role=${children ? 'dialog' : 'menu'} aria-label=${title}
      tabindex="-1" style=${!phone && width ? `width:${width}px` : ''} onKeyDown=${onKey}>
      ${phone && html`<${Grabber} sheet=${ref} onClose=${onClose} />`}
      ${phone && title && html`<div class="sheet-title">${title}</div>`}
      ${children || html`<div class="menu-list">${list.filter(Boolean).map((it, i) => html`<${MenuItem} key=${i} it=${it} onClose=${onClose} />`)}</div>`}
    </div>
  </div>`;
}

function MenuItem({ it, onClose }) {
  if (it.divider) return html`<div class="menu-divider" />`;
  if (it.heading) return html`<div class="menu-heading">${it.heading}</div>`;
  return html`<button type="button" class=${cx('menu-item', it.danger && 'danger')} disabled=${it.disabled}
    role=${it.checked === undefined ? 'menuitem' : 'menuitemradio'} aria-checked=${it.checked === undefined ? undefined : String(!!it.checked)}
    onClick=${() => { onClose(); if (it.onClick) it.onClick(); }}>
    ${it.icon && html`<${Icon} name=${it.icon} size=${17} />`}
    <span class="menu-text"><span>${it.label}</span>${it.note && html`<small>${it.note}</small>`}</span>
    ${it.checked && html`<${Icon} name="check" size=${16} class="menu-check" />`}
  </button>`;
}

// ---- toasts ----

let endToast = null;
/** One line at the bottom; the next one replaces it. Answers what closes it. */
export function toast(text, { action, ms } = {}) {
  if (endToast) endToast();
  const end = openLayer(close => html`<div class="toast" role="status">
    <span>${text}</span>
    ${action && html`<button type="button" onClick=${() => { close(); action.onClick(); }}>${action.label}</button>`}
  </div>`);
  const timer = setTimeout(end, ms || (action ? 6000 : 3200));
  const close = () => { clearTimeout(timer); end(); };
  endToast = close;
  return close;
}
