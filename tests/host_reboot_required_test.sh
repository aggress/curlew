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

# A fake host: booted at BOOT, kernel 6.8.0-50 installed and running, dpkg
# files dated an hour before boot.
BOOT=$(( $(date +%s) - 3600 ))
BEFORE="@$(( BOOT - 3600 ))"
mkdir -p "$WORK/dpkg" "$WORK/modules/6.8.0-50-generic"
touch "$WORK/modules/6.8.0-50-generic/modules.builtin"
for p in libc6:amd64 dbus linux-image-6.8.0-50-generic coreutils; do touch -d "$BEFORE" "$WORK/dpkg/$p.list"; done

run() { # $1 = output dir name
    DIR="$WORK/out_$1"
    mkdir -p "$DIR"
    REBOOT_REQUIRED_FILE="$WORK/reboot-required" \
    REBOOT_REQUIRED_PKGS="$WORK/reboot-required.pkgs" \
    DPKG_INFO="${DPKG:-$WORK/dpkg}" MODULES_DIR="$WORK/modules" \
    KERNEL_RELEASE=6.8.0-50-generic BOOT_TIME=$BOOT \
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

rm -f "$WORK/reboot-required" "$WORK/reboot-required.pkgs"

# --- case 5: no flag, libc6 upgraded since boot -> 1, 1 package -------------
touch "$WORK/dpkg/libc6:amd64.list"
run 5
[ "$(get "$WORK/out_5" node_reboot_required)" = "1" ] \
    || fail "node_reboot_required must be 1 when libc6 changed since boot, with no flag file"
[ "$(get "$WORK/out_5" node_reboot_required_packages)" = "1" ] \
    || fail "node_reboot_required_packages must be 1 (libc6), got $(get "$WORK/out_5" node_reboot_required_packages)"
echo "ok: 1 when libc6 changed since boot, without the flag file"

# --- case 6: only libc6-dev and coreutils changed since boot -> 0 ----------
touch -d "$BEFORE" "$WORK/dpkg/libc6:amd64.list"
touch "$WORK/dpkg/libc6-dev:amd64.list" "$WORK/dpkg/coreutils.list"
run 6
[ "$(get "$WORK/out_6" node_reboot_required)" = "0" ] \
    || fail "a libc6-dev or coreutils upgrade alone must not need a reboot"
echo "ok: 0 when only other packages changed since boot"

# --- case 7: a newer kernel installed than the running one -> 1 ------------
mkdir -p "$WORK/modules/6.8.0-51-generic" "$WORK/modules/6.8.0-52-lowlatency"
touch "$WORK/modules/6.8.0-51-generic/modules.dep" "$WORK/modules/6.8.0-52-lowlatency/modules.builtin"
run 7a
[ "$(get "$WORK/out_7a" node_reboot_required)" = "0" ] \
    || fail "a removed kernel's leftover folder (modules.dep, no modules.builtin) or another flavour must not count"
touch "$WORK/modules/6.8.0-51-generic/modules.builtin"
run 7
[ "$(get "$WORK/out_7" node_reboot_required)" = "1" ] \
    || fail "node_reboot_required must be 1 when the running kernel is older than the newest installed"
echo "ok: 1 when a newer kernel is installed; leftover folders and other flavours ignored"

# --- case 8: fresh boot into the newest kernel -> 0 -------------------------
rm -r "$WORK/modules/6.8.0-50-generic"
DIR="$WORK/out_8"; mkdir -p "$DIR"
REBOOT_REQUIRED_FILE="$WORK/reboot-required" REBOOT_REQUIRED_PKGS="$WORK/reboot-required.pkgs" \
DPKG_INFO="$WORK/dpkg" MODULES_DIR="$WORK/modules" KERNEL_RELEASE=6.8.0-51-generic BOOT_TIME=$(date +%s) \
    sh "$SCRIPT" "$DIR"
[ "$(get "$DIR" node_reboot_required)" = "0" ] \
    || fail "node_reboot_required must be 0 after a fresh boot into the newest kernel"
[ "$(get "$DIR" node_reboot_required_packages)" = "0" ] \
    || fail "node_reboot_required_packages must be 0 after a fresh boot"
echo "ok: 0 after a fresh boot"

# --- case 9: unreadable dpkg folder -> no .prom, non-zero exit -------------
unknown() { # $1 = case, $2 = what the error names, then VAR=value overrides
    c=$1 want=$2; shift 2
    DIR="$WORK/out_$c"; mkdir -p "$DIR"
    printf 'node_reboot_required 0\n' > "$DIR/$PROM"
    if env "$@" REBOOT_REQUIRED_FILE="$WORK/reboot-required" REBOOT_REQUIRED_PKGS="$WORK/reboot-required.pkgs" \
        sh "$SCRIPT" "$DIR" 2>"$WORK/err"; then fail "case $c: the script must fail when the answer is unknown"; fi
    [ ! -e "$DIR/$PROM" ] || fail "case $c: an unknown answer must remove $PROM, not leave $(cat "$DIR/$PROM")"
    grep -q "$want" "$WORK/err" || fail "case $c: the error must say '$want': $(cat "$WORK/err")"
}
ok_env="DPKG_INFO=$WORK/dpkg MODULES_DIR=$WORK/modules KERNEL_RELEASE=6.8.0-51-generic BOOT_TIME=$BOOT"
# shellcheck disable=SC2086
{
unknown 9a "can't read" $ok_env DPKG_INFO="$WORK/no-dpkg"
if [ "$(id -u)" != 0 ]; then
    mkdir "$WORK/locked"; chmod 000 "$WORK/locked"
    unknown 9b "can't read" $ok_env DPKG_INFO="$WORK/locked"
    chmod 700 "$WORK/locked"
fi
unknown 9d "no boot time" $ok_env BOOT_TIME=garbage
unknown 9e "no installed" $ok_env MODULES_DIR="$WORK/no-modules"
}
echo "ok: an unreadable dpkg folder, no boot time or no kernels removes the .prom file and fails"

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
