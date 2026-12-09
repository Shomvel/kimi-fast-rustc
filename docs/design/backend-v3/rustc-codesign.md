# `backend v3` × `Shomvel/rustc` Co-Design 接线协议与双轨降级规范

> 返回总览：[Backend v3 架构总览](README.md) · 关联文档：[物理三层后端管线](tiered-pipeline.md) · [MIR 语义堆消除与 PEA](mir-heap-pea.md) · [核心后端升级](backend-core-upgrades.md) · [分阶段迁移路线](migration-roadmap.md)

本文档定义 `kimi-fast-rustc` 的 **Backend v3** 如何与深度 DOD/Co-Design 分支 **`Shomvel/rustc`（`kfrc-dod-1.94.1`）** 零拷贝合龙，同时严格保持对 **Stock `rustc 1.94.1`** 的双轨兼容与优雅降级，并明确 Fat LTO / Thin / 非 LTO（增量）三态退化契约。

---

## 1. 现状诊断：为什么必须打通 `Shomvel/rustc` Co-Design？

1. **后端单独优化存在 Amdahl 编译墙钟天花板**：
   - 在 Stock `rustc 1.94.1` 下，`cfg v2` 后端 CPU cycles 已是 LLVM 的 **`0.480×`**（Ripgrep `0.455×`），但整体冷编译 wall 仍是 **`0.716×`**（Ripgrep `0.780×`）——剩余大头在 `rustc` 前端（词法/语法/typeck/borrowck/metadata）与跨 crate 边界。
   - 与此同时，`Shomvel/rustc`（`kfrc-dod-1.94.1` Wave 3，`kfrc-server` + `WorkspaceCtxt`）搭配 `kfrc-cfg` 在 10 个真实生产 crate（`x86_64-unknown-linux-gnu` 全量 `.rlib` `-O3`）上已实测 **`448.91 ms` vs Official PGO+BOLT `1.94.1` LLVM `-O3` `1712.17 ms`（`3.81×` / `0.262×` wall）**。
2. **`Shomvel/rustc` 已有 8 大 Co-Design Pillar，当前仅消费不到 15%**：
   - `Shomvel/rustc` 已在 `compiler/rustc_kfrc_dod/` 落地 Pillars **1, 2, 3, 4, 5, 6, 7, 13**（经 `tcx.kfrc_dod` 零拷贝暴露）。
   - 当前 [crates/rustc_codegen_kfrc/src/dod_bridge.rs](../../../crates/rustc_codegen_kfrc/src/dod_bridge.rs) 仅消费了 Pillar 3 的 `deref_arg_bytes` / `has_loops` / `non_null` / `non_zero` 以及读取了 `is_cold_preserve_most`，尚未把 `LazyMonoGraph`、`ShapeErasureTable`、`WideMultiRegReturn`、`ColdPreserveMost`、`IpraClobberMask`、`AliasDomainTag`、`SemanticOpsStore` 与 `ClosedChaTable` 接进 `kfrc-cfg` 后端。
3. **前后端协同可消除多项高风险后端猜测**：
   - 由前端直接传递物理形状去重、借用别名、切片边界证明、闭世界 CHA、内部 CallingConv 与 `nounwind` 事实，不仅显著减少后端编译耗时，还彻底取代高风险的后端猜测（如盲目匹配符号名、高风险 Millicode CFI、后端硬改已固化的结构体布局）。

---

## 2. 双轨架构契约（`cfg(feature = "kfrc-dod-fork")`）

`rustc_codegen_kfrc` 必须始终保持**零破坏双轨构建**：

| 维度 | **`Shomvel/rustc` Co-Design 轨道（主战路径）** | **Stock `rustc 1.94.1` 兼容轨道（回退路径）** |
| :--- | :--- | :--- |
| **编译开关** | `--features kfrc-dod-fork` + `-Z kfrc-codesign` | 默认无 feature（`dod_bridge.rs` 编译为零开销 no-op） |
| **编译速度口径（vs LLVM `-O3`）** | 端到端冷编译 wall **`<= 0.25×–0.28×`（3.5×–4× 提速）**（配合 `kfrc-server` + `WorkspaceCtxt`） | 后端 CPU cycles `<= 0.30×`，受前端 Amdahl 限制，端到端 wall 务实目标 **`<= 0.58×`（Top-50）/ `<= 0.65×`（Ripgrep）** |
| **ABI 与去重** | 启用 Pillar 1/2/4（`LazyMono`、`ColdPreserveMost`、`WideMultiRegReturn`、`IPRA`、`ShapeErasure`） | 标准 `SysV` ABI + 后端 `summary/merge.rs` 兜底 |
| **语义与向量化** | 零拷贝直通 Pillar 3/5/7（`AliasDomainTag`、`ProvenInBounds`、`SemanticOp`、`ClosedChaTable`） | 后端 `analyze_cfg_and_escapes` + 轻量 `scev.rs` + 全图 IPSCCP 兜底 |
| **语义一致性护栏** | 同一程序在 `kfrc-dod=yes`、`kfrc-dod=no`、Stock `rustc` 与 Stock LLVM `-O3` 下输出必须 **bit-exact 一致** | 同左 |

---

## 3. `Shomvel/rustc` 8 大 Pillar × `Backend v3` 精确接线矩阵

| Pillar | `Shomvel/rustc` 数据结构（`compiler/rustc_kfrc_dod/src/`） | `kimi-fast-rustc` 消费方 | 精确行为契约 |
| :--- | :--- | :--- | :--- |
| **Pillar 1：按需单态化** | `lazy_mono.rs`：`LazyMonoGraph`（`roots` / `deferred` / `is_cold_only` / `demanded_live`）+ `-Z kfrc-flat-mono` | `cfg_backend.rs`、`ProgramGraph` | 1. 优先只转换 `roots` 与可达热项，常量折叠剪掉的分支对应的 `deferred` 泛型实例**跳过 `extract_body` 与 S-IR 构建**；<br>2. `is_cold_only == true` 直接标记为 `CompileTier::Tier0Cold` 种子，跳过后端冷传播重复推导。 |
| **Pillar 2：内部 ABI 与 IPRA** | `internal_abi.rs`：`InternalCallingConv::{StandardSysV, WideMultiRegReturn, ColdPreserveMost}`、`IpraClobberMask` | `dod_bridge.rs` → `kfrc-cfg-ir::CallingConv` → `kfrc-cfg-x64` / `kfrc-cfg-regalloc` | 1. 仅限**非导出、非 FFI、非 `address_taken` 的内部 `extern "Rust"` 函数**；<br>2. **`ColdPreserveMost`**（且 `nounwind`）：被调冷函数保存除 `rax/r11` 外所有 GPR，热循环调用慢路径（如 `grow_one`）**0 caller-saved spill**；<br>3. **`WideMultiRegReturn`**：24–48B 聚合体/`Result<T, E>` 走最多 6 GPR (`rax,rdx,rcx,rsi,rdi,r8`) + 2 XMM 直接返回，消除 `sret` 栈槽；<br>4. **`IpraClobberMask`**：Kahn CGSCC 自底向上完成物理 RA 后写回真实 `(gpr_mask, xmm_mask)`，调用者侧 RA 精确收缩 `call_clobber`。 |
| **Pillar 3：零拷贝借用事实** | `borrowck_facts.rs`：`AliasDomainTag(u8)`、`FuncFlags(u16)`、`ValueFactCompact`、`deref_arg_bytes`、`owned_move_params`、`frozen_refs` | `dod_bridge.rs` → `kfrc-cfg-ir::build` → `PartialEscapeReducer` | 1. `AliasDomainTag(u8)` 与 `kfrc-cfg-ir::alias::AliasDomain(u8)` **位级同构**，零翻译直接落入 `InstRec.alias`；<br>2. `owned_move_params` 与 `frozen_refs` 直接喂给 Phase 1 PEA、LoadElim 与 VPlan 无别名证明；<br>3. 前端同步基于 `LangItem`（`ExchangeMalloc`/`Box`/`RawVec`）标注 `HeapAllocKind`，避免后端脆弱的符号名匹配。 |
| **Pillar 4：预单态化形状擦除** | `shape_erasure.rs`：`ShapeErasureTable`（`LayoutShapeKey` / `ArgShape` / `callee_graph_hash` / `nominal_salt` / `ShapeAliasExport`） | `cfg_backend.rs`、`kfrc-object` | 在进入 `convert` 前查询 `ShapeErasureTable`：`AliasOf(canonical)` 直接登记符号别名（未取地址）或 5B `jmp` thunk（`address_taken`），**跳过全部 MIR→S-IR→L-IR→x64 流水线**；后端 `summary/merge.rs` 退守处理跨形状/含差异常量的残余冷副本。 |
| **Pillar 5：高层切片/循环语义** | `semantic_ops.rs`：`SemanticOpsStore`（`ProvenInBoundsHint` + `SemanticOpKind::{CountedSliceLoop, ChunksExactLoop, WindowsLoop, SliceIterLoop, SliceCopyFromSlice, SliceEqCmp}`） | `dod_bridge.rs` → `convert/` → `kfrc-cfg-opt::loops/vplan.rs` | 1. 命中 `ProvenInBoundsHint` 的切片索引在 `convert` 阶段直接跳过发射 `BoundsCheck` 及其冷 trap 块；<br>2. `SemanticOpRecord(kind, bb_idx, base_local, len_local, step_bytes)` 直接作为 VPlan 向量化候选入口，后端 `scev.rs` 只兜底手写指针/复杂仿射循环。 |
| **Pillar 6：零 Unwind 清理 MIR** | `-Z kfrc-no-unwind-mir`（`-C panic=abort` 下自动启用） | `cfg_backend.rs`、`kfrc-cfg-x64`、`kfrc-object` | 前端消除全部 unwind cleanup 边后，95%+ 函数天然满足 `summary.nounwind == true`——作为 **跨段冷块拆分（`.text.cold.<sym>`）、共享 Panic Trap Stub 与 `ColdPreserveMost` 的前置合法门**。 |
| **Pillar 7：闭世界 CHA** | `closed_cha.rs`：`ClosedChaTable`（`Uninhabited` / `SingleImpl` / `SmallImplSet(2..=3)` / `Open`） | `dod_bridge.rs` → `ProgramGraph`、`devirt.rs` | 1. `Uninhabited` 直接标记 `CallIndirect` 不可达；<br>2. `SingleImpl` 直接静态降级为 `CallDirect` 并馈入内联与 PEA；<br>3. `SmallImplSet` 在 Tier 2 热循环发射投机 vtable 比较守卫 + 内联快路径；<br>4. 与全图 IPSCCP 明确分工：CHA 解决闭世界 trait 去虚化，IPSCCP 解决跨函数常量步长 / enum tag / 静态符号传播。 |
| **Pillar 13：内存工作区图** | `workspace_graph.rs` + `persistent_cstore.rs` + `kfrc-server` | `inmem_lto.rs`、`ProgramGraph` | 与 `InMemCrossCrateStore`（Route C）共享单进程内存快照，零磁盘 `.rmeta` / `.o` 往返，把跨 crate 符号可达性、冷热传播与全图 IPSCCP 压缩到毫秒级。 |

---

## 4. `dod_bridge.rs` 扩展数据契约

将当前 [crates/rustc_codegen_kfrc/src/dod_bridge.rs](../../../crates/rustc_codegen_kfrc/src/dod_bridge.rs) 的 `DodFunctionHints` 升级为结构化、零拷贝可跨工作线程传递的 Co-Design 载荷：

```rust
/// Pre-extracted Co-Design facts transferred alongside `Body` into worker threads.
/// Compiles to an empty/default no-op struct when `feature = "kfrc-dod-fork"` is disabled.
#[derive(Clone, Debug, Default)]
pub(crate) struct DodFunctionHints {
    // Pillar 2: Internal ABI plan
    pub internal_cc: InternalCcHint,          // StandardSysV | WideMultiRegReturn { gprs, xmms } | ColdPreserveMost
    pub is_nounwind: bool,                    // Pillar 6: MIR unwind-elided / panic=abort guarantee

    // Pillar 3: Borrowck golden facts (byte-identical to kfrc-cfg-ir)
    pub deref_arg_bytes: Vec<u32>,
    pub local_alias_domains: Vec<u8>,         // 1:1 with AliasDomain(u8)
    pub param_non_null_mask: u64,
    pub param_non_zero_mask: u64,
    pub owned_move_param_mask: u64,           // Feeds Phase 1 PEA & Loop Perceus
    pub frozen_ref_param_mask: u64,           // Feeds AliasDomain::Frozen & VPlan
    pub has_loops_hint: bool,

    // Pillar 1 & 5: Tier seed & high-level slice/loop hints
    pub is_lazy_cold_only: bool,              // Direct CompileTier::Tier0Cold seed
    pub proven_in_bounds: Vec<(u32, u32, u32)>, // (mir_bb, index_local, len_local)
    pub semantic_loops: Vec<SemanticLoopHint>,  // CountedSlice / ChunksExact / Windows / CopyFromSlice
}
```

并在 crate 级 `CrateDodContext` 透传三张只读共享表：
- `shape_aliases: Vec<(String, String, bool)>`（Pillar 4：`alias_sym -> canonical_sym, address_taken`）；
- `cha_table: HashMap<TraitKey, ChaResolution>`（Pillar 7：去虚化决议）；
- `ipra_clobbers` 回调通道（Pillar 2：CGSCC 完成后写回真实 `(gpr_mask, xmm_mask)`，调用者侧读取）。

---

## 5. Fat LTO / Thin / 非 LTO（增量）三态退化契约

为防止“只对 Fat LTO 有效、在常规库构建或增量编译下失效或错编”，强制定义三态编译退化矩阵：

| 优化 / 机制 | **Whole-Program Fat LTO**（`bin` + `inmem_lto=fat/auto`） | **Thin-Import**（`rlib` + `inmem_lto=thin`） | **单 Crate / 增量编译**（`inmem_lto=off`） |
| :--- | :--- | :--- | :--- |
| **三层管线（Tier 0/1/2）** | 全程序调用图冷热传播 + Pillar 1 | crate 内冷热传播 + 导入函数读 summary | crate 内启发式 + `#[cold]`/`has_loops` |
| **Pillar 4 形状擦除 & `summary/merge.rs`** | 跨全程序合并与别名（最大 `.text` 压缩） | crate 内去重与合并 | crate 内去重与合并 |
| **Pillar 2 内部 ABI（`ColdPreserveMost` / `WideReturn` / IPRA）** | 所有内部符号（跨 crate 非导出符号一并覆盖） | 仅 crate 内部 `STB_LOCAL` / 非导出符号 | 仅 crate 内部 `STB_LOCAL` / 非导出符号 |
| **Pillar 7 CHA & 全图 IPSCCP** | 完整闭世界 CHA + 全程序 IPSCCP | 仅 crate-private trait CHA + crate 内 IPSCCP | 仅 crate-private trait CHA + crate 内 IPSCCP |
| **Phase 1 PEA + Allocation Sinking** | 跨 crate `nocapture_mask` + 跨 crate 内联透传 | 消费上游 `InMemCrateUnit` 只读 `nocapture_mask` | crate 内 `nocapture_mask` + 标准库已知契约 |
| **Pillar 5 + SCEV + VPlan + CPUID 多版本** | 全量启用（纯函数内/热循环局部变换） | 全量启用（`__kfrc_cpu_caps` 用 `Weak { hidden: true }` 去重） | 全量启用（单 crate 独立合法） |

---

## 6. 关于“闭世界结构体字段重排 / 死字段消除（DFE）”的架构边界声明

> [!WARNING]
> **明确不在后端 `ProgramGraph` 中修改已固化的结构体布局。**

在 `rustc` 架构中，ADT 字段字节偏移、`size_of::<T>()` / `align_of::<T>()` 常量折叠结果、`static`/`const` 初始字节流、`vtable` 元数据以及 `HeapAlloc(size, align)` 参数均在前端 `TyCtxt::layout_of` 与 const-eval 阶段固化。若在后端 `ProgramGraph` 事后删除字段或改写偏移，将导致常量字节、分配尺寸与 vtable 失配。

因此，闭世界 `repr(Rust)` 热冷字段重排与死字段消除（DFE）明确从 Backend v3 M1–M5 主线剥离，划归 **Future / M6（Fork-Only）**：仅在 `Shomvel/rustc` 的 `rustc_ty_utils::layout_of` 阶段（结合 `WorkspaceCtxt` 闭世界可见性与可选 Sample-PGO 字段热度表）统一前置决策，在 const-eval 与 MIR 降级之前即产出最终布局。
