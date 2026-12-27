# Intranet / air-gapped deployment (dsh)

This page covers running `aria-agent-cloud` with the DeepSeek Harness (`dsh`) on a
host that cannot reach the public internet. The default public deployment is
unchanged: nothing here is required unless you set one of the variables below.

Two runtime modes are supported and can be chosen independently of the delivery
path:

| Mode | Setting | Where `dsh` runs |
|------|---------|------------------|
| Container sandbox | `DSH_SANDBOX=1` (default) | attached process inside `DSH_SANDBOX_IMAGE` |
| Host process | `DSH_SANDBOX=0` | a `dsh` binary on the cloud host (`DSH_BIN`) |

## 1. What the target host needs

* Docker Engine (and Compose, if you use `docker-compose.yml`).
* Python 3 with `pip` on the machine that prepares the bundle. The script itself
  is stdlib-only, but `wheels` / `collect` drive `pip download`.
* These images, already present locally — the control plane never pulls:
  `ariacompute/agent-cloud`, `ariacompute/agent-dsh-sandbox:latest`,
  `ariacompute/agent-dsh-sandbox-base:latest` (only when building the sandbox
  image on the target), `ariacompute/agent-egress-proxy:local`,
  `pgvector/pgvector:pg16`, `nginx:stable-alpine`, `alpine:latest`.
* For `DSH_SANDBOX=0`: a `dsh` executable plus its Python environment.

## 2. Delivery paths

### A. Build inside the intranet with mirrors

Use this when the intranet has an apt mirror and a PyPI mirror. The cloud image
still needs crates.io or a pre-populated Cargo cache; most sites ship the
pre-built cloud image (path B) and only rebuild the sandbox image here. If the
site has a Cargo registry mirror, the cloud image can be rebuilt too —
`--build-arg CARGO_MIRROR=sparse+<index-url>/` rewrites the builder's
`[source.crates-io]` (compose reads the same variable from `.env`).

```bash
docker build --target sandbox -t ariacompute/agent-dsh-sandbox:latest \
  --build-arg APT_MIRROR=mirror.intra.example \
  --build-arg PIP_INDEX_URL=https://pypi.intra.example/simple \
  --build-arg PIP_TRUSTED_HOST=pypi.intra.example \
  .
```

`PIP_TRUSTED_HOST` is for a plain-HTTP mirror or one whose CA is not in the
build image. If your base image already trusts the mirror CA (see below),
neither it nor `PIP_CERT` is needed. `PIP_CERT` takes a path that must already
exist **inside the build image**.

To bake a private CA into the base image (also useful for path C):

```dockerfile
# Dockerfile.sandbox-base-intra
FROM ariacompute/agent-dsh-sandbox-base:latest
COPY intra-ca.pem /usr/local/share/ca-certificates/intra-ca.crt
RUN update-ca-certificates
```

```bash
docker build -f Dockerfile.sandbox-base-intra -t ariacompute/agent-dsh-sandbox-base:latest .
docker build --target sandbox -t ariacompute/agent-dsh-sandbox:latest \
  --build-arg DSH_BASE_IMAGE=ariacompute/agent-dsh-sandbox-base:latest .
```

### B. Build on a connected host, move a bundle

On a host with internet access:

```bash
just sandbox-base-image          # ariacompute/agent-dsh-sandbox-base:latest
just sandbox-image               # ariacompute/agent-dsh-sandbox:latest
just egress-proxy-image          # ariacompute/agent-egress-proxy:local
docker build -f Dockerfile -t ariacompute/agent-cloud .
```

Every release also publishes these four images for amd64 and arm64 (DockerHub,
Quay.io and GHCR under the `ariacompute/agent-` prefix: `agent-cloud`,
`agent-dsh-sandbox`, `agent-dsh-sandbox-base`, `agent-egress-proxy`, tagged with
the release tag and `latest`). They are the same names `collect` expects, so a
pull only needs a tag when pinning the release or for the egress `:local` tag:

```bash
TAG=<release tag>                # e.g. v1.14.3
docker pull "ariacompute/agent-cloud:${TAG}"
docker pull "ariacompute/agent-dsh-sandbox:${TAG}"
docker pull "ariacompute/agent-dsh-sandbox-base:${TAG}"
docker pull "ariacompute/agent-egress-proxy:${TAG}"

# `collect` expects `:latest`, and `:local` for the egress sidecar.
docker tag "ariacompute/agent-cloud:${TAG}" ariacompute/agent-cloud:latest
docker tag "ariacompute/agent-dsh-sandbox:${TAG}" ariacompute/agent-dsh-sandbox:latest
docker tag "ariacompute/agent-dsh-sandbox-base:${TAG}" ariacompute/agent-dsh-sandbox-base:latest
docker tag "ariacompute/agent-egress-proxy:${TAG}" ariacompute/agent-egress-proxy:local
```

The same release builds the four browser images
(`ariacompute/agent-browser-<kind>:latest`, `kind` ∈ `chromium`, `camoufox`,
`lightpanda`, `obscura`), so a site that uses the browser
sandbox can pull them instead of building:

```bash
docker pull ariacompute/agent-browser-chromium:latest   # repeat per engine
```

The wheel closure downloaded by `collect` below still needs PyPI access; pulling
images only replaces the local image builds.

```bash
# The sandbox image runs Debian's Python 3.11, so name the ABI explicitly even
# on amd64. Both manylinux tags are needed (pip does not expand 2_28 into 2014).
# On arm64 use manylinux_2_28_aarch64 and manylinux2014_aarch64.
python3 scripts/offline_bundle.py collect --bundle dist/offline \
  --platform manylinux_2_28_x86_64 \
  --platform manylinux2014_x86_64 \
  --python-version 3.11
```

`just offline-bundle` runs the same command with the `x86_64` tags; override the
architecture with `just dsh-wheel-arch=aarch64 offline-bundle`.

`collect` verifies every default image exists locally, downloads the dsh wheel
closure into `bundle/wheels/`, `docker save`s the image set into
`bundle/images.tar`, and writes `manifest.json` with image IDs and SHA-256
checksums. Pass `--image REF` (repeatable) to add or replace entries.

Move `dist/offline` to the target, then:

```bash
python3 scripts/offline_bundle.py verify --bundle dist/offline   # checksums only
python3 scripts/offline_bundle.py load   --bundle dist/offline   # verify + docker load
```

`verify` needs no Docker and no network; it rejects a missing file, a truncated
`images.tar` and any wheel whose hash changed. `load` then confirms each image
in the manifest is present after `docker load`.

### C. Pure air gap: build the sandbox image with no network

The sandbox stage can install `dsh` from local wheels and skip apt entirely:

```bash
# On the connected host (or a staging box):
# Both manylinux spellings are required: pip does not expand 2_28 into 2014,
# and `pydantic-core` only publishes cp311 wheels with the older tag.
python3 scripts/offline_bundle.py wheels --out vendor/dsh-wheels \
  --platform manylinux_2_28_x86_64 \
  --platform manylinux2014_x86_64 \
  --python-version 3.11

# Rebuild the base once, then carry it in:
docker build -f Dockerfile.sandbox-base -t ariacompute/agent-dsh-sandbox-base:latest .

# On the isolated host, from the same build context:
docker build --target sandbox \
  --network=none \
  --build-arg DSH_BASE_IMAGE=ariacompute/agent-dsh-sandbox-base:latest \
  --build-arg DSH_OFFLINE=1 \
  -t ariacompute/agent-dsh-sandbox:latest .
```

`DSH_OFFLINE=1` skips `apt-get` and `pip install --upgrade`, and installs with
`pip install --no-index --find-links /opt/wheels`. `--network=none` is the
proof that no index was contacted. The base image supplies
`ca-certificates`, `curl`, `git`, `python3`, `python3-venv` and `ripgrep`.

The closure must match both the **architecture** and the **Python ABI** of the
target. `deepseek-harness-runtime-bin` is a platform wheel, and the sandbox
image's Debian base ships Python 3.11 while a developer laptop may run 3.12:
`--python-version` must name the interpreter inside the image, otherwise
`pip install --no-index` fails on `pydantic-core` (the one dependency with a
compiled wheel). For arm64 use `manylinux_2_28_aarch64` and
`manylinux2014_aarch64`.

Host mode (`DSH_SANDBOX=0`) installs into a venv on the target, so its closure
must match **the target's Python** instead. Download it separately:

```bash
python3 scripts/offline_bundle.py wheels --out dist/dsh-wheels-host
```

### Host mode without Python packages on the target

`install-dsh` creates a venv and installs strictly from the host closure
(`dist/dsh-wheels-host`, **not** the image closure in `dist/offline/wheels`):

```bash
python3 scripts/offline_bundle.py install-dsh \
  --wheels dist/dsh-wheels-host --venv /opt/aria/dsh-venv
# prints DSH_BIN=/opt/aria/dsh-venv/bin/dsh
```

If the target has no Python, `extract-runtime` unpacks the platform wheel and
returns the Node SEA executable directly:

```bash
python3 scripts/offline_bundle.py extract-runtime \
  --wheels dist/dsh-wheels-host --dest /opt/aria/dsh
# prints DSH_BIN=/opt/aria/dsh/deepseek_harness_runtime/runtime/deepseek-harness-sdk-runtime-linux-x64
```

Point `DSH_BIN` at that path with `DSH_SANDBOX=0`. The `-rg` sidecar must stay
next to the executable (the wheel layout already puts it there).

## 3. Private CA for the HTTPS gateway

`DSH_CA_CERT` is the **single trust input**. It takes a path to a PEM **bundle**
and feeds both hops:

* the thinking filter (`reqwest`) adds every certificate in the bundle on top of
  the built-in `webpki-roots` — it does not replace the public roots;
* the `dsh` child process gets `NODE_EXTRA_CA_CERTS`:
  * host mode: the original host path;
  * sandbox mode: the file is uploaded once per session to
    `<DSH_SANDBOX_ROOT>/ca.pem` on the session volume, and the container gets
    that path.

A missing file, an empty file, or a file with no PEM blocks fails boot with a
message naming `DSH_CA_CERT`. The PEM is parsed **at startup**, before the first
session and independently of `DSH_THINKING_FILTER`: with `disable` the filter's
TLS client is never built, so a content check that lived only there would leave
the error to the first turn. DER files must be converted (`openssl x509 -in
ca.der -inform DER -out ca.pem`). There is no
`NODE_TLS_REJECT_UNAUTHORIZED=0` escape hatch, on purpose.

```dotenv
DSH_CA_CERT=/etc/aria/ca.pem
```

With Compose, the file must be mounted into the `cloud` container and the path
must be the container path:

```yaml
services:
  cloud:
    volumes:
      - ./certs/intranet-ca.pem:/etc/aria/ca.pem:ro
    environment:
      DSH_CA_CERT: /etc/aria/ca.pem
```

For a sandboxed deployment the thinking filter must also be reachable from the
sandbox network:

```dotenv
DSH_THINKING_FILTER_BIND=0.0.0.0:8787
DSH_THINKING_FILTER_URL=http://172.17.0.1:8787
```

The filter URL itself is plain HTTP on the control plane; the CA only secures
the upstream gateway connection.

## 3a. Gateway request-rewrite knobs (`max_tokens` / `reasoning_effort`)

An intranet gateway often enforces a lower per-model `max_tokens` ceiling than
dsh's `deepseek-official` adapter, which sends `256000` unconditionally, and
long high-effort reasoning streams can be truncated upstream. Two optional knobs
rewrite Anthropic Messages requests (`/v1/messages`, `/anthropic/v1/messages`)
in the thinking filter before forwarding; other endpoints such as
`/v1/messages/count_tokens` pass through untouched:

```dotenv
DSH_THINKING_FILTER_MAX_TOKENS=32768
DSH_THINKING_FILTER_REASONING_EFFORT=medium
DSH_THINKING_FILTER_STREAM_RETRIES=3
```

* `DSH_THINKING_FILTER_MAX_TOKENS`: a positive integer cap. When set, any
  `max_tokens` that is missing, not a number or above the cap is replaced with
  the cap; smaller numbers are left untouched.
* `DSH_THINKING_FILTER_REASONING_EFFORT`: a single token with no whitespace.
  When set, `reasoning_effort` is inserted if absent and replaced otherwise.
* `DSH_THINKING_FILTER_STREAM_RETRIES`: an integer in `0..=5` (default `0`).
  When non-zero, SSE responses are buffered until `message_stop` and retried on
  upstream failure or premature EOF so dsh never sees a truncated turn.

All three knobs are parsed at boot independently of `DSH_THINKING_FILTER` and
`GATEWAY_BASE_URL`, so a malformed value fails boot in every mode. With
`DSH_THINKING_FILTER=disable` or an empty `GATEWAY_BASE_URL` the proxy is not
started, so the knobs cannot take effect and boot logs a warning that they are
ignored. When the proxy starts, it logs at startup once per active knob and at
debug level whenever a request body is rewritten.

## 3b. External dsh plugins (ADR-0030)

External plugins are installed **once** into a golden `profiles/sdk` seed and
inherited by every dsh session (host or sandbox); no package manager or network
access is needed at turn time.

**Offline `file:` bundles (recommended).** Place each bundle directory (or
`.tgz`) under `vendor/dsh-plugins/` and set `DSH_PLUGINS` to its **container**
path:

```dotenv
DSH_PLUGINS=file:/opt/dsh-plugins/my-plugin,file:/opt/dsh-plugins/another-plugin
```

`docker-compose.yml` mounts `./vendor/dsh-plugins` read-only at
`/opt/dsh-plugins`. To ship the bundles with the offline bundle, pass
`--plugins` to `collect`:

```bash
python3 scripts/offline_bundle.py collect --bundle dist/offline \
  --plugins vendor/dsh-plugins \
  --platform manylinux_2_28_x86_64 --platform manylinux2014_x86_64 \
  --python-version 3.11
```

`verify` checks the SHA-256 of every archived plugin file; on the target host
copy `dist/offline/plugins/` into `vendor/dsh-plugins/` before starting compose.

**Baking into the image.** Build the cloud image with `--build-arg
DSH_PLUGINS="file:/opt/dsh-plugins/my-plugin"`; the cloud stage runs
`python3 /usr/local/bin/offline_bundle.py dsh-plugin-seed` and writes
`/app/.aria/dsh/plugin-seed`, which the boot loads automatically when
`DSH_PLUGINS` is empty and reuses when `DSH_PLUGINS` names the same specs
(recorded in `plugin-specs.txt`) instead of reinstalling. A boot install is
likewise reused across restarts while the spec list is unchanged; delete the
seed directory to force a rebuild. An explicitly set `DSH_PLUGIN_SEED` that does
not exist fails boot.

**Registry specs** (`@scope/name@1.2.3`) require pnpm for `dsh plugin add`:
prepare upstream's `DSH_PRIMARY_RUNTIME` payload on a connected build host, put
`pnpm` on `PATH`, or set `DSH_PLUGIN_PNPM_COMMAND` to an absolute offline pnpm
executable. `DSH_CA_CERT` is also exported as `NODE_EXTRA_CA_CERTS` for a
private npm registry. A failed installation fails boot — there is no silent
fallback to a profile without the plugin.

## 4. Egress policy

The default `AGENT_EGRESS_MODE=deny_all` blocks every outbound request from a
sandbox. What the gateway needs depends on the filter:

* `DSH_THINKING_FILTER=enable` (default): model calls leave from the **control
  plane** filter, not from the sandbox. The sandbox does not need a gateway
  allowlist for the model, but dsh's own tools still need whatever internal
  hosts they call.
* `DSH_THINKING_FILTER=disable`: `dsh` dials the gateway itself, so the gateway
  host must be allowed.

```dotenv
AGENT_EGRESS_MODE=allowlist
AGENT_EGRESS_ALLOW=gateway.intra.example
```

Under `AGENT_EGRESS_ENFORCEMENT=network` with the filter disabled, boot logs a
warning when the gateway host is not covered by the policy. It is a warning,
not a hard failure: a tenant policy row may allow it later. Nothing outside the
policy is let through.

`web_fetch` / `web_search` keep their public-target gate and cannot reach
intranet hosts, allowlist or not. Internal HTTP is reached by tools `dsh` runs
inside the sandbox.

## 5. Verification checklist

Run these on the target before handing the deployment over.

```bash
# 1. Images are present (no pulls happened).
docker image inspect ariacompute/agent-cloud ariacompute/agent-dsh-sandbox:latest \
  ariacompute/agent-egress-proxy:local pgvector/pgvector:pg16 nginx:stable-alpine alpine:latest

# 2. Bundle integrity.
python3 scripts/offline_bundle.py verify --bundle dist/offline

# 3. The harness binary starts inside the image.
docker run --rm --entrypoint /usr/local/bin/dsh ariacompute/agent-dsh-sandbox:latest --version

# 4. The gateway certificate validates against the bundle.
docker run --rm -v "$PWD/certs/intranet-ca.pem:/ca.pem:ro" \
  --entrypoint curl ariacompute/agent-dsh-sandbox:latest \
  -fsS --cacert /ca.pem https://gateway.intra.example/healthz

# 5. The service is up.
curl -fsS http://localhost:3000/healthz
```

Then run one real turn with `DSH_THINKING_FILTER=enable`. A TLS failure appears
as a filter error before the turn starts; a harness-side failure appears in the
turn's `turn_failed` event and in the container logs.

Host mode (`DSH_SANDBOX=0`) additionally:

```bash
mkdir -p /tmp/dsh-home
DSH_HOME=/tmp/dsh-home "$DSH_BIN" --version
DSH_HOME=/tmp/dsh-home DSH_CA_CERT=/etc/aria/ca.pem "$DSH_BIN" --profile sdk
```

`dsh` refuses to run without an explicit `DSH_HOME` (it never falls back to
`~/.dsh`); the cloud always sets it per session.

## 6. Troubleshooting

| Symptom | Likely cause | Fix |
|---------|--------------|-----|
| Filter boot error mentioning a certificate / unknown authority | `DSH_CA_CERT` unset, wrong path, or not visible inside the `cloud` container | mount the PEM and use the container path |
| Boot error says `DSH_CA_CERT` has no PEM blocks | DER file or an empty bundle | convert to PEM, concatenate the full chain |
| Cloud image build sits on `Updating crates.io index`, then fails with `SSL connect error` / `unexpected eof while reading` | the index answers single requests but cargo's bulk sparse fetch through the site proxy never completes | rebuild with a registry mirror: `--build-arg CARGO_MIRROR=sparse+<index-url>/` |
| `SELF_SIGNED_CERT_IN_CHAIN` from `dsh` only | CA not uploaded to the session (sandbox) or not on the host path (host mode) | check `<DSH_SANDBOX_ROOT>/ca.pem` in the session volume; check the host file |
| Boot: sandbox image is missing | image never built or loaded on this host | path A/B/C above; the control plane does not pull |
| `pip download` produced no `deepseek_harness_runtime_bin` wheel | missing or wrong `--platform` | pass the target's tag, e.g. `manylinux_2_28_x86_64` |
| `wheels` resolved to `deepseek-harness-sdk 0.0.0.dev0` | only the 2_28 tag was given, so `pydantic-core` had no candidate | add `--platform manylinux2014_x86_64` (or `…aarch64`) |
| `No matching distribution found` during `DSH_OFFLINE=1` | `vendor/dsh-wheels` empty, wrong arch, or wrong `--python-version` (the image is Python 3.11) | rerun `wheels` with both platform tags and `--python-version 3.11`, rebuild |
| `image ... is still missing after load` | `images.tar` from another host/repo | re-run `collect`, keep the tags identical |
| Sandbox cannot reach the thinking filter | filter bound to loopback | set `DSH_THINKING_FILTER_BIND` and a reachable `DSH_THINKING_FILTER_URL` |
| Request-rewrite knobs have no effect | `DSH_THINKING_FILTER=disable` or empty `GATEWAY_BASE_URL` (proxy never starts) | check the boot warning; enable the filter and set `GATEWAY_BASE_URL` |
| Model call refused / connection reset | egress allowlist missing the gateway (filter disabled) | add the host to `AGENT_EGRESS_ALLOW` or the tenant policy |

## 7. Known limits

* `AGENT_HARNESS=native` still validates outbound TLS against `webpki-roots`;
  `DSH_CA_CERT` does not apply to it. Use `dsh` for a private-CA gateway.
* The `aria-agent-cloud` image is not rebuilt inside a pure air gap: the
  workspace has git dependencies and no vendored crate registry. Ship the
  pre-built image in the bundle.
* The four browser images are not part of the default bundle, but every release
  publishes them as `ariacompute/agent-browser-<kind>:latest`. Add them with
  `--image` if you use the browser sandbox. The former `servo` / `gosub` images
  were removed because they never carried the engine binary, so their
  `navigate` / `extract` could not work.
* One bundle is shared by the filter and `dsh`; per-endpoint trust is not
  configurable.
* On a `dsh` upgrade, re-check that the new Node SEA runtime still honours
  `NODE_EXTRA_CA_CERTS`, and regenerate the wheel closure (`wheels` /
  `collect`) — the platform tag of the runtime wheel can change.
* The sandbox-image closure (`vendor/dsh-wheels`, Python 3.11) and the
  host-mode closure (`dist/dsh-wheels-host`, target Python) are different
  directories. A single directory only works when both interpreters share an
  ABI; do not point `install-dsh` at the image closure.
* `web_fetch` / `web_search` remain public-target only; they are not an
  intranet HTTP client.
