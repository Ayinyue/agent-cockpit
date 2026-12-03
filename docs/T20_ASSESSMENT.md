# T20 评估：删掉 python-embed 的迁移清单

> 2026-12-03 更新：T20/S5 已完成。`python-embed.zip`、agenthub payload、`usage-runtime` 解压与 Python 生产回退均已移除；`agentfind.py`/`agenthub.py` 仅保留为测试 fixture。
> 下文第 2/3 节保留 S5 前的范围盘点与阻塞分析，作为历史依据，不代表当前状态。

## 1. 硬约束

1. **不能给 helper 增加“读任意 profile 并返回 token”的接口。** 隐藏子命令是本地进程可调用的，
   一旦能按路径返回 access token，就成了凭据导出器。登录态读取必须与使用它的 HTTP 调用
   留在同一信任边界内（Rust 进程），不能只把“解密”搬过去、再把 token 交给 Python。
2. **只读优先。** 每个切片先做只读额度/身份，再评估签到等写操作。
3. **保留回退。** 每个产品先 Rust 优先、Python 回退；真实账号只读 soak 通过后再删对应 Python 路径。
4. **不记录凭据。** 日志、错误、测试输出不得包含 token / refresh token / cookie 值。

## 2. S5 前现状盘点（历史）

| 产品 | 登录态读取 | 额度/签到 HTTP | 结论 |
|---|---|---|---|
| Qoder CN / Qoder | **Rust 已有**：`qproxy::master_key` 读 `Local State`，`read_auth_blob_with_key` 解 `auth.v1.dat` v10；`authpack` 已用于包体身份 | 仍 Python（`agenthub.py quota/checkin`） | **第一切片**：先抽只读 Rust API，再把额度 HTTP 迁过来 |
| WorkBuddy | Rust `wbproxy` + `workbuddy_quota` / `workbuddy_checkin` | Rust（失败回退 Python） | 额度/签到/活跃地图/旅行猫/国际版状态+claim 已迁 |
| ZCode | Rust `zcode_auth` + `zcode_quota`（identity/JWT/enc:v1/v2） | Rust（失败回退 Python） | 额度已迁 |
| Trae CN | Rust `trae_checkin`（byteCrypto）+ `trae_quota` | Rust（失败回退 Python） | 额度/签到/claim 已迁 |
| QwenWork | Python `_qwenwork_login` | Python | 第三切片 |
| Doubao | Rust `doubao_quota` / `doubao_checkin`（Cookies v10/v11 + DPAPI） | Rust（失败回退 Python） | 额度 + 签到/领取已迁 |
| DoubaoWork | Rust `doubao_quota` + `doubao_checkin` + `clientbridge` | Rust（失败回退 Python） | 额度/状态/客户端桥领取已迁 |
| CatPaw | Rust `catpaw_quota`（明文 `auth.json` + 网关） | Rust（失败回退 Python） | 额度已迁 |
| AStudio | Rust `astudio_quota`（明文 `astron-session.json`） | Rust（失败回退 Python） | 额度/签到已迁 |
| MiniMax | Rust `minimax_quota`（OAuth 凭据/刷新） | Rust（失败回退 Python） | 额度/签到已迁 |
| 小浣熊 | Rust `raccoon_quota`（明文 JWT + v2 流水 FEFO 重建） | Rust（失败回退 Python） | 额度/签到已迁 |
| DSH | Rust `dsh_quota`（明文 YAML grant） | Rust（失败回退 Python） | 额度已迁 |
| CodeArts | Rust `codearts`（secretStorage v10 + DPAPI） | Rust（失败回退 Python） | 身份/签到/领取已迁 |
| MiMo | Rust `mimo_quota`（Cookies 明文/ v10） | Rust（失败回退 Python） | 身份已迁；无余额接口 |
| Antigravity | Rust `identity_quota`（state.vscdb 明文 JSON） | Rust（失败回退 Python） | 身份已迁 |
| Coze | Rust `identity_quota`（分区 localStorage） | Rust（失败回退 Python） | 身份已迁 |
| ima | Rust `identity_quota`（Preferences account_meta） | Rust（失败回退 Python） | 身份已迁 |
| Marvis | Rust `identity_quota` + `marvis_quota`（网关 WS + 日志回退） | Rust（失败回退 Python） | 身份/钱包已迁 |
| Codex / Claude / ChatGPT | Rust（历史/用量/登录辅助已多处在 Rust） | 不依赖 agenthub | 不在 T20 范围 |

## 3. S5 前为什么还不能删（历史）

`agenthub.py` 仍是以下能力的唯一实现：

- 多产品额度/签到 HTTP 编排、cookie/会话刷新、错误分类；
- 上面 5 个仍为 Python 的登录态读取器；
- `agentfind` 之外的一部分本地桥/脚本入口（按产品分别评估）。

只把解密搬到 Rust 不够；必须把“读登录态 → 发请求 → 解析额度/签到”整条链路搬走，才能删解释器。

## 4. 切片计划

### S1 Qoder 只读登录 API（已完成 2026-12-02）

- `qproxy::read_login(profile: &Path) -> Login` 已暴露：
  - `Local State` → `master_key` → `auth.v1.dat` v10，直接复用 `read_auth_blob_with_key`；
  - 旧壳 `state.vscdb` 读 `secret://aicoding.auth.creditUsage` / `userInfo`，同一 v10 解密核心；
  - `Login { token, who, expires_at, from, kind, cached }`，只读、不写、不打印 token。
- 合成 golden **3/3**：DPAPI 封装的 os_crypt key + AES-GCM 合成 auth.v1.dat / state.vscdb，
  覆盖 auth 文件、旧壳 DB、缺 profile 三条路径。
- 真机只读：`qoder_login_real_machine_readonly`（`#[ignore]`）在本机 Qoder CN 返回
  `kind=auth.v1.dat`、非空 token，未打印凭据。
- **生产未接线**：`agenthub.py` 的 `_qoder_read_login` 保持原样作为回退；S2 再把额度 HTTP 迁过来。

### S2 Qoder 额度/签到 Rust 化（S2a/S2b 已完成 2026-12-02）

- **S2a（已做）**：`qproxy::fetch_quota_raw(profile, region, base)` 用 S1 的 Rust 登录态
  调 `/api/v2/quota/usage`，返回与 Python `qoder_credit` 成功分支同形的
  `{data, who, source, auth_from, auth_kind}`；默认值 / `dedicated_resource_packages` 别名与 Python 对齐。
- **S2b（已做）**：`local_quota::qoder_entry_from_raw` 移植 `credit_buckets` / `credit_groups` / `exp_text`，
  `qoder_quota_from_raw` 再复用现有 `parse_quota_output` 生成 `Quota`；`fetch` 的 Qoder 分支
  **Rust 登录 + HTTP + 整形优先，任何一步失败回退 Python**。
- **S2c（已做）**：`fetch_batch_items` / `fetch_batch_raw` 已全部改为逐项调用各产品 Rust `fetch`，
  再经 `quota_entry` 编码成 `cmd_quota` 数组形状供 `parse_quota_output` 解析；Python 批进程与
  `scripts/agenthub-batch.py` 已删除，顺序与逐项失败隔离保持不变。
- **S2d（已做，签到只读）**：`qoder_checkin::status` 用 Rust 登录态 + Cosy 头（复用已有设备令牌缓存）
  读 `/sash/api/v1/me/campaigns`；只有明确 `CLAIM_BENEFIT`（CLAIMABLE/CLAIMED）才返回，
  其余一律 Err 回退 Python，绝不把“没读到”写成“没活动”。`checkin::run` 在显式 Qoder 产品/账号查询时走它；
  **claim 仍走 Python**，全产品 `refresh()` 仍走 Python。
- **S2e（已做，claim）**：`claim_plan_from` / `claim_outcome_from` 纯函数与 Python 捕获的 POST
  （方法/路径/body/campaign_id/reward）及 claim 响应逐字段一致；`claim_at` 已接入
  `checkin::run` 的 Qoder `--claim` 分支，失败回退 Python。真机 Qoder CN 干跑返回
  `already=true`（今天已签），**未发送 POST、未实际领取**。
- **S2f（已做，全量刷新）**：`checkin::refresh()` 已改为逐产品 `rust_product_row` 读取状态，
  不再调用 `run(&[])` 的 Python 全量编排；产品级 Rust 失败如实留 error 行，不回落 Python。
  带 `--profile` / `--auth-file` 的账号级展开已改为用铺出的登录包直接调 Rust reader，不再回退 Python；
  claim 与自动领取开关不变。
- **S3a（已做，WorkBuddy 活跃地图只读）**：`workbuddy_checkin::activity_status` 用 `wbproxy::read_login`
  + `/activity/growth/heatmap` 生成 `workbuddy-activity` 状态；`checkin::run` 显式该 store 时状态与
  claim 都走 Rust。claim 复用客户端自带 CLI 发一句对话，失败回退 Python。真机因未导入 WorkBuddy
  解密密钥而如实 Err（回退 Python），未硬造数据。
- **S3b（已做，WorkBuddy 主签到只读）**：`workbuddy_checkin::signin_status` 用 `wbproxy::read_login`
  + `/v2/billing/meter/checkin-activity-status` 生成 `workbuddy` 状态；`checkin::run` 显式该 store 时
  状态与 claim 都走 Rust，失败回退 Python。真机同样因未导入密钥而 Err。
- **S3c（已做，WorkBuddy 旅行猫只读）**：`workbuddy_checkin::travel_status` 读 `travel/status` + `travel/records`，
  移植 idle/traveling/arrived 状态机、`claimed_today`、`next_action` 与 note；`checkin::run` 显式
  `workbuddy-travel` 时走 Rust；claim/depart 也已接 `travel_action`（失败回退 Python）。
  真机同样因缺密钥而 Err。
- **S3d（已做，全量 refresh 覆盖）**：`checkin::refresh()` 的产品级行现在 Qoder + WorkBuddy
  （主签到/活跃地图/旅行猫）全部 Rust 优先，失败保留 Python。只覆盖 `scope=product`；
  账号级行及带 `--profile` / `--auth-file` 的 WorkBuddy 查询已改为铺包后调 Rust reader，
  不再用默认号串号。
- **S4a（已做，Trae CN 签到只读）**：`trae_checkin` 直接复用 T16 的 AES-128-CBC 原语解密
  `iCubeAuthInfo://cloudide`（含 64B 校验头），再调 `/trae/api/v2/ug/checkin_credits/status`；
  `checkin::run` 显式 `trae-cn` 时状态与 claim 都走 Rust，失败回退 Python。
  同样本 parity 1/1，真机 `signed_today/claimable/reward/activity_on/source` 与 Python 一致。
- **S4b（已做，QwenWork 额度只读）**：`qwenwork_quota` 解 `auth-v2.dat` v10 + Local State/DPAPI，
  调 account-context + wallets，复用 `qoder_entry_from_raw` 整形，并用 `quota_ledger::merge` 补回
  过期台账；`local_quota::fetch` 的 qwenwork 分支 Rust 优先、失败回退 Python。
  真机同账号对照：`left=100 / total=100 / expires=2027-01-01 00:00 / groups=2 / packs=1` 与 Python 一致。
- **S4c（已做，Doubao 额度只读）**：`doubao_quota` 读 Cookies SQLite（os_crypt v10/v11 + DPAPI），
  调 `/passport/account/info/v2`、`quota/summary/`、`overview/`；复用 `qoder_entry_from_raw` 与
  `quota_ledger::merge("doubao", …)`。真机同账号对照：`left=800 / total=800 /
  expires=2026-12-18 09:32 / groups=1 / packs=1` 与 Python 一致。
- **S4d（已做，Doubao 签到/领取）**：`doubao_checkin` 复用 `doubao_quota` 的 cookie 解密，调账号接口
  与 `/alice/ug/campaign/v3/detail` 生成签到行；`claim_at` 发 `/alice/ug/campaign/landing/checkin`
  （body 仅 `{"scene":"pc_incentive_task_mvp_v3"}`）并回读状态。账号接口会 302 到带尾斜杠的
  canonical 地址，ureq 跨重定向不重放 Cookie，因此直接打 `/passport/account/info/v2/`。
  `checkin::run` 的 doubao 分支状态与 `--claim` 都走 Rust，失败回退 Python；服务端 claim 自带幂等。
  真机只读对照：`account/signed_today/claimable/reward/streak/activity_on/source/unit` 与 Python 全一致；
  claim 干跑计划为 `POST /alice/ug/campaign/landing/checkin`，**未发送 POST、未实际领取**。
  `tests/doubao-checkin-parity.test.py` 生成 synthetic fixture，Rust 逐字段比对签到行。
- **S5a（已做，CatPaw 额度只读）**：`catpaw_quota` 读 `~/.meituan-catpaw/auth.json` 明文 accessToken，
  调 `passport/current-user`、`credit/balance`、模型目录、订阅/加量包与近 24 小时用量；复用 Qoder
  整形并补回 CatPaw 的 `remaining → left` 口径，再走 `quota_ledger::merge("catpaw", …)`。
  `local_quota::fetch` 的 catpaw 分支 Rust 优先、失败回退 Python。
  真机同账号对照：`left=200 / total=null / plan=体验版 / groups=1 / packs=1 / unit=积分` 与 Python 一致；
  `tests/catpaw-quota-parity.test.py` 的 buckets/groups 逐字段 fixture 通过。
- **S6a（已做，CodeArts 身份/签到/领取）**：`codearts` 解 `secretStorage/*.enc` 的 v10 + DPAPI，
  按客户端 SDK-HMAC-SHA256 签名调 `/v1/ops/delivery`、`/v1/ops/claim`、`/v1/ops/confirm`；
  `checkin::run` 与 `local_quota::fetch` 的 codearts 分支 Rust 优先，失败回退 Python。
  合成 `tests/codearts-sign-parity.test.py` 的签名与签到行 fixture 逐字段通过；本机 IAM 凭据已过期，
  **未做真机请求**。
- **S6b（已做，MiMo 身份）**：`mimo_quota` 读 `Partitions/xiaomi-account/Network/Cookies`（明文 value 优先，
  v10 才解 os_crypt），只输出账号身份；`left/total` 保持 null，绝不拿 0 冒充额度。
  合成 Cookies 单测通过；本机没有 MiMo Cookies，未做真机对照。
- **S6c（已做，WorkBuddy 额度）**：`workbuddy_quota` 只读 `workbuddy.db` 的 `session_usage.credit_json`，
  聚合累计已用、会话数、最后活跃与按天 trend；`kind=usage_only`，`left/total` 保持 null。
  `local_quota::fetch` 的 workbuddy/workbuddy-intl 分支 Rust 优先，凭据包 `.info` 路径仍回退 Python。
  合成 SQLite 单测通过；本机 WorkBuddy 密钥未导入，未做真机对照。
- **S6d（已做，ZCode 额度）**：`zcode_quota` 复用 `zcode_auth` 的身份/JWT 解密，读 `telemetry-state.json`
  的 `deviceMid`，调 `/api/v1/zcode-plan/billing/balance`；按 balances[] 逐桶输出 token 单位，
  active plan 进 `userType`。`local_quota::fetch` 的 zcode 分支 Rust 优先，读取前后保留凭据快照守卫。
  合成 balances/plan 单测通过；当前账号没有 active plan，未做真机对照。
- **S6e（已做，Trae CN 额度）**：`trae_quota` 复用 `trae_checkin` 的 byteCrypto 登录态，调
  `ide_user_ent_usage` 与 `expired_ents`，按官方奖励名归组并补过期项；`local_quota::fetch` 的
  trae-cn 分支 Rust 优先，失败回退 Python。合成 active/expired 归组单测通过；未做真机对照。
- **S6f（已做，DoubaoWork 额度）**：`doubao_quota::fetch_kind(work=true, store="doubaowork")`
  使用 `%LOCALAPPDATA%\DoubaoWork\User Data` 的独立 cookie，接口/整形/台账与豆包一致；
  `local_quota::fetch` 的 doubaowork 分支 Rust 优先，失败回退 Python。未做真机对照。
- **S6g（已做，WorkBuddy 旅行猫 claim/depart）**：`travel_action` 复用 `wbproxy` 登录态，
  arrived 走 claim、idle 走 config 选点 + depart；响应保持 Python `ci_workbuddy_travel(claim=True)` 形状，
  失败回退 Python。未做真实 POST。
- **S6h（已做，Trae CN claim）**：`trae_checkin::claim_at` 复用 byteCrypto 登录态，POST
  `/trae/api/v2/ug/checkin_credits/claim`，响应按 Python `claimed/message/credit/extra` 形状返回；
  `checkin::run` 的 trae-cn `--claim` 已接线，失败回退 Python。未发真实 POST。
- **S6i（已做，WorkBuddy 主签到 claim）**：`claim_outcome_from` + `claim_at` 接
  `/v2/billing/meter/daily-checkin`，保留 Python 的已领判定与 `claimed/already/message/credit/streak/rewards`
  形状；`checkin::run` 的 workbuddy `--claim` 已接线，国际版仍回退 Python。合成响应单测通过，未发真实 POST。
- **S7a（已做，AStudio 额度/签到）**：`astudio_quota` 读明文 `astron-session.json`，调 balance/membership/
  points/details，按 FEFO 摊派逐包剩余并用官方余额对账；签到接 `client-popups/pending|complete`。
  `local_quota` 与 `checkin::run` 的 astudio 分支 Rust 优先，失败回退 Python。
  `tests/astudio-quota-parity.test.py` 生成 FEFO fixture，Rust 逐项一致。
- **S7b（已做，MiniMax 额度/签到）**：`minimax_quota` 读 OAuth 凭据、过期时刷新并写回 auth/state，
  分页读 credit/details 按购买/签到分档；签到接 signin/status|claim。
  `local_quota` 与 `checkin::run` 的 minimax 分支 Rust 优先，失败回退 Python。
  `tests/minimax-quota-parity.test.py` 生成分组 fixture，Rust 逐字段一致。
- **S7c（已做，小浣熊额度/签到）**：`raccoon_quota` 读明文 HS256 JWT，余额取 `points/v1/balance`，
  逐笔走 `points/v2/bills`（v1 兜底），按厂商 FEFO + `daily_expire` 清零重建逐笔剩余；
  四档积分分组并接台账。签到只在 `--claim` 时 GET `office/v3/setting_info`，再回读新流水确认到账；
  只读状态不会误发签到请求。`tests/raccoon-quota-parity.test.py` 与 `tests/raccoon-checkin-parity.test.py`
  的 fixture 均通过。
- **S7d（已做，DSH 余额）**：`dsh_quota` 读 `~/.dsh/.credentials.yaml` 的明文 grant，调
  `get_user_summary` / `users/current` / `unnotified_bonuses`；按人民币元输出充值/赠送两组。
  `local_quota` 的 dsh 分支 Rust 优先，失败回退 Python。`tests/dsh-quota-parity.test.py` fixture 逐字段通过。
- **S7e（已做，四家身份）**：`identity_quota` 读 Antigravity 的 `state.vscdb`、Coze 的分区 localStorage、
  ima 的 `Preferences.account_meta` 与 Marvis 的 `mobile_address.json`/LevelDB；四家均只出身份，
  `left/total` 保持 null。四家均接 `local_quota`；Marvis 若日志里出现 `token.wallet` 证据会主动
  Err 回退 Python，保证钱包不被身份-only 覆盖。四份 `identity-*.json` fixture 均通过。
- **S7f（已做，DoubaoWork 客户端桥签到）**：`checkin::run` 的 doubaowork `--claim` 分支接
  `clientbridge::try_daily_checkin`；Claimed/Rejected 映射抽成 `bridge_receipt_from`，Unavailable
  回落 Python。非 claim 状态走 `doubao_checkin::status_for(work=true)`，使用独立 User Data。
  合成测试覆盖工作状态行与 Claimed/Rejected/Unavailable 三种回执。
- **S7g（已做，Marvis 钱包）**：`marvis_quota` 从 Marvis 日志取网关 token/port，裸 WebSocket 发
  `agent.action: token.wallet`；失败回退日志里最后一次 `token.wallet` 响应。日志只接受闭合引号的
  已知数值键，半截数字直接丢弃。合成 `tests/marvis-wallet-parity.test.py` fixture 逐键通过。
- **S7h（已做，WorkBuddy 活跃地图 claim）**：`workbuddy_checkin::activity_claim` 定位客户端 CLI，
  在 `~/.codebuddy/daily-activity-cn` 隔离目录跑 `node codebuddy -p ...`，解析 result/usage；
  按 step-5-preview → hy3 → 默认模型重试。`checkin::run --claim` 已接线，失败回退 Python。
  合成回执测试覆盖 success/error。未发送真实对话。
- **S7i（已做，WorkBuddy 国际版 claim）**：`activity_claim_intl` 读国际版登录，拉 `/v3/config`
  只保留明确零倍率聊天模型（hy3 / deepseek-v4.1-flash 优先），复用 CLI 发对话与回执解析；
  `checkin::run` 的 workbuddy-intl `--claim` 已接线。合成零倍率筛选测试通过。
- **S7j（已做，WorkBuddy 国际版状态）**：`intl_signin_status` 读国际版登录并打
  `checkin-activity-status`；活动开启时返回 Rust 行，未开启仍回退 Python 的本地活跃推断。
  国际版 claim 已在前一片接线。
- **S7k（已做，额度批量全 Rust）**：`fetch_batch_items` 不再起 Python，逐项调用各产品 Rust `fetch`，
  用 `quota_entry` 还原批量 entry；`fetch_batch_raw` 保持“任一失败整轮 Err”。
  真机 14 个产品 direct→entry→parse 逐字段一致（CodeArts 凭据过期仅剩回退错误）。
- **S7l（已做，签到全量刷新 Rust）**：`refresh` 逐产品调用各产品 Rust 状态，移除 `run(&[])` Python 全量
  编排；产品级失败只留 error 行，账号级 `--profile/--auth-file` 仍由 `expand_accounts` 回退 Python。
  真机只读刷新 11 个可见产品行成功；WorkBuddy 缺密钥、CodeArts 凭据过期按行报错。
- **S7m（已做，反代凭据入口）**：豆包 cookie 直接用 `doubao_quota::cookie_header`；Qoder 模型目录改
  Rust SQLite；Trae token/models 改 `trae_checkin::read_login` + RSSQLite 模型目录；MiniMax 刷新复用
  `minimax_quota::refresh_now`。这四个入口不再启动 agenthub/Python。Qoder 模型与 Trae 模型映射各有
  合成测试。
- **S7n（已做，单产品 fetch 去 Python 回退）**：`local_quota::fetch` 已移除失败后启动
  `agenthub quota` 的兜底；未登记产品直接报“没有可用的 Rust 额度读取实现”。所有 LOCAL_STORES
  只走 Rust，账号级 profile 由各 Rust 读取器处理。
- **S7o（已做，账号级 Rust 查询）**：`expand_accounts` / `refresh_one` 不再把 `--profile` / `--auth-file`
  交给 Python；Qoder 直接 `qoder_checkin::status(profile)`，WorkBuddy 用新增的
  `read_login_file` + `signin_status_at`/`intl_signin_status_at`。本机四个产品都只有 1 张账号卡，
  真机展开为 0 行；多账号路径由代码与定向测试覆盖。
- **S7p（已做，账号级合成全链路）**：临时目录构造真实 DPAPI + v10 的 Qoder profile，以及明文
  WorkBuddy `.info`；验证 stage 参数（`--profile` / `--auth-file`）与 `read_login` / `read_login_file`
  实际读回合成令牌。`read_login_file` 对明文字段不再强制 at-rest key，加密字段仍必需。
- **S7q（已做，四处 Python 回退删除）**：`zcode.rs` 只走 `zcode_auth::run`；`gateway_cleanup`
  只走 `trae_clean::clean_db`；`usage` 只走 `usage_local` Rust 解析；`chatgpt-history` 只走
  repair/copy/shared Rust 实现。四处失败直接返回错误，不再起 Python 子进程。
- **parity**：`tests/qoder-quota-parity.test.py` 生成同一 synthetic 账号 / 同一响应的 fixture；
  Rust 测试逐字段比对 `data` 与 `cmd_quota` entry（buckets/groups/expires），1/1 通过；
  全量 **616 通过 / 0 失败 / 56 忽略**（第二个测试二进制 3/3；keys 并发抖动已单独复跑排除）。其中 AF-2 增量索引已接 Rust：目录发现 + `mtime:size` 签名，重复扫描跳过未变文件，改一份只更新一份，fixture golden 覆盖；AF-3 FTS5 search/snippets 与 6 组查询 golden 已通过；`/api/search` Rust 路由、空 q browse、`fresh=1`、sidecar 启动已完成，无 Python 代理回退，`/api/open`、`/api/desktop-feed` 已接 Rust；`/` 页面与 `/api/agentfind` 身份也已由 Rust sidecar 提供，`agentfind_port` 已返回 Rust 端口。Python 生产路径已移除；`agentfind.py` 仅保留为测试 fixture。
- **真机对照已通过（2026-12-02）**：同一 Qoder CN profile，Rust 额度（单账号与批量）的
  `left/total/expires/source` 与 Python 一致；Rust 签到只读状态的 `signed_today/claimable/reward/activity_on/source`
  也与 Python 一致（具体数值不写入仓库）。因此保留 `fetch` / `fetch_batch` / 显式签到查询的 Rust 优先。
- Python `agenthub.py qoder_credit` 未改；Rust 失败时仍走它。

### S3 WorkBuddy

- 复用 `wbproxy` 的 keyblob 与 `.info` 信封解析；
- 先只读额度，再评估签到。

### S4 其余产品

- QwenWork / Doubao / CatPaw / CodeArts / MiMo 按“登录态 → 额度 → 签到”逐产品迁移；
- 每产品独立 golden + 真实只读 soak + Python 回退。

### S5 删解释器

- 前置评估：`docs/T20_RUNTIME_SERVICES_ASSESSMENT.md`（AgentFind 建议整服务迁 Rust；QwenWork bridge 保留独立可选运行时）；
- 确认 `agenthub.py` 无剩余生产调用点；
- 删除 `python-embed.zip`、`usage-runtime` 解压逻辑、相关许可与文档；
- 保留测试用 fixture 与 cross-language golden 的替代方案（或迁成 Rust 侧已知答案）。

## 构建授权记录

- 2026-12-03：用户明确授权在 `agsync` 不可用时绕过项目 agsync 规则，使用隔离 `CARGO_TARGET_DIR=D:\Codebase\agent-cockpit\src-tauri\target-agent` 直接执行 `cargo build/test`。
- 授权范围仅限本地构建/测试，不执行 `agsync deploy`，不覆盖共享 target；部署仍需人工确认实例与 8788。
- 原因：`agsync` 不在 PATH，`~/.agents/skills/agent-sync/bin/agsync.py` 不存在，`.agent-sync/` 无可用的 task/build 状态。
- 同一记录保存在本地忽略的 `HANDOFF.md`，供后续会话读取。

## 5. 验收口径

- 每个切片：Rust 单测 + 合成 golden + 真实只读 soak；Python 回退可用。
- 不把“运行时不 import”说成“包体已删”；不把“登录态解密通过”说成“额度链路已迁”。
- 删除解释器前，必须有一轮全产品真实账号只读回归与签到回退演练。
