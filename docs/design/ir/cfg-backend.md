# `kfrc-cfg`: First-Principles Semantic CFG-SSA Rust Backend

> Fuses the architecture roadmap in [Issue #24](https://github.com/Shomvel/kimi-fast-rustc/issues/24)
> ("架构选型清单：面向超 LLVM -O3 性能/体积与数量级编译提速的前沿技术吸收路线")
> directly into an end-to-end Rust compiler backend (`kfrc-cfg`, layered into `kfrc-cfg-ir`, `kfrc-cfg-opt`, and `kfrc-cfg-x64`)
> with zero Sea-of-Nodes scheduling tax and zero Cranelift/LLVM double-middle-end tax.

## 1. Why Replace Global Sea-of-Nodes with Flat RPO CFG-SSA?

1. **Rust semantics pin most interesting operations to control & state**:
   `Option<&T>` variant projections, slice loads (`&[T]`), flow-sensitive escapes, atomic fences,
   overflow/bounds checks, and drops cannot float freely. Representing them in SoN requires
   an artificial web of control/effect/merge edges that costs more to maintain and schedule than a CFG.
2. **CPU cache locality**:
   Following V8's TurboFan → Turboshaft migration, `kfrc-cfg` stores basic blocks in explicit
   Reverse Post-Order (RPO) over contiguous `Vec<InstRec>` arenas with **fixed 16-byte instructions**
   (`assert!(size_of::<InstRec>() == 16)`), **block arguments** instead of Phi nodes, and a
   **1-byte saturating use count** instead of 32-byte doubly-linked use-lists.
3. **Eliminating the double-middle-end tax**:
   Instead of optimizing in SoN and then re-lowering into Cranelift's full `Speed` optimizer + `regalloc2`,
   `kfrc-cfg` lowers Layout-stage CFG-SSA **directly** into native x86-64 machine instructions,
   tiered register allocation, `rel8` short-branch relaxation, and ELF-ready bytes (`kfrc_body::EncodedFunction`).

## 2. Issue #24 Checklist Absorption Map

| Issue #24 Item | Status in `crates/kfrc-cfg` | Implementation |
|---|---|---|
| **P0.1** Turboshaft flat CFG-SSA + Block Args + Double-Buffered Fused Reducer + Linear Block Coalescing | Implemented | [`kfrc-cfg-ir/src/ir.rs`](../../../crates/kfrc-cfg-ir/src/ir.rs), [`kfrc-cfg-opt/src/forward.rs`](../../../crates/kfrc-cfg-opt/src/forward.rs) |
| **P0.2** Value-first S-IR + Borrowck `AliasDomain` + Flow-Sensitive Escape Bitset + side-column `ValueFact` | Implemented | [`kfrc-cfg-ir/src/alias.rs`](../../../crates/kfrc-cfg-ir/src/alias.rs), [`kfrc-cfg-ir/src/build.rs`](../../../crates/kfrc-cfg-ir/src/build.rs) |
| **P0.3** Cold-Aware On-the-fly Partial-Evaluation Inlining + Sole-Call-Site Inlining | Implemented | [`kfrc-cfg-opt/src/forward.rs`](../../../crates/kfrc-cfg-opt/src/forward.rs), [`cfg_backend.rs`](../../../crates/rustc_codegen_kfrc/src/cfg_backend.rs) |
| **P0.4** Mandatory `TrackedQueryOracle` dependency closure (F14) + Semantic Summary | Implemented | [`kfrc-cfg-ir/src/summary.rs`](../../../crates/kfrc-cfg-ir/src/summary.rs) |
| **P0.5** Direct light machine layer + `FuncTier` (`FastScalar` vs `HotLoop`) + `rel8` relaxation + Post-ISel DCE + Structured Differential Fuzzing | Implemented | [`kfrc-cfg-x64/src/lib.rs`](../../../crates/kfrc-cfg-x64/src/lib.rs), [`integration_and_fuzz.rs`](../../../crates/kfrc-cfg/tests/integration_and_fuzz.rs) |
| **P1.1** Custom Internal ABI (`InternalFast` multi-reg + `DualChannelResult` zero-copy `Result`) + Unescaped Local-Slot DSE | Implemented | [`kfrc-cfg-ir/src/abi.rs`](../../../crates/kfrc-cfg-ir/src/abi.rs), [`kfrc-cfg-x64/src/isel.rs`](../../../crates/kfrc-cfg-x64/src/isel.rs) |
| **P1.2** Shape Polymorphism (`ShapeKey`) + Crate-Level Safe ICF + Live-Relocation Dead Function Pruning | Implemented | [`kfrc-cfg-ir/src/summary.rs`](../../../crates/kfrc-cfg-ir/src/summary.rs), [`cfg_backend.rs`](../../../crates/rustc_codegen_kfrc/src/cfg_backend.rs) |
| **P1.3** Unified Combined Optimistic Lattice (SCCP + `Char`/`ScalarValidRange` Range + `KnownBits` + `Shr`/`Rem`/`Div` + Enum Variant Mask in 1 sparse fixpoint) | Implemented | [`kfrc-cfg-opt/src/lattice.rs`](../../../crates/kfrc-cfg-opt/src/lattice.rs) |
| **P1.4** Hot-Loop-Only Beyond-O3 Quartet (Semantic BCE, Alias-Domain LICM, Guardless SIMD Proof, Heap-to-Stack + Perceus In-Place Reuse) | Implemented | [`kfrc-cfg-opt/src/loops.rs`](../../../crates/kfrc-cfg-opt/src/loops.rs) |
| **P1.5** Tiered RegAlloc (Fast Linear Scan + Loop-Weighted Constant Rematerialization) + Cold-Path Reordering + Cold TailMerge + Function-Level `CodeCache` | Implemented | [`kfrc-cfg-x64/src/regalloc.rs`](../../../crates/kfrc-cfg-x64/src/regalloc.rs), [`kfrc-cfg-x64/src/encode.rs`](../../../crates/kfrc-cfg-x64/src/encode.rs) |

### Explicit Restraint (Issue #24 Section III)
- **No global Sea of Nodes**
- **No early `aegraph`**
- **No custom linker** (standard relocatable ELF via `kfrc-object`, compatible with `lld`/`mold`/`wild`)
- **No generic Machine Outliner** (rely on `ShapeKey` / Safe ICF + cold tailmerge + dead internal fn pruning)

## 3. Enabling & Benchmarking in `rustc_codegen_kfrc`

```sh
# On Linux x86-64, with the pinned crate sources in the Cargo registry:
python3 tools/cfg-10crate-bench/run.py \
  --backend "$PWD/crates/rustc_codegen_kfrc/target/release/librustc_codegen_kfrc.so" \
  --arms llvm,cfg --runs 3
```

This harness measures compilation and ELF text size. See the [v3 runtime gap study](../../research/runtime-gap-20261209/README.md)
for linked executable timings, retired instructions and cycles against LLVM.
The SoN arm in the following historical table predates its removal.

## 4. Historical Results Across 20 Real Production Crates

All 20 real production crates compiled with Rust 1.94.1 targeting `x86_64-unknown-linux-gnu` (`-Copt-level=3 -Cpanic=abort -Ccodegen-units=16 -Zmir-opt-level=0`, median of 3 runs, 12 threads, verified with `KFRC_VERIFY_PASSES=1 KFRC_VERIFY=1`):

| Crate | LLVM -O3 (wall / `.text`) | kfrc-son + Cranelift (wall / `.text`) | **kfrc-cfg** (wall / backend / `opt+cg` / `.text`) | CFG / LLVM (wall / `.text`) |
|---|---:|---:|---:|---:|
| `semver` | 210.3 ms / 18,131 B | 163.1 ms / 22,893 B | **121.3 ms / 25.7 ms / 9.3 ms / 17,572 B** | **0.58×** / **0.97×** |
| `base64` | 136.9 ms / 5,115 B | 114.7 ms / 6,243 B | **108.9 ms / 13.2 ms / 3.0 ms / 5,355 B** | **0.80×** / 1.05× |
| `httparse` | 199.9 ms / 7,739 B | 114.6 ms / 10,568 B | **103.2 ms / 19.9 ms / 8.3 ms / 7,631 B** | **0.52×** / **0.99×** |
| `bumpalo` | 230.3 ms / 8,872 B | FAIL | **220.3 ms / 28.9 ms / 10.1 ms / 9,493 B** | **0.96×** / 1.07× |
| `anyhow` | 173.8 ms / 13,217 B | FAIL | **144.1 ms / 44.2 ms / 11.5 ms / 12,115 B** | **0.83×** / **0.92×** |
| `matchit` | 162.3 ms / 14,197 B | 156.8 ms / 17,991 B | **129.3 ms / 24.0 ms / 6.3 ms / 11,801 B** | **0.80×** / **0.83×** |
| `mime` | 157.3 ms / 9,617 B | 111.4 ms / 13,691 B | **90.9 ms / 18.6 ms / 7.6 ms / 10,753 B** | **0.58×** / 1.12× |
| `bitflags` | 190.0 ms / 5,615 B | FAIL | **85.1 ms / 12.7 ms / 3.4 ms / 4,589 B** | **0.45×** / **0.82×** |
| `shlex` | 107.2 ms / 4,728 B | FAIL | **68.9 ms / 13.1 ms / 3.6 ms / 4,534 B** | **0.64×** / **0.96×** |
| `percent-encoding` | 97.1 ms / 3,530 B | 71.8 ms / 5,704 B | **63.6 ms / 12.2 ms / 2.8 ms / 3,404 B** | **0.65×** / **0.96×** |
| `minimal-lexical` | 146.3 ms / 2,604 B | FAIL | **96.8 ms / 8.1 ms / 1.9 ms / 1,806 B** | **0.66×** / **0.69×** |
| `unicode-segmentation` | 255.7 ms / 8,400 B | 218.6 ms / 12,649 B | **192.2 ms / 17.6 ms / 7.4 ms / 8,239 B** | **0.75×** / **0.98×** |
| `unicode-width` | 65.0 ms / 433 B | 62.2 ms / 709 B | **58.6 ms / 6.2 ms / 1.5 ms / 591 B** | **0.90×** / 1.36× |
| `unicode-ident` | 43.0 ms / 218 B | FAIL (`u128`) | **37.3 ms / 4.8 ms / 0.6 ms / 202 B** | **0.87×** / **0.93×** |
| `unicode-xid` | 46.6 ms / 387 B | 34.8 ms / 362 B | **32.6 ms / 3.9 ms / 0.5 ms / 122 B** | **0.70×** / **0.32×** |
| `unicode_categories` | 63.9 ms / 126 B | 65.2 ms / 327 B | **65.9 ms / 5.1 ms / 0.5 ms / 145 B** | 1.03× / 1.15× |
| `log` | 97.2 ms / 2,127 B | 78.6 ms / 2,734 B | **73.8 ms / 7.3 ms / 1.1 ms / 1,841 B** | **0.76×** / **0.87×** |
| `once_cell` | 87.0 ms / 635 B | 87.5 ms / 1,398 B | **73.2 ms / 7.6 ms / 1.6 ms / 809 B** | **0.84×** / 1.27× |
| `smallvec` | 76.4 ms / 298 B | 77.8 ms / 365 B | **79.2 ms / 4.5 ms / 0.4 ms / 215 B** | 1.04× / **0.72×** |
| `byteorder` | 85.2 ms / 52 B | 83.6 ms / 60 B | **93.2 ms / 3.6 ms / 0.2 ms / 48 B** | 1.09× / **0.92×** |
| **TOTAL (20/20)** | **2,631.3 ms / 106,041 B** | **14/20 passed (95,694 B vs CFG 68,526 B)** | **1,938.5 ms / 101,265 B** | **0.74× wall** / **0.95× text** |

Key takeaways:
- **20/20 real crates compile cleanly through `kfrc-cfg`** (vs `kfrc-son`'s 14/20) and **20/20 pass `KFRC_VERIFY_PASSES=1 KFRC_VERIFY=1`** (per-subpass SSA dominance, type, and CFG verification on every function).
- **Smaller than LLVM -O3 overall (`-4,776 B`, `0.955×` LLVM)** — down **`-43.4%` (`178,924 B → 101,265 B`)** from initial baseline, with **14/20 crates strictly `< 1.00×` LLVM** (`unicode-xid` `0.32×`, `minimal-lexical` `0.69×`, `smallvec` `0.72×`, `bitflags` `0.82×`, `matchit` `0.83×`, `log` `0.87×`, `anyhow` `0.92×`, `byteorder` `0.92×`, `unicode-ident` `0.93×`, `shlex` `0.96×`, `percent-encoding` `0.96×`, `semver` `0.97×`, `unicode-segmentation` `0.98×`, `httparse` `0.99×`) and **`0.72×` of `kfrc-son`** (`-28.4%` smaller than SoN+Cranelift across the 14 shared crates).
- **26% faster end-to-end than LLVM -O3 (`0.74×` wall time)** with pure backend `opt+cg` taking only **`~79 ms` total across all 20 crates** (vs `kfrc-son`'s `~2.1×` slower backend phases).

### Key Semantic & Codegen Optimizations Implemented
1. **Semantic IR & Path-Sensitive Optimization (`opt/forward.rs`, `opt/lattice.rs`)**:
   - Unified optimistic lattice (SCCP + `Char`/`ScalarValidRange` + `KnownBits` + enum variant mask) + double-buffered Turboshaft forward reducer.
   - Dominator-scoped `PathFacts`: `eq_const`, `not_eq_const` (including `Switch::otherwise` negative facts), unsigned `Shr`/`BitAnd`/`Rem`/`Cast` upper-bound propagation, exhaustive `Switch` pruning, offset-implied slice BCE, and `Assume(0)` UB-check truncation.
   - Multi-pass field-level SROA + Mem2Reg (`promote_local_slots` unwrapping nested 1-field closure captures `&x`, 2-word `9..=16B` slot promotion, clearing `is_indirect_ret` on inlined callee return slots, safe dead local-slot `Load` DCE).
   - SSA-dominance-preserving `thread_variant_branch_blocks`, `narrow_discriminant_only_block_params` (pruning dead `Result::Err`/`Option::Some` payloads in `.is_ok()`/`.is_some()`), `fold_const_block_param_cmps` (`Ordering` join collapse), immutable `.rodata` scalar & 16-byte relocated slice folding, and `Select(cmp, 0, 1) -> SetCc`.
   - Crate-wide parameterized Safe Function Merging (`merge_parameterized_functions` with RPO-canonical live-slot `CanonView`, register-arg & `.rodata` descriptor-table thunks, plus 5B `jmp` Safe ICF thunks for address-taken exported functions) and sole-caller anti-duplication for exported loop wrappers.
2. **Direct x86-64 Codegen & RegAlloc (`codegen/isel.rs`, `regalloc.rs`, `encode.rs`)**:
   - Direct x86-64 TSO lowering for `__kfrc_atomic_load_u{8,16,32,64}` (`MInst::Load`) and `__kfrc_atomic_fence_*` (`MInst::MFence`), 2-word `9..=16B` `Load`/`Store`, `Load + Cmp -> CmpRM/CmpMI`, 64-bit bitmask `Switch`, sibling TCO, and zero-frame `%rbp` omission.
   - Pre-regalloc in-place loop-backedge `ParallelCopy` coalescing, `Location::Remat` / `Location::RematSym`, `crosses_div` (`Rax`/`Rdx`) exclusion, dynamic `R10` reclaim, intra-block physical value/memory-load forwarding cache, `known_zext32` 32-bit narrowing (`Mov32`, 32-bit ALU/CMov/Cmp), redundant `CmpRI(0)` flag elision, trampoline/fallthrough jump stripping, and generalized physical tail-suffix merging (`tail_merge_phys_blocks`).

### Unit, Fuzz & Micro-Benchmark Verification (`cargo test -p kfrc-cfg --release`)
- **25/25 passed (`kfrc-cfg`, with `KFRC_VERIFY=1 KFRC_VERIFY_EACH_PASS=1`), 0 warnings** (2 unit tests + 23 integration/regression/fuzz tests).
- **Structured differential fuzzer + `progen` IR/machine fuzzer + P1/runtime regression suite**: 100 structured CFG-SSA programs × 3 input triples + 80 `progen` programs covering loops, local slots, `CopyBytes`, `u128`, and x86-64 machine execution (`unopt S-IR == opt L-IR == physical x86-64 machine eval`), plus dedicated regression tests covering narrow `u8` wrapping, multi-variant `Niche` enum codec, exact atomic identity & `MInst::AtomicLoad` acquire barrier, `ShapeKey` call arg order & aggregate `mem_access_bytes`, dual-edge-arg `Branch` & `Switch` trampolines, stored-pointer escape across calls, `memcpyopt` copy/splat/DSE, `legalize_i128`, Granlund-Montgomery constant div/rem, and VEX/EVEX SIMD wide lowering.

## 5. Top-500 Crates Scale-Out & 15-Crate PMU Runtime Verification

Expanded verification to the **Top-500 crates.io Linux x86-64 library crates** (Rust 1.94.1, AMD EPYC 9Y24 Zen 4, `-Copt-level=3 -Cpanic=abort -Zmir-opt-level=0`, 12 threads, uncontended sequential benchmark `top500_bench_final.json` + full `KFRC_VERIFY=1` IR verification sweep `top500_verify_final.json`):
- **Compilation & IR Verification**: **473/500 (94.6%)** pass both end-to-end compilation AND `KFRC_VERIFY=1` dominance/SSA/type verification (**100.0% of supported crates, 0 verifier failures**; the 27 unsupported crates are MIR frontend gaps: 22 `InlineAsm`, 4 `LLVM intrinsic`, 1 empty-lane SIMD intrinsic in `image`).
- **Compile Wall Time (473 shared crates, 12T uncontended)**: **152.46 s** vs LLVM `-O3` **182.46 s** (**0.836× total**, **0.818× geomean**, faster than LLVM on **380/473 = 80.3%** of crates).
- **Artifact `.text` Size (473 shared crates)**: **35.97 MB (`35,966,956 B`)** vs LLVM `-O3` **26.75 MB (`26,747,228 B`)** (**1.345× total**, down `-1.57 MB` from `37.54 MB` / `1.404×`).
- **15-Crate Real Linked Executable PMU Runtime (`runtime_bench_final.json`, median of 5 runs)**: **15/15 bit-exact PASS**, **GEOMEAN = `2.570× insn` | `2.453× cycles` | `2.321× wall`** (down from `~5.2× insn / ~6.1× cycles` initial baseline):
  - `flate2`: `1.001× insn / 1.010× cyc / 1.017× wall`
  - `ryu`: `1.737× insn / 1.350× cyc / 1.316× wall`
  - `shlex`: `1.586× insn / 1.458× cyc / 1.445× wall`
  - `crc32fast`: `5.012× insn / 1.665× cyc / 1.527× wall` (down from `331× / 261×`!)
  - `percent-encoding`: `1.659× insn / 1.698× cyc / 1.679× wall`
  - `itoa`: `2.071× insn / 1.741× cyc / 1.625× wall`
  - `unicode-segmentation`: `2.622× insn / 2.287× cyc / 2.258× wall`
  - `fastrand`: `3.413× insn / 2.891× cyc / 2.520× wall`
  - `hashbrown`: `3.169× insn / 3.071× cyc / 2.546× wall`
  - `httparse`: `2.756× insn / 3.177× cyc / 3.065× wall`
  - `memchr`: `3.223× insn / 3.347× cyc / 3.131× wall`
  - `serde_json`: `2.295× insn / 3.428× cyc / 3.232× wall`
  - `semver`: `3.013× insn / 3.872× cyc / 3.702× wall`
  - `base64`: `3.083× insn / 4.513× cyc / 4.256× wall`
  - `adler2`: `5.520× insn / 5.548× cyc / 5.372× wall` (down from `18–20×` cyc!)
- **Architectural & Optimization Upgrades Completed**:
  1. **Unified Semantic Core & Per-Pass Verification**: Width-aware modular arithmetic (`eval_binop_typed`, `mask_or_sext`), single multi-variant `Niche` codec (`abi.rs`), exact compiler-table `AtomicCallKind` + `MInst::AtomicLoad` acquire barrier, unified call/terminator escape analysis (`build.rs`, `ir.rs`), SysV `sret` & `u128` 2-GPR ABI, `KFRC_VERIFY_EACH_PASS=1` strict per-pass verifier, `KFRC_OPT_DISABLE` pass bisection, and `progen` differential fuzzer.
  2. **Rust `memcpyopt` + SROA + STLF-Free Forwarding (`opt/memcpyopt.rs`, `opt/forward.rs`)**: Splat-store coalescing (`8/16/32B` broadcast multiply), unlimited-slot copy forwarding + intra-block overwrite DSE, 6-round fixpoint dead-slot-write DSE, disjoint-offset `mem_cache` retention, sub-word constant & non-constant load forwarding, and `4B+4B ⇄ 8B` width-combining/unpacking forwarding (eliminating Zen 4 20-cycle STLF stalls on `[u32; 4]` copies in `adler2`), plus `Branch(Cast)` unwrapping and `Option`/pointer `ScalarCmp` jump threading.
  3. **Native AVX2 `YMM` & AVX-512 `ZMM` Vector Pipeline (`codegen/isel.rs`, `encode.rs`, `convert/calls.rs`, `convert/intrinsics/simd/`)**: Native 256/512-bit `Opcode::SimdWide` lowering (including `vpclmulqdq`, `vpmaxub`, `simd_select`, `CmpGtU8`/`CmpLtU8`, same-width `simd_cast` zero-cost transmutes), cross-block loop-resident `YMM`/`ZMM` slot pinning (`LoopVecPlan` with preheader preload + `tail_blocks` exit writebacks), VEX/EVEX memory-operand folding (`rhs_mem`), 16B loop-header NOP alignment, and pre-ISel dead-internal-function pruning.
  4. **Standalone `u128` Legalization, Loop Optimization & RegAlloc (`opt/legalize.rs`, `opt/loops.rs`, `codegen/regalloc.rs`)**: Standalone `(lo, hi)` `u64` legalization (including 128-bit `Branch`/`Switch`), Granlund-Montgomery constant div/rem, `LoopRotate`, innermost-first `run_loop_scalar_promote` (with read-only invariant field hoisting and `sole_latch`/iterator-advance promotion), guarded 4× runtime unrolling (`run_runtime_unroll_4x`), cold-aware `spill_weight` RegAlloc eviction, 2-address `coalesce_partner` live-range handover (`end == start`), `ValueFact`-based extension elimination + 2B `Mov32`, and post-RA branch inversion.
