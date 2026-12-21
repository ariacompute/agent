# Agent 架构 / 特性 / 部署 ✨

> 本文按当前代码基线重写，描述 `agent` **是什么、怎么组织、怎么跑起来**。
> 配置项的完整语义见 `README_cn.md` §3「配置」；生产部署以 `README_cn.md` §4
> 「生产环境部署」（英文 README 的 `4. Production deployment`）为准。

## 🧭 一句话

`agent` 是一个**能力接缝化的 Agent 运行时 + 云端 API**：云端进程讲 OpenAI beta
Agents 协议，默认把每轮对话交给容器里的 DeepSeek Harness（`dsh`）执行；JS / Python /
Rust / Swift / Kotlin SDK 都是薄 HTTP 客户端，不在端侧内嵌运行时或模型密钥。

## 🏗️ 架构

### 🧱 技术栈

- 🦀 **Rust workspace**：`aria-agent-core` 保留 agent 外壳（`recall → runtime → memorize`、
  提示词装配、工具管线、`SessionEvent` 与冻结的 SSE 信封），不绑定某一个运行时。
- 🔌 **插件注册表**：模型、sandbox、存储、会话、工具、审批、子智能体、调度都是可替换
  接缝；`aria-agent-plugin` 在启动期校验重复 id、`core` 冲突、环与缺失依赖，随后冻结。
  装配不一致即启动失败，不静默降级。
- 🐋 **默认 turn runtime**：`aria-agent-dsh` 通过 stdio JSON-RPC 驱动 `dsh --profile sdk`；
  默认 `DSH_SANDBOX=1`，会话跑在 `docker build --target sandbox` 构建的容器里，工作区
  落在命名卷。进程内 Rust 循环保留为 `AGENT_HARNESS=native` 显式回退。运行时池默认按
  CPU / 内存压力在 `DSH_POOL_MIN` 与宿主推导上限之间动态伸缩；带所有权标签的容器与卷由
  管理员回收端点清理空闲会话及死亡 owner 的遗留资源。
- ☁️ **云端**：`aria-agent-cloud` 是 axum 服务，提供 `/v1/agents*`、`/v1/governance/*`、
  `/v1/rsi/*` 与 SSE；Postgres + pgvector 同时保存元数据和上下文，`vector` 扩展缺失即
  启动失败。
- 📱 **SDK**：`ariacompute-agent`（UniFFI）与 JS / Python SDK 都只是云端客户端；端侧
  `aria-agent-memo` 提供 aria memo / SQLite 的 `local` 上下文后端，与云端共享
  `ContextStore` 契约。

### 🔄 一轮对话的数据流

1. 🧠 `recall`：按租户从上下文存储取回片段。
2. 📝 组装 Prompt 并做 Token 压力检查；超限压缩一次、重试一次。
3. 🤖 `agent_loop` 调用当前 runtime（默认容器化 `dsh`，可显式 `native`）。
4. 🛠️ 工具经过统一管线：解析 → 权限预设 → 审批 → 分发 → 截断 / 外置；没有审批提供方
   时拒绝写操作，而不是隐式放行。
5. 💾 `memorize`：把 `SessionEvent` 写回云端 / 本地；它同时是持久化与 SSE 流的单一
   事实来源。

### 🧩 模块速览

| 模块 | 角色 |
|------|------|
| `aria-agent-core` | Agent 外壳、接缝定义、会话事件流、工具管线 |
| `aria-agent-plugin` | manifest、拓扑排序与冻结快照 |
| `aria-agent-dsh` | stdio JSON-RPC 运行时池（动态伸缩与空闲/租约回收）、审批桥接、事件映射 |
| `aria-agent-tools` | fs / shell / jobs / terminal / skills / web / ask / plan / todo / memo |
| `aria-agent-sandbox` / `aria-agent-browser` | Docker（默认）/ Kata / Cube / Browser 沙箱，四引擎浏览器目录 |
| `aria-agent-governance` | 出站判定、凭据替换、审计、计量、输出投影、空闲检测 |
| `aria-agent-orchestrator` | 子智能体、团队 DAG、定时任务 |
| `aria-agent-rsi` | 账本诊断、确定性提案、重放评分、版本手册与技能晋升 |
| `aria-agent-cloud` | OpenAI beta Agents API、A2A（含 agenthub MCP 桥）、Postgres + pgvector、沙箱回收与心跳、SSE |
| SDK / bindings | JS、Python、Rust、Swift、Kotlin 的薄云端客户端 |

## ✨ 核心特性

- 🐋 **会话级容器隔离**：harness 容器带 CPU / 内存 / PID 预算，加入受治理的出网网络；
  镜像缺失、工作区准备失败、技能上传被拒或 attach 失败都中止启动 / 销毁容器，不静默
  退回宿主进程。
- 📈 **dsh 运行时池随负载伸缩**：`DSH_POOL_MAX` 是每租户硬上限，未设置时启动按宿主在线
  CPU 与总内存推导，`DSH_POOL_MIN` 是下限。`DSH_POOL_DYNAMIC=1`（默认）按
  `DSH_POOL_SAMPLE_INTERVAL_SEC` 采样 CPU 与内存压力，并在下限与上限之间调整生效上限；
  缩容按 LRU 回收空闲运行时，保留活跃 lease 与在途连接，扩容无需重启。默认
  `DSH_POOL_LOAD_SCOPE=host` 同时覆盖宿主与 Compose（沙箱是 agent 容器 cgroup 之外的
  兄弟容器），`container` 是显式 opt-in。
- ♻️ **dsh 沙箱可回收**：沙箱容器与预创建命名卷带 `aria.dsh.*` 标签；agenthub 定时调用
  管理员端点 `POST /v1/admin/dsh-sandboxes/reclaim`，本进程先回收空闲池化会话，再通过
  共享 Postgres `dsh_sandbox_instances` 心跳与 advisory lock 判断 owner 是否存活，在
  超过 `DSH_RECLAIM_GRACE_SEC` 宽限期后清理死亡或重启 owner 的带标签容器与卷。未带标签的
  遗留资源与 bind 模式的宿主目录从不删除。
- 🧩 **能力可替换**：每个 seam 都有显式 provider；`SeamKey::ALL` 是权威清单，改动需同步
  `requirements.md §1` 和约定测试。
- 🛡️ **受控执行**：每次出站都经过「判定 → `${credential}` 替换 → 审计」；支持 `network`
  强制模式（移除 sandbox 默认路由）、JSONL 审计、生命周期计量、加密凭据库与空闲挂起。
- 🌐 **Web 工具**：`web_fetch` / `web_search` 仅在出网策略真能服务时挂载；两者都做拼写
  与解析地址的公网闸门、逐跳复查重定向，并绕开 `HTTP(S)_PROXY`（代理会替目标解析，
  把检查移到闸门之外）。仓库发运的 `.env` 模板把 `ARIA_WEB_SEARCH_URL` 指向公网免密钥的
  Scaff Search（代码本身没有默认值，未设置则 `web_search` 不可用），
  响应既接受顶层 `{title,url,snippet}` 数组，也接受其 `results` 包装。
- 🤝 **同一端口也是 A2A agent**：公开 `/.well-known/agent-card.json`，`A2A_DEFAULT_AGENT`
  决定裸 `/a2a` 背后的智能体；`contextId` 复用 `agent_sessions.id`，支持 JSON-RPC、
  HITL `input-required` / `tasks/resume`、SSE 重放与 push。卡片不泄露 instructions、
  凭据或沙箱名。
- 🔗 **agenthub MCP 资源**：agenthub 经 A2A 把 `agenthub.distribution.mcp` 放进
  `message.metadata`，agent 据此把每个资源的工具挂成 `hub__<资源>__<工具>`，调用一律以
  显式 `mcpTool` / `mcpArgs` 回投 agenthub，并仍受该资源的 `tool_allowlist` 约束。
  凭据只留在进程环境（`AGENTHUB_API_KEY` 或每次重读的 key 文件，字面值优先），原始
  key 从不进入跨进程的分发包；key 必须对每个资源有授权，否则未授权资源回 `404`、
  agent 发现不到工具。写工具在 `read_only` 下不注册，其余预设仍过审批接缝。沙箱策略
  按 `(agentmem 资源, 工具名)` 成对匹配放行 agentskill 所需的 7 个只读工具
  （`search_terms`、`graph_retrieve`、`read_knowledge`、`query`、`neighbors`、
  `path`、`check_answerable`），其它资源上的同名工具与其余工具仍需预设与审批。
- 🧠 **递归自我改进**：`SessionEvent` 账本折成带证据的具名病症 → 确定性提案 → 历史重放
  打分 → 人工闸门 → 版本手册 / 共享技能；真实重跑默认关闭，且超时 / 无回执不算通过。
- 🌍 **浏览器工具族**：obscura / chromium / camoufox / lightpanda 四引擎，浏览器容器
  始终由 Docker 拉起，因此四种 `sandbox_provider` 都能拿到 `browser_*`；
  `browser_navigate` 只接受公网 `http(s)`。
- 📚 **多租户与 SDK 一致性**：按 `principal_id` 隔离；五种 SDK 共用冻结的 SSE 事件语义、
  错误分类与 `cloud / local / both` 记忆后端。

## 🚀 部署

> 以下小节对齐 `README_cn.md` §4「生产环境部署」。完整配置表与内网 / 气隙方案见该文档
> §3、§8。

### 1. 在 `.env` 中设置生产值

真实密钥只放本地、git-ignored 的 `.env`，不要写进 `.env.example`：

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
DSH_POOL_DYNAMIC=1
DSH_POOL_LOAD_SCOPE=host
DSH_RECLAIM_HEARTBEAT_SEC=15
DSH_RECLAIM_STALE_SEC=90
DSH_RECLAIM_GRACE_SEC=60
DOCKER_GID=$(stat -c '%g' /var/run/docker.sock)
```

- `AGENT_PERMISSION_PRESET=danger_full_access`（`DSH_PERMISSION_MODE` 是它的 dsh 作用域
  别名）：dsh 自己的 `workspace-write` 后端在随附沙箱镜像里没有 `bwrap`，Docker 默认
  seccomp 又禁止它所需的 user namespace，所以保持默认预设时每次 `bash` 升级都被
  `/v1` 桥回答 `DenyAll`，命令从不执行；改成 `danger_full_access` 后同一次升级回答
  `AutoAllow`，`/v1` 的 turn 才真正跑到沙箱里。A2A 仍是真人通道：`PausingHitl` 把任务
  停在 `input-required`，等 `tasks/resume` 决定。容器加固（`cap_drop=ALL`、
  `no-new-privileges`、非 root 10001）不变，放宽的只是容器内部执行范围。

- `A2A_DEFAULT_AGENT=agent-dsh` 指向 `ensure_schema` 预置的 `agent-dsh`（显示名
  `Agent DSH`；卡片 `name` 与 `description` 取该显示名，分别为 `Agent DSH` 与
  `Agent DSH (A2A agent)`）。id 不存在时裸 `/a2a` 与 well-known 卡片返回 `agent_not_found`；
  `/v1/agents/{id}/a2a` 不受影响。
- `ARIA_WEB_SEARCH_URL` 使用公网免密钥的 Scaff Search，因此 `web_fetch` 与 `web_search`
  都可用；留空则只保留 `web_fetch`。该端点仍要过公网闸门与出网策略，且不走代理。
- `DSH_POOL_MAX` 未设置时启动按宿主在线 CPU 与总内存推导硬上限，所以容器配额低于宿主时
  应显式设置；需要固定上限时再设 `DSH_POOL_DYNAMIC=0`。沙箱回收依赖 Postgres 迁移
  `dsh_sandbox_instances` 与心跳，入口是 agenthub 调用的管理员端点
  `POST /v1/admin/dsh-sandboxes/reclaim`；`DSH_RECLAIM_STALE_SEC` 必须至少是
  `DSH_RECLAIM_HEARTBEAT_SEC` 的两倍。
- 对外暴露服务前，把 `AGENT_CLOUD_API_KEY` 与 `POSTGRES_PASSWORD` 两个占位值换成真实值。

### 2. compose 已带的挂载与端口

- `~/.ariacompute/skills:/app/.aria/skills`：RSI 晋升的技能落在宿主，容器 / 镜像重建后仍在。
- `credentials:/app/.aria/credentials`：命名卷承载加密凭据库。
- `aria-dsh-<tenant>-<session>` 命名卷：按会话预创建并带标签，容器驱逐后复用；空闲或
  owner 失效且超过宽限期后由回收流程删除。bind 模式的宿主目录不受回收影响。
- `${THINKING_FILTER_PORT:-8787}:8787`：把思考过滤器暴露给容器可达地址。端口必须与
  `DSH_THINKING_FILTER_URL` 里的一致（同一台机器上跑第二个栈时改它），否则沙箱经宿主
  访问不到过滤器。
- `host.docker.internal:host-gateway`：`AGENTHUB_BASE_URL` 指向宿主上的 agenthub；
  Docker Desktop 会注入该名字，纯 Linux Engine 靠这条映射。
- `/var/run/docker.sock`：DooD，cloud 经 Engine API 拉起 sandbox。

### 3. 构建与启动

先准备宿主技能目录（容器内 `aria` 用户 uid/gid 为 `10001`，必须拥有该目录）；沙箱镜像
本地缺失时先构建一次（cloud 从不自动拉取），再构建并启动 cloud 镜像：

```bash
# 1) 准备宿主技能目录：容器内 aria 用户的 uid/gid 为 10001，必须拥有该目录
mkdir -p ~/.ariacompute/skills
docker run --rm -v "$HOME/.ariacompute/skills:/skills" alpine:3.21 chown 10001:10001 /skills

# 2) 沙箱镜像：cloud 从不自动拉取，本地没有时先构建一次
just sandbox-image

# 3) 构建 cloud 镜像：PIP_INDEX_URL 指定可达的 PyPI 镜像；BUILD_PROXY 可留空；CARGO_MIRROR 让 cargo 绕开 index.crates.io（经代理批量抓取稀疏索引会挂住）；DOCKER_GID 必须等于宿主机 docker.sock 的属组
docker build \
  --network=host \
  --build-arg BUILD_PROXY=http://127.0.0.1:7897 \
  --build-arg CARGO_MIRROR=sparse+https://mirrors.ustc.edu.cn/crates.io-index/ \
  --build-arg PIP_INDEX_URL=https://mirrors.aliyun.com/pypi/simple \
  --build-arg DOCKER_GID=$(stat -c '%g' /var/run/docker.sock) \
  -f Dockerfile -t ariacompute/agent-cloud .

# 4) 启动 postgres / cloud / nginx
docker compose up -d
```

### 4. 验证

```bash
curl -fsS http://localhost:3000/healthz
curl -fsS -H "Authorization: Bearer <AGENT_CLOUD_API_KEY>" \
  http://localhost:3000/v1/governance/status  # credentials_configured: true
curl -fsS http://localhost:3000/.well-known/agent-card.json  # url = http://localhost:3000/a2a
docker compose exec -T cloud sh -c 'touch /app/.aria/skills/.probe'
ls -l ~/.ariacompute/skills/.probe  # 宿主可见，容器重启后仍在
docker compose exec -T cloud rm -f /app/.aria/skills/.probe
just e2e-compose  # 用 .env.example 渲染整套栈；ARIA_E2E_COMPOSE=1 时真实启动
```

### 5. 几个容易踩的点

- 🧭 `GET /v1/governance/egress-policy` 在没有存储行时返回 revision 1 的虚拟 `deny_all`；
  这不是 env 失效，此时 agent 组装实际使用 `AGENT_EGRESS_MODE=denylist`。可用
  `select count(*) from egress_policies` 返回 `0` 确认。
- 🔄 改完 `.env` 后需要重建 / 重启容器才会生效；只改文件不会改变正在运行的进程。
- 📉 `DSH_POOL_MAX` 未设置时按**宿主**在线 CPU 与总内存推导，容器配额低于宿主时不会
  自动缩小该上限，应显式设置 `DSH_POOL_MAX`（需要固定静态上限时同时设
  `DSH_POOL_DYNAMIC=0`）。回收只在沙箱 dsh 启用时生效，依赖 `dsh_sandbox_instances`
  迁移与 Postgres 心跳；`DSH_RECLAIM_STALE_SEC` 不足心跳两倍会直接启动失败。
