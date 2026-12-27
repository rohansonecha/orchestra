// offline.js — The page sw.js shows when orchestra does not answer. It has the
// address that was asked for, so a reload opens that.
const OPEN = 'orchestra-open'; // as in sw.js

/** What a tapped notification wants opened counts for a minute only (push.js),
 *  and the page cannot read it before orchestra answers. */
async function keepOpen() {
  try {
    const cache = await caches.open(OPEN), at = new URL(OPEN, document.baseURI).href;
    const found = await cache.match(at);
    if (found) await cache.put(at, new Response(JSON.stringify({ ...await found.json(), at: Date.now() })));
  } catch (e) { /* no such storage */ }
}
const again = () => keepOpen().then(() => location.reload());
const visible = () => document.visibilityState === 'visible';

document.querySelector('button').addEventListener('click', again);
addEventListener('online', again);
// Back from the Tailscale app.
document.addEventListener('visibilitychange', () => { if (visible()) again(); });

setInterval(async () => {
  if (!visible()) return;
  await keepOpen();
  try {
    const answer = await fetch('manifest.webmanifest', { cache: 'no-store' });
    if (answer.ok) again();
  } catch (e) { /* still not */ }
}, 10000);
