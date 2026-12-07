//! Allowlisted request metadata projected from whole-machine local usage records.
//!
//! 数据源头是 `usage_dashboard` 采集器产出的紧凑 `Rec`：本地会话日志、请求库与
//! 反代账本。这里只在**采集轮**把 `Rec` 折成受限字段（id、来源、Agent、
//! provider/model、日期/时间、tokens、耗时、状态），不复制上游
//! `usage_machine_monitor` 的 `_records` 大包路径，也不输出消息体、路径或凭据。
//! IPC 读路径只克隆缓存好的帧，绝不触发整机扫描。

use crate::usage_local::Rec;
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// 每个来源保留的逐条记录上限（与上游一致）。
pub const PER_SOURCE: usize = 400;
/// 整机汇总保留的逐条记录上限。
pub const RETAINED: usize = 3000;

fn stamp(rec: &Rec) -> f64 {
    rec.timestamp.filter(|t| t.is_finite() && *t > 0.0).unwrap_or(0.0)
}

fn positive(value: f64) -> Option<f64> {
    (value.is_finite() && value > 0.0).then_some(value)
}

/// 来源标签可能来自日志/配置；去控制字符并截断，避免把任意内容带进 WebView。
fn label(value: &Value, fallback: &str) -> String {
    value.as_str().unwrap_or(fallback).chars().filter(|c| !c.is_control()).take(256).collect()
}

/// 取最新的 `limit` 条（缺时间戳的排在最后）。
fn latest(rows: &mut Vec<Value>, limit: usize) {
    rows.sort_by(|a, b| {
        let at = a["started_at"].as_f64().filter(|n| n.is_finite()).unwrap_or(0.0);
        let bt = b["started_at"].as_f64().filter(|n| n.is_finite()).unwrap_or(0.0);
        bt.total_cmp(&at)
    });
    rows.truncate(limit);
}

/// 一条 `Rec` → 允许字段的请求元数据。
/// 本地事件没有 HTTP 状态码与 outcome 字段：失败次数 >0 记 failed，其余记 recorded
/// （不冒充 completed）。计时只认记录里真实存在的 duration/ttft；估算事件没有
/// 实测 output，不参与速度计算。
fn normalize(rec: &Rec, source: &Value, now: f64) -> Value {
    let app = label(&source["app_id"], "unknown");
    let source_id = source["id"].as_str().unwrap_or("");
    let ledger = source_id.ends_with("|proxy-ledger");
    let exact = rec.metric("exact_tokens");
    let estimated = rec.metric("estimated_tokens");
    let requests = rec.metric("requests");
    let failed = rec.metric("failures") > 0.0;
    let outcome = if failed { "failed" } else { "recorded" };
    let usable = !failed;
    let duration = positive(rec.metric("duration_ms"));
    let first = positive(rec.metric("ttft_ms"));
    // 只有实测 usage 才给 input/output；估算事件的 output 是文本估计，不是计费字段。
    let output = (exact > 0.0).then(|| rec.metric("output_tokens"));
    let input = (exact > 0.0).then(|| rec.metric("input_tokens"));
    let generation = duration.zip(first)
        .filter(|(wall, first)| wall > first)
        .map(|(wall, first)| wall - first);
    let output_rate = usable.then_some(()).and(output).filter(|n| *n > 0.0)
        .zip(generation).map(|(tokens, ms)| tokens * 1000.0 / ms);
    let end_to_end = usable.then_some(()).and(output)
        .zip(duration).map(|(tokens, ms)| tokens * 1000.0 / ms);
    let started = rec.timestamp.filter(|t| t.is_finite() && *t > 0.0);
    json!({
        "id": rec.id,
        "app_id": app,
        "app_name": label(&source["app_name"], &app),
        "source_id": source_id,
        "source_name": label(&source["source"], "本机日志"),
        "instance_name": label(&source["instance_name"], "本机记录"),
        "channel": if ledger { "gateway_ledger" } else { "local" },
        "provider": label(&json!(rec.provider), "未记录供应商"),
        "model": label(&json!(rec.model), "未记录模型"),
        "started_at": started,
        "date": rec.date,
        "time_basis": if ledger { "gateway_bucket_start" } else { "log_record_time" },
        "duration_ms": duration,
        "first_content_ms": first,
        "input_tokens": input,
        "output_tokens": output,
        "exact_tokens": exact,
        "estimated_tokens": estimated,
        "requests": requests,
        "outcome": outcome,
        "status_code": Value::Null,
        "record_basis": if ledger { "gateway_ledger_bucket" } else { "usage_record" },
        "state_basis": "client_record",
        "phase_timing_compatible": true,
        "output_tokens_per_second": output_rate,
        "end_to_end_tokens_per_second": end_to_end,
        "sampled_at": now,
    })
}

/// 单个来源的整包记录 → 最新的 `PER_SOURCE` 条投影。
pub fn bounded(records: &[Rec], source: &Value, now: f64) -> Vec<Value> {
    let mut sorted: Vec<&Rec> = records.iter().collect();
    sorted.sort_by(|a, b| stamp(b).total_cmp(&stamp(a)));
    sorted.into_iter().take(PER_SOURCE).map(|rec| normalize(rec, source, now)).collect()
}

/// 借用形态（app 视图去重后的子集）→ 最新的 `PER_SOURCE` 条投影。
pub fn bounded_subset(records: &[&Rec], source: &Value, now: f64) -> Vec<Value> {
    let mut sorted = records.to_vec();
    sorted.sort_by(|a, b| stamp(b).total_cmp(&stamp(a)));
    sorted.into_iter().take(PER_SOURCE).map(|rec| normalize(rec, source, now)).collect()
}

/// 采集轮末尾：消费来源上的临时 `_monitor_*` 投影，拼出整机帧。
/// 与上游一致：`_monitor_source` 是来源自身记录，`_monitor_app` 是 app 内去重后的
/// 记录，`_monitor_global` 是跨来源去重后的记录；后两者只从可计入的来源汇总，
/// 避免同一个 Codex 共享档案被算两次。
pub fn from_sources(sources: &mut [Value], now: f64) -> Value {
    let mut global: Vec<Value> = Vec::new();
    let mut by_source: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut by_app: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut coverage = Vec::new();
    for source in sources.iter_mut() {
        let id = source["id"].as_str().unwrap_or("").to_string();
        let app = source["app_id"].as_str().unwrap_or("unknown").to_string();
        let take = |source: &mut Value, key: &str| -> Vec<Value> {
            source.as_object_mut().and_then(|o| o.remove(key)).and_then(|v| v.as_array().cloned()).unwrap_or_default()
        };
        let own = take(source, "_monitor_source");
        let scoped = take(source, "_monitor_app");
        let all = take(source, "_monitor_global");
        let readable = !own.is_empty();
        let ledger = id.ends_with("|proxy-ledger");
        let count_in_total = source["count_in_total"] != false;
        coverage.push(json!({
            "id": id,
            "app_id": app,
            "app_name": source["app_name"],
            "source_name": source["source"],
            "instance_name": source["instance_name"],
            "channel": if ledger { "gateway_ledger" } else { "local" },
            "status": source["status"],
            "count_in_total": count_in_total,
            "readable": readable,
            "retained_records": own.len(),
            "record_count": source["requests"],
            "timed_records": source["timing_samples"],
            "first_content_records": source["ttft_samples"],
            "unreadable_files": source["unreadable_files"],
            "reason": source.get("reason").or_else(|| source.get("coverage")),
            "sampled_at": now,
        }));
        by_source.insert(id, own);
        // 反代账本在已有本地记录时不进 app 视图，避免同一调用算两遍。
        if !ledger || count_in_total {
            by_app.entry(app).or_default().extend(scoped);
        }
        if count_in_total && source["status"] != "duplicate" {
            global.extend(all);
        }
    }
    for rows in by_app.values_mut() {
        latest(rows, RETAINED);
    }
    latest(&mut global, RETAINED);
    let (active, recent): (Vec<Value>, Vec<Value>) = global.into_iter()
        .partition(|row| row["outcome"] == "in_progress");
    json!({
        "scope": "machine",
        "available": true,
        "sampled_at": now,
        "generated_at": now,
        "active": active,
        "recent": recent,
        "by_source": by_source,
        "by_app": by_app,
        "coverage": coverage,
        "retention_limit": RETAINED,
        "per_source_limit": PER_SOURCE,
        "local_poll_seconds": 15,
    })
}

/// 还没采样过时的占位帧：承认不可用，不让界面把"没读到"当成零。
pub fn unavailable(reason: &str) -> Value {
    json!({
        "scope": "machine",
        "available": false,
        "active": [],
        "recent": [],
        "by_source": {},
        "by_app": {},
        "coverage": [],
        "reason": reason,
    })
}

/// 网关实时快照只作不重复相加的补充诊断，单独挂在 `gateway` 下。
pub fn with_gateway(mut machine: Value, gateway: Value, now: f64) -> Value {
    if !machine.is_object() {
        machine = unavailable("正在读取整机客户端日志与请求库");
    }
    machine["generated_at"] = json!(now);
    machine["gateway"] = gateway;
    machine
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(id: &str, app: &str) -> Value {
        json!({"id": id, "app_id": app, "app_name": "Test App", "source": "会话日志",
            "instance_name": "本机记录", "status": "ready", "requests": 2,
            "timing_samples": 1, "ttft_samples": 1})
    }

    fn record(pairs: &[(&str, f64)], timestamp: Option<f64>) -> Rec {
        let mut rec = Rec { id: "a".repeat(64), session: "session-must-not-leak".into(),
            date: "2026-12-08".into(), model: "model-x".into(), provider: "prov".into(),
            timestamp, ..Rec::default() };
        for (key, value) in pairs {
            if let Some(index) = crate::usage_local::METRICS.iter().position(|k| k == key) {
                rec.m[index] = *value;
            }
        }
        rec
    }

    fn keys(value: &Value) -> Vec<String> {
        value.as_object().unwrap().keys().cloned().collect()
    }

    #[test] fn projection_exports_only_allowed_metadata_and_sanitizes_labels() {
        let mut rec = record(&[("tokens", 120.0), ("exact_tokens", 120.0), ("output_tokens", 80.0),
            ("input_tokens", 40.0), ("requests", 1.0)], Some(100.0));
        rec.model = "model\u{0007}x".into();
        let row = normalize(&rec, &source("s|local", "dsh"), 101.0);
        for key in keys(&row) {
            assert!(!matches!(key.as_str(), "session" | "prompt" | "api_key" | "path"), "leaked field {key}");
        }
        assert_eq!(row["model"], "modelx", "control characters are stripped");
        assert!(!row.to_string().contains("session-must-not-leak"));
        assert_eq!(row["channel"], "local");
        assert_eq!(row["time_basis"], "log_record_time");
        assert_eq!(row["record_basis"], "usage_record");
    }

    #[test] fn failure_counter_is_failed_and_never_pretends_success() {
        let failed = normalize(&record(&[("exact_tokens", 100.0), ("output_tokens", 50.0),
            ("failures", 1.0)], Some(100.0)), &source("s|local", "dsh"), 101.0);
        assert_eq!(failed["outcome"], "failed");
        assert!(failed["output_tokens_per_second"].is_null());
        assert!(failed["end_to_end_tokens_per_second"].is_null());
        let recorded = normalize(&record(&[("exact_tokens", 100.0), ("output_tokens", 50.0)], Some(0.0)),
            &source("s|local", "dsh"), 101.0);
        assert_eq!(recorded["outcome"], "recorded");
        assert!(recorded["started_at"].is_null(), "non-positive timestamps stay unknown");
    }

    #[test] fn real_timing_and_zero_output_are_exported_and_estimates_are_not_speeds() {
        let row = normalize(&record(&[("exact_tokens", 100.0), ("output_tokens", 100.0),
            ("duration_ms", 3000.0), ("ttft_ms", 1000.0)], Some(100.0)), &source("s|local", "dsh"), 101.0);
        assert_eq!(row["output_tokens_per_second"], 50.0);
        assert!((row["end_to_end_tokens_per_second"].as_f64().unwrap() - 100.0 * 1000.0 / 3000.0).abs() < 1e-9);
        let zero = normalize(&record(&[("exact_tokens", 100.0), ("duration_ms", 1000.0)], Some(100.0)),
            &source("s|local", "dsh"), 101.0);
        assert_eq!(zero["output_tokens"], 0.0);
        assert_eq!(zero["end_to_end_tokens_per_second"], 0.0);
        let estimated = normalize(&record(&[("estimated_tokens", 90.0), ("duration_ms", 1000.0)], Some(100.0)),
            &source("s|local", "dsh"), 101.0);
        assert!(estimated["output_tokens"].is_null(), "estimated output is not a usage field");
        assert!(estimated["end_to_end_tokens_per_second"].is_null());
    }

    #[test] fn ledger_buckets_keep_request_counts_and_have_no_fake_timing() {
        let rec = record(&[("exact_tokens", 300.0), ("output_tokens", 100.0), ("requests", 3.0)], Some(300.0));
        let row = normalize(&rec, &source("trae|proxy-ledger", "traework-cn"), 301.0);
        assert_eq!(row["channel"], "gateway_ledger");
        assert_eq!(row["requests"], 3.0);
        assert_eq!(row["time_basis"], "gateway_bucket_start");
        assert!(row["duration_ms"].is_null());
        assert!(row["end_to_end_tokens_per_second"].is_null());
    }

    #[test] fn bounded_keeps_newest_per_source() {
        let records: Vec<Rec> = (0..PER_SOURCE + 5)
            .map(|i| record(&[("exact_tokens", 1.0)], Some(10.0 + i as f64))).collect();
        let rows = bounded(&records, &source("s|local", "dsh"), 1.0);
        assert_eq!(rows.len(), PER_SOURCE);
        assert_eq!(rows[0]["started_at"], (10 + PER_SOURCE + 4) as f64);
        assert_eq!(rows[PER_SOURCE - 1]["started_at"], (10 + 5) as f64);
    }

    #[test] fn frame_consumes_internal_rows_and_keeps_duplicates_out_of_totals() {
        let row = normalize(&record(&[("exact_tokens", 5.0)], Some(100.0)), &source("a|local", "a"), 101.0);
        let mut first = source("a|local", "a");
        first["_monitor_source"] = json!([row]);
        first["_monitor_app"] = json!([row]);
        first["_monitor_global"] = json!([row]);
        let mut copy = source("copy|local", "a");
        copy["status"] = json!("duplicate");
        copy["count_in_total"] = json!(false);
        copy["_monitor_source"] = json!([row]);
        copy["_monitor_app"] = json!([row]);
        copy["_monitor_global"] = json!([row]);
        let mut sources = vec![first, copy, json!({"id": "x|unavailable", "app_id": "x",
            "status": "unavailable", "reason": "没有可读取的按日期用量记录。", "count_in_total": false})];
        let frame = from_sources(&mut sources, 102.0);
        assert_eq!(frame["recent"].as_array().unwrap().len(), 1, "duplicate rows are not counted twice");
        assert_eq!(frame["coverage"].as_array().unwrap().len(), 3, "every source keeps a coverage row");
        assert_eq!(frame["by_source"]["copy|local"].as_array().unwrap().len(), 1, "own rows remain viewable");
        assert!(sources[0].get("_monitor_source").is_none());
        assert!(sources[0].get("_monitor_global").is_none());
        assert_eq!(frame["coverage"][2]["readable"], false);
        assert_eq!(frame["retention_limit"], RETAINED as u64);
    }

    #[test] fn app_view_and_global_are_bounded_independently() {
        let mut rows = Vec::new();
        for i in 0..RETAINED + 10 {
            rows.push(json!({"started_at": i as f64}));
        }
        let mut by_app = BTreeMap::new();
        by_app.insert("a".to_string(), rows.clone());
        let mut source = source("a|local", "a");
        source["_monitor_app"] = json!(rows);
        source["_monitor_global"] = json!(rows);
        source["_monitor_source"] = json!([]);
        let mut sources = vec![source];
        let frame = from_sources(&mut sources, 1.0);
        assert_eq!(frame["recent"].as_array().unwrap().len(), RETAINED);
        assert_eq!(frame["by_app"]["a"].as_array().unwrap().len(), RETAINED);
        assert_eq!(frame["recent"][0]["started_at"], (RETAINED + 9) as f64);
    }

    #[test] fn gateway_is_nested_and_unavailable_machine_frame_says_so() {
        let frame = with_gateway(Value::Null, json!({"available": true, "recent": [{"id": 1}]}), 5.0);
        assert_eq!(frame["scope"], "machine");
        assert_eq!(frame["available"], false);
        assert_eq!(frame["gateway"]["recent"].as_array().unwrap().len(), 1);
        assert_eq!(frame["generated_at"], 5.0);
        let machine = from_sources(&mut [], 1.0);
        assert_eq!(machine["available"], true);
        assert_eq!(machine["recent"].as_array().unwrap().len(), 0);
    }
}
