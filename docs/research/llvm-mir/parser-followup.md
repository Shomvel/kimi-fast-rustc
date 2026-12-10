# semver and serde_json after the x86-64 backend refactor

The first control was `9fdfb29`, the compiler measured in [the original comparison](x64-backend-refactor.md). When [#51](https://github.com/Shomvel/kimi-fast-rustc/pull/51) landed on main, both arms were rebuilt with its changes. The final control `c988f4d` contains upstream `0d68067` and the prior x86-64 backend. The candidate `5cf4e40` adds the parser changes. Both source trees are retained in the PR history. Tests use the same semver and serde_json libraries, real drivers and expected checksums. They measure compilation and execution of the unmodified crates: no crate names or driver inputs are special-cased in the compiler.

## Results on the integrated PR

Control `c988f4d`, candidate `5cf4e40` and LLVM all rebuilt the same four libraries and drivers inside one 8-vCPU AMD EPYC Linux VM. The wall-time effect is the median of 25 paired blocks, each running A/B/B/A or B/A/A/B on CPU 2 with counters off. The interval is the 25th–75th percentile of the block ratios. Absolute milliseconds are from a separate balanced three-arm experiment with 30 runs per arm; the paired percentage is not computed by dividing those columns. PMU instructions and cycles come from another 18 runs per arm.

| Driver | Control ms | Candidate ms | LLVM ms | Paired wall change (IQR) | Instruction change | Candidate / LLVM time |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| semver | 17.28 | 15.96 | 9.02 | −4.68% (−5.26%, −3.78%) | −4.58% | 1.77× |
| serde_json | 15.71 | 14.49 | 9.36 | −5.59% (−6.83%, −4.87%) | −7.59% | 1.55× |
| httparse | 18.40 | 17.82 | 12.74 | −3.56% (−5.88%, −2.91%) | −1.16% | 1.40× |
| adler2 | 13.68 | 13.69 | 19.98 | −0.03% (−2.67%, +0.59%) | <0.01% | 0.69× |

The two parsers are faster, but neither matches LLVM. Adler’s paired timings cross zero; there is no measurable wall-time change for that control. [Full runtime metrics](parser-paired-runtime.csv) include cycles, hashes and checksums; [raw paired runs](parser-paired-samples.csv) preserve the ordering and nanoseconds.

The integrated build passed 482 workspace, CLI and backend tests and all 12 active native E2E suites. Six upstream UI run-pass tests and four upstream codegen fixtures were checked by execution. All three implementations gave byte-identical output on the 1,196-line parser differential (SHA-256 `3b4c9aec101024664b204ada8e23c1056fa25991da03b663bb8bdac73b873a3a`). The Adler guard-page oracle also passed 6,120 comparisons.

## Where the time went

On Linux x86-64, 96 runs per driver under native instruction-pointer sampling put `matches_req`, `numeric_identifier`, and `identifier` at 13.9%, 10.4% and 9.5% of the semver control’s samples. For serde_json, `deserialize_any`, `visit_map`, string escape formatting and `write_all` accounted for 8.4%, 7.4%, 6.3% and 5.9%. In a separate instrumented run, Callgrind counted 26.14M instructions in kfrc’s numeric identifier parser versus 10.74M in LLVM’s; the identifier parser executed 18.29M versus 6.96M. Self counts exclude callees, so an inlined or differently partitioned LLVM function is not a zero-cost comparison.

The traces exposed specific redundant work: turning an arithmetic carry into a boolean and immediately testing it, reapplying a byte mask for character classification, deriving the length of a byte slice by subtracting its start address from its end, and retesting that length after an earlier strict bound already established it was nonzero. They also showed the limits of an instruction-count metric: replacing short aggregate copies with wide SSE loads and stores reduced retired instructions on both parsers but increased runtime sharply. That change was excluded.

## What shipped

| Optimization | Guard | Evidence in the real program |
| --- | --- | --- |
| Return fields can go directly to the caller | A private result slot feeds a whole-object final copy. Projected writes must be in bounds, the construction edge must lead to that return, and writes are committed after any prior reads or possible traps. A forwarded bulk copy must have a disjoint local source whose contents cannot change before the commit. | In serde_json, the scratch slot in `deserialize_any` disappears: frame allocation falls from 648 to 616 bytes in the isolated pair. This change alone reduces paired wall time by 4.1% on semver and 6.2% on serde_json. |
| Prove a bounded slice has bytes left | A dominating strict comparison or equality establishes whether a same-width integer difference is zero. This identity holds even with wrapping subtraction. Ordered comparisons with 0/1 require unsigned operands. | The string escape loop no longer tests `len - index >= 1` after proving `index < len`, removing three conditional moves. |
| Recover a byte offset from a pointer difference | Identical base, unit stride, full-width representation-preserving casts, 64-bit integer result. Other element sizes, casts or bases retain the original expression. | The length is reused directly in Vec's `write_all` and the inner loop of `trim_start_matches`. |
| Branch directly on checked arithmetic | A checked 64-bit unsigned add or multiply sets carry. Only plain register copies may intervene before the branch. Other uses of the boolean remain valid. | `numeric_identifier` checks overflow with a carry branch without materializing a 0/1 and testing it. |

[Individual A/B results](parser-component-measurements.csv) identify each source commit. Each pair ran serially on its own VM; absolute times and percentage savings across pairs are not additive. We screened a broader combination (including narrow register compares and a shortcut for dynamic one-byte copies) that sped up both parsers but slowed httparse by 4.1% in a 25-block paired test. Neither optional change is in the final compiler. In a separate experiment, the profile showed several call sites passing a space to `trim_start_matches::<char>`, but the compiled rlib exports a global hidden function that other codegen units can call with a different character. We left that entry point generic.

## Comparison with the previously measured compiler

Before integrating #51, `76285f9` was tested against `9fdfb29`. In a separate confirmation run, semver’s paired wall time fell 4.72% (interquartile range −5.38% to −4.12%), retired instructions fell 4.39%, and cycles fell 5.95%. For serde_json the changes were −9.38% wall (−10.15% to −8.81%), −11.62% instructions and −10.27% cycles. The control drivers showed no clear wall-time change: httparse −0.78% (−1.85% to +1.11%) and adler2 +0.31% (−0.97% to +2.24%). These percentages compare the code from the original question, independently of any changes in upstream main.

## Reproduction

Use the [parser differential driver](scripts/parser-differential.rs) with stock Rust 1.94.1 on Linux x86-64. For each backend, compile the captured semver and serde_json libraries, then link the driver with stock rustc using `--edition=2021 -Cpanic=abort -Copt-level=2`, `--extern semver=<rlib>`, `--extern serde_json=<rlib>` and the same dependency search paths as the library build. Compare its stdout byte-for-byte across the two kfrc versions and LLVM. It exercises supported and rejected inputs, version matching, JSON output and error locations, including integer boundaries, truncated text, escapes and all 256 individual bytes in a JSON string.
