// thread.js — The messages of a chat. Every item is drawn again only when it
// changed: store.js keeps unchanged items the same object.
import { html, useEffect, useLayoutEffect, useRef, useState } from '../vendor/preact-htm.js';
import { Markdown, docLink } from './md.js';
import { Icon, IconButton, Modal, Spinner, copyText, cx, memo, toast } from './ui.js';
import { outbox as outboxAct, path, post } from './api.js';
import { run } from './actions.js';

// ---- user messages ----

const IMAGE = /\[Attached image: [^\]\n]*\/\.orchestra\/uploads\/[\w-]+\.jpg\]\n?/g;
const LINKS = /((?:~|\/[\w.\-]+)*\/\.orchestra\/tasks\/[0-9A-Za-z\-]+\/(?:plan|impl-plan|test-plan|review)\.md|https?:\/\/[^\s<>"']*[^\s<>"'.,;:!?)\]])/g;
const FOLD_LINES = 14;
const FOLD_CHARS = 1200;

/** A user's text as it was written, with its links. */
export function linked(text) {
  return text.split(LINKS).map((s, i) => {
    if (i % 2 === 0) return s;
    const doc = docLink(s);
    return doc ? html`<a href=${doc}>${s}</a>` : html`<a href=${s} target="_blank" rel="noopener noreferrer">${s}</a>`;
  });
}

/** The first part of a long text, cut at a line or a word; null when it is short. */
export function folded(text) {
  const lines = text.split('\n');
  if (lines.length <= FOLD_LINES + 3 && text.length <= FOLD_CHARS + 300) return null;
  const head = lines.slice(0, FOLD_LINES).join('\n');
  return head.length <= FOLD_CHARS ? head : head.slice(0, FOLD_CHARS).replace(/\s+\S*$/, '');
}

/** An image of a message, small; large on click. A tag when it is not there
 *  (not sent yet, or deleted). */
function Sent({ src }) {
  const [open, setOpen] = useState(false);
  const [gone, setGone] = useState(false);
  if (!src || gone) return html`<span><${Icon} name="image" size=${15} />Image</span>`;
  return html`<button type="button" class="user-image" aria-label="Open image" onClick=${() => setOpen(true)}>
      <img src=${src} alt="" loading="lazy" onError=${() => setGone(true)} /></button>
    ${open && html`<${Modal} title="Image" wide=${true} class="image-large" onClose=${() => setOpen(false)}><img src=${src} alt="The image in this message" /><//>`}`;
}

export function UserText({ text, images: sources = [] }) {
  const [open, setOpen] = useState(false);
  const images = (text.match(IMAGE) || []).length;
  const words = images ? text.replace(IMAGE, '').trim() : text;
  const head = folded(words);
  const lines = head === null ? 0 : words.split('\n').length;
  return html`
    ${images > 0 && html`<div class="user-images">${Array.from({ length: images }, (_, i) => html`<${Sent} key=${i} src=${sources[i]} />`)}</div>`}
    ${words && html`<div class=${cx('user-text', head !== null && !open && 'folded')}>${linked(head === null || open ? words : head)}</div>`}
    ${head !== null && html`<button type="button" class="fold" aria-expanded=${String(open)} onClick=${() => setOpen(!open)}>
      ${open ? 'Show less' : lines > FOLD_LINES ? `Show all ${lines} lines` : 'Show all'}</button>`}`;
}

const CLOCK = new Intl.DateTimeFormat('en-GB', { day: 'numeric', month: 'short', hour: '2-digit', minute: '2-digit' });
const time = at => (at ? CLOCK.format(new Date(at * 1000)) : '');

const copy = async text => toast(await copyText(text) ? 'Copied' : 'Could not copy');
const Under = ({ text, at }) => html`<div class="under">
  <${IconButton} icon="copy" label="Copy message" size=${15} onClick=${() => copy(text)} />
  ${at ? html`<time>${time(at)}</time>` : null}</div>`;

// ---- `!` commands ----

/** A command Rohan ran in the agent's shell mode, and its output. While it
 *  runs, the end of the output stays in sight unless the reader left it. */
export function Shell({ command, output, at, running }) {
  const box = useRef(null);
  const height = useRef(0); // of the output before this change
  useLayoutEffect(() => {
    const el = box.current;
    if (!running || !el) return;
    if (height.current - el.scrollTop - el.clientHeight <= 24) el.scrollTop = el.scrollHeight;
    height.current = el.scrollHeight;
  }, [output, running]);
  const text = `! ${command}`;
  return html`<div class="msg user"><div class="bubble"><div class="user-text mono">${text}</div></div><${Under} text=${text} at=${at} /></div>
    ${output && html`<pre class="shell-out" tabindex="0" ref=${box}>${linked(output)}</pre>`}`;
}

// ---- tools ----

const many = (n, one, more) => `${n} ${n === 1 ? one : more}`;
const WORDS = {
  shell: n => `ran ${many(n, 'command', 'commands')}`, edit: n => `edited ${many(n, 'file', 'files')}`,
  write: n => `wrote ${many(n, 'file', 'files')}`, read: n => `read ${many(n, 'file', 'files')}`, other: n => `used ${many(n, 'tool', 'tools')}`,
};
/** "Ran 4 commands · edited 2 files". Files count once. */
export function toolSummary(calls) {
  const by = new Map();
  for (const c of calls) {
    const kind = WORDS[c.tool] ? c.tool : 'other';
    if (!by.has(kind)) by.set(kind, []);
    by.get(kind).push(c.title);
  }
  const text = [...by].map(([kind, titles]) => WORDS[kind](/shell|other/.test(kind) ? titles.length : new Set(titles).size)).join(' · ');
  return text.charAt(0).toUpperCase() + text.slice(1);
}

const TOOL_ICON = { shell: 'terminal', read: 'read', write: 'doc', edit: 'edit', other: 'tool' };
const isDiff = c => (c.tool === 'edit' || /^(---|\*\*\*|@@|diff )/.test(c.input)) && /^[+-]/m.test(c.input);

function Diff({ text }) {
  return html`<pre class="diff" tabindex="0">${text.split('\n').map((l, i) => {
    const kind = /^(\+\+\+|---|\*\*\*|diff |index )/.test(l) ? 'file' : l[0] === '+' ? 'add' : l[0] === '-' ? 'del' : l.startsWith('@@') ? 'at' : '';
    return html`<span key=${i} class=${kind}>${l || ' '}${'\n'}</span>`;
  })}</pre>`;
}

function Call({ c }) {
  const [open, setOpen] = useState(false);
  const running = c.output === null || c.output === undefined;
  const twice = c.input.trim() === c.title.trim() && !c.title.includes('\n'); // the title says it already
  return html`<div class=${cx('call', open && 'open')}>
    <button type="button" class="call-head" aria-expanded=${String(open)} onClick=${() => setOpen(!open)}>
      ${running ? html`<${Spinner} size=${14} />` : html`<${Icon} name=${TOOL_ICON[c.tool] || 'tool'} size=${15} />`}
      <span class=${cx('call-title', c.tool === 'shell' && 'mono')}>${c.title}</span>
      ${c.is_error && html`<span class="call-bad">failed</span>`}
      <${Icon} name="chevron-right" size=${14} class="turn" /></button>
    ${open && html`<div class="call-body">
      ${isDiff(c) ? html`<${Diff} text=${c.input} />` : (!twice || !c.output) && html`<pre tabindex="0" class=${cx(c.tool === 'shell' && 'cmd')}>${c.input}</pre>`}
      ${running ? html`<div class="call-none">Still running…</div>`
        : c.output ? html`<pre tabindex="0" class=${cx('out', c.is_error && 'bad')}>${c.output}</pre>`
        : html`<div class="call-none">No output</div>`}
    </div>`}
  </div>`;
}

function Tools({ item }) {
  const [open, setOpen] = useState(false);
  const { calls } = item;
  const now = calls.find(c => c.output === null || c.output === undefined);
  const bad = calls.filter(c => c.is_error).length;
  return html`<div class=${cx('tools', open && 'open')}>
    <button type="button" class="tools-head" aria-expanded=${String(open)} onClick=${() => setOpen(!open)}>
      ${now && html`<${Spinner} size=${13} />`}
      <span class="ellipsis">${toolSummary(calls)}${now ? html`<span class="tools-now"> · ${now.title}</span>` : ''}</span>
      ${bad > 0 && html`<span class="tools-bad">${bad} failed</span>`}
      <${Icon} name="chevron-right" size=${14} class="turn" /></button>
    ${open && html`<div class="tools-calls">${calls.map(c => html`<${CallMemo} key=${c.id} c=${c} />`)}</div>`}
  </div>`;
}
const CallMemo = memo(Call);

// ---- questions ----

function Question({ item }) {
  const answered = item.answer !== null && item.answer !== undefined;
  return html`<div class="question">${item.questions.map((q, i) => html`<div key=${i} class="question-one">
      <div class="question-text">${q.question}</div>
      <ul>${(q.options || []).map(o => {
        const picked = answered && String(item.answer).includes(o.label);
        return html`<li key=${o.label} class=${cx(picked && 'picked', answered && !picked && 'left')}>
          <span class="tick">${picked && html`<${Icon} name="check" size=${13} />`}</span>
          <span><b>${o.label}</b>${o.description && html`<small>${o.description}</small>`}</span></li>`;
      })}</ul></div>`)}
    ${answered && !item.questions.some(q => (q.options || []).some(o => String(item.answer).includes(o.label)))
      && html`<div class="question-answer">${item.answer}</div>`}
  </div>`;
}

// ---- the list ----

export const Item = memo(function Item({ item, end }) {
  switch (item.type) {
    case 'user': return html`<div class="msg user"><div class="bubble"><${UserText} text=${item.text} images=${item.images} /></div><${Under} text=${item.text} at=${item.at} /></div>`;
    case 'shell': return html`<${Shell} command=${item.command} output=${item.output} at=${item.at} />`;
    case 'assistant': return html`<div class=${cx('msg agent', end && 'end')}><${Markdown} text=${item.text} /><${Under} text=${item.text} at=${item.at} /></div>`;
    case 'tools': return html`<${Tools} item=${item} />`;
    case 'question': return html`<${Question} item=${item} />`;
    case 'note': return html`<div class="note"><span>${item.text}</span></div>`;
    default: return null; // a newer server knows more kinds
  }
});

/** The agent runs but takes no message: often a panel is open on its screen,
 *  like that of /cost, which Esc closes. */
function Held({ id }) {
  const [late, setLate] = useState(false);
  useEffect(() => { const t = setTimeout(() => setLate(true), 8000); return () => clearTimeout(t); }, []);
  if (!late) return null;
  return html`<div class="failed-line held-line"><span>Not taken yet. Something may be open on the agent’s screen.</span>
    <button type="button" onClick=${() => run(() => post(path('chats', id, 'keys'), { keys: ['Escape'] }), 'Pressed Esc')}>Press Esc</button></div>`;
}

/** Messages the agent has not taken yet: queued in it, or in orchestra's outbox. */
export const Pending = memo(function Pending({ id, ready, queued, outbox }) {
  const by = state => outbox.filter(m => m.state === state);
  const act = (m, what) => run(() => outboxAct(m.id, what), what === 'resend' ? 'Sending…' : 'Discarded');
  const group = (label, rows, cls) => rows.length > 0 && html`<div class=${`pending ${cls}`}>
    ${rows.map((m, i) => html`<div class="msg user" key=${m.id || i}><div class="bubble"><${UserText} text=${m.text === undefined ? m : m.text} /></div>
      ${m.state === 'failed' && html`<div class="failed-line"><span>Not delivered: ${m.error}</span>
        ${/with Esc/.test(m.error) && html`<button type="button" onClick=${() => run(async () => {
          await post(path('chats', id, 'keys'), { keys: ['Escape'] });
          await new Promise(done => setTimeout(done, 600)); // it closes
          await outboxAct(m.id, 'resend');
        }, 'Sending…')}>Press Esc and resend</button>`}
        ${m.kind !== 'command' && html`<button type="button" onClick=${() => act(m, 'resend')}>Resend</button>`}
        <button type="button" onClick=${() => act(m, 'discard')}>Discard</button></div>`}</div>`)}
    ${label && html`<div class="pending-label">${label}</div>`}</div>`;
  return html`<div class="pendings">
    ${group('Queued: the agent reads it at its next step', [...queued, ...by('queued')], 'queued')}
    ${group('Waiting until the agent runs again', by('held'), 'held')}
    ${group('', by('failed'), 'failed')}
    ${group('Sending…', by('sending'), 'sending')}
    ${ready && by('sending').length > 0 && html`<${Held} key=${by('sending')[0].id} id=${id} />`}
  </div>`;
});
