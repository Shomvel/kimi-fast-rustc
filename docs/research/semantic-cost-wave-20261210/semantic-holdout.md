# Pre-registered holdout comparison

LLVM-compiled workload drivers, KFRC-built libraries. Every valid corpus byte and checksum matched LLVM; each per-workload result uses median paired ratios; per-crate and holdout aggregates use equal-weight geometric means. Whole-process PMU and internal wall clock measurements are in separate runs.

| Library | Workload | Wall | Cycles | Instructions |
|---|---|---:|---:|---:|
|semver|parse|+0.89%|+1.16%|-0.54%|
|semver|req|+1.68%|-0.30%|+0.98%|
|semver|identifier|+22.65%|+22.77%|-0.02%|
|base64|encode|-0.09%|-0.09%|+0.00%|
|base64|decode|-0.07%|-0.16%|+0.00%|
|base64|short|-0.20%|-0.24%|+0.04%|
|unicode-segmentation|graphemes-mixed|-0.18%|-0.25%|-0.90%|
|unicode-segmentation|graphemes-ascii|-1.65%|-1.73%|-2.32%|
|unicode-segmentation|graphemes-rev|-0.67%|-0.80%|-3.68%|
|humantime|dur-parse|-1.94%|-1.88%|-6.02%|
|humantime|dur-format|+2.83%|+3.13%|+0.91%|
|humantime|ts-parse|-29.47%|-29.54%|+6.83%|
|humantime|ts-format|+0.13%|+0.23%|+0.24%|
|semver|geomean|+7.96%|+7.38%|+0.14%|
|base64|geomean|-0.12%|-0.17%|+0.01%|
|unicode-segmentation|geomean|-0.84%|-0.93%|-2.31%|
|humantime|geomean|-8.14%|-8.06%|+0.39%|
|valid holdout|geomean|-0.45%|-0.59%|-0.45%|

regex-syntax: excluded from headline runtime. Comparison with LLVM: baseline=False, candidate=True. Candidate byte-identical to baseline for corpus and workload checksums: False.
