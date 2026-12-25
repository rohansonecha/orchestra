// drafts.js — What Rohan is writing, one draft per chat. A draft belongs to its
// owner (a chat id, or a name such as "new"), never to "the open chat": the
// owner is fixed when a box is drawn and again when Send is pressed, so a text
// cannot reach another agent. No page code here: tests/web/drafts.mjs runs it.

const PREFIX = 'orchestra.draft.';
const KEEP_MS = 30 * 24 * 3600 * 1000;
export const MAX_IMAGES = 10;

/** Ranges [start, end) of `next` that were pasted, after an edit that turned
 *  `old` into `next` with the caret at `caret`. */
export function editRanges(ranges, old, next, caret, pasted) {
  const max = Math.min(old.length, next.length, caret);
  let p = 0;
  while (p < max && old[p] === next[p]) p++;
  let oldEnd = old.length, newEnd = next.length;
  while (oldEnd > p && newEnd > p && old[oldEnd - 1] === next[newEnd - 1]) { oldEnd--; newEnd--; }
  const delta = next.length - old.length;
  const out = [];
  for (const [a, b] of ranges) {
    if (a < Math.min(b, p)) out.push([a, Math.min(b, p)]);
    if (Math.max(a, oldEnd) < b) out.push([Math.max(a, oldEnd) + delta, b + delta]);
  }
  if (pasted && newEnd > p) out.push([p, newEnd]);
  return out.sort((x, y) => x[0] - y[0]);
}

/** Whether an input event put in pasted text. Some keyboards insert the
 *  clipboard without saying so: one large insert counts as pasted, unless it
 *  was dictated. */
export function isPaste(inputType, inserted) {
  if (/^insertFrom(Paste|Drop|Yank)/.test(inputType || '')) return true;
  if (inputType === 'insertDictationResult') return false;
  return inserted.length > 800 || inserted.split('\n').length > 4;
}

/** `text` as [{text, pasted}], without the whitespace around it. */
export function messageParts(text, ranges) {
  const from = text.length - text.trimStart().length, to = text.trimEnd().length;
  const parts = [];
  const add = (a, b, pasted) => {
    a = Math.max(a, from); b = Math.min(b, to);
    if (a < b) parts.push({ text: text.slice(a, b), pasted });
  };
  let at = 0;
  for (const [a, b] of ranges) { add(at, a, false); add(a, b, true); at = b; }
  add(at, text.length, false);
  return parts;
}

/** `w` x `h` scaled down so that neither side is longer than `max`. */
export function fitWithin(w, h, max) {
  const k = Math.min(1, max / Math.max(w, h));
  return [Math.max(1, Math.round(w * k)), Math.max(1, Math.round(h * k))];
}

/** The line under the box; some of orchestra's reasons say "not sent: " too. */
export const failureText = reason => `Not sent: ${reason.replace(/^not sent: /i, '').replace(/\.$/, '')}`;

const newId = () => (globalThis.crypto && crypto.randomUUID ? crypto.randomUUID()
  : `${Date.now()}-${Math.random().toString(36).slice(2, 12)}`);

/** A stored draft, or null when it is not one or is too old. */
function read(raw, now) {
  try {
    const d = JSON.parse(raw);
    if (!d || typeof d.text !== 'string' || !(now - d.at < KEEP_MS)) return null;
    const ranges = Array.isArray(d.ranges) ? d.ranges.filter(r => Array.isArray(r) && r[0] < r[1] && r[1] <= d.text.length) : [];
    const unsent = d.unsent && typeof d.unsent.id === 'string' ? d.unsent : null;
    const failed = typeof d.failed === 'string' ? d.failed : '';
    return { text: d.text, ranges, unsent, failed, at: d.at };
  } catch (e) { return null; }
}

/** All drafts of this page. `storage()` gives localStorage and may throw;
 *  `toJpeg(file)` gives a blob; `upload(blob)` gives {id}; `thumb(blob)` an
 *  address to show, `freeThumb` its end. */
export function createDrafts({ storage, toJpeg, upload, thumb = () => null, freeThumb = () => {}, now = Date.now }) {
  // owner: {text, ranges, unsent, failed, at, images, sending}. `failed` is why
  // its last send failed, or ''. `unsent` is the message that was sent without a
  // good answer: {text, images, id, ended}; `ended` is false while its request runs.
  const drafts = new Map();
  const listeners = new Map();
  const quiet = f => { try { return f(); } catch (e) { return null; } }; // storage is off or full: until a reload

  function draft(owner) {
    let d = drafts.get(owner);
    if (!d) {
      const saved = quiet(() => read(storage().getItem(PREFIX + owner), now()));
      d = { text: '', ranges: [], unsent: null, failed: '', at: 0, ...saved, images: [], sending: false };
      // The page was closed while it was sent.
      if (d.unsent && !d.unsent.ended && d.text && !d.failed) d.failed = 'No answer came';
      drafts.set(owner, d);
    }
    return d;
  }
  const tell = owner => (listeners.get(owner) || []).forEach(f => f());
  function save(owner) {
    const { text, ranges, unsent, failed, at } = draft(owner);
    quiet(() => (text || unsent ? storage().setItem(PREFIX + owner, JSON.stringify({ text, ranges, unsent, failed, at }))
      : storage().removeItem(PREFIX + owner)));
  }
  function setText(owner, text, ranges) {
    const d = draft(owner);
    if (text !== d.text) d.failed = '';
    d.text = text;
    d.ranges = ranges;
    d.at = now();
    // An edited or cleared text is another message: it gets its own id.
    if (d.unsent && d.unsent.text !== text.trim()) d.unsent = null;
    save(owner);
  }

  // ---- images: {file, blob, thumb, id, failed, uploaded}. `id` is set once the
  // server has it; `uploaded` settles when the first try ended.
  let lastDecode = Promise.resolve(); // one at a time: photos need a lot of memory
  // The mark goes, as after an edit of the text. `unsent` stays: the image can go
  // again, and the same message must keep its id. messageId() compares the images.
  function imagesChanged(owner) {
    draft(owner).failed = '';
    save(owner);
  }
  function removeImages(owner, gone) {
    const d = draft(owner), before = d.images.length;
    d.images = d.images.filter(img => !gone.includes(img));
    if (d.images.length !== before) imagesChanged(owner);
    gone.forEach(img => { if (img.thumb) freeThumb(img.thumb); });
    tell(owner);
  }
  async function uploadImage(owner, img) {
    img.failed = false;
    tell(owner);
    try { img.id = (await upload(img.blob)).id; } catch (e) { img.failed = true; }
    tell(owner);
  }
  /** Add picked files; answers what to tell Rohan, or null. */
  function addImages(owner, files, unreadable = () => {}) {
    const d = draft(owner);
    const room = MAX_IMAGES - d.images.length;
    for (const file of files.slice(0, Math.max(0, room))) {
      const img = { key: newId() };
      d.images.push(img);
      const decoded = lastDecode.then(() => toJpeg(file));
      lastDecode = decoded.catch(() => {});
      img.uploaded = decoded.then(blob => {
        if (!draft(owner).images.includes(img)) return undefined; // removed meanwhile
        img.blob = blob;
        img.thumb = thumb(blob);
        return uploadImage(owner, img);
      }, () => { removeImages(owner, [img]); unreadable(); });
    }
    if (files.length && room > 0) imagesChanged(owner);
    tell(owner);
    return files.length > room ? `At most ${MAX_IMAGES} images in a message` : null;
  }
  /** Those of `picked` not removed meanwhile, once all are uploaded; failed ones
   *  are tried again. */
  async function uploadedImages(owner, picked) {
    const kept = () => picked.filter(img => img.blob && draft(owner).images.includes(img));
    await Promise.all(picked.map(img => img.uploaded));
    await Promise.all(kept().filter(img => !img.id).map(img => uploadImage(owner, img)));
    const all = kept();
    if (!all.every(img => img.id)) throw new Error('Image not uploaded. Your message is kept; press send again.');
    return all;
  }

  /** The id orchestra takes a message by, once. The same text and images sent
   *  again after no answer keep it, also after a reload. */
  function messageId(owner, text, ids) {
    const d = draft(owner);
    const images = ids.join();
    if (!d.unsent || d.unsent.text !== text || d.unsent.images !== images) {
      d.unsent = { text, images, id: newId() };
    }
    d.unsent.ended = false;
    save(owner); // before the request: the page can be closed while it runs
    return d.unsent.id;
  }

  /** Send what `owner` holds now with `deliver({text, parts, images, msg_id})`.
   *  Everything is read here, before any wait. The draft is emptied when
   *  `deliver` answers, and kept when it throws, which this passes on.
   *  Answers false when there was nothing to send. */
  async function send(owner, deliver) {
    const d = draft(owner);
    if (d.sending) return false;
    const value = d.text, text = value.trim(), parts = messageParts(value, d.ranges), picked = [...d.images];
    if (!text && !picked.length) return false;
    d.sending = true;
    d.failed = '';
    tell(owner);
    try {
      const sent = await uploadedImages(owner, picked);
      if (!text && !sent.length) return false;
      const ids = sent.map(img => img.id);
      const msg_id = messageId(owner, text, ids);
      await deliver({ text, parts, images: ids, msg_id });
      if (d.unsent && d.unsent.id === msg_id) d.unsent = null;
      // Only what was sent goes away: words written since then stay.
      if (d.text.startsWith(value)) {
        const n = value.length;
        const ranges = d.ranges.map(([a, b]) => [Math.max(0, a - n), b - n]).filter(([a, b]) => a < b);
        setText(owner, d.text.slice(n), ranges);
      } else save(owner);
      removeImages(owner, sent);
      return true;
    } catch (e) {
      d.failed = e.message;
      if (d.unsent) d.unsent.ended = true;
      save(owner);
      throw e;
    } finally {
      d.sending = false;
      tell(owner);
    }
  }

  return {
    get: draft,
    /** The box of `owner` changed to `next`. */
    edit(owner, next, { caret = next.length, pasted = false, inputType = '' } = {}) {
      const d = draft(owner);
      const inserted = next.slice(caret - Math.max(next.length - d.text.length, 0), caret);
      setText(owner, next, editRanges(d.ranges, d.text, next, caret, pasted || isPaste(inputType, inserted)));
      tell(owner);
    },
    addImages,
    removeImages,
    send,
    subscribe(owner, f) {
      if (!listeners.has(owner)) listeners.set(owner, new Set());
      const all = listeners.get(owner);
      all.add(f);
      return () => { all.delete(f); if (!all.size) listeners.delete(owner); };
    },
    /** Another tab changed the stored draft under `key`. */
    changedElsewhere(key, raw) {
      if (!key || !key.startsWith(PREFIX)) return;
      const owner = key.slice(PREFIX.length);
      const d = drafts.get(owner);
      if (!d || d.sending) return;
      Object.assign(d, { text: '', ranges: [], unsent: null, failed: '' }, raw ? read(raw, now()) : null);
      tell(owner);
    },
    /** Drop drafts nobody touched for 30 days. */
    sweep() {
      quiet(() => {
        const s = storage();
        const keys = Array.from({ length: s.length }, (_, i) => s.key(i)).filter(k => k && k.startsWith(PREFIX));
        keys.filter(k => !read(s.getItem(k), now())).forEach(k => s.removeItem(k));
      });
    },
    /** Owners with a text, for the marks in the sidebar. */
    has(owner) { const d = draft(owner); return !!(d.text.trim() || d.images.length); },
    /** Why the draft of `owner` was not sent, or ''. */
    notSent(owner) { const d = draft(owner); return !d.sending && this.has(owner) ? d.failed : ''; },
  };
}
