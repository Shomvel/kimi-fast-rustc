#!/usr/bin/env bash
# Exercise the complete Rust frontend, legalization and x86 lowering against stock rustc.
set -euo pipefail
backend=$(realpath "${1:?backend library}")
work=${2:?fresh output directory}
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$work"
flags=(--edition=2024 -Copt-level=3 -Cpanic=abort -Zmir-opt-level=0)
export RUSTC_BOOTSTRAP=1
for arm in llvm kfrc; do
    extra=()
    if [[ $arm == kfrc ]]; then
        extra+=("-Zcodegen-backend=$backend")
    fi
    KFRC_BACKEND=cfg rustc "${flags[@]}" "${extra[@]}" "$here/oracle.rs" -o "$work/$arm"
    "$work/$arm" >"$work/$arm.out"
done
cmp "$work/llvm.out" "$work/kfrc.out"
test "$(wc -l <"$work/kfrc.out")" -eq 217
test "$(tail -n 1 "$work/kfrc.out")" = 52f9392111bb70bb
