// The web GUI in a real browser: what Rohan does with it, step by step, on the
// real server. Started by browser.sh, which makes the world for it.
//   node tests/web/browser.mjs <chromium|webkit> <laptop|phone>
// Steps wait for what the page shows, never for a time. Each starts where the
// one before it ended.
import assert from 'node:assert/strict';
import { execFile, spawn } from 'node:child_process';
import { existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { userInfo } from 'node:os';
import { join } from 'node:path';
import { promisify } from 'node:util';

const { URL: BASE, TOKEN, BIN, HOME, SHOTS } = process.env;
assert.notEqual(HOME, userInfo().homedir, 'only in a test HOME: start it with browser.sh');
const playwright = createRequire(join(process.env.PLAYWRIGHT || process.cwd(), 'x.js'))('playwright');
const [engine, size] = process.argv.slice(2);
const phone = size === 'phone';
const started = Date.now();

const browser = await playwright[engine].launch();
const { defaultBrowserType, ...iphone } = playwright.devices['iPhone 14'];
const context = await browser.newContext(phone ? iphone : { viewport: { width: 1280, height: 800 } });
const page = await context.newPage();
page.setDefaultTimeout(15000);
// In Chromium, a route that matches nothing, for the whole run. Without any
// route left, Playwright turns interception off, and a request the page sends
// at that moment can hang until the page gives up on it.
if (engine === 'chromium') await page.route('**/no-such-address', r => r.abort());
let crashed = false;
page.on('crash', () => { crashed = true; });
const errors = [];
page.on('pageerror', e => errors.push(`error: ${e.message}`));
page.on('console', m => {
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
async function openChat(title) {
  await openMenu();
  await page.locator('.side-list .project .row a', { hasText: title }).click();
  await show(page.locator('.chat-head h1', { hasText: title }));
  if (phone) await gone(page.locator('.drawer-open'));
}
async function pickModel(name) {
  await page.getByLabel('Search models').fill(name);
  await page.locator('.mp-list [role=option]', { hasText: name }).first().click();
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
    await openChat('Beta task');
    await button('Resend', failed).click();
    await show(answer('send me again'));
    await gone(page.locator('.pendings .msg'));
    assert.equal(await said(B, 'send me again'), 1);
  });

  await step('approve a plan', async () => {
    const dir = `${HOME}/.orchestra/tasks/${beta.id}`;
    mkdirSync(dir, { recursive: true });
    writeFileSync(`${dir}/plan.md`, '> status: ready; waiting_for: rohan; round: 1\n# The plan\n\nDo **this**.\n');
    const bar = page.locator('.dock').getByRole('region', { name: 'Approval' });
    await show(bar.getByText('The plan is ready for your approval'));
    await button('Read', bar).click();
    await show(page.locator('.stage-panel').getByRole('heading', { name: 'The plan' }));
    await shot('a document');
    await page.goBack();
    await button('Approve', bar).click();
    await show(answer('Approved: go ahead with the plan.'));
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
    await page.route('**/js/artifacts.js', route => route.abort(), { times: 1 });
    await go('#/artifacts');
    await show(page.getByText('This page did not load'));
    await button('Reload').click();
    await show(page.getByText('No artifacts yet'));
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

  await step('a task is one row until it is open', async () => {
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
    // In the task: its agent and its sub-task, which has the number now.
    await openChat('Alpha task');
    await openMenu();
    await show(row('Implementer'));
    await waits('Gamma part').getByText('1', { exact: true }).waitFor({ state: 'attached' });
    await gone(waits('Alpha task'));
    await shot('an open task');
    // In the sub-task: the task above stays open.
    await row('Gamma part').locator('a').click();
    await show(page.locator('.chat-head h1', { hasText: 'Gamma part' }));
    if (phone) await gone(page.locator('.drawer-open'));
    await openMenu();
    await show(row('Implementer'));
    if (phone) { await button('Close').click(); await gone(page.locator('.drawer-open')); }
    // The board is no task.
    await go('#/board/web');
    await gone(row('Implementer'));
    await gone(row('Gamma part'));
  });

  await step('a tap on the open page closes the menu', async () => {
    if (!phone) return;
    const top = name => page.locator('.side .top-row', { hasText: name });
    const gamma = (await tasks('Gamma part'))[0].chats[0];
    const pages = [
      ['#/board', top('Board'), page.locator('.top-row.active', { hasText: 'Board' })],
      ['#/artifacts', top('Artifacts'), page.locator('.top-row.active', { hasText: 'Artifacts' })],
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

  await step('an artifact beside the chat', async () => {
    writeFileSync(`${HOME}/page.html`, '<title>Sales</title><h1>Chart one</h1><button onclick="this.textContent=\'clicked\'">press</button>');
    await promisify(execFile)(BIN, ['artifact', 'publish', `${HOME}/page.html`], { env: { ...process.env, CLAUDE_CODE_SESSION_ID: A } });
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
    await page.locator('.chat-head .chip', { hasText: 'Sales' }).click();
    const frame = page.locator('.art-frames iframe:not(.loading)').contentFrame();
    await show(frame.getByRole('heading', { name: 'Chart one' }));
    await frame.getByRole('button').click();
    await show(frame.getByRole('button', { name: 'clicked' }));
    await shot('an artifact open');
    await button(phone ? 'Chat' : 'Close', page.locator('.art-head')).click();
    await gone(page.locator('.art-panel'));
    await show(answer('still there?'));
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
}
