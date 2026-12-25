// widgets.js — Pieces the board, documents, settings and projects share.
import { html, useState } from '../vendor/preact-htm.js';
import { del, path, post } from './api.js';
import { chatById, navigate, useStore } from './store.js';
import { Button, Icon, IconButton, Modal, confirmDialog, toast } from './ui.js';
import { ModelPicker } from './modelpicker.js';
import { gatesPassed } from './boardlogic.js';

/// Do `job`; say what went wrong. Answers whether it worked.
export async function run(job, done) {
  try {
    const r = await job();
    const text = typeof done === 'function' ? done(r || {}) : done;
    if (text) toast(text);
    return true;
  } catch (e) {
    toast(e.message);
    return false;
  }
}

export async function copyText(text, done = 'Copied') {
  try {
    await navigator.clipboard.writeText(text);
  } catch (e) {
    // No clipboard without https: the old way.
    const box = document.createElement('textarea');
    box.value = text;
    box.style.cssText = 'position:fixed;opacity:0';
    document.body.appendChild(box);
    box.select();
    const ok = document.execCommand('copy');
    box.remove();
    if (!ok) return toast('Could not copy');
  }
  toast(done);
}

/// The top of a page. `lead` comes before the title, `sub` under it, the
/// children at the right.
export const PageHead = ({ title, lead, sub, children }) => html`<header class="pn-head">
  ${lead}
  <div class="pn-head-text">
    <h1 title=${title}>${title}</h1>
    ${sub && html`<div class="pn-head-sub">${sub}</div>`}
  </div>
  <div class="pn-head-tools">${children}</div>
</header>`;

/// Grey lines while the first state is loading.
export const Skeleton = ({ lines = 4 }) => html`<div class="pn-skeleton" aria-busy="true" aria-label="Loading">
  ${Array.from({ length: lines }, (_, i) => html`<span key=${i} style=${{ width: `${88 - (i * 23) % 50}%` }} />`)}
</div>`;

export const ChatBack = ({ chat }) => html`<${IconButton} icon="chevron-left" label="Back to the chat"
  onClick=${() => navigate(chat ? `#/chat/${encodeURIComponent(chat)}` : '#/board')} />`;

/// One setting: its name and what it does, its control at the right.
export const Row = ({ label, note, children, stack }) => html`<div class=${`pn-row ${stack ? 'stack' : ''}`}>
  <div class="pn-row-text"><span class="pn-row-label">${label}</span>${note && html`<span class="pn-row-note">${note}</span>`}</div>
  <div class="pn-row-control">${children}</div>
</div>`;

export const Section = ({ title, note, action, children }) => html`<section class="pn-section">
  <div class="pn-section-head"><h2>${title}</h2>${action}</div>
  ${note && html`<p class="pn-section-note">${note}</p>`}
  <div class="pn-box">${children}</div>
</section>`;

// ---- models ----

/// A spec in short: "claude:opus" is "opus", "pi:x/y/glm-5" is "glm-5".
export function modelLabel(spec) {
  if (!spec) return 'Default';
  const [backend, model] = [spec.split(':')[0], spec.split(':').slice(1).join(':')];
  if (model) return model.split('/').pop();
  return { claude: 'Claude Code', codex: 'Codex', pi: 'pi' }[backend] || backend;
}

export function ModelModal({ title, note, value, allowDefault, onPick, onClose }) {
  return html`<${Modal} title=${title} onClose=${onClose}>
    ${note && html`<p class="pn-modal-note">${note}</p>`}
    <${ModelPicker} value=${value} allowDefault=${allowDefault} onPick=${spec => { onClose(); onPick(spec); }} />
  <//>`;
}

/// A button that shows the model and opens the picker.
export function ModelButton({ value, title, note, allowDefault, fallback, onPick, chip }) {
  const [open, setOpen] = useState(false);
  return html`<button type="button" class=${chip ? 'pn-chip' : 'pn-pick'} onClick=${() => setOpen(true)} title=${value || ''}>
      ${chip && html`<${Icon} name="model" />`}
      <span>${value ? modelLabel(value) : 'Default'}</span>
      ${!value && fallback && html`<span class="pn-quiet">${modelLabel(fallback)}</span>`}
      <${Icon} name="chevron-down" />
    </button>
    ${open && html`<${ModelModal} title=${title} note=${note} value=${value} allowDefault=${allowDefault}
      onPick=${onPick} onClose=${() => setOpen(false)} />`}`;
}

/// A list to pick one of: [{value, label, note, icon}].
export function ChoiceModal({ title, note, options, value, onPick, onClose }) {
  return html`<${Modal} title=${title} onClose=${onClose}>
    ${note && html`<p class="pn-modal-note">${note}</p>`}
    <div class="pn-choices" role="listbox" aria-label=${title}>
      ${options.map(o => html`<button type="button" role="option" key=${o.value} aria-selected=${o.value === value}
        class="pn-choice" onClick=${() => { onClose(); if (o.value !== value) onPick(o.value); }}>
        <span class="pn-choice-text"><span>${o.label}</span>${o.note && html`<small>${o.note}</small>`}</span>
        ${o.value === value && html`<${Icon} name="check" />`}
      </button>`)}
    </div>
  <//>`;
}

/// One line of text to give: a new title, a folder.
export function TextModal({ title, label, note, value = '', placeholder, confirm = 'Save', onSave, onClose }) {
  const [text, setText] = useState(value);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState(null);
  const save = async e => {
    e.preventDefault();
    if (busy) return;
    setBusy(true);
    setError(null);
    try {
      await onSave(text.trim());
      onClose();
    } catch (err) {
      setError(err.message);
      setBusy(false);
    }
  };
  return html`<${Modal} title=${title} onClose=${onClose}>
    <form class="pn-form" onSubmit=${save}>
      <label class="pn-field"><span>${label}</span>
        <input class="pn-input" autofocus value=${text} placeholder=${placeholder} onInput=${e => setText(e.target.value)}
          autocapitalize="off" autocorrect="off" spellcheck="false" />
        ${note && html`<small>${note}</small>`}</label>
      ${error && html`<p class="pn-error" role="alert">${error}</p>`}
      <div class="pn-form-end">
        <${Button} onClick=${onClose}>Cancel<//>
        <${Button} type="submit" kind="primary" busy=${busy} disabled=${busy}>${confirm}<//>
      </div>
    </form>
  <//>`;
}

// ---- deleting and moving ----

/// Delete with a question first. When orchestra answers that work would be
/// lost, its text is shown and asked about again. Answers whether it is gone.
export async function deleteAsking(where, { title, text, confirm = 'Delete' }) {
  if (!await confirmDialog({ title, text, confirm, danger: true })) return false;
  let force = false;
  for (;;) {
    try {
      const r = await del(where + (force ? '?force=1' : ''));
      toast((r && r.message) || 'Deleted');
      return true;
    } catch (e) {
      if (e.status !== 409 || force) { toast(e.message); return false; }
      force = await confirmDialog({
        title: 'There is unsaved work', text: e.message, confirm: 'Delete anyway', danger: true,
      });
      if (!force) return false;
    }
  }
}

export const deleteTask = task => deleteAsking(path('tasks', task.id), {
  title: `Delete “${task.title}”?`,
  text: 'Its agents stop, and their chats, worktrees, documents and artifacts are removed.',
});

export const forgetLead = project => deleteAsking(path('chats', project.lead), {
  title: `Forget the ${project.name} orchestrator?`,
  text: 'It stops, and its artifacts end. The project’s tasks go on. Your next message to it starts a new one with an empty memory.',
  confirm: 'Forget',
});

const GATE = {
  plan: 'This passes the plan approval: moving it counts as your approval of the plan.',
  merge: 'This passes the merge approval: moving it counts as your approval to merge.',
};

/// Move a task to a phase; asks first when that gives an approval. `began` is
/// called when the move is really on its way.
export async function moveTask(phases, task, key, began = () => {}) {
  if (key === task.phase) return false;
  const to = phases.find(p => p.key === key);
  const gates = gatesPassed(phases, task.phase, key);
  if (gates.length) {
    const yes = await confirmDialog({
      title: `Move to ${to.label}?`, text: gates.map(g => GATE[g] || `This passes the ${g} approval.`).join(' '),
      confirm: 'Approve and move',
    });
    if (!yes) return false;
  }
  began();
  return run(() => post(`${path('tasks', task.id)}/move`, { phase: key }), `Moved to ${to.label}`);
}

export const useChat = id => useStore(s => chatById(s.state, id));
