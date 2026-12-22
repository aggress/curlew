#!/usr/bin/env bash
# Cross-build curlew for the Pi (aarch64 / arm64) on an x86_64 dev box,
# with no system packages and no sudo: the bundled SQLite needs a C compiler
# for the target, and zig (from a Python venv) is that compiler.
#
#   one-off setup (user-level):
#     rustup target add aarch64-unknown-linux-gnu
#     python3 -m venv ~/.local/share/curlew-zig && ~/.local/share/curlew-zig/bin/pip install ziglang
#     cargo install cargo-zigbuild
#
#   then:  scripts/build-arm64.sh   ->  target/aarch64-unknown-linux-gnu/release/curlew
set -euo pipefail
cd "$(dirname "$0")/.."
ZIG="$( { find "$HOME/.local/share/curlew-zig/lib" -maxdepth 3 -type d -name ziglang 2>/dev/null || true; } | sort | tail -1)"
if [ -n "$ZIG" ]; then PATH="$ZIG:$PATH"; export PATH; fi
command -v zig >/dev/null || { echo "zig not found — see the setup lines at the top of $0" >&2; exit 1; }
cargo zigbuild --release --locked --target aarch64-unknown-linux-gnu
BIN=target/aarch64-unknown-linux-gnu/release/curlew
file "$BIN"
ls -l "$BIN"
