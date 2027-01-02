# AGENTS.md — contribution & architecture conventions

This repo is a Rust workspace: a capability-seam agent runtime (`aria-agent-protocol`
seams + plugin registry) that ships a cloud API (OpenAI **beta Agents** compatible),
native (Swift/Kotlin) and language (JS/Python) SDKs. Every capability is a seam with
a default provider, and boot fails closed when the wiring is inconsistent. The
default **turn runtime** is the external **DeepSeek Harness** (`dsh`, driven as a
child process over JSON-RPC — no vendored TypeScript); the in-process Rust loop is
kept as an explicit `native` fallback (ADR-0019).

## Workspace layout

* `crates/aria-agent-core` (loop, seams, session event stream, prompt assembly,
  token meter), `aria-agent-dsh` (the `agent_loop` seam's dsh backend: JSON-RPC
  stdio transport, per-session runtime pool, approval bridge, event mapping),
  `aria-agent-plugin` (manifest + registry + freeze),
  `aria-agent-tools` (fs/shell/jobs/terminal/skills/web/ask/plan/todo/memo families),
  `aria-agent-orchestrator` (sub-agents, teams, scheduled jobs), `aria-agent-sandbox`,
  `aria-agent-memo` (aria memo), `ariacompute-agent` (UniFFI cloud API client
  for Swift/Kotlin — no embedded runtime), `aria-agent-cloud`,
  `aria-agent-ffigen`, `aria-agent-browser` (browser sandbox: four-engine
  `BrowserCatalog` + `BrowserSandbox` + browser tool family),
  `aria-agent-rsi` (`publish = false`: event ledger, deterministic proposer,
  replay validation, versioned playbooks, skill sink, sweep)
* `bindings/swift` (`Package.swift` SwiftPM + `AriaComputeAgent.podspec` CocoaPods),
  `bindings/kotlin` (Android `build.gradle.kts` with vanniktech Maven publish).
  Generated Swift/Kotlin *sources* are committed and must not be edited by hand —
  regenerate via `just ffi`; the podspec and Gradle publishing config are hand-maintained.
* `sdk/js` — npm package `@ariacompute/agent` (mirrors `@openai/agents`).
* `sdk/python` — pip package `ariacompute-agent` (mirrors `openai-agents`).
* **Trust stores (eMudhra/emSign CA key compromise, 2026-10)**: Rust outbound TLS
  goes through `webpki-roots` (pinned `>=1.0.10` in `aria-agent-cloud` — removes the
  compromised emSign roots); the JS SDK is built/tested with **bun >=1.4.4**; the
  Python SDK bundles no trust store and relies on the host/container `ca-certificates`.
* `crates/aria-agent-cloud/src/event_envelope.rs` is the frozen SSE envelope:
  `AgentEvent` → OpenAI **beta Agents** streaming frames (see rule 9).

## Rules

1. **Context storage is tiered, and SDKs can switch backends.**
   * **Cloud**: conversational / long-term context lives in **Postgres +
     pgvector** (`context_fragments`), sharded by `principal_id`. pgvector is a
     hard requirement — boot fails if the `vector` extension is missing
     (`docs/adr/0010-context-storage-pgvector.md`).
   * **Local**: `aria-agent-memo` is the **aria memo** store (SQLite, the same
     `memories` schema as the `aria-memo` CLI). The sled implementation was
     deleted — there is no second on-device format.
   * **Every SDK selects `cloud` / `local` / `both`** via constructor config
     with per-call overrides; `both` writes twice and reads merged + deduped
     (`docs/adr/0011-memory-backend-switch.md`).
   * The shared contract is `aria-agent-core::context` (`ContextStore`,
     `ContextFragment`, `FragmentKind`, `RecallQuery`, `LocalEmbedder`,
     `MemoryBackend`, `CompositeContextStore`, ranking helpers). Never bypass it
     with ad-hoc queries.
2. **Every SDK is a cloud API client — the FFI is stable but not embedded.**
   `ariacompute-agent` is a thin HTTP client (`AriaAgent` / `Session` / `run` /
   `runStreamed` / `memorize` / `recall`, JS/Python vocabulary); it must never
   link `aria-agent-core`, a sandbox, tools or a model client again — device
   binaries carry no runtime and no provider key. Only change the exported
   surface deliberately, then run `just ffi` and commit the regenerated bindings.
   See `docs/adr/0002-ffi-boundary.md`, `docs/adr/0008-sdk-interface.md` and
   `docs/adr/0020-sdk-cloud-client.md` (the native path was removed).
3. **Sandbox is pluggable.** Add providers by implementing the `Sandbox` trait
   and registering them in `from_provider`. Docker is the default. The cloud
   default is **docker** (ADR-0003/ADR-0018); Kata/Cube remain available through
   `from_provider`, and an unknown provider name (including the removed `codex`
   value) is a hard configuration error, never a silent fallback. The **browser**
   family (`browser_*`) is orthogonal to that choice: `sandbox_provider = "browser"`
   is still accepted, but the `BrowserSandbox` and its `BrowserToolHandler` are
   built for every provider (the browser container always comes from Docker), so
   `docker` / `kata` / `cube` / `browser` all get a servable browser family.
   `BrowserSandbox` reuses the same Docker/Kata container path and
   `SandboxResourceLimits`. See `docs/adr/0003-sandbox-providers.md` and
   `docs/adr/0012-browser-sandbox.md`.
   Egress enforcement is structural, not advice: with `egress_network` set,
   `Agent::with_*` wraps the injected backend in `NetworkingSandbox`, which fills
   `network`/`labels`/`env` only where the caller left them empty. Backends that
   cannot honour them (cube) fail closed; `proxy_env` lives in
   `aria-agent-sandbox` and is the single source of the proxy variable set
   (ADR-0024).
4. **Capability seams + plugin registry.** Every capability is a seam. The
   authoritative list is `SeamKey::ALL` in
   `crates/aria-agent-plugin/src/manifest.rs` (54 keys, roles included) — do not
   copy it here. `requirements.md §1` mirrors it and `tests/conventions.rs` fails
   when either side drifts; a new seam must land in `SeamKey::ALL`, in the
   `aria-agent-plugin` registration, and in `requirements.md §1`.
   Roles follow dsh's four kinds (`core` / `seam` /
   `bundle` / `service`); keys accept dsh's spellings as aliases, resolution order
   is registration order (precedence), and `service` keys reject providers.
   Providers register in `aria-agent-plugin`; assembly topo-sorts `requires`,
   rejects duplicates/cycles and enforces one provider per `core` key at boot.
   Resolve seams **once** in `Agent::with_components` — never per tool call.
   Tools run through `ToolExecutionPipeline`: resolve → permission preset →
   approval → dispatch → post-process; **no approval provider means denied**, and
   the reason is fed back to the model. See ADR-0014/ADR-0016/ADR-0019.
5. **Secrets/logging.** Use `tracing`. Never log the OpenAI key, raw user content,
   or embedding vectors. Credentials travel as the literal `${credential}`
   placeholder from the agent side; the plaintext only exists inside the egress
   boundary (ADR-0025). Audit payloads are sanitised **before** they are written
   and before they enter the in-memory ring (ADR-0021) by a key **blocklist**, not
   an allowlist: a metadata key whose lower-cased name contains `authorization`,
   `api_key`, `apikey`, `token`, `secret`, `password`, `credential` or `cookie`
   has its value replaced with `[redacted]`, and every other key passes through
   (default allow). Audit is therefore not the place to put raw user content:
   producers keep metadata to decisions and counters (`governance/audit.rs`).
5b. **Governance defaults are closed, and there is exactly one source of them.**
   Egress is deny-by-default; `allowlist` with no hosts fails boot. `AgentConfig`
   (`egress_mode`, `egress_allow`, `egress_deny`, `egress_enforcement`,
   `audit_sink`, `metering`, `compression`, `idle_timeout_secs`, ...) is the only
   place defaults are defined — env vars (`AGENT_EGRESS_*`, ...) may override a
   value but never introduce a different default, and the resolved values are
   logged at startup. In the cloud the **tenant governance store is
   authoritative once a row exists**: `build_agent` seeds from it with
   `PolicyStore::seed` (keeping its revision), so `/v1/governance/egress-policy`
   tightening reaches `web_*` on the next agent. A tenant with **no row** keeps
   the `AGENT_EGRESS_*` policy — the fallback is implemented through
   `GovernanceStore::stored_policy() -> None` (env bootstrap, v11 F1) and is
   shared with `/internal/egress/policy`, so the sidecar and the in-process tools
   agree. The startup log names the source (`tenant_store` / `env_bootstrap`).
   Policy mutations are revision-guarded: a stale write gets
   `409 Conflict`, never a last-writer-wins overwrite. A write without
   `expected_revision` is create-only on **both** stores — it creates the first
   row (r2) and conflicts once a row exists, never silently replacing an
   allowlist (v14 F4). `SandboxLifecycle` and task
   state are orthogonal — never report one as the other. Credential rotation has
   no cache window. Idle detection uses five signals (HTTP, exec, processes,
   connections, jobs), never inbound HTTP alone. See ADR-0021..0025.
5c. **Egress enforcement modes are not interchangeable.** `proxy` requires an
   operator-supplied `AGENT_EGRESS_PROXY_URL`, probes it and injects it; a missing
   or dead proxy **fails boot** instead of going direct. `network` removes the
   default route (Docker `internal` network + `aria-agent-egress-proxy` sidecar,
   ADR-0024) and **fails boot** if the network, the image or the running proxy is
   missing — never fall back to `proxy`. The
   sidecar holds no secrets or policy: it calls `/internal/egress/*` with
   `X-Aria-Proxy-Token`, and those routes exist only when enforcement is
   `network`. Sandbox identity comes from the `aria.tenant_id` / `aria.session_id`
   labels written at creation; an unknown peer is refused, and a principal that
   does not own the calling peer IP is rejected. Publish the sidecar port nowhere
   and do not route `/internal/egress/*` through nginx.
6. **Tests.** `cargo test --workspace` must pass; JS SDK via `just sdk-js-test`
   (`bun test`), the browser runner via `just runner-test` (`node --test`, no
   dependencies — CI job `browser-runner`), Python SDK via `just sdk-py-test`.
   Cross-crate behavior belongs
   in `tests/`. DB-backed tests are gated on `DATABASE_URL` (skip when unset,
   never fabricate results). New features need normal + abnormal path coverage.
   **Negative IO assertions must not depend on DAC permissions**: root (a root
   container, a root CI image, `unshare -r`) holds `CAP_DAC_OVERRIDE` and writes
   into a `chmod 0o555` directory, so such a test is green for a normal user and
   red for root. Provoke the error with something uid-independent instead — read
   a directory, or make the target path itself a directory (EISDIR), the way
   `core/src/seams/skills.rs` and `rsi/src/skill.rs` do.
   **A test that writes its own executable and then runs it must serialise the
   two.** `execve` refuses with `ETXTBSY` while *any* process holds the target
   open for writing, and cargo runs one binary's tests in parallel: a sibling's
   `fork` between the write and its close passes the descriptor to a child that
   keeps it until its own `execve`. `dsh/tests/stdio.rs` and
   `ariacompute-agent/src/memory.rs` hold one process-wide mutex across
   write-then-spawn for exactly this reason (ubuntu-latest:
   `Text file busy (os error 26)`); a retry loop only narrows the window.
7. **Cloud auth + multi-tenancy.** `aria-agent-cloud` resolves each caller to a
   `Principal` (tenant) from `Authorization: Bearer <key>` / `ApiKey <key>`,
   looked up (sha256) in Postgres `api_keys` (`AGENT_CLOUD_API_KEY` is the
   bootstrap admin key; open mode when unset). Resolved keys are cached with a
   revocation TTL (`API_KEY_CACHE_TTL_SEC`, default 60); `DELETE /v1/api-keys/:id`
   purges the cache. Every table (`agents`, `context_fragments`,
   `agent_sessions`, `session_turns`, `session_items`) carries `principal_id`
   and every query filters on it.
8. **Cloud API = OpenAI beta Agents.** Implemented: `POST|GET /v1/agents`,
   `GET|POST|DELETE /v1/agents/{id}`, `POST|GET /v1/agents/sessions`,
   `GET|POST|DELETE /v1/agents/sessions/{id}`,
   `POST /v1/agents/sessions/{id}/events`,
   `POST /v1/agents/sessions/{id}/events/stream`, read-only `…/items`,
   `…/turns`, `…/subagents`, `…/title`, plus `/v1/agent-teams` and
   `/v1/scheduled-jobs`. `vaults`, `agents/environments` (+files/templates)
   and `…/artifacts` return **501**. Requests may carry `OpenAI-Beta: agents=v1`.
   See `docs/adr/0009-openai-beta-agents-api.md`.
9. **Streaming contract is the beta Agents envelope and is frozen.**
   `event_envelope.rs` is the single translation point from `AgentEvent` to
   `agent.*` frames: `Step` → `agent.turn.in_progress` (+ `phase` / `label`),
   `ToolCall` → `agent.turn.item.added` + `agent.turn.item.done` (with `result`),
   `Token` → `agent.turn.item.added` (message) + `agent.turn.output_text.delta`,
   `Done` → `agent.turn.output_text.done` + `agent.turn.item.done` +
   `agent.turn.completed`, errors → `agent.turn.failed`. Every frame carries
   `event_id`, `session_id`, `turn_id` and a monotonic `sequence_number`;
   `agent.turn.completed` (or `agent.turn.failed`) is the **only** terminal event
   and there is **no** trailing `data: [DONE]` sentinel. Changing this contract
   is breaking for every SDK and downstream — update `event_envelope.rs`, its
   tests, both SDKs, the READMEs and the binding examples together.
10. **Default agent seed.** `ensure_schema` seeds `id: agent-dsh` /
    `name: Agent DSH` (admin-owned) and folds a legacy seed id (`agent-demo`, or
    the older `playground-demo`) onto it through
    `migrations/0011_converge_seed_agent_id.sql`, which copies the row and
    re-points `runs` / `agent_sessions` / `session_turns` / `a2a_tasks` in one
    transaction (the `runs` foreign key requires the successor row first). Rows
    still named `Agent Demo` are converged to `Agent DSH`, so the public A2A card
    (name + `"{name} (A2A agent)"` description) follows the display name of the
    agent selected by `A2A_DEFAULT_AGENT`. All statements are idempotent.
11. **Downstream migrations are follow-ups, not in-repo edits.** The playground,
    serve and cockpit adaptations are tracked in `docs/followups/*.md`; do not
    edit those repositories as part of an agent-repo change.
12. **Browser sandbox (sandbox-embedded browser).** The `aria-agent-browser`
    crate provides a pluggable `BrowserEngine` and a `BrowserSandbox` that
    reuses the existing Docker/Kata container path and `SandboxResourceLimits`.
    A `BrowserCatalog` registers four browser images — `obscura`, `chromium`,
    `camoufox`, `lightpanda` — each a separate sandbox container image. All four
    are Playwright-driven: Chromium/Camoufox/Lightpanda share a base image +
    per-engine runner, and Obscura is a Chromium stealth layer. Every release
    publishes them as `ariacompute/agent-browser-<kind>:latest`. The former
    Servo/Gosub engines were removed (v14 F5): their images carried the runner
    and its address table but **not** the engine binary, so `navigate` /
    `extract` could never work. Images are overridable per kind via
    `ARIACOMPUTE_BROWSER_IMAGE_<KIND>`. The agent can **dynamically
    select/switch** the active browser image at runtime via the `browser_use`
    tool, which tears down the current container and re-pulls the chosen image,
    rolling back safely on failure (no panic / no dropped connection). Browser
    capabilities (navigate / extract / click / fill / screenshot / evaluate /
    solve_captcha) are exposed as a browser tool family routed through a
    `ToolHandler` before the shell fallback; the handler is injected for **every**
    sandbox provider (the browser container always comes from Docker), so the
    table never lists a `browser_*` name no handler owns. `navigate` checks both
    URL spelling and the address it resolves to (injected `Lookup`, shared
    `PublicResolver` rule) before spawning; the runner re-checks the actual page
    URL after every op and reports it for a control-plane re-check, closing the
    `browser_evaluate` / `click` / `fill` bypass. The runner protocol is
    **versioned** (`docker/runner.mjs` prints `protocol`, `RUNNER_PROTOCOL_MIN`
    in `engine.rs` gates it): a `version` handshake runs before the first op and
    every response is re-checked, so a stale image is refused instead of
    silently skipping the re-check; a Playwright result without `data.url` is a
    protocol violation. The container's address rule is one table
    (`docker/address-rules.json`) with one corpus, asserted from both sides by
    `tests/runner_rules.rs` (cargo) and `docker/runner.test.mjs`
    (`just runner-test`). The lexical guard in `browser_evaluate` is an early
    failure only — never grow it expecting a boundary. An op the runner refuses
    degrades to `BrowserError::Unsupported`. See
    `docs/adr/0012-browser-sandbox.md`.
13. **Memo is fully wired into the run loop.** The `aria-agent-memo` store is not
    just a recall/memorize backend — the agent (a) supplements vector `recall`
    with bounded graph `expand` (`RelationKind::Temporal` edges between each
    turn's user↔assistant fragments), (b) auto-`compact`s a session once its
    fragment count exceeds `AgentConfig::memory_compact_threshold`, and (c) exposes
    a long-term-memory tool family `memo_store` / `memo_get` / `memo_search` /
    `memo_related` via `MemoToolHandler` (a `ToolHandler` routed before the shell
    fallback). The graph + auto-compact are gated by `AgentConfig::memory_graph`
    (default **off** in `aria-agent-core` so its unit tests stay hermetic; the SDK
    enables both, `memory_graph = true`, `threshold = 32`). `aria-agent-core` must
    **not** depend on `aria-agent-memo` — it only depends on the `ContextStore`
    trait, so local (SQLite) and cloud (pgvector) backends are interchangeable.
    See `docs/adr/0013-agent-memo-integration.md`.
    14. **The session event stream is the source of truth.** `SessionEvent`
     (`turn_started` / `step` / `item_added` / `item_done` / `text_delta` /
     `text_done` / `approval` / `usage` / `compacted` / `title_set` /
     `turn_completed` / `turn_failed`) is append-only; `SessionProjection::replay`
     folds it into turns/items/title/usage, and the Postgres `session_turns` /
     `session_items` tables are a **projection**, never a second source. Local
     persistence is one JSONL file per session, flushed once per turn. **Every**
    entry point records the same vocabulary — `run_event_stream`, `run` and
    `run_stream` all emit `turn_started` + `title_set` (flushed before the model
    is called, so a slow or failing provider cannot lose the title) and a
    terminal event. Usage comes
     from the provider when reported and is only estimated locally as a fallback;
     an overflow report compacts once and retries once. See ADR-0015.
    15. **Orchestration is tenant-scoped.** Sub-agents get their own session id
     (`<parent>::sub::<id>`) and never share the parent's event stream; a team is a
     validated task DAG (unknown ids, duplicates and cycles are refused *before*
     any claim); scheduled jobs fire through a single-flight ticker that advances
     `next_run_ms` **before** running. `agent_teams`, `scheduled_jobs` and
     `session_titles` all carry `principal_id` and every query filters on it. See
     ADR-0017.

    16. **DeepSeek Harness (dsh) is the default turn runtime.** `AgentConfig::harness`
     selects the `agent_loop` seam: `native` (library default) or `dsh` (cloud default,
     injected via `Agent::with_components` with `aria-agent-dsh`'s `DshAgentLoop`).
     Unknown values, and a `dsh` config without an injected loop, are hard errors —
     never a silent fallback. dsh is an **external child process**
     (`dsh --profile sdk`, newline-delimited JSON-RPC over stdio), not a vendored
     TypeScript harness and not a third-party gateway plugin. Under `harness=dsh`,
     **dsh executes tools in its own sandbox**: aria's `Sandbox`,
     `ToolExecutionPipeline` and registered handlers do not run for that session;
     aria still owns recall, memory writes, session events/titles, approval and
     question bridging, and the frozen wire envelope. Approvals and questions use
     the installed seams and fail closed. Each session gets its own `DSH_HOME` and
     workspace (`DshConfig::for_session`), the child environment is an allow-list,
     and `~/.dsh` is never discovered. External dsh plugin bundles
     (`DSH_PLUGINS`, `file:` bundles or registry specs) are installed **once** at
     boot into a golden profile seed (`crates/aria-agent-dsh/src/plugins.rs`,
     `DSH_PLUGIN_SEED`) and inherited by every session's own `DSH_HOME`; a failed
     install fails boot, never a silent drop, a complete seed built from the same
     spec list is reused across restarts, and an explicitly set missing
     `DSH_PLUGIN_SEED` fails boot (ADR-0030). By default (`DSH_THINKING_FILTER=enable`,
     set in `.env`) dsh reaches the gateway through the loopback
     `ThinkingFilterProxy`, which strips Anthropic `redacted_thinking` blocks in
     both directions (the bundled adapter cannot replay them) while keeping
     `thinking`; loopback is forced into the child's `NO_PROXY`. With
     `DSH_THINKING_FILTER_MAX_TOKENS` (positive integer cap) and
     `DSH_THINKING_FILTER_REASONING_EFFORT` (single-token override), the proxy
     replaces `max_tokens` when it is missing, non-numeric or above the cap and
     sets `reasoning_effort` (inserting it when absent) on forwarded Anthropic
     Messages requests (`/v1/messages`, `/anthropic/v1/messages`) only.
     `DSH_THINKING_FILTER_STREAM_RETRIES` (`0..=5`, default `0`) buffers
     upstream SSE responses and retries streams that fail or end
     without `message_stop` before dsh sees them; each retry is a new upstream
     request (and may be billed again), and after exhausting retries the last
     buffered stream is forwarded as-is (a truncated turn can still reach dsh).
     All three knobs are parsed at boot regardless of filter mode or
     `GATEWAY_BASE_URL` (malformed values fail
     boot), and are ignored with a warning when the proxy does not start. On a dsh upgrade only
     `aria-agent-dsh/src/event_map.rs` should need changes. See ADR-0019.

     17. **Recursive self-improvement is on by default, but only the paid step is
     opt-in, and nothing publishes implicitly.** `aria-agent-rsi` turns the session
     event ledger into capability in four contract steps
     (`ReflectionEngine::analyze` → `propose` → `validate` →
     `PlaybookStore::promote`). Hard rules: (a) no new `SessionEvent` variant —
     only `ItemDone::latency_ms` with `#[serde(default)]`, so old JSONL and the
     frozen SSE envelope keep working; (b) diagnosis and the default proposer are
     deterministic and call no model; (c) offline replay is always on, the real
     re-run is a separate switch (`AGENT_RSI_REAL_RERUN`, off because it spends
     model calls), it must stay tool-free, it may never invent a gain (a pass
     keeps the replay score), and an empty answer, model error, timeout or
     unwritable `rsi_reruns` receipt is never a pass; (d) promotion carries the
     expected revision and a mismatch is `409`, never last-writer-wins; (e) an
     unanswered gate is a refusal (`ApprovalBroker` `Unavailable` == `Deny`);
     (f) cross-tenant reuse without a complete `Adaptation` record is `422` and
     creates nothing; (g) promotion produces a versioned asset read at the next
     turn — **no hot swap, no system-prompt rewrite** (the removed Reef design);
     (h) `AGENT_RSI_ENABLED=false` (and `RsiState::disabled()`, which must keep
     pinning `false` despite the default) = no ledger, no sweep, no timer;
     (i) one skill catalog only: `shared_skill_catalog()` is the single resolver
     used by the RSI sink, `FilesystemSkills` and `DshConfig::skill_catalog()` —
     never re-add a per-crate `<root>/.aria/skills` derivation. See
     `docs/adr/0026-recursive-self-improvement.md`. The catalog is populated by
     the `agentskill` repository (`scripts/agenthub-skill-source.sh pull
     --apply`), which writes `/app/.aria/skills` in the agent container — the
     host bind `~/.ariacompute/skills`. The four pulled skill directories are
     read-only and owned by that script: add or promote a skill as a sibling
     directory, never rewrite a pulled one.

     18. **The dsh session runs in a container, and "sandboxed" is never a
     claim.** With `harness = dsh` the harness executes the tools, so a host
     process would *be* the boundary; `DSH_SANDBOX` therefore defaults to `1` and
     a session is a keep-alive container plus an attached `exec`
     (`Sandbox::exec_attached`: stdin + incremental stdout/stderr). Hard rules:
     (a) session state (`DSH_HOME`, the workspace, `.aria/skills`) lives on a
     **named volume** mounted at `DSH_SANDBOX_ROOT` — never a host bind, because
     the cloud is Docker-out-of-Docker and a bind source resolves on the daemon's
     host; (b) inside the container only container paths exist, so
     `DshConfig::with_sandbox` re-derives `home`/`cwd` and the exec env uses the
     image's `PATH`, not the host's;      (c) the skill catalog and the external plugin profile seed are **uploaded**
     as tars (`copy_in`), not symlinked; (d) no silent fallback: a missing image, an
     unprepared workspace, a refused upload, an unattachable harness or a failed
     handshake fails the turn and destroys the container, and boot preflight
     requires the image to exist locally (nothing pulls); (e) the harness
     container is hardened (`cap_drop=ALL`, `no-new-privileges`, non-root) and
     joins the governed network with the tenant/session labels; (f) a container
     cannot reach the control plane's loopback, so an enabled thinking filter
     needs both `DSH_THINKING_FILTER_BIND` and a non-loopback
     `DSH_THINKING_FILTER_URL` or boot fails; (g) `Sandbox` decorators
     (`NetworkingSandbox`, `QuotaGuardSandbox`, `BrowserSandbox`) must forward
     `exec_attached` / `copy_in` / `has_image` or a wrapper turns the capability
     into `Unsupported`. (h) **Which tools may run at all is
     `AGENT_PERMISSION_PRESET`** (default `workspace_write`), not
     `DSH_PERMISSION_MODE` — the latter is only its dsh-scoped alias. dsh does
     **not** accept a client-set session mode (`permissionMode` is ignored by
     `initialize` and `session/prompt`, and `session/resume` rejects a session
     that does not exist yet); it runs `workspace-write` and asks the host before
     escalating a mutating call. The pool answers `allowed-once` only for
     `danger_full_access`. Its wire shape is `approvalRequests` (camelCase) in
     `initialize`, `{sessionId, toolName, callId, reason}` in `approval/request`,
     and `{"outcome": "allowed-once"|"rejected"|"cancelled"}` in the answer —
     the snake_case spelling is silently ignored, which is how a deployment ended
     up with "no approval channel". The handshake must also advertise
     `capabilities: {"userQuestions": true}` — without it the runtime keeps its
     own answerer and never sends `user-question/ask` (the model sees "no
     user-questions answerer accepted the request"). The question method is
     `user-question/ask` — not `ask_user_question`, which is only the tool name —
     with `{requestId, sessionId, questions: [{id, question, options?}]}` and
     `{"answers": [{"id", "selected": [...], "custom"?}]}` (one entry per
     original id; `{"cancelled": true}` dismisses, and an empty list is not an
     approval). Map both directions through
     `aria_agent_dsh::approval::{approval_params, approval_result}` and
     `{user_question_params, answer_questions}`; do not re-implement them in the
     A2A bridge. Do not "just add `bubblewrap`" to the
     image either: Docker's **default seccomp profile refuses to create a user
     namespace at all** (measured: `unshare -U` = `EPERM` with `cap_drop=ALL`
     *and* with default caps, fine only under `--cap-add SYS_ADMIN` or
     `seccomp=unconfined`), so bwrap is a container-level seccomp relaxation in
     exchange for an in-container path boundary. See
     `docs/adr/0027-dsh-sandbox-runtime.md` and
     `docs/adr/0029-in-container-tool-execution.md`.

     19. **The A2A surface is a second projection, and it obeys the dsh sandbox.**
     `aria-agent-cloud/src/a2a/**` (+ the pure `aria-agent-a2a` crate) is the A2A
     server. Hard rules: (a) `event_envelope.rs`, the `/v1/agents/**` routes and
     the SDKs stay untouched, and **no new permission code** is added — `write`
     for `message/*` / `cancel` / `resume` / push `set`, `read` for `get` /
     push `get` / `/a2a/stream`; (b) a method-level failure is **HTTP 200 + a
     JSON-RPC error object** (agenthub reads a non-2xx as `resource_unreachable`);
     only a malformed envelope is `400`; the public card router is merged after
     `require_auth`, every JSON-RPC route before it; (c) `contextId` **is**
     `agent_sessions.id`, one live task per context (`-32005` otherwise), and
     `tasks/cancel` must CAS first, then release the parked decision, abort the
     run **and** `DshPool::evict` the session runtime — otherwise the tool keeps
     running inside the container; the volume survives on purpose; (d) frames
     carry both `kind` and the legacy `event`, end on `final: true`, and have no
     sentinel; `GET /a2a/stream` frames carry **no** JSON-RPC envelope; token
     deltas are broadcast only (never one row per token); (e) the public card
     must never contain `instructions`, principals, credentials or sandbox
     names, and must **not** advertise the native tool families (the default dsh
     harness runs its own tools in the container); (f) dsh HITL depends on
     `SessionTag` injecting `sessionId` and `RoutingBridge` looking the parked
     task up — the fallback must stay the deployment's fail-closed handler;
     (g) an answer that does not fit the parked request is `-32602` and the task
     **stays** `input-required` (never an implicit denial), and nothing is ever
     parked unless the harness really asked; (h) a restart runs
     `fail_orphans(...)`, so a dead run is never shown as alive. See
     `docs/adr/0028-a2a-server.md` and `docs/followups/agenthub-a2a.md`.

    20. **Intranet delivery has one CA input and one bundle.** `DSH_CA_CERT`
     (PEM bundle) is the only trust knob: the thinking filter adds it above
     `webpki-roots`, and the dsh child gets `NODE_EXTRA_CA_CERTS` (host path) or
     `<DSH_SANDBOX_ROOT>/ca.pem` (uploaded per session with `copy_in`). Missing,
     empty or non-PEM files fail boot — the PEM is parsed by
     `aria_agent_dsh::validate_ca_bundle` from `cloud/src/main.rs` at startup and
     from `DshConfig::validate`, **not** only inside the filter's TLS client, so
     `DSH_THINKING_FILTER=disable` is covered too (v13 F2);
     `NODE_TLS_REJECT_UNAUTHORIZED=0` is never
     offered. Offline external plugins ship as local `file:` bundles in
     `vendor/dsh-plugins` (or an offline bundle's `plugins/` directory) and are
     seeded into `DSH_HOME` without network access; registry specs need pnpm or
     `DSH_PRIMARY_RUNTIME` prepared on a connected host. The sandbox image builds offline with
     `--build-arg DSH_OFFLINE=1 --build-arg DSH_BASE_IMAGE=…` from
     `vendor/dsh-npm-cache`; `scripts/offline_bundle.py` (`wheels` / `install-dsh` /
     `extract-runtime` / `collect` / `verify` / `load`) packages images and
     the npm cache, and its unittest suite runs in CI's `sdk` job. The `native` harness
     keeps `webpki-roots` only, and the cloud image ships pre-built (no cargo
     vendoring). See `docs/intranet-deployment.md`.

## SDK（js / python）

端侧/服务端通用的 agent SDK，API 形状对齐 OpenAI Agents SDK（`Agent` / `run` /
`runStreamed` / `tool` / `Session` / `result.finalOutput` / `result.history`）。
`bindings/swift`、`bindings/kotlin` 由 `ariacompute-agent` 的 UniFFI 表面生成，
语义与 js/python 一致（见规则 2）。

### 分层

`transport`（HTTP/SSE，可注入 `fetch`/urllib） → `session`（会话 + 只读
items/turns + 记忆 backend） → `runner`（`run`/`runStreamed` + `maxTurns` + 事件解码）
→ `agent`/`tool`（配置与工具） → `memory`（cloud/local/both，保持）。所有模块
零网络/零 LLM 可单测（js 用 `bun test` 注入 `fetch`，python 用 `unittest`
mock `transport._request`）。

### 公开 API 契约

- `Agent(config)`：`name` 必填且非空（空白报错）；`tools` 名称必须唯一（重复抛
  `duplicate tool name`）；`toolSchemas()` 不透传 `execute`，默认 `parameters`。
- `run(agent, input, { session?, client?, maxTurns? })`：单轮阻塞；`maxTurns`
  须为正整数（否则 `config` 型错误）；返回 `RunResult`（finalOutput/history/
  lastAgent/sessionId/turnId）。
- `runStreamed(agent, input, { session?, client?, maxTurns? })`：SSE 流；按
  `agent.turn.created` 计数，超过 `maxTurns` 早退并抛 `config` 型错误；`events`
  为已解码 `agent.*` 帧，`completed` 在终端帧到达后解析。
- `Session`：`memorize`/`recall` 走 cloud/local/both；`getItems()`/`getTurns()`
  是只读端点（GET `…/items`、`…/turns`，不改动上下文，对应规则 8）。
- `memory`：`cloud` = agent-cloud REST；`local` = aria memo（js 经
  `aria-memo` CLI、python 直连 SQLite `memories` 表，`memo.db` 与 CLI 同格式）；
  `both` = 双侧写入、读取合并（cloud 优先、local 兜底），单侧失败可容忍。

### 异常

传输失败统一归一为类型化错误：`AriaError`，`kind ∈ {auth, network, api,
config, unknown}`，`api`/`auth` 带 HTTP `status`。401/403 → `auth`，其他非 2xx →
`api`，连接失败 → `network`，`maxTurns`/缺 `fetch` 等本地误用 → `config`。
`memory` 的 `both`：单侧失败容忍，双侧同时失败才抛错。解码未知 `agent.*` 帧
透传、不中断流；`data: [DONE]` 与保活/残缺帧被忽略（终端帧为
`agent.turn.completed`/`agent.turn.failed`，无 `[DONE]` 哨兵）。

### 验收

- `just sdk-js-test` 与 `just sdk-py-test` 全绿（CI `sdk` job 同样执行
  `bun test` 与 `python3 -m unittest discover -s tests`；用例数不在此硬编码）：
  覆盖正常 + 异常（类型化错误 kind、未知 backend、`getItems`/`getTurns`、
  空/数组输入、`maxTurns` 上限、单侧 backend 失败、解码回退）。
- 冻结约束：不改 `event_envelope.rs`（SSE 契约），不改 `memory` 三层结构，不引入
  memo 记忆内部实现。
- 日志沿用 `tracing`，不打印 OpenAI key / 原始用户输入 / 嵌入向量。

## Testing & coverage (do not regress)

* **Gate**: `just cov-check` (`scripts/coverage.sh`) must stay at 100% of the
  *included* lcov `DA:` lines outside `docs/coverage.md`: every measured line runs,
  is a closing-delimiter artifact, or carries an explicit `// LCOV_EXCL_LINE`
  opt-out (both counted separately; the summary prints the measured percentage and
  the included-line percentage the gate enforces). CI runs fmt + `clippy -D
  warnings` + `cargo test --workspace` + `cargo test --workspace --all-features`
  (Linux; the only run that compiles every feature combination) + the gate.
* **Two passes, and the feature pass is workspace-wide**: the workspace under its
  default features, then the workspace again with `aria-agent-tools/web` on.
  Feature-gated code is not compiled by the first pass, and "not measured" used to
  look like "100% covered" (v8 N4). A pass also reports **only the packages it
  selected**, so enabling a feature is not enough: `tools/web` pulls in
  `aria-agent-core/dns-guard`, whose module lives in another package and stayed
  out of the report while `-p aria-agent-tools` was the selection (v9 F3). A new
  `cfg(feature = …)` module needs the same treatment: either the default set
  compiles it, or the pass that enables it selects the package that owns it.
* **Tooling is pinned**: `rust-toolchain.toml` (`channel = "stable"`) and
  `cargo-llvm-cov >= 0.9.0` (checked by `scripts/coverage.sh`). Rust 1.100 moved
  artifacts out of `target/debug/deps`; older llvm-cov fails at report time with
  "No filenames specified!" *after* the tests ran. Exact versions matter when
  quoting artifact counts, so `docs/coverage.md` names the pair used for its
  example run.
* **Artifact counts are observations, not constants**: the closing-delimiter
  counter moves with branch hits and llvm-cov version. `scripts/coverage.sh`
  prints the count plus a per-file line breakdown on every pass; `docs/coverage.md`
  labels its number as an example and defers to the local output (v20 N3/N4,
  v21 N21-5).
* **Outbound gate has two halves**: `is_public_url` on the spelling and
  `agent_core::seams::dns_guard::PublicResolver` (feature `dns-guard`) on the
  resolved address. A literal-IP URL never reaches a resolver — that is why a
  loopback test stub still works — so tests can exercise the request path with a
  literal and an injected gate, while production refuses the same URL lexically.
  The real-socket A2A push scenario relies on that: it binds a loopback receiver,
  allow-lists exactly its `host:port` in `PushTargets`, and drives
  `HttpPushNotifier` through `message/send` (a delivered body with the bearer
  token, and a `503` that is retried once and never changes the task).
  Both `web` and A2A push clients call `no_proxy()`: an `HTTP(S)_PROXY` would
  resolve the name itself and put the target past the check. `browser_navigate`
  runs **both** halves in `BrowserSandbox::navigate` before the container is
  spawned (`aria-agent-browser` enables `dns-guard`; tests inject `Lookup`), and
  the runner re-checks the actual page URL after every op so implicit navigation
  cannot smuggle an internal page back (v10 F1/F2). The governed sandbox network
  is a third layer, not the sole owner of the resolution half.
* **`web_*` ships with the cloud binary, but is offered only when it can serve**:
  `aria-agent-cloud` enables the `web` feature by default, the assembly registers
  it **only when the tenant egress policy can reach a public host** (an
  `allowlist` with a public-spelling entry, or a `denylist`, seeded from the
  governance store), and the Dockerfile / release build pass
  `--features web` explicitly
  (`tests/conventions.rs::the_cloud_binary_ships_the_web_tool_family` keeps the
  three in sync). Under the default `deny_all` the family is not registered, so
  the model is not offered a tool every call of which would be refused. For the
  same reason the three `AGENT_EGRESS_*` knobs are part of `.env.example`
  (`tests/conventions.rs::every_deployment_env_var_is_documented`).
* **Exclusions are a budget, not a habit**: the authoritative list is the table
  in `docs/coverage.md`, and `scripts/coverage.sh`'s `IGNORE` regex must match it
  item for item (`tests/conventions.rs` fails otherwise, so a new exclusion needs
  a row and a reason there first). Prefer a per-line opt-out; whole-file
  exclusion requires editing `docs/coverage.md` with a reason that is not "hard".
* **No live dependencies**: `wiremock`/loopback for HTTP, an in-crate TCP stub for
  the Docker Engine API (`DockerSandbox::with_client`), `store/memory.rs` for the
  metadata store. `DATABASE_URL` tests and the memo `cli-interop` tests stay gated
  and must never fake a pass.
* **Coverage-friendly structure**: one shared error mapper (`db_err`,
  `model_err`, `prefixed`) instead of a `map_err(|e| ...)` closure per call site;
  handlers talk to the `*Store` traits, never to `sqlx` directly.
* **Never** use `assert!(true)`, execution-only calls or `#[ignore]` to move the
  number.

## Common commands

* `just build` — build all crates
* `just test` — `cargo test --workspace`
* `just cov-check` — coverage gate: no uncovered included line outside the
  exclusions in `docs/coverage.md` (CI job `coverage`)
* `just cov` — report only (writes `lcov.info`)
* `just sdk-js-test` / `just sdk-py-test` — SDK tests
* `just maven-gate-test` — offline tests for the Maven Central publish gate
* `just runner-test` — browser runner unit tests (`node --test`, no deps)
* `just ffi` — regenerate Swift/Kotlin bindings
* `just cloud` — run the cloud service (needs Postgres **with pgvector**;
  `aria-agent serve` is the default subcommand). `aria-agent serve --port <n>`
  (default `CLOUD_PORT` or 3000).
* `aria-agent setup` / `aria-agent upgrade [version] [--url <url>]` — CLI
  self-management (`~/.ariacompute/agent-cli.yml`).
* `just migrate` — `sqlx database create` + `sqlx migrate run`
* `just fmt` / `just lint` — formatting and clippy (`-D warnings` in CI)
* Release & publish: `.github/workflows/release.yml` (binary + cdylib assets),
  `publish-cargo.yml` (crates.io: sandbox → plugin → core → tools → memo →
  browser → ariacompute-agent; orchestrator/cloud/ffigen are not published),
  `publish-maven.yml` (Maven Central), `publish-npm.yml` (OIDC),
  `publish-pypi.yml` (`PYPI_TOKEN`); Swift via CocoaPods
  `bindings/swift/AriaComputeAgent.podspec`. **A green publish job is not
  evidence that a consumer can install the package**: Central Portal validates
  and releases asynchronously after the upload, and there is no callback. Both
  `publish-maven.yml` and `publish-pypi.yml` therefore end with a registry
  assertion. Maven first identifies the deployment of the version
  (`scripts/check_maven_central.py`), fails immediately on `FAILED` with the
  Portal's validation errors, then waits up to 30 minutes for the
  pom/aar/sources/javadoc on `repo1.maven.org`; PyPI polls
  `pypi.org/pypi/...` for a wheel and an sdist. That step is the gate, and
  `publish-npm.yml` asserts the tarball contents before it publishes. A CDN
  timeout after Portal says `PUBLISHED` is sync lag, not a validation failure —
  do not re-upload an immutable version.
  **The plugin uploads from a build service when the build ends**, and a fresh
  deployment has no components until validation has parsed the bundle, so
  discovery has two legs: the component purl/path match and `POST /status?id=`
  on the newest deployments (documented, returns `purls`). The listing call
  (`GET /deployments`) is outside Sonatype's public API: when it never succeeds
  the gate warns that the **listing is unavailable** (contract drift), and when
  it succeeds without this version's components the warning quotes the
  purls/paths/deployment states **and validation errors** it saw. Neither is a
  publish failure — the repo1 poll decides. Do not turn "the listing did not
  contain it" back into a hard error: v1.18.0 was reported that way after three
  green uploads, while the listing still showed only 1.17.0 and older, and the
  release looked broken when the gate was the broken part. A deployment actually
  marked `FAILED` is different: validation can reject a bundle before parsing
  it, leaving no purls, so the newest deployment (one upload per job, list
  sorted by createTimestamp) is treated as this job's upload and its Portal
  errors are surfaced immediately. v1.19.0 showed five `FAILED` deployments with
  `purls=<none>` whose errors the gate discarded before a 30-minute repo1
  timeout; a stale (non-newest, other-version) rejection is only quoted in the
  survey, never blamed on the current release.
  A `FAILED` deployment is not always a bad bundle: the Portal also refuses an
  upload when the organization has spent its monthly release allowance (a
  `common` error, no file path). That is an account quota, not a validation
  defect, so the gate reports the Portal's reset date and usage link and says
  explicitly not to bump the version or re-upload — a new release spends more
  quota. Genuine validation failures still fail with their per-file errors.
* Container images: the same `release.yml` builds `ariacompute/agent-cloud`,
  `ariacompute/agent-dsh-sandbox`, `ariacompute/agent-dsh-sandbox-base` and
  `ariacompute/agent-egress-proxy` for `linux/amd64` + `linux/arm64` on native
  runners and publishes them to DockerHub, Quay.io and GHCR under those same
  names (tag + `latest`; the per-arch `:<tag>-amd64` / `:<tag>-arm64` stay
  published and `images-merge` creates the multi-arch manifest with `buildx
  imagetools`). It also builds the **four browser images** —
  `ariacompute/agent-browser-{chromium,camoufox,lightpanda,obscura}`,
  from `crates/aria-agent-browser/docker/` with the context pointed at that
  directory; the three Playwright variants share `Dockerfile.playwright` and
  differ only by `ENGINE=`. Because `BrowserCatalog` names them, they publish
  `latest` only (their per-arch tags keep the release tag); before this, nothing
  built them, so every `browser_*` call failed on a default deployment. Local
  Docker/Compose/`just` use the same names, so a pulled image
  needs no rename: `:latest` for the first three, `:local` for the egress
  sidecar (`EGRESS_PROXY_IMAGE`) and for `offline_bundle.py`'s default set.
  `tests/conventions.rs` (`the_image_names_are_the_published_agent_names`) pins
  the four service names across the workflow's two matrices, compose, `justfile`,
  `.env.example` and `offline_bundle.py`, and rejects the old unprefixed
  references; `the_browser_images_are_published_agent_names` does the same for
  the six catalog defaults (including each `ENGINE=` arg);
  `tests/test_offline_bundle.py` pins `DEFAULT_IMAGES`.
  The `dsh-channel` job (`scripts/check_dsh_channel.py`) gates every publish
  job: the pinned dsh npm version in `Dockerfile` and `offline_bundle.py` must
  match `npm dist-tags.latest`, or be an exact entry in
  `.github/dsh-prerelease-allowlist.json` with a reason and a release-note
  disclosure warning (v38 N38-1). `tests/dsh_contract.rs` freezes the aria
  event/profile/Node contract against upstream dsh upgrades (v38 N38-2).
  `images` needs `build` and no step is `continue-on-error`, so a broken image
  fails the release. Secrets:
  `DOCKERHUB_USERNAME` / `DOCKERHUB_TOKEN`, `QUAY_USERNAME` / `QUAY_TOKEN`,
  `ARIACOMPUTE_TOKEN` (needs `packages:write`). Quay org repos must pre-exist
  and GHCR packages default to private — that is ten repositories per registry.
  The two Rust images compile inside
  Docker, so each arch costs about one extra matrix build; the dsh images need
  the aarch64 Node tarball and npm closure. The egress Dockerfile
  copies a hand-picked member list: `tests/conventions.rs`
  (`the_egress_image_copies_every_workspace_member`) derives the members from
  `Cargo.toml` and fails unless each has a `COPY <member> <member>` — cargo
  loads every member manifest even when the crate compiles none of them. The
  cloud Dockerfile has the same hazard for **data** files: `store/pg.rs` embeds
  `migrations/*.sql` with `include_str!`, so the builder stage copies
  `migrations` too and `tests/conventions.rs`
  (`the_cloud_image_copies_every_compile_time_file`) derives every
  `include_str!` / `include_bytes!` path under `crates/` and requires a
  `COPY <top> ./<top>` for each. Local builds cannot catch this — the file is in
  git, only the container is missing it.

Windows build (release matrix `windows-x86_64`, plus the CI `test` matrix): a
previous release failure was caused by unused-variable warnings in
`aria-agent-core`'s `#[cfg(unix)]` tests; those bindings are named `_dir` / `_fs`
and must not be renamed back. The `pty` and `web` features are **off by default**
so mobile builds do not compile them, and no crate declares a direct `winapi`
dependency.
