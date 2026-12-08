# `cfg v2` Rust 语义深度利用增强规范（Tier A + Tier B）

> **定位与原则**：`cfg v2` 的 Stage 0–6 聚焦于建立干净的 7-Crate 架构、一等 SSA SIMD、Wimmer 多宽分配器、`Sir`/`Lir` 编译期隔离、`CopyingPhase` 与 `ProgramGraph`；在此基础上，本文档系统性补齐当前仅兑现约 40%–50% 的 **7 大 Rust 高阶语义红利**，使其成为 `kimi-fast-rustc` 在 `httparse`、`semver`、`regex_automata` 等重度 Rust 抽象热点上追平乃至反超 LLVM 的核心差异化能力。
> - **零 IR 膨胀原则**：全部能力直接复用既有 16B `InstRec`、`AliasDomain`、`ValueFact`、`RecordedTypes`、`AnalysisCache` 与 `verify_sir`/`verify_lir`，不引入新 IR 层级；
> - **严格 Soundness 红线**：每一项语义推导必须配有 Miri / Stacked Borrows / Tree Borrows 负例回归，绝不误伤 `UnsafeCell`/`!Freeze`/`!Unpin`/`MaybeUninit`/有符号 `NonZeroI*`/投机 UB 边界。

---

## 1. 全景缺口诊断（基线 `main @ 82b2a3a`）

| # | Rust 语义事实 | `82b2a3a` 代码现状 | 漏掉的优化机会 | 归属分层 & 阶段 |
| :-: | :--- | :--- | :--- | :---: |
| **1** | **自定义 ADT 的 `T: Freeze`** | [build.rs:749-765](../../../crates/kfrc-cfg-ir/src/build.rs#L749-L765) 对所有 `TypeShape::Adt` 直接返 `false` | `&self`（`&SlimAVX2`、`&Parser`、`&DFA`、`&Vec`、`&String`）全退化为 `SHARED_UNKNOWN`，阻断跨调用复用与 Load LICM | **Tier A**（Stage 4 / 6b） |
| **2** | **`inhabited_variants` / `scalar_validity` / 对齐保证** | `kfrc-body` 已提取 `inhabited_variants` 与 `scalar_validity`，但 `crates/kfrc-cfg*/src/` 消费率为 **0**（[build.rs:771](../../../crates/kfrc-cfg-ir/src/build.rs#L771) 靠字符串前缀猜 `NonNull`）；对齐保证 **0** 消费 | 无法剪除 `Result<T, Infallible>`/`!` 死臂、未用 `char <= 0x10FFFF`/枚举 tag 区间与引用对齐低位零 `KnownBits` | **Tier A**（Stage 4 / 6b） |
| **3** | **`SliceLen` 上界 `isize::MAX / sizeof(T)`** | [lattice.rs:544-575](../../../crates/kfrc-cfg-opt/src/lattice.rs#L544-L575) 仅对静态数组返常量，普通切片返 `Bottom` | 错失 `i < slice.len()` 下 `i + 1` 与 `i * sizeof(T)` 无溢出证明及重切 BCE | **Tier A**（Stage 4 / 6b） |
| **4** | **`Offset`（`inbounds`）与 `Unchecked`（`nuw`/`nsw`/`exact`）** | [lattice.rs:921-954](../../../crates/kfrc-cfg-opt/src/lattice.rs#L921-L954) 与 `reduce.rs` 将 `AddUnchecked` 等同 wrapping `Add`；`Offset` 未传 `NonNull` 或无回绕序 | 错失 `slice::Iter` / `httparse` / `semver` 尾指针迭代中的冗余空指针与比较消除 | **Tier A**（Stage 4 / 6b） |
| **5** | **`StorageLive` / `StorageDead` 局部槽生命周期** | [build.rs:2179](../../../crates/kfrc-cfg-ir/src/build.rs#L2179) 直接丢弃为 no-op | `sroa` 无法证明循环内临时槽新初始化；`dse` 无法在 `StorageDead` 杀尾写；`isel/slots.rs` 槽着色区间偏大放大栈帧 | **Tier A**（Stage 4 / 6b） |
| **6** | **结构体内部字段借用、内联 `Unique`/`Frozen` 保留与 `ReadOnlyEscaped`** | `Iter<'a,T>`/`Chars<'a>`/`Parser<'a>`/`Box<T>` 内部引用无权限；[forward/inline.rs:236](../../../crates/kfrc-cfg-opt/src/forward/inline.rs#L236) 降级 callee 内部 `Unique`/`Frozen` 为 `SHARED_UNKNOWN`；局部 `&local` 无只读逃逸区分 | 迭代器/解析器结构体热循环字段反复重载；内联后丢失 callee `HeapAlloc` 独占域 | **Tier B**（Stage 7） |
| **7** | **真实 MIR `GlobalAlloc` 分配省略与堆优化** | [build.rs:2198](../../../crates/kfrc-cfg-ir/src/build.rs#L2198) 仅对 `Callee::Intrinsic` 降低 `__rust_alloc`/`__rust_dealloc`，真实 MIR 中为 `Callee::Function`，导致 `heap_opt` 生产几乎零命中 | 错失 Rust `GlobalAlloc` 语义许可的死分配消除、小临时堆转栈与 Perceus 原地复用 | **Tier B**（Stage 7） |

---

## 2. Tier A：极低成本、高 ROI 的 5 项闭环（Stage 4 / Stage 6b 落地）

以下 5 项与 `cfg v2` 现有 IR/中端结构 100% 契合，单项改动量在 15–120 行级别，建议在 Stage 4 中端整合完成或紧随 Stage 6 作为 **Stage 6b** 独立小 PR 逐项合入并做 Zen 4 A/B 消融：

### A1. `RecordedTypes::is_freeze(ty)` 解锁全量 `&Struct` / `&self` 的 `AliasDomain::Frozen`
- **前端提取**：在 `rustc_codegen_kfrc/src/convert/types.rs` 调用 `ty.is_freeze(tcx, typing_env)`，将 `is_freeze: bool` 记入 `RecordedTypes`（并在 `forward/inline.rs::remap_ty` 随类型拷贝）。
- **IR 消费**：[build.rs:749-765](../../../crates/kfrc-cfg-ir/src/build.rs#L749-L765) `is_guaranteed_freeze(func, pointee)` 直接查询 `func.types.is_freeze(pointee)`（保留基础类型快速路径，不再对所有 `TypeShape::Adt` 一刀切返回 `false`）。
- **收益**：所有不含 `UnsafeCell` 的 `&self`（`&SlimAVX2<3>`、`&Parser`、`&DFA`、`&Config`、`&Vec<T>`、`&String`）自动获得 `AliasDomain::Frozen`，直接解锁 `LoadElimReducer` 跨调用复用与 `licm_bce` 循环不变量加载外提。
- **Soundness 红线**：
  1. 含 `UnsafeCell`/`Cell`/`RefCell`/`Mutex`/`Atomic*` 的类型 `tcx.is_freeze == false`，必须保持 `AliasDomain::SHARED_UNKNOWN`；
  2. **必须依赖 [known-landmines.md](known-landmines.md) L22、L42 的域查询**（容器取 `access_domain`，结果取 `pointer_origin`）：从 `&*mut T` 或 `&RefStruct` 加载出来的内部指针绝不可继承外层容器的 `Frozen` 域名！

### A2. 接通已提取零消费的 `inhabited_variants`、`scalar_validity` 与引用对齐 `KnownBits`
1. **`inhabited_variants`（[oracle.rs:320](../../../crates/kfrc-body/src/oracle.rs#L320)）**：
   - 在 `BranchElimReducer` / `InstSimplifyReducer` / `lattice.rs` 中查询 `inhabited_variants(ty)`：
     - 仅有 1 个可居变体 `v`（如 `Result<T, Infallible>`、`Option<Infallible>`）：`Discriminant(x)` 直接折叠为常量 `logical_discriminant(v)`，对应 `Switch` 零开销折成 `Goto`；
     - 某 `Switch` case 对应不可居变体（`0` 个可居字段含 `!`）：直接剪除为 `Unreachable`。
2. **`scalar_validity`（[oracle.rs:550](../../../crates/kfrc-body/src/oracle.rs#L550)）**：
   - 废除 [build.rs:771-777](../../../crates/kfrc-cfg-ir/src/build.rs#L771-L777) 脆弱的字符串前缀匹配（`name.starts_with("core::ptr::non_null::NonNull<")`），统一由 `scalar_validity(ty)` 向 `Param`、`Load`（非 `MaybeUninit`/`union`）、`Field`、`VariantPayload` 喂入 `NonNull`、`UnsignedRange`（`bool: 0..=1`、`char: 0..=0x10FFFF`、枚举有效 tag 区间、无符号 `NonZeroU*`）；
   - **Soundness 红线（对齐 [known-landmines.md](known-landmines.md) L19）**：对底层为**有符号**窄整数的 `NonZeroI8`/`NonZeroI16`/`NonZeroI32` 或负值 `#[repr(i8)]` 枚举，因其在 64-bit GPR 中以符号扩展存放，**只发 `NonNull` 绝不发 `UnsignedRange { max: u32::MAX }`**！
3. **指针与布局对齐低位零 `KnownBits`**：
   - 对 `&T`/`&mut T`/`Box<T>`/`SlotAddr(slot)`（排除 `#[repr(packed)]` 字段与未证明裸指针），将 `align_of::<T>()`（`>= 2` 且为 2 的幂）喂入 `FactLattice::KnownBits { known_zero |= align - 1 }`；
   - 直接折叠 Rust 标准库热路径中大量的对齐检查 `(ptr as usize) & (align - 1) == 0`、`align_offset` 与 SIMD 前导标量剥离判定。

### A3. `SliceLen` 注入 Rust 切片长度上界 `0..=isize::MAX / elem_size`（严格排除 ZST 切片！）
- **改动**：在 [lattice.rs:544-575](../../../crates/kfrc-cfg-opt/src/lattice.rs#L544-L575) `Opcode::SliceLen` 的回退路径（非常量静态数组时），仅当切片元素大小已确定且 **`elem_size > 0`**（非 ZST）时，产出 `LatticeVal::range(0, (i64::MAX as u64) / u64::from(elem_size))`；对 ZST 切片（`elem_size == 0`，如 `&[()]`，合法长度可达 `usize::MAX`！）或未知元素大小保持 `LatticeVal::Bottom`。
- **收益**：在 `i < slice.len()` 支配下，直接证明 `i + 1` 永不无符号溢出、`i * elem_size` 永不溢出，消除循环步进溢出检查与切片重切 BCE。

### A4. `BinaryOp::Offset`（`inbounds`）与 `Unchecked` 算术（`nuw`/`nsw`/`exact`）推导
1. **`BinaryOp::Offset`（Rust `ptr::add` / `ptr::sub` `inbounds` 契约）**：
   - 非空基址经 `Offset` 后仍保持 **`NonNull`**（喂入 `lattice.rs` 与 `PathFacts`）；
   - 指针序与相等消去使用实际字节位移。在同一基址且已证明 inbounds、不回绕时，正的字节位移才给出严格递增。对元素下标 `a`、`b`，仅当共同步长已知且非零、缩放不溢出时，才可把 `Offset(p, a) == Offset(p, b)` 化为 `a == b`。ZST 步长为零，`p.add(1) == p.add(2)`；未知布局不能假定步长。
2. **`AddUnchecked` / `SubUnchecked` / `MulUnchecked` / `ShlUnchecked` / `ShrUnchecked` / `DivExact`**：
   - 在 `lattice.rs` 利用无溢出契约推导更紧区间（例如无符号 `AddUnchecked(x, c)` 保证 `result >= c` 且不回绕，`SubUnchecked(x, c)` 保证 `x >= c` 且 `result <= type_max - c`，`ShlUnchecked`/`ShrUnchecked` 保证移位量 `< bits`）；
   - 在 `InstSimplifyReducer` 消除被 `AddUnchecked` 支配的冗余溢出检查与 `ShlUnchecked` 冗余移位掩码；
   - **Soundness 红线（防引入投机 UB）**：移到原本未必执行的位置前，须证明操作在新位置也合法，或有保留原执行路径结果的、总有定义的替代操作；否则留在原块。移除 `inbounds` 后不能继续沿用它的指针序 facts。`DivExact` 尤其不能仅去掉 `exact` 就外提：除数为零的未执行路径仍须受保护。

### A5. 保留 `StorageLive` / `StorageDead` 局部槽位生命周期
- **表示**：不再在 [build.rs:2179](../../../crates/kfrc-cfg-ir/src/build.rs#L2179) 丢弃 MIR `StorageLive`/`StorageDead`，而是在 `SirFunction` 引入轻量无值操作码 `Opcode::StorageLive(slot)` / `Opcode::StorageDead(slot)`（0 寄存器开销、不产生运行期指令；在 `MachineLoweringPhase` 擦除前将每个未逃逸槽的存活基本块/区间摘要导出给后端 `isel/slots.rs`）。
- **三大消费点**：
  1. **`sroa.rs`**：循环体内先出现 `StorageLive(s)` 再写入的临时槽，证明跨回边不携带旧值，直接解锁被 `!live_in_hits_loop_header` 卡住的循环临时槽提升；
  2. **`reducers/dse.rs`**：`straight_line_overwrite_dse` 遇到 `StorageDead(s)` 时，立即将该槽上全部尚未读取的待决写判死并删除（消除块尾/退出前冗余清零与结构体销毁写）；
  3. **`isel/slots.rs` `assign_colored_slot_offsets`**：对未逃逸槽使用精确 `[StorageLive, StorageDead]` 活跃区间做图着色，大幅压减 `regex_automata` 等巨型状态机的栈帧大小与缓存足迹。
- **Soundness 红线**：若某槽存在非配对 `StorageLive`/`StorageDead`（如生成器/跨块异常流）或指向该槽的指针已逃逸，自动保守回退到整函数活跃区间，绝不复用可能仍被外部指针引用的栈槽。

---

## 3. Tier B：深度 Rust 语义演进（Stage 7 / Phase 2，独立按项验收）

在 `cfg v2`（Stage 0–6）+ Tier A 稳定后，利用已经干净的 `AnalysisCache`、`ProgramGraph` 与 `verify_sir` 推进两项更高阶的 Rust 专属语义能力：

### B1. 结构体/迭代器内部字段借用权限、内联 `AliasDomain` 保留与 `ReadOnlyEscaped`
1. **结构体内部字段权限元数据（`RecordedTypes::field_permissions`）**：
   - 在 `rustc_codegen_kfrc` 为聚合字段提取受控借用权限：
     - `&'a T`（`T: Freeze`）字段 → `FieldPerm::Frozen`；
     - `&'a mut T`（`T: Unpin`）字段与标准 `alloc::boxed::Box<T, Global>`（`T: Unpin`）→ `FieldPerm::Unique`；
   - 在 `build.rs` 对 `Field` / `FieldAddr` 解引用 `Iter<'a, T>`、`Chars<'a>`、`Parser<'a>`、`Box<T>` 字段时，赋予受作用域约束的 `Frozen`/`Unique` 域名（而非一律 `SHARED_UNKNOWN`），消除 `semver`/`httparse`/迭代器热循环中对 `&self.buf`、`&self.table` 的重复内存加载；
   - **Soundness 红线**：对 `!Unpin`（如 `Pin<Box<Future>>`）、自定义分配器 `Box<T, MyAlloc>`、含 `UnsafeCell` 字段以及经 `union`/`raw pointer` 构造的聚合一律回退 `SHARED_UNKNOWN`。
2. **内联保留 callee 内部 `Unique`/`Frozen` 域名**：
   - 改造 [forward/inline.rs:236](../../../crates/kfrc-cfg-opt/src/forward/inline.rs#L236)：内联实参先按 L42 查询其指针来源。当 callee 内部产生 `HeapAlloc` 等独立 `Unique` 域名且 caller `Unique` 编号仍有余量（`< MAX_TRACKED_UNIQUES`）时，为其在 caller 分配新的独立 `Unique` ID，而非直接降级为 `SHARED_UNKNOWN`；
   - 对跨内联边界映射的 `Frozen` 域名，严格将其只读有效性限定在**内联体的 entry-exit 支配区间**内（退出内联点后自动失效，绝不允许在调用者后续通过原 `&mut` 写入之后错误复用内联期间的 `Frozen` 缓存！）。
3. **区分局部槽的 `ReadOnlyEscaped` 与写逃逸**：
   - 扩展 `EscapeState` 区分 `mut_escaped`（可变指针逃逸）与 `ro_escaped`（仅通过 `T: Freeze` 的不可变 `&local` 传给非写/只读参数或放进只读结构体）；
   - `ro_escaped` 局部槽在只读区间内不允许做 DSE 删写，但**允许 `LoadElimReducer` 跨只读调用转发以及 `licm_bce` 外提加载**，解封大量把 `&local_config` 传给小 helper 的 Rust 代码。

### B2. 激活真实 Rust MIR 的 `GlobalAlloc` 堆语义（让 `heap_opt` 真正命中生产代码）
- **现状修通**：[build.rs:2198](../../../crates/kfrc-cfg-ir/src/build.rs#L2198) 当前仅拦截 `Callee::Intrinsic`，导致真实 Rust 1.94.1 MIR 中的 `Callee::Function` 调用（`alloc::alloc::__rust_alloc`、`__rust_alloc_zeroed`、`__rust_dealloc`）完全绕过了 `Opcode::HeapAlloc` / `HeapFree`。
- **完整闭环**：
  1. 由 rustc 的分配器身份辨认原入口。`__rust_alloc(size, align)` 和 `__rust_alloc_zeroed(size, align)` 都允许返回空；后者成功时整块为零，降低回调用时也须选择原符号。`Unique` 仅描述成功结果的来源。建图和 lattice 不得无条件写入 `NonNull`；只在成功边或已证明不失败的 API 上建立该 fact。`__rust_dealloc(ptr, size, align)` 保留三个参数。若 IR 或 heap 优化尚不能保留失败和初始化契约，保留普通调用（[L46](known-landmines.md#type-contracts)）。
  2. 依托 Rust `GlobalAlloc` 规范（“分配是否发生不属于程序可观察行为”，即使自定义 `#[global_allocator]` 也允许省略/合并），结合 Stage 3 已修复 soundness 的 `loops/heap_opt.rs`（`heap2stack` 派生指针追踪修复 + `heapfwd` 跨块别名修复 + Perceus `old_size == new_size && old_align == new_align` 精确匹配，复用作 zeroed 分配时还须重新清零），在满足上述契约的路径上执行非逃逸临时 `Box`/`Vec` 堆转栈、死配对 `alloc+dealloc` 消除与循环内 Perceus 原地复用；
  3. 仅对编译期常量小尺寸（如 `<= 256B`、`align <= 64`）且经流敏感逃逸分析确认**零逃逸、非循环无界累积**的分配执行堆转栈，杜绝栈溢出风险。

---

## 4. 验收门禁与必测 Soundness 负例

每项语义增强必须通过以下负例（全部要求与 Miri / LLVM 行为一致）及 Zen 4 消融实测：

| 语义项 | 必过负例（防止误优化） | 预期收益验证热点 |
| :--- | :--- | :--- |
| **A1 `is_freeze`** | `&Cell<u64>` / `&RefCell<T>` / `&AtomicU64` / `&*mut u64`（容器内裸指针）修改后必须读到新值，绝不复旧 | `regex_automata`、`semver`、`httparse` `&self` 字段加载数下降 |
| **A2 `validity`/`align`** | 有符号 `NonZeroI32(-1)` `transmute::<_, u32>` 不跳过 `Mov32`；`#[repr(packed)]` 字段不注入对齐低位零；`MaybeUninit<bool>` 不注入 `0..=1` | `semver`/`httparse` `Switch`/对齐/`char` 检查指令减少 |
| **A3 `SliceLen`** | ZST 切片 `&[(); usize::MAX]`（`elem_size == 0` 必须保持 `Bottom`，绝不截断为 `isize::MAX`！） | 切片遍历循环溢出与重切 BCE 消除率提升 |
| **A4 `Offset`/`Unchecked`** | ZST 的 `p.add(1)` 与 `p.add(2)` 相等；0 次迭代循环中的 `AddUnchecked`/`Offset` 不可因外提引入 UB | `httparse` / `semver` / `slice::Iter` 热循环指令数下降 |
| **A5 `StorageLive`/`Dead`** | 槽指针逃逸后离开 `StorageDead` 范围前仍被间接访问时不提前复用槽位；跨分支非配对 `StorageLive` 保守回退 | `regex_automata::hybrid::find_fwd_imp` 栈帧字节数与死槽写下降 |
| **B1 字段权限 & 内联域** | `Pin<Box<T>>`（`!Unpin`）与自定义 `Box<T, MyAlloc>` 不标 `Unique`；内联函数返回后调用者再写原 `&mut`，绝不越过退出点复用内联内 `Frozen` 缓存 | `semver::Parser<'a>`、`unicode-segmentation` 热循环重复 load 消除 |
| **B2 `GlobalAlloc`** | 对确实保留的调用，注入返回空的 allocator，检查失败分支且不解引用；成功的 `alloc_zeroed` 逐字节为零（含复用旧脏块）；另拒绝派生指针逃逸和对齐不匹配的复用 | 临时 `Box`/短生命周期小 `Vec` 堆分配消除 |
