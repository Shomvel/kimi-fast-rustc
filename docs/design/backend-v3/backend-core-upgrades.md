# 核心后端升级：中端 Reducer Stack、SCEV/VPlan 向量化、逆序 ISel、Wimmer 约束分离与物理热冷拆段

> 返回总览：[Backend v3 架构总览](README.md) · 前置文档：[物理三层后端管线](tiered-pipeline.md) · [基于 MIR 高层语义的堆分配消除与对象重构](mir-heap-pea.md)

本文档聚焦 `kfrc-cfg` 后端在 **Tier 1 / Tier 2 运行性能**、**机器码密度** 与 **编译期吞吐** 三个维度上的五项核心内核升级，全面对齐 V8 Turboshaft 与 LLVM 现代后端（GlobalISel / VPlan / LiveRangeSplit / BOLT）的物理优势，同时严格保持 `kfrc` 零外部依赖、`#![forbid(unsafe_code)]` 与单遍 RPO/逆 RPO 线性时间复杂度。

---

## 1. 中端架构深化：Turboshaft 静态 Reducer Stack + 全图 IPSCCP

### 1.1 当前实现痛点

当前 `kfrc-cfg-opt`（[crates/kfrc-cfg-opt/src/lib.rs](../../../crates/kfrc-cfg-opt/src/lib.rs)）的优化主干由两类模块拼装而成：

1. **巨型融合单 pass**：[forward/reduce.rs](../../../crates/kfrc-cfg-opt/src/forward/reduce.rs) 将常量折叠、代数化简、GVN/CSE、局部内存转发（`path_mem.rs`）、SROA 投影、边界折叠揉在单一 ~2800 行状态机中，难以按 `CompileTier` 静态裁剪。
2. **外挂独立扫描 pass**：[reducers/](../../../crates/kfrc-cfg-opt/src/reducers/mod.rs)（`smallcopy`、`slice_cmp`、`switch_lut`、`tagsplit`）、[loops/heap_opt.rs](../../../crates/kfrc-cfg-opt/src/loops/heap_opt.rs)、[idioms.rs](../../../crates/kfrc-cfg-opt/src/idioms.rs) 各自全量扫描 IR，甚至调用 `rewrite_val_everywhere` 做 O(N) 线性替换，导致总内存带宽放大与 pass 序耦（phase ordering）问题。
3. **跨函数传播覆盖面有限**：[module_opt/ipcp.rs](../../../crates/kfrc-cfg-opt/src/module_opt/ipcp.rs) 目前仅对内部函数做统一的标量常量 / 符号地址传播（`ArgFact::{Const, Sym}`），尚未与 `ProgramGraph` 及 `ValueFact` 范围/对齐/非空/tag 格联动。

### 1.2 静态组合 CopyingPhase（借鉴 V8 Turboshaft Reducer Stack）

借鉴 V8 Turboshaft 的 `ReducerStack`（零虚调用、单态化编译期组合）与单遍输入→输出复制构建模型（`CopyingPhase`），将中端主干收口为 **3 个固定 `CopyingPhase`**，按 `CompileTier` 选择性实例化：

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
| --- | --- | --- | --- |
| **Phase 1：Semantic Early** | Tier 1 / Tier 2 | `PartialEscapeReducer` → `SroaProjReducer` → `PathMemReducer` → `BranchCondReducer` → `TagSplitReducer` | `sroa.rs`、`path_mem.rs`、`heap_opt.rs`（部分）、`tagsplit.rs` |
| **Phase 2：Loop & Vector** | 仅 Tier 2 | `ScevBceLsrPass` → `VPlanLoopVecPass` → `LoopPerceusPass` → `SlpReducer` | `loops/licm_bce.rs` 碎片化判断、`loops/autovec.rs` 硬编码模板 |
| **Phase 3：Late Lower & Cleanup** | Tier 1 / Tier 2 | `AbiLowerReducer` → `GvnAlgebraReducer` → `SmallCopySliceCmpReducer` → `SwitchLutReducer` → `DeadCodeElim` | `lowering/abi_lower.rs`、`reducers/{smallcopy,slice_cmp,switch_lut}.rs`、`forward/cfg_simplify.rs` |

核心收益：
- **单遍缓存局部性**：每个 Phase 只读一次旧 `Function.insts` 数组并顺序写入新 `Function.insts` 数组，同时完成值重映射与死指令剔除，彻底消灭 `rewrite_val_everywhere` 的二次全表扫描。
- **消除 phase ordering**：在 Phase 1 内，`PartialEscapeReducer` 消除堆分配后，产生的标量字段立刻被同栈内层 `PathMemReducer` 与 `BranchCondReducer` 消费折叠（如 `Box::new(Some(x))` 经单遍直接化简为 `x`）。
- **零成本分层裁剪**：Tier 1 直接实例化 `Phase1Lite`（跳过 PEA 复杂分支下沉）+ `Phase3`；Tier 0 完全不进入任何 `CopyingPhase`。

### 1.3 `ProgramGraph` 全图轻量 IPSCCP

将 [module_opt/ipcp.rs](../../../crates/kfrc-cfg-opt/src/module_opt/ipcp.rs) 升级为运行在 [ProgramGraph](../../../crates/kfrc-cfg/src/program/graph.rs) 上的 **全图轻量 IPSCCP（Interprocedural Sparse Conditional Constant Propagation）**，把格值从 `(Const, Sym)` 扩展为与 `ValueFact` 同构的 64-bit 紧凑格：

```rust
pub enum IpLattice {
    Top,                              // 尚未到达
    Const(u64),                       // 精确标量常量（含 enum tag、chunks_exact 步长）
    Sym { sym: SymId, off: i64 },     // 静态符号 / 只读表 / &dyn Trait 唯一 vtable 指针
    Range { min: i64, max: i64, non_null: bool, align_log2: u8 },
    Bottom,                           // 不可静态确定
}
```

重点解锁的 Rust 特有跨函数收益：
1. **常量切片步长与容量透传**：`slice.chunks_exact(8)`、`array_chunks::<16>()` 的步长和对齐穿透多层迭代器封装函数直达内层循环，为 BCE 和 VPlan 向量化提供编译期已知步长。
2. **闭世界 `&dyn Trait` 去虚化**：当 `Sym` 格证明某接口参数的 vtable 指针在全程序仅取单一实现（如 Ripgrep 中的 `Sink` / `Matcher` 内部适配器），直接将间接调用降级为直接 `Call`，进而触发内联与 PEA。
3. **`Option`/`Result` 标签常量传播**：当跨函数返回值在所有可达路径上恒为 `Ok(_)` 或 `Some(_)`，消除调用者侧整个错误处理分支并将其推入冷段。

---

## 2. Tier 2 循环核心：轻量 SCEV + VPlan 通用向量化 + CPUID 多版本派发

### 2.1 当前瓶颈分析

在 22-crate PMU 基线中，循环与 SIMD 密集型负载是 `kfrc` 落后 LLVM `-O3`（`1.618×` cycles）的主要原因之一：
- [loops/licm_bce.rs](../../../crates/kfrc-cfg-opt/src/loops/licm_bce.rs) 与 [loops/autovec.rs](../../../crates/kfrc-cfg-opt/src/loops/autovec.rs) 各自通过手写 AST/CFG 模式识别归纳变量（`i = i + 1`、`i < len`），无法统一处理带缩放偏移（`base + (i * stride + k)`）、倒序遍历（`i = n; while i > 0`）、双指针收敛（`lo < hi`）或嵌套内层归纳变量。
- [loops/autovec.rs](../../../crates/kfrc-cfg-opt/src/loops/autovec.rs) 仅匹配有限的手工归约/拷贝模板，泛化能力弱；[slp.rs](../../../crates/kfrc-cfg-opt/src/slp.rs) 尚未与统一内存依赖分析共享底座。
- 编译默认目标为保守的 `x86-64`（SSE2 128-bit），导致即使运行在 Zen 4（支持 AVX2 + AVX-512）机器上，默认产物也无法释放 256-bit / 512-bit 吞吐；而 LLVM 默认 `-O3`（未开 `-C target-cpu=native`）同样被锁死在 SSE2。

### 2.2 轻量 SCEV（Scalar Evolution）引擎

在 `kfrc-cfg-opt` 新增 `loops/scev.rs`，实现**轻量但完备的仿射 SCEV**（控制规模在 ~800 行，无重型多项式求根，保持 O(loop_size)）：

```rust
/// 紧凑 SCEV 表达式（Arena 索引，无堆碎片）
pub enum ScevExpr {
    Const(i64),
    Unknown(ValueId),                                   // 循环不变量或非仿射值
    Add(ScevId, ScevId),
    Mul(ScevId, ScevId),
    AddRec { loop_id: LoopId, start: ScevId, step: ScevId }, // {start, +, step}_L
    ZeroExt(ScevId, u8),
    SignExt(ScevId, u8),
}
```

一套 SCEV 底座同时服务 4 个 Tier 2 关键优化：
1. **通用循环边界检查消除（Universal BCE）**：只要访存索引的 SCEV 满足 `0 <= min(AddRec) && max(AddRec) < slice_len`（结合 `backedge_taken_count`），一次性消除循环内全部 `BoundsCheck`，包括步长为 2/4/8、`i + k` 偏移、倒序循环与切片子区间。
2. **循环强度削减（LSR）**：将循环体内的 `base + idx * elem_size` 统一降级为单一指针递增 `ptr += elem_size`（或配合 x86-64 SIB `[base + idx*scale]` 在有现成 `idx` 时省去额外指针寄存器，降低循环内寄存器压力）。
3. **精确内存依赖距离分析**：对同一循环内两个访存 `A = {base, +, s}_L` 与 `B = {base + d, +, s}_L`，若归属不同 `AliasDomain`（来自 Rust `&mut`/`&` noalias 语义）直接判定 `NoDep`；同域时直接用 `d` 计算依赖距离（如 `d == 0` 或 `d >= VF * elem_size` 允许安全向量化）。
4. **精确 Trip Count 与尾循环判断**：推导常量或符号迭代次数 `BTC`，支持短固定循环完全展开（Full Unroll）或大循环 4× 标量/向量展开。

### 2.3 VPlan 风格通用循环向量化 + SLP 统一底座

以 `loops/vplan.rs` 替代碎片化的手工 `autovec.rs` 模板，分三步走：

```mermaid
flowchart LR
    L["Tier 2 内层最热循环"] --> LEG["1. Legality 检查: 单入口/单回边 + SCEV 连续访存 + Rust AliasDomain 零别名证明"]
    LEG --> PLAN["2. VPlan Cost Model: 计算标量 vs VF=4/8/16/32 的 µop 与吞吐代价"]
    PLAN -->|"收益 > 1.25x"| GEN["3. 代码生成: 生成 Vec128/Vec256/Vec512 主循环 + 标量 Epilogue"]
    PLAN -->|"收益不足"| SLP["回退到块级 SLP 向量化 (slp.rs)"]
```

- **直接发射 `kfrc-cfg-ir` 一等 `Vec*` SSA 节点**：主循环体复用 `cfg-v2` 已有的 `VecLoad` / `VecStore` / `VecBinOp` / `VecReduce`（[crates/kfrc-cfg-ir/src/ir/opcode.rs](../../../crates/kfrc-cfg-ir/src/ir/opcode.rs)），无需引入机器相关内联汇编。
- **支持模式**：连续元素映射（map）、归约（sum / min / max / xor / dot-product，结合无顺序依赖的整型归约和 `-ffast-math`/允许重排的浮点归约）、`if-conversion`（无副作用短分支转 `VecSelect` 掩码混合）、以及跨步 2/4 交错访存（AoS → SoA shuffle，如 RGB/复数）。
- **零开销内存重叠检查**：借助 Rust `&mut` / `&` 借用排他性（在 `AliasDomain` 中显式标记 `Disjoint`），**绝大多数场景无需像 LLVM 那样生成冗长的运行时指针重叠检查（runtime alias check）分支**，既节省 `.text` 体积又减少小切片入口延迟。

### 2.4 Hot 循环 CPUID 自动多版本派发（突破 SSE2 天花板）

这是 `kfrc` 在运行速度上**超越 LLVM 默认 `-O3`（`1.3×–2.0×` 速度）**的核心结构性杠杆：

- **背景**：Rust 二进制默认按 `x86-64`（SSE2 128-bit）发布以保证跨 CPU 兼容，LLVM 默认不会为单循环自动生成 AVX2/AVX-512 运行时多版本。
- **机制**：仅对 Tier 2 中 **trip count 预期较大（`BTC >= 64` 或未知大循环）且 VPlan 评估 256/512-bit 净收益 `>= 1.5×`** 的极少数热循环（占全程序循环数 `< 2%`，体积增量 `< 1%`），生成函数外初始化一次的全局缓存标志 `__kfrc_cpu_caps`（启动时单次 `cpuid` + `xgetbv` 写入 `.bss` 静态原子位图）：
  1. 在热循环 preheader 插入单条 `test byte ptr [rip + __kfrc_cpu_caps], AVX2_BIT; jnz .Lvec256`（若目标启用了 `avx512f/bw/vl` 探测则优先派发 `Vec512` 掩码循环，彻底免去标量 epilogue）。
  2. 分支预测器稳定 100% 命中，额外开销 `< 1 cycle`。
  3. 仅当用户未显式禁用的标准发布构建模式下启用；对于显式指定 `-C target-cpu=native` 的构建，编译期静态折叠为单一最优版本（零多版本开销）。
  4. **严格遵守 `TargetFeatureSet` 校验门**：生成的 AVX2/AVX-512 基本块携带局部 `BlockFeatureGate`，验证器确认其仅在对应 CPUID 守卫支配下可达，且退出 AVX2/AVX-512 块前正确插入 `vzeroupper` 防止 SSE/AVX 频率与状态切换惩罚。

---

## 3. 指令选择升级：V8 逆序模式匹配 ISel（Reverse-RPO Tree/DAG Matcher）

### 3.1 当前 ISel 瓶颈

当前 [crates/kfrc-cfg-x64/src/isel/](../../../crates/kfrc-cfg-x64/src/isel/mod.rs) 按 **前向 RPO 顺序逐条 IR 指令翻译**：
- 当扫描到 `Add(base, Shl(idx, 2))` 时，ISel 尚不知道它是否只被后面的 `Load` 使用，只能先发射一条独立的 `lea` 或 `shl + add` 计算地址。
- 当遇到 `x = Load(addr); y = Add(x, imm); Store(addr, y)` 或 `cmp(Load(addr), imm)` 时，无法回看消费端，只能发射 `mov r1, [addr]; add r1, imm; mov [addr], r1`（3 条指令、12+ 字节），而非单条 x86-64 原生 RMW / 内存操作数指令 `add qword ptr [addr], imm`（1 条指令、5–7 字节）。
- 大量单次使用的 `ZeroExt` / `SignExt` / `BitAnd` / `Shift` 无法被消费端指令吸收（例如 `movzx eax, byte ptr [rsi]`、`lea rax, [rdi + rsi*4 + 16]`、BMI2 `shrx`/`bzhi`、3-operand VEX `vpaddd`）。

这直接导致了两个基线差距：
1. **指令条数偏高**：22-crate PMU 显示 `kfrc` 执行指令数是 LLVM 的 **`1.892×`**；
2. **`.text` 体积偏大**：平均单条指令字节数偏高且存在大量冗余中间搬运指令。

### 3.2 借鉴 V8 Turboshaft `InstructionSelector`：O(N) 逆序树/DAG 消费匹配

参考 V8 Turboshaft 的 `InstructionSelector`（线性时间、零重型 BURS 表生成，比 LLVM SelectionDAG 快 5×–10×），将 Tier 1 / Tier 2 的 [isel/block.rs](../../../crates/kfrc-cfg-x64/src/isel/block.rs) 改造为 **块内逆序（Bottom-Up）+ Use-Count 驱动模式匹配**：

```mermaid
flowchart TD
    PRE["预扫描: 单遍计算每条 L-IR 指令的 use_count[v] 与同块效应屏障编号 effect_epoch[v]"]
    PRE --> REV["对每个 Block 逆序遍历指令 (从 Terminator 回到首条指令)"]
    REV --> CHK{"该指令是否已被消费端折叠 (covered[v])?"}
    CHK -->|"是且无副作用"| SKIP["跳过发射! (零冗余指令)"]
    CHK -->|"否"| MATCH["向下匹配消费子树 (最大深度 3-4, O(1) 匹配)"]
    MATCH --> EMIT["发射紧凑 x86-64 MInst (逆序写入临时 buffer 后翻转)"]
```

核心可融合模式清单（按 `.text` 与执行 cycles 收益排序）：

| 类别 | L-IR 源模式（仅当中间值 `use_count == 1` 且无跨效应写冲突） | 融合后 x86-64 单指令 | 节省效果 |
| --- | --- | --- | --- |
| **复杂 SIB 寻址** | `Load/Store(Add(Add(base, Shl(idx, 0..3)), disp32))` | `mov dst, [base + idx*scale + disp]` | 省 1–2 条 ALU，省 4–8B |
| **窄扩展加载** | `ZeroExt/SignExt(Load8/16/32(addr))` | `movzx r32, byte/word ptr [addr]` / `movsxd` | 省 1 条扩展指令，省 3–4B |
| **内存源 ALU / CMP** | `BinOp(lhs, Load(addr))` 或 `Cmp(Load(addr), imm/reg)` | `add/sub/and/or/xor/cmp reg, [addr]` 或 `cmp [addr], imm` | 省 1 条 `mov` + 降 1 个寄存器生命期 |
| **原地 RMW 更新** | `Store(addr, BinOp(Load(addr), imm/reg))`（且 `addr` 与中间指令同 `effect_epoch`） | `add/sub/and/or/xor [addr], imm/reg` | 3 条指令压为 1 条，体积 -55% |
| **3-Op 复合地址/算术** | `Add(Add(a, b), imm)` 或 `Add(a, Shl(b, 1..3))` | `lea dst, [a + b*scale + imm]` | 单指令非破坏性三操作数，省 `mov` |
| **条件标志直接消费** | `Branch(Cmp(Sub/And/Test(a, b), 0))` / `Select(Cmp(...))` | `sub/test + jcc` / `cmp + cmovcc` | 消除显式 `cmp reg, 0` 与 `setcc` |
| **位测试与 BMI2** | `Branch(Ne(BitAnd(x, Shl(1, k)), 0))` / `BitAnd(x, Sub(x, 1))` | `bt x, k; jc` / `blsr dst, x`（开启 BMI1/2 时） | 省 2 条移位/掩码指令 |
| **零扩展消除（32-bit 写）** | `ZeroExt32To64(Alu32(a, b))` | 直接使用 32-bit ALU（x86-64 自动清零高 32 位） | 消除冗余 `mov eax, eax` |

> **关键安全不变量（Memory Alias Epoch）**：将一个 `Load(addr)` 折叠进更晚的消费指令时，必须验证从 `Load` 定义点到消费点之间**不存在可能别名写入 `addr` 的 `Store` / `Call` / `Fence`**。通过单遍块内递增 `effect_epoch`（对可证明 disjoint 的 `AliasDomain` 豁免），可在 O(1) 内严格保证内存语义等价。

预期收益：
- 仅此一项即可将 Tier 1/2 平均指令字节数压缩 **18%–25%**，同时降低 22-crate 执行指令数 **15%–22%** 并显著缓解寄存器压力（因为被折叠的内存操作数与中间地址不再需要虚拟寄存器）。

---

## 4. 寄存器分配升级：`TiedTo` 约束分离 + 热循环 Live-Range Splitting

### 4.1 痛点 1：`EarlyDef` 误伤导致非交换 2-Address 指令大量冗余 `mov`

审计 [crates/kfrc-cfg-x64/src/ra_bridge/operands.rs](../../../crates/kfrc-cfg-x64/src/ra_bridge/operands.rs) 第 37–55 行可见当前分配器模型的一个核心语义缺口：

```rust
fn simd128_needs_early_def(op: kfrc_body::Simd128Op, use_vex_128: bool) -> bool {
    if simd128_is_sha_ni(op) { return true; }
    ...
    !use_vex_128 && !simd128_is_commutative(op)
}
```

原因在于 [crates/kfrc-cfg-regalloc/src/ir.rs](../../../crates/kfrc-cfg-regalloc/src/ir.rs) 当前只支持 `OperandKind::Def`（生效于位置 `2i+1`）和 `OperandKind::EarlyDef`（生效于位置 `2i`），配合弱提示 `INST_REUSE_HINT`：
- 对 x86-64 破坏性 2-address 非交换指令（如 legacy SSE2 `psubd dst, rhs`、`pshufb dst, mask`、`sha256rnds2`、以及整数 `sub dst, rhs` / `shl dst, cl`）：
  - **真正禁止的是 `dst == rhs`**（如果 `dst` 写进了 `rhs` 的物理寄存器，在执行 `mov dst, lhs; op dst, rhs` 时会踩踏 `rhs`）；
  - **真正最理想的是 `dst == lhs`**（零拷贝，直接原地 `op lhs, rhs`！）。
- 但当前用 `EarlyDef` 强行把 `dst` 提前到 `2i`，导致 `dst` 同时与 `lhs` 和 `rhs` 冲突——**人为禁止了 `dst == lhs`**！结果每条非交换 SSE2 / SHA-NI / 移位指令前几乎必然插入一条多余的 `movdqa` / `mov`。

#### 升级方案：引入 `OperandKind::TiedDef(u8)`（一等硬约束 / 强偏向约束）

在 [crates/kfrc-cfg-regalloc/src/ir.rs](../../../crates/kfrc-cfg-regalloc/src/ir.rs) 扩展操作数语义：

```rust
pub enum OperandKind {
    Use,
    Def,
    EarlyDef,          // 真正与全部 Use 冲突（例如多步展开的复合伪指令）
    TiedDef(u8),       // dst 偏好与第 k 个 Use (lhs) 同寄存器；仅与非 k 的其他 Use (rhs) 在 2i 处冲突
}
```

分配器处理规则（[allocator.rs](../../../crates/kfrc-cfg-regalloc/src/allocator.rs) + [recolor.rs](../../../crates/kfrc-cfg-regalloc/src/recolor.rs)）：
1. **区间起点差异化**：`TiedDef(lhs_idx)` 的活跃区间在冲突检测时**不与 `lhs` 冲突**（允许共享物理寄存器，且在 `recolor.rs` 优先给予最高权重合并提示），但**严格与所有 `j != lhs_idx` 的 `Use` 冲突**（防止分配 `dst == rhs`）。
2. **零拷贝发射**：当分配结果满足 `reg(dst) == reg(lhs)` 时，x64 发射器直接输出单条 `op reg(dst), reg(rhs)`，0 额外 `mov`。
3. **非同寄存器安全兜底**：当 `lhs` 在指令后仍活跃、分配器不得不给 `dst` 选新寄存器时，因为已保证 `reg(dst) != reg(rhs)`，发射器仅需安全地输出 `mov dst, lhs; op dst, rhs`，永不踩踏 `rhs`，无需临时 scratch 寄存器！

### 4.2 痛点 2：热循环内长生命周期变量抢占寄存器导致循环内 Spill

当前 `kfrc-cfg-regalloc` 的线性扫描虽然已包含基础循环重加载前置（`ir.rs` 注释中提到的外层循环头重载），但在寄存器压力高的热循环（如 `flate2` 解压、`regex` NFA/DFA 状态机、`sha2`/`blake3` 哈希压缩、`serde_json` 状态解析）中仍存在两类热点 spill：
1. **冷长变量占坑**：循环外定义、仅在循环退出后或循环内冷分支（如 `Err` 返回、容量扩容分支）使用的变量，其完整生命期区间横跨整个热循环，持续占用一个 GPR/XMM，反而把热循环高频读写的归纳变量或状态寄存器挤到栈上。
2. **循环内 Call 冲刷**：循环内偶发的冷调用（如 `Vec::reserve_for_push` 冷分支）虽然执行概率 `< 0.1%`，但如果在同一块或未拆分的活跃区间内，其 `call_clobber` 集合会把整个热循环变量驱逐到栈槽或迫使使用过多 callee-saved 寄存器。

#### 升级方案：Tier 2 轻量热循环 Live-Range Splitting + 权重化溢出决策

仅在 **Tier 2** 启用两项精准增强（不增加 Tier 1 编译时间）：

1. **频率加权驱逐代价（Loop-Depth Weighted Eviction）**：
   - 将 [scan.rs](../../../crates/kfrc-cfg-regalloc/src/scan.rs) 中的"最远下次使用"（furthest next use）升级为结合 **块执行频率 `block_weight = 10^loop_depth`（冷块权重为 `0.01`）** 的驱逐评分。
   - 优先驱逐"在当前热循环内无使用（或仅在冷分支使用）的长区间"，将其在热循环 preheader 溢出并在 exit/冷块入口按需重载，**保证热循环体内核心变量 0 spill**。
2. **冷调用前后自动切分区间（Cold-Call Split）**：
   - 当某变量跨过一个 `is_cold` 块内的 `Call`（例如慢路径扩容/日志/panic）时，在进入冷块的边上切分其生命区间：热路径全程保留在 caller-saved 寄存器（零 push/pop 序言开销），仅在进入冷块边上存栈、返回热路径边上重载。

---

## 5. Post-RA 物理布局与 Outlining（类 LLVM BOLT / MachineOutliner）

在 [crates/kfrc-cfg-x64/src/post_ra/](../../../crates/kfrc-cfg-x64/src/post_ra/mod.rs) 与 [crates/kfrc-object/src/lib.rs](../../../crates/kfrc-object/src/lib.rs) 之间新增极简的物理布局阶段，同时提升 **I-Cache 命中率** 与 **二进制体积**：

| 优化项 | 作用层级 | 物理机制 | 收益维度 |
| --- | --- | --- | --- |
| **热冷基本块物理拆段（Hot/Cold Split）** | Tier 1 / Tier 2 | 当前 `isel/mod.rs` 仅在函数末尾排布冷块，冷块仍与相邻函数热块混在同一 `.text` 页。升级为将 `is_cold` 基本块剥离至独立 `.text.cold` 子段（生成内部符号 `<fn>.cold`），函数热体位于 `.text.hot` / `.text`，仅保留单条 `jcc <fn>.cold` | Ripgrep 等大程序 I-Cache / iTLB miss 降 **20%–35%** |
| **热循环头 16B / 32B 对齐** | 仅 Tier 2 | 对内层最热循环入口块（`loop_depth >= 1` 且体长 `<= 256B`）插入 `align 16`（最大填充 `<= 10B`，避免过度膨胀），适配 Zen 4 / Intel µop-cache 32B/64B fetch window | 热循环 IPC 提升 **3%–8%** |
| **短指令编码规范化（Peephole）** | 全层级 | 在 [codegen/](../../../crates/kfrc-cfg-x64/src/codegen/mod.rs) 收口：`xor r32, r32` 替 `mov r64, 0`、`test r, r` 替 `cmp r, 0`、短跳转 `rel8` 松弛、优先将高频热变量分配到 `rax..rdi` 避开 `REX.B/R` 前缀（R8–R15 多 1 字节） | `.text` 体积降 **5%–8%** |
| **共享冷 Panic Stub 与共享 Prologue/Epilogue Millicode** | Tier 0 / Tier 1 | 详见 [物理三层后端管线 §3.2–3.3](tiered-pipeline.md#3-tier-0-冷函数极速紧凑通道fast_lower_cold) | 冷函数体积降 **40%–55%** |

---

## 6. 升级项与四大指标贡献对照

| 核心升级项 | 编译速度 | `.text` 体积 | 通用运行速度 | SIMD/数据密集运行速度 |
| --- | :---: | :---: | :---: | :---: |
| **静态 3-Phase Reducer Stack + 全图 IPSCCP** | 改善（少扫描、少复制） | 改善（死分支+去虚化） | **+8%–15%** | 改善（常量步长透传） |
| **轻量 SCEV + VPlan 通用循环/SLP 向量化** | 仅 Tier 2 付出少量成本 | 轻微增加（控制在 <3%） | **+10%–20%** | **+40%–100%** |
| **Hot 循环 CPUID AVX2/AVX-512 自动多版本** | 极低（仅 <2% 循环） | 极小（<1%） | — | **+50%–150%（突破 LLVM SSE2）** |
| **V8 逆序模式匹配 ISel（SIB/RMW/LEA）** | 持平（严格 O(N)） | **-18%–25%** | **+12%–18%** | **+5%–10%** |
| **Wimmer `TiedTo` 分离 + 热循环 Live-Range Split** | 极低（仅 Tier 2 Split） | **-3%–6%**（少 `mov`） | **+6%–12%** | **+10%–20%**（SSE2/SHA-NI） |
| **Post-RA 物理热冷拆段 + 循环对齐 + 短编码** | 极低 | **-5%–8%** | **+5%–10%**（大程序 I-Cache） | **+3%–8%**（µop-cache） |

下一步请阅读 [分阶段迁移路线、Soundness 护栏与 Zen 4 验收门禁](migration-roadmap.md)。
