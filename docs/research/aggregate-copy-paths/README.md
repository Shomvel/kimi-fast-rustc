# Aggregate copy optimization

[Selected 901994a full report and independent repeats](shared-exit/report.md) · [production ELF identities](shared-exit/binary-controls.json) · [477 workspace tests](shared-exit/workspace-tests.json).

The selected implementation keeps a shared return for copies that x86 lowers inline and splits it only when the edge avoids an out-of-line copy. This restores the original Unicode and short-base64 executables, while retaining the optimized semver and serde_json executables byte for byte. These controls connect the exact historical assembly below with the final revision. The code and test commits are separate; the test commit changes only test fixtures and assertions.

## Rejected intermediate e72d816

[Measured suite and independent repeats](report.md) · [paired runtime and hardware counters](results/formal-direct/) · [compile and code size](compile.json) · [source identities](source-identity.json) · [477 workspace tests](workspace-tests.json).

**Decision:** Do not enable this combination. Unicode reverse rose 3.51% in cycles [2.43, 4.25] and 3.23% in wall time [2.45, 4.16] on its independent 48-pair repeat, beyond the 2% per-workload regression limit. The 15-primary and 16-holdout cycle intervals both span zero.

The benchmarked revision is e72d816; a61dc9b is the base. Linked instrumented and normal ELF hashes match for the [base](ir/signature-mapped-elf.json) and [candidate](ir/direct-elf.json). In semver's comparator, base bb66 stages 56 bytes into one local and 80 into another; bb73 writes 80 bytes to the caller. The final success edge builds the adjacent fields in place and publishes just 80 bytes in bb66. Other return edges still use bb73. In serde_json, two new-key branches read the tag from the producer before ending the unused destination lifetime; the path that needs the bytes still takes its snapshot. See the [final IR](ir/) and [annotated addresses / static counts](assembly/metrics.json).

The additional field-construction change was also measured independently against the two-change build, using the same workload, VM and fixed executable path: [18 matched triples](pilots/direct-vs-late.json). Semver cycles fell 1.86% [0.94, 3.73] and instructions 0.279%; serde_json's complete ELF stayed identical. Standalone [return](pilots/lifetime.json), [discard](pilots/discard.json), [late scheduling](pilots/late.json), and [direct construction](pilots/construct.json) measurements have different reference arms; do not add their percentages. The [rejected early combination](rejected-early/report.md) moved a shared return before inlining and regressed short base64. The final combined build preserves that holdout driver byte-for-byte.

Unicode reverse is sensitive to return layout. Among 647 named, nonempty text symbols in its held-out driver, [only one is_boundary body changed](unicode/symbols.json). A copy path saves two stack reads and two writes; a different path, still copying the same 16 bytes, adds a jump to the shared epilogue. The discarded-copy-only binary equals the baseline and the early, late and final combined binaries for this driver are identical. The two earlier 48-pair repeats are preserved [separately](unicode/prior-repeats.json); the final report gives the independent repeat on the selected revision.

The JSON files contain original samples, not measurements reconstructed from summaries. From this directory run `python3 formal-summary.py` and `python3 compile-ci.py` to recompute suite intervals and compilation aggregates. The 31 individual workloads, rather than 31 independent libraries, comprise a 15-driver primary suite and a 5-library holdout with 16 workloads.
