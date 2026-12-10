#!/usr/bin/env bash
# Match the actual output, including individual error variants, against stock LLVM.
set -euo pipefail
if [[ $# != 5 ]]; then
    echo "usage: $0 KFRC_BACKEND_SO LLVM_MEMCHR_RLIB KFRC_MEMCHR_RLIB LLVM_HUMANTIME_RLIB KFRC_HUMANTIME_RLIB" >&2
    exit 2
fi
src=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export RUSTC_BOOTSTRAP=1 KFRC_BACKEND=cfg
for arm in llvm kfrc; do
    backend=()
    if [[ $arm == llvm ]]; then
        memchr=$2 humantime=$4
    else
        memchr=$3 humantime=$5
        backend+=("-Zcodegen-backend=$1")
    fi
    # Exercise the backend in both the scan library and its SIMD callers.
    rustc +1.94.1 --edition=2021 -Copt-level=3 -Cpanic=abort -Ccodegen-units=16 -Zmir-opt-level=0 \
        "${backend[@]}" --extern "memchr=$memchr" "$src/scan.rs" -o "$work/scan-$arm"
    # Use the same stock caller for both versions of the time parser.
    rustc +1.94.1 --edition=2021 -Copt-level=3 -Cpanic=abort \
        --extern "humantime=$humantime" "$src/date.rs" -o "$work/date-$arm"
    "$work/scan-$arm" >"$work/scan-$arm.out"
    "$work/date-$arm" >"$work/date-$arm.out"
done
cmp "$work/scan-llvm.out" "$work/scan-kfrc.out"
cmp "$work/date-llvm.out" "$work/date-kfrc.out"
cat "$work/scan-kfrc.out"
wc -l <"$work/date-kfrc.out"
