# T20 剩余计划与完成情况

基线：`main`，最近全量 `cargo test --locked` 为 **701 passed / 0 failed / 59 ignored**；前端 `npm test` 全部通过（含 `usage-request-monitor`、`plans-panel` 与 `checkin-summary`）。

| 项 | 状态 | 完成证据 / 阻塞 |
|---|---|---|
| AgentFind Rust HTTP：search/meta/sessions/session/browse/desktop-feed/open | 已完成 | `agentfind_http.rs`；端点 parity/golden 覆盖 |
| 页面、身份、前端端口切 Rust | 已完成 | `/`、`/api/agentfind`、`agentfind_port` |
| 首扫加载态、状态文件、原子写、ready 回退 | 已完成 | `scan-status.json`、页面 loading、Rust meta/sessions |
| AgentFind 周期扫描 | 已完成 | Rust `start_scan_loop` + 状态发布；生产不启动 Python |
| Linux 锁/`--stop`/SIGTERM | 部分完成 | POSIX 分支模拟测试通过；本机 WSL 无发行版，未实跑 |
| scan-only 死代码清理 | 已完成 | `start_scan_only`/`stop_scan_only`/SCAN 静态已删除 |
| 全源发现迁 Rust | 已完成 | projects/sessions/*.db 三形态 autodiscover；DSH/Gemini/AStudio 解析器已接 |
| checkin Python 回退 | 已完成 | `checkin::run` 已删除；账号级/产品级 claim 走 Rust |
| S5 删除 `python-embed.zip` / Python 服务 | 已完成 | 已删除 `python-embed.zip`、agenthub payload、usage-runtime 解压与 Python 回退；`agentfind.py` 仅测试 fixture |
| agsync 协调入口 | 已取消 | 项目已移除 agsync 要求；编译、测试、部署直接执行 |
| 首扫磁盘保护 | 已完成 | WAL 限 32 MB、自动 checkpoint、每文件提交；可用空间低于 6 GB 时暂停扫描，扫描中途每 8 文件复查 |
| AgentFind 首次全量扫描 | 已完成（2026-12-08 实测） | 08:01→10:29:26 扫完 18 来源，`ready=true`；索引 941MB→1.04GB、消息 538k→608k；WAL 全程 ≤32MB、完成后归零；6GB 暂停未触发；末轮超时跳过 17 个文件（1 秒/文件预算） |
| 自动发现预算 | 已完成 | 6 秒预算、3 层深度、24 个 DB 候选、80 次嗅探；跳过 SCAN_SKIP 与非 Agent 目录 |
| WorkBuddy 归属 | 已完成 | 登录包 UID + 本机 live UID 双重核对，拒绝跨卡读取本机累计库 |
| 套餐/订阅核心 | 已完成 | 后端、命令、设置页 CRUD、后台同步、临期通知 |
| 套餐上游体验 | 已完成（本批） | 富卡片/进度条/徽标/倒计时/逐包明细、预设回填的编辑弹窗、打开页自动补同步；7 条纯逻辑 + 14 项浏览器检查 |
| 网关请求 monitor | 已完成 | 进程内 active/recent、汇总、清空；本轮补首内容打点与 scope=gateway 小快照 |
| 用量监测整机投影 | 已完成 | 受限字段投影（整机 3000 / 每源 400）、采集轮建帧、IPC 只读缓存；本机冒烟 20 来源 / 9 可读 / 2903 条；UI 整机/网关分档 |

## 2026-12-03 实机验证

- Rust AgentFind sidecar 已实测：`/api/agentfind`、`/api/meta`、`/api/search`、`/` 均正常；`agentfind_port` 曾被误标 `cfg(test)`，已修复。
- 首次索引在 Qoder 大档案上把 WAL 推到约 497 MB，已停止扫描；随后实测旧 WAL 已约 745 MB，已再次停止。新增 6 GB 低空间暂停、每文件提交与 32 MB WAL 上限；实测剩余 4,793 MB 时状态为“磁盘空间不足，已暂停索引”，WAL 保持 745.4 MB 未增长。全量首扫仍等 C 盘有足够余量后验证。
- 额度读取错误不再被 `if let Ok` 吞掉；WorkBuddy 登录包 `.info`/空 `user_id` 身份校验已修复。实机确认 WorkBuddy、TRAE CN、千问办公可读；小浣熊返回真实 401，需重新登录。
- 既有 616 项测试加错误透传回归测试，当前 **619 passed / 0 failed / 56 ignored**。
- 2026-12-03 审查又修：批量额度 entry 必须包单元素数组；豆包账号接口恢复 canonical `/v2/` 并过滤 `account_info_error`；Qoder CN Launcher 纳入内置认领，消除 `auto-qodercn` 重复入口。
- 额度口径确认：WorkBuddy 本地库只给 usage_only；豆包 `800/800` 来自额度汇总，身份接口失败不应把它当额度失败。
- MiniMax 实际积分修复：厂商 `granted_amount/remaining_amount` 是 JSON 字符串（如 `"400.00"`），Rust 用 `as_f64()` 误读为 0；改为统一数字解析后真机读到 14000。另修复 Rust 续期只改 `auth.json` 的 generation、不同步 `auth-state.json` 导致后续误判的问题。

## 上游移植状态（2026-12-07）

已完成批次：

- 扩展管理（`3af238e`）
- WorkBuddy 国际版只提醒（`afb3b41`）
- ChatGPT 订阅截止日（`d74a61b`）
- space 迁移联接（`e3c186d`）
- perks 邀请链接（`b3c605f`）
- 网关请求轻量 monitor（`3805d8c`）
- AStudio 官方池口径（`cf7707d`、`b845eac`）
- AntiGravity ASAR 根版本（`43e784d`）

后续阻塞（截至 2026-12-08）：

- Qoder 按卡授权：上游依赖 `qoder_account`，本地是 `qproxy` 架构；评估后本地已等价覆盖（按卡 profile、`quota_user_id` 串号拒写、一键刷新同路核验），仅剩本地未采用的「默认浏览器设备授权」通道，暂不移植。
- 套餐/订阅：富卡片、预设回填的编辑弹窗、打开页自动同步已补齐；仅剩上游左侧「全部概览」独立页未对齐。
- AgentFind 首扫：已实跑完成（见上表）；新遗留是 1 秒/文件的超时预算导致 17 个大文件长期被跳过。
- Linux POSIX：本机无发行版 WSL，未实跑。

## 可执行结论

- 不再扩展已完成端点的微边界测试。
- 发布包审计已完成（NSIS 构建、sidecar 同目录解包、deploy 实跑均通过）；Linux 实跑需在有发行版的 Linux/WSL 环境补一次。
