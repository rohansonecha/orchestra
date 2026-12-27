// push.js — Notifications on this device: the browser's subscription, which
// orchestra sends to (src/push/), and the page's side of sw.js.
import { del, get, path, post, put } from './api.js';
import { navigate, needsRohan, refresh, store } from './store.js';
import { local } from './ui.js';

const DEVICE = 'push'; // local: the id orchestra gave this device
const OPEN = 'orchestra-open'; // as in sw.js
const OPEN_MS = 60000; // later it is not what was just tapped

const agent = navigator.userAgent;
const ios = /iP(hone|ad|od)/.test(agent) || (navigator.platform === 'MacIntel' && navigator.maxTouchPoints > 1);
const standalone = () => navigator.standalone === true || matchMedia('(display-mode: standalone)').matches;

export const isIos = () => ios;
export const deviceId = () => local.get(DEVICE);

/** Whether this browser can get notifications: "ok", "denied" (by the user),
 *  "ios-browser" (only the Home Screen app can), "ios-old", "none". */
export function support() {
  if (ios && !standalone()) return 'ios-browser';
  if (!isSecureContext || !('serviceWorker' in navigator)) return 'none';
  if (!('PushManager' in window) || !('Notification' in window)) return ios ? 'ios-old' : 'none';
  return Notification.permission === 'denied' ? 'denied' : 'ok';
}

let registration = null;
/** sw.js, running. It also has the page for when orchestra is out of reach. */
function register() {
  if (!registration) {
    registration = navigator.serviceWorker.register('sw.js').then(() => navigator.serviceWorker.ready);
    registration.catch(() => { registration = null; }); // the next call tries again
  }
  return registration;
}

function deviceName() {
  if (/iPhone|iPod/.test(agent)) return 'iPhone';
  if (ios) return 'iPad';
  const browser = /Edg\//.test(agent) ? 'Edge' : /Firefox\//.test(agent) ? 'Firefox' : /Chrome\//.test(agent) ? 'Chrome' : 'Safari';
  const system = /Android/.test(agent) ? 'Android' : /Mac/.test(agent) ? 'Mac' : /Windows/.test(agent) ? 'Windows' : 'Linux';
  return `${browser} on ${system}`;
}

const bytes = key => Uint8Array.from(atob(key.replace(/-/g, '+').replace(/_/g, '/')), c => c.charCodeAt(0));

/** This browser's subscription for the server's `key`; a new one when it has
 *  none, one for another key, or with `fresh`. */
async function subscribe(key, fresh = false) {
  const { pushManager } = await register();
  const wanted = bytes(key);
  let sub = await pushManager.getSubscription();
  const has = sub && sub.options.applicationServerKey && new Uint8Array(sub.options.applicationServerKey);
  if (sub && (fresh || !has || String(has) !== String(wanted))) { await sub.unsubscribe(); sub = null; }
  return sub || pushManager.subscribe({ userVisibleOnly: true, applicationServerKey: wanted });
}

const about = sub => ({ name: deviceName(), subscription: sub.toJSON() });

async function unsubscribe() {
  local.set(DEVICE, null);
  const sub = await (await register()).pushManager.getSubscription();
  if (sub) await sub.unsubscribe();
}

/** Turn notifications on; answers whether they are. Call it straight from the
 *  tap: an iPhone asks for the permission only then, so nothing may be awaited
 *  before that. `key`: from `GET push`. */
export async function turnOn(key) {
  if (await Notification.requestPermission() !== 'granted') return false;
  // With an id it was on, and has expired: the browser still has the old one.
  const { id } = await post('push/devices', about(await subscribe(key, !!deviceId())));
  local.set(DEVICE, id);
  return true;
}

export async function turnOff() {
  await del(path('push', 'devices', deviceId()));
  await unsubscribe();
}

/** Push services end subscriptions without telling the browser, and browsers
 *  change them: bring orchestra up to date. */
async function renew() {
  const id = deviceId();
  if (!id) return;
  if (support() !== 'ok' || Notification.permission !== 'granted') { local.set(DEVICE, null); return; }
  const { key, renew: expired } = await get(`push?id=${encodeURIComponent(id)}`);
  const sub = await subscribe(key, expired);
  try {
    await put(path('push', 'devices', id), about(sub));
  } catch (e) {
    if (e.status !== 404) throw e;
    await unsubscribe(); // removed on another device
  }
}

/** Open what a tapped notification is about. */
async function openPending() {
  try {
    const at = new URL(OPEN, document.baseURI).href;
    const found = await caches.match(at, { cacheName: OPEN });
    if (!found) return;
    const { href, at: tapped } = await found.json();
    // Two events can come here at once: only one takes it.
    if (!await (await caches.open(OPEN)).delete(at)) return;
    if (Date.now() - tapped < OPEN_MS && typeof href === 'string' && href.startsWith('#/')) navigate(href);
  } catch (e) { /* no such storage */ }
}

/** Take away the notifications of what was answered, and count the rest on the
 *  app's icon. */
async function tidy() {
  if (!store.get().state) return;
  const waiting = () => needsRohan(store.get().state).filter(n => n.push);
  try {
    const open = waiting();
    if (navigator.setAppBadge) await (open.length ? navigator.setAppBadge(open.length) : navigator.clearAppBadge());
  } catch (e) { /* an iPhone counts only with the permission */ }
  try {
    const shown = await (await register()).getNotifications();
    const open = waiting().flatMap(n => [n.tag, ...n.behind]); // now: the calls above can take seconds
    for (const n of shown) {
      if (n.tag.startsWith('need-') && !(n.tag === 'need-group' ? open.length : open.includes(n.tag))) n.close();
    }
  } catch (e) { /* no service worker */ }
}

/** Called once by main.js, after the page's route is set. */
export function startPush() {
  try { localStorage.removeItem('orchestra.notify'); } catch (e) { /* private window */ } // the switch from before push
  if (!isSecureContext || !('serviceWorker' in navigator)) return;
  register().catch(() => {});
  renew().catch(() => {}); // the next start tries again
  let asking = null;
  const back = () => {
    if (document.visibilityState !== 'visible') return;
    openPending();
    // The state from before the page was hidden does not have what came since.
    asking = asking || refresh()
      .then(() => (store.get().connected ? tidy() : null))
      .finally(() => { asking = null; });
  };
  openPending();
  navigator.serviceWorker.addEventListener('message', e => { if (e.data && e.data.type === 'open') openPending(); });
  addEventListener('focus', back);
  addEventListener('pageshow', back);
  document.addEventListener('visibilitychange', back);
  let last = null;
  store.subscribe(() => {
    const { state } = store.get();
    if (state !== last) { last = state; tidy(); }
  });
}
