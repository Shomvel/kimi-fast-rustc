# `backend v3` 基于 MIR 高层语义的堆分配消除、部分逃逸分析（PEA）与对象重构

本文档详细设计 `backend v3` 如何利用 **Rust MIR 的强静态所有权与类型语义**，结合 **V8 Turboshaft Escape Analysis / Graal Partial Escape Analysis (PEA)** 的虚拟对象与分配下沉机制，在 `kfrc-cfg-ir` 与 `kfrc-cfg-opt` 中实现对堆分配、短期容器（`Box`/`Vec`/`String`）及内部数据结构的深度消除与重构——这是 `kfrc` 相比标准 LLVM `-O3` 最具结构性优势的加速红利区。

---

## 1. 现状审计：`cfg v2` 现有堆优化的 4 处结构性短板

当前 [crates/kfrc-cfg-opt/src/loops/mod.rs](../../../crates/kfrc-cfg-opt/src/loops/mod.rs#L211-L345) 与 [crates/kfrc-cfg-ir/src/ir/opcode.rs](../../../crates/kfrc-cfg-ir/src/ir/opcode.rs#L100-L103) 已初步引入 `HeapAlloc`/`HeapFree`、`run_perceus_heap_reuse` 与 `run_heap_to_stack_elision`，但存在 4 个根本局限，导致真实热点 crate（`serde_json`、`semver`、`ripgrep`）几乎吃不到收益：

1. **语义过早打平**：`HeapAlloc(size, align)` 与 `HeapFree(ptr, size, align)` 只剩裸字节参数，丢失了源对象类型 `TyId`、是否属于 `Box<T>` 还是 `RawVec`/`Vec`/`String` 动态缓冲、以及独立别名域（当前 `HeapAlloc` 未分配专属 `AliasDomain`，易与全局内存保守冲突）。
2. **全有或全无逃逸判定（无 PEA）**：[run_heap_to_stack_elision](../../../crates/kfrc-cfg-opt/src/loops/mod.rs#L276) 只要发现指针出现在**任何 `BlockParam` 边参数**、**任意冷分支（如 `Err(Box<ErrorImpl>)`）**或**任意 `Call` 参数**中，即刻判 `escapes = true` 并整体放弃：
   - 实际上 `summary/mod.rs` 早已通过模块级不动点算出了精确的 `nocapture_mask`，但 `heap_to_stack` 从未查询 `callees.get_summary().nocapture_mask`！
   - 实际上 Rust 中大量 `Result<T, Box<E>>`、`Cow<str>`、条件缓存仅在 1% 的冷路径逃逸，99% 的热路径完全不逃逸。
3. **Pass 时序过晚**：`run_heap_to_stack_elision` 放在 Phase 2（`loops/mod.rs`），此时 `Early-SROA` 与多轮 `CopyingPhase` 已全部结束；即便将 `Box<(u64, u64)>` 栈化为 `StackSlot`，也无法再被标量替换（Scalar Replacement）成纯 SSA 寄存器与常量折叠。
4. **Perceus 复用受限于单块且零调用**：[run_perceus_heap_reuse](../../../crates/kfrc-cfg-opt/src/loops/mod.rs#L211) 只能在同一个基本块内匹配完全相同的 `(const size, const align)` 且中间不能有任何 `Call`；无法消除循环中“每轮迭代创建临时 `Vec`/`String` → 填充解析 → 退出迭代 `drop`”这一 Rust 最典型的堆分配热点。

---

## 2. S-IR 语义升格：保留所有权与容器级元数据（`kfrc-cfg-ir`）

在不破坏 16B `InstRec` 紧凑编码的前提下，通过 side-table `Function::heap_allocs: Vec<HeapAllocDecl>`（`InstRec.aux` 存 `HeapAllocId(u32)`）保留 MIR 语义：

```rust
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HeapAllocKind {
    /// 固定大小单对象分配 (`Box::new`, `alloc::alloc::alloc` 固定类型)
    BoxedObject = 0,
    /// 可增长切片/容器底层缓冲 (`RawVec::allocate_in` / `Vec` / `String`)
    GrowableBuf = 1,
    /// 通用裸分配 (仅字节大小与对齐，无容器协议)
    RawBytes = 2,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeapAllocDecl {
    pub kind: HeapAllocKind,
    /// 已知源对象类型（`BoxedObject` 为 `T`，`GrowableBuf` 为元素 `T`），未知为 `None`
    pub elem_ty: Option<TyId>,
    /// 是否要求零初始化 (`__rust_alloc_zeroed`)
    pub zeroed: bool,
    /// 是否保证返回非空指针（Rust `alloc` 返回经 `NonNull` 校验后的有效分配）
    pub non_null: bool,
    /// 为每个静态分配点分配独立不相交的 `AliasDomain::HeapObj(id)`
    pub alias: AliasDomain,
}
```

### 2.1 `AliasDomain` 扩展与不相交证明

在 [crates/kfrc-cfg-ir/src/alias.rs](../../../crates/kfrc-cfg-ir/src/alias.rs) 中，每个未逃逸的 `HeapAlloc` 共享局部槽的 63-bit 精确追踪机制（或独立 `HeapObj(u16)` 域）：
- 任意新分配的 `HeapObj(i)` 在未逃逸前，**绝对不与任何参数指针、全局变量、栈槽或其他 `HeapObj(j)` ($i \ne j$) 别名**；
- 只有当 `HeapObj(i)` 实际存入外部内存或传给非 `nocapture` 调用时，才沿流敏感 `EscapeState` 标为已逃逸（与局部 `StackSlot` 遵循完全一致的逃逸状态机！）。

### 2.2 前端模式识别边界（`rustc_codegen_kfrc`）

在 `convert/calls.rs` 识别标准库稳定分配入口（仅标注语义，不改变正确性，失败自动退化为普通 `Call`）：
- `alloc::alloc::exchange_malloc` / `__rust_alloc` / `__rust_alloc_zeroed` → `Opcode::HeapAlloc`（根据目标转换类型推导 `BoxedObject` vs `RawBytes`）；
- `alloc::raw_vec::RawVecInner::try_allocate_in`（或其单态化内联后的 `HeapAlloc` + `(ptr, cap)` 构造）→ 标注 `HeapAllocKind::GrowableBuf`；
- `__rust_dealloc` → 保持三参 `Opcode::HeapFree(ptr, size, align)`，并与 `HeapAlloc` 保持精确对应。

---

## 3. 核心算法一：流敏感部分逃逸分析 + 分配下沉（PEA + Allocation Sinking）

参考 **V8 Turboshaft Escape Analysis** 与 **Graal Partial Escape Analysis**，将 `PartialEscapeReducer` 作为 **Phase 1 `CopyingPhase` 的核心 Reducer**（与 `InliningReducer`、`LoadElimReducer` 在同一 RPO 双缓冲拷贝中融合运行！）：

```mermaid
flowchart LR
    ALLOC["HeapAlloc (BoxedObject, 常量小尺寸 <= 256B)"] --> VOBJ["创建 VirtualObject(id): 字段表 off -> SSA ValueId (零真实分配)"]
    VOBJ --> RW["Load/Store(VirtualObject + off): 直接读写字段 SSA ValueId (标量替换)"]
    VOBJ --> NC["Call(nocapture arg): 只读/不捕获调用按需临时栈物化或字段透传"]
    VOBJ --> JOIN["多前驱 CFG 汇合块"]
    JOIN -->|"全部前驱均为 Virtual"| VPHI["为每个活跃字段插入标量 BlockParam, 保持 Virtual 状态"]
    JOIN -->|"部分前驱逃逸 / 部分 Virtual"| MAT1["在 Virtual 前驱边末尾插入 Materialize (下沉真实 HeapAlloc + 写回字段 SSA 值)"]
    VOBJ --> ESC["真正逃逸点 (Return / 存入外部内存 / 非 nocapture Call)"]
    ESC --> MAT2["在逃逸点之前原地 Materialize (冷分支逃逸 => 热路径 0 分配)"]
    VOBJ --> FREE["HeapFree(VirtualObject)"]
    FREE -->|"从未 Materialize"| KILL["直接删除 HeapFree (零 malloc / 零 free)"]
```

### 3.1 虚拟对象状态机（Per-Block Flow-Sensitive State）

在 `CopyingPhase` 的每个基本块维护 `VirtualObjectState`（挂在 `CopyingContext` 上，按支配树/RPO 传递）：

```rust
enum ObjState {
    /// 尚未物化：所有字节由精确的字段偏移 -> SSA ValueId 映射表示
    Virtual {
        decl: HeapAllocId,
        size: u32,
        align: u32,
        /// `zeroed == true` 时未写字段默认隐式为 0，无需发射初始化指令
        zeroed: bool,
        fields: SmallVec<[(u32, u32, ValueId); 8]>, // (byte_off, byte_len, ssa_val)
    },
    /// 已在当前路径物化为真实指针（栈槽 SlotAddr 或真实 HeapAlloc 结果）
    Materialized(ValueId),
}
```

### 3.2 四条关键规则与 Soundness 护栏

1. **全路径未逃逸 → 零分配纯 SSA（或栈化降级）**：
   - 若某 `VirtualObject` 直到所有可达路径的 `HeapFree` 或函数返回前都未发生任何逃逸（包括所有 `Load`/`Store` 都是常量偏移且无动态下标），则原 `HeapAlloc` 与所有 `HeapFree` **彻底消失**，对象字段全程活在物理寄存器中！
   - 若对象存在动态下标（如小型 `Box<[u8; 64]>`）或传递给需要真实内存地址的 `nocapture` 函数（如 `memcmp`/`hash`），且**不跨越逃逸点**：直接物化为局部 **`StackSlot`**（零堆分配、零 `HeapFree`，若 `zeroed` 则发 `VecZero` 写清零）。
2. **仅冷分支逃逸 → Allocation Sinking（分配下沉）**：
   - 典型场景：`let err = Box::new(ErrorImpl { line, col, code }); if ok { ... } else { return Err(err); }` 或 `serde_json` / `semver` 解析器中的状态对象。
   - 热路径上 `err` 保持 `ObjState::Virtual`，字段只保存在寄存器或直接被 DCE 消除；
   - 仅在进入 `else` 冷块逃逸点时触发 `materialize(obj)`：发射 `HeapAlloc`（若失败处理/OOM 契约需要，保留原分配点前的副作用顺序约束，见第 4 条护栏），随后将当前寄存器中的 `fields` 写入新分配内存，并把指针交给 `return Err(ptr)`。
3. **与 `nocapture_mask` 和 `InliningReducer` 协同**：
   - 当 `VirtualObject` 作为参数传递给一个可内联 callee 时，`InliningReducer` 直接把虚拟对象身份透传给 callee 形参（callee 内部的字段读写全部折叠为寄存器操作，完全绕开内存！）；
   - 当 callee 未内联但其 `FunctionSummary::nocapture_mask` 证明对应形参不捕获且 `size <= 256B` 时，优先物化到局部 `StackSlot`（若未同时存在外部堆逃逸路径），避免把整个对象退化回堆分配。
4. **严格 Soundness 护栏（防止违背 Rust 语义）**：
   - **OOM / 分配副作用顺序**：`HeapAlloc` 在 Rust 中可能触发 OOM panic 或全局自定义 `#[global_allocator]` 副作用；仅当符合 Rust/LLVM `alloc` 可消除语义（即标准 `exchange_malloc`/`__rust_alloc` 可被编译器消除/延迟，与 Rust `rustc` / LLVM `allocsize`/`allockind("alloc,uninitialized")` 契约一致）时允许下沉与消除；
   - **严禁把堆分配下沉进更深循环层**：`materialize` 必须满足 `target_bb.loop_depth <= orig_alloc_bb.loop_depth`，绝不可把循环外分配下沉到循环内部导致分配次数暴涨！
   - **禁止跨 `PointerIdentity` 比较消除**：若程序对 `HeapAlloc` 返回指针执行了 `PtrToInt` 或与另一外部指针做相等性比较（非 `null` 检查），立即保守物化，保证地址唯一性语义；
   - **尺寸与栈溢出上限**：栈化物化严格限制 `size <= 256B && align <= 64 && align.is_power_of_two()`，且计入函数总栈帧预算（≤ `MAX_INLINED_FRAME_BYTES`），绝不在循环体内无限动态 `alloca`。

---

## 4. 核心算法二：循环级 Perceus 缓冲复用与自动 `SmallVec` 栈缓冲

针对 `serde_json`、`semver`、`ripgrep` 中“在循环内部反复创建局部 `Vec`/`String`、使用、然后 `drop`”的热点模式，升级现有单块 `run_perceus_heap_reuse` 为 **Loop-Carried Perceus（位于 Tier 2 Phase 2）**：

### 4.1 识别模式（不依赖源码硬编码，纯 IR 形态驱动）

在一个自然循环 $L$（单一 preheader $P$，明确 exit 集合 $E$）中，若满足：
1. 循环体内存在局部 `Vec`/`String` 风格的 `GrowableBuf` 分配 $A$（或 `RawVec` 扩容循环），其指针生命周期完全闭合在单次迭代内（不逃逸出 $L$、不存入循环外内存、不返回）；
2. 迭代结束前在所有正常退出循环体的路径上都会执行对应的 `HeapFree(ptr, cap * elem_size, align)`。

### 4.2 变换方案（Hoist + Reset）

1. **缓冲提升（Buffer Hoisting）**：
   - 在 preheader $P$ 初始化一对循环携带 `BlockParam`：`(buf_ptr, buf_cap) = (null_or_dangling, 0)`；
   - 循环体内首次需要分配容量 $c$ 时，改为检查 `if c <= buf_cap { reuse buf_ptr } else { realloc/alloc new, update (buf_ptr, buf_cap) }`；
   - 删除循环体末尾的 `HeapFree`（保留元素级 `drop_in_place` 如需要！对 `Copy`/无析构元素如 `u8`/`char`/`usize` 则零额外代价）；
   - 在循环所有出口块 $E$（含异常/早退边）统一补发一次 `if buf_cap > 0 { HeapFree(buf_ptr, buf_cap * elem_size, align) }`。
2. **小型固定容量 Inline Scratch 兜底（自动栈上 Fast Path）**：
   - 当静态或剖面证明大多数迭代需求字节数 $\le 128\text{B}$ 时，在 preheader 分配 128B 局部 `StackSlot` 作为初始 `(buf_ptr = slot, buf_cap = 128/elem_size)`，退出时仅当 `buf_ptr != slot` 才调用 `HeapFree`——热循环全程 **0 次 `__rust_alloc`、0 次 `__rust_dealloc`**！

---

## 5. 核心算法三：LTO 闭世界对象重构（Dead Field Elimination + Cold-Field Splitting）

在 `ProgramGraph`（`fat` / `fat_lazy` LTO 模式，模块内所有对该 `TypeShape::Adt` 的引用完全可见）中，对满足 **闭世界安全条件** 的 Rust 内部结构体执行布局重构：

### 5.1 闭世界安全前置条件（缺一不可）
- 非 `#[repr(C)]`、非 `#[repr(transparent)]`、非 `#[repr(packed)]`、非 `union`；
- 该 `Adt` 类型未出现在任何外部导出符号（`Exported` / `Extern`）的参数/返回值签名中；
- 程序图中不存在对该类型或其字段的 `CastKind::Transmute` / 原始指针强转 / `InlineAsm` 内存偏移硬编码。

### 5.2 两项核心重构变换

1. **Dead Field Elimination（只写不读字段消除）**：
   - 扫描程序图中该 `Adt` 的全部 `Field` / `FieldAddr` / `UpdateField` 访问；
   - 若字段 $f$ 在全程序范围内**零读取**（常见于泛型状态机、解析器中未启用的配置/统计/诊断字段），在构建布局阶段直接将其尺寸置 0、所有对该字段的 `Store` 标死。
2. **Hot/Cold 字段重排与拆分（Cold-Field Packing）**：
   - 统计各字段在 `Tier2Hot` 循环块 vs `is_cold` 块中的访问频次；
   - 将高频热字段（如状态机 `state`、指针 `cur`/`end`、哈希 `ctrl`）重排到结构体最前部，使其紧凑落在**同一条 64B Cache Line** 内；
   - 将仅在冷路径访问的大字段（如 `ErrorContext`、`Vec<Warning>`）推至结构体末尾（或对大结构体拆分为冷侧指针），显著提升 D-Cache 空间局部性。

---

## 6. 与现有 `cfg v2` Pass 管线的衔接位置

| 阶段 | 现有 `cfg v2` | `backend v3` 调整 |
| :--- | :--- | :--- |
| `kfrc-cfg-ir::build` | 产出裸 `HeapAlloc(sz, al)` | 同步写入 `Function::heap_allocs`（`AllocKind`/`elem_ty`/`zeroed`/`AliasDomain::HeapObj`） |
| `ProgramGraph`（跨函数） | 计算 `nocapture_mask` 与 `no_write` | 额外执行闭世界 `Adt` 可重构性扫描与字段热度统计 |
| **Phase 1 `CopyingPhase`** | `Early-SROA` + `Inlining` + `LoadElim` + `GVN` | 并入 **`PartialEscapeReducer`（Virtual Object + PEA + Allocation Sinking）**，消费 `nocapture_mask` |
| **Phase 2 `LoopOptimizer`** | 单块 `run_perceus_heap_reuse` + 晚置 `heap_to_stack` | 升级为 **Loop-Carried Perceus（循环缓冲提升 + 自动栈上 Scratch）**；原晚置 `heap_to_stack` 退化为 Phase 1 未覆盖模式的兜底校验 |
| `MachineLoweringPhase` | `HeapAlloc` → `__rust_alloc` 调用 | 仅对仍存活的真实 `HeapAlloc`/`HeapFree`（含下沉到冷分支的物化点）降级为运行时调用 |
