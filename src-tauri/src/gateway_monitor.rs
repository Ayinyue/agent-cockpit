//! Lightweight, process-local gateway request telemetry.
//!
//! This deliberately does not scan histories or touch usage_dashboard: the
//! state command reads only current/recent proxy requests so it stays cheap on
//! the startup and 4-second polling paths.

use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

const RECENT_LIMIT: usize = 500;
const ACTIVE_LIMIT: usize = 128;
static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[derive(Clone)]
struct Entry {
    id: u64,
    model: String,
    started_at: f64,
    start: Instant,
    first_content_ms: Option<f64>,
    translated: bool,
}

#[derive(Default)]
struct Store {
    active: BTreeMap<u64, Entry>,
    recent: VecDeque<Value>,
    omitted: u64,
}

impl Store {
    fn clear_finished(&mut self) -> usize {
        let removed = self.recent.len() + self.omitted as usize;
        self.recent.clear();
        self.omitted = 0;
        removed
    }
}

fn store() -> &'static Mutex<Store> {
    static STORE: OnceLock<Mutex<Store>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(Store::default()))
}

fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

impl Entry {
    fn row(&self, duration_ms: f64, status: Option<u16>, outcome: &str, output: Option<u64>) -> Value {
        let (owner, model) = self.model.split_once('/').unwrap_or(("", self.model.as_str()));
        let generation = self.first_content_ms.filter(|first| duration_ms > *first)
            .map(|first| duration_ms - first);
        let tps = |tokens: u64, ms: f64| {
            (ms > 0.0).then_some(tokens as f64 * 1000.0 / ms)
        };
        json!({
            "id": self.id,
            "provider": owner,
            "model": model,
            "app_id": if owner == "trae" { "traework-cn" } else { owner },
            "started_at": self.started_at,
            "source_verified": !self.translated,
            "duration_ms": duration_ms,
            "first_content_ms": self.first_content_ms,
            "status_code": status,
            "outcome": outcome,
            "output_tokens": output,
            "output_tokens_per_second": output.zip(generation).and_then(|(n, ms)| tps(n, ms)),
            "end_to_end_tokens_per_second": output.and_then(|n| tps(n, duration_ms)),
        })
    }
}

/// One request being observed. Dropping an unfinished request records it as
/// interrupted, matching the proxy's normal return/panic paths.
pub struct Observation {
    entry: Option<Entry>,
}

impl Observation {
    pub fn begin(model: &str) -> Option<Self> {
        let model = model.trim();
        if model.is_empty() {
            return None;
        }
        let mut state = store().lock().ok()?;
        if state.active.len() >= ACTIVE_LIMIT {
            state.omitted += 1;
            return None;
        }
        let entry = Entry {
            id: NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            model: model.chars().take(256).collect(),
            started_at: now_secs(),
            start: Instant::now(),
            first_content_ms: None,
            translated: false,
        };
        state.active.insert(entry.id, entry.clone());
        Some(Self { entry: Some(entry) })
    }

    pub fn translated(&mut self) {
        if let Some(entry) = self.entry.as_mut() {
            entry.translated = true;
            if let Ok(mut state) = store().lock() {
                state.active.insert(entry.id, entry.clone());
            }
        }
    }

    pub fn first_content(&mut self) {
        let Some(entry) = self.entry.as_mut() else { return };
        if entry.first_content_ms.is_some() {
            return;
        }
        entry.first_content_ms = Some(entry.start.elapsed().as_secs_f64() * 1000.0);
        if let Ok(mut state) = store().lock() {
            state.active.insert(entry.id, entry.clone());
        }
    }

    pub fn finish(mut self, status: Option<u16>, outcome: &str, output: Option<u64>) {
        let Some(entry) = self.entry.take() else { return };
        if let Ok(mut state) = store().lock() {
            state.active.remove(&entry.id);
            state.recent.push_front(entry.row(entry.start.elapsed().as_secs_f64() * 1000.0, status, outcome, output));
            while state.recent.len() > RECENT_LIMIT {
                state.recent.pop_back();
            }
        }
    }
}

impl Drop for Observation {
    fn drop(&mut self) {
        if let Some(entry) = self.entry.take() {
            if let Ok(mut state) = store().lock() {
                state.active.remove(&entry.id);
                state.recent.push_front(entry.row(entry.start.elapsed().as_secs_f64() * 1000.0, None, "interrupted", None));
                while state.recent.len() > RECENT_LIMIT {
                    state.recent.pop_back();
                }
            }
        }
    }
}

/// First generated content includes reasoning/tool arguments; HTTP headers,
/// heartbeats and usage-only frames are excluded. Whitespace-only deltas do not
/// count — otherwise a keep-alive frame would fake the first-token latency.
pub fn has_content(v: &Value) -> bool {
    let nonempty = |s: &Value| s.as_str().is_some_and(|s| !s.trim().is_empty());
    if matches!(v["type"].as_str(), Some("response.output_text.delta" | "response.reasoning_text.delta" | "response.reasoning_summary_text.delta" | "response.function_call_arguments.delta")) {
        return nonempty(&v["delta"]);
    }
    if v["type"] == "content_block_delta" {
        return ["text", "thinking", "partial_json"].iter().any(|key| nonempty(&v["delta"][*key]));
    }
    if v["type"] == "content_block_start" {
        return nonempty(&v["content_block"]["text"]);
    }
    if v["choices"].as_array().is_some_and(|rows| rows.iter().any(|row| {
        ["content", "reasoning_content", "reasoning"].iter().any(|key| nonempty(&row["delta"][*key]))
            || row["delta"]["tool_calls"].as_array().is_some_and(|calls| calls.iter().any(|call| nonempty(&call["function"]["arguments"])))
    })) {
        return true;
    }
    v["candidates"].as_array().is_some_and(|rows| rows.iter().any(|row|
        row["content"]["parts"].as_array().is_some_and(|parts| parts.iter().any(|part| nonempty(&part["text"]) || part["functionCall"].is_object()))))
}

fn summary(recent: &VecDeque<Value>) -> Value {
    let mut durations: Vec<f64> = recent.iter()
        .filter_map(|r| r["duration_ms"].as_f64())
        .collect();
    durations.sort_by(f64::total_cmp);
    let completed = recent.iter().filter(|r| r["outcome"] == "completed").count();
    let failed = recent.iter().filter(|r| r["outcome"] == "failed").count();
    let interrupted = recent.iter().filter(|r| r["outcome"] == "interrupted").count();
    let outputs: Vec<f64> = recent.iter()
        .filter_map(|r| r["output_tokens_per_second"].as_f64())
        .collect();
    let p95 = durations.get(((durations.len() as f64 * 0.95).ceil() as usize).saturating_sub(1)).copied();
    json!({
        "completed": completed,
        "failed": failed,
        "interrupted": interrupted,
        "success_rate": (completed + failed > 0).then(|| completed as f64 * 100.0 / (completed + failed) as f64),
        "average_duration_ms": (!durations.is_empty()).then(|| durations.iter().sum::<f64>() / durations.len() as f64),
        "p95_duration_ms": p95,
        "average_output_tokens_per_second": (!outputs.is_empty()).then(|| outputs.iter().sum::<f64>() / outputs.len() as f64),
    })
}

/// Clear completed/interrupted rows without touching in-flight observations.
pub fn clear_finished() -> usize {
    store().lock().map(|mut state| state.clear_finished()).unwrap_or(0)
}

/// Current request telemetry. Never scans histories or performs network I/O.
pub fn snapshot() -> Value {
    let Ok(state) = store().lock() else {
        return json!({"available": false, "reason": "请求监测暂不可用", "active": [], "recent": []});
    };
    let active: Vec<Value> = state.active.values().rev().map(|entry|
        entry.row(entry.start.elapsed().as_secs_f64() * 1000.0, None, "in_progress", None)
    ).collect();
    let recent: Vec<Value> = state.recent.iter().cloned().collect();
    json!({
        "scope": "gateway",
        "summary": summary(&state.recent),
        "available": true,
        "sampled_at": now_secs(),
        "generated_at": now_secs(),
        "active": active,
        "recent": recent,
        "retention_limit": RECENT_LIMIT,
        "omitted": state.omitted,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observation_finishes_with_duration_and_output() {
        let observation = Observation::begin("openai/test").unwrap();
        observation.finish(Some(200), "completed", Some(20));
        let snap = snapshot();
        let row = snap["recent"].as_array().unwrap().iter().find(|row| row["model"] == "test").unwrap();
        assert_eq!(row["outcome"], "completed");
        assert_eq!(row["status_code"], 200);
        assert_eq!(row["output_tokens"], 20);
        assert!(row["duration_ms"].as_f64().is_some());
    }

    #[test]
    fn summary_reports_success_rate_p95_and_average_output_rate() {
        let rows = VecDeque::from(vec![
            json!({"outcome":"completed","duration_ms":100.0,"output_tokens_per_second":10.0}),
            json!({"outcome":"completed","duration_ms":300.0,"output_tokens_per_second":30.0}),
            json!({"outcome":"interrupted","duration_ms":null}),
        ]);
        let s = summary(&rows);
        assert_eq!(s["completed"], 2);
        assert_eq!(s["interrupted"], 1);
        assert_eq!(s["success_rate"], 100.0);
        assert_eq!(s["p95_duration_ms"], 300.0);
        assert_eq!(s["average_duration_ms"], 200.0);
        assert_eq!(s["average_output_tokens_per_second"], 20.0);
    }

    #[test]
    fn summary_without_completed_or_failed_requests_keeps_rates_unknown() {
        let rows = VecDeque::from(vec![json!({"outcome":"interrupted","duration_ms":null})]);
        let s = summary(&rows);
        assert_eq!(s["completed"], 0);
        assert_eq!(s["failed"], 0);
        assert!(s["success_rate"].is_null());
        assert!(s["average_duration_ms"].is_null());
        assert!(s["p95_duration_ms"].is_null());
    }

    #[test]
    fn summary_counts_failures_in_success_rate_and_p95() {
        let rows = VecDeque::from(vec![
            json!({"outcome":"completed","duration_ms":100.0}),
            json!({"outcome":"failed","duration_ms":200.0}),
        ]);
        let s = summary(&rows);
        assert_eq!(s["completed"], 1);
        assert_eq!(s["failed"], 1);
        assert_eq!(s["success_rate"], 50.0);
        assert_eq!(s["p95_duration_ms"], 200.0);
    }

    #[test]
    fn clear_finished_removes_recent_and_omitted_only() {
        let mut state = Store::default();
        state.recent.push_back(json!({"id": 1}));
        state.omitted = 2;
        state.active.insert(7, Entry {
            id: 7, model: "active/model".into(), started_at: 0.0,
            start: Instant::now(), first_content_ms: None, translated: false,
        });
        assert_eq!(state.clear_finished(), 3);
        assert!(state.recent.is_empty());
        assert_eq!(state.omitted, 0);
        assert!(state.active.contains_key(&7), "clear must keep in-flight requests");
    }

    #[test]
    fn dropping_observation_marks_interrupted() {
        let observation = Observation::begin("test/drop").unwrap();
        drop(observation);
        let snap = snapshot();
        let row = snap["recent"].as_array().unwrap().iter().find(|row| row["model"] == "drop").unwrap();
        assert_eq!(row["outcome"], "interrupted");
    }

    #[test]
    fn first_content_ignores_blank_and_usage_frames_but_sees_every_protocol() {
        // 心跳/空白/仅 usage 的帧不算首内容。
        assert!(!has_content(&json!({"choices":[{"delta":{"content":""}}]})));
        assert!(!has_content(&json!({"choices":[{"delta":{"content":"   \n"}}]})));
        assert!(!has_content(&json!({"usage":{"prompt_tokens":3,"completion_tokens":0}})));
        assert!(!has_content(&json!({"type":"message_start","message":{"usage":{"input_tokens":3}}})));
        // OpenAI 兼容：正文、推理、工具参数都能证明上游已开始生成。
        assert!(has_content(&json!({"choices":[{"delta":{"content":"h"}}]})));
        assert!(has_content(&json!({"choices":[{"delta":{"reasoning":"think"}}]})));
        assert!(has_content(&json!({"choices":[{"delta":{"tool_calls":[{"function":{"arguments":"{\"a\""}}]}}]})));
        // Responses 事件流。
        assert!(has_content(&json!({"type":"response.output_text.delta","delta":"x"})));
        assert!(has_content(&json!({"type":"response.function_call_arguments.delta","delta":"{"})));
        // Anthropic 事件流。
        assert!(has_content(&json!({"type":"content_block_delta","delta":{"text":"x"}})));
        assert!(has_content(&json!({"type":"content_block_delta","delta":{"thinking":"x"}})));
        assert!(has_content(&json!({"type":"content_block_start","content_block":{"text":"x"}})));
        // Gemini 候选。
        assert!(has_content(&json!({"candidates":[{"content":{"parts":[{"text":"x"}]}}]})));
        assert!(has_content(&json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":"f","args":{}}}]}}]})));
        assert!(!has_content(&json!({"candidates":[{"content":{"parts":[{"text":"  "}]}}]})));
    }
}
