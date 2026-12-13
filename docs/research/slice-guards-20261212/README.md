# Slice guards, slice returns and small buffers

From 5748ab1 to 8959be5, semver requirement parsing retired 12.81%
fewer instructions and improved 14.07% in wall time. The five-library
suite improved 1.35%. The primary suite showed no clear change. The
remaining gap is substantial: regex-syntax HIR takes 2.28× LLVM time,
and duration parsing still takes 2.01×. The table shows all workloads
whose executable changed; the other 18 used byte-identical binaries.

| Workload | Base / LLVM wall | Candidate / LLVM wall | Paired wall (95% interval) | Paired cycles (95% interval) |
|---|---:|---:|---:|---:|
| humantime:dur-format | 1.073× | 1.020× | −4.64% [−5.68, −3.65] | −5.50% [−10.42, −3.80] |
| humantime:dur-parse | 2.026× | 2.012× | −1.47% [−3.17, +0.97] | −0.89% [−2.91, +0.06] |
| humantime:ts-format | 1.221× | 1.222× | +0.40% [−0.27, +1.91] | +0.24% [−2.83, +1.18] |
| humantime:ts-parse | 1.970× | 1.949× | −1.32% [−1.99, +0.18] | −1.42% [−2.02, −0.46] |
| regex-syntax:ast | 2.166× | 2.144× | −2.17% [−4.35, +2.12] | +0.70% [−1.41, +2.95] |
| regex-syntax:hir | 2.257× | 2.276× | +1.05% [−1.99, +3.10] | +0.35% [−1.59, +1.57] |
| regex-syntax:unicode | 2.150× | 2.156× | +0.67% [−1.46, +1.32] | +0.39% [−0.04, +0.77] |
| semver:identifier | 0.991× | 0.989× | −0.01% [−0.84, +1.27] | +0.05% [−0.11, +0.29] |
| semver:parse | 1.455× | 1.475× | −0.35% [−1.51, +1.97] | −3.27% [−3.76, −2.40] |
| semver:req | 2.008× | 1.807× | −14.07% [−15.95, −9.97] | −12.60% [−14.00, −10.23] |
| flate2 | 1.016× | 1.015× | +0.14% [−0.80, +0.33] | +0.06% [−0.28, +0.51] |
| memchr | 1.066× | 1.059× | −0.32% [−1.23, +0.55] | +0.10% [−0.23, +0.21] |
| semver | 1.485× | 1.434× | −3.69% [−4.55, −2.64] | −4.04% [−5.07, −3.27] |
| Five libraries | 1.443× | 1.429× | −1.35% [−1.72, −0.62] | −1.37% [−1.78, −0.81] |
| Primary, 15 drivers | 1.196× | 1.195× | −0.18% [−0.51, +0.19] | −0.16% [−0.55, +0.65] |

## Separate 48-pair repeats

| Workload | Paired wall (95% interval) | Paired cycles (95% interval) | Instructions |
|---|---:|---:|---:|
| humantime:dur-parse | +0.11% [−0.41, +1.09] | −0.41% [−1.14, +0.16] | 0.000% |
| regex-syntax:hir | −0.13% [−1.71, +2.31] | +1.04% [−0.04, +1.92] | −0.033% |
| humantime:ts-parse | −1.00% [−1.41, −0.26] | −1.60% [−1.96, −1.22] | −0.678% |
| semver | −3.70% [−4.22, −3.08] | −3.93% [−4.33, −3.63] | −6.609% |
| semver:parse | −3.65% [−3.93, −3.28] | −3.72% [−4.01, −3.51] | −2.068% |
| semver:req | −10.35% [−11.14, −9.49] | −11.31% [−13.13, −10.56] | −12.811% |
| semver:identifier | −0.08% [−0.33, +0.31] | +0.15% [−0.003, +0.30] | 0.000% |
| regex-syntax:ast | −0.17% [−1.38, +0.56] | +0.52% [−0.96, +1.22] | −0.022% |
| humantime:dur-format | −4.34% [−4.82, −3.33] | −1.31% [−3.57, +0.64] | +0.001% |

The repeat confirms the requirement parsing gain, at a smaller 10.35%,
and finds a clearer improvement for version parsing. Duration formatting
improved in wall time but the repeat could not resolve the cycle change
and instruction count was virtually flat. Neither the AST nor HIR cycle
interval excludes zero. Across Top20 the executable sections fell from
1,069,562 to 1,069,098 bytes (−464 bytes). Five paired compile runs
showed no clear change (−2.05%, interval −4.32% to +1.91%).

## What changed

* In S-IR, a failed length test and a failed character comparison
  can both feed the next prefix test. The length predicate has opposite
  values on those two edges. [Guard threading](../../../crates/kfrc-cfg-opt/src/forward/repeated_guard.rs)
  follows a short chain of unique predecessors and redirects an incoming
  edge only when it proves the value of the same SSA condition. It skips
  only empty parameterless guards, copies the selected edge arguments,
  and stops at a new dynamic definition or feature boundary.
* A constructed untagged variant cannot equal a zero word when the
  recorded full-word niche reserves zero for a different variant. This
  folds raw equality tests without assuming anything about source
  discriminant numbers. In semver's `op`, five copies of the length
  test become one, and seven null checks disappear. The S-IR drops
  from 61 to 47 blocks; conditional jumps fall from 42 to 31.
* In [ABI return forwarding](../../../crates/kfrc-cfg-opt/src/memcpyopt/return_place.rs),
  an incoming by-value pair is a snapshot. The fallback arm returns
  its original slice, while seven other arms construct new pairs.
  All eight now write the tag and pair directly to the caller. This
  removes the final 24-byte copy. Indirect arguments stay excluded.
  Together with the guard changes this shrinks `op` from 788 to 694 bytes.
* [Memory forwarding](../../../crates/kfrc-cfg-opt/src/forward/path_mem.rs)
  recognizes the data word of a constructed slice through compatible
  slice views. A delimiter written to a local buffer can reach a later
  comparison as a literal. The ordinary overlap and clobber checks
  still apply. S-IR loads fall from 45 to 37 in `comparator` and from
  39 to 34 in `version_req`. Their linked sizes fall from 2,195 to
  1,982 bytes and from 1,383 to 1,203 bytes respectively.
* The [inlining policy](../../../crates/kfrc-cfg-opt/src/policy/inline.rs)
  gives a bounded store credit to a hot producer returning a mutable
  slice when its caller supplies small fixed-size scratch. Inlining
  exposes dead writes and the output length bound. The generic
  `trim_start_matches::<char>` retains the runtime character argument,
  loses both calls and shrinks from 379 to 299 bytes.

## Why we excluded other changes

The candidate is w10 (w1–3 plus the small-buffer inlining change from
w5). Each pilot used 18 balanced triples. On `semver:req`, the guard
changes (w1/base) reduced wall time 1.89%, pair forwarding (w2/w1)
was inconclusive, and slice forwarding (w3/w2) saved 6.05%. The
inlining change (w5/w4) saved 10.73% on a different combination.
These effects are not additive.

Converting integer differences tested against zero into direct compares
(w4/w3) shortened two functions but changed allocation in a third.
The identifier loop acquired an extra jump and slowed by 30.25%.
Threading the payload through a shared fallback (w6) removed a test and
16.36% of identifier instructions versus base, but cycles rose 23.10%.
Collapsing same-destination switches (w7/w6) regressed requirement
parsing 1.98%. Prioritizing the loop body over split exit copies after
register allocation (w9/w6) regressed identifier time 29.32%. None of
these four changes is in the selected compiler.

## Validation

All arms ran on one AMD EPYC Linux x86-64 VM, rustc 1.94.1 with
LLVM 21.1.8. For each of 31 workloads, time and hardware counters were
measured separately on a pinned CPU, using 18 triples with each of the
six orders occurring three times. Ratios are independently estimated
paired medians. Suite results use geometric means, first within each
library, then across libraries. Intervals are 95% bootstrap estimates
over runs. These workloads informed development. Compare arms within
this round, not absolute times or ratios across VMs.

513 workspace tests, 11 backend tests, 29 architecture checks and six
native differential checks passed. The guard-page oracle includes
10,411 duration and 9,823 timestamp cases. The [semver guard-page
oracle](../../../tests/semver_guard/oracle.rs) puts the last input byte
immediately before an inaccessible page. Compile the caller with stock
`rustc --edition 2021 -O tests/semver_guard/oracle.rs --extern semver=PATH`
for each semver 1.0.28 rlib (base, candidate, LLVM). The three outputs
matched byte-for-byte (6,431 lines, SHA-256
`4c9a33adf4defca4aa13dd2a06c338a0675896f866a9e42a2c0fb58edbd860e7`).
The 15 primary
outputs, 1,403 corpus lines and 16 other workload checksums matched
LLVM. Top500 compatibility was not replayed. See [measurements](measurements.json)
for all 31 comparisons, compiler and executable hashes. SHA-256 of
`git diff --binary 5748ab1 8959be5 -- crates`:
`a74de9116ff01f0fa9619f0fed64b82b1804505fb396576bd27a5f52374e07db`.
