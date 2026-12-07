/* Lightweight gateway request monitor.
   It reads only the in-memory snapshot command and never triggers a usage scan. */
(function () {
  'use strict';
  let panel;
  let rows;
  let status;
  let timer;
  let busy = false;

  function node(tag, cls, text) {
    const n = document.createElement(tag);
    if (cls) n.className = cls;
    if (text !== undefined) n.textContent = text;
    return n;
  }

  function visible() {
    const view = document.getElementById('view-usage');
    return !!view && !view.hidden && !!window.__TAURI__?.core?.invoke;
  }

  function paint(data) {
    if (!rows) return;
    rows.replaceChildren();
    const all = [...(data.active || []), ...(data.recent || [])].slice(0, 20);
    const s = data.summary || {};
    const bits = [
      `当前 ${(data.active || []).length} 个请求`,
      `最近 ${(data.recent || []).length} 条`,
    ];
    if (s.success_rate != null) bits.push(`成功率 ${Number(s.success_rate).toFixed(0)}%`);
    if (s.average_duration_ms != null) bits.push(`平均 ${(Number(s.average_duration_ms) / 1000).toFixed(2)} 秒`);
    if (s.p95_duration_ms != null) bits.push(`P95 ${(Number(s.p95_duration_ms) / 1000).toFixed(2)} 秒`);
    if (s.average_output_tokens_per_second != null) bits.push(`${Number(s.average_output_tokens_per_second).toFixed(1)} tok/s`);
    if (s.failed) bits.push(`失败 ${s.failed}`);
    if (s.interrupted) bits.push(`中断 ${s.interrupted}`);
    if (data.omitted) bits.push(`丢弃 ${data.omitted}`);
    status.textContent = data.available ? bits.join(' · ') : (data.reason || '请求监测暂不可用');
    if (!all.length) {
      rows.appendChild(node('div', 'gm-empty', '还没有经过网关的请求。'));
      return;
    }
    for (const r of all) {
      const line = node('div', 'gm-row');
      line.appendChild(node('b', '', (r.provider ? `${r.provider}/` : '') + (r.model || '未记录模型')));
      line.appendChild(node('span', '', r.outcome || '进行中'));
      if (r.status_code != null) line.appendChild(node('span', '', `HTTP ${r.status_code}`));
      if (r.first_content_ms != null) line.appendChild(node('span', '', `${(r.first_content_ms / 1000).toFixed(2)} 秒首字`));
      if (r.duration_ms != null) line.appendChild(node('span', '', `${(r.duration_ms / 1000).toFixed(2)} 秒`));
      if (r.output_tokens != null) line.appendChild(node('span', '', `${r.output_tokens} tokens`));
      if (r.output_tokens_per_second != null) line.appendChild(node('span', '', `${Number(r.output_tokens_per_second).toFixed(1)} tok/s`));
      if (r.end_to_end_tokens_per_second != null) line.appendChild(node('span', '', `端到端 ${Number(r.end_to_end_tokens_per_second).toFixed(1)} tok/s`));
      rows.appendChild(line);
    }
  }

  async function refresh() {
    if (busy || !visible()) return;
    busy = true;
    try {
      paint(await window.__TAURI__.core.invoke('usage_request_monitor'));
    } catch (e) {
      if (status) status.textContent = `请求监测读取失败：${e?.message || e}`;
    } finally {
      busy = false;
    }
  }

  function mount() {
    if (panel || !document.getElementById('usage-dashboard')) return;
    panel = node('details', 'panel gm');
    panel.open = true;
    const head = node('summary', '', '网关请求计速');
    status = node('div', 'gm-status', '等待请求…');
    rows = node('div', 'gm-list');
    const clear = node('button', 'btn sm', '清空记录');
    clear.type = 'button';
    clear.setAttribute('aria-label', '清空已结束的网关请求记录');
    clear.setAttribute('aria-busy', 'false');
    clear.addEventListener('click', async () => {
      if (clear.disabled) return;
      clear.disabled = true;
      clear.setAttribute('aria-busy', 'true');
      try {
        await window.__TAURI__.core.invoke('usage_request_monitor_clear');
        await refresh();
      } catch (e) {
        if (status) status.textContent = `清空失败：${e?.message || e}`;
      } finally {
        clear.disabled = false;
        clear.setAttribute('aria-busy', 'false');
      }
    });
    panel.append(head, status, clear, rows);
    document.getElementById('usage-dashboard').appendChild(panel);
    refresh();
    timer = setInterval(refresh, 2000);
    window.addEventListener('pagehide', () => clearInterval(timer), { once: true });
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', () => setTimeout(mount, 0), { once: true });
  } else {
    setTimeout(mount, 0);
  }
})();
