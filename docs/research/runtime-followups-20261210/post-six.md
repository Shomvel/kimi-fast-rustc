# Runtime follow-ups to 6555c40

These three changes are incremental to the six optimizations in [the first round](README.md). Reported percentages compare with 6555c40, except where the pre-#50 build is named. The numbers below are for Linux x86-64 with Rust 1.94.1.

|Change|Reason for keeping it|Disable for a control build|
|---|---|---|
|Movemask scan layout|Place the miss path beside the pointer advance when it loops back to the same scan. In the combined binary memchr used 11.89% fewer cycles in a 48-pair repeat (95% paired interval −12.59% to −11.22%) despite retiring 3.27% more instructions.|scan_latch|
|Tag/payload predicate reuse|A scalar tag that selects 0 or 1 can branch on the original predicate. Within its uniquely reached arm, reuse the payload chosen by that predicate. Timestamp parsing used 11.44% fewer cycles in the combination; the isolated change saved 13.68% in a separate 48-pair repeat.|select_guard|
|Truncating stores on x86-64|A single-use integer truncation can write the low 8/16/32 bits directly. Four ANDs disappeared per 32-character base64 decode iteration. The isolated decode retired 4.24% fewer instructions; its cycles and wall-time intervals both included zero.|store_low|

Use comma-separated names in `KFRC_OPT_DISABLE` **when compiling with the backend**. For example, `KFRC_OPT_DISABLE=scan_latch,select_guard,store_low` produces the six-change baseline on the measured suite.

For the default combination, the primary (15 drivers) cycles estimate was +0.08% [−0.53%, +0.34%], and the holdout (16 workloads in 5 libraries) was −0.57% [−0.79%, −0.38%]. Each workload used 18 balanced triples with stock LLVM and the six-change baseline on the same CPU. Wall time and PMU were measured separately. Some holdout workloads informed selection. The results measure these workloads, not general Rust application speed.

The local payload-edge sinking experiment had no repeatable cycle benefit on top of stored-tag forwarding and the six other changes. Joining integer-literal facts at multiple predecessors worked in the differential test but did not hit a real join in the five instrumented libraries. Interprocedural slot coloring shrank six real frames but slowed reverse grapheme iteration by 2.09% [1.61%, 2.70%] in a 48-pair repeat. These experiments are not in the default pipeline.

## Reproduce the native oracles

Use the pinned Rust toolchain and a Linux x86-64 machine. Compile the same memchr and humantime library sources/flags with stock LLVM and the KFRC backend. With the matched rlibs and the backend shared library:

```bash
bash tests/runtime_scan_parse/run.sh "$backend" "$llvm_memchr" "$kfrc_memchr" "$llvm_humantime" "$kfrc_humantime"
bash tests/store_low/run.sh "$backend"
```

The first script checks all 56,320 search cases against a scalar reference, then compares both binaries and all 709,148 timestamp outcomes (including the concrete errors). The second checks 98,304 signed/unsigned, misaligned and adjacent-byte writes against independent C code. The timestamp caller is the same stock build for both libraries; the search test also compiles its Rust SIMD callers with the selected backend.

Two register-pressure experiments traced the remaining base64 stack traffic to its producers. Canceling the same-width integer span after the guarded increment reduced stores from 6 to 5 but added a load; short inputs took 2.87% more cycles in an independent 48-pair repeat. Comparing the actual per-edge values after machine SSA renaming removed a backedge store without adding a load (4 reads, 5 writes), but decode cycles were +0.03% on repeat. Neither is enabled.

All 31 default binaries matched the timed build; disabling all three changes matched the 31 baseline binaries. All 493 workspace tests passed, and 497 of 500 captured rustc commands succeeded. The failures (darling_core, zerotrie and image) matched the baseline; the 497 successful rlibs were byte-identical before and after adding the disable switches. Top500 checks compilation, not library runtime behavior.

Top20 executable sections shrank from 1,099,869 to 1,098,601 bytes (−0.12%). Five matched compilations per crate gave +0.76% compile time [−1.83%, +3.47%]. The full combination still uses 1.257× LLVM cycles on the primary suite and 1.507× on the holdout; duration parsing and regex HIR remain larger gaps. [Measured ratios, repeat runs and compatibility counts](post-six-results.json).
