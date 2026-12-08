/* Browser regression for the standalone plans overview page (mock data only). */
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

test('plans overview groups by product, sorts by expiry and jumps back to settings', async () => {
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  let browser;
  try {
    browser = await launchBrowser({});
    const page = await browser.newPage({ viewport: { width: 1320, height: 850 } });
    const errors = [];
    page.on('pageerror', error => errors.push(error.message));
    await page.addInitScript(() => localStorage.setItem('cockpit-toured', '1'));
    await page.goto(`http://127.0.0.1:${server.address().port}/`, { waitUntil: 'networkidle' });
    await page.waitForFunction(() => typeof S !== 'undefined' && S.data && !S.busy);
    await page.evaluate(() => { clearInterval(pollTimer); S.view = 'plans'; render(); });
    await page.waitForFunction(() => document.querySelectorAll('#plans-ov-body .plans-group').length === 2);

    const shot = await page.evaluate(() => ({
      visible: !document.querySelector('#view-plans').hidden,
      groups: [...document.querySelectorAll('#plans-ov-body .plans-group-head b')].map((b) => b.textContent),
      cards: document.querySelectorAll('#plans-ov-body .plan-card').length,
      summary: document.querySelector('#plans-ov-body .plans-summary').textContent,
      count: document.querySelector('#plans-ov-count').textContent,
    }));
    assert.equal(shot.visible, true);
    assert.deepEqual(shot.groups, ['手工登记示例', 'LongCat 龙猫'], '最近到期的产品排前面');
    assert.equal(shot.cards, 2, '每个套餐一张卡');
    assert.match(shot.summary, /2 份套餐/);
    assert.match(shot.summary, /联网 1 份/);
    assert.match(shot.count, /2 份 · 2 个产品/);

    // 侧栏「更多」清单里要有这一页的入口（弹层本身收在 bottom 菜单里，这里查清单即可）
    const menu = await page.evaluate(() => ({
      label: SIDE_MENU_ITEMS.plans && SIDE_MENU_ITEMS.plans[0],
      inMore: sideMenuSplit().more.includes('plans'),
    }));
    assert.deepEqual(menu, { label: '套餐概览', inMore: true });

    await page.click('#btn-plans-ov-goto');
    const jump = await page.evaluate(() => ({ view: S.view, section: setSection, settings: !document.querySelector('#view-settings').hidden }));
    assert.deepEqual(jump, { view: 'settings', section: 'plans', settings: true });

    await page.evaluate(() => { S.view = 'plans'; render(); });
    await page.waitForFunction(() => [...document.querySelectorAll('#plans-ov-body .btn')].some((b) => b.textContent.includes('登记套餐')));
    await page.evaluate(() => [...document.querySelectorAll('#plans-ov-body .btn')].find((b) => b.textContent.includes('登记套餐')).click());
    const jump2 = await page.evaluate(() => ({ view: S.view, section: setSection }));
    assert.deepEqual(jump2, { view: 'settings', section: 'plans' });
    assert.deepEqual(errors, [], '页面不能有 JS 报错');
  } finally {
    await browser?.close();
    server.close();
  }
});
