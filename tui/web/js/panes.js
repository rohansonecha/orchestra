// panes.js — The chats on screen, up to four on a laptop: the panes, the lines
// between them, and dragging a chat from the sidebar or a pane by its header.
// Where things go is worked out in panetree.js.
import { html, useState, useEffect, useLayoutEffect, useRef } from '../vendor/preact-htm.js';
import { applyView, focusPane, navigate, parseRoute, previousRoute, store, useRoute, useStore } from './store.js';
import { chatHref } from './actions.js';
import { ChatView } from './chat.js';
import { closePane, dropAt, evenOut, layout, linesOf, moveLine, paneById, panesOf } from './panetree.js';
import { Spinner, cx, isTouch, local, useMedia, usePhone } from './ui.js';
import { View } from './views.js';

const enc = encodeURIComponent;

// ---- the panel beside a single chat, or over the chat of a pane ----

const MIN_CHAT = 360, MIN_PANEL = 320, SHARE = 'panel-share';
const clamp = (x, a, b) => Math.max(a, Math.min(b, x));

/** The line between chat and panel: drag, arrow keys, double click for half. */
function Divider({ pane, share, setShare }) {
  const drag = useRef(null);
  const limit = (px, width) => clamp(px, MIN_PANEL, Math.max(MIN_PANEL, width - MIN_CHAT)) / width;
  const paint = s => pane.current.style.setProperty('--share', String(s));
  const commit = s => { paint(s); setShare(s); local.set(SHARE, s); };
  const move = e => {
    if (!drag.current) return;
    const r = pane.current.getBoundingClientRect();
    drag.current.share = limit(r.right - (e.clientX + drag.current.off), r.width);
    paint(drag.current.share);
  };
  const end = () => {
    if (!drag.current) return;
    pane.current.classList.remove('dragging');
    const { share: s } = drag.current;
    drag.current = null;
    commit(s);
  };
  const onKey = e => {
    const { width } = pane.current.getBoundingClientRect();
    const by = { ArrowLeft: 32, ArrowRight: -32 }[e.key];
    if (by) commit(limit(share * width + by, width));
    else if (e.key === 'Home') commit(limit(width, width));
    else if (e.key === 'End') commit(limit(0, width));
    else return;
    e.preventDefault();
  };
  return html`<div class="divider" role="separator" aria-orientation="vertical" aria-label="Width of the panel" tabindex="0"
    aria-valuemin="0" aria-valuemax="100" aria-valuenow=${Math.round(share * 100)}
    onPointerDown=${e => {
      if (e.button) return;
      e.preventDefault();
      e.currentTarget.setPointerCapture(e.pointerId);
      // The frame would take the pointer for itself: css turns it off meanwhile.
      pane.current.classList.add('dragging');
      // Where on the line it was taken, so that it does not jump.
      const line = e.currentTarget.getBoundingClientRect();
      drag.current = { off: line.left + line.width / 2 - e.clientX, share };
    }}
    onPointerMove=${move} onPointerUp=${end} onPointerCancel=${end} onLostPointerCapture=${end}
    onDblClick=${() => commit(0.5)} onKeyDown=${onKey}><i /></div>`;
}

/** What the address `hash` of a document or an artifact shows. */
function panelOf(hash) {
  const { name, args: [a, b] } = parseRoute(hash);
  return name === 'artifact' ? { file: 'artifacts.js', name: 'ArtifactPanel', id: a, key: 'artifact' }
    : { file: 'docs.js', name: 'DocView', task: a, doc: b || 'plan', key: 'doc' };
}

// The last artifact of each chat, for the button that shows it again.
const lastArtifact = new Map();

/** Write in the pane in focus at once; a phone's keyboard would jump up. */
function focusBox() {
  const box = !isTouch() && document.querySelector('.pane.focused .stage-chat:not([inert]) .dock textarea');
  if (box) box.focus({ preventScroll: true });
}

function Pane({ pane: { id, chat, panel: hash }, focused, many, before }) {
  const el = useRef(null);
  const pressed = useRef(false); // the focus came by a press: it stays where that put it
  const wide = useMedia('(min-width: 900px)');
  const split = !many && !usePhone() && wide;
  const [share, setShare] = useState(() => clamp(Number(local.get(SHARE, 0.5)) || 0.5, 0.2, 0.8));
  const panel = hash && panelOf(hash);
  if (panel && panel.key === 'artifact') lastArtifact.set(chat, panel.id);
  // Back when the panel was opened from what is under it, so that Back does
  // not open it again afterwards. Not with several panes: other chats can have
  // been visited since.
  const close = () => {
    if (!many && previousRoute() === chatHref(chat)) history.back();
    else navigate(chatHref(chat), { replace: true });
  };
  const onPanel = artifacts => {
    if (panel && panel.key === 'artifact') { close(); return; }
    const last = lastArtifact.get(chat);
    const a = artifacts.find(x => x.id === last) || [...artifacts].sort((x, y) => y.updated_at - x.updated_at)[0];
    if (a) navigate(`#/artifact/${enc(a.id)}`);
  };
  useLayoutEffect(() => { el.current.style.setProperty('--share', String(share)); }, []);
  // Opened or focused from the sidebar: write at once.
  useEffect(() => {
    const byPress = pressed.current;
    pressed.current = false;
    if (focused && many && !byPress && !el.current.contains(document.activeElement)) focusBox();
  }, [focused]);
  const closeSelf = () => {
    applyView(closePane(store.get().view, id));
    setTimeout(focusBox); // once it is drawn: the button that had the focus is gone
  };
  const take = e => {
    if (focused || !many) return;
    // Its own Close takes no focus first.
    if (e.target.closest('.pane-close')) return;
    pressed.current = e.type === 'pointerdown';
    focusPane(id);
  };
  const covered = !!panel && !split;
  return html`<section class=${cx('pane', focused && 'focused', panel && (split ? 'split' : 'covered'))} data-pane=${id} data-chat=${chat} ref=${el}
    onPointerDownCapture=${take} onFocusIn=${take}>
    <div class="stage-chat" inert=${covered}><${ChatView} key="chat" id=${chat} before=${before} autofocus=${focused}
      panelOpen=${!!panel && panel.key === 'artifact'} docOpen=${panel && panel.key === 'doc' ? panel.doc : null} onPanel=${onPanel}
      onClose=${many ? closeSelf : null} /></div>
    ${panel && split && html`<${Divider} pane=${el} share=${share} setShare=${setShare} />`}
    ${panel && html`<aside class="stage-panel" key="panel"><${View} view=${panel} onClose=${close} /></aside>`}
  </section>`;
}

// ---- which view a route shows instead of the chats ----

function pageOf(route) {
  const [a] = route.args;
  switch (route.name) {
    case 'board': return { file: 'board.js', name: 'BoardView', project: a || null, key: 'board' };
    case 'spaces': return { file: 'spaces.js', name: 'SpacesView', key: 'spaces' };
    case 'needs': return { file: 'needs.js', name: 'NeedsView', key: 'needs' };
    case 'settings': return { file: 'settings.js', name: 'SettingsView', key: 'settings' };
    case 'project': return { file: 'project.js', name: 'ProjectView', project: a, key: `project-${a}` };
    default: return { file: 'newtask.js', name: 'NewTaskView', project: route.query.project || null, key: 'new' };
  }
}

/** The page: the chats, or the view of a route without one. */
export function Stage({ before }) {
  const route = useRoute();
  const view = useStore(s => s.view);
  const loaded = useStore(s => !!s.state);
  const inChat = ['chat', 'artifact', 'doc'].includes(route.name);
  const focused = view && paneById(view, view.focus);
  if (inChat && focused && (route.name === 'chat' || focused.panel === route.hash)) return html`<${Panes} key="panes" view=${view} before=${before} />`;
  // A document whose task has no chat, or an artifact that ended, by its link.
  const page = !inChat ? pageOf(route) : loaded && panelOf(route.hash);
  return html`<main class=${cx('stage', before && 'has-menu')} key="page">
    ${before && html`<div class="menu-slot">${before}</div>`}
    ${page ? html`<div class="view" key=${page.key}><${View} view=${page} onClose=${page.key === 'artifact' ? () => navigate('#/') : undefined} /></div>`
      : html`<div class="wait"><${Spinner} size=${20} /></div>`}</main>`;
}

// ---- the panes ----

const MOVE_MS = 230; // as in shell.css
const put = (el, r) => { for (const [k, v] of [['left', r.x], ['top', r.y], ['width', r.w], ['height', r.h]]) el.style[k] = `${v}px`; };

function Panes({ view, before }) {
  const phone = usePhone();
  const stage = useRef(null);
  const drop = useRef(null);
  const live = useRef(null); // the tree while a line is dragged
  const all = panesOf(view.tree);
  const shown = phone ? all.filter(p => p.id === view.focus) : all;
  const many = shown.length > 1;

  const paint = tree => {
    const el = stage.current;
    const { panes, lines } = many ? layout(tree, el.clientWidth, el.clientHeight) : { panes: new Map(), lines: new Map() };
    for (const pane of el.querySelectorAll(':scope > .pane')) {
      const r = panes.get(pane.dataset.pane);
      if (r) put(pane, r);
      else for (const k of ['left', 'top', 'width', 'height']) pane.style[k] = ''; // alone: css fills the stage
    }
    for (const line of el.querySelectorAll(':scope > .pane-line')) {
      const r = lines.get(line.dataset.line);
      if (!r) continue;
      put(line, r);
      line.setAttribute('aria-valuenow', r.at);
    }
  };
  const letGo = useRef(null); // ends the drag of a line without applying it
  // The layout changed under a line that is held, or the page is left.
  useLayoutEffect(() => () => { if (letGo.current) letGo.current(); }, [view.tree, many]);
  const draw = useRef(null);
  draw.current = () => paint(live.current || view.tree);

  // A new layout glides into place; a line that is dragged follows the pointer.
  const drawn = useRef(null);
  useLayoutEffect(() => {
    const el = stage.current, was = drawn.current;
    drawn.current = view.tree;
    if (!was || was === view.tree) { draw.current(); return undefined; }
    const known = new Set(panesOf(was).map(p => p.id));
    for (const pane of el.querySelectorAll(':scope > .pane')) if (!known.has(pane.dataset.pane)) pane.dataset.fresh = '';
    el.dataset.moving = '';
    draw.current();
    const t = setTimeout(() => {
      delete el.dataset.moving;
      for (const pane of el.querySelectorAll('[data-fresh]')) delete pane.dataset.fresh;
    }, MOVE_MS);
    return () => clearTimeout(t);
  }, [view.tree, many]);
  useLayoutEffect(() => {
    const seen = new ResizeObserver(() => draw.current());
    seen.observe(stage.current);
    return () => seen.disconnect();
  }, []);
  useEffect(() => (phone ? undefined : dragging(stage.current, drop.current)), [phone]);
  // A press in a frame reaches no pane: the frame has the focus then.
  useEffect(() => {
    const onBlur = () => setTimeout(() => {
      const pane = document.activeElement && document.activeElement.tagName === 'IFRAME' && document.activeElement.closest('.pane');
      if (pane && pane.dataset.pane !== store.get().view.focus) focusPane(pane.dataset.pane);
    });
    addEventListener('blur', onBlur);
    return () => removeEventListener('blur', onBlur);
  }, []);

  const size = () => [stage.current.clientWidth, stage.current.clientHeight];
  const line = {
    onDown: e => {
      if (e.button) return;
      e.preventDefault();
      const el = e.currentTarget, area = stage.current, key = el.dataset.line, row = el.dataset.dir === 'row';
      const from = row ? e.clientX : e.clientY, [w, h] = size(), { tree } = view;
      let by = 0, frame = 0;
      const show = () => { frame = 0; live.current = moveLine(tree, key, by, w, h); paint(live.current); };
      const move = ev => { by = (row ? ev.clientX : ev.clientY) - from; frame = frame || requestAnimationFrame(show); };
      const stop = () => {
        for (const [name, f] of Object.entries(on)) el.removeEventListener(name, f);
        cancelAnimationFrame(frame);
        el.classList.remove('on');
        delete area.dataset.dragging;
        live.current = null;
        letGo.current = null;
      };
      const end = () => {
        stop();
        const now = store.get().view;
        if (by && now.tree === tree) applyView({ ...now, tree: moveLine(tree, key, by, w, h) });
      };
      const on = { pointermove: move, pointerup: end, pointercancel: end, lostpointercapture: end };
      el.setPointerCapture(e.pointerId);
      for (const [name, f] of Object.entries(on)) el.addEventListener(name, f);
      el.classList.add('on');
      delete area.dataset.moving;
      area.dataset.dragging = el.dataset.dir;
      letGo.current = stop;
    },
    onEven: e => applyView({ ...view, tree: evenOut(view.tree, e.currentTarget.dataset.line) }),
    onKey: e => {
      const { line: key, dir } = e.currentTarget.dataset;
      const by = (dir === 'row' ? { ArrowLeft: -32, ArrowRight: 32 } : { ArrowUp: -32, ArrowDown: 32 })[e.key];
      if (!by) return;
      e.preventDefault();
      applyView({ ...view, tree: moveLine(view.tree, key, by, ...size()) });
    },
  };

  // By id, not by place: an element that moves in the page loads its frames again.
  const steady = [...shown].sort((a, b) => Number(a.id.slice(1)) - Number(b.id.slice(1)));
  return html`<main class=${cx('stage', many && 'many')} ref=${stage}>
    ${steady.map(p => html`<${Pane} key=${p.id} pane=${p} focused=${p.id === view.focus} many=${many} before=${p === shown[0] && before} />`)}
    ${many && linesOf(view.tree).map(l => html`<div key=${`line ${l.key} ${l.dir}`} class="pane-line" data-line=${l.key} data-dir=${l.dir} role="separator" tabindex="0"
      aria-label="Size of the chats" aria-orientation=${l.dir === 'row' ? 'vertical' : 'horizontal'} aria-valuemin="0" aria-valuemax="100"
      onPointerDown=${line.onDown} onDblClick=${line.onEven} onKeyDown=${line.onKey} />`)}
    <div key="drop" class="pane-drop" ref=${drop}><i /></div>
  </main>`;
}

// ---- dragging a chat ----

const FAR = 5; // px before a press is a drag

/** A chat can be dragged by anything with `data-chat` in the sidebar or a
 *  header's tabs, and with several panes by a pane's header. */
function handleOf(target, stage) {
  const row = target.closest('a[data-chat]');
  if (row) return row;
  const pane = target.closest('.pane');
  if (!pane || !stage.classList.contains('many') || !target.closest('.chat-head, .pn-head, .art-head')) return null;
  const control = target.closest('button, a, input');
  return !control || control.matches('.title-btn') ? pane : null;
}

/** Listens for drags onto `stage`; `drop` is the outline of where one lands. */
function dragging(stage, drop) {
  let drag = null;
  const show = () => {
    drag.frame = 0;
    const { x, y, ghost, chat } = drag, box = stage.getBoundingClientRect();
    const left = x + 14 + ghost.offsetWidth > innerWidth - 8 ? x - 14 - ghost.offsetWidth : x + 14;
    ghost.style.transform = `translate(${left}px, ${Math.min(y + 12, innerHeight - ghost.offsetHeight - 8)}px)`;
    const to = dropAt(store.get().view, chat, x - box.left, y - box.top, stage.clientWidth, stage.clientHeight);
    drop.classList.toggle('jump', !drag.to); // it glides between places, not from its last one
    drag.to = to;
    if (to) put(drop, to.rect);
    drop.classList.toggle('on', !!to);
  };
  const start = () => {
    const { el, pointer } = drag;
    const title = el.matches('.pane') ? el.querySelector('.chat-head h1') : el.querySelector('.row-title, .want-title') || el;
    const dot = el.querySelector('.dot');
    drag.ghost = Object.assign(document.createElement('div'), { className: 'pane-ghost' });
    if (dot) drag.ghost.append(dot.cloneNode());
    drag.ghost.append(Object.assign(document.createElement('span'), { className: 'ellipsis', textContent: title.textContent }));
    document.body.append(drag.ghost);
    try { el.setPointerCapture(pointer); } catch (e) { /* it was let go already */ }
    el.classList.add('lifted');
    document.documentElement.classList.add('dragging-chat');
    getSelection().removeAllRanges();
  };
  const end = done => {
    if (!drag) return;
    const d = drag;
    if (d.ghost) {
      cancelAnimationFrame(d.frame);
      if (done) show();
      d.ghost.remove();
      d.el.classList.remove('lifted');
      drop.classList.remove('on');
      document.documentElement.classList.remove('dragging-chat');
      // The press ends as a click on what was dragged: now, or after Escape when the button is let go.
      const eat = e => { e.preventDefault(); e.stopPropagation(); };
      const stop = () => removeEventListener('click', eat, { capture: true });
      addEventListener('click', eat, { capture: true, once: true });
      if (done) setTimeout(stop);
      else {
        addEventListener('pointerup', () => setTimeout(stop), { once: true });
        addEventListener('pointerdown', stop, { capture: true, once: true });
      }
    }
    drag = null;
    if (done && d.to) applyView(d.to.view, { visit: true });
  };
  const on = {
    pointerdown: e => {
      if (e.button || e.ctrlKey || !e.isPrimary || e.pointerType === 'touch' || drag) return;
      const el = handleOf(e.target, stage);
      if (el) drag = { el, chat: el.dataset.chat, pointer: e.pointerId, from: [e.clientX, e.clientY], to: null, frame: 0 };
    },
    pointermove: e => {
      if (!drag || e.pointerId !== drag.pointer) return;
      if (!e.buttons) { end(false); return; } // it was let go where the page did not see it
      drag.x = e.clientX;
      drag.y = e.clientY;
      if (!drag.ghost) {
        if (Math.hypot(e.clientX - drag.from[0], e.clientY - drag.from[1]) < FAR) return;
        start();
      }
      drag.frame = drag.frame || requestAnimationFrame(show);
    },
    pointerup: () => end(true),
    pointercancel: () => end(false),
    blur: () => end(false),
    keydown: e => { if (e.key === 'Escape' && drag && drag.ghost) { e.preventDefault(); e.stopPropagation(); end(false); } },
  };
  for (const [name, f] of Object.entries(on)) addEventListener(name, f, name === 'keydown');
  return () => {
    end(false);
    for (const [name, f] of Object.entries(on)) removeEventListener(name, f, name === 'keydown');
  };
}
