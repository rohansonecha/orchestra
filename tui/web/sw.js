// sw.js — The part of the app that runs without a page: it shows the
// notifications orchestra sends (src/push/), opens what they are about, and
// has a page for when orchestra cannot be reached. It keeps no other file.
'use strict';

const PREFIX = 'orchestra-shell-';
const SHELL = `${PREFIX}1`;
const FILES = ['offline.html', 'js/offline.js'];
/** Where the page finds what a tap wants opened (js/push.js). iPhones at times
 *  only start the app, without the address. */
const OPEN = 'orchestra-open';
const LIMIT_MS = 8000;
const MAX_OPEN = 50; // as in src/push/mod.rs

const url = path => new URL(path, self.registration.scope).href;

self.addEventListener('install', e => {
  self.skipWaiting();
  e.waitUntil(caches.open(SHELL).then(c => c.addAll(FILES.map(f => new Request(url(f), { cache: 'reload' })))));
});

self.addEventListener('activate', e => e.waitUntil((async () => {
  const old = (await caches.keys()).filter(k => k.startsWith(PREFIX) && k !== SHELL);
  await Promise.all(old.map(k => caches.delete(k)));
  await self.clients.claim();
})()));

// ---- orchestra cannot be reached ----

self.addEventListener('fetch', e => {
  const { request } = e;
  if (request.method !== 'GET') return;
  const at = request.url.split(/[?#]/)[0];
  if (request.mode === 'navigate' && at === url('./')) e.respondWith(networkFirst(request, url('offline.html')));
  else if (FILES.some(f => at === url(f))) e.respondWith(networkFirst(request, at));
});

/** The answer from the server, whatever its status; without one, the kept file. */
async function networkFirst(request, kept) {
  let timer;
  const late = new Promise((_, no) => { timer = setTimeout(() => no(new Error('no answer')), LIMIT_MS); });
  try {
    return await Promise.race([fetch(request), late]);
  } catch (e) {
    return await caches.match(kept, { cacheName: SHELL }) || Response.error();
  } finally {
    clearTimeout(timer);
  }
}

// ---- notifications ----

self.addEventListener('push', e => {
  let data = null;
  try { data = e.data.json(); } catch (err) { /* shown all the same */ }
  e.waitUntil(show(data || {}));
});

const text = (v, otherwise) => (typeof v === 'string' && v ? v : otherwise);

async function show({ title, body, tag, href, open, count }) {
  const own = text(tag, 'need-unknown');
  // Always: Safari takes the permission away after a push that shows nothing.
  await self.registration.showNotification(text(title, 'Orchestra'), {
    body: text(body, 'Something needs you.'), tag: own, renotify: true, icon: url('icons/icon-192.png'), data: { href },
  });
  if (!Array.isArray(open)) return;
  try {
    await closeAnswered(own, open, count);
    if (self.navigator.setAppBadge) await self.navigator.setAppBadge(count);
  } catch (e) { /* the notification is there */ }
}

/** Take away the notifications of what needs nobody any more. */
async function closeAnswered(own, open, count) {
  if (count > open.length || open.length >= MAX_OPEN) return; // `open` may not be all
  for (const n of await self.registration.getNotifications()) {
    if (!n.tag.startsWith('need-') || n.tag === own || open.includes(n.tag)) continue;
    if (n.tag !== 'need-group' || !open.length) n.close();
  }
}

self.addEventListener('notificationclick', e => {
  e.notification.close();
  const { href } = e.notification.data || {};
  e.waitUntil(openApp(typeof href === 'string' && href.startsWith('#/') ? href : '#/'));
});

async function openApp(href) {
  try {
    const cache = await caches.open(OPEN);
    await cache.put(url(OPEN), new Response(JSON.stringify({ href, at: Date.now() })));
  } catch (e) { /* no storage: the address below has it too */ }
  const windows = await self.clients.matchAll({ type: 'window', includeUncontrolled: true });
  const apps = windows.filter(w => w.url.split(/[?#]/)[0] === url('./'));
  const app = apps.find(w => w.visibilityState === 'visible') || apps[0];
  if (!app) { await self.clients.openWindow(url('./') + href); return; }
  app.postMessage({ type: 'open' });
  try { await app.focus(); } catch (e) { /* the system may refuse it */ }
}
