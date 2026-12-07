/* Subscription plans: the backend owns storage/fetch; this is the small settings view. */
function relativePlanTime(ts) {
  const seconds = Math.max(0, Date.now() / 1000 - Number(ts));
  if (seconds < 60) return '刚刚';
  if (seconds < 3600) return `${Math.floor(seconds / 60)} 分钟前`;
  if (seconds < 86400) return `${Math.floor(seconds / 3600)} 小时前`;
  return `${Math.floor(seconds / 86400)} 天前`;
}

async function renderPlansSettings(body, panel, row, btn) {
  const list = el('div', { class: 'plans-list' });
  const hint = el('p', { class: 'settings-copy' }, '联网套餐按填写接口读取；手工套餐只做本机记录。');
  let refreshAllBtn;
  let hasWebPlans = false;
  const actions = el('div', { class: 'settings-actions' },
    btn('＋ 手工登记', 'primary sm', async () => {
      const product = await askText('产品名称（例如：阿里云百炼）', '', { title: '登记套餐' });
      if (product === null) return;
      if (!String(product).trim()) { toast('请填写产品名称', false); return; }
      const name = await askText('套餐名称', '', { title: '登记套餐' });
      if (name === null) return;
      try {
        const r = await invoke('plans_save', { item: { product, name, unit: 'tokens', packs: [], source: { kind: 'manual' } } });
        toast(r.msg || (r.ok ? '已登记' : '登记失败'), r.ok);
        if (r.ok) await load();
      } catch (e) { toast(`登记失败：${e}`, false); }
    }),
    refreshAllBtn = btn('刷新全部联网套餐', 'sm', refreshAll));
  refreshAllBtn.setAttribute('aria-busy', 'false');
  refreshAllBtn.disabled = true; // enabled after the first successful load
  body.append(panel('订阅套餐', hint, actions));
  body.append(list);

  function money(v, unit) {
    if (v === null || v === undefined) return '—';
    const n = Number(v);
    return `${Number.isFinite(n) ? n.toLocaleString(undefined, { maximumFractionDigits: 4 }) : v} ${unit || ''}`.trim();
  }

  function card(p) {
    const label = [p.product, p.name, p.account].filter(Boolean).join(' · ') || '套餐';
    const title = el('div', {}, el('b', {}, p.product || '套餐'), p.name ? ` · ${p.name}` : '',
      p.account ? ` · ${p.account}` : '',
      ` [${p.source && p.source.kind === 'web' ? '联网' : '手工'}]`);
    const meta = el('div', { class: 'settings-copy' },
      `剩余 ${money(p.left, p.unit)}` +
      (p.total != null ? ` / ${money(p.total, p.unit)}` : '') +
      (p.pct_used != null ? ` · 已用 ${Number(p.pct_used).toFixed(0)}%` : '') +
      ` · ${p.live_count || 0} 笔有效` +
      (p.expired_count ? ` / ${p.expired_count} 笔过期` : '') +
      (p.voided != null ? ` · 已作废 ${money(p.voided, p.unit)}` : '') +
      (p.expires_on ? ` · 最近到期 ${p.expires_on}` : '') +
      (p.days_left != null ? ` (${p.days_left < 0 ? '已过期' : `还有 ${p.days_left} 天`})` : '') +
      (p.stale ? ' · 数据已过期' : '') +
      (p.source && p.source.last_error ? ` · ${p.source.last_error}` : '') +
      (p.source && p.source.last_ok
        ? (Date.now() / 1000 - p.source.last_ok > 8 * 3600
          ? ` · 已过期（上次读取 ${relativePlanTime(p.source.last_ok)}）`
          : ` · 上次读取 ${relativePlanTime(p.source.last_ok)}`)
        : ''));
    const tools = el('div', { class: 'settings-actions' });
    if (p.source && p.source.kind === 'web') {
      const refresh = btn('刷新', 'sm', async () => {
        // Keep assistive tech in sync with the visible "读取中…" state.
        if (refresh.disabled) return;
        refresh.disabled = true;
        refresh.setAttribute('aria-busy', 'true');
        refresh.textContent = '读取中…';
        try {
          const r = await invoke('plans_fetch', { id: p.id });
          toast(r.msg || (r.ok ? '已刷新' : '刷新失败'), r.ok);
          await load();
        } catch (e) { toast(`刷新失败：${e}`, false); }
        finally {
          refresh.disabled = false;
          refresh.setAttribute('aria-busy', 'false');
          refresh.textContent = '刷新';
        }
      });
      refresh.setAttribute('aria-busy', 'false');
      refresh.setAttribute('aria-label', `刷新 ${label}`);
      tools.append(refresh);
    }
    const edit = btn('编辑', 'sm', async () => {
      const product = await askText('产品名称', p.product || '', { title: '编辑套餐' });
      if (product === null) return;
      if (!String(product).trim()) { toast('产品名称不能为空', false); return; }
      const name = await askText('套餐名称', p.name || '', { title: '编辑套餐' });
      if (name === null) return;
      const note = await askText('备注', p.note || '', { title: '编辑套餐' });
      if (note === null) return;
      let url = p.source && p.source.url;
      if (p.source && p.source.kind === 'web') {
        url = await askText('接口地址', url || '', { title: '编辑套餐' });
        if (url === null) return;
      }
      try {
        const item = { ...p, product, name, note, base_updated: p.updated };
        if (p.source && p.source.kind === 'web') item.source = { ...p.source, url };
        const r = await invoke('plans_save', { item });
        toast(r.msg || (r.ok ? '已更新' : '更新失败'), r.ok);
        if (r.ok || String(r.msg || '').includes('已更新')) await load();
      } catch (e) { toast(`更新失败：${e}`, false); }
    });
    edit.setAttribute('aria-label', `编辑 ${label}`);
    tools.append(edit);
    const remove = btn('删除', 'sm', async () => {
      if (!await askConfirm(`删除「${label}」？只删这份套餐记录，不影响账号与密钥。`,
        { danger: true, okText: '删除', title: '删除套餐' })) return;
      try {
        const r = await invoke('plans_remove', { id: p.id });
        toast(r.msg || (r.ok ? '已删除' : '删除失败'), r.ok);
        if (r.ok) await load();
      } catch (e) { toast(`删除失败：${e}`, false); }
    });
    remove.setAttribute('aria-label', `删除 ${label}`);
    tools.append(remove);
    return el('div', { class: 'setrow' }, title, meta, tools);
  }

  async function load() {
    try {
      const v = await invoke('plans_view');
      clear(list);
      const plans = (v && v.plans) || [];
      hasWebPlans = plans.some((p) => p.source && p.source.kind === 'web');
      refreshAllBtn.disabled = !hasWebPlans;
      if (!plans.length) {
        list.append(el('p', { class: 'settings-copy' }, '还没有登记套餐。'));
        return;
      }
      plans.sort((a, b) => (a.days_left ?? 1e9) - (b.days_left ?? 1e9));
      for (const p of plans) list.append(card(p));
    } catch (e) {
      clear(list);
      hasWebPlans = false;
      refreshAllBtn.disabled = true;
      list.append(el('p', { class: 'settings-copy' }, `读取套餐失败：${e}`));
      list.append(btn('重试', 'sm', load));
    }
  }

  async function refreshAll() {
    if (refreshAllBtn.disabled) return;
    refreshAllBtn.disabled = true;
    refreshAllBtn.setAttribute('aria-busy', 'true');
    refreshAllBtn.textContent = '读取中…';
    try {
      const r = await invoke('plans_fetch_due', { maxAgeSecs: 0 });
      toast(r.msg || (r.ok ? `已读取 ${r.count || 0} 份` : '刷新失败'), r.ok);
      await load();
    } catch (e) { toast(`刷新失败：${e}`, false); }
    finally {
      refreshAllBtn.disabled = !hasWebPlans;
      refreshAllBtn.setAttribute('aria-busy', 'false');
      refreshAllBtn.textContent = '刷新全部联网套餐';
    }
  }

  await load();
}
