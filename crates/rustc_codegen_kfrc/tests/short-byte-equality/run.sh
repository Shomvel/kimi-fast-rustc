#!/usr/bin/env bash
# Linux x86-64: stock C caller/oracle, Rust subject built by both backends.
set -euo pipefail
backend=$(realpath "${1:?candidate backend}")
work=${2:?fresh output directory}
here=$(cd "$(dirname "$0")" && pwd)
test ! -e "$work"
mkdir -p "$work"
for arm in llvm kfrc; do
    flags=()
    if [[ $arm == kfrc ]]; then flags=(-Zcodegen-backend="$backend"); fi
    mkdir "$work/$arm"
    env RUSTC_BOOTSTRAP=1 KFRC_BACKEND=cfg rustc +"${KFRC_TOOLCHAIN:-1.94.1}" \
        --edition=2024 "$here/library.rs" --crate-name short_byte_equality --crate-type=rlib \
        -Cpanic=abort -Copt-level=3 -Ccodegen-units=1 -Zmir-opt-level=0 \
        "${flags[@]}" --out-dir "$work/$arm"
    cc -O2 "$here/driver.c" "$work/$arm/libshort_byte_equality.rlib" -o "$work/$arm/check"
    "$work/$arm/check"
done
