# Three-arm ablation using identical linked release executables

Median per-driver within-group ratio, then equal-weight geometric mean across 15 drivers. Whole-program cycles and retired instructions sampled separately from wall time. Library and executable .text are measured on the untimed correctness builds.

| Ratio | Wall | Cycles | Instructions | Library .text (geomean) | Executable .text (geomean) | Library .text (sum) |
|---|---:|---:|---:|---:|---:|---:|
|semantic/base|-0.87%|-0.89%|-0.23%|+1.11%|-0.02%|+1.81%|
|full/base|+2.01%|+2.57%|+0.81%|+2.83%|+0.18%|+3.28%|
|full/semantic|+2.87%|+3.38%|+1.04%|+1.71%|+0.20%|+1.44%|
