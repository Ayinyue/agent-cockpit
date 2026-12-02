// T20 S5a：CatPaw（妙手）额度只读走 Rust。
//
// 登录态是 ~/.meituan-catpaw/auth.json 里的明文 accessToken（过期时官方把文件写成 null）。
// 余额只有服务端 catx.nocode.cn/api/gateway/credit/balance；逐包剩余厂商不给，
// 这里只把套餐规格与当前聚合余额分开报，数字不互相冒充。

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const API: &str = "https://catx.nocode.cn";
const AGENT: &str = "https://catpaw-agent.meituan.com";
const AUTH_KIND: &str = "明文 accessToken（auth.json）";

fn home() -> PathBuf {
    std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

fn expand(p: &str) -> PathBuf {
    if p == "~" {
        return home();
    }
    if let Some(rest) = p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")) {
        return home().join(rest);
    }
    PathBuf::from(p)
}

fn dirs(profile: Option<&str>) -> Vec<PathBuf> {
    if let Some(p) = profile.filter(|p| !p.trim().is_empty()) {
        let p = expand(p);
        let mut out = Vec::new();
        if p.join("auth.json").exists() {
            out.push(p.clone());
        }
        let nested = p.join(".meituan-catpaw");
        if nested.join("auth.json").exists() {
            out.push(nested);
        }
        if out.is_empty() {
            out.push(p);
        }
        return out;
    }
    let d = home().join(".meituan-catpaw");
    if d.exists() { vec![d] } else { Vec::new() }
}

fn read_login(d: &Path) -> Result<Value, String> {
    let p = d.join("auth.json");
    let text = std::fs::read_to_string(&p).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            format!("没找到 {}", p.display())
        } else {
            format!("{} 读不出来：{}", p.display(), e.kind())
        }
    })?;
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("{} 读不出来：{e}", p.display()))?;
    if !v.is_object() {
        return Err("登录态已失效（auth.json 是空的）：打开妙手重新登录".into());
    }
    let tok = v["auth"]["accessToken"].as_str().unwrap_or("").trim().to_string();
    if tok.is_empty() {
        return Err("auth.json 里没有 accessToken（这台机器上没登录过）".into());
    }
    let uid = v["account"]["uid"]
        .as_str()
        .map(str::to_string)
        .or_else(|| v["account"]["uid"].as_i64().map(|x| x.to_string()))
        .unwrap_or_default();
    let name = v["account"]["name"].as_str()
        .or_else(|| v["account"]["loginName"].as_str())
        .unwrap_or("").to_string();
    Ok(json!({"token": tok, "userId": uid, "name": name, "from": p.to_string_lossy()}))
}

fn login(profile: Option<&str>) -> Result<Value, String> {
    let mut last = "没找到任何档案目录".to_string();
    for d in dirs(profile) {
        match read_login(&d) {
            Ok(v) => return Ok(v),
            Err(e) => last = e,
        }
    }
    Err(format!("没找到妙手的登录数据（{last}）——这台机器上可能还没登录过"))
}

fn req(url: &str, token: &str, body: Option<&Value>, agent: bool) -> Result<Value, String> {
    let mut r = crate::proxy::http_agent()
        .request(if body.is_some() { "POST" } else { "GET" }, url)
        .timeout(std::time::Duration::from_secs(15))
        .set("Accept", "application/json")
        .set("User-Agent", "agenthub");
    r = if agent {
        r.set("X-Passport-Token", token)
            .set("Content-Type", "application/json")
            .set("client-id", "catdesk")
    } else {
        r.set("X-Auth-Token", token)
    };
    let response = match body {
        Some(b) => r.send_string(&b.to_string()),
        None => r.call(),
    }.map_err(|e| match e {
        ureq::Error::Status(401, _) | ureq::Error::Status(403, _) =>
            "HTTP 401/403——登录态被拒，需要在妙手里重新登录一次".to_string(),
        other => format!("妙手请求失败：{other}"),
    })?;
    let text = response.into_string().map_err(|e| format!("妙手响应读取失败：{e}"))?;
    let d: Value = serde_json::from_str(&text).map_err(|e| format!("妙手响应不是 JSON：{e}"))?;
    if d["code"].as_i64() != Some(0) {
        let clip: String = d.to_string().chars().take(160).collect();
        return Err(format!("服务端返回异常：{clip}"));
    }
    Ok(d.get("data").cloned().unwrap_or(Value::Null))
}

fn fnum(v: &Value) -> f64 {
    v.as_f64()
        .or_else(|| v.as_i64().map(|x| x as f64))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
        .unwrap_or(0.0)
}

fn dt_text(ms: i64) -> String {
    if ms <= 0 {
        return String::new();
    }
    use chrono::TimeZone;
    chrono::Local.timestamp_millis_opt(ms).single()
        .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

fn thousands(n: i64) -> String {
    let s = n.to_string();
    let (sign, digits) = match s.strip_prefix('-') {
        Some(d) => ("-", d),
        None => ("", s.as_str()),
    };
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    format!("{sign}{out}")
}

fn gnum(x: f64) -> String {
    if x.fract() == 0.0 { format!("{x:.0}") } else { format!("{x}") }
}

fn credits_in(label: &str) -> Option<i64> {
    let head = label.split("Credits").next()?;
    let digits: String = head.trim_end().chars()
        .rev().take_while(|c| c.is_ascii_digit()).collect::<Vec<_>>()
        .into_iter().rev().collect();
    if digits.is_empty() { None } else { digits.parse().ok() }
}

fn text(v: &Value) -> String {
    v.as_str().map(str::to_string).unwrap_or_default()
}

fn snapshot(profile: Option<&str>) -> Result<(Value, Value), String> {
    let login = login(profile)?;
    let tok = login["token"].as_str().unwrap_or("");
    let me_res = req(&format!("{API}/api/gateway/passport/current-user"), tok, None, false);
    let e0 = me_res.as_ref().err().cloned().unwrap_or_default();
    let me = me_res.unwrap_or(Value::Null);
    let bal_res = req(&format!("{API}/api/gateway/credit/balance"), tok, None, false);
    let bal = match bal_res {
        Ok(b) => b,
        Err(e1) => return Err(format!("妙手服务端读不到余额：{}", if e1.is_empty() { e0 } else { e1 })),
    };
    let plan = bal.get("userPlan").cloned().unwrap_or_else(|| json!({}));
    let av = fnum(&bal["availableCredits"]);
    let plan_name = text(&plan["planName"]);
    let plan_name = if plan_name.is_empty() { text(&plan["planId"]) } else { plan_name };
    let ref_ms = plan["nextRefreshTime"].as_i64().unwrap_or(0);
    let ref_txt = dt_text(ref_ms);

    let models_res = req(
        &format!("{AGENT}/api/agent/maas/model-types"),
        tok,
        Some(&json!({"tenant": "CatDesk", "scene": "CATX_APP", "env": "EXTERNAL"})),
        true,
    );
    let em = models_res.as_ref().err().cloned().unwrap_or_default();
    let models = models_res.unwrap_or(Value::Null);
    let mut ml = Vec::new();
    let mut free = Vec::new();
    for m in models.as_array().into_iter().flatten() {
        if !m.is_object() { continue; }
        let ext = m.get("extendedInfo").cloned().unwrap_or_else(|| json!({}));
        let rate = ext.get("rateMultiplier").cloned().unwrap_or(Value::Null);
        let name = text(&m["modelTypeName"]);
        ml.push(json!({"id": m["modelTypeName"], "modelTypeId": m["modelTypeId"],
                       "rate": rate, "copy": ext["marketingCopy"]}));
        if fnum(&rate) == 0.0 && !name.is_empty() {
            free.push(name);
        }
    }
    let mut scope = "妙手内置模型通用（按模型倍率扣减）".to_string();
    if !free.is_empty() {
        scope.push_str(&format!("；当前免费：{}", free.join("、")));
    }

    let sub = req(&format!("{API}/api/gateway/credit/subscription/current"), tok, None, false)
        .unwrap_or(Value::Null);
    let addons = req(&format!("{API}/api/gateway/credit/subscription/addon/list"), tok, None, false)
        .unwrap_or_else(|_| json!([]));
    let plans = req(&format!("{API}/api/gateway/credit/subscription/plans"), tok, None, false)
        .unwrap_or_else(|_| json!([]));
    let cur = if sub.is_object() { sub } else { json!({}) };
    let cur_pid = text(&cur["planId"]);
    let cur_pid = if cur_pid.is_empty() { text(&plan["planId"]) } else { cur_pid };
    let mut cycle_credit: Option<i64> = None;
    let mut cycle_desc = String::new();
    for pl in plans.as_array().into_iter().flatten() {
        if text(&pl["id"]) != cur_pid && pl["current"].as_bool() != Some(true) {
            continue;
        }
        cycle_desc = text(&pl["subscriptionPeriodDesc"]);
        for f in pl["features"].as_array().into_iter().flatten() {
            if let Some(n) = credits_in(&text(&f["label"])) {
                cycle_credit = Some(n);
                break;
            }
        }
        break;
    }
    let mut addon_note = String::new();
    for ad in addons.as_array().into_iter().flatten() {
        let fee = fnum(&ad["priceFen"]) / 100.0;
        let credit = if ad["creditAmount"].is_null() { "?".to_string() } else { gnum(fnum(&ad["creditAmount"])) };
        let months = if ad["validMonths"].is_null() { "?".to_string() } else { gnum(fnum(&ad["validMonths"])) };
        let state = if ad["purchasable"].as_bool() == Some(true) {
            "可购买".to_string()
        } else {
            text(&ad["notPurchasableReason"]).if_empty("当前不可购买")
        };
        addon_note.push_str(&format!("；加量包 {credit} Credits / {} 元 / 有效期 {months} 个月（{state}）", gnum(fee)));
    }
    let pack_total = cycle_credit;
    let mut detail = if let Some(c) = cycle_credit {
        format!("每期发放 {c} Credits")
    } else {
        "官方未给出每期额度".to_string()
    };
    if !cycle_desc.is_empty() { detail.push_str(&format!(" · {cycle_desc}")); }
    if !ref_txt.is_empty() { detail.push_str(&format!(" · {ref_txt} 刷新")); }
    detail.push_str(" · 当前余额含历史累积，服务端不拆每包剩余");
    detail.push_str(&addon_note);
    let pack = json!({
        "label": format!("{}（套餐包）", if plan_name.is_empty() { "套餐" } else { &plan_name }),
        "total": pack_total, "used": null, "left": null, "unit": "积分",
        "expires_on": ref_txt, "spec": true, "detail": detail,
    });

    let now_ms = chrono::Local::now().timestamp_millis();
    let start_ms = now_ms - 86_400_000;
    let usage = req(
        &format!("{API}/api/gateway/v1/usage/token/summary?startTime={start_ms}&endTime={now_ms}"),
        tok, None, false,
    ).unwrap_or(Value::Null);
    let conv = req(
        &format!("{API}/api/gateway/v1/usage/conversation?startTime={start_ms}&endTime={now_ms}"),
        tok, None, false,
    ).unwrap_or(Value::Null);
    let today_tok = usage.get("totalTokens").and_then(|v| v.as_i64());
    let conv_n = conv.get("totalConversations").cloned().unwrap_or(Value::Null);
    let mut note = format!("{}积分按模型倍率扣减", if plan_name.is_empty() { "套餐" } else { &plan_name });
    if !ref_txt.is_empty() { note.push_str(&format!("；{ref_txt} 刷新")); }
    note.push_str("；接口只给聚合余额，不拆每包剩余");
    if let Some(t) = today_tok {
        note.push_str(&format!("；近 24 小时 {} token / {} 个对话", thousands(t), if conv_n.is_null() { "None".into() } else { conv_n.to_string() }));
    }
    let group = json!({
        "name": "积分包", "unit": "积分", "total": null, "used": null,
        "remaining": av, "expiresAt": 0, "scope": scope, "note": note,
        "items": [pack],
    });
    let data = json!({
        "userId": if login["userId"].as_str().unwrap_or("").is_empty() { text(&me["userId"]) } else { text(&login["userId"]) },
        "userType": "妙手账号",
        "subscriptionPackageName": plan_name,
        "expiresAt": 0,
        "isQuotaExceeded": av <= 0.0,
        "totalUsagePercentage": 0,
        "vendorGroups": [group],
        "raw": {"balance": bal, "user": me, "models": ml},
    });
    let name = {
        let n = text(&login["name"]);
        if n.is_empty() { text(&me["userName"]).if_empty("妙手") } else { n }
    };
    let who = json!({"name": name, "userId": data["userId"], "mobile": me["mobile"], "plan": plan_name});
    let errs: Vec<String> = [e0, em].into_iter().filter(|x| !x.is_empty()).collect();
    let mut out = json!({"data": data, "who": who, "source": "server",
                         "auth_from": login["from"], "auth_kind": AUTH_KIND});
    if !errs.is_empty() {
        out["live_error"] = json!(errs.join("；"));
        out["source"] = json!("partial");
    }
    Ok((login, out))
}

trait IfEmpty {
    fn if_empty(self, fallback: &str) -> String;
}
impl IfEmpty for String {
    fn if_empty(self, fallback: &str) -> String {
        if self.is_empty() { fallback.to_string() } else { self }
    }
}

fn totals(entry: &mut Value) {
    let groups = entry["groups"].as_array().cloned().unwrap_or_default();
    let gl: Vec<f64> = groups.iter().filter_map(|g| g["left"].as_f64()).collect();
    let gt: Vec<f64> = groups.iter().filter_map(|g| g["total"].as_f64()).collect();
    entry["left"] = if gl.is_empty() { Value::Null } else { json!(gl.iter().sum::<f64>()) };
    entry["total"] = if gt.is_empty() { Value::Null } else { json!(gt.iter().sum::<f64>()) };
}

/// raw → cmd_quota entry（合并台账前）；补回 CatPaw 的聚合余额（厂商用 remaining，qoder 整形按 left）。
pub(crate) fn entry_unmerged_from_raw(raw: &Value) -> Result<Value, String> {
    let mut entry = crate::local_quota::qoder_entry_from_raw("catpaw", raw)?;
    let vg = raw["data"]["vendorGroups"].as_array().cloned().unwrap_or_default();
    let mut groups = entry["groups"].as_array().cloned().unwrap_or_default();
    for g in groups.iter_mut() {
        let name = g["name"].as_str().unwrap_or("");
        if let Some(src) = vg.iter().find(|x| x["name"].as_str() == Some(name)) {
            if g["total"].is_null() {
                if let Some(rem) = src.get("remaining").and_then(|v| v.as_f64()) {
                    g["left"] = json!(rem);
                    g["live_left"] = json!(rem);
                }
            }
        }
    }
    entry["groups"] = json!(groups);
    totals(&mut entry);
    Ok(entry)
}

/// raw → cmd_quota entry，并补回台账里已过期的笔。
pub(crate) fn entry_from_raw(raw: &Value) -> Result<Value, String> {
    let mut entry = entry_unmerged_from_raw(raw)?;
    let account = entry["account"].as_str().unwrap_or("").to_string();
    let merged = crate::quota_ledger::merge("catpaw", &account, &entry["groups"]);
    entry["groups"] = merged;
    totals(&mut entry);
    if let Some(e) = raw["live_error"].as_str() {
        if !e.is_empty() {
            entry["liveError"] = json!(e);
            entry["source"] = json!("partial");
        }
    }
    Ok(entry)
}

pub fn fetch(profile: Option<&str>) -> Result<crate::local_quota::Quota, String> {
    let (_login, raw) = snapshot(profile)?;
    let entry = entry_from_raw(&raw)?;
    let stdout = serde_json::to_vec(&json!([entry])).map_err(|e| e.to_string())?;
    crate::local_quota::parse_quota_output("catpaw", profile, true, &stdout, &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catpaw_entry_matches_python_fixture() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..").join("tests").join("fixtures").join("catpaw-quota-parity.json");
        let f: Value = serde_json::from_str(&std::fs::read_to_string(&path).expect("read fixture"))
            .expect("fixture json");
        let got = entry_unmerged_from_raw(&f["raw"]).expect("shape catpaw entry");
        assert_eq!(got["buckets"], f["expected"]["buckets"], "buckets 必须与 Python 一致");
        assert_eq!(got["groups"], f["expected"]["groups"], "groups 必须与 Python 一致");
        for key in ["product", "account", "userId", "userType", "left", "total",
                    "expires", "exceeded", "source", "liveError", "authFrom",
                    "authKind", "plan"] {
            assert_eq!(got[key], f["expected"][key], "{key} 必须与 Python 一致");
        }
    }

    #[test]
    #[ignore]
    #[cfg(windows)]
    fn catpaw_entry_real_emit() {
        match snapshot(None) {
            Ok((_login, raw)) => match entry_from_raw(&raw) {
                Ok(entry) => println!("CATPAW_ENTRY {}", serde_json::to_string(&entry).unwrap()),
                Err(e) => println!("CATPAW_ENTRY_ERR {e}"),
            },
            Err(e) => println!("CATPAW_ENTRY_ERR {e}"),
        }
    }

    #[test]
    #[ignore]
    #[cfg(windows)]
    fn catpaw_quota_real_readonly() {
        match fetch(None) {
            Ok(q) => println!("CATPAW_QUOTA {}", serde_json::to_string(&json!({
                "left": q.left, "total": q.total, "expires": q.expires_on,
                "source": q.source, "plan": q.plan_name, "packs": q.portions.len(),
                "groups": q.groups.len(), "unit": q.unit,
            })).unwrap()),
            Err(e) => println!("CATPAW_QUOTA_ERR {e}"),
        }
    }
}
