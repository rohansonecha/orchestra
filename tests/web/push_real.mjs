// A real push through Google, to a real Chromium. NOT IN CI: see push_real.sh,
// which starts it.
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import { userInfo } from 'node:os';
import { join } from 'node:path';

const { URL: BASE, TOKEN, HOME } = process.env;
assert.notEqual(HOME, userInfo().homedir, 'only in a test HOME: start it with push_real.sh');
const { chromium } = createRequire(join(process.env.PLAYWRIGHT || process.cwd(), 'x.js'))('playwright');

// Private windows have no push, and the headless shell has none at all.
const context = await chromium.launchPersistentContext(join(HOME, 'profile'), {
  channel: 'chromium', ignoreDefaultArgs: ['--disable-background-networking'],
});
try {
  await context.grantPermissions(['notifications'], { origin: BASE });
  const page = context.pages()[0] || await context.newPage();
  page.setDefaultTimeout(15000);
  await page.goto(`${BASE}/#/settings`);
  await page.getByLabel('Token').fill(TOKEN);
  await page.getByRole('button', { name: 'Sign in' }).click();
  const toggle = page.getByRole('switch', { name: 'Notifications on this device' });
  const flip = () => page.locator('.toggle', { has: toggle }).locator('.toggle-track').click();
  const is = async on => {
    for (const end = Date.now() + 15000; !(await toggle.isEnabled() && await toggle.isChecked() === on);) {
      assert.ok(Date.now() < end, `notifications are ${on ? 'on' : 'off'}`);
      await new Promise(r => setTimeout(r, 100));
    }
  };
  const shown = () => page.evaluate(async () => (await (await navigator.serviceWorker.ready).getNotifications()).map(n => [n.title, n.body]));
  const started = Date.now();
  let got = [];
  // Google at times calls a new subscription expired: then a new one.
  for (let i = 1; i <= 3 && !got.length; i++) {
    await is(false);
    await flip();
    await is(true);
    const answer = page.waitForResponse(r => r.url().endsWith('/test'));
    await page.getByRole('button', { name: 'Send a test' }).click();
    const status = (await answer).status();
    console.log(`subscription ${i}: orchestra answers ${status}`);
    for (const end = Date.now() + (status === 200 ? 10000 : 0); Date.now() < end && !got.length;) {
      got = await shown();
      await new Promise(r => setTimeout(r, 200));
    }
    if (got.length) break;
    // An expired one is off by itself, once the page has asked again.
    while (!await toggle.isEnabled()) await new Promise(r => setTimeout(r, 100));
    if (await toggle.isChecked()) await flip();
  }
  assert.deepEqual(got, [['Notifications work on this device', 'This is a test.']]);
  console.log(`ok: a real notification after ${Math.round((Date.now() - started) / 1000)} s`);
} finally {
  await context.close();
}
