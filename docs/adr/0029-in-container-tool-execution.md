# ADR-0029: executing tools inside the dsh container

## Status

Accepted.

## Context

ADR-0027 put the dsh session in a container and made the container the boundary.
It left the inner permission preset at `workspace-write`, which is a **policy
check inside the harness process**, not a kernel boundary — it is only useful if
the backend that enforces it exists.

It does not, in the shipped image. A live turn on the compose stack returned:

* `sandbox backend for 'workspace-write' is unavailable on this host, so the
  command was refused rather than run unconfined.`
* `One-shot retry with 'danger-full-access': denied because approval is required
  and no approval channel is available.`
* the command never ran (`ls: cannot access '/aria/session/cwd/<marker>'`).

So the default deployment could talk but not *act*: every mutating tool was
refused before execution. Two candidate fixes were compared.

### Measurement (Docker 29.1.3, WSL2 kernel 6.18.33.2)

| Check | Result |
|---|---|
| `command -v bwrap` inside `ariacompute/agent-dsh-sandbox` | absent (the sandbox stage installs only ca-certificates/curl/git/python3/ripgrep) |
| `/usr/bin/bwrap` on the host | bubblewrap 0.9.0, mode `0755` — **not setuid**, so it needs unprivileged user namespaces |
| `unshare -U` with Docker's default seccomp | `Operation not permitted`, with `cap_drop=ALL` **and** with the default capability set |
| the same with `--cap-add SYS_ADMIN`, or `--security-opt seccomp=unconfined` | succeeds |
| `bwrap --ro-bind / / --dev /dev --proc /proc true` under default seccomp | fails: `No permissions to create new namespace` |
| the same under `seccomp=unconfined` with `cap_drop=ALL` + `no-new-privileges` | **succeeds** |

`no-new-privileges` is not the blocker (it was isolated); Docker's **default
seccomp profile refuses to create a user namespace at all**. Installing
`bubblewrap` would therefore not be enough:

1. `Dockerfile` (sandbox stage) and `Dockerfile.sandbox-base` (the air-gapped
   path) would both need the package, and every deployment would have to rebuild
   an image the cloud deliberately never pulls;
2. the container would need a seccomp profile that permits unprivileged user
   namespaces. Under Docker-out-of-Docker the profile is a file on the **daemon's
   host**, which the control plane cannot ship, so the portable option is
   `seccomp=unconfined` — dropping syscall filtering on the very container that
   separates the model from the host;
3. dsh's actual `bwrap` argv (does it `--unshare-net`? which paths does it bind?)
   is unknown, and a wrong guess fails the same way as today: silently.

Option A thus trades the **outer** boundary (syscall filtering around the
container) for an **inner** one (writes confined to `cwd`), inside a container
that already holds one session and one volume.

### What the runtime actually accepts (measured against 0.2.3a3)

Verifying the fix exposed three wire-level facts, none of which are in the
Python SDK's public surface:

| Ours | dsh 0.2.x |
|---|---|
| `initialize {approval_requests: true}` | `{approvalRequests: true, capabilities: {"userQuestions": true}}` — both snake_case spellings are **ignored**, which is why `approval_mode = "auto"` still produced "no approval channel is available" and why a question never left the runtime at all |
| `approval/request {tool}` | `{sessionId, toolName, callId, reason}` |
| answer `{"decision": "allow"}` | `{"outcome": "allowed-once" \| "rejected" \| "cancelled"}` |
| method `ask_user_question {question, options}` | method `user-question/ask` with `{requestId, sessionId, questions: [{id, question, options?}]}` — `ask_user_question` is the *tool* name, so every question fell through to "method not found" |
| answer `{"answer": "…"}` | `{"answers": [{"id", "selected": [...], "custom"?}]}` (or `{"cancelled": true}`); one entry per original id, and an empty list is not an approval |

The capability flag is not optional: without `capabilities.userQuestions` the
runtime keeps its own answerer and reports `no user-questions answerer accepted
the request` locally, so `user-question/ask` is never sent — measured by turning
`aria_agent_dsh` to debug and watching an empty dispatch log while the model
reported exactly that error.

And the session's preset is **not client-settable**: the runtime composes
`workspace-write`, refuses a mutating call when no backend implements it, and
asks the host to escalate that one call to `danger-full-access`.
`permissionMode` is ignored on both `initialize` and `session/prompt`, and
`session/resume` rejects a session that does not exist yet (measured:
`session "…" not found`). So the deployment's decision can only be enforced at
the **approval gate**.

## Decision

**Option B: make the deployment's answer to that escalation a setting.**

1. `AGENT_PERMISSION_PRESET` (`read_only` | `workspace_write` |
   `danger_full_access`, default `workspace_write`) is read in
   `app::agent_config` — the single construction point for cloud runs — and
   validated at boot: an unknown spelling fails startup instead of silently
   narrowing every turn.
2. `DSH_PERMISSION_MODE` becomes the dsh-scoped alias it was always documented
   as. Before this ADR it was read by `DshConfig::for_session` and then
   overwritten by `.with_permission_mode(dsh_permission_mode(preset))`, so the
   documented knob did nothing in the cloud.
3. The dsh pool installs `AutoAllow` **only** when the preset is
   `danger_full_access`; every other preset installs `DenyAll`. An escalation
   request is therefore exactly "may I run this one call unconfined?", and only a
   deployment that said so gets `allowed-once`. A2A tasks keep a real channel:
   `RoutingBridge` sends a parked task's request to `PausingHitl`, which parks at
   `input-required` until `tasks/resume` carries `metadata.decision`.
4. The bridge speaks dsh's wire shape, single-sourced in
   `approval::approval_params` / `approval::approval_result` (so the pooled and
   A2A bridges cannot drift again). A decision of `Unavailable` is a JSON-RPC
   error carrying the reason — never an `outcome`, and never an allow.
5. Nothing about the container changes: `cap_drop=ALL`, `no-new-privileges`,
   Docker's default seccomp, the non-root uid, the per-session volume and the
   governed egress network all stay. `danger-full-access` widens what the model
   may do **inside** its own container; it does not widen the container.

Default stays `workspace_write`, so an operator who upgrades without reading this
ADR keeps today's behaviour (the escalation is refused, so tools do not run).
Turning tools on is one explicit line in `.env`.

## Consequences

* A deployment that wants tool execution sets
  `AGENT_PERMISSION_PRESET=danger_full_access`; a deployment that does not keeps
  the fail-closed default. No code path changes silently.
* Every mutating call still costs one approval round-trip inside the control
  plane (dsh asks, the broker answers `allowed-once`). That is the price of a
  runtime that does not accept a session-wide mode from its client.
* Residual risk: inside its own container the model may write anywhere — the
  harness installation under `/opt/dsh`, `DSH_HOME`, the ephemeral rootfs. It
  cannot reach the host, another session, another tenant's volume, or the
  internet except through the proxy. That is the ADR-0027 premise, now stated
  for the tool path too.
* `ask_user_question` had the same class of drift and is fixed the same way: the
  handshake advertises `capabilities.userQuestions`, the request is
  `user-question/ask` with a `questions` batch, the answer is
  `{"answers": [{id, selected, custom?}]}`, and both live in
  `approval::user_question_params` / `approval::answer_questions`. A deployment
  that installs no question provider still fails closed (`NoQuestions` ⇒ a
  JSON-RPC error), but an A2A task now really parks: `PausingHitl` receives the
  batch, `tasks/resume` carries the human's answer, and dsh gets one entry per
  question id.
* Re-open Option A when a requirement demands "no writes outside `cwd` **inside**
  the container". The prerequisite is a seccomp profile that admits unprivileged
  user namespaces (operator-supplied under DooD, or `seccomp=unconfined`), a boot
  preflight that proves it works on that host, and a recorded `bwrap` argv from a
  shim — not just `apt-get install bubblewrap`.
