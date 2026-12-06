#!/bin/bash
set -euo pipefail

if [[ $# != 1 || ! -f "$1" ]]; then
    printf 'Usage: %s /absolute/path/to/libplugins_ffi.dylib\n' "$0" >&2
    exit 2
fi
test_dir="$(cd -- "$(dirname -- "$0")" && pwd)"
crate_dir="$(dirname -- "$test_dir")"
library="$(cd -- "$(dirname -- "$1")" && pwd)/$(basename -- "$1")"
build_dir="$(mktemp -d "${TMPDIR:-/tmp}/sotf-ffi-metadata.XXXXXXXX")"
trap 'rm -rf -- "$build_dir"' EXIT

clang -std=c11 -Wall -Wextra -Werror -I "$crate_dir" \
    "$test_dir/metadata_reuse.c" "$library" -o "$build_dir/metadata-reuse"
"$build_dir/metadata-reuse" --require-reuse
