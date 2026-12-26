// board.js — The Kanban board: a column per phase, a card per task.
import { html, useState, useEffect, useRef, useMemo, useCallback } from '../vendor/preact-htm.js';
import { path, post } from './api.js';
import { isDone, navigate, useStore } from './store.js';
import { Button, Icon, IconButton, Menu, StatusDot, local, openMenuAt, timeAgo, usePhone } from './ui.js';
import { LEADS, boxLabel, cardFacts, columns, count, kindLabel } from './boardlogic.js';
import { deleteChat, deleteTask, onOff, renameChat, moveTask, run } from './actions.js';
import { ChoiceModal, MODES, ModelModal, PageHead, Skeleton, modelLabel } from './widgets.js';

const FOLDED = 'board.folded';
const enc = encodeURIComponent;
const chatHref = id => `#/chat/${enc(id)}`;
const ROLES = { implementer: 'Implementer', tester: 'Tester', reviewer: 'Reviewer', session: 'Session' };
const STATUS = { working: 'Working', waiting: 'Asks you', failing: 'Failing', ready: 'Ready', starting: 'Starting', stopped: 'Stopped' };

function useFolded(phases) {
  const [set, setSet] = useState(() => {
    const kept = local.get(FOLDED);
    return kept && typeof kept === 'object' ? kept : {};
  });
  const folded = key => (key in set ? set[key] : !!(phases.find(p => p.key === key) || {}).hidden);
  const toggle = key => setSet(old => {
    const next = { ...old, [key]: !folded(key) };
    local.set(FOLDED, next);
    return next;
  });
  return [folded, toggle];
}

/// Moves on their way, so a card is in its new column at once.
function useMoves(tasks) {
  const [moves, setMoves] = useState({});
  const drop = id => setMoves(({ [id]: _, ...rest }) => rest);
  useEffect(() => {
    for (const t of tasks) if (moves[t.id] === t.phase) drop(t.id);
  }, [tasks, moves]);
  const move = useCallback(async (task, key) => {
    if (key === task.phase) return;
    const ok = await moveTask(task, key, () => setMoves(m => ({ ...m, [task.id]: key })));
    if (!ok) drop(task.id);
    // The state normally brings the new phase; do not wait for it forever.
    else setTimeout(() => drop(task.id), 6000);
  }, []);
  const placed = useMemo(
    () => tasks.map(t => (moves[t.id] && moves[t.id] !== t.phase ? { ...t, phase: moves[t.id] } : t)),
    [tasks, moves]);
  return [placed, move];
}

const Need = ({ task }) => {
  const n = task.needs_rohan;
  const doc = n.doc && (task.docs.find(d => d.key === n.doc) || { label: n.doc }).label;
  const text = n.gate === 'merge' ? 'Approve the merge' : n.gate ? `Approve the ${(doc || n.gate).toLowerCase()}` : doc ? `Read the ${doc.toLowerCase()}` : 'Waiting for you';
  const href = n.doc ? `#/doc/${enc(task.id)}/${enc(n.doc)}` : task.chats[0] ? chatHref(task.chats[0]) : null;
  return html`<a class="bd-need" href=${href}><${Icon} name=${n.gate ? 'check' : 'doc'} />${text}</a>`;
};

/// The dialogs a card's menu opens.
function CardDialog({ kind, state, task, facts, move, onClose }) {
  if (kind === 'move') {
    return html`<${ChoiceModal} title="Move to" value=${task.phase} onClose=${onClose}
      options=${state.phases.map(p => ({ value: p.key, label: p.label, note: p.gate ? `Needs the ${p.gate} approval` : null }))}
      onPick=${key => move(task, key)} />`;
  }
  if (kind === 'project') {
    return html`<${ChoiceModal} title="Project" value=${task.project} onClose=${onClose}
      options=${state.projects.map(p => ({ value: p.name, label: p.name, note: p.repo }))}
      onPick=${project => run(() => post(`${path('tasks', task.id)}/project`, { project }), `Moved to ${project}`)} />`;
  }
  if (kind === 'mode') {
    return html`<${ChoiceModal} title="Mode" value=${task.mode} onClose=${onClose} options=${MODES}
      onPick=${mode => run(() => post(`${path('tasks', task.id)}/mode`, { mode }))} />`;
  }
  if (kind === 'chat-model') {
    return html`<${ModelModal} title="Model of this chat" value=${facts.chat.model} onClose=${onClose}
      note="The conversation goes on with the new model."
      onPick=${model => run(() => post(`${path('chats', facts.chat.id)}/model`, { model }))} />`;
  }
  return html`<${ModelModal} title="Model for the task’s next agents" value=${task.model} allowDefault onClose=${onClose}
    note="Agents that already run keep their model. Default is the model set for each phase."
    onPick=${model => run(() => post(`${path('tasks', task.id)}/model`, { model }))} />`;
}

function Card({ state, task, showProject, move, drag }) {
  const [dialog, setDialog] = useState(null);
  const facts = useMemo(() => cardFacts(state, task), [state, task]);
  const { chat, workers, parent, subtasks, artifacts, boxes } = facts;
  const href = chat ? chatHref(chat.id) : null;
  const doc = task.docs.filter(d => d.exists);
  const items = [
    chat && { label: 'Open chat', icon: 'chat', onClick: () => navigate(href) },
    chat && { label: 'Rename', icon: 'edit', onClick: () => renameChat(chat) },
    ...doc.map(d => ({ label: d.label, icon: 'doc', onClick: () => navigate(`#/doc/${enc(task.id)}/${enc(d.key)}`) })),
    { divider: true },
    { label: 'Move to…', icon: 'board', onClick: () => setDialog('move') },
    chat && { label: 'Model of this chat…', icon: 'model', note: chat.model_label, onClick: () => setDialog('chat-model') },
    { label: 'Model for next agents…', icon: 'model', note: modelLabel(task.model), onClick: () => setDialog('task-model') },
    { label: 'Mode…', icon: 'mode', note: task.mode === 'autopilot' ? 'Autopilot' : 'In the loop', onClick: () => setDialog('mode') },
    { label: 'Project…', icon: 'folder', note: task.project, onClick: () => setDialog('project') },
    chat && !isDone(state, task) && onOff(chat),
    { divider: true },
    { label: 'Delete', icon: 'trash', danger: true, onClick: () => deleteTask(task) },
  ].filter(Boolean);
  const switching = chat && chat.switching;
  // Sub-tasks in this column show right under it.
  const apart = subtasks.filter(s => s.phase !== task.phase || s.project !== task.project).length;
  const child = parent && parent.phase === task.phase && parent.project === task.project;

  return html`<article class=${`bd-card ${child ? 'child' : ''} ${drag.id === task.id ? 'dragged' : ''} ${task.needs_rohan ? 'needs' : ''}`}
    draggable=${drag.on} onDragStart=${e => drag.start(e, task)} onDragEnd=${drag.end}
    onContextMenu=${e => { if (e.target.closest('a:not(.bd-title)')) return; e.preventDefault(); openMenuAt(e.clientX, e.clientY, items, task.title); }}>
    <div class="bd-card-top">
      <${StatusDot} status=${task.status} />
      <a class="bd-title" href=${href} draggable=${false}>${task.title}</a>
      <${Menu} items=${items} trigger=${html`<${IconButton} icon="more" label=${`More for ${task.title}`} />`} />
    </div>
    ${task.needs_rohan && html`<${Need} task=${task} />`}
    ${task.stuck && html`<p class="bd-stuck"><${Icon} name="warning" /><span>${task.stuck}</span></p>`}
    ${(task.asks || []).map((a, i) => html`<p class="bd-ask" key=${i}>${a}</p>`)}
    ${(task.errors || []).map((e, i) => html`<p class="bd-fail" key=${i}>${e}</p>`)}
    ${parent && !child && html`<p class="bd-sub">Sub-task of ${parent.chats[0] ? html`<a href=${chatHref(parent.chats[0])}>${parent.title}</a>` : parent.title}</p>`}
    ${workers.length > 0 && html`<div class="bd-workers">
      ${workers.map(w => html`<a key=${w.id} href=${chatHref(w.id)} title=${`${w.title || w.name}: ${STATUS[w.status] || w.status}`}>
        <${StatusDot} status=${w.status} />${ROLES[w.role] || w.role}</a>`)}</div>`}
    <div class="bd-meta">
      ${showProject && !child && html`<a class="bd-project" href=${`#/project/${enc(task.project)}`}>${task.project}</a>`}
      ${task.kind !== 'feature' && html`<span>${kindLabel(task.kind)}</span>`}
      ${(switching || facts.model) && html`<span class="bd-model">${switching ? `→ ${switching}` : task.status === 'starting' && !chat ? modelLabel(facts.model) : facts.model}</span>`}
      ${task.mode === 'autopilot' && html`<span>Autopilot</span>`}
      ${apart > 0 && html`<span>${apart} sub-task${apart > 1 ? 's' : ''}</span>`}
      ${boxes.map(c => html`<span key=${c.id} class=${`bd-box ${c.remote.state}`} title=${c.remote.box}><${Icon} name="cloud" />${boxLabel(c.remote)}</span>`)}
      ${artifacts.length > 0 && html`<a class="bd-arts" href=${artifacts.length === 1 ? `#/artifact/${enc(artifacts[0].id)}` : chat ? chatHref(chat.id) : `#/project/${enc(task.project)}`}
        title=${artifacts.map(a => a.title).join(', ')}><${Icon} name="artifact" />${artifacts.length}</a>`}
      <time>${timeAgo((chat && chat.last_activity) || task.updated_at)}</time>
    </div>
    ${dialog && html`<${CardDialog} kind=${dialog} state=${state} task=${task} facts=${facts} move=${move} onClose=${() => setDialog(null)} />`}
  </article>`;
}

function LeadCard({ project, chat }) {
  const items = [
    { label: 'Open chat', icon: 'chat', onClick: () => navigate(chatHref(chat.id)) },
    { label: 'Project settings', icon: 'settings', onClick: () => navigate(`#/project/${enc(project.name)}`) },
    onOff(chat),
    { label: 'Forget', icon: 'trash', danger: true, onClick: () => deleteChat(chat) },
  ];
  return html`<article class="bd-card lead">
    <div class="bd-card-top">
      <${StatusDot} status=${chat.status} />
      <a class="bd-title" href=${chatHref(chat.id)}>${project.name}</a>
      <${Menu} items=${items} trigger=${html`<${IconButton} icon="more" label=${`More for the ${project.name} orchestrator`} />`} />
    </div>
    <div class="bd-meta"><span class="bd-model">${chat.switching ? `→ ${chat.switching}` : chat.model_label}</span>
      <time>${timeAgo(chat.last_activity)}</time></div>
  </article>`;
}

/// The cards of one column.
function Cards({ col, state, showProject, move, drag }) {
  if (!count(col)) return html`<p class="bd-empty">${col.key === LEADS ? 'No orchestrator runs' : 'No tasks'}</p>`;
  return col.leads
    ? col.leads.map(l => html`<${LeadCard} key=${l.chat.id} ...${l} />`)
    : col.tasks.map(t => html`<${Card} key=${t.id} state=${state} task=${t} showProject=${showProject} move=${move} drag=${drag} />`);
}

/// Dragging a card to another column with the mouse.
function useDrag(move) {
  const [id, setId] = useState(null);
  const [over, setOver] = useState(null);
  const held = useRef(null);
  const end = () => { held.current = null; setId(null); setOver(null); };
  return {
    on: true, id, over, end,
    start(e, task) {
      held.current = task;
      e.dataTransfer.effectAllowed = 'move';
      e.dataTransfer.setData('text/plain', task.title);
      // The browser takes the card's picture first, then it may fade.
      setTimeout(() => setId(task.id), 0);
    },
    column: col => (col.key === LEADS || !col.key ? {} : {
      onDragOver(e) {
        if (!held.current) return;
        e.preventDefault();
        e.dataTransfer.dropEffect = 'move';
        if (over !== col.key) setOver(col.key);
      },
      onDragLeave(e) { if (!e.currentTarget.contains(e.relatedTarget)) setOver(o => (o === col.key ? null : o)); },
      onDrop(e) {
        const task = held.current;
        if (!task) return;
        e.preventDefault();
        end();
        move(task, col.key);
      },
    }),
  };
}

const NO_DRAG = { on: false, id: null, start() {}, end() {} };

function Laptop({ cols, state, showProject, move }) {
  const [folded, toggle] = useFolded(state.phases);
  const drag = useDrag(move);
  return html`<div class="bd-cols">
    ${cols.map(col => folded(col.key)
      ? html`<button type="button" key=${col.key || 'other'} class=${`bd-rail ${drag.over === col.key ? 'over' : ''}`}
          aria-expanded="false" title=${`Show ${col.label}`} onClick=${() => toggle(col.key)} ...${drag.column(col)}>
          <${Icon} name="chevron-right" /><span>${col.label}</span><span class="bd-count">${count(col)}</span></button>`
      : html`<section key=${col.key || 'other'} class=${`bd-col ${drag.over === col.key ? 'over' : ''}`} aria-label=${col.label} ...${drag.column(col)}>
          <header><h2>${col.label}</h2><span class="bd-count">${count(col)}</span>
            <${IconButton} icon="fold" label=${`Fold ${col.label}`} onClick=${() => toggle(col.key)} />
            ${col.key && col.key !== LEADS && !col.hidden && html`<${IconButton} icon="plus" label=${`New task in ${col.label}`}
              onClick=${() => navigate(`#/new?phase=${enc(col.key)}${state.only ? `&project=${enc(state.only)}` : ''}`)} />`}</header>
          <div class="bd-list"><${Cards} col=${col} state=${state} showProject=${showProject} move=${move} drag=${drag} /></div>
        </section>`)}
  </div>`;
}

// Where the phone's board was left, for coming back from a chat.
let phoneAt = null;

function Phone({ cols, state, showProject, move }) {
  const pager = useRef(null);
  const tabs = useRef(null);
  const busiest = () => {
    const need = cols.find(c => c.tasks.some(t => t.needs_rohan));
    return (need || cols.find(c => c.key !== LEADS && !c.hidden && c.tasks.length) || cols[0]).key;
  };
  const [at, setAt] = useState(() => (cols.some(c => c.key === phoneAt) ? phoneAt : busiest()));
  const index = Math.max(0, cols.findIndex(c => c.key === at));
  phoneAt = at;
  const go = (i, behavior) => {
    const el = pager.current;
    if (el) el.scrollTo({ left: i * el.clientWidth, behavior });
  };
  useEffect(() => { go(index, 'instant'); }, []);
  useEffect(() => {
    const row = tabs.current, tab = row && row.children[index];
    if (tab) row.scrollTo({ left: tab.offsetLeft - (row.clientWidth - tab.offsetWidth) / 2, behavior: 'smooth' });
  }, [index]);
  const onScroll = e => {
    const col = cols[Math.round(e.target.scrollLeft / e.target.clientWidth)];
    if (col && col.key !== at) setAt(col.key);
  };
  return html`<div class="bd-phone">
    <div class="bd-tabs" role="tablist" ref=${tabs}>
      ${cols.map((c, i) => html`<button type="button" role="tab" key=${c.key} aria-selected=${i === index} onClick=${() => go(i, 'smooth')}>
        ${c.label}<span class="bd-count">${count(c)}</span>${c.tasks.some(t => t.needs_rohan) && html`<i class="bd-mark" aria-label="needs you"></i>`}</button>`)}
    </div>
    <div class="bd-pager" ref=${pager} onScroll=${onScroll}>
      ${cols.map(c => html`<section class="bd-page" key=${c.key} aria-label=${c.label}>
        <${Cards} col=${c} state=${state} showProject=${showProject} move=${move} drag=${NO_DRAG} /></section>`)}
    </div>
  </div>`;
}

export function BoardView({ project }) {
  const state = useStore(s => s.state);
  const phone = usePhone();
  const [placed, move] = useMoves(state ? state.tasks : []);
  const shown = useMemo(() => state && { ...state, tasks: placed, only: project }, [state, placed, project]);
  const cols = useMemo(() => (shown ? columns(shown, project) : []), [shown, project]);
  const go = name => navigate(name ? `#/board/${enc(name)}` : '#/board');
  const items = state ? [
    { label: 'All projects', checked: !project, onClick: () => go(null) },
    { divider: true },
    ...state.projects.map(p => ({ label: p.name, checked: p.name === project, onClick: () => go(p.name) })),
  ] : [];
  return html`<div class="pn-page bd-view">
    <${PageHead} title="Board">
      ${state && html`<${Menu} items=${items} trigger=${html`<button type="button" class="pn-pick"><span>${project || 'All projects'}</span><${Icon} name="chevron-down" /></button>`} />`}
      ${phone
        ? html`<${IconButton} icon="plus" label="New task" onClick=${() => navigate(project ? `#/new?project=${enc(project)}` : '#/new')} />`
        : html`<${Button} kind="primary" size="small" onClick=${() => navigate(project ? `#/new?project=${enc(project)}` : '#/new')}>New task<//>`}
    <//>
    ${!state ? html`<${Skeleton} />`
      : phone ? html`<${Phone} cols=${cols} state=${shown} showProject=${!project} move=${move} />`
      : html`<${Laptop} cols=${cols} state=${shown} showProject=${!project} move=${move} />`}
  </div>`;
}
