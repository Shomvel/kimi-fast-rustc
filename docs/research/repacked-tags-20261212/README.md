# Forward repacked success tags and shorten cursor lifetimes

In 18 balanced triples on the same VM, both primary base64 (−26.02%)
and 4 KiB decode (−10.05%) reached statistical parity with stock LLVM.
Their wall time ratios to LLVM were 0.993 [0.983, 1.018] and 0.996
[0.985, 1.022]. Short round trips improved 19.05% but still take
1.127× LLVM time; 4 KiB encode remains at 1.029×. Neither suite has
reached parity. The largest remaining gaps in this run were regex-syntax
HIR (1.899×), Unicode (1.874×) and AST (1.840×). The slowest primary
programs relative to LLVM were serde_json (1.538×), httparse (1.535×)
and Unicode segmentation (1.518×).

The table compares 03b548d to 58bc410 and includes every workload
whose executable changed. The remaining 26 workloads ran identical
executables in the base and candidate arms.

| Workload | Base / LLVM wall | Candidate / LLVM wall | Paired wall (95% interval) | Paired cycles (95% interval) |
|---|---:|---:|---:|---:|
| base64:decode | 1.107× | 0.996× | −10.05% [−11.38, −8.71] | −10.46% [−11.61, −10.29] |
| base64:encode | 1.029× | 1.029× | −0.52% [−1.17, +0.25] | −0.15% [−0.94, +0.11] |
| base64:short | 1.386× | 1.127× | −19.05% [−20.48, −18.19] | −18.62% [−19.35, −17.89] |
| adler2 | 0.664× | 0.660× | +0.65% [−1.94, +3.91] | +0.65% [−1.45, +2.05] |
| base64 | 1.339× | 0.993× | −26.02% [−26.62, −25.02] | −29.23% [−29.89, −28.72] |
| Five libraries | 1.337× | 1.310× | −1.83% [−2.32, −1.33] | −2.03% [−2.27, −1.82] |
| Primary, 15 drivers | 1.198× | 1.175× | −1.81% [−2.26, −1.39] | −2.23% [−2.49, −2.00] |

## Separate 48-pair repeats

| Workload | Paired wall (95% interval) | Paired cycles (95% interval) | Instructions |
|---|---:|---:|---:|
| base64:decode | −9.45% [−11.18, −7.81] | −10.80% [−11.22, −10.60] | −10.577% |
| adler2 | +0.02% [−0.90, +1.02] | +0.36% [−0.50, +0.85] | −0.002% |
| base64 | −25.14% [−25.54, −24.34] | −27.67% [−27.79, −27.41] | −22.758% |
| base64:encode | −0.52% [−1.89, +1.34] | −0.17% [−0.65, +0.10] | 0.000% |
| base64:short | −18.71% [−19.28, −17.14] | −17.82% [−18.77, −16.71] | −11.946% |
| humantime:dur-parse | +0.10% [−0.82, +2.50] | −0.07% [−0.30, +0.23] | 0.000% |

The gains on primary base64, long decode and short inputs reproduced in both wall time and
cycles. The 18-triple run also flagged duration parsing (+2.06% cycles).
It used the same file and inode for both arms and the repeat found
no clear difference.

Top20 executable sections shrank 3,115 bytes, from 1,069,098 to
1,065,983 bytes (base64 −2,992 and syn −123). Five paired compile
runs were inconclusive (+0.25%, interval −2.82% to +2.62%).

## Success paths through a repacked tag

After inlining, a `Result<(), DecodeError>` can be represented by a
byte tag and four pieces of a residual. The field widths used to
write that residual need not match the widths used to read it. In
base64 0.22.1 one load at offset 1 spans four writes. Forwarding one
field at a time cannot remove it.

[Tag path forwarding](../../../crates/kfrc-cfg-opt/src/forward/tag_path.rs)
looks at both tests. The first chooses the arguments of a common block.
That block compares the incoming tag again. When an incoming constant
or a directly preceding store proves which edge wins, and the selected
edge supplies the next known tag, the predecessor can go straight to
the continuation. The proof checks all uses, the scratch slot's full
read footprint, dominance, target features and lifetime markers. The
other paths still construct the original residual. For a discriminant
test with just one consumer edge, the pass can also put the whole
private pack on that edge. No type names or tag numbers are built in.

This alone was **not** enough. In a2 the five hot tag round trips
disappeared and `decode_helper` shrank from 5,666 to 3,337 bytes, but
the 32-byte loop spilled the accumulator in two of its four groups.
Stack references rose from 10 to 31. Long decode regressed 7.48%
despite short inputs improving 14.22%.

[The arithmetic reducer](../../../crates/kfrc-cfg-opt/src/forward/reduce.rs)
now proves that `(i + delta) * k - i * k` is `delta * k` at the
original unsigned width. This identity also holds across wraparound.
It preserves comparisons of the original endpoints. With the distance
fixed, four internal bounds checks disappear. The loop drops from
246 instructions in the baseline (263 in a2) to 222 with **no stack
references**, and the function to 2,831 bytes. In the 12-pair pilot
a3/base improved long decode 11.30% and short inputs 15.37%.
Placing a residual only on its consuming edge in `decode_suffix`
(a5/a3) saved another 1.46% on short inputs, at a cost of 34 bytes.

## Pointer fills

The primary suite uses base64 0.23.1. The driver monomorphizes
`decode_vec::inner`. Before the change, its byte initialization loop
accounted for much of that function's 18.49% share of primary PC
samples. Unrolling merged four byte stores but left four consecutive
increments of the same register.

[Pointer fill recognition](../../../crates/kfrc-cfg-opt/src/loops/pointer_fill.rs)
handles a rotated loop carrying a pointer, a unit-step counter and
an optional logical length. The entry comparison proves a positive
trip count, and each exit argument is reconstructed from its initial
value and the exact trip count. The only memory action in the loop
must be one invariant byte store. In this driver the final byte store
outside the loop stays in place. The loop becomes a call to `memset`.
The a6/a5 pilot measured −12.29% wall, −12.68% cycles and −9.69%
instructions on primary base64. All 19 other executables were identical.

## L-IR and register pressure

The primary decoder also carries a runtime output offset.
[Scaled induction reduction](../../../crates/kfrc-cfg-opt/src/loops/scaled_iv.rs)
uses that argument as the seed for `base + i*k` and feeds the already
computed next endpoint back into the loop. The proof requires the
same unit update on every latch. The bounds and overflow tests stay.
This removes a multiply by 24, but not all stack traffic. The final
[scheduling change](../../../crates/kfrc-cfg-opt/src/fsched.rs)
moves a one-use next-cursor address from a dominating loop header to
its backedge block. This avoids keeping two input pointers live across
32 possible error exits.

| Primary decode_complete_quads | Linked bytes | Main loop instructions | Stack reads | Stack writes | Paired primary wall vs previous |
|---|---:|---:|---:|---:|---:|
| 03b548d, baseline | 5,236 | 295 | 31 | 34 | — |
| a6, before these L-IR changes | 2,591 | 285 | 31 | 30 | — |
| a8, carry scaled endpoint | 2,509 | 267 | 21 | 23 | −4.96% |
| a9, delay cursor update | 2,207 | 222 | 0 | 0 | −10.12% |

Stack counts are static frame-relative references in the main loop,
not dynamic spill counts or claims about the whole function. a10
tightened the guards and extended regression coverage. Its 20 linked
executables matched a9 byte for byte.

## Other trials

The exploratory comparisons used 12 pairs and are not additive.
Clearing bits with a complemented mask (a1) improved short inputs
1.60% but grew the helper and changed two unrelated programs. The
compact byte comparison (a4/a3) removed 96 instruction bytes in one
loop but none of the four wall intervals excluded zero. Selecting
LEA for multiplies by 3, 5 and 9 (a7/a6) had no conclusive wall win
in seven workloads and cost 5.63% cycles on percent-encoding. These
three trials are excluded.

## Validation

All arms ran on one AMD EPYC Linux x86-64 VM, rustc 1.94.1 with
LLVM 21.1.8. For each of 31 workloads, time and hardware counters were
measured separately on a pinned CPU, using 18 triples with each of the
six orders occurring three times. Ratios are independently estimated
paired medians. Suite results use geometric means, first within each
library, then across libraries. Intervals are 95% bootstrap estimates
over runs. These workloads informed development. Compare arms within
this round, not absolute times or ratios across VMs.

515 workspace tests, 11 backend tests, 29 architecture checks and
six existing native differential checks passed. All 15 primary outputs,
1,403 corpus lines and 16 workload checksums matched LLVM. Top500
compatibility was not replayed.

* Compile [oracle.rs](../../../tests/base64_guard/oracle.rs) with
  stock `rustc --edition 2021 -Cpanic=abort -O --extern base64=PATH`
  for each base64 0.22.1 rlib. Both input and output end at guard pages.
  Invalid bytes, padding, truncation and undersized buffers are checked
  at every position. Status and destination bytes (including partial
  writes and a leading canary) matched across 26,973 lines.
* Compile [resize.rs](../../../tests/base64_guard/resize.rs) with each
  backend, `--edition=2021 -Cpanic=abort -Copt-level=3 -Ccodegen-units=16
  -Zmir-opt-level=0` on Linux x86-64 with `RUSTC_BOOTSTRAP=1`. The
  6,480 cases check prefixes, fill values, spare capacity, reallocation
  and shrinking. All 1,074,816 output bytes matched. The candidate's
  linked resize implementation calls memset.

See [measurements](measurements.json) for all comparisons, input hashes,
compiler and executable fingerprints. SHA-256 of
`git diff --binary 03b548d 58bc410 -- crates tests`:
`88aeb2c0e0e90a5497562eb8aac203ba54a32538aa9b818444914827ba004411`.
