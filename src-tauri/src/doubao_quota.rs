// T20 S4b：Doubao 额度只读走 Rust。
//
// Cookies 是 Chromium SQLite + os_crypt v10/v11（主密钥在 Local State + DPAPI）；
// 余额走 quota/summary（聚合窗口）+ overview（逐包）。失败由 local_quota 回退 Python。

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

const MAIN: &str = "https://www.doubao.com";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
(KHTML, like Gecko) Chrome/147.0.0.0 Safari/537.36 Doubao/2.32.6";
const COMMON: &str = "version_code=20800&language=zh&device_platform=web&doubao_device_platform=desktop&aid=497858&real_aid=497858&pkg_type=release_version&device_id=&region=CN&sys_region=CN&samantha_web=1&web_platform=desktop&use-olympus-account=1";

pub(crate) fn home(profile: Option<&str>) -> PathBuf {
    home_for(profile, false)
}

pub(crate) fn home_for(profile: Option<&str>, work: bool) -> PathBuf {
    if let Some(p) = profile.filter(|p| !p.is_empty()) {
        let p = PathBuf::from(p);
        return if p.join("User Data").is_dir() { p.join("User Data") } else { p };
    }
    std::env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join(if work { "DoubaoWork" } else { "Doubao" })
        .join("User Data")
}

pub(crate) fn master_key(ls: &Path) -> Result<[u8; 32], String> {
    let text = std::fs::read_to_string(ls).map_err(|e| format!("读不到 {}：{e}", ls.display()))?;
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("{} 不是 JSON：{e}", ls.display()))?;
    let b64 = v["os_crypt"]["encrypted_key"].as_str()
        .ok_or_else(|| "Local State 里没有 os_crypt.encrypted_key".to_string())?;
    let raw = crate::secrets::b64_decode(b64)?;
    let body = raw.strip_prefix(b"DPAPI".as_ref())
        .ok_or_else(|| "主密钥不是 DPAPI 信封".to_string())?;
    let plain = crate::secrets::dpapi_open(&crate::secrets::b64_encode(body))?;
    if plain.len() < 32 {
        return Err(format!("主密钥长度不对：{}", plain.len()));
    }
    let mut k = [0u8; 32];
    k.copy_from_slice(&plain[..32]);
    Ok(k)
}

fn decrypt_cookie(key: &[u8; 32], host: &str, blob: &[u8]) -> Option<String> {
    if blob.len() < 3 + 12 + 16 || !(blob.starts_with(b"v10") || blob.starts_with(b"v11")) {
        return None;
    }
    let pt = crate::agentcrypt::aes_gcm_decrypt(key, &blob[3..15], &blob[15..], &[]).ok()?;
    let host_hash = Sha256::digest(host.as_bytes());
    let pt = if pt.len() >= 32 && pt[..32] == host_hash[..] { &pt[32..] } else { &pt[..] };
    Some(String::from_utf8_lossy(pt).into_owned())
}

fn cached_cookie() -> Option<String> {
    let path = crate::registry::base_dir().join("doubao_auth.dpapi");
    let bytes = std::fs::read(path).ok()?;
    let plain = crate::secrets::dpapi_open(&crate::secrets::b64_encode(&bytes)).ok()?;
    let v: Value = serde_json::from_slice(&plain).ok()?;
    v["cookie"].as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

pub(crate) fn cookie_header(profile: Option<&str>) -> Result<String, String> {
    cookie_header_for(profile, false)
}

pub(crate) fn cookie_header_for(profile: Option<&str>, work: bool) -> Result<String, String> {
    let home = home_for(profile, work);
    let db = home.join("Default").join("Network").join("Cookies");
    if !db.is_file() {
        return cached_cookie().ok_or_else(|| format!("没找到豆包的 Cookies 库（{}）", db.display()));
    }
    let key = master_key(&home.join("Local State"))?;
    let tmp = std::env::temp_dir().join(format!(
        "doubao_ck_{}_{}.db",
        std::process::id(),
        chrono::Local::now().timestamp_millis()
    ));
    let copied = std::fs::copy(&db, &tmp).is_ok();
    if !copied {
        return cached_cookie().ok_or_else(|| "豆包 Cookies 库被独占，且没有可用缓存".to_string());
    }
    let result = (|| -> Result<String, String> {
        let con = rusqlite::Connection::open(&tmp).map_err(|e| format!("打开 Cookies 库失败：{e}"))?;
        let mut stmt = con.prepare("select host_key, name, encrypted_value, value from cookies")
            .map_err(|e| format!("查询 Cookies 失败：{e}"))?;
        let rows = stmt.query_map([], |row| {
            let host: String = row.get(0)?;
            let name: String = row.get(1)?;
            let enc: Vec<u8> = row.get(2)?;
            let val: String = row.get(3)?;
            Ok((host, name, enc, val))
        }).map_err(|e| format!("遍历 Cookies 失败：{e}"))?;
        let mut parts = Vec::new();
        for row in rows.flatten() {
            let (host, name, enc, val) = row;
            if !host.trim_start_matches('.').ends_with("doubao.com") {
                continue;
            }
            let v = if !val.is_empty() {
                val
            } else {
                decrypt_cookie(&key, &host, &enc).unwrap_or_default()
            };
            if !v.is_empty() {
                parts.push(format!("{name}={v}"));
            }
        }
        if parts.is_empty() {
            return Err("豆包 Cookies 里没有 doubao.com 的会话".into());
        }
        Ok(parts.join("; "))
    })();
    let _ = std::fs::remove_file(&tmp);
    result.or_else(|_| cached_cookie().ok_or_else(|| "豆包 Cookies 解不开".to_string()))
}

pub(crate) fn req(path: &str, cookie: &str, body: Option<&Value>) -> Result<Value, String> {
    let url = format!("{MAIN}{path}?{COMMON}");
    let base = crate::proxy::http_agent()
        .request(if body.is_some() { "POST" } else { "GET" }, &url)
        .timeout(std::time::Duration::from_secs(25))
        .set("Accept", "application/json")
        .set("User-Agent", UA)
        .set("Cookie", cookie)
        .set("Referer", &format!("{MAIN}/chat/"));
    let response = match body {
        Some(b) => base.set("Content-Type", "application/json").send_string(&b.to_string()),
        None => base.call(),
    }.map_err(|e| format!("豆包请求失败：{e}"))?;
    let text = response.into_string().map_err(|e| format!("豆包响应读取失败：{e}"))?;
    let d: Value = serde_json::from_str(&text).map_err(|e| format!("豆包响应不是 JSON：{e}"))?;
    if let Some(code) = d.get("code").and_then(Value::as_i64) {
        if code != 0 {
            return Err(format!("豆包服务端 code={code} {}", d.get("message").and_then(Value::as_str).unwrap_or("")));
        }
    }
    Ok(d.get("data").cloned().unwrap_or(d))
}

fn dnum(v: &Value) -> f64 {
    v.as_f64()
        .or_else(|| v.as_i64().map(|x| x as f64))
        .or_else(|| v.as_str().map(|s| s.replace(',', "").trim().parse().unwrap_or(0.0)))
        .unwrap_or(0.0)
}

fn dt_text(ms: i64) -> String {
    if ms <= 0 { return "未给出".into(); }
    use chrono::TimeZone;
    chrono::Local.timestamp_millis_opt(ms).single()
        .map(|t| t.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_else(|| "未给出".into())
}

fn wallet_groups(d: &Value) -> Vec<Value> {
    let sec = &d["incentive_quota_section"];
    let count = sec["entitlement_count"].as_i64().unwrap_or(0);
    let mut groups = Vec::new();
    for g in sec["window_limit_groups"].as_array().into_iter().flatten() {
        let name = g["feature_group_name"].as_str().unwrap_or("活动赠送额度");
        let mut items = Vec::new();
        let (mut tot, mut used, mut left, mut exp_min) = (0.0, 0.0, 0.0, 0i64);
        for w in g["window_limits"].as_array().into_iter().flatten() {
            let t = dnum(&w["total_amount"]);
            let u = dnum(&w["used_amount"]);
            let exp = w["end_time"].as_i64().unwrap_or(0);
            if t == 0.0 && u == 0.0 { continue; }
            items.push(json!({
                "label": name, "total": t, "used": u, "left": (t - u).max(0.0),
                "expires_on": dt_text(exp), "unit": "额度",
                "aggregate": true,
                "detail": if count > 1 { format!("{count} 个额度包合并计 · PC 接口只给合并窗口，逐包明细只在手机 App「可用额度」里") } else { String::new() },
            }));
            tot += t; used += u; left += (t - u).max(0.0);
            if exp > 0 && (exp_min == 0 || exp < exp_min) { exp_min = exp; }
        }
        if items.is_empty() { continue; }
        groups.push(json!({
            "name": name, "category": "平台奖励积分", "unit": "额度",
            "total": tot, "used": used, "remaining": left, "used_known": true,
            "expiresAt": exp_min, "pack_count": count, "items": items,
        }));
    }
    groups
}

fn overview_group(d: &Value) -> Option<Value> {
    let ents = d["incentive_quota_entitlements"].as_array()?;
    let mut packs = Vec::new();
    let mut exp_min = 0i64;
    for x in ents {
        let t = dnum(&x["total_amount"]);
        let u = dnum(&x["used_amount"]);
        if t <= 0.0 { continue; }
        let exp = x["end_time"].as_i64().unwrap_or(0);
        if exp > 0 && (exp_min == 0 || exp < exp_min) { exp_min = exp; }
        packs.push(json!({
            "label": "活动赠送额度", "total": t, "used": u, "left": (t - u).max(0.0),
            "unit": "额度", "expires_on": dt_text(exp),
            "resource_id": x["entitlement_id"].as_str().or_else(|| x["id"].as_str()).unwrap_or(""),
            "granted_on": "", "granted_src": "", "detail": "",
        }));
    }
    packs.sort_by_key(|p| p["expires_on"].as_str().unwrap_or("").to_string());
    let ptot: f64 = packs.iter().map(|p| dnum(&p["total"])).sum();
    let pused: f64 = packs.iter().map(|p| dnum(&p["used"])).sum();
    Some(json!({
        "name": "活动赠送额度", "category": "平台奖励积分", "unit": "额度",
        "total": ptot, "used": pused, "remaining": (ptot - pused).max(0.0),
        "used_known": true, "expiresAt": exp_min, "pack_count": packs.len(),
        "items": packs,
    }))
}

pub fn fetch(profile: Option<&str>) -> Result<crate::local_quota::Quota, String> {
    fetch_kind(profile, false, "doubao")
}

pub(crate) fn fetch_kind(profile: Option<&str>, work: bool, store: &str) -> Result<crate::local_quota::Quota, String> {
    let cookie = cookie_header_for(profile, work)?;
    // canonical 地址必须带尾斜杠：无斜杠会 302，ureq 跨重定向不重放 Cookie，
    // 服务端就会返回 name=account_info_error。
    let info = req("/passport/account/info/v2/", &cookie, None)?;
    let uid = info["user_id"].as_str().or_else(|| info["user_id_str"].as_str()).unwrap_or("");
    let name = info["name"].as_str()
        .filter(|s| !s.trim().is_empty() && *s != "account_info_error")
        .or_else(|| info["mobile"].as_str().filter(|s| !s.trim().is_empty()))
        .unwrap_or("豆包账号");
    let who = json!({"name": name, "userId": uid});
    let summary = req("/alice/commerce/sale/subscription/quota/summary/", &cookie,
        Some(&json!({"product_line": "membership"})))?;
    let overview = req("/alice/commerce/sale/subscription/overview/", &cookie,
        Some(&json!({"product_line": "membership"}))).ok();
    let mut groups = wallet_groups(&summary);
    if let Some(ov) = overview.as_ref().and_then(overview_group) {
        groups = vec![ov];
    }
    let total: f64 = groups.iter().map(|g| g["total"].as_f64().unwrap_or(0.0)).sum();
    let used: f64 = groups.iter().map(|g| g["used"].as_f64().unwrap_or(0.0)).sum();
    let exp = groups.iter().filter_map(|g| g["expiresAt"].as_i64()).filter(|x| *x > 0).min().unwrap_or(0);
    let data = json!({
        "userId": uid,
        "userType": "豆包账号",
        "expiresAt": exp,
        "isQuotaExceeded": !groups.is_empty() && total - used <= 0.0,
        "totalUsagePercentage": if total > 0.0 { used / total } else { 0.0 },
        "vendorGroups": groups,
        "raw": {"userId": uid, "mobile": info["mobile"].clone(), "avatar": info["avatar_url"].clone()},
    });
    let raw = json!({
        "data": data, "who": who, "source": "server",
        "auth_from": format!("{}/Default/Network/Cookies", home_for(profile, work).display()),
        "auth_kind": "doubao.com 会话 cookie（Chromium os_crypt v10）",
    });
    let mut entry = crate::local_quota::qoder_entry_from_raw(store, &raw)?;
    let account = entry["account"].as_str().unwrap_or("").to_string();
    let merged = crate::quota_ledger::merge(store, &account, &entry["groups"]);
    let gl: Vec<f64> = merged.as_array().into_iter().flatten().filter_map(|g| g["left"].as_f64()).collect();
    let gt: Vec<f64> = merged.as_array().into_iter().flatten().filter_map(|g| g["total"].as_f64()).collect();
    entry["groups"] = merged;
    entry["left"] = if gl.is_empty() { Value::Null } else { json!(gl.iter().sum::<f64>()) };
    entry["total"] = if gt.is_empty() { Value::Null } else { json!(gt.iter().sum::<f64>()) };
    let stdout = serde_json::to_vec(&json!([entry])).map_err(|e| e.to_string())?;
    crate::local_quota::parse_quota_output(store, profile, true, &stdout, &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dnum_accepts_vendor_string_amounts() {
        assert_eq!(dnum(&json!("1,234.50")), 1234.5);
        assert_eq!(dnum(&json!(12.5)), 12.5);
        assert_eq!(dnum(&Value::Null), 0.0);
    }

    #[test]
    #[ignore]
    #[cfg(windows)]
    fn doubao_quota_real_readonly() {
        match fetch(None) {
            Ok(q) => println!("DOUBAO_QUOTA {}", serde_json::to_string(&json!({
                "left": q.left, "total": q.total, "expires": q.expires_on,
                "source": q.source, "packs": q.portions.len(), "groups": q.groups.len(),
            })).unwrap()),
            Err(e) => println!("DOUBAO_QUOTA_ERR {e}"),
        }
    }
}
