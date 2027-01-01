#!/usr/bin/env bash
# Run from a clean checkout. A source export needs the original commit and timestamp.
set -euo pipefail
case ${1:-} in
    x86_64-unknown-linux-gnu|aarch64-unknown-linux-gnu) target=$1 ;;
    *) echo "Expected a Linux release target" >&2; exit 1 ;;
esac
if [[ -e .git ]]; then
    CURLEW_BUILD_COMMIT=$(git rev-parse HEAD)
    SOURCE_DATE_EPOCH=$(git log -1 --format=%ct)
fi
[[ ${CURLEW_BUILD_COMMIT:-} =~ ^[0-9a-f]{40}$ && ${SOURCE_DATE_EPOCH:-} =~ ^[0-9]+$ ]]
CURLEW_BUILD_RELEASE=$(python3 -I -c 'import tomllib; print("v" + tomllib.load(open("Cargo.toml", "rb"))["package"]["version"])')
if [[ ${GITHUB_REF_TYPE:-} == tag && ${GITHUB_REF_NAME:-} != "$CURLEW_BUILD_RELEASE" ]]; then
    echo "Release tag must match $CURLEW_BUILD_RELEASE" >&2
    exit 1
fi
export CURLEW_BUILD_RELEASE CURLEW_BUILD_COMMIT SOURCE_DATE_EPOCH
export RELEASE_ROOT="$PWD" RUSTC_WRAPPER="$PWD/scripts/release-rustc.sh"
export RUSTFLAGS="--remap-path-prefix=$PWD=/build --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo"
zig_pkg=$(python3 -I -c 'import pathlib, ziglang; print(pathlib.Path(ziglang.__file__).resolve().parent)')
export CFLAGS="-ffile-prefix-map=$PWD=/build -ffile-prefix-map=${CARGO_HOME:-$HOME/.cargo}=/cargo -ffile-prefix-map=$zig_pkg=/zig"
# Nested Cargo probes inherit the binary name from cargo-auditable.
CARGO_BIN_NAME=curlew "$RUSTC_WRAPPER" rustc -vV
cargo auditable zigbuild --release --locked --target "$target.2.36"
