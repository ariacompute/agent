# Agent platform task runner.
# Usage: just <recipe>

egress-proxy-image-name := "ariacompute/agent-egress-proxy:local"
# Target architecture for the offline wheel closure; override with
# `just dsh-wheel-arch=aarch64 ...`.
dsh-wheel-arch := "x86_64"

# Build all rust crates.
build:
    cargo build --workspace

# Full pre-merge gate: build + clippy + tests. The `--all-features` run is the
# only command that compiles every feature combination (v9 F4: a `pty` test used
# to fail there without any gate noticing).
check: build
    cargo clippy --workspace --all-targets
    cargo test --workspace
    cargo test --workspace --all-features

# Run all rust tests.
test:
    cargo test --workspace

# The `web` feature is off by default, so its provider is never compiled by
# `test`; this is the only command that type-checks and exercises it.
test-web:
    cargo clippy -p aria-agent-tools --all-targets --features web -- -D warnings
    cargo test -p aria-agent-tools --features web

# Real-socket E2E suite. DB/Docker scenarios skip when their dependency is
# absent; set DATABASE_URL for the Postgres case and ARIA_E2E_DOCKER=1 for the

# Docker case (requires a cached alpine:latest image).
e2e:
    cargo test -p agent-tests --test e2e_http

# Standalone `docker compose` deployment from the committed `.env.example`.
# Always renders the stack; ARIA_E2E_COMPOSE=1 also boots it (needs cached
# `ariacompute/agent-cloud`, `pgvector/pgvector:pg16` and the sandbox image).
e2e-compose:
    cargo test -p agent-tests --test e2e_compose -- --nocapture

# Sandbox image for the dsh runtime (ADR-0027). Built once; the cloud never
# pulls it, so a missing image fails boot with this command in the message.
sandbox-image:
    docker build --target sandbox -t ariacompute/agent-dsh-sandbox:latest .

# Base image for air-gapped sandbox builds (apt runs once on a connected host).
sandbox-base-image:
    docker build -f Dockerfile.sandbox-base -t ariacompute/agent-dsh-sandbox-base:latest .

# Air-gapped sandbox image from `vendor/dsh-wheels` (run `offline-wheels` first).
sandbox-image-offline:
    docker build --target sandbox \
        --build-arg DSH_BASE_IMAGE=ariacompute/agent-dsh-sandbox-base:latest \
        --build-arg DSH_OFFLINE=1 \
        -t ariacompute/agent-dsh-sandbox:latest .

# Download the sandbox-image wheel closure (Debian py3.11).
offline-wheels:
    # pip does not expand 2_28 into older tags; pass both so pydantic-core resolves.
    python3 scripts/offline_bundle.py wheels --out vendor/dsh-wheels \
        --platform manylinux_2_28_{{dsh-wheel-arch}} \
        --platform manylinux2014_{{dsh-wheel-arch}} \
        --python-version 3.11

# Download the closure for this host's Python (for `DSH_SANDBOX=0`).
offline-wheels-host:
    python3 scripts/offline_bundle.py wheels --out dist/dsh-wheels-host

# Package the default images + image wheels into `dist/offline` (connected host).
offline-bundle:
    python3 scripts/offline_bundle.py collect --bundle dist/offline \
        --platform manylinux_2_28_{{dsh-wheel-arch}} \
        --platform manylinux2014_{{dsh-wheel-arch}} \
        --python-version 3.11

# Verify the bundle's SHA-256 manifest (no Docker required).
offline-verify:
    python3 scripts/offline_bundle.py verify --bundle dist/offline

# Verify, then `docker load` the bundle on the target host.
offline-load:
    python3 scripts/offline_bundle.py load --bundle dist/offline

# Host-mode dsh without network access (`DSH_SANDBOX=0`). Run `offline-wheels-host` first.
dsh-install-offline:
    python3 scripts/offline_bundle.py install-dsh --wheels dist/dsh-wheels-host --venv dist/dsh-venv

# Prepare the golden dsh plugin seed for local verification (ADR-0030).
# Pass `--plugins "file:/abs/path/to/bundle,@scope/name@version"` and optionally
# `--seed-dir <dir> --bin <dsh> --pnpm <abs-pnpm>`.
dsh-plugin-seed *args:
    python3 scripts/offline_bundle.py dsh-plugin-seed --seed-dir dist/dsh-plugin-seed {{args}}

# DeepSeek Harness in a real container: needs DSH_SANDBOX_IMAGE (or the default
# `ariacompute/agent-dsh-sandbox:latest`), a reachable GATEWAY_BASE_URL/GATEWAY_API_KEY and a
# thinking-filter URL the container can reach. Skips loudly when unset.
dsh-sandbox-e2e:
    ARIA_DSH_SANDBOX_E2E=1 cargo test -p aria-agent-dsh --test sandbox_live -- --nocapture

# DeepSeek Harness: spawn a scripted fake `dsh` and verify the JSON-RPC

# handshake + turn framing (offline, no credentials).
dsh-smoke:
    cargo test -p aria-agent-dsh --test stdio -- --nocapture

# DeepSeek Harness live turn. Requires ARIA_DSH_E2E=1, a real `dsh` binary
# (DSH_BIN) and the same GATEWAY_BASE_URL/GATEWAY_API_KEY used by `native`
# (GATEWAY_MODEL optionally pins the model). Skips loudly when unset.
dsh-e2e:
    ARIA_DSH_E2E=1 cargo test -p aria-agent-dsh --test e2e_live -- --nocapture

# Coverage report (writes lcov.info; no gate). The `web`-gated provider is only
# measured by `just cov-check`'s second pass.
cov:
    cargo llvm-cov --workspace --lcov --output-path lcov.info

# Coverage gate: no uncovered included line outside the documented exclusions.
# Runs two passes: the workspace (default features) and the workspace with
# `aria-agent-tools/web` on. The second pass is workspace-wide because a pass
# reports only the packages it selected — `tools/web` also enables
# `aria-agent-core/dns-guard`, whose module must stay in the report (v9 F3).
cov-check:
    ./scripts/coverage.sh

# Refresh the generated snapshot in docs/coverage.md from the two-pass gate.
# CI runs `./scripts/coverage.sh --check-snapshot` to catch a stale snapshot.
cov-snapshot:
    ./scripts/coverage.sh --snapshot

# Postgres/pgvector backends against a real database. Without DATABASE_URL every
# DB test returns early, which proves nothing; start one first, e.g.
#   docker run -d --rm -p 55432:5432 -e POSTGRES_PASSWORD=postgres \
#     -e POSTGRES_DB=aria pgvector/pgvector:pg16
pg-test:
    cargo test -p aria-agent-cloud --lib -- --nocapture

# Generate UniFFI bindings for Swift and Kotlin from the ariacompute-agent crate.
ffi:
    cargo build -p ariacompute-agent
    cargo run -p aria-agent-ffigen

# Run the cloud service (requires Postgres + pgvector; set DATABASE_URL).
cloud:
    cargo run -p aria-agent-cloud

# Run the JS SDK tests (bun).
sdk-js-test:
    cd sdk/js && bun test

# Browser runner unit tests (node --test, no dependencies). Covers the runner
# protocol handshake the control plane enforces and the address rule, against
# the same corpus `crates/aria-agent-browser/tests/runner_rules.rs` feeds to the
# Rust gate.
runner-test:
    node --test crates/aria-agent-browser/docker/runner.test.mjs

# Run the Python SDK tests (stdlib unittest).
sdk-py-test:
    cd sdk/python && python3 -m unittest discover -s tests

# Verify the Maven Central publish gate offline (no Portal credentials/network).
maven-gate-test:
    python3 -m unittest discover -s tests -p 'test_maven_central.py'

# Run the dsh agenthub MCP bridge tests (real stdio subprocess against a stub).
bridge-test:
    python3 -m unittest discover -s tests -p 'test_agenthub_mcp_bridge.py'

fmt:
    cargo fmt --all

lint:
    cargo clippy --workspace --all-targets

# Apply Postgres migrations for the cloud metadata database.
migrate:
    sqlx database create
    sqlx migrate run

# Egress proxy image (network enforcement sidecar, ADR-0024).

# The build context is the repo root because the crate is a workspace member.
egress-proxy-image:
    docker build -f crates/aria-agent-egress-proxy/Dockerfile -t {{ egress-proxy-image-name }} .

# Build the proxy binary only (fast local check, no image).
egress-proxy-build:
    cargo build --release -p aria-agent-egress-proxy
