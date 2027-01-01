#!/usr/bin/env bash
# Static payload budget (D11): the bytes a browser downloads for static assets: every include_bytes! CSS/JS
# route in src/web.rs and the two fonts the default look uses. Other looks' fonts, the favicon and the app
# switcher's pictures are not counted: a font downloads only when in use. If a CSS/JS route is added there, add the
# file here too.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

# The built-in look, from assets/plain and assets/fonts, has 200 KB. A theme kit ([ui] theme_dir) replaces the
# plain files at run time; its size is the kit's own budget, not this one.
BUDGET=$((200 * 1024))
files="assets/plain/plain.css assets/plain/theme.js assets/plain/shell.js
  assets/fonts/instrument-sans-latin.woff2 assets/fonts/jetbrains-mono-latin.woff2"

total=0
for f in assets/app.css assets/app.js $files
do
  p="$ROOT/$f"
  [ -f "$p" ] || { echo "FAIL: missing asset: $f"; exit 1; }
  sz=$(wc -c < "$p")
  total=$((total + sz))
  printf "  %8d  %s\n" "$sz" "$f"
done

echo "  static payload: $total / $BUDGET bytes"
if [ "$total" -gt "$BUDGET" ]; then
  echo "FAIL: static payload $total exceeds budget $BUDGET"
  exit 1
fi
echo "PASS: static payload budget"
