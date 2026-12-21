# Release notes

## Read-only agentskill MCP tools pass the sandbox policy

v1.21.0 lets the seven read-only agentmem tools called by the agentskill
manuals run under every permission preset. They reach the agent as
`hub__<resource>__<tool>` MCP tools, and the sandbox policy matches the
`(agentmem resource, tool name)` pair, so the namespace-dependent resource
prefix does not matter while a same-named tool from another resource cannot
inherit read-only status.

- **Read-only admission without widening the policy** — `is_read_only_tool`
  admits `hub__<resource>__<tool>` only when the resource is an agentmem
  resource (plain or namespace-prefixed) and the tool name is one of
  `search_terms`, `graph_retrieve`, `read_knowledge`, `query`, `neighbors`,
  `path` or `check_answerable`, and requires exactly two `__` segments so a
  crafted name cannot smuggle a mutating tool past the check. Under `read_only`
  `check_tool` lets these calls through, and under `workspace_write` they no
  longer need an approval round-trip.
- **Mutating bridge tools stay gated** — `put_knowledge`, `put_graph_node`,
  `append_graph_edge`, `run_computation` and `rebuild_graph_index` remain
  non-read-only, still requiring a write preset and approval; no `hub__` prefix
  is whitelisted as a whole. Regression tests cover the seven admitted tools
  (including a namespace-prefixed resource), same-named tools on other
  resources, the five mutating tools and crafted names with an extra `__`.
- **Shipped templates agree on egress** — `docker-compose.yml` now defaults
  `AGENT_EGRESS_ENFORCEMENT` to `off` with `AGENT_ALLOW_UNENFORCED_EGRESS=1`,
  matching `.env.example`, so both `cp .env.example .env` and a bare
  `docker compose up` boot without a local sidecar image; set `network`
  explicitly to enforce governed egress.
- **Browser images publish versioned merged tags** — `release.yml` now merges
  `<tag>` + `latest` for all four browser images, and an `images-smoke` job
  spawns each published image to verify the runner protocol handshake.

## dsh pools stretch with host load and reclaim idle sandboxes and orphaned volumes

v1.20.0 makes dsh runtime pools elastic and gives sandbox sessions a bounded
lifecycle: each tenant pool follows CPU and memory pressure between
`DSH_POOL_MIN` and a hard `DSH_POOL_MAX` derived from host capacity when unset,
and labelled containers plus pre-created named volumes are reclaimed on demand
through the admin-only `POST /v1/admin/dsh-sandboxes/reclaim` route that
agenthub schedules on every agent instance. Shrinking preserves active leases
and in-flight connections; reclaim cleans idle sessions and leftovers from dead
or restarted owners while leaving unlabelled legacy resources and bind-mode host
directories untouched. Unit tests, real-process stdio E2E and a loopback HTTP
E2E cover the sizing lifecycle, and the Kata/Cube delegation tests no longer
depend on a host Docker daemon.

### Highlights

- **The hard ceiling follows the host when unset** — `DSH_POOL_MAX` remains the
  per-tenant hard ceiling. When unset, boot derives it from host online CPUs and
  total memory:
  `max(1, min(floor(online_cpus / DSH_POOL_RUNTIME_CPU), floor(MemTotal / DSH_POOL_RUNTIME_MEMORY)))`
  (defaults `1.0` CPU / `1g` per runtime). An explicit positive integer
  overrides it; `0` clamps to `1`, and a non-integer warns and falls back to
  derivation. The derivation uses host resources, not a container quota, so set
  `DSH_POOL_MAX` explicitly when the quota is much lower than the host.
  `DSH_POOL_MIN` must be at least `1` and no greater than the effective ceiling;
  invalid minimum, threshold or sampling-interval settings fail boot.
- **Pools adjust under load without dropping turns** — dynamic sizing is on by
  default (`DSH_POOL_DYNAMIC=0` keeps the static ceiling and starts no sampler).
  Every `DSH_POOL_SAMPLE_INTERVAL_SEC` (default `10`) it samples CPU and memory
  and maps pressure between the low/high thresholds
  (`DSH_POOL_CPU_LOAD_LOW/HIGH`, default `0.50/1.00`;
  `DSH_POOL_MEMORY_LOW/HIGH`, default `0.70/0.90`) to a target limit between
  `DSH_POOL_MIN` and the ceiling, using the larger of the two pressures.
  Shrinking updates the pool under its state lock and LRU-reclaims only idle
  runtimes: an active lease or in-flight connection is never cancelled, and
  leases over the new limit finish normally before a later pass trims them.
  Widening applies immediately without a restart, and new sessions are rejected
  as pool-full while the limit is reached.
- **Host-wide sampling is the default, including Compose** —
  `DSH_POOL_LOAD_SCOPE=host` samples host load average per online CPU and host
  memory. Under Compose, dsh sandbox containers are sibling containers outside
  the agent-cloud service's cgroup, so sampling that cgroup would miss the
  pressure they create. `container` is an explicit opt-in that samples only the
  process's own cgroup, falling back per metric when a cgroup file is absent.
- **Labelled sandbox lifecycle and admin reclaim** — containers carry ownership
  labels (`aria.dsh.managed`, `aria.dsh.owner`, `aria.dsh.volume_name`,
  `aria.dsh.created_at`, plus tenant/session ids) and session volumes are
  pre-created with matching managed/tenant/session labels. `POST
  /v1/admin/dsh-sandboxes/reclaim` requires an admin principal (`403` otherwise)
  and answers unavailable when reclaim is not configured (for example with
  sandboxed dsh disabled). It first reclaims idle pooled sessions in the local
  process, then scans labelled containers and volumes: a container is removed
  only with complete ownership labels, past the creation grace window, and
  when its owner is no longer live (locally checked by lease state, remotely by
  the shared heartbeat). A volume is kept whenever any kept or failed container
  still   references it, and is otherwise removed only past the grace window, with a
  locally known session required to be idle. Unlabelled legacy `aria-dsh-*`
  resources and bind-mode host directories are never touched.
- **Ownership heartbeats share Postgres** — migration 0012 adds
  `dsh_sandbox_instances`; every agent process renews its row every
  `DSH_RECLAIM_HEARTBEAT_SEC` (default `15`) and refuses new sessions once its
  heartbeat has been stale past `DSH_RECLAIM_STALE_SEC` (default `90`),
  resuming automatically on recovery. `DSH_RECLAIM_STALE_SEC` must be at least
  twice `DSH_RECLAIM_HEARTBEAT_SEC` and
  `DSH_RECLAIM_GRACE_SEC` (default `60`) protects resources created during
  startup. Orphan scans are serialised by a Postgres advisory lock, prune stale
  owner rows after a clean scan, and return counts for idle sessions,
  containers and volumes removed plus failures. Invalid reclaim settings or
  impossible timing windows fail boot.
- **The tests cover the real path** — `tests/e2e_dsh_pool.rs` drives a
  real-process stdio turn and a loopback HTTP E2E with held SSE turns,
  load-driven shrink/restore and capacity rejection; pool unit tests cover
  in-flight trimming, active leases over the limit, LRU reclamation and
  immediate widening. The Kata/Cube delegation tests are pinned to an
  unreachable daemon socket and a missing CLI so they no longer depend on the
  host Docker daemon.

### Upgrading

- An unset `DSH_POOL_MAX` now derives a ceiling from host CPU and memory
  instead of using the old fixed default of 8. The derivation budget defaults
  to `DSH_SANDBOX_MEMORY` (1 GiB), so the ceiling cannot promise twice the
  memory a sandbox can actually consume. If you relied on the old fixed
  default, set `DSH_POOL_MAX=8` explicitly. Dynamic sizing is enabled by
  default; set `DSH_POOL_DYNAMIC=0` for a fixed ceiling, or set `DSH_POOL_MAX`
  explicitly when the container quota is lower than the host derivation.
- Reclaim applies only when sandboxed dsh runs and requires the Postgres
  migration (run at boot). The cloud process now scans every
  `DSH_RECLAIM_INTERVAL_SEC` (default 300s), so a compose-only deployment
  reclaims without agenthub; the admin route remains an early-trigger path.
  A remote owner's resources must also outlive
  `DSH_RECLAIM_STALE_SEC × DSH_RECLAIM_ORPHAN_AGE_FACTOR` before this instance
  deletes them. Keep `DSH_RECLAIM_STALE_SEC >= 2 × DSH_RECLAIM_HEARTBEAT_SEC`,
  or boot fails. Only labelled resources past the grace window are deleted;
  unlabelled legacy `aria-dsh-*` resources and bind-mode host directories
  require manual cleanup.

## Maven diagnostics and a dsh answer that stops repeating itself

v1.19.1 tightens two delivery paths rather than adding a feature.

- The Maven publish gate now recognises Sonatype Portal's `FAILED` deployment
  reports and prints the validation errors verbatim. Previously it discarded
  those reports as "no purls" and waited for CDN propagation; now a rejected
  bundle fails fast with the reason in the CI log. The coordinates for
  v1.18.0–v1.19.1 were still rejected by Portal, so they were not published to
  Maven Central; the gate change makes the next attempt actionable.
- dsh de-duplicates byte-identical consecutive `assistant/message` and
  `assistant/message/committed` frames before composing the final answer. A
  scripted turn that used to return the same answer twice now returns it once,
  including through the A2A path. The regression test drives the real child
  process rather than a mocked channel.

## Security hardening across the bridge, credentials and the deploy template

v1.19.0 is the hardening release whose notes were previously folded into the
v1.18.0 section. It keeps the same wire contract but closes several paths that
looked configured while leaking or colliding.

- Agenthub resource ids are validated before a URL is built, both for ids bound
  in an A2A message and for `AGENTHUB_MCP_RESOURCES`. The bridge cannot be
  steered into sending the deployment's Bearer token to an arbitrary path, and
  `hub__<resource>__<tool>` escapes `_`, `-` and `.` distinctly so punctuation
  differences no longer collide into one skipped tool.
- The MCP client calls `no_proxy()`: an in-cluster agenthub stays reachable and
  the environment proxy never sees MCP arguments.
- The seed migration prefixes every temporary-table reference with `pg_temp.`
  and never overwrites operator-written instructions in the successor row.
- `AGENTHUB_API_KEY`, `AGENT_CLOUD_API_KEY` and `AGENT_CREDENTIAL_MASTER_KEY`
  are empty in the published template; known example values are refused. The
  credential store creates its file with `0600` and rejects short or published
  master keys. An empty `AGENT_CLOUD_API_KEY` runs the service open as the
  `default` tenant, so set a real key locally before exposing it. The shipped
  v1.19.1 artifacts, not the v1.19.0 ones, were the first to carry these values.
- The thinking-filter relay is bound to the host's Docker bridge gateway
  (`THINKING_FILTER_HOST`, default `172.17.0.1`) instead of every interface.
  It has no authentication, so keep it off the LAN.
- dsh questions are advertised only when a runtime can answer them, and the
  `proxy` egress mode reports what it does instead of claiming enforcement.
- The RSI skill catalog gained a producer, and dsh skips `redacted_thinking`
  blocks in both directions so the bundled adapter can replay a turn.

## Seed convergence and documentation catch-up

v1.17.0 is a maintenance release between the v1.16.0 feature drop and the
v1.18.0 bridge work. It does not add a new API surface.

- A new migration converges the legacy `agent-demo` seed onto `agent-dsh`.
  v1.16.0 renamed the demo agent, which left two seeds pointing at the same
  conceptual agent; deployments that had customised `agent-demo` keep its
  instructions when `agent-dsh` has none, and the duplicate is removed.
- The README files and `.env.example` were refreshed to match the code after
  the rename, and the v1.16.0 release notes were added in both languages —
  that version had shipped without its own section.

## agenthub MCP resources over A2A, and a template that deploys on any engine

v1.18.0 lets an agent invoked through agenthub discover and call agenthub's MCP
resources, and makes the standalone compose stack deploy the same way on a plain
Linux engine as it does under Docker Desktop. The deployment is part of the test
suite now: `tests/e2e_compose.rs` renders the shipped template on every run and
boots it on request.

### Highlights

- **MCP resources arrive as a binding, not a secret** — when agenthub invokes
  this agent over A2A it attaches `agenthub.distribution.mcp` to
  `message.metadata`. The agent lists each resource's tools through agenthub and
  exposes them as `hub__<resource>__<tool>`; every call goes back through
  agenthub as an explicit `mcpTool` / `mcpArgs` pair, still checked against that
  record's `tool_allowlist`. A caller that sends only a prompt keeps the legacy
  path: the first allow-listed tool with `{"query": prompt}`.
- **The credential stays in the process environment** — a distribution crosses
  process boundaries, so the raw agenthub key never enters the binding:
  agenthub names the variable through `auth_scheme` + `credential_env`, and this
  side reads `AGENTHUB_API_KEY` or a key file re-read on every call (the literal
  value wins). The key needs a **grant** on each resource; an ungranted resource
  answers `404`, so a key without grants discovers no tools at all.
- **Writes stay behind the approval seam** — `read_only` does not register the
  write tools at all, stricter presets park the task on `input-required` until a
  human answers, and only `danger_full_access` approves the escalation itself.
- **The template works on a plain Linux engine** — `docker-compose.yml` maps
  `host.docker.internal` to the host gateway. Docker Desktop injects that name;
  a plain engine does not, and the bridge then reports agenthub as unreachable
  and registers no tools while boot still succeeds. `AGENTHUB_BASE_URL` is the
  **container-side** origin (`http://host.docker.internal:3500`), while
  `A2A_PUBLIC_URL` stays `http://localhost:3000` for callers on the host.
- **Two stacks can share a host** — the thinking filter's published port is
  `THINKING_FILTER_PORT` (default 8787). It must match the port in
  `DSH_THINKING_FILTER_URL`, because a tool container dials the filter through
  the host, not through the compose network.
- **The deployment is an E2E scenario** — `tests/e2e_compose.rs` copies
  `.env.example` to `.env` in a scratch project and asserts what the template
  renders (bridge target, bootstrap key, A2A origin, database URL, gateway
  mapping). `ARIA_E2E_COMPOSE=1` — or `just e2e-compose` — boots postgres +
  cloud from that same copy on free host ports and checks `GET /healthz`, a real
  `POST /v1/agents` (so the migrations ran), the origin the A2A card advertises,
  and the container's environment plus `HostConfig.ExtraHosts`. An uncached
  image skips with a reason; the stack, its volumes and the scratch directory are
  removed either way, including after a failed assertion.
- **The env contract covers the bridge** — `AGENTHUB_` was invisible to the
  documentation guard because the prefix list only carried `AGENT_` (which
  requires an underscore right after `AGENT`), and four of the five knobs are
  read through `nonempty_env("…")` rather than `env::var("…")`. Both shapes are
  covered now, and the template plus both README tables document every knob.

### Hardening in this release

- **Resource ids are checked before a URL exists** — ids bound in an A2A
  message and ids in the deployment's `AGENTHUB_MCP_RESOURCES` allow-list both
  go through `is_valid_resource_id()` (1–64 bytes of `[A-Za-z0-9._-]`, with
  `.` and `..` rejected) before any request is built. A caller can no longer
  make the bridge send the deployment's agenthub Bearer token to an arbitrary
  path. The resource prefix in `hub__<resource>__<tool>` now escapes `_`, `-`
  and `.` distinctly, so resources whose names differ only by punctuation no
  longer collide into one silently-skipped tool.
- **The bridge ignores `HTTP_PROXY`** — the MCP client uses `no_proxy()`. An
  in-cluster agenthub stays reachable and the environment proxy never sees the
  MCP arguments. If your deployment relied on `HTTP_PROXY` to reach agenthub,
  remove that assumption: bridge traffic goes direct.
- **The seed migration leaves same-named permanent tables alone** — every
  temporary-table reference is prefixed with `pg_temp.` (including the first
  `DROP`), and a legacy row's instructions are folded into its successor only
  when that successor's instructions are empty. Operator-configured text is
  never overwritten.
- **Published template keys are no longer credentials** — `AGENTHUB_API_KEY`,
  `AGENT_CLOUD_API_KEY` and `AGENT_CREDENTIAL_MASTER_KEY` are empty in
  `.env.example`, and code refuses the well-known example values even if
  copied into a local `.env`. A public `AGENT_CLOUD_API_KEY` could previously
  make any caller a bootstrap Admin (including on `/a2a`). The credential
  store now creates its file with mode `0600`, rejects master keys shorter
  than 16 bytes and rejects published placeholders. **An empty
  `AGENT_CLOUD_API_KEY` runs the service OPEN as the `default` tenant** — set a
  real secret in the local, git-ignored `.env` to turn authentication on.
- **`enforcement=proxy` now says what it does** — it only injects
  `HTTP_PROXY`/`HTTPS_PROXY` from an already-running `AGENT_EGRESS_PROXY_URL`;
  it creates no network and starts no proxy, and boot warns when no URL is
  set. `network` is the only mode that enforces egress end to end.
- **The thinking-filter relay is no longer published on every host interface**
  — compose binds it to the host's Docker bridge gateway
  (`THINKING_FILTER_HOST`, default `172.17.0.1`). It is **unauthenticated** by
  design; keep it off the LAN and never expose that port publicly.
- **dsh questions are advertised only when answerable** — the `initialize`
  handshake sends `capabilities.userQuestions` only when the installed handler
  can answer `user-question/ask`. Headless runs stay silent instead of making
  the runtime wait for an answer nobody can give.

### Upgrading

- The bridge stays off unless `AGENTHUB_BASE_URL` is set, so an existing `.env`
  behaves exactly as before. Setting the URL without a working key means
  unauthenticated calls: grant the key on the resources first, or leave the URL
  unset.
- If another stack on the host already publishes 8787, set
  `THINKING_FILTER_PORT` and the same port in `DSH_THINKING_FILTER_URL`, or the
  sandbox cannot reach the filter.

## A tool-permission preset, dsh questions on the real wire format, and search shipped in the template

v1.16.0 adds a deployment-level tool-permission preset, fixes the dsh question
channel (every question used to fail as `-32601` because the tool name was sent
as the JSON-RPC method), and turns web search on in the shipped template. The
seeded default agent changes name, and the upgrade now carries the old row's
history across instead of leaving it behind.

### Highlights

- **One permission knob, validated at boot** — `AGENT_PERMISSION_PRESET`
  accepts `read_only`, `workspace_write` (the code default) and
  `danger_full_access`; it is read once (`app::agent_config`), and an unknown
  spelling fails boot instead of silently narrowing every turn. An explicit
  preset wins over `DSH_PERMISSION_MODE`, which is only honoured when
  `harness=dsh`. Only `danger_full_access` installs `AutoAllow` in the dsh pool;
  every other preset is `DenyAll`.
- **Questions travel as `user-question/ask`** — the dsh harness sent the tool
  name `ask_user_question` as the method and announced `approval_requests` in
  snake case, which dsh ignored, so each question came back `-32601`. The
  request is now a batch (`{requestId, sessionId, questions:[{id, question,
  options?}]}`) and every answer is one `{answers:[{id, selected, custom?}]}`
  entry: a matched label goes to `selected`, anything else to `custom`.
- **Fail closed, and say why** — an unavailable channel answers JSON-RPC
  `-32001` / `-32002` with the reason and never falls back to allow; an empty
  `answers` array is no longer read as implicit approval. The pool bridge and
  the A2A bridge (`PausingHitl`) share the same `approval::*` request/response
  shapes, so the two cannot drift apart again.
- **Search works from a fresh `.env`** — the provider accepts the Scaff
  `{results:[…]}` envelope in addition to a bare array, and the template points
  `ARIA_WEB_SEARCH_URL` at the public keyless Scaff endpoint. The variable still
  has **no code default**: unset means `web_search` answers `Unavailable` and
  `web_fetch` is unaffected. The template endpoint is a third party — replace it
  before depending on its availability or sending it your queries.
- **The default agent is `Agent DSH`** — the seed is `id: agent-dsh`, `name:
  Agent DSH`, and the A2A card's name and description follow the display name,
  so `A2A_DEFAULT_AGENT=agent-dsh` publishes `Agent DSH (A2A agent)`. A database
  that still carries `agent-demo` (or the older `playground-demo`) has that row
  folded onto `agent-dsh` on boot: the row is copied and `runs` /
  `agent_sessions` / `session_turns` / `a2a_tasks` follow it, in one idempotent
  transaction. A name an operator set through the API is kept.
- **Compose is production-shaped** — the nginx healthcheck probes `127.0.0.1`,
  the `proxy` enforcement mode leaves `AGENT_EGRESS_NETWORK` unset (it starts no
  network and no proxy), the thinking-filter relay is published on `8787` for
  the sandbox, the template enables the encrypted credential store, and the
  cloud image build reads a sparse crates.io mirror.
- **Documented endpoints are a test now** — a conventions guard compares every
  `/v1/...` path in the docs with the routes the router registers, and the ghost
  governance-policy endpoint references are gone.

### Upgrading

- Review `AGENT_PERMISSION_PRESET` and `AGENT_EGRESS_ENFORCEMENT` against your
  own `.env`. The shipped template selects `danger_full_access` and, in `proxy`
  mode, creates no egress network, so copying it means the sandbox runs tools
  with host-direct network access. The template also still ships
  `AGENT_CREDENTIAL_MASTER_KEY=your-credential-master-key`; replace it before
  the service is reachable.
- The seed migration runs at boot. `GET /v1/agents` should show one seeded agent
  (`agent-dsh`) after the upgrade; no manual SQL is needed.

## A create-only policy write is a 409, and the browser catalog is down to four engines

Two findings from the v14 completeness assessment were places where the docs and
the tests told different stories. A create-only governance write could silently
replace the tenant policy in the in-memory store while production answered 409,
and two browser engines sat in the catalog although their images never carried an
engine binary.

### Highlights

- **Create-only means create-only** — `MemoryGovernanceStore::replace_policy`
  treated `expected_revision: None` as "no guard" and wrote `revision + 1` over
  the stored row, while `PgGovernanceStore` answered `409` from
  `ON CONFLICT DO NOTHING`. The in-memory store now resolves the row first: a row
  present with no expected revision returns
  `policy revision conflict: expected none (create-only), current rN` **without
  writing**; no row still creates r2, so `GET` → `PATCH` against the virtual r1
  keeps working. The trait doc and the PG module doc state the same contract (the
  PG SQL is untouched). The E2E test now asserts the 409 and that the revision
  and allowlist are unchanged afterwards.
- **servo and gosub are removed, not deprecated** — both images shipped the
  runner and its address table but never built the engine, so `navigate` /
  `extract` could only fail. `BrowserKind` keeps obscura / chromium / camoufox /
  lightpanda; `parse("servo")` and `parse("gosub")` are `None`, and an env default
  naming either falls back to Chromium through the existing unknown-value path.
  `release.yml` builds eight images (four service + four browser) instead of ten,
  and `Dockerfile.servo` / `Dockerfile.gosub` are deleted.
- **One result contract** — with the native engines gone, `is_playwright()` and
  `BrowserSpec::playwright_based` had no remaining caller and are gone too, and
  `BrowserSandbox` no longer exempts a "native" result from `data.url`: a success
  without it is a protocol violation on every engine. `runner.mjs` lost its
  `node:child_process` path together with `nativeArgs` / `runNative`.
- **Breaking for embedders** — downstream code that matched the two enum
  variants or read `playwright_based` has to be updated; the four remaining
  engines keep their names, images and env overrides.

## dsh runs on an intranet or air-gapped host

The deployment assumed public internet in three places: the sandbox image was
built from apt + PyPI, the thinking filter trusted only the compiled-in
`webpki-roots`, and there was no way to deliver the image set to a site that
cannot pull. A gateway signed by a corporate CA failed on the first turn. Each
assumption is now an explicit setting or an explicit artifact, and the public
deployment defaults are unchanged.

### Highlights

- **One CA input** — `DSH_CA_CERT` takes a PEM bundle and feeds both halves: the
  thinking filter adds its roots above `webpki-roots`, and `dsh` receives
  `NODE_EXTRA_CA_CERTS` (the host path, or `<DSH_SANDBOX_ROOT>/ca.pem` uploaded
  once per session). A missing, empty or non-PEM file fails boot; there is no
  `NODE_TLS_REJECT_UNAUTHORIZED=0` switch.
- **The sandbox image builds without a network** — `--build-arg DSH_OFFLINE=1`
  skips apt and pip's self-upgrade and installs from `vendor/dsh-wheels` with
  `--no-index --find-links`; `Dockerfile.sandbox-base` carries the apt packages
  for a site with no Debian mirror. A `--network=none` build was verified end to
  end.
- **One bundle, or a venv** — `scripts/offline_bundle.py` (wheels /
  install-dsh / extract-runtime / collect / verify / load) packages the images
  and the wheel closure with a SHA-256 manifest; `load` verifies and
  `docker load`s, never pulls. Host mode (`DSH_SANDBOX=0`) installs strictly
  from the same wheels, or extracts the Node SEA binary when the target has no
  Python.
- **The ABI is part of the contract** — `--platform` is repeatable because pip
  does not expand `manylinux_2_28` into `manylinux2014`, and `--python-version`
  must name the image's 3.11; `pydantic-core` is the dependency that exposes
  both mismatches. The host closure is downloaded separately from the image
  closure.
- **Egress advice instead of a silent refusal** — with the filter disabled a
  sandboxed dsh dials the gateway itself, so boot warns (without failing) when
  `network` enforcement does not cover that host; the fix is
  `AGENT_EGRESS_ALLOW` or a tenant row. With the filter enabled the model call
  leaves from the control plane.
- **Docs** — `docs/intranet-deployment.md` covers the three delivery paths, both
  runtime modes, the CA mount, egress, a verification checklist and
  troubleshooting; both READMEs, `.env.example` and compose point at it.

## The env egress path works again, and the browser runner must prove its protocol

Two halves of the previous round were still open. The documented `AGENT_EGRESS_*` path was
dead: a tenant with no stored policy row had `deny_all` seeded over the env policy, so
"add your hosts here" did nothing. And the browser re-check was only as good as the runner
inside the image — which no test, no CI build and no version field could vouch for. Both are
closed here; image *building* in CI stays out of scope, the handshake makes a stale image
loud instead of silent.

### Highlights

- **No row means the env policy** — `GovernanceStore::stored_policy()` distinguishes "no
  row" from "a stored `deny_all`". `build_agent` seeds only when a row exists,
  `/internal/egress/policy` applies the same bootstrap (shared env reader, invalid override
  fails closed), and the startup log names the source (`tenant_store` / `env_bootstrap`).
  `GET /v1/governance/egress-policy` still reports the stored row, because its revision is what a
  guarded `PATCH` must echo.
- **The runner protocol is versioned** — every answer carries `protocol`; a `version`
  handshake runs **before the first op** and every response is re-checked. An image that
  cannot prove `>= 1`, or a Playwright result without `data.url`, is refused with its
  container destroyed instead of silently skipping the re-check. Errors name
  `crates/aria-agent-browser/docker/`: rebuild images when you upgrade.
- **`runner.mjs` can start at all** — it was a `.mjs` full of `require`, which `node`
  refuses (`ReferenceError: require is not defined`). Rewritten as ESM with an
  import-guarded entry point, so `node --test` can exercise its helpers. `runNative` no
  longer interpolates a model-supplied URL into a shell command (`execFileSync` argv).
- **One address rule** — `docker/address-rules.json` is the only table (v4 CIDR denies plus
  the v6 loopback / unspecified / unique-local / link-local set, with an IPv4-mapped fold
  that reproduces `Ipv6Addr::to_ipv4`); the runner uses `net.BlockList` and implements no
  address logic of its own. One corpus is asserted from both sides by
  `tests/runner_rules.rs` (cargo) and `docker/runner.test.mjs` (`just runner-test`, CI job
  `browser-runner`), so the 7-of-30 divergences cannot come back.
- **The `evaluate` guard is documented as an early failure** — `location['href']`,
  `window['open']`, `eval("loc"+"ation…")` pass it by design. The boundaries are the
  navigate gate, the runner's post-op URL re-check (now guaranteed by the protocol) and the
  control-plane re-check; never grow the lexical list expecting a boundary (ADR-0012).

## The outbound gate judges the address, and every listed tool can be served

The SSRF gate used to be a spelling check: `is_public_url` refused `http://127.0.0.1/` but
accepted `https://internal.example.com` that resolves to `10.0.0.7`. The gate now has two
halves, and the address it approves is the one hyper dials. In the same pass the tool
surfaces stopped advertising what a deployment cannot serve, and the coverage gate grew a
second pass so the feature-gated half is measured instead of assumed.

### Highlights

- **The decision moves to the resolved address** — `agent_core::seams::dns_guard`
  (feature `dns-guard`) implements `reqwest::dns::Resolve`. `PublicResolver` returns only
  `is_public_ip` answers, so a public name pointing at loopback / private / link-local /
  metadata space is refused before a socket opens, and the error names the host. The A2A
  push notifier and `HttpWeb` both install it and call `no_proxy()`: an `HTTP(S)_PROXY` would
  resolve the name itself and put the target past the check. `allowing(pred)` keeps
  `A2A_PUSH_ALLOW_HOSTS` working for deployments that really push into their own network.
- **The reason reaches the model** — both clients map `reqwest` errors through one
  `describe_error` that appends the `source()` chain, so a refused redirect says *which* hop
  and *which* URL was refused. `Display` alone stops at
  `error following redirect for url (…)`, which is the shape the old test was asserting.
- **`web_*` is offered only when a fetch can succeed** — `app.rs::web_family_is_servable`
  reads the policy **in force**: the tenant row when one exists, otherwise the
  `AGENT_EGRESS_*` bootstrap (v11 F1 — the env path was unreachable when this note was
  first written): `deny_all` registers nothing, `allowlist` needs at least one public-spelling
  entry, `denylist` is
  registered. Registering opens no egress by itself; every call still goes through the policy,
  and `web_search` stays unavailable until `ARIA_WEB_SEARCH_URL` is set.
- **`browser_*` is servable on every sandbox provider** — the browser container always comes
  from the Docker backend (ADR-0012), so `sandbox_provider` only picks the backend for the
  agent's *shell* sandbox. The `BrowserToolHandler` is injected for docker / kata / cube /
  browser alike, which makes the table and the handlers agree (ADR-0016 §4); `browser` stays
  a valid value for compatibility but no longer gates the family.
- **`browser_navigate` accepts public `http(s)` targets only** — both halves run in
  `BrowserSandbox::navigate` before the container is spawned: the spelling gate and the
  address the name resolves to (`ensure_public_resolution`, shared with `web_fetch`), so
  `browser_extract` cannot read an internal page back to the model. Name resolution moved
  **into the control plane** in the next round; the governed sandbox network remains a third
  layer (ADR-0024 / ADR-0025).
- **`--all-features` is part of the gate** — `just check` and the Linux CI job run
  `cargo test --workspace --all-features`. The `pty` test that asserted the feature-off error
  shape is now `#[cfg(not(feature = "pty"))]`; before, it failed only outside the gate, where
  nobody ran it.
- **The coverage gate measures both feature sets** — two passes, each workspace-wide and each
  held at 100%: the second enables `aria-agent-tools/web` and therefore reports
  `core/seams/dns_guard.rs` in `lcov-web.info`. A single-package pass was tried first and
  rejected: it compiled the module without reporting it, which is how the gap stayed green.
- **Every deployment knob is documented or the suite fails** — `tests/conventions.rs` scans
  `env::var("…")` *and* the governance `get("AGENT_…")` indirection, so the three egress knobs
  and the browser engine cannot stay off `.env.example` and both READMEs.

### Configuration

| Variable | Default | Meaning |
| --- | --- | --- |
| `AGENT_EGRESS_MODE` | `deny_all` | `deny_all` / `allowlist` / `denylist`; decides whether `web_*` is offered at all |
| `AGENT_EGRESS_ALLOW` | _(empty)_ | Hosts reachable under `allowlist` (`*.` = sub-domains); an empty list offers no `web_*` |
| `AGENT_EGRESS_DENY` | _(empty)_ | Hosts always refused; under `denylist` everything else is reachable |
| `A2A_PUSH_ALLOW_HOSTS` | _(empty)_ → public targets only | `host` / `host:port` entries that may be non-public push targets; checked at registration and again before every POST |
| `ARIA_WEB_SEARCH_URL` | _(empty)_ → `web_search` unavailable | Endpoint template with `{query}`; must itself be publicly reachable and still needs the egress policy to allow it |
| `ARIACOMPUTE_BROWSER_ENGINE` | `chromium` | Engine a browser run starts with; unrecognized values fall back instead of failing boot |

### Behaviour changes

- Under the default `deny_all`, `web_fetch` / `web_search` are no longer offered. A
  deployment that wants them sets `AGENT_EGRESS_MODE=allowlist` with entries (or `denylist`).
- A public hostname that resolves to an internal address is refused even when the egress
  policy allows the name — the policy picks *who* may be reached, the resolver decides
  *whether* the answer is public.
- `browser_navigate` refuses non-`http(s)` schemes and loopback / private / link-local
  targets, and `browser_*` now appears on every provider. A deployment without a Docker
  daemon reaches the tool and gets a spawn error, instead of "unknown tool".
- A deployment that pushes A2A callbacks into its own network must list those hosts in
  `A2A_PUSH_ALLOW_HOSTS`; empty means public targets only.

### Validation

`cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`,
the same clippy run with `--all-features`, `cargo test --workspace` (1441 passed) and
`cargo test --workspace --all-features` (1442 passed) are green. `./scripts/coverage.sh`
passes both passes: `38069/38082` measured lines, 13 closing-delimiter artifacts,
`38069/38069` included lines (100.00%) and no `LCOV_EXCL_LINE` opt-outs; the `web` pass
reports 122 source files, including `dns_guard.rs` with all 160 instrumented lines covered.
The new `every_sandbox_provider_gets_a_servable_browser_family` builds a run for each
provider, asserts `browser_navigate` is offered *and* owned by a handler, and that a
loopback target is still refused before any container is ensured. The env sentinel was
verified by temporarily renaming a `.env.example` line (fails, then passes after restore).

## The same port is also an A2A remote agent

`aria-agent-cloud` spoke one protocol face: the OpenAI beta Agents API. An orchestrator such as
agenthub cannot register that as a remote agent — it discovers peers from a public Agent Card and
drives them over A2A JSON-RPC. The process now speaks that too (ADR-0028): same port, same key,
same session store. It is a second projection rather than a rewrite — `/v1/agents/**`, the frozen
SSE envelope and the SDKs are untouched, and no permission code was added (`write` covers
`message/*`, `cancel`, `resume` and push `set`; `read` covers `get`, push `get` and the replay).

### Highlights

- **A pure protocol crate** — `aria-agent-a2a` (no axum, no sqlx, no I/O) holds the card and task
  types, the JSON-RPC envelope and code table, `Last-Event-ID` parsing and RFC 3339 helpers.
  `protocolVersion` is `1.0.0`. The card carries the agent name and the `A2A_CARDS_FILE`
  description/skills — never `instructions`, credentials, principals or sandbox names — and it does
  not advertise the native tool families, because the default dsh harness runs its own tools inside
  the container.
- **Cards are public, methods are not** — `/.well-known/agent-card.json` (aliases `agent.json` and
  `/a2a/agent-card`) and `/v1/agents/{id}/agent-card.json` are merged *after* `require_auth`, like
  `/healthz`; the JSON-RPC and stream routes sit *before* it, so every method inherits Bearer auth
  and is re-checked for scope inside the dispatcher. An unknown agent is
  `404 {"error":{"code":"agent_not_found"}}`; with `A2A_DEFAULT_AGENT` unset the well-known card
  answers the same code while the per-agent routes keep working.
- **Method errors travel inside HTTP 200** — a non-2xx reads as `resource_unreachable` to the
  caller, so `-32001`…`-32008` arrive as a JSON-RPC error object whose `error.data.code` carries the
  machine name (`task_not_found`, `invalid_state_transition`, …). Only a malformed envelope is
  `400`; a missing or bad token is `401`, a missing scope `403 insufficient_scope`.
- **`contextId` is a session, and a context holds one live task** — it maps to `agent_sessions.id`,
  so an A2A conversation reuses that dsh session's container and volume *and* shows up in the
  console as an ordinary turn. A second `message/send` into a busy context is `-32005`, not two
  interleaved runs; an unknown context mints a new `sess_<uuid>`.
- **`tasks/cancel` destroys the container** — the state is CASed first, the parked decision is
  released, the run is aborted, and `cancel_harness` evicts the session runtime (`DshPool::evict`),
  so the sandbox transport destroys the container while the volume survives for the next prompt.
  `fail_orphans` closes rows stranded by a restart.
- **The stream replays** — `GET /a2a/stream?task=&since=` honours `Last-Event-ID` and then follows
  the live task; frames are plain SSE (no JSON-RPC envelope) and carry both `kind` and the legacy
  `event`. Token deltas are broadcast only and never persisted, so a reconnect gets status, tool
  spans and the final artifact.
- **HITL parks the task** — `PausingHitl` answers both seams (approval and question).
  `tasks/resume` reads `metadata.decision`; any other text is a `-32602` mismatch and the task
  **stays** `input-required`, never an implicit denial. Native injects the same object as
  `ApprovalBroker` / `UserQuestions`; dsh reaches it through the `sessionId` that `SessionTag`
  injects.
- **Push callbacks stay small** — `tasks/pushNotification/set|get`, or the `configuration` block of
  `message/send`, registers an `http(s)` URL with no `user:pass@`; redirects are not followed, each
  delivery gets 5 s and one retry, and a failure is recorded in `push_last` instead of rolling the
  task back.
- **Storage** — `migrations/0010_a2a_tasks.sql` adds `a2a_tasks` and `a2a_task_events` (coarse
  frames only, `principal_id`-scoped in every query). An in-memory provider covers the same
  semantics offline.

### Configuration

| Variable | Default | Meaning |
| --- | --- | --- |
| `A2A_DEFAULT_AGENT` | _(empty)_ | Agent behind `POST /a2a` and the well-known card; empty answers `agent_not_found` while `/v1/agents/{id}/a2a` keeps working |
| `A2A_PUBLIC_URL` | `http://127.0.0.1:<port>` | Origin callers reach this server on; the card advertises `{A2A_PUBLIC_URL}/a2a`. A card cannot be derived from a proxied request, so set it in any real deployment |
| `A2A_CARDS_FILE` | _(empty)_ | Optional camelCase JSON replacing the card's `description` and `skills`; a malformed file fails boot instead of being ignored |

### Breaking changes

- `AppState` gained `a2a` and `cancel_harness`; a literal constructor outside this crate must add
  `a2a: A2aState::disabled()` and `cancel_harness: None`.
- `A2aRuntime::open` returns `Result<TaskChannel, ContextBusy>`: a caller must decide what a busy
  context means instead of interleaving two runs.

### Validation

`cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`,
`cargo test --workspace` (1386 passed) and `./scripts/coverage.sh` (every included line covered:
37218/37218) all pass. Against a real `pgvector/pgvector:pg16` container the cloud suite is 318
passed, including both `a2a::pg` tests and migration `0010` creating both tables. A curl smoke on a
real Postgres read the public card without a key, got `401` without a bearer and an HTTP-200
`-32001` for an unknown task, replayed the stream, completed a real `message/send` (`pong`) from
inside the dsh container through the thinking-filter proxy, and cancelled a live task that ended
`canceled` with exactly one container destroyed; `scripts/test-api.sh` is 38/38. `just dsh-e2e` ran
real gateway turns on a host dsh (3 passed), and the same prompt completed under
`AGENT_HARNESS=native` over both `/a2a` and `/v1/agents/sessions/{id}/events`.

## dsh runs in a container now

The default turn runtime used to be a **host child process**: `dsh --profile sdk` executed the
model call *and* its own tools on the same filesystem as the control plane, with dsh's
`workspace-write` permission preset as the only boundary — a logical rule, not a filesystem one.
ADR-0027 moves that session into a container, and it is on by default.

### Highlights

- **A session container, not a command container** — the sandbox seam gained `exec_attached`
  (one long-lived `exec` with duplex stdin/stdout), `copy_in` (tar upload) and `has_image`;
  `ExecSpec` gained `mounts`, `hardening` and `resources`. Existing backends keep compiling
  because every new `Sandbox` method defaults to `Unsupported`.
- **Keep-alive + attach (form F2)** — `attach_container` was rejected: Docker's
  `NewlineLogOutputDecoder` assumes a tty, but the harness speaks 8-byte-framed JSON-RPC.
  Instead the container runs `while true; do sleep 3600; done`, the workspace is prepared inside
  it, and only then is `dsh --profile sdk` attached. The old one-hour cap is gone: the container
  lives exactly as long as the session.
- **Named volume, not a bind mount** — the cloud talks to the daemon over
  `/var/run/docker.sock` (DooD), so a bind source would resolve on the *daemon's* host. Sessions
  live on `aria-dsh-<tenant>-<session>`, which is why a resumed session finds its state after an
  idle reap **and** after a container rebuild. `DSH_SANDBOX_MOUNT=bind` exists for deployments
  that do share a filesystem with the daemon.
- **Fail-closed** — `DSH_SANDBOX` defaults to `1`; a missing image (nothing pulls), an
  unpreparable workspace, a refused catalog upload or an unattachable harness aborts the boot or
  destroys the container. There is no silent host fallback, because that would turn "sandboxed"
  into an unchecked claim. `DSH_SANDBOX=0` is the explicit, logged escape hatch.
- **The thinking filter learns about containers** — a container's `127.0.0.1` is the container,
  so `DSH_THINKING_FILTER_BIND` chooses where the proxy listens and `DSH_THINKING_FILTER_URL` is
  the address the harness dials. Enabling the filter while sandboxed without a reachable,
  non-loopback URL fails at boot instead of failing the first turn.
- **A separate budget** — the harness container is not a shell command: it gets its own
  `DSH_SANDBOX_CPUS/MEMORY/PIDS` (default 1 CPU / 1 GiB / 512 pids), joins the governed egress
  network with tenant/session labels, and receives `GATEWAY_*` plus the proxy variables through
  the allow-list — never the host environment.
- **`SandboxShell` owns its timeout** — a command that exceeds its `timeout_ms` is reported as
  `Unavailable`, and the container is destroyed on every path, including the timeout path.
- **A buildable image** — `docker build --target sandbox` produces it (venv dsh symlinked to
  `/usr/local/bin/dsh`, uid 10001, `WORKDIR /aria` so runc never creates a root-owned directory
  inside the session mount). The stage stays first, because the legacy builder would otherwise
  compile the whole workspace for `--target sandbox`, and its pip step defaults to a PyPI mirror
  with resume enabled — the ~100 MB runtime wheel did not finish from pypi.org on a consumer link.

### Configuration

| Variable | Default | Meaning |
| --- | --- | --- |
| `DSH_SANDBOX` | `1` | Containerise the harness; boot fails if the image or workspace is unusable |
| `DSH_SANDBOX_IMAGE` | `ariacompute/agent-dsh-sandbox:latest` | Built by `just sandbox-image` or pulled from the release; the cloud itself never pulls |
| `DSH_SANDBOX_MOUNT` | `volume` | `volume` (`aria-dsh-<tenant>-<session>`) or `bind` (the directory must be writable by `DSH_SANDBOX_USER`) |
| `DSH_SANDBOX_ROOT` / `DSH_SANDBOX_BIN` | `/aria/session` / `/usr/local/bin/dsh` | Container-side mount point and executable |
| `DSH_SANDBOX_VOLUME_PREFIX` | `aria-dsh` | Volume name prefix |
| `DSH_SANDBOX_CPUS` / `DSH_SANDBOX_MEMORY` / `DSH_SANDBOX_PIDS` | `1.0` / `1g` / `512` | Harness container budget |
| `DSH_SANDBOX_USER` / `DSH_SANDBOX_HARDEN` | `10001:10001` / `1` | Non-root user; drop all caps + `no-new-privileges` |
| `DSH_THINKING_FILTER_BIND` / `DSH_THINKING_FILTER_URL` | `127.0.0.1:0` / _(empty)_ | Where the filter listens / the container-reachable address |

### Breaking changes

- `build_host_config(res, runtime, spec: &ExecSpec)` replaced its `network: Option<&str>`
  argument; out-of-tree callers must pass the spec (mounts, hardening and limits are read from
  it).
- `DshConfig` gained `session_root`, `session` and `sandbox`; build it with
  `DshConfig::for_session_like(..)` or `..Default`-style construction.
- `DSH_SANDBOX` defaults to on: a deployment with a `dsh` harness now needs the image locally.
  Set `DSH_SANDBOX=0` to keep the previous host-process behaviour (and its weaker boundary).
- An explicitly empty `DSH_SANDBOX_IMAGE` / `DSH_SANDBOX_BIN` / `DSH_SANDBOX_VOLUME_PREFIX` is
  now an error instead of falling back to the default.

### Residual risks (recorded in ADR-0027, not solved here)

- `EGRESS_MODE=network` removes the default route; whether dsh honours `HTTPS_PROXY` there is
  unverified, and the filter proxy would need a sidecar.
- `cap_drop=ALL` may break dsh's own internal sandbox; `DSH_SANDBOX_HARDEN=0` is the fallback.
- 1 GiB is a first guess: raise `DSH_SANDBOX_MEMORY` if a real turn is OOM-killed.
- Credentials reach the container as environment variables, so `docker inspect` shows them.
- The harness container is not metered by `QuotaGuardSandbox`.

### Validation

`cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`,
`cargo test --workspace` (1290 passed) and `./scripts/coverage.sh` (every included
line covered: 35073/35073; measured 99.98% with 7 closing-delimiter artifacts,
which carry no statement) all pass. `just sandbox-image` builds the 650 MB image,
the Docker primitives' gated pair (`ARIA_E2E_DOCKER=1`, 2 tests) passes against a
real daemon, and `ARIA_DSH_SANDBOX_E2E=1` completes the containerised
`initialize` handshake.

## Recursive self-improvement: the ledger becomes capability

Every task already leaves a `SessionEvent` ledger. RSI (ADR-0026) folds that
same ledger into diagnosis, turns a diagnosed pathology into a playbook or skill
candidate, scores the candidate by replaying its own history, and publishes it
through a revision-guarded human gate. No second event stream, no background
daemon and no hot swap. The ledger and diagnosis are **on by default**; the one
step that spends money (the real re-run) stays off until asked for.

### Highlights

- **Pure kernel in `aria-agent-core`** — `session::insight` folds records into
  `EfficiencyReport` / `TurnInsight` / `Pathology` with per-finding evidence
  (`seq`, tool, turn). Six named pathologies (repeated tool failure, retry storm,
  approval-denied loop, compaction churn, step-budget exhaustion, repeated
  tool-argument repair) are reported instead of a bare score, and one report is
  capped by `max_records` / `max_turns` with an explicit `truncated` flag.
- **Additive event contract** — `SessionEvent::ItemDone` gained
  `latency_ms: Option<u64>` with `#[serde(default)]`; no variant was added, so
  JSONL written earlier still parses and the frozen SSE envelope is unchanged.
  When a harness does not measure timing, the report simply uses its step/retry
  dimensions instead of failing.
- **`ChainPersistence`** — one append fans out to several sinks in order: the
  first is authoritative (its failure fails the append so `SessionRecorder`
  retries), later sinks are best effort. In the cloud the title projection stays
  first and the RSI ledger is the optional second sink, so a ledger problem never
  turns a completed turn into a failed one.
- **New crate `aria-agent-rsi`** (`publish = false`, depends on
  `aria-agent-core` only) — `RsiLedger` (dedupe per `(principal, session, seq)`,
  bounded window), `DeterministicReflection` (pathology → candidate rule table
  with scope and parameter list, **zero model calls**), replay `validate` (a gain
  below `min_score_gain` discards the candidate), `PlaybookEngine`
  (`current` / `propose` / `promote` / `list_versions`), `FilesystemSkillSink`
  and single-flight `RsiSweep` (a concurrent call reports `busy`).
- **Two new seams** — `rsi` (`ReflectionEngine`) and `playbook`
  (`PlaybookStore`), registered in `SeamKey::ALL`; unregistered keys still fail
  at boot with `UnknownSeam`, and `NoReflection` / `NoPlaybooks` fail closed.
- **Cloud surface** — `GET /v1/rsi/status`, `POST /v1/rsi/sweep`,
  `GET /v1/rsi/reports` + `/{id}`, `GET /v1/rsi/proposals`,
  `POST /v1/rsi/proposals/{id}/promote|discard`,
  `GET /v1/rsi/playbooks/{key}` + `/versions`,
  `POST /v1/rsi/playbooks/{key}/adapt`. With RSI off,
  `POST /v1/rsi/sweep` answers `503` (reads stay available); a stale
  `expected_revision` is `409` (the candidate stays pending); an unadapted
  cross-tenant copy is `422` and creates nothing; non-admin adaptation is `403`;
  unknown ids are `404`. Wire views never carry `principal_id`.
- **Storage** — `migrations/0009_rsi.sql` adds `rsi_reports`, `rsi_proposals`,
  `rsi_playbooks` and `rsi_reruns` (idempotent, `principal_id`-scoped). Every query filters on the
  tenant, promotion runs in one transaction, and
  `UNIQUE (principal_id, domain, key, revision)` makes a racing promotion fail on
  the constraint instead of overwriting a reviewer's work. An in-memory provider
  covers the same semantics offline.
- **Real re-run gate** — `ModelRerunProbe` replays one recorded task through an
  actual model call with the candidate playbook applied. It is tool-free by
  design, so a validation cannot become a second production incident, and every
  attempt writes a receipt to `rsi_reruns` (prompt/completion tokens, model
  round-trips, tool calls = 0, duration, verdict). A timeout, a model error, an
  empty answer or an unwritable receipt is never a pass. It stays off by default
  (`AGENT_RSI_REAL_RERUN`) because it costs model calls.
- **Reuse, not hot swap** — a promoted playbook is a new **version** read at the
  next turn; a promoted skill lands in the shared catalog
  (`AGENT_RSI_SKILLS_DIR`, default `~/.ariacompute/skills`), which is exactly the
  directory `FilesystemSkills` scans and every dsh workspace links to (symlink on
  Unix, copy elsewhere, skipped when empty). A running session's system prompt is
  never rewritten.

### Configuration

| Variable | Default | Meaning |
| --- | --- | --- |
| `AGENT_RSI_ENABLED` | `true` | Master switch. `false`: no ledger, no sweep, no timer, and turns keep a single persistence sink |
| `AGENT_RSI_AUTO_PROMOTE` | `false` | Publish validated candidates without asking a human (trusted deployments only) |
| `AGENT_RSI_SWEEP_SECS` | `0` | In-process sweep interval; `0` leaves sweeps to external cron via `POST /v1/rsi/sweep` |
| `AGENT_RSI_SWEEP_THRESHOLD` | `3` | Unhealthy turns accumulated before a sweep is due |
| `AGENT_RSI_DOMAIN` | `default` | Domain the in-process timer sweeps |
| `AGENT_RSI_SKILLS_DIR` | `~/.ariacompute/skills` | Shared catalog: RSI writes it, `FilesystemSkills` reads it, dsh links it |
| `AGENT_RSI_REAL_RERUN` | `false` | Real re-run gate: one tool-free model call per validation, receipted in `rsi_reruns` |
| `AGENT_RSI_RERUN_TIMEOUT_MS` | `600000` | Deadline for one re-run; a timeout is `inconclusive`, never a pass |

### Breaking changes

- Out-of-tree `SessionEvent::ItemDone` struct literals must now set
  `latency_ms` (usually `None`). The wire format stays backward compatible; only
  the literal gains a field.
- `RsiConfig::default().enabled` is now `true`, and the binary reads
  `AGENT_RSI_ENABLED` with a `true` default. Deployments that relied on "unset
  means off" must set `AGENT_RSI_ENABLED=false` to keep the old cost profile.
- `DshConfig` gained a `skills` field; out-of-tree struct literals must add it
  (use `DshConfig::for_session(..)` or `..Default`-style construction).

### Validation

`cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets
-- -D warnings`, `cargo test --workspace` (1150 passed) and
`./scripts/coverage.sh` (every included line covered: 31650/31650; measured
99.93% with 23 closing-delimiter artifacts, which carry no statement) all pass.

## Unified model gateway configuration

`GATEWAY_BASE_URL` / `GATEWAY_API_KEY` / `GATEWAY_MODEL` now configure model
access for both `AGENT_HARNESS=dsh` and `native`. The separate
`DEEPSEEK_BASE_URL` / `DEEPSEEK_API_KEY` variables are removed, and `GATEWAY_*`
no longer falls back to `OPENAI_*`. For dsh, the gateway values are bridged into
its allow-listed child environment; the model id is taken from `GATEWAY_MODEL`
when set.

## Governed execution: one egress boundary, audit, metering and credentials

Every outbound request now crosses a single boundary that decides, substitutes and
records (ADR-0025). `AGENT_EGRESS_ENFORCEMENT=network` makes that boundary the
*only* route out: sandboxes run on an `internal` Docker network whose sole
reachable peer is a secretless proxy (ADR-0024).

### Highlights

- **Four new seams** — `egress`, `audit`, `metering` and `credentials`. Each has a
  no-op default that refuses (`DenyAllEgress`, `NoAuditConfigured`,
  `NoMeteringConfigured`, `NoCredentials`) instead of allowing, so missing wiring
  fails closed.
- **`aria-agent-governance`** — `EgressGateway` (decide → substitute
  `${credential}` → audit → meter), `LocalForwardProxy` (HTTP/1.1 absolute-URI
  forwarding plus blind `CONNECT`), `JsonlAuditSink` (UTC day files, retention
  purge, NDJSON export), `MeteringLedger` + `QuotaGuardSandbox` (a refused
  reservation rolls the container back), `GovernanceProjector` (projects tool
  output for the model only; events keep the raw result), `FileCredentialStore`
  (ChaCha20-Poly1305 at rest, rotation deadlines, header stubs) and idle detection
  over five independent signals.
- **`aria-agent-egress-proxy`** — a separate image that holds no secrets and
  writes no disk. It implements the same seams over `/internal/egress/*`, so
  decision, redaction and audit semantics are reused rather than reimplemented.
  Identity is the peer IP, resolved from container labels (`aria.tenant_id` /
  `aria.session_id`) and cached 10s / 4096 peers; an unknown peer is refused, and
  a `principal_id` that does not own that IP is rejected — a compromised proxy
  cannot cross tenants.
- **Fail boot, never downgrade** — in `network` mode the service creates the
  network, starts the proxy, attaches it to the control-plane network and probes
  health before serving. Any failure exits with the next action ("run in a
  container, or use `enforcement=proxy`").
- **Structural coverage** — the wrapper is applied where the runtime is assembled
  (`Agent::with_*`) and to the browser backend's inner Docker sandbox, so `shell`,
  `job_*`, the loop and `browser_*` all land on the internal network. `term_*` is
  unregistered (host PTY, no container network can cover it), `cube` refuses a
  custom network and labels but forwards the proxy environment, and a restored
  checkpoint joins the same network with the authenticated tenant label.
- **Cloud surface** — `/v1/governance/*`: policy revisions (stale writes are
  `409`), audit + NDJSON export, usage, status (enforcement mode + proxy health),
  credential metadata (when a store is configured), and checkpoints with restore.
  Four `principal_id`-scoped tables (`egress_policies`, `audit_events`,
  `usage_events`, `sandbox_checkpoints`) are created with `CREATE TABLE IF NOT
  EXISTS`, so an existing database needs no manual step; credentials stay in the
  encrypted on-disk store.
- **Observability** — the proxy is not a compose service, so `docker network ls`
  shows the internal network and `docker ps` the sidecar; a denial reaches the
  model as `egress is deny-by-default and x is not on the allowlist (policy rN)`
  instead of a timeout.

### Configuration

| Variable | Default | Meaning |
| --- | --- | --- |
| `AGENT_EGRESS_MODE` | `deny_all` | `deny_all` \| `allowlist` \| `denylist` |
| `AGENT_EGRESS_ALLOW` / `AGENT_EGRESS_DENY` | *(empty)* | host patterns; `*.` matches sub-domains |
| `AGENT_EGRESS_ENFORCEMENT` | `proxy` | `proxy` \| `network` \| `off` (needs `AGENT_ALLOW_UNENFORCED_EGRESS=1`) |
| `AGENT_EGRESS_NETWORK` / `AGENT_EGRESS_PROXY_URL` | `aria-egress` / `http://aria-egress-proxy:8080` | internal network and the address reachable from a sandbox |
| `EGRESS_PROXY_IMAGE` / `EGRESS_PROXY_TOKEN` | — / generated per boot | sidecar image (required for `network`) and the shared token |
| `CONTROL_PLANE_URL` | *(required for `network`)* | how the proxy reaches this service |
| `AGENT_AUDIT_DIR` / `AGENT_AUDIT_RETENTION_DAYS` | `<workspace>/.aria/audit` / `30` | JSONL sink; `0` keeps forever |
| `AGENT_METERING` / `AGENT_COMPRESSION` | `on` / `on` | usage ledger / model-facing projection |
| `AGENT_CREDENTIALS_DIR` / `AGENT_CREDENTIAL_MASTER_KEY` | *(unset → off)* / required when on | encrypted credential store |
| `AGENT_IDLE_TIMEOUT_SECS` | `900` | `0` disables suspension |

### Breaking changes

- `ExecSpec` gained `network` and `labels`, so out-of-tree struct literals no
  longer compile; build with `ExecSpec::command(..)` and set the new fields.
- An `allowlist` policy with no hosts denies every request at call time (it boots
  fine); `deny_all` is the explicit way to say that.
- `network` enforcement refuses to start without `EGRESS_PROXY_IMAGE`,
  `CONTROL_PLANE_URL` and a running proxy.

### Validation

`cargo fmt --all -- --check`, `cargo clippy --locked --workspace --all-targets
-- -D warnings`, `cargo test --locked --workspace` (941 passed) and
`./scripts/coverage.sh` (99.95% lines, 25127/25140; the remainder is either a
documented `// LCOV_EXCL_LINE` opt-out or a closing-delimiter artifact) all pass.

## Rust / Swift / Kotlin SDKs are cloud API clients

The UniFFI surface no longer embeds the runtime: `ariacompute-agent` is now a
thin HTTP client for the beta Agents API, with the same vocabulary as the
JS/Python SDKs. Device binaries carry no loop, sandbox, tool family or model key
(ADR-0025).

### Highlights

- **New surface**: `AriaAgent` (`createSession`, `session`, `run`,
  `runStreamed`), `Session` (`memorize` / `recall` / `itemsJson` / `turnsJson` /
  `titleJson`), `AriaAgentConfig`, `ClientOptions`, `MemoryConfig`, `RunResult`,
  `TokenUsage`, `StreamEvent`, `StreamListener`, `AriaError`.
- **Removed**: the in-process runtime, `create_agent_for_tenant[_with]`,
  `sandbox_provider` / `permission_preset` / `approval_mode`, and the embedded
  context store.
- **Memory** still supports `cloud` (session memory REST), `local` (aria memo
  CLI) and `both`; a missing CLI is an actionable config error.
- **Errors** are typed (`config` / `auth` / `network` / `api` / `unknown`) with
  the HTTP status on `api`.
- **Streaming** delivers every `agent.*` frame to a `StreamListener` and honours
  `maxTurns`; an empty stream is an error, never an empty answer.
- **Cross-SDK parity**: JS and Python enforce the same contracts — an empty stream
  is an `unknown` error, an unknown memory backend is `config`, `local` memory
  rows use the `key: value` convention (so aria memo rows are interchangeable
  between the SDKs and the CLI), and `maxTurns` is worded the same way.
- Bindings regenerated with `just ffi` — Swift/Kotlin callers migrate to the new
  names (README examples updated).

## DeepSeek Harness as the default turn runtime

Turns are now executed by **DeepSeek Harness (dsh)** by default: `dsh` runs as an
external child process (`--profile sdk`) over newline-delimited JSON-RPC on
stdio, so the turn loop, model call and tool execution are dsh's, while this
workspace keeps the Cloud API, memory, tenancy and the frozen streaming envelope.

### Highlights

- **`agent_loop` is a real seam**: `AgentLoop` + `LoopContext`; the previous loop
  moved verbatim into `NativeLoop` and stays available as
  `AGENT_HARNESS=native` (ADR-0019).
- **`aria-agent-dsh`**: stdio transport with an 8 MiB frame cap and drained
  stderr, JSON-RPC client with timeouts and fail-closed server requests, per
  session runtime pool (handshake once, idle TTL, hard capacity), and one pure
  mapping module from dsh notifications to `AgentEvent` / `SessionEvent`.
- **Approvals and questions are bridged** to the installed seams; a missing
  provider denies with the reason instead of allowing. Each session gets its own
  `DSH_HOME` and workspace; the child environment is an allow-list.
- **Seam contract aligned with dsh**: four roles (`core`/`seam`/`bundle`/
  `service`), dsh spellings accepted as aliases (`approval`, `terminals`,
  `spillStore`, …), registration order = precedence, and `dispose` releases
  providers in reverse assembly order. `service` keys reject providers.
- **New tasks**: `just dsh-smoke` (scripted fake runtime, offline) and
  `just dsh-e2e` (one live turn; skips loudly without `ARIA_DSH_E2E=1`, `dsh` and
  a provider key).

### Configuration

| Variable | Default | Meaning |
| --- | --- | --- |
| `AGENT_HARNESS` | `dsh` (cloud binary) | `dsh` or `native` |
| `DSH_BIN` | `dsh` on `PATH` | runtime executable |
| `DSH_HOME_ROOT` | `.aria/dsh` | per-tenant/per-session home root |
| `DSH_POOL_MAX` | `8` | live runtimes per tenant |
| `DSH_IDLE_TTL_SEC` | `900` | idle reap window |
| `DEEPSEEK_BASE_URL` / `DEEPSEEK_API_KEY` | — | OpenAI-compatible provider |
| `ARIA_AGENT_HARNESS` | `native` | native SDK opt-in to `dsh` |

## Earlier: capability-seam runtime, no vendored harness

This release replaces the codex-derived single-loop harness with a composable
agent kernel. Every capability is a named seam with a default provider; the
Cloud API (OpenAI beta Agents compatible), the UniFFI surface and the JS/Python
SDKs remain the only public exits.

### Highlights

- **Plugin kernel** (`aria-agent-plugin`): `PluginManifest`, `SeamKey`,
  `SeamRole` and a `Registry` builder. Assembly topo-sorts `requires`, rejects
  duplicate ids, duplicate `core` providers, missing dependencies and cycles,
  then freezes the result. `Agent::with_handlers` resolves every seam once, so
  no registry lookup happens on the hot path (ADR-0014).
- **One tool pipeline**: resolve → permission preset → approval → dispatch →
  post-process. With no approval provider the call is refused as `unavailable`
  and the reason is fed back to the model; oversized results are truncated and
  spilled. `fs` / `shell` / `jobs` share a single sandbox root, and `web_fetch`
  applies an SSRF guard, redirect and body caps, and a content-type allowlist
  (ADR-0016).
- **Session event stream** as the single source of truth: `SessionEvent`
  (`turn_started`, `step`, `item_*`, `text_*`, `approval`, `usage`, `compacted`,
  `title_set`, `turn_*`), `SessionRecorder` with batched flush and retry, and
  `SessionProjection::replay`. Local sessions are JSONL; cloud tables are a
  projection. Usage comes from the provider when available, with a local
  estimate as fallback; context overflow triggers one compaction and one retry
  (ADR-0015).
- **Titles everywhere**: a deterministic first-prompt title (written once) with
  an optional async provider override. `run`, `run_stream` and
  `run_event_stream` all record the same turn vocabulary and flush the title
  before the model call, so a delegated child gets a titled, addressable
  session. `GET /v1/agents/sessions/{id}/title` reads the projection; child ids
  (`<parent>::sub::<id>`) are authorised through their parent tenant.
- **Orchestration** (`aria-agent-orchestrator`): in-process sub-agents with
  namespaced child sessions, a concurrency cap and cached `wait`; agent teams
  as validated task DAGs with dependency-gated claims; scheduled jobs that
  advance `next_run_ms` before running under a single-flight ticker (ADR-0017).
- **Real-socket E2E suite**: the production axum router is bound to an ephemeral
  loopback port and driven by a real HTTP client, covering the beta Agents
  lifecycle, SSE frames, tool calls, tenant isolation, memory and error paths.
  Postgres/pgvector and Docker scenarios skip with a reason when their
  dependency is absent.

### New crates

- `aria-agent-plugin` — manifest, registry, assembly validation, frozen handle.
- `aria-agent-tools` — fs, shell, jobs, terminal (`pty`, off by default),
  skills, web (`web`, off by default), ask_user, plan, todo and memo families;
  memo tools moved out of `aria-agent-core`.
- `aria-agent-orchestrator` — `subagent_*`, `team_*` and `schedule_*` tools.

`aria-agent-core` was split into `agent_loop`, `prompt`, `token_meter`, `seams/*`
and `session/*`; it still does not depend on any store implementation.

### Cloud API & SDK

- New migrations `0006_scheduled_jobs`, `0007_agent_teams`, `0008_session_titles`
  (idempotent, `principal_id`-scoped).
- New routes: `/v1/agent-teams`, `/v1/scheduled-jobs` and
  `GET /v1/agents/sessions/{id}/title`; orchestrator tools are wired per
  principal, and sub-agents use a child-agent factory with delegation depth one.
- SSE adds `agent.turn.approval.requested`, `agent.turn.approval.resolved` and
  `agent.turn.usage`; existing frames and the terminal-event semantics are
  unchanged.
- `SdkAgentConfig` gains `permission_preset` and `approval_mode`; Swift/Kotlin
  bindings were regenerated with `just ffi`. JS and Python decode the new
  frames and expose `result.usage` (`TokenUsage`).

### Breaking changes

- The `codex` submodule, all codex git dependencies, the exact `rama-*` pins,
  the `[patch.crates-io]` section, `CodexSandbox` and
  `SandboxProvider::Codex` are gone (ADR-0018).
- `sandbox_provider = "codex"` is a hard configuration error, with no silent
  fallback; docker is the default and kata/cube/browser remain selectable.
- A deployment without an approval provider now refuses mutations instead of
  implicitly allowing them; unattended writes require `approval_mode = auto`
  plus an explicit write preset.
- The deprecated `Agent::new` / `with_model` / `with_sandbox` constructors remain
  as thin wrappers. The `shell` tool name and its argument shape are unchanged.

### Validation

`cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`,
`cargo test --workspace` (641 passed), `just e2e` (5 passed; DB/Docker cases skip
without their dependencies), `just ffi`, `just sdk-js-test` (53 passed) and
`just sdk-py-test` (30 passed) all succeed.
