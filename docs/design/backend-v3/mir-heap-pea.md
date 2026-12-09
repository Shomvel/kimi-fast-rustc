# `backend v3` 基于 MIR 高层语义的堆分配消除与两阶段部分逃逸分析（PEA）

> 返回总览：[Backend v3 架构总览](README.md) · 前置文档：[`Shomvel/rustc` Co-Design 接线协议](rustc-codesign.md) · [物理三层后端管线](tiered-pipeline.md)

本文档设计 `backend v3` 如何结合 **`Shomvel/rustc` Pillar 3（`BorrowckSemanticFacts`）** 与 **V8 Turboshaft / Graal Partial Escape Analysis（PEA）**，在不破坏 16B `InstRec` 与 1B `AliasDomain(u8)` 紧凑编码的前提下，在 `kfrc-cfg-ir` 与 `kfrc-cfg-opt` 中实现堆分配消除、冷路径分配下沉与循环级 Perceus 缓冲复用，并清晰划定“闭世界对象布局重构”的前后端边界。

---

## 1. 现状审计：`cfg v2` 现有堆优化的 4 处结构性短板

当前 [crates/kfrc-cfg-opt/src/loops/mod.rs](../../../crates/kfrc-cfg-opt/src/loops/mod.rs#L211-L345) 与 [crates/kfrc-cfg-ir/src/ir/opcode.rs](../../../crates/kfrc-cfg-ir/src/ir/opcode.rs#L100-L103) 已初步引入 `HeapAlloc`/`HeapFree`、`run_perceus_heap_reuse` 与 `run_heap_to_stack_elision`，但存在 4 个根本局限：

1. **语义过早打平且编码魔数化**：`HeapAlloc(size, align)` 与 `HeapFree(ptr, size, align)` 只剩裸字节参数，`rec.aux == 1` 被硬编码表示 `__rust_alloc_zeroed`，丢失源对象类型 `TyId`、是否属于 `Box<T>` 还是 `RawVec`/`Vec`/`String` 容器缓冲，也未分配专属 `AliasDomain::Unique` 槽位。
2. **全有或全无逃逸判定（无 PEA）**：[run_heap_to_stack_elision](../../../crates/kfrc-cfg-opt/src/loops/mod.rs#L276) 只要发现指针流入**任何 `BlockParam`**、**任意冷分支（如 `Err(Box<ErrorImpl>)`）**或**任意 `Call` 参数**，即刻判 `escapes = true` 并整体放弃——既未查询 `summary/mod.rs` 早已算出的 `nocapture_mask`，也未利用 Pillar 3 的 `owned_move_params`。
3. **Pass 时序过晚**：`run_heap_to_stack_elision` 放在 Phase 2（`loops/mod.rs`），此时 `Early-SROA` 与多轮 `CopyingPhase` 已结束；即便将 `Box<(u64, u64)>` 栈化为 `StackSlot`，也无法再标量替换为纯 SSA 寄存器。
4. **Perceus 复用受限于单块且零调用**：[run_perceus_heap_reuse](../../../crates/kfrc-cfg-opt/src/loops/mod.rs#L211) 只能在同一个基本块内匹配完全相同的 `(const size, const align)` 且中间不能有任何 `Call`，无法覆盖循环内临时 `Vec`/`String` 的复用热点。

---

## 2. S-IR 语义升格：保持 1B `AliasDomain(u8)` 与 16B `InstRec` 零膨胀

### 2.1 `HeapAllocDecl` Side-Table（消除 `aux == 1` 魔数）

在 `Function` 上新增紧凑 side-table `pub heap_allocs: Vec<HeapAllocDecl>`，`Opcode::HeapAlloc` 的 `rec.aux` 存 `HeapAllocId(u16)`（`0` 保留给传统无元数据分配）：

```rust
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HeapAllocKind {
    /// 固定大小单对象分配 (`Box::new` / `LangItem::ExchangeMalloc`)
    BoxedObject = 0,
    /// 可增长切片/容器底层缓冲 (`RawVec` / `Vec` / `String`)
    GrowableBuf = 1,
    /// 通用裸分配 (仅字节大小与对齐，无容器协议)
    RawBytes = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeapAllocDecl {
    pub kind: HeapAllocKind,
    /// 已知源对象类型（`BoxedObject` 为 `T`，`GrowableBuf` 为元素 `T`），未知为 `None`
    pub elem_ty: Option<TyId>,
    /// 是否要求零初始化 (`__rust_alloc_zeroed`，取代旧版 `rec.aux == 1` 魔数)
    pub zeroed: bool,
    /// 元素是否需要执行 `Drop`（直接喂给 Loop-Carried Perceus 合法性检查）
    pub elem_needs_drop: bool,
    /// 是否满足 Rust 标准分配器可消除契约（`allockind("alloc")`）
    pub elidable_std_alloc: bool,
}
```

### 2.2 `AliasDomain(u8)` 零膨胀编码（与 `Shomvel/rustc` Pillar 3 位级同构）

> [!IMPORTANT]
> **硬不变量**：严禁将 `AliasDomain` 扩成 `u16`（否则撑破 16B `InstRec` 且破坏与 `Shomvel/rustc` `borrowck_facts::AliasDomainTag(u8)` 的零拷贝同构）。

复用 [crates/kfrc-cfg-ir/src/alias.rs](../../../crates/kfrc-cfg-ir/src/alias.rs) 已预留的 **`Unique(0..=62)`（编码 `65..=127`）** 统一承载 `&mut` 独占借用与未逃逸的新 `HeapAlloc`：
- 为每个静态 `HeapAlloc` 按顺序分配下一个空闲的 `AliasDomain::unique(next_unique_id)`（记入 `rec.alias`），并沿用现有 64-bit 流敏感 `EscapeState` 位图追踪逃逸；
- 若单函数内（含内联后）`&mut` 参数 + `HeapAlloc` 总数超过 63 个，超出部分安全溢出退化为 `AliasDomain::SHARED_UNKNOWN`（零错编风险）；
- 未逃逸前，`Unique(i)` 与所有 `Local(*)`、`Frozen(*)`、`READONLY_CONST` 及任意 `Unique(j)`（`i != j`）严格不相交；一旦存入外部内存或传入非 `nocapture` 调用，立即沿流敏感 `EscapeState` 置位逃逸。

### 2.3 双轨前端识别边界

- **`Shomvel/rustc` 轨道（主战路径）**：在 `rustc_mir_build` / `rustc_kfrc_dod` 直接通过 `LangItem::ExchangeMalloc`、标准 `Box` / `RawVecInner` 定义 ID 与 `Ty::needs_drop(tcx)` 产出精确 `HeapAllocDecl`（并通过 Pillar 3 同步透传 `local_alias_domains`、`owned_move_params`、`frozen_refs`），彻底告别脆弱的符号名匹配。
- **Stock `rustc` 轨道（兼容回退）**：在 `rustc_codegen_kfrc/src/convert/` 仅对确认的标准分配符号（`__rust_alloc` / `__rust_alloc_zeroed` / `exchange_malloc` / `__rust_dealloc`）保守标注 `HeapAllocKind::BoxedObject` / `RawBytes`，识别失败自动退化为普通 `Call`。

---

## 3. 核心算法一：支持循环回边的两阶段 PEA + Allocation Sinking

参考 **Graal Partial Escape Analysis** 与 **V8 Turboshaft Escape Analysis**，将 `PartialEscapeReducer` 集成在 **Phase 1 `CopyingPhase`** 中。

> [!WARNING]
> **关键算法补正：普通单遍前向 RPO 无法正确处理循环回边！**
> 首次访问循环头（`LoopHeader`）时，尚未扫描循环体，不知道虚拟对象是否会在循环体后半段被改写字段或触发逃逸。必须采用 **有界循环重走（Bounded Loop Re-walk）** 或 **两阶段不动点**，严禁靠单遍 RPO 直接下结论。

```mermaid
flowchart TD
    ALLOC["HeapAlloc (elidable_std_alloc && BoxedObject && size <= 256B)"] --> VOBJ["创建 VirtualObject(id): 字段表 (off, len) -> SSA ValueId"]
    VOBJ --> RW["Load/Store(VObj + off): 直接读写字段 SSA ValueId (标量替换)"]
    VOBJ --> LOOP{"进入 LoopHeader?"}
    LOOP -->|"首次进入"| SNAP["保存入口快照, 乐观按 Virtual 走循环体"]
    SNAP --> BACK{"扫描到循环回边: 字段被改写或循环体内逃逸?"}
    BACK -->|"无变化 (收敛)"| KEEP["确认循环内保持 Virtual / 标量 BlockParam"]
    BACK -->|"字段修改 (第1次重走)"| REWALK["在 LoopHeader 补标量字段 BlockParam, 回滚重走循环体 (上限 2 轮)"]
    BACK -->|"循环体内逃逸 或 >2轮未收敛"| PREMAT["强制在 Loop Preheader 提前 Materialize (绝不下沉进循环体!)"]
    VOBJ --> JOIN["非循环多前驱汇合块"]
    JOIN -->|"全部前驱均为 Virtual"| VPHI["为活跃字段插入标量 BlockParam"]
    JOIN -->|"部分逃逸 / 部分 Virtual"| MAT1["在 Virtual 前驱边末尾插入 Materialize (下沉分配 + 写回字段)"]
    VOBJ --> ESC["真正逃逸点 (Return / 存外部内存 / 非 nocapture Call / PtrToInt)"]
    ESC --> MAT2["在逃逸点之前原地 Materialize (冷分支逃逸 => 热路径 0 分配)"]
    VOBJ --> FREE["HeapFree(VObj)"]
    FREE -->|"全路径未 Materialize"| KILL["直接删除 HeapFree (零 malloc / 零 free)"]
```

### 3.1 虚拟对象状态机（Per-Block Flow-Sensitive State）

```rust
enum ObjState {
    /// 尚未物化：字节由精确的字段偏移 -> SSA ValueId 映射表示
    Virtual {
        decl: HeapAllocId,
        size: u32,
        align: u32,
        /// `zeroed == true` 时未写字段隐式为 0，无需发射初始化指令
        zeroed: bool,
        fields: SmallVec<[(u32, u32, ValueId); 8]>, // (byte_off, byte_len, ssa_val)
    },
    /// 已在当前路径物化为真实指针（栈槽 SlotAddr 或真实 HeapAlloc 结果）
    Materialized(ValueId),
}
```

### 3.2 五条核心规则与 Soundness 护栏

1. **全路径未逃逸 → 零分配纯 SSA（或栈化降级）**：
   - 若所有 `Load`/`Store` 为常量偏移且无逃逸，原 `HeapAlloc` 与所有 `HeapFree` **彻底消失**，字段全程活在物理寄存器中；
   - 若存在动态下标（如小型 `Box<[u8; 64]>`）或传递给需要内存地址的 `nocapture` 函数且不跨逃逸点：直接物化为局部 `StackSlot`（若 `zeroed` 则发 `VecZero` 清零），零堆分配。
2. **仅冷分支逃逸 → Allocation Sinking（分配下沉）**：
   - 典型场景：`let err = Box::new(ErrorImpl { line, col, code }); if ok { ... } else { return Err(err); }`。
   - 热路径 `err` 保持 `Virtual`（字段在寄存器或被 DCE 消除）；仅进入 `else` 冷块逃逸点前触发 `materialize(obj)`，随后按当前支配点的 SSA 字段值写回新分配内存。
3. **与 `nocapture_mask`、Pillar 3 `owned_move_params` 及 `InliningReducer` 协同**：
   - 传给可内联 callee 时，`InliningReducer` 透传虚拟对象身份；
   - 传给未内联但 `nocapture_mask` 为真（或只读借用）的 callee 且 `size <= 256B` 时，若无其他堆逃逸路径，直接栈化物化。
4. **绝不把堆分配下沉进更深循环层**：
   - 强制不变量：`materialize_bb.loop_depth <= orig_alloc_bb.loop_depth`；若循环外分配的对象在循环内某分支逃逸，立即退回 preheader 物化（见上文 Loop Re-walk 规则）。
5. **`#[global_allocator]` / OOM / 指针身份硬红线**：
   - **分配器可消除边界**：仅当 `decl.elidable_std_alloc == true`（满足 rustc/LLVM `allockind("alloc")` 语义，未直调外部不透明 `malloc`/FFI）才允许消除与下沉；
   - **指针身份红线**：若对指针执行 `PtrToInt` 或与另一外部指针做相等性比较（非 `null` 检查），立即保守物化，保证地址唯一性语义；
   - **栈帧安全上限**：栈化物化严格限定 `size <= 256B && align <= 64 && align.is_power_of_two()`，计入 `MAX_INLINED_FRAME_BYTES`。

---

## 4. 核心算法二：循环级 Perceus 缓冲复用与自动栈上 Scratch

针对 `serde_json`、`semver`、`ripgrep` 中“循环内反复创建局部 `Vec`/`String`、使用、然后 `drop`”的热点，升级 `loops/heap_opt.rs` 为 **Loop-Carried Perceus（仅 Tier 2 Phase 2）**。

### 4.1 严格前置识别条件（防脆弱误判）

不对任意黑盒函数瞎猜，仅在 **Phase 1 内联展开 `RawVec` 慢路径后**，对自然循环 `L`（单一 preheader `P`，明确 exit 集合 `E`）同时满足以下 5 条时触发：
1. 循环体内存在标注为 `HeapAllocKind::GrowableBuf` 的分配点 `A`（`elem_size > 0`，**显式排除 ZST**）；
2. 指针生命周期严格闭合在单次迭代内（不逃逸出 `L`、不存入循环外内存、不返回）；
3. **析构与异常安全门**：满足 `decl.elem_needs_drop == false`（如 `Vec<u8>`、`String`、`Vec<usize>`/`Copy` 解析缓冲），且循环体满足 **`nounwind`（Pillar 6 下默认成立）** 或所有 unwind landing pad 均可枚举唯一释放边界；
4. 所有正常迭代退出路径均匹配对应 `HeapFree(ptr, cap * elem_size, align)`；
5. 不存在 `shrink_to_fit` / 自定义重新解释对齐等改变 `(ptr, cap)` 协议的未识别调用。

### 4.2 变换方案（Hoist + Reset + 128B Inline Scratch）

1. **缓冲提升（Buffer Hoisting）**：
   - 在 preheader `P` 初始化循环携带 `BlockParam`：`(buf_ptr, buf_cap) = (dangling, 0)`；
   - 迭代内按需复用：`if need_cap <= buf_cap { reuse buf_ptr } else { realloc/alloc new, update (buf_ptr, buf_cap) }`；
   - 删除循环体末尾 `HeapFree`，在全部出口边 `E`（含早退/unwind pad）统一补发一次 `if buf_cap > 0 { HeapFree(buf_ptr, buf_cap * elem_size, align) }`。
2. **128B 自动栈上 Fast Path**：
   - 对已知小缓冲或热循环，在 preheader 分配 128B 局部 `StackSlot` 作为初始 `(buf_ptr = slot, buf_cap = 128 / elem_size)`，退出时仅当 `buf_ptr != slot` 才调 `HeapFree`——常规短迭代全程 **0 次 `__rust_alloc` / 0 次 `__rust_dealloc`**。

---

## 5. 架构边界声明：为什么“闭世界对象字段重排 / DFE”不在后端做？

> [!CAUTION]
> **后端 `ProgramGraph` 严禁事后改写已固化的 `Adt` 字段布局。**

在 `rustc` 流水线中，`repr(Rust)` 结构体的字段字节偏移、`size_of::<T>()` / `align_of::<T>()` 常量折叠、`static`/`const` 初始字节数组、`vtable` 布局描述以及分配器传入的 `size`/`align` 均在前端 `TyCtxt::layout_of` 阶段永久固化。后端单靠扫描 `Field`/`FieldAddr` 删除字段或重排偏移必然导致常量数据与 vtable 失配。

**正确归属（Future / M6 Fork-Only）**：
- 若未来需要闭世界死字段消除（DFE）与热冷字段打包，唯一安全路径是在 **`Shomvel/rustc` 的 `rustc_ty_utils::layout_of` 阶段**（消费 `WorkspaceCtxt` 闭世界可见性与 Sample-PGO 字段热度表）前置决定布局，使 const-eval、vtable 与 MIR 从源头保持 100% 一致。
- 该项明确不纳入 Backend v3 M1–M5 交付主线。

---

## 6. 与 `cfg v2` 及 `Shomvel/rustc` 管线的衔接位置

| 阶段 | 现有 `cfg v2` | `backend v3` 调整 |
| :--- | :--- | :--- |
| `Shomvel/rustc` / `dod_bridge` | 仅传标量 `non_null`/`deref_arg_bytes` | 零拷贝透传 Pillar 3 `AliasDomainTag(u8)`、`owned_move_params`、`frozen_refs` 与基于 `LangItem` 的 `HeapAllocDecl`（Stock `rustc` 走保守回退） |
| `kfrc-cfg-ir::build` | 产出裸 `HeapAlloc(sz, al)` + `aux == 1` | 写入 `Function::heap_allocs` 并分配 1B `AliasDomain::unique(id)`（≤63，溢出退化 `SHARED_UNKNOWN`） |
| **Phase 1 `CopyingPhase`** | `Early-SROA` + `Inlining` + `LoadElim` + `GVN` | 并入 **两阶段 / Loop Re-walk `PartialEscapeReducer`（PEA + Allocation Sinking）**，消费 `nocapture_mask` 与 `owned_move_params` |
| **Phase 2 `LoopOptimizer`** | 单块 `run_perceus_heap_reuse` + 晚置 `heap_to_stack` | 升级为 **Loop-Carried Perceus（严格 `elem_size > 0 && !elem_needs_drop` + 128B 栈 scratch）**；原 `heap_to_stack` 退化为兜底校验 |
| `MachineLoweringPhase` | `HeapAlloc` → `__rust_alloc` 调用 | 仅对仍存活的真实 `HeapAlloc`/`HeapFree`（含下沉到冷分支的物化点）降级为运行时调用 |
