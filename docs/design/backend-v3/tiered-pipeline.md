# `backend v3` 物理三层后端管线规范（参考 V8 Sparkplug / Maglev / Turboshaft + `Shomvel/rustc` Pillar 1/2/4/6）

> 返回总览：[Backend v3 架构总览](README.md) · 前置文档：[`Shomvel/rustc` Co-Design 接线协议](rustc-codesign.md)

本文档定义 `kfrc` 后端如何从 `cfg v2` 的“单通道调轮数”升级为**端到端物理三层管线（`Tier0Cold` / `Tier1Warm` / `Tier2Hot`）**，并与 `Shomvel/rustc` 的 **Pillar 1（`LazyMonoGraph`）、Pillar 2（`ColdPreserveMost` / `WideMultiRegReturn`）、Pillar 4（`ShapeErasureTable`）、Pillar 6（`-Z kfrc-no-unwind-mir`）** 深度协同，在保持链接器 `--gc-sections` 与 Unwind/CFI 合法性的前提下，压缩冷路径编译耗时与 `.text` 体积。

---

## 1. 现状审计：为什么 `cfg v2` 的分层与体积控制还不够彻底？

检查当前 `feat/cfg-v2` 代码库可见三处明显断层：

1. **中端假分层（[crates/kfrc-cfg-opt/src/lib.rs](../../../crates/kfrc-cfg-opt/src/lib.rs)）**：
   - `classify_opt_tier` 已区分 `OptTier::{ColdGlue, Standard, HotCompute}`，但仅影响 `max_forward_rounds`（1 / 3 / N）。
   - 即便函数被判定为 `ColdGlue`（如 `Display::fmt`、错误构造、drop 慢路径），依然必须跑完 `analyze_cfg_and_escapes` → `early_sroa` → `solve_combined_lattice` → `fused_forward_reduce` → `devirt` → `memcpyopt` → `abi_lower` → `post_lir`（含 `fsched`）。
2. **后端零分层（[crates/kfrc-cfg-x64/src/lib.rs](../../../crates/kfrc-cfg-x64/src/lib.rs)）**：
   - `lower_to_x86_64` 对所有函数一视同仁执行完整 `select_instructions` → `ra_bridge::to_ra_func` → `Wimmer` SSA 活跃区间构造与着色 → 全套 `post_ra` peepholes → 编码。
3. **泛型去重时机过晚 & `summary/merge.rs` 存在吞吐瓶颈**：
   - `Shomvel/rustc` 已实现 Pillar 4 `ShapeErasureTable`（预单态化擦除），但 `cfg_backend.rs` 尚未接入，所有重复泛型仍先做完 MIR 转换再进后端；
   - [crates/kfrc-cfg-ir/src/summary/merge.rs](../../../crates/kfrc-cfg-ir/src/summary/merge.rs) 虽已具备基础参数化合并（`HoleValue::{Scalar, SymAddr, Symbol}` + `CanonView` + rodata descriptor），但受限于 `abi_arg_regs <= 6`、单 crate 作用域以及未剥离冷路径 `Location`/行号差异等原因，在 Top-50/Ripgrep 上的 `.text` 压缩率远未打满。

---

## 2. `CompileTier` 统一分级协议（`kfrc-cfg-ir` + `kfrc-cfg::program` + Pillar 1/4）

在 `kfrc-cfg-ir::ir::Function` 新增持久化字段 `pub compile_tier: CompileTier`，由 `ProgramGraph` 统一赋值，取代当前 `kfrc-cfg-opt` 内部分裂的 `OptTier` 与 `FuncTier`：

```rust
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CompileTier {
    /// Tier 0 (V8 Sparkplug / TPDE 范式): 最小单遍清理 + 极速流式生成 + 体积压缩优先 -> .text.cold.<sym>
    Tier0Cold = 0,
    /// Tier 1 (V8 Maglev / LLVM -Os 范式): 有界单趟规范化 + 紧凑代码生成 -> .text.<sym>
    Tier1Warm = 1,
    /// Tier 2 (V8 Turboshaft + LLVM -O3 范式): 全量 PEA/SCEV/VPlan/热循环优化 -> .text.hot.<sym>
    Tier2Hot = 2,
}
```

### 2.1 前置单态化拦截（`Shomvel/rustc` 轨道专属提速）

在进入 `convert` 构建 `kfrc-body::Body` 之前，增加两道零拷贝拦截门（Stock `rustc` 轨道自动跳过）：
1. **Pillar 4 `ShapeErasureTable` 预拦截**：若 `probe(instance)` 返回 `ShapeErasureResult::AliasOf(canonical)`，直接登记 `ShapeAliasExport`（未取地址发符号别名，`address_taken` 发 5B `jmp` thunk），**跳过全部 MIR→S-IR→L-IR→x64 流水线**。
2. **Pillar 1 `LazyMonoGraph` 按需拉取**：先转换 `roots` 与非延迟热函数，在轻量常量折叠与去虚化剪掉死分支后，再按 `demanded_live` 拉取真正存活的 `deferred` 泛型实例；对 `is_cold_only == true` 的实例直接打上 `CompileTier::Tier0Cold` 种子标签。

### 2.2 静态 + 调用图冷热传播分级规则

`ProgramGraph` 在构建完调用图后执行 O(V+E) 传播（Fat LTO 跨全程序，Thin/非 LTO 限于当前 crate，可选叠加 Sample-PGO）：

1. **强制 `Tier0Cold`（目标覆盖 45%–60% 函数）**：
   - 来自 Pillar 1 的 `is_cold_only == true` 种子；
   - 带有 `#[cold]` 属性，或符号匹配 panic / unwrap / format / error 路径（`panicking::`、`fmt::Display::fmt`、`fmt::Debug::fmt`、`unwrap_failed`、`slice_index_fail`）；
   - `summary.is_cold_heavy_slowpath == true` 且非主热点入口；
   - **调用图冷传染**：所有内部调用点均位于调用者的 `is_cold == true` 基本块内且非外部导出根符号；
   - 纯转发 thunk / 单个尾调用 / `drop_in_place` 胶水。
2. **升级 `Tier2Hot`（严格控制在总函数数 5%–15%）**：
   - `func.has_loops == true`（可由 Pillar 3 `FuncFlags::HAS_LOOPS` 直接提供）且非 `Tier0Cold`；
   - 带有非 baseline `#[target_feature]`（AVX2 / AVX-512 / F16C / SHA / AES / PCLMUL）；
   - 位于某 `Tier2Hot` 函数的热循环调用点上且未被内联的剩余 callee；
   - 若开启 Sample-PGO：命中前 95% 采样热度的任意函数强制升级为 `Tier2Hot`，零采样且非极小入口的函数降级为 `Tier0Cold`。
3. **默认 `Tier1Warm`**：其余普通无循环业务逻辑函数。

---

## 3. Tier 0：`ColdGlue` 极速流式压缩通道

Tier 0 的原则：**放弃运行速度，追求极低编译耗时与严格受控的紧凑 `.text.cold` 体积**。

### 3.1 中端旁路与“体积防膨胀”最小清理线

> [!NOTE]
> **为什么 Tier 0 不能完全零清理裸降 MIR？**
> Rust MIR 降级后的原始 S-IR 包含大量临时 `Copy`、死指令与单块单用途值。如果完全不做任何清理直接把所有值落到 `[rbp - off]` 栈槽，每条指令长度和条数反而比优化后**更膨胀**。

因此 Tier 0 跳过全部昂贵分析（`early_sroa`、`solve_combined_lattice`、`CopyingPhase`、`devirt`、`memcpyopt`、`loops`、`idioms`、`fsched`），仅跑固定 **O(N) 极速单遍合法化**：
1. **单遍轻量清理**：`Copy` 穿透（resolve copy chain）+ 跳过 `is_dead()` 指令 + 标记同块单用途标量值（`local_single_use`）；
2. **最小降级**：`abi_lower`（降级 `MakeAggregate`/`MakeVariant`/`BoundsCheck`/`HeapAlloc`/`HeapFree`/`CopyBytes`）+ `legalize_i128` + `LirFunction::try_seal`。
3. **不变量**：Tier 0 产出仍是经过 `try_seal` 校验的合法 `LirFunction`，绝不引入第二套后端 IR。

### 3.2 `kfrc-cfg-x64::fast_lower_cold(&LirFunction)` 单遍流式代码生成

参考 **V8 Sparkplug** 与 **TPDE**，为 Tier 0 新增轻量下沉入口（约 600–800 行，复用 `codegen::encode` 与 `CallLayout`）：

1. **固定栈帧槽 + 块内局部寄存器缓存（Zero Interval Construction）**：
   - 跨基本块存活的 `ValueId` 直接分配固定 `[rbp - off]` 槽位；
   - 块内维护 4–6 个 scratch GPR + 4 个 XMM 局部缓存，`local_single_use` 值全程透传物理寄存器不落栈（避免无谓栈读写膨胀），遇 `Call` 刷回；
   - 完全跳过 `ra_bridge::to_ra_func`、活跃区间构建、Wimmer 树扫描与多轮 `post_ra`。
2. **以 Pillar 2 `ColdPreserveMost` 取代高风险 Prologue/Epilogue Millicode**：
   - 原先构想的“共享序言/尾声 Millicode（`call __kfrc_save_csN`）”会修改 `rsp` 返回地址并破坏栈回溯/CFI，工程风险高且在 `panic=unwind` 下极难正确维护；
   - 改为消费 `Shomvel/rustc` **Pillar 2 `InternalCallingConv::ColdPreserveMost`**（限定内部、非 `address_taken` 且 `nounwind` 函数）：热函数调用冷函数无需任何 caller-saved spill/reload，冷函数自身只需紧凑保存实际用到的寄存器，同时改善热端运行速度和冷端体积。
3. **共享 Panic / Bounds-Check Cold Trampoline（受 Pillar 6 `nounwind` 门控）**：
   - 在 `func.nounwind == true`（`-C panic=abort` / Pillar 6 `-Z kfrc-no-unwind-mir`）下，同一 crate 内所有 `BoundsCheck` / `unwrap` 失败点不再在每个函数体内展开参数装载与完整调用序列，收缩为单条 `ud2`（2B）或 `jmp __kfrc_bounds_trap`（5B）。

### 3.3 审计并增强 `summary/merge.rs`（与 Pillar 4 分工协作）

在 `Pillar 4 ShapeErasureTable` 先拦截掉物理布局同构的泛型副本后，对残余 Tier 0/1 温冷函数启用增强版 [crates/kfrc-cfg-ir/src/summary/merge.rs](../../../crates/kfrc-cfg-ir/src/summary/merge.rs)：

1. **先审计现有 `merge.rs` 瓶颈**：排查为何现有 `HoleValue::{Scalar, SymAddr, Symbol}` + `CanonView` 在 Top-50/Ripgrep 上未充分压缩 `.text`，重点解除三处限制：
   - 放宽 `abi_arg_regs <= 6` 限制：当差异孔位 `> 2` 或寄存器参数已满时，统一打包进只读 `.rodata` 描述符结构体，仅用 1 个额外指针寄存器传入；
   - 将合并视野从单 crate 扩展到 `ProgramGraph` 全 LTO 阶段（Thin/非 LTO 下自动回退为单 crate 合并）；
   - 将 `core::panic::Location` 常量指针纳入 `HoleValue::SymAddr` 参数化抽离，合并成百上千个仅行号不同的 `unwrap`/`expect`/`index_fail` 冷函数。
2. **函数指针身份安全护栏**：仅当 `!address_taken` 时合并为直接符号别名；对 `address_taken` 符号保留最小 5B–14B 唯一入口 thunk，严格保证 `fn_a as usize != fn_b as usize`。

---

## 4. Tier 1：`Warm` 紧凑平衡通道（对标 V8 Maglev + LLVM `-Os`）

Tier 1 覆盖约 35%–45% 的无循环常规函数，目标是在**不膨胀 `.text`** 的前提下拿到绝大多数抽象消除收益：

- **中端策略**：
  - 跑 **Phase 1 Lite**（跳过复杂 PEA 循环重走）+ 至多 2 轮 `CopyingPhase` + **Phase 3 Cleanup**；
  - `InlinePolicy` 采用 **体积中性预算**：仅允许 `is_free`（净增长 ≤ 4）、`is_sole`（零净增长）、或能触发 Pillar 7 去虚化/显著常量折叠的调用点，严禁复制中型多调用点 callee；
  - 跳过 `loops`（无循环）、`tagsplit`、`peel` 与展开；运行轻量 `dse` + `store_coalesce`。
- **后端策略**：
  - 走 **逆 RPO DAG 模式匹配 ISel**（见 [backend-core-upgrades.md](backend-core-upgrades.md) §3），单指令融合 SIB / RMW / `movzx [mem]`（指令更短，兼顾体积与速度）；
  - 走 **快速 Wimmer RA + `TiedDef` + Pillar 2 `WideMultiRegReturn` / `IpraClobberMask`**（关闭复杂频率分裂）；
  - 发射至标准 `.text.<sym>` 节，不额外插入 16B/32B 对齐 padding。

---

## 5. Tier 2：`Hot` 极致性能通道（对标 V8 Turboshaft + LLVM `-O3` / BOLT）

Tier 2 严格控制在总函数数 5%–15%，允许投入深度分析而不拖慢整体编译：

- **中端**：
  - 完整 **Phase 1 Reducer Stack**（两阶段 **PEA 虚拟对象 + 分配下沉**、Pillar 3 `AliasDomain`/`owned_move_params`、Pillar 7 `ClosedChaTable` 去虚化、全图 IPSCCP、热循环 `InlinePolicy`）；
  - 完整 **Phase 2 Loop Engine**（**Pillar 5 `SemanticOpsStore`** + **轻量 SCEV** → 通用 BCE/LSR + **Loop-Carried Perceus** + **VPlan 向量化** + 可选 AVX2/AVX-512 `.init_array` 多版本派发）。
- **后端**：
  - 完整 **逆 RPO DAG 模式匹配 ISel**（含 BMI2 / VEX / EVEX / RMW 融合）；
  - **Wimmer RA + `TiedDef` + Pillar 2 `ColdPreserveMost`/`WideMultiRegReturn`/`IPRA` + 频率加权驱逐**；
  - **热冷基本块跨段拆分（受 `nounwind` 门控）**：热块发射至 `.text.hot.<sym>`（内层最热循环头 `align 16`），函数内 `is_cold` 块在 `func.nounwind == true` 时剥离至 `.text.cold.<sym>`（符号 `<sym>.cold`），在 `panic=unwind` 下回退至同节末尾排布。

---

## 6. 前缀分节 ELF 发射与 `kfrc-object` 契约（保留 `--gc-sections`）

> [!IMPORTANT]
> 当前 [crates/kfrc-object/src/lib.rs](../../../crates/kfrc-object/src/lib.rs) 为每个函数生成独立节 `.text.<symbol_name>` 以保证链接器 `--gc-sections` 死代码回收。**绝不可把不同函数合并到单一 `.text.hot` / `.text.cold` 整节中，否则会破坏链接器 GC 导致体积反弹。**

在 `kfrc-object` 中为 `ObjectFunction` 新增 `pub section_tier: CodeSectionTier`，发射**带前缀的逐函数独立节**：

| `CodeSectionTier` | ELF 节名格式 | 链接器分组与 `--gc-sections` 效果 |
| :--- | :--- | :--- |
| `Hot` | `.text.hot.<symbol>` | `lld` / `mold` / `ld.bfd` 自动将全程序 `.text.hot.*` 聚合紧排在热页（适配 Zen 4 32KB L1I / µop-cache），未引用热函数仍可被 `--gc-sections` 精确回收 |
| `Normal` | `.text.<symbol>` | 保持与现有 `cfg v2` 完全兼容的默认行为 |
| `Cold` | `.text.cold.<symbol>` | `Tier0Cold` 函数、Tier 2 剥离出的 `nounwind` 冷块（`<symbol>.cold`）与共享 Panic Stub 统一沉降到冷页，零污染热工作集且保留完整 GC |

**Unwind / `.eh_frame` 门控原则**：
- 在 `Shomvel/rustc` **Pillar 6（`-C panic=abort` + `-Z kfrc-no-unwind-mir`）** 下，`nounwind` 函数无需 unwind 清理路径，可安全启用跨段 `<sym>.cold` 剥离与 `ColdPreserveMost`；
- 对仍需 `panic=unwind` 的函数，保持标准 SysV 栈帧与同节冷块后置，待 `kfrc-object` 补齐多 FDE `.eh_frame` 发射契约后再开放跨段拆分。
