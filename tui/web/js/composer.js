// composer.js — The box to write in: grows, takes images and pastes, keeps
// its draft (drafts.js). Used by the chat and the New task page.
import { html, useState, useEffect, useLayoutEffect, useRef } from '../vendor/preact-htm.js';
import { upload } from './api.js';
import { createDrafts, failureText, fitWithin } from './drafts.js';
import { Icon, IconButton, Spinner, cx, isTouch, toast } from './ui.js';

/** A picked file as a JPEG of at most 2000 px a side. Phones store HEIC, which
 *  agents cannot read, and photos carry the place they were taken. */
async function toJpeg(file) {
  const url = URL.createObjectURL(file);
  try {
    const img = new Image();
    img.src = url;
    await img.decode();
    const canvas = document.createElement('canvas');
    [canvas.width, canvas.height] = fitWithin(img.naturalWidth, img.naturalHeight, 2000);
    const ctx = canvas.getContext('2d');
    ctx.fillStyle = '#fff'; // JPEG has no transparency
    ctx.fillRect(0, 0, canvas.width, canvas.height);
    ctx.drawImage(img, 0, 0, canvas.width, canvas.height);
    const blob = await new Promise(done => canvas.toBlob(done, 'image/jpeg', 0.9));
    canvas.width = canvas.height = 0; // Safari frees the memory
    if (!blob) throw new Error('no JPEG');
    return blob;
  } finally {
    URL.revokeObjectURL(url);
  }
}

export const drafts = createDrafts({
  storage: () => localStorage, toJpeg, upload,
  thumb: blob => URL.createObjectURL(blob), freeThumb: url => URL.revokeObjectURL(url),
});
drafts.sweep();
addEventListener('storage', e => drafts.changedElsewhere(e.key, e.newValue));

/** The draft of `owner`, drawn again when it changes. */
export function useDraft(owner) {
  const [, redraw] = useState(0);
  useLayoutEffect(() => drafts.subscribe(owner, () => redraw(n => n + 1)), [owner]);
  return drafts.get(owner);
}

/** The mark in the sidebar and on a header's tab when a message of one of
 *  `chats` (ids joined by a space) was not sent. */
export function UnsentMark({ chats }) {
  const [, redraw] = useState(0);
  const ids = chats.split(' ').filter(Boolean);
  useLayoutEffect(() => {
    const ends = ids.map(id => drafts.subscribe(id, () => redraw(n => n + 1)));
    return () => ends.forEach(end => end());
  }, [chats]);
  return ids.some(id => drafts.notSent(id))
    ? html`<span class="row-unsent" role="img" aria-label="Message not sent" title="Message not sent">!</span>` : null;
}

const imagesOf = data => [...((data && data.files) || [])].filter(f => f.type.startsWith('image/'));

// The note of a send that failed, by draft: what closes it. Not in the box,
// which is another one after a visit to another chat.
const failures = new Map();

/** The box. `onSend({text, parts, images, msg_id})` returns a promise: the
 *  draft goes when it resolves and stays when it throws (the error is shown).
 *  `onStop` shows a Stop button; `name` says whose message failed when another
 *  chat is open by then. Nothing of one `draftKey` is ever drawn into the box
 *  of another: each has its own elements. */
export const ComposerBox = props => html`<${Box} key=${props.draftKey} ...${props} />`;

function Box({ draftKey, placeholder, autofocus, disabled, onSend, onSent, onStop, name, boxRef }) {
  const d = useDraft(draftKey);
  const el = useRef(null);
  const picker = useRef(null);
  const mounted = useRef(false);
  const pasting = useRef(false);
  const [over, setOver] = useState(false);

  useLayoutEffect(() => {
    const box = el.current;
    mounted.current = true;
    box.value = d.text;
    if (boxRef) boxRef.current = box;
    // A phone's keyboard would jump up over the chat.
    if (autofocus && !isTouch()) { box.focus({ preventScroll: true }); box.setSelectionRange(d.text.length, d.text.length); }
    return () => { mounted.current = false; if (boxRef && boxRef.current === box) boxRef.current = null; };
  }, []);
  useLayoutEffect(() => {
    const box = el.current;
    if (box.value !== d.text) box.value = d.text; // sent, or changed in another tab
    grow(box);
  }, [d.text]);
  // The width decides how many lines there are, the page's height (the
  // keyboard) how many of them fit.
  useEffect(() => {
    let was = '';
    const app = document.getElementById('app');
    const seen = new ResizeObserver(() => {
      if (!el.current) return;
      const now = `${el.current.clientWidth} ${app.clientHeight}`;
      if (now !== was) { was = now; grow(el.current); }
    });
    seen.observe(el.current);
    seen.observe(app);
    return () => seen.disconnect();
  }, []);

  const onInput = e => {
    const box = e.currentTarget;
    drafts.edit(draftKey, box.value, { caret: box.selectionStart, pasted: pasting.current, inputType: e.inputType });
    pasting.current = false;
  };
  const add = files => {
    const said = drafts.addImages(draftKey, files, () => toast('This image cannot be read. Choose a JPEG or PNG.'));
    if (said) toast(said);
  };
  const onPaste = e => {
    const data = e.clipboardData || e.dataTransfer;
    const files = imagesOf(data);
    // Office apps put a picture of the text beside the text: the text is meant.
    if (files.length && !data.getData('text/plain')) { e.preventDefault(); add(files); return; }
    pasting.current = true;
    setTimeout(() => { pasting.current = false; }, 0);
  };
  const submit = async () => {
    if (disabled || !drafts.has(draftKey)) return;
    // iOS puts a word it is still correcting in only when asked for the value.
    if (el.current.value !== d.text) drafts.edit(draftKey, el.current.value, { caret: el.current.selectionStart });
    const endNote = failures.get(draftKey);
    if (endNote) { failures.delete(draftKey); endNote(); } // it said to press send again
    try {
      if (await drafts.send(draftKey, onSend) && onSent) onSent();
    } catch (e) {
      const text = e.status === 0 ? `${e.message}. Your text is kept; press send again.` : e.message;
      failures.set(draftKey, toast(mounted.current || !name ? text : `${name}: ${text}`, { ms: 5000 }));
    }
  };
  const onKeyDown = e => {
    // 229: Safari sends this Enter while it still ends a composed word.
    if (e.key !== 'Enter' || e.isComposing || e.keyCode === 229) return;
    if (e.metaKey || e.ctrlKey || (!e.shiftKey && !e.altKey && !isTouch())) { e.preventDefault(); submit(); }
  };
  const dropTarget = {
    onDragOver: e => { if ([...e.dataTransfer.types].includes('Files')) { e.preventDefault(); setOver(true); } },
    onDragLeave: e => { if (!e.currentTarget.contains(e.relatedTarget)) setOver(false); },
    onDrop: e => {
      setOver(false);
      if (!e.dataTransfer.files.length) return;
      e.preventDefault();
      const files = imagesOf(e.dataTransfer);
      if (files.length) add(files); else toast('Only images can be added');
    },
  };
  const empty = !d.text.trim() && !d.images.length;
  // Pressing a button must not take the focus: the phone's keyboard would
  // close. The field itself needs the press, to place the caret. Safari moves
  // the focus of a tap on mousedown, Chromium already on pointerdown.
  const keep = e => { if (e.target !== el.current && document.activeElement === el.current) e.preventDefault(); };
  const reason = drafts.notSent(draftKey);
  const stopOnly = onStop && empty && !d.sending;

  return html`<div class=${cx('cbox', over && 'over')} ...${dropTarget} onPointerDown=${e => {
    if (e.target.matches('.cbox, .cbox-row') && !isTouch()) { e.preventDefault(); el.current.focus(); }
  }}>
    ${d.images.length > 0 && html`<div class="cbox-images">${d.images.map(img => html`<div key=${img.key}
      class=${cx('thumb', img.failed ? 'failed' : !img.id && 'busy')} title=${img.failed ? 'Not uploaded; Send tries again' : ''}>
      ${img.thumb && html`<img src=${img.thumb} alt="" />`}
      ${!img.id && !img.failed && html`<${Spinner} />`}
      <button type="button" aria-label="Remove image" onPointerDown=${keep} onMouseDown=${keep} onClick=${() => drafts.removeImages(draftKey, [img])}><${Icon} name="close" size=${13} /></button>
    </div>`)}</div>`}
    <div class="cbox-row" onPointerDown=${keep} onMouseDown=${keep} onClick=${e => {
      // The space beside a tall text. A click: iOS may not open the keyboard for a focus on pointerdown.
      if (e.target === e.currentTarget) el.current.focus();
    }}>
      <${IconButton} icon="image" label="Add images" size=${20} onClick=${() => picker.current.click()} />
      <input ref=${picker} type="file" accept="image/*" multiple hidden onChange=${e => {
        add([...e.currentTarget.files]);
        e.currentTarget.value = ''; // the same photo can be picked again
      }} />
      <textarea ref=${el} rows="1" placeholder=${placeholder} aria-label=${placeholder || 'Message'}
        enterkeyhint=${isTouch() ? 'enter' : 'send'} onInput=${onInput} onPaste=${onPaste} onDrop=${() => { pasting.current = true; setTimeout(() => { pasting.current = false; }, 0); }}
        onKeyDown=${onKeyDown}></textarea>
      ${onStop && !stopOnly && html`<${IconButton} icon="stop" label="Stop the agent" class="cbox-stop" size=${20} onClick=${onStop} />`}
      ${stopOnly
        ? html`<button type="button" class="cbox-send stop" aria-label="Stop the agent" title="Stop the agent" onClick=${onStop}><${Icon} name="stop" size=${22} /></button>`
        : html`<button type="button" class="cbox-send" aria-label="Send" title="Send"
            disabled=${disabled || empty || d.sending} onClick=${submit}>
            ${d.sending ? html`<${Spinner} size=${17} />` : html`<${Icon} name="send" size=${20} />`}</button>`}
    </div>
    ${reason && html`<div class="cbox-failed" role="status">${failureText(reason)}</div>`}
  </div>`;
}

function grow(el) {
  const max = Math.max(72, Math.min(document.getElementById('app').clientHeight * 0.36, 340)); // the part above the keyboard
  el.style.height = 'auto';
  const tall = el.scrollHeight;
  el.style.height = `${Math.min(tall, max)}px`;
  el.style.overflowY = tall > max ? 'auto' : 'hidden';
}
