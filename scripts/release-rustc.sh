#!/usr/bin/env bash
# Cargo runs host dependencies from their own directories. Use the original checkout root.
set -euo pipefail
set -- "$@" "--remap-path-prefix=${RELEASE_ROOT:?}=/build" "--remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo"
if [[ ${CARGO_BIN_NAME:-} == curlew &&
      " $* " == *" --crate-name curlew "* ]]; then
    # Cargo includes the absolute cargo-auditable path in workspace metadata.
    # Only normalize the final executable. Cargo still owns all output names.
    args=("$@")
    crate=
    count=0
    for ((i=1; i<${#args[@]}; i++)); do
        case ${args[i-1]} in
            --crate-name) crate=${args[i]} ;;
            -C)
                if [[ ${args[i]} =~ ^metadata=[0-9a-f]+$ ]]; then
                    args[i]="metadata=curlew-${CARGO_PKG_VERSION:?}-${CURLEW_BUILD_COMMIT:?}"
                    ((count+=1))
                fi ;;
        esac
    done
    if [[ $crate != curlew || $count != 1 ]]; then
        echo "Unexpected Curlew compiler arguments" >&2
        exit 1
    fi
    set -- "${args[@]}"
fi
exec "$@"
