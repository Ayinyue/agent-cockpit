/* CodeArts 2026-12-09：状态里那句「临时凭据过期」不是登录过期。
   实测打开客户端约 4 秒就把新的 IAM 凭据写回 secretStorage，接口随之可用。
   所以签到行该给「打开 CodeArts 续期」，而不是让她去「登录并领取」（那会让她以为号掉了）。 */
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const http = require('node:http');

const { launchBrowser } = require('./browser-launch.cjs');
const root = path.resolve(__dirname, '../ui');
const mime = { '.html': 'text/html', '.js': 'text/javascript', '.css': 'text/css', '.svg': 'image/svg+xml', '.png': 'image/png' };
const server = http.createServer((req, res) => {
  const requested = decodeURIComponent(new URL(req.url, 'http://localhost').pathname);
  const file = path.resolve(root, '.' + (requested === '/' ? '/index.html' : requested));
  if (file !== root && !file.startsWith(root + path.sep)) { res.writeHead(403).end(); return; }
  fs.readFile(file, (error, bytes) => {
    if (error) { res.writeHead(404).end(); return; }
    res.setHeader('Content-Type', mime[path.extname(file)] || 'application/octet-stream'); res.end(bytes);
  });
});

test('codearts expired credentials offer a renew button, not a re-login claim', async () => {
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  let browser;
  try {
    browser = await launchBrowser({});
    const page = await browser.newPage({ viewport: { width: 1320, height: 850 } });
    const errors = [];
    page.on('pageerror', (error) => errors.push(error.message));
    await page.addInitScript(() => localStorage.setItem('cockpit-toured', '1'));
    await page.goto(`http://127.0.0.1:${server.address().port}/`, { waitUntil: 'networkidle' });
    await page.waitForFunction(() => typeof S !== 'undefined' && S.data && !S.busy);
    await page.evaluate(() => { clearInterval(pollTimer); });

    await page.evaluate(() => {
      const orig = invoke;
      window.__calls = [];
      invoke = (cmd, args) => {
        const p = (args && args.payload) || {};
        window.__calls.push(`${cmd}:${p.action || ''}`);
        if (cmd === 'action' && p.action === 'launch_app') return Promise.resolve({ ok: true });
        return orig(cmd, args);
      };
      S.checkin = {
        ok: true,
        fetched_at: ((S.data.checkin && S.data.checkin.fetched_at) || 0) + 1,
        items: [{
          product: 'codearts', name: 'CodeArts', app: 'codearts', scope: 'product',
          supported: true, auto: true, activity_on: true, signed_today: null, claimable: false,
          need_login: true, not_logged_in: true, expired_login: true,
          reward: 100, unit: '积分',
          note: '临时凭据过期了（登录本身还在）。打开 CodeArts 客户端一次就会自动续期，一般不用重新登录。',
        }],
      };
      S.view = 'checkin';
      render();
    });
    await page.waitForFunction(() => [...document.querySelectorAll('button')]
      .some((b) => b.textContent.trim() === '打开 CodeArts 续期'), null, { timeout: 3000 });

    assert.deepEqual(errors, [], '签到页不能有渲染报错');
    const labels = await page.evaluate(() => [...document.querySelectorAll('button')].map((b) => b.textContent.trim()));
    assert.equal(labels.filter((x) => x === '登录并领取').length, 0, '不能让她以为是号掉了要重新登');

    await page.evaluate(() => [...document.querySelectorAll('button')]
      .find((b) => b.textContent.trim() === '打开 CodeArts 续期').click());
    await page.waitForTimeout(200);
    const after = await page.evaluate(() => ({
      calls: window.__calls.filter((c) => c.startsWith('action:')),
      toast: [...document.querySelectorAll('#toast div')].map((t) => t.textContent).join(' '),
      label: [...document.querySelectorAll('button')].map((b) => b.textContent.trim()).find((x) => x.startsWith('打开 CodeArts')),
    }));
    assert.deepEqual(after.calls, ['action:launch_app'], '点它只该打开客户端续期，不能发领取请求');
    assert.match(after.toast, /续期/);
    assert.equal(after.label, '打开 CodeArts 续期', '打完要恢复原文案');
  } finally {
    if (browser) await browser.close();
    await new Promise((resolve) => server.close(resolve));
  }
});
