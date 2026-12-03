//! Local AgentFind session index service.
//!
//! Production serves the page and data routes from the Rust sidecar. The
//! legacy Python script remains only as a test fixture; it is not embedded or
//! launched by the product.
use serde_json::{json, Value};
use std::{
    fs,
    fs::OpenOptions,
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant, SystemTime},
};

static START: Mutex<()> = Mutex::new(());
#[cfg(test)]
const SCRIPT: &str = include_str!("../../tests/fixtures/agentfind.py");
/// T19 部分迁：728 行内嵌前端从 agentfind.py 挪到独立静态资源（纯搬运，字节不变）。
/// 与脚本一起释放到 agentfind-runtime/，python 侧 _load_page() 从同目录读取。
pub(crate) const PAGE_HTML: &str = include_str!("../scripts/agentfind-page.html");
const CREATE_NO_WINDOW: u32 = 0x08000000;

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// FNV-1a over the Rust-served page. This is an identity, not a Python script
/// fingerprint; the legacy Python service is no longer a production peer.
pub(crate) fn script_fingerprint() -> &'static str {
    static FINGERPRINT: OnceLock<String> = OnceLock::new();
    FINGERPRINT.get_or_init(|| format!("{:016x}", fnv1a(PAGE_HTML.as_bytes())))
}

fn absolute(path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        return path;
    }
    std::env::current_dir()
        .map(|dir| dir.join(&path))
        .unwrap_or(path)
}

fn configure_astudio_home() {
    if std::env::var_os("AGENTFIND_ASTUDIO_HOME").is_some() { return; }
    let root = std::env::var_os("ASTUDIO_HOME").map(PathBuf::from).or_else(|| {
        let app = crate::registry::apps().into_iter().find(|a| a.id == "astudio")?;
        let data = crate::registry::astudio_data_dir(&crate::registry::resolve_exe(&app)?)?;
        data.parent().map(Path::to_path_buf)
    });
    if let Some(root) = root {
        std::env::set_var("AGENTFIND_ASTUDIO_HOME", root.join("acode-home-overlay/sessions"));
    }
}

fn data_home() -> PathBuf {
    let path = match std::env::var_os("AGENTFIND_HOME").filter(|v| !v.is_empty()) {
        Some(value) => {
            let path = PathBuf::from(value);
            if path.is_absolute() {
                path
            } else {
                crate::registry::home().join(path)
            }
        }
        None => crate::registry::home().join(".agentfind"),
    };
    absolute(path)
}

/// Write the embedded script when missing or out of date. The file path stays
/// stable because AgentFind identifies its own processes by script name.
#[cfg(test)]
fn script_file() -> Result<PathBuf, String> {
    script_file_at(&crate::registry::base_dir().join("agentfind-runtime"))
}

#[cfg(test)]
fn script_file_at(dir: &Path) -> Result<PathBuf, String> {
    if crate::registry::is_reparse_point(dir) {
        return Err("内置会话索引目录包含链接，已停止启动。".into());
    }
    fs::create_dir_all(dir).map_err(|_| "无法创建会话索引目录，请检查磁盘空间和权限。".to_string())?;
    let path = dir.join("agentfind.py");
    if crate::registry::is_reparse_point(&path) {
        return Err("内置会话索引文件包含链接，已停止启动。".into());
    }
    let expected = SCRIPT.as_bytes();
    let script_ok = fs::read(&path).ok().as_deref() == Some(expected);
    let page_path = dir.join("agentfind-page.html");
    let page_ok = !crate::registry::is_reparse_point(&page_path)
        && fs::read(&page_path).ok().as_deref() == Some(PAGE_HTML.as_bytes());
    if script_ok && page_ok {
        return Ok(path);
    }
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    if !script_ok {
        let staging = dir.join(format!(".agentfind-{}-{nonce}.py", std::process::id()));
        fs::write(&staging, expected).map_err(|_| "无法释放内置会话索引组件，请检查磁盘空间。".to_string())?;
        if fs::rename(&staging, &path).is_err() {
            let _ = fs::remove_file(&staging);
            // Another instance may have replaced it first; accept only identical bytes.
            if fs::read(&path).ok().as_deref() != Some(expected) {
                return Err("内置会话索引组件写入失败，请检查磁盘空间和权限。".into());
            }
        }
    }
    // T19 部分迁：前端静态资源与脚本同目录释放，字节相同复用，损坏修复。
    if crate::registry::is_reparse_point(&page_path) {
        return Err("内置会话索引前端资源包含链接，已停止启动。".into());
    }
    let page_expected = PAGE_HTML.as_bytes();
    if fs::read(&page_path).ok().as_deref() != Some(page_expected) {
        let page_staging = dir.join(format!(".agentfind-page-{}-{nonce}.html", std::process::id()));
        fs::write(&page_staging, page_expected)
            .map_err(|_| "无法释放内置会话索引前端资源，请检查磁盘空间。".to_string())?;
        if fs::rename(&page_staging, &page_path).is_err() {
            let _ = fs::remove_file(&page_staging);
            if fs::read(&page_path).ok().as_deref() != Some(page_expected) {
                return Err("内置会话索引前端资源写入失败，请检查磁盘空间和权限。".into());
            }
        }
    }
    Ok(path)
}

#[tauri::command]
pub async fn agentfind_port() -> Result<u16, String> {
    tauri::async_runtime::spawn_blocking(|| {
        let _lock = START.lock().map_err(|_| "会话索引启动状态不可用")?;
        let dir = data_home();
        configure_astudio_home();
        let rust_port = crate::agentfind_http::ensure_server(&dir.join("index.sqlite")).ok();
        if let Some(port) = rust_port {
            crate::agentfind_http::start_scan_loop(dir.join("index.sqlite"));
            return Ok(port);
        }
        Err("无法启动 Rust 会话索引服务，请查看 ~/.agentfind/agentfind.log。".into())
    })
    .await
    .map_err(|_| "会话索引探测任务中断")?
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn embedded_script_is_the_session_service() {
        assert!(SCRIPT.len() > 100_000, "AgentFind source must be compiled in");
        assert!(SCRIPT.contains("\"service\": \"AgentFind\""));
        assert!(SCRIPT.contains("\"sessions_ui\": 1"));
    }

    /// T19 部分迁：前端静态资源编进 exe，与 python _load_page 读取的字节一致。
    #[test]
    fn embedded_page_is_the_session_ui() {
        assert!(PAGE_HTML.len() > 40_000, "AgentFind frontend must be compiled in");
        assert!(PAGE_HTML.starts_with("<!doctype html>"));
        assert!(PAGE_HTML.contains("AgentFind"));
        assert!(PAGE_HTML.contains("waitReady"));
        assert!(PAGE_HTML.contains("正在首次整理"));
        assert!(PAGE_HTML.contains("id=\"loading\""));
        assert!(PAGE_HTML.contains("BOOTING"));
        assert!(PAGE_HTML.contains("</html>"));
        // python 侧从独立文件加载，不再内嵌 PAGE 字符串
        assert!(SCRIPT.contains("agentfind-page.html"));
        assert!(SCRIPT.contains("_load_page"));
        assert!(!SCRIPT.contains("PAGE = r\"\"\""), "PAGE 字符串应已挪出脚本");
    }

    #[test]
    fn fingerprint_uses_standard_fnv1a_so_python_can_reproduce_it() {
        assert_eq!(fnv1a(b""), 0xcbf29ce484222325);
        assert_eq!(fnv1a(b"a"), 0xaf63dc4c8601ec8c);
        assert_eq!(fnv1a(b"foobar"), 0x85944171f73967e8);
        assert_eq!(script_fingerprint().len(), 16);
    }

    #[test]
    fn service_identity_carries_the_script_fingerprint() {
        assert!(SCRIPT.contains("0xcbf29ce484222325"));
        assert!(SCRIPT.contains("0x100000001b3"));
        assert!(SCRIPT.contains("\"script\": SCRIPT_FINGERPRINT"));
    }

    #[test]
    fn embedded_script_is_written_once_and_repaired() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let temp = TempDir(std::env::temp_dir().join(format!(
            "cockpit-agentfind-{}-{stamp}",
            std::process::id()
        )));
        let first = script_file_at(&temp.0).expect("unpack embedded AgentFind");
        assert_eq!(fs::read(&first).unwrap(), SCRIPT.as_bytes());
        assert_eq!(script_file_at(&temp.0).unwrap(), first);
        fs::write(&first, b"stale").unwrap();
        let repaired = script_file_at(&temp.0).expect("repair embedded AgentFind");
        assert_eq!(fs::read(&repaired).unwrap(), SCRIPT.as_bytes());
        // T19 部分迁：前端资源同目录释放，字节一致，损坏修复
        let page = temp.0.join("agentfind-page.html");
        assert_eq!(fs::read(&page).unwrap(), PAGE_HTML.as_bytes());
        fs::write(&page, b"stale-page").unwrap();
        script_file_at(&temp.0).expect("repair embedded AgentFind page");
        assert_eq!(fs::read(&page).unwrap(), PAGE_HTML.as_bytes());
    }

    #[test]
    fn relative_data_paths_become_absolute() {
        let path = absolute(PathBuf::from(".agentfind"));
        assert!(path.is_absolute());
        assert!(path.ends_with(".agentfind"));
    }

}
