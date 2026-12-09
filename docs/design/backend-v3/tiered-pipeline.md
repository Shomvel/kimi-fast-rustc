# `backend v3` 物理三层后端管线规范（参考 V8 Sparkplug / Maglev / Turboshaft）

本文档定义 `kfrc` 后端如何从 `cfg v2` 的“单通道调轮数”升级为**端到端物理三层管线（`Tier0Cold` / `Tier1Warm` / `Tier2Hot`）**，将 50%+ 冷函数与胶水代码的编译代价与代码体积压至极限，从而同时解锁 **~0.5× 编译时间**、**~0.5×–0.65× `.text` 体积**与 **Tier 2 极致优化预算**。

---

## 1. 现状审计：为什么 `cfg v2` 的分层还不够彻底？

检查当前 `feat/cfg-v2` 代码库可见两处明显的分层断层：

1. **中端假分层（[crates/kfrc-cfg-opt/src/lib.rs](../../../crates/kfrc-cfg-opt/src/lib.rs)）**：
   - `classify_opt_tier` 已区分 `OptTier::{ColdGlue, Standard, HotCompute}`，但仅影响 `max_forward_rounds`（1 / 3 / N）。
   - 即便函数被判定为 `ColdGlue`（如 `core::fmt::Display::fmt`、错误构造函数、drop 慢路径），依然必须跑完：`analyze_cfg_and_escapes` → `early_sroa` → `solve_combined_lattice` → `fused_forward_reduce`（双缓冲全图拷贝 + GVN + `MemCache` + `InlinePolicy` 扫描）→ `devirt` → `memcpyopt` → `abi_lower` → `post_lir`（含 `fsched`）。
2. **后端零分层（[crates/kfrc-cfg-x64/src/lib.rs](../../../crates/kfrc-cfg-x64/src/lib.rs)）**：
   - `lower_to_x86_64` 对所有函数一视同仁执行完整 `select_instructions` → `ra_bridge::to_ra_func` → `Wimmer` SSA 树扫描寄存器分配（活跃区间构造 + 溢出槽着色 + `GapResolver`）→ 全套 `post_ra` peepholes → 编码。
   - 对 300 条指令的 `Debug::fmt` 或 panic formatter 运行 Wimmer 全量活跃分析与多轮 `post_ra`，既消耗大量编译 CPU，又因缺乏函数级 outlining 产生膨胀的冷机器码。

---

## 2. `CompileTier` 统一分级协议（`kfrc-cfg-ir` + `kfrc-cfg::program`）

在 `kfrc-cfg-ir::ir::Function` 新增持久化字段 `pub compile_tier: CompileTier`，由 `ProgramGraph` 在模块级分析阶段统一赋值，取代当前 `kfrc-cfg-opt` 内部临时推导的 `OptTier` 与 `FuncTier` 两套分裂枚举：

```rust
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CompileTier {
    /// Tier 0 (V8 Sparkplug / TPDE 范式): 零中端优化, 极速单遍代码生成, 体积压缩优先 -> .text.cold
    Tier0Cold = 0,
    /// Tier 1 (V8 Maglev / LLVM -Os 范式): 有界单趟规范化 + 紧凑代码生成 -> .text
    Tier1Warm = 1,
    /// Tier 2 (V8 Turboshaft + LLVM -O3 范式): 全量 PEA/SCEV/向量化/热循环分裂 -> .text.hot
    Tier2Hot = 2,
}
```

### 2.1 静态 + 调用图冷热传播分级规则

`ProgramGraph` 在构建完调用图后执行 O(V+E) 逆拓扑/BFS 传播（可选叠加轻量 Sample-PGO profile 覆盖）：

1. **强制 `Tier0Cold`（冷函数集合）**：
   - 带有 `#[cold]` 属性，或符号匹配 panic / unwrap / format / error 路径（`panicking::`、`fmt::Display::fmt`、`fmt::Debug::fmt`、`unwrap_failed`、`slice_index_fail`）；
   - `summary.is_cold_heavy_slowpath == true` 且非主热点入口；
   - **调用图冷传染**：所有内部调用点均位于调用者的 `is_cold == true` 基本块内（例如仅在 `Err` 分支或 `grow_one` 慢路径中被调用的辅助函数），且非外部导出根符号；
   - 纯转发 thunk / 仅包含单个尾调用或 `drop_in_place` 胶水。
2. **升级 `Tier2Hot`（热核心集合，严格控制在总函数数 5%–15%）**：
   - `func.has_loops == true` 且非 `Tier0Cold`；
   - 带有非 baseline `#[target_feature]`（如 AVX2 / AVX-512 / F16C / SHA / AES / PCLMUL）；
   - 在程序图中位于某 `Tier2Hot` 函数的热循环调用点上（且未能被完全内联的剩余 callee）；
   - 若开启 Sample-PGO：命中前 95% 采样热度的任意函数强制升级为 `Tier2Hot`，零采样且非极小入口的函数直接降级为 `Tier0Cold`。
3. **默认 `Tier1Warm`**：其余普通无循环业务逻辑函数。

---

## 3. Tier 0：`ColdGlue` 极速流式压缩通道（对标 V8 Sparkplug + LLVM Outliner）

Tier 0 的第一原则：**不追求运行速度，只追求 0.1× 编译耗时与 0.45× `.text` 体积**。

### 3.1 中端旁路（Bypass `kfrc-cfg-opt`）

- 跳过 `early_sroa`、`solve_combined_lattice`、`CopyingPhase`、`devirt`、`memcpyopt`、`loops`、`idioms` 与 `fsched`。
- 仅执行**最小单遍合法化**：`abi_lower`（仅降级 `MakeAggregate`/`MakeVariant`/`BoundsCheck`/`HeapAlloc`/`HeapFree`/`CopyBytes` 为合法 L-IR）+ `legalize_i128` + `LirFunction::try_seal`。
- **不变量**：Tier 0 产出同样是经过 `try_seal` 校验的合法 `LirFunction`，后端不引入任何第二套 IR。

### 3.2 `kfrc-cfg-x64::fast_lower_cold(&LirFunction)` 单遍流式代码生成

参考 **V8 Sparkplug** 与 **TPDE** 思路，为 Tier 0 新增独立轻量下沉入口（约 600–800 行，复用 `codegen::encode` 与现有 `CallLayout`）：

1. **固定栈帧槽映射（Zero Interval Construction）**：
   - 每个跨基本块存活的 `ValueId`（或超过单块局部寄存器池的值）直接分配固定 `[rbp - off]` 槽位；
   - 基本块内使用极简 **局部寄存器缓存（4–6 个 scratch GPR + 4 个 XMM，遇 `Call` 全刷回）**，完全跳过 `ra_bridge::to_ra_func`、活跃区间构建、Wimmer 树扫描、颜色回退与 `post_ra` 多轮 peepholes；
   - 对只在本块定义并立刻消费的单用途值直接透传物理寄存器，避免无谓栈写。
2. **共享序言/尾声 Outlining（Prologue/Epilogue Millicode）**：
   - Tier 0 函数若使用多个 callee-saved 寄存器，不再在每个冷函数里重复发射 12–20 字节的 `push rbx; push r12..r15` / `pop r15..r12; pop rbx; ret`，而是调用 crate 内共享的 `__kfrc_save_cs{N}` / `__kfrc_restore_cs{N}_ret` 尾跳 stub（每函数省 15–30 字节）。
3. **共享 Panic / Bounds-Check Cold Trampoline**：
   - 同一个 crate 内所有 `BoundsCheck` 失败块、`unwrap` 失败点不再在每个函数体内展开参数装载 + 完整调用序列，在 `-C panic=abort` 或统一 `BoundsCheck` trap 下直接合并为共享冷 stub（函数内仅留 2B `ud2` 或 5B `jmp __kfrc_bounds_trap`）。

### 3.3 LTO 级参数化函数合并（升级 `summary/merge.rs`）

当前 [crates/kfrc-cfg-ir/src/summary/merge.rs](../../../crates/kfrc-cfg-ir/src/summary/merge.rs) 仅做有限范围的同构函数合并。在 `backend v3` 中将其升级为 **Tier 0 专属的全程序参数化合并引擎（参考 LLVM `MergeFunctions` + `GlobalMerge`）**：

- **结构指纹归一化**：对所有 Tier 0 `LirFunction` 在 `try_seal` 后计算**常量/符号抽象指纹**（忽略具体的 `ConstData::Scalar`、`SymbolAddr`、`CalleeId` 与非关键类型名，保留控制流骨架 + opcode 序列 + 操作数宽度 + 内存访问偏移）；
- **差异参数化提取**：同一指纹桶中若有 $K \ge 2$ 个函数仅在 $\le 3$ 个常量/符号指针上不同（典型如 `Vec<T>::push_slow`、`Result<T, E>::unwrap_failed`、`core::fmt` 各类 `Debug` 桩、`drop_in_place` 变体），生成一个带额外参数的共享核心函数 `__kfrc_merged_core_<hash>`，原符号收缩为 **10–18 字节尾调用 thunk**（装载 1–3 个差异常量后 `jmp core`）；
- **安全护栏**：仅在 `!(address_taken && !unnamed_address)` 时允许合并为直接别名，需要唯一地址身份的函数保留独立 thunk（满足 Rust 函数指针比较语义与 `Safe ICF` 契约）。

---

## 4. Tier 1：`Warm` 紧凑平衡通道（对标 V8 Maglev + LLVM `-Os`）

Tier 1 覆盖约 40% 的无循环常规函数，目标是**在不膨胀 `.text` 的前提下拿到绝大多数抽象消除收益**：

- **中端策略**：
  - 跑 **Early-SROA + 至多 2 轮 `CopyingPhase`**（`InstSimplify + BranchElim + LoadElim + ValueNumbering + Inlining`）；
  - `InlinePolicy` 在 Tier 1 下采用 **体积中性预算**：仅允许 `is_free`（净增长 ≤ 4）、`is_sole`（零净增长）、或能触发显著常量折叠/去虚化的调用点，严禁把中型多调用点 callee 复制进多个 Tier 1 函数；
  - 跳过 `loops`（无循环）、`tagsplit`、`peel` 与激进展开；运行轻量 `dse` + `store_coalesce`；
- **后端策略**：
  - 走新的 **逆 RPO 模式匹配 ISel**（见 [backend-core-upgrades.md](backend-core-upgrades.md) §3），直接融合 RMW 内存操作数与复杂寻址（单条指令更短，既省体积又提速）；
  - 走 **快速 Wimmer RA**（关闭热循环 Live-Range Splitting，O(N) 一次分配）；
  - 默认放入标准 `.text` 段，不额外插入 16B/32B 对齐 padding。

---

## 5. Tier 2：`Hot` 极致性能通道（对标 V8 Turboshaft + LLVM `-O3` / BOLT）

Tier 2 只占总函数数的 5%–10%，因此可以安全投入更高阶的编译分析而对整项目编译时间影响极小（< 5% 总 wall）：

- **中端**：
  - 完整 **Phase 1 Reducer Stack**（含 **PEA 虚拟对象 + 分配下沉**、全图 IPSCCP 消费、`InlinePolicy` 热循环与去虚化预算、双点 SROA）；
  - 完整 **Phase 2 Loop Engine**（**轻量 SCEV** → 通用 BCE/LSR + **Loop-Carried Perceus** + **VPlan 循环/SLP 向量化** + 可选 AVX2/AVX-512 多版本派发）；
  - 闭世界 LTO 下的对象冷热字段重构（见 [mir-heap-pea.md](mir-heap-pea.md) §5）；
- **后端**：
  - 完整 **逆 RPO DAG 模式匹配 ISel**（含 BMI2 / VEX / EVEX / RMW 融合）；
  - **Wimmer RA + `TiedTo` 非对称约束 + 热循环边界 Live-Range Splitting**（见 [backend-core-upgrades.md](backend-core-upgrades.md) §4）；
  - **热冷基本块物理拆分**：热基本块紧排入 `.text.hot`（循环头 16B/32B 对齐），函数内所有 `is_cold` 块剥离至 `.text.cold`（通过冷后缀符号 `<sym>.cold` 跳转），使热循环体在 Zen 4 32 KB L1I 和 µop-cache 中保持最高密度。

---

## 6. 多段 ELF 发射与 `kfrc-object` 契约

为支撑三层管线的物理代码布局，[crates/kfrc-object](../../../crates/kfrc-object) 新增 3 个显式代码段映射：

| 代码段 | 来源 | 链接与微架构效果 |
| :--- | :--- | :--- |
| `.text.hot` | `Tier2Hot` 函数主热路径（含多版本热循环体） | 链接器将全程序热核紧邻排布，显著降低跨函数 I-TLB / L1I 冲突 |
| `.text` | `Tier1Warm` 函数 | 紧凑平衡代码，减少页面占用 |
| `.text.cold` | `Tier0Cold` 函数、`Tier2Hot` 剥离出的冷块（`<sym>.cold`）、共享 Panic/Prologue Stubs | 彻底移出热页，冷代码合并后对内存工作集零污染 |

**Unwind / `.eh_frame` 同步精简**：
- 对 `summary.nounwind == true` 且无帧指针需求的小叶子函数，省略多余的复杂 CFI 指令描述；
- Tier 0 共享序言/尾声 stub 与合并后核心函数仅保留一份紧凑 FDE，进一步压缩最终产物总字节数。
