// Markdown on the phone page: <br> is a line break, every other tag is text
// (tui/src/pwa.html).
//   node tests/pwa_markdown.mjs
import assert from 'node:assert';
import { readFileSync } from 'node:fs';

const html = readFileSync(new URL('../tui/src/pwa.html', import.meta.url), 'utf8');
const from = html.indexOf('\nfunction esc(');
const start = html.indexOf('\nfunction renderMd(');
assert.ok(from !== -1 && start > from, 'pwa.html has esc and, after it, renderMd');
const code = html.slice(from, html.indexOf('\n}\n', start) + 3);
const renderMd = new Function('labelImages', `${code}; return renderMd;`)(String);

// In a table cell.
assert.match(renderMd('| Lead | Clusters |\n|---|---|\n| ann | ensoul (1 of 1)<br>proximal (16 of 16) |'),
  /<td>ensoul \(1 of 1\)<br>proximal \(16 of 16\)<\/td>/);
// In text, in every way to write it.
assert.equal(renderMd('a<br>b<br/>c<BR />d'), '<p>a<br>b<br>c<br>d</p>');
assert.equal(renderMd('- a<br>b'), '<ul><li>a<br>b</li></ul>');
assert.equal(renderMd('**a<br>b**'), '<p><strong>a<br>b</strong></p>');
// Not in code.
assert.equal(renderMd('`a<br>b` c<br>d'), '<p><code>a&lt;br&gt;b</code> c<br>d</p>');
assert.equal(renderMd('```\na<br>b\n```'), '<pre><code>a&lt;br&gt;b\n</code></pre>');
// Every other tag stays text, also a <br> with attributes.
assert.equal(renderMd('<b>x</b> <br onclick="y"> <img src=x>'),
  '<p>&lt;b&gt;x&lt;/b&gt; &lt;br onclick=&quot;y&quot;&gt; &lt;img src=x&gt;</p>');

console.log('pwa_markdown: ok');
