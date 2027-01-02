# Tasks & milestones

## Milestone 1 — scaffold
- [x] Root `Cargo.toml` workspace (`crates/*`), `justfile`, `rust-toolchain`.

## Milestone 2 — cross-cutting capabilities
- [x] `aria-agent-memo`: `MemoStore` (sled) — `memorize`/`recall`/`compact`/`get_by_key`;
      `ContextFragment` with `key` (keyed long-term memory) + `FragmentKind`
      (`Message`/`ToolResult`/`LongTerm`/`Note`); `RecallQuery` (`session`/`text`/
      `top_k`/`kind`); local hashing-trick `LocalEmbedder` + `cosine` for semantic
      (vector) recall (auto-populated `embedding`, key match ranks first). Unit
      tests cover normal + abnormal paths (empty query, `compact` on missing
      session → `NotFound`, embedder on empty text).
- [x] `aria-agent-sandbox`: `Sandbox` trait + Docker (default) / Kata / Cube providers.
- [x] `aria-agent-core`: `Agent` run loop (`recall → model → memorize`), `ModelClient`
      (`StubModel` + `OpenAiModel` behind `openai`), `exec_tool` via sandbox.

## Milestone 3 — SDK (FFI)
- [x] `ariacompute-agent`: UniFFI 0.28.3 `cdylib`, exported `SdkAgent` / `SdkSession` / `create_agent`.
- [x] `aria-agent-ffigen`: regenerates Swift/Kotlin bindings (pinned to 0.28.3).

## Milestone 4 — cloud
- [x] `aria-agent-cloud`: axum + Postgres (metadata) + OpenAI; `/v1/agents`,
      `/v1/sessions/:id/runs` (JSON), `/v1/sessions/:id/runs/stream` (SSE). `migrations/0001_init.sql`.

## Milestone 5 — mobile bindings
- [x] `bindings/swift` (SwiftPM `Package.swift` + FFI modulemap).
- [x] `bindings/kotlin` (Android `build.gradle.kts` + jniLibs wiring).

## Milestone 6 — docs, tests, CI
- [x] `docs/architecture.md` + `docs/adr/*` (submodule, FFI, sandbox, memo).
- [x] Cross-crate integration tests in `tests/`.
- [x] CI workflow (build / test / fmt / clippy / ffi drift check).
- [x] Fill `README.md`, `README_cn.md`, `AGENTS.md`, `requirements.md`, `task.md`.

## Milestone 7 — Reef self-improvement  **(REMOVED)**
The whole feature was removed (crate, routes, receipt header, hot-swappable
harness). The system prompt is now static (agent name + optional `instructions`);
see `docs/followups/*` for the downstream cleanups.

- [x] `aria-agent-reef`: `RecordStore` + `FeedbackStore` (sled) with eligibility logic.
- [x] `aria-agent-reef`: `Harness` Markdown read/write + `git.rs` versioning
      (init / commit / tag `reef@<n>` / list, fail-closed when git unavailable).
- [x] `aria-agent-reef`: `EvolutionEngine` — propose candidate via the pluggable
      local model engine (`ModelClient`, "local engine FFI"), score against the
      baseline, keep only the winner (no regression), persist + version, and
      atomically hot-swap the shared `ActiveHarness`.
- [x] `aria-agent-core`: `Harness` / `Skill` / `Rule` types + `ActiveHarness`
      (`Arc<RwLock<Arc<Harness>>>`) hot-swappable handle; `Agent` consumes the
      active harness (`with_harness`, `harness()`); system prompt assembled from
      the harness (`system_text`).
- [x] `aria-agent-cloud`: record every turn (`x-reef-agent-record-id` incl. SSE),
      `POST /reef/report`, `POST /reef/evolve`, `GET /reef/versions`; load last
      winning harness on boot (fallback to baseline), share across all agents.
- [x] `docs/adr/0006-reef-self-improvement.md`; `justfile` `reef-test` / `cov`.
- [x] Cross-crate integration test `tests/integration.rs` (no API key / Postgres);
      `cargo test --workspace`, clippy `-D warnings`, fmt all green.

## Milestone 8 — Release & publishing workflows
- [x] `.github/workflows/release.yml`: on `release: created`, build/test/`clippy` and
      package the `aria-agent-cloud` binary + `ariacompute-agent` FFI cdylib (`libaria-agent_ffi`) across
      linux-x86_64 / windows-x86_64 / linux-arm64 / macos; embed release tag via
      `ARIA_AGENT_VERSION`; upload assets with `softprops/action-gh-release`
      (`secrets.ARIACOMPUTE_TOKEN`).
- [x] `release.yml` `publish-packages` job: fail-pass (`continue-on-error: true`),
      stubs crates.io / CocoaPods Swift (`bindings/swift/AriaComputeAgent.podspec`) / Maven
      Central so language packages never block CLI/FFI assets.
- [x] `.github/workflows/publish-cargo.yml`: topological crates.io publish of
      `aria-agent-memo` → `aria-agent-sandbox` → `aria-agent-core` → `ariacompute-agent` with version
      injection + registry-lag/429 retries (`secrets.CARGO_REGISTRY_TOKEN`).
- [x] `.github/workflows/publish-maven.yml`: publish the Kotlin/Android binding to
      Maven Central via vanniktech (`secrets.SONATYPE_*` + `secrets.GPG_*`).
- [x] `bindings/kotlin/ariacompute-agent/build.gradle.kts`: apply `com.vanniktech.maven.publish`
      with `publishToMavenCentral(CENTRAL_PORTAL, automaticRelease)` +
      `signAllPublications()` + in-memory GPG signing.
- [x] `bindings/swift/AriaComputeAgent.podspec`: CocoaPods spec wrapping `libaria-agent_ffi` for Swift.

## Milestone 9 — OpenAI-compatible streaming & default agent
- [x] `aria-agent-cloud`: replace the bare-token SSE with a frozen
      **OpenAI Responses API** event envelope via
      `crates/aria-agent-cloud/src/event_envelope.rs` (`response.created` /
      `response.in_progress` / `response.output_item.added` /
      `response.function_call_arguments.delta` / `response.output_text.delta` /
      `response.output_text.done` / `response.output_item.done` /
      `response.completed` / `response.failed`, monotonic `sequence_number`);
      `response.completed` (or `response.failed`) is the only terminal event and
      is always the last event (`ensure_closed` guarantees it); there is no
      trailing `data: [DONE]` frame. No private `aria.*` frames —
      phase, tool result and `reef_record_id` travel as extra fields inside
      OpenAI-shaped frames. Unit tests assert the mapping, that no private
      frame leaks, and that the last frame is always terminal.
- [x] `aria-agent-cloud`: `run_agent_stream` drives
      `Agent::run_event_stream(input, agent_tools())` with a `shell` tool,
      executed by the docker sandbox backend (ADR-0003/ADR-0018).
- [x] `aria-agent-cloud`: `GET /v1/agents` list (admins see all, tenants their
      own) + idempotent default agent seed `agent-demo` / `Agent Demo` with an
      in-place rename of the legacy `playground-demo` row.
- [x] `aria-agent-core`: `OpenAiModel` honours `GATEWAY_BASE_URL` /
      `GATEWAY_API_KEY` / `GATEWAY_MODEL` so the agent can target an
      OpenAI-compatible gateway (no `OPENAI_*` fallback).
- [x] Docs: `README.md` / `README_cn.md` streaming examples (Python / Rust /
      TypeScript) parse `response.*`, plus a new "OpenAI Agents API
      compatibility" section (event table + official-SDK snippet) and the
      default-agent note; `bindings/swift/README.md` and
      `bindings/kotlin/agent-sdk/README.md` gain Cloud streaming examples.
- [x] `cargo test --workspace`, `cargo fmt --check` all green.

## Milestone 9 — Context storage: Postgres + pgvector (cloud), embedded (device)
- [x] `aria-agent-core::context`: shared contract — `ContextStore`,
      `ContextFragment`, `FragmentKind`, `RecallQuery`, `ContextError`,
      `LocalEmbedder` (`EMBED_DIM = 256`), `MemoryContextStore`, and the
      `rank` / `score_fragment` / `keyword_score` blending helpers.
- [x] `aria-agent-memo`: reduced to the on-device sled store
      (`SledContextStore`) implementing the core contract (memo → core).
- [x] `aria-agent-cloud::context`: `PgContextStore` (pgvector KNN + keyword
      candidates, `principal_id` scoping) + `ensure_pgvector` boot check
      (hard failure when the `vector` extension is missing).
- [x] `migrations/0004_pgvector_context.sql` (`context_fragments`,
      `vector(256)`, HNSW `vector_cosine_ops`, tenant/session btree).
- [x] compose image → `pgvector/pgvector:pg16`; `AGENT_MEMO_BACKEND` /
      `MEMO_DIR` / `REEF_DIR` and the `memodata` / `reefdata` volumes removed.

## Milestone 10 — Reef removal
- [x] Deleted `crates/aria-agent-reef` and every reference (workspace, cloud
      state, routes, tests, justfile, compose, ADR-0006).
- [x] `aria-agent-core`: removed `Harness` / `Skill` / `Rule` / `ActiveHarness`;
      `Agent` builds via `with_model` / `with_sandbox` and serves a static
      system prompt (`system_text`, plus `AgentConfig.instructions`).
- [x] Removed `x-reef-agent-record-id` and `metadata.reef_record_id`.

## Milestone 11 — OpenAI beta Agents API (strict switch)
- [x] `api/agents.rs`: agents CRUD; `api/sessions.rs`: sessions CRUD + events +
      events/stream + read-only items / turns / subagents; `api/stubs.rs`:
      501 for vaults / environments / artifacts.
- [x] `types.rs`: OpenAI-shaped wire types (`Agent`, `AgentSession`,
      `SessionTurn`, `SessionItem`, `ListResponse`, input events).
- [x] `migrations/0005_agent_sessions.sql` (agent columns, `agent_sessions`,
      `session_turns`, `session_items`).
- [x] `event_envelope.rs` rewritten to `agent.turn.*` frames (single terminal
      event, no `[DONE]`).
- [x] Old `/v1/sessions*` routes and the `response.*` envelope removed.

## Milestone 12 — JS / Python SDKs
- [x] `sdk/js` (`@ariacompute/agent`): `Agent`, `run`, `runStreamed`, `tool`,
      `Session`; tests via `bun test`.
- [x] `sdk/python` (`ariacompute-agent`): `Agent`, `Runner.run`,
      `Runner.run_streamed`, `function_tool`, `Session`; tests via `unittest`.
- [x] CI: `publish-npm.yml`, `publish-pypi.yml`; `publish-cargo.yml` order
      updated to sandbox → core → memo → ariacompute-agent.

## Milestone 13 — SDK memory backend switch (cloud / local / both)
- [x] `aria-agent-core::context`: `MemoryBackend` (cloud | local | both),
      `CompositeContextStore` (double write + merged/deduped reads),
      `merge_fragments`, and `ContextStore::list_session`.
- [x] Deleted the sled implementation: `aria-agent-memo` is now
      `MemoContextStore` (aria memo / SQLite via rusqlite, same `memories`
      schema / `memo_type` / embedding BLOB as the `aria-memo` CLI).
- [x] `ariacompute-agent`: `CloudContextStore` (reqwest → cloud memory REST),
      `SdkMemoryConfig` on `SdkAgentConfig`, `backend` override on
      `SdkSession.memorize/recall`, `just ffi` bindings regenerated.
- [x] JS SDK: `memory` / `memoBin` / `memoDb` config, `LocalMemoryStore`
      (aria-memo CLI, injectable exec), `CompositeMemoryStore`.
- [x] Python SDK: `memory_backend` / `memo_db`, `LocalMemoryStore` (stdlib
      sqlite3, aria memo schema), `CloudMemoryStore`, `CompositeMemoryStore`.
- [x] Cloud memory endpoints accept unkeyed fragments + `kind`, and
      `GET …/memory` lists the session when no `text` is given.
- [x] Docs: `docs/adr/0011-memory-backend-switch.md`, README/README_cn five
      language examples, AGENTS.md rule 1, requirements.md §3/§5.

## Milestone 14 — SDK 成熟度（测试 + 功能对齐，参考 memo）
- [x] 类型化错误：`AriaError`（`kind ∈ {auth,network,api,config,unknown}`），
      `transport` 将 401/403→auth、其他非 2xx→api（带 status）、连接失败→network；
      js/python 双端 `transport`/`runner`/`session` 单测覆盖各 kind。
- [x] `Session` 只读端点：`getItems()`/`getTurns()`（GET `…/items`、`…/turns`），
      对应规则 8 不改动上下文；js/python 双端单测。
- [x] `maxTurns`：`run`/`runStreamed` 接受正整数上限；`runStreamed` 按
      `agent.turn.created` 计数超额早退并抛 `config` 型错误；双端单测。
- [x] `Agent` 校验：`name` 必填非空、`tools` 名称唯一（`duplicate tool name`）、
      `toolSchemas()` 不透传 `execute` 且默认 `parameters`；双端单测。
- [x] 测试硬化：js `bun test` 51 用例、python `unittest` 28 用例全绿，覆盖正常 +
      异常（类型化错误、未知 backend、`getItems`/`getTurns`、空/数组输入、
      `maxTurns` 上限、单侧 backend 失败、SSE 解码回退）。
- [x] 原生面 `ariacompute-agent` 保持稳定：新特性为云 REST 层，不映射到本地优先
      运行时，避免 FFI 绑定漂移（规则 2）；crate 编译通过。
- [x] 文档同步：AGENTS.md 新增「SDK（js/python）」章节、requirements.md §3.1 行为
      契约、本里程碑条目。

## Milestone 15 — Browser sandbox (six-image catalog + dynamic switching)
- [x] `aria-agent-browser` (new workspace crate): `BrowserKind`
      (`servo` / `obscura` / `chromium` / `gosub` / `camoufox` / `lightpanda`),
      `BrowserCatalog` (six default images + `ARIACOMPUTE_BROWSER_IMAGE_<KIND>`
      overrides + default-engine fallback), `BrowserEngine` trait, op/response
      protocol, graceful `Unsupported` degradation for native engines.
- [x] `aria-agent-browser/src/sandbox.rs`: `BrowserSandbox` implements both
      `Sandbox` and `BrowserEngine`; reuses the existing Docker/Kata bollard path
      and `SandboxResourceLimits` (`build_host_config`); `switch_to(kind, image?)`
      tears down the current container and re-pulls the chosen image with safe
      rollback (no panic / no dropped connection, no daemon ⇒ not panicking).
- [x] `aria-agent-browser/docker`: uniform `runner.mjs` driver across all six
      engines + `Dockerfile.playwright` (Chromium / Camoufox / Lightpanda base),
      `Dockerfile.obscura` (Chromium stealth layer), `Dockerfile.servo` /
      `Dockerfile.gosub` (minimal native-engine images).
- [x] `aria-agent-core`: new `ToolHandler` trait (`handles` + `run`) and
      `Agent::with_handlers`; `run_event_stream` / `exec_tool_call` route a
      `ToolCall` through registered handlers before falling back to the shell
      `sandbox_exec`. Frozen `AgentEvent` streaming contract (rule 9) unchanged.
- [x] `aria-agent-browser/src/tools.rs`: `browser_tools()` family
      (`browser_navigate` / `browser_extract` / `browser_click` / `browser_fill`
      / `browser_screenshot` / `browser_evaluate` / `browser_solve_captcha` /
      `browser_use`) + `BrowserToolHandler`; `browser_use` drives
      `BrowserSandbox::switch_to` for runtime engine switching.
- [x] `aria-agent-sandbox`: `SandboxProvider::Browser` variant (parse / as_str),
      `from_provider` returns `NotConfigured` (no heavy dep in the sandbox crate).
- [x] `aria-agent-cloud`: `build_agent` injects `BrowserSandbox` as a
      `ToolHandler` while the shell fallback stays on Docker; `agent_tools()`
      appends `browser_tools()`. (Originally only for `sandbox_provider =
      "browser"`; since the v9 F8 follow-up the handler is injected for every
      provider — see item 9 below.)
- [x] `ariacompute-agent`: unchanged thin HTTP client — the browser tool family
      is server-side only; no embedded runtime or tool handler. Exported FFI
      surface unchanged (no `just ffi` regeneration needed).
- [x] `docs/adr/0012-browser-sandbox.md`: six-image catalog, container reuse,
      dynamic selection/switching, graceful degradation decision.
- [x] Tests: per-kind engine normal + abnormal paths (empty url / unreachable /
      bad selector / screenshot timeout / switch failure → rollback), sandbox
      no-daemon non-panic, `ToolHandler` routing, `browser_use` switch success +
      safe fallback; `cargo test --workspace` green.

## Milestone 16 — agent × memo full integration
- [x] `aria-agent-core/src/lib.rs`: `AgentConfig` gains `memory_graph: bool`
      (default false) + `memory_compact_threshold: usize` (default 0); `run` /
      `run_stream` / `run_event_stream` supplement vector `recall` with bounded
      `expand` (graph), relate each turn's user↔assistant with `RelationKind::
      Temporal`, and `compact` once the session exceeds the threshold. Graph/compact
      calls are best-effort (`let _ =` / `if let Ok`) so a backend without graph
      support degrades silently.
- [x] `aria-agent-core/src/tools/memo.rs`: `memo_tools()` (`memo_store` / `memo_get`
      / `memo_search` / `memo_related`) + `MemoToolHandler` (`ToolHandler`); tool
      results persisted as `ToolResult`. Re-exported at crate root.
- [x] `aria-agent-core/src/context/mod.rs` + `aria-agent-memo/src/lib.rs`:
      `compact` reuses the existing `__compact__{session}` note id (idempotent), so
      repeated compactions overwrite instead of accumulating.
- [x] `ariacompute-agent/src/lib.rs`: unchanged thin HTTP client — no embedded
      `Agent`, handlers or tool families. `memory_graph = true` and
      `threshold = 32` are server-side settings for the cloud runtime. FFI
      export unchanged.
- [x] `aria-agent-cloud/src/main.rs`: keep `memory_graph = false` (PgContextStore
      supports it; enable per-deployment).
- [x] `docs/adr/0013-agent-memo-integration.md`: graph memory + default backend +
      tool family decision.
- [x] Tests: `ariacompute-agent` end-to-end with a real `MemoContextStore` —
      cross-turn recall, memory-graph edges, memo tools persist/query, idempotent
      compaction; the server-side memo tool family is asserted by core tests.
      `cargo test --workspace` green; `cargo fmt` + `clippy` clean.

## eMudhra / emSign 证书私钥泄露响应（2026-10）

背景：eMudhra(emSign) 8 张中间 CA 私钥极弱（P-384 私钥标量 <256），可被反推伪造任意域名证书；
Rust(webpki-roots) / Bun / Node / Python 等自带信任库需升级。

### 1. Rust（云服务端 / 所有 Rust 二进制）
- `Cargo.lock`：`webpki-roots` 1.0.9 -> 1.0.10（`cargo update -p webpki-roots --precise 1.0.10`）。
  1.0.10+ 在 rustls 信任库中移除 emSign 根；`aria-agent-cloud` 经 reqwest+rustls-tls 做服务端出向/上游 TLS 校验，依赖它。
- `crates/aria-agent-cloud/Cargo.toml`：显式钉住 `webpki-roots = "1.0.10"`，防止锁漂移回受影响版本。
- 核验：`cargo tree -i webpki-roots` 须 >= 1.0.10（二进制信任库编译进产物，不走系统 bundle；本仓 `--locked` 构建已锁定）。

### 2. JS SDK（bun）
- `sdk/js/package.json`：`engines` 新增 `bun >=1.4.4`（Bun 1.4.4 修复其 TLS 信任库；SDK 用 `bun test` 构建/测试）。

### 3. Python SDK / 容器
- `sdk/python/pyproject.toml`：`dependencies = []`，不自带信任库，依赖主机/容器 `ca-certificates`。
- `Dockerfile`：构建(`rust:1-bookworm`)与运行时(`debian:bookworm-slim`)均 `apt-get install ca-certificates`（已具备），重建镜像即更新系统信任库。
- 新增 `scripts/check-emudhra.sh`：离线扫描容器系统 bundle（以 emSign 根为信任锚），规避前向/拦截代理造成的在线探测假阳性。

### 4. 范围说明
- 本仓库**无 Go**；Node 仅作 JS SDK 运行/构建运行时（engines `node >=18`），其 TLS 信任库随 Node 发布更新（建议 >= 22.23.4 / 24.22.1 / 26.12.1）。
- 站点证书（部署用 Let's Encrypt）不受影响，无需重签。

## Milestone 17 — test system upgrade (100% line coverage)

- [x] `aria-agent-cloud` split into a library crate root (`src/lib.rs`) plus a thin
      `src/main.rs`; `AppError`, `Principal`/auth, `AppState`, `api::keys`, `util`
      moved into modules so the handlers are unit-testable without a process.
- [x] Data access behind traits: `AgentStore` / `SessionStore` / `ApiKeyStore`
      (`store/mod.rs`), with `store/memory.rs` (tenant isolation, `created_at DESC`,
      `limit`, turn/item `seq`) used by tests and `store/pg.rs` keeping the
      production SQL verbatim (excluded from the gate: needs a live database).
- [x] API tests via `tower::ServiceExt::oneshot`: agents CRUD (400/404/500),
      sessions/turns/items, memory + relations + graph, api-keys, stubs, and the
      SSE stream (`agent.turn.created` → `item.*` → `output_text.*` →
      `agent.turn.completed`, plus `agent.turn.failed`).
- [x] `aria-agent-sandbox`: `DockerSandbox::with_client` injection point plus a
      hand-rolled Engine API stub over TCP (raw-stream `exec` upgrade) covering
      spawn/exec/destroy success and every failure branch.
- [x] `aria-agent-memo`: storage edge cases (corrupt blobs, unusable paths, unknown
      memo types, poisoned locks, dropped tables, invalid relation kinds); the CLI
      interop tests moved behind the `cli-interop` feature.
- [x] `aria-agent-core`: shared `model_err`/`db_err`/`prefixed` mappers, composite
      merge/dedupe/ordering, graph degradation, `run_stream` dedupe, env guards.
- [x] `aria-agent-browser`: every `browser_*` command, argument validation, image
      override, `Unsupported`/`Engine` degradation, crashing runner.
- [x] `ariacompute-agent`: `CloudContextStore` over a loopback stub (all REST verbs,
      4xx/5xx, URL encoding), `store_for` backend combinations, `map_event`.
- [x] Gate: `scripts/coverage.sh` (`just cov-check`) requires 100% of lcov line
      records outside the documented exclusions; `.github/workflows/ci.yml` runs
      fmt + clippy + `cargo test` + the gate.
- [x] Docs: `docs/coverage.md` (exclusions, doubles, conventions).

Acceptance:

```bash
cargo test --workspace   # green
just cov-check           # 100% lines outside docs/coverage.md exclusions
```

## Milestone 8 — remove codex
- [x] Deleted the `codex/` submodule, `.gitmodules`, the codex git dependencies,
      the exact `rama-*` pins, the `[patch.crates-io]` section and the Windows
      `winapi` patch entry.
- [x] Deleted `CodexSandbox` / `SandboxProvider::Codex`; `codex` now parses to
      `None` and the cloud fails with a configuration error (ADR-0018).
- [x] Deleted ADR-0001 / ADR-0005; rewrote ADR-0003 / ADR-0012 and every doc that
      referenced the submodule.

## Milestone 9 — plugin kernel & seams
- [x] New `aria-agent-plugin`: `SeamKey`, `SeamRole`, `PluginManifest`,
      `Registry::freeze` with duplicate/`core`-uniqueness/topo-sort/cycle checks and
      `PluginError` (ADR-0014).
- [x] `aria-agent-core` split into `agent_loop`, `prompt`, `token_meter`,
      `seams/*` and `session/*`; seams are resolved once in `Agent::with_handlers`.

## Milestone 10 — session event stream
- [x] `SessionEvent` + `SessionRecorder` (batch flush, retry-on-failure) and
      `SessionProjection::replay` (turns/items/title/todos/plan/usage/compactions).
- [x] JSONL persistence, cursor query (`from_seq`), token meter, pressure
      compaction, overflow compaction with a single retry, deterministic session
      title plus an optional async provider, ordered system-prompt assembly
      (ADR-0015).

## Milestone 11 — tool pipeline & approvals
- [x] `ToolExecutionPipeline`: resolve → preset → approval → dispatch →
      post-process (truncate + spill); `AgentEvent::Approval` / `Usage`
      (ADR-0016).
- [x] `SandboxPolicy::workspace` single root; `read_only` / `workspace_write` /
      `danger_full_access` presets; fail-closed tests for missing broker / web
      provider / fs root.

## Milestone 12 — built-in tool families
- [x] `aria-agent-tools`: fs / shell / jobs / terminal (`pty`) / skills / web
      (`web`) / ask_user / plan / todo / memo, each with normal + abnormal tests.
- [x] `HttpWeb` provider (SSRF gate, redirect cap, body cap, content-type
      whitelist); memo tools moved out of `aria-agent-core`.

## Milestone 13 — orchestration
- [x] `aria-agent-orchestrator`: in-process sub-agents (namespaced child session,
      concurrency cap, cached `wait`), agent teams (validated DAG, gated claims),
      scheduled jobs (single-flight ticker, advance-before-run) (ADR-0017).

## Milestone 14 — cloud & SDK surface
- [x] `migrations/0006..0008` (`scheduled_jobs`, `agent_teams`, `session_titles`),
      Postgres `TeamStore` / `ScheduleSeam`, `/v1/agent-teams` and
      `/v1/scheduled-jobs` routes, orchestrator tools wired per principal.
- [x] Session titles: the cloud installs a `SessionPersistence` projection that
      writes `SessionEvent::TitleSet` into `session_titles` (deterministic title
      once, provider override may replace it) and exposes
      `GET /v1/agents/sessions/{id}/title`.
- [x] Cloud sub-agents: `InProcessSubagents` + `CloudSubagentsFactory` rebuild the
      agent for each child with `allow_subagents = false` (depth one), so
      `subagent_run` / `subagent_list` are real tools in the cloud.
- [x] Loop parity for titles: `run` / `run_stream` now record `turn_started`,
      `title_set` (flushed before the model call) and a terminal event, so a
      delegated child (whose provider calls `run`) gets a `session_titles` row.
      Child ids are parsed with `seams::child_session` / `parent_session`, and
      `GET /v1/agents/sessions/{child}/title` is authorised through the parent.
- [x] `SdkAgentConfig` gains `permission_preset` / `approval_mode`; bindings
      regenerated via `just ffi`; JS/Python SDKs decode `agent.turn.approval.*`
      and `agent.turn.usage` and expose `result.usage`.

## Milestone 15 — docs & verification
- [x] ADR-0014..0018, rewritten `docs/architecture.md`, `docs/coverage.md`,
      README/README_cn, AGENTS.md rules 4/14/15.
- [x] `cargo fmt --check`, `cargo clippy --workspace --all-targets -D warnings`,
      `cargo test --workspace`, `just ffi`, `just sdk-js-test`, `just sdk-py-test`.

## Milestone 16 — DeepSeek Harness runtime (ADR-0019)
- [x] `agent_loop` seam: `LoopContext` + `AgentLoop` (`run` / `run_once`); old loop
      moved to `NativeLoop` with identical events/session writes.
- [x] `AgentConfig::harness` (`native` | `dsh`), `default_agent_loop` and
      `Agent::with_components`; unknown values and an uninjected `dsh` fail closed.
- [x] `aria-agent-dsh`: stdio JSON-RPC transport (frame cap, stderr drain, kill),
      client (timeouts, pending table, server requests), per-session pool
      (capacity + idle reap), approval/question bridge, event mapping.
- [x] Cloud wiring: `AGENT_HARNESS` (default `dsh`), `DSH_BIN`,
      `DSH_HOME_ROOT`, `DSH_POOL_MAX`, `DSH_IDLE_TTL_SEC`; one pool per principal.
- [x] Native SDK: `ARIA_AGENT_HARNESS` opt-in (embedded default stays `native`).
- [x] Seam contract alignment: `service` role, dsh aliases, precedence order,
      `dispose`.
- [x] Tests: fake transport / scripted runtime / real scripted child process;
      `just dsh-smoke`; env-gated live turn `just dsh-e2e`.
- [x] Docs: ADR-0019, AGENTS.md rule 16, architecture "Harness boundary",
      requirements §10, release notes.

## Milestone 17 — Rust/Swift/Kotlin SDKs become cloud clients (ADR-0020)
- [x] `ariacompute-agent` rewritten as a thin HTTP client: blocking `reqwest`
      transport, SSE line reader, typed `AriaError` (`config`/`auth`/`network`/
      `api`/`unknown`).
- [x] JS/Python vocabulary on the FFI: `AriaAgent` (constructor, `createSession`,
      `session`, `run`, `runStreamed`), `Session` (`id`, `memoryBackend`,
      `memorize`, `recall`, `itemsJson`, `turnsJson`, `titleJson`,
      `historyJson`), `StreamListener`, `RunResult`, `TokenUsage`.
- [x] Native path removed: no `aria-agent-core` / sandbox / tools / model client
      / embedded context store; `cloud_context.rs`, `create_agent_for_tenant*`,
      `sandbox_provider` / `permission_preset` / `approval_mode` deleted.
- [x] Memory keeps `cloud` (session memory REST), `local` (aria memo CLI) and
      `both` (write both, read merged, cloud wins).
- [x] Bindings regenerated (`just ffi`); README/architecture/requirements/
      AGENTS.md updated; hermetic stub-server tests cover request shape, SSE
      decoding, error mapping and the CLI seam.

## Milestone 18 — real-socket E2E coverage for governance + CRUD
- [x] `tests/e2e_http.rs`: governance egress-policy scenario over the socket —
      read/write scope gates (403), revision-guarded `PUT`/`PATCH` (200/409),
      invalid mode/host (400) and cross-principal `deny_all` isolation.
- [x] Governance audit/usage/status scenario: tenant-filtered audit list,
      `kind` filter + bad kind, NDJSON export, state-split usage summary and
      the boot-wired status flags; all driven through `build_router`.
- [x] Governance credentials/checkpoints scenario: missing-store/backend fail
      loudly (400), checkpoint seed → list, unknown restore → 404, known
      restore without a sandbox → 400.
- [x] Agent/session CRUD scenario: create → update → list → update → delete →
      404 on both resource types (was covered only by oneshot/curl smoke).
- [x] `just e2e` now runs 9 real-socket scenarios (was 5); fmt, clippy
      `-D warnings`, `cargo test --workspace` and `just cov-check` stay green.

## Milestone 19 — Recursive self-improvement (ADR-0026)
- [x] Core kernel, no I/O: `session::insight` folds the existing record stream
      into `EfficiencyReport` / `TurnInsight` / `Pathology` with per-finding
      evidence (`seq`, tool, turn), `max_records` / `max_turns` caps and an
      explicit `truncated` flag; `RsiConfig` (default `enabled = true` — ledger
      and diagnosis are on, only the paid real re-run is off) and
      `session::ChainPersistence` (authoritative first sink, best-effort rest).
- [x] Event contract stayed additive: `ItemDone` gained
      `latency_ms: Option<u64>` with `#[serde(default)]`; **no** new
      `SessionEvent` variant, so old JSONL and the frozen SSE envelope are
      unaffected.
- [x] New `aria-agent-rsi` crate (`publish = false`, depends on
      `aria-agent-core` only): `RsiLedger` (per `(principal, session, seq)`
      dedupe + window queries), `DeterministicReflection` (pathology → candidate
      rule table with scope + parameter list, zero model calls),
      replay `validate` (score vs baseline, discard below `min_score_gain`),
      `PlaybookEngine` (revision-guarded `current` / `propose` / `promote` /
      `list_versions`), `FilesystemSkillSink`, `RsiSweep` (single-flight).
- [x] New seams `rsi` and `playbook` (`PlaybookStore`, `ReflectionEngine`,
      `RsiScope`, `Adaptation`, `ValidationOutcome`) registered in
      `aria-agent-plugin`'s `SeamKey::ALL`; an unregistered key still fails at
      boot with `UnknownSeam`.
- [x] Cloud storage: migration `0009_rsi.sql` (`rsi_reports`, `rsi_proposals`,
      `rsi_playbooks`; unique `(principal_id, domain, key, revision)`),
      `store::RsiStore` / `PlaybookStore` ports, `PgStore` implementation with
      `principal_id` filtering and single-transaction batches, and an in-memory
      provider so the same semantics are covered offline.
- [x] HTTP surface `api/rsi.rs`: `GET /v1/rsi/status`, `POST /v1/rsi/sweep`,
      `GET /v1/rsi/reports[/{id}]`, `GET /v1/rsi/proposals`,
      `POST /v1/rsi/proposals/{id}/promote|discard`,
      `GET /v1/rsi/playbooks/{key}[/versions]`,
      `POST /v1/rsi/playbooks/{key}/adapt`. Views never expose `principal_id`;
      errors reuse `AppError`.
- [x] Gate semantics: RSI off → `503`; promote with stale `expected_revision`
      → `409` (never last-writer-wins, and the pending row survives so the
      approver can retry); unadapted cross-tenant adapt → `422`;
      non-admin adaptation → `403`; unknown proposal/playbook → `404`.
      With `AGENT_RSI_AUTO_PROMOTE` off the human gate is the only path.
- [x] Real re-run gate (`ModelRerunProbe`): `RerunProbe` replays one recorded
      task through a real `ModelClient::complete` call under the candidate
      playbook. Tool-free by design (no sandbox side effects), with the replay
      score kept on a pass, and timeouts / model errors / empty answers /
      unwritable receipts all failing closed. Off by default
      (`AGENT_RSI_REAL_RERUN`), bounded by `AGENT_RSI_RERUN_TIMEOUT_MS`.
- [x] Re-run receipts: `rsi_reruns` (migration `0009` + `ensure_rsi_schema`),
      inserted through `RsiStore::insert_rerun` with the memory provider
      mirroring it. Each row records tokens, model steps, tool calls (0), duration
      and verdict, so cost and the absence of side effects are auditable.
- [x] Startup wiring: `RsiState` in `AppState`, `enabled` defaulting to `true`
      (`RsiState::disabled()` is the tested off switch), ledger appended through
      the session-persistence chain, `AGENT_RSI_SWEEP_THRESHOLD` / `_SECS`
      (default `0` = external cron drives `POST /v1/rsi/sweep`) and the probe
      injected into the reflection engine when the real re-run is on.
- [x] One skill catalog: `agent_core::seams::shared_skill_catalog()` resolves
      `AGENT_RSI_SKILLS_DIR` → `$ARIA_COMPUTE_HOME/skills` →
      `$HOME/.ariacompute/skills`, and the RSI sink, `ToolSet::local` and
      `DshConfig::skill_catalog()` all use it; dsh still links the result into
      `<cwd>/.aria/skills` (symlink on Unix, copy elsewhere), skipped when empty
      and best-effort on failure — a missing skill degrades capability, it never
      fails a turn.
- [x] Tests: inline normal + failure cases in every new core/rsi file, 8 re-run
      probe cases (pass, empty answer, no gain, model error, timeout, no history,
      turn fallback, rejected receipt), memory provider coverage for the store
      ports, and 8 HTTP scenarios over the real router (`rsi_tests.rs`) covering
      disabled/409/422/403 and the happy path. `cargo fmt --check`,
      `clippy -D warnings`, `cargo test --workspace` and `just cov-check` stay
      green.
- [x] Docs: ADR-0026, `requirements.md §11`, this milestone, architecture
      layering + storage boundary, release notes and an AGENTS.md rule (default
      on with the paid step off, additive events, explicit gate, receipted
      re-runs, one catalog, no hot swap, adaptation before reuse).

## Milestone 20 — dsh sandbox runtime (ADR-0027)
- [x] `agent_sandbox` grew the container primitives a long-lived harness needs:
      `MountSpec` (bind/volume, `read_only`), `SandboxHardening` (`user`,
      `cap_drop`, `read_only_rootfs`, `no_new_privileges`), `AttachedSpec` /
      `AttachedExec` (duplex stdin+output over one `exec`) and three new `Sandbox`
      provided methods — `exec_attached`, `copy_in`, `has_image` — each defaulting
      to `Unsupported`, so existing backends compile untouched.
- [x] Docker backend: `spawn` sets `OpenStdin`/`StdinOnce`, user, limits and the
      mounts; the command is a **keep-alive** (`while true; do sleep 3600; done`)
      so the container lives as long as the session instead of being capped at
      one hour. `exec_attached` is `create_exec` + `start_exec` with hijacked
      stdio; `copy_in` uploads a tar; `has_image` maps a 404 from `inspect_image`
      to `Ok(false)`. `parse_size` is public for the deployment layer.
- [x] Decorators (`NetworkingSandbox`, `QuotaGuardSandbox`, `BrowserSandbox`)
      forward all three new methods, and `SandboxCapabilities` reports `attach` /
      `copy_in`; a decorator that forgot to forward would silently turn "attach"
      into "no such feature", so the tests pin each hop.
- [x] `SandboxShell` enforces its own `timeout_ms` with `tokio::time::timeout`
      (mapping expiry to `SeamError::Unavailable`) and always destroys the
      container; `with_timeout(..)` lets the cloud shorten the default.
- [x] New `aria-agent-dsh/src/sandbox.rs`: `DshSandbox` (image, mount mode, root,
      in-container bin, volume prefix, limits, hardening, network, labels),
      `volume_name()` = `<prefix>-<tenant>-<session>`, `skill_catalog_tar()` (one
      `skills/` root), `prepare()` (mkdir → `copy_in` catalog → `exec_attached`),
      and `SandboxTransport` (line-buffered `recv_line` with an idle watchdog,
      `send_line`, idempotent `close` that destroys the container through a
      `Teardown`). Any prepare failure destroys the container before returning.
- [x] `DshConfig` gained `session_root`, `session` and `sandbox`; `for_session_like`
      (kills the `<root>/.aria/dsh/.aria/dsh` double nesting), `with_sandbox`
      (re-derives `home`/`cwd`/`PATH` from the mount so the child env is the
      container's) and `container_env()`. `validate()` rejects a relative root or
      an empty image/bin, `connect()` shuts the transport down when `initialize`
      fails, and `DshPool::acquire` builds through `for_session_like`.
- [x] `ThinkingFilterProxy::start_on(upstream, addr)` binds an operator-chosen
      address so a container can reach the filter; the advertised base URL is a
      separate setting.
- [x] New `aria-agent-cloud/src/dsh_sandbox.rs`: `SandboxedDshConfig`
      (`from_env` / `from_lookup` / `to_dsh_sandbox` / `container_proxy_env`),
      `preflight()` (the image must exist; nothing pulls), and
      `thinking_filter_base()` (a sandboxed harness with the filter on needs a
      non-loopback http(s) URL). An explicit empty value is an error, never a
      silent default. `main.rs` runs preflight before the first turn, logs the
      `DSH_SANDBOX=0` escape hatch, and gives each tenant container the egress
      network, tenant/session labels and the proxy variable set.
- [x] Deploy surface: `Dockerfile` gained an `AS sandbox` stage (venv dsh
      symlinked to `/usr/local/bin/dsh`, uid 10001, `/aria/session`), `.env.example`
      the `DSH_SANDBOX*` block, `docker-compose.yml` the corresponding service
      env, and `justfile` the `sandbox-image` / `dsh-sandbox-e2e` recipes.
- [x] Gated E2E, never a fake pass: `crates/aria-agent-sandbox/tests/e2e_docker.rs`
      (real duplex attach + `copy_in`; a volume survives a container rebuild) and
      `crates/aria-agent-dsh/tests/sandbox_live.rs` (containerised `initialize`)
      both print a skip reason and return when their env var is unset. The Docker
      pair (2 cases, `ARIA_E2E_DOCKER=1`) was run against a real daemon, and the
      containerised handshake (`ARIA_DSH_SANDBOX_E2E=1`) was run against the
      locally built image.
- [x] Docs: ADR-0027 (form F2 chosen over `attach_container`; named volume over
      bind; tar upload over symlink; default-on fail-closed), `requirements.md §10`,
      architecture "harness boundary" table, both READMEs, release notes and
      AGENTS.md.

## Coverage hardening (after M20)
- [x] The 100% line gate was hiding twenty-five closing-delimiter artifacts, and
      several of them were real untested arms rather than punctuation:
      turn-scoped events arriving before any `TurnStarted` (bounded windows start
      mid-session), an allowed approval counted as a denial, a failure detail
      whose only origin is `params.reason` (no method/type), non-JSON request and
      response bodies at the thinking-filter proxy, an unparsable `application/
      json` response, a trailing SSE frame that is not UTF-8 or is suppressed by
      the filter, an empty SSE line inside a frame, a marker as the last log
      line, projection auditing with no runtime / a down sink / a working sink,
      explicit sandbox labels surviving the egress decorator, and evidence that
      names a turn the bounded RSI ledger already trimmed.
- [x] Tests: 13 new cases across `aria-agent-core` (2), `aria-agent-dsh` (6),
      `aria-agent-governance` (4), `aria-agent-cloud` (1) and one extended
      `aria-agent-sandbox` case; `cargo test --workspace` is 1290 passed.
- [x] Result: measured **99.93% → 99.98%**, artifacts **25 → 7**, and
      `./scripts/coverage.sh` stays green at **100.00% of included lines**
      (35073/35073). The seven left are block ends with no statement of their
      own (two test-harness closures, the never-returning `pending()` dial, the
      ledger's two impossible `None` arms and two already-asserted `if let`
      bodies in the RSI validation tests); `docs/coverage.md` records them.

## E2E hardening (after M20)
- [x] The real-socket suite covered the beta-Agents lifecycle plus the
      governance and orchestration families, but four surfaces were only
      proven in-process or not at all: the subagent read routes, the `501`
      stubs, the RSI read routes with the switch off, and a model failure
      mid-stream.
- [x] New scenarios (15 → 18): the subagent lists answer empty but well formed,
      a single unknown subagent/turn is `404`, and every read is `404` for an
      unknown session; all eleven recognised-but-unimplemented resources answer
      `501` with `error.resource`; the disabled RSI surface answers `404` for a
      missing report, playbook or proposal action and `[]` for version lists; a
      failing model ends the SSE stream with the terminal `agent.turn.failed`
      frame (`session_id`, monotonic `sequence_number`) and leaves the
      persisted turn `failed`.
- [x] `just e2e` is 18 scenarios; the Postgres and Docker ones still print a
      skip reason when their dependency is absent. Integration test files are
      outside the coverage report, so the gate is unchanged at 35073/35073.

## Milestone 21 — A2A server surface (ADR-0028)
- [x] New pure protocol crate `crates/aria-agent-a2a` (`publish = false`, serde
      only, no I/O): `card` (AgentCard / AgentSkill / Capabilities / Provider),
      `types` (Task / Message / Part / Artifact / method params / push config),
      `jsonrpc` (envelope, `RpcError`, method registry, v0.1 aliases, the local
      error catalogue), `state` (legal transitions + terminal test), `stream`
      (`StreamFrame`, SSE text) and `time` (RFC3339 UTC without a new
      dependency). `Part` writes both `kind` and `type`; every frame writes both
      the canonical `kind` and agenthub's legacy `event`; there is no sentinel.
- [x] Injection points for a parked seam: `ToolExecutionPipeline.approvals` is
      an `RwLock<Arc<dyn ApprovalBroker>>` with `set_approvals` (never held across
      an `await`), `Agent::with_approvals` replaces the broker the way
      `with_projector` replaces a projector, and `ToolSet::with_questions`
      registers `ask_user`. Defaults are unchanged and fail closed.
- [x] dsh: `DshPool::acquire` wraps the per-tenant handler in `SessionTag`,
      which injects the session's `sessionId` into object params that lack one
      (the dsh JSON-RPC protocol is untouched), and `DshPool::evict(session)`
      drains the pooled runtime and shuts it down — through the sandbox transport
      that `destroy`s the container.
- [x] Storage: `a2a/store.rs` defines the `A2aTaskStore` port (create / get /
      CAS `transition` / `add_artifact` / `append_event` / `events_since` /
      `set_push` / `set_push_last` / `fail_orphans`) and `MemoryA2aTasks`; migration
      `0010_a2a_tasks.sql` adds `a2a_tasks` + `a2a_task_events` and is replayed
      through the existing `store/pg.rs::ensure_schema` include list, so boot and
      `pg_testkit` stay one source. Every statement is `principal_id`-scoped.
      `PgA2aTasks` has its own DB-gated tests (column round-trip, CAS transition,
      per-task event sequence, tenant scoping, push config/receipt,
      `fail_orphans`), run against a real `pgvector/pgvector:pg16` with
      `DATABASE_URL` set.
- [x] `a2a/runtime.rs`: `A2aRuntime` keeps the live task handles (broadcast
      sender + join handle), one live task per context (`ContextBusy`), and the
      session → `PausingHitl` table the dsh bridge routes through.
- [x] `a2a/hitl.rs`: `PausingHitl` implements `ApprovalBroker` + `UserQuestions`.
      It fills the pending slot **before** CASing `working → input-required`,
      publishes a `final: true` frame and awaits one-shot; `resume` owns
      `input-required → working`; an answer that does not fit the request (text
      that is not a decision, a decision for a question) is `Mismatch` → `-32602`
      and the task stays parked; `abandon` releases a parked caller on cancel.
      `RoutingBridge` prefers a parked A2A task for the request's `sessionId` and
      otherwise delegates to the deployment's handler.
- [x] `a2a/executor.rs`: one spawned run per accepted message (so `send` can
      block on the settled state while `cancel` aborts). It mirrors the turn into
      `session_turns` / `session_items` (user / function_call / assistant), maps
      `AgentEvent` to frames (token → artifact chunk, step/tool → span update,
      done → final artifact + `completed`), CASes every terminal write so a
      cancel cannot be overwritten, and notifies push after the terminal frame.
      `cancel` = CAS → `abandon` → abort → `cancel_harness` (container gone) →
      broadcast.
- [x] `a2a/rpc.rs` + `a2a/mod.rs`: dispatcher with per-method scopes, `400` only
      for a broken envelope, `200 + error` for every method-level failure (so
      agenthub reads the code), v0.1 aliases, and the replay endpoint that
      subscribes **before** reading the log and drops a frame it already sent.
      Public cards are merged after `require_auth`; every JSON-RPC route is
      registered before it.
- [x] `app.rs` / `lib.rs`: `AppState` gained `a2a` and `cancel_harness`;
      `build_agent_inner_with` backs both the existing builder and
      `build_agent_for_a2a` (which injects the parked seam as both
      `ApprovalBroker` and `UserQuestions`).
- [x] `main.rs`: `A2A_DEFAULT_AGENT` / `A2A_PUBLIC_URL` / `A2A_CARDS_FILE`
      (`a2a_config_from_env`; a malformed cards file fails boot, a missing public
      URL falls back to loopback with a warning), one shared per-tenant pool
      registry feeding both the `RoutingBridge` and the cancel hook, then
      `PgA2aTasks` + `fail_orphans("process restarted; task cannot continue")` +
      `HttpPushNotifier`. A missing default agent only warns: cards 404 and
      `/a2a` answers `-32004`, the per-agent routes still work.
- [x] Tests: `a2a_tests.rs` drives the real router through discovery, scopes,
      envelope errors, send/stream, cancel/resume (including the container
      eviction hook), push against a stub server, replay and its live tail, store
      lifecycle/scoping, runtime, HITL (native + dsh shapes + routing bridge) and
      faulty store/session providers; the protocol crate has its own serde,
      alias, transition and SSE tests. `cargo test --workspace` is 1386 passed
      (318 in `aria-agent-cloud`) and `./scripts/coverage.sh` is 100.00% of
      included lines (37218/37218, one documented opt-out).
- [x] Docs/deploy: ADR-0028, `docs/followups/agenthub-a2a.md`, `requirements.md
      §12`, the `a2a/pg.rs` coverage exclusion and its reason, both READMEs,
      `.env.example` and AGENTS.md rule 19.

## Coverage hardening (after M21)
- [x] Audited all fifteen remaining artifacts against `lcov.info` line by line:
      every one is the closing delimiter of a block whose statements ran (the
      preceding line carries a non-zero hit count, e.g. `rsi/ledger.rs:121,123`
      around the `}` at `:122`), not an untested arm — `a2a/executor.rs` (5),
      `a2a/rpc.rs` (2), `rsi/ledger.rs` (2), `rsi/validate.rs` (2),
      `core/seams/tools.rs` (1), `dsh/sandbox.rs` (1), `governance/proxy.rs` (2).
      An earlier note had called the ledger pair "impossible `None` arms"; the
      eviction blocks are in fact entered by a fresh-key and an over-window
      batch. No test can enter a delimiter, so none of them is a gap.
- [x] Removed the last `// LCOV_EXCL_LINE`: `HttpPushNotifier::new` now delegates
      to `HttpPushNotifier::build(make)`, which takes the client constructor.
      `a_client_that_cannot_be_built_is_reported_not_swallowed` supplies the
      `Err` and pins `a2a push client: {e}`, while the `Ok` arm still runs through
      the real `new()` — a silent no-op would turn every push target into a lie.
- [x] Result: measured lines **37234 → 37240** and covered **37218 → 37227** (the
      new `build` lines, the mapping that used to be excluded, and the two
      `cancel()` delimiters the extended E2E suite made report hits); opt-outs
      **1 → 0**, artifacts **15 → 13**, and `./scripts/coverage.sh` is still
      **100.00% of included lines** (37227/37227). `docs/coverage.md` lists the
      artifacts and the constructor seam.

## E2E hardening (after M21)
- [x] The A2A surface was only proven in-process: `a2a_tests.rs` drives
      `build_router` through `tower::oneshot`, so every answer was a collected
      body. No A2A frame had crossed a real socket, the SSE content type and
      chunk framing were never observed, and a cancel could only be aimed at a
      task the same test had just started. The harness now has `a2a_harness`,
      which seeds one default agent owned by the principal the caller resolves
      to (the bootstrap admin when a key is configured, the `default` tenant in
      open mode) and switches the surface on — so the same assertions run in
      both auth modes.
- [x] New scenarios (18 → 22): public discovery (well-known card, both aliases,
      per-agent card, machine-readable 404), auth and scope gates (a read-only
      key cannot start a run, a write-only key cannot read it back or follow the
      replay), tenant isolation (`-32004` for the agent, `-32001` for the task),
      the A2A-disabled deployment, `message/send` with the console mirror (session
      items and the finished turn), `tasks/get` aliases and `historyLength`, push
      set/get plus `-32006`/`-32602`, cancel of a finished task (`-32002`),
      envelope errors (`-32700`/`-32600` at 400), SSE streaming (content-type,
      legacy `event:` names, terminal frame, no sentinel), replay (no envelope,
      `since` past the end, 400/404), and a live cancel over two sockets against a
      gated model that cannot finish on its own.
- [x] `just e2e` is 22 scenarios in both modes (`cargo test -p agent-tests
      --test e2e_http` with and without `AGENT_CLOUD_API_KEY`); the Postgres and
      Docker scenarios still print a skip reason when their dependency is absent.
      Integration test binaries stay outside the coverage report, and the gate
      re-run after them is still 100% of included lines (37227/37227, 13
      closing-delimiter artifacts, no opt-outs).

## v6 review fixes (P1-1 / P2-1 / P2-2 / P3-1..P3-5)

Following `agent-completeness-assessment-v6.md` (HEAD `f39b278`). None of these
adds a feature: each closes a "CI green ≠ usable" gap or a documentation drift
the report had flagged in an earlier round as well.

- [x] **P1-1 — the negative IO test is root-safe.** `aria-agent-rsi/src/skill.rs`
      no longer `chmod 0o555`s the skill directory (root holds
      `CAP_DAC_OVERRIDE` and writes into it anyway) — it makes `SKILL.md` itself
      a **directory**, so the write fails with `EISDIR` under every uid. That
      keeps the `write …` error branch's only coverage: the "parent is a plain
      file" (ENOTDIR) variant would fail in `create_dir_all` instead and leave
      `SeamError::Io("write …")` unreachable. Reproduced first on the unmodified
      tree:
      `unshare -r cargo test -p aria-agent-rsi --lib` →
      `panicked at skill.rs:143: Ok("/tmp/…/skills/locked/SKILL.md")`; after the
      change the same command is **57 passed** as uid 0 and as a normal user.
      `#[cfg(unix)]` is gone, so the assertion now also runs on the Windows CI
      job. `AGENTS.md` rule 6 records the rule ("negative IO assertions must not
      depend on DAC permissions").
- [x] **P2-1 — A2A push targets must be public.** `a2a/push.rs` gained
      `PushTargets`, built on the existing `agent_core::seams::web::is_public_url`
      (loopback / private / link-local / `.local` / `.internal` / single-label),
      plus an explicit `A2A_PUSH_ALLOW_HOSTS` list (`host` or `host:port`, IPv6 as
      `::1` or `[::1]`) for on-prem deployments. The gate runs at registration
      (`tasks/pushNotification/set`, `message/send`, `message/stream` → `-32602`)
      **and** again inside `HttpPushNotifier::notify`, before any socket opens;
      `A2aConfig::push_targets` carries the deployment list, `main.rs` reads the
      env var and `warn!`s when it is non-empty. Tests: default-deny for
      `127.0.0.1` / `169.254.169.254` / `10.0.0.1` / `[::1]` / `localhost` /
      `intranet`, allow-list admission (host, host:port, IPv6), blank and
      hostless entries ignored, the delivery test opts `127.0.0.1` in explicitly,
      and `tests/e2e_http.rs` asserts `-32602` over a real socket for both an
      internal `set` and an internal `message/send` configuration. Documented in
      `requirements.md §12`, ADR-0028 §9, `docs/followups/agenthub-a2a.md` and
      both READMEs, including the residual risk (the check is string-based, no
      DNS rebinding protection — the same trade-off as the web seam).
- [x] **P2-2 — publishing is asserted, not assumed.** `publish-maven.yml` now
      ends with a poll of `repo1.maven.org/.../com/ariacompute/agent/<version>/`
      for the `.pom`, `.aar`, `-sources.jar` and `-javadoc.jar` (40 × 30 s, then
      `::error::` pointing at the Central Portal deployment report);
      `publish-pypi.yml` polls `pypi.org/pypi/ariacompute-agent/<version>/json`
      and requires both a wheel and an sdist. The step exists because Central
      Portal validates and releases **asynchronously**: the Gradle upload exits 0
      either way, which is how eight green runs shipped nothing after 1.10.0.
      Both scripts were run locally: `ARIA_VERSION=1.10.0` → exit 0,
      `ARIA_VERSION=1.13.9` → exit 1 (`repo1.maven.org` still answers 404 for
      1.11.x–1.13.x); PyPI: `1.13.3` → exit 0, `1.13.9` → exit 1.
- [x] **P3-1 / P3-2 / P3-4 — the drift is now a failing test.** New
      `tests/conventions.rs` (an `agent-tests` target, so it stays outside the
      coverage report) derives both sides from the files: every crate whose
      manifest says `publish = false` must be named in `requirements.md §6`;
      every `SeamKey::ALL` key (and the stated key count) must appear in §1; every
      `IGNORE=` entry of `scripts/coverage.sh` needs a row in `docs/coverage.md`.
      Each was verified to fail when the document is mutated. §1 now lists all 54
      keys in declaration order (`requirements.md §1`), §6 gains
      `aria-agent-a2a`/`aria-agent-rsi`, `docs/coverage.md` gains
      `store/governance.rs` and `egress-proxy/src/main.rs`, and `AGENTS.md` no
      longer enumerates either list — it points at `SeamKey::ALL` and
      `docs/coverage.md` instead.
- [x] **P3-3 — one default.** `task.md`'s milestone-19 line said
      `RsiConfig` defaulted to `enabled = false`; it now says `true` (ledger and
      diagnosis on, only the paid real re-run off), matching
      `core/src/seams/rsi.rs`, `main.rs` (`AGENT_RSI_ENABLED`, default true),
      `requirements.md §11` and the same file's other milestone entry.
- [x] **P3-5 — no reserved-but-unreachable codes.** `-32003 push_not_supported`
      and `-32009 unsupported_operation` were never returned by any path (and
      `-32009` means `unauthenticated` in agenthub, so the number was actively
      misleading); both constants and their `code_name` arms are gone, the
      protocol test row set matches, and the release notes now say
      `-32001`…`-32008` in `releasenotes.md` / `_cn` / `_emoji`.
- [x] Gate: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets
      -- -D warnings` and `cargo test --workspace` are green on this tree; both
      workflow files parse (`python3 -c 'import yaml…'`) and every `run:` block
      passes `bash -n`. `./scripts/coverage.sh` reports
      **37296/37296 included lines (100.00%)**, 13 closing-delimiter artifacts,
      no opt-outs.

## v7 review fixes (F1–F5)

Following `agent-completeness-assessment-v7.md` (HEAD `13e9f8c`). The report's
only P1/P2 pair: the SSRF gate that v6 introduced could be spelled around, and the
`web` provider still followed redirects after checking just the first URL. No new
feature; every item below turns a prose promise into a failing test.

- [x] **F1 — the gate decides on what a host denotes, not how it is spelled.**
      `aria-agent-core/src/seams/web.rs` now normalises before it judges:
      `IpAddr::V6` is folded through `to_ipv4()` (covers `::ffff:a.b.c.d` **and**
      `::a.b.c.d`; `::1` becomes `0.0.0.1` and stays refused by the existing
      first-octet rule), a hostname goes through a new `legacy_ipv4()` parser that
      reproduces `inet_aton` (1–4 parts, decimal / `0x` hex / leading-zero octal,
      last part filling the remaining bytes), the trailing root dot is dropped
      before any suffix or address test, a `[...]` literal must parse as IPv6, and
      a `%` (zone id / percent-escaped host) is refused. The old
      `starts_with("0x") || starts_with("0")` heuristic is replaced by a stronger
      rule — the last label must contain a letter — so a numeric tail can never
      fall through to the "it is a domain" branch (and `0.example.com` is no longer
      wrongly refused). `a2a/push.rs` is untouched: it already calls the same
      function, so both the push and the `web` paths gained the fix at once; the
      `A2A_PUSH_ALLOW_HOSTS` path still short-circuits in `permits()`.
      Tests: `internal_targets_are_rejected` now locks the attack-surface table
      (`[::ffff:127.0.0.1]`, `[::ffff:169.254.169.254]`, `[::ffff:10.0.0.1]`,
      `[::127.0.0.1]`, `127.1`, `10.1`, `127.0.0.1.`, `localhost.`,
      `printer.local.`, `2130706433`, `0177.0.0.1`, `[example.com]`,
      `[...%25eth0]`, `http://./`, `ex%61mple.com`),
      `public_urls_are_allowed` keeps the positive controls (`example.com.`,
      `93.184.216.34.`, `1.1.1.1`, `[::ffff:8.8.8.8]`), and
      `legacy_ipv4_normalises_inet_aton_spellings` pins the parser both ways
      (`127.1`→127.0.0.1, `0x7f.1`, `0177.0.0.1`, `1.2.65535`→1.2.255.255,
      `2130706433`, and `1.2.3.4.5` / `1.2.65536` / `256.0.0.1` / `1..2` / `0x` /
      `-1.2.3.4` → `None`).
      End-to-end check (temporary probe under `crates/aria-agent-cloud/tests/`,
      run then deleted — `git status` clean): a real `TcpListener` on
      `127.0.0.1:<port>` received **no connection** for
      `http://[::ffff:127.0.0.1]:<port>/hook`, `http://[::1]:…`, `http://127.1:…`,
      `http://127.0.0.1.:…`, `http://10.1:…` and `http://127.0.0.1:…`; every one
      failed in `PushTargets::validate` with `must be a public address`, and
      `PushTargets::from_csv("127.1")` still admits exactly `127.1`.
- [x] **F2 — every redirect hop is re-checked (the user chose this over
      `Policy::none()`).** `aria-agent-tools/src/web.rs` replaces
      `Policy::limited(5)` with `Policy::custom` driven by a pure
      `hop_decision(taken, target)`: budget spent → `Stop`, public target →
      `Follow`, anything else → `Refuse` with a `NonPublicRedirect` error naming
      the URL (reqwest wraps it, and the existing `fetch`/`search` mapping hands
      the reason to the model). Tests (need the feature):
      `redirects_are_rechecked_on_every_hop` (all three arms, plus
      "budget first, target second") and
      `non_public_redirect_error_names_the_target`.
      The feature was previously **never compiled** in CI (`web` is off by
      default and no job passed it), so this fix adds
      `cargo clippy -p aria-agent-tools --all-targets --features web -- -D warnings`
      + `cargo test -p aria-agent-tools --features web` to the `test` job and a
      matching `just test-web` recipe. Result: 63 passed.
- [x] **F3 — the SSRF allow-list is now in the shipped template.** `.env.example`
      gained `A2A_PUSH_ALLOW_HOSTS=` plus its contract (comma-separated
      `host` / `host:port`, empty = public only, checked at registration and
      before every POST, logged at boot); both READMEs gained the matching
      environment-table row. `tests/conventions.rs` gained
      `every_a2a_env_var_is_documented`: it scans `crates/**/*.rs` for
      `env::var("A2A_…)` literals (currently four; `a2a/pg.rs`'s `A2A_DB` is a
      test mutex and is not matched) and requires an actual `NAME=` assignment
      line in `.env.example` plus a `` `NAME` `` row in each README. Verified by
      deleting the assignment: the test fails with
      "has no `A2A_PUSH_ALLOW_HOSTS=` line in .env.example".
- [x] **F4 — the only two places that count ADRs are now tested.** Both badges
      say `docs-25_ADRs` (the directory holds 25: 0002–0028 minus
      0001/0005/0006), and both indexes gained 0014–0018 (plugin capability
      seams, session event stream, tool pipeline & approvals, sub-agents/teams/
      schedule, codex removal) in numbered order, Chinese mirrored line for line.
      `tests/conventions.rs` gained `readme_badge_matches_the_adr_directory`
      (badge number == `docs/adr/*.md` count) and
      `every_adr_is_indexed_and_no_link_is_dead` (every file linked from both
      READMEs, and every `./docs/adr/*.md` link resolves). Both were verified the
      same way as the v6 sentinels: deleting the 0018 row fails the index test
      ("does not index `0018-codex-removal.md`"), setting the badge back to 22
      fails with "badge says `docs-22_ADRs` but docs/adr holds 25 files"; both
      mutations were reverted.
- [x] **F5 — the audit wording matches the implementation.** `AGENTS.md` rule 5
      said "key whitelist"; `governance/audit.rs` is a keyword **blocklist**
      (default allow, `authorization` / `api_key` / `apikey` / `token` / `secret`
      / `password` / `credential` / `cookie` → `[redacted]`) applied before the
      file write and before the in-memory ring. ADR-0021 already documented that
      behaviour, so only the rule was wrong; it now says blocklist and spells out
      that audit metadata is for decisions and counters, not raw user content.
      Implementation untouched, no test (no behaviour change).
- [x] Docs synced with the behaviour: `requirements.md §12` (normalisation before
      the address rules + "every hop is re-checked"), `docs/adr/0028-a2a-server.md
      §9` (same), `docs/adr/0016-…` (`web_fetch` re-runs the gate per hop, at most
      5), both READMEs' A2A push paragraph, and `docs/coverage.md`.
- [x] Gate on this tree: `cargo fmt --all -- --check`,
      `cargo clippy --workspace --all-targets --locked -- -D warnings` (0
      warnings), `cargo test --workspace --locked` (**1399 passed / 0 failed /
      0 ignored**, 43 binaries; v6 was 1395 — the three conventions tests plus
      one seam test), `cargo test -p agent-tests --test e2e_http` **22/22** in
      open mode and again with `AGENT_CLOUD_API_KEY`, `cargo test -p
      aria-agent-dsh --test stdio` **6/6**, `just test-web` **63/63**.
      `./scripts/coverage.sh`: lines measured **37395/37408 (99.97%)**, **13**
      closing-delimiter artifacts (same set and per-file split as before —
      five `a2a/`, four `rsi/`, two `governance/proxy.rs`, one
      `core/seams/tools.rs`, one `dsh/sandbox.rs`), included lines
      **37395/37395 (100.00%)**, **0** `LCOV_EXCL_LINE` opt-outs.
      The gate caught three genuinely uncovered early returns on the first run
      (`%`-bearing host, a host that is only dots, and a non-last `inet_aton`
      part above 255); tests were added instead of excluding the lines.
- Residual, still true after this round: the gate is string-level (no DNS), so
  DNS rebinding and NAT64 (`64:ff9b::/96`) remain out of scope; multicast
  (`224/4`, `ff00::/8`) and `240/4` are not in the deny table (unchanged, not
  reachable as an internal data plane); a public redirect target can still proxy
  to an internal service, the same boundary the push path has always had.

## v8 review fixes (N1–N6 / §8 1–6)

Following `agent-completeness-assessment-v8.md` (HEAD `4e4cb43`). All six items of
§8 are in: the gate now decides on the address a name **resolves to**, the refusal
reason reaches the model, the `web_*` family actually ships, the coverage gate
measures the feature-gated half, the toolchain is pinned, and the gate's boundary
is a documented contract instead of prose.

- [x] **1 / N1 — the gate also decides on the resolved address.**
      New `agent_core::seams::dns_guard` (feature `dns-guard`, optional `reqwest`):
      `PublicResolver` implements `reqwest::dns::Resolve`, so the answer it returns
      **is** the address hyper dials — no second lookup, no rebinding window.
      `filter` keeps only `is_public_ip` answers and errors (naming the host) when
      every answer is internal; `allowing(pred)` keeps `A2A_PUSH_ALLOW_HOSTS`
      working (the predicate sees the host, the port stays `validate`'s business).
      Both clients (A2A push, `HttpWeb`) install it and call `no_proxy()`: an
      `HTTP(S)_PROXY` would resolve the name itself and put the target past the
      check — the first run of the new end-to-end test proved exactly that (the
      local proxy answered 502 instead of the gate refusing).
      Tests: 10 in `dns_guard` (mixed answers / allow-listed name / all-internal /
      empty / resolve ok / lookup error / refused answer / allow-listed resolution /
      system lookup via a literal / `allowing`), the `HttpWeb` suite, and
      `a2a_tests::a_public_name_that_resolves_to_loopback_is_refused_before_the_socket`
      (injected `Lookup`, no DNS and no socket).
- [x] **2 / N2 — the refusal reason reaches the model.** `tools/web.rs` maps every
      `reqwest` error through one `describe_error` (appends the `source()` chain);
      `a2a/push.rs` does the same for `push_last`. The regression test drives a
      real 302 → `http://127.0.0.1:9/secret` through the production redirect policy
      and asserts both "non-public" and the target are in the message the model
      sees. The old test only checked `NonPublicRedirect::to_string()` — the shape
      reqwest never printed.
- [x] **3 / N3 — `web_*` ships.** `aria-agent-cloud` gains
      `[features] default = ["web"] / web = ["aria-agent-tools/web"]`,
      `build_agent_inner` registers `with_http_web()`, and the Dockerfile plus
      `release.yml` pass `--features web` explicitly. No egress is opened: the
      governed policy is deny-by-default, and
      `api_tests::cloud_builds_agents_with_the_web_family` asserts `web_fetch` is
      offered **and** denied before any request. The new sentinel
      `tests/conventions.rs::the_cloud_binary_ships_the_web_tool_family` keeps
      manifest / assembly / image build in sync.
      Trust decision, stated: the native harness model can now *see* `web_fetch`;
      reaching a host still needs an egress allowlist entry, and `web_search` still
      needs `ARIA_WEB_SEARCH_URL`.
- [x] **4 / N4 — coverage measures the feature-gated half.** `scripts/coverage.sh`
      runs two passes (`--workspace`, then `-p aria-agent-tools --features web`)
      through the same checker; `lcov-web.info` lands next to `lcov.info`
      (gitignored, uploaded by the CI job). To reach 100% on `http_web` the provider
      got injectable seams instead of exclusions: `HttpWeb` carries the gate as a
      value (`#[cfg(test)] for_tests` uses a permissive one — a literal IP never
      reaches the resolver), the client build is injectable (`HttpWeb::build`, the
      same shape as `HttpPushNotifier::build`), and `hop_decision` takes the gate so
      Follow / Stop / Refuse are all reachable over a loopback chain. The last
      three misses were the two `ClientBuilder::build` mappings and the cloud
      wiring: a closure rustfmt gives its own line is a zero-count region even
      though the statement ran, so both moved into named helpers (`client_error`,
      `config_error`) with a unit test on the message. The feature suite grew
      63 → 78 tests; no new `IGNORE`, no `LCOV_EXCL_LINE`.
- [x] **5 / N6 — toolchain pinned.** `rust-toolchain.toml`
      (`channel = "stable"`, deliberately without `components` so jobs that do not
      need clippy/llvm-tools do not break) and a hard `cargo-llvm-cov >= 0.9.0`
      check with an actionable message in `scripts/coverage.sh` (Rust 1.100 moved
      artifacts out of `target/debug/deps`).
- [x] **6 / N5 — the gate's boundary is a contract.** `requirements.md` §12 and
      `docs/adr/0028-a2a-server.md` §9 now spell out what is covered (spelling and
      resolution) and what is not (NAT64 `64:ff9b::/96`, 6to4 `2002::/16`,
      IPv4-translated `::ffff:0:0/96`, multicast `ff00::/8` / `224/4`, `240/4`,
      `192.0.0.8`, `198.18.0.0/15`). `documented_boundary_terrain_is_allowed` pins
      the allowed list, so changing either side turns the build red.

Gate on this tree: `cargo fmt --all -- --check` clean;
`cargo clippy --workspace --all-targets -- -D warnings` 0 warnings;
`cargo test --workspace` **1438 passed / 0 failed / 0 ignored** (43 binaries; v7
was 1399); `cargo test -p aria-agent-tools --features web` **78 passed**;
`cargo test -p agent-tests --test e2e_http` **22/22**;
`cargo test -p aria-agent-dsh --test stdio` **6/6**;
`cargo build -p aria-agent-cloud --locked --features web` OK.
`./scripts/coverage.sh` both passes green: pass 1 `lines measured
38042/38055 (99.97%)`, **13** closing-delimiter artifacts, `lines included
38042/38042 (100.00%)`; pass 2 (`-p aria-agent-tools --features web`)
`2325/2325 (100.00%)`; **0** `LCOV_EXCL_LINE` opt-outs.

## v9 review fixes (F1–F8)

Following `agent-completeness-assessment-v9.md` (HEAD `8a6651e`). Eight items, all
taken: the shipped `web_*` family is no longer offered where it cannot work, the
egress knobs reached the template through a broader sentinel, the coverage gate
reports the package that owns the `dns-guard` module, `--all-features` is green
and gated, the proxy bypass and the search-endpoint requirement are on the
operator surface, the seam contract names both halves of the gate, and
`browser_navigate` refuses non-public targets.

- [x] **1 / F1 — `web_*` only when egress can serve it.** `app.rs` gains
      `web_family_is_servable(&EgressPolicy)`: `deny_all` → not registered,
      `allowlist` → needs at least one entry, `denylist` → registered. The
      condition reads `governance.policy_store().snapshot()` (the *resolved*
      policy, so `AGENT_EGRESS_MODE/_ALLOW/_DENY` count), and the branch is a
      synchronous method with no untestable error closure. Tests: four unit cases
      on the helper plus a rewritten
      `api_tests::cloud_builds_agents_with_the_web_family` covering deny-all
      (absent), allowlist (present, non-public refused before any socket, public
      host not on the allowlist denied), and denylist (present).
- [x] **2 / F2 — operator knobs are in the template.** `.env.example` gains
      `AGENT_EGRESS_MODE` / `AGENT_EGRESS_ALLOW` / `AGENT_EGRESS_DENY` and a
      browser section with `ARIACOMPUTE_BROWSER_ENGINE`; both READMEs gain
      `AGENT_ALLOW_UNENFORCED_EGRESS` and `ARIACOMPUTE_BROWSER_ENGINE` rows. The
      sentinel is now
      `tests/conventions.rs::every_deployment_env_var_is_documented`: it scans
      `env::var("…")` (as before) plus the governance `get("AGENT_…")`
      indirection that made the three egress knobs invisible to the old
      `A2A_*`-only rule, and it covers a documented prefix set (deployment
      prefixes only — test seams and OS variables are excluded by construction).
      Verified by temporarily renaming a template line: the sentinel fails, then
      passes again after restoration.
- [x] **3 / F3 — the feature pass is workspace-wide.** `scripts/coverage.sh`'s
      second pass is now `cargo llvm-cov --workspace --features
      aria-agent-tools/web`: enabling the feature and *reporting* a package are
      different things, so a `-p aria-agent-tools` pass compiled
      `aria-agent-core/dns-guard` without reporting it. Selecting the workspace
      keeps the owning package in `lcov-web.info` (122 source files; `dns_guard.rs`
      now has 160 `DA:` records, all covered). A single-package `-p
      aria-agent-core --features dns-guard`
      pass was tried first and **rejected**: core's own tests leave ~124 lines in
      the package uncovered (other crates' tests reach them), so it fails the
      100% gate. The comment, `docs/coverage.md`, `AGENTS.md`, `justfile` and the
      CI upload note state that reasoning.
- [x] **4 / F4 — `--all-features` is green and gated.** `terminal.rs`'s
      `without_the_pty_feature_every_call_is_unsupported` now carries
      `#[cfg(not(feature = "pty"))]` (it asserts the `Unsupported` shape, which
      only exists with the feature off). `just check` and the Linux `test` CI job
      run `cargo test --workspace --all-features`.
- [x] **5 / F5 — `no_proxy()` on the operator surface.** `.env.example`'s web
      section and the paragraph under both README environment tables say the web
      provider and A2A push **ignore `HTTP(S)_PROXY`** on purpose (a proxy would
      resolve the name and move the target past the gate), so a deployment behind
      an egress proxy must allow those direct connections.
- [x] **6 / F6 — the search endpoint must be public.** `ARIA_WEB_SEARCH_URL`'s
      template comment and both README rows state it must be publicly reachable:
      `web_search` applies the same public-target gate (spelling and resolved
      address) and does not bypass the egress allowlist.
- [x] **7 / F7 — the seam contract names both halves.** `tools/src/web.rs`'s module
      documentation now spells out spelling vs. resolution, the `dns-guard`
      requirement, `no_proxy()`, and that `WebToolHandler` alone judges only the
      spelling; `WebSeam::fetch` in `core/seams/web.rs` says the same.
- [x] **8 / F8 — `browser_navigate` runs the public-target gate.**
      `BrowserSandbox::navigate` rejects a non-public spelling with
      `InvalidParam("refusing to navigate to a non-public URL: …")` **before** the
      container is spawned; the tool description says "public http(s) URL". A new
      integration test asserts the refusal, that the sandbox double's `spawn` was
      never called, and that the handler surfaces `ERROR:`; the existing
      `https://example.com` / `https://acme.test` success paths still pass. The
      resolution half stays the container's (governed sandbox network) — documented
      honestly in `requirements.md` §4, ADR-0012 and ADR-0016 rather than claimed
      as equivalent to `HttpWeb`. The other half of F8 (the family is listed even
      when `sandbox_provider != "browser"`) is closed by item 9.
- [x] **9 / F8 follow-up — the browser family is servable on every provider.**
      `build_agent_inner_with` now builds the `BrowserSandbox` (and its
      `BrowserToolHandler`) **before** the provider `match`, which only picks the
      shell backend, and always seeds `handlers` with it. The browser container
      keeps coming from Docker (the provider matrix never described it), the
      `browser` value stays valid for compatibility, and the `browser_*` names in
      the table always have an owner — the ADR-0016 §4 exception is gone.
      Test: `api_tests::every_sandbox_provider_gets_a_servable_browser_family`
      builds docker/kata/cube/browser runs, asserts `browser_navigate` is offered
      **and** owned by a handler, and that a loopback target is still refused by
      the F8 gate before any container is ensured.
- [x] **Release notes** — `releasenotes.md` / `releasenotes_cn.md` /
      `releasenotes_emoji.md` gain one top section covering this arc (the gate on
      the resolved address, `web_*` only when a fetch can succeed, `browser_*` on
      every provider, `--all-features` in the gate and the two-pass coverage
      run), with the measured numbers from the gate block below.

Gate on this tree: `cargo fmt --all -- --check` clean;
`cargo clippy --workspace --all-targets -- -D warnings` 0 warnings;
`cargo clippy --workspace --all-targets --all-features -- -D warnings` 0 warnings;
`cargo test --workspace` **1441 passed / 0 failed / 0 ignored** (v8 was 1438);
`cargo test --workspace --all-features` **1442 passed / 0 failed** (green since
F4 — it was 1 failed before);
`cargo test -p aria-agent-tools --features web` **78 passed**;
`cargo test -p aria-agent-core --features dns-guard` **322 passed**;
`cargo test -p agent-tests --test e2e_http` **22/22**;
`cargo test -p aria-agent-dsh --test stdio` **6/6**.
`./scripts/coverage.sh` two passes green: pass 1 (workspace, default features)
`lines measured 38069/38082 (99.97%)`, **13** closing-delimiter artifacts,
`lines included 38069/38069 (100.00%)`; pass 2 (workspace with
`aria-agent-tools/web` on) the same `38069/38082` / **13** / `38069/38069
(100.00%)`, and `lcov-web.info` reports **122** source files including
`crates/aria-agent-core/src/seams/dns_guard.rs` (1 `SF:` record, 160 `DA:`
records, all covered) — the F3 blind spot is closed; **0** `LCOV_EXCL_LINE`
opt-outs.

## v10 review fixes (F1–F6)

Following `agent-completeness-assessment-v10.md` (HEAD `4ffc8e3`). Six findings,
all taken. The browser tool family stays available on every sandbox provider;
the resolution half of its public-target gate moves into the control plane, and
the tenant governance store becomes authoritative for `web_*`.

- [x] **1 / F1 — resolution half in the control plane.** `aria-agent-browser`
      now enables `aria-agent-core/dns-guard`. `BrowserSandbox` carries an
      injectable `Lookup`; `ensure_public_resolution` resolves the host and asks
      `PublicResolver::public_only().filter` before the container is spawned.
      Tests cover public / private / mixed answers, lookup failure, literals,
      malformed URLs and the default resolver (`localhost`), and assert zero
      spawns on refusal.
- [x] **2 / F2 — gate navigation events, not one tool.** `docker/runner.mjs`
      re-checks the page's actual URL after every op, refuses a non-public page,
      and returns `data.url` for every success. `BrowserSandbox::op` re-checks
      that URL in Rust (so `evaluate` / `click` / `fill` / `extract` are covered),
      and `evaluate` rejects obvious location / `window.open` writes. Images
      must be rebuilt from `docker/` for the runner half to be active; older
      images omit `url` and stay compatible with the control-plane checks.
      *(v11 F2: "older images stay compatible" was the hole — a stale image
      silently skipped the re-check. v11 adds the `protocol` handshake and
      refuses such an image instead; see the v11 section below.)*
- [x] **3 / F3 — servability asks about hosts.** `web_family_is_servable` now
      requires a public-spelling allowlist entry (wildcard base included)
      instead of counting entries. Cases for `localhost`, `127.0.0.1`, private
      ranges and `*.localhost` join the existing four.
- [x] **4 / F4 — the env sentinel sees constants.** `tests/conventions.rs`
      reads `env::var("…")`, the governance `get("AGENT_…")` reader and
      `*_ENV` string constants, so `ARIA_WEB_SEARCH_URL` is protected. The
      helper has a unit test and an A/B check: deleting the template line makes
      the sentinel fail on that exact name; the file is restored byte-for-byte.
- [x] **5 / F5 — tenant policy seeding.** `PolicyStore::seed` installs a policy
      verbatim, keeping its revision. `AppState` carries the tenant
      governance store; `build_agent` seeds from it before deciding the `web_*`
      family. A runtime `deny_all` therefore removes the family on the next
      agent. `AGENT_EGRESS_*` now only bootstrap a tenant with no stored row.
      *(v11 F1: the bootstrap fallback was **not** implemented here — v10 seeded
      `deny_all` over the env policy for every tenant without a row. See the v11
      section below.)*
- [x] **6 / F6 — FFI docs match the client.** ADR-0013 §4 and the three FFI
      paragraphs in `task.md` describe the thin HTTP client, with no embedded
      runtime or SDK-side tool family; a conventions test pins the manifest's
      lack of runtime dependencies and the absence of the stale function names
      in both docs.

Doc sync: `requirements.md` §4/§12, both READMEs, ADR-0012 §9, ADR-0016,
ADR-0025, `AGENTS.md` rules 5b/12 and the testing notes.

Gate on this tree: `cargo fmt --all -- --check` clean;
`cargo clippy --workspace --all-targets -- -D warnings` and the `--all-features`
variant both 0 warnings; `cargo test --workspace` **1455 passed / 0 failed**
(v9 was 1441); `cargo test --workspace --all-features` **1456 passed / 0
failed**. `./scripts/coverage.sh` two passes green: both
`lines measured 38256/38269 (99.97%)`, **13** closing-delimiter artifacts,
`lines included 38256/38256 (100.00%)`, **0** `LCOV_EXCL_LINE` opt-outs.
`cargo build -p ariacompute-agent` + `cargo run -p aria-agent-ffigen` regenerate
Swift/Kotlin with **0** binding diffs — the FFI surface is unchanged.

## v11 review fixes (F1–F5)

Following `agent-completeness-assessment-v11.md` (HEAD `3511da3`). The v10
findings all held up, but two halves stayed open: the env egress path was dead
(F1) and the browser re-check lived outside the deliverable (F2/F3). Doc sync
(F4 of the *assessment's* list) and the `evaluate` boundary (F5) close the rest.
Image **building** in CI stays out of scope by request — the protocol handshake
is what makes a stale image loud instead of silent.

- [x] **1 / F1 — the env bootstrap path is real.** `GovernanceStore` gains
      `stored_policy()` (`None` = no row; `policy()` keeps returning `deny_all`
      for a row-less tenant). `build_agent` seeds **only** when a row exists, so
      a tenant with no row keeps the `AGENT_EGRESS_*` policy; the startup log
      names the source (`tenant_store` / `env_bootstrap`).
      `/internal/egress/policy` applies the same fallback through
      `InternalEgressState::bootstrap`, computed with the *same* env reader
      (`GovernanceConfig::from_env_reader`, new) instead of a second scan of the
      process environment; an invalid override fails closed to `deny_all`.
      End-to-end guard:
      `an_env_bootstrap_policy_serves_the_web_family_without_a_stored_row`.
- [x] **2 / F2 — the runner proves its protocol.** `RUNNER_PROTOCOL_MIN = 1`,
      `BrowserOp::Version`, `BrowserResponse::protocol`,
      `BrowserError::Protocol`. `BrowserSandbox::spawn_browser` runs the `version`
      handshake **before the first op** and destroys the container on refusal;
      `execute` re-checks every response. A Playwright success without `data.url`
      is now a protocol violation (`if let Some(url)` no longer skips the
      re-check); native engines stay exempt. `docker/runner.mjs` was rewritten as
      real ESM — it used `require` in a `.mjs` file and could not start under
      `node` at all — and answers `{"op":"version"}` without loading a browser.
      `runNative` no longer builds a shell string from a model-supplied URL
      (`execFileSync` argv; `nativeArgs` is unit-tested).
- [x] **3 / F3 — one address rule.** `docker/address-rules.json` is the only
      runtime source (CIDR denies mirroring `is_public_ip`, plus a
      `fold_ipv4_mapped` that reproduces `Ipv6Addr::to_ipv4`); the runner uses
      `net.BlockList` and implements no address logic. One corpus
      (`docker/address-corpus.json`) is asserted from both sides:
      `tests/runner_rules.rs` (Rust, table ⟺ `is_public_ip`, plus a per-CIDR
      "must not cover public space" check and "every Dockerfile ships the table")
      and `docker/runner.test.mjs`. The 7 divergences in the assessment go to 0;
      alignment follows ADR-0028 §9's recorded terrain.
- [x] **4 / F5 (assessment) — the coverage description was stale.**
      `requirements.md` §9.1 says the second pass is workspace-wide with
      `--features aria-agent-tools/web`, matching `scripts/coverage.sh` and
      `docs/coverage.md`.
- [x] **5 / F4 (assessment) — `browser_evaluate`'s lexical guard is named for
      what it is.** ADR-0012 gains "Runner protocol", "One address rule" and
      "The `evaluate` backstop is an early failure, not a boundary"; the
      `contains_navigation_write` doc comment points there and says not to grow
      the list expecting a boundary.

Doc sync: ADR-0012, ADR-0025, `requirements.md` §4/§9.1, both READMEs,
`AGENTS.md` rules 5b/6/12 and the command list, `justfile`, `ci.yml`
(new `browser-runner` job, no image build), `docs/coverage.md` (new numbers).

Gate on this tree: `cargo fmt --all -- --check` clean;
`cargo clippy --workspace --all-targets -- -D warnings` and the `--all-features`
variant both 0 warnings; `cargo test --workspace` **1473 passed / 0 failed**
(v11 as assessed was 1455); `cargo test --workspace --all-features` **1474
passed / 0 failed**; `cargo test -p agent-tests --test e2e_http` **22 / 22**;
`node --test crates/aria-agent-browser/docker/runner.test.mjs` **11 / 11**.
`./scripts/coverage.sh` two passes green: both
`lines measured 38412/38425 (99.97%)`, **13** closing-delimiter artifacts,
`lines included 38412/38412 (100.00%)`, **0** `LCOV_EXCL_LINE` opt-outs.

## Post-v11: ETXTBSY in the fake-runtime tests

CI (`cargo test (ubuntu-latest)`) failed once in
`closing_kills_a_wedged_runtime_and_the_handshake_times_out` with
`cannot start DeepSeek Harness …: Text file busy (os error 26)`. The transport
was not at fault: `execve` refuses while *any* process holds the target open for
writing, and these fakes are written and executed by the same test. Cargo runs
one binary's tests in parallel, so a sibling's `fork` landing between the write
and its close hands the (close-on-exec) descriptor to a child that keeps it
until its own `execve` — the parent then sees the script as open-for-write. A
three-thread probe (a write+exec loop beside two `/bin/true` spawn loops)
reproduces it in fewer than 40 iterations.

`dsh/tests/stdio.rs` and `ariacompute-agent/src/memory.rs` now take one
process-wide mutex across write-then-spawn (`FIXTURE_LOCK` / `FAKE_BIN_LOCK`).
That removes the window instead of retrying into it; AGENTS.md rule 6 records
the convention. Test-only change — the counts stay 1473 / 1474, the stdio binary
ran green 40 times in a row at `--test-threads=8`, and `thinking_proxy.rs` needs
no lock (its one child-spawning test has no sibling that forks). Coverage reads
**38415/38415 (100.00%)** of 38428 measured lines — the three new lock
statements in `memory.rs` are instrumented too — with the same 13
closing-delimiter artifacts and 0 opt-outs.

## Post-v11: crates.io resolution after the v1.14.0 version bump

The `crates.io ariacompute-agent` job failed before compiling anything:
`publish-cargo.yml` bumps `workspace.package.version` and the version
requirements of the published path deps to the tag, but `aria-agent-a2a` is
`publish = false` and still carried `version = "0.1.0"` in
`[workspace.dependencies]`. `aria-agent-cloud` (also unpublished, but still in
the resolved workspace) therefore asked for `^0.1.0` while the local path crate
had become `1.14.0`. Reproduced on a detached worktree with the workflow's own
injection script and `cargo metadata`.

Fix: `aria-agent-a2a` is now a path-only workspace dep — unpublished deps never
need a registry requirement. `requirements.md §6` records the invariant, and
`tests/conventions.rs` gains two guards: versioned path deps must stay inside
the published closure, and the workflow's injection list must equal that
closure (plus a reader test for path-only vs. versioned vs. registry-only deps).
A future unpublished crate with a stale `version` now fails the conventions
test instead of the release job.

Verified: `cargo fmt --all -- --check` clean; `cargo test --workspace` **1475
passed / 0 failed** (44 suites; +2 for the new guards), with `cargo test -p
agent-tests --test conventions` **11/11**; on a clean worktree with `VERSION=1.14.0` injected by
the workflow script, `cargo metadata` resolves and the exact CI
`cargo check -p aria-agent-sandbox -p aria-agent-plugin -p aria-agent-core -p
aria-agent-tools -p aria-agent-memo -p aria-agent-browser -p ariacompute-agent`
finishes with no errors.

## Post-v1.14.0: Maven Central gate reports the deployment state

Run #53 (`v1.14.0`) failed its final 40 × 30 s `repo1.maven.org` poll with four
404s while the Gradle upload step was green. vanniktech 0.30.0's
`publishAndReleaseToMavenCentral` uploads a Central Portal bundle with
`publishingType=AUTOMATIC` and does not wait for validation; the old step could
not distinguish "Portal rejected the bundle" from "CDN still syncing", and its
20-minute budget sat at the low end of the documented 10–30 minute sync window.

`scripts/check_maven_central.py` now finds the deployment by namespace + purl
through the Portal API, prints the Portal's `errors` and exits immediately on
`FAILED`, then waits for `PUBLISHED` before polling repo1 for
pom/aar/sources/javadoc for up to 30 minutes. Credentials are read from
`SONATYPE_USERNAME` / `SONATYPE_PASSWORD` (never printed), and the helper is
wired into `publish-maven.yml`, `ci.yml` and `just maven-gate-test`.

Verified locally: `python3 -m unittest discover -s tests -p
'test_maven_central.py'` **6/6** (PUBLISHED → CDN files, FAILED with validation
errors, deployment missing, CDN timeout, HTTP 401 without token leakage, missing
credentials). The first CI run on Python 3.14 then exposed that
`urllib.request.urlopen`'s second positional argument is `data`, not `timeout`;
both call sites now pass `timeout=` by keyword and the injected fake opener is
keyword-only, so a positional timeout fails in the offline suite. The 1.14.0
deployment itself still needs to be read in the Portal
report; if it was rejected, drop it and publish a new patch tag — Central
versions are immutable.

## Intranet / air-gapped dsh deployment

Goal: run the default `dsh` harness on a host without public internet, in both
`DSH_SANDBOX=1` and `DSH_SANDBOX=0` modes, without changing public defaults.
Plan: `docs/intranet-deployment.md` (canonical), requirements §13.

1. **Trust chain.** `DshConfig.ca_cert` reads `DSH_CA_CERT`; `validate()` rejects
   a non-file; host mode exports `NODE_EXTRA_CA_CERTS` at the original path,
   sandbox mode at `<DSH_SANDBOX_ROOT>/ca.pem`. `sandbox::ca_bundle_tar` packages
   the single `ca.pem` (mode 0644) and `prepare()` uploads it after `mkdir`.
   `thinking_proxy::start_with_ca` / `start_on_with_ca` add the bundle's roots to
   `reqwest` above `webpki-roots`; an empty PEM list is a `CoreError::Config`.
   `main.rs` checks the file at boot and passes it to the filter.
   `crates/aria-agent-dsh/tests/fixtures/test-ca.pem` is a throwaway self-signed
   CA used by the tests (no key material is shipped for a real deployment).
2. **Offline image.** `Dockerfile` gained `DSH_BASE_IMAGE`, `DSH_OFFLINE`,
   `PIP_TRUSTED_HOST`, `PIP_CERT`; the sandbox and cloud runtime stages install
   from `vendor/dsh-wheels` with `--no-index`, and skip apt when offline.
   `Dockerfile.sandbox-base` provides the apt-only base. `just` recipes:
   `sandbox-base-image`, `sandbox-image-offline`, `offline-wheels`,
   `offline-bundle`, `offline-verify`, `offline-load`, `dsh-install-offline`.
3. **Bundle.** `scripts/offline_bundle.py` implements `wheels`, `install-dsh`,
   `extract-runtime`, `collect`, `verify`, `load`; `tests/test_offline_bundle.py`
   covers 17 normal/failure paths with an injected runner, plus a static guard on
   the Dockerfile's offline arguments. `--platform` is repeatable because pip
   does not expand `manylinux_2_28` into older tags, and `--python-version` must
   match the sandbox image's 3.11 (the host closure is a separate directory).
   CI's `sdk` job now runs the suite.
4. **Egress hint.** `dsh_sandbox::gateway_egress_warning` returns a message only
   for sandboxed + filter-disabled + `Enforcement::Network` + uncovered host;
   the harness factory logs it.

Verified locally:
`cargo test -p aria-agent-dsh --lib` **139 passed**;
`cargo test -p aria-agent-cloud --lib` **333 passed**;
`python3 -m unittest discover -s tests -p 'test_offline_bundle.py'` **17/17**;
`./scripts/coverage.sh` **100.00%** included lines (38746/38746).
The air-gapped build (`--network=none --build-arg DSH_OFFLINE=1` from the
pre-built base) succeeded, as did the online mirror path (`just sandbox-image`),
and `dsh --version` inside the image prints `0.2.2-rc.2`. A real `collect` of
the two dsh images → `verify` → `load` restored a deliberately deleted
`aria-dsh-sandbox-base`. `install-dsh` (host Python closure) and
`extract-runtime` both ran `dsh --version` with an explicit `DSH_HOME`. The
default 7-image `collect` still needs the remaining images pulled on a connected
host; the unit tests only fake that command.

## Release publishes container images

`release.yml` previously attached binaries only, so a release shipped no
deployable image. Added `images` (matrix: four images × `amd64` / `arm64` on
native runners) and `images-merge`, both after `build`:

| Image | Dockerfile | Target |
|---|---|---|
| `ariacompute/agent-cloud` | `Dockerfile` | default final stage |
| `ariacompute/agent-dsh-sandbox` | `Dockerfile` | `sandbox` |
| `ariacompute/agent-dsh-sandbox-base` | `Dockerfile.sandbox-base` | default |
| `ariacompute/agent-egress-proxy` | `crates/aria-agent-egress-proxy/Dockerfile` | default |

The same `ariacompute/agent-*` names are used by DockerHub/Quay/GHCR, the local
build recipes (`just sandbox-image`, `sandbox-base-image`,
`egress-proxy-image`), `docker-compose.yml`, the Rust defaults
(`DSH_SANDBOX_IMAGE` in `aria-agent-cloud`'s `dsh_sandbox`) and
`offline_bundle.py`'s default set, so a pulled image needs no rename; only the
egress sidecar keeps its `:local` tag.

Each row builds with `APT_MIRROR=` / `PIP_INDEX_URL=` (runners reach
deb.debian.org and pypi.org), a `type=gha` cache scoped per image+arch, and OCI
labels from the tag checkout, then pushes `<tag>-<arch>` to DockerHub, Quay.io
and GHCR. `images-merge` runs `buildx imagetools create` per registry to publish
`<tag>` and `latest` as one multi-arch manifest. No step is
`continue-on-error`, and `images` needs `build`, so a failing test never
publishes. Docs updated: `README.md` / `README_cn.md`, `docs/intranet-deployment.md`
path B (pull instead of build), `.env.example`, `requirements.md` §6 / §13 and
`AGENTS.md`.

Verified locally: the workflow parses (`python3 -c "import yaml; ..."`), the
four `file`/`target` pairs match the Dockerfiles, and the merge loop plus the
tag guard were run against a fake `docker` (three registries, correct refs,
empty tag exits 1). This host has no `docker buildx` (legacy builder only), so
the manifest merge and the `type=gha` cache can only be exercised in CI;
`ubuntu-24.04-arm`, the three registry credentials and pre-created Quay repos
are workflow prerequisites.

The egress image would have failed on the first release:
`crates/aria-agent-egress-proxy/Dockerfile` copied a hand-picked crate list
that predates `aria-agent-a2a` / `aria-agent-rsi`, and cargo refuses to load
the workspace without every member manifest (`cargo metadata` exit 101 on the
old list, 0 after adding the two `COPY` lines). Added both, plus a
`tests/conventions.rs` guard (`the_egress_image_copies_every_workspace_member`)
that derives the members from `Cargo.toml` and requires a matching
`COPY <member> <member>`, so the next new crate cannot silently break the image.
`cargo test -p agent-tests --test conventions` **12 passed**; `cargo fmt --all
-- --check` clean.

The `ariacompute/agent-*` rename covers the published names and everything that
builds or references them locally: the `just` image recipes, `docker-compose.yml`
defaults, the cloud's `DEFAULT_IMAGE`, the dsh/sandbox test literals,
`offline_bundle.py`'s default set and the docs. Only the egress sidecar keeps a
`:local` tag, so pulling `:latest` for it needs one `docker tag`. Two guards pin
the contract: `tests/conventions.rs`
(`the_image_names_are_the_published_agent_names`) ties the four names across
`release.yml` (both matrices), compose, `justfile`, `.env.example` and
`offline_bundle.py` — including the cloud's `DEFAULT_IMAGE` — and rejects the old
unprefixed references; `tests/test_offline_bundle.py`
(`test_default_images_are_the_published_agent_images`) asserts the agent entries
of `DEFAULT_IMAGES` and that third-party images keep their upstream names.
Verified: `cargo test --workspace` **1490 passed**; `cargo clippy --workspace
--all-targets -- -D warnings`; `cargo fmt --all -- --check`; `./scripts/coverage.sh`
**100.00%** included lines (38763/38763); `python3 -m unittest discover -s tests
-p 'test_offline_bundle.py'` **18/18**; `docker compose config` expands to the
new names and `just -n` prints them for the three image recipes.

## E2E hardening (outbound A2A push)

- [x] Push delivery was only proven in-process: `a2a_tests.rs` drives the router
      through `tower::oneshot`, so a `200` was recorded by a wiremock expectation
      but no delivery had ever crossed the real socket the notifier's client
      uses. `tests/e2e_http.rs` now starts a real loopback HTTP receiver, builds
      `HttpPushNotifier::with_targets(PushTargets::from_csv("<receiver host:port>"))`
      and injects it (plus the same allow-list as `A2aConfig::push_targets`) into
      the harness. Only that authority is allow-listed; every other internal
      target is still refused at registration, which the existing `-32602`
      assertions continue to pin.
- [x] New scenarios (22 → 24): a settled `message/send` task is posted to the
      receiver with the bearer token from `pushNotification.token`, and the body
      carries the same `taskId` / `contextId` / `state: completed` / `config.url`
      the caller registered; a receiver that answers `503` is hit exactly
      `MAX_ATTEMPTS` (= 2) times and `tasks/get` still reports `completed`, so a
      failed delivery is recorded and never rolled back into the task.
- [x] The delivery happens in the executor task just after the terminal frame,
      so `message/send` may answer first: the log is polled with a bounded wait
      for the effect instead of assuming one `sleep` was enough.
- [x] Verified: `cargo test -p agent-tests --test e2e_http` **24/24** in both
      modes (with and without `AGENT_CLOUD_API_KEY`); `cargo test --workspace`
      **1492 passed / 0 failed**; `cargo fmt --all -- --check`; `cargo clippy
      --workspace --all-targets -- -D warnings`; `./scripts/coverage.sh`
      **100.00%** included lines (38763/38763).

## v13 assessment fixes (F1 / F2 / F3 / F4 / F6 / F7)

F5 (a prerelease overwriting `:latest` and an RC reaching Maven Central) is out of
scope for this round.

**F1 — the six browser images had no publisher.** `BrowserCatalog::builtin()`
named `ghcr.io/ariacompute/browser-*`, which existed only as a `docker build`
comment in `Dockerfile.playwright`: a default deployment offered the `browser_*`
family and then failed to pull. All six defaults are now
`ariacompute/agent-browser-<kind>:latest`; `release.yml`'s `images` matrix grew
from four rows to ten (each row now carries `context` / `file` / `target` /
`build_args`, the Playwright variants differ only by `ENGINE=`), and
`images-merge` became an `include:` matrix with a `tag` field — empty for the four
service images (release tag + `latest`), `latest` for the six browser images. The
browser rows build from `crates/aria-agent-browser/docker`, the only context their
Dockerfiles need (`runner.mjs` + `address-rules.json`). Per-arch tags keep the
release tag either way, so an image stays traceable. `Dockerfile.servo` /
`Dockerfile.gosub` now install `nodejs` (the container is always driven as
`node /runner/runner.mjs`) and say in the header that they **do not build the
engine**: the handshake succeeds and `navigate` / `extract` report the missing
binary until a deployment layers one in. Guard:
`tests/conventions.rs::the_browser_images_are_published_agent_names` derives the
six defaults from the catalog and asserts each `images` row's `file` / `context` /
`ENGINE`, the existence of the Dockerfile, the merge row's `tag: latest`, and that
`engine.rs` no longer contains `ghcr.io/ariacompute/browser-`.
`the_image_names_are_the_published_agent_names` keeps pinning the four service
names, now through the row reader instead of string search.
Verified: the workflow parses (`yaml.safe_load`, 10 build rows / 10 merge rows),
the Playwright base manifest lists `amd64` + `arm64`, and `docker -f` resolves a
Dockerfile path relative to the working directory (checked with a scratch build
whose file lies inside its context). This host has no `buildx`, so no browser
image was actually built here; the per-arch manifests and the `type=gha` cache
remain CI-only, and every repository must pre-exist (Quay does not auto-create —
ten per registry, documented in the workflow header).

**F2 — `DSH_CA_CERT` was only parsed inside the filter's TLS client.** With
`DSH_THINKING_FILTER=disable` (what the intranet guide recommends so dsh dials the
gateway itself) an empty, DER or prose bundle passed the `is_file()` boot check
and failed on turn one. `thinking_proxy::parse_ca_bundle` is now shared and
`validate_ca_bundle` is called from `cloud/src/main.rs` at boot and from
`DshConfig::validate`; the read error names the path and the OS error. Tests:
empty / DER / prose are rejected with `DSH_CA_CERT` in the message
(`a_bundle_with_no_pem_certificate_is_rejected_before_the_handshake`),
`a_ca_bundle_is_validated_without_building_a_client` covers the shared entry
point, and the host-mode test now uses the real `tests/fixtures/test-ca.pem`.

**F3 — the coverage figure quoted in `docs/coverage.md` had drifted.** Refreshed
from a real `./scripts/coverage.sh`: **38812/38825 measured (99.97%)**, the same
**13** closing-delimiter artifacts in the same files, **38812/38812 included
(100.00%)** in both passes.

**F4 — the offline base and the sandbox stage could drift.** `Dockerfile.sandbox-base`
is built once on a connected host and then reused with `DSH_OFFLINE=1`, which
skips apt entirely; a package added to one list only fails at the air-gapped site.
`the_offline_base_and_the_sandbox_stage_install_the_same_packages` derives both
apt lists and asserts they are equal, plus that the base's `FROM` is exactly the
`DSH_BASE_IMAGE` default; `the_apt_reader_keeps_only_real_package_names` pins the
reader (it has to stop at `&& rm -rf …` and `fi`). Negative control: adding `jq`
to the base alone made the guard fail with its own message.

**F6 — the Maven gate could not tell "not published" from "could not look".**
`GET /deployments` is not part of Sonatype's published Publisher API, and every
failure was reported as a missing deployment. `find_deployment` now counts
successful scans: no scan at all raises "deployment listing is unavailable … this
is not the same as 'no deployment for this version'" quoting the last error, a
successful listing without our purl quotes up to five observed purls/paths, and a
match prints which half matched (`purl` or `path`). The duplicate success print in
`run` is gone. `test_maven_central.py` **9/9** including the three new cases.

**F7 — the Postgres store's first policy row was r1.** `GET` reports the virtual
`deny_all` at r1, so `PATCH expected_revision=1` hit zero rows and answered 409
while the in-memory store accepted it as the first write (r2). `create_policy`
inserts at revision 2 with `ON CONFLICT DO NOTHING`; a guarded write for `Some(1)`
that updates nothing falls back to it; the conflict text now says `expected none
(create-only)` or `r<n>`. Both backends share the arithmetic described in
`GovernanceStore::replace_policy`. Verified: the new in-memory test
`patch_is_the_first_write_for_a_tenant_without_a_row`, and against
`pgvector/pgvector:pg16` (serial) `store::governance` **7/7** (including the new
first-row test) and `agent-tests --test e2e_http` **24/24**.

Verified in total: `cargo fmt --all -- --check` clean; `cargo clippy --workspace
--all-targets -- -D warnings` and the same with `--all-features`;
`cargo test --workspace` **1500 passed / 0 failed / 0 ignored**;
`cargo test --workspace --all-features` **1501 / 0 / 0**; `cargo test -p
agent-tests --test conventions` **17 passed**; `./scripts/coverage.sh`
**100.00%** included lines (38812/38812); `python3 -m unittest discover -s tests
-p 'test_maven_central.py'` **9/9** and `-p 'test_offline_bundle.py'` **18/18**;
`node --test crates/aria-agent-browser/docker/runner.test.mjs` **11 pass**. Docs
updated in the same round: `README.md` / `README_cn.md` (published browser images,
`DSH_CA_CERT` content check), `requirements.md` §6 / §13, `AGENTS.md`,
`docs/intranet-deployment.md` (pull list, known limits, boot-time PEM) and
`.env.example`.

## Post-v1.15.0 fix: the cloud image did not copy `migrations/`

The `Image agent-cloud` job failed at `cargo build -p aria-agent-cloud --release
--features web` in every arch:

```
error: couldn't read `crates/aria-agent-cloud/src/store/../../../../migrations/0006_scheduled_jobs.sql`: No such file or directory
```

`store/pg.rs` embeds `0006_scheduled_jobs.sql`, `0007_agent_teams.sql`,
`0008_session_titles.sql` and `0010_a2a_tasks.sql` with `include_str!` so a
Postgres boot creates the orchestration tables it implements. `include_str!` is
resolved by rustc at **compile** time, but the builder stage copied only
`Cargo.toml` / `Cargo.lock` / `crates` / `tests`. Every local and CI `cargo test`
passed because the files are in git; only the image's partial context lacked
them, which is why no earlier gate saw it.

`Dockerfile` now adds `COPY migrations ./migrations`, and `tests/conventions.rs`
gains `the_cloud_image_copies_every_compile_time_file`: it walks every `.rs` under
`crates/`, extracts each `include_str!` / `include_bytes!` literal, resolves it
against that file's directory (collapsing `.` / `..`), asserts the target is a
real file, and requires a `COPY <top> ./<top>` for its top-level directory.
`include_targets` / `normalize` are pinned in the same test, so the reader cannot
quietly stop seeing the macros. Negative control: deleting the new line makes the
guard fail with the source file, the literal, the missing `COPY` and the
`couldn't read` failure mode.

Verified locally: `cargo test -p agent-tests --test conventions` **19 passed**;
`cargo clippy -p agent-tests --all-targets -- -D warnings`; `cargo fmt --all --
--check` clean. The image itself was not rebuilt here (a full release compile);
the guard covers the failure mode and the pipeline job is the end-to-end check.
Docs updated: `requirements.md` §6 and `AGENTS.md`.

## v14 assessment fixes (F4 / F5)

Reference: `agent-completeness-assessment-v14.md` §6.

**F4 — a create-only policy write could silently replace the tenant's egress
policy.** `MemoryGovernanceStore::replace_policy` treated
`expected_revision: None` as "ignore the guard": it read the row (or the virtual
`deny_all` at r1) and wrote `revision + 1`, while `PgGovernanceStore` ran
`ON CONFLICT DO NOTHING` and answered `409`. The in-memory store now resolves the
stored row first: with a row present and no expected revision it returns
`policy revision conflict: expected none (create-only), current rN` **without
writing**; with no row it still creates r2, so `GET` → `PATCH` against the
virtual r1 still works. The `GovernanceStore` trait doc and the PG module doc now
state the same contract. Tests: new
`a_create_only_write_never_overwrites_an_existing_row` (the row stays at r2 with
its allowlist after the 409), `patch_is_the_first_write_for_a_tenant_without_a_row`
still pins the r1 bootstrap, and
`governance_policy_revisions_and_scopes_over_a_real_socket` adds the HTTP 409 +
unchanged r3 assertions. Two api tests that did a second create-only write now
send the revision they just read.

**F5 — servo and gosub removed (feature and images).** Both images carried the
runner and its address table but never built the engine binary, so their
`navigate` / `extract` could only fail; the catalog still advertised six engines.
The removal is complete rather than a "bring your own engine" label:

- `BrowserKind` has four variants (obscura, chromium, camoufox, lightpanda);
  `parse("servo")` / `parse("gosub")` are `None`, and an env default naming them
  falls back to Chromium through the existing unknown-value path.
- `BrowserKind::is_playwright()` and `BrowserSpec::playwright_based` are gone
  (all four are Playwright-driven), and `BrowserSandbox` no longer exempts
  "native" results from `data.url` — a success without it is a protocol
  violation for every engine.
- `runner.mjs` lost the `node:child_process` import, `nativeArgs` / `runNative`
  and the servo/gosub branch; a removed name takes the Playwright path and
  degrades to "playwright is not installed".
- `Dockerfile.servo` / `Dockerfile.gosub` are deleted; `release.yml` builds eight
  images (four service + four browser) instead of ten.
  `the_browser_images_are_published_agent_names` now pins the four catalog rows
  against both release matrices.
- Docs and env tables (`README*`, `requirements.md`, `AGENTS.md`, ADR-0012,
  `.env.example`, `docs/intranet-deployment.md`, `docs/sandbox-dsh-feasibility.md`)
  describe four engines and note the removal.

**Release notes** — `releasenotes.md` / `releasenotes_cn.md` /
`releasenotes_emoji.md` gain one top section covering both findings (the 409 on an
unguarded create-only write, the two removed engines, 10 → 8 images, the single
`data.url` contract, and the breaking enum/`playwright_based` removal). No earlier
section carried a stale "six engines" or servo/gosub claim, so nothing was
rewritten.

Verified: `cargo fmt --all -- --check`; `cargo clippy --workspace --all-targets
-- -D warnings` and the same with `--all-features`; `cargo test --workspace`
**1501 passed / 0 failed / 0 ignored**; `cargo test --workspace --all-features`
**1502 / 0 / 0**; `cargo test -p agent-tests --test conventions` **19 passed**;
`cargo test -p agent-tests --test e2e_http` **24/24**; `node --test
crates/aria-agent-browser/docker/runner.test.mjs` **10/10**; `./scripts/coverage.sh`
**38791/38804 measured, 38791/38791 included (100.00%)**, 13 closing-delimiter
artifacts, both passes exit 0. PG-gated `store::governance` cases skip
without `DATABASE_URL`; the PG SQL was not touched.

API note: dropping the two enum variants, `is_playwright()` and the
`playwright_based` field is a breaking change for downstream code that matched
them; the four remaining engines keep their names, images and env overrides.

## M49 — 本机生产化 compose 部署配置

- `.env` 填好沙箱过滤器（`0.0.0.0:8787` / `http://172.17.0.1:8787`）、`DOCKER_GID=108`、
  `AGENT_EGRESS_MODE=denylist`、凭据目录与主密钥、`A2A_DEFAULT_AGENT=agent-dsh` /
  `A2A_PUBLIC_URL=http://localhost:3000`、`AGENT_RSI_SKILLS_DIR=/app/.aria/skills` 与
  `ARIA_WEB_SEARCH_URL="https://search.scaff.dev/api/search?q={query}&num={limit}"`
  （公网免密钥，`web_search` 可用；留空即关闭）。`.env.example` 同步了全部非密钥取值，
  密钥保持占位符。
- `HttpWeb::search` 同时接受顶层 `{title,url,snippet}` 数组与 `{"results":[...]}`
  包装（Scaff 的默认格式）；`web.rs` 补了两种正常形状，以及非 JSON、缺 `results`、
  `results` 非数组、hit 缺字段的异常用例。
- `Dockerfile` 预建并 chown `/app/.aria/skills` 与 `/app/.aria/credentials`；
  `docker-compose.yml` 增加 `~/.ariacompute/skills:/app/.aria/skills` 宿主挂卷、
  `credentials:/app/.aria/credentials` 命名卷和 `8787:8787` 发布。宿主目录用 root 容器
  chown 到 `10001:10001`，先前误用的 `./.aria/skills` 已移除。
- `README.md` / `README_cn.md` 的部署章节新增生产化步骤（宿主目录准备、`.env` 取值、
  构建、验证与 egress 虚拟基线说明）；`requirements.md` 追加 §14 记录契约。随后按用户
  要求把 `A2A_DEFAULT_AGENT` 从 `agent` 改为 `agent-dsh`，并把 `ensure_schema` 的预置
  id 从 `agent-demo` 一并改为 `agent-dsh`（显示名仍为 `Agent Demo`），两份 README、
  `requirements.md` 与 `AGENTS.md` 规则 10 已同步。

Verified: `docker compose config --quiet` 通过且插值正确；`docker build ... -t
ariacompute/agent-cloud .` 曾退出码 0，镜像内 `aria` 属于 GID 108 的 `docker` 组、
两个目录 owner 为 `10001:10001`；`docker compose up -d` 后 cloud / postgres healthy，
日志出现 `thinking filter proxy enabled` 与 `a2a: default agent agent="agent-dsh"`；
`/healthz` 200，`/v1/governance/status` 为 `credentials_configured: true`，A2A 卡片
URL 为 `http://localhost:3000/a2a`；容器内写入的 skills 探针在宿主可见且容器重启后仍在；
`select count(*) from egress_policies` 为 0（env 策略生效）；`cargo test -p
agent-tests --test conventions` **21 passed / 0 failed**。

`agent-dsh` 的最终收敛：`.env` / `.env.example`、两份 README、`requirements.md` §14、
`AGENTS.md` 规则 10 与 `store/pg.rs` 的 seed 均为 `agent-dsh`；库内原有 `agent-demo`
以事务改名，相关 `runs` / `agent_sessions` / `a2a_tasks` 的 `agent_id` 同步更新（实际均
0 行），库里只剩 `agent-dsh|Agent Demo`。`GET /v1/agents/agent-dsh` 200，
`GET /v1/agents/agent-demo` 404；`/.well-known/agent-card.json` 返回
`url: http://localhost:3000/a2a`。`nginx` 的 compose 健康状态一度显示 unhealthy，
但 `http://localhost/healthz` 与卡片路由实测均为 200。

本次全量 `docker build` 在 pip 下载 `files.pythonhosted.org` 时超时失败（PyPI 网络抖动），
不是代码错误；Rust builder 阶段已成功产出含 `agent-dsh` seed 的二进制（镜像层
`a4106631...`）。该二进制被提取并覆盖进原有可用镜像，commit 为
`ariacompute/agent-cloud:latest`（`b2ffb8e5eadd`），随后 `--force-recreate cloud`
使新 env 与二进制同时生效。未做一次干净的端到端全量重建。

## M50 — A2A 卡片名称与描述跟随默认 agent

`A2A_DEFAULT_AGENT=agent-dsh` 之前对外发布的是 `Agent Demo`，因为卡片取的是预置
agent 行的显示名。现在 `ensure_schema` 把预置显示名改为 `Agent DSH`，并新增一条
幂等 UPDATE，把旧库里仍为 `Agent Demo` 的 `agent-dsh` 行收敛为 `Agent DSH`；运维
通过 API 自定义过的名称不受影响。卡片名称仍取 `A2A_DEFAULT_AGENT` 选中 agent 的
显示名，描述仍由 `build_card` 自动拼成 `{name} (A2A agent)`，因此
`/.well-known/agent-card.json` 返回 `Agent DSH` / `Agent DSH (A2A agent)`。

`store/pg.rs` 增加 DB-gated 用例：先把 seed 行写回 `Agent Demo`，再跑
`ensure_schema`，断言收敛为 `Agent DSH`。`AGENTS.md` 规则 10、`requirements.md`
§2、两份 README 的 Default agent 段、`.env` / `.env.example` 的 A2A 注释与
`releasenotes_emoji.md` 已同步。

Verified: `cargo fmt --all -- --check`、`cargo clippy -p aria-agent-cloud
--all-targets -- -D warnings`、`cargo test --workspace` 全绿（aria-agent-cloud lib
337 passed；conventions 21 passed）；新增 DB 用例连接本地 compose Postgres
**1 passed**，库内为 `agent-dsh|Agent DSH`，运行中的
`GET /.well-known/agent-card.json` 返回
`name: Agent DSH`、`description: Agent DSH (A2A agent)`、`url:
http://localhost:3000/a2a`。

## M51 — 本机 compose 栈的完整 E2E 验证

`AGENT_EGRESS_ENFORCEMENT=proxy` 时，`docker-compose.yml` 仍把
`AGENT_EGRESS_NETWORK` 默认成 `aria-egress`，dsh 沙箱因此去挂一个只有 `network`
模式才会创建的网络，真实 turn 以
`sandbox spawn failed: network aria-egress not found` 返回 500。现在该默认值为空：
proxy 模式保持默认 bridge，`network` 模式必须在 `.env` / shell 显式设置
`AGENT_EGRESS_NETWORK`（两份 README 的 network 示例已补上这一行）。

Verified against the running compose stack（`.env` 的 proxy 模式）:

- `DATABASE_URL=…@172.18.0.2:5432/agent ARIA_E2E_DOCKER=1 just e2e` —
  **24 passed / 0 failed**（含 Postgres 双 router 与真实 Docker 工具执行）。
- `just --dotenv-path .env dsh-sandbox-e2e` — **1 passed**（真实沙箱 initialize 握手）。
- `DSH_BIN=$PWD/.venv-dsh/bin/dsh just --dotenv-path .env dsh-e2e` —
  **3 passed**（两轮真实 dsh，含过滤代理）。
- `bash scripts/test-api.sh --base-url http://localhost:3000` —
  **TOTAL 38 / PASS 38 / FAIL 0 / SKIP 0**。

宿主跑 `cargo test` 时不要整份 source `.env`：`AGENT_CREDENTIALS_DIR` /
`AGENT_RSI_SKILLS_DIR` 指向容器内 `/app/.aria/*`，会以
`Permission denied (os error 13)` 让 12 个用例失败；只注入 `DATABASE_URL` 与
`ARIA_E2E_DOCKER` 即可。测试创建的 smoke 会话及其 turns / items / memory 行已清理。

额外用实时 API 发起真实 turn，确认 `aria-sandbox-*` 内出现
`deepseek-harness-sdk-runtime` 进程且 `/aria/session` 已挂载；同一轮要求 dsh 调用
shell 工具时被拒绝——沙箱镜像没有 `bwrap`，`workspace-write` 后端不可用，而
`danger-full-access` 需要审批通道。该限制属于 dsh 的内层工具隔离，不在 HTTP E2E
覆盖范围内；要执行工具需给 `agent-dsh-sandbox` 增加 bwrap 或配置审批。

## M52 — 容器内工具执行：bwrap 与审批通道的取舍

M51 记下的现象是「沙箱镜像没有 `bwrap`，`workspace-write` 后端不可用；`danger-full-access`
需要审批通道」，于是默认部署能对话、却跑不了任何会写盘的工具。本轮把两个候选方案判到底：

- **方案 A（镜像装 bubblewrap）不是"装一个包"**：本机实测（Docker 29.1.3 / WSL2
  6.18.33.2），Docker **默认 seccomp 直接拒绝创建 user namespace**——`unshare -U` 在
  `cap_drop=ALL` 与默认 caps 下都是 `EPERM`，只有 `--cap-add SYS_ADMIN` 或
  `--security-opt seccomp=unconfined` 才成立；宿主 `bwrap` 权限是 `0755`（非 setuid），
  所以 `no-new-privileges` 帮不上忙，只能走非特权 userns。把宿主 bwrap 借进镜像实测：
  默认 seccomp 下 `bwrap: No permissions to create new namespace`；
  `seccomp=unconfined` + `cap_drop=ALL` + `no-new-privileges` 下
  `--ro-bind / / --dev /dev --proc /proc` 成功。即 A 的真实代价是「用容器级 seccomp 放宽
  换容器内路径边界」，而 DooD 下自定义 profile 必须落在 daemon 宿主上，控制面带不进去。
- **方案 B（把 `danger-full-access` 变成显式部署选择）**：容器本来就是边界（ADR-0027），
  `cap_drop=ALL` / `no-new-privileges` / 默认 seccomp / 非 root / 每会话命名卷全部不变；
  A2A 的审批通道（`PausingHitl` + `tasks/resume` 的 `metadata.decision`）已在代码里，
  `PermissionPreset::FullAccess.auto_approves_mutation()` 也不再走审批往返。

采用 B（`docs/adr/0029-in-container-tool-execution.md`）。改动：

- `app.rs` 新增 `permission_preset_from_env` / `deployment_preset_from`（纯函数；显式
  `AGENT_PERMISSION_PRESET` 优先，`DSH_PERMISSION_MODE` 作为 dsh 作用域别名，未知拼写返回
  错误并让 boot 失败），`agent_config` 使用该值；`main.rs` 在 boot 校验、打印实际生效的预设，
  `danger_full_access` 时按 harness 告警（`DSH_SANDBOX=0` 再补一条）。默认仍是
  `workspace_write`。
- **真正让工具跑起来的是审批通道，不是权限档字符串**：实测 dsh 0.2.3a3 不接受客户端设置的会话
  模式——`permissionMode` 在 `initialize` 与 `session/prompt` 都被忽略，`session/resume` 对
  尚不存在的会话直接返回 `session "…" not found`。它自己以 `workspace-write` 运行，遇到没有
  后端的写调用时**向宿主请求把这一次升级到 `danger-full-access`**。所以 dsh 池现在只在预设为
  `danger_full_access` 时安装 `AutoAllow`，其余一律 `DenyAll`；A2A 侧仍由 `PausingHitl` 走真人。
- **同时修掉 dsh 的线格式漂移**（M51 的“no approval channel”真因）：`initialize` 的
  `approval_requests` 应为 `approvalRequests`（snake_case 被静默忽略）；`approval/request`
  参数是 `{sessionId, toolName, callId, reason}`（我们只认 `tool`），回答是
  `{"outcome":"allowed-once"|"rejected"|"cancelled"}`（我们是 `{"decision":…}`）。
  两个方向收敛到 `aria_agent_dsh::approval::{approval_params, approval_result}`，池桥与 A2A
  桥共用一份；`Unavailable` 仍以 JSON-RPC error 返回原因，永不落到 allow。

顺带修掉一个「文档说生效、代码里被覆盖」的旋钮：`DSH_PERMISSION_MODE` 一直被
`DshConfig::for_session` 读入、随后被 `.with_permission_mode(dsh_permission_mode(preset))`
覆盖，README / `.env.example` 却按生效描述。

Verified（本机 compose 栈的 Postgres + 真 Docker + 真网关；为不改动运行中的镜像，用同一份源码在
宿主跑 `target/debug/aria-agent serve --port 3010`，`DSH_SANDBOX=1`、真沙箱镜像、真卷）：

- `AGENT_PERMISSION_PRESET=danger_full_access`：真实 turn 里 dsh 先以 `workspace-write` 被拒，
  随后发出 `approval/request`（`toolName: "bash"`），宿主 `allowed-once`，命令执行成功——
  `docker exec aria-sandbox-… ls -l /aria/session/cwd/.dsh-final-ok` 显示文件由 uid 10001 创建。
- 默认 `workspace_write`：同一 prompt 下发 `approval/request` 得到拒绝，容器内**没有**标记文件，
  模型如实回报“未执行”。即“默认行为不变”成立。
- `cargo test --workspace` 全绿；`cargo test -p agent-tests --test conventions` 21 passed；
  `cargo fmt --all -- --check` 与 `cargo clippy -p aria-agent-cloud --all-targets -- -D warnings`
  通过。验证用的会话经 `DELETE /v1/agents/sessions/{id}` 删除，`aria-sandbox-*` 容器与
  `aria-dsh-admin-sess_*` 卷已清理。

已知遗留（已在 M53 修掉）：`ask_user_question` 的线格式同样漂移。

## M53 — 用户提问的线格式（同一类漂移）

M52 记下「等真实 payload 再改」。本轮从镜像里的 SDK 取到权威定义，不是猜的：
`/opt/dsh/lib/python3.11/site-packages/deepseek_harness/models.py`（`UserQuestionRequest` /
`UserQuestionAnswer`）与 `client.py`（按方法名分发、校验、回包）。

- **方法名错了**：`ask_user_question` 是模型调用的**工具名**，运行时发给宿主的 JSON-RPC 方法是
  `user-question/ask`。我们按工具名注册，于是每个提问在 dispatch 层就变成
  `-32601 method not found`，根本到不了桥。
- **还差一个握手开关**：改完方法名后真机仍然报 `no user-questions answerer accepted the request`，
  且把 `aria_agent_dsh` 开到 debug 后 dispatch 日志是**空的**——运行时压根没发请求。原因在
  `client.py:181`：SDK 只有在装了提问回调时才发
  `initialize {capabilities: {"userQuestions": true}}`。没有这个能力位，dsh 保留自己的应答器并
  在本地直接报错。`initialize_params` 现在同时发 `approvalRequests` 与
  `capabilities.userQuestions`。
- **参数是批次**：`{requestId, sessionId, questions: [{id, question, options?}]}`；每个 question
  至少要有字符串 `id` 与 `question`（SDK 自己也这样校验，不满足回 `-32602`）。
- **回包是每问一项**：`{"answers": [{"id", "selected": [...], "custom"?}]}`，每个原始 id 恰好
  一次；或 `{"cancelled": true}` 表示用户主动放弃。空 `answers` 不是批准。

改动：`aria-agent-dsh/src/approval.rs` 新增 `UserQuestion` / `user_question_params` /
`question_answer` / `answer_questions`，池桥与 A2A 桥（`PausingHitl`）共用这一份；seam 仍是
单问接口，所以一个批次按顺序逐问调用，任何一问失败就整体返回 JSON-RPC error
（`-32002`，`CODE_QUESTION_UNAVAILABLE`），绝不返回半份答案——dsh 要求每个 id 恰好一项。
选项标签接受裸字符串，或对象里的 `label` / `value` / `text`（dsh 原样转发工具自己的 options）；
回答命中标签进 `selected`，否则进 `custom`。

效果：云端仍装 `NoQuestions`，所以没有提问通道的部署继续失败即拒绝（默认行为不变）；但 A2A
任务现在真的会停在 `input-required`，`tasks/resume` 带回的答案会按 dsh 的形状交回运行时。

实测（宿主二进制 + 真沙箱镜像 + 真网关，`RUST_LOG=info,aria_agent_dsh=debug`）：

- 强制提问的 turn 里日志出现
  `dsh server request method=user-question/ask`，紧跟
  `dsh request refused method=user-question/ask code=-32002 user question unavailable: no user-question provider is configured (headless run)`
  （`SeamError::Unavailable` 的 `Display` 自带 `capability unavailable:` 前缀，故障转移时再套一层会读成
  「unavailable: capability unavailable」；现在只对 `Unavailable` 取内部 reason，其余变体统一
  `user question failed: …`，两者都是 `-32002`）。
  即请求确实发自运行时、并被我们的桥按新形状解析（未加能力位时这里**什么都没有**）。
- A2A：`message/send` 返回 `status.state = input-required`，`status.message` 就是问题原文；
  `tasks/resume {id, metadata:{answer:"staging"}}` 后任务转 `working → completed`，最终产物里
  模型说「The user answered "staging"」——说明我们回的
  `{"answers":[{id, selected: [], custom: "staging"}]}` 被运行时接受并交回模型。

Verified：`cargo test -p aria-agent-dsh --lib` 149 passed；`cargo test -p aria-agent-cloud --lib`
（真 Postgres）341 passed；`cargo test --workspace` 全绿；`cargo fmt --all -- --check` 与
`cargo clippy -p aria-agent-cloud -p aria-agent-dsh --all-targets -- -D warnings` 通过；
`scripts/coverage.sh` 两趟均 `lines included: 39143/39143 (100.00%)`。另外用镜像里的 SDK 本体
校验了两个方向：`UserQuestionRequest.model_validate` 接受
`{requestId, sessionId, questions:[{id, question, options}]}`，`UserQuestionAnswer.model_validate`
接受 `{"answers":[{id, selected}]}` 与 `{"answers":[{id, selected: [], custom}]}`，
所以形状不是照文档猜的，而是能被 dsh 自己的模型解析。

顺带修掉 `store/pg_rsi.rs` 的 `reports_are_tenant_scoped_and_decode_their_findings` 不收尾的
问题：它每次运行都插入一行**同一 fixture 时间戳**的报告且不删除，累积到 10 行以上后
`list_reports(&admin, 10)` 就取不到刚插入的那行（本机实测第 12 行开始红）。现在按同文件
`corrupt_findings_are_a_config_error` 的写法在末尾删掉自己那一行。

## M54 — compose 里 nginx 的健康检查

`agent-nginx-1` 长期 `unhealthy`，但 `wget http://127.0.0.1/healthz` 在容器内返回 `ok`、宿主访问
`localhost:80/healthz` 也是 200。原因是 `docker-compose.yml` 的探针写成
`http://localhost/healthz`：容器内 `localhost` 解析为 `::1`，而 nginx 只监听 IPv4，alpine 的
`wget` 又没有 curl 那种 Happy Eyeballs 回退，于是永远 `Connection refused`（failing streak 37）。
改成 `http://127.0.0.1/healthz` 并注明原因。cloud 的探针用 `curl http://localhost:3000/healthz`，
能自动回退到 IPv4，未动。

Verified：`docker compose config --quiet` 通过；`docker compose up -d nginx` 后
`State.Health.Status = healthy`、`FailingStreak = 0`、最近一次探针输出 `ok`。

## M55 — Maven 闸门把「还没解析」当成「没有 deployment」

`v1.18.0` 的 `publish-maven.yml` 三次重跑都是同一句：`No Central Portal deployment for
pkg:maven/com.ariacompute/agent@1.18.0 after 10 attempts`，而 listing 里能看到的是
`1.17.0` / `1.16.0` / `1.15.1`。查插件源码（vanniktech 0.30.0 的
`SonatypeRepositoryBuildService` + `central-portal`）确认了两件事：

1. bundle 的 upload 不在任务里，而在 **build 结束时的 build service** 里（`close()` 执行
   `Close` + `ReleaseAfterClose`，失败才走 `Drop`），所以 Gradle 绿只代表 bundle 被接收；
2. 刚上传的 deployment 在 Portal 验证解析 bundle 之前**没有 components**，而
   `GET /deployments`（不在 Sonatype 公开 Publisher API 里）只暴露 components——
   闸门按 purl/path 匹配，正好在这段时间里全盲。

于是三次「成功上传」都成了「找不到 deployment」；release 本身是否成功反而没人说清。
（登记 3 次 attempt、每次 `Publish to Maven Central` 都是 14–17s 绿色，说明 build service 的
upload 确实发生了；90s 后 listing 里仍只有 `1.17.0` 及以下，即三次上传的 deployment 都还没有
被解析出 components。）
修法是给发现加第二条腿并把手里的结论降级：

- `POST /api/v1/publisher/status?id=` 是**文档化**端点，返回 `purls`；发现失败时对新
  `--candidate-count`（默认 5）个 deployment 逐个问一次，`purls` 里带上本版本即认定为它
  （purl 比较去掉 `?type=aar` 这类 qualifier，path 比较去掉 `./` 前缀）。
- **repo1 才是判据**。listing 读不到、或读到了但没有本版本的 components，都只打
  `::warning::` 并附上看到的 purls / paths / 最近 deployment 的状态，然后继续 repo1 轮询；
  「`GET /deployments` 没找到」不再等于「没发布」。发现窗口 30×10s（验证要时间），
  已被 pin 的场景用 `--deployment-id` 直接指定。
- repo1 超时的报错改成可操作的那种：版本不可消费、看 deployment report 里的验证错误、
  被拒的 bundle 要发新的 patch 版本（Central 版本不可变）。

Verified：`python3 -m unittest discover -s tests -p 'test_maven_central.py'` **17/17**
（新增 PENDING deployment 经 status purls 命中、qualifier purl、`./` 前缀 path、
版本目录里的文件 path、listing 不可达→repo1 成功、无 deployment→repo1 失败、
FAILED 经候选命中即报错、`--deployment-id` 跳过发现、非对象 `errors`）；同轮
`-p 'test_offline_bundle.py'` 仍 **18/18**。`v1.18.0` 本身仍不在 Central（`repo1` 404），
那是发布侧的问题：下一次重跑会在日志里给出 deployment id 与 Portal 的验证错误，
按它修 bundle 后发新补丁版本。

## M56 — Maven 闸门丢掉了 FAILED deployment 的验证错误

`v1.19.0` 的 `publish-maven.yml`：`Publish to Maven Central` 14s 绿色，闸门先打
`::warning::Central Portal does not list ...@1.19.0 after 30 attempts`，并附上
`newest deployments: f6471df7-... FAILED purls=<none>; efc31942-... FAILED
purls=<none>; ...`（五个全是 FAILED），随后照旧进入 repo1 轮询，pom/aar/sources/
javadoc 全 404。也就是说 M55 加的 `POST /status` 候选调查**问到了** FAILED 状态和
errors，却只存进 survey 的 `describe()`（只有 id / state / purls），errors 被丢掉；
因为 rejected bundle 在验证解析前没有 purls，`report.carries(target_purl)` 为假，
`find_deployment` 返回 None，`wait_until_published`（唯一会把 FAILED + errors 变成
`::error::` 的地方）根本没被调用。于是 Portal 明确说「拒了」的部署被当成「找不到」，
又白等 30 分钟才报一句泛泛的 404。

修法：

- `DeploymentReport.describes_target()`：purl 命中，或 `errors` 的 JSON 里出现
  `agent-1.19.0` / `com/ariacompute/agent/1.19.0/`（Portal 的验证错误按 bundle
  文件路径/stem 命名），就算认定本版本。
- `is_our_rejection()`：FAILED 且上面命中，或**是 listing 第一条**且没有 purls
  （一个发布任务只上传一个 bundle，listing 按 createTimestamp 倒序，所以第一条就是
  本次上传；验证解析前的拒绝两者皆空）。命中后返回 deployment id 给
  `wait_until_published`，立刻用 Portal 自己的 errors 失败。
- 旧的、别的版本的 FAILED 只在 survey 里带显示（错误也一并打印，不再丢），不会
  被算到当前版本头上；listing 读不到 / 没列出本版本仍然只告警、仍由 repo1 判定。

Verified：`python3 -m unittest discover -s tests -p 'test_maven_central.py'` **19/19**
（新增：newest FAILED + `purls=<none>` + 版本化 errors → 立刻 `GateError` 且不查
repo1；stale FAILED 不误伤新版本、错误仍进 survey）。`v1.19.0` 仍是发布侧被拒，
闸门现在会把 Portal 的验证错误直接打进 CI 日志，按错误修 bundle 后发新补丁版本。

## M57 — v21 复核发现的行为与交付缺口

本轮按 v21 评估修复九项，不改对外线路契约：

- **F6**：`internal_egress::bootstrap()` 的 `proxy` 模式不再空转。缺
  `AGENT_EGRESS_PROXY_URL` 或 URL 不可达都 fail boot；可达时把修剪后的 URL 回写环境，
  并返回带 `mode=proxy`/`endpoint` 的 `ProxyInfo`。`network` 分支不变，模板默认改
  为 `network`（`proxy` 需要外部代理，仍可用）。
- **N5**：`HubMcp::specs()` 给外层资源循环加标签，工具表满时直接 `break 'resources`，
  不再为注定丢弃的工具继续发 HTTP。回归用例断言只请求第一个资源。
- **N21-2**：`DshReclaimer::reclaim_loop()` 随 cloud 进程启动，按
  `DSH_RECLAIM_INTERVAL_SEC`（默认 300s）自扫；agenthub 管理路由保留为提前触发。
- **N21-3**：`DSH_POOL_RUNTIME_MEMORY` 默认改为 1g，未显式设置时跟随
  `DSH_SANDBOX_MEMORY`；推导上限不会按 512m 预算给出两倍内存。
- **N21-4**：回收对端容器/卷叠加资源年龄条件，必须老于
  `DSH_RECLAIM_STALE_SEC × DSH_RECLAIM_ORPHAN_AGE_FACTOR`（默认 3）才删，心跳抖动
  不再等于租约到期。
- **F4 / N3（姿态）/ N4 / N21-5**：补 v1.17.0 / v1.19.0 / v1.19.1 三个版本的
  EN/CN 独立发布说明；compose 的默认 cloud 端口改绑 `CLOUD_BIND_HOST=127.0.0.1`；
  artifact 计数改为「本次运行观测值 + 逐文件行号」由脚本打印，文档不再固定断言。
  同步 README(_cn)、requirements §9/§10、AGENTS.md 5c 与测试约定、ADR-0024/0027、
  `.env.example` 与 compose 模板。

Verified：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D
warnings`、`cargo test --workspace` **1622**、`cargo test --workspace --all-features`
**1623**、`just cov-check` 两遍均 `lines included: 100.00%`（最终观测
43541/43541 included，36 个 closing-delimiter artifacts 逐文件打印）。两轮覆盖率
门禁先暴露 2 条新防御分支未覆盖，已补真回收定时扫描与「年轻孤儿卷」场景后转绿。

## M58 — Maven 闸门把 Sonatype 月度发布配额耗尽误报成 bundle 验证失败

`v1.20.0` 的 `publish-maven.yml` 闸门又把发布判红：

`Central Portal deployment d21bf981-cbde-4ef5-9018-237f07951594 is FAILED;
reporting the Portal's validation errors` → `validation or publishing failed:
{"common": ["Publishing blocked: your organization has reached its monthly
release count limit. Grace period ended 2026-11-12. Usage resets 2027-01-01.
View usage: https://central.sonatype.com/publishing/usage?org=ariacompute"]}`

这跟 M55/M56 修过的场景不一样：deployment 确实是 FAILED，Portal 的 errors 也
确实打出来了（闸门本来就在做这件事），但失败原因不是 bundle 有问题，而是
`ariacompute` 组织的月度发布次数用完了。错误挂在 `common` 而不是某个文件路径下
——不是签名 / POM / 源码包缺陷。此时照旧提示「Central 版本不可变、发个新 patch
版本」是反作用：新版本只会再消耗一个发布名额，而且配额要到 2027-01-01 才重置，
怎么重跑都不会成功。之前多次修的是「怎么把 FAILED 的错误打出来」，这次要修的是
「打出来之后按什么解释、给什么建议」。

修法：

- `quota_block_detail()`：把 Portal errors 拍平成文本，命中
  `monthly release count limit` / `release count limit` / `monthly release limit`
  即判为配额耗尽；从 Portal 原文抽 `Usage resets <date>` 与 usage URL，拼出可操作
  的报错：这是账号配额而非 bundle 验证缺陷、重置日期、用量链接，并明确写
  「不要 bump 版本或重传，等重置 / 降发布频率 / 升级套餐」。
- `wait_until_published()` 在 FAILED 分支先走这个判定：命中就抛带上述说明的
  `GateError`；没命中（真的签名错、POM 缺字段）保持原来的 `validation or
  publishing failed` 路径不变，不误伤 M55/M56 的行为。
- `check_registry()` 的 30 分钟超时报错不再一刀切建议发新 patch 版本，而是区分
  「验证拒绝 → 新补丁版本」和「配额耗尽 → 等重置 / 升级套餐」，两种都不该重传
  同一个版本。
- discovery 里那句 `reporting the Portal's validation errors` 改成 `errors`，因为
  配额错误不是 validation error。

Verified：`python3 -m unittest discover -s tests -p 'test_maven_central.py'`
**21/21**（新增：配额 FAILED → 报错含重置日期 / 用量链接 / 「不要 bump」且不再说
`validation or publishing failed`；`quota_block_detail` 只匹配配额措辞、缺字段不
臆造；真验证失败仍走旧路径）。发布侧要等 2027-01-01 配额重置（或升级 Sonatype
套餐）才能成功，闸门现在会直接给出这个结论，而不是让人继续改 bundle / 发补丁。

## M59 — v23 复核四项（N23-3 / N23-4 / N23-6 / N23-7）

按 v23 评估报告修复四项：

- **N23-3（模板默认出网姿态收敛）**：`docker-compose.yml` 的
  `AGENT_EGRESS_ENFORCEMENT` 默认改为 `off`，并默认
  `AGENT_ALLOW_UNENFORCED_EGRESS=1`，与 `.env.example` 完全一致；需要强制受控
  出网时仍显式设 `network`。`.env.example` 的注释同步说明两个模板默认都是
  `off`。约定测试 `the_shipped_templates_share_the_default_egress_mode` 锁定两份
  模板默认值一致以及 `off` 的显式确认默认值。
- **N23-4（覆盖率文档可复现）**：`docs/coverage.md` 的观测数字刷新为本次两遍
  门禁实测（`43804/43841` measured，37 个 closing-delimiter artifacts，
  `43804/43804` included），并给出脚本实际打印的 12 个文件逐行号分解（包含
  `core/seams/policy.rs:275` 与 `dsh/sandbox.rs:238, 239, 526, 718`）。
- **N23-6（浏览器镜像版本化合并标签 + CI 拉起）**：`release.yml` 的
  `images-merge` 不再对四个浏览器镜像只写 `latest`，而是与服务镜像一样每个
  镜像都合并 `<tag>` 与 `latest`；新增 `images-smoke` 任务在合并后拉取并
  `docker run` 四个已发布镜像，跑 runner 的 `version` 协议握手并校验
  `"ok":true` 与 `"protocol":1`。约定测试同步断言浏览器 merge 行发布版本化标签
  且 smoke 矩阵覆盖四个引擎。
- **N23-7（只读 MCP 工具按资源+工具成对匹配）**：`is_read_only_tool` 的
  `hub__<resource>__<tool>` 分支现在要求资源是 agentmem（精确 `agentmem` 或
  `_` / `_u` / `_d` / `_p` 命名空间分隔前缀，兼容 `resource_prefix` 转义）且
  工具名在 7 个只读短名单内；其它资源上的同名 `query` / `search_terms` / `path`
  不再继承只读状态。回归测试覆盖命名空间形式、同源写工具、其它资源同名工具与
  多段 `__` 构造名。

Verified：`cargo test -p aria-agent-core seams::policy`（9/9）、
`cargo test -p agent-tests --test conventions`（23/23）、
`cargo test -p agent-tests --test e2e_compose`（2/2）、
`./scripts/coverage.sh` 两遍 `lines included: 100.00%`。

## M60 — A2A 文件附件落盘到工作区（agenthub Playground 上传附件智能体读不到）

现象：agenthub Playground 选择远端 Aria 智能体，上传 `test.md` 并发送「查看附件
test.md 内容」，智能体回答工作区 `/aria/session/cwd` 里没有 `test.md`。agenthub
已经把附件作为 A2A `file` part（内联 base64 `bytes` + `name`/`mimeType`）随
`message/send` / `message/stream` 发过来了，问题在云侧：`a2a/executor.rs::start`
只读 `message.text()`，`Part::File` 既不落盘也不进 prompt，纯文件消息还会被
`StartError::Empty` 拒绝。

改动：

- `aria-agent-core`：新增 `seams::WorkspaceFile`、`safe_workspace_file_name`
  （取末段路径、去控制字符与前导点、空名回落 `attachment.bin`、最长 200）、
  `write_workspace_files`（host 目录写入，失败即配置错误）；`LoopContext` 增加
  `attachments`，`Agent::run_event_stream_with_attachments` 把它交给运行时；
  `NativeLoop` 在开跑前把附件写入 `workspace_root`（未配置时仍为进程工作目录）。
- `aria-agent-dsh`：`HarnessRuntime::stage_files`（默认 no-op，供无工作区的测试
  运行时）与 `RpcTransport::stage_files`（默认 fail closed）；`DshRuntime` 经
  `RpcClient` 转发到 transport。host 模式 `StdioTransport` 把文件写进会话 cwd；
  沙箱模式 `SandboxTransport` 把文件打成 tar 以一次 `copy_in` 上传到
  `/aria/session/cwd`，沿用 `ArchiveOwner` 把属主改成容器内 harness 用户。
  `DshAgentLoop::run` 在 `prompt` 之前暂存附件，失败则记 `TurnFailed` 并中止本轮。
- `aria-agent-cloud`：`a2a/executor.rs` 新增 `inbound_files`：只接受内联 base64
  `bytes`（`STANDARD`），解码后上限 1 MiB；`uri`-only / 空 `bytes` / 非法 base64
  / 超限均以 `StartError::Invalid` 映射 `-32602`；文件名经
  `safe_workspace_file_name` 收敛并去重（`stem-2.ext` / `README-2`）；
  `prompt_with_attachments` 在 prompt 末尾追加
  `[Attached files saved in the workspace: …]`。只带附件没有文本的消息同样接受；
  `RunTask` 携带附件调用 `run_event_stream_with_attachments`。卡片
  `defaultInputModes` 改为 `["text", "file"]`。
- 测试：core 的名称清洗 / 写文件失败分支 / native 暂存与失败闭合；dsh 的
  `SandboxTransport` 上传 tar 与属主、空列表不上传、copy 失败、无工作区/已关闭
  失败闭合、`RpcClient` 与 `DshRuntime` 转发、`DshAgentLoop` 先暂存再 prompt 及
  暂存失败不 prompt；cloud 的 `inbound_files` 解码/清洗/去重/四类拒绝、prompt
  注记、HTTP `message/send` 带文件与纯文件消息被接收且 harness 收到附件、无可用
  `bytes` 的文件 part 回 `-32602`。
- 文档：`requirements.md §12`、`README.md` / `README_cn.md` A2A 小节、本条目；
  `docs/coverage.md` 快照由 `scripts/coverage.sh --snapshot` 刷新。

Verified：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D
warnings`、`cargo test --workspace` **1740**、`./scripts/coverage.sh --snapshot`
两遍均 `lines included: 46865/46865 (100.00%)`（measured `46865/46914`）。

## M61 — dsh 升级到 0.4.0-rc.2

npm 上 `@deepseek-ai/dsh` 的 `latest` 已是 `0.4.0-rc.2`，仓库仍固定在
`0.4.0-rc.1`。rc.2 的 upgrade-guide 只有一项行为变化：POSIX 下 `write` /
`apply_patch` 新建文本文件请求 `0644`（受宿主 umask 限制）；CLI 包内容除版本号
外与 rc.1 一致，协议、profile patch 与事件形状不变。`engines.node` 仍为
`^24.22.3 || >=26.13.1`，因此 `NODE_VERSION=24.22.3` 保持不变。

改动：

- 固定版本与构建参数：`Dockerfile` 两个 dsh 阶段的 `DSH_NPM_SPEC`（含说明注释）、
  `scripts/offline_bundle.py` 的 `DEFAULT_DSH_SPEC`、`.env.example` 的 provider 注释。
- 测试期望：`aria-agent-dsh` 的 `e2e_mock` / `sandbox_live` 默认期望版本改为
  `0.4.0-rc.2`；`aria-agent-cloud` 的版本解析回归样例与 `tests/e2e_http.rs` 的假
  `dsh --version` 输出同步为 `0.4.0-rc.2`；`event_map.rs` 注释标明 `0.4.0-rc.1+`。
- 文档：`README.md` / `README_cn.md`（构建参数表、本地安装命令）、ADR-0019、
  ADR-0030、`docs/sandbox-dsh-feasibility.md`；`release.yml` 里遗留的 wheel 注释
  改为按目标架构下载 Node tarball。
- 测试稳定性：覆盖率插桩负载下暴露两处与本次升级无关的竞态，顺手修掉——
  `aria-agent-sandbox` 的 `egress_net` stub 测试原先用固定 50ms sleep 等 split
  body，线程可能来不及先读到 header，导致 `egress_net.rs:1003` 偶发未覆盖，改为
  轮询 `Engine::seen()` 等 stub 解析完 header 再发 body；`aria-agent-governance`
  的 `echo_server` 测试桩原来只读一次就回包关闭，慢速中继会把 body 写进已关闭的
  upstream 导致代理返回 `Io` 错误，改为读完 `Content-Length` 指定的完整请求再回包。

Verified：本地 `.venv-dsh` 重装为 `@deepseek-ai/dsh@0.4.0-rc.2` 后
`dsh --version` 输出 `0.4.0-rc.2`，`ARIA_DSH_E2E_MOCK=1
DSH_BIN=$PWD/.venv-dsh/bin/dsh cargo test -p aria-agent-dsh --test e2e_mock`
**3 passed**（真实 rc.2 握手 / profile patch / thinking filter / 两轮回合）；
`python3 -m unittest tests/test_offline_bundle.py` **26 passed**；
`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D
warnings`、`cargo test --workspace` **1740**、`./scripts/coverage.sh --snapshot`
两遍均 `lines included: 46879/46879 (100.00%)`（measured `46879/46928`）。

## M62 — dsh 升级到 0.4.1-alpha.2

npm 上 `@deepseek-ai/dsh` 的 `latest` 仍是 `0.4.0-rc.2`（仓库已固定），
`alpha` 标签已推进到 `2027-01-01` 发布的 `0.4.1-alpha.2`，为当前最新已发布
版本。upgrade-guide 中 v0.4.1-alpha.1 / alpha.2 的变更集中在 dsh 内部插件与
Cordis API，aria 使用的 `sdk` profile、JSON-RPC 握手、profile patch 与事件形状
不变；`engines.node` 仍为 `^24.22.3 || >=26.13.1`，因此 `NODE_VERSION=24.22.3`
保持不变。

改动：

- 固定版本：`Dockerfile` 两个 dsh 阶段的 `DSH_NPM_SPEC`（含说明注释）、
  `scripts/offline_bundle.py` 的 `DEFAULT_DSH_SPEC`、`.env.example` 的 provider
  注释与 `crates/aria-agent-dsh/src/runtime.rs` 的 provider 注释。
- 测试期望：`aria-agent-dsh` 的 `e2e_mock` / `sandbox_live` 默认期望版本、
  `aria-agent-cloud` 的版本解析回归样例与 `tests/e2e_http.rs` 的假
  `dsh --version` 输出。
- 文档：`README.md` / `README_cn.md`（构建参数表、本地安装命令）、ADR-0019、
  ADR-0030、`docs/sandbox-dsh-feasibility.md`、本条目。

Verified：本地 `.venv-dsh` 重装为 `@deepseek-ai/dsh@0.4.1-alpha.2` 后
`dsh --version` 输出 `0.4.1-alpha.2`，`ARIA_DSH_E2E_MOCK=1
DSH_BIN=$PWD/.venv-dsh/bin/dsh cargo test -p aria-agent-dsh --test e2e_mock`
**3 passed**（真实 alpha.2 握手 / profile patch / thinking filter / 两轮回合）；
`python3 -m unittest tests/test_offline_bundle.py` **26 passed**；
`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D
warnings`、`cargo test --workspace` **1748**、`./scripts/coverage.sh
--check-snapshot` 通过（两遍均 100.00% included lines）。

## Open follow-ups
* Surface `AgentEvent` through the native SDKs (Swift / Kotlin) so in-process
  runs render the same timeline as the cloud stream.
* Exercise a live `browser_*` navigation run from CI: `release.yml`'s
  `images-smoke` now spawns each published browser image and checks the runner
  protocol handshake, but a full browser navigation is still covered locally.
  Runtime orchestration itself is tested without a daemon.
* Downstream migrations (not in this repo): `docs/followups/playground-migration.md`,
  `docs/followups/serve-copy-migration.md`, `docs/followups/cockpit-client-migration.md`.
