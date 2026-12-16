# rustc_codegen_kfrc

rustc 1.94.1 codegen backend driving `kfrc-cfg`: rustc runs its front end and
mono-item collection, this crate converts each mono item's MIR into a
`kfrc-body` Typed Body, optimizes and lowers it directly to native x86-64
machine code via `kfrc-cfg`, and hands ELF relocatable objects emitted by
`kfrc-object` back to rustc's linker.

## Pipeline

```text
rustc MIR → kfrc_body::Body → kfrc-cfg (flat RPO CFG-SSA + fused opt + direct x86-64)
  → live-relocation dead internal function pruning → kfrc-object (ELF)
```

- `KFRC_OPTIMIZE=0` disables optimization; `KFRC_INLINE=0` disables inlining.
- `KFRC_CODEGEN_THREADS=N` sets the worker thread limit (`1` for serial execution).
  Under Cargo, executable-only builds can raise the default limit based on
  idle jobserver slots when parallel work begins. This can increase peak
  memory use; set a lower limit to bound per-crate parallelism.
- `KFRC_DUMP_BODY=1` dumps converted `kfrc-body` Typed Bodies.
- `KFRC_PHASE_TIMINGS=1` prints per-crate compile phase timings.
- `KFRC_GAP_SURVEY=/absolute/report/directory` runs an opt-in per-item capability
  survey writing `<crate>-<pid>.jsonl` without emitting object files.

8/16/32/64-bit integer and thin-pointer atomic operations, fences, volatile
load/store/copy, and PCLMULQDQ helpers are emitted directly as native x86-64
runtime stubs via `kfrc_cfg::runtime` when referenced.

## Building

This crate links `rustc_private`, so it is outside the root workspace and pinned
to rustc 1.94.1 with `rustc-dev` (`rust-toolchain.toml`). Code generation
targets `x86_64-unknown-linux-gnu` with `-Cpanic=abort`.

```sh
cd crates/rustc_codegen_kfrc
RUSTC_BOOTSTRAP=1 cargo build
RUSTC_BOOTSTRAP=1 rustc +1.94.1 --crate-type rlib -Cpanic=abort -Coverflow-checks=off \
    -Zmir-opt-level=0 -Zcodegen-backend=$PWD/target/debug/librustc_codegen_kfrc.so lib.rs
```

The MIR converter lives under `src/convert.rs` and `src/convert/`; optimization
and x86-64 code generation belong to `kfrc-cfg`.
