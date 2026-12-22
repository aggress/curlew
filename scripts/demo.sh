#!/usr/bin/env bash
# Try Curlew without a Prometheus: starts the fake in tests/fake_backend.py (a host, web1, and a service,
# scorer) and Curlew against it, with a throwaway data folder. Needs python3 and curl. Ctrl-C stops both.
#   scripts/demo.sh [curlew binary]    default target/release/curlew, built first if missing
# The data folder is made under $TMPDIR (else /tmp) and removed on exit.
set -euo pipefail
cd "$(dirname "$0")/.."
bin=${1:-target/release/curlew}
[ -x "$bin" ] || cargo build --release --locked
data=$(mktemp -d)
trap 'set +e; kill $(jobs -p) 2>/dev/null; wait; rm -rf "$data"' EXIT
sed "s|@DATA_DIR@|$data|" examples/demo.toml > "$data/curlew.toml"
python3 tests/fake_backend.py 2> "$data/fake.log" &
for _ in $(seq 50); do curl -fsS http://127.0.0.1:19095/ready > /dev/null 2>&1 && break; sleep 0.2; done
curl -fsS http://127.0.0.1:19095/ready > /dev/null || { cat "$data/fake.log" >&2; exit 1; }
cat <<MSG
Curlew: http://127.0.0.1:8080/
  web1 too hot (an alert fires in about a minute): curl 'http://127.0.0.1:19095/fake/temp?high=1'
  and back (it resolves):                          curl 'http://127.0.0.1:19095/fake/temp?high=0'
MSG
"$bin" -c "$data/curlew.toml" run
