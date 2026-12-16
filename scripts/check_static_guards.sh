#!/usr/bin/env bash
# Static architecture guards for cfg v2 (Stage 0 -> Stage 6).
# Usage: scripts/check_static_guards.sh [stage]  (stage: 0..6, default 0)
set -euo pipefail

repo_root=$(cd "$(dirname "$0")/.." && pwd)
stage=${1:-0}
cd "$repo_root"

fail=0
check_absent() {
    local desc=$1
    local pattern=$2
    shift 2
    if grep -rnE "$pattern" "$@" 2>/dev/null; then
        echo "GUARD FAIL: $desc" >&2
        fail=1
    else
        echo "GUARD OK: $desc"
    fi
}

# Stage 0 guards
# 1. kfrc-cfg-regalloc zero dependencies (no IR / x64 / third-party)
if grep -qE 'kfrc-cfg-ir|kfrc-cfg-x64|kfrc-cfg-opt' crates/kfrc-cfg-regalloc/Cargo.toml; then
    echo "GUARD FAIL: kfrc-cfg-regalloc must not depend on IR/opt/x64" >&2
    fail=1
else
    echo "GUARD OK: kfrc-cfg-regalloc has zero IR/opt/x64 dependencies"
fi

# 2. Zero allow(dead_code) and zero FORGE_ production env vars in kfrc-cfg-regalloc
check_absent "kfrc-cfg-regalloc zero allow(dead_code)" 'allow\(dead_code\)' crates/kfrc-cfg-regalloc/src/
check_absent "kfrc-cfg-regalloc zero production FORGE_ env vars" 'FORGE_' crates/kfrc-cfg-regalloc/src/*.rs

# 3. Every workspace package inherits [lints] workspace = true
for manifest in Cargo.toml crates/kfrc-body/Cargo.toml crates/kfrc-cfg-regalloc/Cargo.toml crates/kfrc-cfg-ir/Cargo.toml crates/kfrc-cfg-opt/Cargo.toml crates/kfrc-cfg-x64/Cargo.toml crates/kfrc-cfg/Cargo.toml crates/kfrc-object/Cargo.toml; do
    if ! grep -q '^\[lints\]' "$manifest"; then
        echo "GUARD FAIL: $manifest missing [lints] workspace = true" >&2
        fail=1
    fi
done
echo "GUARD OK: all workspace manifests declare [lints]"

# 4. #![forbid(unsafe_code)] in core crates and kfrc-object
for lib_rs in crates/kfrc-cfg-regalloc/src/lib.rs crates/kfrc-cfg-ir/src/lib.rs crates/kfrc-cfg-opt/src/lib.rs crates/kfrc-cfg-x64/src/lib.rs crates/kfrc-cfg/src/lib.rs crates/kfrc-object/src/lib.rs; do
    if ! grep -q '#!\[forbid(unsafe_code)\]' "$lib_rs"; then
        echo "GUARD FAIL: $lib_rs missing #![forbid(unsafe_code)]" >&2
        fail=1
    fi
done
echo "GUARD OK: forbid(unsafe_code) present in core crates and kfrc-object"

if [ "$stage" -ge 1 ]; then
    # Stage 1 guards: centralized env config, no KFRC_REGALLOC fallback, L47 private overlay table
    check_absent "zero KFRC_REGALLOC env switches" 'KFRC_REGALLOC' crates/kfrc-cfg*/src/ crates/rustc_codegen_kfrc/src/
    check_absent "RecordedTypes::table is private (L47)" 'pub table:[[:space:]]*TypeTable' crates/kfrc-body/src/oracle.rs
    bad_env=$(grep -rnE 'env::var(_os)?\(' \
        crates/kfrc-body/src \
        crates/kfrc-cfg-ir/src \
        crates/kfrc-cfg-opt/src \
        crates/kfrc-cfg-x64/src \
        crates/kfrc-cfg/src \
        crates/rustc_codegen_kfrc/src 2>/dev/null \
        | grep -vE '^(crates/kfrc-cfg-ir/src/pass_env\.rs|crates/rustc_codegen_kfrc/src/config\.rs):' || true)
    if [ -n "$bad_env" ]; then
        echo "$bad_env" >&2
        echo "GUARD FAIL: std::env::var* outside pass_env.rs / config.rs" >&2
        fail=1
    else
        echo "GUARD OK: std::env::var* whitelisted to pass_env.rs & config.rs"
    fi
fi

if [ "$stage" -ge 2 ]; then
    # Stage 2a guards: block-local XMM cache, LoopXmmPlan, and legacy linear-scan allocator deleted
    if [ -e crates/kfrc-cfg-x64/src/isel/xmm.rs ]; then
        echo "GUARD FAIL: crates/kfrc-cfg-x64/src/isel/xmm.rs must be deleted in Stage 2a" >&2
        fail=1
    else
        echo "GUARD OK: isel/xmm.rs deleted"
    fi
    if [ -e crates/kfrc-cfg-x64/src/regalloc/rewrite.rs ]; then
        echo "GUARD FAIL: crates/kfrc-cfg-x64/src/regalloc/rewrite.rs must be deleted in Stage 2a" >&2
        fail=1
    else
        echo "GUARD OK: legacy regalloc/rewrite.rs deleted"
    fi
    check_absent "zero LoopXmmPlan remnants in kfrc-cfg-x64" 'LoopXmmPlan|compute_loop_xmm_plans|val_to_xmm|xmm_owner' crates/kfrc-cfg-x64/src/
    # Stage 2b guards: Opcode::SimdWide/Simd128, LoopVecPlan, vec_slots, run_simd_wide_build_in_place, BroadcastVec256 deleted
    check_absent "zero Opcode::SimdWide/Simd128 remnants" 'Opcode::(SimdWide|Simd128)\b' crates/kfrc-cfg*/src/
    check_absent "zero LoopVecPlan/vec_slots/BroadcastVec256 remnants" 'LoopVecPlan|compute_loop_vec_plans|vec_slots|loop_wb_tramps|BroadcastVec256|val_to_vec128_vreg' crates/kfrc-cfg-x64/src/
    check_absent "zero run_simd_wide_build_in_place remnants" 'run_simd_wide_build_in_place' crates/kfrc-cfg-opt/src/
fi

if [ "$stage" -ge 3 ]; then
    if grep -q 'kfrc-cfg-opt' crates/kfrc-cfg-x64/Cargo.toml; then
        echo "GUARD FAIL: kfrc-cfg-x64 must not depend on kfrc-cfg-opt" >&2
        fail=1
    else
        echo "GUARD OK: kfrc-cfg-x64 has zero kfrc-cfg-opt dependency"
    fi
    check_absent "zero IrStage enum/field remnants" 'enum IrStage|pub stage:[[:space:]]*IrStage|IrStage::' crates/kfrc-cfg*/src/ crates/rustc_codegen_kfrc/src/
    check_absent "isel/inst.rs zero S-IR-only opcode lowering branches" 'Opcode::(BoundsCheck|MakeAggregate|MakeVariant|Discriminant|VariantPayload|Field|UpdateField|MakeSlice|SlicePtr|SliceLen|HeapAlloc|HeapFree|StorageLive|StorageDead|Assume|Escape)\b' crates/kfrc-cfg-x64/src/isel/inst.rs
    check_absent "abi_lower.rs zero TrackedQueryOracle usage" 'TrackedQueryOracle::new|oracle:[[:space:]]*&TrackedQueryOracle' crates/kfrc-cfg-opt/src/lowering/abi_lower.rs
    check_absent "kfrc-cfg-ir/src/abi.rs zero layout lowering / cleanup remnants" 'pub fn (lower_layout|sink_single_use_constants|eliminate_dead_local_slot_stores)\b' crates/kfrc-cfg-ir/src/abi.rs
    if grep -qE 'pub fn lower_to_x86_64\([^)]*&LirFunction' crates/kfrc-cfg-x64/src/lib.rs \
        && grep -qE 'pub fn select_instructions\([^)]*&LirFunction' crates/kfrc-cfg-x64/src/isel/mod.rs; then
        echo "GUARD OK: kfrc-cfg-x64 entrypoints enforce &LirFunction"
    else
        echo "GUARD FAIL: kfrc-cfg-x64 lower_to_x86_64/select_instructions must accept &LirFunction" >&2
        fail=1
    fi
fi

if [ "$stage" -ge 4 ]; then
    # Stage 4 guards: deterministic FxHashMap/FxHashSet, zero production dead-stat scan,
    # zero deferred_terms in CopyingPhase, AnalysisCache & LoopSpineCloner present.
    check_absent "zero std::collections::HashMap/HashSet in production kfrc-cfg* sources" \
        'std::collections::.*Hash(Map|Set)' \
        crates/kfrc-cfg-ir/src crates/kfrc-cfg-opt/src crates/kfrc-cfg-x64/src crates/kfrc-cfg/src
    check_absent "zero production analyze_guardless_vectorizable_loops call in loops/mod.rs" \
        'analyze_guardless_vectorizable_loops' crates/kfrc-cfg-opt/src/loops/mod.rs
    check_absent "zero deferred_terms in CopyingPhase (forward/mod.rs)" \
        'deferred_terms' crates/kfrc-cfg-opt/src/forward/mod.rs
    if [ -f crates/kfrc-cfg-ir/src/analysis.rs ] && [ -f crates/kfrc-cfg-opt/src/loops/cloner.rs ]; then
        echo "GUARD OK: AnalysisCache and LoopSpineCloner present"
    else
        echo "GUARD FAIL: missing AnalysisCache or LoopSpineCloner" >&2
        fail=1
    fi
fi

if [ "$stage" -ge 5 ]; then
    # Stage 5 guards: kfrc-object zero unconditional ICF / KFRC_ICF, ProgramGraph present,
    # core 6 compiler crates maintain zero third-party dependencies.
    check_absent "zero KFRC_ICF env var or icf_enabled in kfrc-object" \
        'KFRC_ICF|fn icf_enabled' crates/kfrc-object/src/
    if [ -f crates/kfrc-cfg/src/program/graph.rs ] \
        && [ -f crates/kfrc-cfg/src/program/verify.rs ] \
        && [ -f crates/kfrc-cfg/src/program/shard.rs ]; then
        echo "GUARD OK: kfrc-cfg::program (graph/verify/shard) present"
    else
        echo "GUARD FAIL: missing kfrc-cfg::program modules" >&2
        fail=1
    fi
    check_absent "no allocator substring effect inference" '(contains|ends_with)\("exchange_malloc"\)' crates/kfrc-cfg*/src/ crates/rustc_codegen_kfrc/src/
    if ! grep -q 'emission::resolve_shards(' crates/rustc_codegen_kfrc/src/cfg_backend.rs \
        || ! grep -q 'promote_cross_shard_locals(' crates/rustc_codegen_kfrc/src/emission.rs \
        || ! grep -q 'emission::write_cgu_object(' crates/rustc_codegen_kfrc/src/inmem_lto.rs; then
        echo "GUARD FAIL: object emission bypasses the shared shard/weak import plan" >&2
        fail=1
    fi
    # Verify core 6 compiler crates have zero non-path (third-party) dependencies.
    for core_toml in \
        crates/kfrc-body/Cargo.toml \
        crates/kfrc-cfg-regalloc/Cargo.toml \
        crates/kfrc-cfg-ir/Cargo.toml \
        crates/kfrc-cfg-opt/Cargo.toml \
        crates/kfrc-cfg-x64/Cargo.toml \
        crates/kfrc-cfg/Cargo.toml; do
        bad_dep=$(awk '/^\[dependencies\]/{f=1;next} /^\[/{f=0} f && /=/ && !/path[[:space:]]*=/ {print}' "$core_toml")
        if [ -n "$bad_dep" ]; then
            echo "GUARD FAIL: third-party dependency in $core_toml: $bad_dep" >&2
            fail=1
        fi
    done
    echo "GUARD OK: core 6 compiler crates have zero third-party dependencies"
fi

if [ "$stage" -ge 6 ]; then
    # Stage 6 guards: standalone policy::InlinePolicy present, forward/mod.rs uses InlinePolicy
    # with zero legacy site_threshold/big_caller_blocked inline heuristics.
    if [ -f crates/kfrc-cfg-opt/src/policy/mod.rs ] \
        && [ -f crates/kfrc-cfg-opt/src/policy/inline.rs ] \
        && grep -q 'InlinePolicy::evaluate' crates/kfrc-cfg-opt/src/forward/mod.rs; then
        echo "GUARD OK: standalone policy::InlinePolicy wired into forward/mod.rs"
    else
        echo "GUARD FAIL: policy::InlinePolicy missing or not wired into forward/mod.rs" >&2
        fail=1
    fi
    check_absent "zero legacy site_threshold/big_caller_blocked in forward/mod.rs" \
        'site_threshold|big_caller_blocked' crates/kfrc-cfg-opt/src/forward/mod.rs
fi

if [ "$stage" -ge 7 ]; then
    # Backend v3 M1 guards (S8, S10): 1B AliasDomain & 16B InstRec static assertions,
    # fast_lower_cold(&LirFunction) Tier 0 path, prefixed ELF sections preserving --gc-sections,
    # and ColdPreserveMost nounwind verification gate.
    if grep -q 'size_of::<AliasDomain>() == 1' crates/kfrc-cfg-ir/src/alias.rs \
        && grep -q 'size_of::<InstRec>() == 16' crates/kfrc-cfg-ir/src/ir/inst_table.rs; then
        echo "GUARD OK: 1B AliasDomain & 16B InstRec compile-time static assertions present (S8)"
    else
        echo "GUARD FAIL: missing 1B AliasDomain or 16B InstRec compile-time static assertion" >&2
        fail=1
    fi
    if [ -f crates/kfrc-cfg-x64/src/fast_lower_cold.rs ] \
        && grep -qE 'pub fn fast_lower_cold\([^)]*&LirFunction' crates/kfrc-cfg-x64/src/fast_lower_cold.rs; then
        echo "GUARD OK: kfrc-cfg-x64::fast_lower_cold enforces &LirFunction"
    else
        echo "GUARD FAIL: missing kfrc-cfg-x64::fast_lower_cold(&LirFunction)" >&2
        fail=1
    fi
    if grep -q 'section_tier.section_name' crates/kfrc-object/src/lib.rs \
        && grep -q '".text.hot."' crates/kfrc-body/src/code.rs \
        && grep -q '".text.cold."' crates/kfrc-body/src/code.rs; then
        echo "GUARD OK: kfrc-object emits per-function .text.{hot,cold}.<sym> sections (S10)"
    else
        echo "GUARD FAIL: missing per-function prefixed ELF sections in kfrc-object/kfrc-body" >&2
        fail=1
    fi
    if grep -q 'CallingConv::ColdPreserveMost' crates/kfrc-cfg-ir/src/verify.rs \
        && grep -q 'is_nounwind' crates/kfrc-cfg-ir/src/verify.rs; then
        echo "GUARD OK: ColdPreserveMost nounwind verifier gate present (S10)"
    else
        echo "GUARD FAIL: missing ColdPreserveMost nounwind verifier gate in verify.rs" >&2
        fail=1
    fi
    # Backend v3 M2 guards (S4, S5): TiedDef(u8), bottom-up IPRA clobber mask, and
    # reverse-RPO DAG ISel with S4 Memory Alias Epoch guard.
    if grep -q 'TiedDef(u8)' crates/kfrc-cfg-regalloc/src/reg.rs \
        && grep -q 'OperandKind::TiedDef' crates/kfrc-cfg-x64/src/ra_bridge/operands.rs; then
        echo "GUARD OK: Wimmer OperandKind::TiedDef(u8) wired into regalloc and x64 ra_bridge (S5)"
    else
        echo "GUARD FAIL: missing OperandKind::TiedDef(u8) in regalloc or x64 ra_bridge" >&2
        fail=1
    fi
    if grep -q 'pub struct IpraClobberMask' crates/kfrc-cfg-x64/src/lib.rs \
        && grep -q 'encode_lowered_function_with_ipra' crates/kfrc-cfg/src/pipeline.rs; then
        echo "GUARD OK: Pillar 2 bottom-up IpraClobberMask wired into x64 and CGSCC pipeline"
    else
        echo "GUARD FAIL: missing IpraClobberMask in x64 or CGSCC pipeline" >&2
        fail=1
    fi
    if [ -f crates/kfrc-cfg-x64/src/isel/match_dag.rs ] \
        && grep -q 'write_may_clobber_read' crates/kfrc-cfg-x64/src/isel/match_dag.rs; then
        echo "GUARD OK: V8 reverse-RPO DAG ISel with S4 memory alias epoch guard present (S4)"
    else
        echo "GUARD FAIL: missing reverse-RPO DAG ISel or S4 alias epoch guard" >&2
        fail=1
    fi
    # Backend v3 M3 guards: static 3-Phase CopyingPhase Reducer Stack, zero rewrite_val_everywhere,
    # Pillar 7 ClosedChaTable + 3-state LtoScope, and IpLattice whole-program IPSCCP.
    if grep -rn 'fn rewrite_val_everywhere\|rewrite_val_everywhere(' crates/kfrc-cfg-opt/src/ >/dev/null 2>&1; then
        echo "GUARD FAIL: O(N^2) rewrite_val_everywhere found in kfrc-cfg-opt/src/" >&2
        fail=1
    else
        echo "GUARD OK: zero rewrite_val_everywhere in kfrc-cfg-opt/src/"
    fi
    if [ -f crates/kfrc-cfg-opt/src/phase.rs ] \
        && grep -q 'pub struct Stack<' crates/kfrc-cfg-opt/src/phase.rs \
        && grep -q 'pub fn run_phase3_late_lower' crates/kfrc-cfg-opt/src/phase.rs; then
        echo "GUARD OK: static CopyingPhase Reducer Stack present in kfrc-cfg-opt/src/phase.rs"
    else
        echo "GUARD FAIL: missing static CopyingPhase Reducer Stack in kfrc-cfg-opt/src/phase.rs" >&2
        fail=1
    fi
    if [ -f crates/kfrc-cfg-ir/src/cha.rs ] \
        && grep -q 'pub struct ClosedChaTable' crates/kfrc-cfg-ir/src/cha.rs \
        && grep -q 'pub enum LtoScope' crates/kfrc-cfg-ir/src/cha.rs \
        && grep -q 'run_devirt_with_cha' crates/kfrc-cfg-opt/src/devirt.rs \
        && grep -q 'run_ipsccp_and_cha' crates/kfrc-cfg/src/program/graph.rs; then
        echo "GUARD OK: Pillar 7 ClosedChaTable + LtoScope wired into devirt and ProgramGraph"
    else
        echo "GUARD FAIL: missing Pillar 7 ClosedChaTable/LtoScope wiring" >&2
        fail=1
    fi
    if grep -q 'pub enum IpLattice' crates/kfrc-cfg-opt/src/module_opt/ipcp.rs \
        && grep -q 'pub fn run_module_ipsccp' crates/kfrc-cfg-opt/src/module_opt/ipcp.rs; then
        echo "GUARD OK: IpLattice whole-program lightweight IPSCCP present"
    else
        echo "GUARD FAIL: missing IpLattice or run_module_ipsccp in ipcp.rs" >&2
        fail=1
    fi
fi

exit "$fail"
