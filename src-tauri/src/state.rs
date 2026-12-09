// 仪表盘状态聚合
use crate::identity;
use crate::procs::{
    alive, instance_pids, procs_rows, program_pids, snapshot_state, windowed_count, windowed_pids,
};
use crate::proxy::Proxy;
use crate::quota::days_left;
use crate::registry::{
    account_candidates, all_apps, all_apps_raw, bound_instance_name, discovered, exe_name,
    is_in_place, load_config, load_instances, profile_dir, rehome_slot, resolve_exe, save_config,
    short_of as reg_short_of, swaps_of, PROXY_PORT,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Mutex;

/// 快照超过这么久就不要再拿它催"临期"：后台自动取数默认半小时一轮，
/// 六小时读不到就是真读不到（产品没开、令牌掉了），这时候报的到期日多半属于已经花光的笔。
const STALE_ALERT_SEC: f64 = 6.0 * 3600.0;

fn fmt_date(ts: f64) -> String {
    chrono::DateTime::from_timestamp(ts as i64, 0)
        .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

fn fmt_min(ts: f64) -> String {
    if ts <= 0.0 {
        return String::new();
    }
    chrono::DateTime::from_timestamp(ts as i64, 0)
        .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

/// 取"更早到期"的那一条：天数相同时先到先得，不做二次排序。
fn sooner(cur: &mut Option<i64>, exp: &mut String, d: i64, e: &str) {
    if cur.map(|p| d < p).unwrap_or(true) {
        *cur = Some(d);
        *exp = e.to_string();
    }
}

/// 排序用的到期时刻。临期列表只按"几天后"排是不够的：同一天里
/// 千问的每日积分 00:00 就刷新、WorkBuddy 的裂变包要到 22:18 才作废，
/// 两者都是"1 天后"，按 app 顺序排会把先作废的压在后面。
/// 这里把同一套写法（"YYYY-MM-DD HH:MM"）的字典序当时间序用；
/// 只给到日的补 23:59（与 quota::expiry 同一口径：那一天整天还能用）。
fn exp_sort_key(s: &str) -> String {
    let s = s.trim();
    let head_ok = s.len() >= 10
        && s.is_char_boundary(10)
        && s[..10].bytes().all(|b| b.is_ascii_digit() || b == b'-');
    if !head_ok {
        return "9999-12-31 23:59".to_string(); // "未给出"/"无限期" 排最后，不许冒充最近到期
    }
    if s.len() >= 16 && s.is_char_boundary(16) && s.as_bytes().get(10) == Some(&b' ') {
        s[..16].to_string()
    } else {
        format!("{} 23:59", &s[..10])
    }
}

/// 该 Agent 能否真正多开：先看静态判定，再看实测结论（启动后校验失败会写进 app_caps）
fn isolate_ok(cfg: &Value, app: &crate::registry::AppDef) -> bool {
    if app.id == crate::zcode::APP { return false; }
    // CLI（CODEX_HOME 环境变量）与 Chromium PWA（--user-data-dir）都是目录隔离，
    // 实测都真能并存，不需要靠 app_caps 记录"试过没有"
    if app.kind == "cli" || app.kind == "pwa" {
        return true;
    }
    if app.kind == "plain" {
        return false;
    }
    match cfg.get("app_caps").and_then(|c| c.get(&app.id)).and_then(|v| v.as_bool()) {
        Some(b) => b,
        None => app.isolatable,
    }
}

/// 给 launch 用的便捷判定：已知不能多开的产品就别去试了。
/// 实测 Qoder 0.4.x 会忽略 `--user-data-dir`（它自己 setPath('userData')），
/// 硬试只会等 8 秒再报"转交给了已开窗口"，不如当场说清该走换号。
pub fn isolatable(app_id: &str) -> bool {
    match all_apps().into_iter().find(|a| a.id == app_id) {
        Some(a) => isolate_ok(&load_config(), &a),
        None => false,
    }
}

pub fn mark_not_isolatable(app_id: &str) {
    let mut cfg = load_config();
    cfg["app_caps"][app_id] = json!(false);
    save_config(&cfg);
}

pub fn reset_caps() {
    let mut cfg = load_config();
    if let Some(obj) = cfg.get_mut("app_caps").and_then(|v| v.as_object_mut()) {
        obj.clear();
    }
    save_config(&cfg);
}

/// 首屏精简载荷：保留首页要用到的 apps/instances 摘要、stats、checkin/alerts/procs
/// 和 proxy 运行摘要；完整 keys/logs/桥详细字段由后台 full 版本补上。
pub fn lite_state(full: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for key in ["stats", "checkin", "alerts", "perks", "procs", "settings",
                "selfcheck", "hidden_apps", "show_uninstalled", "scan", "now",
                "app_version", "data_root", "vault"] {
        if let Some(v) = full.get(key) { out.insert(key.to_string(), v.clone()); }
    }
    // 图标是最大的内联字段；lite 先不放，后台 full 到达后会补上。
    let apps = full.get("apps").and_then(Value::as_array).map(|rows| {
        Value::Array(rows.iter().map(|a| {
            let mut o = a.as_object().cloned().unwrap_or_default();
            o.remove("icon");
            Value::Object(o)
        }).collect())
    }).unwrap_or_else(|| json!([]));
    out.insert("apps".into(), apps);
    let instances = full.get("instances").and_then(Value::as_array).map(|rows| {
        Value::Array(rows.iter().map(|i| {
            let mut o = i.as_object().cloned().unwrap_or_default();
            for key in ["usage", "chatgpt_auth", "chatgpt_quota", "zcode_auth", "antigravity_auth", "auth_pack", "identity"] {
                o.remove(key);
            }
            let q = o.remove("quota").unwrap_or(Value::Null);
            o.insert("quota".into(), json!({
                "total": q["total"], "left": q["left"], "expires_on": q["expires_on"],
                "days_left": q["days_left"], "source": q["source"], "stale": q["stale"],
                "account_only": q["account_only"], "live_error": q["live_error"],
                "plan_name": q["plan_name"],
                "fetched_at": q["fetched_at"], "local_account": q["local_account"],
                "user_id": q["user_id"], "local_used": q["local_used"],
                "granted_total": q["granted_total"], "detail_source": q["detail_source"],
                "detail_at": q["detail_at"], "detail_stale": q["detail_stale"],
                "web_error": q["web_error"], "auth_from": q["auth_from"],
                "bound_mismatch": q["bound_mismatch"]
            }));
            Value::Object(o)
        }).collect())
    }).unwrap_or_else(|| json!([]));
    out.insert("instances".into(), instances);
    let p = full.get("proxy").cloned().unwrap_or(Value::Null);
    out.insert("proxy".into(), json!({
        "running": p["running"], "port": p["port"], "base_url": p["base_url"],
        "upstream": p["upstream"], "strategy": p["strategy"]
    }));
    Value::Object(out)
}

pub fn build_state(proxy: &Proxy) -> Value { build_state_impl(proxy, false) }
pub fn build_state_lite(proxy: &Proxy) -> Value { build_state_impl(proxy, true) }

fn build_state_impl(proxy: &Proxy, lite: bool) -> Value {
    // 分段计时探针（环境变量门控，CB_STATE_TIMING=1 时在 stdout/lifecycle 留痕）：
    // build_state 是前端每 4 秒 invoke 的热路径，2026-11-29 实测热调 ~850ms——
    // 哪一段花掉的，开着这个开关跑一轮就知道；不设时只有一次原子读，零开销。
    let state_timing = std::env::var("CB_STATE_TIMING").ok().as_deref() == Some("1");
    let t_all = std::time::Instant::now();
    // 轮内记忆化：一轮里 profile_dir 会被 swapped/swap_ok/machine 等重复问 3-4 次，
    // 每次都是一串 stat 系统调用（2026-11-29 实测 206ms/轮）。轮内只算一次，轮外照旧真盘。
    crate::registry::profile_memo_enter();
    // OnceLock（Sync）：并行化后各工作线程共享这一份台账懒加载
    let ledger: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    crate::gateway::migrate_legacy_names();
    let snap = snapshot_state();
    let vis = windowed_pids();
    let cfg = load_config();
    let swaps = swaps_of(&cfg);
    let st = crate::settings::get();
    let warn_days = crate::settings::warn_days(&st);
    let danger_days = crate::settings::danger_days(&st);
    let (upstream, strategy) = proxy.config();
    if state_timing {
        println!("[state-timing] prelude = {:?}", t_all.elapsed());
    }

    let mut apps_out: Vec<Value> = Vec::new();
    let mut instances: Vec<Value> = Vec::new();
    let mut alerts: Vec<Value> = Vec::new();
    let mut n_running = 0usize;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let mut app_list = all_apps();
    crate::registry::sort_apps(&mut app_list);
    let t_loop = std::time::Instant::now();
    // 自填到期日整轮只读一次盘：Book 在并行作用域外加载、按引用共享给各工作线程
    // （原先写在账号循环体内，每个账号每轮都整读+解析一遍 expiry.json，实测 ~180ms/轮）。
    let exp_book = crate::expiry::Book::load();
    // 并行化（2026-11-29）：每个程序的构建互相独立（exe 解析/junction/账号处理都是
    // 各自的磁盘 IO），19 个程序串行占了整轮 build_state 的大头。按可用核数分片并行、
    // 结果按原顺序拼回。循环体对外层可变量的写点已逐一盘点（apps_out/instances/alerts/
    // n_running 四处），各自收进分片结果再合并；ledger 的 OnceCell 为此换成 OnceLock。
    struct AppBundle {
        id: String,
        dt: std::time::Duration,
        accounts: std::time::Duration,
        app: Value,
        instances: Vec<Value>,
        alerts: Vec<Value>,
        running: usize,
    }
    // 工作闭包定义在 scope 外：它的借用必须覆盖整个并行段（在 scope 闭包体内
    // 定义会被 spawn 的 'env 约束卡住——2026-11-29 实测 E0597）。
    let work = |app: crate::registry::AppDef| -> AppBundle {
            let __t_app = std::time::Instant::now();
            // 每个工作线程自己的轮内记忆化（thread_local，随线程生灭，跨轮无残留）
            crate::registry::profile_memo_enter();
            let exe_path = resolve_exe(&app);
        let installed = exe_path.is_some();
        // 「已卸载」的口径是**本体没了、但本地还留着痕迹**——发现记录、账号卡或残留
        // 档案目录，任一还在就算（侧栏 worth_showing 就是这套判据）。
        // 光靠"没装"会把从没装过的也当成已卸载，所以必须带上 worth_showing。
        let residue = !installed && crate::registry::worth_showing(&app);
        // 可执行文件的大小和最后修改时间：启动工具那一类程序没有账号和额度，
        // 界面上能读到的就剩这些，得给出去
        let exe_meta = exe_path.as_ref().and_then(|path| {
            let meta = std::fs::metadata(path).ok()?;
            let modified = meta
                .modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_secs();
            Some((meta.len(), modified))
        });
        // 自动发现且 exe 已消失 = 已卸载；首次收录 7 天内且**没被点开看过** = 新装
        // （点开一次就置 seen，标记消失——否则这个「新」会挂满一星期很吵）
        let removed = app.discovered && !installed;
        let is_new =
            app.discovered && !app.seen && app.first_seen > 0 && now.saturating_sub(app.first_seen) < 604800;
        // 超级小爱只登记身份、不接管共享档案：不能给它自动隔离/认领档案
        let identity_only = crate::machine::xiaoai::matches_app(&app);
        let can_isolate = !identity_only && isolate_ok(&cfg, &app);
        // 「当前账号」以磁盘上的 junction 为准：换号记录会过时。Qoder 和 ZCode 都因为
        // 只信记录被带偏过——界面显示一个账号，实际入口指着已删除的另一个，程序直接起不来
        let swapped = match profile_dir(&app.id) {
            Some(_) => bound_instance_name(&app.id).unwrap_or_default(),
            None => swaps
                .get(&app.id)
                .and_then(|v| v["instance"].as_str())
                .unwrap_or("")
                .to_string(),
        };
        // 程序级：这个 exe 到底有没有在跑。不能多开的产品只能按这个粒度判定运行状态；
        // PWA 也按 exe 名看——它的子进程全叫 ChatGPT.exe，账号级要靠命令行里的目录区分
        let prog_pids = if app.kind == "electron" || app.kind == "plain" || app.kind == "pwa" {
            program_pids(&exe_name(&app).to_lowercase(), &snap)
        } else {
            Vec::new()
        };
        let insts = load_instances(&app.id);
        let inst_names: Vec<String> = insts.iter().filter_map(|m| m["name"].as_str().map(str::to_string)).collect();
        // 「这台机器现在登的是谁」——产品级的一份真值，和卡片上绑的账号是两件事。
        // 不摆出来，就出现"人早换成另一个号了，卡片还停在旧号"这种看着像 bug 的错。
        let machine = if app.id == crate::zcode::APP { crate::zcode::machine_state(crate::machine::current(&app.id)) } else { crate::machine::current(&app.id) };
        // 这个产品是不是几个账号共用默认位置那一份档案。共用的那种，切换账号＝在客户端里
        // 退出登录再登录：界面不许摆"换号要先关程序"，程序级进程也要按现在登着谁归属。
        let shared = crate::registry::shares_one_profile(&app.id);
        let m_ok = machine["value"]["ok"].as_bool().unwrap_or(false);
        let m_uid = machine["value"]["user_id"].as_str().unwrap_or("").to_string();
        // 认得出当前登录的那个号时，程序级进程才按它归属；一个都对不上（登的是没建过卡的
        // 第三个号）就退回换号记录，否则整批进程没人认领，卡片上一个「结束」都点不到。
        // 判据含登录包里的 userId：包是这张卡身份的硬凭据，卡片上的 quota_user_id 可能被覆盖过。
        let login_known = m_ok
            && !m_uid.is_empty()
            && insts.iter().any(|m| {
                let name = m["name"].as_str().unwrap_or("");
                let pu = crate::authpack::pack_uid(&app.id, name);
                if pu.is_empty() {
                    m["quota_user_id"].as_str() == Some(m_uid.as_str())
                } else {
                    pu == m_uid
                }
            });
        let mut m = json!({
            "id": app.id, "name": app.name, "short": reg_short_of(&app), "kind": app.kind,
            "installed": installed, "residue": residue, "swapped": swapped,
            "machine": machine,
            "shared_profile": shared,
            // 这个产品的登录态格式登记了没有：登记了的才能一键换号（见 authpack.rs）
            "auth_switch": crate::registry::auth_switch_ok(&app.id),
            "web_quota": crate::webquota::supports(&app.id),
            // 换号记录指向一个已经不存在的账号：档案目录还挂着 junction，得能一键还原
            "swap_orphan": !swapped.is_empty() && !inst_names.iter().any(|n| n == &swapped),
            "discovered": app.discovered, "isolatable": can_isolate,
            // 只登记身份、不接管共享档案的产品（超级小爱）：向导与卡片都走身份卡分支
            "identity_only": identity_only,
            "custom": app.id.starts_with("custom-"),
            "removed": removed, "new": is_new,
            "swap_ok": app.id != "codex-desktop" && app.kind != "plain" && profile_dir(&app.id).is_some(),
            "local_quota": crate::local_quota::store_for(&app.id).is_some(),
            // 用户自己在 ~/.agent-cockpit/icons/custom/<id>.png 放了图：前端要让它压过内置品牌 SVG
            "icon_custom": crate::icons::is_custom(&app.id),
            "icon": crate::icons::get(&app.id),
            "exe": exe_path.as_ref().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
            // 可执行文件本身的信息：启动工具这类程序没有账号和额度，
            // 界面上能读到的就剩这些（文件多大、什么时候换过版、什么时候被收录的）
            "exe_size": exe_meta.map(|(size, _)| size).unwrap_or(0),
            "exe_modified": exe_meta.map(|(_, at)| at).unwrap_or(0),
            "first_seen": app.first_seen,
            "native_data_dir": crate::registry::native_data_dir(&app.id).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
        });
        let app_json = m;

        // 本程序的构建结果，收进分片包，循环外按原顺序拼回
        let mut inst_out: Vec<Value> = Vec::new();
        let mut alert_out: Vec<Value> = Vec::new();
        let mut __n_running = 0usize;
        let __t_accounts = std::time::Instant::now();
        let mut __n_accounts = 0usize;
        // 账号卡被藏起来的号：临期提醒也一并藏（账号卡是总开关，她 2026-12-01）
        // 按「程序 + 账号名」记，不能只按名字——两个产品可能有同名账号
        let hidden_names: Vec<(String, String)> = insts
            .iter()
            .filter(|m| m["hidden"].as_bool() == Some(true))
            .filter_map(|m| {
                Some((app.id.clone(), m["name"].as_str()?.to_string()))
            })
            .collect();
        for m in insts {
            __n_accounts += 1;
            let __t_candidates = std::time::Instant::now();
            let cands = account_candidates(&app.id, &m, &swaps);
            if state_timing { println!("[state-timing] step {} candidates = {:?}", app.id, __t_candidates.elapsed()); }
            let swapped_here = swapped == m["name"].as_str().unwrap_or("");
            let inst_name = m["name"].as_str().unwrap_or("");
            // 这个号存过的那份登录态属于谁：**包里的 userId 才是这张卡的身份硬凭据**。
            // 卡片上的 quota_user_id 会被一次误读/一次改绑覆盖成别人的（Qoder CN 两张卡
            // 曾同时写着 shen1950 的 uid，于是两张卡都标成「本机登录中」，其中另一张卡
            // 其实并不是现在登着的那个号）。有包就按包认，没包才退回卡片上那个字段。
            let __t_pack = std::time::Instant::now();
            let pack = crate::authpack::stored(&app.id, inst_name);
            if state_timing { println!("[state-timing] step {} pack = {:?}", app.id, __t_pack.elapsed()); }
            let pack_uid = pack
                .as_ref()
                .and_then(|p| p["user_id"].as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let pack_account = pack
                .as_ref()
                .and_then(|p| p["account"].as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let card_uid = if pack_uid.is_empty() {
                m["quota_user_id"].as_str().unwrap_or("").to_string()
            } else {
                pack_uid.clone()
            };
            // 客户端里现在登的就是这张卡的号（按身份 userId 认，读不到当前登录时一律为假）。
            // 只认身份，不看「让位」标记：让位标记只说明"这张卡当初把档案让给了谁"，
            // 而这个号后来又登回来的话，标记会被 capture_current 摘掉——拿它否掉"正在登录"，
            // 只会让人看到两张卡一个都不亮，反而不知道现在是谁。
            let identity_match = identity_only && login_known && card_uid == m_uid.as_str();
            let logged_in = !identity_only && login_known && card_uid == m_uid.as_str();
            // 这张卡存的包到底是谁的：包里的账号名正对着**另一张卡**，说明这个包本来就是那张卡的，
            // 是被一次误收包顶到这张卡上的——这种卡点「切换到此账号」写回去还是原来那个号。
            // 不能只比"包里的账号名 != 卡名"：卡片可以被人改成任意昵称，那样每张改过名的卡都会被误判。
            let pack_foreign = !pack_account.is_empty()
                && pack_account != inst_name
                && inst_names.iter().any(|n| *n == pack_account);

            // 这个账号名下的进程：先按实例目录精确匹配；匹配不到而它又是当前换号账号，
            // 才按程序级算（换号产品的进程命令行里只有默认档案路径）
            let owned: Vec<u32> = match app.kind.as_str() {
                "pwa" if app.id == crate::chatgpt::APP => crate::chatgpt::instance_pids(&m, &snap),
                // 共用一份档案的产品：每个账号的 data_dir 都是同一个目录，按目录匹配会把
                // 整棵进程树算到每张卡头上（两张卡同时显示"运行中"）。谁在跑只有登录态知道，
                // 所以按"现在登着的那个号"归属；读不到登录态才退回换号记录。
                "electron" if shared => {
                    let claims = if login_known { logged_in } else { swapped_here };
                    if claims {
                        prog_pids.clone()
                    } else {
                        Vec::new()
                    }
                }
                "electron" => {
                    let p = instance_pids(&app, &cands, &snap);
                    if !p.is_empty() {
                        p
                    } else if swapped_here {
                        prog_pids.clone()
                    } else {
                        Vec::new()
                    }
                }
                "plain" => prog_pids.clone(),
                _ => Vec::new(),
            };
            // 「运行中」= 有可见窗口。只有进程没有窗口是后台驻留，不算用户开着
            let (running, procs) = if app.kind == "cli" {
                let pid = m["pid"].as_u64().unwrap_or(0) as u32;
                let on = pid != 0 && alive(&snap, pid);
                (on, if on { 1 } else { 0 })
            } else if app.id == crate::chatgpt::APP {
                // ChatGPT keeps titled tray/helper HWNDs after its real window
                // closes. Only the account's actual document counts as open.
                (crate::chatgpt::window_visible(&m, &snap), owned.len())
            } else {
                (windowed_count(&owned, &vis) > 0, owned.len())
            };
            let resident = !running && procs > 0;
            if running {
                __n_running += 1;
            }
            // 多笔积分：逐笔统计剩余/总额并各自算到期日；没有多笔就回退到单笔字段
            let mut raw_credits = m.get("credits").and_then(|c| c.as_array()).cloned().unwrap_or_default();
            // 她自己填的到期日：只补"厂商没给"的那些笔（按笔名、其次按档名认，见 expiry.rs）。
            // 这份值只在本机生效，所以每一笔都要带 expires_manual，界面才标得出"自填"。
            let acct_name = m["name"].as_str().unwrap_or("");
            // Book 已在账号循环外整读一次（见上）；这里只查内存。
            let mut manual_portions: Vec<bool> = Vec::with_capacity(raw_credits.len());
            for c in raw_credits.iter_mut() {
                let real = crate::quota::expiry(c["expires_on"].as_str().unwrap_or("")).1.is_some();
                let mut manual = false;
                if !real {
                    let label = c["label"].as_str().unwrap_or("");
                    let category = c["category"].as_str().unwrap_or("");
                    let pid = c["pid"].as_str().unwrap_or("");
                    if let Some(d) = exp_book.for_portion(&app.id, acct_name, label, category, pid) {
                        c["expires_on"] = json!(d);
                        manual = true;
                    }
                }
                manual_portions.push(manual);
            }
            let has_portions = !raw_credits.is_empty();
            // 这份数是从服务端实时读的，还是"客户端上次联网时的缓存"？
            // 旧缓存不能当实时数用，也不能拿它去报"临期"——否则会催一堆早已作废的到期提醒。
            // 两条判据：① 这一轮实时读失败了（live_error 非空）；② 这份快照本身就太旧。
            // 原来还额外要求 quota_source != "server"，可是一张卡上一次读成功就是从服务端读的，
            // source 会一直写着 server，之后连着几天读不到也永远判不出旧（TRAE 实测踩过：
            // 程序没开时弹窗还顶着"1 天后过期"，而那笔积分几天前就用光了）。
            let live_error = m["quota_live_error"].as_str().unwrap_or("").trim().to_string();
            // "这份数有多新"只认**最近一次成功取数**的时刻，即汇总数的 quota_fetched_at
            // （本机接口/服务端每半小时一刷）。quota_detail_at 是逐笔明细的抓取时刻，
            // 两者天然不同步——国内版 WorkBuddy 的明细走官网窗口、汇总数走本机接口。
            // 拿明细时刻当读数时刻，会把"汇总 23:30 刚到、明细停在 12:01"误判成整份作废：
            // 临期提醒整份消失（14 笔而不是 16 笔），卡片还顶着"读不到服务端"的假警告
            // ——实测 23:30 服务端 source=server、liveError 为空，只是明细 11 小时没刷新。
            // 明细旧不旧是另一件事，由 quota_detail_stale 单独标注，不掺进这里的判据。
            let snap_at = m["quota_fetched_at"]
                .as_f64()
                .or_else(|| m["quota_detail_at"].as_f64())
                .unwrap_or(0.0);
            // 只认到账号、压根没有额度数字的店（MiMo / Antigravity / Coze）：
            // agenthub 那句 live_error 是"厂商没有余额接口"的**解释**，不是"服务端没读成"的
            // **警告**——把它喂给 stale 那套话术，界面会对着一个根本没有数字的画面说
            // "下面是旧缓存"。所以 account_only 的卡片一律不算 stale。
            let account_only = m["quota_local"].as_bool().unwrap_or(false)
                && !m["quota_account"].as_str().unwrap_or("").trim().is_empty()
                && m["credits_left"].is_null()
                && m["credits_total"].is_null()
                // 有"累计获得"就不算 account_only：那是有数可摆的，只是没有剩余口径
                && m["quota_granted_total"].is_null()
                && !has_portions
                && m["quota_used_local"].is_null()
                && m["quota_groups"]
                    .as_array()
                    .map(|a| a.is_empty())
                    .unwrap_or(true);
            // 只读客户端缓存的产品（小爱）单独处理：它的 snap_at 是**客户端自己**上次联网
            // 的时刻，不是"我们读到它"的时刻，几天不动也不会变旧；拿 6 小时阈值去卡只会让
            // 卡片整天顶着"读不到服务端·下面是旧缓存"，而服务端这条路它压根没有。
            let quota_stale = !account_only
                && !identity_only
                && (!live_error.is_empty()
                    || snap_at <= 0.0
                    || (now as f64) - snap_at > STALE_ALERT_SEC);
            let mut portions: Vec<Value> = Vec::new();
            let mut sum_left = 0.0f64;
            let mut has_left = false;
            let mut sum_total = 0.0f64;
            let mut has_total = false;
            // 这里只汇总数值，不算到期——到期判定统一放到下面 groups 之后那一处
            for (ci, c) in raw_credits.iter().enumerate() {
                let l = c["left"].as_f64();
                let t = c["total"].as_f64();
                let e = c["expires_on"].as_str().unwrap_or("").trim().to_string();
                let d = days_left(&e);
                if let Some(x) = l {
                    sum_left += x;
                    has_left = true;
                }
                if let Some(x) = t {
                    sum_total += x;
                    has_total = true;
                }
                portions.push(json!({
                    "label": c["label"].as_str().unwrap_or("").to_string(),
                    "left": l,
                    "total": t,
                    "used": c["used"].as_f64(),
                    "used_est": c["used_est"].as_bool().unwrap_or(false),
                    "category": c["category"].as_str().unwrap_or("").to_string(),
                    "unit": c["unit"].as_str().unwrap_or("credits").to_string(),
                    "expires_on": e,
                    "days_left": d,
                    // 到账时间：和 groups 那条路径一样必须带出来，否则明细里那一栏又没了
                    "granted_on": c["granted_on"].as_str().unwrap_or("").to_string(),
                    "granted_est": c["granted_est"].as_bool().unwrap_or(false),
                    "granted_src": c["granted_src"].as_str().unwrap_or("").to_string(),
                    "resource_id": c["resource_id"].as_str().unwrap_or("").to_string(),
                    "voided": c["voided"].as_f64(),
                    // 这个日期是她自己填的，不是厂商给的：界面必须标出来
                    "expires_manual": manual_portions.get(ci).copied().unwrap_or(false),
                    "note": c["note"].as_str().unwrap_or("").to_string(),
                }));
            }
            // 大组（照 WorkBuddy 官方用量弹窗那三档）+ 组内逐笔明细。
            // 过期与否在这里现算，不用 agenthub 抓取那一刻留下的计数——
            // 一笔"今天 15:31 作废"的积分，15:32 打开界面就该已经在「已过期」里。
            let mut groups_out: Vec<Value> = Vec::new();
            // 自填的改名/日期/手工包先铺进原始 groups，再照原算法算最近到期——
            // 这样"这一档叫什么""什么时候作废""到点作废多少""临期提醒"四处自动跟手填值一致
            let mut src_groups = m.get("quota_groups").and_then(|v| v.as_array()).cloned().unwrap_or_default();
            exp_book.apply(&app.id, acct_name, &mut src_groups);
            for g in src_groups.into_iter() {
                let gid = g["gid"].as_str().unwrap_or("").to_string();
                let orig = g["orig"].as_str().unwrap_or("").to_string();
                let renamed = g["renamed"].as_bool().unwrap_or(false);
                let custom = g["custom"].as_bool().unwrap_or(false);
                let group_note = g["note"].as_str().unwrap_or("").to_string();
                let fallback_exp = g["fallback_expires"].as_str().unwrap_or("").to_string();
                let (mut exp_manual, group_manual_date) =
                    (g["expires_manual"].as_bool().unwrap_or(false), {
                        if fallback_exp.is_empty() { None } else { Some(fallback_exp.clone()) }
                    });
                let mut items: Vec<Value> = Vec::new();
                let (mut live_left, mut live_n, mut dead_n, mut usable_n) =
                    (0.0f64, 0usize, 0usize, 0usize);
                let mut nearest = String::new();
                // 「最早那一刻会作废多少」——和这一档的总剩余是两件事。
                // 只写总量会被读成"这个时间点要作废 4,397 积分"，而真正到点作废的
                // 可能只有那 62.36 积分的一笔。同一时刻到期的几笔要合起来算。
                let mut nearest_left: Option<f64> = None;
                let mut nearest_unknown = false;
                for mut it in g["items"].as_array().cloned().unwrap_or_default() {
                    let grant = it["granted_on"].as_str().unwrap_or("");
                    let allow_estimate = !matches!(app.id.as_str(), "trae-cn" | "traework-cn")
                        || matches!(g["name"].as_str(), Some("每日签到" | "TraeCode 邀请好友奖励"));
                    if !grant.as_bytes().first().is_some_and(u8::is_ascii_digit)
                        || (!allow_estimate && (it["granted_est"] == true || it["granted_src"] == "estimate")) {
                        it["granted_on"] = Value::Null;
                        if !custom && it["spec"] != true {
                            let __t_store = std::time::Instant::now();
                            let __store = crate::local_quota::store_for(&app.id).unwrap_or(&app.id);
                            if state_timing { println!("[state-timing] step {} local_quota = {:?}", app.id, __t_store.elapsed()); }
                            let __ledger = ledger.get_or_init(|| {
                                let __t_records = std::time::Instant::now();
                                let __v = crate::quota_ledger::saved_records();
                                if state_timing { println!("[state-timing] step saved_records = {:?}", __t_records.elapsed()); }
                                __v
                            });
                            let __t_grant = std::time::Instant::now();
                            let __saved = crate::quota_ledger::saved_grant(
                                __ledger, __store, m["quota_account"].as_str().unwrap_or(""), &it, allow_estimate);
                            if state_timing { println!("[state-timing] step {} saved_grant = {:?}", app.id, __t_grant.elapsed()); }
                            if let Some((date, src)) = __saved {
                                it["granted_on"] = date;
                                it["granted_src"] = src;
                            } else if let Some(ts) = m["quota_detail_at"].as_f64().filter(|ts| *ts > 0.0 && it["from_ledger"] != true) {
                                it["granted_on"] = json!(fmt_min(ts));
                                it["granted_src"] = json!("snapshot");
                            }
                        }
                    }
                    let e = it["expires_on"].as_str().unwrap_or("").trim().to_string();
                    let (dead, d) = crate::quota::expiry(&e);
                    let dead = dead || it["expired"].as_bool() == Some(true);
                    let l = it["left"].as_f64();
                    if dead {
                        dead_n += 1;
                    } else {
                        live_n += 1;
                        live_left += l.unwrap_or(0.0);
                        // 「最近到期」只算**还没用完**的那几笔。WorkBuddy 实测踩过：
                        // 平台奖励积分 62 笔里最早那笔今天作废、但那笔早用光了，
                        // 卡上顶着红色「今天到期」，真正要盯的 3,694 积分其实还能用 20 天。
                        // left 没给（厂商不做逐笔剩余，如 AStudio 的获得明细）时按"还没用完"算。
                        let usable = l.is_none() || l.unwrap_or(0.0) > 0.0;
                        // 同一套写法（"YYYY-MM-DD HH:MM"）字典序就是时间序，取最早那笔
                        if usable && d.is_some() {
                            if nearest.is_empty() || e < nearest {
                                nearest = e.clone();
                                nearest_left = l;
                                nearest_unknown = l.is_none();
                            } else if e == nearest {
                                match (nearest_left, l) {
                                    (Some(x), Some(y)) => nearest_left = Some(x + y),
                                    // 有一笔没给逐笔剩余，这一档的到期金额就不能报确数
                                    (_, None) => nearest_unknown = true,
                                    (None, Some(_)) => {}
                                }
                            }
                        }
                        if usable {
                            usable_n += 1;
                        }
                    }
                    items.push(json!({
                        "label": it["label"].as_str().unwrap_or("").to_string(),
                        "pool": it["pool"].as_str().unwrap_or("").to_string(),
                        "detail": it["detail"].as_str().unwrap_or("").to_string(),
                        "left": l,
                        "total": it["total"].as_f64(),
                        "used": it["used"].as_f64(),
                        "used_est": it["used_est"].as_bool().unwrap_or(false),
                        "unit": it["unit"].as_str().unwrap_or("credits").to_string(),
                        "expires_on": e,
                        // 这个到期日是推算的（厂商没给 expire_at，按公告「活动奖励自到账起
                        // 1 年内有效」用到账时刻 +1 年推出来）。界面要标「推算」，
                        // 不能和厂商给的日期长得一样
                        "expires_est": it["expires_est"].as_bool().unwrap_or(false),
                        "days_left": d,
                        "expired": dead,
                        // 这一笔什么时候到账（MiniMax 那张表的口径，推广到所有产品）。
                        // ⚠ 这里是逐笔的**白名单重建**：上面漏掉哪个字段，界面上就少哪一列，
                        //   而 agenthub 那边明明已经取到了。2026-11-17 用户报"MiniMax 原本
                        //   显示的到账时间没了"就是这个原因——数据在、渲染也在，中间这一层丢了。
                        "granted_on": it["granted_on"].as_str().unwrap_or("").to_string(),
                        // 这个到账时间是推算的（厂商没给发放时刻，用台账首次见到它的时间兜底）
                        "granted_est": it["granted_est"].as_bool().unwrap_or(false),
                        // 到账时间的来源：vendor=厂商给的 / estimate=规则推算 / first_seen=首次记录
                        "granted_src": it["granted_src"].as_str().unwrap_or("").to_string(),
                        // 厂商资源 ID：台账的稳定身份，界面编辑/对账按它认人
                        "resource_id": it["resource_id"].as_str().unwrap_or("").to_string(),
                        // 过期时没用完、被官方作废掉的那部分（不能并进 used，否则进度条满格＝谎称用完）
                        "voided": it["voided"].as_f64(),
                        // 这一笔是台账留下的（厂商已经不再返回它）
                        "from_ledger": it["from_ledger"].as_bool().unwrap_or(false),
                        "last_seen": it["last_seen"].as_str().unwrap_or("").to_string(),
                        // 这一笔的日期是她自己填的（厂商那份是空，或被她改过）
                        "expires_manual": it["expires_manual"].as_bool().unwrap_or(false),
                        // 厂商原来给的那个日期：她改过之后仍然留着，好让她能"改回厂商口径"
                        "expires_vendor": it["expires_vendor"].as_str().unwrap_or("").to_string(),
                        // 逐笔的身份键与原名：30 多笔全叫「平台赠送」，编辑要按 pid 认人
                        "pid": it["pid"].as_str().unwrap_or("").to_string(),
                        "iid": it["iid"].as_str().unwrap_or("").to_string(),
                        "orig": it["orig"].as_str().unwrap_or("").to_string(),
                        "renamed": it["renamed"].as_bool().unwrap_or(false),
                        // 厂商给的"规格"（妙手「每期 200 Credits」）：不是已到账，别算进合计
                        "spec": it["spec"].as_bool().unwrap_or(false),
                        // 已用是推算值（厂商没给逐笔用量），界面要标出来别当权威数
                        "used_derived": it["used_derived"].as_bool().unwrap_or(false),
                    }));
                }
                // 这一档的到期日：她自己填的那一个优先（编辑里填了就照她填的显示），
                // 没有才用逐笔算出来的最近到期。只有汇总数、没有逐笔的档本来就只有这一个。
                if let Some(d) = group_manual_date.clone() {
                    nearest = d;
                    exp_manual = true;
                    // 档级日期下，到点作废的就是这一档全部剩余——逐笔那套"最早一笔"用不上
                    nearest_left = g["left"].as_f64();
                    nearest_unknown = nearest_left.is_none();
                }
                let official_pool = g["official_pool"] == true;
                groups_out.push(json!({
                    // 档名与单位一律照厂商自己的（Trae 的「每日签到」、AStudio 的
                    // 「星火专属积分」、ZCode 的 token），界面不许再套固定三档
                    "name": g["name"].as_str().unwrap_or("其他").to_string(),
                    "unit": g["unit"].as_str().unwrap_or("credits").to_string(),
                    "scope": g["scope"].as_str().unwrap_or("").to_string(),
                    "official_pool": official_pool,
                    "left": if !official_pool && dead_n > 0 && items.iter().filter(|it| it["expired"] != true).all(|it| it["left"].is_number()) {
                        Some(live_left)
                    } else { g["left"].as_f64() },
                    "all_expired": dead_n > 0 && live_n == 0 && (!official_pool || g["left"].as_f64() == Some(0.0)),
                    "total": g["total"].as_f64(),
                    "used": g["used"].as_f64(),
                    "live_count": live_n,
                    "expired_count": dead_n,
                    "usable_count": usable_n,
                    "live_left": if official_pool { g["left"].as_f64() } else { Some(live_left) },
                    "expires": nearest.clone(),
                    "expires_left": nearest_left,
                    "expires_left_unknown": nearest_unknown,
                    "days_left": days_left(&nearest),
                    // 这个到期日是自己填的 → 界面标「自填」，别让人以为是厂商给的
                    "expires_manual": exp_manual,
                    // 编辑用：厂商原档名、稳定键、改过名没有、是不是自己手工加的包
                    "orig": orig,
                    "gid": gid,
                    "renamed": renamed,
                    "custom": custom,
                    "custom_id": g["custom_id"].as_str().unwrap_or(""),
                    "note": group_note,
                    "items": items,
                }));
            }
            // 明细与汇总数可能来自两次不同的读数：本机那条接口只有汇总数、逐笔到期只有官网有。
            // 「临期」和「最早到期」都长在明细那层，所以明细旧不旧必须先于它们算出来：
            // 明细停在两天前时还拿它逐笔报"今天 07:29 作废"，刷新只会改汇总数，
            // 这几句话一个字都不会动（WorkBuddy 实测）。
            let detail_stale = m["quota_detail_stale"].as_bool().unwrap_or(false);
            let top_left = m["credits_left"].as_f64();
            let mut earliest_dl: Option<i64> = None;
            let mut earliest_exp = String::new();
            if detail_stale {
                // 明细是旧读数：逐笔的"还剩多少 / 哪天作废"都不能当今天报。
                // 只按这一轮刚读到的汇总数报一条，到期日取汇总读数自己带的那个，没给就不报。
                let e = m["expires_on"].as_str().unwrap_or("").trim().to_string();
                let (dead, d) = crate::quota::expiry(&e);
                if !dead {
                    if let (Some(dd), Some(l)) = (d, top_left) {
                        earliest_dl = Some(dd);
                        earliest_exp = e.clone();
                        if !quota_stale && dd <= warn_days && l > 0.0 {
                            let at = fmt_min(m["quota_detail_at"].as_f64().unwrap_or(0.0));
                            alert_out.push(json!({
                                "app": app.name, "app_id": app.id,
                                "name": m["name"], "days": dd, "left": l,
                                "unit": groups_out
                                    .first()
                                    .and_then(|g| g["unit"].as_str())
                                    .unwrap_or("credits"),
                                "expires": e.clone(),
                                "exp_left": Value::Null,
                                "exp_left_unknown": false,
                                "detail_stale": true,
                                "detail_at": m["quota_detail_at"],
                                "label": if at.is_empty() {
                                    "汇总读数（逐笔明细比汇总旧）".to_string()
                                } else {
                                    format!("汇总读数 · 逐笔明细停在 {}", at)
                                },
                                "level": if dd <= danger_days { "danger" } else { "warn" },
                            }));
                        }
                    }
                }
            } else if !groups_out.is_empty() {
                for g in &groups_out {
                    let e = g["expires"].as_str().unwrap_or("").trim().to_string();
                    // 这一档没有"还没用完又还没作废"的笔 → expires 是空，不出到期也不出提醒
                    let Some(d) = days_left(&e) else { continue };
                    sooner(&mut earliest_dl, &mut earliest_exp, d, &e);
                    if quota_stale || d > warn_days {
                        continue;
                    }
                    let left = match g["left"].as_f64() {
                        Some(v) => Some(v),
                        None => {
                            let ll = g["live_left"].as_f64().unwrap_or(0.0);
                            if ll > 0.0 { Some(ll) } else { None }
                        }
                    };
                    if left.map(|v| v <= 0.0).unwrap_or(false) {
                        continue;
                    }
                    alert_out.push(json!({
                        "app": app.name, "app_id": app.id,
                        "name": m["name"], "days": d, "left": left,
                        "unit": g["unit"],
                        "expires": e.clone(),
                        "exp_left": g["expires_left"].as_f64(),
                        "exp_left_unknown": g["expires_left_unknown"].as_bool().unwrap_or(false),
                        "label": format!(
                            "{} {} 笔在效期 · 最早 {}",
                            g["name"].as_str().unwrap_or("积分"),
                            g["usable_count"].as_u64().unwrap_or(0),
                            e
                        ),
                        "level": if d <= danger_days { "danger" } else { "warn" },
                        // 这个到期日是她自己填的（厂商没给）：提醒里要说清楚，
                        // 免得过一阵把这句提醒当成厂商口径去信
                        "expires_manual": g["expires_manual"].as_bool().unwrap_or(false),
                    }));
                }
            } else {
                // 只有厂商汇总桶的产品：临期按"到期日"合并成一条——一天一笔地弹
                // 会把真正要看的号埋掉，合并后仍说清"几包、共剩多少"。
                let mut soon: std::collections::BTreeMap<String, (i64, Option<f64>, usize)> =
                    Default::default();
                for p in &portions {
                    let e = p["expires_on"].as_str().unwrap_or("").trim().to_string();
                    let (dead, d) = crate::quota::expiry(&e);
                    let Some(d) = d else { continue };
                    // 桶级只到日，expiry 按当天 23:59 判作废：跨过去那一档就别再提醒了
                    if dead {
                        continue;
                    }
                    let l = p["left"].as_f64();
                    if !l.map(|v| v > 0.0).unwrap_or(true) {
                        continue;
                    }
                    sooner(&mut earliest_dl, &mut earliest_exp, d, &e);
                    if quota_stale || d > warn_days {
                        continue;
                    }
                    let en = soon.entry(e).or_insert((d, None, 0));
                    en.0 = en.0.min(d);
                    if let Some(x) = l {
                        en.1 = Some(en.1.unwrap_or(0.0) + x);
                    }
                    en.2 += 1;
                }
                for (exp, (dd, left, n)) in soon {
                    alert_out.push(json!({
                        "app": app.name, "app_id": app.id,
                        "name": m["name"], "days": dd, "left": left,
                        // 这一档没有逐笔明细，按"到期日"合并出来的那几包本身就是当天会作废的量
                        "expires": exp.clone(),
                        "exp_left": left,
                        "exp_left_unknown": left.is_none(),
                        "label": format!("{} 笔到期 {}", n, exp),
                        "level": if dd <= danger_days { "danger" } else { "warn" },
                    }));
                }
            }
            // 明细与汇总数可能来自两次不同的读数：本机那条接口只有汇总数、逐笔到期只有官网有。
            // 这种时候大字跟最新的汇总数走，明细单独标"截至几点"——拿旧明细逐笔求和冒充
            // 现在的余额，就是把几小时前的数当今天报出去。
            let use_top = (detail_stale || app.id == "catpaw") && top_left.is_some();
            let (left, total, expires_on, dl) = if use_top {
                (top_left, m["credits_total"].as_f64(), earliest_exp, earliest_dl)
            } else if !groups_out.is_empty() && groups_out.iter().all(|g| g["all_expired"] == true) {
                (Some(0.0), Some(0.0), earliest_exp, earliest_dl)
            } else if has_portions {
                (
                    if has_left { Some(sum_left) } else { None },
                    if has_total { Some(sum_total) } else { None },
                    earliest_exp,
                    earliest_dl,
                )
            } else if !groups_out.is_empty() {
                // 只给了分组、没给逐桶明细的产品：合计按组加，
                // 到期日直接沿用上面那一处（不再第三次算一遍，否则又会出现两个答案）
                let mut gl = 0.0f64;
                let mut gt = 0.0f64;
                for g in &groups_out {
                    gl += g["left"].as_f64().unwrap_or(0.0);
                    gt += g["total"].as_f64().unwrap_or(0.0);
                }
                (Some(gl), Some(gt), earliest_exp, earliest_dl)
            } else {
                // 连分组都没有、只有一个汇总数的店：界面会把它合成一档叫「积分」，
                // 连分组都没有、只有一个汇总数的店：界面会把它合成一档叫「积分」，
                // 编辑弹窗挂的也是这个名字，所以这里按「积分」查一次覆盖
                let raw_exp = m["expires_on"].as_str().unwrap_or("");
                let e = if crate::quota::expiry(raw_exp).1.is_some() {
                    raw_exp.to_string()
                } else {
                    exp_book
                        .get(&app.id, acct_name, "g:积分")
                        .or_else(|| exp_book.get(&app.id, acct_name, "积分"))
                        .unwrap_or_else(|| raw_exp.to_string())
                };
                let (dead, d) = crate::quota::expiry(&e);
                let l = m["credits_left"].as_f64();
                if !dead {
                    if let Some(dd) = d {
                        if !quota_stale && dd <= warn_days && l.map(|v| v > 0.0).unwrap_or(true) {
                            alert_out.push(json!({
                                "app": app.name, "app_id": app.id,
                                "name": m["name"], "days": dd, "left": l,
                                "label": "",
                                "level": if dd <= danger_days { "danger" } else { "warn" },
                            }));
                        }
                    }
                }
                (l, m["credits_total"].as_f64(), e.to_string(), d)
            };
            let __t_identity = std::time::Instant::now();
            let identity_value = identity::inspect_cached_fast(m["data_dir"].as_str().unwrap_or(""), &app.id);
            if state_timing { println!("[state-timing] step {} identity = {:?}", app.id, __t_identity.elapsed()); }
            let __t_trend = std::time::Instant::now();
            let local_trend = crate::usage_dashboard::trend_for(&app.id, m["data_dir"].as_str().unwrap_or(""));
            if state_timing { println!("[state-timing] step {} trend = {:?}", app.id, __t_trend.elapsed()); }
            let __t_checkin = std::time::Instant::now();
            let checkin_value = if lite {
                Value::Null
            } else {
                crate::checkin::for_instance(&app.id, m["name"].as_str().unwrap_or(""))
            };
            if state_timing { println!("[state-timing] step {} checkin = {:?}", app.id, __t_checkin.elapsed()); }
            let __t_clone = std::time::Instant::now();
            let vendor_trend = m["quota_trend"].clone();
            let preferred_trend = local_trend.clone().unwrap_or_else(|| vendor_trend.clone());
            if state_timing { println!("[state-timing] step {} trend_clone = {:?}", app.id, __t_clone.elapsed()); }
            let __t_usage = std::time::Instant::now();
            let usage_value = m["usage"].clone();
            if state_timing { println!("[state-timing] step {} usage = {:?}", app.id, __t_usage.elapsed()); }
            let __t_reason = std::time::Instant::now();
            let trend_reason_value = crate::usage_dashboard::reason_for(&app.id, m["data_dir"].as_str().unwrap_or(""));
            let local_trend_error_value = crate::usage_dashboard::error_for(&app.id, m["data_dir"].as_str().unwrap_or(""));
            if state_timing { println!("[state-timing] step {} trend_reason = {:?}", app.id, __t_reason.elapsed()); }
            let __t_mismatch = std::time::Instant::now();
            let bound_mismatch_value = !shared && crate::machine::mismatch(
                m["quota_user_id"].as_str().unwrap_or(""), &machine);
            if state_timing { println!("[state-timing] step {} mismatch = {:?}", app.id, __t_mismatch.elapsed()); }
            let __t_push = std::time::Instant::now();
            inst_out.push(json!({
                "app": app.id, "app_name": app.name, "kind": app.kind,
                "name": m["name"], "workdir": m["workdir"].as_str().unwrap_or(""),
                "created": if app.id==crate::zcode::APP {m["created"].as_str().map(str::to_string).unwrap_or_else(||fmt_date(m["created"].as_f64().unwrap_or(0.0)))} else {fmt_date(m["created"].as_f64().unwrap_or(0.0))},
                // 这个账号的数据是怎么来的：adopt=接管了本机原有档案 / copy=从别处复制 / fresh=空档
                "origin": m["origin"].as_str().unwrap_or(""),
                "seeded_from": m["seeded_from"].as_str().unwrap_or(""),
                // 原地账号：数据就住在程序默认档案位置，没搬家。界面据此不再摆「还原默认」
                "in_place": is_in_place(
                    &app.id,
                    std::path::Path::new(m["data_dir"].as_str().unwrap_or("")),
                ),
                // 已让位：这份档案现在登的是别的号，这张卡只留历史记录（额度还能看）
                "released": m["released"].as_bool().unwrap_or(false),
                "released_to": m["released_to"].as_str().unwrap_or(""),
                // 账号卡被藏起来了：前端按它过滤卡片，临期提醒也按它跳过
                "hidden": m["hidden"].as_bool().unwrap_or(false),
                // 早期 adopt 搬进 instances/ 的那些：非空就表示可以一键搬回这个路径
                "rehome_to": rehome_slot(&app.id, &m)
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                "running": running, "procs": procs,
                // 进程还在但一个窗口都没有：不算开着，但会挡住换号/改名，需要给个说法
                "resident": resident,
                // 程序本身在不在跑：给"未运行但窗口其实开着（登的是别的号）"这种状态留个说法
                "app_running": !prog_pids.is_empty(),
                "swapped": swapped_here,
                // 客户端里登的就是这张卡：共用一份档案的产品用它当"当前账号"，
                // 磁盘上的换号记录不会随客户端登录变化，拿它当当前账号必然认错
                "logged_in": logged_in,
                // 小爱：本机缓存身份与卡片绑定的号一致（在线状态未验证，故不是 logged_in）
                "identity_only": identity_only,
                "identity_match": identity_match,
                "identity_note": if identity_only { crate::machine::xiaoai::NOTE } else { "" },
                // 这个号存过登录态没有：存过才能一键切回来，没存过界面只给"去登一次"
                // 前端只需要“存过登录态”这个布尔语义；整包密文会让首轮状态 JSON
                // 的构造/传输变成几十秒。完整包只在切换/恢复动作里按需读取。
                "auth_pack": pack.as_ref().map(|_| json!({ "present": true })),
                // 这张卡存的登录态到底是谁的：跟卡名/另一张卡对不上就是被别人顶过，
                // 这种卡点「切换到此账号」写回去还是原来那个号（切不动就是这么来的）
                "pack_account": pack_account,
                "pack_foreign": pack_foreign,
                "identity": if identity_only { Value::Null } else { json!(identity_value) },
                "chatgpt_auth": if app.id == "codex-desktop" { crate::chatgpt::status(&m) } else { Value::Null },
                "chatgpt_quota": if app.id == "codex-desktop" { crate::chatgpt::quota_status(&m) } else { Value::Null },
                "zcode_auth": if app.id == crate::zcode::APP { crate::zcode::status(&m) } else { Value::Null },
                "antigravity_auth": if app.id == crate::antigravity::APP { crate::antigravity::status(&m) } else { Value::Null },
                "usage": usage_value,
                "usage_fetched_at": m["usage_fetched_at"],
                // 今天签到状态：只读后台缓存，绝不在这里发网络请求（见 checkin::for_app）
                "checkin": checkin_value,
                "quota": {
                    "total": total, "left": left,
                    "expires_on": expires_on, "days_left": dl,
                    "credits": if has_portions { json!(portions) } else { json!([]) },
                    "groups": json!(groups_out),
                    // 官方用量弹窗顶部的套餐名（体验版 / 专业版），没有就空着不编
                    "plan_name": m["quota_plan_name"].as_str().unwrap_or(""),
                    // token 在保管箱里：锁定期间补不出原文，但「有没有配过」要照常显示
                    "has_token": !m["token"].as_str().unwrap_or("").trim().is_empty()
                        || m["token_held"].as_bool().unwrap_or(false),
                    "quota_url": !m["quota_url"].as_str().unwrap_or("").trim().is_empty(),
                    "adapter": m["quota_adapter"].as_str().unwrap_or(""),
                    "fetched_at": m["quota_fetched_at"],
                    // 本机直读绑定的账号：让用户一眼看出这个数是谁的
                    "local_account": m["quota_account"].as_str().unwrap_or(""),
                    // 绑的是哪个 userId：向导第 2 步靠它判断"刚登进来的号是不是已经有卡了"
                    "user_id": m["quota_user_id"].as_str().unwrap_or(""),
                    "local_used": m["quota_used_local"].as_f64().unwrap_or(0.0),
                    // 厂商只给"累计获得"、不给余额时的数（豆包签到活动）：界面上单独一行写
                    // 「累计获得 N」，绝不并进 left/total 当余额
                    "granted_total": m["quota_granted_total"].as_f64(),
                    // 数据来源：server = 服务端实时；local-cache = 客户端旧缓存（stale=true 时不可信）
                    "source": m["quota_source"].as_str().unwrap_or(""),
                    "stale": quota_stale,
                    // 只读客户端缓存（小爱）：这份数有多旧、要不要提示"打开客户端同步"。
                    // 与 stale 分开——stale 是"这数不可信"，这里是"有点旧了，开一次客户端才会新"。
                    "sync_hint": if identity_only {
                        let observed = m["quota_fetched_at"].as_f64().unwrap_or(0.0);
                        crate::machine::xiaoai::sync_hint(&m.clone(), observed)["quota_syncing"].clone()
                    } else { Value::Bool(false) },
                    "cached_age": if identity_only {
                        let observed = m["quota_fetched_at"].as_f64().unwrap_or(0.0);
                        crate::machine::xiaoai::sync_hint(&m.clone(), observed)["quota_cached_age"].clone()
                    } else { Value::Null },
                    // 只有登录账号、没有余额接口的店（MiMo/Antigravity/Coze）：
                    // live_error 是解释不是警告，话术层据此换一套说法（见 quotaMiss/staleNote）
                    "account_only": account_only,
                    "live_error": live_error,
                    // 逐笔明细自己那份来源与时间：官网逐包读回来的明细会留着不动，而汇总数
                    // 每半小时被本机读数刷一次，界面必须能说出"明细是几点从哪读的"。
                    "detail_source": m["quota_detail_source"].as_str().unwrap_or(""),
                    "detail_at": m["quota_detail_at"],
                    "detail_stale": detail_stale,
                    // 官网会话掉了：明细再也读不到新的，界面要提示重新登录一次
                    "web_error": m["quota_web_error"].as_str().unwrap_or(""),
                    // 登录态实际读的档案文件：Qoder 0.4.x 换壳后，这是唯一能看出"读错档案"的线索
                    "auth_from": m["quota_auth_from"].as_str().unwrap_or(""),
                    // 这张卡的数属于谁 ≠ 本机现在登的是谁：卡片要标灰并给出"改绑/新建/换号"三个动作，
                    // 而不是像以前那样把新读数挡回去、让界面永远停在旧号。
                    // **共用一份档案的产品不受这条约束**：那种产品每个号本来就只有"登着的那个"是它，
                    // 没登的那张卡不是"串号"，只是"没在登录"，拿它报串号会把人往「改绑」上带
                    // ——而「改绑」恰恰是把 A 的身份写成 B 的那一步（Qoder CN 11-03 就这么乱掉的）。
                    "bound_mismatch": bound_mismatch_value,
                    // 按天消耗序列（波形图/热力图）：`{unit,days[],total,peak...}` 或 `{error}`；
                    // Null = 这个产品压根没有逐笔时刻可聚，界面就不许出现图占位
                    "trend": preferred_trend,
                    "local_trend": local_trend,
                    "vendor_trend": vendor_trend,
                    "trend_reason": trend_reason_value,
                    "local_trend_error": local_trend_error_value,
                    // CLI 类产品（Codex）的登录态：只读 auth.json（不跑子进程——
                    // build_state 每 4 秒一次，跑 `codex login status` 太频）。
                    // 官方那句话（"Logged in using …"）由前端按需调 codex_status 拿。
                    "cli_auth": cli_auth_info(app.id.as_str(), &m),
                },
            }));
            if state_timing { println!("[state-timing] step {} push = {:?}", app.id, __t_push.elapsed()); }
        }
        if state_timing && __n_accounts > 0 {
            println!(
                "[state-timing]   accounts {} 个 = {:?}（含在 app 计时内）",
                __n_accounts,
                __t_accounts.elapsed()
            );
        }
        crate::registry::profile_memo_exit();
        // 藏起来的账号卡：它的临期提醒不再出现（恢复时自然回来）
        alert_out.retain(|a| {
            !hidden_names.iter().any(|(id, n)| {
                a["app_id"].as_str() == Some(id.as_str()) && a["name"].as_str() == Some(n.as_str())
            })
        });
        AppBundle {
            id: app.id.clone(),
            dt: __t_app.elapsed(),
            accounts: __t_accounts.elapsed(),
            app: app_json,
            instances: inst_out,
            alerts: alert_out,
            running: __n_running,
        }
    };
    let bundles: Vec<AppBundle> = std::thread::scope(|s| {
        // 按可用核数分片（上限 6：磁盘 IO 为主的活，更多线程只加调度开销）；
        // 分片连续、结果按分片顺序拼接 → 与原串行顺序完全一致。
        let work_ref = &work;
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .min(6)
            .max(1);
        let chunk = app_list.len().div_ceil(workers).max(1);
        let handles: Vec<_> = app_list
            .chunks(chunk)
            .map(|c| s.spawn(move || c.iter().cloned().map(work_ref).collect::<Vec<_>>()))
            .collect();
        handles
            .into_iter()
            .flat_map(|h| {
                // 分片 panic 必须传播，不能静默丢整片 app 卡片（设计边界 #4：
                // 失败要显式报错，不要返回空成功）。原串行语义就是 panic 中断构建。
                match h.join() {
                    Ok(v) => v,
                    Err(p) => std::panic::resume_unwind(p),
                }
            })
            .collect()
    });
    let mut app_times: Vec<(String, std::time::Duration)> = Vec::new();
    for b in bundles {
        app_times.push((b.id.clone(), b.dt));
        apps_out.push(b.app);
        instances.extend(b.instances);
        alerts.extend(b.alerts);
        n_running += b.running;
    }
    if state_timing {
        let mut top = app_times.clone();
        top.sort_by(|a, b| b.1.cmp(&a.1));
        for (id, dt) in top.iter().take(8) {
            println!("[state-timing]   app {} = {:?}", id, dt);
        }
        println!("[state-timing] app loop total = {:?}（{} 个程序）", t_loop.elapsed(), app_times.len());
    }

    // 先按"几天后"排，同一天再按具体时刻排——同是 1 天后到期，0 点刷新的那笔要先看到
    alerts.sort_by(|a, b| {
        let ka = (
            a["days"].as_i64().unwrap_or(i64::MAX),
            exp_sort_key(a["expires"].as_str().unwrap_or("")),
        );
        let kb = (
            b["days"].as_i64().unwrap_or(i64::MAX),
            exp_sort_key(b["expires"].as_str().unwrap_or("")),
        );
        ka.cmp(&kb)
    });
    let procs = procs_rows(&snap);

    // 各家 Agent 的限时 / 每日福利（"Qoder 每天免费用 Qwen3.8-Max"这类）。
    // 官方没有接口，全靠手动登记一条；过了 ends_on 就归到"已过期"不再提示。
    let perk_name = |id: &str| {
        apps_out
            .iter()
            .find(|a| a["id"].as_str() == Some(id))
            .and_then(|a| a["name"].as_str())
            .unwrap_or("")
            .to_string()
    };
    let perks: Vec<Value> = crate::registry::load_perks()
        .into_iter()
        .map(|p| {
            let aid = p["app"].as_str().unwrap_or("").to_string();
            let e = p["ends_on"].as_str().unwrap_or("");
            let d = days_left(e);
            json!({
                "id": p["id"], "app": aid, "app_name": perk_name(&aid),
                "title": p["title"], "detail": p["detail"], "ends_on": e,
                "daily": p["daily"].as_bool().unwrap_or(false),
                "url": p["url"].as_str().unwrap_or("").to_string(),
                "days_left": d,
                "live": d.map(|x| x >= 0).unwrap_or(true),
            })
        })
        .collect();
    let perks_live = perks
        .iter()
        .filter(|p| p["live"].as_bool().unwrap_or(false))
        .count();

    // 被屏蔽的程序：只在设置里露出，可一键恢复
    let hidden_set = crate::registry::hidden();
    let hidden_out: Vec<Value> = all_apps_raw()
        .into_iter()
        .filter(|a| hidden_set.iter().any(|h| h == &a.id))
        .map(|a| json!({ "id": a.id, "name": a.name, "discovered": a.discovered,
                         "exe": a.exes.first().cloned().unwrap_or_default() }))
        .collect();

    let n_removed = apps_out
        .iter()
        .filter(|a| a["removed"].as_bool().unwrap_or(false))
        .count();

    let t_tail = std::time::Instant::now();
    macro_rules! tail_timed {
        ($label:expr, $expr:expr) => {{
            let __t = std::time::Instant::now();
            let __v = $expr;
            if state_timing { println!("[state-timing] tail {} = {:?}", $label, __t.elapsed()); }
            __v
        }};
    }
    if lite {
        // 首轮只构建首页所需摘要，不构建 proxy 的 pools/dist/members/providers
        // 和各桥详细 view；完整字段由后台 full get_state 补齐。
        let stats = json!({
            "instances": instances.len(),
            "running": procs.iter().filter(|r| r["windows"].as_u64().unwrap_or(1) > 0).count(),
            "running_instances": n_running,
            "agents": apps_out.len(), "auto": discovered().len(), "removed": n_removed,
            "perks_live": perks_live,
        });
        let draft = json!({
            "apps": apps_out, "instances": instances, "stats": stats,
            "checkin": crate::checkin::snapshot(), "alerts": alerts, "perks": perks,
            "procs": procs, "settings": st, "selfcheck": crate::swap::last_report(),
            "hidden_apps": hidden_out, "show_uninstalled": crate::registry::show_uninstalled(),
            "scan": {"auto": discovered().len(), "at": crate::commands::scan_stamp()},
            "now": chrono::Local::now().format("%H:%M:%S").to_string(),
            "app_version": env!("CARGO_PKG_VERSION"),
            "data_root": crate::registry::base_dir().to_string_lossy(),
            "vault": crate::secrets::status_json(),
            "proxy": {"running": proxy.is_running(),
                "port": if proxy.is_running() { proxy.port() } else { PROXY_PORT },
                "base_url": format!("http://127.0.0.1:{}/v1", if proxy.is_running() { proxy.port() } else { PROXY_PORT }),
                "upstream": upstream, "strategy": strategy}
        });
        let out = lite_state(&draft);
        if state_timing { println!("[state-timing] lite-tail = {:?}", t_tail.elapsed()); }
        crate::registry::profile_memo_exit();
        return out;
    }
    let out = json!({
        "apps": apps_out,
        "selfcheck": crate::swap::last_report(),
        "hidden_apps": hidden_out,
        // 「显示未安装的程序」开关（存 config.json，不是 settings.json）
        "show_uninstalled": crate::registry::show_uninstalled(),
        "instances": instances,
        "procs": procs,
        "alerts": alerts,
        "perks": perks,
        // 每日签到整份缓存（后台循环负责刷新，这里一律不发网络请求）
        "checkin": crate::checkin::snapshot(),
        // 「一键刷新全部额度」的后台任务进度（没在跑时是 Null）
        "alljob": crate::commands::alljob(),
        "stats": {
            "instances": instances.len(),
            // 在跑的程序数：自动发现的程序没有实例，按实例数算会永远显示 0。
            // 只算有可见窗口的——关掉 Electron 窗口后进程常常还驻留一会儿，那不算"开着"
            "running": procs.iter()
                .filter(|r| r["windows"].as_u64().unwrap_or(1) > 0)
                .count(),
            "running_instances": n_running,
            "agents": apps_out.len(), "auto": discovered().len(),
            "removed": n_removed,
            "perks_live": perks_live,
        },
        "proxy": {
            "running": proxy.is_running(),
            "port": if proxy.is_running() { proxy.port() } else { PROXY_PORT },
            "base_url": format!(
                "http://127.0.0.1:{}/v1",
                if proxy.is_running() { proxy.port() } else { PROXY_PORT }
            ),
            "upstream": upstream, "strategy": strategy,
            "pool": pool_labels(),
            // 模型反代：上游组（谁进哪个组）+ 接入密钥（谁能用哪些组）
            "pools": crate::gateway::pools_view(&upstream),
            "dist": crate::gateway::list_dist_masked(),
            "members": crate::gateway::member_options(),
            "providers": crate::gateway::provider_options(),
            // Qoder / Qoder CN 模型反代：账号状态、能不能进组、一键反代的结果
            "qproxy": tail_timed!("qproxy", crate::qproxy::view()),
            // Trae CN：这里**只读缓存**（4 秒轮询不起 python）；刷新走 trae_refresh 动作
            "traeproxy": tail_timed!("traeproxy", crate::traeproxy::view()),
            // WorkBuddy 国内版 / 国际版：账号状态、全量模型清单、护栏、最近日志
            "wbproxy": tail_timed!("wbproxy", crate::wbproxy::view()),
            // AStudio：模型令牌读 astron-session.json 的 modelBearerToken，
            // 直连讯飞云端 model-gateway（OpenAI 兼容，不需要协议翻译）
            "astudio": tail_timed!("asproxy", crate::asproxy::view()),
            // MiniMax Code：上游是 Anthropic 协议（/messages），mmproxy 负责
            // 令牌（OAuth，轮换制刷新）+ OpenAI ⇄ Anthropic 双向翻译
            "minimax": tail_timed!("mmproxy", crate::mmproxy::view()),
            "zcode": tail_timed!("zcproxy", crate::zcproxy::view()),
            // 千问办公：本地桥（qwenwork-bridge）探活、模型清单、有没有进上游组
            "qwbridge": tail_timed!("qwbridge", crate::qwbridge::view()),
            // 妙手：本地桥（catpaw-bridge）探活 + 管道闸门 + 登录态 + 有没有进上游组
            "pawbridge": tail_timed!("pawbridge", crate::pawbridge::view()),
            // 豆包：进程内云端直连（doubao.rs），ready 只看凭据缓存，不触发重读
            "doubao": tail_timed!("doubao", crate::doubao::view()),
            "logs": proxy.recent_logs(30),
        },
        "now": chrono::Local::now().format("%H:%M:%S").to_string(),
        "settings": st,
        "app_version": env!("CARGO_PKG_VERSION"),
        // 界面要能说清"数据到底在哪"，别让文案里写死 ~/.agent-cockpit
        "data_root": crate::registry::base_dir().to_string_lossy(),
        "vault": tail_timed!("vault", crate::secrets::status_json()),
        "keys": tail_timed!("keys", crate::keys::list_masked()),
        "backups": tail_timed!("backups", crate::space::list_backups()),
        "scan": {
            "auto": discovered().len(),
            "at": crate::commands::scan_stamp(),
        },
    });
    if state_timing {
        println!("[state-timing] tail（网关/各桥 view/保管箱/keys）= {:?}", t_tail.elapsed());
        println!("[state-timing] TOTAL = {:?}", t_all.elapsed());
    }
    crate::registry::profile_memo_exit();
    out
}

/// `exp_sort_key()` 同一段后面。CLI 产品（Codex）的登录态摘要：
/// 只解 auth.json，不跑子进程——4 秒一轮的 build_state 经不起每条都 spawn。
/// 返回 `{"mode","key","account","has_auth"}`，非 CLI 产品或没有文件时给 Null。
fn cli_auth_info(app_id: &str, m: &Value) -> Value {
    if app_id != "codex" {
        return Value::Null;
    }
    let dir = m["data_dir"].as_str().unwrap_or("").trim();
    if dir.is_empty() {
        return Value::Null;
    }
    let f = std::path::Path::new(dir).join("auth.json");
    let txt = match std::fs::read_to_string(&f) {
        Ok(t) => t,
        Err(_) => return json!({ "has_auth": false }),
    };
    let v: Value = match serde_json::from_str(&txt) {
        Ok(v) => v,
        Err(_) => return json!({ "has_auth": false }),
    };
    let mode = v["auth_mode"].as_str().unwrap_or("").to_string();
    let key = v["OPENAI_API_KEY"]
        .as_str()
        .map(|k| {
            let n = k.chars().count();
            if n <= 12 {
                "***".to_string()
            } else {
                let head: String = k.chars().take(7).collect();
                let tail: String = k.chars().skip(n - 4).collect();
                format!("{head}***{tail}")
            }
        })
        .unwrap_or_default();
    json!({ "has_auth": true, "mode": mode, "key": key })
}

fn pool_labels() -> Vec<String> {
    let cfg = crate::registry::load_config();
    let upstream = cfg["proxy"]["upstream"]
        .as_str()
        .unwrap_or("https://api.openai.com")
        .to_string();
    crate::proxy::pool_labels(&upstream)
}

#[cfg(test)]
mod tests {
    use super::exp_sort_key;

    /// 热路径实机探针（#[ignore]）：build_state 是前端每 4 秒 invoke 一次的那条路，
    /// 这里逐段实测它到底花在哪。跑法：
    /// cargo test live_probe_hot_path -- --ignored --nocapture
    /// 口径：先空跑一遍暖缓存，取第二次（缓存命中的日常口径）；快照类函数同理。
    #[test]
    #[ignore]
    fn live_probe_hot_path_timing() {
        let proxy = crate::proxy::Proxy::shared();
        let _ = super::build_state(&proxy); // 暖缓存
        for round in 1..=2 {
            let t = std::time::Instant::now();
            let st = super::build_state(&proxy);
            println!("[probe] build_state warm#{round} = {:?}", t.elapsed());
            if round == 2 {
                let t = std::time::Instant::now();
                let s = serde_json::to_string(&st).unwrap_or_default();
                println!("[probe]   serde to_string = {:?}（IPC 载荷 {} KB）", t.elapsed(), s.len() / 1024);
            }
        }
        let _ = crate::procs::snapshot_state();
        let t = std::time::Instant::now();
        let _ = crate::procs::snapshot_state();
        println!("[probe] snapshot_state warm（缓存命中+克隆）= {:?}", t.elapsed());
        let _ = crate::procs::snapshot();
        let t = std::time::Instant::now();
        let _ = crate::procs::snapshot();
        println!("[probe] snapshot warm = {:?}", t.elapsed());
        let _ = crate::registry::all_apps();
        let t = std::time::Instant::now();
        let _ = crate::registry::all_apps();
        println!("[probe] registry::all_apps warm = {:?}", t.elapsed());
        let _ = crate::settings::get();
        let t = std::time::Instant::now();
        let _ = crate::settings::get();
        println!("[probe] settings::get warm = {:?}", t.elapsed());
        let t = std::time::Instant::now();
        let _ = crate::registry::load_config();
        println!("[probe] load_config warm = {:?}", t.elapsed());
        let _ = crate::checkin::view();
        let t = std::time::Instant::now();
        let _ = crate::checkin::view();
        println!("[probe] checkin::view warm = {:?}", t.elapsed());
    }

    /// 同一天里"0 点刷新"的那笔必须排在 22:18 那笔前面：千问每日积分 00:00 就作废，
    /// WorkBuddy 的裂变包要到 22:18——两者都是"1 天后到期"，只按天数排会把先作废的压后。
    #[test]
    fn exp_sort_key_orders_same_day_by_time() {
        assert!(exp_sort_key("2026-10-19 00:00") < exp_sort_key("2026-10-19 22:18"));
    }

    /// 只给到日的按"那天整天还能用"处理（23:59），与 quota::expiry 同一口径
    #[test]
    fn exp_sort_key_pads_date_only() {
        assert_eq!(exp_sort_key("2026-10-19"), "2026-10-19 23:59");
        assert!(exp_sort_key("2026-10-19 22:18") < exp_sort_key("2026-10-19"));
    }

    /// 没给到期日的排最后，不许冒充"最近到期"
    #[test]
    fn exp_sort_key_puts_unknown_last() {
        assert!(exp_sort_key("2026-12-31") < exp_sort_key("未给出"));
        assert!(exp_sort_key("2026-12-31") < exp_sort_key(""));
    }

    /// 逐笔明细是**白名单重建**的：agenthub 取到的每个字段都得在这一层显式搬过来，
    /// 漏一个界面上就少一列，而数据明明在。2026-11-17 用户报「MiniMax 原本显示的
    /// 到账时间没了」就是这个——`granted_on` 在档案里、UI 里也画，中间这一层丢了。
    ///
    /// 这条测试钉住"取数层的字段清单 ⊆ 重建层的字段清单"，以后再加字段能当场发现。
    #[test]
    fn every_item_field_survives_the_whitelist_rebuild() {
        // 取数层（agenthub）会给逐笔带上的字段
        let upstream = [
            "label", "pool", "detail", "left", "total", "used", "used_est", "unit", "expires_on",
            "granted_on", "granted_est", "granted_src", "resource_id",
            "voided", "from_ledger", "last_seen", "expires_manual", "expires_est",
            "expires_vendor", "pid", "iid", "orig", "renamed", "spec", "used_derived",
        ];
        let src = include_str!("state.rs");
        // 只取 items.push(json!({...})) 那一段（重建白名单）
        let start = src
            .find("items.push(json!({")
            .expect("找不到逐笔重建那一处");
        // 切到这一段自己的结尾 `}));`，别按固定字节数切 4000：这段里全是中文注释，
        // 加几行就可能把边界落进某个汉字中间，测试会以 "not a char boundary" 自己 panic
        let end = src[start..]
            .find("}));")
            .map(|i| start + i + 4)
            .unwrap_or(src.len());
        let seg = &src[start..end];
        for k in upstream {
            assert!(
                seg.contains(&format!("\"{k}\"")),
                "逐笔重建漏了字段 {k}：取数层给了、这一层没搬，界面上就少这一列"
            );
        }
    }
}
