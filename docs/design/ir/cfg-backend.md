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

# Run the 12-crate real-world benchmark harness (LLVM -O3 vs kfrc-son vs kfrc-cfg):
python3 tools/cfg-10crate-bench/run.py \
  --backend "$PWD/crates/rustc_codegen_kfrc/target/release/librustc_codegen_kfrc.dylib" \
  --runs 3
```

## 4. Measured Results Across 12 Real Production Crates

All 12 crates compiled with Rust 1.94.1 targeting `x86_64-unknown-linux-gnu` (`-Copt-level=3 -Cpanic=abort -Ccodegen-units=16 -Zmir-opt-level=0`, median of 3 runs, 12 threads):

| Crate | LLVM -O3 (wall / `.text`) | kfrc-son + Cranelift (wall / backend / `.text`) | **kfrc-cfg** (wall / backend / `opt+cg` / `.text`) | CFG / LLVM (wall / `.text`) |
|---|---:|---:|---:|---:|
| `semver` | 187.2 ms / 18,131 B | 156.7 ms / 61.9 ms / 22,893 B | **116.0 ms / 20.2 ms / 2.3 ms / 24,422 B** | **0.62×** / **1.35×** |
| `base64` | 138.7 ms / 5,115 B | 115.8 ms / 19.1 ms / 6,243 B | **104.4 ms / 12.6 ms / 2.3 ms / 10,502 B** | **0.75×** / 2.05× |
| `unicode-segmentation` | 251.3 ms / 8,400 B | 198.2 ms / 40.2 ms / 12,649 B | **169.8 ms / 10.2 ms / 1.5 ms / 15,954 B** | **0.68×** / 1.90× |
| `unicode-width` | 59.7 ms / 433 B | 58.0 ms / 7.8 ms / 709 B | **54.4 ms / 4.3 ms / 0.3 ms / 1,188 B** | **0.91×** / 2.74× |
| `unicode-ident` | 39.0 ms / 218 B | FAIL (`u128` unsupported) | **36.3 ms / 3.8 ms / 0.1 ms / 480 B** | **0.93×** / 2.20× |
| `unicode-xid` | 37.0 ms / 387 B | 35.8 ms / 5.5 ms / 362 B | **33.8 ms / 3.6 ms / 0.2 ms / 947 B** | **0.91×** / 2.45× |
| `byteorder` | 84.0 ms / 52 B | 83.4 ms / 4.2 ms / 60 B | **81.6 ms / 3.6 ms / 0.1 ms / 102 B** | **0.97×** / 1.96× |
| `fnv` | 23.9 ms / 0 B | 24.5 ms / 0.7 ms / 0 B | **23.6 ms / 0.4 ms / 0.0 ms / 0 B** | **0.99×** / — |
| `either` | 65.9 ms / 0 B | 65.6 ms / 0.6 ms / 0 B | **66.7 ms / 0.5 ms / 0.0 ms / 0 B** | 1.01× / — |
| `log` | 89.2 ms / 2,127 B | 70.9 ms / 10.0 ms / 2,734 B | **67.0 ms / 6.4 ms / 0.5 ms / 3,852 B** | **0.75×** / 1.81× |
| `once_cell` | 78.8 ms / 635 B | 82.1 ms / 14.7 ms / 1,398 B | **76.8 ms / 7.1 ms / 0.4 ms / 2,101 B** | **0.98×** / 3.31× |
| `smallvec` | 82.6 ms / 298 B | 78.3 ms / 4.9 ms / 365 B | **76.3 ms / 3.8 ms / 0.2 ms / 264 B** | **0.92×** / **0.89×** |
| **TOTAL (12/12)** | **1,137.3 ms / 35,796 B** | **11/12 passed (969.5 ms / 47,413 B)** | **906.6 ms / 59,812 B** | **0.80× wall** / **1.67× text** |

Key takeaways:
- **12/12 real crates compile cleanly through `kfrc-cfg`** (surpassing `kfrc-son`'s 11/12 on `unicode-ident`).
- **Pure backend (`opt + codegen`)**: `2.3 ms` on `semver` vs `kfrc-son`'s `40.6 ms` (`cgscc + emit`, **17.6× faster**); `1.5 ms` on `unicode-segmentation` vs `28.5 ms` (**19× faster**).
- **Code size**: Dropped **`94,482 B → 59,812 B` (-37%)** across 5 optimization rounds, with `semver` at **`1.35×` LLVM** (only 6.7% above `kfrc-son+Cranelift`) and `smallvec` at **`264 B` (`0.89×` LLVM -O3 — 11% smaller than LLVM, 28% smaller than SoN!)**.

### Unit, Fuzz & Micro-Benchmark Verification (`cargo test -p kfrc-cfg --release`)
- **10/10 passed, 0 warnings**
- **Structured differential fuzzer**: 100 generated CFG-SSA programs × 3 input triples = **300/300 3-way checks** (`unopt S-IR == opt L-IR == physical x86-64 machine eval`) + 100 valid ELF `.o` objects.
- **Head-to-head micro-benchmark (`bench_sum_loop`, 200 cold compiles)**: `12.4 µs/fn` (`kfrc-cfg`, `49 B`) vs `58.5 µs/fn` (`kfrc-son+x86`, `44 B`) = **4.71× faster**.
