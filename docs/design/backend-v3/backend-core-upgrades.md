# 核心后端升级：中端 Reducer Stack + CHA/IPSCCP、Pillar 5 + SCEV/VPlan 向量化、逆序 ISel、Wimmer `TiedDef`/IPRA 与热冷拆段

> 返回总览：[Backend v3 架构总览](README.md) · 前置文档：[`Shomvel/rustc` Co-Design 接线协议](rustc-codesign.md) · [物理三层后端管线](tiered-pipeline.md) · [MIR 语义堆消除与 PEA](mir-heap-pea.md)

本文档聚焦 `kfrc-cfg` 后端在 **Tier 1 / Tier 2 运行性能**、**机器码密度** 与 **编译期吞吐** 三个维度上的五项核心内核升级，并与 `Shomvel/rustc` 的 **Pillar 2（内部 ABI/IPRA）、Pillar 5（`SemanticOpsStore`）、Pillar 6（`nounwind`）、Pillar 7（`ClosedChaTable`）** 精确配合，同时保持对 Stock `rustc` 的零破坏回退、零外部依赖与 `#![forbid(unsafe_code)]`。

---

## 1. 中端架构深化：静态 3-Phase Reducer Stack + Pillar 7 CHA + 全图 IPSCCP

### 1.1 当前实现痛点

当前 `kfrc-cfg-opt`（[crates/kfrc-cfg-opt/src/lib.rs](../../../crates/kfrc-cfg-opt/src/lib.rs)）的优化主干存在三处结构摩擦：

1. **巨型融合单 pass**：[forward/reduce.rs](../../../crates/kfrc-cfg-opt/src/forward/reduce.rs) 将常量折叠、代数化简、GVN/CSE、局部内存转发、SROA 投影、边界折叠揉在单一 ~2800 行状态机中，难以按 `CompileTier` 静态裁剪。
2. **外挂独立扫描 pass**：[reducers/](../../../crates/kfrc-cfg-opt/src/reducers/mod.rs)（`smallcopy`、`slice_cmp`、`switch_lut`、`tagsplit`）、[loops/heap_opt.rs](../../../crates/kfrc-cfg-opt/src/loops/heap_opt.rs)、[idioms.rs](../../../crates/kfrc-cfg-opt/src/idioms.rs) 各自全量扫描 IR，甚至调用 `rewrite_val_everywhere` 做 O(N) 线性替换，导致内存带宽放大与 phase ordering 问题。
3. **跨函数传播与去虚化割裂**：[module_opt/ipcp.rs](../../../crates/kfrc-cfg-opt/src/module_opt/ipcp.rs) 目前仅传 `ArgFact::{Const, Sym}`，尚未接入 `Shomvel/rustc` Pillar 7 `ClosedChaTable` 与 `ProgramGraph` 紧凑值域格。

### 1.2 静态组合 `CopyingPhase`（借鉴 V8 Turboshaft `ReducerStack`）

将中端主干收口为 **3 个固定 `CopyingPhase`**（零虚调用、单态化编译期组合、单遍旧→新双缓冲复制，彻底消灭 `rewrite_val_everywhere`）：

```rust
// crates/kfrc-cfg-opt/src/phase.rs（目标设计）
pub trait Reducer {
    fn reduce_inst(&mut self, ctx: &mut CopyCtx<'_>, rec: InstRec, v: ValueId) -> ReduceAction;
    fn reduce_term(&mut self, ctx: &mut CopyCtx<'_>, term: Terminator, blk: BlockId) -> TermAction;
}

/// 静态链式组合：编译器内联全部调用，0 vtable，0 额外堆分配
pub struct Stack<Head: Reducer, Tail: Reducer> { pub head: Head, pub tail: Tail }
```

| Phase | 运行层级 | 组合的 Reducer 栈（从外到内） | 消除的独立扫描 pass |
| :--- | :--- | :--- | :--- |
| **Phase 1：Semantic Early** | Tier 1 Lite / Tier 2 Full | `PartialEscapeReducer`（两阶段/Loop Re-walk）→ `SroaProjReducer` → `PathMemReducer` → `BranchCondReducer` → `TagSplitReducer` | `sroa.rs`、`path_mem.rs`、`heap_opt.rs`（部分）、`tagsplit.rs` |
| **Phase 2：Loop & Vector** | 仅 Tier 2 | `Pillar5AndScevBceLsrPass` → `VPlanLoopVecPass` → `LoopPerceusPass` → `SlpReducer` | `loops/licm_bce.rs` 碎片判断、`loops/autovec.rs` 硬编码模板 |
| **Phase 3：Late Lower & Cleanup** | Tier 1 / Tier 2 | `AbiLowerReducer` → `GvnAlgebraReducer` → `SmallCopySliceCmpReducer` → `SwitchLutReducer` → `DeadCodeElim` | `lowering/abi_lower.rs`、`reducers/{smallcopy,slice_cmp,switch_lut}.rs`、`forward/cfg_simplify.rs` |

### 1.3 Pillar 7 `ClosedChaTable` + 全图轻量 IPSCCP 明确分工

1. **前端 Pillar 7 `ClosedChaTable`（优先静态/投机去虚化）**：
   - `Shomvel/rustc` 在 `coherence_checking` 后直接发布 `ClosedChaTable`（`Uninhabited` / `SingleImpl` / `SmallImplSet(2..=3)` / `Open`）：
     - `SingleImpl` 直接在 `devirt.rs` 将 `&dyn Trait` 的 `CallIndirect` 静态降级为 `CallDirect` 并馈入内联与 PEA；
     - `SmallImplSet` 在 Tier 2 热循环发射轻量 vtable 指针比对守卫 + 内联快路径。
2. **`ProgramGraph` 全图轻量 IPSCCP（数据流常量/范围/vtable 补位）**：
   - 将 [module_opt/ipcp.rs](../../../crates/kfrc-cfg-opt/src/module_opt/ipcp.rs) 升级为运行在 [ProgramGraph](../../../crates/kfrc-cfg/src/program/graph.rs) 上的紧凑 64-bit 格传播：
     ```rust
     pub enum IpLattice {
         Top,
         Const(u64),                   // enum tag、chunks_exact 步长、固定容量
         Sym { sym: SymId, off: i64 }, // 静态符号 / 只读表 / Stock rustc 轨道的唯一 vtable 兜底
         Range { min: i64, max: i64, non_null: bool, align_log2: u8 },
         Bottom,
     }
     ```
   - 重点解锁：常量切片步长与对齐透传（直达 VPlan）、`Option`/`Result` 恒 `Ok`/`Some` 标签折叠、以及在 Stock `rustc` 轨道（无 Pillar 7）下兜底完成闭世界 vtable 去虚化。

---

## 2. Tier 2 循环核心：Pillar 5 直通 + 轻量 SCEV + VPlan 向量化 + `.init_array` CPUID 多版本

### 2.1 Pillar 5 `SemanticOpsStore` 黄金语义前置 + 轻量 SCEV 兜底

为了避免在后端重复做沉重的循环反推分析，将循环边界与归纳变量分析拆为**两层互补结构**：

1. **第一层：`Shomvel/rustc` Pillar 5 黄金事实直通（覆盖 ~80% 惯用 Rust 切片循环）**：
   - `ProvenInBoundsHint(bb_idx, index_local, len_local)`：在 `rustc_codegen_kfrc/src/convert/` 阶段直接省略 `Opcode::BoundsCheck` 及其冷 panic 块发射（连中端都不必看到冗余边界检查）；
   - `SemanticOpRecord(kind, bb_idx, base_local, len_local, step_bytes)`：直接把 `CountedSliceLoop`、`ChunksExactLoop`、`WindowsLoop`、`SliceIterLoop`、`SliceCopyFromSlice`、`SliceEqCmp` 标注挂到循环元数据，免去模式反推直通 VPlan。
2. **第二层：轻量仿射 SCEV 引擎（`loops/scev.rs`，~600–800 行，O(loop_size)）**：
   - 作为 Stock `rustc` 轨道与手写指针/复杂偏移循环的统一底座：
     ```rust
     pub enum ScevExpr {
         Const(i64),
         Unknown(ValueId),
         Add(ScevId, ScevId),
         Mul(ScevId, ScevId),
         AddRec { loop_id: LoopId, start: ScevId, step: ScevId }, // {start, +, step}_L
         ZeroExt(ScevId, u8),
         SignExt(ScevId, u8),
     }
     ```
   - 统一支撑：通用 BCE（倒序循环、`i + k` 偏移、切片子区间）、LSR（配合 x86-64 SIB 减少循环内指针寄存器）、精确内存依赖距离分析（结合 1B `AliasDomain` 证明 `NoDep`）、以及精确 Trip Count（`BTC`）。

### 2.2 VPlan 风格通用循环向量化 + SLP 统一底座

以 `loops/vplan.rs` 替代碎片化手工 `autovec.rs`：

```mermaid
flowchart LR
    L["Tier 2 内层最热循环 (Pillar 5 SemanticOp 或 SCEV AddRec)"] --> LEG["1. Legality: 单入口/单回边 + 连续/跨步访存 + 1B AliasDomain 零别名证明"]
    LEG --> PLAN["2. VPlan Cost Model: 比较标量 vs VF=4/8/16/32 的 µop 与吞吐代价"]
    PLAN -->|"收益 > 1.25x"| GEN["3. 代码生成: 发射一等 Vec128/Vec256/Vec512 主循环 + 标量 Epilogue"]
    PLAN -->|"收益不足"| SLP["回退块级 SLP 向量化 (slp.rs)"]
```

- 直接复用 `cfg-v2` 已有的一等 SSA `VecLoad`/`VecStore`/`VecBinOp`/`VecReduce`；
- 支持 map、整型归约（及允许重排的浮点归约）、无副作用短分支 `if-conversion`（`VecSelect`）、跨步 2/4 交错访存；
- 借助 Rust `&mut`/`&`（`AliasDomain::Unique` / `Frozen`）排他性，绝大多数场景**零运行时指针重叠检查（no runtime alias check）**，既省 `.text` 又省小切片入口延迟。

### 2.3 Hot 循环 CPUID 自动多版本派发（含链接与 `.init_array` 完整契约）

这是 `kfrc` 在数据密集负载上突破默认 `x86-64`（SSE2 128-bit）天花板、反超 LLVM 默认 `-O3` 的关键杠杆：

- **触发门槛**：仅对 Tier 2 中 `BTC >= 64`（或未知大循环）且 VPlan 评估 256/512-bit 净收益 `>= 1.5×` 的极少数热循环（`< 2%` 循环数，`.text` 增量 `< 1%`）触发；若用户显式传 `-C target-cpu=native`，编译期静态折叠为单一最优版本。
- **跨 Crate 链接与运行时初始化契约**：
  1. **去重符号定义**：由 `kfrc-cfg-x64`（或 `allocator.rs` 同级 shim）在 `.bss` 发射全局标志 `__kfrc_cpu_caps: u8`（位定义：`bit0=INITIALIZED, bit1=AVX2+BMI2, bit2=AVX512F+BW+VL`），使用 `SymbolBinding::Weak { hidden: true }` 确保多 crate 静态链接时自动折叠为唯一实例；
  2. **启动期单次初始化**：发射极小 `.init_array` 构造器 `__kfrc_init_cpu_caps`（同样 `Weak { hidden: true }`），启动时单次执行 `cpuid` + `xgetbv` 双重验证 CPU 与 OS XSAVE 状态（确保 YMM/ZMM 上下文保存已开启）；
  3. **`no_std` / 无 `.init_array` 目标安全退化**：若目标不支持 `.init_array`（或检测到 `no_std` 裸机目标），编译期自动关闭多版本派发并静默退回 baseline SSE2，绝不引入链接或未初始化风险；
  4. **循环派发与 `vzeroupper` 精确边界**：热循环 preheader 插入单条 `test byte ptr [rip + __kfrc_cpu_caps], AVX2_BIT; jnz .Lvec256`（预测 100% 命中，`< 1 cycle`）；`verify.rs` 校验 `BlockFeatureGate` 严格受守卫支配；依据 System V ABI，仅在**带 AVX 块的函数返回前、以及从 AVX 块跨向未标定 AVX 的外部 `Call` 之前**统一插入 `vzeroupper`（避免循环尾无谓重复发射）。

---

## 3. 指令选择升级：V8 逆序 DAG 模式匹配 ISel（Reverse-RPO Tree/DAG Matcher）

### 3.1 当前 ISel 瓶颈

当前 [crates/kfrc-cfg-x64/src/isel/](../../../crates/kfrc-cfg-x64/src/isel/mod.rs) 按前向 RPO 逐条翻译 L-IR，无法回看消费端，导致 22-crate 执行指令数高达 LLVM 的 **`1.892×`** 且平均指令长度偏大（~4.2B vs ~3.1B）。

### 3.2 O(N) 块内逆序 + `use_count` + `effect_epoch` 消费匹配

参考 V8 Turboshaft `InstructionSelector`（严格线性时间，比 SelectionDAG 快 5×–10×），将 Tier 1 / Tier 2 的 [isel/block.rs](../../../crates/kfrc-cfg-x64/src/isel/block.rs) 改造为块内逆序匹配：

```mermaid
flowchart TD
    PRE["预扫描: 单遍计算块内 use_count[v] 与内存效应屏障编号 effect_epoch[v]"]
    PRE --> REV["块内逆序遍历 L-IR 指令 (Terminator -> 首条指令)"]
    REV --> CHK{"covered[v] == true 且无副作用?"}
    CHK -->|"是"| SKIP["跳过发射! (零冗余指令)"]
    CHK -->|"否"| MATCH["向下匹配消费子树 (最大深度 3-4, O(1) 匹配)"]
    MATCH --> EMIT["发射紧凑 x86-64 MInst (写入临时 buffer 后翻转)"]
```

核心可融合模式清单（按 `.text` 与执行 cycles 收益排序）：

| 类别 | L-IR 源模式（`use_count == 1` 且满足 `effect_epoch` 安全） | 融合后 x86-64 单指令 | 节省效果 |
| :--- | :--- | :--- | :--- |
| **复杂 SIB 寻址** | `Load/Store(Add(Add(base, Shl(idx, 0..3)), disp32))` | `mov dst, [base + idx*scale + disp]` | 省 1–2 条 ALU，省 4–8B |
| **窄扩展加载** | `ZeroExt/SignExt(Load8/16/32(addr))` | `movzx r32, byte/word ptr [addr]` / `movsxd` | 省 1 条扩展指令，省 3–4B |
| **内存源 ALU / CMP** | `BinOp(lhs, Load(addr))` / `Cmp(Load(addr), imm/reg)` | `add/sub/and/or/xor/cmp reg, [addr]` / `cmp [addr], imm` | 省 1 条 `mov` + 降 1 个寄存器压力 |
| **原地 RMW 更新** | `Store(addr, BinOp(Load(addr), imm/reg))` | `add/sub/and/or/xor [addr], imm/reg` | 3 条指令压为 1 条，体积 -55% |
| **3-Op 复合地址/算术** | `Add(Add(a, b), imm)` / `Add(a, Shl(b, 1..3))` | `lea dst, [a + b*scale + imm]` | 单指令非破坏性三操作数 |
| **条件标志直接消费** | `Branch(Cmp(Sub/And/Test(a, b), 0))` / `Select(Cmp(...))` | `sub/test + jcc` / `cmp + cmovcc` | 消除显式 `cmp reg, 0` 与 `setcc` |
| **位测试与 BMI1/2** | `Branch(Ne(BitAnd(x, Shl(1, k)), 0))` / `BitAnd(x, Sub(x, 1))` | `bt x, k; jc` / `blsr dst, x`（开启 BMI1/2 时） | 省 2 条移位/掩码指令 |
| **32-bit 隐式零扩展** | `ZeroExt32To64(Alu32(a, b))` | 直接使用 32-bit ALU（自动清零高 32 位） | 消除冗余 `mov eax, eax` |

> **关键安全不变量（Memory Alias Epoch）**：将 `Load(addr)` 折叠进更晚消费指令时，必须校验中间不存在可能别名写入 `addr` 的 `Store`/`Call`/`Fence`。通过块内单遍递增 `effect_epoch`（对可证明 disjoint 的 1B `AliasDomain` 豁免），在 O(1) 内严格保证内存语义等价。

---

## 4. 寄存器分配与调用约定升级：`TiedDef` + Pillar 2（`ColdPreserveMost`/`WideReturn`/`IPRA`）+ 频率加权驱逐

### 4.1 痛点 1：`EarlyDef` 误伤导致非交换 2-Address 指令大量冗余 `mov`

审计 [crates/kfrc-cfg-x64/src/ra_bridge/operands.rs](../../../crates/kfrc-cfg-x64/src/ra_bridge/operands.rs#L37-L55) 可见：当前 `kfrc-cfg-regalloc` 仅有 `Def`（`2i+1`）与 `EarlyDef`（`2i`），导致所有非交换 legacy SSE2 / SHA-NI / 移位指令被迫用 `EarlyDef`，人为禁止了最理想的 `dst == lhs`，每条指令前几乎必然插入一条多余 `movdqa`/`mov`。

#### 升级方案：引入 `OperandKind::TiedDef(u8)`

在 [crates/kfrc-cfg-regalloc/src/ir.rs](../../../crates/kfrc-cfg-regalloc/src/ir.rs) 扩展操作数语义：

```rust
pub enum OperandKind {
    Use,
    Def,
    EarlyDef,          // 真正与全部 Use 冲突（例如多步展开复合伪指令）
    TiedDef(u8),       // 偏好与第 k 个 Use (lhs) 同寄存器；仅与 j != k 的 Use (rhs) 在 2i 处冲突
}
```

分配器处理规则（[allocator.rs](../../../crates/kfrc-cfg-regalloc/src/allocator.rs) + [recolor.rs](../../../crates/kfrc-cfg-regalloc/src/recolor.rs)）：
1. **非对称冲突**：`TiedDef(lhs_idx)` 不与 `lhs` 冲突（`recolor.rs` 给予最高权重合并提示），但严格与所有 `j != lhs_idx` 的 `Use` 冲突（杜绝 `dst == rhs`）；
2. **零拷贝发射**：若 `reg(dst) == reg(lhs)`，直接输出单条 `op reg(dst), reg(rhs)`；
3. **安全兜底**：若 `lhs` 在指令后仍活跃而选了新寄存器，由于已保证 `reg(dst) != reg(rhs)`，直接安全输出 `mov dst, lhs; op dst, rhs`，无需 scratch 寄存器。

### 4.2 痛点 2：热循环调用冲刷与 `sret` 内存往返（Pillar 2 + 频率加权驱逐协同）

将原先完全靠复杂 Live-Range Splitting 硬扛的方案升级为**三层精准协同**：

1. **接通 `Shomvel/rustc` Pillar 2 内部 ABI（最高 ROI，零 RA 复杂度）**：
   - **`ColdPreserveMost`**（仅限内部非 `address_taken` 且 `nounwind` 冷函数）：冷调用（`Vec::reserve_for_push`、慢路径格式化）自行保存除 `rax/r11` 外的 GPR，**热循环内调用冷分支天然 0 caller-saved spill**；
   - **`WideMultiRegReturn`**：24–48B 聚合体/`Result<T, E>` 走最多 6 GPR + 2 XMM 直接返回，彻底消除 `sret` 隐藏栈槽读写；
   - **`IpraClobberMask`**：Kahn CGSCC 自底向上完成 callee 物理 RA 后写回真实 `(gpr_mask, xmm_mask)`，调用者侧 `ra_bridge` 用精确 clobber 集合取代全量 SysV caller-saved 冲刷。
2. **Tier 2 频率加权驱逐代价（Loop-Depth Weighted Eviction）**：
   - 将 [scan.rs](../../../crates/kfrc-cfg-regalloc/src/scan.rs) 的“最远下次使用”升级为结合 `block_weight = 10^loop_depth`（冷块 `0.01`）的驱逐评分；优先驱逐在当前热循环内无使用的外层长变量，在热循环 preheader 溢出、出口重载，保障热循环核心变量 0 spill。
3. **冷调用边轻量切分（仅作 Stock `rustc` 轨道或外部 `SysV` 冷调用兜底）**：
   - 对无法使用 `ColdPreserveMost` 的跨 crate/外部 `SysV` 冷调用，在进入 `is_cold` 块的边上切分跨调用区间，避免污染热路径寄存器分配。

---

## 5. Post-RA 物理布局与短编码（受 Pillar 6 `nounwind` 门控）

在 [crates/kfrc-cfg-x64/src/post_ra/](../../../crates/kfrc-cfg-x64/src/post_ra/mod.rs) 与 [crates/kfrc-object/src/lib.rs](../../../crates/kfrc-object/src/lib.rs) 之间新增极简物理布局阶段：

| 优化项 | 作用层级与门控 | 物理机制 | 收益维度 |
| :--- | :--- | :--- | :--- |
| **热冷基本块前缀拆段** | Tier 2（仅 `nounwind` / Pillar 6） | 函数热体发射至 `.text.hot.<sym>`，`is_cold` 基本块剥离至 `.text.cold.<sym>`（内部符号 `<sym>.cold`），保留 `--gc-sections`；`panic=unwind` 函数回退同节末尾排布 | Ripgrep 等大程序 I-Cache / iTLB miss 降 **20%–35%** |
| **热循环头 16B 对齐** | 仅 Tier 2 | 内层最热循环入口块（`loop_depth >= 1` 且体长 `<= 256B`）插入 `align 16`（最大填充 `<= 10B`），适配 Zen 4 µop-cache fetch window | 热循环 IPC 提升 **3%–8%** |
| **短指令编码规范化（Peephole）** | 全层级 | 在 [codegen/](../../../crates/kfrc-cfg-x64/src/codegen/mod.rs) 收口：`xor r32, r32` 替 `mov r64, 0`、`test r, r` 替 `cmp r, 0`、同节短跳转 `rel8` 松弛、RA 优先分配低 8 寄存器（`rax..rdi`）避开 `REX.B/R` 1 字节前缀 | `.text` 体积降 **5%–8%** |
| **共享冷 Panic Trap Stub** | Tier 0/1/2（仅 `nounwind` / Pillar 6） | 详见 [物理三层后端管线 §3.2](tiered-pipeline.md#32-kfrc-cfg-x64fast_lower_coldlirfunction-单遍流式代码生成) | 冷失败块体积显著压缩 |

---

## 6. 升级项与四大指标贡献对照

| 核心升级项 | 编译速度 | `.text` 体积 | 通用运行速度 | SIMD/数据密集运行速度 |
| :--- | :---: | :---: | :---: | :---: |
| **V8 逆序模式匹配 ISel（SIB/RMW/LEA）** | 持平（严格 O(N)） | **-18%–25%** | **+12%–18%** | **+5%–10%** |
| **Wimmer `TiedDef` + Pillar 2（`ColdPreserveMost`/`WideReturn`/IPRA）** | 极低 | **-5%–10%**（少 `mov`/spill/`sret`） | **+10%–18%** | **+10%–20%**（SSE2/SHA-NI） |
| **静态 3-Phase Reducer Stack + Pillar 7 CHA + 全图 IPSCCP** | 改善（少扫描、少复制） | 改善（死分支+去虚化） | **+8%–15%** | 改善（常量步长透传） |
| **Pillar 5 `SemanticOps` + 轻量 SCEV + VPlan 向量化** | 仅 Tier 2 付出少量成本 | 轻微增加（`< 3%`） | **+10%–20%** | **+40%–100%** |
| **Hot 循环 `.init_array` CPUID AVX2/AVX-512 多版本** | 极低（`< 2%` 循环） | 极小（`< 1%`） | — | **+50%–150%（突破 SSE2）** |
| **Post-RA 前缀热冷拆段（`nounwind`）+ 循环对齐 + 短编码** | 极低 | **-5%–8%** | **+5%–10%**（大程序 I-Cache） | **+3%–8%**（µop-cache） |

下一步请阅读 [分阶段迁移路线、Soundness 护栏与双轨 Zen 4 验收门禁](migration-roadmap.md)。
