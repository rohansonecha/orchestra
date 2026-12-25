// theme.js — A classic script in <head>, so the page never flashes in the
// wrong colours. The choice is "light", "dark" or absent (as the system);
// prefs.js changes it.
(() => {
  let theme = null;
  try { theme = localStorage.getItem('orchestra.theme'); } catch (e) { /* storage is off */ }
  if (theme !== 'light' && theme !== 'dark') return;
  document.documentElement.setAttribute('data-theme', theme);
  // The phone's status bar and the browser's frame take the chosen colour.
  for (const m of document.querySelectorAll('meta[name="theme-color"]')) {
    m.dataset.media = m.media;
    m.media = m.media.includes(theme) ? 'all' : 'not all';
  }
})();
