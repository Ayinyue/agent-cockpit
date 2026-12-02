// T20 S3 第一片：WorkBuddy 活跃地图只读状态走 Rust 登录态。
//
// 只做 workbuddy-activity（国内版成长中心的 heatmap）；签到/旅行猫/领取仍由
// agenthub 的 ci_workbuddy* 负责。Rust 失败时由 checkin::run 回退 Python。

use serde_json::{json, Value};

const WB_CN_BASE: &str = "https://www.workbuddy.cn";
const UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 \
(KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

fn score(v: &Value) -> f64 {
    v.as_f64()
        .or_else(|| v.as_i64().map(|x| x as f64))
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .unwrap_or(0.0)
}

/// 纯函数：heatmap data + 今天 → 与 Python `ci_workbuddy_activity` 同形的状态行。
pub fn activity_status_from(data: &Value, today: &str, base: &str) -> Value {
    let cells = data
        .get("cells")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let cell = cells
        .iter()
        .find(|c| c["date"].as_str() == Some(today));
    let scored = cell.map(|c| score(&c["score"]) > 0.0).unwrap_or(false);
    let streak = cells
        .iter()
        .filter(|c| {
            score(&c["score"]) > 0.0
                && c["date"].as_str().unwrap_or("").to_string() <= today.to_string()
        })
        .count();
    json!({
        "supported": true,
        "auto": true,
        "mode": "activity",
        "activity_on": true,
        "signed_today": scored,
        "claimable": !scored,
        "streak": streak,
        "reward": Value::Null,
        "unit": "活跃",
        "words": {"done": "今天已打卡", "go": "今天还没打卡", "act": "发一句对话"},
        "note": "活跃地图要「完成一次对话」才记录当天（连登 14 天可兑换奖励）；这一条只管打卡，签到是上面 WorkBuddy 那条",
        "source": format!("{base}/activity/growth/heatmap"),
    })
}

fn fetch_heatmap() -> Result<Value, String> {
    let login = crate::wbproxy::read_login("workbuddy")?;
    let req = crate::proxy::http_agent()
        .get(&format!("{WB_CN_BASE}/activity/growth/heatmap"))
        .set("Accept", "application/json")
        .set("Content-Type", "application/json")
        .set("Authorization", &format!("Bearer {}", login.token))
        .set("User-Agent", UA)
        .set("Origin", WB_CN_BASE)
        .set("Referer", &format!("{WB_CN_BASE}/profile/growth-center"));
    let response = req.call().map_err(|e| format!("WorkBuddy 活跃地图请求失败：{e}"))?;
    let text = response
        .into_string()
        .map_err(|e| format!("WorkBuddy 活跃地图响应读取失败：{e}"))?;
    let d: Value = serde_json::from_str(&text).map_err(|e| format!("活跃地图不是 JSON：{e}"))?;
    if d.get("code").and_then(Value::as_i64) != Some(0) {
        return Err(format!(
            "服务端 code={} {}",
            d.get("code").map(Value::to_string).unwrap_or_else(|| "?".into()),
            d.get("msg").and_then(Value::as_str).unwrap_or("")
        ));
    }
    Ok(d.get("data").cloned().unwrap_or_else(|| json!({})))
}

/// 只读 WorkBuddy 活跃地图状态；失败由调用方回退 Python。
pub fn activity_status() -> Result<Value, String> {
    let data = fetch_heatmap()?;
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let mut row = activity_status_from(&data, &today, WB_CN_BASE);
    row["product"] = json!("workbuddy-activity");
    row["name"] = json!("WorkBuddy 活跃地图");
    let now = chrono::Local::now();
    row["today"] = json!(today);
    row["hour"] = json!(now.format("%H").to_string().parse::<u32>().unwrap_or(0));
    row["minute"] = json!(now.format("%M").to_string().parse::<u32>().unwrap_or(0));
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn activity_status_matches_python_fixture() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("tests")
            .join("fixtures")
            .join("workbuddy-activity-parity.json");
        let f: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read fixture"))
                .expect("fixture json");
        let got = activity_status_from(&f["raw"], "2099-01-01", WB_CN_BASE);
        assert_eq!(got, f["expected"], "Rust 活跃地图状态必须与 Python 逐字段一致");
    }

    /// 真机只读探针：没有 WorkBuddy 密钥时应如实 Err，由 checkin::run 回退 Python。
    #[test]
    #[ignore]
    #[cfg(windows)]
    fn workbuddy_activity_real_readonly() {
        match activity_status() {
            Ok(row) => println!(
                "WB_ACTIVITY_RUST {}",
                serde_json::to_string(&json!({
                    "signed_today": row["signed_today"],
                    "claimable": row["claimable"],
                    "streak": row["streak"],
                    "source": row["source"],
                }))
                .unwrap()
            ),
            Err(e) => println!("WB_ACTIVITY_RUST_ERR {e}"),
        }
    }
}
