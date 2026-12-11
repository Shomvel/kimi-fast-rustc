# 研究材料

支撑 [design/](../design/README.md) 的通用编译器与 rustc/LLVM 调研笔记。

| 目录 / 文件 | 内容 |
| --- | --- |
| [v3 与 LLVM 的运行差距](runtime-gap-20261209/README.md) | 15 个真实库 driver 的 PMU 基线、6 组二进制热点、下一轮实验与验收口径 |
| [evidence.md](evidence.md) | 前期 rustc/LLVM 剖析数据（cargo、ripgrep） |
| [llvm-mir/](llvm-mir/README.md) | rustc 实际使用的 LLVM pass 流水线与 MIR 优化时间轴整理 |
| [prior-art/](prior-art/README.md) | 编译器研究与工业实践：e-graph、OSSA、MLIR、Tree Borrows、泛型共享、快速后端、增量缓存、测试 |
| [rustc/](rustc/README.md) | rustc 1.94.1 精读笔记：借用、所有权、类型推导、trait、宏/解析、布局/ABI/单态化，以及模块映射（[rustc-map](rustc/rustc-map.md)） |
| [frontend-perf/](frontend-perf/README.md) | 前端优化：rustc 前端时间分布与快速前端先例（Zig、Carbon、Go、RA、tsgo） |
| [ir-semantics/](ir-semantics/README.md) | IR 可执行语义参考：MiniRust、Alive2、CompCert 等先例 |
| [rust-analyzer/](rust-analyzer/README.md) | rust-analyzer 与可独立使用的 rustc 组件参考笔记 |
| [sysroot/](sysroot/README.md) | core/alloc/std 与真实项目依赖的 intrinsic、lang item、SIMD 与 C 依赖分析 |
| [data-structures/](data-structures/README.md) | 编译器自身数据结构：16B 节点布局、驻留、arena、序列化、并行 |
