// 「这台机器上某个产品现在登的是谁」——产品级的一份真值。
//
// 以前只有账号卡片上那个 quota_user_id，于是出现这样的错：人在客户端里换成了
// 另一个号，卡片还挂着旧号的余额，刷新半天数值不动（读数被 userId 守卫挡回去），
// 而界面上没有任何地方说明"现在登的是谁"。
// 判据得换一层：本机当前登录是一等事实，卡片上的数属于谁是另一回事，两者要分开显示。
//
// 读一次要走 Rust 读取器（约 1 秒，还要打服务端），所以不能放在每次界面刷新里，
// 改成后台按 TTL 刷、界面只拿缓存。
use crate::local_quota;
use crate::registry;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

#[path = "xiaoai.rs"]
pub(crate) mod xiaoai;

/// **同时在跑的刷新上限**。读一次对不少产品来说要起一个 python（几百 MB 瞬时占用），
/// 而 `current()` 是给每个产品都叫一遍的：一轮下来可能十几路子进程齐发，
/// 瞬时内存被顶到 1 GB 上下（2026-11-26 实测空闲时也在 800MB~1.4GB 之间大幅波动）。
/// 限住并发峰值就下来；拿不到名额的这一轮不刷，下一轮再补。
const MAX_INFLIGHT: usize = 3;
static INFLIGHT: std::sync::OnceLock<(Mutex<usize>, Condvar)> = std::sync::OnceLock::new();

fn inflight() -> &'static (Mutex<usize>, Condvar) {
    INFLIGHT.get_or_init(|| (Mutex::new(0), Condvar::new()))
}

/// 一个在手的刷新名额，放手时自动归还
struct Permit;
impl Drop for Permit {
    fn drop(&mut self) {
        let (count, cv) = inflight();
        if let Ok(mut n) = count.lock() {
            *n = n.saturating_sub(1);
        }
        cv.notify_one();
    }
}

/// 非阻塞地要一个名额：满员就本轮跳过（不排队，避免堆一群空等线程）
fn try_permit() -> Option<Permit> {
    let (count, _cv) = inflight();
    let mut n = count.lock().unwrap_or_else(|e| e.into_inner());
    if *n >= MAX_INFLIGHT {
        return None;
    }
    *n += 1;
    Some(Permit)
}

/// 缓存多久算旧：3 分钟。
///
/// 读一次机器态对不少产品来说要起一个 python，而界面每 4 秒都会来问一圈每个产品——
/// 45 秒的口径等于每分钟白跑一轮（实测这一项连同签到心跳要吃掉大半个核）。
/// 之所以敢放宽：**换号/重新登录这些真正改变状态的动作都会主动 `invalidate`**，
/// 见 commands.rs 的 auth_switch / auth_capture，所以不必靠缩短 TTL 来"追"。
pub const TTL: u64 = 180;

static CACHE: std::sync::OnceLock<Mutex<HashMap<String, (Instant, Value)>>> =
    std::sync::OnceLock::new();
static BUSY: std::sync::OnceLock<Mutex<HashSet<String>>> = std::sync::OnceLock::new();
/// 读失败的产品退避到几点：没登录/没装的东西每 180 秒白读一轮（常常要起一个 python）。
/// 退避到 15 分钟；用户真去登录了会有动作主动 `invalidate`，不会被拖住。
const FAIL_BACKOFF_SECS: u64 = 900;
static FAIL_UNTIL: std::sync::OnceLock<Mutex<HashMap<String, Instant>>> =
    std::sync::OnceLock::new();

fn fail_until() -> &'static Mutex<HashMap<String, Instant>> {
    FAIL_UNTIL.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 记一笔结果：成功清掉退避，失败起退避
fn note_result(app_id: &str, ok: bool) {
    if let Ok(mut g) = fail_until().lock() {
        if ok {
            g.remove(app_id);
        } else {
            g.insert(app_id.to_string(), Instant::now());
        }
    }
}

fn busy() -> &'static Mutex<HashSet<String>> {
    BUSY.get_or_init(|| Mutex::new(HashSet::new()))
}

fn cache() -> &'static Mutex<HashMap<String, (Instant, Value)>> {
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn put(app_id: &str, v: Value) {
    if let Ok(mut c) = cache().lock() {
        c.insert(app_id.to_string(), (Instant::now(), v));
    }
}

/// 真读一次：走该产品当前的默认档案目录（换号后它就是现在挂着的那个账号）。
pub fn read(app_id: &str) -> Value {
    // 超级小爱：身份与积分都只在客户端自己的本地缓存里，走专用只读适配器
    if xiaoai::supports(app_id) {
        return xiaoai::read(app_id);
    }
    // Antigravity 2.0 登录态在 Windows 凭据管理器（gemini:antigravity），不在 state.vscdb——
    // 走通用读取器拿到的还是旧壳那份，会认错号。这里直读凭据管理器。
    if app_id == crate::antigravity::APP {
        return crate::antigravity::machine_state();
    }
    let store = match local_quota::store_for(app_id) {
        Some(s) => s,
        None => {
            // 把原因说明白：不是"没登录成功"，是这个产品根本没登记直读通道——
            // 早先只回 unsupported 没有话术，向导里落成一句没头没尾的"读不到登录状态"
            // OpenCode 例外（2026-10-18）：不是没登记通道，是这台机器上压根没有账号——
            // ~/.local/share/opencode/opencode.db 的 account 三表实测 0 行，厂商也没有
            // 余额接口。generic 那句"没登记通道"会暗示"以后会支持"，那是空头支票，照实说。
            if app_id == "opencode" {
                return json!({
                    "ok": false, "unsupported": true, "app": app_id,
                    "msg": "OpenCode 在这台机器上没有账号可读：它的账号表实测 0 行（没登录过），\
                           厂商也没有余额接口。登录态读不到不是你操作错了——先用它在官网/客户端\
                           登录一次，再回来读。",
                });
            }
            return json!({
                "ok": false, "unsupported": true, "app": app_id,
                "msg": "这个程序没有登记本机直读通道，登录态读不了（不是你没登录成功）",
            });
        }
    };
    let dir = match registry::profile_dir(app_id) {
        Some(d) => d,
        None => {
            return json!({
                "ok": false, "app": app_id,
                "msg": "这个程序没登记档案目录，读不到它现在登的是谁"
            });
        }
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let res = local_quota::fetch(store, Some(dir.to_string_lossy().as_ref()));
    finish(app_id, res, &dir, now)
}

/// 一份额度结果的收尾（单读与批量回填共用）：认出现在登的是谁、把这份登录态顺手收进
/// 保管箱（她手动登录那一次是最后一次，以后切回来是一键）、拼出界面要的形状。
fn finish(app_id: &str, res: Result<local_quota::Quota, String>, dir: &Path, now: f64) -> Value {
    match res {
        Ok(q) => {
            // 认出现在登的是谁，就顺手把这份登录态收进保管箱：她手动登录那一次是最后一次，
            // 以后切回来是一键（见 authpack.rs）
            crate::authpack::capture_current(app_id, &q.account, &q.user_id);
            if matches!(app_id, "workbuddy" | "workbuddy-intl") {
                sync_workbuddy_name(app_id, &q.account, &q.user_id);
            }
            json!({
                "ok": true, "app": app_id, "at": now,
                "account": q.account, "user_id": q.user_id, "user_type": q.user_type,
                "left": q.left, "total": q.total, "expires_on": q.expires_on,
                "source": q.source, "stale": q.is_stale(), "live_error": q.live_error,
                "auth_from": q.auth_from,
                // 厂商只给“累计获得”、不给余额时（豆包签到活动）：向导要能把这个数摆出来，
                // 否则卡片只能写“额度读不到”，看着像整条链路断了
                "granted_total": q.granted_total,
                // 只有登录身份、没有余额接口的店（MiMo/Antigravity/Coze）：
                // 向导据此说“只认到了登录身份”，而不是“剩 0 / 共 0”
                "account_only": q.is_account_only(),
                // 逐笔积分也带上：向导在建卡之前就要把额度摊给人看，那时还没有卡片可写
                "portions": q.portions,
                "profile_dir": dir.to_string_lossy(),
                "usage_only": q.is_usage_only(),
            })
        }
        Err(e) => json!({
            "ok": false, "app": app_id, "at": now, "err": e,
            "profile_dir": dir.to_string_lossy(),
        }),
    }
}

fn sync_workbuddy_name(app_id: &str, account: &str, uid: &str) {
    let account = account.trim();
    if account.is_empty() || account.contains('@') || account.chars().count() > 80
        || account.contains(['/', '\\', ':', '<', '>', '"', '|', '?', '*']) { return; }
    let Some(name) = crate::authpack::card_for_login(app_id, account, uid) else { return; };
    let Some(mut meta) = registry::find_instance(app_id, &name) else { return; };
    if meta["quota_user_id"].as_str() != Some(uid) { return; }
    let follows = meta["name_customized"].as_bool() != Some(true)
        && (name.contains('@') || meta["auto_account_name"].as_str() == Some(name.as_str())
            || meta["quota_account"].as_str() == Some(name.as_str()));
    if meta["quota_account"].as_str() != Some(account) {
        meta["quota_account"] = json!(account);
        registry::save_instance(app_id, &meta);
    }
    if follows && name != account {
        let _ = crate::space::rename_instance_auto(app_id, &name, account);
    }
}

// ===== 批量机器态刷新 =====
//
// 界面每 4 秒把每个产品都问一遍，过期的那些以前是"一个产品一路线程、各自起一个
// python"：十几个产品就是十几次冷启（每次都要导入 agenthub + cryptography，实测中位 ~1s），
// 还常常撞到并发上限后排队。改成**一轮一次进程**：一次冷启导入，循环读全部候选产品，
// 再逐项回填缓存。语义与单读完全一致——同一条 `local_quota::fetch(store, profile_dir)`
// 分支、同一套 finish/退避，只是把 N 次进程冷启压成 1 次。

/// 两轮批量之间的最小间隔。批量成功时所有候选本来就被填成新鲜的，用不上这个间隔；
/// 它防的是"整轮失败"时每 4 秒又起一次必然失败的批量进程。
const BULK_MIN_INTERVAL: Duration = Duration::from_secs(60);

/// 批量读取的超时。一个进程串行读十几个产品、各自打官方接口，90 秒（单产品口径）
/// 明显不够；但也不能无限等——超时就整轮作罢，下一轮由逐产品刷新兜底。
pub const BULK_TIMEOUT: Duration = Duration::from_secs(180);

struct BulkState {
    running: bool,
    last: Option<Instant>,
}
static BULK: std::sync::OnceLock<Mutex<BulkState>> = std::sync::OnceLock::new();

fn bulk() -> &'static Mutex<BulkState> {
    BULK.get_or_init(|| Mutex::new(BulkState { running: false, last: None }))
}

enum BulkStart {
    /// 该我起：调用方已经把 running 置上并起了线程
    Started,
    /// 已经有批量在跑 / 刚试过 / 名额满：本轮别再起别的，直接回"正在刷"
    Busy,
}

/// 这个产品这一轮走哪条路。批量是默认；特例、以及显式设了 COCKPIT_NO_MACHINE_BULK
/// 的诊断场景（A/B 对照用）才回到单产品刷新。
enum BulkAction {
    /// 交给批量（已起，或已有在跑/刚试过）：本轮不再单独起线程
    Batch,
    /// 自己起一路单产品刷新
    Single,
}

fn bulk_action(app_id: &str) -> BulkAction {
    if bulk_target(app_id).is_none() || std::env::var("COCKPIT_NO_MACHINE_BULK").is_ok() {
        return BulkAction::Single;
    }
    match try_start_bulk() {
        BulkStart::Started | BulkStart::Busy => BulkAction::Batch,
    }
}

fn decide_bulk_start(running: bool, since_last: Option<Duration>, has_permit: bool) -> BulkStart {
    if !has_permit {
        return BulkStart::Busy;
    }
    if running {
        return BulkStart::Busy;
    }
    // 上次尝试（无论成败）离现在太近：不重复起
    if let Some(d) = since_last {
        if d < BULK_MIN_INTERVAL {
            return BulkStart::Busy;
        }
    }
    BulkStart::Started
}

/// 在途标记：线程 panic 也要把 running 放掉，否则所有候选产品永久停在「正在刷」。
struct BulkRunning;

impl Drop for BulkRunning {
    fn drop(&mut self) {
        if let Ok(mut b) = bulk().lock() {
            b.running = false;
        }
    }
}

/// 这个产品能不能跟着批量走。判据只有一条：批量必须与 `read()` 走**同一个**
/// `local_quota::fetch(store, profile_dir)` 分支。所以 store 与档案目录都得有，
/// 且排除 read() 里另走一套的特例——antigravity 直读 Windows 凭据库、zcode 有
/// 「读取期间登录变化」守卫（批量拿不到那个前后快照）。这两个仍走单产品刷新。
fn bulk_target(app_id: &str) -> Option<(String, PathBuf)> {
    if app_id == crate::antigravity::APP || app_id == crate::zcode::APP {
        return None;
    }
    let store = local_quota::store_for(app_id)?.to_string();
    let dir = registry::profile_dir(app_id)?;
    Some((store, dir))
}

fn in_backoff(app_id: &str) -> bool {
    fail_until()
        .lock()
        .ok()
        .and_then(|g| g.get(app_id).map(|t| t.elapsed() < Duration::from_secs(FAIL_BACKOFF_SECS)))
        .unwrap_or(false)
}

/// 批量轮候：所有候选产品共用一次进程冷启。整轮失败不作任何写入，
/// 下一轮（BULK_MIN_INTERVAL 之后）由逐产品刷新兜底。
fn parse_batch_entry(store: &str, profile: Option<&str>, raw: Result<Value, String>)
    -> Result<local_quota::Quota, String> {
    raw.and_then(|v| {
        // fetch_batch_items 返回的是**单个 entry**；parse_quota_output 取 [0]，
        // 必须包成数组，否则每张卡都会误报“额度后端没有返回条目”。
        let stdout = serde_json::to_vec(&json!([v])).map_err(|e| e.to_string())?;
        local_quota::parse_quota_output(store, profile, true, &stdout, &[])
    })
}

fn run_bulk(_guard: BulkRunning) {
    let mut items: Vec<(String, String, PathBuf, Option<String>)> = Vec::new();
    for app in registry::all_apps() {
        if in_backoff(&app.id) {
            continue;
        }
        if let Some((store, dir)) = bulk_target(&app.id) {
            let profile = Some(dir.to_string_lossy().into_owned());
            items.push((app.id.clone(), store, dir, profile));
        }
    }
    if items.is_empty() {
        return;
    }
    let targets: Vec<(String, Option<String>)> = items
        .iter()
        .map(|(_, store, _, profile)| (store.clone(), profile.clone()))
        .collect();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let results = match local_quota::fetch_batch_items(&targets, BULK_TIMEOUT) {
        Ok(r) => r,
        Err(_) => return, // 进程级失败：不写缓存、不起退避，下一轮逐产品刷新兜底
    };
    for ((app_id, store, dir, profile), raw) in items.into_iter().zip(results) {
        // 解析复用单账号那条 parse_quota_output（同一个取 [0] 的口径），两条路不各写一份。
        // 批量项是单个 entry，先包数组；不能直接序列化对象。
        let parsed = parse_batch_entry(&store, profile.as_deref(), raw);
        let v = finish(&app_id, parsed, &dir, now);
        note_result(&app_id, v["ok"].as_bool().unwrap_or(false));
        put(&app_id, v);
    }
}

/// 该不该由这次调用发起一轮批量。返回 Busy = 什么都不做，直接回「正在刷」。
fn try_start_bulk() -> BulkStart {
    if std::env::var("COCKPIT_NO_MACHINE_REFRESH").is_ok() {
        return BulkStart::Busy; // 诊断开关：整个后台刷新都停掉
    }
    // 先占名额再改状态：占不到就本轮不刷，免得堆一群空等线程
    let permit = match try_permit() {
        Some(p) => p,
        None => return BulkStart::Busy,
    };
    {
        let mut b = match bulk().lock() {
            Ok(b) => b,
            Err(_) => return BulkStart::Busy,
        };
        if !matches!(
            decide_bulk_start(b.running, b.last.map(|t| t.elapsed()), true),
            BulkStart::Started
        ) {
            return BulkStart::Busy;
        }
        b.running = true;
        b.last = Some(Instant::now());
    }
    let guard = BulkRunning;
    std::thread::spawn(move || {
        // permit 活到批量结束，drop 时归还名额
        let _permit = permit;
        run_bulk(guard);
    });
    BulkStart::Started
}

/// 后台刷一次，成功失败都写进缓存；同一产品同时只允许一个在跑。
fn spawn_refresh(app_id: &str) {
    if std::env::var("COCKPIT_NO_MACHINE_REFRESH").is_ok() { return; } // 诊断开关
    // 先占名额再开线程：占不到就本轮不刷，免得堆一群空等线程
    let permit = match try_permit() {
        Some(p) => p,
        None => return,
    };
    let key = app_id.to_string();
    {
        let Ok(mut b) = busy().lock() else { return };
        if !b.insert(key.clone()) {
            return;
        }
    }
    let id = key.clone();
    std::thread::spawn(move || {
        let _permit = permit; // 活到这次刷新结束，drop 时归还名额
        let v = read(&id);
        note_result(&id, v["ok"].as_bool().unwrap_or(false));
        put(&id, v);
        if let Ok(mut b) = busy().lock() {
            b.remove(&id);
        }
    });
}

/// 界面每轮都调这个：只拿缓存，过期就顺手叫后台去刷，绝不在这儿等网络。
pub fn current(app_id: &str) -> Value {
    // 刚失败过、还在退避期：连后台都不叫，直接给缓存（也没多占名额）
    if let Ok(g) = fail_until().lock() {
        if let Some(t) = g.get(app_id) {
            if t.elapsed() < Duration::from_secs(FAIL_BACKOFF_SECS) {
                let cached = cache()
                    .lock()
                    .ok()
                    .and_then(|c| c.get(app_id).map(|(_, v)| v.clone()))
                    .unwrap_or_else(|| json!({}));
                return json!({
                    "known": !cached.is_null(),
                    "refreshing": false,
                    "value": cached,
                });
            }
        }
    }
    let fresh = cache()
        .lock()
        .ok()
        .and_then(|c| {
            c.get(app_id).map(|(t, v)| {
                if t.elapsed() < Duration::from_secs(TTL) {
                    (v.clone(), true)
                } else {
                    (v.clone(), false)
                }
            })
        })
        .unwrap_or_else(|| (Value::Null, false));
    if fresh.1 {
        return json!({ "known": true, "refreshing": false, "value": fresh.0 });
    }
    // 过期了。能跟着批量走的产品交给一轮一次进程的批量刷新；批量在跑/刚试过/名额满时
    // 本轮不再另起线程——同一轮里后面那些产品问过来时也走同一条判据，
    // 于是"十几个过期产品"只对应一次冷启，而不是十几路各自起 python。
    match bulk_action(app_id) {
        BulkAction::Batch => {}
        BulkAction::Single => spawn_refresh(app_id),
    }
    json!({
        "known": !fresh.0.is_null(),
        "refreshing": true,
        "value": if fresh.0.is_null() { json!({}) } else { fresh.0 },
    })
}

/// 手动读数（点「读余额」、向导里等登录完成时）：等结果出来再返回，别拿旧缓存糊。
pub fn refresh_now(app_id: &str) -> Value {
    let v = read(app_id);
    note_result(app_id, v["ok"].as_bool().unwrap_or(false));
    put(app_id, v.clone());
    v
}

/// 换号写完登录态后把缓存清掉：不清的话界面最长 TTL 秒还停在上一个号，
/// 看起来就像"切了没生效"。（退避也一并清掉，见 invalidate 实现。）
pub fn invalidate(app_id: &str) {
    if let Ok(mut c) = cache().lock() {
        c.remove(app_id);
    }
    // 换号/重登是"状态真的变了"，顺手把退避也清掉，下一拍就读新的
    if let Ok(mut g) = fail_until().lock() {
        g.remove(app_id);
    }
}

/// 这张卡的数到底是不是本机当前登录那个号的。
/// 没读到登录态（unknown）时不能判"不一致"，否则没装 agenthub 的机器上每张卡都报错。
pub fn mismatch(card_user_id: &str, machine: &Value) -> bool {
    if card_user_id.is_empty() || !machine["ok"].as_bool().unwrap_or(false) {
        return false;
    }
    let uid = machine["user_id"].as_str().unwrap_or("");
    !uid.is_empty() && uid != card_user_id
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_machine_login_never_counts_as_mismatch() {
        assert!(!mismatch("u-1", &json!({})));
        assert!(!mismatch("u-1", &json!({"ok": false, "err": "没装 agenthub"})));
        assert!(!mismatch("", &json!({"ok": true, "user_id": "u-2"})));
    }

    /// fetch_batch_items 返回单个 entry；若直接序列化对象，parse_quota_output
    /// 取不到 [0]，所有产品都会显示“额度后端没有返回条目”。
    #[test]
    fn batch_entry_is_wrapped_before_parse() {
        let entry = json!({
            "userId": "u-synthetic", "account": "合成账号",
            "left": 8.0, "total": 10.0, "kind": "full", "source": "server"
        });
        let q = parse_batch_entry("workbuddy", None, Ok(entry)).unwrap();
        assert_eq!(q.user_id, "u-synthetic");
        assert_eq!(q.account, "合成账号");
        assert_eq!(q.left, Some(8.0));
        assert_eq!(q.total, Some(10.0));
    }

    #[test]
    fn a_different_logged_in_account_is_a_mismatch() {
        assert!(mismatch("u-1", &json!({"ok": true, "user_id": "u-2"})));
        assert!(!mismatch("u-1", &json!({"ok": true, "user_id": "u-1"})));
    }

    /// 批量刷新该不该由这一轮发起：名额满 / 已有在跑 / 刚试过，都必须回 Busy，
    /// 否则同一轮里每个过期产品都会各起一次进程（那正是改造前的问题）。
    #[test]
    fn bulk_start_is_refused_while_running_or_recent_or_over_permit() {
        let min = Duration::from_secs(60);
        assert!(matches!(decide_bulk_start(true, None, true), BulkStart::Busy));
        assert!(matches!(decide_bulk_start(false, Some(Duration::from_secs(1)), true), BulkStart::Busy));
        assert!(matches!(decide_bulk_start(false, None, false), BulkStart::Busy));
        // 从没试过 / 距上次已超间隔：才允许起
        assert!(matches!(decide_bulk_start(false, None, true), BulkStart::Started));
        assert!(matches!(
            decide_bulk_start(false, Some(min + Duration::from_secs(1)), true),
            BulkStart::Started
        ));
    }

    /// 特例必须留在单产品路上：antigravity 直读凭据库、zcode 有读取前后快照守卫，
    /// 而 opencode 这类没登记直读通道的产品根本没有 store 可读。
    #[test]
    fn special_products_are_not_bulk_candidates() {
        assert!(bulk_target(crate::antigravity::APP).is_none());
        assert!(bulk_target(crate::zcode::APP).is_none());
        assert!(bulk_target("opencode").is_none());
        // 于是它们在 current() 里只会走单产品刷新，不会被批量"接管"后既不刷也不报
        assert!(matches!(bulk_action(crate::antigravity::APP), BulkAction::Single));
        assert!(matches!(bulk_action(crate::zcode::APP), BulkAction::Single));
    }
}
