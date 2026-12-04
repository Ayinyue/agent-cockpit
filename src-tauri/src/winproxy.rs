//! Windows 系统代理读取的进程内缓存。
//!
//! 代理值变化不频繁；额度轮询如果每次都启动 powershell.exe，会产生大量
//! 冷启动和短命进程。这里统一缓存最近一次结果，并给 PowerShell 探测加上
//! 超时，避免异常环境把后台线程拖死。

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const CACHE_TTL: Duration = Duration::from_secs(300);
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

fn cache() -> &'static Mutex<Option<(Instant, Option<String>)>> {
    static CACHE: OnceLock<Mutex<Option<(Instant, Option<String>)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

pub fn system_proxy() -> Option<String> {
    if let Ok(g) = cache().lock() {
        if let Some((at, value)) = g.as_ref() {
            if at.elapsed() < CACHE_TTL {
                return value.clone();
            }
        }
    }
    let value = read_system_proxy();
    if let Ok(mut g) = cache().lock() {
        *g = Some((Instant::now(), value.clone()));
    }
    value
}

#[cfg(windows)]
fn read_system_proxy() -> Option<String> {
    use std::os::windows::process::CommandExt;
    let script = r#"$p=Get-ItemProperty -LiteralPath 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Internet Settings';if($p.ProxyEnable -eq 1){[Console]::Write([string]$p.ProxyServer)}"#;
    let mut command = std::process::Command::new("powershell.exe");
    command.args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", script])
        .creation_flags(0x0800_0000);
    let (ok, stdout, _) = crate::proc_timeout::run_with_timeout(command, PROBE_TIMEOUT).ok()?;
    if !ok { return None; }
    parse_proxy(&String::from_utf8_lossy(&stdout))
}

#[cfg(not(windows))]
fn read_system_proxy() -> Option<String> {
    None
}

/// 兼容 `host:port` 和 Chromium 的 `http=...;https=...` 两种写法。
pub fn parse_proxy(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value.chars().any(char::is_whitespace) {
        return None;
    }
    let server = if value.contains('=') {
        value.split(';').find_map(|part| part.strip_prefix("https="))
            .or_else(|| value.split(';').find_map(|part| part.strip_prefix("http=")))
            .map(str::trim)?
    } else {
        value
    };
    if server.is_empty() { return None; }
    Some(if server.contains("://") { server.to_string() } else { format!("http://{server}") })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_and_chromium_proxy_values() {
        assert_eq!(parse_proxy("127.0.0.1:7890"), Some("http://127.0.0.1:7890".into()));
        assert_eq!(parse_proxy("http=127.0.0.1:7890;https=127.0.0.1:7891"),
                   Some("http://127.0.0.1:7891".into()));
        assert_eq!(parse_proxy(""), None);
        assert_eq!(parse_proxy("bad value"), None);
    }
}
