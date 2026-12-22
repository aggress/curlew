#!/usr/bin/env bash
# Build curlew for x86_64 with glibc pinned to 2.36 (Debian 12), so the binary runs on Debian 12/13 and
# Ubuntu 26.04 alike, whatever glibc the build box has. zig is the linker and
# the C compiler for the bundled SQLite, as in build-arm64.sh.
#
#   one-off setup (user-level):
#     python3 -m venv ~/.local/share/curlew-zig && ~/.local/share/curlew-zig/bin/pip install ziglang
#     cargo install cargo-zigbuild
#
#   then:  scripts/build-x86_64.sh   ->  target/x86_64-unknown-linux-gnu/release/curlew
set -euo pipefail
cd "$(dirname "$0")/.."
ZIG="$( { find "$HOME/.local/share/curlew-zig/lib" -maxdepth 3 -type d -name ziglang 2>/dev/null || true; } | sort | tail -1)"
if [ -n "$ZIG" ]; then PATH="$ZIG:$PATH"; export PATH; fi
command -v zig >/dev/null || { echo "zig not found — see the setup lines at the top of $0" >&2; exit 1; }
cargo zigbuild --release --locked --target x86_64-unknown-linux-gnu.2.36
BIN=target/x86_64-unknown-linux-gnu/release/curlew
file "$BIN"
ls -l "$BIN"
