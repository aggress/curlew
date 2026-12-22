#!/usr/bin/env bash
# the reboot-required textfile script (deploy/host/reboot-required.sh).
# Runs it against a mktemp -d that a trap cleans up, with the
# /var/run/reboot-required paths overridden by REBOOT_REQUIRED_FILE /
# REBOOT_REQUIRED_PKGS. Checks: 0 without the flag file, 1 plus the package
# count with it, HELP/TYPE lines, atomic write (no temp file left behind),
# non-zero exit + clear message for a missing directory, `sh -n` syntax, and
# `systemd-analyze verify` on the units when available.
set -euo pipefail

cd "$(dirname "$0")/.."
SCRIPT=deploy/host/reboot-required.sh
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }

run() { # $1 = output dir name
    DIR="$WORK/out_$1"
    mkdir -p "$DIR"
    REBOOT_REQUIRED_FILE="$WORK/reboot-required" \
    REBOOT_REQUIRED_PKGS="$WORK/reboot-required.pkgs" \
        sh "$SCRIPT" "$DIR"
}

get() { # $1 = dir, $2 = metric name
    awk -v m="$2" '$1 == m { print $2 }' "$1/curlew_reboot_required.prom"
}

PROM=curlew_reboot_required.prom

# --- syntax ---------------------------------------------------------------
sh -n "$SCRIPT"
echo "ok: sh -n $SCRIPT"

# --- case 1: no flag file -> 0, no pkgs -> 0 ------------------------------
run 1
[ "$(get "$WORK/out_1" node_reboot_required)" = "0" ] \
    || fail "node_reboot_required must be 0 without the flag file"
[ "$(get "$WORK/out_1" node_reboot_required_packages)" = "0" ] \
    || fail "node_reboot_required_packages must be 0 without the .pkgs file"
grep -q "^# HELP node_reboot_required " "$WORK/out_1/$PROM" \
    || fail "missing # HELP node_reboot_required"
grep -q "^# TYPE node_reboot_required gauge" "$WORK/out_1/$PROM" \
    || fail "missing # TYPE node_reboot_required gauge"
grep -q "^# HELP node_reboot_required_packages " "$WORK/out_1/$PROM" \
    || fail "missing # HELP node_reboot_required_packages"
grep -q "^# TYPE node_reboot_required_packages gauge" "$WORK/out_1/$PROM" \
    || fail "missing # TYPE node_reboot_required_packages gauge"
echo "ok: 0 without the flag file, 0 packages, HELP/TYPE present"

# --- case 2: flag + 3 pkgs -> 1 and 3 --------------------------------------
touch "$WORK/reboot-required"
printf 'linux-image-amd64\nlibc6\ntpm2-tools\n' > "$WORK/reboot-required.pkgs"
run 2
[ "$(get "$WORK/out_2" node_reboot_required)" = "1" ] \
    || fail "node_reboot_required must be 1 with the flag file"
[ "$(get "$WORK/out_2" node_reboot_required_packages)" = "3" ] \
    || fail "node_reboot_required_packages must be 3, got $(get "$WORK/out_2" node_reboot_required_packages)"
echo "ok: 1 with the flag file, 3 packages"

# --- case 3: atomic write — no temp file left behind ------------------------
left=$(ls -A "$WORK/out_2")
[ "$left" = "$PROM" ] \
    || fail "directory holds more than $PROM after the run: $left"
echo "ok: no temp file left in the textfile directory"

# --- case 4: missing directory -> non-zero exit, clear message -------------
if REBOOT_REQUIRED_FILE="$WORK/reboot-required" \
    sh "$SCRIPT" "$WORK/does-not-exist" 2>"$WORK/err"; then
    fail "the script must exit non-zero for a missing directory"
fi
grep -q "does not exist" "$WORK/err" \
    || fail "the error message must name the problem: $(cat "$WORK/err")"
echo "ok: non-zero exit and a clear message for a missing directory"

# --- systemd unit verification (best effort) --------------------------------
if command -v systemd-analyze >/dev/null 2>&1; then
    out=$(systemd-analyze verify \
        deploy/host/curlew-reboot-required.service \
        deploy/host/curlew-reboot-required.timer 2>&1 || true)
    # The script is not installed on this machine, so its "not found"
    # complaint is expected; complaints about other system units are noise.
    # Anything else naming our files is a real problem.
    bad=$(printf '%s\n' "$out" | grep "deploy/host/" | grep -vi "not found\|is not executable" || true)
    [ -z "$bad" ] || fail "systemd-analyze verify found problems: $bad"
    echo "ok: systemd-analyze verify (missing-executable lines ignored)"
else
    echo "skip: systemd-analyze not available"
fi

echo "PASS: host reboot-required tests"
