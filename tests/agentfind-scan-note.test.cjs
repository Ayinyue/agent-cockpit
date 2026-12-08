/* AgentFind 页面：最近一轮扫描明细的常驻提示（2026-12-08）。
   数据来自 /api/meta 的 scan 字段（scan-status.json 透传）；没有明细时不得渲染多余文案。
   只做纯函数级检查：从真实页面源码提取 scanNote，不启动服务、不连浏览器。 */
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const source = fs.readFileSync(path.join(__dirname, '../src-tauri/scripts/agentfind-page.html'), 'utf8');

function section(from, to) {
  const start = source.indexOf(from);
  assert.notEqual(start, -1, `真实源码标记缺失：${from}`);
  const end = source.indexOf(to, start);
  assert.ok(end > start, `真实源码结束标记缺失：${to}`);
  return source.slice(start, end);
}

test('meta 的 scan 明细透到页面：超时/续建常驻显示，空明细不渲染', () => {
  const fn = section('function scanNote(s)', 'function tgl(el)');
  const sandbox = {};
  vm.runInContext(`${fn}\nglobalThis.scanNote = scanNote;`, vm.createContext(sandbox));
  const note = sandbox.scanNote;

  assert.equal(note(null), '');
  assert.equal(note(undefined), '');
  assert.equal(note({}), '');
  assert.equal(note({ timed_out: 0, partial: 0 }), '');

  const timed = note({ timed_out: 3, partial: 0 });
  assert.match(timed, /超时跳过 3 个文件/);
  assert.match(timed, /下次扫描重试/);   // 悬停说明：超时会重试，不是永久丢弃
  assert.match(timed, /^ · /, '接在「本机已收录…」摘要后面，以分隔符开头');

  const partial = note({ timed_out: 0, partial: 2 });
  assert.match(partial, /续建 2 个文件/);
  assert.doesNotMatch(partial, /超时跳过/);

  const both = note({ timed_out: 1, partial: 4 });
  assert.match(both, /超时跳过 1 个文件/);
  assert.match(both, /续建 4 个文件/);
});

test('摘要行确实消费 scanNote(m.scan)（防止接线被删）', () => {
  assert.match(source, /\+\s?scanNote\(m\.scan\)/, '本机已收录摘要必须接上 scan 明细');
  assert.match(source, /按体积放宽|超时跳过/, '行为契约的注释侧提醒');
});