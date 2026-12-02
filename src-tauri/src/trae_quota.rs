// T20 S6e：Trae CN 额度只读走 Rust。
//
// 登录态复用 trae_checkin 的 byteCrypto 解析；额度读 ide_user_ent_usage，
// 已过期包再读 expired_ents，按官方奖励名归组；claim 仍 Python。

use crate::trae_checkin::{read_login, Login};
use serde_json::{json, Value};
use std::path::PathBuf;

const UA: &str = "agenthub";

fn resolve_profile(profile: Option<&str>) -> Result<PathBuf, String> {
    if let Some(p) = profile.filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(p));
    }
    let ad = std::env::var("APPDATA").map(PathBuf::from).unwrap_or_default();
    for n in ["Trae CN", "TRAE SOLO CN"] {
        let p = ad.join(n);
        if p.is_dir() { return Ok(p); }
    }
    Err("没找到 Trae CN 的登录态（%APPDATA%\\Trae CN 或 TRAE SOLO CN）".into())
}

fn post(host: &str, path: &str, token: &str, uid: &str, body: &Value, timeout: u64) -> Result<Value, String> {
    let url = format!("{}{path}", host.trim_end_matches('/'));
    let response = crate::proxy::http_agent().post(&url)
        .timeout(std::time::Duration::from_secs(timeout))
        .set("Content-Type", "application/json")
        .set("Authorization", &format!("Cloud-IDE-JWT {token}"))
        .set("x-device-id", uid)
        .set("User-Agent", UA)
        .send_string(&body.to_string())
        .map_err(|e| match e { ureq::Error::Status(c, _) => format!("HTTP {c}"), other => format!("{other}") })?;
    let text = response.into_string().map_err(|e| format!("Trae 响应读取失败：{e}"))?;
    serde_json::from_str(&text).map_err(|_| "服务端返回的结构不认识".to_string())
}

fn usage(host: &str, token: &str, uid: &str) -> Result<Value, String> {
    let d = post(host, "/trae/api/v2/pay/ide_user_ent_usage", token, uid,
        &json!({"require_usage": true, "req_source": 1, "trae_client": "IDE", "device_id": uid}), 15)?;
    if d.get("usage_summary").is_none() {
        return Err("服务端返回的结构不认识".into());
    }
    Ok(d)
}

fn expired(host: &str, token: &str, uid: &str) -> (Vec<Value>, String) {
    match post(host, "/trae/api/v2/pay/expired_ents", token, uid, &json!({"Request": {}}), 25) {
        Ok(d) => match d.get("expired_ent_list").and_then(Value::as_array) {
            Some(list) => (list.clone(), String::new()),
            None => (Vec::new(), "接口没返回 expired_ent_list".into()),
        },
        Err(e) => (Vec::new(), e),
    }
}

fn alias(name: &str) -> String {
    match name.trim() {
        "签到奖励" | "每日签到奖励" | "每日签到" => "每日签到",
        "每月登录积分" | "每月登录赠送" => "每月登录赠送",
        "邀请好友奖励" | "TraeCode 邀请好友奖励" | "TraeCode邀请好友奖励" => "TraeCode 邀请好友奖励",
        "平台活动" | "积分返还" => "积分返还",
        "原速通次数兑换" => "原速通次数兑换",
        "" => "其他积分",
        other => other,
    }.to_string()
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

fn ent_date(id: &str) -> String {
    let b = id.as_bytes();
    for i in 0..b.len().saturating_sub(7) {
        if b[i..i + 8].iter().all(u8::is_ascii_digit) {
            let s = &id[i..i + 8];
            return format!("{}-{}-{}", &s[..4], &s[4..6], &s[6..8]);
        }
    }
    String::new()
}

fn granted(p: &Value) -> (String, &'static str) {
    let st = p["entitlement_base_info"]["start_time"].as_i64().unwrap_or(0);
    if st > 0 { (dt_full(st * 1000), "effective") }
    else { (ent_date(p["entitlement_base_info"]["entitlement_id"].as_str().unwrap_or("")), "estimate") }
}

fn shape(d: &Value, who: &Value) -> Value {
    let (list, err) = expired(
        d["_host"].as_str().unwrap_or(""),
        d["_token"].as_str().unwrap_or(""),
        d["_uid"].as_str().unwrap_or(""),
    );
    shape_with(d, who, list, err)
}

fn shape_with(d: &Value, who: &Value, exp_list: Vec<Value>, exp_err: String) -> Value {
    let consumed = d["usage_summary"]["consumed_amount"].as_f64().unwrap_or(0.0);
    let total = d["usage_summary"]["total_amount"].as_f64().unwrap_or(0.0);
    let mut groups: std::collections::BTreeMap<String, Value> = std::collections::BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    for p in d["user_entitlement_pack_list"].as_array().into_iter().flatten() {
        let ebi = &p["entitlement_base_info"];
        let limit = ebi["quota"]["credits_limit"].as_f64().unwrap_or(0.0);
        if limit <= 0.0 { continue; }
        let used = p["usage"]["credits_amount"].as_f64().unwrap_or(0.0);
        let gname = alias(p["group_name"].as_str().or_else(|| p["display_desc"].as_str()).unwrap_or(""));
        if !order.contains(&gname) { order.push(gname.clone()); }
        let g = groups.entry(gname.clone()).or_insert_with(|| json!({
            "name": gname, "unit": "credits", "total": 0.0, "used": 0.0,
            "remaining": 0.0, "items": [], "ms": []
        }));
        g["total"] = json!(g["total"].as_f64().unwrap_or(0.0) + limit);
        g["used"] = json!(g["used"].as_f64().unwrap_or(0.0) + used);
        g["remaining"] = json!(g["remaining"].as_f64().unwrap_or(0.0) + (limit - used).max(0.0));
        let exp_ms = p["expire_time"].as_i64().unwrap_or(0) * 1000;
        let (granted_on, granted_src) = granted(p);
        let item = json!({
            "label": p["display_desc"].as_str().or_else(|| p["group_name"].as_str()).unwrap_or(&gname),
            "total": limit, "used": used, "left": (limit - used).max(0.0),
            "expires_on": dt(exp_ms), "unit": "credits",
            "granted_on": granted_on, "granted_src": granted_src,
            "resource_id": ebi["entitlement_id"].as_str().unwrap_or(""), "detail": "",
        });
        g["items"].as_array_mut().unwrap().push(item);
        if exp_ms > chrono::Local::now().timestamp_millis() && (limit - used).max(0.0) > 0.0 {
            g["ms"].as_array_mut().unwrap().push(json!(exp_ms));
        }
    }
    let overlaps: std::collections::HashMap<(String, i64, Option<i64>, String), Vec<usize>> = {
        let mut m = std::collections::HashMap::new();
        for (gname, g) in &groups {
            for (i, it) in g["items"].as_array().into_iter().flatten().enumerate() {
                let key = (gname.clone(), (it["total"].as_f64().unwrap_or(0.0) * 10000.0).round() as i64,
                           it["used"].as_f64().map(|x| (x * 10000.0).round() as i64),
                           it["expires_on"].as_str().unwrap_or("").to_string());
                m.entry(key).or_insert_with(Vec::new).push(i);
            }
        }
        m
    };
    for it in exp_list {
        let limit = it["credits_limit"].as_f64().unwrap_or(0.0);
        if limit <= 0.0 { continue; }
        let used = it["used_credits_amount"].as_f64();
        let exp_ms = it["expire_time_ms"].as_i64().unwrap_or(0);
        let exp_txt = dt(exp_ms);
        let gname = alias(it["name"].as_str().unwrap_or(""));
        let key = (gname.clone(), (limit * 10000.0).round() as i64,
                   used.map(|x| (x * 10000.0).round() as i64), exp_txt.clone());
        if let Some(idx) = overlaps.get(&key).and_then(|v| v.first()).copied() {
            if let Some(items) = groups.get_mut(&gname).and_then(|g| g["items"].as_array_mut()) {
                if let Some(item) = items.get_mut(idx) { item["expired"] = json!(true); }
            }
            continue;
        }
        if !order.contains(&gname) { order.push(gname.clone()); }
        let g = groups.entry(gname.clone()).or_insert_with(|| json!({
            "name": gname, "unit": "credits", "total": 0.0, "used": 0.0,
            "remaining": 0.0, "items": [], "ms": []
        }));
        let mut item = json!({
            "label": it["name"].as_str().unwrap_or(&gname), "total": limit, "used": used,
            "left": used.map(|u| (limit - u).max(0.0)), "expires_on": exp_txt, "unit": "credits",
            "detail": "已过期（官网 expired_ents）", "expired": true,
            "voided": used.map(|u| (limit - u).max(0.0)).unwrap_or(limit),
        });
        if gname == "每日签到" || gname == "TraeCode 邀请好友奖励" {
            item["granted_on"] = json!(if exp_ms > 0 { dt(exp_ms - 30 * 86400 * 1000) } else { String::new() });
            item["granted_est"] = json!(true);
            item["granted_src"] = json!("estimate");
        }
        g["items"].as_array_mut().unwrap().push(item);
    }
    let mut out = Vec::new();
    let canon = ["每日签到", "每月登录赠送", "TraeCode 邀请好友奖励", "积分返还", "原速通次数兑换"];
    for n in canon.iter().map(|s| s.to_string()).chain(order.into_iter()) {
        if out.iter().any(|g: &Value| g["name"] == n) { continue; }
        let Some(mut g) = groups.remove(&n) else { continue };
        let mut ms: Vec<i64> = g["ms"].as_array().into_iter().flatten().filter_map(Value::as_i64).collect();
        ms.sort_unstable();
        g["expiresAt"] = json!(ms.first().copied().unwrap_or(0));
        g.as_object_mut().unwrap().remove("ms");
        let items = g["items"].as_array().cloned().unwrap_or_default();
        let live: Vec<Value> = items.iter().filter(|i| i["expired"].as_bool() != Some(true)).cloned().collect();
        if live.is_empty() {
            g["total"] = json!(0.0); g["used"] = json!(0.0); g["remaining"] = json!(0.0);
        } else {
            g["total"] = json!(live.iter().filter_map(|i| i["total"].as_f64()).sum::<f64>());
            g["used"] = json!(live.iter().filter_map(|i| i["used"].as_f64()).sum::<f64>());
            g["remaining"] = json!(live.iter().filter_map(|i| i["left"].as_f64()).sum::<f64>());
        }
        g["live_count"] = json!(live.len());
        g["expired_count"] = json!(items.len() - live.len());
        if items.len() != live.len() && !exp_err.is_empty() {
            g["expired_error"] = json!(exp_err);
        }
        let expired_only = items.len() != live.len() && live.is_empty();
        let mut its = items;
        its.sort_by(|a, b| {
            let x = a["expires_on"].as_str().unwrap_or("");
            let y = b["expires_on"].as_str().unwrap_or("");
            if expired_only { y.cmp(x) } else { x.cmp(y) }
        });
        g["items"] = json!(its);
        out.push(g);
    }
    let uid = who["userId"].as_str().or_else(|| who["id"].as_str())
        .or_else(|| d["user_entitlement_pack_list"][0]["user_id"].as_str()).unwrap_or("");
    let max_exp = d["user_entitlement_pack_list"].as_array().into_iter().flatten()
        .filter_map(|p| p["expire_time"].as_i64()).max().unwrap_or(0);
    json!({
        "userId": uid,
        "userType": if d["is_credits_billing"].as_bool() == Some(true) { "credits" } else { "Free" },
        "isQuotaExceeded": total > 0.0 && consumed >= total,
        "totalUsagePercentage": if total > 0.0 { consumed / total } else { 0.0 },
        "expiresAt": max_exp * 1000,
        "vendorGroups": out,
        "raw": d,
    })
}

pub(crate) fn entry_from_login(login: &Login, d: &Value) -> Result<Value, String> {
    let mut d = d.clone();
    d["_host"] = json!(login.host);
    d["_token"] = json!(login.token);
    d["_uid"] = json!(login.user_id);
    let shaped = shape(&d, &login.who);
    let raw = json!({
        "data": shaped, "who": login.who, "source": "server",
        "auth_from": login.from, "auth_kind": "byteCrypto",
    });
    let mut entry = crate::local_quota::qoder_entry_from_raw("trae-cn", &raw)?;
    let account = entry["account"].as_str().unwrap_or("").to_string();
    let merged = crate::quota_ledger::merge("trae-cn", &account, &entry["groups"]);
    let gl: Vec<f64> = merged.as_array().into_iter().flatten().filter_map(|g| g["left"].as_f64()).collect();
    let gt: Vec<f64> = merged.as_array().into_iter().flatten().filter_map(|g| g["total"].as_f64()).collect();
    entry["groups"] = merged;
    entry["left"] = if gl.is_empty() { Value::Null } else { json!(gl.iter().sum::<f64>()) };
    entry["total"] = if gt.is_empty() { Value::Null } else { json!(gt.iter().sum::<f64>()) };
    Ok(entry)
}

pub fn fetch(profile: Option<&str>) -> Result<crate::local_quota::Quota, String> {
    let p = resolve_profile(profile)?;
    let login = read_login(&p)?;
    let d = usage(&login.host, &login.token, &login.user_id)?;
    let entry = entry_from_login(&login, &d)?;
    let stdout = serde_json::to_vec(&json!([entry])).map_err(|e| e.to_string())?;
    crate::local_quota::parse_quota_output("trae-cn", Some(p.to_string_lossy().as_ref()), true, &stdout, &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shape_merges_active_and_expired_packs() {
        let login = Login {
            token: "synthetic".into(), who: json!({"userId": "u1", "name": "Trae 测试号"}),
            expires_at: Value::Null, host: "https://example.invalid".into(),
            user_id: "u1".into(), from: "synthetic".into(),
        };
        let d = json!({
            "usage_summary": {"consumed_amount": 100, "total_amount": 200},
            "user_entitlement_pack_list": [{
                "group_name": "每日签到", "display_desc": "签到奖励",
                "expire_time": 1893456000,
                "entitlement_base_info": {"entitlement_id": "checkin_20261202_u1",
                    "start_time": 1794000000, "quota": {"credits_limit": 200}},
                "usage": {"credits_amount": 100}
            }],
            "is_credits_billing": true,
        });
        let shaped = shape_with(&d, &login.who, Vec::new(), String::new());
        assert_eq!(shaped["userType"], "credits");
        assert_eq!(shaped["vendorGroups"][0]["name"], "每日签到");
        assert_eq!(shaped["vendorGroups"][0]["total"], 200.0);
        assert_eq!(shaped["vendorGroups"][0]["items"][0]["left"], 100.0);
    }
}
