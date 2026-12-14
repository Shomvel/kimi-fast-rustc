#!/usr/bin/env bash
# Check x86 lane semantics with a stock driver and unaligned inputs.
set -euo pipefail
backend=$(realpath "${1:?candidate backend}")
work=${2:?fresh output directory}
here=$(cd "$(dirname "$0")" && pwd)
toolchain=${KFRC_TOOLCHAIN:-1.94.1}
test ! -e "$work"
mkdir -p "$work"
flags=(--edition=2021 -Cpanic=abort -Copt-level=3 -Ccodegen-units=1 -Zmir-opt-level=0)
unset KFRC_OPT_DISABLE KFRC_OPTIMIZE
export RUSTC_BOOTSTRAP=1
for arm in llvm kfrc; do
    dir="$work/$arm"
    mkdir "$dir"
    opts=()
    if [[ $arm == kfrc ]]; then opts=(-Zcodegen-backend="$backend"); fi
    KFRC_VERIFY_EACH_PASS=1 rustc +"$toolchain" "${flags[@]}" "${opts[@]}" \
        --crate-type=rlib --crate-name=packed "$here/library.rs" --out-dir="$dir"
    rustc +"$toolchain" "${flags[@]}" "$here/driver.rs" \
        --extern=packed="$dir/libpacked.rlib" -o "$dir/driver"
    "$dir/driver" | tee "$dir/results"
done
diff -u "$work/llvm/results" "$work/kfrc/results"
objdump -d "$work/kfrc/libpacked.rlib" > "$work/packed.asm"
for op in vpmullw vpmulhuw vpsubusb vpsubusw vpsubsb vpsubsw vpermd; do
    grep -Eq "[[:space:]]$op[[:space:]]" "$work/packed.asm" || {
        echo "Missing instruction: $op" >&2
        exit 1
    }
done
