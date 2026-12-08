# `cfg v2` 新 Workspace Crate 结构与依赖边界

> **核心设计原则**：与其靠文档和 Code Review 约定“不要把高阶语义写进 `isel`”、“不要把寄存器分配写进指令选择”、“不要在 IR 核里塞全程序符号逻辑”，不如用 **Cargo Crate 依赖 DAG + Rust 类型可见性**在编译期把概念边界焊死。

---

## 1. v1 Crate 现状问题

当前（`82b2a3a`）主工作区由 6 个 crate 组成（另加独立工作区 `rustc_codegen_kfrc`），其中 3 个核心 crate 严重职责过载：

| v1 Crate | 当前 LOC | 职责混杂点 |
| :--- | :---: | :--- |
| `kfrc-cfg-ir` | ~11.6K | 同时混杂了核心 IR 数据结构（`ir.rs`/`alias.rs`）、MIR 构建器（`build.rs` 3.8K）、S-IR→L-IR 降级（`abi.rs` 1.3K）、以及**全程序级** `MergeFunctions` / `ShapeKey` / `SafeICF`（`summary.rs` 2.6K） |
| `kfrc-cfg-opt` | ~24.4K | 同时混杂了单函数规范化、代价驱动内联、循环优化、i128 合法化（`legalize.rs`）、以及全程序级 `FastPathSplit` / `devirt`（`module_opt.rs` 2.1K + `devirt.rs` 0.8K） |
| `kfrc-cfg-x64` | ~30.0K | 将**目标无关的 Wimmer 寄存器分配器**（`wimmer/reg.rs` + `regalloc.rs` + `moves.rs` + 单测共 ~9.7K）与 x86-64 `isel` / `encode` / 旧线性扫描强绑在同一 crate，既无法复用到未来 `aarch64`，又拖慢 `isel`/`encode` 的增量重编译 |
| `kfrc-cfg` | ~2.9K (+5.6K tests) | 既是外部薄门面，又塞进了 2.5K 的 `pipeline.rs` + `cross_crate.rs` 全程序编排与 ~18 个散装符号集合 |

---

## 2. `cfg v2` 新 Workspace Crate 拓扑（8 个正交 Crate）

```mermaid
flowchart TD
    subgraph T0["Cargo 并行编译 Tier 0 (叶节点)"]
        BODY["kfrc-body<br/>Typed Body / TypeShape::Simd / TypeOracle"]
        RA["kfrc-cfg2-regalloc<br/>目标无关 Wimmer 多宽分配器<br/>(Int/Float/Vec128/256/512 + Gap 排序)"]
    end

    subgraph T1["Cargo 并行编译 Tier 1"]
        OBJ["kfrc-object<br/>ELF 目标文件发射"]
        IR["kfrc-cfg2-ir<br/>SirFunction / LirFunction / 16B InstRec<br/>AliasDomain / SideTable / AnalysisCache<br/>build / verify / dump / eval / Summary"]
    end

    subgraph T2["Cargo 并行编译 Tier 2 (中端与后端 100% 并行编译)"]
        OPT["kfrc-cfg2-opt<br/>Turboshaft CopyingPhase + Reducer 栈<br/>Dual-SROA / LoopOpt / InlinePolicy<br/>MachineLoweringPhase (Sir → Lir)"]
        X64["kfrc-cfg2-x64<br/>纯 Isel (仅消费 LirFunction!)<br/>WimmerBridge + GapResolver<br/>Post-RA + VEX Encode + Runtime"]
    end

    subgraph T3["Cargo Tier 3"]
        PROG["kfrc-cfg2-program<br/>ProgramGraph + GlobalSymId<br/>off/thin/fat/fat_lazy 图组装<br/>GlobalDCE / MergeFunctions / FastPath / SafeICF"]
    end

    subgraph T4["Cargo Tier 4 (门面 & 前端壳)"]
        FACADE["kfrc-cfg<br/>稳定外部 Facade + 集成/差分/四象限测试"]
        SHELL["rustc_codegen_kfrc (独立 rustc_private 工作区)<br/>MIR 提取 + inmem_lto Route C + kfrc-server"]
    end

    BODY --> OBJ
    BODY --> IR
    BODY --> OPT
    BODY --> X64
    BODY --> PROG
    IR --> OPT
    IR --> X64
    RA --> X64
    IR --> PROG
    OPT --> PROG
    X64 --> PROG
    PROG --> FACADE
    OBJ --> SHELL
    BODY --> SHELL
    FACADE --> SHELL
```

### 2.1 编译期边界铁律（由 Cargo 强制保证）

| 铁律 | 实现方式 | 收益 |
| :--- | :--- | :--- |
| **`kfrc-cfg2-regalloc` 零 IR / 零 ISA 依赖** | 仅依赖 `std`（可选仅依赖 `kfrc-body` 的 `FxHash`），不依赖 `kfrc-cfg2-ir` 或 `kfrc-cfg2-x64` | 任何 x64 改动不触发 9.7K 行 Wimmer 重编译；未来 `kfrc-cfg2-arm64` 直接复用 |
| **`kfrc-cfg2-x64` 看不见优化器也看不见 `Sir`** | 不依赖 `kfrc-cfg2-opt`；公开入口只接受 `&LirFunction`（`LirFunction` 只能经 `kfrc-cfg2-ir::stage::LirFunction::try_seal` 过 `verify_lir` 后生成；原 `kfrc_cfg_ir::abi::{SYSV_ARG_REGS, SYSV_RET_REGS}` 迁入 `kfrc-cfg2-x64` 消除反向依赖） | 编译期彻底杜绝 `isel` 出现高阶语义补丁或绕过 `MachineLoweringPhase` |
| **`kfrc-cfg2-opt` 与 `kfrc-cfg2-x64` 完全解耦** | 两者互不依赖，处于 Cargo Tier 2 并行编译；核心编译器工作区（`body`/`ir`/`opt`/`regalloc`/`x64`/`program`/`cfg`）**严格维持零第三方依赖**（并行走 `ParExecutor` trait + `std::thread::scope`，位标志手写 `u16`） | 中端与后端开发构建并行化；零外部依赖拖慢冷编译；中端绝不会偷偷引入 x64 寄存器/帧假设 |
| **`kfrc-cfg2-ir` 零优化启发式、零全程序状态** | 把 `abi.rs` 移入 `kfrc-cfg2-opt::lowering`，把 `MergeFunctions`/`SafeICF` 从 `summary.rs` 移入 `kfrc-cfg2-program` | `kfrc-cfg2-ir` 从 11.6K 瘦身为核心 IR + Builder + Verifier + Interpreter，变更频率骤降 |
| **`kfrc-cfg2-program` 独占全程序符号图** | 所有跨函数/跨 crate 集合收口到 `ProgramGraph`，`rustc_codegen_kfrc` 只负责提供本地 `InMemCrateUnit` 与上游依赖清单 | 根治 18+ 散装集合同步漏改引发的链接错误 |

---

## 3. 各 Crate 内部模块结构明细

### 3.1 `crates/kfrc-body`（保持稳定，仅增 `TypeShape::Simd`）
```text
crates/kfrc-body/src/
├── lib.rs
├── body.rs          # TypedBody, Rvalue, SimdOp (保留 128/256/512 语义枚举)
├── types.rs         # TypeTable, TypeShape::Simd { element: TyId, lanes: u16 }
├── oracle.rs        # TypeOracle, RecordedTypes (含 vectors, enums, aggregates)
├── scalar_range.rs  # ScalarRange 区间代数
├── code.rs          # EncodedFunction, DataObject, Relocation, SymbolBinding
└── fx_hash.rs
```

### 3.2 `crates/kfrc-cfg2-ir`（对标 V8 `turboshaft/graph` + `sidetable` + `bytecode-graph-builder`）
```text
crates/kfrc-cfg2-ir/src/
├── lib.rs
├── ir.rs            # FunctionData (16B InstRec, extra, Block, Terminator, StackSlot;
│                    #   blocks/insts/slots 经 blocks_mut()/insts_mut() 自动递增脏纪元)
├── stage.rs         # 零开销阶段封装: SirFunction(FunctionData) / LirFunction(FunctionData)
│                    #   LirFunction::try_seal(data) 强制过 verify_lir，LirFunction::mutate_lir(|f|...) 受控闭环修改
├── simd.rs          # VecUnary / VecBinOp / VecOp3 / VecSplat / VecBitmask 编解码与类型规则
├── alias.rs         # AliasDomain (Local / Unique / Frozen / ReadOnlyConst / Shared)
├── sidetable.rs     # V8 风格 FixedOpSideTable<T> / SparseOpSideTable<T> / BlockSideTable<T>
├── analysis.rs      # AnalysisCache (按 CfgEpoch/DefEpoch 缓存 DomTree, Preds, LoopForest, EscapeState)
├── summary.rs       # 仅保留单函数 FunctionSummary 与调用元数据 + mem_access_bytes (支持 32B/64B!)
├── build.rs         # TypedBody → SirFunction 构建器 (直接发射 SSA Vec*, 不再产 SimdWide)
├── verify.rs        # verify_sir(&SirFunction) + verify_lir(&LirFunction)
├── dump.rs          # 统一文本 IR 打印
├── eval.rs          # 语义解释器 (EvalValue 扩展 Vec256/Vec512)
└── pass_env.rs      # KFRC_VERIFY / KFRC_DUMP 诊断环境
```

### 3.3 `crates/kfrc-cfg2-opt`（对标 V8 `turboshaft/copying-phase` + `reducers` + `machine-lowering`）
```text
crates/kfrc-cfg2-opt/src/
├── lib.rs           # OptConfig (pre_opt_fast / tier 0-2 管线入口)
├── engine/
│   ├── mod.rs
│   ├── copying.rs   # V8 Turboshaft CopyingPhase (单趟 RPO 双缓冲拷贝引擎 + Old→New 映射)
│   └── context.rs   # 正交 Reducer 上下文与单向 emit 管道
├── analysis/
│   ├── mod.rs
│   ├── lattice.rs   # 只读 FactLattice (Const / UnsignedRange / KnownBits / KnownVariant)
│   └── util.rs      # 共享纯查询工具 (is_pure_for_gvn, const_scalar_of, ...)
├── reducers/        # 单调规范化 (Canonicalize — 零启发式, 永远有益)
│   ├── mod.rs
│   ├── sroa.rs      # 双点 SROA (Early-SROA 含常量 IndexAddr + 按需 Post-Inline SROA, 支持 >64B 向量数组)
│   ├── inst_simplify.rs # 代数/语义折叠、Dead-Overflow 降级、DemandedBits、idioms
│   ├── branch_elim.rs   # V8 BranchEliminationReducer (空块/Variant 穿透、无符号区间折叠、菱形化简)
│   ├── gvn.rs           # V8 ValueNumberingReducer (支配树作用域 GVN, 覆盖纯 Vec*)
│   ├── load_elim.rs     # V8 LateLoadEliminationReducer (AliasDomain + 多前驱 MemCache)
│   ├── memcpy_opt.rs    # splat_store_coalesce / store_merge / copy_fwd / sret_nrvo / narrow_inplace / dse (退役 simd_wide_build_in_place)
│   ├── scalar_ext.rs    # 中段 heapfwd / tagsplit + 晚段 switch_lut (返回 Vec<DataObject>) / slice_cmp / smallcopy
│   ├── devirt.rs        # 函内 + 可选模块 .rodata 去虚化 (供单函数 Phase 1b.5 与 ProgramGraph Phase 1.75 共用)
│   └── inline_reducer.rs# On-the-fly 部分求值递归展开 (读取 InlinePolicy 决策)
├── policy/          # 代价驱动策略 (Cost-Guided — 独立成模块, 绝不混入 Canonicalize)
│   ├── mod.rs
│   └── inline.rs    # 硬护栏 + 预测总大小连续代价模型 + 热点预扫描预算
├── loops/           # 仅 HotLoop Tier 执行 (含紧上限 pre_opt_fast TinyUnroll)
│   ├── mod.rs       # Perceus/Heap2Stack → Peel → Rotate → BCE → LICM → Promote → Rotate2 → Idiom → AutoVec → Unroll/RUnroll → Bump
│   ├── heap_opt.rs  # Perceus 原地堆复用 + 非逃逸 Heap-to-Stack 提升 (从旧 loops/mod.rs 拆分独立)
│   ├── licm_bce.rs  # LoopRotate + Semantic BCE + Alias-Domain LICM (自动覆盖一等 SSA Vec* 与 Load/Store(Vec))
│   ├── unroll.rs    # 4 种展开器 (Const-Trip 含 pre_opt 紧上限 / Bounded-Div / 4x Runtime / Tiny Self-Loop)
│   ├── promote.rs   # 循环标量/向量累加器提升 (放开 16/32/64B Simd)
│   ├── autovec.rs   # 发射一等 Vec128 (告别 [u8;16] hack 与 ExtractWord)
│   ├── slp.rs       # 块内 SLP 向量化 (改发 VecBinOp + Load/Store(Vec128))
│   ├── idiom.rs     # memchr/memset 循环惯用法识别
│   └── loop_ext.rs  # rodata 循环剥离 (peel) + 后增指针偏移重写 (bump)
├── fsched.rs        # Pre-ISel 块内调度与活跃区间收缩 (sink_constants / sink_increments / list scheduling)
└── lowering/        # 唯一单向边界: SirFunction → LirFunction (对标 V8 MachineLoweringPhase)
    ├── mod.rs       # lower_sir_to_lir(SirFunction) -> LirFunction (调用 LirFunction::try_seal)
    ├── abi_lower.rs # MakeVariant/Field/UpdateField/MakeAggregate/BoundsCheck(块切分)/HeapAlloc/HeapFree/Slice
    ├── legalize.rs  # i128 合法化 (配合紧随其后的轻量死半字 DCE，保持 (lo,hi) 死半字消除能力)
    └── post_lir.rs  # post_layout_cleanup + cleanup_layout_cfg + eliminate_dead_local_slot_stores + sink_single_use_constants + i128 死半字清理
```

### 3.4 `crates/kfrc-cfg2-regalloc`（对标 V8 `backend/register-allocator`）
```text
crates/kfrc-cfg2-regalloc/src/
├── lib.rs
├── reg.rs           # RegClass::{Int, Float, Vec128, Vec256, Vec512}, PReg(u8), PRegSet, RegEnv
├── ir.rs            # RaFunc, RaInst, RaOperand, Edit, Loc, RematKind
├── moves.rs         # 并行搬移序列器 (支持 Int + Float + Vec128/256/512 分 Bank/宽度暂存)
├── spill_color.rs   # 4 宽度桶 {1,2,4,8} color_spill_slots + place_slots + pair_slots
├── allocator.rs     # Wimmer 线性扫描主引擎 (拆分、合并、重物质化、无 1/2-unit 硬编码)
└── tests.rs         # 多宽混合压力随机测试 (Int+Float+Vec128+Vec256+Vec512 环拷贝/溢出/对齐验证)
```

### 3.5 `crates/kfrc-cfg2-x64`（对标 V8 `backend/x64/`）
```text
crates/kfrc-cfg2-x64/src/
├── lib.rs           # 唯一入口: compile_lir_to_x64(&LirFunction, ...) -> EncodedFunction
├── mir.rs           # MFunc (含 vreg_classes), MInst, 分离的 PReg(0..15) 与 XmmReg(0..15),
│                    #   LoadFloat/StoreFloat, MInlineAsm(含 xmm_clobber_mask)
├── isel/            # 纯指令选择 (净删 ~3,100 行手工向量缓存!)
│   ├── mod.rs       # 含原 isel/xmm.rs:501-862 迁回的通用标量/ABI 辅助与 SYSV_ARG_REGS/SYSV_RET_REGS
│   ├── block.rs     # 控制流与参数/返回值 ABI 固定约束 (无 detour)
│   ├── inst.rs      # 标量/内存/分支/调用指令选择 (零高阶 S-IR 分支!)
│   ├── simd.rs      # 纯 VReg VecUnary/VecBinOp/VecOp3/VecSplat/VecBitmask + 单用 rhs_mem 融合
│   └── int128.rs    # 128-bit 算术选择
├── ra_bridge/       # 对标 V8 LiveRangeConnector + GapResolver
│   ├── mod.rs       # MFunc → RaFunc 转换 (Bank 0/1 固定约束、Call XMM clobber、InlineAsmRendered)
│   ├── ssa.rs       # 感知 Bank 0/1 的 construct_strict_ssa
│   ├── frame.rs     # RSP 向上 / RBP 向下 spill_disp(slot, class) 精确计算
│   └── gap_resolver.rs # Edit 展开: 强制非对齐 vmovdqu/vmovdqu64, 8B Float, Stack->Stack 分块向量拷贝
├── post_ra/
│   ├── mod.rs
│   ├── peephole.rs  # 纯 GPR PReg(0..15) 窥孔优化 (零移位 panic)
│   ├── post_cfg.rs  # 死溢出消除 + uses_wide_vec 感知的尾合并/零尾声判断
│   └── shrink_wrap.rs
├── codegen/
│   ├── mod.rs
│   ├── encode.rs    # 纯机械编码器: 零隐式 xmm0..2 clobber + uses_wide_vec 统一 VEX + vzeroupper
│   ├── asm.rs
│   ├── inline_asm_encode.rs
│   └── runtime.rs
└── eval.rs          # 机器级解释器 (同步验证 GPR + XMM/YMM/ZMM)
```

### 3.6 `crates/kfrc-cfg2-program`（全程序图与跨 Crate 编排）
```text
crates/kfrc-cfg2-program/src/
├── lib.rs
├── graph.rs         # ProgramGraph, GlobalSymId, SymbolNode (完整 Linkage/Visibility),
│                    #   SymbolKind::{Func(FuncStage), Data, Runtime, Extern}, outgoing_refs
├── verify.rs        # verify_program_graph (全图闭包与重定位封闭性校验)
├── assemble.rs      # off / thin / fat / fat_lazy 统一图组装 + 确定性 LinkOnce 去重
├── dce.rs           # GlobalDCE + freeze_unwritten_statics + .rodata 活收割
├── fnattrs.rs       # 跨函数属性传播 (compute_module_fnattrs: no_write / nocapture)
├── ipcp.rs          # 全程序 S-IR 常量参数传播 (run_module_ipcp, 原 module_opt.rs) + 触发二次 devirt
├── argfacts.rs      # 全程序 S-IR 实参区间/非空事实传播 (run_module_argfacts, 原 module_opt.rs)
├── merge_fns.rs     # L-IR ShapeKey / CanonView / merge_parameterized_functions (增量注册 .Lkfrc_mdesc_*)
├── fastpath.rs      # L-IR run_module_fastpath (原 module_opt.rs, 增量注册 <sym>.slow)
├── safe_icf.rs      # Encoded 阶段 Safe ICF (增量注册 tail-jmp thunk 与重定位改写)
└── pipeline.rs      # 多波次 BSP 编排 (Pre-Opt → CGSCC → Freeze/Devirt/IPCP/ArgFacts → Full Opt+Lower → L-IR Opt → Codegen+SafeICF)
```

### 3.7 `crates/kfrc-cfg`（薄门面 + 兼容层 + 集成测试）
- 在整个迁移周期内保持对外公共 API 向后兼容，避免 `rustc_codegen_kfrc` 反复大规模改写；
- 持有 `tests/integration_and_fuzz.rs` 与四象限 Zen 4 回归基准测试套件。

---

## 4. Workspace `Cargo.toml` 目标清单

```toml
[workspace]
members = [
    ".",
    "crates/kfrc-body",
    "crates/kfrc-cfg2-ir",
    "crates/kfrc-cfg2-opt",
    "crates/kfrc-cfg2-regalloc",
    "crates/kfrc-cfg2-x64",
    "crates/kfrc-cfg2-program",
    "crates/kfrc-cfg",
    "crates/kfrc-object",
]
exclude = ["crates/rustc_codegen_kfrc", "crates/rustc_codegen_llvm_profile"]
```

> 迁移过渡期采用**最小新拆 + 原位演进**策略（见 [migration-plan.md](migration-plan.md)）：仅新拆两个真正新增边界的 crate——`kfrc-cfg2-regalloc`（Stage 0）与 `kfrc-cfg2-program`（Stage 5）；原有 `kfrc-cfg-{ir,opt,x64}` 均**原位演进**并在 Stage 3/4/6 一次性切换/更名依赖，**绝不出现 `kfrc-cfg-ir` 与 `kfrc-cfg2-ir` 两套 IR 并存的过渡断层**，确保每一步 `cargo test` 均可独立通过。
