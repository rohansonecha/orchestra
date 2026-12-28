// md.js — Markdown from agents, made safe: marked, then DOMPurify.
import { html } from '../vendor/preact-htm.js';
import { Marked } from '../vendor/marked.js';
import DOMPurify from '../vendor/purify.js';
import hljs from '../vendor/highlight.js';
import { navigate, store } from './store.js';
import { copyText, memo } from './ui.js';

const esc = s => String(s).replace(/[&<>"']/g, c => `&#${c.charCodeAt(0)};`);

// …/.orchestra/tasks/<task id>/<doc>.md: agents write these paths in notices.
const DOC = String.raw`(?:~|\/[\w.\-]+)*\/\.orchestra\/tasks\/([0-9A-Za-z\-]+)\/(plan|impl-plan|test-plan|review)\.md`;
const DOC_START = new RegExp(`^${DOC}(?![\\w/])`);
const DOC_WHOLE = new RegExp(`^${DOC}$`);
const docHref = m => `#/doc/${m[1]}/${m[2]}`;
/** Where a path of a task document leads on this page, or null. */
export const docLink = text => { const m = DOC_WHOLE.exec(text.trim()); return m && docHref(m); };

/** Where a link in a message leads: on this page, or null for elsewhere. */
export function localHref(href, here = location.href) {
  const doc = docLink(href.replace(/^file:\/\//, ''));
  if (doc) return doc;
  let url;
  const base = new URL('.', here.split('#')[0]);
  try { url = new URL(href, base); } catch (e) { return null; }
  const m = /^(.*\/)a\/([\w\-]+)\/?$/.exec(url.pathname);
  // The GUI's own address, or a bare "/a/<id>". Or another address of it: the
  // agent knows only one, and "localhost" is not the machine of who reads.
  const known = m && ((store.get().state || {}).artifacts || []).some(a => a.id === m[2]);
  const other = m && /^[0-9a-f]{12}$/.test(m[2]) && /^(localhost|127\.0\.0\.1)$/.test(url.hostname);
  if (m && (url.origin === base.origin || known || other || /^\.?\/?a\//.test(href))) return `#/artifact/${m[2]}`;
  if (url.origin === base.origin && url.pathname === base.pathname && url.hash.startsWith('#/')) return url.hash;
  return null;
}

const highlighted = new Map(); // code to markup: a reply being written repeats its blocks
function highlight(code, lang) {
  if (!lang || !hljs.getLanguage(lang) || code.length > 30000) return esc(code);
  const key = `${lang}\n${code}`;
  let out = highlighted.get(key);
  if (out === undefined) {
    try { out = hljs.highlight(code, { language: lang, ignoreIllegals: true }).value; } catch (e) { out = esc(code); }
    if (highlighted.size > 300) highlighted.clear();
    highlighted.set(key, out);
  }
  return out;
}

const marked = new Marked({
  gfm: true,
  breaks: false,
  extensions: [{
    name: 'docpath',
    level: 'inline',
    start: src => { const i = src.search(/(?:~|\/[\w.\-]+)*\/\.orchestra\/tasks\//); return i < 0 ? undefined : i; },
    tokenizer(src) {
      const m = DOC_START.exec(src);
      return m ? { type: 'docpath', raw: m[0], href: docHref(m), text: m[0] } : undefined;
    },
    renderer: t => `<a href="${esc(t.href)}">${esc(t.text)}</a>`,
  }],
  renderer: {
    code({ text, lang }) {
      const name = (lang || '').trim().split(/\s+/)[0].toLowerCase();
      const label = name && name !== 'text' ? name : '';
      return `<div class="md-code"><div class="md-code-head"><span>${esc(label)}</span>`
        + `<button type="button" data-copy>Copy</button></div><pre tabindex="0"><code>${highlight(text, name)}</code></pre></div>`;
    },
    codespan({ text }) {
      const doc = docLink(text);
      return doc ? `<a href="${esc(doc)}"><code>${esc(text)}</code></a>` : `<code>${esc(text)}</code>`;
    },
    // Tags in a reply are text the agent wrote, not markup for this page.
    // Only <br> works: Markdown has no other line break inside a table cell.
    html: ({ text }) => esc(text).replace(/&#60;br\s*\/?&#62;/gi, '<br>'),
    // Pictures from elsewhere are not loaded: the link is shown.
    image({ href, text }) {
      return `<a class="md-image" href="${esc(href)}">${esc(text || 'Image')}</a>`;
    },
  },
});

function afterSanitize(node) {
  if (node.tagName !== 'A') return;
  const href = node.getAttribute('href');
  if (!href) return;
  const own = localHref(href);
  if (own) node.setAttribute('href', own);
  else {
    node.setAttribute('target', '_blank');
    node.setAttribute('rel', 'noopener noreferrer');
  }
}
if (DOMPurify.isSupported) DOMPurify.addHook('afterSanitizeAttributes', afterSanitize);

/** `text` as safe markup. */
export function toHtml(text) {
  let raw;
  try { raw = marked.parse(text); } catch (e) { raw = `<p>${esc(text)}</p>`; }
  // Wide tables scroll inside themselves.
  raw = raw.replace(/<table>/g, '<div class="md-table" tabindex="0"><table>').replace(/<\/table>/g, '</table></div>');
  return DOMPurify.sanitize(raw, {
    FORBID_TAGS: ['style', 'form', 'img', 'svg', 'math', 'video', 'audio', 'iframe'],
    FORBID_ATTR: ['style', 'id', 'name'],
    ADD_ATTR: ['data-copy'],
  });
}

async function onClick(e) {
  const b = e.target.closest('[data-copy]');
  if (b) {
    const ok = await copyText(b.closest('.md-code').querySelector('code').textContent);
    b.textContent = ok ? 'Copied' : 'Could not copy';
    setTimeout(() => { b.textContent = 'Copy'; }, 1500);
    return;
  }
  const a = e.target.closest('a[href^="#/"]');
  if (a && !e.metaKey && !e.ctrlKey && !e.shiftKey && e.button === 0) {
    e.preventDefault();
    navigate(a.getAttribute('href'));
  }
}

/** Drawn again only when the text changed; a reply that grows keeps the
 *  blocks that are finished. */
export const Markdown = memo(function Markdown({ text }) {
  const blocks = split(String(text || ''));
  return html`<div class="md" onClick=${onClick}>${blocks.map((b, i) => html`<${Block} key=${i} text=${b} />`)}</div>`;
});

const Block = memo(function Block({ text }) {
  return html`<div class="md-block" dangerouslySetInnerHTML=${{ __html: toHtml(text) }} />`;
});

/** `text` cut where a heading, or a paragraph after a blank line, begins at the
 *  left edge outside code and lists, so each piece reads the same alone. */
export function split(text) {
  if (text.length < 1500 || /^ {0,3}\[[^\]]+\]:/m.test(text)) return [text];
  const out = [];
  let from = 0, at = 0, fence = null, blank = false;
  for (const line of text.split('\n')) {
    const f = /^ {0,3}(`{3,}|~{3,})/.exec(line);
    // A letter, "#" or "**" cannot go on a list, a quote or a table.
    if (!fence && blank && at - from > 700 && /^(#{1,6} |[A-Za-z]|\*\*)/.test(line)) { out.push(text.slice(from, at)); from = at; }
    if (f) {
      if (!fence) fence = f[1];
      else if (f[1][0] === fence[0] && f[1].length >= fence.length && line.trim() === f[1]) fence = null;
    }
    blank = !line.trim();
    at += line.length + 1;
  }
  out.push(text.slice(from));
  return out;
}
