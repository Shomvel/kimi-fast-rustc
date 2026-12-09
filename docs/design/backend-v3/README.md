# `backend v3` 后端架构演进设计总览：物理三层管线、`Shomvel/rustc` Co-Design、MIR 语义堆消除与核心代码生成升级

> [!IMPORTANT]
> **基线与演进定位（承接 `cfg v2` @ `feat/cfg-v2` + `Shomvel/rustc` @ `kfrc-dod-1.94.1`）**：
> `cfg v2`（见 [../cfg-v2/README.md](../cfg-v2/README.md)）已完成 Crate 边界隔离、`SirFunction → LirFunction::try_seal` 单向门、一等 SSA `Vec128/256/512` 与独立多宽 Wimmer 分配器（`kfrc-cfg-regalloc`）；同期 `Shomvel/rustc`（`kfrc-dod-1.94.1`）已在前端落地 8 大 DOD/Co-Design Pillar（`tcx.kfrc_dod`）与单进程 `WorkspaceCtxt`。
> `backend v3` 采用**双轨架构（Stock `rustc 1.94.1` 100% 兼容 + `Shomvel/rustc` 零拷贝 Co-Design 主战路径）**，系统借鉴 **V8（Sparkplug / Maglev / Turboshaft）** 与 **LLVM（Middle-end SCEV+VPlan / Backend GlobalISel+GreedyRA+BOLT）**，在保持**核心 6 个编译器 crate 零第三方依赖**与全链路 `KFRC_VERIFY=1` 强校验的前提下，向 **Stock `<= 0.58×` / `Shomvel/rustc` `<= 0.25×` 编译 wall、`0.52×–0.62×` `.text` 体积、追平并局部反超 LLVM（1.0×–2.0× 运行速度）** 推进。

---

## 1. 现状实测锚点与端到端账本（解决 Amdahl 断层）

基于 **AMD EPYC 9Y24 (Zen 4)** 上 `feat/cfg-v2`（PR #33）全量 3 阶段 PMU 实测，以及 **`Shomvel/rustc` Wave 3 + `kfrc-cfg`** 在 `x86_64-unknown-linux-gnu` 10-crate 全量 `.rlib` `-O3` 实测（均对比 stock `rustc 1.94.1` LLVM `-O3`）：

| 维度 | 实测基线（vs Stock LLVM `-O3`） | 长期演进目标 | 现状瓶颈本质 |
| :--- | :--- | :--- | :--- |
| **编译速度（Stock `rustc` 轨道）** | Top-50 wall **`0.716×`**（后端 CPU cycles **`0.480×`**）<br>Ripgrep wall **`0.780×`**（后端 CPU cycles **`0.455×`**） | **后端 cycles `<= 0.30×`**<br>端到端 wall **`<= 0.58×`**（Top-50） / **`<= 0.65×`**（Ripgrep） | 后端已压到 `0.48×`，受 Stock `rustc` 前端 Amdahl 限制；后端侧仍有 50%+ 冷函数走完整中端 + Wimmer RA |
| **编译速度（`Shomvel/rustc` Co-Design 轨道）** | 10-crate `WorkspaceCtxt` + `kfrc-cfg` `-O3` **`0.262×`（`3.81×` 提速：`448.91 ms` vs `1712.17 ms`）** | **端到端 wall `<= 0.25×`（4×+ 提速）**（并向 Tier 2 `10×–20×` 演进） | `tcx.kfrc_dod` 8 大 Pillar 目前在 `dod_bridge.rs` 仅消费不到 15%，`LazyMono` 与 `ShapeErasure` 尚未截断后端重复转换 |
| **产物体积** | Top-50 `.text` **`1.266×`**（`2.95MB` vs `2.33MB`）<br>Ripgrep `.text` **`1.370×`**（`3.46MB` vs `2.53MB`） | **`0.52×–0.62×`** `.text` | 未接 Pillar 4 预单态化擦除、现有 `summary/merge.rs` 覆盖受限、逐条 IR 翻译缺 RMW/复杂寻址融合（平均指令长 ~4.2B vs ~3.1B） |
| **运行速度** | 22-crate cycles geomean **`1.618×`**（wall **`1.452×`**）<br>Ripgrep cycles geomean **`1.530×`**（wall **`1.224×`**） | **通用 `~0.95×–1.02×`；优势负载 `1.3×–2.0×` 速度（`0.50×–0.72×` cycles）** | 缺逆序 DAG ISel、缺 `TiedDef` 非对称约束与 Pillar 2 `ColdPreserveMost`/`WideReturn`/IPRA、缺 PEA 部分逃逸下沉、缺 Pillar 5 + SCEV/VPlan 向量化 |

### 1.1 关于“更快编译 + 更小体积 + 反超运行速度”的架构前提

三者在同一函数上天然互斥，但在**整程序 + 前后端 Co-Design 尺度**下可以通过三条结构规律同时逼近：

1. **95/5 极度冷热分化（V8 Tiering + `Shomvel/rustc` Pillar 1/2/4/6）**：
   - Rust 二进制中约 50%–65% 的函数、45%+ 的 `.text` 是冷代码（`panic_*`、`Display/Debug::fmt`、`Drop` 慢路径、`RawVec::grow_one`、`Err` 构造）。
   - 前端 Pillar 1 (`LazyMono`) + Pillar 4 (`ShapeErasure`) 先把死/重复泛型挡在 MIR 转换之前；剩余冷函数走 `Tier0Cold` 流式生成 + `ColdPreserveMost` + `.text.cold.<sym>` 前缀分节，把全部优化预算集中投入 5%–10% 热核心。
2. **前端黄金语义零拷贝直通（`Shomvel/rustc` Pillar 3/5/7/13）**：
   - 借用别名（`AliasDomainTag`）、所有权移交（`owned_move_params`）、已证切片边界（`ProvenInBoundsHint`）、结构化循环（`ChunksExact`/`CountedSliceLoop`）与闭世界 CHA（`ClosedChaTable`）由前端直接透传，后端不再花昂贵算力从裸字节反推（Stock `rustc` 轨道则平滑回退到后端兜底分析）。
3. **反超 LLVM `-O3` 必须靠 LLVM 丢失或默认放弃的信息**：
   - **MIR 高层所有权与容器语义**：在降级为裸字节分配之前执行 **两阶段部分逃逸分析（PEA）+ 分配下沉（Allocation Sinking）+ 循环级 Perceus 缓冲复用**，消除 LLVM 看不到也消不掉的堆分配与 `Drop` 热点（`serde_json`、`semver`、`ripgrep`）。
   - **Rust 内部 ABI 红利（Pillar 2）**：对内部非导出函数启用 `WideMultiRegReturn`（消除 24–48B `Result` 的 `sret`）、`ColdPreserveMost`（热循环调冷路径 0 spill）与 `IpraClobberMask`。
   - **热循环微架构自动多版本（Auto Multi-Versioning）**：对 Hot 向量化循环自动生成 `.init_array` 单次探测的 AVX2 / AVX-512 / BMI2 版本（对比 LLVM 默认 `x86-64` baseline SSE2 可达 1.5×–3× 加速）。

---

## 2. `backend v3` 全景架构（`Shomvel/rustc` Co-Design + V8/LLVM 混合模型）

```mermaid
flowchart TD
    FE["Shomvel/rustc tcx.kfrc_dod (P1 LazyMono / P2 ABI / P3 Borrowck / P4 ShapeErasure / P5 SemOps / P6 NoUnwind / P7 CHA / P13 Workspace)"]
    STOCK["Stock rustc 1.94.1 (零开销回退路径)"]
    FE --> BRIDGE["rustc_codegen_kfrc::dod_bridge (P4 预去重跳过 convert + P1 延迟拉取)"]
    STOCK --> BRIDGE

    BRIDGE --> BUILD["kfrc-cfg-ir: SirFunction (1B AliasDomain + HeapAllocDecl + CallingConv + CompileTier)"]
    BUILD --> PG["kfrc-cfg::program: ProgramGraph (P7 CHA + 全图 IPSCCP + 冷热传播 + 三态 LTO 退化)"]

    PG -->|"Tier 0: ColdGlue (~50% 函数)"| T0_LOW["最小单遍清理 (Copy穿透+死指令剔除) -> abi_lower -> LirFunction::try_seal"]
    T0_LOW --> T0_FAST["kfrc-cfg-x64::fast_lower_cold (局部寄存器缓存 + ColdPreserveMost + 共享 Panic Stub)"]
    T0_FAST --> T0_OUT["summary/merge.rs 跨形状常量参数化合并 -> .text.cold.<sym>"]

    PG -->|"Tier 1: Warm (~40% 函数)"| T1_OPT["单趟 Turboshaft CopyingPhase (1-2 轮, -Os 净增长控制)"]
    T1_OPT --> T1_LOW["MachineLoweringPhase -> LirFunction::try_seal"]
    T1_LOW --> T1_ISEL["逆 RPO DAG 模式匹配 ISel + Wimmer (TiedDef + IPRA, 无分裂) -> .text.<sym>"]

    PG -->|"Tier 2: Hot (~5-10% 函数)"| T2_P1["Phase 1 Reducer Stack: Inlining + 两阶段 PEA 虚拟对象/分配下沉 + P7 Devirt + LoadElim + GVN"]
    T2_P1 --> T2_P2["Phase 2 Loop Engine: P5 SemanticOps + 轻量 SCEV -> BCE/LSR + VPlan 向量化 + Loop Perceus"]
    T2_P2 --> T2_MV["热循环 CPUID 多版本派发 (AVX-512 / AVX2 / SSE2, .init_array 初始化)"]
    T2_MV --> T2_LOW["MachineLoweringPhase -> LirFunction::try_seal"]
    T2_LOW --> T2_ISEL["逆 RPO DAG 模式匹配 ISel (SIB/RMW/LEA/BMI2/VEX/EVEX)"]
    T2_ISEL --> T2_RA["kfrc-cfg-regalloc: Wimmer + TiedDef + IPRA + 频率加权驱逐"]
    T2_RA --> T2_LAY["Post-RA: nounwind 热冷块拆段 (.text.hot.<sym> / .text.cold.<sym>) + 循环 16B 对齐"]

    T0_OUT --> OBJ["kfrc-object: 前缀分节 ELF (保 --gc-sections) + Safe ICF + ShapeAliasExport"]
    T1_ISEL --> OBJ
    T2_LAY --> OBJ
```

---

## 3. 对当前 `cfg v2` 架构的 7 大核心结构调整

| # | 调整领域 | 当前 `cfg v2` 现状 | `backend v3` 核心调整 | 参考来源 / Co-Design 支撑 | 主要收益维度 |
| :-: | :--- | :--- | :--- | :--- | :--- |
| **1** | **`Shomvel/rustc` Co-Design 全量接线** | `dod_bridge.rs` 仅消费 <15% 的 `tcx.kfrc_dod` 事实 | 全量接通 **Pillars 1/2/3/4/5/6/7/13**，建立 Stock `rustc` 零开销回退与 Fat/Thin/增量三态契约 | **`Shomvel/rustc` (`kfrc-dod-1.94.1`)** | 编译时间、体积、运行速度全维杠杆 |
| **2** | **端到端物理三层管线与前缀分节** | `OptTier` 仅调 `max_forward_rounds`；`kfrc-cfg-x64` 零分层；每函数独立 `.text.<sym>` 无冷热分组 | 统一 `CompileTier`（接 Pillar 1/4）；Tier 0 轻量单遍清理 + `fast_lower_cold` + 扩展 `summary/merge.rs`；`kfrc-object` 发射 **`.text.{hot,cold}.<sym>`**（保留 `--gc-sections`） | **V8 Sparkplug/Maglev/Turboshaft** + **Pillar 1/4/6** | 编译时间、`.text` 体积、I-Cache |
| **3** | **MIR 语义化堆分配与两阶段 PEA** | `HeapAlloc` 无类型元数据且 `aux == 1` 硬编码；`heap_to_stack` 晚置 Phase 2、未接 `nocapture_mask`、遇 `BlockParam` 即放弃 | 维持 **1B `AliasDomain(u8)`**（`Unique(0..=62)` 统一承载新分配对象）+ `Function::heap_allocs`；Phase 1 落地 **支持循环回边 re-walk 的两阶段 `PartialEscapeReducer`** + Allocation Sinking + Loop Perceus | **V8/Graal PEA** + **Pillar 3 `BorrowckFacts`** | 运行速度（反超 LLVM 核心区） |
| **4** | **中端静态 Reducer Stack + CHA + IPSCCP** | `forward/reduce.rs` (~2800 行) 与 10+ 独立 Pass 混排；`ipcp.rs` 仅传标量常量 | 收口为 3 个静态 `CopyingPhase`（零虚调用）+ 接通 **Pillar 7 `ClosedChaTable`**（静态/投机去虚化）+ 全图轻量 **IPSCCP** | **V8 Turboshaft** + **LLVM IPSCCP** + **Pillar 7** | 编译时间、运行速度 |
| **5** | **Pillar 5 + 轻量 SCEV + VPlan + CPUID 多版本** | `autovec.rs` 仅手工模板；BCE 靠碎片守卫；默认产物锁死 SSE2 | **Pillar 5 `ProvenInBounds` / `SemanticOp`** 直通免发 `BoundsCheck` 并直喂 **VPlan**；轻量仿射 `scev.rs` 兜底手写循环；Hot 循环 `.init_array` AVX2/AVX-512 自动多版本 | **LLVM SCEV/VPlan** + **Pillar 5** | 运行速度（追平并突破 SSE2 天花板） |
| **6** | **逆序单遍 DAG 模式匹配 ISel** | `isel/{inst,block}.rs` 前向逐条翻译，RMW/复杂寻址靠 `post_ra` 补救 | V8 式 **Reverse-RPO + `use_count` + `effect_epoch` 消费匹配 ISel**，O(N) 融合 SIB、RMW、`movzx [mem]`、`lea`、32-bit 零扩展 | **V8 InstructionSelector** + **LLVM GlobalISel** | `.text` 体积（-18%–25%）、运行速度 |
| **7** | **RA 约束细化、内部 ABI（Pillar 2）与热冷布局** | 非交换 2-address 指令用 `EarlyDef` 误伤；热循环受冷调用与 `sret` 拖累；无跨段热冷拆段 | 引入 `OperandKind::TiedDef(u8)`；接通 **Pillar 2 `ColdPreserveMost` + `WideMultiRegReturn` + `IpraClobberMask`**；Tier 2 频率加权驱逐；`nounwind` 下跨段热冷块拆分 + 循环 16B 对齐 | **LLVM GreedyRA/BOLT** + **Pillar 2/6** | 运行速度、`.text` 体积 |

---

## 4. 文档导航

| 文档 | 核心内容 |
| :--- | :--- |
| [rustc-codesign.md](rustc-codesign.md) | **`Shomvel/rustc` Co-Design 接线协议与双轨降级规范**：8 大 Pillar 接线表、`dod_bridge.rs` 数据契约、Fat/Thin/增量三态退化矩阵、以及闭世界布局优化为何限定在前端 `layout_of`（M6 Fork-Only） |
| [tiered-pipeline.md](tiered-pipeline.md) | **物理三层后端管线规范**：`CompileTier` 分级协议（融合 Pillar 1/4）、Tier 0 轻量单遍清理 + `fast_lower_cold`、Pillar 2 `ColdPreserveMost` 与 `summary/merge.rs` 升级、`.text.{hot,cold}.<sym>` 前缀分节与 Pillar 6 `nounwind` 门控 |
| [mir-heap-pea.md](mir-heap-pea.md) | **MIR 语义堆消除与两阶段 PEA 规范**：1B `AliasDomain(u8)` 零膨胀编码 + `HeapAllocDecl`、循环回边 re-walk 两阶段 PEA + Allocation Sinking、`#[global_allocator]` 语义门、Loop-Carried Perceus 与远期前端布局边界 |
| [backend-core-upgrades.md](backend-core-upgrades.md) | **核心后端升级规范**：静态 3-Phase Reducer Stack + Pillar 7 CHA + IPSCCP、Pillar 5 + 轻量 SCEV + VPlan + `.init_array` CPUID 多版本、逆序 DAG ISel、Wimmer `TiedDef` + Pillar 2 IPRA/ABI 与 `nounwind` 热冷拆段 |
| [migration-roadmap.md](migration-roadmap.md) | **分阶段迁移路线与验收门禁**：拆分后的 5 个低爆炸半径里程碑（M1 → M5 + M6 Fork-Only）、逐 Crate 影响矩阵、10 条 Soundness 护栏（S1–S10）与 Stock/`Shomvel/rustc` 双轨 Zen 4 量化门禁 |

---

## 5. 不变量与工程红线（继承自 `cfg v2` 并扩展 Co-Design 契约）

1. **零第三方依赖底线**：核心 6 个编译器 crate（`kfrc-body`、`kfrc-cfg-ir`、`kfrc-cfg-opt`、`kfrc-cfg-regalloc`、`kfrc-cfg-x64`、`kfrc-cfg`）继续保持零第三方依赖与 `#![forbid(unsafe_code)]`，禁用 `std::collections::{HashMap, HashSet}`（统一 `kfrc_body::fx_hash`）。
2. **唯一单向降级门**：无论 Tier 0 / Tier 1 / Tier 2，进入 `kfrc-cfg-x64` 之前均须通过 `LirFunction::try_seal` 封口门校验，绝不允许 S-IR 高阶节点泄漏进机器后端。
3. **双轨零破坏与语义等价**：`Shomvel/rustc` Co-Design 特性严格隔离在 `cfg(feature = "kfrc-dod-fork")` 背后，Stock `rustc 1.94.1` 构建零影响；同一程序在两种轨道及 `KFRC_VERIFY=1` 下必须与 Stock LLVM `-O3` 逐字节输出一致。
4. **Unwind/CFI 与内存语义红线**：跨段热冷块拆分、共享 Panic Trap Stub 与 `ColdPreserveMost` 严格受 `nounwind`（Pillar 6 `-Z kfrc-no-unwind-mir`）门控；所有优化严守 Rust 内存模型、panic/unwind/drop 顺序，不静默回退 LLVM。
