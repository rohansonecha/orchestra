// api.js — requests to orchestra. Paths are under api/v2 ("state", "chats/x").

/** The text Rohan sees when no answer came at all. */
export const NO_ANSWER = 'No answer from orchestra';

export class ApiError extends Error {
  /** `status` is 0 when there was no answer. */
  constructor(message, status) {
    super(message);
    this.status = status;
  }
}

/** One request; the time limit covers the body too, so a lost connection shows. */
export async function request(url, { method = 'GET', body, headers, ms = 15000 } = {}) {
  const ctl = new AbortController();
  const timer = setTimeout(() => ctl.abort(), ms);
  let r, text;
  try {
    r = await fetch(url, { method, body, headers, signal: ctl.signal });
    text = await r.text();
  } catch (e) {
    throw new ApiError(NO_ANSWER, 0);
  } finally {
    clearTimeout(timer);
  }
  // Signed out: the server answers a page request with its sign-in page.
  if (r.status === 401 && !url.endsWith('/login')) location.reload();
  let data = null;
  try { data = text ? JSON.parse(text) : {}; } catch (e) { /* not JSON */ }
  if (!r.ok) throw new ApiError(data && data.error ? data.error.replace(/ \(os error \d+\)/g, '') : `orchestra answered ${r.status}`, r.status);
  if (data === null) throw new ApiError('orchestra sent an answer this page cannot read', r.status);
  return data;
}

const AGAIN = [500, 1500, 3000], AGAIN_WITHIN = 15000;
const TRANSIENT = [0, 502, 503, 504];
/** `send()`, again when no answer came or one that says "not now". Only for a
 *  request the server takes once, however often it comes (a message has its
 *  msg_id). */
export async function retryLost(send, { wait = ms => new Promise(r => setTimeout(r, ms)), now = Date.now } = {}) {
  const start = now();
  let last;
  for (let n = 0; ; n++) {
    try { return await send(); } catch (e) {
      if (!TRANSIENT.includes(e.status) || n >= AGAIN.length || now() - start + AGAIN[n] >= AGAIN_WITHIN) throw e;
      last = e;
    }
    await wait(AGAIN[n]);
    if (now() - start >= AGAIN_WITHIN) throw last; // the phone slept meanwhile
  }
}

const send = method => (path, body, options) => request(`api/v2/${path}`, {
  ...options,
  method,
  headers: { 'Content-Type': 'application/json' },
  body: JSON.stringify(body === undefined ? {} : body),
});

export const get = path => request(`api/v2/${path}`);
export const post = send('POST');
export const put = send('PUT');
export const patch = send('PATCH');
export const del = path => request(`api/v2/${path}`, { method: 'DELETE' });

// Approvals sent without an answer, by task and gate: {id, at}.
const unanswered = new Map();
const SAME_MS = 2 * 60 * 1000; // later it is the approval of another round
/** Approve what a task waits for. Pressed again soon after no answer it is the
 *  same message, so the agent does not hear it twice. */
export async function sendApproval(taskId, gate) {
  const key = `${taskId}/${gate}`;
  let sent = unanswered.get(key);
  if (!sent || Date.now() - sent.at > SAME_MS) {
    sent = { id: `approve-${Date.now()}-${Math.random().toString(36).slice(2, 12)}`, at: Date.now() };
    unanswered.set(key, sent);
  }
  try {
    const answer = await post(path('tasks', taskId, 'approve'), { gate, msg_id: sent.id });
    unanswered.delete(key);
    return answer;
  } catch (e) {
    if (e.status) unanswered.delete(key);
    throw e;
  }
}

/** Upload one JPEG; answers {id}. */
export const upload = blob => request('api/uploads', {
  method: 'POST',
  headers: { 'Content-Type': 'image/jpeg', 'X-Orchestra-Page': '1' },
  body: blob,
  ms: 60000,
});

/** Resend or discard a message that did not reach its agent. */
export const outbox = (id, act) => request(`api/outbox/${encodeURIComponent(id)}/${act}`, {
  method: 'POST', headers: { 'Content-Type': 'application/json' }, body: '{}',
});

/** A path from its parts, each encoded. */
export const path = (...parts) => parts.map(encodeURIComponent).join('/');
