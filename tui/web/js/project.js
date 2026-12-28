// project.js — One project: its folder, its mode, its orchestrator, its work.
import { html, useState } from '../vendor/preact-htm.js';
import { patch, path, post, put } from './api.js';
import { artifactById, chatById, navigate, projectTasks, refresh, useStore } from './store.js';
import { Button, EmptyState, Icon, Modal, StatusDot, openLayer, timeAgo, toast } from './ui.js';
import { deleteAsking, deleteChat, run } from './actions.js';
import { MODES, PageHead, PhaseModelRows, Row, Section, Skeleton, TextModal } from './widgets.js';
import { ArtifactCard } from './artifacts.js';

const enc = encodeURIComponent;

function NewProject({ onClose, onMade }) {
  const [name, setName] = useState('');
  const [repo, setRepo] = useState('');
  const [error, setError] = useState(null);
  const [busy, setBusy] = useState(false);
  const save = async e => {
    e.preventDefault();
    if (busy || !name.trim()) return;
    setBusy(true);
    setError(null);
    try {
      const r = await post('projects', { name: name.trim(), repo: repo.trim() || undefined });
      onClose();
      toast(`Project ${r.name} created`);
      await refresh();
      if (onMade) onMade(r.name);
      else navigate(`#/project/${enc(r.name)}`);
    } catch (err) {
      setError(err.message);
      setBusy(false);
    }
  };
  const plain = { autocapitalize: 'off', autocorrect: 'off', spellcheck: false, autocomplete: 'off' };
  return html`<${Modal} title="New project" onClose=${onClose}>
    <form class="pn-form" onSubmit=${save}>
      <label class="pn-field"><span>Name</span>
        <input class="input" data-autofocus ...${plain} value=${name} placeholder="website" onInput=${e => setName(e.target.value)} /></label>
      <label class="pn-field"><span>Repository <em>optional</em></span>
        <input class="input mono" ...${plain} value=${repo} placeholder="~/code/website" onInput=${e => setRepo(e.target.value)} />
        <small>The folder on this machine where its agents work.</small></label>
      ${error && html`<p class="pn-error" role="alert">${error}</p>`}
      <div class="pn-form-end">
        <${Button} onClick=${onClose}>Cancel<//>
        <${Button} type="submit" kind="primary" busy=${busy} disabled=${busy || !name.trim()}>Create<//>
      </div>
    </form>
  <//>`;
}

/// Ask for a new project, from anywhere on the page. `onMade` gets its name;
/// without it, the project's page opens.
export function openNewProject(onMade) {
  openLayer(close => html`<${NewProject} onClose=${close} onMade=${onMade} />`);
}

function TaskRow({ state, task }) {
  const phase = state.phases.find(p => p.key === task.phase);
  const chat = task.chats[0];
  return html`<a class="pn-row link" href=${chat ? `#/chat/${enc(chat)}` : `#/board/${enc(task.project)}`}>
    <${StatusDot} status=${task.status} />
    <div class="pn-row-text"><span class="pn-row-label">${task.title}</span></div>
    <div class="pn-row-control pn-quiet">${phase ? phase.label : task.phase}<time>${timeAgo(task.updated_at)}</time></div></a>`;
}

export function ProjectView({ name }) {
  const state = useStore(s => s.state);
  const [dialog, setDialog] = useState(null);
  const [all, setAll] = useState(false);
  if (!state) return html`<div class="pn-page"><${PageHead} title=${name} /><${Skeleton} /></div>`;
  const project = state.projects.find(p => p.name === name);
  if (!project) {
    return html`<div class="pn-page"><${PageHead} title=${name} />
      <${EmptyState} icon="folder" title="No such project" text="It was renamed or deleted."
        action=${html`<${Button} onClick=${() => navigate('#/settings')}>All projects<//>`} /></div>`;
  }
  const fixed = name === 'default';
  const lead = project.lead && chatById(state, project.lead);
  const hidden = new Set(state.phases.filter(p => p.hidden).map(p => p.key));
  const tasks = [...projectTasks(state, name)].sort((a, b) => b.updated_at - a.updated_at);
  const open = tasks.filter(t => !hidden.has(t.phase));
  const done = tasks.filter(t => hidden.has(t.phase));
  const artifacts = state.artifacts.filter(a => a.project === name);
  const save = (body, text) => run(() => patch(path('projects', name), body), text);
  const remove = async () => {
    const gone = await deleteAsking(path('projects', name), {
      title: `Delete the project ${name}?`,
      text: 'Its finished tasks move to the default project. The folder on disk stays.',
    });
    if (gone) navigate('#/settings', { replace: true });
  };

  return html`<div class="pn-page">
    <${PageHead} title=${name}>
      <${Button} size="small" onClick=${() => navigate(`#/board/${enc(name)}`)}>Board<//>
      <${Button} size="small" kind="primary" onClick=${() => navigate(`#/new?project=${enc(name)}`)}>New task<//>
    <//>
    <div class="pn-scroll"><div class="pn-narrow">
      <${Section} title="Orchestrator">
        ${lead ? html`<a class="pn-row link" href=${`#/chat/${enc(lead.id)}`}>
            <${StatusDot} status=${lead.status} />
            <div class="pn-row-text"><span class="pn-row-label">${lead.title || lead.name}</span>
              <span class="pn-row-note">${lead.model_label} · ${timeAgo(lead.last_activity)}</span></div>
            <div class="pn-row-control pn-quiet"><${Icon} name="chevron-right" /></div></a>
          <${Row} label="Forget it" note="Stops it. The next message starts a new one with an empty memory.">
            <${Button} size="small" kind="danger" onClick=${() => deleteChat(lead)}>Forget<//><//>`
          : html`<${Row} label="Not running" note="Your first message starts it.">
            <${Button} size="small" onClick=${() => navigate(`#/new?project=${enc(name)}&to=lead`)}>Message it<//><//>`}
      <//>

      <${Section} title="Settings">
        <${Row} label="Repository" note=${html`<span class="pn-break">${project.repo || 'None: its agents work in the home folder'}</span>`}>
          <${Button} size="small" onClick=${() => setDialog('repo')}>${project.repo ? 'Change' : 'Set'}<//><//>
        <${Row} stack label="Mode of new tasks" note=${project.mode === 'autopilot'
          ? 'Agents pass the approvals by themselves and tell you.' : 'You approve the plan and the merge.'}>
          <div class="pn-segments" role="radiogroup" aria-label="Mode of new tasks">
            ${MODES.map(({ value: mode, label }) => html`<button type="button" role="radio" key=${mode} aria-checked=${project.mode === mode}
              onClick=${() => project.mode !== mode && save({ mode }, 'Mode changed')}>${label}</button>`)}
          </div><//>
        ${!fixed && html`<${Row} label="Name" note=${name}><${Button} size="small" onClick=${() => setDialog('name')}>Rename<//><//>`}
      <//>

      <${Section} title="Models" note="What new agents of this project start on; its orchestrator uses Plan’s. Default is the model in Settings.">
        <${PhaseModelRows} phases=${state.phases} value=${p => project.models[p.key]} fallback=${p => p.model || state.default_model}
          onPick=${(p, model) => run(() => put(path('projects', name, 'phases', p.key, 'model'), { model }), `Model for ${p.label} changed`)} />
      <//>

      <${Section} title="Open tasks">
        ${open.length ? open.map(t => html`<${TaskRow} key=${t.id} state=${state} task=${t} />`)
          : html`<p class="pn-none">Nothing open</p>`}
        ${done.length > 0 && html`<button type="button" class="pn-row link" aria-expanded=${all} onClick=${() => setAll(!all)}>
          <div class="pn-row-text pn-quiet">${all ? 'Hide' : 'Show'} ${done.length} finished</div>
          <div class="pn-row-control pn-quiet"><${Icon} name="chevron-down" class=${all ? 'pn-up' : ''} /></div></button>
          ${all && done.map(t => html`<${TaskRow} key=${t.id} state=${state} task=${t} />`)}`}
      <//>

      ${artifacts.length > 0 && html`<section class="pn-section"><div class="pn-section-head"><h2>Artifacts</h2></div>
        <div class="art-grid">${artifacts.map(a => html`<${ArtifactCard} key=${a.id} artifact=${artifactById(state, a.id)} chat=${chatById(state, a.chat_id)} />`)}</div></section>`}

      ${!fixed && html`<${Section} title="Delete">
        <${Row} label="Delete this project" note=${open.length ? 'Finish, move or delete its open tasks first.' : 'Its finished tasks move to default.'}>
          <${Button} size="small" kind="danger" disabled=${open.length > 0} onClick=${remove}>Delete<//><//>
      <//>`}
    </div></div>
    ${dialog === 'repo' && html`<${TextModal} title="Repository" label=${state.repos?.length ? 'Or another folder on this machine' : 'Folder on this machine'} value=${project.repo || ''} choices=${state.repos}
      placeholder="~/code/website" note="Agents that already run stay where they are." onClose=${() => setDialog(null)}
      onSave=${async repo => { await patch(path('projects', name), { repo }); toast('Repository changed'); }} />`}
    ${dialog === 'name' && html`<${TextModal} title="Rename project" label="Name" value=${name} confirm="Rename" onClose=${() => setDialog(null)}
      onSave=${async next => {
        if (!next || next === name) return;
        const r = await patch(path('projects', name), { name: next });
        navigate(`#/project/${enc(r.name || next)}`, { replace: true });
      }} />`}
  </div>`;
}
