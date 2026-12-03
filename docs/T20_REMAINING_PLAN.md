# T20 剩余计划与完成情况

基线：`main`，最近全量 `cargo test --locked` 为 **616 passed / 0 failed / 56 ignored**。

| 项 | 状态 | 完成证据 / 阻塞 |
|---|---|---|
| AgentFind Rust HTTP：search/meta/sessions/session/browse/desktop-feed/open | 已完成 | `agentfind_http.rs`；端点 parity/golden 覆盖 |
| 页面、身份、前端端口切 Rust | 已完成 | `/`、`/api/agentfind`、`agentfind_port` |
| 首扫加载态、状态文件、原子写、ready 回退 | 已完成 | `scan-status.json`、页面 loading、Rust meta/sessions |
| AgentFind 周期扫描 | 已完成 | Rust `start_scan_loop` + 状态发布；生产不启动 Python |
| Linux 锁/`--stop`/SIGTERM | 部分完成 | POSIX 分支模拟测试通过；本机 WSL 无发行版，未实跑 |
| Python scan-only 退出/回收 | 已完成（Rust 侧） | `stop_scan_only`、Tauri `RunEvent::Exit` |
| 全源发现迁 Rust | 已完成 | projects/sessions/*.db 三形态 autodiscover；DSH/Gemini/AStudio 解析器已接 |
| checkin Python 回退 | 已完成 | `checkin::run` 已删除；账号级/产品级 claim 走 Rust |
| S5 删除 `python-embed.zip` / Python 服务 | 已完成 | 已删除 `python-embed.zip`、agenthub payload、usage-runtime 解压与 Python 回退；`agentfind.py` 仅测试 fixture |
| agsync 协调入口 | 阻塞 | PATH/fallback/skill 均缺失；用户已授权隔离 target 直接 cargo，记录于 `docs/T20_ASSESSMENT.md` 与本地 `HANDOFF.md` |

## 可执行结论

- 不再扩展已完成端点的微边界测试。
- 下一步：清理测试 fixture/文档中的历史 Python 说明，并做发布包审计。
- Linux 实跑需在有发行版的 Linux/WSL 环境补一次，当前不阻塞 Windows 主路径。
