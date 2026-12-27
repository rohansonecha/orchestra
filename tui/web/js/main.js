// main.js — The page: sidebar, the view of the route, and the panel beside
// the chat (an artifact or a document).
import { html, render, useState, useEffect, useLayoutEffect, useRef } from '../vendor/preact-htm.js';
import { artifactById, chatById, followChat, navigate, needsRohan, previousRoute, start, taskById, useRoute, useStore } from './store.js';
import { chatHref } from './actions.js';
import { ChatView, chatTitle } from './chat.js';
import { startPush } from './push.js';
import { Search, Sidebar, keyName } from './sidebar.js';
import { Button, EmptyState, IconButton, Spinner, cx, closeMenus, dialogOpen, layerOpen, local, useMedia, usePhone } from './ui.js';

const enc = encodeURIComponent;

// ---- views, loaded when first shown ----

const modules = new Map();
function useModule(file) {
  const [, redraw] = useState(0);
  let m = modules.get(file);
  if (!m) {
    m = { value: null, error: null };
    modules.set(file, m);
    m.wait = import(`./${file}`).then(v => { m.value = v; }, e => { m.error = e; });
  }
  const loaded = !!(m.value || m.error);
  useEffect(() => {
    let on = true;
    // `loaded` is what was drawn: the file can arrive between that and here.
    if (!loaded) m.wait.then(() => { if (on) redraw(n => n + 1); });
    return () => { on = false; };
  }, [file]);
  return m;
}

// ---- the panel beside the chat ----

const MIN_CHAT = 360, MIN_PANEL = 320, SHARE = 'panel-share';
const clamp = (x, a, b) => Math.max(a, Math.min(b, x));

/** The line between chat and panel: drag, arrow keys, double click for half. */
function Divider({ stage, share, setShare }) {
  const drag = useRef(null);
  const limit = (px, width) => clamp(px, MIN_PANEL, Math.max(MIN_PANEL, width - MIN_CHAT)) / width;
  const paint = s => stage.current.style.setProperty('--share', String(s));
  const commit = s => { paint(s); setShare(s); local.set(SHARE, s); };
  const move = e => {
    if (!drag.current) return;
    const r = stage.current.getBoundingClientRect();
    drag.current.share = limit(r.right - (e.clientX + drag.current.off), r.width);
    paint(drag.current.share);
  };
  const end = () => {
    if (!drag.current) return;
    stage.current.classList.remove('dragging');
    const { share: s } = drag.current;
    drag.current = null;
    commit(s);
  };
  const onKey = e => {
    const { width } = stage.current.getBoundingClientRect();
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
      stage.current.classList.add('dragging');
      // Where on the line it was taken, so that it does not jump.
      const line = e.currentTarget.getBoundingClientRect();
      drag.current = { off: line.left + line.width / 2 - e.clientX, share };
    }}
    onPointerMove=${move} onPointerUp=${end} onPointerCancel=${end} onLostPointerCapture=${end}
    onDblClick=${() => commit(0.5)} onKeyDown=${onKey}><i /></div>`;
}

// ---- which chat and panel a route shows ----

/** {chat, panel, view}: `panel` stands beside the chat, `view` instead of it. */
function plan(route, state, openChat) {
  const [a, b] = route.args;
  switch (route.name) {
    case 'chat': return { chat: a };
    case 'artifact': {
      const art = artifactById(state, a);
      return { chat: openChat || (art && art.chat_id), panel: { file: 'artifacts.js', name: 'ArtifactPanel', id: a, key: 'artifact' } };
    }
    case 'doc': {
      const task = taskById(state, a);
      const chat = task && (task.chats.includes(openChat) ? openChat : task.chats[0]);
      const props = { file: 'docs.js', name: 'DocView', task: a, doc: b || 'plan', key: 'doc' };
      return chat ? { chat, panel: props } : { view: props };
    }
    case 'board': return { view: { file: 'board.js', name: 'BoardView', project: a || null, key: 'board' } };
    case 'spaces': return { view: { file: 'spaces.js', name: 'SpacesView', key: 'spaces' } };
    case 'needs': return { view: { file: 'needs.js', name: 'NeedsView', key: 'needs' } };
    case 'settings': return { view: { file: 'settings.js', name: 'SettingsView', key: 'settings' } };
    case 'project': return { view: { file: 'project.js', name: 'ProjectView', project: a, key: `project-${a}` } };
    default: return { view: { file: 'newtask.js', name: 'NewTaskView', project: route.query.project || null, key: 'new' } };
  }
}

function Stage({ before }) {
  const route = useRoute();
  const state = useStore(s => s.state);
  const openChat = useStore(s => s.openChat);
  const stage = useRef(null);
  const wide = useMedia('(min-width: 900px)');
  const split = !usePhone() && wide;
  const [share, setShare] = useState(() => clamp(Number(local.get(SHARE, 0.5)) || 0.5, 0.2, 0.8));
  const { chat, panel, view } = plan(route, state, openChat);
  useEffect(() => { if (chat) followChat(chat); }, [chat]);
  // The last artifact of each chat, for the button that shows it again.
  const lastArtifact = useRef(new Map());
  if (chat && panel && panel.key === 'artifact') lastArtifact.current.set(chat, panel.id);

  // Back when the panel was opened from what is under it, so that Back does
  // not open it again afterwards.
  const close = () => {
    const under = previousRoute();
    if (under && under === chatHref(chat)) history.back();
    else navigate(chat ? chatHref(chat) : '#/', { replace: true });
  };
  const onPanel = artifacts => {
    if (panel && panel.key === 'artifact') { close(); return; }
    const last = lastArtifact.current.get(chat);
    const a = artifacts.find(x => x.id === last) || [...artifacts].sort((x, y) => y.updated_at - x.updated_at)[0];
    if (a) navigate(`#/artifact/${enc(a.id)}`);
  };
  useLayoutEffect(() => { stage.current.style.setProperty('--share', String(share)); }, []);

  if (view) {
    return html`<main class=${cx('stage', before && 'has-menu')} ref=${stage}>
      ${before && html`<div class="menu-slot">${before}</div>`}
      <div class="view" key=${view.key}><${View} view=${view} /></div></main>`;
  }
  const covered = !!panel && !split;
  return html`<main class=${cx('stage', panel && (split ? 'split' : 'covered'))} ref=${stage}>
    <div class="stage-chat" inert=${covered}>${chat ? html`<${ChatView} key="chat" id=${chat} before=${before} panelOpen=${!!panel && panel.key === 'artifact'} docOpen=${panel && panel.key === 'doc' ? panel.doc : null} onPanel=${onPanel} />`
      : html`<div class="wait"><${Spinner} size=${20} /></div>`}</div>
    ${panel && split && html`<${Divider} stage=${stage} share=${share} setShare=${setShare} />`}
    ${panel && html`<aside class="stage-panel" key="panel"><${View} view=${panel} onClose=${close} /></aside>`}
  </main>`;
}

/** `name` is the export; a project's own name goes in under the same word. */
function View({ view, onClose }) {
  const { file, name, key, ...props } = view;
  void key;
  const m = useModule(file);
  if (file === 'project.js') { props.name = props.project; delete props.project; }
  if (onClose) props.onClose = onClose;
  if (m.value && m.value[name]) return html`<${m.value[name]} ...${props} />`;
  if (m.error) return html`<${EmptyState} icon="warning" title="This page did not load" text="The connection was lost, or orchestra has a new version. Your drafts are kept."
    action=${html`<${Button} kind="primary" onClick=${() => location.reload()}>Reload<//>`} />`;
  return html`<div class="wait"><${Spinner} size=${20} /></div>`;
}

// ---- the drawer of a phone ----

/** Pulls the drawer with the finger: to the right from anywhere that does not
 *  scroll sideways itself, to the left to close. */
function useDrawer(ref, on, open, setOpen) {
  const live = useRef(open);
  live.current = open;
  useEffect(() => {
    if (!on) return undefined;
    const root = ref.current;
    const drawer = root.querySelector('.drawer'), scrim = root.querySelector('.drawer-scrim');
    let from = null;
    const width = () => drawer.offsetWidth;
    const show = x => { drawer.style.transform = `translateX(${x - width()}px)`; scrim.style.opacity = String(x / width()); };
    const clear = () => { root.classList.remove('pulling'); drawer.style.transform = ''; scrim.style.opacity = ''; };
    const down = e => {
      from = null;
      if (e.touches.length !== 1 || layerOpen()) return;
      // Where a finger sideways means something else.
      if (!live.current && (!e.target.closest('.stage') || e.target.closest('pre, .md-table, input, textarea, .chips, .tabs, .head-tabs, .bd-cols, .no-drawer')
        || root.querySelector('.stage.covered') || !e.target.closest('.chat, .menu-slot'))) return;
      const t = e.touches[0];
      from = { x: t.clientX, y: t.clientY, at: Date.now(), going: false, start: live.current ? width() : 0 };
    };
    const move = e => {
      if (!from) return;
      const t = e.touches[0], dx = t.clientX - from.x, dy = t.clientY - from.y;
      if (!from.going) {
        if (Math.abs(dy) > 10 && Math.abs(dy) > Math.abs(dx)) { from = null; return; }
        if (Math.abs(dx) < 12 || Math.abs(dx) < Math.abs(dy) * 1.5) return;
        if ((dx > 0) === live.current) { from = null; return; }
        from.going = true;
        from.x = t.clientX;
        root.classList.add('pulling');
      }
      from.pos = clamp(from.start + t.clientX - from.x, 0, width());
      show(from.pos);
    };
    const up = () => {
      if (from && from.going) {
        const pos = from.pos === undefined ? from.start : from.pos;
        const fast = Date.now() - from.at < 280;
        clear();
        setOpen(live.current ? pos > width() * (fast ? 0.9 : 0.6) : pos > width() * (fast ? 0.1 : 0.4));
      }
      from = null;
    };
    root.addEventListener('touchstart', down, { passive: true });
    root.addEventListener('touchmove', move, { passive: true });
    root.addEventListener('touchend', up);
    root.addEventListener('touchcancel', up);
    return () => {
      root.removeEventListener('touchstart', down);
      root.removeEventListener('touchmove', move);
      root.removeEventListener('touchend', up);
      root.removeEventListener('touchcancel', up);
    };
  }, [on]);
}

// ---- the page ----

const PAGE = { board: 'Board', needs: 'Needs you', spaces: 'Spaces', settings: 'Settings', new: 'New task', home: 'New task' };
function useTitle() {
  const title = useStore(s => {
    const n = needsRohan(s.state).length;
    const [a] = s.route.args;
    const chat = s.route.name === 'chat' && chatById(s.state, a);
    const art = s.route.name === 'artifact' && artifactById(s.state, a);
    const space = s.route.name === 'space' && s.state && s.state.spaces.find(x => x.id === a);
    const name = space ? space.name : chat ? chatTitle(chat, taskById(s.state, chat.task_id)) : art ? art.title : s.route.name === 'project' ? a : PAGE[s.route.name];
    return `${n ? `(${n}) ` : ''}${name ? `${name} · ` : ''}Orchestra`;
  });
  useEffect(() => { document.title = title; }, [title]);
}

function App() {
  const phone = usePhone();
  const route = useRoute();
  const [shown, setShown] = useState(() => local.get('sidebar', true));
  // Beside a panel on a small laptop the sidebar gives way to the chat.
  const tight = useMedia('(min-width: 900px) and (max-width: 1179px)') && (route.name === 'artifact' || route.name === 'doc');
  // The last space stays in the page while another page is open, so that the app
  // keeps its place. Its key keeps it where it is when the Stage comes and
  // goes: a frame that is moved loads again.
  const inSpace = route.name === 'space';
  const lastSpace = useRef(null);
  if (inSpace) lastSpace.current = route.args[0];
  const forgotten = useStore(s => !!s.state && !s.state.spaces.some(x => x.id === lastSpace.current));
  if (forgotten && !inSpace) lastSpace.current = null;
  const [insist, setInsist] = useState(false);
  useEffect(() => { if (!tight) setInsist(false); }, [tight]);
  const visible = tight ? insist : shown;
  const [drawer, setDrawer] = useState(false);
  const [search, setSearch] = useState(false);
  const root = useRef(null);
  useTitle();
  const toggle = () => {
    if (phone) setDrawer(o => !o);
    else if (tight) setInsist(o => !o);
    else setShown(on => { local.set('sidebar', !on); return !on; });
  };
  useEffect(() => {
    const onKey = e => {
      if (!(e.metaKey || e.ctrlKey) || e.altKey || e.shiftKey) return;
      const key = e.key.toLowerCase();
      if (key !== 'k' && key !== 'b') return;
      e.preventDefault();
      if (key === 'b') toggle();
      else if (search || !dialogOpen()) { closeMenus(); setSearch(o => !o); }
    };
    addEventListener('keydown', onKey);
    return () => removeEventListener('keydown', onKey);
  }, [search, phone, tight]);
  useEffect(() => { setDrawer(false); }, [route, phone]);
  useDrawer(root, phone, drawer, setDrawer);
  // The drawer covers the page: Escape closes it.
  useEffect(() => {
    if (!drawer) return undefined;
    if (document.activeElement) document.activeElement.blur(); // the keyboard
    const esc = e => { if (e.key === 'Escape' && !layerOpen()) setDrawer(false); };
    addEventListener('keydown', esc);
    return () => removeEventListener('keydown', esc);
  }, [drawer]);

  const openSearch = () => { setDrawer(false); setSearch(true); };
  // A link to the page that is open changes no address: visit it again here.
  const onDrawerClick = e => {
    const a = e.target.closest('a[href]');
    if (!a) return;
    if (a.getAttribute('href') === location.hash) navigate(location.hash);
    setDrawer(false);
  };
  const side = html`<${Sidebar} phone=${phone} onClose=${toggle} onSearch=${openSearch} />`;
  const before = (phone || !visible) && html`<${MenuButton} phone=${phone} onClick=${toggle} />`;
  return html`<div class=${cx('app', phone && 'phone', !phone && !visible && 'no-side', drawer && 'drawer-open')} ref=${root}>
    ${phone ? html`<div class="drawer-scrim" onClick=${() => setDrawer(false)} /><div class="drawer" inert=${!drawer} onClick=${onDrawerClick}>${side}</div>`
      : html`<div class="side-box" inert=${!visible}>${side}</div>`}
    ${!inSpace && html`<${Stage} key="stage" before=${before} />`}
    ${lastSpace.current && html`<main key="space" class="stage space-stage" hidden=${!inSpace}>
      <${View} view=${{ file: 'spaces.js', name: 'SpaceView', id: lastSpace.current, shown: inSpace, before: inSpace && before }} /></main>`}
    ${search && html`<${Search} onClose=${() => setSearch(false)} />`}
  </div>`;
}

const OFF_MS = 5000; // less is normal, as when a phone wakes up
/** A line over the page while orchestra does not answer. */
function NoConnection() {
  const connected = useStore(s => s.connected);
  const [off, setOff] = useState(false);
  useEffect(() => {
    let timer = null;
    const wait = () => {
      clearTimeout(timer);
      setOff(false);
      if (!connected && document.visibilityState === 'visible') timer = setTimeout(() => setOff(true), OFF_MS);
    };
    wait();
    document.addEventListener('visibilitychange', wait);
    return () => { clearTimeout(timer); document.removeEventListener('visibilitychange', wait); };
  }, [connected]);
  const hint = location.hostname.endsWith('.ts.net') ? ' Is Tailscale on?' : '';
  return html`<div class=${cx('no-net', off && 'on')} role="status">${off && `No connection to orchestra.${hint}`}</div>`;
}

function MenuButton({ phone, onClick }) {
  const n = useStore(s => needsRohan(s.state).length);
  return html`<span class="menu-btn"><${IconButton} icon=${phone ? 'menu' : 'sidebar'} size=${phone ? 21 : 18}
    label=${phone ? 'Menu' : `Show the sidebar (${keyName('B')})`} onClick=${onClick} />${n > 0 && html`<i class="menu-count">${n}</i>`}</span>`;
}

// ---- the size of the page ----

// iOS does not shrink 100dvh for the keyboard and ignores interactive-widget:
// size the page to the visual viewport and keep the window unscrolled, so the
// composer sits right above the keyboard.
function fitViewport() {
  const vv = window.visualViewport;
  if (!vv) return;
  const root = document.documentElement;
  let last = 0, lastTop = 0;
  const tallestByW = new Map();
  const fit = () => {
    if (vv.scale > 1.01) return; // zoomed in with two fingers
    const h = Math.round(vv.height);
    if (h !== last) { last = h; root.style.setProperty('--app-h', `${h}px`); }
    // Safari can pan the visual viewport without moving window.scrollY.
    const top = Math.round(vv.offsetTop);
    if (top !== lastTop) { lastTop = top; root.style.setProperty('--app-top', `${top}px`); }
    // Keyboard open = well below the tallest height seen at this width. Do not
    // rely on clientHeight alone: some iOS versions shrink it with the keyboard.
    const w = Math.round(vv.width);
    const t = Math.max(tallestByW.get(w) || 0, h, root.clientHeight);
    tallestByW.set(w, t);
    root.classList.toggle('kb', h < t - 100);
    if (window.scrollY !== 0 || window.scrollX !== 0) window.scrollTo(0, 0);
  };
  vv.addEventListener('resize', fit);
  vv.addEventListener('scroll', fit);
  addEventListener('focusin', () => setTimeout(fit, 50));
  fit();
}

// iOS starts a Home Screen app it threw out of memory at its first page: go
// back to where it was, when that was not long ago.
const LAST = 'last-route', AWAY_MS = 6 * 3600 * 1000;
function restoreRoute() {
  const last = local.get(LAST);
  if (!location.hash && last && Date.now() - last.at < AWAY_MS && matchMedia('(display-mode: standalone)').matches) navigate(last.hash, { replace: true });
  const note = () => local.set(LAST, { hash: location.hash || '#/', at: Date.now() });
  addEventListener('hashchange', note);
  addEventListener('pagehide', note);
  document.addEventListener('visibilitychange', note);
}

fitViewport();
restoreRoute();
start();
startPush();
render(html`<${NoConnection} /><${App} />`, document.getElementById('app'));
