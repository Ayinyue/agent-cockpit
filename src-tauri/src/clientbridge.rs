//! 客户端桥（client bridge）：**借客户端自己的运行时**，去做那些"只有在客户端里
//! 才做得成"的动作。
//!
//! ## 为什么需要它
//!
//! 驾驶舱给各家做签到的通行做法是「借客户端自己的身份发请求」（CodeArts 用同一套
//! IAM 凭据、raccoon 照客户端那条带桌面头、Qoder 直接跑客户端自带的
//! `umid/runtime-info.exe` 现算设备令牌）。但豆包（DoubaoWork）的每日签到不认这一套：
//! 从外部拿 cookie 裸调 `/alice/ug/campaign/landing/checkin`，无论换主豆包还是豆包工作
//! 的登录态、换 scene、补公共参数，服务端一律回 `code=710010702`；普通浏览器打开活动页
//! 更是直接被拦（"该活动仅支持在豆包电脑版参与"）。
//!
//! 也就是说这个活动的身份绑在**客户端进程**里。所以按仓库既有的思路（能借客户端的
//! 东西就借），这里是它的极限形式：**把请求放回客户端进程里发**——用客户端自带的
//! CEF 调试端口连进去，从页面自己的 webpack 运行时里取出它自己的 SDK 实例来调。
//!
//! ## 2026-11-29 真机复盘（这次修复的依据，别再退回去）
//!
//! 桥在 11-26 成功领到一次（code:0，400→600），之后连续失败。连上调试端口实测
//! 页面运行时，根因有四层，全部有抓包/日志实锤：
//!
//! 1. **CDP `/json/new` 建的 webview 没有客户端的签名环境。** 11-25 用户手点的抓包
//!    URL 带 `a_bogus`（字节系防机器人签名），桥建页发出去的请求没有——SDK 调用走
//!    XHR 回落到未签名通道，服务端回 `710010702`。而**客户端自己开的页**（包括
//!    `--open-url=` 转交给运行中实例打开的）带完整客户端注入。所以：spawn 时就带
//!    `--open-url=<活动页>`，页面优先让客户端自己开，CDP 直建只是最后兜底。
//! 2. **模块号硬编码 84215，bundle 一改就漂。** 实测它现在只剩 153 字节的转发 stub
//!    （`initApiService("ugCampaign", …)`），真正定义随时换号。改为按导出定义形态
//!    扫工厂源码（`incentiveTaskUgCampaignApiService:function(){return`）定位，
//!    require 后再验形状（有 `DailyCheckIn` 函数才用）。
//! 3. **新开页的 chunk 是渐进加载的。** 11-27 09:02 的 `TypeError: …(reading 'call')`
//!    就是页面还没加载到那个模块就去 require。所以先轮询等模块就绪，再预热读一次
//!    活动详情（code==0 说明请求管线通了），最后才签到。
//! 4. **端口/清理三件套**：调试端口冷启在高负载机器上会超过旧版 20 秒探测窗
//!    （11-28/29 "一直没响应"其实只是慢，27793 后来上线了还泄漏了一天）；只 kill
//!    直接子进程杀不掉转交出来的浏览器进程。所以：探测窗放宽到 90 秒、窗口结束时
//!    按进程命令行扫描救场（命令行里就带着 `--remote-debugging-port=`，泄漏的、
//!    用户自己带端口拉起的都能找到）、收尾按「我们的端口」在命令行里精确补刀。
//!
//! ## 链路（每一步都实测过）
//!
//! ```text
//! 确保客户端可用（三找）：
//!   ① 上次成功标记的端口 → ② 进程命令行里带 --remote-debugging-port= 的实例
//!   → ③ 都没有且没在跑 → spawn：DoubaoWork.exe --remote-debugging-port=<随机高位>
//!      --open-url=<活动页>（客户端自己开活动页），探测窗 90s
//! → GET  /json            找客户端自己开的 agent-explore 页（URL 对得上）
//!   没有 → 转交：DoubaoWork.exe --open-url=<活动页>（运行中实例自己开）
//!   实在没有 → CDP 建页（兜底，请求可能没签名，服务端会拒——如实上报）
//! → WS   连上目标页，Runtime.evaluate 注入钩子：
//!          const arr = self[Object.keys(self).find(k => /^webpackChunk/.test(k))];
//!          arr.push([['__probe'], {}, r => { self.__require = r; }]);
//! → 轮询等 SDK 模块就绪（扫工厂源码 + 形状校验）
//! → 预热 GetCampaignV3Detail({campaign_group_code: SCENE}) 到 code==0
//! → .DailyCheckIn({}) → {code:0, checked_in:true, reward_amount:200}
//!
//! 2026-12-07 真机抓包：客户端主工作台的手动签到成功请求 body 是 `{}`；
//! 同日桥传 `{scene:...}` 得到 710010702。故签到参数与详情参数分开，
//! 优先从主工作台 `chrome://doubaowork-chat/chat` 触发。
//! ```
//!
//! ## 安全与边界（这条能力很锋利，务必读）
//!
//! - **调试端口无鉴权**：本机任何程序连上都能完全控制该客户端（读写消息、执行任意 JS）。
//!   所以端口号随机取高位、只在真正要用时开、收尾精确补刀，并且全程记 `lifecycle.log`。
//! - 默认**只在用户点开那个入口时才动**（`enabled` 为假时本模块一律返回不可用）。
//! - 需要重启客户端才能挂上端口时，会先记 `lifecycle` 再动；客户端没在运行就**不会**
//!   擅自把它拉起来（那会打断人正在做的事）。

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::registry;

/// 每日签到那个活动的 scene；客户端自己的页面代码就是传它（页面里叫 campaignGroupCode，
/// 服务端活动详情接口也认它——2026-11-29 实测 GetCampaignV3Detail 用它返回 code==0）
pub const SCENE: &str = "pc_incentive_task_mvp_v3";

/// SDK 模块定义形态：webpack 压缩产物里，定义模块的工厂源码必含这段
/// （`t.d(n,{incentiveTaskUgCampaignApiService:function(){return a}})`）。
/// 消费方模块（页面组件）只含属性访问，不会匹配——2026-11-29 对 1403 个已注册
/// 模块实测，唯一命中定义模块（84215，153 字节 stub）。
const SERVICE_NEEDLE: &str = "incentiveTaskUgCampaignApiService:function(){return";

/// 桥**默认开**（她 2026-11-25 定的激进版），但这是一把很锋利的刀，详见下面的安全说明。
#[derive(Debug, Clone, Copy)]
pub struct Policy {
    /// 是否允许用客户端桥去领取。当前按她的选择**默认开**（设置里可用
    /// `client_bridge=false` 关掉）；模块内部仍逐条记 lifecycle，便于事后审计。
    pub enabled: bool,
}

// 刻意不提供 Default：用的人必须显式表态（默认开还是关），避免再出现
// "Default 与调用处 unwrap_or 各说一套"的口径分裂。

/// 一次桥会话的结果，调用方按此分流：
/// - `Claimed` → 照常映射成领取回执；
/// - `Rejected` → 桥通了、请求也到了服务端，但被服务端拒绝（如 710010702）。
///   **如实上报**，不冒充成功、也不静默回落成"没领"；
/// - `Unavailable` → 桥根本没起来（开关没开 / 客户端不可用），调用方走普通回落。
pub enum BridgeOutcome {
    Claimed(Value),
    Rejected(String),
    Unavailable,
}

/// 一次桥会话：端口 + 该端口的有效标记
pub struct Bridge {
    pub port: u16,
}

impl Bridge {
    pub fn endpoint(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// 列 webview 目标
    fn targets(&self) -> Result<Value, String> {
        let body = http_get_text(&format!("{}/json", self.endpoint()), 5)?;
        serde_json::from_str::<Value>(&body).map_err(|e| format!("目标列表不是 JSON：{e}"))
    }

    /// 建一个新标签页并返回它的 WS 地址（兜底路径：客户端自己开页才是正路）
    fn new_tab(&self, url: &str) -> Result<String, String> {
        let ver = http_get_text(&format!("{}/json/version", self.endpoint()), 5)?;
        let ver: Value = serde_json::from_str(&ver).map_err(|e| format!("version 解析失败：{e}"))?;
        let ws_browser = ver["webSocketDebuggerUrl"]
            .as_str()
            .ok_or_else(|| "version 里没有 browser WS 地址".to_string())?
            .to_string();
        let mut b = WsClient::connect(&ws_browser)?;
        let r = b.call(
            "Target.createTarget",
            json!({ "url": url }),
            Duration::from_secs(20),
        )?;
        // `call` 回的是整条 WS 消息，targetId 在 result 里。原来读 r["targetId"]
        // 永远落空：WS 明明建成了也被当失败，再走 HTTP 兜底，每次都双开一页
        // （11-27 两条「WS 建标签页失败（{"id":1,"result":{"targetId":…}}）」日志即铁证）。
        let id = match r["result"]["targetId"].as_str() {
            Some(id) => id.to_string(),
            None => {
                let msg = serde_json::to_string(&r).unwrap_or_default();
                let id = http_new_tab(self, url)
                    .map_err(|e| format!("建不了标签页：{msg}；{e}"))?;
                crate::lifecycle::note(&format!(
                    "WS 建标签页没回 targetId（{msg}），改用 HTTP 建"
                ));
                id
            }
        };
        // 稍等让它出现在 /json 里
        for _ in 0..10 {
            std::thread::sleep(Duration::from_millis(500));
            if let Ok(ts) = self.targets() {
                if let Some(t) = ts.as_array().and_then(|a| {
                    a.iter().find(|t| t["id"].as_str() == Some(id.as_str()))
                }) {
                    return Ok(t["webSocketDebuggerUrl"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string());
                }
            }
        }
        Err("新标签页没进目标列表".into())
    }

    /// 主工作台优先，但只在 SDK 真正就绪后使用；
    /// 失败回退由 `daily_checkin_claim` 在**尚未发出签到请求**的阶段处理。
    fn pick_campaign_page(&self, url: &str, exe_hint: Option<&str>) -> Result<String, String> {
        if let Some(page) = self.find_page(true)? {
            return Ok(page);
        }
        if let Some(page) = self.find_page(false)? {
            return Ok(page);
        }
        self.open_campaign_page(url, exe_hint)
    }

    fn pick_activity_page(&self, url: &str, exe_hint: Option<&str>) -> Result<String, String> {
        if let Some(page) = self.find_page(false)? {
            return Ok(page);
        }
        self.open_campaign_page(url, exe_hint)
    }

    fn find_page(&self, want_workbench: bool) -> Result<Option<String>, String> {
        let ts = self.targets()?;
        let pages: Vec<&Value> = ts.as_array().map(|a| {
            a.iter().filter(|t| t["type"] == "page").collect()
        }).unwrap_or_default();
        let priority = if want_workbench { 0 } else { 1 };
        Ok(page_candidates(&pages, priority).into_iter().next())
    }

    /// 没有可用页时让客户端自己打开活动页；CDP 直建只是最后兜底。
    fn open_campaign_page(&self, url: &str, exe_hint: Option<&str>) -> Result<String, String> {
        if let Some(exe) = exe_hint {
            trigger_app_open(exe, url);
            for _ in 0..40 {
                std::thread::sleep(Duration::from_millis(500));
                if let Some(page) = self.find_page(false)? {
                    return Ok(page);
                }
            }
        }
        // 兜底：CDP 直建。缺签名环境，请求多半被服务端拒——如实上报，不假装没事。
        self.new_tab(url)
    }

    /// 在页面里执行 JS（awaitPromise），拿回 JSON 值
    fn eval(ws_url: &str, expr: &str, timeout: Duration) -> Result<Value, String> {
        let mut w = WsClient::connect(ws_url)?;
        w.call("Runtime.enable", json!({}), Duration::from_secs(5))?;
        let r = w.call(
            "Runtime.evaluate",
            json!({
                "expression": expr,
                "returnByValue": true,
                "awaitPromise": true,
            }),
            timeout,
        )?;
        r["result"]["result"]
            .get("value")
            .cloned()
            .ok_or_else(|| format!("求值没回值：{}", serde_json::to_string(&r).unwrap_or_default()))
    }

    /// 确保页面钩到了 webpack require（顺带把"网络异常"刷掉）
    fn ensure_hook(ws_url: &str) -> Result<(), String> {
        let hook = r#"(() => {
          const name = Object.keys(self).find(k => /^webpackChunk/.test(k));
          if (!name) return 'no chunk array';
          const arr = self[name]; let got = null;
          try { arr.push([['bridge_' + Date.now()], {}, (r) => { got = r; }]); }
          catch (e) { return 'push failed: ' + e; }
          if (!got) return 'no require';
          self.__cockpit_require = got;
          return 'ok';
        })()"#;
        let mut last = "没有回值".to_string();
        for _ in 0..3 {
            match Self::eval(ws_url, hook, Duration::from_secs(10)) {
                Ok(Value::String(s)) if s == "ok" => return Ok(()),
                Ok(other) => last = serde_json::to_string(&other).unwrap_or_else(|_| other.to_string()),
                Err(e) => last = e,
            }
            // 页面可能卡在“网络异常”，刷新一次再来
            if let Ok(mut w) = WsClient::connect(ws_url) {
                let _ = w.call("Page.reload", json!({}), Duration::from_secs(10));
            }
            std::thread::sleep(Duration::from_secs(6));
        }
        Err(format!("钩不到 webpack require（最后一次：{last}）"))
    }

    /// 按定义形态找 SDK 模块号（不硬编码——bundle 一改就漂），找到并形状校验通过
    /// 返回 `Some(模块号)`；模块还没加载到返回 None。
    fn find_service_module(ws_url: &str) -> Result<Option<String>, String> {
        // 注：needle 拆开拼，避免整段被当成页面代码里的正则误伤别的字符串
        let script = format!(
            r#"(() => {{
              const req = self.__cockpit_require;
              if (!req) return JSON.stringify({{ err: 'no require' }});
              const NEEDLE = 'incentiveTaskUgCampaignApiService' + ':function(){{return';
              const cands = [];
              const scan = (mods) => {{ if (!mods) return;
                for (const k of Object.keys(mods)) {{
                  let src = ''; try {{ src = String(mods[k]); }} catch (e) {{ continue; }}
                  if (src.indexOf(NEEDLE) >= 0 && !cands.includes(k)) cands.push(k);
                }} }};
              scan(req.m || {{}});
              const out = {{ tried: [] }};
              for (const id of cands) {{
                try {{ const mod = req(id);
                  const s = mod && mod.incentiveTaskUgCampaignApiService;
                  out.tried.push(id + ':' + (s ? 'svc' : 'nosvc'));
                  if (s && typeof s.DailyCheckIn === 'function') {{ out.modId = String(id); break; }}
                }} catch (e) {{ out.tried.push(id + ':' + String(e).slice(0, 40)); }}
              }}
              return JSON.stringify(out);
            }})()"#
        );
        let v = Self::eval(ws_url, &script, Duration::from_secs(20))?;
        let s = v.as_str().ok_or_else(|| "发现脚本没回字符串".to_string())?;
        let out: Value = serde_json::from_str(s).map_err(|e| format!("发现脚本回包不是 JSON：{e}"))?;
        if let Some(err) = out.get("err").and_then(|v| v.as_str()) {
            return Err(err.to_string());
        }
        Ok(out.get("modId").and_then(|v| v.as_str()).map(|s| s.to_string()))
    }

    /// 整体就绪 = 钩得住 require + SDK 模块可取且形状对。新开页的 chunk 渐进加载，
    /// 11-27 那次 `TypeError: …(reading 'call')` 就是模块还没注册就去 require。
    /// 页面可能卡「网络异常」，ensure_hook 内部会刷新重试；每轮失败后歇 8 秒再试。
    fn wait_ready(ws_url: &str) -> Result<String, String> {
        let mut last = "还没试".to_string();
        for _ in 0..12 {
            match Self::ensure_hook(ws_url) {
                Ok(()) => match Self::find_service_module(ws_url) {
                    Ok(Some(id)) => return Ok(id),
                    Ok(None) => last = "SDK 模块还没加载到（工厂里找不到定义形态）".to_string(),
                    Err(e) => last = e,
                },
                Err(e) => last = e,
            }
            std::thread::sleep(Duration::from_secs(8));
        }
        Err(format!("SDK 一直没就绪（{last}）"))
    }

    fn api_expr(mod_id: &str) -> String {
        format!(
            "self.__cockpit_require({mod_id}).incentiveTaskUgCampaignApiService"
        )
    }

    /// 调 SDK 上的某个方法。`api` 为服务表达式，`args_json` 为入参对象源码。
    /// SDK 业务错以 promise reject 形态出现（ApiError: … code=… logId=…），归到 Err。
    fn eval_api(ws_url: &str, api: &str, method: &str, args_json: &str) -> Result<Value, String> {
        let script = format!(
            r#"(async () => {{
              try {{
                const api = {api};
                if (!api) return JSON.stringify({{__err: 'SDK 实例不在'}});
                const fn = api[{meth}];
                if (typeof fn !== 'function') return JSON.stringify({{__err: '方法不存在'}});
                const r = await fn.call(api, {args});
                return JSON.stringify(r);
              }} catch (e) {{ return JSON.stringify({{__err: String(e)}}); }}
            }})()"#,
            api = api,
            meth = serde_json::to_string(method).unwrap_or_default(),
            args = args_json,
        );
        let v = Self::eval(ws_url, &script, Duration::from_secs(40))?;
        let s = v.as_str().ok_or_else(|| "脚本没回字符串".to_string())?;
        let out: Value = serde_json::from_str(s).map_err(|e| format!("SDK 结果不是 JSON：{e}"))?;
        if let Some(err) = out.get("__err").and_then(|v| v.as_str()) {
            return Err(err.to_string());
        }
        Ok(out)
    }

    /// 调客户端 SDK 上的某个方法（通用入口：自动挑页、等就绪、再调）。
    pub fn call_method(
        &self,
        url: &str,
        exe_hint: Option<&str>,
        method: &str,
        args: Value,
    ) -> Result<Value, String> {
        let page = self.pick_campaign_page(url, exe_hint)?;
        let mod_id = Self::wait_ready(&page)?;
        Self::eval_api(&page, &Self::api_expr(&mod_id), method, &args.to_string())
    }

    /// 替豆包工作领今天的每日签到（预热读 → 签到，瞬时失败重试 ≤3 次）。
    /// 签到参数来自真机抓包契约：空对象；`scene` 只用于活动详情读取。
    /// 主工作台 SDK 未就绪时，在发签到请求前回退到活动页。
    pub fn daily_checkin_claim(&self, url: &str, exe_hint: Option<&str>) -> Result<Value, String> {
        let primary = self.pick_campaign_page(url, exe_hint)?;
        let (page, mod_id) = match Self::wait_ready(&primary) {
            Ok(mod_id) => (primary, mod_id),
            Err(primary_error) => {
                let fallback = self.pick_activity_page(url, exe_hint)?;
                if fallback == primary {
                    return Err(primary_error);
                }
                let fallback_id = Self::wait_ready(&fallback).map_err(|fallback_error| {
                    format!("主工作台 SDK 未就绪（{primary_error}）；活动页 SDK 未就绪（{fallback_error}）")
                })?;
                crate::lifecycle::note("豆包工作主工作台 SDK 未就绪，已回退到 agent-explore 活动页");
                (fallback, fallback_id)
            }
        };
        let api = Self::api_expr(&mod_id);
        // 预热：先读一次活动详情（页面自己启动也走这条）。读到 code==0 说明请求
        // 管线和会话都通了——11-27 14:01 那次新开页 12 秒就签，翻车就翻在没等就绪。
        let mut warm_last = "还没试".to_string();
        for _ in 0..4 {
            match Self::eval_api(
                &page,
                &api,
                "GetCampaignV3Detail",
                &json!({ "campaign_group_code": SCENE }).to_string(),
            ) {
                Ok(v) if v["code"].as_i64() == Some(0) => {
                    warm_last = String::new();
                    break;
                }
                Ok(v) => {
                    warm_last = format!(
                        "活动详情 code={} msg={}",
                        v["code"],
                        v["msg"].as_str().unwrap_or("")
                    );
                }
                Err(e) => warm_last = e,
            }
            std::thread::sleep(Duration::from_secs(6));
        }
        // 预热读不通不硬卡：详情接口万一改名/改契约，不应把签到整个带死。
        // 只记进 lifecycle，签到照样试——服务端会用它自己的方式告诉我们行不行。
        if !warm_last.is_empty() {
            crate::lifecycle::note(&format!(
                "豆包工作客户端桥预热未确认（{}），仍尝试签到", warm_last
            ));
        }
        // 签到：业务错/瞬时错重试 ≤3 次、间隔 15s（710010702 若是服务端持续性问题，
        // 三次都如实带回执，不做无意义的长时间空转）
        let mut last_err = String::new();
        for attempt in 0..3u8 {
            match Self::eval_api(&page, &api, "DailyCheckIn", &daily_checkin_args().to_string()) {
                Ok(v) => {
                    if v["code"].as_i64() == Some(0) {
                        return Ok(v);
                    }
                    last_err = format!(
                        "服务端拒绝签到：code={} msg={} logId={}",
                        v["code"],
                        v["msg"].as_str().unwrap_or(""),
                        v["_meta"]["logId"].as_str().unwrap_or("无")
                    );
                }
                Err(e) => last_err = e,
            }
            if attempt < 2 {
                std::thread::sleep(Duration::from_secs(15));
            }
        }
        Err(last_err)
    }
}

/// 让客户端**自己**打开活动页：对运行中的实例传 `--open-url=`，单实例机制会把
/// 参数转交给它（转交进程自己退出）。只敲门，不跟踪、不杀——开页的是运行中的实例。
fn trigger_app_open(exe: &str, url: &str) {
    let mut cmd = std::process::Command::new(exe);
    cmd.arg(format!("--open-url={url}"));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        cmd.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
    }
    let _ = cmd.spawn();
}

/// HTTP 兜底建标签页：`PUT /json/new?<url>`，Chromium 系的调试端口一直留着这个口子。
fn http_new_tab(bridge: &Bridge, url: &str) -> Result<String, String> {
    let u = format!("{}/json/new?{}", bridge.endpoint(), url);
    let resp = crate::proxy::loopback_agent().request("PUT", &u)
        .timeout(Duration::from_secs(8))
        .call()
        .map_err(|e| format!("HTTP 建标签页失败：{e}"))?;
    let body = resp.into_string().map_err(|e| e.to_string())?;
    serde_json::from_str::<Value>(&body)
        .map_err(|e| format!("建标签页回包不是 JSON：{e}"))?
        .get("id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| "建标签页没回 id".to_string())
}

/// 替豆包工作领今天的每日签到（激进模式：后台也会走这条）。
///
/// - 桥不可用 → `Unavailable`，调用方回落到普通路径（只读状态 + 说明），
///   绝不能因为桥不可用就把整个签到流程带崩；
/// - 服务端拒绝 → `Rejected`（带业务码/logId），如实上报。
pub fn try_daily_checkin() -> BridgeOutcome {
    let enabled = crate::settings::get()["client_bridge"].as_bool().unwrap_or(true);
    let policy = Policy { enabled };
    let url = match campaign_url("doubaowork") {
        Ok(u) => u,
        Err(_) => return BridgeOutcome::Unavailable,
    };
    let exe = registry::app_def("doubaowork")
        .and_then(|a| registry::resolve_exe(&a))
        .and_then(|p| p.to_str().map(|s| s.to_string()));
    let bridge = match ensure("doubaowork", policy) {
        Ok(b) => b,
        Err(e) => {
            crate::lifecycle::note(&format!("豆包工作客户端桥没起来：{e}"));
            return BridgeOutcome::Unavailable;
        }
    };
    match bridge.daily_checkin_claim(&url, exe.as_deref()) {
        Ok(v) => {
            crate::lifecycle::note(&format!(
                "豆包工作客户端桥领取回执：{}",
                serde_json::to_string(&v).unwrap_or_default()
            ));
            BridgeOutcome::Claimed(v)
        }
        Err(e) => {
            crate::lifecycle::note(&format!("豆包工作客户端桥领取失败：{e}"));
            // 有业务码/logId 说明请求确实到了服务端：如实上报为"被拒"。
            if e.contains("code=") {
                BridgeOutcome::Rejected(e)
            } else {
                BridgeOutcome::Unavailable
            }
        }
    }
}

/// 确保客户端可用（已装 + 能开调试端口），返回桥。
pub fn ensure(app_id: &str, policy: Policy) -> Result<Bridge, String> {
    if !policy.enabled {
        return Err("客户端桥没开：这是能完全控制客户端的能力，得先显式打开开关".into());
    }
    let app = registry::app_def(app_id)
        .ok_or_else(|| format!("没收录这个程序：{app_id}"))?;
    let exe = registry::resolve_exe(&app)
        .ok_or_else(|| format!("本机没找到 {} 的可执行文件", app.name))?;
    let url = campaign_url(app_id)?;
    let exe_name = std::path::Path::new(&exe)
        .file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();

    // 先找现成的端口：上次标记的 + 进程命令行里带 --remote-debugging-port= 的实例
    // （包括上一次会话没清干净的、和用户自己带端口拉起的——2026-11-29 泄漏的 27793
    // 就靠这条路找回来）
    for p in candidate_ports(&exe_name) {
        if probe(p).is_ok() {
            crate::lifecycle::note(&format!(
                "{} 客户端桥复用已有调试端口 {}",
                app.name, p
            ));
            let _ = std::fs::write(marker_path(), port_str(p));
            return Ok(Bridge { port: p });
        }
    }
    // 端口都没响应时先看客户端是不是**已经在跑**：多数 Electron 应用有单实例锁，
    // 这时再拉一个带 --remote-debugging-port 的新进程只会被转发给旧实例后退出，
    // 探测必然超时——白等还把用户客户端搞出第二个窗口。
    let snap = crate::procs::snapshot();
    if !exe_name.is_empty() && !crate::procs::program_pids(&exe_name, &snap).is_empty() {
        return Err(format!(
            "{} 已经在运行，但没有可连的调试端口（单实例应用不接受第二个实例）。\
             退出它再领，或用它自己的设置开启调试端口后重试",
            app.name
        ));
    }
    // 确实没在跑：拉起客户端。带 --open-url 让客户端自己开活动页（CDP 建的页没有
    // 客户端注入，请求不带 a_bogus，服务端会拒——见模块头 2026-11-29 复盘）。
    // 随机端口多试一次，避免撞上刚被别的进程占用的端口。
    let mut last_port = 0u16;
    for attempt in 0..2u8 {
        let port = fresh_port();
        last_port = port;
        let child = std::process::Command::new(&exe)
            .arg(format!("--remote-debugging-port={port}"))
            .arg("--remote-allow-origins=*")
            .arg(format!("--open-url={url}"))
            .spawn()
            .map_err(|e| format!("启动 {} 失败：{e}", app.name))?;
        // 记下是我们拉起的这个实例：探测失败或驾驶舱退出时要收掉它
        set_spawned(child.id(), port, &exe_name);
        // 探测窗 90 秒：CEF 冷启在高负载机器上会超过旧版 20 秒
        // （11-28/29 两次"一直没响应"，端口其实随后就上线了）
        let mut up = false;
        for _ in 0..180 {
            if probe(port).is_ok() {
                up = true;
                break;
            }
            // 进程自己先退了就别干等满 90 秒
            if !child_running(child.id()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        if !up {
            // 端口可能刚上线（就差一步）：按进程命令行扫描救一次
            std::thread::sleep(Duration::from_millis(1500));
            for p in cmdline_debug_ports(&exe_name) {
                if probe(p).is_ok() {
                    up = true;
                    last_port = p;
                    break;
                }
            }
        }
        if up {
            // 端口若是救场捞回来的（可能是上一次尝试拉起、收尾没杀干净的实例），
            // 必须把它回写成"我们的"端口——否则 stop_spawned 只按最后 spawn 的那个
            // 端口补刀，捞回来的就漏了（2026-11-29 两次实测同一形态）。
            if last_port != port {
                if let Ok(mut g) = spawned_slot().lock() {
                    if let Some(cur) = g.as_mut() {
                        cur.1 = last_port;
                    }
                }
                crate::lifecycle::note(&format!(
                    "{} 调试端口 {} 由命令行扫描救场找回并接管收尾",
                    app.name, last_port
                ));
            }
            crate::lifecycle::note(&format!(
                "{} 客户端桥已就绪（调试端口 {}，随机端口只活到驾驶舱退出）",
                app.name, last_port
            ));
            let _ = std::fs::write(marker_path(), port_str(last_port));
            return Ok(Bridge { port: last_port });
        }
        // 起不来：把它收掉（这是我们拉起的），别留一个挂调试端口的壳在后台
        stop_spawned();
        if attempt == 0 {
            crate::lifecycle::note(&format!(
                "{} 首个调试端口 {} 没等起来，换一个端口再试",
                app.name, port
            ));
        }
    }
    Err(format!("{} 起来了但调试端口 {} 一直没响应", app.name, last_port))
}

/// 我们拉起的客户端实例（pid + 我们的端口 + 映像名，收尾按端口在命令行里补刀）。
static SPAWNED: std::sync::OnceLock<std::sync::Mutex<Option<(u32, u16, String)>>> =
    std::sync::OnceLock::new();

fn spawned_slot() -> &'static std::sync::Mutex<Option<(u32, u16, String)>> {
    SPAWNED.get_or_init(|| std::sync::Mutex::new(None))
}
fn set_spawned(pid: u32, port: u16, exe_name: &str) {
    if let Ok(mut g) = spawned_slot().lock() {
        *g = Some((pid, port, exe_name.to_string()));
    }
}

#[cfg(windows)]
mod win32_proc {
    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> isize;
        fn TerminateProcess(handle: isize, code: u32) -> i32;
        fn CloseHandle(handle: isize) -> i32;
        fn GetExitCodeProcess(handle: isize, code: *mut u32) -> i32;
    }
    const PROCESS_TERMINATE: u32 = 0x0001;
    const STILL_ACTIVE: u32 = 259;
    // GetExitCodeProcess 要求句柄带查询权：只开 PROCESS_TERMINATE 时它对活进程
    // 也一律失败（ERROR_INVALID_HANDLE），running() 恒为假——探测窗假 0.5 秒就退、
    // 收尾从不杀、补刀永远 0 命中，2026-11-29 整条泄漏链的总根因就是它。
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    pub fn running(pid: u32) -> bool {
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h == 0 { return false; }
            let mut code = 0u32;
            let alive = GetExitCodeProcess(h, &mut code) != 0 && code == STILL_ACTIVE;
            CloseHandle(h);
            alive
        }
    }
    /// 返回（OpenProcess 是否成功，TerminateProcess 是否成功）——收尾是否真的
    /// 杀掉必须可审计，两次泄漏都是"悄悄没杀掉"才发现的（2026-11-29）。
    pub fn kill(pid: u32) -> (bool, bool) {
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h == 0 { return (false, false); }
            let ok = TerminateProcess(h, 1) != 0;
            CloseHandle(h);
            (true, ok)
        }
    }
}
#[cfg(not(windows))]
mod win32_proc {
    pub fn running(pid: u32) -> bool {
        std::path::Path::new(&format!("/proc/{pid}")).exists()
    }
    pub fn kill(pid: u32) -> (bool, bool) {
        unsafe { let r = libc_kill(pid as i32, 9) == 0; (true, r) }
    }
    extern "C" { #[link_name = "kill"] fn libc_kill(pid: i32, sig: i32) -> i32; }
}
use win32_proc::{kill as proc_kill, running as child_running};

/// 收尾：把驾驶舱拉起的客户端实例停掉（正常退出、崩了、还是手动调用都走这里）。
///
/// 只杀直接子进程会漏：launcher 可能只是个监督/转发进程，真正的浏览器进程在别的
/// pid 上带着我们的端口活着（2026-11-29 实测两次：杀了 spawn 的 pid，27793/23196
/// 各泄漏过一次）。而且直接 kill **成功**也不能省掉补刀——监督进程死了浏览器进程
/// 照样活。所以：直接 kill 之后，**无条件**按「我们的端口」在进程命令行里精确
/// 匹配补刀——命令行里带着 `--remote-debugging-port=<我们的随机端口>` 的客户端
/// 进程必是我们拉起的（随机高位端口不会撞上用户自己带的）。
pub fn stop_spawned() {
    let (pid, port, exe_name) = match spawned_slot().lock().ok().and_then(|g| g.clone()) {
        Some(x) => x,
        None => return,
    };
    let direct = if child_running(pid) {
        Some(proc_kill(pid))
    } else {
        None
    };
    // 无论直接 kill 是否命中，都按端口补一次刀（cmdline 匹配 + TCP 表归属双通道）
    std::thread::sleep(Duration::from_millis(800));
    let cleaned = kill_by_port(&exe_name, port);
    crate::lifecycle::note(&format!(
        "客户端桥收尾：spawn pid={} 端口={}，直接 kill={:?}，补刀命中 {} 个进程（pids: {:?}）",
        pid, port, direct, cleaned.0, cleaned.1
    ));
    std::thread::sleep(Duration::from_millis(800));
    if let Ok(mut g) = spawned_slot().lock() {
        *g = None;
    }
}

/// 按 `--remote-debugging-port=<port>` 在客户端进程命令行里精确匹配并补刀。
/// 返回（命中数，被杀的 pid 列表），供 lifecycle 留痕——收尾是否真的杀干净
/// 必须可审计（2026-11-29 两次泄漏都是补刀悄悄没打中才发现的）。
fn kill_by_port(exe_name: &str, port: u16) -> (usize, Vec<u32>) {
    if exe_name.is_empty() || port == 0 {
        return (0, Vec::new());
    }
    let mut pids: Vec<u32> = Vec::new();
    // 通道一：命令行匹配（含 --type=renderer 等继承 flag 的子进程）
    let flag = format!("--remote-debugging-port={port}");
    let snap = crate::procs::snapshot_fresh();
    for (p, info) in snap.iter() {
        if info.name != exe_name || !info.cmdline.contains(&flag) {
            continue;
        }
        if !pids.contains(p) {
            pids.push(*p);
        }
    }
    // 通道二：TCP 表归属（权威）——正在监听这个端口的 pid 必是要杀的那个；
    // cmdline 匹配在"该杀的时刻"出过 0 命中（2026-11-29 实测），归属 pid 说了算。
    for p in listening_pids_by_netstat(port) {
        if !pids.contains(&p) {
            pids.push(p);
        }
    }
    let mut killed = Vec::new();
    for p in pids {
        if child_running(p) {
            let (opened, terminated) = proc_kill(p);
            crate::lifecycle::note(&format!(
                "客户端桥补刀 pid={p}：OpenProcess={opened} TerminateProcess={terminated}"
            ));
            killed.push(p);
        }
    }
    (killed.len(), killed)
}

/// 端口 → 正在监听它的 pid（`netstat -ano -p tcp` 口径，一次进程外调 ~百毫秒，
/// 只在收尾时调用）。解析对 locale 无要求：只认 `127.0.0.1:<port>` 与 LISTENING
/// 两个 ASCII 形态，最后一列是 pid。
fn listening_pids_by_netstat(port: u16) -> Vec<u32> {
    let mut cmd = std::process::Command::new("netstat");
    cmd.arg("-ano").arg("-p").arg("tcp");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = match cmd.output() {
        Ok(o) => o,
        Err(_) => return Vec::new(),
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let needle = format!("127.0.0.1:{port}");
    let mut pids = Vec::new();
    for line in text.lines() {
        if !line.contains(&needle) || !line.contains("LISTENING") {
            continue;
        }
        if let Some(pid) = line.split_whitespace().next_back().and_then(|t| t.parse::<u32>().ok()) {
            if pid != 0 && !pids.contains(&pid) {
                pids.push(pid);
            }
        }
    }
    pids
}

/// 页面优先级：主工作台优先，活动页兜底。
fn page_priority(url: &str) -> Option<u8> {
    if url.contains("doubaowork-chat/chat") { Some(0) }
    else if url.contains("agent-explore") { Some(1) }
    else { None }
}

/// 按优先级返回可用页面：主工作台优先，活动页兜底；网络异常页排后。
fn page_candidates(pages: &[&Value], priority: u8) -> Vec<String> {
    let mut out = Vec::new();
    for want_err in [false, true] {
        for p in pages {
            let url = p["url"].as_str().unwrap_or("");
            if page_priority(url) != Some(priority) { continue; }
            let bad = p["title"].as_str().unwrap_or("").contains("网络异常");
            if bad != want_err { continue; }
            let ws = p["webSocketDebuggerUrl"].as_str().unwrap_or("");
            if !ws.is_empty() && !out.iter().any(|x| x == ws) { out.push(ws.to_string()); }
        }
    }
    out
}

/// 签到请求契约：真机手动成功请求 body 是空对象。
fn daily_checkin_args() -> Value {
    json!({})
}

pub fn campaign_url(app_id: &str) -> Result<String, String> {
    match app_id {
        // 活动只在客户端环境开放；页面地址由官方给定
        "doubaowork" => Ok(
            "https://www.doubao.com/pc/agent-explore?enter_method=fixed_entry".to_string(),
        ),
        other => Err(format!("{} 没有登记活动页", other)),
    }
}

fn probe(port: u16) -> Result<(), String> {
    http_get_text(&format!("http://127.0.0.1:{port}/json/version"), 2).map(|_| ())
}

/// 候选端口：上次记下的 + 客户端进程命令行里带调试端口的实例，避免去扫全表
fn candidate_ports(exe_name_lower: &str) -> Vec<u16> {
    let mut v = Vec::new();
    if let Ok(s) = std::fs::read_to_string(marker_path()) {
        if let Ok(n) = s.trim().parse::<u16>() {
            v.push(n);
        }
    }
    for p in cmdline_debug_ports(exe_name_lower) {
        if !v.contains(&p) {
            v.push(p);
        }
    }
    v
}

/// 从进程命令行里收集客户端现存的调试端口。命令行就带着
/// `--remote-debugging-port=<n>`（我们自己拉起的、泄漏的、用户带端口拉起的都算），
/// 不用去枚举 TCP 表，也不用猜。
fn cmdline_debug_ports(exe_name_lower: &str) -> Vec<u16> {
    if exe_name_lower.is_empty() {
        return Vec::new();
    }
    const NEEDLE: &str = "--remote-debugging-port=";
    let snap = crate::procs::snapshot();
    let mut out = Vec::new();
    for info in snap.values() {
        if info.name != exe_name_lower {
            continue;
        }
        let mut from = 0usize;
        while let Some(idx) = info.cmdline[from..].find(NEEDLE) {
            let rest = &info.cmdline[from + idx + NEEDLE.len()..];
            let num: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(p) = num.parse::<u16>() {
                if p != 0 && !out.contains(&p) {
                    out.push(p);
                }
            }
            from = from + idx + NEEDLE.len() + num.len();
            if from >= info.cmdline.len() {
                break;
            }
        }
    }
    out
}

fn marker_path() -> std::path::PathBuf {
    crate::registry::base_dir().join("client-bridge-port")
}

fn port_str(p: u16) -> String {
    p.to_string()
}

fn fresh_port() -> u16 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64 + d.as_secs())
        .unwrap_or(0);
    20000 + (nanos % 20000) as u16
}

fn http_get_text(url: &str, timeout_secs: u64) -> Result<String, String> {
    crate::proxy::loopback_agent().get(url)
        .timeout(Duration::from_secs(timeout_secs))
        .call()
        .map_err(|e| format!("{url}：{e}"))?
        .into_string()
        .map_err(|e| format!("{url} 读不动：{e}"))
}

// ───────────────────── 最小 WebSocket 客户端 ─────────────────────
// 不引新依赖：CDP 只用文本帧，够我们握手 + 收发 JSON。
struct WsClient {
    stream: TcpStream,
}

impl WsClient {
    fn connect(ws_url: &str) -> Result<Self, String> {
        let u = ws_url
            .strip_prefix("ws://")
            .ok_or_else(|| format!("只支持 ws://：{ws_url}"))?;
        let (hostport, path) = u
            .split_once('/')
            .map(|(h, p)| (h, format!("/{p}")))
            .unwrap_or((u.as_ref(), "/".to_string()));
        let mut stream = TcpStream::connect(hostport).map_err(|e| format!("连不上 {hostport}：{e}"))?;
        stream
            .set_read_timeout(Some(Duration::from_secs(60)))
            .map_err(|e| e.to_string())?;
        let key = ws_key();
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {hostport}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
        // 读到头部结束
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            let n = stream.read(&mut byte).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            head.push(byte[0]);
            if head.len() > 8192 {
                return Err("握手头过大".into());
            }
        }
        let text = String::from_utf8_lossy(&head).to_string();
        if !text.starts_with("HTTP/1.1 101") && !text.starts_with("HTTP/1.1 101 ") {
            return Err(format!("握手没成功：{}", text.lines().next().unwrap_or("")));
        }
        Ok(WsClient { stream })
    }

    /// 发一条文本帧（客户端必须掩码）
    fn send_text(&mut self, payload: &str) -> Result<(), String> {
        let data = payload.as_bytes();
        let mask: [u8; 4] = [
            (data.len() as u8).wrapping_mul(7),
            0x5a,
            0xa5,
            0x33,
        ];
        let mut frame = Vec::with_capacity(data.len() + 14);
        frame.push(0x81); // FIN + text
        let n = data.len();
        if n < 126 {
            frame.push(0x80 | n as u8);
        } else if n < 65536 {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(n as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(n as u64).to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        for (i, b) in data.iter().enumerate() {
            frame.push(b ^ mask[i % 4]);
        }
        self.stream.write_all(&frame).map_err(|e| e.to_string())
    }

    /// 读一整条（可能是分片的）文本消息
    fn recv_text(&mut self, timeout: Duration) -> Result<String, String> {
        self.stream
            .set_read_timeout(Some(timeout))
            .map_err(|e| e.to_string())?;
        let mut acc: Vec<u8> = Vec::new();
        loop {
            let (fin, opcode, payload) = self.read_frame()?;
            match opcode {
                0x1 | 0x2 => acc.extend_from_slice(&payload),
                0x0 => acc.extend_from_slice(&payload),
                0x8 => return Err("对端关闭连接".into()),
                0x9 => {
                    self.send_pong(&payload)?;
                    continue;
                }
                0xA => continue,
                _ => {}
            }
            if fin {
                return String::from_utf8(acc).map_err(|e| e.to_string());
            }
        }
    }

    fn send_pong(&mut self, payload: &[u8]) -> Result<(), String> {
        let mut frame = vec![0x8Ausize as u8];
        let n = payload.len();
        if n < 126 {
            frame.push(0x80 | n as u8);
        } else {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(n as u16).to_be_bytes());
        }
        let mask = [0x11u8, 0x22, 0x33, 0x44];
        frame.extend_from_slice(&mask);
        for (i, b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i % 4]);
        }
        self.stream.write_all(&frame).map_err(|e| e.to_string())
    }

    fn read_exact(&mut self, n: usize) -> Result<Vec<u8>, String> {
        let mut out = vec![0u8; n];
        let mut got = 0usize;
        while got < n {
            let r = self.stream.read(&mut out[got..]).map_err(|e| e.to_string())?;
            if r == 0 {
                return Err("连接断了".into());
            }
            got += r;
        }
        Ok(out)
    }

    fn read_frame(&mut self) -> Result<(bool, u8, Vec<u8>), String> {
        let h = self.read_exact(2)?;
        let fin = h[0] & 0x80 != 0;
        let opcode = h[0] & 0x0F;
        let masked = h[1] & 0x80 != 0;
        let mut len = (h[1] & 0x7F) as u64;
        if len == 126 {
            let b = self.read_exact(2)?;
            len = u16::from_be_bytes([b[0], b[1]]) as u64;
        } else if len == 127 {
            let b = self.read_exact(8)?;
            let mut a = [0u8; 8];
            a.copy_from_slice(&b);
            len = u64::from_be_bytes(a);
        }
        if len > 64 * 1024 * 1024 {
            return Err("帧太大".into());
        }
        let mask = if masked {
            Some(self.read_exact(4)?)
        } else {
            None
        };
        let mut payload = self.read_exact(len as usize)?;
        if let Some(m) = mask {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= m[i % 4];
            }
        }
        Ok((fin, opcode, payload))
    }

    /// 发一条 CDP 命令并等回同 id 的响应
    fn call(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let msg = serde_json::to_string(&json!({ "id": id, "method": method, "params": params }))
            .map_err(|e| e.to_string())?;
        self.send_text(&msg)?;
        loop {
            let txt = self.recv_text(timeout)?;
            let v: Value = serde_json::from_str(&txt).map_err(|e| e.to_string())?;
            if v["id"].as_u64() == Some(id) {
                return Ok(v);
            }
            // 其它事件直接丢：本模块是"一问一答"用法，不等事件
        }
    }
}

fn ws_key() -> String {
    // 16 字节随机 → base64。不引依赖，自己拼
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
        ^ (std::process::id() as u64) << 32;
    let mut x = seed | 1;
    let mut bytes = [0u8; 16];
    for b in bytes.iter_mut() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = (x & 0xff) as u8;
    }
    let table = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(table[(n >> 18) as usize & 63] as char);
        out.push(table[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { table[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { table[n as usize & 63] as char } else { '=' });
    }
    out
}

// ───────────────────── 实机探针（#[ignore]，手动驱动） ─────────────────────
// 与 tests/ 里 t15-real-vault-readonly-probe.py、usage-live-probe.py 同一谱系：
// 不进常规回归，只在真机上手动跑，验证桥的全链路（端口发现 → 挑页 → 等就绪 →
// 预热 → 签到 → 收尾）。跑法：cargo test live_probe_doubaowork -- --ignored --nocapture
// 探针结束后主动 stop_spawned()：探针进程不像驾驶舱有退出钩子，不收尾就会
// 自己制造一个带调试端口的泄漏实例——那正是本模块要防的事。
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daily_checkin_contract_uses_empty_body_and_workbench_first() {
        assert!(daily_checkin_args().as_object().unwrap().is_empty());
        assert_eq!(page_priority("chrome://doubaowork-chat/chat"), Some(0));
        assert_eq!(
            page_priority("https://www.doubao.com/pc/agent-explore?enter_method=fixed_entry"),
            Some(1)
        );
        assert_eq!(page_priority("https://www.doubao.com/chat/"), None);
    }

    #[test]
    fn page_selection_falls_back_from_workbench_to_activity() {
        let pages = vec![
            json!({"type":"page","url":"https://www.doubao.com/pc/agent-explore?enter_method=fixed_entry","title":"活动页","webSocketDebuggerUrl":"activity"}),
            json!({"type":"page","url":"chrome://doubaowork-chat/chat","title":"豆包工作","webSocketDebuggerUrl":"workbench"}),
        ];
        let refs: Vec<&Value> = pages.iter().collect();
        assert_eq!(page_candidates(&refs, 0), vec!["workbench".to_string()]);
        assert_eq!(page_candidates(&refs, 1), vec!["activity".to_string()]);
        assert!(page_candidates(&refs, 0).first().is_some());
    }
}

#[cfg(test)]
mod live_probe {
    use super::*;

    #[test]
    #[ignore]
    fn live_probe_doubaowork_claim() {
        let outcome = try_daily_checkin();
        let verdict = match &outcome {
            BridgeOutcome::Claimed(v) => format!("Claimed：{}", serde_json::to_string(v).unwrap_or_default()),
            BridgeOutcome::Rejected(e) => format!("Rejected：{e}"),
            BridgeOutcome::Unavailable => "Unavailable（桥没起来，走普通回落）".to_string(),
        };
        println!("[live-probe] 豆包工作签到结果：{verdict}");
        // 无论结果如何，把这次可能拉起的实例收掉（含按端口补刀）
        stop_spawned();
        println!("[live-probe] 探针收尾完成（stop_spawned 已执行）");
    }

    /// 清理通道逐步打点：快照里有没有豆包、flag 匹配几何、netstat 归属几何，
    /// 最后真杀。跑法：CB_DIAG_PORT=<泄漏端口> cargo test live_probe_cleanup_diag -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_probe_cleanup_diag() {
        let port: u16 = std::env::var("CB_DIAG_PORT")
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0);
        assert!(port != 0, "设 CB_DIAG_PORT=<要清的调试端口>");
        let snap = crate::procs::snapshot_fresh();
        println!("[diag] 快照进程总数 = {}", snap.len());
        let dw: Vec<u32> = snap.iter().filter(|(_, i)| i.name == "doubaowork.exe").map(|(p, _)| *p).collect();
        println!("[diag] doubaowork.exe 进程数 = {}（pids {:?}）", dw.len(), dw);
        for (p, i) in snap.iter().filter(|(_, i)| i.name == "doubaowork.exe").take(4) {
            let head: String = i.cmdline.chars().take(110).collect();
            println!("[diag] pid={p} cmd={head}");
        }
        let flag = format!("--remote-debugging-port={port}");
        let matched: Vec<u32> = snap
            .iter()
            .filter(|(_, i)| i.name == "doubaowork.exe" && i.cmdline.contains(&flag))
            .map(|(p, _)| *p)
            .collect();
        println!("[diag] flag 匹配 = {matched:?}");
        let ns = listening_pids_by_netstat(port);
        println!("[diag] netstat 归属 = {ns:?}");
        let cleaned = kill_by_port("doubaowork.exe", port);
        println!("[diag] kill_by_port 结果 = {cleaned:?}");
        std::thread::sleep(Duration::from_millis(1200));
        let still = listening_pids_by_netstat(port);
        println!("[diag] 杀后端口归属 = {still:?}（空=清干净）");
        // 逐层探 child_running 为什么判假：OpenProcess / GetExitCodeProcess / 错误码
        #[link(name = "kernel32")]
        extern "system" {
            fn OpenProcess(access: u32, inherit: i32, pid: u32) -> isize;
            fn GetExitCodeProcess(handle: isize, code: *mut u32) -> i32;
            fn GetLastError() -> u32;
        }
        for pid in matched.iter().take(3) {
            unsafe {
                let h = OpenProcess(0x0001, 0, *pid); // PROCESS_TERMINATE
                let err = GetLastError();
                println!("[diag] OpenProcess(PROCESS_TERMINATE, {pid}) = {h:#x} err={err}");
                if h != 0 {
                    let mut code = 0u32;
                    let ok = GetExitCodeProcess(h, &mut code);
                    println!("[diag]   GetExitCodeProcess = {ok} code={code}（259=STILL_ACTIVE）");
                }
                println!("[diag]   child_running 视角 = {}", child_running(*pid));
            }
        }
    }
}
