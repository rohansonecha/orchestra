// main.js — The page: the sidebar, the drawer of a phone, the title. The
// chats on screen, or the view of the route, are in panes.js.
import { html, render, useState, useEffect, useRef } from '../vendor/preact-htm.js';
import { artifactById, chatById, navigate, needsRohan, setMany, start, taskById, useRoute, useStore } from './store.js';
import { chatTitle } from './chat.js';
import { Stage } from './panes.js';
import { startPush } from './push.js';
import { Search, Sidebar, keyName } from './sidebar.js';
import { IconButton, PHONE, cx, closeMenus, dialogOpen, layerOpen, local, useMedia, usePhone } from './ui.js';
import { View } from './views.js';

const clamp = (x, a, b) => Math.max(a, Math.min(b, x));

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
        || root.querySelector('.pane.covered') || !e.target.closest('.chat, .menu-slot'))) return;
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
  useEffect(() => setMany(!phone), [phone]);
  const [shown, setShown] = useState(() => local.get('sidebar', true));
  const alone = useStore(s => s.openChats.length < 2);
  // Beside a panel on a small laptop the sidebar gives way to the chat.
  const tight = useMedia('(min-width: 900px) and (max-width: 1179px)') && (route.name === 'artifact' || route.name === 'doc') && alone;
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
setMany(!matchMedia(PHONE).matches);
start();
startPush();
render(html`<${NoConnection} /><${App} />`, document.getElementById('app'));
