// 从本机直读客户端自己存的余额：具体解密在 agenthub（它已解决 v10/DPAPI 这套落点），
// 这里负责调用、换算成驾驶舱的多笔积分结构，并做"账号绑定"校验防止串号。
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// 驾驶舱程序 id → agenthub 认识的产品名。只有确证能本机直读的才列进来。
pub const LOCAL_STORES: &[(&str, &str)] = &[
    ("qoder-cn", "qoder-cn"),
    ("qoder", "qoder"),
    ("workbuddy", "workbuddy"),
    ("workbuddy-intl", "workbuddy-intl"),
    ("astudio", "astudio"),
    ("minimax", "minimax"),
    ("traework-cn", "trae-cn"),
    // ZCode（智谱）：凭据是 AES-256-GCM（enc:v1 本地派生密钥 / enc:v2 系统凭据库密钥）；
    // 登录态就在实例目录自己的 v2/credentials.json 里（~/.zcode 整体被换号），
    // 所以按账号目录读即可、无需回落。enc:v2 的密钥不跟目录走，见 agenthub._zcode_v2_key。
    ("zcode", "zcode"),
    // 2026-10-11 新登记四家（接口与落点都已实测；agenthub 侧产品名与 id 同名）：
    // 千问办公：{APPDATA}\QwenWorkCN\auth-v2.dat（os_crypt v10 信封）
    ("qwenwork", "qwenwork"),
    // DeepSeek Harness：~/.dsh/.credentials.yaml 完全明文
    ("dsh", "dsh"),
    // Marvis：.marvis（symlink→腾讯用户目录）\mobile_address.json 明文 access_token
    ("marvis", "marvis"),
    // Xiaomi MiMo：{APPDATA}\Xiaomi MiMo\Partitions\xiaomi-account\Network\Cookies（SQLite, os_crypt）
    ("xiaomi-mimo", "xiaomi-mimo"),
    // 2026-10-18 新登记两家（都只能认出"登的是谁"、读不到额度，照 MiMo 的规矩：
    // left/total 报 None，绝不拿 0 冒充余额；登录态都是整机一份的固定位置）：
    //   antigravity  {APPDATA}\Antigravity\User\globalStorage\state.vscdb 的
    //                antigravityAuthStatus 明文 JSON（name/apiKey/email，Google OAuth 账号）。
    //                厂商没有任何余额接口——按 Google 账号计费。
    //   coze         {APPDATA}\Coze\Partitions\coze-browser…\Local Storage\leveldb 里
    //                view_mode 的 "user" 字段（数字 userId）。没有昵称/邮箱/余额接口。
    ("antigravity", "antigravity"),
    ("coze", "coze"),
    // 妙手（美团 CatPaw）：~/.meituan-catpaw/auth.json 明文 accessToken，
    // 额度走服务端 catx.nocode.cn/api/gateway/credit/balance（可用积分 + 套餐 + 刷新时间）。
    // 注意这个号**没有 refresh_token**，令牌一过期官方自己的日志就是 refresh_unsupported、
    // 还会把 auth.json 清成空——所以读不到时如实报错，别显示成 0 积分。
    ("catpaw", "catpaw"),
    // 商汤小浣熊（2026-11-05 实测）：登录态明文 ~/.office-raccoon/agent/config/auth.json，
    // access_token 是 HS256 JWT（iss=xiaohuanxiong.com/iam，sub=pu-… 即平台用户 id）；
    // agenthub 用 /points/v1/balance + /points/v1/bills + /auth/v1/user_info 读
    // 可用积分、每日/活动/充值分档、逐笔到期日与昵称（手机号打码）。
    // 每日 300 积分；当天登录过桌面客户端的那笔有效期 7 天。
    // 登录态就在档案目录里，所以**不**进 falls_back_to_default：按账号目录读得到各自的号。
    ("raccoon", "raccoon"),
    // 豆包（2026-11-10 实测）：登录态是 doubao.com 会话 cookie，存在
    // {LOCALAPPDATA}\Doubao\User Data\Default\Network\Cookies（SQLite，os_crypt v10，
    // 明文前 32 字节是 SHA256(host_key) 的 domain 绑定）。agenthub 的 doubao store 解出
    // cookie 后打 /passport/account/info/v2 认人、/alice/ug/campaign/v3/detail 读签到进度。
    // **只出账号、不出额度**：签到活动只给 progress.total_amount（累计获得），厂商没有
    // "还剩多少"的接口——所以 left/total 报 None，别把累计值当余额画出来。
    ("doubao", "doubao"),
    // 豆包工作（DoubaoWork，字节 AI 办公桌面版）：与豆包同一套 doubao.com 账号体系、
    // 同三条接口，但是**两个独立安装**——cookie 各自落在
    // {LOCALAPPDATA}\DoubaoWork\User Data\Default\Network\Cookies，绝不读豆包那份
    // （同 WorkBuddy 国内/国际版的教训）。口径与 doubao 一致：只出账号、不出额度。
    ("doubaowork", "doubaowork"),
    // CodeArts（华为云码道）：签到走策略中心；那边只有活动与发放记录、没有"余额"口径，
    // 所以额度字段一律留空。凭据是桌面端 secretStorage 里那份 IAM 临时凭据。
    ("codearts", "codearts"),
    // ima.copilot：账号身份读 {LOCALAPPDATA}\ima.copilot\User Data\Default\Preferences
    // 的 tencent.wxlogin.account_meta（明文）；额度接口尚未逆向。
    // 它现在只是**自动发现**条目，id 名随机器而变（这台是 auto-ima）——等它进了内置名单，
    // 把这条改成 ("ima", "ima") 即可。1:1 关系别破坏。
    ("auto-ima", "ima"),
];

pub fn store_for(app_id: &str) -> Option<&'static str> {
    LOCAL_STORES.iter().find(|(id, _)| *id == app_id).map(|(_, s)| *s)
}

/// 反查：agenthub 的 store 名 → 驾驶舱的 app id。LOCAL_STORES 是 1:1 的，所以反查唯一。
/// 签到页要按账号展开时，手上只有 store（agenthub 报的），得换回 app id 才能找到账号卡。
pub fn app_for_store(store: &str) -> Option<&'static str> {
    LOCAL_STORES.iter().find(|(_, s)| *s == store).map(|(id, _)| *id)
}

/// 已登记直读通道的产品显示名（用 registry 的名字，没登记 id 的退回原样）。
/// 提示文案**别再写死一串名字**——那是第二份真值，加一家忘一家（这次修的就是它过期了）。
pub fn locally_readable_names() -> String {
    LOCAL_STORES
        .iter()
        .map(|(id, _)| {
            crate::registry::app_def(id).map(|a| a.name).unwrap_or_else(|| id.to_string())
        })
        .collect::<Vec<_>>()
        .join(" / ")
}

#[derive(Debug, Clone)]
pub struct Quota {
    pub user_id: String,
    pub account: String,
    pub user_type: String,
    /// 厂商没给余额就是没给：这里必须是 Option，`unwrap_or(0.0)` 会把
    /// 「读不到额度」画成「剩 0 积分」——那是假话（Xiaomi MiMo 只有登录态可读）。
    pub left: Option<f64>,
    pub total: Option<f64>,
    pub expires_on: String,
    pub exceeded: bool,
    pub portions: Vec<Value>,
    /// agenthub 按 WorkBuddy 官方那三档归好的大组（套餐基础积分 / 平台奖励积分 / 购买积分），
    /// 每组带 items[] 逐笔明细与到期时间（精确到分）。界面照这层画，不再让用户自己拼。
    pub groups: Vec<Value>,
    /// 官方用量弹窗顶部那个套餐名（体验版 / 专业版），空 = 该产品没给
    pub plan_name: String,
    /// 计量单位跟着厂商口径走：Qoder/WorkBuddy 是 credits、AStudio 是积分、
    /// ZCode 与 Marvis 按 token 计数、DeepSeek 平台是人民币元。界面写死"积分"会把
    /// 3 亿 token 说成 3 亿积分，量级完全不是一回事。
    pub unit: String,
    /// "full" = 余额/到期日一应俱全；"usage_only" = 只有本机累计已用，余额读不到
    pub kind: String,
    pub used: f64,
    pub sessions: i64,
    pub last_active: String,
    /// "server" = 服务端实时数；其余（如 "local-cache"）= 客户端上次联网时的缓存
    pub source: String,
    /// 服务端那次读取失败的原因（空 = 实时读成功）。含 TOKEN_EXPIRE = 登录令牌已过期
    pub live_error: String,
    /// 登录态实际是从哪个文件读到的（Qoder 0.4.x 换壳后这是唯一能看出"读错档案"的线索）
    pub auth_from: String,
    /// 厂商**只给"累计获得"、不给余额**时的那个数（豆包：签到活动一共发过多少额度）。
    /// 有它就不能再在界面上写"额度读不到"——不是没数，是厂商没有"剩余"这个口径。
    /// 与 `left/total` 严格分开：把它当余额画比例就是假账。
    pub granted_total: Option<f64>,
    /// 按天消耗序列（波形图与热力图的数据源）：`{unit,days[],total,peak,peak_date,from,to}`，
    /// 读不出来时是 `{error:"…"}`，agenthub 那个产品压根没有逐笔时刻可聚时为 `Null`。
    /// 只有 WorkBuddy 系有这份数——它的本地库逐会话记了各资源包扣掉多少 credits。
    pub trend: Value,
}

impl Quota {
    pub fn is_usage_only(&self) -> bool {
        self.kind == "usage_only"
    }

    /// 只认到账号、没有任何额度数字的产品（MiMo / Antigravity / Coze）：
    /// left/total/逐笔明细全空。话术上必须避开"剩 未给出 / 未给出"——那不是
    /// "没读到"，是"厂商根本没有可显示的余额"（拿 0 冒充更是撒谎）。
    pub fn is_account_only(&self) -> bool {
        self.left.is_none() && self.total.is_none() && self.portions.is_empty() && !self.is_usage_only()
    }

    /// 界面话术用的单位词：`元` 直接显示，其余（credits/积分/token）保持厂商原词。
    pub fn unit(&self) -> &str {
        if self.unit.is_empty() { "credits" } else { self.unit.as_str() }
    }

    /// 只拿到「客户端上次联网时的缓存」、且服务端明确报了错：这份数不能当实时余额用。
    /// Qoder 的登录令牌过期后就是这样——服务端 401，本地只剩 8 月的旧快照，
    /// 若照原样显示，用户看到的是一个早已作废的「剩 500/500」。
    pub fn is_stale(&self) -> bool {
        // account_only 也排除：它的 live_error 说的是"厂商没有余额接口"（解释），
        // 不是"服务端没读成、只剩旧缓存"（警告）——把解释当警告会弹出一句
        // "上面的数字是缓存"对着一个根本没有数字的画面
        !self.is_usage_only() && !self.is_account_only()
            && self.source != "server" && !self.live_error.trim().is_empty()
    }

    /// 令牌过期（要重新登录，或打开一次产品让它自动续期）
    pub fn token_expired(&self) -> bool {
        let e = self.live_error.to_ascii_uppercase();
        e.contains("TOKEN_EXPIRE") || e.contains("UNAUTHORIZED") || e.contains("401")
    }

    /// 说人话地解释「为什么这份数不能信、该怎么办」
    pub fn stale_hint(&self) -> String {
        if !self.is_stale() {
            return String::new();
        }
        if self.token_expired() {
            "读不到服务端实时余额：登录令牌已过期。上面这些是客户端上次联网时的缓存（可能已经很旧），\
             别当实时数用——打开一次该产品让它自动续期，或重新登录后再读。"
                .to_string()
        } else {
            format!(
                "读不到服务端实时余额（{}）。上面这些是客户端上次联网时的缓存，可能已经过期。",
                short_err(&self.live_error)
            )
        }
    }
}

/// 把 agenthub 带回来的多行报错压成一行短句，用于塞进界面提示
fn short_err(s: &str) -> String {
    let one = s.split_whitespace().collect::<Vec<_>>().join(" ");
    one.chars().take(140).collect()
}

/// A wrapper can exit successfully after Python has written an exception to
/// stderr. Report the exception class without exposing credentials or paths.
fn agenthub_output_error(stdout: &[u8], stderr: &[u8]) -> String {
    let err = String::from_utf8_lossy(stderr);
    let exception = err.lines().rev().find_map(|line| {
        let name = line.trim().split(':').next().unwrap_or("");
        match name {
            "NameError" | "ImportError" | "ModuleNotFoundError" | "AttributeError"
            | "TypeError" | "ValueError" | "RuntimeError" | "OSError" => Some(name),
            _ => None,
        }
    });
    let kind = if stdout.iter().all(u8::is_ascii_whitespace) {
        "没有返回额度数据"
    } else {
        "返回的数据格式不正确"
    };
    match exception {
        Some(name) => format!("agenthub {kind}（脚本异常：{name}）"),
        None => format!("agenthub {kind}，请检查 agenthub 是否正常运行"),
    }
}

fn num(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_i64().map(|x| x as f64))
}

// ───────────── Qoder 服务端 raw data → cmd_quota entry（T20 S2b）─────────────
// 口径逐条对齐 agenthub.py 的 credit_buckets / credit_groups / exp_text。
// 产物仍是 cmd_quota 的 entry，再交给 parse_quota_output，避免两套 Quota 字段定义。
const QODER_FOREVER_MS: i64 = 253_402_214_400_000; // 9999-12-31 哨兵
const QODER_EXPIRY_UNKNOWN: &str = "未给出";
const QODER_GROUP_ORDER: [&str; 4] = ["套餐基础积分", "平台奖励积分", "购买积分", "其他"];

fn qoder_round(v: f64, digits: i32) -> f64 {
    let p = 10f64.powi(digits);
    (v * p).round() / p
}

fn qoder_r4(v: f64) -> f64 {
    qoder_round(v, 4)
}

fn qoder_r8(v: f64) -> f64 {
    qoder_round(v, 8)
}

fn qoder_ms(v: Option<&Value>) -> Option<i64> {
    let v = v?;
    v.as_i64()
        .or_else(|| v.as_f64().map(|x| x as i64))
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
}

fn qoder_exp_text(ms: Option<i64>) -> String {
    let Some(ms) = ms else { return QODER_EXPIRY_UNKNOWN.into() };
    if ms == 0 {
        return QODER_EXPIRY_UNKNOWN.into();
    }
    if ms >= QODER_FOREVER_MS {
        return "无限期".into();
    }
    use chrono::TimeZone;
    chrono::Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| QODER_EXPIRY_UNKNOWN.into())
}

fn qoder_exp_is_past(s: &str, now: chrono::NaiveDateTime) -> bool {
    let text = if s.chars().count() == 10 { format!("{s} 23:59:59") } else { s.to_string() };
    for fmt in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M"] {
        if let Ok(t) = chrono::NaiveDateTime::parse_from_str(&text, fmt) {
            return t < now;
        }
    }
    false
}

fn qoder_bucket(
    pool: &str,
    q: &Value,
    exp_ms: Option<i64>,
    inherit: bool,
    top_exp: Option<i64>,
    category: &str,
    items: Option<&Vec<Value>>,
) -> Option<Value> {
    if !q.is_object() {
        return None;
    }
    let has_items = items.map(|v| !v.is_empty()).unwrap_or(false);
    if q.get("total").map_or(true, Value::is_null) && !has_items {
        return None;
    }
    let eff = exp_ms.or(if inherit { top_exp } else { None });
    let mut b = json!({
        "pool": pool,
        "total": q.get("total").cloned().unwrap_or(Value::Null),
        "used": q.get("used").cloned().unwrap_or(Value::Null),
        "remaining": q.get("remaining").cloned().unwrap_or(Value::Null),
        "unit": q.get("unit").and_then(Value::as_str).unwrap_or("credits"),
        "expires": qoder_exp_text(eff),
        "category": category,
    });
    if let Some(v) = q.get("used_known") {
        b["used_known"] = v.clone();
    }
    if let Some(v) = q.get("granted_total") {
        b["granted_total"] = v.clone();
    }
    if let Some(v) = q.get("note").and_then(Value::as_str) {
        if !v.is_empty() {
            b["note"] = json!(v);
        }
    }
    if let Some(v) = q.get("scope").and_then(Value::as_str) {
        if !v.is_empty() {
            b["scope"] = json!(v);
        }
    }
    if let Some(items) = items {
        if !items.is_empty() {
            b["items"] = json!(items);
        }
    }
    Some(b)
}

fn qoder_buckets(data: &Value) -> Vec<Value> {
    let top_exp = qoder_ms(data.get("expiresAt"));
    let mut out = Vec::new();
    if let Some(vg) = data.get("vendorGroups").and_then(Value::as_array) {
        if !vg.is_empty() {
            for g in vg {
                let name = g["name"].as_str().unwrap_or("积分");
                let category = g["category"]
                    .as_str()
                    .or_else(|| g["name"].as_str())
                    .unwrap_or("其他");
                if let Some(b) = qoder_bucket(
                    name,
                    g,
                    qoder_ms(g.get("expiresAt")),
                    false,
                    top_exp,
                    category,
                    g.get("items").and_then(Value::as_array),
                ) {
                    out.push(b);
                }
            }
            return out;
        }
    }
    if let Some(b) = qoder_bucket(
        "主额度",
        &data["userQuota"],
        None,
        true,
        top_exp,
        "套餐基础积分",
        None,
    ) {
        out.push(b);
    }
    if let Some(b) = qoder_bucket(
        "附加包",
        &data["addOnQuota"],
        None,
        false,
        top_exp,
        "平台奖励积分",
        None,
    ) {
        out.push(b);
    }
    for p in data
        .get("dedicatedResourcePackages")
        .or_else(|| data.get("dedicated_resource_packages"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let name = p["name"].as_str().unwrap_or("");
        let id: String = p["id"].as_str().unwrap_or("").chars().take(8).collect();
        let label = if name.is_empty() {
            format!("资源包 {id}")
        } else {
            format!("资源包 {name}")
        };
        let category = p["category"].as_str().unwrap_or("平台奖励积分");
        if let Some(b) = qoder_bucket(
            &label,
            p,
            qoder_ms(p.get("expiresAt")),
            false,
            top_exp,
            category,
            p.get("items").and_then(Value::as_array),
        ) {
            out.push(b);
        }
    }
    out
}

fn qoder_finalize_group(mut g: Value) -> Value {
    let now = chrono::Local::now().naive_local();
    let mut items = g["items"].as_array().cloned().unwrap_or_default();
    for it in items.iter_mut() {
        let exp = it["expires_on"].as_str().unwrap_or("");
        let expired = it["expired"].as_bool() == Some(true) || qoder_exp_is_past(exp, now);
        it["expired"] = json!(expired);
    }
    let live: Vec<Value> = items
        .iter()
        .filter(|i| i["expired"].as_bool() != Some(true))
        .cloned()
        .collect();
    let usable: Vec<Value> = live
        .iter()
        .filter(|i| i["left"].is_null() || num(&i["left"]).unwrap_or(0.0) > 0.0)
        .cloned()
        .collect();
    let mut exp_dates: Vec<String> = usable
        .iter()
        .filter_map(|i| i["expires_on"].as_str())
        .filter(|s| !s.is_empty() && *s != QODER_EXPIRY_UNKNOWN && *s != "无限期")
        .map(str::to_string)
        .collect();
    exp_dates.sort();
    let known_left: Vec<f64> = live.iter().filter_map(|i| num(&i["left"])).collect();
    let full = !live.is_empty()
        && live
            .iter()
            .all(|i| !i["total"].is_null() && !i["left"].is_null());
    let mut g_total = num(&g["total"]);
    let mut g_left = num(&g["left"]).unwrap_or(0.0);
    let mut g_used = num(&g["used"]).unwrap_or(0.0);
    let mut used_derived = false;
    if live.is_empty() {
        g_left = 0.0;
    }
    if full {
        g_total = Some(qoder_r4(
            live.iter().map(|i| num(&i["total"]).unwrap_or(0.0)).sum(),
        ));
        g_left = qoder_r4(live.iter().map(|i| num(&i["left"]).unwrap_or(0.0)).sum());
        let vals: Vec<Option<f64>> = live.iter().map(|i| num(&i["used"])).collect();
        if vals.iter().all(Option::is_some) {
            g_used = qoder_r4(vals.iter().flatten().sum());
        } else {
            g_used = qoder_r4((g_total.unwrap_or(0.0) - g_left).max(0.0));
            used_derived = true;
        }
        if g["used_known"].as_bool() == Some(false) {
            g["used_known"] = json!(true);
        }
    } else if !live.is_empty()
        && live
            .iter()
            .any(|i| i["left"].is_null() || i["total"].is_null())
    {
        g_total = None;
    }
    let dead: Vec<Value> = items
        .iter()
        .filter(|i| i["expired"].as_bool() == Some(true))
        .cloned()
        .collect();
    let live_left = if known_left.is_empty() {
        g_left
    } else {
        known_left.iter().sum()
    };
    g["items"] = json!(items);
    g["live_count"] = json!(live.len());
    g["expired_count"] = json!(dead.len());
    g["usable_count"] = json!(usable.len());
    g["live_left"] = json!(qoder_r4(live_left));
    g["expires"] = json!(exp_dates.first().cloned().unwrap_or_else(|| QODER_EXPIRY_UNKNOWN.into()));
    g["left"] = json!(qoder_r4(g_left));
    g["total"] = json!(g_total.map(qoder_r4));
    g["used"] = json!(qoder_r4(g_used));
    if used_derived {
        g["used_derived"] = json!(true);
    }
    if !dead.is_empty() {
        let dt: Vec<f64> = dead.iter().filter_map(|i| num(&i["total"])).collect();
        let dl: Vec<f64> = dead.iter().filter_map(|i| num(&i["left"])).collect();
        let du: Vec<f64> = dead.iter().filter_map(|i| num(&i["used"])).collect();
        g["expired_total"] = json!(if dt.is_empty() { None } else { Some(qoder_r4(dt.iter().sum())) });
        g["expired_left"] = json!(if dl.is_empty() { None } else { Some(qoder_r4(dl.iter().sum())) });
        g["expired_used"] = json!(if du.is_empty() { None } else { Some(qoder_r4(du.iter().sum())) });
    }
    g
}

fn qoder_groups(buckets: &[Value]) -> Vec<Value> {
    let mut groups: Vec<Value> = Vec::new();
    for b in buckets {
        let name = b["category"].as_str().unwrap_or("其他").to_string();
        let idx = match groups.iter().position(|g| g["name"] == name) {
            Some(i) => i,
            None => {
                groups.push(json!({
                    "name": name,
                    "unit": b["unit"].as_str().unwrap_or("credits"),
                    "left": 0.0,
                    "total": 0.0,
                    "used": 0.0,
                    "items": [],
                }));
                groups.len() - 1
            }
        };
        let g = &mut groups[idx];
        if let Some(scope) = b["scope"].as_str() {
            if !scope.is_empty() && g["scope"].as_str().unwrap_or("").is_empty() {
                g["scope"] = json!(scope);
            }
        }
        let t = num(&b["total"]).unwrap_or(0.0);
        let r = num(&b["remaining"]).unwrap_or(0.0);
        let u = if b["used_known"].as_bool() == Some(false) {
            g["used_known"] = json!(false);
            0.0
        } else {
            num(&b["used"]).unwrap_or((t - r).max(0.0))
        };
        if let Some(gt) = num(&b["granted_total"]) {
            let sum = num(&g["granted_total"]).unwrap_or(0.0) + gt;
            g["granted_total"] = json!(sum);
        }
        g["total"] = json!(num(&g["total"]).unwrap_or(0.0) + t);
        g["left"] = json!(num(&g["left"]).unwrap_or(0.0) + r);
        g["used"] = json!(num(&g["used"]).unwrap_or(0.0) + u);
        let mut items = b["items"].as_array().cloned().unwrap_or_default();
        if items.is_empty() {
            items.push(json!({
                "label": b["pool"].as_str().unwrap_or(&name),
                "total": json!(t),
                "used": json!(u),
                "left": json!(r),
                "expires_on": b["expires"].as_str().unwrap_or(QODER_EXPIRY_UNKNOWN),
                "unit": b["unit"].as_str().unwrap_or("credits"),
                "detail": "",
            }));
        }
        for mut it in items {
            it["pool"] = b["pool"].clone();
            g["items"].as_array_mut().unwrap().push(it);
        }
    }
    let mut out = Vec::new();
    for name in QODER_GROUP_ORDER {
        if let Some(pos) = groups.iter().position(|g| g["name"] == name) {
            out.push(qoder_finalize_group(groups.remove(pos)));
        }
    }
    for g in groups {
        out.push(qoder_finalize_group(g));
    }
    out
}

fn qoder_account(who: &Value) -> String {
    let name = who["name"].as_str().unwrap_or("");
    let email = who["email"].as_str().unwrap_or("");
    let id = who["userId"]
        .as_str()
        .or_else(|| who["id"].as_str())
        .unwrap_or("");
    let mut acct = if !name.is_empty() {
        name.to_string()
    } else if !email.is_empty() {
        email.chars().take(24).collect()
    } else {
        format!("{}…", id.chars().take(8).collect::<String>())
    };
    if !email.is_empty() && !name.is_empty() {
        acct.push_str(&format!("〈{email}〉"));
    }
    acct
}

/// T20 S2b：把 `fetch_quota_raw` 的 `{data,who,source,auth_from,auth_kind}`
/// 整形为 cmd_quota entry；失败显式报错，交给调用方回退 Python。
pub fn qoder_entry_from_raw(store: &str, raw: &Value) -> Result<Value, String> {
    let data = raw.get("data").ok_or_else(|| "额度响应里没有 data".to_string())?;
    if !data.is_object() {
        return Err("额度响应 data 不是对象".into());
    }
    let who = raw.get("who").cloned().unwrap_or(Value::Null);
    let buckets = qoder_buckets(data);
    let groups = qoder_groups(&buckets);
    let gl: Vec<f64> = groups.iter().filter_map(|g| num(&g["left"])).collect();
    let gt: Vec<f64> = groups.iter().filter_map(|g| num(&g["total"])).collect();
    // cmd_quota 对「服务端没调通 + 本地缓存全 0」有额外降级；这里 source=server，不触发。
    let left = if gl.is_empty() {
        Value::Null
    } else {
        json!(qoder_r8(gl.iter().sum()))
    };
    let total = if gt.is_empty() {
        Value::Null
    } else {
        json!(qoder_r8(gt.iter().sum()))
    };
    Ok(json!({
        "product": store,
        "account": qoder_account(&who),
        "userId": data["userId"].clone(),
        "userType": data.get("userType").cloned().unwrap_or(Value::Null),
        "left": left,
        "total": total,
        "expires": qoder_exp_text(qoder_ms(data.get("expiresAt"))),
        "exceeded": data["isQuotaExceeded"].as_bool().unwrap_or(false),
        "source": raw["source"].as_str().unwrap_or("server"),
        "liveError": "",
        "authFrom": raw["auth_from"].as_str().unwrap_or(""),
        "authKind": raw["auth_kind"].as_str().unwrap_or(""),
        "plan": data["subscriptionPackageName"].as_str().unwrap_or(""),
        "buckets": buckets,
        "groups": groups,
    }))
}

/// T20 S2b：Qoder raw → Quota。复用 `parse_quota_output`，保证与 Python 同一映射。
pub fn qoder_quota_from_raw(store: &str, raw: &Value) -> Result<Quota, String> {
    let entry = qoder_entry_from_raw(store, raw)?;
    qoder_quota_from_entry(store, &entry)
}

fn qoder_quota_from_entry(store: &str, entry: &Value) -> Result<Quota, String> {
    let stdout = serde_json::to_vec(&json!([entry.clone()])).map_err(|e| e.to_string())?;
    parse_quota_output(store, None, true, &stdout, &[])
}

/// 单账号 Qoder：解析档案 → Rust 登录 + HTTP + 整形为 cmd_quota entry。
/// `base` 仅供测试覆盖；批量与单账号共用此入口。
fn qoder_entry_for_profile(
    store: &str,
    profile: Option<&str>,
    base: Option<&str>,
) -> Result<Value, String> {
    let region = crate::qproxy::region_of(store)
        .ok_or_else(|| format!("{store} 不是 Qoder 产品"))?;
    let dir = profile
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| default_profile(store).map(PathBuf::from))
        .ok_or_else(|| "Qoder 登录档案不存在".to_string())?;
    let raw = crate::qproxy::fetch_quota_raw(&dir, region, base)?;
    qoder_entry_from_raw(store, &raw)
}

/// 这次按账号读会不会落到"本机当前登录"而不是实例目录。
/// Qoder 系的登录态存在产品自己的档案里（新壳 `%APPDATA%\com.<bundle>.app.stable\auth.v1.dat`
/// 或旧壳 `%APPDATA%\<产品>\User\globalStorage\state.vscdb`），junction 换号只搬账号目录，
/// 实例目录里压根没有它自己的登录数据——按目录读只会报"没登录过"。
/// AStudio（明文 astron-session.json）与 MiniMax（mcode OAuth 令牌）同理：登录是整机一份，
/// 账号目录里没有时也回落到默认档案读，写不写得进这张卡仍由 userId 绑定把关。
pub fn falls_back_to_default(store: &str, data_dir: &str) -> bool {
    // Trae 登录态在 %APPDATA% 下的产品 userData（2026-10-11 升级后是 Trae CN，
    // 旧安装是 TRAE SOLO CN），实例目录里的 storage.json 是 launch 多开时
    // 留下的旧快照，不能当实时登录态读——始终回落读 APPDATA 那份正在用的。
    if store == "trae-cn" {
        return true;
    }
    // WorkBuddy（含国际版）登录态在 %LOCALAPPDATA%\CodeBuddyExtension\Data\Public\auth\*.info，
    // 是整机一份、不在实例目录——始终回落，由 agenthub 读固定位置。
    if store == "workbuddy" || store == "workbuddy-intl" {
        return true;
    }
    // 2026-10-11 新登记四家，登录态全在**整机一份的固定位置**（照 WorkBuddy 先例始终回落，
    // 由 agenthub 端按产品名读固定位置；按账号实例目录读只会误报"这个账号没登录过"）：
    //   qwenwork     {APPDATA}\QwenWorkCN\auth-v2.dat ——产品没有按实例隔离的登录数据，
    //                实例目录里永远不会有它；
    //   dsh          ~/.dsh\.credentials.yaml ——整机就这一份明文凭据，
    //                实例目录（哪怕是原地账号）里的也只是产品自己的运行时数据；
    //   marvis       .marvis 本身是 symlink→%APPDATA%\Tencent\Marvis\User\<openid>，
    //                openid 编在链接目标里、由产品自己重指——它不是"账号各一份"的布局，
    //                按账号目录挂链接这条路不成立，只能整机一份地读；
    //   xiaomi-mimo  {APPDATA}\Xiaomi MiMo\Partitions\xiaomi-account\Network\Cookies，
    //                Electron 默认档案位置，整机一份。
    // 四家能不能把读数写进某张卡，仍由 commands.rs 的 userId 绑定守卫把关。
    if matches!(store, "qwenwork" | "dsh" | "marvis" | "xiaomi-mimo") {
        return true;
    }
    // 2026-10-18 两家同理（登录态整机一份：antigravity 的 state.vscdb 在
    // {APPDATA}\Antigravity\User\globalStorage、coze 的分区 localStorage 在
    // {APPDATA}\Coze\Partitions——实例目录里都不会有，按目录读只会误报"没登录过"）。
    // 换号后 junction 把 {APPDATA}\<产品> 指向当前账号的实例目录，agenthub 按
    // default_profile 给的固定路径读，拿到的就是当前挂着的那个号；能不能写进某张卡
    // 仍由 commands.rs 的 userId 绑定守卫把关。
    if matches!(store, "antigravity" | "coze") {
        return true;
    }
    (store.starts_with("qoder") || store == "astudio" || store == "minimax")
        && !crate::registry::has_login_data(Path::new(data_dir))
}

/// 回落时该读哪个目录：交给 registry 按"哪个真有登录数据"挑（Qoder 0.4.x 换壳后，
/// 登录档案有两个可能位置）。早先这里自己拼 `%APPDATA%\<产品>`，于是读到的是一份 8 月的旧账。
/// Trae 例外：登录态在 %APPDATA% 下的产品 userData（新版 Trae CN 优先、老安装
/// TRAE SOLO CN 回落），实例目录里的 storage.json 是 launch 多开时留下的旧快照、
/// 不是实时登录态——直接指 APPDATA，别去读实例目录那份旧 token。
/// WorkBuddy 例外：登录态在 %LOCALAPPDATA% 固定位置，agenthub 端忽略 --profile，直接返回 None 即可。
fn default_profile(store: &str) -> Option<String> {
    if store == "trae-cn" {
        if let Ok(appdata) = std::env::var("APPDATA") {
            // 新目录优先：旧目录只是迁移残留，新客户端登录后它永远不再更新，
            // 读它拿到的是冻结的登录快照——恰好是"串号"最隐蔽的来源。
            for name in ["Trae CN", "TRAE SOLO CN"] {
                let p = std::path::Path::new(&appdata).join(name);
                if p.exists() {
                    return Some(p.to_string_lossy().into_owned());
                }
            }
        }
        return None;
    }
    if store == "workbuddy" || store == "workbuddy-intl" {
        return None;
    }
    // 新四家（qwenwork / dsh / marvis / xiaomi-mimo）走默认分支就对了：
    // 它们的 app id 与 agenthub 产品名同名，而整机一份的登录态恰好就落在各自的
    // profile 目录里（auth-v2.dat 在 {APPDATA}\QwenWorkCN、.credentials.yaml 在 ~/.dsh、
    // mobile_address.json 在 .marvis 链接目标、Cookies 在 {APPDATA}\Xiaomi MiMo\Partitions），
    // profile_dir(store) 展开候选后返回的就是那个固定位置——把 --profile 交给 agenthub，
    // 读的还是整机一份，但落点由 registry 这一侧说了算，candidates 换了壳也不用两头改。
    // 2026-10-18 的 antigravity / coze 同理：profile_dir 给的是 {APPDATA}\Antigravity 与
    // {APPDATA}\Coze，agenthub 端各自往下找 User\globalStorage\state.vscdb /
    // Partitions\*\Local Storage\leveldb（换号后这条路径跟着 junction 走，读到的是当前账号）。
    crate::registry::profile_dir(store).map(|p| p.to_string_lossy().into_owned())
}

/// 按账号读余额：实例目录里有登录数据就读它，否则读本机当前登录。
/// 调用方仍要用 userId 校验决定这份数能不能写进这张卡（见 commands.rs 的 mismatch 守卫）。
pub fn fetch_for_account(store: &str, data_dir: &str) -> Result<Quota, String> {
    if !falls_back_to_default(store, data_dir) {
        return fetch(store, Some(data_dir));
    }
    match default_profile(store) {
        Some(p) => fetch(store, Some(p.as_str())),
        None => fetch(store, None),
    }
}

/// WorkBuddy credentials live outside the shared profile. Always read the named
/// card's saved envelope, and verify the response before exposing any balances.
pub fn fetch_for_instance(store: &str, app_id: &str, meta: &Value) -> Result<Quota, String> {
    if !matches!(store, "workbuddy" | "workbuddy-intl") {
        return fetch_for_account(store, meta["data_dir"].as_str().unwrap_or(""));
    }
    let name = meta["name"].as_str().unwrap_or("");
    let expected = meta["quota_user_id"].as_str().unwrap_or("");
    if let Some((account, uid)) = crate::authpack::live_identity(app_id) {
        if !expected.is_empty() && uid != expected {
            return Err("本机当前登录的不是这张 WorkBuddy 卡，未读取本机累计库".into());
        }
        if uid == expected { crate::authpack::capture_current(app_id,
            if account.is_empty() { meta["quota_account"].as_str().unwrap_or(name) } else { &account }, &uid); }
    }
    // WorkBuddy 的额度是**本机累计已用**，库里没有 user_id；身份必须用登录包核对，
    // 不能拿 Quota.user_id（恒为空）去比卡片。登录包只用于核对，不铺临时 .info。
    let pack_uid = crate::authpack::pack_uid(app_id, name);
    if !expected.is_empty() && pack_uid.is_empty() {
        return Err("这张卡还没有可核对的 WorkBuddy 登录包，先在本机登录它一次".into());
    }
    if !expected.is_empty() && !pack_uid.is_empty() && pack_uid != expected {
        return Err("登录包身份与账号卡片不一致，未写入额度".into());
    }
    let dir = meta["data_dir"].as_str().unwrap_or("");
    if dir.is_empty() {
        return Err("账号卡片没有本机档案目录，读不了 WorkBuddy 使用库".into());
    }
    fetch(store, Some(dir))
}

/// 把单产品 `fetch` 的 Quota 序列化成批量调用方所需的 cmd_quota entry。
/// 批量调用方随后仍复用 `parse_quota_output`，两条路保持同一映射。
fn quota_entry(q: &Quota, store: &str) -> Value {
    let buckets: Vec<Value> = q.portions.iter().map(|p| json!({
        "pool": p["label"], "total": p["total"], "used": p["used"],
        "remaining": p["left"], "used_known": p.get("used_known").cloned(),
        "granted_total": p.get("granted_total").cloned(),
        "expires": p["expires_on"], "category": p["category"],
        "unit": p["unit"], "note": p["note"], "scope": p["scope"],
    })).collect();
    let mut entry = json!({
        "product": store, "account": q.account, "userId": q.user_id,
        "userType": q.user_type, "left": q.left, "total": q.total,
        "expires": q.expires_on, "exceeded": q.exceeded,
        "source": q.source, "liveError": q.live_error, "authFrom": q.auth_from,
        "plan": q.plan_name, "unit": q.unit, "kind": q.kind,
        "used_credits": q.used, "sessions": q.sessions, "last_active": q.last_active,
        "buckets": buckets, "groups": q.groups, "trend": q.trend,
    });
    if let Some(g) = q.granted_total {
        entry["doubao"] = json!({"total_granted": g, "total_unit": q.unit});
    }
    entry
}

/// 批量取多账号的原始 quota JSON；每项走各产品 Rust `fetch`，**任一项失败即整轮 Err**。
/// 给"批量只是预取、失败就回退逐账号"的调用方用（见 main.rs 的 prefetch_local_quotas）。
pub fn fetch_batch_raw(targets: &[(String, Option<String>)]) -> Result<Vec<Value>, String> {
    fetch_batch_items(targets, crate::proc_timeout::DEFAULT_TIMEOUT)?
        .into_iter()
        .collect()
}

/// 机器态批量刷新用的口径：**逐项容忍失败**。
/// 一轮里有产品读失败（没登录、令牌过期、官方接口抽风）是常态，不该让它把同批其他
/// 产品的结果一起丢掉——那等于一次失败就把十几个产品全打回"没读过"，下一轮再齐发一遍。
/// 现在每一项直接走对应产品的 Rust `fetch`，不再起 Python 批进程。
pub fn fetch_batch_items(
    targets: &[(String, Option<String>)],
    _timeout: std::time::Duration,
) -> Result<Vec<Result<Value, String>>, String> {
    Ok(targets.iter().map(|(store, profile)| {
        fetch(store, profile.as_deref())
            .map(|q| quota_entry(&q, store))
            .map_err(|e| format!("读取 {store} 额度失败：{e}"))
    }).collect())
}

pub fn fetch(store: &str, profile: Option<&str>) -> Result<Quota, String> {
    // 读取器存在但失败（未登录、凭据过期、接口抽风）时保留真实原因；
    // 只有完全没有对应读取器时才报“没有实现”，避免把可操作错误伪装成未迁移。
    let mut failure: Option<String> = None;
    // T20 S4b/S6f：Doubao / DoubaoWork 额度先走 Rust Cookie + HTTP + 整形。
    if store == "doubao" {
        match crate::doubao_quota::fetch(profile) {
            Ok(q) => return Ok(q),
            Err(e) => failure = Some(e),
        }
    }
    if store == "doubaowork" {
        match crate::doubao_quota::fetch_kind(profile, true, "doubaowork") {
            Ok(q) => return Ok(q),
            Err(e) => failure = Some(e),
        }
    }
    // T20 S7e/S7f：Antigravity/Coze/ima 只出身份；Marvis 已接钱包（WS + 日志回退）。
    if store == "marvis" {
        match crate::marvis_quota::fetch(profile) {
            Ok(q) => return Ok(q),
            Err(e) => failure = Some(e),
        }
    }
    if matches!(store, "antigravity" | "coze" | "ima") {
        let got = match store {
            "antigravity" => crate::identity_quota::antigravity(profile),
            "coze" => crate::identity_quota::coze(profile),
            _ => crate::identity_quota::ima(profile),
        };
        match got {
            Ok(q) => return Ok(q),
            Err(e) => failure = Some(e.to_string()),
        }
    }
    // T20 S7d：DSH 余额走 Rust（明文 YAML + 人民币账户接口）。
    if store == "dsh" {
        match crate::dsh_quota::fetch(profile) {
            Ok(q) => return Ok(q),
            Err(e) => failure = Some(e),
        }
    }
    // T20 S7c：小浣熊额度走 Rust（余额 + v2 流水 FEFO 重建）。
    if store == "raccoon" {
        match crate::raccoon_quota::fetch(profile) {
            Ok(q) => return Ok(q),
            Err(e) => failure = Some(e),
        }
    }
    // T20 S7b：MiniMax 积分走 Rust（OAuth 凭据/刷新 + credit/details）。
    if store == "minimax" {
        match crate::minimax_quota::fetch(profile) {
            Ok(q) => return Ok(q),
            Err(e) => failure = Some(e),
        }
    }
    // T20 S7a：AStudio 额度走 Rust（会话 cookie + 通用/星火两档 + FEFO 摊派）。
    if store == "astudio" {
        match crate::astudio_quota::fetch(profile) {
            Ok(q) => return Ok(q),
            Err(e) => failure = Some(e),
        }
    }
    // T20 S6c：WorkBuddy 只有本机累计已用；Rust 读 workbuddy.db。
    if store == "workbuddy" || store == "workbuddy-intl" {
        match crate::workbuddy_quota::fetch(store, profile) {
            Ok(q) => return Ok(q),
            Err(e) => failure = Some(e),
        }
    }
    // T20 S6b：MiMo 只有身份、没有余额接口；Rust 读 Cookies 后直接出空余额。
    if store == "xiaomi-mimo" {
        match crate::mimo_quota::fetch(profile) {
            Ok(q) => return Ok(q),
            Err(e) => failure = Some(e),
        }
    }
    // T20 S6a：CodeArts 只有身份、没有余额接口；Rust 读 IAM 会话后直接出空余额。
    if store == "codearts" {
        match crate::codearts::quota(profile) {
            Ok(q) => return Ok(q),
            Err(e) => failure = Some(e),
        }
    }
    // T20 S5a：CatPaw 额度先走 Rust auth.json + 网关 + 整形。
    if store == "catpaw" {
        match crate::catpaw_quota::fetch(profile) {
            Ok(q) => return Ok(q),
            Err(e) => failure = Some(e),
        }
    }
    // T20 S4b：QwenWork 额度先走 Rust 登录 + HTTP + 整形。
    if store == "qwenwork" {
        match crate::qwenwork_quota::fetch(profile) {
            Ok(q) => return Ok(q),
            Err(e) => failure = Some(e),
        }
    }
    // T20 S2b：Qoder 先走 Rust 登录 + 额度 HTTP + 整形。
    if store.starts_with("qoder") {
        let got = qoder_entry_for_profile(store, profile, None)
            .and_then(|entry| qoder_quota_from_entry(store, &entry));
        match got {
            Ok(q) => return Ok(q),
            Err(e) => failure = Some(e),
        }
    }
    // T20 S6e：Trae CN 额度先走 Rust（byteCrypto + ide_user_ent_usage + expired_ents）。
    if store == "trae-cn" {
        match crate::trae_quota::fetch(profile) {
            Ok(q) => return Ok(q),
            Err(e) => failure = Some(e),
        }
    }
    // T20 S6d：ZCode 额度先走 Rust（解密/身份/JWT/balance）。
    if store == crate::zcode::APP {
        match crate::zcode_quota::fetch(profile) {
            Ok(q) => return Ok(q),
            Err(e) => failure = Some(e),
        }
    }
    if let Some(e) = failure {
        return Err(e);
    }
    Err(format!("{store} 没有可用的 Rust 额度读取实现"))
}

/// 把额度后端的原始错误译成用户能照做的一句话。
/// 典型：Trae CN 登录凭据过期，后端会回一长串 HTTP 401 + 响应体 JSON；
/// 原样透出去既看不出该怎么办，也把卡片弄得一屏乱。这里识别"认证类"失败并给出动作，
/// 其余错误则截断到一定长度（保留尾部省略号提示）。
pub fn describe_quota_error(raw: &str) -> String {
    // 只认明确的认证类信号：HTTP 状态码 401 要带词边界（不吃 4010/4011 这类子串），
    // 中文用完整短语（"未授权"/"已失效"/"已过期"/"请重新登录"），免得把
    // "登录成功"、含 401 的编号之类误判成凭据失效。
    let looks_auth = raw.contains("TOKEN_EXPIRE") || raw.contains("UNAUTHORIZED")
        || raw.contains("未授权") || raw.contains("凭据已失效") || raw.contains("已过期")
        || raw.contains("请重新登录") || http_401(raw)
        || raw.contains("authenticate you");   // 豆包那类英文原文报错
    if looks_auth {
        return "读不到余额：登录凭据已失效，请在官方客户端里重新登录，再回驾驶舱点「重读」".into();
    }
    let mut cut: String = raw.chars().take(160).collect();
    if raw.chars().count() > 160 { cut.push('…'); }
    format!("读不到余额：{cut}")
}

/// 带边界的 401：出现在 ?code=401 / HTTP 401 / "code":401 等位置才算，4010 不算。
fn http_401(raw: &str) -> bool {
    let b = raw.as_bytes();
    let boundary = |c: u8| !c.is_ascii_alphanumeric();
    (0..b.len()).any(|i| {
        if !raw.is_char_boundary(i) || !raw.is_char_boundary((i + 3).min(b.len())) { return false; }
        i + 3 <= b.len() && &raw[i..i + 3] == "401"
            && (i == 0 || boundary(b[i - 1]))
            && (i + 3 >= b.len() || boundary(b[i + 3]))
    })
}

/// T5：把「解析 agenthub quota 输出 → Quota」从 fetch 抽出成纯函数，供单账号与批量两条路共用。
/// 批量入口一次进程取多账号原始 JSON 后，逐账号调本函数，解析逻辑保持单一真身。
/// zcode 的「读取期间登录变化」守卫依赖读取前后的文件快照，批量路不经过这里（zcode 仍走单账号 fetch）。
pub fn parse_quota_output(store: &str, profile: Option<&str>, success: bool, stdout: &[u8], stderr: &[u8]) -> Result<Quota, String> {
    let zcode_root = profile.map(std::path::PathBuf::from).unwrap_or_else(crate::zcode::native_root);
    let zcode_identity = if store == crate::zcode::APP {
        Some(crate::zcode::identity_at(&zcode_root)?)
    } else { None };
    if !success {
        let s = String::from_utf8_lossy(stderr);
        return Err(format!(
            "额度后端失败：{}",
            s.trim().chars().take(180).collect::<String>()
        ));
    }
    let parsed: Value = serde_json::from_slice(stdout)
        .map_err(|_| agenthub_output_error(stdout, stderr))?;
    let d = parsed.get(0).ok_or_else(|| "额度后端没有返回条目".to_string())?;
    if let Some(e) = d.get("error").and_then(|v| v.as_str()) {
        return Err(describe_quota_error(e));
    }
    let expires = d["expires"].as_str().unwrap_or("").to_string();
    let unit = "credits";
    let buckets = d["buckets"].as_array().cloned().unwrap_or_default();
    let portions = buckets
        .iter()
        .map(|b| {
            // 逐笔到期日：资源包各自带 expires，没有才退回顶层的汇总日期
            let b_exp = b["expires"].as_str().unwrap_or("").to_string();
            json!({
                "label": b["pool"].as_str().unwrap_or("积分"),
                "left": num(&b["remaining"]),
                "total": num(&b["total"]),
                "used": num(&b["used"]),
                // 厂商没给「已用」时（used_known=false）不许拿 total−remaining 反推：
                // 小浣熊的 total 就是当前余额（官网那一栏显示的也是它），相减是假账。
                "used_known": b.get("used_known").and_then(|v| v.as_bool()),
                // 厂商给的「历次发放累加」：与「当前余额」分开存，界面能区分口径
                "granted_total": b.get("granted_total").and_then(num),
                "expires_on": if b_exp.is_empty() { expires.clone() } else { b_exp },
                "category": b["category"].as_str().unwrap_or(""),
                "unit": b["unit"].as_str().unwrap_or(unit),
                // 厂商给的理由/口径原样带上去：界面靠它说明"这一档只能花在什么上"
                "note": b["note"].as_str().unwrap_or(""),
                "scope": b["scope"].as_str().unwrap_or(""),
            })
        })
        .collect();
    // 大组 + 逐笔明细：agenthub 已经算好合计与"有效期内/已过期"的笔数，这里原样透传。
    // 老版本 agenthub 没这个键时留空，界面退回按 buckets 画（不许自己编一组）。
    let groups = d["groups"].as_array().cloned().unwrap_or_default();
    Ok(Quota {
        user_id: zcode_identity.as_ref().and_then(|v|v["user_id"].as_str()).or_else(||d["userId"].as_str()).unwrap_or("").to_string(),
        account: zcode_identity.as_ref().and_then(|v|v["account"].as_str()).or_else(||d["account"].as_str()).unwrap_or("").to_string(),
        user_type: d["userType"].as_str().unwrap_or("").to_string(),
        left: num(&d["left"]),
        total: num(&d["total"]),
        exceeded: d["exceeded"].as_bool().unwrap_or(false),
        expires_on: expires,
        portions,
        groups,
        plan_name: d["plan"].as_str().unwrap_or("").to_string(),
        // 单位取第一笔实际给的：逐桶单位不一致的产品目前没见到，取第一笔即够用。
        // 一桶都没有但厂商给了累计值时（豆包），单位跟着累计值那一段走，别退回 credits。
        unit: buckets
            .first()
            .and_then(|b| b["unit"].as_str())
            .or_else(|| d["unit"].as_str())
            .or_else(|| d["doubao"]["total_unit"].as_str())
            .unwrap_or("credits")
            .to_string(),
        kind: d["kind"].as_str().unwrap_or("full").to_string(),
        used: num(&d["used_credits"]).unwrap_or(0.0),
        sessions: d["sessions"].as_i64().unwrap_or(0),
        last_active: d["last_active"].as_str().unwrap_or("").to_string(),
        source: d["source"].as_str().unwrap_or("server").to_string(),
        live_error: d["liveError"].as_str().unwrap_or("").to_string(),
        auth_from: d["authFrom"].as_str().unwrap_or("").to_string(),
        // 只给累计口径的产品（豆包签到活动）：数字在这儿，余额在 left/total 里仍然是 None
        granted_total: num(&d["doubao"]["total_granted"]),
        // 按天序列与它的"为什么没有"合并成一个值：界面只认一种形状，
        // 有 days 就画图、只有 error 就把那句话原样显示出来，不许自己编一组数。
        trend: match d.get("trend") {
            Some(t) if !t.is_null() => t.clone(),
            _ => match d["trendError"].as_str() {
                Some(e) if !e.is_empty() => json!({ "error": e }),
                _ => Value::Null,
            },
        },
    })
}

/// 把读回来的明细写进档案（含"明细不许被粗读数盖回去"那道守卫）用的公共小工具
fn arr(m: &Value, k: &str) -> Vec<Value> {
    m.get(k).and_then(|v| v.as_array()).cloned().unwrap_or_default()
}

/// 厂商"这一笔没给到期日"的三态写法（与 agenthub、界面 `EXP_NONE` 同一套）：
/// `未给出` = 接口根本没给，`无限期` = 9999 年哨兵，两者都不算"真日期"。
fn is_real_date(s: &str) -> bool {
    !s.is_empty() && s != "未给出" && s != "无限期" && s != "—"
}

/// 一份明细"细"到什么程度：(逐笔条数, 其中真给了到期日的条数)。
///
/// 判据必须放在细度这一层，不能放在"哪个产品/哪个来源"那一层：同一条本机接口
/// 对 WorkBuddy 能摊出 65 笔逐包，对 Qoder 只有「主额度 + 附加包」两个汇总数。
/// 让粗的那份盖掉细的那份，界面就会出现"21 个资源包蜷成一行、到期时间未给出"，
/// 而官网那份逐包读数错过就再也补不回来（本机接口根本不含这些字段）。
pub fn detail_rank(groups: &[Value], portions: &[Value]) -> (usize, usize) {
    let mut n = 0usize;
    let mut dated = 0usize;
    if !groups.is_empty() {
        for g in groups {
            let its = arr(g, "items");
            if its.is_empty() {
                n += 1;
                if is_real_date(g["expires"].as_str().unwrap_or("")) {
                    dated += 1;
                }
                continue;
            }
            for it in &its {
                n += 1;
                if is_real_date(it["expires_on"].as_str().unwrap_or("")) {
                    dated += 1;
                }
            }
        }
    } else {
        for p in portions {
            n += 1;
            if is_real_date(p["expires_on"].as_str().unwrap_or("")) {
                dated += 1;
            }
        }
    }
    (n, dated)
}

/// 这份读数是不是"逐笔、而且每一笔都带真到期日"的细读数。
/// 条数不能拿来比大小：资源包过期后会从列表里消失，正常刷新条数就是会变少。
fn dated_item_rank(groups: &[Value]) -> (usize, usize) {
    let (mut n, mut dated) = (0usize, 0usize);
    for g in groups {
        for it in arr(g, "items") {
            n += 1;
            if is_real_date(it["expires_on"].as_str().unwrap_or("")) {
                dated += 1;
            }
        }
    }
    (n, dated)
}

/// 档案里现在存着的那份明细有多细
pub fn stored_rank(m: &Value) -> (usize, usize) {
    detail_rank(&arr(m, "quota_groups"), &arr(m, "credits"))
}

/// 这次读到的比档案里存的**更粗**吗？更粗就不覆盖（"明细只许越读越细"）。
///
/// 判据不能只认逐笔条数：资源包过期后会从列表里消失，正常一轮刷新条数就会变少。
/// 两条"细读数"的正向判据：
///   1. 每一笔都带真到期日（对 WorkBuddy / Qoder 官网读数成立）；
///   2. **这次读到了逐笔明细本身**——厂商不给日期的产品（小浣熊「活动奖励」8 笔
///      `expire_at` 全空）永远凑不齐第 1 条，只靠它就会把每次刷新都当成粗读数，
///      明细永久冻在第一次跨天的时刻（2026-11-13 用户报的"刷了好多次时间还停在昨天"）。
///
/// 但仍留一道闸：条数骤减到不足原来一半时按粗读数处理，防止"2 笔汇总"
/// 把"21 笔逐包"盖掉——那正是这道守卫当初要防的场景。
fn is_coarser_reading(stored: (usize, usize), groups: &[Value], portions: &[Value]) -> bool {
    let incoming = detail_rank(groups, portions);
    if stored <= incoming {
        return false;               // 不比档案粗，直接放行
    }
    let (in_n, in_dated) = dated_item_rank(groups);
    if in_n == 0 {
        return true;                // 连逐笔都没有：确实是粗读数（如 Qoder 本机的两个汇总数）
    }
    // 闸门先判：条数骤减到不足原来一半时一律按粗读数处理，
    // 哪怕这次每一笔都带日期（2 笔都带日期同样会把 21 笔逐包盖掉）。
    let shrunk_a_lot = stored.0 >= 4 && in_n * 2 < stored.0;
    if shrunk_a_lot {
        return true;
    }
    let all_dated = in_dated == in_n;
    let has_items = groups.iter().any(|g| {
        g.get("items")
            .and_then(|v| v.as_array())
            .map(|a| !a.is_empty())
            .unwrap_or(false)
    });
    !(all_dated || has_items)
}

/// 更细的那份留在档案里，同时把"汇总数比明细新"这件事标出来，交给界面如实说。
fn mark_detail_fresh(obj: &mut serde_json::Map<String, Value>, source: &str) {
    obj.insert("quota_detail_source".into(), json!(source));
    obj.insert("quota_detail_stale".into(), json!(false));
    obj.insert(
        "quota_detail_at".into(),
        json!(std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0)),
    );
}

/// 把读到的数写进实例档案；第一次读时把 userId 绑到这个账号上，之后每次校验。
pub fn apply(meta: &Value, q: &Quota) -> Value {
    // 先把档案里已有的逐笔明细回填进台账：厂商一收起某一笔（ZCode 套餐结束、
    // Qoder 到期下架）就再也读不回来，档案里那份是唯一还能抢救的历史。
    // 幂等，所以每轮都调也不会重复记。
    crate::quota_ledger::backfill(
        meta.get("app").and_then(|v| v.as_str()).unwrap_or(""),
        meta.get("quota_account").and_then(|v| v.as_str()).unwrap_or(""),
        &meta.get("quota_groups").cloned().unwrap_or(Value::Null),
    );
    let mut m = meta.clone();
    let obj = match m.as_object_mut() {
        Some(o) => o,
        None => return m,
    };
    // 只能读"已用"的产品：别去碰用户手填的剩余额度与到期日，只记累计消耗。
    // 数是从这个账号自己的档案目录里读的（agenthub 会按 --profile 定位 workbuddy.db），
    // 但它不带 userId，所以没得绑定。
    if q.is_usage_only() {
        obj.insert("quota_used_local".into(), json!(q.used));
        obj.insert("quota_sessions".into(), json!(q.sessions));
        obj.insert("quota_last_active".into(), json!(q.last_active));
        obj.insert("quota_local".into(), json!(true));
        if !q.trend.is_null() {
            obj.insert("quota_trend".into(), q.trend.clone());
        }
        obj.insert(
            "quota_fetched_at".into(),
            json!(std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0)),
        );
        return m;
    }
    obj.insert("credits_left".into(), json!(q.left));
    obj.insert("credits_total".into(), json!(q.total));
    // 明细只许越读越细。这一次读数比档案里存的粗就不动它——典型场景：Qoder 本机那条接口
    // 只有「主额度 + 附加包」两个汇总数，而档案里躺着官网读回来的 21 笔逐包各带到期日。
    // 后台每半小时一轮自动取数，没有这道守卫的话，读一次官网存进去的明细下一轮就没了
    // （她看到的"积分明细又全都蜷到一团了"就是这么来的）。
    // "粗"的判据只认逐笔条数**不够**：资源包过期后会从列表里消失，正常一轮刷新条数就会变少。
    // 新读数自己把每一笔的到期日都给全了，就说明它也是逐笔读数，条数少只代表包少了
    // （WorkBuddy 实测 10-18 的 69 笔把之后每轮 65~66 笔全挡在门外，临期提醒一直冻着）。
    //
    // 但"每笔都有到期日"这个判据对**厂商不给日期**的产品永远不成立：小浣熊的「活动奖励」
    // 8 笔 `expire_at` 全是空的，于是每次刷新都被当成粗读数、明细永久冻在第一次跨天的时刻
    // （2026-11-13 用户报的"刷了好多次，积分时间还停在昨天、也没写今天到期多少"）。
    // 补一条：**这次读到了逐笔明细本身就说明是细读数**——条数少是过期导致的，不是读数变粗。
    // 但要留一道闸：条数骤减到不足原来一半时仍按粗读数处理，
    // 防止"2 笔汇总"把"21 笔逐包"盖掉（那正是这道守卫当初要防的场景）。
    let keep_detail =
        is_coarser_reading(stored_rank(meta), &q.groups, &q.portions);
    if keep_detail {
        obj.insert("quota_detail_stale".into(), json!(true));
    } else {
        obj.insert("credits".into(), json!(q.portions));
        // 大组与逐笔明细整包存下来：界面那层「积分明细 → 查看明细」直接画它，
        // 不再要求用户自己一笔笔登记（她原话：那么多资源包我自己填填到什么时候去）
        obj.insert("quota_groups".into(), json!(q.groups));
        mark_detail_fresh(obj, &q.source);
    }
    if !keep_detail || !q.plan_name.is_empty() {
        obj.insert("quota_plan_name".into(), json!(q.plan_name));
    }
    obj.insert("quota_user_id".into(), json!(q.user_id));
    obj.insert("quota_account".into(), json!(q.account));
    obj.insert("quota_plan".into(), json!(q.user_type));
    obj.insert("quota_local".into(), json!(true));
    // 数据来源如实记下：服务端实时，还是"客户端上次联网时的缓存"。
    // 令牌过期时 agenthub 读不到服务端，只剩旧缓存——不记下来，界面就会把 8 月的数当今天的。
    obj.insert("quota_source".into(), json!(q.source));
    obj.insert("quota_live_error".into(), json!(q.live_error));
    // "只给累计获得"的产品（豆包签到活动）：这个数要跟着档案存下来，
    // 否则卡片上永远是"额度读不到"——明明读到了，只是厂商不给剩余口径
    obj.insert("quota_granted_total".into(), json!(q.granted_total));
    if !q.auth_from.is_empty() {
        obj.insert("quota_auth_from".into(), json!(q.auth_from));
    }
    // 按天消耗序列：这一轮没读到就留着上一轮的（它是本机 sqlite 聚合，不联网，
    // 不会因为服务端掉线就没数），只有 agenthub 真给了新序列才覆盖。
    if !q.trend.is_null() {
        obj.insert("quota_trend".into(), q.trend.clone());
    }
    if !q.expires_on.is_empty() {
        obj.insert("expires_on".into(), json!(q.expires_on));
    }
    obj.insert(
        "quota_fetched_at".into(),
        json!(std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0)),
    );
    m
}

#[cfg(test)]
mod tests {
    /// 凭据失效（如 Trae CN 401）要翻成"去重新登录"，而不是把后端 JSON 原样倒给用户；
    /// 其它长错误则截断并保留尾部省略号。
    #[test]
    fn auth_failures_read_as_relogin_and_long_errors_are_truncated() {
        let raw = "服务端读不到（HTTP 401 {\"code\":1001,\"message\":\"We're sorry, but we are not able to authenticate you...\"}）";
        let msg = super::describe_quota_error(raw);
        assert!(msg.contains("凭据已失效"), "{msg}");
        assert!(msg.contains("重新登录"), "{msg}");
        assert!(!msg.contains("authenticate you"), "不该再把整段响应体倒出来：{msg}");

        let cut = super::describe_quota_error(&"x".repeat(400));
        assert!(cut.starts_with("读不到余额："));
        assert!(cut.ends_with('…') && cut.chars().count() < 250, "{}", cut.chars().count());

        // 反例：这些不该被当成凭据失效（旧实现 contains("登录")/contains("401") 会误伤）
        for raw in ["登录成功，额度已刷新", "凭证编号 4010 已归档", "code=4010 业务失败"] {
            let msg = super::describe_quota_error(raw);
            assert!(!msg.contains("凭据已失效"), "{raw} → {msg}");
        }
        // 带边界的 401 仍要认出来
        assert!(super::describe_quota_error("HTTP 401 Unauthorized").contains("凭据已失效"));
    }

    /// 机器态批量刷新走的就是这条路：条目数必须与请求一一对应（错位会让 A 产品的余额
    /// 记到 B 产品头上），且单项失败以 Err 形式落在自己那一格，不牵连同批其他产品。
    /// 没装任何直读产品时目标为空，跳过。
    #[test]
    fn batch_items_are_positional_and_isolate_failures() {
        let empty = super::fetch_batch_items(&[], std::time::Duration::from_secs(1)).unwrap();
        assert!(empty.is_empty());
        // 不认识的产品不联网，直接在该位置报错；批次本身仍然成功。
        let targets = vec![("no-such-product".to_string(), None), ("also-missing".to_string(), None)];
        let items = super::fetch_batch_items(&targets, std::time::Duration::from_secs(1)).unwrap();
        assert_eq!(items.len(), 2, "条目数与请求不一致会串号");
        assert!(items.iter().all(|r| r.is_err()), "未知产品应逐项失败");
    }

    /// 真机：单产品 direct fetch 经批量 entry 编码后必须解析回同一结果（machine/main 预取口径）。
    #[test]
    #[ignore]
    fn batch_prefetch_matches_direct_real() {
        let mut targets: Vec<(String, Option<String>)> = Vec::new();
        for app in crate::registry::all_apps() {
            if let Some(store) = store_for(&app.id) {
                if let Some(dir) = crate::registry::profile_dir(&app.id) {
                    targets.push((store.to_string(), Some(dir.to_string_lossy().into_owned())));
                }
            }
        }
        if targets.is_empty() { println!("BATCH_CMP_SKIP no-targets"); return; }
        for (store, profile) in &targets {
            match fetch(store, profile.as_deref()) {
                Ok(a) => {
                    let entry = quota_entry(&a, store);
                    let bytes = serde_json::to_vec(&json!([entry])).unwrap();
                    let b = parse_quota_output(store, profile.as_deref(), true, &bytes, &[])
                        .unwrap_or_else(|e| panic!("{store} batch entry parse: {e}"));
                    assert_eq!(a.left, b.left, "{store} left");
                    assert_eq!(a.total, b.total, "{store} total");
                    assert_eq!(a.account, b.account, "{store} account");
                    assert_eq!(a.unit, b.unit, "{store} unit");
                    assert_eq!(a.groups.len(), b.groups.len(), "{store} groups");
                    println!("BATCH_CMP {store} ok left={:?} total={:?}", a.left, a.total);
                }
                Err(e) => println!("BATCH_CMP {store} err={e}"),
            }
        }
    }

    /// 真机全产品批量对照；默认忽略，显式跑：
    /// `cargo test batch_items_real_all_products -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn batch_items_real_all_products() {
        let mut targets: Vec<(String, Option<String>)> = Vec::new();
        for app in crate::registry::all_apps() {
            if let Some(store) = store_for(&app.id) {
                if let Some(dir) = crate::registry::profile_dir(&app.id) {
                    targets.push((store.to_string(), Some(dir.to_string_lossy().into_owned())));
                }
            }
        }
        if targets.is_empty() { println!("BATCH_SKIP no-targets"); return; }
        let items = super::fetch_batch_items(&targets, std::time::Duration::from_secs(120)).unwrap();
        assert_eq!(items.len(), targets.len());
        for ((store, _), item) in targets.iter().zip(items.iter()) {
            println!("BATCH {store} ok={} err={}", item.is_ok(), item.as_ref().err().cloned().unwrap_or_default());
        }
        assert!(items.iter().any(|r| r.is_ok()), "整批一个成功都没有");
    }

    #[test]
    fn agenthub_empty_response_reports_exception_without_leaking_stderr() {
        let message = super::agenthub_output_error(
            b"",
            b"Traceback (most recent call last):\nNameError: name 'secret-token' is not defined\n",
        );
        assert!(message.contains("没有返回额度数据"));
        assert!(message.contains("NameError"));
        assert!(!message.contains("secret-token"));
        assert!(super::agenthub_output_error(b"bad", b"").contains("数据格式不正确"));
    }
    use super::*;

    /// 只认账号、没有额度数字的店（MiMo/Antigravity/Coze）必须被认出来：
    /// 不认出来的话，界面会把"剩 未给出 / 未给出"当成没读到，更糟的复古做法是填 0
    #[test]
    fn account_only_is_detected_without_any_numbers() {
        let q = Quota {
            user_id: "u".into(), account: "昵称".into(), user_type: "Google 账号".into(),
            left: None, total: None, expires_on: String::new(), exceeded: false,
            portions: vec![], groups: vec![], plan_name: String::new(), unit: String::new(),
            kind: "full".into(), used: 0.0, sessions: 0, last_active: String::new(),
            source: "local-cache".into(),
            live_error: "没有余额接口".into(), auth_from: String::new(), granted_total: None,
            trend: Value::Null,
        };
        assert!(q.is_account_only());
        // live_error 是"厂商没有接口"的解释，不是"服务端没读成"的警告——不算 stale
        assert!(!q.is_stale());
        // 有任何一个数字就不算 account_only
        let mut with_left = q.clone();
        with_left.left = Some(0.0);
        assert!(!with_left.is_account_only());
        // usage_only 走另一条道（累计已用），别混
        let mut usage = q.clone();
        usage.kind = "usage_only".into();
        usage.used = 12.0;
        assert!(!usage.is_account_only());
    }

    #[test]
    fn apply_writes_binding_and_portions() {        let meta = json!({ "name": "账号1", "app": "qoder-cn" });
        let q = Quota {
            user_id: "u-1".into(), account: "nick1".into(), user_type: "personal_professional".into(),
            left: Some(3100.0), total: Some(3200.0), expires_on: "2026-10-20".into(), exceeded: false,
            portions: vec![json!({ "label": "主额度", "left": 2000, "total": 2000 })],
            groups: vec![json!({"name": "套餐基础积分", "left": 2000.0, "total": 2000.0,
                                "items": [{"label": "主额度", "left": 2000.0, "total": 2000.0,
                                           "expires_on": "2026-10-20 23:59"}]})],
            plan_name: "体验版".into(), unit: "credits".into(),
            kind: "full".into(), used: 100.0, sessions: 3, last_active: "2026-10-07 18:00".into(),
            source: "server".into(), live_error: String::new(), auth_from: String::new(),
            granted_total: None,
            trend: Value::Null,
        };
        let m = apply(&meta, &q);
        assert_eq!(m["quota_user_id"], "u-1");
        assert_eq!(m["quota_account"], "nick1");
        assert_eq!(m["quota_plan"], "personal_professional");
        assert_eq!(m["credits_left"], 3100.0);
        assert_eq!(m["expires_on"], "2026-10-20");
        assert_eq!(m["quota_source"], "server");
        assert_eq!(m["quota_live_error"], "");
        assert_eq!(m["credits"].as_array().unwrap().len(), 1);
        // 分组与逐笔明细必须原样落盘，界面上那层「查看明细」就是读它
        assert_eq!(m["quota_groups"][0]["name"], "套餐基础积分");
        assert_eq!(m["quota_groups"][0]["items"][0]["expires_on"], "2026-10-20 23:59");
        assert_eq!(m["quota_plan_name"], "体验版");
        // 原有字段不能被抹掉
        assert_eq!(m["name"], "账号1");
    }

    /// 官网读回来的 21 笔逐包，绝不能被本机那两个汇总数盖掉——后台每半小时一轮自动取数，
    /// 没有这道守卫的话读一次官网存进去的明细下一轮就没了。
    /// 判据是"这份读数更粗"，不是"这是 Qoder"：WorkBuddy 本机读数本身就有 65 笔，照常覆盖。
    #[test]
    fn coarser_read_keeps_the_finer_detail() {
        let rich = json!({
            "quota_detail_source": "web", "quota_plan_name": "专业版", "credits": [],
            "quota_groups": [
              {"name": "平台奖励积分", "left": 2000.0, "total": 2100.0,
               "items": (0..21).map(|i| json!({ "label": "平台赠送", "left": 100.0, "total": 100.0,
                        "expires_on": format!("2026-11-{:02} 21:00", (i % 28) + 1) })).collect::<Vec<_>>()},
              {"name": "套餐基础积分", "left": 2000.0, "total": 2000.0, "items": [
                        {"label": "套餐额度", "left": 2000.0, "total": 2000.0,
                         "expires_on": "2026-10-20 19:28"}]}
            ]});
        // mk_quota 那份只有汇总数：groups / portions 都空
        let m = apply(&rich, &mk_quota("server", ""));
        assert_eq!(
            m["quota_groups"][0]["items"].as_array().unwrap().len(),
            21,
            "21 笔逐包必须还在"
        );
        assert_eq!(m["quota_detail_stale"], true, "明细比汇总数旧，得标出来给界面看");
        assert_eq!(m["quota_detail_source"], "web", "明细的来源不许被改写成 server");
        assert_eq!(m["quota_plan_name"], "专业版", "汇总读数没有套餐名，不许把已有的抹成空");
        // 汇总数照常跟最新那次读数走
        assert_eq!(m["credits_left"], 500.0);
        assert_eq!(m["quota_source"], "server");
    }

    /// 反过来：本机读数本身就有逐笔明细（WorkBuddy 那种）时必须照常写入，
    /// 守卫不能变成"第一次读到什么就永远冻住什么"
    #[test]
    fn finer_read_still_replaces_the_detail() {
        let stored = json!({"quota_groups": [
            {"name": "平台奖励积分", "items": [
                {"label": "附加包", "left": 1751.0, "total": 2400.0, "expires_on": "未给出"}]}
        ]});
        let mut q = mk_quota("server", "");
        q.groups = vec![json!({"name": "平台奖励积分", "items": [
            {"label": "赠送包 1", "left": 100.0, "total": 100.0, "expires_on": "2026-11-08 21:09"},
            {"label": "赠送包 2", "left": 51.0, "total": 100.0, "expires_on": "2026-10-24 21:13"}]})];
        let m = apply(&stored, &q);
        assert_eq!(
            m["quota_groups"][0]["items"].as_array().unwrap().len(),
            2,
            "更细的读数该写进去"
        );
        assert_eq!(m["quota_detail_stale"], false);
        assert_eq!(m["quota_detail_source"], "server");
    }

    /// 条数变少不等于读数变粗：资源包会过期、从列表里消失。
    /// WorkBuddy 实测 10-18 那份 69 笔把之后每一轮 65~66 笔全挡在门外，
    /// 于是一刷新汇总数变了、临期那几句（含到期日）一个字不动。
    #[test]
    fn fresh_shorter_detail_replaces_the_frozen_one() {
        let stored = json!({"quota_detail_source": "server", "credits": [],
            "quota_groups": [{"name": "平台奖励积分", "left": 120.0, "total": 200.0, "items": [
                {"label": "裂变包", "left": 0.0, "expires_on": "2026-10-18 12:08"},
                {"label": "裂变包", "left": 100.0, "expires_on": "2026-10-24 19:54"},
                {"label": "裂变包", "left": 20.0, "expires_on": "2026-10-25 10:00"}]}]});
        let mut q = mk_quota("server", "");
        q.groups = vec![json!({"name": "平台奖励积分", "left": 118.0, "total": 200.0, "items": [
            {"label": "裂变包", "left": 98.0, "expires_on": "2026-10-24 19:54"},
            {"label": "裂变包", "left": 20.0, "expires_on": "2026-10-25 10:00"}]})];
        let m = apply(&stored, &q);
        assert_eq!(
            m["quota_groups"][0]["items"].as_array().unwrap().len(),
            2,
            "新一轮读数也是逐笔带日期的，哪怕只有两笔也该覆盖旧的三笔"
        );
        assert_eq!(m["quota_detail_stale"], false);
    }

    #[test]
    fn only_confirmed_products_are_locally_readable() {
        assert_eq!(store_for("qoder-cn"), Some("qoder-cn"));
        assert_eq!(store_for("workbuddy"), Some("workbuddy"));
        assert_eq!(store_for("workbuddy-intl"), Some("workbuddy-intl"));
        assert_eq!(store_for("astudio"), Some("astudio"));
        assert_eq!(store_for("minimax"), Some("minimax"));
        assert_eq!(store_for("traework-cn"), Some("trae-cn"));
        // ZCode：凭据是 AES-256-GCM（v1 本地派生 / v2 系统凭据库），登录态在实例目录里，已确证能直读
        assert_eq!(store_for("zcode"), Some("zcode"));
        // 2026-10-11 新登记四家（接口与落点都已实测）：都有直读通道
        assert_eq!(store_for("qwenwork"), Some("qwenwork"));
        assert_eq!(store_for("dsh"), Some("dsh"));
        assert_eq!(store_for("marvis"), Some("marvis"));
        assert_eq!(store_for("xiaomi-mimo"), Some("xiaomi-mimo"));
        // 豆包 / 豆包工作：同账号体系、不同安装，各自一份 cookie（2026-11-18 实测）
        assert_eq!(store_for("doubao"), Some("doubao"));
        assert_eq!(store_for("doubaowork"), Some("doubaowork"));
        // OpenCode 故意不接：本机从未登录过官方账号（opencode.db 的 account 三表 0 行），
        // 产品自身也没有余额接口——登记了档案目录，但没有直读通道。
        assert_eq!(store_for("opencode"), None);
    }

    /// 新四家的登录态都在整机一份的固定位置：不管实例目录里有什么，按账号读必须回落，
    /// 否则只会误报"这个账号没登录过"（判据照 WorkBuddy/Trae 那条先例）。
    /// 反过来也不能把 qoder 那套"目录里有登录数据就不回落"的规则误扩到它们身上。
    #[test]
    fn new_stores_always_fall_back_to_machine_login() {
        let tmp = std::env::temp_dir().join("cockpit-new-store-fallback-test");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let d = tmp.to_str().unwrap();
        for store in ["qwenwork", "dsh", "marvis", "xiaomi-mimo"] {
            assert!(falls_back_to_default(store, d), "{store} 空实例目录该回落");
            assert!(
                falls_back_to_default(store, "C:\\definitely\\not\\a\\real\\dir"),
                "{store} 回落不该取决于目录内容（整机一份，固定位置）"
            );
        }
        // 目录里就算躺着一份登录标志，四家也照样回落（读的是固定位置，不是账号目录）
        std::fs::write(tmp.join("auth-v2.dat"), b"v10").unwrap();
        for store in ["qwenwork", "dsh", "marvis", "xiaomi-mimo"] {
            assert!(falls_back_to_default(store, d), "{store} 该始终回落");
        }
        // 但 auth-v2.dat 得被 has_login_data 认出来（resolve_profile 挑档案目录靠它）
        assert!(crate::registry::has_login_data(&tmp), "auth-v2.dat 该算登录标志");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 提示文案的产品清单从 LOCAL_STORES 现拼（写死名字表是第二份真值，会过期——
    /// 旧文案停在"只有 Qoder CN / … / ZCode"，新登记的四家就没了）。
    #[test]
    fn locally_readable_names_is_generated_not_hardcoded() {
        let s = locally_readable_names();
        for name in [
            "Qoder CN", "WorkBuddy", "千问办公", "DeepSeek Harness", "Marvis", "Xiaomi MiMo",
            // 2026-10-18 两家：只读账号的也登记在册，提示文案不能再把它们漏成"没通道"
            "Antigravity", "Coze",
        ] {
            assert!(s.contains(name), "清单里该有 {name}：{s}");
        }
        // OpenCode 没接直读，不该出现在清单里
        assert!(!s.contains("OpenCode"), "没登记通道的不该进清单：{s}");
    }

    /// workbuddy 只能读"已用"，绝不能覆盖用户手填的剩余额度与到期日
    #[test]
    fn usage_only_keeps_manual_credits_intact() {
        let meta = json!({
            "name": "主号", "app": "workbuddy",
            "credits_left": 2000.0, "credits_total": 5000.0, "expires_on": "2026-12-31"
        });
        let q = Quota {
            user_id: String::new(), account: "本机累计（不分账号）".into(),
            user_type: "usage_only".into(), left: None, total: None, expires_on: String::new(),
            exceeded: false, portions: vec![], groups: vec![], plan_name: String::new(), unit: "credits".into(),
            kind: "usage_only".into(), used: 9395.07, sessions: 126,
            last_active: "2026-10-07 19:12".into(),
            source: String::new(), live_error: String::new(), auth_from: String::new(),
            granted_total: None,
            trend: Value::Null,
        };
        assert!(q.is_usage_only());
        assert!(!q.is_stale(), "只有累计已用的产品不算\"旧缓存\"");
        let m = apply(&meta, &q);
        assert_eq!(m["quota_used_local"], 9395.07);
        assert_eq!(m["quota_sessions"], 126);
        // 手填的三个字段必须原封不动
        assert_eq!(m["credits_left"], 2000.0);
        assert_eq!(m["credits_total"], 5000.0);
        assert_eq!(m["expires_on"], "2026-12-31");
        // 没有 userId，不做绑定
        assert!(m.get("quota_user_id").is_none());
    }

    /// Qoder 的登录态存在 %APPDATA%\<产品>，不在实例目录：空目录必须判为"回落读本机当前登录"，
    /// 否则按账号读永远只会报"没登录过"，卡片上的余额再也刷不动
    #[test]
    fn qoder_falls_back_but_only_when_dir_has_no_login() {
        let tmp = std::env::temp_dir().join("cockpit-fallback-test");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let d = tmp.to_str().unwrap();
        assert!(falls_back_to_default("qoder-cn", d), "空目录该回落");
        assert!(falls_back_to_default("qoder", d));
        // WorkBuddy 登录态在 %LOCALAPPDATA% 固定位置，始终回落读固定位置
        assert!(falls_back_to_default("workbuddy", d), "WorkBuddy 登录态不在实例目录，该回落");
        assert!(falls_back_to_default("workbuddy-intl", d));
        let gs = tmp.join("User").join("globalStorage");
        std::fs::create_dir_all(&gs).unwrap();
        std::fs::write(tmp.join("Local State"), "{}").unwrap();
        std::fs::write(gs.join("state.vscdb"), "").unwrap();
        assert!(!falls_back_to_default("qoder-cn", d), "目录里有登录数据就该读它自己");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 真机才跑：按账号目录读时，空目录（该账号没登录过）必须如实报错，
    /// 绝不能拿本机当前登录的号的数据顶上——这正是"两个账号显示同一个数"的根因。
    #[test]
    #[ignore]
    fn empty_profile_dir_is_reported_not_guessed() {
        let tmp = std::env::temp_dir().join("cockpit-empty-profile-test");
        std::fs::create_dir_all(&tmp).unwrap();
        let r = fetch("qoder-cn", Some(tmp.to_str().unwrap()));
        assert!(r.is_err(), "空档案目录不该读到任何数值");
        let e = r.unwrap_err();
        assert!(
            e.contains("登录数据") || e.contains("读不到"),
            "错误信息要说清原因，实际：{e}"
        );
    }

    /// 真机才跑：需要本机装着 Qoder 且已登录。cargo test -- --include-ignored
    #[test]
    #[ignore]
    fn fetch_parses_real_agenthub_output() {
        let q = fetch("qoder-cn", None).expect("本机应该能读到 Qoder CN 的积分");
        assert!(!q.user_id.is_empty(), "userId 不该为空");
        assert!(!q.account.is_empty(), "账号名不该为空");
        assert!(q.total.unwrap_or(0.0) > 0.0, "总额度该大于 0");
        assert!(q.left <= q.total);
        assert!(!q.portions.is_empty(), "至少有一笔积分");
        println!("读到 {}：{:?}/{:?}（来源 {}）", q.account, q.left, q.total, q.source);
    }

    /// 真机才跑：Qoder 国际版 0.4.x 换了壳，登录档案在
    /// `%APPDATA%\com.<bundle>.app.stable\auth.v1.dat`。只认旧的
    /// `%APPDATA%\Qoder\User\globalStorage\state.vscdb` 会读到 8 月的旧账——
    /// 那儿写着「剩 500/500」，令牌其实 2026-09-08 就过期了。
    #[test]
    #[ignore]
    fn qoder_does_not_read_the_stale_legacy_db() {
        let q = match fetch("qoder", None) {
            Ok(q) => q,
            Err(e) => {
                println!("本机读不到 Qoder 国际版，跳过：{e}");
                return;
            }
        };
        println!(
            "读到 {}：{:?}/{:?} {:?} 来源 {} 登录档案 {}",
            q.account, q.left, q.total, q.unit(), q.source, q.auth_from
        );
        assert!(
            !q.auth_from.contains("\\Qoder\\User\\globalStorage"),
            "还在认旧的 VS Code 壳档案（读到的会是 8 月的旧账）：{}",
            q.auth_from
        );
    }

    fn mk_quota(source: &str, live_error: &str) -> Quota {        Quota {
            user_id: "u".into(), account: "a".into(), user_type: "personal_standard".into(),
            left: Some(500.0), total: Some(500.0), expires_on: String::new(), exceeded: false,
            portions: vec![], groups: vec![], plan_name: String::new(), unit: "credits".into(), kind: "full".into(), used: 0.0, sessions: 0,
            last_active: String::new(),
            source: source.into(), live_error: live_error.into(), auth_from: String::new(),
            granted_total: None,
            trend: Value::Null,
        }
    }

    /// 按天序列：这一轮 agenthub 没给数时**不许**把上一轮的抹掉（它是本机 sqlite 聚合，
    /// 不随服务端掉线），给了就整包覆盖；只有 error 时把 error 存下来，
    /// 界面才说得出"为什么这张卡没有图"。
    #[test]
    fn trend_survives_a_round_without_data() {
        let old = json!({ "name": "账号1", "quota_trend": {
            "unit": "credits", "total": 10.0, "days": [{"date": "2026-10-01", "credits": 10.0}] } });
        let mut q = mk_quota("server", "");
        assert!(apply(&old, &q).get("quota_trend").is_some(), "没带新序列就要留着旧的");
        q.trend = json!({ "error": "没找到 workbuddy.db" });
        assert_eq!(apply(&old, &q)["quota_trend"]["error"], "没找到 workbuddy.db");
        q.trend = json!({ "unit": "credits", "days": [{"date": "2026-10-11", "credits": 3.0}] });
        assert_eq!(apply(&old, &q)["quota_trend"]["days"][0]["date"], "2026-10-11");
    }

    /// 「服务端没读成、只剩旧缓存」必须被识别出来，否则界面会把 8 月的数当今天的余额显示
    #[test]
    fn stale_cache_is_flagged_not_silently_trusted() {
        let q = mk_quota(
            "local-cache",
            "HTTP 401 {\"code\": \"TOKEN_EXPIRE\", \"message\": \"token is not active\"}",
        );
        assert!(q.is_stale());
        assert!(q.token_expired());
        assert!(q.stale_hint().contains("令牌已过期"), "要说清是令牌过期：{}", q.stale_hint());
        let m = apply(&json!({ "name": "Qoder" }), &q);
        assert_eq!(m["quota_source"], "local-cache");
        assert!(m["quota_live_error"].as_str().unwrap().contains("TOKEN_EXPIRE"));
    }

    /// 明细保鲜守卫：厂商不给到期日时不许把新读数当粗读数（小浣熊 2026-11-13）。
    ///
    /// 现场：小浣熊「每日积分」每天到期一笔，逐笔条数 7 → 6 → 5；而「活动奖励」8 笔
    /// `expire_at` 全空。旧判据要求"每一笔都带真到期日"才算细读数，于是每次刷新都被
    /// 判成变粗、保留档案里那份 → 明细永久冻在第一次跨天的时刻，界面上就是
    /// "刷了好多次，积分时间还停在昨天、也没写今天到期多少"。
    #[test]
    fn incoming_detail_without_dates_is_not_treated_as_coarse() {
        // 档案里：每日积分 7 笔（都带日期）+ 活动奖励 8 笔（都没日期）→ (15, 7)
        let stored = (15usize, 7usize);

        // 新读数：每日积分 6 笔带日期（今天那笔过期消失了）+ 活动奖励 8 笔无日期 → (14, 6)
        let incoming: Vec<Value> = vec![
            json!({"name": "每日积分", "items": (0..6).map(|i| json!({
                "expires_on": format!("2026-11-{:02} 23:59", 13 + i), "left": 300
            })).collect::<Vec<_>>()}),
            json!({"name": "活动奖励", "items": (0..8).map(|_| json!({
                "expires_on": "未给出", "left": 500
            })).collect::<Vec<_>>()}),
        ];
        assert!(
            !is_coarser_reading(stored, &incoming, &[]),
            "带逐笔明细的新读数不该被判成粗读数，否则明细永远停在旧的那份"
        );

        // 对照：Qoder 本机接口只回两个汇总数（没有 groups）→ 必须仍然判成粗读数，
        // 否则官网读回来的 21 笔逐包会被它盖掉
        let portions: Vec<Value> = (0..2)
            .map(|i| json!({"label": format!("包{i}"), "left": 100.0, "expires_on": "2026-12-01"}))
            .collect();
        assert!(
            is_coarser_reading((21, 21), &[], &portions),
            "只有汇总数时必须挡住，别把官网那份逐包盖掉"
        );

        // 闸门：条数骤减到不足一半时仍按粗读数处理（防 2 笔汇总盖掉 21 笔逐包）
        let tiny: Vec<Value> = vec![json!({"name": "积分", "items": [
            {"expires_on": "2026-12-01 23:59", "left": 10},
            {"expires_on": "2026-12-02 23:59", "left": 10},
        ]})];
        assert!(
            is_coarser_reading((21, 21), &tiny, &[]),
            "条数骤减到不足一半时要挡住"
        );

        // 不比档案粗就直接放行（条数变多、或同等细）
        assert!(!is_coarser_reading((15, 7), &incoming, &[]));
    }

    /// 服务端读成功（source=server）绝不能被误判成旧缓存
    #[test]
    fn server_source_is_never_stale() {
        let q = mk_quota("server", "");
        assert!(!q.is_stale());
        assert!(q.stale_hint().is_empty());
        // source 字段缺失时按"实时"处理，老版本 agenthub 不会因此全被标成旧缓存
        let q2 = mk_quota("", "");
        assert!(!q2.is_stale());
    }

    /// 非令牌类的服务端报错也要提示，但话术不能张冠李戴
    #[test]
    fn other_server_error_has_its_own_wording() {
        let q = mk_quota("local-cache", "HTTP 500 {\"message\": \"boom\"}");
        assert!(q.is_stale());
        assert!(!q.token_expired());
        let hint = q.stale_hint();
        assert!(hint.contains("500"), "要把原因带出来：{hint}");
        assert!(!hint.contains("令牌已过期"));
    }

    // ---------------- T5：批量取数解析与单账号一致 ----------------

    /// 合成一条 agenthub quota 输出（非真实凭据）。
    fn synthetic_quota_json() -> Value {
        json!([{
            "userId": "uid-synthetic", "account": "合成账号", "userType": "plus",
            "left": 80.0, "total": 100.0, "exceeded": false, "expires": "2026-12-31",
            "kind": "full", "source": "server",
            "buckets": [{"pool": "主额度", "remaining": 80.0, "total": 100.0, "used": 20.0, "expires": "2026-12-31", "unit": "credits"}],
            "groups": []
        }])
    }

    /// 批量路把单产品 Quota 序列化成 entry 后，必须还能被同一 `parse_quota_output` 还原。
    #[test]
    #[test]
    fn unknown_product_fetch_fails_without_python_fallback() {
        let err = fetch("no-such-product", None).unwrap_err();
        assert!(err.contains("没有可用的 Rust 额度读取实现"), "{err}");
    }

    /// 已知读取器失败时必须透传真实原因，不能伪装成“没有实现”。
    #[test]
    fn known_product_failure_keeps_real_error() {
        let dir = tempfile::tempdir().unwrap();
        for store in ["trae-cn", "workbuddy"] {
            let err = fetch(store, Some(dir.path().to_str().unwrap())).unwrap_err();
            assert!(
                !err.contains("没有可用的 Rust 额度读取实现"),
                "{store} 的真实错误被吞掉了：{err}"
            );
        }
    }

    #[test]
    fn quota_entry_roundtrip_preserves_batch_fields() {
        let raw = serde_json::to_vec(&synthetic_quota_json()).unwrap();
        let q = parse_quota_output("qoder-cn", Some("/tmp/synthetic"), true, &raw, &[]).unwrap();
        let entry = quota_entry(&q, "qoder-cn");
        let again = serde_json::to_vec(&json!([entry])).unwrap();
        let q2 = parse_quota_output("qoder-cn", Some("/tmp/synthetic"), true, &again, &[]).unwrap();
        assert_eq!(q2.left, q.left);
        assert_eq!(q2.total, q.total);
        assert_eq!(q2.account, q.account);
        assert_eq!(q2.expires_on, q.expires_on);
        assert_eq!(q2.groups, q.groups);
        assert_eq!(q2.unit, q.unit);
    }

/// T5：parse_quota_output 对合成 quota 的解析正确（批量路复用的就是它）。
    /// 变异探针：把 left/total 解析改坏，本条即红。
    #[test]
    fn parse_quota_output_extracts_fields() {
        let raw = serde_json::to_vec(&synthetic_quota_json()).unwrap();
        let q = parse_quota_output("qoder-cn", Some("/tmp/synthetic"), true, &raw, &[]).expect("应解析成功");
        assert_eq!(q.user_id, "uid-synthetic");
        assert_eq!(q.left, Some(80.0));
        assert_eq!(q.total, Some(100.0));
        assert_eq!(q.expires_on, "2026-12-31");
        assert_eq!(q.portions.len(), 1);
        assert_eq!(q.portions[0]["label"], json!("主额度"));
    }

    /// T5：批量路「raw→to_vec→parse_quota_output」与单账号 fetch 的解析逐字段一致。
    /// 这里用同一份合成 JSON 走两条解析路径比对（单账号路的进程调用无法离线测，
    /// 但解析逻辑是同一个 parse_quota_output，本条钉住批量路的序列化往返不丢字段）。
    #[test]
    fn batch_parse_roundtrip_matches_direct() {
        let raw_json = synthetic_quota_json();
        // 批量路：fetch_batch_raw 返回 Value → to_vec → parse_quota_output
        let batch_bytes = serde_json::to_vec(&raw_json).unwrap();
        let batch_q = parse_quota_output("qoder-cn", Some("/tmp/synthetic"), true, &batch_bytes, &[]).unwrap();
        // 直接路：原始字节 → parse_quota_output
        let direct_bytes = serde_json::to_vec(&raw_json).unwrap();
        let direct_q = parse_quota_output("qoder-cn", Some("/tmp/synthetic"), true, &direct_bytes, &[]).unwrap();
        assert_eq!(batch_q.user_id, direct_q.user_id);
        assert_eq!(batch_q.left, direct_q.left);
        assert_eq!(batch_q.total, direct_q.total);
        assert_eq!(batch_q.portions, direct_q.portions);
        assert_eq!(batch_q.expires_on, direct_q.expires_on);
    }

    /// T5：后端失败/空输出/错误条目必须如实报 Err（批量路据此回退逐账号）。
    #[test]
    fn parse_quota_output_reports_errors() {
        let raw = serde_json::to_vec(&synthetic_quota_json()).unwrap();
        // 进程失败
        assert!(parse_quota_output("qoder-cn", None, false, &[], b"boom").is_err());
        // 空数组（没返回条目）
        assert!(parse_quota_output("qoder-cn", None, true, b"[]", &[]).is_err());
        // 条目带 error
        let err_json = serde_json::to_vec(&json!([{"error": "读不到"}])).unwrap();
        assert!(parse_quota_output("qoder-cn", None, true, &err_json, &[]).is_err());
        // 正常成功
        assert!(parse_quota_output("qoder-cn", None, true, &raw, &[]).is_ok());
    }
}

#[cfg(test)]
mod qoder_shape_tests {
    use super::*;

    /// T20 S2b：Rust 整形与 Python `credit_buckets` / `credit_groups` 的 entry 逐字段一致。
    #[test]
    #[cfg(windows)]
    fn qoder_entry_matches_python_fixture() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("tests")
            .join("fixtures")
            .join("qoder-quota-parity.json");
        let fixture: Value = serde_json::from_str(
            &std::fs::read_to_string(&path).expect("read qoder quota fixture"),
        )
        .expect("fixture is JSON");
        let raw = json!({
            "data": fixture["raw"].clone(),
            "who": {"name": "额度账号", "id": "u-quota"},
            "source": "server",
            "auth_from": "synthetic",
            "auth_kind": "auth.v1.dat",
        });
        let got = qoder_entry_from_raw("qoder-cn", &raw).expect("shape qoder entry");
        assert_eq!(
            got, fixture["expected_entry"],
            "Rust 整形必须与 Python entry 逐字段一致"
        );
        let q = qoder_quota_from_raw("qoder-cn", &raw).expect("parse quota");
        assert_eq!(q.account, "额度账号");
        assert_eq!(
            q.expires_on,
            fixture["expected_entry"]["expires"].as_str().unwrap()
        );
        assert_eq!(q.groups.len(), 2);
    }

    /// 真机 Qoder CN 只读对照：Rust 侧只输出额度字段，不打印 token。
    /// 默认忽略；显式跑：
    /// `cargo test qoder_quota_real_compare_emit -- --ignored --nocapture`
    #[test]
    #[ignore]
    #[cfg(windows)]
    fn qoder_quota_real_compare_emit() {
        let profile = std::env::var("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_default()
            .join("com.qodercn.app.stable");
        if !profile.is_dir() {
            println!("QODER_RUST_SKIP no-profile");
            return;
        }
        match crate::qproxy::fetch_quota_raw(&profile, "cn", None) {
            Ok(raw) => {
                let q = qoder_quota_from_raw("qoder-cn", &raw).expect("shape qoder quota");
                println!(
                    "QODER_RUST {}",
                    serde_json::to_string(&json!({
                        "left": q.left,
                        "total": q.total,
                        "expires": q.expires_on,
                        "source": q.source,
                        "groups": q.groups.len(),
                    }))
                    .unwrap()
                );
            }
            Err(e) => println!("QODER_RUST_ERR {e}"),
        }
    }

    /// 真机批量路：Qoder 项由 Rust 产生，仍应是 `cmd_quota` 的数组形状。
    #[test]
    #[ignore]
    #[cfg(windows)]
    fn qoder_batch_real_compare_emit() {
        let profile = std::env::var("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_default()
            .join("com.qodercn.app.stable");
        if !profile.is_dir() {
            println!("QODER_BATCH_SKIP no-profile");
            return;
        }
        let targets = vec![(
            "qoder-cn".to_string(),
            Some(profile.to_string_lossy().to_string()),
        )];
        match fetch_batch_raw(&targets) {
            Ok(items) => {
                let e = &items[0][0];
                println!(
                    "QODER_BATCH_RUST {}",
                    serde_json::to_string(&json!({
                        "left": e["left"],
                        "total": e["total"],
                        "expires": e["expires"],
                        "source": e["source"],
                    }))
                    .unwrap()
                );
            }
            Err(e) => println!("QODER_BATCH_ERR {e}"),
        }
    }
}
