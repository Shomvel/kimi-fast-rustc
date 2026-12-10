# Inline cost calibration on the AGY semantic baseline

The baseline is `2bdbe12` on `perf/agy-semantics-selected`; the new inliner is `a005c49` (experiment v7). Both use the previously selected Option/Result join simplification, layout-driven slot promotion, private empty cold-call removal and shared immutable tables. The experimental wide enum lowering from the [previous comparison](../agy-rust-semantics-20261210/README.md) remains excluded. Tables such as Unicode's InCB_Extend already passed the 1 KiB guard on this baseline; mutable, TLS, address-sensitive and relocation-bearing local data do not acquire a new exemption.

[Paired measurements](measurements.md): 15 original drivers, wall −0.29%, cycles −0.53%, instructions −1.53%; Top20 library text +0.53%. Semver is the largest runtime regression (+5.17%). Linux x86-64, 18 wall pairs and 10 independent PMU pairs per driver. See [build](build.json), [runtime](runtime.json), [PMU](counters.json), [Top20](top20.json), [machine code](machine-code.md), [candidate comparisons](candidates.md), and [validation](validation.txt). The source patch and both compiler digests are in [the manifest](source-and-backend.sha256). The committed compiler differs from the measured patch only in comments.

195 local tests passed across kfrc-body, kfrc-cfg-ir, kfrc-cfg-opt and kfrc-cfg. On Linux the fixed 15 checksums, 3,189 base64 cases, 66,430 shlex cases, 841 lines of semantic output and returning cold-call effects agreed. The full semantic-ir script still exits 1 on the baseline's union negative fixture.

## What changed the decisions

- Both graph snapshots now record whether a direct use is in a non-cold loop, the site count, and the number of distinct callers. Ordinary small helpers can receive a one-edge heat credit without acquiring the caller's loop budget. Cold and dispatch-arm checks still apply. Stage B runs before the forward pass moves the input's symbol and tables to its output.
- A bounded shared small loop can be considered at an ordinary site, where it pays 1.35 times the residual instruction cost. The admission ceiling is 400 IR instructions including the callee. Even low positive growth must pay; treating a traversal as free made a 26-byte regex-syntax destructor grow to 3,811 bytes on an earlier candidate.
- Stage C prices the incremental live frame and attenuates sole-site credit in large or wide-switch callers. CGSCC also declines to publish a prepared wrapper when it more than doubles, exceeds 100 instructions, and introduces at least four live slots. A later caller can still specialize its compact body. The pre-existing pair-argument preparation path retains its separate bound.
- The model credits indirect aggregate returns in loops. A returning cold call or explicit `cold_path` changes frequency accounting independently of structural cold exits. It can discount the residual work without erasing a side effect or implying that the code cannot return.
- Four uses from a single unrolled loop are distinguishable from four callers. Preparing a repeated, bounded `inline(always)` helper exposed code removable before pricing; changing the site-count cutoff alone left all four base64 calls intact.

## What the benchmark ruled out

[Decisions](decisions.json) count evaluation events across optimization rounds. [Linked machine code](machine-code.md) measures the resulting executable. Repeated evaluations are not four independent wins.

- HashMap::insert now absorbs hash_one. RawTable::find has a 46-instruction vector loop. It reaches Stage C, but adding an extra credit to force the merge changed hashbrown's retired instructions from about 4% below baseline to about 4% above. The final policy omits that credit.
- In base64 all four calls to decode_chunk_8 disappear. The caller grows from 502 to 1,053 machine instructions and from 159 to 477 stack references. The driver measurements, including the instruction counter, justify the tradeoff on this workload.
- serde_json's visit_map keeps a compact next_entry inline. Outlining it entirely produced a much smaller function but slowed the driver. In semver, shrinking matches_req to 452 instructions likewise lost cycles: 24 paired repetitions measured 3.16% more cycles than the 669-instruction version.
- PercentEncode::next reaches the continuous score instead of the fixed 28-point cap. Forcing it into multiple consumers grew the percent-encoding library by 36.40% with no repeatable cycle advantage in the 24-pair comparison. A small loop with three distinct callers receives no extra fusion credit in the final policy.
- itoa's two enc_16lsd summaries are MultiOrLargeLoop (142 live instructions). semver's numeric_identifier has a 19-instruction loop but 109 live instructions, no hint and six observed sites; several merged callers exceed 400. They retain their calls under the specified eligibility criteria.
