// T20 S4b：QwenWork（千问办公）额度只读走 Rust。
//
// 登录态是 auth-v2.dat 的 os_crypt v10（AES-256-GCM，主密钥在 Local State + DPAPI）；
// 余额走 account-context + wallets，整形后复用 quota_ledger::merge 补回过期台账。

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const API: &str = "https://gateway.qwenwork.cn";
const CONTEXT: &str = "/api/v1/adapter/user/account-context?include=user,plan,quota,page,data_sharing";
const WALLETS: &str = "/api/v1/adapter/user/wallets?page_size=100";

fn num(v: &Value) -> f64 {
    v.as_f64()
        .or_else(|| v.as_i64().map(|x| x as f64))
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .unwrap_or(0.0)
}

fn iso_ms(s: &str) -> i64 {
    let s = s.trim();
    if s.is_empty() {
        return 0;
    }
    if let Ok(v) = s.parse::<i64>() {
        return v;
    }
    if let Ok(t) = chrono::DateTime::parse_from_rfc3339(s) {
        return t.timestamp_millis();
    }
    for fmt in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(t) = chrono::NaiveDateTime::parse_from_str(s, fmt) {
            use chrono::TimeZone;
            return chrono::Local.from_local_datetime(&t).single()
                .map(|x| x.timestamp_millis()).unwrap_or(0);
        }
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        use chrono::TimeZone;
        return chrono::Local.from_local_datetime(&d.and_hms_opt(0, 0, 0).unwrap())
            .single().map(|x| x.timestamp_millis()).unwrap_or(0);
    }
    0
}

fn exp_text(ms: i64) -> String {
    if ms <= 0 {
        return "未给出".into();
    }
    use chrono::TimeZone;
    chrono::Local.timestamp_millis_opt(ms).single()
        .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "未给出".into())
}

fn dirs(profile: Option<&str>) -> Vec<PathBuf> {
    if let Some(p) = profile.filter(|p| !p.is_empty()) {
        return vec![PathBuf::from(p)];
    }
    let mut out = Vec::new();
    if let Ok(v) = std::env::var("QWENWORK_HOME") {
        if !v.is_empty() { out.push(PathBuf::from(v)); }
    }
    if let Ok(root) = std::env::var("APPDATA") {
        let root = PathBuf::from(root);
        out.push(root.join("QwenWorkCN"));
        out.push(root.join("QwenWork"));
    }
    if let Ok(root) = std::env::var("LOCALAPPDATA") {
        out.push(PathBuf::from(root).join("QwenWorkCN"));
    }
    out
}

fn master_key(ls: &Path) -> Result<[u8; 32], String> {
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

fn read_login(d: &Path) -> Result<(String, Value, String, String), String> {
    let ls = d.join("Local State");
    if !ls.is_file() {
        return Err(format!("{} 里没有 Local State", d.display()));
    }
    let key = master_key(&ls)?;
    let mut last = "没有 auth-v2.dat / auth.dat".to_string();
    for name in ["auth-v2.dat", "auth.dat"] {
        let f = d.join(name);
        if !f.is_file() {
            last = format!("{} 不存在", f.display());
            continue;
        }
        let blob = std::fs::read(&f).map_err(|e| format!("读不到 {}：{e}", f.display()))?;
        let plain = match crate::agentcrypt::os_crypt_v10_decrypt(&key, &blob) {
            Ok(v) => v,
            Err(e) => { last = format!("{} 解不开：{e}", f.display()); continue; }
        };
        let j: Value = match serde_json::from_slice(&plain) {
            Ok(v) => v,
            Err(e) => { last = format!("{} 不是 JSON：{e}", f.display()); continue; }
        };
        let token = j["token"].as_str().unwrap_or("").trim().to_string();
        if !token.starts_with("eyJ") {
            last = format!("{} 的 token 是占位符或缺失", f.display());
            continue;
        }
        return Ok((
            token,
            j.get("user").cloned().unwrap_or_else(|| json!({})),
            f.to_string_lossy().into_owned(),
            format!("{name}(v10 os_crypt)"),
        ));
    }
    Err(last)
}

fn get_json(path: &str, token: &str) -> Result<Value, String> {
    let req = crate::proxy::http_agent()
        .get(&format!("{API}{path}"))
        .timeout(std::time::Duration::from_secs(15))
        .set("Accept", "application/json")
        .set("Authorization", &format!("Bearer {token}"))
        .set("User-Agent", "agenthub");
    let response = req.call().map_err(|e| format!("QwenWork 请求失败：{e}"))?;
    let text = response.into_string().map_err(|e| format!("QwenWork 响应读取失败：{e}"))?;
    let d: Value = serde_json::from_str(&text).map_err(|e| format!("QwenWork 响应不是 JSON：{e}"))?;
    if let Some(code) = d.get("code") {
        if !matches!(code.as_str(), Some("ok")) && code.as_i64() != Some(0) {
            return Err(format!("服务端返回异常：{}", d.to_string().chars().take(160).collect::<String>()));
        }
    }
    Ok(d.get("data").cloned().unwrap_or(d))
}

fn shaped_from(ctx: &Value, wal: &Value) -> Value {
    let user = ctx.get("user").cloned().unwrap_or_else(|| json!({}));
    let plan = ctx.get("plan").cloned().unwrap_or_else(|| json!({}));
    let quota = ctx.get("quota").cloned().unwrap_or_else(|| json!({}));
    let ws: Vec<Value> = wal.pointer("/active_wallets/wallets")
        .and_then(Value::as_array).cloned().unwrap_or_default();
    let tier = |k: &str| num(&wal[k]["total_balance"]);
    let daily = tier("daily_credits");
    let monthly = tier("monthly_credits");
    let longterm = tier("longterm_credits");
    let plan_credits: f64 = match plan["pid"].as_str().unwrap_or("") {
        "subscription-cn-free" => 100.0,
        _ => 0.0,
    };
    let now = chrono::Utc::now().timestamp_millis();
    let mut dated: Vec<i64> = ws.iter()
        .filter_map(|w| {
            let ms = iso_ms(w["valid_to"].as_str().unwrap_or(""));
            (ms > now && num(&w["balance"]) > 0.0).then_some(ms)
        })
        .collect();
    dated.sort();
    let pack = |name: &str, amount: f64, scope: &str| -> Option<Value> {
        if amount <= 0.0 { return None; }
        let hit = ws.iter().find(|w| {
            (num(&w["balance"]) - amount).abs() < 1e-6 && iso_ms(w["valid_to"].as_str().unwrap_or("")) > 0
        });
        let mut total = amount;
        let mut used = 0.0;
        if name == "套餐积分" && plan_credits > 0.0 {
            total = plan_credits.max(amount);
            used = (total - amount).max(0.0);
        }
        let exp_ms = hit.map(|w| iso_ms(w["valid_to"].as_str().unwrap_or("")))
            .unwrap_or_else(|| dated.first().copied().unwrap_or(0));
        Some(json!({
            "name": name, "total": total, "used": used, "remaining": amount,
            "unit": "积分", "scope": scope, "expiresAt": exp_ms,
            "items": [{
                "label": name, "total": total, "used": used, "left": amount,
                "unit": "积分", "expires_on": exp_text(exp_ms), "detail": "",
            }],
        }))
    };
    let mut groups: Vec<Value> = [
        ("每日赠送积分", daily, "每天登录赠送，通常次日作废"),
        ("套餐积分", monthly, "按套餐月度发放"),
        ("长期积分", longterm, "长期有效钱包"),
    ].into_iter().filter_map(|(n, v, s)| pack(n, v, s)).collect();
    let left = {
        let q = num(&quota["remaining"]);
        if q > 0.0 { q } else { daily + monthly + longterm }
    };
    if groups.is_empty() {
        groups.push(json!({
            "name": "积分", "total": left, "used": Value::Null, "remaining": left,
            "unit": "积分", "expiresAt": dated.first().copied().unwrap_or(0), "items": [],
        }));
    }
    let plan_name = plan["name"].as_str().or_else(|| user["planName"].as_str()).unwrap_or("");
    json!({
        "userId": user["id"].as_str().map(|s| s.to_string()).unwrap_or_else(|| user["id"].to_string()),
        "userType": plan["user_type"].as_str().unwrap_or("personal"),
        "subscriptionPackageName": plan_name,
        "expiresAt": dated.first().copied().unwrap_or(0),
        "isQuotaExceeded": quota["exceeded"].as_bool().unwrap_or(left <= 0.0),
        "totalUsagePercentage": 0,
        "vendorGroups": groups,
        "raw": {"quota": quota, "wallets": wal},
    })
}

pub fn fetch(profile: Option<&str>) -> Result<crate::local_quota::Quota, String> {
    let mut last = "没找到 QwenWorkCN 登录目录".to_string();
    for d in dirs(profile) {
        let (token, user, from, kind) = match read_login(&d) {
            Ok(v) => v,
            Err(e) => { last = e; continue; }
        };
        let ctx = get_json(CONTEXT, &token)?;
        let wal = get_json(WALLETS, &token)?;
        let data = shaped_from(&ctx, &wal);
        let who = json!({
            "name": user["name"].as_str().or_else(|| user["username"].as_str()).unwrap_or("千问办公"),
            "email": user["email"].as_str().unwrap_or(""),
            "userId": user["id"].as_str().map(|s| s.to_string()).unwrap_or_else(|| user["id"].to_string()),
            "plan": data["subscriptionPackageName"].clone(),
        });
        let raw = json!({
            "data": data, "who": who, "source": "server",
            "auth_from": from, "auth_kind": kind,
        });
        let mut entry = crate::local_quota::qoder_entry_from_raw("qwenwork", &raw)?;
        // Python cmd_quota 对非 Qoder 产品会 merge 台账，把本次没返回的过期包补回。
        let account = entry["account"].as_str().unwrap_or("").to_string();
        let merged = crate::quota_ledger::merge("qwenwork", &account, &entry["groups"]);
        let gl: Vec<f64> = merged.as_array().into_iter().flatten()
            .filter_map(|g| g["left"].as_f64()).collect();
        let gt: Vec<f64> = merged.as_array().into_iter().flatten()
            .filter_map(|g| g["total"].as_f64()).collect();
        entry["groups"] = merged;
        entry["left"] = if gl.is_empty() { Value::Null } else { json!(gl.iter().sum::<f64>()) };
        entry["total"] = if gt.is_empty() { Value::Null } else { json!(gt.iter().sum::<f64>()) };
        let stdout = serde_json::to_vec(&json!([entry])).map_err(|e| e.to_string())?;
        return crate::local_quota::parse_quota_output("qwenwork", profile, true, &stdout, &[]);
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore]
    #[cfg(windows)]
    fn qwenwork_quota_real_readonly() {
        match fetch(None) {
            Ok(q) => println!("QWENWORK_QUOTA {}", serde_json::to_string(&json!({
                "left": q.left, "total": q.total, "expires": q.expires_on,
                "source": q.source, "user_type": q.user_type, "packs": q.portions.len(),
                "groups": q.groups.len(),
            })).unwrap()),
            Err(e) => println!("QWENWORK_QUOTA_ERR {e}"),
        }
    }
}
