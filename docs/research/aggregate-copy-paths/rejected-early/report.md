# e6c32ac formal validation against a61dc9b

Production Linux x86_64 on one HK E2B sandbox, Rust 1.94.1 / LLVM 21.1.8. The 15 primary drivers and libraries change backend together. For five holdout libraries, the driver always uses LLVM; all 1,403 corpus lines and 16 workload checksums are checked against the stock reference. All three arms are measured at the same path on CPU 2 using 18 matched triples for each of wall and PMU separately. Each permutation of the three execution orders occurs three times. Primary wall is elapsed process time; holdout wall is the checked workload timer. PMU is whole process. Negative percentages mean less time/cycles/instructions.

First take the median within-case paired ratio. Aggregate with equal weight per workload within a library, then equal weight for each library. The 95% paired bootstrap intervals use 4,000 resamples within each fixed workload.

|Suite / comparison|Wall|Cycles|Instructions|
|---|---:|---:|---:|
|primary both/base|-0.41% [-0.94, +0.58]|-0.34% [-1.28, +0.57]|-0.04% [-0.04, -0.04]|
|primary both/llvm|+23.94% [+22.53, +25.15]|+27.78% [+26.66, +29.32]|+36.78% [+36.78, +36.78]|
|primary base/llvm|+24.70% [+23.04, +25.55]|+28.58% [+27.78, +29.73]|+36.83% [+36.83, +36.83]|
|holdout both/base|-1.06% [-2.18, +0.13]|-0.55% [-1.31, +0.52]|-0.22% [-0.22, -0.22]|
|holdout both/llvm|+68.14% [+65.80, +70.33]|+63.53% [+61.75, +65.63]|+47.84% [+47.84, +47.84]|
|holdout base/llvm|+70.99% [+68.36, +72.84]|+63.74% [+62.37, +65.51]|+48.16% [+48.16, +48.16]|

Top20 executable section total: 1,087,348 → 1,087,818 bytes (+0.043%). Top20 compile time, 5 balanced pairs/crate: +0.43% [-2.60, +3.38]. Primary compile time (library + driver, 3 pairs/crate): +0.93% [-1.76, +3.40].

|Workload|Wall|Cycles|Instructions|Identical ELF / .text|
|---|---:|---:|---:|---:|
|holdout:unicode-segmentation:graphemes-rev|-1.15% [-3.84, +0.62]|+3.49% [+3.18, +3.74]|+0.14% [+0.14, +0.14]|False / False|
|holdout:base64:decode|+0.79% [-0.65, +4.78]|-0.02% [-1.25, +0.13]|+0.03% [+0.03, +0.03]|False / False|
|primary:semver|-5.17% [-8.78, +1.43]|-2.88% [-3.85, -1.80]|-0.51% [-0.52, -0.51]|False / False|
|primary:serde_json|+1.13% [-1.38, +4.60]|+0.54% [-1.10, +1.66]|+0.11% [+0.11, +0.11]|False / False|
|primary:adler2|+0.02% [-1.36, +6.50]|+0.00% [-0.21, +0.21]|-0.00% [-0.00, +0.00]|True / True|
|primary:base64|-0.56% [-0.91, +0.23]|+0.03% [-0.31, +0.60]|+0.01% [+0.01, +0.01]|False / False|
|primary:crc32fast|-1.46% [-2.70, -0.30]|+0.19% [-1.19, +2.26]|+0.00% [+0.00, +0.00]|True / True|
|primary:fastrand|-0.61% [-2.16, +1.35]|-0.68% [-1.77, -0.08]|-0.00% [-0.00, +0.00]|True / True|
|primary:flate2|-0.22% [-0.72, +3.99]|-0.99% [-2.67, -0.25]|-0.00% [-0.00, -0.00]|False / False|
|primary:hashbrown|+1.63% [-0.97, +5.88]|+0.03% [-0.35, +1.05]|-0.00% [-0.00, +0.00]|True / True|
|primary:httparse|+1.57% [+0.37, +3.28]|-1.88% [-8.43, +6.50]|-0.12% [-0.12, -0.12]|False / False|
|primary:itoa|+0.10% [-0.35, +0.81]|-0.78% [-2.20, +0.73]|+0.00% [+0.00, +0.00]|True / True|
|primary:memchr|+0.74% [-2.18, +2.00]|+0.42% [+0.24, +0.78]|-0.00% [-0.00, +0.00]|True / True|
|primary:percent-encoding|-4.47% [-5.06, -2.30]|-1.10% [-1.82, +0.26]|+0.00% [-0.00, +0.00]|True / True|
|primary:ryu|+0.45% [-1.26, +1.36]|-0.29% [-0.86, -0.01]|+0.00% [-0.00, +0.00]|True / True|
|primary:shlex|-1.27% [-3.05, +7.93]|+2.33% [-8.90, +15.84]|-0.12% [-0.12, -0.12]|False / False|
|primary:unicode-segmentation|+2.29% [-3.13, +7.47]|+0.01% [-1.64, +0.46]|+0.10% [+0.10, +0.10]|False / False|
|holdout:semver:parse|+1.00% [-2.35, +3.24]|-1.24% [-1.56, -1.16]|-0.72% [-0.72, -0.72]|False / False|
|holdout:semver:req|-8.64% [-19.18, -6.15]|-5.20% [-6.95, -3.44]|-1.21% [-1.21, -1.21]|False / False|
|holdout:semver:identifier|-0.88% [-6.94, +1.97]|-1.74% [-10.06, +5.24]|-0.00% [-0.00, +0.00]|False / False|
|holdout:regex-syntax:hir|-5.29% [-6.27, -2.88]|-1.07% [-2.37, +0.90]|-1.14% [-1.14, -1.14]|False / False|
|holdout:regex-syntax:ast|-6.82% [-12.32, -4.38]|-7.32% [-9.12, -5.10]|-1.31% [-1.31, -1.31]|False / False|
|holdout:regex-syntax:unicode|+0.17% [-0.73, +2.64]|-0.46% [-1.27, +1.45]|-0.22% [-0.22, -0.22]|False / False|
|holdout:base64:encode|-0.28% [-1.04, +0.79]|-0.08% [-0.86, +0.97]|-0.00% [-0.00, +0.00]|False / False|
|holdout:base64:short|+0.57% [-3.29, +1.60]|+4.39% [+3.01, +4.73]|+0.66% [+0.66, +0.66]|False / False|
|holdout:unicode-segmentation:graphemes-mixed|-0.52% [-8.17, +5.34]|+0.37% [-1.62, +1.57]|-0.00% [-0.00, +0.00]|False / False|
|holdout:unicode-segmentation:graphemes-ascii|+0.27% [-1.87, +14.36]|-0.24% [-3.65, +17.10]|-0.00% [-0.00, +0.00]|False / False|
|holdout:humantime:dur-parse|+3.76% [+0.78, +7.55]|+0.09% [-1.01, +1.69]|+0.76% [+0.76, +0.76]|False / False|
|holdout:humantime:dur-format|+0.83% [+0.20, +4.31]|+0.33% [-3.17, +2.60]|+0.00% [-0.00, +0.00]|False / False|
|holdout:humantime:ts-parse|+1.28% [-0.15, +7.73]|+0.07% [-5.70, +2.02]|-0.00% [-0.00, +0.00]|False / False|
|holdout:humantime:ts-format|+1.70% [-0.80, +7.84]|+1.41% [+0.12, +5.55]|+0.00% [-0.00, +0.00]|False / False|

Original point estimate > +2% for at least one of the three metrics: holdout:base64:short, holdout:humantime:dur-parse, holdout:unicode-segmentation:graphemes-rev, primary:shlex, primary:unicode-segmentation. All original results are retained. The separate repeat includes every flagged workload and the serde_json primary case (the cross-effect of the return change).

|Independent retest, two balanced 24-pair blocks|Wall|Cycles|Instructions|
|---|---:|---:|---:|
|holdout:unicode-segmentation:graphemes-rev|-0.46% [-0.77, -0.01]|-0.43% [-0.87, +0.83]|+0.14% [+0.14, +0.14]|
|primary:serde_json|+0.57% [+0.10, +1.04]|+0.60% [-0.10, +1.05]|+0.11% [+0.11, +0.11]|
|primary:shlex|-1.19% [-1.99, -0.22]|-0.79% [-1.61, +0.05]|-0.12% [-0.12, -0.12]|
|primary:unicode-segmentation|+0.01% [-0.81, +0.89]|-0.72% [-1.59, +0.09]|+0.10% [+0.10, +0.10]|
|holdout:base64:short|+1.93% [+1.51, +2.16]|+2.02% [+1.43, +2.60]|+0.66% [+0.66, +0.66]|
|holdout:humantime:dur-parse|+1.58% [+0.35, +2.33]|+0.99% [+0.13, +1.73]|+0.76% [+0.76, +0.76]|

[Independent repeat samples](retest.json).
