# `kfrc-cfg`: First-Principles Semantic CFG-SSA Rust Backend

> Fuses the architecture roadmap in [Issue #24](https://github.com/Shomvel/kimi-fast-rustc/issues/24)
> ("架构选型清单：面向超 LLVM -O3 性能/体积与数量级编译提速的前沿技术吸收路线")
> directly into an opt-in, end-to-end Rust compiler backend (`KFRC_BACKEND=cfg`)
> with zero Sea-of-Nodes scheduling tax and zero Cranelift/LLVM double-middle-end tax.

## 1. Why Replace Global Sea-of-Nodes with Flat RPO CFG-SSA?

1. **Rust semantics pin most interesting operations to control & state**:
   As documented in [`findings.md`](../../research/walkthroughs/findings.md) (F11, F12, F13, F15, F46–F48),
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
| **P0.1** Turboshaft flat CFG-SSA + Block Args + Double-Buffered Fused Reducer + Linear Block Coalescing | Implemented | [`ir.rs`](../../../crates/kfrc-cfg/src/ir.rs), [`opt/forward.rs`](../../../crates/kfrc-cfg/src/opt/forward.rs) |
| **P0.2** Value-first S-IR + Borrowck `AliasDomain` + Flow-Sensitive Escape Bitset + side-column `ValueFact` | Implemented | [`alias.rs`](../../../crates/kfrc-cfg/src/alias.rs), [`build.rs`](../../../crates/kfrc-cfg/src/build.rs) |
| **P0.3** Cold-Aware On-the-fly Partial-Evaluation Inlining + Sole-Call-Site Inlining | Implemented | [`opt/forward.rs`](../../../crates/kfrc-cfg/src/opt/forward.rs), [`cfg_backend.rs`](../../../crates/rustc_codegen_kfrc/src/cfg_backend.rs) |
| **P0.4** Mandatory `TrackedQueryOracle` dependency closure (F14) + Semantic Summary | Implemented | [`summary.rs`](../../../crates/kfrc-cfg/src/summary.rs) |
| **P0.5** Direct light machine layer + `FuncTier` (`FastScalar` vs `HotLoop`) + `rel8` relaxation + Post-ISel DCE + Structured Differential Fuzzing | Implemented | [`codegen/`](../../../crates/kfrc-cfg/src/codegen/mod.rs), [`integration_and_fuzz.rs`](../../../crates/kfrc-cfg/tests/integration_and_fuzz.rs) |
| **P1.1** Custom Internal ABI (`InternalFast` multi-reg + `DualChannelResult` zero-copy `Result`) + Unescaped Local-Slot DSE | Implemented | [`abi.rs`](../../../crates/kfrc-cfg/src/abi.rs), [`codegen/isel.rs`](../../../crates/kfrc-cfg/src/codegen/isel.rs) |
| **P1.2** Shape Polymorphism (`ShapeKey`) + Crate-Level Safe ICF + Live-Relocation Dead Function Pruning | Implemented | [`summary.rs`](../../../crates/kfrc-cfg/src/summary.rs), [`cfg_backend.rs`](../../../crates/rustc_codegen_kfrc/src/cfg_backend.rs) |
| **P1.3** Unified Combined Optimistic Lattice (SCCP + `Char`/`ScalarValidRange` Range + `KnownBits` + `Shr`/`Rem`/`Div` + Enum Variant Mask in 1 sparse fixpoint) | Implemented | [`opt/lattice.rs`](../../../crates/kfrc-cfg/src/opt/lattice.rs) |
| **P1.4** Hot-Loop-Only Beyond-O3 Quartet (Semantic BCE, Alias-Domain LICM, Guardless SIMD Proof, Heap-to-Stack + Perceus In-Place Reuse) | Implemented | [`opt/loops.rs`](../../../crates/kfrc-cfg/src/opt/loops.rs) |
| **P1.5** Tiered RegAlloc (Fast Linear Scan + Loop-Weighted Constant Rematerialization) + Cold-Path Reordering + Cold TailMerge + Function-Level `CodeCache` | Implemented | [`codegen/regalloc.rs`](../../../crates/kfrc-cfg/src/codegen/regalloc.rs), [`codegen/encode.rs`](../../../crates/kfrc-cfg/src/codegen/encode.rs) |

### Explicit Restraint (Issue #24 Section III)
- **No global Sea of Nodes**
- **No early `aegraph`**
- **No custom linker** (standard relocatable ELF via `kfrc-object`, compatible with `lld`/`mold`/`wild`)
- **No generic Machine Outliner** (rely on `ShapeKey` / Safe ICF + cold tailmerge + dead internal fn pruning)

## 3. Enabling & Benchmarking in `rustc_codegen_kfrc`

```sh
# Compile any crate with kfrc-cfg instead of kfrc-son:
KFRC_BACKEND=cfg ./target/release/kfrc native examples/native_main.rs -o native-main

# Run the 20-crate real-world benchmark harness (LLVM -O3 vs kfrc-son vs kfrc-cfg):
python3 tools/cfg-10crate-bench/run.py \
  --backend "$PWD/crates/rustc_codegen_kfrc/target/release/librustc_codegen_kfrc.dylib" \
  --arms llvm,son,cfg \
  --runs 3
```

## 4. Measured Results Across 20 Real Production Crates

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
- **13/13 passed (`kfrc-cfg`), 0 warnings** + full `cargo test --workspace` green (zero regressions to default `KFRC_BACKEND=son`).
- **Structured differential fuzzer + regression suite**: 100 generated CFG-SSA programs × 3 input triples = **300/300 3-way checks** (`unopt S-IR == opt L-IR == physical x86-64 machine eval`) + dedicated 3-way regression tests for `crosses_div` & `Rem` exhaustive `Switch`, `PathFacts` `Shr` BCE & `Ordering::Cmp`, and constant-join `Ordering` loop coalescing.
