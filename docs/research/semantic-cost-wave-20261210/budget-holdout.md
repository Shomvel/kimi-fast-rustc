# Pre-registered holdout comparison

LLVM-compiled workload drivers, KFRC-built libraries. Every valid corpus byte and checksum matched LLVM; each per-workload result uses median paired ratios; per-crate and holdout aggregates use equal-weight geometric means. Whole-process PMU and internal wall clock measurements are in separate runs.

| Library | Workload | Wall | Cycles | Instructions |
|---|---|---:|---:|---:|
|semver|parse|+1.43%|+1.16%|-0.54%|
|semver|req|-10.41%|-10.30%|+1.23%|
|semver|identifier|+22.94%|+23.00%|-0.02%|
|base64|encode|-0.01%|-0.03%|+0.00%|
|base64|decode|+0.07%|-0.01%|+0.00%|
|base64|short|-0.10%|-0.24%|+0.04%|
|unicode-segmentation|graphemes-mixed|-0.24%|-0.49%|-0.90%|
|unicode-segmentation|graphemes-ascii|-1.69%|-1.71%|-2.32%|
|unicode-segmentation|graphemes-rev|-0.84%|-0.79%|-3.87%|
|humantime|dur-parse|-20.35%|-20.37%|-9.48%|
|humantime|dur-format|+2.99%|+3.07%|+0.91%|
|humantime|ts-parse|-28.97%|-28.84%|+6.83%|
|humantime|ts-format|+0.44%|+0.30%|+0.24%|
|semver|geomean|+3.76%|+3.73%|+0.22%|
|base64|geomean|-0.01%|-0.09%|+0.01%|
|unicode-segmentation|geomean|-0.93%|-0.99%|-2.37%|
|humantime|geomean|-12.53%|-12.51%|-0.55%|
|valid holdout|geomean|-2.63%|-2.66%|-0.68%|

regex-syntax: excluded from headline runtime. Comparison with LLVM: baseline=False, candidate=True. Candidate byte-identical to baseline for corpus and workload checksums: False.
