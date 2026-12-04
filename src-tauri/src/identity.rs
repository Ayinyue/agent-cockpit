// 账号身份识别：从实例数据目录判断"从没启动过 / 启动了但没登录 / 有登录痕迹"
use std::fs;
use std::path::Path;

/// 可能承载登录态的常见落点（Electron / VS Code 系）
const LOGIN_MARKERS: &[&str] = &[
    "Network/Cookies",
    "Cookies",
    "Local Storage/leveldb",
    "User/globalStorage/state.vscdb",
    "User/globalStorage/storage.json",
    "Session Storage",
    "auth.json",
    "credentials.json",
    ".credentials.json",
];

#[derive(Clone, serde::Serialize)]
pub struct Identity {
    pub state: &'static str, // none | init | logged
    pub label: String,
    pub files: usize,
    pub product: String, // 目录里记录的产品标识（防串号用）
}

fn count_files(dir: &Path, cap: usize) -> usize {
    let mut n = 0usize;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(p) = stack.pop() {
        let rd = match fs::read_dir(&p) {
            Ok(r) => r,
            Err(_) => continue,
        };
        for e in rd.filter_map(|x| x.ok()) {
            if n > cap {
                return n;
            }
            match e.file_type() {
                Ok(t) if t.is_dir() => stack.push(e.path()),
                Ok(t) if t.is_file() => n += 1,
                _ => {}
            }
        }
    }
    n
}

/// 状态报文（每 4 秒一轮）里每个账号都要数一遍档案目录的文件。
/// 本机 20 个档案目录实测合计约 3.0 秒磁盘 I/O——单是
/// `AppData\Roaming\com.qodercn.app.stable`（6807 个文件）就 0.42s、
/// `.workbuddy-ai`（5247 个）0.29s。每 4 秒重走一遍等于让界面一直泡在磁盘上：
/// 驾驶舱空载就吃掉三分之一颗核，整机跟着发钝（2026-11-05 她说的"反应还非常慢"）。
///
/// 文件数一分钟内基本不变，缓存 5 分钟（T9，2026-11-19：原 30 秒）。
/// 前提已核实：本缓存只供状态报文的展示路径（state.rs 的 identity 字段）；
/// 真正要即时判断的地方（换号前判"空目录" swap.rs、commands.rs 的目录检查）
/// 走 `inspect()` 本体，不经过缓存——TTL 拉长只影响展示新鲜度，不影响正确性。
fn identity_cache() -> &'static std::sync::Mutex<std::collections::HashMap<String, (std::time::Instant, Identity)>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, (std::time::Instant, Identity)>>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}
const IDENTITY_TTL: std::time::Duration = std::time::Duration::from_secs(300);

fn cached_identity(data_dir: &str) -> Option<Identity> {
    let cache = identity_cache().lock().ok()?;
    cache.get(data_dir).filter(|(at, _)| at.elapsed() < IDENTITY_TTL).map(|(_, v)| v.clone())
}

fn put_identity(data_dir: &str, value: &Identity) {
    if let Ok(mut g) = identity_cache().lock() {
        g.retain(|_, (at, _)| at.elapsed() < IDENTITY_TTL);
        g.insert(data_dir.to_string(), (std::time::Instant::now(), value.clone()));
    }
}

pub fn inspect_cached(data_dir: &str, app_id: &str) -> Identity {
    if let Some(v) = cached_identity(data_dir) { return v; }
    let fresh = inspect_for(app_id, data_dir);
    put_identity(data_dir, &fresh);
    fresh
}

/// 首帧状态构建用：缓存未命中时立刻返回占位，把递归数文件和登录标记探测
/// 丢到后台；否则 Qoder/千问等大档案目录会把首个 get_state 拖到几十秒。
pub fn inspect_cached_fast(data_dir: &str, app_id: &str) -> Identity {
    if let Some(v) = cached_identity(data_dir) { return v; }
    static PENDING: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> = std::sync::OnceLock::new();
    let pending = PENDING.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
    let start = pending.lock().map(|mut g| g.insert(data_dir.to_string())).unwrap_or(false);
    if start {
        let dir = data_dir.to_string();
        let app = app_id.to_string();
        std::thread::spawn(move || {
            let value = inspect_for(&app, &dir);
            put_identity(&dir, &value);
            if let Some(p) = PENDING.get() {
                if let Ok(mut g) = p.lock() { g.remove(&dir); }
            }
        });
    }
    Identity { state: "init", label: "正在读取档案…".into(), files: 0, product: String::new() }
}

/// 登录态**不在档案目录里**的产品要单独说一句。
///
/// WorkBuddy 的凭据是 `%LOCALAPPDATA%\CodeBuddyExtension\Data\Public\auth\
/// workbuddy-desktop(-ai).info`，档案目录里本来就不会有登录痕迹；通用的 inspect 去数
/// 文件，只会得出「已写入 4001 个文件，未见登录痕迹」——一个明明登着的号被说成没登录，
/// 详情页还跟着显示"还没检测到登录：换号切到空目录会让程序显示未登录甚至黑屏"。
/// 2026-11-05 她截图圈的就是这句"读不明白账号实例"。
///
/// 只改话术，不改判定：真正"登的是谁"由 machine / authpack 那条路读，别在这里造第二份真值。
pub fn inspect_for(app_id: &str, data_dir: &str) -> Identity {
    let mut id = inspect(data_dir);
    if app_id == "minimax" && id.state == "init" {
        // MiniMax 的 OAuth 凭据在 .minimax/auth/<env>/<region>/mcode-public/auth.json，
        // 不在档案根目录；通用 markers 看不到这层嵌套，会误报“未检测到登录数据”。
        if nested_named(&Path::new(data_dir).join("auth"), "auth.json", 5) {
            id.state = "logged";
            id.label = format!("有登录数据（MiniMax OAuth 凭据 · 共 {} 文件）", id.files);
        }
    }
    if app_id == "raccoon" && id.state == "init" {
        // 小浣熊的登录态在 .office-raccoon/agent/config/auth.json，
        // 通用 markers 只看档案根目录，会误报“未检测到登录数据”。
        if Path::new(data_dir).join("agent/config/auth.json").is_file()
            || nested_named(&Path::new(data_dir).join("agent"), "auth.json", 4)
        {
            id.state = "logged";
            id.label = format!("有登录数据（小浣熊 auth.json · 共 {} 文件）", id.files);
        }
    }
    if id.state == "init" {
        if let Some(what) = nested_credential(app_id, Path::new(data_dir)) {
            id.state = "logged";
            id.label = format!("有登录数据（{what} · 共 {} 文件）", id.files);
        }
    }
    if matches!(app_id, "workbuddy" | "workbuddy-intl") && id.state == "init" {
        id.state = "elsewhere";
        id.label = format!(
            "档案已建立（{} 个文件）· 登录态不在这个目录里，现在登的是谁看上方「本机登录」",
            id.files
        );
    }
    id
}

/// Product-specific nested login files. Keep this list exact and shallow:
/// the generic markers must not turn into a whole-profile recursive scan.
fn nested_credential(app_id: &str, dir: &Path) -> Option<&'static str> {
    let file = |rel: &str| dir.join(rel).is_file();
    match app_id {
        "qoder" | "qoder-cn" if file("auth.v1.dat") => Some("Qoder auth.v1.dat"),
        "zcode" if file("v2/credentials.json") => Some("ZCode credentials.json"),
        "qwenwork" if file("auth-v2.dat") => Some("千问办公 auth-v2.dat"),
        "astudio" if file("astron-session.json") || file("userdata/astron-session.json") => {
            Some("AStudio astron-session.json")
        }
        "dsh" if file(".credentials.yaml") => Some("DSH .credentials.yaml"),
        "marvis" if file("mobile_address.json") => Some("Marvis mobile_address.json"),
        "xiaomi-mimo" if file("Partitions/xiaomi-account/Network/Cookies") => {
            Some("MiMo Partitions/xiaomi-account/Network/Cookies")
        }
        "doubao" | "doubaowork" if file("User Data/Default/Network/Cookies") => {
            Some("豆包 User Data/Default/Network/Cookies")
        }
        "coze" if nested_entry_named(&dir.join("Partitions"), "leveldb", 3) => {
            Some("Coze Partitions/*/Local Storage/leveldb")
        }
        "ima" if file("User Data/Default/Preferences") => {
            Some("ima User Data/Default/Preferences")
        }
        _ => None,
    }
}

fn nested_entry_named(dir: &Path, needle: &str, depth: usize) -> bool {
    if depth == 0 { return false; }
    let Ok(rd) = fs::read_dir(dir) else { return false };
    for e in rd.flatten() {
        let p = e.path();
        if p.file_name().and_then(|s| s.to_str()) == Some(needle) {
            return true;
        }
        if p.is_dir() && nested_entry_named(&p, needle, depth - 1) {
            return true;
        }
    }
    false
}

fn nested_named(dir: &Path, needle: &str, depth: usize) -> bool {
    if depth == 0 { return false; }
    let Ok(rd) = fs::read_dir(dir) else { return false };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            if nested_named(&p, needle, depth - 1) { return true; }
        } else if p.file_name().and_then(|s| s.to_str()) == Some(needle) {
            return true;
        }
    }
    false
}

pub fn inspect(data_dir: &str) -> Identity {
    let d = Path::new(data_dir);
    if !d.exists() {
        return Identity {
            state: "none",
            label: "目录尚未创建".into(),
            files: 0,
            product: String::new(),
        };
    }
    let files = count_files(d, 4000);
    if files == 0 {
        return Identity {
            state: "none",
            label: "从未启动过 · 点「启动并登录」后在窗口里登录".into(),
            files: 0,
            product: String::new(),
        };
    }

    let mut product = String::new();
    let st = d.join(".qoder-app-status.json");
    if let Ok(s) = fs::read_to_string(&st) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&s) {
            product = v["product"].as_str().unwrap_or("").to_string();
        }
    }

    let hits: Vec<&str> = LOGIN_MARKERS
        .iter()
        .filter(|m| d.join(m).exists())
        .cloned()
        .collect();
    let (state, label) = if hits.is_empty() {
        (
            "init",
            format!("已写入 {} 个文件，未见登录痕迹", files),
        )
    } else {
        (
            "logged",
            format!("有登录数据（{} 项标记 · 共 {} 文件）", hits.len(), files),
        )
    };
    Identity {
        state,
        label,
        files,
        product,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T9：展示缓存 TTL 内第二次调用不得重新 walk 目录。
    /// 取证手法：第一次调用后把目录改名——若第二次仍返回缓存值（files>0），
    /// 说明没有重走磁盘；TTL 被改回极短或缓存被绕过时，第二次会看到目录不存在
    /// 而返回 files=0，本条即红（变异可红）。
    #[test]
    fn raccoon_nested_auth_is_detected_as_logged() {
        let dir = std::env::temp_dir().join(format!(
            "cockpit-raccoon-identity-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                .unwrap().as_nanos()
        ));
        let auth = dir.join("agent/config");
        fs::create_dir_all(&auth).unwrap();
        fs::write(auth.join("auth.json"), b"{}").unwrap();
        let id = inspect_for("raccoon", &dir.to_string_lossy());
        assert_eq!(id.state, "logged");
        assert!(id.label.contains("小浣熊"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn product_specific_nested_credentials_are_detected() {
        let cases: &[(&str, &str)] = &[
            ("qoder", "auth.v1.dat"),
            ("qoder-cn", "auth.v1.dat"),
            ("zcode", "v2/credentials.json"),
            ("qwenwork", "auth-v2.dat"),
            ("astudio", "astron-session.json"),
            ("dsh", ".credentials.yaml"),
            ("marvis", "mobile_address.json"),
            ("xiaomi-mimo", "Partitions/xiaomi-account/Network/Cookies"),
            ("doubao", "User Data/Default/Network/Cookies"),
            ("doubaowork", "User Data/Default/Network/Cookies"),
            ("ima", "User Data/Default/Preferences"),
        ];
        for (app, rel) in cases {
            let dir = std::env::temp_dir().join(format!(
                "cockpit-identity-{app}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                    .unwrap().as_nanos()
            ));
            let p = dir.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, b"{}").unwrap();
            let id = inspect_for(app, &dir.to_string_lossy());
            assert_eq!(id.state, "logged", "{app} nested credential not detected: {rel}");
            let _ = fs::remove_dir_all(&dir);
        }
        // Coze's leveldb directory is the marker, not a file.
        let dir = std::env::temp_dir().join(format!("cockpit-identity-coze-{}", std::process::id()));
        let leveldb = dir.join("Partitions/coze-browser/Local Storage/leveldb");
        fs::create_dir_all(&leveldb).unwrap();
        fs::write(leveldb.join("000001.ldb"), b"x").unwrap();
        let id = inspect_for("coze", &dir.to_string_lossy());
        assert_eq!(id.state, "logged", "Coze nested leveldb not detected");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn minimax_nested_oauth_is_detected_as_logged() {
        let dir = std::env::temp_dir().join(format!(
            "cockpit-minimax-identity-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                .unwrap().as_nanos()
        ));
        let auth = dir.join("auth/prod/cn/mcode-public");
        fs::create_dir_all(&auth).unwrap();
        fs::write(auth.join("auth.json"), b"{}").unwrap();
        let id = inspect_for("minimax", &dir.to_string_lossy());
        assert_eq!(id.state, "logged");
        assert!(id.label.contains("MiniMax OAuth"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn inspect_cached_serves_cache_within_ttl() {
        let base = std::env::temp_dir().join(format!(
            "cockpit-t9-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let dir = base.join("profile");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("auth.json"), b"{}").unwrap();
        let key = dir.to_string_lossy().to_string();
        let first = inspect_cached(&key, "codex");
        assert!(first.files >= 1, "首次应真 walk 出文件");
        // 目录改名：重走磁盘必然得到「目录尚未创建」(files=0)
        let moved = base.join("profile-moved");
        fs::rename(&dir, &moved).unwrap();
        let second = inspect_cached(&key, "codex");
        assert_eq!(second.files, first.files, "TTL 内应命中缓存，不得重新 walk（T9 回退即红）");
        assert_eq!(second.state, first.state);
        // 对照：不经缓存的 inspect 立刻看到目录已不存在——证明缓存确实挡了一次真 walk
        assert_eq!(inspect(&key).files, 0);
        let _ = fs::remove_dir_all(&base);
    }
}
