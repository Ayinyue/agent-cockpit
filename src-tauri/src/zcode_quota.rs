// T20 S6d：ZCode 额度只读走 Rust。
//
// 凭据解密/身份与 JWT 选择复用 zcode_auth；余额接口要求 X-Device-Mid，
// 服务端按 balances[] 给逐桶 token，单位不冒充 credits。

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const ORIGIN: &str = "https://zcode.z.ai";
const APP_VERSION: &str = "3.14.5";

fn root(profile: Option<&str>) -> PathBuf {
    profile.filter(|p| !p.trim().is_empty()).map(PathBuf::from)
        .unwrap_or_else(|| std::env::var("ZCODE_HOME").map(PathBuf::from)
            .unwrap_or_else(|_| crate::registry::home().join(".zcode")))
}

fn read_json(path: &Path) -> Result<Value, String> {
    let text = std::fs::read_to_string(path).map_err(|_| format!("没找到 ZCode 登录数据（{} 不存在）", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("{} 解不开：{e}", path.display()))
}

fn auth_kind(record: &Value) -> &'static str {
    if record.as_object().into_iter().flatten().any(|(_, v)| v.as_str().is_some_and(|s| s.starts_with("enc:v2:"))) {
        "enc:v2(系统凭据库)"
    } else {
        "enc:v1(AES-256-GCM)"
    }
}

fn device_mid(root: &Path) -> Result<String, String> {
    let p = root.join("v2").join("telemetry-state.json");
    let v = read_json(&p)?;
    let m = v["deviceMid"].as_str().unwrap_or("");
    if m.is_empty() {
        return Err(format!("读不到 deviceMid（{}）——服务端靠它认客户端，缺了必报 parameter error", p.display()));
    }
    Ok(m.to_string())
}

pub(crate) fn shaped_from(data: &Value, who: &Value, auth_from: &str, kind: &str) -> Value {
    let balances: Vec<&Value> = data["balances"].as_array().into_iter().flatten()
        .filter(|b| b.is_object()).collect();
    let plans: Vec<&Value> = data["plans"].as_array().into_iter().flatten()
        .filter(|p| p.is_object()).collect();
    let active: Vec<&&Value> = plans.iter().filter(|p| p["status"].as_str().unwrap_or("").eq_ignore_ascii_case("active")).collect();
    let total: f64 = balances.iter().map(|b| b["total_units"].as_f64().unwrap_or(0.0)).sum();
    let used: f64 = balances.iter().map(|b| b["used_units"].as_f64().unwrap_or(0.0)).sum();
    let remain: f64 = balances.iter().map(|b| {
        b.get("remaining_units").and_then(Value::as_f64)
            .or_else(|| b.get("available_units").and_then(Value::as_f64)).unwrap_or(0.0)
    }).sum();
    let mut exps: Vec<i64> = balances.iter().filter_map(|b| b["expires_at"].as_i64()).filter(|x| *x != 0).collect();
    exps.sort_unstable();
    let packs: Vec<Value> = balances.iter().map(|b| json!({
        "name": b["show_name"].as_str().or_else(|| b["entitlement_id"].as_str()).unwrap_or("额度"),
        "total": b["total_units"], "used": b["used_units"],
        "remaining": b.get("remaining_units").or_else(|| b.get("available_units")),
        "unit": b["unit_type"].as_str().unwrap_or("token"),
        "expiresAt": b["expires_at"].as_i64().unwrap_or(0) * 1000,
    })).collect();
    let user_type = if active.is_empty() {
        plans.first().and_then(|p| p["name"].as_str()).unwrap_or("无套餐").to_string()
    } else {
        active.iter().map(|p| p["name"].as_str().unwrap_or("")).collect::<Vec<_>>().join(" / ")
    };
    let shaped = json!({
        "userId": who["user_id"].as_str().or_else(|| who["id"].as_str()).unwrap_or(""),
        "userType": user_type,
        "expiresAt": exps.first().map(|x| x * 1000).unwrap_or(0),
        "isQuotaExceeded": !balances.is_empty() && remain <= 0.0,
        "totalUsagePercentage": if total != 0.0 { used / total } else { 0.0 },
        "userQuota": null,
        "dedicatedResourcePackages": packs,
        "raw": data,
    });
    json!({
        "data": shaped, "who": who, "source": "server",
        "auth_from": auth_from, "auth_kind": kind,
    })
}

pub(crate) fn entry_from_raw(raw: &Value) -> Result<Value, String> {
    crate::local_quota::qoder_entry_from_raw("zcode", raw)
}

fn fetch_raw(root: &Path) -> Result<Value, String> {
    let cred = root.join("v2").join("credentials.json");
    let record = read_json(&cred)?;
    let who = crate::zcode_auth::identity(&record)?;
    if who["has_auth"] != true {
        return Err("credentials.json 里没有可用的 ZCode 登录".into());
    }
    let uid = who["user_id"].as_str().unwrap_or("");
    let jwt = crate::zcode_auth::proxy_credential(&record, uid)?["jwt"].as_str().unwrap_or("").to_string();
    let mid = device_mid(root)?;
    let url = format!("{ORIGIN}/api/v1/zcode-plan/billing/balance?app_version={APP_VERSION}");
    let response = crate::proxy::http_agent().request("GET", &url)
        .timeout(std::time::Duration::from_secs(12))
        .set("Accept", "application/json")
        .set("Authorization", &format!("Bearer {jwt}"))
        .set("User-Agent", &format!("ZCode/{APP_VERSION}"))
        .set("HTTP-Referer", ORIGIN)
        .set("X-Title", "Z Code@electron")
        .set("X-ZCode-App-Version", APP_VERSION)
        .set("X-Device-Mid", &mid)
        .call()
        .map_err(|e| match e { ureq::Error::Status(c, _) => format!("HTTP {c}"), other => format!("{other}") })?;
    let text = response.into_string().map_err(|e| format!("ZCode 响应读取失败：{e}"))?;
    let d: Value = serde_json::from_str(&text).map_err(|_| "ZCode 响应不是 JSON".to_string())?;
    if d["code"].as_i64() != Some(0) {
        return Err(format!("服务端返回异常：{}", d.to_string().chars().take(160).collect::<String>()));
    }
    let data = d.get("data").cloned().unwrap_or_else(|| json!({}));
    Ok(shaped_from(&data, &who, &cred.to_string_lossy(), auth_kind(&record)))
}

pub fn fetch(profile: Option<&str>) -> Result<crate::local_quota::Quota, String> {
    let r = root(profile);
    let before = std::fs::read(r.join("v2/credentials.json")).ok();
    let raw = fetch_raw(&r)?;
    let after = std::fs::read(r.join("v2/credentials.json")).ok();
    if before.is_some() && before != after {
        return Err("ZCode 登录在读取期间变化，请重新读取额度".into());
    }
    let entry = entry_from_raw(&raw)?;
    let stdout = serde_json::to_vec(&json!([entry])).map_err(|e| e.to_string())?;
    crate::local_quota::parse_quota_output("zcode", profile, true, &stdout, &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn balance_shaping_keeps_token_buckets_and_active_plan() {
        let data = json!({
            "balances": [{
                "show_name": "GLM-5.3-Flash", "total_units": 1000, "used_units": 250,
                "remaining_units": 750, "unit_type": "token", "expires_at": 1893456000
            }],
            "plans": [{"status": "active", "name": "Start Plan"}],
        });
        let who = json!({"user_id": "zcode:bigmodel:u1", "account": "ZCode 测试号"});
        let raw = shaped_from(&data, &who, "synthetic", "enc:v1(AES-256-GCM)");
        let e = entry_from_raw(&raw).expect("shape zcode entry");
        assert_eq!(e["userId"], "zcode:bigmodel:u1");
        assert_eq!(e["userType"], "Start Plan");
        assert_eq!(e["left"], 750.0);
        assert_eq!(e["total"], 1000.0);
        assert_eq!(e["buckets"][0]["unit"], "token");
        assert_eq!(e["groups"][0]["expires"], "2030-01-01 08:00");
    }
}
