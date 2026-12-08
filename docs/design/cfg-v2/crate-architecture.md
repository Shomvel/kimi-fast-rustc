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

## 2. `cfg v2` 精简 Workspace Crate 拓扑（7 个正交 Crate，零重命名抖动）

> **最小新拆原则**：全工作区**仅新拆 1 个叶 Crate——`kfrc-cfg-regalloc`**（把 9.7K 目标无关 Wimmer 从 x64 剥离至 Tier 0）。现有 Tier 3 的 **`kfrc-cfg`** 本身已处于依赖顶层，直接承载 `ProgramGraph`（`kfrc-cfg::program`）与对外门面，不再多拆一层 `kfrc-cfg2-program` + 400 行透传壳；原有 `kfrc-cfg-{ir,opt,x64}` **保持原名原位演进**，避免全仓 5,606 行集成测试与 `rustc_codegen_kfrc` 无谓改名，同时获得 **100% 相同的 Cargo 编译期边界与并行构建分层**。

```mermaid
flowchart TD
    subgraph T0["Cargo 并行编译 Tier 0 (叶节点)"]
        BODY["kfrc-body<br/>Typed Body / TypeShape::Simd / TypeOracle"]
        RA["kfrc-cfg-regalloc (唯一新拆 Crate)<br/>目标无关 Wimmer 多宽分配器<br/>(Int/Float/Vec128/256/512 + Gap 排序)"]
    end

    subgraph T1["Cargo 并行编译 Tier 1"]
        OBJ["kfrc-object<br/>ELF 目标文件发射 (+ workspace lints)"]
        IR["kfrc-cfg-ir<br/>SirFunction / LirFunction::try_seal / InstTable(16B SoA)<br/>AliasDomain(统一指针追踪) / SideTable / 5维 AnalysisCache<br/>build / verify / dump / eval / Summary"]
    end

    subgraph T2["Cargo 并行编译 Tier 2 (中端与后端 100% 并行编译)"]
        OPT["kfrc-cfg-opt<br/>Turboshaft CopyingPhase + Reducer 栈<br/>Dual-SROA / DSE & 写合并 / LoopCloner + peel<br/>InlinePolicy / MachineLoweringPhase + 3步 post_lir(含 fsched)"]
        X64["kfrc-cfg-x64<br/>纯 Isel (仅消费 &LirFunction!)<br/>WimmerBridge + GapResolver<br/>Post-RA + AVX门控 VEX Encode + Runtime"]
    end

    subgraph T3["Cargo Tier 3 (全程序图 + 门面)"]
        CFG["kfrc-cfg (含 kfrc-cfg::program)<br/>ProgramGraph + GlobalSymId<br/>off/thin/fat/fat_lazy 图组装<br/>GlobalDCE / FnAttrs / IPCP / ArgFacts / MergeFns / FastPath / SafeICF<br/>稳定外部 Facade + 集成/差分/四象限测试"]
    end

    subgraph T4["独立 rustc_private 工作区"]
        SHELL["rustc_codegen_kfrc<br/>MIR 提取 + inmem_lto Route C + kfrc-server"]
    end

    BODY --> OBJ
    BODY --> IR
    BODY --> OPT
    BODY --> X64
    BODY --> CFG
    IR --> OPT
    IR --> X64
    RA --> X64
    IR --> CFG
    OPT --> CFG
    X64 --> CFG
    OBJ --> SHELL
    BODY --> SHELL
    CFG --> SHELL
```

### 2.1 编译期边界铁律（由 Cargo 强制保证）

| 铁律 | 实现方式 | 收益 |
| :--- | :--- | :--- |
| **`kfrc-cfg-regalloc` 零 IR / 零 ISA 依赖** | 仅依赖 `std`（可选仅依赖 `kfrc-body` 的 `FxHash`），不依赖 `kfrc-cfg-ir` 或 `kfrc-cfg-x64` | 任何 x64 改动不触发 9.7K 行 Wimmer 重编译；未来 `kfrc-cfg-arm64` 直接复用 |
| **`kfrc-cfg-x64` 仅经校验封口门消费 `&LirFunction` 且零优化器依赖** | 不依赖 `kfrc-cfg-opt`；公开入口仅接受 `&LirFunction`（内部 `FunctionData` 私有，唯一构造门 `LirFunction::try_seal` 强过 `verify_lir`；原 `kfrc_cfg_ir::abi::{SYSV_ARG_REGS, SYSV_RET_REGS}` 迁入 `kfrc-cfg-x64` 消除反向依赖）。*注：因 `SirFunction`/`LirFunction`/16B `Opcode` 共享在 `kfrc-cfg-ir`，不宣称字面符号不可见，而是由“入口类型检查 + `try_seal` 校验门”双保险保证合法 L-IR 才能进入后端，验收包括编译失败用例与 release 中编辑后重封口拒绝非法 opcode/边实参* | 杜绝误传 `&SirFunction`、杜绝绕过 `MachineLoweringPhase`、杜绝在 `isel` 出现高阶语义补丁 |
| **`kfrc-cfg-opt` 与 `kfrc-cfg-x64` 完全解耦** | 两者互不依赖，处于 Cargo Tier 2 并行编译；**核心 6 个编译器 crate（`body`/`regalloc`/`ir`/`opt`/`x64`/`cfg`）严格维持零第三方依赖**（并行走 `ParExecutor` trait + `std::thread::scope`，位标志手写 `u16`；仅外围 ELF 发射 crate `kfrc-object` 保留 `object = "0.36"`） | 中端与后端开发构建并行化；核心链路零外部依赖拖慢冷编译；中端绝不会偷偷引入 x64 寄存器/帧假设 |
| **`kfrc-cfg-ir` 零优化启发式、零全程序状态** | 把 `abi.rs` 移入 `kfrc-cfg-opt::lowering`，把 `compute_module_fnattrs`/`MergeFunctions`/`SafeICF` 从 `summary.rs` 移入 `kfrc-cfg::program` | `kfrc-cfg-ir` 从 11.6K 瘦身为核心 IR + Builder + Verifier + Interpreter，变更频率骤降 |
| **`kfrc-cfg::program` 独占全程序符号图** | 所有跨函数/跨 crate 集合收口到 `ProgramGraph`（并停用 `kfrc-object` 无条件 ICF、以 `ProgramDataView` 取代 `Function::data_objects`），`rustc_codegen_kfrc` 只负责提供本地 `InMemCrateUnit` 与上游依赖清单 | 根治 18+ 散装集合同步漏改与双重 ICF 破坏函数指针身份，且无需多拆一层薄门面 crate |
| **100% Workspace Lint 与安全属性覆盖** | 补齐根包 `Cargo.toml` 与 `crates/kfrc-object/Cargo.toml` 的 `[lints] workspace = true`、补齐 `kfrc-object/src/lib.rs` `#![forbid(unsafe_code)]`；清零 `wimmer/regalloc.rs:1` 与 `wimmer/mod.rs:9,11` 的 `allow(dead_code)` | 消除子包/根包 lint 逃逸与死代码隐蔽堆积 |

---

## 3. 各 Crate 内部模块结构明细

### 3.1 `crates/kfrc-body`（新增 `TypeShape::Simd`，由 owner 导入类型）
```text
crates/kfrc-body/src/
├── lib.rs
├── body.rs          # TypedBody, Rvalue, SimdOp (复用 73 变体, 修 imm-shift arity() == 1)
├── types.rs         # TypeTable, TypeShape::Simd { element: TyId, lanes: u16, nominal: Option<String> }
├── oracle.rs        # TypeOracle, RecordedTypes (私有 overlay；owner 负责发号、记录导入与查询)
├── scalar_range.rs  # ScalarRange 区间代数
├── code.rs          # EncodedFunction, DataObject, Relocation, SymbolBinding
└── fx_hash.rs
```

### 3.2 `crates/kfrc-cfg-ir`（对标 V8 `turboshaft/graph` + `sidetable` + `bytecode-graph-builder`）
```text
crates/kfrc-cfg-ir/src/
├── lib.rs
├── ir/              # 按职责拆出原 1.7K 行 ir.rs (保留集中表驱动 Opcode match，不碎化)
│   ├── mod.rs       # 公开重导出、基础 ID 类型 (ValueId/BlockId/SlotId) 与通用工具
│   ├── opcode.rs    # Opcode 定义、16B InstRec 布局与集中表驱动元信息
│   ├── inst_table.rs# InstTable 封装 16B InstRec/tys/facts SoA 同步不变量
│   └── function.rs  # FunctionData、Block、Terminator、StackSlot、细粒度语义 mutator、
│                    #   统一 for_each_term_operand / peel_copy_cast
├── stage.rs         # 零开销阶段封装: SirFunction(FunctionData) / LirFunction(FunctionData)
│                    #   LirFunction::try_seal(data) 强制过 verify_lir(含 simd_legality 特征门禁), 一般编辑消费封口，最后一个写者后重新 try_seal
├── target_features.rs # TargetFeatureSet (64-bit 位图 + 未知特征保序集合) 与 simd_legality 矩阵
├── simd.rs          # 3 个静态形态向量 op (VecUnary / VecBinOp / VecOp3, 统一 SimdOp::to_payload())
├── alias.rs         # AliasDomain + 统一指针基址偏移追踪 (trace_base_offset / trace_slot_offset / trace_indexed_offset)
├── sidetable.rs     # V8 风格 FixedOpSideTable<T> / SparseOpSideTable<T> / BlockSideTable<T>
├── analysis.rs      # 统一 5 维 AnalysisCache (DomTree, Preds, RpoOrder, LoopForest, EscapeState, loop_depth)
├── summary.rs       # 仅保留单函数 FunctionSummary 与 mem_access_bytes (支持 32B/64B!)
├── build/           # 按职责拆出原 3.8K 行 build.rs (TypedBody → SirFunction 构建器)
│   ├── mod.rs       # build_function 骨架、SSA 参数/块构造、返回值与错误类型
│   ├── slots.rs     # can_be_pure_ssa、classify_slot_locals 与位图逃逸分析
│   ├── place.rs     # place_address_with_meta、read_discriminant_from_addr 与投影读写；维护 metadata 种类、元素步长与字节偏移（L48）
│   ├── rvalue.rs    # lower_rvalue、聚合/枚举与一等 SSA Vec* 构造
│   └── stmt.rs      # lower_statement、lower_terminator_prefix 与 lower_inline_asm
├── verify.rs        # verify_sir(&SirFunction) + verify_lir(&LirFunction)
├── dump.rs          # 统一文本 IR 打印
├── eval.rs          # 语义解释器 (EvalValue 扩展 Vec256/Vec512)
└── pass_env.rs      # 统一 OnceLock 环境变量白名单 (KFRC_VERIFY / KFRC_DUMP / KFRC_DUMP_WIMMER / KFRC_OPT_DISABLE)
```

### 3.3 `crates/kfrc-cfg-opt`（对标 V8 `turboshaft/copying-phase` + `reducers` + `machine-lowering`）
```text
crates/kfrc-cfg-opt/src/
├── lib.rs           # OptConfig (pre_opt_fast / tier 0-2 管线入口)
├── engine/
│   ├── mod.rs
│   ├── copying.rs   # V8 Turboshaft CopyingPhase (单趟 RPO 双缓冲拷贝引擎 + Old→New 映射)
│   └── context.rs   # CopyingContext 参数束 (自然消灭 forward/* 5 处 too_many_arguments)
├── analysis/
│   ├── mod.rs
│   ├── lattice.rs   # 只读 FactLattice (Const / UnsignedRange / KnownBits / KnownVariant)
│   └── util.rs      # 共享纯查询工具 (唯一 const_scalar_of, 删 forward/mod.rs 恒等包装)
├── reducers/        # 单调规范化 (Canonicalize — 零启发式, 永远有益)
│   ├── mod.rs
│   ├── sroa.rs      # 双点 SROA (Early-SROA 含常量 IndexAddr + 按需 Post-Inline SROA, 256B 向量数组 + 同宽位兼容)
│   ├── inst_simplify.rs # 代数/语义折叠、Dead-Overflow 降级(原 cfg_simplify.rs)、DemandedBits、endian load 合并
│   ├── branch_elim.rs   # V8 BranchEliminationReducer (空块/Variant 穿透、无符号区间折叠、菱形化简)
│   ├── block_param_opt.rs # 从原 2.2K 行 cfg_simplify.rs 拆出: 块参数窄化、常量比较折叠与冗余块参数消除
│   ├── gvn.rs           # V8 ValueNumberingReducer (支配树作用域 GVN, 覆盖纯 VecUnary/VecBinOp/VecOp3)
│   ├── load_elim.rs     # V8 LateLoadEliminationReducer (AliasDomain + 多前驱 MemCache)
│   ├── dse.rs           # 收口 DSE 模块: 统一 dead_slot_dse (S-IR/L-IR 共用, 含 IndexAddr/Cast/CopyBytes/显式退役槽) + 块内 straight_line_overwrite_dse
│   ├── store_coalesce.rs# 相邻写合并: Copy-Pair (跨 Load) 与 Const/Splat/Endian (别名 Load flush), dse 后置 + Cleanup 后置
│   ├── memcpy_opt.rs    # copy_fwd (新增 Opcode::Load 转发!) / sret_nrvo / narrow_inplace (退役 simd_wide_build_in_place)
│   ├── switch_lut.rs    # 原 scalar_ext.rs 拆出: 晚段稠密 Switch 查表降级 (返回 Vec<DataObject>, 含 crate_id)
│   ├── tagsplit.rs      # 原 scalar_ext.rs 拆出: 枚举合并块 Tag 特化
│   ├── smallcopy.rs     # 原 scalar_ext.rs 拆出: len <= 16 动态字节拷贝重叠展开
│   ├── slice_cmp.rs     # 原 scalar_ext.rs 拆出: 切片比较 memcmp/bcmp 首字节快路径
│   ├── devirt.rs        # 函内 + 可选模块 ProgramDataView 去虚化 (单函数与 ProgramGraph 共用, FxHashMap)
│   └── inline_reducer.rs# On-the-fly 部分求值递归展开 (读取 InlinePolicy 决策; 补 unnamed_address 校验)
├── policy/          # 代价驱动策略 (Cost-Guided — 独立成模块, 绝不混入 Canonicalize)
│   ├── mod.rs
│   └── inline.rs    # 硬护栏 + 单指令级精确无重复 net_added_so_far 连续代价模型 + 热点预扫描预算
├── loops/           # 仅 HotLoop Tier 执行 (含紧上限 pre_opt_fast FullUnroll)
│   ├── mod.rs       # [heap_opt] → peel → Rotate → BCE/LICM → Promote → Rotate2 → Idiom → AutoVec → LoopSpineCloner(2入口) → Bump
│   ├── heap_opt.rs  # 冻结独立模块: heapfwd + Perceus(对齐修复) + heap2stack(适配3参HeapFree + soundness修复, HAS_HEAP_OPS 门控)
│   ├── peel.rs      # 独立 .rodata 多块自然循环剥离 (FxHashMap, 拒克隆 InlineAsm, 与 ColdTrapSpine 解耦)
│   ├── licm_bce.rs  # LoopRotate + Semantic BCE + Alias-Domain LICM (自动覆盖一等 SSA Vec* 与 Load/Store(Vec))
│   ├── cloner.rs    # 共享 LoopSpineCloner (基于 AnalysisCache::loop_forest, 统一 ColdTrapSpine 与单块体复制)
│   ├── unroll.rs    # 2 策略入口: FullUnroll (const_trip/bounded_div) + RuntimeUnroll (4x + 独立前置条件的 2x)
│   ├── promote.rs   # 循环标量/向量累加器提升 (放开 is_scalar/sz/same_repr 支持 16/32/64B Simd)
│   ├── autovec.rs   # 发射一等 Vec128 (删生产空转的 analyze_guardless_vectorizable_loops)
│   ├── slp.rs       # 块内 SLP 向量化 (改发 VecBinOp + Load/Store(Vec128), 补屏障白名单, FxHashMap)
│   ├── idiom.rs     # memcpy/memset 循环惯用法识别
│   └── bump.rs      # 后增指针偏移重写 (原 loop_ext.rs 拆出, FxHashMap)
└── lowering/        # 唯一单向边界: SirFunction → LirFunction (对标 V8 MachineLoweringPhase)
    ├── mod.rs       # lower_sir_to_lir(SirFunction) -> Result<LirFunction, VerifyError> (零分配 &RecordedTypes, 去死 summaries 参数 + try_seal)
    ├── abi_lower.rs # MakeVariant/Field/UpdateField/MakeAggregate(含 Load 物化)/BoundsCheck(无符号切分)/HeapAlloc/3参HeapFree/Slice
    ├── legalize.rs  # i128 合法化 (配合 post_lir::lir_cleanup 死半字与轻量代数/常量折叠)
    ├── post_lir.rs  # 极简 3 步: 1) lir_cleanup (Copy/PackWords/2-way Switch/死半字+轻量代数折叠/共享 dead_slot_dse)
    │                #            2) cleanup_layout_cfg (刷新 loop_depth)  3) fsched (无条件 sink_constants 吸收 abi.rs:725)
    └── fsched.rs    # 后移至 L-IR 末尾: sink_constants(含热→循环内冷块) + sink_increments + 列表调度 (FxHashMap)
```

### 3.4 `crates/kfrc-cfg-regalloc`（唯一新拆叶 Crate，对标 V8 `backend/register-allocator`）
```text
crates/kfrc-cfg-regalloc/src/
├── lib.rs           # 清零整文件 #![allow(dead_code)] 与 FORGE_* 遗留环境变量
├── reg.rs           # RegClass::{Int, Float, Vec128, Vec256, Vec512}, PReg(u8), PRegSet, RegEnv
├── ir.rs            # RaFunc, RaInst, RaOperand, Edit, Loc, RematKind
├── moves.rs         # 并行搬移序列器 (支持 Int + Float + Vec128/256/512 分 Bank/宽度暂存)
├── liveness.rs      # 原 6.6K 行 regalloc.rs 拆出: find_loops / find_loop_edges / prepare / build_intervals
├── scan.rs          # Wimmer 线性扫描核心: allocate_bank / try_alloc_free / alloc_blocked / split_and_spill
├── recolor.rs       # 亲和度图与后着色合并: build_affinities / recolor_groups
├── spill_color.rs   # 4 宽度桶 {1,2,4,8} color_spill_slots / slot_interference / place_slots / pair_slots
├── post_edits.rs    # 分配后 Edit 优化: mirrors_at_block_starts / hoist_partial_reloads / forward_reloads / sink_spill_stores
├── allocator.rs     # RegAllocator::run 主编排与边解析写回 RaOutput
└── tests/           # 按主题拆出原 2.8K 行 tests.rs
    ├── mod.rs
    ├── unit.rs      # 基础分配、固定寄存器、clobber 与溢出着色单测
    ├── remat.rs     # Remat / RematBase / reload forwarding 专项测试
    └── stress_fuzz.rs # 多宽混合随机压力与锁步解释器验证 (Int+Float+Vec128+Vec256+Vec512)
```

### 3.5 `crates/kfrc-cfg-x64`（对标 V8 `backend/x64/`）
```text
crates/kfrc-cfg-x64/src/
├── lib.rs           # 唯一入口: compile_lir_to_x64(&LirFunction, ...) -> EncodedFunction (零 mfunc.clone())
├── mir.rs           # MFunc (含 vreg_classes), MInst, 分离的 PReg(0..15) 与 XmmReg(0..15),
│                    #   LoadFloat/StoreFloat, 拆分的 FloatCast*, MInlineAsm(含 xmm_clobber_mask)
├── isel/            # 纯指令选择 (净删 ~2,800 行手工向量缓存!)
│   ├── mod.rs       # 含原 isel/xmm.rs:501-862 迁回的通用标量/ABI 辅助与 SYSV_ARG_REGS/SYSV_RET_REGS
│   ├── slots.rs     # 仅保留栈槽着色 assign_colored_slot_offsets (~530 行, 提供 max_local_slot_align；frame 另合入各调用对齐要求) 与 Bank-1 死定义消除 (删 LoopVecPlan/LoopXmmPlan)
│   ├── block.rs     # 函数入口参数绑定与基本块选择驱动 (无 detour)
│   ├── terminator.rs# 从原 1.8K 行 block.rs 拆出: 终结符 lowering、跳转表与 emit_edge_copies
│   ├── inst.rs      # 从原 2.7K 行 inst.rs 瘦身: 纯标量算术/比较/位操作选择 (零高阶 S-IR 分支!)
│   ├── call.rs      # 从原 inst.rs 拆出: Direct/Indirect/TailCall 共用 SysV CallLayout（参数/返回、变参 %al、宽栈参及其绝对对齐）
│   ├── mem.rs       # 从原 inst.rs 拆出: Load/Store/Atomic 与 lower_copy_bytes (VReg 化)
│   ├── inline_asm.rs# 从原 inst.rs 拆出: lower_inline_asm_inst (~350 行)
│   ├── simd.rs      # 纯 VReg VecUnary/VecBinOp/VecOp3 + 单用 rhs_mem 融合
│   └── int128.rs    # 128-bit 算术选择
├── ra_bridge/       # 从原 3.3K 行 wimmer/bridge.rs 拆出 (对标 V8 LiveRangeConnector + GapResolver)
│   ├── mod.rs       # 入口 allocate_registers_wimmer、RegEnv、RematKind、Bank 0/1 映射 (缓存 KFRC_DUMP_WIMMER)
│   ├── pre_ra.rs    # normalize_cfg (临界边拆分 + 热冷 RPO)、fuse_add_carry_adc、expand_fixed_ops (含 InlineAsmRendered in/out)
│   ├── ssa.rs       # construct_strict_ssa、compute_idom 与 emit_phys_parallel_copy（区分 ABI 入口值、显式 undef 和软 hint）
│   ├── frame.rs     # RSP 向上 / RBP 向下 spill_disp + 动态帧重对齐 4 不变量 (外发栈参预留/lea rsp 恢复/按局部与出参共同要求对齐/仅负偏移重写)
│   ├── gap_resolver.rs # Edit 展开: 强制非对齐 vmovdqu/vmovdqu64, 8B Float, Stack->Stack 拷贝, RematBase live R11 保护
│   └── operands.rs  # 集中 MInst 操作数表: push_inst_operands (含非交换 SSE2/SHA-NI EarlyDef)、apply_inst_allocs、统一 visit/rewrite
├── post_ra/
│   ├── mod.rs
│   ├── peephole.rs  # 纯 GPR PReg(0..15) 窥孔优化 (同步 StoreFloat 失效 mem_cache)
│   ├── post_cfg.rs  # 死溢出消除 (接入 LoadFloat/StoreFloat)、尾合并后跨块 EFLAGS + uses_wide_vec && func_allows_avx && !ret_is_wide_vec 尾声判断
│   └── shrink_wrap.rs # !uses_wide_vec 且 frame_align <= 16
├── codegen/         # 从原 2.8K 行 encode.rs 按指令域拆出 (保留 6 处 VEX/EVEX 多参签名不强套 struct)
│   ├── mod.rs
│   ├── encode.rs    # 帧序言/尾声、动态重对齐、分支松弛、跳转表与主分发循环
│   ├── encode_gpr.rs# 整数 ALU/乘除/内存/原子/位操作与底层字节发射原语
│   ├── encode_float.rs # 标量浮点、LoadFloat/StoreFloat 与拆分后的 FloatCast*
│   ├── encode_simd.rs  # 128/256/512 VEX/EVEX 编码、func_allows_avx 门控 vzeroupper 与完整合法性矩阵 (含 vpclmulqdq/L2649)
│   ├── asm.rs       # 修复 kx<n> XMM clobber 保留
│   ├── inline_asm_encode.rs
│   └── runtime.rs
└── eval.rs          # 机器级参考解释器 (支持 256/512-bit 向量、XmmReg、LoadFloat/StoreFloat、拆分 FloatCast* 与动态帧重对齐)
```

### 3.6 `crates/kfrc-cfg`（全程序图 `program/` + 稳定外部门面 + 按领域拆分的集成测试）
```text
crates/kfrc-cfg/
├── src/
│   ├── lib.rs       # 稳定外部 Facade (compile_body / run_crate_pipeline; 仅单函数缓存入口按需挂 TrackedQueryOracle)
│   └── program/     # 收口全部跨函数/跨 Crate 编排与 ~18 个散装集合 (确定性 GlobalSymId 密集遍历)
│       ├── mod.rs
│       ├── graph.rs     # ProgramGraph, GlobalSymId, SymbolNode (SymbolLinkage + 手写 SymbolFlags(u16)), FuncStage, outgoing_refs
│       ├── verify.rs    # verify_program_graph (全图闭包与重定位封闭性校验)
│       ├── assemble.rs  # off / thin / fat / fat_lazy 统一图组装 + 确定性 LinkOnce 去重
│       ├── dce.rs       # GlobalDCE + freeze_unwritten_statics + .rodata 活收割
│       ├── fnattrs.rs   # 跨函数属性传播 (compute_module_fnattrs: no_write / nocapture)
│       ├── ipcp.rs      # 全程序 S-IR 常量参数传播 (FxHashMap, 原 module_opt.rs) + 触发二次 devirt
│       ├── argfacts.rs  # 全程序 S-IR 实参区间/非空事实传播 (FxHashMap, 原 module_opt.rs)
│       ├── merge_fns.rs # L-IR ShapeKey / CanonView / merge_parameterized_functions (增量注册 .Lkfrc_mdesc_*)
│       ├── fastpath.rs  # L-IR run_module_fastpath (原 module_opt.rs, 增量注册 <sym>.slow)
│       ├── safe_icf.rs  # Encoded 阶段 Safe ICF (增量注册 tail-jmp thunk 与重定位改写)
│       └── pipeline.rs  # 多波次 BSP 编排 (ParExecutor, 零第三方依赖)
└── tests/           # 按领域拆出原 5.6K 行 integration_and_fuzz.rs (加速单测增量重编译)
    ├── common/mod.rs        # 共享 IR 构造、编译与双解释器执行辅助
    ├── opt_passes.rs        # 中端规范化、内联、循环、SROA/DSE/写合并回归
    ├── simd_and_abi.rs      # 128/256/512-bit SIMD、跨后端 ABI、vzeroupper 与动态帧重对齐回归
    ├── x64_codegen.rs       # 寄存器分配、i128、inline asm、窥孔与机器级回归
    ├── program_graph_lto.rs # ProgramGraph、Thin/Fat/fat_lazy、Safe ICF 与跨 crate 回归
    └── fuzz_differential.rs # 结构化与生成式差分模糊测试
```

### 3.7 `crates/rustc_codegen_kfrc`（独立 `rustc_private` 壳层 — 按需轻拆）
- 现有 `convert/` 已按主题分文件，主要中大型文件为 `cfg_backend.rs`（~1.2K 行，可按需拆为单函数编译胶水与 Crate/LTO 编排两文件）、`convert/asm_x86.rs`（~1.2K 行）与 `convert/intrinsics/x86.rs`（~1.1K 行），无需大规模目录重排。

---

## 4. Workspace `Cargo.toml` 目标清单（仅新增 1 个叶 Crate）

```toml
[workspace]
members = [
    ".",
    "crates/kfrc-body",
    "crates/kfrc-cfg-regalloc",  # 唯一新拆叶 Crate (Stage 0)
    "crates/kfrc-cfg-ir",        # 原位演进
    "crates/kfrc-cfg-opt",       # 原位演进
    "crates/kfrc-cfg-x64",       # 原位演进
    "crates/kfrc-cfg",           # 原位演进 (新增 program/ 子模块)
    "crates/kfrc-object",        # 补齐 [lints] workspace = true
]
exclude = ["crates/rustc_codegen_kfrc", "crates/rustc_codegen_llvm_profile"]
```

> **零双套 IR 断层、零重命名风暴**：仅 Stage 0 抽出 `kfrc-cfg-regalloc`，其余 crate 全程原位演进，每一步 `cargo test --workspace` 与固定工具链下的 `crates/rustc_codegen_kfrc` 测试均无缝衔接。
