// theme.js — A classic script in <head>, so the page never flashes in the
// wrong colours. The choice is "light", "dark" or absent (as the system).
(() => {
  const root = document.documentElement;
  let theme = null;
  try { theme = localStorage.getItem('orchestra.theme'); } catch (e) { /* storage is off */ }
  if (theme === 'light' || theme === 'dark') root.setAttribute('data-theme', theme);
  // The phone's status bar and the browser's frame take this colour.
  const dark = matchMedia('(prefers-color-scheme: dark)');
  const paint = () => {
    const chosen = root.getAttribute('data-theme');
    const isDark = chosen ? chosen === 'dark' : dark.matches;
    document.querySelector('meta[name="theme-color"]').content = isDark ? '#1c1c1a' : '#faf9f5';
  };
  paint();
  dark.addEventListener('change', paint);
  new MutationObserver(paint).observe(root, { attributeFilter: ['data-theme'] });
})();
