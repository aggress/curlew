#!/usr/bin/env bash
# End-to-end UI test runner:
#   build curlew -> start fake Prometheus -> seed a deploy event via the
#   real CLI -> start curlew (temp data dir) -> wait until the UI has
#   data -> run the Playwright suite (mobile 390x844, desktop 1440x900)
#   in $BROWSER (chromium, the default, firefox or webkit; browsers.sh runs
#   all three).
#
# Exits non-zero on any failure. All state lives in a mktemp dir that is
# removed on exit; processes are killed by PID (never by pattern).
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
BIN="${CARGO_TARGET_DIR:-$ROOT/target}/debug/curlew"  # honour CARGO_TARGET_DIR, or a stale binary is tested
FAKE_PORT="${FAKE_PORT:-19095}"
APP_PORT="${APP_PORT:-19080}"
PUSH_PORT="${PUSH_PORT:-19096}"

DATA="$(mktemp -d "${TMPDIR:-/tmp}/curlew-uitest-XXXXXX")"
FAKE_PID=""
CURLEW_PID=""
PUSH_PID=""

# Invoked only through the `trap cleanup EXIT` below, which shellcheck does
# not trace (SC2329 false positive for trap-called functions).
# shellcheck disable=SC2329
cleanup() {
  [ -n "$CURLEW_PID" ] && kill "$CURLEW_PID" 2>/dev/null || true
  [ -n "$FAKE_PID" ] && kill "$FAKE_PID" 2>/dev/null || true
  [ -n "$PUSH_PID" ] && kill "$PUSH_PID" 2>/dev/null || true
  sleep 0.2
  [ -n "${KEEP_DATA:-}" ] || rm -rf "$DATA"
}
trap cleanup EXIT

echo "== build"
(cd "$ROOT" && cargo build)

echo "== config"
sed -e "s|@DATA_DIR@|$DATA|" -e "s|@ROOT@|$ROOT|" "$ROOT/tests/curlew-test.toml" > "$DATA/curlew.toml"

echo "== ports"
# Defensive port cleanup by port, not by process pattern.
command -v fuser >/dev/null 2>&1 && {
  fuser -k "${FAKE_PORT}/tcp" 2>/dev/null || true
  fuser -k "${APP_PORT}/tcp" 2>/dev/null || true
  fuser -k "${PUSH_PORT}/tcp" 2>/dev/null || true
  sleep 0.3
}

echo "== pushover recorder"
PUSH_PORT="$PUSH_PORT" node "$HERE/push_catcher.js" > "$DATA/push.log" 2>&1 &
PUSH_PID=$!
sleep 0.5


echo "== fake prometheus"
FAKE_PORT="$FAKE_PORT" python3 "$ROOT/tests/fake_backend.py" 2> "$DATA/fake.log" &
FAKE_PID=$!
for _ in $(seq 1 50); do
  curl -fsS "http://127.0.0.1:${FAKE_PORT}/ready" >/dev/null 2>&1 && break
  sleep 0.2
done
curl -fsS "http://127.0.0.1:${FAKE_PORT}/ready" >/dev/null

echo "== seed deploy (real CLI, backdated 1h)"
"$BIN" --config "$DATA/curlew.toml" event deploy web1 "v1.2.3"
# The CLI stamps the event at now, but the 24h series ends at the last
# 300s grid point (<= now), so a now-stamped tick lands just outside the
# track's range. Backdate the fixture tick into the window.
python3 - "$DATA/events.jsonl" <<'EOF'
import json, sys, time
p = sys.argv[1]
lines = open(p).read().strip().splitlines()
out = []
for ln in lines:
    v = json.loads(ln)
    v["at"] = int(time.time()) - 3600
    out.append(json.dumps(v))
open(p, "w").write("\n".join(out) + "\n")
EOF

echo "== curlew"
RUST_LOG=info "$BIN" --config "$DATA/curlew.toml" run > "$DATA/curlew.log" 2>&1 &
CURLEW_PID=$!

for _ in $(seq 1 100); do
  curl -fsS "http://127.0.0.1:${APP_PORT}/healthz" >/dev/null 2>&1 && break
  sleep 0.3
done
curl -fsS "http://127.0.0.1:${APP_PORT}/healthz" >/dev/null

# First pass is immediate, but give discovery + panels one extra beat.
sleep 2
SNAP="$(curl -fsS "http://127.0.0.1:${APP_PORT}/api/snapshot")"
echo "$SNAP" | grep -q '"web1"' || { echo "snapshot missing entity web1"; tail -50 "$DATA/curlew.log"; exit 1; }
echo "$SNAP" | grep -q '"scorer"' || { echo "snapshot missing entity scorer"; tail -50 "$DATA/curlew.log"; exit 1; }
echo "curlew up with entities"

echo "== playwright"
cd "$HERE"
if [ ! -d node_modules ]; then
  if ! npm install --no-audit --no-fund >/dev/null 2>&1; then
    echo "npm install failed; falling back to NODE_PATH=/tmp/uitest/node_modules"
    export NODE_PATH=/tmp/uitest/node_modules
  fi
fi

set +e
# Browser: Playwright's bundled headless shell needs system libs
# (libatk etc.) that a desktop box may lack. If it cannot start, fall back to
# a system Chromium; CHROMIUM_PATH set by the caller always wins.
if [ "${BROWSER:-chromium}" = chromium ] && [ -z "${CHROMIUM_PATH:-}" ]; then
  PW_SHELL="$(find "$HOME/.cache/ms-playwright" -maxdepth 3 -path '*/chromium_headless_shell-*/chrome-headless-shell-linux64/chrome-headless-shell' 2>/dev/null | sort | tail -1)"
  if [ -z "$PW_SHELL" ] || ! "$PW_SHELL" --version >/dev/null 2>&1; then
    for c in chromium chromium-browser google-chrome; do
      if command -v "$c" >/dev/null 2>&1; then CHROMIUM_PATH="$(command -v "$c")"; break; fi
    done
  fi
fi
# a snap Chromium can't remove a profile Playwright puts under /tmp (the snap's private /tmp is root-only on the
# host, so each run leaks its files there): give it a TMPDIR inside the snap's own folder.
case "${CHROMIUM_PATH:-}" in /snap/*) export TMPDIR="$HOME/snap/chromium/common/tmp"; mkdir -p "$TMPDIR" ;; esac
APP_PORT="$APP_PORT" FAKE_PORT="$FAKE_PORT" PUSH_PORT="$PUSH_PORT" CHROMIUM_PATH="${CHROMIUM_PATH:-}" node ui.test.js
rc=$?
set -e
if [ "$rc" -ne 0 ]; then
  echo "=== last snapshot ==="
  curl -fsS "http://127.0.0.1:${APP_PORT}/api/snapshot" 2>/dev/null | python3 -m json.tool 2>/dev/null | grep -A8 'alert_states' || echo '(no snapshot)'
  echo "=== curlew.log tail ==="
  tail -40 "$DATA/curlew.log"
  if [ -n "${KEEP_DATA:-}" ]; then
    echo "KEEP_DATA set; data dir kept at $DATA"
  fi
fi
echo "ui suite exit: $rc"
exit $rc
