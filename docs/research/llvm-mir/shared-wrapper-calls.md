# Specialization of shared wrappers at constant call sites

The x86-64 semver 1.0.28 driver passed literal delimiters to nine direct calls to `str::strip_prefix::<char>`. The compiler had a local body for the generic wrapper, but the crate's code-size heuristic marked it ineligible for inlining because the wrapper owned a large or looping callee. The shared body called the generic UTF-8 encoder even for a literal ASCII delimiter. Rewriting just the library's literal char prefixes as equivalent string literals reduced wall time by 12.6% in the source-level diagnostic; those edits were not part of the backend change.

The candidate lets the ordinary cost policy consider an exported wrapper when every reachable direct call supplies a scalar constant in at least one common argument position. Different callers can supply different values. It retains the generic definition, preserves explicit no-inline, and never treats the observed argument as a constant inside the shared definition itself.

## Measurements

[Independent measurements](shared-wrapper-calls-2026-12-09.csv): `base` is #42 at `3258247`, `shipping` adds only the wrapper rule, and `llvm` is stock LLVM on Rust 1.94.1. All 15 original drivers ran with their captured O3 / MIR-opt-level 0 / 16 CGU configuration and expected checksums. Wall time and user-mode PMU counters were measured separately, pinned to CPU 45 on the same HK host. The three arms ran in all six orders four times. Compare by taking the median of the 24 paired ratios per driver and then the geometric mean across drivers. Four alternating builds per backend provide a separate compile-time observation; LLVM compilation was not timed in that comparison.

| Candidate / #42 | Wall time | Retired instructions | Cycles |
|---|---:|---:|---:|
| semver | 0.893 | 0.835 | 0.889 |
| unicode-segmentation (largest slowdown) | 1.025 | 1.012 | 1.027 |
| 15-driver geometric mean | 0.9934 | 0.9870 | 0.9930 |

semver's median times were 14.61 ms for #42, 13.05 ms for the candidate and 6.85 ms for LLVM. Its library text grew 4.5%; its linked executable text changed by less than 0.1%. Across all drivers the library compile-time ratio was 1.017 and the driver compile-time ratio was 0.946. An additional semver oracle compared parsed versions, requirements, error messages and version matches. The candidate and LLVM produced the same output (SHA256 `083e045af3777ca083b29f4230e1d91a04e3e0caa51b3c66b8e1aadf1e677c83`).

[Separate combined run](runtime-combined-2026-12-09.csv): the candidate combines this change with [#43](https://github.com/Shomvel/kimi-fast-rustc/pull/43); the comparison backend is #42. The 15-driver wall-time gap relative to LLVM changed from 1.4315× to 1.3884×; paired wall time improved 2.92%, with semver down 10.93% and serde_json down 27.68%. These are measured together on one host, not projected by adding the individual changes.
