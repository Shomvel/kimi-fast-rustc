# `cfg v2` 现有代码迁移、细粒度审查整合与分阶段落地计划

本文档给出从当前 v1 代码库（基线 `82b2a3a`）迁移至 `cfg v2` **7-Crate 精简架构**的**逐文件映射表**、**绞杀者（Strangler-Fig）分阶段切换路线**、**9 维度细粒度代码审查（`/finegrained-refactor-code-review`）增量清理整合**、**明确不建议改动清单**以及**每阶段硬验收门禁与仓库静态守卫**。

> **核心工程原则：禁止“大爆炸式另起炉灶重写”与无谓重命名**
> 1. **仅新拆 1 个叶 Crate（`kfrc-cfg-regalloc`，Stage 0）**；现有 `kfrc-cfg-{ir,opt,x64}` 与 `kfrc-cfg` 全程**原位演进**（`ProgramGraph` 直接落户 Tier 3 `kfrc-cfg::program`），绝不制造 `kfrc-cfg-ir` / `kfrc-cfg2-ir` 双套 IR 并存断层，也零破坏 5,606 行集成测试与 `rustc_codegen_kfrc` 导入路径；
> 2. **先立回归护栏、严格按依赖顺序切路径**：Stage 0 首要补全仓库 **3 段全量验证命令**（根目录裸 `cargo test` 漏跑全部被重构 crate，且 `rustc_codegen_kfrc` 的 `cargo test --lib` 漏跑基线 16 个 `tests/*/run.sh` 端到端跨后端测试！见 §3.1）；各专项回归严格对齐到其对应功能落地 Stage（Stage 1 验收 `TargetFeatureSet`/ISA 合法性矩阵/64B 动态对齐/非交换 SSE2 & SHA-NI/`InlineAsmRendered`；Stage 2b 验收双向 256/512-bit 跨后端 ABI/`TailCallDirect` `vzeroupper`/`rhs_mem`/`SlimAVX2<3>`；Stage 5 验收 `Safe ICF` 禁用 `kfrc-object` 二次折叠/`STB_LOCAL` alpha-rename/Thin 身份/ELF 强弱/`fat_lazy` 失效强检与 `-O0` 物化），每个 Stage 均保持 3 段全量测试与 **51-crate `ripgrep 15.2.0`** 100% 通过；
> 3. **优先删除复杂度而非搬运复杂度**：同步落地 7 项结构收敛（7-Crate、3 个 `Vec*` 操作码、统一 `dead_slot_dse`、相邻写合并、`fsched` 后移 L-IR 吸收 `sink_single_use_constants`、3 步 `post_lir`、4→2 `LoopSpineCloner` + 独立多块 `peel`）与 8 项细粒度审查清理。

---

## 1. 分阶段绞杀者迁移路线图（Stage 0 → Stage 6）

```mermaid
flowchart TD
    S0["Stage 0: 补齐 3 段全量测试命令 (含 tests/*/run.sh) + 抽出唯一叶 Crate kfrc-cfg-regalloc<br/>(清 #![allow(dead_code)]/wimmer/mod.rs:9,11/FORGE_*; 补齐根包与 kfrc-object workspace lints 及 forbid(unsafe_code))"] --> S1
    S1["Stage 1: 前移 TargetFeatureSet + Wimmer 多宽底座 + 后端去雷<br/>(先修 target_config(sess) + 清 x86.rs:210/shuffle.rs:116; 4桶含回退/pair_slots/分宽scratch/非交换SSE2&SHA-NI EarlyDef/<br/>动态帧重对齐4不变量/RBP偏移/RematBase R11/8B LoadFloat全链路/PReg+XmmReg/FloatCast拆分/<br/>encode零clobber+AVX门控vzeroupper含TailCallDirect+ISA合法性矩阵含vpclmulqdq与L2649/<br/>InlineAsmRendered callee-saved clobber+in/out展开+asm.rs kx<n>; 删 mfunc.clone() 与收编 7 处 env::var)"] --> S2A
    S2A["Stage 2a: Float + Simd128 → Wimmer Bank 1<br/>(零 IR 改动, 5-op VecWide 桥接保护; 迁回 xmm.rs:501-862, 扩展 eliminate_dead_vreg_defs, 净删 xmm.rs:1-500 + LoopXmmPlan ~1,140 行)"] --> S2B
    S2B["Stage 2b: 一等 SSA Vec256/512 + 前端 128-bit 迁移 + 双向宽向量 ABI<br/>(TypeShape::Simd + rustc_codegen_kfrc 128-bit u128 迁移 + 14 处 <=16B 修复 + sroa 6 处全修 + copy_fwd 新 Load 转发 +<br/>6 处 isel PassMode::Vector(32/64) + >8 向量栈参 + IndirectOnStack + x64/eval.rs;<br/>净删 LoopVecPlan/vec_slots/detour ~1,660 行 + 旧线性扫描 ~3,830 行 + simd_wide_build_in_place 180 行)"] --> S3
    S3["Stage 3: Sir/Lir 编译期隔离 + InstTable SoA 封装 + 3 步 post_lir<br/>(去生产 TrackedQueryOracle 空转与死 summaries; verify_lir 承载 simd_legality 特征门禁; 补齐 UpdateField/MakeAggregate含Load物化/Field on Simd/无符号BoundsCheck/3参HeapFree及7+消费者+heap_opt soundness;<br/>legalize_i128 + 3 步 post_lir 含轻量代数折叠/共享 dead_slot_dse/后移 fsched; x64 仅消费 &LirFunction)"] --> S4
    S4["Stage 4: Turboshaft CopyingPhase + 中端大整合 (46 → ~31 Pass)<br/>(细粒度语义 mutator + 5维 AnalysisCache 移出 loop_depth/escape_* + 封装 edge_args/extra;<br/>即时终结符折叠 + 活槽紧缩 + 双点 SROA + dse→store_coalesce + post-cleanup store_coalesce +<br/>LoopSpineCloner 4→2 + 独立 peel.rs + pre_opt_fast 展开清 has_loops + 删死统计 + 5处 FxHashMap + CopyingContext)"] --> S5
    S5["Stage 5: 在 kfrc-cfg 内建立 kfrc-cfg::program 与 ProgramGraph<br/>(收敛 ~18 散装集合 + 删 Function::data_objects 改 ProgramDataView + 停用 kfrc-object 无条件 ICF +<br/>全部引用可重写后的 STB_LOCAL alpha-rename + Thin unnamed_address + Fat Func/Data 强胜弱 + fat_lazy 方案B失效强检与-O0物化 + 跨片改名重写重定位)"] --> S6
    S6["Stage 6: 硬护栏 + 精确无重复 net_added_so_far InlinePolicy + 静态守卫 + 四象限门禁<br/>(落地仓库静态守卫表与全量 Zen 4 四象限回归验收)"] --> S6B
    S6B["Stage 6b → Stage 7: Rust 语义深度利用增强 (见 rust-semantics.md)<br/>(Tier A: is_freeze解锁&Struct / inhabited_variants+scalar_validity+对齐KnownBits / SliceLen上界 / Offset+Unchecked / StorageLive+Dead;<br/>Tier B: 结构体字段权限+内联Unique保留+ReadOnlyEscaped / 真实MIR GlobalAlloc激活)"]
```

---

## 2. 现有代码逐 Crate / 逐文件迁移映射表（基线 `82b2a3a`）

> 逐 Pass 改造细节（46 → ~31 整合路径）见 [pass-by-pass-migration.md](pass-by-pass-migration.md)；按 Stage 索引的 L1–L53、历史故障与 `verify` 不变量见 [known-landmines.md](known-landmines.md)；7 项 Rust 语义利用增强（Tier A Stage 6b + Tier B Stage 7）见 [rust-semantics.md](rust-semantics.md)。

### 2.1 `crates/kfrc-body`（~2.8K LOC — 保留现有类型系统，封装发号与导入）

| 现有文件（LOC） | 迁移阶段 | 目标路径 | 迁移动作 |
| :--- | :---: | :--- | :--- |
| `types.rs` (211) | Stage 2b | `kfrc-body/src/types.rs` | 原位演进：新增 `TypeShape::Simd { element: TyId, lanes: u16, nominal: Option<String> }` |
| `body.rs` (1,405) / `oracle.rs` (896) / 其余 | Stage 1 → 2b | `kfrc-body/src/*` | 私有化 overlay 的本地表，跨 owner 经 `RecordedTypes` 导入；复用 `Simd128Op` 73 变体枚举（别名为 `SimdOp`），**修复 `ShrU16Imm`/`Shl16Imm`/`ShrU32Imm`/`ShrU64Imm` 的 `arity() == 1`** |

### 2.2 `crates/kfrc-cfg-ir`（~11.6K LOC）→ 原位瘦身 + 迁出 `lowering/` 与 `kfrc-cfg::program`

| 现有文件（LOC） | 迁移阶段 | 目标路径 | 迁移动作 |
| :--- | :---: | :--- | :--- |
| `ir.rs` (1,689) | Stage 1 → 4 | `kfrc-cfg-ir/src/{ir/{mod,opcode,inst_table,function}.rs, target_features.rs, stage.rs, simd.rs, sidetable.rs, analysis.rs}` | 原位拆分重构：Stage 1 挂 `target_features: TargetFeatureSet`；Stage 2b 换为 3 个静态形态 `Vec*` + `ConstData::VecZero`；Stage 3–4 按 `ir/{mod,opcode,inst_table,function}.rs` 拆分（保留集中表驱动 `Opcode`）、封装 `InstTable`（16B SoA）+ `SirFunction`/`LirFunction::try_seal` + 细粒度语义 mutator（覆盖 `edge_args`/`extra`）+ 5 维 `AnalysisCache`（移出 `loop_depth`/`escape_*`） |
| `alias.rs` (285) | Stage 4 | `kfrc-cfg-ir/src/alias.rs` | 原位强化：收口全仓 4 处重复指针基址追踪（`trace_base_offset` / `trace_slot_offset` / `trace_indexed_offset`） |
| `build.rs` (3,800) | Stage 2b → 3 | `kfrc-cfg-ir/src/build/{mod.rs, slots.rs, place.rs, rvalue.rs, stmt.rs}` | 原位拆分为 5 子模块：`place.rs` 按元数据种类和元素布局投影（L48）；直产 3 个 SSA `Vec*`；修复 `can_be_pure_ssa:847`、`Transmute:1881/3167`、`Aggregate:1985`、`classify_slot_locals:1091/926/1042`、`InlineAsm:2412/2436/2502/2614`、`IndirectOnStack` 与三参 `HeapFree`；产出 `SirFunction` |
| `verify.rs` (321) | Stage 2b → 3 | `kfrc-cfg-ir/src/verify.rs` | 原位强化：`verify_sir` 校验结构、语义类型、arity 与位宽；`verify_lir` 禁高阶 op 残留并承载 `simd_legality(..., effective_features)` 特征门禁（不误杀未内联的 `httparse` helper） |
| `dump.rs` (275) / `pass_env.rs` (119) | Stage 1 → 3 | `kfrc-cfg-ir/src/{dump.rs, pass_env.rs}` | 原位演进：`pass_env.rs` 吸收 `KFRC_DUMP_WIMMER` 等全部环境变量为统一 `OnceLock` 白名单 |
| `eval.rs` (1,092) | Stage 2b | `kfrc-cfg-ir/src/eval.rs` | 原位演进：`EvalValue` 新增 `Vec256([u8; 32])` / `Vec512([u8; 64])`（保留独立 IR 语义参考锚点） |
| `abi.rs` (1,335) | Stage 2b → 3 | **`kfrc-cfg-opt/src/lowering/{abi_lower.rs, post_lir.rs}`**（`SYSV_ARG_REGS`/`SYSV_RET_REGS` 迁入 `kfrc-cfg-x64`） | 迁出 IR 层：修复 32B/64B `Field`/`VariantPayload`、补齐 `UpdateField`/按 rustc layout 分类的 `MakeAggregate`/`BoundsCheck` 块切分/`HeapAlloc`/三参 `HeapFree -> Call(__rust_dealloc)`；去生产 `TrackedQueryOracle` 空转；**删除重复的 `sink_single_use_constants`（L725，由后移 `fsched` 吸收）与 `eliminate_dead_local_slot_stores`（L835，由共享 `dead_slot_dse` 吸收）** |
| `summary.rs` (2,628) | Stage 2b → 5 | 拆为两处：<br>1. `kfrc-cfg-ir/src/summary.rs`（单函数 `FunctionSummary` + `mem_access_bytes` 32B/64B）<br>2. **`kfrc-cfg/src/program/{fnattrs.rs, merge_fns.rs, safe_icf.rs}`** | 拆分重构：单函数摘要留在 IR，全程序属性/合并（含 `CanonView::word_class` & L1748 修复）与 ICF 归位 `kfrc-cfg::program` |

### 2.3 `crates/kfrc-cfg-opt`（~24.4K LOC）→ 原位大整合（净减 ~2,500+ 行重复代码）

| 现有文件（LOC） | 迁移阶段 | 目标路径 | 迁移动作 |
| :--- | :---: | :--- | :--- |
| `forward/mod.rs` (1,705) + `inline.rs` (910) | Stage 2b → 4 → 6 | `kfrc-cfg-opt/src/{engine/{copying.rs, context.rs}, reducers/inline_reducer.rs, policy/inline.rs}` | 拆分重构：机制与策略彻底解耦；跨 owner 导入完整类型记录（含 `vectors`、布局、validity）；内联同时重写指针域；删 `forward/mod.rs:1491` 恒等 `const_scalar_of`；`CopyingContext` 消灭 5 处 `too_many_arguments` |
| `forward/reduce.rs` (2,625) + `algebra.rs` (273) + `idioms.rs` (929) | Stage 2b → 4 | `kfrc-cfg-opt/src/reducers/{inst_simplify.rs, gvn.rs, store_coalesce.rs}` | 拆分整合：剥离 GVN 与算术规范化；`endian` 写路径并入 `store_coalesce.rs`，读路径归 `inst_simplify.rs` |
| `forward/cfg_simplify.rs` (2,196) | Stage 2b → 4 | `kfrc-cfg-opt/src/reducers/{branch_elim.rs, block_param_opt.rs, inst_simplify.rs}` | 拆分重构：空块/Variant 穿透留 `branch_elim.rs`，块参数窄化/常量比较折叠/冗余参数消除拆入 `block_param_opt.rs`，`downgrade_dead_overflow_binops` 归入 `inst_simplify.rs`；消费 `AnalysisCache`，删 L17–23 旧向量预头 hack |
| `forward/path_mem.rs` (1,248) + `memcpyopt/*.rs` (2,511) | Stage 2b → 4 | `kfrc-cfg-opt/src/reducers/{load_elim.rs, dse.rs, store_coalesce.rs, memcpy_opt.rs}` | 整合瘦身：**Stage 2b 为 `copy_fwd.rs` 新增 `Opcode::Load` 转发后再删 `run_simd_wide_build_in_place`（-180 LOC）**；Stage 4 收口 `dse.rs`（统一 `dead_slot_dse` + 块内覆写）与 `store_coalesce.rs`（保持 `dse → store_coalesce` + post-cleanup），删 4 份重复指针追踪 |
| `forward/sroa.rs` (1,327) | Stage 2b → 4 | `kfrc-cfg-opt/src/reducers/sroa.rs` | 原位演进：32B/64B `Simd` + 同宽位兼容 + 纯向量数组 `256B` 上限 + `Early-SROA` 常量 `IndexAddr` + 完整 `Post-Inline` 触发条件 |
| `lattice.rs` (1,048) + `util.rs` (95) | Stage 4 | `kfrc-cfg-opt/src/analysis/{lattice.rs, util.rs}` | 原位迁入（接入 5 维 `AnalysisCache`，保留唯一 `const_scalar_of`） |
| `scalar_ext.rs` (2,457) | Stage 2b → 5 | `kfrc-cfg-opt/src/{reducers/{switch_lut.rs, tagsplit.rs, smallcopy.rs, slice_cmp.rs}, loops/heap_opt.rs}` | 拆分为 5 个独立文件：`heapfwd` 归入冻结的 `heap_opt.rs`；`switch_lut`（返回 `Vec<DataObject>` 适配并行波次）、`tagsplit`、`smallcopy`、`slice_cmp` 各自独立成模块 |
| `fsched.rs` (642) | Stage 3 → 4 | **`kfrc-cfg-opt/src/lowering/fsched.rs`** | **后移至 `post_lir` 第 3 步**：吸收并删除 `abi::sink_single_use_constants`；替换为 `FxHashMap` 并删重复 `for_each_term_operand` |
| `loops/*.rs` (5,615) + `loop_ext.rs` (1,601) + `slp.rs` (798) | Stage 2b → 4 | `kfrc-cfg-opt/src/loops/{mod.rs, heap_opt.rs, peel.rs, licm_bce.rs, cloner.rs, unroll.rs, promote.rs, autovec.rs, slp.rs, idiom.rs, bump.rs}` | 大整合：抽出共享 `LoopSpineCloner` 将 `unroll.rs` 4 套展开收口为 2 入口，保持多块 `peel.rs` 独立并拒克隆 `InlineAsm`；`promote` 放开 `is_scalar`/`sz`/`same_repr`；`heap_opt` 适配 3 参 `HeapFree` 并修 `heap2stack`/`heapfwd` soundness；`slp` 补屏障白名单；`autovec` 删死统计；统一换 `FxHashMap` |
| `legalize.rs` (864) | Stage 3 | `kfrc-cfg-opt/src/lowering/legalize.rs` | 迁入 `lowering/` 关口，死半字消除并入 3 步 `post_lir::lir_cleanup` |
| `devirt.rs` (843) | Stage 2b → 4 | `kfrc-cfg-opt/src/reducers/devirt.rs` | 留在 `kfrc-cfg-opt` 供单函数与 `kfrc-cfg::program` 共用，替换 `std::collections::HashMap` → `FxHashMap` |
| `module_opt.rs` (2,075) | Stage 2b → 5 | **`kfrc-cfg/src/program/{ipcp.rs, argfacts.rs, fastpath.rs}`** | 迁出单函数优化器归位 `kfrc-cfg::program`，统一换 `FxHashMap` |

### 2.4 `crates/kfrc-cfg-x64`（~30.0K LOC）→ `kfrc-cfg-regalloc` + `kfrc-cfg-x64`（**净删 ~6,630 行！**）

| 现有文件（LOC） | 迁移阶段 | 目标路径 | 迁移动作 |
| :--- | :---: | :--- | :--- |
| `wimmer/reg.rs` (228) + `moves.rs` (288) + `regalloc.rs` (6,741) + `regalloc/tests.rs` (2,419) | **Stage 0 → 1** | **`kfrc-cfg-regalloc/src/{reg.rs, ir.rs, moves.rs, liveness.rs, scan.rs, recolor.rs, spill_color.rs, post_edits.rs, allocator.rs, tests/{unit,remat,stress_fuzz}.rs}`** | **唯一新拆叶 Crate**：清 `#![allow(dead_code)]`/`wimmer/mod.rs:9,11` 与 `FORGE_*`；将 6.7K 行 `regalloc.rs` 按阶段拆为 `ir`/`liveness`/`scan`/`recolor`/`spill_color`/`post_edits`/`allocator`（并将 2.8K 行 `tests.rs` 拆为 3 组），补齐 4 桶（含 L1235 回退）/`place_slots` 桶 0/`bank_count[1]`/`new_slot`/`pair_slots` `Vec<(u32,u32)>`/分宽 scratch 与压力测试 |
| `wimmer/bridge.rs` (3,116) | Stage 1 → 3 | `kfrc-cfg-x64/src/ra_bridge/{mod.rs, pre_ra.rs, ssa.rs, frame.rs, gap_resolver.rs, operands.rs}` | 拆为 6 子模块并重构：CFG 规整/固定寄存器展开入 `pre_ra.rs`，操作数表集中入 `operands.rs`（合并重复 `visit`/`rewrite`）；补齐非交换 legacy SSE2/SHA-NI `EarlyDef`、动态帧重对齐 4 不变量、RBP 偏移 + `emergency_disp(Int)`、`RematBase` live `R11` 保护、`vmovdqu`/`vmovdqu64`、8B `LoadFloat`/`StoreFloat`、`Stack->Stack` 拷贝、`Call*`/`TailCall`/`Ret` XMM 约束、`InlineAsmRendered` callee-saved clobber + `in/out` 展开、缓存 `KFRC_DUMP_WIMMER` |
| `mir.rs` (641) | Stage 1 → 3 | `kfrc-cfg-x64/src/mir.rs` | 原位演进：分离 `PReg(0..15)` 与 `XmmReg(0..15)`、拆分 3 种 `FloatCast*`、新增 `vreg_classes`/`func_allows_avx`/`ret_is_wide_vec`/`CallLayout`/`frame_align`/`has_wide_vec_arg`/`LoadFloat`/`StoreFloat`/`MInlineAsm.xmm_clobber_mask` |
| **`isel/xmm.rs` (862)** | **Stage 2a** | `L1..500` 删；`L501..862` 迁入 `isel/mod.rs` | **删除 XMM 缓存（~-500 LOC）**；后 ~360 行通用标量/ABI 辅助迁回核心 `isel`（并修复 L732–760 `>8` 向量栈参） |
| **`isel/slots.rs` (1,997)** | **Stage 2a → 2b** | `kfrc-cfg-x64/src/isel/slots.rs`（~530 LOC：保留 L6–533 槽着色与 L1859–1997 辅助；删 L539–1857） | **精准删除 `LoopXmmPlan`（Stage 2a ~-639 LOC）与 `LoopVecPlan`（Stage 2b ~-679 LOC）**；保留 `assign_colored_slot_offsets`（计算 `max_local_slot_align`）并扩展 `eliminate_dead_vreg_defs` 支持 Bank-1 |
| `isel/simd.rs` (1,464) | Stage 2b → 3 | `kfrc-cfg-x64/src/isel/simd.rs` (~680 LOC) | **保留 L6–257/L1041+ 通用标量辅助（`emit_cmp`/`select_mem_op`/`const_div`）**，**删除 `vec_slots` LRU 缓存与 `flush_*`（~-780 LOC）**，改纯 `VReg` 选择 + 安全 `rhs_mem` 融合 |
| `isel/block.rs` (1,784) + `inst.rs` (2,661) + `int128.rs` (1,585) + `mod.rs` (489) | Stage 2b → 3 | `kfrc-cfg-x64/src/isel/{mod,slots,block,terminator,inst,call,mem,inline_asm,simd,int128}.rs` | 拆分瘦身并清理：`block.rs` 拆出 `terminator.rs` 并删 `detour`（~-200 LOC）；`inst.rs` 拆出 `call.rs`/`mem.rs`/`inline_asm.rs`；补 6 处 `PassMode::Vector { bytes: 32\|64 }` 与 `IndirectOnStack`、删高阶 S-IR 分支、接管 `SYSV_ARG_REGS`/`SYSV_RET_REGS`、`lower_copy_bytes` 改用 `VReg` |
| **`regalloc/mod.rs` (1,720) + `regalloc/rewrite.rs` (2,110)** | **Stage 1 → 2b** | 迁出 `RegAllocStats`/`allocate_registers`/`shift_local_rbp_offsets` 后删除 | **Stage 1 立即删除 `mfunc.clone()` 并 fail-fast；Stage 2b 迁出复用辅助后整体删除旧线性扫描（~-3,830 LOC！）** |
| `regalloc/peephole.rs` (1,129) + `post_cfg.rs` (850) + `shrink_wrap.rs` (465) | Stage 1 → 3 | `kfrc-cfg-x64/src/post_ra/{peephole.rs, post_cfg.rs, shrink_wrap.rs}` | 原位重组：`peephole` 同步 `StoreFloat` 失效 `mem_cache`；`post_cfg` 接入 `LoadFloat`/`StoreFloat` 死溢出与 `uses_wide_vec && func_allows_avx && !ret_is_wide_vec`；`shrink_wrap` 增 `frame_align <= 16` 守卫 |
| `encode.rs` (2,803) + `asm.rs` (232) + `inline_asm_encode.rs` (651) + `runtime.rs` (415) | Stage 1 → 3 | `kfrc-cfg-x64/src/codegen/{mod,encode,encode_gpr,encode_float,encode_simd,asm,inline_asm_encode,runtime}.rs` | 按指令域拆分 `encode.rs`（保留 6 处 VEX/EVEX 多参签名）并重组：清 6 处隐式 XMM 踩踏（含 `CmpGtU8`/`CmpLtU8` `rhs_mem`）、`func_allows_avx` 门控 VEX 与 `vzeroupper`（含 `TailCallDirect` + SHA-NI clobber）、动态帧重对齐 `lea rsp` 恢复、完整合法性矩阵（含 `vpclmulqdq`/L2649）、修 `asm.rs:149-152` `kx<n>` XMM clobber |
| `eval.rs` (673) | Stage 2b | `kfrc-cfg-x64/src/eval.rs` | 原位升级独立机器级参考解释器（支持 256/512-bit 向量、`XmmReg`、`LoadFloat`/`StoreFloat`、拆分 `FloatCast*` 与动态帧重对齐） |

### 2.5 根包、`crates/kfrc-cfg`、`crates/kfrc-object` & `crates/rustc_codegen_kfrc`

| 现有文件（LOC） | 迁移阶段 | 目标路径 | 迁移动作 |
| :--- | :---: | :--- | :--- |
| 根 `Cargo.toml` & `kfrc-object/{Cargo.toml, src/lib.rs}` | **Stage 0 → 5** | 原位 | Stage 0 为根包与 `kfrc-object` 补齐 `[lints] workspace = true` 及 `kfrc-object` `#![forbid(unsafe_code)]`；**Stage 5 停用 `kfrc-object/src/lib.rs:73-170` 无条件 ICF（防止二次折叠 `Safe ICF` tail-jmp thunk 破坏函数指针身份！）并清 `KFRC_ICF` 散落 env** |
| `kfrc-cfg/src/pipeline.rs` (954) + `cross_crate.rs` (1,595) | Stage 5 | **`kfrc-cfg/src/program/{graph.rs, verify.rs, assemble.rs, dce.rs, pipeline.rs}`** | 原位重构：~18 散装集合收敛为 `ProgramGraph`（`GlobalSymId`、`ProgramDataView` 取代 `Function::data_objects`、`STB_LOCAL` 按汇编引用完备性改名、`Func`/`Data` ELF 强胜弱及未定义弱引用、`Adapter` 保留 `owned_data` 与 `shard_affinity`、跨片改名重写重定位） |
| `kfrc-cfg/src/lib.rs` (401) + `tests/integration_and_fuzz.rs` (5,606) | Stage 0–6 | `kfrc-cfg/src/lib.rs` + `tests/{common/mod,opt_passes,simd_and_abi,x64_codegen,program_graph_lto,fuzz_differential}.rs` | 保留稳定外部 Facade，将 5.6K 行单文件集成测试按领域拆为 5 个独立 Cargo 测试文件（加速增量重编）；Stage 3 消除主路径 `TrackedQueryOracle` 空转；Stage 4 更新 `integration_and_fuzz.rs:675` 改调测试辅助 |
| `rustc_codegen_kfrc/src/{lib.rs, cfg_backend.rs, abi.rs, abi/vector.rs, inmem_lto.rs, convert/intrinsics/*}` | Stage 1 → 2b → 5 | `rustc_codegen_kfrc/src/*` | **Stage 1**：修 `lib.rs:96-109` `target_config(sess)` 读取 `-C target-cpu`/`-C target-feature`，废除 `cfg_backend.rs:262-294`/`x86.rs:210`/`shuffle.rs:116` 三处手写特征检查并向 `FunctionData` 传 `TargetFeatureSet`；收编 4 处散落 `std::env::var*`；<br>**Stage 2b**：将全部 128-bit SIMD 转换（`x86.rs`/`lanes.rs`/`numeric.rs`/`masks.rs`/`shuffle.rs`）从 `u128` 迁至 `TypeShape::Simd`，`convert/types.rs` 前置布局检查，`abi/vector.rs` 保留外部 `PassMode::Vector { bytes: 32\|64 }`；<br>**Stage 5**：`inmem_lto.rs` 落地 `fat_lazy` 方案 B 失效强检 + 修复 `-Copt-level=0` 漏物化与 `materialize_deferred_unit` 缺陷，驱动 `kfrc-cfg::program::ProgramGraph` |

---

## 3. 每阶段硬验收门禁与四象限 Zen 4 回归基准

<a name="stage-gates"></a>

### 3.1 标准 3 段全量验证命令与分阶段验收清单

在原生 Linux x86-64 的仓库根目录用 Bash 执行。准备[固定工具链及组件](../../../crates/rustc_codegen_kfrc/rust-toolchain.toml)、C 编译器、GNU binutils、Python 及套件的输入依赖。[根工作区](../../../Cargo.toml#L13-L25)、独立 codegen crate 的单测、执行实际产物的 shell 套件分别验收；前两段都不会自动启动第三段。

```bash
set -euo pipefail
test "$(uname -sm)" = "Linux x86_64"
export KFRC_TOOLCHAIN=1.94.1
cg="$PWD/crates/rustc_codegen_kfrc"
run=$(mktemp -d /tmp/kfrc-stage0.XXXXXX)
printf 'results: %s\n' "$run"

# 1. 全部 workspace 成员；2. 独立 rustc_private crate。
cargo +1.94.1 test --workspace
(cd "$cg" && RUSTC_BOOTSTRAP=1 cargo +1.94.1 test --lib)

# 3. 为同一工具链构建候选 backend。每个脚本自行创建尚不存在的结果子目录。
(cd "$cg" && RUSTC_BOOTSTRAP=1 cargo +1.94.1 build --lib --target-dir "$run/backend")
backend="$run/backend/debug/librustc_codegen_kfrc.so"
test -s "$backend"
shopt -s nullglob
suites=("$cg"/tests/*/run.sh)
(( ${#suites[@]} > 0 ))
for suite in "${suites[@]}"; do
    name=$(basename "$(dirname "$suite")")
    bash "$suite" "$backend" "$run/$name"
    printf '%s\n' "$name" >> "$run/passed-suites.txt"
done
test "$(wc -l < "$run/passed-suites.txt")" -eq "${#suites[@]}"
```

`82b2a3a` 有 16 个直接套件入口。只给脚本名时，[p1-memory](../../../crates/rustc_codegen_kfrc/tests/p1-memory/run.sh#L3) 与 [scalar-abi](../../../crates/rustc_codegen_kfrc/tests/scalar-abi/run.sh#L5) 在取参数时即返回 1，编译器尚未运行。上面的默认调用只给两个必需参数；追加对照 backend 仅适用于声明该参数的套件。比如 [noreturn](../../../crates/rustc_codegen_kfrc/tests/noreturn/run.sh#L13) / [program-data](../../../crates/rustc_codegen_kfrc/tests/program-data/run.sh#L14) 的第三参是模式，[p0-entry](../../../crates/rustc_codegen_kfrc/tests/p0-entry/run.sh#L7) 的是用例列表。保留各自的严格默认值、每套输出与成功清单；未执行或只记录基线不算通过。

**Stage 0 还须覆盖 native host。** 固定 `serde_core = 1.0.228` 与同一 Cargo.lock，在 Linux x86-64 上以 kfrc 和同版 LLVM 分别用全新 target 目录原生构建。让两个 backend 都实际编译并执行 host 的 `build.rs`（`-Copt-level=0`）；从 Cargo `-vv` 日志核对该脚本的 rustc 命令与候选 backend，再逐字节比较两份 `OUT_DIR/private.rs`，都应有 `pub mod __private228`。只切 target backend 会漏掉[这个历史故障](known-landmines.md#history-gates)。再用固定语料比对两份 `ripgrep` 的搜索结果与退出码。

下表和 [L41–L53 的最小回归](known-landmines.md#type-contracts) 是各阶段的**实施验收要求**。本设计 PR 提供[已运行的 v1 / Clang 探针](review-probes/README.md)，不把这些样例计作整套测试或 v2 E2E 已通过。

| 阶段 | 必过正确性门禁（严格对齐落地顺序，消除先后倒置） | 必过性能 / 结构门禁（与产品目标严格区分） |
| :--- | :--- | :--- |
| **Stage 0** | 3 段全量测试（`cargo test --workspace` + 独立 codegen crate 的 `cargo test --lib` + 全部具名 shell 套件）100% 通过；另核对原生 host `-O0` 的 `private.rs` | `kfrc-cfg-regalloc` 零 IR/x64 依赖、0 `allow(dead_code)`（含 `wimmer/mod.rs:9,11`）、0 `FORGE_*`；根包与 `kfrc-object` 继承 workspace lints 且 `kfrc-object` 启用 `#![forbid(unsafe_code)]`；纯机械搬迁零行为变化 |
| **Stage 1** | 新增 `Int + Float + Vec128 + Vec256 + Vec512` 混合压力、4 桶着色（含回退）、环拷贝、RBP/RSP 双帧与 `Stack->Stack` 拷贝随机测试；**固化并跑通 4 项 Stage 1 回归**：① **`TargetFeatureSet` 正反例回归**（含 `-C target-cpu`/`-C target-feature` 透传、`(caller: vpclmulqdq, callee: avx512f)` 必拒、不同未知 feature 必拒）；② **`#[repr(align(64))]` 动态帧重对齐回归**（同时覆盖 4 种栈对齐相位 + **同时含外发栈参、栈传入参及 callee-saved 寄存器的混合函数**）；③ **ISA 合法性矩阵回归**（SSE2-only、AVX1-only、AVX2 + SHA-NI 混用活宽向量、`vpclmulqdq` 缺失拒绝、仅 AVX-512F 无 BW/VL 零 `unreachable!`）；④ **非交换 legacy SSE2 / SHA-NI 高压寄存器压力测试 + `InlineAsmRendered` callee-saved clobber / `asm.rs` `kx<n>` 回归**；补 L41–L45、L47、L52 的标量用例（含整数 C 变参、跨物理块 CF）；`KFRC_VERIFY=1` 3 段全量测试 100% 通过 | `encode.rs` 零隐式 `xmm0..2`/`xmm15` 踩踏；`vzeroupper` 受 `func_allows_avx` 保护且覆盖 `TailCallDirect`；`InlineAsmRendered` 全走 Wimmer；**消除 `regalloc/mod.rs:80` 每函数 `mfunc.clone()` 与全仓 7 处未收编 `std::env::var*`**；51-crate `ripgrep` 5 变体位精确通过 |
| **Stage 2a** | `KFRC_VERIFY=1 KFRC_VERIFY_EACH_PASS=1` 3 段全量测试 + L41/L52/L53 的 Bank 1 搬运、入口值及可返回调用后 trap + 22-crate 运行套组 + `ripgrep` 5 变体位精确通过 | `isel/xmm.rs:1-500` 与 `LoopXmmPlan`（~1,140 行）**彻底删除**（`xmm.rs:501-862` 迁回 `isel/mod.rs`，`eliminate_dead_vreg_defs` 覆盖 Bank-1）；同机同配置 v1/v2 浮点与 128-bit SIMD 基准无回退 |
| **Stage 2b** | 3 段全量测试 + `eval.rs`（IR 与 x64 双解释器）256/512-bit 差分测试 + **双向非内联宽向量（256/512-bit）跨后端（LLVM ↔ kfrc）全 lane ABI、SysV 第九个宽向量的实参绝对对齐（无局部槽的 caller）、`PassMode::IndirectOnStack` 及 `Call`/`TailCall`/`Ret` 活跃 YMM/ZMM 条件 `vzeroupper` 回归** + **宽向量 `rhs_mem` 反例回归**（同址插写、部分重叠写 `p+4`、有副作用调用）+ L47/L48 的跨 owner 导入、切片 metadata 与元素步长 + 7-crate `xc_app` 4/4 + `ripgrep` 5 变体位精确通过 | **按完整内存操作数分类验收 `SlimAVX2<3>::find`**：保存该实例（含 192B `[Mask<__m256i>; 3]` 与 96B 3-tuple）的前后 IR、槽归属与热循环反汇编，分类统计全部内存操作数（`input_stream` / `rodata_mask` / `stack_mem`），要求热循环 **`stack_mem == 0`**，再以同机同配置 v1 vs v2 A/B 运行时间差分判定提速；净删 `LoopVecPlan`/`vec_slots`/`detour` ~1,660 行 + 旧线性扫描 ~3,830 行 + `run_simd_wide_build_in_place` ~180 行 |
| **Stage 3** | 严格 `verify_lir`（含 `simd_legality` 特征门禁，且 **`httparse` `#[inline(always)]` AVX2 helper 编译通过**）+ `compile_fail` 文档测试 + L49 release 关闭诊断开关时拒绝初次封口及重编辑后的非法 opcode/边实参 + 无符号 `BoundsCheck` 越界 trap 单测 + `UpdateField` / 紧凑 `{ u32, u32 }` / 多字段 `MakeAggregate` / `Field` on `Simd` 单测 + **记录 `(size, align)` 的自定义 allocator 回归**（覆盖 L46 保留调用的失败分支、三参 `__rust_dealloc` 与 Perceus 8B vs 64B 拒绝）+ `heap2stack`/`heapfwd` soundness 回归 + `legalize_i128` 死半字与恒等折叠单测 | `kfrc-cfg-x64` 仅经校验封口门消费 `&LirFunction` 且零 `kfrc-cfg-opt` 依赖；`isel` 零高阶语义分支；主路径零 `TrackedQueryOracle` 空转与死 `summaries`；3 步 `post_lir` 取代 `abi::{sink_single_use_constants, eliminate_dead_local_slot_stores}` 且 128-bit 基准无回退 |
| **Stage 4** | 3 段全量测试 + **`AnalysisCache` 只改 CFG 边实参（含 `edge_args`/`extra`）重跑 `FactLattice`/`EscapeState` 回归** + 双缓冲换图 `ValueId` 缓存隔离回归 + L42/L43/L48 内联与活槽重排（含可取址 ZST）后保持别名、捕获与对齐 + 死分支不触发内联回归 + `KFRC_VERIFY=1` 纪元一致性校验 + `ripgrep` 5 变体 + `semver_http_200k` 位精确通过 | 同机同配置 v1 vs v2 A/B 验收 `semver_http_200k` 与 `hybrid::find_fwd_imp` 热循环栈槽读写消除；`pre_opt_fast` 展开清 `summary.has_loops` 且不阻断 Thin-Import；Wave F1 `store_coalesce` 无退化；46 → ~31 Pass 整合与 5 处 `FxHashMap` 完成；零生产死统计扫描 |
| **Stage 5** | `verify_program_graph` 在 Wave 0 / L-IR / 最终分片后按对象 ELF 封闭性三点全量通过；**6 项跨 Crate / LTO / ICF 必跑回归**：① **`Safe ICF` 地址唯一性测试**（确认停用 `kfrc-object` 无条件 ICF 后 `&f2 != &f3` 成立！）；② **多 crate 同名 `STB_LOCAL` Fat LTO alpha-rename 链接测试**；③ Thin 具名静态量 `&up_X` 跨内联（含 `inline.rs:204`）指针身份相等测试；④ 同一对 `(local weak, linked dep strong)`（覆盖 `Func` 与 `Data`）比较 `off` vs `fat` 语义一致测试；⑤ 多分片跨 `.o` 晚阶段合成局部符号（含 `crate_id` 与重定位重写）链接测试；⑥ **`fat_lazy` 跨进程重启/缓存淘汰 fail-fast 检测 + `-Copt-level=0` 下游链接 `-O3` deferred `.rlib` 物化测试**；L50 的纯文本汇编读写/保活、L51 的有/无定义弱引用均做链接与运行差分；51-crate `ripgrep` 全 5 变体零链接错误与确定性产出 | `cfg_backend.rs` + `pipeline.rs` + `cross_crate.rs` 的 18+ 散装集合与 `Function::data_objects` 全部清零；核心 6 个编译器 crate 保持零第三方依赖 |
| **Stage 6** | 3 段全量测试 + 导出函数含命名 `InlineAsm` 标签禁止单次内联回归 + 四象限自动化门禁 + 仓库静态守卫全绿 | 同机同配置 v1 vs v2 A/B 全量四象限无正确性/编译耗时回退；仓库静态守卫全部强制启用 |
| **Stage 6b → 7**<br>*(Rust 语义增强)* | [rust-semantics.md](rust-semantics.md) §4 全部 Miri / SB-TB 负例回归（`UnsafeCell`/`&*mut u64`/有符号 `NonZeroI32`/ZST `&[()]`/投机 `AddUnchecked`/`StorageLive` 逃逸/`Pin<Box<T>>`/内联后 `&mut` 写/ZST 元素偏移消去反例/`GlobalAlloc` 可空、zeroed 与对齐拒绝）+ 3 段全量测试 | 逐项独立 PR 做 Zen 4 A/B 消融，验证 `httparse`、`semver`、`regex_automata` 热循环 `&self` 重复 load、边界/溢出检查、栈帧字节数与临时堆分配同步下降 |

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
| **P0 · 热路径环境变量**<br>（Dim 5.4 / 7.1） | [wimmer/bridge.rs:1737,1942](../../../crates/kfrc-cfg-x64/src/wimmer/bridge.rs#L1737)、[wimmer/regalloc.rs:308,314,1528,1535](../../../crates/kfrc-cfg-x64/src/wimmer/regalloc.rs#L308)、[kfrc-object/src/lib.rs:75](../../../crates/kfrc-object/src/lib.rs#L75)、[cfg_backend.rs:111-112](../../../crates/rustc_codegen_kfrc/src/cfg_backend.rs#L111)、[inmem_lto.rs:40,50,66](../../../crates/rustc_codegen_kfrc/src/inmem_lto.rs#L40)、[rustc_codegen_kfrc/src/lib.rs:112](../../../crates/rustc_codegen_kfrc/src/lib.rs#L112)、[rustc_codegen_kfrc/src/abi.rs:180](../../../crates/rustc_codegen_kfrc/src/abi.rs#L180)、[parallel.rs:25,29](../../../crates/rustc_codegen_kfrc/src/parallel.rs#L25) | `bridge.rs` 每函数 2 次未缓存 `KFRC_DUMP_WIMMER`；`regalloc.rs` 残留 4 个 `FORGE_*`；另有 7 处生产代码在 `PassEnv`/`config` 之外直接读 `std::env::var*` | `KFRC_DUMP_WIMMER` 收进 `PassEnv` `OnceLock`，清理 `FORGE_*`，将其余 7 处生产 env 收编进 `config`（或删 `KFRC_ICF`）；测试专用 `FORGE_RA_SEEDS`（`tests.rs:452`）仅限 `#[cfg(test)]` | **Stage 0 → 1** |
| **P1 · 数据结构 & 确定性**<br>（Dim 7.2 / 8.3） | [devirt.rs:20](../../../crates/kfrc-cfg-opt/src/devirt.rs#L20)、[slp.rs:16](../../../crates/kfrc-cfg-opt/src/slp.rs#L16)、[fsched.rs:17](../../../crates/kfrc-cfg-opt/src/fsched.rs#L17)、[loop_ext.rs:15](../../../crates/kfrc-cfg-opt/src/loop_ext.rs#L15)、[module_opt.rs:16](../../../crates/kfrc-cfg-opt/src/module_opt.rs#L16)；[pipeline.rs:520,733](../../../crates/kfrc-cfg/src/pipeline.rs#L520)、[cross_crate.rs:708-952](../../../crates/kfrc-cfg/src/cross_crate.rs#L708) | 5 个热 pass 误用随机种子 SipHash 的 `std::collections::{HashMap, HashSet}`；模块级遍历直接迭代无序 `HashMap` | 统一换 `kfrc_body::fx_hash`；`ProgramGraph` 以密集 `GlobalSymId` 顺序遍历；**消除随机 SipHash 与构建顺序非确定性** | **Stage 4 → 5** |
| **P1 · 重复工具与散参数**<br>（Dim 4.2 / 4.5） | [forward/mod.rs:1491](../../../crates/kfrc-cfg-opt/src/forward/mod.rs#L1491)、[fsched.rs:42](../../../crates/kfrc-cfg-opt/src/fsched.rs#L42)、[module_opt.rs:59,103](../../../crates/kfrc-cfg-opt/src/module_opt.rs#L59)、[memcpyopt/mod.rs:237](../../../crates/kfrc-cfg-opt/src/memcpyopt/mod.rs#L237)、[idioms.rs:32](../../../crates/kfrc-cfg-opt/src/idioms.rs#L32)、[forward/inline.rs:167,652,839](../../../crates/kfrc-cfg-opt/src/forward/inline.rs#L167) | 恒等包装 `const_scalar_of`；`for_each_term_operand` 重复 3 份；`peel_copy*` 重复 3 份；指针偏移追踪重复 4 份；`forward/*` 5 处 `too_many_arguments` | 统一上收至 `kfrc-cfg-ir::{ir, alias}` 与 `util.rs`；`forward/*` 散参数收进 `CopyingContext`；**消除多份漂移实现与 5 处 lint 豁免** | **Stage 3 → 4** |
| **P1 · 平行数组封装**<br>（Dim 2.4 / 4.1） | [ir.rs:571-604](../../../crates/kfrc-cfg-ir/src/ir.rs#L571-L604) | `Function` 直接暴露 `pub insts`/`tys`/`facts`/`edge_args`/`extra` 与 `pub stage: IrStage`，外部可破坏长度对齐、绕过纪元与阶段不变量 | 封装为 `InstTable`（维持 16B SoA）+ 细粒度语义 mutator（覆盖 `edge_args`/`extra`）+ 删 `pub stage`（由 `SirFunction`/`LirFunction` 取代） | **Stage 3 → 4** |
| **P1 · Lint 继承与死码遮蔽**<br>（Dim 8.3） | 根 [Cargo.toml](../../../Cargo.toml)、[kfrc-object/Cargo.toml](../../../crates/kfrc-object/Cargo.toml)、[kfrc-object/src/lib.rs](../../../crates/kfrc-object/src/lib.rs)、[wimmer/regalloc.rs:1](../../../crates/kfrc-cfg-x64/src/wimmer/regalloc.rs#L1)、[wimmer/mod.rs:9,11](../../../crates/kfrc-cfg-x64/src/wimmer/mod.rs#L9) | 根包与 `kfrc-object` 均未继承 `[lints] workspace = true`，`kfrc-object` 缺 `#![forbid(unsafe_code)]`；`wimmer/regalloc.rs:1` 与 `wimmer/mod.rs:9,11` 挂 `allow(dead_code)` | 补齐根包与 `kfrc-object` workspace lints 与 `#![forbid(unsafe_code)]`，清零全部 `allow(dead_code)` | **Stage 0** |

### 4.2 明确不建议改动的清单（反过度重构红线）

以下组件经逐项核验属于**合理复杂度、性能必需布局或独立验证锚点**，迁移期间**明确不动、不强行合并**：
1. **`Function` 的 16B `InstRec` + `tys` + `facts` SoA 分离内存布局**：仅封装进 `InstTable` 私有同步边界，**严禁合并成 AoS 大结构体**（会破坏 16B 缓存行密度拖慢编译速度）；
2. **`kfrc-body` 外部稳定契约（`Body`/`TypeTable`/`RecordedTypes`/`EncodedFunction`）**：跨 `rustc_codegen_kfrc` 独立工作区稳定边界，保留表示和跨 crate 查询接口；封装 overlay 的可变表，经 owner 导入类型，补 `TypeShape::Simd` 与 `Simd128Op::arity`，不重命名也不拆分；
3. **`encode.rs` 中 6 处 `emit_vex_*`/`emit_evex512_*` 的多参数签名**：参数直接对应 Intel SDM VEX/EVEX 硬件位段（`mmmmm/pp/w/l/opcode/dst/lhs/rhs`），强套临时 struct 反而降低编码可读性；
4. **`kfrc-cfg-ir/src/eval.rs` 与 `kfrc-cfg-x64/src/eval.rs` 两套独立解释器**：分别是 IR 语义参考模型与 x64 机器级参考模型，属于锁步差分验证锚点，绝非重复代码；
5. **`ir/opcode.rs`（`Opcode`）、`mir.rs`（`MInst`）与 `ra_bridge/operands.rs` 的集中表驱动 `match` 分发**：按模块拆分文件后，表驱动 `match` 本身仍保持集中直白，不强拆成零碎小函数；
6. **`heap_opt.rs`（`heapfwd`/`perceus`/`heap2stack`）**：保持隔离在独立模块并由 `FuncFlags::HAS_HEAP_OPS` O(1) 跳过，不花额外精力重写，也不误删现有回归覆盖。

### 4.3 建议沉淀进 CI 的仓库静态守卫（Allow 表只减不增）

| 守卫项 | 机器校验规则 | 引入时机 |
| :--- | :--- | :---: |
| **Crate 依赖与零外部依赖守卫** | `kfrc-cfg-regalloc` 零 IR/x64 依赖；`kfrc-cfg-x64` 零 `kfrc-cfg-opt` 依赖；核心 6 个编译器 crate 零第三方依赖 | Stage 0 / 3 |
| **Lint 继承与无死码遮蔽守卫** | 主工作区 100% 包（含根包与 `kfrc-object`）声明 `[lints] workspace = true`；核心 crate 与 `kfrc-object` 零 `allow(dead_code)`、`#![forbid(unsafe_code)]` 全覆盖 | Stage 0 |
| **容器确定性与热路径哈希守卫** | `crates/kfrc-cfg*` 非测试源码禁止 `std::collections::{HashMap, HashSet}`（强制 `kfrc_body::fx_hash` 或有序容器） | Stage 4 |
| **环境变量白名单守卫** | 生产源码（不含 `#[cfg(test)]`）禁止在 `PassEnv` / `rustc_codegen_kfrc::config` 之外调用 `std::env::var*`（先收编现存 7 处） | Stage 1 |
| **零死统计 / 零旧 `SimdWide` 守卫** | Stage 2b 后禁止重新引入 `Opcode::SimdWide` / `LoopVecPlan` / `LoopXmmPlan`；生产管线不运行仅单测读取的统计遍历 | Stage 2b / 4 |
