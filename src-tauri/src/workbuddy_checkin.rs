// T20 S3 第一片：WorkBuddy 活跃地图只读状态走 Rust 登录态。
//
// 只做 workbuddy-activity（国内版成长中心的 heatmap）；签到/旅行猫/领取仍由
// agenthub 的 ci_workbuddy* 负责。Rust 失败时由 checkin::run 回退 Python。

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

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

fn wb_base(domain: &str) -> &'static str {
    if domain.contains("workbuddy.ai") {
        "https://www.workbuddy.ai"
    } else {
        WB_CN_BASE
    }
}

/// 纯函数：checkin-activity-status 的 data → 与 Python `ci_workbuddy` 同形的状态行。
pub fn signin_status_from(b: &Value, who: &Value, base: &str) -> Value {
    let active = b["active"].as_bool();
    let signed = b["today_checked_in"]
        .as_bool()
        .or_else(|| b["todayCheckedIn"].as_bool());
    let pick = |a: &str, c: &str| b.get(a).cloned().or_else(|| b.get(c).cloned());
    json!({
        "supported": true,
        "auto": true,
        "account": who["name"].as_str().unwrap_or(""),
        "user_id": who["id"].as_str().unwrap_or(""),
        "activity_on": active,
        "signed_today": signed,
        "claimable": active == Some(true) && signed == Some(false),
        "streak": pick("streak_days", "streakDays"),
        "reward": pick("daily_credit", "dailyCredit"),
        "today_credit": pick("today_credit", "todayCredit"),
        "total": pick("total_credits", "totalCredits"),
        "days_signed": b["checkin_dates"]
            .as_array()
            .or_else(|| b["checkinDates"].as_array())
            .map(|a| a.len())
            .unwrap_or(0),
        "ends_on": b["end_time"].as_str().or_else(|| b["endTime"].as_str()).unwrap_or(""),
        "unit": "积分",
        "source": format!("{base}/v2/billing/meter/checkin-activity-status"),
    })
}

fn fetch_signin(auth_file: Option<&Path>) -> Result<(crate::wbproxy::Cred, Value), String> {
    let login = match auth_file {
        Some(p) => crate::wbproxy::read_login_file("workbuddy", p)?,
        None => crate::wbproxy::read_login("workbuddy")?,
    };
    let base = wb_base(&login.domain);
    if base.contains("workbuddy.ai") {
        return Err("国际版签到状态交回 Python".into());
    }
    let req = crate::proxy::http_agent()
        .post(&format!("{base}/v2/billing/meter/checkin-activity-status"))
        .set("Accept", "application/json")
        .set("Content-Type", "application/json")
        .set("Authorization", &format!("Bearer {}", login.token))
        .set("User-Agent", UA)
        .set("X-User-Id", &login.user_id);
    let response = req.send_string("{}").map_err(|e| format!("WorkBuddy 签到状态请求失败：{e}"))?;
    let text = response
        .into_string()
        .map_err(|e| format!("WorkBuddy 签到状态读取失败：{e}"))?;
    let d: Value = serde_json::from_str(&text).map_err(|e| format!("签到状态不是 JSON：{e}"))?;
    let body = d.get("data").filter(|v| v.is_object()).cloned().unwrap_or(d);
    Ok((login, body))
}

/// 只读 WorkBuddy 主签到状态；缺 key/国际版/接口失败由调用方回退 Python。
pub fn signin_status_at(auth_file: Option<&Path>) -> Result<Value, String> {
    let (login, body) = fetch_signin(auth_file)?;
    let base = wb_base(&login.domain);
    let who = json!({"name": login.user_name, "id": login.user_id});
    let mut row = signin_status_from(&body, &who, base);
    row["product"] = json!("workbuddy");
    row["name"] = json!("WorkBuddy");
    let now = chrono::Local::now();
    row["today"] = json!(now.format("%Y-%m-%d").to_string());
    row["hour"] = json!(now.format("%H").to_string().parse::<u32>().unwrap_or(0));
    row["minute"] = json!(now.format("%M").to_string().parse::<u32>().unwrap_or(0));
    Ok(row)
}

pub fn signin_status() -> Result<Value, String> {
    signin_status_at(None)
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

fn wb_cli_path(intl: bool) -> Option<PathBuf> {
    let rel = std::path::Path::new("resources/app.asar.unpacked/cli/bin/codebuddy");
    let mut roots = Vec::new();
    if let Some(app) = crate::registry::app_def(if intl { "workbuddy-intl" } else { "workbuddy" }) {
        if let Some(exe) = crate::registry::resolve_exe(&app) {
            if let Some(p) = exe.parent() { roots.push(p.to_path_buf()); }
        }
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        roots.push(PathBuf::from(local).join(if intl { "Programs/WorkBuddyAI" } else { "LenovoSoftstore/Install/WorkBuddy" }));
    }
    if let Ok(pf) = std::env::var("ProgramFiles") {
        roots.push(PathBuf::from(pf).join(if intl { "WorkBuddyAI" } else { "LenovoSoftstore/Install/WorkBuddy" }));
    }
    roots.into_iter().map(|r| r.join(rel)).find(|p| p.is_file())
}

fn activity_dir(intl: bool) -> PathBuf {
    let d = crate::registry::home().join(if intl { ".codebuddy/daily-activity-intl" } else { ".codebuddy/daily-activity-cn" });
    let _ = std::fs::create_dir_all(&d);
    d
}

/// 纯函数：CLI JSON 输出 → `ci_workbuddy_activity(claim=True)` 同形。
pub fn activity_receipt_from(stdout: &str, model: &str, account: &str) -> Value {
    let mut tokens = 0i64;
    let mut ok = false;
    if let Ok(items) = serde_json::from_str::<Value>(stdout) {
        for m in items.as_array().into_iter().flatten() {
            if m["type"].as_str() == Some("result") {
                let u = &m["usage"];
                tokens = u["input_tokens"].as_i64().unwrap_or(0) + u["output_tokens"].as_i64().unwrap_or(0);
                ok = m["subtype"].as_str() == Some("success") && m["is_error"].as_bool() != Some(true);
            }
        }
    }
    if !ok {
        return json!({"error": format!("这一句没跑成：{}", stdout.chars().take(160).collect::<String>())});
    }
    json!({"claimed": true, "message": "已发一句对话", "credit": null, "tokens": tokens,
        "model": if model.is_empty() { "（客户端默认）" } else { model },
        "account": account, "session_dir": ""})
}

pub fn activity_claim() -> Result<Value, String> {
    let cli = wb_cli_path(false).ok_or_else(|| "没找到 WorkBuddy 自带命令行；打开客户端修复或手动发一句对话".to_string())?;
    let login = crate::wbproxy::read_login("workbuddy")?;
    if wb_base(&login.domain).contains("workbuddy.ai") {
        return Err("国际版活跃地图交回 Python".into());
    }
    let dist = cli.parent().and_then(|p| p.parent()).map(|p| p.join("dist"));
    let mut last = String::new();
    for model in [Some("step-5-preview"), Some("hy3"), None] {
        let mut cmd = std::process::Command::new("node");
        cmd.arg(&cli).args(["-p", "只回复两个字：收到", "--output-format", "json",
                            "--max-turns", "1", "--tools", ""]);
        if let Some(m) = model { cmd.args(["--model", m]); }
        cmd.current_dir(activity_dir(false))
            .env("CODEBUDDY_AUTH_TOKEN", &login.token)
            .env_remove("HTTP_PROXY").env_remove("HTTPS_PROXY")
            .env_remove("http_proxy").env_remove("https_proxy");
        if let Some(d) = &dist {
            if d.join("codebuddy-lite-wb.mjs").is_file() {
                cmd.env("CODEBUDDY_FORCE_LITE_WB_BUNDLE", "1");
            } else if d.join("codebuddy-headless.js").is_file() {
                cmd.env("CODEBUDDY_FORCE_HEADLESS_BUNDLE", "1");
            }
        }
        let (success, out, err) = crate::proc_timeout::run_with_timeout(cmd, std::time::Duration::from_secs(180))?;
        let text = String::from_utf8_lossy(&out);
        let errtxt = String::from_utf8_lossy(&err);
        if !success {
            last = format!("命令行返回失败：{}", format!("{errtxt}{text}").chars().take(160).collect::<String>());
            continue;
        }
        let row = activity_receipt_from(&text, model.unwrap_or(""), login.user_name.as_str());
        if row.get("error").is_none() { return Ok(row); }
        last = row["error"].as_str().unwrap_or("没跑成").to_string();
    }
    Err(last)
}

fn intl_zero_model(id: &str, price: &str) -> bool {
    let id = id.trim().to_ascii_lowercase();
    if id.is_empty() || ["image", "video", "t2v", "i2v", "completion", "rewrite", "-nes",
        "jump", "codewise", "embed", "rerank", "kling", "tts"].iter().any(|x| id.contains(x)) {
        return false;
    }
    let p = price.trim().to_ascii_lowercase().trim_start_matches('x').trim().trim_end_matches("credits").trim().to_string();
    p.parse::<f64>().map(|v| v == 0.0).unwrap_or(false)
}

/// 纯函数：国际版 /v3/config → 零倍率聊天模型，按 hy3 / deepseek-v4.1-flash 优先。
pub fn intl_models_from(config: &Value) -> Vec<String> {
    let body = config.get("data").filter(|v| v.is_object()).unwrap_or(config);
    let mut free = Vec::new();
    for m in body["models"].as_array().into_iter().flatten() {
        let id = m["id"].as_str().unwrap_or("");
        let price = m["credits"].as_str().unwrap_or("");
        if intl_zero_model(id, price) && !free.iter().any(|x: &String| x.eq_ignore_ascii_case(id)) {
            free.push(id.to_string());
        }
    }
    let pref = ["hy3", "deepseek-v4.1-flash"];
    free.sort_by_key(|x| {
        let l = x.to_ascii_lowercase();
        (pref.iter().position(|p| *p == l).unwrap_or(pref.len()), l)
    });
    free
}

fn intl_models(login: &crate::wbproxy::Cred) -> Result<Vec<String>, String> {
    let response = crate::proxy::http_agent()
        .get("https://www.workbuddy.ai/v3/config")
        .timeout(std::time::Duration::from_secs(20))
        .set("Authorization", &format!("Bearer {}", login.token))
        .set("Accept", "application/json")
        .set("X-User-Id", &login.user_id)
        .set("X-Domain", &login.domain)
        .set("X-Product", "SaaS").set("X-IDE-Type", "WorkBuddy")
        .set("X-IDE-Name", "WorkBuddy").set("X-IDE-Version", "5.8.4")
        .set("User-Agent", "WorkBuddy/5.8.4 WorkBuddy/5.8.4")
        .call().map_err(|e| format!("无法读取国际版实时模型价格（{e}），未发送对话"))?;
    let text = response.into_string().map_err(|e| e.to_string())?;
    let v: Value = serde_json::from_str(&text).map_err(|_| "国际版配置不是 JSON".to_string())?;
    let models = intl_models_from(&v);
    if models.is_empty() { return Err("国际版实时目录没有明确零倍率的聊天模型，未发送对话".into()); }
    Ok(models)
}

pub fn intl_signin_status_at(auth_file: Option<&Path>) -> Result<Value, String> {
    let login = match auth_file {
        Some(p) => crate::wbproxy::read_login_file("workbuddy-intl", p)?,
        None => crate::wbproxy::read_login("workbuddy-intl")?,
    };
    let base = wb_base(&login.domain);
    if !base.contains("workbuddy.ai") {
        return Err("不是 WorkBuddy 国际版登录态".into());
    }
    let response = crate::proxy::http_agent()
        .post(&format!("{base}/v2/billing/meter/checkin-activity-status"))
        .timeout(std::time::Duration::from_secs(30))
        .set("Accept", "application/json")
        .set("Content-Type", "application/json")
        .set("Authorization", &format!("Bearer {}", login.token))
        .set("User-Agent", UA)
        .set("X-User-Id", &login.user_id)
        .send_string("{}")
        .map_err(|e| format!("WorkBuddy 国际版状态请求失败：{e}"))?;
    let text = response.into_string().map_err(|e| format!("国际版状态读取失败：{e}"))?;
    let d: Value = serde_json::from_str(&text).map_err(|e| format!("国际版状态不是 JSON：{e}"))?;
    let body = d.get("data").filter(|v| v.is_object()).cloned().unwrap_or(d);
    if body["active"].as_bool() != Some(true) {
        return Err("国际版活动未开启，交回 Python 的本地活跃推断".into());
    }
    let who = json!({"name": login.user_name, "id": login.user_id});
    let mut row = signin_status_from(&body, &who, base);
    row["product"] = json!("workbuddy-intl");
    row["name"] = json!("WorkBuddy 国际版");
    let now = chrono::Local::now();
    row["today"] = json!(now.format("%Y-%m-%d").to_string());
    row["hour"] = json!(now.format("%H").to_string().parse::<u32>().unwrap_or(0));
    row["minute"] = json!(now.format("%M").to_string().parse::<u32>().unwrap_or(0));
    Ok(row)
}

pub fn intl_signin_status() -> Result<Value, String> {
    intl_signin_status_at(None)
}

pub fn activity_claim_intl() -> Result<Value, String> {
    let login = crate::wbproxy::read_login("workbuddy-intl")?;
    if !wb_base(&login.domain).contains("workbuddy.ai") {
        return Err("国内版活跃地图走 CN 分支".into());
    }
    let cli = wb_cli_path(true).ok_or_else(|| "没找到 WorkBuddy 国际版命令行；打开客户端修复或手动发一句对话".to_string())?;
    let models = intl_models(&login)?;
    let dist = cli.parent().and_then(|p| p.parent()).map(|p| p.join("dist"));
    let mut last = String::new();
    for model in models {
        let mut cmd = std::process::Command::new("node");
        cmd.arg(&cli).args(["-p", "只回复两个字：收到", "--output-format", "json",
                            "--max-turns", "1", "--tools", "", "--model", &model]);
        cmd.current_dir(activity_dir(true))
            .env("CODEBUDDY_AUTH_TOKEN", &login.token)
            .env_remove("HTTP_PROXY").env_remove("HTTPS_PROXY")
            .env_remove("http_proxy").env_remove("https_proxy");
        if let Some(d) = &dist {
            if d.join("codebuddy-lite-wb.mjs").is_file() {
                cmd.env("CODEBUDDY_FORCE_LITE_WB_BUNDLE", "1");
            } else if d.join("codebuddy-headless.js").is_file() {
                cmd.env("CODEBUDDY_FORCE_HEADLESS_BUNDLE", "1");
            }
        }
        let (success, out, err) = crate::proc_timeout::run_with_timeout(cmd, std::time::Duration::from_secs(180))?;
        let text = String::from_utf8_lossy(&out);
        let errtxt = String::from_utf8_lossy(&err);
        if !success {
            last = format!("命令行返回失败：{}", format!("{errtxt}{text}").chars().take(160).collect::<String>());
            continue;
        }
        let row = activity_receipt_from(&text, &model, login.user_name.as_str());
        if row.get("error").is_none() { return Ok(row); }
        last = row["error"].as_str().unwrap_or("没跑成").to_string();
    }
    Err(last)
}

fn wb_num(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_i64().map(|x| x as f64))
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
}

fn local_date(ts: i64) -> String {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_opt(ts, 0)
        .single()
        .map(|t| t.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

fn arrive_text(ts: i64) -> String {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_opt(ts, 0)
        .single()
        .map(|t| t.format("%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

/// 纯函数：travel/status + records → 与 Python `ci_workbuddy_travel` 同形的状态行。
pub fn travel_status_from(status: &Value, records: &Value, today: &str, base: &str) -> Value {
    let state = status["state"].as_str().unwrap_or("");
    let daily_limit = status["daily_limit_reached"].as_bool().unwrap_or(false);
    let can_depart = state == "idle" && !daily_limit;
    let can_claim = state == "arrived";
    let reward = wb_num(&status["reward_credit"]).map(|v| {
        if v.fract() == 0.0 { json!(v as i64) } else { json!(v) }
    }).unwrap_or(Value::Null);
    let claimed_today = records["records"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r["claimed_at"].as_i64().or_else(|| r["claimed_at"].as_f64().map(|x| x as i64)))
        .any(|ts| local_date(ts) == today);
    let arrive = status["arrive_at"]
        .as_i64()
        .or_else(|| status["arrive_at"].as_f64().map(|x| x as i64))
        .map(arrive_text)
        .unwrap_or_default();
    let next_action = if can_claim {
        "claim"
    } else if can_depart {
        "depart"
    } else if state == "traveling" {
        "wait"
    } else if claimed_today {
        "done"
    } else {
        "wait"
    };
    let mut note = String::from("1~4 小时一趟、每天一趟；先派、到点再领");
    if !arrive.is_empty() && next_action == "wait" {
        note.push_str(&format!("（这一趟约 {arrive} 到）"));
    }
    if next_action == "claim" && claimed_today {
        note.push_str("。今天已领过一趟（领的可能是昨晚那趟），眼前这趟照领不误");
    }
    json!({
        "supported": true,
        "auto": true,
        "mode": "travel",
        "activity_on": true,
        "signed_today": claimed_today,
        "claimable": can_claim || can_depart,
        "reward": reward,
        "unit": "积分",
        "travel_state": state,
        "next_action": next_action,
        "arrive_at": arrive,
        "words": {
            "done": "今天已领取", "go": "今天可派可领",
            "depart": "派出", "wait": "等待中", "claim": "领取",
            "wait_badge": "猫猫在路上", "done_act": "今天已领完",
            "arrive_badge": "猫猫到了，待领取", "home_badge": "猫猫在家，可派出",
        },
        "note": note,
        "source": format!("{base}/activity/growth/buddy/travel/status"),
    })
}

fn wb_cn_get(path: &str, login: &crate::wbproxy::Cred) -> Result<Value, String> {
    let req = crate::proxy::http_agent()
        .get(&format!("{WB_CN_BASE}{path}"))
        .timeout(std::time::Duration::from_secs(30))
        .set("Accept", "application/json")
        .set("Content-Type", "application/json")
        .set("Authorization", &format!("Bearer {}", login.token))
        .set("User-Agent", UA)
        .set("Origin", WB_CN_BASE)
        .set("Referer", &format!("{WB_CN_BASE}/profile/growth-center"));
    let response = req.call().map_err(|e| format!("WorkBuddy 旅行猫请求失败：{e}"))?;
    let text = response
        .into_string()
        .map_err(|e| format!("WorkBuddy 旅行猫响应读取失败：{e}"))?;
    let d: Value = serde_json::from_str(&text).map_err(|e| format!("旅行猫响应不是 JSON：{e}"))?;
    if d.get("code").and_then(Value::as_i64) != Some(0) {
        return Err(format!(
            "服务端 code={} {}",
            d.get("code").map(Value::to_string).unwrap_or_else(|| "?".into()),
            d.get("msg").and_then(Value::as_str).unwrap_or("")
        ));
    }
    Ok(d.get("data").cloned().unwrap_or_else(|| json!({})))
}

fn wb_cn_post(path: &str, body: &Value, login: &crate::wbproxy::Cred) -> Result<Value, String> {
    let req = crate::proxy::http_agent()
        .post(&format!("{WB_CN_BASE}{path}"))
        .timeout(std::time::Duration::from_secs(30))
        .set("Accept", "application/json")
        .set("Content-Type", "application/json")
        .set("Authorization", &format!("Bearer {}", login.token))
        .set("User-Agent", UA)
        .set("Origin", WB_CN_BASE)
        .set("Referer", &format!("{WB_CN_BASE}/profile/growth-center"));
    let response = req.send_string(&body.to_string())
        .map_err(|e| format!("WorkBuddy 旅行猫请求失败：{e}"))?;
    let text = response.into_string().map_err(|e| format!("WorkBuddy 旅行猫响应读取失败：{e}"))?;
    let d: Value = serde_json::from_str(&text).map_err(|e| format!("旅行猫响应不是 JSON：{e}"))?;
    if d.get("code").and_then(Value::as_i64) != Some(0) {
        return Err(format!("服务端 code={} {}",
            d.get("code").map(Value::to_string).unwrap_or_else(|| "?".into()),
            d.get("msg").and_then(Value::as_str).unwrap_or("")));
    }
    Ok(d.get("data").cloned().unwrap_or_else(|| json!({})))
}

fn pick_location(cfg: &Value) -> Option<Value> {
    let mut locs = cfg["locations"].as_array().cloned().unwrap_or_default();
    locs.sort_by(|a, b| {
        let ar = a["reward_credit_max"].as_f64().unwrap_or(0.0);
        let br = b["reward_credit_max"].as_f64().unwrap_or(0.0);
        br.partial_cmp(&ar).unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                a["duration_hours_min"].as_f64().unwrap_or(0.0)
                    .partial_cmp(&b["duration_hours_min"].as_f64().unwrap_or(0.0))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });
    locs.into_iter().next()
}

/// 纯函数：daily-checkin 响应 → Python `ci_workbuddy(claim=True)` 同形。
pub fn claim_outcome_from(d: &Value) -> Value {
    let b = d.get("data").filter(|v| v.is_object()).unwrap_or(d);
    let code = d.get("code");
    let msg = b.get("message").or_else(|| b.get("msg"))
        .or_else(|| d.get("message")).or_else(|| d.get("msg"))
        .and_then(Value::as_str).unwrap_or("");
    let already = msg.contains("已签") || msg.contains("已领") || msg.to_ascii_lowercase().contains("already");
    let ok = matches!(code.and_then(Value::as_i64), Some(0) | Some(200) | None)
        && b["success"].as_bool() != Some(false) && !already;
    json!({
        "claimed": ok, "already": already,
        "message": if msg.is_empty() { if ok { "领取成功" } else { "没领成" } } else { msg },
        "credit": b.get("credit").or_else(|| b.get("today_credit")).or_else(|| b.get("todayCredit")).cloned().unwrap_or(Value::Null),
        "streak": b.get("streak_days").or_else(|| b.get("streakDays")).cloned().unwrap_or(Value::Null),
        "rewards": b.get("rewards").or_else(|| b.get("reward")).cloned().unwrap_or(Value::Null),
    })
}

/// 国内版主签到 claim；失败由调用方回退 Python。
pub fn claim_at() -> Result<Value, String> { claim_with(None) }

/// 账号级领取：使用铺出来的该账号 auth 文件，不碰默认登录态。
pub fn claim_at_file(auth_file: &Path) -> Result<Value, String> {
    claim_with(Some(auth_file))
}

fn claim_with(auth_file: Option<&Path>) -> Result<Value, String> {
    let login = match auth_file {
        Some(p) => crate::wbproxy::read_login_file("workbuddy", p)?,
        None => crate::wbproxy::read_login("workbuddy")?,
    };
    let base = wb_base(&login.domain);
    if base.contains("workbuddy.ai") {
        return Err("国际版签到领取交回 Python".into());
    }
    let response = crate::proxy::http_agent()
        .post(&format!("{base}/v2/billing/meter/daily-checkin"))
        .timeout(std::time::Duration::from_secs(30))
        .set("Accept", "application/json")
        .set("Content-Type", "application/json")
        .set("Authorization", &format!("Bearer {}", login.token))
        .set("User-Agent", UA)
        .set("X-User-Id", &login.user_id)
        .send_string("{}")
        .map_err(|e| format!("WorkBuddy 领取请求失败：{e}"))?;
    let text = response.into_string().map_err(|e| format!("WorkBuddy 领取读取失败：{e}"))?;
    let d: Value = serde_json::from_str(&text).map_err(|e| format!("WorkBuddy 领取不是 JSON：{e}"))?;
    Ok(claim_outcome_from(&d))
}

/// 旅行猫 claim / depart；与 Python `ci_workbuddy_travel(claim=True)` 同形。
pub fn travel_action() -> Result<Value, String> {
    let login = crate::wbproxy::read_login("workbuddy")?;
    if wb_base(&login.domain).contains("workbuddy.ai") {
        return Err("国际版旅行猫交回 Python".into());
    }
    let st = wb_cn_get("/activity/growth/buddy/travel/status", &login)?;
    let rec = wb_cn_get("/activity/growth/buddy/travel/records?page=1&limit=8", &login);
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let claimed_today = rec.ok().map(|r| {
        r["records"].as_array().into_iter().flatten()
            .filter_map(|x| x["claimed_at"].as_i64())
            .any(|ts| local_date(ts) == today)
    }).unwrap_or(false);
    let state = st["state"].as_str().unwrap_or("");
    let daily = st["daily_limit_reached"].as_bool().unwrap_or(false);
    let reward = st["reward_credit"].clone();
    if state == "arrived" {
        wb_cn_post("/activity/growth/buddy/travel/claim", &json!({}), &login)?;
        return Ok(json!({
            "claimed": true,
            "message": format!("已领取这一趟的旅行奖励（{} 积分）", reward.as_f64().unwrap_or(0.0)),
            "credit": reward,
            "next_action": if daily { "done" } else { "depart" },
        }));
    }
    if state == "idle" && !daily {
        let cfg = wb_cn_get("/activity/growth/buddy/travel/config", &login)?;
        let pick = pick_location(&cfg).ok_or_else(|| "旅行配置里一个地点都没有".to_string())?;
        wb_cn_post("/activity/growth/buddy/travel/depart",
                   &json!({"location_id": pick["id"]}), &login)?;
        return Ok(json!({
            "claimed": false, "settling": true, "credit": null, "next_action": "wait",
            "message": format!("已派去{}，约 {}~{} 小时到；到了这一行会变成「领取」",
                pick["name"].as_str().unwrap_or(""),
                pick["duration_hours_min"].as_f64().unwrap_or(0.0),
                pick["duration_hours_max"].as_f64().unwrap_or(0.0)),
        }));
    }
    if claimed_today && state != "traveling" {
        return Ok(json!({"claimed": false, "already": true, "next_action": "done",
                         "message": "今天这一趟已经领过了"}));
    }
    Ok(json!({"claimed": false, "settling": true, "next_action": "wait",
              "message": format!("猫猫还在路上（状态 {state}），到点再领")}))
}

/// 只读 WorkBuddy 旅行猫状态；claim/depart 仍走 Python。
pub fn travel_status() -> Result<Value, String> {
    let login = crate::wbproxy::read_login("workbuddy")?;
    if wb_base(&login.domain).contains("workbuddy.ai") {
        return Err("国际版旅行猫交回 Python".into());
    }
    let status = wb_cn_get("/activity/growth/buddy/travel/status", &login)?;
    let records = wb_cn_get("/activity/growth/buddy/travel/records?page=1&limit=8", &login)?;
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let mut row = travel_status_from(&status, &records, &today, WB_CN_BASE);
    row["product"] = json!("workbuddy-travel");
    row["name"] = json!("WorkBuddy 旅行猫");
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
    fn intl_free_models_keep_only_zero_price_chat_models() {
        let cfg = json!({"data": {"models": [
            {"id": "paid-model", "credits": "1.00"},
            {"id": "image-gen", "credits": "0"},
            {"id": "deepseek-v4.1-flash", "credits": "x0.00"},
            {"id": "hy3", "credits": "0.00 credits"}
        ]}});
        assert_eq!(intl_models_from(&cfg), vec!["hy3", "deepseek-v4.1-flash"]);
    }

    #[test]
    fn activity_receipt_parses_success_and_failure() {
        let ok = activity_receipt_from(
            r#"[{"type":"result","subtype":"success","is_error":false,"usage":{"input_tokens":10,"output_tokens":2}}]"#,
            "step-5-preview", "WorkBuddy 测试号");
        assert_eq!(ok["claimed"], true);
        assert_eq!(ok["tokens"], 12);
        assert_eq!(ok["model"], "step-5-preview");
        let bad = activity_receipt_from(r#"[{"type":"result","subtype":"error","is_error":true}]"#, "hy3", "");
        assert!(bad["error"].as_str().unwrap().contains("没跑成"));
    }

    #[test]
    fn signin_claim_outcome_matches_python() {
        let ok = claim_outcome_from(&json!({"code": 0, "data": {"success": true, "credit": 30, "streak_days": 4}}));
        assert_eq!(ok["claimed"], true);
        assert_eq!(ok["credit"], 30);
        let already = claim_outcome_from(&json!({"code": 400, "data": {"msg": "今天已签到，请明天再来"}}));
        assert_eq!(already["already"], true);
        assert_eq!(already["claimed"], false);
    }

    #[test]
    fn signin_status_matches_python_fixture() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("tests")
            .join("fixtures")
            .join("workbuddy-signin-parity.json");
        let f: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read fixture"))
                .expect("fixture json");
        let got = signin_status_from(
            &f["raw"],
            &json!({"name": "WorkBuddy 账号", "id": "uid-1"}),
            WB_CN_BASE,
        );
        assert_eq!(got, f["expected"], "Rust WorkBuddy 签到状态必须与 Python 逐字段一致");
    }

    #[test]
    fn travel_status_matches_python_fixture() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("tests")
            .join("fixtures")
            .join("workbuddy-travel-parity.json");
        let f: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read fixture"))
                .expect("fixture json");
        let got = travel_status_from(&f["status"], &f["records"], "2099-01-01", WB_CN_BASE);
        assert_eq!(got, f["expected"], "Rust 旅行猫状态必须与 Python 逐字段一致");
    }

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
    fn workbuddy_signin_real_readonly() {
        match signin_status() {
            Ok(row) => println!(
                "WB_SIGNIN_RUST {}",
                serde_json::to_string(&json!({
                    "signed_today": row["signed_today"],
                    "claimable": row["claimable"],
                    "streak": row["streak"],
                    "reward": row["reward"],
                    "source": row["source"],
                }))
                .unwrap()
            ),
            Err(e) => println!("WB_SIGNIN_RUST_ERR {e}"),
        }
    }

    #[test]
    #[ignore]
    #[cfg(windows)]
    fn workbuddy_travel_real_readonly() {
        match travel_status() {
            Ok(row) => println!(
                "WB_TRAVEL_RUST {}",
                serde_json::to_string(&json!({
                    "signed_today": row["signed_today"],
                    "claimable": row["claimable"],
                    "travel_state": row["travel_state"],
                    "next_action": row["next_action"],
                    "arrive_at": row["arrive_at"],
                    "reward": row["reward"],
                    "source": row["source"],
                }))
                .unwrap()
            ),
            Err(e) => println!("WB_TRAVEL_RUST_ERR {e}"),
        }
    }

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
