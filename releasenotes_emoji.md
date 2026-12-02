# 发布说明 ✨

## 🧹 create-only 写入返回 409，浏览器目录只剩四引擎

v14 评估里两条「文档和测试对不上」的地方：内存实现把 create-only 写入写成了覆盖，生产却回 409；目录里还挂着两个从未带过引擎本体的镜像。

### 🛡️ 治理

- 🔒 `replace_policy` 先解析现有行：有行 + 没带 `expected_revision` → `policy revision conflict: expected none (create-only), current rN`，**不写入**；没行时照旧建 r2，虚拟 r1 的 `GET` → `PATCH` 不变。
- 🧾 trait 文档与 PG 模块文档同一份契约（PG SQL 未动）；E2E 断言 409 之后 revision 与 allowlist 原样。

### 🌐 浏览器

- ✂️ servo / gosub 直接删掉：镜像只带 runner 与地址表、从不构建引擎，`navigate` / `extract` 必然失败。`BrowserKind` 只剩 obscura / chromium / camoufox / lightpanda。
- 🔀 `parse("servo")` / `parse("gosub")` 返回 `None`；env 写成这两个名字走既有的「未知值回落 Chromium」，不会启动失败。
- 🐳 `release.yml` 只构建 8 个镜像（4 服务 + 4 浏览器），`Dockerfile.servo` / `Dockerfile.gosub` 删除，`the_browser_images_are_published_agent_names` 反向钉住删掉的仓库名。
- 📐 四引擎都走 Playwright，`is_playwright()` 与 `playwright_based` 删除；`BrowserSandbox` 不再豁免 native 结果的 `data.url`，缺了就是协议违规。`runner.mjs` 去掉 `node:child_process` / `nativeArgs` / `runNative`。
- ⚠️ 对嵌入方是破坏性变更：匹配过那两个枚举变体或读过 `playwright_based` 的下游要跟改。
- ✅ `cargo test --workspace` 1501 条、`--all-features` 1502 条全绿；conventions 19 条、`e2e_http` 24 条、runner 10 条；覆盖率统计行 38793/38793（100.00%）。

## 🏢 内网与气隙部署也能跑 dsh

部署链路有三处默认假设能上公网：沙箱镜像从 apt + PyPI 构建、思考过滤器只信任编译进二进制的 `webpki-roots`、而且没有办法把镜像搬到不能 pull 的现场。企业 CA 签发的网关第一轮就 TLS 失败。现在每一处都变成显式配置或显式交付物，公网默认行为不变。

### 🔐 信任

- 🪪 `DSH_CA_CERT` 是唯一入口：PEM bundle 同时给思考过滤器（叠加在 `webpki-roots` 之上）和 `dsh`（`NODE_EXTRA_CA_CERTS`；沙箱里是每会话上传的 `<DSH_SANDBOX_ROOT>/ca.pem`）。缺失、空、非 PEM 一律启动失败，没有 `NODE_TLS_REJECT_UNAUTHORIZED=0` 这种开关。

### 📦 离线

- 🏗️ `--build-arg DSH_OFFLINE=1` 跳过 apt 与 pip 自升级，从 `vendor/dsh-wheels` 走 `--no-index --find-links`；`Dockerfile.sandbox-base` 预置没有 Debian 源时的 apt 包。`--network=none` 实测构建成功。
- 🧳 `scripts/offline_bundle.py` 提供 wheels / install-dsh / extract-runtime / collect / verify / load：镜像 + wheel 闭包打成一个 SHA-256 清单，`load` 先校验再 `docker load`，绝不 pull；宿主机模式用同一份 wheel 离线装，没 Python 就解出 Node SEA。
- 🧬 `--platform` 可重复传（pip 不展开 `manylinux_2_28` → `manylinux2014`），`--python-version` 必须是镜像里的 3.11；`pydantic-core` 同时暴露这两处错配。宿主闭包单独下载。
- 🚦 过滤器关闭 + `network` 强制 + 网关未放行时，启动打一条可操作的 warn（不失败），修法是 `AGENT_EGRESS_ALLOW` 或租户策略行；过滤器开启时模型流量由控制面发出。
- 📖 `docs/intranet-deployment.md` 写全三种交付路径、两种运行方式、CA 挂载、出网、验证清单与排障；README、`.env.example` 与 compose 都指向它。

### 🧪 门禁

- ✅ dsh / cloud 单测与 17 条离线包用例全绿，`./scripts/coverage.sh` 仍是 100% included lines；气隙镜像、在线镜像、真实 collect → verify → load 与宿主机安装都实跑过。

## 🔁 env 出网路径恢复，runner 必须自证协议版本

上一轮有两半没闭合：有文档的 `AGENT_EGRESS_*` 路径是死的（无行租户被 `deny_all` 覆盖），浏览器复查只取决于镜像里的 runner，而它没有任何版本字段、也没有一条测试。这次都补上——镜像构建不进 CI（按需求排除），握手的作用是让旧镜像**大声失败**。

### 🧾 出网

- 🪪 `stored_policy()` 把「没有租户行」与「存了 `deny_all`」分开：无行时 env 策略生效，sidecar 用同一个回落；非法覆盖 fail closed。启动日志写明来源（`tenant_store` / `env_bootstrap`）。
- 🧪 端到端用例：无行租户 + `AGENT_EGRESS_ALLOW=example.com` → `web_fetch` / `web_search` 重新出现。

### 🌐 浏览器

- 🏷️ 每条回答带 `protocol`；第一个操作前先 `version` 握手，每条回答再复查。旧镜像或 Playwright 结果缺 `data.url` → **拒绝执行并销毁容器**（错误里点名重建目录）。
- 🔧 `runner.mjs` 以前是 `.mjs` + `require`，`node` 根本起不来；现已改写为 ESM，`node --test` 可直接测。
- 📏 地址规则只剩 `docker/address-rules.json`（含 IPv4 映射折叠），runner 用 `net.BlockList`；同一份语料由 cargo 与 node 两侧钉住，7/30 处差异归零。
- 🚧 `browser_evaluate` 的词法检查被写明只是「提前失败」：`location['href']` 之类本来就能过，真正的边界是 navigate 闸门 + runner 复查 + 控制面复查。

## 🛡️ 出站闸门按地址判定，工具表只列真能服务的工具

以前闸门只看拼写：`http://127.0.0.1/` 被拒，解析到 `10.0.0.7` 的公共域名却能过。现在两半都判，而且批准的就是 hyper 实际去连的那个地址。同一轮里，工具面不再宣传部署服务不了的能力，覆盖率也把特性开关后面那一半量了进来。

### 🔐 闸门

- 🧭 `dns_guard` 实现 `reqwest::dns::Resolve`：只放行 `is_public_ip` 的答案，公共域名指向 loopback / 私网 / link-local / 云元数据一律在开 socket 前被拒，错误里带主机名。
- 🚫 A2A push 与 `HttpWeb` 都 `no_proxy()`：走代理等于让代理自己解析域名，目标就绕过检查了。要往内网推的部署用 `A2A_PUSH_ALLOW_HOSTS`。
- 🗣️ 拒绝原因沿 `source()` 链拼接，模型能看到**哪一跳、哪个 URL**，而不是一句 `error following redirect for url (…)`。

### 🧰 工具表

- 🌐 `web_*` 只在出站策略真能服务 fetch 时挂载：`deny_all` 不挂、`allowlist` 至少一条、`denylist` 挂；挂载不开出站，调用仍过策略。
- 🖥️ `browser_*` 在所有 sandbox provider 下都可用：浏览器容器始终由 Docker 拉起，`sandbox_provider` 只挑 shell 后端，工具表与 handler 终于对齐。
- 🛑 `browser_navigate` 只接受公网 `http(s)`：拼写闸门与解析出的地址都在容器拉起前判（v11 起解析半在控制面 `ensure_public_resolution`），受治理的沙箱网络是第三层。

### 🧪 门禁

- ✅ `just check` 与 Linux CI 跑 `cargo test --workspace --all-features`；此前只在门禁之外失败的那条 pty 用例已按特性隔离。
- 📊 覆盖率两遍都按 workspace 统计、都要 100%：第二遍开 `web`，`dns_guard.rs` 因此进了 `lcov-web.info`（122 个源文件）。
- 📝 环境变量哨兵同时扫 `env::var` 与 `get("AGENT_…")`：旋钮不进 `.env.example` 与 README 就红。

### ✅ 验证

`cargo test --workspace`（1441 ✅）与 `--all-features`（1442 ✅）全绿；覆盖率两遍 `38069/38082` 计入测量、13 个 artifact、`38069/38069` 计入统计行（100.00%）、0 个排除项。新增的 `every_sandbox_provider_gets_a_servable_browser_family` 对四种 provider 断言工具表有 `browser_navigate`、handler 认领它、loopback 目标仍被拒。

## 🤝 同一个端口也是 A2A 远程 agent

除了 OpenAI beta Agents API，这个进程现在也按 Agent Card 公开自己，并用 A2A JSON-RPC 接受编排器的任务。第二层投影，不是重写：旧路由、冻结的 SSE 信封与 SDK 都没动，也没新增权限码。

### 🔍 发现与鉴权

- 🪪 `aria-agent-a2a` 是纯协议 crate（无 axum / sqlx、无 I/O）：卡片、JSON-RPC 信封与错误码、`Last-Event-ID` 解析与 RFC 3339 辅助，`protocolVersion` 钉在 `1.0.0`。
- 🌐 `/.well-known/agent-card.json`（别名 `agent.json`、`/a2a/agent-card`）与 `/v1/agents/{id}/agent-card.json` 像 `/healthz` 一样在鉴权之后合并 —— 先发现、后持钥。
- 🙈 卡片只带名字与 `A2A_CARDS_FILE` 的描述/技能，不带 instructions、凭据、主体、沙箱名，也不冒称原生工具族。
- 📮 方法级错误装在 HTTP 200 里（非 2xx 会被读成 `resource_unreachable`），`-32001`…`-32008` 的机器名放在 `error.data.code`；只有坏信封是 400，缺令牌 401，缺 scope 403。

### 🧠 任务语义

- 🧵 `contextId` 就是 `agent_sessions.id`：A2A 会话复用同一个 dsh 容器与卷，也出现在控制台里；一个 context 只允许一个在跑的任务，第二个 `message/send` 得 `-32005`，未知 context 新建 `sess_<uuid>`。
- 🧯 `tasks/cancel` 先 CAS、放掉挂起决议、abort，再经 `cancel_harness` → `DshPool::evict` 销毁容器（卷保留给下一次提示）。
- ⏸️ HITL 把任务停在 `input-required`；`tasks/resume` 只认 `metadata.decision`，别的文本是 `-32602` 且任务继续停着，绝不隐式拒绝。
- 📡 `/a2a/stream` 按 `Last-Event-ID` 重放再跟实时流；token 增量只广播不落库，重连拿到状态、工具跨度与最终产物。
- 🔔 push 只收 `http(s)`、不带 userinfo、不跟随重定向，5 秒 + 一次重试，失败记 `push_last` 而不回滚任务。

### ☁️ 配置与存储

- ⚙️ `A2A_DEFAULT_AGENT`（留空则 `/a2a` 与 well-known 回 `agent_not_found`）、`A2A_PUBLIC_URL`（卡片广播的地址，无法从请求推断）、`A2A_CARDS_FILE`（坏文件直接启动失败）。
- 🗄️ `0010_a2a_tasks.sql` 建 `a2a_tasks` 与 `a2a_task_events`，只存粗粒度帧；内存 provider 覆盖同样的离线语义。

### ✅ 验证

`cargo test --workspace`（1386 ✅）、fmt、`clippy -D warnings` 与覆盖率闸门（计入统计的行 37218/37218，100%）全部通过；真实 pgvector 容器下云端 318 条（含两条 `a2a::pg` 与 `0010` 建表）。curl 冒烟：无钥读公开卡片、无 Bearer 得 401、未知任务 HTTP 200 + `-32001`、重放流、沙箱容器内经 thinking 过滤代理真实 `message/send` 得 `pong`、取消运行中任务变 `canceled` 且恰好少一个容器；`scripts/test-api.sh` 38/38。`just dsh-e2e` 在宿主 dsh 上真跑 3 条（真网关 + 双轮过滤代理），native 下同一提示词在 `/a2a` 与 `/v1/agents/sessions/{id}/events` 都完成。

## 🐳 dsh 跑进容器了：默认开启，失败即失败

原来的默认运行时是**宿主子进程**：`dsh` 既调模型也跑它自己的工具，唯一的边界只是权限档。现在整条会话在容器里，宿主进程不再充任边界。

### 🧱 沙箱接缝补齐

- 🔌 `Sandbox` 新增 `exec_attached`（一次长连接 `exec`，双向 stdio）、`copy_in`（tar 上传）、`has_image`；`ExecSpec` 新增 `mounts` / `hardening` / `resources`。默认实现是 `Unsupported`，旧后端不改也能编译。
- ⏱️ 容器跑 keep-alive 而不是 `sleep 3600`：workspace 在容器内准备，再 attach `dsh --profile sdk`，容器活多久会话就活多久。
- 📦 会话工作区落在**命名卷** `aria-dsh-<tenant>-<session>`，不是 bind —— 云端经 `/var/run/docker.sock` 与守护进程对话，bind 源会解析到守护进程那台机器上。
- 🧯 `SandboxShell` 自己强制 `timeout_ms`，超时报 `Unavailable`，并且每条路径都销毁容器。

### 🛡️ 默认与失败语义

- ✅ `DSH_SANDBOX` 默认 `1`：镜像缺失（从不拉取）、workspace 准备失败、技能册上传被拒、harness 无法 attach，任一项都中止启动或销毁容器。
- 🚪 `DSH_SANDBOX=0` 是显式且会打日志的逃生门，绝不静默降级。
- 🧠 thinking 过滤器区分「监听地址」与「容器可达地址」：`DSH_THINKING_FILTER_BIND` / `_URL` 缺一个就在启动时失败，而不是第一轮才炸。
- 💰 harness 容器有独立预算（`DSH_SANDBOX_CPUS/MEMORY/PIDS`，默认 1 CPU / 1 GiB / 512 pids），加入受治理的出网网络并带租户/会话标签。
- 🏗️ `docker build --target sandbox` 产出镜像（uid 10001、`WORKDIR /aria` 不落在挂载点里、pip 走镜像源并可续传），阶段置于最前，`--target sandbox` 不再连带编译整个 workspace。

### ⚠️ 遗留风险（ADR-0027）

- `EGRESS_MODE=network` 下 dsh 是否遵守 `HTTPS_PROXY` 未验证；过滤器需要 sidecar。
- `cap_drop=ALL` 可能与 dsh 自带 sandbox 冲突，回退 `DSH_SANDBOX_HARDEN=0`。
- 1 GiB 是初值；凭据经环境变量进入容器，`docker inspect` 可见；harness 容器不计入 `QuotaGuardSandbox`。

### ✅ 验证

`cargo test --workspace`（1290 ✅）、`fmt`、`clippy -D warnings` 与覆盖率闸门（计入统计的行 35073/35073，100%；测量值 99.98%，仅剩 7 个闭合括号伪影）全部通过；`just sandbox-image` 构建出 650 MB 镜像，Docker 原语的 gated 用例（`ARIA_E2E_DOCKER=1`，2 条）在真实守护进程上通过，`ARIA_DSH_SANDBOX_E2E=1` 跑通容器内 `initialize` 握手。

## ♻️ 递归自我改进：账本变成能力 🧠

每次任务留下的 `SessionEvent` 账本，现在还会被折成诊断：病症 → 候选 → 重放打分 → 人工闸门 → 新版本。没有第二套事件流、没有后台守护、也不热替换。账本与诊断**默认开启**，唯一花钱的真实重跑默认关闭。

### 🧠 诊断

- 📒 `session::insight` 纯折叠出 `EfficiencyReport` / `TurnInsight` / `Pathology`，每条结论都带 `seq` / 工具 / 轮次证据。
- 🔍 六类具名病症：同一工具反复失败、重试风暴、审批被拒循环、压缩抖动、步数预算耗尽、工具参数反复修补。
- 🧱 `ChainPersistence`：审计 sink 权威、账本尽力而为，账本故障不会把已完成的回合变成失败。
- ➕ `ItemDone` 只加可选 `latency_ms`，不加事件变体 —— 旧 JSONL 与冻结的 SSE 信封都不受影响。

### 🧪 验证与闸门

- 🧩 新增 `aria-agent-rsi`：账本去重、规则表提案（零模型调用）、重放打分、带版本号的手册引擎、技能落盘与单飞 sweep。
- 📉 重放增益低于 `min_score_gain` 直接丢弃；没人批准就不发布，`expected_revision` 过期返回 `409`。
- 🌍 跨租户复制缺少适配记录返回 `422` 且不产出资产；非管理员适配返回 `403`。
- 🧾 可选真实重跑：`ModelRerunProbe` 真的调一轮模型（无工具、无沙箱副作用），每次尝试都把 token / 步数 / 耗时 / 结论写进 `rsi_reruns`；超时、报错、空回答、回执写不进去都不算通过。

### ☁️ 云端与复用

- 🛰️ `/v1/rsi/*`：status、sweep、reports、proposals（promote / discard）、playbooks（versions / adapt）；关闭时只有 `POST /v1/rsi/sweep` 返回 `503`，只读查询仍可用。
- 🗄️ `0009_rsi.sql` 建四张按租户分片的表（含重跑回执），晋升在单事务内完成，唯一索引兜住并发发布。
- 🧰 晋升技能落到共享目录 `~/.ariacompute/skills`（`FilesystemSkills` 与 dsh 读的是同一份），手册只是下一轮读取的新版本，绝不热替换运行中的提示词。

### ✅ 验证

`cargo test --workspace`（1150 ✅）、`fmt`、`clippy -D warnings` 与覆盖率闸门（计入统计的行 31650/31650，100%）全部通过。

## 🛡️ 受控执行：出站、审计、计量与凭据 🔐

每个出站请求都经过同一条边界：判定 → 替换 `${credential}` → 审计。开启 `AGENT_EGRESS_ENFORCEMENT=network` 后，这条边界成为唯一出口：sandbox 在 `internal` 网络上运行，唯一可达的对端是不持任何密钥的代理。

### 🚦 出站

- 🧭 `egress` / `audit` / `metering` / `credentials` 四个新接缝，默认实现一律拒绝（漏装配即 fail-closed）。
- 🧾 拒绝会带着策略修订号回到模型：`egress is deny-by-default and x is not on the allowlist (policy rN)` —— 不是超时。
- 🏷️ 策略带修订号，云端过期写入返回 `409`。

### 🐳 网络强制

- 🕳️ sandbox 没有默认路由：无视 `HTTP_PROXY` 的结果是失败，不是泄露。
- 🧊 代理镜像不含密钥、不落盘；身份 = 容器标签 + 来源 IP，缓存 10 秒 / 4096 个。
- 🛑 网络、代理、控制面网络、健康探测任一失败即拒绝启动，绝不降级为 `proxy`。
- 🧱 运行时装配点与浏览器后端内部 sandbox 都被包裹，`shell` / `job_*` / `browser_*` 落在同一网络；`term_*` 在强制模式下不注册。

### 🔐 审计、计量与凭据

- 📜 JSONL 审计按 UTC 日分文件、可设保留期、支持 NDJSON 导出。
- 📊 用量按生命周期状态计量；预留被拒会回滚容器。
- 🗝️ 凭据以 ChaCha20-Poly1305 落盘，支持轮换期限与 header stub；明文只在边界替换，不进日志、事件或审计。
- 📉 工具输出只为模型投影，事件保留原始结果。
- ⏱️ 五个信号全部静默才判定空闲（`AGENT_IDLE_TIMEOUT_SECS`，`0` 关闭）。

### ⚠️ 破坏性变更

- 🧷 `ExecSpec` 新增 `network` / `labels`，仓库外的结构体字面量需改用 `ExecSpec::command(..)`。

### ✅ 验证

`cargo test --workspace`（941 ✅）、`fmt`、`clippy -D warnings` 与覆盖率闸门（99.95% 行覆盖）全部通过。

## ☁️ Rust / Swift / Kotlin SDK 改为云端 API 客户端 🚀

UniFFI 表面不再内嵌运行时：`ariacompute-agent` 现在是 beta Agents API 的薄 HTTP 客户端，词汇与 JS/Python SDK 一致。设备二进制里没有循环、sandbox、工具族，也不需要模型密钥。

### 🧩 新接口

- 🤖 `AriaAgent`（`createSession`、`session`、`run`、`runStreamed`）与 `Session`（`memorize` / `recall` / `itemsJson` / `turnsJson` / `titleJson`）。
- 🧾 配套类型：`AriaAgentConfig`、`ClientOptions`、`MemoryConfig`、`RunResult`、`TokenUsage`、`StreamEvent`、`StreamListener`、`AriaError`。

### ⚠️ 破坏性变更

- 🗑️ 移除进程内运行时、`create_agent_for_tenant[_with]`、`sandbox_provider` / `permission_preset` / `approval_mode`，以及内嵌上下文存储。
- 🔁 绑定已用 `just ffi` 重新生成，Swift/Kotlin 调用方需按 README 示例迁移。

### ✅ 行为保证

- 🧠 记忆仍支持 `cloud`（会话记忆 REST）、`local`（aria memo CLI）与 `both`；缺少 CLI 时是可直接处理的配置错误。
- 🚦 错误类型化（`config` / `auth` / `network` / `api` / `unknown`），`api` 附带 HTTP 状态码。
- 📡 流式把每个 `agent.*` 帧交给 `StreamListener`，并遵守 `maxTurns`；空流是错误，绝不当成空答案。
- 🤝 跨 SDK 一致：JS / Python 与 Rust / Swift / Kotlin 同契约 —— 空流是 `unknown` 错误、未知记忆后端是 `config`、`local` 记忆行统一为 `key: value`（aria memo 数据可互相读取）、`maxTurns` 文案一致。

## 🐋 默认运行时切换为 DeepSeek Harness

- 🧵 `agent_loop` 成为真正的接缝（`AgentLoop` + `LoopContext`），原循环原样保留为 `NativeLoop`，`AGENT_HARNESS=native` 可显式回退。
- 🔌 新增 `aria-agent-dsh`：stdio JSON-RPC 传输、按会话复用的运行时池、审批/提问桥接、唯一的通知→事件映射模块。
- 🛡️ 每个会话独占 `DSH_HOME` 与工作目录，子进程环境为白名单；无审批方即拒绝。
- 🧪 `just dsh-smoke`（假运行时，离线）与 `just dsh-e2e`（真实一轮，缺依赖时明确跳过）。

## 🧩 能力接缝上位，内置 harness 退场 🚀

发布说明的精简速览版。

### 🧩 新内核

- 🔌 每项能力（模型、sandbox、存储、会话、工具、审批、子智能体、调度）现在都是可替换提供方的能力接缝。
- 🧱 `aria-agent-plugin` 在启动时校验插件图：无重复 id、无冲突 `core` 提供方、无环、无缺失依赖，随后冻结 —— `Agent` 一次性解析全部接缝，热路径不再查表。
- 🛠️ 统一工具管线：解析 → 预设 → 审批 → 分发 → 截断/外置。🚫 没有审批提供方时直接拒绝，绝不静默放行。

### 💬 会话与标题

- 📜 `SessionEvent` 是唯一事实来源；本地以 JSONL 批量 flush，云端为投影表。📊 优先采用模型上报的 token 用量，本地估算仅作兜底；上下文超限压缩一次并重试一次。
- 🏷️ 确定性的首条输入标题 + 可选异步提供方覆盖。三个循环（`run`、`run_stream`、`run_event_stream`）均在调用模型前记录并 flush 标题。
- 👶 子会话（`<parent>::sub::<id>`）同样带有标题，并可通过 `GET /v1/agents/sessions/{id}/title` 寻址，按父会话租户鉴权。

### 🤖 编排

- 🧒 进程内子智能体：独立命名空间会话、并发上限与可缓存 `wait`（云端委派深度为 1）。
- 🗂️ 智能体团队是经校验的任务 DAG：环、重复 id 与悬空 id 均被拒绝；认领受依赖关系门控。
- ⏰ 定时任务先推进 `next_run_ms` 再执行，因此重启或第二个副本都不会在同一时刻重复触发。

### ☁️ 平台与 SDK

- 🗄️ 新增幂等且按 `principal_id` 隔离的表：`scheduled_jobs`、`agent_teams`、`session_titles`；新增 `/v1/agent-teams`、`/v1/scheduled-jobs` 与 `GET …/title` 路由。
- 📡 新增 SSE 帧：`agent.turn.approval.*` 与 `agent.turn.usage` —— 原有帧与终态语义不变。
- 📱 `SdkAgentConfig` 新增 `permission_preset` / `approval_mode`；Swift/Kotlin 绑定已重生成，JS/Python 暴露 `result.usage`。

### ⚠️ 破坏性变更

- 🗑️ 删除 `codex` 子模块、其 git 依赖、`rama-*` 精确版本钉、patch 段、`CodexSandbox` 与 `SandboxProvider::Codex`。
- 🛑 `sandbox_provider = "codex"` 现在启动即失败；默认沙箱为 docker。
- 🔒 没有审批代理的部署将拒绝写操作，而非隐式放行。

### 🧪 E2E

- 🌐 真实回环 socket 驱动 beta Agents API：生命周期、SSE、工具、租户、记忆与异常路径。
- 🗄️ Postgres（`DATABASE_URL`）与 🐳 Docker（`ARIA_E2E_DOCKER=1`）场景在缺少依赖时打印原因并跳过。

### ✅ 验证

`cargo test --workspace`（641 ✅，含 5 个 E2E）、JS SDK（53 ✅）、Python SDK（30 ✅），以及 `fmt`、`clippy -D warnings` 与 `just ffi` 全部通过。
