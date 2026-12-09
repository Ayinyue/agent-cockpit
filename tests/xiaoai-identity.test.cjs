#!/usr/bin/env node
// 超级小爱「身份卡」接线：只读本机缓存、不接管共享档案、不联网取数。
// 这里按源码切片盯住关键边界，防止以后被通用 Electron 逻辑带回去接管 profile 或自动换号。
const fs = require('fs');
const path = require('path');
const root = path.join(__dirname, '..');
const read = (p) => fs.readFileSync(path.join(root, p), 'utf8');
let failed = 0;
function ok(cond, msg) {
  if (cond) { console.log(`  ✓ ${msg}`); return; }
  console.error(`  ✗ ${msg}`);
  failed++;
}

const discover = read('src-tauri/src/discover.rs');
const registry = read('src-tauri/src/registry.rs');
const machine = read('src-tauri/src/machine.rs');
const commands = read('src-tauri/src/commands.rs');
const state = read('src-tauri/src/state.rs');
const xiaoai = read('src-tauri/src/xiaoai.rs');
const app = read('ui/app.js');

console.log('发现与隔离');
ok(discover.includes('"小爱", "xiaoai"'), '只按产品名收录小爱');
ok(!discover.includes('"xiaomi"'), '不按 xiaomi/小米 泛收互联服务');
ok(discover.includes('fn is_xiaoai'), '有 is_xiaoai');
ok(discover.includes('fn can_auto_isolate'), '隔离判定排除小爱');
ok(registry.includes('crate::discover::is_xiaoai'), '自定义程序也不猜小爱的共享档案');

console.log('读取与动作');
ok(machine.includes('mod xiaoai'), 'machine 挂上小爱模块');
ok(machine.includes('xiaoai::supports(app_id)'), 'machine::read 先分流转小爱专用读取');
ok(commands.includes('machine::xiaoai::handle_action'), '动作先过小爱边界');
ok(xiaoai.includes('不接管小米互联档案'), '说明里写清不接管共享档案');
ok(xiaoai.includes('"swap_set"') && xiaoai.includes('"launch" => fail'), '换号/隔离启动一律拒绝');
ok(xiaoai.includes('identity_from_snapshot'), '身份只取白名单字段');
ok(xiaoai.includes('launch_and_sync'), '支持打开客户端并等同步');
ok(xiaoai.includes('SYNC_HINT_SEC'), '缓存新旧阈值独立于 6 小时 stale');
ok(xiaoai.includes('use rusqlite'), '积分缓存用 Rust 只读查询');
ok(!xiaoai.includes('bundled_agenthub'), '不再借 Python 读库');

console.log('状态字段');
ok(state.includes('let identity_only = crate::machine::xiaoai::matches_app'), '程序级 identity_only');
ok(state.includes('"identity_only": identity_only'), '程序包输出 identity_only');
ok(state.includes('let identity_match'), '身份卡按缓存身份判定当前账号');
ok(state.includes('"sync_hint"'), '卡片带 sync_hint');
ok(state.includes('!identity_only'), '小爱不并进 6 小时 stale');

console.log('界面');
ok(app.includes('function syncXiaoaiQuota'), '有「打开并同步积分」的等待反馈');
ok(app.includes("action: 'launch_and_sync'"), '同步按钮走 launch_and_sync');
ok(app.includes('打开小爱客户端'), '主按钮不提供隔离启动');
ok(app.includes('identity_only ? \'identity_only\''), '向导按身份卡建卡');
ok(app.includes("origin: w.app.identity_only ? 'identity_only'"), '建卡来源写死 identity_only');
ok(app.includes('仅身份卡（不接管档案'), '确认页说明管理方式');
ok(app.includes("ORIGIN_TXT = {"), '来源文案含身份卡');
ok(app.includes('不联网取数'), '界面明确驾驶舱不联网');

if (failed) { console.error(`\n${failed} 项没通过`); process.exit(1); }
console.log('\n全部通过');
