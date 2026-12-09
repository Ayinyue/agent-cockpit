// 每日签到与领积分。
//
// 分工：查状态和领取的报文由各产品的 Rust reader 解析；
// 这一层只做三件事——把结果缓存住给界面画、把「领取」限制在明确入口、按天与时间窗
// 决定后台要不要自己动。
//
// 领取是**写操作**：只有界面上点过「立刻签到」，或者这家开了自动签到且今天还没跑过，
// 才会真发那条请求。厂商侧的当日名额领回来是没有的，所以这里宁可少跑一次。
use crate::registry;
use crate::settings;
use tauri_plugin_notification::NotificationExt;
use serde_json::{json, Value};
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 支持签到的产品目录。**只用来在"一次都还没查到过"时先把表格的行画出来**——
/// 列表（产品 / 操作 / 自动领 / 提醒）本身是纯 UI，没有任何理由等六家接口。
/// 产品名与顺序以本表为准；新增产品时同步补 Rust reader 与回归测试。
pub const CATALOG: &[(&str, &str)] = &[
    ("workbuddy", "WorkBuddy"),
    ("workbuddy-activity", "WorkBuddy 活跃地图"),
    ("workbuddy-travel", "WorkBuddy 旅行猫"),
    ("workbuddy-intl", "WorkBuddy 国际版"),
    ("trae-cn", "Trae CN"),
    ("minimax", "MiniMax Code"),
    ("astudio", "AStudio"),
    // 每天 500 积分；当天登录过桌面客户端的那笔有效期 7 天（本机 2026-11-05 实测）。
    // 2026-12-09 改版：状态读 office/v3/setting_info 的 daily_point_claim；
    // 领取要在客户端点按钮 + 过阿里云滑块（captcha_param），脚本替不了，
    // 所以这一家 auto 恒为 false，签到行给「去客户端领取」。
    ("raccoon", "商汤小浣熊"),
    ("qoder-cn", "Qoder CN"),
    ("qoder", "Qoder"),
    // 每天 200 额度（周一翻倍），连签 30 天约 8800。领取＝POST /alice/ug/campaign/landing/checkin，
    // 纯 cookie 鉴权、无签名，**服务端自带幂等**（重复请求回 idempotent:true），重试安全。
    // 只有累计口径（progress.total_amount），没有剩余额度接口。见 doubao_checkin。
    ("doubao", "豆包"),
    // 豆包工作（DoubaoWork）：与「豆包」是两套安装、但同一个 doubao.com 账号与同一个活动，
    // 登录态取自 {LOCALAPPDATA}\DoubaoWork。领取走**客户端桥**（外部裸调一律
    // code=710010702，只有客户端自己的运行时有资格发），见 clientbridge 与 doubao_checkin。
    // 归属：local_quota::store_for("doubaowork") = Some("doubaowork")。
    ("doubaowork", "豆包工作"),
    // CodeArts（华为云码道）：每天 100 积分、当日有效。走华为云策略中心，
    // 凭据是客户端 secretStorage 里那份 IAM 临时凭据（同机整机一份，不按账号拆）。
    // 见 codearts 的 Rust 实现。
    ("codearts", "CodeArts"),
];

/// 哪几家能**按账号各查一次**。判据是两条都成立：
///   ① 这个产品在这台机器上每个号都留着自己那份登录态（驾驶舱保管箱里的登录包）；
///   ② Rust 账号级 reader 支持用这个号的登录态读取（qoder 系给 profile，
///      WorkBuddy 系给 auth 文件）。
/// 其余几家（Trae CN / MiniMax / AStudio）的登录态是**整机一份**、写死在某个固定路径，
/// 换号必然覆盖掉前一个——硬拆只会给出一个看起来像真的、其实是当前登录号的假答案，
/// 所以宁可只给产品级一行，也不摆一排串号的假账号行。
pub const PER_ACCOUNT: &[&str] = &["qoder", "qoder-cn", "workbuddy", "workbuddy-intl"];

/// 隐藏账号那一行写着什么。隐藏（她 2026-11-12 要的"暂时不想用了，先灰掉"）＝
/// 不查状态、不自动签到、不计入统计；档案目录和登录包一概不动，恢复即回来。
const HIDDEN_NOTE: &str = "已隐藏：不查状态、不自动签到、不计入统计；点「恢复」就回来";
const RESTORE_NOTE: &str = "已恢复：下一轮刷新会读回这个号自己的状态";

/// 最近一次查到的状态（整份数组）。界面每 4 秒刷新，绝不能每次都去发六条网络请求，
/// 所以只在这里存一份，靠 stale() 决定什么时候重新查。
static CACHE: Mutex<Option<Value>> = Mutex::new(None);

/// 缓存还没建起来时用的回落快照（落盘的"上次结果"或静态目录），带 15 秒 TTL
static FALLBACK: Mutex<Option<(f64, Value)>> = Mutex::new(None);
/// 上一次后端读取的失败原因。界面用它显示一条全局提示，
/// 而不是让每一行都孤零零地报“读不到”。
static LAST_ERROR: Mutex<Option<String>> = Mutex::new(None);

pub fn last_error() -> Option<String> {
    LAST_ERROR.lock().ok().and_then(|g| g.clone())
}

fn set_last_error(msg: Option<String>) {
    if let Ok(mut g) = LAST_ERROR.lock() {
        *g = msg;
    }
}
static LEDGER_WRITE: Mutex<()> = Mutex::new(());
static CLAIM_WRITE: Mutex<()> = Mutex::new(());

/// 后台签到全量刷新锁。用 Drop 释放，确保 refresh() panic 时不会把
/// BUSY 永久留在 true，否则之后所有「刷新状态」都会静默失效。
static REFRESH_BUSY: AtomicBool = AtomicBool::new(false);
struct RefreshBusyGuard;
impl RefreshBusyGuard {
    fn acquire() -> Option<Self> {
        if REFRESH_BUSY.swap(true, Ordering::SeqCst) { None } else { Some(Self) }
    }
}
impl Drop for RefreshBusyGuard {
    fn drop(&mut self) {
        REFRESH_BUSY.store(false, Ordering::SeqCst);
    }
}

fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// 本机时刻 HH:MM:SS。日志条目的 `at` 只有日期（按天去重、按天筛都靠它），
/// 「几点几分领的」记在旁边这个 `at_time` 里——她 2026-11-06 要看精确时间；
/// 老条目没有这一栏，界面回落成只显示日期。
fn now_hms() -> String {
    chrono::Local::now().format("%H:%M:%S").to_string()
}

/// 整数就不带小数点（30 而不是 30.0），跟界面上其它积分读数同一套写法
fn num_text(v: f64) -> String {
    if v.fract().abs() < 1e-9 {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

fn state_path() -> std::path::PathBuf {
    registry::base_dir().join("checkin.json")
}

fn load_state() -> Value {
    let v = fs::read_to_string(state_path())
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .unwrap_or_else(|| json!({}));
    let mut o = match v.as_object() {
        Some(o) => o.clone(),
        None => serde_json::Map::new(),
    };
    for (k, d) in [("done", json!({})), ("log", json!([])), ("pending", json!({})),
        ("arrived", json!([])), ("expired", json!([])), ("auto_fails", json!({}))] {
        if !o.contains_key(k) { o.insert(k.into(), d); }
    }
    let mut state = Value::Object(o);
    normalize_legacy_workbuddy(&mut state);
    backfill_log_times(&mut state);
    state
}

fn normalize_legacy_workbuddy(st: &mut Value) {
    let pending = st["pending"].as_object().cloned().unwrap_or_default();
    for (key, entry) in pending {
        if key == "workbuddy-intl" || key.starts_with("workbuddy-intl|") {
            if !st["unassigned_pending"].is_object() { st["unassigned_pending"] = json!({}); }
            st["unassigned_pending"][&key] = entry;
            st["pending"].as_object_mut().map(|o| o.remove(&key));
        }
    }
    for (list, message) in [("log", "message"), ("arrived", "text")] {
        let rows = st[list].as_array().cloned().unwrap_or_default();
        let mut kept = Vec::new();
        for row in &rows {
            let anonymous = row["store"] == "workbuddy-intl"
                && row["account"].as_str().unwrap_or("").is_empty();
            let text = row[message].as_str().unwrap_or("");
            let arrival_body = text.split_once('」').map(|(_, tail)| tail);
            let duplicate = anonymous && text.contains("到账的 30 积分")
                && arrival_body.is_some() && rows.iter().any(|other|
                    other["store"] == row["store"] && other["at"] == row["at"]
                    && !other["account"].as_str().unwrap_or("").is_empty()
                    && other[message].as_str().and_then(|s| s.split_once('」').map(|(_, t)| t)) == arrival_body);
            if !duplicate {
                let mut entry = row.clone();
                if anonymous { entry["account"] = json!("历史记录（未记录账号）"); }
                kept.push(entry);
            }
        }
        st[list] = json!(kept);
    }
}

/// 一次性回填：2026-11-06 之前写的日志条目只有日期（`at`），精确时刻从未落盘。
/// 能救的只有三个真实来源，按可信度依次：
///   ① 回填条目自己的消息里嵌着厂商到账时间戳（「…」2026-10-30 07:10:38 到账的 30 积分）；
///   ② pending 里还留着的 since——领取发起的那一刻；
///   ③ arrived 里还留着的 at——检测到到账的那一刻（列表只留 20 条，能对上得很少）。
/// 三个来源都对不上的（绝大多数旧条目）本地只剩日期，那就继续只有日期——
/// 凭空编一个时刻比没有更糟。已有 at_time 的新条目一律不动。
fn backfill_log_times(st: &mut Value) {
    let pend = st["pending"].as_object().cloned().unwrap_or_default();
    let unassigned = st["unassigned_pending"].as_object().cloned().unwrap_or_default();
    let arrived = st["arrived"].as_array().cloned().unwrap_or_default();
    let rows = match st["log"].as_array_mut() {
        Some(r) => r,
        None => return,
    };
    for row in rows.iter_mut() {
        if row.get("at_time").is_some() { continue; }
        let store = row["store"].as_str().unwrap_or("");
        let account = row["account"].as_str().unwrap_or("");
        let at = row["at"].as_str().unwrap_or("");
        let mut hit: Option<String> = None;
        // ① 厂商时间戳：格式「{label}」{YYYY-MM-DD HH:MM:SS} 到账的 30 积分。
        //   「最近一笔于 {ts} 到账」那种消息里的时间戳是上一笔的，不是这一条的，不认。
        let msg = row["message"].as_str().unwrap_or("");
        if let Some(i) = msg.find("到账的 30 积分") {
            if let Some(ts) = i.checked_sub(20).and_then(|s| msg.get(s..i - 1)) {
                if is_stamp(ts) && msg[..i - 20].ends_with('」') {
                    hit = Some(ts[11..19].to_string());
                }
            }
        }
        // ② pending.since：领取发起的时刻。只认真正领到/在等的条目——
        //   失败的重试行不该被钉上后来成功那一笔的时刻。
        //   账号行的键是 store@账号，产品行是 store；国际版的键带 |今天，
        //   其他家不带（日期在值的 today 里）；产品级国际版的旧键被
        //   normalize_legacy_workbuddy 挪进了 unassigned_pending。
        if hit.is_none() && !at.is_empty() {
            let real = row["claimed"].as_bool().unwrap_or(false)
                || row["settling"].as_bool().unwrap_or(false)
                || row["already"].as_bool().unwrap_or(false);
            if real {
                let mut keys: Vec<String> = Vec::new();
                if account.is_empty() {
                    keys.push(format!("{store}|{at}"));
                    keys.push(store.to_string());
                } else {
                    keys.push(format!("{store}@{account}|{at}"));
                    keys.push(format!("{store}@{account}"));
                }
                for k in keys {
                    if let Some(e) = pend.get(&k).or_else(|| unassigned.get(&k)) {
                        if k.contains('|') || e["today"].as_str() == Some(at) {
                            hit = e["since"].as_f64().map(epoch_hms);
                            break;
                        }
                    }
                }
            }
        }
        // ③ arrived.at：检测到到账的那一刻
        if hit.is_none() && !at.is_empty() {
            let mut m = arrived.iter().filter(|a| {
                a["store"].as_str() == Some(store)
                    && a["account"].as_str().unwrap_or("") == account
                    && a["log_date"].as_str() == Some(at)
            });
            if let (Some(a), None) = (m.next(), m.next()) {
                hit = a["at"].as_f64().map(epoch_hms);
            }
        }
        if let Some(t) = hit { row["at_time"] = json!(t); }
    }
}

/// "YYYY-MM-DD HH:MM:SS" 的 19 位定长校验（只看骨架，不验日期真伪）
fn is_stamp(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 19
        && b[4] == b'-' && b[7] == b'-' && b[10] == b' '
        && b[13] == b':' && b[16] == b':'
        && b.iter().enumerate().all(|(i, c)| matches!(i, 4 | 7 | 10 | 13 | 16) || c.is_ascii_digit())
}

/// 纪元秒 → 本机 HH:MM:SS。和 now_hms() 同一套写法，只是时刻从哪来不同
fn epoch_hms(secs: f64) -> String {
    chrono::DateTime::from_timestamp(secs as i64, 0)
        .map(|d| d.with_timezone(&chrono::Local).format("%H:%M:%S").to_string())
        .unwrap_or_default()
}

fn rename_ledger_account(st: &mut Value, store: &str, from: &str, to: &str) {
    let old = format!("{store}@{from}");
    let new = format!("{store}@{to}");
    for field in ["done", "pending"] {
        let map = st[field].as_object().cloned().unwrap_or_default();
        for (key, mut value) in map {
            if key == old || key.starts_with(&format!("{old}|")) {
                let new_key = format!("{new}{}", &key[old.len()..]);
                if value.is_object() {
                    if let Some(label) = value["label"].as_str() {
                        value["label"] = json!(label.replace(&format!(" · {from}"), &format!(" · {to}")));
                    }
                }
                st[field].as_object_mut().map(|o| { o.remove(&key); o.insert(new_key, value); });
            }
        }
    }
    for field in ["log", "arrived"] {
        if let Some(rows) = st[field].as_array_mut() {
            for row in rows {
                if row["store"] == store && row["account"] == from {
                    row["account"] = json!(to);
                    for key in ["label", "message", "text", "id"] {
                        if let Some(s) = row[key].as_str() {
                            row[key] = json!(s.replace(&format!(" · {from}"), &format!(" · {to}"))
                                .replace(&old, &new));
                        }
                    }
                }
            }
        }
    }
    // Cached rows carry the old action key; rebuild them after renaming.
    st.as_object_mut().map(|o| o.remove("last"));
}

pub fn rename_account(app: &str, from: &str, to: &str) {
    let Some(store) = crate::local_quota::store_for(app) else { return; };
    let _guard = LEDGER_WRITE.lock().unwrap();
    let mut st = load_state();
    rename_ledger_account(&mut st, store, from, to);
    save_state(&st);
    *CACHE.lock().unwrap() = None;
    *FALLBACK.lock().unwrap() = None;
    if let Ok(mut wants) = WANT.lock() {
        for row in wants.iter_mut() {
            if row["store"] == store && row["account"] == from { row["account"] = json!(to); }
        }
    }
}

/// 交给界面那份：`last` 是"上次查到的整份结果"，只给后端自己用来先把表格画出来，
/// 没必要跟着每 4 秒一轮的状态报文来回传。
fn public_state(st: &Value) -> Value {
    let mut s = st.clone();
    if let Some(o) = s.as_object_mut() {
        o.remove("last");
    }
    s
}

fn save_state(v: &Value) {
    let p = state_path();
    if let Some(dir) = p.parent() {
        let _ = fs::create_dir_all(dir);
    }
    // 先写临时文件再改名：签到记录被半截读走，下一轮就会以为今天还没跑过
    let tmp = p.with_extension("json.tmp");
    if let Ok(s) = serde_json::to_string_pretty(v) {
        if fs::write(&tmp, s).is_ok() {
            let _ = fs::rename(&tmp, &p);
        }
    }
}

/// 缓存还新不新。查一次要打六家接口，给 5 分钟；手动点「刷新」走 refresh() 不看这个。
pub fn stale() -> bool {
    let g = CACHE.lock().unwrap();
    match &*g {
        None => true,
        Some(v) => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            let at = v["fetched_at"].as_f64().unwrap_or(0.0);
            now - at > 300.0
        }
    }
}

/// 全量刷新后，Qoder 产品行尽量用 Rust 只读状态覆盖；失败保留原产品行。
/// 只覆盖产品级行，不改账号级行，也不触发 claim。
fn replace_product_row(items: &mut Value, store: &str, row: Value) {
    let Some(arr) = items.as_array_mut() else { return };
    let pos = arr.iter().position(|it| {
        it["product"].as_str() == Some(store)
            && it["scope"].as_str().unwrap_or("product") == "product"
    });
    if let Some(pos) = pos {
        arr[pos] = row;
    }
}

fn prefer_rust_qoder(items: &mut Value) {
    for store in ["qoder-cn", "qoder"] {
        if let Ok(row) = crate::qoder_checkin::status(store, None) {
            replace_product_row(items, store, row);
        }
    }
}

/// 全量刷新后，WorkBuddy 三个产品级行（主签到/活跃地图/旅行猫）尽量用 Rust 只读状态
/// 覆盖；任一失败保留原产品行。账号级行不在此处覆盖。
fn prefer_rust_workbuddy(items: &mut Value) {
    for (store, row) in [
        ("workbuddy", crate::workbuddy_checkin::signin_status()),
        ("workbuddy-activity", crate::workbuddy_checkin::activity_status()),
        ("workbuddy-travel", crate::workbuddy_checkin::travel_status()),
    ] {
        if let Ok(row) = row {
            replace_product_row(items, store, row);
        }
    }
}

/// 逐产品只读状态：直接调用各产品的 Rust reader，失败如实返回。
/// 账号级由 `account_items`/`refresh_one` 的 Rust reader 处理。
fn rust_product_row(store: &str) -> Result<Value, String> {
    match store {
        "raccoon" => crate::raccoon_quota::status(None),
        "minimax" => crate::minimax_quota::status(None),
        "astudio" => crate::astudio_quota::status(None),
        // CodeArts 的 IAM 临时凭据约两小时就失效，只有客户端开着才会续期（实测启动 4 秒
        // 写回）。她 2026-12-09：**只看状态时不要自动拉起**，等到领取/自动签到才开客户端。
        // 过期时给一行「可领」的占位，claim 路径再走 codearts_with_renew。
        "codearts" => match crate::codearts::status(None) {
            Ok(row) => Ok(row),
            Err(e) if is_expired_login(&e) => Ok(codearts_expired_row(&e)),
            Err(e) => Err(e),
        },
        "doubao" => crate::doubao_checkin::status(None),
        "doubaowork" => crate::doubao_checkin::status_for(None, true),
        "trae-cn" => crate::trae_checkin::status(None),
        "workbuddy-intl" => crate::workbuddy_checkin::intl_signin_status(),
        "workbuddy" => crate::workbuddy_checkin::signin_status(),
        "workbuddy-travel" => crate::workbuddy_checkin::travel_status(),
        "workbuddy-activity" => crate::workbuddy_checkin::activity_status(),
        "qoder" | "qoder-cn" => crate::qoder_checkin::status(store, None),
        _ => Err(format!("{store} 没有 Rust 状态实现")),
    }
}

fn product_error_row(store: &str, name: &str, error: String) -> Value {
    json!({
        "product": store, "name": name, "scope": "product", "pending": false,
        "supported": true, "auto": false, "activity_on": true,
        "signed_today": false, "claimable": false,
        "app": crate::local_quota::app_for_store(store).unwrap_or(store),
        "error": error,
    })
}

/// CodeArts 的 IAM 临时凭据过期时，状态查询**不拉起客户端**（她 2026-12-09：
/// 只是看签到页不该弹 IDE）。但这一行仍是「可领」：领取动作本身会续期并重试，
/// 自动签到到点也会走 claim，于是"自动打开、自动签到"只在真正要领时才发生。
fn codearts_expired_row(error: &str) -> Value {
    json!({
        "product": "codearts", "name": "CodeArts", "scope": "product", "pending": false,
        "supported": true, "auto": true, "activity_on": true,
        "signed_today": false, "claimable": true,
        "reward": 100, "unit": "CREDIT", "streak": null, "expires_on": "",
        "source": "", "auth_from": "",
        "expired_login": true,
        "note": format!(
            "IAM 临时凭据过期（{error}）。查看状态不会拉起客户端；点「领取」或到点自动签到时，才会打开 CodeArts 续期并重试"
        ),
        "words": {"done": "今日已领", "go": "续期后领取", "act": "自动续期并领取", "wait": "还没登录"},
    })
}

pub fn refresh() -> Value {
    set_last_error(None);
    let now = now_secs();
    let mut items = Value::Array(CATALOG.iter().filter_map(|(store, name)| {
        match rust_product_row(store) {
            Ok(mut row) => {
                if row.get("product").is_none() { row["product"] = json!(store); }
                if row.get("name").is_none() { row["name"] = json!(name); }
                Some(row)
            }
            // 产品级不可用时错误如实留在该行；账号级由 expand_accounts 使用 Rust reader。
            Err(e) => Some(product_error_row(store, name, e)),
        }
    }).collect());
    {
            // 产品行后面挂上各账号自己的行（只有"登录态按账号各存一份、且存了不止一个号"
            // 的产品才挂）。这一步是几次额外的 Rust 账号级读取，所以只在这一条后台路径上做，
            // 界面那 4 秒一轮读的是缓存。
            let expanded = expand_accounts(items);
            let mut items = Value::Array(filter_items(
                expanded.as_array().cloned().unwrap_or_default(),
                &store_visible,
            ));
            // 「没找到登录态 <路径>」先改写成「未登录」再往下走：后面那几步（国际版活跃判定、
            // 外部签到认领）都不该把"没登过"当错误看
            soften_missing_login(&mut items);
            let _guard = LEDGER_WRITE.lock().unwrap();
            let mut st = load_state();
            apply_workbuddy_statuses(&mut items, &st);
            record_external_signins(&items, &mut st);
            // 手动补记写在账本里，回灌到列表状态（可领→已签），否则补记了界面也不翻
            apply_ledger_done(&mut items, &st);
            // 这一轮查过哪些家：refresh_due(25) 才不会又给它们各起一个子进程
            if let Some(arr) = items.as_array() {
                for it in arr.iter() {
                    let store = it["product"].as_str().unwrap_or("");
                    let acct = if per_account(store) { it["account"].as_str().unwrap_or("") } else { "" };
                    note_queried(store, acct);
                }
            }
            // 把这次的结果落盘：下次刚开机、后台第一轮还没跑完时，界面就能拿它先把
            // 整张表画出来（产品名、备注、操作列都在里面），不用干等六家接口。
            let mut persisted = st.clone();
            persisted["last"] = json!({ "items": items, "fetched_at": now });
            save_state(&persisted);
            let v = json!({ "ok": true, "items": items, "fetched_at": now, "state": public_state(&st) });
            *CACHE.lock().unwrap() = Some(v.clone());
            v
    }
}

/// 国际版账单只有到账时间，没有活跃日期。今天"用过没有"有两个来源：
/// ① agenthub 读桌面端自己的会话库（按 user_id）——她在客户端自己聊过就认得出来；
/// ② 驾驶舱自己发过的那句（done 记账，或今天挂进 pending 的那条）。
/// 到账归属仍只按次日结算惯例推测；不能拿今早的到账堵住今天的活跃。
fn apply_workbuddy_status(item: &mut Value, st: &Value) {
    if item["product"].as_str() != Some("workbuddy-intl") || item.get("error").is_some() {
        return;
    }
    // 隐藏的号不套"今天已活跃"：它的状态列写的是「已隐藏」，不该在背后被改成已签；
    // 名下账号全藏起来的产品行同理（它代表的就是那个被藏起来的号）
    if item["hidden"].as_bool() == Some(true) || item["all_hidden"].as_bool() == Some(true) {
        return;
    }
    let today = item["today"].as_str().unwrap_or("").to_string();
    if today.is_empty() { return; }
    let account = item["ledger_account"].as_str().unwrap_or_else(||
        if item["scope"].as_str() == Some("account") { item["account"].as_str().unwrap_or("") } else { "" });
    let key = if account.is_empty() { "workbuddy-intl".to_string() }
              else { format!("workbuddy-intl@{account}") };
    // pending 里今天这一条同样说明"已经发过"：done 是明文的键值账，账号卡改名、
    // 或者文件被别的产品整段覆盖时会丢；pending 的键自带当天日期，比 done 更难丢。
    // 她 2026-11-03："点过一轮发一句对话了，还让我重新发"——丢的正是这个键。
    let pend_key = format!("{key}|{today}");
    let done_today = st["done"][&key].as_str() == Some(today.as_str())
        || st["pending"].get(&pend_key).map(|v| v.is_object()).unwrap_or(false)
        || item["signed_today"].as_bool() == Some(true);
    if !done_today { return; }
    let inferred = item["inferred_today_arrival"].as_bool() == Some(true);
    let at = item["activity_at"].as_str().unwrap_or("").to_string();
    let note = item["note"].as_str().unwrap_or("").to_string();
    item["signed_today"] = json!(true);
    item["claimable"] = json!(false);
    item["words"]["done"] = json!(if inferred { "已活跃·推测到账" } else { "今天已活跃" });
    item["words"]["done_act"] = json!("今天已用过");
    item["note"] = json!(if at.is_empty() {
        // 本地会话库里没这条（多半是驾驶舱自己用命令行发的那句），得说清是谁发的
        format!("驾驶舱今天已经替你发过一句对话，今天的积分{}；{note}",
            if inferred { "有推测属于今天的到账记录，归属未经厂商确认" }
            else { "尚未发现到账记录" })
    } else {
        note
    });
}

fn apply_workbuddy_statuses(items: &mut Value, st: &Value) {
    if let Some(arr) = items.as_array_mut() {
        for item in arr { apply_workbuddy_status(item, st); }
    }
}

/// 今天这一天（store+账号）有没有一笔"已经到手"的签到：驾驶舱自己领的
/// （claimed / already / settling）或已经记过的外部签到。外部签到的自动检测
/// 和手动补记都靠它去重，同一天同一家最多记一笔。
fn log_hit_today(st: &Value, store: &str, account: &str, today: &str) -> bool {
    st["log"].as_array().map(|rows| rows.iter().any(|x| {
        x["store"].as_str() == Some(store)
            && x["account"].as_str().unwrap_or("") == account
            && x["at"].as_str() == Some(today)
            && (x["claimed"].as_bool().unwrap_or(false)
                || x["already"].as_bool().unwrap_or(false)
                || x["settling"].as_bool().unwrap_or(false)
                || x["source"].as_str() == Some("external"))
    })).unwrap_or(false)
}

fn append_external(st: &mut Value, store: &str, account: &str, today: &str, message: &str) {
    let mut log = st["log"].as_array().cloned().unwrap_or_default();
    log.push(json!({
        "at": today, "at_time": now_hms(), "store": store, "account": account,
        "source": "external", "message": message,
    }));
    if log.len() > 2000 {
        log.drain(0..log.len() - 2000);
    }
    st["log"] = json!(log);
}

/// 补记一条「官方客户端手动签到」。她在官方客户端里自己签的（国际版是当天在
/// 客户端里用过），驾驶舱日志里没有这一笔——补上并标注来源，翻日志时才分得清
/// 哪次是驾驶舱签的、哪次是自己签的。同时把当天记成 done：名额已经在手，
/// 自动领不该再发一次。
pub fn record_external(store: &str, account: &str) -> Value {
    if store.is_empty() {
        return json!({ "ok": false, "msg": "没说要补记哪一家" });
    }
    // 按账号各记各的产品，产品行上没说是哪个号——按当前登录身份落到它名下，
    // 与 claim() 解析当前账号用同一套逻辑，键才对得上
    let resolved;
    let account = if per_account(store) && account.is_empty() {
        let app = crate::local_quota::app_for_store(store).unwrap_or(store);
        match crate::authpack::live_identity(app)
            .and_then(|(a, u)| crate::authpack::card_for_login(app, &a, &u)) {
            Some(n) => { resolved = n; resolved.as_str() }
            None => return json!({ "ok": false,
                "msg": "读不出当前登录的账号：先在客户端登它一次，或在账号那一行上补记" }),
        }
    } else { account };
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let key = if account.is_empty() { store.to_string() } else { format!("{store}@{account}") };
    let _guard = LEDGER_WRITE.lock().unwrap();
    let mut st = load_state();
    if st["done"][&key].as_str() == Some(today.as_str())
        || log_hit_today(&st, store, account, &today) {
        return json!({ "ok": true, "already": true,
            "message": "今天已经记过了：驾驶舱领过，或外部签到已有记录" });
    }
    append_external(&mut st, store, account, &today, "官方客户端手动签到（非驾驶舱领取）");
    st["done"].as_object_mut().map(|o| { o.insert(key, json!(today)); });
    save_state(&st);
    *CACHE.lock().unwrap() = None;
    json!({ "ok": true, "message": format!("已补记 {today} 的外部签到") })
}

/// 刷新时顺带认领外部签到：状态读出来今天已签、但这天既不是驾驶舱经手的
/// （done / pending / 日志都没有），就把这笔按"官方客户端"补进日志。她在客户端
/// 里自己签的（含国际版当天在客户端里聊过）从此也有台账，当天也不会再被自动领
/// 重复处理。旅行猫的派出/领取两步都由驾驶舱管，不在此列。
fn record_external_signins(items: &Value, st: &mut Value) {
    let Some(arr) = items.as_array() else { return };
    let mut seen: Vec<String> = Vec::new();
    for it in arr {
        if it["signed_today"].as_bool() != Some(true) { continue; }
        if !it["error"].is_null() || it["mode"].as_str() == Some("travel") { continue; }
        // 隐藏的号不认领外部签到：它今天本来就没打算签，替它记一笔等于凭空多一条"已签"
        if it["hidden"].as_bool() == Some(true) { continue; }
        let today = match it["today"].as_str() {
            Some(t) if !t.is_empty() => t.to_string(),
            _ => continue,
        };
        let store = it["product"].as_str().unwrap_or("").to_string();
        if store.is_empty() { continue; }
        let account = it["account"].as_str().unwrap_or("").to_string();
        let key = if account.is_empty() { store.clone() } else { format!("{store}@{account}") };
        // 产品行与它名下账号行可能报到同一个号：同一天同一账号只记一笔
        if seen.iter().any(|k| k == &key) { continue; }
        seen.push(key.clone());
        if st["done"][&key].as_str() == Some(today.as_str()) { continue; }
        let pend_key = format!("{key}|{today}");
        if st["pending"].get(&key).map(|v| v.is_object()).unwrap_or(false)
            || st["pending"].get(&pend_key).map(|v| v.is_object()).unwrap_or(false) {
            continue;
        }
        if log_hit_today(st, &store, &account, &today) { continue; }
        append_external(st, &store, &account, &today,
            "官方客户端已签到（驾驶舱读状态时检测到，非驾驶舱领取）");
        st["done"].as_object_mut().map(|o| { o.insert(key, json!(today)); });
    }
}

/// 手动补记（外部签到）落在账本里，而列表状态来自各家查询结果——两边必须对齐：
/// 账本说今天 done 的行一律按"已签"画（可领→不可领），否则就出现
/// "明明补记了、主界面和账号卡还写着可领"。
fn apply_ledger_done(items: &mut Value, st: &Value) {
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let Some(arr) = items.as_array_mut() else { return };
    for it in arr {
        let store = it["product"].as_str().unwrap_or("");
        if store.is_empty() { continue; }
        let acct = if per_account(store) { it["account"].as_str().unwrap_or("") } else { "" };
        let key = if acct.is_empty() { store.to_string() } else { format!("{store}@{acct}") };
        let done = st["done"][&key].as_str() == Some(today.as_str())
            || log_hit_today(st, store, acct, &today);
        if !done { continue; }
        it["signed_today"] = json!(true);
        it["claimable"] = json!(false);
        it["state"] = json!("done");
        it["note"] = json!("今天已在官方客户端签到（手动补记）");
        if let Some(w) = it["words"].as_object_mut() {
            w.insert("done".into(), json!("今天已领"));
        }
    }
}

/// 产品级结果 → 产品行 + 它的账号行。产品行标 `scope: "product"`，账号行标 `scope: "account"`，
/// 界面据此决定画不画那条缩进子行。
fn expand_accounts(items: Value) -> Value {
    let arr = match items.as_array() {
        Some(a) => a.clone(),
        None => return items,
    };
    let mut out: Vec<Value> = Vec::new();
    for it in arr {
        let store = it["product"].as_str().unwrap_or("").to_string();
        let mut prod = it.clone();
        if per_account(&store) {
            if let Some(app_id) = crate::local_quota::app_for_store(&store) {
                if let Some(card) = crate::authpack::card_for_login(app_id,
                    it["account"].as_str().unwrap_or(""),
                    it["user_id"].as_str().unwrap_or("")) {
                    prod["ledger_account"] = json!(card);
                }
            }
        }
        if let Some(o) = prod.as_object_mut() {
            o.insert("scope".into(), json!("product"));
            // 界面要 app id 才能拉起客户端（store 名跟 app id 不是一回事）
            if let Some(app_id) = crate::local_quota::app_for_store(&store) {
                o.insert("app".into(), json!(app_id));
            }
        }
        // 名下账号卡全被隐藏了：这一行也就没有可签的号了（它签的正是"本机现在登着的那个号"，
        // 而那也是被隐藏的其中一个）。标记出来，界面上把它按灰色画、自动签到跳过它。
        let kids: Vec<Value> = if store.is_empty() {
            Vec::new()
        } else {
            crate::local_quota::app_for_store(&store)
                .map(|app_id| account_items(app_id, &store))
                .unwrap_or_default()
        };
        if all_accounts_hidden(&kids) {
            prod["all_hidden"] = json!(true);
        }
        out.push(prod);
        out.extend(kids);
    }
    json!(out)
}

/// 这一组账号行是不是"全都被隐藏了"。没有账号行不算——那家只有产品级一行。
/// `shared` 那几行（整机一份登录态的产品，如 Trae CN / MiniMax）不参与判定：它们本来
/// 就只是"切到该号"的入口，藏不藏都不影响产品级的领取。
fn all_accounts_hidden(rows: &[Value]) -> bool {
    let own: Vec<&Value> = rows.iter().filter(|r| r["shared"].as_bool() != Some(true)).collect();
    !own.is_empty() && own.iter().all(|r| r["hidden"].as_bool() == Some(true))
}

/// 后端返回的"没找到登录态 <长路径>"算不算"没登录"。
/// 各家原话不一样（没找到…登录态/登录令牌/登录档案/登录凭据/登录数据、没在这台机器登录过），
/// 但都落在"这台机器还没登过"这一件事上——它不是故障，是缺一步登录。
/// 临时凭据过期（CodeArts 的 IAM 凭据、各家 token 都会这样）——重新登录一次就好，
/// 不是厂商拒绝。按「没登录」处理：状态列写未登录、不占自动签到的失败次数。
/// 否则每 5 分钟撞一次，5 次后当天不再自动重试，用户看到的就是「自动签到坏了」。
fn is_expired_login(e: &str) -> bool {
    e.contains("过期")
        && (e.contains("凭据") || e.contains("登录") || e.contains("令牌")
            || e.contains("token") || e.contains("Token"))
}

/// CodeArts 的临时凭据过期时自动拉起客户端续期。
/// 实测：启动后约 4 秒客户端就把新的 `.enc` 写回；这里最多等 18 秒。
/// 两分钟内只尝试一次，避免刷新列表时反复把 IDE 提到前台、或反复干等。
static CODEARTS_RENEW: Mutex<Option<Instant>> = Mutex::new(None);
#[cfg(test)]
static TEST_RENEWS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn codearts_renew() {
    // 单测里不真去开 IDE/不真等 18 秒，只记一次“该续期了”
    #[cfg(test)]
    {
        TEST_RENEWS.fetch_add(1, Ordering::SeqCst);
        return;
    }
    #[cfg(not(test))]
    codearts_renew_real();
}

#[cfg(not(test))]
fn codearts_renew_real() {
    {
        let mut last = CODEARTS_RENEW.lock().unwrap_or_else(|e| e.into_inner());
        if last.map_or(false, |t| t.elapsed() < Duration::from_secs(120)) {
            return;
        }
        *last = Some(Instant::now());
    }
    if let Some(app) = registry::app_def("codearts") {
        let snap = crate::procs::snapshot_fresh();
        let exe = registry::exe_name(&app).to_lowercase();
        // 已经在跑就不重复起（重复起只会把窗口抢到前台）；它自己的 refreshTimer 会换凭据，
        // 这里照样等文件更新即可。
        if crate::procs::program_pids(&exe, &snap).is_empty() {
            if let Some(path) = registry::resolve_exe(&app) {
                let _ = crate::procs::launch_default_app(&app, &path);
            }
        }
    }
    for _ in 0..18 {
        std::thread::sleep(Duration::from_secs(1));
        if crate::codearts::session_at(None).is_ok() {
            break;
        }
    }
}

/// 先照常调用；只有「临时凭据过期」才拉起客户端续期，然后原动作重试一次。
/// 别的错误（网络、厂商拒绝）原样返回，不能因为一次超时就反复折腾客户端。
fn codearts_with_renew<T, F: FnMut() -> Result<T, String>>(mut f: F) -> Result<T, String> {
    match f() {
        Err(e) if is_expired_login(&e) => {
            codearts_renew();
            f()
        }
        other => other,
    }
}

fn is_missing_login(e: &str) -> bool {
    if e.contains("没找到") && e.contains("登录") {
        return true;
    }
    e.contains("还没在这台机器登录过")
        || e.contains("没在这台机器登录过")
        || e.contains("从没登录过")
        || e.contains("还没登录")
        || is_expired_login(e)
}

/// 把"没找到登录态 <路径>"改写成「未登录」，而不是一行红字。
/// 她 2026-11-12：账号都还没登进去，签到页却横着一条红字带绝对路径——那是"缺一步登录"，
/// 不是出错。改完：状态列写「今天还没登录」、动作给「登录并领取」，原始路径收进问号里。
fn soften_missing_login(items: &mut Value) {
    if let Some(arr) = items.as_array_mut() {
        for it in arr.iter_mut() {
            soften_item(it);
        }
    }
}

/// 单条的那一份（refresh_one / 单行重查也走同一条判断）
fn soften_item(it: &mut Value) {
    let raw = it["error"].as_str().unwrap_or("").to_string();
    if !is_missing_login(&raw) {
        return;
    }
    let expired = is_expired_login(&raw);
    if let Some(o) = it.as_object_mut() {
        o.remove("error");
        o.insert("need_login".into(), json!(true));
        // 跟 need_login 分开记：need_login 也用在"今天还没在客户端用过"，
        // 这一条才是"这台机器上压根没登过"——状态列直接写「未登录」
        o.insert("not_logged_in".into(), json!(true));
        if expired {
            o.insert("expired_login".into(), json!(true));
        }
        o.insert("signed_today".into(), Value::Null);
        o.insert("claimable".into(), json!(false));
        o.insert("note".into(), json!(if expired {
            format!(
                "临时凭据过期了（登录本身还在）。打开 CodeArts 客户端一次就会自动续期，\
                 一般不用重新登录；打开后点这一行「刷新状态」就行，不用手动反复点。\n（它报的原话：{raw}）"
            )
        } else {
            format!(
                "这台机器上还没有这个号的登录态。登进去之后就能查状态、领今天这份。\n（它找的是：{raw}）"
            )
        }));
    }
}

/// 点「刷新状态」的那一下：**立刻回快照，后台去问各家**。
///
/// 以前这里是同步跑完一整轮（`refresh()` 直接返回）。本机实测一轮 4~51 秒——
/// 51 秒那种是被 TLS 握手停等拖的（每次网络调用先白等 15 秒才降级），而这一整轮
/// 期间 service_action 全程持有全局 CMD_LOCK：她点完「刷新状态」再去点换号/读额度，
/// 那些动作全在这把锁后面排队，于是出现"10 分钟前的操作现在才反应过来"
/// （2026-11-05 她报的）。真正要等结果的只有按钮那一句提示，而结果本来就有
/// 4 秒一轮的 state 带回来。同一时间只放一轮：BUSY 挡住重复点。
pub fn refresh_async() -> Value {
    spawn_refresh();
    let mut out = snapshot();
    if let Some(o) = out.as_object_mut() {
        o.insert("refreshing".into(), json!(true));
    }
    out
}

/// 后台刷一次；同一时间只放行一个。
fn spawn_refresh() {
    let Some(guard) = RefreshBusyGuard::acquire() else { return; };
    let spawned = std::thread::Builder::new()
        .name("checkin-refresh".into())
        .spawn(move || {
            let _guard = guard;
            let _ = refresh();
        });
    if let Err(e) = spawned {
        set_last_error(Some(format!("签到后台刷新线程启动失败：{e}")));
    }
}

/// 界面进来时**立刻**给一份（缓存，或上次落盘的那份），过期就叫后台去刷——
/// 绝不在这儿等六家接口。以前这里是同步 refresh()：进一次页面要等十几秒到一分钟，
/// 整页只剩一句"正在问各家今天的状态…"，而列表本身根本不需要等（2026-10-15 她指出来的）。
pub fn view() -> Value {
    // 记一笔"签到页刚有人看"：后台 5min 全量刷新的闸门据此放行（见 full_refresh_wanted）
    if let Ok(mut g) = last_view().lock() {
        *g = Some(now_secs());
    }
    let mut out = snapshot();
    if stale() {
        spawn_refresh();
        if let Some(o) = out.as_object_mut() {
            o.insert("refreshing".into(), json!(true));
        }
    }
    out
}

static LAST_VIEW: std::sync::OnceLock<Mutex<Option<f64>>> = std::sync::OnceLock::new();
fn last_view() -> &'static Mutex<Option<f64>> {
    LAST_VIEW.get_or_init(|| Mutex::new(None))
}

/// 签到页最近 `secs` 秒内有没有人看过（view() 即信号，前端开签到页会 invoke 它）。
fn viewed_recently(secs: f64) -> bool {
    last_view()
        .lock()
        .ok()
        .and_then(|g| *g)
        .map(|t| now_secs() - t < secs)
        .unwrap_or(false)
}

/// 后台 5min 全量刷新要不要跑：自动签到开着，或签到页 10 分钟内有人看。
/// 全关且没人看时跳过——省下一次 Python 六家全查 + 状态整读整写（心跳审计 #5）。
/// 不看页也不刷新时，真正要数据的人一进页面 view() 就会走 stale 补刷，不受影响。
pub fn full_refresh_wanted() -> bool {
    let st = crate::settings::get();
    let c = &st["checkin"];
    if c["enabled"].as_bool().unwrap_or(false) {
        return true;
    }
    viewed_recently(600.0)
}

/// 一次都没查到过时的占位行：把产品名先摆出来，状态列由界面写"查询中"。
fn catalog_items() -> Vec<Value> {
    catalog_items_for(&store_visible)
}

fn catalog_items_for(visible: &dyn Fn(&str) -> bool) -> Vec<Value> {
    CATALOG
        .iter()
        .filter(|(p, _)| visible(p))
        .map(|(p, n)| {
            json!({
                "product": p, "name": n, "pending": true, "supported": true,
                "scope": "product",
                // 占位行也要带 app id：这一行的「登录并领取」全靠它拉客户端
                "app": crate::local_quota::app_for_store(p).unwrap_or(p),
                "auto": false, "activity_on": true, "signed_today": false, "claimable": false,
            })
        })
        .collect()
}

/// 签到行的可见性只看两条磁盘事实：**本机装没装**、**名下有没有账号卡**。
///
/// 刻意不跟侧栏共用 `registry::worth_showing`：那条判据里有一条"家目录里有 projects/
/// 就算还在用"（留给 CLI 内核型产品），而客户端卸了之后家目录常常还留着——
/// workbuddy-intl 就是 `~/.workbuddy-ai/projects` 还在、`WorkBuddyAI.exe` 已经没了
/// （2026-11-25 实测）。侧栏为这种残留留一格是原设计，但签到页再摆一行只会让人
/// 以为今天还能领：没装就没有可签的登录态，点了也只会得到"还没登录"。
fn visible_when(installed: bool, has_card: bool) -> bool {
    installed || has_card
}

/// 签到页只摆本机真的装了、或名下已经有账号卡的产品。
/// WorkBuddy 的活跃地图/旅行猫不是独立安装，跟着 workbuddy 走。
pub(crate) fn store_visible(store: &str) -> bool {
    // CATALOG 的键本身就是 app id（只有活跃地图/旅行猫是挂在 workbuddy 下的子活动）。
    // 先走 local_quota::app_for_store 是为了兼容 traework-cn→trae-cn 这种不同名的，
    // 认不出再拿 store 名本身当 app id——否则只接了签到、没接额度直读的产品
    // （比如 codearts）会永远不显示。
    let app_id = match store {
        "workbuddy-activity" | "workbuddy-travel" => "workbuddy".to_string(),
        other => match crate::local_quota::app_for_store(other) {
            Some(id) => id.to_string(),
            None => other.to_string(),
        },
    };
    let Some(a) = crate::registry::app_def(&app_id) else {
        return false;
    };
    let installed = crate::registry::resolve_exe(&a).is_some();
    // exe-overrides.json 也走 resolve_exe，所以"用户在设置里指了自定义路径"一样算装了
    let has_card = std::fs::read_dir(crate::registry::instances_dir(&app_id))
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .any(|e| e.path().extension().map(|x| x == "json").unwrap_or(false))
        })
        .unwrap_or(false);
    visible_when(installed, has_card)
}

pub(crate) const INTL_REMINDER: &str = "请在 WorkBuddy 国际版官方客户端手动发起任务";

/// 国际版不是签到：只提醒本人去客户端使用，既不给自动领，也不允许驾驶舱代领。
fn apply_reminder_policy(item: &mut Value) {
    if item["product"] == "workbuddy-intl" {
        item["auto"] = json!(false);
        item["claimable"] = json!(false);
    }
}

/// 产品行按可见性过滤；账号行跟着它的 parent 走。
pub(crate) fn filter_items(items: Vec<Value>, visible: &dyn Fn(&str) -> bool) -> Vec<Value> {
    items
        .into_iter()
        .filter(|it| {
            let store = it["product"].as_str().unwrap_or("");
            if visible(store) {
                return true;
            }
            let parent = it["parent"].as_str().unwrap_or("");
            !parent.is_empty() && visible(parent)
        })
        .map(|mut item| {
            apply_reminder_policy(&mut item);
            item
        })
        .collect()
}

/// 这个 store 能不能按账号各查一次（登录包登记 + agenthub 认得出这个入口）
pub fn per_account(store: &str) -> bool {
    PER_ACCOUNT.contains(&store)
        && crate::local_quota::app_for_store(store)
            .map(crate::registry::per_account_login)
            .unwrap_or(false)
}

/// 把某个账号自己的登录态铺成临时档案目录，然后让 agenthub 只拿它去查/领。
/// 返回铺好的临时目录；调用方用完必须 drop_profile。
fn stage(app_id: &str, store: &str, name: &str) -> Result<std::path::PathBuf, String> {
    let dir = crate::authpack::materialize(app_id, name)?;
    // WorkBuddy 系的登录态不在档案目录里（写死在 %LOCALAPPDATA%\CodeBuddyExtension\…），
    // 所以铺出来的是"一个文件"，得用 --auth-file 指过去；Qoder 系铺的是整个档案目录，
    // 走 --profile（那边要读 Local State 拿主密钥才解得开 auth.v1.dat）。
    let _ = store;
    Ok(dir)
}

/// 这个账号的登录包铺出来后，该用哪个参数交给账号级 reader
fn stage_arg(app_id: &str, store: &str, dir: &std::path::Path) -> (String, String) {
    if store.starts_with("workbuddy") {
        let leaf = crate::registry::auth_pack_files(app_id)
            .first()
            .and_then(|f| f.rsplit(['/', '\\']).next())
            .unwrap_or("auth.info");
        (
            "--auth-file".into(),
            dir.join(leaf).to_string_lossy().into_owned(),
        )
    } else {
        ("--profile".into(), dir.to_string_lossy().into_owned())
    }
}

/// 一个产品名下的账号行。**通用**：只要这个产品在驾驶舱里有 ≥2 张账号卡就展开，
/// 跟"读不读得到它自己的登录态"无关——
///   · 读得到（登录态按账号各存一份，见 PER_ACCOUNT）：这一行就是那个号自己的签到状态；
///   · 读不到（整机一份登录态，如 Trae CN / MiniMax / AStudio）：这一行只摆账号名，
///     标 `shared`，动作给「切到该号」——仍然是"通用管理"，只是不假装读到了数。
///
/// 她 2026-10-17 原话："这个下拉菜单不是只有 QoderCN 需要，如果有其他 Agent 有了其他账号
/// 也是需要的，我要的是通用管理。" 所以展开的判据从"这家能不能按账号读"改成"这家有没有多账号"。
///
/// 读得到的那几行，每个号各做一次 Rust 账号级读取（冷启约两三秒），所以只在后台刷新里跑。
/// 按账号查失败时摆的那一行。查询失败不许让整行消失——
/// 她看到的是"二号不见了"，真相只是这一次没读到（2026-10-20 agenthub 少参数时踩过）。
fn account_row_unreadable(app_id: &str, store: &str, name: &str, why: &str) -> Value {
    json!({
        "scope": "account", "account": name, "name": name,
        "product": store, "parent": store, "app": app_id,
        "pending": false, "unreadable": true,
        "supported": true, "auto": false, "activity_on": true,
        "signed_today": Value::Null, "claimable": false,
        "note": format!(
            "这个号自己的状态这次没读到：{why}。点这一行最右边的 ↻ 重试；一直失败就先去客户端登它一次"
        ),
    })
}

/// 账号级只读：直接把铺好的 profile/auth 文件交给 Rust reader，不再调 Python。
fn rust_account_status(store: &str, value: &str) -> Result<Value, String> {
    let path = std::path::Path::new(value);
    match store {
        "qoder" | "qoder-cn" => crate::qoder_checkin::status(store, Some(value)),
        "workbuddy" => crate::workbuddy_checkin::signin_status_at(Some(path)),
        "workbuddy-intl" => crate::workbuddy_checkin::intl_signin_status_at(Some(path)),
        _ => Err(format!("{store} 没有账号级 Rust 读取器")),
    }
}

/// 账号级领取：profile 目录 / auth 文件由调用方铺好，Rust 直接读取。
fn rust_account_claim(store: &str, value: &str) -> Result<Value, String> {
    let row = match store {
        "qoder" | "qoder-cn" => crate::qoder_checkin::claim_at(store, Some(value), None)?,
        "workbuddy" => crate::workbuddy_checkin::claim_at_file(std::path::Path::new(value))?,
        _ => return Err(format!("{store} 没有账号级 Rust 领取器")),
    };
    Ok(json!([row]))
}

fn rust_product_claim(store: &str) -> Result<Value, String> {
    let row = match store {
        "qoder" | "qoder-cn" => crate::qoder_checkin::claim_at(store, None, None)?,
        "workbuddy" => crate::workbuddy_checkin::claim_at()?,
        "workbuddy-intl" => crate::workbuddy_checkin::activity_claim_intl()?,
        "workbuddy-travel" => crate::workbuddy_checkin::travel_action()?,
        "workbuddy-activity" => crate::workbuddy_checkin::activity_claim()?,
        "trae-cn" => crate::trae_checkin::claim_at(None)?,
        "minimax" => crate::minimax_quota::claim_at(None)?,
        "astudio" => crate::astudio_quota::claim_at(None)?,
        "raccoon" => crate::raccoon_quota::claim_at(None)?,
        "codearts" => codearts_with_renew(|| crate::codearts::claim_at(None))?,
        "doubao" => crate::doubao_checkin::claim_at(None)?,
        _ => return Err(format!("{store} 没有 Rust 领取器")),
    };
    Ok(json!([row]))
}

pub fn account_items(app_id: &str, store: &str) -> Vec<Value> {
    let insts = crate::registry::load_instances(app_id);
    // 每张卡带一个「隐藏」标记：隐藏的号这次不查（一次账号级读取两三秒），
    // 但仍然摆一行出来——界面上它默认淡出，点「显示已隐藏」就能看见并恢复。
    // 判据是签到自己的清单（`hidden_accounts`），不是账号卡的 hidden：
    // 藏账号卡时会联动把这里也写进去，反过来藏签到行不影响账号卡。
    let st = load_state();
    let cards: Vec<(String, bool)> = insts
        .iter()
        .filter_map(|m| {
            let n = m["name"].as_str()?.to_string();
            if n.is_empty() {
                return None;
            }
            Some((n.clone(), account_hidden(&st, store, &n)))
        })
        .collect();
    // 一个号的产品不展开：产品级那一行就是它，再挂一条同名子行只是重复
    if cards.len() < 2 {
        return Vec::new();
    }
    let readable = per_account(store);
    let mut out = Vec::new();
    for (name, hidden) in cards {
        if hidden {
            out.push(json!({
                "scope": "account", "account": name, "name": name,
                "product": store, "parent": store, "app": app_id,
                "hidden": true, "pending": false,
                "supported": true, "auto": false, "activity_on": true,
                "signed_today": Value::Null, "claimable": false,
                "note": HIDDEN_NOTE,
            }));
            continue;
        }
        // 读不到独立登录态 / 这个号还没存过登录包：摆一行占位，不再逐个起读取器
        if !readable || crate::authpack::stored(app_id, &name).is_none() {
            out.push(json!({
                "scope": "account", "account": name, "name": name,
                "product": store, "parent": store, "app": app_id,
                "shared": true, "pending": false,
                "supported": true, "auto": false, "activity_on": true,
                "signed_today": Value::Null, "claimable": false,
                "note": if readable {
                    "这个号还没存过登录态：先在客户端登它一次，之后就能按账号查"
                } else {
                    "这个产品的登录态是整机一份，换号会覆盖前一个；签到状态要在切到该号之后才读得到"
                },
            }));
            continue;
        }
        let dir = match stage(app_id, store, &name) {
            Ok(d) => d,
            Err(e) => {
                out.push(account_row_unreadable(app_id, store, &name, &e));
                continue;
            }
        };
        let (_flag, val) = stage_arg(app_id, store, &dir);
        let r = rust_account_status(store, &val);
        crate::authpack::drop_profile(&dir);
        let item = match r {
            Ok(v) => v.as_array().and_then(|a| a.first().cloned()),
            Err(e) => {
                out.push(account_row_unreadable(app_id, store, &name, &e));
                continue;
            }
        };
        let mut it = match item {
            Some(i) => i,
            None => {
                out.push(account_row_unreadable(
                    app_id, store, &name, "账号级读取没有返回这个号的结果",
                ));
                continue;
            }
        };
        if let Some(o) = it.as_object_mut() {
            o.insert("scope".into(), json!("account"));
            o.insert("account".into(), json!(name));
            o.insert("product".into(), json!(store));
            // 账号行的标题就是账号名（读取器报的 name 是产品名，那一层已经由父行说过了）
            o.insert("name".into(), json!(name));
            o.insert("parent".into(), json!(store));
            // 界面要 app id 才能拉起客户端：store 名跟 app id 不是一回事（Trae 两边叫 trae-cn / traework-cn）
            o.insert("app".into(), json!(app_id));
        }
        out.push(it);
    }
    out
}

/// 「签到页单独隐藏」这份清单（`hidden_accounts`）的键：`store@name`。
/// 它跟账号卡的 `hidden` 是两层：藏账号卡是总开关（连带这里），藏签到行只影响签到自己。
fn hidden_key(store: &str, name: &str) -> String {
    format!("{store}@{name}")
}

fn hidden_list(st: &Value) -> Vec<String> {
    st["hidden_accounts"]
        .as_array()
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default()
}

/// 这个号的签到行是不是被藏着（读的是独立清单，不看账号卡）。
fn account_hidden(st: &Value, store: &str, name: &str) -> bool {
    let key = hidden_key(store, name);
    hidden_list(st).iter().any(|k| k == &key)
}

/// 往清单里加/删一条，返回有没有变化（没变化就不用回写）。
fn set_hidden_key(st: &mut Value, store: &str, name: &str, hide: bool) -> bool {
    let key = hidden_key(store, name);
    let mut list = hidden_list(st);
    let has = list.iter().any(|k| k == &key);
    if hide == has {
        return false;
    }
    if hide {
        list.push(key);
    } else {
        list.retain(|k| k != &key);
    }
    st["hidden_accounts"] = json!(list);
    true
}

/// 把「隐藏」标记写到 items 里属于某个账号的那一行上（缓存与落盘快照共用）。
/// 隐藏时顺手把这一行的状态清成"没查到"：留着旧的「今天可领」会让一键领取/合计把它们算进去。
/// 返回有没有找到这一行——找不到说明缓存里本来就没展开它。
fn mark_hidden(items: &mut Value, store: &str, name: &str, hide: bool) -> bool {
    let arr = match items.as_array_mut() {
        Some(a) => a,
        None => return false,
    };
    let mut found = false;
    for it in arr.iter_mut() {
        if it["scope"].as_str() != Some("account")
            || it["product"].as_str() != Some(store)
            || it["account"].as_str() != Some(name)
        {
            continue;
        }
        found = true;
        if let Some(o) = it.as_object_mut() {
            if hide {
                o.insert("hidden".into(), json!(true));
                o.insert("pending".into(), json!(false));
                o.insert("signed_today".into(), Value::Null);
                o.insert("claimable".into(), json!(false));
                o.insert("note".into(), json!(HIDDEN_NOTE));
            } else {
                o.remove("hidden");
                // 恢复后状态要重新问一次，先写"查询中"而不是沿用隐藏前的旧数
                o.insert("pending".into(), json!(true));
                o.insert("note".into(), json!(RESTORE_NOTE));
            }
        }
    }
    found
}

/// 名下账号卡全被隐藏时给产品行补 `all_hidden`，有可见账号行时把它摘掉。
/// 界面按它决定这一行还画不画"1/2 已签"，自动签到按它决定跳不跳。
fn sync_all_hidden(items: &mut Value) {
    let arr = match items.as_array_mut() {
        Some(a) => a,
        None => return,
    };
    // (产品, 它的账号行是否全隐藏)。先算完再改，避免一边遍历一边借可变引用
    let mut verdict: Vec<(String, bool)> = Vec::new();
    let stores: Vec<String> = arr
        .iter()
        .filter(|it| it["scope"].as_str() != Some("account"))
        .filter_map(|it| it["product"].as_str().map(String::from))
        .collect();
    for s in stores {
        let rows: Vec<&Value> = arr
            .iter()
            .filter(|it| it["scope"].as_str() == Some("account") && it["product"].as_str() == Some(s.as_str()))
            .collect();
        // 只按"自己有登录态的账号行"判（shared 那几行只是切号入口，不参与）
        let own: Vec<&&Value> = rows.iter().filter(|r| r["shared"].as_bool() != Some(true)).collect();
        let all_hidden = !own.is_empty()
            && own.iter().all(|r| r["hidden"].as_bool() == Some(true));
        verdict.push((s, all_hidden));
    }
    for it in arr.iter_mut() {
        if it["scope"].as_str() == Some("account") {
            continue;
        }
        let store = it["product"].as_str().unwrap_or("").to_string();
        let hidden = verdict
            .iter()
            .find(|(s, _)| *s == store)
            .map(|(_, h)| *h)
            .unwrap_or(false);
        if let Some(o) = it.as_object_mut() {
            if hidden {
                o.insert("all_hidden".into(), json!(true));
            } else {
                o.remove("all_hidden");
            }
        }
    }
}

/// 隐藏 / 恢复一个账号（她 2026-11-12）。只写驾驶舱自己的账号卡记录：
/// 隐藏的号不查状态、不自动签到、不计入统计，签到页里默认淡出成灰色；
/// 档案目录、登录包、换号记录一概不动，所以随时能原地恢复。
/// 缓存与落盘快照一起改，界面下一次轮询就是新样子，不必等一轮网络。
/// 把「签到隐藏」同步到三处：`hidden_accounts` 清单（刷新后仍然生效）、内存缓存、落盘快照。
/// 清单是唯一的事实来源——账号行重建时读它，所以重启/换轮都还在。
fn sync_checkin_hidden(store: &str, name: &str, hide: bool) {
    if store.is_empty() {
        return;
    }
    {
        let mut g = CACHE.lock().unwrap();
        if let Some(v) = g.as_mut() {
            if v.get("items").map(|x| x.is_array()).unwrap_or(false)
                && mark_hidden(&mut v["items"], store, name, hide)
            {
                sync_all_hidden(&mut v["items"]);
            }
        }
    }
    {
        let _guard = LEDGER_WRITE.lock().unwrap();
        let mut st = load_state();
        // 这份清单才是"刷新后仍然生效"的那一份：account_items 重建账号行时读它
        set_hidden_key(&mut st, store, name, hide);
        if st["last"].get("items").map(|x| x.is_array()).unwrap_or(false) {
            let mut last = st["last"].clone();
            if mark_hidden(&mut last["items"], store, name, hide) {
                sync_all_hidden(&mut last["items"]);
                st["last"] = last;
            }
        }
        save_state(&st);
    }
}

/// 隐藏 / 恢复一个账号的**签到行**（她 2026-11-12）。只写签到自己的清单：
/// 隐藏的号不查状态、不自动签到、不计入统计，签到页里默认淡出成灰色；
/// 账号库那张卡不受影响（她的原话：「其他的不会影响实例卡片」）。
pub fn set_account_hidden(app_id: &str, store: &str, name: &str, hide: bool) -> Value {
    if app_id.is_empty() || name.is_empty() || store.is_empty() {
        return json!({ "ok": false, "msg": "没说要隐藏哪个账号" });
    }
    // 整机一份登录态的产品（Trae CN / MiniMax / AStudio…）没有"这个号自己的签到"可言，
    // 藏掉账号行只会把换号入口一起藏了。真要让那家不签，关它的「自动领」就行。
    if !per_account(store) {
        return json!({ "ok": false,
            "msg": "这个产品的登录态是整机一份，藏账号没意义：要停就取消它那一行的「自动领」" });
    }
    if !hide
        && crate::registry::find_instance(app_id, name).is_some_and(|m| m["hidden"] == true)
    {
        return json!({"ok": false, "msg": "这张账号卡已隐藏，请先在账号库恢复它"});
    }
    sync_checkin_hidden(store, name, hide);
    json!({
        "ok": true, "hidden": hide,
        "msg": if hide {
            format!("「{name}」的签到已隐藏：不再查它的状态、不替它自动签到，也不计入统计；账号卡片照旧可用，随时可以恢复")
        } else {
            format!("「{name}」的签到已恢复：下一轮刷新会读回它自己的状态")
        },
    })
}

/// 账号卡页的隐藏 / 恢复（她 2026-12-01）。**账号卡隐藏是总开关**：
/// 藏起这张账号卡时，它的签到行与临期提醒也跟着藏；恢复时一起放回来。
/// 反过来不成立：在签到页单独藏一个号，账号库那张卡照旧摆着。
pub fn set_card_hidden(app_id: &str, name: &str, hide: bool) -> Value {
    if app_id.is_empty() || name.is_empty() {
        return json!({ "ok": false, "msg": "没说要隐藏哪个账号" });
    }
    if let Err(e) = crate::registry::set_instance_hidden(app_id, name, hide) {
        return json!({ "ok": false, "msg": e });
    }
    // 联动签到：把同一个号写进/移出签到清单（不在签到台账里的产品没有 store，自动跳过）。
    let store = crate::local_quota::store_for(app_id).unwrap_or("");
    sync_checkin_hidden(store, name, hide);
    json!({
        "ok": true, "hidden": hide,
        "msg": if hide {
            format!("「{name}」已隐藏：账号库页不再摆这张卡片，它的签到行与临期提醒也一并隐藏；随时可以恢复")
        } else {
            format!("「{name}」已恢复：账号卡、签到行与临期提醒都放回来了")
        },
    })
}

/// 只重查一家（或一个账号），把结果并进缓存，**不动其它行**。
/// 她 2026-10-17 要的：只签到了一个的时候自己点一次刷新，不要为了一行去问六家、等半天。
/// 每家最后一次被查询的时间（unix 秒）。用来决定"还没领的那几家"要不要单独复查。
static LAST_QUERY: std::sync::OnceLock<Mutex<std::collections::HashMap<String, u64>>> = std::sync::OnceLock::new();
fn last_query() -> &'static Mutex<std::collections::HashMap<String, u64>> {
    LAST_QUERY.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}
fn query_key(store: &str, acct: &str) -> String { format!("{store}@{acct}") }
/// 已有 now_secs()（f64 秒）在文件上方；这里用它的整数形式即可
fn query_now_secs() -> u64 { now_secs() as u64 }

/// 用户在客户端里手动签了、驾驶舱不知道——界面会一直显示"可领"。
/// 这里让**仍然 claimable** 的项超过 `max_age` 秒就单独刷一次（后台轻量，只查一家）。
pub fn refresh_due(max_age: u64) {
    let v = snapshot();
    let items = match v["items"].as_array() {
        Some(a) => a.clone(),
        None => return,
    };
    let now = query_now_secs();
    for it in items {
        if it["state"].as_str() != Some("claimable") { continue; }
        // 只跟 auto 开着的比；手动档由用户点"查询"主动刷，别替她轮询
        if it["auto"].as_bool() != Some(true) { continue; }
        let store = it["product"].as_str().unwrap_or("");
        let acct = it["account"].as_str().unwrap_or("");
        let key = query_key(store, acct);
        let due = {
            let g = match last_query().lock() { Ok(g) => g, Err(_) => continue };
            now.saturating_sub(*g.get(&key).unwrap_or(&0)) >= max_age
        };
        if !due { continue; }
        {
            if let Ok(mut g) = last_query().lock() { g.insert(key, now); }
        }
        let app_id = it["app"].as_str().unwrap_or("");
        refresh_one(store, if acct.is_empty() { None } else { Some((app_id, acct)) });
    }
}

/// 某家被查询过（全量或单家刷新都算），记下时间。
pub fn note_queried(store: &str, acct: &str) {
    if let Ok(mut g) = last_query().lock() {
        g.insert(query_key(store, acct), query_now_secs());
    }
}

pub fn refresh_one(store: &str, acct: Option<(&str, &str)>) -> Value {
    if store.is_empty() {
        return json!({ "ok": false, "msg": "没说要刷哪一家" });
    }
    let mut extra: Vec<String> = vec![store.to_string()];
    let mut staged: Option<std::path::PathBuf> = None;
    let mut staged_value: Option<String> = None;
    // 账号级要按它自己的登录包读；产品不支持按账号读时忽略 acct（否则会拿别人的号冒充）
    if let Some((app_id, name)) = acct {
        if per_account(store) {
            match stage(app_id, store, name) {
                Ok(d) => {
                    let (f, v) = stage_arg(app_id, store, &d);
                    extra.push(f);
                    extra.push(v.clone());
                    staged_value = Some(v);
                    staged = Some(d);
                }
                Err(e) => return json!({ "ok": false, "msg": e }),
            }
        }
    }
    // 账号级用铺出的 profile/auth；产品级用各产品 Rust 读取器。
    let r = if let Some(v) = staged_value.as_deref() {
        rust_account_status(store, v)
    } else {
        rust_product_row(store).map(|row| json!([row]))
    };
    if let Some(d) = staged {
        crate::authpack::drop_profile(&d);
    }
    let mut item = match r {
        Ok(v) => match v.as_array().and_then(|a| a.first().cloned()) {
            Some(i) => i,
            None => return json!({ "ok": false, "msg": "账号级读取没有返回结果" }),
        },
        Err(e) => return json!({ "ok": false, "msg": e }),
    };
    let acct_key = acct.map(|(_, n)| n).unwrap_or("");
    note_queried(store, acct_key);   // 查过了：超时未查的复查逻辑据此跳过这家
    let scope = if acct_key.is_empty() { "product" } else { "account" };
    if let Some(o) = item.as_object_mut() {
        o.insert("scope".into(), json!(scope));
        o.insert("product".into(), json!(store));
        if let Some((app_id, name)) = acct {
            o.insert("account".into(), json!(name));
            o.insert("name".into(), json!(name));
            o.insert("parent".into(), json!(store));
            o.insert("app".into(), json!(app_id));
        }
    }
    if acct.is_none() && per_account(store) {
        if let Some(app_id) = crate::local_quota::app_for_store(store) {
            if let Some(card) = crate::authpack::card_for_login(app_id,
                item["account"].as_str().unwrap_or(""), item["user_id"].as_str().unwrap_or("")) {
                item["ledger_account"] = json!(card);
            }
        }
    }
    soften_item(&mut item);
    // 状态只读一次：原先 apply_workbuddy_status / apply_ledger_done 各自整读+解析
    // 一遍 checkin.json（心跳审计 #8）
    let state_once = load_state();
    apply_workbuddy_status(&mut item, &state_once);
    apply_reminder_policy(&mut item);
    // 手动补记只写账本：这里也按账本把这一条翻成"已签"，否则单查完界面仍显示可领
    {
        let mut one = json!([item.clone()]);
        apply_ledger_done(&mut one, &state_once);
        item = one[0].take();
    }
    // 并进缓存：只换掉同一条，别的行原样留着。**不动 fetched_at**——
    // 那是"整张表最后一次查于"，动它会让别的行看起来也刚查过。
    {
        let mut g = CACHE.lock().unwrap();
        if let Some(v) = g.as_mut() {
            if let Some(arr) = v["items"].as_array_mut() {
                let hit = arr.iter().position(|x| {
                    x["product"].as_str() == Some(store)
                        && x["scope"].as_str().unwrap_or("product") == scope
                        && x["account"].as_str().unwrap_or("") == acct_key
                });
                match hit {
                    Some(i) => arr[i] = item.clone(),
                    None => arr.push(item.clone()),
                }
            }
        }
    }
    json!({ "ok": true, "item": item })
}

/// 领一家。返回 Rust 领取器那一条结果，并把缓存作废（领完状态必然变了）。
/// `acct` 给了就按那个账号领（先用它自己的登录包铺临时档案），否则照旧领"当前登着的号"。
/// 豆包工作客户端桥回执 → `cmd_checkin` 的数组行；Unavailable 返回 None 表示走普通回落。
fn bridge_receipt_from(outcome: crate::clientbridge::BridgeOutcome, store: &str) -> Option<Value> {
    match outcome {
        crate::clientbridge::BridgeOutcome::Claimed(v) => {
            let data = v.get("data").cloned().unwrap_or(json!({}));
            let checked = data["checked_in"].as_bool().unwrap_or(false);
            let idem = data["idempotent"].as_bool().unwrap_or(false);
            let reward = data["reward_amount"].as_i64().unwrap_or(0);
            Some(json!([{
                "product": store,
                "claimed": checked || idem,
                "already": idem && !checked,
                "verified": checked || idem,
                "settling": false,
                "reward": reward,
                "unit": "额度",
                "message": if checked || idem {
                    format!("已在豆包客户端里领到今天这份（{} 额度）", reward)
                } else {
                    "客户端回了结果但没标已签".to_string()
                },
                "error": serde_json::Value::Null,
                "today": chrono::Local::now().format("%Y-%m-%d").to_string(),
            }]))
        }
        crate::clientbridge::BridgeOutcome::Rejected(e) => Some(json!([{
            "product": store,
            "claimed": false,
            "already": false,
            "verified": false,
            "settling": false,
            "reward": 0,
            "unit": "额度",
            "message": "客户端桥已把签到请求送到服务端，但被服务端拒绝（豆包侧的问题，过段时间或更新客户端后再试）",
            "error": e,
            "today": chrono::Local::now().format("%Y-%m-%d").to_string(),
        }])),
        crate::clientbridge::BridgeOutcome::Unavailable => None,
    }
}

pub fn claim(store: &str, acct: Option<(&str, &str)>) -> Value {
    if store == "workbuddy-intl" {
        return json!({"ok": false, "msg": INTL_REMINDER, "result": {"error": INTL_REMINDER}});
    }
    let _claim_guard = CLAIM_WRITE.lock().unwrap();
    if store.is_empty() {
        return json!({ "ok": false, "msg": "没说要给哪家签到" });
    }
    // 只有"登录态按账号各存一份"的产品才按账号领。其余几家的 acct 是界面顺手带上的
    // （产品行的 account 字段是"本机现在登着的那个号"），照着它去铺登录包会直接报
    // "还没存过登录态"——AStudio 那次点「确认领取」就是这么失败的（2026-10-17）。
    let resolved;
    let acct = if matches!(store, "workbuddy" | "workbuddy-intl") && acct.is_none() {
        let app = crate::local_quota::app_for_store(store).unwrap_or(store);
        resolved = crate::authpack::live_identity(app)
            .and_then(|(a, u)| crate::authpack::card_for_login(app, &a, &u));
        match resolved.as_deref() {
            Some(name) => Some((app, name)),
            None => return json!({"ok": false, "result": {"error": "当前登录身份没有对应的账号卡片，未签到"}}),
        }
    } else { acct.filter(|_| per_account(store)) };
    // 被隐藏的号不签（她 2026-11-12）。账号行本来就不会给出领取按钮，这条防的是"从产品行
    // 绕过去"——产品行签的是本机现在登着的那个号，而它可能正是被藏起来的那一个。
    if let Some((_app, name)) = acct {
        if account_hidden(&load_state(), store, name) {
            return json!({"ok": false, "result": {
                "error": "这个号已隐藏：先在签到页把它「恢复」出来再签"}});
        }
    }
    if store == "workbuddy-intl" {
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        let key = format!("{store}@{}", acct.map(|(_, n)| n).unwrap_or(""));
        let state = load_state();
        if state["done"][&key].as_str() == Some(today.as_str()) {
            return json!({"ok": true, "result": {"already": true, "today": today,
                "message": "这个账号今天已活跃；到账进度按该账号单独追踪"}});
        }
    }
    let mut staged: Option<std::path::PathBuf> = None;
    let mut staged_value: Option<String> = None;
    let mut extra: Vec<String> = vec!["--claim".into(), store.to_string()];
    if let Some((app_id, name)) = acct {
        match stage(app_id, store, name) {
            Ok(d) => {
                let (flag, val) = stage_arg(app_id, store, &d);
                extra.push(flag);
                extra.push(val.clone());
                staged_value = Some(val);
                staged = Some(d);
            }
            Err(e) => return json!({ "ok": false, "result": { "error": e } }),
        }
    }
    // 账号级优先用铺出的 profile/auth 文件；产品级直接走各产品 Rust 领取器。
    let r = if store == "doubaowork" {
        bridge_receipt_from(crate::clientbridge::try_daily_checkin(), store)
            .map(Ok).unwrap_or_else(|| Err("豆包工作需要客户端桥，桥未响应".into()))
    } else if let Some(value) = staged_value.as_deref() {
        rust_account_claim(store, value)
    } else {
        rust_product_claim(store)
    };
    if let Some(d) = staged {
        crate::authpack::drop_profile(&d);
    }
    let item = match r {
        Ok(v) => v
            .as_array()
            .and_then(|a| a.first().cloned())
            .unwrap_or_else(|| json!({ "error": "领取器没有返回结果" })),
        Err(e) => json!({ "error": e }),
    };
    // 记「今天跑过没有」的键：产品级用 store，账号级用 store@账号——
    // 两个号各自有各自的当日名额，共用一个键会让先领的那个把另一个顶掉
    let key = match acct {
        Some((_, n)) => format!("{store}@{n}"),
        None => store.to_string(),
    };
    let today = item["today"].as_str().unwrap_or("").to_string();
    let got = item["claimed"].as_bool().unwrap_or(false) || item["already"].as_bool().unwrap_or(false);
    // 写操作已经做完、只是服务端还没结算（现在只有 WorkBuddy 国际版那 30 积分）。
    // 后端用 settling_final 标出这种"今天这一步已经走完了"：
    //   · 记 done —— 否则下一轮自动领会再发一遍对话；
    //   · 挂进 pending —— 后台每几分钟替她盯一次，到账了在操作提示区说一声。
    // 旅行猫那种"先派、到点再领"的 settling 不带这个标记，今天还有第二步要走。
    let settled = item["settling"].as_bool().unwrap_or(false)
        && item["settling_final"].as_bool().unwrap_or(false);
    let _guard = LEDGER_WRITE.lock().unwrap();
    let mut st = load_state();
    // 只有真领到了（或今天这份本来就已经在手）、且这家今天没有下一步了，才记"今天跑过"。
    // 以前是无条件记，于是 MiniMax 那种"服务端拒了但被解析成成功"的一次点击，
    // 会把这家钉成今天已完成——当天再怎么重试都不会发第二次，用户看到的就是
    // "点了半天没反应，底下还一直提示领到了"（2026-10-13）。
    if marks_done(got, settled, !today.is_empty(), item["next_action"].as_str()) {
        st["done"].as_object_mut().map(|o| {
            o.insert(key.clone(), json!(today));
        });
    }
    if settled && !today.is_empty() {
        note_settling(&mut st, &key, &item, &today);
    }
    let mut log = st["log"].as_array().cloned().unwrap_or_default();
    // 记下这一笔是哪个号领的。账号级领取取传进来的账号；产品级领取（没传账号）取
    // 领取回包里它实际操作的账号——不取的话日志里只剩一条光秃秃的「Qoder CN」,
    // 两个号各自领没领完全分不出来（2026-11-05 她圈出来的那两条）。
    let log_acct = acct
        .map(|(_, n)| n.to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            item["account"]
                .as_str()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_default();
    log.push(json!({
        "at": today, "at_time": now_hms(), "store": store,
        // 账号级领取记下是哪个号领的——日志里两家都写 "qoder-cn" 就分不出是谁了
        "account": log_acct,
        "claimed": item["claimed"].as_bool().unwrap_or(false),
        "already": item["already"].as_bool().unwrap_or(false),
        // 旅行猫那种"这一步做成了、奖励要等"的，日志得跟即时提示一样按中性画——
        // 只认 claimed 的话，派猫出门会被染成红色"没领成"（2026-10-23 她圈的这条）
        "settling": item["settling"].as_bool().unwrap_or(false),
        "verified": item["verified"],
        "message": item["message"], "credit": item["credit"], "error": item["error"],
        // 活跃地图那种"发一句对话"的，把用的模型也记下来——
        // 她 2026-10-17 问过"以后能用免费模型完成对话吗"，日志里能直接看出走的哪个档
        "model": item["model"],
    }));
    // 日志留最近 2000 条。她 2026-10-17："有时候我要查看很多天前的记录，能帮我保留吗"——
    // 一天十来条，2000 条够看一年；再长就没意义了（一年的签到记录也翻不完）。
    // 界面按天筛（今天 / 近 7 天 / 近 30 天 / 全部），不在这里压。
    if log.len() > 2000 {
        log.drain(0..log.len() - 2000);
    }
    st["log"] = json!(log);
    save_state(&st);
    *CACHE.lock().unwrap() = None;
    json!({ "ok": item["error"].is_null(), "result": item })
}

/// 领到了（或今天这份本来就在手）要不要把这家记成"今天跑完"。
/// 一般家领完即结束；旅行猫领完一趟后面可能还欠一步——跨天领（昨晚到、今早领）之后
/// 往往还欠一次「派出」。agenthub 在旅行猫的领取回包里带 next_action（depart/claim
/// = 还有下一步），有下一步就不能记 done，否则当天自动领被钉死，今天的派出名额
/// 白白作废（官方 records 里 10-14 缺的那一趟就是这么丢的）。
fn marks_done(got: bool, settled: bool, today_ok: bool, next_action: Option<&str>) -> bool {
    let more = matches!(next_action, Some("depart") | Some("claim"));
    (got || settled) && today_ok && !more
}

/// 登记一家「写操作已经做完、服务端还没结算到账」的（现在只有 WorkBuddy 国际版那 30 积分）。
/// 落盘而不是只放内存：她可能过一会儿就把驾驶舱关了再开，这份"还在等"必须跟得住。
fn note_settling(st: &mut Value, key: &str, item: &Value, today: &str) {
    let now = now_secs();
    // 键是 `store` 或 `store@账号`。到账提示要能一眼看出是哪个号，
    // 所以标题写成「产品 · 账号」——账号级那行的 item.name 已经被换成账号名了，别直接用它
    let (store, acct) = match key.split_once('@') {
        Some((s, n)) => (s, Some(n)),
        None => (key, None),
    };
    let prod = item["product"]
        .as_str()
        .and_then(|p| CATALOG.iter().find(|(k, _)| *k == p).map(|(_, n)| *n))
        .unwrap_or(store);
    let label = match acct {
        Some(n) => format!("{prod} · {n}"),
        None => prod.to_string(),
    };
    let expect = item["expect"].as_str().unwrap_or("今天这份积分").to_string();
    let pend = match st["pending"].as_object_mut() {
        Some(o) => o,
        None => return,
    };
    // 国际版不同活跃日分开追踪；其他产品保留既有键和 24 小时期限定。
    let intl = store == "workbuddy-intl";
    let pending_key = if intl { format!("{key}|{today}") } else { key.to_string() };
    pend.insert(
        pending_key,
        json!({
            "since": now, "today": today, "label": label, "expect": expect,
            "until": now + if intl { 172800.0 } else { 86400.0 },
        }),
    );
}

/// 等到账到期还没来：转成一条「已到期」记录，写清欠的是哪一天、盯到什么时候收手。
/// 以前到期就是从 pending 里删掉，界面一个字不留——厂商第 3 天才发的那笔，
/// 事后连「欠过哪天」都查不出来（2026-11-06 她问的正是这条）。
fn expired_record(key: &str, p: &Value, now: f64) -> Value {
    json!({
        "key": key, "today": p["today"], "label": p["label"], "expect": p["expect"],
        "since": p["since"], "deadline": p["until"], "dropped_at": now,
    })
}

/// 把到期的几条并进 `expired`：同一个键只留一条（多实例或重复轮询不该把同一天欠账记两遍），
/// 整表留最近 60 条（一天最多几笔，够翻两个多月）。
fn note_expired(st: &mut Value, expired: &[Value]) {
    if expired.is_empty() {
        return;
    }
    let mut list = st["expired"].as_array().cloned().unwrap_or_default();
    for e in expired {
        if !list.iter().any(|x| x["key"] == e["key"]) {
            list.push(e.clone());
        }
    }
    if list.len() > 60 {
        list.drain(0..list.len() - 60);
    }
    st["expired"] = json!(list);
}

/// 现在有没有在等的到账
pub fn has_pending() -> bool {
    !load_state()["pending"].as_object().map(|o| o.is_empty()).unwrap_or(true)
}

/// 待观察的那几家回来读一次：到账了就挪进 `arrived`（界面据此在操作提示区弹一条）。
/// 只看"今天这份到没到"，走各家自己的状态接口，不带 --claim——这一步是只读的。
pub fn check_arrivals() -> Vec<Value> {
    let st = load_state();
    let pend = match st["pending"].as_object() {
        Some(o) if !o.is_empty() => o.clone(),
        _ => return Vec::new(),
    };
    let now = now_secs();
    let mut arrived: Vec<Value> = Vec::new();
    let mut expired: Vec<Value> = Vec::new();
    let mut done: Vec<String> = Vec::new();
    for (key, p) in &pend {
        if p["until"].as_f64().unwrap_or(0.0) < now {
            expired.push(expired_record(key, p, now));
            done.push(key.clone());
            continue;
        }
        // 待观察的键可能是"账号级"的（store@账号）：那个号的到没到账得用它自己的
        // 登录包去看，拿当前登着的那个号去读就是串号
        let base_key = key.split_once('|').map(|(k, _)| k).unwrap_or(key.as_str());
        let (store, acct) = match base_key.split_once('@') {
            Some((s, n)) => (s.to_string(), Some(n.to_string())),
            None => (base_key.to_string(), None),
        };
        let app_id = crate::local_quota::app_for_store(&store).unwrap_or("");
        let staged = match (&acct, app_id.is_empty()) {
            (Some(n), false) => stage(app_id, &store, n).ok(),
            _ => None,
        };
        // 指定了账号但登录包铺不开时绝不能退回当前账号，避免串号。
        if acct.is_some() && staged.is_none() { continue; }
        let mut extra: Vec<String> = vec![store.clone()];
        if let Some(d) = &staged {
            let (f, v) = stage_arg(app_id, &store, d);
            extra.push(f);
            extra.push(v);
        }
        let staged_value = staged.as_ref().map(|d| stage_arg(app_id, &store, d).1);
        let r = if let Some(v) = staged_value.as_deref() {
            rust_account_status(&store, v)
        } else {
            rust_product_row(&store).map(|row| json!([row]))
        };
        let item = match r {
            Ok(v) => v
                .as_array()
                .and_then(|a| a.first().cloned())
                .unwrap_or_else(|| json!({})),
            Err(_) => {
                if let Some(d) = staged {
                    crate::authpack::drop_profile(&d);
                }
                continue; // 这一次没读到就下一轮再说，别把"待观察"当失败清掉
            }
        };
        if let Some(d) = staged {
            crate::authpack::drop_profile(&d);
        }
        let activity_date = p["today"].as_str().unwrap_or("");
        let inferred_arrival = if store == "workbuddy-intl" {
            item["bonus_entries"].as_array().and_then(|entries| entries.iter().find(|e|
                e["inferred_activity_date"].as_str() == Some(activity_date)))
        } else { None };
        if store == "workbuddy-intl" {
            if inferred_arrival.is_none() { continue; }
        } else if item["signed_today"].as_bool() != Some(true) { continue; }
        let label = p["label"].as_str().unwrap_or(key).to_string();
        let expect = p["expect"].as_str().unwrap_or("今天这份积分").to_string();
        let credit = item["reward"].as_f64();
        // 到账时刻：厂商流水带了完整时间戳（"2026-11-04 07:28:31"）就取它的时刻部分；
        // 没带（刚测到到账）才记现在。别拿检测时刻冒充到账时刻。
        let log_time = inferred_arrival
            .and_then(|entry| entry["arrived_at"].as_str())
            .and_then(|s| s.split_once(' ')).map(|(_, t)| t.trim().to_string())
            .filter(|t| t.contains(':') && t.len() <= 8)
            .unwrap_or_else(|| now_hms());
        arrived.push(json!({
            "id": format!("{key}-{}", p["today"].as_str().unwrap_or("")),
            "at": now, "store": store, "account": acct.clone().unwrap_or_default(),
            "log_date": inferred_arrival.and_then(|entry| entry["arrived_at"].as_str())
                .and_then(|date| date.get(..10)).unwrap_or(activity_date),
            "log_time": log_time,
            "label": label,
            "text": if let Some(entry) = inferred_arrival {
                format!("「{label}」{} 到账的 30 积分，按次日结算惯例推测属于 {activity_date} 的活跃；厂商未提供归属日期", entry["arrived_at"].as_str().unwrap_or(""))
            } else {
                format!("「{label}」的{expect}到账了{}", match credit { Some(c) => format!("（{} 积分）", num_text(c)), None => String::new() })
            },
        }));
        done.push(key.clone());
    }
    if arrived.is_empty() && done.is_empty() {
        return arrived;
    }
    let _guard = LEDGER_WRITE.lock().unwrap();
    let mut st = load_state();
    if let Some(o) = st["pending"].as_object_mut() {
        for k in &done {
            o.remove(k);
        }
    }
    let mut arr = st["arrived"].as_array().cloned().unwrap_or_default();
    arr.extend(arrived.iter().cloned());
    if arr.len() > 20 {
        arr.drain(0..arr.len() - 20);
    }
    st["arrived"] = json!(arr);
    note_expired(&mut st, &expired);
    let mut log = st["log"].as_array().cloned().unwrap_or_default();
    for entry in &arrived {
        // arrived 标记：日志筛选要分清「积分到账」和「已签未到」，两者都是 settling，
        // 靠翻消息文案猜会错；老条目没这栏，界面回落按文案认
        log.push(json!({ "at": entry["log_date"], "at_time": entry["log_time"], "store": entry["store"], "account": entry["account"],
            "settling": true, "arrived": true, "message": entry["text"] }));
    }
    if log.len() > 2000 { log.drain(0..log.len() - 2000); }
    st["log"] = json!(log);
    save_state(&st);
    arrived
}

/// 到账监测：每 4 分钟回来读一次，直到到账或超过 24 小时。
/// 单独一条线程，不挂在 auto_fetch 的间隔上——那个默认几十分钟一轮，
/// 而 30 积分凌晨三点多才到账，等到下一轮早就没意义了（2026-10-15 她报的正是这个）。
pub fn arrival_watch_loop(app: tauri::AppHandle) {
    loop {
        std::thread::sleep(std::time::Duration::from_secs(240));
        if !has_pending() {
            continue;
        }
        for n in check_arrivals() {
            let text = n["text"].as_str().unwrap_or("").to_string();
            if text.is_empty() {
                continue;
            }
            // 顺手发一条系统通知：她可能正把窗口收在托盘里
            let _ = app
                .notification()
                .builder()
                .title("Agent 驾驶舱")
                .body(text)
                .show();
        }
    }
}

/// 这一家今天该不该自动跑。判据全部摊开成一个纯函数，好测也好解释：
/// 总开关开着 → 这家单独开了 → 厂商说活动开着且今天能领 → 允许自动 →
/// 现在在时间窗内 → 今天还没为这家跑过。
pub fn should_run(
    cfg_enabled: bool,
    store_on: bool,
    item: &Value,
    hour: u32,
    from: u32,
    to: u32,
    done_today: bool,
) -> bool {
    cfg_enabled
        && store_on
        && item["auto"].as_bool().unwrap_or(false)
        && item["claimable"].as_bool().unwrap_or(false)
        && item["activity_on"].as_bool().unwrap_or(false)
        && !done_today
        && hour >= from
        && hour < to
}

/// 自动签到连续失败的封顶次数。她 2026-11-08："既然报错，能不能发几次就别发了，
/// 试个四五次就停止"——403 那种厂商硬拒的失败，5 分钟一轮的自动领每轮都撞一次，
/// 一上午就是几十条一模一样的红字，什么也换不来。连试 5 次没成就收手：
/// 当天不再自动重试（手动点不受影响），并在日志里留一条「停止重试」说明原因。
pub const AUTO_FAIL_LIMIT: u64 = 5;

/// 失败计数的键：按产品+账号+当天分开——两个号各自的失败互不拖累，
/// 隔了天自然作废（键里带日期，bump 时顺手清掉旧日期的键）。
fn auto_fail_key(store: &str, account: &str, today: &str) -> String {
    if account.is_empty() {
        format!("{store}|{today}")
    } else {
        format!("{store}@{account}|{today}")
    }
}

/// 这一轮自动领还许不许跑：当天的失败次数没用完才许
fn auto_fail_left(st: &Value, key: &str) -> bool {
    st["auto_fails"][key].as_u64().unwrap_or(0) < AUTO_FAIL_LIMIT
}

/// 记一次失败，返回累计次数。顺手把旧日期的键清掉，文件不会被攒大。
fn bump_auto_fail(st: &mut Value, key: &str, today: &str) -> u64 {
    let n = st["auto_fails"][key].as_u64().unwrap_or(0) + 1;
    if let Some(o) = st["auto_fails"].as_object_mut() {
        o.retain(|k, _| k.ends_with(&format!("|{today}")));
        o.insert(key.to_string(), json!(n));
    }
    n
}

/// 领成了就清掉当天的失败前账：偶发一次失败不该一直记着
fn clear_auto_fail(st: &mut Value, key: &str) {
    if let Some(o) = st["auto_fails"].as_object_mut() {
        o.remove(key);
    }
}

/// 这一轮领取算不算"没领成"。领到 / 已领过 / 已经推进到等服务端结算
/// （含国际版发完对话等到账）都不算——要么到手要么在等，重试没有意义。
fn claim_failed(x: &Value) -> bool {
    !(x["claimed"].as_bool().unwrap_or(false)
        || x["already"].as_bool().unwrap_or(false)
        || x["settling"].as_bool().unwrap_or(false))
}

/// 「登录并领取」的待办队列。
///
/// 为什么要有它：她点「登录并领取」之后，客户端要她自己登进去——那是几十秒到几分钟的事，
/// 一个同步动作等不起（`action` 全程拿着全局命令锁，等两分钟整个界面别的按钮全得排队）。
/// 所以点按钮只做两件事：拉起客户端、在这里登记一条待办；后台每 5 秒回来看一眼，
/// 那个号一能领就替她领掉，领完走 `arrived` 在操作提示区说一声。
///
/// 她 2026-10-17 原话："为什么我打开之后还要点一次领取，那我要你干什么"。
static WANT: Mutex<Vec<Value>> = Mutex::new(Vec::new());

/// 登记一条待办。同一个号重复点不叠加。
pub fn want_claim(app_id: &str, store: &str, account: &str) -> Value {
    if store.is_empty() {
        return json!({ "ok": false, "msg": "没说要给哪一家领" });
    }
    let mut w = WANT.lock().unwrap();
    if w.iter().any(|x| {
        x["store"].as_str() == Some(store) && x["account"].as_str().unwrap_or("") == account
    }) {
        return json!({ "ok": true, "msg": "这个号已经在等着了：登进去之后我会自动把今天这份领掉" });
    }
    w.push(json!({
        "app": app_id, "store": store, "account": account,
        "since": now_secs(),
        // 半小时还没登进来就算了：再等下去她多半是压根不想登了
        "until": now_secs() + 1800.0,
    }));
    json!({ "ok": true, "msg": "已开始等这个号登录：登进去之后我会自动把今天这份领掉，不用再点" })
}

/// 现在有几条在等
pub fn want_count() -> usize {
    WANT.lock().map(|w| w.len()).unwrap_or(0)
}

/// 把一条提示塞进 `arrived`——界面已经有"认新 id 就 toast"的通道，不用另开一条。
fn push_notice(text: &str) {
    let now = now_secs();
    let _guard = LEDGER_WRITE.lock().unwrap();
    let mut st = load_state();
    let mut arr = st["arrived"].as_array().cloned().unwrap_or_default();
    arr.push(json!({
        "id": format!("want-{}-{}", now as i64, arr.len()),
        "at": now, "store": "", "label": "", "text": text,
    }));
    if arr.len() > 20 {
        arr.drain(0..arr.len() - 20);
    }
    st["arrived"] = json!(arr);
    save_state(&st);
}

/// 后台每 5 秒调一次：把等着的那几个号挨个看一眼，能领就领掉。
/// 只读状态用 `refresh_one` 那条路（同一套按账号读的逻辑），领走才发写请求。
pub fn poll_wants() -> Vec<String> {
    let pending: Vec<Value> = match WANT.lock() {
        Ok(w) => w.clone(),
        Err(_) => return Vec::new(),
    };
    if pending.is_empty() {
        return Vec::new();
    }
    let now = now_secs();
    let mut msgs: Vec<String> = Vec::new();
    for want in &pending {
        let store = want["store"].as_str().unwrap_or("");
        let account = want["account"].as_str().unwrap_or("");
        let app_id = want["app"].as_str().unwrap_or("");
        let label = match account {
            "" => store.to_string(),
            n => format!("{store} · {n}"),
        };
        if want["until"].as_f64().unwrap_or(0.0) < now {
            remove_want(store, account);
            let m = format!("「{label}」等了半小时还没登录上，先不等了：登进去之后点这一行的 ↻ 就行");
            push_notice(&m);
            msgs.push(m);
            continue;
        }
        // 状态轮询退避：每 5s 的拍子上，同一待办超过 25s 没查过才真起一次进程。
        // "登录并领取"的查询要走一次账号级读取（冷启 2-3 秒）——原先无退避，
        // 一个待办挂 30 分钟就是 ~360 次冷启（2026-11-29 心跳审计 #2）。想领的
        // 判定不变：refresh_one 照旧返回 claimable，下一拍（≤5s 后）立刻 claim。
        {
            let key = query_key(store, account);
            let now_u = query_now_secs();
            let due = match last_query().lock() {
                Ok(g) => now_u.saturating_sub(*g.get(&key).unwrap_or(&0)) >= 25,
                Err(_) => true,
            };
            if !due {
                continue;
            }
            if let Ok(mut g) = last_query().lock() {
                g.insert(key, now_u);
            }
        }
        let pair = if account.is_empty() || app_id.is_empty() {
            None
        } else {
            Some((app_id, account))
        };
        // 只看状态：refresh_one 不动别的行，也不发写请求
        let st = refresh_one(store, pair);
        if st["ok"].as_bool() != Some(true) {
            continue; // 这一次没读到就下一轮再说
        }
        let item = &st["item"];
        if item["signed_today"].as_bool() == Some(true) {
            remove_want(store, account);
            let m = format!("「{label}」今天这份已经在账上了");
            push_notice(&m);
            msgs.push(m);
            continue;
        }
        if item["claimable"].as_bool() != Some(true) {
            continue; // 还没到能领的时候，继续等
        }
        let r = claim(store, pair);
        let x = &r["result"];
        let ok = x["claimed"].as_bool().unwrap_or(false);
        let credit = x["credit"].as_f64();
        let m = if ok {
            format!(
                "「{label}」已自动领到{}",
                match credit {
                    Some(c) => format!(" {} 积分", num_text(c)),
                    None => "今天这份".to_string(),
                }
            )
        } else if x["already"].as_bool() == Some(true) {
            format!("「{label}」今天这份已经领过了")
        } else if x["settling"].as_bool() == Some(true) {
            format!("「{label}」已发出，等服务端结算")
        } else {
            format!(
                "「{label}」自动领取没成：{}",
                x["message"]
                    .as_str()
                    .or(x["error"].as_str())
                    .unwrap_or("厂商没回原因")
            )
        };
        remove_want(store, account);
        push_notice(&m);
        msgs.push(m);
    }
    msgs
}

fn remove_want(store: &str, account: &str) {
    if let Ok(mut w) = WANT.lock() {
        w.retain(|x| {
            !(x["store"].as_str() == Some(store)
                && x["account"].as_str().unwrap_or("") == account)
        });
    }
}

/// 自动签到此刻正在处理的 store（界面据此点亮该 Agent 的动态边框）。
/// 手动领取不在这里——那是前端自己逐家 await 的，前端标更及时。
static RUNNING: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
pub fn mark_running(store: &str, on: bool) {
    if let Ok(mut g) = RUNNING.lock() {
        if on { if !g.iter().any(|s| s == store) { g.push(store.to_string()); } }
        else { g.retain(|s| s != store); }
    }
}
fn running_list() -> Vec<Value> {
    RUNNING.lock().map(|g| g.iter().map(|s| json!(s)).collect()).unwrap_or_default()
}

/// 给 4 秒一轮的状态快照用：**绝不发网络请求**（running 只是内存里的一份名单，不算请求）。
pub fn snapshot() -> Value {
    let mut v = snapshot_cached();
    if let Some(o) = v.as_object_mut() {
        o.insert("running".into(), json!(running_list()));
    }
    v
}

fn snapshot_cached() -> Value {
    if let Some(v) = CACHE.lock().unwrap().clone() {
        return with_backend_error(v, last_error());
    }
    let now = now_secs();
    if let Ok(g) = FALLBACK.lock() {
        if let Some((at, v)) = g.as_ref() {
            if now - at < 15.0 {
                return with_backend_error(v.clone(), last_error());
            }
        }
    }
    let st = load_state();
    let last = &st["last"];
    let raw = last["items"]
        .as_array()
        .filter(|a| !a.is_empty())
        .cloned()
        .unwrap_or_else(catalog_items);
    let mut items = Value::Array(filter_items(raw, &store_visible));
    apply_ledger_done(&mut items, &st);
    let v = json!({
        "ok": true, "items": items,
        // 有几条「登录并领取」正在等（界面据此在那一行显示“等待登录”）
        "want": want_count(),
        // 后台自动签到正在处理的那几家；界面每 4 秒从这里同步进度
        "running": running_list(),
        "fetched_at": last["fetched_at"].as_f64().unwrap_or(0.0),
        "state": public_state(&st),
        "stale": true, "refreshing": true,
        "placeholder": last["items"].as_array().map(|a| a.is_empty()).unwrap_or(true),
    });
    if let Ok(mut g) = FALLBACK.lock() {
        *g = Some((now, v.clone()));
    }
    with_backend_error(v, last_error())
}

fn with_backend_error(mut cached: Value, error: Option<String>) -> Value {
    cached["agenthub_error"] = json!(error);
    cached
}

/// 领取日志导出：把界面拼好的 CSV 落成文件，返回完整路径给界面标出来。
/// 以前走 WebView2 的匿名下载（blob + a.click），文件进了系统下载目录，
/// 界面只说一句「已导出 82 条」，她根本不知道文件在哪（2026-11-08 她报的）。
/// 现在后端来写：优先「下载」文件夹（USERPROFILE\Downloads），被重定向或写不进
/// 就退回驾驶舱数据目录——路径照实回报，是哪一个就说哪一个。
pub fn export_csv(csv: &str) -> Value {
    let name = format!("领取日志-{}.csv", chrono::Local::now().format("%Y-%m-%d"));
    // 带 BOM：Excel 打开中文不乱码
    let body = format!("\u{feff}{csv}");
    let home = std::env::var_os("USERPROFILE")
        .filter(|p| !p.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| registry::base_dir());
    let mut last_err = String::new();
    for dir in [home.join("Downloads"), registry::base_dir()] {
        if let Err(e) = fs::create_dir_all(&dir) {
            last_err = format!("{}（{}）", dir.display(), e);
            continue;
        }
        let p = dir.join(&name);
        // 同名就覆盖：文件名带日期，今天最新的一份永远是这一个，不用翻
        match fs::write(&p, &body) {
            Ok(_) => {
                return json!({
                    "ok": true,
                    "msg": format!("已导出到 {}", p.display()),
                    "path": p.to_string_lossy(),
                    "dir": dir.to_string_lossy(),
                })
            }
            Err(e) => last_err = format!("{}（{}）", p.display(), e),
        }
    }
    json!({ "ok": false, "msg": format!("导出失败：{last_err}") })
}

/// 卡片上那枚签到角标的数据：**只读缓存，不发网络请求**。
/// app id 与 agenthub 的 store 名不同名的情况（Trae 两边分别叫 traework-cn / trae-cn）
/// 走 `local_quota::store_for` 那一份真值，别在这里再抄一张映射表。
/// 缓存里没这家（不支持签到的产品）就回 Null，界面据此不画角标。
pub fn for_app(app_id: &str) -> Value {
    for_instance(app_id, "")
}

pub fn for_instance(app_id: &str, name: &str) -> Value {
    let store = match crate::local_quota::store_for(app_id) {
        Some(s) => s,
        None => return Value::Null,
    };
    // 走 snapshot()：缓存没建起来时它给的是"上次落盘那份"，所以卡片角标不用等后台
    // 第一轮查完才出现（一次都没查过则是占位行，会被下面判成 unknown，不画角标）
    let snap = snapshot();
    let items = match snap["items"].as_array() {
        Some(a) => a,
        None => return Value::Null,
    };
    let has_accounts = items.iter().any(|x| x["product"] == store && x["scope"] == "account");
    let it = match items.iter().find(|x| x["product"].as_str() == Some(store)
        && (name.is_empty() || !has_accounts || (x["scope"] == "account" && x["account"] == name))) {
        Some(x) => x,
        None => return Value::Null,
    };
    if it["pending"].as_bool() == Some(true) {
        return Value::Null;
    }
    if it.get("error").is_some() {
        return json!({ "state": "error", "msg": it["error"] });
    }
    instance_card_view(it)
}

/// 把一条签到行映射成卡片角标数据。抽出来是为了能单独测试
/// `today_pending`/`need_login` 这类语义，避免再次把「今日未到账」画成「未登录」。
fn instance_card_view(it: &Value) -> Value {
    json!({
        // 可领要排在"已领"前面：旅行猫跨天领时两个字段会同时为真——今天领过昨晚那趟
        // （signed_today=true），眼前这趟又到了（claimable=true）；先判 done 会把
        // 待领的盖成已完成（2026-10-25 漏领 5 积分那次）。其余各家 claimable 与
        // signed_today 互斥，这个换序只影响旅行猫。
        "state": if it["claimable"].as_bool() == Some(true) { "claimable" }
            else if it["signed_today"].as_bool() == Some(true) { "done" }
            // 这次没读到（空列表 / 没拿到设备令牌）：卡片角标要写"没读到"，
            // 不能落到下面的 unknown——那是"厂商没给"，跟"我们没问出来"是两件事
            else if it["unreadable"].as_bool() == Some(true) { "unreadable" }
            // 已登录、只是今天还没有每日积分流水：不能报成「未登录」，也不能落到「状态未知」
            else if it["today_pending"].as_bool() == Some(true) { "wait" }
            // 这台机器还没登录那个号：卡片角标写「未登录」，不是「状态未知」（后者像读失败了）
            else if it["need_login"].as_bool() == Some(true) { "unlogged" }
            else if it["activity_on"].as_bool() == Some(false) { "off" }
            else { "unknown" },
        "reward": it["reward"], "streak": it["streak"],
        "auto": it["auto"], "name": it["name"],
    })
}

/// "10:05" → 605。解不开就退回默认 600，别让一个填错的提醒时间把提醒整个关掉。
pub fn hhmm_to_min(s: &str) -> u32 {
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() == 2 {
        if let (Ok(h), Ok(m)) = (parts[0].trim().parse::<u32>(), parts[1].trim().parse::<u32>()) {
            if h < 24 && m < 60 {
                return h * 60 + m;
            }
        }
    }
    600
}

/// 今天该不该弹这条提醒：到点了、今天还没弹过。
pub fn remind_due(now_min: u32, at_min: u32, already_today: bool) -> bool {
    !already_today && now_min >= at_min
}

/// 后台每轮自动取数之后调一次。领取要总开关 + 逐家开；提醒是只读的，默认就开着。
pub fn tick(app: &tauri::AppHandle) {
    let st = settings::get();
    let c = &st["checkin"];
    let auto_on = c["enabled"].as_bool().unwrap_or(false);
    let remind_on = c["remind"].as_bool().unwrap_or(true);
    if !auto_on && !remind_on {
        return;
    }
    let v = view();
    let items = match v["items"].as_array() {
        Some(a) => a.clone(),
        None => return,
    };
    let first = match items.first() {
        Some(x) => x,
        None => return,
    };
    let today = first["today"].as_str().unwrap_or("").to_string();
    let now_min = first["hour"].as_u64().unwrap_or(0) as u32 * 60
        + first["minute"].as_u64().unwrap_or(0) as u32;
    let mut state = load_state();

    if auto_on {
        let from = c["window_start"].as_u64().unwrap_or(6) as u32;
        let to = c["window_end"].as_u64().unwrap_or(12) as u32;
        // 按账号各存登录态的那几家（qoder 系 / WorkBuddy 系）：每个号各有各的当日名额。
        // 只走产品级那一行的话，自动签到永远只落在"当前登着的那个号"头上——
        // 她 2026-11-08："登录了哪个 WorkBuddy 国际版的账号，读取哪个积分到了，
        // 另一个根本读取不了"。名下有账号行的就账号行各领各的，产品行不再重复。
        let acct_stores: Vec<&str> = items
            .iter()
            .filter(|it| {
                it["scope"].as_str() == Some("account")
                    // 隐藏的号不算"这家有账号行"：它不参与领取，产品行也别为它让位
                    && it["hidden"].as_bool() != Some(true)
                    && it["product"]
                        .as_str()
                        .map(|s| per_account(s))
                        .unwrap_or(false)
                    && !it["account"].as_str().unwrap_or("").is_empty()
            })
            .filter_map(|it| it["product"].as_str())
            .collect();
        // 被隐藏的账号卡清单：产品行领的是"本机现在登着的那个号"，那个号被隐藏了，
        // 这一行也不该再替它签（否则藏起来的号照样天天被领一份）。
        let hidden_accts: Vec<(String, String)> = items
            .iter()
            .filter(|it| {
                it["scope"].as_str() == Some("account") && it["hidden"].as_bool() == Some(true)
            })
            .filter_map(|it| {
                Some((
                    it["product"].as_str()?.to_string(),
                    it["account"].as_str()?.to_string(),
                ))
            })
            .collect();
        // (键, 产品, 账号, 最后一次败因)：失败计数与「停止重试」在循环后一次落盘
        let mut failures: Vec<(String, String, String, String)> = Vec::new();
        let mut succeeded: Vec<String> = Vec::new();
        for it in &items {
            let store = match it["product"].as_str() {
                Some(s) => s,
                None => continue,
            };
            if store == "workbuddy-intl" {
                continue;
            }
            let scope = it["scope"].as_str().unwrap_or("product");
            // 隐藏的行：不查、不领；名下账号卡全藏的产品行同理
            if it["hidden"].as_bool() == Some(true) || it["all_hidden"].as_bool() == Some(true) {
                continue;
            }
            if scope != "account" {
                let cur = it["ledger_account"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .or_else(|| it["account"].as_str().filter(|s| !s.is_empty()))
                    .unwrap_or("");
                if !cur.is_empty()
                    && hidden_accts.iter().any(|(s, n)| s == store && n == cur)
                {
                    continue;
                }
            }
            let per_acct_row = acct_stores.contains(&store);
            if scope != "account" && per_acct_row {
                // 名下有账号行时让位——但仅当当前登录号自己就有账号行（有它自己的登录包）。
                // 当前登录的那个号还没存登录包时，产品级那一行仍是它唯一的自动通道，
                // 关掉它等于这个号永远没人领。
                let cur = it["ledger_account"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| it["account"].as_str().unwrap_or(""));
                let covered = !cur.is_empty()
                    && items.iter().any(|a| {
                        a["product"].as_str() == Some(store)
                            && a["scope"].as_str() == Some("account")
                            && a["account"].as_str() == Some(cur)
                            && a["shared"].as_bool() != Some(true)
                            && a["unreadable"].as_bool() != Some(true)
                    });
                if covered {
                    continue;
                }
            }
            if scope == "account" && !per_acct_row {
                // 整机一份登录态的家（Trae CN / MiniMax…）挂出来的账号行只是"切到该号"的入口，
                // 不是各存各的名额——自动领仍走产品级那一行
                continue;
            }
            let account = if scope == "account" { it["account"].as_str().unwrap_or("") } else { "" };
            let already = if account.is_empty() {
                state["done"][store].as_str() == Some(today.as_str())
            } else {
                state["done"][&format!("{store}@{account}")].as_str() == Some(today.as_str())
            };
            if !should_run(
                true,
                c["auto"][store].as_bool().unwrap_or(false),
                it,
                now_min / 60,
                from,
                to,
                already,
            ) {
                continue;
            }
            let fail_key = auto_fail_key(store, account, &today);
            if !auto_fail_left(&state, &fail_key) {
                continue;
            }
            let app_id = it["app"].as_str().unwrap_or("");
            mark_running(store, true);
            let r = if account.is_empty() {
                claim(store, None)
            } else {
                claim(store, Some((app_id, account)))
            };
            mark_running(store, false);
            let x = &r["result"];
            if claim_failed(x) {
                let why = x["error"]
                    .as_str()
                    .or(x["message"].as_str())
                    .unwrap_or("厂商没回原因")
                    .to_string();
                failures.push((fail_key, store.to_string(), account.to_string(), why));
            } else {
                succeeded.push(fail_key);
            }
        }
        if !failures.is_empty() || !succeeded.is_empty() {
            let mut stops: Vec<String> = Vec::new();
            {
                let _guard = LEDGER_WRITE.lock().unwrap();
                let mut st = load_state();
                for key in &succeeded {
                    clear_auto_fail(&mut st, key);
                }
                let mut log = st["log"].as_array().cloned().unwrap_or_default();
                for (key, store, account, why) in &failures {
                    let n = bump_auto_fail(&mut st, key, &today);
                    if n != AUTO_FAIL_LIMIT {
                        continue;
                    }
                    // 到顶了：日志里留一条「停止重试」，把败因和出路说清
                    let label = CATALOG
                        .iter()
                        .find(|(k, _)| *k == store.as_str())
                        .map(|(_, n)| *n)
                        .unwrap_or(store.as_str());
                    let who = if account.is_empty() {
                        label.to_string()
                    } else {
                        format!("{label} · {account}")
                    };
                    let msg = format!(
                        "自动签到连试 {AUTO_FAIL_LIMIT} 次都没领成，今天不再自动重试；\
                         最后一次败在：{why}。想领的话手动点这一行的按钮，或去客户端自己签一次"
                    );
                    log.push(json!({
                        "at": today, "at_time": now_hms(), "store": store,
                        "account": account, "source": "auto-stop", "message": msg,
                    }));
                    stops.push(format!("「{who}」自动签到已停止重试：{why}"));
                }
                if log.len() > 2000 {
                    log.drain(0..log.len() - 2000);
                }
                st["log"] = json!(log);
                save_state(&st);
            }
            for m in stops {
                // 收手这件事要当场说一声：她可能正把窗口收在托盘里
                let _ = app.notification().builder().title("Agent 驾驶舱").body(m).show();
            }
        }
        state = load_state();
    }

    // 到点提醒：把"今天还有几家没领"报一次，一天只报一次，不催第二遍
    if !remind_on || today.is_empty() {
        return;
    }
    let at = hhmm_to_min(c["remind_at"].as_str().unwrap_or("10:05"));
    if !remind_due(now_min, at, state["reminded"].as_str() == Some(today.as_str())) {
        return;
    }
    let mute = &c["remind_mute"];
    let pending: Vec<String> = items
        .iter()
        .filter(|it| {
            // 隐藏的号不催：她 2026-11-12 把它们藏起来，正是为了不再被"今天还没领"点一次
            it["hidden"].as_bool() != Some(true)
                && it["all_hidden"].as_bool() != Some(true)
                && (if it["product"] == "workbuddy-intl" {
                    it["scope"] != "account" && it["signed_today"] != true
                } else {
                    it["claimable"].as_bool().unwrap_or(false)
                })
                && !mute.get(it["product"].as_str().unwrap_or("")).and_then(|v| v.as_bool()).unwrap_or(false)
        })
        .map(|it| {
            if it["product"] == "workbuddy-intl" {
                return INTL_REMINDER.to_string();
            }
            let n = it["name"].as_str().unwrap_or("");
            match it["reward"].as_u64() {
                Some(v) => format!("{}（{}）", if n.is_empty() { "?" } else { n }, v),
                None => n.to_string(),
            }
        })
        .collect();
    // 不管有没有可领的，今天都算"报过"了：没可领的更不该晚上再弹一次
    {
        let _guard = LEDGER_WRITE.lock().unwrap();
        let mut latest = load_state();
        latest["reminded"] = json!(today);
        save_state(&latest);
    }
    if pending.is_empty() {
        return;
    }
    let body = format!("今天还没领：{}。点开「每日签到」看一眼。", pending.join("、"));
    let _ = app
        .notification()
        .builder()
        .title("Agent 驾驶舱")
        .body(body)
        .show();
}

#[cfg(test)]
mod tests {
    #[test]
    fn expired_temp_credential_reads_as_need_login() {
        use serde_json::json;
        let raw = "CodeArts 的临时凭据过期了（2026-12-08 15:00 到期）——登录本身还在：打开 CodeArts 客户端一次，它会自己换新的";
        assert!(super::is_missing_login(raw), "临时凭据过期是「打开客户端续期」，不是厂商拒绝");
        assert!(!super::is_missing_login("HTTP 403"), "真失败还得算失败");
        assert!(!super::is_missing_login("AStudio 弹窗请求失败：timeout"), "网络错误不能当未登录");

        let mut it = json!({"product": "codearts", "claimable": true, "error": raw});
        super::soften_item(&mut it);
        assert_eq!(it["need_login"], true);
        assert_eq!(it["not_logged_in"], true);
        assert_eq!(it["expired_login"], true);
        assert_eq!(it["claimable"], false);
        assert!(it.get("error").is_none(), "原始错误要收进问号里，不再当红字挂着");
        assert!(it["note"].as_str().unwrap().contains("自动续期"), "{}", it["note"]);
    }

    #[test]
    fn expired_codearts_status_is_claimable_without_launching_client() {
        let row = super::codearts_expired_row("CodeArts 的临时凭据过期了（2026-12-09 18:21 到期）");
        assert_eq!(row["claimable"], true, "领取动作会先续期，所以这一行仍是可领");
        assert_eq!(row["expired_login"], true);
        assert_eq!(row["signed_today"], false);
        assert_eq!(row["auto"], true);
        assert!(row.get("error").is_none(), "这不是错误行，不该飘红");
        assert!(row["note"].as_str().unwrap().contains("不会拉起客户端"));
        // 查看状态这条路径不能再出现 codearts_with_renew；续期只在 claim 里
        let src = include_str!("checkin.rs");
        let block = src
            .split("\"codearts\" => match crate::codearts::status(None)")
            .nth(1)
            .and_then(|s| s.split("\"doubao\" =>").next())
            .expect("找不到 CodeArts 状态分支");
        assert!(!block.contains("codearts_with_renew"), "状态查询不该拉起客户端");
        assert!(block.contains("codearts_expired_row"));
    }

    #[test]
    fn only_expired_codearts_credentials_trigger_renew_and_retry() {
        use std::sync::atomic::Ordering;
        super::TEST_RENEWS.store(0, Ordering::SeqCst);
        let mut calls = 0;
        // 非过期错误：不续期、不重试，原样返回
        let err = super::codearts_with_renew(|| {
            calls += 1;
            Err::<u8, String>("HTTP 403：没有权限".into())
        }).unwrap_err();
        assert!(err.contains("403"), "{err}");
        assert_eq!(calls, 1);
        assert_eq!(super::TEST_RENEWS.load(Ordering::SeqCst), 0, "网络/厂商拒绝不该去开 IDE");

        // 过期：先续期，再把原动作重试一次
        calls = 0;
        let ok = super::codearts_with_renew(|| {
            calls += 1;
            if calls == 1 {
                Err::<u8, String>("CodeArts 的临时凭据过期了（2026-12-08 18:28 到期）".into())
            } else {
                Ok(7)
            }
        }).unwrap();
        assert_eq!(ok, 7);
        assert_eq!(calls, 2, "续期后要重试一次");
        assert_eq!(super::TEST_RENEWS.load(Ordering::SeqCst), 1, "两分钟内最多一次");
    }

    #[test]
    fn missing_session_still_reads_as_not_logged_in() {
        let mut it = serde_json::json!({"product": "astudio",
            "error": "没找到 AStudio 的登录数据（看了 C:/Users/example/AppData/Local/AStudio Data/userdata）——打开 AStudio 登录一次"});
        super::soften_item(&mut it);
        assert_eq!(it["not_logged_in"], true);
        assert!(it.get("expired_login").is_none());
        assert!(it["note"].as_str().unwrap().contains("登进去"));
    }

    #[test]
    fn intl_legacy_claim_is_read_only() {
        let mut old = json!({"product":"workbuddy-intl","auto":true,"claimable":true});
        apply_reminder_policy(&mut old);
        assert_eq!(old["claimable"], false);
        assert_eq!(old["auto"], false);
        for account in [None, Some(("workbuddy-intl", "saved"))] {
            assert_eq!(claim("workbuddy-intl", account)["result"]["error"], INTL_REMINDER);
        }
    }

    #[test]
    fn refresh_busy_guard_releases_on_panic() {
        let first = RefreshBusyGuard::acquire().expect("first refresh should acquire");
        assert!(RefreshBusyGuard::acquire().is_none(), "second refresh must be rejected");
        drop(first);
        assert!(!REFRESH_BUSY.load(Ordering::SeqCst), "drop must release BUSY");

        let panicked = std::panic::catch_unwind(|| {
            let _guard = RefreshBusyGuard::acquire().expect("panic test should acquire");
            panic!("synthetic refresh panic");
        });
        assert!(panicked.is_err());
        assert!(!REFRESH_BUSY.load(Ordering::SeqCst), "panic must release BUSY");
    }

    #[test]
    fn today_pending_card_is_wait_not_unlogged() {
        let row = instance_card_view(&json!({
            "claimable": false, "signed_today": false, "unreadable": false,
            "today_pending": true, "need_login": false, "activity_on": true,
            "reward": 300, "streak": 0, "auto": false, "name": "商汤小浣熊"
        }));
        assert_eq!(row["state"], json!("wait"));

        let missing = instance_card_view(&json!({
            "claimable": false, "signed_today": false, "unreadable": false,
            "today_pending": false, "need_login": true, "activity_on": true,
            "reward": 300, "streak": 0, "auto": false, "name": "商汤小浣熊"
        }));
        assert_eq!(missing["state"], json!("unlogged"));
    }

    /// 生产入口必须直接拿到 Rust 行（带 product/name），不能走外部回落。
    #[test]
    #[ignore]
    #[cfg(windows)]
    fn doubao_status_runs_through_rust_branch() {
        let out = rust_product_row("doubao").map(|row| json!([row])).expect("doubao status");
        assert_eq!(out[0]["product"], "doubao");
        assert_eq!(out[0]["name"], "豆包");
        assert_eq!(out[0]["unit"], "额度");
        assert_eq!(out[0]["source"], "https://www.doubao.com/alice/ug/campaign/v3/detail");
        println!("DOUBAO_RUN {}", serde_json::to_string(&json!({
            "product": out[0]["product"], "signed_today": out[0]["signed_today"],
            "claimable": out[0]["claimable"], "reward": out[0]["reward"],
            "streak": out[0]["streak"], "unit": out[0]["unit"],
        })).unwrap());
    }

    /// 界面靠这份名单点亮"正在签到"的动态边框：标记进去就要出现在快照里，取消即消失。
    #[test]
    fn snapshot_reports_running_auto_claims() {
        let probe = "__probe_running_store__";
        mark_running(probe, true);
        assert_eq!(snapshot()["running"][0], json!(probe));
        mark_running(probe, false);
        assert!(snapshot()["running"].as_array().unwrap().is_empty());
    }

    /// 签到行可见性：装了就摆；没装但名下还有账号卡也摆（用户可能还要用）；
    /// 两条都不成立才藏——workbuddy-intl 那种"客户端卸了、家目录还在"的残留就是这条。
    #[test]
    fn checkin_row_needs_a_real_install_or_a_saved_account() {
        use super::*;
        assert!(visible_when(true, false));
        assert!(visible_when(false, true));
        assert!(visible_when(true, true));
        assert!(!visible_when(false, false), "没装又没账号卡还摆一行，只会让人白点");
    }

    /// 新接的两家（豆包工作 / CodeArts）必须留在 CATALOG 里，且**不能**进 PER_ACCOUNT——
    /// 它们的登录态都是整机一份（前者读客户端 User Data、后者读 secretStorage），
    /// 按账号拆只会给出串号的假行。产品目录以 CATALOG 为权威，这里只守"别被误删/误归类"。
    #[test]
    fn new_checkin_products_are_catalogued_and_machine_scoped() {
        use super::*;
        let keys: Vec<&str> = CATALOG.iter().map(|(k, _)| *k).collect();
        assert!(keys.contains(&"doubaowork"), "CATALOG 少了 doubaowork");
        assert!(keys.contains(&"codearts"), "CATALOG 少了 codearts");
        assert!(!PER_ACCOUNT.contains(&"doubaowork"));
        assert!(!PER_ACCOUNT.contains(&"codearts"));
        let names: Vec<&str> = CATALOG.iter().map(|(_, n)| *n).collect();
        assert!(names.contains(&"豆包工作") && names.contains(&"CodeArts"));
    }

    /// 合成账号级全链路：铺包参数 → Rust reader 读临时 Qoder profile / WorkBuddy .info。
    #[test]
    #[cfg(windows)]
    fn account_level_synthetic_staging_and_rust_readers() {
        use aes_gcm::{aead::Aead, Aes256Gcm, KeyInit, Nonce};
        let root = tempfile::tempdir().unwrap();
        let qdir = root.path().join("qoder-profile");
        std::fs::create_dir_all(&qdir).unwrap();
        let key = [7u8; 32];
        let sealed = crate::dpapi_native::protect(&key, b"").unwrap();
        let mut wrapped = b"DPAPI".to_vec();
        wrapped.extend_from_slice(&sealed);
        std::fs::write(qdir.join("Local State"), json!({
            "os_crypt": {"encrypted_key": crate::secrets::b64_encode(&wrapped)}
        }).to_string()).unwrap();
        let plain = json!({"token":"synthetic-qoder-token",
            "user":{"id":"u-synth","name":"Qoder 合成"},
            "expiresAt":"2030-01-01T00:00:00Z"}).to_string();
        let nonce = [9u8; 12];
        let cipher = Aes256Gcm::new((&key).into());
        let ct = cipher.encrypt(Nonce::from_slice(&nonce), plain.as_bytes()).unwrap();
        let mut blob = b"v10".to_vec();
        blob.extend_from_slice(&nonce);
        blob.extend_from_slice(&ct);
        std::fs::write(qdir.join("auth.v1.dat"), blob).unwrap();
        let login = crate::qproxy::read_login(&qdir).expect("read synthetic qoder profile");
        assert_eq!(login.token, "synthetic-qoder-token");
        assert_eq!(login.who["id"], "u-synth");

        let wb = root.path().join("workbuddy.info");
        std::fs::write(&wb, json!({
            "auth": {"accessToken":"synthetic-wb-token", "domain":"www.workbuddy.cn", "expiresAt": 4102444800000i64},
            "account": {"uid":"u-wb", "nickname":"WorkBuddy 合成"}
        }).to_string()).unwrap();
        let cred = crate::wbproxy::read_login_file("workbuddy", &wb).expect("read synthetic wb info");
        assert_eq!(cred.token, "synthetic-wb-token");
        assert_eq!(cred.user_id, "u-wb");

        let (qflag, qval) = stage_arg("qoder-cn", "qoder-cn", &qdir);
        assert_eq!(qflag, "--profile");
        assert_eq!(std::path::Path::new(&qval), qdir);
        let (wflag, wval) = stage_arg("workbuddy", "workbuddy", &root.path().join("stage"));
        assert_eq!(wflag, "--auth-file");
        assert!(wval.ends_with("workbuddy-desktop.info"));
    }

    #[test]
    fn hidden_list_survives_refresh_and_is_the_only_checkin_source() {
        let mut st = json!({});
        assert!(!account_hidden(&st, "qoder-cn", "二号"));
        assert!(set_hidden_key(&mut st, "qoder-cn", "二号", true));
        assert!(account_hidden(&st, "qoder-cn", "二号"));
        assert_eq!(st["hidden_accounts"], json!(["qoder-cn@二号"]));
        // 重复藏一次不该再改盘
        assert!(!set_hidden_key(&mut st, "qoder-cn", "二号", true));
        // 别的号、别的产品都不受影响
        assert!(!account_hidden(&st, "qoder-cn", "一号"));
        assert!(!account_hidden(&st, "workbuddy", "二号"));
        assert!(set_hidden_key(&mut st, "qoder-cn", "二号", false));
        assert!(!account_hidden(&st, "qoder-cn", "二号"));
        assert_eq!(st["hidden_accounts"], json!([]));
    }

    #[test]
    fn mark_hidden_clears_claimable_and_restore_requeries() {
        let mut items = json!([
            {"scope":"account","product":"qoder-cn","account":"二号","app":"qoder-cn",
             "claimable":true,"signed_today":null,"pending":false},
            {"scope":"product","product":"qoder-cn","account":"二号"},
        ]);
        assert!(mark_hidden(&mut items, "qoder-cn", "二号", true));
        assert_eq!(items[0]["hidden"], true);
        assert_eq!(items[0]["claimable"], false);
        assert_eq!(items[0]["pending"], false);
        assert!(items[0]["note"].as_str().unwrap().contains("已隐藏"));
        // 产品行不标 hidden，由 sync_all_hidden 决定
        assert!(items[1].get("hidden").is_none());

        assert!(mark_hidden(&mut items, "qoder-cn", "二号", false));
        assert!(items[0].get("hidden").is_none());
        assert_eq!(items[0]["pending"], true, "恢复后要重新查一次");
        assert!(items[0]["note"].as_str().unwrap().contains("恢复"));
    }

    #[test]
    fn hidden_list_is_independent_of_account_card() {
        // 账号卡隐藏是总开关：藏它时会联动写签到清单（由 set_card_hidden 做）；
        // 反过来藏签到行只写自己的清单，不碰 registry。这里守的是「签到侧不再写实例记录」。
        let src = include_str!("checkin.rs");
        let block = src
            .split("pub fn set_account_hidden")
            .nth(1)
            .and_then(|s| s.split("pub fn set_card_hidden").next())
            .expect("找不到 set_account_hidden");
        assert!(!block.contains("set_instance_hidden"),
            "藏签到行不该顺手把账号卡也藏了");
        assert!(block.contains("sync_checkin_hidden"));
        let card = src
            .split("pub fn set_card_hidden")
            .nth(1)
            .and_then(|s| s.split("pub fn ").next())
            .expect("找不到 set_card_hidden");
        assert!(card.contains("set_instance_hidden"));
        assert!(card.contains("sync_checkin_hidden"));
    }

    #[test]
    #[ignore]
    fn account_items_real_readonly() {
        for (app, store) in [("qoder-cn", "qoder-cn"), ("qoder", "qoder"),
                             ("workbuddy", "workbuddy"), ("workbuddy-intl", "workbuddy-intl")] {
            let rows = account_items(app, store);
            println!("ACCOUNT_ROWS {app} count={} unreadable={}", rows.len(),
                rows.iter().filter(|r| r.get("unreadable").is_some()).count());
            for r in &rows {
                println!("ACCOUNT_ROW {app} shared={} hidden={} err={}",
                    r["shared"].as_bool() == Some(true), r["hidden"].as_bool() == Some(true),
                    r.get("error").is_some());
            }
        }
    }

    #[test]
    #[ignore]
    fn refresh_real_readonly() {
        let v = refresh();
        let items = v["items"].as_array().cloned().unwrap_or_default();
        let mut products = 0;
        for it in &items {
            if it["scope"].as_str() != Some("product") { continue; }
            products += 1;
            println!("REFRESH_PRODUCT {} err={} signed={}",
                it["product"].as_str().unwrap_or(""),
                it.get("error").is_some(),
                it["signed_today"]);
        }
        let visible = CATALOG.iter().filter(|(s, _)| store_visible(s)).count();
        assert!(products >= visible, "可见产品行少于目录：{products} < {visible}");
        println!("REFRESH_DONE products={products} visible={visible} total={}", items.len());
    }

    #[test]
    fn doubaowork_bridge_receipt_shapes_claim_and_rejection() {
        let claimed = bridge_receipt_from(
            crate::clientbridge::BridgeOutcome::Claimed(json!({"data": {"checked_in": true, "reward_amount": 200}})),
            "doubaowork",
        ).expect("claimed receipt");
        assert_eq!(claimed[0]["claimed"], true);
        assert_eq!(claimed[0]["verified"], true);
        assert_eq!(claimed[0]["reward"], 200);
        let rejected = bridge_receipt_from(
            crate::clientbridge::BridgeOutcome::Rejected("code=710010702".into()), "doubaowork",
        ).expect("rejected receipt");
        assert_eq!(rejected[0]["claimed"], false);
        assert_eq!(rejected[0]["error"], "code=710010702");
        assert!(bridge_receipt_from(crate::clientbridge::BridgeOutcome::Unavailable, "doubaowork").is_none());
    }

    #[test]
    fn backend_error_overlays_cached_rows_and_clears_after_recovery() {
        let previous = json!({"ok": true, "items": [{"product": "qoder"}]});
        let failed = with_backend_error(previous.clone(), Some("offline".into()));
        assert_eq!(failed["items"], previous["items"]);
        assert_eq!(failed["agenthub_error"], "offline");
        let recovered = with_backend_error(failed, None);
        assert!(recovered["agenthub_error"].is_null());
    }
    /// 没装的产品和它名下的账号行都不该出现在签到页。
    #[test]
    fn hidden_products_and_their_account_rows_are_filtered() {
        use super::*;
        let items = json!([
            {"product":"workbuddy","scope":"product"},
            {"product":"workbuddy","scope":"account","parent":"workbuddy"},
            {"product":"qoder-cn","scope":"product"},
            {"product":"qoder-cn","scope":"account","parent":"qoder-cn"}
        ])
        .as_array()
        .unwrap()
        .clone();
        let out = filter_items(items, &|s| s == "workbuddy");
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|x| x["product"] == "workbuddy"));
    }

    /// 隐藏一个账号：标记落在它自己那一行、状态清空；两个号都藏了，产品行标 all_hidden；
    /// 恢复要把标记摘掉并写回"查询中"，别让人看见隐藏前的旧状态。
    #[test]
    fn hiding_an_account_marks_the_row_and_the_product() {
        use super::*;
        let mut items = json!([
            {"product": "workbuddy-intl", "scope": "product", "account": "A"},
            {"product": "workbuddy-intl", "scope": "account", "account": "A", "claimable": true},
            {"product": "workbuddy-intl", "scope": "account", "account": "B"}
        ]);
        let kids = |v: &Value| v.as_array().unwrap()[1..].to_vec();
        assert!(!all_accounts_hidden(&kids(&items)));

        assert!(mark_hidden(&mut items, "workbuddy-intl", "A", true));
        sync_all_hidden(&mut items);
        assert_eq!(items[1]["hidden"], json!(true));
        assert_eq!(items[1]["claimable"], json!(false), "藏起来的号不该还挂着可领");
        assert!(items[0].get("all_hidden").is_none(), "还剩一个号没藏，产品行照旧");

        assert!(mark_hidden(&mut items, "workbuddy-intl", "B", true));
        sync_all_hidden(&mut items);
        assert_eq!(items[0]["all_hidden"], json!(true), "两个号都藏了就得把整家标出来");
        assert!(all_accounts_hidden(&kids(&items)));

        assert!(mark_hidden(&mut items, "workbuddy-intl", "A", false));
        sync_all_hidden(&mut items);
        assert!(items[1].get("hidden").is_none(), "恢复要真的摘掉标记");
        assert!(items[0].get("all_hidden").is_none());
        assert_eq!(items[1]["pending"], json!(true), "恢复后先写查询中，不沿用旧状态");

        assert!(!mark_hidden(&mut items, "qoder-cn", "nope", true), "找不到的号不能算改成功");

        // 整机一份登录态的产品（shared 占位行）不参与"全隐藏"判定：藏了它也不该让产品行停下
        let shared = vec![json!({"scope": "account", "shared": true, "hidden": true})];
        assert!(!all_accounts_hidden(&shared));
    }

    /// 「没找到登录态 <路径>」是"还没登录"，不该画成红字报错；真错误不能被这条吞掉。
    #[test]
    fn missing_login_becomes_a_state_not_an_error() {
        use super::*;
        let mut items = json!([
            {"product": "workbuddy-intl", "scope": "product",
             "error": "没找到登录态 C:\\Users\\x\\AppData\\Local\\CodeBuddyExtension\\Data\\Public\\auth\\workbuddy-desktop-ai.info（该版本可能没在这台机器登录过）"},
            {"product": "qoder-cn", "scope": "product", "error": "接口 500"},
            {"product": "minimax", "scope": "product", "error": "没找到可领的活动"}
        ]);
        soften_missing_login(&mut items);
        assert!(items[0].get("error").is_none(), "没登录不该继续按错误报");
        assert_eq!(items[0]["need_login"], json!(true));
        assert_eq!(items[0]["claimable"], json!(false));
        assert!(
            items[0]["note"].as_str().unwrap_or("").contains("登录态"),
            "原来找的路径要留在说明里，别彻底丢掉"
        );
        assert_eq!(items[1]["error"], json!("接口 500"), "真错误不能被吞");
        assert_eq!(items[2]["error"], json!("没找到可领的活动"), "「没找到活动」跟登录无关");
        assert!(!is_missing_login("登录态读坏了：解不开"));
    }

    /// 占位行也不能把本机没装的产品全铺出来。
    #[test]
    fn catalog_placeholders_follow_visibility() {
        use super::*;
        let rows = catalog_items_for(&|s| {
            matches!(s, "workbuddy" | "workbuddy-activity" | "workbuddy-travel")
        });
        let names: Vec<&str> = rows.iter().filter_map(|x| x["product"].as_str()).collect();
        assert_eq!(names, vec!["workbuddy", "workbuddy-activity", "workbuddy-travel"]);
    }

    #[test]
    fn workbuddy_rename_keeps_each_accounts_history_and_pending() {
        use super::*;
        let mut st = json!({"done":{"workbuddy-intl@old@example.com":"2026-11-04","workbuddy-intl@previous":"2026-11-03"},
            "pending":{"workbuddy-intl@old@example.com|2026-11-04":{"today":"2026-11-04","label":"WorkBuddy 国际版 · old@example.com"}},
            "log":[{"store":"workbuddy-intl","account":"old@example.com","message":"已活跃"}],"arrived":[]});
        rename_ledger_account(&mut st, "workbuddy-intl", "old@example.com", "Friendly Name");
        assert_eq!(st["done"]["workbuddy-intl@Friendly Name"], "2026-11-04");
        assert_eq!(st["done"]["workbuddy-intl@previous"], "2026-11-03");
        assert!(st["done"].get("workbuddy-intl@old@example.com").is_none());
        assert_eq!(st["pending"]["workbuddy-intl@Friendly Name|2026-11-04"]["label"], "WorkBuddy 国际版 · Friendly Name");
        assert_eq!(st["log"][0]["account"], "Friendly Name");
    }

    #[test]
    fn workbuddy_legacy_duplicate_arrival_has_one_owner() {
        use super::*;
        let mut st = json!({"pending":{"workbuddy-intl|2026-11-04":{"today":"2026-11-04"},
            "workbuddy-intl@new|2026-11-04":{"today":"2026-11-04"}},
            "log":[{"store":"workbuddy-intl","account":"","at":"2026-11-04","message":"「WorkBuddy 国际版」2026-11-04 07:28:31 到账的 30 积分"},
                {"store":"workbuddy-intl","account":"new","at":"2026-11-04","message":"「WorkBuddy 国际版 · new」2026-11-04 07:28:31 到账的 30 积分"},
                {"store":"workbuddy-intl","account":"previous","at":"2026-11-04","message":"「WorkBuddy 国际版 · previous」2026-11-04 01:13:44 到账的 30 积分"}],"arrived":[]});
        normalize_legacy_workbuddy(&mut st);
        assert_eq!(st["log"].as_array().unwrap().len(), 2);
        assert_eq!(st["pending"].as_object().unwrap().len(), 1);
        assert!(st["unassigned_pending"].get("workbuddy-intl|2026-11-04").is_some());
        let before = st.clone();
        normalize_legacy_workbuddy(&mut st);
        assert_eq!(before, st);
    }

    #[test]
    fn workbuddy_product_completion_follows_its_current_account() {
        use super::*;
        let mut it = json!({"product":"workbuddy-intl","scope":"product","ledger_account":"new",
            "today":"2026-11-04","signed_today":false,"claimable":true});
        apply_workbuddy_status(&mut it, &json!({"done":{"workbuddy-intl":"2026-11-04","workbuddy-intl@old":"2026-11-04"}}));
        assert_eq!(it["claimable"], true);
        apply_workbuddy_status(&mut it, &json!({"done":{"workbuddy-intl@new":"2026-11-04"}}));
        assert_eq!(it["signed_today"], true);
    }
    #[test]
    fn workbuddy_intl_completion_is_separate_from_older_arrival() {
        use super::*;
        let base = json!({ "product": "workbuddy-intl", "today": "2026-10-29",
            "scope": "product", "signed_today": false, "claimable": true,
            "inferred_today_arrival": false, "note": "今早到账推测属于昨天", "words": {} });
        let mut before = base.clone();
        apply_workbuddy_status(&mut before, &json!({"done": {}}));
        assert_eq!(before["claimable"], true);
        let mut after = base.clone();
        apply_workbuddy_status(&mut after, &json!({"done": {"workbuddy-intl": "2026-10-29"}}));
        assert_eq!(after["claimable"], false);
        assert_eq!(after["words"]["done"], "今天已活跃");
        let mut other = base.clone();
        other["scope"] = json!("account"); other["account"] = json!("B");
        apply_workbuddy_status(&mut other, &json!({"done": {"workbuddy-intl@A": "2026-10-29"}}));
        assert_eq!(other["claimable"], true);
    }

    /// 今天发过的那一句只剩在 pending 里（done 的键丢了）时，也必须认「今天已用过」，
    /// 否则她又会被催着重发一次——她 2026-11-03 报的就是这个。
    #[test]
    fn workbuddy_intl_pending_today_counts_as_done() {
        let base = json!({ "product": "workbuddy-intl", "today": "2026-10-29",
            "scope": "account", "account": "A", "signed_today": false, "claimable": true,
            "inferred_today_arrival": false, "note": "", "words": {} });
        let mut it = base.clone();
        apply_workbuddy_status(&mut it, &json!({"done": {},
            "pending": {"workbuddy-intl@A|2026-10-29": {"since": 1.0}}}));
        assert_eq!(it["claimable"], false);
        assert_eq!(it["words"]["done_act"], "今天已用过");
        // 别的日子挂着的那条不算今天
        let mut old = base.clone();
        apply_workbuddy_status(&mut old, &json!({"done": {},
            "pending": {"workbuddy-intl@A|2026-10-28": {"since": 1.0}}}));
        assert_eq!(old["claimable"], true);
    }

    /// 本地会话库认出来的活跃（agenthub 已把 signed_today 置真）不许被改回"可签到"，
    /// 也不许说成"驾驶舱替你发过"——那次是她自己在客户端聊的。
    #[test]
    fn workbuddy_intl_local_evidence_keeps_client_word() {
        let mut it = json!({ "product": "workbuddy-intl", "today": "2026-10-29",
            "scope": "account", "account": "A", "signed_today": true, "claimable": false,
            "inferred_today_arrival": false, "activity_at": "13:54",
            "note": "本地会话记录显示这个号今天 13:54 还发过对话（1 条会话）", "words": {} });
        apply_workbuddy_status(&mut it, &json!({"done": {}, "pending": {}}));
        assert_eq!(it["words"]["done"], "今天已活跃");
        assert_eq!(it["words"]["done_act"], "今天已用过");
        assert_eq!(it["note"], "本地会话记录显示这个号今天 13:54 还发过对话（1 条会话）",
            "她自己发的那次不能说成驾驶舱替她发的");
    }

    use super::*;

    fn item(auto: bool, claimable: bool, active: bool) -> Value {
        json!({ "auto": auto, "claimable": claimable, "activity_on": active })
    }

    /// 六道闸门少一道都会变成"没让她开她却自己签了"，所以每条单独钉
    #[test]
    fn auto_claim_needs_every_gate_open() {
        let ok = item(true, true, true);
        assert!(should_run(true, true, &ok, 9, 6, 12, false));
        assert!(!should_run(false, true, &ok, 9, 6, 12, false), "总开关关着不能跑");
        assert!(!should_run(true, false, &ok, 9, 6, 12, false), "这家没单独开不能跑");
        assert!(!should_run(true, true, &item(false, true, true), 9, 6, 12, false),
                "厂商要验证码/只能网页点的不能自动");
        assert!(!should_run(true, true, &item(true, false, true), 9, 6, 12, false),
                "今天没得领不能跑");
        assert!(!should_run(true, true, &item(true, true, false), 9, 6, 12, false),
                "活动没开不能跑");
        assert!(!should_run(true, true, &ok, 9, 6, 12, true), "今天已经跑过不能再跑");
        assert!(!should_run(true, true, &ok, 5, 6, 12, false), "窗口之前不跑");
        assert!(!should_run(true, true, &ok, 13, 6, 12, false), "窗口之后不跑");
    }

    /// 全量覆盖只允许替换产品级行；账号级行必须保留账号专属的 Rust reader 结果。
    #[test]
    fn rust_product_row_replaces_only_product_scope() {
        let mut items = json!([
            {"product": "workbuddy", "scope": "product", "signed_today": false},
            {"product": "workbuddy", "scope": "account", "account": "a", "signed_today": false},
            {"product": "workbuddy-activity", "scope": "product", "signed_today": false},
        ]);
        replace_product_row(&mut items, "workbuddy", json!({"product": "workbuddy", "signed_today": true}));
        assert_eq!(items[0]["signed_today"], true, "产品级行应被 Rust 覆盖");
        assert_eq!(items[1]["signed_today"], false, "账号级行不能被默认登录态覆盖");
        replace_product_row(&mut items, "no-such-store", json!({}));
        assert_eq!(items.as_array().unwrap().len(), 3, "缺行时不许凭空追加");
    }

    /// 10:00 是默认窗口内的关键点，也是提醒的默认分钟；边界单独钉住。
    #[test]
    fn ten_oclock_boundary_is_due() {
        let ok = item(true, true, true);
        assert_eq!(hhmm_to_min("10:00"), 600);
        assert!(should_run(true, true, &ok, 10, 6, 12, false), "10:00 在默认 6-12 窗口内");
        assert!(!should_run(true, true, &ok, 12, 6, 12, false), "12:00 窗口结束");
        assert!(remind_due(600, 600, false), "10:00 到点");
        assert!(remind_due(605, 600, false), "10:05 到点");
        assert!(!remind_due(599, 600, false), "09:59 没到");
    }

    /// 旅行猫跨天领：领完昨晚那趟，回包 next_action=depart 说明还欠一次派出，
    /// 不能记 done（记了当天自动领就被钉死）；领完最后一趟（next_action=done）才记
    #[test]
    fn travel_claim_with_more_steps_does_not_mark_done() {
        assert!(marks_done(true, false, true, Some("done")));
        assert!(marks_done(true, false, true, None), "其余几家没有 next_action，行为不变");
        assert!(!marks_done(true, false, true, Some("depart")));
        assert!(!marks_done(false, false, true, Some("done")), "没领到不记");
        assert!(!marks_done(true, false, false, Some("done")), "读不到今天日期不记");
    }

    /// 真机：整条 refresh() 跑一遍（含按账号展开），把结果打出来。
    /// 跑：cargo test -- --ignored --nocapture refresh_real
    #[test]
    #[ignore]
    fn refresh_real_machine() {
        crate::secrets::load();
        let v = refresh();
        println!("ok={:?} err={:?}", v["ok"], v["msg"]);
        if let Some(a) = v["items"].as_array() {
            for x in a {
                println!(
                    "  {:<20} scope={:<8} account={:<20} signed={:?} claimable={:?} err={:?}",
                    x["product"].as_str().unwrap_or("?"),
                    x["scope"].as_str().unwrap_or("-"),
                    x["account"].as_str().unwrap_or("-"),
                    x["signed_today"], x["claimable"],
                    x["error"].as_str().map(|s| s.chars().take(40).collect::<String>()),
                );
            }
        }
    }

    /// 按账号查失败也要留一行：「这次没读到」不是一个消失的账号
    #[test]
    fn failed_account_query_still_yields_a_row() {
        let row = account_row_unreadable("qoder-cn", "qoder-cn", "账号2", "unrecognized arguments");
        assert_eq!(row["scope"], "account");
        assert_eq!(row["account"], "账号2");
        assert_eq!(row["unreadable"], true);
        assert!(row["note"].as_str().unwrap().contains("unrecognized arguments"));
    }

    /// 提醒时间解析：填错要退回默认，不能把提醒整个关掉
    #[test]
    fn remind_time_parses_and_falls_back() {
        assert_eq!(hhmm_to_min("10:05"), 605);
        assert_eq!(hhmm_to_min("0:00"), 0);
        assert_eq!(hhmm_to_min("23:59"), 1439);
        assert_eq!(hhmm_to_min("乱填"), 600);
        assert_eq!(hhmm_to_min("25:00"), 600);
        assert_eq!(hhmm_to_min("10:75"), 600);
        assert!(remind_due(605, 600, false), "到点且今天没弹过");
        assert!(!remind_due(599, 600, false), "没到点");
        assert!(!remind_due(900, 600, true), "今天已经弹过就不再弹");
    }

    #[test]
    fn external_hit_dedupes_by_day_and_account() {
        let st = json!({"log": [
            {"at": "2026-11-04", "store": "qoder-cn", "account": "", "claimed": true},
            {"at": "2026-11-03", "store": "qoder-cn", "account": "", "source": "external"}
        ]});
        assert!(log_hit_today(&st, "qoder-cn", "", "2026-11-04"));
        assert!(log_hit_today(&st, "qoder-cn", "", "2026-11-03"));
        assert!(!log_hit_today(&st, "qoder-cn", "", "2026-11-02"));
        assert!(!log_hit_today(&st, "qoder", "", "2026-11-04"));
    }

    #[test]
    fn backfill_recovers_old_rows_from_real_sources_only() {
        let mut st = json!({
            "done": {}, "pending": {}, "unassigned_pending": {}, "arrived": [],
            "log": [
                {"at": "2026-10-30", "store": "workbuddy-intl", "account": "", "settling": true,
                 "message": "「WorkBuddy 国际版」2026-10-30 07:10:38 到账的 30 积分，按次日结算惯例推测属于 2026-10-29 的活跃；厂商未提供归属日期"},
                {"at": "2026-10-29", "store": "workbuddy-intl", "account": "", "settling": true,
                 "message": "今天的对话已完成（6114 token，hy3），今天的积分尚待到账；最近一笔于 2026-10-29 07:52:43 到账，按次日结算惯例推测属于 2026-10-28 的活跃。"},
                {"at": "2026-11-05", "store": "workbuddy-intl", "account": "Gerald", "settling": true,
                 "message": "今天的对话已完成（6108 token，hy3），今天的积分尚待到账"},
                {"at": "2026-10-13", "store": "qoder-cn", "account": "", "claimed": true, "message": "领取成功"},
                {"at": "2026-11-06", "at_time": "20:21:11", "store": "qoder-cn", "account": "", "claimed": true, "message": "CLAIMED"}
            ]
        });
        st["pending"]["workbuddy-intl@Gerald|2026-11-05"] =
            json!({"since": 1793848074.08, "today": "2026-11-05"});
        st["arrived"] = json!([{"store": "qoder-cn", "account": "", "log_date": "2026-10-13", "at": 1791855600.0}]);
        backfill_log_times(&mut st);
        // ① 厂商时间戳嵌在消息里的，精确到秒
        assert_eq!(st["log"][0]["at_time"], "07:10:38");
        // 「最近一笔于 …」里的时间戳是上一笔的，不是这一条的，不认
        assert!(st["log"][1]["at_time"].is_null());
        // ② pending.since（具体几点随时区，只看形状）
        let t = st["log"][2]["at_time"].as_str().unwrap_or("");
        assert!(t.len() == 8 && t.as_bytes()[2] == b':' && t.as_bytes()[5] == b':', "实际 {t:?}");
        // ③ arrived.at
        let t = st["log"][3]["at_time"].as_str().unwrap_or("");
        assert!(t.len() == 8 && t.as_bytes()[2] == b':' && t.as_bytes()[5] == b':', "实际 {t:?}");
        // 已有 at_time 的新条目不动
        assert_eq!(st["log"][4]["at_time"], "20:21:11");
    }

    #[test]
    fn external_signins_recorded_once_and_skip_cockpit_owned_days() {
        // 同一天同一个号只记一笔（产品行 + 账号行报到同一个号时去重）
        let mut st = json!({"done": {}, "pending": {}, "log": []});
        record_external_signins(&json!([
            {"product": "qoder-cn", "account": "", "today": "2026-11-04", "signed_today": true},
            {"product": "qoder-cn", "account": "", "today": "2026-11-04", "signed_today": true},
            {"product": "workbuddy-intl", "account": "Gerald", "today": "2026-11-04",
             "signed_today": true, "mode": "activity"}
        ]), &mut st);
        assert_eq!(st["log"].as_array().unwrap().len(), 2);
        assert_eq!(st["log"][0]["source"], "external");
        // 新条目要带精确时刻（at 只有日期）；老条目没这栏，界面回落成只显示日期
        let t = st["log"][0]["at_time"].as_str().unwrap_or("");
        assert!(t.len() == 8 && t.as_bytes()[2] == b':' && t.as_bytes()[5] == b':',
            "at_time 该是 HH:MM:SS，实际是 {t:?}");
        assert_eq!(st["done"]["qoder-cn"], "2026-11-04");
        assert_eq!(st["done"]["workbuddy-intl@Gerald"], "2026-11-04");
        // 驾驶舱自己领过的（日志有 claimed）不再记外部
        let mut st2 = json!({"done": {}, "pending": {}, "log": [
            {"at": "2026-11-04", "store": "qoder-cn", "account": "", "claimed": true}]});
        record_external_signins(&json!([
            {"product": "qoder-cn", "account": "", "today": "2026-11-04", "signed_today": true}
        ]), &mut st2);
        assert_eq!(st2["log"].as_array().unwrap().len(), 1);
        // 驾驶舱在等到账的（pending，含国际版的 key|today 键）也不记
        let mut st3 = json!({"done": {}, "pending": {
            "workbuddy-intl@Gerald|2026-11-04": {"since": 1}}, "log": []});
        record_external_signins(&json!([
            {"product": "workbuddy-intl", "account": "Gerald", "today": "2026-11-04",
             "signed_today": true}
        ]), &mut st3);
        assert_eq!(st3["log"].as_array().unwrap().len(), 0);
        // 旅行猫由驾驶舱管全程，不认外部
        let mut st4 = json!({"done": {}, "pending": {}, "log": []});
        record_external_signins(&json!([
            {"product": "workbuddy-travel", "account": "", "today": "2026-11-04",
             "signed_today": true, "mode": "travel"}
        ]), &mut st4);
        assert_eq!(st4["log"].as_array().unwrap().len(), 0);
    }

    /// 到期那一条必须把「欠的是哪天、盯到什么时候」一起带走，否则界面只剩一句空话
    #[test]
    fn expired_pending_keeps_which_day_was_owed() {
        let p = json!({"since": 100.0, "today": "2026-11-05",
            "label": "WorkBuddy 国际版 · Gerald Fabinhu", "expect": "今天这份积分", "until": 200.0});
        let e = expired_record("workbuddy-intl@Gerald Fabinhu|2026-11-05", &p, 260.0);
        assert_eq!(e["today"], json!("2026-11-05"));
        assert_eq!(e["label"], json!("WorkBuddy 国际版 · Gerald Fabinhu"));
        assert_eq!(e["expect"], json!("今天这份积分"));
        assert_eq!(e["deadline"], json!(200.0));
        assert_eq!(e["dropped_at"], json!(260.0));
    }

    #[test]
    fn note_expired_dedupes_by_key_and_bounds_the_list() {
        let one = |day: &str| json!({"key": format!("workbuddy-intl@A|{day}"), "today": day});
        let mut st = json!({"expired": []});
        note_expired(&mut st, &[one("2026-11-05")]);
        // 同一天的欠账重复轮询不许记两遍
        note_expired(&mut st, &[one("2026-11-05"), one("2026-11-06")]);
        assert_eq!(st["expired"].as_array().unwrap().len(), 2);
        let many: Vec<Value> = (0..70).map(|i| one(&format!("2026-{i:02}"))).collect();
        let mut st2 = json!({"expired": []});
        note_expired(&mut st2, &many);
        let list = st2["expired"].as_array().unwrap();
        assert_eq!(list.len(), 60);
        assert_eq!(list[59]["today"], json!("2026-69"), "留下的是最近那批，不是最老的");
    }

    /// 自动领的失败封顶：产品级与账号级各记各的账，隔天作废，领成清前账。
    /// 她 2026-11-08：403 撞了一上午没人喊停——不能再来一次。
    #[test]
    fn auto_fail_cap_counts_per_store_account_and_day() {
        let mut st = json!({"auto_fails": {}});
        let k = auto_fail_key("workbuddy-intl", "Gerald Fabinhu", "2026-11-08");
        assert_eq!(k, "workbuddy-intl@Gerald Fabinhu|2026-11-08");
        let kp = auto_fail_key("minimax", "", "2026-11-08");
        assert_eq!(kp, "minimax|2026-11-08");
        for _ in 0..4 {
            bump_auto_fail(&mut st, &k, "2026-11-08");
        }
        assert!(auto_fail_left(&st, &k), "4 次还在限额内");
        assert_eq!(bump_auto_fail(&mut st, &k, "2026-11-08"), 5);
        assert!(!auto_fail_left(&st, &k), "到 5 次就收手");
        // 另一个号 / 另一家 / 隔一天，各是各的账
        assert!(auto_fail_left(&st, &auto_fail_key("workbuddy-intl", "shen1950", "2026-11-08")));
        assert!(auto_fail_left(&st, &auto_fail_key("minimax", "", "2026-11-08")));
        assert!(auto_fail_left(&st, &auto_fail_key("workbuddy-intl", "Gerald Fabinhu", "2026-11-09")));
        // 新一天的第一次失败把旧日期的键清掉，文件不被攒大
        bump_auto_fail(&mut st, &auto_fail_key("workbuddy-intl", "Gerald Fabinhu", "2026-11-09"), "2026-11-09");
        assert!(st["auto_fails"]
            .as_object()
            .unwrap()
            .keys()
            .all(|x| x.ends_with("|2026-11-09")));
        // 领成了清前账
        clear_auto_fail(&mut st, &auto_fail_key("workbuddy-intl", "Gerald Fabinhu", "2026-11-09"));
        assert!(auto_fail_left(&st, &auto_fail_key("workbuddy-intl", "Gerald Fabinhu", "2026-11-09")));
    }

    /// 什么算"没领成"：领到 / 已领过 / 已经在等结算都不算，重试没有意义
    #[test]
    fn claim_failed_only_counts_real_failures() {
        assert!(claim_failed(&json!({"error": "这一句没跑成：403 request illegal"})));
        assert!(claim_failed(&json!({"claimed": false, "message": "服务端拒了"})));
        assert!(!claim_failed(&json!({"claimed": true})));
        assert!(!claim_failed(&json!({"already": true})));
        assert!(!claim_failed(&json!({"settling": true, "settling_final": true})),
            "国际版发完对话等到账，不是失败");
        assert!(!claim_failed(&json!({"claimed": false, "already": true})));
    }
}
