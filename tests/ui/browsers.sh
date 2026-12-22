#!/usr/bin/env bash
# The UI suite in every engine, the release check:
# run.sh once per engine in $BROWSERS (default chromium firefox webkit).
# Firefox and WebKit install per user with `npx playwright-core install
# firefox webkit`; WebKit also needs the system libraries from the owner's
# wiki-webkit-deps. Exits non-zero if any run fails.
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
rc=0
for b in ${BROWSERS:-chromium firefox webkit}; do
  echo "== $b"
  BROWSER="$b" bash "$HERE/run.sh" || { echo "FAILED: $b"; rc=1; }
done
exit $rc
