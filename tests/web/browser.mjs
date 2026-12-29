// The web GUI in a real browser: what Rohan does with it, step by step, on the
// real server. Started by browser.sh, which makes the world for it.
//   node tests/web/browser.mjs <chromium|webkit> <laptop|phone>
// Steps wait for what the page shows, never for a time. Each starts where the
// one before it ended.
import assert from 'node:assert/strict';
import { execFile, spawn } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import { existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import http from 'node:http';
import { createRequire } from 'node:module';
import { userInfo } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import { startPush } from '../lib/fake-push.mjs';

const { URL: BASE, TOKEN, BIN, HOME, SHOTS } = process.env;
assert.notEqual(HOME, userInfo().homedir, 'only in a test HOME: start it with browser.sh');
const playwright = createRequire(join(process.env.PLAYWRIGHT || process.cwd(), 'x.js'))('playwright');
const [engine, size] = process.argv.slice(2);
const phone = size === 'phone';
const started = Date.now();

// All of Chromium, not its headless shell: that has no notifications.
const browser = await playwright[engine].launch(engine === 'chromium' ? { channel: 'chromium' } : {});
const { defaultBrowserType, ...iphone } = playwright.devices['iPhone 14'];
const options = phone ? iphone : { viewport: { width: 1280, height: 800 } };
const context = await browser.newContext(options);
// In WebKit, page.route sees nothing of a page that has a service worker: this
// one gets a stand-in, and the step that needs the real one its own window.
const noWorker = engine === 'webkit';
// No browser here has a push service: the page gets the subscription of one in
// this process. As in the iPhone's Safari until `home` is set.
const push = await startPush({ port: Number(process.env.PUSH_PORT) });
await context.addInitScript(([subscription, ios, noWorker]) => {
  const flag = name => localStorage.getItem(`test.${name}`);
  const set = (name, v) => { if (v) localStorage.setItem(`test.${name}`, v); else localStorage.removeItem(`test.${name}`); };
  const define = (on, name, get) => Object.defineProperty(on, name, { configurable: true, get });
  if (ios) define(navigator, 'standalone', () => !!flag('home'));
  function FakeNotification() {}
  FakeNotification.requestPermission = async () => { set('allowed', '1'); return 'granted'; };
  define(FakeNotification, 'permission', () => (flag('allowed') ? 'granted' : 'default'));
  window.Notification = FakeNotification;
  window.PushManager = window.PushManager || function PushManager() {};
  if (!window.ServiceWorkerRegistration) return;
  const current = () => flag('key') && {
    options: { applicationServerKey: Uint8Array.from(flag('key').split(',')).buffer },
    toJSON: () => subscription, unsubscribe: async () => { set('key', null); return true; },
  };
  define(ServiceWorkerRegistration.prototype, 'pushManager', () => ({
    getSubscription: async () => current(),
    subscribe: async o => { set('key', String([...new Uint8Array(o.applicationServerKey)])); return current(); },
  }));
  if (!noWorker) return;
  const registration = Object.create(ServiceWorkerRegistration.prototype, { getNotifications: { value: async () => [] } });
  ServiceWorkerContainer.prototype.register = async () => registration;
  define(ServiceWorkerContainer.prototype, 'ready', async () => registration);
}, [push.subscription, phone, noWorker]);
if (engine === 'chromium') await context.grantPermissions(['notifications']);
const page = await context.newPage();
page.setDefaultTimeout(15000);
// In Chromium, a route that matches nothing, for the whole run. Without any
// route left, Playwright turns interception off, and a request the page sends
// at that moment can hang until the page gives up on it.
if (engine === 'chromium') await page.route('**/no-such-address', r => r.abort());
let crashed = false;
page.on('crash', () => { crashed = true; });
const errors = [];
page.on('pageerror', e => {
  // WebKit says this of a request that a reload cuts.
  if (!/access control checks/.test(e.message)) errors.push(`error: ${e.message}`);
});
// Not the page's: no touchstart listener of the page cancels the event. That of
// Playwright's tap() does, when the target moved under the finger, and it then
// taps again. Chromium reports it when the list still scrolls.
const TAP_AGAIN = 'Ignored attempt to cancel a touchstart event with cancelable=false, for example because scrolling is in progress and cannot be interrupted.';
page.on('console', m => {
  if (m.text() === TAP_AGAIN) return;
  // A refused or cut request is part of some steps; the browser reports each one.
  if (m.type() === 'error' && !/Failed to load resource|network connection was lost|access control checks|ERR_FAILED|interactive-widget/.test(m.text())) errors.push(`console: ${m.text()}`);
});

let nr = 0, now = 'start', again = null; // the server started again
// What became of the last requests that change something, for a failed step.
// Never their bodies or headers: those hold the token.
const requests = [];
const note = (r, what) => {
  if (r.method() === 'GET') return;
  requests.push(`${Date.now() - started} ms  ${now}: ${r.method()} ${new URL(r.url()).pathname}${what}`);
  if (requests.length > 30) requests.shift();
};
page.on('request', r => note(r, ''));
page.on('response', r => note(r.request(), ` -> ${r.status()}`));
page.on('requestfailed', r => note(r, ` -> requestfailed: ${r.failure()?.errorText}`));
async function shot(name) {
  if (!SHOTS) return;
  mkdirSync(SHOTS, { recursive: true });
  await page.screenshot({ path: join(SHOTS, `${engine}-${size}-${String(++nr).padStart(2, '0')}-${name.replace(/\W+/g, '-')}.png`) }).catch(() => {});
}
async function step(name, f) {
  const at = Date.now();
  now = name;
  await f();
  await shot(name);
  assert.deepEqual(errors, [], 'the page reported errors');
  console.log(`  PASS: ${name} (${Date.now() - at} ms)`);
}

// ---- the page ----

const show = l => l.waitFor({ state: 'visible' });
const gone = l => l.waitFor({ state: 'detached' });
const button = (name, root = page) => root.getByRole('button', { name, exact: true });
const box = () => page.locator('.dock textarea');
const newBox = () => page.locator('.new-in textarea');
const send = () => page.locator('.dock .cbox-send:not(.stop)').click(); // Stop stands there while the agent works
const mine = text => page.locator('.thread .msg.user', { hasText: text });
const answer = text => page.locator('.thread .msg.agent', { hasText: `You said: ${text}` });
const go = hash => page.evaluate(h => { location.hash = h; }, hash);
/** Asks `f` again and again until it gives something true. */
async function until(what, f, ms = 15000) {
  const end = Date.now() + ms;
  for (;;) {
    const v = await f();
    if (v) return v;
    if (Date.now() > end) throw new Error(`not in ${ms} ms: ${what}`);
    await new Promise(r => setTimeout(r, 100));
  }
}
/** A press on a button of the box must leave the focus in the field, or the phone's keyboard closes. */
const focusKept = async after => assert.ok(await box().evaluate(el => document.activeElement === el), `the field has the focus after ${after}`);
const boxIs = (l, text) => until(`the box holds "${text}"`, async () => await l.inputValue() === text);
async function openMenu() {
  if (phone) {
    await button('Menu').click();
    await show(page.locator('.drawer-open .side'));
  }
}
/** Opens the list of projects and each named one in it; the sidebar is on screen. */
async function unfold(...names) {
  const open = async l => { if (await l.getAttribute('aria-expanded') === 'false') await l.click(); };
  await open(page.locator('.projects-toggle'));
  for (const name of names) await open(group(name).locator('.group-toggle'));
}
const group = name => page.locator('.projects .project', { has: page.locator('.group-toggle .ellipsis', { hasText: new RegExp(`^${name}$`) }) });
async function openChat(title, project = 'web') {
  await openMenu();
  await unfold(project);
  await page.locator('.side-list .project .row a', { hasText: title }).click();
  await show(page.locator('.chat-head h1', { hasText: title }));
  if (phone) await gone(page.locator('.drawer-open'));
}
async function pickModel(name) {
  await page.getByLabel('Search models').fill(name);
  await page.locator('.mp-list [role=option]', { hasText: name }).first().click();
}

// ---- a small app, to be a space ----

const APP_PAGE = `<!doctype html><meta charset="utf-8"><meta name="viewport" content="width=device-width"><title>Demo</title>
<h1>Demo app</h1><ul id="out"></ul><input placeholder="Type here"><script src="/app.js"></script>`;
const APP_SCRIPT = `
const out = (what, text) => { document.getElementById('out').append(Object.assign(document.createElement('li'), { textContent: what + ': ' + text })); };
fetch('/api/hello').then(r => r.text()).then(t => out('fetch', t));
fetch('/api/echo', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ n: 42 }) }).then(r => r.json()).then(j => out('echo', j.n));
const ticks = new EventSource('/api/ticks');
ticks.onmessage = e => { if (e.data === 'two') out('ticks', e.data); };
new WebSocket(location.origin.replace('http', 'ws') + '/ws').onmessage = e => out('socket', e.data);`;

/** An app that knows nothing of orchestra: {address, seen, stop}; `seen` has the headers it got. */
async function startApp() {
  const seen = [], sockets = new Set();
  const server = http.createServer((req, res) => {
    seen.push({ path: req.url, method: req.method, headers: req.headers });
    const say = (type, body, more) => { res.writeHead(200, { 'Content-Type': type, ...more }); res.end(body); };
    if (req.url === '/') {
      say('text/html', APP_PAGE, { 'X-Frame-Options': 'DENY', 'Set-Cookie': 'sid=1; Path=/',
        // Inline styles only for Playwright, which adds one for each picture.
        'Content-Security-Policy': "default-src 'self'; style-src 'self' 'unsafe-inline'; frame-ancestors 'none'" });
    } else if (req.url === '/app.js') say('text/javascript', APP_SCRIPT);
    else if (req.url === '/api/hello') say('text/plain', 'hello');
    else if (req.url === '/api/echo') {
      res.writeHead(200, { 'Content-Type': 'application/json' });
      req.pipe(res);
    } else if (req.url === '/api/ticks') {
      res.writeHead(200, { 'Content-Type': 'text/event-stream' });
      res.write('data: one\n\n');
      setTimeout(() => res.write('data: two\n\n'), 100); // and it stays open
    } else { res.writeHead(404); res.end(); }
  });
  server.on('upgrade', (req, socket) => {
    seen.push({ path: req.url, method: req.method, headers: req.headers });
    const key = createHash('sha1').update(`${req.headers['sec-websocket-key']}258EAFA5-E914-47DA-95CA-C5AB0DC85B11`).digest('base64');
    socket.write(`HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${key}\r\n\r\n`);
    socket.write(Buffer.concat([Buffer.from([0x81, 2]), Buffer.from('hi')]));
  });
  server.on('connection', s => { s.on('error', () => {}); sockets.add(s); s.on('close', () => sockets.delete(s)); });
  await new Promise(done => server.listen(0, '127.0.0.1', done));
  return {
    address: `127.0.0.1:${server.address().port}`, seen,
    stop: () => { server.close(); sockets.forEach(s => s.destroy()); },
  };
}

/** mock.mjs on three free ports in a row, below those the system gives out. */
async function startMock() {
  for (let i = 0; i < 5; i++) {
    const port = 20000 + Math.floor(Math.random() * 10000);
    const child = spawn(process.execPath, [fileURLToPath(new URL('mock.mjs', import.meta.url)), String(port)], { stdio: 'ignore' });
    let ended = false;
    child.on('exit', () => { ended = true; });
    const address = `http://127.0.0.1:${port}`;
    const runs = n => fetch(`http://127.0.0.1:${port + n}/`).then(r => r.ok, () => false);
    await until('the mock runs', async () => ended || ((await runs(0)) && (await runs(1)) && (await runs(2))));
    if (!ended) return { address, stop: () => child.kill() };
  }
  throw new Error('no free ports for the mock');
}

// ---- the server, asked beside the page ----

const api = async path => {
  const r = await fetch(`${BASE}/api/v2/${path}`, { headers: { Authorization: `Bearer ${TOKEN}` } });
  assert.equal(r.status, 200, path);
  return r.json();
};
const tasks = async title => (await api('state')).tasks.filter(t => t.title.includes(title));
const said = async (chat, text) => (await api(`chats/${chat}`)).items.filter(i => i.type === 'user' && i.text === text).length;
const KEPT = 'Your text is kept';
const kept = () => page.locator('.toast', { hasText: KEPT });
const sql = q => promisify(execFile)('sqlite3', ['-cmd', '.timeout 5000', `${HOME}/.orchestra/orchestra.db`, q]);
/** Presses Send and tells, one frame later, whether the note of the failed send still shows. */
const sendAgain = root => page.evaluate(([r, text]) => new Promise(done => {
  document.querySelector(`${r} .cbox-send`).click();
  requestAnimationFrame(() => done([...document.querySelectorAll('.toast')].some(t => t.textContent.includes(text))));
}), [root, KEPT]);

// ---- the steps ----

let app = null;

try {
  await step('sign in', async () => {
    await page.goto(`${BASE}/#/settings`);
    await page.getByLabel('Token').fill('wrong');
    await button('Sign in').click();
    await show(page.getByText('That is not the token.'));
    await page.getByLabel('Token').fill(TOKEN);
    await button('Sign in').click();
    await show(page.getByRole('heading', { name: 'Settings' })); // the address it was opened with
  });

  await step('settings and a new project', async () => {
    await page.getByRole('radio', { name: 'Dark' }).click();
    assert.equal(await page.evaluate(() => document.documentElement.dataset.theme), 'dark');
    await page.getByRole('radio', { name: 'System' }).click();
    const model = page.locator('.pn-row', { hasText: 'Used where nothing else is set' }).getByRole('button');
    await model.click();
    await pickModel('sonnet');
    await show(model.filter({ hasText: 'sonnet' }));
    assert.match((await api('state')).default_model, /sonnet/);
    await button('New project', page.locator('.pn-page')).click();
    await page.getByLabel('Name').fill('web');
    await page.getByLabel('Repository').fill('~/repo');
    await button('Create').click();
    await show(page.locator('.pn-head h1', { hasText: 'web' }));
    await show(page.getByText(`${HOME}/repo`));
    // The project's own model for a phase.
    const models = page.locator('.pn-section', { hasText: 'new agents of this project' });
    const plan = models.locator('.pn-row', { has: page.getByText('Plan', { exact: true }) }).getByRole('button');
    const planBefore = (await api('state')).phases.find(p => p.key === 'plan').model;
    await plan.click();
    await pickModel('haiku');
    await show(plan.filter({ hasText: 'haiku' }));
    const state = await api('state');
    const own = Object.fromEntries(state.projects.map(p => [p.name, p.models]));
    assert.match(own.web.plan, /haiku/);
    for (const [name, m] of Object.entries(own)) if (name !== 'web') assert.deepEqual(m, {}, name);
    assert.equal(state.phases.find(p => p.key === 'plan').model, planBefore);
    await plan.click();
    await page.locator('.mp-list').getByRole('option', { name: /^Default/ }).click();
    await show(plan.filter({ hasText: 'Default' }));
    assert.deepEqual((await api('state')).projects.find(p => p.name === 'web').models, {});
  });

  await step('a known repository, and the model behind pi', async () => {
    await go('#/new?project=default');
    await button('Choose repository').click();
    await button(/repo$/, page.locator('.pn-known')).click();
    await gone(page.locator('.pn-known'));
    await show(page.locator('.new-chips .pn-chip', { hasText: /^repo$/ }));
    await page.locator('.new-chips').getByTitle(`${HOME}/repo`).click();
    await page.getByLabel('Or another folder on this machine').fill('');
    await button('Use it').click();
    await show(button('Choose repository'));
    assert.equal((await api('state')).pi_model, 'sail/zai-org/GLM-5.3');
    await go('#/project/web');
    await show(page.locator('.pn-head h1', { hasText: 'web' }));
  });

  await step('notifications on this device', async () => {
    await go('#/settings');
    const row = page.locator('.pn-row', { hasText: 'Notifications on this device' });
    const toggle = page.getByRole('switch', { name: 'Notifications on this device' });
    const flip = () => page.locator('.toggle', { has: toggle }).locator('.toggle-track').click();
    await show(row);
    if (phone) {
      await show(row.getByText('tap Share, then Add to Home Screen'));
      assert.ok(await toggle.isDisabled());
      await page.evaluate(() => localStorage.setItem('test.home', '1'));
      await page.reload();
    }
    await show(row.getByText('When an orchestrator needs you'));
    const device = page.locator('.pn-row', { hasText: phone ? 'iPhone' : ' on ' }).filter({ has: button(/^Remove /) });
    const isOn = on => until(`it is ${on ? 'on' : 'off'}`, async () => await toggle.isEnabled() && await toggle.isChecked() === on);
    await isOn(false);
    await flip();
    await isOn(true);
    await show(device.getByText('Nothing sent yet'));
    await button('Send a test').click();
    await show(device.getByText('Last sent just now'));
    assert.equal(push.pushes.length, 1);
    assert.equal(push.pushes[0].error, undefined);
    assert.equal(push.pushes[0].data.body, 'This is a test.');
    // It fails, and says why.
    push.status = () => 403;
    await button('Send a test').click();
    await show(device.locator('.pn-bad'));
    push.status = () => 201;
    await shot('a device with an error');
    const renewed = page.waitForResponse(r => r.request().method() === 'PUT' && r.url().includes('/push/devices/'));
    await page.reload();
    assert.equal((await renewed).status(), 200);
    await isOn(true);
    assert.match((await api('push')).devices[0].error, /answered 403/, 'the reason stays when the page starts');
    await show(device.locator('.pn-bad'));
    await button(/^Remove /, device).click();
    await gone(device);
    await isOn(false);
    assert.equal(await page.evaluate(() => localStorage.getItem('test.key')), null, 'the browser gave it up');
    await flip();
    await isOn(true);
    await flip();
    await isOn(false);
    assert.deepEqual((await api('push')).devices, []);
    await go('#/project/web');
    await show(page.locator('.pn-head h1', { hasText: 'web' }));
  });

  await step('a task, Send pressed twice', async () => {
    await button('New task', page.locator('.pn-head')).click();
    await newBox().fill('Alpha task');
    await page.locator('.new-in .cbox-send').dblclick();
    await show(page.locator('.chat-head h1', { hasText: 'Alpha task' }));
    assert.equal((await api('state')).tasks.length, 1);
  });

  await step('a task whose answer got lost, sent again', async () => {
    await go('#/new?project=web');
    await newBox().fill('Beta task');
    await page.route('**/api/v2/tasks', async route => { await route.fetch(); await route.abort(); }, { times: 1 });
    await page.locator('.new-in .cbox-send').click();
    await show(kept());
    await boxIs(newBox(), 'Beta task');
    assert.equal((await tasks('Beta task')).length, 1); // it did arrive
    assert.equal(await sendAgain('.new-in'), false, 'the note goes with the second send');
    await show(page.locator('.chat-head h1', { hasText: 'Beta task' }));
    assert.equal((await api('state')).tasks.length, 2);
  });

  const [alpha] = await tasks('Alpha task'), [beta] = await tasks('Beta task');
  const A = alpha.chats[0], B = beta.chats[0];

  await step('the sidebar', async () => {
    await openChat('Alpha task');
    await openChat('Beta task');
    if (phone) return;
    await page.getByRole('button', { name: /^Hide the sidebar/ }).click();
    await show(page.locator('.app.no-side'));
    await page.getByRole('button', { name: /^Show the sidebar/ }).click();
    await gone(page.locator('.app.no-side'));
    await page.keyboard.press('Control+k');
    await page.getByRole('combobox', { name: 'Search' }).fill('alpha');
    await page.keyboard.press('Enter');
    await show(page.locator('.chat-head h1', { hasText: 'Alpha task' }));
  });

  await step('the message box is one line', async () => {
    const parts = root => page.evaluate(r => {
      const at = s => {
        const { left, right, top, bottom, width, height } = document.querySelector(`${r} ${s}`).getBoundingClientRect();
        return { left, right, top, bottom, width, height, middle: (top + bottom) / 2 };
      };
      return { all: at('.cbox'), image: at('[aria-label="Add images"]'), field: at('textarea'), send: at('.cbox-send') };
    }, root);
    const near = (a, b, what, by = 1) => assert.ok(Math.abs(a - b) <= by, `${what}: ${a} and ${b}`);
    const oneLine = async root => {
      const { all, image, field, send: go } = await parts(root);
      assert.ok(image.right <= field.left && field.right <= go.left, 'image, field, Send from left to right');
      for (const [name, p] of Object.entries({ image, field, send: go })) near(p.middle, all.middle, `${name} in the middle`);
      assert.ok(all.height <= (phone ? 58 : 54), `an empty box is ${all.height} px high`);
      assert.ok(field.width > all.width * 0.6, `the field is ${field.width} of ${all.width} px wide`);
    };

    await go('#/new?project=web');
    await show(newBox());
    await oneLine('.new-in');
    await shot('an empty new task');

    await openChat('Alpha task');
    await oneLine('.dock');
    await shot('an empty box');
    const before = await parts('.dock');
    await box().fill(['one', 'two', 'three', 'four', 'five', 'six'].join('\n'));
    const tall = await parts('.dock');
    assert.ok(tall.field.height >= 6 * 24, `six lines are ${tall.field.height} px high`);
    near(tall.all.bottom, before.all.bottom, 'the box grows upward');
    near(tall.image.bottom, before.image.bottom, 'the image button stays');
    near(tall.send.bottom, before.send.bottom, 'Send stays');
    await shot('a tall box');

    // A press in the field places the caret, also when it has the focus already.
    await box().focus();
    await box().evaluate(el => el.setSelectionRange(el.value.length, el.value.length));
    const press = { position: { x: 10, y: 20 } }; // the first line
    if (phone) await box().tap(press); else await box().click(press);
    await until('the caret is in the first line', () => box().evaluate(el => el.selectionStart <= 3));

    const chooser = page.waitForEvent('filechooser');
    const add = button('Add images', page.locator('.dock'));
    if (phone) await add.tap(); else await add.click();
    await chooser;
    await focusKept('a press on Add images');

    if (phone) {
      await box().evaluate(el => el.blur());
      await page.locator('.dock .cbox-row').tap({ position: { x: 20, y: 10 } }); // above the image button
      await focusKept('a tap beside the tall text');
      assert.ok(await box().evaluate(el => parseFloat(getComputedStyle(el).fontSize)) >= 16, 'iOS does not zoom in');
      const missed = await page.evaluate(() => ['[aria-label="Add images"]', '.cbox-send'].filter(s => {
        const b = document.querySelector(`.dock ${s}`), r = b.getBoundingClientRect();
        const x = (r.left + r.right) / 2, y = (r.top + r.bottom) / 2;
        return [[-21, 0], [21, 0], [0, -21], [0, 21]].some(([dx, dy]) => !b.contains(document.elementFromPoint(x + dx, y + dy)));
      }));
      assert.deepEqual(missed, [], '44 px to press');
      // As high as the page is with the iPhone's keyboard open. Playwright's
      // WebKit crashes when the window changes: there, set what fitViewport()
      // in main.js sets.
      const full = page.viewportSize();
      const windowHeight = height => (engine === 'chromium'
        ? page.setViewportSize({ width: full.width, height })
        : page.evaluate(([h, open]) => {
          document.documentElement.style.setProperty('--app-h', `${h}px`);
          document.documentElement.classList.toggle('kb', open);
        }, [height, height < full.height]));
      await windowHeight(380);
      await until('the box is right above the keyboard', async () => {
        const { all } = await parts('.dock');
        return all.bottom <= 380 && all.bottom >= 380 - 12;
      });
      await shot('over the keyboard');
      await windowHeight(full.height);
    }

    await page.locator('.dock input[type=file]').setInputFiles(new URL('../../tui/web/icons/icon-192.png', import.meta.url).pathname);
    await show(page.locator('.dock .thumb img'));
    const { image } = await parts('.dock');
    assert.ok((await page.locator('.dock .thumb').boundingBox()).y < image.top, 'images stand over the line');
    await button('Remove image', page.locator('.dock')).click();
    await gone(page.locator('.dock .thumb'));
    await box().fill('');
    await until('the box is one line again', async () => (await parts('.dock')).all.height === before.all.height);
    await openChat('Beta task'); // the next step opens Alpha
  });

  await step('send and reply', async () => {
    await openChat('Alpha task');
    await box().fill('hello there');
    if (phone) {
      await page.locator('.dock .cbox-send').tap();
      await focusKept('Send');
    } else await box().press('Enter');
    await boxIs(box(), '');
    await show(answer('hello there'));
    await gone(page.locator('.pendings .msg')); // it is in the conversation, and only there
    assert.equal(await mine('hello there').count(), 1);
  });

  await step('<br> is a line break, other tags are text', async () => {
    const [cell, text, code, block, other] = await page.evaluate(async () => {
      const { toHtml } = await import(new URL('js/md.js', document.baseURI).href);
      return ['| a |\n|---|\n| ensoul (1 of 1)<br>proximal (16 of 16) |', 'a<br/>b<BR />c', '`a<br>b`', '```\na<br>b\n```',
        '<b>x</b> <br onclick=y> <img src=x>'].map(toHtml);
    });
    assert.match(cell, /<td>ensoul \(1 of 1\)<br>proximal \(16 of 16\)<\/td>/);
    assert.match(text, /<p>a<br>b<br>c<\/p>/);
    assert.match(code, /<code>a&lt;br&gt;b<\/code>/);
    assert.match(block, /<code>a&lt;br&gt;b\n?<\/code>/);
    assert.match(other, /<p>&lt;b&gt;x&lt;\/b&gt; &lt;br onclick=y&gt; &lt;img src=x&gt;<\/p>/);
  });

  await step('a delivered message shows once', async () => {
    // Its outbox row goes a moment after the agent has it. Put one there, so
    // that the page sees both for the first time at once.
    const item = (await api(`chats/${A}`)).items.find(i => i.type === 'user' && i.text === 'hello there');
    const row = (id, at) => sql(`INSERT INTO outbox (id, session_id, kind, text, state, created_at, tried_at)
      VALUES ('${id}', '${A}', 'reply', 'hello there', 'sending', ${at}, ${at})`);
    await row('late-row', item.at);
    await until('the server tells of the row', async () => (await api(`chats/${A}`)).outbox.length === 1);
    await page.reload();
    await show(answer('hello there'));
    assert.equal(await mine('hello there').count(), 1);
    // The same words sent later are another message.
    await row('new-row', item.at + 1);
    await show(page.locator('.pending.sending .msg', { hasText: 'hello there' }));
    assert.equal(await mine('hello there').count(), 2);
    await sql("DELETE FROM outbox WHERE id IN ('late-row', 'new-row')");
    await gone(page.locator('.pendings .msg'));
  });

  await step('a "!" command shows its output while it runs', async () => {
    const command = 'seq -f "line %g" 9; echo "Open https://example.com/device?code=1"; seq 9; while [ ! -e ~/shell-go ]; do sleep 0.2; done; echo finished';
    const out = page.locator('.shell-out');
    const once = async () => {
      assert.equal(await out.count(), 1);
      assert.equal(await mine('! seq -f').count(), 1);
    };
    await box().fill(`! ${command}`);
    await send();
    const link = out.locator('a[href="https://example.com/device?code=1"]');
    await link.scrollIntoViewIfNeeded();
    await show(link);
    await show(out.filter({ hasText: 'line 1' }));
    await gone(page.locator('.pendings .msg'));
    await once();
    await show(page.locator('.activity', { hasText: 'Working…' }));
    await shot('a command runs');
    writeFileSync(`${HOME}/shell-go`, '');
    const ended = async () => {
      await show(out.filter({ hasText: 'finished' }));
      await show(page.locator('.thread .msg.agent', { hasText: 'Command done' }));
      await once();
      assert.equal(await page.getByText('<bash-').count(), 0);
      assert.ok(await out.evaluate(el => el.scrollHeight - el.scrollTop - el.clientHeight < 2), 'the output is at its end');
    };
    await ended();
    await page.reload();
    await ended();
  });
  await step('a message after a stopped "!" command is not part of it', async () => {
    const out = page.locator('.shell-out', { hasText: 'Waiting for the code' });
    const activity = page.locator('.activity', { hasText: 'Working…' });
    const interrupted = page.locator('.thread .note', { hasText: 'Interrupted' });
    await box().fill('! echo "Waiting for the code"; while :; do sleep 0.2; done');
    await send();
    await show(out);
    await show(activity);
    await button('Stop the agent').click();
    await activity.waitFor({ state: 'detached', timeout: 5000 });
    await show(interrupted);
    await shot('a stopped command');
    // Longer than a command that only left the screen is kept.
    const end = Date.now() + 11000;
    while (Date.now() < end) {
      assert.deepEqual([await out.count(), await interrupted.count(), await activity.count()], [1, 1, 0]);
      await new Promise(r => setTimeout(r, 500));
    }
    await box().fill('say hi');
    await send();
    await show(answer('say hi'));
    await gone(out);
    await gone(interrupted);
    assert.equal(await page.locator('.shell-out, .msg.user .mono', { hasText: 'say hi' }).count(), 0);
  });

  await step('a prompt without options', async () => {
    const terminal = () => page.getByLabel('Terminal', { exact: true }).or(page.getByRole('button', { name: 'Terminal', exact: true }))
      .or(page.getByRole('menuitem', { name: 'Terminal', exact: true }));
    assert.equal(await terminal().count(), 0);
    if (phone) {
      await button('More', page.locator('.chat-head')).click();
      await show(page.getByRole('menuitem').first());
      assert.equal(await terminal().count(), 0);
      await page.locator('.backdrop').click({ position: { x: 10, y: 10 } }); // beside the sheet
      await gone(page.getByRole('menuitem').first());
    }
    await box().fill('open a panel');
    await send();
    const ask = page.getByRole('region', { name: 'Question' });
    await show(ask.getByText('Total cost: $1.23'));
    await shot('a panel');
    await button('Down', ask).click();
    await ask.getByLabel('Your answer').fill('abc');
    await button('Answer', ask).click();
    const typed = `${HOME}/fake-panel-keys`;
    await until('the agent has the answer', () => existsSync(typed) && readFileSync(typed, 'utf8').includes('abc'));
    await button('Esc', ask).click();
    await gone(ask);
    await show(page.locator('.thread .msg.agent', { hasText: 'Panel closed' }));
  });

  await step('each chat keeps its own draft', async () => {
    await box().fill('draft for alpha');
    await openChat('Beta task');
    await boxIs(box(), '');
    await box().fill('draft for beta');
    await openChat('Alpha task');
    await boxIs(box(), 'draft for alpha');
    await page.reload();
    await boxIs(box(), 'draft for alpha');
    await openChat('Beta task');
    await boxIs(box(), 'draft for beta');
  });

  await step('a slow send goes to the chat it was written in', async () => {
    await openChat('Alpha task');
    let release;
    const held = new Promise(r => { release = r; });
    await page.route('**/messages', async route => { await held; await route.continue(); }, { times: 1 });
    await send();
    await openChat('Beta task');
    await boxIs(box(), 'draft for beta');
    await box().fill('beta, written meanwhile');
    release();
    await until('alpha has it', () => said(A, 'draft for alpha'));
    assert.equal(await box().inputValue(), 'beta, written meanwhile');
    await openChat('Alpha task');
    await boxIs(box(), '');
    await show(answer('draft for alpha'));
    assert.equal(await said(B, 'draft for alpha'), 0);
  });

  await step('a cut request is sent again', async () => {
    await page.route('**/messages', r => r.abort('connectionreset'), { times: 1 });
    await box().fill('cut on the way');
    await send();
    await show(answer('cut on the way'));
    assert.equal(await said(A, 'cut on the way'), 1);
    assert.equal(await kept().count(), 0);
    // It arrived, and only the answer got lost.
    const text = 'cut on the way back';
    await page.route('**/messages', async r => { await r.fetch(); await r.abort('connectionreset'); }, { times: 1 });
    await box().fill(text);
    await send();
    await boxIs(box(), '');
    await until('alpha has it', () => said(A, text));
    assert.equal(await said(A, text), 1);
    await until('nothing is on its way', async () => !(await api(`chats/${A}`)).outbox.length);
    assert.equal(await said(A, text), 1);
    await show(answer(text));
  });

  await step('a busy database holds a message up, and does not lose it', async () => {
    const text = 'while it is locked';
    // Longer than the 5 s orchestra waits for the database.
    const lock = spawn('python3', ['-c', `import sqlite3, sys, time
db = sqlite3.connect(sys.argv[1], isolation_level=None)
db.execute("BEGIN IMMEDIATE")
print("held", flush=True)
time.sleep(7)
db.execute("COMMIT")`, `${HOME}/.orchestra/orchestra.db`], { stdio: ['ignore', 'pipe', 'inherit'] });
    const ended = new Promise((done, failed) => { lock.on('exit', done); lock.on('error', failed); });
    await Promise.race([
      new Promise(held => lock.stdout.on('data', d => { if (String(d).includes('held')) held(); })),
      ended.then(code => { throw new Error(`the lock ended early: ${code}`); }),
    ]);
    await box().fill(text);
    await send();
    await until('alpha has it', () => said(A, text), 30000);
    assert.equal(await said(A, text), 1);
    await boxIs(box(), '');
    assert.equal(await kept().count(), 0);
    assert.equal(await page.locator('.cbox-failed').count(), 0);
    assert.equal(await ended, 0);
    await until('nothing is on its way', async () => !(await api(`chats/${A}`)).outbox.length);
    assert.equal(await said(A, text), 1);
    await show(answer(text));
  });

  await step('a message that was not sent stays marked', async () => {
    const mark = title => page.locator('.side-list .project .row', { hasText: title }).locator('.row-unsent');
    const line = page.locator('.dock .cbox-failed', { hasText: 'Not sent' });
    await page.route('**/messages', r => r.abort('connectionreset'));
    await box().fill('marked');
    await send();
    await openChat('Beta task');
    await show(kept());
    await gone(kept());
    await openMenu();
    await show(mark('Alpha task'));
    assert.equal(await mark('Beta task').count(), 0);
    await shot('marked in the sidebar');
    if (phone) { await button('Close').click(); await gone(page.locator('.drawer-open')); }
    await openChat('Alpha task');
    await show(line);
    await page.reload();
    await show(line);
    await boxIs(box(), 'marked');
    await shot('marked in its box');
    await page.unroute('**/messages');
    await send();
    await show(answer('marked'));
    assert.equal(await said(A, 'marked'), 1);
    await gone(page.locator('.cbox-failed'));
    await gone(page.locator('.row-unsent'));
    await boxIs(box(), '');
  });

  await step('not delivered: Resend and Discard', async () => {
    // Orchestra gives up after some 15 s: both chats at the same time.
    const drop = `${HOME}/fake-drop`, failed = page.locator('.pending.failed');
    const lost = () => failed.getByText('Not delivered').waitFor({ timeout: 60000 });
    writeFileSync(drop, '');
    await box().fill('throw me away');
    await send();
    await openChat('Beta task');
    await box().fill('send me again');
    await send();
    await lost();
    await shot('not delivered');
    await openChat('Alpha task');
    await lost();
    rmSync(drop);
    await button('Discard', failed).click();
    await gone(failed);
    assert.equal(await said(A, 'throw me away'), 0);
    // A command from Claude Code's queue, after a switch: it is never sent.
    await sql(`INSERT INTO outbox (id, session_id, kind, text, state, error, created_at)
      VALUES ('a-command', '${A}', 'command', '/compact', 'failed', 'a command for Claude Code; it was not run', ${Math.floor(Date.now() / 1000)})`);
    await failed.getByText('it was not run').waitFor();
    assert.equal(await button('Resend', failed).count(), 0);
    await button('Discard', failed).click();
    await gone(failed);
    await openChat('Beta task');
    await button('Resend', failed).click();
    await show(answer('send me again'));
    await gone(page.locator('.pendings .msg'));
    assert.equal(await said(B, 'send me again'), 1);
  });

  // Chromium's worker, given a push as the push service would.
  const worker = () => context.serviceWorkers().find(w => w.url() === `${BASE}/sw.js`);
  const shown = () => worker().evaluate(async () => (await self.registration.getNotifications()).map(n => n.tag));
  /** A notification about `task` comes while another chat is open, and is tapped. */
  async function tapped(task) {
    if (engine !== 'chromium') return;
    const { needs } = await api('state');
    const { tag, chat_id: chat } = needs.find(n => n.task_id === task.id);
    const cdp = await context.newCDPSession(page);
    const registration = new Promise(done => {
      cdp.on('ServiceWorker.workerRegistrationUpdated', e => { if (e.registrations[0]) done(e.registrations[0].registrationId); });
    });
    await cdp.send('ServiceWorker.enable');
    const data = JSON.stringify({ title: task.title, body: 'Approve the plan', tag, href: `#/chat/${chat}`, open: [tag], count: 1 });
    const isShown = () => until('it is shown', async () => (await shown()).includes(tag), 4000);
    const deliver = async () => {
      await cdp.send('ServiceWorker.deliverPushMessage', { origin: BASE, registrationId: await registration, data });
      await isShown();
    };
    // Under load Chromium at times forgets one that the worker has shown and nobody closed.
    const arrives = () => deliver().catch(() => deliver()).catch(() => deliver());
    await arrives();
    await openChat('Alpha task');
    await worker().evaluate(async t => {
      const [notification] = await self.registration.getNotifications({ tag: t });
      self.dispatchEvent(new NotificationEvent('notificationclick', { notification }));
    }, tag);
    await show(page.locator('.chat-head h1', { hasText: task.title }));
    await arrives(); // it goes when the plan is approved
    await cdp.detach();
  }

  await step('approve a plan', async () => {
    const dir = `${HOME}/.orchestra/tasks/${beta.id}`;
    mkdirSync(dir, { recursive: true });
    writeFileSync(`${dir}/plan.md`, '> status: ready; waiting_for: rohan; round: 1\n# The plan\n\nDo **this**.\n');
    const bar = page.locator('.dock').getByRole('region', { name: 'Approval' });
    await show(bar.getByText('The plan is ready for your approval'));
    // The page a notification about several things opens.
    await go('#/needs');
    const need = page.locator('.wants-page .want', { hasText: 'Beta task' });
    await show(need.getByText('Approve the plan'));
    if (phone) {
      const rename = async title => assert.equal((await fetch(`${BASE}/api/v2/chats/${B}/rename`, {
        method: 'POST', headers: { Authorization: `Bearer ${TOKEN}` }, body: JSON.stringify({ title }),
      })).status, 200);
      await rename(`Beta task ${'with a long title '.repeat(8)}`);
      await show(need.getByText('with a long title'));
      const { x, width } = await need.boundingBox();
      assert.ok(x >= 0 && x + width <= page.viewportSize().width, `a long entry ends at ${x + width}`);
      await shot('needs you with a long title');
      await rename('Beta task');
      await gone(need.getByText('with a long title'));
    }
    await shot('needs you');
    await need.click();
    await show(bar.getByText('The plan is ready for your approval'));
    await tapped(beta);
    await button('Read', bar).click();
    await show(page.locator('.stage-panel').getByRole('heading', { name: 'The plan' }));
    await shot('a document');
    await page.goBack();
    await button('Approve', bar).click();
    await show(answer('Approved: go ahead with the plan.'));
    writeFileSync(`${dir}/plan.md`, '> status: done; waiting_for: none; round: 1\n# The plan\n'); // as its orchestrator does
    if (engine === 'chromium') await until('its notification is gone', async () => (await shown()).length === 0);
    await go('#/needs');
    await show(page.getByText('Nothing needs you now.'));
    await openChat('Beta task');
  });

  // What the agent asks: the screens and inputs are those of a real Claude Code.
  const asks = page.locator('.dock .bar.ask');
  const title = text => show(asks.locator('.ask-title', { hasText: text }));
  const option = label => asks.locator('.ask-options button', { hasText: new RegExp(`${label}`) });
  const say = async text => { await box().fill(text); await send(); };
  const answers = () => readFileSync(`${HOME}/fake-answers`, 'utf8').trim().split('\n');
  const command = JSON.parse(readFileSync(new URL('../../tui/src/web/fixtures/rm.hook.json', import.meta.url), 'utf8')).tool_input.command;

  await step('a permission card', async () => {
    await openChat('Alpha task');
    await say('ask run');
    await title('Run this command?');
    assert.equal(await asks.locator('.ask-body').textContent(), command);
    assert.equal(await asks.locator('.ask-reason').count(), 2);
    assert.doesNotMatch(await asks.innerText(), /│/);
    const timer = asks.locator('.ask-left');
    await timer.filter({ hasText: /Blocked automatically in 0:\d\d/ }).waitFor({ timeout: 5000 });
    const before = await timer.innerText();
    await until('the time goes on', async () => await timer.innerText() !== before, 2500);
    const { width, height } = page.viewportSize();
    const inWindow = b => b.x >= 0 && b.y >= 0 && b.x + b.width <= width && b.y + b.height <= height;
    assert.ok(inWindow(await timer.boundingBox()), 'the timer is in the window');
    const [card, reason, body] = await Promise.all(['.ask-card', '.ask-reason', '.ask-body'].map(s => asks.locator(s).first().boundingBox()));
    assert.ok(reason.y >= card.y && reason.y + reason.height <= card.y + card.height, 'the first warning is in sight without scrolling');
    assert.ok(reason.y < body.y, 'the warnings are over the command');
    assert.equal(await asks.locator('.ask-card .ask-left').count(), 0, 'the timer does not scroll with the card');
    for (const label of ['Yes', 'No']) {
      const b = await option(label).boundingBox();
      assert.ok(inWindow(b), `${label} is in the window`);
      assert.ok(b.height >= (phone ? 44 : 38), `${label} is ${b.height} px high`);
    }
    assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), 'nothing to scroll sideways');
    await shot('a permission card open');
    await option('No').click();
    await gone(asks);
    assert.equal(answers().at(-1), '2');
  });

  await step('a card without the hook', async () => {
    await say('ask bare');
    await title('Run this command?');
    assert.equal(await asks.locator('.ask-body').textContent(), command); // the pane is 80 columns wide
    assert.doesNotMatch(await asks.innerText(), /│/);
    await option('Yes').click();
    await gone(asks);
    assert.equal(answers().at(-1), '1');
  });

  await step('a form with two questions', async () => {
    await say('ask form');
    await title('Which colour?');
    await show(option('Red').getByText('A warm, bold red.'));
    assert.equal(await button('Back', asks).count(), 0);
    await option('Blue').click();
    await title('Which toppings?');
    await shot('a form open');
    await button('Back', asks).click();
    await title('Which colour?');
    await asks.getByLabel('Your own answer').fill('Dark green');
    await button('Answer', asks).click();
    await title('Which toppings?');
    await option('Ham').click();
    await show(asks.locator('.ask-options button[aria-checked=true]', { hasText: 'Ham' }));
    await button('Next', asks).click();
    await gone(asks);
    assert.deepEqual(answers().slice(-6), ['2', 'Left', '3', 'Dark green', '2', 'Enter']);
  });

  await step('a view that does not load has a way out', async () => {
    await page.route('**/js/spaces.js', route => route.abort(), { times: 1 });
    await go('#/spaces');
    await show(page.getByText('This page did not load'));
    await button('Reload').click();
    await show(page.getByText('No spaces yet'));
  });

  await step('the board asks before a move that approves', async () => {
    await go('#/board/web');
    const phase = async () => (await tasks('Alpha task'))[0].phase;
    const move = async () => {
      await page.locator('.bd-card', { hasText: 'Alpha task' }).getByRole('button', { name: /^More for/ }).click();
      await page.getByRole('menuitem', { name: 'Move to…' }).click();
      await page.getByRole('option', { name: /^Implement/ }).click();
      await show(page.getByRole('dialog', { name: /^Move to Implement/ }));
    };
    await move();
    await button('Cancel').click();
    await gone(page.getByRole('dialog'));
    assert.equal(await phase(), 'plan');
    await move();
    await button('Approve and move').click();
    await until('it moved', async () => await phase() === 'implementation');
    await page.locator('section[aria-label^="Implement"] .bd-card', { hasText: 'Alpha task' }).waitFor({ state: 'attached' });
  });

  await step('a task is one row, its workers are in its header', async () => {
    const run = (...args) => promisify(execFile)(BIN, args, { env: process.env });
    const brief = `${HOME}/brief.md`;
    writeFileSync(brief, '> status: ready; waiting_for: implementer; round: 1\n# Brief\n');
    await run('task', 'worker', 'start', '--task', alpha.id, '--role', 'implementer', '--brief', brief);
    await run('spawn', '--sub', '--from', A, '--title', 'Gamma part', 'Gamma part');
    const gamma = await until('the sub-task is there', async () => (await tasks('Gamma part'))[0]);
    await until('the worker is there', async () => (await tasks('Alpha task'))[0].chats.length === 2);
    const dir = `${HOME}/.orchestra/tasks/${gamma.id}`;
    mkdirSync(dir, { recursive: true });
    writeFileSync(`${dir}/plan.md`, '> status: ready; waiting_for: rohan; round: 1\n# The part\n');

    const row = title => page.locator('.side-list .project .row', { hasText: title });
    const waits = title => row(title).locator('.row-waits');
    // In another task: one row, and its number counts the hidden sub-task.
    await openChat('Beta task');
    await openMenu();
    await waits('Alpha task').getByText('1', { exact: true }).waitFor({ state: 'attached' });
    assert.equal(await row('Implementer').count(), 0);
    assert.equal(await row('Gamma part').count(), 0);
    await shot('a closed task');
    if (phone) { await button('Close').click(); await gone(page.locator('.drawer-open')); }
    // In the task: its sub-task, which has the number now. Its agent has no row.
    await openChat('Alpha task');
    await openMenu();
    await show(row('Gamma part'));
    await waits('Gamma part').getByText('1', { exact: true }).waitFor({ state: 'attached' });
    await gone(waits('Alpha task'));
    assert.equal(await row('Implementer').count(), 0);
    await shot('an open task');
    if (phone) { await button('Close').click(); await gone(page.locator('.drawer-open')); }
    // The header opens the agent; the sidebar shows its task as the open one.
    const tab = page.locator('.chat-head .tabs a', { hasText: 'Implementer' });
    await tab.click();
    await show(page.locator('.chat-head .tabs a[aria-current]', { hasText: 'Implementer' }));
    // A message to the agent that was not sent: its tab says so, and its task's row.
    await page.route('**/messages', r => r.abort('connectionreset'));
    await box().fill('for the agent');
    await send();
    await show(tab.locator('.row-unsent'));
    assert.equal(await page.locator('.chat-head .tabs a', { hasText: 'Orchestrator' }).locator('.row-unsent').count(), 0);
    await openMenu();
    await show(page.locator('.side-list .project .row.active', { hasText: 'Alpha task' }));
    await show(row('Alpha task').locator('.row-unsent'));
    assert.equal(await row('Implementer').count(), 0);
    await shot('an open worker');
    if (phone) { await button('Close').click(); await gone(page.locator('.drawer-open')); }
    await page.unroute('**/messages');
    await send();
    await gone(page.locator('.row-unsent'));
    await openMenu();
    // In the sub-task: the task above stays open.
    await row('Gamma part').locator('a').click();
    await show(page.locator('.chat-head h1', { hasText: 'Gamma part' }));
    if (phone) await gone(page.locator('.drawer-open'));
    await openMenu();
    await show(row('Gamma part'));
    if (phone) { await button('Close').click(); await gone(page.locator('.drawer-open')); }
    // The board is no task.
    await go('#/board/web');
    await gone(row('Gamma part'));
  });

  await step('a tap on the open page closes the menu', async () => {
    if (!phone) return;
    const top = name => page.locator('.side .top-row', { hasText: name });
    const gamma = (await tasks('Gamma part'))[0].chats[0];
    const pages = [
      ['#/board', top('Board'), page.locator('.top-row.active', { hasText: 'Board' })],
      ['#/spaces', top('Spaces'), page.locator('.top-row.active', { hasText: 'Spaces' })],
      ['#/settings', top('Settings'), page.locator('.top-row.active', { hasText: 'Settings' })],
      ['#/new', top('New task'), page.locator('.top-row.active', { hasText: 'New task' })],
      [`#/chat/${gamma}`, page.locator('.want', { hasText: 'Gamma part' }), page.locator('.want.active', { hasText: 'Gamma part' })],
      [`#/chat/${gamma}`, page.locator('.side-list .project .row a', { hasText: 'Gamma part' }), page.locator('.project .row.active', { hasText: 'Gamma part' })],
    ];
    const closes = async (hash, tap) => {
      await openMenu();
      await tap();
      await gone(page.locator('.drawer-open'));
      assert.equal(await page.evaluate(() => location.hash), hash);
    };
    for (const [hash, link, active] of pages) {
      await go(hash);
      await active.waitFor({ state: 'attached' });
      await closes(hash, () => link.tap());
    }
    // The buttons that open a page; what is typed there stays.
    await go('#/new?project=web');
    await page.locator('.top-row.active', { hasText: 'New task' }).waitFor({ state: 'attached' });
    await newBox().fill('half a thought');
    // The page follows the tap again after another choice on it.
    const project = page.locator('.new-chips .pn-chip[title="Project"]');
    await project.tap();
    await page.getByRole('menuitemradio', { name: /^default/ }).tap();
    await show(project.filter({ hasText: 'default' }));
    await closes('#/new?project=web', () => button('New task in web').tap());
    await show(project.filter({ hasText: 'web' }));
    await boxIs(newBox(), 'half a thought');
    const to = name => page.getByRole('radio', { name, exact: true });
    const lead = '#/new?project=web&to=lead';
    await go(lead);
    await show(to('Orchestrator').and(page.locator('[aria-checked="true"]')));
    await to('New task').tap();
    await show(to('New task').and(page.locator('[aria-checked="true"]')));
    await closes(lead, () => page.locator(`.side a[href="${lead}"]`).tap());
    await show(to('Orchestrator').and(page.locator('[aria-checked="true"]')));
    await boxIs(newBox(), 'half a thought');
    await newBox().fill('');
    await go('#/board/web');
    await page.locator('.top-row.active', { hasText: 'Board' }).waitFor({ state: 'attached' });
    await closes('#/board/web', async () => {
      await button('More for web').tap();
      await page.getByRole('menuitem', { name: 'Board', exact: true }).tap();
    });
  });

  await step('a note does not block what is under it', async () => {
    if (!phone) return;
    await openChat('Beta task');
    const error = 'The message could not be delivered, and the reason is as wide as the phone';
    await page.route('**/messages', r => r.fulfill({ status: 500, json: { error } }), { times: 1 });
    await box().fill('refused');
    await send();
    const note = page.locator('.toast', { hasText: error });
    await show(note);
    // By coordinates: tap() on the button would wait until the note is gone.
    const n = await note.boundingBox(), m = await button('Menu').boundingBox();
    const x = m.x + m.width / 2, y = m.y + m.height / 2;
    assert.ok(n.x < x && x < n.x + n.width && n.y < y && y < n.y + n.height, 'the note lies over Menu');
    assert.ok(n.x >= 0 && n.x + n.width <= page.viewportSize().width, 'the note is on the page');
    await page.touchscreen.tap(x, y);
    await show(page.locator('.drawer-open .side'));
    await button('Close').click();
    await gone(page.locator('.drawer-open'));
    await box().fill('');
    // Its own button takes taps. The answer names a chat that exists: no task is made.
    let release;
    const held = new Promise(r => { release = r; });
    await page.route('**/api/v2/tasks', async r => { await held; await r.fulfill({ json: { chat_id: B } }); }, { times: 1 });
    await go('#/new?project=web');
    await newBox().fill('Not a real task');
    await page.locator('.new-in .cbox-send').click();
    await go('#/board/web');
    await page.locator('.top-row.active', { hasText: 'Board' }).waitFor({ state: 'attached' });
    release();
    await button('Open', page.locator('.toast', { hasText: 'Task started' })).tap();
    await show(page.locator('.chat-head h1', { hasText: 'Beta task' }));
  });

  await step('the server restarts', async () => {
    await openChat('Beta task');
    process.kill(Number(process.env.SERVE));
    await page.locator('.link-state.off').waitFor({ state: 'attached' });
    await box().fill('over the restart');
    await send();
    await show(kept());
    again = spawn(BIN, ['serve', new URL(BASE).host], { stdio: 'ignore' });
    await page.locator('.link-state:not(.off)').waitFor({ state: 'attached' });
    await boxIs(box(), 'over the restart');
    assert.equal(await sendAgain('.dock'), false, 'the note goes with the second send');
    await show(answer('over the restart')); // by the new event stream
    assert.equal(await said(B, 'over the restart'), 1);
  });

  await step('orchestra cannot be reached', async () => {
    const hash = await page.evaluate(() => location.hash);
    const other = noWorker && await browser.newContext({ ...options, storageState: await context.storageState() });
    const p = other ? await other.newPage() : page;
    p.setDefaultTimeout(15000);
    const chat = p.locator('.chat-head h1', { hasText: 'Beta task' });
    if (other) await p.goto(`${BASE}/${hash}`);
    await show(chat);
    await until('the worker runs', () => p.evaluate(() => !!navigator.serviceWorker.controller));
    again.kill();
    await show(p.locator('.no-net', { hasText: 'No connection to orchestra.' }));
    await shot('no connection');
    await p.reload();
    await show(p.getByRole('heading', { name: "Orchestra can't be reached" }));
    await shot('the page without orchestra');
    again = spawn(BIN, ['serve', new URL(BASE).host], { stdio: 'ignore' });
    await until('it runs', () => fetch(`${BASE}/manifest.json`).then(r => r.ok, () => false));
    // It may come back by itself first.
    await button('Try again', p).click({ timeout: 3000 }).catch(() => {});
    await show(chat);
    assert.equal(await p.evaluate(() => location.hash), hash);
    assert.equal(await p.locator('.no-net.on').count(), 0);
    if (other) await other.close();
    await page.locator('.link-state:not(.off)').waitFor({ state: 'attached' });
  });

  await step('another model', async () => {
    await openChat('Alpha task');
    await page.locator('.model-btn').click();
    await pickModel('haiku');
    await page.locator('.model-btn:not([disabled])', { hasText: 'haiku' }).waitFor({ timeout: 40000 });
    assert.match((await api(`chats/${A}`)).chat.model, /haiku/);
    await show(answer('hello there')); // the conversation goes on
    await box().fill('still there?');
    await send();
    await answer('still there?').waitFor({ timeout: 40000 });
  });

  await step('a switch that waits says why', async () => {
    // The tester's chat of mock.mjs: there a switch waits for as long as it is looked at.
    const mock = await startMock();
    const other = await browser.newContext(options);
    try {
      const p = await other.newPage();
      p.setDefaultTimeout(15000);
      await p.goto(`${mock.address}/#/chat/tester-t-gui`);
      await show(p.locator('.dock .bar.slim', { hasText: 'Switching to gpt-5-codex once the message that is being typed has arrived (at most a minute).' }));
      await p.goto(`${mock.address}/#/chat/o-t-gui`);
      await show(p.locator('.chat-head h1', { hasText: 'Rich web GUI' }));
      assert.equal(await p.getByText('once the message that is being typed').count(), 0);
    } finally {
      await other.close();
      mock.stop();
    }
  });

  await step('an artifact beside the chat', async () => {
    writeFileSync(`${HOME}/page.html`, '<title>Sales of every team in the last twelve months</title><h1>Chart one</h1><button onclick="this.textContent=\'clicked\'">press</button>');
    writeFileSync(`${HOME}/costs.html`, '<title>Costs</title><h1>Chart two</h1>');
    const publish = file => promisify(execFile)(BIN, ['artifact', 'publish', `${HOME}/${file}`], { env: { ...process.env, CLAUDE_CODE_SESSION_ID: A } });
    await publish('page.html');
    // The page may frame only https://*.sail.box: give the fake such an address.
    let gate;
    await page.route('**/api/v2/artifacts/*/open', async route => {
      const response = await route.fetch(), body = await response.json(), url = new URL(body.url);
      gate = url.origin;
      await route.fulfill({ response, json: { ...body, url: `https://test.sail.box${url.pathname}` } });
    });
    await context.route('https://test.sail.box/**', async route => {
      await route.fulfill({ response: await route.fetch({ url: gate + new URL(route.request().url()).pathname }) });
    });
    const chip = title => page.locator('.chat-head .chip', { hasText: title });
    const inSight = title => until(`the chip of ${title} is in sight`, () => chip(title).evaluate(el => {
      const c = el.getBoundingClientRect(), row = el.closest('.head-tabs').getBoundingClientRect();
      return c.left >= row.left && c.right <= row.right;
    }));
    await chip('Sales').click();
    assert.equal(await button('Show the artifact').count(), 0);
    const frame = page.locator('.art-frames iframe:not(.loading)').contentFrame();
    await show(frame.getByRole('heading', { name: 'Chart one' }));
    await frame.getByRole('button').click();
    await show(frame.getByRole('button', { name: 'clicked' }));
    await publish('costs.html');
    if (!phone) {
      await chip('Costs').waitFor({ state: 'attached' });
      await inSight('Sales'); // the new name pushes it on
    }
    await shot('an artifact open');
    await button(phone ? 'Chat' : 'Close', page.locator('.art-head')).click();
    await gone(page.locator('.art-panel'));
    await show(answer('still there?'));
    if (phone) return;
    const pressed = (title, on) => show(chip(title).and(page.locator(`[aria-pressed="${on}"]`)));
    const address = () => page.evaluate(() => location.hash);
    await chip('Sales').click();
    await show(page.locator('.pane.split'));
    await show(frame.getByRole('heading', { name: 'Chart one' }));
    await pressed('Sales', true);
    await chip('Costs').click();
    await show(frame.getByRole('heading', { name: 'Chart two' }));
    assert.equal(await page.locator('.art-panel').count(), 1);
    await pressed('Costs', true);
    await pressed('Sales', false);
    await shot('another artifact');
    await chip('Costs').click();
    await gone(page.locator('.art-panel'));
    await until('the address is that of the chat', async () => await address() === `#/chat/${A}`);
    assert.equal(await page.locator('.chat-head .chip[aria-pressed="true"]').count(), 0);
    await chip('Sales').click();
    await show(page.locator('.pane.split'));
    await inSight('Sales');
    await chip('Sales').click();
    await gone(page.locator('.art-panel'));
    await page.goBack();
    assert.ok(!(await address()).startsWith('#/artifact/'), 'Back does not open it again');
    await page.goForward();
    await until('the chat is back', async () => await address() === `#/chat/${A}`);
  });

  await step('the projects open one by one', async () => {
    const reload = async () => { await page.reload(); await openMenu(); await show(page.locator('.projects-toggle')); };
    const names = () => page.locator('.projects .group-toggle .ellipsis').allInnerTexts();
    const rows = page.locator('.projects .row:not(.new-project)');
    await page.evaluate(() => localStorage.removeItem('orchestra.folds'));
    await reload();
    const top = await page.locator('.side-top .top-row, .projects-toggle').evaluateAll(all => all.map(a => a.querySelector('span:not(.space-icon)').textContent));
    assert.deepEqual(top, ['New task', 'Search', 'Spaces', 'Board', 'Projects']);
    assert.equal(await button('List of spaces').count(), 0, 'no arrow without spaces');
    assert.deepEqual(await names(), []);
    assert.equal(await rows.count(), 0);
    await shot('projects closed');
    await page.locator('.projects-toggle').click();
    await show(group('web'));
    assert.deepEqual(await names(), ['default', 'web']);
    assert.equal(await rows.count(), 0);
    await show(page.locator('.has-active', { hasText: 'web' })); // the open chat is in it
    await group('web').locator('.group-toggle').click();
    const web = async () => {
      await show(group('web').locator('.row', { hasText: 'Alpha task' }));
      await show(group('web').locator('.row', { hasText: 'Beta task' }));
      assert.equal(await group('default').locator('.row').count(), 0);
      assert.equal(await page.locator('.has-active').count(), 0);
    };
    await web();
    await reload();
    await web();
  });

  if (!phone) {
    const area = page.locator('main.stage');
    const panes = area.locator(':scope > .pane');
    const pane = title => panes.filter({ has: page.locator('.chat-head h1', { hasText: title }) });
    const rowOf = title => page.locator('.side-list .project .row a', { hasText: title });
    const rect = async l => { const { x, y, width, height } = await l.boundingBox(); return [x, y, width, height]; };
    const near = (a, b, by = 2) => a.every((v, i) => Math.abs(v - b[i]) <= by);
    /** Waits until `l` is where `want` says: [x, y, width, height]. */
    const isAt = async (what, l, want) => {
      let got;
      await until(what, async () => { got = await rect(l); return near(got, want); }, 5000).catch(e => { throw new Error(`${e.message}: at ${got}, not ${want}`); });
    };
    /** Presses in the middle of `from` and moves to `to`, without letting go. */
    const lift = async (from, [x, y]) => {
      await from.scrollIntoViewIfNeeded();
      const [fx, fy, w, h] = await rect(from);
      await page.mouse.move(fx + w / 2, fy + h / 2);
      await page.mouse.down();
      await page.mouse.move(fx + w / 2 + 3, fy + h / 2 + 5);
      await page.mouse.move(x, y, { steps: 8 });
    };
    const drag = async (from, to) => { await lift(from, to); await page.mouse.up(); };
    /** The place at these parts of the width and height of `l`. */
    const placeIn = async (l, a, b) => { const [x, y, w, h] = await rect(l); return [x + w * a, y + h * b]; };
    const change = async (method, path, body) => {
      const r = await fetch(`${BASE}/api/v2/${path}`, { method, headers: { Authorization: `Bearer ${TOKEN}`, 'Content-Type': 'application/json' }, body: body && JSON.stringify(body) });
      const answer = await r.json();
      assert.ok(r.ok, `${method} ${path}: ${answer.error}`);
      return answer;
    };
    const outline = page.locator('.pane-drop.on');
    const noToast = async () => assert.equal(await page.locator('.toast').count(), 0, 'no message');
    const line = area.locator('.pane-line[data-dir="row"]');
    const LEAD = 'web orchestrator';
    let lead, delta;
    const both = async name => { // a picture, light and dark
      for (const theme of ['light', 'dark']) {
        await page.evaluate(t => { document.documentElement.dataset.theme = t; }, theme);
        await shot(`${name} ${theme}`);
      }
      await page.evaluate(() => { delete document.documentElement.dataset.theme; });
    };

    await step('several chats side by side', async () => {
      lead = (await change('POST', 'lead', { project: 'web', text: 'hello lead', parts: [{ text: 'hello lead', pasted: false }], images: [], msg_id: randomUUID() })).chat_id;
      await openChat('Alpha task');
      await show(rowOf('Orchestrator').and(page.locator(`[data-chat="${lead}"]`)));
      const [x, y, w, h] = await rect(area);
      await lift(rowOf('Beta task'), await placeIn(area, 0.9, 0.5));
      await isAt('the outline is over the right half', outline, [x + w / 2, y, w / 2, h]);
      await noToast();
      await both('a chat is dragged');
      await page.mouse.up();
      await isAt('Alpha is on the left', pane('Alpha task'), [x, y, w / 2, h]);
      await isAt('Beta is on the right', pane('Beta task'), [x + w / 2, y, w / 2, h]);
      assert.equal(await panes.count(), 2);
      await show(pane('Beta task').and(page.locator('.focused')));
      assert.equal(await page.evaluate(() => location.hash), `#/chat/${B}`);
      await drag(rowOf('Orchestrator'), [x + w / 2, y + h - 8]);
      await until('three panes', async () => await panes.count() === 3);
      await isAt('the third is as wide as the stage', pane(LEAD), [x, y + h / 2, w, h / 2]);
      for (const name of ['Alpha', 'Beta']) {
        const field = pane(`${name} task`).locator('.dock textarea');
        await field.click();
        await show(pane(`${name} task`).and(page.locator('.focused')));
        await page.keyboard.type(`to ${name}`);
        await page.keyboard.press('Enter');
      }
      for (const [name, other] of [['Alpha', 'Beta'], ['Beta', 'Alpha']]) {
        await show(pane(`${name} task`).locator('.thread .msg.agent', { hasText: `You said: to ${name}` }));
        assert.equal(await pane(`${other} task`).getByText(`to ${name}`).count(), 0, `only ${name} got it`);
      }
      await both('three chats');
      const names = ['Alpha task', 'Beta task', LEAD];
      const before = [];
      for (const n of names) before.push(await rect(pane(n)));
      await page.reload();
      for (const [i, n] of names.entries()) { await show(pane(n)); await isAt(`${n} is where it was`, pane(n), before[i]); }
      assert.equal(await panes.count(), 3);
    });

    await step('the lines between chats', async () => {
      const width = async title => (await rect(pane(title)))[2];
      const total = await width('Alpha task') + await width('Beta task');
      const drags = async by => { const [x, y] = await placeIn(line, 0.5, 0.5); await drag(line, [x + by, y]); };
      const wide = (title, px) => until(`${title} is ${px} px wide`, async () => Math.abs(await width(title) - px) <= 2, 5000);
      const start = await width('Alpha task');
      await drags(120);
      await wide('Alpha task', start + 120);
      await drags(700);
      await wide('Beta task', 280);
      await line.dblclick();
      await wide('Alpha task', total / 2);
      await line.focus();
      await page.keyboard.press('ArrowLeft');
      await wide('Alpha task', total / 2 - 32);
      await both('a line in focus');
      await page.keyboard.press('ArrowRight');
      await wide('Alpha task', total / 2);

      // What is read stays at the top of the view while the text wraps anew.
      const alphaPane = pane('Alpha task'), thread = alphaPane.locator('.thread');
      for (const n of ['one', 'two', 'three', 'four', 'five']) {
        const text = `${n}: ${'several words that fill some lines '.repeat(6).trim()}`;
        await alphaPane.locator('.dock textarea').fill(text);
        await page.keyboard.press('Enter');
        await show(alphaPane.locator('.thread .msg.agent', { hasText: `You said: ${text}` }));
      }
      const read = () => thread.evaluate(el => {
        const { top } = el.getBoundingClientRect(), all = [...el.querySelector('.thread-in').children];
        const nr = all.findIndex(m => m.getBoundingClientRect().bottom > top);
        return { nr, text: all[nr].textContent, top: all[nr].getBoundingClientRect().top - top };
      });
      const rest = () => thread.evaluate(el => el.scrollHeight - el.scrollTop - el.clientHeight);
      const toEnd = alphaPane.locator('.to-end');
      const slowly = async by => {
        const [x, y] = await placeIn(line, 0.5, 0.5);
        await page.mouse.move(x, y);
        await page.mouse.down();
        await page.mouse.move(x + by, y, { steps: 10 });
        await page.mouse.up();
      };
      await until('it is at its end', async () => await rest() < 2);
      await thread.evaluate(el => { el.scrollTop = (el.scrollHeight - el.clientHeight) / 2; });
      await show(toEnd);
      const top = await read();
      for (const [by, px] of [[-150, total / 2 - 150], [150, total / 2]]) {
        await slowly(by);
        await wide('Alpha task', px);
        const now = await read();
        assert.deepEqual([now.nr, now.text], [top.nr, top.text], `the same message is at the top, ${px} px wide`);
        assert.ok(Math.abs(now.top - top.top) <= 40, `it is at ${now.top}, was at ${top.top}, ${px} px wide`);
        await show(toEnd);
      }
      await toEnd.click();
      await until('it is at its end again', async () => await rest() < 2);
      for (const [by, px] of [[-150, total / 2 - 150], [150, total / 2]]) {
        await slowly(by);
        await wide('Alpha task', px);
        await until(`it is still at its end, ${px} px wide`, async () => await rest() < 2, 3000);
      }
      assert.equal(await toEnd.count(), 0);
    });

    await step('closing, replacing and four at most', async () => {
      delta = (await change('POST', 'tasks', { project: 'web', phase: null, text: 'Delta task', parts: [{ text: 'Delta task', pasted: false }], images: [], msg_id: randomUUID() })).task_id;
      await show(rowOf('Delta task'));
      await drag(rowOf('Gamma part'), await placeIn(pane(LEAD), 0.9, 0.5));
      await until('four panes', async () => await panes.count() === 4);
      await show(pane('Gamma part').and(page.locator('.focused')));
      const places = () => panes.evaluateAll(all => all.map(p => [p.dataset.chat, p.style.cssText]).sort());
      await until('it has settled', async () => await area.getAttribute('data-moving') === null);
      const four = await places(), at = await rect(pane('Gamma part'));
      await lift(rowOf('Delta task'), await placeIn(pane('Gamma part'), 0.08, 0.5));
      await isAt('the outline covers the whole pane', outline, at);
      await page.keyboard.press('Escape');
      await gone(outline);
      await page.mouse.up();
      assert.deepEqual(await places(), four, 'Escape changes nothing');
      await drag(rowOf('Delta task'), await placeIn(pane('Gamma part'), 0.08, 0.5));
      await isAt('Delta has the place of Gamma', pane('Delta task'), at);
      assert.equal(await panes.count(), 4);
      assert.equal(await pane('Gamma part').count(), 0);
      await both('four chats');
      await go(`#/doc/${beta.id}/plan`);
      await show(pane('Beta task').and(page.locator('.covered')).locator('.doc-page'));
      assert.equal(await area.locator('.pane.covered').count(), 1);
      assert.equal(await panes.count(), 4);
      await both('a document in a pane');
      await pane('Alpha task').locator('.chat-head .chip', { hasText: 'Sales' }).click();
      await show(pane('Alpha task').and(page.locator('.covered')).locator('.art-panel'));
      await show(pane('Beta task').and(page.locator('.covered')).locator('.doc-page'));
      assert.equal(await area.locator('.pane.covered').count(), 2);
      await button('Close', pane('Alpha task').locator('.art-head')).click();
      await gone(pane('Alpha task').and(page.locator('.covered')));
      assert.equal(await area.locator('.pane.covered').count(), 1);
      await show(pane('Beta task').and(page.locator('.covered')));
      await button('Close', pane('Beta task').locator('.pn-head')).click();
      await gone(area.locator('.pane.covered'));
      for (const [title, left] of [['Delta task', 3], [LEAD, 2], ['Beta task', 1]]) {
        await pane(title).locator('.pane-close').click();
        await until(`${left} left`, async () => await panes.count() === left);
        const next = left > 1 ? 'Beta task' : 'Alpha task'; // the one in focus
        await until(`${next} can be written to`, () => pane(next).locator('.dock textarea').evaluate(el => document.activeElement === el));
      }
      await show(pane('Alpha task'));
      assert.equal(await page.locator('.pane-close').count(), 0);
      assert.equal(await page.evaluate(() => location.hash), `#/chat/${A}`);
      await noToast();
      await change('DELETE', `chats/${lead}`);
    });

    await step('a document closes after a visit to another chat', async () => {
      const covered = area.locator('.pane.covered');
      const closes = async () => {
        await show(covered);
        await button('Close', pane('Beta task').locator('.pn-head')).click();
        await covered.waitFor({ state: 'detached', timeout: 3000 }); // at the first press
        assert.equal(await panes.count(), 2);
        assert.equal(await page.evaluate(() => location.hash), `#/chat/${B}`);
      };
      // Opened beside a single chat, then another chat dropped there.
      await openChat('Beta task');
      await go(`#/doc/${beta.id}/plan`);
      await show(area.locator('.pane.split'));
      await drag(rowOf('Alpha task'), await placeIn(area, 0.05, 0.5));
      await closes();
      // Opened in a pane, then another one focused from the sidebar.
      await go(`#/doc/${beta.id}/plan`);
      await show(covered);
      await rowOf('Alpha task').click();
      await show(pane('Alpha task').and(page.locator('.focused')));
      await closes();
    });

    await step('a pane closes while a line is held', async () => {
      await drag(rowOf('Delta task'), await placeIn(area, 0.5, 0.99));
      await until('three panes', async () => await panes.count() === 3);
      const hold = async () => {
        await until('it has settled', async () => await area.getAttribute('data-moving') === null);
        const [x, y] = await placeIn(line, 0.5, 0.5);
        await page.mouse.move(x, y);
        await page.mouse.down();
        await page.mouse.move(x - 60, y, { steps: 4 });
        assert.equal(await area.getAttribute('data-dragging'), 'row');
      };
      const letGo = async left => {
        await until(`${left} left`, async () => await panes.count() === left);
        assert.equal(await area.getAttribute('data-dragging'), null);
        await page.mouse.move(700, 300, { steps: 3 });
        await page.mouse.up();
        assert.equal(await panes.count(), left, 'no pane comes back');
        assert.equal(await area.getAttribute('data-dragging'), null);
      };
      const press = title => pane(title).locator('.pane-close').evaluate(el => el.click()); // the mouse holds the line
      await hold();
      await change('DELETE', `tasks/${delta}`);
      await press('Delta task');
      await letGo(2);
      await hold();
      await press('Beta task');
      await letGo(1);
      await show(pane('Alpha task'));
      await gone(rowOf('Delta task'));
    });
  }

  const stage = page.locator('.space-stage');
  const demo = stage.locator('iframe').contentFrame();
  const spaceRow = page.locator('.space-row', { hasText: 'Demo' });

  await step('a space is a page of orchestra', async () => {
    app = await startApp();
    await go('#/spaces');
    await button('Create a space', page.locator('.pn-head')).click();
    const form = page.getByRole('dialog', { name: 'Create a space' });
    await form.getByLabel('Name').fill('Demo');
    await form.getByLabel('Icon').fill('🧪');
    await form.getByLabel('Address').fill('example.com:80');
    await button('Create', form).click();
    await show(form.getByText('Give an address on this machine'));
    await form.getByLabel('Address').fill(app.address);
    await button('Create', form).click();
    await gone(form);
    for (const line of ['fetch: hello', 'echo: 42', 'ticks: two', 'socket: hi']) await show(demo.getByText(line, { exact: true }));
    assert.equal(await page.evaluate(() => location.hash), '#/space/demo');
    assert.doesNotMatch(JSON.stringify(app.seen), /orchestra_token/);
    for (const { path, headers } of app.seen) {
      assert.equal(headers.host, app.address, path);
      assert.ok(!headers.origin || headers.origin === `http://${app.address}`, `${path}: ${headers.origin}`);
    }
    for (const path of ['/api/echo', '/ws']) assert.ok(app.seen.find(r => r.path === path).headers.origin, `${path} has an Origin`);
    // The preview may have asked for the page too, before there was a cookie.
    for (const { path, headers } of app.seen.filter(r => r.path !== '/')) assert.equal(headers.cookie, 'sid=1', path);
    if (!phone) { await show(spaceRow); await show(page.locator('.space-row.active', { hasText: 'Demo' })); return; }
    const frame = await stage.locator('iframe').boundingBox();
    assert.deepEqual([frame.x, frame.width], [0, page.viewportSize().width]);
    // The home bar of an iPhone, which the browser here does not have.
    const inset = px => page.evaluate(v => {
      if (v) document.documentElement.style.setProperty('--safe-b', v); else document.documentElement.style.removeProperty('--safe-b');
    }, px);
    await inset('34px');
    const above = await stage.locator('iframe').boundingBox();
    assert.equal(above.y + above.height, page.viewportSize().height - 34, 'the app ends above the home bar');
    await inset(null);
    await shot('a space on the phone');
    await button('Spaces', stage).click();
    await until('back on the page of spaces', async () => await page.evaluate(() => location.hash) === '#/spaces');
    await show(page.getByRole('heading', { name: 'Recent' }));
    // Also after a step inside the app, which is one in the browser's history.
    await page.locator('.space-card-link', { hasText: 'Demo' }).click();
    await show(demo.getByRole('heading', { name: 'Demo app' }));
    await demo.locator('body').evaluate(() => history.pushState(null, '', '/detail'));
    await button('Spaces', stage).click();
    await show(page.getByRole('heading', { name: 'Recent' }));
    assert.equal(await page.evaluate(() => location.hash), '#/spaces');
  });

  await step('a space keeps its place', async () => {
    const open = async () => { await openMenu(); await spaceRow.click(); await show(demo.getByPlaceholder('Type here')); };
    await open();
    await demo.getByPlaceholder('Type here').fill('half a thought');
    const loads = app.seen.length;
    await go('#/board');
    await show(page.locator('.pn-head h1', { hasText: 'Board' }));
    assert.ok(await stage.isHidden());
    await open();
    assert.equal(await demo.getByPlaceholder('Type here').inputValue(), 'half a thought');
    assert.equal(app.seen.length, loads, 'the app was not loaded again');
  });

  await step('the list of spaces folds', async () => {
    // An open space has no Menu button on the phone; the shortcut opens the menu there too.
    const openMenu = async () => {
      if (!phone) return;
      // The page may not listen yet, or still close the menu for the page before: again until it stays open.
      const open = async () => await page.locator('.drawer-open').count() > 0;
      await until('the menu is open', async () => {
        if (!await open()) {
          await page.evaluate(() => document.activeElement && document.activeElement.blur());
          await page.keyboard.press('Control+b');
        }
        await page.locator('.drawer').evaluate(el => Promise.allSettled(el.getAnimations().map(a => a.finished)));
        return open();
      });
    };
    const name = page.locator('.spaces-head a'), arrow = button('List of spaces');
    const state = () => arrow.getAttribute('aria-expanded');
    const hash = () => page.evaluate(() => location.hash);
    const turned = async expected => {
      const transform = await arrow.locator('.icon').evaluate(async el => {
        await Promise.all(el.getAnimations().map(a => a.finished));
        return getComputedStyle(el).transform;
      });
      assert.equal(transform !== 'none', expected, `the arrow has ${expected ? '' : 'not '}turned: ${transform}`);
    };
    const folded = async () => {
      await gone(spaceRow);
      assert.equal(await state(), 'false');
      await show(page.locator('.spaces-head .top-row.active')); // the open space is in it
      assert.equal(await name.getAttribute('aria-current'), 'true');
      await turned(false);
    };
    const unfolded = async () => {
      await show(page.locator('.space-row.active', { hasText: 'Demo' }));
      assert.equal(await state(), 'true');
      assert.equal(await page.locator('.spaces-head .top-row.active').count(), 0);
      assert.equal(await name.getAttribute('aria-current'), null);
      await turned(true);
    };
    await openMenu();
    await unfolded(); // so it is at first
    await arrow.click();
    await folded();
    assert.equal(await hash(), '#/space/demo', 'the arrow opens no page');
    await shot('spaces folded');
    const at = await arrow.boundingBox(), row = await name.boundingBox();
    const middle = b => b.x + b.width / 2;
    assert.ok(Math.abs(middle(at) - middle(await page.locator('.projects-toggle .turn').boundingBox())) <= 1, 'the arrows are in one line');
    if (phone) assert.ok(Math.min(at.width, at.height, row.height) >= 44, 'large enough for a finger');
    await page.reload();
    await openMenu();
    await folded();
    // The name opens the page and leaves the list as it is.
    await name.click();
    await show(page.getByRole('heading', { name: 'Spaces', exact: true }));
    assert.equal(await hash(), '#/spaces');
    await openMenu();
    assert.equal(await name.getAttribute('aria-current'), 'page');
    assert.equal(await state(), 'false');
    // By the keyboard.
    await arrow.press('Enter');
    await show(spaceRow);
    await arrow.press('Space');
    await gone(spaceRow);
    await arrow.press('Enter');
    await spaceRow.click();
    await show(demo.getByRole('heading', { name: 'Demo app' }));
    if (phone) await gone(page.locator('.drawer-open'));
    await openMenu();
    await unfolded();
    if (phone) await button('Close', page.locator('.drawer')).click();
  });

  await step('the page of spaces', async () => {
    await go('#/spaces');
    const card = page.locator('.space-card', { hasText: 'Demo' });
    await show(card.getByText('Space · just now'));
    await show(card.locator('iframe').contentFrame().getByText('ticks: two'));
    await shot('the spaces');
    await card.locator('.space-preview').click();
    await show(demo.getByRole('heading', { name: 'Demo app' }));
    assert.equal(await page.evaluate(() => location.hash), '#/space/demo');
  });

  const { port } = (await api('state')).spaces[0];

  await step('nobody gets in without the sign-in', async () => {
    const at = `http://127.0.0.1:${port}`;
    const status = async (path, headers = {}, method = 'GET') => (await fetch(at + path, { method, headers })).status;
    const cookie = `orchestra_token=${TOKEN}`;
    assert.equal(await status('/'), 401);
    assert.equal(await status('/favicon.ico'), 401);
    assert.equal(await status('/', { 'Tailscale-User-Login': 'x@evil' }), 401);
    assert.equal(await status('/', { cookie }), 200);
    assert.equal(await status('/api/echo', { cookie, Origin: 'http://evil.example' }, 'POST'), 403);
    const socket = origin => new Promise((done, failed) => {
      const headers = { cookie, Origin: origin, Connection: 'Upgrade', Upgrade: 'websocket', 'Sec-WebSocket-Version': '13', 'Sec-WebSocket-Key': 'dGhlIHNhbXBsZSBub25jZQ==' };
      const r = http.request(`${at}/ws`, { headers });
      r.on('response', a => { a.resume(); done(a.statusCode); });
      r.on('upgrade', (a, s) => { s.destroy(); done(a.statusCode); });
      r.on('error', failed);
      r.end();
    });
    assert.equal(await socket('http://evil.example'), 403);
    assert.equal(await socket(at), 101);
    // Listening sockets (state 0A) on this port, as local address.
    const hex = port.toString(16).toUpperCase().padStart(4, '0');
    const open = ['tcp', 'tcp6'].flatMap(f => (existsSync(`/proc/net/${f}`) ? readFileSync(`/proc/net/${f}`, 'utf8').split('\n') : []))
      .map(l => l.trim().split(/\s+/)).filter(l => l[3] === '0A' && l[1].endsWith(`:${hex}`)).map(l => l[1]);
    assert.deepEqual(open, [`0100007F:${hex}`]);
  });

  await step('a space that is off, and removed', async () => {
    app.stop();
    if (phone) {
      await button('More', stage).click();
      await page.getByRole('menuitem', { name: 'Reload' }).click();
    } else await button('Reload', stage).click();
    await show(demo.getByRole('heading', { name: 'Demo is not running' }));
    await shot('a space that is off');
    await go('#/settings');
    await button('Remove Demo').click();
    await button('Remove', page.getByRole('dialog')).click();
    await gone(spaceRow);
    await gone(stage);
    await until('the port is closed', () => fetch(`http://127.0.0.1:${port}/`).then(() => false, () => true), 5000);
  });

  await step('the old page', async () => {
    await page.goto(`${BASE}/classic`);
    await show(page.getByText('Beta task').first());
  });
  console.log(`ok  ${engine} ${size}  ${Math.round((Date.now() - started) / 1000)} s`);
} catch (e) {
  console.log(`  FAIL: ${now}: ${e.stack}\n${errors.join('\n')}`);
  console.log(`requests:\n${requests.join('\n')}`);
  console.log(await page.locator('body').innerText({ timeout: 2000 }).catch(() => '(no page)'));
  await shot('FAILED');
  // 3: the browser itself crashed, which says nothing about the page.
  process.exitCode = crashed || !browser.isConnected() ? 3 : 1;
} finally {
  await browser.close();
  if (again) again.kill();
  if (app) app.stop();
  push.stop();
}
