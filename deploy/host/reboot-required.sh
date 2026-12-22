#!/bin/sh
# export the "reboot required" state for node_exporter's textfile
# collector, so Curlew's host change check can watch
# node_reboot_required on every host.
#
# Usage: reboot-required.sh TEXTFILE_DIR
#
# On Debian/Ubuntu, /var/run/reboot-required exists when an installed
# update needs a reboot, and /var/run/reboot-required.pkgs lists the
# packages that cause it. Both paths are overridable for tests via
# REBOOT_REQUIRED_FILE and REBOOT_REQUIRED_PKGS.
#
# The .prom file is written atomically — a temp file in the same
# directory, then mv — so node_exporter never reads a half file.
set -eu

if [ $# -ne 1 ] || [ -z "${1:-}" ]; then
    echo "usage: reboot-required.sh TEXTFILE_DIR" >&2
    exit 2
fi

TEXTFILE_DIR=$1
if [ ! -d "$TEXTFILE_DIR" ]; then
    echo "reboot-required: textfile directory $TEXTFILE_DIR does not exist" >&2
    exit 1
fi

FLAG=${REBOOT_REQUIRED_FILE:-/var/run/reboot-required}
PKGS=${REBOOT_REQUIRED_PKGS:-/var/run/reboot-required.pkgs}

value=0
if [ -e "$FLAG" ]; then
    value=1
fi

count=0
if [ -r "$PKGS" ]; then
    count=$(wc -l < "$PKGS")
    count=$(printf '%s' "$count" | tr -d '[:space:]')
    [ -n "$count" ] || count=0
fi

OUT="$TEXTFILE_DIR/curlew_reboot_required.prom"
TMP="$OUT.$$"
trap 'rm -f "$TMP"' EXIT
{
    echo "# HELP node_reboot_required Whether the host needs a reboot after an installed update (1 = yes)."
    echo "# TYPE node_reboot_required gauge"
    echo "node_reboot_required $value"
    echo "# HELP node_reboot_required_packages Number of packages that need a reboot."
    echo "# TYPE node_reboot_required_packages gauge"
    echo "node_reboot_required_packages $count"
} > "$TMP"
mv "$TMP" "$OUT"
