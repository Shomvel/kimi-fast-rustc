#!/usr/bin/env bash
# Linux x86-64. Pass the rlibs built for the parity suite's humantime driver.
set -euo pipefail
src=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
for arm in llvm kfrc; do
    rustc +1.94.1 --edition=2021 -Cpanic=abort -Copt-level=3 --extern "humantime=${1:?expected LLVM and KFRC humantime rlibs}" \
        "$src/oracle.rs" -o "$work/$arm"
    "$work/$arm" > "$work/$arm.out"
    shift
done
cmp "$work/llvm.out" "$work/kfrc.out"
wc -l "$work/kfrc.out"
sha256sum "$work/kfrc.out"
