// T20 S7f：Marvis Token 钱包走 Rust。
//
// 登录态复用 identity_quota；额度优先连 Marvis 本地网关的裸 WebSocket，
// 失败回退日志里最后一次 token.wallet 响应。日志响应可能只截到半行，
// 只接受完整收尾的键值，绝不把半截数字当余额。

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn appdata() -> PathBuf {
    std::env::var("APPDATA").map(PathBuf::from).unwrap_or_default()
}
fn localappdata() -> PathBuf {
    std::env::var("LOCALAPPDATA").map(PathBuf::from).unwrap_or_default()
}
fn programfiles() -> PathBuf {
    std::env::var("ProgramFiles").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from("C:/Program Files"))
}

fn logs() -> Vec<PathBuf> {
    let roots = [localappdata().join("Programs/Marvis/Application"), programfiles().join("Marvis/Application")];
    let mut out = Vec::new();
    for r in roots {
        let Ok(rd) = std::fs::read_dir(&r) else { continue };
        for e in rd.flatten() {
            let p = e.path().join("logs").join("Marvis.log");
            if p.is_file() { out.push(p); }
        }
    }
    out.sort_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).unwrap_or(UNIX_EPOCH));
    out.reverse();
    out
}

fn gateway_from_text(text: &str) -> Option<(String, u16)> {
    let mut found = None;
    let mut pos = 0;
    while let Some(i) = text[pos..].find("token= ") {
        let start = pos + i + 7;
        let tail = &text[start..];
        let token: String = tail.chars().take_while(|c| c.is_ascii_hexdigit() || *c == '-').collect();
        if token.len() == 36 {
            if let Some(j) = tail.find(", port= ") {
                let num: String = tail[j + 8..].chars().take_while(|c| c.is_ascii_digit()).collect();
                if let Ok(port) = num.parse::<u16>() { found = Some((token, port)); }
            }
        }
        pos = start;
        if pos >= text.len() { break; }
    }
    found
}

fn gateway() -> Option<(String, u16)> {
    for lg in logs() {
        if let Ok(text) = std::fs::read_to_string(&lg) {
            if let Some(g) = gateway_from_text(&text) { return Some(g); }
        }
    }
    None
}

/// 从一行/整份日志里取最后一个 token.wallet 响应。返回所有完整收尾的数值键值。
pub(crate) fn wallet_from_text(text: &str) -> Option<(Value, String)> {
    let mut last: Option<Value> = None;
    for line in text.lines() {
        if !line.contains("token.wallet") { continue; }
        let mut map = serde_json::Map::new();
        for key in ["avail_tokens", "remaining_tokens", "total_tokens", "frozen_tokens", "saved_tokens", "total_cost"] {
            let Some(pos) = line.find(key) else { continue };
            let tail = &line[pos + key.len()..];
            let Some(c) = tail.find(':') else { continue };
            let after = &tail[c + 1..];
            let Some(q) = after.find('"') else { continue };
            let valpart = &after[q + 1..];
            let digits: String = valpart.chars().take_while(|ch| ch.is_ascii_digit() || *ch == '.' || *ch == '-').collect();
            if digits.is_empty() { continue; }
            let rest = &valpart[digits.len()..];
            if rest.trim_start_matches('\\').starts_with('"') {
                map.insert(key.to_string(), Value::String(digits));
            }
        }
        if map.contains_key("avail_tokens") { last = Some(Value::Object(map)); }
    }
    last.map(|v| (v, String::new()))
}

fn wallet_from_logs() -> Option<(Value, String)> {
    for lg in logs() {
        if let Ok(text) = std::fs::read_to_string(&lg) {
            if let Some((v, _)) = wallet_from_text(&text) { return Some((v, lg.to_string_lossy().into_owned())); }
        }
    }
    None
}

fn ws_key() -> String {
    let n = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
        ^ ((std::process::id() as u128) << 64);
    let bytes = n.to_le_bytes();
    crate::secrets::b64_encode(&bytes[..16])
}

fn ws_call(token: &str, port: u16, timeout: Duration) -> Result<Value, String> {
    let mut s = TcpStream::connect(("127.0.0.1", port))
        .map_err(|e| format!("本地网关 {port} 连不上（{e}）——Marvis 没在运行"))?;
    let _ = s.set_read_timeout(Some(timeout));
    let _ = s.set_write_timeout(Some(timeout));
    let req = format!("GET /?token={} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 13\r\n\r\n", token, ws_key());
    s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = s.read(&mut tmp).map_err(|e| e.to_string())?;
        if n == 0 { return Err("网关握手就断了（token 已失效或 Marvis 已退出）".into()); }
        buf.extend_from_slice(&tmp[..n]);
    }
    let pos = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    let head = String::from_utf8_lossy(&buf[..pos]);
    if !head.lines().next().unwrap_or("").contains(" 101 ") { return Err(format!("网关拒绝握手：{}", head.chars().take(80).collect::<String>())); }
    let mut rest = buf[pos..].to_vec();
    let body = json!({"event":"agent.action","requestId":"1","payload":{"action":"token.wallet"}}).to_string();
    let mask = [0x31u8, 0x42, 0x53, 0x64];
    let mut frame = vec![0x81];
    if body.len() < 126 { frame.push(0x80 | body.len() as u8); }
    else { frame.push(0x80 | 126); frame.extend_from_slice(&(body.len() as u16).to_be_bytes()); }
    frame.extend_from_slice(&mask);
    frame.extend(body.bytes().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    s.write_all(&frame).map_err(|e| e.to_string())?;
    let deadline = Instant::now() + timeout;
    let need = |rest: &mut Vec<u8>, n: usize, s: &mut TcpStream| -> Result<Vec<u8>, String> {
        while rest.len() < n {
            let mut t = [0u8; 65536];
            let r = s.read(&mut t).map_err(|e| e.to_string())?;
            if r == 0 { return Err("网关关闭了连接".into()); }
            rest.extend_from_slice(&t[..r]);
        }
        Ok(rest.drain(..n).collect())
    };
    while Instant::now() < deadline {
        let h = need(&mut rest, 2, &mut s)?;
        let mut ln = (h[1] & 0x7f) as usize;
        if ln == 126 { let x = need(&mut rest, 2, &mut s)?; ln = u16::from_be_bytes([x[0], x[1]]) as usize; }
        else if ln == 127 { let x = need(&mut rest, 8, &mut s)?; ln = u64::from_be_bytes(x.try_into().unwrap()) as usize; }
        if h[1] & 0x80 != 0 { let _ = need(&mut rest, 4, &mut s)?; }
        let payload = need(&mut rest, ln, &mut s)?;
        let Ok(d) = serde_json::from_slice::<Value>(&payload) else { continue };
        if d["type"].as_str() == Some("ack") && d["requestId"].as_str() == Some("1") {
            let data = d.get("data").cloned().unwrap_or_else(|| json!({}));
            if data.is_object() && !data.as_object().unwrap().is_empty() { return Ok(data); }
            return Err("网关回包里没有 data".into());
        }
        if d["type"].as_str() == Some("error") { return Err(format!("网关报错：{}", d["message"].as_str().unwrap_or(""))); }
    }
    Err("等网关回包超时".into())
}

fn f(v: &Value) -> f64 {
    v.as_f64().or_else(|| v.as_i64().map(|x| x as f64))
        .or_else(|| v.as_str().and_then(|s| s.parse().ok())).unwrap_or(0.0)
}

fn shape(wallet: &Value, openid: &str, from: &str, kind: &str, source: &str, note: &str) -> Result<crate::local_quota::Quota, String> {
    let avail = f(&wallet["avail_tokens"]).max(f(&wallet["remaining_tokens"]));
    let frozen = f(&wallet["frozen_tokens"]);
    let saved = f(&wallet["saved_tokens"]);
    let cost = f(&wallet["total_cost"]);
    let total = if f(&wallet["total_tokens"]) != 0.0 { f(&wallet["total_tokens"]) } else { avail + frozen + cost };
    let uid = wallet["openid"].as_str().filter(|s| !s.is_empty()).unwrap_or(openid);
    let scope = format!("按 token 计数，Marvis 没有分档也没有到期{}",
        if frozen != 0.0 || saved != 0.0 { format!("（冻结 {frozen}｜省下 {saved}）") } else { String::new() });
    let shaped = json!({
        "userId": uid, "userType": format!("Marvis{}", wallet["status"].as_str().map(|s| format!("·status{s}")).unwrap_or_default()),
        "expiresAt": 0, "isQuotaExceeded": avail <= 0.0,
        "totalUsagePercentage": if total > 0.0 { cost / total } else { 0.0 },
        "vendorGroups": [{"name": "Token 钱包", "unit": "token", "total": total, "used": cost,
            "remaining": avail, "expiresAt": 0, "scope": scope, "items": []}],
        "raw": wallet,
    });
    let raw = json!({"data": shaped, "who": {"userId": openid, "name": ""},
        "source": source, "auth_from": from, "auth_kind": kind});
    let mut e = crate::local_quota::qoder_entry_from_raw("marvis", &raw)?;
    let mut groups = e["groups"].as_array().cloned().unwrap_or_default();
    for g in groups.iter_mut() {
        if let Some(rem) = g["remaining"].as_f64() { g["left"] = json!(rem); g["live_left"] = json!(rem); }
    }
    e["groups"] = json!(groups);
    let gl: Vec<f64> = e["groups"].as_array().into_iter().flatten().filter_map(|g| g["left"].as_f64()).collect();
    let gt: Vec<f64> = e["groups"].as_array().into_iter().flatten().filter_map(|g| g["total"].as_f64()).collect();
    e["left"] = if gl.is_empty() { Value::Null } else { json!(gl.iter().sum::<f64>()) };
    e["total"] = if gt.is_empty() { Value::Null } else { json!(gt.iter().sum::<f64>()) };
    let account = e["account"].as_str().unwrap_or("").to_string();
    let merged = crate::quota_ledger::merge("marvis", &account, &e["groups"]);
    e["groups"] = merged;
    let stdout = serde_json::to_vec(&json!([e])).map_err(|e| e.to_string())?;
    let mut q = crate::local_quota::parse_quota_output("marvis", None, true, &stdout, &[])?;
    q.source = source.into();
    if source != "server" { q.live_error = note.into(); }
    Ok(q)
}

pub fn fetch(profile: Option<&str>) -> Result<crate::local_quota::Quota, String> {
    let (openid, from, kind) = crate::identity_quota::marvis_login(profile)?;
    if let Some((token, port)) = gateway() {
        if let Ok(data) = ws_call(&token, port, Duration::from_secs(6)) {
            return shape(&data, &openid, &from, &kind, "server", "");
        }
    }
    if let Some((wallet, lg)) = wallet_from_logs() {
        return shape(&wallet, &openid, &from, &kind, "local-cache",
            &format!("读的是 Marvis 日志里最后一次钱包响应（{lg}）"));
    }
    let acct = format!("{}…", openid.chars().take(8).collect::<String>());
    Ok(crate::local_quota::Quota {
        user_id: openid, account: acct, user_type: "Marvis".into(), left: None, total: None,
        expires_on: String::new(), exceeded: false, portions: Vec::new(), groups: Vec::new(),
        plan_name: String::new(), unit: "token".into(), kind: "full".into(), used: 0.0,
        sessions: 0, last_active: String::new(), source: "local-cache".into(),
        live_error: "Marvis 的额度只在它自己进程的本地网关里，程序没在运行就取不到；日志里也没有钱包响应".into(),
        auth_from: from, granted_total: None, trend: Value::Null,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wallet_log_fixture_matches_python() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..").join("tests").join("fixtures").join("marvis-wallet-parity.json");
        let f: Value = serde_json::from_str(&std::fs::read_to_string(&path).expect("read fixture"))
            .expect("fixture json");
        let (got, _) = wallet_from_text(f["log"].as_str().unwrap()).expect("wallet hit");
        assert_eq!(got, f["expected"], "Marvis 日志钱包必须与 Python 一致");
    }

    #[test]
    fn wallet_log_parser_rejects_truncated_number_and_keeps_complete_pairs() {
        let line = "x \\\"action\\\":\\\"token.wallet\\\",\\\"data\\\":{\\\"avail_tokens\\\":\\\"123.5\\\",\\\"total_tokens\\\":\\\"200\\\",\\\"bad\\\":\\\"9";
        let (v, _) = wallet_from_text(line).expect("wallet hit");
        assert_eq!(v["avail_tokens"], "123.5");
        assert_eq!(v["total_tokens"], "200");
        assert!(v.get("bad").is_none(), "半截数字不能当真实值");
    }
}
