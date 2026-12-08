// T20 S7a：AStudio（讯飞星辰）额度 + 每日福利签到走 Rust。
//
// 登录态是 AStudio Data/userdata/astron-session.json 的明文会话；额度分通用/星火两档。
// 厂商只给逐包发放与逐笔消耗、不给逐包剩余，这里按 FEFO 摊派并与官方余额对账，
// 对不上就不显示推算值。签到是 client-popups 的 pending/complete。

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const BALANCE: &str = "https://agent.xfyun.cn/xingchen-studio/points/balance";
const DETAILS: &str = "https://agent.xfyun.cn/xingchen-studio/points/details";
const MEMBERSHIP: &str = "https://agent.xfyun.cn/xingchen-studio/membership/me";
const POPUP: &str = "https://agent.xfyun.cn/xingchen-studio/client-popups";
const UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 \
(KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

fn appdata() -> PathBuf {
    std::env::var("LOCALAPPDATA").or_else(|_| std::env::var("APPDATA"))
        .map(PathBuf::from).unwrap_or_default()
}

fn roaming() -> PathBuf {
    std::env::var("APPDATA").map(PathBuf::from).unwrap_or_default()
}

fn looks_like_astudio(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.contains("astudio") || n.contains("astron")
}

/// 在一个根下按目录名找登录档案：只看名字像 AStudio / Astron 的目录，再看它自己和
/// `userdata` / `data` 子目录。不做全盘递归——本机 LOCALAPPDATA 底下动辄十几万文件。
fn scan_dirs(base: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(base) else { return };
    for e in rd.flatten() {
        if !e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        if !looks_like_astudio(&e.file_name().to_string_lossy()) {
            continue;
        }
        let p = e.path();
        out.push(p.clone());
        out.push(p.join("userdata"));
        out.push(p.join("data"));
    }
}

fn candidates(profile: Option<&str>) -> Vec<PathBuf> {
    if let Some(p) = profile.filter(|p| !p.trim().is_empty()) {
        let p = PathBuf::from(p);
        return vec![p.clone(), p.join("userdata"), p.join("data")];
    }
    let mut raw: Vec<PathBuf> = Vec::new();
    if let Ok(env) = std::env::var("ASTUDIO_HOME") {
        let p = PathBuf::from(env);
        raw.push(p.clone());
        raw.push(p.join("userdata"));
    }
    let local = appdata();
    let roam = roaming();
    let bases = [
        local.clone(), roam.clone(),
        local.join("Programs"), roam.join("Programs"),
        PathBuf::from("C:/Program Files"), PathBuf::from("C:/Program Files (x86)"),
    ];
    for base in &bases {
        scan_dirs(base, &mut raw);
        for name in ["AStudio Data", "AStudio Canary Data", "AStudio Dev Data", "AStudio", "Astron Data"] {
            raw.push(base.join(name).join("userdata"));
            raw.push(base.join(name));
        }
    }
    // 装在别的盘（本机是 D:\Program Files\AStudio）时，可移植版会把 AStudio Data 放在安装盘旁边。
    // 这里只探一下盘符存不存在，不走 storage::drives() 的容量统计（那一趟会读卷信息，没必要）。
    for b in b'C'..=b'Z' {
        let letter = b as char;
        if !Path::new(&format!("{letter}:\\")).exists() { continue; }
        for name in ["Program Files", "Program Files (x86)"] {
            let base = PathBuf::from(format!("{letter}:\\{name}"));
            if !base.is_dir() { continue; }
            scan_dirs(&base, &mut raw);
            raw.push(base.join("AStudio Data").join("userdata"));
        }
    }
    // 登录档案在最前面：扫描出来的目录优先，显式名单兜底；同一条路径只留一次
    let mut out: Vec<PathBuf> = Vec::new();
    for p in raw {
        if !out.contains(&p) { out.push(p); }
    }
    out
}

fn read_session(dir: &Path) -> Result<Value, String> {
    let f = dir.join("astron-session.json");
    if !f.is_file() { return Err(format!("{} 不存在", f.display())); }
    let text = std::fs::read_to_string(&f).map_err(|e| format!("{} 解不开：{e}", f.display()))?;
    let mut v: Value = serde_json::from_str(&text).map_err(|e| format!("{} 解不开：{e}", f.display()))?;
    if v["token"].as_str().unwrap_or("").is_empty() && v["ssoSessionId"].as_str().unwrap_or("").is_empty() {
        return Err(format!("{} 里没有登录令牌（可能还没登录）", f.display()));
    }
    v["_from"] = json!(f.to_string_lossy());
    Ok(v)
}

fn session(profile: Option<&str>) -> Result<Value, String> {
    let dirs = candidates(profile);
    let mut last = String::new();
    for d in &dirs {
        match read_session(d) {
            Ok(v) => return Ok(v),
            Err(e) => last = e,
        }
    }
    // 以前只回最后一个候选的路径，看着像"只找了那一处"（本机就出现过这种误导：
    // 它其实试了九个目录，界面上却只显示 Program Files (x86) 那条）。
    let sample: Vec<String> = dirs.iter().take(4).map(|p| p.display().to_string()).collect();
    let more = if dirs.len() > sample.len() { format!(" 等 {} 处", dirs.len()) } else { String::new() };
    Err(format!(
        "没找到 AStudio 的登录数据（看了 {}{}；最后一次：{last}）——打开 AStudio 登录一次，\
         便携版可用 ASTUDIO_HOME 指到它的 userdata 目录",
        sample.join("、"), more
    ))
}

fn cookie(s: &Value) -> String {
    let sid = s["ssoSessionId"].as_str().or_else(|| s["token"].as_str()).unwrap_or("");
    let acct = s["accountId"].as_str().or_else(|| s["uid"].as_str()).unwrap_or("");
    let tok = s["token"].as_str().unwrap_or("");
    let mut p = Vec::new();
    if !sid.is_empty() { p.push(format!("ssoSessionId={sid}")); p.push(format!("sso_sessionid={sid}")); }
    p.push(format!("account_id={acct}"));
    p.push(format!("token={tok}"));
    p.join("; ")
}

fn get(sess: &Value, url: &str, params: &[(&str, &str)]) -> Result<Value, String> {
    let q = if params.is_empty() { String::new() } else {
        format!("?{}", params.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&"))
    };
    let response = crate::proxy::http_agent().get(&format!("{url}{q}"))
        .timeout(std::time::Duration::from_secs(12))
        .set("Accept", "application/json")
        .set("Cookie", &cookie(sess))
        .set("User-Agent", "agenthub")
        .call()
        .map_err(|e| format!("AStudio 请求失败：{e}"))?;
    let text = response.into_string().map_err(|e| format!("AStudio 响应读取失败：{e}"))?;
    let d: Value = serde_json::from_str(&text).map_err(|_| "AStudio 响应不是 JSON".to_string())?;
    if d["flag"].as_bool() != Some(true) || d["code"].as_i64() != Some(0) {
        return Err(format!("服务端返回异常：{}", d.to_string().chars().take(160).collect::<String>()));
    }
    Ok(d.get("data").cloned().unwrap_or(Value::Null))
}

fn iso_ms(v: &Value) -> i64 {
    if let Some(n) = v.as_i64() { return if n > 100_000_000_000 { n } else { n * 1000 }; }
    let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) else { return 0 };
    let t = s.replace('Z', "+00:00");
    for fmt in ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M:%S", "%Y-%m-%d"] {
        if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(&t, fmt) {
            use chrono::TimeZone;
            return chrono::Local.from_local_datetime(&dt).single()
                .map(|x| x.timestamp_millis()).unwrap_or(0);
        }
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(&t, "%Y-%m-%d") {
        use chrono::TimeZone;
        return chrono::Local.from_local_datetime(&d.and_hms_opt(0, 0, 0).unwrap()).single()
            .map(|x| x.timestamp_millis()).unwrap_or(0);
    }
    0
}

fn dt(ms: i64) -> String {
    if ms <= 0 { return "未给出".into(); }
    use chrono::TimeZone;
    chrono::Local.timestamp_millis_opt(ms).single()
        .map(|t| t.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_else(|| "未给出".into())
}

fn dt_full(ms: i64) -> String {
    if ms <= 0 { return String::new(); }
    use chrono::TimeZone;
    chrono::Local.timestamp_millis_opt(ms).single()
        .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string()).unwrap_or_default()
}

fn f(v: &Value) -> f64 {
    v.as_f64().or_else(|| v.as_i64().map(|x| x as f64))
        .or_else(|| v.as_str().and_then(|s| s.parse().ok())).unwrap_or(0.0)
}

fn allocate(grants: &[Value], debits: &[Value], _now: i64) -> Option<(Vec<f64>, Vec<f64>)> {
    let mut order: Vec<usize> = (0..grants.len()).collect();
    order.sort_by_key(|&i| (grants[i]["_exp_ms"].as_i64().unwrap_or(0),
                            grants[i]["_grant_ms"].as_i64().unwrap_or(0)));
    let mut left: Vec<f64> = grants.iter().map(|g| f(&g["total"])).collect();
    let mut used = vec![0.0; grants.len()];
    let mut spends: Vec<(i64, String, f64)> = debits.iter()
        .filter_map(|d| {
            let amt = f(&d["amount"]);
            (amt > 0.0).then(|| (d["_use_ms"].as_i64().unwrap_or(0),
                                 d["assetCode"].as_str().unwrap_or("").to_string(), amt))
        }).collect();
    spends.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    for (t, asset, amt) in spends {
        let mut need = amt;
        for &i in &order {
            if need <= 0.0 { break; }
            let g = &grants[i];
            if g["asset"].as_str().unwrap_or("") != asset { continue; }
            if g["_grant_ms"].as_i64().unwrap_or(0) > t { continue; }
            let exp = g["_exp_ms"].as_i64().unwrap_or(0);
            if exp != 0 && exp <= t { continue; }
            let take = need.min(left[i]);
            left[i] -= take; used[i] += take; need -= take;
        }
    }
    Some((left, used))
}

fn groups(sess: &Value, data: &Value, grants: &[Value], debits: &[Value], now: i64) -> (Vec<Value>, String) {
    let alloc = if debits.is_empty() { None } else { allocate(grants, debits, now) };
    let assets = [("GENERAL_POINTS", "通用积分", "用于所有模型，以及插件、Skill 调用等费用"),
                  ("SPARK_POINTS", "星火专属积分", "仅用于星火（讯飞）模型的消耗，不含插件、Skill 调用等其他费用")];
    let mut verify = std::collections::HashMap::new();
    if let Some((left, _)) = alloc.as_ref() {
        for (asset, _, _) in assets {
            let sum: f64 = grants.iter().enumerate().filter(|(_, g)| g["asset"].as_str() == Some(asset))
                .filter(|(_, g)| g["_exp_ms"].as_i64().unwrap_or(0) == 0 || g["_exp_ms"].as_i64().unwrap_or(0) > now)
                .map(|(i, _)| left[i]).sum();
            let official = if asset == "GENERAL_POINTS" {
                f(&data["memberBalance"]) + f(&data["activityBalance"]) + f(&data["buyBalance"])
            } else { f(&data["sparkTotalBalance"]) };
            verify.insert(asset, (sum - official).abs() < 0.01);
            if verify[asset] == false { break; }
        }
    }
    let mut out = Vec::new();
    for (asset, gname, scope) in assets {
        let (gt, gr) = if asset == "GENERAL_POINTS" {
            (f(&data["memberTotal"]) + f(&data["activityTotal"]) + f(&data["buyTotal"]),
             f(&data["memberBalance"]) + f(&data["activityBalance"]) + f(&data["buyBalance"]))
        } else { (f(&data["sparkTotalAmount"]), f(&data["sparkTotalBalance"])) };
        let items: Vec<Value> = grants.iter().filter(|g| g["asset"].as_str() == Some(asset)).cloned().collect();
        if gt <= 0.0 && items.is_empty() { continue; }
        let live_ms: Vec<i64> = items.iter().filter_map(|g| g["_exp_ms"].as_i64()).filter(|x| *x > now).collect();
        let mut its = Vec::new();
        for g in &items {
            let mut it = g.clone();
            if let Some(obj) = it.as_object_mut() {
                for k in ["asset", "ms", "_exp_ms", "_grant_ms"] { obj.remove(k); }
                obj.insert("granted_on".into(), json!(dt_full(g["_grant_ms"].as_i64().unwrap_or(0))));
            }
            its.push(it);
        }
        if let Some((left, used)) = alloc.as_ref() {
            if verify.get(asset) == Some(&true) {
                for (i, g) in grants.iter().enumerate() {
                    if g["asset"].as_str() != Some(asset) { continue; }
                    let idx = its.iter().position(|x| x["label"] == g["label"] && x["total"] == g["total"]).unwrap_or(usize::MAX);
                    if idx != usize::MAX {
                        its[idx]["left"] = json!((left[i] * 1000.0).round() / 1000.0);
                        its[idx]["used"] = json!((used[i] * 1000.0).round() / 1000.0);
                        if g["_exp_ms"].as_i64().unwrap_or(0) != 0 && g["_exp_ms"].as_i64().unwrap_or(0) <= now {
                            its[idx]["voided"] = json!((left[i] * 1000.0).round() / 1000.0);
                        }
                    }
                }
            }
        }
        out.push(json!({
            "name": gname, "scope": scope, "unit": "积分", "official_pool": true,
            "total": gt, "used": (gt - gr).max(0.0), "remaining": gr,
            "expiresAt": live_ms.iter().min().copied().unwrap_or(0),
            "items": its,
        }));
    }
    let mut err = String::new();
    if !verify.is_empty() && verify.values().any(|v| !v) {
        let bad: Vec<&str> = assets.iter().filter(|(a, _, _)| verify.get(a) == Some(&false)).map(|(a, _, _)| *a).collect();
        err = format!("逐包剩余是按「先到期先扣」推算的，与官方余额没对上（{}），所以没显示逐包剩余", bad.join("、"));
    }
    (out, err)
}

pub(crate) fn entry_from_raw(raw: &Value) -> Result<Value, String> {
    let mut e = crate::local_quota::qoder_entry_from_raw("astudio", raw)?;
    let mut groups = e["groups"].as_array().cloned().unwrap_or_default();
    for g in groups.iter_mut() {
        if let Some(rem) = g["remaining"].as_f64() {
            g["left"] = json!(rem);
            g["live_left"] = json!(rem);
        }
    }
    e["groups"] = json!(groups);
    let gl: Vec<f64> = e["groups"].as_array().into_iter().flatten().filter_map(|g| g["left"].as_f64()).collect();
    let gt: Vec<f64> = e["groups"].as_array().into_iter().flatten().filter_map(|g| g["total"].as_f64()).collect();
    e["left"] = if gl.is_empty() { Value::Null } else { json!(gl.iter().sum::<f64>()) };
    e["total"] = if gt.is_empty() { Value::Null } else { json!(gt.iter().sum::<f64>()) };
    if let Some(err) = raw["live_error"].as_str().filter(|s| !s.is_empty()) {
        e["liveError"] = json!(err);
    }
    Ok(e)
}

fn raw_quota(sess: &Value) -> Result<Value, String> {
    let data = get(sess, BALANCE, &[])?;
    let plan = get(sess, MEMBERSHIP, &[]).ok().and_then(|p| p["planName"].as_str().map(str::to_string)).unwrap_or_default();
    let mut grants = Vec::new();
    for page in 1..=20 {
        let det = match get(sess, DETAILS, &[("direction", "CREDIT"), ("pageNum", &page.to_string()), ("pageSize", "100")]) {
            Ok(d) => d, Err(_) => break,
        };
        let items = det["items"].as_array().cloned().unwrap_or_default();
        for it in &items {
            let asset = it["assetCode"].as_str().unwrap_or("GENERAL_POINTS");
            let entry = match (asset, it["sourceType"].as_str().unwrap_or("")) {
                ("GENERAL_POINTS", "PURCHASE") => "购买积分",
                ("GENERAL_POINTS", "MEMBERSHIP") => "套餐基础",
                ("GENERAL_POINTS", "ACTIVITY") | ("GENERAL_POINTS", "CMP") | ("GENERAL_POINTS", "REDEEM_CODE") => "平台奖励",
                ("SPARK_POINTS", "PURCHASE") => "购买积分",
                ("SPARK_POINTS", "MEMBERSHIP") => "套餐赠送",
                ("SPARK_POINTS", "ACTIVITY") | ("SPARK_POINTS", "CMP") | ("SPARK_POINTS", "REDEEM_CODE") => "活动赠送",
                _ => "",
            };
            let exp = iso_ms(&it["expireTime"]);
            grants.push(json!({
                "asset": asset, "label": it["reason"].as_str().or_else(|| it["sourceType"].as_str()).unwrap_or("积分入账"),
                "total": it["amount"], "used": null, "left": null,
                "expires_on": dt(exp), "ms": exp, "unit": "积分", "detail": entry,
                "_exp_ms": exp, "_grant_ms": iso_ms(&it["createTime"]),
            }));
        }
        if items.len() < det["total"].as_i64().unwrap_or(0) as usize { continue; } else { break; }
    }
    let mut debits = Vec::new();
    for page in 1..=20 {
        let det = match get(sess, DETAILS, &[("direction", "DEBIT"), ("pageNum", &page.to_string()), ("pageSize", "100")]) {
            Ok(d) => d, Err(_) => break,
        };
        let items = det["items"].as_array().cloned().unwrap_or_default();
        for mut it in items {
            it["_use_ms"] = json!(iso_ms(&it["createTime"]));
            debits.push(it);
        }
        if det["items"].as_array().map(|x| x.len()).unwrap_or(0) < det["total"].as_i64().unwrap_or(0) as usize { continue; } else { break; }
    }
    let now = chrono::Local::now().timestamp_millis();
    let (groups, err) = groups(sess, &data, &grants, &debits, now);
    let total: f64 = groups.iter().map(|g| f(&g["total"])).sum();
    let remain: f64 = groups.iter().map(|g| f(&g["remaining"])).sum();
    let exps: Vec<i64> = groups.iter().filter_map(|g| g["expiresAt"].as_i64()).filter(|x| *x > 0).collect();
    let shaped = json!({
        "userId": sess["accountId"].as_str().or_else(|| sess["uid"].as_str()).unwrap_or(""),
        "userType": format!("astron{}", if f(&data["sparkMemberTotal"]) > 0.0 { "·星火会员" } else { "" }),
        "subscriptionPackageName": plan,
        "expiresAt": exps.iter().min().copied().unwrap_or(0),
        "isQuotaExceeded": remain <= 0.0,
        "totalUsagePercentage": if total > 0.0 { (total - remain) / total } else { 0.0 },
        "vendorGroups": groups,
        "raw": data,
    });
    let who = json!({"name": sess["nickname"].as_str().or_else(|| sess["mobile"].as_str()).unwrap_or("AStudio"),
                     "accountId": sess["accountId"].as_str().unwrap_or("")});
    let mut out = json!({"data": shaped, "who": who, "source": "server",
                         "auth_from": sess["_from"], "auth_kind": "astron-session.json"});
    if !err.is_empty() { out["live_error"] = json!(err); }
    Ok(out)
}

pub fn fetch(profile: Option<&str>) -> Result<crate::local_quota::Quota, String> {
    let sess = session(profile)?;
    let raw = raw_quota(&sess)?;
    let mut e = entry_from_raw(&raw)?;
    let account = e["account"].as_str().unwrap_or("").to_string();
    let merged = crate::quota_ledger::merge("astudio", &account, &e["groups"]);
    e["groups"] = merged;
    let gl: Vec<f64> = e["groups"].as_array().into_iter().flatten().filter_map(|g| g["left"].as_f64()).collect();
    let gt: Vec<f64> = e["groups"].as_array().into_iter().flatten().filter_map(|g| g["total"].as_f64()).collect();
    e["left"] = if gl.is_empty() { Value::Null } else { json!(gl.iter().sum::<f64>()) };
    e["total"] = if gt.is_empty() { Value::Null } else { json!(gt.iter().sum::<f64>()) };
    let stdout = serde_json::to_vec(&json!([e])).map_err(|e| e.to_string())?;
    crate::local_quota::parse_quota_output("astudio", profile, true, &stdout, &[])
}

fn popup_headers(sess: &Value) -> Vec<(String, String)> {
    vec![("Accept".into(), "application/json".into()), ("Content-Type".into(), "application/json".into()),
         ("Cookie".into(), cookie(sess)), ("clientType".into(), "21".into()),
         ("studioVersion".into(), "3.5.0".into()), ("Origin".into(), "https://agent.xfyun.cn".into()),
         ("Referer".into(), "https://agent.xfyun.cn/".into()), ("User-Agent".into(), UA.into())]
}

fn popup_request(sess: &Value, path: &str, body: Option<&Value>) -> Result<Value, String> {
    let mut r = crate::proxy::http_agent().request(if body.is_some() { "POST" } else { "GET" }, &format!("{POPUP}{path}"))
        .timeout(std::time::Duration::from_secs(15));
    for (k, v) in popup_headers(sess) { r = r.set(&k, &v); }
    let resp = match body { Some(b) => r.send_string(&b.to_string()), None => r.call() }
        .map_err(|e| format!("AStudio 弹窗请求失败：{e}"))?;
    let text = resp.into_string().map_err(|e| format!("AStudio 弹窗读取失败：{e}"))?;
    serde_json::from_str(&text).map_err(|_| "AStudio 弹窗不是 JSON".to_string())
}

fn daily_granted(sess: &Value) -> (Option<Value>, String) {
    match get(sess, DETAILS, &[("direction", "CREDIT"), ("pageNum", "1"), ("pageSize", "20")]) {
        Ok(d) => {
            let today = chrono::Local::now().format("%Y-%m-%d").to_string();
            let hit = d["items"].as_array().into_iter().flatten().find(|it| {
                it["createTime"].as_str().unwrap_or("").starts_with(&today)
                    && it["reason"].as_str().unwrap_or("").contains("每日登录")
            }).cloned();
            (hit, String::new())
        }
        Err(e) => (None, e),
    }
}

pub fn status(profile: Option<&str>) -> Result<Value, String> {
    let sess = session(profile)?;
    let d = popup_request(&sess, "/pending", None)?;
    if d["flag"].as_bool() != Some(true) || d["code"].as_i64() != Some(0) {
        return Err(format!("服务端返回异常：{}", d.to_string().chars().take(140).collect::<String>()));
    }
    let pop = d["data"].as_array().into_iter().flatten().find(|x| {
        x["componentType"].as_str() == Some("DAILY_REWARD_DIALOG")
            || x["popupCode"].as_str().unwrap_or("").contains("DAILY_LOGIN")
    }).cloned();
    let (got, gerr) = daily_granted(&sess);
    let account = sess["nickname"].as_str().unwrap_or("");
    if pop.is_none() {
        if let Some(g) = got {
            return Ok(json!({"supported": true, "auto": true, "signed_today": true, "claimable": false,
                "activity_on": true, "account": account, "reward": g["amount"], "granted_at": g["createTime"],
                "unit": "积分", "words": {"done": "今天已到账"},
                "note": "今天这份已到账，服务端没再挂这条运营位", "source": format!("{POPUP}/pending")}));
        }
        if !gerr.is_empty() { return Err(format!("AStudio 积分流水读取失败：{gerr}")); }
        return Ok(json!({"supported": true, "auto": false, "signed_today": false, "claimable": false,
            "activity_on": true, "need_login": true, "account": account, "reward": 100, "unit": "积分",
            "words": {"done": "今天已到账", "go": "今天待确认", "act": "确认领取", "wait": "今天还没登录"},
            "note": "今日积分未到账；请打开 AStudio 登录，到账后可在这里确认。", "source": format!("{POPUP}/pending")}));
    }
    let pop = pop.unwrap();
    let payload = pop.get("payload").cloned().unwrap_or_else(|| json!({}));
    let reward = got.as_ref().and_then(|g| Some(g["amount"].clone())).filter(|v| !v.is_null())
        .or_else(|| payload["points"].clone().into()).unwrap_or(json!(100));
    let mut row = json!({
        "supported": true, "auto": true, "account": account, "activity_on": true,
        "signed_today": false, "claimable": true, "reward": reward,
        "granted_at": got.as_ref().and_then(|g| Some(g["createTime"].clone())).unwrap_or(json!("")),
        "title": payload["title"].clone(), "popup_id": pop["popupId"],
        "instance_key": pop["instanceKey"].as_str().unwrap_or(""), "unit": "积分",
        "words": {"done": "今天已到账", "go": "今天待确认", "act": "确认领取"},
        "note": if got.is_some() { "每日 100 积分登录就自动到账了，这个「领取」只是把弹窗确认掉" } else { "今天这份还没到账，点领取" },
        "source": format!("{POPUP}/pending"),
    });
    row["product"] = json!("astudio"); row["name"] = json!("AStudio");
    let now = chrono::Local::now();
    row["today"] = json!(now.format("%Y-%m-%d").to_string());
    Ok(row)
}

pub fn claim_at(profile: Option<&str>) -> Result<Value, String> {
    let sess = session(profile)?;
    let d = popup_request(&sess, "/pending", None)?;
    let pop = d["data"].as_array().into_iter().flatten().find(|x| {
        x["componentType"].as_str() == Some("DAILY_REWARD_DIALOG")
            || x["popupCode"].as_str().unwrap_or("").contains("DAILY_LOGIN")
    }).cloned().ok_or_else(|| "没有待确认的每日福利弹窗".to_string())?;
    let r = popup_request(&sess, "/complete", Some(&json!({"popupId": pop["popupId"], "instanceKey": pop["instanceKey"]})))?;
    let code = r["code"].as_i64();
    let msg = r["desc"].as_str().unwrap_or("");
    let already = code == Some(11003002) || msg.contains("已");
    let ok = r["flag"].as_bool() == Some(true) && code == Some(0);
    Ok(json!({"claimed": ok, "already": already,
        "message": if msg.is_empty() { if ok { "已提交领取" } else { "没领成" } } else { msg },
        "code": code, "credit": pop["payload"]["points"].clone()}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_finds_session_in_astudio_data_layout() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("Local");
        let data = base.join("AStudio Data").join("userdata");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("astron-session.json"),
            r#"{"token":"t-1","ssoSessionId":"s-1","accountId":"acct-1","nickname":"示例"}"#).unwrap();
        // 名字不像 AStudio 的目录不该被当候选：别把别家的 session.json 读进来
        std::fs::create_dir_all(base.join("CherryStudio")).unwrap();
        std::fs::write(base.join("CherryStudio").join("astron-session.json"), "{}").unwrap();

        let mut out = Vec::new();
        scan_dirs(&base, &mut out);
        assert!(out.iter().any(|p| p == &data), "AStudio Data/userdata 要被扫到");
        assert!(!out.iter().any(|p| p.starts_with(base.join("CherryStudio"))), "别家的目录不能混进来");

        let hit = out.iter().find(|p| read_session(p).is_ok()).expect("扫出来的目录要能直接读");
        let v = read_session(hit).unwrap();
        assert_eq!(v["accountId"], "acct-1");
        assert!(v["_from"].as_str().unwrap().ends_with("astron-session.json"));
    }

    #[test]
    fn astudio_dir_names_match_case_insensitively() {
        assert!(looks_like_astudio("AStudio Data"));
        assert!(looks_like_astudio("astudio"));
        assert!(looks_like_astudio("Astron-Data"));
        assert!(!looks_like_astudio("CherryStudio"));
        assert!(!looks_like_astudio("Visual Studio Setup"));
    }

    #[test]
    fn fefo_allocation_matches_python_fixture() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..").join("tests").join("fixtures").join("astudio-quota-parity.json");
        let f: Value = serde_json::from_str(&std::fs::read_to_string(&path).expect("read fixture"))
            .expect("fixture json");
        let grants = f["grants"].as_array().cloned().unwrap_or_default();
        let debits = f["debits"].as_array().cloned().unwrap_or_default();
        let (left, used) = allocate(&grants, &debits, 0).expect("allocate");
        let el: Vec<f64> = f["expected"]["left"].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect();
        let eu: Vec<f64> = f["expected"]["used"].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect();
        assert_eq!(left, el, "AStudio FEFO left 必须与 Python 一致");
        assert_eq!(used, eu, "AStudio FEFO used 必须与 Python 一致");
    }

    #[test]
    fn astudio_groups_are_marked_as_official_pools() {
        let data = json!({"memberTotal":100.0, "memberBalance":100.0,
            "activityTotal":0.0, "activityBalance":0.0, "buyTotal":0.0, "buyBalance":0.0,
            "sparkTotalAmount":0.0, "sparkTotalBalance":0.0});
        let (groups, _) = groups(&json!({}), &data, &[], &[], 0);
        assert!(!groups.is_empty());
        assert!(groups.iter().all(|g| g["official_pool"] == true));
    }

    #[test]
    fn fefo_allocation_skips_expired_and_respects_grant_time() {
        let grants = vec![
            json!({"asset":"GENERAL_POINTS","total":100.0,"_exp_ms":1000,"_grant_ms":0,"label":"a"}),
            json!({"asset":"GENERAL_POINTS","total":100.0,"_exp_ms":2000,"_grant_ms":0,"label":"b"}),
        ];
        let debits = vec![json!({"assetCode":"GENERAL_POINTS","amount":50.0,"_use_ms":500})];
        let (left, used) = allocate(&grants, &debits, 0).unwrap();
        assert_eq!(left, vec![50.0, 100.0]);
        assert_eq!(used, vec![50.0, 0.0]);
    }
}
