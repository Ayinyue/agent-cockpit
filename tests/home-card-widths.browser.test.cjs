/* 首页整页宽度不能被内容牵着走。
   2026-12-09 她报："首页的卡片的宽度容易受到进度条等影响忽大忽小"。
   根因：.homepad 只写了 max-width + margin:0 auto，水平 auto 外边距让这个 flex 子项
   不再 stretch，宽度退化成 max-content——待办那句话、进度条里的账号名一变长，
   整页连同四块统计磁贴、Agent 卡片墙一起变宽；短了又缩回去。
   这里把待办文字和刷新进度条换长的，断言磁贴/卡片宽度一格都不动。 */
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

test('home cards keep their width when the todo text and refresh progress change', async () => {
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
    await page.evaluate(() => { clearInterval(pollTimer); S.view = 'home'; render(); });

    const widths = () => page.evaluate(() => ({
      pad: Math.round(document.querySelector('#home-body').getBoundingClientRect().width),
      stats: [...document.querySelectorAll('.hstat')].map((x) => Math.round(x.getBoundingClientRect().width)),
      cards: [...document.querySelectorAll('.hacard')].map((x) => Math.round(x.getBoundingClientRect().width)),
    }));
    const base = await widths();
    assert.equal(new Set(base.stats).size, 1, '四块统计磁贴必须等宽');
    assert.ok(base.stats[0] > 200, '磁贴要占满整行，而不是被内容缩成一小块');

    // ① 长待办 + 长进度条（正在读某个账号的额度）
    await page.evaluate(() => {
      S.data.alljob = { running: true, done: 3, total: 12, ok: 2, fail: 1, log: [],
        current: 'nick5101665674 的 WorkBuddy 额度（官网逐包，含历史账单）' };
      S.checkin = { ...(S.checkin || {}), items: [
        { product: 'workbuddy', name: 'WorkBuddy', claimable: true, reward: 100, unit: '积分', words: { act: '立刻签到' } },
        { product: 'trae-cn', name: 'Trae CN', claimable: true, reward: 100, unit: '积分', words: { act: '立刻签到' } },
        { product: 'minimax', name: 'MiniMax Code', claimable: true, reward: 1000, unit: '积分', words: { act: '立刻签到' } },
        { product: 'astudio', name: 'AStudio', claimable: true, words: { act: '确认领取' } },
        { product: 'raccoon', name: '商汤小浣熊', claimable: true, reward: 500, unit: '积分', words: { act: '去客户端领取' } },
      ] };
      renderHome(S.data);
    });
    const busy = await widths();
    assert.deepEqual(busy.stats, base.stats, '进度条出来之后统计磁贴不能换宽度');
    assert.deepEqual(busy.cards, base.cards, 'Agent 卡片墙不能跟着换列宽');
    assert.equal(busy.pad, base.pad, '整页宽度不能被内容撑开或缩回');

    // ② 待办写短、进度条收掉：同样一格不动
    await page.evaluate(() => {
      S.data.alljob = null;
      S.checkin = { ...(S.checkin || {}), items: [] };
      renderHome(S.data);
    });
    const quiet = await widths();
    assert.deepEqual(quiet.stats, base.stats, '待办变短之后磁贴不能缩回去');
    assert.deepEqual(quiet.cards, base.cards, '待办变短之后卡片墙不能缩回去');
    assert.deepEqual(errors, [], '首页不能有渲染报错');
  } finally {
    if (browser) await browser.close();
    await new Promise((resolve) => server.close(resolve));
  }
});
