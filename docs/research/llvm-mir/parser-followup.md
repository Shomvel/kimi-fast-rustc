# semver and serde_json after the x86-64 backend refactor

The first control was `9fdfb29`, the compiler measured in [the original comparison](x64-backend-refactor.md). When [#51](https://github.com/Shomvel/kimi-fast-rustc/pull/51) landed on main, both arms were rebuilt with its changes. The final control `c988f4d` contains upstream `0d68067` and the prior x86-64 backend. The first integrated candidate, `5cf4e40`, adds the parser changes. The final compiler, `3bc83d4`, also fixes a 128-bit slot promotion error found in the compile sweep. All revisions use the unmodified crates and the same drivers and expected checksums.

## Results on the integrated PR

Control `c988f4d`, candidate `5cf4e40` and LLVM all rebuilt the same four libraries and drivers inside one 8-vCPU AMD EPYC Linux VM. After the fix in `3bc83d4`, [all 12 rebuilt executables matched their measured counterparts](parser-driver-hashes.csv) by SHA-256 and output checksum, so the table uses the original runtime samples.

The wall-time effect is the median of 25 paired blocks, each running A/B/B/A or B/A/A/B on CPU 2 with counters off. The interval is the 25th–75th percentile of the block ratios. Absolute milliseconds are from a separate balanced three-arm experiment with 30 runs per arm; the paired percentage is not computed by dividing those columns. PMU instructions and cycles come from another 18 runs per arm.

| Driver | Control ms | Candidate ms | LLVM ms | Paired wall change (IQR) | Instruction change | Candidate / LLVM time |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| semver | 17.28 | 15.96 | 9.02 | −4.68% (−5.26%, −3.78%) | −4.58% | 1.77× |
| serde_json | 15.71 | 14.49 | 9.36 | −5.59% (−6.83%, −4.87%) | −7.59% | 1.55× |
| httparse | 18.40 | 17.82 | 12.74 | −3.56% (−5.88%, −2.91%) | −1.16% | 1.40× |
| adler2 | 13.68 | 13.69 | 19.98 | −0.03% (−2.67%, +0.59%) | <0.01% | 0.69× |

Both parser drivers finished faster in every one of the 25 paired blocks, including both run orders. Adler’s paired timings cross zero; there is no measurable wall-time change for that control.

On these drivers the [hardware counters](parser-hardware-counters.csv) show that the candidate still retires 1.63× as many instructions as LLVM on semver and 1.55× on serde_json. Instructions per cycle are 85% and 97% of LLVM respectively: on serde_json, the remaining gap is mostly the amount of code executed. [Full runtime metrics](parser-paired-runtime.csv) include cycles, hashes and checksums; [raw paired runs](parser-paired-samples.csv) preserve the ordering and nanoseconds.

The fixed build passed 483 tests (297 workspace, 175 CLI and 11 backend) and 12 native E2E suites (the 11 default suites plus the read-only projection check). Six upstream UI run-pass tests and four upstream codegen fixtures were checked by execution. All three implementations gave byte-identical output on the parser differential (360 semver cases, 836 JSON cases; SHA-256 `3b4c9aec101024664b204ada8e23c1056fa25991da03b663bb8bdac73b873a3a`). The Adler guard-page oracle also passed 6,120 comparisons.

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

[Individual A/B results](parser-component-measurements.csv) identify each source commit. Each pair ran serially on its own VM; absolute times and percentage savings across pairs are not additive. We screened a broader combination (including narrow register compares and a shortcut for dynamic one-byte copies) that sped up both parsers but slowed httparse by 4.1% in a 25-block paired test. Neither optional change is in the final compiler. In a separate experiment, the profile showed several call sites passing a space to `trim_start_matches::<char>`, but the compiled rlib exports a global hidden function that other codegen units can call with a different character. We left that entry point generic. In the original control, this function called the UTF-8 encoder 184,000 times, accounting for 3.86 million instructions in the encoder. LLVM accepts the same dynamic character without calling the encoder. A future optimization could prove the local four-byte buffer is never read and the encoded length cannot exceed four; it would apply to all characters.

## Compile compatibility

The first integrated candidate failed to compile `proptest 1.12.0`, which the control compiled successfully. In `Uniform::<i128>::new`, the first invalid IR appeared during stack-slot promotion: three 128-bit loads fed 64-bit parameters at a block join. The promotion logic capped integer slots at eight bytes. The fix in `3bc83d4` preserves both halves and keeps 128-bit scalars out of the two-word aggregate splitter. The regression exercises signed and unsigned values with nonzero high halves across the join. Replaying the original rustc invocation on `3bc83d4` compiled the crate successfully.

On the final pair (`c988f4d` → `3bc83d4`), both compilers passed **497/500** captured rustc invocations; there were no candidate-only failures. Both versions failed the same three crates: a dominance error in `darling_core` and a scalar copy type mismatch in `zerotrie` and `image`. Across the 497 comparable crates, summed median wall time was **420.826 s → 415.879 s (−1.18%)**, within the 2% budget, and summed median process CPU time was **579.876 s → 571.784 s (−1.40%)**. Each successful crate was compiled twice per version with the order reversed, eight backend threads and fresh output directories. Failures are included in the [per-crate results](parser-compile-top500.csv) and excluded from timing totals. The captured record index SHA-256 was `c4fed9047132e1bb5d819131d68125ffb1a7c0e3d206456c424f612f0ffc9895`; the control and candidate backends were `8eb0394a6834dc8234a3a34a4c96736f6b1725c0341371c7ef4c6140f3f4e385` and `646193f556aa228e964e920ced480afd5208493605c08c0966a94b70a400526d`.

## Comparison with the previously measured compiler

Before integrating #51, `76285f9` was tested against `9fdfb29`. In a separate confirmation run, semver’s paired wall time fell 4.72% (interquartile range −5.38% to −4.12%), retired instructions fell 4.39%, and cycles fell 5.95%. For serde_json the changes were −9.38% wall (−10.15% to −8.81%), −11.62% instructions and −10.27% cycles. The control drivers showed no clear wall-time change: httparse −0.78% (−1.85% to +1.11%) and adler2 +0.31% (−0.97% to +2.24%). These percentages compare the code from the original question, independently of any changes in upstream main.

## Reproduction

Use the [parser differential driver](scripts/parser-differential.rs) with stock Rust 1.94.1 on Linux x86-64. For each backend, compile the captured semver and serde_json libraries, then link the driver with stock rustc using `--edition=2021 -Cpanic=abort -Copt-level=2`, `--extern semver=<rlib>`, `--extern serde_json=<rlib>` and the same dependency search paths as the library build. Compare its stdout byte-for-byte across the two kfrc versions and LLVM. It exercises supported and rejected inputs, version matching, JSON output and error locations, including integer boundaries, truncated text, escapes and all 256 individual bytes in a JSON string.
