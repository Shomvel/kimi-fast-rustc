# Checked arithmetic on the success path

Relative to 990cb21, bd73d07 removes 17 calls from successful duration
parsing in humantime 2.4.0's `parse_unit`. The calls remain on overflow.
The workload retires 14.57% fewer instructions; elapsed time falls from
3.216× to 2.851× that of stock LLVM. The five-library cycle estimate
improves by 0.77%. The 15 primary drivers are flat in aggregate.

| Workload | Base / LLVM cycles | Candidate / LLVM cycles | Paired cycles (95% interval) | Paired wall (95% interval) |
|---|---:|---:|---:|---:|
| dur-format | 1.006× | 1.011× | −0.07% [−0.23, +2.06] | −0.08% [−0.25, +0.36] |
| dur-parse | 3.198× | 2.864× | −10.55% [−11.13, −9.91] | −11.29% [−12.34, −10.76] |
| ts-format | 1.229× | 1.229× | +0.04% [−0.23, +0.33] | −0.09% [−0.28, +0.08] |
| ts-parse | 2.243× | 2.243× | +0.06% [−0.10, +0.14] | −0.06% [−0.14, +0.06] |
| Five libraries | 1.536× | 1.526× | −0.77% [−0.91, −0.51] | −0.81% [−1.01, −0.65] |
| Primary, 15 drivers | 1.228× | 1.228× | −0.06% [−0.15, +0.06] | 0.00% [−0.26, +0.19] |

The separate 48-pair repeat on duration parsing measured −11.24% [−11.57, −10.93] cycles and −11.13% [−11.55, −10.64] wall time.

There is a small regression in serde_json: +0.38% cycles in the triples
and +0.75% [+0.10, +1.08] cycles, +0.41% [+0.01, +1.15] wall in a
48-pair repeat despite 0.011% fewer instructions. Only the code of
`VacantEntry::insert_entry` changed (608 to 606 bytes). A zero store
replaces a reload and register store, changing register assignments and
internal branch offsets. The cause of the cycle cost is unresolved.
Repeats for regex-syntax HIR and crc32fast measured −1.00% and −0.64%
cycles respectively. In five paired builds per Top20 crate, executable
sections shrank 0.87% (1,095,197 to 1,085,642 bytes); compile time was
inconclusive at +0.91% [−1.29, +2.57]. See [measurements](measurements.json).

## What changed

[Forwarding through Try](../result-forward-20261212/README.md) left
the checked arithmetic producer and a tag load. Two simplifications
let S-IR see through its option adapter: forward equal-width 64-bit
integer constants across stores and loads, and move private
[snapshots](../../../crates/kfrc-cfg-opt/src/forward/join_snapshot.rs)
to their single observing edge before threading an acyclic join.

The [producer analysis](../../../crates/kfrc-cfg-opt/src/checked_result.rs)
simplifies and caches small repeated callees, checking the actual S-IR
for unsigned checked add, subtract or multiply, the success stores and a
distinct overflow tag. On success, use the computed word directly.
On overflow, run the original producer to construct the complete error.
All 17 multiplications in the linked function now branch on overflow
after `mul`. Its symbol shrank from 4,412 to 4,176 bytes. This size
excludes separate cold symbols. A trial marking more blocks cold changed
inlining decisions and increased instructions by 3.4%; it was discarded.

The [x86-64 selector](../../../crates/kfrc-cfg-x64/src/isel/wide_edges.rs)
also handles a wide return whose only uses are a tag test and a full copy
on one edge. Both calls to `add_current` now test the return register
directly. Only the edge needing the full value stores the other words.
The three changes can be isolated with `KFRC_OPT_DISABLE` settings
`join_snapshot`, `checked_result` and `wide_return_edge`.

## Validation

Same AMD EPYC Linux x86-64 VM for all three arms, rustc 1.94.1 with
LLVM 21.1.8. As in the previous round, 18 balanced triples per workload
on one pinned CPU, wall timing separate from hardware counters. Median
paired ratios, geometric means within each library and then across
libraries, 95% bootstrap intervals over runs. Each ratio is estimated
separately. These workloads informed development. Do not combine absolute
times or multiply speedups across VMs.

504 workspace tests, 11 backend tests, 29 architecture checks and six
native differential checks passed, including 10,096 guard-page duration
inputs. All 15 primary outputs, 1,403 corpus lines and 16 checksums matched
LLVM. Top500 compatibility was not replayed. SHA-256 of
`git diff --binary 990cb21 bd73d07`:
`5475265191a0b0bfb003ff090c43274aec1f187672aca2b791f53dab82ac8c8e`.
