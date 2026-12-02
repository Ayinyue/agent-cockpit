// T20 S4 第一片：Trae CN 签到只读状态走 Rust。
//
// 登录态是 byteCrypto 的 AES-128-CBC 信封，复用 T16 已迁的 agentcrypt 原语；
// 只做 status，claim 仍由 agenthub 的 ci_trae 负责。

use serde_json::{json, Value};
use sha2::{Digest, Sha512};
use std::path::{Path, PathBuf};

const TRAE_QOE: [u8; 64] = [
    82, 9, 106, 213, 48, 54, 165, 56, 191, 64, 163, 158, 129, 243, 215, 251, 124, 227, 57, 130,
    155, 47, 255, 135, 52, 142, 67, 68, 196, 222, 233, 203, 84, 123, 148, 50, 166, 194, 35, 61,
    238, 76, 149, 11, 66, 250, 195, 78, 8, 46, 161, 102, 40, 217, 36, 178, 118, 91, 162, 73,
    109, 139, 209, 37,
];
const TRAE_ZOE: [u8; 64] = [
    31, 221, 168, 51, 136, 7, 199, 49, 177, 18, 16, 89, 39, 128, 236, 95, 96, 81, 127, 169, 25,
    181, 74, 13, 45, 229, 122, 159, 147, 201, 156, 239, 160, 224, 59, 77, 174, 42, 245, 176,
    200, 235, 187, 60, 131, 83, 153, 97, 23, 43, 4, 126, 186, 119, 214, 38, 225, 105, 20, 99,
    85, 33, 12, 125,
];
const TRAE_MAGIC: [u8; 6] = [116, 99, 5, 16, 0, 0];
const HOST_DEFAULT: &str = "https://api.trae.cn";
const UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 \
(KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

fn trae_a() -> [u8; 64] {
    let mut a = [0u8; 64];
    for i in 0..64 {
        a[i] = TRAE_QOE[i] ^ TRAE_ZOE[i];
    }
    a
}

/// 与 Python `_trae_decrypt_blob` 逐字节一致：magic + 32B key + AES-128-CBC，
/// 去掉 64B SHA-512 校验头与 PKCS7 padding。
pub fn decrypt_blob(blob: &[u8]) -> Result<Vec<u8>, String> {
    if blob.len() < 6 + 32 + 16 || blob[..6] != TRAE_MAGIC {
        return Err("登录态魔数不对，格式可能变了".into());
    }
    let r = &blob[6..38];
    let ct = &blob[38..];
    let o = Sha512::digest(r);
    let a = trae_a();
    let mut seed = Vec::with_capacity(64 + 64);
    seed.extend_from_slice(&o);
    seed.extend_from_slice(&a);
    let c = Sha512::digest(&seed);
    let mut n = Vec::with_capacity(128);
    n.extend_from_slice(&c);
    n.extend_from_slice(&a);
    let key: [u8; 16] = n[..16].try_into().unwrap();
    let pt = crate::agentcrypt::aes_cbc_decrypt_128(&key, &n[16..32], ct)?;
    if pt.len() < 64 {
        return Err("登录态明文太短".into());
    }
    Ok(pt[64..].to_vec())
}

#[derive(Debug, Clone)]
pub struct Login {
    pub token: String,
    pub who: Value,
    pub expires_at: Value,
    pub host: String,
    pub user_id: String,
    pub from: String,
}

pub fn read_login(profile: &Path) -> Result<Login, String> {
    let storage = profile.join("User").join("globalStorage").join("storage.json");
    if !storage.is_file() {
        return Err(format!("{} 里没有 User/globalStorage/storage.json", profile.display()));
    }
    let text = std::fs::read_to_string(&storage)
        .map_err(|e| format!("storage.json 读不了：{e}"))?;
    let obj: Value = serde_json::from_str(&text).map_err(|e| format!("storage.json 不是 JSON：{e}"))?;
    let raw = obj
        .as_object()
        .and_then(|o| {
            o.iter()
                .find(|(k, _)| k.starts_with("iCubeAuthInfo://icube.cloudide"))
                .and_then(|(_, v)| v.as_str())
        })
        .ok_or_else(|| format!("{} 里没有 iCubeAuthInfo://icube.cloudide 登录态", storage.display()))?;
    let blob = crate::secrets::b64_decode(raw).map_err(|e| format!("登录态 base64 解不开：{e}"))?;
    let info: Value = serde_json::from_slice(&decrypt_blob(&blob)?)
        .map_err(|e| format!("登录态不是 JSON：{e}"))?;
    let token = info["token"].as_str().unwrap_or("").trim().to_string();
    if token.is_empty() {
        return Err(format!("{} 的登录态里没有 token", storage.display()));
    }
    let acct = info.get("account").cloned().unwrap_or_else(|| json!({}));
    let mut who = acct.clone();
    let name = acct["username"].as_str().or_else(|| acct["name"].as_str()).unwrap_or("");
    if who["name"].is_null() {
        who["name"] = json!(name);
    }
    if who["email"].is_null() {
        who["email"] = json!(acct["email"].as_str().unwrap_or(""));
    }
    if who["userId"].is_null() {
        who["userId"] = json!(info["userId"].as_str().unwrap_or(""));
    }
    Ok(Login {
        token,
        who,
        expires_at: info.get("expiredAt").cloned().unwrap_or(Value::Null),
        host: info["host"].as_str().unwrap_or(HOST_DEFAULT).trim_end_matches('/').to_string(),
        user_id: info["userId"].as_str().unwrap_or("").to_string(),
        from: storage.to_string_lossy().into_owned(),
    })
}

/// 纯函数：status 响应 → 与 Python `ci_trae` 同形的状态行。
pub fn status_from(login: &Login, response: &Value) -> Value {
    let b = response.get("data").filter(|v| v.is_object()).unwrap_or(response);
    let signed = b["checked_in"].as_bool().unwrap_or(false)
        || b["checkedIn"].as_bool().unwrap_or(false);
    let did = b["did_checked_in"].as_bool().unwrap_or(false)
        || b["didCheckedIn"].as_bool().unwrap_or(false);
    let enable = b["enable"].as_bool();
    let acct = login
        .who
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| login.user_id.chars().take(8).collect());
    json!({
        "supported": true,
        "auto": true,
        "account": acct,
        "user_id": login.user_id,
        "activity_on": enable,
        "signed_today": signed || did,
        "claimable": enable == Some(true) && !(signed || did),
        "streak": b.get("consecutive_days").cloned().or_else(|| b.get("consecutiveDays").cloned()),
        "reward": b["credits"].clone(),
        "extra": b.get("extra_credits").cloned().or_else(|| b.get("extraCredits").cloned()),
        "unit": "积分",
        "source": format!("{}/trae/api/v2/ug/checkin_credits/status", login.host),
    })
}

fn resolve_profile(profile: Option<&str>) -> Result<PathBuf, String> {
    if let Some(p) = profile.filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(p));
    }
    let appdata = std::env::var("APPDATA").map(PathBuf::from).unwrap_or_default();
    for name in ["Trae CN", "TRAE SOLO CN"] {
        let p = appdata.join(name);
        if p.is_dir() {
            return Ok(p);
        }
    }
    Err("没找到 Trae CN 的登录态（%APPDATA%\\Trae CN 或 TRAE SOLO CN）".into())
}

fn fetch_status(profile: &Path) -> Result<(Login, Value), String> {
    let login = read_login(profile)?;
    let url = format!("{}/trae/api/v2/ug/checkin_credits/status", login.host);
    let req = crate::proxy::http_agent()
        .post(&url)
        .set("Accept", "application/json")
        .set("Content-Type", "application/json")
        .set("Authorization", &format!("Cloud-IDE-JWT {}", login.token))
        .set("x-device-id", &login.user_id)
        .set("x-app-type", "trae")
        .set("Origin", "https://www.trae.cn")
        .set("Referer", "https://www.trae.cn/")
        .set("User-Agent", UA);
    let response = req.send_string("{}").map_err(|e| format!("Trae 签到状态请求失败：{e}"))?;
    let text = response
        .into_string()
        .map_err(|e| format!("Trae 签到状态读取失败：{e}"))?;
    let d: Value = serde_json::from_str(&text).map_err(|e| format!("Trae 签到状态不是 JSON：{e}"))?;
    let code = d.get("code").and_then(Value::as_i64);
    if !matches!(code, Some(0) | Some(200) | None) {
        return Err(format!(
            "Trae 返回 code={} {}",
            d.get("code").map(Value::to_string).unwrap_or_else(|| "?".into()),
            d.get("message").and_then(Value::as_str).unwrap_or("")
        ));
    }
    Ok((login, d))
}

/// Trae CN 领取；响应保持 Python `ci_trae(claim=True)` 的形状。
pub fn claim_at(profile: Option<&str>) -> Result<Value, String> {
    let profile = resolve_profile(profile)?;
    let login = read_login(&profile)?;
    let url = format!("{}/trae/api/v2/ug/checkin_credits/claim", login.host);
    let response = crate::proxy::http_agent()
        .post(&url)
        .set("Accept", "application/json")
        .set("Content-Type", "application/json")
        .set("Authorization", &format!("Cloud-IDE-JWT {}", login.token))
        .set("x-device-id", &login.user_id)
        .set("x-app-type", "trae")
        .set("Origin", "https://www.trae.cn")
        .set("Referer", "https://www.trae.cn/")
        .set("User-Agent", UA)
        .send_string("{}")
        .map_err(|e| format!("Trae 领取请求失败：{e}"))?;
    let text = response.into_string().map_err(|e| format!("Trae 领取读取失败：{e}"))?;
    let d: Value = serde_json::from_str(&text).map_err(|e| format!("Trae 领取不是 JSON：{e}"))?;
    let code = d.get("code").and_then(Value::as_i64);
    if !matches!(code, Some(0) | Some(200) | None) {
        return Err(format!("Trae 返回 code={} {}",
            d.get("code").map(Value::to_string).unwrap_or_else(|| "?".into()),
            d.get("message").and_then(Value::as_str).unwrap_or("")));
    }
    Ok(json!({
        "claimed": true,
        "message": d.get("message").and_then(Value::as_str).unwrap_or("已提交领取"),
        "credit": d.get("credits").cloned().unwrap_or(Value::Null),
        "extra": d.get("extra_credits").cloned().unwrap_or(Value::Null),
    }))
}

/// 只读 Trae CN 签到状态；失败由调用方回退 Python。
pub fn status(profile: Option<&str>) -> Result<Value, String> {
    let profile = resolve_profile(profile)?;
    let (login, response) = fetch_status(&profile)?;
    let mut row = status_from(&login, &response);
    row["product"] = json!("trae-cn");
    row["name"] = json!("Trae CN");
    let now = chrono::Local::now();
    row["today"] = json!(now.format("%Y-%m-%d").to_string());
    row["hour"] = json!(now.format("%H").to_string().parse::<u32>().unwrap_or(0));
    row["minute"] = json!(now.format("%M").to_string().parse::<u32>().unwrap_or(0));
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trae_blob_and_status_match_python_fixture() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("tests")
            .join("fixtures")
            .join("trae-checkin-parity.json");
        let f: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read fixture"))
                .expect("fixture json");
        let blob = crate::secrets::b64_decode(f["blob_b64"].as_str().unwrap()).unwrap();
        let plain = decrypt_blob(&blob).expect("decrypt trae blob");
        let info: Value = serde_json::from_slice(&plain).expect("login json");
        assert_eq!(info["token"], f["expected_login"]["token"]);
        assert_eq!(info["userId"], f["expected_login"]["user_id"]);

        let dir = tempfile::tempdir().unwrap();
        let gs = dir.path().join("User").join("globalStorage");
        std::fs::create_dir_all(&gs).unwrap();
        let storage = json!({
            "iCubeAuthInfo://icube.cloudide:synthetic": f["blob_b64"].as_str().unwrap()
        });
        std::fs::write(gs.join("storage.json"), storage.to_string()).unwrap();
        let login = read_login(dir.path()).expect("read trae login");
        let got = status_from(&login, &f["response"]);
        assert_eq!(got, f["expected_status"], "Rust Trae 签到状态必须与 Python 逐字段一致");
    }

    /// 真机只读探针：不 claim，不打印 token。
    #[test]
    #[ignore]
    #[cfg(windows)]
    fn trae_checkin_real_readonly() {
        match status(None) {
            Ok(row) => println!(
                "TRAE_RUST {}",
                serde_json::to_string(&json!({
                    "signed_today": row["signed_today"],
                    "claimable": row["claimable"],
                    "streak": row["streak"],
                    "reward": row["reward"],
                    "activity_on": row["activity_on"],
                    "source": row["source"],
                }))
                .unwrap()
            ),
            Err(e) => println!("TRAE_RUST_ERR {e}"),
        }
    }
}
