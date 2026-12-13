# Inline hot local updates and prune impossible reference reads

Relative to 6bae0ee, 76b9462 reduces five-library wall time by 0.77%.
The 15 primary programs are flat overall. On this VM, regex AST falls
from 2.243× to 2.172× stock LLVM wall time. HIR still costs 2.291×
LLVM. The 48-pair repeats confirm improvements in both, as well as two
regressions: duration formatting and the primary semver program.

| Workload | Base / LLVM wall | Candidate / LLVM wall | Paired wall (95% interval) | Paired cycles (95% interval) |
|---|---:|---:|---:|---:|
| humantime:dur-format | 1.039× | 1.072× | +2.39% [+1.60, +3.20] | +2.95% [+2.31, +3.12] |
| humantime:dur-parse | 2.139× | 2.023× | −5.37% [−5.62, −5.17] | −4.68% [−5.44, −4.31] |
| regex-syntax:ast | 2.243× | 2.172× | −3.39% [−5.46, −1.58] | −2.34% [−4.23, −1.58] |
| regex-syntax:hir | 2.334× | 2.291× | −1.86% [−3.05, +0.21] | −2.00% [−2.76, −0.30] |
| regex-syntax:unicode | 2.166× | 2.154× | −0.58% [−1.13, −0.26] | −0.45% [−0.82, +0.51] |
| semver:req | 2.032× | 2.030× | −0.60% [−1.10, −0.20] | +0.84% [−0.55, +1.77] |
| unicode-segmentation:graphemes-rev | 1.401× | 1.383× | −1.54% [−1.86, −1.28] | −1.72% [−1.81, −1.43] |
| semver | 1.517× | 1.519× | +0.03% [−2.85, +0.89] | +1.56% [+1.36, +2.21] |
| unicode-segmentation | 1.516× | 1.494× | −1.55% [−2.03, −0.87] | −1.32% [−1.83, −1.17] |
| Five libraries | 1.463× | 1.454× | −0.77% [−0.94, −0.56] | −0.51% [−0.67, −0.31] |
| Primary, 15 drivers | 1.194× | 1.194× | 0.00% [−0.32, +0.16] | +0.03% [−0.11, +0.19] |

## Separate 48-pair repeats

| Workload | Paired wall (95% interval) | Paired cycles (95% interval) | Instructions |
|---|---:|---:|---:|
| humantime:dur-parse | −2.09% [−3.27, −1.62] | −2.96% [−4.83, −1.90] | +0.154% |
| regex-syntax:hir | −1.11% [−1.91, −0.38] | −1.92% [−2.97, −0.18] | −2.381% |
| unicode-segmentation:graphemes-rev | −2.43% [−2.71, −1.76] | −1.70% [−1.92, −1.48] | −2.614% |
| semver | +1.37% [+0.69, +1.90] | +1.63% [+0.87, +1.87] | 0.000% |
| serde_json | +0.08% [−0.51, +0.37] | −0.31% [−0.55, +0.06] | 0.000% |
| shlex | +0.13% [−0.32, +1.31] | +0.38% [−0.14, +0.90] | 0.000% |
| unicode-segmentation | −1.88% [−2.46, −0.66] | −1.97% [−2.24, −1.60] | −2.279% |
| semver:req | +0.29% [−0.53, +0.74] | −0.50% [−0.97, +0.14] | 0.000% |
| regex-syntax:ast | −4.40% [−4.93, −3.03] | −3.01% [−6.08, −1.56] | −4.940% |
| regex-syntax:unicode | −0.51% [−1.61, +0.18] | −1.05% [−1.25, −0.76] | −0.473% |
| unicode-segmentation:graphemes-mixed | −0.16% [−0.65, +0.15] | +0.05% [−0.11, +0.24] | 0.000% |
| humantime:dur-format | +2.77% [+2.22, +3.16] | +2.58% [+0.92, +3.77] | 0.000% |

The linked duration formatter remains 878 bytes. Its start moved from
0x1c570 to 0x1c4b0, and the 229-instruction sequence matches when
ignoring addresses and immediate values. The cause of its regression
is unresolved. The primary semver regression is distinct from the
five-library requirements test. Fifteen workloads in the triples ran
identical baseline and candidate executables. Top20 executable sections
shrank 0.91% (1,079,353 to 1,069,562 bytes); five paired builds per
crate gave an inconclusive +1.59% [−1.34, +3.15] compile time change.

## Why inline and then simplify

In the prior round's separate PC samples, the AST parser's character
reader and a UTF-8 decoder accounted for 5.36% and 4.82% of samples.
These are process sample fractions, not measured speedups. More than
half of the samples were outside the attributed symbols. Inspecting
the code showed a temporary iterator on the stack and a call in the
common single-byte path.

The [inliner](../../../crates/kfrc-cfg-opt/src/policy/inline.rs) credits
additional potential store-to-load savings for a hot caller passing a
local to a callee that does not capture it. The callee must write memory,
add no local slots or loops, and have no general calls. This is a cost
estimate; memory forwarding still has to prove legality. For both
`char` and `bump`, the estimated benefit went from 70.2 to 77 against
a cost of 75. The call to `next_code_point` disappeared at both sites.
In the 18-triple inlining-only pilot, AST wall time fell 2.45% and
retired instructions fell 5.20%.

Inlining exposed a second pattern:

```text
some: goto join(Some(p))
none: goto join(0)
join(arg):
    reference = variant_payload.1[0] arg
    byte = load.+0 reference
```

The [S-IR simplifier](../../../crates/kfrc-cfg-opt/src/forward/cfg_simplify.rs)
checks that zero encodes a niche, the selected variant is untagged,
and the first two instructions immediately project and read a thin
reference to a nonzero-sized value. No defined execution can take the
constant-zero path into this read. A normal end-of-input check that
returns without reading a payload stays intact. Three continuation
checks disappear: `char` goes from 22 to 13 blocks and 11 to 8
conditional jumps, `bump` from 39 to 30 blocks and 17 to 14 jumps.

## Experiments excluded from the patch

* Allowing other disjoint stack writes during loop forwarding eliminated
  a load but added 60 bytes in the duration parser with no clear speedup.
  Sinking a read-only join snapshot in loops then produced identical
  executables on all 31 workloads.
* Fusing a same-width signedness cast into a byte or word comparison
  removed two instructions in the character boundary check. Combined
  with inlining it cost 2.99% cycles in the primary semver screen.
  Inlining alone left that executable unchanged.
* Selecting a shorter byte test for unsigned comparisons at 128 gave
  no clear AST benefit and increased duration parsing wall time 2.02%
  in an 18-triple comparison against the selected candidate.

## Validation

All arms ran on one AMD EPYC Linux x86-64 VM, rustc 1.94.1 with
LLVM 21.1.8. For each of 31 workloads, time and hardware counters were
measured separately on a pinned CPU, using 18 triples with each of the
six orders occurring three times. Ratios are independently estimated
paired medians. Suite results use geometric means, first within each
library, then across libraries. Intervals are 95% bootstrap estimates
over runs. These workloads informed development. Compare arms within
this round, not absolute times or ratios across VMs.

510 workspace tests, 11 backend tests, 29 architecture checks and six
native differential checks passed. The guard-page oracle includes
10,411 duration and 9,823 timestamp cases. An extra 4,096 inputs checked a cursor with two alternative updates. The 15 primary
outputs, 1,403 corpus lines and 16 other workload checksums matched
LLVM. Top500 compatibility was not replayed. See [measurements](measurements.json)
for all 31 comparisons, compiler and executable hashes. SHA-256 of
`git diff --binary dfd0cbb 76b9462`:
`e53e7cc9cf2cff85618b302f30842ea33ccaf8adb7e2097220787bb738e3c3e0`.
