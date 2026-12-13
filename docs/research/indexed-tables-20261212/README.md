# Indexed table copies on Linux x86-64

Compared with b948f06, 94e7b5d reduced the 15-driver geometric mean
by 0.82% in cycles and 0.95% in wall time. The gain was concentrated in
itoa. Of 31 workloads, 26 had byte-identical executables. The others were
itoa, ryu and three regex-syntax workloads. The latter four showed no clear
cycle change.

|Workload|Baseline / LLVM cycles|Candidate / LLVM cycles|Paired cycle change (95% interval)|Paired wall change (95% interval)|
|---|---:|---:|---:|---:|
|Primary, 15 drivers|1.262×|1.246×|−0.82% [−2.05, −0.31]|−0.95% [−1.51, −0.35]|
|itoa|1.346×|1.176×|−13.01% [−15.20, −10.35]|−11.51% [−13.77, −9.99]|
|Five-library suite|1.496×|1.500×|−0.005% [−0.81, +0.56]|−0.17% [−1.52, +0.24]|

A separate 48-pair itoa repeat measured −12.40% cycles [−12.49, −12.30],
−10.39% wall time [−10.65, −9.82] and −11.83% retired instructions.
Top20 executable sections shrank by 189 bytes to 1,098,412. Five paired
compilations per crate gave −0.04% [−3.43, +2.50] in compile time.
[Measurements and fingerprints](measurements.json).

## Why it changes the loop

The crate owns the definition of a named static. The function that reads it
used to see only a symbol after the slice helpers were inlined. The lowering
step now shares the bytes of referenced local, read-only, non-TLS tables
without relocations with the function being optimized. The shared inlining
source and the identity of the static are preserved. Set
`KFRC_OPT_DISABLE=static_table` to disable that part independently.

For adjacent copies, `IndexAddr` computes addresses modulo 2^64. Splitting
off a small constant from an address-width addition is valid even without
a range for the induction variable. The same rewrite is invalid for a
narrower wrapping add. The merge still requires independent memory
accesses; a pinned load closes the window. The x86 selector absorbs a
single-use scale only if the resulting scale fits 1, 2, 4 or 8.

In `<u64 as itoa::Unsigned>::fmt`, the loop used two shifts and four
byte load/store pairs to copy four digits. The new loop uses two word
load/store pairs with scale 2. The library's executable sections went from
2,060 to 1,870 bytes.

## Validation

On one Linux x86-64 AMD EPYC VM, Rust 1.94.1, CPU 2, each of the
[15 primary drivers](../../../tools/top500-bench/runtime_bench.py) and
[16 workloads across five libraries](../../../tools/llvm-parity-suite/suite.json)
ran 18 balanced triples. The three arms used the same executable path;
identical binaries used the same inode. Wall time and hardware counters
were collected separately. Ratios use medians of paired observations, then
geometric means within and across libraries. Each comparison is estimated
independently. Intervals are 95% bootstrap intervals across repeated runs
of these fixed workloads. The suite informed development.

The 15 driver outputs, 1,403 corpus lines and 16 other checksums matched
the LLVM reference. All 495 workspace and 11 backend tests passed.
The [native oracle](../../../tests/indexed_tables/oracle.rs) checks 800,264
integer conversions per arm against Rust formatting and compares 43,264
header parsing outcomes, including errors. Run it with the built libraries:

```bash
bash tests/indexed_tables/run.sh "$llvm_itoa" "$llvm_httparse" "$kfrc_itoa" "$kfrc_httparse"
```

An experiment branching directly on boolean table loads saved instructions
in httparse but did not improve repeat wall time. It is excluded.
