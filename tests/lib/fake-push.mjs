// A push service for tests. It decrypts what orchestra sends, written from
// RFC 8291 and RFC 8292 and not from orchestra's code.
//   import { startPush } from './fake-push.mjs'
//   node tests/lib/fake-push.mjs <dir>
// The second writes to <dir>: `port`, `subscription.json` (what a browser gives
// the page) and one line of JSON to `pushes` per request. <dir>/status, when it
// exists, is the status it answers with. A request below /silent/ gets no
// answer; its topic is a line in <dir>/silent.
import assert from 'node:assert/strict';
import { createDecipheriv, createECDH, createPublicKey, hkdfSync, randomBytes, verify } from 'node:crypto';
import { appendFileSync, existsSync, readFileSync, renameSync, writeFileSync } from 'node:fs';
import http from 'node:http';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

const b64 = b => Buffer.from(b).toString('base64url');
const from64 = s => Buffer.from(s, 'base64url');

/** The text of an `aes128gcm` body (RFC 8188, one record) for this browser. */
function decrypt(body, browser, auth) {
  const salt = body.subarray(0, 16), size = body.readUInt32BE(16), sender = body.subarray(21, 21 + body[20]);
  const record = body.subarray(21 + body[20]);
  assert.ok(record.length <= size, 'one record');
  const info = Buffer.concat([Buffer.from('WebPush: info\0'), browser.getPublicKey(), sender]);
  const secret = Buffer.from(hkdfSync('sha256', browser.computeSecret(sender), auth, info, 32));
  const derived = (what, length) => Buffer.from(hkdfSync('sha256', secret, salt, `Content-Encoding: ${what}\0`, length));
  const open = createDecipheriv('aes-128-gcm', derived('aes128gcm', 16), derived('nonce', 12));
  open.setAuthTag(record.subarray(-16));
  const padded = Buffer.concat([open.update(record.subarray(0, -16)), open.final()]);
  const end = padded.findLastIndex(b => b !== 0);
  assert.equal(padded[end], 2, 'the last record');
  return padded.subarray(0, end).toString();
}

/** Checks who sent it (RFC 8292); the claims, and the server's public key. */
function sender(header, origin) {
  const [, token, key] = /^vapid t=([^,]+), ?k=(\S+)$/.exec(header);
  const [head, claims, signature] = token.split('.'), point = from64(key);
  assert.deepEqual([point.length, point[0]], [65, 4]);
  const jwk = { kty: 'EC', crv: 'P-256', x: b64(point.subarray(1, 33)), y: b64(point.subarray(33)) };
  const good = verify('sha256', Buffer.from(`${head}.${claims}`), { key: createPublicKey({ key: jwk, format: 'jwk' }), dsaEncoding: 'ieee-p1363' }, from64(signature));
  assert.ok(good, 'the signature');
  assert.equal(JSON.parse(from64(head)).alg, 'ES256');
  const c = JSON.parse(from64(claims)), left = c.exp - Date.now() / 1000;
  assert.equal(c.aud, origin);
  assert.ok(left > 0 && left <= 86400, `expires in ${left} s`);
  return { claims: c, key };
}

/** {origin, subscription, pushes: [{data, claims, key, headers} | {error}], status, stop}.
 *  `seen` is called with each push. */
export async function startPush({ port = 0, status = () => 201, seen = () => {}, silent = () => {} } = {}) {
  const browser = createECDH('prime256v1'), auth = randomBytes(16);
  browser.generateKeys();
  const path = `/push/${b64(randomBytes(24))}`;
  const push = { pushes: [], status };
  const server = http.createServer(async (req, res) => {
    if (req.url.startsWith('/silent/')) { silent(req.headers.topic); return; }
    const parts = [];
    for await (const p of req) parts.push(p);
    let got;
    try {
      assert.deepEqual([req.method, req.url, req.headers['content-encoding']], ['POST', path, 'aes128gcm']);
      const { ttl, urgency, topic } = req.headers;
      // Apple answers 400 BadWebPushTopic to one that is not base64url of something.
      assert.match(topic, /^[\w-]{1,32}$/, 'the topic');
      assert.equal(b64(from64(topic)), topic, 'the topic can be decoded');
      got = { data: JSON.parse(decrypt(Buffer.concat(parts), browser, auth)), ...sender(req.headers.authorization, push.origin), headers: { ttl, urgency, topic } };
    } catch (e) { got = { error: e.message }; }
    push.pushes.push(got);
    seen(got);
    res.writeHead(got.error ? 400 : push.status());
    res.end();
  });
  await new Promise((done, failed) => { server.on('error', failed); server.listen(port, '127.0.0.1', done); });
  push.port = server.address().port;
  push.origin = `http://127.0.0.1:${push.port}`;
  push.subscription = { endpoint: push.origin + path, expirationTime: null, keys: { p256dh: b64(browser.getPublicKey()), auth: b64(auth) } };
  push.stop = () => { server.close(); server.closeAllConnections(); };
  return push;
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const file = name => join(process.argv[2], name);
  const read = (name, otherwise) => (existsSync(file(name)) ? Number(readFileSync(file(name), 'utf8')) : otherwise);
  const push = await startPush({
    status: () => read('status', 201), seen: got => appendFileSync(file('pushes'), `${JSON.stringify(got)}\n`),
    silent: topic => appendFileSync(file('silent'), `${topic}\n`),
  });
  writeFileSync(file('subscription.json'), JSON.stringify(push.subscription));
  writeFileSync(file('port.new'), String(push.port));
  renameSync(file('port.new'), file('port'));
}
