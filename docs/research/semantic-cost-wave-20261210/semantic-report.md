# KFRC inline cost model: paired E2B measurements

Baseline: `8bba656`. Candidate: semantic. Per-driver paired median ratios (candidate/baseline); suite summary is the equally weighted geometric mean. 15 original checksums validated in every compile and runtime sample. Build, wall clock, and hardware counters were run separately in the same x86-64 VM.

Top20 sum of emitted library executable sections: **-0.86%**; compile time (geometric mean of per-crate paired medians): **+0.25%**. Both arms emit zero executable bytes for cfg-if.

| Driver | Wall | Cycles | Instructions | Compile (library + driver) | Library .text | Driver .text |
|---|---:|---:|---:|---:|---:|---:|
| adler2 | -0.15% | -0.04% | -0.03% | -1.28% | +5.53% | +0.04% |
| base64 | +0.30% | +0.07% | +0.01% | +0.45% | +0.08% | +0.02% |
| crc32fast | -0.29% | +0.36% | +0.08% | +1.32% | +2.81% | +0.07% |
| fastrand | +1.82% | +2.44% | +3.30% | +0.02% | +0.00% | +0.01% |
| flate2 | +0.02% | -0.16% | -0.00% | +2.00% | +5.84% | +0.11% |
| hashbrown | -1.42% | -4.75% | -1.83% | -0.96% | +0.99% | +0.02% |
| httparse | -1.02% | -1.74% | +0.08% | +0.09% | +0.63% | +0.00% |
| itoa | -0.46% | -0.10% | -0.00% | -0.74% | +0.00% | -0.02% |
| memchr | -0.21% | -0.29% | +0.56% | -0.59% | -0.29% | -0.04% |
| percent-encoding | -1.70% | -1.74% | -1.46% | +1.29% | +1.86% | +0.01% |
| ryu | -0.04% | +0.16% | -0.00% | +0.44% | +0.00% | +0.00% |
| semver | -1.87% | -1.77% | -0.49% | +1.22% | +0.83% | +0.00% |
| serde_json | -2.19% | -2.77% | +1.35% | +1.04% | +3.81% | -0.34% |
| shlex | -4.40% | -3.99% | -1.37% | +1.82% | -1.22% | -0.05% |
| unicode-segmentation | -1.03% | -1.05% | -3.49% | -0.78% | -3.84% | -0.14% |
| **15 geomean** | -0.85% | -1.04% | -0.23% | +0.35% | +1.11% | -0.02% |

| Top20 | Base .text (bytes) | Candidate .text (bytes) | Compile |
|---|---:|---:|---:|
| hashbrown | 1619 | 1635 | -0.66% |
| syn | 498739 | 502089 | +0.57% |
| getrandom | 3466 | 3548 | +1.61% |
| bitflags | 9788 | 9822 | +1.23% |
| rand_core | 56 | 56 | -0.17% |
| rand | 16347 | 16759 | -1.15% |
| base64 | 36408 | 36437 | +1.08% |
| libc | 2810 | 2810 | +0.32% |
| quote | 25413 | 25525 | +0.47% |
| proc-macro2 | 141 | 141 | -0.57% |
| indexmap | 174 | 194 | -0.33% |
| thiserror | 205 | 205 | +0.27% |
| itertools | 3950 | 3984 | +0.64% |
| cfg-if | 0 | 0 | -2.42% |
| memchr | 23890 | 23821 | +0.61% |
| unicode-ident | 369 | 369 | -0.35% |
| serde | 7563 | 7408 | +0.88% |
| regex-syntax | 377790 | 364964 | +1.82% |
| rand_chacha | 33048 | 33052 | +2.31% |
| itoa | 2171 | 2171 | -0.95% |
