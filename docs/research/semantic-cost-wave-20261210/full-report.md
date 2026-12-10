# KFRC inline cost model: paired E2B measurements

Baseline: `8bba656`. Candidate: full. Per-driver paired median ratios (candidate/baseline); suite summary is the equally weighted geometric mean. 15 original checksums validated in every compile and runtime sample. Build, wall clock, and hardware counters were run separately in the same x86-64 VM.

Top20 sum of emitted library executable sections: **+4.93%**; compile time (geometric mean of per-crate paired medians): **+1.92%**. Both arms emit zero executable bytes for cfg-if.

| Driver | Wall | Cycles | Instructions | Compile (library + driver) | Library .text | Driver .text |
|---|---:|---:|---:|---:|---:|---:|
| adler2 | +0.15% | -0.03% | -0.03% | +3.39% | +5.53% | +0.04% |
| base64 | +0.25% | +0.27% | +0.01% | -1.60% | +0.08% | +0.02% |
| crc32fast | +0.89% | +0.07% | +0.08% | +7.64% | +2.81% | +0.07% |
| fastrand | +20.18% | +24.92% | +0.83% | +5.71% | -0.37% | +0.02% |
| flate2 | +0.39% | -0.17% | -0.00% | +0.55% | +5.04% | +0.34% |
| hashbrown | +2.64% | +11.14% | +6.36% | -0.40% | +0.99% | +1.20% |
| httparse | +0.35% | +0.54% | -0.06% | +1.62% | -0.07% | +0.00% |
| itoa | +1.49% | +2.19% | +4.80% | -1.18% | -2.81% | -0.02% |
| memchr | +1.76% | +2.48% | +2.31% | +3.88% | +3.67% | +0.06% |
| percent-encoding | +1.38% | +1.84% | +0.54% | -1.32% | +25.19% | +0.01% |
| ryu | +0.07% | -0.03% | +0.00% | -4.75% | +1.57% | +0.00% |
| semver | +3.46% | +5.16% | +0.34% | +1.06% | +1.96% | +0.11% |
| serde_json | +5.90% | +6.96% | +1.93% | +1.48% | +4.94% | +1.02% |
| shlex | -4.03% | -3.80% | -1.37% | -3.27% | -1.22% | -0.05% |
| unicode-segmentation | -1.84% | -1.90% | -3.29% | -2.17% | -2.10% | -0.14% |
| **15 geomean** | +2.08% | +3.11% | +0.81% | +0.66% | +2.83% | +0.18% |

| Top20 | Base .text (bytes) | Candidate .text (bytes) | Compile |
|---|---:|---:|---:|
| hashbrown | 1619 | 1635 | -0.52% |
| syn | 498739 | 551167 | +3.44% |
| getrandom | 3466 | 3548 | -0.57% |
| bitflags | 9788 | 9822 | -3.03% |
| rand_core | 56 | 56 | +3.59% |
| rand | 16347 | 16712 | +4.05% |
| base64 | 36408 | 36437 | +6.98% |
| libc | 2810 | 2810 | +1.12% |
| quote | 25413 | 26008 | -1.18% |
| proc-macro2 | 141 | 141 | +4.34% |
| indexmap | 174 | 194 | +3.67% |
| thiserror | 205 | 205 | +0.70% |
| itertools | 3950 | 3984 | -0.03% |
| cfg-if | 0 | 0 | +14.54% |
| memchr | 23890 | 24766 | -1.10% |
| unicode-ident | 369 | 369 | -2.01% |
| serde | 7563 | 8295 | -0.50% |
| regex-syntax | 377790 | 372075 | +1.77% |
| rand_chacha | 33048 | 35118 | +3.81% |
| itoa | 2171 | 2110 | +0.66% |
