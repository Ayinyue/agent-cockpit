'use strict';
/* 订阅套餐卡片的纯逻辑：金额/到期/进度/状态/资源包清洗。对应 ui/plans.js。 */
const assert = require('node:assert/strict');
const test = require('node:test');
const plans = require('../ui/plans.js');

test('token amounts switch to 万 only above ten thousand and keep exact credits', () => {
  assert.equal(plans.amount(8267300, 'tokens'), '826.73 万');
  assert.equal(plans.amount(10000, 'tokens'), '1 万');
  assert.equal(plans.amount(9999, 'tokens'), '9,999');
  assert.equal(plans.amount(14000, 'credits'), '14,000');
  assert.equal(plans.amount(null, 'tokens'), '—');
  assert.equal(plans.amount('120.5', 'credits'), '120.5');
});

test('date-only expiry means end of day, not midnight', () => {
  const endOfDay = plans.expiryTime('2026-12-20');
  const withTime = plans.expiryTime('2026-12-20 10:30');
  const at = new Date(endOfDay);
  assert.deepEqual([at.getFullYear(), at.getMonth() + 1, at.getDate(), at.getHours(), at.getMinutes()], [2026, 12, 20, 23, 59]);
  const exact = new Date(withTime);
  assert.deepEqual([exact.getHours(), exact.getMinutes()], [10, 30]);
  assert.ok(Number.isNaN(plans.expiryTime('未给出')));
  assert.ok(Number.isNaN(plans.expiryTime('')));
});

test('countdown prefers hours under a day and reports expiry in the past', () => {
  const now = new Date(2026, 11, 17, 10, 0, 0).getTime();
  assert.equal(plans.leftText('2026-12-20 12:00', now), '剩 3 天 2 小时');
  assert.equal(plans.leftText('2026-12-17 12:00', now), '剩 2 小时');
  assert.equal(plans.leftText('2026-12-17 10:30', now), '剩不到 1 小时');
  assert.equal(plans.leftText('2026-12-16 12:00', now), '已到期');
  assert.equal(plans.leftText('未给出', now), '');
});

test('progress clamps and only exists when the backend gave a real percentage', () => {
  assert.equal(plans.pctLeft({ pct_used: 17.33 }), 82.67);
  assert.equal(plans.pctLeft({ pct_used: null }), null);
  assert.equal(plans.pctLeft({ pct_used: 120 }), 0);
  assert.equal(plans.pctLeft({ pct_used: -10 }), 100);
  assert.equal(plans.pctClass(10), 'low');
  assert.equal(plans.pctClass(30), 'warn');
  assert.equal(plans.pctClass(50), 'ok');
  assert.equal(plans.pctClass(null), '');
});

test('status precedence keeps failures above stale and manual states', () => {
  assert.deepEqual(plans.statusOf({ source: { kind: 'web', last_error: 'HTTP 401' } }),
    { cls: 'danger', label: '同步失败', title: 'HTTP 401' });
  assert.equal(plans.statusOf({ source: { kind: 'web' }, stale: true }).label, '待同步');
  assert.equal(plans.statusOf({ source: { kind: 'web' } }).label, '自动同步');
  assert.equal(plans.statusOf({ source: { kind: 'manual' } }).label, '手工登记');
  assert.equal(plans.tierLabel('pro'), '专业版');
  assert.equal(plans.tierLabel('U-FREE'), '免费版');
});

test('pack editor drops blank rows, keeps ids and rejects non-numeric amounts', () => {
  const ok = plans.cleanPacks([
    { resource_id: 'keep', label: '主包', total: '1,000', used: '', left: '800', expires_on: '2026-12-20' },
    { label: '', total: '', used: '', left: '', expires_on: '' },
  ]);
  assert.equal(ok.error, undefined);
  assert.equal(ok.packs.length, 1);
  assert.deepEqual(ok.packs[0], { resource_id: 'keep', label: '主包', total: 1000, used: null, left: 800, expires_on: '2026-12-20' });
  const bad = plans.cleanPacks([{ label: 'x', total: 'abc' }]);
  assert.match(bad.error, /数字/);
});

test('map JSON only accepts an object and blank means empty map', () => {
  assert.deepEqual(plans.parseMap(''), { map: {} });
  assert.deepEqual(plans.parseMap('{"list":"result"}'), { map: { list: 'result' } });
  assert.match(plans.parseMap('[1,2]').error, /对象/);
  assert.match(plans.parseMap('{bad').error, /JSON/);
});
