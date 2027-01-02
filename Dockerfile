# syntax=docker/dockerfile:1

# ----------------------------------------------------------------------------
# Sandbox image for the dsh runtime (ADR-0027)
# ----------------------------------------------------------------------------
# A *separate* target, built once and then only referenced by name:
#
#   docker build --target sandbox -t ariacompute/agent-dsh-sandbox:latest .
#   # or: just sandbox-image
#
# The cloud never pulls it, so a deployment that names a missing image fails at
# boot with the build command in the message. `DSH_SANDBOX_BIN` points at
# /usr/local/bin/dsh, which is why the npm dsh entry point is symlinked there.
#
# This stage stays **first**: the legacy (non-BuildKit) builder executes every
# stage before the one named by `--target`, so putting it after the Rust build
# would make `--target sandbox` compile the whole workspace and need crates.io.
#
# Air-gapped builds reuse a pre-built base (`ariacompute/agent-dsh-sandbox-base:latest`,
# produced by `Dockerfile.sandbox-base`, which bakes Node into `/opt/dsh/bin`)
# and install dsh from `vendor/dsh-npm-cache` with `--build-arg DSH_OFFLINE=1`,
# so neither apt, the Node mirror, nor npm is contacted.
ARG DSH_BASE_IMAGE=debian:bookworm-slim
FROM ${DSH_BASE_IMAGE} AS sandbox

ARG APT_MIRROR=mirrors.aliyun.com
ARG BUILD_PROXY=
ARG DSH_OFFLINE=0
RUN if [ "${DSH_OFFLINE}" != "1" ] && [ -n "${APT_MIRROR}" ]; then \
        sed -i "s|deb.debian.org|${APT_MIRROR}|g" /etc/apt/sources.list.d/debian.sources 2>/dev/null \
        || sed -i "s|deb.debian.org|${APT_MIRROR}|g" /etc/apt/sources.list; \
    fi

RUN if [ "${DSH_OFFLINE}" != "1" ] && [ -n "${BUILD_PROXY}" ]; then \
        printf 'Acquire::http::Proxy "%s";\nAcquire::https::Proxy "%s";\n' \
            "${BUILD_PROXY}" "${BUILD_PROXY}" > /etc/apt/apt.conf.d/95proxy; \
    fi

RUN if [ "${DSH_OFFLINE}" != "1" ]; then \
        apt-get update \
        && apt-get install -y --no-install-recommends \
            ca-certificates \
            curl \
            git \
            python3 \
            ripgrep \
            xz-utils \
        && rm -rf /var/lib/apt/lists/*; \
    fi

# `python3` runs the agenthub MCP stdio bridge mounted into dsh 0.4 sandboxes.
# Populated by `scripts/offline_bundle.py wheels` for air-gapped builds. The
# directory always exists (committed `.gitkeep`), so `COPY` does not fail on a
# normal online build.
COPY vendor/dsh-npm-cache /opt/npm-cache

ARG NODE_VERSION=24.22.3
ARG NODE_MIRROR=https://nodejs.org/dist
# No `=amd64` default: a declared default overrides BuildKit's automatic
# TARGETARCH, so an arm64 build would download the x64 Node tarball.
# `${TARGETARCH:-amd64}` in the RUN below keeps the legacy builder on amd64.
ARG TARGETARCH
ARG DSH_NPM_SPEC=@deepseek-ai/dsh@0.4.1-alpha.2
ARG NPM_REGISTRY=https://registry.npmjs.org
# `dsh` is the npm CLI `@deepseek-ai/dsh`; it needs Node >= 24.22.3. Pin with
# `--build-arg DSH_NPM_SPEC=@deepseek-ai/dsh@X.Y`.
# `DSH_OFFLINE=1` installs strictly from `/opt/npm-cache` and expects Node baked
# into `DSH_BASE_IMAGE` at `/opt/dsh/bin/node` (as `Dockerfile.sandbox-base`
# does); a missing package or Node fails the build instead of silently reaching
# for a registry or mirror.
RUN mkdir -p /opt/dsh \
    && export PATH="/opt/dsh/bin:${PATH}" \
    && if [ -n "${BUILD_PROXY}" ]; then \
        export HTTP_PROXY="${BUILD_PROXY}" HTTPS_PROXY="${BUILD_PROXY}" \
               http_proxy="${BUILD_PROXY}" https_proxy="${BUILD_PROXY}"; \
    fi \
    && if [ "${DSH_OFFLINE}" = "1" ]; then \
        if [ ! -x /opt/dsh/bin/node ] || [ ! -x /opt/dsh/bin/npm ]; then \
            echo "DSH_OFFLINE=1 requires Node >= ${NODE_VERSION} baked into DSH_BASE_IMAGE at /opt/dsh/bin/node; build Dockerfile.sandbox-base on a connected host first" >&2; \
            exit 1; \
        fi; \
    else \
        case "${TARGETARCH:-amd64}" in \
            amd64) node_arch=x64 ;; \
            arm64) node_arch=arm64 ;; \
            *) echo "unsupported TARGETARCH: ${TARGETARCH}" >&2; exit 1 ;; \
        esac; \
        curl -fsSL --retry 3 "${NODE_MIRROR%/}/v${NODE_VERSION}/node-v${NODE_VERSION}-linux-${node_arch}.tar.xz" \
            | tar -xJ -C /opt/dsh --strip-components=1 \
        && /opt/dsh/bin/node --version; \
    fi \
    && if [ "${DSH_OFFLINE}" = "1" ]; then \
        /opt/dsh/bin/npm install --offline --cache /opt/npm-cache --prefix /opt/dsh -g \
            --allow-scripts=@deepseek-ai/dsh-subprocess-local,koffi,node-pty,protobufjs \
            "${DSH_NPM_SPEC}"; \
    else \
        /opt/dsh/bin/npm install --registry "${NPM_REGISTRY}" --prefix /opt/dsh -g \
            --allow-scripts=@deepseek-ai/dsh-subprocess-local,koffi,node-pty,protobufjs \
            "${DSH_NPM_SPEC}"; \
    fi \
    && ln -sf /opt/dsh/bin/node /usr/local/bin/node \
    && ln -sf /opt/dsh/bin/dsh /usr/local/bin/dsh

# Same uid/gid as the control plane image: `DSH_SANDBOX_USER` defaults to it, and
# files created on the session volume stay usable after a restart. `cwd` must
# exist *before* the chown: a fresh named volume is populated from this directory,
# and a root-owned `cwd` would be unwritable by the harness user.
RUN groupadd -g 10001 aria \
    && useradd --create-home --uid 10001 --gid 10001 aria \
    && mkdir -p /aria/session/cwd \
    && chown -R aria:aria /aria

# The harness writes here; the volume is mounted over it at run time.
ENV DSH_HOME=/aria/session/dsh \
    DSH_BIN=/usr/local/bin/dsh \
    PATH=/usr/local/bin:/usr/bin:/bin

# Never set `WORKDIR` to a path *inside* the session mount: runc creates a missing
# working directory as root, so a bind mount (which is not populated from the
# image) would gain a root-owned `cwd` that the capability-less harness user cannot
# write. `prepare()` creates `DSH_HOME` and the workspace as the container user
# instead, and the directory above is what a fresh *named* volume is populated from.
WORKDIR /aria

USER aria

# A session container is normally created with an explicit keep-alive command
# (`Sandbox::spawn`), so this CMD only matters for `docker run` by hand.
CMD ["sh", "-c", "while true; do sleep 3600; done"]


# ----------------------------------------------------------------------------
# Agent Cloud — Dockerfile
#
# Builds the `aria-agent` binary from the `aria-agent-cloud` crate and ships it
# as a lean runtime image. The cloud service needs:
#   * Postgres+pgvector (metadata: agents / runs AND context: context_fragments)
#                                                    -> DATABASE_URL
#   * Gateway API   (model calls via agent-core)      -> GATEWAY_API_KEY
#
# NOTE: conversational context lives in Postgres (`context_fragments`, pgvector),
# so the database image must provide the `vector` extension
# (`pgvector/pgvector:pg16`). The on-device SDK keeps its own embedded store.
#
# ---------------------------------------------------------------------------
# Build & run
# ---------------------------------------------------------------------------
# This image is built once and then run via docker compose. Two equivalent
# flows are supported:
#
#   1) Manual build, then compose up (reuses the pre-built image):
#        docker build \
#          --network=host \
#          --build-arg BUILD_PROXY=http://127.0.0.1:7897 \
#          --build-arg CARGO_MIRROR=sparse+https://mirrors.ustc.edu.cn/crates.io-index/ \
#          --build-arg DOCKER_GID=998 \
#          -f Dockerfile -t ariacompute/agent-cloud .
#        docker compose up
#
#   2) One-shot compose build + run:
#        export BUILD_PROXY=http://127.0.0.1:7897   # optional; empty = direct
#        export CARGO_MIRROR=sparse+https://mirrors.ustc.edu.cn/crates.io-index/
#        export DOCKER_GID=998
#        docker compose up --build
#
# Build-time args (all optional, with defaults baked into the Dockerfile):
#   * BUILD_PROXY  HTTP(S) proxy for apt/cargo/git during the build. Empty => a
#                 direct internet connection. Use `--network=host` (or the
#                 compose `build.network: host`) so the container's 127.0.0.1
#                 reaches the host-side proxy (e.g. Clash on 127.0.0.1:7897).
#   * CARGO_MIRROR  Sparse crates.io index mirror, baked into the builder's
#                 cargo config as a `[source.crates-io] replace-with`. Empty
#                 (default) keeps index.crates.io. Set it where cargo's *bulk*
#                 sparse-index fetch stalls on "Updating crates.io index" for
#                 minutes while `curl https://index.crates.io/config.json`
#                 answers instantly — the index is reachable per request, but
#                 many concurrent TLS handshakes through a proxy/TUN never
#                 finish, and cargo reports an SSL/EOF error only after six
#                 minutes. Example:
#                   --build-arg CARGO_MIRROR=sparse+https://mirrors.ustc.edu.cn/crates.io-index/
#                 Also usable: sparse+https://rsproxy.cn/index/ ,
#                 sparse+https://mirrors.aliyun.com/crates.io-index/ .
#   * DOCKER_GID   GID of the host `docker` group owning /var/run/docker.sock
#                 (default 998). Lets the non-root `aria` user reach the mounted
#                 socket. Get it with `stat -c '%g' /var/run/docker.sock`.
#   * APT_MIRROR  apt archive mirror *host* (default mirrors.aliyun.com). Swap
#                 for mirrors.tuna.tsinghua.edu.cn / mirrors.ustc.edu.cn, etc.
#   * NODE_MIRROR / NODE_VERSION  Node tarball mirror and version (default
#                 https://nodejs.org/dist and 24.22.3) for `@deepseek-ai/dsh`.
#   * NPM_REGISTRY  npm registry for the dsh CLI (default https://registry.npmjs.org).
#   * DSH_NPM_SPEC  Package spec to install (default @deepseek-ai/dsh@0.4.1-alpha.2).
#   * DSH_OFFLINE=1  Install dsh from `vendor/dsh-npm-cache` with `--offline`
#                 and skip the Node download, requiring Node baked into the base
#                 image at `/opt/dsh/bin/node`. Combine with
#                 `DSH_BASE_IMAGE=ariacompute/agent-dsh-sandbox-base:latest`
#                 (`Dockerfile.sandbox-base`, which bakes Node). This skips apt
#                 in the sandbox stage only; the cloud runtime stage runs apt
#                 unconditionally, so air-gapped sites ship that image pre-built.
#   * DSH_BASE_IMAGE  Base image for both the sandbox and cloud runtime stages
#                 (default debian:bookworm-slim). Inject a Node-baked base such
#                 as `ariacompute/agent-dsh-sandbox-base:latest` to use
#                 `DSH_OFFLINE=1` in either stage.
# ---------------------------------------------------------------------------


# ---- Build stage ----
FROM rust:1-bookworm AS builder

# Outbound network proxy so cargo/git can reach GitHub to fetch the
# `ariacompute/codex` fork (the `codex-protocol` / `codex-sandboxing` git deps).
ARG BUILD_PROXY=

# Optional apt mirror to speed up `apt-get update` in regions where the default
# Debian archive (deb.debian.org) is slow/unreachable. Pass the mirror *host*
# only, e.g.:
#   --build-arg APT_MIRROR=mirrors.aliyun.com
# The original `deb.debian.org` host is substituted with this value, so the
# path (/debian, /debian-security) is preserved. Defaults to the Aliyun mirror.
ARG APT_MIRROR=mirrors.aliyun.com
RUN if [ -n "${APT_MIRROR}" ]; then \
        sed -i "s|deb.debian.org|${APT_MIRROR}|g" /etc/apt/sources.list.d/debian.sources 2>/dev/null \
        || sed -i "s|deb.debian.org|${APT_MIRROR}|g" /etc/apt/sources.list; \
    fi

ENV HTTP_PROXY=${BUILD_PROXY} \
    HTTPS_PROXY=${BUILD_PROXY} \
    http_proxy=${BUILD_PROXY} \
    https_proxy=${BUILD_PROXY}

# apt does not reliably honor HTTP_PROXY env vars, so when a proxy is configured
# we write an explicit apt config that routes BOTH `apt-get update` and
# `apt-get install` through it. When BUILD_PROXY is empty this is skipped and apt
# uses a direct connection.
RUN if [ -n "${BUILD_PROXY}" ]; then \
        printf 'Acquire::http::Proxy "%s";\nAcquire::https::Proxy "%s";\n' \
            "${BUILD_PROXY}" "${BUILD_PROXY}" > /etc/apt/apt.conf.d/95proxy; \
    fi

# Build essentials for native deps (sqlx/pg, openssl).
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        pkg-config \
        libssl-dev \
        ca-certificates \
        git \
    && rm -rf /var/lib/apt/lists/*

# Route git's own HTTPS fetches through the proxy only when one is configured.
# An empty proxy is a no-op (git falls back to a direct connection), so the
# build also works in environments without any proxy.
RUN if [ -n "${BUILD_PROXY}" ]; then \
        git config --global http.proxy "${BUILD_PROXY}" \
        && git config --global https.proxy "${BUILD_PROXY}"; \
    fi

# Same for cargo: it already honors HTTP_PROXY/HTTPS_PROXY env vars, but we also
# write an explicit cargo config so registry + git (codex fork) fetches go
# through BUILD_PROXY deterministically. CARGO_HOME is /usr/local/cargo on the
# rust slim image. Skipped when no proxy is configured.
RUN if [ -n "${BUILD_PROXY}" ]; then \
        mkdir -p /usr/local/cargo \
        && printf '[http]\nproxy = "%s"\n[https]\nproxy = "%s"\n' \
            "${BUILD_PROXY}" "${BUILD_PROXY}" > /usr/local/cargo/config.toml; \
    fi

# Optional crates.io index mirror (see CARGO_MIRROR above). Written as source
# replacement, so `Cargo.lock`/`--locked` keep working: the mirror serves the
# same index entries and checksums under the `crates-io` source id. Appended,
# not overwritten, so the proxy config above survives when both are set.
ARG CARGO_MIRROR=
RUN if [ -n "${CARGO_MIRROR}" ]; then \
        mkdir -p /usr/local/cargo \
        && printf '\n[source.crates-io]\nreplace-with = "mirror"\n\n[source.mirror]\nregistry = "%s"\n\n[net]\nretry = 5\n' \
            "${CARGO_MIRROR}" >> /usr/local/cargo/config.toml; \
    fi

# Release version embedded by `option_env!("ARIA_AGENT_VERSION")` in version.rs.
# The release workflow passes the tag without its leading `v`; an empty value
# keeps the crate-version fallback for local builds.
ARG ARIA_AGENT_VERSION=

WORKDIR /src

# Copy manifests + source (only workspace members needed for the cloud build).
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY tests ./tests
# `store/pg.rs` embeds the orchestration DDL with `include_str!`, which rustc
# resolves against the source file at **compile** time. The files are in git but
# not in the image unless they are copied, and the failure only surfaces in the
# container build: "couldn't read .../migrations/0006_scheduled_jobs.sql".
# `tests/conventions.rs` (the_cloud_image_copies_every_compile_time_file) derives
# this list from every `include_str!` / `include_bytes!` under `crates/`.
COPY migrations ./migrations

# Build just the cloud binary (pulls in its deps only) in release mode.
# `--features web` is explicit even though the crate defaults to it: the shipped
# binary must carry the `web_*` family (v8 N3), and a default is easy to flip.
# The compile-time env must be visible to rustc/option_env! during this layer.
ENV ARIA_AGENT_VERSION=${ARIA_AGENT_VERSION}
RUN cargo build -p aria-agent-cloud --release --locked --features web \
    && cp target/release/aria-agent /usr/local/bin/aria-agent

# ---- Runtime stage ----
# Same `DSH_BASE_IMAGE` knob as the sandbox stage so `DSH_OFFLINE=1` is usable
# here too: pass a base with Node baked into `/opt/dsh/bin/node` (as
# `Dockerfile.sandbox-base` does) to skip the Node download and npm registry.
# The default stays `debian:bookworm-slim`; this stage still needs apt for
# `libssl3` and `python3`, so an air-gapped site ships it pre-built.
ARG DSH_BASE_IMAGE=debian:bookworm-slim
FROM ${DSH_BASE_IMAGE}

# GID of the host `docker` group owning /var/run/docker.sock, so the non-root
# `aria` user can reach the mounted socket. Override at build time to match the
# host:  docker compose build --build-arg DOCKER_GID=$(stat -c '%g' /var/run/docker.sock)
ARG DOCKER_GID=998

# Same apt mirror substitution as the builder stage (see above).
ARG APT_MIRROR=mirrors.aliyun.com
RUN if [ -n "${APT_MIRROR}" ]; then \
        sed -i "s|deb.debian.org|${APT_MIRROR}|g" /etc/apt/sources.list.d/debian.sources 2>/dev/null \
        || sed -i "s|deb.debian.org|${APT_MIRROR}|g" /etc/apt/sources.list; \
    fi

# Builder proxy must be re-declared here; each FROM starts a fresh scope and the
# global --build-arg is only visible once an ARG is declared in this stage.
ARG BUILD_PROXY=
# Same explicit apt proxy config as the builder stage (see above).
RUN if [ -n "${BUILD_PROXY}" ]; then \
        printf 'Acquire::http::Proxy "%s";\nAcquire::https::Proxy "%s";\n' \
            "${BUILD_PROXY}" "${BUILD_PROXY}" > /etc/apt/apt.conf.d/95proxy; \
    fi
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates \
        curl \
        libssl3 \
        python3 \
        xz-utils \
    && rm -rf /var/lib/apt/lists/*

# DeepSeek Harness — the default turn runtime (ADR-0019). `dsh` is published as
# the npm CLI `@deepseek-ai/dsh` (Node >= 24.22.3); Python is only used by
# `offline_bundle.py dsh-plugin-seed`. Pin with
# `--build-arg DSH_NPM_SPEC=@deepseek-ai/dsh@X.Y`.
#
# `DSH_OFFLINE=1` installs strictly from `vendor/dsh-npm-cache` (see the sandbox
# stage) and expects Node baked into `DSH_BASE_IMAGE` at `/opt/dsh/bin/node`.
# The cloud image itself still needs apt; the air-gapped delivery ships
# this image pre-built — rebuilding it inside the air-gap also needs an apt
# mirror and `cargo vendor`, which are deliberately out of scope.
ARG DSH_OFFLINE=0
ARG NODE_VERSION=24.22.3
ARG NODE_MIRROR=https://nodejs.org/dist
# No `=amd64` default: a declared default overrides BuildKit's automatic
# TARGETARCH, so an arm64 build would download the x64 Node tarball.
# `${TARGETARCH:-amd64}` in the RUN below keeps the legacy builder on amd64.
ARG TARGETARCH
ARG DSH_NPM_SPEC=@deepseek-ai/dsh@0.4.1-alpha.2
ARG NPM_REGISTRY=https://registry.npmjs.org
COPY vendor/dsh-npm-cache /opt/npm-cache
RUN mkdir -p /opt/dsh \
    && export PATH="/opt/dsh/bin:${PATH}" \
    && if [ -n "${BUILD_PROXY}" ]; then \
        export HTTP_PROXY="${BUILD_PROXY}" HTTPS_PROXY="${BUILD_PROXY}" \
               http_proxy="${BUILD_PROXY}" https_proxy="${BUILD_PROXY}"; \
    fi \
    && if [ "${DSH_OFFLINE}" = "1" ]; then \
        if [ ! -x /opt/dsh/bin/node ] || [ ! -x /opt/dsh/bin/npm ]; then \
            echo "DSH_OFFLINE=1 requires Node >= ${NODE_VERSION} baked into DSH_BASE_IMAGE at /opt/dsh/bin/node; build Dockerfile.sandbox-base on a connected host first" >&2; \
            exit 1; \
        fi; \
    else \
        case "${TARGETARCH:-amd64}" in \
            amd64) node_arch=x64 ;; \
            arm64) node_arch=arm64 ;; \
            *) echo "unsupported TARGETARCH: ${TARGETARCH}" >&2; exit 1 ;; \
        esac; \
        curl -fsSL --retry 3 "${NODE_MIRROR%/}/v${NODE_VERSION}/node-v${NODE_VERSION}-linux-${node_arch}.tar.xz" \
            | tar -xJ -C /opt/dsh --strip-components=1 \
        && /opt/dsh/bin/node --version; \
    fi \
    && if [ "${DSH_OFFLINE}" = "1" ]; then \
        /opt/dsh/bin/npm install --offline --cache /opt/npm-cache --prefix /opt/dsh -g \
            --allow-scripts=@deepseek-ai/dsh-subprocess-local,koffi,node-pty,protobufjs \
            "${DSH_NPM_SPEC}"; \
    else \
        /opt/dsh/bin/npm install --registry "${NPM_REGISTRY}" --prefix /opt/dsh -g \
            --allow-scripts=@deepseek-ai/dsh-subprocess-local,koffi,node-pty,protobufjs \
            "${DSH_NPM_SPEC}"; \
    fi \
    && ln -sf /opt/dsh/bin/node /usr/local/bin/node
ENV DSH_BIN=/opt/dsh/bin/dsh \
    # Per-tenant/per-session homes live under this writable root.
    DSH_HOME_ROOT=/app/.aria/dsh

# Optional external dsh plugins baked into the image (ADR-0030). Place local
# bundles under `vendor/dsh-plugins` and pass their `file:/opt/dsh-plugins/...`
# specs (or registry specs on a connected build host with pnpm available) via
# `--build-arg DSH_PLUGINS=...`. The resulting golden profile seed is copied
# into every session's DSH_HOME at boot; an empty DSH_PLUGINS skips this layer.
COPY vendor/dsh-plugins /opt/dsh-plugins
COPY scripts/offline_bundle.py /usr/local/bin/offline_bundle.py
ARG DSH_PLUGINS=
ARG DSH_PLUGIN_PNPM_COMMAND=
RUN if [ -n "${DSH_PLUGINS}" ]; then \
        pnpm_arg=; \
        if [ -n "${DSH_PLUGIN_PNPM_COMMAND}" ]; then \
            pnpm_arg="--pnpm ${DSH_PLUGIN_PNPM_COMMAND}"; \
        fi; \
        python3 /usr/local/bin/offline_bundle.py dsh-plugin-seed \
            --bin /opt/dsh/bin/dsh \
            --seed-dir /app/.aria/dsh/plugin-seed \
            --plugins "${DSH_PLUGINS}" \
            ${pnpm_arg}; \
    fi

# Run as a non-root user, but let it talk to the mounted Docker socket by joining
# a group whose GID matches the host docker group.
RUN groupadd -g ${DOCKER_GID} docker \
    && useradd --create-home --uid 10001 --groups docker aria

WORKDIR /app

COPY --from=builder /usr/local/bin/aria-agent /usr/local/bin/aria-agent

# The harness writes one home per session; the non-root user must own it.
RUN mkdir -p /app/.aria/dsh /app/.aria/skills /app/.aria/credentials && chown -R aria:aria /app/.aria

# Context memory is Postgres-backed (`context_fragments`, pgvector) — no local
# volume is mounted any more.
ENV RUST_LOG=info

USER aria

EXPOSE 3000

# Liveness probe (also used by `docker compose`, which overrides it with the
# same command). `curl -f` turns any non-2xx into a non-zero exit.
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -fsS http://localhost:3000/healthz || exit 1

# The binary binds 0.0.0.0:3000 and reads env vars at startup.
ENTRYPOINT ["aria-agent"]
