// offline.js — The page sw.js shows when orchestra does not answer. It has the
// address that was asked for, so a reload opens that.
const again = () => location.reload();
const visible = () => document.visibilityState === 'visible';

document.querySelector('button').addEventListener('click', again);
addEventListener('online', again);
// Back from the Tailscale app.
document.addEventListener('visibilitychange', () => { if (visible()) again(); });

setInterval(async () => {
  if (!visible()) return;
  try {
    const answer = await fetch('manifest.webmanifest', { cache: 'no-store' });
    if (answer.ok) again();
  } catch (e) { /* still not */ }
}, 10000);
