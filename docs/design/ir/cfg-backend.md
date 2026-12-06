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

| Crate | LLVM -O3 (wall / `.text`) | kfrc-son + Cranelift (wall / backend / `.text`) | **kfrc-cfg** (wall / backend / `build+opt+cg` / `.text`) | CFG / LLVM (wall / `.text`) |
|---|---:|---:|---:|---:|
| `semver` | 243.1 ms / 18,131 B | 183.1 ms / 64.1 ms / 22,893 B | **115.2 ms / 19.0 ms / 5.6 ms / 26,568 B** | **0.47×** / 1.47× |
| `base64` | 129.5 ms / 5,115 B | 112.5 ms / 21.0 ms / 6,243 B | **114.1 ms / 12.6 ms / 4.8 ms / 9,698 B** | **0.88×** / 1.90× |
| `unicode-segmentation` | 294.5 ms / 8,400 B | 211.7 ms / 39.6 ms / 12,649 B | **173.3 ms / 10.6 ms / 3.5 ms / 17,597 B** | **0.59×** / 2.09× |
| `unicode-width` | 59.6 ms / 433 B | 55.3 ms / 7.6 ms / 709 B | **56.9 ms / 4.0 ms / 0.6 ms / 1,218 B** | **0.96×** / 2.81× |
| `unicode-ident` | 40.9 ms / 218 B | FAIL (`u128` unsupported) | **39.5 ms / 4.8 ms / 1.0 ms / 544 B** | **0.96×** / 2.50× |
| `unicode-xid` | 42.0 ms / 387 B | 38.6 ms / 6.3 ms / 362 B | **36.3 ms / 4.0 ms / 0.7 ms / 998 B** | **0.86×** / 2.58× |
| `byteorder` | 95.8 ms / 52 B | 102.2 ms / 4.7 ms / 60 B | **89.6 ms / 3.8 ms / 0.2 ms / 102 B** | **0.94×** / 1.96× |
| `fnv` | 25.4 ms / 0 B | 25.3 ms / 0.6 ms / 0 B | **25.0 ms / 0.5 ms / 0.0 ms / 0 B** | **0.98×** / — |
| `either` | 67.2 ms / 0 B | 65.7 ms / 0.7 ms / 0 B | **65.6 ms / 0.4 ms / 0.0 ms / 0 B** | **0.98×** / — |
| `log` | 85.0 ms / 2,127 B | 77.2 ms / 11.3 ms / 2,734 B | **74.3 ms / 7.4 ms / 1.7 ms / 3,953 B** | **0.87×** / 1.86× |
| `once_cell` | 89.4 ms / 635 B | 90.2 ms / 14.9 ms / 1,398 B | **85.6 ms / 7.7 ms / 1.4 ms / 2,155 B** | **0.96×** / 3.39× |
| `smallvec` | 90.4 ms / 298 B | 82.8 ms / 4.9 ms / 365 B | **75.6 ms / 4.2 ms / 0.8 ms / 294 B** | **0.84×** / **0.99×** |
| **TOTAL (12/12)** | **1,262.9 ms / 35,796 B** | **11/12 passed (1,044.7 ms / 47,413 B)** | **951.0 ms / 63,127 B** | **0.75× wall** / 1.76× text |

Key takeaways:
- **12/12 real crates compile cleanly through `kfrc-cfg`** (including `unicode-ident`, where `kfrc-son` fails).
- **End-to-end compile speed**: `0.75×` LLVM -O3 overall, reaching **`0.47×` LLVM (2.11× faster end-to-end!)** on `semver` and **`0.59×` LLVM** on `unicode-segmentation`.
- **Pure backend (`build + opt + codegen`)**: `5.6 ms` on `semver` vs `kfrc-son`'s `38.8 ms` (`cgscc + emit`) — **~7× faster pure backend than SoN+Cranelift**!
- **Code size**: Dropped from `94.5 KB → 63.1 KB` (`-33%`) across 3 iterations, with `smallvec` (`294 B` vs LLVM `298 B`) and `unicode_width::is_transparent_zero_width` (`419 B` vs LLVM `433 B`) already beating LLVM -O3.

### Unit, Fuzz & Micro-Benchmark Verification (`cargo test -p kfrc-cfg --release`)
- **10/10 passed, 0 warnings**
- **Structured differential fuzzer**: 100 generated CFG-SSA programs × 3 input triples = **300/300 3-way checks** (`unopt S-IR == opt L-IR == physical x86-64 machine eval`) + 100 valid ELF `.o` objects.
- **Head-to-head micro-benchmark (`bench_sum_loop`, 200 cold compiles)**: `12.8 µs/fn` (`kfrc-cfg`) vs `66.5 µs/fn` (`kfrc-son+x86`) = **5.19× faster**.
