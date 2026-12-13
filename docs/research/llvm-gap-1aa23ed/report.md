# KFRC main 1aa23ed vs previous main and LLVM

Same-VM direct three-arm measurement of c3fa460f44e682baa7b91e2cd18a6311d74d5cc8 (previous main), 1aa23ed7ef7246b90ddef748eb9274a5d7d63839 (new main, exact Git tree shared with #50 head 88eb3f4), and rustc 1.94.1 LLVM 21.1.8. No patches on top of new main. In each phase each workload sees 18 matched triples; all six arm orders occur three times, shuffled. Fixed CPU 2; same executable path, atomically hard-linked to the original inode. Extra profiling, compilation and PMU counting were separate from wall timing; profiler is excluded from these measurements. Median of ratios per workload, geometric mean over workloads within each library then over libraries. Brackets are paired 95% bootstrap intervals (seed 1210, 4,000 resamples; no multiplicity correction). Ratios vs LLVM are absolute ratios, not changes vs previous main.

| Suite / comparator | Wall | Cycles | Retired instructions |
|---|---:|---:|---:|
|primary / main_vs_previous|-0.33% [-1.15, -0.01]|-0.58% [-0.76, -0.35]|-1.45% [-1.45, -1.45]|
|primary / main_vs_llvm|1.2538× [1.2474, 1.2592]|1.2872× [1.2845, 1.2907]|1.3729× [1.3729, 1.3729]|
|primary / previous_vs_llvm|1.2603× [1.2552, 1.2655]|1.2957× [1.2913, 1.2983]|1.3931× [1.3931, 1.3931]|
|holdout / main_vs_previous|-2.48% [-2.86, -1.98]|-2.36% [-2.74, -2.08]|-2.45% [-2.45, -2.45]|
|holdout / main_vs_llvm|1.6247× [1.6164, 1.6336]|1.6303× [1.6250, 1.6365]|1.4936× [1.4936, 1.4936]|
|holdout / previous_vs_llvm|1.6642× [1.6540, 1.6724]|1.6673× [1.6633, 1.6755]|1.5312× [1.5312, 1.5312]|

15 original primary drivers compile both library and driver with their designated backend. 5 held libraries use the selected backend for the library and LLVM for the driver; all 16 workloads and 1,403 corpus lines match LLVM. Primary wall is process wall; held wall is checked internal driver time. PMU measures whole process on both suites. All 15 pinned primary driver checksums match. The separate native 100,324-case checked arithmetic and 217-line wide integer oracles match LLVM.

| Workload | Main/prev wall | Main/prev cycles | Main/prev instructions | Main/LLVM wall | Main/LLVM cycles | Main/LLVM instructions |
|---|---:|---:|---:|---:|---:|---:|
|holdout:unicode-segmentation:graphemes-rev|-5.37% [-6.71, -3.74]|-5.87% [-6.92, -5.04]|+1.18% [+1.18, +1.18]|1.4027× [1.3793, 1.4319]|1.4004× [1.3807, 1.4200]|1.7047× [1.7047, 1.7047]|
|holdout:base64:decode|+7.80% [+6.69, +9.19]|+7.38% [+6.69, +8.56]|+0.41% [+0.41, +0.41]|1.5699× [1.5629, 1.6105]|1.5643× [1.5440, 1.5825]|1.5255× [1.5255, 1.5255]|
|primary:semver|-2.96% [-6.47, -1.88]|-3.36% [-5.08, -1.71]|-5.13% [-5.13, -5.13]|1.7162× [1.6465, 1.7307]|1.8090× [1.7695, 1.8424]|1.6267× [1.6266, 1.6267]|
|primary:serde_json|-3.98% [-5.06, -3.44]|-4.30% [-4.67, -3.76]|-7.93% [-7.93, -7.93]|1.5797× [1.5575, 1.5922]|1.6498× [1.6368, 1.6607]|1.5452× [1.5452, 1.5452]|
|primary:adler2|+0.20% [-1.44, +1.05]|-0.45% [-0.87, +0.24]|+0.01% [+0.01, +0.01]|0.6458× [0.6362, 0.6493]|0.6323× [0.6277, 0.6352]|0.6511× [0.6511, 0.6511]|
|primary:base64|+15.09% [+5.14, +20.41]|+14.45% [+13.33, +14.96]|+7.55% [+7.55, +7.56]|1.4484× [1.3636, 1.5093]|1.5253× [1.5074, 1.5460]|1.5221× [1.5221, 1.5221]|
|primary:crc32fast|-0.63% [-2.52, +2.17]|-0.28% [-0.42, -0.07]|-0.12% [-0.12, -0.12]|1.0960× [1.0779, 1.1179]|1.1663× [1.1641, 1.1697]|2.3803× [2.3803, 2.3804]|
|primary:fastrand|-10.05% [-11.69, -9.13]|-8.25% [-8.68, -7.06]|-5.38% [-5.38, -5.38]|1.1794× [1.1499, 1.1915]|1.1597× [1.1545, 1.1717]|1.4260× [1.4260, 1.4260]|
|primary:flate2|+0.06% [-1.55, +0.43]|-0.17% [-0.81, +0.13]|+0.01% [+0.01, +0.01]|1.0097× [0.9977, 1.0169]|1.0062× [1.0021, 1.0107]|1.0006× [1.0006, 1.0006]|
|primary:hashbrown|-0.97% [-2.66, -0.05]|-0.51% [-1.82, -0.07]|+2.11% [+2.11, +2.11]|1.3034× [1.2888, 1.3291]|1.4058× [1.3956, 1.4155]|1.4444× [1.4444, 1.4445]|
|primary:httparse|+2.60% [+1.47, +3.83]|+0.47% [-0.12, +1.30]|-0.71% [-0.71, -0.71]|1.6363× [1.6225, 1.6505]|1.6200× [1.6167, 1.6441]|1.4456× [1.4456, 1.4456]|
|primary:itoa|-1.16% [-1.80, -0.86]|-2.18% [-2.75, -1.35]|-4.48% [-4.48, -4.47]|1.2830× [1.2773, 1.2864]|1.3501× [1.3403, 1.3782]|1.3492× [1.3492, 1.3492]|
|primary:memchr|+7.12% [+6.91, +7.85]|+6.84% [+5.73, +8.44]|-1.11% [-1.11, -1.11]|1.1664× [1.1510, 1.1765]|1.2097× [1.1917, 1.2195]|1.2231× [1.2231, 1.2231]|
|primary:percent-encoding|-0.33% [-2.10, +1.67]|-1.42% [-1.89, -0.99]|-1.77% [-1.77, -1.77]|1.2493× [1.2413, 1.3024]|1.2545× [1.2495, 1.2619]|1.2752× [1.2752, 1.2752]|
|primary:ryu|-3.07% [-4.31, -2.30]|-4.15% [-4.43, -3.29]|-2.30% [-2.30, -2.30]|1.1157× [1.1076, 1.1216]|1.1477× [1.1429, 1.1589]|1.3156× [1.3156, 1.3156]|
|primary:shlex|+1.12% [+0.80, +1.93]|+0.98% [+0.63, +1.25]|+2.97% [+2.97, +2.97]|1.2748× [1.2683, 1.2930]|1.2980× [1.2940, 1.3005]|1.3526× [1.3526, 1.3526]|
|primary:unicode-segmentation|-5.78% [-7.84, -5.10]|-4.46% [-4.84, -4.14]|-4.40% [-4.40, -4.40]|1.5843× [1.5591, 1.6039]|1.6203× [1.6107, 1.6247]|1.7538× [1.7538, 1.7538]|
|holdout:semver:parse|-4.59% [-5.74, -3.36]|-3.58% [-6.74, -3.12]|-8.83% [-8.83, -8.83]|1.6954× [1.6770, 1.7130]|1.7135× [1.7072, 1.7198]|1.6044× [1.6044, 1.6045]|
|holdout:semver:req|-5.26% [-7.52, -3.62]|-5.37% [-6.33, -4.11]|-5.53% [-5.53, -5.53]|2.0849× [2.0430, 2.1583]|2.1577× [2.1342, 2.1862]|1.9704× [1.9704, 1.9704]|
|holdout:semver:identifier|+14.04% [+12.79, +15.02]|+15.66% [+15.26, +15.92]|+8.96% [+8.96, +8.96]|1.8335× [1.8127, 1.8846]|1.7636× [1.7559, 1.8241]|1.3480× [1.3480, 1.3480]|
|holdout:regex-syntax:hir|-3.18% [-5.44, +1.00]|-2.67% [-3.49, -1.88]|-2.89% [-2.89, -2.89]|2.1484× [2.0601, 2.2010]|2.1557× [2.1134, 2.1828]|1.6718× [1.6718, 1.6718]|
|holdout:regex-syntax:ast|-3.96% [-5.70, -3.39]|-3.55% [-5.39, -1.70]|-2.55% [-2.55, -2.55]|2.0151× [1.9717, 2.0275]|2.0432× [2.0267, 2.0808]|1.6252× [1.6252, 1.6252]|
|holdout:regex-syntax:unicode|-1.01% [-2.64, +1.17]|-0.94% [-3.14, +0.19]|+1.29% [+1.29, +1.29]|2.0071× [1.9601, 2.0610]|2.0205× [1.9755, 2.0486]|1.7871× [1.7871, 1.7871]|
|holdout:base64:encode|-0.31% [-1.30, +1.83]|-0.05% [-0.16, +1.19]|-0.04% [-0.04, -0.04]|1.0235× [1.0151, 1.0339]|1.0200× [1.0153, 1.0380]|1.0308× [1.0308, 1.0308]|
|holdout:base64:short|-2.34% [-3.26, -0.94]|-2.32% [-4.81, -0.01]|-2.87% [-2.87, -2.87]|1.4567× [1.4263, 1.4900]|1.4663× [1.4596, 1.5247]|1.3899× [1.3899, 1.3899]|
|holdout:unicode-segmentation:graphemes-mixed|-0.45% [-2.22, +0.46]|-1.68% [-2.61, -0.24]|-0.58% [-0.58, -0.58]|1.0340× [1.0107, 1.0426]|1.0227× [1.0080, 1.0298]|1.0334× [1.0334, 1.0334]|
|holdout:unicode-segmentation:graphemes-ascii|+0.24% [-0.69, +0.74]|-0.33% [-2.27, +0.55]|-0.00% [-0.00, -0.00]|1.0132× [1.0028, 1.0271]|1.0199× [1.0122, 1.0328]|1.0208× [1.0208, 1.0208]|
|holdout:humantime:dur-parse|-22.42% [-24.79, -20.88]|-21.88% [-22.51, -21.00]|-12.75% [-12.75, -12.75]|4.0452× [3.9067, 4.1016]|4.1722× [4.1109, 4.2250]|2.9961× [2.9961, 2.9961]|
|holdout:humantime:dur-format|-0.58% [-2.39, +6.05]|-0.35% [-0.80, +0.46]|-0.14% [-0.14, -0.14]|1.0905× [1.0620, 1.1266]|1.0908× [1.0838, 1.0977]|1.0975× [1.0975, 1.0975]|
|holdout:humantime:ts-parse|-15.23% [-16.28, -14.19]|-14.71% [-15.11, -14.55]|-15.95% [-15.95, -15.95]|2.6481× [2.6209, 2.6674]|2.6845× [2.6602, 2.6938]|2.1565× [2.1565, 2.1565]|
|holdout:humantime:ts-format|+0.54% [-0.23, +2.49]|+0.07% [-0.20, +0.21]|-1.80% [-1.80, -1.80]|1.2539× [1.2343, 1.2697]|1.2451× [1.2393, 1.2477]|1.2220× [1.2220, 1.2220]|

All main-versus-previous point estimates exceeding +2% on any metric: holdout:base64:decode, primary:base64, primary:hashbrown, primary:httparse, primary:memchr, primary:shlex, holdout:semver:identifier.

| Flagged workload: independent 48-pair repeat | Wall | Cycles | Retired instructions |
|---|---:|---:|---:|
|holdout:base64:decode|+7.73% [+6.83, +8.59]|+7.43% [+5.75, +7.75]|+0.41% [+0.41, +0.41]|
|primary:base64|+12.43% [+11.79, +13.78]|+12.49% [+11.39, +13.25]|+7.55% [+7.55, +7.56]|
|primary:hashbrown|-2.14% [-3.10, -1.21]|+0.40% [+0.14, +0.50]|+2.11% [+2.11, +2.11]|
|primary:httparse|-0.43% [-1.16, +0.02]|+2.79% [+2.48, +2.86]|-0.71% [-0.71, -0.71]|
|primary:memchr|+5.87% [+5.42, +6.50]|+7.97% [+7.79, +8.14]|-1.11% [-1.11, -1.11]|
|primary:shlex|+2.86% [+2.44, +3.21]|-0.04% [-0.41, +0.46]|+2.97% [+2.97, +2.97]|
|holdout:semver:identifier|+15.77% [+14.53, +16.40]|+14.99% [+14.42, +15.98]|+8.96% [+8.96, +8.96]|

The raw measurements, checksums, text and executable fingerprints are in [results/actual](results/actual). To recompute run `python3 describe.py`.
