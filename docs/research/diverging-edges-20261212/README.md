# Expose Result scan loops and remove false successors before allocation

In 18 balanced triples on the same VM, serde_json went from 1.549×
to 1.468× stock LLVM wall time, using 8.42% fewer instructions. A
separate 48-pair repeat measured a 5.56% wall time reduction. The
15-program suite improved 0.55%, and the five-library suite improved
0.65%. Both still trail LLVM. The largest remaining gaps were
regex-syntax AST (2.193×), Unicode (2.157×) and HIR (1.934×), followed
by timestamp parsing (1.929×).

The table compares 755267c with 4ef16c3 on all 31 workloads.
Ratios to LLVM and paired changes are estimated independently.

| Workload | Base / LLVM wall | Candidate / LLVM wall | Paired wall (95% interval) | Paired cycles (95% interval) |
|---|---:|---:|---:|---:|
| base64:decode | 1.008× | 0.908× | −10.65% [−11.77, −7.29] | −8.39% [−8.62, −8.02] |
| base64:encode | 1.004× | 1.003× | +0.28% [−0.21, +0.97] | −0.12% [−0.37, −0.02] |
| base64:short | 1.144× | 1.152× | +0.13% [−0.95, +0.99] | −1.15% [−1.58, −0.89] |
| humantime:dur-format | 1.037× | 1.018× | −3.99% [−10.24, −0.27] | −1.89% [−2.21, −1.22] |
| humantime:dur-parse | 1.709× | 1.730× | +1.23% [+0.35, +1.64] | +0.78% [+0.51, +1.00] |
| humantime:ts-format | 1.226× | 1.211× | −1.18% [−2.58, −0.34] | −0.51% [−0.60, −0.37] |
| humantime:ts-parse | 1.930× | 1.929× | +0.01% [−0.93, +0.62] | +0.05% [−0.27, +0.27] |
| regex-syntax:ast | 2.209× | 2.193× | −1.20% [−2.28, +0.58] | +0.84% [−0.81, +3.45] |
| regex-syntax:hir | 1.949× | 1.934× | +0.01% [−0.56, +0.33] | −0.42% [−1.44, +0.89] |
| regex-syntax:unicode | 2.165× | 2.157× | −0.40% [−2.33, +0.46] | +0.39% [−0.03, +0.61] |
| semver:identifier | 0.982× | 0.989× | +0.60% [+0.10, +1.96] | +2.07% [+1.79, +2.52] |
| semver:parse | 1.470× | 1.533× | +3.90% [+3.52, +4.91] | +1.06% [+0.81, +2.95] |
| semver:req | 1.801× | 1.816× | +0.84% [−0.46, +1.95] | +1.12% [+0.92, +1.46] |
| unicode-segmentation:graphemes-ascii | 1.008× | 1.011× | +1.76% [−0.90, +5.36] | +0.19% [+0.08, +0.40] |
| unicode-segmentation:graphemes-mixed | 1.020× | 1.001× | −0.70% [−5.89, +0.44] | −0.37% [−0.46, −0.14] |
| unicode-segmentation:graphemes-rev | 1.385× | 1.374× | −0.53% [−1.97, +0.08] | +1.69% [+0.65, +2.41] |
| adler2 | 0.678× | 0.679× | −0.14% [−1.24, +0.39] | −0.06% [−0.62, +0.04] |
| base64 | 0.969× | 0.973× | +0.27% [−0.93, +1.37] | +0.21% [−0.04, +0.50] |
| crc32fast | 1.035× | 1.042× | +1.32% [−0.63, +2.81] | −0.08% [−0.28, +0.35] |
| fastrand | 1.238× | 1.229× | −0.23% [−1.27, +0.41] | −0.59% [−0.78, −0.52] |
| flate2 | 1.011× | 1.012× | −0.00% [−0.59, +0.60] | −0.06% [−0.32, +0.47] |
| hashbrown | 1.255× | 1.231× | −1.17% [−3.91, +1.49] | −1.02% [−1.36, +0.65] |
| httparse | 1.528× | 1.506× | −1.07% [−1.72, −0.83] | −4.53% [−5.49, −3.33] |
| itoa | 1.122× | 1.097× | −1.38% [−2.68, −0.40] | −1.55% [−1.64, −1.39] |
| memchr | 1.061× | 1.057× | −0.05% [−2.16, +1.01] | −0.09% [−0.27, +0.40] |
| percent-encoding | 1.096× | 1.091× | −0.48% [−0.99, +0.55] | −0.66% [−0.98, −0.22] |
| ryu | 1.082× | 1.081× | −0.03% [−0.94, +0.48] | +0.13% [−0.57, +0.64] |
| semver | 1.429× | 1.420× | +0.11% [−1.28, +3.26] | +1.65% [+1.20, +1.97] |
| serde_json | 1.549× | 1.468× | −5.15% [−7.45, −4.00] | −9.11% [−9.54, −8.49] |
| shlex | 1.209× | 1.223× | +1.23% [−2.91, +7.00] | +0.83% [−0.63, +2.17] |
| unicode-segmentation | 1.493× | 1.472× | −1.35% [−3.43, +0.36] | −1.85% [−2.84, −0.74] |
| Five libraries | 1.374× | 1.365× | −0.65% [−1.18, −0.21] | −0.31% [−0.48, −0.07] |
| Primary, 15 drivers | 1.159× | 1.150× | −0.55% [−1.05, −0.03] | −1.15% [−1.32, −0.95] |

## Separate 48-pair repeats

| Workload | Paired wall (95% interval) | Paired cycles (95% interval) | Instructions |
|---|---:|---:|---:|
| humantime:dur-parse | +1.09% [+0.70, +1.44] | +0.91% [−1.64, +1.69] | −0.260% |
| regex-syntax:hir | +2.13% [+0.41, +2.85] | +1.07% [+0.41, +1.93] | −0.732% |
| unicode-segmentation:graphemes-rev | +0.55% [+0.14, +1.05] | +0.38% [+0.13, +0.61] | −0.644% |
| base64:decode | −10.67% [−10.86, −10.58] | −10.65% [−10.68, −10.60] | −0.007% |
| semver | +0.60% [+0.03, +0.82] | +0.32% [−0.36, +4.73] | −2.035% |
| serde_json | −5.56% [−5.89, −5.36] | −6.66% [−8.85, −3.38] | −8.416% |
| crc32fast | −0.41% [−1.14, +0.25] | −4.05% [−9.10, +2.10] | −0.124% |
| httparse | −3.95% [−4.30, −3.40] | −4.67% [−6.10, −3.83] | 0.000% |
| shlex | −0.17% [−1.27, +1.47] | −0.43% [−1.07, +1.04] | +0.008% |
| semver:parse | +3.77% [+3.23, +4.38] | +0.59% [+0.43, +0.92] | −2.781% |
| semver:req | +1.52% [+0.99, +2.15] | +1.21% [+0.16, +1.44] | −2.368% |
| semver:identifier | +0.25% [−0.03, +0.54] | +0.20% [−0.03, +0.32] | −0.011% |
| regex-syntax:ast | +1.52% [+0.20, +2.60] | +0.72% [−0.43, +1.54] | −0.811% |
| unicode-segmentation:graphemes-ascii | −0.15% [−1.03, +0.34] | −0.09% [−0.64, +0.25] | 0.000% |

The largest repeated slowdown was semver:parse (+3.77% wall, +0.59%
cycles, −2.78% instructions). Its Version::from_str still calls
numeric_identifier three times. The latter saves two fewer registers
but computes the same digit sum twice. The duration parser also slowed
in both trials. Its main parse and parse_fractional_part instruction
sequences were unchanged; parse_first_char lost its stack adjustment.
The repeat also flagged semver:req and regex HIR. The two regex
wall time estimates disagree across runs. Monitor the smaller changes
in the repeat table as well. The base64:decode and httparse speedups
occurred with almost no instruction count change, so may be sensitive
to code layout.

Top20 executable sections shrank by 18,287 bytes (1.72%), from
1,065,983 to 1,047,696. Five paired compile runs were inconclusive
(−0.76%, interval −3.58% to +0.85%).

## From a Result to a byte

A reader loop that ultimately only returns Ok can still contain a
fallible call in its shared, partially optimized S-IR. The
[inliner](../../../crates/kfrc-cfg-opt/src/policy/inline.rs) admits
small single-loop Result producers with a caller-local return buffer
and the ordinary free-site growth limit. Existing forwarding folds
the outer error check after the nested reader is visible. In the
serde_json driver all ten calls to parse_whitespace disappeared.

The inner Option can still have two tests: a switch on its tag before
inspecting the byte, followed by a branch on the same tag at the shared
exit. [Split the retest](../../../crates/kfrc-cfg-opt/src/forward/tag_path.rs)
when the tag is unchanged and all inputs prove the necessary alternatives.
Only shared scalar literals can move. The original threader can now
send a successful read directly to byte inspection. End of input and
actual errors still take their own paths.

## Machine control flow

The selector can omit the trailing trap after a diverging call.
[CFG normalization](../../../crates/kfrc-cfg-x64/src/ra_bridge/pre_ra.rs)
used to insert a jump to the next physical block. The artificial edge
forced SSA to define unrelated values on the panic path. In StrRead's
parse_str, five spurious loop inputs required five stack zero stores
at entry. All five are gone. The spill store liveness pass also respects
diverging blocks. [Frame coloring](../../../crates/kfrc-cfg-x64/src/isel/slots.rs)
allocates only slots with reachable SlotAddr instructions, retaining
full alignment for addressable zero-sized objects. In combination
parse_str reserves 216 bytes instead of 280, excluding saved registers.

## Selection experiments

The [data](measurements.json) includes pilot denominators, intervals,
executable hashes and compiler fingerprints. B1 admitted small loops
(serde_json −6.68% wall). B6 split retests (another −1.67% vs B1).
B2 tested slot coloring independently, B7 corrected diverging edges.
B8 combines them, limiting loop growth and checking tag width. The
following alternatives were dropped:

- B13 delayed the merge but left the second tag test. Instructions
  fell 0.68%, with no clear improvement in elapsed time.
- B4 folded constant niche comparisons on effectful calls. This
  increased the driver's code size by 3,136 bytes and time by 3.75%.
- B5 credited short fixed-width copies during inlining. Instructions
  fell 3.89%, but code grew by 2,560 bytes without a clear time win.

## Validation

All arms ran on one AMD EPYC Linux x86-64 VM, rustc 1.94.1 with
LLVM 21.1.8. For each of 31 workloads, time and hardware counters were
measured separately on a pinned CPU, using 18 triples with each of the
six orders occurring three times. Ratios are independently estimated
paired medians. Suite results use geometric means, first within each
library, then across libraries. Intervals are 95% bootstrap estimates
over runs. These workloads informed development. Compare arms within
this round, not absolute times or ratios across VMs.

518 workspace tests, 11 backend tests, 29 architecture checks and
six native differential checks passed. All 15 primary outputs,
1,403 corpus lines and 16 workload checksums matched LLVM.
The [parser differential](../llvm-mir/scripts/parser-differential.rs)
linked against semver and serde_json under both stock and candidate
callers. All 1,196 lines matched the stock reference byte for byte.
Pass verification and six separate diagnostic builds reproduced the
timed serde_json executable. Top500 compatibility was not replayed.

SHA-256 of `git diff --binary 755267c 4ef16c3 -- crates tests`:
`ce0f57a3a868bfe6a482855cdde64650b5cc7c4303cfa082bde309d39641a2b7`.
