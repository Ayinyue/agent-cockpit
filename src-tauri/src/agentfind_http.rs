//! AgentFind 的 Rust HTTP 路由层。当前先接 `GET /api/search`，复用
//! `agentfind_index::search`；其余路由仍由 Python 服务提供。
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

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

/// 与 Python `/api/search` 的查询参数和稳定响应字段保持一致。
pub fn search_response(db: &Path, raw_query: &str) -> Result<Value, String> {
    let ps = params(raw_query);
    let q = get(&ps, "q").unwrap_or("").trim();
    let sources = get(&ps, "sources").unwrap_or("").split(',')
        .filter(|s| !s.is_empty()).map(str::to_string).collect();
    let limit = get(&ps, "limit").and_then(|s| s.parse::<usize>().ok()).unwrap_or(60).min(300);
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
    let con = Connection::open_with_flags(db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(|e| format!("打开会话索引失败：{e}"))?;
    let results = crate::agentfind_index::search(&con, q, &opts)?;
    Ok(json!({
        "results": results,
        "total": Value::Null,
        "browse": false,
        "progress": Value::Null,
        "scanned": false,
        "last_scan": Value::Null
    }))
}

fn send(req: tiny_http::Request, status: u16, body: String) {
    let header = tiny_http::Header::from_bytes("Content-Type", "application/json; charset=utf-8").unwrap();
    let _ = req.respond(tiny_http::Response::from_string(body)
        .with_status_code(status).with_header(header));
}

pub fn handle(mut req: tiny_http::Request, db: &Path) {
    let url = req.url().to_string();
    let (path, query) = url.split_once('?').unwrap_or((&url, ""));
    if path != "/api/search" {
        send(req, 404, json!({"error": "not found"}).to_string());
        return;
    }
    match search_response(db, query) {
        Ok(v) => send(req, 200, v.to_string()),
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
    fn endpoint_matches_python_golden() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("tests")
            .join("fixtures").join("agentfind-search-golden.json");
        let f: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("index.sqlite");
        std::fs::write(&db, crate::secrets::b64_decode(f["index_b64"].as_str().unwrap()).unwrap()).unwrap();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let queries = f["queries"].as_array().unwrap().clone();
        let count = queries.len();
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
        worker.join().unwrap();
    }
}
