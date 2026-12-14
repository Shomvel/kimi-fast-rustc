#!/usr/bin/env bash
# Unified 3-part full verification gate for cfg v2 (Stage 0 -> Stage 6).
# Usage:
#   scripts/verify_all.sh [--skip-e2e] [--all-e2e] [--work-dir <dir>] [--profile release|debug]
# Environment passthrough:
#   KFRC_TOOLCHAIN=1.94.1
#   KFRC_VERIFY=1
#   KFRC_VERIFY_EACH_PASS=1
set -euo pipefail

repo_root=$(cd "$(dirname "$0")/.." && pwd)
toolchain=${KFRC_TOOLCHAIN:-1.94.1}
profile="release"
skip_e2e=0
all_e2e=0
work_dir=""

while [ $# -gt 0 ]; do
    case "$1" in
        --skip-e2e) skip_e2e=1; shift ;;
        --all-e2e) all_e2e=1; shift ;;
        --work-dir) work_dir=$2; shift 2 ;;
        --profile) profile=$2; shift 2 ;;
        *) echo "unknown arg: $1" >&2; exit 2 ;;
    esac
done

echo "=== [1/3] cargo test --workspace (all workspace crates) ==="
(
    cd "$repo_root"
    cargo +"$toolchain" test --workspace --exclude kimi-fast-rustc
    cargo +"$toolchain" test -p kimi-fast-rustc -- --test-threads=1
)

if [ "$(uname -sm)" != "Linux x86_64" ]; then
    echo "=== [2/3 & 3/3] skipped: rustc_codegen_kfrc Linux x86_64 host required (current: $(uname -sm)) ==="
    exit 0
fi

echo "=== [2/3] crates/rustc_codegen_kfrc --lib (rustc $toolchain + rustc-dev) ==="
(
    cd "$repo_root/crates/rustc_codegen_kfrc"
    RUSTC_BOOTSTRAP=1 cargo +"$toolchain" test --lib
)

if [ "$skip_e2e" -eq 1 ]; then
    echo "=== [3/3] skipped by --skip-e2e ==="
    exit 0
fi

echo "=== [3/3] Building librustc_codegen_kfrc.so ($profile) and running tests/*/run.sh ==="
build_args=()
target_subdir="debug"
if [ "$profile" = "release" ]; then
    build_args+=(--release)
    target_subdir="release"
fi

(
    cd "$repo_root/crates/rustc_codegen_kfrc"
    RUSTC_BOOTSTRAP=1 cargo +"$toolchain" build "${build_args[@]}"
)

target_dir="${CARGO_TARGET_DIR:-$repo_root/crates/rustc_codegen_kfrc/target}"
backend_so="$target_dir/$target_subdir/librustc_codegen_kfrc.so"
if [ ! -f "$backend_so" ]; then
    echo "ERROR: backend library not found at $backend_so" >&2
    exit 1
fi

if [ -z "$work_dir" ]; then
    work_dir=$(mktemp -d /tmp/kfrc-verify-all.XXXXXX)
else
    rm -rf "$work_dir"
    mkdir -p "$work_dir"
fi
echo "E2E backend: $backend_so"
echo "E2E work_dir: $work_dir"

passed=0
failed=0
failed_list=()

# Suites that pass on the 82b2a3a kfrc-cfg baseline + Stage 1 promotions (hard gate).
# Pre-existing legacy/baseline-failing suites (byte-ladders [cranelift],
# noreturn, p1-memory, lane-promotion, semantic-ir) are included when --all-e2e
# is specified, and promoted here as fixed.
active_suites=(
    inline-temperature
    narrow-loads
    p0-cargo
    p0-entry
    p0-scalar
    p3-semver
    packed-integers
    program-data
    scalar-abi
    semantic-facts
    static-loads
    storage-representation
    switches
    wide-integer
)

if [ "$all_e2e" -eq 1 ]; then
    scripts=("$repo_root"/crates/rustc_codegen_kfrc/tests/*/run.sh)
else
    scripts=()
    for suite in "${active_suites[@]}"; do
        scripts+=("$repo_root/crates/rustc_codegen_kfrc/tests/$suite/run.sh")
    done
fi

for script in "${scripts[@]}"; do
    suite=$(basename "$(dirname "$script")")
    suite_work="$work_dir/$suite"
    echo "--- E2E suite: $suite ---"
    if bash "$script" "$backend_so" "$suite_work"; then
        echo "PASS: $suite"
        passed=$((passed + 1))
    else
        echo "FAIL: $suite" >&2
        failed=$((failed + 1))
        failed_list+=("$suite")
    fi
done

echo "=== E2E summary: $passed passed, $failed failed (work_dir=$work_dir) ==="
if [ "$failed" -ne 0 ]; then
    echo "Failed suites: ${failed_list[*]}" >&2
    exit 1
fi
