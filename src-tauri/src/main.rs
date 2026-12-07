#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// state.rs 那份 instances 输出是一个大 json!，额度块又新加了几个字段，
// 默认 128 层递归展开不下
#![recursion_limit = "256"]

mod agentcrypt;
mod appcache;
mod httpclient;
mod plans;
#[cfg(windows)]
mod dpapi_native;
mod usage_local;
mod winproxy;
mod ai;
mod brand;
mod antigravity;
mod antigravity_l10n;
mod asproxy;
mod astudio_quota;
mod authpack;
mod catpaw_quota;
mod checkin;
mod chatgpt;
mod codearts;
mod cliauth;
mod codexcatalog;
mod commands;
mod client_connect;
mod clientbridge;
mod claude_gateway;
mod agentfind;
mod agentfind_http;
mod agentfind_index;
mod agentfind_wordcloud;
mod companion;
mod proc_timeout;
mod discover;
mod dev_ui;
mod doubao;
mod doubao_quota;
mod doubao_checkin;
mod dsh_quota;
mod expiry;
mod extensions;
mod gateway;
mod gateway_cleanup;
mod gateway_cost;
mod gateway_monitor;
mod gateway_dispatch;
mod gateway_routes;
mod gateway_vision;
mod icons;
mod identity;
mod identity_quota;
mod ingress;
mod inject;
mod inventory;
mod keys;
mod local_quota;
mod marvis_quota;
mod mimo_quota;
mod minimax_quota;
mod lifecycle;
mod machine;
mod mmproxy;
mod model_caps;
mod opencode;
mod pawbridge;
mod procs;
mod proxy;
mod proxy_ledger;
mod qproxy;
mod qoder_checkin;
mod qwenwork_quota;
mod raccoon_quota;
mod trae_checkin;
mod trae_quota;
mod workbuddy_checkin;
mod workbuddy_quota;
mod qwbridge;
mod quota;
mod quota_ledger;
mod registry;
mod remote;
mod remote_tunnel;
mod secrets;
mod settings;
mod shelllink;
mod shell_identity;
mod space;
mod state;
mod storage;
mod swap;
mod traeproxy;
mod chatgpt_history_repair;
mod chatgpt_history_sync;
mod chatgpt_history_copy;
mod chatgpt_history_shared;
mod trae_clean;
mod zcode_auth;
mod zcode_quota;
mod usage;
mod usage_dashboard;
mod usage_machine_monitor;
mod wbproxy;
mod webquota;
mod zcode;
mod zcproxy;

use std::time::Duration;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use serde_json::Value;

use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::TrayIconBuilder;
use tauri::Manager;
use tauri_plugin_autostart::ManagerExt;
use tauri_plugin_notification::NotificationExt;

const TRAY_ID: &str = "cockpit-tray";

/// 命令行归位：`AgentCockpit.exe --rehome <产品id> <账号名> [--force]`。
/// release 产物是没有控制台的 GUI 程序，所以报告除了往 stdout 写一份，
/// 还追加到数据根的 rehome.log，跑完用退出码 0/1 表成败。
fn cli_rehome() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let at = args.iter().position(|a| a == "--rehome")?;
    let rest = &args[at + 1..];
    if rest.len() < 2 {
        report("用法：--rehome <产品id> <账号名> [--force]".into());
        return Some(2);
    }
    storage::ensure_first_run();
    secrets::load();
    let force = rest.iter().any(|a| a == "--force");
    let (ok, msg) = swap::rehome(&rest[0], &rest[1], force);
    report(format!("{}: {}", if ok { "OK" } else { "FAIL" }, msg));
    Some(if ok { 0 } else { 1 })
}

/// 隐藏子命令：给内置 agenthub.py 做 AES 解密，省掉 4MB cryptography。
/// `--agentcrypt` 处理一行就退出；`--agentcrypt-server` 常驻，按行收发。
/// 必须放在 Tauri 初始化之前：不建窗口、不注册单实例、也不写 lifecycle 日志。
fn cli_agentcrypt() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let server = args.iter().any(|a| a == "--agentcrypt-server");
    if !server && !args.iter().any(|a| a == "--agentcrypt") {
        return None;
    }
    use std::io::{BufRead, Write};
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let reply = agentcrypt::reply_json(&line);
        if writeln!(stdout, "{reply}").is_err() {
            break;
        }
        let _ = stdout.flush();
        if !server {
            break;
        }
    }
    Some(0)
}

fn report(line: String) {
    println!("{line}");
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(registry::base_dir().join("rehome.log"))
    {
        let _ = writeln!(f, "{line}");
    }
}

static STARTUP_T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

pub(crate) fn startup_mark(label: &str) {
    if let Some(t0) = STARTUP_T0.get() {
        lifecycle::note(&format!("startup {} +{}ms", label, t0.elapsed().as_millis()));
    }
}

fn main() {
    STARTUP_T0.get_or_init(std::time::Instant::now);
    let startup_epoch = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis();
    lifecycle::note(&format!("startup epoch-ms {startup_epoch}"));
    startup_mark("main-start");
    // 解密子命令先于一切初始化：它由内置 agenthub.py 拉起，不能碰窗口/托盘/单实例。
    if let Some(code) = cli_agentcrypt() {
        std::process::exit(code);
    }
    // 内置 agenthub 靠这个变量找到本 exe 的 --agentcrypt-server；只传给子进程，不落盘。
    if let Ok(exe) = std::env::current_exe() {
        std::env::set_var("AGENTCOCKPIT_HELPER", exe);
    }
    // 两件事必须排在最前面：panic 钩子（release 是 GUI 程序，没有控制台，
    // 不接钩子的话 panic 只印到没人看得见的 stderr）和这次启动的记录。
    // 放在 --rehome 分支之前，命令行那条路同样要留痕。
    lifecycle::install_panic_hook();
    lifecycle::start();
    if let Err(error) = shell_identity::process() { lifecycle::note(&error); }
    if let Some(code) = cli_rehome() {
        lifecycle::why(&format!("命令行 --rehome 跑完，退出码 {}", code));
        lifecycle::exit();
        std::process::exit(code);
    }
    // Explicit repair action; do not recreate a deliberately deleted desktop link on every launch.
    if std::env::args().any(|a| a == "--create-desktop-shortcut") {
        storage::ensure_first_run();
        let state = shelllink::status();
        let occupied = state["desktop"]["exists"].as_bool() == Some(true)
            && state["desktop"]["ours"].as_bool() != Some(true);
        let result = if occupied {
            serde_json::json!({"ok":false,"msg":"桌面同名快捷方式指向其他程序，未覆盖"})
        } else if state["ok"].as_bool() == Some(true) { shelllink::create("desktop") } else { state };
        let success = result["ok"].as_bool() == Some(true);
        lifecycle::why(if success { "已创建桌面快捷方式" } else { "创建桌面快捷方式失败" });
        lifecycle::exit();
        std::process::exit(if success {0} else {1});
    }
    // 调试构建的窗口地址是编译期注入的 devUrl（Tauri CLI 的内置静态服务，默认 1430）。
    // 从快捷方式直接开 debug exe 时那个服务并不存在，窗口会整屏 ERR_CONNECTION_REFUSED；
    // 端口没人听就自己起一个，详见 dev_ui。release 构建没有 devUrl，这一步直接跳过。
    let context = tauri::generate_context!();
    #[cfg(dev)]
    dev_ui::ensure(context.config());
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec!["--minimized"]),
        ))
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            // 已在运行：把窗口唤到前台；开机自启的静默实例不打扰
            if argv.iter().any(|a| a == "--minimized") {
                return;
            }
            show_main(app);
        }))
        .manage(commands::AppState {
            proxy: proxy::Proxy::shared(),
        })
        .setup(|app| {
            startup_mark("setup-begin");
            // 官网额度要开一个自己的登录窗口，得先拿到 AppHandle
            webquota::set_app(app.handle().clone());
            // Web 远程控制同理：/api/action 要从 HTTP 线程回到这份 AppState 上分发。
            // 注意这里**不启动监听**——同 8788 反代，开着端口这件事必须由用户显式点开
            remote::set_app(app.handle().clone());
            // 还没安家的话先按盘况挑位置（系统盘满了不该再往上堆十几 GB），再建目录
            storage::ensure_first_run();
            registry::ensure_dirs();
            // 首帧优先：窗口配置是 visible:false，先把窗口亮出来，后面的
            // secrets/swap/托盘初始化不再挡 WebView 骨架。
            let minimized = std::env::args().any(|a| a == "--minimized");
            if !minimized {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.set_icon(tauri::include_image!("icons/128x128.png"));
                    let _ = w.show();
                    let _ = w.unminimize();
                    startup_mark("window-show");
                }
            }
            // self_check 要扫换号 junction，放到窗口显示后后台执行；
            // 不再挡 setup-end / 首次 get_state。
            std::thread::spawn(|| {
                startup_mark("swap-start");
                swap::self_check();
                startup_mark("swap-end");
            });
            // 保管箱先解锁到内存（没设主密码就是 DPAPI 直接解），再把散落的明文收进去
            startup_mark("secrets-start");
            secrets::load();
            startup_mark("secrets-end");
            commands::sweep_plaintext();
            // 官网取数入口删掉的产品（WorkBuddy），档案里残留的「去官网登录」提示
            // 会指着一颗不存在的按钮，启动时清掉
            webquota::sweep_stale_web_errors();
            if let Err(error) = zcode::migrate_registered() { lifecycle::note(&format!("ZCode 账号登记：{error}")); }
            // 开机先把「换号记录 vs 磁盘上的 junction」对一遍：两者脱节的后果不是显示错，
            // 是目标程序直接起不来（默认入口指着已删除的账号目录）。放在建托盘之前，
            // 让第一次 get_state 就能带上体检结果。
            if let Some(w) = app.get_webview_window("main") {
                if let Err(error) = shell_identity::window(&w) { lifecycle::note(&error); }
            }
            startup_mark("tray-start");
            build_tray(app.handle())?;
            startup_mark("tray-end");
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.set_focus();
            }
            startup_mark("focus-end");
            startup_mark("brand-start");
            brand::restore(app.handle());
            startup_mark("brand-end");
            let handle = app.handle().clone();
            std::thread::spawn(move || quota_watch_loop(handle));
            // 积分到账监测单独一条线程：30 积分那种服务端按天结算的，几十分钟一轮的
            // 自动取数根本追不上（2026-10-15 她报的正是"昨天 3:50 才到账"）
            let h2 = app.handle().clone();
            std::thread::spawn(move || checkin::arrival_watch_loop(h2));
            // 签到状态也单独一条：不能再挂在额度自动取数后面（见 checkin_loop 注释）
            let h3 = app.handle().clone();
            std::thread::spawn(move || checkin_loop(h3));
            std::thread::spawn(usage_dashboard::watch);
            // 上次退出时客户端还开着，清理没法落盘：这里补做一遍。
            // 只重试台账里记着的那些，不会凭空去动别人的配置。
            let cleanup_handle = app.handle().clone();
            let port = settings::get()["proxy"]["port"]
                .as_u64()
                .unwrap_or(registry::PROXY_PORT as u64) as u16;
            std::thread::spawn(move || {
                // 原先固定 sleep(8) 才动手。但反代**不在启动时自动恢复**（见下方注释），
                // 也就是说这 8 秒绝大多数时候在等一个不会发生的事件，白拖慢开机后的清理。
                // 改成有界轮询：网关一旦真的起来就立刻按「只补待清理」走；
                // 没起来则最多等满原来的 8 秒上限再全量清扫——上限不放宽，只去掉无谓等待。
                use tauri::Manager;
                let deadline = std::time::Instant::now() + Duration::from_secs(8);
                let running = loop {
                    let running = cleanup_handle.state::<commands::AppState>().proxy.is_running();
                    if running || std::time::Instant::now() >= deadline { break running; }
                    std::thread::sleep(Duration::from_millis(200));
                };
                // 网关没开着时，客户端里指向它的模型就是死条目（上一次没清干净的）；
                // 全量清扫会还原/兜底清理它们；开着时只补做待清理。
                let result = if running {
                    gateway_cleanup::retry_pending(port)
                } else {
                    gateway_cleanup::sweep(port, None)
                };
                for note in result["notes"].as_array().into_iter().flatten() {
                    lifecycle::note(note.as_str().unwrap_or(""));
                }
            });
            // 客户端在清理时还开着，只能等它退出再补：这里每 20 秒看一眼待清理台账。
            std::thread::spawn(move || gateway_cleanup::watch_pending(port));
            // 便携 exe 不进开始菜单就搜不到，而搜不到就没人能进设置去点那个按钮——
            // 启动后自己在后台补一条（要起 PowerShell，不放启动路径上）。
            // 补完顺手把全部外壳入口的图标对齐到当前 brand：桌面/开始菜单里后来新建的、
            // 指到另一份 exe 副本的、被系统重新生成的条目，都会在这一步被拉回同一张图。
            std::thread::spawn(|| {
                shelllink::ensure_start_menu();
                match shelllink::sync_brand_icons() {
                    Ok(0) => {}
                    Ok(n) => lifecycle::note(&format!("外壳图标已同步 {n} 条快捷方式")),
                    Err(e) => lifecycle::note(&format!("外壳图标同步失败：{e}")),
                }
            });
            startup_mark("threads-spawned");
            // 反代**不在启动时自动恢复**：8788 起来就是在把各家账号的模型往外放行，
            // 开机静默监听不是她想要的默认（2026-10-21 她明确要求改成用时自己点）。
            // 要恢复这条得先想清楚：她客户端填的地址连不上时会明说「模型连不上」，
            // 比一个悄悄开着的端口好查。
            startup_mark("setup-end");
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            brand::set_brand_icon,
            commands::get_state,
            commands::get_state_lite,
            commands::usage_dashboard,
            commands::usage_request_monitor,
            commands::usage_request_monitor_clear,
            commands::plans_view,
            commands::plans_save,
            commands::plans_remove,
            commands::plans_fetch,
            commands::plans_fetch_due,
            commands::open_client_page,
            commands::action,
            extensions::extensions_list,
            extensions::extensions_action,
            antigravity_l10n::antigravity_l10n,
            client_connect::client_gateway,
            agentfind::agentfind_port,
            companion::desktop_companion,
            commands::get_meta,
            commands::get_key_plain,
            commands::add_app,
            commands::scan_inventory,
            commands::pick_folder,
            commands::pick_exe,
            commands::remove_app,
            commands::get_settings,
            commands::set_settings,
            commands::set_autostart
        ])
        .build(context)
        .expect("Agent 驾驶舱启动失败");
    // RunEvent::Exit 只在正常走完退出流程时触发。所以日志里「有 start、没有配对的 exit」
    // 就说明是被外部结束的——换 exe 的 Stop-Process、任务管理器、系统关机。
    // 这正是 10-20 那次查不出的东西，当时只能靠 bin/ 里回滚件的时间戳反推。
    app.run(|app, event| {
        if let tauri::RunEvent::Exit = event {
            // 退出时反代跟着走，客户端里指向它的模型条目也要走。
            // 这里不能等：事件循环已经要收尾了。跑得完就清掉，
            // 跑不完的部分记进待清理，下次启动或客户端退出时补。
            let state = app.state::<commands::AppState>();
            if state.proxy.is_running() {
                let port = state.proxy.port();
                let _ = state.proxy.stop();
                // 退出只给很短的时间窗：清得完就清，清不完记进待清理。
                let _ = gateway_cleanup::sweep_within(port, None, Duration::from_secs(5));
            }
            zcproxy::stop();
            // 用量监测历史按间隔节流落盘（PERSIST_MIN_INTERVAL），退出时补一次
            // ——不补的话崩溃/退出丢掉最后一个间隔的速率样本。
            crate::usage_dashboard::flush_history();
            // 我们拉起来的客户端（挂着调试端口的那个实例）跟着走，别留壳在后台
            crate::clientbridge::stop_spawned();
            lifecycle::exit();
        }
    });
}

fn show_main(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        if let Err(error) = shell_identity::window(&w) { lifecycle::note(&error); }
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

fn build_tray(app: &tauri::AppHandle) -> tauri::Result<()> {
    let open = MenuItem::with_id(app, "open", "打开驾驶舱", true, None::<&str>)?;
    let desktop = MenuItem::with_id(app, "desktop_companion", "桌面助手", true, None::<&str>)?;
    let clients = Submenu::with_id(app, "chatgpt_windows", "打开 ChatGPT 窗口", true)?;
    refresh_chatgpt_tray(app, &clients)?;
    let rescan = MenuItem::with_id(app, "rescan", "重新扫描本机程序", true, None::<&str>)?;
    let refresh = MenuItem::with_id(app, "refresh_quota", "立即刷新额度", true, None::<&str>)?;
    let proxy = CheckMenuItem::with_id(app, "proxy", "本地反代", true, false, None::<&str>)?;
    let data_dir = MenuItem::with_id(app, "data_dir", "打开数据目录", true, None::<&str>)?;
    let auto = CheckMenuItem::with_id(app, "autostart", "开机自启", true, false, None::<&str>)?;
    let sep = PredefinedMenuItem::separator(app)?;
    // 换了新版 exe、或程序自己卡住时，从这里重起一次最省事：不用去任务管理器找进程，
    // 也不会把"关窗＝收进托盘"那条习惯路径变成真的退出
    let restart = MenuItem::with_id(app, "restart", "重启应用", true, None::<&str>)?;
    let sep2 = PredefinedMenuItem::separator(app)?;
    let quit = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
    let menu = Menu::with_items(
        app,
        &[&open, &desktop, &clients, &rescan, &refresh, &proxy, &data_dir, &sep, &auto, &sep2, &restart, &quit],
    )?;

    if let Ok(enabled) = app.autolaunch().is_enabled() {
        let _ = auto.set_checked(enabled);
    }
    if let Some(state) = app.try_state::<commands::AppState>() {
        let _ = proxy.set_checked(state.proxy.is_running());
    }

    let mut builder = TrayIconBuilder::with_id(TRAY_ID)
        .menu(&menu)
        .tooltip("Agent 驾驶舱 · 后台监控额度中\n左键单击打开窗口，右键打开菜单")
        .show_menu_on_left_click(false);
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }

    // 左键单击 = 打开主窗口；右键仍弹菜单
    let handle = app.clone();
    builder = builder.on_tray_icon_event(move |_tray, event| {
        if matches!(&event, tauri::tray::TrayIconEvent::Enter { .. }
            | tauri::tray::TrayIconEvent::Click {
                button: tauri::tray::MouseButton::Right,
                button_state: tauri::tray::MouseButtonState::Down, ..
            }) {
            let _ = refresh_chatgpt_tray(&handle, &clients);
        }
        if let tauri::tray::TrayIconEvent::Click {
            button: tauri::tray::MouseButton::Left,
            button_state: tauri::tray::MouseButtonState::Up,
            ..
        } = event
        {
            show_main(&handle);
        }
    });

    let auto_item = auto.clone();
    let proxy_item = proxy.clone();
    builder = builder.on_menu_event(move |app: &tauri::AppHandle, event| {
        if let Some(name) = chatgpt_tray_account(event.id().as_ref()) {
            let handle = app.clone();
            std::thread::spawn(move || {
                let result = chatgpt::action("chatgpt_show_window", &serde_json::json!({"app":chatgpt::APP,"name":name}));
                if let Some(result) = result.filter(|v| v["ok"] != true) {
                    let message = result["msg"].as_str().unwrap_or("打开窗口失败，请在驾驶舱查看该账号");
                    let _ = handle.notification().builder().title("ChatGPT 窗口").body(message).show();
                    show_main(&handle);
                }
            });
            return;
        }
        match event.id().as_ref() {
            "open" => show_main(app),
            "desktop_companion" => { let h=app.clone();tauri::async_runtime::spawn(async move {if let Err(e)=companion::show(&h,true){lifecycle::note(&e);}}); },
            "rescan" => {
                std::thread::spawn(commands::do_rescan);
            }
            "refresh_quota" => {
                std::thread::spawn(autofetch_once);
            }
            "proxy" => {
                let state = app.state::<commands::AppState>();
                let p = state.proxy.clone();
                if p.is_running() {
                    let _ = p.stop();
                    // 反代停了，客户端里指向它的模型条目也该跟着走。
                    // 起内置 Python 要一两秒，菜单回调不能等，放后台跑。
                    let port = settings::get()["proxy"]["port"]
                        .as_u64()
                        .unwrap_or(registry::PROXY_PORT as u64) as u16;
                    std::thread::spawn(move || {
                        let cleaned = gateway_cleanup::sweep(port, None);
                        let removed = cleaned["removed"].as_u64().unwrap_or(0);
                        if removed > 0 {
                            lifecycle::note(&format!("反代已停止，清理了 {removed} 条网关模型"));
                        }
                    });
                    let _ = proxy_item.set_checked(false);
                } else {
                    let port = settings::get()["proxy"]["port"]
                        .as_u64()
                        .unwrap_or(registry::PROXY_PORT as u64) as u16;
                    let (ok, _) = p.start(port);
                    let _ = proxy_item.set_checked(ok);
                }
            }
            "data_dir" => {
                let base = registry::base_dir();
                let _ = space::open_dir(base.to_string_lossy().as_ref());
            }
            "autostart" => {
                let plugin = app.autolaunch();
                let enabled = plugin.is_enabled().unwrap_or(false);
                let res = if enabled {
                    plugin.disable()
                } else {
                    plugin.enable()
                };
                if res.is_ok() {
                    let _ = auto_item.set_checked(!enabled);
                }
            }
            // 菜单回调必须先返回：restart() 在主线程直接清理托盘资源，
            // 会重入菜单分发持有的锁，并跳过 single-instance 的 Exit 清理。
            // request_restart() 交给事件循环退出，释放托盘及单实例后再启动。
            "restart" => {
                lifecycle::why("托盘「重启应用」");
                lifecycle::note("已收到托盘重启请求，等待事件循环退出");
                app.request_restart();
            }
            "quit" => {
                lifecycle::why("托盘「退出」");
                app.exit(0)
            }
            _ => {}
        }
    });
    builder.build(app)?;
    Ok(())
}

const CHATGPT_TRAY_PREFIX: &str = "chatgpt_open:";
fn chatgpt_tray_id(name: &str) -> String {
    format!("{CHATGPT_TRAY_PREFIX}{}", secrets::b64_encode(name.as_bytes()))
}
fn chatgpt_tray_account(id: &str) -> Option<String> {
    let encoded = id.strip_prefix(CHATGPT_TRAY_PREFIX)?;
    let name = String::from_utf8(secrets::b64_decode(encoded).ok()?).ok()?;
    if name.is_empty() || registry::bad_account_name(&name).is_some() { return None; }
    Some(name)
}
fn refresh_chatgpt_tray(app: &tauri::AppHandle, submenu: &Submenu<tauri::Wry>) -> tauri::Result<()> {
    while submenu.remove_at(0)?.is_some() {}
    let accounts = registry::load_instances(chatgpt::APP);
    if accounts.is_empty() {
        submenu.append(&MenuItem::with_id(app, "chatgpt_empty", "暂无 ChatGPT 账号", false, None::<&str>)?)?;
    }
    for account in accounts {
        let name = account["name"].as_str().unwrap_or("");
        if name.is_empty() { continue; }
        // IDs carry the exact name; adding, removing and renaming accounts cannot
        // leave a stale index pointing at another account in a long-lived tray.
        submenu.append(&MenuItem::with_id(app, chatgpt_tray_id(name), name, true, None::<&str>)?)?;
    }
    Ok(())
}

#[cfg(test)] mod tray_tests {
    #[test] fn account_menu_ids_preserve_exact_identity() {
        for name in ["API 工作账号", "Plus@example.com", "AIWelink-Pro"] {
            assert_eq!(super::chatgpt_tray_account(&super::chatgpt_tray_id(name)).as_deref(), Some(name));
        }
        assert!(super::chatgpt_tray_account("open").is_none());
        assert!(super::chatgpt_tray_account("chatgpt_open:").is_none());
    }
}

#[cfg(test)]
mod autofetch_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn repeated_alert_is_suppressed_until_key_changes_or_window_elapses() {
        let at = 1_000.0;
        let old = ("same".to_string(), at);
        assert!(alert_due(None, "same", at, 100.0));
        assert!(!alert_due(Some(&old), "same", at + 99.0, 100.0));
        assert!(alert_due(Some(&old), "same", at + 100.0, 100.0));
        assert!(alert_due(Some(&old), "changed", at + 1.0, 100.0));
    }

    fn inst(name: &str, bound: &str) -> Value {
        serde_json::json!({"name": name, "quota_user_id": bound, "data_dir": format!("/tmp/{name}")})
    }

    /// T12：未绑定账号不提交取数（首次绑定必须用户手动点）。
    /// 变异探针：去掉 bound.is_empty() 跳过，本条即红。
    #[test]
    fn unbound_accounts_are_skipped() {
        let seen = Arc::new(AtomicUsize::new(0));
        let s2 = seen.clone();
        let instances = vec![inst("a", ""), inst("b", "uid-b"), inst("c", "")];
        run_local_quota_batch("test", &instances, move |_m, bound, _d, _uo| {
            assert!(!bound.is_empty(), "未绑定账号不该进 worker");
            s2.fetch_add(1, Ordering::SeqCst);
        });
        assert_eq!(seen.load(Ordering::SeqCst), 1, "只有绑定的 b 应被取数");
    }

    /// T12：usage_only 置位后，后续账号全部跳过（等价原串行 break）。
    /// 用 7 个账号（>3，跨多批）确保标志在批间也生效。
    /// 变异探针：去掉 usage_only.load 跳过，本条即红。
    #[test]
    fn usage_only_stops_subsequent_accounts() {
        let processed = Arc::new(std::sync::Mutex::new(Vec::new()));
        let p2 = processed.clone();
        let instances: Vec<Value> = (0..7).map(|i| inst(&format!("a{i}"), &format!("uid-{i}"))).collect();
        run_local_quota_batch("test", &instances, move |m, _b, _d, uo| {
            let name = m["name"].as_str().unwrap_or("").to_string();
            p2.lock().unwrap().push(name.clone());
            // 第一个账号判定 usage_only（全机共享累计数）
            if name == "a0" {
                uo.store(true, Ordering::SeqCst);
            }
        });
        let got = processed.lock().unwrap();
        // a0 必然处理；a0 同批的 a1/a2 可能已并发启动（批内），但后续批 a3~a6 必须全跳过
        assert!(got.contains(&"a0".to_string()), "首个账号应处理");
        for later in ["a3", "a4", "a5", "a6"] {
            assert!(!got.contains(&later.to_string()), "usage_only 后的批必须跳过 {later}（T12 回退即红）");
        }
    }

    /// T12：并发上限恒 3（分批 spawn，批内最多 3 个同时跑）。
    /// 用屏障计数验证任一时刻活跃 worker ≤3。变异探针：把 chunks(3) 改大，本条即红。
    #[test]
    fn concurrency_capped_at_three() {
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let (a2, p2) = (active.clone(), peak.clone());
        let instances: Vec<Value> = (0..9).map(|i| inst(&format!("a{i}"), &format!("uid-{i}"))).collect();
        run_local_quota_batch("test", &instances, move |_m, _b, _d, _uo| {
            let cur = a2.fetch_add(1, Ordering::SeqCst) + 1;
            p2.fetch_max(cur, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(30)); // 留出重叠窗口
            a2.fetch_sub(1, Ordering::SeqCst);
        });
        assert!(peak.load(Ordering::SeqCst) <= 3, "并发峰值 {} 超过上限 3（T12 回退即红）", peak.load(Ordering::SeqCst));
        assert!(peak.load(Ordering::SeqCst) >= 2, "应真并发（峰值≥2），否则退化成串行");
    }

    /// T12：全部绑定账号都被处理（无遗漏），且每个恰好一次。
    #[test]
    fn all_bound_accounts_processed_once() {
        let count = Arc::new(AtomicUsize::new(0));
        let c2 = count.clone();
        let instances: Vec<Value> = (0..5).map(|i| inst(&format!("a{i}"), &format!("uid-{i}"))).collect();
        run_local_quota_batch("test", &instances, move |_m, _b, _d, _uo| {
            c2.fetch_add(1, Ordering::SeqCst);
        });
        assert_eq!(count.load(Ordering::SeqCst), 5, "5 个绑定账号应各处理一次");
    }
}

/// 后台循环：启动先扫一遍本机新装程序，再提醒临期额度，之后按设置里的间隔抓取 + 复查
fn quota_watch_loop(app: tauri::AppHandle) {
    if settings::get()["general"]["auto_scan"].as_bool().unwrap_or(true) {
        // 首帧状态构建先走完：do_rescan 会扫注册表/安装目录，和首个 get_state
        // 争磁盘与注册表锁，实测会把首屏拖到几十秒。自动扫描延后到首屏之后。
        std::thread::sleep(Duration::from_secs(8));
        commands::do_rescan();
    }
    std::thread::sleep(Duration::from_secs(20));
    loop {
        let st = settings::get();
        autofetch_once();
        // 套餐同步与账号额度解耦：没有联网套餐时扫描只是读一个小 JSON，
        // 有则最多每小时抓一次，失败保留上一份并记录原因。
        let _ = crate::plans::fetch_due(3600.0);
        if settings::notify_alerts(&st) {
            notify_alerts(&app);
        }
        let mins = settings::auto_fetch_min(&st);
        // 分段睡眠，让改完间隔后下一轮就生效
        for _ in 0..mins * 4 {
            std::thread::sleep(Duration::from_secs(15));
        }
    }
}

/// 签到状态单独一条循环：**不再挂在额度自动取数后面**。
/// 额度那一轮里只要有一张卡走官网、会话又读不到，光那几次重试就能拖几分钟，
/// 签到状态跟着一起等——表现就是"进签到页要等半天才出状态"（2026-10-15 她报的第 4 条）。
/// 自己一条线程：开机 6 秒先查一次（界面正好起来），之后每 5 分钟一轮，
/// 与 `checkin::stale` 的 300 秒 TTL 对齐。自动领取与到点提醒仍由 `checkin::tick` 把关
/// （它自己看总开关、时间窗、"今天跑过没有"），所以这里只是让它有机会被更及时地调到。
fn checkin_loop(app: tauri::AppHandle) {
    std::thread::sleep(Duration::from_secs(6));
    // 两种节奏：全量查（六家接口，5 分钟一轮）与「登录并领取」的待办（5 秒一轮）。
    // 待办不能等到下一轮全量——她点了「登录并领取」就在盯着那一行，等 5 分钟等于没做
    // （2026-10-17 她说的"我打开之后还要点一次领取，那我要你干什么"）。
    let mut slot = 0u32;
    let mut secret_refreshed = false;
    loop {
        // WorkBuddy 5.6+ keeps its at-rest key in the running desktop client
        // and may rotate the keyblob after an update. This runs off the UI
        // thread; the recovery path validates every candidate against the
        // local keyblob before replacing the DPAPI copy.
        if slot % 60 == 0 {
            if matches!(wbproxy::ensure_local_secret(), Ok(true)) {
                lifecycle::note("WorkBuddy 解密密钥已按本机 keyblob 更新");
                secret_refreshed = true;
            }
        }
        if checkin::want_count() > 0 {
            checkin::poll_wants();
        }
        // 全量轮与 25s 补查错开：全量那一拍本来就把六家都查了，refresh_due 再把
        // 到期项逐家起一遍 Python 是白跑（心跳审计 #3）。
        let full_turn = slot % 60 == 0 || secret_refreshed;
        if full_turn {
            secret_refreshed = false;
            // 全量闸门（checkin::full_refresh_wanted）：自动签到关、10 分钟没人看
            // 签到页时跳过——省下一次 Python 六家 + 状态整读整写。remind 开着的
            // 用户不受影响：tick() 里的 view() 在 stale 时自己会补刷。
            if checkin::full_refresh_wanted() {
                let _ = checkin::refresh();
            }
            checkin::tick(&app);
        } else {
            // "还没领"的项若超过 25 秒没单独查过就补一次（只查那一家）——
            // 用户在客户端里手动签了之后，界面自己就能跟上，不必等下一整轮刷新
            crate::checkin::refresh_due(25);
        }
        slot = slot.wrapping_add(1);
        std::thread::sleep(Duration::from_secs(5));
    }
}

fn auto_quota_bound(app_id: &str, meta: &serde_json::Value) -> String {
    let bound = meta["quota_user_id"].as_str().unwrap_or("").trim();
    if !bound.is_empty() { return bound.to_string(); }
    // 旧版妙手解析漏了 data，覆盖掉绑定；已保存的数字会话格仍是原账号 ID。
    // 只恢复这类旧官网档案，取回身份必须与这个 ID 相等后才允许写入。
    let slot = meta["quota_web_slot"].as_str().unwrap_or("");
    if app_id == "catpaw" && meta["quota_detail_source"] == "web"
        && !slot.is_empty() && slot.bytes().all(|b| b.is_ascii_digit()) {
        return slot.to_string();
    }
    String::new()
}

#[test]
fn legacy_catpaw_binding_is_scoped_to_saved_numeric_web_slot() {
    let old = serde_json::json!({"quota_detail_source":"web", "quota_web_slot":"12345"});
    assert_eq!(auto_quota_bound("catpaw", &old), "12345");
    assert_eq!(auto_quota_bound("qoder", &old), "");
    assert_eq!(auto_quota_bound("catpaw", &serde_json::json!({"quota_web_slot":"12345"})), "");
    assert_eq!(auto_quota_bound("catpaw", &serde_json::json!({"quota_detail_source":"web", "quota_web_slot":"account-name"})), "");
    assert_eq!(auto_quota_bound("catpaw", &serde_json::json!({"quota_user_id":"67890", "quota_detail_source":"web", "quota_web_slot":"12345"})), "67890");
}

fn autofetch_once() {
    for app_def in registry::all_apps() {
        // 能本机直读的产品优先走本机：不联网、拿到的就是客户端里那个真数
        if let Some(store) = local_quota::store_for(&app_def.id) {
            // T12：产品内账号取数改受控并发（3 worker）。原先逐账号串行起 python，
            // 每个账号一次冷启（实测中位 ~1s），N 账号线性叠加；并发后墙钟 ≈ 最慢账号。
            // 护栏逐条保留：未绑定不写 / web 明细回退 / 防串号 / usage_only 整产品停。
            let instances = registry::load_instances(&app_def.id);
            let app_id = app_def.id.clone();
            let store = store.to_string();
            // T5：先批量预取「标准直读」账号（一次进程冷启），结果按 data_dir 缓存；
            // autofetch_local_account 优先用缓存，未命中/批量失败回退逐账号 fetch_for_account。
            // zcode/workbuddy/trae 等回落或特殊路径不进批量（守卫/登录包逻辑在单账号路）。
            let prefetch = prefetch_local_quotas(&app_id, &store, &instances);
            let prefetch = std::sync::Arc::new(prefetch);
            let batch_app_id = app_id.clone();
            run_local_quota_batch(&batch_app_id, &instances, move |meta, bound, data_dir, uo| {
                autofetch_local_account(&app_id, &store, meta, bound, data_dir, uo, &prefetch);
            });
            continue;
        }
        for meta in registry::load_instances(&app_def.id) {
            let mut m = meta.clone();
            let mut changed = false;
            let has_source = !meta["quota_adapter"].as_str().unwrap_or("").trim().is_empty()
                || !meta["quota_url"].as_str().unwrap_or("").trim().is_empty();
            if has_source {
                let (left, total, e) = quota::fetch_quota(&meta);
                if e.is_none() {
                    m["credits_left"] = serde_json::json!(left);
                    if total.is_some() {
                        m["credits_total"] = serde_json::json!(total);
                    }
                    m["quota_fetched_at"] = serde_json::json!(now_ts());
                    changed = true;
                }
            }
            // CLI 工具的本地会话用量（Codex / Claude Code）：不依赖官方配额接口
            if app_def.id == "codex" || app_def.id == "claude" {
                let dir = meta["data_dir"].as_str().unwrap_or("");
                // T1：一次采集派生汇总与按天序列，省掉第二次 collect 的缓存克隆。
                // 读不到留旧值，不用 null 覆盖（口径同 local_quota）。
                let (u, t) = usage::compute_pair(&app_def.id, dir);
                if let Some(u) = u {
                    m["usage"] = u;
                    m["usage_fetched_at"] = serde_json::json!(now_ts());
                    changed = true;
                }
                // 按天序列：波形图 / 热力图的数据源。读不到就留旧的那份，
                // 不用 null 覆盖（local_quota 对 trend 也是同样口径）
                if let Some(t) = t {
                    m["quota_trend"] = t;
                    changed = true;
                }
            }
            if changed {
                registry::save_instance(&app_def.id, &m);
            }
        }
    }
    // 官网/中转站 Key 的余额也参与后台自动抓取（两级结构：站点 → 多个 key）
    for (site_id, k) in keys::all_keys() {
        let has_source = !k["quota_adapter"].as_str().unwrap_or("").trim().is_empty()
            || !k["quota_url"].as_str().unwrap_or("").trim().is_empty();
        if !has_source {
            continue;
        }
        let (left, total, e) = keys::fetch_key_quota(&k);
        if e.is_some() {
            continue;
        }
        let mut updated = k.clone();
        updated["left"] = serde_json::json!(left);
        if total.is_some() {
            updated["total"] = serde_json::json!(total);
        }
        updated["fetched_at"] = serde_json::json!(now_ts());
        keys::upsert_key(&site_id, &updated);
    }
}

fn now_ts() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// T12：产品内账号受控并发调度（从 autofetch_once 抽出，便于单测注入 mock 取数）。
/// 分批 spawn，每批最多 3 个，join 完再下一批——批内并发、批间串行，并发上限恒 3，
/// 不引线程池 crate（零新依赖）。护栏：
/// - 未绑定（quota_user_id 空）的账号不提交（首次绑定必须用户手动点）；
/// - usage_only 共享标志一旦置位，后续账号全部跳过（等价原串行 break：全机共享累计数不灌进每个档案）。
/// `fetch` 闭包接收 (meta, bound, data_dir, usage_only标志)，在 worker 线程里执行取数+校验+写回。
fn run_local_quota_batch<F>(app_id: &str, instances: &[Value], fetch: F)
where
    F: Fn(&Value, &str, &str, &AtomicBool) + Send + Sync + 'static,
{
    let usage_only = Arc::new(AtomicBool::new(false));
    let fetch = Arc::new(fetch);
    let mut handles = Vec::new();
    for chunk in instances.chunks(3) {
        for meta in chunk {
            let data_dir = meta["data_dir"].as_str().unwrap_or("").to_string();
            // 上游 v2.6.0：auto_quota_bound 恢复旧版妙手解析漏 data 覆盖掉的绑定
            // （已保存的数字会话格仍是原账号 ID）。与串行版同口径。
            let bound = auto_quota_bound(app_id, meta);
            if bound.is_empty() {
                continue;
            }
            if usage_only.load(Ordering::SeqCst) {
                continue;
            }
            let meta = meta.clone();
            let uo = usage_only.clone();
            let f = fetch.clone();
            handles.push(std::thread::spawn(move || {
                f(&meta, &bound, &data_dir, &uo);
            }));
        }
        for h in handles.drain(..) {
            let _ = h.join();
        }
    }
}

/// T12：单账号本机直读取数（从 autofetch_once 抽出，供并发 worker 调用）。
/// 护栏与原串行版逐条一致：
/// - web 明细卡优先走官网，官网会话掉了才退回本机刷汇总；
/// - 防串号：读到的 user_id 与卡上绑定不符就不写（并记下原因）；
/// - usage_only：置共享标志，让同产品后续账号跳过（等价原 break）。
/// T5：批量预取一个产品的「标准直读」账号额度，按 data_dir 缓存。
/// 只收 `!falls_back_to_default` 且已绑定的账号（zcode/workbuddy/trae 等回落或特殊路径不进批量）。
/// 批量整轮失败 → 返回空缓存，autofetch_local_account 全部回退逐账号 fetch_for_account（T12 并发仍在）。
/// 返回 HashMap<data_dir, Option<Quota>>：Some=批量取到，None=该账号批量失败（回退单账号重试）。
fn prefetch_local_quotas(
    app_id: &str,
    store: &str,
    instances: &[Value],
) -> std::collections::HashMap<String, Option<local_quota::Quota>> {
    let mut cache = std::collections::HashMap::new();
    // 收集标准直读账号（批量路不处理回落/特殊路径）
    let mut targets: Vec<(String, Option<String>)> = Vec::new();
    let mut dirs: Vec<String> = Vec::new();
    for meta in instances {
        let bound = auto_quota_bound(app_id, meta);
        if bound.is_empty() {
            continue;
        }
        let data_dir = meta["data_dir"].as_str().unwrap_or("").to_string();
        if local_quota::falls_back_to_default(store, &data_dir) {
            continue;
        }
        targets.push((store.to_string(), Some(data_dir.clone())));
        dirs.push(data_dir);
    }
    if targets.is_empty() {
        return cache;
    }
    match local_quota::fetch_batch_raw(&targets) {
        Ok(raws) => {
            for (dir, raw) in dirs.iter().zip(raws.iter()) {
                // 复用单账号同一套解析（parse_quota_output 取 [0]）：raw 是完整数组
                let stdout = serde_json::to_vec(raw).unwrap_or_default();
                let q = local_quota::parse_quota_output(store, Some(dir.as_str()), true, &stdout, &[]);
                cache.insert(dir.clone(), q.ok());
            }
        }
        Err(_) => {
            // 批量整轮失败：空缓存，全部回退逐账号（不写 None，让单账号路重试）
        }
    }
    cache
}

fn autofetch_local_account(
    app_id: &str,
    store: &str,
    meta: &Value,
    bound: &str,
    data_dir: &str,
    usage_only: &AtomicBool,
    prefetch: &std::collections::HashMap<String, Option<local_quota::Quota>>,
) {
    // 这张卡的明细本来是官网逐包读进来的，后台就继续走官网：本机那条接口对
    // Qoder 只给「主额度 + 附加包」两个汇总数，每半小时一轮就会把二十几笔逐包
    // 压回一行"到期时间未给出"。守卫挡得住覆盖，挡不住"明细从此再也不更新"。
    // 官网会话掉了才退回本机读数刷汇总数，并把原因记下来让界面提示重新登录。
    if meta["quota_detail_source"].as_str() == Some("web") && webquota::supports(app_id) {
        // 起线程再 join：官网取数要建隐藏窗口、调三次接口，万一在这儿 panic，
        // 不能把整轮自动取数和临期提醒一起带走
        let id = app_id.to_string();
        let mm = meta.clone();
        let w = std::thread::spawn(move || webquota::fetch(&id, &mm))
            .join()
            .unwrap_or_else(|_| serde_json::json!({ "ok": false, "msg": "官网取数崩了一次" }));
        if w["ok"].as_bool() == Some(true) {
            // 防串号同一条规矩：这个号的会话里登成了别人，就不能写进这张卡。
            if w["user_id"].as_str().unwrap_or("") == bound {
                registry::save_instance(app_id, &webquota::apply(meta, &w));
                return;
            }
            let mut m = meta.clone();
            m["quota_web_error"] = serde_json::json!(format!(
                "这个号自己的官网窗口里登的是「{}」，不是卡上绑的号",
                w["account"].as_str().unwrap_or("?")
            ));
            registry::save_instance(app_id, &m);
        } else {
            let mut m = meta.clone();
            m["quota_web_error"] = serde_json::json!(w["msg"].as_str().unwrap_or("官网读不到"));
            registry::save_instance(app_id, &m);
        }
    }
    // 实例目录里没有它自己的登录数据时读本机当前登录（Qoder 的登录态在 %APPDATA%），
    // 能不能写给这张卡由下面的 userId 校验把关——对不上号就跳过，不会串号。
    // T5：优先用批量预取缓存（一次冷启已取到）；未命中/批量失败回退逐账号 fetch_for_account。
    let q = match prefetch.get(data_dir) {
        Some(Some(q)) => q.clone(),
        _ => match local_quota::fetch_for_account(store, data_dir) {
            Ok(q) => q,
            Err(_) => return, // 这台机器上一个号都没登过 → 不写
        },
    };
    if q.is_usage_only() {
        // 全机共享的累计数：置标志让同产品后续账号都跳过（等价原串行 break）
        usage_only.store(true, Ordering::SeqCst);
        return;
    }
    // 档案里登录的不是绑定的那个号：跳过，绝不把 A 号的余额记到 B 号头上
    if bound != q.user_id {
        return;
    }
    registry::save_instance(app_id, &local_quota::apply(meta, &q));
}

static LAST_ALERT: std::sync::Mutex<Option<(String, f64)>> = std::sync::Mutex::new(None);

/// Keep a repeated background poll from re-posting the same notification.
/// A changed alert set, or a six-hour gap, is allowed through again.
fn alert_due(last: Option<&(String, f64)>, key: &str, now: f64, gap_secs: f64) -> bool {
    !matches!(last, Some((old, at)) if old == key && now - *at < gap_secs)
}

fn notify_alerts(app: &tauri::AppHandle) {
    let proxy = app.state::<commands::AppState>().proxy.clone();
    let st = state::build_state(&proxy);
    let alerts = st["alerts"].as_array().cloned().unwrap_or_default();
    let plan_alerts = crate::plans::alerts(7);
    if alerts.is_empty() && plan_alerts.is_empty() {
        return;
    }
    let mut parts = Vec::new();
    if let Some(worst) = alerts.first() {
        parts.push(format!(
            "{} 笔赠送额度临期，最早 {} 天后过期（{}/{}）",
            alerts.len(), worst["days"].as_i64().unwrap_or(0),
            worst["app"].as_str().unwrap_or(""),
            worst["name"].as_str().unwrap_or(""),
        ));
    }
    if let Some(worst) = plan_alerts.first() {
        parts.push(format!(
            "{} 份套餐临期，最早 {} 天后到期（{}）",
            plan_alerts.len(), worst["days_left"].as_i64().unwrap_or(0),
            [worst["product"].as_str(), worst["account"].as_str()]
                .into_iter().flatten().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · "),
        ));
    }
    let body = parts.join("；");
    let key = format!("{:?}|{:?}",
        alerts.iter().map(|a| (a["app"].clone(), a["name"].clone(), a["days"].clone())).collect::<Vec<_>>(),
        plan_alerts.iter().map(|p| (p["id"].clone(), p["expires_on"].clone(), p["days_left"].clone())).collect::<Vec<_>>());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
    let mut last = LAST_ALERT.lock().unwrap_or_else(|e| e.into_inner());
    if !alert_due(last.as_ref(), &key, now, 6.0 * 3600.0) { return; }
    drop(last);
    if app
        .notification()
        .builder()
        .title("Agent 驾驶舱")
        .body(body)
        .show()
        .is_ok()
    {
        *LAST_ALERT.lock().unwrap_or_else(|e| e.into_inner()) = Some((key, now));
    }
}
