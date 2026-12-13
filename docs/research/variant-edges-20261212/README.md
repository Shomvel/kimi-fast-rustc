# Forward wide variants and write checked residuals directly

From 2b46015 (C10) to 217d382 (D12), the five libraries improved
3.10% in paired wall time. Their ratio to stock LLVM went from 1.373×
to 1.332×. The 15 primary programs were inconclusive at 1.153×.
Duration parsing fell from 2.071× to 1.440×. The largest remaining
gaps were regex Unicode (2.085×), HIR (2.004×), timestamp parsing
(1.972×), regex AST (1.887×) and semver requirements (1.775×).
The two LLVM ratios and the paired change are estimated independently.

| Workload | Base / LLVM wall | Candidate / LLVM wall | Paired wall (95% interval) | Paired cycles (95% interval) |
|---|---:|---:|---:|---:|
| base64:decode | 0.900× | 0.902× | +0.23% [+0.06, +0.52] | +0.05% [−0.02, +0.14] |
| base64:encode | 1.000× | 1.000× | +0.02% [−0.17, +0.10] | +0.02% [−0.11, +0.05] |
| base64:short | 1.143× | 1.146× | +0.14% [−0.03, +0.30] | −0.02% [−0.44, +0.18] |
| humantime:dur-format | 1.001× | 0.990× | −1.02% [−1.62, −0.88] | −1.26% [−4.80, −1.04] |
| humantime:dur-parse | 2.071× | 1.440× | −30.60% [−30.79, −30.41] | −30.20% [−30.49, −29.68] |
| humantime:ts-format | 1.210× | 1.209× | −0.01% [−0.21, +0.20] | −0.12% [−0.25, +0.10] |
| humantime:ts-parse | 1.969× | 1.972× | +0.05% [−0.11, +0.23] | +0.01% [−0.10, +0.09] |
| regex-syntax:ast | 2.080× | 1.887× | −9.76% [−10.87, −7.77] | −10.21% [−11.16, −8.22] |
| regex-syntax:hir | 2.119× | 2.004× | −6.16% [−7.11, −5.14] | −5.45% [−7.48, −3.98] |
| regex-syntax:unicode | 2.102× | 2.085× | −0.88% [−1.28, −0.57] | −0.60% [−1.35, −0.23] |
| semver:identifier | 1.005× | 1.005× | +0.08% [−0.03, +0.28] | −0.20% [−0.51, +0.04] |
| semver:parse | 1.462× | 1.455× | −0.61% [−0.99, +0.16] | −0.18% [−0.57, +0.19] |
| semver:req | 1.778× | 1.775× | −0.72% [−1.16, +0.89] | −1.47% [−1.91, −0.84] |
| unicode-segmentation:graphemes-ascii | 1.008× | 1.009× | +0.07% [−0.25, +0.39] | −0.03% [−0.13, +0.20] |
| unicode-segmentation:graphemes-mixed | 1.005× | 1.007× | +0.12% [−0.15, +0.54] | +0.03% [−0.20, +0.38] |
| unicode-segmentation:graphemes-rev | 1.385× | 1.372× | −0.98% [−1.05, −0.72] | −0.94% [−1.04, −0.80] |
| adler2 | 0.675× | 0.675× | −0.27% [−0.55, +0.16] | +0.00% [−0.04, +0.03] |
| base64 | 0.971× | 0.971× | +0.03% [−0.76, +0.29] | +0.27% [−0.11, +0.58] |
| crc32fast | 1.082× | 1.085× | +0.48% [−1.67, +1.70] | −0.03% [−0.16, +0.17] |
| fastrand | 1.246× | 1.232× | −0.60% [−1.45, +0.06] | −0.11% [−0.34, +0.32] |
| flate2 | 1.010× | 1.009× | +0.02% [−0.41, +0.61] | −0.06% [−0.15, +0.13] |
| hashbrown | 1.247× | 1.244× | −0.59% [−1.72, +2.31] | +0.04% [−0.13, +0.43] |
| httparse | 1.440× | 1.428× | −0.26% [−0.95, +0.44] | −0.00% [−0.50, +0.36] |
| itoa | 1.119× | 1.115× | −0.10% [−0.98, +0.60] | +0.12% [−0.03, +0.22] |
| memchr | 1.063× | 1.061× | −0.50% [−1.03, +0.29] | −0.22% [−0.38, −0.03] |
| percent-encoding | 1.073× | 1.072× | +0.11% [−0.26, +0.39] | −0.22% [−1.03, +0.28] |
| ryu | 1.078× | 1.082× | −0.06% [−0.64, +0.51] | +0.14% [−0.14, +0.34] |
| semver | 1.453× | 1.457× | +1.20% [+0.46, +1.63] | +1.48% [+0.95, +1.81] |
| serde_json | 1.466× | 1.486× | +0.13% [−0.83, +1.05] | +0.31% [−1.01, +1.34] |
| shlex | 1.227× | 1.227× | +0.72% [−0.02, +1.89] | +0.05% [−2.34, +1.75] |
| unicode-segmentation | 1.462× | 1.476× | +1.27% [+0.49, +1.69] | +1.06% [+0.81, +1.31] |
| Five libraries | 1.373× | 1.332× | −3.10% [−3.24, −2.88] | −3.13% [−3.37, −2.96] |
| Primary, 15 drivers | 1.153× | 1.153× | +0.10% [−0.13, +0.36] | +0.19% [+0.01, +0.31] |

## Separate 48-pair repeats

| Workload | Paired wall (95% interval) | Paired cycles (95% interval) | Instructions |
|---|---:|---:|---:|
| humantime:dur-parse | −30.30% [−30.49, −30.19] | −30.11% [−30.32, −30.01] | −2.780% |
| regex-syntax:hir | −5.85% [−6.41, −5.24] | −5.04% [−6.52, −4.66] | −2.565% |
| humantime:ts-parse | −0.13% [−0.21, +0.03] | −0.04% [−0.08, +0.02] | 0.000% |
| unicode-segmentation:graphemes-rev | −0.78% [−0.95, −0.63] | −0.90% [−0.97, −0.78] | −0.520% |
| base64:decode | −0.02% [−0.20, +0.08] | +0.01% [−0.08, +0.04] | 0.000% |
| semver | +0.96% [+0.64, +1.37] | +1.15% [+0.73, +1.39] | −0.533% |
| serde_json | −0.18% [−0.63, +0.46] | −0.20% [−0.64, +0.11] | 0.000% |
| crc32fast | +0.07% [−0.69, +1.27] | −0.03% [−0.10, +0.04] | 0.000% |
| fastrand | −0.21% [−0.97, +0.62] | −0.03% [−0.15, +0.09] | 0.000% |
| httparse | +0.04% [−0.23, +0.41] | +0.10% [−0.21, +0.28] | 0.000% |
| unicode-segmentation | +0.88% [+0.63, +1.11] | +1.06% [+0.75, +1.32] | −0.949% |
| semver:parse | −0.06% [−0.31, +0.20] | −0.16% [−0.33, +0.14] | −0.757% |
| semver:req | −1.15% [−1.44, −0.82] | −1.32% [−1.49, −1.08] | −0.513% |
| semver:identifier | +0.12% [−0.20, +0.43] | −0.01% [−0.09, +0.11] | 0.000% |
| regex-syntax:ast | −9.82% [−10.34, −9.29] | −9.71% [−10.32, −8.49] | −5.331% |
| regex-syntax:unicode | −0.96% [−1.20, −0.73] | −1.04% [−1.28, −0.86] | −0.341% |
| unicode-segmentation:graphemes-mixed | +0.00% [−0.33, +0.24] | −0.03% [−0.22, +0.18] | 0.000% |
| unicode-segmentation:graphemes-ascii | +0.06% [−0.04, +0.21] | −0.03% [−0.13, +0.08] | 0.000% |
| humantime:dur-format | −1.07% [−1.29, −0.97] | −1.10% [−1.28, −1.00] | 0.000% |
| humantime:ts-format | +0.09% [−0.01, +0.23] | −0.06% [−0.20, +0.06] | 0.000% |

## What changed

The [S-IR proof](../../../crates/kfrc-cfg-opt/src/result_adapter.rs)
recognizes two more branch adapters. One copies an aggregate success
field at offset eight. The other preserves the whole success value, but
on failure only a prefix and a trailing 32-bit tag. The caller must read
exactly those bytes on the corresponding single-entry edges. Neither
symbol names nor Rust type names select the optimization. In loops, other
arguments can be prepared between taking the fresh result address and
calling its producer. The address must still have just two uses.

The three original branch adapters in regex `parse_set_class` no
longer survive instruction selection (two survived in C10). At L-IR,
one branch copied 216 bytes to a private temporary, then sent either
72 or 216 bytes on its two exits. Both transfers now read the original
slot. The frame fell from 3,944 to 2,856 bytes. The linked symbol grew
from 3,081 to 3,932 bytes; the final L-IR has 30 copies versus 27.
The change saves dynamic instructions despite this static growth.

[Checked producers](../../../crates/kfrc-cfg-opt/src/checked_result.rs)
already computed their successful word without building a Result.
When overflow only initializes a tag, the remaining words come from
unwritten private storage and the residual conversion is a byte-for-byte
identity, the error edge now writes just that tag. An initialized error
payload or a nontrivial conversion keeps the producer. The x64 selector
also handles a wide register return copied directly into the caller's
output parameter and compares signedness casts of narrow loads against
representable constants at the original memory width.

In `parse_unit`, all 17 slow calls to the multiply wrapper disappeared.
Both `add_current` sites test a return register before storing the wide
value. The symbol shrank from 4,040 to 2,212 bytes, its stack frame from
2,440 to 488 bytes, stack references from 284 to 78 and movdqu operations
from 162 to 24. LLVM's symbol was 1,109 bytes.

A separate 48-triple duration run (500,000 iterations) took 42.96 ms
for C10, 29.95 ms for D12 and 20.82 ms for LLVM. The 30.34% wall
improvement tracks cycles (−30.31%) more closely than instructions
(−2.78%). IPC rose from 3.27 to 4.56. Branches fell from 97.55M to
93.85M, but misses increased from 5,515 to 23,909. This does not isolate
a single microarchitectural cause.

## Selection and limitations

D1 did not change code. D3 added the trailing tag proof; D6 enabled
argument staging. D8 combined D6 with the narrow x64 comparison (D4)
and checked residuals (D5). D12 adds snapshot forwarding (D9) and
direct wide returns (D11). D2, pointer equality simplification, hurt
semver parsing. D7, zeroing unwritten integer loads, improved duration
parsing but cost 11.83% in httparse. A narrower D10 missed the intended
duration loads. None of these three experiments shipped.

In the repeats, primary semver and Unicode segmentation regressed
0.96% and 0.88%, respectively, despite fewer instructions. A second
18-triple comparison with the earlier 755267c baseline on this VM
measured −1.04% [−1.26, −0.84] on the primary suite and −4.95%
[−5.16, −4.79] on the five libraries. A separate 17-workload 48-pair
cross-check against 755267c confirmed a 2.30% semver regression,
while Unicode segmentation improved 1.41%, serde_json 5.74% and
duration parsing 28.98%. Top20 executable sections fell 395 bytes.
Five paired builds per crate were inconclusive (+0.76%, interval
−0.65% to +2.11%).

## Validation

One AMD EPYC Linux x86-64 VM, rustc 1.94.1, LLVM 21.1.8. Each of six
orders ran three times per workload on one pinned CPU. Wall and PMU
runs were separate. Ratios are paired medians with 95% bootstrap
intervals. Geometric means weight each library equally after aggregating
its modes. Sixteen workloads used identical binaries for C10 and D12.
These suites informed optimization. [Measurements](measurements.json)
include both sets of triples, repeat comparisons and pilot denominators.

524 workspace tests, 11 backend tests, 29 architecture checks and
six native differential suites passed. The packed access oracle now
checks three signedness comparisons for all 65,536 words. All 15 primary
outputs, 1,403 corpus lines and 16 checksums matched LLVM, as did both
callers on the 1,196-line [parser differential](../llvm-mir/scripts/parser-differential.rs).
Diagnostic builds matched measured serde_json, regex-syntax, semver and
humantime drivers. Top500 was not replayed.

SHA-256 of `git diff --binary 2b46015 217d382 -- crates tests`:
`d407402020db24232f03fd80f1e44883d136cd257eab9301333e5262faf42e2f`.

## Follow-up: nested unsigned bounds

After copy cleanup, `x < a && x < b` needs only the second comparison
when `b <= a` and both failures take the same edge with the same values.
In the fastrand driver the first bound was 1,000,000 and the second
551,616. Removing the first comparison shrank main from 841 to 825
bytes. This was the only changed executable among the 20 compared to
D12. All primary and library outputs matched. A 12-pair run measured
−5.39% wall [−6.58, −4.61]. A 48-pair repeat of the identical fastrand
binary in a second experiment measured −5.81% [−7.59, −4.97].
The repeat's cycles estimate was −1.04% [−1.54, −0.51]; the instruction
count changed by only −0.05%. The tables above are the D12 measurements;
the full suites were not retimed after this change.

Driver SHA-256 (both follow-up runs):
`c62dbe8034d6277535dece8c8079b73bc486bcd5a607ece06f86c8ed8e2c218c`.
Other experiments on interval folding, reconverging Option branches,
loop scalar promotion and narrow code generation are excluded.
