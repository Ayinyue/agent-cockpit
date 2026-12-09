#!/usr/bin/env node
// 账号卡隐藏（单向联动）：账号卡是总开关，签到行单独隐藏不影响账号卡。
// 这里按源码切片盯住四条接线，防止以后又退回到「藏签到顺手藏卡」的老行为。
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

const checkin = read('src-tauri/src/checkin.rs');
const commands = read('src-tauri/src/commands.rs');
const app = read('ui/app.js');
const styles = read('ui/styles.css');
const state = read('src-tauri/src/state.rs');

console.log('账号卡 / 签到隐藏的接线');
const acct = checkin.split('pub fn set_account_hidden')[1]?.split('pub fn set_card_hidden')[0] || '';
ok(!acct.includes('set_instance_hidden'), 'set_account_hidden 不再写账号卡 hidden');
ok(acct.includes('sync_checkin_hidden'), 'set_account_hidden 走签到自己的清单');
const card = checkin.split('pub fn set_card_hidden')[1]?.split('\npub fn ')[0] || '';
ok(card.includes('set_instance_hidden'), 'set_card_hidden 写账号卡有多少 hidden');
ok(card.includes('sync_checkin_hidden'), 'set_card_hidden 联动签到清单');
ok(checkin.includes('st["hidden_accounts"] = json!(list)'), '签到隐藏清单落盘');
ok(acct.includes('这张账号卡已隐藏'), '卡被藏时签到行恢复会被拒并给原因');

console.log('命令路由');
ok(/"hide_card" \| "unhide_card"/.test(commands), 'hide_card / unhide_card 有路由');
ok(/"hide_account", "unhide_account", "hide_card", "unhide_card"/.test(commands), '空入参也由 app_free 接住');

console.log('前端账号卡');
ok(app.includes('S.cardShowHidden'), '有「显示已隐藏」开关');
ok(app.includes('i.hidden !== true'), '默认过滤掉隐藏卡片');
ok(app.includes('已隐藏 ${hiddenCards.length} 个账号'), '底部给出已隐藏数量');
ok(app.includes("run('hide_card'"), '卡片上能隐藏');
ok(app.includes("run('unhide_card'"), '卡片上能恢复');
ok(app.includes("card-hidden"), '隐藏卡片有独立样式标记');
ok(styles.includes('.card.card-hidden'), '隐藏卡片样式存在');

console.log('临期提醒');
ok(state.includes('hidden_names'), '按藏起来的账号过滤临期提醒');
ok(state.includes('"hidden": m["hidden"].as_bool()'), '实例输出带 hidden');

if (failed) {
  console.error(`\n${failed} 项没通过`);
  process.exit(1);
}
console.log('\n全部通过');
