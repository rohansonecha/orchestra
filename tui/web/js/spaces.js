// spaces.js — Spaces: apps on the same machine that open as pages here. Each
// is shown in a frame from its gate (web/gate.rs), on a port of its own.
import { html, useState, useEffect, useLayoutEffect, useRef } from '../vendor/preact-htm.js';
import { del, path, post } from './api.js';
import { navigate, previousRoute, refresh, useStore } from './store.js';
import { Button, EmptyState, Icon, IconButton, Menu, Modal, Spinner, confirmDialog, local, openLayer, timeAgo, toast, usePhone, useTick } from './ui.js';
import { run } from './actions.js';
import { PageHead, SANDBOX, Skeleton, SpaceIcon } from './widgets.js';

const OPENED = 'space-opened';
const PREVIEW_WIDTH = 1280;
const spaceHref = id => `#/space/${encodeURIComponent(id)}`;

export const spaceUrl = space => `${location.protocol}//${location.hostname}:${space.port}/`;
const openTab = space => window.open(spaceUrl(space), '_blank', 'noopener');

export { SpaceIcon };

// ---- when this browser had it open last ----

export const openedAt = id => local.get(OPENED, {})[id] || 0;
export const markOpened = id => local.set(OPENED, { ...local.get(OPENED, {}), [id]: Math.floor(Date.now() / 1000) });

export function openedText(id) {
  const ago = timeAgo(openedAt(id));
  if (!ago) return 'Space';
  return `Space · ${ago === 'now' ? 'just now' : /\d[mhd]$/.test(ago) ? `${ago} ago` : ago}`;
}

// ---- add and remove ----

function NewSpace({ onClose }) {
  const [name, setName] = useState('');
  const [icon, setIcon] = useState('');
  const [address, setAddress] = useState('');
  const [error, setError] = useState(null);
  const [busy, setBusy] = useState(false);
  const ready = name.trim() && address.trim();
  const save = async e => {
    e.preventDefault();
    if (busy || !ready) return;
    setBusy(true);
    setError(null);
    try {
      // `tailscale` can take its time.
      const r = await post('spaces', { name: name.trim(), icon: icon.trim(), address: address.trim() }, { ms: 30000 });
      await refresh();
      onClose();
      navigate(spaceHref(r.id));
      if (r.note) toast(r.note, { ms: 15000 });
    } catch (err) {
      setError(err.message);
      setBusy(false);
    }
  };
  const plain = { autocapitalize: 'off', autocorrect: 'off', spellcheck: false, autocomplete: 'off' };
  return html`<${Modal} title="Create a space" onClose=${onClose}>
    <form class="pn-form" onSubmit=${save}>
      <label class="pn-field"><span>Name</span>
        <input class="input" data-autofocus ...${plain} value=${name} placeholder="Finance" onInput=${e => setName(e.target.value)} /></label>
      <label class="pn-field"><span>Icon <em>optional</em></span>
        <input class="input" ...${plain} value=${icon} placeholder="💰" onInput=${e => setIcon(e.target.value)} />
        <small>One emoji.</small></label>
      <label class="pn-field"><span>Address</span>
        <input class="input mono" ...${plain} inputmode="url" value=${address} placeholder="127.0.0.1:8765" onInput=${e => setAddress(e.target.value)} />
        <small>Where the app runs on this machine. Only people who can sign in to orchestra can open it.</small></label>
      ${error && html`<p class="pn-error" role="alert">${error}</p>`}
      <div class="pn-form-end">
        <${Button} onClick=${onClose}>Cancel<//>
        <${Button} type="submit" kind="primary" busy=${busy} disabled=${busy || !ready}>Create<//>
      </div>
    </form>
  <//>`;
}

export function openNewSpace() {
  openLayer(close => html`<${NewSpace} onClose=${close} />`);
}

/// Remove with a question first; answers whether it is gone.
export async function removeSpace(space) {
  const yes = await confirmDialog({
    title: `Remove “${space.name}” from orchestra?`,
    text: 'The app itself keeps running and keeps its data.',
    confirm: 'Remove', danger: true,
  });
  return yes ? run(async () => ({ message: (await del(path('spaces', space.id))).note || 'Removed' })) : false;
}

// ---- the page of all spaces ----

/// The app's own page, live and small. It takes no clicks: the card does.
function Preview({ space }) {
  const ref = useRef(null);
  useLayoutEffect(() => {
    const el = ref.current;
    const fit = () => el.style.setProperty('--preview', String(el.clientWidth / PREVIEW_WIDTH));
    fit();
    const seen = new ResizeObserver(fit);
    seen.observe(el);
    return () => seen.disconnect();
  }, []);
  return html`<span class="space-preview" aria-hidden="true" ref=${ref}><iframe src=${spaceUrl(space)} sandbox=${SANDBOX}
    referrerpolicy="no-referrer" loading="lazy" tabindex="-1" inert title=""></iframe></span>`;
}

function SpaceCard({ space }) {
  const items = [
    { label: 'Open', icon: 'app', onClick: () => navigate(spaceHref(space.id)) },
    { label: 'Open in a new tab', icon: 'external', onClick: () => openTab(space) },
    { label: 'Remove', icon: 'trash', danger: true, onClick: () => removeSpace(space) },
  ];
  return html`<div class="space-card">
    <a class="space-card-link" href=${spaceHref(space.id)}>
      <${Preview} space=${space} />
      <span class="space-card-row"><${SpaceIcon} space=${space} />
        <span class="space-card-text"><strong>${space.name}</strong><span>${openedText(space.id)}</span></span></span>
    </a>
    <${Menu} title=${space.name} items=${items} trigger=${html`<${IconButton} icon="more" label=${`More for ${space.name}`} />`} />
  </div>`;
}

export function SpacesView() {
  const state = useStore(s => s.state);
  const phone = usePhone();
  useTick(30000); // "5m ago"
  if (!state) return html`<div class="pn-page"><${PageHead} title="Spaces" /><${Skeleton} /></div>`;
  const create = short => html`<${Button} kind="primary" icon="plus" aria-label=${short ? 'Create a space' : undefined}
    onClick=${openNewSpace}>${short ? 'New' : 'Create a space'}<//>`;
  const spaces = [...state.spaces].sort((a, b) => openedAt(b.id) - openedAt(a.id) || a.name.localeCompare(b.name));
  return html`<div class="pn-page">
    <${PageHead} title="Spaces">${create(phone)}<//>
    <div class="pn-scroll"><div class="pn-wide">
      ${spaces.length ? html`<h2 class="space-recent">Recent</h2>
        <div class="space-grid">${spaces.map(s => html`<${SpaceCard} key=${s.id} space=${s} />`)}</div>`
        : html`<${EmptyState} icon="app" title="No spaces yet"
          text="A space is a small app on this machine that opens as a page in orchestra." action=${create(false)} />`}
    </div></div>
  </div>`;
}

// ---- one space, open ----

/// `shown` is false while another page is on screen: the frame stays loaded.
export function SpaceView({ id, shown, before }) {
  const loaded = useStore(s => !!s.state);
  const space = useStore(s => (s.state && s.state.spaces.find(x => x.id === id)) || null);
  const phone = usePhone();
  const [turn, setTurn] = useState(0);
  const [ready, setReady] = useState(null); // the key of the frame that has loaded
  const key = `${id}:${turn}`;
  const there = !!space;
  useEffect(() => {
    if (!shown || !there) return undefined;
    markOpened(id);
    const t = setInterval(() => markOpened(id), 60000);
    return () => clearInterval(t);
  }, [id, shown, there]);
  const reload = () => setTurn(n => n + 1);
  const back = () => {
    if (previousRoute() === '#/spaces') history.back();
    else navigate('#/spaces', { replace: true });
  };
  const items = [
    { label: 'Reload', icon: 'refresh', onClick: reload },
    { label: 'Open in a new tab', icon: 'external', onClick: () => openTab(space) },
  ];
  return html`<section class="art-panel" aria-label=${space ? `Space: ${space.name}` : 'Space'}>
    <header class=${`art-head ${phone ? 'phone' : ''}`}>
      ${phone ? html`<button type="button" class="art-close" onClick=${back}><${Icon} name="chevron-left" />Spaces</button>` : before}
      <div class="art-title space-title">${space && html`${!phone && html`<${SpaceIcon} space=${space} />`}<strong title=${space.name}>${space.name}</strong>`}</div>
      <div class="art-tools">
        ${space && (phone ? html`<${Menu} items=${items} trigger=${html`<${IconButton} icon="more" label="More" />`} />`
          : items.map(i => html`<${IconButton} key=${i.icon} icon=${i.icon} label=${i.label} onClick=${i.onClick} />`))}
      </div>
    </header>
    <div class="art-body"><div class="art-frames">
      ${space && html`<iframe key=${key} src=${spaceUrl(space)} title=${space.name} sandbox=${SANDBOX}
        allow="fullscreen; clipboard-write" referrerpolicy="no-referrer" onLoad=${() => setReady(key)}></iframe>`}
      ${(space ? ready !== key : !loaded) && html`<div class="art-notice"><${Spinner} size=${20} /></div>`}
      ${loaded && !space && html`<${EmptyState} icon="app" title="No such space"
        action=${html`<${Button} onClick=${() => navigate('#/spaces')}>All spaces<//>`} />`}
    </div></div>
  </section>`;
}
