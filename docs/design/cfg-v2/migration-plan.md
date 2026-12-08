# `cfg v2` 现有代码迁移与分阶段落地计划

本文档给出从当前 v1 代码库（基线 `82b2a3a`）迁移至 `cfg v2` 8-Crate 架构的**逐文件映射表**、**绞杀者（Strangler-Fig）分阶段切换路线**以及**每阶段硬验收门禁**。

> **核心工程原则：禁止“大爆炸式另起炉灶重写”**
> 1. `crates/kfrc-cfg` 作为对外稳定门面，迁移全过程保持 `rustc_codegen_kfrc` 持续可编译、可运行；
> 2. 每个 Stage（乃至每个子 PR）都必须保持 `cargo test` 与 **51-crate `ripgrep 15.2.0`** 100% 通过，可随时独立回滚；
> 3. **先拆独立叶 Crate、再清后端雷区、再统一 Bank 1 删 7,000+ 行旧代码、再立编译期 `Sir`/`Lir` 墙、再拆中端 Reducer 与 `ProgramGraph`**，保证每一步都有立竿见影的结构或性能正收益。

---

## 1. 分阶段绞杀者迁移路线图（Stage 0 → Stage 6）

```mermaid
flowchart TD
    S0["Stage 0: 抽出 kfrc-cfg2-regalloc<br/>(零语义改动, Wimmer 脱离 x64 独立成叶 crate)"] --> S1
    S1["Stage 1 (Phase 2a): Wimmer 多宽底座 + 后端去雷<br/>(4桶着色/place_slots/scratch分离/RBP偏移/Stack→Stack/8B Float/PReg+XmmReg/encode零clobber+统一VEX/InlineAsm)"] --> S2A
    S2A["Stage 2a (Phase 2b-1): Float + Simd128 → Wimmer Bank 1<br/>(零 IR 改动, 5-op VecWide 桥接保护, 净删 isel/xmm.rs 862 行)"] --> S2B
    S2B["Stage 2b (Phase 2b-2): 一等 SSA Vec256/512<br/>(TypeShape::Simd + 5 Vec* op + mem_access_bytes/sroa>64B/eval/abi 修复<br/>净删 LoopVecPlan/vec_slots/detour ~2,600 行 + 旧线性扫描 ~3,800 行)"] --> S3
    S3["Stage 3 (Phase 2c): Sir/Lir 编译期隔离 + Crate 晋级<br/>(补齐 UpdateField/MakeAggregate/BoundsCheck切分/HeapAlloc;<br/>切换 kfrc-cfg2-ir & kfrc-cfg2-x64, x64 仅接受 LirFunction)"] --> S4
    S4["Stage 4 (Phase 3): Turboshaft CopyingPhase Reducer 栈 + 双点 SROA + 紧上限 TinyUnroll<br/>(forward/ 拆入 kfrc-cfg2-opt::{engine,analysis,reducers,loops,lowering})"] --> S5
    S5["Stage 5 (Phase 1): 抽出 kfrc-cfg2-program 与 ProgramGraph<br/>(收敛 ~18 个散装符号集合, 迁移 pipeline/cross_crate/MergeFunctions/FastPath/SafeICF)"] --> S6
    S6["Stage 6 (Phase 4): 硬护栏 + 预测总大小 InlinePolicy + 四象限门禁<br/>(删除旧 kfrc-cfg-{ir,opt,x64} 过渡壳, 完成 cfg v2 全面收官)"]
```

---

## 2. 现有代码逐 Crate / 逐文件迁移映射表（基线 `82b2a3a`）

动作图例：**原位演进** / **整文件迁入** / **拆分重构** / **整体删除**。

### 2.1 `crates/kfrc-body`（~2.8K LOC — 稳定不动，小幅增量）

| 现有文件（LOC） | 迁移阶段 | 目标路径 | 迁移动作 |
| :--- | :---: | :--- | :--- |
| `types.rs` (211) | Stage 2b | `kfrc-body/src/types.rs` | 原位演进：新增 `TypeShape::Simd { element: TyId, lanes: u16 }` |
| `body.rs` (1,405) / `oracle.rs` (896) / 其余 | — | `kfrc-body/src/*` | 保持稳定（复用现有 `Simd128Op` 73 变体枚举，重命名/别名为 `SimdOp` 覆盖 128/256/512） |

### 2.2 `crates/kfrc-cfg-ir`（~11.6K LOC）→ `kfrc-cfg2-ir` + `kfrc-cfg2-opt::lowering` + `kfrc-cfg2-program`

| 现有文件（LOC） | 迁移阶段 | 目标路径 | 迁移动作 |
| :--- | :---: | :--- | :--- |
| `ir.rs` (1,689) | Stage 2b → 3 | `kfrc-cfg2-ir/src/{ir.rs, stage.rs, simd.rs, sidetable.rs, analysis.rs}` | 拆分重构：替换 `SimdWide`/`Simd128` 为 5 个静态形态 `Vec*`；新增 `ConstData::VecZero`；包装 `SirFunction`/`LirFunction`；抽出脏纪元 `AnalysisCache` 与 `SideTable` |
| `alias.rs` (285) | Stage 3 | `kfrc-cfg2-ir/src/alias.rs` | 整文件迁入 |
| `build.rs` (3,800) | Stage 2b → 3 | `kfrc-cfg2-ir/src/build.rs` | 原位演进后迁入：`_mm256_*`/`_mm512_*` 直产 SSA `Vec*`；`PassMode::Indirect` 向量用 `Load`/`Store`；产出 `SirFunction` |
| `verify.rs` (321) | Stage 2b → 3 | `kfrc-cfg2-ir/src/verify.rs` | 强化迁入：拆分 `verify_sir` 与严格 `verify_lir`（禁一切高阶 op 残留） |
| `dump.rs` (275) / `pass_env.rs` (119) | Stage 3 | `kfrc-cfg2-ir/src/{dump.rs, pass_env.rs}` | 整文件迁入 |
| `eval.rs` (1,092) | Stage 2b → 3 | `kfrc-cfg2-ir/src/eval.rs` | 演进迁入：`EvalValue` 新增 `Vec256([u8; 32])` / `Vec512([u8; 64])` |
| `abi.rs` (1,335) | Stage 2b → 3 | **`kfrc-cfg2-opt/src/lowering/{abi_lower.rs, post_lir.rs}`** | 迁出 IR 层至 `lowering/`：修复 32B/64B `Field`/`VariantPayload`、补齐 `UpdateField`/`MakeAggregate`/`BoundsCheck`(中块切分)/`HeapAlloc`/`HeapFree` |
| `summary.rs` (2,628) | Stage 2b → 5 | 拆为两处：<br>1. `kfrc-cfg2-ir/src/summary.rs`（`FunctionSummary` + 修复 `mem_access_bytes` 32B/64B）<br>2. **`kfrc-cfg2-program/src/{merge_fns.rs, safe_icf.rs}`**（`ShapeKey`/`CanonView`/`merge_parameterized_functions`/`safe_icf_fingerprint`） | 拆分重构：单函数摘要留在 IR，全程序合并与 ICF 归位 `kfrc-cfg2-program` |

### 2.3 `crates/kfrc-cfg-opt`（~24.4K LOC）→ `kfrc-cfg2-opt` + `kfrc-cfg2-program`

| 现有文件（LOC） | 迁移阶段 | 目标路径 | 迁移动作 |
| :--- | :---: | :--- | :--- |
| `forward/mod.rs` (1,705) + `inline.rs` (910) | Stage 4 → 6 | 拆为三处：<br>1. `kfrc-cfg2-opt/src/engine/{copying.rs, context.rs}`<br>2. `kfrc-cfg2-opt/src/reducers/inline_reducer.rs`<br>3. `kfrc-cfg2-opt/src/policy/inline.rs` | 拆分重构：机制（`CopyingPhase` + `InliningReducer`）与策略（硬护栏 + 预测总大小 `InlinePolicy`）彻底解耦；顺手修 `inline.rs::remap_ty` 拷贝 `vectors` |
| `forward/reduce.rs` (2,625) + `algebra.rs` (273) + `idioms.rs` (929) | Stage 4 | `kfrc-cfg2-opt/src/reducers/{inst_simplify.rs, gvn.rs}` | 拆分重构：剥离 GVN 与算术规范化，零策略启发式 |
| `forward/cfg_simplify.rs` (2,196) | Stage 4 | `kfrc-cfg2-opt/src/reducers/branch_elim.rs` | 整文件重构迁入（消费 `AnalysisCache`） |
| `forward/path_mem.rs` (1,248) + `memcpyopt/*.rs` (2,511) | Stage 4 | `kfrc-cfg2-opt/src/reducers/{load_elim.rs, memcpy_opt.rs}` | 整合迁入（依赖修复后的 32B/64B `mem_access_bytes`） |
| `forward/sroa.rs` (1,327) | Stage 2b → 4 | `kfrc-cfg2-opt/src/reducers/sroa.rs` | 演进迁入：支持 32B/64B `Simd`、纯向量数组上限放宽至 `256B`、`Early-SROA` 内置常量 `IndexAddr` 识别、完善 `Post-Inline` 触发条件 |
| `lattice.rs` (1,048) + `util.rs` (95) | Stage 4 | `kfrc-cfg2-opt/src/analysis/{lattice.rs, util.rs}` | 整文件迁入（接入 `AnalysisCache`） |
| `scalar_ext.rs` (2,457) + `fsched.rs` (642) | Stage 4 → 5 | `kfrc-cfg2-opt/src/{reducers/scalar_ext.rs, fsched.rs}` | 迁入：`switch_lut` 改为返回函数级 `Vec<DataObject>` 适配并行波次 |
| `loops/*.rs` (5,615) + `loop_ext.rs` (1,601) + `slp.rs` (798) | Stage 2b → 4 | `kfrc-cfg2-opt/src/loops/*` | 迁入：`licm_bce` 移除旧 `SimdWide` 特判自动支持一等 `Vec*`；`autovec` 改发 `Vec128`；`unroll` 增加 `pre_opt_fast` 紧上限 `<=48/64` |
| `legalize.rs` (864) | Stage 3 | `kfrc-cfg2-opt/src/lowering/legalize.rs` | 迁入 `lowering/` 关口，不再污染 S-IR |
| `module_opt.rs` (2,075) + `devirt.rs` (843) | Stage 5 | **`kfrc-cfg2-program/src/{fastpath.rs, devirt.rs}`** | 迁出单函数优化器，归位全程序图 |

### 2.4 `crates/kfrc-cfg-x64`（~30.0K LOC）→ `kfrc-cfg2-regalloc` + `kfrc-cfg2-x64`（**净删 ~7,300 行！**）

| 现有文件（LOC） | 迁移阶段 | 目标路径 | 迁移动作 |
| :--- | :---: | :--- | :--- |
| `wimmer/reg.rs` (228) + `moves.rs` (288) + `regalloc.rs` (6,741) + `regalloc/tests.rs` (2,419) | **Stage 0 → 1** | **`kfrc-cfg2-regalloc/src/{reg.rs, ir.rs, moves.rs, spill_color.rs, allocator.rs, tests.rs}`** | **第一步独立成叶 Crate**：拆分 `spill_color.rs`，补齐 4 桶 `{1,2,4,8}` 着色/`place_slots`/`new_slot`/`pair_slots`/分宽 scratch 与混合压力随机测试 |
| `wimmer/bridge.rs` (3,116) | Stage 1 → 3 | `kfrc-cfg2-x64/src/ra_bridge/{mod.rs, ssa.rs, frame.rs, gap_resolver.rs}` | 拆分重构：补齐 RBP 向下偏移、`vmovdqu`/`vmovdqu64` 非对齐、8B `LoadFloat`/`StoreFloat`、`Stack->Stack` 向量拷贝、`Call*`/`Ret` XMM 约束与 `InlineAsmRendered` |
| `mir.rs` (641) | Stage 1 → 3 | `kfrc-cfg2-x64/src/mir.rs` | 演进迁入：分离 `PReg(0..15)` 与 `XmmReg(0..15)`、新增 `vreg_classes`/`LoadFloat`/`StoreFloat`/`MInlineAsm.xmm_clobber_mask` |
| **`isel/xmm.rs` (862)** | **Stage 2a** | *(无)* | **整体删除（-862 LOC）** |
| **`isel/slots.rs` (1,997)** | **Stage 2a → 2b** | *(无 / 仅保留极少通用槽辅助)* | **整体删除 `LoopXmmPlan` 与 `LoopVecPlan`（~-1,400 LOC）** |
| `isel/simd.rs` (1,464) | Stage 2b → 3 | `kfrc-cfg2-x64/src/isel/simd.rs` (~400 LOC) | **删除 `vec_slots` LRU 缓存与 `flush_*`（~-1,000 LOC）**，保留纯 `VReg` 选择 + 单用 `rhs_mem` 融合 |
| `isel/block.rs` (1,784) + `inst.rs` (2,661) + `int128.rs` (1,585) + `mod.rs` (489) | Stage 2b → 3 | `kfrc-cfg2-x64/src/isel/*` | 清理迁入：删 `detour` 重载跳板（~-200 LOC）、删 `HeapAlloc`/`HeapFree`/`MakeAggregate`/`BoundsCheck`/`Assume`/`Escape` 高阶语义分支、`lower_copy_bytes` 改用 `VReg` |
| **`regalloc/mod.rs` (1,720) + `regalloc/rewrite.rs` (2,110)** | **Stage 2b** | *(无)* | **整体删除旧线性扫描分配器（-3,830 LOC！）** |
| `regalloc/peephole.rs` (1,129) + `post_cfg.rs` (850) + `shrink_wrap.rs` (465) | Stage 1 → 3 | `kfrc-cfg2-x64/src/post_ra/{peephole.rs, post_cfg.rs, shrink_wrap.rs}` | 迁入：`peephole` 锁定纯 GPR `PReg(0..15)`；`post_cfg` 计入 `uses_wide_vec` 的 `vzeroupper` 字节数 |
| `encode.rs` (2,803) + `asm.rs` (232) + `inline_asm_encode.rs` (651) + `runtime.rs` (415) | Stage 1 → 3 | `kfrc-cfg2-x64/src/codegen/*` | 迁入：清零 6 处隐式 XMM 踩踏、`uses_wide_vec` 统一 VEX 编码、修复 `CmpLtS*` `rhs_mem` 忽略 bug |
| `eval.rs` (673) | Stage 3 | `kfrc-cfg2-x64/src/eval.rs` | 迁入（支持 256/512-bit 向量寄存器语义校验） |

### 2.5 `crates/kfrc-cfg`（~2.9K LOC）& `crates/rustc_codegen_kfrc` → `kfrc-cfg2-program` + 薄门面

| 现有文件（LOC） | 迁移阶段 | 目标路径 | 迁移动作 |
| :--- | :---: | :--- | :--- |
| `kfrc-cfg/src/pipeline.rs` (954) + `cross_crate.rs` (1,595) | Stage 5 | `kfrc-cfg2-program/src/{graph.rs, verify.rs, assemble.rs, dce.rs, pipeline.rs}` | 重构迁入：~18 个散装集合收敛为 `ProgramGraph` + BSP 并行波次协议 |
| `kfrc-cfg/src/lib.rs` (401) + `tests/` (5,606) | Stage 0–6 | `kfrc-cfg/src/lib.rs` + `tests/` | 保留为稳定外部 Facade 与全量回归/差分/四象限测试入口 |
| `rustc_codegen_kfrc/src/cfg_backend.rs` (1,177) + `inmem_lto.rs` | Stage 5–6 | `rustc_codegen_kfrc/src/*` | 瘦身：删除本地维护的 ~18 个符号集合，改为向 `kfrc-cfg2-program` 喂入 `InMemCrateUnit` 并驱动 `ProgramGraph`；修复 `target_feature_masks` `1<<31` 碰撞与 `materialize_deferred_unit` `Local` 绑定一致性 |

---

## 3. 每阶段硬验收门禁与四象限 Zen 4 回归基准

### 3.1 分阶段验收清单

| 阶段 | 必过正确性门禁 | 必过性能 / 结构门禁 |
| :--- | :--- | :--- |
| **Stage 0** | 全量 `cargo test` 100% 通过 | `kfrc-cfg2-regalloc` 零 IR / 零 x64 依赖；纯机械搬迁零行为变化 |
| **Stage 1 (Phase 2a)** | 新增 `Int + Float + Vec128 + Vec256 + Vec512` 混合压力、4 桶槽位着色、环拷贝、RBP/RSP 双帧与 `Stack->Stack` 拷贝随机测试；`KFRC_VERIFY=1 cargo test` 100% 通过 | `encode.rs` 零隐式 `xmm0..2`/`xmm15` 踩踏；`InlineAsmRendered` 全走 Wimmer；51-crate `ripgrep` 5 变体位精确通过 |
| **Stage 2a (Phase 2b-1)** | `KFRC_VERIFY=1 KFRC_VERIFY_EACH_PASS=1 cargo test` + 22-crate 运行套组 + `ripgrep` 5 变体位精确通过 | `isel/xmm.rs`（862 LOC）与 `LoopXmmPlan` **彻底删除**；浮点和 128-bit SIMD 基准无回退 |
| **Stage 2b (Phase 2b-2)** | 全量测试 + `eval.rs` 256/512-bit 差分测试 + 7-crate `xc_app` 4/4 + `ripgrep` 5 变体位精确通过 | **`SlimAVX2<3>::find` 主循环 `vmovdqu` 访存降至 ≤ 1 次（仅读输入流），热点采样逼近 ~1.1× LLVM**；`regex_altern` (`-j1`) 收窄至 ~17–19ms；净删 `isel` ~2,600 行 + 旧线性扫描 ~3,830 行 |
| **Stage 3 (Phase 2c)** | 严格 `verify_lir` 全量通过（含 `BoundsCheck` 越界 trap 行为单测 + `UpdateField`/`MakeAggregate` 多字段单测） | `kfrc-cfg2-x64` 编译期完全不依赖 `SirFunction` 与 `kfrc-cfg2-opt`；`isel` 零高阶语义分支；编译耗时无回退 |
| **Stage 4 (Phase 3)** | 全量测试 + `ripgrep` 5 变体 + `semver_http_200k` 位精确通过 | `semver_http_200k` 1.83× → **~1.15×–1.25× LLVM**；`hybrid::find_fwd_imp` 热循环消除栈槽读写；`pre_opt_fast` 展开不阻断 Thin-Import |
| **Stage 5 (Phase 1)** | `verify_program_graph` 在 Wave 0 / L-IR / ELF 发射前三点全量通过；51-crate `ripgrep` 全 5 变体零链接错误 | `cfg_backend.rs` + `pipeline.rs` + `cross_crate.rs` 的 18+ 散装集合全部清零 |
| **Stage 6 (Phase 4)** | 全量测试 + 四象限自动化门禁全绿 | 51-crate `ripgrep` `-j1` 迈向 **~1.15× LLVM**，同时 Fat LTO 编译耗时保持 **~0.65× LLVM** |

### 3.2 四象限 Zen 4 自动化回归门禁（贯穿 Stage 1 → Stage 6）

每次阶段切换前后均在 **AMD EPYC 9Y24 (Zen 4)** 一键采集对比（编译耗时、`.text` 体积、`-j1` 运行耗时与关键函数机器码健康度）：
- **象限 1（纯标量跨 crate）**：`xc_perbyte_4mb`、`xc_token_4mb`（确保不退化，维持 `<= 1.0× LLVM`）
- **象限 2（Rust 迭代器 + 解析器抽象）**：`semver_http_200k`（监控 `parse_headers_iter_uninit` 循环栈访问数、`semver::parse::identifier` 字节加载数）
- **象限 3（手写 AVX2 SIMD）**：`ripgrep` `regex_altern`（监控 `SlimAVX2<3>::find` 主循环 `vmovdqu` 次数）
- **象限 4（巨型状态机 + 整程序 Fat LTO）**：51-crate `ripgrep 15.2.0`（编译耗时、`sum_be`、`.text` 体积、`hybrid::find_fwd_imp` 指令数与栈帧）
