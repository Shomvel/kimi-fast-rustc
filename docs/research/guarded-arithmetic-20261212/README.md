# Guarded arithmetic and branch placement

Between 23bc1ed and 336842a, timestamp parsing retired 32.13% fewer
instructions and went from 2.316× to 1.718× stock LLVM elapsed time.
A loop over long semver identifiers now falls through to the next
iteration's address calculation. This workload went from 1.279× to
0.801× LLVM. The suites still trail LLVM overall, particularly duration
parsing (2.254×), regex-syntax HIR (1.970×) and semver requirements
(1.887×).

| Workload | Base / LLVM wall | Candidate / LLVM wall | Paired wall (95% interval) | Paired cycles (95% interval) |
|---|---:|---:|---:|---:|
| humantime:dur-parse | 2.268× | 2.254× | −1.08% [−3.82, −0.26] | −0.60% [−1.99, +0.34] |
| humantime:ts-parse | 2.316× | 1.718× | −24.67% [−25.63, −23.89] | −24.98% [−25.34, −24.49] |
| semver:identifier | 1.279× | 0.801× | −36.45% [−39.52, −35.73] | −33.08% [−35.19, −31.21] |
| semver:req | 1.868× | 1.887× | +0.65% [−3.23, +4.39] | +2.32% [+1.07, +3.58] |
| httparse | 1.554× | 1.461× | −5.88% [−7.93, −4.69] | −6.05% [−7.37, −5.43] |
| percent-encoding | 1.198× | 1.202× | −0.50% [−2.30, +1.53] | +1.17% [+0.75, +1.90] |
| serde_json | 1.550× | 1.504× | −3.27% [−3.97, −1.23] | −3.21% [−3.70, −2.84] |
| Five libraries | 1.444× | 1.380× | −4.17% [−4.86, −3.54] | −4.39% [−4.67, −4.14] |
| Primary, 15 drivers | 1.209× | 1.192× | −1.60% [−1.94, −1.21] | −1.95% [−2.25, −1.65] |

## Separate 48-pair repeats

| Workload | Paired wall (95% interval) | Paired cycles (95% interval) | Instructions |
|---|---:|---:|---:|
| humantime:dur-parse | −1.17% [−1.82, −0.31] | −1.24% [−1.46, −0.84] | +0.107% |
| humantime:ts-parse | −23.70% [−24.60, −22.88] | −25.20% [−25.71, −24.59] | −32.129% |
| serde_json | −2.99% [−4.58, −0.86] | −2.95% [−3.39, −2.42] | −0.275% |
| fastrand | −0.16% [−1.00, +0.64] | +0.02% [−0.10, +0.17] | −0.001% |
| percent-encoding | +1.08% [+0.32, +1.63] | +1.01% [+0.79, +1.24] | −0.163% |
| semver:req | +1.57% [+0.50, +2.61] | +2.04% [+1.02, +2.57] | −0.648% |
| semver:identifier | −33.58% [−35.41, −33.24] | −36.02% [−36.65, −35.22] | −5.174% |
| regex-syntax:ast | +0.95% [−0.80, +1.85] | +0.08% [−0.79, +1.50] | +0.051% |
| base64:encode | −0.19% [−0.74, +0.54] | +0.18% [−0.21, +0.77] | +0.007% |
| base64:short | +0.10% [−0.38, +0.55] | −0.22% [−0.33, −0.09] | +0.039% |

The two increases in cycles for percent-encoding and semver requirements
also show up in the repeat's elapsed time, despite fewer instructions.
The initial wall increases in regex-syntax AST and base64 encode/short
did not reproduce. Top20 executable sections shrank 0.57% (1,085,642
to 1,079,452 bytes). Compile time in five paired builds per crate was
inconclusive at +1.22% [−1.90, +4.22].

## Why the code changed

A small constructor stood between an `Option` join and a test of its tag:

```text
Some(value) ─┐
None ────────┴─ join(arg):
                    error = make_variant.1()
                    if discriminant(arg): use(payload(arg))
                    else: return Err(error)
```

The error literal has no operands and no effects. Moving it to the
immediate dominator preserves dominance on both paths. The existing
[jump threader](../../../crates/kfrc-cfg-opt/src/forward/cfg_simplify.rs)
can then bypass the join when the incoming constructor proves the tag.
Pinned instructions and constructors with payloads remain ineligible.
This shrank the shared digit helper from 35 to 30 live instructions.
With the existing inline budget, all seven calls in
`parse_rfc3339_weak` now inline instead of just one.

* S-IR intersects the true arm of `select(x < k, x, fallback)` with
  the comparison and joins it with the fallback. Four validated digits
  give a year upper bound of 9,999 instead of 433,791,696,795. A dominating
  lower bound also proves that successive constant subtractions cannot
  wrap. The new bounds on year − 1 − 1900 and year − 1 − 1600 are
  8,098 and 8,398. They apply only to those definitions.
* For a bounded unsigned dividend, the [x86-64 selector](../../../crates/kfrc-cfg-x64/src/isel/simd.rs)
  can compute an exact quotient with a low multiply and shift. It checks
  that the product fits, the multiplier fits a positive immediate, and
  the rounding error is less than one divisor unit. All four divisions
  or remainders by 100 and 400 now use this path. For unbounded even
  divisors that would otherwise require an add correction, shift out
  the power of two before multiplying high. Remainders still subtract
  the product from the original dividend.
* After allocation, explicit edges could bypass jump-only blocks, while
  implicit fallthrough still reached them. The [branch cleanup](../../../crates/kfrc-cfg-x64/src/post_ra/post_cfg.rs)
  inverts a conditional branch over a one-jump block before pruning,
  leaving the continuation adjacent. It preserves the existing layout
  when a loop immediately tests the low word of a wide multiplication:
  the adjacent block may implement a rare retry, not the common path.

The linked timestamp parser shrank from 1,856 to 1,524 bytes, versus
1,150 for LLVM. Excluding jump-table data, static calls fell from nine
to three (one in LLVM). The remaining calls are time addition and two
panic paths. The parser still uses seven multiply-by-ten instructions
where LLVM uses pairs of scaled adds.

A separate experiment removed redundant tag selects earlier in S-IR
but did not reduce retired instructions. Another removed an implied
comparison before allocation. That changed register assignments in
fastrand's inner loop, adding moves and costing 5.32% cycles in 18
paired trials. Neither experiment is included.


Preserving only repeated comparisons in loops did not stabilize
fastrand. Excluding all deep loops restored its hot code but lost
the semver identifier gain. The narrower wide-product exception
restores the original fastrand hot loop byte for byte. The entire
executable differs. The three backend changes can be disabled via
`KFRC_OPT_DISABLE` using `split_fallthrough`, `bounded_div` and
`div_preshift`.

## Validation

All arms ran on one AMD EPYC Linux x86-64 VM, rustc 1.94.1 with
LLVM 21.1.8. For each of 31 workloads, time and hardware counters were
measured separately on a pinned CPU, using 18 triples with each of the
six orders occurring three times. Ratios are independently estimated
paired medians. Suite results use geometric means, first within each
library, then across libraries. Intervals are 95% bootstrap estimates
over runs. These workloads informed development. Compare arms within
this round, not absolute times or ratios across VMs.

506 workspace tests, 11 backend tests, 29 architecture checks and six
native differential checks passed. The guard-page oracle includes
10,096 duration and 9,823 timestamp cases. The integer oracle added
258,048 wide division checks and 10,002 guarded inputs. The 15 primary
outputs, 1,403 corpus lines and 16 other workload checksums matched
LLVM. Top500 compatibility was not replayed. See [measurements](measurements.json)
for all 31 comparisons, compiler and executable hashes. SHA-256 of
`git diff --binary 23bc1ed 336842a`:
`80da4ddb0a9d9cf156ab5a5f8f3ce8750c64bf8eb5f84f732e73e254e9307bac`.
