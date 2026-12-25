// docs.js — A task's documents, for reading and approving.
import { html, useState, useEffect, useLayoutEffect, useRef, useMemo } from '../vendor/preact-htm.js';
import { get, path, post } from './api.js';
import { navigate, taskById, useStore } from './store.js';
import { Badge, Button, EmptyState, Icon, IconButton, isTouch, usePhone } from './ui.js';
import { Markdown } from './md.js';
import { docChips } from './boardlogic.js';
import { run } from './actions.js';
import { ChatBack, PageHead, Skeleton } from './widgets.js';

const EVERY = 5000;
const enc = encodeURIComponent;
// Documents read before, so that switching between tabs does not flash.
const seen = new Map();

/// The document, read again when its status changes and now and then: a
/// change of its text alone is not in the state.
function useDoc(task, key, stamp) {
  const id = `${task}/${key}`;
  const [, redraw] = useState(0);
  const [error, setError] = useState({ id, text: null });
  useEffect(() => {
    let on = true, timer = null;
    const load = async () => {
      clearTimeout(timer);
      try {
        const d = await get(path('docs', task, key));
        if (!on) return;
        const old = seen.get(id);
        if (!old || JSON.stringify(old) !== JSON.stringify(d)) { seen.set(id, d); redraw(n => n + 1); }
        setError({ id, text: null });
      } catch (e) {
        if (on) setError({ id, text: e.message, missing: e.status === 404 });
      }
      if (on && document.visibilityState !== 'hidden') timer = setTimeout(load, EVERY);
    };
    const back = () => { if (document.visibilityState !== 'hidden') load(); };
    document.addEventListener('visibilitychange', back);
    load();
    return () => { on = false; clearTimeout(timer); document.removeEventListener('visibilitychange', back); };
  }, [id, stamp]);
  return { doc: seen.get(id) || null, error: error.id === id ? error : { text: null } };
}

/// Text diagrams wider than the page get smaller letters while they stay
/// readable; wider ones than that scroll.
const SMALLEST = 8;
function useFitted(ref, body) {
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    const work = () => {
      for (const pre of el.querySelectorAll('pre')) {
        const code = pre.querySelector('code') || pre;
        code.style.fontSize = '';
        if (pre.scrollWidth <= pre.clientWidth + 1) continue;
        const now = parseFloat(getComputedStyle(code).fontSize);
        const pad = parseFloat(getComputedStyle(pre).paddingLeft) * 2;
        const size = Math.floor(now * (pre.clientWidth - pad) / (pre.scrollWidth - pad) * 10) / 10;
        // Too small to read even so: keep a size that scrolls well.
        code.style.fontSize = `${size >= SMALLEST ? size : Math.min(now, 11)}px`;
      }
    };
    work();
    let width = el.clientWidth;
    const watch = new ResizeObserver(() => {
      if (el.clientWidth !== width) { width = el.clientWidth; work(); }
    });
    watch.observe(el);
    return () => watch.disconnect();
  }, [body]);
}

/// Approve, or go and say what to change.
function ApproveBar({ task, doc, label }) {
  const need = task.needs_rohan;
  const [sent, setSent] = useState(null);
  const [busy, setBusy] = useState(false);
  const openChat = useStore(s => s.openChat);
  const chat = task.chats[0];
  // The state can say "waiting" a little longer than the approval takes.
  const key = need ? `${task.id}/${need.doc}/${need.gate}` : null;
  if (!need || need.doc !== doc) return null;
  // Beside the chat the document stays, to look at while writing.
  const write = () => {
    const focus = () => { const box = document.querySelector('.stage-chat textarea'); if (box) box.focus(); };
    if (openChat === chat && document.querySelector('.stage.split')) { focus(); return; }
    navigate(`#/chat/${enc(chat)}`);
    if (!isTouch()) setTimeout(focus, 60);
  };
  const toChat = html`<${Button} onClick=${write} disabled=${!chat}>${need.gate ? 'Ask for changes' : 'Answer in the chat'}<//>`;
  if (sent === key) return html`<div class="doc-bar"><span class="doc-bar-text">Approved. The orchestrator carries on.</span></div>`;
  const approve = async () => {
    setBusy(true);
    if (await run(() => post(`${path('tasks', task.id)}/approve`, { gate: need.gate }))) setSent(key);
    setBusy(false);
  };
  return html`<div class="doc-bar" role="region" aria-label="Approval">
    <span class="doc-bar-text">${need.gate === 'merge' ? 'Ready to merge when you approve.'
      : need.gate ? `The ${label.toLowerCase()} waits for your approval.` : 'This waits for your answer.'}</span>
    <div class="doc-bar-buttons">${toChat}
      ${need.gate && html`<${Button} kind="primary" busy=${busy} disabled=${busy || !chat} onClick=${approve}>
        ${need.gate === 'merge' ? 'Approve merge' : 'Approve'}<//>`}</div>
  </div>`;
}

export function DocView({ task: taskId, doc: key, onClose }) {
  const loaded = useStore(s => !!s.state);
  const task = useStore(s => taskById(s.state, taskId));
  const entry = task && task.docs.find(d => d.key === key);
  const stamp = entry ? JSON.stringify([entry.exists, entry.status]) : '';
  const { doc, error } = useDoc(taskId, key, stamp);
  const phone = usePhone();
  const body = useRef(null);
  const scroll = useRef(null);
  const text = doc ? doc.body : null;
  useFitted(body, text);
  useEffect(() => { if (scroll.current) scroll.current.scrollTop = 0; }, [taskId, key]);
  const rendered = useMemo(() => (text === null ? null : html`<${Markdown} text=${text} />`), [text]);

  if (loaded && !task) {
    return html`<div class="pn-page"><${PageHead} title="Document" />
      <${EmptyState} icon="doc" title="This task is gone" text="It was deleted, and its documents with it." /></div>`;
  }
  const label = entry ? entry.label : doc ? doc.label : 'Document';
  const status = entry && entry.status !== undefined ? entry.status : doc && doc.status;
  // The document's own line can say "waiting" long after the approval.
  const passed = status && status.waiting_for === 'rohan' && task && !(task.needs_rohan && task.needs_rohan.doc === key);
  const chips = docChips(passed ? { ...status, waiting_for: 'none' } : status);
  const tabs = task ? task.docs.filter(d => d.exists || d.key === key) : [];
  return html`<div class="pn-page doc-page">
    <${PageHead} title=${task ? task.title : doc ? doc.title : 'Document'}
      lead=${!onClose ? html`<${ChatBack} chat=${task && task.chats[0]} />`
        : phone && html`<button type="button" class="art-close" onClick=${onClose}><${Icon} name="chevron-left" />Chat</button>`}>
      ${onClose && !phone && html`<${IconButton} icon="close" label="Close" onClick=${onClose} />`}
    <//>
    ${tabs.length > 0 && html`<nav class="doc-tabs" aria-label="Documents">
      ${tabs.map(d => html`<a key=${d.key} href=${`#/doc/${enc(taskId)}/${enc(d.key)}`} aria-current=${d.key === key ? 'page' : null}
        onClick=${e => { e.preventDefault(); navigate(`#/doc/${enc(taskId)}/${enc(d.key)}`, { replace: true }); }}>
        ${d.label}${task.needs_rohan && task.needs_rohan.doc === d.key && html`<i class="bd-mark" aria-label="waits for you"></i>`}</a>`)}
    </nav>`}
    <div class="pn-scroll" ref=${scroll}>
      <article class="doc-body" ref=${body}>
        ${chips.length > 0 && html`<div class="doc-chips">${chips.map(c => html`<${Badge} key=${c.text} tone=${c.tone}>${c.text}<//>`)}</div>`}
        ${rendered || (error.text
          ? html`<${EmptyState} icon="doc" title=${error.missing ? `${label} is not written yet` : 'Could not read it'}
              text=${error.missing ? 'It appears here as soon as the agent writes it.' : error.text} />`
          : html`<${Skeleton} lines=${7} />`)}
      </article>
    </div>
    ${task && html`<${ApproveBar} task=${task} doc=${key} label=${label} />`}
  </div>`;
}
