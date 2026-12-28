// newtask.js — A new task, or a message to a project's orchestrator.
import { html, useEffect, useState } from '../vendor/preact-htm.js';
import { post } from './api.js';
import { navigate, refresh, useRoute, useStore } from './store.js';
import { Icon, Menu, local, toast } from './ui.js';
import { ComposerBox, drafts } from './composer.js';
import { messageId, phaseModel, startsAs } from './boardlogic.js';
import { openNewProject } from './project.js';
import { MODES, ModelButton, Skeleton, TextModal } from './widgets.js';

const PICKS = 'new.picks';
const SENT = 'new.sent';
const uuid = () => (crypto.randomUUID ? crypto.randomUUID()
  : `${Date.now()}-${Math.random().toString(36).slice(2, 12)}`);

/// What is chosen under the text. Kept like the draft; what the link to this
/// page asks for goes first.
function usePicks(state, asked) {
  const route = useRoute();
  // A text that was not sent stays addressed to whom it was written; without
  // one, New task means a task. Choices that belong to a project do not go
  // along to another one.
  const visit = old => ({
    ...old, ...(!drafts.has('new') && { lead: false }),
    ...(asked.project && asked.project !== old.project && { repo: null, mode: null }), ...asked,
  });
  const [picks, setPicks] = useState(() => visit(local.get(PICKS) || {}));
  const change = f => setPicks(old => {
    const next = f(old);
    local.set(PICKS, next);
    return next;
  });
  // Every visit, also of the address that is open already.
  useEffect(() => change(visit), [route]);
  const set = more => change(old => ({ ...old, ...more }));
  // A kept choice can be gone by now.
  const project = state && (state.projects.find(p => p.name === picks.project) || state.projects[0]);
  const open = state ? state.phases.filter(p => !p.hidden) : [];
  const phase = open.find(p => p.key === picks.phase) || open.find(p => p.key === 'plan') || open[0];
  return [{ ...picks, project, phase }, set];
}

const Chip = ({ icon, label, title, items }) => html`<${Menu} title=${title} items=${items}
  trigger=${html`<button type="button" class="pn-chip" title=${title}>
    <${Icon} name=${icon} size=${15} /><span>${label}</span><${Icon} name="chevron-down" size=${13} /></button>`} />`;

export function NewTaskView({ project: named }) {
  const route = useRoute();
  const { phase: phaseKey, to, project = named } = route.query;
  // A new link starts anew: its choices win over the kept ones.
  return html`<${NewTask} key=${JSON.stringify([project, phaseKey, to])}
    asked=${{ ...(project && { project }), ...(phaseKey && { phase: phaseKey }), ...((to || phaseKey) && { lead: to === 'lead' }) }} />`;
}

function NewTask({ asked }) {
  const state = useStore(s => s.state);
  const [picks, set] = usePicks(state, asked);
  const [askRepo, setAskRepo] = useState(false);
  if (!state) return html`<div class="pn-page"><${Skeleton} /></div>`;
  const { project, phase, lead } = picks;
  const mode = picks.mode || project.mode;
  const repo = picks.repo || project.repo;

  const send = async ({ text, parts, images }) => {
    const here = location.hash;
    const body = { project: project.name, text, parts, images };
    if (!lead) {
      Object.assign(body, { phase: phase.key, mode });
      if (picks.model) body.model = picks.model;
      if (picks.repo) body.repo = picks.repo;
    }
    const sent = messageId(local.get(SENT), JSON.stringify([lead, body]), uuid);
    local.set(SENT, sent);
    // A slow git fetch can take 30 s before the task starts.
    const r = await post(lead ? 'lead' : 'tasks', { ...body, msg_id: sent.id }, lead ? undefined : { ms: 60000 });
    local.set(SENT, null);
    // The next task is planned again, also after a question.
    set({ phase: null, repo: null, model: null, mode: null, lead: false });
    // The chat must be known before its page opens.
    await refresh();
    const chat = `#/chat/${encodeURIComponent(r.chat_id)}`;
    // Not when Rohan reads or writes elsewhere by now.
    if (location.hash === here) navigate(chat);
    else toast(lead ? 'Sent to the orchestrator' : 'Task started', { action: { label: 'Open', onClick: () => navigate(chat) } });
  };

  // Choices that belong to a project do not go along to another one.
  const projects = state.projects.map(p => ({
    label: p.name, note: p.repo, checked: p.name === project.name,
    onClick: () => set({ project: p.name, repo: null, mode: null }),
  }));
  projects.push({ divider: true }, { label: 'New project…', icon: 'plus',
    onClick: () => openNewProject(name => set({ project: name, repo: null, mode: null })) });
  const phases = state.phases.filter(p => !p.hidden).map(p => ({
    label: p.label, note: p.worker ? `Starts as the ${p.worker}` : null, checked: p.key === phase.key,
    onClick: () => set({ phase: p.key }),
  }));
  const modes = MODES.map(m => ({ ...m, checked: m.value === mode, onClick: () => set({ mode: m.value }) }));

  return html`<div class="pn-page new-page"><div class="pn-scroll"><div class="new-in">
    <h1>${lead ? html`Message the <em>${project.name}</em> orchestrator` : 'What should we work on?'}</h1>
    <div class="pn-segments" role="radiogroup" aria-label="Send to">
      <button type="button" role="radio" aria-checked=${!lead} onClick=${() => set({ lead: false })}>New task</button>
      <button type="button" role="radio" aria-checked=${!!lead} onClick=${() => set({ lead: true })}>Orchestrator</button>
    </div>
    <${ComposerBox} draftKey="new" autofocus onSend=${send}
      placeholder=${lead ? 'Ask, or hand over some work…' : 'Describe the task…'} />
    <div class="new-chips">
      <${Chip} icon="folder" title="Project" label=${project.name} items=${projects} />
      ${!lead && html`
        <${Chip} icon="board" title="Phase it starts in" label=${phase.label} items=${phases} />
        <${ModelButton} chip value=${picks.model || null} fallback=${phaseModel(state, project, phase)} allowDefault
          title="Model of this task" note="Default is the model set for its phase."
          onPick=${model => set({ model })} />
        <${Chip} icon="mode" title="Mode" label=${MODES.find(m => m.value === mode).label} items=${modes} />
        <button type="button" class="pn-chip" title=${repo || 'No repository: choose one'} onClick=${() => setAskRepo(true)}>
          <${Icon} name="terminal" size=${15} /><span>${repo ? repo.split('/').filter(Boolean).pop() : 'Choose repository'}</span></button>`}
    </div>
    <p class="new-note">${lead
      ? 'It knows the project, answers questions and starts tasks for you.'
      : startsAs(phase, mode)}</p>
    ${askRepo && html`<${TextModal} title="Repository of this task" label=${state.repos?.length ? 'Or another folder on this machine' : 'Folder on this machine'} value=${repo || ''} choices=${state.repos}
      placeholder="~/code/website" note="Empty: the project’s own folder." confirm="Use it" onClose=${() => setAskRepo(false)}
      onSave=${async v => set({ repo: v && v !== project.repo ? v : null })} />`}
  </div></div></div>`;
}
