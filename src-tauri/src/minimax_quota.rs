// T20 S7b：MiniMax Code 积分 + 七日签到走 Rust。
//
// OAuth 凭据在 ~/.minimax/auth/<env>/<region>/mcode-public/auth.json；
// access token 过期时用 refresh_token 换一次并同步写回 auth/state。积分来自
// minimax-cloud/api/v1/credit/details，签到走 signin/status|claim。

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const TOKEN_URL: &str = "https://account.minimax.cn/oauth2/token";
const CREDIT_URL: &str = "https://agent.minimax.cn/minimax-cloud/api/v1/credit/details";
const SIGNIN: &str = "https://agent.minimax.cn/minimax-cloud/api/v1/signin";
const ORIGIN: &str = "https://agent.minimax.cn";
const CLIENT_ID: &str = "mcode-public";
const UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 \
(KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

fn home() -> PathBuf {
    std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME"))
        .map(PathBuf::from).unwrap_or_default()
}

fn appdata() -> PathBuf {
    std::env::var("APPDATA").map(PathBuf::from).unwrap_or_else(|_| home().join("AppData/Roaming"))
}

fn walk_auth(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() { walk_auth(&p, out); }
        else if p.file_name().and_then(|s| s.to_str()) == Some("auth.json")
            && p.parent().and_then(|x| x.file_name()).and_then(|s| s.to_str()) == Some("mcode-public") {
            out.push(p);
        }
    }
}

fn auth_files(profile: Option<&str>) -> Vec<(PathBuf, PathBuf)> {
    let mut files = Vec::new();
    if let Some(p) = profile.filter(|p| !p.trim().is_empty()) {
        let p = PathBuf::from(p);
        let direct = p.join("auth.json");
        if direct.is_file() { files.push(direct); }
        else { walk_auth(&p, &mut files); }
    } else {
        let root = std::env::var("MINIMAX_HOME").map(PathBuf::from)
            .unwrap_or_else(|_| home().join(".minimax")).join("auth");
        walk_auth(&root, &mut files);
    }
    files.into_iter().map(|a| { let s = a.parent().unwrap().join("auth-state.json"); (a, s) }).collect()
}

fn form(v: &[(&str, &str)]) -> String {
    v.iter().map(|(k, val)| format!("{}={}", k, val.replace(' ', "%20")))
        .collect::<Vec<_>>().join("&")
}

fn refresh(auth: &Path, state: &Path, key: &str, rec: &mut Value) -> Result<(), String> {
    let rt = rec["refreshToken"].as_str().unwrap_or("");
    let body = form(&[("grant_type", "refresh_token"), ("refresh_token", rt),
                       ("client_id", CLIENT_ID), ("scope", "agent.default"),
                       ("audience", "agent-backend")]);
    let response = crate::proxy::http_agent().post(TOKEN_URL)
        .timeout(std::time::Duration::from_secs(20))
        .set("Content-Type", "application/x-www-form-urlencoded")
        .set("Accept", "application/json")
        .send_string(&body)
        .map_err(|e| format!("刷新令牌失败：{e}"))?;
    let text = response.into_string().map_err(|e| format!("刷新响应读取失败：{e}"))?;
    let d: Value = serde_json::from_str(&text).map_err(|_| "刷新返回不是 JSON".to_string())?;
    let at = d["access_token"].as_str().ok_or_else(|| format!("刷新返回异常：{}", d.to_string().chars().take(160).collect::<String>()))?;
    let now = chrono::Local::now().timestamp_millis();
    rec["accessToken"] = json!(at);
    if let Some(r) = d["refresh_token"].as_str() { rec["refreshToken"] = json!(r); }
    rec["tokenType"] = d["token_type"].clone();
    rec["expiresAtMs"] = json!(now + d["expires_in"].as_i64().unwrap_or(3600) * 1000);
    if let Some(s) = d["scope"].as_str() { rec["scopes"] = json!(s.split_whitespace().collect::<Vec<_>>()); }
    let mut root: Value = serde_json::from_str(&std::fs::read_to_string(auth).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    root["records"][key] = rec.clone();
    let tmp = auth.with_file_name("auth.json.agenthub-tmp");
    std::fs::write(&tmp, format!("{}\n", serde_json::to_string_pretty(&root).unwrap_or_default()))
        .map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, auth).map_err(|e| e.to_string())?;
    if state.is_file() {
        if let Ok(mut st) = serde_json::from_str::<Value>(&std::fs::read_to_string(state).unwrap_or_default()) {
            st["status"] = json!("authenticated");
            // generation 必须与 auth.json 记录同步；只写 auth 会让下一次读取
            // 误判“凭据与登录状态版本不一致”。
            st["generation"] = rec["generation"].clone();
            st["expiresAtMs"] = rec["expiresAtMs"].clone();
            st["scopes"] = rec["scopes"].clone();
            let tmp = state.with_file_name("auth-state.json.agenthub-tmp");
            let _ = std::fs::write(&tmp, format!("{}\n", serde_json::to_string_pretty(&st).unwrap_or_default()));
            let _ = std::fs::rename(&tmp, state);
        }
    }
    Ok(())
}

pub(crate) fn refresh_now() -> Result<(), String> {
    access(None, true).map(|_| ())
}

fn access(profile: Option<&str>, live: bool) -> Result<(String, String, bool), String> {
    let files = auth_files(profile);
    let (auth, state) = files.first().ok_or_else(|| "没找到 MiniMax Code 的登录凭据（~/.minimax/auth/**/mcode-public/auth.json）".to_string())?;
    let root: Value = serde_json::from_str(&std::fs::read_to_string(auth).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    let key = root["records"].as_object().and_then(|o| o.keys().next()).cloned()
        .ok_or_else(|| "MiniMax 登录档案没有凭据记录，请重新登录".to_string())?;
    let mut rec = root["records"][&key].clone();
    if state.is_file() {
        if let Ok(st) = serde_json::from_str::<Value>(&std::fs::read_to_string(state).unwrap_or_default()) {
            let sg = st["generation"].as_i64();
            let rg = rec["generation"].as_i64();
            if sg.is_some() && rg.is_some() && sg != rg {
                // 旧版 Rust 续期只改了 auth.json 的 generation，留下 state 少 1；
                // 仅在这种可证明是同一份令牌的状态下自愈，其他不一致仍要求重登。
                let same_token = st["expiresAtMs"] == rec["expiresAtMs"]
                    && st["scopes"] == rec["scopes"]
                    && sg.unwrap_or(0) + 1 == rg.unwrap_or(-1);
                if !same_token {
                    return Err("MiniMax 凭据与登录状态版本不一致，请重新登录".into());
                }
                let mut healed = st.clone();
                healed["generation"] = rec["generation"].clone();
                healed["status"] = json!("authenticated");
                let tmp = state.with_file_name("auth-state.json.agentcockpit-heal-tmp");
                std::fs::write(&tmp, format!("{}\n", serde_json::to_string_pretty(&healed).unwrap_or_default()))
                    .map_err(|e| format!("修复 MiniMax 登录状态失败：{e}"))?;
                std::fs::rename(&tmp, state).map_err(|e| format!("修复 MiniMax 登录状态失败：{e}"))?;
            }
        }
    }
    let mut refreshed = false;
    if rec["expiresAtMs"].as_i64().unwrap_or(0) - chrono::Local::now().timestamp_millis() < 60_000 {
        if !live { return Err("登录令牌已过期，且 --local 模式下不刷新".into()); }
        rec["generation"] = json!(rec["generation"].as_i64().unwrap_or(0) + 1);
        refresh(auth, state, &key, &mut rec)?;
        refreshed = true;
    }
    let token = rec["accessToken"].as_str().unwrap_or("").to_string();
    if token.is_empty() { return Err("MiniMax 凭据里没有 access token".into()); }
    Ok((token, auth.to_string_lossy().into_owned(), refreshed))
}

fn uid() -> String {
    let p = appdata().join("MiniMax").join("minimax-agent-cn-config.json");
    std::fs::read_to_string(p).ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v["sharedUser"]["realUserID"].as_str().map(str::to_string))
        .unwrap_or_default()
}

/// MiniMax 的金额字段是 JSON 字符串（"400.00"），不是 number；
/// 直接用 as_f64() 会把所有有效积分误读成 0。
fn num(v: &Value) -> f64 {
    v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())).unwrap_or(0.0)
}

fn get_details(token: &str, page: i64) -> Result<Value, String> {
    let url = format!("{CREDIT_URL}?page_number={page}&page_size=20&include_expired=true&user_id={}&client=desktop", uid());
    let response = crate::proxy::http_agent().get(&url)
        .timeout(std::time::Duration::from_secs(12))
        .set("Accept", "application/json, text/plain, */*")
        .set("Content-Type", "application/json")
        .set("Authorization", &format!("Bearer {token}"))
        .set("Origin", ORIGIN).set("Referer", &format!("{ORIGIN}/"))
        .set("User-Agent", UA)
        .call().map_err(|e| match e { ureq::Error::Status(401, _) | ureq::Error::Status(403, _) =>
            "HTTP 401/403：access token 已失效，请在 MiniMax Code 里重新登录".to_string(), other => format!("{other}") })?;
    let text = response.into_string().map_err(|e| e.to_string())?;
    let d: Value = serde_json::from_str(&text).map_err(|_| "MiniMax 响应不是 JSON".to_string())?;
    if d["base_resp"]["status_code"].as_i64().unwrap_or(0) != 0 {
        return Err(format!("服务端返回异常：{}", d.to_string().chars().take(160).collect::<String>()));
    }
    Ok(d)
}

fn shape_details(packs: &[Value], refreshed: bool) -> Value {
    let mut groups: std::collections::BTreeMap<String, Value> = std::collections::BTreeMap::new();
    let mut order = Vec::new();
    let now = chrono::Local::now().timestamp_millis();
    for p in packs {
        let name = p["name"].as_str().unwrap_or("积分").to_string();
        if !order.contains(&name) { order.push(name.clone()); }
        let g = groups.entry(name.clone()).or_insert_with(|| json!({
            "name": name, "unit": "credits", "total": 0.0, "used": 0.0,
            "remaining": 0.0, "items": [], "ms": []
        }));
        let total = num(&p["total"]);
        let used = num(&p["used"]);
        let rem = num(&p["remaining"]);
        g["total"] = json!(g["total"].as_f64().unwrap_or(0.0) + total);
        g["used"] = json!(g["used"].as_f64().unwrap_or(0.0) + used);
        g["remaining"] = json!(g["remaining"].as_f64().unwrap_or(0.0) + rem);
        let exp = p["expiresAt"].as_i64().unwrap_or(0);
        g["items"].as_array_mut().unwrap().push(json!({
            "label": name, "total": total, "used": used, "left": rem,
            "unit": "credits", "expires_on": dt(exp), "granted_on": dt_full(p["grantedAtMs"].as_i64().unwrap_or(0)),
            "detail": "",
        }));
        if exp > now && rem > 0.0 { g["ms"].as_array_mut().unwrap().push(json!(exp)); }
    }
    let mut out = Vec::new();
    for name in order {
        let mut g = groups.remove(&name).unwrap();
        let ms: Vec<i64> = g["ms"].as_array().into_iter().flatten().filter_map(Value::as_i64).collect();
        g["expiresAt"] = json!(ms.iter().min().copied().unwrap_or(0));
        g.as_object_mut().unwrap().remove("ms");
        out.push(g);
    }
    let remain: f64 = out.iter().map(|g| g["remaining"].as_f64().unwrap_or(0.0)).sum();
    let total: f64 = out.iter().map(|g| g["total"].as_f64().unwrap_or(0.0)).sum();
    let used: f64 = out.iter().map(|g| g["used"].as_f64().unwrap_or(0.0)).sum();
    let exps: Vec<i64> = out.iter().filter_map(|g| g["expiresAt"].as_i64()).filter(|x| *x > 0).collect();
    json!({
        "userId": uid(), "userType": if packs.is_empty() { "免费" } else { "MiniMax 积分" },
        "expiresAt": exps.iter().min().copied().unwrap_or(0),
        "isQuotaExceeded": !packs.is_empty() && remain <= 0.0,
        "totalUsagePercentage": if total > 0.0 { used / total } else { 0.0 },
        "vendorGroups": out, "raw": {"total_count": packs.len()},
        "note": if refreshed { "已自动刷新登录令牌并写回" } else { "" },
    })
}

fn dt(ms: i64) -> String {
    if ms <= 0 { return "未给出".into(); }
    use chrono::TimeZone;
    chrono::Local.timestamp_millis_opt(ms).single().map(|t| t.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "未给出".into())
}

fn dt_full(ms: i64) -> String {
    if ms <= 0 { return String::new(); }
    use chrono::TimeZone;
    chrono::Local.timestamp_millis_opt(ms).single().map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_default()
}

pub(crate) fn entry_from_raw(raw: &Value) -> Result<Value, String> {
    let mut e = crate::local_quota::qoder_entry_from_raw("minimax", raw)?;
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

pub fn fetch(profile: Option<&str>) -> Result<crate::local_quota::Quota, String> {
    let (token, auth_from, refreshed) = access(profile, true)?;
    let mut packs = Vec::new();
    let mut seen = 0i64;
    for page in 1..=30 {
        let d = get_details(&token, page)?;
        let det = d["details"].as_array().cloned().unwrap_or_default();
        let total_count = d["total_count"].as_i64().unwrap_or(0);
        for t in &det {
            let kind = t["credit_type"].as_f64().unwrap_or(0.0) as i64;
            packs.push(json!({
                "name": if kind == 1 { "购买" } else if kind == 2 { "签到" } else { "积分" },
                "total": num(&t["granted_amount"]), "used": num(&t["consumed_amount"]),
                "remaining": num(&t["remaining_amount"]).max(0.0),
                "expiresAt": num(&t["expire_at_ms"]) as i64,
                "grantedAtMs": num(&t["granted_at_ms"]) as i64,
            }));
        }
        seen += det.len() as i64;
        if det.is_empty() || seen >= total_count { break; }
    }
    let shaped = shape_details(&packs, refreshed);
    let mut raw = json!({"data": shaped, "who": {"name": "MiniMax Code", "accountId": uid()},
                         "source": "server", "auth_from": auth_from, "auth_kind": "mcode-oauth"});
    if !shaped["note"].as_str().unwrap_or("").is_empty() { raw["note"] = shaped["note"].clone(); }
    let mut e = entry_from_raw(&raw)?;
    let account = e["account"].as_str().unwrap_or("").to_string();
    let merged = crate::quota_ledger::merge("minimax", &account, &e["groups"]);
    e["groups"] = merged;
    let gl: Vec<f64> = e["groups"].as_array().into_iter().flatten().filter_map(|g| g["left"].as_f64()).collect();
    let gt: Vec<f64> = e["groups"].as_array().into_iter().flatten().filter_map(|g| g["total"].as_f64()).collect();
    e["left"] = if gl.is_empty() { Value::Null } else { json!(gl.iter().sum::<f64>()) };
    e["total"] = if gt.is_empty() { Value::Null } else { json!(gt.iter().sum::<f64>()) };
    let stdout = serde_json::to_vec(&json!([e])).map_err(|e| e.to_string())?;
    crate::local_quota::parse_quota_output("minimax", profile, true, &stdout, &[])
}

fn headers(token: &str) -> Vec<(String, String)> {
    vec![("Accept".into(), "application/json".into()), ("Content-Type".into(), "application/json".into()),
         ("Authorization".into(), format!("Bearer {token}")), ("Origin".into(), ORIGIN.into()),
         ("Referer".into(), format!("{ORIGIN}/")), ("User-Agent".into(), UA.into())]
}

fn signin_req(token: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
    let url = format!("{SIGNIN}/{path}?timezone_id=Asia/Shanghai");
    let mut r = crate::proxy::http_agent().request(if body.is_some() { "POST" } else { "GET" }, &url)
        .timeout(std::time::Duration::from_secs(15));
    for (k, v) in headers(token) { r = r.set(&k, &v); }
    let resp = match body { Some(b) => r.send_string(&b.to_string()), None => r.call() }
        .map_err(|e| format!("MiniMax 签到请求失败：{e}"))?;
    let text = resp.into_string().map_err(|e| e.to_string())?;
    serde_json::from_str(&text).map_err(|_| "MiniMax 签到响应不是 JSON".to_string())
}

pub fn status(profile: Option<&str>) -> Result<Value, String> {
    let (token, _, _) = access(profile, true)?;
    let d = signin_req(&token, "status", None)?;
    let code = d["base_resp"]["status_code"].as_i64().unwrap_or(0);
    if code != 0 { return Err(format!("MiniMax 签到状态查询失败：{}", d["base_resp"]["status_msg"])); }
    let b = d.get("data").filter(|v| v.is_object()).unwrap_or(&d);
    let days = b["days"].as_array().cloned().unwrap_or_default();
    let today = days.iter().find(|x| x["is_today"].as_bool() == Some(true) || x["isToday"].as_bool() == Some(true));
    let status_of = |x: &Value| x["status"].as_str().map(str::to_string).unwrap_or_else(|| x["status"].to_string());
    let signed = today.map(|x| status_of(x) == "3").unwrap_or(false);
    let claimable = days.iter().any(|x| status_of(x) == "2");
    let streak = days.iter().filter(|x| status_of(x) == "3").count();
    let mut row = json!({
        "supported": true, "auto": true, "account": "", "activity_on": !days.is_empty(),
        "signed_today": if today.is_some() { Some(signed) } else { None },
        "claimable": claimable, "streak": streak,
        "reward": today.and_then(|x| x.get("points")).cloned().unwrap_or(Value::Null),
        "cycle": days.iter().map(|x| json!({"day": x.get("day_no").or_else(|| x.get("dayNo")),
            "points": x.get("points"), "status": x.get("status")})).collect::<Vec<_>>(),
        "unit": "积分", "source": format!("{SIGNIN}/status"),
    });
    row["product"] = json!("minimax"); row["name"] = json!("MiniMax Code");
    Ok(row)
}

pub fn claim_at(profile: Option<&str>) -> Result<Value, String> {
    let (token, _, _) = access(profile, true)?;
    let d = signin_req(&token, "claim", Some(&json!({})))?;
    let code = d["base_resp"]["status_code"].as_i64();
    let msg = d["base_resp"]["status_msg"].as_str().unwrap_or("");
    let b = d.get("data").filter(|v| v.is_object()).unwrap_or(&d);
    let res = b["claim_result"].as_str().or_else(|| b["claimResult"].as_str()).unwrap_or("");
    let already = msg.to_ascii_lowercase().contains("already") || msg.contains("已领") || msg.contains("已签")
        || res == "2" || res == "AlreadyClaimed";
    let ok = code == Some(0) && res != "2" && res != "AlreadyClaimed";
    Ok(json!({"claimed": ok, "already": already,
        "message": b["message"].as_str().or_else(|| if msg.is_empty() { None } else { Some(msg) }).unwrap_or(if ok { "已领取" } else { "没领成" }),
        "code": code, "day": b.get("day_no").or_else(|| b.get("dayNo")),
        "credit": b.get("points")}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_match_python_fixture() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..").join("tests").join("fixtures").join("minimax-quota-parity.json");
        let f: Value = serde_json::from_str(&std::fs::read_to_string(&path).expect("read fixture"))
            .expect("fixture json");
        let packs = f["packs"].as_array().cloned().unwrap_or_default();
        let got = shape_details(&packs, false);
        assert_eq!(got["vendorGroups"], f["expected_groups"], "MiniMax groups 必须与 Python 一致");
    }

    #[test]
    #[ignore = "real MiniMax account; run explicitly on the local host"]
    fn real_minimax_quota_probe() {
        match fetch(None) {
            Ok(q) => println!(
                "MINIMAX_REAL ok=true left={:?} total={:?} used={} groups={} account={}",
                q.left, q.total, q.used, q.groups.len(), q.account
            ),
            Err(e) => println!("MINIMAX_REAL ok=false error={e}"),
        }
    }

    #[test]
    fn string_amounts_from_vendor_are_numeric() {
        let packs = vec![json!({
            "name": "签到", "total": "400.00", "used": "0.00", "remaining": "400.00",
            "expiresAt": 1893456000000_i64, "grantedAtMs": 1794000000000_i64
        })];
        let s = shape_details(&packs, false);
        assert_eq!(s["vendorGroups"][0]["total"], 400.0);
        assert_eq!(s["vendorGroups"][0]["remaining"], 400.0);
    }

    #[test]
    fn groups_split_by_credit_type_and_keep_expiry() {
        let packs = vec![
            json!({"name":"签到","total":400.0,"used":100.0,"remaining":300.0,"expiresAt":1893456000000_i64,"grantedAtMs":1794000000000_i64}),
            json!({"name":"购买","total":1000.0,"used":0.0,"remaining":1000.0,"expiresAt":0_i64,"grantedAtMs":1794000000000_i64}),
        ];
        let s = shape_details(&packs, false);
        assert_eq!(s["vendorGroups"].as_array().unwrap().len(), 2);
        assert_eq!(s["vendorGroups"][0]["name"], "签到");
        assert_eq!(s["vendorGroups"][0]["remaining"], 300.0);
    }
}
