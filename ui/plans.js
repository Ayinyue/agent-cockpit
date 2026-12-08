/* Subscription plans: the backend owns storage/fetch; this module renders the settings experience.
 *
 * 上游式体验的三块都在这里：
 *  - 卡片：大字剩余 + 进度条 + 状态徽标 + 到期倒计时 + 逐包明细（含过期/作废）；
 *  - 编辑：基本信息/同步设置两页的弹窗，预设一键回填，资源包逐笔编辑；
 *  - 自动同步：打开设置页时若联网套餐超过 2 分钟没读，自动补一次（90 秒防重）。
 * 纯函数通过 module.exports / globalThis.PlansPanel 暴露，供 Node 单测。 */
(function (root) {
  'use strict';

  const TIER_LABELS = { FREE: '免费版', 'U-FREE': '免费版', PRO: '专业版', PLUS: '增强版', TEAM: '团队版' };

  function unitText(unit) {
    return unit === 'tokens' ? 'Token' : unit === 'credits' ? '积分' : (unit || '');
  }

  function fmtNum(v) {
    const n = Number(v);
    if (v === null || v === undefined || v === '' || !Number.isFinite(n)) return '—';
    return (Math.round(n * 100) / 100).toLocaleString('en-US', { maximumFractionDigits: 2 });
  }

  /* Token 过万用「万」：8,267,300 读起来不如 826.73 万直观；积分仍按千分位。 */
  function amount(v, unit) {
    const n = Number(v);
    if (v === null || v === undefined || v === '' || !Number.isFinite(n)) return '—';
    if (unit === 'tokens' && Math.abs(n) >= 10000) {
      return `${(n / 10000).toFixed(2).replace(/\.?0+$/, '')} 万`;
    }
    return fmtNum(n);
  }

  /* 到期时间只认这一套：YYYY-MM-DD[ HH:MM]；只有日期的按当天结束算，
     不把它伪造成零点（否则「今天到期」会显示成「已到期」）。 */
  function expiryTime(text) {
    const s = String(text == null ? '' : text).trim();
    if (!s) return NaN;
    const m = s.match(/^(\d{4})-(\d{2})-(\d{2})(?:[T ](\d{2}):(\d{2}))?/);
    if (m) {
      const date = new Date(Number(m[1]), Number(m[2]) - 1, Number(m[3]),
        m[4] ? Number(m[4]) : 23, m[5] ? Number(m[5]) : 59, m[4] ? 0 : 59);
      return date.getTime();
    }
    const parsed = Date.parse(s);
    return Number.isFinite(parsed) ? parsed : NaN;
  }

  function leftText(expires, nowMs) {
    const ms = expiryTime(expires);
    if (!Number.isFinite(ms)) return '';
    const left = ms - (Number.isFinite(nowMs) ? nowMs : Date.now());
    if (left <= 0) return '已到期';
    const mins = Math.floor(left / 60000);
    if (mins < 60) return '剩不到 1 小时';
    const hours = Math.floor(left / 3600000);
    const days = Math.floor(hours / 24);
    return days >= 1 ? `剩 ${days} 天 ${hours % 24} 小时` : `剩 ${hours} 小时`;
  }

  function pctLeft(p) {
    const raw = p && p.pct_used;
    if (raw === null || raw === undefined || raw === '' || typeof raw === 'boolean') return null;
    const used = Number(raw);
    return Number.isFinite(used) ? Math.max(0, Math.min(100, 100 - used)) : null;
  }

  function pctClass(pct) {
    return pct == null ? '' : pct <= 15 ? 'low' : pct <= 35 ? 'warn' : 'ok';
  }

  /* 徽标语义：同步失败 > 待同步 > 自动同步 > 手工登记。 */
  function statusOf(p) {
    const src = (p && p.source) || {};
    if (src.last_error) return { cls: 'danger', label: '同步失败', title: String(src.last_error) };
    if (p && p.stale === true) return { cls: 'warn', label: '待同步', title: '上次读取超过 8 小时或还没成功过' };
    if (src.kind === 'web') return { cls: 'ok', label: '自动同步', title: '按保存的接口定时读取' };
    return { cls: '', label: '手工登记', title: '只做本机记录，不联网' };
  }

  function tierLabel(raw) {
    const key = String(raw == null ? '' : raw).trim().toUpperCase();
    return TIER_LABELS[key] || String(raw || '');
  }

  function parseAmount(text) {
    const s = String(text == null ? '' : text).replace(/,/g, '').trim();
    if (s === '') return null;
    const n = Number(s);
    return Number.isFinite(n) ? n : NaN;
  }

  /* 编辑器读出来的行 → 后端接受的 packs；空行丢弃，非法数字整体报错。 */
  function cleanPacks(rows) {
    const packs = [];
    for (const row of rows || []) {
      const label = String(row.label || '').trim();
      const total = parseAmount(row.total);
      const used = parseAmount(row.used);
      const left = parseAmount(row.left);
      const expires_on = String(row.expires_on || '').trim();
      if (Number.isNaN(total) || Number.isNaN(used) || Number.isNaN(left)) {
        return { error: `资源包「${label || '未命名'}」的数字要填数字（留空表示未知）` };
      }
      if (!label && total == null && used == null && left == null && !expires_on) continue;
      const pack = { label, total, used, left, expires_on };
      if (row.resource_id) pack.resource_id = row.resource_id;
      packs.push(pack);
    }
    return { packs };
  }

  function parseMap(text) {
    const s = String(text == null ? '' : text).trim();
    if (!s) return { map: {} };
    try {
      const v = JSON.parse(s);
      if (!v || typeof v !== 'object' || Array.isArray(v)) return { error: '字段映射要是 JSON 对象' };
      return { map: v };
    } catch {
      return { error: '字段映射不是合法 JSON' };
    }
  }

  /* 分组只做一件事：同一个产品（LongCat / 百炼 / 云知声 …）的账号级订阅并在一个标题下，
     组内按「最近到期」排在前面，组与组之间也按各自最早到期排序。没有产品的归「其他套餐」。 */
  function overviewGroups(plans) {
    // Number(null) 是 0，会把「还没给到期日」误当成今天到期，所以先挡掉空值
    const day = (p) => {
      const v = p && p.days_left;
      if (v === null || v === undefined || v === '') return Infinity;
      const n = Number(v);
      return Number.isFinite(n) ? n : Infinity;
    };
    const groups = new Map();
    for (const p of plans || []) {
      const key = String((p && p.product) || '').trim() || '其他套餐';
      if (!groups.has(key)) groups.set(key, []);
      groups.get(key).push(p);
    }
    const out = [];
    for (const [product, items] of groups) {
      const sorted = items.slice().sort((a, b) => day(a) - day(b));
      out.push({
        product,
        plans: sorted,
        soon: sorted.filter((p) => Number.isFinite(day(p)) && day(p) >= 0 && day(p) <= 7).length,
        expired: sorted.filter((p) => day(p) < 0).length,
        nearest: sorted.find((p) => Number.isFinite(day(p))) || null,
      });
    }
    return out.sort((a, b) => day(a.nearest) - day(b.nearest)
      || a.product.localeCompare(b.product, 'zh-Hans-CN'));
  }

  const api = { unitText, amount, expiryTime, leftText, pctLeft, pctClass, statusOf, tierLabel,
    parseAmount, cleanPacks, parseMap, overviewGroups };
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
  root.PlansPanel = api;
  if (typeof document === 'undefined') return;

  /* ---------------- 弹窗 ---------------- */
  let modal = null;
  let fields = null;
  let editing = null;
  let busy = false;
  let reloadPanel = null;
  let presets = [];
  let tab = 'basic';

  function node(tag, cls, text) {
    const n = document.createElement(tag);
    if (cls) n.className = cls;
    if (text !== undefined) n.textContent = text;
    return n;
  }

  function field(label, control, hint) {
    const wrap = node('label', 'plan-field');
    wrap.append(node('span', '', label), control);
    if (hint) wrap.append(node('small', 'plan-field-hint', hint));
    else wrap.append(node('small', 'plan-field-hint', ''));
    return wrap;
  }

  function input(placeholder, type) {
    const n = document.createElement('input');
    if (type) n.type = type;
    if (placeholder) n.placeholder = placeholder;
    n.autocomplete = 'off';
    n.spellcheck = false;
    return n;
  }

  function textarea(placeholder, minRows) {
    const n = document.createElement('textarea');
    if (placeholder) n.placeholder = placeholder;
    n.rows = minRows || 3;
    n.spellcheck = false;
    return n;
  }

  function packsRow(pk) {
    pk = pk || {};
    const row = node('div', 'pkrow');
    row.dataset.resourceId = pk.resource_id || '';
    const mk = (cls, key, ph, value) => {
      const n = input(ph, 'text');
      n.className = cls;
      n.dataset.k = key;
      n.value = value == null ? '' : String(value);
      return n;
    };
    row.append(
      mk('pk-name', 'label', '名称（如 赠送 500 万）', pk.label),
      mk('num', 'total', '总额', pk.total),
      mk('num', 'used', '已用', pk.used),
      mk('num', 'left', '剩余（留空自动）', pk.left),
      mk('pk-exp', 'expires_on', '2026-12-01 23:59', pk.expires_on));
    const remove = node('button', 'btn sm', '×');
    remove.type = 'button';
    remove.title = '删掉这一笔';
    remove.addEventListener('click', () => row.remove());
    row.append(remove);
    return row;
  }

  function readPacks() {
    return [...fields.packsHost.querySelectorAll('.pkrow')].map((row) => {
      const get = (k) => row.querySelector(`[data-k="${k}"]`)?.value || '';
      return { resource_id: row.dataset.resourceId || '', label: get('label'), total: get('total'),
        used: get('used'), left: get('left'), expires_on: get('expires_on') };
    });
  }

  function setTab(next) {
    tab = next === 'sync' ? 'sync' : 'basic';
    if (fields.tabBasic) fields.tabBasic.setAttribute('aria-selected', String(tab === 'basic'));
    if (fields.tabSync) fields.tabSync.setAttribute('aria-selected', String(tab === 'sync'));
    if (fields.paneBasic) fields.paneBasic.hidden = tab !== 'basic';
    if (fields.paneSync) fields.paneSync.hidden = tab !== 'sync';
  }

  function syncKind() {
    const web = fields.kind.value === 'web';
    for (const control of [fields.url, fields.method, fields.body, fields.headers, fields.map, fields.cookie]) {
      if (control) control.disabled = !web;
    }
    fields.saveFetch.disabled = !web;
  }

  function syncPresetOptions() {
    if (!fields) return;
    const sel = fields.preset;
    const previous = sel.value;
    sel.replaceChildren((() => { const o = node('option', '', '手动填写'); o.value = ''; return o; })());
    for (const pre of presets) {
      if (pre.id === 'manual') continue;
      const opt = node('option', '', pre.product || pre.id);
      opt.value = pre.id;
      sel.append(opt);
    }
    if (previous && [...sel.options].some((o) => o.value === previous)) sel.value = previous;
  }

  function fillPreset(id) {
    const pre = presets.find((p) => p.id === id);
    fields.hint.textContent = pre?.hint || (pre ? '按预设填入接口与字段映射，Cookie 仍需自己填。' : '');
    if (!pre) return;
    if (pre.product) fields.product.value = pre.product;
    if (pre.name) fields.name.value = pre.name;
    if (pre.unit) fields.unit.value = pre.unit;
    const src = pre.source || null;
    fields.kind.value = src && src.kind === 'web' ? 'web' : 'manual';
    fields.url.value = src?.url || '';
    fields.method.value = src?.method === 'post' ? 'post' : 'get';
    fields.body.value = src?.body || '';
    fields.headers.value = typeof src?.headers === 'string' ? src.headers : '';
    fields.map.value = src?.map && Object.keys(src.map).length ? JSON.stringify(src.map, null, 2) : '';
    syncKind();
  }

  function ensureModal() {
    if (modal) return;
    modal = node('div', 'modal');
    modal.id = 'plans-modal';
    modal.hidden = true;
    const dialog = node('div', 'dialog plans-dialog');
    dialog.setAttribute('role', 'dialog');
    dialog.setAttribute('aria-modal', 'true');
    dialog.setAttribute('aria-labelledby', 'plans-modal-title');
    const title = node('h3', '', '登记套餐');
    title.id = 'plans-modal-title';
    const tabs = node('div', 'plans-tabs');
    tabs.setAttribute('role', 'tablist');
    const tabBasic = node('button', 'plans-tab', '基本信息');
    const tabSync = node('button', 'plans-tab', '同步设置');
    for (const [b, key] of [[tabBasic, 'basic'], [tabSync, 'sync']]) {
      b.type = 'button';
      b.setAttribute('role', 'tab');
      b.addEventListener('click', () => setTab(key));
      tabs.append(b);
    }

    const paneBasic = node('div', 'plan-pane');
    const product = input('例如：LongCat 龙猫');
    const account = input('可选：这个额度属于哪个账号');
    const name = input('套餐名称/档位');
    const unit = document.createElement('select');
    for (const [value, text] of [['tokens', 'Token'], ['credits', '积分']]) {
      const opt = node('option', '', text); opt.value = value; unit.append(opt);
    }
    const note = input('备注（可选）');
    paneBasic.append(
      field('产品名称 *', product, '必填；决定临期提醒里的分组'),
      field('账号', account),
      field('套餐名称', name),
      field('单位', unit, '兑换关系以厂商为准，差一个单位提醒就失真'),
      field('备注', note));

    const paneSync = node('div', 'plan-pane');
    const preset = document.createElement('select');
    preset.append((() => { const o = node('option', '', '手动填写'); o.value = ''; return o; })());
    preset.addEventListener('change', () => fillPreset(preset.value));
    const presetRow = field('预设', preset);
    const hint = node('p', 'plan-field-hint', '');
    const kind = document.createElement('select');
    for (const [value, text] of [['manual', '手工登记（不联网）'], ['web', '联网同步']]) {
      const opt = node('option', '', text); opt.value = value; kind.append(opt);
    }
    const url = input('https://…/quota 或 usage 接口');
    const method = document.createElement('select');
    for (const [value, text] of [['get', 'GET'], ['post', 'POST']]) {
      const opt = node('option', '', text); opt.value = value; method.append(opt);
    }
    const body = input('POST 请求体，例如 {}');
    const headers = input('额外请求头，JSON 对象');
    const map = textarea('字段映射 JSON（可选）', 4);
    const cookie = input('只存本机加密保管箱；留空表示不改', 'password');
    const packsHost = node('div', 'plan-packs-editor');
    const addPack = node('button', 'btn sm', '＋ 添加一笔资源包');
    addPack.type = 'button';
    addPack.addEventListener('click', () => packsHost.append(packsRow({})));
    kind.addEventListener('change', syncKind);
    paneSync.append(
      presetRow,
      hint,
      field('类型', kind, '手工登记不联网；联网同步会定时读接口'),
      field('接口地址', url, '必须与 Cookie 属于同一来源'),
      field('方法', method),
      field('请求体', body),
      field('请求头', headers, 'JSON 对象，例如 {"Referer":"https://…"}'),
      field('字段映射', map, '可选：把厂商报文映射成资源包列表'),
      field('Cookie', cookie),
      field('资源包', packsHost, '每一笔各自计算到期并参与临期提醒'),
      addPack);

    const foot = node('footer', 'dialogfoot');
    const spacer = node('span', 'sp');
    const cancel = node('button', 'btn', '取消');
    cancel.type = 'button';
    cancel.addEventListener('click', () => closeModal());
    const save = node('button', 'btn primary', '保存');
    save.type = 'button';
    save.addEventListener('click', () => submit(false));
    const saveFetch = node('button', 'btn primary', '保存并刷新');
    saveFetch.type = 'button';
    saveFetch.addEventListener('click', () => submit(true));
    foot.append(spacer, cancel, save, saveFetch);

    dialog.append(title, tabs, paneBasic, paneSync, foot);
    modal.append(dialog);
    document.body.append(modal);
    modal.addEventListener('click', (event) => { if (event.target === modal) closeModal(); });
    modal.addEventListener('keydown', (event) => { if (event.key === 'Escape') closeModal(); });

    fields = { title, tabBasic, tabSync, paneBasic, paneSync, product, account, name, unit, note,
      preset, presetRow, hint, kind, url, method, body, headers, map, cookie, packsHost, saveFetch };
    syncPresetOptions();
  }

  function openModal(p) {
    ensureModal();
    editing = p || null;
    fields.title.textContent = p ? `编辑套餐 · ${p.product || ''}${p.name ? ` / ${p.name}` : ''}` : '登记套餐';
    fields.product.value = p?.product || '';
    fields.account.value = p?.account || '';
    fields.name.value = p?.name || '';
    fields.unit.value = p?.unit === 'credits' ? 'credits' : 'tokens';
    fields.note.value = p?.note || '';
    const src = p?.source || {};
    fields.kind.value = src.kind === 'web' ? 'web' : 'manual';
    fields.url.value = src.url || '';
    fields.method.value = src.method === 'post' ? 'post' : 'get';
    fields.body.value = src.body || '';
    fields.headers.value = typeof src.headers === 'string' ? src.headers : '';
    fields.map.value = src.map && typeof src.map === 'object' && Object.keys(src.map).length
      ? JSON.stringify(src.map, null, 2) : '';
    fields.cookie.value = '';
    fields.cookie.placeholder = src.has_cookie ? '已保存（留空表示不改）' : '只存本机加密保管箱';
    fields.presetRow.hidden = !!p; // 编辑时不提供预设，避免把已保存的映射冲掉
    fields.preset.value = '';
    fields.hint.textContent = '';
    fields.packsHost.replaceChildren();
    const packs = (p?.packs || []).filter((pk) => !(pk.resource_id === 'uplan-weekly'));
    for (const pk of (packs.length ? packs : [{}])) fields.packsHost.append(packsRow(pk));
    syncKind();
    setTab('basic');
    modal.hidden = false;
    fields.product.focus();
  }

  function closeModal() {
    if (!modal) return;
    modal.hidden = true;
    editing = null;
    busy = false;
  }

  async function submit(fetchAfter) {
    if (busy) return;
    const item = {
      id: editing?.id || '',
      base_updated: editing?.updated ?? null,
      product: fields.product.value.trim(),
      account: fields.account.value.trim(),
      name: fields.name.value.trim(),
      unit: fields.unit.value,
      note: fields.note.value.trim(),
      owner: editing?.owner || { kind: '', id: '' },
      packs: [],
      source: {
        kind: fields.kind.value === 'web' ? 'web' : 'manual',
        url: fields.url.value.trim(),
        method: fields.method.value,
        body: fields.body.value.trim(),
        headers: fields.headers.value.trim(),
        cookie_file: editing?.source?.cookie_file || '',
        map: {},
        period_end: editing?.source?.period_end || '',
      },
    };
    if (!item.product) { toast('请填写产品名称', false); return; }
    const parsedMap = parseMap(fields.map.value);
    if (parsedMap.error) { toast(parsedMap.error, false); return; }
    item.source.map = parsedMap.map;
    const packs = cleanPacks(readPacks());
    if (packs.error) { toast(packs.error, false); return; }
    item.packs = packs.packs;
    if (item.source.kind === 'web' && !item.source.url) { toast('联网套餐需要填写接口地址', false); return; }
    const cookie = fields.cookie.value.trim();
    if (cookie) item.cookie = cookie;
    busy = true;
    try {
      const r = await invoke('plans_save', { item });
      toast(r.msg || (r.ok ? '已保存' : '保存失败'), r.ok);
      if (!r.ok) return;
      closeModal();
      await (reloadPanel ? reloadPanel() : Promise.resolve());
      if (fetchAfter && r.id) {
        const f = await invoke('plans_fetch', { id: r.id });
        toast(f.msg || (f.ok ? '已刷新' : '刷新失败'), !!f.ok);
        await (reloadPanel ? reloadPanel() : Promise.resolve());
      }
    } catch (e) {
      toast(`保存失败：${e}`, false);
    } finally {
      busy = false;
    }
  }

  /* ---------------- 面板 ---------------- */
  let autoLast = 0;

  function relative(ts) {
    const seconds = Math.max(0, Date.now() / 1000 - Number(ts || 0));
    if (seconds < 60) return '刚刚';
    if (seconds < 3600) return `${Math.floor(seconds / 60)} 分钟前`;
    if (seconds < 86400) return `${Math.floor(seconds / 3600)} 小时前`;
    return `${Math.floor(seconds / 86400)} 天前`;
  }

  function bigNumber(p, unit, weekly) {
    const pct = pctLeft(p);
    const wrap = node('div', 'plan-big');
    const main = node('div', 'plan-big-main');
    main.append(node('span', 'plan-kv', weekly ? '本周剩余' : '当前剩余'),
      node('strong', 'plan-left', amount(p.left, unit)),
      node('span', 'plan-unit', unitText(unit)));
    if (p.total != null) main.append(node('span', 'plan-kv', `/ 共 ${amount(p.total, unit)}`));
    wrap.append(main);
    if (pct != null) wrap.append(node('span', `plan-pct ${pctClass(pct)}`.trim(), `剩余 ${pctText(pct)}`));
    return wrap;
  }

  function pctText(pct) {
    if (pct >= 100) return '100%';
    if (pct <= 0) return '0%';
    return `${Math.min(99.99, Math.max(0.01, pct)).toFixed(2).replace(/\.00$/, '')}%`;
  }

  function progressBar(p, unit, weekly) {
    const pct = pctLeft(p);
    if (pct == null || weekly) return null;
    const bar = node('div', `plan-bar ${pctClass(pct)}`.trim());
    bar.setAttribute('role', 'meter');
    bar.setAttribute('aria-label', '剩余额度比例');
    bar.setAttribute('aria-valuemin', '0');
    bar.setAttribute('aria-valuemax', '100');
    bar.setAttribute('aria-valuenow', String(pct));
    bar.title = `剩余 ${pctText(pct)} · 已用 ${amount(p.used, unit)} / 共 ${amount(p.total, unit)}`;
    const fill = node('i');
    fill.style.width = `${pct}%`;
    bar.append(fill);
    return bar;
  }

  function packsDetails(p, unit) {
    const packs = (p.packs || []).filter((pk) => pk.resource_id !== 'uplan-weekly');
    if (!packs.length) return null;
    const live = packs.filter((pk) => !pk.expired).length;
    const expired = packs.length - live;
    const details = node('details', 'plan-packs');
    details.append(node('summary', '', `资源包 ${packs.length} 笔（有效 ${live}${expired ? ` · 过期 ${expired}` : ''}）`));
    const table = node('table', 'plan-packs-table');
    const head = node('tr');
    for (const t of ['名称', '剩余 / 总额', '到期']) head.append(node('th', '', t));
    table.append(head);
    const order = [...packs].sort((a, b) => (a.expired === b.expired ? 0 : a.expired ? 1 : -1));
    for (const pk of order) {
      const tr = node('tr', pk.expired ? 'expired' : '');
      tr.append(node('td', '', pk.label || '未命名资源包'));
      tr.append(node('td', '', `${amount(pk.left, pk.unit || unit)}${pk.total != null ? ` / ${amount(pk.total, pk.unit || unit)}` : ''}`));
      tr.append(node('td', '', pk.expires_on ? `${pk.expires_on}${pk.days_left != null ? `（${pk.days_left < 0 ? '已过期' : `还有 ${pk.days_left} 天`}）` : ''}` : '—'));
      table.append(tr);
    }
    details.append(table);
    return details;
  }

  function giftsLine(p) {
    const gifts = p?.uplan?.gifts;
    if (!Array.isArray(gifts) || !gifts.length) return null;
    const row = node('div', 'plan-gifts');
    for (const gift of gifts.slice(0, 8)) {
      row.append(node('span', 'plan-gift', `${gift.model}：${gift.display_left || amount(gift.left, gift.unit)}${gift.total != null ? ` / ${amount(gift.total, gift.unit)}` : ''} ${gift.unit || ''}`));
    }
    return row;
  }

  function card(p) {
    const unit = p.unit || 'tokens';
    const weekly = !!p.uplan;
    const label = [p.product, p.name, p.account].filter(Boolean).join(' · ') || '套餐';
    const weekPack = weekly ? (p.packs || []).find((pk) => pk.resource_id === 'uplan-weekly') : null;
    const expiry = p.expires_on || weekPack?.expires_on || '';
    const section = node('section', 'plan-card');

    const head = node('div', 'plan-card-head');
    const titleBox = node('div', 'plan-title');
    titleBox.append(node('b', '', p.product || '套餐'));
    if (p.name) titleBox.append(node('span', 'plan-kv', ` · ${p.name}`));
    if (p.account) titleBox.append(node('span', 'plan-badge', p.account));
    const tier = tierLabel(p?.uplan?.tier);
    if (tier) titleBox.append(node('span', 'plan-badge', tier));
    const st = statusOf(p);
    const badge = node('span', `plan-badge ${st.cls}`.trim(), st.label);
    badge.title = st.title;
    titleBox.append(badge);
    const actions = node('div', 'settings-actions');
    if (p.source?.kind === 'web') {
      const refresh = node('button', 'btn sm', '刷新额度');
      refresh.type = 'button';
      refresh.title = '立即按已保存的接口与 Cookie 同步一次';
      refresh.setAttribute('aria-label', `刷新 ${label} 的额度`);
      refresh.addEventListener('click', async () => {
        if (refresh.disabled) return;
        refresh.disabled = true;
        refresh.setAttribute('aria-busy', 'true');
        refresh.textContent = '读取中…';
        try {
          const r = await invoke('plans_fetch', { id: p.id });
          toast(r.msg || (r.ok ? '已刷新' : '刷新失败'), r.ok);
          await reloadPanel?.();
        } catch (e) { toast(`刷新失败：${e}`, false); }
        finally {
          refresh.disabled = false;
          refresh.setAttribute('aria-busy', 'false');
          refresh.textContent = '刷新额度';
        }
      });
      actions.append(refresh);
    }
    const edit = node('button', 'btn sm', '编辑');
    edit.type = 'button';
    edit.setAttribute('aria-label', `编辑 ${label}`);
    edit.addEventListener('click', () => openModal(p));
    const remove = node('button', 'btn sm danger', '删除');
    remove.type = 'button';
    remove.setAttribute('aria-label', `删除 ${label}`);
    remove.addEventListener('click', async () => {
      if (!await askConfirm(`删除「${p.product || '套餐'}」后，这份额度不再参与临期提醒。\n账号与密钥都不受影响。`,
        { danger: true, okText: '删除', title: '删除套餐' })) return;
      try {
        const r = await invoke('plans_remove', { id: p.id });
        toast(r.msg || (r.ok ? '已删除' : '删除失败'), r.ok);
        await reloadPanel?.();
      } catch (e) { toast(`删除失败：${e}`, false); }
    });
    actions.append(edit, remove);
    head.append(titleBox, actions);
    section.append(head);

    section.append(bigNumber(p, unit, weekly));
    const bar = progressBar(p, unit, weekly);
    if (bar) section.append(bar);

    const meta = node('div', 'plan-meta');
    if (expiry) {
      meta.append(node('span', '', `有效期至 ${dtxt(expiry)}`));
      const cd = leftText(expiry);
      if (cd) meta.append(node('span', cd === '已到期' ? 'bad' : '', cd));
    } else if (p.days_left != null) {
      meta.append(node('span', p.days_left < 0 ? 'bad' : '', p.days_left < 0 ? '已过期' : `还有 ${p.days_left} 天`));
    }
    if (p.voided) meta.append(node('span', 'bad', `已作废 ${amount(p.voided, unit)}`));
    if (p.source?.kind === 'web') {
      if (p.source.last_ok) {
        const old = Date.now() / 1000 - Number(p.source.last_ok) > 8 * 3600;
        meta.append(node('span', old ? 'bad' : '', old ? `上次同步 ${relative(p.source.last_ok)}（过旧）` : `上次同步 ${relative(p.source.last_ok)}`));
      } else {
        meta.append(node('span', 'bad', '还没成功同步过'));
      }
      if (p.source.last_error) meta.append(node('span', 'bad', String(p.source.last_error)));
    }
    if (meta.childNodes.length) section.append(meta);

    const packs = packsDetails(p, unit);
    if (packs) section.append(packs);
    const gifts = giftsLine(p);
    if (gifts) section.append(gifts);
    return section;
  }

  async function renderPlansSettings(body, panel, row, btn) {
    const hint = node('p', 'settings-copy', '联网套餐按填写接口定时读取；手工套餐只做本机记录。打开这一页时，超过 2 分钟没同步的联网套餐会自动补一次。');
    const actions = node('div', 'settings-actions');
    const addBtn = node('button', 'btn primary sm', '＋ 登记套餐');
    addBtn.type = 'button';
    addBtn.addEventListener('click', () => openModal(null));
    const refreshAll = node('button', 'btn sm', '刷新全部联网套餐');
    refreshAll.type = 'button';
    refreshAll.disabled = true;
    const summary = node('div', 'plans-summary');
    const syncState = node('span', 'plan-sync-state', '');
    actions.append(addBtn, refreshAll);
    body.append(panel('订阅套餐', hint, actions, summary, syncState));
    const list = node('div', 'plans-list');
    body.append(list);

    let current = [];
    let webCount = 0;

    async function load() {
      try {
        const v = await invoke('plans_view');
        current = (v && v.plans) || [];
        presets = (v && v.presets) || [];
        webCount = current.filter((p) => p.source?.kind === 'web').length;
        refreshAll.disabled = !webCount;
        fillPresetOptions();
        draw();
      } catch (e) {
        list.replaceChildren(node('p', 'settings-copy', `读取套餐失败：${e}`));
        const retry = node('button', 'btn sm', '重试');
        retry.type = 'button';
        retry.addEventListener('click', () => load());
        list.append(retry);
        refreshAll.disabled = true;
      }
    }

    function fillPresetOptions() {
      syncPresetOptions();
    }

    function draw() {
      list.replaceChildren();
      const soon = current.filter((p) => Number.isFinite(Number(p.days_left)) && Number(p.days_left) <= 7 && Number(p.days_left) >= 0).length;
      const expired = current.filter((p) => Number.isFinite(Number(p.days_left)) && Number(p.days_left) < 0).length;
      const mins = (typeof S !== 'undefined' && S?.data?.settings?.quota?.auto_fetch_min) || 30;
      summary.replaceChildren(...[
        node('span', '', `${current.length} 份套餐`),
        node('span', '', `联网 ${webCount} 份`),
        webCount ? node('span', '', `后台每 ${mins} 分钟检查一次`) : null,
        soon ? node('span', 'bad', `临期 ${soon} 份（≤7 天）`) : null,
        expired ? node('span', 'bad', `已过期 ${expired} 份`) : null,
      ].filter(Boolean));
      if (!current.length) {
        list.append(node('p', 'settings-copy', '还没有登记任何套餐。支持阿里云百炼 Token Plan、LongCat 龙猫、云知声 U Plan 等账号级订阅额度，自动同步并参与临期提醒。'));
        return;
      }
      const order = [...current].sort((a, b) => {
        const da = Number.isFinite(Number(a.days_left)) ? Number(a.days_left) : 1e9;
        const db = Number.isFinite(Number(b.days_left)) ? Number(b.days_left) : 1e9;
        return da - db;
      });
      for (const p of order) list.append(card(p));
    }

    async function autoSync() {
      const now = Date.now();
      const due = current.filter((p) => p.source?.kind === 'web'
        && now - Number(p.source?.last_ok || 0) * 1000 > 120000);
      if (!due.length || now - autoLast < 90000) return;
      autoLast = now;
      syncState.textContent = `自动同步中（${due.length}）…`;
      try {
        await invoke('plans_fetch_due', { maxAgeSecs: 120 });
      } catch { /* 自动同步失败不打扰；卡片会显示上次错误 */ }
      finally {
        syncState.textContent = '';
        await load();
      }
    }

    refreshAll.addEventListener('click', async () => {
      if (refreshAll.disabled) return;
      refreshAll.disabled = true;
      refreshAll.setAttribute('aria-busy', 'true');
      refreshAll.textContent = '读取中…';
      try {
        const r = await invoke('plans_fetch_due', { maxAgeSecs: 0 });
        toast(r.msg || (r.ok ? `已读取 ${r.count || 0} 份` : '刷新失败'), r.ok);
        await load();
      } catch (e) { toast(`刷新失败：${e}`, false); }
      finally {
        refreshAll.disabled = !webCount;
        refreshAll.setAttribute('aria-busy', 'false');
        refreshAll.textContent = '刷新全部联网套餐';
      }
    });

    reloadPanel = load;
    await load();
    autoSync();
  }

  /* ---------------- 全部套餐概览（独立页） ----------------
     上游左侧那一页的对齐版：按产品分组、组内按最近到期排序，不点进设置也能看完
     所有账号级订阅还剩多少、什么时候到期。卡片与设置页完全同一份渲染，所以编辑、
     单份刷新、删除都一样可用。 */
  function renderPlansOverview(host, opts = {}) {
    if (!host || host.dataset.ready === '1') return;
    host.dataset.ready = '1';
    host.replaceChildren();
    const actions = node('div', 'plans-overview-actions');
    const refresh = node('button', 'btn sm', '刷新全部联网套餐');
    refresh.type = 'button';
    const add = node('button', 'btn sm primary', '＋ 登记套餐');
    add.type = 'button';
    add.addEventListener('click', () => {
      if (typeof opts.onAdd === 'function') opts.onAdd();
    });
    const syncState = node('span', 'plan-sync-state', '');
    actions.append(refresh, add, syncState);
    const summary = node('div', 'plans-summary');
    const list = node('div', 'plans-overview-list');
    host.append(actions, summary, list);

    let current = [];
    let webCount = 0;

    async function load() {
      try {
        const v = await invoke('plans_view');
        current = (v && v.plans) || [];
        presets = (v && v.presets) || [];
        webCount = current.filter((p) => p.source?.kind === 'web').length;
        refresh.disabled = !webCount;
        draw();
      } catch (e) {
        summary.replaceChildren();
        list.replaceChildren(node('p', 'settings-copy', `读取套餐失败：${e}`));
      }
    }

    function draw() {
      summary.replaceChildren();
      list.replaceChildren();
      const soon = current.filter((p) => Number.isFinite(Number(p.days_left)) && Number(p.days_left) <= 7 && Number(p.days_left) >= 0).length;
      const expired = current.filter((p) => Number.isFinite(Number(p.days_left)) && Number(p.days_left) < 0).length;
      const groups = overviewGroups(current);
      summary.append(...[
        node('span', '', `${current.length} 份套餐`),
        node('span', '', `${groups.length} 个产品`),
        node('span', '', `联网 ${webCount} 份`),
        soon ? node('span', 'bad', `临期 ${soon} 份（≤7 天）`) : null,
        expired ? node('span', 'bad', `已过期 ${expired} 份`) : null,
      ].filter(Boolean));
      if (typeof opts.onCount === 'function') {
        opts.onCount(current.length ? `${current.length} 份 · ${groups.length} 个产品`
          + (soon ? ` · 临期 ${soon}` : '') + (expired ? ` · 过期 ${expired}` : '') : '还没有登记套餐');
      }
      if (!current.length) {
        list.append(node('p', 'settings-copy', '还没有登记任何套餐。点右上角「＋ 登记套餐」把账号级订阅额度收进来，联网套餐会自动同步并参与临期提醒。'));
        return;
      }
      for (const g of groups) {
        const section = node('section', 'plans-group');
        const head = node('div', 'plans-group-head');
        head.append(node('b', '', g.product));
        head.append(node('span', 'plans-group-count', `${g.plans.length} 份`));
        if (g.nearest) {
          const cd = leftText(g.nearest.expires_on);
          if (cd) head.append(node('span', `plan-badge ${cd === '已到期' ? 'danger' : ''}`.trim(), cd));
        }
        if (g.soon) head.append(node('span', 'plan-badge warn', `临期 ${g.soon}`));
        if (g.expired) head.append(node('span', 'plan-badge danger', `过期 ${g.expired}`));
        section.append(head);
        const cards = node('div', 'plans-list');
        for (const p of g.plans) cards.append(card(p));
        section.append(cards);
        list.append(section);
      }
    }

    refresh.addEventListener('click', async () => {
      if (refresh.disabled) return;
      refresh.disabled = true;
      refresh.setAttribute('aria-busy', 'true');
      refresh.textContent = '读取中…';
      syncState.textContent = '正在刷新联网套餐…';
      try {
        const r = await invoke('plans_fetch_due', { maxAgeSecs: 0 });
        toast(r.msg || (r.ok ? `已读取 ${r.count || 0} 份` : '刷新失败'), r.ok);
      } catch (e) { toast(`刷新失败：${e}`, false); }
      finally {
        refresh.removeAttribute('aria-busy');
        refresh.textContent = '刷新全部联网套餐';
        syncState.textContent = '';
        await load();
        refresh.disabled = !webCount;
      }
    });

    // 卡片上的「刷新额度 / 删除 / 编辑保存」都走这一份 reload：概览页就是当前页
    reloadPanel = load;
    return load();
  }

  root.renderPlansSettings = renderPlansSettings;
  root.renderPlansOverview = renderPlansOverview;
})(typeof globalThis === 'undefined' ? this : globalThis);
