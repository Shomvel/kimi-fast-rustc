# Forward wide Result payloads through nested adapters

Against stock LLVM the five-library wall time ratio fell from 1.376×
to 1.356×. Paired wall time improved 1.21% (95% interval 0.70–1.83%).
The 15-program ratio went from 1.154× to 1.152×, with no clear wall
change. Both suites still trail LLVM. Regex HIR (2.095×), Unicode
(2.074×), duration parsing (2.063×) and AST (2.022×) remain the largest
gaps. The table compares 4ef16c3 (B8) with 2b46015 (C10). The ratios
to LLVM and paired changes are estimated independently.

| Workload | Base / LLVM wall | Candidate / LLVM wall | Paired wall (95% interval) | Paired cycles (95% interval) |
|---|---:|---:|---:|---:|
| base64:decode | 0.905× | 0.912× | −0.41% [−0.81, +0.54] | +0.30% [−0.46, +2.68] |
| base64:encode | 1.001× | 1.001× | +0.18% [−0.34, +0.92] | −0.04% [−0.75, +2.10] |
| base64:short | 1.150× | 1.137× | −1.15% [−3.95, +3.32] | −1.91% [−2.06, −1.65] |
| humantime:dur-format | 1.009× | 1.028× | +1.96% [−5.28, +8.19] | +0.09% [−0.81, +0.84] |
| humantime:dur-parse | 2.040× | 2.063× | +0.82% [+0.26, +2.03] | +0.43% [+0.23, +0.51] |
| humantime:ts-format | 1.212× | 1.214× | +0.65% [−0.83, +1.05] | +0.04% [−0.82, +0.28] |
| humantime:ts-parse | 1.929× | 1.874× | +0.16% [−2.96, +1.26] | −0.23% [−0.38, −0.03] |
| regex-syntax:ast | 2.129× | 2.022× | −5.42% [−7.83, −2.94] | −5.70% [−7.71, −4.51] |
| regex-syntax:hir | 2.316× | 2.095× | −9.11% [−10.27, −8.42] | −5.40% [−6.17, −5.08] |
| regex-syntax:unicode | 2.122× | 2.074× | −1.39% [−3.12, +0.14] | −1.75% [−2.69, −1.24] |
| semver:identifier | 0.995× | 0.998× | −0.30% [−1.49, +1.12] | −0.04% [−2.22, +0.88] |
| semver:parse | 1.520× | 1.487× | −1.09% [−3.29, −0.57] | −3.58% [−4.88, −2.54] |
| semver:req | 1.696× | 1.678× | −0.86% [−1.83, −0.02] | −1.83% [−2.58, −0.71] |
| unicode-segmentation:graphemes-ascii | 1.012× | 1.017× | −0.63% [−3.67, +3.10] | −0.04% [−0.44, +0.04] |
| unicode-segmentation:graphemes-mixed | 1.008× | 1.010× | +0.00% [−1.00, +0.68] | −0.01% [−0.29, +0.20] |
| unicode-segmentation:graphemes-rev | 1.302× | 1.275× | −0.12% [−2.03, +0.60] | −1.18% [−3.06, −0.19] |
| adler2 | 0.670× | 0.675× | +0.45% [+0.08, +0.77] | −0.13% [−0.28, +0.12] |
| base64 | 0.974× | 0.971× | −0.77% [−1.34, +9.58] | +0.09% [−0.21, +0.44] |
| crc32fast | 1.079× | 1.076× | −0.46% [−1.66, +0.60] | +0.09% [−0.22, +0.24] |
| fastrand | 1.191× | 1.202× | −0.03% [−1.07, +1.04] | −0.01% [−0.18, +0.17] |
| flate2 | 1.009× | 1.010× | +0.13% [−0.97, +0.61] | +0.30% [−0.07, +0.52] |
| hashbrown | 1.316× | 1.310× | −0.84% [−1.56, −0.22] | −0.09% [−0.70, +0.17] |
| httparse | 1.446× | 1.461× | +0.49% [−1.09, +7.34] | −0.15% [−0.33, +0.30] |
| itoa | 1.104× | 1.102× | −0.11% [−0.88, +0.70] | +0.12% [−0.08, +0.26] |
| memchr | 1.057× | 1.063× | +0.33% [−1.20, +1.08] | −0.32% [−0.85, +0.07] |
| percent-encoding | 1.094× | 1.072× | −1.12% [−3.01, −0.50] | −3.21% [−4.87, −2.09] |
| ryu | 1.081× | 1.078× | −0.07% [−1.20, +0.74] | +0.10% [−0.89, +0.41] |
| semver | 1.453× | 1.447× | −0.42% [−0.96, +0.50] | −0.82% [−1.09, −0.51] |
| serde_json | 1.470× | 1.470× | +0.27% [−2.22, +1.41] | +0.32% [+0.10, +0.74] |
| shlex | 1.230× | 1.221× | −1.60% [−7.55, +3.26] | +0.63% [−0.75, +2.66] |
| unicode-segmentation | 1.466× | 1.459× | −0.27% [−1.09, +0.21] | −0.28% [−0.54, +0.47] |
| Five libraries | 1.376× | 1.356× | −1.21% [−1.83, −0.70] | −1.42% [−1.71, −1.18] |
| Primary, 15 drivers | 1.154× | 1.152× | −0.27% [−0.83, +0.46] | −0.23% [−0.42, −0.07] |

## Separate 48-pair repeats

| Workload | Paired wall (95% interval) | Paired cycles (95% interval) | Instructions |
|---|---:|---:|---:|
| humantime:dur-parse | +0.64% [+0.21, +0.95] | +1.89% [+0.86, +2.71] | −0.463% |
| regex-syntax:hir | −6.94% [−7.67, −6.19] | −8.43% [−9.43, −7.46] | −3.522% |
| humantime:ts-parse | +0.05% [−0.11, +0.20] | +0.01% [−0.08, +0.17] | 0.000% |
| unicode-segmentation:graphemes-rev | −1.53% [−1.96, −0.96] | −0.52% [−0.66, −0.27] | 0.000% |
| base64:decode | +0.10% [−0.15, +0.24] | −0.11% [−0.50, +0.09] | 0.000% |
| semver | +0.90% [+0.51, +1.20] | −0.50% [−2.77, +1.60] | −0.541% |
| serde_json | −0.07% [−0.87, +0.65] | +0.08% [−2.43, +1.04] | −0.009% |
| base64 | −0.26% [−0.38, +0.28] | +0.41% [−3.17, +3.59] | 0.000% |
| fastrand | +0.56% [−0.37, +1.12] | +0.09% [−0.61, +0.68] | 0.000% |
| flate2 | +0.21% [−0.29, +0.58] | +0.53% [−0.65, +1.62] | −0.006% |
| hashbrown | −0.30% [−1.69, +1.41] | +0.48% [−0.61, +0.96] | 0.000% |
| memchr | +0.17% [−0.34, +0.68] | +0.08% [−0.45, +0.56] | 0.000% |
| percent-encoding | −2.32% [−2.65, −1.92] | −2.44% [−3.18, −1.90] | −0.177% |
| shlex | −0.32% [−1.14, +0.27] | +0.17% [−0.46, +0.59] | −0.058% |
| unicode-segmentation | −0.31% [−0.53, −0.14] | −0.35% [−0.49, −0.19] | −0.231% |
| semver:parse | −1.76% [−2.02, −1.57] | −0.41% [−0.55, −0.30] | −2.066% |
| semver:req | −2.62% [−3.11, −1.82] | −0.89% [−1.02, −0.60] | −0.415% |
| semver:identifier | −0.08% [−0.31, +0.10] | +0.13% [+0.01, +0.28] | 0.000% |
| regex-syntax:ast | −5.25% [−6.40, −3.88] | −4.56% [−5.57, −3.24] | −3.268% |
| regex-syntax:unicode | −1.71% [−2.03, −1.23] | −1.61% [−2.24, −1.34] | −1.070% |
| base64:encode | +0.09% [−0.15, +0.24] | +0.00% [−0.06, +0.13] | −0.003% |
| base64:short | −0.31% [−0.75, −0.17] | −0.07% [−0.19, +0.12] | 0.000% |
| unicode-segmentation:graphemes-mixed | +0.11% [−0.29, +0.35] | +0.18% [−0.15, +0.48] | 0.000% |
| unicode-segmentation:graphemes-ascii | −0.01% [−0.18, +0.17] | −0.13% [−1.83, +2.04] | 0.000% |
| humantime:dur-format | +0.19% [−0.18, +0.55] | −0.25% [−1.04, +0.75] | 0.000% |
| humantime:ts-format | +0.07% [−0.10, +0.27] | −0.03% [−0.17, +0.19] | 0.000% |

## Where the work went

- S-IR now proves an exact bulk residual copy above the scalar expansion
  limit. For a scalarized success payload, every load and matching store
  must be at the same offset, within a field of exactly the right size.
  The caller may observe only the tag, the matching words on success
  and the complete transfer on error. Running this proof while preparing
  callees also handles nested adapters before the inliner expands them.
- A panic location used exclusively by one successor now follows that
  successor, so it no longer prevents branch threading. In the regex AST
  parser, `bump` lost two discriminant tests and shrank from 533 to
  493 bytes. Both calls to the unwrap failure handler remain.
- L-IR forwards a private snapshot when both arms read the source before
  any clobber. A single-entry success edge can also reuse the low word
  of a 64-bit checked add, subtract or multiply with identical operands.
  In semver, `numeric_identifier` went from 415 to 409 bytes, two adds
  to one and 30 moves to 29. The overflow branch remains.
- x64 now discards adjacent pure register definitions overwritten before
  a read, including rematerialized constants and addresses. The new
  definition must not read the old register as either base or index.

The regex HIR visitor illustrates how the pieces interact. Counts below
are for the Translator visitor only; stack references count physical
RBP/RSP memory operands after allocation, not runtime events.

| Stage | S-IR copies | L-IR copies | Stack references |
|---|---:|---:|---:|
| 4ef16c3 | 20 | 20 | 261 |
| C1: bulk residual | 14 | 14 | 193 |
| C3: also forward scalarized payload | 13 | 13 | 177 |
| C7: also prepare nested callees | 11 | 11 | 155 |
| 2b46015 | 11 | 10 | 144 |

The visitor shrank from 3,248 to 2,120 bytes, with 17 slots instead
of 26 and seven fewer adjacent overwrites in the entry block.

## Interactions and regressions

The 48-pair repeats confirmed the regex improvements and smaller wins
for semver parsing and requirements. Duration parsing regressed 0.64%
and primary semver regressed 0.90%. Both have fewer instructions.
The [measurements](measurements.json) also contain a direct, separate
48-pair comparison with 755267c (the baseline before the preceding
round). Relative to that binary, HIR improved 6.44%, AST 4.63%,
Unicode 1.51%, semver requirements 1.24%, serde_json 5.00% and
base64 decode 10.68%. Semver parsing was inconclusive (+0.39%,
interval −0.08% to +0.62%). Primary semver and duration parsing
remained slower by 1.43% and 1.54%, respectively.

Top20 executable sections shrank by 4,737 bytes (0.45%). Five paired
builds per crate gave no clear compile time change (−1.03%, interval
−2.65% to +2.10%).

## Selection and validation

The 12-pair pilot comparisons have different denominators and are
not additive. C10 combines C7, C2 (checked arithmetic), C4 (x64),
C8 (snapshot forwarding integrated into the existing matcher) and C9
(address sinking). C5 eliminated two redundant unsigned zero tests
but slowed semver parsing by 3.52%. C6 changed register allocation
after partial reload hoisting without a clear wall advantage over C4.
Neither was retained.

The three arms ran on one AMD EPYC x86-64 Linux VM using rustc 1.94.1,
LLVM 21.1.8. Each of the six execution orders occurred three times
per workload. Hardware counters and elapsed time were measured
separately on a pinned CPU. We report median paired ratios and 95%
bootstrap intervals. Suite ratios are geometric means over libraries,
first aggregating modes within each library. The repeat covers the
26 workloads with changed code. The 11-workload cross-check uses the
older baseline directly on the same VM. These benchmarks informed
development.

523 workspace tests, 11 backend tests, 29 architecture checks and six
native differential checks passed. The 15 primary outputs, 1,403 corpus
lines and 16 checksums matched LLVM. Both callers matched all 1,196
[parser differential](../llvm-mir/scripts/parser-differential.rs)
lines. Separate diagnostic builds reproduced the measured binaries for
serde_json, regex-syntax and semver. Top500 was not replayed.

SHA-256 of `git diff --binary 4ef16c3 2b46015 -- crates tests`:
`d21aabe4b21a595877dca5fc65d5460a3da377c4d29e3eb575fce1e008a73e72`.
