# kimi-fast-rustc

`kfrc` is an experimental Rust compiler backend. The pinned rustc 1.94.1 frontend
provides typed MIR; the backend retains Rust aggregate, variant, pointer and
memory semantics in a flat CFG-SSA IR (`kfrc-cfg`), then lowers directly to
x86-64 SysV machine code and ELF objects (`kfrc-object`).
`kfrc-cfg` is the sole production pipeline. There is no function-level LLVM fallback.
Architecture design and measured results are recorded in
[CFG Backend Design](docs/design/ir/cfg-backend.md) and [docs/](docs/README.md).
Passing correctness tests does not establish LLVM performance parity.

## Build and run

The backend requires Linux x86-64 and rustc 1.94.1 with `rustc-dev`:

```sh
cargo build --release
cd crates/rustc_codegen_kfrc
RUSTC_BOOTSTRAP=1 cargo build
cd ../..
export KFRC_CODEGEN_BACKEND="$PWD/crates/rustc_codegen_kfrc/target/debug/librustc_codegen_kfrc.so"
./target/release/kfrc native examples/native_main.rs -o native-main
./native-main
```

`kfrc native` invokes `rustup run 1.94.1 rustc` with the semantic backend,
`panic=abort` and MIR optimization disabled. `KFRC_RUSTC` can select an explicit
matching rustc binary. Other arguments use rustc syntax, for example
`--crate-type rlib --crate-name example -Copt-level=3`.
`KFRC_OPTIMIZE=0` disables graph optimization; `KFRC_INLINE=0` disables inlining.

The old handwritten subset frontend and `.kfr` execution entry have been removed;
examples now have ordinary Rust `main` functions. `native-batch` is no longer an
entry to a second compiler IR.

## Implementation

```text
rustc concrete MIR → Typed Body (`kfrc-body`) → flat RPO CFG-SSA (`kfrc-cfg`)
  → combined lattice + fused forward optimization + loop/SIMD/memcpyopt passes
  → direct x86-64 isel, regalloc & binary encoding → ELF (`kfrc-object`)
```

`crates/kfrc-body` owns frontend-neutral typed input and type facts;
`crates/kfrc-cfg-ir` owns the target-independent semantic CFG-SSA IR, verifier,
interpreter, summaries, and layout/ABI lowering; `crates/kfrc-cfg-opt` owns the
target-independent optimization pipeline; `crates/kfrc-cfg-x64` owns direct
native x86-64 instruction selection, register allocation, binary encoding, and
runtime stubs; `crates/kfrc-cfg` is the thin facade combining the three layers;
`crates/kfrc-object` writes ELF relocatable objects.
`crates/rustc_codegen_kfrc` links rustc-private APIs to drive `kfrc-cfg` as a
`-Zcodegen-backend` plugin. The separate LLVM profiling wrapper
(`crates/rustc_codegen_llvm_profile`) also links them to measure the unchanged
reference backend; it is not a kfrc code-generation fallback.

See [docs/design/ir/cfg-backend.md](docs/design/ir/cfg-backend.md) for the IR
design, optimization pipeline, and Top-500 / 20-crate benchmark results.

## Validation

```sh
cargo test --workspace
cd crates/rustc_codegen_kfrc && RUSTC_BOOTSTRAP=1 cargo test --lib
```

On Linux x86-64, run `bash scripts/verify_all.sh` from the repository root
for the workspace, backend and native fixtures. To run just the semantic
regressions used in CI, from `crates/rustc_codegen_kfrc`:

```sh
RUSTC_BOOTSTRAP=1 cargo build --lib
tests/semantic-facts/run.sh target/debug/librustc_codegen_kfrc.so "$(mktemp -d)/facts"
```

The fixture compares stock rustc, `KFRC_OPTIMIZE=0` and optimized kfrc
using a separately compiled driver. It checks raw slice metadata, memory
effects, non-returning calls, argument propagation and optional ELF imports.

The root wrapper's explicit LLVM benchmark, tuning and cache administration tools
remain for baseline experiments. Their results are not semantic-backend results.
