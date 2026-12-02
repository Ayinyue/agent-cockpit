// T20 S7e：Antigravity / Coze / ima / Marvis 身份读取走 Rust。
//
// 四家都没有可用的余额口径（Marvis 的钱包只在它自己进程内），所以只认人：
// left/total 保持 null，绝不拿 0 冒充额度。

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn appdata() -> PathBuf {
    std::env::var("APPDATA").map(PathBuf::from).unwrap_or_default()
}

fn localappdata() -> PathBuf {
    std::env::var("LOCALAPPDATA").map(PathBuf::from).unwrap_or_default()
}

fn home() -> PathBuf {
    std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME"))
        .map(PathBuf::from).unwrap_or_default()
}

fn account_only(user_id: String, account: String, source: &str, auth_from: String, live_error: String) -> crate::local_quota::Quota {
    crate::local_quota::Quota {
        user_id, account, user_type: String::new(), left: None, total: None,
        expires_on: String::new(), exceeded: false, portions: Vec::new(), groups: Vec::new(),
        plan_name: String::new(), unit: "credits".into(), kind: "full".into(),
        used: 0.0, sessions: 0, last_active: String::new(), source: source.into(),
        live_error, auth_from, granted_total: None, trend: Value::Null,
    }
}

// ── Antigravity ─────────────────────────────────────────────────────────────

pub(crate) fn antigravity_from(st: &Value, db: &str) -> Result<crate::local_quota::Quota, String> {
    let name = st["name"].as_str().unwrap_or("").trim().to_string();
    let email = st["email"].as_str().unwrap_or("").trim().to_string();
    if name.is_empty() && email.is_empty() {
        return Err("antigravityAuthStatus 里没有账号信息".into());
    }
    let uid = if !email.is_empty() { email.clone() } else { name.clone() };
    let mut q = account_only(uid.clone(), if !name.is_empty() { name } else { email }, "local-cache",
        db.into(), "Antigravity 按 Google 账号计费，客户端没有可查的余额接口，本地只读得到登录的是谁".into());
    q.user_type = "Google 账号".into();
    Ok(q)
}

fn copy_db(db: &Path, tmp: &Path) -> Result<(), String> {
    for suf in ["", "-journal", "-wal", "-shm"] {
        let src = PathBuf::from(format!("{}{suf}", db.display()));
        if src.is_file() {
            std::fs::copy(&src, PathBuf::from(format!("{}{suf}", tmp.display())))
                .map_err(|e| format!("读 Antigravity 登录档案失败：{e}"))?;
        }
    }
    Ok(())
}

pub fn antigravity(profile: Option<&str>) -> Result<crate::local_quota::Quota, String> {
    let root = profile.filter(|p| !p.trim().is_empty()).map(PathBuf::from)
        .unwrap_or_else(|| appdata().join("Antigravity"));
    let cands = [root.join("User/globalStorage/state.vscdb"), root.join("state.vscdb"),
                 root.join("User/globalStorage/state.vscdb.backup"), root.join("state.vscdb.backup")];
    let db = cands.iter().find(|p| p.is_file()).ok_or_else(|| format!(
        "没找到 Antigravity 的登录档案（{} 不存在）——该账号可能没在这台机器上登录过", cands[0].display()))?;
    let tmp = std::env::temp_dir().join(format!("agenthub-antigravity-{}.sqlite", std::process::id()));
    copy_db(db, &tmp)?;
    let con = rusqlite::Connection::open_with_flags(&tmp,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(|e| format!("读 Antigravity 登录档案失败：{e}"))?;
    let st: Option<String> = con.query_row("select value from ItemTable where key='antigravityAuthStatus'", [], |r| r.get(0)).ok();
    let _ = std::fs::remove_file(&tmp);
    let st = st.ok_or_else(|| "Antigravity 的 state.vscdb 里没有 antigravityAuthStatus——这台机器上没登录过 Google 账号".to_string())?;
    let v: Value = serde_json::from_str(&st).map_err(|_| "antigravityAuthStatus 不是 JSON".to_string())?;
    antigravity_from(&v, &db.to_string_lossy())
}

// ── Coze ────────────────────────────────────────────────────────────────────

pub(crate) fn coze_from(uid: &str, hit: &str) -> Result<crate::local_quota::Quota, String> {
    if uid.is_empty() { return Err("Coze 的本地存储里没找到 userId".into()); }
    let mut q = account_only(uid.into(), format!("Coze 账号 {uid}"), "local-cache", hit.into(),
        "Coze 的余额只在官网/小程序里看，桌面端没有可调的余额接口，本地只读得到登录的是谁".into());
    q.user_type = "Coze 账号".into();
    Ok(q)
}

fn walk_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() { walk_files(&p, out); }
        else if matches!(p.extension().and_then(|s| s.to_str()), Some("ldb") | Some("log"))
            && p.to_string_lossy().contains("Local Storage") { out.push(p); }
    }
}

pub fn coze(profile: Option<&str>) -> Result<crate::local_quota::Quota, String> {
    let root = profile.filter(|p| !p.trim().is_empty()).map(PathBuf::from)
        .unwrap_or_else(|| appdata().join("Coze"));
    if !root.is_dir() { return Err(format!("没找到 Coze 的档案目录（{} 不存在）", root.display())); }
    let mut files = Vec::new();
    walk_files(&root, &mut files);
    files.sort();
    for f in files {
        let Ok(bytes) = std::fs::read(&f) else { continue };
        let text = String::from_utf8_lossy(&bytes);
        let Some(pos) = text.find("\"user\"") else { continue };
        let after = &text[pos + 6..];
        let Some(colon) = after.find(':') else { continue };
        let tail = after[colon + 1..].trim_start();
        if !tail.starts_with('"') { continue; }
        let digits: String = tail[1..].chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.len() >= 6 { return coze_from(&digits, &f.to_string_lossy()); }
    }
    Err("Coze 的本地存储里没找到 userId（这台机器上没登录过账号，或登录态还没落到本机分区）".into())
}

// ── ima ─────────────────────────────────────────────────────────────────────

pub(crate) fn ima_from(meta: &Value, from: &str) -> Result<crate::local_quota::Quota, String> {
    let info = meta.get("user_info").cloned().unwrap_or_else(|| json!({}));
    let op = info.get("open_info").cloned().unwrap_or_else(|| json!({}));
    let km = info.get("knowledge_matrix_info").cloned().unwrap_or_else(|| json!({}));
    let uid = meta["user_id"].as_str().or_else(|| op["uid"].as_str()).or_else(|| km["uid"].as_str()).unwrap_or("");
    if uid.is_empty() { return Err("ima.copilot 的 account_meta 里没有 user_id".into()); }
    let nick = op["nickname"].as_str().or_else(|| km["nickname"].as_str()).unwrap_or("");
    let mut q = account_only(uid.into(), if nick.is_empty() { uid.into() } else { nick.into() },
        "local-cache", from.into(), String::new());
    q.user_type = "ima.copilot".into();
    Ok(q)
}

pub fn ima(_profile: Option<&str>) -> Result<crate::local_quota::Quota, String> {
    let f = localappdata().join("ima.copilot/User Data/Default/Preferences");
    let root: Value = serde_json::from_str(&std::fs::read_to_string(&f)
        .map_err(|_| format!("没找到 ima.copilot 的账号信息（{} 里没有 account_meta）", f.display()))?)
        .map_err(|_| "ima Preferences 不是 JSON".to_string())?;
    let meta = root["tencent"]["wxlogin"]["account_meta"].as_str().unwrap_or("");
    let m: Value = serde_json::from_str(meta).map_err(|_| "ima account_meta 不是 JSON".to_string())?;
    ima_from(&m, &f.to_string_lossy())
}

// ── Marvis ──────────────────────────────────────────────────────────────────

pub(crate) fn marvis_from(openid: &str, from: &str, kind: &str) -> Result<crate::local_quota::Quota, String> {
    if openid.is_empty() { return Err("没找到 Marvis 登录态（Marvis 可能没在这台机器上登录过）".into()); }
    let acct = format!("{}…", openid.chars().take(8).collect::<String>());
    let mut q = account_only(openid.into(), acct, "local-cache", from.into(),
        "Marvis 的额度只在它自己进程的本地网关里，程序没在运行就取不到；日志里也没有钱包响应".into());
    q.user_type = if kind.is_empty() { "Marvis".into() } else { format!("Marvis（{kind}）") };
    Ok(q)
}

fn marvis_dirs(profile: Option<&str>) -> Vec<PathBuf> {
    if let Some(p) = profile.filter(|p| !p.trim().is_empty()) { return vec![PathBuf::from(p)]; }
    let mut out = vec![home().join(".marvis")];
    let u = home().join("AppData/Roaming/Tencent/Marvis/User");
    if let Ok(rd) = std::fs::read_dir(&u) {
        let mut v: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_dir() && p.file_name().and_then(|s| s.to_str()) != Some("default_user")).collect();
        v.sort(); out.extend(v);
    }
    out.into_iter().filter(|p| p.is_dir()).collect()
}

fn marvis_local_storage() -> Option<(String, String)> {
    let r = appdata().join("Tencent/Marvis/electron_data/Local Storage/leveldb");
    let mut files = Vec::new();
    walk_files(&r, &mut files);
    files.sort();
    for f in files {
        let Ok(bytes) = std::fs::read(&f) else { continue };
        let text = String::from_utf8_lossy(&bytes);
        if let Some(pos) = text.find("login_openid") {
            let after = &text[pos + 12..];
            if let Some(q) = after.find('"') {
                let rest = &after[q + 1..];
                if let Some(end) = rest.find('"') {
                    let openid = &rest[..end];
                    if openid.len() >= 4 { return Some((openid.to_string(), f.to_string_lossy().into_owned())); }
                }
            }
        }
    }
    None
}

fn marvis_wallet_evidence() -> bool {
    let mut roots = vec![appdata().join("Tencent/Marvis"), localappdata().join("Tencent/Marvis")];
    roots.dedup();
    for r in roots {
        let mut files = Vec::new();
        walk_files(&r, &mut files);
        for f in files {
            if f.file_name().and_then(|s| s.to_str()) != Some("Marvis.log") { continue; }
            if let Ok(b) = std::fs::read(&f) {
                if String::from_utf8_lossy(&b).contains("token.wallet") { return true; }
            }
        }
    }
    false
}

pub(crate) fn marvis_login(profile: Option<&str>) -> Result<(String, String, String), String> {
    for d in marvis_dirs(profile) {
        let f = d.join("mobile_address.json");
        if !f.is_file() { continue; }
        let Ok(j) = serde_json::from_str::<Value>(&std::fs::read_to_string(&f).unwrap_or_default()) else { continue };
        if j["access_token"].as_str().unwrap_or("").is_empty() { continue; }
        let openid = j["mobile_open_id"].as_str().unwrap_or("").to_string();
        if !openid.is_empty() { return Ok((openid, f.to_string_lossy().into_owned(), "mobile_address.json(明文)".into())); }
    }
    if let Some((openid, from)) = marvis_local_storage() {
        return Ok((openid, from, "Local Storage(login_openid 明文)".into()));
    }
    Err("没找到 Marvis 登录态（Marvis 可能没在这台机器上登录过）".into())
}

pub fn marvis(profile: Option<&str>) -> Result<crate::local_quota::Quota, String> {
    let (openid, from, kind) = marvis_login(profile)?;
    marvis_from(&openid, &from, &kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Value {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..").join("tests").join("fixtures").join(name);
        serde_json::from_str(&std::fs::read_to_string(path).expect("read fixture")).expect("fixture json")
    }

    fn check(q: &crate::local_quota::Quota, e: &Value) {
        assert_eq!(q.user_id, e["user_id"].as_str().unwrap());
        assert_eq!(q.account, e["account"].as_str().unwrap());
        assert_eq!(q.left, None);
        assert_eq!(q.total, None);
        assert_eq!(q.source, e["source"].as_str().unwrap());
    }

    #[test]
    fn four_identity_fixtures_match() {
        let a = fixture("identity-antigravity.json");
        check(&antigravity_from(&a["status"], "synthetic").unwrap(), &a["expected"]);
        let c = fixture("identity-coze.json");
        check(&coze_from(c["uid"].as_str().unwrap(), c["hit"].as_str().unwrap()).unwrap(), &c["expected"]);
        let i = fixture("identity-ima.json");
        check(&ima_from(&i["meta"], i["from"].as_str().unwrap()).unwrap(), &i["expected"]);
        let m = fixture("identity-marvis.json");
        check(&marvis_from(m["openid"].as_str().unwrap(), m["from"].as_str().unwrap(), m["kind"].as_str().unwrap()).unwrap(), &m["expected"]);
    }

    #[test]
    fn antigravity_identity_keeps_balance_null() {
        let q = antigravity_from(&json!({"name":"A","email":"a@example.com"}), "synthetic").unwrap();
        assert_eq!(q.user_id, "a@example.com");
        assert_eq!(q.left, None);
        assert_eq!(q.total, None);
        assert_eq!(q.source, "local-cache");
    }

    #[test]
    fn coze_identity_uses_numeric_user() {
        let q = coze_from("123456789", "synthetic").unwrap();
        assert_eq!(q.account, "Coze 账号 123456789");
        assert_eq!(q.left, None);
    }

    #[test]
    fn ima_identity_prefers_nickname() {
        let q = ima_from(&json!({"user_id":"u1","user_info":{"open_info":{"nickname":"ima 测试号"}}}), "synthetic").unwrap();
        assert_eq!(q.user_id, "u1");
        assert_eq!(q.account, "ima 测试号");
    }

    #[test]
    fn marvis_identity_keeps_wallet_unknown() {
        let q = marvis_from("openid-1", "synthetic", "Local Storage").unwrap();
        assert_eq!(q.user_id, "openid-1");
        assert_eq!(q.left, None);
        assert!(!q.live_error.is_empty());
    }
}
