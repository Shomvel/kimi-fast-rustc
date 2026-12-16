#!/usr/bin/env bash
# Build the library with each backend, always using a separate stock rustc driver.
set -euo pipefail
ulimit -c 0
backend=$(realpath "${1:?candidate backend}")
work=${2:?fresh output directory}
here=$(cd "$(dirname "$0")" && pwd)
toolchain=${KFRC_TOOLCHAIN:-1.94.1}
test ! -e "$work"
mkdir -p "$work"
work=$(realpath "$work")
flags=(--edition=2021 -Cpanic=abort -Coverflow-checks=off -Copt-level=3 -Ccodegen-units=1 -Zmir-opt-level=0)
clean=(env -u KFRC_OPTIMIZE -u KFRC_OPT_DISABLE -u KFRC_INLINE RUSTC_BOOTSTRAP=1)

rustc +"$toolchain" -Vv > "$work/toolchain.txt"
sha256sum "$backend" "$here"/*.rs > "$work/inputs.sha256"
for arm in llvm off kfrc; do
    dir="$work/$arm"
    mkdir "$dir"
    compiler=("${clean[@]}")
    backend_flags=()
    if [[ $arm != llvm ]]; then
        compiler+=(KFRC_VERIFY_EACH_PASS=1)
        backend_flags=(-Zcodegen-backend="$backend")
    fi
    if [[ $arm == off ]]; then compiler+=(KFRC_OPTIMIZE=0); fi
    "${compiler[@]}" rustc +"$toolchain" "${flags[@]}" "${backend_flags[@]}" \
        --crate-type=rlib --crate-name=semantic_facts "$here/library.rs" --out-dir="$dir"
    # Both the bare user name and rustc's mangled allocator guard must
    # survive. Only the final link is responsible for supplying the shim.
    readelf -Ws "$dir/libsemantic_facts.rlib" > "$dir/semantic.symbols"
    awk '$7 == "UND" && $8 == "__rust_no_alloc_shim_is_unstable_v2" { bare = 1 }
         $7 == "UND" && $8 ~ /.+__rust_no_alloc_shim_is_unstable_v2$/ { internal = 1 }
         END { exit !(bare && internal) }' "$dir/semantic.symbols"
    "${clean[@]}" rustc +"$toolchain" "${flags[@]}" "$here/driver.rs" \
        --extern=semantic_facts="$dir/libsemantic_facts.rlib" -o "$dir/driver"
    sha256sum "$dir/driver" "$dir/libsemantic_facts.rlib" > "$dir/outputs.sha256"
    timeout 10 "$dir/driver" > "$dir/normal.out"
    diff -u "$work/llvm/normal.out" "$dir/normal.out"

    # A return, panic or signal is not a successful non-termination check.
    status=0
    timeout 1 "$dir/driver" spin > "$dir/spin.out" 2> "$dir/spin.err" || status=$?
    echo "$arm spin exit $status" | tee -a "$work/steps.log"
    if [[ $status != 124 || -s $dir/spin.out ]] || ! grep -qx 'entering spin' "$dir/spin.err"; then
        cat "$dir/spin.err" "$dir/spin.out" >&2
        exit 1
    fi

    # The very same rlib must link with and without a definition in the driver.
    "${compiler[@]}" rustc +"$toolchain" "${flags[@]}" "${backend_flags[@]}" \
        --crate-type=rlib --crate-name=weak "$here/weak.rs" --out-dir="$dir"
    readelf -Ws "$dir/libweak.rlib" > "$dir/weak.symbols"
    awk '$5 == "WEAK" && $7 == "UND" && $8 == "kfrc_optional_value" { found = 1 }
         END { exit !found }' "$dir/weak.symbols"
    for mode in absent present; do
        cfg=()
        if [[ $mode == present ]]; then cfg=(--cfg define_optional); fi
        "${clean[@]}" rustc +"$toolchain" "${flags[@]}" "${cfg[@]}" "$here/weak_driver.rs" \
            --extern=weak="$dir/libweak.rlib" -o "$dir/$mode"
        timeout 10 "$dir/$mode" > "$dir/$mode.out"
        diff -u "$work/llvm/$mode.out" "$dir/$mode.out"
    done
    sha256sum "$dir/libweak.rlib" "$dir/absent" "$dir/present" >> "$dir/outputs.sha256"
done
echo "All semantic-facts arms agree."
