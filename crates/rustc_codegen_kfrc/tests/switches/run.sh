#!/usr/bin/env bash
set -euo pipefail
backend=$(realpath "${1:?backend dylib}")
work=${2:?result directory}
here=$(cd "$(dirname "$0")" && pwd)
toolchain=${KFRC_TOOLCHAIN:-1.94.1}
export RUSTC_BOOTSTRAP=1
mkdir -p "$work"
flags=(--edition=2021 -Cpanic=abort -Coverflow-checks=on -Cdebug-assertions=off -Zmir-opt-level=0)
for arm in kfrc llvm; do
    mkdir -p "$work/$arm"
    if [ "$arm" = llvm ]; then
        rustc +"$toolchain" "${flags[@]}" --crate-type=rlib --crate-name=switches "$here/switches.rs" --out-dir="$work/$arm"
    else
        env KFRC_VERIFY=1 \
            rustc +"$toolchain" "${flags[@]}" -Zcodegen-backend="$backend" --crate-type=rlib --crate-name=switches \
            "$here/switches.rs" --out-dir="$work/$arm" > "$work/$arm/compile.stdout" 2> "$work/$arm/compile.stderr"
    fi
    rustc +"$toolchain" "${flags[@]}" "$here/driver.rs" --extern=switches="$work/$arm/libswitches.rlib" -o "$work/$arm/driver"
    "$work/$arm/driver" > "$work/$arm/output.txt"
done
cmp "$work/kfrc/output.txt" "$work/llvm/output.txt"
sha256sum "$here/switches.rs" "$here/driver.rs" "$backend" "$work"/*/libswitches.rlib "$work"/*/driver > "$work/sha256.txt"
printf 'PASS: integer switches through kfrc-cfg match LLVM and the driver oracle\n'
