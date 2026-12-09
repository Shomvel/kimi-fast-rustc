# 设计总览：语义 CFG-SSA 编译器后端 (`kfrc-cfg`)

`kfrc` 直接在平坦 RPO CFG-SSA IR 上保留 Rust 的聚合、枚举变体、借用别名域与所有权语义，完成联合格分析、融合前向归约、循环与 SIMD/memcpyopt 优化后，直接降低为原生 x86-64 机器码与 ELF 目标文件，彻底消除 Sea-of-Nodes 调度开销以及 Cranelift/LLVM 二次中端开销。

## 编译链与三层 DAG

```mermaid
flowchart TD
    M[rustc 1.94.1 MIR] --> B[kfrc-body: Typed Body + RecordedTypes]
    B --> IR[kfrc-cfg-ir: 平坦 16B RPO CFG-SSA / AliasDomain / Summary / Layout-ABI]
    IR --> OPT[kfrc-cfg-opt: Lattice / Fused Forward / MemcpyOpt / Loops / Legalize]
    IR --> X64[kfrc-cfg-x64: ISel / Tiered RegAlloc / Direct x86-64 Encode / Runtime Stubs]
    OPT --> F[kfrc-cfg 薄门面编排]
    X64 --> F
    F --> O[kfrc-object: ELF 目标文件]
```

## 文档索引

| 目录 / 文件 | 内容 |
| --- | --- |
| [ir/cfg-backend.md](ir/cfg-backend.md) | `kfrc-cfg` 核心架构设计、优化清单与 Top-500 / 20-crate 实测数据 |
| [cfg-v2/README.md](cfg-v2/README.md) | `cfg v2` 架构重构设计目录（V8 映射、7-Crate 拓扑、一等 SSA `Vec*`、Wimmer 多宽后端、`ProgramGraph`、逐 Pass 简化与迁移计划） |
| [backend-v3/README.md](backend-v3/README.md) | `Backend v3` 下一代后端演进设计（`Shomvel/rustc` 8-Pillar Co-Design 与双轨降级、物理三层管线与前缀分节、1B `AliasDomain` + 两阶段 PEA、Reducer Stack/CHA/IPSCCP/SCEV/VPlan/逆序 ISel/`TiedDef`、五阶段迁移与双轨 Zen 4 门禁） |
| [ir/scalar-abi.md](ir/scalar-abi.md)、[ir/representation.md](ir/representation.md)、[ir/noreturn.md](ir/noreturn.md)、[ir/ownership-drop-unwind.md](ir/ownership-drop-unwind.md) | 标量 ABI、值表示、发散与所有权/drop 语义契约 |
| [frontend/body.md](frontend/body.md)、[frontend/types.md](frontend/types.md)、[frontend/overview.md](frontend/overview.md) | `kfrc-body` Typed Body 与类型事实契约 |
| [machine/object.md](machine/object.md)、[backend.md](backend.md)、[ids.md](ids.md) | ELF 目标文件发射、调用边界与共享 ID |
| [build/pipeline.md](build/pipeline.md)、[build/cache.md](build/cache.md)、[build/cargo-sysroot.md](build/cargo-sysroot.md) | 并行构建流水线、内容寻址缓存与 Cargo/sysroot |
| [goals/compile-time.md](goals/compile-time.md)、[goals/runtime.md](goals/runtime.md)、[goals/size.md](goals/size.md) | 编译速度、运行时性能与代码体积目标 |
