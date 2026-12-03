//! Read-only usage aggregation for local Agent histories.
//! Token totals, visible-text estimates and native vendor credits stay separate.
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

type CollectResult = Result<Option<Value>, String>;
static CACHE: OnceLock<Mutex<HashMap<String, (Instant, CollectResult)>>> = OnceLock::new();
static KEY_LOCKS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
static RUNTIME: Mutex<Option<(PathBuf, PathBuf)>> = Mutex::new(None);
// Official CPython 3.14.10 embeddable Windows x64 package, SHA-256
// 90905e64a840557d8c1bc4f5b74db3d7ee85e3ffb217611cac1c7813acea4159.
// The original distribution includes LICENSE.txt and third-party notices.
fn supported(app: &str) -> bool {
    matches!(app, "codex" | "chatgpt" | "claude" | "claude-code" | "qoder" | "qoder-cn"
        | "qoderwork" | "qwenwork" | "qwenworkcn" | "workbuddy" | "workbuddy-intl"
        | "codebuddy" | "codebuddy-cn" | "zcode" | "opencode" | "minimax"
        | "marvis" | "gemini" | "gemini-cli" | "dsh"
        // AStudio（讯飞）：每轮计费报告落在 state.sqlite 的 turn_billing_outbox，
        // 带厂商自己写的 model_usages，比按文本估算准。
        | "astudio")
}

/// Returns canonical source identity, daily buckets, models and timing samples.
/// Empty or unsupported profiles never fall back to another account's history.
pub fn collect(app_id: &str, data_dir: &str) -> Option<Value> {
    collect_with_error(app_id, data_dir).ok().flatten()
}

/// 带逐条记录的采集：只有用量看板的跨账号去重需要它。
/// 其余消费点（账号卡片 compute / 波形图 compute_trend）一律走不带记录的轻包——
/// 实测同一源整包 7.04 MB 里 6.96 MB 是 `_records`（98.9%），序列化 213 ms → 2.5 ms。
/// 带逐条记录的采集：只有用量看板的跨账号去重需要它。
/// 记录以紧凑 `Rec` 形式回传（不再是整包 JSON），采集链上也不再产生 98.9% 体积的 `_records`。
pub struct RecordPack {
    pub value: Value,
    pub recs: Vec<crate::usage_local::Rec>,
}

pub fn collect_with_records(app_id: &str, data_dir: &str) -> Result<Option<RecordPack>, String> {
    if !supported(app_id) || data_dir.trim().is_empty() { return Ok(None); }
    let path = Path::new(data_dir);
    match std::fs::metadata(path) {
        Ok(m) if m.is_dir() => (),
        Ok(_) => return Err("用量数据路径不是目录。".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("无法访问本地用量目录，请检查权限。".into()),
    }
    let path = path.canonicalize().map_err(|_| "无法解析本地用量目录。".to_string())?;
    // 整包不进 CACHE：它的体积就是被优化掉的那部分，缓存一份再返回一份是双倍峰值。
    collect_records(app_id, &path)
}

fn collect_records(app_id: &str, path: &Path) -> Result<Option<RecordPack>, String> {
    let cache_dir = crate::registry::base_dir().join("usage-cache-rust");
    let outcome = if app_id == "codex" || app_id == "chatgpt" {
        crate::usage_local::collect_codex(app_id, path, Some(&cache_dir))
    } else if crate::usage_local::is_messages_app(app_id) {
        crate::usage_local::collect_messages(app_id, path, Some(&cache_dir))
    } else if crate::usage_local::is_other_app(app_id) {
        crate::usage_local::collect_other(app_id, path, Some(&cache_dir))
    } else {
        return Err(format!("{app_id} 没有 Rust 用量解析器"));
    };
    outcome.map(|found| found.map(|c| RecordPack { value: c.value, recs: c.recs }))
}

/// 清掉某个源的整包缓存。看板把 `_records` 就地折叠成紧凑记录之后，CACHE 里那份
/// 原始结果（占整包 98.9%）就没有用了；不主动清的话它会被 `retain` 留到 600 秒——
/// 实测这正是采集后常驻下不来的主要部分。
pub fn evict_cached(app_id: &str, data_dir: &str, with_records: bool) {
    let Some(path) = std::fs::metadata(data_dir).ok()
        .and_then(|_| Path::new(data_dir).canonicalize().ok()) else { return };
    let key = format!("{}|{}|{}", app_id, path.to_string_lossy().to_lowercase(), with_records);
    if let Some(cache) = CACHE.get() {
        if let Ok(mut held) = cache.lock() {
            held.remove(&key);
        }
    }
}

/// Distinguish unavailable runtime, inaccessible data, timeout and empty history.
/// Diagnostic messages never expose paths, credentials or conversation text.
pub fn collect_with_error(app_id: &str, data_dir: &str) -> CollectResult {
    collect_inner(app_id, data_dir, false)
}

/// `with_records` 必须进缓存键：轻包与全包是两种不同的返回形态，
/// 共用一个键会让看板拿到没有 `_records` 的缓存，去重直接失效（静默错账）。
fn collect_inner(app_id: &str, data_dir: &str, with_records: bool) -> CollectResult {
    if !supported(app_id) || data_dir.trim().is_empty() { return Ok(None); }
    let path = Path::new(data_dir);
    match std::fs::metadata(path) {
        Ok(m) if m.is_dir() => (),
        Ok(_) => return Err("用量数据路径不是目录。".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("无法访问本地用量目录，请检查权限。".into()),
    }
    let path = path.canonicalize().map_err(|_| "无法解析本地用量目录。".to_string())?;
    let key = format!("{}|{}|{}", app_id, path.to_string_lossy().to_lowercase(), with_records);
    let fetch = || {
        let cache_dir = crate::registry::base_dir().join("usage-cache-rust");
        let outcome = if app_id == "codex" || app_id == "chatgpt" {
            crate::usage_local::collect_codex(app_id, &path, Some(&cache_dir))
        } else if crate::usage_local::is_messages_app(app_id) {
            crate::usage_local::collect_messages(app_id, &path, Some(&cache_dir))
        } else if crate::usage_local::is_other_app(app_id) {
            crate::usage_local::collect_other(app_id, &path, Some(&cache_dir))
        } else {
            return Err(format!("{app_id} 没有 Rust 用量解析器"));
        };
        outcome.map(|v| v.map(|c| c.value))
    };
    // 带逐条记录的整包极大（最大源瞬时 ~500MB+）。`cached_source` 会把它克隆一份进表、
    // 再把原件返回，等于同一时刻两份整包；而看板对每个账号只取一次，15 秒缓存省不下什么。
    // 所以整包路径绕开整包缓存（文件级的 SQLite 增量缓存仍在 collect_* 内部生效）。
    if with_records { return fetch(); }
    cached_source(key, fetch)
}

fn cached_source(key: String, fetch: impl FnOnce() -> CollectResult) -> CollectResult {
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    // Serialize repeated requests for the same source without blocking unrelated sources.
    let flight = {
        let locks = KEY_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
        let mut held = locks.lock().unwrap_or_else(|e| e.into_inner());
        held.entry(key.clone()).or_insert_with(|| Arc::new(Mutex::new(()))).clone()
    };
    let _flight = flight.lock().unwrap_or_else(|e| e.into_inner());
    {
        let held = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, value)) = held.get(&key) {
            if at.elapsed() < Duration::from_secs(15) { return value.clone(); }
        }
    }
    let value = fetch();
    {
        let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
        // 缓存只服务 15 秒内的重复请求，但这张表此前**只增不减**——每个源的聚合体
        // （大源几 MB）会被永久留住，跑得越久占用越高。顺手把十分钟内没人用的清掉。
        held.retain(|_, (at, _)| at.elapsed() < Duration::from_secs(600));
        held.insert(key, (Instant::now(), value.clone()));
    }
    value
}

/// Legacy summary used on account cards, derived from the same de-duplicated
/// events as the statistics page (cache reads are not added twice).
pub fn compute(app_id: &str, data_dir: &str) -> Option<Value> {
    summary_from(&collect(app_id, data_dir)?)
}

pub fn compute_trend(app_id: &str, data_dir: &str) -> Option<Value> {
    trend_from(collect(app_id, data_dir)?)
}

/// T1：账号卡片汇总视图（从 compute 抽出的纯函数）。total<=0 视为无用量（None≠0 契约）。
fn summary_from(value: &Value) -> Option<Value> {
    if value["total"].as_f64().unwrap_or(0.0) <= 0.0 { return None; }
    Some(json!({"input":value["input_tokens"],"output":value["output_tokens"],
        "cached":value["cached_tokens"],"reasoning":0,"total":value["total"],
        "files":value["files"],"exact_tokens":value["exact_tokens"],
        "estimated_tokens":value["estimated_tokens"],"source":value["source"],
        "coverage":value["coverage"]}))
}

/// T1：按天序列视图（从 compute_trend 抽出的纯函数）。days 空返 None。
/// collect 已是轻包（不含 _records）；这里仍显式移除一次，
/// 保证即使上游改回全包也不会有逐条记录漏进前端。
fn trend_from(mut value: Value) -> Option<Value> {
    value["days"].as_array().filter(|days| !days.is_empty())?;
    value.as_object_mut()?.remove("_records");
    Some(value)
}

/// T1：后台相邻消费专用——一次采集派生汇总与按天序列两视图，省掉第二次 collect 的
/// 缓存克隆与重复包装。两视图独立判空：汇总为 None（total<=0）不吞掉可能非空的 trend，
/// 反之亦然，与旧双调用语义逐点一致。summary_from 借用、trend_from 取所有权，零额外克隆。
pub fn compute_pair(app_id: &str, data_dir: &str) -> (Option<Value>, Option<Value>) {
    match collect(app_id, data_dir) {
        Some(v) => (summary_from(&v), trend_from(v)),
        None => (None, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn independent_sources_do_not_hold_global_cache_lock() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(std::sync::Barrier::new(2));
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let mut handles = vec![];
        for index in 0..2 {
            let active = active.clone(); let peak = peak.clone(); let gate = gate.clone();
            handles.push(std::thread::spawn(move || {
                gate.wait();
                cached_source(format!("test-source-{stamp}-{index}"), || {
                    let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(current, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(500));
                    active.fetch_sub(1, Ordering::SeqCst);
                    Ok(None)
                }).unwrap()
            }));
        }
        for handle in handles { handle.join().unwrap(); }
        assert_eq!(peak.load(Ordering::SeqCst), 2, "separate sources can read concurrently");
    }

    #[test]
    fn simultaneous_same_source_is_fetched_only_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(std::sync::Barrier::new(2));
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let mut handles = vec![];
        for _ in 0..2 {
            let calls = calls.clone(); let gate = gate.clone();
            handles.push(std::thread::spawn(move || {
                gate.wait();
                cached_source(format!("test-same-source-{stamp}"), || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(100));
                    Ok(Some(json!({"total": 42})))
                }).unwrap()
            }));
        }
        for handle in handles { assert_eq!(handle.join().unwrap().unwrap()["total"], 42); }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    fn isolated_usage_profile() -> Option<tempfile::TempDir> {
        let thread = std::thread::current();
        let test = thread.name().expect("named test thread");
        if std::env::var("COCKPIT_USAGE_FIXTURE").as_deref() == Ok(test) {
            return Some(tempfile::tempdir().expect("create isolated profile"));
        }
        let root = tempfile::tempdir().expect("create isolated cockpit home");
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env("AGENT_COCKPIT_HOME", root.path())
            .env("COCKPIT_USAGE_FIXTURE", test)
            .status().unwrap();
        assert!(status.success(), "{test} failed in isolated cockpit home");
        // T17 后 codex 走 Rust 路径，缓存目录是 usage-cache-rust；python 回退路径仍写
        // usage-cache。两者任一在场即证明采集器用了隔离 home（而不是用户真实数据根）。
        assert!(root.path().join("usage-cache").is_dir() || root.path().join("usage-cache-rust").is_dir(),
            "collector must use the isolated home");
        None
    }

    #[test]
    fn parse_codex_token_count() {
        let Some(profile) = isolated_usage_profile() else { return };
        let dir = profile.path();
        let sessions = dir.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let f = sessions.join("rollout.jsonl");
        let mut lines = vec![
            r#"{"type":"session_meta","payload":{}}"#,
            r#"{"type":"event_msg","payload":{"type":"task_started"}}"#,
        ];
        // 两次 token_count：第二次是累计终值
        lines.push(
            r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":10,"output_tokens":20,"reasoning_output_tokens":5,"total_tokens":120}}}}"#,
        );
        lines.push(
            r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":200,"cached_input_tokens":20,"output_tokens":30,"reasoning_output_tokens":6,"total_tokens":230}}}}"#,
        );
        fs::write(&f, lines.join("\n")).unwrap();

        let v = compute("codex", dir.to_string_lossy().as_ref()).expect("应能聚合出用量");
        assert_eq!(v["total"].as_f64(), Some(230.0), "应取最后一次累计值");
        assert_eq!(v["input"].as_f64(), Some(200.0));
        assert_eq!(v["output"].as_f64(), Some(30.0));
        assert_eq!(v["files"].as_i64(), Some(1));

        // 非 codex（空目录）返回 None：claude 只在 projects/ 有日志时才给得出
        assert!(compute("marvis", dir.to_string_lossy().as_ref()).is_none());
    }

    #[test]
    fn trend_groups_by_local_day_and_sessions() {
        let Some(profile) = isolated_usage_profile() else { return };
        let dir = profile.path();
        let sessions = dir.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let f = sessions.join("rollout.jsonl");
        // 同一天两轮（增量 70 + 80），另一天一轮（增量 40）；
        // 2026-05-27T16:20:00Z 在北京时间已是 5-28，按本机时区归日
        let lines = [
            r#"{"type":"event_msg","timestamp":"2026-05-27T06:07:18.088Z","payload":{"type":"token_count","info":{"last_token_usage":{"total_tokens":70},"total_token_usage":{"total_tokens":70}}}}"#,
            r#"{"type":"event_msg","timestamp":"2026-05-27T07:00:00.000Z","payload":{"type":"token_count","info":{"last_token_usage":{"total_tokens":80},"total_token_usage":{"total_tokens":150}}}}"#,
            r#"{"type":"event_msg","timestamp":"2026-05-27T16:20:00.000Z","payload":{"type":"token_count","info":{"last_token_usage":{"total_tokens":40},"total_token_usage":{"total_tokens":40}}}}"#,
        ];
        fs::write(&f, lines.join("\n")).unwrap();
        let t = compute_trend("codex", dir.to_string_lossy().as_ref()).expect("应能聚出按天序列");
        assert_eq!(t["unit"], "tokens");
        assert_eq!(t["total"].as_f64(), Some(190.0));
        let days = t["days"].as_array().unwrap();
        assert_eq!(days.len(), 2, "跨时区那条要单独归一天");
        assert_eq!(days[0]["date"], "2026-05-27");
        assert_eq!(days[0]["credits"].as_f64(), Some(150.0));
        assert_eq!(days[0]["sessions"].as_i64(), Some(1), "场次按会话文件数，不按事件数");
        assert_eq!(days[1]["credits"].as_f64(), Some(40.0));
        assert_eq!(t["peak"].as_f64(), Some(150.0));
        assert_eq!(t["peak_date"], "2026-05-27");
        assert_eq!(t["source"], "本机 Codex 会话日志");
    }

    #[test]
    fn trend_reads_claude_projects_logs() {
        let Some(profile) = isolated_usage_profile() else { return };
        let dir = profile.path();
        let projs = dir.join("projects");
        fs::create_dir_all(&projs).unwrap();
        let f = projs.join("s1.jsonl");
        fs::write(
            &f,
            concat!(
                r#"{"type":"user","timestamp":"2026-10-01T02:00:00.000Z","message":{"role":"user"}}"#,
                "\n",
                r#"{"type":"assistant","timestamp":"2026-10-01T02:00:05.000Z","message":{"role":"assistant","usage":{"input_tokens":100,"output_tokens":20,"cache_read_input_tokens":30,"cache_creation_input_tokens":5}}}"#,
            ),
        ).unwrap();
        let t = compute_trend("claude", dir.to_string_lossy().as_ref()).expect("应能聚出按天序列");
        assert_eq!(t["total"].as_f64(), Some(155.0), "四种 usage 全计入");
        assert_eq!(t["days"][0]["sessions"].as_i64(), Some(1));
        assert_eq!(t["source"], "本机 Claude Code 会话日志");
        // 没日志的产物：整块不出现，不摆空图
        assert!(compute_trend("claude", dir.join("missing").to_string_lossy().as_ref()).is_none());
    }

    // ---------------- T1：compute_pair 单采集派生两视图 ----------------

    /// T1：同一 fixture 下 compute_pair 的两视图与 compute/compute_trend 输出逐字段相等。
    /// 变异探针：把 summary_from/trend_from 的字段挑错，本条即红。
    #[test]
    fn pair_matches_legacy_views() {
        let Some(profile) = isolated_usage_profile() else { return };
        let dir = profile.path();
        let sessions = dir.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let f = sessions.join("rollout.jsonl");
        fs::write(&f, concat!(
            r#"{"type":"session_meta","payload":{}}"#, "\n",
            r#"{"type":"event_msg","timestamp":"2026-05-27T06:07:18.088Z","payload":{"type":"token_count","info":{"last_token_usage":{"total_tokens":70},"total_token_usage":{"input_tokens":60,"cached_input_tokens":5,"output_tokens":10,"reasoning_output_tokens":2,"total_tokens":70}}}}"#, "\n",
            r#"{"type":"event_msg","timestamp":"2026-05-27T07:00:00.000Z","payload":{"type":"token_count","info":{"last_token_usage":{"total_tokens":80},"total_token_usage":{"input_tokens":130,"cached_input_tokens":10,"output_tokens":20,"reasoning_output_tokens":4,"total_tokens":150}}}}"#,
        )).unwrap();
        let d = dir.to_string_lossy();
        let (pu, pt) = compute_pair("codex", &d);
        let lu = compute("codex", &d);
        let lt = compute_trend("codex", &d);
        assert_eq!(pu, lu, "汇总视图必须与旧 compute 逐字段相等（T1 回退即红）");
        assert_eq!(pt, lt, "按天视图必须与旧 compute_trend 逐字段相等（T1 回退即红）");
        assert!(pu.is_some() && pt.is_some(), "有数据时两视图都应非空");
    }

    /// T1：两视图独立判空——total<=0 不吞掉可能非空的 trend，days 空不吞掉汇总。
    /// 直接对纯函数喂构造 Value（collect 对空聚合返 None，无法自然构造 total=0 整包）。
    /// 变异探针：把 compute_pair 改成「汇总 None 则 trend 也 None」，本条即红。
    #[test]
    fn pair_views_judge_none_independently() {
        // total=0 但 days 非空：汇总 None，trend 仍 Some
        let v = json!({"total":0,"input_tokens":0,"output_tokens":0,"cached_tokens":0,
            "files":1,"exact_tokens":0,"estimated_tokens":0,"source":"s","coverage":"c",
            "days":[{"date":"2026-05-27","credits":0,"sessions":1}]});
        assert!(summary_from(&v).is_none(), "total<=0 汇总应 None");
        assert!(trend_from(v.clone()).is_some(), "days 非空 trend 应 Some，不被汇总吞掉");
        // total>0 但 days 空：汇总 Some，trend None
        let v2 = json!({"total":100,"input_tokens":80,"output_tokens":20,"cached_tokens":0,
            "files":1,"exact_tokens":100,"estimated_tokens":0,"source":"s","coverage":"c","days":[]});
        assert!(summary_from(&v2).is_some(), "total>0 汇总应 Some");
        assert!(trend_from(v2).is_none(), "days 空 trend 应 None，不被汇总吞掉");
    }

    /// T1：trend_from 必须剔除 _records（防上游改回全包时逐条记录漏进前端）。
    /// 变异探针：删掉 remove("_records") 行，本条即红。
    #[test]
    fn pair_trend_never_leaks_records() {
        let v = json!({"total":100,"days":[{"date":"2026-05-27","credits":100,"sessions":1}],
            "_records":[{"tokens":100,"date":"2026-05-27"}]});
        let t = trend_from(v).expect("days 非空应 Some");
        assert!(t.get("_records").is_none(), "_records 必须被剔除（T1 回退即红）");
        assert!(t["days"].is_array(), "days 应保留");
    }

    /// T1：两视图是独立对象——改 summary 不影响 trend（所有权分离，防共享引用回归）。
    #[test]
    fn pair_views_are_independent_objects() {
        let v = json!({"total":100,"input_tokens":80,"output_tokens":20,"cached_tokens":0,
            "files":1,"exact_tokens":100,"estimated_tokens":0,"source":"s","coverage":"c",
            "days":[{"date":"2026-05-27","credits":100,"sessions":1}]});
        let mut s = summary_from(&v).unwrap();
        let t = trend_from(v).unwrap();
        s["total"] = json!(999); // 改汇总
        assert_eq!(t["total"].as_f64(), Some(100.0), "改 summary 不应影响 trend（所有权独立）");
    }
}
