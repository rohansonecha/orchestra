// prefs.js — The theme, which this browser remembers (theme.js applies it when
// the page starts).

const THEME = 'orchestra.theme';
const read = key => { try { return localStorage.getItem(key); } catch (e) { return null; } };
const write = (key, v) => { try { if (v) localStorage.setItem(key, v); else localStorage.removeItem(key); } catch (e) { /* private window */ } };

/// "system", "light" or "dark".
export const theme = () => read(THEME) || 'system';

export function setTheme(name) {
  write(THEME, name === 'system' ? null : name);
  if (name === 'system') document.documentElement.removeAttribute('data-theme');
  else document.documentElement.setAttribute('data-theme', name);
  // The browser's frame takes the chosen colour too, as in theme.js.
  for (const m of document.querySelectorAll('meta[name="theme-color"]')) {
    if (!m.dataset.media) m.dataset.media = m.media;
    const own = m.dataset.media;
    m.media = name === 'system' ? own : own.includes(name) ? 'all' : 'not all';
  }
}
