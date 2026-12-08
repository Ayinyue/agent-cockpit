//! AgentFind 的 Rust HTTP 路由层。页面、元数据、搜索、会话、浏览和打开动作
//! 全部由本模块提供，不再启动 Python 服务。
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

static SEARCH_PORT: OnceLock<u16> = OnceLock::new();

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(n) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(n);
                i += 3;
                continue;
            }
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn params(raw: &str) -> Vec<(String, String)> {
    raw.split('&').filter(|s| !s.is_empty()).filter_map(|kv| {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        Some((percent_decode(k), percent_decode(v)))
    }).collect()
}

fn get<'a>(ps: &'a [(String, String)], key: &str) -> Option<&'a str> {
    ps.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

fn scan_since(scan: &str, days: u64) -> Option<SystemTime> {
    if scan == "full" { return None; }
    if days == 0 {
        let midnight = chrono::Local::now().date_naive().and_hms_opt(0, 0, 0)?;
        let ts = midnight.and_local_timezone(chrono::Local).single()?.timestamp();
        return Some(SystemTime::UNIX_EPOCH + Duration::from_secs(ts.max(0) as u64));
    }
    Some(SystemTime::now() - Duration::from_secs(days * 86_400))
}

/// 与 Python `/api/search` 的查询参数和稳定响应字段保持一致。
pub fn search_response(db: &Path, raw_query: &str) -> Result<Value, String> {
    let ps = params(raw_query);
    let q = get(&ps, "q").unwrap_or("").trim();
    let sources = get(&ps, "sources").unwrap_or("").split(',')
        .filter(|s| !s.is_empty()).map(str::to_string).collect();
    let limit = get(&ps, "limit").and_then(|s| s.parse::<i64>().ok())
        .map(|n| n.clamp(1, 300) as usize).unwrap_or(60);
    let opts = crate::agentfind_index::SearchOpts {
        sources,
        day_from: get(&ps, "from").filter(|s| !s.is_empty()).map(str::to_string),
        day_to: get(&ps, "to").filter(|s| !s.is_empty()).map(str::to_string),
        limit,
        sort: get(&ps, "sort").unwrap_or("relevance").to_string(),
        hide_auto: get(&ps, "auto") == Some("0"),
        project: get(&ps, "project").filter(|s| !s.is_empty()).map(str::to_string),
        project_query: get(&ps, "project_query").filter(|s| !s.is_empty()).map(str::to_string),
    };
    let fresh = get(&ps, "fresh") == Some("1");
    let scan = get(&ps, "scan").unwrap_or("full");
    if fresh {
        let home = std::env::var_os("USERPROFILE").map(PathBuf::from)
            .unwrap_or_else(|| crate::registry::home());
        let appdata = std::env::var_os("APPDATA").map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData/Roaming"));
        let sources = crate::agentfind_index::discover_sources(&home, &appdata);
        let rw = Connection::open(db).map_err(|e| format!("打开会话索引失败：{e}"))?;
        let days = get(&ps, "days").and_then(|s| s.parse::<u64>().ok()).unwrap_or(7).min(365);
        let since = scan_since(scan, days);
        crate::agentfind_index::refresh_with_progress(
            &rw, &sources, false, crate::agentfind_index::FILE_SCAN_BUDGET,
            true, true, false, since, &mut |_| {})?;
    }
    let con = Connection::open_with_flags(db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(|e| format!("打开会话索引失败：{e}"))?;
    let (results, total, browse) = if q.is_empty() {
        let (r, n) = crate::agentfind_index::recent_sessions(&con, &opts)?;
        (r, json!(n), true)
    } else {
        (crate::agentfind_index::search(&con, q, &opts)?, Value::Null, false)
    };
    let scan = if fresh { json!(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs_f64()) } else { Value::Null };
    Ok(json!({
        "results": results,
        "total": total,
        "browse": browse,
        "progress": Value::Null,
        "scanned": fresh,
        "last_scan": scan
    }))
}

/// 启动 Rust 搜索 sidecar 并写端口文件，供主进程/前端发现本地服务。
pub fn ensure_server(db: &Path) -> Result<u16, String> {
    if let Some(p) = SEARCH_PORT.get() { return Ok(*p); }
    let server = tiny_http::Server::http("127.0.0.1:0")
        .map_err(|e| format!("启动 Rust 搜索服务失败：{e}"))?;
    let port = server.server_addr().to_ip().ok_or("无法获取 Rust 搜索端口")?.port();
    let dir = db.parent().map(Path::to_path_buf);
    let db_path = db.to_path_buf();
    std::thread::spawn(move || serve(server, db_path));
    if let Some(dir) = dir {
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join("rust-search.port"), port.to_string());
    }
    let _ = SEARCH_PORT.set(port);
    Ok(port)
}

fn send(req: tiny_http::Request, status: u16, body: String) {
    let header = tiny_http::Header::from_bytes("Content-Type", "application/json; charset=utf-8").unwrap();
    let cache = tiny_http::Header::from_bytes("Cache-Control", "no-store").unwrap();
    let _ = req.respond(tiny_http::Response::from_string(body)
        .with_status_code(status).with_header(header).with_header(cache));
}

fn send_html(req: tiny_http::Request, body: &str) {
    let header = tiny_http::Header::from_bytes("Content-Type", "text/html; charset=utf-8").unwrap();
    let cache = tiny_http::Header::from_bytes("Cache-Control", "no-store").unwrap();
    let _ = req.respond(tiny_http::Response::from_string(body).with_header(header).with_header(cache));
}

const REGISTRY: &[(&str, &str, &str)] = &[
    ("qoder", "Qoder", ".qoder"), ("qoder-cn", "Qoder CN", ".qoder-cn"),
    ("qoder-cn-ide", "Qoder CN IDE", "qoder-cn-ide"), ("workbuddy", "WorkBuddy", ".workbuddy"),
    ("workbuddy-intl", "WorkBuddy 国际版", ".workbuddy-ai"), ("astudio", "AStudio", "astudio"),
    ("minimax", "MiniMax Code", "minimax"), ("traework-cn", "TRAE CN", "trae-cn"),
    ("zcode", "ZCode", "zcode"), ("qwenwork", "千问办公", ".qwenworkcn"),
    ("catpaw", "妙手", ".catpaw"), ("dsh", "DeepSeek Harness", "dsh"),
    ("marvis", "Marvis", "marvis"), ("xiaomi-mimo", "Xiaomi MiMo", "xiaomi-mimo"),
    ("opencode", "OpenCode", "opencode"), ("codex", "Codex CLI", "codex"),
    ("codex-desktop", "ChatGPT", "codex-desktop"), ("claude", "Claude Code CLI", ".claude"),
    ("claude-desktop", "Claude 桌面版", "claude-desktop"), ("antigravity", "Antigravity", "antigravity"),
    ("coze", "Coze", "coze"), ("cursor", "Cursor", "cursor"), ("kiro", "Kiro", "kiro"),
    ("windsurf", "Windsurf", "windsurf"), ("github-copilot", "GitHub Copilot", "vscode-copilot"),
    ("zed", "Zed", "zed"), ("grok", "Grok Bot", "grok"), ("codebuddy", "CodeBuddy", ".codebuddy"),
    ("codebuddy-cn", "CodeBuddy CN", "codebuddy-cn"), ("trae", "Trae", "trae"),
    ("trae-solo", "TRAE SOLO", "trae-solo"), ("trae-solo-cn", "TRAE SOLO CN", "trae-solo-cn"),
];

fn scan_status(db: &Path) -> Value {
    let path = db.parent().map(|p| p.join("scan-status.json"));
    path.and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .unwrap_or_else(|| json!({"progress": Value::Null, "ready": false, "last_scan": Value::Null}))
}

const WORDCLOUD_TTL: Duration = Duration::from_secs(60);
const WORDCLOUD_CACHE_MAX: usize = 64;

fn wordcloud_cache() -> &'static Mutex<HashMap<String, (Instant, Value)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (Instant, Value)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn wordcloud_key(db: &Path, q: &crate::agentfind_wordcloud::Query) -> String {
    let mut sources = q.sources.clone();
    sources.sort();
    sources.dedup();
    format!("{}|{}|{}|{}|{}|{}|{}|{}|{}",
        db.display(), q.role, sources.join(","), q.from, q.to,
        q.project, q.q, q.term, q.mode)
}

fn wordcloud_response(db: &Path, raw_query: &str) -> Result<Value, String> {
    let ps = params(raw_query);
    let mut sources = Vec::new();
    for (k, v) in &ps {
        if (k == "source" || k == "sources") && !v.is_empty() {
            sources.extend(v.split(',').filter(|s| !s.is_empty()).map(str::to_string));
        }
    }
    let q = crate::agentfind_wordcloud::Query {
        role: get(&ps, "role").unwrap_or("user").to_string(),
        sources,
        from: get(&ps, "from").unwrap_or("").to_string(),
        to: get(&ps, "to").unwrap_or("").to_string(),
        project: get(&ps, "project").unwrap_or("").to_string(),
        q: get(&ps, "q").unwrap_or("").to_string(),
        term: get(&ps, "term").unwrap_or("").to_string(),
        mode: get(&ps, "mode").unwrap_or("words").to_string(),
    };
    let key = wordcloud_key(db, &q);
    if let Ok(g) = wordcloud_cache().lock() {
        if let Some((at, value)) = g.get(&key) {
            if at.elapsed() < WORDCLOUD_TTL { return Ok(value.clone()); }
        }
    }
    let con = open_readonly(db)?;
    let result = crate::agentfind_wordcloud::query_cached(&con, db, &q)?;
    if let Ok(mut g) = wordcloud_cache().lock() {
        g.retain(|_, (at, _)| at.elapsed() < WORDCLOUD_TTL);
        if g.len() >= WORDCLOUD_CACHE_MAX {
            if let Some(k) = g.keys().next().cloned() { g.remove(&k); }
        }
        g.insert(key, (Instant::now(), result.clone()));
    }
    Ok(result)
}

fn meta_response(db: &Path) -> Result<Value, String> {
    let con = open_readonly(db)?;
    let mut counts: std::collections::HashMap<String, (i64, Option<f64>)> = std::collections::HashMap::new();
    let mut stmt = con.prepare("select source,count(*) n,max(ended) b from session group by source")
        .map_err(|e| e.to_string())?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?,
        r.get::<_, Option<f64>>(2)?))).map_err(|e| e.to_string())?;
    for (s, n, b) in rows.flatten() { counts.insert(s, (n, b)); }
    let mut sources: Vec<Value> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut registry_sources = serde_json::Map::new();
    for (rid, label, sid) in REGISTRY {
        registry_sources.insert((*rid).into(), json!(sid));
        if seen.insert((*sid).to_string()) {
            let (n, b) = counts.get(*sid).copied().unwrap_or((0, None));
            sources.push(json!({"source": sid, "label": label, "n": n, "b": b}));
        }
    }
    for (sid, (n, b)) in &counts {
        if seen.insert(sid.clone()) {
            sources.push(json!({"source": sid, "label": sid, "n": n, "b": b}));
        }
    }
    sources.sort_by(|a, b| {
        let na = a["n"].as_i64().unwrap_or(0); let nb = b["n"].as_i64().unwrap_or(0);
        nb.cmp(&na).then_with(|| a["label"].as_str().unwrap_or("").cmp(b["label"].as_str().unwrap_or("")))
    });
    let total: i64 = con.query_row("select count(*) from session", [], |r| r.get(0)).map_err(|e| e.to_string())?;
    let days: i64 = con.query_row("select count(distinct day) from session where day<>''", [], |r| r.get(0)).map_err(|e| e.to_string())?;
    let messages: i64 = con.query_row("select count(*) from msg_fts", [], |r| r.get(0)).map_err(|e| e.to_string())?;
    let last: Option<String> = con.query_row("select v from meta where k='last_refresh'", [], |r| r.get(0)).ok();
    let last_refresh = last.and_then(|v| v.parse::<f64>().ok());
    let mut examples = Vec::new();
    let mut seen_ex = std::collections::HashSet::new();
    if let Ok(mut stmt) = con.prepare("select project_name p from session where project_name<>'' and project_name<>'(未知项目)' group by p order by count(*) desc,max(ended) desc limit 6") {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
            for p in rows.flatten() {
                let t = p.split('\n').next().unwrap_or("").trim().to_string();
                if (2..=24).contains(&t.chars().count()) && seen_ex.insert(t.to_lowercase()) { examples.push(t); }
                if examples.len() >= 3 { break; }
            }
        }
    }
    let status = scan_status(db);
    Ok(json!({
        "sources": sources, "total": total, "days": days, "messages": messages,
        "uncovered": ["Cursor（正文存服务器端，本机只有空壳）", "Qoder IDE 侧边栏对话"],
        "unrecognized": [], "no_chat": ["ClientSettings", "agent-browser", "agent-cockpit", "ichat"],
        "examples": examples, "last_refresh": last_refresh, "registry_sources": registry_sources,
        "ready": status["ready"], "progress": status["progress"], "pid": std::process::id(),
        // 最近一轮扫描明细（新增/更新/超时跳过/续建）：页面常驻显示超时计数，
        // 大文件扫不动时用户能看见，而不是只在完成文案里一闪而过。
        "scan": status["scan"]
    }))
}

fn encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'_' | b'.' | b'~') { out.push(*b as char); }
        else { out.push_str(&format!("%{b:02X}")); }
    }
    out
}

fn opener(source: &str) -> (&'static str, &'static str) {
    match source {
        ".workbuddy" => ("url", "chat"),
        ".qoder-cn" | ".qwenworkcn" | ".qoder" | "zcode" | "opencode" => ("url", "app"),
        "codex" => ("console", "chat"),
        _ => ("file", "file"),
    }
}

fn row_str(r: &rusqlite::Row<'_>, k: &str) -> String {
    r.get::<_, Option<String>>(k).ok().flatten().unwrap_or_default()
}

fn reveal(path: &str) -> bool {
    let p = Path::new(path);
    let mut c = std::process::Command::new("explorer");
    if p.exists() { c.arg(format!("/select,{}", p.display())); }
    else if let Some(parent) = p.parent().filter(|x| x.is_dir()) { c.arg(parent); }
    else { return false; }
    c.spawn().is_ok()
}

fn open_response(db: &Path, body: &str) -> Result<Value, String> {
    let sid = serde_json::from_str::<Value>(body).ok()
        .and_then(|v| v["sid"].as_str().map(str::to_string)).unwrap_or_default();
    let con = open_readonly(db)?;
    let mut stmt = con.prepare("select source,project,src_file from session where sid=?").map_err(|e| e.to_string())?;
    let mut rows = stmt.query([&sid]).map_err(|e| e.to_string())?;
    let Some(row) = rows.next().map_err(|e| e.to_string())? else {
        return Ok(json!({"error": "这场会话不在索引里，刷新一次再试"}));
    };
    let source = row_str(row, "source");
    let project = row_str(row, "project");
    let src_file = row_str(row, "src_file");
    let (kind, level) = opener(&source);
    let raw = sid.split_once('|').map(|(_, r)| r).unwrap_or(&sid).to_string();
    if kind == "console" {
        if !raw.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-')) || raw.len() > 80 {
            return Ok(json!({"error": "会话 ID 格式异常，不启动外部命令"}));
        }
        let mut c = std::process::Command::new("cmd");
        c.args(["/d", "/k", "codex", "resume", &raw]);
        if Path::new(&project).is_dir() { c.current_dir(&project); }
        #[cfg(windows)] { use std::os::windows::process::CommandExt; c.creation_flags(0x10); }
        if c.spawn().is_ok() { return Ok(json!({"ok": true, "level": level, "text": "已打开那场对话", "copy": ""})); }
    } else if kind == "url" {
        let url = match source.as_str() {
            ".workbuddy" => format!("workbuddy://chat/{}", encode(&raw)),
            ".qoder-cn" => format!("qoder-cn://chat/{}", encode(&raw)),
            ".qwenworkcn" => format!("qwenwork-cn://chat/{}", encode(&raw)),
            ".qoder" => format!("qoder://chat/{}", encode(&raw)),
            "zcode" => "zcode://".into(),
            _ => format!("opencode://open-project?directory={}", encode(&project)),
        };
        if std::process::Command::new("rundll32.exe").args(["url.dll,FileProtocolHandler", &url]).spawn().is_ok() {
            return Ok(json!({"ok": true, "level": level, "text": "已唤起应用", "copy": if level == "app" { raw } else { String::new() }}));
        }
    }
    if reveal(&src_file) {
        return Ok(json!({"ok": true, "level": "file", "text": "已定位原始记录", "copy": ""}));
    }
    Ok(json!({"error": "原始记录文件已经不在了"}))
}

fn header(req: &tiny_http::Request, name: &str) -> String {
    req.headers().iter().find(|h| h.field.to_string().eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str().to_string()).unwrap_or_default()
}

fn open_allowed(req: &tiny_http::Request) -> bool {
    if header(req, "X-Requested-With") != "agentfind" { return false; }
    let origin = header(req, "Origin");
    let origin = origin.split_once("://").map(|(_, r)| r).unwrap_or(&origin).to_lowercase();
    origin.is_empty() || origin.starts_with("127.0.0.1:") || origin.starts_with("localhost:")
}

static LIVE: OnceLock<std::sync::Mutex<std::collections::HashMap<String, (u128, u64, Option<crate::agentfind_index::Signal>)>>> = OnceLock::new();

fn feed_row(r: &rusqlite::Row<'_>) -> Value {
    json!({
        "sid": row_str(r, "sid"), "label": row_str(r, "label"),
        "title": row_str(r, "title"), "project_name": row_str(r, "project_name"),
        "ended": r.get::<_, Option<f64>>("ended").ok().flatten(),
        "source": row_str(r, "source"), "src_file": row_str(r, "src_file"),
        "ts": r.get::<_, Option<f64>>("ts").ok().flatten(),
        "kind": row_str(r, "kind"), "summary": row_str(r, "summary"),
        "call_id": row_str(r, "call_id")
    })
}

fn feed_select() -> &'static str {
    "select s.sid,s.label,s.title,s.project_name,s.ended,s.source,s.src_file,d.ts,d.kind,d.summary,d.call_id from session s left join desktop_signal d on d.sid=s.sid "
}

fn desktop_feed(db: &Path) -> Result<Value, String> {
    let con = open_readonly(db)?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs_f64();
    let mut stmt = con.prepare(&format!("{}where s.auto=0 order by s.ended desc limit 16", feed_select())).map_err(|e| e.to_string())?;
    let recent: Vec<Value> = stmt.query_map([], |r| Ok(feed_row(r))).map_err(|e| e.to_string())?
        .flatten().map(|v| json!({"sid": v["sid"], "label": v["label"], "title": v["title"],
            "project_name": v["project_name"], "ended": v["ended"]})).collect();
    let mut active = std::collections::HashMap::new();
    let mut stmt = con.prepare(&format!("{}where s.auto=0 and (s.ended>? or d.ts>?)", feed_select())).map_err(|e| e.to_string())?;
    for r in stmt.query_map([now - 86400.0, now - 86400.0], |r| Ok(feed_row(r))).map_err(|e| e.to_string())?.flatten() {
        active.insert(r["sid"].as_str().unwrap_or("").to_string(), r);
    }
    let mut stmt = con.prepare(&format!("{}where s.auto=0 and coalesce(s.ended,0)<=? and coalesce(d.ts,0)<=?", feed_select())).map_err(|e| e.to_string())?;
    for r in stmt.query_map([now - 86400.0, now - 86400.0], |r| Ok(feed_row(r))).map_err(|e| e.to_string())?.flatten() {
        let path = Path::new(r["src_file"].as_str().unwrap_or(""));
        if path.extension().and_then(|s| s.to_str()) == Some("jsonl") {
            if let Ok(m) = std::fs::metadata(path) {
                if m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).is_some_and(|d| d.as_secs_f64() > now - 300.0) {
                    active.insert(r["sid"].as_str().unwrap_or("").to_string(), r);
                }
            }
        }
    }
    let cache = LIVE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut events = Vec::new();
    let sids: std::collections::HashSet<String> = active.keys().cloned().collect();
    for (sid, row) in active {
        let mut previous = row["ts"].as_f64().map(|ts| crate::agentfind_index::Signal {
            ts, kind: row["kind"].as_str().unwrap_or("").into(),
            summary: row["summary"].as_str().unwrap_or("").into(),
            call_id: row["call_id"].as_str().unwrap_or("").into(),
        });
        let path = Path::new(row["src_file"].as_str().unwrap_or(""));
        if path.extension().and_then(|s| s.to_str()) == Some("jsonl") {
            if let Ok(m) = std::fs::metadata(path) {
                if let Ok(mt) = m.modified() {
                    let ns = mt.duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
                    if ns as f64 / 1e9 > now - 300.0 {
                        let key = (ns, m.len());
                        let cached = cache.lock().ok().and_then(|c| c.get(&sid).cloned());
                        if cached.as_ref().is_some_and(|c| (c.0, c.1) == key) {
                            previous = cached.and_then(|c| c.2);
                        } else {
                            let mut sig = previous.clone();
                            if let Ok(mut f) = std::fs::File::open(path) {
                                use std::io::{Read, Seek, SeekFrom};
                                let start = m.len().saturating_sub(262144);
                                let _ = f.seek(SeekFrom::Start(start));
                                let mut buf = Vec::new();
                                let _ = f.take(262144).read_to_end(&mut buf);
                                let text = String::from_utf8_lossy(&buf);
                                let text = if start > 0 {
                                    text.split_once('\n').map(|(_, rest)| rest).unwrap_or("")
                                } else { text.as_ref() };
                                let raw = sid.split_once('|').map(|(_, r)| r).unwrap_or(&sid);
                                for line in text.lines() {
                                    if let Ok(rec) = serde_json::from_str::<Value>(line) {
                                        let same = rec["sessionId"].as_str().is_none_or(|x| x == raw);
                                        if same { sig = crate::agentfind_index::desktop_signal(sig.as_ref(), &rec,
                                            crate::agentfind_index::to_epoch(&rec["timestamp"])); }
                                    }
                                }
                            }
                            previous = sig.clone();
                            if let Ok(mut c) = cache.lock() { c.insert(sid.clone(), (key.0, key.1, sig)); }
                        }
                    }
                }
            }
        }
        if let Some(p) = previous.filter(|p| (p.kind == "choice" || p.kind == "complete") && p.ts > now - 86400.0) {
            let source = row["source"].as_str().unwrap_or("");
            let can_focus = matches!(source, ".workbuddy" | ".qoder-cn" | ".qwenworkcn" | ".qoder" | "zcode" | "opencode");
            events.push(json!({"sid": sid, "label": row["label"], "kind": p.kind, "at": p.ts,
                "summary": p.summary, "title": row["title"], "can_focus": can_focus}));
        }
    }
    events.sort_by(|a, b| b["at"].as_f64().unwrap_or(0.0).partial_cmp(&a["at"].as_f64().unwrap_or(0.0)).unwrap_or(std::cmp::Ordering::Equal));
    if let Ok(mut c) = cache.lock() { c.retain(|sid, _| sids.contains(sid)); }
    Ok(json!({"events": events, "recent": recent, "indexed_at": scan_status(db)["last_scan"]}))
}

fn write_scan_status(dir: &Path, progress: &str, ready: bool) {
    write_scan_status_detail(dir, progress, ready, Value::Null);
}

fn write_scan_progress(dir: &Path, p: &crate::agentfind_index::ScanProgress, ready: bool) {
    let name = p.file.file_name().and_then(|s| s.to_str()).unwrap_or("");
    write_scan_status_detail(dir,
        &format!("正在整理 {}（源 {}/{}，文件 {}/{}）：{}",
            p.source_label, p.source_index, p.source_total, p.file_index, p.file_total, name),
        ready, json!({
            "source": {"sid": p.source_sid, "label": p.source_label,
                "root": p.source_root, "index": p.source_index, "total": p.source_total},
            "file": {"path": p.file, "index": p.file_index, "total": p.file_total}
        }));
}

fn write_scan_status_detail(dir: &Path, progress: &str, ready: bool, scan: Value) {
    let _ = std::fs::create_dir_all(dir);
    let target = dir.join("scan-status.json");
    let tmp = dir.join(format!(".scan-status-{}.tmp", std::process::id()));
    let body = json!({"progress": progress, "ready": ready, "scan": scan,
        "last_scan": if ready { json!(std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs_f64()) } else { Value::Null }});
    if std::fs::write(&tmp, body.to_string()).is_ok() && std::fs::rename(&tmp, &target).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// 首次索引可能生成数 GB 的 FTS/WAL；低于这个余量就先不扫，避免把系统盘写满。
/// 6 GB 是保守门槛：Qoder/WorkBuddy 的本地原始记录实测可达数 GB。
pub(crate) const SCAN_MIN_FREE_BYTES: u64 = 6 * 1024 * 1024 * 1024;

pub(crate) fn free_bytes(path: &std::path::Path) -> Option<u64> {
    let disks = sysinfo::Disks::new_with_refreshed_list();
    disks.list().iter()
        .filter(|d| path.starts_with(d.mount_point()))
        .max_by_key(|d| d.mount_point().as_os_str().len())
        .map(|d| d.available_space())
}

/// 启动 Rust 周期扫描线程；index.sqlite 与 scan-status.json 位于同一数据目录。
pub fn start_scan_loop(db: PathBuf) {
    static STARTED: OnceLock<()> = OnceLock::new();
    if STARTED.set(()).is_err() { return; }
    let dir = db.parent().map(Path::to_path_buf).unwrap_or_default();
    write_scan_status(&dir, "正在整理本机 Agent 记录…", false);
    std::thread::spawn(move || {
        let mut first_scan = true;
        loop {
        if let Some(free) = free_bytes(&dir) {
            if free < SCAN_MIN_FREE_BYTES {
                write_scan_status(&dir, &format!(
                    "磁盘空间不足（剩余 {} MB），已暂停索引；清理出空间后会自动继续",
                    free / (1024 * 1024)
                ), false);
                std::thread::sleep(std::time::Duration::from_secs(45));
                continue;
            }
        }
        let home = std::env::var_os("USERPROFILE").map(PathBuf::from)
            .unwrap_or_else(|| crate::registry::home());
        let appdata = std::env::var_os("APPDATA").map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData/Roaming"));
        let result = Connection::open(&db).map_err(|e| e.to_string())
            .and_then(|con| {
                let sources = crate::agentfind_index::discover_sources(&home, &appdata);
                // 进程重启后不再强制全量重建：`file` 表里的签名没变就直接跳过，只有
                // 变化过或没读完的文件才重读。以前首轮 force=true 会清空签名表，等于
                // 每次重启后打开「查看会话」都要重扫约 2.5 小时。确需全量重建时删掉
                // `index.sqlite` 或直接调用 `agentfind_index::rebuild()`。
                let force = false;
                let include_subagents = !first_scan;
                let ready_progress = include_subagents;
                let mut on_progress = |p: crate::agentfind_index::ScanProgress| {
                    write_scan_progress(&dir, &p, ready_progress);
                };
                let stats = crate::agentfind_index::refresh_with_progress(
                    &con, &sources, force, crate::agentfind_index::FILE_SCAN_BUDGET,
                    include_subagents, false, true, None, &mut on_progress)?;
                // 阶段一骨架已可搜索；先标记 ready，再把正文 FTS 放到后台轮次。
                write_scan_status(&dir, "索引骨架已就绪，正文索引后台补写中…", true);
                let _ = crate::agentfind_index::refresh_fts_with_progress(
                    &con, &sources, include_subagents, crate::agentfind_index::FILE_SCAN_BUDGET, None,
                    &mut |p| write_scan_progress(&dir, &p, true));
                // Build a small file/day shard budget per scan pass; the page only
                // reads the cache and shows partial results while this continues.
                let _ = crate::agentfind_wordcloud::prebuild(&con, &db, 16, 8);
                Ok(stats)
            });
        match result {
            Ok(s) => {
                first_scan = false;
                write_scan_status_detail(&dir,
                    &format!("索引已就绪：新增 {}、更新 {} 个记录文件，超时跳过 {} 个，大文件续建 {} 个",
                        s.new, s.updated, s.timed_out, s.partial), true,
                    json!({"new": s.new, "updated": s.updated, "timed_out": s.timed_out,
                        "partial": s.partial, "secs": s.secs}));
            }
            Err(e) => write_scan_status(&dir, &format!("索引失败：{e}"), true),
        }
        std::thread::sleep(std::time::Duration::from_secs(45));
        }
    });
}

fn open_readonly(db: &Path) -> Result<Connection, String> {
    Connection::open_with_flags(db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(|e| format!("打开会话索引失败：{e}"))
}

pub fn handle(mut req: tiny_http::Request, db: &Path) {
    let url = req.url().to_string();
    let (path, query) = url.split_once('?').unwrap_or((&url, ""));
    if path == "/" || path == "/index.html" {
        send_html(req, crate::agentfind::PAGE_HTML);
        return;
    }
    if path == "/api/agentfind" {
        send(req, 200, json!({"service": "AgentFind", "sessions_ui": 1,
            "script": crate::agentfind::script_fingerprint(), "pid": std::process::id()}).to_string());
        return;
    }
    if path == "/api/open" {
        if req.method() != &tiny_http::Method::Post {
            send(req, 405, json!({"error": "method not allowed"}).to_string());
            return;
        }
        if !open_allowed(&req) {
            send(req, 403, json!({"error": "forbidden"}).to_string());
            return;
        }
        let mut body = String::new();
        use std::io::Read;
        let _ = req.as_reader().take(4096).read_to_string(&mut body);
        return match open_response(db, &body) {
            Ok(v) => send(req, 200, v.to_string()),
            Err(e) => send(req, 500, json!({"error": e}).to_string()),
        };
    }
    if req.method() != &tiny_http::Method::Get {
        send(req, 405, json!({"error": "method not allowed"}).to_string());
        return;
    }
    if path == "/api/session" && get(&params(query), "id").unwrap_or("").is_empty() {
        send(req, 404, json!({"error": "缺少会话 id"}).to_string());
        return;
    }
    let result = match path {
        "/api/search" => search_response(db, query),
        "/api/wordcloud" => wordcloud_response(db, query),
        "/api/meta" => meta_response(db),
        "/api/desktop-feed" => desktop_feed(db),
        "/api/sessions" => open_readonly(db).and_then(|con| {
            let status = scan_status(db);
            crate::agentfind_index::session_index(&con).map(|sessions| json!({
                "sessions": sessions, "last_scan": status["last_scan"],
                "progress": status["progress"], "ready": status["ready"]
            }))
        }),
        "/api/browse" => open_readonly(db).and_then(|con| crate::agentfind_index::browse(&con)),
        "/api/session" => {
            let ps = params(query);
            let sid = get(&ps, "id").unwrap_or("");
            open_readonly(db).and_then(|con| crate::agentfind_index::session_detail(&con, sid))
                .map(|v| v.unwrap_or_else(|| json!({"error": "会话不在索引中"})))
        }
        _ => Err("not found".into()),
    };
    match result {
        Ok(v) => send(req, 200, v.to_string()),
        Err(e) if e == "not found" => send(req, 404, json!({"error": e}).to_string()),
        Err(e) => send(req, 500, json!({"error": e}).to_string()),
    }
}

pub fn serve(server: tiny_http::Server, db: PathBuf) {
    for req in server.incoming_requests() { handle(req, &db); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn url_encode(s: &str) -> String {
        let mut out = String::new();
        for b in s.as_bytes() {
            if b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'_' | b'.' | b'~') {
                out.push(*b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
        out
    }

    #[test]
    fn meta_before_first_scan_is_not_ready() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("tests")
            .join("fixtures").join("agentfind-search-golden.json");
        let f: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("index.sqlite");
        std::fs::write(&db, crate::secrets::b64_decode(f["index_b64"].as_str().unwrap()).unwrap()).unwrap();
        let meta = meta_response(&db).unwrap();
        assert_eq!(meta["ready"], false);
        assert_eq!(meta["progress"], Value::Null);

        std::fs::write(dir.path().join("scan-status.json"), b"{broken").unwrap();
        let meta = meta_response(&db).unwrap();
        assert_eq!(meta["ready"], false);
    }

    /// 最近一轮扫描明细要随 /api/meta 透出：页面靠 scan.timed_out 常驻显示超时计数。
    #[test]
    fn meta_passes_scan_stats_through() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("tests")
            .join("fixtures").join("agentfind-search-golden.json");
        let f: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("index.sqlite");
        std::fs::write(&db, crate::secrets::b64_decode(f["index_b64"].as_str().unwrap()).unwrap()).unwrap();
        let status = json!({"progress": "索引已就绪：新增 3、更新 1 个记录文件，超时跳过 2 个，大文件续建 1 个",
            "ready": true, "last_scan": 1.0,
            "scan": {"new": 3, "updated": 1, "timed_out": 2, "partial": 1, "secs": 42.5}});
        std::fs::write(dir.path().join("scan-status.json"), status.to_string()).unwrap();
        let meta = meta_response(&db).unwrap();
        assert_eq!(meta["scan"]["timed_out"], 2);
        assert_eq!(meta["scan"]["partial"], 1);
        assert_eq!(meta["ready"], true);
        // 旧状态文件（无 scan 字段）不崩，前端 scanNote 收到 null/缺失返回空串
        std::fs::write(dir.path().join("scan-status.json"),
            json!({"progress":"ok","ready":true,"last_scan":1.0}).to_string()).unwrap();
        let meta = meta_response(&db).unwrap();
        assert!(meta["scan"].is_null());
    }

    #[test]
    fn desktop_feed_reads_choice_from_active_tail() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("index.sqlite");
        let file = dir.path().join("live.jsonl");
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap().as_secs();
        let mut content = vec![b'x'; 270_000];
        content.push(b'\n');
        content.extend_from_slice(serde_json::json!({
            "type":"function_call", "name":"ask_user_question", "id":"c1",
            "input":{"questions":[{"question":"继续扫描？"}]}, "timestamp": now
        }).to_string().as_bytes());
        std::fs::write(&file, content).unwrap();
        let con = Connection::open(&db).unwrap();
        let p = crate::agentfind_index::Parsed {
            sid: "s-live".into(), source: "codex".into(), label: "Codex CLI".into(),
            title: "活跃会话".into(), src_file: file.to_string_lossy().into_owned(),
            started: Some(now as f64), ended: Some(now as f64),
            messages: vec![crate::agentfind_index::Message { ts: Some(now as f64),
                role: "user".into(), text: "继续扫描？".into() }], ..Default::default()
        };
        crate::agentfind_index::index_parsed(&con, &[p]).unwrap();
        drop(con);
        let feed = desktop_feed(&db).unwrap();
        let events = feed["events"].as_array().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["sid"], "codex|s-live");
        assert_eq!(events[0]["kind"], "choice");
        assert_eq!(events[0]["summary"], "继续扫描？");

        let done_file = dir.path().join("done.jsonl");
        let mut done_body = vec![b'y'; 270_000];
        done_body.push(b'\n');
        done_body.extend_from_slice(serde_json::json!({
            "type":"task_complete", "last_agent_message":"扫描完成",
            "timestamp": now + 1
        }).to_string().as_bytes());
        std::fs::write(&done_file, done_body).unwrap();
        let con = Connection::open(&db).unwrap();
        let done = crate::agentfind_index::Parsed {
            sid: "s-done".into(), source: "codex".into(), label: "Codex CLI".into(),
            title: "完成会话".into(), src_file: done_file.to_string_lossy().into_owned(),
            started: Some((now + 1) as f64), ended: Some((now + 1) as f64),
            messages: vec![crate::agentfind_index::Message { ts: Some((now + 1) as f64),
                role: "assistant".into(), text: "扫描完成".into() }], ..Default::default()
        };
        crate::agentfind_index::index_parsed(&con, &[done]).unwrap();
        drop(con);
        let feed = desktop_feed(&db).unwrap();
        let events = feed["events"].as_array().unwrap();
        assert!(events.iter().any(|e| e["sid"] == "codex|s-done" && e["kind"] == "complete"
            && e["summary"] == "扫描完成"));
    }

    #[test]
    fn browse_truncates_at_400_and_groups_cross_day() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("index.sqlite");
        let con = Connection::open(&db).unwrap();
        crate::agentfind_index::ensure_schema(&con).unwrap();
        for i in 0..300 {
            con.execute("insert into session(sid,source,label,title,project_name,started,ended,day,n_msg) values(?1,'codex','Codex CLI',?2,'p',?3,?3,'2026-01-02',1)",
                rusqlite::params![format!("codex|new-{i}"), format!("new {i}"), 1000.0 - i as f64]).unwrap();
        }
        for i in 0..105 {
            con.execute("insert into session(sid,source,label,title,project_name,started,ended,day,n_msg) values(?1,'codex','Codex CLI',?2,'p',?3,?3,'2025-12-31',1)",
                rusqlite::params![format!("codex|old-{i}"), format!("old {i}"), 500.0 - i as f64]).unwrap();
        }
        drop(con);
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let db_for_thread = db.clone();
        let worker = std::thread::spawn(move || {
            if let Ok(req) = server.recv() { handle(req, &db_for_thread); }
        });
        std::thread::sleep(Duration::from_millis(50));
        let resp = ureq::get(&format!("http://{addr}/api/browse")).call().unwrap();
        assert_eq!(resp.header("Cache-Control"), Some("no-store"));
        let body: Value = resp.into_json().unwrap();
        let days = body["days"].as_array().unwrap();
        assert_eq!(days.len(), 2);
        assert_eq!(days[0]["day"], "2026-01-02");
        assert_eq!(days[0]["items"].as_array().unwrap().len(), 300);
        assert_eq!(days[1]["day"], "2025-12-31");
        assert_eq!(days[1]["items"].as_array().unwrap().len(), 100);
        assert_eq!(days[0]["items"][0]["sid"], "codex|new-0");
        assert_eq!(days[1]["items"][0]["sid"], "codex|old-0");
        worker.join().unwrap();
    }

    #[test]
    fn session_detail_empty_body_has_empty_messages() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("index.sqlite");
        let con = Connection::open(&db).unwrap();
        crate::agentfind_index::ensure_schema(&con).unwrap();
        con.execute("insert into session(sid,source,label,title,project,project_name,started,ended,day,n_msg,models,branch,src_file,artifacts,auto) values('codex|empty','codex','Codex CLI','空正文','','',1,1,'2026-01-02',0,'','','', '',0)", []).unwrap();
        let detail = crate::agentfind_index::session_detail(&con, "codex|empty").unwrap().unwrap();
        assert_eq!(detail["messages"].as_array().unwrap().len(), 0);
        assert_eq!(detail["session"]["open_level"], "chat");
    }

    #[test]
    fn meta_unknown_sources_use_label_and_sort() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("index.sqlite");
        let con = Connection::open(&db).unwrap();
        crate::agentfind_index::ensure_schema(&con).unwrap();
        for (sid, source) in [("a1", "zeta"), ("a2", "alpha"), ("b1", "beta"), ("b2", "beta")] {
            con.execute("insert into session(sid,source,label,title,n_msg) values(?1,?2,?2,?1,1)",
                rusqlite::params![sid, source]).unwrap();
        }
        drop(con);
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let db_for_thread = db.clone();
        let worker = std::thread::spawn(move || {
            if let Ok(req) = server.recv() { handle(req, &db_for_thread); }
        });
        std::thread::sleep(Duration::from_millis(50));
        let resp = ureq::get(&format!("http://{addr}/api/meta")).call().unwrap();
        assert_eq!(resp.header("Cache-Control"), Some("no-store"));
        let body: Value = resp.into_json().unwrap();
        let sources = body["sources"].as_array().unwrap();
        let idx = |s: &str| sources.iter().position(|x| x["source"] == s).unwrap();
        assert_eq!(sources[idx("alpha")]["label"], "alpha");
        assert_eq!(sources[idx("zeta")]["label"], "zeta");
        assert_eq!(sources[idx("beta")]["n"], 2);
        assert!(idx("beta") < idx("alpha"));
        assert!(idx("alpha") < idx("zeta"));
        worker.join().unwrap();
    }

    #[test]
    fn desktop_feed_tool_result_backfills_running_without_event() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("index.sqlite");
        let file = dir.path().join("running.jsonl");
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap().as_secs() as f64;
        std::fs::write(&file, serde_json::json!({
            "type":"function_call_result", "call_id":"c1", "output":"ok", "timestamp": now
        }).to_string()).unwrap();
        let con = Connection::open(&db).unwrap();
        let p = crate::agentfind_index::Parsed {
            sid: "s-running".into(), source: "codex".into(), label: "Codex CLI".into(),
            title: "等待确认".into(), src_file: file.to_string_lossy().into_owned(),
            started: Some(now), ended: Some(now),
            messages: vec![crate::agentfind_index::Message { ts: Some(now),
                role: "user".into(), text: "选哪个？".into() }],
            signal: Some(crate::agentfind_index::Signal { ts: now - 1.0, kind: "choice".into(),
                summary: "选哪个？".into(), call_id: "c1".into() }),
            ..Default::default()
        };
        crate::agentfind_index::index_parsed(&con, &[p]).unwrap();
        drop(con);
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let db_for_thread = db.clone();
        let worker = std::thread::spawn(move || {
            if let Ok(req) = server.recv() { handle(req, &db_for_thread); }
        });
        std::thread::sleep(Duration::from_millis(50));
        let resp = ureq::get(&format!("http://{addr}/api/desktop-feed")).call().unwrap();
        assert_eq!(resp.header("Cache-Control"), Some("no-store"));
        let body: Value = resp.into_json().unwrap();
        assert_eq!(body["events"].as_array().unwrap().len(), 0);
        assert_eq!(body["recent"].as_array().unwrap()[0]["sid"], "codex|s-running");
        worker.join().unwrap();
    }

    #[test]
    fn search_cjk_blocks_fallback_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("index.sqlite");
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap().as_secs() as f64;
        let con = Connection::open(&db).unwrap();
        let p = crate::agentfind_index::Parsed {
            sid: "s-cjk".into(), source: "codex".into(), label: "Codex CLI".into(),
            title: "多块会话".into(), started: Some(now), ended: Some(now),
            messages: vec![
                crate::agentfind_index::Message { ts: Some(now), role: "user".into(), text: "甲乙丙".into() },
                crate::agentfind_index::Message { ts: Some(now), role: "assistant".into(), text: "丁戊己".into() },
            ], ..Default::default()
        };
        crate::agentfind_index::index_parsed(&con, &[p]).unwrap();
        drop(con);
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let db_for_thread = db.clone();
        let worker = std::thread::spawn(move || {
            if let Ok(req) = server.recv() { handle(req, &db_for_thread); }
        });
        std::thread::sleep(Duration::from_millis(50));
        let resp = ureq::get(&format!("http://{addr}/api/search?q={}", url_encode("甲乙丙丁戊己"))).call().unwrap();
        assert_eq!(resp.header("Cache-Control"), Some("no-store"));
        let body: Value = resp.into_json().unwrap();
        assert_eq!(body["browse"], false);
        assert_eq!(body["results"].as_array().unwrap().len(), 1);
        assert_eq!(body["results"][0]["sid"], "codex|s-cjk");
        assert_eq!(body["results"][0]["hits"], 2);
        worker.join().unwrap();
    }

    #[test]
    fn browse_empty_day_uses_unknown_date_group() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("index.sqlite");
        let con = Connection::open(&db).unwrap();
        crate::agentfind_index::ensure_schema(&con).unwrap();
        con.execute("insert into session(sid,source,label,title,day,ended,n_msg) values('codex|no-day','codex','Codex CLI','无日期','',1,1)", []).unwrap();
        let body = crate::agentfind_index::browse(&con).unwrap();
        assert_eq!(body["days"][0]["day"], "未知日期");
        assert_eq!(body["days"][0]["items"][0]["sid"], "codex|no-day");
    }

    #[test]
    fn empty_index_endpoints_are_empty() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("index.sqlite");
        let con = Connection::open(&db).unwrap();
        crate::agentfind_index::ensure_schema(&con).unwrap();
        drop(con);
        let meta = meta_response(&db).unwrap();
        assert_eq!(meta["total"], 0);
        assert_eq!(meta["ready"], false);
        let con = open_readonly(&db).unwrap();
        assert!(crate::agentfind_index::session_index(&con).unwrap().is_empty());
        assert!(crate::agentfind_index::browse(&con).unwrap()["days"].as_array().unwrap().is_empty());
        drop(con);
        let feed = desktop_feed(&db).unwrap();
        assert!(feed["events"].as_array().unwrap().is_empty());
        assert!(feed["recent"].as_array().unwrap().is_empty());
    }

    #[test]
    fn desktop_feed_missing_src_files_returns_empty_events() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("index.sqlite");
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap().as_secs() as f64;
        let con = Connection::open(&db).unwrap();
        let mk = |sid: &str, src: String| crate::agentfind_index::Parsed {
            sid: sid.into(), source: "codex".into(), label: "Codex CLI".into(),
            title: sid.into(), src_file: src, started: Some(now), ended: Some(now),
            messages: vec![crate::agentfind_index::Message { ts: Some(now),
                role: "user".into(), text: "hello".into() }], ..Default::default()
        };
        crate::agentfind_index::index_parsed(&con, &[
            mk("no-file", String::new()),
            mk("deleted", dir.path().join("gone.jsonl").to_string_lossy().into_owned()),
        ]).unwrap();
        drop(con);
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let db_for_thread = db.clone();
        let worker = std::thread::spawn(move || {
            if let Ok(req) = server.recv() { handle(req, &db_for_thread); }
        });
        std::thread::sleep(Duration::from_millis(50));
        let resp = ureq::get(&format!("http://{addr}/api/desktop-feed")).call().unwrap();
        assert_eq!(resp.header("Cache-Control"), Some("no-store"));
        let body: Value = resp.into_json().unwrap();
        assert_eq!(body["events"].as_array().unwrap().len(), 0);
        assert_eq!(body["recent"].as_array().unwrap().len(), 2);
        worker.join().unwrap();
    }

    #[test]
    fn wordcloud_endpoint_counts_local_index_and_term_matches() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("index.sqlite");
        let con = Connection::open(&db).unwrap();
        crate::agentfind_index::ensure_schema(&con).unwrap();
        con.execute("insert into file(path,sig,source) values('f','sig-1','codex')", []).unwrap();
        con.execute("insert into session(sid,source,label,title,project,project_name,started,ended,day,n_msg,models,branch,src_file,artifacts,auto) values('s1','codex','Codex','t','p','p',1,2,'2026-12-01',1,'','','f','',0)", []).unwrap();
        con.execute("insert into msg_fts(body,sid,role,ts,day,seq) values(?1,'s1','user',1,'2026-12-01',1)", ["请检查部署失败并修复测试"]).unwrap();
        con.execute("insert into session(sid,source,label,title,project,project_name,started,ended,day,n_msg,models,branch,src_file,artifacts,auto) values('s2','claude','Claude','t','p','p',1,2,'2026-12-02',1,'','','f','',0)", []).unwrap();
        con.execute("insert into msg_fts(body,sid,role,ts,day,seq) values(?1,'s2','user',2,'2026-12-02',1)", ["另一个部署任务"]).unwrap();
        assert!(crate::agentfind_wordcloud::prebuild(&con, &db, 10, 10).unwrap() > 0);
        drop(con);
        let got = wordcloud_response(&db, "role=user").unwrap();
        assert!(got["items"].as_array().unwrap().iter().any(|i| i["text"] == "部署"));
        let filtered = wordcloud_response(&db, "role=user&source=claude").unwrap();
        assert_eq!(filtered["summary"]["messages"].as_i64(), Some(1), "multi-agent filter must reduce the scan to one source");
        let dated = wordcloud_response(&db, "role=user&from=2026-12-02&to=2026-12-02").unwrap();
        assert_eq!(dated["summary"]["messages"].as_i64(), Some(1), "date range must be applied before counting");
        let evidence = wordcloud_response(&db, "role=user&term=%E9%83%A8%E7%BD%B2").unwrap();
        assert!(evidence["matches"].as_array().unwrap().is_empty(), "wordcloud endpoint is cache-only");
    }

    #[test]
    fn wordcloud_cache_hits_same_parameters_for_sixty_seconds() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("index.sqlite");
        let con = Connection::open(&db).unwrap();
        crate::agentfind_index::ensure_schema(&con).unwrap();
        con.execute("insert into file(path,sig,source) values('f','sig-1','codex')", []).unwrap();
        con.execute("insert into session(sid,source,label,title,project,project_name,started,ended,day,n_msg,models,branch,src_file,artifacts,auto) values('s1','codex','Codex','t','p','p',1,2,'2026-12-01',1,'','','f','',0)", []).unwrap();
        con.execute("insert into msg_fts(body,sid,role,ts,day,seq) values(?1,'s1','user',1,'2026-12-01',1)", ["第一条消息"]).unwrap();
        assert!(crate::agentfind_wordcloud::prebuild(&con, &db, 10, 10).unwrap() > 0);
        drop(con);
        let first = wordcloud_response(&db, "role=user").unwrap();
        assert_eq!(first["summary"]["messages"].as_i64(), Some(1));
        let con = Connection::open(&db).unwrap();
        con.execute("insert into msg_fts(body,sid,role,ts,day,seq) values(?1,'s1','user',2,'2026-12-02',2)", ["第二条消息"]).unwrap();
        con.execute("update file set sig='sig-2' where path='f'", []).unwrap();
        assert!(crate::agentfind_wordcloud::prebuild(&con, &db, 10, 10).unwrap() > 0);
        drop(con);
        let hit = wordcloud_response(&db, "role=user").unwrap();
        assert_eq!(hit["summary"]["messages"].as_i64(), Some(1), "same params must hit the 60s cache");
        let fresh = wordcloud_response(&db, "role=user&mode=phrases").unwrap();
        assert_eq!(fresh["summary"]["messages"].as_i64(), Some(2), "different params must bypass cache");
    }

    #[test]
    fn scan_window_boundaries() {
        assert!(scan_since("full", 7).is_none());
        let today = scan_since("quick", 0).unwrap();
        let week = scan_since("quick", 7).unwrap();
        let month = scan_since("quick", 30).unwrap();
        assert!(today >= week, "今天窗口必须比 7 天窄");
        assert!(week > month, "7 天窗口必须比 30 天窄");
    }

    #[test]
    fn endpoint_matches_python_golden() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("tests")
            .join("fixtures").join("agentfind-search-golden.json");
        let f: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("index.sqlite");
        std::fs::write(&db, crate::secrets::b64_decode(f["index_b64"].as_str().unwrap()).unwrap()).unwrap();
        std::fs::write(dir.path().join("scan-status.json"),
            json!({"progress": "ok", "ready": true, "last_scan": 123.0}).to_string()).unwrap();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let queries = f["queries"].as_array().unwrap().clone();
        let count = queries.len() + 38;
        let db_for_thread = db.clone();
        let worker = std::thread::spawn(move || {
            for _ in 0..count {
                if let Ok(req) = server.recv() { handle(req, &db_for_thread); }
            }
        });
        std::thread::sleep(Duration::from_millis(50));
        for q in &queries {
            let mut url = format!("http://{addr}/api/search?q={}&limit={}", url_encode(q["q"].as_str().unwrap()),
                q["limit"].as_u64().unwrap_or(60));
            if let Some(srcs) = q.get("sources").and_then(Value::as_array) {
                let joined = srcs.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(",");
                url.push_str(&format!("&sources={}", url_encode(&joined)));
            }
            if let Some(sort) = q.get("sort").and_then(Value::as_str) {
                url.push_str(&format!("&sort={}", url_encode(sort)));
            }
            if q.get("hide_auto").and_then(Value::as_bool) == Some(true) {
                url.push_str("&auto=0");
            }
            let got: Value = ureq::get(&url).call().unwrap().into_json().unwrap();
            let exp = q["expected"].as_array().unwrap();
            assert_eq!(got["results"].as_array().unwrap().len(), exp.len(), "query {}", q["q"]);
            assert_eq!(got["total"], Value::Null);
            assert_eq!(got["browse"], false);
            assert_eq!(got["scanned"], false);
            for (g, e) in got["results"].as_array().unwrap().iter().zip(exp) {
                let gv = g.as_object().unwrap();
                for k in ["sid", "source", "label", "title", "project", "project_name", "started",
                          "ended", "day", "n_msg", "models", "branch", "src_file", "artifacts",
                          "hits", "auto", "open_level", "snippets"] {
                    assert_eq!(gv[k], e[k], "query {} field {k}", q["q"]);
                }
                assert_eq!(gv["score"].as_f64(), e["score"].as_f64(), "query {} score", q["q"]);
            }
        }
        let resp = ureq::get(&format!("http://{addr}/api/search?q=Rust%20schema&limit=10"))
            .call().unwrap();
        assert_eq!(resp.header("Cache-Control"), Some("no-store"));
        let body: Value = resp.into_json().unwrap();
        assert_eq!(body["results"].as_array().unwrap().len(), 1);
        assert_eq!(body["results"][0]["sid"], "codex|s-codex");

        let url = format!("http://{addr}/api/search?limit=60");
        let resp = ureq::get(&url).call().unwrap();
        assert_eq!(resp.header("Cache-Control"), Some("no-store"));
        let got: Value = resp.into_json().unwrap();
        let exp = f["browse"]["expected"].as_array().unwrap();
        assert_eq!(got["results"].as_array().unwrap().len(), exp.len());
        assert_eq!(got["total"].as_i64(), f["browse"]["total"].as_i64());
        assert_eq!(got["browse"], true);
        assert_eq!(got["scanned"], false);
        for (g, e) in got["results"].as_array().unwrap().iter().zip(exp) {
            let gv = g.as_object().unwrap();
            for k in ["sid", "source", "label", "title", "project", "project_name", "started",
                      "ended", "day", "n_msg", "models", "branch", "src_file", "artifacts",
                      "hits", "auto", "open_level", "snippets"] {
                assert_eq!(gv[k], e[k], "browse field {k}");
            }
        }
        let exp_project = f["browse_project"]["expected"].as_array().unwrap();
        let resp = ureq::get(&format!("http://{addr}/api/search?project_query=open&limit=60"))
            .call().unwrap();
        assert_eq!(resp.header("Cache-Control"), Some("no-store"));
        let body: Value = resp.into_json().unwrap();
        assert_eq!(body["total"].as_i64(), f["browse_project"]["total"].as_i64());
        assert_eq!(body["results"].as_array().unwrap().len(), exp_project.len());
        for (g, e) in body["results"].as_array().unwrap().iter().zip(exp_project) {
            assert_eq!(g["sid"], e["sid"]);
            assert_eq!(g["project"], e["project"]);
            assert_eq!(g["auto"], e["auto"]);
        }
        let resp = ureq::get(&format!("http://{addr}/api/search?project_query=open&auto=0&limit=60"))
            .call().unwrap();
        assert_eq!(resp.header("Cache-Control"), Some("no-store"));
        assert_eq!(resp.into_json::<Value>().unwrap()["results"].as_array().unwrap().len(), 0);

        for limit in ["abc", "9999", "0", "-1"] {
            let resp = ureq::get(&format!("http://{addr}/api/search?q=Rust&limit={limit}"))
                .call().unwrap();
            assert_eq!(resp.header("Cache-Control"), Some("no-store"));
            let body: Value = resp.into_json().unwrap();
            assert_eq!(body["browse"], false);
            assert_eq!(body["results"].as_array().unwrap().len(), 1, "limit {limit}");
        }
        let resp = ureq::get(&format!("http://{addr}/api/search?q=&limit=60")).call().unwrap();
        assert_eq!(resp.header("Cache-Control"), Some("no-store"));
        let body: Value = resp.into_json().unwrap();
        assert_eq!(body["browse"], true);
        assert_eq!(body["total"].as_i64(), f["browse"]["total"].as_i64());

        let resp = ureq::get(&format!("http://{addr}/api/search?sources=&q=Rust&limit=10"))
            .call().unwrap();
        assert_eq!(resp.header("Cache-Control"), Some("no-store"));
        assert_eq!(resp.into_json::<Value>().unwrap()["results"].as_array().unwrap().len(), 1);

        let resp = ureq::get(&format!("http://{addr}/api/search?q=Rust&project_query=no-such-project"))
            .call().unwrap();
        assert_eq!(resp.header("Cache-Control"), Some("no-store"));
        let body: Value = resp.into_json().unwrap();
        assert_eq!(body["browse"], false);
        assert_eq!(body["results"].as_array().unwrap().len(), 0);

        let resp = ureq::get(&format!("http://{addr}/api/search?q=Rust&from=2026-12-31&to=2026-01-01"))
            .call().unwrap();
        assert_eq!(resp.header("Cache-Control"), Some("no-store"));
        assert_eq!(resp.into_json::<Value>().unwrap()["results"].as_array().unwrap().len(), 0);

        for (url, want) in [
            (format!("http://{addr}/api/search?q=Rust&from=2026-01-02&limit=10"), 1),
            (format!("http://{addr}/api/search?q=Rust&to=2026-01-02&limit=10"), 1),
            (format!("http://{addr}/api/search?q=Rust&to=2026-01-01&limit=10"), 0),
            (format!("http://{addr}/api/search?q=Rust&project=codex&limit=10"), 1),
            (format!("http://{addr}/api/search?q=OpenCode&project=open&from=2026-01-02&to=2026-01-02&limit=10"), 1),
            (format!("http://{addr}/api/search?q=OpenCode&project=open&from=2026-01-03&limit=10"), 0),
        ] {
            let resp = ureq::get(&url).call().unwrap();
            assert_eq!(resp.header("Cache-Control"), Some("no-store"));
            assert_eq!(resp.into_json::<Value>().unwrap()["results"].as_array().unwrap().len(), want, "{url}");
        }

        let resp = ureq::get(&format!("http://{addr}/api/meta?sources=&project_query=no-such&from=2026-12-31&to=2026-01-01"))
            .call().unwrap();
        assert_eq!(resp.header("Cache-Control"), Some("no-store"));
        assert_eq!(resp.into_json::<Value>().unwrap()["total"].as_i64(),
            Some(f["sessions"].as_array().unwrap().len() as i64));

        let resp = ureq::get(&format!("http://{addr}/api/browse?sources=&project_query=no-such&from=2026-12-31&to=2026-01-01"))
            .call().unwrap();
        assert_eq!(resp.header("Cache-Control"), Some("no-store"));
        assert!(resp.into_json::<Value>().unwrap()["days"].as_array().is_some());
        let url = format!("http://{addr}/api/sessions");
        let resp = ureq::get(&url).call().unwrap();
        assert_eq!(resp.header("Cache-Control"), Some("no-store"));
        let got: Value = resp.into_json().unwrap();
        assert_eq!(got["sessions"].as_array().unwrap().len(), f["sessions"].as_array().unwrap().len());
        assert_eq!(got["ready"], true);
        let exp_sessions = f["sessions"].as_array().unwrap();
        for (g, e) in got["sessions"].as_array().unwrap().iter().zip(exp_sessions) {
            let gv = g.as_object().unwrap();
            for k in ["sid", "source", "label", "title", "project", "project_name", "started",
                      "ended", "day", "n_msg", "models", "branch", "src_file", "artifacts",
                      "hits", "auto", "open_level", "snippets"] {
                assert_eq!(gv[k], e[k], "sessions field {k}");
            }
            assert_eq!(gv["score"].as_f64(), e["score"].as_f64());
        }

        let s = got["sessions"].as_array().unwrap();
        assert_eq!((s[3]["sid"].as_str(), s[3]["auto"].as_i64()), (Some("opencode|s-open"), Some(1)));
        assert_eq!((s[5]["sid"].as_str(), s[5]["auto"].as_i64()), (Some("codex|s-day2"), Some(1)));

        let url = format!("http://{addr}/api/browse");
        let resp = ureq::get(&url).call().unwrap();
        assert_eq!(resp.header("Cache-Control"), Some("no-store"));
        let got: Value = resp.into_json().unwrap();
        assert_eq!(got["days"], f["browse_days"]);
        let days = got["days"].as_array().unwrap();
        assert_eq!(days.len(), 2);
        assert_eq!(days[0]["day"], "2026-01-02");
        assert_eq!(days[0]["items"][3]["sid"], "opencode|s-open");
        assert_eq!(days[1]["day"], "2025-12-31");
        assert_eq!(days[1]["items"][0]["sid"], "codex|s-day2");

        let url = format!("http://{addr}/api/session?id={}", url_encode("codex|s-codex"));
        let resp = ureq::get(&url).call().unwrap();
        assert_eq!(resp.header("Cache-Control"), Some("no-store"));
        let got: Value = resp.into_json().unwrap();
        assert_eq!(got, f["detail"], "session detail parity");
        assert_eq!(got["messages"].as_array().unwrap().iter()
            .map(|m| m["seq"].as_i64().unwrap()).collect::<Vec<_>>(), vec![1, 2]);

        let url = format!("http://{addr}/api/session?id={}", url_encode("opencode|s-open"));
        let resp = ureq::get(&url).call().unwrap();
        assert_eq!(resp.header("Cache-Control"), Some("no-store"));
        let got: Value = resp.into_json().unwrap();
        assert_eq!(got["session"]["auto"], 1);
        assert_eq!(got["session"]["open_level"], "app");
        assert_eq!(got["messages"].as_array().unwrap().iter()
            .map(|m| m["seq"].as_i64().unwrap()).collect::<Vec<_>>(), vec![1, 2]);

        match ureq::get(&format!("http://{addr}/api/session")).call() {
            Err(ureq::Error::Status(404, resp)) => {
                assert_eq!(resp.header("Cache-Control"), Some("no-store"));
                let body: Value = resp.into_json().unwrap();
                assert_eq!(body["error"], "缺少会话 id");
            }
            other => panic!("missing session id should be 404: {other:?}"),
        }
        let resp = ureq::get(&format!("http://{addr}/api/session?id=missing")).call().unwrap();
        assert_eq!(resp.header("Cache-Control"), Some("no-store"));
        let body: Value = resp.into_json().unwrap();
        assert_eq!(body["error"], "会话不在索引中");

        let url = format!("http://{addr}/api/meta");
        let resp = ureq::get(&url).call().unwrap();
        assert_eq!(resp.header("Cache-Control"), Some("no-store"));
        let got: Value = resp.into_json().unwrap();
        let sessions = f["sessions"].as_array().unwrap();
        assert_eq!(got["total"].as_i64(), Some(sessions.len() as i64));
        assert_eq!(got["messages"].as_i64(), Some(sessions.iter()
            .map(|s| s["n_msg"].as_i64().unwrap_or(0)).sum::<i64>()));
        assert_eq!(got["ready"], true);
        assert!(got["sources"].as_array().unwrap().len() >= 32);
        assert_eq!(got["registry_sources"]["github-copilot"], "vscode-copilot");
        let sources = got["sources"].as_array().unwrap();
        assert!(sources.len() >= 32);
        let source_n = |sid: &str| sources.iter().find(|s| s["source"] == sid)
            .and_then(|s| s["n"].as_i64()).unwrap_or(0);
        assert_eq!(source_n("opencode"), 1);
        assert_eq!(source_n("codex"), 2);

        let url = format!("http://{addr}/");
        let resp = ureq::get(&url).call().unwrap();
        assert_eq!(resp.header("Cache-Control"), Some("no-store"));
        let page: String = resp.into_string().unwrap();
        assert!(page.starts_with("<!doctype html>"));
        assert!(page.contains("AgentFind"));
        let resp = ureq::get(&format!("http://{addr}/api/agentfind")).call().unwrap();
        assert_eq!(resp.header("Cache-Control"), Some("no-store"));
        let id: Value = resp.into_json().unwrap();
        assert_eq!(id["service"], "AgentFind");
        assert_eq!(id["sessions_ui"], 1);
        assert_eq!(id["script"].as_str().unwrap().len(), 16);

        std::fs::write(dir.path().join("scan-status.json"),
            json!({"progress": "scanning", "ready": false, "last_scan": Value::Null}).to_string()).unwrap();
        let got: Value = ureq::get(&format!("http://{addr}/api/sessions")).call().unwrap().into_json().unwrap();
        assert_eq!(got["ready"], false);
        assert_eq!(got["progress"], "scanning");

        let url = format!("http://{addr}/api/search?q=Rust");
        match ureq::post(&url).send_string("") {
            Err(ureq::Error::Status(405, resp)) => {
                assert_eq!(resp.header("Cache-Control"), Some("no-store"));
            }
            other => panic!("search POST should be 405: {other:?}"),
        }

        match ureq::get(&format!("http://{addr}/api/no-such-route")).call() {
            Err(ureq::Error::Status(404, resp)) => {
                assert_eq!(resp.header("Cache-Control"), Some("no-store"));
                let body: Value = resp.into_json().unwrap();
                assert_eq!(body["error"], "not found");
            }
            other => panic!("unknown route should be 404: {other:?}"),
        }

        let url = format!("http://{addr}/api/desktop-feed");
        let resp = ureq::get(&url).call().unwrap();
        assert_eq!(resp.header("Cache-Control"), Some("no-store"));
        let got: Value = resp.into_json().unwrap();
        assert_eq!(got["recent"].as_array().unwrap().len(), 4);
        assert_eq!(got["recent"].as_array().unwrap().iter()
            .map(|r| r["sid"].as_str().unwrap()).collect::<Vec<_>>(),
            vec!["trae-cn|trae:msg-t1", "codex|s-codex", "claude|s-claude", "vscode-copilot|s-cop"]);
        assert_eq!(got["events"].as_array().unwrap().len(), 0);

        let url = format!("http://{addr}/api/open");
        match ureq::post(&url).send_string("{}") {
            Err(ureq::Error::Status(403, resp)) => {
                assert_eq!(resp.header("Cache-Control"), Some("no-store"));
            }
            other => panic!("open without header should be 403: {other:?}"),
        }
        match ureq::post(&url).set("X-Requested-With", "agentfind")
            .set("Origin", "https://evil.example").send_string("{}") {
            Err(ureq::Error::Status(403, resp)) => {
                assert_eq!(resp.header("Cache-Control"), Some("no-store"));
            }
            other => panic!("foreign origin should be 403: {other:?}"),
        }
        let resp = ureq::post(&url).set("X-Requested-With", "agentfind")
            .send_string("{").unwrap();
        assert_eq!(resp.header("Cache-Control"), Some("no-store"));
        let got: Value = resp.into_json().unwrap();
        assert!(got["error"].as_str().is_some());
        let resp = ureq::post(&url).set("X-Requested-With", "agentfind")
            .send_string(&"x".repeat(5000)).unwrap();
        assert_eq!(resp.header("Cache-Control"), Some("no-store"));
        let got: Value = resp.into_json().unwrap();
        assert!(got["error"].as_str().is_some());
        let got: Value = ureq::post(&url).set("X-Requested-With", "agentfind")
            .send_string(r#"{"sid":"nope"}"#).unwrap().into_json().unwrap();
        assert!(got["error"].as_str().unwrap().contains("不在索引"));

        worker.join().unwrap();
    }
}
