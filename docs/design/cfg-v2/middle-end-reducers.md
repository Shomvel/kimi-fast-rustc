# `cfg v2` 中端：Turboshaft Reducer 栈、双点 SROA 与 `InlinePolicy`

本文档细化 `kfrc-cfg-opt` 的中端架构设计：参考 V8 Turboshaft 的 `CopyingPhase + Reducer Stack` 架构，把所有中端逻辑按数学性质拆入 **3 个正交桶（`Canonicalize` / `AnalysisCache` / `Cost-Guided`）**，并在保留单趟双缓冲极速执行的同时，整合 **DSE 3 合 1、写合并 3 合 1、5 套循环展开收口为 2 入口 `LoopSpineCloner`、`fsched` 后移 L-IR** 等结构简化与 9 维度细粒度代码审查清理。

---

## 1. 三类正交 Pass 桶与 `CopyingPhase` 执行融合

```mermaid
flowchart LR
    IN["Input SirFunction (只读)"] --> CP["CopyingPhase (单趟 RPO 双缓冲)"]
    AC["AnalysisCache<br/>(脏纪元缓存: DomTree / Preds / LoopForest / FactLattice)"] -. 只读查询 .-> CP
    POL["InlinePolicy<br/>(硬护栏 + 预测总大小连续代价)"] -. 决策查询 .-> R1

    subgraph STACK["Reducer Stack (概念正交, 物理融合于同一 RPO 拷贝)"]
        R1["1. InliningReducer<br/>(On-the-fly 部分求值)"] --> R2["2. BranchElimReducer<br/>(区间/变体/死臂剪枝)"]
        R2 --> R3["3. LoadElimReducer<br/>(AliasDomain + 多前驱 MemCache)"]
        R3 --> R4["4. InstSimplifyReducer<br/>(代数/溢出降级/DemandedBits)"]
        R4 --> R5["5. ValueNumberingReducer<br/>(支配树作用域 GVN, 含纯 Vec*)"]
    end

    CP --> R1
    R5 --> OUT["Output SirFunction (追加写)"]
```

### 1.1 桶 1：`AnalysisCache` 与统一 5 维脏纪元（防静默失效）

当前 v1 在 [kfrc-cfg-opt/src/lib.rs:58-115](../../../crates/kfrc-cfg-opt/src/lib.rs#L58-L115) 已引入 5 维 `OptEpochs`（`cfg_epoch`、`mem_epoch`、`slot_epoch`、`heap_epoch`、`non_dce_epoch`）跳过冗余 pass，但在单轮优化内仍把 `DomTree`（全仓 25 处 `DomTree::build`）、`predecessors`（25 处）与 `compute_rpo`（26 处）重复计算 4–5 次。`kfrc-cfg-ir::analysis::AnalysisCache` 将 `OptEpochs` 与分析结果缓存统一：
- `cfg_epoch: u32`：基本块、终结符或**任意 CFG 边实参**变更时递增，控制 `DomTree`、`Preds`、`RpoOrder`、`LoopForest` 的缓存命中；
- `def_epoch` / `mem_epoch` / `slot_epoch` / `heap_epoch: u32`：指令/内存/槽位/堆操作变更时递增；
- **`FactLattice` 与 `EscapeState` 复合缓存键 + 双缓冲换图隔离（P0 审查修正）**：
  - 仅修改 CFG 边实参（如 `goto join(0)` → `goto join(1)`）不改任何普通指令，但 [lattice.rs:292-325](../../../crates/kfrc-cfg-opt/src/lattice.rs#L292-L325) 沿边合并 `BlockParam` 事实、[ir.rs:1203-1225](../../../crates/kfrc-cfg-ir/src/ir.rs#L1203-L1225) 按前驱合并逃逸集合、且 [forward/mod.rs:249-257](../../../crates/kfrc-cfg-opt/src/forward/mod.rs#L249-L257) 会直接跳过判死块！因此 **`FactLattice` 与 `EscapeState` 必须以 `(cfg_epoch, def_epoch)` 为复合缓存键**（`AliasAnalysis` 依赖 `(cfg_epoch, def_epoch, slot_epoch)`；`dse`/`store_coalesce`/`memcpy_opt` 跳过判定挂靠 `(cfg_epoch, mem_epoch, slot_epoch)`）；
  - **双缓冲换图隔离**：`CopyingPhase` 产出的 `Output SirFunction` 拥有全新的 `ValueId`/`BlockId` 编号空间，每份 `AnalysisCache` 必须绑定单调 `graph_id`（或在 `CopyingPhase` 换图时重置/重建缓存），严禁以旧图 `ValueId` 索引的 `FactLattice` / `EscapeState` 跨图复用到新图；
- **防静默失效护栏**：将 `FunctionData` 的底层 `InstTable`（封装 `insts`/`tys`/`facts` 平行数组）与 `blocks`/`slots` 设为私有，仅经 `blocks_mut()`/`insts_mut()`/`slots_mut()` 自动递增对应纪元（边实参修改必须经 `blocks_mut()` 递增 `cfg_epoch`），并在 `KFRC_VERIFY=1` 模式下对缓存命中执行全量重算交叉比对；
- **消除热路径非确定性 SipHash 与重复工具**：将 [devirt.rs:20](../../../crates/kfrc-cfg-opt/src/devirt.rs#L20)、[slp.rs:16](../../../crates/kfrc-cfg-opt/src/slp.rs#L16)、[fsched.rs:17](../../../crates/kfrc-cfg-opt/src/fsched.rs#L17)、[loop_ext.rs:15](../../../crates/kfrc-cfg-opt/src/loop_ext.rs#L15)、[module_opt.rs:16](../../../crates/kfrc-cfg-opt/src/module_opt.rs#L16) 中的 `std::collections::{HashMap, HashSet}` 全部统一替换为零随机种子的 `kfrc_body::fx_hash`；将重复的 `const_scalar_of`、`for_each_term_operand`、`peel_copy_cast`、`trace_base_offset` 收口至唯一真值源，并将 `forward/*` 5 处 `too_many_arguments` 散参数收敛进 `CopyingContext`。

**`InliningReducer` 递归重入语义说明**：
- `InliningReducer` 并非简单的线性管道第 1 级——当展开多块 callee 时，它会**递归驱动整套 `CopyingPhase` + Reducer 栈**（`BranchElim` / `LoadElim` / `InstSimplify` / `GVN` 与受深度限制的嵌套内联），并沿用 [forward/mod.rs:279](../../../crates/kfrc-cfg-opt/src/forward/mod.rs#L279) 的 `block_tail` 映射与块级作用域栈，确保 callee 内部控制流（菱形/循环）不会污染外层 `MemCache` / `ScopedGvnTable` / `ScopedFacts`。

> 所有现存 ~40 个优化 Pass 的逐个归属、波次与改造细节见 [pass-by-pass-migration.md](pass-by-pass-migration.md)。

### 1.2 桶 2：`Canonicalize`（单调规范化，零启发式，永远有益）

所有规范化 Reducer 均保证**结果严格更小或更精确，绝不引入代码膨胀或策略分支**：
1. **`InstSimplifyReducer`**（拆分自 `forward/reduce.rs` + `algebra.rs` + `idioms.rs`）：常量/代数/位运算折叠、`Dead-Overflow Downgrade`、`DemandedBits`、`endian` 读合并、单用 `VecUnary`/`VecBinOp` 恒等归约；
2. **`BranchElimReducer`**（拆分自 `forward/cfg_simplify.rs`）：空块穿透、`KnownVariant` 穿透、无符号区间折叠 `(x - lo) <= (hi - lo)`、菱形分支化简、不可达臂剪枝；
3. **`LoadElimReducer`**（拆分自 `forward/path_mem.rs`）：基于 `AliasDomain` 的支配树作用域 `MemCache`（含多前驱交集继承与 `mem_access_bytes` 32B/64B 精确失效区间）；
4. **`ValueNumberingReducer`**：支配树作用域 GVN，自动覆盖所有 `is_pure_for_gvn() == true` 的 `VecUnary`/`VecBinOp`/`VecOp3`（合并重复 `VecUnary(Splat8)` 等 AVX2 常量广播）；
5. **3 合 1 `reducers/dse.rs`**：合并原 `run_dead_slot_write_dse`、`abi.rs::eliminate_dead_local_slot_stores`（统一为 S-IR/L-IR 共用 `dead_slot_dse` 且清零 `slot.size = 0`）与 `run_straight_line_overwrite_dse`；
6. **3 合 1 `reducers/store_coalesce.rs`**：单趟块内连续写窗口扫描，统一覆盖常量写合并、同字节广播写（吸收 `run_splat_store_coalesce`）、Copy-Pair 合并与端序写合并；
7. **双点 SROA**（见 §2）与 **紧上限常量小循环完全展开**（见 §3）。

### 1.3 桶 3：`Cost-Guided Transforms`（全中端仅 2 处做体积/速度权衡）

1. **`policy::InlinePolicy`**（见 §4）：独立于 `InliningReducer` 机制，全部内联策略集中于此；
2. **`loops::LoopOptimizer`**：仅在 `HotLoop` Tier 执行 `Rotate → BCE/LICM → Promote(标量+向量) → Rotate2 → Idiom → AutoVec → 2入口 LoopSpineCloner(FullUnrollOrPeel / RuntimeUnroll) → Bump`。因 `Vec*` 已是一等 SSA 且复用 `Load`/`Store`，标准 `licm_bce.rs` 自动覆盖 AVX2 常量广播与 `.rodata` 只读掩码外提；同时**移除生产路径中仅由 1 个单测消费的死统计扫描 `analyze_guardless_vectorizable_loops`**（[loops/mod.rs:194](../../../crates/kfrc-cfg-opt/src/loops/mod.rs#L194)），并将 `heapfwd`/`perceus`/`heap2stack` 冻结收口到独立 `loops/heap_opt.rs`（`HAS_HEAP_OPS` O(1) 门控）。

---

## 2. 双点 SROA 细化设计（修复 `Early-SROA` 时机与 `SlimAVX2<3>` 96B 限制）

### 2.1 为什么必须保留“双点”而非单点 SROA？
- **`Early-SROA`（`CopyingPhase` 之前）**：函数无 `StackSlot` 时 O(1) 跳过。提前把显式局部槽提升为 SSA 值，直接给 `InliningReducer` 喂入干净的 `Const` / `KnownVariant` 实参，大幅提升 On-the-fly 折叠率；
- **按需 `Post-Inline SROA`（`CopyingPhase` 末尾）**：大量 Rust 热点局部槽（例如 `httparse` 的 `Option<(usize, &u8)>`、`regex_automata` 的 `Option<HalfMatch>`）恰恰是在内联将 `&mut` callee 展开进 caller 之后，或死分支剪枝/循环展开之后才变为“未逃逸”的。

### 2.2 审计发现的 4 项必改细节

1. **`Early-SROA` 必须内置常量 `IndexAddr` 识别**：
   - 现状 `IndexAddr(slot, Const(k)) -> FieldAddr` 折叠写在 [forward/reduce.rs:2513-2538](../../../crates/kfrc-cfg-opt/src/forward/reduce.rs#L2513-L2538)，而 [sroa.rs:723-727](../../../crates/kfrc-cfg-opt/src/forward/sroa.rs#L723-L727) 见到任何 `IndexAddr` 直接标 `ineligible[si] = true`。若把 `Early-SROA` 直接挪到 `forward` 前面，常量下标访问 `[u8; 8]` / `[__m256i; 3]` 全会提升失败！
   - **修复**：在 `sroa.rs` 地址追踪中直接解析 `IndexAddr(base, Const(k))` 为偏移 `base_off + k * elem_stride`（动态下标仍安全标为 `ineligible`，留给展开后的 `Post-Inline SROA` 处理）。
2. **放宽递归纯 SIMD 聚合槽位上限至 `256B`（覆盖 `aho-corasick 1.1.4` 真实 192B + 96B 布局）**：
   - 现状 [sroa.rs:155, 391](../../../crates/kfrc-cfg-opt/src/forward/sroa.rs#L155) 硬限制 `s.size <= 64`；而在 `ripgrep 15.2.0` 锁定的 `aho-corasick 1.1.4` 中，`SlimAVX2<3>::members3` 接收 `[Mask<__m256i>; 3]`（`Mask<V>` 含 `{ lo, hi }` 两个向量，共 **192B = 6 × `Vec256`**）并返回 `(__m256i, __m256i, __m256i)`（**96B 元组**）——仅支持扁平 `[Vec256; 3]` 并不足以证明真实热点经同一 SROA 路径提升！
   - **修复**：`single_reg_layout` 支持 `32B`/`64B` 的 `TypeShape::Simd`；`slot_acc` 宽度放宽至 `1|2|4|8|16|32|64`；对**递归全由 `TypeShape::Simd` 组成的聚合槽（含嵌套结构体、元组与数组，如 192B `[Mask<__m256i>; 3]`、96B 3-tuple、`[__m256i; 8]`、`[__m512i; 4]`）**，上限放宽至 **`256B`**；对 `[u8; 8]` 支持全槽 8B 与按字节偏移拆分的标量化。
3. **补全 `Post-Inline SROA` 触发条件**：
   - 仅靠 `stats.calls_inlined > 0` 会漏掉“无内联但死分支剪枝消除逃逸 / `IndexAddr` 常量折叠 / `memcpyopt` 转发 / 循环展开”后变为可提升的槽。
   - **精确触发条件**：`func.has_slots() && (stats.calls_inlined > 0 || stats.branches_folded > 0 || stats.index_addrs_folded > 0 || stats.loops_unrolled > 0)`。
4. **保持 `undef -> Const(0)` 的严格 soundness 护栏**：
   - 延续 `82b2a3a`（[sroa.rs:1144-1222](../../../crates/kfrc-cfg-opt/src/forward/sroa.rs#L1144-L1222)）的中性无符号整数宽化与 `ValueFact::Unknown` 策略（`!has_field_escapes && !has_cold_escapes && !live_in_hits_loop_header && !live_in[0]`），向量槽使用 `ConstData::VecZero` + `ValueFact::Unknown`，绝不扩展到部分逃逸或跨回边未证明初始化的槽位；并顺手清理 [sroa.rs:1224](../../../crates/kfrc-cfg-opt/src/forward/sroa.rs#L1224) 不可达的 `if live_in[0]` 死分支。

---

## 3. `pre_opt_fast` 常量小循环展开的严格边界（Stage 4）

**审计发现（P1）**：
- `pre_opt_fast` 跑在所有内联之前，且 [loops/unroll.rs:397-410](../../../crates/kfrc-cfg-opt/src/loops/unroll.rs#L397-L410) 的 `collect_cold_trap_spine` 会拒绝任何含 `Call`、`SlotAddr`、`CopyBytes`、`SimdWide` 的循环——因此 `pre_opt_fast` 仅能展开**已经无调用、无栈槽、字面量迭代次数 `<= 8` 的纯标量/纯 SSA 向量小循环**（带迭代器/方法调用的循环依然在内联后的 `LoopOptimizer` 展开）；
- 若在 `pre_opt_fast` 沿用现有 `unroll.rs:854` 的 `160..260` 指令预算，会把小 helper 撑爆 `THIN_IMPORT_MAX_INSTS = 80`（[cross_crate.rs:112](../../../crates/kfrc-cfg/src/cross_crate.rs#L112)）与 Phase 1.5 `160` 阈值，**反而阻断跨 crate 与 CGSCC 内联**！

**精确规格**：
- **O(1) 跳过**：`if !func.has_loops { return; }`（跳过 ~85% 无循环函数，零编译耗时惩罚）；
- **紧展开上限**：`pre_opt_fast` 模式传入专用预算 `max_trip = 8, max_unrolled_insts = 48`（展开后总指令数严控在 `<= 64`，绝不越过 Thin-Import 80 指令线）；
- 展开后仅对发生展开的函数补跑 1 趟轻量 `InstSimplify + Early-SROA`，把小 helper 的 `summary.has_loops` 降为 `false`，释放后续内联潜力。

---

## 4. `policy::InlinePolicy`：完整硬护栏 + 预测总大小连续代价模型（Stage 6）

将 [forward/mod.rs:528-861](../../../crates/kfrc-cfg-opt/src/forward/mod.rs#L528-L861) 中十余个互相覆盖的布尔开关整体抽离到 `kfrc-cfg-opt::policy::inline`，严格分为 **3 个顺序阶段**：

### 4.1 阶段 A：硬安全护栏（置于代价模型之前，任何数值不可覆盖！）

按顺序逐条检查，任一不满足即强制拒绝（`Reject`）：
1. **Target Feature 子集安全边界（修复已知特征误蕴含 + 未知特征 `1 << 31` 碰撞双 P0 缺陷！）**：
   - **已知特征误蕴含 bug（P0 审查发现）**：现状 [cfg_backend.rs:262-278](../../../crates/rustc_codegen_kfrc/src/cfg_backend.rs#L262-L278) 手写特征蕴含表把 `vpclmulqdq` 错误展开为包含 `AVX512F`，导致 [forward/mod.rs:131-137](../../../crates/kfrc-cfg-opt/src/forward/mod.rs#L131-L137) 允许把需要 `avx512f` 的 callee 内联进仅标 `vpclmulqdq` 的 caller——而在 `rustc 1.94.1` 下 `znver3` 支持 `vpclmulqdq` 但**不支持 `avx512f`**，误内联会直接触发 `SIGILL`！
   - **未知特征位碰撞 bug**：现状 [cfg_backend.rs:294](../../../crates/rustc_codegen_kfrc/src/cfg_backend.rs#L294) 把所有未知 feature 映到同一 bit `1 << 31`，导致两个不同的未知 feature 误通过子集检查；
   - **根治修复**：废除手写 target-feature 蕴含位图，改为直接从 **rustc 自身的目标/函数有效特征集合**派生 `TargetFeatureSet`（已知特征精确位图 + 未知特征精确名集合），并由 `InlinePolicy` 与后端 `simd_legality`（[backend-wimmer-x64.md](backend-wimmer-x64.md) §2.4）**共用同一真值源**；仅当 `callee_effective_features ⊆ caller_effective_features`（已知位图与未知特征名集合均满足严格子集）时放行；
   - **铁律**：`#[inline(always)]` 放行**严格排在 target_feature 子集检查之后**，绝不允许把 `avx2` / `avx512f` callee 塞进不具备该特征的 caller 引发 `SIGILL`！
2. **显式禁止内联标记**：`#[inline(never)]`、`#[cold]` callee、`dod_hints.is_cold_preserve_most`、`protect_exported_sole_wrappers`；
3. **递归保护**：直接自递归（`callee_sym == caller_sym`）与互递归深度上限（`inline_depth <= MAX_INLINE_DEPTH`）；
4. **ABI / 签名匹配**：拒绝 `callee.abi.c_variadic` 或 `args.len() != callee.param_values.len()`（补齐主内联器缺失的检查）；
5. **栈帧与 `AliasDomain` 槽位护栏**：`caller_slot_bytes + callee_slot_bytes <= MAX_INLINED_FRAME_BYTES`（如 4096B）且常规路径满足 `caller_slots + callee_slots <= 56`（防止把 caller 推过 [alias.rs:29-31](../../../crates/kfrc-cfg-ir/src/alias.rs#L29-L31) `MAX_TRACKED_LOCALS = 63` 退化为 `LOCAL_OVERFLOW`）；**审计修订**：对 `callee.is_always_inline` 且仅含 1–2 个纯临时非逃逸微槽（`callee_slot_bytes <= 64`，如 `_mm256_*` 或小迭代器辅助）豁免 `<= 56` 槽位计数限制，避免本身已 >56 槽的巨型状态机（`regex_automata`）被一刀切拒掉关键 SIMD/迭代器内联；
6. **`InlineAsm` 局部标签保护**：含非数字局部标签的内联汇编禁止重复多点内联；
7. **跨 Crate 局部 `DataObject` 护栏**：callee 引用的跨 crate `Local` 数据对象须已登记进 `ProgramGraph` 或满足 `<= 1024B` 随体拷贝契约；
8. **强制放行特例（仅在 #1–#7 全部通过后生效）**：`caller_has_target_feature && callee.is_always_inline` 的 SIMD helper（如 `_mm256_*` 封装）强制通过。

### 4.2 阶段 B：热点优先级预扫描（防前期非热调用饿死热循环）

保留现有 [forward/mod.rs:315-400](../../../crates/kfrc-cfg-opt/src/forward/mod.rs#L315-L400) 的轻量 O(N) 预扫描：
- 扫描调用点，给 `loop_depth > 0`（热循环）调用点预留独立预算配额；
- `in_cold` 调用点（冷块 / `#[cold]` 分支）仅放行零增长微函数（`residual_hot_cost <= 4`），不消耗主热路径预算。

### 4.3 阶段 C：基于“预测总大小”的单一连续代价模型

**审计修复（P1）**：原计划用 `live_out_insts`（当前 `out` 已发射指令数）作为 `l1i_penalty` 输入，在单趟 RPO 拷贝中存在严重的**前缀盲区**——一个 500 指令的大函数刚跑到第 1 个块时 `live_out_insts ≈ 10`，`l1i_penalty(10)` 几乎为零，导致前期非热点调用被贪婪内联，把后面热循环的 L1I 预算吃光。

**修复后公式**：
$$\text{projected\_insts} = \text{input\_live\_insts} + \text{net\_added\_so\_far}$$
$$\text{benefit} = \text{call\_overhead} + \text{const\_sroa\_discount} + \text{loop\_bonus} + \text{sole\_bonus}$$
$$\text{cost} = \text{residual\_hot\_cost} \times \text{l1i\_penalty}(\text{projected\_insts}) + \text{cold\_penalty}$$

- `input_live_insts` 在进入 `CopyingPhase` 前由 `AnalysisCache` 一次性算好（扣除已死指令与 `Assume`/`Escape`）；
- **`net_added_so_far: i32` 必须为带符号整数**：当 callee 经部分求值完全折叠成常量/参数（`inlined_emitted_insts == 0`）时，净增量为 `-1`，需用 `net_added_so_far += (inlined_emitted_insts as i32) - 1` 与 `projected_insts = input_live_insts.saturating_add_signed(net_added_so_far)`，杜绝 `usize` 下溢导致 `l1i_penalty` 爆炸；
- `l1i_penalty(n)` 在 `n <= 300` 时为 `1.0`，超过 `300` 后按平滑二次曲线抬升，彻底消除硬阈值悬崖，同时守住 Zen 4 32 KB L1I 红线。
