// prefs.js — What this browser remembers: the theme, and whether it shows
// notifications. main.js imports it first, so the page starts in its colours.
import { needsRohan, store } from './store.js';

const THEME = 'orchestra-theme';
const NOTIFY = 'orchestra-notify';
const read = key => { try { return localStorage.getItem(key); } catch (e) { return null; } };
const write = (key, v) => { try { if (v) localStorage.setItem(key, v); else localStorage.removeItem(key); } catch (e) { /* private window */ } };

/// "system", "light" or "dark".
export const theme = () => read(THEME) || 'system';

export function setTheme(name) {
  write(THEME, name === 'system' ? null : name);
  applyTheme();
}

function applyTheme() {
  const name = theme();
  if (name === 'system') document.documentElement.removeAttribute('data-theme');
  else document.documentElement.setAttribute('data-theme', name);
  // The bar around the page (Safari, Android) follows too.
  for (const m of document.querySelectorAll('meta[name="theme-color"]')) {
    const own = m.dataset.media || (m.dataset.media = m.media || 'all');
    const isDark = /dark/.test(own);
    m.media = name === 'system' ? own : (name === 'dark') === isDark ? 'all' : 'not all';
  }
}

// ---- notifications ----

/// "ios": pages cannot notify there without a push service; "none": this
/// browser has none; else the browser's permission.
export function notifyState() {
  const ios = /iP(hone|ad|od)/.test(navigator.userAgent) || (navigator.platform === 'MacIntel' && navigator.maxTouchPoints > 1);
  if (ios) return 'ios';
  if (!('Notification' in window) || !window.isSecureContext) return 'none';
  return Notification.permission;
}

export const notifyOn = () => read(NOTIFY) === '1' && notifyState() === 'granted';

/// Turn notifications on or off; answers whether they are on now.
export async function setNotify(on) {
  if (on && notifyState() === 'default') await Notification.requestPermission();
  write(NOTIFY, on && notifyState() === 'granted' ? '1' : null);
  return notifyOn();
}

let known = null;
function watch() {
  const { state } = store.get();
  if (!state) return;
  const now = new Map(needsRohan(state).map(n => [`${n.id} ${n.why}`, n]));
  // What already waited when the page was opened is not news.
  const fresh = known ? [...now].filter(([k]) => !known.has(k)) : [];
  known = new Set(now.keys());
  if (!fresh.length || !notifyOn() || document.visibilityState === 'visible') return;
  for (const [key, n] of fresh) {
    try {
      const note = new Notification(n.title, { body: n.why, tag: key, icon: 'icons/icon-192.png' });
      note.onclick = () => { window.focus(); location.hash = n.href; note.close(); };
    } catch (e) { return; } // Android wants a service worker
  }
}

applyTheme();
store.subscribe(watch);
