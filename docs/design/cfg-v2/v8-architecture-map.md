# V8 编译器架构到 `cfg v2` 的深度映射

> **为什么参考 V8（Turboshaft + Backend）而非 LLVM？**
> LLVM 是经典的“40+ 趟独立 Pass 串行遍历堆分配指针图”架构，换取了极高运行性能但牺牲了编译速度与内存局部性；而 **V8 Turboshaft（自 2023 年全面取代 TurboFan Sea-of-Nodes 中端）** 解决的正是与 `kimi-fast-rustc` 完全一致的核心矛盾：**如何用 CFG-SSA 平坦数组 IR 跑出接近 LLVM O3 的代码质量，同时维持极快的线性时间编译速度**。

---

## 1. V8 编译管线与 `cfg v2` 逐层对照

| V8 架构层次（`src/compiler/`） | V8 核心机制 | `cfg v2` 对应设计与 Crate | 解决的 v1 痛点 |
| :--- | :--- | :--- | :--- |
| **Compact CFG-SSA Graph**<br>(`turboshaft/graph.h`, `operations.h`) | 从 Sea-of-Nodes 迁移到平坦数组存储（`OperationBuffer` + `OpIndex` 32-bit 索引），缓存友好且 O(1) 定位 | `kfrc-cfg-ir`：保留 16B `InstRec`（封装为 `InstTable` SoA）+ `extra: Vec<u32>` + `ValueId(u32)` + RPO 连续基本块 | 保持比 LLVM 快 0.5×–0.75× 的编译速度底座，同时守住平行数组同步不变量 |
| **Fixed / Sparse SideTables**<br>(`turboshaft/sidetable.h`) | 分析结果与临时映射不塞进指令节点本身，而是存放在按 `OpIndex` 索引的外部 `FixedOpIndexSidetable<T>` / `SparseOpIndexSidetable<T>` | `kfrc-cfg-ir::sidetable` + 5 维 `AnalysisCache`（`DomTree`/`Preds`/`LoopForest`/`FactLattice`/`AliasState` 按脏纪元缓存） | 消除 `InstRec` 膨胀；单轮内不再把 `DomTree` 重复算 4–5 遍 |
| **CopyingPhase + Reducer Stack**<br>(`turboshaft/copying-phase.h`, `assembler.h`) | 物理上**一趟 RPO 双缓冲拷贝**（`input_graph -> output_graph`），逻辑上通过静态组合的 `Reducer` 栈（`BranchElim` / `ValueNumbering` / `LateLoadElim` / `MachineOpt`）依次拦截 `Reduce*` 调用 | `kfrc-cfg-opt::engine::CopyingPhase` + 正交 `Reducer` 栈（`InstSimplify` / `ValueNumbering` / `LoadElim` / `BranchElim` / `InliningReducer`） | **执行融合 ≠ 概念纠缠**：把 1,705 行的 `forward/mod.rs` 和 2,625 行的 `reduce.rs` 拆为职责正交组件，物理上仍只扫 1 趟 |
| **Phase & Representation Contracts**<br>(`turboshaft/phase.h`, `representations.h`) | 明确区分 High-Level Graph 与 Machine Graph（经 `SimplifiedLowering` / `MachineLoweringReducer` 单向降级），每个值携带显式 `RegisterRepresentation`（`Word64`/`Float64`/`Simd128`/`Simd256`） | `SirFunction` → `MachineLoweringPhase::lower_sir_to_lir` → `LirFunction::try_seal`（编译期类型隔离 + `verify_sir`/`verify_lir`）+ 一等 `TypeShape::Simd` | 杜绝高阶语义（`MakeVariant`/`Field`/`BoundsCheck`/`UpdateField`）泄漏进 `isel` |
| **InstructionSelector**<br>(`backend/instruction-selector.cc`) | 纯指令选择：只把 Machine Graph 翻译成 `InstructionSequence`（虚拟寄存器 `UnallocatedOperand` + 少量 ABI/ISA `FixedRegister` 约束 + 内存寻址模式融合），**绝不做寄存器缓存** | `kfrc-cfg-x64::isel`：只产 `VReg`（带 `RegClass`）+ 固定 ABI 约束 + 安全 `rhs_mem` 融合 | 净删 `isel/{slots,simd,xmm}.rs` ~2,800 行手工 XMM/YMM 缓存与 `detour`（含旧线性扫描合计 ~6,630 行） |
| **RegisterAllocator + GapResolver**<br>(`backend/linear-scan-allocator.cc`, `gap-resolver.cc`) | 目标无关线性扫描分配器，按 `MachineRepresentation` 分 Bank（GP vs FP/SIMD）分配物理寄存器与多宽溢出槽；独立 `GapResolver` 专门解并行搬移环（cycle-breaking scratch）和 `Stack -> Stack` 拷贝 | `kfrc-cfg-regalloc`（独立目标无关 Wimmer 多宽分配器：`Int`/`Float`/`Vec128`/`Vec256`/`Vec512`）+ `kfrc-cfg-x64::ra_bridge::GapResolver` | 统一寄存器分配事实源；未来扩展 `aarch64` 直接复用分配器 |
| **CodeGenerator + JumpThreading + Frame**<br>(`backend/code-generator.cc`, `jump-threading.cc`, `frame.h`) | Post-RA 独立阶段：空块跳转穿透（JumpThreading）、冷热块布局、帧布局与 Shrink-Wrap、纯机械的 `Assembler` 字节编码（绝不偷偷 clobber 未声明的寄存器） | `kfrc-cfg-x64::post_ra`（`Peephole` + `DeadSpillDSE` + `PostCfg` + `ShrinkWrap`）+ `codegen::encode`（零隐式 `xmm0..2` clobber + AVX 门控 VEX + SHA-NI 豁免） | 消除隐藏寄存器踩踏与 AVX-SSE 混用降频 |
| **Tiered Compilation**<br>(`Sparkplug / Maglev / Turboshaft`) | 按函数热度分级投入优化预算，冷函数只走线性时间快速通道，热循环函数才开启昂贵循环/向量优化 | 保留并细化 3-Tier 策略：`Cold`（仅轻量规范化）、`Warm`（双缓冲融合 + 标量简化）、`HotLoop`（完整 `LoopOptimizer` + AutoVec/SLP） | 在全程序 Fat LTO 场景下稳定维持 ~0.65× LLVM 编译耗时 |

---

## 2. 重点借鉴的三项 V8 核心工程模式

### 2.1 模式一：V8 Turboshaft `CopyingPhase` 与静态组合 `Reducer` 栈

在 V8 Turboshaft 中，优化不是写一个 2,000 行巨型 `match op` 函数同时做折叠、GVN、内存转发、分支裁剪和内联，而是定义如下分层：

```
  Input Graph (只读)
        │
        ▼
  CopyingPhase (外层驱动：按 RPO 遍历旧块与旧指令，维护 OldValueId → NewValueId 映射表)
        │  调用 Assembler::reduce_*(mapped_args)
        ▼
  ┌──────────────────────────────────────────────────────────┐
  │  Reducer Stack（静态泛型/零虚调用，顺序明确、职责正交）       │
  │  1. InliningReducer      : 拦截 Call，按 InlinePolicy     │
  │                            决定原地部分求值展开或放行       │
  │  2. BranchElimReducer    : 拦截 Branch/Switch，查 Fact    │
  │                            剪枝不可达臂、折叠无符号区间      │
  │  3. LoadElimReducer      : 拦截 Load/Store/CopyBytes，    │
  │                            维护支配树+多前驱 Alias MemCache │
  │  4. InstSimplifyReducer  : 拦截纯算术/语义/VecOp，执行      │
  │                            代数折叠与 Dead-Overflow 降级    │
  │  5. ValueNumberingReducer: 拦截纯指令（含 Vec*），查作用域   │
  │                            GVN 表去重，未命中则写入 Output   │
  └──────────────────────────────────────────────────────────┘
        │
        ▼
  Output Graph (追加写，零原地删改抖动)
```

**对 Rust 实现的关键约束（避免过度工程化）**：
- Rust 中不做深层 C++ CRTP 宏地狱，而是采用**显式结构体组合（Explicit Pipeline Context）**或**浅层 Trait Stack**：`CopyingContext` 持有各 Reducer 的独立状态子结构（`gvn: ScopedGvnTable`, `mem: AliasMemCache`, `facts: ScopedFacts`, `inline: InlinerState`），每个 Reducer 各自独立成一个文件且**只能通过只读视图读取其他状态**（例如 `InliningReducer` 读取 `facts` 做参数常量折叠，但不能直接改写 `gvn` 表）。
- **单向数据流与内联重入约束**：常规 Reducer 的输出要么返回一个已有的 `NewValueId`（折叠/转发/GVN 命中），要么流向下一层 Reducer 最终 `emit` 到 `Output Graph`；`InliningReducer` 在展开多块 callee 时则递归驱动整套 `CopyingPhase` + Reducer 栈，通过块级作用域栈隔离 callee 内部控制流与外层 `MemCache`/`ScopedGvnTable`/`ScopedFacts`。

### 2.2 模式二：V8 `Phase` 契约与 `MachineLoweringReducer` 单向门

V8 非常严格地划分“高阶语义操作（如 JS/Wasm 结构体、数组越界检查、分配）”与“机器级操作（如词宽读写、显式条件分支 + trap、运行时调用）”：
- **在 `MachineLoweringPhase` 之前**：优化器享受高阶语义（`MakeVariant`/`Discriminant`/`Field`/`BoundsCheck`/`AliasDomain`），能轻松做 BCE（边界检查消除）、Variant 穿透、Perceus 消除。
- **在 `MachineLoweringPhase` 这一道唯一关口**：一次性把所有残余高阶操作（含 `UpdateField`、`MakeAggregate`、`BoundsCheck -> Branch + Trap`、`HeapAlloc/HeapFree -> Call`、`Escape/Assume`）降级为纯机器 SSA `LirFunction`，完成 `post_lir` 后由 `try_seal` 校验。
- **在 `MachineLoweringPhase` 之后**：`kfrc-cfg-x64` 仅经校验封口门（`LirFunction::try_seal`）消费 `&LirFunction` 且不依赖 `kfrc-cfg-opt`，后续模块优化对改写或新建的函数重新 `try_seal`，即使 release 关闭诊断开关也须通过。

### 2.3 模式三：V8 `InstructionSequence` + `GapResolver` 后端解耦

V8 后端成功支持 x64 / arm64 / riscv64 且不出现 `isel` 与 regalloc 互殴的关键在于三条铁律：
1. **Isel 只吐“约束”不吐“寄存器缓存”**：例如 x64 `div` 需要 `rax`/`rdx`、`sha256rnds2` 需要 `xmm0`、SysV `call` 需要 `rdi..r9` + `xmm0..7`——Isel 只把这些声明为该指令的固定操作数约束（`FixedUse` / `FixedDef` / `Clobber`），其余所有值（包括 `Float` / `Vec128` / `Vec256` / `Vec512`）一律使用虚拟寄存器 `VReg`。
2. **并行搬移与栈槽搬移归 `GapResolver` 专职处理**：Wimmer 只输出逻辑 `Edit { from: Loc, to: Loc, class: RegClass }`；`GapResolver` 按 `RegClass` 统一解环（使用对应 Bank 的暂存槽/寄存器）、统一处理 `Stack -> Stack` 多字节搬移（对 `Vec128/256/512` 无 XMM 暂存时经 `R11` 分块搬移），并遵守目标栈对齐约束（x86-64 下强制 `vmovdqu`/`vmovdqu64`）。
3. **Assembler（`encode.rs`）绝不隐式踩踏未声明的寄存器**：任何需要临时寄存器的复杂指令（如 SSE2 `CmpGtU8` / `FloatCast` / `MovHiToXmm`）必须在 `isel` 拆成基础指令序列，或在 MIR 上显式声明 `EarlyDef` 临时 `VReg`，由 Wimmer 分配。

---

## 3. 与 V8 的刻意差异（保留 `kfrc` 面向 Rust AOT 的独有优势）

`cfg v2` 只吸收 V8 的架构纪律，**刻意不照搬** JS JIT 专属包袱：
- **无 GC Safepoint / Deoptimization / Tagged Pointer**：Rust AOT 无需 `ReferenceMap`、去优化帧状态（`FrameState`）和写屏障，生成的机器码与栈帧布局比 V8 更紧凑（保留 RSP 固定帧 + `AliasDomain`）。
- **保留整程序图 `ProgramGraph` 与跨 Crate Route C**：V8 以单函数 JIT 为中心，没有跨 crate LTO；`cfg v2` 在 Turboshaft 中端之上在 `kfrc-cfg::program` 叠加了 `ProgramGraph`（`off/thin/fat/fat_lazy` + Safe ICF + MergeFunctions + FastPathSplit），补齐静态 AOT 编译器的整程序优化维度。
- **保留 On-the-fly 部分求值内联**：V8 Turboshaft 的 Wasm 内联也采用图复制期展开；`cfg v2` 继续在 `CopyingPhase` 内边展开边剪枝，不分配死基本块，并叠加 `Early-SROA` + `Post-Inline SROA` 针对 Rust 迭代器与 `Option`/`Result` 抽象。
