# x86-64 backend: loop, instruction and frame changes

The comparison baseline is `365fd6d` (#49). The four workloads and expected checksums are the ones from [the pair-producer experiment](pair-producer-runtime.csv). Timing comparisons below use newly built binaries on the same Linux x86-64 machine within each experiment. The older CSV identifies the workloads; its timings should not be divided into those from another machine.

## What changed

| Area | Behavior and limits |
| --- | --- |
| Coupled byte recurrences | A proven countdown with four independent lanes takes two unaligned 16-byte loads per wide iteration. The prefix uses bounded 16-bit local sums, widens to 32 bits for the running sums and leaves at least one original four-byte iteration for the exit values. Otherwise the compiler retains the original loop. Single-use scalar loads feeding XMM folds use SSE2; the fused byte-to-dword load requires SSE4.1. |
| Short scans | Bounded pointer loops can unroll through early exits that carry per-iteration values. Reference-bearing pairs are split in rustc's physical field order. Subword SROA requires a private initialized word, compatible integer accesses and a valid lifetime. Its shifts follow the x86-64 little-endian representation. |
| Stack and allocator | A static, aligned outgoing argument area is disjoint from locals and spills. Eligible functions can allocate RBP. Frame layout ranks local slot groups and colored spills while preserving alignment and overlap. The allocator can move spill edits independently on x86, propagate mirrors with a bounded worklist and fold an adjacent allocator-generated GPR reload when its result is dead. |
| Dispatch | Byte/word memory comparisons and tests retain exact load width. Switch lowering uses guarded value tables, bit tests, shared argument-carrying edges, jump tables or balanced ranges. Wide or irregular cases keep a comparison path. |
| Layout | The allocator and emitter can use different block orders. Static frequencies serve functions without measured counts. Short-branch slack bounds loop padding. Other changes move proven-dead edge copies, sink conditional loop calls and share repeated terminal cold-call argument setup. Only recorded standard Result::Err variants qualify for the dedicated return-path heuristic. |

## Runtime results

The measured compiler is `9fdfb2942b9e5fe638312ec7f1c46dfc09600ae9`. The control, candidate and stock Rust 1.94.1 (LLVM 21.1.8) compiled each workload and its driver on one 8-vCPU AMD EPYC Linux VM. Each invocation checked the original driver checksum. Runs were pinned to CPU 2 and orders were shuffled across all six permutations. Wall times are medians of 30 runs per arm with counters off; instruction and cycle counts use 18 separate runs per arm. Branch and L1I misses were sampled separately.

| Workload | Control ms | Candidate ms | LLVM ms | Wall change | Instruction change | Candidate / LLVM time |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| adler2 | 22.53 | 12.63 | 18.41 | −43.9% | −49.5% | 0.69× |
| httparse | 17.87 | 16.40 | 11.23 | −8.2% | −21.6% | 1.46× |
| semver | 14.15 | 14.05 | 8.03 | −0.7% | +0.5% | 1.75× |
| serde_json | 14.37 | 14.46 | 8.40 | +0.6% | −0.5% | 1.72× |

Adler beats the LLVM target on this input. Httparse gets faster but remains above the projected 1.15–1.25× LLVM time. Neither large parser reaches 1.20–1.30×: the interquartile range of paired wall changes crosses zero for both semver (−2.4% to +1.0%) and serde_json (−2.1% to +1.9%). For serde_json the linked text grows by 1,568 bytes and median L1I read misses rise from 31,312 to 49,361. The frame results below suggest investigating aggregate locals on its hot paths before further tuning spills.

[Aggregate metrics](x64-backend-runtime.csv) include IPC, branch and L1I misses, code size, binary hashes, checksums, and the library and driver build medians (seven builds per arm). [Individual runtime samples](x64-backend-runtime-samples.csv) retain the order within each set of runs; `base` is the control and `frozen` the candidate.

## Regression found by combining the passes

First, general promotion of an eight-byte word hid two independently produced u32 lanes in the adler2 recurrence. The scalar checksum remained correct, but the retired instruction count rose 135% against the XMM-load-only baseline. Preserving the pair in this case restored both vector loops. Conversely, subscripting one opaque eight-byte input as individual bytes remains profitable: the real httparse header-name scan reads one word and inspects its eight bytes without the two local stack slots or the inner back edge. These are different producer shapes.

For the frame change alone, sampling each of semver and serde_json 32 times per arm identified the five hottest crate symbols. In the [matched symbols](x64-frame-hot-symbols.tsv) (control `02cfc4f`, frame-only candidate `2d44b2e`), the total static allocator spill reads/writes were **7/8** in semver and **14/13** in serde_json, unchanged from the control. The sampled versions of serde_json's deserialize_any and visit_map each had an 8-byte spill area but 704 and 928 bytes of locals respectively. A frame-relative reference does not by itself establish an allocator spill.

## Replaying the correctness checks

On Linux x86-64 with Rust 1.94.1, rustc-dev, llvm-tools and rust-src installed, run `bash scripts/verify_all.sh` from the repository root. The scalar-abi suite includes direct and indirect calls into an assembly shim that checks stack alignment and argument placement. The frozen build passed 465 tests (279 workspace, 175 CLI and 11 backend), all 11 active native E2E suites and a selection from upstream rustc (six UI run-pass tests and four codegen fixtures checked by execution). The full upstream suite and LLVM FileCheck expectations were not run. The backend accepts panic=abort and rejects panic=unwind.

The [Adler guard-page oracle](scripts/adler-guard-page-oracle.rs) checks against independent scalar modular arithmetic at both ends of a protected buffer. Build the adler2 library with the candidate backend, and compile the oracle with the stock compiler. For example, with `BACKEND` and `ADLER_LIB_RS` pointing to the Linux backend library and captured crate source:

```bash
RUSTC_BOOTSTRAP=1 KFRC_BACKEND=cfg KFRC_VERIFY=1 rustc +1.94.1 --edition=2021 \
  --crate-type=rlib --crate-name=adler2 "$ADLER_LIB_RS" -Cpanic=abort -Copt-level=3 \
  -Zmir-opt-level=0 -Ctarget-feature='+sse2,-sse4.1,-avx,-avx2' \
  -Zcodegen-backend="$BACKEND" -o libadler2.rlib
rustc +1.94.1 --edition=2021 -Cpanic=abort -Copt-level=2 \
  --extern adler2=libadler2.rlib docs/research/llvm-mir/scripts/adler-guard-page-oracle.rs \
  -o adler-oracle
./adler-oracle
```

Repeat on a supporting CPU with `+sse4.1,-avx,-avx2` and `+sse4.1,+avx,+avx2`. Each arm checks 2,040 cases, including lengths around the checksum reduction boundary.
