#!/usr/bin/env bash
# With a release rustc_codegen_kfrc .so, compare packed writes with an independent C oracle.
set -euo pipefail
: "${1:?usage: run.sh /absolute/path/to/librustc_codegen_kfrc.so}"
src=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
for arm in llvm kfrc; do
    flags=()
    if [[ $arm == kfrc ]]; then flags+=("-Zcodegen-backend=$1"); fi
    mkdir "$work/$arm"
    KFRC_BACKEND=cfg RUSTC_BOOTSTRAP=1 rustc +1.94.1 --edition=2021 -Cpanic=abort -Copt-level=3 \
        -Ccodegen-units=1 -Zmir-opt-level=0 --crate-name store_low --crate-type=rlib \
        "${flags[@]}" "$src/lib.rs" --out-dir "$work/$arm"
    cc -O2 "$src/oracle.c" "$work/$arm/libstore_low.rlib" -o "$work/$arm/check"
    "$work/$arm/check"
done
