// settings.js — Models, projects, spaces, notifications, and how this browser
// shows the page.
import { html, useEffect, useState } from '../vendor/preact-htm.js';
import { del, get, path, post, put } from './api.js';
import { useStore } from './store.js';
import { Badge, Button, Icon, Toggle, isTouch, timeAgo, toast, useTick } from './ui.js';
import { run } from './actions.js';
import { ModelButton, PageHead, Row, Section, Skeleton, SpaceIcon } from './widgets.js';
import { setTheme, theme } from './prefs.js';
import { deviceId, isIos, support, turnOff, turnOn } from './push.js';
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

const PUSH_NOTE = {
  ok: 'When an orchestrator needs you: an approval, a question or a permission. Also when Orchestra is closed.',
  'ios-browser': 'On iPhone and iPad this works only in the Home Screen app: tap Share, then Add to Home Screen, and open Orchestra from there.',
  'ios-old': 'Needs iOS 16.4 or later.',
  denied: isIos() ? 'Blocked. Allow it in Settings, Notifications, Orchestra.'
    : 'Blocked in this browser. Allow notifications for this address in its site settings.',
  none: 'This browser cannot show notifications for this page.',
};

function lastSent(unix) {
  if (!unix) return 'Nothing sent yet';
  const when = timeAgo(unix);
  return `Last sent ${when === 'now' ? 'just now' : /^\d+[mhd]$/.test(when) ? `${when} ago` : when}`;
}

function Notifications() {
  const connected = useStore(s => s.connected);
  const [push, setPush] = useState(null); // GET push
  const [busy, setBusy] = useState(null); // what is being done: "on", "off", "test", a device's id
  useTick();
  const load = () => get('push').then(setPush, () => {}); // asked again with the next connection
  useEffect(() => { load(); }, [connected]);
  const me = deviceId();
  const can = support();
  const devices = push ? push.devices : [];
  const on = push ? devices.some(d => d.id === me) : !!me;
  // Nothing may be awaited before `job`: see turnOn.
  const act = async (what, job) => {
    setBusy(what);
    try {
      const text = await job();
      if (text) toast(text);
    } catch (e) {
      toast(e.message, { ms: 5000 });
    }
    await load();
    setBusy(null);
  };
  const change = v => act(v ? 'on' : 'off', async () => {
    if (!v) { await turnOff(); return null; }
    return await turnOn(push.key) ? null : 'Notifications were not allowed';
  });
  const test = () => act('test', async () => { await post(path('push', 'devices', me, 'test')); return 'Sent'; });
  const remove = d => act(d.id, async () => { await (d.id === me ? turnOff() : del(path('push', 'devices', d.id))); });
  return html`<${Section} title="Notifications">
    <${Row} label="Notifications on this device" note=${PUSH_NOTE[can]}>
      <${Toggle} label="Notifications on this device" checked=${busy === 'on' || (on && busy !== 'off')}
        disabled=${can !== 'ok' || !push || !!busy} onChange=${change} />
    <//>
    ${on && can === 'ok' && push && html`<${Row} label="Send a test" note="To this device">
      <${Button} size="small" busy=${busy === 'test'} disabled=${!!busy} onClick=${test}>Send a test<//><//>`}
    ${devices.map(d => html`<${Row} key=${d.id} note=${d.error ? html`<span class="pn-bad">${d.error}</span>` : lastSent(d.sent_at)}
      label=${html`${d.name}${d.id === me && html` <${Badge}>This device<//>`}`}>
      <${Button} size="small" kind="danger" busy=${busy === d.id} disabled=${!!busy} aria-label=${`Remove ${d.name}`} onClick=${() => remove(d)}>Remove<//><//>`)}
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
      <//>

      <${Notifications} />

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
