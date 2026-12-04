// T20 S6c：WorkBuddy 额度（本机累计已用）走 Rust。
//
// workbuddy.db 的 session_usage.credit_json 按会话记模型消耗；余额/到期日不在本地，
// 所以 kind=usage_only、left/total=null，绝不拿累计值冒充余额。只读，不写文件。

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn home() -> PathBuf {
    std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

fn db_for(store: &str, profile: Option<&str>) -> Result<PathBuf, String> {
    // 额度读取只接受档案目录；登录包里的 .info 凭据文件不是数据库目录，
    // 由 fetch_for_instance 先用登录包核对身份，再把 data_dir 传进来。
    if let Some(p) = profile.filter(|p| !p.trim().is_empty()) {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Err("WorkBuddy 账号包凭据不是档案目录，未读取本机使用库".into());
        }
        return Ok(p.join("workbuddy.db"));
    }
    let dir = if store == "workbuddy-intl" { ".workbuddy-ai" } else { ".workbuddy" };
    Ok(home().join(dir).join("workbuddy.db"))
}

fn open_ro(db: &Path) -> Result<rusqlite::Connection, String> {
    if !db.is_file() {
        return Err(format!(
            "没找到 {}（这个档案目录里没有 WorkBuddy 的使用库，该账号可能还没在这台机器上用过 WorkBuddy）",
            db.display()
        ));
    }
    rusqlite::Connection::open_with_flags(
        db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ).map_err(|e| format!("读不了 {}：{e}", db.display()))
}

fn credit_sum(s: &str) -> f64 {
    let Ok(v) = serde_json::from_str::<Value>(s) else { return 0.0 };
    v.as_object().into_iter().flatten()
        .filter_map(|(_, x)| x.as_f64().or_else(|| x.as_str().and_then(|s| s.parse().ok())))
        .sum()
}

fn last_text(ms: i64) -> String {
    if ms <= 0 { return String::new(); }
    use chrono::TimeZone;
    chrono::Local.timestamp_millis_opt(ms).single()
        .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

fn trend(db: &Path, days: i64) -> Value {
    let con = match open_ro(db) { Ok(c) => c, Err(e) => return json!({"error": e}) };
    let mut stmt = match con.prepare(
        "select su.credit_json, su.updated_at, s.updated_at \
         from session_usage su left join sessions s on s.id = su.session_id",
    ) {
        Ok(s) => s,
        Err(e) => return json!({"error": format!("读不了 {}：{e}", db.display())}),
    };
    let rows = stmt.query_map([], |r| {
        Ok((r.get::<_, Option<String>>(0)?.unwrap_or_default(),
            r.get::<_, Option<i64>>(1)?.unwrap_or(0),
            r.get::<_, Option<i64>>(2)?.unwrap_or(0)))
    });
    let Ok(rows) = rows else { return json!({"error": "读不了 session_usage"}) };
    let cutoff = chrono::Local::now().date_naive() - chrono::Duration::days(days.max(1) - 1);
    let mut by_day: std::collections::BTreeMap<String, (f64, i64)> = std::collections::BTreeMap::new();
    for (cj, su_ts, s_ts) in rows.flatten() {
        if cj.is_empty() { continue; }
        let credits = credit_sum(&cj);
        let ts = if s_ts != 0 { s_ts } else { su_ts };
        if ts == 0 { continue; }
        use chrono::TimeZone;
        let Some(dt) = chrono::Local.timestamp_millis_opt(ts).single() else { continue };
        if dt.date_naive() < cutoff { continue; }
        let e = by_day.entry(dt.format("%Y-%m-%d").to_string()).or_insert((0.0, 0));
        e.0 += credits;
        e.1 += 1;
    }
    if by_day.is_empty() {
        return json!({"error": format!("{} 近 {days} 天没有消耗记录", db.display())});
    }
    let out: Vec<Value> = by_day.iter().map(|(d, (c, n))| json!({
        "date": d, "credits": (c * 1000.0).round() / 1000.0, "sessions": n,
    })).collect();
    let total = ((out.iter().filter_map(|x| x["credits"].as_f64()).sum::<f64>()) * 1000.0).round() / 1000.0;
    let peak = out.iter().max_by(|a, b| {
        a["credits"].as_f64().unwrap_or(0.0).partial_cmp(&b["credits"].as_f64().unwrap_or(0.0)).unwrap_or(std::cmp::Ordering::Equal)
    }).cloned().unwrap_or_else(|| json!({}));
    json!({
        "unit": "credits", "days": out, "total": total,
        "from": out.first().and_then(|x| x["date"].as_str()),
        "to": out.last().and_then(|x| x["date"].as_str()),
        "peak": peak["credits"], "peak_date": peak["date"],
        "db": db.to_string_lossy(), "attribution": "session-last-activity",
    })
}

pub(crate) fn fetch_at(store: &str, db: &Path, profile: Option<&str>) -> Result<crate::local_quota::Quota, String> {
    let con = open_ro(db)?;
    let mut stmt = con.prepare("select used, updated_at, credit_json from session_usage")
        .map_err(|e| format!("读不了 {}：{e}", db.display()))?;
    let rows = stmt.query_map([], |r| {
        Ok((r.get::<_, Option<i64>>(0)?.unwrap_or(0),
            r.get::<_, Option<i64>>(1)?.unwrap_or(0),
            r.get::<_, Option<String>>(2)?.unwrap_or_default()))
    }).map_err(|e| format!("读不了 {}：{e}", db.display()))?;
    let mut n = 0i64;
    let mut used = 0.0;
    let mut last_ts = 0i64;
    for (u, ts, cj) in rows.flatten() {
        n += 1;
        let _ = u;
        if ts > last_ts { last_ts = ts; }
        used += credit_sum(&cj);
    }
    if n == 0 {
        return Err("session_usage 是空的（可能刚装好还没聊过）".into());
    }
    let account = if profile.filter(|p| !p.trim().is_empty()).is_some() {
        format!("该档案累计已用（{}）", db.parent().and_then(|p| p.file_name()).and_then(|s| s.to_str()).unwrap_or(""))
    } else {
        "本机累计（不分账号）".into()
    };
    Ok(crate::local_quota::Quota {
        user_id: String::new(), account, user_type: "usage_only".into(),
        left: None, total: None, expires_on: String::new(), exceeded: false,
        portions: Vec::new(), groups: Vec::new(), plan_name: String::new(),
        unit: "credits".into(), kind: "usage_only".into(),
        used: (used * 100.0).round() / 100.0,
        sessions: n, last_active: last_text(last_ts),
        source: "server".into(), live_error: String::new(), auth_from: String::new(),
        granted_total: None, trend: trend(db, 365),
    })
}

pub fn fetch(store: &str, profile: Option<&str>) -> Result<crate::local_quota::Quota, String> {
    let db = db_for(store, profile)?;
    fetch_at(store, &db, profile)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credit_json_accepts_string_amounts() {
        assert_eq!(credit_sum(r#"{"m1":"1.5","m2":2.5}"#), 4.0);
        assert_eq!(credit_sum(r#"{"m1":-1.5,"m2":"2.5"}"#), 1.0);
    }

    #[test]
    fn summary_and_trend_match_python_semantics() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("workbuddy.db");
        let now = chrono::Local::now().timestamp_millis();
        let con = rusqlite::Connection::open(&db).unwrap();
        con.execute_batch(&format!(
            "create table sessions (id text primary key, updated_at integer);\
             create table session_usage (session_id text, used integer, updated_at integer, credit_json text);\
             insert into sessions values ('s1', {now});\
             insert into session_usage values ('s1', 100, {now}, '{{\"m1\": 1.5, \"m2\": 2.5}}');\
             insert into session_usage values ('s1', 50, {now}, '{{\"m1\": 1}}');"
        )).unwrap();
        drop(con);
        let q = fetch_at("workbuddy", &db, None).unwrap();
        assert_eq!(q.kind, "usage_only");
        assert_eq!(q.left, None);
        assert_eq!(q.total, None);
        assert_eq!(q.sessions, 2);
        assert_eq!(q.used, 5.0);
        assert!(!q.last_active.is_empty());
        assert!(q.trend["days"].is_array());
    }
}
