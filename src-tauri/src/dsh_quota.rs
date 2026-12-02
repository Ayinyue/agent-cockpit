// T20 S7d：DeepSeek Harness 账户余额（人民币）只读走 Rust。
//
// 凭据是 ~/.dsh/.credentials.yaml 的明文 grant；余额来自平台两三个只读接口。
// 人民币不是 credits，单位必须照实写“元”。

use serde_json::{json, Value};
use std::path::PathBuf;

const DEFAULT_ORIGIN: &str = "https://platform.deepseek.com";

fn home() -> PathBuf {
    std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME"))
        .map(PathBuf::from).unwrap_or_default()
}

fn dirs(profile: Option<&str>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(p) = profile.filter(|p| !p.trim().is_empty()) { out.push(PathBuf::from(p)); }
    else { out.push(home().join(".dsh")); }
    if let Ok(env) = std::env::var("DSH_HOME") {
        let p = PathBuf::from(env);
        if p.is_dir() && !out.contains(&p) { out.push(p); }
    }
    out.into_iter().filter(|p| p.is_dir()).collect()
}

fn grants(text: &str) -> std::collections::HashMap<String, std::collections::HashMap<String, String>> {
    let mut out = std::collections::HashMap::new();
    let mut cur: Option<String> = None;
    let mut in_payload = false;
    for line in text.lines() {
        let s = line.trim();
        if s.is_empty() || s.starts_with('#') { continue; }
        let Some((key, val)) = s.split_once(':') else { continue };
        let key = key.trim().trim_matches('\'').trim_matches('"').to_string();
        let val = val.trim().trim_matches('\'').trim_matches('"').to_string();
        let indent = line.len() - line.trim_start().len();
        if indent == 0 { cur = None; in_payload = false; continue; }
        if indent == 2 { cur = Some(key.clone()); in_payload = false; out.entry(key).or_insert_with(std::collections::HashMap::new); continue; }
        let Some(name) = cur.as_ref() else { continue };
        if key == "payload" && val.is_empty() { in_payload = true; continue; }
        if in_payload && !val.is_empty() { out.entry(name.clone()).or_default().insert(key, val); }
    }
    out
}

fn login(profile: Option<&str>) -> Result<Value, String> {
    let mut tried = Vec::new();
    for d in dirs(profile) {
        let f = d.join(".credentials.yaml");
        if !f.is_file() { tried.push(format!("{} 不存在", f.display())); continue; }
        let text = std::fs::read_to_string(&f).map_err(|e| format!("{} 读不了：{e}", f.display()))?;
        let g = grants(&text);
        let ap = g.get("deepseek-account-platform/default");
        let token = ap.and_then(|m| m.get("token")).cloned().unwrap_or_default();
        if token.is_empty() { tried.push(format!("{} 里没有 deepseek-account-platform 的 token（没登录过 DSH 账号）", f.display())); continue; }
        let origin = ap.and_then(|m| m.get("issuer")).filter(|s| !s.is_empty())
            .cloned().unwrap_or_else(|| DEFAULT_ORIGIN.into()).trim_end_matches('/').to_string();
        let device = g.get("deepseek-account-platform/device").and_then(|m| m.get("id")).cloned().unwrap_or_default();
        return Ok(json!({"token": token, "origin": origin, "device_id": device, "from": f.to_string_lossy()}));
    }
    Err(format!("没找到 DSH 登录数据（~/.dsh/.credentials.yaml 里没有 token）：{}", tried.join("；")))
}

fn get(origin: &str, path: &str, token: &str) -> Result<Value, String> {
    let response = crate::proxy::http_agent().get(&format!("{origin}{path}"))
        .timeout(std::time::Duration::from_secs(15))
        .set("Accept", "application/json")
        .set("x-dsh-auth-token", token)
        .set("User-Agent", "agenthub")
        .call().map_err(|e| match e {
            ureq::Error::Status(401, _) => "HTTP 401——本地 token 已被平台拒绝，需要在 DSH 里重新登录一次".to_string(),
            other => format!("DSH 请求失败：{other}"),
        })?;
    let text = response.into_string().map_err(|e| format!("DSH 响应读取失败：{e}"))?;
    let d: Value = serde_json::from_str(&text).map_err(|_| "DSH 响应不是 JSON".to_string())?;
    if d["code"].as_i64() != Some(0) {
        return Err(format!("服务端返回异常：{}", d.to_string().chars().take(160).collect::<String>()));
    }
    let inner = d.get("data").cloned().unwrap_or_else(|| json!({}));
    if !matches!(inner["biz_code"].as_i64(), Some(0) | None) {
        return Err(format!("业务码 {}：{}", inner["biz_code"], inner["biz_msg"]));
    }
    Ok(inner.get("biz_data").cloned().unwrap_or(Value::Null))
}

fn f(v: &Value) -> f64 {
    v.as_f64().or_else(|| v.as_i64().map(|x| x as f64))
        .or_else(|| v.as_str().and_then(|s| s.parse().ok())).unwrap_or(0.0)
}

fn iso_ms(v: &Value) -> i64 {
    let Some(s) = v.as_str().filter(|s| !s.is_empty()) else { return 0 };
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s.trim_end_matches('Z'), "%Y-%m-%dT%H:%M:%S") {
        use chrono::TimeZone;
        return chrono::Local.from_local_datetime(&dt).single().map(|x| x.timestamp_millis()).unwrap_or(0);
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

fn entry_from_raw(raw: &Value) -> Result<Value, String> {
    let mut e = crate::local_quota::qoder_entry_from_raw("dsh", raw)?;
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

pub(crate) fn shape_from(summary: &Value, prof: &Value, bon: &Value, login: &Value) -> Value {
    let cur = if prof["currency"].as_str().unwrap_or("CNY") == "CNY" { "元".to_string() }
        else { prof["currency"].as_str().unwrap_or("元").to_string() };
    let normal: f64 = summary["normal_wallets"].as_array().into_iter().flatten().map(|w| f(&w["balance"])).sum();
    let bonus: f64 = summary["bonus_wallets"].as_array().into_iter().flatten().map(|w| f(&w["balance"])).sum();
    let spent: f64 = summary["total_costs"].as_array().into_iter().flatten().map(|c| f(&c["amount"])).sum();
    let mut groups = vec![json!({"name": "充值余额", "unit": cur, "total": normal + spent,
        "used": spent, "remaining": normal, "expiresAt": 0,
        "scope": "DeepSeek 平台按量计费余额，不到期", "items": []})];
    if bonus > 0.0 {
        let items: Vec<Value> = bon.as_array().into_iter().flatten().filter(|b| f(&b["amount"]) > 0.0)
            .map(|b| json!({"label": b["campaign"].as_str().unwrap_or("赠送额度"), "total": f(&b["amount"]),
                "used": 0, "left": f(&b["amount"]), "unit": cur,
                "expires_on": dt(iso_ms(&b["expires_at"])), "detail": ""})).collect();
        let exp = bon.as_array().into_iter().flatten().map(|b| iso_ms(&b["expires_at"]))
            .filter(|x| *x > 0).min().unwrap_or(0);
        groups.push(json!({"name": "赠送余额", "unit": cur, "total": bonus, "used": 0, "remaining": bonus,
            "expiresAt": exp, "scope": "运营赠送，逐笔各自有到期日", "items": items}));
    }
    let ident = prof.get("id_profile").cloned().unwrap_or_else(|| json!({}));
    let uid = prof["id"].as_str().map(str::to_string)
        .or_else(|| login["device_id"].as_str().map(str::to_string)).unwrap_or_default();
    let shaped = json!({
        "userId": uid, "userType": format!("DeepSeek {}", if ident["provider"].as_str() == Some("WECHAT") { "微信" } else { "账号" }),
        "expiresAt": 0, "isQuotaExceeded": normal + bonus <= 0.0,
        "totalUsagePercentage": if normal + bonus + spent > 0.0 { spent / (normal + bonus + spent) } else { 0.0 },
        "vendorGroups": groups, "raw": {"summary": summary, "profile": prof},
    });
    let who = json!({"userId": uid, "name": ident["name"].as_str().unwrap_or(""),
        "email": prof["email"].as_str().unwrap_or(""), "mobile": prof["mobile_number"].as_str().unwrap_or("")});
    json!({"data": shaped, "who": who, "source": "server",
        "auth_from": login["from"], "auth_kind": ".credentials.yaml(明文 grant)"})
}

pub(crate) fn raw_quota(profile: Option<&str>) -> Result<Value, String> {
    let login = login(profile)?;
    let origin = login["origin"].as_str().unwrap_or(DEFAULT_ORIGIN);
    let token = login["token"].as_str().unwrap_or("");
    let summary = get(origin, "/api/v0/users/get_user_summary", token)?;
    let prof = get(origin, "/auth-api/v0/users/current", token).unwrap_or_else(|_| json!({}));
    let bon = get(origin, "/api/v0/users/get_unnotified_bonuses", token).unwrap_or_else(|_| json!([]));
    Ok(shape_from(&summary, &prof, &bon, &login))
}

pub fn fetch(profile: Option<&str>) -> Result<crate::local_quota::Quota, String> {
    let raw = raw_quota(profile)?;
    let mut e = entry_from_raw(&raw)?;
    let account = e["account"].as_str().unwrap_or("").to_string();
    let merged = crate::quota_ledger::merge("dsh", &account, &e["groups"]);
    e["groups"] = merged;
    let gl: Vec<f64> = e["groups"].as_array().into_iter().flatten().filter_map(|g| g["left"].as_f64()).collect();
    let gt: Vec<f64> = e["groups"].as_array().into_iter().flatten().filter_map(|g| g["total"].as_f64()).collect();
    e["left"] = if gl.is_empty() { Value::Null } else { json!(gl.iter().sum::<f64>()) };
    e["total"] = if gt.is_empty() { Value::Null } else { json!(gt.iter().sum::<f64>()) };
    let stdout = serde_json::to_vec(&json!([e])).map_err(|e| e.to_string())?;
    crate::local_quota::parse_quota_output("dsh", profile, true, &stdout, &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shape_matches_python_fixture() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..").join("tests").join("fixtures").join("dsh-quota-parity.json");
        let f: Value = serde_json::from_str(&std::fs::read_to_string(&path).expect("read fixture"))
            .expect("fixture json");
        let got = shape_from(&f["summary"], &f["profile"], &f["bonus"], &f["login"]);
        assert_eq!(got, f["expected"], "DSH 整形必须与 Python 逐字段一致");
    }

    #[test]
    fn yaml_grants_reads_payload_fields() {
        let g = grants("version: 1\nrecords:\n  deepseek-account-platform/default:\n    payload:\n      token: synthetic-token\n      issuer: https://example.invalid\n  deepseek-account-platform/device:\n    payload:\n      id: dev-1\n");
        assert_eq!(g["deepseek-account-platform/default"]["token"], "synthetic-token");
        assert_eq!(g["deepseek-account-platform/device"]["id"], "dev-1");
    }
}
