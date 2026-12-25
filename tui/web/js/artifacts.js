// artifacts.js — Pages and apps the agents published: the viewer and the
// gallery. The shell owns the split pane on a laptop and the layer on a phone.
import { html, useState, useEffect, useRef } from '../vendor/preact-htm.js';
import { del, path, request } from './api.js';
import { artifactById, chatById, navigate, taskById, useStore } from './store.js';
import { Button, EmptyState, Icon, IconButton, Menu, Spinner, confirmDialog, timeAgo, usePhone } from './ui.js';
import { run } from './actions.js';
import { PageHead, Skeleton, copyText } from './widgets.js';

const SANDBOX = 'allow-scripts allow-same-origin allow-forms allow-popups '
  + 'allow-popups-to-escape-sandbox allow-modals allow-downloads';
const kindLabel = a => (a.kind === 'app' ? 'App' : 'Page');
const link = id => new URL(`a/${encodeURIComponent(id)}`, location.href.split('#')[0]).href;

/// Delete with a question first; answers whether it is gone.
export async function deleteArtifact(a) {
  const yes = await confirmDialog({
    title: `Delete “${a.title}”?`,
    text: 'Its page stops working and its Sailbox ends. The agent’s own files stay.',
    confirm: 'Delete', danger: true,
  });
  return yes ? run(() => del(path('artifacts', a.id)), 'Deleted') : false;
}

/// Its address. Starting its box again can take 20 s, longer than other requests may.
const openArtifact = id => request(`api/v2/${path('artifacts', id)}/open`, {
  method: 'POST', headers: { 'Content-Type': 'application/json' }, body: '{}', ms: 30000,
});

/// The frames of the viewer. A new version loads behind the one shown, so the
/// panel never flashes. `opening` is null when nothing is being fetched.
function useFrames(a, id) {
  const [frames, setFrames] = useState([]); // [{key, url, ready}], the last is the newest
  const [error, setError] = useState(null);
  const [turn, setTurn] = useState(0);
  const version = a ? a.version : 0;
  const live = !!a && a.status === 'live';
  const nr = useRef(0);
  const shownId = useRef(id);
  useEffect(() => {
    if (shownId.current !== id) { shownId.current = id; setFrames([]); }
    setError(null);
    if (!live) return;
    let on = true;
    openArtifact(id).then(
      d => {
        // Without an address its box still starts: the state says when it is live.
        if (!on || !d.url) return;
        const key = ++nr.current;
        setFrames(f => [...f.filter(x => x.ready).slice(-1), { key, url: d.url, ready: false }]);
      },
      e => { if (on) setError(e.message); });
    return () => { on = false; };
  }, [id, version, live, turn]);
  const loaded = key => setFrames(f => f.filter(x => x.key >= key).map(x => (x.key === key ? { ...x, ready: true } : x)));
  return { frames, error, loaded, reload: () => setTurn(t => t + 1) };
}

/// True once `on` lasted `ms`.
function useSlow(on, ms) {
  const [slow, setSlow] = useState(false);
  useEffect(() => {
    setSlow(false);
    if (!on) return;
    const t = setTimeout(() => setSlow(true), ms);
    return () => clearTimeout(t);
  }, [on, ms]);
  return slow;
}

const Notice = ({ icon, title, children, action }) => html`<div class="art-notice">
  <div class="art-notice-in">
    ${icon === 'spinner' ? html`<${Spinner} />` : html`<span class="art-notice-icon"><${Icon} name=${icon} /></span>`}
    <strong>${title}</strong>
    ${children && html`<p>${children}</p>`}
    ${action}
  </div></div>`;

export function ArtifactPanel({ id, onClose }) {
  const loaded = useStore(s => !!s.state);
  const live = useStore(s => artifactById(s.state, id));
  const chat = useStore(s => live && chatById(s.state, live.chat_id));
  const task = useStore(s => live && taskById(s.state, live.task_id));
  const phone = usePhone();
  // An ended artifact leaves the state; its title stays on the panel.
  const last = useRef(null);
  if (live) last.current = live;
  const a = live || (last.current && last.current.id === id ? last.current : null);
  const { frames, error, loaded: frameLoaded, reload } = useFrames(live, id);
  const shown = frames.some(f => f.ready);
  const busy = !!live && live.status === 'live' && !error && !shown;
  const slow = useSlow(busy, 2500);

  const title = a ? a.title : 'Artifact';
  const from = task ? task.title : chat ? chat.title || chat.name : '';
  const copy = () => copyText(link(id), 'Link copied');
  const open = () => window.open(link(id), '_blank', 'noopener');
  const remove = async () => { if (await deleteArtifact(live)) onClose(); };

  let notice = null;
  if (loaded && !live) {
    notice = html`<${Notice} icon="artifact" title="This artifact has ended">
      Artifacts end when their task is done or deleted. Ask the agent to publish it again if you need it.<//>`;
  } else if (live && live.status === 'publishing' && !shown) {
    notice = html`<${Notice} icon="spinner" title="Publishing…">The agent is putting this ${kindLabel(live).toLowerCase()} on its own Sailbox.<//>`;
  } else if (live && live.status === 'error' && !shown) {
    notice = html`<${Notice} icon="warning" title="Publishing failed"
      action=${chat && html`<${Button} onClick=${() => { onClose(); navigate(`#/chat/${chat.id}`); }}>Open the chat<//>`}>
      ${live.error || 'The agent can try again.'}<//>`;
  } else if (error && !shown) {
    notice = html`<${Notice} icon="warning" title="Could not open it" action=${html`<${Button} onClick=${reload}>Try again<//>`}>${error}<//>`;
  } else if (!loaded || busy) {
    notice = html`<${Notice} icon="spinner" title=${slow ? 'Waking up…' : 'Loading…'}>
      ${slow ? 'It sleeps while nobody looks at it. This takes a few seconds.' : null}<//>`;
  }

  const items = [
    { label: 'Reload', icon: 'refresh', onClick: reload },
    { label: 'Open in a new tab', icon: 'external', onClick: open },
    { label: 'Copy link', icon: 'link', onClick: copy },
    live && { label: 'Delete', icon: 'trash', danger: true, onClick: remove },
  ].filter(Boolean);

  return html`<section class="art-panel" aria-label=${`Artifact: ${title}`}>
    <header class=${`art-head ${phone ? 'phone' : ''}`}>
      ${phone && html`<button type="button" class="art-close" onClick=${onClose}><${Icon} name="chevron-left" />Chat</button>`}
      <div class="art-title">
        <strong title=${title}>${title}</strong>
        ${!phone && from && html`<span title=${from}>${a.project ? `${a.project} · ` : ''}${from}</span>`}
      </div>
      <div class="art-tools">
        ${phone ? null : html`
          <${IconButton} icon="refresh" label="Reload" disabled=${!live} onClick=${reload} />
          <${IconButton} icon="external" label="Open in a new tab" disabled=${!live} onClick=${open} />
          <${IconButton} icon="link" label="Copy link" disabled=${!live} onClick=${copy} />
          <${IconButton} icon="close" label="Close" onClick=${onClose} />`}
        ${phone && live && html`<${Menu} items=${items} trigger=${html`<${IconButton} icon="more" label="More" />`} />`}
      </div>
    </header>
    <div class="art-body">
      ${live && live.status === 'error' && shown && html`<div class="art-stale">The last publish failed. This is the version before it.</div>`}
      <div class="art-frames">
        ${frames.map(f => html`<iframe key=${f.key} src=${f.url} title=${title} sandbox=${SANDBOX}
          allow="fullscreen; clipboard-write" referrerpolicy="no-referrer"
          class=${f.ready ? '' : 'loading'} onLoad=${() => frameLoaded(f.key)}></iframe>`)}
        ${notice}
      </div>
    </div>
  </section>`;
}

// ---- the gallery ----

export function ArtifactCard({ artifact: a, chat, showProject }) {
  const meta = [showProject && a.project, a.version > 1 && `Version ${a.version}`, timeAgo(a.updated_at)].filter(Boolean);
  const items = [
    { label: 'Open', icon: 'artifact', onClick: () => navigate(`#/artifact/${a.id}`) },
    { label: 'Open in a new tab', icon: 'external', onClick: () => window.open(link(a.id), '_blank', 'noopener') },
    { label: 'Copy link', icon: 'link', onClick: () => copyText(link(a.id), 'Link copied') },
    chat && { label: 'Go to the chat', icon: 'chat', onClick: () => navigate(`#/chat/${chat.id}`) },
    { label: 'Delete', icon: 'trash', danger: true, onClick: () => deleteArtifact(a) },
  ].filter(Boolean);
  return html`<div class="art-card">
    <a class="art-card-link" href=${`#/artifact/${encodeURIComponent(a.id)}`}>
      <span class=${`art-thumb ${a.kind}`} aria-hidden="true">
        <span class="art-window"><i></i><i></i><i></i></span>
        ${a.status === 'publishing' ? html`<${Spinner} />` : html`<${Icon} name=${a.status === 'error' ? 'warning' : a.kind === 'app' ? 'app' : 'page'} />`}
      </span>
      <span class="art-card-text">
        <strong>${a.title}</strong>
        <span>${a.status === 'error' ? html`<em class="pn-bad">Publishing failed</em>`
          : a.status === 'publishing' ? 'Publishing…' : [kindLabel(a), ...meta].join(' · ')}</span>
      </span>
    </a>
    <${Menu} items=${items} trigger=${html`<${IconButton} icon="more" label=${`More for ${a.title}`} />`} />
  </div>`;
}

/// The artifacts by the task they belong to, the latest group first.
export function groupArtifacts(state) {
  const groups = new Map();
  for (const a of [...state.artifacts].sort((x, y) => y.updated_at - x.updated_at)) {
    const task = taskById(state, a.task_id);
    const chat = chatById(state, a.chat_id);
    const key = task ? task.id : `chat:${a.chat_id}`;
    if (!groups.has(key)) {
      groups.set(key, {
        key, chat, project: a.project, items: [],
        title: task ? task.title : chat ? chat.title || chat.name : 'No task',
        chatId: task ? task.chats[0] : chat && chat.id,
      });
    }
    groups.get(key).items.push({ artifact: a, chat });
  }
  return [...groups.values()];
}

export function ArtifactsView() {
  const state = useStore(s => s.state);
  if (!state) return html`<div class="pn-page"><${PageHead} title="Artifacts" /><${Skeleton} /></div>`;
  const groups = groupArtifacts(state);
  return html`<div class="pn-page">
    <${PageHead} title="Artifacts" />
    <div class="pn-scroll"><div class="pn-wide">
      ${!groups.length && html`<${EmptyState} icon="artifact" title="No artifacts yet"
        text="When an agent makes a page, a chart or a small app for you, it shows up here and opens beside the chat." />`}
      ${groups.map(g => html`<section class="art-group" key=${g.key}>
        <h2><span class="art-group-project">${g.project}</span>
          ${g.chatId ? html`<a href=${`#/chat/${g.chatId}`}>${g.title}</a>` : g.title}</h2>
        <div class="art-grid">${g.items.map(x => html`<${ArtifactCard} key=${x.artifact.id} ...${x} />`)}</div>
      </section>`)}
    </div></div>
  </div>`;
}
