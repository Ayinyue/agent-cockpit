/* 用量统计的三处反馈（2026-12-09 审核后修）：
   ① 整机采集一轮要 30–110 秒，上一轮快照不能装成"已经最终"——采集没跑完时页面要明说；
   ② 默认自动刷新从 30 秒改成 5 分钟（一次采集比 30 秒还长，等于一直重扫）；
   ③ 「刷新数据」点下去要当场变「读取中…」并锁住，回来再恢复。 */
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

test('usage page says when the machine scan is still running and the refresh button reports progress', async () => {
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
    await page.evaluate(() => {
      clearInterval(pollTimer);
      const orig = invoke;
      window.__usageCalls = 0;
      const day = new Date();
      const date = `${day.getFullYear()}-${String(day.getMonth() + 1).padStart(2, '0')}-${String(day.getDate()).padStart(2, '0')}`;
      const payload = {
        generated_at: Date.now() / 1000, updating: true,
        sources: [
          { id: 'qoder-cn|local', app_id: 'qoder-cn', app_name: 'Qoder CN', instance_name: '本机共用记录', unit: 'tokens', status: 'ready', count_in_total: true,
            days: [{ date, exact_tokens: 1200, estimated_tokens: 0, tokens: 1200, requests: 2, models: [] }] },
          { id: 'astudio|unavailable', app_id: 'astudio', app_name: 'AStudio', unit: 'tokens', status: 'unavailable', count_in_total: false, days: [], reason: '没有可读取的按日期用量记录。' },
        ],
        monitor: { samples: 1, history: [] },
      };
      invoke = (cmd, args) => {
        if (cmd === 'usage_dashboard') {
          window.__usageCalls++;
          return new Promise((resolve) => setTimeout(() => resolve(JSON.parse(JSON.stringify(payload))), 1200));
        }
        return orig(cmd, args);
      };
      S.view = 'usage'; render();
    });

    // 第一轮（页面自己触发）跑完：采集还在进行（updating=true），页面必须直说，不能装成最终数据
    await page.waitForFunction(() => document.querySelector('#ud-status') && /正在整机采集/.test(document.querySelector('#ud-status').textContent),
      null, { timeout: 6000 });
    const afterFirst = await page.evaluate(() => ({
      status: document.querySelector('#ud-status').textContent,
      note: [...document.querySelectorAll('.ud-note')].map((n) => n.textContent).join(' '),
      interval: document.querySelector('#ud-interval').value,
      calls: window.__usageCalls,
    }));
    assert.match(afterFirst.status, /1–2 分钟/);
    assert.match(afterFirst.note, /可能暂时偏少/, '要挂一条"数字可能偏少"的说明');
    assert.equal(afterFirst.interval, '300', '默认自动刷新改成 5 分钟');
    assert.equal(afterFirst.calls, 1);

    // ③ 人手点「刷新数据」：当场「读取中…」+ 禁用，期间重复点只发一次
    await page.evaluate(() => {
      const b = [...document.querySelectorAll('button')].find((x) => x.textContent.trim() === '刷新数据');
      b.click(); b.click();
    });
    const busy = await page.evaluate(() => {
      const b = [...document.querySelectorAll('button')].find((x) => x.textContent.includes('读取中…'));
      return { label: b ? b.textContent : '', disabled: !!(b && b.disabled), calls: window.__usageCalls };
    });
    assert.equal(busy.label, '读取中…');
    assert.equal(busy.disabled, true);
    assert.equal(busy.calls, 2, '重复点只多发一次请求');

    await page.waitForFunction(() => ![...document.querySelectorAll('button')].some((x) => x.textContent.includes('读取中…')),
      null, { timeout: 6000 });
    assert.equal(await page.evaluate(() => [...document.querySelectorAll('button')].filter((b) => b.textContent.trim() === '刷新数据' && !b.disabled).length >= 1), true);
    assert.deepEqual(errors, []);
  } finally {
    if (browser) await browser.close();
    await new Promise((resolve) => server.close(resolve));
  }
});
