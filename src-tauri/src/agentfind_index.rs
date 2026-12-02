// T20 AF-1：AgentFind 索引库 schema + 五类来源扫描器。
//
// 本模块只负责「源文件 → Parsed → index.sqlite」；HTTP/搜索/桌面 feed 仍由 Python
// 服务提供，后续 AF-2/AF-3 再迁。

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::Path;

pub const SCHEMA: &str = r#"
create table if not exists meta(k text primary key, v text);
create table if not exists file(path text primary key, sig text, source text);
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
    con.execute_batch(SCHEMA).map_err(|e| format!("创建 AgentFind 索引 schema 失败：{e}"))
}

/// 把一批 Parsed 写进 session/desktop_signal/msg_fts。
pub fn index_parsed(con: &Connection, items: &[Parsed]) -> Result<(), String> {
    ensure_schema(con)?;
    for p in items {
        let sid = format!("{}|{}", p.source, p.sid);
        con.execute("delete from desktop_signal where sid=?1", params![sid]).ok();
        con.execute("delete from msg_fts where sid=?1", params![sid]).ok();
        con.execute("delete from session where sid=?1", params![sid]).ok();
        con.execute(
            "insert into session(sid,source,label,title,project,project_name,started,ended,day,n_msg,models,branch,src_file,artifacts,auto)
             values(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",
            params![sid, p.source, p.label, if p.title.is_empty() { "(无标题)" } else { &p.title },
                p.project, project_name(&p.project), p.started, p.ended,
                day_of(p.ended.or(p.started)), p.messages.len() as i64,
                p.models.iter().cloned().collect::<Vec<_>>().join(",").chars().take(200).collect::<String>(),
                p.branch, p.src_file, p.artifacts.iter().cloned().collect::<Vec<_>>().join("\n"), p.auto],
        ).map_err(|e| format!("写入 session 失败：{e}"))?;
        if let Some(s) = &p.signal {
            con.execute("insert or replace into desktop_signal values(?1,?2,?3,?4,?5)",
                params![sid, s.ts, s.kind, s.summary, s.call_id])
                .map_err(|e| format!("写入 desktop_signal 失败：{e}"))?;
        }
        for (seq, m) in p.messages.iter().enumerate() {
            con.execute("insert into msg_fts(body,sid,role,ts,day,seq) values(?1,?2,?3,?4,?5,?6)",
                params![m.text, sid, m.role, m.ts, day_of(m.ts), (seq + 1) as i64])
                .map_err(|e| format!("写入 msg_fts 失败：{e}"))?;
        }
    }
    Ok(())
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
    let Ok(text) = std::fs::read_to_string(path) else { return Vec::new() };
    let records: Vec<Value> = text.lines().filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str(l).ok()).collect();
    let real_id = records.iter().find(|r| r["type"].as_str() == Some("session_meta"))
        .and_then(|r| r["payload"]["id"].as_str()).map(str::to_string);
    let fallback = real_id.unwrap_or_else(|| path.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string());
    let mut sessions: std::collections::BTreeMap<String, Parsed> = std::collections::BTreeMap::new();
    for r in records {
        let sid = r["sessionId"].as_str().or_else(|| r["payload"]["sessionId"].as_str())
            .filter(|s| !s.is_empty()).map(str::to_string).unwrap_or_else(|| fallback.clone());
        let p = sessions.entry(sid.clone()).or_insert_with(|| Parsed::new(&sid, source, label, path));
        ingest(p, &r, to_epoch(&r["timestamp"]));
    }
    sessions.into_values().filter(|p| !p.messages.is_empty()).map(Parsed::finish).collect()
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
    match kind {
        "opencode_db" => parse_opencode(path, source, label),
        "trae_memory" => parse_trae_memory(path),
        "copilot_db" => parse_copilot(path, source, label),
        _ => parse_transcript(path, source, label),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
