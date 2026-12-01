//! 反代用量账本：把网关自己记下的每笔调用折成「按 Agent、按日」的 token 用量。
//!
//! 为什么要有它：TRAE CN / 妙手这类客户端**自己不保存带 token 的会话记录**
//! （TRAE 的 `ModularData/ai-agent/database.db` 是加密库，妙手日志里没有用量），
//! 但当它们经驾驶舱反代出模型时，`gateway_cost::record` 已经把上游返回的 usage
//! 逐笔写进 `gateway-usage.jsonl`，并且 `model` 字段是 `owner/裸模型名`——
//! 前缀就是上游归属。也就是说这些调用**本来就有账，只是没进用量统计页**。
//!
//! 边界要说清楚：账本只覆盖"经驾驶舱反代"的调用，不覆盖 Agent 客户端直连厂商
//! 的那部分。所以它是本地日志之外的**补充来源**，有本地记录的 Agent 上不重复计入。
use chrono::TimeZone;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader};

/// 上游组名 → 驾驶舱 app id。Trae CN 的上游组叫 `trae`，与 app id 不同名；
/// 其余（astudio / catpaw / qwenwork / zcode / qoder…）两边一致。
fn app_for_owner(owner: &str) -> &str {
    match owner {
        "trae" => "traework-cn",
        other => other,
    }
}

pub fn ledger_path() -> std::path::PathBuf {
    crate::registry::base_dir().join("gateway-usage.jsonl")
}

fn number(v: &Value) -> f64 {
    v.as_f64().filter(|n| n.is_finite() && *n >= 0.0).unwrap_or(0.0)
}

/// 每条调用一行记录，形状与 usage-local.py 聚合出的事件一致，
/// 这样 `usage_dashboard` 的去重/按日分桶逻辑可以原样复用。
///
/// 内存治理（2026-11-29 审计 #1 + 11-30 复核）：账本逐年只增，十万笔时整本物化
/// ~150-200MB Value。两处收敛：
/// 1. **流式桶化**——按 (app, 日, 5 分钟桶, 模型, 提供方) 聚合，解析完一行立刻
///    累加进桶、不保留逐笔。对看板的 5 分钟历史（history_bucket 就是 300s 桶）
///    与按日聚合**完全等价**，内存降到 O(桶数)（几十 KB~几 MB）。
/// 2. **窗口 31 天**——看板有「近 30 天/全部」视图，窗口必须覆盖 30 天（早先的
///    7.5 天窗口会把反代用量在 30 天视图里砍掉，属语义回退，已纠正）。
///    更早的行仍留在盘上（summary 的全量口径不受影响），盘上由 gateway_cost 的
///    16MB 裁剪兜底。
pub fn records() -> Vec<Value> {
    let Ok(file) = fs::File::open(ledger_path()) else { return Vec::new(); };
    let cutoff = chrono::Utc::now().timestamp() - (31 * 86400); // 31 天
    // (app, date, 5 分钟桶起点, model, provider) → [input, output, cache_read, cache_write, requests]
    let mut buckets: BTreeMap<(String, String, i64, String, String), [f64; 5]> = BTreeMap::new();
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        // 账本是追加写；进程被杀可能留下半行，坏行跳过即可，不能让整本失效。
        let Ok(call) = serde_json::from_str::<Value>(&line) else { continue; };
        // 先按时间窗筛，过期的行不物化成 Value
        let ts = call["ts"].as_i64().unwrap_or(0);
        if ts <= 0 || ts < cutoff {
            continue;
        }
        let model = call["model"].as_str().unwrap_or("");
        let Some((owner, bare)) = model.split_once('/') else { continue; };
        let owner = owner.trim();
        if owner.is_empty() || bare.trim().is_empty() {
            continue;
        }
        let Some(usage) = call["usage"].as_object() else { continue; };
        let input = number(&usage["input"]);
        let output = number(&usage["output"]);
        let cache_read = number(&usage["cache_read"]);
        let cache_write = number(&usage["cache_write"]);
        let tokens = input + output + cache_read + cache_write;
        if tokens <= 0.0 {
            continue;
        }
        let Some(stamp) = chrono::Local.timestamp_opt(ts, 0).single() else { continue; };
        // 5 分钟桶：与看板 history_bucket 的 300s 粒度一致，时间分布不丢
        let bucket5 = ts - ts.rem_euclid(300);
        let key = (
            app_for_owner(owner).to_string(),
            stamp.format("%Y-%m-%d").to_string(),
            bucket5,
            bare.trim().to_string(),
            owner.to_string(),
        );
        let acc = buckets.entry(key).or_insert([0.0; 5]);
        acc[0] += input;
        acc[1] += output;
        acc[2] += cache_read;
        acc[3] += cache_write;
        acc[4] += 1.0;
    }
    buckets
        .into_iter()
        .map(|((app, date, bucket5, model, provider), acc)| {
            let tokens = acc[0] + acc[1] + acc[2] + acc[3];
            json!({
                // 桶键即唯一 id（原为行号）——看板去重键 (app, session, id) 仍唯一
                "id": format!("gateway-{app}-{date}-{bucket5}-{model}-{provider}"),
                "session": format!("gateway-{date}"),
                "date": date,
                // 桶起点时刻：与逐笔 ts 在 5 分钟历史里落同一桶
                "timestamp": bucket5 as f64,
                "model": model,
                "provider": provider,
                "app_id": app,
                "tokens": tokens,
                // 反代拿到的是上游自己回报的 usage，不是按文本估的。
                "exact_tokens": tokens,
                "estimated_tokens": 0.0,
                "input_tokens": acc[0],
                "output_tokens": acc[1],
                "cached_tokens": acc[2] + acc[3],
                "requests": acc[4],
            })
        })
        .collect()
}

/// 按 app 分组的原始记录。没有账目的 app 不出现在结果里。
pub fn by_app() -> BTreeMap<String, Vec<Value>> {
    let mut out: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for record in records() {
        let app = record["app_id"].as_str().unwrap_or("").to_string();
        if app.is_empty() {
            continue;
        }
        out.entry(app).or_default().push(record);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test] fn trae_owner_maps_to_cn_app_id() {
        assert_eq!(app_for_owner("trae"), "traework-cn");
        assert_eq!(app_for_owner("astudio"), "astudio");
        assert_eq!(app_for_owner("catpaw"), "catpaw");
    }
}
