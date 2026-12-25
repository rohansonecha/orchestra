// sidebar.js — Everything there is to open: what needs Rohan, the projects
// with their orchestrator and tasks, chats in no task. Also the search.
import { html, useState, useEffect, useMemo, useRef } from '../vendor/preact-htm.js';
import { chatById, isDone, navigate, needsRohan, phaseOf, useRoute, useStore } from './store.js';
import { chatHref, chatMenu, holdMenu, leadHref, newTaskHref, projectMenu, taskMenu } from './actions.js';
import { chatTitle } from './chat.js';
import { Icon, IconButton, Menu, Modal, StatusDot, cx, isTouch, local, memo, timeAgo, useTick } from './ui.js';

const enc = encodeURIComponent;
export const isMac = /Mac|iP(hone|ad|od)/.test(navigator.platform);
export const keyName = k => (isMac ? `⌘${k}` : `Ctrl ${k}`);

/** Which groups are open; remembered. */
function useFolds() {
  const [folds, set] = useState(() => local.get('folds', {}));
  const toggle = (key, otherwise) => set(f => {
    const next = { ...f, [key]: !(key in f ? f[key] : otherwise) };
    local.set('folds', next);
    return next;
  });
  return { open: (key, otherwise) => (key in folds ? folds[key] : otherwise), toggle };
}

/** A project's tasks as rows: [{task, depth}], sub-tasks under their parent,
 *  the latest first; and its finished tasks. */
export function taskRows(state, project) {
  const mine = state.tasks.filter(t => t.project === project);
  const open = mine.filter(t => !isDone(state, t));
  const ids = new Set(open.map(t => t.id));
  // Created, not updated: rows must not jump around while agents work.
  const latest = (a, b) => b.created_at - a.created_at || (a.id < b.id ? 1 : -1);
  const rows = [];
  const add = (list, depth) => list.sort(latest).forEach(task => {
    rows.push({ task, depth });
    add(open.filter(t => t.parent_id === task.id), Math.min(depth + 1, 3));
  });
  add(open.filter(t => !ids.has(t.parent_id)), 0);
  return { rows, done: mine.filter(t => !open.includes(t)).sort((a, b) => b.updated_at - a.updated_at) };
}

const Row = memo(function Row({ href, active, depth = 0, status, icon, title, note, hint, mark, menu, menuTitle, cls }) {
  const hold = useMemo(() => (menu ? holdMenu(menu, menuTitle) : {}), [menu, menuTitle]);
  return html`<div class=${cx('row', active && 'active', cls)} ...${hold}>
    <a href=${href} aria-current=${active ? 'page' : undefined} style=${`padding-left:${10 + depth * 14}px`} title=${hint ? `${title}\n${hint}` : title}>
      ${status ? html`<span class="row-lead"><${StatusDot} status=${status} /></span>` : icon && html`<span class="row-lead"><${Icon} name=${icon} size=${16} /></span>`}
      <span class="row-title ellipsis">${title}</span>
      ${mark && html`<span class="row-mark" title="Waits for you" />`}
      ${note && html`<span class="row-note">${note}</span>`}
    </a>
    ${menu && html`<${Menu} class="row-more" title=${menuTitle} items=${menu} trigger=${html`<${IconButton} icon="more" label=${`More for ${title}`} size=${16} />`} />`}
  </div>`;
}, (a, b) => ['href', 'active', 'depth', 'status', 'icon', 'title', 'note', 'hint', 'mark', 'cls', 'menuTitle', 'of'].every(k => a[k] === b[k]));

const ROLE = { implementer: 'Implementer', tester: 'Tester', reviewer: 'Reviewer', orchestrator: 'Orchestrator' };

function TaskRows({ state, task, depth, chatId, needs }) {
  const [first, ...others] = task.chats;
  const mine = task.chats.includes(chatId);
  const workers = others.map(id => chatById(state, id)).filter(Boolean);
  const phase = phaseOf(state, task.phase);
  // Workers show while the task is open or they run; else a task is one row.
  const shown = mine ? workers : workers.filter(w => w.status === 'working' || w.status === 'waiting' || w.status === 'failing' || w.status === 'starting');
  return html`
    <${Row} of=${task} href=${first ? chatHref(first) : `#/board/${enc(task.project)}`} active=${chatId === first} depth=${depth}
      status=${task.status} title=${task.title} hint=${phase ? phase.label : ''} mark=${needs.has(task.id)}
      menu=${() => taskMenu(state, task)} menuTitle=${task.title} />
    ${shown.map(w => html`<${Row} key=${w.id} of=${w} href=${chatHref(w.id)} active=${chatId === w.id} depth=${depth + 1} cls="worker"
      status=${w.status} title=${ROLE[w.role] || w.title || w.role} note=${w.model_label} menu=${() => chatMenu(state, w)} menuTitle=${`${ROLE[w.role] || w.role} · ${task.title}`} />`)}`;
}

function Project({ state, project, chatId, folds, needs }) {
  const { rows, done } = useMemo(() => taskRows(state, project.name), [state.tasks, state.phases, project.name]);
  const key = `project:${project.name}`;
  const open = folds.open(key, true);
  const doneOpen = folds.open(`done:${project.name}`, false);
  const lead = project.lead && chatById(state, project.lead);
  const wants = !open && rows.some(r => needs.has(r.task.id));
  return html`<section class="project">
    <div class="group-head" ...${holdMenu(() => projectMenu(project), project.name)}>
      <button type="button" class="group-toggle" aria-expanded=${String(open)} onClick=${() => folds.toggle(key, true)}>
        <${Icon} name="chevron-right" size=${13} class="turn" /><span class="ellipsis">${project.name}</span>
        ${!open && rows.length > 0 && html`<span class="count">${rows.length}</span>`}${wants && html`<span class="row-mark" />`}</button>
      <${Menu} class="row-more" title=${project.name} items=${() => projectMenu(project)} trigger=${html`<${IconButton} icon="more" label=${`More for ${project.name}`} size=${16} />`} />
      <${IconButton} icon="plus" class="group-add" label=${`New task in ${project.name}`} size=${16} onClick=${() => navigate(newTaskHref(project.name))} />
    </div>
    ${open && html`<div class="rows">
      ${lead ? html`<${Row} of=${lead} href=${chatHref(lead.id)} active=${chatId === lead.id} status=${lead.status} title="Orchestrator" note=${lead.model_label}
          cls="lead" menu=${() => chatMenu(state, lead)} menuTitle=${`${project.name} orchestrator`} />`
        : html`<${Row} href=${leadHref(project.name)} icon="chat" title="Message the orchestrator" cls="quiet" />`}
      ${rows.map(({ task, depth }) => html`<${TaskRows} key=${task.id} state=${state} task=${task} depth=${depth} chatId=${chatId} needs=${needs} />`)}
      ${done.length > 0 && html`<button type="button" class="row done-toggle" aria-expanded=${String(doneOpen)} onClick=${() => folds.toggle(`done:${project.name}`, false)}>
        <span class="row-lead"><${Icon} name="chevron-right" size=${13} class="turn" /></span>Done<span class="count">${done.length}</span></button>
        ${doneOpen && done.map(t => html`<${Row} key=${t.id} of=${t} href=${t.chats[0] ? chatHref(t.chats[0]) : `#/board/${enc(t.project)}`} active=${t.chats.includes(chatId)}
          icon="check" title=${t.title} note=${timeAgo(t.updated_at)} cls="done" menu=${() => taskMenu(state, t)} menuTitle=${t.title} />`)}`}
    </div>`}
  </section>`;
}

const Loading = () => html`<div class="side-loading" aria-busy="true" aria-label="Loading">${[70, 84, 58, 76, 64].map(w => html`<i key=${w} style=${`width:${w}%`} />`)}</div>`;

export function Sidebar({ onClose, onSearch, phone }) {
  const state = useStore(s => s.state);
  const connected = useStore(s => s.connected);
  const route = useRoute();
  const folds = useFolds();
  useTick(60000); // "5m"
  const openChat = useStore(s => s.openChat);
  const chatId = ['chat', 'terminal', 'artifact', 'doc'].includes(route.name) ? openChat : null;
  const wants = useMemo(() => needsRohan(state), [state]);
  const needs = useMemo(() => new Set(wants.map(n => n.id)), [wants]);
  const list = useRef(null);
  const at = name => route.name === name;
  // Show the row of a chat opened from elsewhere; the list starts at its top.
  const seen = useRef(null);
  useEffect(() => {
    const before = seen.current;
    if (state) seen.current = chatId;
    const row = before && !phone && chatId && list.current && list.current.querySelector('.project .row.active, .others .row.active');
    if (row) row.scrollIntoView({ block: 'nearest' });
  }, [chatId, !state]);
  // Off for a moment is normal (a phone that wakes up): say so when it lasts.
  const [off, setOff] = useState(false);
  useEffect(() => {
    if (connected) { setOff(false); return undefined; }
    const t = setTimeout(() => setOff(true), 2500);
    return () => clearTimeout(t);
  }, [connected]);
  const others = state ? state.chats.filter(c => c.role === 'session' || (!c.task_id && c.role !== 'lead')).sort((a, b) => b.last_activity - a.last_activity) : [];
  const top = (href, icon, label, name, extra) => html`<a class=${cx('top-row', at(name) && 'active')} href=${href} aria-current=${at(name) ? 'page' : undefined}>
    <${Icon} name=${icon} size=${18} /><span>${label}</span>${extra}</a>`;
  const othersOpen = folds.open('others', true);

  return html`<nav class="side" aria-label="Orchestra">
    <div class="side-head">
      <a class="brand" href="#/" aria-label="Orchestra, home"><svg viewBox="0 0 128 128" width="22" height="22" aria-hidden="true"><circle cx="64" cy="64" r="46" fill="none" stroke="currentColor" stroke-width="13" /><circle cx="64" cy="64" r="16" fill="currentColor" /></svg><span>orchestra</span></a>
      <${IconButton} icon=${phone ? 'close' : 'sidebar'} label=${phone ? 'Close' : `Hide the sidebar (${keyName('B')})`} onClick=${onClose} />
    </div>
    <div class="side-top">
      ${top('#/new', 'plus', 'New task', 'new')}
      <button type="button" class="top-row" onClick=${onSearch}><${Icon} name="search" size=${18} /><span>Search</span>${!isTouch() && html`<kbd>${keyName('K')}</kbd>`}</button>
      ${top('#/board', 'board', 'Board', 'board')}
      ${top('#/artifacts', 'artifact', 'Artifacts', 'artifacts')}
    </div>
    <div class="side-list" ref=${list}>
      ${!state && html`<${Loading} />`}
      ${wants.length > 0 && html`<section class="wants" aria-label="Needs you"><div class="group-label">Needs you<span class="count">${wants.length}</span></div>
        ${wants.map(n => html`<a key=${n.id} class=${cx('want', n.kind, n.chat && n.chat.id === chatId && 'active')} href=${n.href} title=${`${n.title}\n${n.why}`}>
          <span class="want-title">${n.title}</span><span class="want-why">${n.why}</span></a>`)}</section>`}
      ${state && state.projects.map(p => html`<${Project} key=${p.name} state=${state} project=${p} chatId=${chatId} folds=${folds} needs=${needs} />`)}
      ${state && html`<button type="button" class="row quiet new-project" onClick=${() => import('./project.js').then(m => m.openNewProject())}>
        <span class="row-lead"><${Icon} name="plus" size=${16} /></span><span class="row-title">New project</span></button>`}
      ${others.length > 0 && html`<section class="project others"><div class="group-head">
          <button type="button" class="group-toggle" aria-expanded=${String(othersOpen)} onClick=${() => folds.toggle('others', true)}>
            <${Icon} name="chevron-right" size=${13} class="turn" /><span>In no task</span>${!othersOpen && html`<span class="count">${others.length}</span>`}</button></div>
        ${othersOpen && html`<div class="rows">${others.map(c => html`<${Row} key=${c.id} of=${c} href=${chatHref(c.id)} active=${chatId === c.id} status=${c.status}
          title=${c.title || c.name} note=${timeAgo(c.last_activity)} menu=${() => chatMenu(state, c)} menuTitle=${c.title || c.name} />`)}</div>`}</section>`}
    </div>
    <div class="side-foot">
      <a class=${cx('top-row', at('settings') && 'active')} href="#/settings"><${Icon} name="settings" size=${18} /><span>Settings</span></a>
      <span class=${cx('link-state', off && 'off')} role="status" title=${off ? 'No connection to orchestra' : state ? `Connected to orchestra on ${state.host}` : ''}>
        <i /><span class="ellipsis">${off ? 'Reconnecting…' : state ? `Connected to ${state.host}` : ''}</span></span>
    </div>
  </nav>`;
}

// ---- search ----

/** Rows for `query`: every word must be in the title, project, role or phase. */
export function searchRows(state, query) {
  if (!state) return [];
  const words = query.toLowerCase().split(/\s+/).filter(Boolean);
  const all = [];
  for (const chat of state.chats) {
    const task = chat.task_id && state.tasks.find(t => t.id === chat.task_id);
    const phase = task && phaseOf(state, task.phase);
    const main = !task || task.chats[0] === chat.id;
    all.push({
      id: chat.id, href: chatHref(chat.id), status: chat.status, title: chatTitle(chat, task), at: chat.last_activity, main,
      note: [chat.project, main ? null : ROLE[chat.role] || chat.role, phase && phase.label].filter(Boolean).join(' · '), done: !!task && isDone(state, task),
    });
  }
  if (words.length) for (const p of state.projects) {
    all.push({ id: `p:${p.name}`, href: `#/board/${enc(p.name)}`, icon: 'folder', title: p.name, note: 'Project board', at: Infinity, main: true, done: false });
  }
  const fits = r => { const t = `${r.title} ${r.note}`.toLowerCase(); return words.every(w => t.includes(w)); };
  const rank = r => (r.done ? 4 : 0) + (r.main ? 0 : 2) + (words.length && r.title.toLowerCase().includes(words[0]) ? 0 : 1);
  return all.filter(r => (words.length ? fits(r) : r.main && !r.done)).sort((a, b) => rank(a) - rank(b) || b.at - a.at).slice(0, 40);
}

export function Search({ onClose }) {
  const state = useStore(s => s.state);
  const [query, setQuery] = useState('');
  const [at, setAt] = useState(0);
  const list = useRef(null);
  const rows = useMemo(() => searchRows(state, query), [state, query]);
  const go = r => { onClose(); navigate(r.href); };
  useEffect(() => {
    const el = list.current.querySelector('[aria-selected="true"]');
    if (el) el.scrollIntoView({ block: 'nearest' });
  }, [at, query]);
  const onKey = e => {
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      e.preventDefault();
      if (rows.length) setAt(i => (i + (e.key === 'ArrowDown' ? 1 : -1) + rows.length) % rows.length);
    } else if (e.key === 'Enter' && !e.isComposing && rows[at]) { e.preventDefault(); go(rows[at]); }
  };
  return html`<${Modal} class="search" label="Search" onClose=${onClose}>
    <div class="search-field"><${Icon} name="search" /><input type="text" placeholder="Search chats, tasks and projects" aria-label="Search" value=${query} data-autofocus
      role="combobox" aria-expanded="true" aria-controls="search-list" autocomplete="off" autocorrect="off" autocapitalize="off" spellcheck=${false} enterkeyhint="go"
      onInput=${e => { setQuery(e.currentTarget.value); setAt(0); }} onKeyDown=${onKey} /></div>
    <div class="search-list" id="search-list" ref=${list} role="listbox">
      ${rows.map((r, i) => html`<button type="button" key=${r.id} role="option" class="menu-item" aria-selected=${String(i === at)} tabindex="-1"
        onClick=${() => go(r)} onPointerMove=${() => i !== at && setAt(i)}>
        ${r.icon ? html`<${Icon} name=${r.icon} size=${16} />` : html`<span class="row-lead"><${StatusDot} status=${r.status} /></span>`}
        <span class="menu-text"><span class="ellipsis">${r.title}</span><small class="ellipsis">${r.note}</small></span></button>`)}
      ${!rows.length && html`<div class="mp-none">${state ? `Nothing matches “${query}”` : 'Loading…'}</div>`}
    </div>
  <//>`;
}
