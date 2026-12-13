# Forward wide Result success reads in S-IR

Compared with 895be50, bea16f6 removes all 28 `Try::branch` calls in
humantime's `parse_unit`. Duration parsing takes **16.14% fewer cycles**,
16.37% less wall time and retires 9.90% fewer instructions. The cycle
ratio to stock LLVM falls from **3.173× to 2.649×**. Only humantime's
executable changed. The other three humantime workloads show no clear
change. All 15 primary drivers and the other four libraries were
byte-identical between the two KFRC builds.

| Workload | Base / LLVM cycles | Candidate / LLVM cycles | Paired cycles (95% interval) | Paired wall (95% interval) |
|---|---:|---:|---:|---:|
| dur-format | 1.103× | 1.105× | +0.17% [−3.58, +1.51] | −0.58% [−1.74, +3.03] |
| dur-parse | 3.173× | 2.649× | −16.14% [−17.03, −15.35] | −16.37% [−19.85, −15.06] |
| ts-format | 1.236× | 1.233× | +0.23% [−0.17, +1.45] | −0.56% [−1.87, +0.08] |
| ts-parse | 2.284× | 2.297× | +0.14% [−0.14, +0.57] | +0.19% [−0.46, +1.12] |
| Five libraries | 1.488× | 1.474× | −0.96% [−1.26, −0.67] | −1.10% [−2.53, −0.52] |
| Primary, 15 drivers | 1.250× | 1.251× | +0.11% [−0.17, +0.33] | −0.03% [−0.62, +0.74] |

The separate 48-pair repeat on duration parsing measured −15.87% [−16.59, −15.55] cycles and −16.29% [−18.30, −15.22] wall time.
The httparse wall estimate was +2.94% in the triples and +1.42%
[+0.39, +2.09] in the repeat. Both KFRC arms executed the very same
inode for that workload; this difference cannot be attributed to a code
change. Across five paired builds of each Top20 crate, executable sections
totalled 1,095,197 bytes in both builds and the compile time estimate was
−0.77% [−2.87, +2.37], inconclusive. See the
[measurements and fingerprints](measurements.json).

## What S-IR can remove

A large `Result` crosses a call boundary by address. In humantime 2.4.0,
`Parser::parse_unit` used 114 stack slots before inlining. The general
inliner rejected `Try::branch` on its frame/slot budget; scalar promotion
also cannot handle this 48-byte object. But the caller observes only part
of the output on success.

```text
before                                    after
producer(&result, ...)                    producer(&result, ...)
copy(&arg, &result, 48)
branch(&flow, &arg)
if load64(&flow) != K:                    if load64(&result) != K:
    copy(&residual, &flow, 48)                copy(&residual, &result, 48)
    ... FromResidual ...                      ... FromResidual ...
else:                                     else:
    use(load64(&flow + 8))                    use(load64(&result + 8))
```

[The pass](../../../crates/kfrc-cfg-opt/src/result_forward.rs) runs before
early SROA. It inspects a direct callee's S-IR, never its symbol spelling.
The callee must preserve the tag and optional payload word on the short arm
and transfer every word to its original offset on the full arm. The key
`K` comes from matching the two comparisons and the tag store, not from a
fixed Rust discriminant. The caller must have private slots, no other
observers of the output, and no intervening writes. The error copy and
payload load need single-entry blocks; unit success needs no read and may
join another path. The pass extends the source lifetime and removes two
temporaries per site. No global inline limit changes.

In the linked `parse_unit`, 26 `Result<u64, Error>` and two
`Result<(), Error>` calls to `Try::branch` disappear. Static calls fall
from 61 to 33 (excluding the jump table), symbol size from 6,848 to 4,412
bytes, S-IR slots from 114 to 58 and the prologue's stack reservation from
5,032 to 2,440 bytes. For example, after `OverflowOp::mul`, three 16-byte
copy pairs, a call and six register stores become a tag comparison on the
original slot followed by one load at offset 8 on success.

The proof currently covers loop-free callers, 24–64 byte, word-aligned
results and the two observed success shapes. It does **not** eliminate the
producer's return place or the tag check. Checked arithmetic still has to
produce a result. In particular, the optimized S-IR for `OverflowOp::mul`
still contains the `Option` join and the error-value drop path from
`ok_or`. Eliminating that work would need a separate proof of the active
variant and its drop effects. The linked `add_current` caller also still
stores six return registers before testing the tag. The x86-64
[call selector](../../../crates/kfrc-cfg-x64/src/isel/call.rs) materializes
every word of a wide register return. Testing its first register and
deferring the remaining stores to the error edge is a separate opportunity.

## Reproduction

Use `KFRC_OPT_DISABLE=result_forward` to disable this pass or
`KFRC_PRINT_AFTER=result_forward` to inspect successful rewrites.
The [unit tests](../../../crates/kfrc-cfg-opt/src/result_forward_tests.rs)
use a different tag and a 32-byte layout. They also exercise mismatched
tags and offsets, pinned reads, side effects, aliases, extra observers
and shared successors.

```bash
cargo test -p kfrc-cfg-opt result_forward
bash tests/duration_parser/run.sh "$llvm_humantime_rlib" "$kfrc_humantime_rlib"
```

The Linux x86-64 AMD EPYC test VM used rustc 1.94.1 and LLVM 21.1.8.
The baseline was [the previous round](../length-dispatch-20261212/README.md)
including its documentation. `git diff --binary 895be50 bea16f6` matches
the measured patch (SHA-256
`c6690b1b39ba0981b9d2615bf7dbc3e70a6c9e40d797472b06c5d4a5bd16fe2f`).
No timing data is combined across VMs.

One pinned CPU, 18 balanced triples per workload, hardware counters
separate from wall time. We report the median paired ratio, then geometric
means within each library and across libraries. Each comparison is
estimated independently. Intervals are 95% bootstrap intervals over runs
of these fixed workloads. Only the library backend changes for the
[five-library suite](../../../tools/llvm-parity-suite/suite.json).
These inputs informed development.

500 workspace tests, 11 backend tests and 29 architecture checks passed.
All 15 primary outputs, 1,403 corpus lines and 16 workload checksums matched
LLVM. The [duration oracle](../../../tests/duration_parser/oracle.rs)
also matched on 10,096 guard-page inputs including overflow, invalid units
and fractional values. Top500 compatibility was not replayed.
