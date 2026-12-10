# 开发指南

## 环境准备

| 依赖 | 说明 |
|---|---|
| Rust（MSVC 工具链） | 后端编译，edition 2021。安装时选 `x86_64-pc-windows-msvc` |
| VS Build Tools | 需要「使用 C++ 的桌面开发」工作负载 |
| Node.js | Tauri CLI、前端检查与浏览器测试；原生前端本身无打包步骤 |
| WebView2 Runtime | Windows 11 自带；Windows 10 需单独安装 |

先运行 `npm install` 安装开发依赖。本仓库是本地优先的 Rust 重写版，**不使用 agsync**；编译、测试、部署直接执行，但同一时间只允许一轮构建或部署。

## 构建、测试与部署

```powershell
# 前端检查（第一步是 node --check ui/app.js）
npm test

# Rust 单测
$env:CARGO_TARGET_DIR='D:\Codebase\agent-cockpit\src-tauri\target-agent'
cargo test --locked --bin agent-cockpit

# 构建与部署
npm run build
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\deploy.ps1
```

构建用的 `TEMP`/`TMP` 放在仓库内临时目录，避免写满 C 盘；具体值见 `HANDOFF.md`。编译失败时先判断报错是否属于自己改动的文件，与本次改动无关时不要修改别人的文件。

上游的 `agsync` 协作规则只在上游工作区生效；本地不要为了“对齐上游文档”引入协调锁，也不要在 `main` 上直接 `git pull` 上游。

### 部署前两条硬检查

1. **实例竞态**：有多个驾驶舱实例在跑就中止，先关掉多开的。
2. **8788 自托管陷阱**：驾驶舱窗口和 8788 反代是同一个进程。若你当前会话的模型正挂在 8788 上，部署换 exe 就是杀掉自己的模型。确认后再部署。

## 测试

日常测试直接执行，不需要协调入口：

| 检查内容 | 工作目录为项目根时的命令 |
|---|---|
| 前端检查 | `npm test`（包含 `node --check ui/app.js` 与 `tests/*.test.cjs` 等 Node 用例） |
| Rust 单测 | `cargo test --locked --bin agent-cockpit` |
| 隐私扫描回归（对外发布前） | `python tests/privacy-check.test.py` |
| 许可版本匹配回归（对外发布前） | `python tests/license-report.test.py` |
| 网关前端 | 选择 `tests/` 中对应的浏览器用例，需要 `COCKPIT_BROWSER_CHANNEL=msedge` |

包含 `--include-ignored` 的真机测试可能读本机档案或实际发出请求，应先查看用例的副作用；日常构建不用它替代离线单测。

反代模块带端到端单测：起服务 → 空池 502 → 记日志 → 停止释放端口。

`tests/` 下的 Node 用例由 `npm test` 统一执行；`*.browser.test.cjs` 需要单独设置 `COCKPIT_BROWSER_CHANNEL=msedge` 运行。

## 本地调试技巧

### 浏览器里改前端

`ui/index.html` 直接用浏览器打开即可——没有 `window.__TAURI_INTERNALS__` 时会自动 import `ui/mock.js` 挂假数据，不碰真机：

```bash
python -m http.server 8899 --directory ui     # 后台起服务
# 浏览器打开 http://127.0.0.1:8899/index.html
```

> 本机 `http_proxy` 会劫持 `127.0.0.1` 的请求，浏览器和 curl 记得加 `--noproxy '*'`。

`ui/app.js` 顶层的 `const S` 与 `function` 可在 CDP 的 `Runtime.evaluate` 里直接读写，方便临时注入延迟、放大 mock 数据压测列表。

### 无头 Chrome 真渲染

```bash
chrome --headless --remote-debugging-port=9222
# 用 node 走 CDP 协议（node 22 内置 WebSocket）
```

### 真机 WebView2 开 CDP

```bash
set WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=--remote-debugging-port=9222
```

程序装了 single-instance 插件，得先关掉已在跑的实例。

### Rust 工具链不在默认位置时

部分自动化会话的 Git Bash 环境是残缺的（PATH 为空、`LOCALAPPDATA` 未设置、powershell 不在 PATH），跑 `npm run build` / `deploy.ps1` 前先把环境补齐：

```bash
# 下面三处换成你自己机器上的实际位置
export PATH="/c/Windows/System32/WindowsPowerShell/v1.0:<你的 cargo bin>:/usr/bin:/bin:$PATH"
export CARGO_HOME='<你的 CARGO_HOME>'
export RUSTUP_HOME='<你的 RUSTUP_HOME>'
export LOCALAPPDATA="$USERPROFILE/AppData/Local"
```

否则 secrets / authpack 单测会假红、`pre_deploy.ps1` 起不来。

## 发布流程

**仅对外分发时执行以下发布门；本地自用构建直接 `npm run build` 即可。** 下列命令沿用上游发布流程，使用前先确认 `private_build.py`、隐私扫描与导出工具仍适配本仓库的 Rust 构建；不再经过 agsync：

```bash
python tools/privacy_check.py                     # 源码扫描：只报文件/行号/类别，不打印原文
python tests/privacy-check.test.py
python tests/license-report.test.py
python tools/private_build.py build --release     # 路径脱敏构建（对外安装包再核对是否适用）
python tools/privacy_check.py --binary <exe>      # 二进制扫描（UTF-8 / UTF-16）
node node_modules/@tauri-apps/cli/tauri.js bundle --bundles nsis --no-sign --ci
python tools/export_public_source.py <仓库外的目标.zip>
```

安装版隔离验收要验证内置 Python 不依赖外部 Python 或 agenthub，同时保留系统 `powershell.exe`，因为快捷方式、外壳图标和 DPAPI 保管箱会调用它。可把 `PATH` 临时设成 `C:\Windows\System32\WindowsPowerShell\v1.0`，再用独立的 `AGENT_COCKPIT_HOME` 启动安装版；不要清空整个 `PATH`，否则程序会如实报告外壳快捷方式同步失败。

| 工具 | 作用 |
|---|---|
| `privacy_check.py` | 扫邮箱、家目录路径、密钥形态字面量、私钥；规则可配 |
| `private_build.py` | 把编译路径映射成中性目录，减少二进制里的开发者路径 |
| `export_public_source.py` | 生成**无 `.git` 历史**、无本机配置/日志/旧 exe/备份/账号的源码快照 |
| `license_report.py` | 按 Cargo.lock 的精确版本读取本地缓存，生成许可索引；缺失版本如实标未知 |

导出脚本要求输出路径在仓库外，且不能覆盖已有文件——避免把公开发布包误留在工作区。

发行包应同时附带 [LICENSE](../LICENSE)、[THIRD_PARTY_NOTICES.md](../THIRD_PARTY_NOTICES.md)、`docs/third-party/` 中的原许可和实际打包依赖要求的声明。CPython 归档内的 LICENSE 必须保留；zcode-api 等另行安装的非商业组件若进入组合包，不能把整包简单标为 MIT。许可索引只是索引，不代替许可证原文或必要的源码提供信息。

## 发布前的额外人工检查

任何扫描器都无法保证不存在全部个人信息。正式公开前还要人工过一遍：

- 截图、视频、README 里的演示图
- 提交作者信息（姓名 / 邮箱）
- Release 附件
- Issue 与日志里贴过的内容

旧提交里的隐私残留改当前文件删不掉。需要清除历史就得重写历史并强推，这是独立的高风险操作，必须在明确目标后单独处理。**对外分发请用上面的无历史快照或新建干净仓库，不能把原仓库连带 `.git` 打包上传。**

若旧版本曾包含有效凭据，需要在对应服务撤销或轮换——清除源码不能撤回已经下载的副本。

## 多实例与端口

| 端口 | 用途 |
|---|---|
| `8788` | 本地反代（OpenAI 兼容，只绑 127.0.0.1） |
| `8765` | 千问办公本地桥（按需自愈拉起，空闲自退） |
| `8790` | 用户主动开启的手机远控；内置会话索引服务也有自己的默认端口与冲突处理，以当前服务状态为准 |

模型网关与驾驶舱同进程；退出或替换进程会中断该网关连接。普通关窗可只是收进托盘，不等于退出。
