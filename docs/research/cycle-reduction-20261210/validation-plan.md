# 三个候选的测量契约

基线 0d680676b52f7a985fd5d1cf73a3cc67605d09a1，SHA 对应的 Linux ELF 已与上一轮 LLVM 对照的 15 KFRC、15 LLVM 文件逐项校对。三个原子候选分别把选定 patch 应用在同一基线上；最终组合以完整 Git 树为准，不把多个单片的比率相乘。真实 rustc 1.94.1、LLVM 21.1.8、-Zmir-opt-level=0、同一台 8 vCPU E2B VM；留出集用一致的 LLVM 编译驱动链接不同库。全部 5 个留出库（16 workload），含基线已修正确的 regex-syntax，不作事后选择。

每个原子运行 cfg-opt 单测、ABI/存储/inline 温度/semantic-IR、20,000 行枚举、1,024 组 147,456 字节、冷路径返回、5 库 1,403 行 corpus 和 16 workload 校验。主集 15 driver 各 3 轮重编、12 对墙钟与 12 对硬件 PMU，CPU 2，主集全部原版 checksum。最终组合增加墙钟至 18 对，另跑 Top20（3 对交错编译）和留出（18 对墙钟、12 对 PMU）。历史 union 拒编断言单独报告。每个新臂在同一主机锁中执行，诊断和计时分开。

B 与包含 B 的组合：使用提交中的 adler guard-page driver，同时针对 SSE2-only 与 SSE4.1 重编 adler2 库，分别用 LLVM 构建的独立 driver 连到 KFRC 和 LLVM 库，每组 2,040 例标量对拍，并记录 SIMD 指令指纹。
