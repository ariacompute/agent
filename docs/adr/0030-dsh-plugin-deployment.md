# ADR-0030: deploying external dsh plugins

## Status

Accepted.

## Context

ADR-0019 wired `dsh --profile sdk` as an external child process and explicitly
ruled out `dsh plugin install`, relying on `--patch` overlays for the agenthub
MCP bridge. That was enough for aria-owned extensions, but external dsh plugin
bundles (Cordis profile layers) cannot be expressed by a single `--patch` row:
they carry their own `package.json`, peer dependencies, and installation order
in `$DSH_HOME/profiles/sdk`.

`deepseek-harness-sdk` 0.3.0rc2 documents persistent customization as:

```sh
export DSH_HOME=/absolute/path/to/isolated-dsh-home
dsh --profile sdk --dump-default-config >/dev/null
dsh plugin --profile sdk add file:/absolute/path/to/my-plugin-bundle
```

`dsh plugin` forwards to `pnpm add` inside `$DSH_HOME/profiles/sdk`, updating
`package.json`, `pnpm-lock.yaml`, `node_modules` and `cordis.patch.yml`. Package
operations need standalone Node/pnpm (`DSH_PRIMARY_RUNTIME` or `pnpm` on `PATH`);
ordinary SDK execution does not need system Node.js.

A deployed agent runs **one isolated `DSH_HOME` per session** (AGENTS rule 7):
host mode uses `<root>/.aria/dsh/<session>`, sandbox mode uses a per-session
named volume mounted at `/aria/session`. Installing plugins into each session on
demand would repeat pnpm resolution (and network access) per session and break
air-gapped operation.

## Decision

Install external plugins **once** into a golden profile seed and seed every
session from it:

1. `DSH_PLUGINS` (comma-separated `file:/abs/path` bundles and/or registry
   specs) is resolved at boot by `aria-agent-cloud` via
   `aria_agent_dsh::plugins::prepare_seed`. The same logic is available at image
   build time through `scripts/offline_bundle.py dsh-plugin-seed --plugins ...`
   (invoked by `Dockerfile`'s cloud stage when `--build-arg DSH_PLUGINS` is set).
2. `prepare_seed` uses an explicit staging `DSH_HOME`, an allow-listed child
   environment, argv arrays (no shell), and ordered `dsh --profile sdk
   --dump-default-config` / `dsh plugin --profile sdk add <spec>` calls. On
   success it publishes `<DSH_PLUGIN_SEED>/profiles/sdk` by moving any existing
   published tree aside, renaming the staging tree into place, and deleting the
   moved-aside tree (restoring the old tree if the rename fails); on failure it
   removes staging and fails boot — no silent plugin drop. The spec list that
   built the seed is recorded in `<DSH_PLUGIN_SEED>/plugin-specs.txt`; a restart
   with the same `DSH_PLUGINS` reuses the complete published seed without
   invoking `dsh`/pnpm again, and a changed spec list rebuilds it. Delete the
   seed directory to force a reinstall (e.g. after editing a `file:` bundle in
   place).
3. `DSH_PLUGIN_SEED` defaults to `<DSH_HOME_ROOT>/plugin-seed`. When `DSH_PLUGINS`
   is empty and that directory exists, the built-in seed is loaded as-is, so an
   image-baked seed needs no runtime installation or network. An **explicitly
   set** `DSH_PLUGIN_SEED` that does not exist fails boot (a missing explicit
   seed is a configuration error, not silence); the implicit default path stays
   silent when absent.
4. Every `DshConfig` inherits `plugin_seed` (via `for_session_like`). Host mode
   unpacks the seed tar into `<cfg.home>` once when the session's
   `profiles/sdk/cordis.patch.yml` is absent; sandbox mode uploads the same tar
   with `Sandbox::copy_in` into `<DSH_SANDBOX_ROOT>/dsh` before `exec_attached`.
   Session state on resume is never overwritten.
5. `DSH_PLUGIN_PNPM_COMMAND` (absolute path to an offline pnpm executable)
   prepends its directory to `PATH` **only** for seed preparation; upstream's
   `DSH_PRIMARY_RUNTIME` is forwarded for package operations. `DSH_CA_CERT` is
   mapped to `NODE_EXTRA_CA_CERTS` for private registries (AGENTS rule 20).

### Rejected alternatives

* **Per-session `dsh plugin add`**: repeats pnpm resolution per session, needs a
  package manager or network inside every session container, and slows cold
  starts.
* **Runtime HTTP install API**: no authentication/persistence model in the
  cloud API and contradicts the static, fail-closed deployment contract of
  `aria-agent-plugin` (ADR-0014).
* **Custom `--patch` rows for every bundle**: duplicates upstream's dependency
  resolution and peer-import wiring, which is exactly what `dsh plugin` exists
  to do.

## Consequences

* Plugins execute inside the dsh process under `AGENT_PERMISSION_PRESET` and the
  container boundary; `DSH_PLUGINS` is trusted operator input, never user input.
* Seed updates are not hot-swapped: existing sessions keep their installed
  profile until their runtime is evicted/restarted (consistent with ADR-0014).
* Only the `profiles/sdk` tree is archived into the session tar, not caches or
  session state.
* `scripts/offline_bundle.py collect --plugins <dir>` ships local plugin bundles
  with SHA-256 manifest entries for air-gapped delivery.
