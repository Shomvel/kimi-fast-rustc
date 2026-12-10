# 901994a formal validation against a61dc9b

Production Linux x86_64 on one HK E2B sandbox, Rust 1.94.1 / LLVM 21.1.8. The 15 primary drivers and libraries change backend together. For five holdout libraries, the driver always uses LLVM; all 1,403 corpus lines and 16 workload checksums are checked against the stock reference. All three arms are measured at the same path on CPU 2 using 18 matched triples for each of wall and PMU separately. Each permutation of the three execution orders occurs three times. Primary wall is elapsed process time; holdout wall is the checked workload timer. PMU is whole process. Negative percentages mean less time/cycles/instructions.

First take the median within-case paired ratio. Aggregate with equal weight per workload within a library, then equal weight for each library. The 95% paired bootstrap intervals use 4,000 resamples within each fixed workload.

|Suite / comparison|Wall|Cycles|Instructions|
|---|---:|---:|---:|
|primary shared/base|-0.46% [-1.35, +0.12]|-0.19% [-0.92, +0.17]|-0.10% [-0.10, -0.10]|
|primary shared/llvm|+24.74% [+23.62, +25.53]|+29.45% [+28.23, +30.34]|+36.70% [+36.69, +36.70]|
|primary base/llvm|+25.42% [+24.21, +26.77]|+30.12% [+28.96, +31.48]|+36.83% [+36.83, +36.83]|
|holdout shared/base|-0.62% [-1.75, +0.37]|-0.85% [-1.80, -0.13]|-0.21% [-0.21, -0.21]|
|holdout shared/llvm|+66.84% [+63.74, +69.73]|+64.27% [+62.88, +66.18]|+47.85% [+47.85, +47.85]|
|holdout base/llvm|+66.82% [+63.96, +69.48]|+65.04% [+63.56, +67.90]|+48.16% [+48.16, +48.16]|

Top20 executable section total: 1,087,348 → 1,086,161 bytes (-0.109%). Top20 compile time, 5 balanced pairs/crate: -0.08% [-2.53, +3.15]. Primary compile time (library + driver, 3 pairs/crate): -2.75% [-4.59, -0.25].

|Workload|Wall|Cycles|Instructions|Identical ELF / .text|
|---|---:|---:|---:|---:|
|holdout:unicode-segmentation:graphemes-rev|-1.82% [-5.65, +3.08]|-0.23% [-9.59, +1.22]|-0.00% [-0.00, +0.00]|True / True|
|holdout:base64:decode|-0.70% [-4.27, +9.20]|-1.08% [-4.41, +2.84]|+0.00% [-0.00, +0.00]|True / True|
|primary:semver|-2.11% [-8.20, +0.26]|-3.70% [-5.11, -1.67]|-1.01% [-1.01, -1.01]|False / False|
|primary:serde_json|+0.00% [-3.81, +1.28]|-1.37% [-2.25, -0.06]|-0.30% [-0.30, -0.30]|False / False|
|primary:adler2|-1.58% [-6.83, +0.54]|+0.56% [-2.39, +5.26]|-0.00% [-0.00, +0.00]|True / True|
|primary:base64|-3.86% [-7.06, +2.65]|-0.10% [-0.72, +0.74]|-0.01% [-0.02, -0.01]|False / False|
|primary:crc32fast|-0.88% [-2.84, +1.39]|-0.88% [-2.88, +1.47]|+0.00% [-0.00, +0.00]|True / True|
|primary:fastrand|+0.35% [-2.29, +1.67]|+0.41% [-2.51, +1.65]|-0.00% [-0.00, +0.00]|True / True|
|primary:flate2|+0.13% [-1.88, +1.79]|-0.18% [-1.46, +0.56]|-0.00% [-0.00, -0.00]|False / False|
|primary:hashbrown|-0.15% [-1.94, +1.69]|+0.09% [-0.20, +0.55]|+0.00% [-0.00, +0.00]|True / True|
|primary:httparse|+0.70% [-0.60, +2.56]|-0.43% [-1.98, -0.10]|-0.12% [-0.12, -0.12]|False / False|
|primary:itoa|+0.97% [-0.59, +2.62]|-0.11% [-0.54, +0.53]|-0.00% [-0.00, -0.00]|True / True|
|primary:memchr|-1.06% [-2.44, +0.87]|+0.02% [-0.07, +0.31]|+0.00% [-0.00, +0.00]|True / True|
|primary:percent-encoding|+0.63% [-1.60, +2.70]|+0.51% [-0.48, +0.93]|-0.00% [-0.00, +0.00]|True / True|
|primary:ryu|+0.31% [-1.31, +1.62]|+0.26% [-1.07, +1.80]|-0.00% [-0.00, +0.00]|True / True|
|primary:shlex|-0.18% [-1.57, +0.26]|+0.02% [-7.91, +1.57]|-0.00% [-0.00, +0.00]|True / True|
|primary:unicode-segmentation|-0.09% [-0.97, +0.49]|+2.15% [-1.42, +4.29]|+0.00% [-0.00, +0.00]|True / True|
|holdout:semver:parse|+0.50% [-1.01, +1.73]|+0.06% [-0.85, +1.98]|+0.00% [-0.00, +0.00]|False / False|
|holdout:semver:req|-5.53% [-6.51, -3.62]|-5.58% [-6.96, -5.02]|-1.82% [-1.82, -1.82]|False / False|
|holdout:semver:identifier|+0.72% [-0.14, +2.07]|-0.24% [-9.44, +3.27]|+0.00% [-0.00, +0.00]|False / False|
|holdout:regex-syntax:hir|-0.83% [-1.83, +0.63]|-1.20% [-2.60, +1.14]|-0.43% [-0.43, -0.43]|False / False|
|holdout:regex-syntax:ast|-2.26% [-4.36, +1.05]|-3.18% [-4.34, -1.57]|-0.85% [-0.85, -0.85]|False / False|
|holdout:regex-syntax:unicode|-0.05% [-5.67, +3.67]|-0.44% [-1.05, +0.24]|-0.06% [-0.06, -0.06]|False / False|
|holdout:base64:encode|+0.53% [-0.47, +4.91]|-0.69% [-2.08, +2.24]|+0.00% [-0.00, +0.00]|True / True|
|holdout:base64:short|+2.38% [+0.76, +4.72]|-0.03% [-3.43, +4.49]|-0.00% [-0.00, +0.00]|True / True|
|holdout:unicode-segmentation:graphemes-mixed|-0.92% [-9.22, +3.11]|+0.15% [-0.61, +1.15]|+0.00% [-0.00, +0.00]|True / True|
|holdout:unicode-segmentation:graphemes-ascii|-1.35% [-14.71, +5.23]|-0.15% [-0.23, -0.07]|-0.00% [-0.00, +0.00]|True / True|
|holdout:humantime:dur-parse|+0.43% [-3.05, +3.69]|-0.13% [-0.31, +0.18]|+0.00% [-0.00, +0.00]|True / True|
|holdout:humantime:dur-format|-0.62% [-1.78, +2.10]|-0.47% [-6.06, +6.72]|-0.00% [-0.00, +0.00]|True / True|
|holdout:humantime:ts-parse|+0.77% [-0.76, +1.42]|+0.41% [-3.81, +4.84]|-0.00% [-0.00, +0.00]|True / True|
|holdout:humantime:ts-format|-0.22% [-0.94, +0.82]|+0.16% [-1.06, +1.93]|-0.00% [-0.00, +0.00]|True / True|

Original point estimate > +2% for at least one of the three metrics: holdout:base64:short, primary:unicode-segmentation. All original results are retained. The separate repeat includes every flagged workload and the serde_json primary case (the cross-effect of the return change).

|Independent retest, two balanced 24-pair blocks|Wall|Cycles|Instructions|
|---|---:|---:|---:|
|primary:serde_json|-0.93% [-1.17, -0.47]|-0.08% [-1.70, +1.41]|-0.30% [-0.30, -0.30]|
|primary:unicode-segmentation|+0.24% [-1.22, +0.98]|-0.37% [-0.46, -0.19]|+0.00% [-0.00, +0.00]|
|holdout:base64:short|-0.06% [-0.57, +1.91]|-0.27% [-1.20, +0.68]|-0.00% [-0.00, +0.00]|

[Matched raw runs and ELF checksums](results/formal-shared) · [All bootstrap intervals](stats.json) · [Per-crate compile/size](compile.json) · [Pilot experiments](../README.md).
