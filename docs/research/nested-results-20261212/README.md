# Forwarding a nested success value through a loop

With 6bae0ee, duration parsing takes 1.708× stock LLVM wall time,
down from 2.327× at 336842a. It retires 7.22% fewer instructions.
Reverse grapheme traversal also improves: −6.10% instructions and
−6.01% elapsed time. Primary performance remains flat. Regex HIR,
semver requirements and regex AST still take roughly twice LLVM time.

| Workload | Base / LLVM wall | Candidate / LLVM wall | Paired wall (95% interval) | Paired cycles (95% interval) |
|---|---:|---:|---:|---:|
| humantime:dur-parse | 2.327× | 1.708× | −26.39% [−27.46, −25.34] | −25.20% [−25.59, −25.05] |
| humantime:ts-parse | 1.731× | 1.736× | −0.14% [−0.66, +0.68] | +0.12% [−0.28, +0.71] |
| regex-syntax:hir | 1.982× | 1.962× | −1.14% [−2.26, +0.69] | −0.51% [−1.01, +0.08] |
| semver:req | 1.956× | 1.953× | −0.05% [−1.79, +1.17] | +0.33% [−0.37, +0.80] |
| unicode-segmentation:graphemes-rev | 1.364× | 1.282× | −6.01% [−7.54, −4.33] | −5.75% [−6.59, −5.19] |
| unicode-segmentation | 1.554× | 1.564× | +0.06% [−2.02, +1.23] | −0.07% [−0.84, +0.81] |
| Five libraries | 1.398× | 1.367× | −1.74% [−2.19, −1.21] | −1.85% [−2.08, −1.59] |
| Primary, 15 drivers | 1.191× | 1.196× | +0.15% [−0.42, +0.82] | −0.05% [−0.47, +0.73] |

## Separate 48-pair repeats

| Workload | Paired wall (95% interval) | Paired cycles (95% interval) | Instructions |
|---|---:|---:|---:|
| humantime:dur-parse | −23.51% [−24.43, −22.72] | −24.31% [−25.14, −23.25] | −7.221% |
| humantime:ts-parse | +0.42% [−0.23, +1.39] | +0.20% [−0.10, +0.59] | 0.000% |
| unicode-segmentation:graphemes-rev | −5.73% [−6.38, −4.47] | −7.21% [−7.74, −6.07] | −6.104% |
| semver | +0.07% [−0.76, +1.96] | +0.11% [−0.76, +0.39] | 0.000% |
| serde_json | −0.05% [−1.39, +0.90] | +0.33% [−0.09, +0.74] | 0.000% |
| percent-encoding | −0.69% [−2.63, +0.54] | −0.02% [−0.46, +0.72] | 0.000% |
| ryu | −0.10% [−1.22, +0.88] | +0.10% [−0.69, +0.80] | 0.000% |
| unicode-segmentation | −0.58% [−2.00, +0.29] | +0.34% [−0.39, +0.95] | −1.947% |
| semver:req | +0.45% [−0.39, +1.44] | −0.37% [−0.73, −0.04] | 0.000% |
| base64:encode | −1.71% [−2.27, −0.61] | +0.01% [−0.37, +0.34] | 0.000% |

For 18 workloads the baseline and candidate shared the same executable
and inode, including base64 encode. Timing differences there cannot
be attributed to the patch. Top20 executable sections shrank 99 bytes
(1,079,452 to 1,079,353). In five paired builds per crate the compile
time change was inconclusive at −3.61% [−6.27, +0.81].

## What S-IR can eliminate

A by-address `Result<Option<u64>, Error>` used to go through two
temporary places before the caller could inspect the inner tag.
The [adapter analysis](../../../crates/kfrc-cfg-opt/src/result_forward.rs)
now recognizes an aggregate success field copied through a return
local. The two arms must write the same staging slot and the join must
copy that slot to the return address. The short arm must preserve the
tag and the exact typed field at offset eight. The other arm must copy
the whole input. The caller's success load keeps its aggregate type.
Only the residual edge still needs a full transfer.

In a cyclic function each producer must start with a fresh lifetime.
There must be exactly one address per local, no unaccounted uses and
no alternate entry to either rewritten successor. The result slot
lives through the immediate reads. This rule never redirects reads of
success padding or applies checked arithmetic specialization to an
aggregate. An early trial rejected the adapter's own return local and
produced an identical executable; the tests now distinguish that local
from a caller-owned return slot.

In both calls to `parse_first_char`, disassembly changed from six
`movdqu` instructions between return and branch to a tag comparison
against the producer slot, with no vector copies. Before the loop change,
`Parser::parse` shrank from 2,968 to 2,363 bytes, its stack reservation
from 808 to 552 bytes, and its LIR from ten to four byte-copy operations.
The final function is 2,369 bytes.

## Lowering and loop changes

* After ABI lowering, a 16-byte `PackWords` or constant is an SSA
  snapshot. [Return placement](../../../crates/kfrc-cfg-opt/src/memcpyopt/return_place.rs)
  commits it after the original reads, alongside scalar and vector
  stores. This removes the producer's staging copy.
* [Loop forwarding](../../../crates/kfrc-cfg-opt/src/loops/carried_load.rs)
  carries a repeatedly written word through block arguments. It retains
  every store, including those visible through aliases or on early exit.
  The first read executes on the unconditional entry edge. Every write
  must match that address, offset and width, and removing the backedges
  to the header must leave an acyclic body. The pass rejects calls,
  pinned reads and lifetime changes. Disable it with
  `KFRC_OPT_DISABLE=carried_load`.

The separate 18-triple pilots on duration parsing measured −3.69%
wall for pair returns, −20.70% for forwarding the nested result, then
−3.36% for carrying loop reads. Each is relative to the previous change.
The end-to-end number above is measured directly. An alternative
two-LEA lowering of multiply-add replaced seven multiplications in
timestamp parsing but increased the symbol by 28 bytes with no clear
speedup. It is excluded.

## Validation

All arms ran on one AMD EPYC Linux x86-64 VM, rustc 1.94.1 with
LLVM 21.1.8. For each of 31 workloads, time and hardware counters were
measured separately on a pinned CPU, using 18 triples with each of the
six orders occurring three times. Ratios are independently estimated
paired medians. Suite results use geometric means, first within each
library, then across libraries. Intervals are 95% bootstrap estimates
over runs. These workloads informed development. Compare arms within
this round, not absolute times or ratios across VMs.

509 workspace tests, 11 backend tests, 29 architecture checks and six
native differential checks passed. The guard-page oracle includes
10,411 duration and 9,823 timestamp cases. An extra 4,096 inputs checked a cursor with two alternative updates. The 15 primary
outputs, 1,403 corpus lines and 16 other workload checksums matched
LLVM. Top500 compatibility was not replayed. See [measurements](measurements.json)
for all 31 comparisons, compiler and executable hashes. SHA-256 of
`git diff --binary 51c67bb 6bae0ee`:
`712ac26bc128ca8f29986894af7a0c855804afaff8365abc0b6787358564807c`.
