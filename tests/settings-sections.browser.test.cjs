/* Browser regression: every settings section must render without JS errors (mock data only).

   2026-12-08 线上报过的错：设置 → 凭据安全 显示「渲染出错 ReferenceError: note is not defined」。
   根因是 note() 这个灰色说明行的小助手只定义在 storageSection 内部，securitySection 直接调用就炸。
   这类「编辑器里是合法语法、只有真开那一节才抛」的错误，Rust 测试和纯函数用例都碰不到，
   所以这里按节遍历渲染，再用真实形状的数据把 凭据安全 的两层分支都走一遍。 */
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

test('every settings section renders without a 渲染出错 placeholder', async () => {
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

    // 1) 全部节都点一遍：不允许出现 safe() 兜底出来的「渲染出错」
    const sections = await page.evaluate(() => SET_SECTIONS.map(([id]) => id));
    assert.ok(sections.includes('security') && sections.includes('storage'));
    for (const section of sections) {
      const bad = await page.evaluate((sec) => {
        S.view = 'settings'; setSection = sec; renderSettings();
        const text = document.querySelector('#set-body').textContent;
        return text.includes('渲染出错') ? text.slice(0, 200) : '';
      }, section);
      assert.equal(bad, '', `设置 → ${section} 节渲染时报错`);
    }

    // 2) 凭据安全：没设主密码（会走到「设主密码（第二层）」与「这些不动」两处说明行）
    const firstLayer = await page.evaluate(() => {
      S.vault = { supported: true, has_password: false, locked: false, count: 3, plaintext_left: 0,
        file: 'C:\\AgentData\\.agent-cockpit\\vault.json', updated: 1740000000, hint: '', error: '' };
      S.view = 'settings'; setSection = 'security'; renderSettings();
      return document.querySelector('#set-body').textContent;
    });
    assert.doesNotMatch(firstLayer, /渲染出错/, '没设主密码时凭据安全要能渲染');
    assert.match(firstLayer, /保管箱/);
    assert.match(firstLayer, /仅 Windows 账户绑定/);
    assert.match(firstLayer, /设主密码（第二层）/);
    assert.match(firstLayer, /这些不动/);

    // 3) 凭据安全：设了主密码且当前锁定（会走到「解锁」里的提示行，以及主密码/立即锁定的分支）
    const locked = await page.evaluate(() => {
      S.vault = { supported: true, has_password: true, locked: true, count: 3, plaintext_left: 0,
        file: 'C:\\AgentData\\.agent-cockpit\\vault.json', updated: 1740000000, hint: '生日', error: '' };
      setSection = 'security'; renderSettings();
      return document.querySelector('#set-body').textContent;
    });
    assert.doesNotMatch(locked, /渲染出错/, '锁定状态下凭据安全要能渲染');
    assert.match(locked, /已设主密码 · 当前锁定/);
    assert.match(locked, /输入主密码/);
    assert.match(locked, /改主密码/);
    assert.match(locked, /移除主密码/);
    assert.doesNotMatch(locked, /立即锁定/, '锁定时不该再给「立即锁定」');

    // 4) 凭据安全：非 Windows（没有 DPAPI）
    const unsupported = await page.evaluate(() => {
      S.vault = { supported: false };
      setSection = 'security'; renderSettings();
      return document.querySelector('#set-body').textContent;
    });
    assert.match(unsupported, /这台机器不是 Windows/);

    // 5) 存储：完整报告形状（storageSection 里 note() 用得最多的一节）
    const storage = await page.evaluate(() => {
      S.storage = { root: 'C:\\Users\\\\example\\.agent-cockpit', drive: 'C', free_gb: 12.5, sys_drive: 'C', sys_free_gb: 12.5,
        is_default: true, suggested: { path: 'D:\\AgentData\\.agent-cockpit', why: 'D 盘还有 300 GB' },
        drives: [{ drive: 'C', fs: 'NTFS', ntfs: true, total_gb: 476, free_gb: 12.5 }],
        instances: [{ app: 'WorkBuddy', mb: 1200, accounts: [{ name: '账号1', mb: 1200 }] }],
        sizes: true, total_mb: 1200, shared_mb: 0, backups_mb: 0, inbound: ['C:\\Users\\\\example\\.workbuddy'], dangling: [] };
      S.junk = [{ id: 'j1', path: 'C:\\Users\\\\example\\.agent-cockpit\\backups\\old', mb: 30, note: '两周以上的旧备份' }];
      setSection = 'storage'; renderSettings();
      return document.querySelector('#set-body').textContent;
    });
    assert.doesNotMatch(storage, /渲染出错/, '存储节要能渲染');
    assert.match(storage, /搬到别的盘/);
    assert.match(storage, /换号入口/);
    assert.match(storage, /可回收的残留（1 项 · 30 MB）/);

    assert.deepEqual(errors, [], '页面不能有 JS 报错');
  } finally {
    await browser?.close();
    server.close();
  }
});

