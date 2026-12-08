/* 刷新额度这类"点完要等十几秒"的按钮必须有看得见的进行中状态。
   2026-12-08 她报的原话：点「刷新额度」之后没有任何等待反馈，分不清是没点上还是后台在跑。
   这里把 invoke 摞一层 1.2 秒的延迟，断言：
   ① 点完立刻变「读取中…」并 disabled、挂一条不会自己消失的提示；
   ② 期间重复点只发一次请求；
   ③ 回来之后按钮恢复、提示收掉；
   ④ 首页「一键刷新全部额度」同样即时变「正在提交…」，且只发一次 refresh_all。 */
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

/* invoke 是 app.js 顶层的 let，直接换掉即可（现有浏览器用例都这么用 S / render） */
const stall = () => {
  const orig = invoke;
  window.__quotaCalls = 0;
  window.__allCalls = 0;
  invoke = (cmd, args) => {
    const p = (args && args.payload) || {};
    if (cmd === 'action' && p.action === 'quota_refresh') {
      window.__quotaCalls++;
      return new Promise((resolve) => setTimeout(
        () => resolve({ ok: true, msg: `读到「${p.name}」1200 积分`, app: p.app, name: p.name }), 1200));
    }
    if (cmd === 'action' && p.action === 'refresh_all') {
      window.__allCalls++;
      return new Promise((resolve) => setTimeout(() => resolve({ ok: true, msg: '已经在后台跑了' }), 1200));
    }
    return orig(cmd, args);
  };
};

test('quota refresh buttons show pending state and stay single-shot', async () => {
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

    // ① 账号详情「额度」分组里的「↻ 刷新额度」：点完立刻有进行中状态
    await page.evaluate(() => openDetail('qoder-cn', '账号2', 'quota'));
    await page.waitForFunction(() => [...document.querySelectorAll('button')]
      .some((b) => b.textContent.trim() === '↻ 刷新额度'), null, { timeout: 3000 });

    await page.evaluate(stall);
    const clicked = await page.evaluate(() => {
      const b = [...document.querySelectorAll('button')].find((x) => x.textContent.trim() === '↻ 刷新额度');
      if (!b) return false;
      b.click();
      return true;
    });
    assert.equal(clicked, true, '额度分组里要有「↻ 刷新额度」');

    const pending = await page.evaluate(() => ({
      busy: [...document.querySelectorAll('button')].filter((b) => b.textContent.includes('读取中') && b.disabled).length,
      live: [...document.querySelectorAll('#toast .live')].map((t) => t.textContent),
    }));
    assert.equal(pending.busy, 1, '按钮应该变成「读取中…」并 disabled');
    assert.equal(pending.live.length, 1, '应该挂一条常驻提示');
    assert.match(pending.live[0], /正在读「/);

    // ② 期间重复点击：命中 disabled 的那颗，不能再发一次请求
    await page.evaluate(() => {
      const b = [...document.querySelectorAll('button')].find((x) => x.textContent.includes('读取中'));
      b.click(); b.click();
      // 也直接走一次入口，验证防重入（拿真正在忙的那个键，别看死某个账号名）
      const key = Object.keys(S.quotaBusy || {})[0];
      const app = key.split('/')[0];
      const name = key.split('/').slice(1).join('/');
      refreshQuota(app, name);
      refreshQuota(app, name);
    });
    await page.waitForTimeout(300);
    assert.equal(await page.evaluate(() => window.__quotaCalls), 1, '重复点只发一次请求');

    // ③ 回来之后按钮恢复、提示收掉
    await page.waitForFunction(() => ![...document.querySelectorAll('button')].some((b) => b.textContent.includes('读取中')),
      null, { timeout: 5000 });
    const done = await page.evaluate(() => ({
      calls: window.__quotaCalls,
      back: [...document.querySelectorAll('button')].filter((b) => b.textContent.trim() === '↻ 刷新额度' && !b.disabled).length,
      live: document.querySelectorAll('#toast .live').length,
    }));
    assert.equal(done.calls, 1);
    assert.ok(done.back >= 1, '按钮要恢复成「↻ 刷新额度」且可点');
    assert.equal(done.live, 0, '结果回来之后常驻提示要收掉');

    // ④ 首页「↻ 一键刷新全部额度」：提交那一下也要有反馈，且只发一次
    await page.evaluate(() => { closeDetailNow(); S.view = 'home'; render(); });
    await page.evaluate(stall);
    await page.evaluate(() => [...document.querySelectorAll('button')]
      .find((x) => x.textContent.includes('一键刷新全部额度')).click());

    const allPending = await page.evaluate(() => {
      const b = [...document.querySelectorAll('button')].find((x) => x.textContent.includes('正在提交'));
      return {
        label: b ? b.textContent : '',
        disabled: !!(b && b.disabled),
        live: [...document.querySelectorAll('#toast .live')].map((t) => t.textContent).join(''),
      };
    });
    assert.match(allPending.label, /正在提交…/);
    assert.equal(allPending.disabled, true);
    assert.match(allPending.live, /正在逐个账号读额度/);

    await page.evaluate(() => { [...document.querySelectorAll('button')].find((x) => x.textContent.includes('正在提交')).click(); refreshAllQuota(); });
    assert.equal(await page.evaluate(() => window.__allCalls), 1, '提交期间再点也只发一次 refresh_all');

    await page.waitForFunction(() => ![...document.querySelectorAll('button')].some((x) => x.textContent.includes('正在提交')),
      null, { timeout: 6000 });
    assert.equal(await page.evaluate(() => document.querySelectorAll('#toast .live').length), 0, '提交完成收掉常驻提示');

    // ⑤ 首页「✓ 一键签到」：手上没有可领清单时要先自己去查一圈（最长 6 秒），
    //    这段以前完全静默，跟"点了没反应"一样
    await page.evaluate(() => {
      const orig = invoke;
      window.__ciRefresh = 0;
      invoke = (cmd, args) => {
        const p = (args && args.payload) || {};
        if (cmd === 'action' && p.action === 'checkin_refresh') {
          window.__ciRefresh++;
          return new Promise((res) => setTimeout(() => res({ ok: true }), 600));
        }
        if (cmd === 'action' && p.action === 'checkin_view') {
          return Promise.resolve({ ok: true, items: [], refreshing: false });
        }
        return orig(cmd, args);
      };
      // render() 会用后端快照覆盖手上这份，只有 fetched_at 更新才留得住；
      // 这里给一个更"新"的空清单，模拟"今天确实没得领、得先自己查一圈"
      S.checkin = { ok: true, items: [], fetched_at: ((S.data.checkin && S.data.checkin.fetched_at) || 0) + 1 };
      S.view = 'home';
      render();
    });
    await page.evaluate(() => [...document.querySelectorAll('button')]
      .find((x) => x.textContent.includes('一键签到')).click());

    const claimPending = await page.evaluate(() => {
      const b = [...document.querySelectorAll('button')].find((x) => x.textContent.includes('正在查能领的'));
      return {
        found: !!b,
        disabled: !!(b && b.disabled),
        live: [...document.querySelectorAll('#toast .live')].map((t) => t.textContent).join(''),
      };
    });
    assert.equal(claimPending.found, true, '一键签到要当场变成「正在查能领的…」');
    assert.equal(claimPending.disabled, true, '查的时候不能重复点');
    assert.match(claimPending.live, /正在查今天哪几家能领/);

    await page.evaluate(() => { claimAllCheckin(); claimAllCheckin(); });
    await page.waitForTimeout(300);
    assert.equal(await page.evaluate(() => window.__ciRefresh), 1, '重复点只查一次');

    await page.waitForFunction(() => {
      const b = [...document.querySelectorAll('button')].find((x) => x.textContent.includes('一键签到'));
      return !!b && !b.disabled;
    }, null, { timeout: 8000 });
    assert.equal(await page.evaluate(() => document.querySelectorAll('#toast .live').length), 0, '查完收掉常驻提示');

    // ⑥ 顶栏那颗「刷新」（右上角）：同样要立刻变「读取中…」并锁住，4 秒轮询不该让它闪
    await page.evaluate(() => {
      const orig = invoke;
      window.__stateCalls = 0;
      invoke = (cmd, args) => {
        if (cmd === 'get_state') {
          window.__stateCalls++;
          return new Promise((res) => setTimeout(() => orig(cmd, args).then(res), 1200));
        }
        return orig(cmd, args);
      };
    });
    await page.evaluate(() => { S.view = 'home'; render(); document.getElementById('btn-home-reload').click(); });
    await page.waitForFunction(() => {
      const b = document.getElementById('btn-home-reload');
      return !!b && b.disabled && b.textContent.includes('读取中');
    }, null, { timeout: 3000 });
    const reloadPending = await page.evaluate(() => ({
      label: document.getElementById('btn-home-reload').textContent,
      disabled: document.getElementById('btn-home-reload').disabled,
      busy: document.getElementById('btn-home-reload').classList.contains('busy'),
    }));
    assert.match(reloadPending.label, /读取中…/);
    assert.equal(reloadPending.disabled, true);
    assert.equal(reloadPending.busy, true);

    await page.evaluate(() => document.getElementById('btn-home-reload').click()); // disabled：点不动
    await page.waitForTimeout(300);
    assert.equal(await page.evaluate(() => window.__stateCalls), 1, '顶栏刷新重复点只发一次 get_state');

    await page.waitForFunction(() => !document.getElementById('btn-home-reload').disabled, null, { timeout: 5000 });
    assert.equal(await page.evaluate(() => document.getElementById('btn-home-reload').textContent.trim()), '刷新',
      '读完恢复成「刷新」');

    assert.deepEqual(errors, [], '页面不能有 JS 报错');
  } finally {
    await browser?.close();
    server.close();
  }
});
