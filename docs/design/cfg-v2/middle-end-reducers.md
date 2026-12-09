# `cfg v2` 中端：Turboshaft Reducer 栈、双点 SROA 与 `InlinePolicy`

本文档细化 `kfrc-cfg-opt` 的中端架构设计：参考 V8 Turboshaft 的 `CopyingPhase + Reducer Stack` 架构，把所有中端逻辑按数学性质拆入 **3 个正交桶（`Canonicalize` / `AnalysisCache` / `Cost-Guided`）**，并在保留单趟双缓冲极速执行的同时，整合 **统一 `dead_slot_dse`、相邻写合并、4 套 `unroll.rs` 循环展开收口为 2 入口 `LoopSpineCloner`（保持多块 `peel` 独立）、`fsched` 后移 L-IR** 等结构简化与 9 维度细粒度代码审查清理。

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
- **防静默失效与防自失效的细粒度 Mutator 边界（P0 审查修正）**：
  - **补全 `edge_args` 与 `extra` 封装**：全仓多处直接原地改写 `func.edge_args`（`ir.rs:1017`、`scalar_ext.rs:169`、`loop_ext.rs:196`、`module_opt.rs:270`、`devirt.rs:502`）与 `func.extra`（`ir.rs:999`、`copy_fwd.rs:218` 等）；必须将 `InstTable`、`blocks`、`edge_args`、`extra`、`slots` 全部设为私有，避免任何旁路绕过纪元更新；
  - **细粒度语义 Mutator 取代粗粒度 `blocks_mut()`/`insts_mut()`**：因为 `BlockData` 混装了 CFG 终结符、块指令列表与分析输出（`loop_depth`/`is_cold`/`escape_in`/`escape_out`），且全仓存在 768 处直接索引与大量 split-field 借用（如边读 `&blocks[bb].insts` 边 `mark_dead`），粗粒度 `blocks_mut()`/`insts_mut()` 会导致：① 非 CFG 指令改写误冲 `cfg_epoch`；② `analyze_cfg_and_escapes()` 写回 `escape_in` 自冲 `cfg_epoch`；③ `solve_combined_lattice` 写回 `facts` 自冲 `def_epoch` 使自身缓存立即失效！**正确方案**：将 `loop_depth`/`escape_in`/`escape_out` 迁出 `BlockData` 归入 `AnalysisCache`；提供细粒度语义 mutator（`set_term`/`set_edge_arg` 仅增 `cfg_epoch`、`mark_dead`/`replace_inst_operand`/`set_extra_arg` 仅增 `def_epoch` 并按 opcode 增 `mem_epoch`/`heap_epoch`、`set_fact` 专写 `InstTable::facts` 且**不增 `def_epoch`**、`slots_mut` 仅增 `slot_epoch`），同时提供只读切片 + 局部可变视图支持零拷贝 split-field 借用；在 `KFRC_VERIFY=1` 下对缓存命中执行全量重算交叉比对；
- **消除热路径非确定性 SipHash 与重复工具**：将 [devirt.rs:20](../../../crates/kfrc-cfg-opt/src/devirt.rs#L20)、[slp.rs:16](../../../crates/kfrc-cfg-opt/src/slp.rs#L16)、[fsched.rs:17](../../../crates/kfrc-cfg-opt/src/fsched.rs#L17)、[loop_ext.rs:15](../../../crates/kfrc-cfg-opt/src/loop_ext.rs#L15)、[module_opt.rs:16](../../../crates/kfrc-cfg-opt/src/module_opt.rs#L16) 中的 `std::collections::{HashMap, HashSet}` 全部统一替换为零随机种子的 `kfrc_body::fx_hash`；将重复的 `const_scalar_of`、`for_each_term_operand`、`peel_copy_cast`、`trace_base_offset` 收口至唯一真值源，并将 `forward/*` 5 处 `too_many_arguments` 散参数收敛进 `CopyingContext`。

**`CopyingPhase` 即时终结符折叠、活槽紧缩与 `InliningReducer` 递归重入语义（P0 修正）**：
- **即时终结符折叠（废除 `deferred_terms`）**：基线 [forward/mod.rs:404-991, 994-1315](../../../crates/kfrc-cfg-opt/src/forward/mod.rs#L994-L1315) 把终结符折叠推迟到全部 RPO 块跑完之后，导致 `BranchElim` 折死某分支后，`InliningReducer` 仍会继续访问死后继块并贪婪内联（浪费 L1I 预算、膨胀 `slots` 与 `data_objects`）。`CopyingPhase` 必须在每个基本块末尾**即时折叠终结符并维护动态可达块集合**（沿用 `forward/inline.rs:333-542` 的工作方式），未达块直接跳过；
- **活槽与域同时重排（L42、L48）**：由可达使用或显式退役标记决定可删的槽。`size` 保留 Rust 布局含义；仍被取址的对齐 ZST 是活槽。内联和紧缩共用一张旧槽 → 新槽映射，重写 `SlotAddr`、`StackSlotDecl.alias` 及指令中的 `Local(k)`，重建按旧槽编号的逃逸集合和内存缓存。槽预算按活槽计，超过可追踪域时保守降级。
- **访问域与结果来源分别查询（L22、L42）**：`access_domain(inst)` 描述这次读写的地址；`pointer_origin(value)` 描述结果指针。`Load` 可从 `Frozen` 容器读出指向可写内存的裸指针。内联以实参的指针来源替换形参域；没有证明时，实际访存必须用 `SHARED_UNKNOWN`，不得把表示「无访存」的 `NONE` 交给别名判定。
- **先求来源再发布 `nocapture`（L24、L43）**：按指令传递来源，边实参按位置并入目标 `BlockParam`，回边迭代至稳定；再对返回值、外部存储及调用应用捕获规则。未知来源保守处理。单块 `q = FieldAddr(p, 8); return q` 已足以说明先读终结符会漏掉 `p`；模块调用图的不动点不能补回漏算的本地来源。
- **`InliningReducer` 递归重入**：展开多块 callee 时递归驱动整套 `CopyingPhase` + Reducer 栈（沿用 [forward/mod.rs:279](../../../crates/kfrc-cfg-opt/src/forward/mod.rs#L279) `block_tail` 与块级作用域栈），确保 callee 内部控制流不会污染外层 `MemCache` / `ScopedGvnTable` / `ScopedFacts`。

> 所有现存 ~40 个优化 Pass 的逐个归属、波次与改造细节见 [pass-by-pass-migration.md](pass-by-pass-migration.md)；面向 `httparse`/`semver`/`regex_automata` 的 7 项 Rust 高阶语义增强（`tcx.is_freeze`、`inhabited_variants`/`scalar_validity`/对齐 `KnownBits`、`SliceLen` 上界、`Offset`/`Unchecked`、`StorageLive`/`Dead`、字段借用权限与 `GlobalAlloc`）详见 [rust-semantics.md](rust-semantics.md)。

### 1.2 桶 2：`Canonicalize`（单调规范化，零启发式，永远有益）

所有规范化 Reducer 均保证**结果严格更小或更精确，绝不引入代码膨胀或策略分支**：
1. **`InstSimplifyReducer`**（拆分自 `forward/reduce.rs` + `algebra.rs` + `idioms.rs`）：常量/代数/位运算折叠、`Dead-Overflow Downgrade`、`DemandedBits`、`endian` 读合并、单用 `VecUnary`/`VecBinOp` 恒等归约；
2. **`BranchElimReducer`**（拆分自 `forward/cfg_simplify.rs`）：空块穿透、`KnownVariant` 穿透、无符号区间折叠 `(x - lo) <= (hi - lo)`、菱形分支化简、不可达臂剪枝；
3. **`LoadElimReducer`**（拆分自 `forward/path_mem.rs`）：基于 `AliasDomain` 的支配树作用域 `MemCache`（含多前驱交集继承、`mem_access_bytes` 32B/64B 精确失效区间，以及 **`MemLocKey` 同宽 SIMD 转发后按目标 `TyId` 重解释**）；
4. **`ValueNumberingReducer`**：支配树作用域 GVN，自动覆盖所有 `is_pure_for_gvn() == true` 的 `VecUnary`/`VecBinOp` 及 `ConstData::VecZero`，并为 `VecOp3` 扩展第 3 操作数字段 `c: u32` 按 `extra[a..a+3]` 哈希（绝不哈希 arena 偏移 `rec.a`）；
5. **收口 `reducers/dse.rs`（同模块两套正交算法，合并死槽 DSE）**：
   - **`dead_slot_dse`**（全函数流不敏感局部槽死写消除）：合并原 `copy_fwd::run_dead_slot_write_dse` 与 `abi.rs::eliminate_dead_local_slot_stores` 为唯一实现，同时取齐 `IndexAddr` + `Cast(PtrToPtr)` + `CopyBytes` + RPO 可达块 + 6 轮不动点；独立标记已证明无剩余使用的退役槽，供 S-IR 与 `post_lir` 共用；
   - **`straight_line_overwrite_dse`**（块内流敏感字节区间覆写消除，覆盖 `&mut`/堆/逃逸指针）：保留独立算法，并将 `VecUnary`/`VecBinOp`/`VecOp3` 补入 [inplace_nrvo.rs:809-835](../../../crates/kfrc-cfg-opt/src/memcpyopt/inplace_nrvo.rs#L809-L835) 纯指令白名单（否则任意 `Vec*` 会清空 `pending` 队列！）；
6. **收口 `reducers/store_coalesce.rs`（相邻写合并，明确冲突 flush 规则与顺序）**：
   - 单模块共享窗口基础设施，显式区分两类 flush 策略：**Copy-Pair 窗口**（使用 `PtrBase::Indexed` 且允许跨 `Load` 保持窗口）与 **Const / Splat / Endian 写窗口**（遇别名 `Load` 必须 flush，且 Const 优先于 Splat 避免退化为 5 条算术指令），并把 `Vec*` 加入全部透明纯指令白名单；
   - **保序约束**：始终在 `dse` **之后**运行 `store_coalesce`（否则重叠死写令 `store_merge.rs:331` 直接放弃），并在 `Cleanup CopyingPhase`（线性块合并与常量 `IndexAddr` 折叠）**之后**保留一趟后置 `store_coalesce` 以保住 Wave F1；
7. **双点 SROA**（见 §2）与 **紧上限常量小循环完全展开**（见 §3）。

### 1.3 桶 3：`Cost-Guided Transforms`（全中端仅 2 处做体积/速度权衡）

1. **`policy::InlinePolicy`**（见 §4）：独立于 `InliningReducer` 机制，全部内联策略集中于此；
2. **`loops::LoopOptimizer`**：仅在 `HotLoop` Tier 执行 `[heap_opt 冻结隔离] → peel(.rodata 多块自然循环剥离) → Rotate → BCE/LICM → Promote(标量+向量) → Rotate2 → Idiom → AutoVec → LoopSpineCloner(FullUnroll / RuntimeUnroll) → Bump`。因 `run_peel`（[loop_ext.rs:1092-1343](../../../crates/kfrc-cfg-opt/src/loop_ext.rs#L1092-L1343)）需克隆任意多块自然循环并交错 4 轮 `lattice + forward` + 整函数回滚，与线性 `ColdTrapSpine` 结构不兼容，故保持 `peel` 独立于 `LoopSpineCloner` 且位于 `Rotate` 之前；同时移除仅单测消费的死统计 `analyze_guardless_vectorizable_loops`（[loops/mod.rs:194](../../../crates/kfrc-cfg-opt/src/loops/mod.rs#L194)），`heap_opt.rs` 按 `HAS_HEAP_OPS` O(1) 门控并同步适配三参 `HeapFree` 与 2 处既有 soundness 修复。

---

## 2. 双点 SROA 细化设计（修复 `Early-SROA` 时机与 `SlimAVX2<3>` 全部 6 处阻断）

### 2.1 为什么必须保留“双点”而非单点 SROA？
- **`Early-SROA`（`CopyingPhase` 之前）**：函数无 `StackSlot` 时 O(1) 跳过。提前把显式局部槽提升为 SSA 值，直接给 `InliningReducer` 喂入干净的 `Const` / `KnownVariant` 实参，大幅提升 On-the-fly 折叠率；
- **按需 `Post-Inline SROA`（`CopyingPhase` 末尾）**：大量 Rust 热点局部槽（例如 `httparse` 的 `Option<(usize, &u8)>`、`regex_automata` 的 `Option<HalfMatch>`）恰恰是在内联将 `&mut` callee 展开进 caller 之后，或死分支剪枝/循环展开之后才变为“未逃逸”的。

### 2.2 审计发现的 6 项必改细节（缺一即卡死 `SlimAVX2<3>` 或误编译）

1. **`Early-SROA` 必须同步修复 `sroa.rs` 内两处 `IndexAddr` 识别**：
   - 现状除 [sroa.rs:723-727](../../../crates/kfrc-cfg-opt/src/forward/sroa.rs#L723-L727)（`promote_local_slots_once`）外，前置拆拷函数 `sroa_split_slot_copies_and_pairs` 内有**独立的 `exact_slot_off` 遍历（[sroa.rs:102-144](../../../crates/kfrc-cfg-opt/src/forward/sroa.rs#L102-L144)）与资格分支（[sroa.rs:239](../../../crates/kfrc-cfg-opt/src/forward/sroa.rs#L239)）**，遇到 `IndexAddr` 直接标 `slot_non_promotable[si] = true`！
   - **修复**：两处地址追踪同步解析 `IndexAddr(base, Const(k))` 为偏移 `base_off + k * elem_stride`（动态下标仍安全标为 `ineligible`）。
2. **打通 `SlimAVX2<3>` 192B / 96B 纯 SIMD 聚合槽的 `CopyBytes` 拆分与 `fill_gaps`（4 处联动必改）**：
   - 现状单改 `s.size <= 256` 依然无法提升 `SlimAVX2<3>` 的 192B `[Mask<__m256i>; 3]` 与 96B `(__m256i, __m256i, __m256i)`，因为：
     - ① **[sroa.rs:157-161, 412-415](../../../crates/kfrc-cfg-opt/src/forward/sroa.rs#L412-L415)** `slot_is_wide_vec` 显式禁止拆分 32B/64B 向量 `CopyBytes`；
     - ② **[sroa.rs:391, 400-411](../../../crates/kfrc-cfg-opt/src/forward/sroa.rs#L391-L411)** `total <= 64` 且 `total > 32` 要求 `dst_promotable && src_promotable`（双边均为局部槽），而 `SlimAVX2<3>` 从 `&self.masks` 拷入局部槽或从局部槽拷往 `sret` 时**只有单边是局部槽**；
     - ③ **[sroa.rs:258-289](../../../crates/kfrc-cfg-opt/src/forward/sroa.rs#L258-L289)** `fill_gaps` 对未出现在 `slot_acc` 的空洞一律切碎成 `u64` 标量读写，会与 32B `Vec256` 访存触发 `overlaps = true`（L836–846）导致整槽提升失败！
   - **修复**：`single_reg_layout` 支持 `32B`/`64B` `TypeShape::Simd`；`slot_acc` 放宽至 `1|2|4|8|16|32|64`；移除 `slot_is_wide_vec` 拦截；对**递归全由 `TypeShape::Simd` 组成的聚合槽（`<= 256B`）**放宽单边局部槽 `CopyBytes` 拆分，并令 `fill_gaps` 按其向量叶子布局直接发 `32B`/`64B` `TypeShape::Simd` `Load`/`Store`（绝不切碎成 `u64`）；标量小数组（如 `[u8; 8]`）维持无重叠的全槽 8B 或按字节独立提升（不做跨宽混合拆分）。
3. **禁止 16B Pair-Splitting 对 `Vec128` 发射 `ExtractWord`/`PackWords`（P0 误编译！）**：
   - [sroa.rs:305-377](../../../crates/kfrc-cfg-opt/src/forward/sroa.rs#L305-L377) 对任意 16B 重叠访问发射 `ExtractWord`/`PackWords`，会直接违反 [ir-and-simd.md](ir-and-simd.md) §2.2 的向量不变量！必须在 L312 与 L353 显式排除 `func.vec_width_bits(ty).is_some()`。
4. **同步更新两处 `types_compatible`（含 cold-branch PEA）**：
   - 除 [sroa.rs:1005-1015](../../../crates/kfrc-cfg-opt/src/forward/sroa.rs#L1005-L1015) 外，cold-branch PEA（[sroa.rs:923-931](../../../crates/kfrc-cfg-opt/src/forward/sroa.rs#L923-L931)）存在独立的 `types_compatible` 副本，两处均须对同总位宽的 `TypeShape::Simd` 放行位兼容提升；以目标语义类型产出显式位重解释，不沿用源类型专有的 facts（L41）。
5. **补全 `Post-Inline SROA` 触发条件**：
   - `func.has_slots() && (stats.calls_inlined > 0 || stats.branches_folded > 0 || stats.index_addrs_folded > 0 || stats.loops_unrolled > 0)`。
6. **修复 `can_fill_undef`（[sroa.rs:1146](../../../crates/kfrc-cfg-opt/src/forward/sroa.rs#L1146)）以真实支持向量槽 `VecZero`**：
   - 现状 L1146 硬编码 `matches!(slot_layout, Some((1 | 2 | 4 | 8, _)))` 排除了所有 `16|32|64B` 向量槽！须放宽为 `matches!(slot_layout, Some((1 | 2 | 4 | 8, _))) || func.vec_width_bits(slot_ty).is_some()`，对向量槽发 `ConstData::VecZero` + `ValueFact::Unknown`（保持非 SIMD `>8B` 结构体/枚举排除，并继续保留 `!has_field_escapes && !has_cold_escapes && !live_in_hits_loop_header && !live_in[0]` 护栏，清理 L1224 不可达 `if live_in[0]` 死分支）。

---

## 3. `pre_opt_fast` 常量小循环展开的严格边界（Stage 4）

**审计发现（P1）**：
- `pre_opt_fast` 跑在所有内联之前，且 [loops/unroll.rs:397-410](../../../crates/kfrc-cfg-opt/src/loops/unroll.rs#L397-L410) 的 `collect_cold_trap_spine` 会拒绝任何含 `Call`、`SlotAddr`、`CopyBytes`、`SimdWide` 的循环——因此 `pre_opt_fast` 仅能展开**已经无调用、无栈槽、字面量迭代次数 `<= 8` 的纯标量/纯 SSA 向量小循环**（带迭代器/方法调用的循环依然在内联后的 `LoopOptimizer` 展开）；
- 若在 `pre_opt_fast` 沿用现有 `unroll.rs:854` 的 `160..260` 指令预算，会把小 helper 撑爆 `THIN_IMPORT_MAX_INSTS = 80`（[cross_crate.rs:112](../../../crates/kfrc-cfg/src/cross_crate.rs#L112)）与 Phase 1.5 `160` 阈值，**反而阻断跨 crate 与 CGSCC 内联**；
- **展开后必须刷新 `has_loops` 并收口多块冷 trap spine**：[unroll.rs:547-965](../../../crates/kfrc-cfg-opt/src/loops/unroll.rs#L547-L965) 自身不更新 `func.has_loops`，且展开多块 `ColdTrapSpine` 会遗留 `N` 个串联块与死 `Unreachable` 旧块，若只跑 `InstSimplify + Early-SROA`，既清不掉 `summary.has_loops`，又会把块/指令数撑过 80。

**精确规格**：
- **O(1) 跳过**：`if !func.has_loops { return; }`（跳过 ~85% 无循环函数，零编译耗时惩罚）；
- **紧展开上限**：`pre_opt_fast` 模式传入专用预算 `max_trip = 8, max_unrolled_insts = 48`（展开后总指令数严控在 `<= 64`，绝不越过 Thin-Import 80 指令线）；
- **展开后收口**：仅对发生展开的函数补跑 **1 趟无内联轻量 `CopyingPhase`（`InstSimplify + BranchElim + merge_linear_blocks + DCE`）+ `Early-SROA` + `analyze_cfg_and_escapes()`**，彻底折叠冷 trap spine 并把 `summary.has_loops` 真实降为 `false`。

---

## 4. `policy::InlinePolicy`：完整硬护栏 + 预测总大小连续代价模型（Stage 6）

将 [forward/mod.rs:528-861](../../../crates/kfrc-cfg-opt/src/forward/mod.rs#L528-L861) 中十余个互相覆盖的布尔开关整体抽离到 `kfrc-cfg-opt::policy::inline`，严格分为 **3 个顺序阶段**：

### 4.1 阶段 A：硬安全护栏（置于代价模型之前，任何数值不可覆盖！）

按顺序逐条检查，任一不满足即强制拒绝（`Reject`）：
1. **Target Feature 子集安全边界（修复已知特征误蕴含 + 未知特征 `1 << 31` 碰撞双 P0 缺陷！）**：
   - **已知特征误蕴含 bug（P0 审查发现）**：现状 [cfg_backend.rs:262-278](../../../crates/rustc_codegen_kfrc/src/cfg_backend.rs#L262-L278) 手写特征蕴含表把 `vpclmulqdq` 错误展开为包含 `AVX512F`，导致 [forward/mod.rs:131-137](../../../crates/kfrc-cfg-opt/src/forward/mod.rs#L131-L137) 允许把需要 `avx512f` 的 callee 内联进仅标 `vpclmulqdq` 的 caller——而在 `rustc 1.94.1` 下 `znver3` 支持 `vpclmulqdq` 但**不支持 `avx512f`**，误内联会直接触发 `SIGILL`！
   - **未知特征位碰撞 bug**：现状 [cfg_backend.rs:294](../../../crates/rustc_codegen_kfrc/src/cfg_backend.rs#L294) 把所有未知 feature 映到同一 bit `1 << 31`，导致两个不同的未知 feature 误通过子集检查；
   - **根治修复（自 Stage 1 落地，先修 `target_config`！）**：[rustc_codegen_kfrc/src/lib.rs:96-109](../../../crates/rustc_codegen_kfrc/src/lib.rs#L96-L109) 当前 `target_config(&self, _sess)` 硬编码 `["fxsr", "sse", "sse2", "x87"]` 忽略了 `_sess`（导致 `sess.target_features` / `tcx.asm_target_features` 漏掉 `-C target-cpu`/`-C target-feature`！）。必须先修复 `target_config(sess)` 并清理 [convert/intrinsics/x86.rs:210-223](../../../crates/rustc_codegen_kfrc/src/convert/intrinsics/x86.rs#L210-L223) 与 [simd/shuffle.rs:116-126](../../../crates/rustc_codegen_kfrc/src/convert/intrinsics/simd/shuffle.rs#L116-L126) 两处额外手写检查，再从 rustc 真实有效特征集派生 `TargetFeatureSet`（已知特征精确位图 + 未知特征精确名集合，挂在 `FunctionData` 上），由 `InlinePolicy` 与后端 `simd_legality`（[backend-wimmer-x64.md](backend-wimmer-x64.md) §2.4）**共用同一真值源**；仅当 `callee_effective_features ⊆ caller_effective_features` 时放行；
   - **铁律**：`#[inline(always)]` 放行**严格排在 target_feature 子集检查之后**，绝不允许把 `avx2` / `avx512f` callee 塞进不具备该特征的 caller 引发 `SIGILL`！
2. **显式禁止内联标记**：`#[inline(never)]`、`#[cold]` callee、`dod_hints.is_cold_preserve_most`、`protect_exported_sole_wrappers`；
3. **递归保护**：直接自递归（`callee_sym == caller_sym`）与互递归深度上限（`inline_depth <= MAX_INLINE_DEPTH`）；
4. **ABI / 签名匹配**：拒绝 `callee.abi.c_variadic` 或 `args.len() != callee.param_values.len()`（前置在任何 `out.slots`/`out.data_objects` 变更之前，消除 [forward/inline.rs:204-231](../../../crates/kfrc-cfg-opt/src/forward/inline.rs#L204-L231) 失败半写回滚漏洞；同步为 `FunctionSummary` 补齐 `slot_count`/`slot_bytes`/`c_variadic`/`has_non_numeric_asm_labels` 字段）；
5. **栈帧与 `AliasDomain` 槽位护栏**：`caller_slot_bytes + callee_slot_bytes <= MAX_INLINED_FRAME_BYTES`（如 4096B）且常规路径满足 `caller_live_slots + callee_live_slots <= 56`（由 `CopyingPhase` 排除退役槽，仍被取址的 ZST 计为活槽，并防止把 caller 推过 [alias.rs:29-31](../../../crates/kfrc-cfg-ir/src/alias.rs#L29-L31) `MAX_TRACKED_LOCALS = 63` 退化为 `LOCAL_OVERFLOW`）；对 `callee.is_always_inline` 且仅含 1–2 个纯临时非逃逸微槽（`callee_slot_bytes <= 64`，如 `_mm256_*` 或小迭代器辅助）豁免 `<= 56` 槽位计数限制；
6. **`InlineAsm` 局部标签保护**：含非数字局部标签的内联汇编，若 callee 非内部（导出/取址/会被保留定义）则**禁止内联（哪怕一次也会与保留的 callee 撞标签！）**，若为内部单调用点则仅禁止多点重复内联（同步在 `loop_ext.rs:1167` `run_peel` 中拒绝克隆含 `InlineAsm` 的循环）；
7. **跨 Crate 局部 `DataObject` 地址身份护栏（与 [program-graph.md](program-graph.md) §4 统一！）**：callee 引用的跨 crate `Local` 数据对象须已作为可外部链接符号登记进 `ProgramGraph`，或**严格满足 `unnamed_address && !writable && !thread_local && bytes <= 1024` 随体拷贝契约**（同步修复现网 [forward/inline.rs:204-212](../../../crates/kfrc-cfg-opt/src/forward/inline.rs#L204-L212) 漏检 `obj.unnamed_address` 的既有缺陷！凡 `!unnamed_address` 的具名局部静态量严禁随体复制）；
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
- **精确无重复计数（P1 修正）**：`net_added_so_far: i32` 不仅记内联增量，也在非内联 Reducer 折叠/剪死块时扣减对应 `input` 指令数（避免大函数被剪枝后仍吃满二次方 `l1i_penalty`），且在递归内联下**仅在底层单指令实际 `emit`（非 `Copy`/`BlockParam`）或跳过时增量计账**，绝不在内外层递归帧重复累加 `out.insts.len() - before`；使用 `input_live_insts.saturating_add_signed(net_added_so_far)` 杜绝 `usize` 下溢；
- `l1i_penalty(n)` 在 `n <= 300` 时为 `1.0`，超过 `300` 后按平滑二次曲线抬升，彻底消除硬阈值悬崖，同时守住 Zen 4 32 KB L1I 红线。
