<div align="center">
<a name="readme-top"></a>

# agent

**面向 AI Agent 的分层 agent 平台**

以能力接缝（capability seams）组合的 agent 运行时，向上提供 (a)<br/>
**Rust + 云端 API**（对应 **OpenAI beta Agents** 资源面）、(b) **JS / Python<br/>
SDK**（该 HTTP API 的客户端），以及 (c) **Swift / Kotlin 原生 SDK** —— 它们共享<br/>
同一套 `recall → runtime → memorize` 外壳与可插拔 sandbox；每一轮默认由<br/>
**DeepSeek Harness** 执行。

[English](./README.md) · **简体中文** · [文档](./docs/architecture.md)

[![][release-shield]][release-link] [![][language-shield]][language-link] [![][license-shield]][license-link] [![][lastcommit-shield]][lastcommit-link]
<br/>
</div>

<details>
<summary><kbd>目录</kbd></summary>

#### 目录

**上手**

- [✨ 功能](#-功能)
- [🏗️ 架构](#-架构)
- [🧩 模块](#-模块)
- [🚀 快速开始](#-快速开始)

**命令行与部署**

- [🧰 命令行](#-命令行)
- [🛳 部署](#-部署)
- [🔨 开发](#-开发)

**架构与 SDK**

- [🐋 本轮运行时（turn runtime）](#-本轮运行时turn-runtime)
- [🌐 浏览器 sandbox](#-浏览器-sandbox)
- [🧠 记忆图与 memo 工具族](#-记忆图与-memo-工具族)
- [♻️ 递归自我改进](#-递归自我改进)
- [🔌 OpenAI Agents API 兼容性](#-openai-agents-api-兼容性)
- [🤝 A2A 服务端](#-a2a-服务端)

**SDK**

- [📦 SDK 示例](#-sdk-示例)

**信任与治理**

- [🔏 信任库安全](#-信任库安全)
- [🛡️ 受控执行](#-受控执行)
- [📚 文档](#-文档)
- [📝 许可证](#-许可证)
- [🤝 工程约定](#-工程约定)

</details>

## ✨ 功能

`agent` 让每个 SDK 都遵循同样的三步形态——定义 `Agent`、运行一次，然后复用会话
继续对话并流式输出——而运行时自行决定记忆存于何处、工具在何处执行：

- 🐋 **默认由 DeepSeek Harness 执行** —— 每一轮对话跑在外部 [DeepSeek Harness](https://github.com/deepseek-ai/deepseek-harness)（`dsh --profile sdk`，stdio 上的逐行 JSON-RPC）上，且**跑在 `docker build --target sandbox` 构建的容器里**（`DSH_SANDBOX=1`，默认开启），turn/step 编排、模型调用与工具执行都归 dsh，宿主进程不再充任边界；进程内 Rust 循环保留为显式 `native` 回退（`aria-agent-dsh`）。
- 🧩 **Agent 外壳** —— `aria-agent-core` 负责 `recall → memorize`、提示词装配、工具管线、会话事件与冻结的流式信封，与"由谁驱动本轮"解耦。
- 🔌 **能力接缝** —— 模型、sandbox、存储、会话、工具、审批、子智能体与调度都是可替换接缝，由插件注册表在启动期装配并 fail-closed（`aria-agent-plugin`）。
- 🛠️ **统一工具管线** —— 解析 → 权限预设 → 审批 → 分发 → 结果后处理（截断 + 外置），无审批方时拒绝并回灌原因而不是放行（`aria-agent-tools`）。
- ☁️ **云端 API** —— `aria-agent-cloud` 是一个 axum 服务，讲 OpenAI **beta Agents** 资源面，Postgres + pgvector 同时保存元数据与上下文，并支持 SSE 流式。
- 📱 **端侧存储** —— `aria-agent-memo`（aria memo / SQLite）保存 local-first 的上下文副本，与云端后端通过同一个 `ContextStore` trait 互换。
- 🌐 **五语言 SDK** —— JS / Python / Rust / Swift / Kotlin 全部是云端 API 的薄客户端；不内嵌运行时，移动端只需网络与一个 API Key。
- 🧭 **可插拔 sandbox** —— 每个工具容器都受 `SANDBOX_CPUS` / `SANDBOX_MEMORY` / `SANDBOX_PIDS_LIMIT` 限制，并经由 `DOCKER_HOST` / `ARIA_DOCKER_SOCKET` 访问守护进程。
- 🛡️ **受控执行** —— 每次出站调用都经过同一条边界：判定、替换 `${credential}`、留痕；审计、计量、空闲挂起、输出投影与检查点挂在同一组接缝上，`AGENT_EGRESS_ENFORCEMENT=network` 更是直接去掉 sandbox 的默认路由，而不是指望 `HTTP_PROXY` 被遵守（`aria-agent-governance`）。
- ♻️ **递归自我改进** —— 会话事件账本同时是诊断输入：`aria-agent-rsi` 把它折成带证据的具名病症，生成手册或技能候选，用历史重放给候选打分，再停在人工闸门之前；只有批准后才会成为新版本，可选的真实重跑会真调一轮模型（无工具），成本落 `rsi_reruns`。默认开启（`AGENT_RSI_ENABLED=false` 才会撤掉账本与 sweep），跨租户复制在没有适配记录时仍一律拒绝。

<div align="right">

[![][back-to-top]](#readme-top)

</div>

## 🏗️ 架构

以能力接缝组合的 agent 运行时：`aria-agent-core` 负责 agent 外壳，每项能力都是可替换的
provider；云端与原生前端共享同一套 `recall → runtime → memorize` 流程。

### 技术栈

![AGENT 技术栈架构](./arch_cn.png)

### 数据流

一轮对话依次经过召回、Prompt 组装、Token 压力检查、模型调用、工具管线与终止事件；
`SessionEvent` 是持久化与 SSE 流式输出的单一事实来源。

![AGENT 数据流](./dataflow_cn.png)

<div align="right">

[![][back-to-top]](#readme-top)

</div>

## 🧩 模块

| 模块 | 说明 |
|------|------|
| **aria-agent-memo** | 端侧/嵌入式**上下文存储**（aria memo / SQLite，与 `aria-memo` CLI 同款 `memories` 表结构），实现 `aria-agent-core::context` 契约。 |
| **aria-agent-sandbox** | 可插拔 `Sandbox`：Docker（默认）/ Kata / Cube / Browser。 |
| **aria-agent-browser** | 浏览器 sandbox：四引擎 `BrowserCatalog` + `BrowserSandbox`（复用 Docker/Kata）+ 浏览器工具族。 |
| **aria-agent-core** | Agent 外壳：`recall → runtime → memorize`、接缝定义（含 `agent_loop`）、会话事件流、工具管线、提示词装配。 |
| **aria-agent-dsh** | `agent_loop` 接缝的 DeepSeek Harness 提供方：stdio JSON-RPC 传输、按会话复用的运行时池、容器化的会话工作区、审批/提问桥接、通知 → `AgentEvent` 映射。 |
| **aria-agent-plugin** | 插件注册表：manifest、接缝键/角色、依赖拓扑排序、环与 core 唯一性校验、冻结快照。 |
| **aria-agent-tools** | 内置工具族：fs、shell、jobs、terminal（`pty`）、skills、web（`web`）、ask_user、plan、todo、memo。 |
| **aria-agent-governance** | 出站判定与 `${credential}` 替换、JSONL 审计、用量计量、工具输出投影、加密凭据库、空闲检测、配额守卫与检查点。 |
| **aria-agent-rsi** | 递归自我改进：账本入账、确定性提案器、重放评分、带版本号的手册、有回执的真实重跑、共享技能目录与 sweep。 |
| **aria-agent-egress-proxy** | `network` 强制模式下的无密钥 sidecar：经 `/internal/egress/*` 回控制面，用来源 IP 解析租户，批量上报审计。 |
| **aria-agent-orchestrator** | 子智能体（进程内 fork）、智能体团队（任务 DAG）、定时任务（单飞 ticker）。 |
| **ariacompute-agent** | UniFFI `cdylib`（`libaria-agent_ffi`）：云端 API 客户端 —— `AriaAgent` / `Session` / `run` / `runStreamed` / `memorize` / `recall`。 |
| **aria-agent-cloud** | axum 服务：Postgres + pgvector（元数据**与**上下文），OpenAI beta Agents API。`/v1/agents`、`/v1/agents/sessions`、SSE `/v1/agents/sessions/{id}/events/stream`。 |
| **bindings** | `bindings/swift`（SwiftPM）与 `bindings/kotlin`（Android）。 |
| **sdk/js** | npm `@ariacompute/agent` —— beta Agents API 的 TypeScript/JavaScript 客户端（`Agent`、`run`、`runStreamed`、`tool`、`Session`）。 |
| **sdk/python** | pip `ariacompute-agent` —— beta Agents API 的 Python 客户端（`Agent`、`Runner`、`function_tool`、`Session`）。 |

> **存储边界：** **云端**把对话 / 长期上下文保存在 Postgres + pgvector
>（`context_fragments`，按 principal 分片）—— pgvector 为必需，缺少则启动失败。
> SDK 的 `local` 后端则在端侧保留一份 aria memo（SQLite）副本。

<div align="right">

[![][back-to-top]](#readme-top)

</div>

## 🚀 快速开始

```bash
# 1. 构建
cargo build --workspace

# 2. 测试
cargo test --workspace

# 3. lint（警告即错误）
cargo clippy --workspace --all-targets -- -D warnings

# 4. 生成 Swift/Kotlin 绑定（需先构建 cdylib）
# = cargo run -p aria-agent-ffigen
just ffi

# 5. 本地启动 pgvector，然后用 cargo run 运行云端 API
[ -f .env ] || cp .env.example .env  # 先在 .env 中设置 GATEWAY_API_KEY
set -a
source ./.env
set +a

# 使用不冲突的宿主机端口 55432；localhost:5432 可能是普通 Postgres
docker rm -f aria-agent-pgvector >/dev/null 2>&1 || true
docker run -d --name aria-agent-pgvector \
  -e POSTGRES_USER="${POSTGRES_USER:-postgres}" \
  -e POSTGRES_PASSWORD="${POSTGRES_PASSWORD:-postgres}" \
  -e POSTGRES_DB="${POSTGRES_DB:-agent}" \
  -p 55432:5432 \
  pgvector/pgvector:pg16
until docker exec aria-agent-pgvector pg_isready -U "${POSTGRES_USER:-postgres}" -d "${POSTGRES_DB:-agent}" >/dev/null 2>&1; do sleep 1; done

# .env 中的 DATABASE_URL 使用 compose 主机名 `postgres`；本地 cargo 改连 pgvector
export DATABASE_URL="postgres://${POSTGRES_USER:-postgres}:${POSTGRES_PASSWORD:-postgres}@localhost:55432/${POSTGRES_DB:-agent}"
cargo run -p aria-agent-cloud
```

> 每次运行都会重建该临时 pgvector 容器；表结构由 `ensure_schema` 在启动时创建。
> 若 55432 被占用，请同时修改 `-p` 与 `DATABASE_URL`。
>
> `.env.example` 里 `DSH_SANDBOX=1`，所以第一次 `cargo run` 还要求本地已有
> `ariacompute/agent-dsh-sandbox:latest`：先跑一次 `just sandbox-image` 或
> `docker pull ariacompute/agent-dsh-sandbox:latest`，或设
> `DSH_SANDBOX=0` 做纯本地运行——此时 harness 仍是宿主子进程，唯一的边界是 dsh 的权限档。

<div align="right">

[![][back-to-top]](#readme-top)

</div>

## 🧰 命令行

`aria-agent` 可执行文件（crate `aria-agent-cloud`）既是云端服务（默认子命令
`serve`），也是可自更新的命令行工具。CLI 配置存放在配套的
`~/.ariacompute/agent-cli.yml`（可用 `ARIA_COMPUTE_HOME` 覆盖主目录）。

```bash
# 交互式选择 Releases 源（默认 github，或 gitee）。
# 选择会作为 `upgrade_url` 写入 ~/.ariacompute/agent-cli.yml。
aria-agent setup
# 1) github  -> https://github.com/ariacompute
# 2) gitee   -> https://gitee.com/ariacompute

# 查看当前 CLI 配置状态。
aria-agent setup --status

# 删除 CLI 配置文件。
aria-agent setup --clear

# 从 Releases 自更新本程序与 libaria-agent_ffi。
# 读取 agent-cli.yml 中的 `upgrade_url`；用 --url 可临时覆盖。
aria-agent upgrade        # 最新稳定版
aria-agent upgrade 0.7.2  # 指定版本
aria-agent upgrade --url https://github.com/ariacompute

# 启动云端 HTTP 服务（默认子命令）。读取 agent-cli.yml，并把
# ARIA_AGENT_FFI_LIB 指向 ~/.ariacompute/lib。
aria-agent serve
# --port <n>  监听端口（默认：CLOUD_PORT 环境变量或 3000）
aria-agent serve --port 3000
```

> `serve` 子命令同样会读取 `~/.ariacompute/agent-cli.yml`，并将
> `ARIA_AGENT_FFI_LIB` 指向 `~/.ariacompute/lib`（`upgrade` 把
> `libaria-agent_ffi` 安装在此处），方便原生 SDK 找到该 cdylib。

<div align="right">

[![][back-to-top]](#readme-top)

</div>

## 🛳 部署

云端服务自带 `Dockerfile` 与 `docker-compose.yml`，可一键部署（Postgres +
`aria-agent` axum 服务）。所有配置都通过本地 `.env` 文件提供。

### 1. 配置

复制模板并修改取值：

```bash
cp .env.example .env
```

| 变量 | 默认值 | 说明 |
|------|--------|------|
| `POSTGRES_USER` / `POSTGRES_PASSWORD` / `POSTGRES_DB` | `postgres` / `postgres` / `agent` | Postgres（pgvector）账号与库：元数据 **与** 上下文记忆。 |
| `DATABASE_URL` | `postgres://postgres:postgres@postgres:5432/agent` | 连接串。主机名 `postgres` 即 compose 服务名。 |
| `AGENT_HARNESS` | `dsh` | 本轮运行时：`dsh`（DeepSeek Harness）或 `native`（内置 Rust 循环）；未知取值启动即失败。 |
| `DSH_BIN` | `/opt/dsh/bin/dsh` | 宿主侧运行时可执行文件，仅在 `DSH_SANDBOX=0` 时使用；沙箱模式在容器内执行 `DSH_SANDBOX_BIN`。缺失即给出可操作报错，绝不降级。 |
| `DSH_PROVIDER` | `deepseek-official` | dsh 内部的 provider 路由。aria 原样透传；未知路由会在 harness 内失败，而不是被改写。 |
| `DSH_HOME_ROOT` | `/app/.aria/dsh` | 每租户/每会话 `DSH_HOME` 的根目录（未设置时取 `.aria/dsh`）。 |
| `DSH_PLUGINS` | _（空）_ | 逗号分隔的外部 dsh 插件 spec，启动时一次性安装到 golden profile seed，由所有会话继承（ADR-0030）：`file:/opt/dsh-plugins/my-plugin`（本地离线 bundle）或 registry spec（如 `@scope/name@1.2.3`，需要 pnpm/`DSH_PRIMARY_RUNTIME`）。`file:` 必须为绝对路径。安装失败即启动失败，绝不静默丢弃。由同一 spec 列表构建的完整 seed 会在重启时直接复用，不再重跑 pnpm；删除 seed 目录可强制重装。 |
| `DSH_PLUGIN_SEED` | `<DSH_HOME_ROOT>/plugin-seed` | 预装 golden `profiles/sdk` 树的目录。若已存在（例如烘焙进镜像）且 `DSH_PLUGINS` 为空，则直接加载；显式设置的路径不存在时启动失败。 |
| `DSH_PLUGIN_PNPM_COMMAND` | _（空）_ | 离线 pnpm 可执行文件的绝对路径，仅前置到 seed 准备子进程的 `PATH`。上游 `DSH_PRIMARY_RUNTIME` 同样会透传给包管理操作。 |
| `DSH_POOL_MAX` | 启动时推导 | 每租户 dsh 运行时硬上限。未设置时启动阶段按宿主在线 CPU 与总内存推导：`max(1, min(floor(online_cpus / DSH_POOL_RUNTIME_CPU), floor(MemTotal / DSH_POOL_RUNTIME_MEMORY)))`。显式正整数覆盖推导值（`0` 钳制为 `1`），非法值告警后回退推导。`container` 作用域的容器配额不会自动缩小这个宿主推导值，需要时应显式设置。运行期间该硬上限不变，实际池上限在下限与该上限之间调整。 |
| `DSH_POOL_MIN` | `1` | 动态下限，必须 `>= 1` 且 `<=` 生效的 `DSH_POOL_MAX`。 |
| `DSH_POOL_RUNTIME_CPU` / `DSH_POOL_RUNTIME_MEMORY` | `1.0` / `1g` | 仅在 `DSH_POOL_MAX` 未设置时用于推导默认上限的单 runtime 预算，不改变 `DSH_SANDBOX_*` 的实际限额。内存预算未显式设置时跟随 `DSH_SANDBOX_MEMORY`，推导出的上限不会超过沙箱真实可用内存。 |
| `DSH_POOL_DYNAMIC` | `1` | 在硬上限下动态调整池上限，采样 CPU 与内存并应用到每个租户池；`0` 使用静态上限且不启动采样。 |
| `DSH_POOL_LOAD_SCOPE` | `host` | `host` 采样宿主整体 CPU 负载与内存（宿主与 Docker Compose 默认；Compose 的 dsh 沙箱是 agent 容器 cgroup 之外的兄弟容器）；`container` 为显式 opt-in，只采样本进程自身 cgroup。 |
| `DSH_POOL_SAMPLE_INTERVAL_SEC` | `10` | 动态采样间隔。 |
| `DSH_POOL_CPU_LOAD_LOW` / `DSH_POOL_CPU_LOAD_HIGH` | `0.50` / `1.00` | CPU 压力阈值：host 作用域为每在线 CPU 的 1 分钟 load average，container 作用域为配额核利用率。 |
| `DSH_POOL_MEMORY_LOW` / `DSH_POOL_MEMORY_HIGH` | `0.70` / `0.90` | 内存压力阈值；达到高压阈值时目标缩至 `DSH_POOL_MIN`，缩容仅按 LRU 回收空闲运行时，保留活跃 lease。 |
| `DSH_IDLE_TTL_SEC` | `900` | 池化运行时被回收前的空闲窗口（会话可凭 `DSH_HOME` 续用）。 |
| `DSH_THINKING_FILTER` | `enable` | `enable` 让 dsh 经本地代理访问网关，双向剥离 Anthropic `redacted_thinking` 块（内置 adapter 无法回放该块，第二轮会报 `UNSUPPORTED_CONTENT`），`thinking` 块保留；`disable` 直连网关。其它取值启动即失败。 |
| `AGENT_PERMISSION_PRESET` | `workspace_write` | 部署级的工具权限预设（`read_only` \| `workspace_write` \| `danger_full_access`），未知取值直接启动失败。dsh 自己决定会话模式，只在把某次写操作升级到 `danger-full-access` 前询问宿主，所以这一项就是部署方的回答：只有 `danger_full_access` 会批准，其它预设一律拒绝。在随附的沙箱镜像里，这次升级是 shell 工具唯一能跑起来的路径：镜像没有 `bwrap`，而 Docker 默认 seccomp 禁止它所需的 user namespace。容器加固不变，所以这里放宽的只是容器**内部**的执行范围，不是容器边界。 |
| `DSH_PERMISSION_MODE` | `workspace-write` | `AGENT_PERMISSION_PRESET` 的 dsh 作用域别名，仅在该项未设置且 `AGENT_HARNESS=dsh` 时生效。宿主模式会话（`DSH_SANDBOX=0`）与实时 dsh 测试直接用这一项。 |
| `DSH_SANDBOX` | `1` | 在容器里跑 harness，而不是宿主子进程（**默认开启**，失败即失败）。镜像缺失、工作区无法准备、harness 无法 attach 都会在启动时中止；没有宿主回退。`0` 是显式且会打日志的逃生门。 |
| `DSH_SANDBOX_IMAGE` | `ariacompute/agent-dsh-sandbox:latest` | 由 `just sandbox-image`（`docker build --target sandbox`）构建、或从发布拉取的镜像。**cloud 本身从不拉取**：本地必须已有，否则 preflight 失败。 |
| `DSH_SANDBOX_MOUNT` | `volume` | 会话工作区的承载方式：`volume`（命名卷 `aria-dsh-<tenant>-<session>`，DooD 下安全）或 `bind`（宿主路径；仅当控制面与守护进程同一文件系统，且该目录必须对 `DSH_SANDBOX_USER` 可写，本地可用 `DSH_SANDBOX_USER="$(id -u):$(id -g)"`）。 |
| `DSH_SANDBOX_ROOT` / `DSH_SANDBOX_BIN` | `/aria/session` / `/usr/local/bin/dsh` | 容器**内**的挂载点，以及容器**内**的 harness 可执行文件。宿主 `DSH_BIN` 与 `PATH` 从不透传。 |
| `DSH_SANDBOX_VOLUME_PREFIX` | `aria-dsh` | 每会话卷名前缀。卷可跨容器驱逐复用，并在空闲或成为孤儿且超过宽限期后由回收流程删除；回收只删除带标签的容器/卷，不会删除 bind 模式的宿主目录。 |
| `DSH_SANDBOX_CPUS` / `DSH_SANDBOX_MEMORY` / `DSH_SANDBOX_PIDS` | `1.0` / `1g` / `512` | harness 容器的资源预算，与 `SANDBOX_*` 相互独立——dsh 比一条 shell 命令重得多。 |
| `DSH_SANDBOX_USER` / `DSH_SANDBOX_HARDEN` | `10001:10001` / `1` | 镜像内的非 root 用户，以及丢弃全部 capability + `no-new-privileges`。user 留空表示沿用镜像自带用户。 |
| `DSH_RECLAIM_HEARTBEAT_SEC` / `DSH_RECLAIM_STALE_SEC` / `DSH_RECLAIM_GRACE_SEC` | `15` / `90` / `60` | dsh 沙箱回收：owner 心跳间隔、心跳被视为失效的时长（要求 `STALE_SEC >= 2 × HEARTBEAT_SEC`）、以及带标签容器/卷可被回收前的创建宽限期。 |
| `DSH_RECLAIM_INTERVAL_SEC` / `DSH_RECLAIM_ORPHAN_AGE_FACTOR` | `300` / `3` | 内置的定时扫描间隔（纯 compose 部署无需 agenthub 也能回收），以及对端实例资源被删除前必须达到的额外年龄：`STALE_SEC × ORPHAN_AGE_FACTOR`。agenthub 仍可通过管理员路由提前触发。 |
| `DSH_THINKING_FILTER_BIND` / `DSH_THINKING_FILTER_URL` | `127.0.0.1:0` / _（空）_ | 过滤器的监听地址，以及**容器**实际拨号的地址。容器里的 `127.0.0.1` 就是它自己，所以「沙箱 + 过滤器开启」必须两者都设（例如 `0.0.0.0:8787` 与 `http://172.17.0.1:8787`），否则启动失败。 |
| `DSH_THINKING_FILTER_MAX_TOKENS` | _（空）_ | 思考过滤器转发的 Anthropic Messages 请求（`/v1/messages`、`/anthropic/v1/messages`）中 `max_tokens` 的可选正整数上限。dsh 的 `deepseek-official` adapter 固定发送 `256000`，每模型上限更低的网关会返回 HTTP 400。设置后，凡 `max_tokens` 缺失、非数字或超过上限，都会替换为该上限。无论 `DSH_THINKING_FILTER` 与 `GATEWAY_BASE_URL` 如何配置，均在启动期解析：非正整数启动即失败；代理未启动时该上限被忽略并打警告日志。 |
| `DSH_THINKING_FILTER_REASONING_EFFORT` | _（空）_ | 思考过滤器转发的 Anthropic Messages 请求（`/v1/messages`、`/anthropic/v1/messages`）中 `reasoning_effort` 的可选单 token 覆盖值（例如 `medium`，用于缩短上游易截断的高强度思考流）。设置后，字段缺失则插入、已存在则替换。无论 `DSH_THINKING_FILTER` 与 `GATEWAY_BASE_URL` 如何配置，均在启动期解析：含空白的值启动即失败；代理未启动时该覆盖被忽略并打警告日志。 |
| `DSH_THINKING_FILTER_STREAM_RETRIES` | `0` | 上游 SSE 流失败或缺少 `message_stop` 时的重试次数（`0..=5`）；`0` 保持流式透传。非 0 时会先缓冲至 `message_stop` 再交给 dsh；每次重试都是一次新的上游请求（可能再次计费），若全部重试耗尽则原样转发最后一次缓冲的流，因此 dsh 仍可能看到被截断的回合。 |
| `DSH_CA_CERT` | _（空）_ | 额外根证书 PEM **bundle** 的路径。它叠加到思考过滤器的 TLS 根（`webpki-roots` 之上），并以 `NODE_EXTRA_CA_CERTS` 传给 `dsh`；沙箱模式下每个会话会把该文件上传到 `<DSH_SANDBOX_ROOT>/ca.pem`。网关由私有 CA 签发时必须设置；文件缺失、为空或没有 PEM 证书时启动即失败（PEM 在启动期解析，两种 `DSH_THINKING_FILTER` 模式一致）。见 `docs/intranet-deployment.md`。 |
| `GATEWAY_BASE_URL` / `GATEWAY_API_KEY` / `GATEWAY_MODEL` | `https://gateway.ariacompute.com` / `your-api-key`（占位） / `ariacompute/ariamodel` | **两种运行时（`dsh` 与 `native`）共用**的模型网关配置。该值是网关根地址或已带 `/v1` 的 API 基址；`native` 追加 `/v1/chat/completions`（值已以 `/v1` 结尾时为 `/chat/completions`），`dsh` 在值以 `/v1` 结尾时直连 `/v1/messages`，否则追加 `/anthropic/v1/messages`。不再回退 `OPENAI_*`。`dsh` 通过子进程白名单接收这些值。仅 stub/离线可留空。 |
| `AGENT_CLOUD_API_KEY` | `your-api-key`（占位） | 引导/管理员密钥。设置后作为 Admin principal（以 `Authorization: Bearer <key>` 或 `ApiKey <key>` 携带）；管理员可经 `POST /v1/api-keys` 发放租户密钥。无有效密钥的请求返回 `401`。模板里是占位值，务必替换；留空则为开放模式（`default` 租户）。 |
| `API_KEY_CACHE_TTL_SEC` | `60` | 已解析 API key 在重新到 Postgres 校验前的缓存时长（秒）。 |
| `AGENT_RSI_ENABLED` / `AGENT_RSI_AUTO_PROMOTE` | `true` / `false` | 递归自我改进总开关与受控部署用的自动放行闸门。设 `AGENT_RSI_ENABLED=false` 时：不入账、不建 sweep，一轮对话只保留单个持久化 sink。 |
| `AGENT_RSI_SWEEP_SECS` / `AGENT_RSI_SWEEP_THRESHOLD` / `AGENT_RSI_DOMAIN` | `0` / `3` / `default` | 进程内 sweep 间隔（`0` 表示由外部 cron 调 `POST /v1/rsi/sweep`）、触发一次 sweep 所需的累计不健康轮次、以及进程内定时器 sweep 所用的业务域。 |
| `AGENT_RSI_SKILLS_DIR` | _(空)_ → `~/.ariacompute/skills` | 唯一的共享技能目录：晋升写入、`FilesystemSkills` 扫描、dsh 工作区链入都用它。留空时先取 `$ARIA_COMPUTE_HOME/skills`，否则取 `$HOME/.ariacompute/skills`。 |
| `AGENT_RSI_REAL_RERUN` / `AGENT_RSI_RERUN_TIMEOUT_MS` | `false` / `600000` | 第二道验证闸门：把一条历史任务在候选手册下真实跑一轮模型。因为花钱所以默认关闭；每次尝试都会把 token、步数、耗时与结论写进 `rsi_reruns`，探针不挂工具，因此没有沙箱副作用。超时按 inconclusive 处理，绝不放行。 |
| `A2A_DEFAULT_AGENT` | _(空)_ | 裸 `/a2a` 端点与 well-known 卡背后的智能体。留空（或填了不存在的 id）只表示「没有默认」：这两条路由回 `agent_not_found`，`/v1/agents/{id}/a2a` 仍可用。 |
| `A2A_PUBLIC_URL` | _(空)_ → `http://127.0.0.1:<port>` | 卡里公布的源站（`url = {A2A_PUBLIC_URL}/a2a`）。卡无法从被代理的请求推断外部地址，所以真实部署必须设；回落 loopback 时启动会打 warn。 |
| `A2A_CARDS_FILE` | _(空)_ | JSON 文件，覆盖卡的 `description` 与 `skills`（camelCase）。不配置时卡写 `"{name} (A2A agent)"` 并只提供一条中性的 `chat` 技能。文件格式错误会**启动失败**。 |
| `A2A_PUSH_ALLOW_HOSTS` | _(空)_ → 仅公网目标 | 逗号分隔的 push 目标放行名单，仅用于**非公网**地址：`host`（任意端口）或 `host:port`（IPv6 可写 `::1` 或 `[::1]`）。留空即拒绝 loopback / 私网 / link-local / 云元数据目标，注册时判一次、每次 POST 前再判一次——后一次还会解析域名，指向这些地址的公共域名同样被拒。只有确实要往内网推的部署才填；非空启动会打 warn。 |
| `AGENTHUB_BASE_URL` | _(空)_ → 桥关闭 | **容器**访问 agenthub 的源站（仓库 compose 用 `http://host.docker.internal:3500`）。留空即完全关闭 MCP 桥。它不是宿主的 `localhost`（那是容器自己），因此 `docker-compose.yml` 用 `extra_hosts` 把该名字映射到宿主网关；纯 Linux Engine 必须要有这条映射。 |
| `AGENTHUB_MCP_BRIDGE_BASE_URL` | _(空)_ → 从 `AGENTHUB_BASE_URL` 推导 | **dsh 子进程**访问同一个 agenthub MCP 桥的源站。留空时原样继承 `AGENTHUB_BASE_URL`，保留 `host.docker.internal` 别名；运行时会自动把该别名映射进 dsh 沙箱。沙箱使用其他网络或代理时显式设置。`AGENTHUB_BASE_URL` 非空即启用该桥；资源列表留空时发现全部 MCP 资源。 |
| `AGENTHUB_API_KEY` / `AGENTHUB_API_KEY_FILE` | _(空)_ | 以 `Authorization: Bearer` 携带的 agenthub 凭据。字面值优先；文件形式每次调用都重读，便于不重启轮换。两种方式下 key 都必须对资源**有授权**：未授权的资源返回 `404`，桥就注册不到任何工具。 |
| `AGENTHUB_MCP_RESOURCES` / `AGENTHUB_TIMEOUT_MS` | _(空)_ / `30000` | 可选的资源 id 逗号白名单（留空表示发现 agenthub 对该凭据可见的全部 MCP 资源，`agenthub.distribution` 绑定仍会追加），以及 `tools/list` 与 `tools/call` 的单次超时（毫秒）。资源 id 只接受 agenthub 自身的形状——`[A-Za-z0-9._-]`、1–64 字符、且不是 `.` 或 `..`——因为它会被拼进 `tools/list` 的 URL；白名单与消息元数据里不合规的绑定都会告警丢弃。资源发现只扩大工具面，**不扩大免审批范围**：只读 MCP 短名单是 `(agentmem 资源, 工具)` 成对定义的，仅规范的 `agentmem` id 与此处显式列举的 agentmem 命名空间 id 准入那七个只读工具名（且仅当此处只钉住单个 agentmem id 时，dsh 裸工具名才按只读处理）；列举非 agentmem 资源或由发现/A2A 绑定带来的资源，其 `query` / `path` 等同名工具都不会获得只读准入。 |
| `ARIA_WEB_SEARCH_URL` | _(空)_ → `web_search` 不可用 | 搜索端点模板，必须含 `{query}`（`{limit}` 可选），query 会百分号编码；端点需返回 `{"title", "url", "snippet"}` 的 JSON 数组，或把同样的数组放在顶层 `results` 键下（Scaff 即此格式）。留空则 `web_search` 不可用，`web_fetch` 照常可用。端点本身必须**公网可达**：`web_search` 会跑与 `web_fetch` 相同的公网闸门（拼写与解析地址），两者还都要过受治理的出网白名单。仓库发运的 `.env` 模板把它指向公网免密钥的 Scaff Search（`https://search.scaff.dev/api/search?q={query}&num={limit}`）；实际部署请替换或清空。 |
| `RUST_LOG` | `info` | Rust 日志级别：`error` \| `warn` \| `info` \| `debug` \| `trace`。 |
| `CLOUD_BIND_HOST` / `CLOUD_PORT` | `127.0.0.1` / `3000` | 对 `cloud` 服务**直连**暴露的主机地址与端口（容器内始终监听 3000）。模板默认绑回环，照抄不会把读写 API 暴露到局域网；只有确有其它主机直连需求时才设 `CLOUD_BIND_HOST=0.0.0.0`。正常流量走 nginx。 |
| `DOCKER_HOST` | `unix:///var/run/docker.sock` | sandbox 使用的 Docker Engine API 端点（DooD）。可改为远程 / DinD 守护进程。 |
| `ARIA_DOCKER_SOCKET` | _(未设置)_ | 显式指定 sandbox socket 路径，优先于自动探测（如 macOS 的 `~/.docker/run/docker.sock`）。 |
| `DOCKER_GID` | `998` | 宿主 `docker` 组（拥有 `/var/run/docker.sock`）的 GID。运行期镜像会重建该组并把非 root 用户 `aria` 加入，从而无需 `root` 即可访问 socket。 |
| `SANDBOX_CPUS` | `1.0` | 每个工具的 sandbox CPU 上限（如 `1.0`、`0.5`）。通过 Engine API 作用于 Docker 与 Kata。 |
| `SANDBOX_MEMORY` | `512m` | 每个工具的 sandbox 内存上限，可读单位（`512m`、`1g` …）。作用于 Docker 与 Kata；Cube 为 best-effort。 |
| `SANDBOX_PIDS_LIMIT` | `256` | sandbox 内最大进程数（pids cgroup）。作用于 Docker 与 Kata；Cube 为 best-effort。 |
| `NGINX_PORT` | `80` | `nginx` 反向代理对外暴露的主机端口（转发到 `cloud:3000`）。 |
| `THINKING_FILTER_PORT` | `8787` | sandbox 思考过滤器发布到主机的端口（容器内始终监听 8787）。它必须与 `DSH_THINKING_FILTER_URL` 里的端口一致——工具容器是经**主机**访问过滤器的，所以两者要一起改；同一台机器上已有别的栈占用 8787 时改这里。 |
| `ARIACOMPUTE_BROWSER_ENGINE` | `chromium` | 浏览器 run 启动时的引擎（`obscura` \| `chromium` \| `camoufox` \| `lightpanda`）。未识别的值——包括已移除的 `servo` / `gosub`——回落 Chromium，不会让启动失败。 |
| `ARIACOMPUTE_BROWSER_IMAGE_<KIND>` | _(未设置)_ | 浏览器 sandbox 按引擎的镜像覆盖；`<KIND>` ∈ `OBSCURA` / `CHROMIUM` / `CAMOUFOX` / `LIGHTPANDA`（如 `ARIACOMPUTE_BROWSER_IMAGE_CHROMIUM=my/playwright:latest`）。缺省回退内置默认值。 |

> `.env` 已被 git 忽略；`.env.example` 是提交到仓库的模板。Compose 会自动加载
> `.env` 做变量替换，且 `cloud` 服务通过 `env_file` 直接读取它，因此容器进程能
> 拿到每一个变量。

> **Web 工具、出网策略与代理。** 只有租户 egress 策略确实能到达某个**公网**主机时
> （`allowlist` 有公网拼写的条目，或 `denylist`），才会挂载 `web_fetch` /
> `web_search`；默认的 `deny_all` 下整族不注册，因为每次调用都只会被拒。agent
> 组装会从 `/v1/governance/egress-policy` 的存储播种该策略，运行时收紧同样作用于下一个
> agent。web provider 与 A2A push 都调用
> `no_proxy()`：**有意忽略 `HTTP(S)_PROXY`**，否则代理会替进程解析目标域名，把目标
> 挪到公网闸门之外。经代理出网的企业部署必须放行这两条直连。

> **客户端密钥一致性。** 每个客户端（例如用 `-PagentCloudApiKey=...` 构建的 cockpit
> Android App）会把 `AGENT_CLOUD_API_KEY`（或经 `POST /v1/api-keys` 发放的密钥）原样
> 作为 `Authorization: Bearer <key>` 发送。该密钥必须是**本服务端有效**的密钥，**或者**
> 当本项为**空**（开放模式）时，客户端也**完全不发送**密钥。服务端不认识的密钥（例如
> `ak_live_x` 这类占位值）会返回 `401`。请保证本服务端密钥与所有客户端的密钥
> **保持一致（同一有效密钥）或同时留空。**

### 2. 构建

`cloud` 服务使用 `ariacompute/agent-cloud` 镜像。你可以手动构建，也可以让 compose 帮你
构建——两种方式生成的是同一个镜像。

**已发布镜像。** 每次发布都会把四个服务镜像按 `linux/amd64` 与 `linux/arm64`
推到三个仓库，发布名统一为 `ariacompute/agent-` 前缀（`agent-cloud`、
`agent-dsh-sandbox`、`agent-dsh-sandbox-base`、`agent-egress-proxy`），
标签为发布 tag 与 `latest`：

```bash
docker pull ariacompute/agent-cloud:<tag>                 # DockerHub
docker pull quay.io/ariacompute/agent-dsh-sandbox:<tag>   # Quay.io
docker pull ghcr.io/ariacompute/agent-egress-proxy:<tag>  # GHCR
```

同一次发布还会构建**四个浏览器镜像**——它们就是 `BrowserCatalog` 默认拉取的引用，
因此从未本地构建过镜像的部署也能直接用 `browser_*`：

```bash
docker pull ariacompute/agent-browser-chromium:latest
docker pull ariacompute/agent-browser-camoufox:latest
docker pull ariacompute/agent-browser-lightpanda:latest
docker pull ariacompute/agent-browser-obscura:latest
```

这四个用会移动的 `latest` 标签（catalog 就是这么写的），per-arch 标签仍带发布 tag，
可追溯回具体发布。要固定别的引用用 `ARIACOMPUTE_BROWSER_IMAGE_<KIND>`。原先的
`servo` / `gosub` 引擎已移除：镜像里只有 runner、没有引擎本体，`navigate` /
`extract` 本来就不可能工作。

compose 与 `just` 用的是同一套本地镜像名，拉下来的镜像无需改名：直接拉 `:latest`
即可运行，或把 `:<tag>` 重打为 `:latest`。egress sidecar 以
`ariacompute/agent-egress-proxy:local` 构建与引用，因此拉取的 `:latest` 需重打为
`:local`。需要固定单个架构时，也可用发布的 `:<tag>-amd64` / `:<tag>-arm64` 标签。

**方式 A — 手动构建，再 `up`（复用已构建镜像）：**

```bash
docker build \
  --network=host \
  --build-arg BUILD_PROXY=http://127.0.0.1:7897 \
  --build-arg NPM_REGISTRY=https://registry.npmjs.org \
  --build-arg DOCKER_GID=$(stat -c '%g' /var/run/docker.sock) \
  -f Dockerfile -t ariacompute/agent-cloud .
docker compose up
```

**方式 B — 由 compose 构建并运行：**

```bash
export BUILD_PROXY=http://127.0.0.1:7897  # 可选；不设置则直连公网
export DOCKER_GID=$(stat -c '%g' /var/run/docker.sock)
docker compose build --build-arg NPM_REGISTRY=https://registry.npmjs.org cloud
docker compose up
```

构建参数（均为可选）：

| 参数 | 默认值 | 说明 |
|------|--------|------|
| `BUILD_PROXY` | _(空)_ | 构建期内 `apt`/`cargo`/`git` 使用的 HTTP(S) 代理。留空 ⇒ 直连公网。配合 `--network=host`（或 compose 的 `build.network: host`），使构建容器内 `127.0.0.1` 即宿主机侧代理（如 `127.0.0.1:7897` 的 Clash）。 |
| `DOCKER_GID` | `998` | 拥有 `/var/run/docker.sock` 的宿主机 `docker` 组 GID；非 root 的 `aria` 用户加入该组后即可访问挂载的 socket。 |
| `APT_MIRROR` | `mirrors.aliyun.com` | apt 镜像源 *主机名*（如 `mirrors.tuna.tsinghua.edu.cn`、`mirrors.ustc.edu.cn`）。 |
| `NPM_REGISTRY` | `https://registry.npmjs.org` | 两个 dsh 阶段安装 `@deepseek-ai/dsh` 使用的 npm 源。 |
| `NODE_MIRROR` / `NODE_VERSION` | `https://nodejs.org/dist` / `24.22.3` | `dsh` 所需的 Node tarball 源与版本（>= 24.22.3）。 |
| `DSH_NPM_SPEC` | `@deepseek-ai/dsh@0.4.1-alpha.2` | `dsh` CLI 的 npm 包规格。 |

> 发布工作流显式传 `NPM_REGISTRY=https://registry.npmjs.org`，让 GitHub Runner
> 直连公共 npm。`BUILD_PROXY` 只配置 apt/cargo/git，不影响 npm。
>
> 构建使用 `network: host` 是 **Linux** 下访问 `127.0.0.1` 代理的要求。在 Docker
> Desktop（Mac/Windows）上构建阶段不支持 host 网络——请将代理监听在 `0.0.0.0`，
> 或不加 `network: host` 而改用可路由的宿主机地址作为代理。

### 3. 运行

```bash
docker compose up --build
```

#### API 冒烟测试

服务起来之后，可运行一次性 HTTP 冒烟测试（**不构建、不启动、不停止**，只探测已运行实例）。它加载与 `docker compose up` **同一份** `.env`（缺失时回退到 `.env.example`）以读取 `AGENT_CLOUD_API_KEY`，而 `BASE_URL` 通过命令行参数或环境变量传入：

```bash
bash scripts/test-api.sh --base-url http://localhost:3000
# 或：
BASE_URL=http://localhost:3000 bash scripts/test-api.sh
```

脚本会对每条路由（agents、sessions、memory、relations、subagents、api-keys、模型驱动的 `/events` 与 `/events/stream`，以及已识别但未实现的 `501` stub）断言状态码与关键 JSON 字段，打印 `TOTAL / PASS / FAIL / SKIP`，并以失败数作为退出码。单 agent 运行时的 subagent 子资源路由按 `404` 断言，不再跳过。`/events` 与 `/events/stream` 默认执行（需已配置模型网关）；`--events-test` / `EVENTS_TEST` 仅为兼容旧调用的空操作。

云端服务会等待 Postgres 健康后再启动；表结构（`agents` / `runs`）在启动时由
`ensure_schema` 自动创建，无需初始化脚本。API 可通过**任一**入口访问：

- **直连：** `http://localhost:3000`（或 `http://localhost:${CLOUD_PORT}`）——`cloud`
  服务端口，便于调试或不需要 nginx 时使用。
- **经 nginx：** `http://localhost:80`（或 `http://localhost:${NGINX_PORT}`）——`nginx`
  反向代理，转发到 `cloud:3000`（推荐入口，会附带 `X-Forwarded-*` 头且不缓冲 SSE 流式响应）。

`GET /healthz` 是存活探针：由 `cloud` 服务自身提供（无需 API key），`nginx` 将 `/healthz`
转发到上游，因此结果反映真实后端健康状态。`cloud` 的 compose 健康检查执行
`curl -fsS http://localhost:3000/healthz`，`nginx` 仅在 `cloud` 健康后才启动。

### 4. 生产环境部署

在 `.env` 中设置以下取值（真实密钥不要写进 `.env.example`）：

```dotenv
AGENT_CLOUD_API_KEY=<强随机 API 密钥>
POSTGRES_PASSWORD=<强随机密码>
AGENT_EGRESS_MODE=denylist
AGENT_PERMISSION_PRESET=danger_full_access
DSH_PERMISSION_MODE=danger-full-access
AGENT_CREDENTIALS_DIR=/app/.aria/credentials
AGENT_CREDENTIAL_MASTER_KEY=<强随机口令>
AGENT_RSI_SKILLS_DIR=/app/.aria/skills
A2A_DEFAULT_AGENT=agent-dsh
A2A_PUBLIC_URL=http://localhost:3000
ARIA_WEB_SEARCH_URL="https://search.scaff.dev/api/search?q={query}&num={limit}"
DSH_THINKING_FILTER_BIND=0.0.0.0:8787
DSH_THINKING_FILTER_URL=http://172.17.0.1:8787
DOCKER_GID=$(stat -c '%g' /var/run/docker.sock)
```

`AGENT_PERMISSION_PRESET=danger_full_access`（`DSH_PERMISSION_MODE` 是它的 dsh
作用域别名）是这里让工具层真正可用的取值。dsh 在沙箱镜像里跑的是自己的
`workspace-write` 模式，但该后端需要 `bwrap`，镜像并不提供，而 Docker 默认 seccomp
又禁止它所需的 user namespace。保持默认的 `workspace_write` 时，每次 `bash` 调用都会
向宿主申请升级，`/v1` 桥回答 `DenyAll`（该接口没有真人通道），命令因此从不执行；
改成 `danger_full_access` 后同一次升级被回答 `AutoAllow`，`/v1` 的 turn 就能真正执行。
A2A 不受影响：dsh 照样发请求，`PausingHitl` 把任务停在 `input-required`，直到
`tasks/resume` 给出决定——审批在那里仍然是真人决定。沙箱容器依旧加固
（`cap_drop=ALL`、`no-new-privileges`、非 root uid 10001），所以放宽的只是容器**内部**
的执行范围，不是容器边界；不需要沙箱内工具的部署保持 `workspace_write`，得到的是拒绝。

`A2A_DEFAULT_AGENT=agent-dsh` 把裸 `/a2a` 指向已预置的 `agent-dsh` 智能体。
well-known 卡片取该智能体的显示名与 `{name} (A2A agent)` 描述，因此预置值对外
发布为 `Agent DSH` / `Agent DSH (A2A agent)`。id 不存在时这两条路由仍返回
`agent_not_found`，按智能体 id 访问的 `/v1/agents/{id}/a2a` 不受影响。

`ARIA_WEB_SEARCH_URL` 使用公网免密钥的 Scaff Search 端点，`web_fetch` 与
`web_search` 均可用；留空则只保留 `web_fetch`。对外暴露服务前请把上面两处占位值
（`AGENT_CLOUD_API_KEY` 与 `POSTGRES_PASSWORD`）换成真实值。

compose 文件已包含对应挂载与端口：`~/.ariacompute/skills:/app/.aria/skills`、
`credentials:/app/.aria/credentials` 和 `8787:8787`。先准备宿主技能目录（属主
`10001:10001`），沙箱镜像若本地没有先构建一次（cloud 从不自动拉取），然后构建并
启动 cloud 镜像：

```bash
# 1) 准备宿主技能目录：容器内 aria 用户的 uid/gid 为 10001，必须拥有该目录
mkdir -p ~/.ariacompute/skills
docker run --rm -v "$HOME/.ariacompute/skills:/skills" alpine:3.21 chown 10001:10001 /skills

# 2) 沙箱镜像：cloud 从不自动拉取，本地没有时先构建一次
just sandbox-image

# 3) 构建 cloud 镜像：NPM_REGISTRY 指定可达的 npm 源；BUILD_PROXY 可留空；CARGO_MIRROR 让 cargo 绕开 index.crates.io（经代理批量抓取稀疏索引会挂住）；DOCKER_GID 必须等于宿主机 docker.sock 的属组
docker build \
  --network=host \
  --build-arg BUILD_PROXY=http://127.0.0.1:7897 \
  --build-arg CARGO_MIRROR=sparse+https://mirrors.ustc.edu.cn/crates.io-index/ \
  --build-arg NPM_REGISTRY=https://registry.npmjs.org \
  --build-arg DOCKER_GID=$(stat -c '%g' /var/run/docker.sock) \
  -f Dockerfile -t ariacompute/agent-cloud .

# 4) 启动 postgres / cloud / nginx
docker compose up -d
```

验证：

```bash
curl -fsS http://localhost:3000/healthz
curl -fsS -H "Authorization: Bearer <AGENT_CLOUD_API_KEY>" \
  http://localhost:3000/v1/governance/status  # credentials_configured: true
curl -fsS http://localhost:3000/.well-known/agent-card.json  # url = http://localhost:3000/a2a
docker compose exec -T cloud sh -c 'touch /app/.aria/skills/.probe'
ls -l ~/.ariacompute/skills/.probe  # 宿主可见，容器重启后仍在
docker compose exec -T cloud rm -f /app/.aria/skills/.probe
```

`GET /v1/governance/egress-policy` 在没有存储行时返回 revision 1 的虚拟 `deny_all`，
这是「无存储行」基线，而不是生效的 env 策略：此时 agent 组装使用的是 `AGENT_EGRESS_MODE=denylist`。可用
`select count(*) from egress_policies` 返回 `0` 来确认。

### 5. 上下文存储（PostgreSQL + pgvector）

对话/长期上下文保存在 Postgres 的 `context_fragments` 表（`vector(256)` +
HNSW 余弦索引），按 `principal_id` 分片。compose 使用
`pgvector/pgvector:pg16` 镜像；服务启动时会执行
`CREATE EXTENSION IF NOT EXISTS vector` 并校验，缺少扩展时**直接启动失败**
（不做关键词降级）。

SDK 的 `local` 后端通过 `aria-memo` CLI 在端侧保留 aria memo（SQLite）副本，不受此约束。

### 6. 通过 Docker socket 的 sandbox

当 agent 调用需要隔离的工具时，云端服务通过 Docker **Engine API**（默认的
`docker` sandbox provider）拉起一个短生命周期容器来执行。该方式对齐 playground：
`cloud` 容器挂载**宿主** Docker socket（`/var/run/docker.sock`，DooD），直接访问
宿主守护进程——**镜像内不安装 `docker` CLI**。

端点由 `DOCKER_HOST` 控制（默认 `unix:///var/run/docker.sock`），因此你可以不改
代码地改为指向远程守护进程或 Docker-in-Docker 边车（如 `tcp://dind:2375`）。
工具容器运行在宿主守护进程上，命名为 `aria-sandbox-<uuid>`，会话结束时会被强制
移除。

连接在**首次 sandbox 调用时惰性建立**，因此守护进程缺失只会让工具执行报错，而不
会导致启动 panic。`DOCKER_HOST` / `ARIA_DOCKER_SOCKET` 未设置时，会按顺序探测常见
socket 路径——包括 `~/.docker/run/docker.sock`（**macOS Docker Desktop** 的默认位置，
`/var/run/docker.sock` 只有在开启 Docker Desktop 的「默认 socket」选项后才存在）、
Colima（`~/.colima/default/docker.sock`）以及 rootless Podman 路径。

`cloud` 容器以非 root 用户 `aria` 运行。为访问挂载的 socket，它会加入一个 GID 由
`DOCKER_GID`（默认 `998`）指定的 `docker` 组，该 GID 必须与宿主上拥有
`/var/run/docker.sock` 的组一致（`stat -c '%g' /var/run/docker.sock`，常为 998 或
999）。若不一致，可用 `docker compose build --build-arg DOCKER_GID=<gid>` 重新构建，
或在 compose 中回退为 `user: root`。若想彻底关闭 sandbox，只需注释掉
`/var/run/docker.sock` 的挂载卷（`DOCKER_GID` 构建参数随之失效）。

> 挂载宿主 socket 等于把宿主 Docker 的 root 级控制权交给了 cloud 容器，请仅在
> 受信任的单租户部署中使用。若需更强隔离，可将 `DOCKER_HOST` 指向独立守护进程
> （DinD / 远程）。

#### 自动探测 `DOCKER_GID`

`.env` 中的 `DOCKER_GID` 必须与宿主上拥有 socket 的组一致。可一次性读出并写回
`.env`：

```bash
DOCKER_GID=$(stat -c '%g' /var/run/docker.sock)
sed -i "s/^DOCKER_GID=.*/DOCKER_GID=$DOCKER_GID/" .env
echo "DOCKER_GID set to $DOCKER_GID"
```

随后重新构建，使运行期镜像采用新的组：
`docker compose build --build-arg DOCKER_GID=$DOCKER_GID`。

#### sandbox 资源限制

每个工具容器都受 `SANDBOX_CPUS`、`SANDBOX_MEMORY`、`SANDBOX_PIDS_LIMIT`
限制（见上表）。**Docker** 与 **Kata** provider 直接经 Engine API 下发
（`HostConfig` 的 `NanoCpus`、`Memory`、`PidsLimit`）；**Kata** 还会让容器运行在
`kata` runtime 下。**Cube** provider 则映射为 best-effort 的 `cube` CLI 参数
（`--cpus` / `--memory`），可能需要按你部署的 Cube 运行时调整。取值非法时会回退
默认值并记录告警，因此服务总能正常启动。

### 7. 数据卷

| 卷 | 存储后端 | 用途 |
|----|----------|------|
| `pgdata` | Postgres（pgvector） | `agents` / `runs` 元数据 **与** `context_fragments`（上下文记忆）。 |

### 8. 内网 / 气隙部署

内网部署不需要改代码，但有三处默认值假设你能访问公网：沙箱镜像从 apt + npm
构建、思考过滤器只信任 `webpki-roots`、出网默认 `deny_all`。

* **沙箱镜像**——可在联网主机上直接拉发布镜像
  （`docker pull ariacompute/agent-dsh-sandbox:latest`），也可用镜像源在线构建
  （`--build-arg APT_MIRROR=…`、`NPM_REGISTRY=…`、`NODE_MIRROR=…`），或先构建一次
  `Dockerfile.sandbox-base`，再用本地 npm 缓存：
  `--build-arg DSH_BASE_IMAGE=ariacompute/agent-dsh-sandbox-base:latest --build-arg DSH_OFFLINE=1 --network=none`。
* **私有 CA**——把 PEM bundle 挂进 `cloud` 容器并设置 `DSH_CA_CERT`。它同时作用于
  过滤器和 `dsh` 子进程；不提供 `NODE_TLS_REJECT_UNAUTHORIZED=0` 这种开关。
* **交付包**——`just offline-bundle` 收集全部默认镜像与沙箱镜像所需的 npm 缓存闭包；
  `just offline-verify` 校验 SHA-256，`just offline-load` 用 `docker load` 恢复
  （绝不 pull）。宿主机模式（`DSH_SANDBOX=0`）在 PATH 中有 Node 24 的情况下使用
  `just offline-wheels-host` 与 `just dsh-install-offline`，因为宿主机与镜像使用
  各自的离线缓存。
* **出网**——过滤器开启时模型流量由控制面发出；`DSH_THINKING_FILTER=disable`
  时需把网关主机加入 `AGENT_EGRESS_ALLOW`。

完整命令、气隙构建、验证清单与排障见
**[`docs/intranet-deployment.md`](docs/intranet-deployment.md)**。

<div align="right">

[![][back-to-top]](#readme-top)

</div>

## 🔨 开发

| 目标 | 作用 |
|---|---|
| `cargo build --workspace` | 构建全部 crate |
| `cargo test --workspace` | 运行 workspace 测试套件 |
| `just e2e` | 运行真实 socket 的 HTTP E2E 套件（可选 DB/Docker 场景缺依赖时跳过） |
| `cargo clippy --workspace --all-targets -- -D warnings` | 以警告即错误方式 lint |
| `just ffi` | 重新生成 Swift / Kotlin 绑定（需先构建 cdylib） |
| `cargo run -p aria-agent-cloud` | 运行云端 API（需 Postgres + OpenAI 密钥） |
| `aria-agent serve` | 启动云端 HTTP 服务（默认子命令） |
| `aria-agent setup` / `upgrade` | 配置 Releases 源 / 自更新二进制与 cdylib |

### E2E 测试

所有与 E2E 相关的 `just` 命令：

| 命令 | 作用 |
|---|---|
| `just e2e` | 运行真实 socket 的 HTTP E2E 套件（`cargo test -p agent-tests --test e2e_http`）；可选 DB/Docker 场景缺依赖时跳过。 |
| `just dsh-smoke` | 拉起脚本化假 `dsh`，校验 JSON-RPC 握手与回合帧序（`cargo test -p aria-agent-dsh --test stdio -- --nocapture`）；离线、无需凭据。 |
| `just dsh-e2e` | 用真实 `dsh` 跑一轮（`ARIA_DSH_E2E=1 cargo test -p aria-agent-dsh --test e2e_live -- --nocapture`）；需本地 `dsh` 以及 `GATEWAY_BASE_URL` / `GATEWAY_API_KEY`（可选 `GATEWAY_MODEL`）。该 `just` 任务只设置 `ARIA_DSH_E2E=1`；`just` 默认不加载 `.env`，请用下面两种方式之一加载。 |
| `just sandbox-image` | 构建 harness 镜像（`docker build --target sandbox -t ariacompute/agent-dsh-sandbox:latest .`）。沙箱启动前必须有；不会自动拉取。 |
| `just dsh-sandbox-e2e` | 在真实容器里完成 `initialize` 握手（`ARIA_DSH_SANDBOX_E2E=1 cargo test -p aria-agent-dsh --test sandbox_live -- --nocapture`）；需上面的镜像与 `GATEWAY_BASE_URL`（`initialize` 不调用模型，故 `GATEWAY_API_KEY` 可选），缺前两项之一会响亮地跳过。 |

**本地安装 `dsh`。** 镜像通过 npm CLI `@deepseek-ai/dsh`（0.4.1-alpha.2，需 Node >= 24.22.3）
把 `dsh` 装到 `/opt/dsh/bin/dsh`。本地同样安装：

```bash
cd <仓库根目录>
# 下载 Node 24.22.3+，将指定版本 npm CLI 安装到 .venv-dsh
mkdir -p .dsh-node
curl -fsSL https://nodejs.org/dist/v24.22.3/node-v24.22.3-linux-x64.tar.xz \
  | tar -xJ -C .dsh-node --strip-components=1
PATH="$PWD/.dsh-node/bin:$PATH" .dsh-node/bin/npm install --prefix "$PWD/.venv-dsh" -g \
  --allow-scripts=@deepseek-ai/dsh-subprocess-local,koffi,node-pty,protobufjs \
  @deepseek-ai/dsh@0.4.1-alpha.2
# 把 npm 生成的 `#!/usr/bin/env node` 软链替换为指向 .dsh-node/node 的包装脚本
rm -f .venv-dsh/bin/dsh
printf '#!/bin/sh\nSCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)\nAGENT_ROOT=$(CDPATH= cd -- "$SCRIPT_DIR/../.." && pwd)\nexec "$AGENT_ROOT/.dsh-node/bin/node" "$SCRIPT_DIR/../lib/node_modules/@deepseek-ai/dsh/lib/bin.js" "$@"\n' \
  > .venv-dsh/bin/dsh
chmod +x .venv-dsh/bin/dsh
test -x .venv-dsh/bin/dsh && echo "dsh ready"
```

`.env` 默认写的是镜像路径 `DSH_BIN=/opt/dsh/bin/dsh`。用上面的本地二进制覆盖它
（命令行临时覆盖，或直接修改 `.env`），然后用以下两种方式之一把 `.env` 加载进测试进程：

```bash
# shell source：DSH_BIN 覆盖要放在 source 之后
set -a; . ./.env; set +a; DSH_BIN="$PWD/.venv-dsh/bin/dsh" just dsh-e2e

# 或让 just 加载 .env：shell 中显式指定的 DSH_BIN 优先
DSH_BIN="$PWD/.venv-dsh/bin/dsh" just --dotenv-path .env dsh-e2e
```

`set -a` 会把 `.env` 中的赋值导出，使 `cargo test` 子进程能读到
`GATEWAY_API_KEY`；`--dotenv-path` 则让 `just` 把同一文件加载进 recipe 环境。
若两者都不用，测试会打印 `skip: GATEWAY_API_KEY is not set` 并返回 `ok` ——
这是跳过，不是通过。

`just e2e` 将生产 axum router 绑定到临时回环端口，用真实 HTTP 客户端驱动 beta Agents API，覆盖 agent/session/turn 生命周期、SSE 帧（含终止 `agent.turn.failed` 帧）、工具调用、租户隔离、记忆、编排、子代理只读面、已识别但未实现的 `501` 资源、RSI 只读面、A2A 面（公开发现卡片、带推送配置的 JSON-RPC send/get/cancel、作用域与租户闸门、SSE 流式与重放，以及跨两条连接取消运行中的任务）与异常路径。推送投递也走完整链路：`HttpPushNotifier` 把已结算任务 POST 到真实回环接收端（仅该用例放行），请求携带 bearer token；接收端返回 `503` 时恰好重试一次，且不会改变任务状态。部署侧由 `just e2e-compose` 覆盖：它在临时目录里把 `.env.example` 复制成 `.env` 并渲染整套栈，需要时才真正启动。可选场景在缺少依赖时打印跳过原因，不会伪造通过：

- `DATABASE_URL` —— 通过两个独立构建的 router 验证 Postgres + pgvector 存储；未设置或不可达时跳过。
- `ARIA_E2E_DOCKER=1` —— 经流式路由在真实容器中执行 `shell` 工具；需 Docker 守护进程可达且本地已有 `alpine:latest` 镜像，否则跳过。
- `ARIA_E2E_COMPOSE=1` —— 用提交的模板在空闲主机端口上启动 `postgres` + `cloud`，断言 `GET /healthz`、真实的 `POST /v1/agents`（说明迁移已执行）、A2A 卡公布的正是模板里的 `A2A_PUBLIC_URL`，以及容器确实收到 `AGENTHUB_*` 配置与 `host.docker.internal` 网关映射；需本地已有 cloud、pgvector 与 sandbox 镜像，否则跳过。渲染那一半不需要任何镜像。

<div align="right">

[![][back-to-top]](#readme-top)

</div>

## 🐋 本轮运行时（turn runtime）

turn 循环本身就是 `agent_loop` 接缝，默认提供方是 **DeepSeek Harness**：每个会话一个
`dsh` 子进程，经 JSON-RPC 通信，拥有独立的 `DSH_HOME` 与工作目录、白名单环境变量，并以
池化方式复用（空闲回收）。dsh 同时执行模型调用**与它自己的工具**，所以在
`harness = "dsh"` 下 aria 的 sandbox/工具管线不再参与本轮；aria 仍负责 recall、记忆落库、
会话事件与标题、审批/提问桥接以及对外信封。`AGENT_HARNESS=native` 可显式切回
内置 Rust 循环；未知取值，或选了 `dsh` 却没有可用运行时，都直接报错，绝不静默降级。

默认（`DSH_THINKING_FILTER=enable`）dsh 经本地过滤代理访问网关（默认回环；
容器化的 harness 必须用 `DSH_THINKING_FILTER_BIND` 换个容器可达的监听地址）：
内置 `deepseek-official` adapter 首轮接受 Anthropic `redacted_thinking` 块并持久化，第二轮回放
历史时抛 `UNSUPPORTED_CONTENT`；代理在请求体与 JSON/SSE 响应两侧剥离该块（并重排
content-block 序号），dsh 因此永远看不到它。`thinking` 块**刻意保留**——DeepSeek 的
Anthropic 兼容层要求 thinking 模式下原样回传，剥离会把该错误换成 `400`。代价是思考内容
仅作展示、从不回放（与 OpenCode 同样的取舍）。只有确认所用 dsh build 的 adapter 能处理
redacted thinking 时，才应设为 `DSH_THINKING_FILTER=disable`。

**放置位置。** 沙箱化的 harness（`DSH_SANDBOX=1`）是容器而不是子进程：`aria-agent-dsh`
用 keep-alive 命令拉起镜像，在容器内准备 `DSH_SANDBOX_ROOT`，把技能册打成 tar 上传，
再经一次长连接的 `exec` attach `dsh --profile sdk`（换行分隔的 JSON-RPC、双向 stdio）。
工作区落在**命名卷**上而非宿主 bind——控制面经 `/var/run/docker.sock` 与守护进程对话，
bind 源路径会在守护进程那台机器上解析；正因如此，会话既能跨空闲回收、也能跨容器重建续用。
容器加入受治理的出网网络，带上与其他沙箱相同的租户/会话标签，资源预算取
`DSH_SANDBOX_CPUS/MEMORY/PIDS`，`GATEWAY_*` 与代理变量经白名单注入——绝不透传宿主环境。

<div align="right">

[![][back-to-top]](#readme-top)

</div>

## 🌐 浏览器 sandbox

`aria-agent-browser` 把一台真实的、隔离的浏览器嵌入到 agent 运行时中。它与命令
执行复用同一套 `Sandbox` trait 与 Docker/Kata 容器路径，因此每个浏览器容器同样
受 `SANDBOX_CPUS`、`SANDBOX_MEMORY`、`SANDBOX_PIDS_LIMIT` 限制，并经由
`DOCKER_HOST` / `ARIA_DOCKER_SOCKET` 访问守护进程，与 shell 工具完全一致。

`BrowserCatalog` 登记了 **四** 种浏览器镜像，每种各自作为一个独立的 sandbox 容器
启动：

| Kind | 引擎 | 说明 |
|------|------|------|
| `chromium` | Playwright + Chromium | 默认。完整自动化：navigate / extract / click / fill / screenshot / evaluate，并集成 `playwright-captcha` 处理验证码。 |
| `camoufox` | Camoufox（基于 Firefox） | 反检测 / 反爬画像；Playwright 兼容。 |
| `lightpanda` | Lightpanda | 面向 AI 的原生无头浏览器；轻量抽取。 |
| `obscura` | Chromium 隐身层 | 在 Chromium 之上叠加指纹对抗 / 反机器人层（`obscura`）。 |

每种引擎都由 `release.yml` 发布为 `ariacompute/agent-browser-<kind>:latest`，
因此没有本地构建的部署可以直接拉到 catalog 写的镜像。原先的 `servo` / `gosub`
原生引擎已移除：它们的镜像从未包含引擎本体。

该族在每次 run 都可用——`sandbox_provider` 不决定它是否挂载（见下），默认从
`chromium` 引擎起步。可在启动时选择引擎，**也可在运行时切换**——`browser_use` 工具会
销毁当前容器、按 catalog 拉起新镜像；若镜像不可用则安全回退（不 panic、不掉线）：

```json
{ "name": "browser_use", "arguments": { "engine": "camoufox" } }
```

浏览器能力以工具族形式暴露，并优先经 `ToolHandler` 分派（未命中再回退 shell）：
`browser_navigate`、`browser_extract`、`browser_click`、`browser_fill`、
`browser_screenshot`、`browser_evaluate`、`browser_solve_captcha`，以及用于切换的
`browser_use`。示例工具调用：

```json
{ "name": "browser_navigate", "arguments": { "url": "https://example.com" } }
{ "name": "browser_extract",   "arguments": { "mode": "markdown" } }
```

`browser_navigate` 只接受**公网 http(s) 目标**，且在容器拉起**之前**同时检查拼写与目标
解析出的地址：公网拼写但指向 loopback 的域名和字面私网地址一样被拒绝。容器侧 runner
在每次操作后复查页面**实际停下**的 URL（包括 `browser_evaluate` / `click` / `fill`
引发的隐式导航），并回报给控制面再查一次，因此 `browser_extract` 读不回内网页面。
预检与容器自行解析之间仍可能发生 DNS rebinding，受治理的沙箱网络是第三层。

runner 协议带**版本号**：runner 的每条回答都带 `protocol`，控制面在第一个操作之前先做
`version` 握手、每条回答再复查一次；无法自证本构建可执行的协议版本（或 Playwright 结果缺 `data.url`）的镜像
会被**拒绝执行并销毁容器**，而不是静默跳过复查——升级后请按
`crates/aria-agent-browser/docker/` 重建浏览器镜像（错误信息里也这么写）。容器内的地址规则
只有一份 `docker/address-rules.json`，由 `tests/runner_rules.rs`（cargo）与
`docker/runner.test.mjs`（`just runner-test`）用同一份语料从两侧钉住。

该族在**所有** sandbox provider 下都可用，不限于 `browser`：浏览器容器始终由 Docker 后端
拉起，`sandbox_provider` 只决定 agent 的 *shell* sandbox 用哪个后端，因此
`docker` / `kata` / `cube` / `browser` 都会注入 handler，工具表不会出现没有 handler 认领的
`browser_*`。`browser` 仍可作为合法取值（向后兼容），但不再决定该族是否
挂载；起始引擎由 `ARIACOMPUTE_BROWSER_ENGINE` 决定。

镜像标签可按引擎经 `ARIACOMPUTE_BROWSER_IMAGE_<KIND>`（如
`ARIACOMPUTE_BROWSER_IMAGE_CHROMIUM`）覆盖，缺省回退内置默认值。

<div align="right">

[![][back-to-top]](#readme-top)

</div>

## 🧠 记忆图与 memo 工具族

agent 不只是读/写 `aria-agent-memo` 存储——它会在**运行过程中主动管理自己的记忆**：

* **记忆图（memory graph）。** 每一轮在向量 `recall` 之外，用受界的图 `expand`
  （以召回片段为种子）补充上下文，并把该轮 user↔assistant 片段用 `Temporal`
  关系相连；后续轮次可沿对话图检索上下文，而不仅依赖嵌入相似度。
* **自动压缩（auto-compact）。** 当某会话片段数超过配置阈值（SDK 默认 `32`）时，
  运行循环将其 `compact` 为单条笔记（幂等——多次压缩复用同一笔记 id，历史有界）。
* **memo 工具族。** 模型可调用四个长期记忆工具，经 `ToolHandler` 在 shell 回退之前
  分派：

  | 工具 | 用途 |
  |------|------|
  | `memo_store` | 按 key 持久化一条长期记忆（如用户偏好）。 |
  | `memo_get` | 按 key 读回一条长期记忆。 |
  | `memo_search` | 对会话记忆做语义（向量）检索。 |
  | `memo_related` | 检视记忆图：列出 `from`/`to`/`kind`/`score` 各边。 |

记忆图与自动压缩都由 `AgentConfig::memory_graph` 控制（在 `aria-agent-core` 中默认
关闭以保证其单测封闭；SDK 默认开启）。`aria-agent-core` 只依赖 `ContextStore` trait、
绝不依赖 `aria-agent-memo`，因此本地（aria memo / SQLite）与云端（pgvector）后端可互换。

<div align="right">

[![][back-to-top]](#readme-top)

</div>

## ♻️ 递归自我改进

每次任务本来就会留下 `SessionEvent` 账本。RSI 默认开启，把同一份账本折成诊断，
让「某个会话踩过的坑」变成「下一个会话可复用的版本化资产」——不新增事件流、
不起后台守护、也不热替换任何运行中的提示词。只有可选的真实重跑默认关闭：

```
TurnCompleted / TurnFailed
  → 入账     （ChainPersistence：审计 sink 在前，账本在后）
  → sweep    （POST /v1/rsi/sweep，或 AGENT_RSI_SWEEP_SECS > 0）
  → 折叠诊断 → EfficiencyReport + 病症 + 证据（seq / 工具 / 轮次）
  → 提案     → 确定性规则表，绑定租户 + 业务域
  → 重放评分 → 低于 min_score_gain 即丢弃，不产出任何东西
  → 真实重跑 → 可选的一次无工具模型调用，回执落 rsi_reruns
  → 待审     → 人工 promote（带版本号）→ 手册新版本
                                  └→ 技能落到 ~/.ariacompute/skills（同时链入 dsh）
```

`EfficiencyReport` 给出的是具名病症，而不只是一个分数——同一工具反复失败、重试风暴、审批被拒循环、
上下文压缩抖动、步数预算耗尽、工具参数反复修补——每条都保留推导它的事件序号。

| 端点 | 作用 |
|---|---|
| `GET /v1/rsi/status` | 开关状态、生效的闸门、缓冲的记录数与不健康会话数 |
| `POST /v1/rsi/sweep` | 立即跑一次 sweep（外部 cron 的入口）；可指定单个会话或整个租户 |
| `GET /v1/rsi/reports` | 诊断与证据链，按时间倒序 |
| `GET /v1/rsi/reports/{id}` | 单条诊断 |
| `GET /v1/rsi/proposals` | 调用方作用域内的待审候选 |
| `POST /v1/rsi/proposals/{id}/promote` | 人工闸门；请求体携带 `expected_revision` |
| `POST /v1/rsi/proposals/{id}/discard` | 丢弃候选，不做发布 |
| `GET /v1/rsi/playbooks/{key}` | 该业务域当前手册 |
| `GET /v1/rsi/playbooks/{key}/versions` | 版本历史，供审计回溯 |
| `POST /v1/rsi/playbooks/{key}/adapt` | 生成跨租户适配后的候选 |

接口强制以下语义：

- **关闭就是关闭** —— `AGENT_RSI_ENABLED=false` 时没有账本、没有 sweep、没有定时器，
  `POST /v1/rsi/sweep` 返回 `503`，一轮对话仍只有单个持久化 sink。
- **不会隐式发布** —— `expected_revision` 过期时 `promote` 返回 `409`，候选留在待审；
  无人应答一律按拒绝处理，绝不隐式放行。
- **先适配再复用** —— 缺少完整适配记录（来源、目标、改写了哪些参数、依据）的跨租户复制
  返回 `422` 且不产生任何资产。
- **花钱必留回执** —— 可选的真实重跑是一次无工具的模型调用，token、步数、耗时全部落
  `rsi_reruns`；回执写不进去就 fail-closed，什么都不晋升。
- **不热替换** —— 晋升只产生「下一轮读取」的新版本，运行中会话的系统提示词不会被改写。

`AGENT_RSI_AUTO_PROMOTE` 仅供受控部署使用。

<div align="right">

[![][back-to-top]](#readme-top)

</div>

## 🔌 OpenAI Agents API 兼容性

`POST /v1/agents/sessions/{id}/events/stream` 采用 **OpenAI beta Agents 流式协议**，
因此 OpenAI 客户端可以零改造直接消费。每个 SSE `data:` 帧都是 `agent.*` 事件，
带 `event_id`、`session_id`、`turn_id` 与单调递增的 `sequence_number`：

| 事件 | 载荷 |
|---|---|
| `agent.turn.created` | `turn{id,status,session_id,agent_id}` |
| `agent.turn.in_progress` | 阶段边界；额外带 `phase`（`recall` / `harness` / `step` / `model` / `tool_exec` / `loop_guard`）与 `label` |
| `agent.turn.item.added` | `item` —— `message`（assistant，`role`）或 `function_call`（`name`、`arguments`） |
| `agent.turn.item.done` | 完成的 `item`；`function_call` 还附带执行结果 `result` |
| `agent.turn.output_text.delta` | `item_id`、`delta` |
| `agent.turn.output_text.done` | `item_id`、`text` |
| `agent.turn.approval.requested` | `approval_id`、`tool`、`item_id` |
| `agent.turn.approval.resolved` | `approval_id`、`tool`、`decision`（`allow` / `deny` / `unavailable`）、`reason` |
| `agent.turn.usage` | `usage{input_tokens, output_tokens, total_tokens}`、`model` |
| `agent.turn.completed` | 终止事件：`turn{status:"completed", output}` |
| `agent.turn.failed` | 终止事件：`turn{status:"failed"}`、`error` |

`agent.turn.completed`（或 `agent.turn.failed`）即为终止事件：客户端收到它便
意味着运行结束（没有额外的 `data: [DONE]` 尾帧）。

编排所需、但 beta 协议未建模的字段（agentic `phase`、工具 `result`）都被放在
这些帧**内部**作为额外字段，严格的 OpenAI 客户端会自动忽略，不会产生私有
`aria.*` 帧。

受支持的方式是使用上面的某个 SDK 消费该协议 —— 帧解析由 SDK 完成（对应
`result.finalOutput` / `result.final_output`）：

```python
from ariacompute_agent import Agent, Runner

agent = Agent(name="Agent Demo")
streamed = await Runner.run_streamed(agent, "tell me a joke")
async for event in streamed.events:
    if event["type"] == "agent.turn.output_text.delta":
        print(event["delta"], end="", flush=True)
    elif event["type"] == "agent.turn.approval.resolved":
        print(f"\n[tool {event['tool']}: {event['decision']}]")
    elif event["type"] == "agent.turn.usage":
        print(f"\n[tokens: {event['usage']['total_tokens']}]")
```

### 运行时版本端点

`GET /v1/admin/runtime-version` 让编排器读取这个实例**实际运行**的版本，而不是依赖构建时的
戳记。这是管理员专用的运维路由：需带 `Authorization: Bearer <AGENT_CLOUD_API_KEY>`
（或具管理员权限的发放密钥）；其他密钥返回 `403`，配置了引导密钥时未认证请求返回 `401`。
开放模式（`AGENT_CLOUD_API_KEY` 留空）的默认租户不是管理员，因此无凭据访问该路由返回 `403`；
此时需发送具管理员权限的发放密钥。

```json
{ "agent_version": "1.20.0", "dsh_version": "0.2.2-rc.2" }
```

`agent_version` 在 release workflow 构建时取发布 tag（workflow 会导出
`ARIA_AGENT_VERSION`），否则取 crate 版本；它与 `aria-agent --version` 及 A2A Agent Card
报告的值一致。`dsh_version` 在请求时通过带显式临时 `DSH_HOME` 的 `dsh --version` 读取；
dsh 未安装或命令失败时为 `null`。该路由不创建会话、不访问数据库，可安全用于健康检查或
控制台定期刷新。

### 默认智能体

`ensure_schema` 会预置一个默认智能体 —— `id: agent-dsh`、
`name: Agent DSH` —— 让全新部署（以及 Aria Playground）开箱即可运行。
旧版本预置过的部署会在下次启动时收敛：`agent-demo`（以及更老的
`playground-demo`）连同指向它的 `runs` / `agent_sessions` / `session_turns` /
`a2a_tasks` 行一起并入 `agent-dsh`；既有 `agent-dsh` 行如果仍叫 `Agent Demo`，
名字也会被收敛为 `Agent DSH`。
公开的 A2A 卡片跟随 `A2A_DEFAULT_AGENT` 选中的智能体：`name` 取该智能体的
显示名，description 自动拼成 `{name} (A2A agent)`，因此预置默认值对外发布为
`Agent DSH` / `Agent DSH (A2A agent)`。用 `GET /v1/agents` 可列出当前密钥
可见的智能体（管理员看到全部，租户只看自己的）。SDK 引用不存在的智能体
**名称** 时，会在首次创建会话时自动建号；显式传入不存在的 `agent_id` 仍
返回 404，不会静默新建。

<div align="right">

[![][back-to-top]](#readme-top)

</div>

## 🤝 A2A 服务端

同一个进程同时是一个标准的 **A2A 远端 agent**：编排器从公开的 Agent Card 发现它，
再用 JSON-RPC 调用。这是第二层投影——beta Agents 路由、SSE 信封与各 SDK 都没有改动，
也没有新增权限码（`message/*`、`cancel`、`resume`、push `set` 用 `write`；`get`、
push `get`、续看流用 `read`）。

| 端点 | 鉴权 | 作用 |
|---|---|---|
| `GET /.well-known/agent-card.json` | 公开 | `A2A_DEFAULT_AGENT` 的卡（别名 `/.well-known/agent.json`、`/a2a/agent-card`） |
| `GET /v1/agents/{id}/.well-known/agent-card.json` | 公开 | 该 agent 的卡（别名 `.../agent-card.json`） |
| `POST /a2a` | Bearer + `write` | 默认 agent 的 JSON-RPC |
| `POST /v1/agents/{id}/a2a` | Bearer + `write` | 指定 agent 的 JSON-RPC，额外做可见性校验 |
| `GET /a2a/stream?task=&since=` | Bearer + `read` | 回放粗粒度事件日志，然后跟随活跃任务 |

方法：`message/send`、`message/stream`、`tasks/get`、`tasks/cancel`、`tasks/resume`、
`tasks/pushNotification/set|get`，外加 v0.1 别名 `tasks/send`、`tasks/sendSubscribe`。

- **`contextId` 就是会话。** 它对应 `agent_sessions.id`，所以同一 context 复用该 dsh
  会话的容器与卷，这段对话同时以普通 turn 出现在控制台。一个 context 只允许一个活跃
  任务，第二个回 `-32005`。
- **`tasks/cancel` 会销毁容器。** 先 CAS 落定 `canceled`，再释放挂起的决定、abort 运行，
  最后 `DshPool::evict` 关掉该会话的 runtime（沙箱 transport 会 `destroy` 容器）。卷保留，
  所以该 context 的下一次 prompt 仍能从卷恢复 dsh 历史。
- **HITL 挂起任务。** 审批或提问把任务移到 `input-required` 并发布 `final: true` 帧；
  `tasks/resume` 作答（`metadata.decision` → `metadata.answer` → 消息文本）后回到 `working`。
  答案与挂起请求不匹配时返回 `-32602` 且任务**保持挂起**，绝不当作隐性拒绝。两条运行时
  路径都接上了：native 把同一个对象注入 `ApprovalBroker`/`UserQuestions`；dsh 通过
  `SessionTag` 注入的 `sessionId` 与 `RoutingBridge` 抵达同一个挂起通道。
- **文件附件落到工作区。** `message/send` 与 `message/stream` 接受带内联 base64
  `bytes` 的 A2A `file` part（即 agenthub 的附件格式）；每个文件在 prompt 之前被写入
  会话工作区（沙箱 dsh 容器为 `/aria/session/cwd`，host 模式为该会话工作区，native
  循环为工作区根目录），文件名收敛为单个安全路径段并去重，prompt 末尾追加一行
  `[Attached files saved in the workspace: …]`。只带文件没有文本的消息同样接受。
  只有 `uri` 的 part 不会去抓取；`bytes` 缺失/非法或解码后超过 1 MiB 返回 `-32602`。
- **没有哨兵。** 帧同时写 `kind` 与旧 `event` 名，`final: true` 即流结束。token 增量只在
  广播里，不落库，所以断线重连拿到的是状态、工具 span 与终稿 artifact；全文在 `tasks/get`。
- **方法级错误走 HTTP 200**（非 2xx 会被 agenthub 判成 `resource_unreachable`）：只有信封
  解析失败是 `400`，鉴权 `401`、作用域不足 `403` `insufficient_scope`、卡 `404`。错误码
  `-32001`…`-32008` 按 A2A 约定。
- **推送目标必须是公网地址。** 回环、私网、链路本地与云元数据地址在注册推送配置时即被拒
  （`-32602`），每次 POST 之前还会再校验一次——持 `write` 的调用方不能把云进程指向自己的内网。
  判定看的是主机**指向哪个地址**而不是写法，所以 `127.1`、`[::ffff:127.0.0.1]` 与尾点写法同样被拒；
  **解析到内网地址的公共域名**在解析层同样被拒：客户端只连闸门放行的地址（并忽略
  `HTTP(S)_PROXY`，否则就是由代理去解析这个名字）。确实要往内网推的部署，把这些主机写进
  `A2A_PUSH_ALLOW_HOSTS`（`host` 或 `host:port`）。`web_fetch` 用同一道闸门，并对每一跳重定向
  （最多 5 跳）复检；`web_*` 族随 cloud 二进制一起交付，但只有 egress 策略确实能服务一次
  抓取时才挂载，且每次抓取仍要过受治理的出网白名单。
- **卡公开但只说真话。** 只含 agent 名与 `A2A_CARDS_FILE` 的 description/skills，绝不写
  `instructions`、凭据或沙箱卷名/容器名；也不宣传 aria 的 native 工具族——默认 dsh 在容器
  里跑自己的工具。

```bash
curl -s localhost:3000/.well-known/agent-card.json | jq '{name,url,protocolVersion,skills}'
curl -s -X POST localhost:3000/a2a -H 'Authorization: Bearer dev' \
  -H 'content-type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"message/send","params":{"message":{"kind":"message","role":"user","messageId":"m1","parts":[{"kind":"text","text":"hello"}]}}}'
```

<div align="right">

[![][back-to-top]](#readme-top)

</div>

## 📦 SDK 示例

以下示例**全部使用官方 SDK**，不再手写 HTTP。所有 SDK 都遵循同样的用法：
定义 `Agent`，然后运行。

| 语言 | 安装 | 包 / 模块 |
|---|---|---|
| Python | `pip install ariacompute-agent` | `ariacompute_agent`（云端 API 客户端） |
| TypeScript / JavaScript | `npm i @ariacompute/agent` | `@ariacompute/agent`（云端 API 客户端） |
| Rust | `cargo add ariacompute-agent` | `aria_agent_ffi`（云端 API 客户端） |
| Swift | SwiftPM / CocoaPods `AriaComputeAgent` | `bindings/swift`（云端 API 客户端） |
| Kotlin | `com.ariacompute:agent` | `bindings/kotlin`（云端 API 客户端） |

所有 SDK 都是服务暴露的 beta Agents REST API 的薄客户端 —— 协议细节见
[OpenAI Agents API 兼容性](#-openai-agents-api-兼容性)。Rust / Swift / Kotlin 通过
UniFFI 使用同一套 HTTP 接口：设备上没有内嵌运行时、没有 sandbox、也不需要模型密钥；
唯一的本地产物是 `backend = "local"` 时的那份 aria memo 副本。

云端 SDK 需要服务已启动（见「快速开始」），并通过 `ARIA_AGENT_BASE_URL`
（默认 `http://localhost:3000`）与 `ARIA_AGENT_API_KEY`（当设置了
`AGENT_CLOUD_API_KEY` 时）配置连接。

每个示例都遵循相同的三步流程：

1. **一次性运行（one-shot run）** —— `run(agent, input)` / `Runner.run(agent, input)`；
2. **复用同一会话继续对话**（先用 `memorize` 写入一条长期记忆）；
3. **流式运行（streaming run）** —— `runStreamed` / `Runner.run_streamed`。

长期记忆保存在会话的上下文存储中：`memorize(key, value)` 会把一条事实以
`long_term` 上下文片段持久化，同一会话的后续轮次可以语义召回它（重启后依然有效）。
所有 SDK 共用同样的三种后端（见下）：`cloud` 是服务的 Postgres + pgvector 存储，
`local` 是经 `aria-memo` CLI 读写的 aria memo（SQLite）存储；Rust / Swift / Kotlin
同样不再内嵌任何存储。

### 记忆后端：cloud / local / both

每个 SDK 都可以选择记忆上下文存放在哪里：

| 后端 | 存储 | 说明 |
|---|---|---|
| `cloud` | agent-cloud（Postgres + pgvector） | 跨设备共享；需要服务在运行 |
| `local` | **aria memo**（SQLite，`memo.db`） | 端侧、可离线；可用 `aria-memo list --json` 查看 |
| `both` | 云端 **与** 本地 | 双写；读取合并去重（云端副本优先） |

既可以在 agent / session 构造时配置，也可以单次调用覆盖：

```python
agent = Agent(name="History tutor", memory_backend="both", memo_db="~/.ariacompute/memo.db")
session.memorize("user_name", "Ada")          # -> 写入 both
session.recall("user_name", backend="local")  # -> 只读 local 副本
```

```typescript
const agent = new Agent({
  name: "History tutor",
  memory: { backend: "both", memoDb: "~/.ariacompute/memo.db" },
});
await session.memorize("user_name", "Ada");               // -> 写入 both
await session.recall("user_name", { backend: "local" });  // -> 只读 local 副本
```

`both` 不伪造数据：单端失败只记录告警并容忍，双端都失败才报错。

### Python

```python
import asyncio

from ariacompute_agent import Agent, Runner, Session, function_tool


@function_tool
def history_fun_fact() -> str:
    """Return a short history fact."""
    return "Sharks are older than trees."


agent = Agent(
    name="History tutor",
    instructions="Answer history questions clearly and concisely.",
    model="gpt-4o-mini",
    tools=[history_fun_fact],
    # 记忆后端：cloud | local（aria memo）| both
    memory_backend="both",
    memo_db="~/.ariacompute/memo.db",
)


async def main() -> None:
    session = Session.create(agent)

    # 1) 一次性运行
    first = await Runner.run(agent, "罗马帝国何时灭亡？", session=session)
    print(first.final_output)

    # 长期记忆保存在该会话的上下文存储（Postgres + pgvector）：
    # `memorize` 持久化一条事实，后续每一轮都能召回。
    session.memorize("user_name", "Ada")

    # 2) 复用同一会话继续对话 —— 回复可以同时引用前面的轮次与这条记忆
    second = await Runner.run(agent, "我叫什么名字？", session=session)
    print(second.final_output)
    print(session.recall("user_name"))                   # -> "Ada"
    print(session.recall("user_name", backend="local"))  # 只读 local（aria memo）副本

    # 3) 流式运行
    streamed = await Runner.run_streamed(agent, "讲一个冷知识", session=session)
    async for event in streamed.events:
        if event["type"] == "agent.turn.output_text.delta":
            print(event["delta"], end="")
        elif event["type"] == "agent.turn.approval.resolved":
            print(f"\n[tool {event['tool']}: {event['decision']} - {event.get('reason') or ''}]")
        elif event["type"] == "agent.turn.usage":
            print(f"\n[tokens: {event['usage']['total_tokens']}]")
    final = await streamed.completed
    print(final.final_output)
    if final.usage:
        print(f"tokens: {final.usage.total_tokens}")


asyncio.run(main())
```

### 错误处理与限制

传输层会把失败统一归一化为带类型的 `AriaError`（`kind ∈ {auth, network, api, config, unknown}`）：`401/403` → `auth`，其他非 2xx → `api`（携带 HTTP
`status`），连接失败 → `network`，本地误用（例如非正的 `max_turns`、未知的记忆后端）
→ `config`。一个 `agent.*` 帧都没有的流属于 `unknown` —— 绝不当成空答案。
请基于 `err.kind` 分支，而不是去匹配错误文案。

```python
from ariacompute_agent import AriaError, AriaErrorKind

try:
    final = await Runner.run(agent, "hi", session=session, max_turns=1)
except AriaError as err:
    if err.kind == AriaErrorKind.AUTH:
        print("check your API key")
    elif err.kind == AriaErrorKind.CONFIG:
        print("bad option:", err)
```

只读的会话端点（不修改上下文）同样可用：`session.get_items()`、
`session.get_turns()` 与 `session.get_title()`（GET `…/items`、`…/turns`、
`…/title`）。标题来自 `title_set` 事件的投影；被委派的子会话
（`<parent>::sub::<id>`）可通过父会话归属读取，尚无标题的会话返回 404。
JS SDK 镜像了上述全部能力（`AriaError`、`run`/`runStreamed` 的 `maxTurns`、
`Session.getItems()`/`getTurns()`/`getTitle()`）。

### TypeScript

```typescript
import { Agent, run, runStreamed, tool, Session } from "@ariacompute/agent";

const historyFunFact = tool({
  name: "history_fun_fact",
  description: "Return a short history fact.",
  parameters: { type: "object", properties: {} },
});

const agent = new Agent({
  name: "History tutor",
  instructions: "Answer history questions clearly and concisely.",
  model: "gpt-4o-mini",
  tools: [historyFunFact],
  // 记忆后端：cloud | local（aria memo）| both
  memory: { backend: "both", memoDb: "~/.ariacompute/memo.db" },
});

const session = await Session.create(agent);

// 1) 一次性运行
const first = await run(agent, "罗马帝国何时灭亡？", { session });
console.log(first.finalOutput);

// 长期记忆保存在该会话的上下文存储（Postgres + pgvector）：
// `memorize` 持久化一条事实，后续每一轮都能召回。
await session.memorize("user_name", "Ada");

// 2) 复用同一会话继续对话 —— 回复可以同时引用前面的轮次与这条记忆
const second = await run(agent, "我叫什么名字？", { session });
console.log(second.finalOutput);
console.log(await session.recall("user_name"));                        // -> "Ada"
console.log(await session.recall("user_name", { backend: "local" }));  // 只读 aria memo

// 3) 流式运行
const streamed = await runStreamed(agent, "讲一个冷知识", { session });
for await (const event of streamed.events) {
  if (event.type === "agent.turn.output_text.delta") {
    process.stdout.write(event.delta);
  } else if (event.type === "agent.turn.approval.resolved") {
    console.log(`\n[tool ${event.tool}: ${event.decision}]`);
  } else if (event.type === "agent.turn.usage") {
    console.log(`\n[tokens: ${event.usage.total_tokens}]`);
  }
}
const result = await streamed.completed;
console.log(result.finalOutput);
if (result.usage) console.log(`tokens: ${result.usage.totalTokens}`);
```

### Rust（cloud 客户端）

Rust 侧与 JS/Python 是同一套 HTTP 客户端：没有运行时、没有 sandbox、没有模型密钥，
只有云端 API。`run` 在未传会话时自动创建，`memorize`/`recall` 可选
`cloud` | `local`（aria-memo CLI）| `both`，`run_streamed` 把每个 `agent.*` 帧交给监听器。

```rust
use aria_agent_ffi::{
    AriaAgent, AriaAgentConfig, ClientOptions, MemoryConfig, StreamEvent, StreamListener,
};

struct Printer;

impl StreamListener for Printer {
    fn on_event(&self, event: StreamEvent) {
        match event.kind.as_str() {
            "agent.turn.output_text.delta" => print!("{}", event.delta.unwrap_or_default()),
            "agent.turn.usage" => eprintln!("\n[tokens]"),
            _ => {}
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let agent = AriaAgent::new(AriaAgentConfig {
        name: "History tutor".into(),
        instructions: Some("Be concise.".into()),
        model: None,
        id: None,
        client: Some(ClientOptions {
            base_url: Some("http://localhost:3000".into()),
            api_key: Some(std::env::var("ARIA_AGENT_API_KEY")?),
            beta_header: None,
        }),
        // cloud | local（aria-memo CLI）| both；单次调用可用 `backend` 覆盖。
        memory: Some(MemoryConfig {
            backend: Some("both".into()),
            memo_bin: None,
            memo_db: Some("~/.ariacompute/memo.db".into()),
        }),
    })?;

    // 1) 一次性运行 —— 云端会创建并返回会话。
    let first = agent.run("When did the Roman Empire fall?".into(), None)?;
    println!("{}", first.final_output);

    // 2) 复用会话，后续回合能看到前面的对话。
    let session = agent.create_session()?;
    session.memorize("user_name".into(), "Ada".into(), None)?;
    println!("{}", agent.run("What is my name?".into(), Some(session.clone()))?.final_output);
    println!("{:?}", session.recall("user_name".into(), None)?);  // -> Some("Ada")
    println!("{:?}", session.recall("user_name".into(), Some("local".into()))?);

    // 3) 流式运行 —— 每个帧按线序交给监听器。
    let result = agent.run_streamed(
        "Tell me something surprising".into(),
        Some(session),
        Box::new(Printer),
        None,
    )?;
    println!("\n{}", result.final_output);
    Ok(())
}
```

### Swift（cloud 客户端）

嵌入 `libaria-agent_ffi` 与生成的 `AriaComputeAgent` 模块（见
`bindings/swift/README.md`）。全部走 HTTP，因此 iOS 上同样可用。

```swift
import AriaComputeAgent

final class Printer: StreamListener {
    func onEvent(event: StreamEvent) {
        switch event.kind {
        case "agent.turn.output_text.delta": print(event.delta ?? "", terminator: "")
        case "agent.turn.usage": print("\n[tokens]")
        default: break
        }
    }
}

do {
    let agent = try AriaAgent(config: AriaAgentConfig(
        name: "History tutor",
        instructions: "Be concise.",
        model: nil,
        id: nil,
        client: ClientOptions(
            baseUrl: "http://localhost:3000",
            apiKey: ProcessInfo.processInfo.environment["ARIA_AGENT_API_KEY"],
            betaHeader: nil
        ),
        // cloud | local（aria-memo CLI）| both。
        memory: MemoryConfig(
            backend: "both",
            memoBin: nil,
            memoDb: "~/.ariacompute/memo.db"
        )
    ))

    // 1) 一次性运行 —— 云端会创建并返回会话。
    print(try agent.run(input: "When did the Roman Empire fall?", session: nil).finalOutput)

    // 2) 复用会话，后续回合能看到前面的对话。
    let session = try agent.createSession()
    try session.memorize(key: "user_name", value: "Ada", backend: nil)
    print(try agent.run(input: "What is my name?", session: session).finalOutput)
    print(try session.recall(key: "user_name", backend: nil) ?? "")  // -> "Ada"
    print(try session.recall(key: "user_name", backend: "local") ?? "")

    // 3) 流式运行 —— 每个帧按线序交给监听器。
    let result = try agent.runStreamed(
        input: "Tell me something surprising",
        session: session,
        listener: Printer(),
        maxTurns: nil
    )
    print(result.finalOutput)
} catch {
    print(error)
}
```

### Kotlin（cloud 客户端）

引入 `com.ariacompute:agent` 构件与 `libaria-agent_ffi` 原生库（见
`bindings/kotlin/agent-sdk/README.md`）。全部走 HTTP，因此 Android 上同样可用。

```kotlin
import com.ariacompute.agent.uniffi.aria_agent_ffi.*

class Printer : StreamListener {
    override fun onEvent(event: StreamEvent) {
        when (event.kind) {
            "agent.turn.output_text.delta" -> print(event.delta ?: "")
            "agent.turn.usage" -> println("\n[tokens]")
        }
    }
}

fun main() {
    val agent = AriaAgent(
        AriaAgentConfig(
            name = "History tutor",
            instructions = "Be concise.",
            model = null,
            id = null,
            client = ClientOptions(
                baseUrl = "http://localhost:3000",
                apiKey = System.getenv("ARIA_AGENT_API_KEY"),
                betaHeader = null
            ),
            // cloud | local（aria-memo CLI）| both。
            memory = MemoryConfig(
                backend = "both",
                memoBin = null,
                memoDb = "~/.ariacompute/memo.db"
            )
        )
    )

    // 1) 一次性运行 —— 云端会创建并返回会话。
    println(agent.run("When did the Roman Empire fall?", null).finalOutput)

    // 2) 复用会话，后续回合能看到前面的对话。
    val session = agent.createSession()
    session.memorize("user_name", "Ada", null)
    println(agent.run("What is my name?", session).finalOutput)
    println(session.recall("user_name", null))  // -> "Ada"
    println(session.recall("user_name", "local"))

    // 3) 流式运行 —— 每个帧按线序交给监听器。
    val result = agent.runStreamed("Tell me something surprising", session, Printer(), null)
    println(result.finalOutput)
}
```

#### 编译 Android AAR

`bindings/kotlin/agent-sdk` 中的 Kotlin 绑定以 Android library AAR 形式发布，
其中打包了 `arm64-v8a` 与 `x86_64` 两种 ABI 的原生库 `libaria_agent_ffi.so`。
从源码编译步骤：

1. 前置条件：Android SDK + NDK（设置 `ANDROID_NDK`），以及 Rust 的 Android 目标：
   ```bash
   rustup target add aarch64-linux-android x86_64-linux-android
   ```
   新增 `agent/.cargo/config.toml`，让这两个目标使用 NDK 的 clang 链接器（API 24），例如：
   ```toml
   [target.aarch64-linux-android]
   linker = "aarch64-linux-android24-clang"
   [target.x86_64-linux-android]
   linker = "x86_64-linux-android24-clang"
   ```
   （构建时须将 NDK 的 `toolchains/llvm/prebuilt/linux-x86_64/bin` 加入 `PATH`。）
2. 为每个 ABI 编译并放置原生 cdylib：
   ```bash
   cargo build -p ariacompute-agent --target aarch64-linux-android --release
   cargo build -p ariacompute-agent --target x86_64-linux-android --release
   cp target/aarch64-linux-android/release/libaria_agent_ffi.so \
      bindings/kotlin/agent-sdk/src/main/jniLibs/arm64-v8a/
   cp target/x86_64-linux-android/release/libaria_agent_ffi.so \
      bindings/kotlin/agent-sdk/src/main/jniLibs/x86_64/
   ```
   （仅当 FFI 接口发生变化时，才需要用 `just ffi` 重新生成 Kotlin 绑定。）
3. 安装 JDK 17 与 Gradle 8.9+（本项目不含 Gradle wrapper，因此 `java` 与
   `gradle` 都必须在 `PATH` 中）。若提示 `JAVA_HOME is not set and no 'java' command could be found`，请安装 JDK 并导出 `JAVA_HOME`：
   ```bash
   # Ubuntu/Debian：OpenJDK 17（AGP 8.5 要求 JDK 17）
   sudo apt install openjdk-17-jdk
   export JAVA_HOME=$(dirname $(dirname $(readlink -f $(which java))))
   # 持久化（例如将上述 export 写入 ~/.bashrc）
   ```
   随后安装 Gradle 8.9+——注意 apt 源中的版本是旧的 4.x，**无法使用**：
   ```bash
   # Ubuntu/Debian：snap 渠道提供较新的 8.x（如 8.14.4）
   sudo snap install gradle  # 若受 confinement 限制可加 --classic
   # 备选 —— 官方压缩包（固定任意 8.9+ 版本）：
   #   curl -L https://services.gradle.org/distributions/gradle-8.9-bin.zip -o /tmp/gradle.zip
   #   unzip /tmp/gradle.zip -d /opt && export PATH="/opt/gradle-8.9/bin:$PATH"
   # 备选 —— SDKMAN：
   #   sdk install gradle 8.9
   ```
   （**不要**执行 `sudo apt install gradle`，它提供的是 Gradle 4.4.1，对当前 AGP/Kotlin
   插件版本而言过旧。）
4. 构建 AAR：
   ```bash
   cd bindings/kotlin/agent-sdk
   gradle assembleRelease
   ```
   产物为 `bindings/kotlin/agent-sdk/build/outputs/aar/agent-sdk-release.aar`。
   AAR 版本跟随 agent 的 git tag（如 `v1.2.0` → `1.2.0`），可用 `ARIA_VERSION`
   环境变量覆盖。

消费方可通过 `flatDir` 仓库或 Maven 仓库解析该 AAR（示例见 `cockpit/app` README）。

<div align="right">

[![][back-to-top]](#readme-top)

</div>

## 🔏 信任库安全

2026-10 的 eMudhra（emSign）中间 CA 私钥泄露事件，对 agent 通过两层兜底：

- **Rust（云端 + CLI 二进制）。** 出向 TLS（provider API 调用、`upgrade` 从 GitHub/Gitee
  Releases 下载）经 `reqwest` + `rustls-tls`，其信任库为编译进二进制的 **`webpki-roots`**，
  在 `aria-agent-cloud` 中钉 `>=1.0.10`，从而移除被泄露的 emSign 根。二进制不走系统
  bundle，因此锁升级是决定性修复。
- **JS SDK。** 构建与测试使用 **bun >= 1.4.4**；除对云端服务发起的 fetch 外，自身不做出向 TLS。
- **Python SDK。** 不打包信任库，依赖宿主 / 容器 `ca-certificates`。

`scripts/check-emudhra.sh` 离线扫描系统或镜像 CA bundle 中已知根/中间证书的 SHA-256
指纹（退出码 `0` 干净、`1` 命中、`2` 无法读取）：

```bash
scripts/check-emudhra.sh /etc/ssl/certs/ca-certificates.crt
```

<div align="right">

[![][back-to-top]](#readme-top)

</div>

## 🛡️ 受控执行

每个出站请求都经过同一条边界：判定、替换、记录。默认值一律收紧，且只来自
`AgentConfig`，因此 CLI 与云端部署不会对「默认是什么」产生分歧。

云端一旦存在**租户策略行**（`PUT /v1/governance/egress-policy`），该行就是权威（包括存下来的
`deny_all`）。**没有行**的租户继续沿用下面这套 `AGENT_EGRESS_*` 策略，出网 sidecar 用的是
同一个回落，所以新租户只要在这里加主机就能开出网（v11 F1）。

| 变量 | 默认值 | 含义 |
|---|---|---|
| `AGENT_EGRESS_MODE` | `deny_all` | `deny_all` \| `allowlist` \| `denylist` |
| `AGENT_EGRESS_ALLOW` | *（空）* | 模式为 `allowlist` 时可访问的主机（`*.` 表示子域） |
| `AGENT_EGRESS_DENY` | *（空）* | 始终拒绝的主机 |
| `AGENT_EGRESS_ENFORCEMENT` | `network` | `network`（sidecar + 内部网络） \| `proxy`（外部代理，启动探测） \| `off`（需 `AGENT_ALLOW_UNENFORCED_EGRESS=1`） |
| `AGENT_ALLOW_UNENFORCED_EGRESS` | `0` | `AGENT_EGRESS_ENFORCEMENT=off` 的显式确认；不设置则启动失败。每次调用仍会以 `unenforced_egress` 记账。 |
| `AGENT_AUDIT_DIR` | _(空)_ → `<workspace>/.aria/audit` | JSONL sink；`/v1/governance/audit/export` 返回 NDJSON |
| `AGENT_AUDIT_RETENTION_DAYS` | `30` | `0` 表示永久保留 |
| `AGENT_METERING` | `on` | 按生命周期状态计量的用量账本 |
| `AGENT_COMPRESSION` | `on` | 面向模型的规则化工具输出投影 |
| `AGENT_CREDENTIALS_DIR` | *（未设置即关闭）* | 落盘加密的凭据库 |
| `AGENT_CREDENTIAL_MASTER_KEY` | *（开启凭据库时必填）* | CHACHA20-POLY1305 的口令 |
| `AGENT_CREDENTIAL_MASTER_KEY_ENV` | `AGENT_CREDENTIAL_MASTER_KEY` | 存放口令的环境变量名，供以其他变量名注入的部署使用 |
| `AGENT_CREDENTIAL_ROTATE_SECS` | `0` | 凭据轮换周期（秒）；`0` 表示不轮换 |
| `AGENT_IDLE_TIMEOUT_SECS` | `900` | `0` 关闭挂起；五个信号必须全部静默 |

凭据在工具参数中以字面量 `${credential}` 书写；明文只在边界处替换，绝不进入日志、事件或审计记录。

### `AGENT_EGRESS_ENFORCEMENT=network`

`network`（模板默认）直接拿掉沙箱的默认路由，无视 `HTTP_PROXY` 的二进制也无法直连；`proxy` 把决策交给外部代理：启动必须给出 `AGENT_EGRESS_PROXY_URL` 并探测可达，否则失败，绝不静默退回直连：

```bash
just egress-proxy-image                     # 构建 sidecar 镜像
export AGENT_EGRESS_ENFORCEMENT=network
export AGENT_EGRESS_NETWORK=aria-egress     # network 模式必填
export EGRESS_PROXY_IMAGE=ariacompute/agent-egress-proxy:local
export CONTROL_PLANE_URL=http://cloud:3000  # 代理如何访问本服务
docker compose up
```

启动时服务会创建 `aria-egress` 网络（`internal: true`），把代理容器同时接入该网络与 compose
网络，之后每个 sandbox 都以 `network_mode=aria-egress` 运行。代理不是一个 compose 服务。

| 变量 | 含义 |
|---|---|
| `EGRESS_PROXY_IMAGE` | sidecar 镜像；`network` 模式必填 |
| `AGENT_EGRESS_NETWORK` | internal 网络名；`network` 模式必须显式设置（如 `aria-egress`） |
| `AGENT_EGRESS_PROXY_URL` | sandbox 内可达的地址（默认 `http://aria-egress-proxy:8080`） |
| `CONTROL_PLANE_URL` | 代理如何访问本服务 |
| `EGRESS_PROXY_TOKEN` | 共享密钥；未设置时每次启动随机生成 |
| `EGRESS_PROXY_PEER_TTL_SECS` | 边车 peer 身份缓存 TTL（默认 `10`） |

任何一步失败（没有网络、没有镜像、代理未运行、不在容器内）服务都会**拒绝启动**，并在消息中
给出下一步动作；不会退回 `proxy` 模式。

身份就是 sandbox 的来源 IP：容器创建时打上 `aria.tenant_id` / `aria.session_id` 标签，代理据此
询问 `/internal/egress/whoami`。没有标签的来源一律拒绝；请求里声明的 principal 与来源 IP 不
匹配同样会被拒绝——被攻陷的代理读不到别的租户的策略。结果缓存 10s（上限 4096）：Docker 会
复用 IP，TTL 太长迟早把流量记到错误的租户头上。

覆盖范围与边界：

* 每个 sandbox 后端都会被包裹，包括浏览器后端内部的 Docker sandbox，因此 `shell`、`job_*`、
  agent loop 与 `browser_*` 都落在 internal 网络上。包裹也发生在运行时构造点，所以设置了
  `egress_network` 的嵌入式 `Agent` 同样绕不过去。`cube` 没有自定义网络与标签的能力，会显式
  拒绝而不是留下默认路由；它的代理环境通过 `-e` 传入。
* `network` 强制下 `term_*` **不注册**：它在控制面进程里驱动 PTY，任何容器网络都覆盖不到。
  需要交互式宿主终端请使用 `proxy` 模式。
* 恢复检查点同样接入 internal 网络并带上通过认证的 principal 的租户标签；缺少
  `AGENT_EGRESS_NETWORK` 时恢复会失败，而不是悄悄在默认网桥上起容器。恢复出的 sandbox 在
  `proxy` 模式下也会拿到代理环境，因此不会走直连。

`GET /v1/governance/status` 会报告 `enforcement: "network"` 以及代理的容器、网络、镜像与启动时的健康状态。

云端端点（全部按 `principal_id` 分片）：`GET|PUT|PATCH /v1/governance/egress-policy`（修订号
守卫；过期写入返回 `409`，不带 `expected_revision` 的 `PUT` 是 create-only——已有行时同样
返回 `409`）、`GET /v1/governance/audit`、`GET /v1/governance/audit/export`、
`GET /v1/governance/usage`、`GET /v1/governance/status`、`/v1/governance/credentials` 下的凭据
元数据，以及 `/v1/governance/checkpoints` 下的检查点（恢复会派生新 sandbox，并走与创建相同的
配额闸门）。

迁移说明：四张治理表（`egress_policies`、`audit_events`、`usage_events`、
`sandbox_checkpoints`）在 `ensure_schema` 中以 `CREATE TABLE IF NOT EXISTS` 建立，已有
数据库无需手工操作。`allowlist` 模式却没给主机清单可以正常启动，但会拒绝所有请求——想明确
表达「全拒绝」请用 `deny_all`。

<div align="right">

[![][back-to-top]](#readme-top)

</div>

## 📚 文档

详细设计记录位于 [`docs/adr/`](./docs/adr)，以英文撰写：

| 文档 | 覆盖内容 |
|---|---|
| [FFI 边界](./docs/adr/0002-ffi-boundary.md) | `ariacompute-agent` 稳定导出面与重新生成规则 |
| [Sandbox 提供者](./docs/adr/0003-sandbox-providers.md) | Docker / Kata / Cube / Browser provider trait |
| [Memo 存储](./docs/adr/0004-memo-storage.md) | `aria-agent-memo` 端侧存储表结构 |
| [多租户 API Key](./docs/adr/0007-multi-tenant-api-keys.md) | 管理员 / 租户密钥模型与 `POST /v1/api-keys` |
| [SDK 接口](./docs/adr/0008-sdk-interface.md) | 无会话的 happy-path SDK 人体工学 |
| [OpenAI beta Agents API](./docs/adr/0009-openai-beta-agents-api.md) | 流式事件信封契约 |
| [上下文存储 pgvector](./docs/adr/0010-context-storage-pgvector.md) | 云端上下文为何强制 pgvector |
| [记忆后端切换](./docs/adr/0011-memory-backend-switch.md) | `cloud` / `local` / `both` 选择与合并 |
| [浏览器 sandbox](./docs/adr/0012-browser-sandbox.md) | 四引擎 `BrowserCatalog` 与 `BrowserSandbox` |
| [Agent–memo 集成](./docs/adr/0013-agent-memo-integration.md) | 记忆图、自动压缩、memo 工具族 |
| [插件能力 seam](./docs/adr/0014-plugin-capability-seams.md) | capability seam、插件注册表、优先级与冻结快照 |
| [会话事件流](./docs/adr/0015-session-event-stream.md) | append-only 会话事件、replay 投影、usage 与压缩 |
| [工具流水线与审批](./docs/adr/0016-tool-pipeline-and-approvals.md) | resolve → 权限预设 → 审批 → dispatch → post-process |
| [子 agent / 团队 / 定时任务](./docs/adr/0017-subagents-teams-schedule.md) | 租户隔离的子 agent、任务 DAG 与定时任务 |
| [移除 codex](./docs/adr/0018-codex-removal.md) | 为什么移除内置 codex harness |
| [DeepSeek Harness 运行时](./docs/adr/0019-dsh-runtime.md) | `dsh` 作为默认 `agent_loop` 提供方 |
| [受控出站](./docs/adr/0025-governed-egress-single-boundary.md) | 单一判定/替换/审计边界，默认拒绝 |
| [SDK 云端客户端](./docs/adr/0020-sdk-cloud-client.md) | 原生 SDK 为何不内嵌运行时 |
| [审计结构与保留](./docs/adr/0021-audit-event-schema-and-retention.md) | 审计事件字段、JSONL sink、保留期 |
| [检查点与计量](./docs/adr/0022-sandbox-checkpoint-and-metering.md) | sandbox 快照与按状态计量 |
| [空闲与轮换](./docs/adr/0023-idle-detection-and-credential-rotation.md) | 五信号空闲检测、凭据轮换 |
| [网络强制](./docs/adr/0024-network-enforcement-sidecar.md) | internal 网络 + 无密钥出站代理 |
| [递归自我改进](./docs/adr/0026-recursive-self-improvement.md) | 账本诊断、确定性提案、重放验证、带版本号的手册、有回执的真实重跑 |
| [dsh 沙箱运行时](./docs/adr/0027-dsh-sandbox-runtime.md) | 容器化 harness：keep-alive + attach exec、命名卷会话工作区、失败即失败的 preflight |
| [A2A 服务端](./docs/adr/0028-a2a-server.md) | 云端作为 A2A 远端 agent：公开卡、JSON-RPC、SSE 重放、取消时驱逐运行时 |
| [容器内工具执行](./docs/adr/0029-in-container-tool-execution.md) | 由 `AGENT_PERMISSION_PRESET` 决定工具能否运行；bwrap 实为“用放宽 seccomp 换容器内边界”而被否决 |
| [外部 dsh 插件](./docs/adr/0030-dsh-plugin-deployment.md) | 启动期预装 golden profile seed 并由所有会话继承；支持本地 `file:` bundle 与 registry spec，无需每会话 pnpm |

运维指南位于 [`docs/`](./docs)：

| 指南 | 覆盖内容 |
|---|---|
| [内网 / 气隙部署](./docs/intranet-deployment.md) | 离线沙箱镜像、私有 CA、交付包、出网与验证 |

<div align="right">

[![][back-to-top]](#readme-top)

</div>

## 📝 许可证

MIT，详见 [LICENSE](./LICENSE)。

<div align="right">

[![][back-to-top]](#readme-top)

</div>

## 🤝 工程约定

本仓库遵循 Harness Engineering：仓库本身即 Agent 的上下文，治理它的文档与代码一同版本化。

- [`AGENTS.md`](./AGENTS.md)：Agent 工程上下文入口与目录索引
- [`requirements.md`](./requirements.md)：需求规格（功能边界 / 异常 / 验收，人审后编码）
- [`task.md`](./task.md)：实施清单

<div align="right">

[![][back-to-top]](#readme-top)

</div>

---

<div align="center">

Copyright © 2026 [ariacompute][org]. <br/>
This project is [MIT](./LICENSE) licensed.

</div>

<!-- 链接定义 -->

[org]: https://github.com/ariacompute
[release-link]: https://github.com/ariacompute/agent/releases
[language-link]: ./Cargo.toml
[license-link]: ./LICENSE
[lastcommit-link]: https://github.com/ariacompute/agent/commits
[sdks-link]: #-sdk-示例
[tests-link]: ./justfile
[docs-link]: ./docs/adr

[release-shield]: https://img.shields.io/github/v/release/ariacompute/agent?style=flat-square&labelColor=black&color=555
[language-shield]: https://img.shields.io/badge/language-Rust%20%2F%20Swift%20%2F%20Kotlin-555?style=flat-square&labelColor=black
[license-shield]: https://img.shields.io/github/license/ariacompute/agent?style=flat-square&labelColor=black&color=555
[lastcommit-shield]: https://img.shields.io/github/last-commit/ariacompute/agent?style=flat-square&labelColor=black&color=555
[sdks-shield]: https://img.shields.io/badge/SDKs-5_languages-555?style=flat-square&labelColor=black
[tests-shield]: https://img.shields.io/badge/tests-cargo_test--workspace-555?style=flat-square&labelColor=black
[docs-shield]: https://img.shields.io/badge/docs-27_ADRs-555?style=flat-square&labelColor=black

[back-to-top]: https://img.shields.io/badge/-BACK_TO_TOP-151515?style=flat-square
