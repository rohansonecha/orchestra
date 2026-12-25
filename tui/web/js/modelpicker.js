// modelpicker.js — Choose a model: search, the ones used last, then groups.
import { html, useState, useEffect, useRef } from '../vendor/preact-htm.js';
import { get } from './api.js';
import { Button, Icon, Spinner, isTouch, local } from './ui.js';

const RECENT = 'recent-models';
const MAX_RECENT = 4;

// The list hardly changes: shown from memory, asked for again when opened.
let known = null;

/** The model group list, or null while it loads. */
export function useModels() {
  const [state, set] = useState({ groups: known, error: null });
  const on = useRef(true), timer = useRef(null);
  const load = () => {
    set(s => ({ ...s, error: null }));
    get('models').then(
      d => {
        if (!on.current) return;
        known = d.groups || [];
        set({ groups: known, error: null, loading: !!d.loading });
        if (d.loading) timer.current = setTimeout(load, 1500); // pi's models come later
      },
      e => set(s => ({ ...s, error: e.message })));
  };
  useEffect(() => {
    load();
    return () => { on.current = false; clearTimeout(timer.current); };
  }, []);
  return { ...state, load };
}

/** The groups to show for `query`: every word must match. A model stands in one
 *  place: under Recent when it was used last, else in its group. */
export function modelGroups(groups, query, recent) {
  const words = query.toLowerCase().split(/\s+/).filter(Boolean);
  const all = groups.flatMap(g => g.models.map(m => ({ ...m, group: g.label, label: m.label === 'Default' ? `${g.label} default` : m.label })));
  const fits = m => {
    const text = `${m.label} ${m.spec} ${m.note || ''} ${m.group}`.toLowerCase();
    return words.every(w => text.includes(w));
  };
  const last = words.length ? [] : recent.map(spec => all.find(m => m.spec === spec)).filter(Boolean);
  const out = groups.map(g => ({ label: g.label, models: all.filter(m => m.group === g.label && fits(m) && !last.includes(m)) }));
  if (last.length) out.unshift({ label: 'Recent', models: last, recent: true });
  return out.filter(g => g.models.length);
}

export function ModelPicker({ value, onPick, allowDefault, defaultNote }) {
  const { groups, error, loading, load } = useModels();
  const [query, setQuery] = useState('');
  const [at, setAt] = useState(-1); // the row the arrow keys are on
  const list = useRef(null);
  const recent = local.get(RECENT, []);
  const shown = groups ? modelGroups(groups, query, recent) : [];
  const rows = [
    ...(allowDefault && !query ? [{ spec: null, label: 'Default', note: defaultNote || 'No model of its own' }] : []),
    ...shown.flatMap(g => g.models),
  ];
  const pick = m => {
    if (m.spec) local.set(RECENT, [m.spec, ...recent.filter(s => s !== m.spec)].slice(0, MAX_RECENT));
    onPick(m.spec);
  };
  const onKey = e => {
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      e.preventDefault();
      e.stopPropagation(); // the menu around this list moves the focus instead
      if (rows.length) setAt(i => (i + (e.key === 'ArrowDown' ? 1 : i < 0 ? 0 : -1) + rows.length) % rows.length);
    } else if (e.key === 'Enter' && !e.isComposing) {
      e.preventDefault();
      const m = rows[at >= 0 ? at : 0];
      if (m && (at >= 0 || query)) pick(m);
    }
  };
  useEffect(() => {
    const el = at >= 0 && list.current && list.current.querySelector('[aria-selected="true"]');
    if (el) el.scrollIntoView({ block: 'nearest' });
  }, [at]);
  let n = 0;
  const row = (m, key) => {
    const i = n++;
    const on = (value || null) === m.spec;
    return html`<button type="button" key=${key} class="menu-item" role="option" aria-selected=${String(i === at)}
      aria-current=${on ? 'true' : undefined} onClick=${() => pick(m)}>
      <span class="menu-text"><span>${m.label}</span>${m.note && html`<small>${m.note}</small>`}</span>
      ${on && html`<${Icon} name="check" size=${16} class="menu-check" />`}
    </button>`;
  };
  return html`<div class="mp">
    <div class="mp-search"><${Icon} name="search" />
      <input class="input" type="text" placeholder="Search models" aria-label="Search models" value=${query}
        data-autofocus=${isTouch() ? undefined : true} autocomplete="off" autocapitalize="off" autocorrect="off" spellcheck=${false}
        enterkeyhint="done" onInput=${e => { setQuery(e.currentTarget.value); setAt(-1); }} onKeyDown=${onKey} /></div>
    <div class="mp-list" ref=${list} role="listbox" aria-label="Models">
      ${allowDefault && !query && row(rows[0], 'default')}
      ${shown.map(g => html`<div key=${g.label} role="group" aria-label=${g.label}>
        <div class="menu-heading">${g.label}</div>
        ${g.models.map(m => row(m, m.spec))}
      </div>`)}
      ${!groups && !error && html`<div class="mp-none"><${Spinner} /></div>`}
      ${!groups && error && html`<div class="mp-none">${error}<br /><br /><${Button} size="small" onClick=${load}>Try again<//></div>`}
      ${groups && loading && html`<div class="mp-none"><${Spinner} size=${13} /> Loading more models…</div>`}
      ${groups && !loading && !shown.length && html`<div class="mp-none">No model matches “${query}”</div>`}
    </div>
  </div>`;
}
