# KFRC 内联代价模型：最终实测

对照为 AGY 正式交付 `2bdbe12`；候选 v7 的源码补丁 SHA256 为 `2b0c6d04d24758482eb4acd10ef0d0b0896ca60c33973c4683ad0abf08bbb36b`。两臂在同一个 HK E2B Linux x86-64 沙箱内从源码构建，rustc 1.94.1 / LLVM 21.1.8，8 vCPU，16,016 MiB；单项 runtime 固定 CPU 2。构建、驱动计时、PMU 和诊断日志分别运行。每个原版 driver 的 wall 18 对、PMU 10 对；每个原版库和 driver 重编三次。每项先算同轮比值的中位数，再按 15 项等权几何平均。编译时间受宿主调度影响；Top20 的 .text 使用 20 个固定 rlib 的可执行代码节字节总和，不含元数据。

Top20 sum of emitted library executable sections: **+0.53%**; compile time (geometric mean of per-crate paired medians): **-1.60%**. Both arms emit zero executable bytes for cfg-if.

| Driver | Wall | Cycles | Instructions | Compile (library + driver) | Library .text | Driver .text |
|---|---:|---:|---:|---:|---:|---:|
| adler2 | +0.25% | +0.48% | +0.00% | -2.88% | +0.00% | +0.00% |
| base64 | -5.55% | -5.59% | -9.52% | -7.21% | +8.88% | +1.04% |
| crc32fast | -0.04% | +0.03% | +0.01% | +3.86% | -8.66% | -0.26% |
| fastrand | +0.15% | -0.11% | -0.00% | +8.61% | -4.55% | +0.00% |
| flate2 | +0.25% | +0.23% | -0.00% | +4.19% | +2.63% | -0.18% |
| hashbrown | -4.11% | -9.50% | -4.12% | +18.54% | +0.00% | +0.05% |
| httparse | +1.44% | +1.47% | +0.76% | -15.32% | -0.94% | -0.05% |
| itoa | -0.73% | +0.02% | -0.00% | +9.83% | +0.00% | +0.00% |
| memchr | -0.02% | +0.45% | -9.52% | +5.01% | -5.77% | +0.02% |
| percent-encoding | -0.57% | +0.08% | -0.00% | -6.90% | +7.99% | +0.00% |
| ryu | -0.24% | -0.20% | -0.00% | +19.72% | +1.75% | +0.00% |
| semver | +5.17% | +5.48% | -1.20% | +13.57% | +6.24% | +0.37% |
| serde_json | -1.31% | -2.37% | -2.31% | +0.85% | +18.20% | +1.04% |
| shlex | -0.12% | -1.46% | -0.20% | +3.56% | -0.88% | +0.00% |
| unicode-segmentation | +1.55% | +3.96% | +4.10% | +2.45% | +0.00% | -0.05% |
| **15 geomean** | -0.29% | -0.53% | -1.53% | +3.44% | +1.46% | +0.13% |

| Top20 | Base .text (bytes) | Candidate .text (bytes) | Compile |
|---|---:|---:|---:|
| hashbrown | 1619 | 1619 | -0.79% |
| syn | 508018 | 498739 | +4.26% |
| getrandom | 3054 | 3466 | +6.31% |
| bitflags | 9788 | 9788 | +9.33% |
| rand_core | 56 | 56 | +6.20% |
| rand | 16940 | 16347 | +19.68% |
| base64 | 33439 | 36408 | +2.20% |
| libc | 2810 | 2810 | +22.81% |
| quote | 24325 | 25413 | +8.59% |
| proc-macro2 | 141 | 141 | -9.11% |
| indexmap | 174 | 174 | -19.00% |
| thiserror | 205 | 205 | -10.62% |
| itertools | 4563 | 3950 | -10.89% |
| cfg-if | 0 | 0 | +13.90% |
| memchr | 25353 | 23890 | -14.45% |
| unicode-ident | 369 | 369 | -8.97% |
| serde | 10381 | 7563 | -14.80% |
| regex-syntax | 363283 | 377790 | -10.23% |
| rand_chacha | 31743 | 33048 | -9.56% |
| itoa | 2171 | 2171 | -3.35% |

Top20 原始总字节：基线 1,038,432 B，候选 1,043,947 B。对同一组编译实参重建；cfg-if 在两臂均无可执行代码节。

正确性：15 个原版 driver 的每次输出均匹配固定 checksum；9 项 stage6 策略测试、inline-temperature 四臂（含冷调用参数及 panic）、scalar-abi、storage-representation 通过。三臂逐字节比较了 3,189 组 base64（含错误位置及缓冲区）、66,430 组 shlex 输入和返回式冷调用的可见副作用。semantic-ir 的 841 行语义输出三臂一致；历史 union negative fixture 仍预期拒编，脚本原始退出状态为 1。沙箱已于 2026-12-10T03:24:45.786917+00:00 释放。

[机器码调用点](final-elf.md) · [真实调用点记录](v7-decisions.json) · [独立候选消融](evolution.md) · [semver/percent 三臂复测](finalists.md) · [校验与沙箱回执](receipts/state.json)
