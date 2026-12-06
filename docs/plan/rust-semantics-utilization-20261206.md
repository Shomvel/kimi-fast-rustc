# 增强 Rust 语义利用的系统性计划（Phase 2 / RSU-1–RSU-7）

日期：2026-12-06。源码证据固定在 `main` `bef1255`（PR #22 合入之后、Cranelift 机器层现役状态）；文中 `path:line` 均指该提交。本文承接历史 [RS1–RS7 计划（PR #6，基于 `37cea66`）](https://github.com/Shomvel/kimi-fast-rustc/pull/6) 与 [语义要求、事实与放置约束](../design/ir/requirements-and-facts.md)，在当前生产管线（`rustc MIR → kfrc-body → kfrc-son (R/S/L) → kfrc-cranelift`）上系统盘点**尚未兑现的 Rust 语义红利**，给出分阶段实施方案、正确性红线与验收口径。

> 本文是静态管线审计与架构计划，不回写历史回执，也不预估具体加速倍数；每项工作包均要求在独立 PR 中提供真实 x86_64 执行、Miri SB/TB 负例回归与逐 workload 的 `instructions:u` / `cycles:u` / wall / `.text` 消融证据。

---

## 1. 背景与现状诊断（`bef1255`）

kfrc 相比直接把 MIR 降级为低级机器 IR 的编译器，已经通过 **S（Specialized）层语义图**保留了多项高价值 Rust 语义：

- **已落地的能力**：
  - 整数 intrinsic 节点与算术契约标志（`BitCount`、`ByteSwap`、`BitReverse`、`FunnelShift`、`SaturatingAdd/Sub`、`ArithmeticFlags::{NUW,NSW,EXACT,DISJOINT,AMOUNT_IN_RANGE}`）；
  - 逻辑聚合/枚举/宽指针表示与优化（`Field`、`MakeVariant`、`VariantSwitch`、`VariantWitness`、`WidePtr`、`inhabited_variants`、`aggregate`、`thread_variants`、拥有型/数组整体传输、Cranelift `promote.rs` 车道提升）；
  - 顶层参数的借用权限提取（[permissions.rs](../../crates/rustc_codegen_kfrc/src/permissions.rs#L1-L10)：`&T` where `T: Freeze` → `ArgPermission::Frozen`，`&mut T` where `T: Unpin` → `ArgPermission::Unique`），并在 [forward.rs](../../crates/kfrc-son/src/transforms/memory/forward.rs) 跨调用复用与 `argument_promotion` 中消费；
  - 基础标量范围、位知识、精化与最近合入的 `char` 区间/密集 bitmask 折叠（PR #22）。

- **系统性诊断结论**：当前实现只兑现了三级 SoN 架构在 Rust 语义上的约 **30%–40%** 潜力，主要存在五类结构性断层：
  1. **别名分析尚未真正接入 Rust 借用系统**：`ArgPermission::Unique` 未用于互不别名（noalias）推导，`MemoryLocations::separate_allocations` 只识别不同 `LocalSlot`，局部不可变借用一旦进入结构体/Phi 就被标成写逃逸；
  2. **`ScalarValidity`“防御性弃权”多于“正向推导”**：约十个核心标量/控制流 pass 见到 `scalar_validity(ty).is_some()` 即直接跳过；类型化 `Load` 不进入 `RangeFacts::typed()`；对齐、非空、有效范围、切片长度上界均未喂给 `KnownBits`；
  3. **结构体/容器内部权限缺失 + 缺乏基于只读/独占权限的 Load LICM**：热循环常见的 `Iter<'a, T>`、`Chars<'a>`、`Parser<'a>`、`Box<T>` 统一为 `ArgPermission::None`，且 PRE 仅处理无 flag 纯标量算术，不提升循环不变量加载；
  4. **前置条件与冷路径契约未闭环**：`Assume(false)` 尚未直接折叠为 `Unreachable`，Layout 最终清理尚未折叠直达 `Unreachable` 的分支，跨 crate 的 `!`（`Never` / `noreturn`）与 `#[cold]` 未从 `rustc` 透传到 `FunctionAttrs` 与 Cranelift `cold_blocks()`；
  5. **S → L → Cranelift 信息断层与多态 R 层未启用**：访问对齐未透传给 Cranelift `MemFlags`，L 层清理拿不到 S 层有效域/非空事实，定义级多态 R 层优化在 `pipeline.rs` 尚未启用。

---

## 2. 全景矩阵：Rust 语义事实的“提取 × 消费”现状

| Rust 语义/类型事实 | `rustc` 提取现状（`bef1255`） | S 层消费现状 | L / Cranelift 消费现状 | 目标归属 |
|---|---|---|---|---|
| 顶层 `&T` (`T: Freeze`) | `permissions.rs` → `ArgPermission::Frozen` | `forward.rs` 跨调用复用、`argument_promotion` | 降级后丢失 | **RSU-2 / RSU-5** |
| 顶层 `&mut T` (`T: Unpin`) | `permissions.rs` → `ArgPermission::Unique` | 仅 `memory_locations.rs:225` `dereferenceable` 与 `argument_promotion` | 降级后丢失 | **RSU-2 / RSU-5** |
| `Box<T>` / `NonNull<T>` / 聚合体内 `&T`/`&mut T` | **未提取**（统一 `ArgPermission::None`） | 无 | 无 | **RSU-4** |
| 局部不可变借用（`&T` + `Freeze`） | 仅记录 `Mutability::Not` | `memory.rs:59-99` 打包进聚合/Phi 即标 `escaped` | 保守退回栈槽 | **RSU-2** |
| 不可变 `static`（无 `UnsafeCell`） | `constants.rs` 仅区分只读段 | `separate_allocations` 未与局部槽/其他 static 区分；`forward` 未按只读跨写复用 | 仅 `static_loads` 常量折叠部分静态表 | **RSU-2 / RSU-5** |
| `ScalarValidity`（`bool`/`char`/`NonZero`/enum tag） | `convert/types.rs:82-87` 已记录 `ScalarValidRange` | `ranges.rs` 仅用于参数/调用/transmute 单区间；~10 个 pass 见到即跳过；wrap-around 退化为全范围 | 仅零星 `known_bits` | **RSU-3** |
| 类型化 `Load` 的值有效性（非 `MaybeUninit`/union） | 已有类型与 `maybe_uninit` 标记 | `ranges.rs:152-158` `typed()` 未覆盖 `Load`/`LoadValue` | 无 | **RSU-3** |
| 引用非空 & 对齐（`align_of::<T>()`） | `SizeAlign.align` 已记录 | **未注入 `KnownBits` / `RangeFacts`** | `export/memory.rs:22-24` 只设 `notrap`，**未设 `aligned`** | **RSU-3 / RSU-6** |
| 切片/字符串不变式（`len * sizeof(T) <= isize::MAX`） | 仅 `TypeShape::{Slice,Str}` | `dereferenceable = None`；长度上界未入 `RangeFacts`/`KnownBits` | 无 | **RSU-3 / RSU-5** |
| `Assume` / `ub_checks` / `Unreachable` | `statements.rs:32` / `intrinsics.rs:127` 已建 `Assume` | `refinement.rs:165` 消费部分谓词；`Assume(false)` 未剪枝 | `cleanup.rs` 未折叠单侧直达 `Unreachable` 的 `If` | **RSU-1** |
| 跨 crate `!` (`Never`) / `#[cold]` / 分配器属性 | **未透传** | `function_attrs.rs:96` 外部调用全标 `Unknown`、`noreturn=false` | `export.rs:236-262` 仅把直达 `Unreachable` 块标冷 | **RSU-1 / RSU-6** |
| 已知具体类型的 `dyn Trait` / vtable 常量槽 | `trait_object.rs` 已展开 vtable 槽读 | 仅做常量地址，缺少内联后的常量 vtable 去虚化闭环 | 无 | **RSU-6** |
| 定义级多态 R 层（泛型预优化） | 已有 `DefinitionCx` 构建器 | `pipeline.rs:5-6` 尚未接入优化管线 | 无 | **RSU-7** |
| 宽类型语义（`u128`/`i128`、`f32`/`f64`、SIMD） | 类型形状已建，语义层按子集拒绝 | 多数分析/改写硬编码 `width <= 64` | Cranelift 导出待同步扩展 | **RSU-7** |

---

## 3. 共同正确性约束（必须前置冻结）

所有工作包必须遵守 [requirements-and-facts.md](../design/ir/requirements-and-facts.md) 与 [constraints-and-effects.md](../design/ir/constraints-and-effects.md) 的语义分离原则，杜绝“为了提速而偷换 UB 假设”：

1. **区分“名义类型有效性”与“原始内存字节”**：
   - `MaybeUninit<T>`、union、裸指针强转读（`transmute` / `read_unaligned` 到整数后再转）或尚未证明可达路径上的值，**禁止**套用 `T` 的 `ScalarValidity` 或非空/对齐假设；
   - 只有在确定执行且经过 Rust 类型化读/参/返边界的值，才允许建立有作用域的类型有效性事实。
2. **区分“引用非空”与“可解引用/不别名”**：
   - `p != 0` 与 `p % align == 0` 属于**值事实**（可进 `KnownBits`），但不证明内存存活或可访问；
   - `Frozen`/`Unique` 属于**带作用域的借用权限**，不得越过其函数/内联 protector 作用域，且必须兼容 Stacked Borrows 与 Tree Borrows（Miri SB/TB 双模式无告警）。
3. **保留原始位置约束，不凭空上提有 UB 前提的操作**：
   - `Assume`、`RequireDefined`、带 `nuw`/`nsw`/`exact` 的运算、有陷入可能的 `Load`/`Div`，上提时必须证明目标位置同样必然执行或清除/弱化不成立的标志。
4. **与 rustc 对齐的自动守卫（Guard）**：
   - 凡从 `rustc` 类型推导出权限/属性（如 `Frozen`/`Unique`/`Box`/切片/只读 static/`noreturn`/`cold`），在优化模式下继续保留类似 `permissions.rs:83` 的 `guard(...)` 核验，与 `rustc` 自身 `FnAbi`/`ArgAttributes` 交叉校验，任何不一致直接显式报错而非静默生效。

---

## 4. 工作包详述（RSU-1 – RSU-7）

### RSU-1：`Assume` / `Unreachable` / `Never` / `#[cold]` 契约闭环

**现状证据**：
- distributed `std`（非 MIR-0 自编译 sysroot）保留大量 `ub_checks` 前置断言，MIR 会生成 `Assume(false)` 与通向 `Unreachable` 的分支；
- [function_attrs.rs:96-140](../../crates/kfrc-son/src/analysis/function_attrs.rs#L96-L140) 对跨 crate 调用一律视作 `noreturn = false`，导致 `core::panicking::panic*`、`slice_index_*_fail` 之后残留死控制流；
- [kfrc-cranelift/src/export.rs:236-262](../../crates/kfrc-cranelift/src/export.rs#L236-L262) `cold_blocks()` 仅识别以 `Unreachable` 结尾的块，未识别调用 `#[cold]` 函数（如错误构造路径）的冷块。

**实施方案**：
1. **RSU-1.1 `Assume(false)` 剪枝**：在 S 层控制流简化（`transforms/control/simplify.rs` / `sccp.rs`）中，当 `Assume(predicate)` 的谓词在常量折叠或 `Refinement` 下恒为 `false` 时，将其后继直接改写为 `Unreachable`（延续并整合草稿 PR #17 的语义设计）。
2. **RSU-1.2 Layout 终态 `Unreachable` 分支折叠**：在 [lower_layout/cleanup.rs](../../crates/kfrc-son/src/lower_layout/cleanup.rs) 的最终清理阶段，若 `If` 的某一出口立即（无可见副作用）进入 `Unreachable`，则折叠为无条件走另一出口，消除热循环中残留的 `cmp + je ud2`（整合草稿 PR #18 的思路，确保仅在不再需要该分支提供路径精化事实之后执行）。
3. **RSU-1.3 跨 crate `CalleeHints`（`noreturn` + `cold`）**：在 `kfrc_body::Callee` / `FunctionGraph::callees` 上增加经 `rustc` 认证的只读提示：`noreturn`（当 `FnAbi.ret` 类型为 `!` / `Uninhabited` 或 `#[rustc_nounwind]`+diverging）与 `cold`（`tcx.codegen_fn_attrs(def_id).flags.contains(COLD)`）。
   - `noreturn` 接入 `transforms/control/noreturn.rs`，剪枝调用后死边；
   - `cold` 接入 `kfrc-cranelift/src/export.rs::cold_blocks()`（仅对非循环头、所有出口均经过 `cold` 调用或 `Unreachable` 的块设置 `set_cold_block`）与内联成本模型（降低冷分支内联优先级）。
4. **RSU-1.4 `Assume` 谓词反哺标量分析**：将支配当前点的 `Assume(x < c)`、`Assume(x != 0)`、`Assume((p & mask) == 0)` 等谓词接入 `RangeFacts` 与 `KnownBits` 查询。

**负例与验收**：
- 负例 `N1.1`：条件分支内才执行的 `Assume(false)` 不得剪掉外层分支；
- 负例 `N1.2`：`Result::Err` 路径调用 `#[cold]` 函数但最终正常返回，不得误删其副作用，只允许影响块冷热布局与内联权重；
- 验收：distributed std 下 `humantime/dur-parse`、`semver/parse,req` 的 `instructions:u` 与 `.text` 显著下降，所有 corpus 与上游测试 100% 一致。

---

### RSU-2：基于 Rust 借用与分配模型的别名分析强化

**现状证据**：
- [memory_locations.rs:170-180](../../crates/kfrc-son/src/analysis/memory_locations.rs#L170-L180) `separate_allocations` 仅判断 `(Some(local_a), Some(local_b)) if a != b`；
- [memory_locations.rs:150-165](../../crates/kfrc-son/src/analysis/memory_locations.rs#L150-L165) `disjoint` 完全没有消费 `ArgPermission::Unique`；
- [memory.rs:59-99](../../crates/kfrc-son/src/analysis/memory.rs#L59-L99) 只要 `LocalSlot` 的地址被打包进聚合体（如构造 `&buf[..]` 或临时迭代器）或跨过 `Phi`，即标记为完全 `escaped`，不区分只读逃逸与可写逃逸；
- 不可变 `static`（无 `UnsafeCell`）未在 `forward.rs` 中享有与 `Frozen` 等价的跨写/跨调用只读复用。

**实施方案**：
1. **RSU-2.1 补全 `separate_allocations` 的基础分配不相交规则**：
   - 未逃逸 `LocalSlot` 与任意函数参数指针、`SymbolAddress`（static）、调用返回指针互不别名；
   - 两个不同符号名的 `SymbolAddress`（非零大小静态对象）互不别名（保留同符号不同偏移走区间判断）。
2. **RSU-2.2 `ArgPermission::Unique` 别名不相交（noalias）**：
   - 在 `MemoryFacts` 中追踪指针是否**可能源自**某个参数 `i`（参数根传播，沿 `FieldAddr`/`VariantFieldAddr`/`IndexAddr`/`PointerCast`/`WidePtr.0` 及全部输入均受追踪的 `Phi`）；
   - 若指针 `a` 确知源自 `Unique` 参数 `i`，而 `b` 源自：
     - 另一参数 `j != i`（无论 `Frozen`/`Unique`/`None`）；或
     - 任意 `SymbolAddress`（全局 static）；或
     - 任意 `LocalSlot`；
     则 `disjoint(a, b) == true`；
   - 注意：从内存中加载出来的二级指针、经 `IntCast` 暴露后恢复的指针、或未知调用返回的指针**不视为与 `Unique` 必然不别名**（除非另有证明，如分配器 fresh 返回值或 `b` 自身是未逃逸局部槽），以严格遵守 Rust/LLVM `noalias` 规则。
3. **RSU-2.3 不可变 `static` 只读性**：
   - 由 `rustc_codegen_kfrc` 在符号表上标注 `immutable_static`（`!ty.is_freeze(...) == false` 且非 `static mut`）；
   - 在 `forward.rs` 中，对 `immutable_static` 的 load 享有与 `is_frozen_parameter_address` 同等的跨写、跨调用转发能力。
4. **RSU-2.4 只读逃逸（Read-Only Escape）区分**：
   - 在 `MemoryFacts` 中将 `escaped` 拆分为 `write_escaped` 与 `read_only_escaped`：若 `LocalSlot` 的地址只经由 `Mutability::Not` 引用（且 pointee 满足 `T: Freeze`）进入 `WidePtr`/`Aggregate`/`Phi` 或传给 `ArgPermission::Frozen` / `MemoryEffects::ReadOnly` 的 callee，则不标 `write_escaped`；
   - 非 `write_escaped` 的局部槽在任意未知写操作与只读调用前后，其内容不变，可继续参与 `forward.rs` 转发与部分 `dse`。

**负例与验收**：
- 负例 `N2.1`：`&Cell<u32>` / `&UnsafeCell<T>`（非 `Freeze`）绝不可标为 `Frozen` 或 `read_only_escaped`；
- 负例 `N2.2`：`&mut T` 经 `as *mut T` 再派生出的子指针与原 `&mut T` 同源，不得误判为 `disjoint`；
- 负例 `N2.3`：`static` 含 `Atomic*`/`UnsafeCell`（如 `once_cell`、`arc_swap`、`log`）不得标为 `immutable_static`；
- 验收：`base64`（`encode`/`decode`）、`bytes`、`adler2`、`percent_encoding`、`crc32fast` 等“读源写目”双缓冲热循环的 `forward` 命中率提升且 `instructions:u` 下降；全部 Miri SB/TB 用例通过。

---

### RSU-3：`ScalarValidity`、对齐与切片不变式的正向利用

**现状证据**：
- 近十处 pass 见 `graph.oracle.scalar_validity(ty).is_some()` 即保守退出：
  - `transforms/scalar/instcombine/{comparisons.rs:8, narrow.rs:18, strength.rs:12, clamped_compare.rs:21, calls.rs:28,46}`
  - `transforms/control/{switches.rs:208, byte_ladders.rs:76, diamond_values.rs:80}`
  - `transforms/memory/promotion/partitions.rs:428`
- [ranges.rs:23-37](../../crates/kfrc-son/src/analysis/ranges.rs#L23-L37) 遇到 wrap-around `ScalarValidRange` 直接返回 `full(bits)`；
- [ranges.rs:141-160](../../crates/kfrc-son/src/analysis/ranges.rs#L141-L160) `typed()` 未将类型化 `Load` / `LoadValue` 纳入信任源；
- [known_bits.rs](../../crates/kfrc-son/src/analysis/known_bits.rs) 未消费 `ScalarValidRange`、`SizeAlign.align` 或切片长度上界。

**实施方案**：
1. **RSU-3.1 解除 `scalar_validity` 一刀切弃权**：
   - 引入辅助工具 `unconstrained_int_type(oracle, bits, signed) -> TyId`：当上述 pass 重写表达式（如范围平移 `x - low <= span`、窄化、switch 归一、diamond 选择）需要产生中间标量，而原 `TyId` 带有受限 `ScalarValidity`（如 `NonZeroU8`、`char`、自定义 `#[repr(u8)]` enum tag）时，将**中间运算节点**改用无约束的基础整数 `TyId`，仅在最终仍满足原有效域的位置保留原 `TyId`（或用无约束类型完成比较后产出 `bool`），彻底释放被误杀的优化机会。
2. **RSU-3.2 扩展 `RangeFacts::typed()` 到类型化内存读取**：
   - 对非 `MaybeUninit`、非 union、且已由合法 Rust 类型化访问产生的 `Load`/`LoadValue`（排除 `Transmute`/原始字节重解释），在读结果处建立其 `ScalarValidRange`（例如从 `&[char]`、`&[bool]`、`&[NonZeroU32]`、结构体字段中读出的值）。
   - 同时保留负例守卫：经 `MaybeUninit::assume_init` 之前或 `const_repr`/raw copy 字节读不得触发。
3. **RSU-3.3 增强 `KnownBits` 的 Rust 类型种子**：
   - `ScalarValidRange`（非 wrap-around 且 `max` 有前导零）→ 注入高位必为 `0`（`zero |= !next_pow2_mask(max)`），若 `min` 与 `max` 共享公共位前缀（如 `0x80..=0xBF` UTF-8 续字节），同时注入 `one`/`zero`；
   - `&T` / `&mut T` / `Box<T>` 指针 → 注入低 `align_of::<T>().trailing_zeros()` 位必为 `0`（例如 `&u64` / `&str` 对齐或结构体指针低 2–3 位为 0），同时记录非空事实 `!= 0`；
   - `&[T]` / `&str` 的 `WidePtr` 长度字段（field 1）→ 注入 `len <= isize::MAX / max(1, size_of::<T>())`，在 `KnownBits` 中即高位必为 `0`（例如 `u64` 切片长度高 4 位必为 0，直接证明 `len * 8` 无符号溢出且 `len as isize >= 0`！）。
4. **RSU-3.4 支持排除型（wrap-around / niche）有效范围**：
   - 在 `ValueRange` 旁增加 `excluded_point: Option<u64>` 或双区间表示（覆盖 `NonZero*` 的 `!= 0` 及单个 niche 排除，如 `char` 排除 `0xD800..=0xDFFF`），用于直接折叠 `x == 0`、`x != 0` 和 `char` 代理区冗余检查。

**负例与验收**：
- 负例 `N3.1`：带有 `ScalarValidity` 的新类型做 `x - low` 时，中间结果类型必须是无约束 `u8/u32/u64`，verifier 检查不产生越界名义类型常量；
- 负例 `N3.2`：`#[repr(packed)]` 结构体字段地址不享有自然对齐尾零；
- 负例 `N3.3`：零大小元素切片 `&[()]` 长度可达 `usize::MAX`（不同于 `size_of::<T>() > 0` 时 `len <= isize::MAX / size_of::<T>()`），必须显式排除 ZST！
- 验收：`unicode-segmentation`、`semver`、`glob`、`regex-syntax` 等字符/枚举密集 crate 的比较、掩码与边界检查指令数下降。

---

### RSU-4：聚合体字段级权限、`Box<T>` 与内联借用作用域保留

**现状证据**：
- [permissions.rs:6-10, 151-160](../../crates/rustc_codegen_kfrc/src/permissions.rs#L151-L160) 只为顶层 `Direct`/`Pair` 的 `&T`/`&mut T` 赋权，`Box<T>`、切片包装体、`struct Parser<'a> { bytes: &'a [u8], pos: usize }`、`core::slice::Iter<'a, T>` 全部丢失权限；
- 函数内联（`transforms/ipo/splice.rs`）展开被调函数时，如果直接擦除被调函数的 `ArgPermission`，原本在独立函数里成立的 `Frozen`/`Unique` 反而会因内联而退化！

**实施方案**：
1. **RSU-4.1 `Box<T>` 权限提取**：
   - 识别标准库 `Box<T, Global>`（通过 `tcx.lang_items().owned_box()` + 全局默认分配器核验，仅当 `T: Unpin` 时标为 `Unique`；含 `dereferenceable` 与非空/对齐事实），并在优化模式下与 `rustc` 的 `ArgAttributes`（`noalias` + `nonnull` + `dereferenceable`）交叉校验。
2. **RSU-4.2 浅层聚合体 / 宽指针字段权限（`FieldPermissions`）**：
   - 对按值传入或 `PassMode::Pair` / `Cast` 传入的聚合体与切片（`&[T]`、`&mut [T]`、`&str`、以及一层 `struct`/`tuple` 包装的引用字段），记录 `(arg_index, field_path) -> ArgPermission`；
   - 当从参数提取 `Field(param, k)` 或 `WidePtr` data 字段时，继承对应的 `Frozen`/`Unique` 权限（仍严格受 `T: Freeze` / `T: Unpin` 与 `rustc` 守卫约束）。
3. **RSU-4.3 有界内联权限作用域（Bounded Protector Scope）**：
   - 参考 [constraints-and-effects.md](../design/ir/constraints-and-effects.md) 预留的设计，在内联带 `Frozen`/`Unique` 参数的函数时，不再彻底丢弃其权限，而是标记该权限在被内联子图（entry 到全部 inline-exit 支配区间）内有效，供调用者内联后的 `forward`/`dse`/LICM 继续使用。

**负例与验收**：
- 负例 `N4.1`：自定义 `Box<T, MyAlloc>` 或 `!Unpin`（如 `Pin<Box<Future>>`）不得错误赋 `Unique`；
- 负例 `N4.2`：内联函数返回之后，调用者再通过原 `&mut` 写入，不得越过内联退出点错误复用内联区间内的 `Frozen` 缓存；
- 验收：`semver`（`Parser<'a>`）、`unicode-segmentation`（`Graphemes<'a>`）、`glob`、`bytes` 热循环内重复字段 load 显著减少。

---

### RSU-5：基于语义权限的循环不变量加载外提（Load LICM）与边界检查消除

**现状证据**：
- [transforms/scalar/pre/expression.rs:42-70](../../crates/kfrc-son/src/transforms/scalar/pre/expression.rs#L42-L70) 目前 PRE 仅提升无 `ArithmeticFlags` 的纯标量算术，不提升 `Load`、不提升 `FieldAddr`/`IndexAddr`、不提升带 `nuw`/`nsw` 的表达式；
- 循环内对 `&self.table`、`slice.len`、`&Config` 字段的重复加载在每次迭代都反复执行内存读。

**实施方案**：
1. **RSU-5.1 语义 Load LICM**：
   - 在 `transforms/loops/` 中增加轻量有界 Load LICM（运行在 `loop_simplify` 建好唯一 preheader 之后）：
   - 满足以下全部条件即可将循环内 `Load` 外提到 preheader：
     1. 地址表达式循环不变；
     2. 循环内无可能别名的写操作（借助 **RSU-2** 的 `Frozen`、`immutable_static`、`Unique` disjoint、`read_only_escaped` 与 `FunctionAttrs::MemoryEffects::cannot_write`）；
     3. 安全可推测（**必须**满足：该 `Load` 支配循环 latch / 必然至少执行一次，**或者**其地址已被 `dereferenceable` 证明在 preheader 处可读且不越界，例如 `Frozen { dereferenceable: Some(bytes) }` 或未逃逸 `LocalSlot`）。
2. **RSU-5.2 放宽 PRE 对循环不变纯地址与安全算术的覆盖**：
   - 允许 PRE 外提 `FieldAddr`、常量步长 `IndexAddr`、`IntegerIntrinsic`（无 zero-poison 的 `ctpop`/`bswap`/`bitreverse`/`saturating_*`），以及在必达位置（或清掉可能引入 UB 的 flag 后）的 `nuw`/`nsw` 标量算术。
3. **RSU-5.3 切片/归纳变量边界检查消除**：
   - 结合 **RSU-3.3** 的 `slice.len <= isize::MAX / sizeof(T)` 与 `analysis/induction.rs` 的单调归纳变量分析，对典型 `for i in 0..slice.len()` / `while i < slice.len()` 循环中的 `i < slice.len()`、`i + 1` 溢出检查及 `i <= slice.len()` 切片重切检查直接折叠。

**负例与验收**：
- 负例 `N5.1`：循环可能执行 0 次且指针无 `dereferenceable` 证明时，绝不把 `Load` 推测外提到 preheader（避免空切片解引用段错误）；
- 负例 `N5.2`：循环体内存在可能写同一缓冲区的未知调用或非 disjoint 写时，禁止外提；
- 验收：`adler2`、`base64`、`unicode-segmentation`、`humantime`、`semver`、`memchr`/`crc32fast` 标量循环的动态指令数与循环体长度同步下降。

---

### RSU-6：打通 S → L → Cranelift 信息断层与去虚化

**现状证据**：
- [kfrc-cranelift/src/export/memory.rs:22-24](../../crates/kfrc-cranelift/src/export/memory.rs#L22-L24) 所有 load/store 统一使用 `MemFlagsData::new().with_notrap()`，完全未传递 `aligned`；
- S 层降到 L 层后，许多由类型保证的 `known_bits`、tag 值域与非空事实丢失，L 层 `cleanup.rs` 只能从局部字节运算重新猜；
- 内联后暴露出具体 `dyn Trait` vtable 常量地址时，仍有可折叠为直接调用（devirtualization）或常量 size/align 的空间。

**实施方案**：
1. **RSU-6.1 对齐信息透传到 Cranelift `MemFlags`**：
   - 在 L 层为 `Load`/`Store` 节点记录已证明的最小访问对齐（来自 `LocalSlot`/`StackSlot` 布局对齐、已验证的 `&T`/`&mut T` 对齐以及常量偏移模运算；packed 字段与未证明裸指针保持 `align = 1`）；
   - 当证明 `access_align >= access_size` 时，在 `kfrc-cranelift` 中设置 `MemFlagsData::with_aligned()`，使 Cranelift/x64 指令选择与后续合并加载受益。
2. **RSU-6.2 S → L 事实桥接**：
   - 在 `lower_layout` 降低枚举 tag 读、`bool`/`char` 读与非空指针时，将 S 层已证明的紧凑位界（`KnownBits` / 有效上界）附着到对应的 L 层结果节点（轻量旁表，不膨胀 IR 节点），供 `lower_layout/cleanup.rs` 的 `bit_conditions`、`range_tests`、`bitmask_tests` 直接消费，消除降级后新出现的冗余 `and`/零扩展/比较。
3. **RSU-6.3 常量 vtable 去虚化与元数据折叠**：
   - 当 `CallIndirect` 的函数指针来自 `Load(vtable_ptr + slot)` 且 `vtable_ptr` 已折叠为某个具体只读 vtable `SymbolAddress` 时，直接查只读静态表将其改写为直接 `Call`（随后可被 CGSCC 内联！），并将 `vtable_size`/`vtable_align` 折叠为常量。

**负例与验收**：
- 负例 `N6.1`：`#[repr(packed)]`、`read_unaligned`、`from_ne_bytes` 等非对齐访问绝不设 `aligned`；
- 负例 `N6.2`：动态来源的 `dyn Trait` vtable 指针保持间接调用，不误折叠；
- 验收：`.text` 体积与间接调用开销下降，且 1T == 8T `.o` SHA-256 保持逐字节一致。

---

### RSU-7：定义级多态 R 层预优化与宽类型语义同步

**现状证据**：
- [pipeline.rs:5-6](../../crates/kfrc-son/src/pipeline.rs#L5-L6) 明确标注定义级 R 优化尚未接入，每个泛型单态化实例均独立重跑全套 S 优化；
- `u128`/`i128`、`f32`/`f64`、SIMD 正在逐步合入语义路径，而 `ranges.rs`、`known_bits.rs`、`instcombine`、`switches.rs`、`pre` 等多处按 `width <= 64` 截断。

**实施方案**：
1. **RSU-7.1 启用定义级 R 层轻量规范化与复用**：
   - 在 `DefinitionCx` 成功产出 R 图的泛型函数上，运行一次与具体布局无关的 R 级轻量 pass（死代码、常量/已知分支、简单 `aggregate`/局部 SSA 规范化），再按单态化实例特化到 S 层，减少 `serde`、`bytes`、`regex` 等泛型密集型 crate 的编译指令数与内存占用。
2. **RSU-7.2 宽类型语义分析平滑扩展**：
   - 对 `u128`/`i128` 补齐 `instcombine` 基础常量折叠/移位掩码（使用 `u128` 原生位运算而非 `u64` 截断）；
   - 对 `f32`/`f64` 明确遵守 IEEE-754（禁止非 fast-math 下的 `x - x == 0`、`x * 0 == 0`、重结合等破坏 NaN/`-0.0` 的错误折叠），仅做精确常量折叠与 `copysign`/`fabs`/位转换规范化；
   - 对 SIMD 值保持值语义透明传输，在 S 层支持跨局部拷贝转发，避免不必要栈溢出。

---

## 5. 推进顺序与依赖关系

按 **“投入产出比（单位改动对 `instructions:u` 与运行时间的收益）× 工程风险”** 分为三批推进：

```mermaid
flowchart LR
  subgraph B1["第一批：快赢与基础底座（改动小、立竿见影）"]
    R1["RSU-1: Assume(false) / Unreachable / Never & cold"]
    R2["RSU-2: Unique 别名 / 分配不相交 / 只读 static & 逃逸"]
  end

  subgraph B2["第二批：打通已有语义信息流"]
    R3["RSU-3: 解除 ScalarValidity 弃权 + KnownBits 注入"]
    R6["RSU-6: MemFlags 对齐 + S->L 事实桥接 + 去虚化"]
  end

  subgraph B3["第三批：热循环质变与编译效率"]
    R4["RSU-4: Box / 聚合体字段权限 + 内联保护作用域"]
    R5["RSU-5: 语义 Load LICM + 切片边界检查消除"]
    R7["RSU-7: 定义级多态 R 层预优化 + 宽类型语义扩展"]
  end

  R1 --> R6
  R2 --> R4
  R2 --> R5
  R3 --> R5
  R3 --> R6
  R4 --> R5
  R6 --> R7
```

| 批次 | 工作包 | 预期主要收益维度 | 独立可交付切分 |
|---|---|---|---|
| **第一批** | RSU-1, RSU-2 | 显著砍掉 distributed std 前置检查与冗余分支；解锁双缓冲/解析器 load 转发与 DSE | RSU-1.1–1.2（独立 PR）→ RSU-1.3（独立 PR）→ RSU-2.1–2.3（独立 PR）→ RSU-2.4 |
| **第二批** | RSU-3, RSU-6 | 释放被 `scalar_validity` 误杀的约 10 处标量/控制优化；减少对齐/非空/切片溢出检查与 `.text` | RSU-3.1 → RSU-3.2–3.4 → RSU-6.1–6.2 → RSU-6.3 |
| **第三批** | RSU-4, RSU-5, RSU-7 | 吃透 Rust 迭代器/解析器结构体热循环（Load LICM + 边界检查消除）；降低泛型重 crate 编译成本 | RSU-4.1–4.2 → RSU-4.3 → RSU-5.1–5.3 → RSU-7.1–7.2 |

---

## 6. 结合 RSU 冲击编译速度 10× 的系统路线图（CT-1 – CT-6）

RSU-1–RSU-7 的主目标是释放 Rust 语义以压低运行期 `instructions:u` 与 `.text`；如果只追求“编译速度比 LLVM 快一个数量级（10×）”，需要同时按 Amdahl 定律拆清**后端 codegen 10×** 与**端到端构建 10×** 两层边界，并识别 RSU 中**直接加速编译**的杠杆与**需要防编译退化**的边界。

### 6.1 Amdahl 边界与 RSU 联动关系

1. **后端 10× vs 端到端 10× 的硬边界**：
   - 据 [goals/compile-time.md](../design/goals/compile-time.md#前端)，stock `rustc` 前端在 `release` 中占约 **25%**、在 `dev` 中占约 **50%**、在 `check` 中占约 **90%**。
   - 因此，只要仍寄生在 stock `rustc` 前端之后，**纯后端提速的端到端上限约为 release 3–4×、dev ~2×**；要实现端到端 10×，必须在达成**后端 10×** 的同时叠加跨 crate 复用/缓存与前端流水线去瓶颈。
2. **RSU 与编译速度的双向关系**：
   - **正向加速编译的 RSU 项**：
     - **RSU-1（早剪枝 + 冷热分级）**：`Assume(false)` / `Never` / `#[cold]` 在 S 层尽早裁掉死控制流与识别冷路径，是实施**冷函数低档位直通编译（C5）**的先决条件；
     - **RSU-6（S → L 语义事实桥接）**：让 L 级与机器层直接消费 S 层对齐/位界/非空事实，是**关掉 Cranelift 重复中端优化（`Optimization::Speed`）**而不显著损失热路径质量的前提；
     - **RSU-7.1（定义级多态 R 层预优化）**：与 Answer-Key 去重结合，让泛型重 crate（`serde`、`regex-syntax` 等）摆脱每实例重跑全套 S 管线的开销（C1/C2）。
   - **需设硬预算防编译退化的 RSU 项**：
     - **RSU-2 / RSU-3 / RSU-4 / RSU-5**（别名、范围/`KnownBits`、字段权限、Load LICM）默认会增加分析遍历量；必须遵守 **C3（变化驱动 worklist + 确定性燃料上限）**，且**只在可达、非冷函数上执行**，避免为冷路径付出超线性编译代价。

### 6.2 六项编译提速工作包（CT-1 – CT-6）

| 编号 | 工作包 | 针对的当前瓶颈（`bef1255` 证据） | 与 RSU / C1–C6 的联动 |
|---|---|---|---|
| **CT-1** | **消除“双中端”与重复验证/分析重建** | [kfrc-cranelift/src/machine.rs:22-28](../../crates/kfrc-cranelift/src/machine.rs#L22-L28) 默认开启 `Optimization::Speed`（在 `kfrc-son` S+L 完整优化之后再跑一遍 Cranelift egraph GVN/LICM/RLE）；[pipeline.rs:223-308](../../crates/kfrc-son/src/pipeline.rs#L223-L308) 单函数执行两次 `optimize_graph` 与四次 `verify_pipeline_step`；[lower_layout.rs:215-260](../../crates/kfrc-son/src/lower_layout.rs#L215-L260) 中 `lane_promotion` / `cleanup` / `whole_pack` / `thread_variants` / `peel` / `byte_ladders` / `switches` 多次重建 `Uses`/`ControlFlow`。 | 借 **RSU-1 + RSU-6** 补齐 L 级局部简化后，对无循环/冷函数先切 Cranelift `Optimization::None`（仅 ISel + regalloc），并评估全局 `None` 消融；release 路径关闭中间 `verify_pipeline_step`（保留 debug/测试门禁），融合 L 级只读索引缓存。 |
| **CT-2** | **按需懒优化 + 冷函数快通道** | [rustc_codegen_kfrc/src/lib.rs:150,194,259](../../crates/rustc_codegen_kfrc/src/lib.rs#L150) 在 CGSCC 内联与可达性裁剪（[lib.rs:295,316](../../crates/rustc_codegen_kfrc/src/lib.rs#L295)）之前，即对全 crate 所有 mono item 跑完重型 `prepare_graph`（完整 S 管线），大量随后被内联消失的薄包装与不可达/冷函数白白消耗 CPU。 | 联动 **RSU-1.3（`#[cold]` / `Never`）** 与 **C5 / C6**：提取阶段只建未优化 S 图与廉价摘要；可达性筛选后仅对存活且非冷的函数跑完整 S/L 优化；`#[cold]`、panic/fmt/`Display`/`Debug` 路径跳过循环展开/PRE/peel 与 Cranelift egraph，走极简快通道。 |
| **CT-3** | **多态 R 层预优化 + Answer-Key 去重 + 跨 crate 缓存** | [convert/definition.rs:36-59](../../crates/rustc_codegen_kfrc/src/convert/definition.rs#L36-L59) 将带 cleanup 块 / `spread_arg` 等泛型体全部退回单态化路径，且 [pipeline.rs:5-6](../../crates/kfrc-son/src/pipeline.rs#L5-L6) 尚未启用 R 层预优化；跨 crate / 跨 CGU 的重复泛型实例无 build 级内容寻址缓存。 | 直接扩展 **RSU-7.1** 并兑现 **C1 / C2**：放宽 R 层准入并每定义只优化一次；按 Answer Key（相同布局/ABI/drop/vtable 答案的不同 `T`）合并实例，减少 44%–98% 重复生成；建立 build 级内容寻址缓存消除 `LocalCopy` 与 ThinLTO 风格重复编译。 |
| **CT-4** | **Dev/Debug 档 TPDE 式单遍后端（`kfrc-x86`）** | 当前 `-O0`/dev 仍完整经过 SoN + Cranelift 管线（regalloc2 与多层 IR 转换开销远高于单遍直出）。 | 落实 [goals/compile-time.md](../design/goals/compile-time.md#构建模式)：`-O0`/dev 构建直接从 `kfrc-body` 经 `kfrc-x86` 单遍指令选择 + 极简线性寄存器分配直接编码，跳过 S 级优化与 Cranelift（对标 TPDE 比 LLVM `-O0` 后端快 8–26× 的结构上限）。 |
| **CT-5** | **Release 档轻量原生 x86_64 后端替代 Cranelift** | 大函数（如 `regex-syntax`）后端耗时集中在 Cranelift IR 翻译、egraph 与 regalloc2 回溯分配。 | 在 **RSU-1–RSU-6 + CT-1/CT-2** 把高价值语义优化、SSA 精简与冷热分离沉淀到 `kfrc-son` 后，用面向 x86_64 定制的 `kfrc-x86`（单遍 ISel + 快速线性扫描/轻量着色分配）替代 Cranelift，支撑 release 后端本身向 10× 逼近。 |
| **CT-6** | **突破 `rustc` 前端天花板（端到端 10×）** | 仅换后端无法绕过 stock `rustc` 的串行 MIR 优化（占 release 前端 15–22%）、重复 metadata 解码与单线程 typeck。 | 兑现 **C4** 与 [goals/compile-time.md](../design/goals/compile-time.md#前端)：保持 `-Zmir-opt-level=0`、接口（`rmeta`）早于函数体优化发布、metadata 惰性/跨构建共享解码、crate 内按 typeck root 并行，配合 `mold`/`lld` 链接消除末段串行瓶颈。 |

### 6.3 推荐推进顺序与编译速度消融诊断

```mermaid
flowchart LR
  P0["Step 0: KFRC_PHASE_TIMINGS 热点剖析<br/>(extract / prep / cgscc / attrs / emit)"]
  CT1["CT-1: 停双中端 + 关 release 中间 verify<br/>+ L 级索引共享"]
  CT2["CT-2: 懒优化 + RSU-1.3 冷函数快通道"]
  CT3["CT-3: RSU-7.1 R 层预优化<br/>+ Answer-Key 去重 + 跨 crate 缓存"]
  CT4["CT-4: Dev 档 kfrc-x86 单遍后端"]
  CT5["CT-5: Release 档 kfrc-x86 替代 Cranelift"]
  CT6["CT-6: C4 接口先行 + 并行前端 + 快速链接"]

  P0 --> CT1 --> CT2 --> CT3
  CT1 --> CT5
  CT2 --> CT5
  P0 --> CT4
  CT3 --> CT6
  CT5 --> CT6
```

- **先测后改（Step 0）**：任何编译提速改动落地前，先在 `regex-syntax`、`semver`、`serde_json` 等大/中型 crate 上开启 `KFRC_PHASE_TIMINGS=1` 与 PMU `instructions:u` 采集五段（`extract / prep / cgscc / attrs / emit`）占比，区分瓶颈在 `kfrc-son`、Cranelift 还是 `rustc` 前端。
- **快赢组合（CT-1 + CT-2）**：无需替换机器层即可直接在现役管线落地，优先把 `regex-syntax` 的 `compile_wall` / `compile_insn` 拉到显著低于 LLVM，同时验证热路径运行期 `instructions:u` 不退化。
- **数量级跃迁（CT-3 + CT-4/CT-5 + CT-6）**：用多态去重/缓存（削减编译工作总量）+ 原生单遍/轻量 `kfrc-x86`（削减单函数机器层成本）+ 前端并行与接口先行（突破 Amdahl 下界）三路叠加，系统逼近后端与端到端 10× 目标。

---

## 7. 验收标准与消融协议

遵循 [docs/plan/README.md](README.md#验收) 的统一口径，每个工作包的落地 PR 必须满足：

1. **正确性门禁**：
   - `cargo test --workspace -- --test-threads=1` 与 `crates/rustc_codegen_kfrc` 单元测试全部通过；
   - 新增对应的**负例测试（N 系列）**与**正例测试（P 系列）**，涉及别名/借用/有效性的测试须通过 Miri Stacked Borrows 与 Tree Borrows 双模式检验；
   - 真实 x86_64 Linux 上链接并执行全部校验驱动（4+ 经典 parity crate：`semver`、`base64`、`unicode-segmentation`、`humantime`，以及扩展生态 crate：`bytes`、`adler2`、`glob`、`percent_encoding`、`itoa`、`ryu`、`shlex`、`crc32fast`、`memchr` 等），corpus 输出与 checksum 100% 逐字节一致；
   - `KFRC_CODEGEN_THREADS=1` 与 `8` 产出的全部 `.o` SHA-256 逐字节一致。
2. **性能消融门禁（真实 x86_64 硬件 PMU）**：
   - 每个 PR 须在同机、同配置下对 `before` vs `after` vs `LLVM` 进行交错采样，逐 workload 报告：
     - 运行期 `instructions:u`（主指标）、`cycles:u`、wall 时间；
     - 目标码 `.text` 字节数；
     - 编译期 `instructions:u` 与 8T wall 时间（防止为微弱运行收益引入超线性编译退化）。
   - 不以单一均值掩盖单项退化；若某 pass 造成编译开销或特定 workload 明显退化，必须补充有界预算或精准触发条件后再合入。
