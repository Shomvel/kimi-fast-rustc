#!/usr/bin/env bash
# Use the same stock caller for both pairs of compiled libraries.
set -euo pipefail
if [[ $# != 4 ]]; then
    echo "usage: $0 LLVM_ITOA LLVM_HTTPARSE KFRC_ITOA KFRC_HTTPARSE" >&2
    exit 2
fi
src=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
for arm in llvm kfrc; do
    RUSTC_BOOTSTRAP=1 rustc +1.94.1 --edition=2021 -Cpanic=abort -Copt-level=3 \
        -Ccodegen-units=16 -Zmir-opt-level=0 --extern "itoa=$1" --extern "httparse=$2" \
        "$src/oracle.rs" -o "$work/$arm"
    "$work/$arm" > "$work/$arm.out"
    shift 2
done
cmp "$work/llvm.out" "$work/kfrc.out"
sha256sum "$work/kfrc.out"
