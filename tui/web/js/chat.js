// chat.js — One chat: its header, the messages, the bar for approvals and
// questions, and the composer.
import { html, useState, useEffect, useLayoutEffect, useRef, useMemo } from '../vendor/preact-htm.js';
import { path, post, retryLost } from './api.js';
import { chatById, isDone, loadEarlier, navigate, phaseOf, refresh, useStore, undelivered } from './store.js';
import { Markdown } from './md.js';
import { ModelPicker } from './modelpicker.js';
import { ComposerBox, UnsentMark } from './composer.js';
import { Item, Pending, Shell } from './thread.js';
import { chatHref, chatMenu, interrupt, resumeChat, run, setModel, taskMenu, useApproval } from './actions.js';
import { Badge, Button, EmptyState, Icon, IconButton, Menu, Spinner, StatusDot, Toggle, cx, local, memo, toast, usePhone, useTick } from './ui.js';

const enc = encodeURIComponent;
const ROLE = { lead: 'Orchestrator', orchestrator: 'Orchestrator', implementer: 'Implementer', tester: 'Tester', reviewer: 'Reviewer', session: 'Chat' };
const roleName = role => ROLE[role] || role.charAt(0).toUpperCase() + role.slice(1);
/** What a chat is called in the sidebar and the header. */
export const chatTitle = (chat, task) => (chat.role === 'lead' ? `${chat.project} orchestrator` : task ? task.title : chat.title || chat.name);

export const BOX = {
  starting: ['Box starting', 'yellow'], running: ['Own box', 'green'], sleeping: ['Box asleep', ''],
  waking: ['Box waking', 'yellow'], lost: ['Box lost', 'red'], ended: ['Box ended', 'red'],
};
const BOX_NOTE = {
  starting: 'Its box is starting. Messages are delivered when it runs.', waking: 'Its box is waking up. Messages are delivered then.',
  lost: 'Its box does not answer. The chat shows what arrived before.', ended: 'Its box has ended. Start the agent to give it a new one.',
};

// ---- header ----

function Title({ chat, task }) {
  const text = chatTitle(chat, task);
  const [editing, setEditing] = useState(false);
  const done = useRef(false);
  if (chat.role === 'lead' || (task && task.chats[0] !== chat.id)) return html`<h1 class="ellipsis" title=${text}>${text}</h1>`;
  const save = async e => {
    if (done.current) return;
    done.current = true;
    const title = e.currentTarget.value.trim();
    setEditing(false);
    if (title && title !== text) { await run(() => post(path('chats', chat.id, 'rename'), { title }), ''); refresh(); }
  };
  if (editing) {
    return html`<input class="title-input" defaultValue=${text} aria-label="Title" autocomplete="off"
      ref=${el => { if (el && document.activeElement !== el && !done.current) { el.focus(); el.select(); } }}
      onBlur=${save} onKeyDown=${e => {
        if (e.key === 'Enter' && !e.isComposing) e.currentTarget.blur();
        if (e.key === 'Escape') { done.current = true; setEditing(false); }
      }} />`;
  }
  return html`<h1 class="ellipsis"><button type="button" class="title-btn ellipsis" title=${`${text}\nPress to rename`}
    onClick=${() => { done.current = false; setEditing(true); }}>${text}</button></h1>`;
}

function ModelChoice({ chat, task, close }) {
  const forTask = !!task && chat.role === 'orchestrator';
  const [workers, setWorkers] = useState(() => local.get('model-for-task', false));
  const pick = async spec => {
    close();
    const jobs = [];
    if (spec !== chat.model) jobs.push(() => setModel(chat.id, spec));
    if (forTask && workers && spec !== task.model) jobs.push(() => run(() => post(path('tasks', task.id, 'model'), { model: spec })));
    for (const job of jobs) await job();
  };
  return html`<div class="model-choice">
    <${ModelPicker} value=${chat.model} onPick=${pick} />
    ${forTask && html`<div class="model-task"><${Toggle} checked=${workers} label="Also for its later workers"
      onChange=${on => { setWorkers(on); local.set('model-for-task', on); }} /></div>`}
  </div>`;
}

/** Only with several chats on screen. */
const PaneClose = ({ onClose }) => onClose && html`<${IconButton} icon="close" class="pane-close" label="Close" onClick=${onClose} />`;

function Header({ chat, task, state, artifacts, artifactOpen, onArtifact, before, onClose }) {
  const phone = usePhone();
  const phase = task && phaseOf(state, task.phase);
  const box = chat.remote && BOX[chat.remote.state];
  const cost = chat.remote && typeof chat.remote.cost_usd === 'number' ? ` · $${chat.remote.cost_usd.toFixed(2)}` : '';
  const docs = task ? task.docs.filter(d => d.exists) : [];
  const waiting = task && task.needs_rohan && task.needs_rohan.doc;
  const tabs = task ? task.chats.map(id => chatById(state, id)).filter(Boolean) : [];
  const toDoc = d => navigate(`#/doc/${enc(task.id)}/${enc(d.key)}`);
  const more = () => {
    const main = task && chat.role === 'orchestrator' ? taskMenu(state, task) : chatMenu(state, chat);
    return [
      phone && artifacts.length > 0 && { heading: 'Artifacts' },
      ...(phone ? artifacts.map(a => ({ label: a.title, icon: a.kind === 'app' ? 'app' : 'page', onClick: () => navigate(`#/artifact/${enc(a.id)}`) })) : []),
      phone && artifacts.length > 0 && { divider: true },
      ...main,
    ];
  };
  const label = chat.switching ? `${chat.switching}…` : chat.model_label;
  // The panel makes the header narrower, and new names push this one on: it stays in sight.
  const openChip = useRef(null);
  const openAt = artifacts.findIndex(a => a.id === artifactOpen);
  useLayoutEffect(() => { if (openAt >= 0) openChip.current.scrollIntoView({ block: 'nearest', inline: 'nearest' }); }, [artifactOpen, openAt]);
  return html`<header class="chat-head">
    <div class="head-row">
      ${before}
      <div class="head-title">
        <${Title} key=${chat.id} chat=${chat} task=${task} />
        <div class="head-sub">
          ${task && html`<a href=${`#/board/${enc(task.project)}`}>${task.project}</a><i>·</i><span>${phase ? phase.label : task.phase}</span>
            ${task.mode === 'autopilot' && html`<i>·</i><span class="auto">Autopilot</span>`}`}
          ${!task && html`<span>${chat.role === 'lead' ? 'Project orchestrator' : roleName(chat.role)}</span>`}
          ${box && html`<${Badge} tone=${box[1]}><span title=${chat.remote.box}>${box[0]}${cost}</span><//>`}
        </div>
      </div>
      <div class="head-tools">
        <${Menu} title="Model" align="end" trigger=${html`<button type="button" class="model-btn" disabled=${!!chat.switching}
          title=${chat.switching ? `Switching to ${chat.switching}` : `Model: ${chat.model}`}>
          ${chat.switching && html`<${Spinner} size=${12} />`}<span class="ellipsis">${label}</span><${Icon} name="chevron-down" size=${14} /></button>`}>
          ${close => html`<${ModelChoice} chat=${chat} task=${task} close=${close} />`}<//>
        <${Menu} title=${chatTitle(chat, task)} align="end" items=${more} trigger=${html`<${IconButton} icon="more" label="More" />`} />
        <${PaneClose} onClose=${onClose} />
      </div>
    </div>
    ${(tabs.length > 1 || docs.length > 0 || artifacts.length > 0) && html`<div class="head-tabs">
      ${tabs.length > 1 && html`<nav class="tabs" aria-label="Agents of this task">${tabs.map(c => html`<a key=${c.id} href=${chatHref(c.id)} data-chat=${c.id} draggable=${false}
        aria-current=${c.id === chat.id ? 'page' : undefined} title=${c.model_label}><${StatusDot} status=${c.status} />${roleName(c.role)}<${UnsentMark} chats=${c.id} /></a>`)}</nav>`}
      <div class="chips">
        ${docs.map(d => html`<button type="button" key=${d.key} class=${cx('chip', d.key === waiting && 'due')} onClick=${() => toDoc(d)}
          title=${d.status ? `${d.status.state} · waiting for ${d.status.waiting_for}` : ''}><${Icon} name="doc" size=${14} />${d.label}</button>`)}
        ${artifacts.map(a => html`<button type="button" key=${a.id} class=${cx('chip', a.id === artifactOpen && 'on')} aria-pressed=${a.id === artifactOpen}
          ref=${a.id === artifactOpen ? openChip : null} title=${a.title} onClick=${() => onArtifact(a.id)}>
          ${a.status === 'publishing' ? html`<${Spinner} size=${12} />` : html`<${Icon} name=${a.status === 'error' ? 'warning' : a.kind === 'app' ? 'app' : 'page'} size=${14} />`}
          <span class="ellipsis">${a.title}</span></button>`)}
      </div>
    </div>`}
  </header>`;
}

// ---- the messages ----

// Where each chat was left: at its end, or at a place in it.
const places = new Map();
const NEAR = 48;

/** What is at the top of the view: the message, and how far into it (a share
 *  of its height), or the px of space above it. */
function placeOf(box, inner) {
  const top = box.getBoundingClientRect().top;
  for (const el of inner.children) {
    const r = el.getBoundingClientRect();
    if (r.bottom > top) return { el, into: r.top < top ? (top - r.top) / r.height : 0, space: Math.max(0, r.top - top) };
  }
  return null;
}
/** Scroll `box` so that `place` is there again. */
function backTo(box, { el, into, space }) {
  const r = el.getBoundingClientRect();
  box.scrollTop += r.top + into * r.height - space - box.getBoundingClientRect().top;
}

function Thread({ data, onSentRef }) {
  const { chat, earlier, live, shell, activity, queued } = data;
  const running = shell && shell.running ? shell.command : null;
  const outbox = useMemo(() => undelivered(data.outbox, data.items, running === null ? queued : [...queued, '!' + running]),
    [data.outbox, data.items, queued, running]);
  // A question that is still open is asked over the composer, not here too.
  const asked = chat.status === 'waiting' && !!data.prompt && data.prompt.options.length > 0;
  const items = useMemo(() => (asked ? data.items.filter(i => i.type !== 'question' || i.answer != null) : data.items), [data.items, asked]);
  const id = chat.id;
  const box = useRef(null);
  const inner = useRef(null);
  const at = useRef(null); // {stick, top, height, first, last, width, place, own}
  if (!at.current) at.current = { stick: true, top: 0, height: 0, first: null, last: null, ...places.get(id) };
  const [away, setAway] = useState(false); // the reader is not at the end
  const [fresh, setFresh] = useState(false); // and something came since
  const [loading, setLoading] = useState(false);
  const first = items.length ? items[0].id : null;
  const last = `${items.length ? items[items.length - 1].id : ''}/${live ? 'live' : ''}/${shell ? `shell ${shell.output.length}` : ''}/${queued.length + outbox.length}`;

  const toEnd = smooth => {
    const el = box.current;
    at.current.stick = true;
    setAway(false);
    setFresh(false);
    if (smooth && el.scrollHeight - el.scrollTop - el.clientHeight < el.clientHeight * 3) el.scrollTo({ top: el.scrollHeight, behavior: 'smooth' });
    else el.scrollTop = el.scrollHeight;
  };
  onSentRef.current = () => toEnd(false);
  const keepPlace = () => {
    const el = box.current, a = at.current;
    // The width has just changed: the observer below still needs the old place.
    if (!a.stick && a.place && a.place.el.isConnected && el.clientWidth !== a.width) return;
    a.width = el.clientWidth;
    a.place = a.stick ? null : placeOf(el, inner.current);
  };

  useLayoutEffect(() => {
    const el = box.current, a = at.current;
    if (a.stick) el.scrollTop = el.scrollHeight;
    // Older items came in above: what is read stays where it is.
    else if (a.first !== first && a.first && items.some(i => i.id === a.first)) el.scrollTop = a.top + el.scrollHeight - a.height;
    else if (a.last === null) el.scrollTop = a.top; // back in a chat left in the middle
    if (!a.stick && a.last !== null && a.last !== last) setFresh(true);
    if (!a.stick) setAway(true);
    Object.assign(a, { first, last, height: el.scrollHeight, top: el.scrollTop });
    keepPlace();
  });
  useLayoutEffect(() => {
    // The text can grow without a new item (an opened group, a font, the keyboard).
    const el = box.current;
    const seen = new ResizeObserver(() => {
      const a = at.current;
      if (a.stick) el.scrollTop = el.scrollHeight;
      else if (el.clientWidth !== a.width && a.place && a.place.el.isConnected) {
        // `place` stays as it is: many small steps must not add up to an error.
        backTo(el, a.place);
        if (Math.abs(el.scrollTop - a.top) >= 1) a.own = el.scrollTop;
        a.top = el.scrollTop;
      }
      a.width = el.clientWidth;
      a.height = el.scrollHeight;
    });
    seen.observe(inner.current);
    seen.observe(el);
    return () => { seen.disconnect(); places.set(id, { stick: at.current.stick, top: at.current.top }); };
  }, []);

  const more = async () => {
    if (loading || !earlier) return;
    setLoading(true);
    try { await loadEarlier(id); } catch (e) { toast(e.message); }
    setLoading(false);
  };
  const touched = useRef(0); // only the reader's own scrolling lets go of the end
  const mark = () => { touched.current = Date.now(); };
  const onScroll = () => {
    const el = box.current, a = at.current;
    if (!el) return; // the chat was left meanwhile
    const { own } = a;
    a.own = null;
    if (own != null && Math.abs(el.scrollTop - own) <= 1) return; // the observer's, not the reader's
    const end = el.scrollHeight - el.scrollTop - el.clientHeight < NEAR;
    if (end) { a.stick = true; setAway(false); setFresh(false); } else if (el.scrollTop < a.top - 1 || Date.now() - touched.current < 1500) {
      a.stick = false;
      setAway(true);
    }
    a.top = el.scrollTop;
    keepPlace();
    if (el.scrollTop < 300 && !a.stick) more();
  };
  // Opening a group at the end must not pull the page along.
  const onClick = e => {
    if (!e.target.closest('.tools-head, .call-head, .fold')) return;
    at.current.stick = false;
    requestAnimationFrame(() => requestAnimationFrame(onScroll));
  };

  // The status is from the list of chats, which comes later than the chat itself.
  const busy = running !== null || chat.status === 'working' || chat.status === 'starting';
  const list = useMemo(() => items.map((it, i) => html`<${Item} key=${it.id} item=${it} end=${i === items.length - 1} />`), [items]);
  return html`<div class="thread-box">
    <div class="thread" ref=${box} tabindex="-1" onScroll=${onScroll} onWheel=${mark} onTouchMove=${mark} onKeyDown=${mark} onPointerDown=${mark} onClick=${onClick}>
      <div class="thread-in" ref=${inner} role="log" aria-label="Messages" aria-live="off">
        ${earlier > 0 && html`<div class="earlier"><${Button} size="small" kind="quiet" busy=${loading} onClick=${more}>${earlier} earlier ${earlier === 1 ? 'message' : 'messages'}<//></div>`}
        ${!items.length && !shell && !busy && !queued.length && !outbox.length && html`<${EmptyState} icon="chat" title="Nothing here yet" text="Write the first message below." />`}
        ${list}
        ${shell && html`<${Shell} command=${shell.command} output=${shell.output} />
          ${shell.interrupted && html`<div class="note"><span>Interrupted</span></div>`}`}
        ${live && html`<div class="msg agent live"><${Markdown} text=${live} /></div>`}
        <div class="activity" aria-live="polite">${busy && html`<span class="working-mark" /><span class="ellipsis">${chat.status === 'starting' ? 'Starting…' : activity || 'Working…'}</span>`}</div>
        ${(queued.length > 0 || outbox.length > 0) && html`<${Pending} id=${id} ready=${(chat.status === 'ready' || chat.status === 'failing') && !chat.switching} queued=${queued} outbox=${outbox} />`}
      </div>
    </div>
    ${away && html`<button type="button" class=${cx('to-end', fresh && 'fresh')} onClick=${() => toEnd(true)}>
      ${fresh && 'New messages'}<${Icon} name="arrow-down" size=${16} /><span class="sr">To the end</span></button>`}
  </div>`;
}
const ThreadMemo = memo(Thread, (a, b) => a.data === b.data);

// ---- bars over the composer ----

const NEED = { plan: 'The plan is ready for your approval', merge: 'Ready to merge when you approve' };

function ApprovalBar({ task, state, onReply }) {
  const need = task.needs_rohan;
  const { sent, busy, approve } = useApproval(task);
  const doc = task.docs.find(d => d.key === need.doc);
  const next = need.gate && state.phases.find(p => p.gate === need.gate);
  if (sent) return html`<div class="bar done" role="status"><${Icon} name="check" /><div class="bar-text">Approved. The orchestrator goes on.</div></div>`;
  return html`<div class="bar" role="region" aria-label="Approval">
    <div class="bar-text"><b>${need.gate ? NEED[need.gate] || `Waiting for your ${need.gate} approval` : `${doc ? doc.label : 'A document'} waits for your answer`}</b>
      ${next && html`<small>Next: ${next.label}</small>`}</div>
    <div class="bar-buttons">
      ${doc && html`<${Button} size="small" icon="doc" onClick=${() => navigate(`#/doc/${enc(task.id)}/${enc(doc.key)}`)}>Read<//>`}
      <${Button} size="small" onClick=${onReply}>${need.gate ? 'Ask for changes' : 'Answer'}<//>
      ${need.gate && html`<${Button} size="small" kind="primary" busy=${busy} onClick=${approve}>${need.gate === 'merge' ? 'Approve merge' : 'Approve'}<//>`}
    </div></div>`;
}

const KEYS = [['Esc', 'Escape'], ['↑', 'Up', 'Up'], ['↓', 'Down', 'Down'], ['←', 'Left', 'Left'], ['→', 'Right', 'Right'], ['Tab', 'Tab'], ['Space', 'Space'], ['Enter', 'Enter']];

/** A prompt that could not be read as options: its text, a field and keys. */
function ScreenPrompt({ id, prompt }) {
  const [busy, setBusy] = useState(false);
  // Nothing but Esc may reach a newer question than the one shown.
  const send = body => run(() => post(path('chats', id, 'keys'), prompt ? { ...body, prompt: prompt.id } : body), '');
  const press = key => (key === 'Escape' ? run(() => post(path('chats', id, 'keys'), { keys: [key] }), '') : send({ keys: [key] }));
  const answer = async e => {
    e.preventDefault();
    const field = e.currentTarget.querySelector('input');
    const text = field.value.trim();
    if (!text || busy) return;
    setBusy(true);
    if (await send({ text, enter: true })) field.value = '';
    setBusy(false);
  };
  return html`<div class="bar ask column" role="region" aria-label="Question">
    <b>The agent waits for an answer</b>
    ${prompt && prompt.text && html`<pre class="ask-text" tabindex="0">${prompt.text}</pre>`}
    <form class="ask-own" onSubmit=${answer}><input class="input" placeholder="Type an answer" aria-label="Your answer" autocomplete="off" />
      <${Button} type="submit" size="small" busy=${busy}>Answer<//></form>
    <div class="ask-keys" role="group" aria-label="Keys for the agent">${KEYS.map(([sign, key, label]) => html`<button type="button" key=${key}
      aria-label=${label} onClick=${() => press(key)}>${sign}</button>`)}</div></div>`;
}

/** Counts down between two looks at the terminal. */
function Countdown({ left }) {
  const kept = useRef({});
  useTick(1000);
  if (kept.current.left !== left) {
    const end = Date.now() + left * 1000;
    // The terminal's time is in whole seconds and comes late: small steps are not new.
    const same = Math.abs(end - kept.current.end) <= 2000;
    kept.current = { left, end: same ? kept.current.end : end };
  }
  const s = Math.max(0, Math.ceil((kept.current.end - Date.now()) / 1000));
  return html`<div class="ask-left" role="timer" aria-live="off">${s
    ? `Blocked automatically in ${Math.floor(s / 60)}:${String(s % 60).padStart(2, '0')}` : 'Being blocked now…'}</div>`;
}

/** "add" or "del" for a line of a change, which has a number before its sign when it comes from the screen. */
const changed = line => ({ '+': 'add', '-': 'del' }[(/^\s*\d*\s?([-+])/.exec(line) || [])[1]]);

/** What the agent asks, over the options (`Card` in tui/src/web/ask.rs). */
function AskCard({ card }) {
  const { kind, body } = card;
  const lines = kind === 'diff' && body ? body.split('\n') : [];
  return html`<div class="ask-card">
    <div class="ask-title">${card.title}${card.agent && html`<small>from the ${card.agent} agent</small>`}</div>
    ${(card.reasons || []).map(r => html`<div class="ask-reason"><${Icon} name="warning" size=${16} /><span>${r}</span></div>`)}
    ${card.note && html`<div class="ask-note">${card.note}</div>`}
    ${card.path && html`<div class="ask-path">${card.path}</div>`}
    ${body && (kind === 'plan' ? html`<div class="ask-body md" tabindex="0"><${Markdown} text=${body} /></div>`
      : kind === 'diff' ? html`<pre class="ask-body" tabindex="0">${lines.map(l => html`<span class=${changed(l)}>${l || ' '}</span>`)}</pre>`
        : html`<pre class="ask-body" tabindex="0">${body}</pre>`)}
    ${card.cut && html`<div class="ask-note">A part is out of sight.</div>`}
  </div>`;
}

function PromptBar({ id, prompt }) {
  const [sent, setSent] = useState(null);
  // Not the text: it can count down.
  const say = prompt && prompt.id + JSON.stringify(prompt.options);
  // Refused, or the same menu is back: the buttons work again.
  useEffect(() => { if (!sent) return undefined; const t = setTimeout(() => setSent(null), 6000); return () => clearTimeout(t); }, [sent]);
  if (!prompt || !prompt.options.length) return html`<${ScreenPrompt} id=${id} prompt=${prompt} />`;
  const send = async (o, ...then) => {
    setSent(say + o.key);
    const ok = await run(async () => {
      await post(path('chats', id, 'keys'), { keys: [o.key], prompt: prompt.id });
      for (const body of then) await post(path('chats', id, 'keys'), body);
    }, '');
    if (!ok) setSent(null);
    return ok;
  };
  const busy = !!sent && sent.startsWith(say);
  const options = prompt.options.map(o => {
    const tick = /^\[(.)\] ?(.*)$/.exec(o.label);
    const label = tick ? tick[2] : o.label;
    return { ...o, label, ticked: tick ? tick[1].trim() !== '' : null, own: /^(type something|tell claude what to change)/i.test(label) };
  });
  // "Next" and "Submit" end a question with boxes to tick.
  const boxes = options.some(o => o.ticked !== null);
  const ends = o => boxes && /^(next|submit)$/i.test(o.label);
  const own = options.find(o => o.own);
  // A server from before the cards sends none.
  const card = prompt.card || { title: prompt.text.trim() };
  const back = () => run(() => post(path('chats', id, 'keys'), { keys: ['Left'], prompt: prompt.id }), '');
  const last = options.filter(ends);
  return html`<div class="bar ask column ask-tall" role="region" aria-label="Question">
    <${AskCard} key=${prompt.id} card=${card} />
    ${typeof card.left === 'number' && html`<${Countdown} key=${`left ${prompt.id}`} left=${card.left} />`}
    <div class="ask-options">${options.filter(o => !o.own && !ends(o)).map(o => html`<button type="button" key=${o.key} disabled=${busy}
      role=${o.ticked === null ? undefined : 'checkbox'} aria-checked=${o.ticked === null ? undefined : String(o.ticked)} onClick=${() => send(o)}>
      ${o.ticked !== null ? html`<i class="ask-tick">${o.ticked && html`<${Icon} name="check" size=${13} />`}</i>`
        : !o.key.includes(' ') && o.key.length < 3 && html`<kbd>${o.key}</kbd>`}
      <span>${o.label}${o.description && html`<br /><small>${o.description}</small>`}</span>${sent === say + o.key && html`<${Spinner} size=${14} />`}</button>`)}</div>
    ${own && html`<form class="ask-own" onSubmit=${async e => {
      e.preventDefault();
      const field = e.currentTarget.querySelector('input');
      const text = field.value.trim();
      if (text && !busy && await send(own, { text, enter: true, prompt: prompt.id })) field.value = '';
    }}><input class="input" placeholder="Or type your own answer" aria-label="Your own answer" autocomplete="off" disabled=${busy} />
      <${Button} type="submit" size="small" disabled=${busy}>Answer<//></form>`}
    ${(card.back || last.length > 0) && html`<div class="ask-foot">
      ${card.back && html`<${Button} size="small" kind="quiet" disabled=${busy} onClick=${back}>Back<//>`}
      ${last.map(o => html`<${Button} key=${o.key} size="small" kind="primary" busy=${sent === say + o.key} disabled=${busy} onClick=${() => send(o)}>${o.label}<//>`)}</div>`}</div>`;
}

/** A bar with a text about the chat, until it is closed. */
const closed = new Map();
function Closable({ chat, text, icon, tone }) {
  const [, redraw] = useState(0);
  const key = `${chat.id} ${icon}`;
  if (closed.get(key) === text) return null;
  return html`<div class=${`bar slim ${tone || ''}`}><${Icon} name=${icon} /><div class="bar-text">${text}</div>
    <${IconButton} icon="close" label="Close" size=${15} onClick=${() => { closed.set(key, text); redraw(n => n + 1); }} /></div>`;
}

function Bars({ data, state, onReply, docOpen }) {
  const { chat, task, prompt } = data;
  const own = task && chat.role === 'orchestrator' && !isDone(state, task);
  // The next folder note of a chat can have the same text as a closed one.
  for (const c of state ? state.chats : [chat]) if (!c.folder_note) closed.delete(`${c.id} info`);
  // Its own question is the bar with the buttons.
  const others = own ? task.chats.slice(1).map(id => chatById(state, id)).filter(Boolean) : [];
  const workers = others.filter(c => c.status === 'waiting');
  const failing = others.filter(c => c.status === 'failing');
  const says = w => (task.asks || []).find(a => a.startsWith(`${w.role} asks`)) || `${w.role} asks a question`;
  return html`
    ${chat.switching && chat.switch_waits && html`<div class="bar slim"><${Icon} name="info" /><div class="bar-text">Switching to ${chat.switching} once the message that is being typed has arrived (at most a minute).</div></div>`}
    ${chat.switch_error && !chat.switching && html`<${Closable} chat=${chat} text=${`The model was not changed: ${chat.switch_error}`} icon="warning" tone="warn" />`}
    ${chat.folder_note && chat.status !== 'stopped' && html`<${Closable} chat=${chat} text=${chat.folder_note} icon="info" />`}
    ${chat.remote && BOX_NOTE[chat.remote.state] && html`<div class="bar slim"><${Icon} name="cloud" /><div class="bar-text">${BOX_NOTE[chat.remote.state]}</div>
      ${/lost|ended/.test(chat.remote.state) && html`<${Button} size="small" onClick=${() => resumeChat(chat)}>Start<//>`}</div>`}
    ${own && task.stuck && html`<div class="bar slim warn"><${Icon} name="warning" /><div class="bar-text">Stuck: ${task.stuck}</div></div>`}
    ${workers.map(w => html`<div class="bar slim blue" key=${w.id}><${Icon} name="question" /><div class="bar-text">The ${says(w)}</div>
      <${Button} size="small" onClick=${() => navigate(chatHref(w.id))}>Open<//></div>`)}
    ${failing.map(w => html`<div class="bar slim warn" key=${w.id}><${Icon} name="warning" /><div class="bar-text">The ${w.role} is failing: ${w.error}</div>
      <${Button} size="small" onClick=${() => navigate(chatHref(w.id))}>Open<//></div>`)}
    ${chat.status === 'failing' && html`<div class="bar slim warn"><${Icon} name="warning" /><div class="bar-text">Failing: ${chat.error}. A message tries again; another model may work.</div></div>`}
    ${chat.status === 'waiting' && html`<${PromptBar} key=${chat.id} id=${chat.id} prompt=${prompt} />`}
    ${own && task.needs_rohan && !(docOpen && docOpen === task.needs_rohan.doc) && html`<${ApprovalBar} key=${task.id} task=${task} state=${state} onReply=${onReply} />`}`;
}

// ---- the page ----

/** `docOpen`: the document beside the chat, which has its own Approve.
 *  `artifactOpen`: the id of the artifact beside the chat.
 *  `onClose`: closes the chat's pane, null when it is the only one. */
export function ChatView({ id, before, artifactOpen, docOpen, onArtifact, autofocus, onClose }) {
  const state = useStore(s => s.state);
  const loaded = useStore(s => s.chats[id] || null);
  const error = useStore(s => s.chatErrors[id]);
  const field = useRef(null);
  const onSentRef = useRef(null);
  const shown = useRef(id); // the chat here now: another one can have come since a message was sent
  shown.current = id;
  useEffect(() => () => { shown.current = null; }, []);

  // The list of chats is ahead of the open chat while that one loads.
  const chat = chatById(state, id) || (loaded && loaded.chat);
  const task = chat && chat.task_id && state ? state.tasks.find(t => t.id === chat.task_id) || (loaded && loaded.task) : null;
  const data = useMemo(() => loaded && chat && { ...loaded, chat, task }, [loaded, chat, task]);
  const artifacts = useStore(s => (!s.state || !chat ? [] : s.state.artifacts.filter(a => (task ? a.task_id === task.id : a.chat_id === id))));

  if (state && !chat) {
    return html`<div class="chat"><header class="chat-head"><div class="head-row">${before}<div class="head-title"><h1>Chat</h1></div><${PaneClose} onClose=${onClose} /></div></header>
      <${EmptyState} icon="chat" title="This chat is gone" text="It was deleted, or it moved to another agent."
        action=${html`<${Button} onClick=${() => navigate('#/', { replace: true })}>New task<//>`} /></div>`;
  }
  if (!chat) return html`<div class="chat"><header class="chat-head"><div class="head-row">${before}<div class="head-title"></div><${PaneClose} onClose=${onClose} /></div></header><${Loading} /></div>`;
  const working = chat.status === 'working' || chat.status === 'waiting';
  const title = chatTitle(chat, task);
  // A task's own agent is not "the orchestrator": the sidebar's one is the project's.
  const to = chat.role === 'session' ? '' : chat.role === 'orchestrator' ? ' the agent' : ` the ${chat.role === 'lead' ? 'orchestrator' : chat.role}`;
  return html`<div class="chat">
    <${Header} chat=${chat} task=${task} state=${state} artifacts=${artifacts} before=${before} artifactOpen=${artifactOpen}
      onArtifact=${onArtifact} onClose=${onClose} />
    ${data ? html`<${ThreadMemo} key=${id} data=${data} onSentRef=${onSentRef} />`
      : error ? html`<${EmptyState} icon="warning" title="Could not load this chat" text=${error} action=${html`<${Button} onClick=${refresh}>Try again<//>`} />`
      : html`<${Loading} />`}
    <div class="dock"><div class="dock-in">
      ${data && state && html`<${Bars} data=${data} state=${state} docOpen=${docOpen} onReply=${() => field.current && field.current.focus()} />`}
      <${ComposerBox} draftKey=${id} boxRef=${field} name=${title} autofocus=${autofocus}
        placeholder=${chat.status === 'stopped' ? 'Stopped. Write to restart…' : `Message${to}…`}
        onStop=${working ? () => interrupt(id) : null}
        onSend=${async msg => {
          const r = await retryLost(() => post(path('chats', id, 'messages'), msg));
          // The agent may draw a command's answer on its screen only, which the chat does not show.
          const command = /^\/[a-z][\w:-]*/.exec(msg.text.trim());
          if (command) toast(`Sent ${command[0]}. What it draws on the agent’s screen may show only in the TUI.`);
          return r;
        }}
        onSent=${() => { if (onSentRef.current && shown.current === id) onSentRef.current(); refresh(); }} />
    </div></div>
  </div>`;
}

const Loading = () => html`<div class="thread-box"><div class="thread"><div class="thread-in loading" aria-busy="true" aria-label="Loading">
  <i style="width:46%;margin-left:auto;height:44px" /><i style="width:88%" /><i style="width:94%" /><i style="width:61%" /></div></div></div>`;
