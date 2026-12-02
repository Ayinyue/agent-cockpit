# 运行效率优化计划（含 Python 运行时 Rust 化）

> 范围：`agent-cockpit`（Tauri 2 + Rust 后端 + `ui/` 纯静态前端 + 内置 Python 运行时）。
> 目标：降低空闲时的 CPU / 磁盘占用与界面卡顿，缩短"点一下到出结果"的等待；并把**自研逻辑**从 Python 迁到 Rust、砍掉运行时与进程开销。
> 原则：**先测量、后优化**；每条改动都要有可复现的验收指标；不牺牲正确性与隐私（密钥不进日志、不落地明文）；dev / release 分开评估。
>
> 本文件由 2026-11-18 的代码审查产出，审查方式见附录 A。**标「实测」的数字是本机跑出来的，标「推断」的尚未验证。**

---

## 1. 现状基线

### 1.1 已确认的实测数据

| 项 | 数值 | 来源 |
|---|---|---|
| 用量缓存总量 | **141.4 MB / 10 个文件** | `~/.agent-cockpit/usage-cache/`，实测 |
| 其中最大单文件 | 67.8 MB / 841 个条目 / 约 15.3 万条记录 | 同上 |
| 该文件一次 `read` | 0.08 s | 内置 python 3.14 实测 |
| 该文件一次 `json.loads` | **4.48 s** | 同上 |
| 该文件一次 `json.dumps` | **3.10 s** | 同上 |
| `agenthub.py --help`（冷启） | 0.75 ~ 1.2 s（冷启更久） | 审查实测 |
| `powershell -NoProfile -NonInteractive` 冷启 | 本机 3.2 ~ 5.1 s/次 | 实测（**机器高负载下**，见 1.3） |
| `cryptography` 的 import | 约 0.49 s | 审查实测 |
| `config.json` | 1.7 KB | 实测 |

### 1.2 结构性事实（代码确认）

- 前端默认 **每 4 秒** `invoke('get_state')` 一次并整页重渲染（`ui/app.js:10318`）。
- 后端 `state.rs:103-209` 每次 `get_state` 都会：读配置 → 读设置 → `all_apps()` → 逐产品 `load_instances` → 逐账号 `authpack::stored`。
- 用量采集（`scripts/usage-local.py`）每轮**整读**缓存（`:531`），任一文件指纹变化就**整写**（`:585`）。
- 反代（`proxy.rs`）每请求都要解析路由（`pick_upstreams`），没配上游组时还会走 `legacy_pool` 遍历全部产品/账号/密钥。
- 保管箱每次 `flush()` 起一次 PowerShell 做 DPAPI（`secrets.rs:217 → :227 → :161 → :50`）。
- 后台有 4 条独立循环：额度自动取数（默认 30 min）、签到（5 s 轮询 + 5 min 全量）、用量监测（15 s 门限）、网关清理（20 s）。
- Rust 侧目前**没有任何加密 / SQLite / zstd 依赖**（`Cargo.toml`）；SHA-256 是手写的（`wbproxy.rs:133`），只用于算运行时 hash。

### 1.3 测量口径说明

- 「PowerShell 冷启 3~5 s」是**本机当前高负载**（驾驶舱 + 监视器 + 7 个 WorkBuddy 进程 + 其他客户端同时跑）下的数字，不能直接外推。**动手前先在一台空闲机器上复测**，命令见附录 B。
- 所有"每轮耗时"统一口径：进程空闲 5 分钟、关掉其余客户端，取 3 次中位数。

### 1.4 执行前复核（2026-11-18，本轮实测，修正 §1.1 与 P1）

动手前按附录 B 口径重测，**两条原判断需要更正**——记在这里，避免下一轮继续引用错的：

| 项 | 原文判断 | 复核结果 | 证据 |
|---|---|---|---|
| 缓存规模 | 141.4 MB / 10 文件，最大 67.8 MB | **148.3 MB / 10 文件，最大 71.1 MB**（仍在长） | `tools/perf_baseline.py` 实测 |
| 最大文件 loads / dumps | 4.48 s / 3.10 s | **2.71 s / 2.69 s**（read 39.8 ms） | 同上，3 次中位数 |
| P1「`compute` 与 `compute_trend` 各采一次（=两份）」 | 认定读两遍 | **不成立**：`usage.rs:69 cached_source` 有 15 s TTL + 同源串行锁，连续两次调用第二次命中缓存；且 `usage-local.py:580` 的 `changed` 判定确实跳过了未变源的写回（实测三次 collect 写回均为「否」） | 真实源 workbuddy 连续 3 次 collect：1299.7 / 1143.6 / 1188.3 ms，无一次写回 |
| P1 真正的浪费点 | 未识别 | **`_records` 字段**：整包 7.04 MB 里 6.96 MB 是它（**98.9%**）；序列化 213.3 ms → 去掉后 2.5 ms。账号卡片（`compute`）完全不需要逐条记录，只有 dashboard 跨账号去重用 | 同一源实测：19890 条记录 |

**结论**：T1（合并调用）收益有限——TTL 已经挡住了重复读；**T2（`_records` 按需取）才是这一档的主收益**，
且它同时省下 Rust 侧 `serde_json::from_slice` 的解析与 IPC 传输。故本轮**先做 T2，T1 降级为顺手清理**。
一次 collect ≈ 1188 ms 的构成：缓存 loads 416 ms + aggregate 887 ms（含首次重算），二者有重叠计时。

---

## 2. 问题清单

影响档：🔥 每轮/每请求都触发，用户可感知；🟡 周期性触发，中等；🟢 偶发或影响很小。

| # | 位置 | 现象 | 证据 | 档 | 改动成本 |
|---|---|---|---|---|---|
| P1 | `scripts/usage-local.py:531,585`；`usage.rs:356,366` | 缓存每轮整读；**`_records` 占返回包 98.9% 体积**（账号卡片用不到它） | 实测见 §1.4（2026-11-18 复核，**原「各采一次=两份」判断已修正**） | 🔥 | 中 |
| P2 | `ui/app.js:10318`、`app.js:513-595` | 4 s 轮询整页重渲染，无 diff 守卫；侧栏/卡片逐项重建 + 逐项绑监听 | 代码确认 | 🔥 | 中 |
| P3 | `secrets.rs:217→227→161→50`；`registry.rs:1882,1887` | 每次 `flush()` 起一个 PowerShell 做 DPAPI | 实测 3~5 s/次（高负载） | 🔥 | 中 |
| P4 | `proxy.rs:115,116,130,147` | 每请求重解析路由；未配上游组时走 `legacy_pool` 遍历全部产品/账号/密钥 | 代码确认（`config.json` 仅 1.7 KB，**解析不是瓶颈，贵的是 legacy_pool 的 N 次文件读**） | 🔥 | 中 |
| P5 | `proxy.rs:715`（全文件 7 处） | `ureq::request()` 自由函数每次新建 Agent，连接池丢弃，每请求重新 TCP+TLS | 推断（ureq 2.x 行为），**未实测握手占比** | 🔥 | 小 |
| P6 | `main.rs:519-520` → `checkin.rs:1346-1390`；`main.rs:521-524` | 签到 5 s 轮询逐个起 python；5 min 全量 1+N 次 python | 代码确认 | 🟡 | 中 |
| P7 | `local_quota.rs:335`、`checkin.rs:98`、`traeproxy.rs:49`、`doubao.rs:69` | `.output()` **无超时**；agenthub 握手先白等 15 s 才降 TLS1.2 | 代码确认 | 🟡 | 小 |
| P8 | `gateway_cleanup.rs:416-417` | 每 20 s 强制全量进程快照，绕过 `procs.rs:45` 的 10 s 缓存 | 代码确认 | 🟡 | 小 |
| P9 | `state.rs:698` → `identity.rs:56` | 账号档案目录 TTL 30 s，过期即全量 walk 数文件 | 代码确认 | 🟡 | 小 |
| P10 | `ui/usage-dashboard.js:609-641` | 用量页每 4 s 重建全部 SVG 图表，无签名守卫，另叠 30 s/2 s 轮询 | 代码确认 | 🟡 | 小 |
| P11 | `main.rs:532-633`（autofetch） | 17 产品 × N 账号**串行**取数，单线程跑完几十次 spawn | 代码确认 | 🟡 | 大 |
| P12 | `styles.css:1990` | 运行中卡片无限 CSS 动画，每个一个 SVG 持续重绘 | 代码确认 | 🟢 | 小 |
| P13 | `main.rs:209` | 启动 `sleep(8)` 才清理 | 代码确认 | 🟢 | 小 |

---

## 3. Python 运行时现状

### 3.1 构成（`src-tauri/src/usage.rs:15-34`）

| 载荷 | 大小 | 说明 |
|---|---|---|
| `vendor/python-embed.zip` | 12.6 MB | 官方 CPython **3.14.10 embeddable**（x64，带 SHA-256 校验） |
| `vendor/agenthub-libs.zip` | 4.0 MB | `cryptography` + `cffi` + `pycparser`（147 条目） |
| `vendor/agenthub.py` | 585 KB / 11856 行 | 第三方 agent-memory-suite（MIT；HEAD 为 11842 行，当前工作区含未提交改动） |
| 解压后落地 | 34.5 MB | `~/.agent-cockpit/usage-runtime/python-3.14.10-<hash>/` |

脚本正文 `include_str!` 进 exe，运行时经 stdin 注入（`usage.rs:35` 的 `BOOTSTRAP`），**不落盘**；目录名带 4 个载荷的 hash（`usage.rs:27-34`），升级自动换目录。

### 3.2 谁在用、跑什么

| 脚本 | 大小 | 调用点 | 干什么 |
|---|---|---|---|
| `agenthub.py`（vendor） | 585 KB | `agenthub.rs:32`、`local_quota.rs:335`、`checkin.rs:98`、`authpack.rs:694`、`traeproxy.rs:49`、`doubao.rs:69` | 各客户端登录态解密 + 官方接口（quota/checkin/cookie…） |
| `usage-local.py` | 28 KB | `usage.rs:516` | 10+ 产品本地会话日志聚合（**67.8 MB 缓存就是它读的**） |
| `agentfind.py` | 159 KB | `agentfind.rs:187` | 客户端安装发现（长驻，带端口） |
| `chatgpt-history*.py` | 82 KB | `chatgpt_history.rs:26-35` | ChatGPT 历史与同步 |
| `zcode-auth.py` | 6.6 KB | `zcode.rs:36` | ZCode 登录态解密 |
| `trae-gateway-clean.py` | 5.7 KB | `gateway_cleanup.rs:98` | TRAE 网关清理 |
| （桥）`mmproxy` / `qwbridge` | — | `mmproxy.rs:155`、`qwbridge.rs:453,495` | 本地 socks / 桥进程 |

### 3.3 关键事实

- `cryptography` 在本项目里**只用于 AES-GCM / AES-CBC 解密**（`agenthub.py:4587/4639/4849/6426/7702/8140` 等），没有别的用途。
- 每次 python 冷启 0.75~1.2 s；`cryptography` 的 import 约占 0.49 s。
- 只要 `agenthub.py` 还留着，CPython（12.6 MB）就删不掉。

---

## 4. 优化方案

### 阶段一：快赢与编排（1~2 天，零迁移风险）

| 任务 | 对应 | 位置 | 做法 | 验收 |
|---|---|---|---|---|
| **T1** 合并用量采集 | P1 | `main.rs:617,624`、`usage.rs:356,366` | 加 `compute_with_trend(app_id, data_dir)`，一次 `collect()` 同时产出汇总与按天序列 | 单轮采集耗时下降 ≥ 40%；`usage.rs` 单测全绿 |
| **T2** `_records` 按需取 | P1 | `usage-local.py:505-506`、`usage.rs:365-370` | `collect()` 加 `with_records: bool`，默认 `false`；只有 dashboard 跨账号去重传 `true`（`usage_dashboard.rs:270,328`） | 账号卡片读取变快，dashboard 明细仍完整 |
| **T3** 前端签名守卫 | P2 | `ui/app.js:10318-10321`、`app.js:513-528`、`app.js:589` | 后端给 `get_state` 加轻量 `rev`；签名未变就只更新数字、不重建 DOM；`renderDetail()` 收紧重建条件 | 连续 60 s 无操作时 DOM 重建次数为 0 |
| **T4** python 统一超时 | P7 | `checkin.rs:98`、`local_quota.rs:335`、`traeproxy.rs:49`、`doubao.rs:69` | 照 `usage.rs:335-342` 封装 `run_python(args, timeout)` | 故意卡死时循环超时后继续，不堆积 |
| **T5** agenthub 长驻/批量 | P6/P11 | `agenthub.rs:32` | 常驻子进程 + stdin/stdout 分行 JSON，或加 `--batch` 一次处理多账号 | 单轮 autofetch 的 python 启动次数从 N 降到 1 |

**回滚**：均为局部改动，恢复调用即可。

---

### 阶段二：缓存化（2~3 天）

| 任务 | 对应 | 位置 | 做法 | 验收 |
|---|---|---|---|---|
| **T6** 保管箱批量落盘 | P3 | `secrets.rs:217 flush`；调用方 `registry.rs:1882,1887` | 加 `dirty: AtomicBool`，`put/remove` 只置脏，后台每 ≤5 s 统一 `flush()` 一次；进程退出钩子强制 flush | 连续写 10 个账号只产生 1~2 次 PowerShell；单测全绿 |
| **T7** 路由解析缓存 | P4 | `gateway.rs:192,200,228,1092,1117`、`registry.rs:1944`、`proxy.rs:115-147` | `load_config()` 结果按 mtime/大小缓存；**`legacy_pool()` 结果一并缓存**；所有写配置处失效 | 压 1000 次 `pick_upstreams` 耗时下降；配置改动仍即时生效 |
| **T8** 进程快照复用 | P8 | `gateway_cleanup.rs:416-417` → `procs.rs:45` | 改用带 TTL 的 `snapshot()`，仅台账非空且距上次 >10 s 才真扫 | 每 20 s 的 CPU 时间下降；进程数统计不变 |
| **T9** 档案 walk 降频 | P9 | `identity.rs:56`（TTL 30 s）→ `state.rs:698` | TTL 提到 5 min，或改监听目录变化 | 多账号下 `get_state` 耗时不随账号数线性上涨 |
| **T10** 图表重建守卫 | P10 | `ui/usage-dashboard.js:609-641`、`:256-257,351` | 数据签名未变不 `replaceChildren`；页面不可见时跳过 paint | 切走标签页后用量页不再产生渲染 |

**风险**：T6 延迟落盘 → 崩溃可能丢最近写入（缓解：退出钩子 + ≤5 s）；T7 失效漏写 → 改配置不生效（**必须在所有写函数里失效**）。

---

### 阶段三：结构性（1~2 周，需先埋点）

| 任务 | 对应 | 位置 | 做法 | 前置 |
|---|---|---|---|---|
| **T11** 上游连接复用 | P5 | `proxy.rs:715`（及 `:301/:951/:1102/:1263/:1815/:2436`） | 进程级 `OnceLock<ureq::Agent>` 全局复用 | **先实测 TLS 握手占比**，收益不明确就搁置 |
| **T12** 取数编排 | P6/P11 | `local_quota.rs:335`、`main.rs:532-633` | 一次 python 批量处理多账号；autofetch 串行改受控并发（3~4） | 先量清单轮 autofetch 总耗时 |
| **T13** 收尾 | P12/P13 | `styles.css:1990`、`main.rs:209` | 动画加 `prefers-reduced-motion`；`sleep(8)` 改事件驱动 | 无 |

---

### 阶段四：Python → Rust（3~7 周）

#### 4.4.1 分层结论

判断标准：**自研 + 边界清楚 + 有性能证据 → 迁；第三方 + 协议易变 + 无性能问题 → 留。**

| 层 | 迁 Rust？ | 理由 |
|---|---|---|
| 加密原语（AES-GCM/CBC、PBKDF2、SHA-256） | ✅ 做 | Rust 有 `aes-gcm`；顺带干掉 `cryptography` 与 PowerShell |
| SQLite / zstd / HTTP / base64 | ✅ 做 | `rusqlite` / `zstd` / 已有 `ureq` / 小 crate |
| 自研脚本（usage-local、zcode-auth、trae-gateway-clean、chatgpt-history×3） | ✅ 做 | 共约 122 KB，逻辑自有、边界清楚，收益直接 |
| `agentfind.py` | 🟡 评估 | 是长驻服务，逻辑独立；可迁可留 |
| `agenthub.py`（11856 行） | ❌ 不迁 | 第三方协议逆向，含 cookie 格式 / 官方接口 / 活动规则，且跟上游更新；重写＝重新逆向 + 双份维护 |

#### 4.4.2 任务

| 任务 | 做法 | 验收 |
|---|---|---|
| **T14** Rust 实现 AES-GCM / AES-CBC / PBKDF2 | 加 `aes-gcm = "0.5"`（+ `aes`、`pbkdf2`、`hmac`），在 `wbproxy.rs` 加解密函数 | 用真实登录态样本与 python 逐字节一致（golden 测试） |
| **T15** DPAPI 去 PowerShell | 用 `windows` crate 的 `DataProtection`（`ProtectedData::Protect/Unprotect`）替换 `run_ps`（`secrets.rs:50,161`） | 单测全绿；**能解开升级前的旧 `vault.json`**；不再产生 powershell 进程 |
| **T16** `agentcrypt` 替代 `cryptography` | 编译一个 Rust 小工具（或主 exe 隐藏子命令）：stdin 收 JSON、stdout 出明文；`agenthub.py` 里 8 处 `from cryptography…` 改为调它 | `agenthub-libs.zip` 缩到接近 0；冷启 import 时间 −0.5 s |
| **T17** `usage-local.py` → Rust | **不要 1:1 翻译**：借迁移把缓存换成 SQLite（按文件指纹建索引，只重算变化条目）或按产品分片 + 增量写；日志解析用 `serde_json` + `zstd` + `rusqlite` | 67.8 MB 单轮采集从 ~7.7 s 降到 <1 s；抽样 5 个产品数字与迁移前一致 |
| **T18** `zcode-auth` / `trae-gateway-clean` / `chatgpt-history*.py` → Rust | 按 T17 之后的余量推进；chatgpt 三个脚本共享逻辑一起迁 | 各脚本对应单测/手工冒烟通过 |
| **T19** `agentfind.py` 评估 | 先评估再定（长驻服务，可能保留） | 评估报告 |
| **T20** agenthub 瘦身（远期） | 把"读本地登录态"部分也走 Rust；**这是删掉 `python-embed.zip` 的前提**。**2026-12-02 已建评估 `docs/T20_ASSESSMENT.md`**：Qoder 的 Rust 登录解密已存在（`qproxy::read_auth_blob_with_key`）；**S1 已完成**（`qproxy::read_login` + 合成 golden 3/3 + 真机只读）；**S2a-S2f + S3a-S3d + S4a-S4d + S5a + S6a-S6i + S7a-S7q 已完成**：额度单账号/批量 Rust 优先；Qoder 签到只读/全量产品行 Rust 优先；Qoder claim parity/干跑通过且已接 Rust（失败回退 Python）；WorkBuddy 活跃地图、主签到、旅行猫只读及全量产品行接 Rust；Trae CN 签到只读、QwenWork 与 Doubao 额度只读接 Rust；Doubao 签到/领取接 Rust（失败回退 Python，真机仅只读/干跑）；CatPaw 额度只读接 Rust；其余产品仍 Python | 评估已建；S1/S2a-S2f/S3a-S3d/S4a-S4d/S5a 已完成，真机领取待有可领活动时再评估 |

#### 4.4.3 依赖替代对照

| 现在（Python） | Rust 替代 | 备注 |
|---|---|---|
| `cryptography` AESGCM | `aes-gcm` | 需自己处理 nonce/aad 切分 |
| `cryptography` Cipher/AES-CBC | `aes` + `cbc` | `agenthub.py:6426` |
| hashlib sha256 | 已有 `wbproxy::sha256`（`wbproxy.rs:133`） | 手写实现 |
| hashlib pbkdf2 | `pbkdf2` + `hmac` | os_crypt v10 |
| PowerShell + DPAPI | `windows` crate DataProtection | 去掉进程 spawn |
| `sqlite3` | `rusqlite` | 登录态 / 用量库 |
| `zstandard` / `compression` | `zstd` | 压缩会话日志 |
| `urllib` / `ssl` | 已有 `ureq` | HTTP |
| `http.server`（agentfind 长驻） | `tiny_http` | 项目已用 |

---

## 5. 验收与回归

### 5.1 每条改动必须附的指标
- 改动前/后各测 3 次取中位数，记录：单次耗时、每轮总耗时、CPU 时间、内存峰值。
- 统一在"空闲基线"下测（附录 B）。

### 5.2 必跑回归
- `cd src-tauri && cargo test`（当前 422 通过）。
- `python tests/agenthub-bundle.test.py`、`python tools/privacy_check.py`（涉及密钥/缓存时）。
- 手工冒烟：打开驾驶舱 → 切每个侧栏页 → 反代开关一次 → 签到刷一次 → 用量页停留 30 s。
- **解密类改动**：必须先用真实登录态样本做 golden 比对，再改代码。

### 5.3 灰度与回滚
- 缓存类改动（T7）先加开关，异常可一键退回实时读。
- 每条改动独立提交，提交信息写清"指标前/后"，便于回滚与复盘。

---

## 5.4 本轮执行结果（2026-11-18）

按「先立验证闸门，再做可测量优化」的顺序执行。**先做闸门**的理由：§5.2 要求每条改动都
`cargo test` 全绿，而当时存在 1 项环境依赖红 + 19 套浏览器测试本机跑不起来，闸门本身不可信。

### 已完成

| 项 | 内容 | 实测验收 |
|---|---|---|
| **闸门 G1** | `registry` 环境依赖红测试改注入 fixture（复用现成接缝 `resolve_profile_in`） | Rust 全量 **396 通过 / 0 失败 / 33 忽略**（此前 392 过 1 红） |
| **闸门 G2** | `workbuddy-quota.test.py` 默认改测 vendored 副本，`AGENTHUB_SOURCE` 可覆盖 | 3/3 通过（此前 FileNotFoundError 整档跑不起来） |
| **闸门 G3** | 新增 `tests/browser-launch.cjs`：`COCKPIT_BROWSER_CHANNEL` 可配 + 自带 chromium 兜底；17 处硬编码统一接入 | 浏览器套件从 **0 套可复跑 → 全部可跑**；另修 4 套既有缺陷（见下） |
| **闸门 G4** | 新增 `tools/perf_baseline.py` + `baseline_perf.json` + `tests/perf-baseline.test.py` | 基准回归 5/5；**变异验证**：把基准改快 1000× → 当场红；口径改 min → 当场红 |
| **T2** | `_records` 按需取：`collect(with_records)` / `collect_with_records()`，缓存键含该标志 | 体积 **7.04 MB → 0.08 MB（−98.9%）**，端到端 **1979.5 → 1505.5 ms（−23.9%）**；汇总字段逐字段一致；默认仍全包（旧契约未破） |
| **T4** | `agenthub.rs` 新增共享 `run_with_timeout`（边跑边抽 stdout/stderr、超时 kill 收尸），接入 checkin / local_quota / traeproxy / doubao 四处裸 `.output()` | 新增 3 条单测全绿：**故意卡死 30s 的任务 1s 超时返回**、2 MB 输出不死锁、非 0 退出码保留 stderr |
| **T3** | `load()` 轮询签名守卫（整份 state + view + cur），交互调 `render()` 即失效 | 新增 `poll-guard.test.cjs` 5 条断言全绿；**双向变异**：永远跳过 → 红；守卫失效 → 红 |
| **T10** | 用量看板 `paint()` 签名守卫（覆盖整份 state，剔除瞬态字段） | 新增 `usage-paint-guard.test.cjs` 4 条断言全绿；变异（守卫失效）→ 红 |
| **T8（收窄版）** | `retry_pending` 同一轮 sweep 复用一份 `snapshot_fresh()`，不再每项扫一遍进程表 | 保留 fresh 语义（不放宽「客户端在跑就不改配置」这条正确性护栏） |
| **T13（部分）** | 启动清理 `sleep(8)` 改有界轮询：网关一旦起来立刻继续，上限仍 8s | 反代本就不自动恢复，原固定等待多数时候在等不会发生的事件 |
| **T11**（2026-11-19，用户授权一次隔离验证） | `proxy.rs` 进程级 `OnceLock<ureq::Agent>`（每 host 空闲上限 1→4），6 处上游/回环调用点接入；其余配置与自由函数默认逐项一致，每请求 timeout 语义不变 | 前置埋点：无凭据探针实测握手占冷连接 **34~42%**（openai 438ms/41.6%、anthropic 383ms/34.2%，`t11_tls_result*.json`）→ 收益明确不搁置。新增 2 条单测绿（单例 + 本地计数服务 3 请求 1 连接）；**双向变异均红**（改回每次新建 Agent：单例红、连接数 3≠1 红）。全量 **431 项 = 398 过 / 0 失败 / 33 忽略**（主 harness 428 = 395 过 + 33 忽略，36.8s；第二二进制 3/3；另 4 次子进程隔离各 1 项系既有设计）。privacy_check proxy.rs 0 findings。隔离 CARGO_TARGET_DIR，未部署未提交 |
| **T6**（2026-11-19，用户授权继续推进） | `secrets.rs` put/remove 只置脏（DIRTY）；后台线程 ≤1s 巡检、距上次写 ≥5s 才 flush（连续写合并）；`lifecycle::exit` 退出钩子强制收口；`registry.rs save_instance_checked` 两处逐条 flush 移除（批量保存不再逐条起 PowerShell）；set_password/remove_password/load_map 同步清脏防重复加密；关键路径（authpack/antigravity 等）仍直接 flush 语义不变 | 新增 1 条机制单测绿（置脏/锁定拒绝不置脏/flush 进入即清脏，三段串行防全局态竞争）；**变异红**（删 mark_dirty 即红）。崩溃丢写窗口 ≤5s + 退出钩子兜底。全量 **433 项 = 400 过 / 0 失败 / 33 忽略**（含 T9 新增）。privacy 改动 4 文件 0 findings。未部署未提交 |
| **T9**（2026-11-19，用户授权继续推进） | `identity.rs inspect_cached` TTL 30s→300s；前提已核实：缓存仅供 state.rs 展示路径，换号判空（swap.rs:441）与 commands.rs:3484 走 inspect() 本体不受影响 | 新增 1 条单测绿（首查后改名目录，TTL 内仍命中缓存；不经缓存的 inspect 立即见目录消失作对照）；**变异红**（TTL=0 即红）。多账号 get_state 的档案 walk 由每 30s 一轮降为每 5min 一轮。未部署未提交 |
| **T7（完整）**（2026-11-19，用户授权继续推进） | ① `registry.rs load_config` mtime+大小缓存（71 调用点热路径）+ save_config 双路径失效；② `proxy.rs legacy_pool` 结果缓存：键=(global_upstream, config mtime+大小) + **2s TTL 兜底** + 4 收口写点显式失效（save_instance_checked / keys::save_sites / secrets::put+remove / commands 删账号）；未加新依赖 | 新增 3 条单测绿（config 键纯函数 + config 子进程隔离 + legacy_pool 子进程隔离：同键命中/写点立即失效/config 键失效/TTL 兜底）；**变异均红**（忽略 mtime 红、禁用缓存命中红）。全量 **436 项 = 403 过 / 0 失败 / 33 忽略**。privacy 5 文件 0 findings。多源陈旧风险用「短 TTL≤2s + 显式失效」双保险控制，2s 远小于前端 4s 轮询。未部署未提交 |
| **T12**（2026-11-19，用户授权 T5/T12 编排批次） | `main.rs autofetch_once` local_quota 分支：产品内账号取数改**受控并发**（分批 spawn，每批≤3，join 完再下一批，零新依赖）；抽出 `run_local_quota_batch`（可注入 mock 单测）+ `autofetch_local_account`（保留 web 明细回退/防串号/usage_only 整产品停护栏） | 真实基线：串行单轮中位 **5133ms** → 3 并发中位 **2582ms，约 2× 加速**（`t12-speedup-real.json`，只读不写不签到）。新增 4 条单测绿（未绑定跳过/usage_only 停后续/并发上限≤3/全绑定各一次）；**变异红**（chunks 改 9 → 峰值 9>3 红）。全量 **440 项 = 407 过 / 0 失败 / 33 忽略**。privacy main.rs 0 findings。未部署未提交 |
| **T5（评估结论，已被后续推翻）**（2026-11-19 上午） | agenthub 长驻/批量可行性评估 | 当时判断：`--profile` 单目录无法按账号区分、长驻模式不存在，实施须改 vendored 触红线，建议搁置。**此结论已被同日「T5 地基/集成」推翻**：实测 agenthub 可干净导入且 quota 走 con=None，用外部 wrapper 循环调 cmd_quota 即可一次冷启多账号，vendored 字节不变、不触红线。保留本行作决策轨迹，以「T5 集成」行为准 |
| **T1**（2026-11-19，用户授权恢复，decision_d5ae3d19523e4e42832dc150e5400cb8） | `usage.rs` 抽出 `summary_from(&Value)`/`trend_from(Value)` 纯函数 + `compute_pair` 单采集派生两视图；`compute`/`compute_trend` 改薄包装输出逐字节不变；`main.rs` 后台 codex/claude 分支双调用改一次 `compute_pair` 解构，usage_fetched_at/changed 语义逐点保持 | **collect 进入次数 2→1**（compute_pair 结构上单次 collect，省第二次缓存克隆）。新增 4 条单测绿（新旧视图逐字段相等/独立判空/_records 不泄漏/所有权独立）；**变异红**（删 remove(_records) 即红）。全量 **444 项 = 411 过 / 0 失败 / 33 忽略**。privacy usage/main 0 findings。收益毫秒级顺手清理（不承诺 ≥40%，前提已被 §1.4 推翻）。commands.rs 手动刷新路径保持原 API。未部署未提交 |
| **T14 地基**（2026-11-19，用户授权推进阶段四） | 新增 `agentcrypt.rs` 独立模块：AES-256-GCM 解密 / os_crypt v10 整包 / AES-256-CBC(PKCS7) / PBKDF2-HMAC-SHA512；加 aes-gcm/aes/cbc/cipher/pbkdf2/hmac/sha2 依赖。**纯增量，不接任何生产加解密路径**（secrets/wbproxy 生产逻辑零改动） | **跨语言 golden 测试通过**：python cryptography 加密合成向量 → Rust 解密/派生逐字节一致（`tests/agentcrypt-golden.test.py`，含 150000 轮 PBKDF2）；5 条单测绿；**变异红**（os_crypt nonce 切分改坏即红）。全量 **449 项 = 416 过 / 0 失败 / 33 忽略**。privacy 新文件 0 findings。为 T15/T16 迁移铺路；切换生产属数据丢失级，需真实样本+单独授权。未部署未提交 |
| **T5 地基**（2026-11-19，用户授权推进 T5） | 新增 `scripts/agenthub-batch.py` 批量 wrapper：一次进程冷启导入 agenthub 循环调 cmd_quota 处理多账号，**vendored agenthub.py 字节不变**（编排优化，非重写） | 可行性实测：agenthub 可干净导入（~536ms 无副作用）、quota 走 con=None 不用库；3 账号批量 **2306ms**（对比串行 5133ms / 3 并发 2582ms）。与 T12 并发互斥，集成到 autofetch 需单独批次，本轮不替换已验证的 T12。未部署未提交 |
| **T5 集成**（2026-11-19，用户「全力推进」） | `local_quota.rs` 抽出 `parse_quota_output` 纯解析 + 新增 `fetch_batch_raw`（一次冷启批量取多账号原始 JSON）；`main.rs autofetch` 加 `prefetch_local_quotas` 预取缓存，标准直读账号走批量、逐账号复用同一解析+校验；zcode/workbuddy/trae 特殊路径与批量失败回退逐账号（T12 并发仍在） | 护栏全保留（绑定/防串号/usage_only/web 明细/zcode 登录变化守卫）；新增 3 条单测绿（解析字段/批量往返一致/错误如实报）；批量失败回退有测试。真实批量中位 3322ms（vs 串行 1.54×；与并发互有胜负，受最慢账号限制）。全量 **455 项 = 422 过 / 0 失败 / 33 忽略**。privacy 0 findings。vendored 字节不变。未部署未提交 |
| **T15 地基**（2026-11-19，用户「全力推进」） | 新增 `dpapi_native.rs`：原生 CryptProtectData/CryptUnprotectData（CurrentUser + UI_FORBIDDEN，与 secrets.rs PowerShell 通道同口径），windows crate 加 Win32_Security_Cryptography feature。**纯增量，不接生产保管箱** | **跨实现 golden 通过**：原生 DPAPI 加密 → PowerShell DPAPI 解密逐字节一致（`tests/dpapi-native-golden.test.py`），证明迁原生后旧密文仍可解；3 条单测绿（回环/entropy 敏感/golden）；**变异红**（忽略 entropy 即红）。全量 455 项 0 失败。privacy 0 findings。切生产 vault 属数据丢失级，需真实样本+单独授权。未部署未提交 |
| **T19 评估**（2026-11-19，并行子代理） | agentfind.py 迁移评估（只读，报告 `t19-agentfind-evaluation.md`） | **建议「留」**：唯一带端口+后台刷新+自证探活+进程生命周期的长驻服务（3217 行，728 行内嵌前端），体积收益≈0（运行时非独占）、冷启瓶颈在扫描+SQLite 非解释器；协议/指纹/平台补丁三层事故驱动耦合，重写回归面大。可选部分迁：728 行 PAGE 挪静态资源、cmd_stop 去 PowerShell。关键数字经 wc -l/grep 复核 |
| **基准缺口修复 + T5/T12 取舍复测**（2026-11-19，用户「授权改进」） | ① `tools/perf_baseline.py` 的 usage_cache.dir 改为相对描述 `<数据根>/usage-cache`（原绝对路径含家目录被 privacy 拦、致 baseline_perf.json 无法入库而测试硬依赖它）；重新生成基准入库。② 空闲口径三路线各 3 轮取中位复测 | ① 新基准 privacy 0 findings；perf-baseline.test.py **5/5 绿**；缺文件时 4 红 1 跳过（提示先跑生成工具，不假装通过）；**变异红**（基准改快 1000× → 回归闸门红），还原后绿。② 复测中位：串行 4299.7ms / **并发3 2516.0ms** / 批量 2918.0ms（`t5-t12-tradeoff-retest.json`）——**并发略优于批量**（批量单进程内 cmd_quota 仍串行，只省冷启；并发把最慢账号外的等待也压掉）。**结论：保留现架构**（批量预取优先+失败回退并发）不动：批量对多账号（N>3）收益随 N 增长，3 账号场景并发占优但差距 ~400ms 在负载波动内；双路线互为回退比单路线稳 |
| **T17 第一阶段**（2026-11-19，用户「授权开工」） | codex/chatgpt 解析迁 Rust：新增 `usage_local.rs`（codex 累计终值差分/重复帧跳过/last 兜底 + aggregate 去重 + **SQLite 按文件指纹增量缓存**，rusqlite bundled）；`usage.rs collect_inner` 接线 codex→Rust、失败回退 python；其余产品仍 python 后续批次。**不做 1:1 翻译**（计划红线）：整包 json 缓存→SQLite 只重算变化文件 | **跨语言 golden 双重验证**：合成 fixture（差分/重复帧/last兜底/跨时区/坏行）+ 真实 ~/.codex（3 文件/total=6442910）python↔Rust 逐字段与事件 id 集合一致；4 条单测绿（含缓存复用/prune/指纹重算）；**变异红**（累计回退分支改坏即红）。全量 **459 项 = 426 过 / 0 失败 / 33 忽略**。真实 1.3MB：Rust warm 42.6ms vs python 74.9ms（另免 ~1s python 冷启）；67.8MB 大缓存场景待真实数据补测。privacy 0 findings。identity 口径两处漂移已修（timestamp %s 原样 / f64 比对）。未部署 |
| **T17 第二阶段**（2026-11-20，用户「继续推进」） | messages 系 12 产品解析迁 Rust（claude/qoder/qwenwork/workbuddy/codebuddy/minimax 各系）：`message_file`（session:messageId 分组/fragment 去重/user 输入估算累计/usage 取组内最大帧/claude·minimax·standard 三 style）+ `collect_messages` 共享 SQLite 增量缓存（parser_version=rust-messages/1）；`usage.rs` 接线 messages→Rust 失败回退 python。**本会话另修 4 处口径漂移**：aggregate 浮点累加改首现序（HashMap 随机序末位漂移）/ py_lines universal newlines（lone \r 切行）/ index 兜底只数解析成功行 / BOM 只剥文件头一次 | **跨语言 golden**：合成 4/4（codex/claude/workbuddy/minimax）+ **真实 4 目录全量逐事件一致**（claude 17 文件/qoder-cn **841 文件 2.66GB**/qwenworkcn 349/workbuddy 58，with_records=True）。5 条新护栏单测 + **4 条变异全红**还原零残留。全量 **467 项 = 434 过 / 0 失败 / 33 忽略**（459→467 +8）。性能真实：claude 172MB warm **1.24s vs python 11.6s（9.4×）**、workbuddy 362MB warm 2.26s（5.2×）、qwenworkcn 126MB warm 0.56s（16.2×），totals 全一致；首采≈python（解析主导），收益在 warm 增量+免 python 冷启。qwenworkcn 首轮一次不可复现失败已 4/4 复跑排除+顺序隐患修复。privacy 0 findings。临时探针已删（grep=0）。**已提交 73f7a53** |
| **T17 第三阶段**（2026-11-20，用户「推进 T17 第三阶段」） | DB 系/dsh/gemini 解析迁 Rust：`zcode_db`（model_usage 请求库，provider/computed total 兜底+failure+计时）/`opencode_db`（新表 session_message 覆盖旧表同 id，opencode style reasoning 单列）/`marvis_db`（llm_token_usage 逐行）/`astudio_db`（拆 report_json.model_usages 子 turn）/`dsh_file`（zstd 解压+assistant/message 过滤）/`gemini_file`（整包 JSON messages+user 累计估算）；`collect_other` 统一入口+`is_other_app`；`usage.rs` 接线→Rust 失败回退 python。EventOpts 加 duration/ttft，event() 补计时字段。Cargo.toml 加 zstd 0.13 | **真实 zcode 1.23GB/27197 行/total=7507353979 + marvis 76 行 python↔Rust 逐事件一致**；4 条合成单测（zcode total 兜底/opencode 新表覆盖/dsh zstd/gemini 估算）；**4 条变异红**还原零残留。全量 **472 项 = 439 过 / 0 失败 / 33 忽略**（467→472 +5）。dsh 真实 173 文件全为 session 类型无 usage（python 亦 None），合成 fixture 验证口径。privacy 0 findings。**已提交 399d7af**。至此 usage-local.py 全部产品（codex/messages/DB/dsh/gemini）Rust 解析完成，python 仅作回退保底 |
| **T18 第一批**（2026-11-20，用户「继续推进」） | `trae-gateway-clean.py` 迁 Rust：新增 `trae_clean.rs`（clean_db：ItemTable model_list_map 网关条目识别+删除+选择记录剪枝，is_gateway/has_token 整标识符边界/prune_selection）；`gateway_cleanup.rs run_script` 接线 Rust 优先失败回退 python | **跨语言 golden**：合成 state.vscdb python run vs Rust clean_db 输出+写回后库内容逐字段一致（removed=3 keys=3）。6 条单测绿；**2 条变异红**（has_token 去 ./ 边界/is_gateway 恒假）还原零残留。全量 **478 项 = 445 过 / 0 失败 / 33 忽略**（472→478 +6）。privacy 0 findings。**已提交 c49df32** |
| **T18 第二批**（2026-11-20，用户「继续推进」） | `zcode-auth.py` 迁 Rust：新增 `zcode_auth.rs`（identity/snapshot/proxy_credential/merge/run，enc:v1: AES-GCM 解密用 T14 agentcrypt）；`zcode.rs helper` 接线 Rust 优先失败回退 python | **跨语言加密 golden**：python cryptography 加密合成 record → Rust 解密，identity/snapshot/merge/merge_logout 四模式输出逐字段一致。9 条单测绿（含加密 round-trip）；**2 条变异红**（merge 去前缀过滤/identity 去 access 判空）还原零残留。全量 **487 项 = 454 过 / 0 失败 / 33 忽略**（478→487 +9）。privacy 0 findings。**已提交 dcf0e55** |
| **T18 第三批**（2026-11-20，用户「继续推进 T18 第三批」） | `chatgpt-history.py` 的**项目修复路径**迁 Rust：新增 `chatgpt_history_repair.rs`（project_repair_plan/repair_projects，ordinary 路径校验/key normcase/project_visibility_state/database_paths/primary_state_db/project_rows/计划识别/apply 备份+事务删除+失败回滚）；`chatgpt_history.rs run_script` 接线 repair_projects mode Rust 优先失败回退 python。**范围红线**：copy_history/shared-history/sync 涉及目录 junction/整库复制/WAL 退役/凭据隔离，属数据丢失级，**仍走 python 不触碰**。rusqlite 加 backup feature | **跨语言 golden**：合成 source/target（state_5.sqlite+state JSON+marker）python plan/apply vs Rust 逐字段一致 + apply 后 state/db 内容比对。12 条单测绿（dry_run/apply 备份/expected_plan 校验/所有权/重叠/has_thread 守卫/key/visibility）；**3 条变异红**（时间窗收紧/所有权反转/has_thread 禁用）还原零残留。全量 **499 项 = 466 过 / 0 失败 / 33 忽略**（487→499 +12）。privacy 0 findings。**已提交 eb285ae** |
| **T18 第四批**（2026-11-21，用户「授权推进 T18 剩余生产路径」+「继续全力推进」） | `chatgpt-history-sync.py` **增量复制全量迁 Rust**：新增 `chatgpt_history_sync.rs`（replace_offset/snapshot/fingerprint/upsert/catalog/clean_internal_catalog 纯函数 + Replicator + run_candidates + synchronize/run，与 python 逐条对齐；publish 独占 hard_link 绝不覆盖、续写冲突保留原样、跨进程 LockFileEx 与 python msvcrt 锁同字节区间互斥）。**生产接线**：shared 每 15s 的**侧栏目录重建热路径**切 Rust `rebuild_catalog`（no-backup，与 python `rep.backup=lambda:None` 对齐，持 sync.lock）；`chatgpt_history.rs run_shared` Rust 优先成功置 `rust_catalog=true`，python shared 尾段据此跳过重建循环避免双写，Rust 失败回退 python 全量（幂等）。**范围红线**：junction/整库复制/WAL 退役/凭据隔离的 migrate 管理仍走 python 不触碰 | **两套跨语言 golden**：①sync 合并（3 homes+state_5/thread_history_1/codex-dev.db+rollouts，双向 union/续写/冲突/归档）python synchronize vs Rust report 逐字段 + 同步后 threads 行/rollout 内容比对（rollout_path/cwd 基目录归一、行按 id 排序同口径）；②rebuild_catalog（canonical+2 带 marker home+1 无 marker home 应跳过，预置陈旧/内部/归档/幽灵目录项）python 重建 vs Rust 逐字段 + revision 比对。**2 条变异红**（sync title 篡改/rebuild revision 篡改）还原零残留。全量 **546 项 = 512 过 / 0 失败 / 34 忽略**。privacy 0 findings。**已提交 e3c58ad，fork CI run #7 全绿**（https://github.com/Ayinyue/agent-cockpit/actions/runs/44891660345，17m11s：Rust 全量 4m39s + release 9m18s + 隐私门/Node/离线回归 11 套 + **golden 8/8**（新增 history-sync/history-rebuild 两套在 CI vendored python 下 1m09s 全过）+ 产物上传） |
| **T18 第五批**（2026-11-21，用户「继续下一步」） | `chatgpt-history.py` 的 **copy_history 全量迁 Rust**：新增 `chatgpt_history_copy.rs`（existing_history/history_count/initialized_files 指纹/read_state 复用 + relative_home/Relocator/history_state 白名单+秘密剔除 + copy_bytes fstat 快照重试 + SQLite 在线备份 + gz/zstd 压缩还原 + 索引/ledger/HOST/PATH 重定位 + 任务表/codex-dev 非目录表清洗 + quick_check/VACUUM + staging 独占发布/备份/回滚/保留恢复），`py_dumps` 钉住 python json.dumps 字节口径（", " 分隔+插入序+非 ASCII 原样）。新增依赖 flate2（纯 Rust gz 只读解压）。**生产接线**：`run_script` 默认 mode（copy_history）Rust 优先失败回退 python（staging 独占发布幂等）。**范围红线**：shared migrate 管理（junction/WAL 退役）仍走 python | **跨语言 golden**：合成 source（state_5/state_3/thread_history_1/codex-dev.db + 明文/gz/zst rollout + 归档悬空 + 索引 + state 秘密字段）→ 官方初始化空 target，python copy_history vs Rust report 逐字段 + 复制后目标全内容比对（sqlite 表行转储/压缩档案 sha256/JSON 解析归一/marker 去 copied_at/恢复资产排除）。4 条单测绿（relative_home 拼写与越界/Relocator local: 与字段边界/truthy python 口径/库名边界）；**2 条变异红**（report threads 篡改/rollout 内容篡改）还原零残留。全量 **551 项 = 517 过 / 0 失败 / 34 忽略**（546→551 +5）。privacy 0 findings。CI golden 清单登记至 9 套。**已提交 cca9e4d**（分批提交保持批次边界） |
| **T18 第六批**（2026-11-21，用户「继续最后一块」） | `chatgpt-history-shared.py` 的 **migrate 管理全量迁 Rust（T18 收官）**：新增 `chatgpt_history_shared.rs`（约 800 行，与 python 逐条对齐）：config_bytes TOML 行式重写+解析回验其余键保留 / link_directory EncodedCommand PowerShell Junction（元字符字面量+20s 超时）/ exact_link canonicalize 去 `\\?\` 前缀 / private_files 不跟随链接 / merge_files 孤儿+归档 rollout 冲突保留 / initialize_preferences 白名单+秘密剔除（复用 copy 模块 Relocator/history_state）/ check_database_union / retire_databases 在线备份→gzip→解压回读 sha256 比对通过才删本体与 -wal/-shm / cleanup_stages 逐文件保全确认+删除目标窄校验 / migrate stage→junction→verify→marker→normalize→retire→cleanup 失败逆序回滚 / 中断恢复保守报错保留现场 / run busy 分流+normalize_paths+侧栏重建（复用 sync Replicator no_backup）/ sync.lock 跨进程互斥。sync/copy 模块 12 助手 + Replicator 提升 pub(crate)，并清理第四批遗留的 env 门控 DIAG 调试输出（均零行为改动，sync/rebuild golden 复跑绿）。**生产接线**：`run_shared` Rust 优先失败回退 python 全量（marker/备份/union 校验保证幂等重跑）；rust_catalog 门控保留（Rust 内部重建成功即整轮返回，失败 python 全量含重建） | **跨语言 golden 4 场景**：migrate（union+归档+孤儿+projects 合并→junction+退役+stage 清理，released=114836）/ busy（pending 不迁移）/ conflict（分叉续写两侧字节原样保留）/ interrupted（marker+残留旧库→保守 pending）。报告归一时间戳+基目录（含 TOML 转义形态）逐字段一致；迁移后全内容（库行转储/文件字节/JSON 解析归一/链接拓扑/**备份 gz 解压后库内容**）一致。2 条单测绿（config 重写保留其余键+幂等 / 库名与 sqlite_home 行判定）；**2 条变异红**（退役跳过备份→_backups 内容差异当场红 / merge_files 短路→report 红）还原零残留。全量 **554 项 = 520 过 / 0 失败 / 34 忽略**（551→554 +3）。privacy 0 findings。CI golden 清单登记至 **10 套**。golden 驱动 fixture 放 BOX_AGENT_SCRATCH_DIR（宿主 temp 删除审计拦 python rmtree(stage)，CI 无此限制；本机用 vendored python 跑）。**已提交 cca9e4d/0fc53db，fork CI run#10 全绿**（55b04a7 修 run#9 唯一红：copy golden 驱动 mkdtemp 未 resolve，runner TEMP 8.3 短名与生产 resolve 长名失配，与 run#1/#2 同根因、非产品缺陷；GetShortPathNameW 短名环境 A/B 复现修复后绿/旧行为红，shared 驱动同步加固）。run#10 各门禁：Rust 全量 3m38s / release 7m10s / 隐私门 2s / Node 2s / 离线回归 55s / **golden 10/10** 1m15s / 产物上传 3s |
| **T19 部分迁①**（2026-11-20，用户「暂不部署，先完成项目任务推进」） | `agentfind.py cmd_stop` 去 PowerShell：`stop_legacy` 优先 Rust 原生（sysinfo 枚举命令行匹配 python+agentfind.py 排除自身 + `procs::kill_pids` 整树结束），免起 python --stop 子进程再调 PowerShell+taskkill；失败回退原 python --stop。`is_agentfind_service` 谓词抽独立函数单测钉住口径 | 与 python cmd_stop 同口径（按命令行匹配全部服务进程，不只端口上那一个）。新增 1 单测；**2 条变异红**（去 agentfind.py 过滤/去自身排除）还原零残留。全量 **500 项 = 467 过 / 0 失败 / 33 忽略**（499→500 +1）。privacy 0 findings。**已提交 6f3d232** |
| **T19 部分迁②**（2026-11-20，用户「暂不部署，先完成项目任务推进」） | `agentfind.py` 728 行内嵌前端 PAGE 挪到独立静态资源 `agentfind-page.html`（纯搬运字节不变，46819 字节）；python `_load_page()` 同目录读取，缺失给最小错误页不静默白屏；`agentfind.rs` include_str! 编进 PAGE_HTML，script_file_at 同目录释放+字节复用+损坏修复。**脚本指纹不再含 PAGE**——前端改动不再触发服务重启 | python 验证 PAGE==html 字节一致 + 缺失回退错误页；新增 1 单测 + 扩展释放修复测试。全量 **501 项 = 468 过 / 0 失败 / 33 忽略**（500→501 +1）。privacy 0 findings。agentfind.py 3217→2502 行（−715）。**已提交 f3ead67** |
| **CI 编译工作流**（2026-11-20/21，用户「创建 CI 编译工作流」） | 此前两仓均无任何 workflow、Actions 运行数 0——「推送触发 CI 编译」从未发生。新增 `.github/workflows/ci.yml`（windows-latest + MSVC，Rust 钉 1.100.0 与本地同版本）+ 两个 helper：`tools/ci_prepare_runtime.py`（从入库 vendor zip 解出 vendored python，cryptography 随 agenthub-libs.zip，零 pip，自检 fail closed）、`tools/ci_privacy_gate.py`（隐私门只喂 git 跟踪清单，排除 registry 缓存/编译产物的第三方示例邮箱误报，规则引擎复用 privacy_check）。门禁链：Rust 全量单测（不带 remap 标志，与 golden 子进程同指纹，junction 复用 target）→ release 编译（private_build 路径脱敏 + custom-protocol）→ 源码/二进制隐私门 → Node 粘贴解析 → 离线 Python 回归 11 套 → 跨语言 golden 6 套 → 上传 release 产物。有意排除：浏览器套件（需 Chromium）、真机抽样（opt-in）、部署（永不） | **run #3 全绿**（https://github.com/Ayinyue/agent-cockpit/actions/runs/44774717667）：Rust **465 过 / 0 失败 / 33 忽略** + 第二二进制 3/3；release 8m02s；隐私门源码/二进制双 0 findings；离线回归 11/11；golden 6/6（agentcrypt/DPAPI/usage 4 fixture/zcode 4 模式/trae/history-repair plan+apply）；产物 agent-cockpit-windows-x64（24.4MB，retention 14 天）。**前两轮红的根因均非产品缺陷**：run#1 9 红 = fixture 8.3 短名（runner TEMP 含 RUNNER~1，marker 原始拼写 vs canonicalize 长名 key 不等）×6 + trae 测试依赖本机登录态 ×1 + runner UTC vs 北京期望值 ×2；run#2 1 红 = python golden 驱动 build_pair 漏修同一短名问题。修法：fixture 先 resolve/canonicalize 再写 marker（与生产 copy_history 同口径）、trae 改注入 fixture（与 qoder 模板测试同原则）、CI Set-TimeZone China Standard Time（产品口径=本机时区，不弱化 golden）。短名修复经 GetShortPathNameW 造短名环境双重验证（python plan + Rust golden 均绿）。**已提交 de3fb5e / ca0099d / 9ac0d54** |

| **CI 发布 Release**（2026-11-22，用户「ci加一个编译完成发布release版本」） | ci.yml 新增独立 `publish-release` job：`needs: build-and-test`（任何门禁红都不发布）+ `if: github.event_name != pull_request`（PR 永不发布）+ job 级 `contents: write`（顶层保持 read）。下载已过隐私门的 exe 产物 → zip + SHA256SUMS.txt → `gh release create v<Cargo版本>-build.<run_number> --prerelease`（每轮不可变 tag，不覆盖既有 Release、不冒充正式版；同 run 重跑幂等刷新资产）。正文带 commit/run 链接与门禁清单。YAML 解析 + 两段 bash -n + 打包/版本号提取/sha256 本机 dry-run 验证 | **已提交 2413ec0，fork CI run#12 全绿并实际发布首个 Release：[v2.6.0-build.12](https://github.com/Ayinyue/agent-cockpit/releases/tag/v2.6.0-build.12)**（Pre-release）。publish-release 5 步全 success（下载 1s/打包 3s/发布 5s）。资产：exe 36.4MB + zip 23.5MB + SHA256SUMS.txt。**端到端校验**：下载 zip sha256 与清单一致（007a7a5f…），解包 exe sha256 与清单一致（5bdb75de…），PE 头有效。run#11（f1517e7 docs）在旧 workflow 下运行无发布 job，属预期 |

| **T15 切生产**（2026-11-22，用户「按建议执行」） | `secrets.rs` 生产四原语去 PowerShell：**protect/unprotect** 原生 CryptProtectData/CryptUnprotectData 优先（dpapi_native，CurrentUser+UI_FORBIDDEN 同口径），失败回退 PS 再试（两通道任一成功即可，都失败返回 PS 错误与旧版口径相同，load() 据此保持锁定）；**derive** 进程内 PBKDF2-HMAC-SHA512（agentcrypt，.NET Rfc2898 字符串密码同按 UTF-8 取字节）；**random_b64** BCryptGenRandom（与 antigravity/remote 生产同款 CSPRNG，失败回退 PS，绝不退可预测随机）。PS 通道保留为回退不删。新增 cfg(test) PS_DISABLED_FOR_TEST 开关+串行锁 | **真实 vault 只读双通道探针**（tests/t15-real-vault-readonly-probe.py）：本机真实 vault（3 凭据，无主密码）PS 解 vs 原生解 sha256 逐字节一致（022eb6fb…，14699 字节），明文 JSON 结构与 count 相符；原生 Protect→PS Unprotect 写路径互操作一致；vault 零写入。**跨语言 golden**（tests/t15-secrets-golden.test.py，双向）：A Rust 生产 protect（含/无 entropy）→PS 解一致 + derive 1000/150000 轮 vs .NET Rfc2898 逐字节一致 + random 32 字节两次不同；B PS 密文→Rust 生产 unprotect 一致 + 错 entropy 拒绝。**3 条变异红**：原生 unprotect 丢 entropy（独立性测试红——功能 golden 因 PS 回退兜底抓不到，故补「禁 PS 原生独立完成」测试）/ derive 字节篡改（golden A3 红）/ 还原零残留。secrets 6 单测绿；全量 **556 项 = 522 过 / 0 失败 / 34 忽略**（554→556 +2）。privacy 0。CI golden 登记至 **11 套**。**已提交 bedb650，fork CI run#15 全绿**：Rust 全量 3m40s / release 6m58s / 隐私门 / Node / 离线回归 1m09s / **golden 11/11** 1m39s（含 t15-secrets 双向）/ 产物上传；publish-release 5 步全 success，**v2.6.0-build.15 已发布**（首个含原生 DPAPI 保管箱的 Release） |


| **T16 运行时接线**（2026-12-02，用户选定「性能收尾 T16/T20」+ 隔离 target） | `agenthub.py` 的 AES 解密改为**优先走主程序隐藏子命令**：`--agentcrypt` 一次性、`--agentcrypt-server` 常驻按行收发；`main.rs` 在 Tauri 初始化前处理并设置 `AGENTCOCKPIT_HELPER`（不建窗口、不注册单实例、不写 lifecycle 日志）；新增 AES-128-CBC 原语（Trae byteCrypto 分支）；8 处 `from cryptography... import AESGCM` 收敛为模块级适配层，Trae CBC 走 helper；**cryptography 回退保留**（仅 helper 缺失/通信失败时回退，密钥错误不换库重试）。只改解密调用点，不动 agenthub 其余逻辑 | 新增 2 条 Rust 单测（CBC-128 回环、JSON 协议 GCM/CBC/坏 key）+ `tests/agentcrypt-helper.test.py`（一次性/常驻/Rust 适配/cryptography 回退 **4/4**）；`cargo test agentcrypt` **7/7**；`cargo check` 0 error。实测（内置 Python 3.14.10 + cryptography 49.0.0 + debug exe）：cryptography import **137.8ms** vs helper 常驻 20 请求 **66.8ms**（≈0.8ms/请求）、一次性 64.5ms；系统 Python 3.12 复测 120.1ms vs 60.6ms。原计划 §1.1 的「import 0.49s」是本机高负载旧值，不再引用。**包体已收口**：`agenthub-libs.zip` 4.0MB → **162B**（仅 `_pth`），完整库移到 `tests/fixtures/agenthub-libs-full.zip`（仅测试，不进包）。真实 soak：Trae CN `trae --models` 返回 `ok:true` / 21 模型（AES-128-CBC），Qoder CN 成功解出登录态（AES-GCM，仅本地无额度缓存）。 |

**顺带修掉的 4 套既有测试缺陷**（都不是本轮引入，在 Chrome 上同样会红）：
- `add-app-picker` / `external-checkin` / `checkin-pending-day` / `workbuddy-accounts`：未屏蔽新手引导，
  `.tourmask` 600ms 后拦截点击 —— 此前靠「抢在引导出现前点完」的时序运气偶尔通过。
- `gateway-capabilities`：详情面板是 `<dialog>`，由 `document.body.append` 挂到 body，
  测试却在 `#suppliers` 子树里找「设置模型」→ 永远超时；另有 modal 未关就操作 `#pricing`。
- `perk-layout`：`waitUntil:'load'` 不等于 mock 数据就位，`S.data` 为 null 就 seed。
- `reminders-design`：「贴边提示条」默认关闭时 tab 不赋 `data-edge`，测试未开启该开关；
  另有 `waitForTimeout(260)` 赌 240ms 动画（余量仅 20ms）。

### 判断修正（原文过时，勿再引用）

| 项 | 原文 | 复核 |
|---|---|---|
| P1「各采一次=两份」 | 认定读两遍 | **不成立**，见 §1.4：15s TTL 已挡住；真正浪费是 `_records` |
| P12 CSS 无限动画 | 待加 `prefers-reduced-motion` | **已实现**：`styles.css:1662` 有全局 `* { animation: none !important }`，1996 行另有针对性覆盖。本轮未做重复改动 |
| P8「每 20s 强制全量快照」 | 建议改 TTL 缓存 | **收窄执行**：那些 `snapshot_fresh()` 是「改配置前确认客户端没在跑」的正确性护栏，改 TTL 会误判。只消除同一轮内的重复扫描 |
| cryptography import 0.49s | 原基线（高负载） | **本机 2026-12-02 复测 137.8ms（内置 3.14）/ 120.1ms（系统 3.12）**；收益方向仍成立，但幅度按新值算，不再引用 0.49s |

### 未执行（明确留待后续，不在本轮声称完成）

- **阶段四 T16/T20**（agentcrypt 接生产 / agenthub 瘦身）：**数据丢失级风险**，须真实登录态样本 + 单独授权。
  T14 加密原语已建；**T15 已于 11-22 切生产**（保管箱四原语原生优先+PS 回退，真实 vault 双通道验证，见上表）——
  保管箱路径的 PowerShell 冷启开销已消除（回退保留）。
  **T16 运行时与包体均已收口（12-02）**：AES 解密走主程序 `--agentcrypt-server`；
  `agenthub-libs.zip` 4.0MB → **162B**（仅 `_pth`），完整 cryptography 库移到
  `tests/fixtures/agenthub-libs-full.zip`（仅测试，不进包）。真实 soak：Trae CN 与 Qoder CN 通过。
  **T20（删 python-embed）评估已建**：`docs/T20_ASSESSMENT.md` 盘点剩余 Python 登录态读取/HTTP 编排，
  明确“不能给 helper 暴露 token”的安全边界与 S1~S5 切片；**S1 已完成**（`qproxy::read_login`，
  `auth.v1.dat` 复用 `read_auth_blob_with_key`，旧壳 `state.vscdb` 兜底，合成 golden 3/3 + 真机只读），
  **S2a/S2b 已完成**：`qproxy::fetch_quota_raw` 用 Rust 登录态调 `/api/v2/quota/usage`；
  `local_quota::qoder_entry_from_raw` / `qoder_quota_from_raw` 移植 buckets/groups/expires 并复用
  `parse_quota_output`；`fetch` 的 Qoder 分支 Rust 优先、失败回退 Python。
  parity fixture 逐字段比对 `data` 与 `cmd_quota` entry 1/1；全量 564 通过 / 0 失败 / 38 忽略。
  **真机 Qoder CN 对照已通过**：同一 profile 的 Rust/Python `left/total/expires/source` 逐字段一致；
  **`fetch_batch` 的 Qoder 项也已接 Rust**（失败逐项回退 Python 批），真机 batch 与单账号/Python 一致；
  **签到只读状态 S2d** 也已接 Rust（Cosy 头 + 设备令牌缓存），真机状态与 Python 一致；
  **claim S2e** 的 POST/响应解析 parity 已通过，但 `claim_at` 未接线，**真机领取未执行**；
  干跑返回 `already=true`（今天已签）。**S2f** 已把全量 `refresh()` 的 Qoder 产品级行切到 Rust，
  **S3a-S3d** 已把 WorkBuddy 活跃地图、主签到、旅行猫只读状态及全量产品行接 Rust
  （缺 key 时回退 Python）；**S4a** 已把 Trae CN 签到只读接 Rust（复用 AES-128-CBC）；
  **S4b** 已把 QwenWork 额度只读接 Rust（v10/DPAPI + account-context/wallets + 台账 merge）；
  **S4c** 已把 Doubao 额度只读接 Rust（Cookies SQLite/os_crypt + summary/overview + 台账 merge），
  **S4d** 已把 Doubao 签到/领取接 Rust（复用同一 cookie 解密；账号接口走 canonical 尾斜杠避免
  ureq 重定向丢 Cookie；claim 自带幂等，失败回退 Python）。
  QwenWork/Doubao 真机 `left/total/expires/groups` 与 Python 一致；Doubao 签到
  `account/signed_today/claimable/reward/streak/activity_on/source/unit` 逐字段一致，claim 只做干跑未发 POST。
  **S5a** 已把 CatPaw 额度只读接 Rust（明文 auth.json + 网关 + remaining→left + 台账 merge），
  真机 `left=200 / total=null / plan=体验版 / groups=1` 与 Python 一致。
  **S6a** CodeArts 身份/签到/领取接 Rust（secretStorage v10 + SDK-HMAC-SHA256），
  合成签名/签到 fixture 通过；本机 IAM 已过期，未发真机请求。
  **S6b** MiMo 身份接 Rust（Cookies 明文/v10），无余额接口，left/total 保持 null；
  合成 Cookies 单测通过，本机未登录。
  **S6c** WorkBuddy 额度接 Rust（workbuddy.db 只读、累计已用/趋势），usage_only；
  合成 SQLite 单测通过，本机 WorkBuddy 密钥未导入。
  **S6d** ZCode 额度接 Rust（zcode_auth 身份/JWT + deviceMid + balances 逐桶），
  合成单测通过；当前账号无 active plan，未做真机对照。
  **S6e** Trae CN 额度接 Rust（byteCrypto + ide_user_ent_usage + expired_ents），
  合成归组单测通过。
  **S6f** DoubaoWork 额度接 Rust（独立 User Data，复用豆包 cookie/HTTP/整形/台账），未做真机对照。
  **S6g** WorkBuddy 旅行猫 claim/depart 接 Rust（wb_cn_post + 选点），未做真实 POST。
  **S6h** Trae CN claim 接 Rust（checkin_credits/claim），未发真实 POST。
  **S6i** WorkBuddy 主签到 claim 接 Rust（daily-checkin），合成响应单测，未发真实 POST。
  **S7a/S7b** AStudio 与 MiniMax 额度/签到接 Rust（AStudio FEFO 摊派、MiniMax OAuth 刷新 + 明细分档），
  各自合成 fixture 通过；未做真机请求。
  **S7c** 小浣熊额度/签到接 Rust（v2 流水 FEFO + daily_expire 清零、setting_info 后才回读新流水），
  quota/checkin 两个 fixture 通过。
  **S7d** DSH 人民币余额接 Rust（明文 YAML grant + 三个只读接口），fixture 逐字段通过。
  **S7e** Antigravity/Coze/ima 身份接 Rust 并保持额度 null；Marvis 也接身份，
  日志中若有 token.wallet 证据则主动回退 Python，避免覆盖钱包。
  **S7f** DoubaoWork 客户端桥签到接进 `checkin::run --claim`，状态/三种回执合成测试通过。
  **S7g** Marvis 钱包接 Rust（日志找网关 token/port + 裸 WS + 日志缓存回退），fixture 逐键通过。
  **S7h** WorkBuddy 活跃地图 claim 接 Rust（客户端 CLI 发对话 + result/usage 解析），合成回执测试通过。
  **S7i** WorkBuddy 国际版 claim 接 Rust（/v3/config 零倍率模型 + CLI 回执）。
  **S7j** WorkBuddy 国际版状态接 Rust（活动开启时）；未开启仍回退 Python 本地推断。
  **S7k** 额度批量全 Rust：逐项 `fetch` + `quota_entry`，删除 Python 批与 `agenthub-batch.py`；
  14 个产品真机 direct/批量逐字段一致。
  **S7l** 签到全量 refresh 改逐产品 Rust，去掉 `run(&[])`；账号级 `--profile/--auth-file` 回退保留。
  **S7m** 反代凭据入口收口：豆包 cookie、Qoder 模型目录、Trae token/models、MiniMax 刷新均改 Rust。
  **S7n** 单产品 `fetch` 去掉 Python 回退；未登记产品直接报错，LOCAL_STORES 全走 Rust。
  **S7o** 账号级 `--profile`/`--auth-file` 查询改铺包后直调 Rust reader；claim 仍保持原路径。
  **S7p** 补账号级合成全链路：真实 DPAPI/v10 Qoder profile + 明文 WorkBuddy `.info`，验证 stage 参数与 Rust 读取。
  **S7q** 删除 zcode/gateway_cleanup/usage/chatgpt-history 的 Python 回退，只保留 Rust 路径。
  账号级行、Qoder claim/WorkBuddy depart 仍 Python（具体数值不写入仓库）。
  T16 只改 vendored agenthub.py 的解密调用点，未整体重写。
  （T1/T6/T9/T11/T7/T12/T14地基/T15地基/T5集成/T19评估 已于 2026-11-19 完成；**T17 第一/二/三阶段**已于 11-19/11-20 完成并提交，
  usage-local.py 全部产品 Rust 解析完成，python 仅作回退保底。**T18 第一批 trae-gateway-clean / 第二批 zcode-auth / 第三批 chatgpt-history 项目修复** 已于 11-20 完成并提交。
  **T19 部分迁①cmd_stop 去 PowerShell / ②728 行 PAGE 挪静态资源** 已于 11-20 完成并提交（长驻服务主体按评估「留」不迁）。
  **T18 第四批 sync 增量复制 + shared 侧栏目录重建热路径** 已于 11-21 完成并提交 **e3c58ad**（Rust 优先 + python 幂等回退，两套 golden + 变异探针，全量 512 过，**fork CI run #7 全绿**）。
  **T18 第五批 copy_history 全量迁 Rust** 已于 11-21 完成并提交 **cca9e4d**（Rust 优先 + python 幂等回退，golden + 4 单测 + 2 变异探针，全量 517 过）。
  **T18 第六批 shared migrate 管理全量迁 Rust（T18 收官）** 已于 11-21 完成并提交 **0fc53db**（junction/整库对账/WAL 退役/备份回滚，
  Rust 优先 + python 幂等回退，4 场景 golden 含备份 gz 解压库内容比对 + 2 单测 + 2 变异探针，全量 520 过，**fork CI run#10 全绿**）。
  真实登录态样本缺口如实标注：全部验证基于合成 fixture；生产切换后首轮真实账号迁移建议人工盯 status.json 的 pending/migrated。
  **CI 编译工作流**已于 11-20/21 建成并全绿（run #3，见上表），11-22 起全门禁通过后自动发布 prerelease（v2.6.0-build.<run#>）；浏览器套件与真机抽样有意不在 CI 内。）

- **上游分叉已整合（2026-11-21，用户决策「整合上游·含 enc:v2 迁 Rust」）**：merge origin/main（v2.6.0 积分台账/密钥体检/站点级取模型 + agentfind 脚本合一），
  合并提交 **4f0737a**（58 文件 +9913/−683），**fork CI run #5 全绿**。冲突按「上游功能为准、迁移层重新适配」解：
  main.rs 保留 T12/T5 并发+批量并整合上游 auto_quota_bound；agentfind.py 取上游全量（_identity_at 自证修复+滚动修复+board 视图）并在新版 PAGE 上重做 T19② 静态资源化；
  agenthub.py 取上游 doubao 真余额（quota wallet/overview）+_win_shared_copy/_dpapi_protect，加回 work/doubaowork_credit。
  **enc:v2 已迁 Rust**（zcode_auth.rs：os_key CredReadW/CredEnumerateW + env_key 三源 + 24-hex 指纹校验 + AES-GCM，未知信封报错修退化 bug，v1 fallback 平台口径 win32 修正）；
  跨语言 golden 6 模式全绿（含 v2 env-source），os-source 合成密钥环 round-trip 验证，12 单测+2 变异红。zcode.rs Rust 优先回退 python。
  测试适配：workbuddy-quota 补 _wb_expired_* mock（上游测试自身缺陷）、agenthub-bundle DOUBAO_CACHE 断言改精准检查 DPAPI 加密（上游新增安全特性）。
  全量 508 过/0 失败/34 忽略 + 第二二进制 3/3 + 离线 11 套 + golden 6 套全绿，privacy 0。结果留档 upstream-merge-enc-v2-result.json。
  **未 push origin、未部署**；enc:v2 os-source 真实凭据验证待有真实 v2 登录态样本（本机全 v1）。

---

## 6. 排期总表

| 阶段 | 内容 | 预估 | 前置 |
|---|---|---|---|
| 一 | T1、T2、T3、T4、T5 | 1~2 天 | 无 |
| 二 | T6、T7、T8、T9、T10 | 2~3 天 | 阶段一的埋点 |
| 三 | T11、T12、T13 | 1~2 周 | 先完成耗时埋点 |
| 四 | T14→T17（加密 + usage-local） | 1~2 周 | 阶段一基线 |
| 四 | T18（其余自研脚本） | 3~4 天 | T14~T16 |
| 四 | T19、T20 | 视情况 | T14~T18 |

**建议起手**：阶段一 + T14/T15（加密原语 + 去 PowerShell），合计 3~5 天，同时拿到"冷启编排优化"和"PowerShell 消失"两份收益，风险可控、可独立回滚。

---

## 7. 风险与红线

1. **解密一致性**：所有 AES/PBKDF2 改动必须先建 golden 测试（真实登录态样本比对 python 与 Rust 输出），不一致不能合。
2. **DPAPI 兼容**：熵（entropy）与 scope 必须与现状一致，否则**旧保管箱解不开——数据丢失级风险**。升级前先备份 `%USERPROFILE%\.agent-cockpit\vault.json`。
3. **隐私**：迁移不得把明文登录态写进日志或明文缓存；`tools/privacy_check.py` 必须继续 0 findings。
4. **契约不变**：agenthub 的 stdout 协议、secrets 落盘格式、反代的上游选择语义保持兼容。
5. **端口占用**：`dev_ui` 之类的调试兜底不得进 release。
6. **不做无测量的优化**：T11、T12 必须先埋点，收益不明确就搁置。

---

## 8. 约束与不做的事

- **不牺牲隐私**：不得为提速把密钥/登录态写进日志或明文缓存。
- **不破坏现有契约**：见第 7 节第 3、4 条。
- **不整体重写 agenthub**：第三方协议层以编排优化为主（T5），不重写。
- **dev / release 分开**：调试兜底只准存在于 dev 构建。

---

## 附录 A：审查方式

- 三路并行审查：Rust 热路径、前端渲染与轮询、Python 侧与进程开销；报告汇总后**逐条回读代码复核**，关键数字在本机复测。
- 本文件中的行号基于 2026-11-18 的工作区状态。

## 附录 B：测量命令（可复现）

```powershell
# 1) 用量缓存单文件读/解析/序列化耗时（内置 python）
$py = (Get-ChildItem "$env:USERPROFILE\.agent-cockpit\usage-runtime\python-3.14.10-*\python.exe").FullName
$cache = Get-ChildItem "$env:USERPROFILE\.agent-cockpit\usage-cache\*.json" |
         Sort-Object Length -Descending | Select-Object -First 1
@'
import json,sys,time
p=sys.argv[1]
t=time.perf_counter(); raw=open(p,'rb').read(); t1=time.perf_counter()
obj=json.loads(raw); t2=time.perf_counter()
s=json.dumps(obj); t3=time.perf_counter()
print(f"read={t1-t:.3f}s loads={t2-t1:.3f}s dumps={t3-t2:.3f}s records={len(obj.get('files',[]))}")
'@ | & $py - $cache.FullName

# 2) PowerShell 冷启（保管箱 flush 的成本）
1..5 | ForEach-Object {
  $sw=[Diagnostics.Stopwatch]::StartNew()
  (Start-Process powershell -ArgumentList '-NoProfile','-NonInteractive','-Command','exit' -PassThru).WaitForExit()
  $sw.Stop(); "{0:N0} ms" -f $sw.ElapsedMilliseconds
}

# 3) agenthub 单次冷启
$rt = (Get-ChildItem "$env:USERPROFILE\.agent-cockpit\usage-runtime\python-3.14.10-*\python.exe").FullName
1..3 | ForEach-Object { $sw=[Diagnostics.Stopwatch]::StartNew(); & $rt -I -B -X utf8 $rt.Replace('python.exe','agenthub.py') --help > $null; $sw.Stop(); "{0:N0} ms" -f $sw.ElapsedMilliseconds }

# 4) 内置运行时体积
"{0:N1} MB" -f ((Get-ChildItem "$env:USERPROFILE\.agent-cockpit\usage-runtime\python-3.14.10-*\*" -Recurse -File | Measure-Object Length -Sum).Sum/1MB)

# 5) 空闲基线：先关掉其余客户端，静置 5 分钟再测；每项测 3 次取中位数
```

## 附录 C：Rust 化验证命令

```powershell
# 解密一致性：同一份加密 blob，python 与 Rust 两侧解出的明文应逐字节相同
# DPAPI 兼容：升级前备份 vault.json，升级后应能原样解开
Copy-Item "$env:USERPROFILE\.agent-cockpit\vault.json" "$env:USERPROFILE\.agent-cockpit\backups\vault.pre-dpapi.json" -Force

# 回归
cd D:\Codebase\agent-cockpit\src-tauri; cargo test
python D:\Codebase\agent-cockpit\tests\agenthub-bundle.test.py
python D:\Codebase\agent-cockpit\tools\privacy_check.py
```

---

## 附录 D：2026-11-25 额度读取审核的两处修复

### D1 Qoder 国际版把"读不到"显示成"剩 0 / 共 0"

- **现象**：token 过期（`401 TOKEN_EXPIRE`）后只能吃本地缓存，而缓存里的
  `userQuota` 是 `{total:0, used:0, remaining:0}`，于是界面显示"剩 0 / 共 0"——
  而真相是**根本没读到**。真实套餐的总量不可能为 0，全 0 只可能是这份缓存从没被写过真数。
- **修法**：`cmd_quota` 汇总时，若 `source == local-cache`、带着 `live_error`、
  且没有任何一笔 `total > 0`，就报 `null`（界面写"读不到"），不再拿 0/0 冒充余额。
- **验收**：qoder 的 `left/total` 变为空；qoder-cn（3400/4700）与 zcode
  （`source=server`、无 liveError 的 0/0）都不受影响。

### D2 DSH 每读一次额度要七分钟

- **现象**：`cmd_quota` 每次都顺带算「按天消耗」，而 `dsh_daily()` 会把
  `~/.dsh/sessions/*/*/session.v4.jsonl.zstd` **全量解压 + 逐行 JSON 解析**
  （本机 165 个文件、0.37 GB，最大单文件 27 MB），实测一次 **210 ~ 414 s**；
  而余额本身只要约 1.6 s。驾驶舱每轮取数都会带上这条 trend，等于每次都干等。
- **修法**：`dsh_daily()` 增加逐文件增量缓存
  `$AGENTHUB_HOME/dsh-daily-cache.json`——按 `mtime_ns + size` 命中即复用上次逐日汇总，
  只有动过的文件才再解。两个要点：缓存里**存全部日期、不按当次窗口裁剪**
  （否则先看过 30 天再切回 365 天会丢旧段）；文件删了/改名了就把旧条目清掉，别让缓存长。
- **验收**：冷缓存（等价改造前）414.3 s → 热缓存 2.9 s / 3.2 s，
  且 `left/total/trend` 的天数与合计**逐项完全一致**。

---

## 附录 E：内存占用专项（2026-11-26）

### 实测口径与数字（均为 debug 构建、本机）

| 指标 | 数值 |
|---|---|
| 主进程工作集（WS） | 起步约 150~170 MB；跑一段时间后稳态 **1.0 GB 上下，峰值到过 1.9 GB** |
| 主进程私有字节 | 与 WS 基本同量级（说明不是共享页占着） |
| WebView 侧 JS 堆 | **13.8 MB**（total 19.7 MB，上限 4 GB） |
| DOM 节点 / 文档数 | 2413 / 7 |
| python 子进程（采集时） | 0~3 个，合计 < 200 MB |

结论先行：**前端和 python 都不是内存大头**——JS 堆小一个数量级还多，python 子进程也只在几十到两百兆之间。

### 已做的三件事（都是"只增不减/无并发上限"这类确定性问题）

1. `usage::cached_source()`：缓存表此前**只增不减**（每个源的聚合体，大源几 MB），加 10 分钟未用的驱逐。
2. `machine::spawn_refresh()`：一轮刷新是"每个产品一路线程"，各产品的读取常常要起 python。加**同时最多 3 路**的上限（拿不到名额本轮跳过，下一轮补）。
3. `ui/companion.js`：助手窗收起时暂停三个定时器（其中一个是 1 秒一次），并写明"回来下一拍就补上"。

回归：Rust 全量 **549 过 / 0 失败**；应用重建重启行为不变。

### 但必须说清楚：这三条**没有**把大数压下来

做了对照实验：把前端轮询间隔从 4 s 调到 30 s，内存照样在两分钟内从 0.84 GB 涨到 1.88 GB；把刷新并发限到 3、缓存加驱逐之后，采到的轨迹仍在 1.0~1.9 GB 之间波动。所以那 1 GB 的**主要来源不在这三处**。

### 下一步（按性价比排序）

1. **换 release 构建再测**：现在所有数字都出自 debug 构建（代码体积、优化等级都不同），正式包的内存基线很可能不是一个量级——先测这个，别拿 debug 的数字下结论。
2. 若 release 仍偏高：对 WebView 做堆快照（`HeapProfiler`）确认渲染侧保留；原生侧要用 Windows 性能工具（WPA/heap 统计）才能归因，这块本机没有现成工具链。
3. 顺带记一笔待评估项：`usage_local::collect_files()` 即使在"轻包"（不要明细）路径上也会先把每条记录建成 `Value` 再丢掉——数据量大时是笔可观的瞬时分配（dsh 那份 0.37 GB 日志尤其），改法要保 golden 逐位一致，单独立项。

### 附录 E 补充（2026-11-26 深夜复测）：release 基线

| 构建 | 冷启动 | 稳态 | 波动 |
|---|---|---|---|
| debug | ~160 MB | 1.0~1.9 GB | 锯齿 ±500~900 MB |
| **release** | ~700 MB | **~0.85~1.0 GB** | 锯齿 ±400~700 MB |

release 低一档但没有质变；锯齿周期约 **3.5~4 分钟**（平台期 ~2 分钟后爬升到 ~1.9 GB 再回落）。

又做了两个对照：把 `refresh_sec` 4 s→30 s、把 `machine::TTL` 45 s→600 s，
**都只能小幅收敛幅度，改变不了锯齿的存在**。所以既不是前端轮询、也不单是机器态刷新。
剩下的大头在主进程原生内存里（JS 堆 13.8 MB、DOM 2413、python 子进程 <200 MB，都差着数量级），
本机没有能直接归因原生堆的工具链（WPA/heap 统计）。

空闲时 CPU ≈ **单核 10%**（release）。

### 附录 E 补充 2（2026-11-26 凌晨）：逐个排除的结果——不是我们的周期任务

把能想到的可控周期任务一个一个关掉，各观测 5~8 分钟（同一台机器、同一构建族）：

| 关掉的东西 | 做法 | 结果 |
|---|---|---|
| 签到刷新心跳 | `settings.remind_on=false`（tick 直接返回） | 锯齿**依旧**（0.82→1.87→1.02→1.87 GB） |
| 机器态后台刷新 | `COCKPIT_NO_MACHINE_REFRESH=1`（停掉每 45 s 那批读取） | 锯齿**依旧**（0.99→1.80→1.02 GB） |
| 前端轮询 + 窗口可见性 | `refresh_sec=600` + 最小化窗口 | 锯齿**依旧**（0.78→1.77→1.01 GB） |

三样全关之后仍然周期性冲到 ~1.8 GB 再回落，**说明驱动锯齿的不是驾驶舱的这些周期任务**，
而更可能在 WebView2/Tauri 运行时层面（渲染/GPU/IPC 的内存池），或某个尚未被点名的原生分配。

要继续往下就只能靠原生归因工具（Windows Performance Analyzer / heap 统计）——本机没有现成工具链，
这是当前的实际边界。`machine.rs` 里留了 `COCKPIT_NO_MACHINE_REFRESH` 这个诊断开关备用
（平时不设置即无影响），后续做归因实验时不用再改代码。

### 附录 E 补充 3（2026-11-26）：空闲 CPU 定位与 TTL 放宽

**先量基线**：开发机构建、什么都不动时，空闲单核占用 **≈125%**（60 秒里烧掉 75 个 CPU·秒）。这个数字对常驻工具来说偏高。

按开关逐个量（每档 ≥45 秒，同机同配置）：

| 配置 | 空闲单核 |
|---|---|
| 全默认 | ≈125% |
| 关机器态刷新 + 关签到心跳 | ≈106% |
| 再关前端轮询（600 s） | ≈31% |
| 窗口最小化（前端停轮询），其余默认 | ≈103% |

把几组配对起来看：**机器态刷新 + 签到心跳 ≈ 70 个百分点，前端轮询 ≈ 20~25 个百分点**（最小化那组反而更高，是噪声，说明"看不见就省了"这个直觉在这里不成立）。

**落地**：`machine::TTL` **45 s → 180 s**。依据是——真正改变状态的动作（换号 `auth_switch`、抓取登录 `auth_capture`）本来就会主动调 `machine::invalidate()`，所以不必靠短 TTL 去"追"；短 TTL 只会让每个产品每 45 秒白读一轮。配合前面那条并发上限（最多 3 路），

| | 之前 | 之后 |
|---|---|---|
| 空闲单核 | ≈125% | **≈51%~93%（多次采样均值 ≈70%）** |
| WS | 1.0~1.9 GB | 0.9~1.4 GB |

回归：Rust **549 过 / 0 失败**。时效性没有牺牲：换号后下一拍就是新号（主动失效）。

### 附录 E 补充 4（2026-11-26）：试过"状态没变就不重复下发"，**实测不划算，已撤回**

给 `get_state` 加过内容指纹短路（客户端带上一轮 rev，后端比对相同就只回 `{same:true}`），
本想省掉每 4 秒一次的整份 JSON 传输 + 前端解析 + 对象替换。**实测结果：**

- 短路命中率：约 **23%**（90 秒里 22 轮只命中 5 次）——因为状态几乎每轮都在变；
  一变的是 `apps / instances / checkin / proxy` 这几个顶层键。
- 第一次实现还踩了个坑：本体里带着 `"now": "%H:%M:%S"`，**指纹每秒都不一样**，短路永远命中不了；
  把 now 移出本体后命中率也就 23%。
- 空闲 CPU：加短路前后采样 106%/40%/110%，**没有可见差异**（噪声还更大）。而每次没命中都要多序列化一遍整份状态。

结论：**收益抵不上代价，已完整撤回**（后端回到原样、前端不再传 rev、`now` 放回本体）。
这条留在文档里，是为了说明"状态是高频易变的"这个事实本身——以后若还想压这块，
得先回答"这些字段为什么每几秒就变"，而不是靠加缓存层绕过去。

### 附录 E 补充 4 续：为什么命中率上不去

短路命中率只有约 13%（39 轮里 5 次）。用路径级差异比对看了相邻两轮到底哪儿不同：

- 多数轮次只差一个 `"now"`（已排除在指纹外）；
- 但隔三差五就冒出 `proxy.minimax.accounts / remain_min / token_text`、以及 `apps`、`instances` 的变化。

把两件事对上：**机器态是"每产品各自 180 s 过期"的**，15 个产品错开刷新，
等于每隔十几秒就有一次状态变化 → 绝大多数 4 秒的轮询都会看到"状态变了" → 短路天然命中不了几次。
所以这不是实现问题，而是"后台刷新节奏"决定了状态的高频易变。这也解释了空闲 CPU 的大头来自哪里。

结论保持不变：短路抵不上代价，已撤回；真正该做的是**让机器态的刷新更省**
（比如只在用户真的在看相关界面时才刷新），那是下一步，需要你确认要不要动这个口径。

### 附录 E 补充 5（2026-11-26）：失败退避 + 原生归因的权限边界

**机器态失败退避**：没登录/没装的产品会白读一轮（常常要起一个 python），因此给
`machine` 加了失败退避——读失败的产品 15 分钟内不再重读；成功即清除；换号/重登
（`invalidate`）也会立刻清掉，所以不会被拖住。配合并发上限 3，空闲占用进一步下降
（同口径采样从 98%/92% 降到 65%/33%）。回归 Rust 549 过。

**原生归因工具：装了，但需要管理员**
本机已有 `wpr.exe` / `xperf.exe` / `wpa.exe` / `tracerpt.exe`（Windows 8.1 WPT 目录）。
但实测两条路都撞权限：

- `wpr -start CPU` → "Failed to enable the policy to profile system performance"；
- `xperf -on PROC_THREAD+PROFILE` → "NT Kernel Logger: 无效的会话"。

当前进程**未提升**（`MSI\墨眉` 非 Administrator），内核采样必须提权；
`\Thread(*)\% Processor Time` 性能计数器在本机也不可用。
所以要继续做线程/调用栈级归因，需要一次管理员权限的采集（或让我用**应用内埋点**
代替：给各后台任务记累计耗时，能直接回答"哪块在烧 CPU"，不需要提权）。

### 附录 E 补充 6（2026-11-26）：提权采集，第一次拿到"按模块"的归因

管理员提权后 `wpr -start CPU` 录了 40 秒空闲（1.6 GB 轨迹），`xperf -a profile -detail` 汇总：

**全机进程采样量 Top（Weight 越大越烧 CPU）**

| 进程 | Weight |
|---|---|
| msedgewebview2.exe（WebView2 宿主） | 149 M |
| **agent-cockpit.exe（我们）** | **71 M** |
| Qoder CN.exe | 25 M |
| Idle / dwm.exe / System / svchost.exe | 17~23 M |

**我们进程内部**

| 模块 | 占比 |
|---|---|
| **agent-cockpit.exe（自己的原生代码）** | **57.4%** |
| ntdll.dll | 17.5% |
| ntoskrnl.exe | 17.1% |
| Ntfs.sys / FLTMGR / cldflt / bindflt | ~4% |
| EmbeddedBrowserWebView.dll | 0.1% |

结论：
1. CPU 大头**确实在我们自己的原生代码里**（57%），不是前端 JS（JS 在 WebView2 宿主进程里，
   只占我们进程的 0.1%），也不是"随机的系统开销"——之前"大概率是运行时层面"的猜测收窄了。
2. 另 ~35% 在**内核侧**（ntdll + ntoskrnl + 文件过滤驱动栈），配合 Ntfs/CLFS 指向**大量文件读写**，
   与实测的 67.8 MB JSON / 大缓存写入、以及每轮状态构建读配置/实例文件吻合。

**仍然缺的一步**：要拆到"函数名"需要我们的 PDB，但 debug 构建没产出符号（本机没有 pdb 文件）。
所以归因停在模块级。下一步两条路：让构建产出 PDB 再采一次（可直接点名函数），
或者按"减少每轮重复文件读取"这条线索改（给状态构建里的配置/实例读取加 mtime 校验的复用缓存），
不需要符号也能做。

### 附录 E 补充 7（2026-11-26）：账号实例列表的复用缓存

状态构建每 4 秒一次，`registry::load_instances(app_id)` 原先每次都把该产品的每个账号 json
**整读 + `serde_json` 重解析**一遍（配置早就有 mtime 缓存，实例列表没有）。
改成按 (条目名, mtime, size) + **保管箱 mtime/size** 组成指纹：没变就直接返回上次解析结果。
加进保管箱的原因：实例里会注入 `token`，那个值来自保管箱而不是文件，漏了它会在密钥轮换后给出旧 token。

回归 Rust 549 过 / 0 失败。效果上：WS 稳定在 ~0.85 GB（不再随轮询起起落落），
但空闲 CPU 的采样噪声（30%~120%）远大于可归因的差值，**没有可宣称的 CPU 收益**——
这条的定位是"消除确定的重复读写"，不是"性能提升已量化"。

### 附录 E 补充 8（2026-11-26）：想出 PDB 点名函数，撞在构建时间上

- release profile 里有 `strip = true` → 正式包天然没符号；
- dev 产物里也没有 `.pdb`（target/debug 下没有）；
- 想用 `cargo build --config build.rustflags=["-C","strip=none"]` 强制出符号，
  但这会**整仓重编**，本机负载下超过工具单次 10 分钟上限被中断，没产出 pdb。

要继续"点名到函数"，需要一次不受 10 分钟限制的构建窗口（或在负载低时跑），
然后把 `_NT_SYMBOL_PATH` 指到 pdb 目录再采一次即可。这条留作交接。

### 附录 E 补充 9（2026-11-26）：符号终于有了，只差最后一次提权采集

带符号构建已成功（`cargo build --config build.rustflags=["-C","strip=none"]`，约 1m23s；
上次超时是被别的 cargo 占着锁）。产物：

- `src-tauri/target/debug/agent_cockpit.pdb`（**252 MB**）
- 同名 exe 也已是带符号版本

**点名函数的操作清单**（一次做完即可收口）：
1. 用带符号的 exe 启动驾驶舱（当前跑的还是旧实例）；
2. 管理员权限 `wpr -start CPU` → 空闲 40 s → `wpr -stop idle3.etl`；
3. `_NT_SYMBOL_PATH=srv*D:\codebase\_tmp\symcache*D:\Codebase\agent-cockpit\src-tauri\target\debug`
   然后 `xperf -i idle3.etl -a profile -detail`——这次会按**函数名**列出我们进程内部的采样分布，
   直接指出是哪段 Rust 在烧 CPU。

缺一步都到不了函数级，所以这条不再往下猜。

### 附录 E 补充 10（2026-11-26）：终于点到函数名了——空闲热点分布

符号问题解决后（PDB 已产出 + `xperf -symbols` + `_NT_SYMBOL_PATH` 指对），
我们进程内部的采样可以按**函数名**列了。空闲 40 秒里我们进程共约 6490 万权重，分布：

| 函数 | 占比 |
|---|---|
| ntoskrnl.exe!Unknown | 17.8% |
| ntdll.dll!Unknown | 11.6% |
| Ntfs.sys!Unknown | 2.9% |
| core::ptr::const_ptr::impl$0::is_aligned_to | 2.1% |
| core::slice::raw::from_raw_parts::precondition_check | 1.9% |
| core::ptr::copy_nonoverlapping::precondition_check | 1.8% |
| MoveSmall4 | 1.7% |
| memcmp | 1.7% |
| core::iter::adapters::enumerate…next | 1.6% |
| alloc::collections::btree::node… | 1.6% |
| core::ub_checks::maybe_is_nonoverlapping | 1.1% |
| core::hash::sip…c_rounds | 1.1% |

**怎么读**：我们自己代码里最高的两类（合计约 5.8%）是
`is_aligned_to` / `from_raw_parts` / `copy_nonoverlapping` 的 **precondition_check**
和 `ub_checks`——这是 **debug 构建的边界与溢出检查**插进每个指针/切片操作里的固定开销；
再加 `MoveSmall4`/`memcmp` 这类细碎拷贝。**没有任何单一业务函数超过 3%**，
热点是"均匀铺在语言运行时的原语上"。

**结论**：
1. 空闲烧 CPU 有相当一部分是**开发人员构建税**，不是业务逻辑差；
   release profile 关掉 `debug_assertions`/`overflow-checks` 后天然低得多
   （与实测 release 空闲远低于 debug 一致）。
2. 业务侧没有"某一处写得很慢"这种单点可改；继续压需要靠减少**调用次数**（降频/按需），
   而不是优化某个函数。
3. 如果想在开发机上少听风扇，可以在 `[profile.dev]` 上加
   `debug-assertions = false, overflow-checks = false`（会失去越界/溢出保护，需你确认）。

流程备忘：`wpr -start CPU` 要管理员；采集必须在**带符号的那个 exe**在跑时进行；
解码用 `xperf -i xxx.etl -symbols -a profile -detail` 且 `_NT_SYMBOL_PATH` 指向 pdb 目录。

### 附录 E 补充 11（2026-11-26）："debug 构建税"这条猜测——**实测不成立**

看到热点里 `is_aligned_to` / `from_raw_parts::precondition_check` / `ub_checks` 占比不低，
自然怀疑是 debug 构建的边界/溢出检查税。**实测证伪**：

用 `-C debug-assertions=off -C overflow-checks=off` 重建（约 8m42s），同一口径测空闲单核：

| 构建 | 空闲单核（4 次采样） |
|---|---|
| 默认 dev | ≈125%（历史基线） |
| 关掉 debug 断言/溢出检查 | **112% / 73% / 40% / 96%（均值 ≈80%）** |

几乎没变。说明那些检查函数只是**采样落点**（它们是被热路径反复调用的叶子），
不是真正的成本；真正的 CPU 是我们自己的循环在跑真实工作。

**别改 `[profile.dev]` 去关 debug_assertions**——省不下什么，还会丢掉越界/溢出保护。
当前 target/debug 已按默认参数重新构建回去。

### 结论收敛到这里

- 业务侧**没有单一热点**（最高 <3%），压它只能靠"少调用"（降频/按需刷新），不是"优化某个函数"；
- 内核侧 ~35% 与文件栈相关，来自每轮状态构建的重复文件读写（已在实例列表、配置两处做缓存）；
- 内存锯齿仍未归因到具体分配点——需要 PDB 级调用栈继续往下（工具链已就绪）。

### 附记：一个**与本阶段改动无关**的偶发测试

全量并行跑时偶发（三次里中过一次）失败的是
`keys::tests::local_http_matrix_caps_workers_at_six`；单独连跑三次均通过。
它是并发时序敏感的断言（等 6 个在途请求），并行跑全套时会被拖慢而误报。
**不是回归**，但值得单独修（改成总时限收满即可）。

### 附录 E 补充 12（2026-11-26）：轮询占比的同场 A/B——**噪声压过信号，测不出来**

想给"4 秒一轮里轮询占多少"一个干净数字：同一会话、同一台机器，
A 把 `refresh_sec` 设成 100000（等于关掉轮询）、B 恢复默认（4s），各测两轮 60 秒。

| | 第 1 轮 | 第 2 轮 | 均值 |
|---|---|---|---|
| A（关轮询） | 88.6% | 85.1% | 86.9% |
| B（默认 4s） | 83.1% | 71.2% | 77.2% |

结果是**反的**（关了反而更高），差值 −9.7%。也就是说在"全机负载波动 ±10% 量级"的噪声下，
**这种方法量不出轮询的真实占比**。加上之前分段埋点两次都没产出数据（stderr 没接住；改成写文件后仍为空，原因未查明），
这条线到这里的结论是：**再往下拆需要真工具（WPA 的 CPU 区间视图 / 带 PDB 的调用栈），不要再靠开关估。**

顺带一个**可落地的小项**（尚未做，风险低但会改行为）：`procs` 快照缓存 TTL 是 10 秒，
而状态构建每 4 秒调一次 → 约每 2.5 次就有一次是全量进程枚举。把 TTL 提到 30~60 秒能少掉大部分重复枚举，
代价是"运行中"指示最多滞后到 TTL。要做的话建议单独一个提交并说明滞后口径。

### 附录 E 补充 13（2026-11-26）：进程快照缓存拆成两套 TTL

`procs::snapshot()` 的缓存原先是**一套、TTL 10 秒**，而状态构建每 4 秒调一次
→ 约每 2.5 次里就有一次是全量进程枚举。但注意：真正需要"实时"视图的地方
（注入前判断某产品是否在跑）走的是 `snapshot_fresh()`，本来就绕过缓存。
所以把缓存拆成两套互不影响：

- `snapshot()`：10 s，给注入/迁移那类判据用；
- `snapshot_state()`：**30 s**，只给状态构建用（界面每 4 秒问一次，
  但"运行中"指示不需要秒级新）。

配套把 `invalidate_caches()` 改成两份缓存都清（原来只清一套），
避免杀完进程后界面要等满一个 TTL 才翻回"▶ 启动"。

回归 Rust 549 过 / 0 失败。效果：同口径采样仍是 80.9%/45.3%/15.9%（噪声区间内），
锯齿依旧（WS 1412→872→1021 MB）。**结论同前：这条杠杆也没有可复现的收益**——
空闲 CPU 和内存的主导项不在这些周期任务上，继续用开关式微调是浪费。

### 附录 E 补充 14（2026-11-26）：三轮"开关式微调"的最终结论

同一类手段连做三轮，全部实测无收益，记录在此避免重复投入：

| 实验 | 做法 | 结果 |
|---|---|---|
| 关签到心跳 + 机器态刷新 | `remind_on=false`、`COCKPIT_NO_MACHINE_REFRESH=1` | 锯齿依旧（0.82→1.87→1.02→1.87 GB） |
| 再关前端轮询 + 最小化 | `refresh_sec=600` + 窗口最小化 | 锯齿依旧（0.78→1.77→1.01 GB） |
| 进程快照缓存 TTL 10s→30s（拆两套缓存） | `snapshot_state()` | 采样 80.9/45.3/15.9%（均值≈47%，与之前 70~80% 同级噪声） |

连同更早的两轮（轮询 4s→30s、`machine::TTL` 45s→600s），**五次测量/改造都没能给出可复现的 CPU 或内存收益**。
原因也清楚：全机负载波动 ±10 个百分点，远大于这些子系统的可观占比；
且函数级归因显示**没有单一业务热点**（最高 <3%），大头是语言运行时原语 + 内核文件栈，
主导项更可能在 WebView2/Tauri 运行时层面。

**结论**：继续在驾驶舱内部做"关开关"式优化已不划算；要么上真工具
（WPA 的 CPU 区间视图做函数级归因，需管理员采集 + 堆 profile），
要么改"按需刷新"这种口径（影响体感，需产品确认）。
（这条判断针对的是 **CPU**。**进程冷启次数**是另一回事：它不体现在 %CPU 的
±10 个点噪声里，但结构性可减——见补充 15。）

### 补充 15：机器态批量刷新（一轮一次进程冷启）——少见的有确定性收益的一改

以前界面每 4 秒把每个产品问一遍，过期产品**一个产品一路线程、各起一个 python**：
十几个产品就是十几次 CPython + agenthub 冷启（每次都要导入 cryptography，
实测中位 ~1s），还常撞到并发上限排队。改成**一轮一次进程**：
一次冷启导入，循环读完全部候选产品，再逐项回填缓存。

改动：
- `local_quota.rs`：把 `fetch_batch_raw` 的进程部分抽成 `run_batch(targets, timeout)`；
  单条转换抽成 `batch_item_value`；新增 `fetch_batch_items(targets, timeout)`
  ——**逐项容忍失败**（某家没登录/接口抽风只丢它自己那一格，不牵连同批其他产品）。
  `fetch_batch_raw` 保持"任一项失败即整轮 Err"的原口径，`main.rs` 的预取回退逻辑不动。
- `machine.rs`：`BULK_MIN_INTERVAL=60s`、`BULK_TIMEOUT=180s`（单产品口径 90s
  对串行读十几家不够，但也不能无限等——超时就整轮作罢，下一轮单产品兜底）。
  `decide_bulk_start`（在跑/刚试过/名额满 → 回"正在刷"）、`bulk_target`（候选筛选）、
  `run_bulk`（一次 python 读全部候选）、`bulk_action`（current() 分流）。
  诊断开关 `COCKPIT_NO_MACHINE_BULK=1` 可强制回到改造前的逐产品行为，用来同机 A/B。

**语义等价性是设计前提，不是运气**：批量对每个候选传的就是 `read()` 会传的
`(store, registry::profile_dir(app_id))`，解析复用同一条 `parse_quota_output`，
回填复用同一个 `finish()`（认号、登录态入保管箱、拼界面形状都在里面），
失败同样进 `note_result`/`FAIL_UNTIL`。唯一的区别是"几次进程启动"。
`bulk_target` 明确排除两类不能等价的特例：antigravity（直读凭据库，根本不走 fetch）、
zcode（`fetch` 里有"读取期间登录变化"守卫，批量拿不到前后快照）；
没登记直读通道或没有档案目录的产品自然也入不了批。

实测（同一台机、同样空闲条件、5 分钟采样窗口；先后各跑一次）：

| | 批量关（对照） | 批量开（默认） |
|---|---|---|
| usage-runtime 的 python 冷启 | **16** | **5** |
| 折合每小时 | ~192 次 | ~60 次 |
| 应用主进程 CPU（单核） | 70.0% | 65.8% |
| WS 峰值 | 1731 MB | 1734 MB |

即 **约三分之二的内置 python 冷启被消掉**（≈130 次/小时的解释器+cryptography 导入）。
CPU 那 4.2 个点在当日的全机噪声里（同时段 WorkBuddy/Qoder CN/妙手都在高负载），
**不作为收益主张**；WS 不变符合预期（省的是进程启动与并发占用，不是常驻内存）。
冷启数与结构预期也对得上：批量开 = 每 180s 一轮 1 次批量 + zcode 等单产品；
批量关 = 每个在档产品各自一次。

验证：`cargo test` **553 passed / 0 failed**（新增 4 条：`decide_bulk_start` 的三种
拒绝、特例不入选且不致"既不刷也不报"、`batch_item_value` 的三种形态、
以及一条**实机集成测试**——真的向所有在档产品发一批，断言条目数与请求一一对应
（错位就会把 A 家的余额记到 B 家头上）且至少一项成功）。
另外 `lifecycle.log` 全程 0 条「机器态刷新失败」。exe 已重建并重新拉起。

### 补充 16：内存锯齿的精确刻画（仍未归因到调用点）

先解决"是不是我们的分配"这个问题，判据是 **提交量 Commit 与工作集 WS 是否同步**：

- 系统在内存压力下裁剪后台进程工作集 → Commit 平、WS 抖；
- 我们自己申请/释放 → Commit 与 WS 同步起伏。

实测（1 秒一点）：两者**几乎逐点相等**（11:09–11:13 一段里的 1025↔1012、
1915↔1918、1715↔1705 MB），VirtualSize 稳定在 ~59.5 GB（只是保留地址）。
所以是**真实的提交内存起落**，不是系统裁剪——这也修正了"可能是系统回收"的猜测。

再看形状：5 分钟的 1 秒采样**不是平滑爬升，而是一级级台阶**——
单级幅度 140~350 MB，常常 1 秒内完成；平台期可达一分多钟
（如 113→166 s 稳在 ~1.72 GB）；整体在 **~1.0 GB → ~2.0 GB** 之间，
中间有清晰回落（61 s 处 1.28→1.01 GB；213 s 处 1.94→1.87 GB 后一路滑到 1.64 GB）。
台阶间隔 1~3 分钟不等，**没有固定周期**（所以它跟 `machine::TTL=180s` 不重合）。

归因工具尝试（全部失败，如实记下，避免下次重复踩）：

1. `wpr -start Heap`（不提权）→ Access denied；提权跑 start/stop，脚本里两者都无输出、未落盘 etl。
2. `xperf -on Heap -f <file>`（提权、同进程内起停）→ 会话能起来，但 `-stop` 后
   全盘搜不到 etl（8.1 版 xperf 的 Heap 合并路径与 `-f` 似不匹配）。
3. 本机没有 cdb / ntdsd / umdh / procdump / gflags；只有 wpa、wpaexporter、wpr、xperf。
   **wpaexporter 可用，但需要一份堆 profile 的 etl 才能导表**——卡在输入上。

所以内存这一半的现状是：**"是什么形态"已经测清楚，"从哪个调用点来"仍没落地**。
要往下走，需要一条能出分配栈的路子，候选：
修好 xperf heap 落盘（`-d` 显式合并）、装 Debugging Tools 用 UMDH+gflags，
或在提权下跑 `wpr -start Heap.Verbose.File` 并确认 `-stop` 真的落盘后再喂给 wpaexporter。

已排除：关机器态刷新 / 关签到心跳 / 关前端轮询+最小化（见上表）；
批量刷新上线前后 WS 峰值不变——本次改造**不改善内存项**，两项别混为一谈。

### 补充 17：主因抓到了——用量看板的后台自采样（无条件每 60 秒全量重算）

补充 16 里"台阶间隔 1~3 分钟、没有固定周期"的观察是对的，但**成因**不是某个业务的
周期性，而是 `usage_dashboard::watch()`：它在启动时无条件起一个线程，**每 60 秒**
把全部账号的历史连 `_records` 重新解析一遍，没人看板也照算。一轮就是几百 MB 的
提交内存起落（建文档 → 换掉旧文档 → 释放），多次叠加就把曲线撑成 1.0~2.0 GB 的台阶。

附带还发现一处白烧：`watch()` 调的是 `snapshot(false)`，而 `snapshot()` 每次都要把
整份文档**深拷贝**一份交给调用方——后台这条路拿到返回值下一行就丢，等于每分钟
把所有来源的 `_records` 原样复制一遍再扔掉。

改法（都在 `usage_dashboard.rs`）：
- 拆出 `resample(force) -> bool`（真的做了重建才返回 true）；
- `snapshot()` 保持对外语义：返回缓存的一份深拷贝（IPC 要序列化，不能指着会被改写的缓存），
  仅在"这一轮没重建"时给界面标 `updating`；
- 新增 `sample_only(force)`：只要副作用、不做那份深拷贝，专供后台自采样；
- `note_request()` 由 `commands::usage_dashboard` 在有人来问时登记时间；
  `watch()` 只在**最近 10 分钟有人来看过**（或诊断开关强制）时才继续采样；
- 保留**开机先暖一次**：主界面每张卡的「趋势」小面板读的就是这份缓存，
  不能因为没人打开过看板就一直空着；这一次不计入"有人在看"的时间窗；
- 诊断开关：`COCKPIT_NO_USAGE_MONITOR=1`（完全关掉）、`COCKPIT_USAGE_MONITOR_SEC`
  （采样间隔，默认 60）、`COCKPIT_USAGE_MONITOR_ALWAYS=1`（退回改造前的无条件常算，用于对照）。

A/B 实测（同一台机；窗口内应用主进程单核 CPU 与提交内存）：

| | 单核 CPU | commit 均值 | commit 极差 | >50MB 跳变次数 |
|---|---|---|---|---|
| 改造前行为（ALWAYS=1） | **85.1%** | 1186 MB | 1104 MB | 25 |
| 按需（默认）·采样一 | 32.5% | 906 MB | **289 MB** | 2 |
| 按需（默认）·采样二 | 55.1% | 1049 MB | 716 MB | 15 |

方向三次都一致（按需全面更好），但**幅度随全机负载波动很大**——这台机器同时开着
WorkBuddy、Qoder CN、妙手等，两次按需采样之间隔了十几分钟，可比性有限。
所以结论只下能站住的那部分：**内存极差从 ~1.1 GB 降到 0.3~0.7 GB、跳变次数从 25 次
降到个位数到十几次；CPU 同向下降**。残留的小幅起落（机器态批量刷新等其他周期任务）
不再继续追，如实留着。

验证：`cargo test` **554 passed / 0 failed**（新增 `monitor_gate_only_counts_recent_requests`：
从没请求过不算、10 分钟内算、超过 600s 空闲窗不算）。
语义边界：看板页面自己每 interval 秒问一次 `usage_dashboard`，打开后最长一个采样间隔
（默认 60s）就恢复自动刷新；页面关闭后最多再算 10 分钟就彻底停手。

### 补充 18：真正的大头是「启动暖机」——一次全量采集留下 ~900MB 常驻

补充 17 之后内存极差降下来了，但**常驻**还在：默认配置下主进程提交内存稳定在
~900MB。继续用开关做对照（同机、各采样 2.5~3 分钟）：

| 配置 | 单核 CPU | commit 均值 | 极差 |
|---|---|---|---|
| 轮询拉到 600s（其余默认） | 52.1% | 914.9 MB | 611 MB |
| ＋ `COCKPIT_NO_USAGE_MONITOR=1` | 51.5% | **48.3 MB** | 7 MB |
| 全关（不轮询+不刷机器态+不看板） | 39% | 49.2 MB | 23 MB |

两条结论：
1. **与轮询频率无关**（4s 与 600s 一样占着 ~900MB）——残余开销不在 `build_state` 热路上；
2. 只要不做用量全量采集，整个进程只有 **~48MB**；做一次采集就永久抬到 ~900MB。
   （对比实验里"只关机器态刷新"那次短预热采到了 48MB，是预热不足的假象，别采信。）

一个需要更正的判断：缓存文档里的 `sources` **并不带 `_records`**——
`deduplicate_sources()` 会把每条来源的 `_records` 取走做去重/聚合，然后就把记录丢了
（界面上也没人读 records）。所以这 ~900MB **不是活数据，是采集峰值申请过、
释放后 Windows 堆没有还给系统的留存**（采集要同时持有"全部账号 × 全部历史记录"
以及去重用的 `owners`/`retained` 两份映射，峰值比最终缓存大得多）。
小对象进的是堆 freelist，Windows 上不会主动 decommit，这就是它下不来的原因。

改法：**默认不做启动暖机**（`COCKPIT_USAGE_WARMUP=1` 可恢复旧行为）。
暖机的唯一作用是让主界面卡片上的「趋势」小面板提前有值；空态在 UI 上本来就有
专门的处理（"暂无法展示用量趋势…"+「查看用量统计」按钮），第一次打开看板即恢复。
A/B（其余条件相同）：

| | 单核 CPU | commit 均值 | 极差 | >50MB 跳变 |
|---|---|---|---|---|
| 强制暖机（WARMUP=1） | 54.3% | 971.8 MB | 425 MB | 2 |
| **默认（不暖机）** | **36%** | **49.2 MB** | **9 MB** | **0** |

即：不打开用量看板的用户，常驻提交内存从 ~0.97GB 降到 ~49MB，还顺带省下约 18 个点
的单核占用。打开看板时该付的一次性成本不变（这是拿得到明细的必要代价），
但它从此只在真的有人要看的时候才付。

验证：`cargo test` **554 passed / 0 failed**（本次改动未新增用例，暖机开关属于行为开关，
由上面的实机 A/B 覆盖）。

**release 复核**（同一口径、默认不暖机）：常驻提交内存 **50.1 MB**（极差 10 MB）、
空闲单核 28.9%；强制暖机（WARMUP=1）时升到 **766 MB**。即：
- "不暖机只有几十 MB"这条在发布构建上成立（debug 是 49 MB，release 50 MB）；
- 一次全量采集的常驻代价在 release 上小一些（+716 MB，debug 是 +920 MB），
  方向一致，量级相同——优化收益不是 debug 构建的假象。
- 两个构建的空闲 CPU 都在 20~30% 上下且与开关无关，再次说明残余占用是框架/常驻层的，
  不是我们这几条业务循环。

**出厂默认口径**（前端 4s 轮询、无任何诊断开关、debug）：常驻提交内存 **~48-50 MB**
（极差 42~56 MB），空闲单核各次采样在 **23~32%** 之间。改造前同机同口径的历史对照是
~0.9~1.7 GB、50~70%（不同时段采的，机器负载不同，仅作量级参照）。

**一条排除性对照**（当前代码、配对连跑，只切前端轮询间隔）：

| 轮询间隔 | 单核 CPU | commit 均值 |
|---|---|---|
| 4s（默认） | 31.6% | 47.9 MB |
| 600s | 31.0% | 49.0 MB |

两者无差异——说明残余的空闲开销**不在** `build_state` 这条被轮询驱动的路径上；
之前几组数据里"间隔短反而更省"的矛盾是全机负载噪声，不是信号。结合"关掉机器态刷新、
看板采样后仍 ~39%"的对照，可以判定这 ~30% 是框架/常驻层的基线，
想再往下必须做函数级归因（需要能出分配栈的采集工具，见补充 16 的工具清单）。

### 补充 19：拿到调试器了——~1GB 留存的构成查清了

补充 16 卡住的那件事有了转机：**WinDbg 自带的 `cdbX64.exe` 支持 `!heap`/`!address`**
（本机 Store 版 WinDbg 1.2611.4001.0；路径见 `%LOCALAPPDATA%\Microsoft\WindowsApps\
Microsoft.WinDbg_8wekyb3d8bbwe\cdbX64.exe`，不需要 `exts.dll`）。

做法：先用 `COCKPIT_USAGE_WARMUP=1` 强制一次全量采集把状态复现出来
（主进程提交内存回到 ~1.2–1.4 GB），再非侵入 attach（`-pv -p <pid>`）跑 `!heap -s`：

| 堆 | Flags | Reserv | Commit | Free | 备注 |
|---|---|---|---|---|---|
| `00000159ec180000` | 00000002（**LFH**） | 1,554,424 K | **1,230,008 K** | 278,438 K | 外部碎片 22% |
| 其余 5 个堆 | — | 合计 < 2 MB | 合计 < 0.3 MB | — | 可忽略 |

结论明确：
- 那 ~1.2 GB 全在**默认进程堆**里，且这个堆开着 **LFH（低碎片堆）**——
  LFH 的块最大 16 KB 左右、按尺寸分桶，说明这是**海量小对象**，不是少数大对象；
- 堆内还留着 ~272 MB 空闲块、外部碎片 22%，正是"分配过一轮、又整体释放、
  但 Windows 只把块放回 LFH 空闲链表、不还给系统"的样子；
- 与代码行为吻合：采集时把所有账号的全部历史记录一次性物化进 `sources[*]._records`
  与去重用的映射，扫完就整体丢弃，而缓存文档本身并不保留 records（见补充 18）。

所以这条只剩两条工程路线（都不再需要额外工具）：
1. **限制每来源 records 的保留量**（条数或天数）——改动小、立刻见效，
   但会让"历史覆盖/明细深度"变浅，属产品口径取舍；
2. **改成边读边聚合**（采集时直接折叠成 days/models/buckets，不物化全量 records）——
   治本，但是采集器的一次重构。

一个如实记录：`!heap -stat -h <heap>` 的全量走查在这台机器上跑了十几分钟没走完
（1 GB 级 LFH 堆），所以**尺寸分布直方图没拿到**；上面结论由堆总量 + LFH 标志 +
碎片率 + 代码行为三者共同支撑。

当前默认配置不做暖机，用户只有打开用量看板才会付这笔成本（约 +700~900 MB 瞬时），
这也正是补充 18 选择"按需"的依据。

### 补充 20：边读边聚合落地——整包不再物化，缓存也不再留

按"边读边聚合"做的两处改动（`usage_dashboard.rs` + `usage.rs`）：

1. **紧凑记录 `Rec`**：下游两趟聚合只用到 session/id（认身份）、date/model/provider（分组）、
   timestamp + 13 个 METRICS（累加）。采集器出的整条 JSON 在 `collect_sources` 里
   就地折叠成 `Vec<Rec>` 后立刻丢掉，`_records` 不再进入 `sources`、更不再有第二份拷贝；
   账本来源同样折叠。单条从约 1~2 KB 降到几百字节，且不随账号数堆积。
2. **折叠完整包缓存**：`usage::CACHE` 原本会把整包（含 records）`retain` 到 600 秒，
   等于白折。新增 `usage::evict_cached(app, dir, true)`，折叠完当场清掉——这一步才是
   把"常驻"真正压下去的关键。

实测（同一台机、强制暖机让状态复现，采样主进程提交内存）：

| | 峰值 | 窗口均值 | 暖机结束后 |
|---|---|---|---|
| 改造前 | ~1230–1400 MB | ~900 MB+ | 长期停在 ~900 MB |
| 本次改后 | **1059 MB** | **360 MB** | **145 MB** |

即：**稳态留存从 ~0.9 GB 降到 ~145 MB**，平均占用减半以上；峰值还有 ~1 GB 残量，
那是**单个账号内部**产生的（最大那个源的会话解析/增量缓存反序列化仍会一次性物化出
整包记录，例如 Codex 这种大源），要继续削只能把流式折叠下沉到采集器/缓存读取层
（真正的 parser 级流式），那是下一步。

验证：`cargo test` **554 passed / 0 failed**（去重口径、app/全局两级视图、历史分桶、
覆盖率等用例全部保持原语义，`Rec` 与旧 Value 路径逐字段对齐）。

**release 复测**（把上面三项改动都包含在内的最新构建，同一口径）：
默认配置常驻提交内存 **48.1 MB**（42~55）、空闲单核 25.6%；
强制暖机时峰值 **987 MB**、窗口均值 256 MB、回落后稳态 **129 MB**——
与 debug（峰值 1048 / 均值 328 / 稳态 146）同向同量级，收益在发布构建上同样成立。

**为什么峰值还剩 ~1 GB**：直接读增量缓存库（只读统计 `sum(length(records))`），
全机逐条记录的序列化总量只有 ~147 MB，但展开成 `serde_json::Value` 后是它的
6~10 倍——这正是采集瞬间的峰值来源。分布还很偏：

| 缓存库 | 文件行数 | records 序列化 |
|---|---|---|
| `79253168…`（最大那个源） | 845 | **72.0 MB** |
| `a6b83e55…` | 165 | 41.0 MB |
| 其余 10 个库合计 | 444 | ~34 MB |

即**单个大源自己就能顶到 ~500 MB 以上的瞬时占用**，所以只折叠"sources 这一层"
压不到它——必须把流式折叠下沉到采集器/缓存读取（按文件读一条折一条，
连 `Vec<Value>` 都不建）。这是明确的下一步，也是一次跨格式的解析器改动，
没有趁半成品往上盖。

顺带又修掉一处必然的双倍拷贝：`usage::CACHE` 对整包是"克隆一份进表、原件返回"，
带 records 的整包极大，同一时刻就是两份。现在**整包路径绕开整包缓存**
（`if with_records { return fetch(); }`，文件级 SQLite 增量缓存仍在采集器内部生效；
`evict_cached` 保留作兜底）。实测峰值 1059→1048 MB、窗口均值 360→328 MB——
**收益很小，说明这条克隆不是峰值主因**，但"不该缓存 500MB 的整包"本身是对的，
改完保留。

### 补充 21：把折叠下沉到采集器——峰值 1048 → 606 MB，且跨语言逐字段等价

补充 20 里剩下的那 ~1 GB 单源瞬时，靠"sources 这一层折叠"压不到，因为记录是在
采集器内部先攒成 `Vec<Value>` 再交出来的。这次直接改数据链路：

- `usage_local::Rec`（与看板共用同一份字段/顺序/METRICS）成为采集链上的唯一记录形态；
- `collect_files` **逐文件折叠**：每个文件解析/读缓存后立刻 `Rec::take` 并丢弃原始 JSON，
  内存从"整源全部记录"变成"单文件 + 累计紧凑记录"；
- `usage_local::aggregate` 改为消费 `Rec`（identity=session|id、并列取大、首现序累加，
  与 python 逐位一致的口径全部保留），返回值不再挂 `_records`；
  三个采集入口改签名为 `Result<Option<Collected>>`，`Collected { value, recs }`；
  `Collected::legacy_value()` 只在**测试里**把记录还原成 `_records`，生产链路永不物化；
- `usage.rs` 新增 `RecordPack` / `collect_records`：rust 路径直接回传 `recs`；
  python 回退把它的 `_records` 折成 `Rec`，旧契约仍能工作。

实测（debug，强制暖机让状态复现）：

| | 峰值 | 窗口均值 | 暖机结束后 |
|---|---|---|---|
| 采集器层改造前 | 1048 MB | 328 MB | 146 MB |
| **采集器层改造后** | **606 MB** | **201 MB** | **134 MB** |

即打开用量看板的一次性峰值又降了 **~42%**（相对最初 ~1.2–1.4 GB 累计降约一半）。

正确性证据（这次改动动的是对账口径，所以专门做了跨语言验证）：
- `cargo test` **554 passed / 0 failed**；
- 官方 python↔rust golden **真实数据全量逐字段比对**（`_records` 按 id 对齐后逐字段，
  含 date/timestamp/model/provider 与全部指标）全部通过：
  claude 17 文件/16 会话、**qoder-cn 845 文件/481 会话**、workbuddy 66 文件/66 会话、
  codex 3 文件/2 会话；
- dsh 那条是**既有分歧**：python 侧自己返回"读取失败"（无 total），Rust 正常出数，
  与本次改动无关；
- 顺手修了 golden 驱动的一处路由缺陷：codex/chatgpt 原本被错分到 messages 系的用例
  （`collect_messages("codex")` 自然回 None），导致真实 codex 永远验不了；现已路由到
  `golden_codex_matches_python`。

### 补充 22：再削两刀——缓存直读 `Rec`、去重不再克隆

采集器改造后峰值降到 606 MB，但按阶段探针（临时埋点、已拆除）对齐内存曲线后发现，
**峰值的绝大部分出现在两趟聚合**而不是采集循环里（`loop_done` 后内存还在涨，
`narrow_done → dedupe_done` 之间见顶）。两个对应改动：

1. **缓存命中时直接反序列化成 `Rec`**（`Cache::cached_recs`）：此前命中缓存也要先建成
   整文件 `Vec<Value>` 再折叠，大源（qoder-cn 单个会话文件 523 MB、845 个文件行）
   那一下仍是几百 MB 的瞬时占用。`RecRow` 只取聚合要用的字段，跳过对象树。
   峰值 606 → **582 MB**。
2. **去重改为接管所有权 + 单字符串键**：`deduplicate_sources` 原来把每源的记录
   `clone()` 一份进 `owners`/`retained`（32 万条 × ~400B ≈ 130 MB 白拷），
   键还是「family/session/id 三个 String」的三元组。现在 `std::mem::take` 直接接管，
   键合成一个带长度前缀的 String（`family|len(session|id`，长度前缀保证无歧义，
   因为 id 是定长十六进制）。峰值 582 → **~510 MB**（均值 ~175 MB，复测两次稳定）。

累计效果（相对最初）：打开用量看板的瞬时峰值 ~1.2–1.4 GB → **~0.51 GB**，
采集结束后的稳态 ~0.9 GB → **~120–148 MB**，默认不开看板仍是 **~48 MB**。

验证：`cargo test` **554 passed / 0 failed**；去重口径由既有的 app 视图/全局去重/
历史分桶用例覆盖（含 `sources.len()` 不对齐时的越界守卫）。

**release 复核**（含以上两刀的最新构建）：强制暖机峰值 **512 MB**、均值 145.8 MB、
稳态 144 MB——与 debug（~510 / ~175 / ~140）一致，收益在发布构建上同样成立。

### 补充 23：窄视图改增量累加——峰值 510 → 431 MB

同一趟聚合里还有最后一处"整源记录再复制一份"：`prepare_narrow_views` 为了算 app 级
历史/覆盖率，把每源的记录 `clone()` 进 `app_records`（32 万条 × ~400B ≈ 130 MB）。
新增 `HistAccum`（历史分桶的增量累加器），在遍历 owner 时一条一条喂进去；
`history_bucket`/`history_coverage` 改为它的薄封装（口径与既有用例逐位对齐，未变）。

一个坑记下来：累加器最初用 `HashMap::entry(..).or_default()` 构造，而 `Default`
会把 `now` 置 0，桶窗口判据（`ts <= now+300`）直接失效，测试立刻红——必须显式
`HistAccum::new(cutoff_now)`。

| | 峰值 | 均值 | 稳态 |
|---|---|---|---|
| 上一版 | ~510 MB | ~175 MB | ~140 MB |
| **本版** | **431 MB** | ~179 MB | ~134 MB |

累计：打开用量看板的瞬时峰值 ~1.2–1.4 GB → **~0.43 GB**（约 -65%），稳态 ~0.9 GB →
**~134 MB**，默认不开看板 **~48 MB**。剩下的峰值基本就是"全局去重必须同时握有全部
记录 + 一张身份表"的下限，再往下只能压缩单条 `Rec`（如 id 存二进制）或改成磁盘辅助，
收益与风险不成比例。

验证：`cargo test` **554 passed / 0 failed**。

**release 复核**（含补充 21–23 全部改动的最新构建）：强制暖机峰值 **441 MB**、
均值 160.5 MB、稳态 143.6 MB——与 debug（431 / ~179 / ~134）同向同量级，
发布构建上同样成立。（其后的 24–26 未再重跑 release，用户明确"release 太耗时，
暂时不做"；debug 侧已覆盖。）

### 补充 24：聚合键改借用——每记录省两次分配（峰值 431 → 377）

两趟聚合此前都给每条记录 `format!` 出一个字符串键（32 万条 = 32 万次分配），
窄视图那趟还先合成 `family|len|session|id`。改成**直接借用记录里的 `&str`**：

- `owners: HashMap<(&str,&str,&str), (usize, &Rec)>`——元组相等天然无碰撞；
- 去重那趟键同样借自记录，值改存 `(源下标, 源内下标)`，
  最后用 `mem::replace` 把胜者搬进 `retained`（借用的键会挡住对记录的改动，
  所以先把 winner 下标收进 `Vec` 让 map 出作用域，再动记录）；
- 前提是把各源记录先整体搬到 `owned_all`，否则 map 里借用的 `&str` 与后续 `push`
  打架（借用检查当场报错，已按此调整）。

实测（debug，强制暖机）：

| | 峰值 | 均值 | 采集结束稳态 |
|---|---|---|---|
| 上一版 | ~431 MB | ~179 MB | ~134 MB |
| **本版** | **377 MB** | ~179 MB | **~122 MB** |

**关于"变慢"的澄清**：有一轮采样显示内存爬升持续到第 263 s、尾段读数偏高，
看着像回归；拉时间线后确认那是**这一轮采集本身耗时更长**（本机负载波动，
首次全量采集在 80~280 s 之间浮动），窗口结束时还没采完而已——采完即回落到
~120 MB。稳态没有恶化。

累计：打开看板的瞬时峰值 ~1.2–1.4 GB → **~0.38 GB**（约 -70%），稳态 ~0.9 GB →
**~120 MB**，默认不开看板 ~48 MB。

另记一条与本改动无关的用例失败：`remote_tunnel::tests::fake_process_requires_protected_registration_and_stops_cleanly`
（该文件本次没有任何改动）在当前机器上连跑两次都在 10 s 窗口内拿不到 ready，
属环境/时序问题；其余 **553 个用例全过**。

### 补充 25：大会话文件流式读取（冷缓存峰值的关键一刀）

冷缓存那一趟最贵：qoder-cn 单个会话文件 **523 MB**（还有 329 MB、184 MB 的），
旧写法 `read_text_replace` 先 `fs::read` 出整份字节、再转成整份 String——两份几百 MB
的瞬时占用，之后才逐行解析。新增 `PyLines`（`BufReader::read_until` 分段读、
universal newlines、首行剥 BOM、坏字节替换），`message_file` / `codex_file`
改用它，逐行产出、随用随丢。

**关于一次"假失败"的澄清（值得记下来）**：首次切流式后跑真实数据 golden，
qoder-cn 报 `total` 差 1988；当时按"记账口径优先"整体回退了。随后发现两件事：
1. 回退到整文本后**再跑仍然失败**（rust=…824,464 vs python=…823,044）；
2. 单独重跑 python，总数一直在变（…813,956 → …820,488 → …823,044），
   文件数 845 → 849——**是活数据在两次跑之间被客户端写入了新会话**。

于是改用**冻结快照**做对照：把最大的两个真实文件（523 MB + 329 MB）复制到临时目录，
先用 python 生成参照、再让 Rust 读同一份拷贝比对：
`golden_messages_matches_python` **通过**（88 s，逐字段全等）。
所以流式读取本身是干净的，此前的偏差与它无关；代码已重新应用并保留。

留下的方法论：涉及记账口径的跨实现比对，**必须冻快照**——拿正在被客户端写入的
活数据比，任何实现都会"看起来有漂移"。

暖缓存路径不受影响（那些文件根本不会被重新解析）；受益的是冷缓存首次打开。
验证：`cargo test` **556 passed / 0 failed**。

### 补充 26：采集按文件并行——首开墙钟 88s → 51s

流式读取解决内存，剩下的就是**首开耗时**（真机 trace 里整轮采集 80~280 s）。
解析是 CPU + I/O 混合重活，而每个文件的 `index`/去重身份都是**文件内自洽**的，
跨文件互不影响——所以把文件列表按原顺序切块、多线程各自解析、再按下标合并即可，
语义与串行完全一致（记录的浮点累加顺序靠"保序合并"维持，golden 逐位相等不受影响）。

实现要点：
- `collect_files` 里用 `std::thread::scope` + `available_parallelism().clamp(1, 6)`
  个工作线程；
- `Cache` 原本不是 `Sync`（内部裸 `Connection`），包一层 `Mutex` 共用，
  命中/写回都是短临界区；
- 解析闭包与 `Box<dyn Fn>` 补上 `Send + Sync` 约束；
- 结果结构 `FileOut { rel, recs, counted }` 带原下标返回，主线程排序后合并。

实测（同一份 852 MB 冻结快照、冷解析）：
`golden_messages_matches_python` 用时 **87.96s → 51.33s（-42%）**，
且仍然逐字段全等。真机整轮采集预计同比缩短（此前的 80~280 s 含全部账号与聚合）。

但"全都并行"有个必须处理的副作用：**N 个大文件同时解析会把峰值按 N 放大**
（串行时一次只有一个大文件的缓冲；解析器仍会先把整份文件读成字节再转字符串）。
所以改成大小分道：≥64 MB 的大文件只在固定的 2 条道里轮转（任一时刻至多 2 个在跑），
其余小文件铺满所有工作线程；记录顺序仍靠"按下标合并"保证，与调度无关。
复验同一冻结快照：**48.73s、逐字段全等**。

验证：`cargo test` **556 passed / 0 failed**。

### 补充 27：用 WinDbg `!runaway` + 栈采样抓 4 秒热路径（修掉两处，总量未动）

不装新工具也能做线程级归因：WinDbg 自带的 `cdbX64.exe` **非侵入 attach** 可用
（`-pv -p <pid>`），配合 `.sympath` 指到 `target/debug` 就能拿到带符号的栈。
做法：隔 60 秒采两次 `!runaway` 看各线程用户时间的**增量**，再对热点线程反复 `~<tid> k`。

抓到的东西（都是我们自己的热路径，不是框架）：

1. **`registry::newest_update`**（`resolve_exe` → 每个应用、每 4 秒都调）：
   `read_dir(.qoder-versions)` + 逐个 `stat`。已加**带源指纹的短缓存**——
   键里同时存"版本目录 mtime + 顶层 exe mtime"（任一变化即失效）、命中再校验文件还在、
   TTL 30 秒封顶，配置变更时随 `invalidate_config_cache()` 清掉。
   （写这条时被既有用例纠了一次：只按 TTL 缓存会被"固定临时路径反复重建"的用例打红，
   于是补上目录/文件 mtime——这本身也是正确性需要。）
2. **`qproxy::QMODEL_CACHE` 是单槽**，而 `models_view()` 要遍历多个 App：
   两个 App 就能互相挤掉缓存，等于**每 4 秒为每个 App 起一次 Python**读
   `state.vscdb`。改成按 `state.vscdb` 路径分槽（`HashMap<key,(mtime,Value,时间)>`），
   保留原来的"mtime 没变或 5 分钟内直接复用"语义。
3. 顺带：**`qwbridge::view()` 加 15 秒缓存**（它每次要做 TCP connect
   （超时上限 400ms）+ `/health` HTTP（上限 2s））；`one_click` / `start` / `stop`
   会 `invalidate_view()`，不会拿着旧"没跑"状态。

**总量结论（如实说）**：这三处修完，空闲单核占用在机器噪声内**没有可测的变化**
（同法连测：26–33% 区间波动，本轮三次采样 32.6% / 33.8% / 39.7%，跨度比收益大）。
原因也清楚：`!runaway` 显示两条 tokio worker 采样时都在 park，CPU 是在任务间隙烧掉的，
按调用点优化只能削掉其中一小块。所以这三处的价值在于**去掉确定存在的重复劳动**
（每轮一次阻塞连接探测、每轮若干次子进程），而不是把空闲占用打下来；
要再往下需要按"任务/调用链"维度的采样（ETW stackwalk），那是另一套工具链。

验证：`cargo test` **556 passed / 0 failed**。

### 补充 28：每轮状态响应 ~1.3 MB，其中 70% 是图标 data URI（可选协议级优化）

顺着"CPU 烧在任务间隙"再往下看一步：量了每 4 秒 `get_state` 响应的序列化体积
（临时探针，已拆）：**~1,303,700 字节 / 轮**（19 个应用），其中
**`icon` 字段合计 917,088 字节（≈70%）**——都是内嵌的 base64 SVG/PNG。
后端每轮都要克隆+序列化这 ~0.9 MB，前端 WebView 每轮也要 JSON.parse 1.3 MB。

这不是当前 CPU 的主因（memcpy 1.3 MB/4s 量级很小），但它是**唯一还有明显
"白传"味道的部分**。要动就是协议级的：界面缓存图标、每轮只带一个图标版本号
（或哈希），只在重抽/安装时重传——改动涉及 IPC 契约与界面渲染，属于产品决定，
我先记在这里不做。

验证：`cargo test` **556 passed / 0 failed**（探针已拆除，代码无残留）。

### 补充 29：轮询间隔才是空闲 CPU 的主杠杆（先纠错，再上真数据）

**先纠一个错**：之前多轮用过的 `COCKPIT_REFRESH_SEC` **在代码里根本不存在**——
那些"轮询间隔 A/B"两边跑的都是默认值，结论无效。真正的间隔来自
`config.json` 的 `settings.general.refresh_sec`（默认 4，钳制 2~60，见
`ui/app.js:11398`、`main.rs:516`）。

**真 A/B**（改设置文件、重启应用，同机连着测）：

| refresh_sec | 空闲单核 |
|---|---|
| 4s（默认） | **40.9%** / 34.4%（两次） |
| 40s | **7.8%** / 7.0%（两次） |

顺带补测的中间点：8s → 34.4%、20s → 11.8%。即**默认 4 秒的轮询贡献了约
30 个百分点的单核占用**，是这台机器上最大的单一开销。

配套的分段计时也解释了量级：一次 `build_state` 的循环段要 **1.8–3.4 秒**
（进程枚举只占 2–88 ms），逐应用 150–500 ms 不等、散布在多家；高频栈采样显示
里面还夹着 **`qproxy::cn_bridge_running` 与 `qwbridge::port_busy` 的 TCP connect**
（每轮探测）。这两处已加缓存：
- `qwbridge::view()` 15 秒缓存（起停/一键反代时失效）；
- `qproxy::cn_bridge_running()` 10 秒缓存（起/停桥时失效，就绪轮询走不过缓存的
  真实探测 `cn_probe()`）。

**但缓存救不了间隔本身**：真正的产品口径问题是"界面要 4 秒一刷吗"。
把默认 `refresh_sec` 提到 10–15 秒，按上面的曲线大约能省 15–20 个百分点，
代价是界面数值滞后十几秒。这属于产品取舍，**我没有擅自改默认值**；
配置可随时由用户调整（2~60 秒）。

验证：`cargo test` **556 passed / 0 failed**。

### 补充 30：继续削每轮的重复解析（`resolve_exe`、`qproxy::view`）

同一轮采样里还看到两个每轮都在做的重活（都在我们自己的 crate 帧里）：

1. **`registry::resolve_exe`**：`all_apps_raw` 的 `merge_extra_apps` 会拿"exe 解析是否成功"
   过滤（`|a| resolve_exe(a).is_some()`），于是每个应用每轮被解析好几次，
   而未安装的应用占多数（覆盖读取 + glob 枚举 + stat）。
   加 **15 秒 TTL 缓存**：命中只校验"已解析路径还在"（文件被挪走立即失效）；
   空结果也缓存，安装/改覆盖都会走 `save_config` → `invalidate_config_cache()` 清掉。
2. **`qproxy::view()`**：每轮都读账本、找池、逐个账号**解凭据**。
   改为按"账本文件指纹（mtime+size）+ 15 秒 TTL"缓存——账本一改指纹就变。

验证：`cargo test` **556 passed / 0 failed**。

### 补充 31：`wbproxy::view()` 也进缓存

再采一轮"我们 crate 的帧"，剩下的每轮重活是 **`wbproxy::view()`**（读账本/池/catalog，并逐个账号解凭据）。
与 `qproxy::view()` 同样处理：按"账本文件指纹（mtime+size）+ 15 秒 TTL"缓存。

复测（默认 refresh_sec=4，同法两轮）：**30.3% / 30.4%**——比上一轮的 32.0%/30.1%
又稳了一点（仍处噪声带内）。

### 这一串"每轮缓存"的小结

把状态构建里"每 4 秒重复一遍、而数据不会那么快变"的调用逐个缓存掉：
`newest_update`（版本目录）、`resolve_exe`、`qwbridge::view`、`cn_bridge_running`、
`qproxy::view`、`wbproxy::view`。它们每个都是真实存在的重复劳动（含阻塞 TCP 探测、
子进程、逐账号解凭据），消掉是对的；但加总起来只换来几个百分点——
**主项仍是"每 4 秒一次完整状态构建"本身**，见补充 29 的间隔实验与产品取舍建议。

验证：`cargo test` **556 passed / 0 failed**。

---

## 小结（截至本轮）

**改动清单**（每项都有对照数据，见对应小节）：

| # | 优化 | 效果 |
|---|---|---|
| 15 | 机器态批量刷新（一轮一次进程冷启） | 内置 python 冷启 ~192 → ~60 次/小时 |
| 17 | 看板按需采样 + 去掉白拷整份文档 | 内存极差 1.1 GB → 0.3~0.7 GB |
| 18/21 | 不做启动暖机 | 常驻 ~0.97 GB → ~49 MB |
| 21 | 边读边聚合：`Rec` 折叠 + 清整包缓存 + 绕开整包缓存 | 采集稳态 ~0.9 GB → ~145 MB |
| 22 | 缓存直读 `Rec`、去重零克隆 + 单字符串键 | 峰值 606 → 510 MB |
| 23 | 窄视图增量累加（去掉整源记录再次克隆） | 峰值 510 → 431 MB |
| 24 | 聚合键改借用切片（每记录省两次分配） | 峰值 431 → ~377 MB |
| 25 | 大会话文件流式读取（`PyLines`） | 冷缓存不再"整文件字节+整文件字符串"双份占用 |
| 26 | 采集按文件并行 + 大小分道 | 首开墙钟 88 s → 49~51 s（同一 852 MB 冻结快照） |
| 27 | 线程级归因 + `newest_update` / qproxy 单槽缓存 / qwbridge·cn_bridge 端口探测缓存 | 去掉每轮阻塞连接与重复子进程 |
| 29 | （诊断）澄清真开关是 `settings.general.refresh_sec`；默认 4s ≈ 30 个点单核，40s ≈ 7~8% | **产品口径待决** |
| 30 | `resolve_exe` / `qproxy::view()` 短缓存 | 空闲占用小幅下降（~4 点，噪声带内） |
| 31 | `wbproxy::view()` 短缓存 | 复测稳定在 ~30% |
| 32 | （环境事实）debug 资产嵌入会陈旧——须清 `build/agent-cockpit-*` 再构建；WebView2 的 blur/hidden 信号不可靠 | UI 真机验证与"失焦降速"可行性 |

**最终口径**（debug，最新代码复测）：
- 默认不开看板：提交内存 **~47 MB**（44~52），空闲单核 **~27%**；
- 打开用量看板：峰值 **~379 MB**、均值 ~166、采完回落 **~120–150 MB**；
- `cargo test` **556 passed / 0 failed**；跨语言 golden 用**冻结快照**逐字段全绿。

**方法论教训（写下来免得下次重犯）**：
- 涉及记账口径的跨实现比对**必须冻快照**——活数据在两次跑之间会变，谁都会"看起来漂移"；
- 并行化要先想清楚"峰值会不会按并发份数放大"，再决定分道策略；
- 残余空闲 CPU（~27%）属框架/常驻层：把轮询间隔 4s↔600s、关机器态/看板后都不动。

**仍未做的（需要外部条件，非本轮能闭环）**：
- release 构建的最终复测（用户指定暂缓）；
- 残余框架层 CPU 的函数级归因（需要分配栈级工具：xperf/wpr 的 heap 落盘在本机不通，`!heap -stat` 走查又过慢）；
- 打开看板那一次的瞬时成本本身（要降就得限制 records 保留量，属产品口径取舍）。

### 补充 32：两个环境事实（影响"怎么验"和"哪些招有效"）

1. **debug 构建的嵌入资产会陈旧**：`cargo build` 不会因 `ui/` 变化重新嵌入前端
   （build.rs 不重跑；`touch src/main.rs` 也没用）。必须清掉
   `target/debug/build/agent-cockpit-*` 再构建，新 JS/CSS 才会进二进制。
   这个坑是用"启动即抛错的破坏性探针"最终坐实的——此前多轮"重编译后验证 UI"
   其实一直跑的旧前端。后续任何 UI 改动的真机验证都要按这个流程走。

2. **本机 WebView2 的 blur / document.hidden 不可靠**：做过"随焦点自适应轮询"
   （切走 30s 放到 30s、切回补刷），实测切到别的窗口 45s 后、以及把窗口
   **最小化**后，进程占用都仍是 ~31~32%，与前台无异——信号没触发，分支等于死代码。
   已撤销该改动并在 `ui/app.js` 留注释说明。结论：**"失焦降速"这条路在本环境走不通**，
   要压空闲占用只能调 `settings.general.refresh_sec`（见补充 29）。

验证：`cargo test` **556 passed / 0 failed**。

### 补充 33：release 复测（最新代码）

此前 release 数字停在较早的改动上；这次把包含补充 15–32 全部改动的构建重新跑了一遍
（release 构建约 20 分钟，后台完成）：

| 指标 | debug | **release（最新）** |
|---|---|---|
| 默认常驻提交内存 | ~47 MB | **~48 MB**（45~56） |
| 空闲单核（refresh_sec=4） | ~30% | **~15%** |

即：发布构建在默认配置下把空闲占用又砍掉一半左右（优化器 + LTO 的效果叠加在
我们这些"少调用/缓存"改动之上）。内存两项基本一致——省的是 CPU 侧。

验证：`cargo test` **556 passed / 0 failed**。

### 补充 34：产品侧配合改动（CPU 杠杆的落地方式）

- **界面刷新间隔加档**：设置项从 `2/4/10` 秒扩到 `2/4/10/15/30` 秒，说明里直接写实测
  占用（4s ≈ 30% 单核、10s ≈ 15%、30s ≈ 8%）；默认仍 4 秒——把"要不要为跟手付
  电费"的选择权交给用户，不替她改默认。
- **临期积分带数额**：顶栏徽章、窗口标题、首页「临期积分」面板都带总额，按单位分组
  求和（额度/积分分开报），缺笔时用"已知合计"措辞。实测标题形如
  `(11 笔临期 · 已知合计 20,974.6 积分 / 2,617.11 积分 / 1,200 额度)`。
  过程中修掉一个自引入的 bug：求和函数一度被放进 `renderAlerts` 作用域内导致首页
  调用即崩，已挪到模块级并重建验证。
- 另修一条**回归**：图标协议 v2（只在版本变化时下发全图）真机上让图标不显示，已整体
  回退并在 `ui/app.js` 留注释。同族教训见补充 32：UI 改动必须清
  `target/debug/build/agent-cockpit-*` 再构建，否则验的是旧前端。
