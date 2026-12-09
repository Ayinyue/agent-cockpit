// T20 S6a：CodeArts（华为云码道）签到/身份只读走 Rust。
//
// 凭据在 {APPDATA}\CodeArts\secretStorage\*.enc：文件是 base64("v10"+nonce+密文)，
// 主密钥同 Chromium Local State + DPAPI；解出的是 IAM 临时凭据（会过期）。
// 请求按客户端 BenefitService 的 SDK-HMAC-SHA256 口径签名；claim 仍保留 Python 回退。

use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const API: &str = "https://snap-access.cn-north-4.myhuaweicloud.com";
const DAILY_TYPE: &str = "USER_LOGIN";
static NONCE: AtomicU64 = AtomicU64::new(1);

/// 客户端可能把 profile 放在几个位置：老的 `%APPDATA%\CodeArts`、装到 Local 的
/// `%LOCALAPPDATA%\CodeArts`、以及华为系安装器爱用的 `%APPDATA%\Huawei\CodeArts`。
/// 以前只认第一个，装法一变就整块读不到。
fn roots_for(appdata: Option<&Path>, localappdata: Option<&Path>, profile: Option<&str>) -> Vec<PathBuf> {
    if let Some(p) = profile.filter(|p| !p.trim().is_empty()) {
        let p = PathBuf::from(p);
        let nested = p.join("CodeArts");
        return if p.join("secretStorage").is_dir() {
            vec![p]
        } else if nested.join("secretStorage").is_dir() {
            vec![nested, p]
        } else {
            vec![p]
        };
    }
    let mut out = Vec::new();
    let mut push = |p: PathBuf| {
        if !out.contains(&p) { out.push(p); }
    };
    if let Some(a) = appdata {
        push(a.join("CodeArts"));
        push(a.join("Huawei").join("CodeArts"));
    }
    if let Some(l) = localappdata {
        push(l.join("CodeArts"));
        push(l.join("Huawei").join("CodeArts"));
    }
    out
}

fn roots(profile: Option<&str>) -> Vec<PathBuf> {
    roots_for(
        std::env::var("APPDATA").ok().map(PathBuf::from).as_deref(),
        std::env::var("LOCALAPPDATA").ok().map(PathBuf::from).as_deref(),
        profile,
    )
}

fn root_for(profile: Option<&str>) -> Result<PathBuf, String> {
    let all = roots(profile);
    for r in &all {
        if r.join("secretStorage").is_dir() {
            return Ok(r.clone());
        }
    }
    let looked: Vec<String> = all.iter().map(|p| p.display().to_string()).collect();
    Err(format!(
        "没找到 CodeArts 的登录凭据（这些地方都没有 secretStorage：{}）——先在这台机器登录一次 CodeArts",
        looked.join("、")
    ))
}

/// secretStorage 里通常不止一份 .enc（IAM 凭据、设置、别的密钥各一份），
/// 而会话只写在其中一份。以前只取「最新那个文件」，别的密钥一更新就选错、报
/// 「会话里没有 session」。现在全部列出来按 mtime 新到旧试，谁能解出会话就用谁。
fn session_files(root: &Path) -> Result<Vec<PathBuf>, String> {
    let dir = root.join("secretStorage");
    let mut items: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for e in std::fs::read_dir(&dir).map_err(|e| format!("读不到 {}：{e}", dir.display()))? {
        let Ok(e) = e else { continue };
        let p = e.path();
        if p.extension().and_then(|s| s.to_str()) != Some("enc") {
            continue;
        }
        let t = e.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
        items.push((t, p));
    }
    if items.is_empty() {
        return Err(format!("{} 里没有 .enc 凭据文件", dir.display()));
    }
    // mtime 新的先试；同一秒内的按文件名排，保证顺序稳定（单测靠这个）
    items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    Ok(items.into_iter().map(|(_, p)| p).collect())
}

/// 从若干份已解析的会话里挑一份能用的：优先未过期，全都过期就报最晚那份的到期时间。
/// 拆成纯函数是为了能拿合成数据测「过期的不挡路、全过期时报得清」。
fn choose_session(items: Vec<(PathBuf, Value)>, now_ms: i64) -> Result<(Value, PathBuf), String> {
    let mut expired: Option<(i64, PathBuf, Value)> = None;
    for (path, sess) in items {
        let exp = expiry_ms(&sess["expiresAt"]);
        if exp > now_ms {
            return Ok((sess, path));
        }
        if expired.as_ref().map_or(true, |(e, _, _)| exp > *e) {
            expired = Some((exp, path, sess));
        }
    }
    match expired {
        Some((exp, _, _)) => Err(format!(
            "CodeArts 的临时凭据过期了（{} 到期）——登录本身还在：打开 CodeArts 客户端一次，\
             它会自己换新的（实测启动几秒就写回同一个文件），一般不用重新登录；打开后回来刷新即可",
            exp_text(exp)
        )),
        None => Err("CodeArts 的 secretStorage 里没有能解开的会话".into()),
    }
}

/// CodeArts 的 expiresAt 在 Python 旧实现里走 `float()`，兼容整数/浮点和数字字符串。
/// Rust 不能只做 `as_i64()`：字符串或浮点会被读成 0，进而误报“临时凭据已过期”。
fn expiry_ms(v: &Value) -> i64 {
    let n = match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|x| x as i64)),
        Value::String(s) => {
            let s = s.trim();
            s.parse::<i64>().ok().or_else(|| s.parse::<f64>().ok().map(|x| x as i64))
        }
        _ => None,
    };
    n.unwrap_or(0)
}

fn read_session_file(enc: &Path, key: &[u8; 32]) -> Result<Value, String> {
    let inner = crate::secrets::b64_decode(
        &std::fs::read_to_string(enc).map_err(|e| format!("读不到 {}：{e}", enc.display()))?,
    ).map_err(|e| format!("{} 不是 base64：{e}", enc.display()))?;
    if inner.len() < 15 || &inner[..3] != b"v10" {
        return Err(format!("{} 不是 v10 信封", enc.display()));
    }
    let plain = crate::agentcrypt::aes_gcm_decrypt(key, &inner[3..15], &inner[15..], &[])
        .map_err(|e| format!("{} 解不开：{e}", enc.display()))?;
    let v: Value = serde_json::from_slice(&plain)
        .map_err(|e| format!("{} 不是 JSON：{e}", enc.display()))?;
    let sess = v.get("session").cloned()
        .ok_or_else(|| format!("{} 里没有 session", enc.display()))?;
    Ok(sess)
}

pub(crate) fn session_at(profile: Option<&str>) -> Result<(Value, PathBuf), String> {
    let root = root_for(profile)?;
    let key = crate::doubao_quota::master_key(&root.join("Local State"))?;
    let files = session_files(&root)?;
    let mut parsed: Vec<(PathBuf, Value)> = Vec::new();
    let mut problems: Vec<String> = Vec::new();
    for enc in files {
        match read_session_file(&enc, &key) {
            Ok(sess) => parsed.push((enc, sess)),
            Err(e) => {
                if problems.len() < 3 { problems.push(e); }
            }
        }
    }
    match choose_session(parsed, chrono::Local::now().timestamp_millis()) {
        Ok((sess, _)) => Ok((sess, root)),
        Err(e) => {
            if problems.is_empty() {
                Err(e)
            } else {
                Err(format!("{e}（另有 {} 份读不出：{}）", problems.len(), problems.join("；")))
            }
        }
    }}

fn pct(s: &str) -> String {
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

fn split_url(url: &str) -> (String, String, String) {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let host_end = rest.find('/').unwrap_or(rest.len());
    let host = rest[..host_end].to_string();
    let pq = &rest[host_end..];
    let (path, query) = pq.split_once('?').unwrap_or((pq, ""));
    (host, path.to_string(), query.to_string())
}

/// 与 Python `_codearts_sign` 同口径；date 以 UTC `YYYYMMDDTHHMMSSZ` 传入。
fn sign_at(
    method: &str,
    url: &str,
    headers: &BTreeMap<String, String>,
    body: &str,
    ak: &str,
    sk: &str,
    date: &str,
) -> BTreeMap<String, String> {
    let (host, path, query) = split_url(url);
    let mut hs: BTreeMap<String, String> = headers
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    hs.insert("host".into(), host);
    hs.insert("x-sdk-date".into(), date.to_string());
    let canon_headers: String = hs.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let signed = hs.keys().cloned().collect::<Vec<_>>().join(";");
    let body_hash = format!("{:x}", Sha256::digest(body.as_bytes()));
    let mut uri = path.split('/').map(pct).collect::<Vec<_>>().join("/");
    if !uri.ends_with('/') {
        uri.push('/');
    }
    let mut qs: Vec<String> = query
        .split('&')
        .filter(|s| !s.is_empty())
        .map(|kv| {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            format!("{}={}", pct(k), pct(v))
        })
        .collect();
    qs.sort();
    let creq = [method.to_ascii_uppercase(), uri, qs.join("&"), canon_headers.clone(), signed.clone(), body_hash]
        .join("\n");
    let sts = format!("SDK-HMAC-SHA256\n{date}\n{:x}", Sha256::digest(creq.as_bytes()));
    let mut mac = Hmac::<Sha256>::new_from_slice(sk.as_bytes()).expect("hmac key");
    mac.update(sts.as_bytes());
    let sig = format!("{:x}", mac.finalize().into_bytes());
    hs.insert(
        "authorization".into(),
        format!("SDK-HMAC-SHA256 Access={ak}, SignedHeaders={signed}, Signature={sig}"),
    );
    hs
}

fn nonce_hex() -> String {
    let n = NONCE.fetch_add(1, Ordering::Relaxed);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{:x}", Sha256::digest(format!("{now}:{n}:{}", std::process::id()).as_bytes()))[..32].to_string()
}

fn call(sess: &Value, method: &str, path: &str, query: Option<&str>, body: Option<&Value>) -> Result<Value, String> {
    let url = format!("{API}{path}{}", query.map(|q| format!("?{q}")).unwrap_or_default());
    let body_text = body.map(|b| b.to_string()).unwrap_or_default();
    let mut headers = BTreeMap::new();
    headers.insert("x-security-token".into(), sess["securityToken"].as_str().unwrap_or("").to_string());
    headers.insert("agent-type".into(), "PromptCenter".into());
    headers.insert("content-type".into(), "application/json".into());
    headers.insert("x-language".into(), "zh-cn".into());
    if method == "GET" {
        headers.insert("x-snap-traceid".into(), nonce_hex());
    }
    let date = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let signed = sign_at(method, &url, &headers, &body_text,
                         sess["accessKey"].as_str().unwrap_or(""),
                         sess["secretKey"].as_str().unwrap_or(""), &date);
    let mut r = crate::proxy::http_agent().request(method, &url)
        .timeout(std::time::Duration::from_secs(15));
    for (k, v) in &signed {
        r = r.set(k, v);
    }
    let response = match body {
        Some(_) => r.send_string(&body_text),
        None => r.call(),
    }.map_err(|e| match e {
        ureq::Error::Status(code, response) => {
            // 400/401 时服务端会说明原因（token 过期 / 签名不对 / 资格没了），
            // 只报「HTTP 400」会让人分不清该重新登录还是该找别的原因。
            let body = response.into_string().unwrap_or_default();
            let brief: String = body.chars().take(180).collect();
            format!("HTTP {code}：{brief}")
        }
        other => format!("CodeArts 请求失败：{other}"),
    })?;
    let text = response.into_string().map_err(|e| format!("CodeArts 响应读取失败：{e}"))?;
    let payload: Value = serde_json::from_str(&text).map_err(|_| "接口没回可解析的 JSON".to_string())?;
    if !payload.is_object() || !matches!(payload["code"].as_i64(), Some(0) | Some(200)) {
        let msg = payload["message"].as_str().unwrap_or("接口没回可解析的 JSON");
        return Err(format!("{msg}（code={}）", payload["code"]));
    }
    Ok(payload.get("data").cloned().unwrap_or(Value::Null))
}

fn daily(sess: &Value) -> Result<Option<Value>, String> {
    let d = call(sess, "GET", "/v1/ops/delivery", Some("channel=DESKTOP"), None)?;
    let items = d["items"].as_array().cloned().unwrap_or_default();
    if let Some(it) = items.iter().find(|it| it["type"].as_str() == Some(DAILY_TYPE)) {
        return Ok(Some(it.clone()));
    }
    Ok(items.into_iter().find(|it| it["title"].as_str().unwrap_or("").contains("签到")))
}

fn today_parts(mut row: Value) -> Value {
    let now = chrono::Local::now();
    row["today"] = json!(now.format("%Y-%m-%d").to_string());
    row["hour"] = json!(now.format("%H").to_string().parse::<u32>().unwrap_or(0));
    row["minute"] = json!(now.format("%M").to_string().parse::<u32>().unwrap_or(0));
    row
}

fn status_from(sess: &Value, it: &Value, root: &Path) -> Value {
    let status = it["status"].as_str().unwrap_or("");
    let signed = !status.is_empty() && status != "ELIGIBLE";
    let reward = it["benefitAmount"].as_i64().unwrap_or(0);
    let extra = it.get("extra").cloned().unwrap_or_else(|| json!({}));
    let start = extra["startTime"].as_str().unwrap_or("?").chars().take(10).collect::<String>();
    let end = extra["endTime"].as_str().unwrap_or("?").chars().take(10).collect::<String>();
    let mut row = json!({
        "supported": true, "auto": true, "account": sess["userName"].as_str().unwrap_or(""),
        "activity_on": true, "signed_today": signed,
        "claimable": it["claimable"].as_bool().unwrap_or(false) && !signed,
        "reward": reward, "unit": it["benefitUnit"].as_str().unwrap_or("CREDIT"),
        "streak": null, "expires_on": "",
        "source": format!("{API}/v1/ops/delivery"),
        "auth_from": root.to_string_lossy(),
        "note": format!(
            "每日签到领 {} 积分，积分当日有效；入口在客户端左下角头像→活动福利。活动期 {start} ~ {end}",
            if reward == 0 { 100 } else { reward }
        ),
        "words": {"done": "今日已领", "go": "今天可领", "act": "立刻签到", "wait": "还没登录"},
    });
    row["product"] = json!("codearts");
    row["name"] = json!("CodeArts");
    today_parts(row)
}

pub fn status(profile: Option<&str>) -> Result<Value, String> {
    let (sess, root) = session_at(profile)?;
    let it = daily(&sess)?.ok_or_else(|| "活动列表里没有「每日签到」这一项（活动可能已下线）".to_string())?;
    Ok(status_from(&sess, &it, &root))
}

pub fn claim_at(profile: Option<&str>) -> Result<Value, String> {
    let (sess, root) = session_at(profile)?;
    let it = daily(&sess)?.ok_or_else(|| "活动列表里没有「每日签到」这一项（活动可能已下线）".to_string())?;
    let mut base = status_from(&sess, &it, &root);
    if base["signed_today"].as_bool() == Some(true) {
        base["already"] = json!(true);
        return Ok(base);
    }
    let got = call(&sess, "POST", "/v1/ops/claim", None, Some(&json!({
        "campaignId": it["campaignId"],
        "idempotentKey": nonce_hex(),
        "channel": "DESKTOP",
    })))?;
    let ubid = got.get("userBenefitId").or_else(|| got.get("id"))
        .and_then(|v| v.as_str().map(str::to_string).or_else(|| v.as_i64().map(|x| x.to_string())))
        .unwrap_or_default();
    if ubid.is_empty() {
        base["error"] = json!(format!("领取没回权益 id：{}", got.to_string().chars().take(200).collect::<String>()));
        return Ok(base);
    }
    let mut confirm_error = String::new();
    if let Err(e) = call(&sess, "POST", "/v1/ops/confirm", None, Some(&json!({
        "userBenefitId": ubid, "campaignId": it["campaignId"],
    }))) {
        confirm_error = e;
    }
    let it2 = daily(&sess).ok().flatten().unwrap_or_else(|| it.clone());
    let st2 = it2["status"].as_str().unwrap_or("");
    let done = !st2.is_empty() && st2 != "ELIGIBLE";
    base["claimed"] = json!(true);
    base["verified"] = json!(done);
    base["signed_today"] = json!(done);
    base["reward"] = it2["benefitAmount"].as_i64().map(Value::from).unwrap_or(base["reward"].clone());
    base["note"] = json!(format!(
        "每日签到领 {} 积分，积分当日有效；服务端状态 {st2}。",
        if base["reward"].as_i64().unwrap_or(0) == 0 { 100 } else { base["reward"].as_i64().unwrap_or(100) }
    ));
    if !confirm_error.is_empty() {
        base["confirm_error"] = json!(confirm_error);
        let mut n = base["note"].as_str().unwrap_or("").to_string();
        n.push_str("（confirm 那一步被服务端拒了，不影响这次领取）");
        base["note"] = json!(n);
    }
    Ok(base)
}

fn exp_text(ms: i64) -> String {
    if ms <= 0 { return "未给出".into(); }
    use chrono::TimeZone;
    chrono::Local.timestamp_millis_opt(ms).single()
        .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "未给出".into())
}

pub(crate) fn quota(profile: Option<&str>) -> Result<crate::local_quota::Quota, String> {
    let (sess, root) = session_at(profile)?;
    Ok(crate::local_quota::Quota {
        user_id: sess["userId"].as_str().unwrap_or("").to_string(),
        account: sess["userName"].as_str().unwrap_or("").to_string(),
        user_type: "CodeArts".into(),
        left: None, total: None,
        expires_on: exp_text(expiry_ms(&sess["expiresAt"])),
        exceeded: false, portions: Vec::new(), groups: Vec::new(),
        plan_name: String::new(), unit: "credits".into(), kind: "full".into(),
        used: 0.0, sessions: 0, last_active: String::new(),
        source: "server".into(), live_error: String::new(),
        auth_from: root.to_string_lossy().to_string(),
        granted_total: None, trend: Value::Null,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 只读探针：跳过过期判断，拿本机现有会话直接请求一次，确认「过期」是真是假。
    #[test]
    #[ignore]
    fn probe_real_session_against_api() {
        let root = root_for(None).expect("root");
        let key = crate::doubao_quota::master_key(&root.join("Local State")).expect("key");
        for enc in session_files(&root).expect("files") {
            match read_session_file(&enc, &key) {
                Ok(sess) => {
                    println!("file={} exp={} created={} updated={} user={}",
                        enc.display(), sess["expiresAt"], sess["createdAt"], sess["updatedAt"], sess["userName"]);
                    match daily(&sess) {
                        Ok(v) => println!("daily ok: {}", serde_json::to_string(&v).unwrap_or_default()),
                        Err(e) => println!("daily err: {e}"),
                    }
                }
                Err(e) => println!("read err: {e}"),
            }
        }
    }

    fn headers() -> BTreeMap<String, String> {
        let mut h = BTreeMap::new();
        h.insert("x-security-token".into(), "synthetic-token".into());
        h.insert("agent-type".into(), "PromptCenter".into());
        h.insert("content-type".into(), "application/json".into());
        h.insert("x-language".into(), "zh-cn".into());
        h.insert("x-snap-traceid".into(), "0123456789abcdef0123456789abcdef".into());
        h
    }

    #[test]
    fn roots_cover_roaming_local_and_huawei_layouts() {
        let ad = PathBuf::from("C:/Users/example/AppData/Roaming");
        let la = PathBuf::from("C:/Users/example/AppData/Local");
        let got = roots_for(Some(&ad), Some(&la), None);
        assert_eq!(got.iter().filter(|p| p.ends_with("CodeArts")).count(), 4, "Roaming/Local 两处的 CodeArts 与 Huawei\\CodeArts 都要在");
        assert!(got.contains(&ad.join("CodeArts")));
        assert!(got.contains(&ad.join("Huawei").join("CodeArts")));
        assert!(got.contains(&la.join("CodeArts")));
        assert!(got.contains(&la.join("Huawei").join("CodeArts")));
        // 显式 profile 仍然优先，且不再混进默认根
        let one = roots_for(Some(&ad), Some(&la), Some("D:/profiles/codearts-1"));
        assert_eq!(one, vec![PathBuf::from("D:/profiles/codearts-1")]);
    }

    #[test]
    fn choose_session_skips_expired_entries_and_reports_the_latest_expiry() {
        let now = 1_796_634_787_439_i64;
        let valid = json!({"userName": "ok", "expiresAt": now + 60_000});
        let dead = json!({"userName": "dead", "expiresAt": now - 60_000});
        let picked = choose_session(
            vec![(PathBuf::from("a.enc"), dead.clone()), (PathBuf::from("b.enc"), valid.clone())],
            now,
        ).expect("有一份没过期就该用这份");
        assert_eq!(picked.0["userName"], "ok");
        assert_eq!(picked.1, PathBuf::from("b.enc"));

        let err = choose_session(vec![(PathBuf::from("a.enc"), dead)], now).unwrap_err();
        assert!(err.contains("临时凭据过期") && (err.contains("自动") || err.contains("换新")), "过期要说清：登录还在，打开客户端就会自动续期：{err}");
        assert!(choose_session(vec![], now).unwrap_err().contains("能解开的会话"));
    }

    #[test]
    fn expiry_accepts_python_compatible_number_shapes() {
        assert_eq!(expiry_ms(&json!(1796634787439_i64)), 1_796_634_787_439);
        assert_eq!(expiry_ms(&json!(1796634787439.0)), 1_796_634_787_439);
        assert_eq!(expiry_ms(&json!("1796634787439")), 1_796_634_787_439);
        assert_eq!(expiry_ms(&json!("")), 0);
        assert_eq!(expiry_ms(&json!(null)), 0);
    }

    #[test]
    fn signing_matches_python_golden() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..").join("tests").join("fixtures").join("codearts-sign-parity.json");
        let f: Value = serde_json::from_str(&std::fs::read_to_string(&path).expect("read fixture"))
            .expect("fixture json");
        let got = sign_at(
            f["method"].as_str().unwrap(), f["url"].as_str().unwrap(),
            &headers(), f["body"].as_str().unwrap(),
            f["ak"].as_str().unwrap(), f["sk"].as_str().unwrap(),
            f["date"].as_str().unwrap(),
        );
        assert_eq!(got["authorization"], f["authorization"]);
    }

    #[test]
    fn status_shapes_item_like_python() {
        let f: Value = serde_json::from_str(&std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
                .join("tests").join("fixtures").join("codearts-checkin-parity.json")
        ).expect("read fixture")).expect("fixture json");
        let got = status_from(&f["session"], &f["item"], Path::new("synthetic"));
        for key in ["supported", "auto", "account", "activity_on", "signed_today",
                    "claimable", "reward", "unit", "streak", "expires_on", "source",
                    "note", "words"] {
            assert_eq!(got[key], f["expected"][key], "{key} 必须与 Python 一致");
        }
    }
}
