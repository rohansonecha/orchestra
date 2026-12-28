// widgets.js — Pieces the board, documents, settings and projects share.
import { html, useState } from '../vendor/preact-htm.js';
import { navigate, store } from './store.js';
import { Button, Icon, IconButton, Modal, copyText as copy, toast } from './ui.js';
import { ModelPicker } from './modelpicker.js';

/// For the frame of an artifact or a space. It has another origin than this
/// page, so `allow-same-origin` gives it only its own storage; without
/// `allow-top-navigation` it cannot put another page in place of this one.
export const SANDBOX = 'allow-scripts allow-same-origin allow-forms allow-popups '
  + 'allow-popups-to-escape-sandbox allow-modals allow-downloads';

/// Here and not in spaces.js, which the sidebar does not load for it.
export const SpaceIcon = ({ space }) => html`<span class="space-icon" aria-hidden="true">${space.icon || html`<${Icon} name="app" />`}</span>`;

export async function copyText(text, done = 'Copied') {
  toast(await copy(text) ? done : 'Could not copy');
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

export const MODES = [
  { value: 'loop', label: 'In the loop', note: 'Asks you to approve the plan and the merge' },
  { value: 'autopilot', label: 'Autopilot', note: 'Passes the approvals by itself and tells you' },
];

// ---- models ----

/// A spec in short: "claude:opus" is "opus", "pi:x/y/glm-5" is "glm-5", and
/// "pi" is "pi · glm-5" when it is known what pi takes by itself.
export function modelLabel(spec) {
  if (!spec) return 'Default';
  const [backend, model] = [spec.split(':')[0], spec.split(':').slice(1).join(':')];
  if (model) return model.split('/').pop();
  const { pi_model: own } = store.get().state || {};
  if (backend === 'pi' && own) return `pi · ${own.split('/').pop()}`;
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
      ${chip && html`<${Icon} name="model" size=${15} />`}
      <span>${value ? modelLabel(value) : 'Default'}</span>
      ${!value && fallback && html`<span class="pn-quiet">${modelLabel(fallback)}</span>`}
      <${Icon} name="chevron-down" size=${chip ? 13 : 16} />
    </button>
    ${open && html`<${ModelModal} title=${title} note=${note} value=${value} allowDefault=${allowDefault}
      onPick=${onPick} onClose=${() => setOpen(false)} />`}`;
}

/// A row per phase on the board with the model its agents start on. `value`
/// and `fallback` give a phase's model, and what "Default" means for it.
export function PhaseModelRows({ phases, value, fallback, onPick }) {
  return phases.filter(p => !p.hidden).map(p => html`<${Row} key=${p.key} label=${p.label}
    note=${p.worker ? `Starts ${/^[aeiou]/.test(p.worker) ? 'an' : 'a'} ${p.worker}` : null}>
    <${ModelButton} value=${value(p)} fallback=${fallback(p)} allowDefault title=${`Model for ${p.label}`}
      onPick=${model => onPick(p, model)} />
  <//>`);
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

/// One line of text to give: a new title, a folder. `choices`: values to take
/// with one press instead.
export function TextModal({ title, label, note, value = '', placeholder, confirm = 'Save', choices = [], onSave, onClose }) {
  const [text, setText] = useState(value);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState(null);
  const save = async given => {
    if (busy) return;
    setBusy(true);
    setError(null);
    try {
      await onSave(given.trim());
      onClose();
    } catch (err) {
      setError(err.message);
      setBusy(false);
    }
  };
  return html`<${Modal} title=${title} onClose=${onClose}>
    <form class="pn-form" onSubmit=${e => { e.preventDefault(); save(text); }}>
      ${choices.length > 0 && html`<div class="pn-choices pn-known" role="group" aria-label="Known ones">
        ${choices.map(c => html`<button type="button" class="pn-choice" key=${c} aria-current=${c === value ? 'true' : undefined}
          disabled=${busy} onClick=${() => save(c)}>
          <span class="pn-choice-text"><span>${c.split('/').filter(Boolean).pop()}</span><small>${c}</small></span>
          ${c === value && html`<${Icon} name="check" />`}
        </button>`)}</div>`}
      <label class="pn-field"><span>${label}</span>
        <input class="input" data-autofocus=${choices.length ? undefined : true} value=${text} placeholder=${placeholder} onInput=${e => setText(e.target.value)}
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
