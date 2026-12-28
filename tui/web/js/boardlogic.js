// boardlogic.js — What the board and the sidebar show, worked out from GET /state. Pure.
import { isDone } from './store.js';

export const LEADS = 'orchestrate';

const KINDS = { feature: 'Feature', bug: 'Bug', review: 'Review', qq: 'Question' };
export const kindLabel = kind => KINDS[kind] || kind;

/// The order of cards in a column. Not by last activity: cards must not move
/// around while Rohan reads them.
function order(tasks) {
  const first = t => (t.needs_rohan || t.stuck || (t.asks || []).length || (t.errors || []).length ? 0 : 1);
  const sorted = [...tasks].sort((a, b) =>
    first(a) - first(b) || (b.created_at || 0) - (a.created_at || 0) || (a.id < b.id ? -1 : 1));
  // A sub-task follows its parent when both are in the column.
  const here = new Set(sorted.map(t => t.id));
  const out = [];
  const add = t => { out.push(t); sorted.filter(s => s.parent_id === t.id).forEach(add); };
  sorted.filter(t => !here.has(t.parent_id)).forEach(add);
  return out;
}

/// The board's columns: the orchestrators, then the phases. `project`: only
/// that one.
export function columns(state, project) {
  const mine = x => !project || x.project === project;
  const chats = new Map((state.chats || []).map(c => [c.id, c]));
  const leads = (state.projects || [])
    .filter(p => !project || p.name === project)
    .filter(p => p.lead && chats.has(p.lead))
    .map(p => ({ project: p, chat: chats.get(p.lead) }));
  const tasks = (state.tasks || []).filter(mine);
  const known = new Set((state.phases || []).map(p => p.key));
  const cols = (state.phases || []).map(p => ({
    key: p.key, label: p.label, hidden: !!p.hidden, gate: p.gate || null,
    tasks: order(tasks.filter(t => t.phase === p.key)),
  }));
  // A phase that was removed: its tasks must not vanish.
  const lost = tasks.filter(t => !known.has(t.phase));
  if (lost.length) cols.push({ key: '', label: 'Other', hidden: false, gate: null, tasks: order(lost) });
  return [{ key: LEADS, label: 'Orchestrators', hidden: false, gate: null, leads, tasks: [] }, ...cols];
}

export const count = col => (col.leads || col.tasks).length;

/// The approvals a move from phase `from` to `to` passes, in order.
export function gatesPassed(phases, from, to) {
  const a = phases.findIndex(p => p.key === from), b = phases.findIndex(p => p.key === to);
  if (b <= a) return [];
  return phases.slice(a + 1, b + 1).map(p => p.gate).filter(Boolean);
}

/// The model an agent of this project starts on in a phase, when the task has none.
export const phaseModel = (state, project, phase) => project.models[phase.key] || phase.model || state.default_model;

/// What a card says about its task, beside the title.
export function cardFacts(state, task) {
  const chats = new Map((state.chats || []).map(c => [c.id, c]));
  const [first, ...rest] = (task.chats || []).map(id => chats.get(id)).filter(Boolean);
  const parent = (state.tasks || []).find(t => t.id === task.parent_id);
  return {
    chat: first || null,
    model: first ? first.model_label : task.model,
    workers: rest,
    parent: parent || null,
    subtasks: (state.tasks || []).filter(t => t.parent_id === task.id),
    artifacts: (state.artifacts || []).filter(a => a.task_id === task.id),
    boxes: [first, ...rest].filter(c => c && c.remote),
  };
}

/** A project's tasks as rows: [{task, depth}], sub-tasks under their parent,
 *  the latest first; and its finished tasks. */
export function taskRows(state, project) {
  const mine = state.tasks.filter(t => t.project === project);
  const open = mine.filter(t => !isDone(state, t));
  const ids = new Set(open.map(t => t.id));
  // Created, not updated: rows must not jump around while agents work.
  const latest = (a, b) => b.created_at - a.created_at || (a.id < b.id ? 1 : -1);
  const rows = [];
  const add = (list, depth) => list.sort(latest).forEach(task => {
    rows.push({ task, depth });
    add(open.filter(t => t.parent_id === task.id), Math.min(depth + 1, 3));
  });
  add(open.filter(t => !ids.has(t.parent_id)), 0);
  return { rows, done: mine.filter(t => !open.includes(t)).sort((a, b) => b.updated_at - a.updated_at) };
}

/** The rows of `taskRows` that show while the chats `chatIds` are open:
 *  [{task, depth, waits, chats}]. A sub-task shows only while its parent is
 *  open: the task of one of those chats, or a task above it. A task's workers have
 *  no row: they are tabs in its header. `waits`: how many of the row's task and
 *  the sub-tasks hidden under it are in `needs`, the ids of the tasks that wait
 *  for Rohan. `chats`: the chats the row stands for: all of its task, and those
 *  of the sub-tasks hidden under it. */
export function shownRows(state, rows, chatIds, needs) {
  const byId = new Map(state.tasks.map(t => [t.id, t]));
  const open = new Set();
  for (let task of state.tasks.filter(t => t.chats.some(c => chatIds.includes(c)))) {
    for (; task && !open.has(task.id); task = byId.get(task.parent_id)) open.add(task.id);
  }
  const listed = new Set(rows.map(r => r.task.id));
  const out = [];
  for (const { task: t, depth } of rows) {
    const waits = needs.has(t.id) ? 1 : 0;
    if (!listed.has(t.parent_id) || open.has(t.parent_id)) {
      out.push({ task: t, depth, waits, chats: [...t.chats] });
    } else { // hidden rows come right after the one that hides them
      const above = out[out.length - 1];
      above.waits += waits;
      above.chats.push(...t.chats);
    }
  }
  return out;
}

const BOX = {
  starting: 'starting', running: 'running', sleeping: 'asleep', waking: 'waking up',
  lost: 'not reachable', ended: 'ended',
};
export const boxLabel = remote => BOX[remote.state] || remote.state;

/// A document's status line in words: [{text, tone}].
export function docChips(status) {
  if (!status) return [];
  const words = String(status.state || '').replace(/_/g, ' ');
  const who = status.waiting_for;
  const out = [{ text: words.charAt(0).toUpperCase() + words.slice(1), tone: status.state === 'done' ? 'green' : '' }];
  if (who === 'rohan') out.push({ text: 'Waiting for you', tone: 'accent' });
  else if (who && who !== 'none') out.push({ text: `Waiting for ${who}`, tone: '' });
  if (status.round > 1) out.push({ text: `Round ${status.round}`, tone: '' });
  return out;
}

/// An id for one message, kept until it was taken: sending the same thing
/// again after a lost connection must not start a second task. `kept` is
/// `{sig, id}` or null; `sig` stands for what is sent.
export function messageId(kept, sig, fresh) {
  return kept && kept.sig === sig ? kept : { sig, id: fresh() };
}

/// What happens after a task is sent, in one sentence.
export function startsAs(phase, mode) {
  const alone = mode === 'autopilot';
  if (phase.key === 'plan') {
    return alone ? 'An agent plans it, then carries on by itself and tells you.'
      : 'An agent plans it first and asks you before any code is written.';
  }
  return `An agent starts on it in ${phase.label}${alone ? ', and carries on by itself.' : '.'}`;
}
