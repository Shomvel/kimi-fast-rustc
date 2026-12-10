# e72d816 formal validation against a61dc9b

Production Linux x86_64 on one HK E2B sandbox, Rust 1.94.1 / LLVM 21.1.8. The 15 primary drivers and libraries change backend together. For five holdout libraries, the driver always uses LLVM; all 1,403 corpus lines and 16 workload checksums are checked against the stock reference. All three arms are measured at the same path on CPU 2 using 18 matched triples for each of wall and PMU separately. Each permutation of the three execution orders occurs three times. Primary wall is elapsed process time; holdout wall is the checked workload timer. PMU is whole process. Negative percentages mean less time/cycles/instructions.

First take the median within-case paired ratio. Aggregate with equal weight per workload within a library, then equal weight for each library. The 95% paired bootstrap intervals use 4,000 resamples within each fixed workload.

|Suite / comparison|Wall|Cycles|Instructions|
|---|---:|---:|---:|
|primary direct/base|+0.07% [-0.42, +0.87]|-0.25% [-1.20, +0.40]|-0.09% [-0.09, -0.09]|
|primary direct/llvm|+25.77% [+24.78, +26.56]|+28.67% [+27.35, +29.77]|+36.71% [+36.70, +36.71]|
|primary base/llvm|+25.30% [+24.55, +26.51]|+28.99% [+28.24, +30.18]|+36.83% [+36.83, +36.83]|
|holdout direct/base|-0.34% [-0.85, +0.23]|-0.46% [-1.06, +0.52]|-0.20% [-0.20, -0.20]|
|holdout direct/llvm|+61.78% [+60.88, +63.10]|+62.56% [+61.23, +64.20]|+47.86% [+47.86, +47.86]|
|holdout base/llvm|+61.81% [+60.96, +63.35]|+62.14% [+60.68, +63.70]|+48.16% [+48.16, +48.16]|

Top20 executable section total: 1,087,348 → 1,086,044 bytes (-0.120%). Top20 compile time, 5 balanced pairs/crate: +0.54% [-2.07, +3.15]. Primary compile time (library + driver, 3 pairs/crate): +1.46% [-0.49, +4.05].

|Workload|Wall|Cycles|Instructions|Identical ELF / .text|
|---|---:|---:|---:|---:|
|holdout:unicode-segmentation:graphemes-rev|+4.37% [+1.02, +7.91]|+3.87% [+1.04, +5.27]|+0.14% [+0.14, +0.14]|False / False|
|holdout:base64:decode|+1.14% [-0.76, +4.69]|+0.02% [-0.78, +2.09]|-0.00% [-0.00, +0.00]|True / True|
|primary:semver|-1.76% [-3.39, -0.90]|-4.17% [-8.54, -3.17]|-1.01% [-1.01, -1.01]|False / False|
|primary:serde_json|-0.54% [-1.44, -0.28]|-1.24% [-1.87, -0.90]|-0.30% [-0.30, -0.30]|False / False|
|primary:adler2|+0.01% [-2.44, +0.49]|+0.24% [-2.45, +1.32]|+0.00% [-0.00, +0.00]|True / True|
|primary:base64|+0.23% [-1.62, +4.06]|-1.17% [-7.91, +1.02]|-0.01% [-0.02, -0.00]|False / False|
|primary:crc32fast|+0.18% [-1.11, +2.17]|-0.22% [-0.69, +0.11]|+0.00% [-0.00, +0.00]|True / True|
|primary:fastrand|+0.77% [-4.54, +5.25]|+0.32% [-0.93, +6.37]|-0.00% [-0.00, +0.00]|True / True|
|primary:flate2|+1.09% [+0.08, +10.32]|+0.27% [-0.70, +1.00]|-0.00% [-0.00, -0.00]|False / False|
|primary:hashbrown|-0.67% [-2.19, +0.62]|+0.97% [-7.75, +4.36]|-0.00% [-0.00, +0.00]|True / True|
|primary:httparse|-0.10% [-3.38, +0.63]|-0.32% [-0.63, -0.07]|-0.12% [-0.12, -0.12]|False / False|
|primary:itoa|+0.32% [-1.33, +1.52]|-0.16% [-0.25, +0.01]|-0.00% [-0.00, +0.00]|True / True|
|primary:memchr|+0.10% [-0.72, +1.48]|+0.56% [-1.12, +2.28]|+0.00% [-0.00, +0.00]|True / True|
|primary:percent-encoding|+0.99% [+0.23, +2.33]|+0.27% [-0.13, +2.09]|+0.00% [-0.00, +0.00]|True / True|
|primary:ryu|-0.37% [-2.03, +1.08]|+1.74% [-2.66, +7.55]|-0.00% [-0.00, +0.00]|True / True|
|primary:shlex|-0.38% [-1.70, +0.05]|-0.86% [-3.61, +0.63]|-0.00% [-0.00, +0.00]|True / True|
|primary:unicode-segmentation|+1.18% [-0.90, +3.32]|+0.13% [-3.23, +1.40]|+0.10% [+0.10, +0.10]|False / False|
|holdout:semver:parse|-0.17% [-1.90, +0.37]|+0.20% [-2.82, +1.57]|+0.00% [-0.00, +0.00]|False / False|
|holdout:semver:req|-6.74% [-7.41, -3.34]|-9.29% [-15.82, -2.78]|-1.82% [-1.82, -1.82]|False / False|
|holdout:semver:identifier|+0.55% [-0.94, +2.35]|+1.52% [-0.28, +8.69]|+0.00% [-0.00, +0.00]|False / False|
|holdout:regex-syntax:hir|-0.87% [-1.85, -0.41]|-0.29% [-1.66, +1.57]|-0.43% [-0.43, -0.43]|False / False|
|holdout:regex-syntax:ast|-3.76% [-6.01, -1.82]|-0.90% [-2.67, +1.42]|-0.85% [-0.85, -0.85]|False / False|
|holdout:regex-syntax:unicode|+0.29% [-0.57, +2.87]|-0.24% [-0.56, +0.21]|-0.06% [-0.06, -0.06]|False / False|
|holdout:base64:encode|-0.62% [-4.45, +1.52]|-1.19% [-5.44, +0.22]|+0.00% [-0.00, +0.00]|True / True|
|holdout:base64:short|+0.46% [-1.69, +3.14]|+0.24% [-0.26, +8.73]|-0.00% [-0.00, +0.00]|True / True|
|holdout:unicode-segmentation:graphemes-mixed|-0.02% [-1.05, +2.25]|-0.64% [-1.53, +0.06]|+0.00% [-0.00, +0.00]|False / False|
|holdout:unicode-segmentation:graphemes-ascii|-1.12% [-2.29, +1.90]|-0.07% [-0.40, +5.44]|+0.00% [-0.00, +0.00]|False / False|
|holdout:humantime:dur-parse|+1.59% [-0.60, +4.01]|+1.23% [+0.31, +3.49]|+0.00% [-0.00, +0.00]|True / True|
|holdout:humantime:dur-format|+0.30% [-0.25, +1.28]|-0.42% [-4.40, +0.29]|+0.00% [-0.00, +0.00]|True / True|
|holdout:humantime:ts-parse|+0.79% [-1.90, +3.08]|-0.03% [-0.80, +0.41]|+0.00% [-0.00, +0.00]|True / True|
|holdout:humantime:ts-format|-0.21% [-5.13, +0.78]|-0.14% [-1.64, +1.40]|-0.00% [-0.00, +0.00]|True / True|

Original point estimate > +2% for at least one of the three metrics: holdout:unicode-segmentation:graphemes-rev. All original results are retained. The separate repeat includes every flagged workload and the serde_json primary case (the cross-effect of the return change).

|Independent retest, two balanced 24-pair blocks|Wall|Cycles|Instructions|
|---|---:|---:|---:|
|holdout:unicode-segmentation:graphemes-rev|+3.23% [+2.45, +4.16]|+3.51% [+2.43, +4.25]|+0.14% [+0.14, +0.14]|
|primary:serde_json|-0.23% [-2.38, +2.63]|-0.62% [-0.76, -0.28]|-0.30% [-0.30, -0.30]|

[Matched raw runs and ELF checksums](results/formal-direct) · [All bootstrap intervals](stats.json) · [Per-crate compile/size](compile.json) · [Pilot experiments](README.md).
