# KFRC inline cost model: paired E2B measurements

Baseline: `8bba656`. Candidate: budget. Per-driver paired median ratios (candidate/baseline); suite summary is the equally weighted geometric mean. 15 original checksums validated in every compile and runtime sample. Build, wall clock, and hardware counters were run separately in the same x86-64 VM.

Top20 sum of emitted library executable sections: **+2.60%**; compile time (geometric mean of per-crate paired medians): **+0.48%**. Both arms emit zero executable bytes for cfg-if.

| Driver | Wall | Cycles | Instructions | Compile (library + driver) | Library .text | Driver .text |
|---|---:|---:|---:|---:|---:|---:|
| adler2 | +0.01% | -0.06% | -0.03% | -0.08% | +5.53% | +0.04% |
| base64 | +0.22% | +0.13% | +0.01% | -0.56% | +0.08% | +0.02% |
| crc32fast | +0.31% | +0.10% | +0.08% | +2.61% | +2.81% | +0.07% |
| fastrand | +2.02% | +2.57% | +3.30% | -1.87% | -2.24% | +0.01% |
| flate2 | -0.13% | +0.08% | +0.00% | +0.27% | +1.67% | +0.54% |
| hashbrown | -5.73% | -7.13% | +1.89% | +0.03% | +0.99% | +0.48% |
| httparse | +0.03% | +0.07% | -0.28% | +1.39% | -0.28% | +0.00% |
| itoa | +1.35% | +2.18% | +4.80% | +0.30% | -2.81% | -0.02% |
| memchr | +0.82% | +0.97% | +2.64% | +0.43% | +6.09% | +0.09% |
| percent-encoding | +1.70% | +1.84% | +0.54% | +2.94% | +25.19% | +0.01% |
| ryu | -0.50% | -0.13% | +0.00% | +0.83% | +1.57% | +0.00% |
| semver | -4.42% | -4.20% | +0.94% | +1.93% | -1.82% | -0.14% |
| serde_json | -0.10% | -0.26% | +1.29% | +0.75% | +4.21% | +0.10% |
| shlex | -5.43% | -5.30% | -1.37% | +1.23% | -1.22% | -0.05% |
| unicode-segmentation | -1.99% | -1.96% | -1.89% | -0.09% | -1.75% | -0.14% |
| **15 geomean** | -0.82% | -0.78% | +0.78% | +0.67% | +2.34% | +0.07% |

| Top20 | Base .text (bytes) | Candidate .text (bytes) | Compile |
|---|---:|---:|---:|
| hashbrown | 1619 | 1635 | -1.11% |
| syn | 498739 | 524430 | +3.47% |
| getrandom | 3466 | 3548 | -2.57% |
| bitflags | 9788 | 9822 | -0.01% |
| rand_core | 56 | 56 | +0.77% |
| rand | 16347 | 16567 | -1.07% |
| base64 | 36408 | 36437 | -0.29% |
| libc | 2810 | 2810 | +0.36% |
| quote | 25413 | 25553 | +1.35% |
| proc-macro2 | 141 | 141 | +3.69% |
| indexmap | 174 | 194 | -0.30% |
| thiserror | 205 | 205 | +2.33% |
| itertools | 3950 | 3984 | -1.00% |
| cfg-if | 0 | 0 | +0.62% |
| memchr | 23890 | 25345 | -0.11% |
| unicode-ident | 369 | 369 | -0.22% |
| serde | 7563 | 7420 | +0.98% |
| regex-syntax | 377790 | 377380 | +3.77% |
| rand_chacha | 33048 | 33083 | -0.95% |
| itoa | 2171 | 2110 | +0.17% |
