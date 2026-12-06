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
   tiered register allocation, and ELF-ready bytes (`kfrc_body::EncodedFunction`).

## 2. Issue #24 Checklist Absorption Map

| Issue #24 Item | Status in `crates/kfrc-cfg` | Implementation |
|---|---|---|
| **P0.1** Turboshaft flat CFG-SSA + Block Args + Double-Buffered Fused Reducer | Implemented | [`ir.rs`](../../../crates/kfrc-cfg/src/ir.rs), [`opt/forward.rs`](../../../crates/kfrc-cfg/src/opt/forward.rs) |
| **P0.2** Value-first S-IR + Borrowck `AliasDomain` + Flow-Sensitive Escape Bitset + side-column `ValueFact` | Implemented | [`alias.rs`](../../../crates/kfrc-cfg/src/alias.rs), [`build.rs`](../../../crates/kfrc-cfg/src/build.rs) |
| **P0.3** On-the-fly Partial-Evaluation Inlining (dead callee arms never allocated) | Implemented | [`opt/forward.rs`](../../../crates/kfrc-cfg/src/opt/forward.rs) |
| **P0.4** Mandatory `TrackedQueryOracle` dependency closure (F14) + Semantic Summary | Implemented | [`summary.rs`](../../../crates/kfrc-cfg/src/summary.rs) |
| **P0.5** Direct light machine layer + `FuncTier` (`FastScalar` vs `HotLoop`) + Structured Differential Fuzzing | Implemented | [`codegen/`](../../../crates/kfrc-cfg/src/codegen/mod.rs), [`integration_and_fuzz.rs`](../../../crates/kfrc-cfg/tests/integration_and_fuzz.rs) |
| **P1.1** Custom Internal ABI (`InternalFast` multi-reg + `DualChannelResult` zero-copy `Result`) | Implemented | [`abi.rs`](../../../crates/kfrc-cfg/src/abi.rs), [`codegen/isel.rs`](../../../crates/kfrc-cfg/src/codegen/isel.rs) |
| **P1.2** Shape Polymorphism (`ShapeKey` layout-equivalent code sharing + Safe ICF) | Implemented | [`summary.rs`](../../../crates/kfrc-cfg/src/summary.rs), [`lib.rs`](../../../crates/kfrc-cfg/src/lib.rs) |
| **P1.3** Unified Combined Optimistic Lattice (SCCP + Range + KnownBits + Enum Variant Mask in 1 sparse fixpoint) | Implemented | [`opt/lattice.rs`](../../../crates/kfrc-cfg/src/opt/lattice.rs) |
| **P1.4** Hot-Loop-Only Beyond-O3 Quartet (Semantic BCE, Alias-Domain LICM, Guardless SIMD Proof, Heap-to-Stack + Perceus In-Place Reuse) | Implemented | [`opt/loops.rs`](../../../crates/kfrc-cfg/src/opt/loops.rs) |
| **P1.5** Tiered RegAlloc (Fast Linear Scan + Loop-Weighted Constant Rematerialization) + Cold-Path Reordering + Cold TailMerge + Function-Level `CodeCache` | Implemented | [`codegen/regalloc.rs`](../../../crates/kfrc-cfg/src/codegen/regalloc.rs), [`codegen/encode.rs`](../../../crates/kfrc-cfg/src/codegen/encode.rs) |

### Explicit Restraint (Issue #24 Section III)
- **No global Sea of Nodes**
- **No early `aegraph`** (double-buffered fused reducer + combined optimistic lattice covers algebraic/range/bit/variant rewrites cleanly)
- **No custom linker** (emits standard relocatable ELF via `kfrc-object`, compatible with `lld`/`mold`/`wild`)
- **No generic Machine Outliner** (rely on `ShapeKey` dedup + cold tailmerge + Safe ICF)

## 3. Enabling in `rustc_codegen_kfrc`

```sh
KFRC_BACKEND=cfg ./target/release/kfrc native examples/native_main.rs -o native-main
```

`KFRC_BACKEND` defaults to `son`, keeping the existing production pipeline completely untouched
while enabling direct A/B differential validation and benchmarking.

## 4. Initial Measured Baseline (`cargo test -p kfrc-cfg --release`)

On the identical `bench_sum_loop` `kfrc_body::Body` (200 cold compiles, `--release` on Apple Silicon):

| Pipeline | Cold Compile Time | Final IR Size | `.text` Size | Correctness (`n = 0,1,10,50,100`) |
|---|---:|---:|---:|---|
| `kfrc-son` + `kfrc-x86` | `61.0 µs/fn` | 21 nodes | 44 B | exact (`n^2`) |
| **`kfrc-cfg` (this PR)** | **`13.1 µs/fn` (`4.66×` faster)** | **10 insts** | 63 B (rel32 jumps; rel8 relaxation next) | exact (`n^2`) |

Additional verified gates in `crates/kfrc-cfg/tests/integration_and_fuzz.rs`:
- **Structured differential fuzzer**: 100 generated CFG-SSA programs × 3 input triples = **300/300 3-way checks** (`unopt S-IR == opt L-IR == physical x86-64 machine eval`) + 100 valid ELF `.o` objects.
- **Shape Polymorphism & F14 `CodeCache`**: 10 identical-shape monomorphizations deduplicated to 1 compilation (9 dedup/cache hits), warm rebuild 10/10 hits.
- **Hot-Loop Beyond-O3 Quartet**: Semantic BCE (`4 → 0` runtime bounds checks), Alias-Domain LICM, Guardless SIMD disjointness proof, Ownership Heap-to-Stack Elision + Perceus in-place reuse (`2 → 0` runtime heap allocations).
- **Soundness**: Flow-sensitive cold-path escape prevents unsound store→load forwarding across join blocks (F46).

