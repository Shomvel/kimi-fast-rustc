# kfrc patches to regalloc2 0.15.2

This directory is the crates.io release `regalloc2 0.15.2` (Apache-2.0 WITH LLVM-exception, see
`LICENSE`) with the local changes recorded below. `Cargo.toml` of the workspace
and of `crates/rustc_codegen_kfrc` select this copy through `[patch.crates-io]`.

| # | File | Change |
|---|---|---|
| 1 | `src/ion/process.rs` | Peel a bundle's sole leading fixed def outside the per-spillset split budget (`6e20cef`). |
| 2 | `src/ion/process.rs` | Restrict the leading fixed-def peel to values used in a deeper loop (`94a03f1`). |
| 3 | `src/ion/process.rs` | When a spillset reaches `MAX_SPLITS_PER_SPILLSET`, cut the bundle at the next loop-depth boundary (`kfrc_loop_boundary`, `counted = false`) before falling back to minimal per-use bundles (`fee6cbd`). |
| 4 | `src/ion/process.rs` | Guard `cached_fixed()` split-point advancement with `counted`, so uncounted loop-boundary cuts cannot advance past the loop boundary while bypassing the split budget. |
