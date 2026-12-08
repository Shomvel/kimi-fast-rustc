# `kimi-fast-rustc` 系统性概念重构设计文档

> [!IMPORTANT]
> **核心架构决策（基线 `82b2a3a`）**：
> 1. **执行起点 — 先打通 Phase 2a/2b（Wimmer 多宽向量基础设施 → 一等 SSA `Vec*` → 净删 ~3,500 行 `isel` 手工向量缓存）**：优先拿下性能杠杆最大（`SlimAVX2<3>` 与 AVX2 热点）且净删代码最多的核心骨架，并将高风险的 `Sir`/`Lir` 全仓类型拆分独立为 **Phase 2c** 解耦推进。
> 2. **安全前置 — 先清零 Wimmer / `encode.rs` / `InlineAsmRendered` 四类底层雷区**：在向 Wimmer 开放 `xmm0..15` 与 `Vec256`/`Vec512` 之前，必须先修复 Wimmer 内部的 1/2-unit 溢出槽硬编码、RBP 向下偏移计算、`encode.rs` 隐式 `xmm0..2` clobber 以及旧线性扫描回退路径。
> 3. **100% 保留既有核心优势**：Turboshaft 双缓冲融合、On-the-fly 部分求值内联、Value-First Rust 语义、`AliasDomain`/`ValueFact`、RSP 固定帧、Route C 内存态 `kfrc-server` + `LAZY_LIBS` 极速编译（0.5×–0.75× LLVM）。

---

## 1. 问题诊断：实测证据与 5 处概念混淆

基于 `Shomvel/kimi-fast-rustc`（基线 `623d0d9` → `82b2a3a`）在 **AMD EPYC 9Y24 (Zen 4)** 上的 `SIGPROF` 与反汇编剖析，现状呈现出明显的两极分化：

- **编译速度与薄抽象标量代码已经领先或追平 LLVM**：
  - 51-crate `ripgrep 15.2.0` 整程序 Fat LTO（`cfg_fat_lazy`）编译耗时 **9.09s**（LLVM non-LTO `12.54s` 的 **0.725×**）；
  - Top-500 冷编译 8T 墙钟耗时 **0.751× LLVM**（447/500 更快）；
  - 7-crate 跨 crate 应用 `cfg_fat_lazy` 编译耗时 **0.77s**（LLVM non-LTO `1.53s` 的 **0.502×**），且 `xc_token_4mb` 追平 LLVM（**0.999×**）、`xc_perbyte_4mb` 反超 LLVM（**0.905×**）。
- **重度 Rust 抽象与手写 AVX2 热点仍受限于架构补丁叠加**：
  - `82b2a3a` 通过为 `LoopVecPlan` 叠补丁（Branch preheader、数组槽位、只读掩码）以及局部 `undef` SROA / 区间折叠 / 死溢出降级缓解了部分热点，但 `isel/{slots,simd,xmm}.rs` 已膨胀至 **4,323 行**（`slots.rs` 1,997 + `simd.rs` 1,464 + `xmm.rs` 862）；
  - 剖析中的典型差距（`aho_corasick::SlimAVX2<3>::find` 3.1×、`httparse::parse_headers_iter_uninit` 3.4×、`semver::parse::identifier` 3.3×、`regex_automata::hybrid::search::find_fwd_imp` 19% 栈槽写）全部指向 **5 处根源性的概念混淆**：

| # | 概念混淆点 | 当前代码库中的具体体现 | 导致的必然症状 |
| :-: | :--- | :--- | :--- |
| **1** | **值（Value）与存储（Storage）混淆** | [`ir.rs`](../../crates/kfrc-cfg-ir/src/ir.rs) 将 256/512-bit `Opcode::SimdWide` 定义为“读写栈槽的内存三地址指令 `[dst_addr, lhs_addr, rhs_addr]`”；Rust MIR 局部槽拖到 [`forward/mod.rs`](../../crates/kfrc-cfg-opt/src/forward/mod.rs) 末尾才事后 SROA | 中端（GVN/LICM/DCE/JumpThreading）与 Wimmer 对 AVX2 和未提升槽位失明；被迫在 `isel` 维护 4,323 行旁路补丁 |
| **2** | **三层 IR 语义塞进同一个 `Opcode` 枚举** | `Function` 同时混合 Rust 高级语义（`MakeVariant`/`Discriminant`/`Field`）、ABI 布局指令（`ExtractWord`/`PackWords`）和目标内存约定（`SimdWide`）；且 `MakeAggregate`/`BoundsCheck`/`HeapAlloc`/`HeapFree`/`Escape`/`Assume` 仍留到 `isel` 才降级 | `reduce.rs`（132 KB）、`scalar_ext.rs`（102 KB）、`cfg_simplify.rs`（86 KB）、`sroa.rs`（63 KB）与 `isel` 重复处理半降级语义 |
| **3** | **全程序符号图被拆成 ~15 个散装集合** | `s_irs`、`all_data`、`internal_symbols`、`rust_private_symbols`、`address_taken`、`root_symbols`、`opaque_pins`、`merged_data_objects`、`import_only_symbols`、`runtime_specs` 散落在 [`pipeline.rs`](../../crates/kfrc-cfg/src/pipeline.rs)、[`cross_crate.rs`](../../crates/kfrc-cfg/src/cross_crate.rs)、[`cfg_backend.rs`](../../crates/rustc_codegen_kfrc/src/cfg_backend.rs) | 每加一种引用（`Opcode::TlsAddr`、`MergeFunctions` `.Lkfrc_mdesc_*`），漏改 1 个集合就会在 51-crate 链接时爆 `undefined reference` |
| **4** | **单调规范化与代价启发式耦合** | [`forward/mod.rs`](../../crates/kfrc-cfg-opt/src/forward/mod.rs) 将“肯定变好的规范化（GVN/折叠/DCE）”与“十余个互相覆盖的内联阈值/布尔开关”耦合在同一个 1,600+ 行循环里 | 内联一个小函数撞到硬阈值悬崖停止外层内联；Fat LTO 内部化大量函数后需反复打补丁压制巨型 caller 撑爆 Zen 4 32 KB L1I |
| **5** | **指令选择（Isel）越权接管寄存器分配** | [`wimmer/reg.rs`](../../crates/kfrc-cfg-x64/src/wimmer/reg.rs) 与 6,741 行的 [`wimmer/regalloc.rs`](../../crates/kfrc-cfg-x64/src/wimmer/regalloc.rs) 已具备双 Bank 分配框架，但 [`wimmer/bridge.rs`](../../crates/kfrc-cfg-x64/src/wimmer/bridge.rs) 将所有虚拟寄存器写死为 `RegClass::Int` | `isel/{slots,simd,xmm}.rs` 手写物理 `u8` XMM/YMM 寄存器缓存（`LoopVecPlan`/`LoopXmmPlan`），一遇非常规 CFG 或数组偏移就频繁失效或需叠特判 |

---

## 2. 设计哲学：执行融合 ≠ 概念纠缠

> [!TIP]
> **核心原则（Execution Fusion ≠ Conceptual Tangling）**：
> 概念边界严格正交，**并不意味着退回到 LLVM 式 40 趟串行遍历**。V8 Turboshaft 早已证明：可以把**职责正交的 Reducer 组件**组合进**物理上一趟 RPO 双缓冲拷贝（`CopyingPhase`）** 中执行——既保持线性时间编译速度与缓存局部性，又彻底消除概念越权与补丁互殴。

```mermaid
flowchart TD
    PG["Concept 2: ProgramGraph (唯一全程序符号图 + GlobalSymId)"] --> E1["off / thin / fat / fat_lazy 统一图组装"]
    E1 --> S1["Stage 1: Early-SROA (0 槽函数 O(1) 跳过)"]
    S1 --> S2["Stage 2: Turboshaft Fused CopyingPhase (单趟 RPO 双缓冲)"]
    S2 --> S3["Stage 2.5: Post-Inline SROA (仅内联暴露新槽时触发)"]
    S3 --> L1["L1 Sir: 语义值 + 一等 Vec128/256/512 + AliasDomain + ValueFact"]
    L1 --> LP["Stage 3: LoopOpt (仅 HotLoop Tier: Rotate -> LICM -> BCE -> Unroll/AutoVec)"]
    LP --> LOW["唯一单向边界: lower_sir_to_lir (+ verify_lir)"]
    LOW --> L2["L2 Lir: 纯硬件 RegClass SSA (零 MakeVariant/Field/MakeAggregate/Heap/BoundsCheck 残留)"]
    L2 --> ISEL["纯 Isel (零物理寄存器缓存, 只产 VReg + RegClass, 保留单用 rhs_mem 融合)"]
    ISEL --> WIM["唯一分配器: Wimmer (Int + Float + Vec128/256/512 + InlineAsmRendered)"]
    WIM --> ENC["Post-RA: Peephole + BlockLayout + ShrinkWrap + x64 Encode"]
```

---

## 3. 五大正交一等概念模型

### 概念 1：`Value` vs `Place`（彻底分离不可变值与可变内存）

1. **`Value`（不可变 SSA 值，存在于虚拟寄存器组或高阶纯语义层）**：
   - `Scalar(Int 8|16|32|64 | Ptr)`
   - `Float(F32 | F64)`
   - **`Vec(128 | 256 | 512)` —— 升格为一等 SSA 值**：
     - 在 [`kfrc-body/src/types.rs`](../../crates/kfrc-body/src/types.rs) 中新增 `TypeShape::Simd { bits: u16 }`（128 / 256 / 512），同步更新 `rustc_codegen_kfrc` 类型翻译、`build.rs::can_be_pure_ssa` 与 `sroa.rs::single_reg_layout`（放开当前 `sa.size <= 16` 限制以支持 32B/64B `TypeShape::Simd`）；
     - **内存访存直接复用现有 `Opcode::Load` / `Opcode::Store`**（不另造 `VecLoad`/`VecStore`！）：因为 `Vec` 已携带 `TypeShape::Simd`，普通 `Load(ptr, off, alias) -> Vec` 与 `Store(ptr, val: Vec, off, alias)` 天然复用 `InstRec` 的 16B 布局，并让现有 `path_mem`、`sroa`、`licm_bce`、`memcpyopt`、`alias` 零重复代码自动支持向量转发、提升与外提；
     - 废弃内存三地址型 `Opcode::SimdWide`，统一为纯 SSA 向量操作码（严格维持 `size_of::<InstRec>() == 16`）：
       - `VecOp`：`aux = encode_simd_op(op)`（覆盖 128/256/512-bit，宽度由结果/操作数 `TypeShape::Simd` 携带）；二元 op 直接用 `a = lhs, b = rhs`（零 `extra` 分配），单元 op 用 `a = src, b = NONE`，**三元 op（如 `Sha256Rnds2(cdgh, abef, wk)`）走 `extra[a..a+b]`**；
       - `VecSplat`：`aux = elem_width`（8/16/32/64），`a = scalar`，结果类型为 `TypeShape::Simd { bits }`；
       - `VecBitmask`：`aux = lane_width`（8/16/32/64），`a = vec_src`，返回标量 `u32`/`u64`。
     - `Vec` 可直接进入 `BlockParam`、可被 `SROA` 从 `[__m256i; N]` 槽位提升、可被 `GVN` 去重（合并重复 `VecSplat(0x0f)`）、可被标准 `LICM` 外提（直接复用 `AliasDomain::Frozen`/`Unique`）。
   - `Aggregate / Enum / Slice`（仅存在于 L1 `Sir`）。
2. **`Place`（可变可寻址存储）**：
   - 仅在真正需要内存语义时存在（`StackSlot`、`Static`、`Heap`、`BorrowedPtr`），所有读写统一经由带 `AliasDomain`（`Local(slot)` / `Unique(param)` / `Frozen` / `ReadOnlyConst` / `Shared`）的 `Load` / `Store` / `CopyBytes`。
3. **双点 SROA 契约（`Early-SROA` + 按需 `Post-Inline SROA`）**：
   - **前置 `Early-SROA`**：在进入 `Turboshaft Fused CopyingPhase` 之前执行轻量提升（函数无 `StackSlot` 时 O(1) 跳过），为内联提前喂入干净的 SSA 实参（含未逃逸局部槽 `undef -> Const(0)` 与固定小数组 `[u8; 8]`、`[__m256i; 2]` 标量化）；
   - **保留按需 `Post-Inline SROA`**：大量局部槽（例如 `httparse` 的 `Option<(usize, &u8)>` 与 `regex_automata` 的 `Option<HalfMatch>`）恰恰是在内联将 `&mut` callee 展开进 caller 后才变为“未逃逸”的。融合趟末尾仅在 `stats.calls_inlined > 0 || newly_unescaped` 时触发 `Post-Inline SROA`，既不遗漏内联暴露的新槽，又不对零内联函数做重复扫描。

---

### 概念 2：`ProgramGraph`（全程序统一符号与数据图）

将分散在 4 个模块中的 ~15 个并行集合收敛为唯一事实源，并用 `GlobalSymId` 明确区分于函数内本地 [`ir::SymbolId`](../../crates/kfrc-cfg-ir/src/ir.rs)：

```rust
pub struct GlobalSymId(pub u32);

pub struct ProgramGraph {
    pub nodes: IndexMap<GlobalSymId, SymbolNode>,
    pub by_name: HashMap<String, GlobalSymId>,
    pub roots: BitSet<GlobalSymId>, // 外部入口 / #[no_mangle] / #[used] / InlineAsm / opaque_pins
}

pub struct SymbolNode {
    pub visibility: Visibility, // Private | LinkOnce | Exported | External
    pub origin: Origin,         // Defined | ImportedReadOnly | Synthesized
    pub addr_taken: bool,       // 唯一地址敏感标记（vtable / MergeFunctions / InlineAsm / 数据重定位）
    pub kind: SymbolKind,       // Func(Sir) | Data(DataObject) | Runtime(RuntimeRoutineSpec) | Extern
}
```

- **唯一边遍历函数**：`ProgramGraph::outgoing_refs(id)` 统一覆盖所有指令引用（`Call`、`SymbolAddr`、`TlsAddr`、`Const::SymbolAddress`、`InlineAsm`）以及所有 `DataObject.relocations`。
- **支持 Pass 运行期动态合成符号的增量注册**：`switch_lut`（生成 `.Lkfrc_lut_*`）与 `merge_parameterized_functions`（生成 `.Lkfrc_mdesc_*` 并重写调用目标）发生在图组装之后，必须经由显式增量 API（`graph.add_synthesized_data(...)` / `graph.apply_merge_group(...)`）登记进同一张图，并在代码发射前再次运行 `verify_program_graph`。
- **统一跨 crate 模式**：`off`、`thin`、`fat`、`fat_lazy` 的唯一区别仅在于主优化管线前如何组装 `ProgramGraph`：
  - `off`：仅包含当前 crate 的 `Defined` 节点；
  - `thin`：当前 crate ∪ 上游小函数子图（主函数标 `ImportedReadOnly`，附带只读 `.rodata` DAG 与受限小 `Private` 辅助副本）；
  - `fat` / `fat_lazy`：`reachable_closure(roots, local ∪ all static deps)` → 确定性 `LinkOnce` 去重 → 非 `roots` 的 Rust 私有节点降为 `Private`（`fat_lazy` 仅对上游 rlib 延迟原生发射）。
- **模块级变换全部成为纯图算法**：`GlobalDCE`、`Safe ICF`、`MergeFunctions` 描述符保护、`.rodata` 活收割、`freeze_unwritten_statics` 共用同一份 `outgoing_refs`，从结构上根治符号或重定位漏追踪。

---

### 概念 3：强制隔离的三层 IR（`Sir` → `Lir` → `x64::Mir`）

三层 IR 职责严格单向降级，先在现有 `IrStage` + `verify_lir` 上补齐全部遗留 S-IR op 降级，再落地编译期类型隔离（**`IrFunction<Op>` 泛型拆分 vs 零开销 Newtype `SirFunction(Function)`/`LirFunction(Function)`**：鉴于当前全仓有 48 个文件依赖 `Function`，跨层公用的 `DomTree`/`dump`/`verify`/`eval`/`ShapeKey`/`cfg_simplify`/`merge_parameterized_functions` 需评估单态化编译开销——优先保证单向降级门 `lower_sir_to_lir(SirFunction) -> LirFunction` 编译期不可绕过，且不引发编译耗时回退）。

| 层级 | 允许的核心操作码 | 禁止残留（由 `verify_lir` + 类型门卡死） | 职责边界 |
| :--- | :--- | :--- | :--- |
| **L1 `Sir`** | 标量/浮点 + **`Load`/`Store`(含 `Vec`) + `VecOp`/`VecSplat`/`VecBitmask`** + `MakeAggregate`/`Field`/`UpdateField`/`MakeVariant`/`Discriminant`/`VariantPayload`/`MakeSlice`/`SlicePtr`/`SliceLen`/`BoundsCheck`/`Assume`/`Escape`/`HeapAlloc`/`HeapFree`/`CheckedBinOp` | `ExtractWord`、`PackWords`、旧内存三地址 `SimdWide`、任何物理寄存器 | `Early-SROA`、`Turboshaft Fused Pass`、`Post-Inline SROA`、`LoopOpt`（Rotate/LICM/BCE/Unroll/AutoVec）、`Perceus`、`switch_lut`、`fsched`、`freeze_unwritten_statics` |
| **L2 `Lir`** | 标量/浮点 + **`Load`/`Store`(含 `Vec`) + `VecOp`/`VecSplat`/`VecBitmask`** + `CopyBytes`/`SlotAddr`/`FieldAddr`/`IndexAddr`/`Call`/`CallIndirect`/`InlineAsm`/`ExtractWord`/`PackWords` + **`CheckedBinOp`**（保留以直选硬件 `AluOverflow`） | `MakeAggregate`、`MakeVariant`、`Field`、`UpdateField`、`Discriminant`、`VariantPayload`、`MakeSlice`、`SlicePtr`、`SliceLen`、`HeapAlloc`、`HeapFree`、`BoundsCheck`、`Assume`、`Escape`（全部在 `abi.rs::lower_sir_to_lir` 完成降级！） | `cleanup_layout_cfg`、`ShapeKey`、`merge_parameterized_functions`、`isel`（零高阶语义分支） |
| **L3 `x64::Mir`** | 所有指令操作带 `RegClass` 的 `VReg`（加少量 ABI 固定物理寄存器） | `isel` 内部任何物理 `u8` 寄存器缓存、LRU 驱逐、`LoopVecPlan`/`LoopXmmPlan` | 唯一分配器 **`Wimmer(Int + Float + Vec128/256/512 + InlineAsmRendered)`** → `Peephole` → `BlockLayout` → `ShrinkWrap` → `Encode` |

> [!NOTE]
> **与现状的 7 个操作码差异说明**：当前 [`abi.rs`](../../crates/kfrc-cfg-ir/src/abi.rs) 尚未降级 `MakeAggregate`、`BoundsCheck`、`HeapAlloc`、`HeapFree`、`Escape`、`Assume`（目前拖到 [`isel/inst.rs`](../../crates/kfrc-cfg-x64/src/isel/inst.rs) 才处理）。Phase 2c 将前 6 个全部收口到 `lower_sir_to_lir`（`HeapAlloc -> Call(__rust_alloc)`、`HeapFree -> Call(__rust_dealloc)`、`BoundsCheck -> Branch + Trap`、`MakeAggregate -> PackWords/Copy/Slot`、`Escape`/`Assume` 擦除），同时**有意保留 `CheckedBinOp` 在 L2 `Lir`** 以继续直选硬件单指令 `MInst::AluOverflow`。

---

### 概念 4：三类正交 Pass 桶 + Turboshaft 融合执行

将所有中端逻辑按数学性质归入 3 个正交桶，职责绝不混写：

1. **`Canonicalize`（单调规范化，零启发式，永远有益）**：
   - 双点 SROA / Mem2Reg（`Early-SROA` + 按需 `Post-Inline SROA`，含 `undef -> 0` + 固定小数组标量化）
   - `InstSimplify`（常量/代数/语义折叠、`Dead-Overflow Downgrade`、`DemandedBits`）
   - `CfgSimplify`（空块穿透、Variant 穿透、无符号区间折叠 `(x - lo) <= (hi - lo)`、不可达臂剪枝）
   - `Scoped GVN + Alias MemCache`（支配树作用域 + 多前驱交集继承）
   - `Constant-Trip Tiny Loop Full Unroll`（在 `pre_opt_fast` 阶段把 ≤8 次固定循环直接展开折叠成无循环纯标量指令）
2. **`AnalysisCache`（只读分析，按维度脏纪元缓存）**：
   - `CfgAnalysis`（`DomTree`、`Preds`、`LoopForest`——单轮内共享复用，不再重建 4–5 次）
   - `AliasAnalysis`（`EscapeState` + `AliasDomain`）
   - `FactLattice`（`Const` / `UnsignedRange` / `KnownBits` / `KnownVariant`）
   - `CallGraph`（`FunctionSummary`、调用计数、SCC 拓扑）
3. **`Cost-Guided Transforms`（全编译器仅 3 处做体积/速度权衡，独立成模块）**：
   - **`InlinePolicy`（硬安全护栏 + 单一连续代价模型）**：
     - **硬护栏（置于代价模型之前，不可被数值覆盖）**：`#[inline(never)]`/`#[cold]` 禁止内联；`are_target_features_compatible` 子集安全边界；递归自调用保护；带 `#[target_feature]` 的 `#[inline(always)]` SIMD helper 强制放行。
     - **连续代价模型（替代十余个互相覆盖的布尔开关）**：
       $$\text{benefit} = \text{call\_overhead} + \text{const\_sroa\_discount} + \text{loop\_bonus} + \text{sole\_bonus}$$
       $$\text{cost} = \text{residual\_hot\_cost} \times \text{l1i\_penalty}(\text{live\_out\_insts}) + \text{cold\_penalty}$$
       其中 `live_out_insts` 必须取融合趟当前输出 `out` 的**实时活指令数**（而非输入 `input` 的静态值），使 `l1i_penalty` 在 `live_out_insts > 300` 后平滑抬升，既消除硬阈值悬崖，又防止单个 caller 连续吸收多个 callee 撑爆 L1I。
   - **`LoopOptimizer`**：`Rotate → LICM → BCE → Unroll / AutoVec`（因 `Vec*` 已是一等 SSA 且复用 `Load`/`Store`，标准 LICM 自动覆盖 AVX2 常量广播与只读掩码）。
   - **`CodegenOptimizer`**：`Wimmer(all RegClasses) → Peephole → BlockLayout → ShrinkWrap`。

---

### 概念 5：Verifier 阶段契约与四象限质量门禁

1. **阶段契约 Verifier**：
   - `verify_sir`：校验 SSA 支配、类型一致性、无 L2 专用操作码；
   - `verify_lir`：校验所有活 SSA 值属于有效 `RegClass`、零 L1 专属高阶语义操作码残留；
   - `verify_program_graph`：校验所有活节点（含 Pass 合成的 `.Lkfrc_lut_*` / `.Lkfrc_mdesc_*`）与 `DataObject` 的 `outgoing_refs` 封闭且合法。
2. **四象限自动化回归门禁**（每次重构前后一键对比编译耗时、`.text` 体积、Zen 4 `-j1` 耗时与关键函数机器码健康度）：
   - **象限 1（纯标量跨 crate）**：`xc_perbyte_4mb`、`xc_token_4mb`
   - **象限 2（Rust 迭代器 + 解析器抽象）**：`semver_http_200k`（监控 `parse_headers_iter_uninit` 循环栈访问数、`semver::parse::identifier` 字节加载数）
   - **象限 3（手写 AVX2 SIMD）**：`ripgrep` `regex_altern`（监控 `SlimAVX2<3>::find` 循环内 `vmovdqu` 次数）
   - **象限 4（巨型状态机 + 整程序 Fat LTO）**：51-crate `ripgrep 15.2.0`（编译耗时、`sum_be`、`.text` 体积、`hybrid::find_fwd_imp` 指令数与栈帧）

---

## 4. 现有优秀特性 100% 保留与增强对照

| 现有王牌特性 | 保留方式 | 重构后获得的额外增益 |
| :--- | :--- | :--- |
| **Turboshaft 双缓冲融合前向趟** | 完整保留为单趟 RPO `CopyingPhase` 执行引擎 | 双点 SROA 使其不再在栈槽上盲跑；复用 `DomTree` 速度更快 |
| **On-the-fly 部分求值内联** | 保留在融合趟内，边内联边剪枝，不分配死块 | `Early-SROA` 暴露更多 `KnownVariant`/`Const` 实参，折叠率更高 |
| **Value-First Rust 语义与 `ValueFact`** | 完整保留为 L1 `Sir` 核心表示与只读 `FactLattice` | L1/L2 彻底分离，不再与半降级指令互相污染 |
| **Rust 借用别名域 `AliasDomain`** | 保留为 `Place` 唯一内存抽象 | **复用 `Load`/`Store` 直接赋能 128/256/512-bit SIMD LICM 与转发** |
| **Beyond-O3 语义优化**（BCE/Perceus/AutoVec/Dual-Channel/Safe ICF） | 全部保留，各自归位 L1 `Sir` 或 `ProgramGraph` | `ProgramGraph` 统一闭包根治 Safe ICF / MergeFunctions 误删风险 |
| **极致编译速度底座**（16B `InstRec`、3-Tier、RSP 固定帧、Route C `kfrc-server` + `LAZY_LIBS`） | 100% 保留 | 删除 `isel` ~3,500 行手工向量规划扫描，后端编译耗时进一步下降 |

---

## 5. 执行路线图与 Phase 2 解耦落地蓝图

将原 Phase 2 解耦为 **2a（Wimmer 底座修雷）→ 2b（一等 SSA `Vec*` + 删 `isel` 手工缓存，先宽向量再浮点/128-bit）→ 2c（`Sir`/`Lir` 边界收口与编译期隔离）**，确保每一步都有独立、可验证、可回滚的清晰验收门禁：

```mermaid
flowchart LR
    P2A["Step 1: Phase 2a — Wimmer 4 处多宽槽位修复 + encode 去隐式 clobber + InlineAsm 合流"] --> P2B["Step 2: Phase 2b — TypeShape::Simd + 一等 SSA Vec* + 净删 ~3,500 行 isel"]
    P2B --> P2C["Step 3: Phase 2c — abi.rs 补齐 6 op 降级 + Sir/Lir 隔离边界"]
    P2C --> P3["Step 4: Phase 3 — 双点 SROA + Tiny Loop Full Unroll"]
    P3 --> P1["Step 5: Phase 1 — ProgramGraph + GlobalSymId + 增量合成符号"]
    P1 --> P4["Step 6: Phase 4 — 护栏+连续 InlinePolicy + 四象限门禁"]
```

---

### Step 1 — Phase 2a：Wimmer 多宽向量基础设施与后端去雷（前置零风险底座）

本阶段**不改动 IR 语义**，专攻所有会在开放 `xmm0..15` 与 `Vec256`/`Vec512` 后引发静默内存损坏的底层隐患：

1. **修复 `wimmer/regalloc.rs` 3 处 1/2-unit 硬编码**：
   - **`RegClass` 扩展**（[`wimmer/reg.rs`](../../crates/kfrc-cfg-x64/src/wimmer/reg.rs)）：
     ```rust
     pub enum RegClass {
         Int = 0,    // slot_units = 1 (8B),  bank = 0
         Float = 1,  // slot_units = 1 (8B),  bank = 1
         Vec128 = 2, // slot_units = 2 (16B), bank = 1
         Vec256 = 3, // slot_units = 4 (32B), bank = 1
         Vec512 = 4, // slot_units = 8 (64B), bank = 1
     }
     ```
     以 `is_vector()` 替代 [`wimmer/regalloc.rs`](../../crates/kfrc-cfg-x64/src/wimmer/regalloc.rs) 中全部 `== RegClass::Vector` 判断；`new_slot` 支持 `{1, 2, 4, 8}` 单位分配（向量按 16B / 2-unit 对齐）。
   - **修复 `color_spill_slots`（[`regalloc.rs:1190-1252`](../../crates/kfrc-cfg-x64/src/wimmer/regalloc.rs#L1190-L1252)）**：当前 `let wide = |c| width[cells[c]] == 2;` 和 `used: [u32; 2]` 会把 `width == 4/8` 的 `Vec256`/`Vec512` 槽错误归类为 1-unit（8B）槽！必须泛化为按 4 个宽度桶 `{1, 2, 4, 8}` 独立着色与顺序排布，确保每个槽占用完整 `slot_units` 空间。
   - **修复 `pair_slots`（[`regalloc.rs:4842-4935`](../../crates/kfrc-cfg-x64/src/wimmer/regalloc.rs#L4842-L4935)）**：将第 4905 行 `for u in [s, s + 1]` 改为保护完整区间 `s..s + units`，防止 8B 标量槽重排踩入 `Vec256`/`Vec512` 的高半槽位。
   - **修复 `vector_scratch_slot`（[`regalloc.rs:5737-5749`](../../crates/kfrc-cfg-x64/src/wimmer/regalloc.rs#L5737-L5749)）**：按本函数中触发 `Loc::Scratch` 的**最大向量类**（`Vec512 > Vec256 > Vec128`）分配环拷贝暂存槽，禁止往 16B 槽写 32B/64B。
2. **修复 `wimmer/bridge.rs` 溢出偏移、Bank 1 Scratch 与 `Remat` 路由**：
   - **修复 RBP 向下偏移方向（[`bridge.rs:1827-1833`](../../crates/kfrc-cfg-x64/src/wimmer/bridge.rs#L1827-L1833)）**：
     - `use_rsp_frame`（向上生长 `[rsp + 0 ..]`）：`disp = (slot * 8) as i32`；
     - `!use_rsp_frame`（向下生长 `[rbp - spill_base ..]`）：必须为 `disp = -((spill_base + (slot + class.slot_units()) * 8) as i32)`（避免 32B/64B 溢出写入向上踩穿更低槽位或保存的 `%rbp`！），且 `!spill_first` 时 `spill_base` 16B 对齐。
   - **按 `e.class.bank()` 区分 `Loc::Scratch` 与 `Remat -> Stack`**：
     - Bank 0（`Int`）继续走 `PReg::R11` + `emergency_disp`；
     - Bank 1（`Float`/`Vec*`）的 `Loc::Scratch` 统一走 Bank 1 栈暂存槽（或 `Float` 并入 `vector_scratch_slot` 改写，避免 `Float` 环拷贝误落到 GPR `R11`）；`RematKind::VecZero(RegClass)` 目标为 `Loc::Stack` 时直接向目标栈槽写零或经向量暂存完成，绝不经 `R11`。
   - **扩展 `mir::PReg` / `XmmReg` 与下游审计**：消除 [`mir.rs`](../../crates/kfrc-cfg-x64/src/mir.rs) 中 `PReg::from_u8` 的 `v & 15` 截断，明确分离 GPR（`0..16`）与 XMM/YMM/ZMM（`16..32`），审计 [`peephole.rs`](../../crates/kfrc-cfg-x64/src/regalloc/peephole.rs)（`reg_imm: [Option<i64>; 16]`、`(0u8..16)`）、[`post_cfg.rs`](../../crates/kfrc-cfg-x64/src/regalloc/post_cfg.rs) 与 [`shrink_wrap.rs`](../../crates/kfrc-cfg-x64/src/shrink_wrap.rs)。
3. **清零 `encode.rs` 隐式 `xmm0`/`xmm1`/`xmm2` 暂存 clobber**：
   - 改造 `emit_simd128_xmm`（[`encode.rs:2154-2229`](../../crates/kfrc-cfg-x64/src/encode.rs#L2154-L2229)：`CmpEq64`/`CmpLtS*`/`CmpGtU*`/`CmpLtU*`/`MinS8`/`MaxS8`/`Bitmask16`）、`emit_simd_wide_xmm`（[`encode.rs:2556-2573`](../../crates/kfrc-cfg-x64/src/encode.rs#L2556-L2573)：`CmpGtU8`/`CmpLtU8`）、`emit_float_cast_xmm`（[`encode.rs:1966-2062`](../../crates/kfrc-cfg-x64/src/encode.rs#L1966-L2062)）与 `emit_float_unary_xmm`（[`encode.rs:2072-2115`](../../crates/kfrc-cfg-x64/src/encode.rs#L2072-L2115)），改为在 `isel` 拆分基础指令或给 MIR 指令增加显式 `EarlyDef` 临时 `VReg`，彻底杜绝隐式踩踏 `xmm0..2`。
4. **Wimmer 合流 `InlineAsmRendered`**：
   - 补齐 [`bridge.rs:1522-1528`](../../crates/kfrc-cfg-x64/src/wimmer/bridge.rs#L1522-L1528) 对 `MInst::InlineAsmRendered(_)`（含 XMM 输入/输出/clobber 集）的支持，彻底消除回退到旧线性扫描分配器的路径。
5. **Phase 2a 验收**：新增覆盖 `Int + Float + Vec128 + Vec256 + Vec512` 混合压力、多宽度槽位着色、环拷贝与 RBP/RSP 双帧布局的 Wimmer 随机测试，全量 `cargo test` 100% 通过。

---

### Step 2 — Phase 2b：一等 SSA `Vec*` + 接通 Wimmer Bank 1 + 净删 ~3,500 行 `isel`

在 Phase 2a 稳固之后，分两小步渐进切换，控制验证面：

#### Sub-step 2b-1：256/512-bit 一等 SSA `Vec*` + 删除 `LoopVecPlan`（~2,600 行净删，立即兑现 `SlimAVX2<3>` 收益）
1. 在 `kfrc-body` 新增 `TypeShape::Simd { bits }`，在 `kfrc-cfg-ir` 废弃 `Opcode::SimdWide`，引入 `VecOp`/`VecSplat`/`VecBitmask` 并复用 `Load`/`Store` 读写向量。
2. `build.rs` 直接把 `_mm256_*` / `_mm512_*` 构造为纯 SSA 向量值；`sroa.rs` 支持 32B/64B `TypeShape::Simd` 槽位与 `[__m256i; N]` 提升；`VecOp`/`VecSplat`/`VecBitmask` 标为 `is_pure_for_gvn() = true`，自动获得标准 GVN 与标准 LICM。
3. 将 `LoadVecWide`、`StoreVecWide`、`MovVecWide`、`BroadcastVec256`、`SimdWideXmm` 虚拟化为 `VReg`（保留单次使用 `Load(Vec) -> VecOp` 的 `rhs_mem` reg-mem 融合），接入 Wimmer Bank 1（`Edit` 对 `Vec256` 发 `vmovdqa`/`vmovdqu`，对 `Vec512` 发 `vmovdqa64`/`vmovdqu64`，并确保这些 `Edit` 触发 `encode.rs` 的 `uses_wide_vec` 以发射 `vzeroupper` 及 VEX 128-bit 编码）。
4. **整体删除**：`LoopVecPlan`、[`isel/slots.rs`](../../crates/kfrc-cfg-x64/src/isel/slots.rs) 中全部宽向量钉扎规划（~1,400 行）、[`isel/simd.rs`](../../crates/kfrc-cfg-x64/src/isel/simd.rs) 中 `vec_slots` LRU 缓存与 `flush_*`（~1,000 行）、[`isel/block.rs`](../../crates/kfrc-cfg-x64/src/isel/block.rs) 中 `detour` 重载跳板（~200 行）。

#### Sub-step 2b-2：`Float` + `Simd128` 迁入 Wimmer Bank 1 + 删除 `isel/xmm.rs`（862 行净删）
1. 虚拟化 `Simd128Xmm`、`LoadXmm128`、`StoreXmm128`、`MovXmm`、`FloatBinOpXmm`、`FloatCmpXmm`、`FloatCastXmm`、`FloatUnaryXmm`（处理 `Sha256Rnds2` 的 `xmm0` 固定操作数约束，以及 SysV `xmm0..7` 浮点/128-bit 参数与返回值、`ScalarPair`/`Cast` 浮点 lane）。
2. **整体删除**：`LoopXmmPlan` 与 [`isel/xmm.rs`](../../crates/kfrc-cfg-x64/src/isel/xmm.rs)（862 行）。

#### Phase 2b 验收门禁
1. `KFRC_VERIFY=1 KFRC_VERIFY_EACH_PASS=1 cargo test` 全量通过；
2. `ripgrep 15.2.0` 51-crate 全 5 组变体（`llvm`/`cfg_off`/`cfg_thin`/`cfg_fat`/`cfg_fat_lazy`）Zen 4 位精确通过：
   - **`SlimAVX2<3>::find`**：主循环内 `vmovdqu` 内存/栈访问降至 **≤ 1 次**（仅读输入流），热点采样逼近 **~1.1× LLVM**；
   - **`regex_altern` (`-j1`)**：显著收窄至 **~17–19ms**；
3. 7-crate `xc_app` 4/4 与 22-crate 运行时套组位精确通过，编译速度持平或更快。

---

### Step 3 — Phase 2c：`Sir`/`Lir` 边界收口与编译期隔离

1. 在 [`abi.rs`](../../crates/kfrc-cfg-ir/src/abi.rs) 补齐遗留 6 个 S-IR 操作码降级（`MakeAggregate`、`BoundsCheck`、`HeapAlloc`、`HeapFree`、`Escape`、`Assume`；保留 `CheckedBinOp` 在 L-IR）；
2. 启用严格 `verify_lir`，确保 `isel` 中彻底删除所有高阶语义分支；
3. 落地编译期单向边界 `lower_sir_to_lir(SirFunction) -> LirFunction`（在编译耗时无回退前提下选择 `IrFunction<Op: IrOpcode>` 或零开销 Newtype 封装）。

---

### 后续阶段总览（Phase 2 完成后依次推进）

| 顺序 | 阶段 | 核心交付物 | 预期目标 |
| :-: | :--- | :--- | :--- |
| **Step 4** | **Phase 3** | 双点 SROA（前置轻量 `Early-SROA` + 按需 `Post-Inline SROA`，含 `[u8; 8]` 标量化）+ `pre_opt_fast` ≤8 次常量循环完全展开 | `semver_http_200k` 1.83× → **~1.15×–1.25× LLVM**；`hybrid::find_fwd_imp` 消除热循环栈读写 |
| **Step 5** | **Phase 1** | 引入 `ProgramGraph`（`GlobalSymId`）与唯一 `outgoing_refs` 闭包 + Pass 合成符号增量注册 API，收敛 ~15 个散装符号集合 | 结构性根治跨 crate / `MergeFunctions` / `switch_lut` / `TlsAddr` 符号漏追踪 |
| **Step 6** | **Phase 4** | 硬护栏 + 实时 `live_out_insts` 连续代价模型 `InlinePolicy` + 四象限 Zen 4 自动化回归门禁 | 51-crate `ripgrep` `-j1` 迈向 **~1.15× LLVM**，同时保持 **~0.65× LLVM** 编译耗时 |
