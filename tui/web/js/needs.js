// needs.js — "Needs you": the list in the sidebar, and its page, which a
// notification about several things opens.
import { html } from '../vendor/preact-htm.js';
import { needsRohan, useStore } from './store.js';
import { cx } from './ui.js';
import { PageHead, Skeleton } from './widgets.js';

/** `needs`: from `needsRohan`. `chatId`: the chat on screen. */
export const NeedsList = ({ needs, chatId }) => needs.map(n => html`<a key=${n.id} class=${cx('want', n.kind, n.chat && n.chat.id === chatId && 'active')} href=${n.href} data-chat=${n.chat ? n.chat.id : undefined} draggable=${false} title=${`${n.title}\n${n.why}`}>
  <span class="want-title">${n.title}</span><span class="want-why">${n.why}</span></a>`);

export function NeedsView() {
  const state = useStore(s => s.state);
  const needs = needsRohan(state);
  return html`<div class="pn-page">
    <${PageHead} title="Needs you" />
    ${!state ? html`<${Skeleton} />` : html`<div class="pn-scroll"><div class="pn-narrow">
      ${needs.length ? html`<div class="wants-page"><${NeedsList} needs=${needs} /></div>`
        : html`<p class="wants-none">Nothing needs you now.</p>`}
    </div></div>`}
  </div>`;
}
