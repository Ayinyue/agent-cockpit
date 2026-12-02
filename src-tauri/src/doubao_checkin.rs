// T20 S4c：Doubao 签到/领取走 Rust。
//
// Cookie 复用 doubao_quota 的 SQLite/os_crypt/DPAPI 读取；claim 服务端自带幂等
// （重复请求回 idempotent:true），Rust 失败时 checkin::run 仍可回退 Python。
// 注意：账号接口会 302 到带尾斜杠的 canonical 地址，ureq 跨重定向不重放 Cookie，
// 所以直接打 canonical 地址，否则会拿到 code=13「会话过期」。

use serde_json::{json, Value};

const SCENE: &str = "pc_incentive_task_mvp_v3";
const DETAIL: &str = "/alice/ug/campaign/v3/detail";
const ACCOUNT: &str = "/passport/account/info/v2/";
const CLAIM: &str = "/alice/ug/campaign/landing/checkin";
const DAILY: i64 = 200;

fn state(profile: Option<&str>) -> Result<(String, Value, Value), String> {
    state_for(profile, false)
}

fn state_for(profile: Option<&str>, work: bool) -> Result<(String, Value, Value), String> {
    let cookie = crate::doubao_quota::cookie_header_for(profile, work)?;
    let info = crate::doubao_quota::req(ACCOUNT, &cookie, None)?;
    let d = crate::doubao_quota::req(
        DETAIL,
        &cookie,
        Some(&json!({"campaign_group_code": SCENE})),
    )?;
    Ok((cookie, info, d))
}

fn daily_checkin(d: &Value) -> (bool, i64, i64, Value) {
    let task = d["tasks"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|t| t["task_kind"].as_str() == Some("daily_signin"));
    let chk = task.map(|t| t["daily_checkin"].clone()).unwrap_or_else(|| json!({}));
    let signed = chk["checked_in_today"].as_bool().unwrap_or(false);
    let days = chk["continuous_days"].as_i64().unwrap_or(0);
    let reward = chk["reward"]["reward_amount"].as_i64().unwrap_or(DAILY);
    let total = d["progress"]["total_amount"].clone();
    (signed, days, reward, total)
}

fn who(info: &Value) -> String {
    info["name"]
        .as_str()
        .filter(|s| !s.trim().is_empty() && *s != "account_info_error")
        .or_else(|| info["mobile"].as_str().filter(|s| !s.trim().is_empty()))
        .unwrap_or("豆包账号")
        .to_string()
}

fn total_text(total: &Value) -> String {
    total
        .as_i64()
        .map(|x| x.to_string())
        .or_else(|| total.as_f64().map(|x| x.to_string()))
        .unwrap_or_else(|| "?".into())
}

fn note(total: &Value) -> String {
    format!(
        "每日 {DAILY} 额度，周一翻倍；累计获得 {}。余额看「额度与用量」那页——那走的是额度汇总接口。",
        total_text(total)
    )
}

fn row_from(info: &Value, d: &Value, profile: Option<&str>, work: bool) -> Value {
    let (signed, days, reward, total) = daily_checkin(d);
    let mut row = json!({
        "supported": true, "auto": true, "account": who(info),
        "streak": days, "activity_on": true,
        "signed_today": signed, "claimable": !signed,
        "reward": reward, "unit": "额度", "expires_on": "",
        "note": note(&total),
        "source": format!("https://www.doubao.com{DETAIL}"),
        "auth_from": crate::doubao_quota::home_for(profile, work)
            .join("Default/Network/Cookies").to_string_lossy().to_string(),
        "words": {"done": "今天已到账", "go": "今天可领",
                  "act": "立刻签到", "wait": "还没登录"},
    });
    row["product"] = json!(if work { "doubaowork" } else { "doubao" });
    row["name"] = json!(if work { "豆包工作" } else { "豆包" });
    if work {
        let mut n = row["note"].as_str().unwrap_or("").to_string();
        n.push_str("｜领取走**客户端桥**：外部裸调这条接口服务端一律回 code=710010702，所以由驾驶舱连进豆包工作客户端、用它自己的 SDK 领（见 clientbridge）。");
        row["note"] = json!(n);
    }
    let now = chrono::Local::now();
    row["today"] = json!(now.format("%Y-%m-%d").to_string());
    row["hour"] = json!(now.format("%H").to_string().parse::<u32>().unwrap_or(0));
    row["minute"] = json!(now.format("%M").to_string().parse::<u32>().unwrap_or(0));
    row
}

/// 只读签到状态；失败由 checkin::run 回退 Python。
pub fn status(profile: Option<&str>) -> Result<Value, String> {
    let (_cookie, info, d) = state(profile)?;
    Ok(row_from(&info, &d, profile, false))
}

pub fn status_for(profile: Option<&str>, work: bool) -> Result<Value, String> {
    let (_cookie, info, d) = state_for(profile, work)?;
    Ok(row_from(&info, &d, profile, work))
}

/// 干跑：只读状态，返回计划中的 POST，不发请求。
pub fn claim_plan(profile: Option<&str>) -> Result<Value, String> {
    let (_cookie, info, d) = state(profile)?;
    let (signed, _days, reward, _total) = daily_checkin(&d);
    if signed {
        return Ok(json!({"dry_run": true, "already": true, "message": "今天这份已经领过了"}));
    }
    Ok(json!({
        "dry_run": true, "method": "POST", "path": CLAIM,
        "url": format!("https://www.doubao.com{CLAIM}"),
        "body": json!({"scene": SCENE}).to_string(),
        "account": who(&info), "reward": reward,
    }))
}

/// 纯函数：claim 响应 → Python `ci_doubao` 同形。
pub fn claim_outcome_from(got: &Value, reward: i64) -> Value {
    let idem = got["idempotent"].as_bool().unwrap_or(false);
    let amount = got["reward_amount"].as_i64().unwrap_or(reward);
    json!({"claimed": !idem, "already": idem, "reward": amount})
}

/// 真领一次，并回读状态。服务端幂等，重复调用不会重复发放。
pub fn claim_at(profile: Option<&str>) -> Result<Value, String> {
    let (cookie, info, d) = state(profile)?;
    let mut row = row_from(&info, &d, profile, false);
    let (signed, days, reward, total) = daily_checkin(&d);
    if signed {
        row["already"] = json!(true);
        return Ok(row);
    }
    let got = crate::doubao_quota::req(CLAIM, &cookie, Some(&json!({"scene": SCENE})))?;
    let outcome = claim_outcome_from(&got, reward);
    let recheck = crate::doubao_quota::req(
        DETAIL,
        &cookie,
        Some(&json!({"campaign_group_code": SCENE})),
    );
    // 与 Python 一致：回读失败时按已到账收尾，但 verified=false 留给界面判断。
    let (signed2, days2, total2, verified) = match recheck {
        Ok(d2) => {
            let (s2, dd2, _r2, t2) = daily_checkin(&d2);
            (s2, dd2, t2, s2)
        }
        Err(_) => (true, days, total, false),
    };
    row["signed_today"] = json!(signed2);
    row["streak"] = json!(days2);
    row["claimed"] = outcome["claimed"].clone();
    row["already"] = outcome["already"].clone();
    row["reward"] = outcome["reward"].clone();
    row["verified"] = json!(verified);
    row["note"] = json!(note(&total2));
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_status_uses_independent_cookie_identity_and_bridge_note() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..").join("tests").join("fixtures").join("doubao-checkin-parity.json");
        let f: Value = serde_json::from_str(&std::fs::read_to_string(&path).expect("read fixture"))
            .expect("fixture json");
        let got = row_from(&f["info"], &f["detail"], None, true);
        assert_eq!(got["product"], "doubaowork");
        assert_eq!(got["name"], "豆包工作");
        assert!(got["note"].as_str().unwrap().contains("客户端桥"));
        assert_eq!(got["signed_today"], f["expected_status"]["signed_today"]);
        assert_eq!(got["reward"], f["expected_status"]["reward"]);
    }

    #[test]
    fn doubao_status_matches_python_fixture() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..").join("tests").join("fixtures").join("doubao-checkin-parity.json");
        let f: Value = serde_json::from_str(&std::fs::read_to_string(&path).expect("read fixture"))
            .expect("fixture json");
        let got = row_from(&f["info"], &f["detail"], None, false);
        for key in ["supported", "auto", "account", "streak", "activity_on",
                    "signed_today", "claimable", "reward", "unit", "expires_on",
                    "note", "source", "words"] {
            assert_eq!(got[key], f["expected_status"][key], "{key} 必须与 Python 一致");
        }
    }

    #[test]
    fn claim_outcome_matches_python() {
        let first = claim_outcome_from(&json!({"idempotent": false, "reward_amount": 200}), 200);
        assert_eq!(first, json!({"claimed": true, "already": false, "reward": 200}));
        let again = claim_outcome_from(&json!({"idempotent": true}), 200);
        assert_eq!(again, json!({"claimed": false, "already": true, "reward": 200}));
    }

    #[test]
    #[ignore]
    #[cfg(windows)]
    fn doubao_checkin_real_readonly() {
        match status(None) {
            Ok(row) => println!("DOUBAO_CHECKIN {}", serde_json::to_string(&json!({
                "signed_today": row["signed_today"], "claimable": row["claimable"],
                "reward": row["reward"], "streak": row["streak"],
                "activity_on": row["activity_on"], "unit": row["unit"],
                "account": row["account"],
                "source": row["source"],
            })).unwrap()),
            Err(e) => println!("DOUBAO_CHECKIN_ERR {e}"),
        }
    }

    #[test]
    #[ignore]
    #[cfg(windows)]
    fn doubao_claim_plan_real_readonly() {
        match claim_plan(None) {
            Ok(plan) => {
                println!("DOUBAO_CLAIM_PLAN {}", serde_json::to_string(&plan).unwrap());
                if plan["already"] != true {
                    assert_eq!(plan["method"], "POST");
                    assert_eq!(plan["path"], CLAIM);
                    assert!(plan["body"].as_str().unwrap_or("").contains(SCENE));
                }
            }
            Err(e) => println!("DOUBAO_CLAIM_PLAN_ERR {e}"),
        }
    }
}
