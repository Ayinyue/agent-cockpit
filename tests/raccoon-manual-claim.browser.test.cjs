/* 小浣熊 2026-12-09 改版：签到要在客户端点「领取」并过阿里云滑块，程序替不了。
   签到行不能再给一个点下去必失败的红字按钮，要变成「去客户端领取」并把客户端打开。
   这条用例守两件事：① 这一行画得出来（状态里带 manual，别把整页渲染带崩）；
   ② 点它是 launch_app，不是 checkin_claim。 */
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

test('raccoon manual claim row opens the client instead of claiming', async () => {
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
          product: 'raccoon', name: '商汤小浣熊', app: 'raccoon', scope: 'product',
          supported: true, auto: false, manual: true, activity_on: true,
          signed_today: false, claimable: true, reward: 500, unit: '积分', streak: 0,
          note: '小浣熊的签到改成「点按钮 + 滑块验证」了：打开客户端点「领取」并拖过滑块。',
          words: { done: '今天已到账', go: '今天可领', act: '去客户端领取', wait: '今天还没登录' },
        }],
      };
      S.view = 'checkin';
      render();
    });
    await page.waitForFunction(() => [...document.querySelectorAll('button')]
      .some((b) => b.textContent.trim() === '去客户端领取'), null, { timeout: 3000 });

    assert.deepEqual(errors, [], '签到页不能有渲染报错');
    const row = await page.evaluate(() => ({
      badge: [...document.querySelectorAll('.ci-badge')].map((b) => b.textContent.trim()),
      claim: [...document.querySelectorAll('button')].filter((b) => b.textContent.trim() === '处理中…').length,
    }));
    assert.ok(row.badge.some((x) => /可领/.test(x)), '状态列要写「今天可领」');
    assert.equal(row.claim, 0);

    await page.evaluate(() => [...document.querySelectorAll('button')]
      .find((b) => b.textContent.trim() === '去客户端领取').click());
    await page.waitForTimeout(200);
    const after = await page.evaluate(() => ({
      calls: window.__calls.filter((c) => c.startsWith('action:')),
      toast: [...document.querySelectorAll('#toast div')].map((t) => t.textContent).join(' '),
    }));
    assert.deepEqual(after.calls, ['action:launch_app'], '点这一行只该打开客户端，不能去发领取请求');
    assert.match(after.toast, /滑块/);
  } finally {
    if (browser) await browser.close();
    await new Promise((resolve) => server.close(resolve));
  }
});
