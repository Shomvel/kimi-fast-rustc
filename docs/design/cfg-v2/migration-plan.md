# `cfg v2` 现有代码迁移、细粒度审查整合与分阶段落地计划

本文档给出从当前 v1 代码库（基线 `82b2a3a`）迁移至 `cfg v2` **7-Crate 精简架构**的**逐文件映射表**、**绞杀者（Strangler-Fig）分阶段切换路线**、**9 维度细粒度代码审查（`/finegrained-refactor-code-review`）增量清理整合**、**明确不建议改动清单**以及**每阶段硬验收门禁与仓库静态守卫**。

> **核心工程原则：禁止“大爆炸式另起炉灶重写”与无谓重命名**
> 1. **仅新拆 1 个叶 Crate（`kfrc-cfg-regalloc`，Stage 0）**；现有 `kfrc-cfg-{ir,opt,x64}` 与 `kfrc-cfg` 全程**原位演进**（`ProgramGraph` 直接落户 Tier 3 `kfrc-cfg::program`），绝不制造 `kfrc-cfg-ir` / `kfrc-cfg2-ir` 双套 IR 并存断层，也零破坏 5,606 行集成测试与 `rustc_codegen_kfrc` 导入路径；
> 2. **先立回归护栏、再切核心路径**：Stage 0 首要修正仓库两段全量测试命令（根目录裸 `cargo test` 会漏跑全部被重构 crate！见 §3.1）并完成纯机械搬迁；在切换 Bank 1、删除旧 `isel` 或收口 `ProgramGraph` 之前，先将宽向量双向 ABI、64B 栈对齐、ISA 合法性矩阵、Thin 静态量指针身份、`HeapFree`/Perceus `Layout`、target feature 蕴含、`rhs_mem` 反例、CFG 边实参缓存失效、ELF 强弱符号与两进程 `fat_lazy` 重启全部固化为必跑回归；每个 Stage 均保持两段全量测试与 **51-crate `ripgrep 15.2.0`** 100% 通过，可随时独立回滚；
> 3. **优先删除复杂度而非搬运复杂度**：同步落地 7 项结构收敛（7-Crate、3 个 `Vec*` 操作码、DSE 3 合 1、写合并 3 合 1、`fsched` 后移 L-IR 吸收 `sink_single_use_constants`、3 步 `post_lir`、5 套循环展开收口为 2 入口 `LoopSpineCloner`）与 8 项细粒度审查清理。

---

## 1. 分阶段绞杀者迁移路线图（Stage 0 → Stage 6）

```mermaid
flowchart TD
    S0["Stage 0: 修正两段全量测试命令 + 抽出唯一新叶 Crate kfrc-cfg-regalloc<br/>(纯机械搬迁; 清 #![allow(dead_code)] 与 FORGE_* 开关; 补齐 kfrc-object workspace lints)"] --> S1
    S1["Stage 1: Wimmer 多宽底座 + 后端去雷 + 固化前置回归套组<br/>(4桶着色/place_slots/bank_count/scratch分离/动态帧重对齐>16B栈槽/RBP偏移/emergency_disp/Stack→Stack/8B Float/PReg+XmmReg/FloatCast拆分/<br/>encode零clobber+条件vzeroupper+ISA合法性矩阵/InlineAsm; 删每函数 mfunc.clone() 与缓存 KFRC_DUMP_WIMMER;<br/>先落地宽向量双向ABI/64B对齐/SHA+AVX2/SSE2/AVX-512F-only/Thin身份/ELF强弱/fat_lazy重启回归)"] --> S2A
    S2A["Stage 2a: Float + Simd128 → Wimmer Bank 1<br/>(零 IR 改动, 5-op VecWide 桥接保护; 迁回 xmm.rs:501-862 通用辅助, 净删 ~500 行 XMM 缓存)"] --> S2B
    S2B["Stage 2b: 一等 SSA Vec256/512 (仅 3 个操作码 VecUnary/VecBinOp/VecOp3)<br/>(TypeShape::Simd + 12 处 <=16B 修复; 净删 LoopVecPlan/vec_slots/detour ~2,600 行 + 旧线性扫描 ~3,830 行 + simd_wide_build_in_place 180 行)"] --> S3
    S3["Stage 3: Sir/Lir 编译期隔离 + InstTable SoA 封装 + 3 步 post_lir<br/>(去生产 TrackedQueryOracle 空转; 补齐 UpdateField/MakeAggregate/BoundsCheck切分/HeapAlloc;<br/>legalize_i128 + 3 步 post_lir 含共享 dead_slot_dse 与后移 fsched; LirFunction::try_seal, x64 仅消费 &LirFunction)"] --> S4
    S4["Stage 4: Turboshaft CopyingPhase + 中端大整合 (46 → ~30 Pass)<br/>(5维 AnalysisCache + 双点 SROA + 3合1 DSE/写合并 + 2入口 LoopSpineCloner + 删生产死统计 analyze_guardless_vectorizable_loops;<br/>5 处 std HashMap→FxHashMap + 统一工具函数 + CopyingContext 消灭 too_many_arguments)"] --> S5
    S5["Stage 5: 在 kfrc-cfg 内建立 kfrc-cfg::program 与 ProgramGraph<br/>(收敛 ~18 个散装符号集合, GlobalSymId 确定性遍历, 迁移 pipeline/cross_crate/fnattrs/ipcp/argfacts/MergeFns/FastPath/SafeICF)"] --> S6
    S6["Stage 6: 硬护栏 + 有符号预测总大小 InlinePolicy + 静态守卫 + 四象限门禁<br/>(落地仓库静态守卫表与全量 Zen 4 四象限回归验收, cfg v2 全面收官)"]
```

---

## 2. 现有代码逐 Crate / 逐文件迁移映射表（基线 `82b2a3a`）

> 逐 Pass 改造细节（46 → ~30 整合路径）见 [pass-by-pass-migration.md](pass-by-pass-migration.md)。

### 2.1 `crates/kfrc-body`（~2.8K LOC — 稳定不动，最小增量）

| 现有文件（LOC） | 迁移阶段 | 目标路径 | 迁移动作 |
| :--- | :---: | :--- | :--- |
| `types.rs` (211) | Stage 2b | `kfrc-body/src/types.rs` | 原位演进：新增 `TypeShape::Simd { element: TyId, lanes: u16, nominal: Option<String> }` |
| `body.rs` (1,405) / `oracle.rs` (896) / 其余 | Stage 2b | `kfrc-body/src/*` | 原位演进：复用 `Simd128Op` 73 变体枚举（别名为 `SimdOp`），**修复 `ShrU16Imm`/`Shl16Imm`/`ShrU32Imm`/`ShrU64Imm` 的 `arity() == 1`** |

### 2.2 `crates/kfrc-cfg-ir`（~11.6K LOC）→ 原位瘦身 + 迁出 `lowering/` 与 `kfrc-cfg::program`

| 现有文件（LOC） | 迁移阶段 | 目标路径 | 迁移动作 |
| :--- | :---: | :--- | :--- |
| `ir.rs` (1,689) | Stage 2b → 4 | `kfrc-cfg-ir/src/{ir.rs, stage.rs, simd.rs, sidetable.rs, analysis.rs}` | 原位拆分重构：替换为 **3 个静态形态 `Vec*`**；新增 `ConstData::VecZero`；封装 **`InstTable`（保持 16B SoA 布局）** + `SirFunction`/`LirFunction::try_seal`（删 `pub stage: IrStage`）；统一 `for_each_term_operand`/`peel_copy_cast`；抽出 5 维 `AnalysisCache` 与 `SideTable` |
| `alias.rs` (285) | Stage 4 | `kfrc-cfg-ir/src/alias.rs` | 原位强化：收口全仓 4 处重复指针基址追踪（`trace_base_offset` / `trace_slot_offset` / `trace_indexed_offset`） |
| `build.rs` (3,800) | Stage 2b → 3 | `kfrc-cfg-ir/src/build.rs` | 原位演进：`_mm256_*`/`_mm512_*` 直产 3 个 SSA `Vec*`；修复 `can_be_pure_ssa:847`、`InlineAsm:2412/2614` 与 `HeapFree` 三参 `[ptr, size, align]` 完整保留；外部宽向量服从 `PassMode::Vector { bytes: 32\|64 }`，真实 `Indirect`/`sret` 向量用 `Load`/`Store`；产出 `SirFunction` |
| `verify.rs` (321) | Stage 2b → 3 | `kfrc-cfg-ir/src/verify.rs` | 原位强化：拆分 `verify_sir`（校验 `op.arity()` 与 `simd_legality`）与严格 `verify_lir`（禁一切高阶 op 残留） |
| `dump.rs` (275) / `pass_env.rs` (119) | Stage 1 → 3 | `kfrc-cfg-ir/src/{dump.rs, pass_env.rs}` | 原位演进：`pass_env.rs` 吸收 `KFRC_DUMP_WIMMER` 等全部环境变量为统一 `OnceLock` 白名单 |
| `eval.rs` (1,092) | Stage 2b | `kfrc-cfg-ir/src/eval.rs` | 原位演进：`EvalValue` 新增 `Vec256([u8; 32])` / `Vec512([u8; 64])`（保留独立 IR 语义参考锚点） |
| `abi.rs` (1,335) | Stage 2b → 3 | **`kfrc-cfg-opt/src/lowering/{abi_lower.rs, post_lir.rs}`**（`SYSV_ARG_REGS`/`SYSV_RET_REGS` 迁入 `kfrc-cfg-x64`） | 迁出 IR 层：修复 32B/64B `Field`/`VariantPayload`、补齐 `UpdateField`/按 rustc layout 分类的 `MakeAggregate`/`BoundsCheck` 块切分/`HeapAlloc`/三参 `HeapFree -> Call(__rust_dealloc)`；去生产 `TrackedQueryOracle` 空转；**删除重复的 `sink_single_use_constants`（L725，由后移 `fsched` 吸收）与 `eliminate_dead_local_slot_stores`（L835，由共享 `dead_slot_dse` 吸收）** |
| `summary.rs` (2,628) | Stage 2b → 5 | 拆为两处：<br>1. `kfrc-cfg-ir/src/summary.rs`（单函数 `FunctionSummary` + `mem_access_bytes` 32B/64B）<br>2. **`kfrc-cfg/src/program/{fnattrs.rs, merge_fns.rs, safe_icf.rs}`** | 拆分重构：单函数摘要留在 IR，全程序属性/合并（含 `CanonView::word_class` & L1748 修复）与 ICF 归位 `kfrc-cfg::program` |

### 2.3 `crates/kfrc-cfg-opt`（~24.4K LOC）→ 原位大整合（净减 ~2,500+ 行重复代码）

| 现有文件（LOC） | 迁移阶段 | 目标路径 | 迁移动作 |
| :--- | :---: | :--- | :--- |
| `forward/mod.rs` (1,705) + `inline.rs` (910) | Stage 2b → 4 → 6 | `kfrc-cfg-opt/src/{engine/{copying.rs, context.rs}, reducers/inline_reducer.rs, policy/inline.rs}` | 拆分重构：机制与策略彻底解耦；修 `inline.rs::remap_ty` 拷贝 `vectors`；删 `forward/mod.rs:1491` 恒等 `const_scalar_of`；`CopyingContext` 消灭 5 处 `too_many_arguments` |
| `forward/reduce.rs` (2,625) + `algebra.rs` (273) + `idioms.rs` (929) | Stage 2b → 4 | `kfrc-cfg-opt/src/reducers/{inst_simplify.rs, gvn.rs, store_coalesce.rs}` | 拆分整合：剥离 GVN 与算术规范化；`endian` 写路径并入 3 合 1 `store_coalesce.rs`，读路径归 `inst_simplify.rs` |
| `forward/cfg_simplify.rs` (2,196) | Stage 2b → 4 | `kfrc-cfg-opt/src/reducers/branch_elim.rs` | 原位重构：消费 `AnalysisCache`，删 L17–23 旧向量预头 hack |
| `forward/path_mem.rs` (1,248) + `memcpyopt/*.rs` (2,511) | Stage 2b → 4 | `kfrc-cfg-opt/src/reducers/{load_elim.rs, dse.rs, store_coalesce.rs, memcpy_opt.rs}` | 整合瘦身：**Stage 2b 删除 `run_simd_wide_build_in_place`（-180 LOC）**；Stage 4 合并 3 合 1 `dse.rs` 与 3 合 1 `store_coalesce.rs`，删 4 份重复指针追踪 |
| `forward/sroa.rs` (1,327) | Stage 2b → 4 | `kfrc-cfg-opt/src/reducers/sroa.rs` | 原位演进：32B/64B `Simd` + 同宽位兼容 + 纯向量数组 `256B` 上限 + `Early-SROA` 常量 `IndexAddr` + 完整 `Post-Inline` 触发条件 |
| `lattice.rs` (1,048) + `util.rs` (95) | Stage 4 | `kfrc-cfg-opt/src/analysis/{lattice.rs, util.rs}` | 原位迁入（接入 5 维 `AnalysisCache`，保留唯一 `const_scalar_of`） |
| `scalar_ext.rs` (2,457) | Stage 2b → 5 | `kfrc-cfg-opt/src/{reducers/scalar_ext.rs, loops/heap_opt.rs}` | 拆分：`heapfwd` 归入冻结的 `heap_opt.rs`；`switch_lut` 返回 `Vec<DataObject>` 适配并行波次 |
| `fsched.rs` (642) | Stage 3 → 4 | **`kfrc-cfg-opt/src/lowering/fsched.rs`** | **后移至 `post_lir` 第 3 步**：吸收并删除 `abi::sink_single_use_constants`；替换为 `FxHashMap` 并删重复 `for_each_term_operand` |
| `loops/*.rs` (5,615) + `loop_ext.rs` (1,601) + `slp.rs` (798) | Stage 2b → 4 | `kfrc-cfg-opt/src/loops/{mod.rs, heap_opt.rs, licm_bce.rs, cloner.rs, unroll.rs, promote.rs, autovec.rs, slp.rs, idiom.rs, bump.rs}` | 大整合：**抽出共享 `LoopSpineCloner`，将 5 套展开/剥离（~2,380 行）收口为 2 入口（~1,100 行）**；`promote` 放开 16/32/64B 向量；`autovec` 删生产死统计 `analyze_guardless_vectorizable_loops`；`slp`/`bump`/`unroll` 统一换 `FxHashMap` |
| `legalize.rs` (864) | Stage 3 | `kfrc-cfg-opt/src/lowering/legalize.rs` | 迁入 `lowering/` 关口，死半字消除并入 3 步 `post_lir::lir_cleanup` |
| `devirt.rs` (843) | Stage 2b → 4 | `kfrc-cfg-opt/src/reducers/devirt.rs` | 留在 `kfrc-cfg-opt` 供单函数与 `kfrc-cfg::program` 共用，替换 `std::collections::HashMap` → `FxHashMap` |
| `module_opt.rs` (2,075) | Stage 2b → 5 | **`kfrc-cfg/src/program/{ipcp.rs, argfacts.rs, fastpath.rs}`** | 迁出单函数优化器归位 `kfrc-cfg::program`，统一换 `FxHashMap` |

### 2.4 `crates/kfrc-cfg-x64`（~30.0K LOC）→ `kfrc-cfg-regalloc` + `kfrc-cfg-x64`（**净删 ~6,950 行！**）

| 现有文件（LOC） | 迁移阶段 | 目标路径 | 迁移动作 |
| :--- | :---: | :--- | :--- |
| `wimmer/reg.rs` (228) + `moves.rs` (288) + `regalloc.rs` (6,741) + `regalloc/tests.rs` (2,419) | **Stage 0 → 1** | **`kfrc-cfg-regalloc/src/{reg.rs, ir.rs, moves.rs, spill_color.rs, allocator.rs, tests.rs}`** | **唯一新拆叶 Crate**：清零 `#![allow(dead_code)]` 与 `FORGE_*` 环境变量；拆 `spill_color.rs`，补齐 4 桶 `{1,2,4,8}` 着色/`place_slots` 桶 0/`bank_count[1]`/`new_slot`/`pair_slots`/分宽 scratch 与随机压力测试 |
| `wimmer/bridge.rs` (3,116) | Stage 1 → 3 | `kfrc-cfg-x64/src/ra_bridge/{mod.rs, ssa.rs, frame.rs, gap_resolver.rs}` | 拆分重构：RBP 向下偏移 + `emergency_disp(Int)`、`vmovdqu`/`vmovdqu64` 非对齐、8B `LoadFloat`/`StoreFloat`、`Stack->Stack` 向量拷贝、`Call*`/`Ret` XMM 约束、`InlineAsmRendered`、缓存 `KFRC_DUMP_WIMMER` |
| `mir.rs` (641) | Stage 1 → 3 | `kfrc-cfg-x64/src/mir.rs` | 原位演进：分离 `PReg(0..15)` 与 `XmmReg(0..15)`、拆分 3 种 `FloatCast*`、新增 `vreg_classes`/`LoadFloat`/`StoreFloat`/`MInlineAsm.xmm_clobber_mask` |
| **`isel/xmm.rs` (862)** | **Stage 2a** | `L1..500` 删；`L501..862` 迁入 `isel/mod.rs` | **删除 `LoopXmmPlan` 与 XMM 缓存（~-500 LOC）**；后 ~360 行通用标量/ABI 辅助迁回核心 `isel` |
| **`isel/slots.rs` (1,997)** | **Stage 2a → 2b** | *(无 / 仅保留极少通用槽辅助)* | **整体删除 `LoopXmmPlan` 与 `LoopVecPlan`（~-1,400 LOC）** |
| `isel/simd.rs` (1,464) | Stage 2b → 3 | `kfrc-cfg-x64/src/isel/simd.rs` (~400 LOC) | **删除 `vec_slots` LRU 缓存与 `flush_*`（~-1,000 LOC）**，保留纯 `VReg` 选择（3 个 `Vec*`）+ 单用 `rhs_mem` 融合 |
| `isel/block.rs` (1,784) + `inst.rs` (2,661) + `int128.rs` (1,585) + `mod.rs` (489) | Stage 2b → 3 | `kfrc-cfg-x64/src/isel/*` | 清理迁入：删 `detour`（~-200 LOC）、删全部高阶 S-IR 分支、接管 `SYSV_ARG_REGS`/`SYSV_RET_REGS`、`lower_copy_bytes` 改用 `VReg` |
| **`regalloc/mod.rs` (1,720) + `regalloc/rewrite.rs` (2,110)** | **Stage 1 → 2b** | *(无)* | **Stage 1 立即删除 `mfunc.clone()` 并 fail-fast；Stage 2b 整体删除旧线性扫描（-3,830 LOC！）** |
| `regalloc/peephole.rs` (1,129) + `post_cfg.rs` (850) + `shrink_wrap.rs` (465) | Stage 1 → 3 | `kfrc-cfg-x64/src/post_ra/{peephole.rs, post_cfg.rs, shrink_wrap.rs}` | 原位重组：`peephole` 锁定纯 GPR `PReg(0..15)`；`post_cfg` 计入 `vzeroupper` 字节数与向量死溢出区间 |
| `encode.rs` (2,803) + `asm.rs` (232) + `inline_asm_encode.rs` (651) + `runtime.rs` (415) | Stage 1 → 3 | `kfrc-cfg-x64/src/codegen/*` | 原位重组：清零 6 处隐式 XMM 踩踏、活跃 YMM/ZMM 感知条件 `vzeroupper`、`max_local_slot_align > 16` 动态帧重对齐、AVX 门控 VEX + `op × width × target_features` 三态合法性矩阵（SHA-NI legacy 豁免 + 仅 AVX-512F 字节/字前置分块防 `unreachable!`）、修复 `CmpLtS*` `rhs_mem` bug |
| `eval.rs` (673) | Stage 3 | `kfrc-cfg-x64/src/eval.rs` | 原位保留独立机器级参考解释器（支持 256/512-bit 向量校验） |

### 2.5 `crates/kfrc-cfg`（~2.9K LOC）、`crates/kfrc-object` & `crates/rustc_codegen_kfrc`

| 现有文件（LOC） | 迁移阶段 | 目标路径 | 迁移动作 |
| :--- | :---: | :--- | :--- |
| `kfrc-cfg/src/pipeline.rs` (954) + `cross_crate.rs` (1,595) | Stage 5 | **`kfrc-cfg/src/program/{graph.rs, verify.rs, assemble.rs, dce.rs, pipeline.rs}`** | 原位重构：~18 个散装集合收敛为 `ProgramGraph`（`GlobalSymId` 确定性遍历）+ 多波次 BSP 协议，无需再多拆一个 crate |
| `kfrc-cfg/src/lib.rs` (401) + `tests/` (5,606) | Stage 0–6 | `kfrc-cfg/src/lib.rs` + `tests/` | 保留为稳定外部 Facade 与全量回归/差分/四象限测试入口；Stage 3 消除主路径 `TrackedQueryOracle` 空转 |
| `kfrc-object/Cargo.toml` | **Stage 0** | `kfrc-object/Cargo.toml` | 补齐 `[lints] workspace = true`（消灭 workspace lint 继承缺口） |
| `rustc_codegen_kfrc/src/cfg_backend.rs` (1,177) + `abi/vector.rs` + `inmem_lto.rs` | Stage 1 → 5 → 6 | `rustc_codegen_kfrc/src/*` | 修复 `abi/vector.rs` 外部宽向量服从 rustc `FnAbi`（`PassMode::Vector { bytes: 32\|64 }`）；废除 `cfg_backend.rs:262-294` 手写 target-feature 蕴含表改用 rustc 真实有效特征集；修复 `inmem_lto.rs` `fat_lazy` 跨进程重启/缓存淘汰自恢复或失效强检；瘦身删本地 ~18 个符号集合，改喂 `InMemCrateUnit` 驱动 `kfrc-cfg::program::ProgramGraph` 与分片后跨片提升协议 |

---

## 3. 每阶段硬验收门禁与四象限 Zen 4 回归基准

### 3.1 标准两段全量测试命令与分阶段验收清单

> [!IMPORTANT]
> **必须使用仓库两段全量验证命令（P0 门禁修正）**：根目录 [Cargo.toml:13-25](../../../Cargo.toml#L13-L25) 默认仅测试 `kimi-fast-rustc` 且排除了 `crates/rustc_codegen_kfrc`，裸跑 `cargo test` **不会运行任何被重构的 `kfrc-cfg-*` crate 或代码生成壳**！沿用 [README.md:59-66](../../../README.md#L59-L66)，下文所有“两段全量测试”均严格指代：
> ```sh
> # 1. 工作区全部 8 个 crate（须报告实际测试包列表与通过/失败计数；按阶段叠加 KFRC_VERIFY=1 / KFRC_VERIFY_EACH_PASS=1）
> cargo test --workspace
> # 2. 固定工具链（rustc 1.94.1 + rustc-dev）单独运行 codegen 壳测试与跨后端（LLVM ↔ kfrc）链接回归
> (cd crates/rustc_codegen_kfrc && RUSTC_BOOTSTRAP=1 cargo test --lib)
> ```

| 阶段 | 必过正确性门禁（均须报告实际测试包与失败数） | 必过性能 / 结构门禁（与产品目标严格区分） |
| :--- | :--- | :--- |
| **Stage 0** | 两段全量测试（`cargo test --workspace` + 固定工具链 `rustc_codegen_kfrc`）100% 通过 | `kfrc-cfg-regalloc` 零 IR / 零 x64 依赖、0 `#![allow(dead_code)]`、0 `FORGE_*` 遗留开关；`kfrc-object` 继承 workspace lints；纯机械搬迁零行为变化 |
| **Stage 1** | 新增 `Int + Float + Vec128 + Vec256 + Vec512` 混合压力、4 桶槽位着色、环拷贝、RBP/RSP 双帧与 `Stack->Stack` 拷贝随机测试；**在切换 Bank 1 前固化核心前置回归套组**：① 双向非内联宽向量（256/512-bit）跨后端（LLVM ↔ kfrc）全 lane ABI 校验 + 活跃 YMM/ZMM 条件 `vzeroupper` 回归；② `#[repr(align(64))]` 局部 `&T` 传给非内联函数检验 `(ptr as usize) % 64 == 0`（覆盖 4 种栈对齐相位）；③ ISA 合法性矩阵回归（同函数 SHA-NI + AVX2、基础 SSE2-only、仅 AVX-512F 无 BW/VL）；`KFRC_VERIFY=1` 两段全量测试 100% 通过 | `encode.rs` 零隐式 `xmm0..2`/`xmm15` 踩踏；SHA-NI legacy 豁免 + 非 AVX 函数零 `SIGILL` + 仅 AVX-512F 零 `unreachable!`；`InlineAsmRendered` 全走 Wimmer；**消除 `regalloc/mod.rs:80` 每函数 `mfunc.clone()` 与未缓存 `KFRC_DUMP_WIMMER`**；51-crate `ripgrep` 5 变体位精确通过 |
| **Stage 2a** | `KFRC_VERIFY=1 KFRC_VERIFY_EACH_PASS=1` 两段全量测试 + 22-crate 运行套组 + `ripgrep` 5 变体位精确通过 | `LoopXmmPlan` 与 `isel/xmm.rs` 前 ~500 行缓存**彻底删除**（后 ~360 行通用辅助迁回 `isel/mod.rs`）；同机同配置 v1/v2 浮点与 128-bit SIMD 基准无回退 |
| **Stage 2b** | 两段全量测试 + `eval.rs` 256/512-bit 差分测试 + **宽向量 `rhs_mem` 反例回归**（同址插写 `load(p); store(p, new); xor`、部分重叠写 `p+4`、有副作用调用）+ 7-crate `xc_app` 4/4 + `ripgrep` 5 变体位精确通过 | **按完整内存操作数分类验收 `SlimAVX2<3>::find`**（取代漏计 `vpxor ymm, ..., [rsp+off]`（[encode.rs:2546-2558](../../../crates/kfrc-cfg-x64/src/encode.rs#L2546-L2558)）的单纯 `vmovdqu` 计数）：保存该实例（含 192B `[Mask<__m256i>; 3]` 与 96B 3-tuple）的前后 IR、槽归属与热循环反汇编，分类统计**全部内存操作数**（`input_stream` / `rodata_mask` / `stack_mem`），要求热循环 **`stack_mem == 0`**，再以**同机同配置 v1 vs v2 A/B 运行时间差分**判定提速；净删 `isel` ~2,600 行 + 旧线性扫描 ~3,830 行 + `run_simd_wide_build_in_place` ~180 行 |
| **Stage 3** | 严格 `verify_lir` 全量通过 + **`compile_fail` 文档测试**（验证 `&SirFunction` 无法传入 `compile_lir_to_x64`）+ **`LirFunction::try_seal` 非法 S-IR opcode 拒绝单测** + `BoundsCheck` 越界 trap 单测 + `UpdateField` / 紧凑 `{ u32, u32 }` 与多字段 `MakeAggregate` 单测 + **记录 `(size, align)` 的自定义 allocator 回归**（同时覆盖三参 `__rust_dealloc` 与 Perceus 复用 8B vs 64B 对齐拒绝）+ `legalize_i128` 死半字消除单测 | `kfrc-cfg-x64` 仅经校验封口门消费 `&LirFunction` 且零 `kfrc-cfg-opt` 依赖；`isel` 零高阶语义分支；主路径零丢弃式 `TrackedQueryOracle`；3 步 `post_lir`（含后移 `fsched`）取代 `abi::{sink_single_use_constants, eliminate_dead_local_slot_stores}` |
| **Stage 4** | 两段全量测试 + **`AnalysisCache` 只改 CFG 边实参（`goto join(0) → goto join(1)`）重跑 `FactLattice`/`EscapeState` 回归** + 双缓冲换图 `ValueId` 缓存隔离回归 + `KFRC_VERIFY=1` 纪元一致性校验 + `ripgrep` 5 变体 + `semver_http_200k` 位精确通过 | 同机同配置 v1 vs v2 A/B 验收 `semver_http_200k` 与 `hybrid::find_fwd_imp` 热循环栈槽读写消除；`pre_opt_fast` 展开不阻断 Thin-Import；46 → ~30 Pass 整合与 5 处 `FxHashMap` 替换完成；零生产死统计扫描 |
| **Stage 5** | `verify_program_graph` 在 Wave 0 / L-IR / **最终分片后按对象 ELF 封闭性**三点全量通过；**4 项跨 Crate / LTO 必跑回归**：① Thin 具名静态量 `&up_X` 跨内联指针身份相等测试；② 同一对 `(local weak, linked dep strong)` 比较 `off` vs `fat` 语义一致测试；③ 多分片跨 `.o` 晚阶段合成局部符号（`.Lkfrc_lut_*` / `.slow` / ICF）链接测试；④ **两次独立 `kfrc-server` 进程复用同一 Cargo target 缓存（及 RAM 淘汰）的 `fat_lazy` 测试**；51-crate `ripgrep` 全 5 变体零链接错误与确定性产出 | `cfg_backend.rs` + `pipeline.rs` + `cross_crate.rs` 的 18+ 散装集合全部清零；核心工作区保持零第三方依赖 |
| **Stage 6** | 两段全量测试 + **target-feature 正反例回归**（覆盖 `(caller: vpclmulqdq, callee: avx512f)` 必拒绝，以及两个不同未知 feature 必拒绝）+ 四象限自动化门禁 + 仓库静态守卫全绿 | 同机同配置 v1 vs v2 A/B 全量四象限无正确性/编译耗时回退；仓库静态守卫全部强制启用 |

> **产品性能目标（与上方客观验收门禁严格分离，非未实测结论）**：本重构的长期产品目标为在 Zen 4 上将 `SlimAVX2<3>::find` 逼近 ~1.1× LLVM non-LTO、`semver_http_200k` 从 1.83× 收窄至 ~1.15×–1.25× LLVM non-LTO、51-crate `ripgrep -j1` 迈向 ~1.15× LLVM non-LTO，同时保持 Fat LTO 编译耗时 ~0.65× LLVM non-LTO；各阶段是否达标均以**同机同配置的实际 v1 vs v2 A/B 实测数据与热循环反汇编取证**为准。

### 3.2 四象限 Zen 4 自动化回归门禁（贯穿 Stage 1 → Stage 6）

每次阶段切换前后均在 **AMD EPYC 9Y24 (Zen 4)** 以相同配置采集 **v1 vs v2 A/B 对比**（编译耗时、`.text` 体积、`-j1` 运行耗时与关键函数机器码/IR 取证）：
- **象限 1（纯标量跨 crate）**：`xc_perbyte_4mb`、`xc_token_4mb`（验证 v2 相对 v1 无退化）
- **象限 2（Rust 迭代器 + 解析器抽象）**：`semver_http_200k`（监控 `parse_headers_iter_uninit` 循环栈访问数、`semver::parse::identifier` 字节加载数及 v1/v2 A/B 提速）
- **象限 3（手写 AVX2 SIMD）**：`ripgrep` `regex_altern`（保存 `SlimAVX2<3>::find` 前后 IR、槽归属与热循环反汇编，分类统计**全部内存操作数** `input_stream` / `rodata_mask` / `stack_mem`，检验 `stack_mem == 0` 并做 v1/v2 A/B 计时）
- **象限 4（巨型状态机 + 整程序 Fat LTO）**：51-crate `ripgrep 15.2.0`（编译耗时、`sum_be`、`.text` 体积、`hybrid::find_fwd_imp` 指令数与栈帧）

---

## 4. 细粒度代码审查（9 维度）增量整合、反过度重构红线与静态守卫

基于 `/finegrained-refactor-code-review` 对基线 `main @ 82b2a3a` 的 9 维度取证审查（已去重前述 5 大架构问题），将以下增量发现直接融入 Stage 0–6：

### 4.1 细粒度审查增量发现与落地阶段（均为源码静态取证确认）

| 优先级 & 维度 | 精确位置（`82b2a3a`） | 实证问题 | 落地改法与预计收益 | 归属阶段 |
| :--- | :--- | :--- | :--- | :---: |
| **P0 · 性能克隆**<br>（Dim 7.1） | [regalloc/mod.rs:80](../../../crates/kfrc-cfg-x64/src/regalloc/mod.rs#L80) | 生产路径每个函数跑 Wimmer 前先整份 `let mut cloned = mfunc.clone();` 仅防 legacy 回退 | Wimmer fail-fast 后原地 `&mut *mfunc` 分配；**消除全程序每函数一次 `MFunc` 完整深拷贝** | **Stage 1** |
| **P0 · 测试渗入生产**<br>（Dim 5.2 / 9.1） | [loops/mod.rs:191-194](../../../crates/kfrc-cfg-opt/src/loops/mod.rs#L191-L194)、[loops/autovec.rs:7-66](../../../crates/kfrc-cfg-opt/src/loops/autovec.rs#L7-L66) | `HotLoop` 末尾额外重算 `DomTree` + `predecessors` 跑 `analyze_guardless_vectorizable_loops`，但 `stats.guardless_vectorizable_loops` **生产零消费者**，仅 1 个单测（`integration_and_fuzz.rs:675`）断言 | 从生产管线摘除（改为测试专用辅助或在真实 `autovec` 路径计数）；**消除每热循环函数末尾一次冗余 `DomTree` + 全循环扫描** | **Stage 4** |
| **P0 · 空转抽象**<br>（Dim 5.2 / 7.1） | [kfrc-cfg/src/lib.rs:197-199,229](../../../crates/kfrc-cfg/src/lib.rs#L197-L199)、[abi.rs:78](../../../crates/kfrc-cfg-ir/src/abi.rs#L78) | 主路径 `optimize_and_lower_prepared_function` 每次构造 `TrackedQueryOracle` 向 `RefCell<QueryDeps>` 记账所有布局查询，最后直接 `let _deps = ...` 丢弃 | `abi_lower` 直接借用 `&RecordedTypes` 零分配查询，仅单函数 `CodeCache` 入口按需挂适配器；**消除主路径每函数 `RefCell<QueryDeps>` 堆分配** | **Stage 3** |
| **P0 · 热路径环境变量**<br>（Dim 5.4 / 7.1） | [wimmer/bridge.rs:1737,1942](../../../crates/kfrc-cfg-x64/src/wimmer/bridge.rs#L1737)、[wimmer/regalloc.rs:308,314,1528,1535](../../../crates/kfrc-cfg-x64/src/wimmer/regalloc.rs#L308) | `bridge.rs` 每函数调用 2 次未缓存 `std::env::var_os("KFRC_DUMP_WIMMER")`；`regalloc.rs` 残留 4 个 `FORGE_*` 遗留环境变量 | `KFRC_DUMP_WIMMER` 收进 `PassEnv` `OnceLock`；清理或收编 `FORGE_*`；**消除每函数 2 次系统环境变量查找** | **Stage 0 → 1** |
| **P1 · 数据结构 & 确定性**<br>（Dim 7.2 / 8.3） | [devirt.rs:20](../../../crates/kfrc-cfg-opt/src/devirt.rs#L20)、[slp.rs:16](../../../crates/kfrc-cfg-opt/src/slp.rs#L16)、[fsched.rs:17](../../../crates/kfrc-cfg-opt/src/fsched.rs#L17)、[loop_ext.rs:15](../../../crates/kfrc-cfg-opt/src/loop_ext.rs#L15)、[module_opt.rs:16](../../../crates/kfrc-cfg-opt/src/module_opt.rs#L16)；[pipeline.rs:520,733](../../../crates/kfrc-cfg/src/pipeline.rs#L520)、[cross_crate.rs:708-952](../../../crates/kfrc-cfg/src/cross_crate.rs#L708) | 5 个热 pass 误用随机种子 SipHash 的 `std::collections::{HashMap, HashSet}`；模块级遍历直接迭代无序 `HashMap` | 统一换 `kfrc_body::fx_hash`；`ProgramGraph` 以密集 `GlobalSymId` 顺序遍历；**消除随机 SipHash 与构建顺序非确定性** | **Stage 4 → 5** |
| **P1 · 重复工具与散参数**<br>（Dim 4.2 / 4.5） | [forward/mod.rs:1491](../../../crates/kfrc-cfg-opt/src/forward/mod.rs#L1491)、[fsched.rs:42](../../../crates/kfrc-cfg-opt/src/fsched.rs#L42)、[module_opt.rs:59,103](../../../crates/kfrc-cfg-opt/src/module_opt.rs#L59)、[memcpyopt/mod.rs:237](../../../crates/kfrc-cfg-opt/src/memcpyopt/mod.rs#L237)、[idioms.rs:32](../../../crates/kfrc-cfg-opt/src/idioms.rs#L32)、[forward/inline.rs:167,652,839](../../../crates/kfrc-cfg-opt/src/forward/inline.rs#L167) | 恒等包装 `const_scalar_of`；`for_each_term_operand` 重复 3 份；`peel_copy*` 重复 3 份；指针偏移追踪重复 4 份；`forward/*` 5 处 `too_many_arguments` | 统一上收至 `kfrc-cfg-ir::{ir, alias}` 与 `util.rs`；`forward/*` 散参数收进 `CopyingContext`；**消除多份漂移实现与 5 处 lint 豁免** | **Stage 3 → 4** |
| **P1 · 平行数组封装**<br>（Dim 2.4 / 4.1） | [ir.rs:571-604](../../../crates/kfrc-cfg-ir/src/ir.rs#L571-L604) | `Function` 直接暴露 `pub insts`/`tys`/`facts` 三条平行数组与 `pub stage: IrStage`，外部可破坏长度对齐与阶段不变量 | 封装为 `InstTable`（维持 16B SoA 布局）+ 删 `pub stage`（由 `SirFunction`/`LirFunction` 取代） | **Stage 3 → 4** |
| **P1 · Lint 继承与死码遮蔽**<br>（Dim 8.3） | [kfrc-object/Cargo.toml](../../../crates/kfrc-object/Cargo.toml)、[wimmer/regalloc.rs:1](../../../crates/kfrc-cfg-x64/src/wimmer/regalloc.rs#L1) | `kfrc-object` 未继承 `[lints] workspace = true`；`wimmer/regalloc.rs:1` 挂整文件 `#![allow(dead_code)]` | 补齐 workspace lints 继承并清零 `#![allow(dead_code)]` | **Stage 0** |

### 4.2 明确不建议改动的清单（反过度重构红线）

以下组件经逐项核验属于**合理复杂度、性能必需布局或独立验证锚点**，迁移期间**明确不动、不强行合并**：
1. **`Function` 的 16B `InstRec` + `tys` + `facts` SoA 分离内存布局**：仅封装进 `InstTable` 私有同步边界，**严禁合并成 AoS 大结构体**（会破坏 16B 缓存行密度拖慢编译速度）；
2. **`kfrc-body` 外部稳定契约（`Body`/`TypeTable`/`RecordedTypes`/`EncodedFunction`）**：跨 `rustc_codegen_kfrc` 独立工作区稳定边界，仅做 `TypeShape::Simd` 与 `Simd128Op::arity` 最小增量，不重命名也不拆分；
3. **`encode.rs` 中 6 处 `emit_vex_*`/`emit_evex512_*` 的多参数签名**：参数直接对应 Intel SDM VEX/EVEX 硬件位段（`mmmmm/pp/w/l/opcode/dst/lhs/rhs`），强套临时 struct 反而降低编码可读性；
4. **`kfrc-cfg-ir/src/eval.rs` 与 `kfrc-cfg-x64/src/eval.rs` 两套独立解释器**：分别是 IR 语义参考模型与 x64 机器级参考模型，属于锁步差分验证锚点，绝非重复代码；
5. **`ir.rs`（`Opcode`）与 `mir.rs`（`MInst`）的集中表驱动 `match` 分发**：直白清晰，不强拆成零碎小函数；
6. **`heap_opt.rs`（`heapfwd`/`perceus`/`heap2stack`）**：保持隔离在独立模块并由 `FuncFlags::HAS_HEAP_OPS` O(1) 跳过，不花额外精力重写，也不误删现有回归覆盖。

### 4.3 建议沉淀进 CI 的仓库静态守卫（Allow 表只减不增）

| 守卫项 | 机器校验规则 | 引入时机 |
| :--- | :--- | :---: |
| **Crate 依赖与零外部依赖守卫** | `kfrc-cfg-regalloc` 零 IR/x64 依赖；`kfrc-cfg-x64` 零 `kfrc-cfg-opt` 依赖；核心 6 个编译器 crate 零第三方依赖 | Stage 0 / 3 |
| **Lint 继承与无死码遮蔽守卫** | 主工作区 100% 子包声明 `[lints] workspace = true`；核心 crate 零 `#![allow(dead_code)]`、`#![forbid(unsafe_code)]` 全覆盖 | Stage 0 |
| **容器确定性与热路径哈希守卫** | `crates/kfrc-cfg*` 非测试源码禁止 `std::collections::{HashMap, HashSet}`（强制 `kfrc_body::fx_hash` 或有序容器） | Stage 4 |
| **环境变量白名单守卫** | 生产源码禁止新增未登记在 `PassEnv` / `rustc_codegen_kfrc::config` 之外的 `std::env::var*` 调用 | Stage 1 |
| **零死统计 / 零旧 `SimdWide` 守卫** | Stage 2b 后禁止重新引入 `Opcode::SimdWide` / `LoopVecPlan` / `LoopXmmPlan`；生产管线不运行仅单测读取的统计遍历 | Stage 2b / 4 |
