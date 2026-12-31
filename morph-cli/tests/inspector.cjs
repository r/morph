// End-to-end audit of a disposable repository. See docs/TESTING.md.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { execFileSync, spawn } = require('node:child_process');
const { chromium } = require('playwright-core');

function serverUrl(server) {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error('Inspector startup timed out')), 10000);
    server.once('error', reject);
    server.once('exit', code => {
      clearTimeout(timer);
      reject(new Error('Inspector exited with code ' + code));
    });
    let log = '';
    server.stdout.on('data', bytes => {
      log += bytes.toString();
      const match = log.match(/http:\/\/127\.0\.0\.1:[1-9]\d*(?=\s)/);
      if (match) {
        clearTimeout(timer);
        resolve(match[0]);
      }
    });
  });
}

async function check(root) {
  const options = {
    cwd: root,
    env: {
      PATH: process.env.PATH, HOME: root, TMPDIR: root, GIT_CONFIG_NOSYSTEM: '1',
      GIT_AUTHOR_NAME: 'Example', GIT_AUTHOR_EMAIL: 'test@example.invalid',
      GIT_COMMITTER_NAME: 'Example', GIT_COMMITTER_EMAIL: 'test@example.invalid'
    }
  };
  const morph = (...args) => execFileSync('morph', args, options);
  const record = (id, messages) => JSON.parse(execFileSync('morph', [
    'session', 'record', '--messages', '-', '--session-id', 'review',
    '--turn-id', id, '--json',
  ], {...options, input: JSON.stringify(messages)}));
  morph('init', '--git-init', '--no-agent-capture');
  const prompt = '\n<em>Keep markup literal</em> ' + 'λ'.repeat(2500) + '\n';
  const result = 'response'.repeat(15000) + 'END';
  const call = { role: 'tool_call', content: 'shell', metadata: {
    call_id: 'invoke-6', input: { command: 'cargo test' }
  }};
  const full = record('fix', [
    { role: 'user', content: prompt }, call,
    { role: 'tool_result', content: result, metadata: {call_id: 'invoke-6', is_error: true} },
    { role: 'assistant', content: 'Test failed' }
  ]);
  morph('commit', '--staged', '--session', full.run, '-m', 'Retry uploads', '--metrics', '{"passed":3}');
  const pending = record('next-<u>', [call]);
  const trace = JSON.parse(morph('show', full.trace));
  // Some older traces carry a typed value under "text".
  const legacy = JSON.parse(morph('show', full.run));
  legacy.trace = legacy.pipeline = null;
  legacy.environment.parameters = {};
  fs.writeFileSync(path.join(root, 'legacy.json'), JSON.stringify(legacy));
  const payload = {text: {code: 'exact-value'}, call_id: 'typed'};
  fs.writeFileSync(path.join(root, 'trace.json'), JSON.stringify({
    type: 'trace', events: [{...trace.events[2], payload}]
  }));
  const typed = JSON.parse(morph('session', 'import', 'legacy.json', '--trace', 'trace.json', '--json'));

  const server = spawn('morph', ['serve', '--port', '0'], options);
  let browser;
  try {
    const url = await serverUrl(server);
    browser = await chromium.launch({executablePath: process.env.MORPH_CHROMIUM});
    const page = await browser.newPage({viewport: {width: 390, height: 844}});
    const errors = [];
    page.on('pageerror', error => errors.push(error.message));
    page.setDefaultTimeout(5000);
    await page.goto(url);
    const card = id => page.locator('[data-hash="' + id + '"]');
    await card(pending.run).click();
    assert.match(await page.locator('.commit-card').filter({hasText: 'Retry uploads'}).textContent(), /1 metric\b/);
    assert.match(await card(pending.run).textContent(), /pending.*partial.*next-<u>/);
    assert.equal(await card(pending.run).locator('u').count(), 0);
    await page.getByText('Partial transcript', {exact: true}).waitFor();
    await card(full.run).click();
    await page.locator('#detail a[href^="#commit/"]').filter({hasText: 'Retry uploads'}).click();
    await page.getByText('Open trace', {exact: true}).click();
    await page.getByText('Expand all').click();
    const rows = page.locator('#detail details:visible');
    assert.equal(await rows.first().locator('pre').textContent(), prompt);
    assert.equal(await rows.first().locator('em').count(), 0);
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth), 390);
    await page.setViewportSize({width: 1200, height: 800});
    const search = page.getByLabel('Search trace');
    const kind = page.getByLabel('Event type');
    const requests = [];
    page.on('request', req => requests.push(req.url()));
    await search.fill('invoke-6');
    await page.getByText('2 of 4 events', {exact: true}).waitFor();
    await kind.selectOption('errors');
    assert.equal(await rows.count(), 1);
    assert.equal(await rows.first().locator('pre').first().textContent(), result);
    await kind.selectOption('tools');
    await search.fill('cargo test');
    await page.getByText('1 of 4 events', {exact: true}).waitFor();
    assert.match(await rows.first().textContent(), /cargo test/);
    await search.fill('nothing matches');
    await page.getByText('0 of 4 events', {exact: true}).waitFor();
    assert.deepEqual(requests, []);
    const [download] = await Promise.all([
      page.waitForEvent('download'), page.getByText('Download trace JSON').click()
    ]);
    assert.deepEqual(JSON.parse(fs.readFileSync(await download.path())), trace);
    await page.goto(url + '#trace/' + typed.trace);
    await page.locator('#detail .hash').filter({hasText: typed.trace}).waitFor();
    await page.getByText('Expand all').click();
    assert.deepEqual(JSON.parse(await rows.first().locator('pre').textContent()), payload);
    assert.deepEqual(errors, []);
    console.log('Inspector passed on mobile and desktop.');
  } finally {
    server.kill();
    await browser?.close();
  }
}

const root = fs.mkdtempSync(path.join(os.tmpdir(), 'morph-inspector-'));
check(root)
  .catch(error => { console.error(error); process.exitCode = 1; })
  .finally(() => fs.rmSync(root, {recursive: true, force: true}));
