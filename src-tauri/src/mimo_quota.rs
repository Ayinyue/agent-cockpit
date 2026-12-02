// T20 S6b：Xiaomi MiMo 只读身份。
//
// 厂商没有可用的余额接口（已存 passToken 仍 401），本地只能从 Cookies 认人；
// 因此 left/total 必须保持 null，不能画成 0。Cookies 可能被客户端独占，
// 先复制到临时目录再只读查询。

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn appdata() -> PathBuf {
    std::env::var("APPDATA").map(PathBuf::from).unwrap_or_default()
}

fn root(profile: Option<&str>) -> PathBuf {
    profile.filter(|p| !p.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| appdata().join("Xiaomi MiMo"))
}

fn cookie_db(root: &Path) -> PathBuf {
    let p = root.join("Partitions").join("xiaomi-account").join("Network").join("Cookies");
    if p.is_file() { p } else { root.join("Network").join("Cookies") }
}

fn local_state(root: &Path) -> PathBuf {
    let p = root.join("Local State");
    if p.is_file() { p } else { root.parent().unwrap_or(root).join("Local State") }
}

fn decrypt(key: &[u8; 32], blob: &[u8]) -> Option<String> {
    if blob.len() < 15 || &blob[..3] != b"v10" {
        return None;
    }
    let pt = crate::agentcrypt::aes_gcm_decrypt(key, &blob[3..15], &blob[15..], &[]).ok()?;
    Some(String::from_utf8_lossy(&pt).into_owned())
}

fn read_cookies(root: &Path) -> Result<(Vec<String>, Value), String> {
    let db = cookie_db(root);
    if !db.is_file() {
        return Err(format!(
            "没找到 Xiaomi MiMo 的 cookie 库（{} 不存在）——该账号可能没在这台机器上登录过",
            db.display()
        ));
    }
    let tmp = std::env::temp_dir().join(format!(
        "agenthub-mimo-cookies-{}-{}.sqlite",
        std::process::id(),
        chrono::Local::now().timestamp_millis()
    ));
    for suf in ["", "-journal", "-wal", "-shm"] {
        let src = PathBuf::from(format!("{}{suf}", db.display()));
        if src.is_file() {
            let _ = std::fs::copy(&src, PathBuf::from(format!("{}{suf}", tmp.display())));
        }
    }
    let con = rusqlite::Connection::open(&tmp)
        .map_err(|e| format!("读 MiMo cookie 库失败：{e}"))?;
    let mut stmt = con.prepare(
        "select host_key, name, value, encrypted_value from cookies \
         where name in ('userId','passToken','cUserId')",
    ).map_err(|e| format!("读 MiMo cookie 库失败：{e}"))?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?.unwrap_or_default(),
            r.get::<_, Option<Vec<u8>>>(3)?.unwrap_or_default(),
        ))
    }).map_err(|e| format!("读 MiMo cookie 库失败：{e}"))?;
    let key = crate::doubao_quota::master_key(&local_state(root)).ok();
    let mut vals = std::collections::HashMap::new();
    let mut hosts = std::collections::BTreeSet::new();
    for row in rows.flatten() {
        let (host, name, plain, blob) = row;
        hosts.insert(host);
        let v = if !plain.is_empty() {
            plain
        } else if let Some(k) = key.as_ref() {
            decrypt(k, &blob).unwrap_or_default()
        } else {
            String::new()
        };
        if !v.is_empty() {
            vals.insert(name, v);
        }
    }
    let _ = std::fs::remove_file(&tmp);
    Ok((hosts.into_iter().collect(), json!(vals)))
}

pub(crate) fn fetch_at(root: &Path) -> Result<crate::local_quota::Quota, String> {
    let (hosts, vals) = read_cookies(root)?;
    let uid = vals["userId"].as_str().unwrap_or("");
    if uid.is_empty() {
        return Err("MiMo 的 cookie 里没有 userId——这台机器上没登录过小米账号".into());
    }
    let raw = json!({
        "data": {
            "userId": uid, "userType": "小米账号",
            "expiresAt": 0, "isQuotaExceeded": false, "totalUsagePercentage": 0,
            "vendorGroups": [], "raw": {"hosts": hosts},
        },
        "who": {"name": format!("小米账号 {uid}"), "userId": uid},
        "source": "local-cache",
        "auth_from": cookie_db(root).to_string_lossy(),
        "auth_kind": "Cookies(os_crypt v10)",
        "live_error": "MiMo 的用量接口只认小米交互式登录后的业务会话，那份 cookie 不落盘（实测带已存的 passToken 仍 401），额度读不到",
    });
    let mut entry = crate::local_quota::qoder_entry_from_raw("xiaomi-mimo", &raw)?;
    entry["liveError"] = raw["live_error"].clone();
    let stdout = serde_json::to_vec(&json!([entry])).map_err(|e| e.to_string())?;
    crate::local_quota::parse_quota_output("xiaomi-mimo", Some(root.to_string_lossy().as_ref()), true, &stdout, &[])
}

pub fn fetch(profile: Option<&str>) -> Result<crate::local_quota::Quota, String> {
    fetch_at(&root(profile))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_plaintext_identity_and_keeps_balance_null() {
        let dir = tempfile::tempdir().unwrap();
        let net = dir.path().join("Network");
        std::fs::create_dir_all(&net).unwrap();
        let db = net.join("Cookies");
        let con = rusqlite::Connection::open(&db).unwrap();
        con.execute_batch(
            "create table cookies (host_key text, name text, value text, encrypted_value blob);\
             insert into cookies values ('xiaomi.com','userId','u-mimo',x'');\
             insert into cookies values ('xiaomi.com','passToken','synthetic',x'');",
        ).unwrap();
        drop(con);
        let q = fetch_at(dir.path()).expect("read synthetic mimo cookies");
        assert_eq!(q.user_id, "u-mimo");
        assert_eq!(q.account, "小米账号 u-mimo", "account={:?} user_id={:?}", q.account, q.user_id);
        assert_eq!(q.left, None);
        assert_eq!(q.total, None);
        assert!(q.groups.is_empty());
        assert_eq!(q.source, "local-cache");
        assert!(!q.live_error.is_empty());
    }
}
