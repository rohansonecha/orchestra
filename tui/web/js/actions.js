// actions.js — What the menus of a task, a chat and a project do. The sidebar
// and the chat's header share it.
import { del, path, post, sendApproval } from './api.js';
import { gatesPassed } from './boardlogic.js';
import { useState } from '../vendor/preact-htm.js';
import { chatById, isDone, navigate, refresh, store, useStore } from './store.js';
import { confirmDialog, openMenuAt, promptDialog, toast } from './ui.js';

const enc = encodeURIComponent;
export const chatHref = id => `#/chat/${enc(id)}`;
export const newTaskHref = project => `#/new${project ? `?project=${enc(project)}` : ''}`;
/** The New task page, set to message the project's orchestrator instead. */
export const leadHref = project => `#/new?project=${enc(project)}&to=lead`;

/** Do `job`; show its message or `done`, or what went wrong. Answers whether it worked. */
export async function run(job, done) {
  try {
    const r = await job();
    const text = done === undefined ? r && r.message : done;
    if (text) toast(text);
    refresh(); // the events tell it up to a second later
    return true;
  } catch (e) {
    toast(e.message, { ms: 5000 });
    return false;
  }
}

// ---- approvals ----

// Given here, and the state still says "waiting": {task id: {key, at}}. The chat
// and the document share it, so that one approval is not given twice.
const given = new Map();
const GIVEN_MS = 180000; // then the agent did not take it: the button is back
const needKey = need => JSON.stringify([need.doc, need.gate]);
store.subscribe(() => {
  const { state } = store.get();
  for (const [id, g] of given) {
    const task = state && state.tasks.find(t => t.id === id);
    if (state && (!task || !task.needs_rohan || needKey(task.needs_rohan) !== g.key || Date.now() - g.at > GIVEN_MS)) given.delete(id);
  }
});

/** {sent, busy, approve} of what `task` waits for. */
export function useApproval(task) {
  const need = task.needs_rohan;
  const [busy, setBusy] = useState(false);
  useStore(s => s.approvals);
  const approve = async () => {
    setBusy(true);
    if (await run(() => sendApproval(task.id, need.gate), '')) {
      given.set(task.id, { key: needKey(need), at: Date.now() });
      store.set({ approvals: (store.get().approvals || 0) + 1 });
    }
    setBusy(false);
  };
  return { sent: !!need && given.has(task.id) && given.get(task.id).key === needKey(need), busy, approve };
}

const GATE = {
  plan: 'This passes the plan approval: moving it counts as your approval of the plan.',
  merge: 'This passes the merge approval: moving it counts as your approval to merge.',
};

/** Move a task; asks first when that gives an approval. `began` is called when
 *  the move is on its way. Answers whether it worked. */
export async function moveTask(task, key, began = () => {}) {
  const { phases } = store.get().state;
  const to = phases.find(p => p.key === key);
  const gates = gatesPassed(phases, task.phase, key);
  if (gates.length && !await confirmDialog({
    title: `Move to ${to.label}?`, text: gates.map(g => GATE[g] || `This passes the ${g} approval.`).join('\n'), confirm: 'Approve and move',
  })) return false;
  began();
  return run(() => post(path('tasks', task.id, 'move'), { phase: key }));
}

/** Delete after a question. When orchestra says that work would be lost (409),
 *  its reason is shown and asked about. Answers whether it is gone. */
export async function deleteAsking(where, question) {
  if (!await confirmDialog({ confirm: 'Delete', danger: true, ...question })) return false;
  try {
    await del(where);
  } catch (e) {
    if (e.status !== 409) { toast(e.message, { ms: 5000 }); return false; }
    if (!await confirmDialog({ title: 'Work would be lost', text: e.message, confirm: 'Delete anyway', danger: true })) return false;
    if (!await run(() => del(`${where}?force=1`), '')) return false;
  }
  toast(question.done || 'Deleted');
  return true;
}
/** Leave a page whose chat is gone. */
function leave(ids) {
  const { route } = store.get();
  if (route.name === 'chat' && ids.includes(route.args[0])) navigate('#/', { replace: true });
}
export async function deleteTask(task) {
  if (await deleteAsking(path('tasks', task.id), {
    title: `Delete “${task.title}”?`, text: 'Its agents stop. Their chats, worktrees, documents and artifacts are removed.',
  })) leave(task.chats);
}
export async function deleteChat(chat) {
  const lead = chat.role === 'lead';
  if (await deleteAsking(path('chats', chat.id), lead ? {
    title: `Forget the ${chat.project} orchestrator?`, confirm: 'Forget', done: 'Forgotten',
    text: 'It stops, and its artifacts end. The tasks go on. Your next message to it starts a new one with an empty memory.',
  } : { title: `Delete “${chat.title || chat.name}”?`, text: 'The agent stops, and its chat and worktree are removed.' })) leave([chat.id]);
}

export async function renameChat(chat) {
  const title = await promptDialog({ title: 'Rename', value: chat.title || chat.name });
  if (title && title !== chat.title) await run(() => post(path('chats', chat.id, 'rename'), { title }), '');
}
export const stopChat = chat => run(() => post(path('chats', chat.id, 'stop')), 'Stopped');
export const resumeChat = chat => run(() => post(path('chats', chat.id, 'resume')), 'Starting…');
export const interrupt = id => run(() => post(path('chats', id, 'interrupt')), '');
export const setModel = (id, model) => run(() => post(path('chats', id, 'model'), { model }));

const runs = chat => chat.status !== 'stopped';
export const onOff = chat => (runs(chat) ? { label: 'Stop the agent', icon: 'pause', onClick: () => stopChat(chat) }
  : { label: 'Start the agent', icon: 'play', onClick: () => resumeChat(chat) });

/** A list to choose from, opened from another menu. */
const submenu = (label, icon, note, title, items) => ({ label, icon, note, onClick: () => {
  // Under where the first menu was; on a phone it is a sheet anyway.
  const { x, y } = lastPress;
  openMenuAt(x, y, items, title);
} });
let lastPress = { x: 0, y: 0 };
addEventListener('pointerdown', e => { if (!e.target.closest('.popover')) lastPress = { x: e.clientX, y: e.clientY }; }, true);

export function taskMenu(state, task) {
  const chat = chatById(state, task.chats[0]);
  const phase = state.phases.find(p => p.key === task.phase);
  return [
    chat && { label: 'Rename', icon: 'edit', onClick: () => renameChat(chat) },
    submenu('Move to phase', 'move', phase && phase.label, 'Move to phase', state.phases.map(p => ({
      label: p.label, note: p.gate && p.key !== task.phase ? `Needs the ${p.gate} approval` : null, checked: p.key === task.phase,
      onClick: () => p.key !== task.phase && moveTask(task, p.key) }))),
    submenu('Mode', 'mode', task.mode === 'autopilot' ? 'Autopilot' : 'In the loop', 'Mode', [
      ['loop', 'In the loop', 'It asks you before the plan and the merge'], ['autopilot', 'Autopilot', 'It passes both approvals by itself'],
    ].map(([mode, label, note]) => ({ label, note, checked: task.mode === mode,
      onClick: () => task.mode !== mode && run(() => post(path('tasks', task.id, 'mode'), { mode })) }))),
    submenu('Move to project', 'folder', task.project, 'Move to project', state.projects.map(p => ({
      label: p.name, checked: p.name === task.project,
      onClick: () => p.name !== task.project && run(() => post(path('tasks', task.id, 'project'), { project: p.name }), `Moved to ${p.name}`) }))),
    chat && !isDone(state, task) && onOff(chat),
    { divider: true },
    { label: 'New task in this project', icon: 'plus', onClick: () => navigate(newTaskHref(task.project)) },
    { label: 'Delete task', icon: 'trash', danger: true, onClick: () => deleteTask(task) },
  ];
}

export function chatMenu(state, chat) {
  const lead = chat.role === 'lead';
  return [
    !lead && { label: 'Rename', icon: 'edit', onClick: () => renameChat(chat) },
    onOff(chat),
    { divider: true },
    { label: lead ? 'Forget this orchestrator' : 'Delete chat', icon: 'trash', danger: true, onClick: () => deleteChat(chat) },
  ];
}

export const projectMenu = project => [
  { label: 'New task', icon: 'plus', onClick: () => navigate(newTaskHref(project.name)) },
  { label: 'Board', icon: 'board', onClick: () => navigate(`#/board/${enc(project.name)}`) },
  { label: 'Project settings', icon: 'settings', onClick: () => navigate(`#/project/${enc(project.name)}`) },
];

/** What a right click or a long press on `el` does: the same menu. */
export function holdMenu(items, title) {
  let timer = null;
  const end = () => { clearTimeout(timer); timer = null; };
  const open = (x, y) => { end(); openMenuAt(x, y, items(), title); };
  return {
    onContextMenu: e => { e.preventDefault(); if (!document.querySelector('.layer .backdrop')) open(e.clientX, e.clientY); },
    // iOS sends no contextmenu event.
    onTouchStart: e => { const t = e.touches[0]; end(); timer = setTimeout(() => open(t.clientX, t.clientY), 480); },
    onTouchMove: end, onTouchEnd: e => { if (!timer && e.cancelable && document.querySelector('.layer .backdrop')) e.preventDefault(); end(); }, onTouchCancel: end,
  };
}
