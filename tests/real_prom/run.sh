#!/usr/bin/env bash
# Real-Prometheus test job.
#
# Downloads a pinned Prometheus release (cached under target/real-prom),
# seeds it by scraping two real exporters (tests/fixtures/real_prom/),
# then runs Curlew against it and asserts:
#   1. doctor: the freshness probe `time() - max(timestamp(up))` returns a
#      real sample age through real PromQL (a broken freshness probe fails here).
#   2. discovery finds host web1 (identity via node_uname_info) and service
#      scorer from the real label_values.
#   3. the entity page /entity/web1 renders its SVG chart.
#   4. kill the svc exporter: time-bounded discovery + stale_grace mark the
#      entity stale in /api/snapshot (a missed stale entity fails here).
#
# Exits non-zero on any failure. All state lives in a mktemp dir removed on
# exit; processes are killed by PID (never by pattern). ~3-4 min.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
FIX="$ROOT/tests/fixtures/real_prom"
BIN="$ROOT/target/debug/curlew"

# Pinned release. PROM_VER keeps the git tag (v3.14.0); the asset file
# names drop the leading v.
PROM_VER="${PROM_VER:-v3.14.0}"
PROM_TAG="${PROM_VER#v}"
PROM_PORT="${PROM_PORT:-19097}"
NODE_PORT="${NODE_PORT:-19098}"
SVC_PORT="${SVC_PORT:-19099}"
APP_PORT="${APP_PORT:-19081}"

PROM_HOME="$ROOT/target/real-prom"
DATA="$(mktemp -d /tmp/curlew-realprom-XXXXXX)"
PROM_PID="" NODE_PID="" SVC_PID="" CURLEW_PID=""

fail() { echo "FAIL: $*" >&2; exit 1; }

cleanup() {
  for p in "$CURLEW_PID" "$PROM_PID" "$SVC_PID" "$NODE_PID"; do
    [ -n "$p" ] && kill "$p" 2>/dev/null || true
  done
  sleep 0.2
  [ -n "${KEEP_DATA:-}" ] || rm -rf "$DATA"
}
trap cleanup EXIT

echo "== build"
(cd "$ROOT" && cargo build)

echo "== prometheus binary (${PROM_VER}, cached under target/real-prom)"
if [ ! -x "$PROM_HOME/prometheus-${PROM_VER}/prometheus" ]; then
  mkdir -p "$PROM_HOME"
  arch="$(uname -m)"; case "$arch" in x86_64) a=amd64 ;; aarch64) a=arm64 ;; *) fail "no prometheus asset for $arch" ;; esac
  url="https://github.com/prometheus/prometheus/releases/download/${PROM_VER}/prometheus-${PROM_TAG}.linux-${a}.tar.gz"
  curl -fSL --retry 3 -o "$DATA/prom.tgz" "$url"
  # The release tarball's top-level dir is prometheus-<tag>.linux-<arch>;
  # normalise to prometheus-<ver> so the cache is arch-independent.
  tar -xzf "$DATA/prom.tgz" -C "$DATA"
  mv "$DATA/prometheus-${PROM_TAG}.linux-${a}" "$PROM_HOME/prometheus-${PROM_VER}"
fi
PROM_BIN="$PROM_HOME/prometheus-${PROM_VER}/prometheus"
"$PROM_BIN" --version | head -1

echo "== config"
sed "s|@DATA_DIR@|$DATA|" "$FIX/curlew-real.toml" > "$DATA/curlew.toml"

echo "== ports"
command -v fuser >/dev/null 2>&1 && {
  fuser -k "${PROM_PORT}/tcp" "${NODE_PORT}/tcp" "${SVC_PORT}/tcp" "${APP_PORT}/tcp" 2>/dev/null || true
  sleep 0.3
}

echo "== seed exporters"
python3 "$FIX/exporter.py" node "$NODE_PORT" > "$DATA/node-exporter.log" 2>&1 & NODE_PID=$!
python3 "$FIX/exporter.py" svc  "$SVC_PORT"  > "$DATA/svc-exporter.log"  2>&1 & SVC_PID=$!
for _ in $(seq 1 50); do
  curl -fsS "http://127.0.0.1:${NODE_PORT}/healthz" >/dev/null 2>&1 \
    && curl -fsS "http://127.0.0.1:${SVC_PORT}/healthz" >/dev/null 2>&1 && break
  sleep 0.2
done
curl -fsS "http://127.0.0.1:${NODE_PORT}/healthz" >/dev/null || fail "node exporter not up (see $DATA/node-exporter.log)"
curl -fsS "http://127.0.0.1:${SVC_PORT}/healthz"  >/dev/null || fail "svc exporter not up (see $DATA/svc-exporter.log)"

echo "== prometheus"
"$PROM_BIN" \
  --config.file="$FIX/prometheus.yml" \
  --storage.tsdb.path="$DATA/prom-data" \
  --storage.tsdb.retention.time=2h \
  --web.listen-address="127.0.0.1:${PROM_PORT}" \
  > "$DATA/prometheus.log" 2>&1 & PROM_PID=$!
for _ in $(seq 1 50); do
  curl -fsS "http://127.0.0.1:${PROM_PORT}/-/ready" >/dev/null 2>&1 && break
  sleep 0.2
done
curl -fsS "http://127.0.0.1:${PROM_PORT}/-/ready" >/dev/null || fail "prometheus not ready (see $DATA/prometheus.log)"
# Both targets must actually scrape up before Curlew runs.
for _ in $(seq 1 60); do
  up_count="$(curl -fsS "http://127.0.0.1:${PROM_PORT}/api/v1/query?query=up" | python3 -c '
import json,sys
r = json.load(sys.stdin)["data"]["result"]
print(sum(1 for row in r if row["value"][1] == "1"))')"
  [ "$up_count" = "2" ] && break
  sleep 1
done
[ "$up_count" = "2" ] || fail "expected 2 up targets, got $up_count"
echo "   targets up: $up_count/2"

echo "== doctor (probe + discovery through real PromQL)"
DOCTOR_OUT="$("$BIN" --config "$DATA/curlew.toml" doctor)"
echo "$DOCTOR_OUT"
echo "$DOCTOR_OUT" | grep -q "sample age" || fail "doctor did not print a sample age"
echo "$DOCTOR_OUT" | grep -q "doctor: pass" || fail "doctor did not pass"

echo "== curlew"
RUST_LOG=info "$BIN" --config "$DATA/curlew.toml" run > "$DATA/curlew.log" 2>&1 & CURLEW_PID=$!
for _ in $(seq 1 60); do
  curl -fsS "http://127.0.0.1:${APP_PORT}/healthz" >/dev/null 2>&1 && break
  sleep 0.5
done
curl -fsS "http://127.0.0.1:${APP_PORT}/healthz" >/dev/null || fail "curlew not up (see $DATA/curlew.log)"

echo "== discovery: host web1 + service scorer"
snap() { curl -fsS "http://127.0.0.1:${APP_PORT}/api/snapshot"; }
for _ in $(seq 1 60); do
  out="$(snap || true)"
  echo "$out" | grep -q '"web1"' && echo "$out" | grep -q '"scorer"' && break
  sleep 1
done
echo "$out" | grep -q '"web1"'    || fail "host web1 never discovered: $out"
echo "$out" | grep -q '"scorer"' || fail "service scorer never discovered: $out"
# host identity resolved (kind host, not stale while the exporter is up)
echo "$out" | python3 -c '
import json, sys
ents = {e["entity"]["name"]: e for e in json.load(sys.stdin)["entities"]}
web1 = ents["web1"]
kind = web1["entity"]["kind"]
assert kind == "host", f"web1 kind={kind}"
assert not web1["stale"], "web1 stale while its exporter is up"
assert ents["scorer"]["entity"]["kind"] == "service", "scorer not a service"
' || fail "snapshot entity shape wrong"
echo "   discovered: web1 (host), scorer (service)"

echo "== entity page /entity/web1"
page="$(curl -fsS "http://127.0.0.1:${APP_PORT}/entity/web1")"
echo "$page" | grep -q "<svg" || fail "entity page has no <svg> chart"
echo "$page" | grep -qi "web1" || fail "entity page does not mention web1"

echo "== stale: kill svc exporter, wait for scorer to go stale"
kill "$SVC_PID" 2>/dev/null || true; SVC_PID=""
stale=""
for _ in $(seq 1 120); do
  out="$(snap || true)"
  stale="$(echo "$out" | python3 -c '
import json, sys
ents = {e["entity"]["name"]: e for e in json.load(sys.stdin)["entities"]}
scorer = ents.get("scorer")
if scorer is None:
    print("gone")
else:
    print("stale" if scorer["stale"] or scorer["entity"]["status"] == "stale" else "fresh")
' 2>/dev/null || true)"
  [ "$stale" = "stale" ] && break
  sleep 1
done
[ "$stale" = "stale" ] || fail "scorer never went stale after its exporter stopped (last=$stale; window = stale_grace)"
# and the host must stay fresh
echo "$out" | python3 -c '
import json, sys
ents = {e["entity"]["name"]: e for e in json.load(sys.stdin)["entities"]}
web1 = ents["web1"]
assert not web1["stale"], "web1 went stale but its exporter never stopped"
' || fail "web1 wrongly stale"
echo "   scorer -> stale, web1 still fresh"

echo "PASS: real-prometheus job (probe, discovery, entity page, stale)"
