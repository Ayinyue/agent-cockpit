# T20 长驻 Python 服务评估：AgentFind 与 QwenWork Bridge

> 目的：在 S5（删除 `python-embed.zip` / `usage-runtime`）前，明确这两个长驻组件是整服务迁 Rust，还是保留独立运行时。
> 本文只做评估，不改代码。

## 结论

1. **AgentFind：建议整服务迁 Rust，作为 S5 的硬前置。**
   - 它使用产品内置 CPython（`usage::bundled_python()`），不是可选系统 Python。
   - 它是产品内建功能，不能简单当作“外部脚本”留下。
   - 代码约 2,224 行、113 KB；依赖以标准库 + SQLite 为主，没有 agenthub 那种厂商加密/签名面，迁移可行，但应单独拆 3 个切片。

2. **QwenWork Bridge：建议保留独立运行时，不计入 `python-embed.zip` 的 S5 删除范围。**
   - 仓库内没有 `bridge.py`；`qwbridge.rs` 只负责凭据、端口、健康检查、启动/停止。
   - 它原本就优先使用系统 Python / `~/.agenthub/venv`，不是 `python-embed.zip` 的运行路径。
   - 没有源码就无法评估“整服务迁 Rust”；当前合理决策是保留独立、可选的外部桥运行时，并在文档/安装说明中明确这一依赖。
   - 若以后要求“零 Python”，需要先把 `bridge.py` 及其 `websockets + cryptography` 依赖纳入仓库，再单独立项。

**S5 已完成**：AgentFind 与 checkin 生产路径已迁 Rust，内置 Python/agenthub payload 已删除；`agentfind.py` 仅保留为测试 fixture。

---

## AgentFind 盘点

### 体量与结构

| 项 | 数据 |
|---|---|
| `src-tauri/scripts/agentfind.py` | 113,192 B / 2,224 行 |
| `src-tauri/scripts/agentfind-page.html` | 47,161 B / 732 行（已独立静态资源） |
| `src-tauri/src/agentfind.rs` | 21,798 B / 485 行（启动器/端口/停止/静态资源） |
| 索引库 | `~/.agentfind/index.sqlite` |
| 默认端口 | 8790（8765 已让给 QwenWork bridge） |

### 现有 Rust 已完成的部分

- 内嵌脚本释放与字节指纹校验；
- 服务启动、端口探测、`running.port` 识别；
- 旧服务停止的原生实现（失败仍可回退 Python `--stop`）；
- 前端 HTML 独立资源化；
- `/api/agentfind` 身份探活由启动器使用。

**未迁的核心仍是 Python 服务本体。**

### Python 服务面

HTTP 端点：

- `GET /api/agentfind`：服务身份（不碰数据库）
- `GET /api/desktop-feed`
- `GET /api/meta`：overview
- `GET /api/sessions`
- `GET /api/search`
- `GET /api/session`
- `GET /api/browse`
- `POST /api/open`：启动本机应用（要求自定义头 + 同源）

数据面：

- SQLite 索引表：`meta` / `file` / `session` / `desktop_signal`
- FTS5 `msg_fts`，`tokenize='trigram'`
- 增量刷新 `refresh()` / 全量 `rebuild()` / 首次扫描
- 多 Agent 解析器，`kind` 至少包括：
  - `claude_jsonl`
  - `codex_jsonl`
  - `opencode_db`
  - `trae_memory`
  - `copilot_db`
- 搜索排序、项目过滤、日期过滤、隐藏自动会话；会话详情与桌面前端 feed
- 可选 `zstandard`（个别源）
- 标准库 HTTP 服务与后台扫描线程
- 打开文件/目录/终端的安全校验

### 迁移评估

**可迁移性：高。**
- 无 agenthub 厂商加密/签名依赖；
- 主要是 SQLite、JSONL/DB 解析、HTTP/JSON；
- Rust 侧已有 `rusqlite`、`tiny_http`、`zstd` 等基础设施；
- 前端已独立，不必重写。

**主要风险：**
1. FTS5 trigram 查询与现有搜索排序必须逐字段一致；
2. 五个来源的扫描/增量签名/去重语义；
3. `/api/desktop-feed` 的 tail 读取与桌面信号；
4. `/api/open` 的启动目标校验与安全边界；
5. 首次索引并发与 WAL/只读打开。

**规模估计：** 2,500–3,500 行 Rust（含测试），拆 3 片：

- **AF-1**：索引库 schema、扫描器、增量 refresh/rebuild、文件签名（最大片）
- **AF-2**：搜索/会话详情/概览/桌面前端 feed，FTS5 查询 golden 对照
- **AF-3**：HTTP 服务、`/api/open`、端口/身份/生命周期接线，删除 Python 服务

AF-2 必须有 Python↔Rust 查询结果 golden；AF-1 必须有合成 fixture 覆盖五类来源和重复扫描。

---

## QwenWork Bridge 盘点

### 现状

- `src-tauri/src/qwbridge.rs`：25,145 B / 623 行。
- Rust 已负责：
  - 凭据读取（`auth-v2.dat` v10 + Local State）
  - 端口选择与冲突检测（8765 / 18765）
  - `/health` 身份校验
  - 启动/停止外部 `bridge.py`
  - 模型清单缓存、视图、一次性反代接线
- `bridge.py` **不在仓库**，也不在本机 `~/.agent-cockpit/qwenwork-bridge`；`bridge_dir()` 找不到时功能直接报“没找到 qwenwork-bridge 目录”。
- `python_exe()` 优先系统 `C:\Python314/313/312`，再退 `~/.agenthub/venv`；没有使用 `usage::bundled_python()`。

### 决策

**保留独立运行时。** 理由：

1. 它不是 `python-embed.zip` 的消费者，删内置运行时不会直接影响它；
2. 仓库没有源码，无法做整服务 Rust 迁移评估；
3. 它依赖 `websockets + cryptography`，与 T20 的 agenthub 适配面不同；
4. 当前产品语义是“可选桥”；找不到目录时如实报错，不影响额度/签到主链路。

**S5 文档必须明确：** QwenWork 的本地桥是独立可选 Python 组件，不承诺随驾驶舱零依赖安装；若要严格零 Python，需要另立 bridge 源码迁 Rust 项目。

---

## S5 前的剩余硬阻塞

除本报告两个组件外，当前仍存在的内置 Python 路径：

1. **`agentfind.rs`** 使用 `usage::bundled_python()` 启动 AgentFind 服务（本报告建议先迁）。
2. `checkin::run` 已删除；账号级与产品级 claim/status 均走 Rust，不再进入 agenthub。
3. **`agenthub.rs` / `usage.rs`** 仍内嵌 `python-embed.zip`、`agenthub.py`、运行时解压逻辑；删除前需清掉 `bundled_python`/`bundled_agenthub` 的全部生产消费者。
4. **测试与打包**：`agentfind.py`、`agenthub.py` 相关的 golden/打包/许可/文档清理。

## 建议的 S5 范围

### 推荐路径（严格零内置 Python）

- **S8-AgentFind**：AF-1 → AF-2 → AF-3，迁完并删 `agentfind.py` 的内嵌运行；
- **S8-Checkin**：删除 `checkin::run` 最后的 Python 回退；
- **S5**：删除 `python-embed.zip`、`usage-runtime`、`bundled_python`/`bundled_agenthub`、内嵌 agenthub 脚本；
- **QwenWork bridge**：保留独立运行时，在安装/功能文档写明可选外部依赖。

### 备选路径（不推荐）

- 保留内置 CPython 只为 AgentFind：等于 S5 目标未达成，`python-embed.zip` 仍无法删除；
- 把 AgentFind 改成可选外部 Python：会丢失开箱即用，且仍需系统 Python，和“零 Python”不一致。

## AF-1/AF-2 落地进度

- 新增 `agentfind_index.rs`：索引库 schema、Parsed 模型、五类来源扫描器
  （claude_jsonl / codex_jsonl / opencode_db / trae_memory / copilot_db）与 `index_parsed` 写入。
- 新增 `discover_sources`：从 home/appdata 的固定目录发现上述五类来源；未识别的新 Agent 留给后续 autodiscover。
- 新增 `refresh`/`rebuild`：文件签名 `mtime秒:size`，签名未变直接跳过、不解析；变更文件重读并删掉
  不再出现的会话；已删除的源文件同时清理 file/session/fts/desktop_signal。
- 新增 `tests/agentfind-index-golden.test.py` 与 fixture：同一组合成源文件分别由 Python 解析器和 Rust
  扫描器处理，逐字段比对 sid/source/label/project/title/时间/messages/models/artifacts/auto/signal。
- fixture 的 `refresh` golden 覆盖：首次 `[5,0,0]`、重复扫描 `[0,0,5]`、改一份 `[0,1,4]`、rebuild `[5,0,0]`。
- 全量回归 619/0/56（第二测试二进制 3/3）。
- `/api/meta` 已接 Rust：DB 计数 + 32 项 registry 映射；Python 代理失败回退。
- `/api/open` 已接 Rust：POST 同源头校验、缺失会话错误与 opener 分发；测试只覆盖拒绝/未知会话，不启动外部程序。
- `/api/desktop-feed` 已接 Rust：活跃 JSONL 尾读、`desktop_signal` 状态机、通知聚合与 recent 列表。
- Python 周期扫描已从 `serve()` 拆为 `scan_worker` + `--scan-only`，并用 `scan.lock` 保证单实例；Rust 启动 scan-only 后立即返回前端端口。
- Linux 边界：`--scan-only` 处理 SIGTERM/SIGINT，`--stop` 用 `ps` + SIGTERM 清理；锁文件写入 PID，Rust 检测到子进程退出后会重启。
- 正常退出由 Tauri `RunEvent::Exit` 调用 `stop_scan_only()` 回收；异常退出由 `scan.lock` 与 `--stop` 兜底。
- Rust 退出回收时同时写回 `ready=false/扫描器已停止`，避免重新打开页面看到旧就绪状态。
- Python 扫描器写 `scan-status.json`，Rust `/api/meta`、`/api/sessions`、`/api/desktop-feed` 读取真实 `ready/progress/last_scan`，避免前端误判已就绪。
- 扫描器停止时原子写回 `ready=false` 与“扫描器已停止”，避免页面继续显示旧就绪状态。
- **已完成**：Rust 周期扫描线程负责 discover/refresh/状态发布；`agentfind.py` 仅保留为测试 fixture，不再进入生产路径。

## AF-3 落地进度（FTS5 查询）

- 新增 `split_terms`：按空白与 ASCII↔中文交界切词，最多 8 个线索。
- 新增 `search`：FTS5 trigram `MATCH`（短词退回 `instr(lower(body))`）、元数据标题/项目/产物命中、
  候选交集、CJK 长串 3 字块回退、source/day/project/project_query/hide_auto 过滤、相关度/时间排序。
- 新增 `tests/agentfind-search-golden.test.py` 与 fixture：同一合成索引上固定 6 组查询，
  Python `search` 与 Rust `search` 逐字段比对结果集、评分、命中数、排序与范围过滤。
- 全量回归 619/0/56。
- snippets 高亮已迁：FTS5 `snippet()`、短词 `make_snippet`、`meta_snippet` 回退与去重；同一份 6 组查询 golden 逐字段比对。
- `/api/search` 路由已接 Rust：`agentfind_http.rs` 解析查询参数并调用 `agentfind_index::search`，返回与 Python 相同的 envelope；真实 HTTP 请求对照同一份 6 组 golden。
- 前端流量已切换：`agentfind_port` 返回 Rust sidecar 端口；Rust 服务 `/` 页面、`/api/agentfind` 身份及全部数据路由，不再启动 Python HTTP。
- 空 q `browse` 与 `fresh=1` 已在 Rust 端点实现；真实 HTTP 请求对照同一份 golden。
- `/api/meta` 已接 Rust：DB 计数 + 32 项 registry 映射；Python 代理失败回退。
- `/api/open` 已接 Rust：POST 同源头校验、缺失会话错误与 opener 分发；测试只覆盖拒绝/未知会话，不启动外部程序。
- `/api/desktop-feed` 已接 Rust：活跃 JSONL 尾读、`desktop_signal` 状态机、通知聚合与 recent 列表。
- Python 周期扫描已从 `serve()` 拆为 `scan_worker` + `--scan-only`，并用 `scan.lock` 保证单实例；Rust 启动 scan-only 后立即返回前端端口。
- Linux 边界：`--scan-only` 处理 SIGTERM/SIGINT，`--stop` 用 `ps` + SIGTERM 清理；锁文件写入 PID，Rust 检测到子进程退出后会重启。
- 正常退出由 Tauri `RunEvent::Exit` 调用 `stop_scan_only()` 回收；异常退出由 `scan.lock` 与 `--stop` 兜底。
- Rust 退出回收时同时写回 `ready=false/扫描器已停止`，避免重新打开页面看到旧就绪状态。
- Python 扫描器写 `scan-status.json`，Rust `/api/meta`、`/api/sessions`、`/api/desktop-feed` 读取真实 `ready/progress/last_scan`，避免前端误判已就绪。
- 扫描器停止时原子写回 `ready=false` 与“扫描器已停止”，避免页面继续显示旧就绪状态。
- **已完成**：Rust 周期扫描线程负责 discover/refresh/状态发布；`agentfind.py` 仅保留为测试 fixture，不再进入生产路径。

## AF-3 阻塞

- AgentFind 生产已不启动 Python；Rust 扫描线程使用全部已迁解析器与 autodiscover。
- S5 内置运行时已删除；生产不再依赖 `python-embed.zip`/`usage-runtime`。

## Linux 验证限制

- 新增 `tests/agentfind-scan-only.test.py`：覆盖停止事件与 `scan.lock` 幂等。
- 本机 WSL 无可用发行版，Linux 未实跑；`fcntl` 分支已用模拟模块覆盖首次获取/抢占失败/PID 写入，Windows 锁已实测。

## 验收口径

- AgentFind Rust 与 Python 在同一索引库上的搜索/会话/概览结果逐字段一致；
- 首次索引、增量索引、坏库/锁库/空源均有明确错误，不崩溃；
- `checkin` 不再能启动 agenthub；
- 全产品回归通过后，再执行 S5 删除；
- QwenWork bridge 缺失时只影响桥功能，不影响驾驶舱启动、额度与签到。
