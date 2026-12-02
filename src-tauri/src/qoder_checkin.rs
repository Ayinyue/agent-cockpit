// T20 S2 签到支线：Qoder 只读状态与 claim 干跑走 Rust 登录态。
//
// 只做 status / claim 计划与响应解析；真正领取仍由 agenthub 的 ci_qoder 负责。
// 只有 campaigns 里明确出现 CLAIM_BENEFIT（CLAIMABLE/CLAIMED）时才返回，
// 其余情况一律 Err，交给 Python 回退——绝不把“这次没读到”写成“今天没活动”。

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn qoder_base(store: &str) -> &'static str {
    if store == "qoder" {
        "https://openapi.qoder.sh"
    } else {
        "https://openapi.qoder.com.cn"
    }
}

fn qoder_label(store: &str) -> &'static str {
    if store == "qoder" {
        "Qoder"
    } else {
        "Qoder CN"
    }
}

fn read_text(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

fn app_version(store: &str) -> String {
    let name = if store == "qoder" { ".qoder" } else { ".qoder-cn" };
    let path = std::env::var("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join(name)
        .join(".qoder-app-status.json");
    let text = read_text(&path);
    serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| v["version"].as_str().map(str::to_string))
        .unwrap_or_default()
}

fn machine_id(profile: &Path) -> String {
    read_text(&profile.join("auth.machine-id")).trim().to_string()
}

/// 复用 agenthub 已经算好的设备令牌缓存；没有就只带 Cosy 身份头。
/// CN 的每日活动通常仍能看到；国际版没令牌时直接交回 Python。
fn device_identity() -> Option<Value> {
    let path = std::env::var("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join(".agenthub")
        .join("qoder-ident.json");
    let text = read_text(&path);
    let v: Value = serde_json::from_str(&text).ok()?;
    if v["machineToken"].as_str().unwrap_or("").is_empty() {
        return None;
    }
    Some(v)
}

fn decorate(
    mut req: ureq::Request,
    profile: &Path,
    store: &str,
    token: &str,
    ident: Option<&Value>,
) -> ureq::Request {
    req = req
        .set("Accept", "application/json")
        .set("Authorization", &format!("Bearer {token}"))
        .set("User-Agent", "Qoder")
        .set("Cosy-ClientType", "10")
        .set("Cosy-MachineOS", "win32_Windows")
        .set(
            "Cosy-MachineHostname",
            &std::env::var("COMPUTERNAME").unwrap_or_default(),
        );
    let version = app_version(store);
    if !version.is_empty() {
        req = req.set("Cosy-Version", &version);
    }
    let mid = machine_id(profile);
    if !mid.is_empty() {
        req = req.set("Cosy-MachineId", &mid);
    }
    if let Some(id) = ident {
        for (header, key) in [
            ("Cosy-MachineToken", "machineToken"),
            ("Cosy-MachineCode", "machineCode"),
            ("Cosy-MachineType", "machineType"),
        ] {
            if let Some(v) = id[key].as_str() {
                if !v.is_empty() {
                    req = req.set(header, v);
                }
            }
        }
    }
    req
}

fn resolve_profile(store: &str, profile: Option<&str>) -> Result<PathBuf, String> {
    profile
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| crate::registry::profile_dir(store))
        .ok_or_else(|| "Qoder 登录档案不存在".to_string())
}

fn find_claim(d: &Value) -> (String, Value) {
    let campaigns = d
        .get("campaigns")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let benefit = campaigns.iter().find(|c| {
        c["actionType"].as_str() == Some("CLAIM_BENEFIT")
            && c["claimStatus"].as_str() == Some("CLAIMABLE")
    });
    let claimed = campaigns.iter().find(|c| {
        c["actionType"].as_str() == Some("CLAIM_BENEFIT")
            && c["claimStatus"].as_str() == Some("CLAIMED")
    });
    if let Some(b) = benefit {
        ("claimable".into(), b.clone())
    } else if let Some(c) = claimed {
        ("claimed".into(), c.clone())
    } else {
        ("none".into(), Value::Null)
    }
}

fn campaigns_from(
    d: &Value,
    who: &Value,
    base: &str,
    device_token: bool,
) -> Result<Value, String> {
    let (state, src) = find_claim(d);
    if state == "none" {
        // 空列表 / 只有 BOGO / 这次没读到：没有足够证据下结论，交给 Python。
        return Err("没有可判定的每日领取活动".into());
    }
    let b = src.get("benefit").cloned().unwrap_or(Value::Null);
    let ends_at = src["endAt"]
        .as_f64()
        .or_else(|| src["endAt"].as_i64().map(|x| x as f64));
    let ends_on = ends_at
        .filter(|x| *x > 100_000_000.0)
        .and_then(|x| {
            use chrono::TimeZone;
            chrono::Local.timestamp_opt(x as i64, 0).single()
        })
        .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default();
    Ok(json!({
        "supported": true,
        "auto": true,
        "account": who["name"].as_str().unwrap_or(""),
        "activity_on": true,
        "signed_today": state == "claimed",
        "claimable": state == "claimable",
        "reward": b["amount"].clone(),
        "streak": Value::Null,
        "campaign": src["campaignKey"].as_str().unwrap_or(""),
        "campaign_id": src["campaignId"].as_str().unwrap_or(""),
        "ends_on": ends_on,
        "valid_days": b["validity"]["days"].clone(),
        "unit": "积分",
        "device_token": device_token,
        "note": if base.contains("qoder.sh") {
            "带客户端设备令牌，领取口能打通"
        } else {
            "领取口能打通"
        },
        "source": format!("{base}/sash/api/v1/me/campaigns"),
    }))
}

fn fetch_campaigns(
    profile: &Path,
    store: &str,
    base: &str,
) -> Result<(crate::qproxy::Login, Option<Value>, Value), String> {
    let login = crate::qproxy::read_login(profile)?;
    let ident = device_identity();
    if store == "qoder" && ident.is_none() {
        return Err("国际版缺少设备令牌，交回 Python".into());
    }
    let req = decorate(
        crate::proxy::http_agent().get(&format!("{base}/sash/api/v1/me/campaigns")),
        profile,
        store,
        &login.token,
        ident.as_ref(),
    );
    let response = req
        .call()
        .map_err(|e| format!("Qoder 活动请求失败：{e}"))?;
    let text = response
        .into_string()
        .map_err(|e| format!("Qoder 活动响应读取失败：{e}"))?;
    let d: Value = serde_json::from_str(&text).map_err(|e| format!("活动响应不是 JSON：{e}"))?;
    if !d.is_object() {
        return Err("活动响应结构不认识".into());
    }
    Ok((login, ident, d))
}

/// 只读 Qoder 签到状态。`base` 仅供测试覆盖；失败由调用方回退 Python。
pub fn status_at(store: &str, profile: Option<&str>, base: Option<&str>) -> Result<Value, String> {
    let profile = resolve_profile(store, profile)?;
    let base = base.unwrap_or_else(|| qoder_base(store));
    let (login, ident, d) = fetch_campaigns(&profile, store, base)?;
    let mut row = campaigns_from(&d, &login.who, base, ident.is_some())?;
    row["product"] = json!(store);
    row["name"] = json!(qoder_label(store));
    let now = chrono::Local::now();
    row["today"] = json!(now.format("%Y-%m-%d").to_string());
    row["hour"] = json!(now.format("%H").to_string().parse::<u32>().unwrap_or(0));
    row["minute"] = json!(now.format("%M").to_string().parse::<u32>().unwrap_or(0));
    Ok(row)
}

pub fn status(store: &str, profile: Option<&str>) -> Result<Value, String> {
    status_at(store, profile, None)
}

/// 纯函数：campaigns → 计划中的 POST（不发送）。
fn claim_plan_from(d: &Value, base: &str, device_token: bool) -> Result<Value, String> {
    let (state, src) = find_claim(d);
    if state == "claimable" {
        let id = src["campaignId"].as_str().unwrap_or("");
        let path = format!("/sash/api/v1/me/campaigns/{id}/claim");
        return Ok(json!({
            "dry_run": true,
            "method": "POST",
            "path": path,
            "url": format!("{base}{path}"),
            "body": "{}",
            "campaign_id": id,
            "reward": src["benefit"]["amount"].clone(),
            "device_token": device_token,
        }));
    }
    if state == "claimed" {
        return Ok(json!({
            "dry_run": true,
            "already": true,
            "message": "今天这份已经领过了",
        }));
    }
    Err("没有可领取活动，交回 Python".into())
}

/// 纯函数：claim 响应 → 与 Python `_qoder_campaigns(claim=True)` 同形。
fn claim_outcome_from(d: &Value) -> Value {
    let b = d.get("data").unwrap_or(d);
    let st = b["claimStatus"]
        .as_str()
        .or_else(|| b["status"].as_str())
        .unwrap_or("");
    json!({
        "claimed": st == "CLAIMED",
        "already": false,
        "message": if st.is_empty() { "服务端没回领取结果" } else { st },
        "credit": b["amount"].clone(),
    })
}

/// 干跑：GET campaigns 只读，然后返回计划中的 POST；绝不发送 claim。
pub fn claim_plan(
    store: &str,
    profile: Option<&str>,
    base: Option<&str>,
) -> Result<Value, String> {
    let profile = resolve_profile(store, profile)?;
    let base = base.unwrap_or_else(|| qoder_base(store));
    let (_login, ident, d) = fetch_campaigns(&profile, store, base)?;
    claim_plan_from(&d, base, ident.is_some())
}

/// 真正 claim（仅在显式调用时使用；当前生产未接）。失败由调用方回退 Python。
pub fn claim_at(store: &str, profile: Option<&str>, base: Option<&str>) -> Result<Value, String> {
    let profile = resolve_profile(store, profile)?;
    let base = base.unwrap_or_else(|| qoder_base(store));
    let (login, ident, d) = fetch_campaigns(&profile, store, base)?;
    let (state, src) = find_claim(&d);
    if state == "claimed" {
        return Ok(json!({
            "claimed": false,
            "already": true,
            "message": "今天这份已经领过了",
        }));
    }
    if state != "claimable" {
        return Err("没有可领取活动，交回 Python".into());
    }
    let id = src["campaignId"].as_str().unwrap_or("");
    let url = format!("{base}/sash/api/v1/me/campaigns/{id}/claim");
    let req = decorate(
        crate::proxy::http_agent().post(&url),
        &profile,
        store,
        &login.token,
        ident.as_ref(),
    )
    .set("Content-Type", "application/json");
    let response = req
        .send_string("{}")
        .map_err(|e| format!("Qoder claim 请求失败：{e}"))?;
    let text = response
        .into_string()
        .map_err(|e| format!("Qoder claim 响应读取失败：{e}"))?;
    let d: Value = serde_json::from_str(&text).map_err(|e| format!("claim 响应不是 JSON：{e}"))?;
    Ok(claim_outcome_from(&d))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Value {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("tests")
            .join("fixtures")
            .join(name);
        serde_json::from_str(&std::fs::read_to_string(&path).expect("read fixture"))
            .expect("fixture json")
    }

    /// 与 Python `ci_qoder` 的 claimable 状态逐字段对照（同一 synthetic 活动）。
    #[test]
    fn campaign_status_matches_python_fixture() {
        let f = fixture("qoder-checkin-parity.json");
        let got = campaigns_from(
            &f["raw"],
            &json!({"name": "额度账号"}),
            "https://openapi.qoder.com.cn",
            false,
        )
        .expect("parse campaigns");
        assert_eq!(got, f["expected"], "Rust 签到状态必须与 Python 逐字段一致");
    }

    /// claim 计划 + claim 响应解析与 Python 同形。
    #[test]
    fn claim_plan_and_outcome_match_python_fixture() {
        let f = fixture("qoder-checkin-claim-parity.json");
        let plan = claim_plan_from(&f["raw"], "https://openapi.qoder.com.cn", false)
            .expect("build claim plan");
        assert_eq!(plan, f["expected_plan"], "claim 计划必须与 Python 捕获的 POST 一致");
        let outcome = claim_outcome_from(&f["claim_response"]);
        assert_eq!(outcome, f["expected_outcome"], "claim 响应解析必须与 Python 一致");
    }

    /// 真机干跑：只 GET campaigns；若今天已领，返回 already，不发 POST。
    #[test]
    #[ignore]
    #[cfg(windows)]
    fn qoder_claim_real_dry_run_emit() {
        match claim_plan("qoder-cn", None, None) {
            Ok(plan) => println!("QODER_CLAIM_PLAN {}", serde_json::to_string(&plan).unwrap()),
            Err(e) => println!("QODER_CLAIM_PLAN_ERR {e}"),
        }
    }

    /// 真机只读状态探针：不 claim，不打印 token。
    #[test]
    #[ignore]
    #[cfg(windows)]
    fn qoder_checkin_real_compare_emit() {
        match status("qoder-cn", None) {
            Ok(row) => println!(
                "QODER_CHECKIN_RUST {}",
                serde_json::to_string(&json!({
                    "signed_today": row["signed_today"],
                    "claimable": row["claimable"],
                    "reward": row["reward"],
                    "streak": row["streak"],
                    "activity_on": row["activity_on"],
                    "source": row["source"],
                    "device_token": row["device_token"],
                }))
                .unwrap()
            ),
            Err(e) => println!("QODER_CHECKIN_RUST_ERR {e}"),
        }
    }
}
