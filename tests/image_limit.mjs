// What pi's image-limit extension leaves out of a request
// (pi/extensions/image-limit.js).
//   node tests/image_limit.mjs
import assert from 'node:assert';
import { readFileSync } from 'node:fs';

// As a data: URL, since node takes a .js file for a module only with a package.json.
const code = readFileSync(new URL('../pi/extensions/image-limit.js', import.meta.url), 'utf8');
const { default: register, dropOldImages, imageLimit } =
  await import('data:text/javascript,' + encodeURIComponent(code));

const image = n => ({ type: 'image', data: `image ${n}`, mimeType: 'image/png' });
// `n` messages with one image each.
const withImages = n => Array.from({ length: n }, (_, i) => ({ role: 'user', content: [image(i)] }));
// The types of all blocks, in order.
const types = messages => messages.flatMap(m => m.content.map(b => b.type));
const kept = messages => types(messages).filter(t => t === 'image').length;

// The oldest go first, half the limit at a time.
{
  assert.equal(dropOldImages(withImages(8), 8), undefined);
  assert.deepEqual(types(dropOldImages(withImages(9), 8)),
    [...Array(4).fill('text'), ...Array(5).fill('image')]);
  assert.equal(kept(dropOldImages(withImages(12), 8)), 8);
  assert.equal(kept(dropOldImages(withImages(13), 8)), 5);
  assert.deepEqual(types(dropOldImages(withImages(3), 1)), ['text', 'text', 'image']);
}

// Several images in one message.
{
  const [message] = dropOldImages([{ role: 'user', content: withImages(10).flatMap(m => m.content) }], 8);
  assert.deepEqual(types([message]), [...Array(4).fill('text'), ...Array(6).fill('image')]);
}

// Everything else is passed on as it was, and the input is not modified.
{
  const text = { type: 'text', text: 'look' };
  const call = { type: 'toolCall', id: '1', name: 'read', arguments: {} };
  const messages = [
    { role: 'user', content: 'plain' },
    { role: 'user', content: [text, image('old')], timestamp: 1 },
    { role: 'assistant', content: [call] },
    { role: 'toolResult', content: [image('new')] },
  ];
  const before = structuredClone(messages);
  const got = dropOldImages(messages, 1);
  assert.deepEqual(messages, before);
  assert.deepEqual([got[0], got[2], got[3]], [before[0], before[2], before[3]]);
  assert.deepEqual(got[1].content[0], text);
  assert.equal(got[1].content[1].type, 'text');
  assert.match(got[1].content[1].text, /at most 1 images per request/);
  assert.equal(got[1].timestamp, 1);
}

// The limit: the model's newest refusal, else the table.
const GLM = 'zai-org/GLM-5.3-Flash';
const refusal = (model, n) => ({
  type: 'message',
  message: {
    role: 'assistant', model, stopReason: 'error',
    errorMessage: `400: {"message":"This model currently accepts at most ${n} images per request, including images in earlier conversation turns."}`,
  },
});
{
  assert.equal(imageLimit(GLM, []), 8);
  assert.equal(imageLimit('a/other', []), undefined);
  assert.equal(imageLimit('a/other', [refusal('a/other', 3), { type: 'compaction' }]), 3);
  assert.equal(imageLimit('a/other', [refusal('a/third', 3)]), undefined);
  assert.equal(imageLimit('a/other', [refusal('a/other', 3), refusal('a/other', 5)]), 5);
  assert.equal(imageLimit(GLM, [refusal(GLM, 4)]), 4);
}

// The hook that pi calls before each request.
{
  const handlers = {};
  register({ on: (event, handler) => { handlers[event] = handler; } });
  const event = { messages: withImages(9) };
  const ctx = { model: { id: GLM }, sessionManager: { getBranch: () => [] } };
  const got = handlers.context(event, ctx);
  assert.ok(kept(got.messages) <= 8 && kept(got.messages) > 0);
  assert.equal(handlers.context(event, { ...ctx, model: undefined }), undefined);
}

console.log('image_limit: ok');
