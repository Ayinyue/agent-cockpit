# AgentCockpit 项目协作规则

本项目是本地优先的 Rust 重写版，日常开发不上游 PR、不使用 agsync 协调。以下规则按本仓库的实际工作流执行；上游的 agsync 协作要求只在上游工作区生效。

## 分支与上游

- `main`：本地可运行版本，开发、构建、部署都在这里；**不跟踪上游，禁止在 `main` 上直接 `git pull` 上游**。
- `upstream`：上游只读镜像，只用于对照；不要修改、不要在其上构建。
- `ported-<日期>`：已移植到的上游检查点标签；每完成并验证一批移植后移动到新的上游提交。
- 上游有更新时：`git fetch origin` → `git branch -f upstream origin/main` → 对比 `ported-*..upstream` 的提交和 diff → 按功能在 `port/<日期>` 短分支移植，测试通过后合回 `main`。
- 禁止整包 merge/rebase 上游。UI/文案等结构未变的可以按 diff 套用；后端、数据读取、启动逻辑必须按上游意图在 Rust 里等价实现。

## 构建、测试与部署

- 不使用 agsync；编译、测试、部署可直接执行，但同一时间只允许一轮构建或部署。
- 构建前设置隔离目录：`CARGO_TARGET_DIR=D:\Codebase\agent-cockpit\src-tauri\target-agent`，`TEMP`/`TMP` 用仓库内临时目录。
- 前端检查：`npm test`（第一步必须是 `node --check ui/app.js`）。
- Rust 单测：`cargo test --locked --bin agent-cockpit`。
- 构建：`npm run build`。
- 部署：`powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\deploy.ps1`。
- 部署前必须确认：没有多个 AgentCockpit 实例在跑；当前会话的模型不挂在 8788 上（换 exe 会杀掉 8788）。
- 编译失败时先判断报错是否属于自己改动的文件；与本次改动无关时不要修改别人的文件。

## 提交与测试

- 一条提交只做一件事，信息用中文，说清「改了什么 + 为什么」。
- 改了行为必须补测试：前端解析/交互逻辑进 `tests/`；Rust 逻辑进模块内 `#[cfg(test)]`，需要跨模块集成时再新建 `src-tauri/tests/`。
- 测试使用虚构令牌与路径，不读真实账号，不依赖真实网络请求。
- 不提交：本机数据、日志、`.bak-*` 回滚副本、exe、截图草稿。

## 产品边界

- 驾驶舱不修改任何 Agent 的配置文件；API Key 只做台账登记，账号档案只做隔离与切换。扩展启停是显式例外，写配置前必须备份并原子覆盖。
- 新 Agent 适配在 `src-tauri/src/registry.rs` 登记显示名、进程特征、安装位置、配置与凭据路径；多开能力按 Electron/CLI 机制判断，不硬猜；凭据候选支持 `|` 分隔，`resolve_profile()` 按「已是 junction → 有登录数据 → 第一个」三级优先。
- 凭据只从本机客户端只读提取；不把真实令牌、账号名、家目录路径写进代码、测试、日志或文档。

## 界面与滚动

- 一句文案只服务当前一步，不写设计动机和版本历史；不堆大段灰色说明。设置行可保留一句短说明，较长说明（远程视图超过 `DESC_INLINE_MAX = 120`）收进 `qhelp` 问号；弹窗说明不超过两句。
- 卡片动作区用 `.acts`，主按钮在 `.acts-main`，删除按钮钉在行尾。
- 改列表/面板禁止整块 `clear()` 重建；用 `restoreScroll`、`keepScroll`、`scrollerIn`，只改一小块就定点替换。改完跑 `node --check ui/app.js`。

## 发布与隐私

- 本地自用构建不强制走公开隐私门；对外分发前必须完成源码扫描、隐私回归、路径脱敏构建、二进制扫描和无历史源码导出。
- 任何扫描器都不能保证没有个人信息；正式公开前还要人工检查截图、提交作者、Release 附件和 Issue/日志。
- 对外分发不能连带 `.git` 打包，也不能把本机账号、备份、日志和旧 exe 放进发布包。

## 参考

- 项目长期交接文档：`HANDOFF.md`（当前基线、构建部署记录、上游移植检查点）。
- 本地贡献与界面约定：`CONTRIBUTING.md`。
- 本地开发命令与环境：`docs/DEVELOPMENT.md`。
