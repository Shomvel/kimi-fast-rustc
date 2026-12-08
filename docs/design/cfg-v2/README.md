# `cfg v2` 系统性架构重构设计总览

> [!IMPORTANT]
> **基线与核心目标（`main @ 82b2a3a`）**：
> `cfg v2` 是 `kimi-fast-rustc` 对现有 `kfrc-cfg`（v1）进行的**参考 V8 Turboshaft + 后端分层架构**的系统性概念重构与 Crate 解耦升级计划。它**不是推倒重写**，而是通过“Crate 边界硬隔离 + 绞杀者（Strangler-Fig）渐进迁移”，在**每个提交均保持 51-crate `ripgrep 15.2.0` 与全量测试 100% 通过**的前提下，彻底清理 v1 积累的 5 处概念混淆与 ~3,100 行 `isel` 手工向量缓存（连同旧线性扫描净删 ~6,950 行），保持核心编译器工作区**零第三方依赖**，向 **~1.1× LLVM 运行性能 + 0.5×–0.7× LLVM 编译耗时** 演进。

---

## 1. 现状诊断：实测两极分化与 5 处根源性概念混淆

基于 `623d0d9 → 82b2a3a` 在 **AMD EPYC 9Y24 (Zen 4)** 上的 `SIGPROF` 与反汇编剖析：

- **编译速度与薄抽象标量代码已经领先或追平 LLVM**：
  - 51-crate `ripgrep 15.2.0` 整程序 Fat LTO（`cfg_fat_lazy`）编译耗时 **9.09s**（LLVM non-LTO `12.54s` 的 **0.725×**）；
  - Top-500 冷编译 8T 墙钟耗时 **0.751× LLVM**（447/500 更快）；
  - 7-crate 跨 crate 应用 `cfg_fat_lazy` 编译耗时 **0.77s**（LLVM non-LTO `1.53s` 的 **0.502×**），`xc_token_4mb` 追平 LLVM（**0.999×**）、`xc_perbyte_4mb` 反超 LLVM（**0.905×**）。
- **重度 Rust 抽象与手写 AVX2 热点仍受限于补丁叠加**：
  - `isel/{slots,simd,xmm}.rs` 已膨胀至 **4,323 行**（`slots.rs` 1,997 + `simd.rs` 1,464 + `xmm.rs` 862）；
  - `aho_corasick::SlimAVX2<3>::find`（3.1×）、`httparse::parse_headers_iter_uninit`（3.4×）、`semver::parse::identifier`（3.3×）、`regex_automata::hybrid::search::find_fwd_imp`（19% 栈槽写）共同指向 **5 处概念混淆**：

| # | 概念混淆点 | v1 代码库现状 | 必然导致的症状 | `cfg v2` 根治方案 |
| :-: | :--- | :--- | :--- | :--- |
| **1** | **值（Value）与存储（Storage）混淆** | `Opcode::SimdWide` 是内存三地址指令 `[dst_addr, lhs_addr, rhs_addr]`；局部槽拖到融合趟末尾才事后 SROA；`sroa.rs` 拒绝 `>64B` 槽位（卡死 `SlimAVX2<3>` 的 192B `[Mask<__m256i>; 3]` 与 96B 3-tuple） | GVN/LICM/Wimmer 对 AVX2 失明；被迫在 `isel` 维护 4,323 行手工物理寄存器缓存 | 升格一等 SSA `Vec128/256/512`（复用 `Load`/`Store`）+ 双点 SROA（`Early-SROA` + 按需 `Post-Inline SROA`，递归纯 SIMD 聚合上限 256B） |
| **2** | **三层 IR 语义塞进同一个 `Function`** | `Sir`、`Lir`、目标约定共用 `Opcode` 枚举；`UpdateField`/`MakeAggregate`/`BoundsCheck`/`HeapAlloc`/`HeapFree` 未在 `abi.rs` 完结；5 处 S-IR pass 提前产生 `ExtractWord`/`PackWords` | `reduce.rs`/`scalar_ext.rs`/`cfg_simplify.rs`/`sroa.rs` 与 `isel` 重复处理半降级语义，甚至出现 `BoundsCheck` 漏发 trap、`UpdateField` 静默丢弃、`HeapFree` 丢 `align` | 类型隔离 `SirFunction` → 唯一单向门 `lower_sir_to_lir` → `LirFunction::try_seal` → `kfrc-cfg-x64`（入口仅收 `&LirFunction` 且零 `kfrc-cfg-opt` 依赖） |
| **3** | **全程序符号图拆成 18+ 个散装集合** | `s_irs`/`all_data`/`internal_symbols`/`rust_private_symbols`/`discardable_symbols`/`root_symbols`/`address_taken`/`opaque_pins`/`merged_data_objects` 等分散在 4 个模块 | 每新增引用（`TlsAddr`、`.Lkfrc_mdesc_*`、`<sym>.slow`）漏改一处就在 51-crate 链接时爆 `undefined reference` | 在现有 Tier 3 `kfrc-cfg` 内收口唯一 `ProgramGraph`（`kfrc-cfg::program`，含 `GlobalSymId` + 无损 ELF Linkage/Flags + 阶段感知 `FuncStage` + 多波次 BSP 协议） |
| **4** | **单调规范化与代价启发式耦合** | `forward/mod.rs`（1,705 行）把肯定有益的规范化与十余个互相覆盖的内联布尔开关混写在同一循环中；DSE/写合并/常量下沉/循环展开存在多份重复实现 | 小函数撞阈值悬崖阻断外层内联；RPO 拷贝中途前缀计数盲区；46 个零散 pass 反复重建 `DomTree` 与扫描内存 | V8 Turboshaft 风格 `CopyingPhase` + 正交 `Reducer` 栈 + 统一简化（46 → ~30 Pass）；独立 `policy::InlinePolicy`（硬护栏 + 预测总大小连续代价模型） |
| **5** | **Isel 越权接管寄存器分配** | Wimmer 已具备双 Bank 框架，但 `bridge.rs` 把所有 vreg 写死为 `RegClass::Int`；`isel` 手写 `LoopVecPlan`/`LoopXmmPlan` 与 `vec_slots` LRU 缓存 | 遇非常规 CFG 或数组偏移频繁重载；且 `encode.rs` 隐式踩 `xmm0..2`、混合宽度槽位硬编码 1/2-unit 阻塞开放 Bank 1 | 抽出目标无关 `kfrc-cfg-regalloc`（Wimmer 多宽 Bank 0/1 + `GapResolver`），`isel` 退化为纯虚拟寄存器选择，净删 ~3,100 行手工向量缓存（含旧线性扫描合计 ~6,950 行） |

---

## 2. `cfg v2` 总体编译流水线（参考 V8 分层）

```mermaid
flowchart TD
    RUSTC["rustc 1.94.1 MIR + inmem_lto"] --> BODY["kfrc-body (Typed Body + TypeShape::Simd)"]
    BODY --> BUILD["kfrc-cfg-ir: build → SirFunction (16B InstRec + InstTable + AliasDomain + AnalysisCache)"]
    BUILD --> PG["kfrc-cfg::program: ProgramGraph (off / thin / fat / fat_lazy 统一图组装)"]

    PG --> PRE["Pre-Opt Tiering: Early-SROA + 轻量 CopyingPhase (含紧上限 FullUnroll)"]
    PRE --> OPT["kfrc-cfg-opt: Turboshaft CopyingPhase<br/>(InstSimplify + GVN + LoadElim + BranchElim + InliningReducer)"]
    OPT --> SROA2["Demand Post-Inline SROA + 3合1 DSE / 写合并"]
    SROA2 --> LOOP["LoopOptimizer (仅 HotLoop Tier: Rotate → BCE/LICM → Promote → LoopSpineCloner 2入口展开/AutoVec)"]
    LOOP --> LOWER["唯一单向边界: MachineLoweringPhase<br/>abi_lower + legalize_i128 → LirFunction::try_seal → 3步 post_lir (含 fsched)"]

    LOWER --> MODLIR["kfrc-cfg::program L-IR 模块优化<br/>(MergeFunctions + FastPathSplit + 增量注册合成符号)"]
    MODLIR --> ISEL["kfrc-cfg-x64::isel (纯指令选择: 仅消费 &LirFunction, 仅产 VReg + 固定 ABI 约束 + rhs_mem 融合)"]
    ISEL --> RA["kfrc-cfg-regalloc: Wimmer Multi-Bank Allocator<br/>(Int / Float / Vec128 / Vec256 / Vec512) + GapResolver"]
    RA --> POSTRA["kfrc-cfg-x64::post_ra & codegen<br/>(Peephole + DeadSpillDSE + PostCfg + ShrinkWrap + AVX门控 VEX Encode + vzeroupper)"]
    POSTRA --> ICF["kfrc-cfg::program: Safe ICF + verify_program_graph"]
    ICF --> OBJ["kfrc-object: ELF 目标文件发射"]
```

---

## 3. 核心架构决策（含代码库深度审计修订）

1. **执行融合 ≠ 概念纠缠（V8 Turboshaft 原则）**：概念边界由 Cargo Crate 与 Rust 类型系统严格隔离（`LirFunction::try_seal` 校验构造门 + `mutate_lir` 受控修改），但中端执行依然合入**物理上一趟 RPO 双缓冲拷贝（`CopyingPhase`）**，100% 保留 16B `InstRec`、On-the-fly 部分求值内联、3-Tier 编译、RSP 固定帧、核心工作区**零第三方依赖**（`ParExecutor` + 手写位标志）与 Route C `kfrc-server` + `LAZY_LIBS` 的 0.5×–0.75× LLVM 编译速度优势。
2. **先清零底层安全雷区（Stage 0 → Stage 1）**：在向 Wimmer 开放 Bank 1 之前，必须完成：
   - 仅新拆 1 个叶 crate **`kfrc-cfg-regalloc`**（原有 `kfrc-cfg-{ir,opt,x64}` 与 `kfrc-cfg` 全部原位演进，零 crate 重命名抖动）；
   - 修复 Wimmer 多宽度槽位全部隐患（`color_spill_slots` + `place_slots` 4 桶 `{1,2,4,8}` 含 `want` 仅限 1-unit 桶与 4 桶前缀和步长、`new_slot` 空洞管理、`pair_slots` 完整区间、拆分 `has_vectors` 为 `class.is_vector()` 与 `bank_count[1] > 0`、**按宽度独立管理 `bank1_scratch_slot[bucket]` 避免 `regalloc.rs:1205` 混合宽度 panic**、`sequence_edits`/`resolve_edits` 覆盖 `Float`）；
   - 同步清理热路径开销：删除 `regalloc/mod.rs:80` 每函数 `mfunc.clone()`、将 `bridge.rs:1737/1942` 未缓存 `KFRC_DUMP_WIMMER` 收进 `PassEnv` `OnceLock`、清零 `wimmer/regalloc.rs:1` 整文件 `#![allow(dead_code)]` 与 `FORGE_*` 遗留开关；
   - **区分私有溢出槽与可取址用户 `StackSlot`**：私有 spill 槽永不取址，强制非对齐 `vmovdqu`/`vmovdqu64`（防 `#GP`）；对 `align > 16` 的可取址用户局部槽（如 `#[repr(align(64))]`）启用动态帧重对齐，兑现 Rust `&T` 对齐契约；
   - **外部宽向量服从 rustc SysV `FnAbi` + 活跃寄存器感知的条件 `vzeroupper`**：保留外部/间接调用边界的 `PassMode::Vector { bytes: 32 | 64 }`（`ymm0..7`/`zmm0..7`），不在活宽向量参数/返回值处盲发 `vzeroupper`；
   - 补齐 `bridge.rs` 的 RBP 向下偏移（含 `emergency_disp = spill_disp(num_spill_slots, RegClass::Int)`）、`Stack -> Stack` 向量多段拷贝、8B `LoadFloat`/`StoreFloat`、`construct_strict_ssa`/`emit_phys_parallel_copy` Bank-1 支持、`Call*`/`Ret` 全宽度 XMM/YMM/ZMM 约束；
   - 保持 `PReg(0..15)` 纯 GPR，新增独立 `XmmReg(0..15)`（避免 `peephole.rs` `u16` 移位 panic），并将 `FloatCastXmm` 按跨 Bank 签名拆清；
   - 清零 `encode.rs` 全部隐式 `xmm0..2`/`xmm15` 踩踏（含 `MovHiToXmm`/`MovHiFromXmm` 与 `lower_copy_bytes`）；以 rustc 真实有效特征集驱动 `op × width × target_features` 三态合法性矩阵（`Native` / `SplitToNarrower` / `Reject`），涵盖 AVX 门控 VEX、SHA-NI 无 VEX legacy 豁免、以及仅 AVX-512F（无 BW）的字节/字前置拆分（杜绝 `#UD` / `SIGILL` / `unreachable!`）；
   - 为 `MInlineAsm` 补齐 `xmm_clobber_mask` 并合流 Wimmer，彻底移除 Bank-1 回退旧线性扫描的路径。
3. **倒置 Bank-1 切入顺序 + 7 项结构收敛（Stage 2a → Stage 6）**：
   - **Stage 2a（`Float` + `Simd128` → Wimmer Bank 1）**：零 IR 改动，把 `isel/xmm.rs:501-862`（~360 行通用标量/ABI 辅助）迁回 `isel/mod.rs` 后，彻底删除 `LoopXmmPlan` 与 `isel/xmm.rs` 缓存部分（~500 行）；
   - **Stage 2b（一等 SSA `Vec256`/`Vec512`，删除 `LoopVecPlan`/`vec_slots`/`detour` ~2,600 行 + 旧线性扫描 ~3,830 行）**：落地 `TypeShape::Simd`（含 `nominal` 区分与 `sroa.rs` 同宽 SIMD 位兼容）、**仅 3 个静态形态向量操作码（`VecUnary`/`VecBinOp`/`VecOp3`，统一 `SimdOp::to_payload()`）**、全中端 12 处 `<=16B` 修复；
   - **Stage 3–6 结构大整合**：3 合 1 DSE、3 合 1 写合并、`fsched` 后移至 L-IR 吸收 `sink_single_use_constants`、3 步极简 `post_lir`、5 套循环展开/剥离收口为共享 `LoopSpineCloner` + 2 策略入口，叠加 9 维度细粒度代码审查清理（`FxHashMap`、去 `TrackedQueryOracle` 生产空转、去死统计 `analyze_guardless_vectorizable_loops`、封装 `InstTable`、补齐静态守卫），将 46 个零散 Pass 收敛为 ~30 个正交组件。

---

## 4. 目录导航

| 文档 | 核心内容 |
| :--- | :--- |
| [v8-architecture-map.md](v8-architecture-map.md) | **V8 编译器架构映射**：Turboshaft `Graph`/`SideTable`/`CopyingPhase`/`Reducer` 栈、Phase 契约、`InstructionSequence`/`GapResolver` 与分层编译（Tiering）如何精准落地到 `cfg v2` |
| [crate-architecture.md](crate-architecture.md) | **7-Crate 精简 Workspace 拓扑**：仅新拆 `kfrc-cfg-regalloc`（原位演进不重命名）、编译期隔离不变量、Cargo 并行编译分层与仓库静态守卫 |
| [ir-and-simd.md](ir-and-simd.md) | **双层 IR 与一等 SSA SIMD 规范**：`Sir`/`Lir` 契约、`InstTable` SoA 封装、`TypeShape::Simd`、3 个静态形态 `Vec*` 操作码、`Load`/`Store` 复用 12 处雷区与 3 步 `post_lir` |
| [middle-end-reducers.md](middle-end-reducers.md) | **中端 Turboshaft Reducer 栈与优化整合**：`CopyingPhase`、5 维 `AnalysisCache`、双点 SROA、3 合 1 DSE/写合并、2 入口 `LoopSpineCloner`、`pre_opt_fast` 紧上限与 `InlinePolicy` |
| [backend-wimmer-x64.md](backend-wimmer-x64.md) | **后端指令选择、Wimmer 多宽分配器与 x64 编码**：`kfrc-cfg-regalloc` 全部多宽修复、`PReg`/`XmmReg` 分离、`vmovdqu` 栈对齐安全、`GapResolver`、零隐式 clobber + AVX 门控 VEX + SHA-NI 豁免与零 `mfunc.clone()` |
| [program-graph.md](program-graph.md) | **全程序 `ProgramGraph` 规范（`kfrc-cfg::program`）**：`GlobalSymId` 确定性密集表、无损 ELF Linkage/Flags、阶段感知 `FuncStage`、多波次 BSP 协议与 `off`/`thin`/`fat`/`fat_lazy` 统一组装 |
| [pass-by-pass-migration.md](pass-by-pass-migration.md) | **全量优化 Pass 逐个对标与 46→~30 整合手册**：对照 `82b2a3a` 全部 46 个 Pass，逐一给出合并去向、波次、`Vec*`/`AnalysisCache` 改造要点与迁移阶段 |
| [migration-plan.md](migration-plan.md) | **现有代码迁移路线图与 9 维度细粒度审查整合**：逐文件映射表、`Stage 0 → Stage 6` 迁移步骤、9 维度审查增量清理项、明确不建议改动清单、静态守卫与四象限 Zen 4 门禁 |
