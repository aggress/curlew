#!/bin/sh
# export the "reboot required" state for node_exporter's textfile
# collector, so Curlew's host change check can watch
# node_reboot_required on every host.
#
# Usage: reboot-required.sh TEXTFILE_DIR
#
# node_reboot_required is 1 when any of these holds (the flag alone is blind
# on hosts without update-notifier-common, which writes it):
#   - /var/run/reboot-required exists;
#   - the running kernel isn't the newest installed one of its flavour in
#     /lib/modules (a folder counts while its linux-modules package ships
#     modules.builtin: apt remove deletes it, leaving modules.dep behind);
#   - libc6, dbus, dbus-daemon, a linux-image-*, linux-firmware or a
#     microcode package was installed or upgraded since boot (its dpkg
#     .list file is newer than the boot time).
# node_reboot_required_packages counts the packages named by
# /var/run/reboot-required.pkgs and by the last check, each once.
# If the boot time, the kernels or the dpkg folder can't be read the answer
# is unknown: the .prom file is removed (a data gap, which holds an alert)
# and the script fails.
#
# Test overrides: REBOOT_REQUIRED_FILE, REBOOT_REQUIRED_PKGS, DPKG_INFO,
# MODULES_DIR, KERNEL_RELEASE, BOOT_TIME (unix seconds).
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
DPKG_INFO=${DPKG_INFO:-/var/lib/dpkg/info}
MODULES_DIR=${MODULES_DIR:-/lib/modules}
KERNEL_RELEASE=${KERNEL_RELEASE:-$(uname -r)}
BOOT_TIME=${BOOT_TIME:-$(awk '$1 == "btime" { print $2 }' /proc/stat)}
OUT="$TEXTFILE_DIR/curlew_reboot_required.prom"

unknown() { rm -f "$OUT"; echo "reboot-required: $1; $OUT removed" >&2; exit 1; }

case $BOOT_TIME in ''|*[!0-9]*) unknown "no boot time" ;; esac
if ! { [ -r "$DPKG_INFO" ] && [ -x "$DPKG_INFO" ] && ls "$DPKG_INFO" >/dev/null 2>&1; }; then unknown "can't read $DPKG_INFO"; fi
lists=$(find "$DPKG_INFO" -maxdepth 1 -name '*.list' -newermt "@$BOOT_TIME" -printf '%f\n') || unknown "can't search $DPKG_INFO"
newest=$(for d in "$MODULES_DIR"/*-"${KERNEL_RELEASE##*-}"/modules.builtin; do [ -e "$d" ] && basename "$(dirname "$d")"; done | sort -V | tail -n 1)
[ -n "$newest" ] || unknown "no installed $KERNEL_RELEASE flavour kernel in $MODULES_DIR"

value=0
[ ! -e "$FLAG" ] || value=1
[ "$newest" = "$KERNEL_RELEASE" ] || value=1
changed=$(printf '%s\n' "$lists" | sed 's/\.list$//; s/:.*//' \
    | grep -Ex 'libc6|dbus|dbus-daemon|linux-image-.+|linux-firmware|intel-microcode|amd64-microcode' || true)
[ -z "$changed" ] || value=1

count=$({ [ ! -r "$PKGS" ] || cat "$PKGS"; printf '%s\n' "$changed"; } | sed '/^$/d' | sort -u | wc -l | tr -d '[:space:]')

TMP=$(mktemp "$OUT.XXXXXX")
trap 'rm -f "$TMP"' EXIT
chmod 0644 "$TMP"
{
    echo "# HELP node_reboot_required Whether the host needs a reboot after an installed update (1 = yes)."
    echo "# TYPE node_reboot_required gauge"
    echo "node_reboot_required $value"
    echo "# HELP node_reboot_required_packages Number of packages that need a reboot."
    echo "# TYPE node_reboot_required_packages gauge"
    echo "node_reboot_required_packages $count"
} > "$TMP"
mv "$TMP" "$OUT"
