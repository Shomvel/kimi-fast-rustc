# Rust semantics: which changes reach the executable?

The comparison is from `365fd6d` to `382f18e` on one AMD EPYC 9Y24 host, rustc 1.94.1 / LLVM 21.1.8. Both backends and LLVM compiled the original libraries and drivers without source changes. Per workload, we took the median paired ratio over 24 interleaved elapsed-time samples and 12 separate PMU samples on the same core. Ratios below are geometric means over workloads; lower is better. Library/driver and Top20 library compilation were timed independently over three builds per arm.

| Ratio | 15 elapsed | Cycles | Instructions | Library + driver build | Top20 library build |
|---|---:|---:|---:|---:|---:|
| Baseline / LLVM | 1.3670 | 1.4029 | 1.5492 | 0.8513 | 0.7995 |
| Candidate / LLVM | 1.3338 | 1.3652 | 1.5102 | 0.8510 | 0.8019 |
| Candidate / baseline | 0.9739 | 0.9701 | 0.9748 | 0.9996 | 1.0030 |

See [all 15 drivers](drivers.csv), [summary](summary.json), and [per-round samples](samples/). The main regression is crc32fast: elapsed +4.35%, cycles +5.25%, instructions +1.18%. The change in retired instructions rules out attributing the regression entirely to entry alignment. Individual timing differences on this host do not generalize to all CPUs.

## Changes in this branch

- 64-byte entry alignment for hot-section or SIMD functions. Other loops keep 32 bytes. The user override still wins. In the isolated alignment experiment all 207 non-empty hot sections received 64-byte alignment; the old override covered 158.
- Use recorded field offsets for two fully covered 8-byte fields, including a reference, in a 16-byte aggregate store. A raw read does not erase a proved property of uniformly typed reaching stores; mixed and undefined writes still require a neutral join representation. No array, SIMD, or arbitrary padding splitting.
- Thread variant tests past joins that pass scalar literals, without confusing parallel edges to the same destination. The stand-alone experiment reduced Unicode word-category code from 159 to 125 instructions and bounds panic calls from three to one.
- Only remove an unused direct call with no arguments when its internal cold definition is provably empty and returns unit. Non-empty or externally defined calls keep their effects.
- Share immutable unnamed literal tables through inlining and recognize indexed reads. Writable, thread-local, relocated and address-sensitive objects do not qualify. The final Unicode driver lost both direct calls to InCB_Extend and retained a single 3,016-byte table.
- Refine subsequent computations in the same block after an unsigned integer Assume. Preserve the non-ZST slice length bound through `x - x % k` with a known nonzero divisor. In itoa the inferred upper bound became 200; in base64 it became 9,223,372,036,854,775,806. These facts by themselves did not produce a base64 speedup.
- At the return boundary, sink plain, single-use loads from a local enum slot to the edge that passes them. A store, lifetime end, or call between the snapshot and the branch prevents the rewrite. The callee and calling convention stay unchanged. In base64 the helper was already constructing its error on failure; the caller was reading the entire 16-byte result before checking its tag. Four calls now skip 60 bytes of payload loads per 32 bytes of successful input. Against the immediate parent, the original driver improved 2.67%; early errors stayed flat and late errors improved 5.40%. The [distribution-specific comparison](edge-summary.json) isolates this change. The [ELF comparison](parent-elf.json) identified no change to the other 14 drivers.

## Independent experiments

The broader approaches were implemented and measured separately; their results do not add to the measured change above.

| Candidate | Deciding evidence |
|---|---|
| Small enum SSA at MIR construction | Two distinct correctness issues had to be fixed: an outer enum tag used as the nested payload tag, and unsigned 255 used in place of signed Ordering::Less. The corrected narrow candidate passed 20,000 differential rows but added 4.57% elapsed in semver and 2.29% in serde_json. Retain threading independently. |
| 8-byte integer field splitting | fastrand retired 3.30% more instructions in the isolated split. |
| Byte demand, typed Move and MaybeUninit | A mask indexed past the first 64 bytes lost writes in large slots. After guarding the entire slot and both lifetimes, the 147,456-byte boundary oracle matched LLVM. Fifteen-driver instructions improved only 0.03%. The unfixed version is unsound. |
| Frozen call protector | A cross-crate probe reduced the borrowed field from two loads to one; an adjacent mutable field still reloads. Thirteen of fifteen driver ELFs were unchanged. Extending a field borrow into a permanent frozen domain was separately disproved by a snapshot returning 7 instead of 41. |
| Field relay and cross-block slot reuse | The percent-encoding field-relay regression persisted with aligned entries. Slot reuse shrank the httparse request frame from 408 to 360 bytes but left all three measured JSON frames unchanged; compile time increased 2.29%. |
| General cold layout and private argument promotion | Keep cold-call elimination separate from broad layout changes. Promoting a private read-only scalar field changes the calling convention at the input boundary; 4 semver and 11 serde_json callees qualified, but all three tested drivers and 626 library code sections were byte-identical. |
| ASCII comparison chains | A four-byte whitespace test in httparse did fold. Against the mask-plus-shift implementation, native BT retired 0.19% fewer instructions but increased elapsed time 1.08%. This instruction selection change is not enabled here. |

## Correctness and reproduction

The 15 original checksums matched at every build, and the scalar-ABI and storage-representation suites passed. The semantic driver produced 841 identical lines with LLVM and both semantic modes. The full semantic-ir script still exits 1 at a historical assertion requiring union compilation to fail: both baseline and candidate successfully compile that fixture. This was not counted as a passing test.

A common LLVM harness linked to each Unicode library produced identical 8,896,512-byte results over all 1,112,064 Unicode scalars. The separate [decode oracle](https://github.com/Shomvel/kimi-fast-rustc/blob/e1f9ed6/docs/research/runtime-gap-20261209/decode_oracle.rs) covered 3,189 input, byte-error, and output-capacity combinations including buffer contents and sentinels; the three outputs shared SHA256 `dca7e043b4f865ef37272434b58854f80b874c58b64e73d3d647e9948c97a582`. The earlier 2.93× to 1.43× base64 result changed the source library's error protocol and is not the measured benefit of this backend change.

The sample files store raw per-arm build hashes, elapsed times, cycles and instruction counts. For focused source tests run `cargo test --locked -p kfrc-cfg-opt --lib` and `cargo test --locked -p kfrc-cfg --test stage7_rust_semantics --test stage6_inline_policy --test stage5_program_graph --test backend_v3_m5`.
