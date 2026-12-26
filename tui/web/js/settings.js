// settings.js — Models, projects, spaces, and how this browser shows the page.
import { html, useState } from '../vendor/preact-htm.js';
import { path, put } from './api.js';
import { useStore } from './store.js';
import { Button, Icon, Toggle, isTouch } from './ui.js';
import { run } from './actions.js';
import { ModelButton, PageHead, Row, Section, Skeleton, SpaceIcon } from './widgets.js';
import { notifyOn, notifyState, setNotify, setTheme, theme } from './prefs.js';
import { openNewProject } from './project.js';
import { openNewSpace, removeSpace } from './spaces.js';

const THEMES = [['system', 'System'], ['light', 'Light'], ['dark', 'Dark']];
const MAC = /Mac|iP(hone|ad)/.test(navigator.platform);
const MOD = MAC ? '⌘' : 'Ctrl';
const SHORTCUTS = [
  [[MOD, 'K'], 'Search chats, tasks, projects and spaces'],
  [[MOD, 'B'], 'Show or hide the sidebar'],
  [['Enter'], 'Send'],
  [['Shift', 'Enter'], 'New line'],
  [['Esc'], 'Close a dialog or menu'],
];

const NOTIFY_NOTE = {
  ios: 'iPhone and iPad do not let this page notify you.',
  none: 'This browser cannot show notifications for this page.',
  denied: 'Blocked in this browser. Allow notifications for this address in its settings first.',
};

function Notifications() {
  const [on, setOn] = useState(notifyOn);
  const [state, setState] = useState(notifyState);
  const can = state === 'default' || state === 'granted';
  return html`<${Row} label="Notifications" note=${NOTIFY_NOTE[state] || 'When something needs you, while this page is open in a tab you are not looking at.'}>
    <${Toggle} label="Notifications" checked=${on} disabled=${!can}
      onChange=${async v => { setOn(await setNotify(v)); setState(notifyState()); }} />
  <//>`;
}

function Theme() {
  const [now, set] = useState(theme);
  return html`<${Row} label="Theme" note="On this device">
    <div class="pn-segments" role="radiogroup" aria-label="Theme">
      ${THEMES.map(([key, label]) => html`<button type="button" role="radio" key=${key} aria-checked=${now === key}
        onClick=${() => { setTheme(key); set(key); }}>${label}</button>`)}
    </div>
  <//>`;
}

export function SettingsView() {
  const state = useStore(s => s.state);
  if (!state) return html`<div class="pn-page"><${PageHead} title="Settings" /><${Skeleton} /></div>`;
  return html`<div class="pn-page">
    <${PageHead} title="Settings" />
    <div class="pn-scroll"><div class="pn-narrow">
      <${Section} title="Models" note="What new agents start on. A task or a chat can have its own model.">
        <${Row} label="Default" note="Used where nothing else is set">
          <${ModelButton} value=${state.default_model} title="Default model"
            onPick=${model => run(() => put('default-model', { model }), 'Default model changed')} />
        <//>
        ${state.phases.filter(p => !p.hidden).map(p => html`<${Row} key=${p.key} label=${p.label}
          note=${p.worker ? `Starts ${/^[aeiou]/.test(p.worker) ? 'an' : 'a'} ${p.worker}` : null}>
          <${ModelButton} value=${p.model} fallback=${state.default_model} allowDefault title=${`Model for ${p.label}`}
            onPick=${model => run(() => put(`${path('phases', p.key)}/model`, { model }), `Model for ${p.label} changed`)} />
        <//>`)}
      <//>

      <${Section} title="Projects" action=${html`<${Button} size="small" onClick=${() => openNewProject()}>New project<//>`}>
        ${state.projects.map(p => {
          const open = state.tasks.filter(t => t.project === p.name && !hiddenPhase(state, t.phase)).length;
          return html`<a class="pn-row link" key=${p.name} href=${`#/project/${encodeURIComponent(p.name)}`}>
            <div class="pn-row-text"><span class="pn-row-label">${p.name}</span>
              <span class="pn-row-note">${p.repo || 'No repository set'}</span></div>
            <div class="pn-row-control pn-quiet">${open ? `${open} open` : ''}<${Icon} name="chevron-right" /></div></a>`;
        })}
      <//>

      <${Section} title="Spaces" note="Apps on this machine that open as pages in orchestra."
        action=${html`<${Button} size="small" onClick=${openNewSpace}>Create a space<//>`}>
        ${state.spaces.length ? state.spaces.map(s => html`<${Row} key=${s.id} note=${s.address}
          label=${html`<span class="space-label"><${SpaceIcon} space=${s} />${s.name}</span>`}>
          <${Button} size="small" kind="danger" aria-label=${`Remove ${s.name}`} onClick=${() => removeSpace(s)}>Remove<//><//>`)
          : html`<p class="pn-none">None yet</p>`}
      <//>

      <${Section} title="This browser">
        <${Theme} />
        <${Notifications} />
      <//>

      ${!isTouch() && html`<${Section} title="Keyboard">
        ${SHORTCUTS.map(([keys, what]) => html`<${Row} key=${what} label=${what}>
          <span class="pn-keys">${keys.map(k => html`<kbd key=${k}>${k}</kbd>`)}</span><//>`)}
      <//>`}

      <${Section} title="Account">
        <${Row} label="Signed in as"><span class="pn-quiet pn-break">${state.user || 'this browser’s token'}</span><//>
        <${Row} label="Machine"><span class="pn-quiet pn-break">${state.host}</span><//>
        <a class="pn-row link" href="classic"><div class="pn-row-text"><span class="pn-row-label">Old phone page</span>
          <span class="pn-row-note">If something here does not work</span></div>
          <div class="pn-row-control pn-quiet"><${Icon} name="external" /></div></a>
      <//>
    </div></div>
  </div>`;
}

const hiddenPhase = (state, key) => (state.phases.find(p => p.key === key) || {}).hidden;
