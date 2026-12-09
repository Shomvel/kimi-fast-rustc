# `cfg v2` 双层 IR 与一等 SSA SIMD 规范

本文档细化 `cfg v2` 的两大 IR 支柱：
1. **概念 1**：彻底分离不可变 `Value` 与可变 `Place`，将 `Vec128 / Vec256 / Vec512` 升格为一等 SSA 值并复用 `Load`/`Store`；
2. **概念 3**：编译期强制隔离 `SirFunction`（L1 语义层）与 `LirFunction`（L2 机器 SSA 层），收口全部遗留高阶操作码与 32B/64B 宽向量中端假设。

---

## 1. 一等 SSA `Vec128 / Vec256 / Vec512` 设计

### 1.1 `kfrc-body` 类型表示：避免 `TypeTable` Interning 碰撞

**审计发现（P0）**：[kfrc-body/src/types.rs](../../../crates/kfrc-body/src/types.rs#L101-L123) 的 `TypeTable` 按 `TypeShape` 值精确 intern `TyId`。如果引入仅带位宽的 `TypeShape::Simd { bits: u16 }`，`__m256i`、`i8x32`、`u8x32`、`f32x8`、`f64x4` 及用户 `#[repr(simd)]` 结构体都会折叠成同一个 `TyId`，导致 `RecordedTypes::vectors` 与 `AggregateLayout` 互相覆盖！

**正确设计（解决 Interning 碰撞 + 兼顾 `transmute` SROA）**：
```rust
// crates/kfrc-body/src/types.rs
pub enum TypeShape {
    // ... 既有变体 ...
    /// 结构化 SIMD 类型：携带元素类型、lane 数与可选 nominal 身份。
    /// - 标准/内部合成 SIMD（如 `autovec`/`slp`）`nominal = None`；
    /// - Rust `#[repr(simd)]` ADT（如 `__m256i` vs 用户自定义 `#[repr(simd)] struct MyVec(...)`）
    ///   携带 `nominal: Some(String)`，避免与 `RecordedTypes::aggregates` 在 `TypeTable` 中互相覆盖！
    Simd {
        element: TyId,
        lanes: u16,
        nominal: Option<String>,
    },
}
```
`TyId`、布局与前端须共同维持以下约束：
- **类型编号属于发号的 `RecordedTypes`（L47）**：[基线的 overlay](../../../crates/kfrc-body/src/oracle.rs#L406) 暴露本地表，绕过 owner 得到的 0 可能在 owner 中指向另一种类型。收起可变表和侧表；生产者经 owner intern、查询和导入。跨表导入递归 remap 子类型，并迁移布局、union、`MaybeUninit`、validity 等记录。仅同一共享 base 的公共前缀可原样复用编号；范围检查验证不了来源。owner 信息停在导入边界，无需扩宽 `InstRec`。
- **严格区分 `is_vector` 与 `vec_width_bits`**：[oracle.rs:349-355](../../../crates/kfrc-body/src/oracle.rs#L349-L355) 的 `SemanticTypes::is_vector(ty)` 对所有 `BackendRepr::SimdVector`（含 64-bit `f16x4`/`i8x8`）均返回 `true`；而一等 SSA `TypeShape::Simd` 仅允许 `total_bits ∈ {128, 256, 512}`（其余非常规 `#[repr(simd)]` 仍走 `Adt` / 内存表示），`kfrc-cfg-ir` 提供统一查询 `func.vec_width_bits(ty) -> Option<u16>`（仅返回 `Some(128 | 256 | 512)`）；
- **`rustc_codegen_kfrc` 128-bit SIMD 转换全量切换至 `TypeShape::Simd`（P0 漏项补全）**：当前 [x86.rs:793-795,995](../../../crates/rustc_codegen_kfrc/src/convert/intrinsics/x86.rs#L793-L795)、[lanes.rs:93-141](../../../crates/rustc_codegen_kfrc/src/convert/intrinsics/simd/lanes.rs#L93-L141)、[numeric.rs:178-198](../../../crates/rustc_codegen_kfrc/src/convert/intrinsics/simd/numeric.rs#L178-L198)、[masks.rs:84-88](../../../crates/rustc_codegen_kfrc/src/convert/intrinsics/simd/masks.rs#L84-L88)、[shuffle.rs:144-152](../../../crates/rustc_codegen_kfrc/src/convert/intrinsics/simd/shuffle.rs#L144-L152) 全部把 128-bit 向量先 `Transmute` 成 `tcx.types.u128`（`TypeShape::Int { W128 }`）再发 `Rvalue::Simd128`。在 `cfg v2` 按 `vec_width_bits(ty)` 区分 Bank 1 与 `legalize_i128` 后，所有这些生产者必须改为直接产出 `TypeShape::Simd`（或合成 `Vec128`），否则会被 `legalize_i128` 误拆成 GPR 对或被 `verify_sir` 拒绝；
- **补齐 3 处嵌套 `element: TyId` 管道**：
  1. [forward/inline.rs:585-601, 602-649](../../../crates/kfrc-cfg-opt/src/forward/inline.rs#L585-L601) `remap_ty` 除补拷 `RecordedTypes::vectors` 外，还必须递归重映射 `TypeShape::Simd { element, .. }` 内的 `element: TyId`（避免跨表悬空 `TyId`）；
  2. [kfrc-body/src/oracle.rs:710-773](../../../crates/kfrc-body/src/oracle.rs#L710-L773) `RecordedTypes::describe` 与 `size_align` 回退须显式匹配 `TypeShape::Simd { element, .. }` 并经 `self.base` 解析 `element`（防止 `base.is_some()` 时索引错表 OOB panic）；
  3. [rustc_codegen_kfrc/src/convert/types.rs:212-278](../../../crates/rustc_codegen_kfrc/src/convert/types.rs#L212-L278) 须在 intern `TypeShape` 前先查询 `BackendRepr::SimdVector` 与 `size ∈ {16, 32, 64}`（SIMD 元素均为标量，无递归环）；
- **与 `sroa.rs` / `LoadElimReducer` 位兼容协同**：由于 `__m256i`、`i8x32`、`u8x32` 保留了不同 `TyId`，[forward/sroa.rs:923-931, 1005-1015](../../../crates/kfrc-cfg-opt/src/forward/sroa.rs#L1005-L1015) 两处 `types_compatible` 与 [forward/reduce.rs:1422-1430](../../../crates/kfrc-cfg-opt/src/forward/reduce.rs#L1422-L1430) `MemLocKey` 均须对**同总位宽的 `TypeShape::Simd`** 放行位兼容（bit-compatible）读写与转发，确保 `core::arch` 中跨 `transmute` 读写同一局部槽或内存地址的 AVX2 代码可被 SROA 与 `LoadElim` 完整优化。

**值替换与地址投影的契约：**

- **SSA 替换（L41）**：S-IR 的裸 `Copy`、边实参和返回值默认要求同一 owner 下的语义类型一致。寄存器 bank 只约束存放位置。窄化、扩展和不同语义类型间的位重解释必须显式；同宽 SIMD 转发可省内存往返，但须给结果目标类型并重算或丢弃失效的 facts。L-IR 搬运校验物理宽度、lane 形状与已承诺的高位扩展；函数对外的传参仍由 `FnAbi` 决定。编码和解码共享 opcode 专用的操作数位置，例如 [`Select` 的条件在 `aux`](../../../crates/kfrc-cfg-ir/src/ir.rs#L920)，避免读写双方都拿到合法却不同义的索引。
- **Place 投影（L48）**：[地址构造](../../../crates/kfrc-cfg-ir/src/build.rs#L3299) 返回与 pointee 匹配的元数据种类，例如 `Thin`、`SliceLen(value)`、`VTable(value)`。嵌套解引用和子切片逐步传递或更新元数据；长度为零是合法值，缺失所需元数据则拒绝降级。元素下标按已知布局换算为字节偏移，检查步长和偏移能否装入 IR 字段；未知布局不得猜 1 或 8。ZST 的已知步长为 0，可取址 ZST 仍须满足引用的非空与对齐，不要求不同对象地址互异。

### 1.2 16B `InstRec` 下的 3 向量操作码精简设计（保持 `uses_extra_slice` 纯静态 + 单一 `SimdOp` 编码）

**审计发现（P1 + 简化收敛）**：[ir.rs](../../../crates/kfrc-cfg-ir/src/ir.rs#L208-L222) `Opcode::uses_extra_slice(self)` 是**仅依赖 `Opcode` 的静态属性**，全仓 ~10 处遍历/重映射/哈希/`GvnKey` 都按 `rec.op` 分派。同时，所有 1 操作数 SIMD 指令（含 `Splat8..64`、`Bitmask8..64`、`ShrU*Imm`、`AesImc`、`Vcvt*`）在 16B `InstRec` 中操作数形态**100% 相同**，且 `SimdOp` 枚举已涵盖 `Splat*` 与 `Bitmask*`，无需拆出 `VecSplat`/`VecBitmask` 制造双套编码与互斥校验。

**最终精简设计（严格保持 `size_of::<InstRec>() == 16`）**：废弃内存三地址型 `Opcode::SimdWide` 与旧 `Opcode::Simd128`，统一收口为 **3 个操作数形态完全静态的纯 SSA 操作码**：

| Opcode | `uses_extra_slice` | `aux: u32` | `a: u32` | `b: u32` | 覆盖指令示例 | `is_pure_for_gvn` |
| :--- | :---: | :--- | :--- | :--- | :--- | :---: |
| **`VecUnary`** | `false`（1 op） | `SimdOp::to_payload()`（16-bit，含 `imm8`） | `src` | `0`（未使用） | `Splat8/16/32/64`（scalar→vec）、`Bitmask8/16/32/64`（vec→u32/u64）、`ShrU16/32/64Imm(imm8)`、`Shl16Imm(imm8)`、`AesImc`、`AesKeygenAssist(imm8)`、`VcvtPh2Ps`、`VcvtPs2Ph(imm8)` | `true` |
| **`VecBinOp`** | `false`（2 ops） | `SimdOp::to_payload()`（16-bit，含 `imm8`） | `lhs` | `rhs` | `BitAnd/Or/Xor`、`Add/Sub/Cmp/Min/Max`、`Pshufb`、`Palignr(imm8)`、`Perm2x128(imm8)`、`Pclmul*`、`AesEnc*`、`Pack*`、`Shl32(vec, scalar)` | `true` |
| **`VecOp3`** | `true`（`extra[a..a+b]`） | `SimdOp::to_payload()` | `extra_off` | `3` | `Sha256Rnds2(cdgh, abef, wk)` 及未来 3-op（如 `vpternlog`/`vblendvb`） | `true`（`GvnKey` 扩展第 3 操作数 `c: u32` 哈希 `extra[a..a+3]`，绝不哈希 arena 偏移 `rec.a`！） |

**操作码与 Arity 一致性约束（P1 审计补全）**：
- 同步修正 [kfrc-body/src/body.rs:629](../../../crates/kfrc-body/src/body.rs#L629) `Simd128Op::arity()`：当前 `ShrU16Imm`/`Shl16Imm`/`ShrU32Imm`/`ShrU64Imm` 的 `arity()` 返回 **`2`**（与其 `is_unary_imm_shift()` 矛盾），须统一改为 **`1`** 并同步清理 `convert/calls.rs` 冗余哑参；`verify_sir` 仅需一行断言 `op.arity() == expected_arity(rec.op)` 即可保证 100% 一致；
- **显式处理非对称宽度与跨 Bank 向量指令**：`VecUnary(Splat*)`（GPR→Vec）、`VecUnary(Bitmask*)`（Vec→GPR）、`VecBinOp(Shl32)`（`(Vec, GPR)→Vec`）；`VcvtPh2Ps` 与 `VcvtPs2Ph` 当前实现为 `Vec128→Vec128`（[body.rs:447](../../../crates/kfrc-body/src/body.rs#L447)，256-bit 走双 128-bit 拆分），若同时支持 256-bit 硬件形态，须分别按 `dst_ty`（`Vec128→Vec128` vs `Vec128→Vec256`）与 `src_ty`（`Vec128→Vec128` vs `Vec256→Vec128`）消歧。`verify_sir`、`isel/simd.rs` 与 `ra_bridge` 须分别按 `func.ty(op)` 与 `func.ty(dst)` 推导各操作数 `RegClass`，**绝不可假设输入输出宽度恒等**；
- **机器表示合法性矩阵（`op × width × target_features`）与校验时机（P0 修正）**：逻辑上的 `Vec128`/`Vec256`/`Vec512` 并不保证目标 CPU 支持每条操作（例如 [numeric.rs:117-142, 170-189](../../../crates/rustc_codegen_kfrc/src/convert/intrinsics/simd/numeric.rs#L117-L142) 对宽运算已有白名单与 128-bit 分块回退，而 [encode.rs:2517-2542](../../../crates/kfrc-cfg-x64/src/encode.rs#L2517-L2542) 与 [encode.rs:2649](../../../crates/kfrc-cfg-x64/src/encode.rs#L2649) 对未支持的 512/256-bit 操作会直接 `unreachable!`）。由统一表驱动查询 `simd_legality(op, width_bits, effective_features)` 返回三态 **`Native` / `SplitToNarrower(128 | 256)` / `Reject`**（详见 [backend-wimmer-x64.md](backend-wimmer-x64.md) §2.4）。**关键时机约束**：[convert/calls.rs:202-306](../../../crates/rustc_codegen_kfrc/src/convert/calls.rs#L202-L306) 中 `httparse::match_header_value_char_32_avx` 等 `#[inline(always)]` helper 自身并无 `avx2` 属性，靠内联进 `#[target_feature(enable = "avx2")]` caller 继承特征；因此 **`verify_sir` 校验结构、语义类型、arity 与位宽**，**`simd_legality(..., effective_features)` 特征硬门禁在内联之后的 `verify_lir`（面向实际待发射函数）强制拦截**，确保既不误杀 `httparse` helper，又绝不让非法 `(op, width, features)` 流入 `encode.rs`。

**未初始化 / 全零宽向量常量**：
- 现状 `ConstData` 仅有 `Scalar(u128) | ZeroSized | SymbolAddress`，且 `build.rs:1462-1473` 与 `sroa.rs:1210-1219` 对未初始化纯 SSA 局部槽发 `Const(Scalar(0))` + `ValueFact::Const(0)`。
- 新增 `ConstData::VecZero`（或直接对 `TypeShape::Simd` 允许 `Const(ConstData::VecZero)`，`ValueFact::Unknown`），`isel` 直接发射 `vxorps`/`pxor`（Wimmer 侧归为 `RematKind::VecZero(RegClass)`，不占寄存器压力且可重物质化）。
- 非零 256/512-bit 向量常量继续沿用现有 `.rodata` `ByReference` + `Load(SymbolAddr)`，依靠 `AliasDomain::ReadOnlyConst` 自动被标准 LICM 外提。

### 1.3 复用 `Load` / `Store` 的全前端/中端 `<= 16B` 雷区清单（P0 必改，共 14 处）

复用 `Opcode::Load` / `Opcode::Store` 读写 `Vec128/256/512` 能零重复代码获得 `path_mem`、`sroa`、`licm_bce`、`memcpyopt`、`alias` 支持，但**代码库深度审计共发现 14 处隐含 `<= 16B`、旧 `SimdWide` 或 `u128` 假设的必改点**，缺一即引发阻塞或静默误编译：

| # | 位置 | 现状问题 | 严重度 | 必改修复 |
| :-: | :--- | :--- | :---: | :--- |
| **1** | [build.rs:843-853, 1881-1889, 1985-2023, 2930, 3167](../../../crates/kfrc-cfg-ir/src/build.rs#L843-L853) `can_be_pure_ssa` & `Transmute`/`Aggregate` | `sa.size > 16` 排在 `is_vector` 前面踢进栈槽；更严重的是放开 `can_be_pure_ssa(Vec256/512)` 后，`Cast(Transmute, arr: [u8;32]/[u128;2], Vec256)` 会跳过 L1881 落入 `read_local_value` 发 `TypeShape::Array` 的 `Load`（`mem_access_bytes` 返 `8` 静默截断！），且 `Rvalue::Aggregate` 会跳过 L1985 `try_emit_uniform_splat_stores` 发 32 参 `MakeAggregate` | **P0 误编译** | 将 `vec_width_bits(ty).is_some()` 提至 `sa.size > 16` 前；`lower_rvalue(Cast(Transmute))` 当 `can_be_pure_ssa(dst) && !can_be_pure_ssa(src)` 时直发 `Load(place_address(src)) -> dst_ty`；`Aggregate` 均匀 splat 直接发 `VecUnary(Splat*)` |
| **2** | [build.rs:1091-1182, 2412-2505, 2613-2640](../../../crates/kfrc-cfg-ir/src/build.rs#L1091-L1182) `InlineAsm` | `classify_slot_locals`（L1096–1174）强制把 `>8B` `InlineAsm` 向量踢进栈槽；L2412/2613 只放行 `<=8B \|\| is_128_int`；L2436/2502 把 64B `zmm` 临时槽对齐 `clamp(8, 32)` 截成 32B | **P0 崩溃** | `classify_slot_locals` 与 `InlineAsm` 均放行 `vec_width_bits(ty).is_some()`；临时槽对齐上限扩至 `64` |
| **3** | [summary.rs:1460-1471](../../../crates/kfrc-cfg-ir/src/summary.rs#L1460-L1471) `mem_access_bytes` | 对 `sa.size > 16` 落入 `sa.min(8)` 返回 **`8`**！ | **P0 误编译** | 若 `func.vec_width_bits(ty)` 返回 `Some(bits)`，返回 `(bits / 8) as u32`（16 / 32 / 64） |
| **4** | [forward/reduce.rs:46-77, 1422-1430, 1767-1779, 1910-1916, 2545-2551](../../../crates/kfrc-cfg-opt/src/forward/reduce.rs#L1767-L1779) | ① L1767 `Store` 失效依赖 #3；② **L1910–1916 硬编码 128-bit `Bitmask8 -> max: 0xFFFF`**（会把 256-bit `vpmovmskb` 高 16 位折成 0！）；③ L1422 `MemLocKey` 要求精确 `TyId` 导致 `__m256i`↔`i8x32` miss `LoadElim`；④ L2545 `ExtractWord` 剥 `Cast(Transmute)` 可能落到 `Vec128`；⑤ L46 未 GVN `ConstData::VecZero` | **P0 误编译** | `Bitmask*` 上界改按 `vec_width_bits(ty(src)) / lane_bits` 计算；`MemLocKey` 对同宽 `TypeShape::Simd` 位兼容转发；禁 `ExtractWord` 剥 `Transmute` 到 `Vec128`；GVN 支持 `VecZero` |
| **5** | [forward/sroa.rs](../../../crates/kfrc-cfg-opt/src/forward/sroa.rs#L21-L25)（共 8 处，详见 [middle-end-reducers.md](middle-end-reducers.md) §2.2） | 除 `single_reg_layout`/`slot_acc`/`s.size > 64`/`types_compatible` 外，还有：① L157/412 `slot_is_wide_vec` 硬禁 32B/64B `CopyBytes` 拆分；② L400–411 `total > 32` 要求双边均为局部槽（卡死 `SlimAVX2<3>` 单边 `&self`/`sret` 拷贝）；③ L258 `fill_gaps` 把未播 32B/64B lane 切碎成 `u64` 触发 `overlaps`；④ L312/353 16B pair-split 会对 `Vec128` 发非法 `ExtractWord`/`PackWords`；⑤ L1146 `can_fill_undef` 仅限 `1\|2\|4\|8` 排除全部向量；⑥ L102/239 另有一处 `IndexAddr` 拒绝与 L923 另有一处 `types_compatible` 副本 | **P0 阻塞/误编译** | 8 处同步修复：移除 `slot_is_wide_vec`、纯 SIMD 聚合允许单边局部槽按向量元素拆分、16B pair-split 排除 `Vec128`、`can_fill_undef` 放行 `TypeShape::Simd` (`VecZero`)、两处 `IndexAddr` 与两处 `types_compatible` 同步升级 |
| **6** | [summary.rs:1242-1254, 1521-1531, 1622-1630, 1744-1750, 1980-1995](../../../crates/kfrc-cfg-ir/src/summary.rs#L1622-L1630) `CanonView` & `ShapeKey` | **`word_class` 把 Bank-1 `Vec128` 与 Bank-0 16B `u128`/`ScalarPair` 混在同一桶 `2`** 且把 `>16B` 混在桶 `3`；`ShapeKey` 未区分 `Vec128` 与 16B struct；L1521 把 `PassMode::Vector` 计入 GPR 参数数；L1748 漏 `CallIndirect`；L1980 `exact_skeleton_diffs` 未排除 `VecZero` | **P0 误编译** | `word_class` 拆分为 `2 => 16B ScalarPair/u128`, `3 => 16B Vec128`, `4 => 32B Vec256`, `5 => 64B Vec512`, `6 => Other`；同步修复 `ShapeKey`、`abi_arg_regs`、`CallIndirect` 与 `VecZero` |
| **7** | [abi.rs:505-557](../../../crates/kfrc-cfg-ir/src/abi.rs#L505-L557) `VariantPayload`/`Field` + [L606-619](../../../crates/kfrc-cfg-ir/src/abi.rs#L606-L619) | 仅对 `sa.size <= 16 && off == 0` 发 `Copy`，32B/64B 单字段包装截断；且对 `TypeShape::Simd` 的非零偏移 `Field`（如 `u64x4.2`）会误发 `ExtractWord` | **P0 误编译** | `off == 0` 全覆盖向量走 `Copy`；`TypeShape::Simd` 子字段 `Field` 经临时槽 `Store` + `Load(slot + off)` 降级 |
| **8** | [eval.rs:18-31, 470-530](../../../crates/kfrc-cfg-ir/src/eval.rs#L18-L31) | `EvalValue` 仅含 `Scalar(u64)` / `Scalar128(u128)`，32B/64B `Load`/`Store` 静默截断为 8B | **P1 测试失真** | 扩展 `EvalValue::Vec256([u8; 32])` / `Vec512([u8; 64])` 并实现 3 个 `Vec*` 解释执行 |
| **9** | [loops/promote.rs:202-257](../../../crates/kfrc-cfg-opt/src/loops/promote.rs#L202-L257) `run_loop_scalar_promote` | `is_scalar`（L202–211）、`!matches!(sz, 1\|2\|4\|8)`（L212–222）与 `same_repr`（L237–244）三处共同拒绝 16/32/64B `TypeShape::Simd` 及其同宽 `transmute` | **P1 性能缺口** | 三处同步放行 `TypeShape::Simd`（16/32/64B 及同宽位兼容）循环累加器提升至循环头 `BlockParam` |
| **10** | [memcpyopt/copy_fwd.rs:178-182, 321-405](../../../crates/kfrc-cfg-opt/src/memcpyopt/copy_fwd.rs#L178-L182) & [inplace_nrvo.rs:10, 309, 809-835](../../../crates/kfrc-cfg-opt/src/memcpyopt/inplace_nrvo.rs#L309) | **`copy_fwd.rs:178-182` 目前根本没有 `Opcode::Load` 转发路径**（只靠旧 `SimdWide` 转发 `SlimAVX2` 掩码拷贝！）；`inplace_nrvo.rs:309` 硬限 `1\|2\|4\|8`；L809–835 纯指令白名单缺 `Vec*` 会清空 DSE 队列；`run_simd_wide_build_in_place` 是旧补丁 | **P0 退化/误清** | 在 `copy_fwd.rs` **新增 `Opcode::Load` 子区间转发实现**（接入 `mem_access_bytes` 覆盖 16/32/64B）后再删除 `SimdWide` 与 `run_simd_wide_build_in_place`；放开 `inplace_nrvo.rs:309` 并把 `Vec*` 加入 L809–835 白名单 |
| **11** | [loops/autovec.rs:96-103, 598-604](../../../crates/kfrc-cfg-opt/src/loops/autovec.rs#L96-L103) & [slp.rs:181-193](../../../crates/kfrc-cfg-opt/src/slp.rs#L181-L193) | `autovec` 借 `[u8; 16]` 绕过 `legalize_i128`；`slp` 发射旧 `Simd128` 且 `is_mem_write_or_barrier` 漏 `InlineAsm`/`Opaque`/`BoundsCheck` | **P1 清理/正确性** | 均迁移至一等 `TypeShape::Simd` + `VecBinOp`/`Load`/`Store`，并补齐 `slp.rs` 屏障列表 |
| **12** | [forward/cfg_simplify.rs:17-23](../../../crates/kfrc-cfg-opt/src/forward/cfg_simplify.rs#L17-L23) | `thread_empty_goto_blocks` 为 `LoopXmmPlan`/`LoopVecPlan` 硬编码保留 `Simd128`/`SimdWide` 空预头块 | **P1 清理** | Stage 2b 删除旧向量规划器后移除该特判（仅保留 LICM 所需的常规预头块保护） |
| **13** | [rustc_codegen_kfrc/src/convert/intrinsics/{x86.rs, simd/*}](../../../crates/rustc_codegen_kfrc/src/convert/intrinsics/x86.rs#L793-L795) | 全部 128-bit `Rvalue::Simd128` 生产者先把向量 `Transmute` 成 `u128`（`TypeShape::Int { W128 }`） | **P0 阻塞** | 全部迁移至 `TypeShape::Simd`，与 `legalize_i128` 彻底分离 |
| **14** | [build.rs:221-238, 420-429, 926-933, 1042-1087](../../../crates/kfrc-cfg-ir/src/build.rs#L926-L933) & [rustc_codegen_kfrc/src/abi.rs:297](../../../crates/rustc_codegen_kfrc/src/abi.rs#L297) | `Indirect`/`sret` 仍强制把向量局部量标入 `StackSlot` + `CopyBytes`；且 `PassMode::IndirectOnStack` 在 `build.rs` 与 `isel` 全部落入 `_ =>` 按 1-GPR 误编 | **P0 误编译** | 同步更新 `classify_slot_locals`/entry/return 使 `Indirect`/`sret` `TypeShape::Simd` 走 `Load`/`Store`；全链路完整处理 `PassMode::IndirectOnStack` |

### 1.4 跨函数调用宽向量 ABI 与条件 `vzeroupper` 契约（P0 审查修正）

**审查发现（P0，跨后端实证反例）**：基线 [rustc_codegen_kfrc/src/abi.rs:231-243](../../../crates/rustc_codegen_kfrc/src/abi.rs#L231-L243) 与 [abi/vector.rs:7-15, 51-54](../../../crates/rustc_codegen_kfrc/src/abi/vector.rs#L7-L15) 在 rustc 已经给出 `Direct(SimdVector)` 或单向量 `Cast` **之后**强行将 32B/64B 向量改写为 `PassMode::Indirect`。在 Linux x86-64 SysV 定参 `extern "C"` 下，开启 AVX 的调用方实际按 `ymm0/ymm1` 传参、从 `ymm0` 取返回值（AVX-512 对应 `zmm0/zmm1` / `zmm0`）。若两边由不同后端（如 LLVM 与 `kfrc`）编译，强改 `Indirect` 会导致一边传寄存器、另一边解引用指针而直接崩溃；同时若盲目在 [encode.rs:948-981, 1063-1070](../../../crates/kfrc-cfg-x64/src/encode.rs#L948-L981) 的 `call`/`tailcall`/`ret` 前无条件发射 `vzeroupper`，又会在非 AVX CPU 上触发 `SIGILL` 或截断活着的 `ymm`/`zmm` 返回值/参数高位 lane！

**修订后的严格契约**：
1. **外部与间接调用边界严格服从 rustc `FnAbi`**：在 `abi/vector.rs` 中，对 rustc 选出的 32B/64B `Direct(SimdVector)` 及单向量 `Cast`，保留真实 **`PassMode::Vector { bytes: 32 }`（`ymm0..7` / `ymm0`）与 `PassMode::Vector { bytes: 64 }`（`zmm0..7` / `zmm0`）**，并同步更新 `kfrc-cfg-x64` 全部 6 处写死 `bytes: 16` 的 `isel` 分支，严禁在外部/导出/`extern` 或间接调用（函数指针/vtable）边界私自改写为 `Indirect`；
2. **私有间接约定仅限封闭内部调用**：仅当编译器能证明调用点与目标函数均属于本编译单元控制、非取址、且双方同步改写时，才允许使用私有 `Indirect` 传参（而在 Stage 2b Wimmer Bank 1 全面支持 `Vec256`/`Vec512` 寄存器后，内部调用同样可直接走 `ymm0..7`/`zmm0..7`，消除双套约定分歧）；
3. **AVX 门控 + 活跃寄存器感知的 `vzeroupper`（含 `TailCallDirect`）**：
   - 全部 `vzeroupper`（`C5 F8 77`）均须先满足 **`uses_wide_vec && func_allows_avx`**（防非 AVX 函数因内联汇编文本含 `ymm` 在 `call`/`tailcall`/`ret` 触发 `SIGILL`）；
   - `CallDirect` / `CallIndirect` / **`TailCallDirect`** 之前：仅当 `uses_wide_vec && func_allows_avx && !call_has_wide_vec_arg` 时发射 `vzeroupper`（任何携带 `PassMode::Vector { bytes: 32 | 64 }` 实参的普通调用或尾调用均严禁清零高位！）；
   - `Ret` 之前：仅当 `uses_wide_vec && func_allows_avx && !ret_is_wide_vec` 时发射 `vzeroupper`（经 `ymm0`/`zmm0` 返回宽向量时严禁截断高 128/384 位！）；
4. **真正的 `PassMode::Indirect` / `sret`、`PassMode::IndirectOnStack` 与 `>8` 向量栈参**：
   - 对 rustc 判定为 `Indirect` / `sret` 的 `TypeShape::Simd`，同步改造 `build.rs:221-238, 420-429, 926-933, 1042-1087` 发射 `Load(param_ptr) -> Vec` / `Store(sret_ptr, val: Vec)`（而非 `StackSlot` + `CopyBytes`），使其内联后可被 `Post-Inline SROA` / `LoadElim` 零残留转发；
   - 完整实现 `PassMode::IndirectOnStack`（[rustc_codegen_kfrc/src/abi.rs:297](../../../crates/rustc_codegen_kfrc/src/abi.rs#L297)）与 SysV `>8` 浮点/向量自然对齐栈参传递（修复 [isel/xmm.rs:732-760](../../../crates/kfrc-cfg-x64/src/isel/xmm.rs#L732-L760) 误入 `gpr_args` 的既有缺陷）。

---

## 2. 编译期隔离的 `Sir` / `Lir` 边界规范（Stage 3）

### 2.1 编译期类型隔离、`InstTable` 封装与跨 Crate 密封构造协议

**审计修复（P0 + 细粒度审查 Dim 2.4/4.1）**：
1. `SirFunction` / `LirFunction` 定义在 `kfrc-cfg-ir`，而 `lower_sir_to_lir` 位于外部 crate `kfrc-cfg-opt::lowering`，Rust 的 `pub(crate)` 不能跨 crate 构造 `LirFunction`；同时 `post_lir` 与 `kfrc-cfg::program`（`MergeFunctions`/`FastPathSplit`）还需要可编辑的 L-IR 数据；
2. 现 [ir.rs:581-587](../../../crates/kfrc-cfg-ir/src/ir.rs#L581-L587) 直接把三条平行数组 `pub insts`/`pub tys`/`pub facts` 与 `pub stage: IrStage` 暴露为 `pub` 字段，易破坏长度对齐与阶段不变量。

**正确设计（零开销 Newtype + `InstTable` SoA 封装 + 校验封口门）**：

```rust
// crates/kfrc-cfg-ir/src/ir.rs & stage.rs
/// 维持 16B InstRec SoA 缓存行密度（不合并成 AoS！），但将三条平行数组同步增删锁进私有不变量边界。
pub struct InstTable {
    insts: Vec<InstRec>,
    tys: Vec<TyId>,
    facts: Vec<ValueFact>,
}

pub struct SirFunction(FunctionData); // 移除冗余字段 `pub stage: IrStage`，阶段由类型系统表达！
pub struct LirFunction(FunctionData);

impl Deref for SirFunction { type Target = FunctionData; ... }
impl Deref for LirFunction { type Target = FunctionData; ... }

impl LirFunction {
    /// release 与 debug 共用；失败不产生可交给 isel 的 LirFunction。
    pub fn try_seal(data: FunctionData) -> Result<Self, VerifyError> {
        verify_lir_data(&data)?;
        Ok(Self(data))
    }

    /// 一般编辑消费封口；可在同一份数据上连续编辑，再统一 try_seal。
    pub fn into_unsealed(self) -> FunctionData { self.0 }
}

// 唯一公开降级入口：定义在 kfrc-cfg-opt::lowering（直接零分配查询 &RecordedTypes，移除生产未用的 summaries 参数；FunctionData 自 Stage 1 起携带 target_features: TargetFeatureSet 供 verify_lir 查表）
pub fn lower_sir_to_lir(sir: SirFunction) -> Result<LirFunction, VerifyError>;
```

- **类型隔离边界的诚实界定（审查修订）**：因为 `SirFunction`、`LirFunction` 与共享 16B `Opcode` 同处 `kfrc-cfg-ir`（避免为只读视图再拆一套重复 IR 存储 crate），`kfrc-cfg-x64` 在词法上仍可见 `kfrc_cfg_ir::SirFunction` 与共享 `Opcode` 枚举，**并不宣称字面上的符号不可见**。实际由类型系统与校验器共同强制的两条硬保证为：
  1. **编译期入口类型安全**：`kfrc-cfg-x64` 的所有公开入口仅接受 `&LirFunction`（绝不接受 `&SirFunction` 或裸 `&FunctionData`），且 `kfrc-cfg-x64` 不依赖 `kfrc-cfg-opt`；
  2. **经校验的唯一封口门（L49）**：`LirFunction` 不提供 `DerefMut` 或通用可变借用。任何能改 opcode、类型或边实参的编辑都须消费封口；最后一个写者结束后，`try_seal` 同时校验 L-IR 合法性、类型、支配与边实参，成功后才能交还后端。调试开关只增加中途检查。无需每次改写都全图校验。
  - *（可选增强权衡：若未来确有字面符号不可见需求，可将 `LirFunction` 只读视图单独抽成 `kfrc-cfg-lir`，使 `kfrc-cfg-x64` 彻底不依赖 `SirFunction`。）*
- 原 [kfrc-cfg-x64/src/isel/mod.rs:20](../../../crates/kfrc-cfg-x64/src/isel/mod.rs#L20) 引用的 `SYSV_ARG_REGS` / `SYSV_RET_REGS` 随迁移归位 `kfrc-cfg-x64`，避免产生 `x64 -> opt` 反向依赖。

### 2.2 审计后的精确 S-IR / L-IR 操作码归属表

| 操作码组 | L1 `Sir` | L2 `Lir` | `lower_sir_to_lir` 降级动作与审计修订说明 |
| :--- | :---: | :---: | :--- |
| 标量/浮点算术、比较、`Cast`、`Switch`、`Call`、`CallIndirect`、`InlineAsm`、`SlotAddr`/`FieldAddr`/`IndexAddr`、`CopyBytes`、`IntIntrinsic`/`FloatIntrinsic`、`CheckedBinOp` | ✅ | ✅ | 共享核心（`CheckedBinOp` 有意保留在 L2 以直选单指令 `MInst::AluOverflow`） |
| **`Load` / `Store`（含 `Vec`）、`VecUnary` / `VecBinOp` / `VecOp3`** | ✅ | ✅ | 一等 SSA 向量贯穿 L1/L2，彻底废弃旧内存型 `SimdWide` 与 `Simd128` |
| `MakeVariant` / `Discriminant` / `VariantPayload` / `Field` / `MakeSlice` / `SlicePtr` / `SliceLen` | ✅ | ❌ | 沿用现有 `abi.rs` 降级；**修正**：`MakeVariant` 不再遗留未降级的 `MakeAggregate`（并顺手修 [abi.rs:146-206](../../../crates/kfrc-cfg-ir/src/abi.rs#L146-L206) 16B Niche 枚举多拼 tag 字的既有 bug）；`VariantPayload`/`Field` 修复 32B/64B 截断，且对 `TypeShape::Simd` 子字段 `Field` 经临时槽 `Store` + `Load(slot + off)` 降级（禁发 `ExtractWord`） |
| **`UpdateField`**（原计划遗漏！） | ✅ | ❌ | **新增降级**：此前在 `abi.rs` 与 `isel` 两边均缺失（静默丢弃！）；在 `abi_lower.rs` 按布局降级为 2-word `PackWords(ExtractWord, new_val)` 或 **`StackSlot` + `Store(base)` + 字段 `Store(off, new_val)` + 末尾 `Load(slot) -> ty` 物化 SSA 值** |
| **`MakeAggregate`** | ✅ | ❌ | **按 rustc Layout / ABI 精确分类降级（含末尾 SSA 物化）**：**绝不能仅按非 ZST 字段个数决定 `PackWords`**（反例：`#[repr(C)] { a: u32, b: u32 }` 仅 8B、字段偏移 `0/4`，而 [isel/inst.rs:1058-1063](../../../crates/kfrc-cfg-x64/src/isel/inst.rs#L1058-L1063) 的 `PackWords` 会按两个 64-bit 机器字打包！）。沿用 [build.rs:834-880](../../../crates/kfrc-cfg-ir/src/build.rs#L834-L880) 布局判定：`size == 0` → `Const(ZeroSized)`；单标量 0 偏移全覆盖布局 → 经 L41 验证的搬运（语义类型不同时显式重解释）；**仅当 rustc 布局确为 2-word `ScalarPair`（字段偏移精确为 `(0, 8)` 且各自匹配字宽）时才发 `PackWords`**；其余一切紧凑子字布局（如 `{ u32, u32 }`）、带填充布局及 `>=3` 字段聚合一律降为 **`StackSlot` + 精确偏移字段 `Store` + 末尾 `Load(slot_addr) -> dst_ty`（9..=16B 非 SIMD 为 `PackWords(Load(+0), Load(+8))`）物化原 SSA 值**（顺便修复现 [isel/inst.rs:2066-2097](../../../crates/kfrc-cfg-x64/src/isel/inst.rs#L2066-L2097) 仅按两字保留前两字段的问题） |
| **`BoundsCheck`** | ✅ | ❌ | **中块 CFG 切分降级**：拆为无符号 **`BinOp(Lt, idx, len)`（显式 `flags = inst_flags::NONE`）** + `Branch(cont_bb, shared_trap_bb)`（见 §2.3），同时根治当前 `isel/inst.rs:1047-1057` 只 `CmpRR` 漏发 trap 的现存 bug |
| **`HeapAlloc` / `HeapFree`** | ✅ | ❌ | **保留完整 `Layout(size, align)` + 同步更新全部 7+ 处 S-IR 消费者（P0 审查修正）**：基线 [build.rs:2691-2711](../../../crates/kfrc-cfg-ir/src/build.rs#L2691-L2711) 遇到三参 `__rust_dealloc(ptr, size, align)`（注：目前 `build.rs:2198` 仅拦截 `Callee::Intrinsic`，真实 MIR 中为 `Callee::Function`）时丢弃了第 3 参数 `align`；且 [loops/mod.rs:216-232](../../../crates/kfrc-cfg-opt/src/loops/mod.rs#L216-L232) Perceus 复用未核验 `align`。**修复**：`HeapFree` 改为 `uses_extra_slice = true` 保存 `[ptr, size, align]`（**必须同步更新全部直接读 `rec.a`/`rec.b` 的消费者**：`ir.rs:208,915,977`、`dump.rs:174`、`summary.rs:259,1855,2089`、`forward/reduce.rs:2608`、`devirt.rs:450`、`loop_ext.rs:132,1151`、`scalar_ext.rs:88,1711,2015`、`module_opt.rs:209,1551`、以及“冻结”的 `loops/mod.rs:317` `run_heap_to_stack_elision` 与 `run_heapfwd`，并顺手修复 `run_heap_to_stack_elision:324` 派生 `FieldAddr`/`IndexAddr` 未入 `ptr_set` 与 `run_heapfwd:1604-1630` 跨块别名漏检两个既有 soundness bug！）；`abi_lower` 无损降级为三参 `Call(__rust_dealloc(ptr, size, align))` 与原分配入口的两参 `Call`（`__rust_alloc` 或 `__rust_alloc_zeroed`）；Perceus 严格核验 `old_size == new_size && old_align == new_align` |
| `Escape` / `Assume` | ✅ | ❌ | **已在 [abi.rs:560-565](../../../crates/kfrc-cfg-ir/src/abi.rs#L560-L565) 擦除**；仅需删除 `isel/inst.rs:2126` 死分支并在 `verify_lir` 禁止残留 |
| **`ExtractWord` / `PackWords`**（原计划矛盾修订！） | ⚠️ 受控 | ✅ | **现状审计**：当前有 5 处 S-IR 生产者（`build.rs` ScalarPair、`sroa.rs` 16B 对拆、`path_mem.rs` 16B 折叠、`autovec.rs`、`legalize.rs` i128）。**明确决策**：`legalize.rs` 迁入 `lowering/`，`autovec.rs` 改用 `Vec*`；`ExtractWord`/`PackWords` 仍允许作为低层标量对（ScalarPair）共享原语存在，但**绝不**用于替代 32B/64B 向量或高阶枚举，由 `verify_sir` 校验其仅用于 `<=16B` 标量对 |

**分配的返回值与初始化（L46）**：上述两参分配调用须保留原入口。若从真实 MIR 拦截 `__rust_alloc` 或 `__rust_alloc_zeroed`，共同契约是「成功后独占，失败可返回空」；后者还保证成功时字节全零。builder 和 lattice 均不得从 opcode 或 `PINNED` 推出 `NonNull`。只在已证明成功的路径或有不失败契约的入口建立该 fact。S-IR 不能保留失败分支、初始化方式和对应符号时，就保留普通 `Call`。真实 MIR 接入及回归见 [Rust 语义 B2](rust-semantics.md)。

### 2.3 `BoundsCheck -> Branch + Trap` 的中块 CFG 切分协议

当前 `abi.rs` 是纯线性单块改写循环（`for bi in 0..func.blocks.len()`），不创建新块。Stage 3 引入 `BoundsCheck` 降级时必须遵守以下 5 条不变量：
1. **Worklist / 索引递增迭代**：使用 `let mut bi = 0; while bi < func.blocks.len()`（不提前锁死上限），当 `bi` 中遇到 `BoundsCheck` 切分出 `cont_bb`（承接 `bi` 剩余未降级指令 + 原 `term`）时，确保 `cont_bb` 随后也会被完整降级；
2. **共享冷 Trap 块**：每个函数至多延迟创建 1 个无参 `trap_bb`（`is_cold = true, loop_depth = 0`，指令为空，终结符为 `Terminator::Trap(BoundsCheck)`），避免重复生成多个 `ud2` 块；
3. **SSA 支配免插 `BlockParam`**：`bi` 严格支配 `cont_bb` 且 `cont_bb` 唯一前驱为 `bi`，无需新增 `BlockParam`；
4. **继承热/冷属性**：`cont_bb.loop_depth = bi.loop_depth`，`cont_bb.is_cold = bi.is_cold`；
5. **CFG 元数据重建**：凡函数发生过 `BoundsCheck` 切分，降级结束后立即刷新 `AnalysisCache` / `analyze_cfg_and_escapes()`，再进入 3 步 `post_lir` → `verify_lir`。

### 2.4 L2 `LirFunction` 的极简 3 步 `post_lir` 与消费管线

**审计与简化整合**：
- **消除生产 `TrackedQueryOracle` 空转**：[kfrc-cfg/src/lib.rs:197-229](../../../crates/kfrc-cfg/src/lib.rs#L197-L229) 在主编译路径中构造 `TrackedQueryOracle` 并将 `QueryDeps` 直接 `_deps` 丢弃；`abi_lower` 直接借用 `&RecordedTypes` 零分配查询（仅单函数 `CodeCache` 测试入口按需包装适配器）；
- **3 步收口 `post_lir`**（原 5 个零散小 pass 收口，并把 `fsched` 后移至此直接吸收 `abi::sink_single_use_constants`）：
  1. **`lir_cleanup`（1 趟 RPO 线性扫）**：合并 `Copy`/`ExtractWord(PackWords)` 链折叠 + 2-way `Switch→Branch` + **`legalize_i128` 死半字消除与轻量代数/常量恒等折叠**（覆盖 `Cast(IntToInt, u64->u64) -> Copy`、`x ^ 0 -> x`、`x | 0 -> x`、`x & 0 -> 0`、`Select(c, k, k) -> k`，避免 `legalize_i128` 迁离 `post_loops_cleanup` 后产生 [legalize.rs:247-259, 441-524](../../../crates/kfrc-cfg-opt/src/legalize.rs#L247-L259) 128-bit 代码质量回退！）+ 调用与 S-IR 共享的 `dead_slot_dse`（删 [abi.rs:835](../../../crates/kfrc-cfg-ir/src/abi.rs#L835) 重复实现）；
  2. **`cleanup_layout_cfg`**：复用 `branch_elim` 的空块穿透与线性块合并（变更 CFG 后经 `AnalysisCache` 刷新 `loop_depth`）；
  3. **`fsched`**：`sink_constants`（**补齐 [abi.rs:811-812](../../../crates/kfrc-cfg-ir/src/abi.rs#L811-L812) 热到冷块跨循环深度下沉特例**，且在 `-O0`/`pre_optimized` 无条件运行）+ `sink_increments` + 列表调度（后两者受 `optimize && !env.is_disabled("fsched")` 门控；**将 `Vec*` 加入 [fsched.rs:82-138](../../../crates/kfrc-cfg-opt/src/fsched.rs#L82-L138) `is_pure_for_sched` 并移除误标的 `TlsAddr`**；**直接删除 [abi.rs:725-833](../../../crates/kfrc-cfg-ir/src/abi.rs#L725-L833) `sink_single_use_constants` 重复实现**）。

降级与 3 步 `post_lir` 在第一次封口前完成，之后依次流经：
1. `kfrc-cfg::program` 模块级 L-IR 优化：`merge_parameterized_functions`（`ShapeKey`/`CanonView`）与 `run_module_fastpath`；有写入的函数（含新合成函数）须在最后一次编辑后通过 `try_seal`，未修改的函数可沿用原封口；
2. `kfrc-cfg-x64`：纯 `isel` → `Wimmer` → `post_ra` → `encode`。

> **显式类型校验与历史暗桩补充**：`verify_sir`/`verify_lir` 需同步强化的 6 类显式 Bank/`TyId`/`Float`/`inst_flags` 不变量，以及 `remap_ty` 补拷 `unions`/`maybe_uninit`、`VariantPayload`/`Field` 偏移修复、`lattice.rs:787` `Bitmask*` 等按 Stage 索引的清雷项详见 [known-landmines.md](known-landmines.md)。
