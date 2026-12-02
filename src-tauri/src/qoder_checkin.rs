// T20 S2 签到支线：Qoder 只读签到状态走 Rust 登录态。
//
// 只做 status，不做 claim：领取是写操作，仍由 agenthub 的 ci_qoder 负责。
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

fn campaigns_from(
    d: &Value,
    who: &Value,
    base: &str,
    device_token: bool,
) -> Result<Value, String> {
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
    let Some(src) = benefit.or(claimed) else {
        // 空列表 / 只有 BOGO / 这次没读到：没有足够证据下结论，交给 Python。
        return Err("没有可判定的每日领取活动".into());
    };
    let b = src.get("benefit").cloned().unwrap_or(Value::Null);
    let ends_at = src["endAt"].as_f64().or_else(|| src["endAt"].as_i64().map(|x| x as f64));
    let ends_on = ends_at
        .filter(|x| *x > 100_000_000.0)
        .and_then(|x| {
            use chrono::TimeZone;
            chrono::Local.timestamp_opt(x as i64, 0).single()
        })
        .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default();
    let note = if store_is_intl(base) {
        "带客户端设备令牌，领取口能打通"
    } else {
        "领取口能打通"
    };
    Ok(json!({
        "supported": true,
        "auto": true,
        "account": who["name"].as_str().unwrap_or(""),
        "activity_on": true,
        "signed_today": benefit.is_none(),
        "claimable": benefit.is_some(),
        "reward": b["amount"].clone(),
        "streak": Value::Null,
        "campaign": src["campaignKey"].as_str().unwrap_or(""),
        "campaign_id": src["campaignId"].as_str().unwrap_or(""),
        "ends_on": ends_on,
        "valid_days": b["validity"]["days"].clone(),
        "unit": "积分",
        "device_token": device_token,
        "note": note,
        "source": format!("{base}/sash/api/v1/me/campaigns"),
    }))
}

fn store_is_intl(base: &str) -> bool {
    base.contains("qoder.sh")
}

fn pull_campaigns(profile: &Path, store: &str, base: &str) -> Result<Value, String> {
    let login = crate::qproxy::read_login(profile)?;
    if store == "qoder" && device_identity().is_none() {
        return Err("国际版缺少设备令牌，交回 Python".into());
    }
    let ident = device_identity();
    let mut req = crate::proxy::http_agent()
        .get(&format!("{base}/sash/api/v1/me/campaigns"))
        .set("Accept", "application/json")
        .set("Authorization", &format!("Bearer {}", login.token))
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
    if let Some(id) = ident.as_ref() {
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
    campaigns_from(&d, &login.who, base, ident.is_some())
}

/// 只读 Qoder 签到状态。`base` 仅供测试覆盖；失败由调用方回退 Python。
pub fn status_at(store: &str, profile: Option<&str>, base: Option<&str>) -> Result<Value, String> {
    let profile = profile
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| crate::registry::profile_dir(store))
        .ok_or_else(|| "Qoder 登录档案不存在".to_string())?;
    let base = base.unwrap_or_else(|| qoder_base(store));
    let mut row = pull_campaigns(&profile, store, base)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    /// 与 Python `ci_qoder` 的 claimable 状态逐字段对照（同一 synthetic 活动）。
    #[test]
    fn campaign_status_matches_python_fixture() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("tests")
            .join("fixtures")
            .join("qoder-checkin-parity.json");
        let fixture: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read fixture"))
                .expect("fixture json");
        let got = campaigns_from(
            &fixture["raw"],
            &json!({"name": "额度账号"}),
            "https://openapi.qoder.com.cn",
            false,
        )
        .expect("parse campaigns");
        assert_eq!(got, fixture["expected"], "Rust 签到状态必须与 Python 逐字段一致");
    }

    /// 真机 Qoder CN 只读状态探针：不 claim，不打印 token。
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
