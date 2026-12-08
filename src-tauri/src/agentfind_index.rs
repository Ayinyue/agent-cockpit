// T20 AF-1/2/3：AgentFind 索引、源发现、搜索与 HTTP sidecar 均为 Rust；
// 本模块负责「源文件 → Parsed → index.sqlite」。

use rusqlite::{params, params_from_iter, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashSet};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub struct Source {
    pub sid: String,
    pub label: String,
    pub kind: String,
    pub roots: Vec<PathBuf>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RefreshStats {
    pub new: usize,
    pub updated: usize,
    pub skipped: usize,
    pub timed_out: usize,
    pub partial: usize,
    pub secs: f64,
}

/// 单文件解析上限。超过后跳过这个文件，下一次扫描再试，避免一个巨型归档
/// 把整轮 refresh 卡住；文件签名不写入，所以不会把超时结果当成完整索引。
pub const FILE_SCAN_BUDGET: Duration = Duration::from_secs(1);

/// 只能整文件解析的类型：没有按行续读能力，超时判定沿用原预算。
fn is_whole_file_kind(kind: &str) -> bool {
    matches!(kind, "opencode_db" | "trae_memory" | "copilot_db" | "gemini_db" | "dsh_jsonl_zst" | "astudio_rollout")
}

fn is_claude_like(kind: &str) -> bool {
    matches!(kind, "claude_jsonl" | "codex_jsonl")
}

/// 行式 jsonl 的单文件预算：基础 1 秒，体积每 8 MB 再加 1 秒，最多 10 秒。
/// 几百 MB 的 Qoder 归档以前每轮都在 1 秒内超时、从同一位置重试，等于永远不进索引；
/// 按体积放宽后每轮都能向前推进一段，直到读完。
fn file_budget_for(path: &Path, base: Duration) -> Duration {
    let len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    (base + Duration::from_secs(len / (8 * 1024 * 1024))).min(Duration::from_secs(10))
}

/// 整文件类的单文件预算：这类文件没有 offset 续读能力（zstd 归档 / SQLite 等），
/// 给多少时间都只能一次读完——预算不足就会每轮从头重试、永远进不了索引
/// （2026-12-08 首扫 17 个超时文件即此）。按体积放宽到 1 MB/s（压缩档
/// 按展开量估算 4×，即约 4 MB 未压缩字节每秒），最多 45 秒。
fn whole_file_budget_for(path: &Path, base: Duration) -> Duration {
    let len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    (base + Duration::from_secs(len / (1024 * 1024))).min(Duration::from_secs(45))
}

#[derive(Debug, Clone)]
pub struct ScanProgress {
    pub source_sid: String,
    pub source_label: String,
    pub source_root: PathBuf,
    pub source_index: usize,
    pub source_total: usize,
    pub file: PathBuf,
    pub file_index: usize,
    pub file_total: usize,
}

pub const SCHEMA: &str = r#"
create table if not exists meta(k text primary key, v text);
create table if not exists file(path text primary key, sig text, source text, offset integer not null default 0, done integer not null default 1, body_offset integer not null default 0, body_done integer not null default 0);
create table if not exists session(
  sid text primary key, source text, label text, title text, project text,
  project_name text, started real, ended real, day text, n_msg integer,
  models text, branch text, src_file text, artifacts text,
  auto integer not null default 0);
create table if not exists desktop_signal(sid text primary key, ts real not null, kind text not null, summary text, call_id text);
create index if not exists desktop_signal_ts on desktop_signal(ts);
create index if not exists session_day on session(day);
create virtual table if not exists msg_fts using fts5(
  body, sid unindexed, role unindexed, ts unindexed, day unindexed, seq unindexed,
  tokenize='trigram');
"#;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Message {
    pub ts: Option<f64>,
    pub role: String,
    pub text: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Signal {
    pub ts: f64,
    pub kind: String,
    pub summary: String,
    pub call_id: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Parsed {
    pub sid: String,
    pub source: String,
    pub label: String,
    pub src_file: String,
    pub project: String,
    pub title: String,
    pub started: Option<f64>,
    pub ended: Option<f64>,
    pub branch: String,
    pub models: BTreeSet<String>,
    pub messages: Vec<Message>,
    pub artifacts: BTreeSet<String>,
    pub auto: i64,
    pub signal: Option<Signal>,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub n_msg_hint: usize,
}

impl Parsed {
    fn new(sid: &str, source: &str, label: &str, path: &Path) -> Self {
        Self { sid: sid.into(), source: source.into(), label: label.into(),
            src_file: path.to_string_lossy().into_owned(), ..Default::default() }
    }

    fn add(&mut self, ts: Option<f64>, role: &str, text: &str) {
        let text = clean_text(text);
        if text.is_empty() { return; }
        if let Some(t) = ts {
            self.started = Some(self.started.map_or(t, |x| x.min(t)));
            self.ended = Some(self.ended.map_or(t, |x| x.max(t)));
        }
        let clipped: String = text.chars().take(20_000).collect();
        self.messages.push(Message { ts, role: role.into(), text: clipped });
    }

    fn finish(mut self) -> Self {
        if self.title.is_empty() {
            if let Some(m) = self.messages.iter().find(|m| m.role == "user") {
                let line = m.text.lines().map(str::trim).find(|s| !s.is_empty()).unwrap_or("");
                self.title = line.chars().take(160).collect();
            }
        }
        if !self.messages.iter().any(|m| m.role == "user" || m.role == "summary") {
            self.auto = 1;
        }
        self
    }
}

fn clean_text(s: &str) -> String {
    let s = s.replace("\r\n", "\n");
    let mut out = String::new();
    let mut blank = 0usize;
    for line in s.split('\n') {
        let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.is_empty() {
            blank += 1;
            if blank <= 1 && !out.is_empty() { out.push('\n'); }
        } else {
            blank = 0;
            if !out.is_empty() && !out.ends_with('\n') { out.push('\n'); }
            out.push_str(&line);
        }
    }
    out.trim().to_string()
}

pub fn to_epoch(v: &Value) -> Option<f64> {
    if let Some(n) = v.as_f64() {
        return Some(if n > 1e11 { n / 1000.0 } else { n });
    }
    let s = v.as_str()?.trim().replace('Z', "+00:00");
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f%:z", "%Y-%m-%dT%H:%M:%S%:z",
                "%Y-%m-%d %H:%M:%S", "%Y-%m-%d"] {
        if let Ok(t) = chrono::DateTime::parse_from_str(&s, fmt) {
            return Some(t.timestamp_millis() as f64 / 1000.0);
        }
    }
    chrono::NaiveDateTime::parse_from_str(&s, "%Y-%m-%d %H:%M:%S").ok().and_then(|t| {
        use chrono::TimeZone;
        chrono::Local.from_local_datetime(&t).single().map(|x| x.timestamp() as f64)
    })
}

fn day_of(ts: Option<f64>) -> String {
    use chrono::TimeZone;
    ts.and_then(|t| chrono::Local.timestamp_opt(t as i64, 0).single())
        .map(|t| t.format("%Y-%m-%d").to_string()).unwrap_or_default()
}

fn project_name(p: &str) -> String {
    Path::new(p).file_name().and_then(|s| s.to_str()).unwrap_or("").to_string()
}

pub fn ensure_schema(con: &Connection) -> Result<(), String> {
    con.execute_batch(SCHEMA).map_err(|e| format!("创建 AgentFind 索引 schema 失败：{e}"))?;
    let mut stmt = con.prepare("pragma table_info(file)").map_err(|e| e.to_string())?;
    let mut cols = std::collections::HashSet::new();
    if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) {
        for col in rows.flatten() { cols.insert(col); }
    }
    drop(stmt);
    if !cols.contains("offset") { con.execute("alter table file add column offset integer not null default 0", []).map_err(|e| e.to_string())?; }
    if !cols.contains("done") { con.execute("alter table file add column done integer not null default 1", []).map_err(|e| e.to_string())?; }
    if !cols.contains("body_offset") { con.execute("alter table file add column body_offset integer not null default 0", []).map_err(|e| e.to_string())?; }
    if !cols.contains("body_done") { con.execute("alter table file add column body_done integer not null default 0", []).map_err(|e| e.to_string())?; }
    Ok(())
}

/// 索引是可重建缓存，优先控制 WAL 峰值而不是牺牲扫描吞吐。
fn configure_writer(con: &Connection) -> Result<(), String> {
    con.execute_batch(
        "pragma journal_mode=WAL; pragma synchronous=NORMAL; \
         pragma wal_autocheckpoint=4096; pragma journal_size_limit=33554432; \
         pragma busy_timeout=5000;"
    ).map_err(|e| format!("配置 AgentFind 索引写入失败：{e}"))
}

/// 把一批 Parsed 写进 session/desktop_signal/msg_fts。
pub fn index_parsed(con: &Connection, items: &[Parsed]) -> Result<(), String> {
    index_parsed_append(con, items, true)
}

/// `replace=false` 时用于大文件分块续建：保留已有 session/FTS，追加新消息。
pub fn index_parsed_append(con: &Connection, items: &[Parsed], replace: bool) -> Result<(), String> {
    write_parsed(con, items, replace, true)
}

/// 两阶段首扫的阶段一：只写 session 骨架和 desktop_signal，不写 msg_fts。
pub fn index_parsed_skeleton(con: &Connection, items: &[Parsed], replace: bool) -> Result<(), String> {
    write_parsed(con, items, replace, false)
}

/// 阶段二：只补 FTS 正文，不改 session 的 n_msg/时间/标题。
pub fn index_fts_only(con: &Connection, items: &[Parsed]) -> Result<(), String> {
    ensure_schema(con)?;
    for p in items {
        let sid = format!("{}|{}", p.source, p.sid);
        let base: i64 = con.query_row("select coalesce(max(seq),0) from msg_fts where sid=?1", [&sid], |r| r.get(0)).unwrap_or(0);
        let mut insert = con.prepare("insert into msg_fts(body,sid,role,ts,day,seq) values(?1,?2,?3,?4,?5,?6)")
            .map_err(|e| format!("准备 msg_fts 写入失败：{e}"))?;
        for (seq, m) in p.messages.iter().enumerate() {
            insert.execute(params![m.text, sid, m.role, m.ts, day_of(m.ts), base + seq as i64 + 1])
                .map_err(|e| format!("补写 msg_fts 失败：{e}"))?;
        }
    }
    Ok(())
}

fn write_parsed(con: &Connection, items: &[Parsed], replace: bool, write_fts: bool) -> Result<(), String> {
    ensure_schema(con)?;
    for p in items {
        let sid = format!("{}|{}", p.source, p.sid);
        let n_this = if p.messages.is_empty() { p.n_msg_hint } else { p.messages.len() };
        let existing: Option<(i64, String, String)> = con.query_row(
            "select n_msg,title,project from session where sid=?1", [&sid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).ok();
        if replace {
            con.execute("delete from desktop_signal where sid=?1", params![sid]).ok();
            con.execute("delete from msg_fts where sid=?1", params![sid]).ok();
            con.execute("delete from session where sid=?1", params![sid]).ok();
        }
        if let Some((n_msg, old_title, old_project)) = existing.filter(|_| !replace) {
            let title = if p.title.is_empty() { old_title } else { p.title.clone() };
            let project = if p.project.is_empty() { old_project } else { p.project.clone() };
            con.execute("update session set title=?1,project=?2,project_name=?3,started=coalesce(?4,started),ended=coalesce(?5,ended),day=coalesce(nullif(?6,''),day),n_msg=?7,models=case when ?8='' then models else ?8 end,branch=case when ?9='' then branch else ?9 end,src_file=?10,artifacts=case when ?11='' then artifacts else ?11 end,auto=?12 where sid=?13",
                params![title, project, project_name(&project), p.started, p.ended, day_of(p.ended.or(p.started)), n_msg + n_this as i64,
                    p.models.iter().cloned().collect::<Vec<_>>().join(",").chars().take(200).collect::<String>(), p.branch, p.src_file,
                    p.artifacts.iter().cloned().collect::<Vec<_>>().join("\n"), p.auto, sid])
                .map_err(|e| format!("续写 session 失败：{e}"))?;
        } else {
            con.execute(
                "insert into session(sid,source,label,title,project,project_name,started,ended,day,n_msg,models,branch,src_file,artifacts,auto)
                 values(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",
                params![sid, p.source, p.label, if p.title.is_empty() { "(无标题)" } else { &p.title },
                    p.project, project_name(&p.project), p.started, p.ended,
                    day_of(p.ended.or(p.started)), n_this as i64,
                    p.models.iter().cloned().collect::<Vec<_>>().join(",").chars().take(200).collect::<String>(),
                    p.branch, p.src_file, p.artifacts.iter().cloned().collect::<Vec<_>>().join("\n"), p.auto],
            ).map_err(|e| format!("写入 session 失败：{e}"))?;
        }
        if let Some(s) = &p.signal {
            con.execute("insert or replace into desktop_signal values(?1,?2,?3,?4,?5)",
                params![sid, s.ts, s.kind, s.summary, s.call_id])
                .map_err(|e| format!("写入 desktop_signal 失败：{e}"))?;
        }
        if write_fts {
            let base: i64 = con.query_row("select coalesce(max(seq),0) from msg_fts where sid=?1", [&sid], |r| r.get(0)).unwrap_or(0);
            // 一个分块只 prepare 一次，逐条绑定执行；调用方已在外层事务中按文件提交。
            let mut insert = con.prepare("insert into msg_fts(body,sid,role,ts,day,seq) values(?1,?2,?3,?4,?5,?6)")
                .map_err(|e| format!("准备 msg_fts 写入失败：{e}"))?;
            for (seq, m) in p.messages.iter().enumerate() {
                insert.execute(params![m.text, sid, m.role, m.ts, day_of(m.ts), base + seq as i64 + 1])
                    .map_err(|e| format!("写入 msg_fts 失败：{e}"))?;
            }
        }
    }
    Ok(())
}

fn is_zero_usize(v: &usize) -> bool { *v == 0 }

fn short(s: &str, n: usize) -> String { s.chars().take(n).collect() }

/// 与 Python desktop_signal 同口径：只认协议级边界，不从助手散文推断状态。
pub fn desktop_signal(previous: Option<&Signal>, rec: &Value, ts: Option<f64>) -> Option<Signal> {
    let ts = ts?;
    if rec["isSidechain"].as_bool() == Some(true) || previous.is_some_and(|p| p.ts > ts) {
        return previous.cloned();
    }
    let mut kind = rec["type"].as_str().unwrap_or("");
    let mut r = rec;
    if matches!(kind, "event_msg" | "response_item") {
        if let Some(p) = rec.get("payload").filter(|v| v.is_object()) { r = p; kind = r["type"].as_str().unwrap_or(""); }
    }
    let message = if r.get("message").is_some_and(Value::is_object) { &r["message"] } else { r };
    let blocks = message["content"].as_array().cloned().unwrap_or_default();
    let mut calls: Vec<&Value> = blocks.iter().filter(|b| b["type"] == "tool_use").collect();
    if kind == "function_call" { calls.push(r); }
    for call in calls {
        let name = call["name"].as_str().unwrap_or("").split('.').last().unwrap_or("").to_lowercase();
        if !matches!(name.as_str(), "askuserquestion" | "ask_user_question" | "request_user_input") { continue; }
        let args = call.get("input").or_else(|| call.get("arguments"));
        let args = match args { Some(Value::String(s)) => serde_json::from_str::<Value>(s).unwrap_or_default(), Some(v) => v.clone(), None => Value::Null };
        let first = args["questions"].as_array().and_then(|a| a.first()).cloned().unwrap_or_default();
        let question = first["question"].as_str().or(first["title"].as_str()).unwrap_or("有一个选项等你确认");
        let call_id = ["id", "call_id", "callId"].iter().find_map(|k| call[*k].as_str()).unwrap_or("");
        return Some(Signal { ts, kind: "choice".into(), summary: short(question, 240), call_id: call_id.into() });
    }
    if kind == "task_complete" || (message["role"] == "assistant" && message["stop_reason"] == "end_turn") {
        let text = blocks.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join(" ");
        let summary = r["last_agent_message"].as_str().filter(|s| !s.is_empty()).unwrap_or(&text);
        return Some(Signal { ts, kind: "complete".into(), summary: short(if summary.is_empty() { "本轮已结束" } else { summary }, 240), call_id: String::new() });
    }
    if matches!(kind, "turn_aborted" | "task_started" | "user_message") {
        return Some(Signal { ts, kind: "running".into(), ..Default::default() });
    }
    if matches!(kind, "function_call_result" | "function_call_output") {
        if let Some(p) = previous.filter(|p| !p.call_id.is_empty()) {
            let cid = ["call_id", "callId"].iter().find_map(|k| r[*k].as_str()).unwrap_or("");
            if cid == p.call_id && !r["output"].as_str().is_some_and(|s| s.contains("Request queued")) {
                return Some(Signal { ts, kind: "running".into(), ..Default::default() });
            }
        }
    }
    if message["role"] == "user" {
        let results: Vec<&Value> = blocks.iter().filter(|b| b["type"] == "tool_result").collect();
        if results.is_empty() || previous.is_some_and(|p| results.iter().any(|b| b["tool_use_id"].as_str() == Some(&p.call_id))) {
            return Some(Signal { ts, kind: "running".into(), ..Default::default() });
        }
    }
    previous.cloned()
}

fn content_texts(v: &Value) -> Vec<String> {
    let Some(content) = v.get("content") else { return Vec::new() };
    if let Some(s) = content.as_str() { return vec![s.to_string()]; }
    content.as_array().into_iter().flatten().filter_map(|b| {
        if matches!(b["type"].as_str(), Some("text") | Some("input_text") | Some("output_text")) {
            b["text"].as_str().map(str::to_string)
        } else { None }
    }).collect()
}

fn ingest(s: &mut Parsed, rec: &Value, ts: Option<f64>) {
    let typ = rec["type"].as_str().unwrap_or("");
    if matches!(typ, "session_meta" | "turn_context" | "response_item" | "event_msg") {
        if let Some(p) = rec.get("payload").filter(|v| v.is_object()) {
            ingest(s, p, ts);
            return;
        }
    }
    if let Some(cwd) = rec["cwd"].as_str() { s.project = cwd.into(); }
    if let Some(b) = rec["gitBranch"].as_str() { s.branch = b.into(); }
    if let Some(m) = rec["model"].as_str() { s.models.insert(m.into()); }
    let msg = rec.get("message").filter(|v| v.is_object()).unwrap_or(rec);
    let role = msg["role"].as_str().or_else(|| rec["role"].as_str())
        .or_else(|| if matches!(typ, "user" | "assistant") { Some(typ) } else { None });
    let Some(role) = role.filter(|r| *r == "user" || *r == "assistant") else { return };
    if rec["isMeta"].as_bool() == Some(true) { return; }
    for text in content_texts(msg) {
        s.add(ts, role, &text);
    }
    if role == "user" {
        if let Some(t) = ts { s.signal = Some(Signal { ts: t, kind: "running".into(), ..Default::default() }); }
    }
}

pub fn parse_transcript(path: &Path, source: &str, label: &str) -> Vec<Parsed> {
    parse_transcript_before(path, source, label, None).parsed
}

pub fn is_subagent_path(path: &Path) -> bool {
    path.components().any(|c| c.as_os_str() == "subagents")
}

/// 子代理与父会话共用 sessionId；给子代理独立 sid，避免 index_parsed 覆盖父会话。
fn subagent_sid(path: &Path) -> Option<String> {
    let parent = path.parent()?.parent()?.file_name()?.to_str()?;
    let stem = path.file_stem()?.to_str()?;
    Some(format!("{parent}::agent:{stem}"))
}

/// 阶段一只读文件头部元数据并数行，不解析全部正文；n_msg_hint 是占位消息数。
pub fn parse_transcript_header(path: &Path, source: &str, label: &str) -> Parsed {
    let forced = if is_subagent_path(path) { subagent_sid(path) } else { None };
    let fallback = path.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string();
    let mut sid = forced.clone().unwrap_or_else(|| fallback.clone());
    let mut project = String::new();
    let mut title = String::new();
    let mut started = None;
    if let Ok(file) = std::fs::File::open(path) {
        // 阶段一不数行；只读前 60 行拿 sid/项目/标题，n_msg 留给阶段二回填。
        for line in BufReader::new(file).lines().flatten().take(60) {
            let Ok(r) = serde_json::from_str::<Value>(&line) else { continue };
            if forced.is_none() {
                if let Some(s) = r["sessionId"].as_str().or_else(|| r["payload"]["sessionId"].as_str()).filter(|s| !s.is_empty()) { sid = s.to_string(); }
            }
            if project.is_empty() { project = r["cwd"].as_str().or_else(|| r["payload"]["cwd"].as_str()).unwrap_or("").to_string(); }
            if started.is_none() { started = to_epoch(&r["timestamp"]); }
            if title.is_empty() {
                let msg = if r.get("message").is_some_and(Value::is_object) { &r["message"] } else { &r };
                if msg["role"].as_str() == Some("user") || r["type"].as_str() == Some("user") {
                    title = content_texts(msg).into_iter().next().unwrap_or_default().chars().take(160).collect();
                }
            }
        }
    }
    let mut p = Parsed::new(&sid, source, label, path);
    p.project = project;
    p.title = title;
    p.started = started;
    p.n_msg_hint = 0;
    p
}

#[derive(Debug, Default)]
pub struct ChunkOutcome {
    pub parsed: Vec<Parsed>,
    pub next_offset: u64,
    pub eof: bool,
    pub timed_out: bool,
}

/// 从字节 offset 读取一个可恢复的 transcript 分块；只接受完整行，
/// 下一轮从 `next_offset` 继续。父/子会话的 sid 在这里分流。
pub fn parse_transcript_chunk(path: &Path, source: &str, label: &str, start_offset: u64,
    deadline: Option<Instant>) -> ChunkOutcome {
    let Ok(mut file) = std::fs::File::open(path) else { return ChunkOutcome::default() };
    if file.seek(SeekFrom::Start(start_offset)).is_err() { return ChunkOutcome::default(); }
    let forced = if is_subagent_path(path) { subagent_sid(path) } else { None };
    let fallback = path.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string();
    let mut reader = BufReader::new(file);
    let mut offset = start_offset;
    let mut sessions: std::collections::BTreeMap<String, Parsed> = std::collections::BTreeMap::new();
    loop {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return ChunkOutcome { parsed: sessions.into_values().filter(|p| !p.messages.is_empty()).map(Parsed::finish).collect(),
                next_offset: offset, eof: false, timed_out: true };
        }
        let mut line = String::new();
        let Ok(n) = reader.read_line(&mut line) else { break };
        if n == 0 { return ChunkOutcome { parsed: sessions.into_values().filter(|p| !p.messages.is_empty()).map(Parsed::finish).collect(),
            next_offset: offset, eof: true, timed_out: false }; }
        offset += n as u64;
        if line.trim().is_empty() { continue; }
        let Ok(r) = serde_json::from_str::<Value>(&line) else { continue };
        let sid = forced.clone().or_else(|| r["sessionId"].as_str().or_else(|| r["payload"]["sessionId"].as_str())
            .filter(|s| !s.is_empty()).map(str::to_string)).unwrap_or_else(|| fallback.clone());
        let p = sessions.entry(sid.clone()).or_insert_with(|| Parsed::new(&sid, source, label, path));
        ingest(p, &r, to_epoch(&r["timestamp"]));
    }
    ChunkOutcome { parsed: sessions.into_values().filter(|p| !p.messages.is_empty()).map(Parsed::finish).collect(),
        next_offset: offset, eof: true, timed_out: false }
}

#[derive(Debug, Default)]
pub struct ScanOutcome {
    pub parsed: Vec<Parsed>,
    pub timed_out: bool,
}

/// 流式读取 transcript，按行检查截止时间；超时只返回 `timed_out`，
/// 不把半截结果写进索引。session_meta 只在前 200 行内查找，避免为了
/// 一个可选标题再完整读一遍数 GB 文件。
pub fn parse_transcript_before(path: &Path, source: &str, label: &str, deadline: Option<Instant>) -> ScanOutcome {
    let expired = || deadline.is_some_and(|d| Instant::now() >= d);
    let mut real_id = None;
    if let Ok(file) = std::fs::File::open(path) {
        for line in BufReader::new(file).lines().take(200).flatten() {
            if expired() { return ScanOutcome { timed_out: true, ..Default::default() }; }
            if let Ok(r) = serde_json::from_str::<Value>(&line) {
                if r["type"].as_str() == Some("session_meta") {
                    real_id = r["payload"]["id"].as_str().map(str::to_string);
                    break;
                }
            }
        }
    }
    let fallback = real_id.unwrap_or_else(|| path.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string());
    let Ok(file) = std::fs::File::open(path) else { return ScanOutcome::default() };
    let mut sessions: std::collections::BTreeMap<String, Parsed> = std::collections::BTreeMap::new();
    let forced = if is_subagent_path(path) { subagent_sid(path) } else { None };
    for line in BufReader::new(file).lines() {
        if expired() { return ScanOutcome { parsed: Vec::new(), timed_out: true }; }
        let Ok(line) = line else { continue };
        if line.trim().is_empty() { continue; }
        let Ok(r) = serde_json::from_str::<Value>(&line) else { continue };
        let sid = forced.clone().or_else(|| r["sessionId"].as_str().or_else(|| r["payload"]["sessionId"].as_str())
            .filter(|s| !s.is_empty()).map(str::to_string)).unwrap_or_else(|| fallback.clone());
        let p = sessions.entry(sid.clone()).or_insert_with(|| Parsed::new(&sid, source, label, path));
        ingest(p, &r, to_epoch(&r["timestamp"]));
    }
    ScanOutcome { parsed: sessions.into_values().filter(|p| !p.messages.is_empty()).map(Parsed::finish).collect(), timed_out: false }
}

pub fn parse_opencode(path: &Path, source: &str, label: &str) -> Vec<Parsed> {
    let Ok(con) = Connection::open_with_flags(path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX)
        else { return Vec::new() };
    let mut out = Vec::new();
    let Ok(mut stmt) = con.prepare("select id,title,directory,time_created,time_updated from session order by time_created") else { return out };
    let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1).unwrap_or_default(),
        r.get::<_, String>(2).unwrap_or_default(), r.get::<_, Option<f64>>(3)?, r.get::<_, Option<f64>>(4)?))) else { return out };
    for row in rows.flatten() {
        let (sid, title, dir, started, updated) = row;
        let mut p = Parsed::new(&sid, source, label, path);
        p.project = dir; p.title = title.trim().to_string();
        p.started = started; p.ended = updated.or(started);
        if let Ok(mut ms) = con.prepare("select id,data,time_created from message where session_id=?1 order by time_created,id") {
            if let Ok(mrows) = ms.query_map([&sid], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<f64>>(2)?))) {
                for (mid, md, ts) in mrows.flatten() {
                    let Ok(v) = serde_json::from_str::<Value>(&md) else { continue };
                    let role = v["role"].as_str().unwrap_or("");
                    if role != "user" && role != "assistant" { continue; }
                    if let Some(model) = v["modelID"].as_str().or_else(|| v["model"]["modelID"].as_str()) { p.models.insert(model.into()); }
                    if role == "user" { if let Some(t) = ts { p.signal = Some(Signal { ts: t, kind: "running".into(), ..Default::default() }); } }
                    if let Ok(mut ps) = con.prepare("select data from part where message_id=?1") {
                        if let Ok(prows) = ps.query_map([&mid], |r| r.get::<_, String>(0)) {
                            for raw in prows.flatten() {
                                let Ok(b) = serde_json::from_str::<Value>(&raw) else { continue };
                                if b["type"].as_str() == Some("text") {
                                    if let Some(t) = b["text"].as_str() { p.add(ts, role, t); }
                                }
                            }
                        }
                    }
                }
            }
        }
        if !p.messages.is_empty() { out.push(p.finish()); }
    }
    out
}

pub fn parse_trae_memory(path: &Path) -> Vec<Parsed> {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else { return Vec::new() };
    if !(name.starts_with("session_memory_") && name.ends_with(".jsonl")) { return Vec::new(); }
    let day = path.parent().and_then(|p| p.file_name()).and_then(|s| s.to_str()).unwrap_or("");
    let slug = path.parent().and_then(|p| p.parent()).and_then(|p| p.file_name()).and_then(|s| s.to_str()).unwrap_or("");
    let mem = path.parent().and_then(|p| p.parent()).and_then(|p| p.parent());
    let mut project = slug.to_string();
    if let Some(md) = mem.map(|m| m.join(slug).join("project_memory.md")) {
        if let Ok(txt) = std::fs::read_to_string(md) {
            for line in txt.lines().take(40) {
                if let Some((_, v)) = line.split_once("项目路径") {
                    let v = v.trim().trim_start_matches(['：', ':']).trim().trim_matches('`').trim_matches('"');
                    if !v.is_empty() { project = v.to_string(); break; }
                }
            }
        }
    }
    let day_ts = chrono::NaiveDate::parse_from_str(day, "%Y%m%d").ok().and_then(|d| {
        use chrono::TimeZone;
        chrono::Local.from_local_datetime(&d.and_hms_opt(0, 0, 0).unwrap()).single().map(|x| x.timestamp() as f64)
    });
    let Ok(text) = std::fs::read_to_string(path) else { return Vec::new() };
    let mut out = Vec::new();
    for line in text.lines() {
        let Ok(rec) = serde_json::from_str::<Value>(line) else { continue };
        let intent = rec["intent"].as_str().unwrap_or("").trim();
        if intent.is_empty() { continue; }
        let ts = to_epoch(&rec["message_summary_time"]).or(day_ts);
        let id = rec["message_id"].as_str().filter(|s| !s.is_empty())
            .map(str::to_string).unwrap_or_else(|| format!("{day}-{}", intent.chars().take(12).collect::<String>()));
        let mut p = Parsed::new(&format!("trae:{id}"), "trae-cn", "TraeWork CN", path);
        p.project = project.clone(); p.title = intent.chars().take(160).collect();
        let mut body = format!("【意图】{intent}");
        for (key, tag) in [("actions", "【动作】"), ("outcome", "【结论】"), ("learned", "【学到】")] {
            let v = &rec[key];
            if v.is_null() { continue; }
            let text = if let Some(a) = v.as_array() {
                a.iter().map(|x| x.as_str().map(str::to_string).unwrap_or_else(|| x.to_string())).collect::<Vec<_>>().join("；")
            } else { v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()) };
            if !text.is_empty() { body.push('\n'); body.push_str(tag); body.push_str(&text); }
        }
        p.add(ts, "summary", &body);
        if !p.messages.is_empty() { out.push(p.finish()); }
    }
    out
}

/// DeepSeek DSH：session.*.jsonl.zst，按行 JSON；一个文件一场会话。
pub fn parse_dsh(path: &Path, source: &str, label: &str) -> Vec<Parsed> {
    let Ok(data) = std::fs::read(path) else { return Vec::new() };
    let Ok(raw) = zstd::stream::decode_all(&data[..]) else { return Vec::new() };
    let text = String::from_utf8_lossy(&raw);
    let mut p: Option<Parsed> = None;
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(r) = serde_json::from_str::<Value>(line) else { continue };
        let kind = r["type"].as_str().unwrap_or("");
        if kind == "session" {
            let sid = r["id"].as_str().filter(|s| !s.is_empty())
                .map(str::to_string).unwrap_or_else(|| path.parent().and_then(|p| p.file_name())
                    .and_then(|s| s.to_str()).unwrap_or("").to_string());
            let mut item = Parsed::new(&sid, source, label, path);
            item.project = r["cwd"].as_str().unwrap_or("").into();
            item.started = to_epoch(&r["createdAt"]);
            p = Some(item);
            continue;
        }
        let Some(item) = p.as_mut() else { continue };
        let Some(d) = r.get("data").filter(|v| v.is_object()) else { continue };
        let ts = to_epoch(&r["time"]).or(item.started);
        let msg = d.get("message").filter(|v| v.is_object()).unwrap_or(d);
        let role = msg["role"].as_str().unwrap_or("");
        if matches!(role, "user" | "assistant") {
            let content = &msg["content"];
            if let Some(s) = content.as_str() {
                if !s.is_empty() { item.add(ts, role, s); }
            } else if let Some(blocks) = content.as_array() {
                for b in blocks {
                    if b["type"] == "text" {
                        if let Some(s) = b["text"].as_str().filter(|s| !s.is_empty()) { item.add(ts, role, s); }
                    }
                }
            }
        } else if kind == "tool/call" {
            let inp = d.get("args").filter(|v| v.is_object())
                .or_else(|| d.get("input").filter(|v| v.is_object())).unwrap_or(d);
            let bits: Vec<String> = ["command", "path", "file_path", "pattern"].iter()
                .filter_map(|k| inp[*k].as_str().filter(|s| !s.trim().is_empty())
                    .map(|s| s.trim().chars().take(400).collect())).collect();
            let name = d["name"].as_str().or(d["tool"].as_str()).unwrap_or("tool");
            item.add(ts, "tool", &format!("[调用 {name}] {}", bits.join(" | ")));
        }
        item.ended = Some(item.ended.unwrap_or(0.0).max(ts.unwrap_or(0.0)));
    }
    p.filter(|x| !x.messages.is_empty()).map(Parsed::finish).into_iter().collect()
}

/// AStudio（Acode）：rollout JSONL，一个文件一场会话。
pub fn parse_astudio(path: &Path, source: &str, label: &str) -> Vec<Parsed> {
    let Ok(text) = std::fs::read_to_string(path) else { return Vec::new() };
    let mut p: Option<Parsed> = None;
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(rec) = serde_json::from_str::<Value>(line) else { continue };
        let typ = rec["type"].as_str().unwrap_or("");
        let payload = rec.get("payload").filter(|v| v.is_object()).unwrap_or(&Value::Null);
        let ts = to_epoch(&rec["timestamp"]);
        if typ == "session_meta" {
            let sid = payload["session_id"].as_str().filter(|s| !s.is_empty())
                .map(str::to_string).unwrap_or_else(|| path.file_stem()
                    .and_then(|s| s.to_str()).unwrap_or("").to_string());
            let mut item = Parsed::new(&sid, source, label, path);
            item.project = payload["cwd"].as_str().unwrap_or("").into();
            item.started = ts;
            p = Some(item);
            continue;
        }
        if p.is_none() {
            let sid = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            p = Some(Parsed::new(sid, source, label, path));
        }
        let item = p.as_mut().unwrap();
        if typ == "turn_context" {
            if item.project.is_empty() {
                if let Some(cwd) = payload["cwd"].as_str() { item.project = cwd.into(); }
            }
            continue;
        }
        if typ == "event_msg" {
            item.signal = desktop_signal(item.signal.as_ref(), &rec, ts);
            let ptype = payload["type"].as_str().unwrap_or("");
            let text = payload["message"].as_str().or_else(|| payload["text"].as_str());
            match ptype {
                "user_message" => if let Some(t) = text.filter(|s| !s.is_empty()) { item.add(ts, "user", t); },
                "agent_message" => if let Some(t) = text.filter(|s| !s.is_empty()) { item.add(ts, "assistant", t); },
                "agent_reasoning" => if let Some(t) = payload["text"].as_str().filter(|s| !s.is_empty()) {
                    item.add(ts, "assistant", t);
                },
                _ => {}
            }
        } else if typ == "response_item" {
            item.signal = desktop_signal(item.signal.as_ref(), &rec, ts);
            if payload["type"].as_str() == Some("function_call") {
                let name = payload["name"].as_str().unwrap_or("tool");
                let args = match payload.get("arguments") {
                    Some(Value::String(s)) => serde_json::from_str::<Value>(s).unwrap_or_else(|_| json!({"cmd": s})),
                    Some(v) => v.clone(), None => Value::Null,
                };
                let cmd = ["cmd", "command", "file_path", "path", "pattern"].iter()
                    .find_map(|k| args[*k].as_str()).unwrap_or("");
                item.add(ts, "tool", &format!("[调用 {name}] {}", cmd.chars().take(500).collect::<String>()));
            }
        }
    }
    p.filter(|x| !x.messages.is_empty()).map(Parsed::finish).into_iter().collect()
}

fn gemini_project(workspace_uris: &str) -> String {
    let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(workspace_uris) else { return String::new() };
    let Some(p) = arr.first().and_then(Value::as_str) else { return String::new() };
    let p = p.strip_prefix("file://").unwrap_or(p).trim_start_matches('/');
    Path::new(p).file_name().and_then(|s| s.to_str()).map(str::to_string)
        .unwrap_or_else(|| p.to_string())
}

/// Gemini / Antigravity：conversation_summaries + conversations_fts。
pub fn parse_gemini(path: &Path, source: &str, label: &str) -> Vec<Parsed> {
    let Ok(con) = Connection::open_with_flags(path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX)
        else { return Vec::new() };
    let mut sessions: std::collections::BTreeMap<String, Parsed> = std::collections::BTreeMap::new();
    if let Ok(mut stmt) = con.prepare("select conversation_id,title,preview,last_modified_time,workspace_uris from conversation_summaries") {
        if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?,
            r.get::<_, Option<f64>>(3)?, r.get::<_, Option<String>>(4)?))) {
            for (cid, title, preview, modified, uris) in rows.flatten() {
                let mut p = Parsed::new(&cid, source, label, path);
                p.title = title.or(preview).unwrap_or_default().trim().to_string();
                if p.title.is_empty() { p.title = "(无标题)".into(); }
                p.started = modified;
                p.ended = p.started;
                p.project = gemini_project(uris.as_deref().unwrap_or(""));
                sessions.insert(cid, p);
            }
        }
    }
    if let Ok(mut stmt) = con.prepare("select conversation_id,user_body,agent_body from conversations_fts where chunk_index>=0 order by chunk_index") {
        if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?))) {
            for (cid, user, agent) in rows.flatten() {
                let Some(p) = sessions.get_mut(&cid) else { continue };
                let ts = p.started;
                if let Some(t) = user.filter(|s| !s.trim().is_empty()) { p.add(ts, "user", t.trim()); }
                if let Some(t) = agent.filter(|s| !s.trim().is_empty()) { p.add(ts, "assistant", t.trim()); }
            }
        }
    }
    sessions.into_values().filter(|p| !p.messages.is_empty()).map(Parsed::finish).collect()
}
pub fn parse_copilot(path: &Path, source: &str, label: &str) -> Vec<Parsed> {
    let Ok(con) = Connection::open_with_flags(path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX)
        else { return Vec::new() };
    let mut out = Vec::new();
    let Ok(mut stmt) = con.prepare("select id,cwd,summary,created_at,updated_at from sessions") else { return out };
    let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1).unwrap_or_default(),
        r.get::<_, String>(2).unwrap_or_default(), r.get::<_, Option<f64>>(3)?, r.get::<_, Option<f64>>(4)?))) else { return out };
    for row in rows.flatten() {
        let (sid, cwd, summary, created, updated) = row;
        let mut p = Parsed::new(&sid, source, label, path);
        p.project = cwd; p.title = summary.trim().to_string(); p.started = created; p.ended = updated.or(created);
        if let Ok(mut ts) = con.prepare("select user_message,assistant_response,timestamp from turns where session_id=?1 order by turn_index") {
            if let Ok(trows) = ts.query_map([&sid], |r| Ok((r.get::<_, String>(0).unwrap_or_default(),
                r.get::<_, String>(1).unwrap_or_default(), r.get::<_, Option<f64>>(2)?))) {
                for (u, a, t) in trows.flatten() {
                    if !u.trim().is_empty() { p.add(t, "user", &u); }
                    if !a.trim().is_empty() { p.add(t, "assistant", &a); }
                }
            }
        }
        if !p.messages.is_empty() || !p.title.is_empty() { out.push(p.finish()); }
    }
    out
}

pub fn scan_file(kind: &str, path: &Path, source: &str, label: &str) -> Vec<Parsed> {
    scan_file_before(kind, path, source, label, None).parsed
}

pub fn scan_file_before(kind: &str, path: &Path, source: &str, label: &str, deadline: Option<Instant>) -> ScanOutcome {
    match kind {
        "opencode_db" => ScanOutcome { parsed: parse_opencode(path, source, label), timed_out: deadline.is_some_and(|d| Instant::now() >= d) },
        "trae_memory" => ScanOutcome { parsed: parse_trae_memory(path), timed_out: deadline.is_some_and(|d| Instant::now() >= d) },
        "copilot_db" => ScanOutcome { parsed: parse_copilot(path, source, label), timed_out: deadline.is_some_and(|d| Instant::now() >= d) },
        "gemini_db" => ScanOutcome { parsed: parse_gemini(path, source, label), timed_out: deadline.is_some_and(|d| Instant::now() >= d) },
        "dsh_jsonl_zst" => ScanOutcome { parsed: parse_dsh(path, source, label), timed_out: deadline.is_some_and(|d| Instant::now() >= d) },
        "astudio_rollout" => ScanOutcome { parsed: parse_astudio(path, source, label), timed_out: deadline.is_some_and(|d| Instant::now() >= d) },
        _ => parse_transcript_before(path, source, label, deadline),
    }
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct SearchHit {
    pub sid: String,
    pub source: String,
    pub label: String,
    pub title: String,
    pub project: String,
    pub project_name: String,
    pub started: Option<f64>,
    pub ended: Option<f64>,
    pub day: String,
    pub n_msg: i64,
    pub models: Vec<String>,
    pub branch: String,
    pub src_file: String,
    pub artifacts: Vec<String>,
    pub hits: i64,
    pub score: f64,
    pub auto: i64,
    pub open_level: String,
    pub snippets: Vec<Snippet>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Snippet {
    pub role: String,
    pub ts: Option<f64>,
    pub day: String,
    pub html: String,
}

#[derive(Debug, Clone, Default)]
pub struct SearchOpts {
    pub sources: Vec<String>,
    pub day_from: Option<String>,
    pub day_to: Option<String>,
    pub limit: usize,
    pub sort: String,
    pub hide_auto: bool,
    pub project: Option<String>,
    pub project_query: Option<String>,
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x3400..=0x4dbf | 0x4e00..=0x9fff)
}

fn term_parts(tok: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut mode = 0u8;
    for c in tok.chars() {
        let m = if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { 1 }
            else if is_cjk(c) { 2 } else { 0 };
        if m != mode && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
        if m != 0 { cur.push(c); mode = m; } else { mode = 0; }
    }
    if !cur.is_empty() { out.push(cur); }
    out
}

pub fn split_terms(q: &str) -> Vec<String> {
    let mut out = Vec::new();
    for tok in q.trim().split_whitespace() {
        let parts = term_parts(tok);
        if parts.len() > 1 && parts.concat() == tok && parts.iter().all(|p| p.chars().count() >= 2) {
            out.extend(parts);
        } else {
            out.push(tok.to_string());
        }
    }
    out.truncate(8);
    out
}

fn fts_match(term: &str) -> String { format!("\"{}\"", term.replace('"', "\"\"")) }

fn cjk_blocks(term: &str) -> Vec<String> {
    let cs: Vec<char> = term.chars().collect();
    (0..cs.len().saturating_sub(2)).step_by(3)
        .map(|i| cs[i..(i + 3).min(cs.len())].iter().collect()).collect()
}

fn scope_sql(o: &SearchOpts, alias: &str) -> (String, Vec<String>) {
    let mut conds = Vec::new();
    let mut ps = Vec::new();
    if !o.sources.is_empty() {
        conds.push(format!("{alias}.source in ({})", vec!["?"; o.sources.len()].join(",")));
        ps.extend(o.sources.iter().cloned());
    }
    if let Some(d) = &o.day_from { conds.push(format!("{alias}.day>=?")); ps.push(d.clone()); }
    if let Some(d) = &o.day_to { conds.push(format!("{alias}.day<=?")); ps.push(d.clone()); }
    (if conds.is_empty() { String::new() } else { format!(" and {}", conds.join(" and ")) }, ps)
}

fn term_hits(con: &Connection, term: &str, o: &SearchOpts) -> Result<(std::collections::HashMap<String, i64>, HashSet<String>), String> {
    let (cond, tail) = scope_sql(o, "s");
    let mut counts = std::collections::HashMap::new();
    let mut ps = vec![if term.chars().count() >= 3 { fts_match(term) } else { term.to_lowercase() }];
    ps.extend(tail);
    let sql = if term.chars().count() >= 3 {
        format!("select msg_fts.sid sid,count(*) c from msg_fts join session s on s.sid=msg_fts.sid where msg_fts match ?{cond} group by msg_fts.sid")
    } else {
        format!("select msg_fts.sid sid,count(*) c from msg_fts join session s on s.sid=msg_fts.sid where instr(lower(msg_fts.body),?)>0{cond} group by msg_fts.sid")
    };
    if let Ok(mut stmt) = con.prepare(&sql) {
        if let Ok(rows) = stmt.query_map(params_from_iter(ps.iter()), |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))) {
            for r in rows.flatten() { counts.insert(r.0, r.1); }
        }
    }
    let like = format!("%{}%", term.to_lowercase());
    let mut meta = HashSet::new();
    let sql = "select sid from session where lower(title) like ? or lower(project) like ? or lower(project_name) like ? or lower(artifacts) like ? or lower(src_file) like ?";
    if let Ok(mut stmt) = con.prepare(sql) {
        let args = [&like, &like, &like, &like, &like];
        if let Ok(rows) = stmt.query_map(args, |r| r.get::<_, String>(0)) {
            for r in rows.flatten() {
                meta.insert(r.clone());
                counts.entry(r).or_insert(0);
            }
        }
    }
    Ok((counts, meta))
}

fn open_level(source: &str) -> &'static str {
    match source {
        ".workbuddy" => "chat", "codex" => "chat",
        ".qoder-cn" | ".qwenworkcn" | ".qoder" | "zcode" | "opencode" => "app",
        _ => "file",
    }
}

fn row_str(r: &rusqlite::Row<'_>, k: &str) -> String { r.get::<_, Option<String>>(k).ok().flatten().unwrap_or_default() }

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn make_snippet(text: &str, terms: &[String]) -> String {
    let chars: Vec<char> = text.chars().collect();
    let low = text.to_lowercase();
    for t in terms {
        let tl = t.to_lowercase();
        if let Some(bi) = low.find(&tl) {
            let i = low[..bi].chars().count();
            let a = i.saturating_sub(70);
            let b = (i + t.chars().count()).min(chars.len());
            let pre: String = chars[a..i].iter().collect();
            let hit: String = chars[i..b].iter().collect();
            let post: String = chars[b..(b + 150).min(chars.len())].iter().collect();
            return format!("{}{}<b>{}</b>{}", if a > 0 { "…" } else { "" }, esc(&pre), esc(&hit), esc(&post));
        }
    }
    let head: String = chars[..chars.len().min(180)].iter().collect();
    format!("{}{}", esc(&head), if chars.len() > 180 { "…" } else { "" })
}

fn strip_tags(s: &str) -> String {
    let mut out = String::new();
    let mut inside = false;
    for c in s.chars() {
        if c == '<' { inside = true; }
        else if c == '>' { inside = false; }
        else if !inside { out.push(c); }
    }
    out
}

fn fetch_snippets(con: &Connection, terms: &[String], sids: &[String]) -> Result<std::collections::HashMap<String, Vec<Snippet>>, String> {
    let mut out: std::collections::HashMap<String, Vec<Snippet>> = sids.iter().map(|s| (s.clone(), Vec::new())).collect();
    if sids.is_empty() { return Ok(out); }
    let marks = vec!["?"; sids.len()].join(",");
    for term in terms {
        if term.chars().count() >= 3 {
            let mut picked: Vec<(String, String, Option<f64>, String, i64)> = Vec::new();
            let sql = format!("select sid,role,ts,day,rid from (select msg_fts.sid sid,msg_fts.role role,msg_fts.ts ts,msg_fts.day day,msg_fts.rowid rid,row_number() over (partition by msg_fts.sid order by msg_fts.ts desc) rn from msg_fts where msg_fts match ? and msg_fts.sid in ({marks})) where rn <= 6");
            if let Ok(mut stmt) = con.prepare(&sql) {
                let mut ps = vec![fts_match(term)];
                ps.extend(sids.iter().cloned());
                if let Ok(rows) = stmt.query_map(params_from_iter(ps.iter()), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))) {
                    for x in rows.flatten() { picked.push(x); }
                }
            }
            let rids: Vec<i64> = picked.iter().map(|p| p.4).collect();
            let mut snips = std::collections::HashMap::new();
            if !rids.is_empty() {
                let sql = format!("select msg_fts.rowid rid,snippet(msg_fts,0,'<b>','</b>',' … ',20) txt from msg_fts where msg_fts match ? and msg_fts.rowid in ({})", vec!["?"; rids.len()].join(","));
                if let Ok(mut stmt) = con.prepare(&sql) {
                    let mut ps: Vec<rusqlite::types::Value> = vec![fts_match(term).into()];
                    ps.extend(rids.iter().map(|r| (*r).into()));
                    if let Ok(rows) = stmt.query_map(params_from_iter(ps.iter()), |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))) {
                        for (rid, txt) in rows.flatten() { snips.insert(rid, txt); }
                    }
                }
            }
            for (sid, role, ts, day, rid) in picked {
                if let Some(html) = snips.get(&rid) {
                    out.entry(sid).or_default().push(Snippet { role, ts, day, html: html.clone() });
                }
            }
        } else {
            let low = term.to_lowercase();
            let sql = format!("select sid,role,ts,day,txt from (select msg_fts.sid sid,msg_fts.role role,msg_fts.ts ts,msg_fts.day day,substr(msg_fts.body,max(1,instr(lower(msg_fts.body),?)-70),280) txt,row_number() over (partition by msg_fts.sid order by msg_fts.ts desc) rn from msg_fts where instr(lower(msg_fts.body),?)>0 and msg_fts.sid in ({marks})) where rn <= 6");
            if let Ok(mut stmt) = con.prepare(&sql) {
                let mut ps = vec![low.clone(), low.clone()];
                ps.extend(sids.iter().cloned());
                if let Ok(rows) = stmt.query_map(params_from_iter(ps.iter()), |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<f64>>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?))) {
                    for (sid, role, ts, day, txt) in rows.flatten() {
                        out.entry(sid).or_default().push(Snippet { role, ts, day, html: make_snippet(&txt, &[term.clone()]) });
                    }
                }
            }
        }
    }
    for list in out.values_mut() {
        list.sort_by(|a, b| b.ts.unwrap_or(0.0).partial_cmp(&a.ts.unwrap_or(0.0)).unwrap_or(std::cmp::Ordering::Equal));
        let mut seen = HashSet::new();
        list.retain(|s| seen.insert(strip_tags(&s.html).chars().take(70).collect::<String>()));
        list.truncate(4);
    }
    Ok(out)
}

/// 空关键词的浏览语义；与 Python recent_sessions 保持同一排序和过滤。
pub fn recent_sessions(con: &Connection, o: &SearchOpts) -> Result<(Vec<SearchHit>, i64), String> {
    let mut conds = Vec::new();
    let mut ps = Vec::new();
    if !o.sources.is_empty() {
        conds.push(format!("source in ({})", vec!["?"; o.sources.len()].join(",")));
        ps.extend(o.sources.iter().cloned());
    }
    if let Some(d) = &o.day_from { conds.push("day>=?".into()); ps.push(d.clone()); }
    if let Some(d) = &o.day_to { conds.push("day<=?".into()); ps.push(d.clone()); }
    if o.hide_auto { conds.push("auto=0".into()); }
    if let Some(p) = &o.project { conds.push("project_name=?".into()); ps.push(p.clone()); }
    let w = if conds.is_empty() { String::new() } else { format!(" where {}", conds.join(" and ")) };
    let total: i64 = con.query_row(&format!("select count(*) from session{w}"),
        params_from_iter(ps.iter()), |r| r.get(0)).map_err(|e| e.to_string())?;
    let mut stmt = con.prepare(&format!("select * from session{w} order by coalesce(ended,started) desc"))
        .map_err(|e| e.to_string())?;
    let rows = stmt.query_map(params_from_iter(ps.iter()), |r| Ok(SearchHit {
        sid: row_str(r, "sid"), source: row_str(r, "source"), label: row_str(r, "label"),
        title: row_str(r, "title"), project: row_str(r, "project"), project_name: row_str(r, "project_name"),
        started: r.get::<_, Option<f64>>("started").ok().flatten(),
        ended: r.get::<_, Option<f64>>("ended").ok().flatten(), day: row_str(r, "day"),
        n_msg: r.get::<_, i64>("n_msg").unwrap_or(0),
        models: row_str(r, "models").split(',').filter(|s| !s.is_empty()).map(str::to_string).collect(),
        branch: row_str(r, "branch"), src_file: row_str(r, "src_file"),
        artifacts: row_str(r, "artifacts").split('\n').filter(|s| !s.is_empty()).map(str::to_string).collect(),
        hits: 0, score: 0.0, auto: r.get::<_, i64>("auto").unwrap_or(0),
        open_level: open_level(&row_str(r, "source")).into(), snippets: Vec::new(),
    })).map_err(|e| e.to_string())?;
    let mut out: Vec<SearchHit> = rows.flatten().collect();
    if let Some(needle) = &o.project_query {
        let needle = needle.to_lowercase().replace('\\', "/");
        out.retain(|h| h.project.to_lowercase().replace('\\', "/").contains(&needle)
            || h.project_name.to_lowercase().contains(&needle));
    }
    let total = if o.project_query.is_some() { out.len() as i64 } else { total };
    let limit = o.limit.clamp(1, 300);
    out.truncate(limit);
    Ok((out, total))
}

pub fn session_index(con: &Connection) -> Result<Vec<SearchHit>, String> {
    let mut stmt = con.prepare("select * from session order by coalesce(ended,started) desc")
        .map_err(|e| e.to_string())?;
    let rows = stmt.query_map([], |r| Ok(SearchHit {
        sid: row_str(r, "sid"), source: row_str(r, "source"), label: row_str(r, "label"),
        title: row_str(r, "title"), project: row_str(r, "project"), project_name: row_str(r, "project_name"),
        started: r.get::<_, Option<f64>>("started").ok().flatten(),
        ended: r.get::<_, Option<f64>>("ended").ok().flatten(), day: row_str(r, "day"),
        n_msg: r.get::<_, i64>("n_msg").unwrap_or(0),
        models: row_str(r, "models").split(',').filter(|s| !s.is_empty()).map(str::to_string).collect(),
        branch: row_str(r, "branch"), src_file: row_str(r, "src_file"),
        artifacts: row_str(r, "artifacts").split('\n').filter(|s| !s.is_empty()).map(str::to_string).collect(),
        hits: 0, score: 0.0, auto: r.get::<_, i64>("auto").unwrap_or(0),
        open_level: open_level(&row_str(r, "source")).into(), snippets: Vec::new(),
    })).map_err(|e| e.to_string())?;
    Ok(rows.flatten().collect())
}

pub fn browse(con: &Connection) -> Result<Value, String> {
    let mut stmt = con.prepare("select sid,label,source,title,project_name,n_msg,started,day from session order by coalesce(ended,started) desc limit 400")
        .map_err(|e| e.to_string())?;
    let rows = stmt.query_map([], |r| Ok(json!({
        "sid": row_str(r, "sid"), "label": row_str(r, "label"), "source": row_str(r, "source"),
        "title": row_str(r, "title"), "project_name": row_str(r, "project_name"),
        "n_msg": r.get::<_, i64>("n_msg").unwrap_or(0), "started": r.get::<_, Option<f64>>("started").ok().flatten(),
        "day": row_str(r, "day")
    }))).map_err(|e| e.to_string())?;
    let mut groups: Vec<Value> = Vec::new();
    let mut current = String::new();
    for row in rows.flatten() {
        let day = row["day"].as_str().unwrap_or("");
        let day = if day.is_empty() { "未知日期" } else { day };
        if groups.is_empty() || current != day {
            groups.push(json!({"day": day, "items": []}));
            current = day.to_string();
        }
        groups.last_mut().unwrap()["items"].as_array_mut().unwrap().push(row);
    }
    Ok(json!({"days": groups}))
}

pub fn session_detail(con: &Connection, sid: &str) -> Result<Option<Value>, String> {
    let mut stmt = con.prepare("select * from session where sid=?").map_err(|e| e.to_string())?;
    let mut rows = stmt.query([sid]).map_err(|e| e.to_string())?;
    let Some(row) = rows.next().map_err(|e| e.to_string())? else { return Ok(None) };
    let source = row_str(row, "source");
    let meta = json!({
        "sid": row_str(row, "sid"), "source": source, "label": row_str(row, "label"),
        "title": row_str(row, "title"), "project": row_str(row, "project"),
        "project_name": row_str(row, "project_name"),
        "started": row.get::<_, Option<f64>>("started").ok().flatten(),
        "ended": row.get::<_, Option<f64>>("ended").ok().flatten(), "day": row_str(row, "day"),
        "n_msg": row.get::<_, i64>("n_msg").unwrap_or(0), "models": row_str(row, "models"),
        "branch": row_str(row, "branch"), "src_file": row_str(row, "src_file"),
        "artifacts": row_str(row, "artifacts"), "auto": row.get::<_, i64>("auto").unwrap_or(0),
        "open_level": open_level(&source)
    });
    let mut msgs = Vec::new();
    let mut stmt = con.prepare("select seq,role,ts,day,body as text from msg_fts where sid=? order by seq")
        .map_err(|e| e.to_string())?;
    let rows = stmt.query_map([sid], |r| Ok(json!({
        "seq": r.get::<_, i64>(0)?, "role": r.get::<_, String>(1)?,
        "ts": r.get::<_, Option<f64>>(2)?, "day": r.get::<_, String>(3)?,
        "text": r.get::<_, String>(4)?
    }))).map_err(|e| e.to_string())?;
    for m in rows.flatten() { msgs.push(m); }
    Ok(Some(json!({"session": meta, "messages": msgs})))
}

fn meta_snippet(hit: &SearchHit, terms: &[String]) -> String {
    let low: Vec<String> = terms.iter().map(|t| t.to_lowercase()).collect();
    let mut cands = vec![hit.title.clone(), hit.project.clone()];
    cands.extend(hit.artifacts.iter().cloned());
    for val in cands {
        let v = val.split('\n').next().unwrap_or("");
        if !v.is_empty() && low.iter().any(|t| v.to_lowercase().contains(t)) {
            return make_snippet(v, terms);
        }
    }
    String::new()
}

pub fn search(con: &Connection, q: &str, o: &SearchOpts) -> Result<Vec<SearchHit>, String> {
    let terms = split_terms(q);
    if terms.is_empty() { return Ok(Vec::new()); }
    let mut per = Vec::new();
    for t in &terms { per.push(term_hits(con, t, o)?); }
    let mut cand: BTreeSet<String> = per[0].0.keys().cloned().collect();
    for (counts, _) in per.iter().skip(1) { cand.retain(|s| counts.contains_key(s)); }
    if cand.is_empty() && terms.len() == 1 && terms[0].chars().count() >= 6
        && terms[0].chars().all(is_cjk) {
        let blocks: Vec<String> = cjk_blocks(&terms[0]).into_iter().filter(|b| b.chars().count() >= 3).collect();
        if blocks.len() >= 2 {
            per = blocks.iter().map(|b| term_hits(con, b, o).unwrap_or_default()).collect();
            let mut seen = std::collections::HashMap::new();
            for (counts, _) in &per { for sid in counts.keys() { *seen.entry(sid.clone()).or_insert(0) += 1; } }
            cand = seen.into_iter().filter(|(_, n)| *n >= 2).map(|(s, _)| s).collect();
        }
    }
    let (scope, ps) = scope_sql(o, "s");
    if !scope.is_empty() {
        let sql = format!("select s.sid from session s where 1=1{scope}");
        let mut allowed = HashSet::new();
        if let Ok(mut stmt) = con.prepare(&sql) {
            if let Ok(rows) = stmt.query_map(params_from_iter(ps.iter()), |r| r.get::<_, String>(0)) {
                allowed.extend(rows.flatten());
            }
        }
        cand.retain(|s| allowed.contains(s));
    }
    if let Some(p) = &o.project {
        let mut keep = HashSet::new();
        if let Ok(mut stmt) = con.prepare("select sid from session where project_name=?") {
            if let Ok(rows) = stmt.query_map([p], |r| r.get::<_, String>(0)) { keep.extend(rows.flatten()); }
        }
        cand.retain(|s| keep.contains(s));
    }
    if let Some(needle) = &o.project_query {
        let needle = needle.to_lowercase().replace('\\', "/");
        let mut keep = HashSet::new();
        if let Ok(mut stmt) = con.prepare("select sid,project,project_name from session") {
            if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, row_str(r, "project"), row_str(r, "project_name")))) {
                for (sid, p, pn) in rows.flatten() {
                    if p.to_lowercase().replace('\\', "/").contains(&needle) || pn.to_lowercase().contains(&needle) { keep.insert(sid); }
                }
            }
        }
        cand.retain(|s| keep.contains(s));
    }
    if cand.is_empty() { return Ok(Vec::new()); }
    let ids: Vec<String> = cand.iter().cloned().collect();
    let marks = vec!["?"; ids.len()].join(",");
    let mut auto = HashSet::new();
    if let Ok(mut stmt) = con.prepare(&format!("select sid from session where auto=1 and sid in ({marks})")) {
        if let Ok(rows) = stmt.query_map(params_from_iter(ids.iter()), |r| r.get::<_, String>(0)) { auto.extend(rows.flatten()); }
    }
    if o.hide_auto { cand.retain(|s| !auto.contains(s)); }
    if cand.is_empty() { return Ok(Vec::new()); }
    let mut scored = Vec::new();
    for sid in cand {
        let mut score = 0.0f64; let mut hits = 0i64;
        for (counts, meta) in &per {
            let n = *counts.get(&sid).unwrap_or(&0);
            hits += n; score += n.min(20) as f64 + if meta.contains(&sid) { 6.0 } else { 0.0 };
        }
        if auto.contains(&sid) { score *= 0.35; }
        scored.push((score, hits, sid));
    }
    if matches!(o.sort.as_str(), "time" | "time_asc") {
        let mut times = std::collections::HashMap::new();
        if let Ok(mut stmt) = con.prepare("select sid,ended,started from session") {
            if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<f64>>(1).ok().flatten(), r.get::<_, Option<f64>>(2).ok().flatten()))) {
                for (sid, e, s) in rows.flatten() {
                    let t = e.filter(|x| *x != 0.0).or(s).unwrap_or(0.0);
                    times.insert(sid, t);
                }
            }
        }
        scored.sort_by(|a, b| {
            let ta = *times.get(&a.2).unwrap_or(&0.0); let tb = *times.get(&b.2).unwrap_or(&0.0);
            let ord = ta.partial_cmp(&tb).unwrap_or(std::cmp::Ordering::Equal);
            if o.sort == "time" { ord.reverse() } else { ord }
        });
    } else {
        scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    }
    let limit = o.limit.clamp(1, 300);
    scored.truncate(limit);
    let sids: Vec<String> = scored.iter().map(|x| x.2.clone()).collect();
    let snips = fetch_snippets(con, &terms, &sids)?;
    let mut out = Vec::new();
    for (score, hits, sid) in scored {
        let mut stmt = con.prepare("select * from session where sid=?").map_err(|e| e.to_string())?;
        let rows = stmt.query_map([&sid], |r| Ok(SearchHit {
            sid: row_str(r, "sid"), source: row_str(r, "source"), label: row_str(r, "label"),
            title: row_str(r, "title"), project: row_str(r, "project"), project_name: row_str(r, "project_name"),
            started: r.get::<_, Option<f64>>("started").ok().flatten(),
            ended: r.get::<_, Option<f64>>("ended").ok().flatten(), day: row_str(r, "day"),
            n_msg: r.get::<_, i64>("n_msg").unwrap_or(0),
            models: row_str(r, "models").split(',').filter(|s| !s.is_empty()).map(str::to_string).collect(),
            branch: row_str(r, "branch"), src_file: row_str(r, "src_file"),
            artifacts: row_str(r, "artifacts").split('\n').filter(|s| !s.is_empty()).map(str::to_string).collect(),
            hits, score, auto: if auto.contains(&sid) { 1 } else { 0 },
            open_level: open_level(&row_str(r, "source")).into(),
            snippets: snips.get(&sid).cloned().unwrap_or_default(),
        })).map_err(|e| e.to_string())?;
        if let Some(mut h) = rows.flatten().next() {
            if h.snippets.is_empty() {
                let html = meta_snippet(&h, &terms);
                if !html.is_empty() {
                    h.snippets.push(Snippet { role: "meta".into(), ts: h.ended.or(h.started), day: h.day.clone(), html });
                }
            }
            out.push(h);
        };
    }
    Ok(out)
}

fn sig(path: &Path) -> Option<String> {
    let m = std::fs::metadata(path).ok()?;
    let t = m.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some(format!("{t}:{}", m.len()))
}

fn walk(root: &Path, ext: &str, out: &mut Vec<PathBuf>) {
    if root.is_file() {
        if root.extension().and_then(|s| s.to_str()) == Some(ext) { out.push(root.to_path_buf()); }
        return;
    }
    let Ok(rd) = std::fs::read_dir(root) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            let skip = matches!(p.file_name().and_then(|s| s.to_str()),
                Some("node_modules" | ".git" | "vendor_imports" | "backups_state" | "skills" | "plugins"));
            if !skip { walk(&p, ext, out); }
        } else if p.extension().and_then(|s| s.to_str()) == Some(ext) {
            out.push(p);
        }
    }
}

/// 自动发现只允许固定深度和总预算，不能像 `walk` 那样扫整棵 AppData 树。
const AUTO_BUDGET: Duration = Duration::from_secs(6);
const AUTO_DB_LIMIT: usize = 24;
const AUTO_SNIFF_LIMIT: usize = 80;
const SCAN_SKIP: &[&str] = &[".agents", ".cache", ".config", ".local", ".npm", ".cargo", ".conda", ".android"];
const AGENTISH: &[&str] = &[
    "chat", "agent", "cli", "code", "copilot", "llm", "gpt", "claude", "codex",
    "gemini", "grok", "marvis", "mimo", "dsh", "qoder", "qwen", "trae", "workbuddy",
    "catpaw", "deepseek", "kimi", "minimax", "doubao", "cursor", "windsurf", "aider",
    "claw", "buddy", "opencode", "zcode", "genie", "solob", "session", "conversation",
];

fn walk_limited(root: &Path, ext: &str, depth: usize, limit: usize,
                out: &mut Vec<PathBuf>, deadline: Instant) -> bool {
    if out.len() >= limit { return false; }
    if Instant::now() >= deadline { return false; }
    if root.is_file() {
        if root.extension().and_then(|s| s.to_str()) == Some(ext) { out.push(root.to_path_buf()); }
        return true;
    }
    let Ok(rd) = std::fs::read_dir(root) else { return true };
    for e in rd.flatten() {
        if out.len() >= limit || Instant::now() >= deadline { return false; }
        let p = e.path();
        if p.is_dir() {
            let skip = matches!(p.file_name().and_then(|s| s.to_str()),
                Some("node_modules" | ".git" | "vendor_imports" | "backups_state" | "skills" | "plugins"));
            if depth > 0 && !skip && !walk_limited(&p, ext, depth - 1, limit, out, deadline) {
                return false;
            }
        } else if p.extension().and_then(|s| s.to_str()) == Some(ext) {
            out.push(p);
        }
    }
    true
}

fn has_ext_before(root: &Path, ext: &str, depth: usize, deadline: Instant) -> bool {
    let mut out = Vec::new();
    walk_limited(root, ext, depth, 1, &mut out, deadline);
    !out.is_empty()
}

fn looks_like_agent(name: &str, dir: &Path) -> bool {
    let low = name.to_ascii_lowercase();
    AGENTISH.iter().any(|t| low.contains(t))
        || ["sessions", "projects", "chats", "db"].iter().any(|s| dir.join(s).is_dir())
}

fn source_files(s: &Source) -> Vec<PathBuf> {
    let exts: &[&str] = match s.kind.as_str() {
        "opencode_db" | "copilot_db" | "gemini_db" => &["db"],
        "dsh_jsonl_zst" => &["zst", "zstd"],
        _ => &["jsonl"],
    };
    let mut out = Vec::new();
    for r in &s.roots { for ext in exts { walk(r, ext, &mut out); } }
    out.sort(); out.dedup(); out
}

fn sniff_db_kind(path: &Path) -> Option<&'static str> {
    let con = Connection::open_with_flags(path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX).ok()?;
    let mut stmt = con.prepare("select name from sqlite_master where type='table'").ok()?;
    let names: HashSet<String> = stmt.query_map([], |r| r.get::<_, String>(0)).ok()?
        .flatten().collect();
    if names.contains("conversation_summaries") { Some("gemini_db") }
    else if names.contains("turns") && names.contains("sessions") { Some("copilot_db") }
    else if names.contains("session") && names.contains("message") { Some("opencode_db") }
    else { None }
}

pub fn discover_sources(home: &Path, appdata: &Path) -> Vec<Source> {
    let deadline = Instant::now() + AUTO_BUDGET;
    let mut out: Vec<Source> = Vec::new();
    let mut seen = HashSet::new();
    let mut root_owner: std::collections::HashMap<PathBuf, usize> = std::collections::HashMap::new();
    let mut add = |sid: &str, label: &str, kind: &str, roots: Vec<PathBuf>| {
        let roots: Vec<PathBuf> = roots.into_iter().filter(|p| p.exists()).collect();
        if roots.is_empty() { return; }
        let canonical: Vec<PathBuf> = roots.iter().map(|p| p.canonicalize().unwrap_or_else(|_| p.clone())).collect();
        // `.qoder-cn` 这类自动发现与显式 qoder-cn 指向同一 projects 目录，
        // 不能只按 sid 去重，否则首扫会把同一批文件扫两遍；显式来源覆盖自动来源。
        if let Some(&idx) = canonical.iter().find_map(|p| root_owner.get(p)) {
            out[idx].sid = sid.into();
            out[idx].label = label.into();
            out[idx].kind = kind.into();
            out[idx].roots = roots;
            for p in canonical { root_owner.insert(p, idx); }
            return;
        }
        if seen.insert(sid.to_string()) {
            let idx = out.len();
            for p in canonical { root_owner.insert(p, idx); }
            out.push(Source { sid: sid.into(), label: label.into(), kind: kind.into(), roots });
        }
    };
    if let Ok(rd) = std::fs::read_dir(home) {
        for e in rd.flatten() {
            let p = e.path();
            let Some(name) = p.file_name().and_then(|s| s.to_str()) else { continue };
            let projects = p.join("projects");
            if p.is_dir() && name.starts_with('.') && !SCAN_SKIP.contains(&name)
                && projects.is_dir() && has_ext_before(&projects, "jsonl", 2, deadline) {
                add(name, name, "claude_jsonl", vec![projects]);
            }
        }
    }
    add("codex", "Codex", "codex_jsonl", vec![home.join(".codex/sessions"), home.join(".codex/archived_sessions")]);
    add("codex-desktop", "ChatGPT", "codex_jsonl", vec![appdata.join("Codex/web/Codex")]);
    add("opencode", "opencode", "opencode_db", vec![home.join(".local/share/opencode/opencode.db")]);
    add("zcode", "ZCode", "opencode_db", vec![home.join(".zcode/cli/db/db.sqlite")]);
    add("dsh", "DeepSeek DSH", "dsh_jsonl_zst", vec![home.join(".dsh/sessions")]);
    add("antigravity", "Antigravity", "gemini_db",
        vec![home.join(".gemini/antigravity/conversation_summaries.db")]);
    let astudio = std::env::var_os("AGENTFIND_ASTUDIO_HOME").map(PathBuf::from)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p)
            .join("Programs/AStudio Data/acode-home-overlay/sessions")))
        .or_else(|| ["D", "E", "F", "G", "C"].iter().map(|d| PathBuf::from(format!(
            "{d}:/Artificial_Intelligence/AStudio Data/acode-home-overlay/sessions")))
            .find(|p| p.exists()));
    if let Some(root) = astudio { add("astudio", "AStudio", "astudio_rollout", vec![root]); }
    add("trae-cn", "TraeWork CN", "trae_memory", vec![home.join(".trae-cn/memory/projects")]);
    add("vscode-copilot", "VS Code Copilot", "copilot_db",
        vec![appdata.join("Code/User/globalStorage/github.copilot-chat")]);
    // 这些产品沿用 projects/*/*.jsonl，可直接复用 claude_jsonl 扫描器。
    for (sid, label, root) in [
        ("qoder", "Qoder", home.join(".qoder/projects")),
        ("qoder-cn", "Qoder CN", home.join(".qoder-cn/projects")),
        ("qoder-cn-ide", "Qoder CN IDE", home.join(".qoder-cn-ide/projects")),
        ("workbuddy", "WorkBuddy", home.join(".workbuddy/projects")),
        ("workbuddy-intl", "WorkBuddy 国际版", home.join(".workbuddy-ai/projects")),
        ("qwenwork", "千问办公", home.join(".qwenworkcn/projects")),
        ("codebuddy", "CodeBuddy", home.join(".codebuddy/projects")),
        ("codebuddy-cn", "CodeBuddy CN", home.join(".codebuddy-cn/projects")),
    ] { add(sid, label, "claude_jsonl", vec![root]); }
    add("catpaw", "妙手", "claude_jsonl",
        vec![home.join(".catpaw/projects"), home.join(".meituan-catpaw/projects")]);
    drop(add);
    // 按形状发现新 Agent；已知源已占用的 sid 由 seen 去重。
    let mut candidates = Vec::new();
    for base in [home, appdata] {
        if let Ok(rd) = std::fs::read_dir(base) {
            candidates.extend(rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()));
        }
    }
    let mut sniffed = 0usize;
    for dir in candidates {
        if Instant::now() >= deadline || sniffed > AUTO_SNIFF_LIMIT { break; }
        let Some(name) = dir.file_name().and_then(|s| s.to_str()) else { continue };
        if seen.contains(name) || SCAN_SKIP.contains(&name) || matches!(name,
            ".git" | "node_modules" | "skills" | "plugins" | "vendor_imports" | "backups_state") {
            continue;
        }
        if !looks_like_agent(name, &dir) { continue; }
        let projects = dir.join("projects");
        if projects.is_dir() && has_ext_before(&projects, "jsonl", 2, deadline) {
            if seen.insert(name.into()) { out.push(Source { sid: name.into(), label: name.into(), kind: "claude_jsonl".into(), roots: vec![projects] }); }
            continue;
        }
        let sessions = dir.join("sessions");
        if sessions.is_dir() {
            if has_ext_before(&sessions, "zst", 3, deadline) || has_ext_before(&sessions, "zstd", 3, deadline) {
                if seen.insert(name.into()) { out.push(Source { sid: name.into(), label: name.into(), kind: "dsh_jsonl_zst".into(), roots: vec![sessions] }); }
                continue;
            }
            if has_ext_before(&sessions, "jsonl", 3, deadline) {
                if seen.insert(name.into()) { out.push(Source { sid: name.into(), label: name.into(), kind: "codex_jsonl".into(), roots: vec![sessions] }); }
                continue;
            }
        }
        let mut dbs = Vec::new();
        walk_limited(&dir, "db", 3, AUTO_DB_LIMIT, &mut dbs, deadline);
        for db in dbs.into_iter().filter(|p| p.is_file()) {
            sniffed += 1;
            if let Some(kind) = sniff_db_kind(&db) {
                if seen.insert(name.into()) { out.push(Source { sid: name.into(), label: name.into(), kind: kind.into(), roots: vec![db] }); }
                break;
            }
            if sniffed > AUTO_SNIFF_LIMIT || Instant::now() >= deadline { break; }
        }
    }
    out
}

fn drop_session(con: &Connection, sid: &str) -> Result<(), String> {
    con.execute("delete from msg_fts where sid=?1", params![sid]).map_err(|e| e.to_string())?;
    con.execute("delete from session where sid=?1", params![sid]).map_err(|e| e.to_string())?;
    con.execute("delete from desktop_signal where sid=?1", params![sid]).map_err(|e| e.to_string())?;
    Ok(())
}

fn drop_file_sessions(con: &Connection, path: &str) -> Result<(), String> {
    let sids: Vec<String> = {
        let mut stmt = con.prepare("select sid from session where src_file=?1").map_err(|e| e.to_string())?;
        let rows = stmt.query_map([path], |r| r.get::<_, String>(0)).map_err(|e| e.to_string())?;
        rows.flatten().collect()
    };
    for sid in sids { drop_session(con, &sid)?; }
    Ok(())
}

/// 每个文件一批提交。单个 Qoder 归档可能很大，按文件提交才能让 WAL 在下一文件前
/// checkpoint；索引是可重建缓存，崩溃时最多丢当前文件。
const COMMIT_EVERY_FILES: usize = 1;

/// 增量刷新：mtime+size 未变就不解析；变了才重读，并删掉该文件不再出现的会话。
pub fn refresh(con: &Connection, sources: &[Source], force: bool) -> Result<RefreshStats, String> {
    refresh_with_progress(con, sources, force, FILE_SCAN_BUDGET, true, true, false, None, &mut |_| {})
}

/// 带逐来源/逐文件进度、单文件时间上限和大文件 offset 续建。
/// `include_subagents=false` 用于首扫；子代理下一轮再用独立 sid 补索引。
/// `write_fts=false` 只建 session 骨架，正文由 `refresh_fts_with_progress` 后台补写。
pub fn refresh_with_progress(con: &Connection, sources: &[Source], force: bool, file_budget: Duration,
    include_subagents: bool, write_fts: bool, fast_header: bool, since: Option<SystemTime>,
    progress: &mut dyn FnMut(ScanProgress)) -> Result<RefreshStats, String> {
    configure_writer(con)?;
    ensure_schema(con)?;
    let started = Instant::now();
    let mut stats = RefreshStats::default();
    let mut seen = HashSet::new();
    let existing: std::collections::HashMap<String, (String, u64, bool)> = if force { Default::default() } else {
        let mut stmt = con.prepare("select path,sig,coalesce(offset,0),coalesce(done,1) from file").map_err(|e| e.to_string())?;
        let mut map = std::collections::HashMap::new();
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?)))
            .map_err(|e| e.to_string())?;
        for row in rows.flatten() { map.insert(row.0, (row.1, row.2.max(0) as u64, row.3 != 0)); }
        map
    };
    con.execute_batch("begin").map_err(|e| e.to_string())?;
    let mut pending = 0usize;
    let mut checked_files = 0usize;
    let run = (|| -> Result<(), String> {
        if force { con.execute("delete from file", []).map_err(|e| e.to_string())?; }
        let source_total = sources.len();
        for (source_index, s) in sources.iter().enumerate() {
            let files: Vec<PathBuf> = source_files(s).into_iter()
                .filter(|f| include_subagents || !is_subagent_path(f))
                .filter(|f| since.map_or(true, |t| std::fs::metadata(f).and_then(|m| m.modified()).is_ok_and(|m| m >= t)))
                .collect();
            let file_total = files.len();
            for (file_index, f) in files.into_iter().enumerate() {
                progress(ScanProgress {
                    source_sid: s.sid.clone(), source_label: s.label.clone(),
                    source_root: s.roots.first().cloned().unwrap_or_default(),
                    source_index: source_index + 1, source_total,
                    file: f.clone(), file_index: file_index + 1, file_total,
                });
                let sp = f.to_string_lossy().into_owned();
                seen.insert(sp.clone());
                let sg = sig(&f).ok_or_else(|| format!("读不到文件签名：{sp}"))?;
                let prev = existing.get(&sp).cloned();
                let sig_same = prev.as_ref().is_some_and(|(ps, _, _)| ps == &sg);
                if sig_same && prev.as_ref().is_some_and(|(_, _, done)| *done) { stats.skipped += 1; continue; }
                if !sig_same { drop_file_sessions(con, &sp)?; }
                if prev.is_some() && !sig_same { stats.updated += 1; } else if prev.is_none() { stats.new += 1; }
                let start_offset = if sig_same { prev.as_ref().map(|(_, o, _)| *o).unwrap_or(0) } else { 0 };
                // 整文件解析的类型没有续读能力，给多少时间都只能一次读完；按体积给足预算
                // （zstd 归档按展开量估算），否则大文件每轮从头重试、永远进不了索引。
                let chunked = !is_whole_file_kind(&s.kind);
                let deadline = Instant::now() + if chunked { file_budget_for(&f, file_budget) } else { whole_file_budget_for(&f, file_budget) };
                let header_only = chunked && fast_header && is_claude_like(&s.kind);
                if header_only {
                    let p = parse_transcript_header(&f, &s.sid, &s.label);
                    index_parsed_skeleton(con, &[p], true)?;
                    let len = std::fs::metadata(&f).map(|m| m.len()).unwrap_or(0);
                    con.execute("insert or replace into file(path,sig,source,offset,done,body_offset,body_done) values(?1,?2,?3,?4,1,0,0)",
                        params![sp, sg, s.sid, len as i64]).map_err(|e| e.to_string())?;
                } else if chunked {
                    let chunk = parse_transcript_chunk(&f, &s.sid, &s.label, start_offset, Some(deadline));
                    if chunk.next_offset == start_offset && chunk.timed_out { stats.timed_out += 1; continue; }
                    let claude_like = is_claude_like(&s.kind);
                    if claude_like {
                        // Claude / Codex 走两阶段：阶段一只写骨架，正文由 refresh_fts 后台补。
                        if write_fts {
                            index_parsed_append(con, &chunk.parsed, start_offset == 0)?;
                        } else {
                            index_parsed_skeleton(con, &chunk.parsed, start_offset == 0)?;
                        }
                    } else {
                        // 其它行式 jsonl（Qoder 等）没有第二阶段正文补写，续建时直接带 FTS 写入。
                        index_parsed_append(con, &chunk.parsed, start_offset == 0)?;
                    }
                    con.execute("insert or replace into file(path,sig,source,offset,done,body_offset,body_done) values(?1,?2,?3,?4,?5,0,?6)",
                        params![sp, sg, s.sid, chunk.next_offset as i64, if chunk.eof { 1 } else { 0 },
                            if claude_like && !write_fts { 0 } else if chunk.eof { 1 } else { 0 }]).map_err(|e| e.to_string())?;
                    if !chunk.eof { stats.partial += 1; }
                } else {
                    let outcome = scan_file_before(&s.kind, &f, &s.sid, &s.label, Some(deadline));
                    if outcome.timed_out { stats.timed_out += 1; continue; }
                    index_parsed(con, &outcome.parsed)?;
                    con.execute("insert or replace into file(path,sig,source,offset,done) values(?1,?2,?3,0,1)",
                        params![sp, sg, s.sid]).map_err(|e| e.to_string())?;
                }
                pending += 1;
                // 首次扫描可能覆盖数 GB 原始记录；分批提交让 WAL 能 checkpoint，
                // 崩溃时也只丢当前批次，已写入的文件签名会在下次扫描时跳过。
                if pending >= COMMIT_EVERY_FILES {
                    con.execute_batch("commit").map_err(|e| e.to_string())?;
                    con.execute_batch("begin").map_err(|e| e.to_string())?;
                    pending = 0;
                    checked_files += 1;
                    if !cfg!(test) && checked_files >= 8 {
                        checked_files = 0;
                        if let Some(free) = con.path().map(Path::new).and_then(crate::agentfind_http::free_bytes) {
                            if free < crate::agentfind_http::SCAN_MIN_FREE_BYTES {
                                return Err(format!(
                                    "磁盘空间不足（剩余 {} MB），已中止本轮索引",
                                    free / (1024 * 1024)
                                ));
                            }
                        }
                    }
                }
            }
        }
        let stale: Vec<String> = {
            let mut stmt = con.prepare("select path from file").map_err(|e| e.to_string())?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0)).map_err(|e| e.to_string())?;
            rows.flatten().filter(|p| !seen.contains(p) && !Path::new(p).exists()).collect()
        };
        for p in stale {
            let sids: Vec<String> = {
                let mut stmt = con.prepare("select sid from session where src_file=?1").map_err(|e| e.to_string())?;
                let rows = stmt.query_map([&p], |r| r.get::<_, String>(0)).map_err(|e| e.to_string())?;
                rows.flatten().collect()
            };
            for sid in sids { drop_session(con, &sid)?; }
            con.execute("delete from file where path=?1", [&p]).map_err(|e| e.to_string())?;
        }
        con.execute("insert or replace into meta(k,v) values('last_refresh',?1)",
            params![chrono::Local::now().timestamp().to_string()]).map_err(|e| e.to_string())?;
        Ok(())
    })();
    match run {
        Ok(()) => con.execute_batch("commit").map_err(|e| e.to_string())?,
        Err(e) => { let _ = con.execute_batch("rollback"); return Err(e); }
    }
    stats.secs = started.elapsed().as_secs_f64();
    Ok(stats)
}

/// 阶段二：读取阶段一留下的主会话骨架，按 body_offset 分轮补写 FTS 正文。
fn sync_session_counts(con: &Connection, items: &[Parsed]) -> Result<(), String> {
    for p in items {
        let sid = format!("{}|{}", p.source, p.sid);
        let n: i64 = con.query_row("select count(*) from msg_fts where sid=?1", [&sid], |r| r.get(0)).unwrap_or(0);
        con.execute("update session set n_msg=?1 where sid=?2", params![n, sid]).map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub fn refresh_fts_with_progress(con: &Connection, sources: &[Source], include_subagents: bool,
    file_budget: Duration, since: Option<SystemTime>, progress: &mut dyn FnMut(ScanProgress)) -> Result<RefreshStats, String> {
    configure_writer(con)?;
    ensure_schema(con)?;
    let started = Instant::now();
    let mut stats = RefreshStats::default();
    let existing: std::collections::HashMap<String, (String, u64, bool)> = {
        let mut stmt = con.prepare("select path,sig,coalesce(body_offset,0),coalesce(body_done,0) from file").map_err(|e| e.to_string())?;
        let mut map = std::collections::HashMap::new();
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?))).map_err(|e| e.to_string())?;
        for row in rows.flatten() { map.insert(row.0, (row.1, row.2.max(0) as u64, row.3 != 0)); }
        map
    };
    con.execute_batch("begin").map_err(|e| e.to_string())?;
    let source_total = sources.len();
    let run = (|| -> Result<(), String> {
        for (source_index, s) in sources.iter().enumerate() {
            if !matches!(s.kind.as_str(), "claude_jsonl" | "codex_jsonl") { continue; }
            let files: Vec<PathBuf> = source_files(s).into_iter()
                .filter(|f| include_subagents || !is_subagent_path(f))
                .filter(|f| since.map_or(true, |t| std::fs::metadata(f).and_then(|m| m.modified()).is_ok_and(|m| m >= t)))
                .collect();
            let file_total = files.len();
            for (file_index, f) in files.into_iter().enumerate() {
                let sp = f.to_string_lossy().into_owned();
                let Some((sg, body_offset, body_done)) = existing.get(&sp).cloned() else { continue };
                if body_done { continue; }
                if sig(&f).as_deref() != Some(sg.as_str()) { continue; }
                progress(ScanProgress { source_sid: s.sid.clone(), source_label: s.label.clone(),
                    source_root: s.roots.first().cloned().unwrap_or_default(), source_index: source_index + 1, source_total,
                    file: f.clone(), file_index: file_index + 1, file_total });
                let chunk = parse_transcript_chunk(&f, &s.sid, &s.label, body_offset, Some(Instant::now() + file_budget_for(&f, file_budget)));
                if chunk.next_offset == body_offset && chunk.timed_out { stats.timed_out += 1; continue; }
                index_fts_only(con, &chunk.parsed)?;
                sync_session_counts(con, &chunk.parsed)?;
                con.execute("update file set body_offset=?1,body_done=?2 where path=?3",
                    params![chunk.next_offset as i64, if chunk.eof { 1 } else { 0 }, sp]).map_err(|e| e.to_string())?;
                if !chunk.eof { stats.partial += 1; }
            }
        }
        Ok(())
    })();
    match run {
        Ok(()) => con.execute_batch("commit").map_err(|e| e.to_string())?,
        Err(e) => { let _ = con.execute_batch("rollback"); return Err(e); }
    }
    stats.secs = started.elapsed().as_secs_f64();
    Ok(stats)
}

pub fn rebuild(con: &Connection, sources: &[Source]) -> Result<RefreshStats, String> {
    ensure_schema(con)?;
    con.execute_batch("delete from session; delete from msg_fts; delete from file;")
        .map_err(|e| e.to_string())?;
    refresh(con, sources, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 单文件预算按体积放宽：整文件类（无续读能力）封顶 45 秒，行式封顶 10 秒。
    /// 2026-12-08 P4 首扫 17 个文件因固定 1 秒预算每轮超时——本测试钉住放宽口径。
    #[test]
    fn file_budgets_scale_with_size_and_cap() {
        let dir = tempfile::tempdir().unwrap();
        let base = Duration::from_secs(1);
        let make = |name: &str, len: u64| {
            let p = dir.path().join(name);
            let f = std::fs::File::create(&p).unwrap();
            f.set_len(len).unwrap();
            p
        };
        assert_eq!(whole_file_budget_for(&make("tiny.zst", 0), base), base);
        assert_eq!(whole_file_budget_for(&make("mid.zst", 16 * 1024 * 1024), base),
            Duration::from_secs(1 + 16));
        assert_eq!(whole_file_budget_for(&make("big.zst", 200 * 1024 * 1024), base),
            Duration::from_secs(45), "整文件类封顶 45 秒");
        assert_eq!(file_budget_for(&make("mid.jsonl", 16 * 1024 * 1024), base),
            Duration::from_secs(1 + 2), "行式每 8 MB 加 1 秒");
        assert_eq!(file_budget_for(&make("big.jsonl", 200 * 1024 * 1024), base),
            Duration::from_secs(10), "行式封顶 10 秒（可续读，无需一次读完）");
        // 文件不存在时按 0 字节处理，不 panic
        assert_eq!(whole_file_budget_for(&dir.path().join("missing.zst"), base), base);
    }

    #[test]
    fn schema_and_index_roundtrip() {
        let con = Connection::open_in_memory().unwrap();
        ensure_schema(&con).unwrap();
        let mut p = Parsed::new("s1", "claude", "Claude Code", Path::new("x.jsonl"));
        p.project = "C:\\proj".into();
        p.add(Some(1.0), "user", "hello");
        p.add(Some(2.0), "assistant", "world");
        index_parsed(&con, &[p.finish()]).unwrap();
        let n: i64 = con.query_row("select count(*) from session", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        let m: i64 = con.query_row("select count(*) from msg_fts", [], |r| r.get(0)).unwrap();
        assert_eq!(m, 2);
    }

    #[test]
    fn refresh_skips_unchanged_and_updates_only_changed_file() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("tests")
            .join("fixtures").join("agentfind-index-golden.json");
        let f: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut sources = Vec::new();
        for src in f["sources"].as_array().unwrap() {
            let p = dir.path().join(src["path"].as_str().unwrap());
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            let bytes = crate::secrets::b64_decode(src["b64"].as_str().unwrap()).unwrap();
            std::fs::write(&p, bytes).unwrap();
            sources.push(Source { sid: src["source"].as_str().unwrap().into(),
                label: src["label"].as_str().unwrap().into(),
                kind: src["kind"].as_str().unwrap().into(), roots: vec![p] });
        }
        let expect = |k: &str| -> Vec<usize> {
            f["refresh"][k].as_array().unwrap().iter()
                .map(|v| v.as_u64().unwrap() as usize).collect()
        };
        let con = Connection::open_in_memory().unwrap();
        let first = refresh(&con, &sources, false).unwrap();
        assert_eq!(vec![first.new, first.updated, first.skipped], expect("first"));
        let second = refresh(&con, &sources, false).unwrap();
        assert_eq!(vec![second.new, second.updated, second.skipped], expect("second"));

        let changed = dir.path().join("claude/transcript.jsonl");
        let mut text = std::fs::read_to_string(&changed).unwrap();
        text.push_str("\n{\"sessionId\":\"s-claude\",\"timestamp\":\"2026-01-02T03:06:05Z\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"追加一句。\"}]}}\n");
        std::fs::write(&changed, text).unwrap();
        let third = refresh(&con, &sources, false).unwrap();
        assert_eq!(vec![third.new, third.updated, third.skipped], expect("changed"));

        let rebuilt = rebuild(&con, &sources).unwrap();
        assert_eq!(vec![rebuilt.new, rebuilt.updated, rebuilt.skipped], expect("rebuild"));
        let n: i64 = con.query_row("select count(*) from session", [], |r| r.get(0)).unwrap();
        assert!(n >= 5);
    }

    #[test]
    fn refresh_reports_source_file_progress_and_times_out_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s1.jsonl");
        std::fs::write(&path, concat!(
            r#"{"sessionId":"s1","timestamp":"2026-01-02T03:00:00Z","message":{"role":"user","content":"hello progress"}}"#, "\n"
        )).unwrap();
        let sources = vec![Source { sid: "probe".into(), label: "Probe Agent".into(),
            kind: "claude_jsonl".into(), roots: vec![dir.path().to_path_buf()] }];
        let con = Connection::open_in_memory().unwrap();
        let mut seen = Vec::new();
        let stats = refresh_with_progress(&con, &sources, false, Duration::from_secs(5), true, true, false, None, &mut |p| {
            seen.push((p.source_label.clone(), p.source_sid.clone(), p.file_index, p.file_total,
                p.file.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string()));
        }).unwrap();
        assert_eq!(stats.new, 1);
        assert_eq!(stats.timed_out, 0);
        assert_eq!(seen, vec![("Probe Agent".into(), "probe".into(), 1, 1, "s1.jsonl".into())]);

        let timed = Connection::open_in_memory().unwrap();
        let zero = refresh_with_progress(&timed, &sources, false, Duration::ZERO, true, true, false, None, &mut |_| {}).unwrap();
        assert_eq!(zero.timed_out, 1);
        let files: i64 = timed.query_row("select count(*) from file", [], |r| r.get(0)).unwrap();
        assert_eq!(files, 0, "超时文件不能写签名");
    }

    #[test]
    fn qoder_like_jsonl_is_chunk_indexed_with_body() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("q1.jsonl");
        std::fs::write(&path, concat!(
            r#"{"type":"user","timestamp":"2026-12-08T01:00:00Z","sessionId":"q1","message":{"role":"user","content":[{"type":"text","text":"第一问"}]}}"#, "\n",
            r#"{"type":"assistant","timestamp":"2026-12-08T01:01:00Z","sessionId":"q1","message":{"role":"assistant","content":[{"type":"text","text":"第一答"}]}}"#, "\n"
        )).unwrap();
        let sources = vec![Source { sid: "qoder-cn".into(), label: "Qoder CN".into(),
            kind: "qoder_jsonl".into(), roots: vec![dir.path().to_path_buf()] }];
        let con = Connection::open_in_memory().unwrap();
        // 首扫阶段一：write_fts=false、fast_header=true，通用 jsonl 也必须能带正文写入
        let first = refresh_with_progress(&con, &sources, false, Duration::from_secs(5), true, false, true, None, &mut |_| {}).unwrap();
        assert_eq!(first.new, 1);
        let n: i64 = con.query_row("select n_msg from session where sid='qoder-cn|q1'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2, "两行都要进会话计数");
        let fts: i64 = con.query_row("select count(*) from msg_fts where sid='qoder-cn|q1'", [], |r| r.get(0)).unwrap();
        assert_eq!(fts, 2, "通用 jsonl 必须同时写正文，否则搜不到");
        let again = refresh_with_progress(&con, &sources, false, Duration::from_secs(5), true, false, true, None, &mut |_| {}).unwrap();
        assert_eq!(again.skipped, 1, "读完的文件按签名跳过");
    }

    #[test]
    fn file_budget_scales_with_size_and_stays_capped() {
        let dir = tempfile::tempdir().unwrap();
        let small = dir.path().join("small.jsonl");
        std::fs::write(&small, "x").unwrap();
        assert_eq!(file_budget_for(&small, FILE_SCAN_BUDGET), FILE_SCAN_BUDGET);
        let big = dir.path().join("big.jsonl");
        std::fs::write(&big, vec![0u8; 32 * 1024 * 1024]).unwrap();
        assert_eq!(file_budget_for(&big, FILE_SCAN_BUDGET), Duration::from_secs(5));
        let huge = dir.path().join("huge.jsonl");
        std::fs::write(&huge, vec![0u8; 200 * 1024 * 1024]).unwrap();
        assert_eq!(file_budget_for(&huge, FILE_SCAN_BUDGET), Duration::from_secs(10), "预算有上限");
    }

    #[test]
    fn subagents_are_deferred_and_get_independent_sids() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("p1.jsonl");
        std::fs::write(&parent, concat!(
            r#"{"sessionId":"p1","timestamp":"2026-01-02T03:00:00Z","message":{"role":"user","content":"parent prompt"}}"#, "\n"
        )).unwrap();
        let subdir = dir.path().join("p1").join("subagents");
        std::fs::create_dir_all(&subdir).unwrap();
        std::fs::write(subdir.join("agent-x.jsonl"), concat!(
            r#"{"sessionId":"p1","timestamp":"2026-01-02T03:01:00Z","message":{"role":"user","content":"child prompt"},"isSidechain":true}"#, "\n"
        )).unwrap();
        let sources = vec![Source { sid: "probe".into(), label: "Probe Agent".into(),
            kind: "claude_jsonl".into(), roots: vec![dir.path().to_path_buf()] }];
        let con = Connection::open_in_memory().unwrap();
        let main = refresh_with_progress(&con, &sources, false, Duration::from_secs(5), false, true, false, None, &mut |_| {}).unwrap();
        assert_eq!(main.new, 1);
        let one: i64 = con.query_row("select count(*) from session", [], |r| r.get(0)).unwrap();
        assert_eq!(one, 1, "首扫只允许主会话");
        let child = refresh_with_progress(&con, &sources, false, Duration::from_secs(5), true, true, false, None, &mut |_| {}).unwrap();
        assert_eq!(child.new, 1);
        let two: i64 = con.query_row("select count(*) from session", [], |r| r.get(0)).unwrap();
        assert_eq!(two, 2, "父会话和子代理必须各自保留");
        let parent_n: i64 = con.query_row("select n_msg from session where sid='probe|p1'", [], |r| r.get(0)).unwrap();
        let child_n: i64 = con.query_row("select n_msg from session where sid='probe|p1::agent:agent-x'", [], |r| r.get(0)).unwrap();
        assert_eq!((parent_n, child_n), (1, 1));
        let fts: i64 = con.query_row("select count(*) from msg_fts", [], |r| r.get(0)).unwrap();
        assert_eq!(fts, 2, "父会话和子代理消息都必须进 FTS");
    }

    #[test]
    fn skeleton_then_fts_phase_writes_body_later() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s1.jsonl");
        std::fs::write(&path, concat!(
            r#"{"sessionId":"s1","timestamp":"2026-01-02T03:00:00Z","message":{"role":"user","content":"first"}}"#, "\n",
            r#"{"sessionId":"s1","timestamp":"2026-01-02T03:01:00Z","message":{"role":"assistant","content":"second"}}"#, "\n"
        )).unwrap();
        let sources = vec![Source { sid: "probe".into(), label: "Probe Agent".into(),
            kind: "claude_jsonl".into(), roots: vec![dir.path().to_path_buf()] }];
        let con = Connection::open_in_memory().unwrap();
        refresh_with_progress(&con, &sources, false, Duration::from_secs(5), true, false, true, None, &mut |_| {}).unwrap();
        let n: i64 = con.query_row("select n_msg from session where sid='probe|s1'", [], |r| r.get(0)).unwrap();
        let fts: i64 = con.query_row("select count(*) from msg_fts", [], |r| r.get(0)).unwrap();
        assert_eq!((n, fts), (0, 0), "阶段一只写占位骨架");
        refresh_fts_with_progress(&con, &sources, true, Duration::from_secs(5), None, &mut |_| {}).unwrap();
        let fts: i64 = con.query_row("select count(*) from msg_fts", [], |r| r.get(0)).unwrap();
        let n: i64 = con.query_row("select n_msg from session where sid='probe|s1'", [], |r| r.get(0)).unwrap();
        assert_eq!((fts, n), (2, 2), "阶段二补写正文并回填 n_msg");
    }

    #[test]
    fn transcript_chunk_resumes_from_byte_offset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p1.jsonl");
        let body = concat!(
            r#"{"sessionId":"p1","timestamp":"2026-01-02T03:00:00Z","message":{"role":"user","content":"first"}}"#, "\n",
            r#"{"sessionId":"p1","timestamp":"2026-01-02T03:01:00Z","message":{"role":"assistant","content":"second"}}"#, "\n"
        );
        std::fs::write(&path, body).unwrap();
        let first = parse_transcript_chunk(&path, "probe", "Probe", 0, None);
        assert!(first.eof);
        assert_eq!(first.next_offset, body.len() as u64);
        assert_eq!(first.parsed[0].messages.len(), 2);
        let again = parse_transcript_chunk(&path, "probe", "Probe", first.next_offset, None);
        assert!(again.eof);
        assert!(again.parsed.is_empty());
    }

    #[test]
    fn astudio_parser_reads_rollout() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout-1.jsonl");
        let raw = [
            r#"{"type":"session_meta","timestamp":"2026-01-02T03:00:00Z","payload":{"session_id":"ast1","cwd":"C:\\ast"}}"#,
            r#"{"type":"event_msg","timestamp":"2026-01-02T03:01:00Z","payload":{"type":"user_message","message":"hello AStudio"}}"#,
            r#"{"type":"event_msg","timestamp":"2026-01-02T03:02:00Z","payload":{"type":"agent_message","message":"hi"}}"#,
            r#"{"type":"response_item","timestamp":"2026-01-02T03:03:00Z","payload":{"type":"function_call","name":"run","arguments":"{\"cmd\":\"dir\"}"}}"#,
        ].join("\n");
        std::fs::write(&path, raw).unwrap();
        let out = parse_astudio(&path, "astudio", "AStudio");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].sid, "ast1");
        assert_eq!(out[0].project, "C:\\ast");
        assert_eq!(out[0].messages.len(), 3);
        assert_eq!(out[0].messages[0].role, "user");
        assert_eq!(out[0].messages[1].text, "hi");
        assert!(out[0].messages[2].text.contains("dir"));
    }

    #[test]
    fn gemini_parser_reads_summaries_and_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conversation_summaries.db");
        let con = Connection::open(&path).unwrap();
        con.execute_batch("create table conversation_summaries(conversation_id text,title text,preview text,step_count integer,last_modified_time real,workspace_uris text);\ncreate table conversations_fts(conversation_id text,chunk_index integer,user_body text,agent_body text);").unwrap();
        con.execute("insert into conversation_summaries values('g1','Gemini 会话','',1,1767323045,'[\"file:///C:/proj/demo\"]')", []).unwrap();
        con.execute("insert into conversations_fts values('g1',0,'你好','你好，有什么可以帮你？')", []).unwrap();
        drop(con);
        let out = parse_gemini(&path, "antigravity", "Antigravity");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].sid, "g1");
        assert_eq!(out[0].project, "demo");
        assert_eq!(out[0].messages.len(), 2);
        assert_eq!(out[0].messages[0].role, "user");
        assert_eq!(out[0].messages[0].text, "你好");
    }

    #[test]
    fn dsh_parser_reads_zstd_session() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.v1.jsonl.zst");
        let raw = [
            r#"{"type":"session","id":"dsh1","cwd":"C:\\dsh","createdAt":"2026-01-02T03:00:00Z"}"#,
            r#"{"type":"message","time":"2026-01-02T03:01:00Z","data":{"role":"user","content":"hello DSH"}}"#,
            r#"{"type":"message","time":"2026-01-02T03:02:00Z","data":{"role":"assistant","content":[{"type":"text","text":"hi"}]}}"#,
        ].join("\n");
        std::fs::write(&path, zstd::encode_all(raw.as_bytes(), 3).unwrap()).unwrap();
        let out = parse_dsh(&path, "dsh", "DeepSeek DSH");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].sid, "dsh1");
        assert_eq!(out[0].project, "C:\\dsh");
        assert_eq!(out[0].messages.len(), 2);
        assert_eq!(out[0].messages[0].role, "user");
        assert_eq!(out[0].messages[1].text, "hi");
    }

    #[test]
    fn discover_sources_finds_core_five() {
        let home = tempfile::tempdir().unwrap();
        let app = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".claude/projects/p")).unwrap();
        std::fs::write(home.path().join(".claude/projects/p/s.jsonl"), b"{}").unwrap();
        std::fs::create_dir_all(home.path().join(".codex/sessions")).unwrap();
        std::fs::write(home.path().join(".codex/sessions/s.jsonl"), b"{}").unwrap();
        std::fs::create_dir_all(home.path().join(".qoder/projects/p")).unwrap();
        std::fs::write(home.path().join(".qoder/projects/p/s.jsonl"), b"{}").unwrap();
        std::fs::create_dir_all(home.path().join(".workbuddy/projects/p")).unwrap();
        std::fs::write(home.path().join(".workbuddy/projects/p/s.jsonl"), b"{}").unwrap();
        std::fs::create_dir_all(home.path().join(".local/share/opencode")).unwrap();
        std::fs::write(home.path().join(".local/share/opencode/opencode.db"), b"").unwrap();
        std::fs::create_dir_all(home.path().join(".trae-cn/memory/projects/p/20260101")).unwrap();
        std::fs::write(home.path().join(".trae-cn/memory/projects/p/20260101/session_memory_x.jsonl"), b"").unwrap();
        std::fs::create_dir_all(home.path().join(".dsh/sessions/w/s1")).unwrap();
        std::fs::write(home.path().join(".dsh/sessions/w/s1/session.v1.jsonl.zst"), b"").unwrap();
        std::fs::create_dir_all(home.path().join(".gemini/antigravity")).unwrap();
        std::fs::write(home.path().join(".gemini/antigravity/conversation_summaries.db"), b"").unwrap();
        std::fs::create_dir_all(home.path().join(".newagent/projects/p")).unwrap();
        std::fs::write(home.path().join(".newagent/projects/p/s.jsonl"), b"{}").unwrap();
        std::fs::create_dir_all(home.path().join(".emptyprojects/projects")).unwrap();
        std::fs::create_dir_all(home.path().join(".newsess/sessions/w/s1")).unwrap();
        std::fs::write(home.path().join(".newsess/sessions/w/s1/session.v1.jsonl.zst"), b"").unwrap();
        std::fs::create_dir_all(home.path().join(".newagentdb")).unwrap();
        let db = Connection::open(home.path().join(".newagentdb/data.db")).unwrap();
        db.execute_batch("create table sessions(id text); create table turns(session_id text);").unwrap();
        drop(db);
        std::fs::create_dir_all(home.path().join(".randomdb")).unwrap();
        let unrelated = Connection::open(home.path().join(".randomdb/data.db")).unwrap();
        unrelated.execute_batch("create table sessions(id text); create table turns(session_id text);").unwrap();
        drop(unrelated);
        std::fs::create_dir_all(app.path().join("Code/User/globalStorage/github.copilot-chat")).unwrap();
        let got = discover_sources(home.path(), app.path());
        let kinds: HashSet<&str> = got.iter().map(|s| s.kind.as_str()).collect();
        for k in ["claude_jsonl", "codex_jsonl", "opencode_db", "trae_memory", "copilot_db", "dsh_jsonl_zst", "gemini_db"] {
            assert!(kinds.contains(k), "missing {k}: {:?}", kinds);
        }
        assert!(got.iter().any(|s| s.sid == "qoder"));
        assert!(got.iter().any(|s| s.sid == "workbuddy"));
        assert!(got.iter().any(|s| s.sid == ".newagent" && s.kind == "claude_jsonl"));
        assert!(got.iter().any(|s| s.sid == ".newsess" && s.kind == "dsh_jsonl_zst"));
        assert!(got.iter().any(|s| s.sid == ".newagentdb" && s.kind == "copilot_db"));
        assert!(!got.iter().any(|s| s.sid == ".randomdb"), "非 Agent 目录里的 .db 不应被自动发现");
        assert!(!got.iter().any(|s| s.sid == ".emptyprojects"), "空 projects 目录不应建源");
    }

    #[test]
    fn search_matches_python_golden() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("tests")
            .join("fixtures").join("agentfind-search-golden.json");
        let f: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("index.sqlite");
        std::fs::write(&db, crate::secrets::b64_decode(f["index_b64"].as_str().unwrap()).unwrap()).unwrap();
        let con = Connection::open(&db).unwrap();
        for q in f["queries"].as_array().unwrap() {
            let o = SearchOpts {
                sources: q.get("sources").and_then(Value::as_array).map(|a| a.iter()
                    .filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default(),
                day_from: q.get("day_from").and_then(Value::as_str).map(str::to_string),
                day_to: q.get("day_to").and_then(Value::as_str).map(str::to_string),
                limit: q.get("limit").and_then(Value::as_u64).unwrap_or(60) as usize,
                sort: q.get("sort").and_then(Value::as_str).unwrap_or("relevance").into(),
                hide_auto: q.get("hide_auto").and_then(Value::as_bool).unwrap_or(false),
                project: q.get("project").and_then(Value::as_str).map(str::to_string),
                project_query: q.get("project_query").and_then(Value::as_str).map(str::to_string),
            };
            let got = search(&con, q["q"].as_str().unwrap(), &o).unwrap();
            let exp = q["expected"].as_array().unwrap();
            assert_eq!(got.len(), exp.len(), "query {}", q["q"]);
            for (g, e) in got.iter().zip(exp) {
                let v = serde_json::to_value(g).unwrap();
                for k in ["sid", "source", "label", "title", "project", "project_name",
                          "started", "ended", "day", "n_msg", "models", "branch", "src_file",
                          "artifacts", "hits", "auto", "open_level", "snippets"] {
                    assert_eq!(v[k], e[k], "query {} field {k}", q["q"]);
                }
                assert_eq!(v["score"].as_f64(), e["score"].as_f64(), "query {} score", q["q"]);
            }
        }
    }

    #[test]
    fn time_sort_falls_back_to_started_when_ended_zero() {
        let con = Connection::open_in_memory().unwrap();
        let mk = |sid: &str, started: f64| Parsed {
            sid: sid.into(), source: "codex".into(), label: "Codex CLI".into(),
            title: "hello".into(), started: Some(started), ended: Some(0.0),
            messages: vec![Message { ts: Some(started), role: "user".into(), text: "hello".into() }],
            ..Default::default()
        };
        index_parsed(&con, &[mk("a", 100.0), mk("b", 200.0)]).unwrap();
        let hits = search(&con, "hello", &SearchOpts { sort: "time".into(), limit: 10, ..Default::default() }).unwrap();
        assert_eq!(hits.iter().map(|h| h.sid.as_str()).collect::<Vec<_>>(), vec!["codex|b", "codex|a"]);
    }

    #[test]
    fn desktop_signal_matches_protocol_boundaries() {
        let choice = json!({"type":"function_call","name":"ask_user_question","id":"c1",
            "input":{"questions":[{"question":"选哪个方案？"}]}});
        let s = desktop_signal(None, &choice, Some(100.0)).unwrap();
        assert_eq!((s.kind.as_str(), s.summary.as_str(), s.call_id.as_str()),
            ("choice", "选哪个方案？", "c1"));

        let done = json!({"type":"task_complete","last_agent_message":"已经完成"});
        let s = desktop_signal(None, &done, Some(101.0)).unwrap();
        assert_eq!((s.kind.as_str(), s.summary.as_str()), ("complete", "已经完成"));

        let running = json!({"type":"user_message"});
        let s = desktop_signal(None, &running, Some(102.0)).unwrap();
        assert_eq!(s.kind, "running");

        let prev = Signal { ts: 50.0, kind: "choice".into(), summary: "旧".into(), call_id: "c2".into() };
        let reply = json!({"type":"function_call_result","call_id":"c2","output":"ok"});
        let s = desktop_signal(Some(&prev), &reply, Some(103.0)).unwrap();
        assert_eq!((s.kind.as_str(), s.ts), ("running", 103.0));

        let side = json!({"type":"user_message","isSidechain":true});
        assert_eq!(desktop_signal(Some(&prev), &side, Some(104.0)), Some(prev));
    }

    #[test]
    fn golden_file_matches_python_index() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("tests")
            .join("fixtures").join("agentfind-index-golden.json");
        let f: Value = serde_json::from_str(&std::fs::read_to_string(&root).expect("read golden"))
            .expect("golden json");
        let dir = tempfile::tempdir().unwrap();
        for src in f["sources"].as_array().unwrap() {
            let path = dir.path().join(src["path"].as_str().unwrap());
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let bytes = crate::secrets::b64_decode(src["b64"].as_str().unwrap()).unwrap();
            std::fs::write(&path, bytes).unwrap();
            let got = scan_file(src["kind"].as_str().unwrap(), &path,
                src["source"].as_str().unwrap(), src["label"].as_str().unwrap());
            let mut got: Value = serde_json::to_value(&got).unwrap();
            if let Some(a) = got.as_array_mut() {
                for p in a { p["src_file"] = json!(""); }
            }
            assert_eq!(got, src["expected"], "{} 的 Rust index 与 Python 不一致", src["kind"]);
        }
    }
}
