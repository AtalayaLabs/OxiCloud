#!/usr/bin/env bash
# Full Hurl API test runner.
# Starts postgres + OxiCloud server, runs Hurl tests, tears everything down.
#
# Usage (from repo root):
#   bash tests/api/run.sh                      # everything
#   bash tests/api/run.sh --list               # show the selectable names
#   bash tests/api/run.sh rechunk_legacy       # only matching scenarios
#   bash tests/api/run.sh drive_polic refcount # several
#   SKIP_BUILD=1 bash tests/api/run.sh rechunk_legacy   # reuse the current binary
#
# The server is rebuilt on every LOCAL run so the suite always tests the working
# tree. In CI ($CI set) the pre-built artifact is used as-is — see the build
# block below. `SKIP_BUILD=1` forces that skip locally too.
#
# Selectors are plain substring matches against the scenario name (a .hurl
# basename or a *_check.sh basename), so `drive_polic` picks up drive_policies,
# drive_policy_defaults and drive_policy_repair — note `drive_policy` would
# match the last two but NOT drive_policies, which is "polic-ies" rather than
# "policy-s". Substring, not fuzzy. With no selector the whole
# suite runs, which is what CI does — selection exists for iterating on one
# scenario, where paying for the full suite on every change is the difference
# between a ten-second loop and a several-minute one.
#
# setup.hurl ALWAYS runs: it seeds the admin account every other scenario
# authenticates with, so a selective run without it would fail on login rather
# than on anything the selection was meant to exercise.
#
# ── What selection does and does not change ───────────────────────────────────
#
# It does NOT affect freshness. Every invocation recreates the environment
# regardless of selectors: `spawn-db.sh` runs `docker compose down -v` (volumes
# included) before starting postgres, and `wipe_storage` empties the storage
# directory. So scenarios that require an empty DB and empty storage — the
# migration checks in particular, which manufacture legacy state and would
# otherwise import somebody else's leftovers — are as safe selectively as they
# are in a full run.
#
# What it DOES change is ordering context. Scenarios share one database within a
# run and several depend on state an earlier one left behind, so selecting a
# scenario without its predecessors can fail for reasons that have nothing to do
# with the code under test. A selective run is therefore a development tool, not
# proof: green here does not imply green in a full run, and any surprising pass
# or failure deserves a full run before you believe it.
#
# Prerequisites: docker, cargo, hurl ≥ 4.0

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
COMMON="$REPO_ROOT/tests/common"
API_DIR="$REPO_ROOT/tests/api"

# Shared cargo-build wrapper (quiet on success, tailable while it runs).
# shellcheck source=../common/cargo_build.sh
source "$COMMON/cargo_build.sh"

# test.env is the single source of truth for connection details and credentials.
# shellcheck source=test.env
source "$API_DIR/test.env"

# Derive server port from base_url (e.g. http://localhost:8087 → 8087)
SERVER_PORT="${base_url##*:}"

# ── Helpers ───────────────────────────────────────────────────────────────────

log()  { echo "[api-test] $*"; }
die()  { echo "[api-test] ERROR: $*" >&2; exit 1; }

# ── Scenario selection ────────────────────────────────────────────────────────

SELECTORS=()
LIST_ONLY=0
for arg in "$@"; do
  case "$arg" in
    --list) LIST_ONLY=1 ;;
    -h|--help)
      sed -n '2,26p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    -*) die "unknown option '$arg' (try --help)" ;;
    *)  SELECTORS+=("$arg") ;;
  esac
done

# Phases invoked outside the hurl file list — the helper binaries and the
# shell-driven checks. Needed up here so `--list` and the selector validation
# below know about names that are not backed by a `$API_DIR/...` file: `dpop`
# builds `target/…/dpop-hurl-helper` and appears nowhere else in this script.
SELECTABLE_PHASES=(opaque dpop)

# The set of names a selector may match.
#
# Scraped from this script rather than from a hand-kept list, so it cannot drift
# from what actually runs, and from `$API_DIR/...` references rather than `ls`,
# so a scenario file that is present but not wired in is not advertised as
# runnable. `_diag` helpers are excluded: they are failure diagnostics invoked by
# another scenario, not scenarios themselves.
scenario_names() {
  {
    grep -oE '\$API_DIR/[a-z0-9_-]+\.(hurl|sh)' "$0" \
      | sed 's|.*/||; s|\.hurl$||; s|\.sh$||' \
      | grep -v '_diag$'
    printf '%s\n' "${SELECTABLE_PHASES[@]}"
  } | sort -u
}

# ── Drift guard: a .hurl on disk that nothing runs ────────────────────────────
#
# Writing the scenario and forgetting to wire it in costs nothing at the time
# and everything later: the file sits in the tree looking like coverage, passes
# review as coverage, and is never executed once. Eight files had accumulated
# that way before this check existed — including ones a plan document lists as
# shipped deliverables.
#
# This dies rather than warns, for the reason the rest of the codebase prefers
# a loud failure to a silent skip: a warning in a few hundred lines of suite
# output is a warning nobody reads.
#
# Entries below are the pre-existing backlog, grandfathered so the suite stays
# green while they are triaged one at a time. Each needs a decision — wire it
# in, or delete it — and the list should only ever shrink. Do NOT add to it to
# silence a new file; wire the file in instead.
#
# This whole mechanism is a backstop for a hand-kept registry. The fix is
# `docs/plan/api-test-phase-folders.md`: numbered phase folders the runner
# globs, so a file cannot be forgotten by construction rather than being
# caught afterwards. Triaging this list is the prerequisite for that move.
UNWIRED_KNOWN=(
  admin_advisories              # expects specific OXICLOUD_* vars in server.env
  backend_write_lock
  caldav_tzid
  caldav_vtodo
  lowercase_usernames           # docs/plan/username-lowercase.md lists it as shipped
  ops_banners
  webdav_carddav_param_encoding
  webdav_etag_cross_check       # cited as authoritative by docs/architecture/dates.md
)

check_no_unwired_scenarios() {
  local wired unwired=() base
  wired="$(grep -oE '\$API_DIR/[a-z0-9_-]+\.hurl' "$0" | sed 's|.*/||; s|\.hurl$||' | sort -u)"
  for f in "$API_DIR"/*.hurl; do
    base="$(basename "$f" .hurl)"
    [[ "$base" == *_diag ]] && continue
    # Here-string, not `printf | grep -q`: grep -q exits on the first match, and
    # under pipefail the resulting SIGPIPE in printf failed the pipeline, so a
    # wired file (seen with admin_jobs) was intermittently reported as unwired.
    grep -qx "$base" <<<"$wired" && continue
    # shellcheck disable=SC2076
    [[ " ${UNWIRED_KNOWN[*]} " == *" $base "* ]] && continue
    unwired+=("$base")
  done
  if (( ${#unwired[@]} > 0 )); then
    echo "[api-test] ERROR: scenario file(s) present but not wired into run.sh:" >&2
    printf '  %s\n' "${unwired[@]}" >&2
    echo "Add each to the scenario list so it actually runs." >&2
    exit 1
  fi
}

check_no_unwired_scenarios

# Answered before anything is started — a listing that needs docker, postgres
# and a server build is not a listing.
if (( LIST_ONLY )); then
  echo "Selectable scenarios (substring match):"
  scenario_names | sed 's/^/  /'
  if (( ${#UNWIRED_KNOWN[@]} > 0 )); then
    echo
    echo "Present but NOT run (backlog — see UNWIRED_KNOWN in run.sh):"
    printf '  %s\n' "${UNWIRED_KNOWN[@]}"
  fi
  exit 0
fi

# Validate selectors up front, for the same reason: a typo should cost a second,
# not a docker spin-up plus a cargo build. A mistyped name that produced a green
# run would be the worst outcome available here, so this dies rather than warns.
if (( ${#SELECTORS[@]} > 0 )); then
  AVAILABLE="$(scenario_names)"
  for sel in "${SELECTORS[@]}"; do
    # -F because `selected` does substring matching, not regex — validating with
    # regex semantics would accept selectors that then match nothing.
    printf '%s\n' "$AVAILABLE" | grep -qF -- "$sel" \
      || die "no scenario matches '$sel' — run with --list to see the names"
  done
fi

# True when a scenario should run: everything when no selector was given,
# otherwise a substring match on its name.
selected() {
  (( ${#SELECTORS[@]} == 0 )) && return 0
  local name="$1" sel
  for sel in "${SELECTORS[@]}"; do
    [[ "$name" == *"$sel"* ]] && return 0
  done
  return 1
}

# Filter a list of paths down to the selected ones. setup.hurl survives every
# filter — see the header.
filter_scenarios() {
  local f base
  for f in "$@"; do
    base="$(basename "$f")"
    base="${base%.hurl}"
    base="${base%.sh}"
    if [[ "$base" == "setup" ]] || selected "$base"; then
      printf '%s\n' "$f"
    fi
  done
}

wait_for_http() {
  local url="$1" timeout="${2:-60}"
  local deadline=$(( $(date +%s) + timeout ))
  until curl -sf "$url" >/dev/null 2>&1; do
    [[ $(date +%s) -ge $deadline ]] && die "Timeout waiting for $url"
    sleep 1
  done
}

# ── Teardown (always runs on exit) ────────────────────────────────────────────

SERVER_PID=""

WOPI_MOCK_PID=""

# Host directory the external-mount scenarios mount. Still under /tmp (a
# per-user tmpfs on current systems, so writing there is fine) but a
# DEDICATED tree, where `external_mounts_rest`/`_webdav` mounted `/tmp`
# itself until 2026-10-25. Two concrete problems with mounting it directly,
# neither about /tmp being shared:
#
#   1. Residue blocked reruns. A hurl file stops at its first failing
#      assertion — before its own teardown — so a mid-file failure stranded
#      `/tmp/hurl-rest-sub` on disk. The NEXT run then failed EARLIER, at the
#      `POST /api/folders` that recreates it (409), which reads like a product
#      bug rather than leftover state. That is exactly how this was found.
#   2. Mount-root listings were non-deterministic: a Depth:1 PROPFIND or a
#      `/resources` listing of the mount root enumerated whatever else
#      happened to be in /tmp, so any count or ordering assertion there was
#      luck. The seeded fixtures below depend on the root holding only what
#      this script put there.
#
# Owned entirely by this script: wiped and recreated on every start, wiped
# again on exit. That is what makes the mount scenarios idempotent — the
# residue lives on the filesystem, so the reset has to happen here and not in
# a hurl teardown that a fail-stop can skip.
MOUNT_FIXTURE_ROOT="${TMPDIR:-/tmp}/oxicloud-hurl-mounts"

# `hello-mtime.txt` carries a FIXED past mtime so the external-mount
# scenarios can assert `content_modified_at` end-to-end on both surfaces.
# It has to be stamped here rather than through the API: the local provider
# only READS `meta.modified()` (`local_fs_mount_provider.rs:163,258`) and has
# no `set_times`/`FileTimes` write path, so no upload — not even one carrying
# `X-OC-Mtime` — can set a mount file's mtime.
#
# `TZ=UTC` is load-bearing. `touch -t` interprets its stamp in LOCAL time on
# both GNU and BSD touch, so without it the asserted instant would shift with
# the developer's timezone and the test would pass only in UTC. Pinning TZ
# makes 202101011200.00 mean exactly 2021-01-01T12:00:00Z everywhere.
MOUNT_FIXTURE_MTIME_FILE="hello-mtime.txt"
MOUNT_FIXTURE_MTIME_TOUCH="202101011200.00"

seed_mount_fixtures() {
  rm -rf "$MOUNT_FIXTURE_ROOT"
  mkdir -p "$MOUNT_FIXTURE_ROOT/rest" "$MOUNT_FIXTURE_ROOT/webdav"
  for surface in rest webdav; do
    printf 'fixed-mtime fixture\n' \
      > "$MOUNT_FIXTURE_ROOT/$surface/$MOUNT_FIXTURE_MTIME_FILE"
    TZ=UTC touch -t "$MOUNT_FIXTURE_MTIME_TOUCH" \
      "$MOUNT_FIXTURE_ROOT/$surface/$MOUNT_FIXTURE_MTIME_FILE"
  done
}

cleanup() {
  if [[ -n "${THEME_FIXTURE_ROOT:-}" ]]; then rm -rf "$THEME_FIXTURE_ROOT"; fi
  # Before the server goes down, so a wedged provider handle can't keep the
  # tree alive on platforms that refuse to unlink open files.
  rm -rf "$MOUNT_FIXTURE_ROOT"
  if [[ -n "$SERVER_PID" ]]; then
    log "Stopping OxiCloud server (pid $SERVER_PID)..."
    kill "$SERVER_PID" 2>/dev/null || true
    wait "$SERVER_PID" 2>/dev/null || true
  fi
  if [[ -n "$WOPI_MOCK_PID" ]]; then
    log "Stopping WOPI mock discovery (pid $WOPI_MOCK_PID)..."
    kill "$WOPI_MOCK_PID" 2>/dev/null || true
    wait "$WOPI_MOCK_PID" 2>/dev/null || true
  fi
  bash "$COMMON/stop-db.sh"
}

trap cleanup EXIT

# ── 0. WOPI mock discovery ────────────────────────────────────────────────────
# Serves the static discovery.xml `OXICLOUD_WOPI_DISCOVERY_URL`
# points at (server.env pins port 9100). Started BEFORE OxiCloud so
# the server's cache-fill on first WOPI request finds it. The mock
# is stdlib-only Python (no deps) — see the file header for what it
# returns and why it's cheap.
log "Starting WOPI mock discovery on port 9100..."
node "$COMMON/wopi_mock_discovery.js" > /tmp/wopi-mock-discovery.log 2>&1 &
WOPI_MOCK_PID=$!

# ── 1. Start postgres ─────────────────────────────────────────────────────────

bash "$COMMON/spawn-db.sh"

# ── 2. Load shared server env + port from .env ───────────────────────────────

set -a
# shellcheck source=../common/server.env
source "$COMMON/server.env"
OXICLOUD_SERVER_PORT=$SERVER_PORT
OXICLOUD_STORAGE_PATH="$REPO_ROOT/tests/api/storage"
set +a

# ensure storage is empty before starting (regex-gated rm -rf)
# shellcheck source=../common/wipe-storage.sh
source "$COMMON/wipe-storage.sh"
wipe_storage "$OXICLOUD_STORAGE_PATH"

# ── 3. Start OxiCloud server ──────────────────────────────────────────────────

BUILD_TARGET="${BUILD_TARGET:-debug}"
OXICLOUD_BIN="$REPO_ROOT/target/$BUILD_TARGET/oxicloud"

# Build synchronously (no time cap — clean builds take minutes) BEFORE
# starting the server, so the `/ready` poll below only times what we
# actually want it to time: server startup, not compilation. Earlier
# this ran `cargo run &` directly, which conflated the two and tripped
# the 120 s readiness timeout on any `cargo clean` run.
#
# Build locally on every run, but NOT in CI.
#
# Locally the old `[[ ! -x $BIN ]]` guard reused an existing binary however
# stale, so editing server code and re-running the suite silently tested the
# OLD build — a green run that proves nothing. Cargo is the right thing to
# ask "is this current?"; file existence is not, and an unchanged tree costs
# a no-op build of a second or two.
#
# CI is the opposite case and must be left alone. The `api-test` workflow job
# declares `needs: build` and downloads the release binary as an ARTIFACT into
# `target/release/`, with no cargo cache and no `target/` tree — so a
# `cargo build --release` here would be a full COLD release build of several
# minutes, once per test job, defeating the shared build job entirely.
# `$CI` is set by GitHub Actions (and by every other CI worth naming).
#
# `SKIP_BUILD=1` forces the same skip locally, for iterating on the test
# scripts themselves where the server has not changed.
if [[ ! -x "$OXICLOUD_BIN" ]]; then
  NEED_BUILD=1   # nothing to run at all
elif [[ "${SKIP_BUILD:-0}" == "1" ]]; then
  NEED_BUILD=0
elif [[ -n "${CI:-}" ]]; then
  NEED_BUILD=0   # a pre-built artifact is the contract; see above
else
  NEED_BUILD=1
fi

if (( NEED_BUILD )); then
  # Wording matters now that this runs every time: nothing here cleans, and on
  # an unchanged tree it is a no-op of a second or two. Only a cold target/
  # takes minutes.
  log "Building OxiCloud server ($BUILD_TARGET) — incremental; minutes only on a cold target/..."
  # Cargo's debug profile is the implicit default (`cargo build` alone)
  # — there is NO `--profile debug` flag (it would error). Only the
  # release path needs an explicit flag.
  case "$BUILD_TARGET" in
    debug)   cargo_build_logged "OxiCloud server (debug)"             --bin oxicloud || die "cargo build failed" ;;
    release) cargo_build_logged "OxiCloud server (release)" --release --bin oxicloud || die "cargo build --release failed" ;;
    *)       die "Unsupported BUILD_TARGET='$BUILD_TARGET' (expected 'debug' or 'release')" ;;
  esac
fi

if [[ ! -x "$OXICLOUD_BIN" ]]; then
  die "Build completed but $OXICLOUD_BIN is missing — wrong BUILD_TARGET?"
fi

# Themes are discovered at boot; fixtures must exist before starting the server.
THEME_FIXTURE_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/oxicloud-themes.XXXXXX")
mkdir -p "$THEME_FIXTURE_ROOT/hurl-sober"
printf ':root { --color-accent: \043123456; }\n.theme-smoke { border-radius: 2rem !important; }\n' > "$THEME_FIXTURE_ROOT/hurl-sober/index.css"
export OXICLOUD_THEMES_PATH="$THEME_FIXTURE_ROOT"

# IP→country, against a 688-byte fixture of documentation ranges
# (8.8.8.0/24 US, 198.51.100.0/24 FR; 203.0.113.0/24 absent on purpose).
# With the spoofing that server.env enables, this is what makes resolution
# testable end to end — see auth_session_ip_columns.hurl.
#
# Exported here rather than written in server.env because the server is
# launched with no `cd`, so a relative path there would resolve against the
# CALLER's directory and only work when run.sh is invoked from the repo
# root. $REPO_ROOT does not care. Same reason the themes fixture above is
# exported and not written in the env file.
#
# NOTE: the service fail-fasts on a path it cannot use, so a missing or
# corrupt fixture stops the server booting and fails every scenario, not
# only the one asserting countries. Regenerate with
# scripts/helpers/make-geoip-fixture.py; its contents are pinned by the
# unit test `the_committed_fixture_holds_what_the_api_scenario_expects`.
export OXICLOUD_GEOIP_DATABASE_PATH="$REPO_ROOT/tests/fixtures/geoip-country-test.mmdb"
log "Starting OxiCloud server ($BUILD_TARGET) on port $SERVER_PORT..."
# `--config` pins the env file the binary reads AND suppresses the default
# `.env` probe in main.rs, so a developer's repo-root `.env` can never leak
# into a test run. Bash also sourced the same file above, so anything the
# test harness itself reads via $OXICLOUD_* stays available; dotenvy won't
# override those already-exported values.
"$OXICLOUD_BIN" --config "$COMMON/server.env" &
SERVER_PID=$!
log "Waiting for server at $base_url..."
wait_for_http "$base_url/ready" 120
log "Server is ready."

# ── 3.5. Generate ephemeral test fixtures ─────────────────────────────────────
# chunked_upload_cap.hurl needs a body > OXICLOUD_CHUNK_MAX_BYTES (4 MiB) to
# trigger the 413. Committing a 5 MiB binary to the repo would bloat git for
# every clone; generating it at run time is reproducible and the file is in
# `.gitignore`.

OVER_CAP_FIXTURE="$REPO_ROOT/tests/fixtures/chunk-over-cap-5mb.bin"
if [[ ! -s "$OVER_CAP_FIXTURE" ]]; then
  log "Generating 5 MiB fixture for chunk-cap test → $OVER_CAP_FIXTURE"
  dd if=/dev/zero of="$OVER_CAP_FIXTURE" bs=1024 count=5120 status=none
fi

# upload_mime_sniffing.hurl needs real ZIP-family archives. Generated
# rather than committed for the same reason as above, and because the
# interesting one has to be built to a precise shape (see below).
SNIFF_FIXTURE="$REPO_ROOT/tests/fixtures/sniff-padded.docx"
if [[ ! -s "$SNIFF_FIXTURE" ]]; then
  log "Generating MIME-sniffing archive fixtures → $REPO_ROOT/tests/fixtures/sniff-*"
  python3 - "$REPO_ROOT/tests/fixtures" <<'PYEOF'
import sys, zipfile
from pathlib import Path

out = Path(sys.argv[1])
out.mkdir(parents=True, exist_ok=True)

# ── sniff-padded.docx — the case the carve-out exists for ──────────────
#
# A .docx IS a zip. `infer` tries to look inside: check_msooml walks the
# local file headers looking for a `word/` entry. That works only while
# the entry falls inside the bytes we peeked (MAGIC_BYTES_LEN = 8 KiB).
#
# This archive is a VALID docx whose [Content_Types].xml is padded past
# that window with ZIP_STORED (deflate would squash the padding back to
# nothing and defeat the point), so `word/document.xml` lands beyond the
# peek and detection degrades to application/zip. Without the
# generic-envelope carve-out in common/mime_detect.rs the server stores
# it as a bare archive.
z = zipfile.ZipFile(out / "sniff-padded.docx", "w", zipfile.ZIP_DEFLATED)
z.writestr(
    zipfile.ZipInfo("[Content_Types].xml"),
    '<?xml version="1.0"?><Types xmlns="x">' + " " * 20000 + "</Types>",
    compress_type=zipfile.ZIP_STORED,
)
z.writestr("_rels/.rels", '<?xml version="1.0"?><Relationships/>')
z.writestr("word/document.xml", '<?xml version="1.0"?><document/>')
z.close()

# ── sniff-plain.zip — the inverse. Must STAY application/zip ──────────
z = zipfile.ZipFile(out / "sniff-plain.zip", "w", zipfile.ZIP_DEFLATED)
z.writestr("readme.txt", "just an archive\n")
z.close()

# ── sniff-book.epub — mimetype first and STORED, per the EPUB spec,
# which exists precisely so sniffers can read it. infer should get this
# one unaided; the assertion guards the day it cannot.
z = zipfile.ZipFile(out / "sniff-book.epub", "w", zipfile.ZIP_DEFLATED)
z.writestr(
    zipfile.ZipInfo("mimetype"), "application/epub+zip",
    compress_type=zipfile.ZIP_STORED,
)
z.writestr("META-INF/container.xml", '<?xml version="1.0"?><container/>')
z.close()

# ── sniff-logo.svg — starts with <?xml, so infer answers text/xml.
# There is no SVG matcher in infer at all.
(out / "sniff-logo.svg").write_text(
    '<?xml version="1.0" encoding="UTF-8"?>\n'
    '<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4">'
    '<rect width="4" height="4" fill="#0a0"/></svg>\n'
)
PYEOF
fi

# Zero-byte fixtures for upload_mime_sniffing.hurl step 9. Written every
# run rather than guarded: the guard above is `-s` (size > 0), which an
# empty file can never satisfy. `: >` is idempotent and costs nothing.
: > "$REPO_ROOT/tests/fixtures/sniff-empty.txt"
: > "$REPO_ROOT/tests/fixtures/sniff-empty-noext"

# ── 4. Run Hurl tests ─────────────────────────────────────────────────────────

log "Running Hurl tests..."
# NC baseline tests (groups A + B + C from BASELINE_TESTS_NC_WEBDAV.md)
# are interleaved early because they use a separate code surface and
# their failures should not be masked by later test regressions.
# The auth-failure / lockout file (group P) runs LAST — it locks out
# a throwaway username so admin Basic Auth stays usable for everything
# above it.
# An array rather than inline arguments so `--list` and the selectors can
# filter it. The backslash continuations and the `# comment` entries below are
# unchanged and still work: a backslash-newline is a line continuation inside
# `( )` too, and an unquoted empty command substitution contributes no word.
HURL_FILES=( \
  "$API_DIR/setup.hurl" \
  "$API_DIR/auth_login.hurl" \
  "$API_DIR/sso_preprovision.hurl" \
  "$API_DIR/opaque_substrate.hurl" \
  "$API_DIR/user_ui_preferences.hurl" \
  "$API_DIR/auth_session_lifecycle.hurl" \
  "$API_DIR/auth_refresh_grace.hurl" \
  "$API_DIR/auth_magic_link_login.hurl" \
  "$API_DIR/auth_upgrade_to_internal.hurl" \
  "$API_DIR/app_passwords.hurl" \
  # OWNERSHIP of the five mutating endpoints: the owner may enable,
  # disable, re-scope, re-date, rotate and delete; a stranger gets 404
  # on every one. Runs AFTER app_passwords.hurl so a shape failure
  # there is attributed to that file. Creates and removes its own two
  # fixture users, so it leaves no account a later scenario could log
  # in with.
  "$API_DIR/app_password_ownership.hurl" \
  # The SCOPE axis: a narrow credential refused on an area it lacks
  # and allowed on the one it holds. Runs AFTER app_passwords.hurl so
  # a shape failure there is attributed to that file; this one creates
  # and revokes its own credentials.
  "$API_DIR/credential_scopes.hurl" \
  # Cross-door gate pin: a deactivated account is refused by every
  # surface that can grant a credential. Runs AFTER app_passwords.hurl
  # so a failure there is attributed to that file rather than to this
  # one borrowing the same endpoint. Its fixture is its own user, so it
  # cannot deactivate an account a later scenario logs in with.
  "$API_DIR/auth_doors_deactivated_account.hurl" \
  # Revocation takes effect NOW, not at renewal: logout kills its own
  # access token, change-password kills the other devices but keeps the
  # caller, and an admin reset kills everything via the user-wide cutoff.
  "$API_DIR/auth_session_revocation.hurl" \
  "$API_DIR/auth_own_sessions.hurl" \
  # created_ip vs last_seen_ip. Spoofs addresses via X-Forwarded-For,
  # which only works because server.env sets TRUST_PROXY_CIDR=0.0.0.0/0.
  # Retries rather than sleeps: the last-seen write is batched on a 30 s
  # flush, so it polls until the flush lands.
  "$API_DIR/auth_session_ip_columns.hurl" \
  "$API_DIR/auth_profile_image.hurl" \
  "$API_DIR/registration.hurl" \
  # Registers mixed-case usernames and asserts they land lowercased, so it
  # sits with registration rather than with the admin user-ops block.
  "$API_DIR/lowercase_usernames.hurl" \
  # Error-response envelope — pins the uniform ApiErrorBody shape
  # emitted by every REST handler after chore/wire-apierrorbody-responses
  # + the OAuthErrorResponse body on the OIDC Back-Channel Logout
  # endpoint. Sits here (post-registration) so there's an admin + a
  # plain user already in the DB — the pin exercises both the RBAC
  # path (plain user hits admin surface → 403) and the admin BAD_REQUEST
  # / NOT_FOUND paths.
  "$API_DIR/error_shape_normalized.hurl" \
  "$API_DIR/nc_status_capabilities.hurl" \
  "$API_DIR/nc_login_flow_v2.hurl" \
  "$API_DIR/nc_login_flow_v2_drive_picker.hurl" \
  "$API_DIR/nc_ocs_user_info.hurl" \
  "$API_DIR/nc_avatar_preview.hurl" \
  "$API_DIR/files-folders.hurl" \
  "$API_DIR/folder_ancestors.hurl" \
  "$API_DIR/photos_resources.hurl" \
  # §2b — ETag + mutation-invalidation contract that the SPA cache
  # (frontend/src/lib/api/etagCache.ts) relies on across favorites,
  # recent, trash, and folder-contents listings. Runs BEFORE the
  # per-endpoint hurls because the trash-listing empty-at-start
  # preflight those files carry is only self-healing when there's no
  # concurrent residue — this test cleans up its own folder in trash
  # at the end, so order is independent, but putting it adjacent to
  # photos_resources.hurl keeps the ETag suite together.
  "$API_DIR/resources_etag_contract.hurl" \
  # Keyset-cursor stability: an upstream insert flips page 1's ETag but
  # MUST NOT flip the ETag of any page strictly after that boundary
  # cursor — otherwise cursor-based scrolling re-downloads every
  # subsequent page on every upload. See the file for the full scenario.
  "$API_DIR/resources_etag_pagination.hurl" \
  "$API_DIR/favorites.hurl" \
  "$API_DIR/trash.hurl" \
  "$API_DIR/trash_resources.hurl" \
  "$API_DIR/recent.hurl" \
  # Order-independent: creates its own fixture users and folder and
  # deletes both at the end, which it has to — the access pins need two
  # principals, and a leaked user would show up in another file's
  # people-grouped listing.
  "$API_DIR/recent_changes.hurl" \
  "$API_DIR/batch_folder_copy.hurl" \
  # derived_blob_copy and dedup_blob_cleanup share the dedup-test.jpg
  # fixture, whose hash governs their absolute `ref_count` assertions.
  # Running derived_blob_copy FIRST (then letting it tear down cleanly to
  # ref_count=0) keeps both tests reading a clean count — the pre-fix
  # order was the opposite and any fail-stop in dedup_blob_cleanup left
  # one stale reference that broke derived_blob_copy's `ref_count == 1`
  # assertion. `refcount_same_content_rewrite.hurl` uses a unique
  # fixture, so its position is independent.
  "$API_DIR/derived_blob_copy.hurl" \
  "$API_DIR/dedup_blob_cleanup.hurl" \
  "$API_DIR/refcount_same_content_rewrite.hurl" \
  "$API_DIR/thumbnail_etag_content_keyed.hurl" \
  "$API_DIR/attached_thumbnail_copy.hurl" \
  "$API_DIR/transcode_cache.hurl" \
  "$API_DIR/cache_header.hurl" \
  "$API_DIR/broken_pdf_resilience.hurl" \
  "$API_DIR/upload_mime_sniffing.hurl" \
  "$API_DIR/user_content_xss_headers.hurl" \
  # Static web layer rather than /api: pins that a 404 under
  # `/_app/immutable/` is NOT answered with the year-long immutable
  # cache. Anonymous and stateless, so its position is free.
  "$API_DIR/web_static_cache_headers.hurl" \
  # Canonical-URL redirects (`/mails` → `/mail`, `/calendar` →
  # `/calendars`, …). Anonymous, stateless, order-free like the
  # web-static pin above it.
  "$API_DIR/canonical_url_redirects.hurl" \
  "$API_DIR/transcode_import.hurl" \
  "$API_DIR/dedup_admin_gate.hurl" \
  "$API_DIR/admin_jobs.hurl" \
  "$API_DIR/admin_oidc_env_locked.hurl" \
  # Both read/write admin-scoped global state and clean up after themselves
  # (ops_banners asserts an empty list at the end). admin_advisories pins
  # dashboard flags derived from the ACTIVE BACKEND, so it must stay above the
  # backend_* group at the bottom of this array.
  "$API_DIR/admin_advisories.hurl" \
  "$API_DIR/themes.hurl" \
  "$API_DIR/ops_banners.hurl" \
  "$API_DIR/recoverable_jobs.hurl" \
  # Adjacent to recoverable_jobs.hurl, which pins the INLINE trigger
  # envelope. This one pins the DETACHED one (202 + dispatched) plus
  # parameter rejection — and every run it makes is dry_run or scoped
  # to a mime prefix nothing has, because content_rescan rewrites
  # mime_type corpus-wide and the suite shares one database.
  "$API_DIR/content_rescan_job.hurl" \
  "$API_DIR/jobs_notify.hurl" \
  "$API_DIR/storage_multi_entry.hurl" \
  "$API_DIR/default_caldav_carddav.hurl" \
  "$API_DIR/dav_error_mapping.hurl" \
  "$API_DIR/carddav_vcard_properties.hurl" \
  "$API_DIR/webdav_carddav_param_encoding.hurl" \
  "$API_DIR/contacts.hurl" \
  "$API_DIR/contact_sync_collection.hurl" \
  "$API_DIR/calendar.hurl" \
  "$API_DIR/calendar_rest.hurl" \
  "$API_DIR/caldav_shared_roles.hurl" \
  "$API_DIR/caldav_recurring.hurl" \
  "$API_DIR/caldav_tzid.hurl" \
  "$API_DIR/caldav_vtodo.hurl" \
  "$API_DIR/caldav_calendar_query.hurl" \
  "$API_DIR/calendar_sync_collection.hurl" \
  "$API_DIR/playlists.hurl" \
  # Adjacent to playlists.hurl because it drives the same
  # /api/playlists/audio-metadata endpoint — but it is about the
  # EXTRACTION behind it: that ID3 tags reach the wire at all, and that
  # one parse serves every copy of the content.
  "$API_DIR/audio_id3_extraction.hurl" \
  "$API_DIR/public_shares.hurl" \
  "$API_DIR/anonymous_share_session.hurl" \
  "$API_DIR/share_download_limits.hurl" \
  "$API_DIR/share_download_attribution.hurl" \
  "$API_DIR/permissions.hurl" \
  "$API_DIR/grants.hurl" \
  "$API_DIR/grant_cleanup.hurl" \
  "$API_DIR/role_grants.hurl" \
  "$API_DIR/subject_groups.hurl" \
  "$API_DIR/groups_effective_members.hurl" \
  "$API_DIR/grants_nested_groups.hurl" \
  "$API_DIR/drives_foundation.hurl" \
  "$API_DIR/drives_membership.hurl" \
  "$API_DIR/external_users.hurl" \
  "$API_DIR/search_basic.hurl" \
  "$API_DIR/nc_second_user_setup.hurl" \
  "$API_DIR/nc_admin_views_other_user.hurl" \
  "$API_DIR/admin_user_ops.hurl" \
  "$API_DIR/admin_role_hierarchy.hurl" \
  "$API_DIR/gate_matrix.hurl" \
  "$API_DIR/dto_shape_regression_guards.hurl" \
  "$API_DIR/shared_worker_bus_discovery.hurl" \
  "$API_DIR/auth_config_discovery.hurl" \
  "$API_DIR/device_auth_flow.hurl" \
  "$API_DIR/external_mounts.hurl" \
  # Same mount fixtures, one surface each: REST (#793) and both WebDAV
  # surfaces (#792, #794). Kept adjacent to `external_mounts.hurl` so the
  # three mount scenarios fail together when the provider config is wrong,
  # rather than looking like three unrelated breakages.
  "$API_DIR/external_mounts_rest.hurl" \
  "$API_DIR/external_mounts_webdav.hurl" \
  "$API_DIR/chunked_upload_cap.hurl" \
  "$API_DIR/nc_auth_failures.hurl" \
  "$API_DIR/dedup_create.hurl" \
  "$API_DIR/dedup_instant_upload_quota.hurl" \
  "$API_DIR/duplicate_name_conflict.hurl" \
  "$API_DIR/upload_conflict_resolution.hurl" \
  "$API_DIR/trash_restore_duplicate.hurl" \
  "$API_DIR/trash_restore_quota.hurl" \
  "$API_DIR/trash_per_drive.hurl" \
  "$API_DIR/drive_quota.hurl" \
  "$API_DIR/user_envelope_quota.hurl" \
  "$API_DIR/regression_595_unlimited_user_quota.hurl" \
  "$API_DIR/drive_policies.hurl" \
  "$API_DIR/drive_policy_defaults.hurl" \
  "$API_DIR/drive_policy_repair.hurl" \
  "$API_DIR/drive_read_only.hurl" \
  "$API_DIR/cross_drive_move.hurl" \
  "$API_DIR/cross_drive_copy.hurl" \
  "$API_DIR/nc_multidrive_move_regression.hurl" \
  "$API_DIR/nc_write_response_headers.hurl" \
  "$API_DIR/nc_assembly_failed_refcount.hurl" \
  "$API_DIR/webdav_dead_properties.hurl" \
  "$API_DIR/nc_webdav_dead_properties.hurl" \
  "$API_DIR/webdav_protected_properties.hurl" \
  "$API_DIR/webdav_quota_properties.hurl" \
  "$API_DIR/nc_webdav_quota_properties.hurl" \
  "$API_DIR/webdav_patch.hurl" \
  "$API_DIR/nc_webdav_patch.hurl" \
  "$API_DIR/webdav_encoded_slash.hurl" \
  "$API_DIR/webdav_patch_consistency.hurl" \
  "$API_DIR/nc_webdav_patch_consistency.hurl" \
  "$API_DIR/nc_webdav_put_gaps.hurl" \
  "$API_DIR/nc_webdav_client_mtime.hurl" \
  "$API_DIR/nc_report_folder_tree_clock.hurl" \
  "$API_DIR/folder_content_clock.hurl" \
  "$API_DIR/folder_listing_cursor_clocks.hurl" \
  "$API_DIR/webdav_etag_rename_stability.hurl" \
  "$API_DIR/webdav_etag_cross_check.hurl" \
  "$API_DIR/copy_preserves_category_order.hurl" \
  # Beside the copy pin because both guard `category_order`, the
  # denormalised rank the search type filter MATCHES on. Copy was
  # dropping it; rename was not refreshing it when the extension
  # changed the category while the MIME stayed put.
  "$API_DIR/rename_refreshes_category_order.hurl" \
  "$API_DIR/photos_sort_date_content_clock.hurl" \
  # Deliberately next to the file above, which asserts `captured_at`
  # is ABSENT to prove its content-clock fallback arm. This one is the
  # other half: a fixture that really does carry EXIF, so the date,
  # camera and GPS are asserted PRESENT. Read together they pin both
  # arms of the same COALESCE.
  "$API_DIR/photos_exif_extraction.hurl" \
  "$API_DIR/document_date_extraction.hurl" \
  "$API_DIR/search_sort_content_clock.hurl" \
  "$API_DIR/content_clock_metadata_mutations.hurl" \
  "$API_DIR/rest_upload_source_mtime.hurl" \
  "$API_DIR/chunked_upload_source_mtime.hurl" \
  "$API_DIR/webdav_drive_root.hurl" \
  "$API_DIR/webdav_permissions.hurl" \
  "$API_DIR/webdav_nested_move_cascade.hurl" \
  "$API_DIR/webdav_move_copy_overwrite_regression.hurl" \
  "$API_DIR/nfc_normalization.hurl" \
  "$API_DIR/webdav_sync_collection.hurl" \
  "$API_DIR/nc_webdav_sync_collection.hurl" \
  "$API_DIR/wopi_authz.hurl" \
  "$API_DIR/wopi_shared_drive.hurl" \
  `# Engages the operator write-lock, which refuses user writes and makes` \
  `# backend-writer jobs defer, so it runs near the end where the fewest` \
  `# scenarios sit behind it. It releases the gate twice (step 9 is an` \
  `# idempotent second DELETE), so a fail-stop mid-file still leaves the` \
  `# gate free for whatever follows.` \
  "$API_DIR/backend_write_lock.hurl" \
  `# Second-to-last. The slowest file in the suite BY DESIGN: it waits` \
  `# out an unreachable endpoint (~31s) to prove the wait is bounded, so` \
  `# that cost belongs at the end rather than in the middle. It leaves no` \
  `# read-only freeze behind — the migration fails at target init, before` \
  `# the gate is engaged — and cancels its own run, so the shared DB is` \
  `# clean for whatever follows.` \
  "$API_DIR/backend_migration_blackhole.hurl" \
  `# LAST, deliberately — and kept last even though it no longer cuts` \
  `# the storage pointer over. It is the only scenario that depends on a` \
  `# second service (Azurite on 10000), so if that container is missing` \
  `# or wedged the failure lands after everything else has reported,` \
  `# rather than in the middle of an otherwise-green run. It is also` \
  `# where a cutover comes back once the official Azure SDK lands (see` \
  `# the file header), and that WILL need to be last.` \
  "$API_DIR/backend_consistency_azure.hurl"
)

# The shell-driven scenarios, in the order they must run. Listed here purely so
# `--list` can show them and selectors can pick them; each is still invoked at
# its own point below, because several depend on where they sit relative to the
# cleanup sweep.
SHELL_CHECKS=(
  "$API_DIR/thumb_import_check.sh"
  "$API_DIR/rechunk_legacy_check.sh"
  "$API_DIR/storage_cleanup_check.sh"
  "$API_DIR/rt_bus_check.sh"
)

if (( LIST_ONLY )); then
  echo "Selectable scenarios (substring match):"
  for f in "${HURL_FILES[@]}" "${SHELL_CHECKS[@]}" "$API_DIR/refcount_cascade.hurl"; do
    b="$(basename "$f")"; b="${b%.hurl}"; b="${b%.sh}"
    echo "  $b"
  done | sort -u
  exit 0
fi

# A read loop rather than `mapfile`/`readarray`: those are bash 4+, and macOS
# still ships bash 3.2 as /bin/bash — which `#!/usr/bin/env bash` picks up for
# anyone who has not put a newer bash first on PATH. Process substitution is
# fine in 3.2; the array builtins are not.
SELECTED_HURL=()
while IFS= read -r scenario_path; do
  [[ -n "$scenario_path" ]] && SELECTED_HURL+=("$scenario_path")
done < <(filter_scenarios "${HURL_FILES[@]}")
if (( ${#SELECTORS[@]} > 0 )); then
  log "selective run: ${SELECTORS[*]} → $(( ${#SELECTED_HURL[@]} - 1 )) hurl scenario(s) of $(( ${#HURL_FILES[@]} - 1 )), plus any matching phase"
fi

# ALWAYS run the hurl phase, because SELECTED_HURL always contains setup.hurl
# and that seeds the admin account every later scenario — including the shell
# checks — logs in with. Skipping it when only a shell check was selected made
# `run.sh rechunk_legacy_check` fail with "no such user 'admin'" from the check's
# own login, which looks like a broken check rather than a missing precondition.
seed_mount_fixtures

# Public-link expiry, computed at RUN time rather than hardcoded in the .hurl.
#
# `drive_policy_defaults.hurl` asserts both directions of `max_public_link_days`
# with one timestamp: refused against a 7-day cap, allowed against a 3650-day
# one. It used the literal 1798761600 (2027-01-01), which was 8 days out when
# written — so on 2026-12-25 it became exactly 7 days out, `7 > 7` turned false,
# and the "refused" assertion got a 201. Worse, hurl stops a file at its first
# failed assertion, so the restore steps never ran and the next scenario
# (`drive_policy_repair.hurl`) was refused by the residue — a second failure
# with no apparent connection to the first.
#
# 60 days satisfies every site: outside the 1- and 7-day caps, inside the
# 3650-day one. Relative, so no date can make it straddle a boundary again.
LINK_EXPIRY_MID=$(( $(date -u +%s) + 60 * 86400 ))

hurl --variables-file "$API_DIR/test.env" --file-root "$REPO_ROOT/tests" --test --jobs 1 \
  --variable "mount_rest_root=$MOUNT_FIXTURE_ROOT/rest" \
  --variable "mount_webdav_root=$MOUNT_FIXTURE_ROOT/webdav" \
  --variable "mount_mtime_file=$MOUNT_FIXTURE_MTIME_FILE" \
  --variable "link_expiry_mid=$LINK_EXPIRY_MID" \
  "${SELECTED_HURL[@]}"

#bash "$API_DIR/dedup_bulk_upload.sh"

# ── 4b. copy-folder ref_count regression — dedicated block ──────────────
# Ref_count mismatches surface as "expected 1 got 2" at hurl-assert
# level, which doesn't tell you WHICH half of the invariant broke
# (cascade delete missed rows vs decrement hook didn't fire). The
# `_diag.sh` script inspects `storage.blobs.ref_count` and the
# auditor's `actual_ref_count` formula on the two fixture hashes to
# pin the mode. Extracted from the main hurl array so `set -e`
# doesn't skip the diagnostic on failure — the `if !` guard runs
# the diag first, THEN exits with hurl's failure code so CI still
# reports the regression.
if selected refcount_cascade; then
  if ! hurl --variables-file "$API_DIR/test.env" --file-root "$REPO_ROOT/tests" --test --jobs 1 \
       "$API_DIR/refcount_cascade.hurl"; then
    bash "$API_DIR/refcount_cascade_diag.sh" || true
    exit 1
  fi
fi

# Migration checks run BEFORE the cleanup sweep, which deletes everything
# they would otherwise need.
selected thumb_import_check && bash "$API_DIR/thumb_import_check.sh"

# `backend_rechunk`: manufactures a pre-CDC whole-file blob (which no API can
# create on a current build) and asserts the job converts it to real chunks
# with the content intact.
selected rechunk_legacy_check && bash "$API_DIR/rechunk_legacy_check.sh"

selected storage_cleanup_check && bash "$API_DIR/storage_cleanup_check.sh"

# ── 5. Message bus — WebSocket smoke test ───────────────────────────────
# Runs BEFORE the OPAQUE helper so its user registration + login uses
# the legacy password path — the helper performs a real handshake as the
# admin and MIGRATES that account, after which the legacy door refuses it
# (`reason="opaque_migrated_use_opaque"`). By running first this check is
# unaffected by whatever order later scenarios touch the auth substrate.
#
# (The migrator is the helper. `opaque_substrate.hurl` only pins error
# shapes — every `register/finish` in it asserts 4xx — so it completes no
# registration; an earlier version of this comment blamed it, and the
# verified-email phase in section 8 was debugged against that wrong
# attribution.) Four scenarios:
# positive delivery, topic isolation, AuthZ denial on subscribe,
# anti-enumeration parity. See `tests/api/rt_bus_check.sh` and
# `docs/plan/message-bus.md`.
if selected rt_bus_check; then
  log "Running message-bus smoke test..."
  BUILD_TARGET="$BUILD_TARGET" bash "$REPO_ROOT/tests/api/rt_bus_check.sh" \
    || die "message-bus smoke test failed"
fi

# ── 6. OPAQUE crypto handshake — the parts Hurl can't drive ─────────────
# Full OPAQUE register + login handshake against the running server,
# using the real ciphersuite client-side. Closes the gap left by
# `opaque_substrate.hurl` (which covers only wire shape, not OPRF-
# blinded happy path). See `src/bin/opaque-hurl-helper.rs` for what
# it exercises and why. Skips itself when the server reports OPAQUE
# disabled so an operator running the suite with mode=off doesn't
# get a spurious failure.
# Gated for the same reason as the DPoP phase below — it builds its own binary.
# Selector name: `opaque`.
if selected opaque; then
OPAQUE_HELPER_BIN="$REPO_ROOT/target/$BUILD_TARGET/opaque-hurl-helper"
if [[ ! -x "$OPAQUE_HELPER_BIN" ]]; then
  case "$BUILD_TARGET" in
    debug)   cargo_build_logged "opaque-hurl-helper (debug)"             --features test_utils --bin opaque-hurl-helper || die "opaque-hurl-helper build failed" ;;
    release) cargo_build_logged "opaque-hurl-helper (release)" --release --features test_utils --bin opaque-hurl-helper || die "opaque-hurl-helper build failed" ;;
  esac
fi
log "Running OPAQUE crypto handshake helper..."
OPAQUE_HELPER_BASE_URL="$base_url" \
OPAQUE_HELPER_USERNAME="$username" \
OPAQUE_HELPER_PASSWORD="$password" \
  "$OPAQUE_HELPER_BIN" || die "OPAQUE crypto handshake failed"
fi

# ── 7. DPoP wire protocol — the parts Hurl can't drive ──────────────────
# Each proof carries a fresh jti, current iat, htm/htu matching the
# exact request, an ES256 signature, and a threaded nonce — none of
# which a declarative .hurl template can compute. See
# `src/bin/dpop-hurl-helper.rs` for the scenario matrix (happy path,
# wrong htm/htu/alg/typ, stale nonce, replay, malformed, fail-open
# when the session is unbound). Runs against the SAME server target
# the OPAQUE helper used — but the server config must set
# `OXICLOUD_DPOP_MODE=opportunistic` (or `required`) or the middleware
# is a pass-through and every failure scenario silently 200s.
# Gated like the other phases, and worth gating specifically because it builds
# its own binary — on a selective run that cargo build dwarfs the scenario you
# are actually iterating on. Selector name: `dpop`.
if selected dpop; then
DPOP_HELPER_BIN="$REPO_ROOT/target/$BUILD_TARGET/dpop-hurl-helper"
if [[ ! -x "$DPOP_HELPER_BIN" ]]; then
  case "$BUILD_TARGET" in
    debug)   cargo_build_logged "dpop-hurl-helper (debug)"             --features test_utils --bin dpop-hurl-helper || die "dpop-hurl-helper build failed" ;;
    release) cargo_build_logged "dpop-hurl-helper (release)" --release --features test_utils --bin dpop-hurl-helper || die "dpop-hurl-helper build failed" ;;
  esac
fi
log "Running DPoP wire-protocol helper..."
DPOP_HELPER_BASE_URL="$base_url" \
DPOP_HELPER_USERNAME="$username" \
DPOP_HELPER_PASSWORD="$password" \
  "$DPOP_HELPER_BIN" || die "DPoP wire-protocol test failed"
fi

# ── 8. Second server pass — the verified-email policy ──────────────────
# The only phase that needs a DIFFERENT server config, so it is the only
# one that restarts the server.
#
# `OXICLOUD_REQUIRE_VERIFIED_EMAIL=true` cannot be on for the rest of the
# suite: 14 scenarios create users through `POST /api/auth/register`, which
# does NOT stamp `email_verified_at`, and those users then log in. With the
# flag on they would all be refused. So the policy gets its own pass
# instead of its own config file.
#
# The override is a per-command env prefix on the launch line below:
#   * nothing ambient is read, so a developer's exported OXICLOUD_* cannot
#     reach a test server — the failure mode would be a test run pointed at
#     a sandbox database or storage path;
#   * `--config` still does both of its jobs, including suppressing the
#     repo-root `.env` probe;
#   * it needs no new CLI flag, because the binary's precedence is already
#     defaults < file < environment (`load_config_file`).
#
# Postgres is NOT restarted, so the admin that `setup.hurl` seeded is still
# there — but its CREDENTIAL is not what it was. The OPAQUE helper in
# section 6 runs the real handshake as `$username`, which MIGRATES the admin
# account, and a migrated user is refused on the legacy password door
# (`auth.login_rejected`, reason `opaque_migrated_use_opaque`) — which is this
# scenario's Step 0 and the precondition for everything after it. Running the
# whole suite therefore failed where running this scenario alone passed.
#
# It is the HELPER, not `opaque_substrate.hurl`. That file only pins error
# shapes — every one of its `register/finish` calls asserts 4xx — so it
# completes no registration and migrates nobody. The ordering is what makes
# this phase the only casualty: the helper runs after the main Hurl batch
# (hence `auth_session_revocation.hurl`, which also logs the admin in with a
# password, is unaffected) and before this pass.
#
# Hence `OXICLOUD_AUTH_OPAQUE_MODE=off` for this pass. With OPAQUE off,
# `opaque_repo_for_auth` is not wired at all (`common/di.rs`: built only when
# `effective_mode(...) != OpaqueMode::Off`), so the `is_migrated` lookup never
# runs and the password door answers for the seeded admin again.
#
# That is isolation, not papering over: the scenario under test is the
# verified-email policy, and it should not depend on whether some earlier
# scenario happened to migrate the account it logs in with. The OPAQUE door's
# own account-state refusals are covered where they can actually be driven —
# `opaque-hurl-helper`, which speaks the real ciphersuite (Hurl cannot).
#
# The alternative was to run this pass BEFORE `opaque_substrate.hurl`, which
# is the convention section 5 follows for `rt_bus_check`. Rejected here: that
# file runs inside the main Hurl batch, so this phase would have to move ahead
# of the batch and then restart the server a second time to put the flag back,
# for no gain over turning off the one subsystem that interferes.
#
# Selector name: the scenario's own, `auth_email_verified_required`.
if selected auth_email_verified_required; then
  log "Restarting OxiCloud with OXICLOUD_REQUIRE_VERIFIED_EMAIL=true..."
  if [[ -n "$SERVER_PID" ]]; then
    kill "$SERVER_PID" 2>/dev/null || true
    wait "$SERVER_PID" 2>/dev/null || true
  fi
  OXICLOUD_REQUIRE_VERIFIED_EMAIL=true \
  OXICLOUD_AUTH_OPAQUE_MODE=off \
    "$OXICLOUD_BIN" --config "$COMMON/server.env" &
  # Reassign so the EXIT trap kills THIS server. Without it the trap would
  # kill a dead pid and leave the second server holding the port.
  SERVER_PID=$!
  wait_for_http "$base_url/ready" 120
  log "Server ready with the verified-email policy ON."

  hurl --variables-file "$API_DIR/test.env" --file-root "$REPO_ROOT/tests" --test --jobs 1 \
    "$API_DIR/auth_email_verified_required.hurl" \
    || die "verified-email policy pass failed"
fi

if (( ${#SELECTORS[@]} > 0 )); then
  log "Selected scenarios passed (${SELECTORS[*]}). This was a SELECTIVE run — \
run the full suite before treating it as green."
else
  log "All tests passed."
fi
