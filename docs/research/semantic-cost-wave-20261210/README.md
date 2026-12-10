# KFRC 两版冻结后的正式验收

分支 `perf/agy-semantics-selected` 包含完整模型；`perf/agy-semantic-wave-stable` 固定在纯语义版。需要在主集、代码体积和编译成本之间选一个保守默认时，纯语义版较好；完整模型在预注册留出集上节省了更多周期。两者均保留，无针对某个 crate 的开关。

两版各自与 8bba656 在同一台 HK E2B Linux x86-64 沙箱做 A/B，采用相同语料、工具链、构建参数和 CPU 绑核。36b1743 为纯语义版；b6e43f6 为完整模型。两版于留出结果开封前固定。两列分别有自己的配对基线样本；直接比较两版本身应看[同组主集三臂](budget-three.md)。

|指标（相对 8bba656）|36b1743 纯语义版|b6e43f6 完整模型|
|---|---:|---:|
|主集墙钟|-0.85%|-0.82%|
|主集周期|-1.04%|-0.78%|
|主集退休指令|-0.23%|+0.78%|
|15 项编译（库+driver）|+0.35%|+0.67%|
|Top20 编译|+0.25%|+0.48%|
|Top20 库 .text 总和|-0.86%|+2.60%|
|留出墙钟|-0.45%|-2.63%|
|留出周期|-0.59%|-2.66%|
|留出退休指令|-0.45%|-0.68%|

Top20 rlib 可执行节总字节：基线 1,043,947，纯语义版 1,034,990，完整模型 1,071,089。

主集 15 个原版 driver：每项每臂重编 3 次；墙钟 18 对、硬件 PMU 12 对（分别 270、180 个配对观测）；Top20 每项各编译 3 对。先算同轮比值的中位数，再按 crate 等权几何平均。编译时间指主集的库和 driver 之和，Top20 只计库。

留出集在候选设计前注册，覆盖 5 个固定版本、16 个工作负载。每个候选均与 LLVM 对拍全部 1,403 行 corpus（semver 87、regex-syntax 119、base64 491、unicode-segmentation 153、humantime 553）和全部 16 个 checksum。8bba656 在 regex-syntax HIR 的 3 行不同；尽管这 3 个计时 checksum 通过，已预先将该库排除在基线相对性能结论外。因此汇总 4 库、13 个实际工作负载（234 对内部墙钟，156 对进程级 PMU）。先在库内按工作负载等权几何平均，再在库间等权几何平均。

|留出个例|纯语义墙钟 / 周期 / 指令|完整模型墙钟 / 周期 / 指令|
|---|---:|---:|
|humantime dur-format|+2.83% / +3.13% / +0.91%|+2.99% / +3.07% / +0.91%|
|humantime ts-parse|-29.47% / -29.54% / +6.83%|-28.97% / -28.84% / +6.83%|
|semver identifier|+22.65% / +22.77% / -0.02%|+22.94% / +23.00% / -0.02%|

正确性：两种语义设置各 841 行与 LLVM 相同；20,000 行 enum 对照、1,024 组 byte-demand 边界（147,456 字节）、3,189 行 base64、66,430 行 shlex、24 组 regex Look 标志；循环冷路径副作用和读写地址探针均通过。semantic-ir 历史断言仍要求整个 union crate 被拒，基线与两个候选都以同一断言退出。

源码与后端：8bba656..36b1743 的 git diff 与 E2B 输入逐字节一致；budget.patch 与 b6e43f6 的生产源码逐字节一致，唯一差异是提交新增的 4 个只读专项测试文件。

|版本|源码补丁 SHA256|release 后端 SHA256|
|---|---|---|
|8bba656|基线 git 对象|b4b2d9506d1041ea453b4caa6947bdbcf5601184f89e301a6aef069acec95102|
|semantic|db5f6f53a395ac0cf91ccb16bed3591517f6e27f6543fe5372fde91b6d9b72ef|4169d82cd2c6a58f212d0c6873b9ac417b2d33d751c93dab57d07af333067edd|
|budget|61b1961036919bbfdc78d4ad8e704a77d8c551262964c263cfd03fb780f175d8|494db3a9a10226bc99934f60472ba85a3a518a04aa7369d2d58af3b4ff955e64|

[主集与 Top20：纯语义](semantic-report.md) · [完整模型](budget-report.md) · [全部留出：纯语义](semantic-holdout.md) · [完整模型](budget-holdout.md) · [基线错译输出](results/regex-look/base.out) · [LLVM 对照](results/regex-look/llvm.out)

[逐项实现与边界](implementation.md) · [真实调用点日志摘要](decisions.json) · [错误模型的三臂消融](isolate.md) · [循环状态落栈的反例](fastrand-region.md) · [本机 199 项测试](local-tests.json)

重复采样误差：[配对 bootstrap 区间](paired-intervals.json)（4,000 次重采样，固定工作负载，不能外推到任意 Rust 程序）。完整模型主集 cycles 的 95% 区间为 −1.38% 至 −0.21%，留出为 −2.88% 至 −2.37%。可用 `python3 paired.py results/pmu_formal_budget.json cycles budget` 复算主集；留出使用 `--holdout` 和 `results/holdout/pmu-budget.json`。
