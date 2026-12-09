# 分阶段迁移路线、Soundness 护栏与双轨 Zen 4 验收门禁

> 返回总览：[Backend v3 架构总览](README.md) · 前置文档：[`Shomvel/rustc` Co-Design 接线协议](rustc-codesign.md) · [物理三层后端管线](tiered-pipeline.md) · [MIR 语义堆消除与 PEA](mir-heap-pea.md) · [核心后端升级](backend-core-upgrades.md)

本文档定义 `Backend v3` 从当前 `feat/cfg-v2` + `Shomvel/rustc` Wave 3 基线演进的 **5 个低爆炸半径、独立可验收里程碑（M1 → M5）**（以及 1 个远期 Fork-Only 里程碑 M6）、逐 Crate 影响矩阵、10 条 Soundness 护栏清单（S1–S10），以及 **Stock `rustc` / `Shomvel/rustc` 双轨** Zen 4 量化验收门禁。

---

## 1. 分阶段里程碑规划（拆小变更半径，按 ROI 递进）

原则：**每个里程碑严格隔离变更边界（前后端接线 / 纯后端 / 纯中端 / 语义堆消除 / 循环向量化），独立可合入、独立可 A/B 消融，且不引发其他维度不可控回退。**

```mermaid
flowchart LR
    B["cfg-v2 + Shomvel/rustc Wave 3 基线"] --> M1["M1: Co-Design 接线 (P1/P2/P4/P6) + 物理三层管线 + 前缀分节"]
    M1 --> M2["M2: 纯后端 — V8 逆序 DAG ISel + Wimmer TiedDef + IPRA"]
    M2 --> M3["M3: 纯中端 — 静态 3-Phase Reducer Stack + P7 CHA + 全图 IPSCCP"]
    M3 --> M4["M4: MIR 语义堆消除 — P3 AliasDomain/HeapAlloc + 两阶段 PEA + Loop Perceus"]
    M4 --> M5["M5: Tier 2 向量化 — P5 SemanticOps + 轻量 SCEV + VPlan + CPUID 多版本"]
    M5 -.->|"Future (Fork-Only)"| M6["M6: Shomvel/rustc layout_of 闭世界热冷字段重排"]
```

### Milestone 1：Co-Design 接线（P1/P2/P4/P6）+ 物理三层管线与前缀分节（最高 ROI）

- **交付内容**：
  1. 在 `kfrc-cfg-ir` 与 `kfrc-cfg::program::graph` 统一 `CompileTier::{Tier0Cold, Tier1Warm, Tier2Hot}`，并在 `dod_bridge.rs` 接通 `Shomvel/rustc` **Pillar 1（`LazyMonoGraph` 按需单态化 + `is_cold_only` 种子）**与 **Pillar 4（`ShapeErasureTable` 预单态化擦除与 `ShapeAliasExport`）**。
  2. 在 `kfrc-cfg-x64` 新增 `fast_lower_cold`：Tier 0 走**轻量单遍清理（Copy 穿透 + 死指令剔除 + 局部单用途值直传寄存器）**→ `abi_lower` → `LirFunction::try_seal` → 极速流式生成 + 共享 Panic Trap Stub（受 **Pillar 6 `nounwind`** 门控）。
  3. 接通 **Pillar 2 `ColdPreserveMost` 与 `WideMultiRegReturn`**（仅内部非 `address_taken` 且 `nounwind` 函数），替代高风险 Prologue/Epilogue Millicode。
  4. 审计并放宽 `kfrc-cfg-ir::summary::merge`（放宽 `abi_arg_regs`、`rodata` 多常量描述符、`Location` 常量抽离与全 LTO 视野），作为 Pillar 4 之后的残余冷函数合并兜底。
  5. 扩展 `kfrc-object` 支持 **`.text.hot.<sym>` / `.text.<sym>` / `.text.cold.<sym>` 前缀分节**（完整保留链接器 `--gc-sections`）。
- **变更边界**：不动中端核心优化算法，不动 Wimmer RA 冲突模型；所有 Pillar 均支持 `-Z kfrc-dod=no` 独立 A/B 消融。

### Milestone 2：纯后端升级 — V8 逆序 DAG 模式匹配 ISel + Wimmer `TiedDef` + Pillar 2 IPRA

- **交付内容**：
  1. 将 `kfrc-cfg-x64::isel` 改造为块内逆序 + `use_count` + `effect_epoch` 驱动的 O(N) DAG 模式匹配（SIB 复杂寻址、内存源 ALU/CMP、原地 RMW 更新、`movzx/movsxd [mem]`、`lea` 三操作数、32-bit 零扩展消除）。
  2. 在 `kfrc-cfg-regalloc` 引入 `OperandKind::TiedDef(u8)`，替换 `ra_bridge/operands.rs` 对非交换 SSE2 / SHA-NI / 2-address 整数指令的 `EarlyDef` 误伤；升级短编码 peephole（优先低 8 寄存器避免 REX 字节）。
  3. 接通 **Pillar 2 `IpraClobberMask`**：Kahn CGSCC 自底向上写回精确 `(gpr_mask, xmm_mask)`，调用者侧 `ra_bridge` 收缩 `call_clobber`。
- **变更边界**：**纯后端（`kfrc-cfg-x64` + `kfrc-cfg-regalloc`）**，不动中端 IR/Opt，可直接用 `stress_fuzz.rs` 与 22-crate bit-exact 精准定位任何机器码回归。

### Milestone 3：纯中端架构 — 静态 3-Phase Reducer Stack + Pillar 7 CHA + 全图 IPSCCP

- **交付内容**：
  1. 将 `kfrc-cfg-opt::forward`（~2800 行）与外挂 micro-passes 收口为静态 3-Phase `CopyingPhase` Reducer Stack（零虚调用，消灭 `rewrite_val_everywhere`），支持按 `CompileTier` 静态裁剪。
  2. 在 `dod_bridge.rs` → `ProgramGraph` → `devirt.rs` 接通 **Pillar 7 `ClosedChaTable`**（`Uninhabited` 剪枝、`SingleImpl` 静态去虚化、`SmallImplSet` Tier 2 热循环投机守卫）。
  3. 升级 `module_opt::ipcp` 为 `ProgramGraph` 全图轻量 IPSCCP（常量切片步长、enum tag、静态符号与 Stock `rustc` 轨道 vtable 去虚化兜底），并严格遵守 Fat / Thin / 非 LTO 三态退化契约。
- **变更边界**：**纯中端重构**，不混入 ISel/RA 变动，为 M4 PEA 提供干净的 Phase 1 挂载点。

### Milestone 4：MIR 语义堆分配消除 — Pillar 3 `AliasDomain`/`HeapAlloc` + 两阶段 PEA + Loop Perceus

- **交付内容**：
  1. 在 `dod_bridge.rs` 接通 **Pillar 3 `BorrowckSemanticFacts`**（位级同构 1B `AliasDomainTag(u8)`、`owned_move_params`、`frozen_refs`），在 `kfrc-cfg-ir` 新增 `Function::heap_allocs: Vec<HeapAllocDecl>`（消除 `aux == 1` 魔数），并将未逃逸 `HeapAlloc` 纳入 1B `AliasDomain::unique(0..=62)`。
  2. 在 Phase 1 `CopyingPhase` 落地 **两阶段 / Loop Re-walk `PartialEscapeReducer`**（虚拟对象标量替换、有界 ≤2 轮循环回边重走、冷分支 Allocation Sinking、`nocapture_mask` 联动与 `elidable_std_alloc` 护栏）。
  3. 升级 `loops/heap_opt.rs` 为 Tier 2 **Loop-Carried Perceus** + 128B 自动栈上 scratch（严格限定 `elem_size > 0 && !elem_needs_drop` 及明确释放边界）。
- **变更边界**：仅新增堆消除模块，独立开关可做全量消融与 Miri/UB 边界核查。

### Milestone 5：Tier 2 向量化与微架构释放 — Pillar 5 `SemanticOps` + 轻量 SCEV + VPlan + CPUID 多版本

- **交付内容**：
  1. 在 `dod_bridge.rs` → `convert/` → `loops/` 接通 **Pillar 5 `SemanticOpsStore`**（`ProvenInBoundsHint` 零发射 `BoundsCheck` + `CountedSliceLoop`/`ChunksExactLoop`/`WindowsLoop` 直喂 VPlan）。
  2. 新增 `loops/scev.rs`（轻量仿射 AddRec，兜底手写指针循环）与 `loops/vplan.rs`（借 1B `AliasDomain` 实现零运行时别名检查的通用循环向量化，并统一 `slp.rs`）。
  3. 在 `kfrc-cfg-regalloc` 为 Tier 2 启用频率加权驱逐（与 Stock 轨道外部 `SysV` 冷调用边切分），并落地 `post_ra` `nounwind` 跨段热冷块拆分（`.text.hot.<sym>` / `.text.cold.<sym>`）与内层热循环头 16B 对齐。
  4. 落地 `.init_array` + `Weak { hidden: true }` `__kfrc_cpu_caps` 初始化与 Hot 循环 AVX2 / AVX-512 自动多版本派发（配 `BlockFeatureGate` 验证与 System V ABI `vzeroupper`）。

### Future / Milestone 6（Fork-Only 探索项，不阻塞主线）

- 在 `Shomvel/rustc` 的 `rustc_ty_utils::layout_of` 阶段（结合 `WorkspaceCtxt` 闭世界可见性与 Sample-PGO 字段热度表）探索前置 `repr(Rust)` 死字段消除（DFE）与热冷字段打包；明确不在后端 `ProgramGraph` 事后改写已固化偏移。

---

## 2. 逐 Crate 影响矩阵

所有改动严格维持核心 6 个 Crate 的 **零外部依赖** 与 **`#![forbid(unsafe_code)]`** 不变量：

| Crate / 仓库 | 主要新增 / 修改模块 | 关键契约变更 |
| :--- | :--- | :--- |
| `Shomvel/rustc`（`kfrc-dod-1.94.1`） | `compiler/rustc_kfrc_dod/src/{semantic_ops.rs, borrowck_facts.rs}` | 补充基于 `LangItem` 的 `HeapAllocKind`/`elem_needs_drop` 标注；复用已落地的 Pillars 1/2/3/4/5/6/7/13（零新增重型侵入补丁） |
| `rustc_codegen_kfrc` | `dod_bridge.rs`, `cfg_backend.rs`, `convert/`, `inmem_lto.rs`, `allocator.rs` | 扩展 `DodFunctionHints` 与 `CrateDodContext` 接通全部 8 大 Pillar（Stock `rustc` 保持 no-op）；接入 Pillar 1/4 预拦截与 Pillar 5 `ProvenInBounds` 零发射；支持 `__kfrc_cpu_caps` weak shim |
| `kfrc-body` | `lib.rs` | 扩展 `HeapAllocDecl` / `CallingConv`（`ColdPreserveMost` / `WideMultiRegReturn`）与 `CodeSectionTier` 元信息，保持前向兼容 |
| `kfrc-cfg-ir` | `ir/opcode.rs`, `alias.rs`, `summary/mod.rs`, `summary/merge.rs`, `verify.rs` | 新增 `Function::heap_allocs`（维持 1B `AliasDomain(u8)` 零膨胀）；统一 `CompileTier`；放宽 `summary/merge.rs`；在 `verify.rs` 新增 `BlockFeatureGate`、`TiedDef`、`ColdPreserveMost`/`nounwind` 校验 |
| `kfrc-cfg-opt` | `phase.rs`, `reducers/pea.rs`, `devirt.rs`, `loops/scev.rs`, `loops/vplan.rs`, `loops/heap_opt.rs`, `module_opt/ipcp.rs` | 静态 3-Phase `CopyingPhase`；两阶段/Loop Re-walk `PartialEscapeReducer`；Pillar 7 CHA 消费 + 全图 IPSCCP；Pillar 5 + 轻量 SCEV + VPlan + Loop Perceus |
| `kfrc-cfg-regalloc` | `ir.rs`, `allocator.rs`, `scan.rs`, `recolor.rs` | 新增 `OperandKind::TiedDef(u8)`；消费精确 `IpraClobberMask`；Tier 2 频率加权驱逐与外部 `SysV` 冷调用边切分 |
| `kfrc-cfg-x64` | `fast_lower_cold.rs`, `isel/block.rs`, `isel/match_dag.rs`, `ra_bridge/operands.rs`, `post_ra/`, `codegen/runtime.rs` | Tier 0 极速通道 + 共享 Panic Trap Stub；`ColdPreserveMost`/`WideMultiRegReturn` ABI 发射；逆序 DAG ISel；`TiedDef` 接入；`nounwind` 跨段热冷拆段 + `.init_array` CPUID 多版本 + `vzeroupper` |
| `kfrc-cfg` | `pipeline.rs`, `program/graph.rs`, `program/shard.rs` | 编排 `CompileTier`、Fat/Thin/非 LTO 三态退化、Pillar 7 CHA、全图 IPSCCP、CGSCC IPRA 回写与跨 crate 合并 |
| `kfrc-object` | `lib.rs` | 支持 `.text.hot.<sym>` / `.text.<sym>` / `.text.cold.<sym>` 前缀分节（保 `--gc-sections`）、`.init_array` 发射与跨节重定位 |

---

## 3. Soundness 雷区与强制护栏清单（S1–S10）

下列 10 条红线必须作为硬契约写入实现与 `verify.rs`：

| 编号 | 雷区模块 | 潜在 Soundness 漏洞 | 强制护栏（代码级不变量） |
| :--- | :--- | :--- | :--- |
| **S1** | **PEA / 堆消除** | 消除非标准分配器副作用、丢失 OOM 契约或指针唯一性（`ptr::eq` / `PtrToInt`） | 仅允许消除 `elidable_std_alloc == true` 且常量小尺寸（`<= 256B`）、未暴露给 `PtrToInt`/`PtrCmp`/外部未知调用的 `HeapAlloc` |
| **S2** | **PEA 循环回边与分配下沉** | 单遍前向 RPO 漏判循环体内逃逸或字段修改，或把循环外分配下沉进循环体 | 循环头强制采用有界 Loop Re-walk（上限 2 轮，未收敛或循环体内逃逸一律回退 preheader 物化）；严格检查 `materialize_bb.loop_depth <= orig_alloc_bb.loop_depth` |
| **S3** | **Loop-Carried Perceus** | ZST 除零/无意义复用、非 `Copy` 元素漏 `drop_in_place`、或早退/unwind 内存泄漏 | 严格限定 `elem_size > 0 && !elem_needs_drop` 且循环体 `nounwind`（或可枚举唯一 unwind pad 释放边界）；128B 栈上 scratch 退出前必检 `buf_ptr != slot` |
| **S4** | **逆序 ISel RMW / Load 折叠** | 将 `Load(addr)` 折叠到更晚指令时，中间存在可能别名写入 `addr` 的 `Store`/`Call` | 块内单遍维护 `effect_epoch`；跨 `Call`/`Fence` 或非 disjoint 1B `AliasDomain` 的 `Store` 一律禁止跨界折叠 |
| **S5** | **Wimmer `TiedDef(lhs)`** | 非交换指令下 `dst == rhs`，或 `lhs` 仍活跃却被原地覆写 | `TiedDef(lhs)` 强制 `dst` 与所有 `j != lhs` 的 `Use` 冲突；仅 `reg(dst) == reg(lhs)` 原地发射，否则插入 `mov dst, lhs` 且此时已保证 `dst != rhs` |
| **S6** | **CPUID AVX2/AVX-512 多版本** | 缺 OS XSAVE 校验、多 crate 重复定义符号、`no_std` 无初始化或 SSE/AVX 切换惩罚 | `__kfrc_cpu_caps` 与 `.init_array` 构造器用 `Weak { hidden: true }` 去重，执行 `cpuid` + `xgetbv` 双校验；`no_std` 静态禁用；`verify.rs` 校验 `BlockFeatureGate` 支配关系；在返回/外部非 AVX 调用前插 `vzeroupper` |
| **S7** | **Pillar 4 擦除 & `summary/merge.rs`** | 合并后函数指针相等性（`fn_a as usize == fn_b as usize`）语义改变 | 对 `address_taken` 符号保留唯一 5B–14B `jmp` thunk，保证地址唯一性；`ShapeErasure` 对 ZST/Closure/dyn/const 注入 `nominal_salt` 防止误合并 |
| **S8** | **静态工程守卫与 1B `AliasDomain`** | 引入第三方 crate、`unsafe`、非确定性 `HashMap`、或撑破 16B `InstRec` | 扩展 [scripts/check_static_guards.sh](../../../scripts/check_static_guards.sh) 覆盖全部新增模块与 `size_of::<InstRec>() == 16` / `size_of::<AliasDomain>() == 1` 编译期静态断言 |
| **S9** | **`Shomvel/rustc` 双轨等价红线** | 某个 Co-Design Pillar 事实过强导致错编，或破坏 Stock `rustc` 兼容构建 | CI 强制覆盖 Stock `rustc` 构建、`Shomvel/rustc` (`-Z kfrc-dod=no`) 与 `Shomvel/rustc` (`-Z kfrc-codesign`) 三轨编译，22-crate 与 Ripgrep 输出必须逐字节一致 |
| **S10** | **Unwind/CFI 与前缀分节 `--gc-sections`** | 跨段冷块拆分或 `ColdPreserveMost` 破坏 `panic=unwind` 栈展开，或整段合并破坏链接器 GC | `ColdPreserveMost`、跨段 `<sym>.cold` 剥离与共享 Panic Stub 严格受 `nounwind`（Pillar 6）门控；`kfrc-object` 必须发逐函数 `.text.{hot,cold}.<sym>` 前缀节 |

---

## 4. Zen 4 双轨四象限量化验收门禁

每个里程碑合入前必须在真实 Zen 4 Linux 基准环境运行完整回归套件（严禁仅凭微基准放行）：

### 4.1 正确性红线（一票否决）

1. `KFRC_VERIFY=1` 下 **Top-50 生态 crate 50/50 零验证错误**（Stock 与 `Shomvel/rustc` 双轨均通过）。
2. **22-crate 真实业务套件 22/22 与 stock `rustc 1.94.1`（LLVM `-O3`）逐字节输出一致（bit-exact）**。
3. **Ripgrep 15.2.0 端到端 5/5 搜索场景输出与退出码逐字节一致**。
4. `kfrc-cfg-regalloc` 模糊压力测试（[stress_fuzz.rs](../../../crates/kfrc-cfg-regalloc/src/tests/stress_fuzz.rs)）新增 `TiedDef` + `IpraClobberMask` + 频率加权驱逐随机图验证零失败。
5. 新增两阶段 PEA（含循环回边）/ SCEV / VPlan / `fast_lower_cold` / `ColdPreserveMost` / `WideMultiRegReturn` 定向单元测试，以及 CPUID 强制降级测试（模拟无 AVX2/AVX-512 掩码，确认回退 SSE2 逐字节一致）。

### 4.2 双轨性能与体积验收矩阵（vs Stock `rustc 1.94.1` LLVM `-O3`）

| 验收指标 | 基线（`cfg-v2` / `Shomvel/rustc` W3） | M1 门禁 | M2 门禁 | M3 门禁 | M4 门禁 | M5 最终门禁 |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| **Top-50 编译 wall（Stock `rustc` 轨道）** | `0.716×` | `<= 0.62×` | `<= 0.62×` | `<= 0.60×` | `<= 0.60×` | **`<= 0.58×`** |
| **Ripgrep 编译 wall（Stock `rustc` 轨道）** | `0.780×` | `<= 0.68×` | `<= 0.67×` | `<= 0.66×` | `<= 0.66×` | **`<= 0.65×`** |
| **多 Crate 编译 wall（`Shomvel/rustc` `WorkspaceCtxt` 轨道）** | `0.262×` (10-crate `-O3`) | `<= 0.25×` | `<= 0.25×` | `<= 0.24×` | `<= 0.24×` | **`<= 0.23×`（4.3×+ 提速）** |
| **Top-50 `.text` 体积（Stock / `Shomvel/rustc`）** | `1.266×` | `<= 0.85×` / `<= 0.78×` | `<= 0.65×` / `<= 0.60×` | `<= 0.63×` / `<= 0.58×` | `<= 0.62×` / `<= 0.57×` | **`<= 0.60×` / `<= 0.55×`** |
| **Ripgrep `.text` 体积（Stock / `Shomvel/rustc`）** | `1.370×` | `<= 0.88×` / `<= 0.80×` | `<= 0.68×` / `<= 0.62×` | `<= 0.66×` / `<= 0.60×` | `<= 0.65×` / `<= 0.59×` | **`<= 0.63×` / `<= 0.58×`** |
| **22-crate 运行 cycles geomean** | `1.618×` | `<= 1.55×` | `<= 1.28×` | `<= 1.18×` | `<= 1.05×` | **`<= 1.00×`** |
| **22-crate 运行 wall geomean** | `1.452×` | `<= 1.40×` | `<= 1.20×` | `<= 1.12×` | `<= 1.03×` | **`<= 0.98×`** |
| **优势负载（SIMD/堆密集）cycles** | `1.3×–2.1×` | `<= 1.45×` | `<= 1.20×` | `<= 1.10×` | `<= 0.92×` | **`0.50×–0.72×`（`1.4×–2.0×` 速度）** |

> 完整门禁脚本与静态守卫检查见 [scripts/verify_all.sh](../../../scripts/verify_all.sh) 与 [scripts/check_static_guards.sh](../../../scripts/check_static_guards.sh)。
