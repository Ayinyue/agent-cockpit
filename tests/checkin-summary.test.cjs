const fs = require('fs');
const vm = require('vm');
const assert = require('assert');

const ctx = {};
vm.createContext(ctx);
vm.runInContext(fs.readFileSync('ui/checkin-summary.js', 'utf8'), ctx);
const summary = ctx.checkinSummary;

const tenOfEleven = summary([
  ...Array.from({ length: 10 }, () => ({ signed_today: true })),
  { signed_today: false },
], false);
assert.strictEqual(tenOfEleven.unsigned, 1);
assert.strictEqual(tenOfEleven.allSigned, false);
assert.strictEqual(tenOfEleven.description, '还有 1 家今天未领');

const allSigned = summary(Array.from({ length: 11 }, () => ({ signed_today: true })), false);
assert.strictEqual(allSigned.allSigned, true);
assert.strictEqual(allSigned.description, '都领完了');

assert.strictEqual(summary([], true).description, '正在读状态');
assert.strictEqual(summary([], false).description, '还没有签到项');
console.log('checkin-summary: ok');
