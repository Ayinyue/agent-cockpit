# T20 剩余计划与完成情况

基线：`main`，最近全量 `cargo test --locked` 为 **629 passed / 0 failed / 57 ignored**。

| 项 | 状态 | 完成证据 / 阻塞 |
|---|---|---|
| AgentFind Rust HTTP：search/meta/sessions/session/browse/desktop-feed/open | 已完成 | `agentfind_http.rs`；端点 parity/golden 覆盖 |
| 页面、身份、前端端口切 Rust | 已完成 | `/`、`/api/agentfind`、`agentfind_port` |
| 首扫加载态、状态文件、原子写、ready 回退 | 已完成 | `scan-status.json`、页面 loading、Rust meta/sessions |
| Python 周期扫描从 `serve()` 拆出 | 已完成 | `scan_worker` + `--scan-only` + `scan.lock` |
| Linux 锁/`--stop`/SIGTERM | 部分完成 | POSIX 分支模拟测试通过；本机 WSL 无发行版，未实跑 |
| Python scan-only 退出/回收 | 已完成（Rust 侧） | `stop_scan_only`、Tauri `RunEvent::Exit` |
| 全源发现迁 Rust | 部分完成 | 已补 Qoder/WorkBuddy/千问/CodeBuddy/妙手等 projects 根目录；DSH zstd 与 Gemini/Antigravity SQLite 已迁 Rust；仍阻塞 `astudio_rollout` 与 autodiscover |
| S5 删除 `python-embed.zip` / Python 服务 | 阻塞 | 依赖“全源发现迁 Rust”；当前 Python 仅保留 scan-only |
| agsync 协调入口 | 阻塞 | PATH/fallback/skill 均缺失；用户已授权隔离 target 直接 cargo，记录于 `docs/T20_ASSESSMENT.md` 与本地 `HANDOFF.md` |

## 可执行结论

- 不再扩展已完成端点的微边界测试。
- 下一步必须单独立项：将全源发现与剩余解析器迁 Rust，完成后再执行 S5。
- Linux 实跑需在有发行版的 Linux/WSL 环境补一次，当前不阻塞 Windows 主路径。
