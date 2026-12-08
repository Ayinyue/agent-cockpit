'use strict';
/* 全部套餐概览的纯逻辑：按产品分组、组内/组间按最近到期排序、临期与过期计数。 */
const assert = require('node:assert/strict');
const test = require('node:test');
const plans = require('../ui/plans.js');

const P = (over) => ({
  id: 'p', product: '', account: '', name: '', unit: 'tokens',
  expires_on: '', days_left: null, source: { kind: 'manual' }, ...over,
});

test('groups by product and keeps unknown products under 其他套餐', () => {
  const groups = plans.overviewGroups([
    P({ id: 'a', product: 'LongCat 龙猫', days_left: 12 }),
    P({ id: 'b', product: 'LongCat 龙猫', days_left: 3 }),
    P({ id: 'c', product: '', days_left: 40 }),
    P({ id: 'd', product: '  ', days_left: 9 }),
  ]);
  assert.deepEqual(groups.map((g) => g.product), ['LongCat 龙猫', '其他套餐']);
  assert.equal(groups[0].plans.length, 2);
  assert.equal(groups[1].plans.length, 2);
});

test('sorts within a group and across groups by nearest expiry', () => {
  const groups = plans.overviewGroups([
    P({ id: 'a', product: 'A', days_left: 30 }),
    P({ id: 'b', product: 'A', days_left: 2 }),
    P({ id: 'c', product: 'B', days_left: 5 }),
    P({ id: 'd', product: 'C', days_left: null }),
  ]);
  assert.deepEqual(groups.map((g) => g.product), ['A', 'B', 'C']);
  assert.deepEqual(groups[0].plans.map((p) => p.id), ['b', 'a']);
  assert.equal(groups[2].nearest, null, '没有到期日的组排最后，且没有最近到期');
});

test('counts soon and expired per group without mixing groups', () => {
  const groups = plans.overviewGroups([
    P({ id: 'a', product: 'A', days_left: 6 }),
    P({ id: 'b', product: 'A', days_left: 4 }),
    P({ id: 'c', product: 'B', days_left: -1 }),
    P({ id: 'd', product: 'B', days_left: -3 }),
  ]);
  const byName = Object.fromEntries(groups.map((g) => [g.product, g]));
  assert.equal(byName.A.soon, 2);
  assert.equal(byName.A.expired, 0);
  assert.equal(byName.B.expired, 2, '过期不计入临期');
  assert.equal(byName.A.nearest.id, 'b');
});

test('empty input gives no groups and does not throw', () => {
  assert.deepEqual(plans.overviewGroups([]), []);
  assert.deepEqual(plans.overviewGroups(null), []);
});
