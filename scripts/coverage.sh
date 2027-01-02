#!/usr/bin/env bash
#
# Line-coverage gate for the agent workspace.
#
# Runs the whole test suite under `cargo-llvm-cov`, then fails unless **every
# included source line** is executed at least once. "Included" excludes the two
# categories that carry no statement of their own: closing-delimiter artifacts
# emitted by llvm, and lines that opted out with `// LCOV_EXCL_LINE`. Both are
# printed separately and the summary reports the measured percentage next to the
# included-line percentage the gate actually enforces.
#
# Coverage is measured on the lcov `DA:` records (one record per real source
# line) instead of `llvm-cov --fail-under-lines`, because the summary metric
# also counts duplicate records from macro / generic instantiations. Those
# duplicates cannot be mapped back to a source line and would report a file as
# uncovered while its annotated source is fully green; they are printed
# separately for transparency.
#
# TWO PASSES. `cargo llvm-cov --workspace` measures the default feature set, and
# `aria-agent-tools`' `web` feature is off by default — its `reqwest` provider
# would not even be compiled, so those lines would be silently outside the gate
# (v8 N4). The second pass enables it explicitly and reruns the **workspace**.
#
# Enabling the feature and selecting a package are two different things. A pass
# only reports the packages it selected, and `tools/web` also turns on
# `aria-agent-core/dns-guard`, whose module lives in another package: with
# `-p aria-agent-tools` alone `dns_guard.rs` was compiled but absent from
# `lcov-web.info` (v9 F3), and `-p aria-agent-core` alone runs too few tests to
# reach the gate. Selecting the workspace keeps the owning package in the report,
# so changing `aria-agent-cloud`'s `default = ["web"]` cannot reopen the hole.
#
# Exclusions (see `docs/coverage.md`): the FFI binding generator, the cloud
# process entrypoint, and the Postgres/pgvector backends (they need a live
# database; their `DATABASE_URL`-gated suite is green against a real server, and
# `just pg-test` / the `postgres` CI job run it). Outside the IGNORE list a single
# statement may opt out with `// LCOV_EXCL_LINE` (printed as a separate count),
# and closing-delimiter-only lines are ignored as artifacts.
#
# Requirements: `cargo-llvm-cov >= 0.9.0`, checked below. Rust 1.100 moved build
# artifacts out of `target/debug/deps`; older llvm-cov releases cannot find the
# object files and fail at report time with "No filenames specified!" — after the
# tests already ran, which makes the failure look unrelated to the tool version.
#
# Usage: ./scripts/coverage.sh [--snapshot|--check-snapshot] [extra cargo-llvm-cov args]
#
# `--snapshot` rewrites the marked block in docs/coverage.md from the two-pass
# summary; `--check-snapshot` fails when that block is stale (CI runs this).
# Either way the numbers come from this script's own lcov check, not from memory
# (v25 N25-5, v27 N27-2).

set -euo pipefail
cd "$(dirname "$0")/.."

SNAPSHOT_MODE=""
CARGO_ARGS=()
for arg in "$@"; do
    case "$arg" in
        --snapshot|--check-snapshot) SNAPSHOT_MODE="$arg" ;;
        *) CARGO_ARGS+=("$arg") ;;
    esac
done

# --- tool version gate ------------------------------------------------------
MIN_LLVM_COV="0.9.0"
if ! llvm_cov_version="$(cargo llvm-cov --version 2>/dev/null)"; then
    echo "error: cargo-llvm-cov is not installed or not on PATH." >&2
    echo "       cargo install cargo-llvm-cov --locked   (need >= $MIN_LLVM_COV)" >&2
    exit 1
fi
version="${llvm_cov_version##* }"
python3 - "$version" "$MIN_LLVM_COV" <<'PY'
import sys

def parts(text):
    try:
        return tuple(int(part) for part in text.split("-")[0].split(".")[:3])
    except ValueError:
        return None

have, need = parts(sys.argv[1]), parts(sys.argv[2])
if have is not None and need is not None and have < need:
    print(
        f"error: cargo-llvm-cov {sys.argv[1]} is too old (need >= {sys.argv[2]}).\n"
        "       Rust 1.100 moved build artifacts out of target/debug/deps; older\n"
        "       releases report 'No filenames specified!' after the tests ran.\n"
        "       Fix: cargo install cargo-llvm-cov --locked",
        file=sys.stderr,
    )
    sys.exit(1)
PY

# `store/governance.rs` is the Postgres half of the governance store: same
# category as `store/pg.rs` (DB-gated integration behaviour, exercised only when
# DATABASE_URL is set), so it is excluded from the line gate for the same reason.
# `dsh_reclaim_pg.rs` holds the Postgres half of dsh sandbox reclaim: the
# `sqlx` transaction and SQL chains are exercised by `just pg-test`, while the
# policy in `dsh_reclaim.rs` is measured offline against an injected store.
# `aria-agent-egress-proxy/src/main.rs` is the bin entry point (same category as
# `aria-agent-cloud/src/main.rs`).
#
# Two files left this list:
#   * `tools/web.rs` — its only unexercised line was `host_of` with an empty
#     host, which needs no network at all. The `web`-gated half is measured by
#     the second pass below.
#   * `sandbox/egress_net.rs` — the Docker calls are covered by a scripted
#     Engine API over loopback (`Engine` in its test module), so `ensure`,
#     `probe`, `health`, `resolve_peer` and `control_networks` run against the
#     real request/response path without a daemon.
# `tools/terminal.rs` stays: the `pty` feature (off by default) needs a real
# terminal device.
IGNORE='crates/aria-agent-ffigen/|crates/aria-agent-cloud/src/main\.rs|crates/aria-agent-cloud/src/store/pg\.rs|crates/aria-agent-cloud/src/store/pg_orchestration\.rs|crates/aria-agent-cloud/src/store/pg_rsi\.rs|crates/aria-agent-cloud/src/store/governance\.rs|crates/aria-agent-cloud/src/pg_testkit\.rs|crates/aria-agent-cloud/src/context/pg\.rs|crates/aria-agent-cloud/src/a2a/pg\.rs|crates/aria-agent-cloud/src/dsh_reclaim_pg\.rs|crates/aria-agent-tools/src/terminal\.rs|crates/aria-agent-dsh/src/transport\.rs|crates/aria-agent-egress-proxy/src/main\.rs'

# Hermetic environment: the sandbox socket probes and the Docker client
# constructor are environment-dependent. Give both a stable, local target so
# the gate does not rely on the runner's XDG_RUNTIME_DIR or a real daemon.
COV_TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$COV_TMP_DIR"' EXIT
export XDG_RUNTIME_DIR="$COV_TMP_DIR/xdg-runtime"
mkdir -p "$XDG_RUNTIME_DIR"
chmod 700 "$XDG_RUNTIME_DIR"
export DOCKER_HOST="unix://$COV_TMP_DIR/docker.sock"
touch "$COV_TMP_DIR/docker.sock"

# Check one lcov file with the same rules. `LCOV` and `IGNORE` travel through
# the environment because the program itself is a heredoc.
check_lcov() {
    IGNORE="$IGNORE" LCOV="$1" python3 - <<'PY'
import os
import re
import sys

ignore = re.compile(os.environ["IGNORE"])
root = os.getcwd()
covered = missed = excluded = 0
gaps = []
current = None

# A single line may opt out of the gate with a trailing `// LCOV_EXCL_LINE`
# marker. This exists for statements that can only run when the OS refuses an
# operation we must still report (a socket write to a peer that vanished, an
# atomic rename that fails): keeping the error branch is right, faking the
# failure hermetically is not. The marker must sit on the statement itself, and
# the surrounding lines stay in the gate.
MARKER = "LCOV_EXCL_LINE"

# llvm emits a region for the closing delimiter of some blocks (`}`, `});`)
# that is never entered even when the block body runs. A line made only of
# closing delimiters carries no statement of its own, so it cannot be a real
# coverage gap: any unexecuted statement inside the block is still reported.
CLOSERS = re.compile(r"^[\s\}\)\]\;,]+$")
artifacts = 0
artifact_sites = []

with open(os.environ["LCOV"], encoding="utf8", errors="replace") as handle:
    for raw in handle:
        line = raw.strip()
        if line.startswith("SF:"):
            current = line[3:]
            current = current if ignore.search(current) is None else None
        elif current and line.startswith("DA:"):
            number, hits = line[3:].split(",")[:2]
            if int(hits) == 0:
                missed += 1
                gaps.append((current, int(number)))
            else:
                covered += 1

for path, number in gaps:
    text = ""
    try:
        with open(path, encoding="utf8", errors="replace") as src:
            for i, row in enumerate(src, 1):
                if i == number:
                    text = row.rstrip()
                    break
    except OSError:
        pass
    if MARKER in text:
        excluded += 1
        continue
    if CLOSERS.match(text):
        artifacts += 1
        artifact_sites.append((path, number))
        continue
    print(f"{os.path.relpath(path, root)}:{number}: {text.strip()[:120]}")

# The gate is over *included* lines: measured lines minus the two categories that
# carry no statement of their own (closing-delimiter artifacts) or that opted out
# explicitly (`LCOV_EXCL_LINE`). Reporting the raw percentage next to the gate
# percentage keeps both honest: the first shows what llvm measured, the second
# is the metric the gate and the CI job name actually promise.
total = covered + missed
included = total - excluded - artifacts
raw = 100.0 * covered / total if total else 100.0
pct = 100.0 * covered / included if included else 100.0
print(f"\nlines measured: {covered}/{total} ({raw:.2f}%)")
if excluded:
    print(f"excluded by `{MARKER}`: {excluded}")
if artifacts:
    print(f"closing-delimiter artifacts (this run): {artifacts} (no statement; not counted)")
    by_file = {}
    for path, number in artifact_sites:
        by_file.setdefault(path, []).append(number)
    for path, numbers in sorted(
        by_file.items(), key=lambda item: os.path.relpath(item[0], root)
    ):
        sites = ", ".join(str(number) for number in sorted(numbers))
        print(f"  {os.path.relpath(path, root)}: {sites}")
print(f"lines included: {covered}/{included} ({pct:.2f}%)")

if missed > excluded + artifacts:
    print(f"FAIL: {missed - excluded - artifacts} uncovered line(s).")
    sys.exit(1)

print("OK: every included line is covered (or explicitly excluded).")
PY
}

echo "==> pass 1/2: workspace under coverage (default features)"
cargo llvm-cov --workspace --lcov --output-path lcov.info \
    --ignore-filename-regex "$IGNORE" "${CARGO_ARGS[@]}"
PASS1="$(check_lcov lcov.info)" || { echo "$PASS1"; exit 1; }
echo "$PASS1"

echo "==> pass 2/2: workspace with the web feature explicitly on (feature-gated lines)"
cargo llvm-cov --workspace --features aria-agent-tools/web --lcov \
    --output-path lcov-web.info --ignore-filename-regex "$IGNORE" "${CARGO_ARGS[@]}"
PASS2="$(check_lcov lcov-web.info)" || { echo "$PASS2"; exit 1; }
echo "$PASS2"

# Only the totals belong in the committed snapshot: the per-file artifact line
# numbers move with branch hits and would make every unrelated code change dirty
# the document (v25 N25-5).
snapshot_totals() {
    printf '%s\n' "$1" | grep -E '^(lines measured:|excluded by|closing-delimiter artifacts \(this run\):|lines included:|OK:)'
}
# The source fingerprint pins the actual `.rs` files under `crates/`. The
# line-count tolerance absorbs compiler / llvm-cov drift only; a real source
# edit always changes this fingerprint and forces a snapshot refresh (v38 N38-5).
SOURCE_FINGERPRINT="$(python3 scripts/cov_snapshot.py fingerprint)"
SNAPSHOT="$(printf '==> pass 1/2: workspace under coverage (default features)\n%s\n==> pass 2/2: workspace with the web feature explicitly on (feature-gated lines)\n%s\n%s\n' "$(snapshot_totals "$PASS1")" "$(snapshot_totals "$PASS2")" "$SOURCE_FINGERPRINT")"
case "$SNAPSHOT_MODE" in
    --snapshot) python3 scripts/cov_snapshot.py update docs/coverage.md <<< "$SNAPSHOT" ;;
    --check-snapshot) python3 scripts/cov_snapshot.py check docs/coverage.md <<< "$SNAPSHOT" ;;
esac
