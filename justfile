default:
    @just --list

# Dev build. Carries `--features dev` (= plugins + dev_tools + test_utils, see
# Cargo.toml) so the binary it produces is the one the e2e suite can reuse:
# `playwright.coverage.config.ts` boots `target/debug/oxicloud` when it is
# fresh AND plugins-linked, and otherwise falls back to
# `cargo run --features dev` — a 5-minute rebuild on every
# e2e run. One flag here spends ~0 extra seconds (you were going to pay the
# wasmtime compile on the first e2e run anyway) and saves it every time after.
#
# Deliberately NOT `default = ["plugins"]` in Cargo.toml: that would link a
# large WASM engine into every operator's `cargo build --release` for a
# feature they must still switch on with OXICLOUD_ENABLE_PLUGINS=true. The
# flag belongs on the dev entry point, not in the crate's default.
#
# ⚠ Every recipe that WRITES `target/debug/oxicloud` carries the same flag —
# `run`, `run-debug`, `dev`, `test-caldav` — and that is the whole point.
# Cargo caches dependency units per feature set, so both sets coexist and
# switching is a one-time cost, not a rebuild each way. The binary PATH is
# what is shared: a bare `cargo run` overwrites the plugins binary with a
# non-plugins one, the e2e config's wasmtime probe then rejects it, and the
# next `just front-test` falls back to a full `cargo run --features dev`.
# One `just dev` session would otherwise silently undo this optimisation.
#
# `dev` also wants the feature on its own merits: without it the admin
# Plugins tab is dead in the local dev server, so it cannot be exercised.
#
# ALIGNED, on purpose: `test`, `test-mocks`, `test-integration` and the
# `dev_tools` generators use the same `dev` set. Every feature of this
# package is part of the lib's fingerprint, so a recipe with its own set
# recompiles the whole ~250k-line lib each time you switch to it — that is
# what made every `just fe-*` recipe (which runs the generators) rebuild
# Rust after a `just build`.
build:
    cargo build --features dev --bin oxicloud

release:
    # Build the SvelteKit SPA into static-dist/ (build.rs no longer bundles),
    # then compile the release binary which serves it.
    cd frontend && npm ci && npm run build
    cargo build --release

run:
    cargo run --features dev

# ── Docker image builds ──────────────────────────────────────────────────────
# Build the runtime image locally with BuildKit cargo cache mounts so repeat
# builds recompile only the crates that changed (true incremental). Routes the
# runtime stage to the `builder-cache` stage. A plain `docker build .` defaults
# to the slower `builder` stage that CI relies on for GitHub Actions layer
# caching — locally that recompiles the whole app crate on every source change,
# so prefer this recipe for iterating on the image. The cargo registry + target
# cache mounts persist in the local BuildKit cache across runs.
docker-build tag="oxicloud:dev":
    DOCKER_BUILDKIT=1 docker build \
        --build-arg BUILDER=builder-cache \
        --build-arg BIN_DIR=/app/bin \
        --tag {{tag}} \
        .

# Same incremental image but keeps the `data-testid` hooks (VITE_E2E=1) so the
# resulting image can back the Playwright e2e flow. Mirrors the build args the
# Testcontainers fixture passes (tests/e2e/fixtures/oxicloud-stack.ts).
docker-build-e2e tag="oxicloud-e2e:latest":
    DOCKER_BUILDKIT=1 docker build \
        --build-arg BUILDER=builder-cache \
        --build-arg BIN_DIR=/app/bin \
        --build-arg VITE_E2E=1 \
        --tag {{tag}} \
        .

run-debug:
    RUST_LOG=debug cargo run --features dev

# `--lib --bins --tests` instead of a bare `cargo test`: a bare run also
# COMPILES AND LINKS all ~80 `examples/bench_*` binaries (each one a full
# link against the lib) without running anything in them. `just check`
# (clippy `--all-targets`) still type-checks the examples. This also skips
# doctests — the crate has none (every fenced block in doc comments is
# tagged `text` / `ignore` / a non-Rust language); add `--doc` if that changes.
#
# `CARGO_BUILD_WARNINGS=deny` fails on warnings like CI's `-Dwarnings`, but
# without touching RUSTFLAGS — RUSTFLAGS is part of every dependency's
# fingerprint, so setting it here would rebuild all of them.
test_targets := "--lib --bins --tests"

# Older cargo silently ignores `CARGO_BUILD_WARNINGS`, so `test` would pass
# with warnings CI then rejects. Probe the running cargo on a throwaway crate
# (~1 s) rather than trusting a version number.
[private]
require-warnings-deny:
    #!/usr/bin/env bash
    set -euo pipefail
    d=$(mktemp -d); trap 'rm -rf "$d"' EXIT
    mkdir "$d/src"
    printf '[package]\nname = "probe"\nversion = "0.0.0"\nedition = "2021"\n' > "$d/Cargo.toml"
    echo 'fn main() { let unused = 0; }' > "$d/src/main.rs"
    if CARGO_BUILD_WARNINGS=deny CARGO_TARGET_DIR="$d/target" \
        cargo check -q --offline --manifest-path "$d/Cargo.toml" 2>/dev/null; then
        echo "error: $(cargo --version) ignores CARGO_BUILD_WARNINGS=deny, so warnings would not fail this run the way they fail CI. Update the toolchain: rustup update" >&2
        exit 1
    fi

test: require-warnings-deny
    CARGO_BUILD_WARNINGS=deny cargo test --workspace --features dev {{test_targets}}

# Mocks are generated under `cfg(test)`, so `test` already runs them.
test-mocks: test

# Run one benchmark by name, or every registered bench when no name
# is passed. `name` is the `bench_*` basename under `benches/` (omit
# the `.rs`); `args` are forwarded verbatim to the bench binary,
# which may define its own CLI flags.
#
# Examples:
#   just benchmark                              # every bench — ~80, long
#   just benchmark bench_db_pool
#   just benchmark bench_blob_manifest --iterations 100
#
# The recipe owns the Postgres lifecycle: it spawns the shared test
# container on port 5433 via `tests/common/spawn-db.sh` (which does a
# `docker compose down -v` first, so every run starts on a blank
# schema — leftover fixtures from a prior run cannot skew the numbers)
# and tears it down with `tests/common/stop-db.sh` on exit, pass or
# fail. `DATABASE_URL` points at that container; DB-free benches
# ignore the variable.
#
# Sharing the test DB (5433) with the Hurl / integration-tests harness
# rather than carrying a dedicated bench container means there is only
# one piece of docker plumbing to maintain and the azurite/backend
# setup already wired for tests comes along for free. The cost is
# mutual exclusion: do NOT run `just benchmark` while `just api-test`
# or `just test-integration` is in flight — the spawn-side `down -v`
# would wipe that run's DB. The dev sandbox (5432) is untouched.
#
# Benchmarks are compiled with the bench profile (release-like) and
# gated on the `bench` feature, matching the one-off invocation each
# `[[bench]]` entry in `Cargo.toml` expects.
benchmark name='' *args='':
    #!/usr/bin/env bash
    set -euo pipefail
    # `trap` on EXIT so a bench panic or `cargo bench` non-zero exit
    # still returns the container to a stopped state. `|| true` on the
    # stop so a teardown that races a concurrent teardown doesn't
    # overwrite the real exit code with its own.
    trap './tests/common/stop-db.sh || true' EXIT
    ./tests/common/spawn-db.sh
    # spawn-db only starts the container; migrations are a separate
    # step. Mirror `test-integration`'s sequence so DB-touching benches
    # see `auth.users`, `storage.*`, etc. instead of "relation does not
    # exist".
    PGHOST=localhost PGPORT=5433 PGUSER=oxicloud_test PGPASSWORD=oxicloud_test \
        PGDATABASE=oxicloud_test \
        bash tests/common/init-test-schema.sh
    # `OXICLOUD_BASE_URL` points at a dedicated bench port (8088) rather
    # than the sandbox default of 8086. Mirrors the `api-test` discipline
    # (which uses 8087 via `tests/api/test.env`) so a bench that hits a
    # live oxicloud (today only `bench_capabilities_static`) cannot
    # accidentally touch the dev sandbox. Nothing listens on 8088 by
    # default — the HTTP calls fail fast with a connection-refused
    # rather than exfiltrating to the sandbox. Operators who want
    # meaningful end-to-end numbers spawn an oxicloud server on 8088
    # themselves before invoking the bench.
    #
    # Empty `name` = sweep everything (`cargo bench` with no `--bench`
    # filter builds and runs every registered bench). A named bench
    # scopes the build to its single binary, which is the fast path
    # for iterating on one regression anchor.
    export DATABASE_URL=postgres://oxicloud_test:oxicloud_test@localhost:5433/oxicloud_test
    export OXICLOUD_BASE_URL=http://127.0.0.1:8088
    # Just `bench` — NOT `dev,bench`. AGENTS.md § "Keep one feature
    # set locally" advises folding into `dev` to share fingerprints
    # across recipes, but `dev` pulls in `plugins` → `extism` →
    # `wasmtime` + `cranelift-*` (~40 crates, ~10 min the first
    # time). None of the benchmarks exercise wasmtime, so paying
    # that cost to share incremental cache with other recipes is a
    # net loss if the operator's day-to-day isn't `--features dev`.
    # The cache divergence is acceptable: benchmarks are run rarely
    # and target the release profile anyway, which already has its
    # own `target/release/` cache separate from `target/debug/`.
    if [[ -z "{{name}}" ]]; then
        cargo bench --features=bench -- {{args}}
    else
        cargo bench --features=bench --bench {{name}} -- {{args}}
    fi

# List every bench target so `just benchmark <TAB>` has something to
# complete against. Reads the `[[bench]]` names out of Cargo.toml
# without invoking cargo — cheap, independent of the build state.
benchmark-list:
    @grep -A1 '^\[\[bench\]\]' Cargo.toml | grep '^name =' | sed 's/name = "\(.*\)"/\1/'

# Source-based line coverage (HTML + summary) via cargo-llvm-cov.
# Requires `cargo install cargo-llvm-cov` and llvm-tools (rustup component
# llvm-tools-preview, or set LLVM_COV / LLVM_PROFDATA to an llvm-binutils).
# Unit tests only (no DB). Pass a filter: `just coverage external_mount`.
coverage filter='':
    cargo llvm-cov --lib --html {{ if filter == '' { '' } else { '--' } }} {{filter}}
    cargo llvm-cov --lib --summary-only {{ if filter == '' { '' } else { '--' } }} {{filter}}

# Coverage including the testcontainers integration tests (needs docker).
coverage-integration filter='mount':
    cargo llvm-cov --features integration_tests --lib --summary-only -- {{filter}}
# Give testcontainers a Docker-compatible socket when the container
# runtime is podman.
#
# WHY this exists: `testcontainers` (used by the external-mount integration
# tests via `src/mount_it_support.rs`) talks to a DOCKER daemon through
# bollard, which knows `unix://` and `tcp://` only. podman's own SSH
# connection is neither.
#
# WHY podman-mac-helper is not enough: it installs
# `/var/run/docker.sock -> ~/.local/share/containers/podman/machine/podman.sock
# -> $TMPDIR/podman/<machine>-api.sock`. That chain ends inside `/var/folders`,
# which macOS launchd scopes per session and garbage-collects — so it works
# right after `podman machine start` and dangles later. A socket under $HOME
# does not have that problem.
#
# WHY `~/.docker/run/docker.sock` and NOT a DOCKER_HOST export: that is the
# third path testcontainers probes on its own when no DOCKER_HOST is set
# (`testcontainers-0.25.2/src/core/env/config.rs`: /var/run/docker.sock,
# then $XDG_RUNTIME_DIR/.docker/run/docker.sock, then this one). Serving it
# there means NOTHING has to be exported — an exported variable that reached
# one shell and not the one running `just` is how this failed after the
# socket itself was already working.
#
# The SSH port CAN change across `podman machine start` (observed 65441 ->
# 62004; a later restart kept it), so it is derived here rather than written
# down. Re-run this after a reboot or a machine restart: the forward dies
# with the machine even when the port survives. Idempotent — it probes the
# existing socket and rebuilds only when the API does not answer, which is
# what a restart leaves behind.
#
#   just podman-docker-socket      # then just test-integration, no exports
podman-docker-socket:
    #!/usr/bin/env bash
    set -euo pipefail
    sock="$HOME/.docker/run/docker.sock"
    mkdir -p "$(dirname "$sock")"
    key="$HOME/.local/share/containers/podman/machine/machine"
    if [[ ! -f "$key" ]]; then
      echo "no podman machine key at $key — is this a podman machine setup?" >&2
      exit 1
    fi
    # An existing forward to a DEAD machine leaves a stale socket behind, so
    # probe it and only rebuild when it does not answer.
    if [[ -S "$sock" ]] && curl -s --max-time 3 --unix-socket "$sock" \
         http://d/v1.41/version >/dev/null 2>&1; then
      echo "already serving at $sock (no DOCKER_HOST needed)"
      exit 0
    fi
    uri=$(podman system connection list --format json \
          | python3 -I -c 'import json,sys; print(next(c["URI"] for c in json.load(sys.stdin) if c.get("Default")))')
    eval "$(python3 -I -c "
    import urllib.parse as u
    p = u.urlparse('$uri')
    print(f'port={p.port}; rsock={p.path}; ruser={p.username}; rhost={p.hostname}')
    ")"
    rm -f "$sock"
    ssh -fN -p "$port" -i "$key" \
        -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
        -L "$sock:$rsock" "$ruser@$rhost"
    sleep 1
    if ! curl -s --max-time 5 --unix-socket "$sock" http://d/v1.41/version >/dev/null; then
      echo "forwarded $sock but the Docker API did not answer" >&2
      exit 1
    fi
    echo "serving the podman socket at $sock (no DOCKER_HOST needed)"


# DB-dependent integration tests gated on `--features integration_tests`.
# Spins up the test postgres on port 5433 first. Requires one row in
# auth.users on the test DB (start the server against it once to seed).
#
# IMPORTANT: DATABASE_URL is pinned to the test container on port 5433
# so a stray DATABASE_URL in `.env` (which `set dotenv-load` at the top
# of this file would otherwise leak in) cannot point the tests at the
# real dev DB. The test pool helpers also refuse non-`oxicloud_test`
# URLs as defence in depth.
test-integration filter='': require-warnings-deny
    bash tests/common/spawn-db.sh
    PGHOST=localhost PGPORT=5433 PGUSER=oxicloud_test PGPASSWORD=oxicloud_test \
      PGDATABASE=oxicloud_test \
      bash tests/common/init-test-schema.sh
    DATABASE_URL='postgres://oxicloud_test:oxicloud_test@localhost:5433/oxicloud_test' \
      CARGO_BUILD_WARNINGS=deny \
      cargo test --workspace --features dev,integration_tests --tests {{filter}}
    bash tests/common/stop-db.sh

test-one name:
    cargo test --features dev {{test_targets}} {{name}}

fmt:
    cargo fmt --all

fmt-check:
    cargo fmt --all --check

lint:
    cargo clippy --all-features --all-targets -- -D warnings

check:
    cargo fmt --all --check
    # `--all-features` includes `integration_tests`, so the
    # `#[cfg(feature = "integration_tests")]` modules are COMPILED and linted
    # here. Without them a warning inside one reaches nobody until CI, which
    # builds them with `-Dwarnings` — that gap sent a red run on
    # `feat/refresh-token-grace` (2026-11-14) after four green local recipes.
    # (This used to need `RUSTFLAGS='--cfg integration_tests'`, which made
    # every switch between this recipe and `test`/`build` rebuild all deps.)
    cargo clippy --all-features --all-targets -- -D warnings


# Verify every new sqlx migration this branch introduces has a
# timestamp STRICTLY greater than any migration already on the target
# branch (default: main). Guards against the "PR is fine at creation
# but got overtaken by a later-timestamped migration merging first"
# case that would trip sqlx strict-mode on deploy — and the local case
# where you rebased and now your migration file is out-of-order vs.
# what your dev DB already applied.
#
# Usage:
#   just check-migrations            # compares against origin/main
#   just check-migrations dev        # compares against origin/dev
#
# Same logic runs in `.github/workflows/migrations.yml` on every PR.
check-migrations base='main':
    #!/usr/bin/env bash
    set -euo pipefail
    git fetch --quiet origin {{base}}
    base_max=$(git ls-tree -r "origin/{{base}}" --name-only -- migrations/ \
        | grep -oE 'migrations/[0-9]{14}_' \
        | sed 's|migrations/||; s|_$||' \
        | sort | tail -1)
    if [[ -z "$base_max" ]]; then
        echo "No migrations on origin/{{base}} — skipping ordering check."
        exit 0
    fi
    # Working-tree view (not "committed on HEAD"): compare the CURRENT
    # migrations/ directory against origin/{{base}}'s. That way an
    # uncommitted `git mv OLD NEW` shows up as "NEW is new," so you can
    # `just check-migrations` immediately after renaming without having
    # to commit first. CI checks out HEAD onto a clean tree, so working-
    # tree == HEAD there and the semantics coincide with the old
    # `origin/main...HEAD` diff.
    #
    # Uses `ls migrations/` (not `git ls-files`) so untracked new
    # migrations (freshly-created files before `git add`) are also
    # covered — the sqlx applier reads the filesystem too.
    current=$(ls migrations/ 2>/dev/null \
        | grep -E '^[0-9]{14}_.*\.sql$' \
        | sort)
    base_files=$(git ls-tree -r "origin/{{base}}" --name-only -- migrations/ \
        | grep -oE 'migrations/[0-9]{14}_[^/]+\.sql$' \
        | sed 's|migrations/||' \
        | sort)
    new=$(comm -23 <(echo "$current") <(echo "$base_files") \
        | grep -E '^[0-9]{14}_' || true)
    if [[ -z "$new" ]]; then
        echo "No new migrations on this branch — nothing to check."
        exit 0
    fi
    fail=0
    for m in $new; do
        ts=$(echo "$m" | grep -oE '^[0-9]{14}')
        if [[ "$ts" -le "$base_max" ]]; then
            echo "ERROR: migrations/$m has timestamp $ts, not strictly > origin/{{base}}'s latest ($base_max)."
            echo "       Rename to a timestamp > $base_max to avoid sqlx strict-mode errors on deploy."
            fail=1
        fi
    done
    if [[ $fail == 0 ]]; then
        echo "OK — all new migrations post-date origin/{{base}}'s latest ($base_max)."
    fi
    exit $fail


wasm-check:
    cd wasm/oxicloud-hash; cargo fmt --all
    cd wasm/oxicloud-hash; cargo clippy --all-features --release -- -D warnings

wasm-test:
    cd wasm/oxicloud-hash; cargo test --release

# Run the host plugin-runtime tests (compiles the Extism/wasmtime runtime).
# Every test with "plugin" in its path — the `plugins::` module plus the
# plugin wiring elsewhere (admin endpoints, lifecycle hooks, DI). `just test`
# runs them too, since `dev` includes `plugins`.
test-plugins:
    cargo test --features dev {{test_targets}} plugin

# Rebuild the committed plugin .wasm fixtures from wasm/oxicloud-plugin-hello/.
# Requires the wasm32 target (devenv provides it; else `rustup target add
# wasm32-unknown-unknown`). Commit the regenerated files; CI fails on drift.
plugin-build:
    bash scripts/build-plugin-hello.sh

# Build the example plugin and bundle plugin.toml + .wasm into an installable
# .zip at dist/oxicloud-plugin-hello.zip (upload via the admin Plugins tab).
plugin-example-zip:
    bash scripts/build-plugin-zip.sh

# fmt + clippy the example plugin crate (standalone workspace, wasm32 target).
plugin-check:
    cd wasm/oxicloud-plugin-hello; cargo fmt --all
    cd wasm/oxicloud-plugin-hello; cargo clippy --target wasm32-unknown-unknown --release -- -D warnings

# audit security (condition: cargo install cargo-audit)
audit:
    cargo audit

# Regenerate `resources/gen/asyncapi.json`
gen-openapi-schema:
    cargo run --features dev --bin generate-openapi

# ─── The three OpenAPI gates ────────────────────────────────────────────
#
# `resources/gen/openapi.json` is a COMMITTED artefact generated from the
# `#[utoipa::path(...)]` attributes. Three separate recipes guard it, and
# they answer three different questions — none substitutes for another:
#
#   check-openapi-gen       Is the committed spec REPRODUCIBLE?
#                           Regenerates it (plus the TS SDK) and fails on
#                           any diff. Catches "edited a handler, forgot to
#                           regenerate". Compares committed vs generated,
#                           both on THIS branch. No network, no base ref.
#                           PRE-PUSH ONLY — it fails by construction while
#                           a regenerated spec is uncommitted, so it is
#                           not part of `just check-openapi`.
#                           CI job: `openapi-spec-drift`.
#
#   check-openapi-lint      Is it TRUE?
#                           Semantic lint via Redocly. Reads the spec on
#                           its own — no second copy to compare against —
#                           and asks whether it describes the server that
#                           actually exists: chiefly, does every operation
#                           declare whether it needs a token.
#                           CI: a step inside `openapi-spec-drift`.
#
#   check-openapi-breaking  Is it COMPATIBLE with what shipped?
#                           Diffs this branch's spec against the base
#                           branch's via `oasdiff` and fails on an
#                           unlisted breaking change. Compares two
#                           branches. Needs `oasdiff` + a fetched base.
#                           CI job: `openapi-breaking-check`.
#
# Mnemonic: -gen is fresh, -lint is correct, -breaking is compatible.
#
# `just check-openapi` runs the last two — the pair that is meaningful on
# uncommitted work. Freshness is a question about what you COMMITTED, so
# it belongs to `just pre-pull-request` and CI, not to the dev loop.
#
# ────────────────────────────────────────────────────────────────────────

# Gate 1 of 3 — REPRODUCIBILITY. See the block above for how this differs
# from `check-openapi-breaking` and `check-openapi-lint`.
#
# Local mirror of the `openapi-spec-drift` CI job. Regenerates
# `resources/gen/openapi.json` from the `#[utoipa::path(...)]`
# attributes scattered across the handlers and fails if the
# committed file differs from the fresh output. Included in
# `pre-pull-request` so developers catch drift BEFORE pushing —
# the CI job is belt-and-braces, not the only defence.
#
# Run this when you are ready to push, not while iterating: the git
# assertion fails for as long as the regenerated spec is uncommitted,
# which is why `just check-openapi` leaves it out.
#
# OpenAPI gate 1/3 — is the committed spec reproducible (pre-push)?
check-openapi-gen: gen-openapi-schema
    #!/usr/bin/env bash
    set -euo pipefail
    # Split the drift check into two halves so `.info.version` churn
    # (build.rs feeds `git describe`'s nearest-tag output into it, so
    # the value depends on the clone's history / tag state) doesn't
    # false-positive on schema-clean regenerations. SCHEMA drift is
    # the signal; `info.version` is build metadata.
    #
    #   1. openapi.json: structural diff via jq, ignoring `.info.version`.
    #   2. SDK tree: raw `git diff --exit-code` — nothing there embeds
    #      the version (verified by grep), so a plain byte diff is
    #      still the right gate.
    schema_drift=0
    if ! diff -u \
            <(git show HEAD:resources/gen/openapi.json | jq --sort-keys 'del(.info.version)') \
            <(jq --sort-keys 'del(.info.version)' resources/gen/openapi.json); then
        schema_drift=1
    fi
    sdk_drift=0
    if ! git diff --exit-code frontend/src/lib/api/generated; then
        sdk_drift=1
    fi
    if [ $schema_drift -ne 0 ] || [ $sdk_drift -ne 0 ]; then
        echo ""
        echo "❌ OpenAPI drift: committed files differ from the fresh generator output."
        echo "   Someone edited a #[utoipa::path] attribute (added a handler, changed"
        echo "   a schema, renamed a path) without regenerating. Fix:"
        echo "     git add resources/gen/openapi.json frontend/src/lib/api/generated/"
        echo "     git commit -m 'chore(openapi): regenerate spec'"
        exit 1
    fi
    echo "✅ OpenAPI spec: committed files match generator output (ignoring info.version)"

# Gate 3 of 3 — COMPATIBILITY. See the block above for how this differs
# from `check-openapi-gen` and `check-openapi-lint`.
#
# Was named `check-openapi` until the third gate landed, which made the
# bare name misleading: it reads as the umbrella but only ever ran the
# breaking-change diff. `check-openapi` is now that umbrella.
#
# Local mirror of the `openapi-breaking-check` CI job. Diffs
# `resources/gen/openapi.json` on this branch against `origin/main`
# via `oasdiff breaking`, tuned by `checks/openapi/severity.conf` and
# `checks/openapi/breaking-allow.conf`. Fails on the first unlisted
# breaking change — same contract the CI enforces, so running this
# locally before pushing catches surprises in the fast feedback loop.
#
# Requires `oasdiff` on PATH. Install via `brew install oasdiff` on
# macOS or grab a release binary from https://github.com/oasdiff/oasdiff/releases.
# That dependency is why `pre-pull-request` runs the other two gates but
# not this one.
#
# OpenAPI gate 3/3 — is the spec compatible with the base branch?
check-openapi-breaking: gen-openapi-schema
    #!/usr/bin/env bash
    set -euo pipefail
    if ! command -v oasdiff >/dev/null; then
        echo "❌ oasdiff not found on PATH."
        echo "   brew install oasdiff"
        echo "   or: https://github.com/oasdiff/oasdiff/releases"
        exit 1
    fi
    # Resolve the base ref. `origin/HEAD` is set by `git clone` to
    # whatever branch the remote considers default, so this works in
    # repos where mainline is `master`, or where someone's fork has a
    # different default. Falls back to a literal `origin/main` only
    # when `origin/HEAD` isn't configured — not a silent assumption,
    # the user sees the fallback printed below. `BASE_REF` env
    # override lets a developer diff against a feature branch or a
    # specific tag when needed.
    BASE_REF="${BASE_REF:-$(git symbolic-ref --short refs/remotes/origin/HEAD 2>/dev/null || echo origin/main)}"
    echo "ℹ Comparing resources/gen/openapi.json against ${BASE_REF}"
    # Fetch so a stale local baseline doesn't let a drift slip
    # through. `|| true` keeps the check runnable offline — the
    # baseline just stays whatever is already in the local repo.
    git fetch --quiet origin "${BASE_REF#origin/}" || \
        echo "⚠ fetch failed; comparing against the LOCAL copy of ${BASE_REF}"
    # `breaking-files` compares the given spec against its own path in
    # the base ref — no manual `git show` dance, no temp files.
    # Two companion files in `checks/openapi/` tune the gate:
    #   * `severity.conf` downgrades rules we never want to block on
    #     (e.g. adding values to a response enum).
    #   * `breaking-allow.conf` carries per-signal exceptions for the
    #     request-side tightenings we DO block on.
    oasdiff breaking-files \
        --base "${BASE_REF}" \
        --fail-on ERR \
        --severity-levels checks/openapi/severity.conf \
        --err-ignore checks/openapi/breaking-allow.conf \
        resources/gen/openapi.json
    echo "✅ OpenAPI: no breaking changes vs ${BASE_REF}"

# Gate 2 of 3 — CORRECTNESS. See the block above `check-openapi-gen` for
# how this differs from the other two.
#
# Local mirror of the lint step in the `openapi-spec-drift` CI job.
# Semantic lint of `resources/gen/openapi.json` via Redocly, tuned by
# `checks/openapi/redocly.yaml` — which carries the rationale for every
# rule that is on AND every rule that is deliberately off.
#
# Unlike the other two gates this one needs nothing to compare against —
# no regenerated copy, no base branch. It reads the spec alone and asks
# whether it describes the server that exists.
#
# Chiefly it enforces `security-defined`: every operation must say whether
# it needs a token. `security(("bearerAuth" = []))` for the protected
# ones, `security()` — an empty requirement — for the genuinely public
# ones. Omitting it entirely is what this catches, and it caught 14 on
# introduction (all of `/api/people*`, the app-password endpoints, and
# the authenticated half of `/api/auth/device/*`).
#
# Note the spec is OpenAPI 3.1, which Redocly lints natively. Most
# Swagger-branded tooling is 3.0-only and will object to valid 3.1
# constructs here (`type: ["string","null"]`, `$ref` with siblings) —
# those are not defects. See the header of `checks/openapi/redocly.yaml`.
#
# Needs no install step: `npx` fetches Redocly on demand. Pinned so the
# gate can't shift under us when upstream adds a rule.
#
# OpenAPI gate 2/3 — does the spec describe the server that exists?
check-openapi-lint: gen-openapi-schema
    #!/usr/bin/env bash
    set -euo pipefail
    npx --yes @redocly/cli@2.78.0 lint \
        resources/gen/openapi.json \
        --config checks/openapi/redocly.yaml \
        --format=stylish \
        --max-problems=400
    echo "✅ OpenAPI: semantic lint clean"

# The dev-loop OpenAPI check: gates 2 and 3, correct then compatible.
#
# This name used to mean only the breaking-change diff, which is now
# `check-openapi-breaking`.
#
# Deliberately NOT including gate 1. `check-openapi-gen` asserts
# `git diff --exit-code` over the generated files, so it necessarily
# FAILS for as long as a regenerated spec sits uncommitted — which is
# the entire time you are working on a handler. Running it here would
# report drift on every invocation and train you to ignore the output.
# It also adds nothing while iterating: `gen-openapi-schema` is already
# a dependency of all three recipes, so the spec is regenerated either
# way; only the git assertion differs. Drift is a pre-push question, and
# `pre-pull-request` + the CI job ask it there.
#
# Both legs below are happy with uncommitted work: the lint reads the
# file on disk, and `oasdiff` compares that file against the base ref
# rather than against the index.
#
# Needs `oasdiff` on PATH for the breaking leg, which is why
# `pre-pull-request` lists the individual recipes rather than this one.
#
# The OpenAPI gates that are meaningful on uncommitted work.
check-openapi: check-openapi-lint check-openapi-breaking

# Regenerate `resources/gen/asyncapi.json` — the WS surface's spec,
# analogue of openapi.json. Built from the `Topic`, `MessageBusEvent`,
# and `error_code` constants in `application/ports/message_bus_ports.rs`
# so the spec stays in sync with the wire by construction.
gen-asyncapi-schema:
    cargo run --features dev --bin generate-asyncapi

# Regenerate frontend TypeScript DTOs from `resources/gen/asyncapi.json`
# via `@asyncapi/modelina`. Chained to `asyncapi` so the JSON spec is
# always fresh before Modelina consumes it — running one entry point
# with two dependent steps is cheaper cognitively than remembering to
# regenerate the spec first. Cargo incremental keeps the Rust side
# near-instant when nothing changed; Modelina then rewrites the FE
# .ts files (idempotent — same input → same output, CI dirty-tree
# check catches genuine drift).
#
# Output lands in `frontend/src/lib/api/generated/asyncapi/`; consumers
# import from there but never edit those files. Lives next to the
# OpenAPI SDK's `src/lib/api/generated/openapi/` under a shared root.
gen-asyncapi: gen-asyncapi-schema
    cd frontend && npm run gen:asyncapi

# Local mirror of the `asyncapi-spec-drift` CI job. Regenerates
# both artefacts and fails if the committed files differ from the
# fresh generator output. Included in `pre-pull-request` so
# developers catch drift BEFORE pushing — the CI job is
# belt-and-braces, not the only defence.
#
# Depends on `asyncapi-client` which itself depends on `asyncapi`, so the
# whole chain runs; then we assert on `git diff --exit-code` over
# the two paths we care about.
check-asyncapi-gen: gen-asyncapi
    #!/usr/bin/env bash
    set -euo pipefail
    # Split as in `check-openapi-gen` — ignore `.info.version` on the
    # spec file (build.rs derives it from `git describe`, so dev and
    # CI can produce different values for a schema-clean regeneration),
    # byte-compare the DTO tree (nothing there carries the version).
    schema_drift=0
    if ! diff -u \
             <(git show HEAD:resources/gen/asyncapi.json | jq --sort-keys 'del(.info.version)') \
             <(jq --sort-keys 'del(.info.version)' resources/gen/asyncapi.json); then
        schema_drift=1
    fi
    dto_drift=0
    if ! git diff --exit-code frontend/src/lib/api/generated/asyncapi/; then
        dto_drift=1
    fi
    if [ $schema_drift -ne 0 ] || [ $dto_drift -ne 0 ]; then
        echo ""
        echo "❌ message-bus spec drift: committed files differ from the fresh"
        echo "   generator output. Fix:"
        echo "     git add resources/gen/asyncapi.json frontend/src/lib/api/generated/asyncapi/"
        echo "     git commit -m 'chore(bus): regenerate spec + DTOs'"
        exit 1
    fi
    echo "✅ message-bus spec: committed files match generator output (ignoring info.version)"

# Regenerate the backend OpenAPI document and the typed frontend client.
# The generated directory is disposable: never edit its contents by hand.
gen-openapi: gen-openapi-schema
    cd frontend && npm run gen:openapi

gen-fe-api: gen-openapi gen-asyncapi

db:
    docker compose up -d postgres

db-down:
    docker compose down

# Frontend design-system / a11y guardrails (pure Node, no deps). The entry
# point the UI/UX workflow uses; delegates to `front-design`.
frontend-check: front-design

# End-to-end Playwright — SvelteKit SPA suite (tests/e2e/spa/).
# Default target for all e2e work since the frontend migration.
# Depends on `fe-build-e2e`: the runner serves `./static-dist/`, so
# the built assets have to be current with `COVERAGE=1 VITE_E2E=1`
# instrumentation or the SPA-side data-testids won't exist. Server
# stdout/stderr is captured at `tests/e2e/server-startup.log`;
# `tail -F` it in another terminal to see the cold-start progress
# (webServer boot can take minutes on a cold cargo cache and the
# `list` reporter prints nothing until the first test runs).
front-test: fe-build-e2e
    cd tests/e2e && npm run test:coverage

# Frontend design-system guardrails — pure Node, no extra deps, run against the
# SvelteKit frontend (frontend/). Locale completeness, dead-token report, and
# brand-mark drift. For the full svelte-check/eslint/stylelint/prettier gate use
# `just fe-check` (needs the frontend devDependencies installed).
front-design:
    node --test scripts/theme-tools.test.mjs
    node scripts/check-locales.mjs
    node scripts/check-dead-tokens.mjs
    node scripts/check-brand-drift.mjs


# Hurl-driven functional tests (starts postgres + server, tears down after).
#
# Four runners — each isolated, brings up its own sidecars + server config:
#   * tests/api/run.sh              — REST API surface, default server.env
#   * tests/webdav/run.sh           — native WebDAV + NextCloud DAV, default server.env
#   * tests/webdav-drive-root/run.sh — WebDAV `OXICLOUD_WEBDAV_DRIVE_PATH=""`
#                                     variant (drive listing served at
#                                     `/webdav/` instead of `/webdav/@drive/`).
#                                     Server launched with
#                                     --config server-webdav-drive-root.env
#                                     so the default runners stay on the
#                                     `"@drive"` config.
#   * tests/oidc/run.sh             — OIDC SSO end-to-end against a fake IdP
#                                     (tests/oidc/fake_idp, a Node
#                                     panva/oidc-provider wrapper); server
#                                     launched with
#                                     --config server-with-oidc.env so the
#                                     api and webdav suites stay on the
#                                     OIDC-off config.
#   * tests/oidc/run-sso-only.sh    — SSO-only posture + first-admin
#                                     bootstrap (#112), own ports 8090/1081.
#   * tests/oidc/run-manual-sso-only.sh — NOT part of this chain (see
#                                     `oidc-manual-sso-only` below): a
#                                http://localhost:8090/files/1bf4713c-891e-46fb-acf0-b10231fe32c8     human-run check that OIDC-as-only-
#                                     login-method actually redirects a
#                                     real browser, which the curl-driven
#                                     suite above can't observe.
#
# Same chain runs in CI under the `test-api` job in
# .github/workflows/ci.yml; keep the order in sync so a local pass means
# CI passes.
test-api:
    #!/usr/bin/env bash
    set -x
    set -euo pipefail
    ./tests/api/run.sh
    ./tests/api/run.sh base_path_gates
    ./tests/webdav/run.sh
    ./tests/webdav-drive-root/run.sh
    ./tests/oidc/run.sh
    ./tests/oidc/run-sso-only.sh
    if which litmus >/dev/null 2>/dev/null
    then
        ./tests/webdav/run-litmus.sh
    else
        echo "XXX litmus webdav not found, ignore test"
    fi

# backward compat
api-test: test-api

test-bundle:
    ./tests/bundled-binary/run.sh

# CalDAV client-driven conformance suite.
#
# Drives OxiCloud through the maintained `python-caldav` client library
# — the same VObject/RFC 5545 stack Thunderbird / DAVx⁵ / Gnome Calendar
# use. Complements Hurl coverage (which exercises raw HTTP) by proving
# a real client can round-trip recurring events, per-instance overrides
# (RFC 5545 §3.8.4.4), and all-day masters (the shape #528 was filed
# against).
#
# Not chained into `test-api` because it needs python3; run explicitly.
# The orchestrator spawns its own postgres + server on port 8091 so it
# can run in parallel with test-api/webdav.
#
# Runs `cargo build` first so the orchestrator always sees a fresh
# binary. run-pycaldav.sh itself doesn't rebuild — it uses whatever
# binary is on disk (CI pattern: pre-built release artifact). Doing
# the build here in the recipe means local iterative dev never runs
# pytest against a stale binary from an earlier `cargo check`, while
# CI still gets to skip the recompile.
test-caldav:
    #!/usr/bin/env bash
    set -euo pipefail
    if ! command -v python3 >/dev/null 2>&1; then
        echo "XXX python3 not found — skipping CalDAV client-driven tests"
        exit 0
    fi
    cargo build --features dev --bin oxicloud
    ./tests/caldav/run-pycaldav.sh

# Sync-convergence suite: the real Nextcloud desktop sync engine
# (`nextcloudcmd`, pinned Docker image built from tests/nextcloudcmd/
# Dockerfile) syncs against OxiCloud while files change on both sides;
# local and server trees must end byte-identical. Same fresh-binary rule
# as test-caldav. Extra args go to pytest, e.g. `just test-nextcloudcmd -k churn`.
test-nextcloudcmd *ARGS:
    cargo build --features dev --bin oxicloud
    ./tests/nextcloudcmd/run.sh {{ARGS}}

# Manual, human-run: launches OxiCloud with OIDC as the ONLY login method
# (fake IdP on :1081, server on :8090) and waits for you to eyeball the
# /login auto-redirect in a real browser. Not part of `just test-api` —
# there's no automated assertion here, it's a visual check. Ctrl-C to stop.
#oidc-manual-sso-only:
#    bash tests/oidc/run-manual-sso-only.sh

# ---------------------------------------------------------------------------
# SvelteKit frontend (frontend/) — the only frontend. These `fe-*` recipes
# drive its dev server, build, lint and tests.
# ---------------------------------------------------------------------------

# install frontend dependencies
fe-install:
    cd frontend && npm ci

# Vite dev server only (HMR) — backend must already be running on :8086.
# `gen-fe-api` prereq runs once at start; Vite's watcher picks up
# any subsequent regenerations for HMR.
fe-dev: gen-fe-api
    cd frontend && npm run dev

# build the SPA (Phase 0: -> frontend/build; Phase 5: -> static-dist).
# `gen-fe-api` prerequisite (which itself depends on `asyncapi`)
# guarantees `frontend/src/lib/api/generated/asyncapi/*.ts` is in sync
# with the Rust-side wire spec before Vite compiles — no stale-DTO
# window in local dev. CI still runs a dirty-tree check on the
# generated files as belt-and-braces.
fe-build: gen-fe-api
    cd frontend && npm run build

# Build the SPA with e2e instrumentation for the Playwright coverage
# suite. Same gen-fe-api prereq as `fe-build` — the E2E build must
# see the same generated DTOs the release build sees. Both env vars
# are load-bearing:
#   * VITE_E2E=1  — keeps the `data-testid` tile hooks the release
#                   build strips, so `page.getByTestId(filename)` and
#                   the drop-zone / preferences selectors work.
#   * COVERAGE=1  — Istanbul-instruments the SPA so per-test
#                   `window.__coverage__` lands in `.nyc_output/`
#                   (see `playwright.coverage.config.ts`). Missing
#                   this makes the runner start but the coverage
#                   report empty.
# Called automatically by `front-test`; run manually if you're
# invoking Playwright directly.
fe-build-e2e: gen-fe-api
    cd frontend && COVERAGE=1 VITE_E2E=1 npm run build

# svelte-check + eslint + stylelint + prettier. Depends on
# `gen-fe-api` so svelte-check sees current generated types (a stale
# import would surface as a TS error at check time — better to
# regenerate first than chase phantom errors).
fe-check: gen-fe-api
    cd frontend && npm run check

# Vitest unit/component tests. Same gen-fe-api prereq — tests that
# import from `lib/api/generated/asyncapi` need it fresh.
fe-test: gen-fe-api
    cd frontend && npm run test:unit

# ─────────────────────────── Docs (VitePress) ───────────────────────────
#
# The public-facing site at https://diocrafts.github.io/OxiCloud/,
# built from `docs/`. Sibling to the frontend recipes above.
#
# The `docs-*` recipes depend on both `openapi` and `asyncapi` so the
# JSON specs under `resources/gen/` are always fresh before VitePress
# copies them into `docs/public/api/`. Committed specs act as the
# source-of-truth in CI (deploy-docs workflow has no Rust toolchain).

docs-install:
    cd docs && npm install

# Regenerate the two API-reference specs then start the VitePress dev
# server. The npm `predocs:dev` hook (see docs/package.json) also
# regenerates `docs/public/api/` from the JSON on `resources/gen/`.
docs-dev: gen-openapi gen-asyncapi docs-install
    cd docs && npm run docs:dev

# Full static build. Emits to `docs/.vitepress/dist/`.
#
# `docs-install` is a dependency because `docs/` has its own node_modules,
# and without it `prepare-specs.mjs` fails on
# `copyfile .../swagger-ui-dist/swagger-ui.css` — an ENOENT that names
# neither the cause nor the recipe that fixes it. A fresh clone, or anyone
# who cleans `docs/node_modules`, hits that instead of a build.
docs-build: gen-openapi gen-asyncapi docs-install
    cd docs && npm run docs:build

# Just regenerate the JSON specs and the derived `docs/public/api/`
# artifacts, without running VitePress. Handy when iterating on the
# `#[utoipa::path]` annotations and wanting to re-check the diff.
docs-specs: gen-openapi gen-asyncapi docs-install
    cd docs && npm run docs:specs

# Run backend (API) and the Vite dev server together; one Ctrl-C stops both.
dev:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo run --features dev &
    backend=$!
    trap 'kill $backend 2>/dev/null' EXIT INT TERM
    cd frontend && npm run dev

# k6 load suite — full scenarios + regression diff vs baseline/load.json.
# Used by the nightly workflow and on demand. Release build for fair timings.
load:
    bash tests/load/run.sh

# k6 smoke — single happy-path iteration. PR-tier liveness check, no gate.
load-smoke:
    bash tests/load/smoke.sh

# Re-run the full suite, then bake the latest summary into baseline/load.json.
# The leading `-` lets `run.sh`'s regression-exit not abort the bake step;
# review the diff and commit deliberately:
#   chore(load): accept new baseline for <reason>
load-baseline:
    -bash tests/load/run.sh
    node tests/load/bake-baseline.mjs

# Standalone seeder (poking around in psql). Needs the test DB up:
#   just db
load-seed:
    cargo run --bin load-seed -- --depth 5 --fanout 4 --files-per-leaf 3

# Unit-test the Docker publish tag-policy script (sub-second).
test-docker-tags:
    @bash scripts/test-docker-publish-tags.sh

# Check and test everything
# recommanded before pull request
pre-pull-request: test-docker-tags check fe-check audit check-migrations check-asyncapi-gen check-openapi-gen check-openapi-lint test test-integration fe-test build test-bundle test-api fe-build-e2e  front-test
