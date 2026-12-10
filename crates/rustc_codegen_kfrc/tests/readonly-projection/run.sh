#!/usr/bin/env bash
set -eu
dir=$(cd "$(dirname "$0")" && pwd)
out=$1
shift
mkdir -p "$out"
for backend in llvm "$@"; do
  if test "$backend" = llvm; then
    set --
    arm=llvm
  else
    set -- "-Zcodegen-backend=$backend"
    arm=$(basename "$(dirname "$backend")")
  fi
  RUSTC_BOOTSTRAP=1 rustc --edition=2021 --crate-type=staticlib --crate-name readonly_probe -Copt-level=3 -Cpanic=abort -Zmir-opt-level=0 "$@" "$dir/probe.rs" -o "$out/$arm.a"
  cc -O2 "$dir/harness.c" "$out/$arm.a" -o "$out/$arm"
  "$out/$arm" > "$out/$arm.out"
  cmp "$out/llvm.out" "$out/$arm.out"
done
