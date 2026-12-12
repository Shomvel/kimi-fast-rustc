# Short slice dispatch and wide register returns on x86-64

Compared with 29f1c7b, 591a4a7 reduced cycles by **22.67%** and retired
instructions by **25.46%** in humantime duration parsing. The five-library
regression set used 1.55% fewer cycles and 1.39% less wall time. The gains
were concentrated in duration parsing. All 15 primary drivers and nine of the
16 regression workloads had byte-identical executables. Differences on those
identical programs are measurement noise. Changes in regex-syntax HIR and AST
were inconclusive.

| Workload | Baseline / LLVM cycles | Candidate / LLVM cycles | Paired cycles (95% interval) | Paired wall (95% interval) |
|---|---:|---:|---:|---:|
| humantime:dur-parse | 4.049× | 3.118× | −22.67% [−23.10, −22.32] | −22.64% [−23.39, −19.88] |
| regex-syntax:hir | 2.047× | 2.017× | −1.49% [−3.48, +1.33] | −0.53% [−1.79, +0.65] |
| Five libraries | 1.525× | 1.499× | −1.55% [−2.31, −0.95] | −1.39% [−1.99, −0.83] |
| Primary, 15 drivers | 1.250× | 1.248× | −0.14% [−0.51, +0.07] | +0.25% [−0.36, +0.99] |

A separate 48-pair repeat measured −22.71% cycles [−22.83, −22.59] and
−19.72% wall time [−20.95, −18.77] in duration parsing. The HIR repeat
measured −0.79% cycles [−2.07, +0.86]. Top20 executable sections shrank
by 3,215 bytes (0.29%). Across five paired builds per crate the compile
time estimate was +1.52% [−0.52, +4.77], inconclusive. See the
[measurements and fingerprints](measurements.json).

## Why duration parsing changed

Before this change, the unit matcher in humantime 2.4.0 still had 24 calls
to string equality. A 191 µs timer sample of the baseline attributed 11.80%
of 53,122 PCs to that helper and 9.69% to the matcher itself. The profiling
runs were separate from timing. The changes use IR and ABI properties only.

* Give a small, repeatedly called boolean comparison helper with a short
  constant-length slice a bounded inlining allowance after all normal safety
  checks. The late equality reducer still requires a readonly runtime comparison,
  a proven length and zero-only observations. Read literal words directly from
  local immutable, relocation-free data. All input reads stay within the span.
* Turn a chain of length guards on the same slice into a switch. Each length
  keeps its original order, including already scalarized single-byte tests.
  Only the construction of literals and guards moves to the entry; no loads
  move there. Stop at side effects, external entries or edge arguments.
  The 40 alternatives now use one dispatch for 1–7 bytes. The matcher has
  no calls and shrank from 1,778 to 944 bytes (including its jump table).
* When the caller stores a wide register result and immediately copies the
  complete value, let the caller store the registers directly to the final
  slot. The temporary must have no other uses. Traditional SysV indirect
  returns are excluded because the callee can see the destination address.
  This removes three 16-byte load/store pairs between the calls to
  `add_current` and `Try::branch`.

In a 12-triple exploratory comparison, adding the register-return change to
the string changes reduced duration parse cycles by another 1.57% (95% interval
−2.32% to −0.32%) and instructions by 0.94%. The wall interval included zero.
The final version adds conservative guards and keeps the dynamic comparison
fallback capped at 16 sites. Use `KFRC_OPT_DISABLE=wide_return_copy` for
the copy change or `KFRC_OPT_DISABLE=length_dispatch` for the dispatch and
inlining allowance. The latter keeps literal folding enabled.

## What remains

The duration parser still calls checked arithmetic and large Result helpers
out of line. In regex-syntax HIR, profile samples were spread over the parser,
visitors and allocator. For example, the linked KFRC `ParserI::char` still
sets up a two-word iterator on the stack and calls `next_code_point`; the
LLVM version returns directly on ASCII. This is a candidate for investigation,
not a measured speedup.

## Reproduction and scope

Linux x86-64 AMD EPYC, Rust 1.94.1, LLVM 21.1.8. The baseline is the preceding
[table optimization](../indexed-tables-20261212/README.md) at 29f1c7b.
The patch tested here is `git diff --binary 29f1c7b 591a4a7`, SHA-256
`e10d07df4e401c5ddbea51aaec876d06b3b5dfc4148a9e68456255e82b88990d`.
The two rounds ran on different VMs. No absolute times or LLVM ratios
are combined across them.

One pinned CPU, 18 balanced triples per workload, stock LLVM as the third
arm. The [primary drivers](../../../tools/top500-bench/runtime_bench.py)
and libraries use the tested backend. In the [five-library suite](../../../tools/llvm-parity-suite/suite.json)
only the library backend changes. The workloads informed development.
Wall time and hardware counters were collected separately. Summaries are
medians of paired ratios, aggregated geometrically within each library,
then across libraries. Each pairwise comparison is estimated independently.
Intervals are 95% bootstrap intervals over repeated runs of these fixed inputs.

All 497 workspace and 11 backend tests, 29 architecture checks, 15 primary
checksums, 1,403 corpus lines and 16 regression checksums passed. The existing
short comparison oracle verified 162,162 pairs per backend. The new Linux
[duration oracle](../../../tests/duration_parser/oracle.rs) compared 10,096
outputs including unknown units, overflow, fractions and strings ending at a
guard page. Top500 compatibility was not replayed.

```bash
bash tests/duration_parser/run.sh "$llvm_humantime_rlib" "$kfrc_humantime_rlib"
bash crates/rustc_codegen_kfrc/tests/short-byte-equality/run.sh "$backend" "$fresh_directory"
```
