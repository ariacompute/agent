# Requirements

Six modules compose the agent platform. Each maps to a crate/deliverable.

## 1. Plugin registry & capability seams
* Every capability is a seam with a default provider. The authoritative list is
  `SeamKey::ALL` in `crates/aria-agent-plugin/src/manifest.rs` (54 keys); this
  mirrors it in declaration order, and `tests/conventions.rs` fails when the two
  drift apart:
  `llm`, `sandbox`, `sandbox_policy`, `fs`, `shell`, `jobs`, `terminal`,
  `storage`, `session`, `session_persistence`, `session_query`, `session_title`,
  `compaction`, `system_prompt`, `approvals`, `user_questions`, `skills`, `web`,
  `browser_use`, `subagents`, `agents`, `teams`, `schedule`, `working_directory`,
  `agent_loop`, `tools`, `token_meter`, `plugin_manager`,
  `connection_authentication`, `forge`, `worktrees`, `mcp_resources`,
  `computer_use`, `attachments`, `deepseek_llm_api_extensions`, `credentials`,
  `authorization`, `session_telemetry`, `file_references`, `subprocess`,
  `ptc_runtime`, `speech_to_text`, `spill_store`, `directory_picker`,
  `workflow_engine`, `lsp`, `egress`, `audit`, `metering`, `rsi`, `playbook`,
  `otel`, `product_telemetry`, `deepseek_auth`.
  Those are the canonical (interning-table) spellings; dsh's `ctx.*` camelCase
  (`sessionPersistence`, `userQuestions`, `browserUse`, ...) are accepted as
  inbound aliases from `SeamKey::ALIASES`, and `otel`, `product_telemetry` and
  `deepseek_auth` are **services** rather than swappable seams.
* `aria-agent-plugin` assembles providers from `PluginManifest`s: one provider per
  `core` key, topo-sorted `requires`, duplicate/cycle detection, frozen snapshot.
* Any assembly failure is a boot error (`PluginError`), never a runtime surprise.

## 2. Agents Cloud API (Rust + Postgres + pgvector)
* axum HTTP service exposing the **OpenAI beta Agents** resource surface:
  * `POST /v1/agents`, `GET /v1/agents`, `GET /v1/agents/{id}`,
    `POST /v1/agents/{id}` (update), `DELETE /v1/agents/{id}`
  * `POST /v1/agents/sessions`, `GET /v1/agents/sessions`,
    `GET /v1/agents/sessions/{id}`, `POST /v1/agents/sessions/{id}` (update),
    `DELETE /v1/agents/sessions/{id}`
  * `POST /v1/agents/sessions/{id}/events` (blocking turn),
    `POST /v1/agents/sessions/{id}/events/stream` (SSE)
  * read-only `…/items`, `…/turns`, `…/subagents`
  * `501` for `vaults`, `agents/environments` (+files/templates) and
    `…/artifacts`
* Requests accept `OpenAI-Beta: agents=v1`. Auth is Bearer / ApiKey +
  Postgres `api_keys` (sha256), multi-tenant via `principal_id`.
* Calls the model through `aria-agent-core`'s `OpenAiModel` (feature `openai`);
  `GATEWAY_BASE_URL` / `GATEWAY_API_KEY` / `GATEWAY_MODEL` configure it. There is
  no `OPENAI_*` fallback: a blank gateway URL/key fails instead of reaching
  api.openai.com.
* **Streaming contract (frozen).** `agent.turn.created` →
  `agent.turn.in_progress` → `agent.turn.item.added` / `agent.turn.item.done` →
  `agent.turn.output_text.delta` → `agent.turn.output_text.done` →
  `agent.turn.completed` (terminal) or `agent.turn.failed` on error. Each frame
  carries `event_id`, `session_id`, `turn_id`, `sequence_number`; there is no
  `[DONE]` sentinel. Mapping lives in
  `crates/aria-agent-cloud/src/event_envelope.rs`.
* **Context memory**: Postgres + pgvector (`context_fragments`,
  `vector(256)`, HNSW cosine index), sharded per principal, hybrid
  vector + keyword recall. pgvector missing ⇒ startup fails (ADR-0010).
* **Default agent.** `ensure_schema` seeds `id: agent-dsh` /
  `name: Agent DSH` (admin-owned) so a fresh deployment is usable immediately;
  a legacy `agent-demo` (or the older `playground-demo`) row converges onto
  that id together with its `runs` / `agent_sessions` / `session_turns` /
  `a2a_tasks` references, rows seeded as `Agent Demo` converge in place, and the
  A2A card's name and description follow the display name of the agent selected
  by `A2A_DEFAULT_AGENT`.

## 3. Agent SDKs
* **JS**: `sdk/js` → npm `@ariacompute/agent`. Mirrors `@openai/agents`:
  `Agent`, `run`, `runStreamed`, `tool`, `Session`, `result.finalOutput`,
  `result.history`.
* **Python**: `sdk/python` → pip `ariacompute-agent`. Mirrors `openai-agents`:
  `Agent`, `Runner.run`, `Runner.run_streamed`, `function_tool`, `Session`,
  `result.final_output`, `result.to_input_list()`.
* Both are thin clients over the beta Agents REST API (no duplicated agent loop);
  tool *schemas* are forwarded, tool *execution* stays in the cloud sandbox.
* **Memory backend switch**: every SDK accepts `cloud` / `local` / `both`
  (constructor config + per-call override); `local` is aria memo.

* **Rust / Swift / Kotlin (UniFFI)**: a **cloud API client**, same surface and
  vocabulary as JS/Python — `AriaAgent` (constructor + `name`/`model`/`id`,
  `createSession`, `session(id)`, `run`, `runStreamed`),
  `Session` (`id`, `memoryBackend`, `memorize`, `recall`, `itemsJson`,
  `turnsJson`, `titleJson`, `historyJson`), `AriaAgentConfig`, `ClientOptions`,
  `MemoryConfig`, `RunResult`, `TokenUsage`, `StreamEvent`, `StreamListener`,
  `AriaError`; compiled to `libaria-agent_ffi`. No runtime, sandbox or model key
  is embedded — requests go to `/v1/agents/...` exactly like the other SDKs.
  Regenerate bindings with `just ffi` (ADR-0002 / ADR-0008 / ADR-0020).

### 3.1 SDK 行为契约（js / python 对齐）

- **类型化错误**：传输失败归一为 `AriaError`，`kind ∈ {auth, network, api,
  config, unknown}`；401/403 → `auth`，其他非 2xx → `api`（带 HTTP `status`），
  连接失败 → `network`，本地误用（`maxTurns` 非正整数、缺 `fetch`）→ `config`。
- **`Session` 只读端点**：`getItems()` / `getTurns()` 走 GET `…/items`、
  `…/turns`（规则 8，不改动上下文）；`memorize`/`recall` 走 cloud/local/both。
- **`maxTurns`**：`run`/`runStreamed` 接受正整数上限；`runStreamed` 按
  `agent.turn.created` 计数，超过则早退并抛 `config` 型错误（云端控制多步执行，
  此仅作流防护）。
- **空流**：`runStreamed` 收到零个 `agent.*` 帧时抛 `unknown` 型错误，绝不返回
  空答案（js / python / Rust / Swift / Kotlin 一致）。
- **`Agent` 校验**：`name` 必填非空；`tools` 名称唯一（重复抛 `duplicate tool
  name`）；`toolSchemas()` 不透传 `execute`，默认 `parameters`。
- **记忆三态**：`cloud`（agent-cloud REST）/ `local`（aria memo；js 经
  `aria-memo` CLI、python 直连 SQLite `memories` 表）/ `both`（双侧写入、读取
  合并、cloud 优先、local 兜底，单侧失败可容忍）。三端 `local` 行统一为
  `key: value`（可被 `aria-memo list` 及任一 SDK 读出）；未知后端 → `config`
  型错误；缺失键返回 `None`，不回落到无关命中。
- **离线可测**：js 注入 `fetch`、python mock `transport._request`，零网络/零 LLM
  覆盖正常 + 异常路径；不改 `event_envelope.rs`（冻结 SSE 契约），不引入 memo
  记忆内部实现。

## 4. Pluggable Sandbox (docker / kata / cubesandbox / browser)
* `Sandbox` trait (`spawn` / `exec` / `destroy`) with `ExecSpec` / `ExecOutput`
  (argv-only commands, resource limits).
* Providers: `DockerSandbox` (default), `KataSandbox`, `CubeSandbox`;
  config-driven selection. An unknown provider is a hard configuration error
  (ADR-0018).
* **Browser sandbox** (`aria-agent-browser`): reuses the same Docker/Kata
  container path and `SandboxResourceLimits` via a `BrowserSandbox` that
  implements both `Sandbox` and `BrowserEngine`. A `BrowserCatalog` registers four
  browser images — `obscura`, `chromium`, `camoufox`, `lightpanda` — each a
  separate sandbox container image: all four are Playwright-driven, the
  Chromium / Camoufox / Lightpanda variants share a base image plus a per-engine
  runner (Chromium wires up `playwright-captcha`; Obscura is a Chromium stealth
  layer). Images are overridable by
  `ARIACOMPUTE_BROWSER_IMAGE_<KIND>`. The agent can **dynamically select /
  switch** the active browser image at runtime via `sandbox_provider = "browser"`
  (default kind `chromium`) and the `browser_use` tool (destroys the current
  container, re-pulls the chosen image, safe rollback on failure). Browser
  capabilities (navigate / extract / click / fill / screenshot / evaluate /
  solve_captcha) are exposed as a browser tool family routed through a
  `ToolHandler` before the shell fallback; an op the runner refuses maps to
  `BrowserError::Unsupported` (ADR-0012).   `browser_navigate` accepts **public
  `http(s)` targets only**, on both halves: the spelling gate
  (`agent_core::seams::is_public_url`) and a control-plane address lookup judged
  by `dns_guard::PublicResolver` both run in `BrowserSandbox::navigate` before
  the container is spawned, so a public-spelling name that resolves to a private
  address is refused (v10 F1). The runner re-checks the actual page URL after
  every browser op and reports it back for a second control-plane check, so an
  implicit navigation through `browser_evaluate` / `browser_click` /
  `browser_fill` cannot make `browser_extract` read an internal page (v10 F2).
  The runner protocol is **versioned**: `docker/runner.mjs` prints
  `"protocol": 1` on every answer, `BrowserSandbox` sends a `version` handshake
  before the first op and re-checks the field on every response, and a runner
  that cannot prove `>= RUNNER_PROTOCOL_MIN` — or a Playwright-backed result
  without `data.url` — is refused with its container destroyed, so an image
  built before the re-check existed cannot silently skip it (v11 F2). The
  address rule inside the container comes from one table,
  `docker/address-rules.json`, pinned against `is_public_ip` and the runner's
  matcher by `tests/runner_rules.rs` + `docker/runner.test.mjs` (v11 F3). The
  lexical guard in `browser_evaluate` is an early failure only, not a boundary
  (v11 F4, ADR-0012). A DNS rebind between the pre-spawn check and the
  container's own resolution
  is not eliminated; the governed sandbox network (ADR-0024 / ADR-0025) remains
  a third layer. The family is **not tied to the provider**: the browser container
  always comes from the Docker backend, while `sandbox_provider` only picks the
  backend for the agent's *shell* sandbox, so the handler is injected for every
  provider (docker / kata / cube / browser) and the table never advertises a
  `browser_*` name nothing can serve (ADR-0016 §4).

## 5. Context memory (shared contract)
* Contract in `aria-agent-core::context`: `ContextStore` (`memorize`, `recall`,
  `compact`, `get_by_key`), `ContextFragment`, `FragmentKind` (`Message` /
  `ToolResult` / `LongTerm` / `Note`), `RecallQuery`, `EMBED_DIM = 256`.
* Local hashing-trick `LocalEmbedder` (TF + L2 normalized, zero ML deps);
  ranking blends `0.7 * cosine + 0.3 * keyword`, exact key matches rank first.
* Cloud: `PgContextStore` (pgvector KNN + keyword candidates, tenant scoped).
  Local: `MemoContextStore` (aria memo / SQLite, offline-first). `both`:
  `CompositeContextStore` (double write + merged, deduped reads).
* Covered by unit tests for normal paths (roundtrip, kind/session filtering,
  embedding population, semantic ranking, tenant isolation) and abnormal paths
  (empty query, missing session → `NotFound`, empty embedding text).
* **Run-loop memo integration** (`aria-agent-core`): the agentic loop now goes
  beyond `recall`/`memorize`. Each turn (a) supplements vector recall with bounded
  graph `expand` from the recalled fragment seeds, (b) relates the turn's
  user↔assistant fragments with `RelationKind::Temporal` edges, and (c) auto-`compact`s
  the session once its fragment count exceeds `AgentConfig::memory_compact_threshold`.
  A long-term-memory tool family — `memo_store` / `memo_get` / `memo_search` /
  `memo_related` — is exposed via `MemoToolHandler` (a `ToolHandler` routed before
  the shell fallback), so the model can actively read/write its own memory. Both the
  graph and auto-compact are gated by `AgentConfig::memory_graph` (off by default in
  core for hermetic tests; the SDK enables it, `memory_graph = true`,
  `threshold = 32`). `aria-agent-core` keeps a hard dependency-inversion boundary: it
  depends only on the `ContextStore` trait, never on `aria-agent-memo`, so the local
  (aria memo / SQLite) and cloud (pgvector) backends stay interchangeable. See
  `docs/adr/0013-agent-memo-integration.md`.

## 6. Release & publishing
* On `release: created`, `.github/workflows/release.yml` builds/tests/packages
  the `aria-agent-cloud` binary and the `ariacompute-agent` FFI cdylib across
  linux-x86_64 / windows-x86_64 / linux-arm64 / macos and uploads them to the
  GitHub Release (`secrets.ARIACOMPUTE_TOKEN`).
* The same workflow publishes the four deployable service images for
  `linux/amd64` and `linux/arm64` on native runners (no QEMU) to DockerHub,
  Quay.io and GHCR, always under the `ariacompute/agent-` prefix (`agent-cloud`,
  `agent-dsh-sandbox`, `agent-dsh-sandbox-base`, `agent-egress-proxy`) as
  `<registry>/ariacompute/agent-<name>:<tag>` and `:latest`, plus the per-arch
  `:<tag>-amd64` / `:<tag>-arm64`; `images-merge` combines the two
  architectures into one manifest. The `images` job needs `build` and nothing is
  `continue-on-error`, so a failing test or a broken image fails the release
  instead of publishing silently. Secrets: `DOCKERHUB_USERNAME` /
  `DOCKERHUB_TOKEN`, `QUAY_USERNAME` / `QUAY_TOKEN`, and `ARIACOMPUTE_TOKEN`
  with `packages:write` for GHCR.
* **The cloud image carries every compile-time read.** Its builder stage copies
  `crates`, `tests` and `migrations`; `store/pg.rs` embeds the orchestration DDL
  with `include_str!`, which rustc resolves against the source file at compile
  time — a directory present in git but absent from the image fails only inside
  the container build. `tests/conventions.rs`
  (`the_cloud_image_copies_every_compile_time_file`) derives the list from every
  `include_str!` / `include_bytes!` under `crates/` and requires a matching
  `COPY <top> ./<top>` in `Dockerfile`.
* **The four browser images are published by the same workflow**, because
  `BrowserCatalog` names them as its defaults: `ariacompute/agent-browser-`
  `{chromium,camoufox,lightpanda,obscura}:latest`, built from
  `crates/aria-agent-browser/docker/` (the three Playwright variants share
  `Dockerfile.playwright` and differ only by `ENGINE=`), pushed to the same
  three registries and merged per architecture. They are moving `latest` tags —
  the catalog pulls exactly that — while their per-arch tags keep the release
  tag for traceability. `tests/conventions.rs`
  (`the_browser_images_are_published_agent_names`) ties the catalog defaults to
  the workflow's two matrices, and there is no other build of these images. The
  removed `servo` / `gosub` rows and Dockerfiles must stay absent (v14 F5): their
  images shipped the runner without the engine binary, so those engines could
  never navigate.
* `publish-cargo.yml` publishes to crates.io in topological order
  `aria-agent-sandbox` → `aria-agent-plugin` → `aria-agent-core` →
  `aria-agent-tools` → `aria-agent-memo` → `aria-agent-browser` →
  `ariacompute-agent` (`secrets.CARGO_REGISTRY_TOKEN`). The workspace-internal
  `aria-agent-orchestrator`, `aria-agent-cloud`, `aria-agent-ffigen`,
  `aria-agent-dsh`, `aria-agent-governance`, `aria-agent-egress-proxy`,
  `aria-agent-a2a` and `aria-agent-rsi` crates are **not** published: they depend
  on workspace-internal crates by path only (no version requirement), so `cargo
  package` refuses them. Each carries `publish = false` in its manifest so
  `cargo publish` skips it instead of failing the workspace release. **Adding a
  crate means adding it here or to the list above** — `tests/conventions.rs`
  derives both sides from the manifests and fails otherwise.
* At release time `publish-cargo.yml` bumps `workspace.package.version` and the
  `version` requirement of every **published** path workspace dep; a dep on an
  unpublished crate must stay path-only (`aria-agent-a2a = { path = ... }`). A
  stale `version = "0.1.0"` there resolves the bumped path crate (`1.14.0`)
  against `^0.1.0` and fails before `cargo check` starts. `tests/conventions.rs`
  keeps versioned path deps inside the published closure and the workflow's
  injection list equal to that closure.
* `publish-maven.yml` publishes the Kotlin/Android binding to Maven Central
  (`com.ariacompute:agent`) via vanniktech (`secrets.SONATYPE_*`,
  `secrets.GPG_*`). Uploading is **not** publishing: the Gradle plugin stages the
  artifacts locally, uploads the bundle with `publishingType=AUTOMATIC` from a
  build service when the build ends, and exits before validation finishes.
  The gate (`scripts/check_maven_central.py`) runs `POST /status` on the
  deployment it identified and prints the Portal's `errors` on `FAILED`; only
  after Portal reports `PUBLISHED` does it poll
  `repo1.maven.org/maven2/com/ariacompute/agent/<version>/` for pom/aar/sources/
  javadoc, for up to 30 minutes (CDN sync).
  Identifying the deployment has two paths, because a freshly uploaded
  deployment carries **no components** until validation has parsed the bundle
  while the deployment listing only exposes components: the component purl/path
  match (purls compared without qualifiers, paths without `./`) and, when that
  misses, `POST /status?id=` on the newest few deployments whose `purls` carry
  this version. A deployment the Portal marked `FAILED` is identified the same
  way even without purls: validation can reject the bundle before parsing it,
  so the newest deployment (one upload per job, listing sorted by
  createTimestamp) is taken as this job's upload and `wait_until_published`
  surfaces its validation errors immediately. An older rejection for another
  version is only quoted in the survey. `--deployment-id` pins a known
  deployment and skips discovery.
  A `FAILED` deployment is not always a validation rejection: Central Portal
  also blocks publishing when the organization has exhausted its monthly
  release count allowance, returned as a `common` error without a file path.
  The gate recognizes that wording and reports an account quota with the
  Portal's reset date and usage link instead of the "publish a new patch
  version" advice, which would only spend another release slot. Genuine
  per-file validation failures keep the existing reporting.
  The deployment listing (`GET /deployments`) is **not** in Sonatype's published
  Publisher API, so neither an unreadable listing nor a listing without this
  version's components is a failure: both print a bounded survey of what came
  back (`::warning::` with the purls, paths, newest deployment states and their
  validation errors) and the repo1 poll decides, since repo1 is what a consumer
  resolves. Reporting "no deployment for this version" from that listing was
  the v1.18.0 bug; discarding the errors of five `FAILED` deployments with
  `purls=<none>` and waiting 30 minutes for repo1 was the v1.19.0 bug.
  `publish-pypi.yml` asserts the same
  way (`pypi.org/pypi/ariacompute-agent/<version>/json` must list both a wheel
  and an sdist), and `publish-npm.yml` asserts the tarball contents before it
  publishes.
* `publish-npm.yml` publishes `@ariacompute/agent` via npm Trusted Publishing
  (OIDC; no repository secret); `publish-pypi.yml` publishes `ariacompute-agent`
  using `secrets.PYPI_TOKEN`.
* Swift is published via CocoaPods from `bindings/swift/AriaComputeAgent.podspec`
  (`secrets.COCOAPODS_TRUNK_TOKEN`).

## 7. Removed features
* **Reef self-improvement** (record → feedback → evolve → version → hot-serve)
  has been removed: the `aria-agent-reef` crate, `/reef/*` routes, the
  `x-reef-agent-record-id` header and the hot-swappable harness are gone.
  The system prompt is now static (agent name + optional `instructions`).
* The old `/v1/sessions/:id/runs[/stream]` routes and the `response.*` envelope
  are removed (strict switch to the beta Agents API, ADR-0009).

## 9. Testing & coverage requirements

### 9.1 Gate
* `cargo test --workspace` must be green; new behaviour needs a normal-path and an
  abnormal-path test.
* `just cov-check` (`scripts/coverage.sh`) must report **100% coverage of the
  included lines** for every file that is not on the exclusion list in
  `docs/coverage.md`: every measured source line is either executed, or it is a
  closing-delimiter artifact / an explicit `// LCOV_EXCL_LINE` opt-out, both of
  which are printed separately. CI runs it as a required job
  (`.github/workflows/ci.yml`, `coverage gate (no uncovered lines)`).
* The gate runs **two passes**: the workspace under its default features, then
  the workspace again with `aria-agent-tools/web` enabled
  (`cargo llvm-cov --workspace --features aria-agent-tools/web`). The second pass
  exists because feature-gated code is not compiled by the default set — "not
  measured" must never look like "fully covered". It selects the **workspace**,
  not a single package: enabling `tools/web` also enables
  `aria-agent-core/dns-guard`, and a `-p` selection compiles that module without
  reporting it (v9 F3, v11 F5).
* The toolchain is pinned by `rust-toolchain.toml` (`channel = "stable"`), and
  `scripts/coverage.sh` refuses to run with `cargo-llvm-cov < 0.9.0` (Rust 1.100
  moved build artifacts out of `target/debug/deps`; older releases fail at report
  time with "No filenames specified!" after the tests already ran).
* Coverage is measured on lcov `DA:` records (one per source line), not on
  `llvm-cov --fail-under-lines`, which also counts duplicate records emitted for
  macro/generic instantiations.
* Closing-delimiter artifacts are printed as a **per-run observation** with a
  per-file breakdown, never as a fixed property of the tree: branch hits and the
  llvm-cov version change the count. `docs/coverage.md` quotes an example run and
  says explicitly that the local output is authoritative (v20 N3/N4, v21 N21-5).
* `cargo fmt --all -- --check` and
  `cargo clippy --workspace --all-targets -- -D warnings` must pass.

### 9.2 No live dependencies in tests
* No test may reach the public internet, a real Postgres/pgvector instance, or a
  real Docker daemon: HTTP goes to `wiremock`/loopback stubs, the Docker Engine API
  to the in-crate TCP stub, and the metadata store to `store/memory.rs`.
* The A2A push scenario is the one place a real notifier posts over TCP: it binds
  a loopback receiver, allow-lists exactly that `host:port` in `PushTargets`, and
  asserts both the delivered body and the single retry after a `503`. The default
  policy still refuses every other internal target, and the failure never rolls
  back the task state.
* Tests that genuinely need an external system (the `DATABASE_URL`-gated Postgres
  tests, the `cli-interop` memo tests) stay behind an explicit gate and are
  excluded from the gate above. They must never report a fabricated pass.

### 9.3 Refactor rules that keep the gate honest
* Format error messages in **shared** helpers (`db_err`, `model_err`,
  `prefixed`) instead of one `map_err(|e| ...)` closure per call site; per-site
  closures are unreachable in practice and turn into permanent coverage debt.
* Do not add `assert!(true)`, call-only-for-execution statements, or `#[ignore]`
  to reach the target. An unreachable branch must be removed or listed in
  `docs/coverage.md` with a reason.
* Data access goes through the `AgentStore`/`SessionStore`/`ApiKeyStore` traits so
  handlers stay testable without a database; production SQL stays in
  `store/pg.rs`.

## 8. Downstream follow-ups (out of scope for this repo)
Tracked in `docs/followups/`:
* `playground-migration.md` — proxy routes + SSE parsing + sandbox env.
* `serve-copy-migration.md` — marketing copy / endpoint examples / SEO build.
* `cockpit-client-migration.md` — `CloudClient.kt` endpoint + frame parsing,
  native memo signature re-verification.
## 10. Turn runtime (DeepSeek Harness)
* The turn loop is the `agent_loop` seam: `AgentLoop::run` streams `AgentEvent`s and
  `run_once` folds them; `LoopContext` is a resolved-once snapshot of every
  dependency a turn may touch.
* `AgentConfig::harness` selects `native` or `dsh`. The library default is
  `native`; the cloud binary defaults to `dsh`; an unknown value, or `dsh` without
  an injected loop, is a hard error (never a silent fallback).
* `harness = "dsh"` runs `dsh --profile sdk` as a child process — inside the
  session container by default, see below — and speaks
  newline-delimited JSON-RPC on stdio (no third-party gateway plugin). Frames are
  capped, stderr is drained, requests time out, and a runtime that dies fails the
  turn instead of yielding an empty answer.
* Under `dsh`, tools execute in dsh's sandbox: the aria `Sandbox`,
  `ToolExecutionPipeline` and registered handlers do not run for that session.
  aria still owns recall, memory writes, compaction, session events/titles,
  approval/question bridging and the frozen wire envelope.
* **The dsh session is containerised by default** (ADR-0027). `spawn` owns a
  keep-alive container, the harness runs inside it as an attached `exec`
  (`exec_attached`: stdin + incremental stdout/stderr), and the session's
  workspace, `DSH_HOME` and `.aria/skills` live on a per-session **named volume**
  (`aria-dsh-<tenant>-<session>` → `DSH_SANDBOX_ROOT`, default `/aria/session`).
  A named volume, not a bind: the cloud is Docker-out-of-Docker, so a bind source
  resolves on the daemon's host. The volume is reused across container eviction
  so the next prompt resumes its session; it is labelled and eventually removed
  by the reclaim pass (idle sessions, dead-owner/orphan containers and their
  volumes, after a creation grace window under a shared Postgres heartbeat and
  advisory lock). The cloud process runs a built-in low-frequency scan
  (`DSH_RECLAIM_INTERVAL_SEC`, default 300s) so a compose-only deployment
  reclaims without agenthub; the admin route remains an early-trigger path.
  A remote owner's resources must also outlive `DSH_RECLAIM_STALE_SEC ×
  DSH_RECLAIM_ORPHAN_AGE_FACTOR` (default 3) before another instance deletes
  them, so a heartbeat blip cannot evict a live session. Unlabelled legacy
  resources are untouched, and bind-mode host directories are never deleted.
  `DSH_SANDBOX_MOUNT=bind` is available when the
  two share a filesystem, and then the directory must be writable by
  `DSH_SANDBOX_USER` (Docker populates a volume from the image; it does not
  populate a bind source).
* The skill catalog is **uploaded** as a tar into `<cwd>/.aria` at spawn (a
  container cannot see the control-plane directory); an empty catalog uploads
  nothing.
* Fail-closed: a missing image, an unprepared workspace, a refused upload, an
  unattachable harness or a failed handshake fails the turn and destroys the
  container. There is no fallback to a host process. `DSH_SANDBOX=0` is the
  explicit, logged escape hatch. Boot preflight requires the image to be present
  locally (this repository never pulls).
* The harness container is hardened (`cap_drop=ALL`, `no-new-privileges`, the
  image's non-root uid; `read_only_rootfs` stays off because dsh needs `/tmp` and
  its volume), joins the governed egress network with the tenant/session labels,
  and gets its own budget (`DSH_SANDBOX_CPUS/MEMORY/PIDS`, default 1 CPU / 1 GiB /
  512 pids).
* **The tool-permission preset is deployment policy**: `AGENT_PERMISSION_PRESET`
  (`read_only` | `workspace_write` | `danger_full_access`, default
  `workspace_write`) is read at the single construction point for cloud runs and
  validated at boot, so an unknown spelling fails startup instead of silently
  narrowing every turn; `DSH_PERMISSION_MODE` is the dsh-scoped alias. dsh
  composes its own session mode and asks the host before escalating a mutating
  call to `danger-full-access`; the pool answers `allowed-once` only for
  `danger_full_access` and `rejected` otherwise, so the preset — not a client
  field — is what decides. Inside the shipped sandbox image that escalation is
  the only way shell tools run at all: dsh's `workspace-write` backend needs
  `bwrap`, which the image does not ship, and Docker's default seccomp forbids
  the user namespace it requires (ADR-0029). Widening the preset never widens the
  container: `cap_drop=ALL`, `no-new-privileges`, the default seccomp profile,
  the non-root uid and the per-session volume all stay.
* The thinking filter is bound and advertised separately: `DSH_THINKING_FILTER_BIND`
  (default `127.0.0.1:0`) is the listener, `DSH_THINKING_FILTER_URL` is what the
  harness is told to use. With a sandboxed harness, `enable` plus a missing or
  loopback URL fails boot, and the advertised host is appended to `NO_PROXY`.
* `ExecSpec::timeout_ms` is enforced by the shell seam (and the container is
  destroyed on timeout); the sandboxed transport also bounds idle reads.
* Approvals and user questions are answered from the installed seams and fail
  closed when absent. The handshake advertises both answerers
  (`approvalRequests: true`, `capabilities: {"userQuestions": true}`) because the
  runtime silently keeps its own when they are missing. dsh then asks with
  `approval/request` (`{sessionId, toolName, callId, reason}` →
  `{"outcome": "allowed-once"}`) and `user-question/ask` (a `questions` batch →
  `{"answers": [{id, selected, custom?}]}`, one entry per original id); a
  question with no provider is a JSON-RPC error, never an empty answer.
* Each session gets its own `DSH_HOME` and workspace; the child environment is an
  allow-list; `~/.dsh` is never discovered. Runtimes are pooled per session with a
  hard capacity and an idle TTL. When `DSH_POOL_MAX` is unset the ceiling is
  derived from host CPUs and a per-runtime memory budget; that budget defaults
  to `DSH_SANDBOX_MEMORY` (1 GiB), so the derived ceiling cannot promise more
  memory than the sandbox containers actually consume. Under the ceiling a
  dynamic sampler adjusts the live limit without interrupting leased turns.
* Egress enforcement fails closed at boot. `network` (the compose-template
  default) creates the internal network and sidecar. `proxy` requires an
  operator-supplied `AGENT_EGRESS_PROXY_URL`, probes it for reachability and
  injects it into sandboxes — a missing or dead proxy is a boot error, never a
  silent direct route.
* Seam contract matches dsh: roles `core`/`seam`/`bundle`/`service`, dsh spellings
  accepted as aliases, registration order = precedence, `dispose` releases in
  reverse assembly order, `service` keys reject providers.
* Verification: offline fake-transport/scripted-runtime tests, a scripted real
  child process (`just dsh-smoke`), one env-gated live turn (`just dsh-e2e`), and a
  containerised handshake against the real image (`just dsh-sandbox-e2e`) — all of
  which skip loudly instead of fabricating a result.

## 11. Recursive self-improvement (RSI)
* RSI closes the loop *execution ledger → diagnosis → proposal → validation →
  versioned asset → reuse*. The ledger and diagnosis are **on by default**; the
  only paid step (the real re-run) is off. `AGENT_RSI_ENABLED=false` restores the
  pre-RSI cost profile exactly: no record is buffered, no sweep exists and the
  session-log chain keeps its single sink.
* The ledger is the existing `SessionEvent` stream, not a second one. `ItemDone`
  gains an optional `latency_ms` (serde default) for tool timing; **no event
  variant is added**, so JSONL written before this feature still parses and the
  frozen SSE envelope is untouched.
* Accounting runs on `SessionPersistence`: `ChainPersistence` fans one record out
  to the authoritative audit sink and then to the RSI ledger, in order. The first
  sink stays authoritative (its failure fails the append so `SessionRecorder`
  retries); later sinks are best effort, so a ledger problem is logged and never
  turns a completed turn into a failed one.
* Diagnosis is a pure fold in `aria-agent-core::session::insight`
  (`EfficiencyReport` / `TurnInsight` / `Pathology`). It is deterministic, makes
  no model call, keeps per-finding evidence (`seq`, tool, turn) and truncates at
  `max_records` / `max_turns` with an explicit `truncated` flag instead of
  failing on long histories.
* Proposals come from the `ReflectionEngine` seam; the default provider is a
  deterministic rule table (pathology → playbook/skill candidate with scope and
  a parameter list), never a model call. Each candidate states the `RsiScope`
  (principal + domain + params) it was learned in.
* Two validation tiers. (1) Offline replay scores the candidate against the same
  ledger with zero model calls and zero sandbox; a gain below `min_score_gain`
  discards it. (2) The real re-run (`AGENT_RSI_REAL_RERUN`, off by default) replays
  one recorded task through a real model call under the candidate playbook. The
  probe is tool-free, so it cannot turn validation into a second incident, and it
  cannot invent a gain: a pass keeps the replay score. An empty answer, model
  error, timeout (`AGENT_RSI_RERUN_TIMEOUT_MS`) or unwritable receipt is never a
  pass. Every attempt writes an insert-only `rsi_reruns` receipt (tokens, steps,
  tool calls, duration, verdict).
* The gate is human by default. A validated proposal is stored as *pending* and
  published only by `POST /v1/rsi/proposals/{id}/promote`, which carries the
  revision the approver believes is current. A mismatch is `409`, never
  last-writer-wins. An unanswered gate is a refusal; `AGENT_RSI_AUTO_PROMOTE`
  exists for trusted deployments only.
* Cross-tenant reuse requires an `Adaptation` record (source, target, rewritten
  parameters, rationale). `POST /v1/rsi/playbooks/{key}/adapt` without one
  answers `422` and creates nothing.
* Playbooks are versioned linearly (`current` / `propose` / `promote` /
  `list_versions`); bodies and metadata are stored separately and a unique
  `(principal_id, domain, key, revision)` index backs the guard.
* Reuse is explicit asset injection, not a hot swap: published skills land in the
  one shared catalog (`AGENT_RSI_SKILLS_DIR` → `$ARIA_COMPUTE_HOME/skills` →
  `$HOME/.ariacompute/skills`) that `FilesystemSkills` scans and dsh links, and are
  offered to the next turn's assembly; playbooks are read per domain. A running
  session's system prompt is never rewritten (the removed Reef design, §7).
* The catalog's four operational skills are installed and updated by the
  `agentskill` repository (`scripts/agenthub-skill-source.sh pull --apply`), which
  writes the container path `/app/.aria/skills` that §14 mounts from
  `~/.ariacompute/skills`. A pulled skill directory is read-only and owned by that
  script (its manifest tracks `resource_id` + `sha256`): agent code and RSI
  promotions add sibling skills and must not edit a pulled directory.
* Under `harness = "dsh"` the same catalog is mounted into each session workspace,
  because dsh runs its own tools and does not consult aria's skills tool.
* Endpoints: `GET /v1/rsi/status`, `POST /v1/rsi/sweep`, `GET /v1/rsi/reports[/{id}]`,
  `GET /v1/rsi/proposals`, `POST /v1/rsi/proposals/{id}/promote|discard`,
  `GET /v1/rsi/playbooks/{key}[/versions]`, `POST /v1/rsi/playbooks/{key}/adapt`.
  Sweeps are driven externally (cron) or by the optional in-process timer
  (`AGENT_RSI_SWEEP_SECS`, default `0` = off).
* Storage is `principal_id`-scoped: `rsi_reports` / `rsi_proposals` /
  `rsi_playbooks` (migration `0009_rsi.sql`, idempotent). Batch writes use one
  transaction; no per-row round trips.
* Logs carry counts and identifiers only (reports, proposals, revision, conflict
  code) — never a playbook body, tool arguments or user input.
* Verification: inline unit tests per new file (normal + failure path), memory
  provider tests for the store ports, and router-driven scenarios for
  `503` when disabled, stale-revision `409`, unadapted `422`, admin-only
  adaptation `403` and the auto-gate happy path. ADR:
  `docs/adr/0026-recursive-self-improvement.md`.

## 12. A2A server surface

* The cloud is discoverable and callable as a standard A2A remote agent. The
  surface is an **additional projection**: the OpenAI beta Agents routes
  (`/v1/agents/**`), the SSE envelope (`event_envelope.rs`) and the SDKs are
  unchanged, and A2A adds **no permission code** (`write` for `message/*`,
  `cancel`, `resume`, push `set`; `read` for `get`, push `get`, the replay
  stream).
* Discovery: `GET /.well-known/agent-card.json` (plus `/.well-known/agent.json`
  and `/a2a/agent-card`), `GET /v1/agents/{id}/.well-known/agent-card.json`
  (plus `.../agent-card.json`). Cards are **public** and merged after the auth
  layer, so a caller can discover an agent before it has a key.
* Calling: `POST /a2a` (default agent) and `POST /v1/agents/{id}/a2a`, JSON-RPC
  2.0 with Bearer auth. Methods `message/send`, `message/stream`, `tasks/get`,
  `tasks/cancel`, `tasks/resume`, `tasks/pushNotification/set|get`, plus the v0.1
  aliases `tasks/send` and `tasks/sendSubscribe`.
* Replay: `GET /a2a/stream?task=&since=` (Bearer, `read`) replays the persisted
  coarse log and then follows the live task; its frames carry **no JSON-RPC
  envelope** (`event:` + the bare frame), matching agenthub's reader.
* Error shape: a malformed envelope is `400`; a method-level failure is
  **HTTP 200** with a JSON-RPC `error` object (agenthub treats non-2xx as
  `resource_unreachable`); missing auth `401`; missing scope `403`
  `insufficient_scope`; unknown card `404`
  `{"error":{"code":"agent_not_found",…}}`. Business failure is a normal result
  whose `status.state` is `failed`.
* Codes: `-32700`, `-32600`, `-32601`, `-32602`, `-32603`, `-32001
  task_not_found`, `-32002 task_not_cancelable`, `-32004 agent_not_found`,
  `-32005 invalid_state_transition`, `-32006 resource_not_found`, `-32008
  task_not_resumable`.
* Task lifecycle: `submitted → working → input-required → working → completed |
  failed | canceled`, and `working → completed | failed | canceled`. One live
  task per context; a second one is `-32005`. `contextId` is
  `agent_sessions.id`, so a context reuses its dsh session volume, and the
  conversation is mirrored into `session_turns` / `session_items` so the existing
  console shows it.
* File attachments: `message/send` and `message/stream` accept A2A `file` parts
  with inline base64 `bytes` (agenthub's attachment format). Each part is
  decoded, reduced to one safe workspace path segment, de-duplicated, and staged
  into the turn's workspace **before** the prompt — `/aria/session/cwd` inside
  the dsh sandbox volume (uploaded as an ownership-rewritten tar), the session
  workspace directory in host mode, and a per-session subdirectory of the policy
  workspace root in the native loop (so separate native sessions cannot overwrite
  each other's same-named files) — with an `[Attached files saved in the
  workspace: …]` note plus a native `[Attachment directory: …]` hint appended to
  the prompt. A file-only message is accepted. URI-only parts are never fetched;
  a missing/invalid base64 payload or a decoded file over 1 MiB is `-32602`.
  Cards advertise `defaultInputModes: ["text", "file"]`.
* Frames write both the canonical `kind` (`task|status-update|artifact-update|
  message`) and agenthub's legacy `event`
  (`task_status_update|task_artifact_update|message`), and `parts` carry both
  `kind` and `type`. There is no sentinel: the `final: true` frame ends the
  stream. Token deltas are broadcast-only; the log keeps the initial task, status
  transitions, tool spans and the final artifact.
* HITL: an agent approval/question parks the task in `input-required` and
  publishes a final status frame; `tasks/resume` answers it (`metadata.decision`,
  then `metadata.answer`, then message text) and returns the `working` task. An
  answer that does not fit the pending request is `-32602` and the task **stays**
  `input-required`; `-32008` means nothing was parked. Both harness paths are
  covered: native injects the same object as `ApprovalBroker` + `UserQuestions`;
  dsh reaches it through the per-session `sessionId` that `SessionTag` injects
  and the `RoutingBridge` that looks the parked task up, with the deployment's
  own handler as the fail-closed fallback.
* `tasks/cancel` CASes `canceled` first, releases a parked decision, aborts the
  run, and **evicts the session's harness runtime** — for dsh that destroys the
  container, so tools stop instead of running on. The volume survives. Cancelling
  one task never touches another session.
* Cards carry only public data: name, `A2A_CARDS_FILE` description and skills (or
  the neutral `"{name} (A2A agent)"` + one `chat` skill), `protocolVersion =
  1.0.0`. They never include `instructions`, principals, credentials, tool
  parameters or sandbox volume/container names, and they do **not** advertise the
  native tool families — the default dsh harness runs its own tools in the
  container.
* Push: `http(s)` only, no userinfo in the authority, **public targets only** —
  loopback, private, link-local and cloud-metadata hosts are refused, because the
  cloud process posts from its own network namespace and a caller-chosen URL
  would otherwise be a blind SSRF probe (the container egress policy of ADR-0024
  does not cover it). The decision is made on what the host *denotes*, not on how
  it is spelled: IPv4-mapped / IPv4-compatible IPv6 (`::ffff:127.0.0.1`,
  `::127.0.0.1`), the one-to-four part `inet_aton` forms (`127.1`, `0x7f.1`,
  `0177.0.0.1`, `2130706433`) and a trailing dot are normalised before the
  address rules run. A **name that resolves** to one of those addresses is
  refused at resolution time: the client's `dns_resolver` replaces the system
  lookup, and because the resolver's answer is the address hyper dials, there is
  no second lookup to rebind. `A2A_PUSH_ALLOW_HOSTS` names still resolve to their
  internal addresses (the predicate sees the host; the port stays `validate`'s
  business), and the client ignores `HTTP(S)_PROXY`, which would otherwise
  resolve the name itself and put the target past the check. Redirects are not
  followed, budget is 5 s with one retry, `token` as `Authorization: Bearer`,
  delivery recorded in `push_last`, failure logged and never rolled back into the
  task. A failure's recorded reason walks the error's `source()` chain, so the
  gate's own message survives (`Display` alone stops at "error sending request
  for url (…)").
* Covered terrain: the gate refuses a target when either its spelling or its
  resolved address is loopback, private, link-local, CGNAT, documentation,
  broadcast or unspecified. **Outside** the gate by design: literal NAT64
  (`64:ff9b::/96`), 6to4 (`2002::/16`), IPv4-translated (`::ffff:0:0/96`),
  multicast (`ff00::/8`, `224/4`), reserved `240/4`, `192.0.0.8` and the
  benchmark range `198.18.0.0/15`.
  `documented_boundary_terrain_is_allowed` in
  `crates/aria-agent-core/src/seams/web.rs` pins that list, so "what the gate
  covers" is a contract rather than prose.
* The `web` tool family **ships with the cloud binary**: `aria-agent-cloud`'s
  `web` feature is on by default, and the Docker image and the release build pass
  `--features web` explicitly (a default alone is too easy to flip for something
  a document promises). `aria-agent-tools`' own default build stays network-free,
  so the native SDK carriers are unaffected. It is **offered only when the
  tenant egress policy can serve a fetch** — an `allowlist` with at least one
  *publicly spelt* host (not just any entry), or a `denylist` — so the default
  `deny_all` deployment never gets two tools whose every call would be refused
  (`app.rs::web_family_is_servable`, ADR-0016; v10 F3). `build_agent` seeds that
  policy from the tenant governance store used by `/v1/governance/egress-policy`, so a
  runtime tightening also removes the family from the next agent (v10 F5).
  `web_fetch` / `web_search` refuse a non-public target before any
  request — spelling *and* resolution, as above — follow at most 5 redirects and
  **re-check every hop**, and a refused hop hands the model both the reason and
  the refused URL. Registering the family does **not** open egress: every fetch
  also passes the governed egress policy (ADR-0025), and `web_search` stays
  `Unavailable` only when `ARIA_WEB_SEARCH_URL` is empty; the shipped `.env`
  sets it to the public keyless Scaff Search endpoint. The provider accepts
  either a top-level `{title,url,snippet}` array or the same array under
  `results`. That endpoint must itself be **publicly reachable**: `web_search`
  applies the same public-target gate to it, and it does not bypass the egress
  allowlist.
* **Operators: the outbound gate ignores `HTTP(S)_PROXY`.** Both the `web`
  provider and A2A push call `no_proxy()`, because a proxy would resolve the
  target name itself and move it past the gate. A deployment behind an egress
  proxy must allow those two direct outbound connections; otherwise `web_fetch`
  and push fail to connect while everything else keeps working. This is stated in
  `.env.example` and both README environment sections, not only in the ADRs.
  The three egress knobs (`AGENT_EGRESS_MODE` / `_ALLOW` / `_DENY`) are the only
  way to make the family servable and are part of the shipped template
  (`tests/conventions.rs::every_deployment_env_var_is_documented`).
* A restart fails every non-terminal task (`fail_orphans`, message "process
  restarted; task cannot continue"); it never looks alive.
* Storage: `migrations/0010_a2a_tasks.sql` (`a2a_tasks` + `a2a_task_events`,
  idempotent), replayed through `store/pg.rs::ensure_schema`. Every query is
  `principal_id`-scoped.
* Configuration: `A2A_DEFAULT_AGENT` (agent behind `/a2a`; missing ⇒ card 404 and
  `-32004`), `A2A_PUBLIC_URL` (origin the card advertises; missing ⇒ loopback +
  warning), `A2A_CARDS_FILE` (card overrides; malformed ⇒ boot failure),
  `A2A_PUSH_ALLOW_HOSTS` (comma-separated `host` / `host:port` push targets that
  are not public; empty ⇒ public only, and a non-empty list is logged at boot).
* Verification: the pure protocol crate has its own serde/alias/transition/SSE
  tests; `a2a_tests.rs` drives the real router for every method's normal and
  failure path (public card without Bearer, `403` scope, tenant isolation, push
  callback against a stub server, replay, cancel invoking the eviction hook);
  `MemoryA2aTasks` pins the store lifecycle while `a2a/pg.rs` runs under
  `DATABASE_URL`. ADR: `docs/adr/0028-a2a-server.md`; orchestrator notes:
  `docs/followups/agenthub-a2a.md`.

## 13. Intranet / air-gapped deployment

dsh must run where the host cannot reach the public internet, in **both** runtime
modes (`DSH_SANDBOX=1` container, `DSH_SANDBOX=0` host process), without changing
any public-deployment default. Three defaults assume egress: the sandbox image is
built from apt + PyPI, the thinking filter trusts only the compiled-in
`webpki-roots`, and governed egress starts at `deny_all`.

* **One CA input.** `DSH_CA_CERT` is the only trust knob and takes a PEM
  **bundle**. It is added to the thinking filter's `reqwest` client on top of
  `webpki-roots` (never replacing them) and reaches `dsh` as
  `NODE_EXTRA_CA_CERTS`: the host path when `DSH_SANDBOX=0`, and
  `<DSH_SANDBOX_ROOT>/ca.pem` when sandboxed, uploaded once per session through
  the existing `copy_in` call. A missing file, an empty file and a file with no
  PEM blocks are boot errors whose message names `DSH_CA_CERT`. DER input is
  refused. There is no `NODE_TLS_REJECT_UNAUTHORIZED=0` path, and an unknown
  gateway certificate is never downgraded to a warning.
* **Offline sandbox image.** `Dockerfile`'s `sandbox` stage accepts
  `DSH_BASE_IMAGE`, `DSH_OFFLINE`, `NODE_VERSION`, `NODE_MIRROR`, `TARGETARCH`
  and `DSH_NPM_SPEC`; `DSH_OFFLINE=1` skips apt and the Node download, and
  installs with `npm install --offline --cache /opt/npm-cache`. `COPY
  vendor/dsh-npm-cache /opt/npm-cache` runs in every build (the directory is
  committed with a `.gitkeep`; `_cacache` is ignored). `Dockerfile.sandbox-base`
  produces the pre-built base for a site with no apt source, baking Node into
  `/opt/dsh/bin`, and the cloud runtime stage accepts the same `DSH_BASE_IMAGE`
  and `DSH_OFFLINE` arguments (its `DSH_OFFLINE=1` skips the Node download and
  the npm registry with Node baked into `DSH_BASE_IMAGE`, while apt still needs
  a Debian mirror). A sandbox build with `--network=none` must succeed when
  `DSH_BASE_IMAGE` provides Node (as `Dockerfile.sandbox-base` does).
* **One bundle.** `scripts/offline_bundle.py` (stdlib, injected command runner)
  provides `wheels`, `install-dsh`, `extract-runtime`, `collect`, `verify` and
  `load`. `collect` refuses a missing image rather than pulling it, saves the
  default set (`ariacompute/agent-cloud`, `ariacompute/agent-dsh-sandbox`,
  `ariacompute/agent-dsh-sandbox-base`, `ariacompute/agent-egress-proxy`,
  `pgvector/pgvector:pg16`, `nginx:stable-alpine`,
  `alpine:latest`) into one `images.tar`, populates the `@deepseek-ai/dsh` npm
  cache closure and archives it as `npm-cache.tar`, and writes a `manifest.json`
  with image IDs and SHA-256 hashes. `verify` needs no Docker or network and
  rejects a missing or altered file; `load` verifies, `docker load`s, then
  re-inspects every image. `install-dsh` and `extract-runtime` install strictly
  from the npm cache into an install prefix.
* **Platform fidelity.** `@deepseek-ai/dsh` requires Node >= 24.22.3; the
  `Dockerfile` selects the Node tarball from `TARGETARCH` (`amd64` / `arm64`),
  and `wheels` / `collect` fail loudly when npm did not create `_cacache`. The
  host-mode closure is downloaded separately (`dist/dsh-npm-cache-host`), never
  borrowed from the image closure.
* **Egress guidance.** `gateway_egress_warning` (pure function) returns an
  actionable message only when the session is sandboxed, the filter is disabled,
  enforcement is `network`, and the gateway host is not covered by the policy;
  boot logs it with `tracing::warn!` and does not fail — a tenant row may allow
  the host. With the filter enabled the model call leaves from the control
  plane, so no sandbox allowlist is needed for it.
* **Documentation.** `docs/intranet-deployment.md` is canonical: delivery paths
  (intranet mirrors / pre-built bundle / pure air gap), both runtime modes, the
  CA mount, egress, a verification checklist and troubleshooting. Both READMEs
  carry the `DSH_CA_CERT` row and a deployment subsection pointing at it;
  `.env.example` and `docker-compose.yml` explain the mount.
* **Out of scope, stated in the doc.** The `native` harness keeps validating
  against `webpki-roots`; `aria-agent-cloud` is shipped pre-built (no cargo
  vendoring); the four browser images are opt-in in the bundle (`--image`) even
  though every release publishes them as `ariacompute/agent-browser-<kind>:latest`.
* **Verification.** dsh unit tests cover host/sandbox CA env, the uploaded tar,
  missing/empty/malformed bundles and a bad bundle failing before bind; cloud
  tests cover the warning's branches; `tests/test_offline_bundle.py` covers
  missing images, `docker save` arguments, checksum rejection, `--no-index`,
  venv install, ELF extraction, CLI parsing and the Dockerfile offline guards.
  CI runs it in the `sdk` job.

## 14. Local production deployment (compose)

The committed compose file is the production example, not just a dev scaffold:

* The thinking filter binds `0.0.0.0:8787` inside the cloud container and is
  published as `8787:8787`; a sandboxed harness on the default bridge dials
  `http://172.17.0.1:8787`. `DSH_THINKING_FILTER_URL` must be explicit and not
  loopback when `DSH_SANDBOX=1` + `DSH_THINKING_FILTER=enable` — boot fails
  otherwise (`thinking_filter_base`).
* The RSI skill catalog is the host directory `~/.ariacompute/skills`, bind
  mounted at `/app/.aria/skills` and pinned by `AGENT_RSI_SKILLS_DIR`. The host
  directory must be owned by uid 10001 (the container's `aria` user), so skills
  survive container and image rebuilds. The four skill directories inside it are
  written by the `agentskill` pull (§11) and are read-only for the agent; a
  promoted skill is a new sibling directory. The encrypted credential store uses
  the `credentials` named volume at `/app/.aria/credentials` and needs a real
  `AGENT_CREDENTIAL_MASTER_KEY` (no plaintext fallback).
* The deployment `.env` uses `AGENT_EGRESS_MODE=denylist` (web tools registered),
  `A2A_DEFAULT_AGENT=agent-dsh`, `A2A_PUBLIC_URL=http://localhost:3000`, and a
  `DOCKER_GID` matching `stat -c '%g' /var/run/docker.sock`. This matches the
  seeded agent id, so bare `/a2a` and the well-known card resolve on a fresh
  deployment; pointing the env at an unknown id would still answer
  `agent_not_found`. The shipped `.env` template points `ARIA_WEB_SEARCH_URL` at
  the public keyless Scaff Search endpoint, so `web_search` and `web_fetch` both
  work there; in code the variable has no default, so an unset (or empty) value
  disables search. Template `AGENT_CLOUD_API_KEY` / `POSTGRES_PASSWORD` are
  still placeholders and must be replaced before the service is exposed.
* With no `egress_policies` row, `GET /v1/governance/egress-policy` reports the
  virtual revision-1 `deny_all`; agent assembly still uses the env-derived
  policy. Both READMEs document the host-directory, build and verification
  steps, and `.env.example` mirrors the non-secret values.
