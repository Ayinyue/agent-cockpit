// T20 S7c：商汤小浣熊额度 + 每日签到走 Rust。
//
// 登录态是 ~/.office-raccoon/agent/config/auth.json 的明文 HS256 JWT。
// 余额来自 /points/v1/balance，逐笔来自 /points/v2/bills（v1 兜底）；
// 逐笔剩余按厂商的 FEFO + 到期清零规则重建，签到最后读新流水确认到账。

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

const MAIN: &str = "https://xiaohuanxiong.com";
const UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 \
(KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
// 每日签到的官方点数：2026-12-09 改版后由 daily_point_claim.points 给（实测 500），
// 这里只是拿不到该字段时的兜底。
const DAILY: i64 = 500;
const POOLS: [(&str, &str, &str); 4] = [
    ("daily_points", "每日积分", "daily_grant"),
    ("reward_points", "活动奖励", "reward_grant"),
    ("topup_points", "充值积分", "topup_grant"),
    ("monthly_points", "月度积分", "monthly_grant"),
];

/// 小浣熊的 points / available_points 在不同网关版本里可能是 number，也可能是字符串；
/// 直接 as_i64() 会把字符串积分当成 0。
fn num_i64(v: &Value) -> i64 {
    v.as_i64()
        .or_else(|| v.as_f64().map(|x| x as i64))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok().map(|x| x as i64)))
        .unwrap_or(0)
}

fn home() -> PathBuf {
    std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME"))
        .map(PathBuf::from).unwrap_or_default()
}

fn dirs(profile: Option<&str>) -> Vec<PathBuf> {
    if let Some(p) = profile.filter(|p| !p.trim().is_empty()) { return vec![PathBuf::from(p)]; }
    let mut v = vec![home().join(".office-raccoon")];
    if let Ok(a) = std::env::var("APPDATA") { v.push(PathBuf::from(a).join("office-raccoon")); }
    v
}

fn auth(profile: Option<&str>) -> Result<(String, PathBuf, Value), String> {
    let mut reasons = Vec::new();
    for d in dirs(profile) {
        let f = d.join("agent").join("config").join("auth.json");
        if !f.is_file() { reasons.push(format!("{} 不存在", f.display())); continue; }
        let raw: Value = serde_json::from_str(&std::fs::read_to_string(&f)
            .map_err(|e| format!("小浣熊的登录文件读不了（{}）：{e}", f.display()))?)
            .map_err(|e| format!("小浣熊的登录文件读不了（{}）：{e}", f.display()))?;
        let tok = raw["access_token"].as_str().or_else(|| raw["token"].as_str())
            .or_else(|| raw["auth_token"].as_str()).unwrap_or("").trim().to_string();
        if tok.is_empty() { reasons.push(format!("{} 里没有 access_token", f.display())); continue; }
        return Ok((tok, f, raw));
    }
    Err(format!("没找到小浣熊的登录文件（找过：{}）：先在客户端里登录一次再读", reasons.join("；")))
}

fn b64url(s: &str) -> Option<Vec<u8>> {
    let mut t = s.replace('-', "+").replace('_', "/");
    while t.len() % 4 != 0 { t.push('='); }
    crate::secrets::b64_decode(&t).ok()
}

fn claims(token: &str) -> Value {
    token.split('.').nth(1).and_then(b64url)
        .and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_else(|| json!({}))
}

fn mask_phone(p: &str) -> String {
    let d: String = p.chars().filter(|c| c.is_ascii_digit()).collect();
    if d.len() >= 7 { format!("{}****{}", &d[..3], &d[d.len() - 4..]) } else { String::new() }
}

fn label(user: Option<&Value>, uid: &str) -> String {
    let name = user.and_then(|u| u["name"].as_str()).unwrap_or("").trim();
    let phone = mask_phone(user.and_then(|u| u["phone"].as_str()).unwrap_or(""));
    if !name.is_empty() && !phone.is_empty() { return format!("{name}〈{phone}〉"); }
    if !name.is_empty() { return name.to_string(); }
    format!("小浣熊账号 …{}", uid.chars().rev().take(6).collect::<String>().chars().rev().collect::<String>())
}

fn pct(s: &str) -> String {
    let mut o = String::new();
    for b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'_' | b'.' | b'~') { o.push(*b as char); }
        else { o.push_str(&format!("%{b:02X}")); }
    }
    o
}

fn req(path: &str, token: &str, method: &str, body: Option<&Value>, extra: &[(&str, &str)]) -> Result<Value, String> {
    let mut r = crate::proxy::http_agent().request(method, &format!("{MAIN}{path}"))
        .timeout(std::time::Duration::from_secs(15))
        .set("Accept", "application/json")
        .set("Authorization", &format!("Bearer {token}"))
        .set("User-Agent", UA)
        .set("X-Client-Platform", "desktop-windows")
        .set("X-Client-Version", "v1.0.0");
    for (k, v) in extra { r = r.set(k, v); }
    if body.is_some() { r = r.set("Content-Type", "application/json"); }
    let resp = match (method, body) {
        ("POST", None) => r.send_string("{}"),
        ("POST", Some(b)) => r.send_string(&b.to_string()),
        _ => r.call(),
    }.map_err(|e| format!("小浣熊请求失败：{e}"))?;
    let text = resp.into_string().map_err(|e| format!("小浣熊响应读取失败：{e}"))?;
    let d: Value = serde_json::from_str(&text).map_err(|_| "小浣熊响应不是 JSON".to_string())?;
    if let Some(c) = Some(num_i64(&d["code"])).filter(|c| *c != 0) {
        return Err(format!("服务端回 code={c}（{}）", d["message"].as_str().unwrap_or("无 message")));
    }
    Ok(match d.get("data") {
        Some(v) if v.is_object() || v.is_array() => v.clone(),
        _ => d,
    })
}

fn iso_ms(v: &Value) -> i64 {
    let Some(s) = v.as_str().filter(|s| !s.is_empty()) else { return 0 };
    for fmt in ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S", "%Y-%m-%d"] {
        if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s.trim_end_matches('Z'), fmt) {
            use chrono::TimeZone;
            return chrono::Local.from_local_datetime(&dt).single().map(|x| x.timestamp_millis()).unwrap_or(0);
        }
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        use chrono::TimeZone;
        return chrono::Local.from_local_datetime(&d.and_hms_opt(0, 0, 0).unwrap()).single()
            .map(|x| x.timestamp_millis()).unwrap_or(0);
    }
    0
}

fn dt(ms: i64) -> String {
    if ms <= 0 { return "未给出".into(); }
    use chrono::TimeZone;
    chrono::Local.timestamp_millis_opt(ms).single().map(|t| t.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "未给出".into())
}

fn bills(token: &str, limit: i64, max_pages: usize) -> Result<Vec<Value>, String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut cursor: Option<String> = None;
    for _ in 0..max_pages {
        let mut path = format!("/api/web/points/v2/bills?paging.limit={limit}");
        if let Some(c) = &cursor { path.push_str(&format!("&cursor={}", pct(c))); }
        let d = match req(&path, token, "GET", None, &[]) { Ok(d) => d, Err(_) => break };
        if let Some(batch) = d["items"].as_array() {
            for it in batch {
                let id = it["bill_id"].as_str().unwrap_or("").to_string();
                let key = if id.is_empty() { format!("_{}", out.len()) } else { id };
                if seen.insert(key) { out.push(it.clone()); }
            }
        }
        if d["has_more"].as_bool() != Some(true) { return Ok(out); }
        let nxt = d["next_cursor"].as_str().map(str::to_string);
        if nxt.is_none() || nxt == cursor { break; }
        cursor = nxt;
    }
    if !out.is_empty() { return Ok(out); }
    let d = req(&format!("/api/web/points/v1/bills?paging.limit={limit}"), token, "GET", None, &[])?;
    Ok(d["items"].as_array().cloned().unwrap_or_default())
}

fn reward_exp(it: &Value) -> i64 {
    let c = iso_ms(&it["created_at"]);
    if c <= 0 { return 0; }
    use chrono::{Datelike, TimeZone, Timelike};
    if let Some(t) = chrono::Local.timestamp_millis_opt(c).single() {
        let y = t.year() + 1;
        if let Some(nt) = t.with_year(y) { return nt.timestamp_millis(); }
        if let Some(nt) = chrono::Local.with_ymd_and_hms(y, 3, 1, t.hour(), t.minute(), t.second()).single() {
            return nt.timestamp_millis();
        }
    }
    0
}

#[derive(Clone)]
struct Grant { pts: f64, exp_ms: i64, created: String, exp_at: String, it: Value, left: f64, used: f64, voided: f64, derived: bool }

fn rebuild(bills: &[Value], now_ms: i64) -> Value {
    let mut grants: Vec<Grant> = Vec::new();
    let mut consumes: Vec<Value> = Vec::new();
    let mut expires: HashMap<String, f64> = HashMap::new();
    for it in bills {
        let pts = num_i64(&it["points"]);
        let biz = it["biz_type"].as_str().unwrap_or("");
        if pts > 0 {
            let mut exp = iso_ms(&it["expire_at"]);
            if exp == 0 && biz == "reward_grant" { exp = reward_exp(it); }
            grants.push(Grant { pts: pts as f64, exp_ms: exp, created: it["created_at"].as_str().unwrap_or("").to_string(),
                exp_at: it["expire_at"].as_str().unwrap_or("").to_string(), it: it.clone(), left: pts as f64, used: 0.0, voided: 0.0, derived: false });
        } else if biz == "daily_expire" {
            *expires.entry(it["expire_at"].as_str().unwrap_or("").to_string()).or_insert(0.0) += (pts.abs()) as f64;
        } else { consumes.push(it.clone()); }
    }
    let mut per_exp: HashMap<String, i64> = HashMap::new();
    for g in &grants { *per_exp.entry(g.exp_at.clone()).or_insert(0) += 1; }
    consumes.sort_by_key(|c| c["created_at"].as_str().unwrap_or("").to_string());
    for c in &consumes {
        let mut need = num_i64(&c["points"]).abs() as f64;
        let at = c["created_at"].as_str().unwrap_or("");
        let mut order: Vec<usize> = (0..grants.len()).collect();
        order.sort_by_key(|&i| if grants[i].exp_ms == 0 { i64::MAX } else { grants[i].exp_ms });
        for i in order {
            if need <= 0.0 { break; }
            let g = &mut grants[i];
            if !g.created.is_empty() && g.created.as_str() > at { continue; }
            if !g.exp_at.is_empty() && g.exp_at.as_str() <= at { continue; }
            let take = need.min(g.left);
            g.left -= take; g.used += take; need -= take;
        }
    }
    for g in grants.iter_mut() {
        if g.exp_at.is_empty() { continue; }
        if let Some(amt) = expires.get(&g.exp_at) {
            if per_exp.get(&g.exp_at) == Some(&1) {
                g.used = (g.pts - amt).max(0.0);
                g.voided = *amt;
                g.left = 0.0;
                continue;
            }
        }
        if g.exp_ms != 0 && g.exp_ms <= now_ms {
            if g.left > 0.0 { g.voided = g.left; g.left = 0.0; }
            g.derived = true;
        }
    }
    let mut alive: Vec<Grant> = grants.iter().filter(|g| !(g.exp_ms != 0 && g.exp_ms <= now_ms)).cloned().collect();
    let mut expired: Vec<Grant> = grants.iter().filter(|g| g.exp_ms != 0 && g.exp_ms <= now_ms).cloned().collect();
    expired.sort_by_key(|g| std::cmp::Reverse(g.exp_ms));
    alive.extend(expired.clone());
    let consumed: f64 = consumes.iter().map(|c| (num_i64(&c["points"]).abs()) as f64).sum();
    let rows: Vec<Value> = alive.iter().map(|g| json!({"pts": g.pts, "exp_ms": g.exp_ms, "it": g.it,
        "left": g.left, "used": g.used, "voided": g.voided, "derived": g.derived})).collect();
    json!({"grants": rows, "expired": expired.iter().map(|g| json!({"pts": g.pts, "exp_ms": g.exp_ms, "it": g.it,
        "left": g.left, "used": g.used, "voided": g.voided, "derived": g.derived})).collect::<Vec<_>>(),
        "consumed": consumed})
}

fn entry_from_raw(raw: &Value) -> Result<Value, String> {
    let mut e = crate::local_quota::qoder_entry_from_raw("raccoon", raw)?;
    let mut groups = e["groups"].as_array().cloned().unwrap_or_default();
    for g in groups.iter_mut() {
        if let Some(rem) = g["remaining"].as_f64() { g["left"] = json!(rem); g["live_left"] = json!(rem); }
    }
    e["groups"] = json!(groups);
    let gl: Vec<f64> = e["groups"].as_array().into_iter().flatten().filter_map(|g| g["left"].as_f64()).collect();
    let gt: Vec<f64> = e["groups"].as_array().into_iter().flatten().filter_map(|g| g["total"].as_f64()).collect();
    e["left"] = if gl.is_empty() { Value::Null } else { json!(gl.iter().sum::<f64>()) };
    e["total"] = if gt.is_empty() { Value::Null } else { json!(gt.iter().sum::<f64>()) };
    Ok(e)
}

fn raw_quota(profile: Option<&str>) -> Result<Value, String> {
    let (token, f, _raw) = auth(profile)?;
    let c = claims(&token);
    let uid = c["sub"].as_str().unwrap_or("");
    let bal = req("/api/web/points/v1/balance", &token, "GET", None, &[])?;
    let user = req("/api/web/auth/v1/user_info", &token, "GET", None, &[]).ok();
    let ent = req("/api/web/auth/v1/entitlement_info", &token, "GET", None, &[]).ok();
    let office = ent.as_ref().map(|e| e["office"].clone()).unwrap_or_else(|| json!({}));
    let plan = office["active_plan"]["type"].as_str().unwrap_or("").to_string();
    let pro = office["pro_enable"].as_bool() == Some(true);
    let pro_exp = if pro { iso_ms(&office["pro_expired_time"]) } else { 0 };
    let _ident = _raw["office_identity"].as_str().unwrap_or("").to_lowercase();
    let account = label(user.as_ref(), uid);
    let avail = num_i64(&bal["available_points"]);
    let bills = bills(&token, 50, 40).ok();
    let now = chrono::Local::now().timestamp_millis();
    let mut groups = Vec::new();
    let mut rebuilt = Value::Null;
    if let Some(bs) = bills.as_ref() {
        rebuilt = rebuild(bs, now);
        let rows = rebuilt["grants"].as_array().cloned().unwrap_or_default();
        let expired = rebuilt["expired"].as_array().cloned().unwrap_or_default();
        let mut by_biz: HashMap<String, Vec<Value>> = HashMap::new();
        for r in rows.iter().chain(expired.iter()) {
            by_biz.entry(r["it"]["biz_type"].as_str().unwrap_or("other").to_string()).or_default().push(r.clone());
        }
        let mut seen: HashSet<String> = expired.iter().filter_map(|r| r["it"]["biz_type"].as_str().map(str::to_string)).collect();
        for (key, label, biz) in POOLS {
            let pool_left = num_i64(&bal[key]);
            let items_raw = by_biz.remove(biz).unwrap_or_default();
            if pool_left == 0 && items_raw.is_empty() && !seen.contains(biz) { continue; }
            let granted_total: f64 = items_raw.iter().map(|r| r["pts"].as_f64().unwrap_or(0.0)).sum();
            let items: Vec<Value> = items_raw.iter().map(|r| {
                let it = &r["it"];
                json!({"label": it["event_name"].as_str().unwrap_or(label), "total": r["pts"],
                    "used": r["used"], "left": r["left"],
                    "expires_on": dt(r["exp_ms"].as_i64().unwrap_or(0)),
                    "granted_on": it["created_at"].as_str().unwrap_or("").chars().take(19).collect::<String>().replace('T', " "),
                    "expires_est": r["exp_ms"].as_i64().unwrap_or(0) != 0 && it["expire_at"].as_str().unwrap_or("").is_empty(),
                    "pid": it["bill_id"].as_str().filter(|s| !s.is_empty()).map(str::to_string)
                        .unwrap_or_else(|| format!("{}@{}", it["event_name"].as_str().unwrap_or(label), it["created_at"].as_str().unwrap_or("").chars().take(19).collect::<String>())),
                    "unit": "积分", "detail": ""})
            }).collect();
            let mut its = items;
            for (o, r) in its.iter_mut().zip(items_raw.iter()) {
                if r["voided"].as_f64().unwrap_or(0.0) > 0.0 { o["voided"] = r["voided"].clone(); }
                if r["derived"].as_bool() == Some(true) { o["used_derived"] = json!(true); }
            }
            let exp = items_raw.iter().filter(|r| r["exp_ms"].as_i64().unwrap_or(0) > 0 && r_left(r) > 0.0)
                .filter_map(|r| r["exp_ms"].as_i64()).min().unwrap_or(0);
            groups.push(json!({"name": label, "category": label, "unit": "积分", "total": pool_left,
                "remaining": pool_left, "used": 0, "used_known": false, "granted_total": granted_total,
                "expiresAt": exp, "items": its}));
        }
        let rest: i64 = POOLS.iter().map(|(k, _, _)| num_i64(&bal[k])).sum();
        let leftover = avail - rest;
        if leftover > 0 {
            groups.push(json!({"name": "其他积分", "category": "其他", "unit": "积分", "total": leftover,
                "remaining": leftover, "used": 0, "used_known": false, "granted_total": leftover}));
        }
    }
    if groups.is_empty() {
        groups.push(json!({"name": "可用积分", "category": "积分", "unit": "积分", "total": avail,
            "remaining": avail, "used": 0, "used_known": false}));
    }
    let soonest = groups.iter().filter_map(|g| g["expiresAt"].as_i64()).filter(|x| *x > 0).min().unwrap_or(0);
    let uid2 = user.as_ref().and_then(|u| u["id"].as_str()).unwrap_or(uid);
    let shaped = json!({"userId": uid2, "userType": plan, "expiresAt": pro_exp.max(0) as i64,
        "isQuotaExceeded": avail <= 0,
        "consumedTotal": rebuilt.get("consumed").cloned().unwrap_or(Value::Null),
        "totalUsagePercentage": 0, "vendorGroups": groups,
        "raw": {"userId": uid2, "identity": _ident, "org": _raw["org"].clone(), "plan": plan}});
    let who = json!({"name": account, "userId": uid2});
    let mut out = json!({"data": shaped, "who": who, "source": "server", "auth_from": f.to_string_lossy(),
        "auth_kind": "明文 auth.json（access_token 为 HS256 JWT）"});
    if bills.is_none() { out["live_error"] = json!("积分余额读到了，逐笔发放明细没读成（到期日只能按汇总显示）"); }
    Ok(out)
}

fn r_left(r: &Value) -> f64 { r["left"].as_f64().unwrap_or(0.0) }

pub fn fetch(profile: Option<&str>) -> Result<crate::local_quota::Quota, String> {
    let raw = raw_quota(profile)?;
    let mut e = entry_from_raw(&raw)?;
    let account = e["account"].as_str().unwrap_or("").to_string();
    let merged = crate::quota_ledger::merge("raccoon", &account, &e["groups"]);
    e["groups"] = merged;
    let gl: Vec<f64> = e["groups"].as_array().into_iter().flatten().filter_map(|g| g["left"].as_f64()).collect();
    let gt: Vec<f64> = e["groups"].as_array().into_iter().flatten().filter_map(|g| g["total"].as_f64()).collect();
    e["left"] = if gl.is_empty() { Value::Null } else { json!(gl.iter().sum::<f64>()) };
    e["total"] = if gt.is_empty() { Value::Null } else { json!(gt.iter().sum::<f64>()) };
    let stdout = serde_json::to_vec(&json!([e])).map_err(|e| e.to_string())?;
    crate::local_quota::parse_quota_output("raccoon", profile, true, &stdout, &[])
}

fn is_daily(it: &Value, today: &str) -> bool {
    let pts = num_i64(&it["points"]);
    pts > 0 && it["created_at"].as_str().unwrap_or("").starts_with(today)
        && matches!(it["biz_type"].as_str(), Some("daily_grant") | Some("reward_grant"))
}

/// 已登录但今天还没有每日积分流水。
/// 这不是 `need_login`：登录态和当天到账是两件事；把它报成未登录会把
/// 已登录账号的卡片误标成“未登录”，并诱导用户重复登录。
fn no_daily_row(account: &str, source: &str) -> Value {
    json!({
        "supported": true, "auto": false, "account": account,
        "logged_in": true, "today_pending": true,
        "activity_on": true, "signed_today": false, "claimable": false,
        "reward": DAILY, "unit": "积分",
        "words": {
            "done": "今天已到账", "go": "今天可领",
            "act": "刷新状态", "wait": "已登录·今日未到账"
        },
        "note": "已登录；今天还没有每日积分流水，稍后再刷新。",
        "source": source,
    })
}

/// setting_info 里的 daily_point_claim。2026-12-09 小浣熊改版：签到从"打开设置页即到账"
/// 变成显式领取（客户端里点按钮 + 阿里云滑块验证），状态只能看这一块。
fn daily_point_claim(token: &str) -> Option<Value> {
    req("/api/web/office/v3/setting_info", token, "GET", None, &[("X-Raccoon-Language", "zh")])
        .ok()
        .and_then(|d| d.get("daily_point_claim").cloned())
}

/// 这份 daily_point_claim 该按"已领 / 可领 / 说不清"哪种报，以及今天值多少积分
fn claim_verdict(dpc: &Value) -> (&'static str, i64) {
    let pts = num_i64(&dpc["points"]);
    if dpc["enabled"].as_bool() == Some(false) {
        return ("off", pts);
    }
    match dpc["status"].as_str().unwrap_or("").trim().to_lowercase().as_str() {
        "claimed" | "received" | "done" => ("claimed", pts),
        "claimable" | "claiming" | "ready" => ("claimable", pts),
        _ => ("unknown", pts),
    }
}

pub fn status(profile: Option<&str>) -> Result<Value, String> {
    status_inner(profile, false)
}

pub fn claim_at(profile: Option<&str>) -> Result<Value, String> {
    status_inner(profile, true)
}

fn status_inner(profile: Option<&str>, claim: bool) -> Result<Value, String> {
    let (token, _, _) = auth(profile)?;
    let uid = claims(&token)["sub"].as_str().unwrap_or("").to_string();
    let user = req("/api/web/auth/v1/user_info", &token, "GET", None, &[]).ok();
    let account = label(user.as_ref(), &uid);
    let items = bills(&token, 200, 40).map_err(|e| format!("读不到小浣熊积分流水：{e}"))?;
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let daily: Vec<Value> = items.iter().filter(|it| is_daily(it, &today) && it["biz_type"].as_str() == Some("daily_grant")).cloned().collect();
    let exp = daily.first().map(|d| d["expire_at"].as_str().unwrap_or("").to_string()).unwrap_or_default();
    let streak = (0..30).take_while(|n| {
        let d = (chrono::Local::now() - chrono::Duration::days(*n)).format("%Y-%m-%d").to_string();
        items.iter().any(|it| is_daily(it, &d) && it["biz_type"].as_str() == Some("daily_grant"))
    }).count();
    let note = format!("每日 {DAILY} 积分；当天登录桌面客户端的那笔有效期 7 天{}，只在网页端签的按当日刷新。",
        if exp.is_empty() { String::new() } else { format!("（今天这笔到 {}）", exp.chars().take(10).collect::<String>()) });
    if !daily.is_empty() {
        // auto 恒为 false：改版之后哪天都过不了滑块，不能交给程序无人值守去领
        return Ok(json!({"supported": true, "auto": false, "account": account, "user_id": uid, "streak": streak,
            "activity_on": true, "signed_today": true, "claimable": false, "reward": DAILY, "unit": "积分",
            "expires_on": exp, "note": note, "words": {"done":"今天已到账","go":"今天可领","act":"去客户端领取","wait":"今天还没登录"},
            "manual": true,
            "source": format!("{MAIN}/api/web/points/v1/balance")}));
    }
    // 今天还没有每日积分流水 → 看 daily_point_claim 定状态（旧版本这里靠 GET setting_info 顺手发券，
    // 那个入口 2026-12-09 已经不发券了）
    let dpc = daily_point_claim(&token);
    let (verdict, pts) = dpc.as_ref().map(claim_verdict).unwrap_or(("unknown", 0));
    let grant = if pts > 0 { pts } else { DAILY };
    let manual_note = format!(
        "小浣熊的签到改成「点按钮 + 滑块验证」了：打开商汤小浣熊客户端，在积分面板点「领取」并把滑块拖过去，领完这里刷新就是已到账{}。程序替不了这一步。",
        if pts > 0 { format!("（今天 {pts} 积分）") } else { String::new() });
    match verdict {
        "claimable" => {
            if claim {
                // 只发 prepare：确认服务端认这份名额、把点数带回来；拿不到 captcha_param 就不发
                // daily-claim——用假验证参数去撞等于白浪费一次请求（实测回 1000201 captcha_invalid）
                let p = req("/api/web/points/v2/daily-claim/prepare", &token, "POST", Some(&json!({})), &[])
                    .map_err(|e| format!("{manual_note}（领取准备也没通：{e}）"))?;
                let pend = num_i64(&p["points"]);
                return Err(if pend > 0 && pend != pts { format!("{manual_note}（服务端现在给 {pend} 积分）") } else { manual_note });
            }
            Ok(json!({"supported": true, "auto": false, "account": account, "user_id": uid, "streak": streak,
                "activity_on": true, "signed_today": false, "claimable": true, "reward": grant, "unit": "积分",
                "manual": true, "expires_on": exp, "note": manual_note,
                "words": {"done":"今天已到账","go":"今天可领","act":"去客户端领取","wait":"今天还没登录"},
                "source": format!("{MAIN}/api/web/office/v3/setting_info")}))
        }
        "claimed" => Ok(json!({"supported": true, "auto": false, "account": account, "user_id": uid, "streak": streak,
            "activity_on": true, "signed_today": true, "claimable": false, "reward": grant, "unit": "积分",
            "expires_on": exp, "note": note, "manual": true,
            "words": {"done":"今天已到账","go":"今天可领","act":"去客户端领取","wait":"今天还没登录"},
            "source": format!("{MAIN}/api/web/office/v3/setting_info")})),
        _ if claim => Err(manual_note),
        _ => Ok(no_daily_row(&account, &format!("{MAIN}/api/web/office/v3/setting_info"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebuild_matches_python_fixture() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..").join("tests").join("fixtures").join("raccoon-quota-parity.json");
        let f: Value = serde_json::from_str(&std::fs::read_to_string(&path).expect("read fixture"))
            .expect("fixture json");
        let bills = f["bills"].as_array().cloned().unwrap_or_default();
        let got = rebuild(&bills, 1893456000000);
        let want = f["expected"]["grants"].as_array().cloned().unwrap_or_default();
        let rows = got["grants"].as_array().cloned().unwrap_or_default();
        assert_eq!(rows.len(), want.len(), "小浣熊逐笔条数必须与 Python 一致");
        for (g, w) in rows.iter().zip(want.iter()) {
            for key in ["pts", "left", "used", "voided"] {
                assert_eq!(g[key].as_f64(), w[key].as_f64(), "逐笔 {key} 必须与 Python 一致");
            }
            assert_eq!(g["exp_ms"], w["exp_ms"], "逐笔 exp_ms 必须与 Python 一致");
            assert_eq!(g["derived"], w["derived"], "逐笔 derived 必须与 Python 一致");
        }
        assert_eq!(got["consumed"], f["expected"]["consumed"]);
    }

    #[test]
    fn daily_bill_fixture_matches_python() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..").join("tests").join("fixtures").join("raccoon-checkin-parity.json");
        let f: Value = serde_json::from_str(&std::fs::read_to_string(&path).expect("read fixture"))
            .expect("fixture json");
        let today = f["today"].as_str().unwrap();
        let bills = f["bills"].as_array().cloned().unwrap_or_default();
        let daily: Vec<&Value> = bills.iter().filter(|it| is_daily(it, today) && it["biz_type"].as_str() == Some("daily_grant")).collect();
        assert_eq!(daily.len(), f["expected"]["daily_count"].as_u64().unwrap() as usize);
        assert_eq!(daily[0]["expire_at"], f["expected"]["expires_on"]);
        let mut streak = 0;
        for n in 0..30 {
            let day = (chrono::NaiveDate::parse_from_str(today, "%Y-%m-%d").unwrap()
                - chrono::Duration::days(n)).format("%Y-%m-%d").to_string();
            if bills.iter().any(|it| is_daily(it, &day) && it["biz_type"].as_str() == Some("daily_grant")) { streak += 1; } else { break; }
        }
        assert_eq!(streak, f["expected"]["streak"].as_u64().unwrap() as i32);
    }

    #[test]
    fn missing_daily_grant_is_logged_in_not_need_login() {
        let row = no_daily_row("RaccoonElijah", "test-source");
        assert_eq!(row["claimed"], Value::Null);
        assert!(row.get("need_login").is_none(), "已登录账号不能报 need_login");
        assert_eq!(row["logged_in"], json!(true));
        assert_eq!(row["today_pending"], json!(true));
        assert_eq!(row["signed_today"], json!(false));
        assert_eq!(row["claimable"], json!(false));
        assert_eq!(row["words"]["wait"], json!("已登录·今日未到账"));
        assert!(row["note"].as_str().unwrap_or("").contains("已登录"));
    }

    #[test]
    fn daily_point_claim_verdicts() {
        // 2026-12-09 实测响应：enabled/status/points/business_date_timestamp
        let claimable = json!({"enabled": true, "status": "claimable", "points": 500,
            "business_date_timestamp": 1796745600000i64});
        assert_eq!(claim_verdict(&claimable), ("claimable", 500));
        let claimed = json!({"enabled": true, "status": "claimed", "points": 500});
        assert_eq!(claim_verdict(&claimed), ("claimed", 500));
        let claiming = json!({"enabled": true, "status": "Claiming", "points": "500"});
        assert_eq!(claim_verdict(&claiming), ("claimable", 500));
        let off = json!({"enabled": false, "status": "claimable", "points": 500});
        assert_eq!(claim_verdict(&off), ("off", 500));
        let unknown = json!({"enabled": true, "status": "", "points": 0});
        assert_eq!(claim_verdict(&unknown), ("unknown", 0));
    }

    #[test]
    fn string_points_are_not_zero() {
        assert_eq!(num_i64(&json!("300")), 300);
        assert_eq!(num_i64(&json!("-100")), -100);
        let bills = vec![
            json!({"bill_id":"g1","points":"300","biz_type":"daily_grant","created_at":"2026-11-01T00:00:00","expire_at":"2026-11-02T23:59:59"}),
            json!({"bill_id":"c1","points":"-100","biz_type":"desktop","created_at":"2026-11-01T10:00:00"}),
        ];
        let r = rebuild(&bills, 0);
        assert_eq!(r["grants"][0]["pts"], 300.0);
        assert_eq!(r["grants"][0]["left"], 200.0);
        assert_eq!(r["consumed"], 100.0);
    }

    #[test]
    fn rebuild_prefers_expire_clear_over_replayed_consumption() {
        let bills = vec![
            json!({"bill_id":"g1","points":300,"biz_type":"daily_grant","created_at":"2026-11-01T00:00:00","expire_at":"2026-11-02T23:59:59"}),
            json!({"bill_id":"c1","points":-100,"biz_type":"desktop","created_at":"2026-11-01T10:00:00"}),
            json!({"bill_id":"e1","points":-200,"biz_type":"daily_expire","created_at":"2026-11-02T23:59:59","expire_at":"2026-11-02T23:59:59"}),
        ];
        let r = rebuild(&bills, 1893456000000);
        assert_eq!(r["grants"][0]["used"], 100.0);
        assert_eq!(r["grants"][0]["left"], 0.0);
        assert_eq!(r["consumed"], 100.0);
    }
}
