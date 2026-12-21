# 发布说明

## 只读 agentskill MCP 工具通过沙箱策略

v1.21.0 让 agentskill 手册调用的 7 个 agentmem 只读工具在所有权限预设下都可运行。
它们以 `hub__<资源>__<工具>` 的 MCP 工具形式到达 agent，沙箱策略按
`(agentmem 资源, 工具名)` 成对匹配，因此仍兼容随命名空间变化的资源前缀，同时其它
资源上同名工具不会继承只读状态。

- **只读放行，不扩大策略** —— `is_read_only_tool` 仅在资源为 agentmem 资源（含
  命名空间前缀）且工具名为 `search_terms`、`graph_retrieve`、`read_knowledge`、
  `query`、`neighbors`、`path` 或 `check_answerable` 时放行
  `hub__<资源>__<工具>`，并要求恰好两段 `__`，避免构造名把写工具混入。`read_only`
  下 `check_tool` 放行这些调用，`workspace_write` 下也不再需要审批往返。
- **写工具桥接仍受门禁** —— `put_knowledge`、`put_graph_node`、
  `append_graph_edge`、`run_computation`、`rebuild_graph_index` 仍非只读，继续
  要求写预设与审批；不会把 `hub__` 前缀整体加入白名单。回归测试覆盖 7 个放行工具
  （含带命名空间前缀的资源）、其它资源上的同名工具、5 个写工具以及带额外 `__`
  的构造名。
- **发运模板统一出网默认值** —— `docker-compose.yml` 的
  `AGENT_EGRESS_ENFORCEMENT` 默认改为 `off`，并默认
  `AGENT_ALLOW_UNENFORCED_EGRESS=1`，与 `.env.example` 一致：无论照抄 `.env`
  还是直接 `docker compose up`，首次启动都不需要本地 sidecar 镜像；需要强制受控
  出网时显式设为 `network`。
- **浏览器镜像发布版本化合并标签** —— `release.yml` 为全部 4 个浏览器镜像同时合并
  `<tag>` 与 `latest`，并新增 `images-smoke` 任务逐个拉起已发布镜像验证 runner
  协议握手。

## dsh 运行时池随负载伸缩，并回收空闲沙箱与孤儿卷

v1.20.0 让 dsh 运行时池具备弹性，并给沙箱会话加上有界生命周期：每个租户池现在随 CPU
与内存压力在 `DSH_POOL_MIN` 与硬上限 `DSH_POOL_MAX` 之间调整，未设置时硬上限按宿主容量
推导；带标签的容器与预创建的命名卷由仅管理员可调用的
`POST /v1/admin/dsh-sandboxes/reclaim` 按需回收，由 agenthub 定时在每个 agent 实例上
触发。缩容保留活跃 lease 与在途连接；回收清理空闲会话以及死亡或重启 owner 的遗留资源，
同时不碰未带标签的旧资源与 bind 模式的宿主目录。单元测试、真实进程 stdio E2E 与回环
HTTP E2E 覆盖伸缩与生命周期，Kata/Cube 委托测试也不再依赖宿主 Docker 守护进程。

### 主要变更

- **未显式设置时，硬上限随宿主容量推导** —— `DSH_POOL_MAX` 仍是每租户硬上限。未设置时
  启动阶段按宿主在线 CPU 与总内存推导：
  `max(1, min(floor(online_cpus / DSH_POOL_RUNTIME_CPU), floor(MemTotal / DSH_POOL_RUNTIME_MEMORY)))`
  （每 runtime 默认 `1.0` CPU / `1g`）。显式正整数覆盖推导值；`0` 钳制为 `1`，
  非整数会告警并回退到推导值。推导看的是宿主资源而不是容器配额，所以容器配额远低于宿主
  时应显式设置 `DSH_POOL_MAX`。`DSH_POOL_MIN` 必须至少为 `1` 且不大于生效上限；非法的
  下限、阈值或采样间隔会使启动失败。
- **池随负载调整，不打断正在进行的 turn** —— 动态伸缩默认开启
  （`DSH_POOL_DYNAMIC=0` 保留静态上限并停止采样）。每个
  `DSH_POOL_SAMPLE_INTERVAL_SEC`（默认 `10`）采样 CPU 与内存，在低/高阈值之间映射压力
  （`DSH_POOL_CPU_LOAD_LOW/HIGH` 默认 `0.50/1.00`，`DSH_POOL_MEMORY_LOW/HIGH` 默认
  `0.70/0.90`），取两者中较大的压力得到 `DSH_POOL_MIN` 与上限之间的目标值。缩容在池的
  状态锁下更新上限，只按 LRU 回收空闲运行时：活跃 lease 或在途连接绝不会被取消，超过新
  上限的 lease 会正常结束，等后续轮次再回收。扩容立即生效、无需重启；达到当前上限后新会话
  返回池满错误。
- **默认采样宿主整体，Compose 也一样** —— `DSH_POOL_LOAD_SCOPE=host` 采样每在线 CPU 的
  宿主负载与宿主内存。在 Compose 下，dsh 沙箱容器是 agent-cloud 服务 cgroup 之外的兄弟
  容器，只采样自身 cgroup 会漏掉它们制造的压力。`container` 是显式 opt-in，只采样本进程
  自身 cgroup，并在某个 cgroup 文件缺失时按指标单独回退。
- **带标签的沙箱生命周期与管理员回收** —— 容器带所有权标签（`aria.dsh.managed`、
  `aria.dsh.owner`、`aria.dsh.volume_name`、`aria.dsh.created_at`，以及租户/会话 id），
  会话卷预创建时也带对应的 managed/租户/会话标签。`POST
  /v1/admin/dsh-sandboxes/reclaim` 要求管理员身份（否则 `403`），回收未配置时返回不可用
  （例如未启用沙箱 dsh）。它先回收本进程内空闲的池化会话，再扫描带标签的容器与卷：只有
  所有权标签完整、超过创建宽限期且 owner 已不再存活的容器才会被删除（本机按 lease 状态
  判断，其他实例按共享心跳判断）。只要有保留或删除失败的容器仍引用某个卷，该卷就会保留；
  其余卷也要等超过宽限期，且本机存在该会话时还要求会话空闲，才会删除。未带标签的遗留
  `aria-dsh-*` 资源与 bind 模式的宿主目录从不被触碰。
- **所有权心跳共享在 Postgres** —— 迁移 0012 新增 `dsh_sandbox_instances`；每个 agent
  进程每隔 `DSH_RECLAIM_HEARTBEAT_SEC`（默认 `15`）续约自己的行，一旦心跳失效超过
  `DSH_RECLAIM_STALE_SEC`（默认 `90`）就拒绝新会话，心跳恢复后自动重新接受。
  `DSH_RECLAIM_STALE_SEC` 必须至少为 `DSH_RECLAIM_HEARTBEAT_SEC` 的两倍，
  `DSH_RECLAIM_GRACE_SEC`（默认 `60`）保护启动期间创建的资源。孤儿扫描由 Postgres
  advisory lock 串行化，干净扫描后会清理过期 owner 行，并返回回收的空闲会话数、容器数、
  卷数与失败数。非法的回收配置或不可能满足的时间窗口会使启动失败。
- **测试覆盖真实路径** —— `tests/e2e_dsh_pool.rs` 用真实进程 stdio turn 与回环 HTTP
  E2E 覆盖挂起的 SSE turn、负载驱动的缩容/恢复与满容量拒绝；池单元测试覆盖在途连接下的
  裁剪、超限活跃 lease、LRU 回收与立即扩容。Kata/Cube 委托测试改为指向不可达的守护进程
  socket 与不存在的 CLI，不再依赖宿主 Docker 守护进程。

### 升级

- 未设置 `DSH_POOL_MAX` 时不再使用过去固定的默认值 8，而是按宿主 CPU 与内存推导上限。
  推导用的内存预算默认取 `DSH_SANDBOX_MEMORY`（1 GiB），因此上限不会给出沙箱实际吃不下
  的两倍内存。如果你依赖过旧默认值，请显式设置 `DSH_POOL_MAX=8`。动态伸缩默认开启；
  需要固定上限时设置 `DSH_POOL_DYNAMIC=0`；当容器配额低于宿主推导结果时，请显式设置
  `DSH_POOL_MAX`。
- 回收仅在沙箱 dsh 运行时生效，依赖启动时自动执行的 Postgres 迁移。cloud 进程现在每
  `DSH_RECLAIM_INTERVAL_SEC`（默认 300 秒）自行扫描一次，纯 compose 部署无需 agenthub
  也能回收；管理员路由仍可提前触发。对端实例的资源还必须老于
  `DSH_RECLAIM_STALE_SEC × DSH_RECLAIM_ORPHAN_AGE_FACTOR` 才会被本实例删除。请保持
  `DSH_RECLAIM_STALE_SEC >= 2 × DSH_RECLAIM_HEARTBEAT_SEC`，否则启动失败。只会删除超过
  宽限期的带标签资源；未带标签的遗留 `aria-dsh-*` 资源与 bind 模式宿主目录需要手动清理。

## Maven 诊断与不再重复的 dsh 回答

v1.19.1 修的是两条交付路径，没有新增功能面。

- Maven 发布闸门现在识别 Sonatype Portal 的 `FAILED` deployment 报告，并把校验错误
  原样打进日志。以前这类报告被当成 "no purls" 丢掉，然后白等 CDN 传播；现在 bundle
  被拒会立即失败并给出原因。v1.18.0–v1.19.1 的坐标仍被 Portal 拒收，因此没有进入
  Maven Central；闸门修正让下一次尝试可以直接按错误修 bundle。
- dsh 在拼最终答案前，对字节相同的连续 `assistant/message` 与
  `assistant/message/committed` 帧去重。脚本化的一轮对话过去会重复返回同一答案，现在
  只返回一次，经 A2A 路径也一样。回归测试驱动真实子进程，而不是 mock 通道。

## 桥、凭据与部署模板的安全加固

v1.19.0 是加固版本，过去它的说明被并进了 v1.18.0 章节。线路契约未变，但若干「看着
配置了、实际仍会泄露或撞名」的路径被封住。

- 凡是拼 URL 的 agenthub 资源 id 都先校验：A2A 消息里绑定的 id 与
  `AGENTHUB_MCP_RESOURCES` 白名单都不例外。调用方无法诱导桥把部署方的 Bearer token
  发到任意路径；`hub__<resource>__<tool>` 对 `_`、`-`、`.` 分别转义，标点不同但名字
  相近的资源不再静默合并成一个被跳过的工具。
- MCP 客户端调用 `no_proxy()`：集群内 agenthub 仍可直接访问，MCP 参数不会经过环境代理。
- 种子迁移把所有临时表引用加上 `pg_temp.` 前缀，且绝不覆盖后继行中由运维写入的
  instructions。
- 发布模板里的 `AGENTHUB_API_KEY`、`AGENT_CLOUD_API_KEY` 与
  `AGENT_CREDENTIAL_MASTER_KEY` 置空，已知示例值会被拒绝。凭据库以 `0600` 创建，
  短口令与公开占位口令一律拒绝。`AGENT_CLOUD_API_KEY` 留空会让服务以 `default`
  租户开放运行，暴露前必须在本地 `.env` 设置真实密钥。最早带上这些取值的**发布产物**
  是 v1.19.1，而不是 v1.19.0。
- 思考过滤器中继改为绑定宿主 Docker 网桥网关（`THINKING_FILTER_HOST`，默认
  `172.17.0.1`），不再监听所有网卡。它本身没有认证，切勿放到局域网。
- 只有在真有应答方时才广告 dsh 提问能力；`proxy` 出网模式也不再假装自己做了强制。
- RSI 技能目录补上生产者；dsh 双向跳过 `redacted_thinking` 块，内置 adapter 才能
  回放同一轮对话。

## Seed 收敛与文档补齐

v1.17.0 是 v1.16.0 功能版与 v1.18.0 桥接版之间的维护版本，没有新增 API 面。

- 新迁移把遗留 `agent-demo` seed 收敛到 `agent-dsh`。v1.16.0 改了 demo agent 的名字，
  结果两个 seed 指向同一个概念上的 agent；如果运维改过 `agent-demo` 而 `agent-dsh`
  的 instructions 为空，迁移保留前者文本，然后删掉重复行。
- README 与 `.env.example` 按改名后的代码刷新；两种语言的 v1.16.0 发布说明也一并补上
  ——那个版本发布时没有自己的章节。

## agenthub MCP 资源走 A2A，以及在任何引擎上都照模板部署

v1.18.0 让经 agenthub 调用的 agent 能发现并调用 agenthub 的 MCP 资源，并让独立
compose 栈在纯 Linux Engine 上与 Docker Desktop 上部署方式一致。部署本身也进入了
测试：`tests/e2e_compose.rs` 每次运行都渲染发运模板，按需真实启动。

### 主要变更

- **MCP 资源以绑定形式到达，而不是密钥** —— agenthub 经 A2A 调用本 agent 时，把
  `agenthub.distribution.mcp` 放进 `message.metadata`。agent 通过 agenthub 列出每个
  资源的工具，并以 `hub__<资源>__<工具>` 暴露；每次调用都以显式 `mcpTool` /
  `mcpArgs` 回投 agenthub，且仍受该记录 `tool_allowlist` 的约束。只发 prompt 的调用
  方保留旧路径：取白名单第一个工具并传 `{"query": prompt}`。
- **凭据留在进程环境里** —— 分发包要跨进程边界，所以 agenthub 的原始 key 从不进入
  绑定：agenthub 用 `auth_scheme` + `credential_env` 声明变量名，本侧读取
  `AGENTHUB_API_KEY` 或每次调用都重读的 key 文件（字面值优先）。key 必须对每个资源
  **有授权**；未授权的资源返回 `404`，这就是「key 存在但一个工具都发现不到」的原因。
- **写操作留在审批接缝后面** —— `read_only` 根本不注册写工具，更严格的预设把任务停在
  `input-required` 等真人回答，只有 `danger_full_access` 自己放行升级请求。
- **模板在纯 Linux Engine 上可用** —— `docker-compose.yml` 把
  `host.docker.internal` 映射到宿主网关。Docker Desktop 会注入这个名字，纯 Engine
  不会；缺了映射时启动依然成功，但桥会把 agenthub 报成不可达、注册不到任何工具。
  `AGENTHUB_BASE_URL` 是**容器侧**地址（`http://host.docker.internal:3500`），而
  `A2A_PUBLIC_URL` 对宿主上的调用方保持 `http://localhost:3000`。
- **两个栈可以共用一台机器** —— 思考过滤器的发布端口改为 `THINKING_FILTER_PORT`
  （默认 8787）。它必须与 `DSH_THINKING_FILTER_URL` 里的端口一致，因为工具容器是经
  宿主、而不是经 compose 网络访问过滤器。
- **部署是一个 E2E 场景** —— `tests/e2e_compose.rs` 在临时工程里把 `.env.example`
  复制成 `.env`，断言模板渲染出的桥目标、引导密钥、A2A 源站、数据库 URL 与网关映射。
  `ARIA_E2E_COMPOSE=1`（或 `just e2e-compose`）会用同一份副本在空闲主机端口上启动
  postgres + cloud，并检查 `GET /healthz`、真实的 `POST /v1/agents`（说明迁移已跑）、
  A2A 卡公布的源站，以及容器的环境变量与 `HostConfig.ExtraHosts`。镜像未缓存时打印
  原因跳过；无论成败都会删掉栈、卷与临时目录，断言失败也一样。
- **环境变量契约覆盖到了这座桥** —— 文档守卫此前看不到 `AGENTHUB_`：前缀表里只有
  `AGENT_`（要求 `AGENT` 后紧跟下划线），而五个键里有四个是经
  `nonempty_env("…")` 而不是 `env::var("…")` 读取的。现在两种形状都在契约内，模板与
  两份 README 的环境变量表也逐项记录。

### 本次安全加固

- **资源 id 在 URL 生成之前就被校验** —— A2A 消息里的绑定 id 和部署侧
  `AGENTHUB_MCP_RESOURCES` 白名单里的 id，都要先过 `is_valid_resource_id()`
  （1–64 字节、仅 `[A-Za-z0-9._-]`、显式拒绝 `.` 和 `..`）才会拼请求。调用方再也不能
  让桥带着部署级 agenthub Bearer 打到任意路径。`hub__<资源>__<工具>` 里的资源前缀
  现在会区分地转义 `_`、`-`、`.`，仅靠标点区分的两个资源不会再撞成同一个工具并被静默跳过。
- **桥不遵守 `HTTP_PROXY`** —— MCP 客户端使用 `no_proxy()`。集群内 agenthub 保持可达，
  环境代理也看不到 MCP 参数。原来依赖 `HTTP_PROXY` 访问 agenthub 的部署需要改掉这个假设：
  桥的流量直连。
- **种子迁移不再碰同名永久表** —— 所有临时表引用（含第一句 `DROP`）都加了 `pg_temp.`
  前缀；旧行的 instructions 只在继任者自己的 instructions 为空时才折入，operator
  配置过的文本不会被覆盖。
- **模板里的示例 key 不再是凭据** —— `.env.example` 中 `AGENTHUB_API_KEY`、
  `AGENT_CLOUD_API_KEY`、`AGENT_CREDENTIAL_MASTER_KEY` 均为空；代码也会拒绝被照抄进
  本地 `.env` 的已知示例值。此前公开的 `AGENT_CLOUD_API_KEY` 能让任何调用方成为
  bootstrap Admin（包括访问 `/a2a`）。凭据库现在以 `0600` 权限创建文件，拒绝短于
  16 字节的主密钥和已知占位符。注意：**`AGENT_CLOUD_API_KEY` 为空时服务以 OPEN 模式
  运行（`default` 租户）** —— 要在本地 git-ignored 的 `.env` 里设置真实密钥才会开启认证。
- **`enforcement=proxy` 说清了它做什么** —— 它只从已在运行的 `AGENT_EGRESS_PROXY_URL`
  注入 `HTTP_PROXY`/`HTTPS_PROXY`；既不建网络也不起代理，未设置 URL 时启动会告警。
  只有 `network` 模式才是端到端的强制出网管控。
- **思考过滤中继不再发布到所有宿主网卡** —— compose 现在只把它绑定到宿主的
  Docker 桥网关（`THINKING_FILTER_HOST`，默认 `172.17.0.1`）。它按设计**无认证**；
  不要把它暴露到局域网或公网。
- **dsh 只在真能回答时广告提问能力** —— `initialize` 握手只在已安装的处理器确实能
  处理 `user-question/ask` 时发送 `capabilities.userQuestions`；无头运行保持静默，
  不会让运行时等待一个没人能给出的答案。

### 升级

- 不设 `AGENTHUB_BASE_URL` 时桥保持关闭，现有 `.env` 行为完全不变。只设 URL 而没有
  可用 key 等于发起未认证调用：先给 key 授好权限，或者干脆不设 URL。
- 若同一台机器上已有别的栈占用 8787，请设置 `THINKING_FILTER_PORT`，并把
  `DSH_THINKING_FILTER_URL` 里的端口一起改，否则沙箱无法访问过滤器。

## 工具权限预设、dsh 提问改走真实线格式，模板默认带 web search

v1.16.0 新增部署级工具权限预设，修好 dsh 的提问通道（此前把工具名当成 JSON-RPC
方法名，每个提问都变成 `-32601`），并让发运模板开箱带 web search。预置默认智能体
改了名字，升级时旧行的历史也会一起迁过来，而不是留在旧 id 下。

### 主要变更

- **一个权限旋钮，boot 期校验** —— `AGENT_PERMISSION_PRESET` 取值
  `read_only` / `workspace_write`（代码默认）/ `danger_full_access`，只在
  `app::agent_config` 读一次；拼写不认识就**启动失败**，不会悄悄收窄每一轮。
  显式预设压过 `DSH_PERMISSION_MODE`，后者只在 `harness=dsh` 时生效。dsh 池里
  只有 `danger_full_access` 装 `AutoAllow`，其余一律 `DenyAll`。
- **提问走 `user-question/ask`** —— 之前把工具名 `ask_user_question` 当成方法名，
  握手又用 snake_case 的 `approval_requests`（被 dsh 静默忽略），于是每个提问都回
  `-32601`。现在请求是一批
  `{requestId, sessionId, questions:[{id, question, options?}]}`，回包每问一项
  `{answers:[{id, selected, custom?}]}`：命中标签进 `selected`，否则进 `custom`。
- **失败即拒绝，并说明原因** —— 通道不可用时回 JSON-RPC `-32001` / `-32002` 并带
  原因，**绝不**回落成 allow；空的 `answers` 也不再被当成隐式批准。池桥与 A2A 桥
  （`PausingHitl`）共用同一份 `approval::*` 请求/回包形状，不会再各写一套。
- **新 `.env` 就能搜** —— provider 除了裸数组，还接受 Scaff 的 `{results:[…]}` 包装；
  模板把 `ARIA_WEB_SEARCH_URL` 指向公网免密钥的 Scaff 端点。该变量仍然**没有代码
  默认值**：未设置时 `web_search` 回 `Unavailable`，`web_fetch` 不受影响。模板里的
  端点是第三方服务，依赖它的可用性、或把查询发给它之前，请先替换。
- **默认智能体是 `Agent DSH`** —— 预置 `id: agent-dsh` / `name: Agent DSH`，A2A
  卡片的 name 与 description 跟随显示名，所以 `A2A_DEFAULT_AGENT=agent-dsh` 对外
  发布 `Agent DSH (A2A agent)`。库里仍有 `agent-demo`（或更老的
  `playground-demo`）时，boot 会把该行收敛到 `agent-dsh`：行内容整体复制，
  `runs` / `agent_sessions` / `session_turns` / `a2a_tasks` 的引用一并跟着走，
  在一个幂等事务里完成；运营通过 API 设过的名字不会被覆盖。
- **compose 生产化** —— nginx healthcheck 探 `127.0.0.1`；`proxy` 强制模式下
  `AGENT_EGRESS_NETWORK` 留空（既不建网络也不起代理）；thinking-filter 中继发布到
  `8787` 供沙箱访问；模板开启加密凭据库；cloud 镜像构建走 sparse crates 镜像。
- **文档里的端点现在会被测** —— conventions 新增守卫，把文档里每个 `/v1/...`
  路径与路由实际注册的路径逐条比对；此前那个并不存在的治理策略端点引用已全部清除。

### 升级

- 请对照自己的 `.env` 复核 `AGENT_PERMISSION_PRESET` 与
  `AGENT_EGRESS_ENFORCEMENT`。发运模板选的是 `danger_full_access`，而 `proxy`
  模式不建出网网络，照抄模板等于让沙箱里的工具直连公网。模板里的
  `AGENT_CREDENTIAL_MASTER_KEY=your-credential-master-key` 仍是占位口令，对外暴露
  服务前必须替换。
- 种子迁移在 boot 时自动执行。升级后 `GET /v1/agents` 应只剩一个预置智能体
  （`agent-dsh`），无需手工 SQL。

## 治理 create-only 写入返回 409，浏览器目录只剩四个引擎

v14 完整性评估里有两条「文档与测试各说各话」的行为：create-only 的治理写入在内存实现里
能静默覆盖租户策略，而生产路径回 409；目录里还挂着两个引擎，可它们的镜像从来没带过引擎本体。

### 主要变更

- **create-only 就是 create-only** —— `MemoryGovernanceStore::replace_policy` 原先把
  `expected_revision: None` 当成「不设守卫」，直接在存储行上写 `revision + 1`；
  `PgGovernanceStore` 的 `ON CONFLICT DO NOTHING` 却回 `409`。现在内存实现先解析现有行：
  有行且没带 revision → 返回 `policy revision conflict: expected none (create-only), current rN`
  且**不写入**；没有行时照旧建 r2，对虚拟 r1 的 `GET` → `PATCH` 不受影响。trait 文档与 PG
  模块文档写同一份契约（PG SQL 未改）。E2E 用例现在断言 409，且事后 revision 与 allowlist
  原样未变。
- **servo / gosub 是删除，不是弃用** —— 两个镜像只带 runner 与地址表、从不构建引擎本体，
  `navigate` / `extract` 必然失败。`BrowserKind` 只留 obscura / chromium / camoufox /
  lightpanda；`parse("servo")` 与 `parse("gosub")` 返回 `None`，env 默认值写成这两个名字会走
  既有的「未知值回落 Chromium」。`release.yml` 只构建 8 个镜像（4 服务 + 4 浏览器），
  `Dockerfile.servo` / `Dockerfile.gosub` 已删除。
- **结果契约只剩一种** —— 原生引擎退场后 `is_playwright()` 与 `BrowserSpec::playwright_based`
  没有调用者，一并删除；`BrowserSandbox` 不再给「native」结果豁免 `data.url`，任何引擎成功却
  没带 URL 都算协议违规。`runner.mjs` 的 `node:child_process` 路径与 `nativeArgs` / `runNative`
  同批删除。
- **对嵌入方是破坏性变更** —— 下游若匹配过那两个枚举变体、或读过 `playwright_based`，需要跟着
  改；保留的四个引擎名字、镜像与 env 覆盖都不变。

## 内网与气隙部署也能跑 dsh

部署链路有三处默认假设能上公网：沙箱镜像从 apt + PyPI 构建、思考过滤器只信任编译进
二进制的 `webpki-roots`、以及没有任何把镜像搬到不能 pull 的现场的手段。企业 CA 签发的
网关在第一轮就 TLS 失败。现在每一处要么变成显式配置，要么变成显式交付物，公网部署的
默认行为不变。

### 主要变更

- **单一 CA 入口** —— `DSH_CA_CERT` 接受 PEM bundle，同时喂给两段：思考过滤器把根证书
  叠加在 `webpki-roots` 之上，`dsh` 拿到 `NODE_EXTRA_CA_CERTS`（host 模式是原路径，
  sandbox 模式是每会话上传到 `<DSH_SANDBOX_ROOT>/ca.pem` 的那份）。文件缺失、为空或
  不是 PEM 都启动失败；不提供 `NODE_TLS_REJECT_UNAUTHORIZED=0`。
- **沙箱镜像可以离线构建** —— `--build-arg DSH_OFFLINE=1` 跳过 apt 与 pip 自升级，改用
  `vendor/dsh-wheels` + `--no-index --find-links`；`Dockerfile.sandbox-base` 为没有 Debian
  镜像源的现场预置 apt 包。`--network=none` 构建已实测通过。
- **一个交付包，或一个 venv** —— `scripts/offline_bundle.py`（wheels / install-dsh /
  extract-runtime / collect / verify / load）把镜像与 wheel 闭包打成一个带 SHA-256
  清单的包；`load` 先校验再 `docker load`，绝不 pull。宿主机模式（`DSH_SANDBOX=0`）用
  同一份 wheel 严格离线安装，目标没有 Python 时用 `extract-runtime` 直接取 Node SEA 二进制。
- **ABI 也是契约** —— `--platform` 可以重复传，因为 pip 不会把 `manylinux_2_28` 展开成
  `manylinux2014`；`--python-version` 必须写镜像里的 3.11。`pydantic-core` 同时暴露这两处
  错配。宿主闭包与镜像闭包分开下载。
- **出网给建议，而不是静默拒绝** —— 过滤器关闭时，沙箱里的 dsh 自己拨网关；`network`
  强制模式没放行该主机时启动只告警（不失败），修法是 `AGENT_EGRESS_ALLOW` 或租户策略行。
  过滤器开启时模型流量由控制面发出。
- **文档** —— `docs/intranet-deployment.md` 覆盖三种交付路径、两种运行方式、CA 挂载、
  出网、验证清单与排障；两个 README、`.env.example` 与 compose 都指向它。

## env 出网路径恢复，浏览器 runner 必须自证协议版本

上一轮有两半没闭合：有文档的 `AGENT_EGRESS_*` 路径其实是死的（无行租户被 `deny_all` 覆盖，
写「在这里加主机」毫无作用）；浏览器复查只取决于镜像里的 runner，而没有测试、没有 CI 构建、
也没有任何版本字段能证明它在。这次两半都补上——**把镜像构建纳入 CI 不在本轮范围**，
握手的作用是让旧镜像大声失败，而不是静默跳过。

### 主要变更

- **无行即 env 策略** —— `GovernanceStore::stored_policy()` 把「没有行」与「存了 `deny_all`」
  分开：`build_agent` 只在有行时 seed，`/internal/egress/policy` 用同一个回落（同一个 env
  reader；非法覆盖 fail closed 到 `deny_all`），启动日志写明来源
  （`tenant_store` / `env_bootstrap`）。`GET /v1/governance/egress-policy` 仍返回存储行——它的
  revision 正是带守卫的 `PATCH` 要回填的那个。
- **runner 协议带版本号** —— 每条回答都带 `protocol`；第一个操作之前先做 `version` 握手，
  每条回答再复查。无法自证 `>= 1` 的镜像、或 Playwright 结果缺 `data.url`，一律**拒绝执行
  并销毁容器**，绝不静默跳过复查。报错里点名 `crates/aria-agent-browser/docker/`：升级请重建镜像。
- **`runner.mjs` 以前根本起不来** —— 它是 `.mjs` 却满是 `require`，`node` 直接
  `ReferenceError: require is not defined`。改写为 ESM + 入口守卫，`node --test` 才能直接
  测它的纯函数。`runNative` 也不再把手（模型）给的 URL 拼进 shell 命令（改 `execFileSync` argv）。
- **地址规则只剩一份** —— `docker/address-rules.json`（v4 CIDR + v6 loopback / unspecified /
  unique-local / link-local，外加复刻 `Ipv6Addr::to_ipv4` 的映射折叠）；runner 用
  `net.BlockList`，自己不再实现任何地址逻辑。同一份语料由
  `tests/runner_rules.rs`（cargo）与 `docker/runner.test.mjs`（`just runner-test`，CI job
  `browser-runner`）两侧钉住，评估里那 7/30 处差异回不来。
- **`evaluate` 的词法兜底被如实写明** —— `location['href']`、`window['open']`、
  `eval("loc"+"ation…")` 本来就能过。真正的边界是 navigate 闸门、runner 操作后的 URL 复查
  （现在由协议保证）与控制面复查；不要再往黑名单里堆（ADR-0012）。

## 出站闸门改按解析后的地址判定，工具表只列真能服务的工具

过去的 SSRF 闸门只是拼写检查：`is_public_url` 会拒绝 `http://127.0.0.1/`，却放行解析到
`10.0.0.7` 的 `https://internal.example.com`。现在闸门有两半，而且它批准的那个地址**就是**
hyper 实际去连的地址。同一轮里，工具面不再宣传部署服务不了的能力，覆盖率闸门也多了第二遍，
把特性开关后面那一半真正量出来。

### 主要变更

- **判定挪到解析后的地址** —— `agent_core::seams::dns_guard`（特性 `dns-guard`）实现
  `reqwest::dns::Resolve`：`PublicResolver` 只返回 `is_public_ip` 的答案，于是指向
  loopback / 私网 / link-local / 云元数据空间的公共域名在开 socket 之前就被拒，报错里带主机名。
  A2A push 与 `HttpWeb` 都装它并调用 `no_proxy()`——`HTTP(S)_PROXY` 会自己解析域名，把目标搬到
  检查之外。`allowing(pred)` 让确实要往内网推的部署继续用 `A2A_PUSH_ALLOW_HOSTS`。
- **拒绝原因能到模型** —— 两个客户端都用同一个 `describe_error` 拼接 `source()` 链，所以一次被拒
  的重定向会说明**哪一跳**、**哪个 URL** 被拒；只打 `Display` 会停在
  `error following redirect for url (…)`，而那正是旧测试在断言的东西。
- **`web_*` 只在 fetch 真能成功时挂载** —— `app.rs::web_family_is_servable` 读的是**生效**的
  出站策略：有租户行时读行，没有行时读 `AGENT_EGRESS_*` 引导值（v11 F1——本段最初写的时候
  env 路径其实不可达）：`deny_all` 不注册，`allowlist` 至少要有一个公网拼写条目，`denylist` 注册。
  挂载本身不开出站，每次调用仍过策略；`web_search` 仍需 `ARIA_WEB_SEARCH_URL`。
- **`browser_*` 在所有 sandbox provider 下都能服务** —— 浏览器容器始终由 Docker 后端拉起
  （ADR-0012），`sandbox_provider` 只决定 agent *shell* 沙箱的后端，因此
  docker / kata / cube / browser 都会注入 `BrowserToolHandler`，工具表与 handler 对齐
  （ADR-0016 §4）；`browser` 仍可作为合法取值（兼容），但不再决定该族是否挂载。
- **`browser_navigate` 只接受公网 `http(s)` 目标** —— 两半都在 `BrowserSandbox::navigate`
  里、容器拉起之前执行：拼写闸门与域名解析出的地址（`ensure_public_resolution`，与
  `web_fetch` 共用规则），`browser_extract` 因此读不回内网页面。下一轮把解析那一半搬进了
  **控制面**；受治理的沙箱网络仍是第三层（ADR-0024 / ADR-0025）。
- **`--all-features` 进了门禁** —— `just check` 与 Linux CI job 都跑
  `cargo test --workspace --all-features`；断言「关掉 pty 时报 Unsupported」的那条用例改为
  `#[cfg(not(feature = "pty"))]`，此前它只在门禁之外失败。
- **覆盖率闸门同时量两套特性** —— 两遍都按 workspace 统计、都要求 100%：第二遍打开
  `aria-agent-tools/web`，因此 `core/seams/dns_guard.rs` 会出现在 `lcov-web.info` 里。
  最初试过单包 pass 并被否决：它编译了那个模块却不报告它，缺口就是这样一直绿的。
- **部署旋钮不写文档就红** —— `tests/conventions.rs` 现在同时扫 `env::var("…")` 与治理层的
  `get("AGENT_…")` 间接读取，三个出站旋钮和浏览器引擎无法再漏在 `.env.example` 与两份 README 之外。

### 配置

| 变量 | 默认 | 含义 |
| --- | --- | --- |
| `AGENT_EGRESS_MODE` | `deny_all` | `deny_all` / `allowlist` / `denylist`，同时决定 `web_*` 是否挂载 |
| `AGENT_EGRESS_ALLOW` | _(空)_ | `allowlist` 下可达的主机（`*.` 表示子域）；为空则不挂 `web_*` |
| `AGENT_EGRESS_DENY` | _(空)_ | 恒被拒的主机；`denylist` 下其余全部可达 |
| `A2A_PUSH_ALLOW_HOSTS` | _(空)_ → 仅公网目标 | 允许非公网的 push 目标（`host` / `host:port`），注册时判一次、每次 POST 前再判一次 |
| `ARIA_WEB_SEARCH_URL` | _(空)_ → `web_search` 不可用 | 带 `{query}` 的端点模板；端点自身必须公网可达，且仍受出站策略约束 |
| `ARIACOMPUTE_BROWSER_ENGINE` | `chromium` | 浏览器 run 的起始引擎；无法识别的值回退而不阻断启动 |

### 行为变更

- 默认 `deny_all` 下不再提供 `web_fetch` / `web_search`。需要它们的部署把
  `AGENT_EGRESS_MODE` 设为 `allowlist` 并给出条目（或用 `denylist`）。
- 公共域名解析到内网地址时一律拒绝，即使出站策略允许该名字——策略决定*谁*可达，解析器决定
  答案*是否*公网。
- `browser_navigate` 拒绝非 `http(s)` scheme 与 loopback / 私有 / link-local 目标；
  `browser_*` 现在在每种 provider 下都出现。没有 Docker 守护进程的部署会拿到 spawn 错误，
  而不是 "unknown tool"。
- 把 A2A 回调推进自己内网的部署，必须把那些主机写进 `A2A_PUSH_ALLOW_HOSTS`；留空即仅公网。

### 验证

`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`（含
`--all-features` 同款）、`cargo test --workspace`（1441 条）与
`cargo test --workspace --all-features`（1442 条）全绿。`./scripts/coverage.sh` 两遍均通过：
`38069/38082` 计入测量、13 个 closing-delimiter artifact、`38069/38069` 计入统计的行
（100.00%）、0 个 `LCOV_EXCL_LINE`；`web` 那一遍报告 122 个源文件，其中 `dns_guard.rs` 的
160 条插桩行全部覆盖。新增用例 `every_sandbox_provider_gets_a_servable_browser_family` 为四种
provider 各建一次 run，断言 `browser_navigate` 既在工具表里**又**有 handler 认领，且 loopback
目标仍在任何容器 ensure 之前被拒。环境变量哨兵用「临时改名 `.env.example` 一行」实测过
（先红后绿）。

## 同一个端口现在也是 A2A 远程 agent

`aria-agent-cloud` 原本只说一种协议：OpenAI beta Agents API。agenthub 这类编排器无法把它注册成远程
agent——它按 Agent Card 约定发现对端，再用 A2A JSON-RPC 驱动。于是同一个进程现在也说这套协议
（ADR-0028）：同一个端口、同一把 key、同一个会话存储。它是第二层投影而不是重写——`/v1/agents/**`、
冻结的 SSE 信封与各 SDK 都没改，也没有新增权限码（`write` 覆盖 `message/*`、`cancel`、`resume` 与
push `set`；`read` 覆盖 `get`、push `get` 与重放流）。

### 主要变更

- **独立的协议 crate** —— `aria-agent-a2a`（不依赖 axum / sqlx，无 I/O）承载卡片与任务类型、
  JSON-RPC 信封与错误码表、`Last-Event-ID` 解析与 RFC 3339 辅助。`protocolVersion` 为 `1.0.0`。
  卡片只带 agent 名与 `A2A_CARDS_FILE` 的 description/skills——绝不带 `instructions`、凭据、主体或
  沙箱名——也不宣传原生工具族，因为默认 dsh harness 的工具跑在容器里。
- **卡片公开，方法不公开** —— `/.well-known/agent-card.json`（别名 `agent.json`、
  `/a2a/agent-card`）与 `/v1/agents/{id}/agent-card.json` 像 `/healthz` 一样在 `require_auth`
  **之后**合并；JSON-RPC 与重放流在它**之前**注册，因此每个方法都继承 Bearer 鉴权，并在分发器里
  再做一次 scope 判定。未知 agent 返回 `404 {"error":{"code":"agent_not_found"}}`；
  `A2A_DEFAULT_AGENT` 留空时 well-known 卡片返回同一机器码，而按 agent 的路由照常可用。
- **方法级错误装在 HTTP 200 里** —— 非 2xx 会被调用方读成 `resource_unreachable`，所以
  `-32001`…`-32008` 以 JSON-RPC error 对象返回，机器名放在 `error.data.code`
  （`task_not_found`、`invalid_state_transition`…）。只有信封损坏是 `400`；缺令牌或令牌错误是
  `401`，缺 scope 是 `403 insufficient_scope`。
- **`contextId` 就是会话，一个 context 只跑一个任务** —— 它映射到 `agent_sessions.id`，因此 A2A
  会话复用同一个 dsh 容器与卷，也会作为普通 turn 出现在控制台里。第二个 `message/send` 打到忙碌的
  context 得到 `-32005`，而不是两条交错的运行；未知 context 会新建 `sess_<uuid>`。
- **`tasks/cancel` 销毁容器** —— 先 CAS 状态、放掉挂起的决议、abort 运行，再由 `cancel_harness`
  驱逐会话运行时（`DshPool::evict`），于是沙箱传输层销毁容器，而卷保留给下一次提示。重启后
  `fail_orphans` 把遗留的行收尾。
- **流可重放** —— `GET /a2a/stream?task=&since=` 认 `Last-Event-ID`，然后跟实时任务；帧是纯 SSE
  （没有 JSON-RPC 信封），同时带 `kind` 与旧的 `event`。token 增量只广播、不落库，所以重连拿到的是
  状态、工具跨度与最终产物。
- **HITL 把任务停住** —— `PausingHitl` 同时对接审批与提问两个接缝。`tasks/resume` 只认
  `metadata.decision`；其他文本是 `-32602` 不匹配，任务**继续**停在 `input-required`，绝不隐式
  拒绝。native 注入同一个对象给 `ApprovalBroker` / `UserQuestions`；dsh 经 `SessionTag` 注入的
  `sessionId` 到达。
- **push 回调节制很小** —— `tasks/pushNotification/set|get` 或 `message/send` 的 `configuration`
  块注册一个 `http(s)` 地址，不允许 `user:pass@`；不跟随重定向，每次投递 5 秒、只重试一次，失败记进
  `push_last` 而不回滚任务状态。
- **存储** —— `migrations/0010_a2a_tasks.sql` 建 `a2a_tasks` 与 `a2a_task_events`（只存粗粒度帧，
  每条查询都按 `principal_id` 过滤）。内存 provider 覆盖同样的离线语义。

### 配置

| 变量 | 默认值 | 含义 |
| --- | --- | --- |
| `A2A_DEFAULT_AGENT` | _（空）_ | `POST /a2a` 与 well-known 卡片背后的 agent；留空时回 `agent_not_found`，`/v1/agents/{id}/a2a` 仍可用 |
| `A2A_PUBLIC_URL` | `http://127.0.0.1:<端口>` | 调用方实际访问本服务的源；卡片广播 `{A2A_PUBLIC_URL}/a2a`。卡片无法从被代理的请求推断，真实部署必须显式设置 |
| `A2A_CARDS_FILE` | _（空）_ | 可选的 camelCase JSON，覆盖卡片的 `description` 与 `skills`；文件损坏会启动失败，而不是被忽略 |

### 破坏性变更

- `AppState` 新增 `a2a` 与 `cancel_harness`；本 crate 之外的字面量构造需补
  `a2a: A2aState::disabled()` 与 `cancel_harness: None`。
- `A2aRuntime::open` 返回 `Result<TaskChannel, ContextBusy>`：调用方必须自己决定「context 忙」的
  含义，而不是让两条运行交错。

### 验证

`cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、
`cargo test --workspace`（1386 通过）与 `./scripts/coverage.sh`（计入统计的行 37218/37218 全覆盖）
全部通过。真实 `pgvector/pgvector:pg16` 容器下云端 318 条通过，含两条 `a2a::pg` 用例与 `0010`
建出两张表。接真 Postgres 的 curl 冒烟：无钥读到公开卡片、无 Bearer 得 `401`、未知任务 HTTP 200
+ `-32001`、重放流、在 dsh 容器内经 thinking 过滤代理真实 `message/send` 得到 `pong`、对运行中的
任务 `tasks/cancel` 变为 `canceled` 且恰好销毁一个容器；`scripts/test-api.sh` 38/38。`just dsh-e2e`
在宿主 dsh 上跑通真实网关的 3 条用例，native 模式下同一提示词在 `/a2a` 与
`/v1/agents/sessions/{id}/events` 都完成。

## dsh 现在跑在容器里

默认的 turn 运行时原本是**宿主子进程**：`dsh --profile sdk` 在与控制面同一个文件系统上执行
模型调用**和它自己的工具**，唯一的边界是 dsh 的 `workspace-write` 权限档——那是一条逻辑规则，
不是文件系统边界。ADR-0027 把这条会话搬进容器，且**默认开启**。

### 主要变更

- **会话容器，不是命令容器** —— sandbox 接缝补上 `exec_attached`（一次长连接 `exec`，双向
  stdin/stdout）、`copy_in`（tar 上传）与 `has_image`；`ExecSpec` 补上 `mounts` / `hardening` /
  `resources`。新增的 `Sandbox` 方法默认 `Unsupported`，所以既有后端不改也能编译。
- **keep-alive + attach（形态 F2）** —— 否决 `attach_container`：Docker 的
  `NewlineLogOutputDecoder` 假定 tty，而 harness 说的是 8 字节帧的 JSON-RPC。改为让容器跑
  `while true; do sleep 3600; done`，在容器内准备 workspace，然后才 attach
  `dsh --profile sdk`。原来 1 小时的上限消失：容器活多久，会话就活多久。
- **命名卷而非 bind** —— 云端经 `/var/run/docker.sock` 与守护进程对话（DooD），bind 源路径会在
  **守护进程那台机器**上解析。会话落在 `aria-dsh-<tenant>-<session>`，也正是因此，会话在空闲
  回收后、以及容器重建后都能找回状态。控制面与守护进程确实共享文件系统时可用
  `DSH_SANDBOX_MOUNT=bind`。
- **失败即失败** —— `DSH_SANDBOX` 默认 `1`；镜像缺失（任何地方都不拉取）、workspace 准备失败、
  技能册上传被拒、harness 无法 attach，都会中止启动或销毁容器。没有静默的宿主回退——那会把
  "已沙箱化"变成一句没人校验的声明。`DSH_SANDBOX=0` 是显式、会打日志的逃生门。
- **thinking 过滤器认识容器** —— 容器里的 `127.0.0.1` 就是容器自己，所以
  `DSH_THINKING_FILTER_BIND` 决定代理监听在哪，`DSH_THINKING_FILTER_URL` 是 harness 实际拨号
  的地址。沙箱模式下开着过滤器却没有可达的非回环 URL，会在启动时就失败，而不是拖到第一轮。
- **独立预算** —— harness 容器不是一条 shell 命令：它有单独的
  `DSH_SANDBOX_CPUS/MEMORY/PIDS`（默认 1 CPU / 1 GiB / 512 pids），加入受治理的出网网络并带上
  租户/会话标签，`GATEWAY_*` 与代理变量经白名单注入——绝不透传宿主环境。
- **`SandboxShell` 自己管超时** —— 超过 `timeout_ms` 的命令报 `Unavailable`，且无论走哪条路径
  （含超时路径）都会销毁容器。
- **镜像可构建** —— `docker build --target sandbox` 产出它（venv dsh 软链到
  `/usr/local/bin/dsh`、uid 10001、`WORKDIR /aria`，避免 runc 在会话挂载点里建出 root 属主的
  目录）。该阶段置于最前，否则旧版 builder 会为 `--target sandbox` 编译整个 workspace；pip
  默认走镜像源并开启续传——约 100 MB 的 runtime wheel 从 pypi.org 在消费级网络上下不完。

### 配置

| 变量 | 默认值 | 含义 |
| --- | --- | --- |
| `DSH_SANDBOX` | `1` | 容器化 harness；镜像或 workspace 不可用则启动失败 |
| `DSH_SANDBOX_IMAGE` | `ariacompute/agent-dsh-sandbox:latest` | 由 `just sandbox-image` 构建或从发布拉取；cloud 本身从不拉取 |
| `DSH_SANDBOX_MOUNT` | `volume` | `volume`（`aria-dsh-<tenant>-<session>`）或 `bind`（目录必须对 `DSH_SANDBOX_USER` 可写） |
| `DSH_SANDBOX_ROOT` / `DSH_SANDBOX_BIN` | `/aria/session` / `/usr/local/bin/dsh` | 容器内挂载点与可执行文件 |
| `DSH_SANDBOX_VOLUME_PREFIX` | `aria-dsh` | 卷名前缀 |
| `DSH_SANDBOX_CPUS` / `DSH_SANDBOX_MEMORY` / `DSH_SANDBOX_PIDS` | `1.0` / `1g` / `512` | harness 容器预算 |
| `DSH_SANDBOX_USER` / `DSH_SANDBOX_HARDEN` | `10001:10001` / `1` | 非 root 用户；丢弃全部 capability + `no-new-privileges` |
| `DSH_THINKING_FILTER_BIND` / `DSH_THINKING_FILTER_URL` | `127.0.0.1:0` / _（空）_ | 过滤器监听地址 / 容器可达地址 |

### 破坏性变更

- `build_host_config(res, runtime, spec: &ExecSpec)` 取代了原 `network: Option<&str>` 参数；
  仓库外调用方需传 spec（挂载、加固与限额都从它读）。
- `DshConfig` 新增 `session_root` / `session` / `sandbox`；请用
  `DshConfig::for_session_like(..)` 或 `..Default` 式构造。
- `DSH_SANDBOX` 默认开启：用 `dsh` harness 的部署现在必须本地已有镜像。要保留旧的宿主子进程
  行为（以及它更弱的边界），设 `DSH_SANDBOX=0`。
- 显式留空的 `DSH_SANDBOX_IMAGE` / `DSH_SANDBOX_BIN` / `DSH_SANDBOX_VOLUME_PREFIX` 现在是错误，
  不再回落默认值。

### 遗留风险（记录在 ADR-0027，本轮未解决）

- `EGRESS_MODE=network` 会移除默认路由；dsh 在该模式下是否遵守 `HTTPS_PROXY` 未经验证，
  过滤器代理还需要 sidecar。
- `cap_drop=ALL` 可能弄坏 dsh 自带的内部 sandbox；回退是 `DSH_SANDBOX_HARDEN=0`。
- 1 GiB 是初值：真实回合被 OOM kill 就调高 `DSH_SANDBOX_MEMORY`。
- 凭据以环境变量进入容器，`docker inspect` 能看到。
- harness 容器不计入 `QuotaGuardSandbox` 的计量。

### 验证

`cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、
`cargo test --workspace`（1290 通过）与 `./scripts/coverage.sh`（计入统计的行
35073/35073 全覆盖；测量值 99.98%，7 个闭合括号伪影不计入）全部通过。
`just sandbox-image` 构建出 650 MB 镜像，Docker 原语的 gated 用例对
（`ARIA_E2E_DOCKER=1`，2 条）在真实守护进程上通过，`ARIA_DSH_SANDBOX_E2E=1`
完成容器内的 `initialize` 握手。

## 递归自我改进：让账本变成能力

每次任务本来就会留下 `SessionEvent` 账本。RSI（ADR-0026）把同一份账本折成诊断，
把诊断出的病症变成手册或技能候选，用候选自己的历史重放给它打分，再经带版本号的人工
闸门才发布。没有第二套事件流、没有后台守护、也不热替换。账本与诊断**默认开启**；
唯一花钱的真实重跑保持默认关闭。

### 主要变更

- **`aria-agent-core` 里的纯内核** —— `session::insight` 把记录折成
  `EfficiencyReport` / `TurnInsight` / `Pathology`，每条结论都带证据（`seq`、工具、
  轮次）。报告给的是六类具名病症（同一工具反复失败、重试风暴、审批被拒循环、上下文
  压缩抖动、步数预算耗尽、工具参数反复修补），而不只是一个分数；单份报告受
  `max_records` / `max_turns` 约束，并显式给出 `truncated` 标记。
- **事件契约只做加法** —— `SessionEvent::ItemDone` 增加
  `latency_ms: Option<u64>`（`#[serde(default)]`）；不新增变体，因此旧 JSONL 仍可解析、
  冻结的 SSE 信封不变。harness 不测耗时时，报告退回步数/重试维度而不是报错。
- **`ChainPersistence`** —— 一次写入按顺序扇出到多个 sink：第一个是权威（失败即整体失败，
  `SessionRecorder` 会重试），其后为尽力而为。云端仍是标题投影在前、RSI 账本作为可选的
  第二个 sink，因此账本出问题不会把已完成的回合变成失败回合。
- **新增 `aria-agent-rsi`**（`publish = false`，只依赖 `aria-agent-core`）——
  `RsiLedger`（按 `(principal, session, seq)` 去重、有界窗口）、
  `DeterministicReflection`（病症 → 候选的规则表，带作用域与参数清单，**零模型调用**）、
  重放 `validate`（增益低于 `min_score_gain` 即丢弃）、`PlaybookEngine`
  （`current` / `propose` / `promote` / `list_versions`）、`FilesystemSkillSink`，
  以及单飞的 `RsiSweep`（并发调用返回 `busy`）。
- **两个新接缝** —— `rsi`（`ReflectionEngine`）与 `playbook`（`PlaybookStore`），已登记
  进 `SeamKey::ALL`；未登记的键仍会在启动期 `UnknownSeam`，未接线的
  `NoReflection` / `NoPlaybooks` 一律 fail-closed。
- **云端接口** —— `GET /v1/rsi/status`、`POST /v1/rsi/sweep`、
  `GET /v1/rsi/reports` 与 `/{id}`、`GET /v1/rsi/proposals`、
  `POST /v1/rsi/proposals/{id}/promote` 与 `/discard`、
  `GET /v1/rsi/playbooks/{key}` 与 `/versions`、
  `POST /v1/rsi/playbooks/{key}/adapt`。RSI 关闭时 `POST /v1/rsi/sweep` 返回 `503`
  （只读查询仍可用）；`expected_revision` 过期返回 `409`（候选留在待审）；未适配的
  跨租户复制返回 `422` 且不产生任何资产；非管理员适配返回 `403`；未知 id 返回 `404`。
  对外视图不含 `principal_id`。
- **存储** —— `migrations/0009_rsi.sql` 新增 `rsi_reports`、`rsi_proposals`、
  `rsi_playbooks`、`rsi_reruns`（幂等、按 `principal_id` 分片）。所有查询都过滤租户，晋升在单事务内
  完成，`UNIQUE (principal_id, domain, key, revision)` 让并发发布在约束上失败，而不是
  互相覆盖。内存 provider 覆盖同一套语义，离线可测。
- **真实重跑闸门** —— `ModelRerunProbe` 把一条记录过的任务在候选手册下真实跑一轮模型。
  探针按设计不挂工具，因此验证不会变成第二次生产事故；每次尝试都往 `rsi_reruns` 写回执
  （prompt/completion token、模型轮次、工具调用 = 0、耗时、结论）。超时、模型报错、空回答、
  回执写不进去，任何一条都不算通过。因为花钱，它保持默认关闭（`AGENT_RSI_REAL_RERUN`）。
- **复用而非热替换** —— 晋升产出的是「下一轮读取」的新**版本**；技能落到共享目录
  `AGENT_RSI_SKILLS_DIR`（默认 `~/.ariacompute/skills`），也就是 `FilesystemSkills`
  扫描、每个 dsh 会话工作区链入的同一个目录（Unix 为 symlink，其他平台复制，目录为空则
  跳过）。运行中会话的系统提示词不会被改写。

### 配置

| 环境变量 | 默认值 | 含义 |
| --- | --- | --- |
| `AGENT_RSI_ENABLED` | `true` | 总开关。设 `false` 时：不入账、不 sweep、无定时器，一轮对话只保留单个持久化 sink |
| `AGENT_RSI_AUTO_PROMOTE` | `false` | 验证通过后无需人工审批即发布（仅限受控部署） |
| `AGENT_RSI_SWEEP_SECS` | `0` | 进程内 sweep 间隔；`0` 表示交给外部 cron 调 `POST /v1/rsi/sweep` |
| `AGENT_RSI_SWEEP_THRESHOLD` | `3` | 累计多少不健康轮次后触发一次 sweep |
| `AGENT_RSI_DOMAIN` | `default` | 进程内定时器 sweep 所用的业务域 |
| `AGENT_RSI_SKILLS_DIR` | `~/.ariacompute/skills` | 共享技能目录：RSI 写入、`FilesystemSkills` 读取、dsh 链入 |
| `AGENT_RSI_REAL_RERUN` | `false` | 真实重跑闸门：每次验证一次无工具模型调用，回执落 `rsi_reruns` |
| `AGENT_RSI_RERUN_TIMEOUT_MS` | `600000` | 单次重跑超时；超时按 `inconclusive` 处理，绝不放行 |

### 兼容性说明

- 仓库外如果直接写字面量构造 `SessionEvent::ItemDone`，需要补上 `latency_ms`
  （通常是 `None`）。线上格式保持向后兼容，只是结构体字面量多了一个字段。
- `RsiConfig::default().enabled` 与 `AGENT_RSI_ENABLED` 的默认值都改为 `true`；
  依赖「不设即关闭」的部署需要显式设 `AGENT_RSI_ENABLED=false`。
- `DshConfig` 新增 `skills` 字段，仓库外的结构体字面量需要补上
  （或用 `DshConfig::for_session(..)` 构造）。

### 验证

`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、
`cargo test --workspace`（1150 通过）与 `./scripts/coverage.sh`（计入统计的行
31650/31650 全部覆盖；实测 99.93%，差的 23 行是闭合定界符假象，不含语句）全部通过。

## 统一模型网关配置

`GATEWAY_BASE_URL` / `GATEWAY_API_KEY` / `GATEWAY_MODEL` 现在同时为
`AGENT_HARNESS=dsh` 与 `native` 提供模型配置。独立的
`DEEPSEEK_BASE_URL` / `DEEPSEEK_API_KEY` 已移除，`GATEWAY_*` 也不再回退到
`OPENAI_*`。dsh 会通过其子进程白名单接收这些网关值；设置 `GATEWAY_MODEL` 时，
模型 id 由它决定。

## 受控执行：单一出站边界、审计、计量与凭据

每个出站请求现在都经过同一条边界：判定、替换、记录（ADR-0025）。开启
`AGENT_EGRESS_ENFORCEMENT=network` 后，这条边界成为**唯一**出口：sandbox 运行在
`internal` 的 Docker 网络上，唯一可达的对端是一个不持有任何密钥的代理（ADR-0024）。

### 主要变更

- **四个新接缝** —— `egress`、`audit`、`metering`、`credentials`。每个的默认实现都
  是拒绝而非放行（`DenyAllEgress`、`NoAuditConfigured`、`NoMeteringConfigured`、
  `NoCredentials`），因此漏装配就是 fail-closed。
- **新增 `aria-agent-governance`** —— `EgressGateway`（判定 → 替换
  `${credential}` → 审计 → 计量）、`LocalForwardProxy`（HTTP/1.1 absolute-URI
  转发 + `CONNECT` 盲转发）、`JsonlAuditSink`（按 UTC 日分文件、保留期清理、NDJSON
  导出）、`MeteringLedger` + `QuotaGuardSandbox`（预留被拒即回滚容器）、
  `GovernanceProjector`（只为模型投影工具输出，事件里保留原始结果）、
  `FileCredentialStore`（落盘 ChaCha20-Poly1305、轮换期限、header stub），以及基于
  五个独立信号的空闲检测。
- **新增 `aria-agent-egress-proxy`** —— 独立镜像，不持有密钥、不落盘。它通过
  `/internal/egress/*` 实现同一组接缝，所以判定、脱敏与审计语义是复用而不是另写一套。
  身份就是来源 IP：控制面按容器标签（`aria.tenant_id` / `aria.session_id`）解析，缓存
  10 秒 / 4096 个；未知来源一律拒绝，声称的 `principal_id` 与来源 IP 不符同样拒绝 ——
  被攻陷的代理也无法跨租户。
- **启动即失败，绝不降级** —— `network` 模式下，服务先创建网络、启动代理、把代理接入
  控制面网络并探测健康，任何一步失败都带着下一步动作退出。不会静默退回 `proxy` 模式。
- **结构性覆盖** —— 包裹发生在运行时装配点（`Agent::with_*`），也覆盖浏览器后端内部的
  Docker sandbox，因此 `shell`、`job_*`、agent loop 与 `browser_*` 都落在 internal
  网络上。`term_*` 不注册（宿主 PTY，容器网络覆盖不到）；`cube` 拒绝自定义网络与标签，
  但会转发代理环境变量；恢复的检查点同样接入该网络并带上通过认证的租户标签。
- **云端接口** —— `/v1/governance/*`：策略修订（过期写入返回 `409`）、审计与 NDJSON
  导出、用量、状态（强制模式 + 代理健康）、凭据元数据（配置了凭据库时），以及检查点与
  恢复。四张按 `principal_id` 分片的表（`egress_policies`、`audit_events`、
  `usage_events`、`sandbox_checkpoints`）以 `CREATE TABLE IF NOT EXISTS` 建立，已有
  数据库无需手工迁移；凭据本身仍在加密的端侧存储中。
- **可观测** —— 代理不是 compose 服务：`docker network ls` 能看到 internal 网络、
  `docker ps` 能看到 sidecar；拒绝会以
  `egress is deny-by-default and x is not on the allowlist (policy rN)` 的形式回到
  模型，而不是超时。

### 配置

| 环境变量 | 默认值 | 含义 |
| --- | --- | --- |
| `AGENT_EGRESS_MODE` | `deny_all` | `deny_all` \| `allowlist` \| `denylist` |
| `AGENT_EGRESS_ALLOW` / `AGENT_EGRESS_DENY` | *（空）* | 主机模式；`*.` 匹配子域 |
| `AGENT_EGRESS_ENFORCEMENT` | `proxy` | `proxy` \| `network` \| `off`（需 `AGENT_ALLOW_UNENFORCED_EGRESS=1`） |
| `AGENT_EGRESS_NETWORK` / `AGENT_EGRESS_PROXY_URL` | `aria-egress` / `http://aria-egress-proxy:8080` | internal 网络名与 sandbox 内可达的地址 |
| `EGRESS_PROXY_IMAGE` / `EGRESS_PROXY_TOKEN` | — / 每次启动生成 | sidecar 镜像（`network` 必填）与共享令牌 |
| `CONTROL_PLANE_URL` | *（`network` 必填）* | 代理如何访问本服务 |
| `AGENT_AUDIT_DIR` / `AGENT_AUDIT_RETENTION_DAYS` | `<workspace>/.aria/audit` / `30` | JSONL sink；`0` 表示永久保留 |
| `AGENT_METERING` / `AGENT_COMPRESSION` | `on` / `on` | 用量账本 / 面向模型的投影 |
| `AGENT_CREDENTIALS_DIR` / `AGENT_CREDENTIAL_MASTER_KEY` | *（未设置即关闭）* / 开启时必填 | 加密凭据库 |
| `AGENT_IDLE_TIMEOUT_SECS` | `900` | `0` 关闭挂起 |

### 破坏性变更

- `ExecSpec` 新增 `network` 与 `labels`，仓库外的结构体字面量不再编译；请改用
  `ExecSpec::command(..)` 并设置新字段。
- `allowlist` 模式却没给主机清单不会导致启动失败，而是在每次调用时拒绝所有请求；想明确
  表达「全拒绝」请用 `deny_all`。
- `network` 强制缺少 `EGRESS_PROXY_IMAGE`、`CONTROL_PLANE_URL` 或代理未运行时拒绝启动。

### 验证

`cargo fmt --all -- --check`、`cargo clippy --locked --workspace --all-targets
-- -D warnings`、`cargo test --locked --workspace`（941 通过）与
`./scripts/coverage.sh`（行覆盖 99.95%，25127/25140；剩余行要么是带说明的
`// LCOV_EXCL_LINE` 例外，要么是闭合定界符假象）全部通过。

## Rust / Swift / Kotlin SDK 改为云端 API 客户端

UniFFI 表面不再内嵌运行时：`ariacompute-agent` 现在是 beta Agents API 的薄 HTTP
客户端，词汇与 JS/Python SDK 一致。设备二进制里没有循环、sandbox、工具族，也不需要
模型密钥（ADR-0025）。

### 主要变更

- **新接口**：`AriaAgent`（`createSession`、`session`、`run`、`runStreamed`）、
  `Session`（`memorize` / `recall` / `itemsJson` / `turnsJson` / `titleJson`）、
  `AriaAgentConfig`、`ClientOptions`、`MemoryConfig`、`RunResult`、`TokenUsage`、
  `StreamEvent`、`StreamListener`、`AriaError`。
- **移除**：进程内运行时、`create_agent_for_tenant[_with]`、
  `sandbox_provider` / `permission_preset` / `approval_mode`，以及内嵌上下文存储。
- **记忆**仍支持 `cloud`（会话记忆 REST）、`local`（aria memo CLI）与 `both`；
  缺少 CLI 时是可直接处理的配置错误。
- **错误**类型化（`config` / `auth` / `network` / `api` / `unknown`），`api` 附带
  HTTP 状态码。
- **流式**把每个 `agent.*` 帧交给 `StreamListener`，并遵守 `maxTurns`；空流是错误，
  绝不当成空答案。
- **跨 SDK 一致**：JS 与 Python 现在遵循同一契约 —— 空流是 `unknown` 错误、未知记忆
  后端是 `config`、`local` 记忆行统一为 `key: value`（SDK 与 CLI 写入的 aria memo
  数据可互相读取），`maxTurns` 文案也完全一致。
- 绑定已用 `just ffi` 重新生成，Swift/Kotlin 调用方需按 README 示例迁移。

## 默认运行时切换为 DeepSeek Harness

每一轮对话现在默认由 **DeepSeek Harness（dsh）** 执行：dsh 以外部子进程
（`--profile sdk`）形式启动，通过 stdio 上的逐行 JSON-RPC 通信。turn 循环、模型
调用与工具执行归 dsh；本仓库继续负责 Cloud API、记忆、多租户与冻结的流式信封。

### 主要变更

- **`agent_loop` 成为真正的接缝**：`AgentLoop` + `LoopContext`；原循环原样搬进
  `NativeLoop`，可用 `AGENT_HARNESS=native` 显式回退（ADR-0019）。
- **新增 `aria-agent-dsh`**：stdio 传输（8 MiB 帧上限、stderr 排空）、带超时且
  失败即拒绝的 JSON-RPC 客户端、按会话复用的运行时池（握手一次、空闲回收、容量
  上限），以及唯一的纯函数映射模块（dsh 通知 → `AgentEvent` / `SessionEvent`）。
- **审批与提问桥接**到已安装的接缝：缺少提供方即拒绝并回传原因，绝不默认放行。
  每个会话独占 `DSH_HOME` 与工作目录；子进程环境为白名单。
- **接缝契约对齐 dsh**：四类角色（`core`/`seam`/`bundle`/`service`），dsh 拼写作为
  别名接受（`approval`、`terminals`、`spillStore` 等），注册顺序即优先级，
  `dispose` 逆装配顺序释放；`service` 键拒绝注册 provider。
- **新增任务**：`just dsh-smoke`（假运行时，离线）与 `just dsh-e2e`（真实一轮；
  缺少 `ARIA_DSH_E2E=1`、`dsh` 或凭据时明确跳过）。

### 配置

| 环境变量 | 默认值 | 含义 |
| --- | --- | --- |
| `AGENT_HARNESS` | `dsh`（云二进制） | `dsh` 或 `native` |
| `DSH_BIN` | `PATH` 上的 `dsh` | 运行时可执行文件 |
| `DSH_HOME_ROOT` | `.aria/dsh` | 每租户/每会话的 home 根目录 |
| `DSH_POOL_MAX` | `8` | 每租户活跃运行时上限 |
| `DSH_IDLE_TTL_SEC` | `900` | 空闲回收窗口 |
| `DEEPSEEK_BASE_URL` / `DEEPSEEK_API_KEY` | — | OpenAI 兼容端点 |
| `ARIA_AGENT_HARNESS` | `native` | 原生 SDK 显式启用 |

## 早期：能力接缝内核，移除内置 harness

本次发布用可组合的 agent 内核取代原先基于 codex 的单循环 harness。每一项能力
都是一个带有默认提供方的能力接缝；Cloud API（OpenAI beta Agents 兼容）、UniFFI
表面与 JS/Python SDK 依然是唯一对外出口。

### 主要变更

- **插件内核**（`aria-agent-plugin`）：`PluginManifest`、`SeamKey`、`SeamRole`
  与 `Registry` 构建器。装配时按 `requires` 拓扑排序，拒绝重名 id、`core` 键多
  提供方、缺失依赖与成环，成功后冻结。`Agent::with_handlers` 一次性解析全部
  接缝，热路径不再查表（ADR-0014）。
- **统一工具管线**：解析 → 权限预设 → 审批 → 分发 → 结果后处理。无审批方时调用
  被判为 `unavailable` 并拒绝，原因回灌模型；超长结果截断并外置存储。`fs` /
  `shell` / `jobs` 共享单一 sandbox 根目录；`web_fetch` 施加 SSRF 防护、重定向与
  响应体上限以及 content-type 白名单（ADR-0016）。
- **会话事件流成为唯一事实来源**：`SessionEvent`（`turn_started`、`step`、
  `item_*`、`text_*`、`approval`、`usage`、`compacted`、`title_set`、`turn_*`）、
  批量 flush 且失败可重试的 `SessionRecorder`，以及 `SessionProjection::replay`。
  本地为 JSONL，云端表是投影。用量优先取模型上报，缺失时本地估算；上下文超限
  压缩一次并重试一次（ADR-0015）。
- **标题全链路可用**：确定性的首条输入标题（只写一次）加可选异步提供方覆盖。
  `run`、`run_stream`、`run_event_stream` 三个入口记录同一套回合事件，并在调用
  模型前 flush 标题，因此被委派的子 agent 也会得到可寻址的会话标题。
  `GET /v1/agents/sessions/{id}/title` 读取投影；子会话 id
  （`<parent>::sub::<id>`）通过父会话的租户归属鉴权。
- **多智能体与调度**（`aria-agent-orchestrator`）：进程内子智能体（独立命名空间、
  并发上限、可缓存的 `wait`）；经校验的任务 DAG 团队（依赖门控认领）；定时任务
  先推进 `next_run_ms` 再执行，并通过单飞 ticker 防重复（ADR-0017）。
- **真实 socket 的 E2E 套件**：生产 axum router 绑定到临时回环端口，由真实 HTTP
  客户端驱动，覆盖 beta Agents 生命周期、SSE 帧、工具调用、租户隔离、记忆与异常
  路径。Postgres/pgvector 与 Docker 场景在缺少依赖时打印跳过原因。

### 新增 crate

- `aria-agent-plugin` — manifest、注册表、装配校验、冻结句柄。
- `aria-agent-tools` — fs、shell、jobs、terminal（`pty`，默认关闭）、skills、
  web（`web`，默认关闭）、ask_user、plan、todo、memo 工具族；memo 工具从
  `aria-agent-core` 迁出。
- `aria-agent-orchestrator` — `subagent_*`、`team_*`、`schedule_*` 工具。

`aria-agent-core` 拆分为 `agent_loop`、`prompt`、`token_meter`、`seams/*` 与
`session/*`；它依旧不依赖任何具体存储实现。

### 云端 API 与 SDK

- 新增迁移 `0006_scheduled_jobs`、`0007_agent_teams`、`0008_session_titles`
  （幂等，均带 `principal_id`）。
- 新增路由 `/v1/agent-teams`、`/v1/scheduled-jobs` 与
  `GET /v1/agents/sessions/{id}/title`；编排工具族按 principal 注入，子智能体
  使用深度为 1 的子 agent 工厂。
- SSE 新增 `agent.turn.approval.requested`、`agent.turn.approval.resolved` 与
  `agent.turn.usage` 帧；原有帧序列与终态语义不变。
- `SdkAgentConfig` 新增 `permission_preset` 与 `approval_mode`；Swift/Kotlin
  绑定已通过 `just ffi` 重生成。JS 与 Python 解码新帧并暴露 `result.usage`
  （`TokenUsage`）。

### 破坏性变更

- 删除 `codex` 子模块、全部 codex git 依赖、`rama-*` 精确版本钉、
  `[patch.crates-io]` 段、`CodexSandbox` 与 `SandboxProvider::Codex`（ADR-0018）。
- `sandbox_provider = "codex"` 现在是硬配置错误，不再静默回退；默认沙箱为
  docker，kata/cube/browser 仍可选择。
- 没有审批提供方的部署将拒绝写操作，而非隐式放行；无人值守写入需要显式配置
  `approval_mode = auto` 与写权限预设。
- 已废弃的 `Agent::new` / `with_model` / `with_sandbox` 仍作为薄包装保留；
  `shell` 工具名与参数形状保持不变。

### 验证

`cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、
`cargo test --workspace`（641 通过）、`just e2e`（5 通过；DB/Docker 场景缺依赖时跳过）、
`just ffi`、`just sdk-js-test`（53 通过）与 `just sdk-py-test`（30 通过）均通过。
