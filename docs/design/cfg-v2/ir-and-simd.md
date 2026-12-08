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
辅助约束：
- `Simd::total_bits(types)` 仅允许 `128 | 256 | 512`（其余非常规 `#[repr(simd)]` 仍走 `Adt` / 内存表示）；
- **与 `sroa.rs` 类型兼容协同**：由于 `__m256i`、`i8x32`、`u8x32` 保留了不同 `TyId` 以避免 `AggregateLayout` 碰撞，[forward/sroa.rs:1005-1015](../../../crates/kfrc-cfg-opt/src/forward/sroa.rs#L1005-L1015) 的 `types_compatible`（当前对 `>8B` 要求精确 `ty == slot_ty`）必须对**同总位宽的 `TypeShape::Simd`** 放行位等价（bit-compatible）读写，确保 `core::arch` 中跨 `transmute` 读写同一局部槽的 AVX2 代码可被 SROA 完整提升；
- 同步修复 [forward/inline.rs](../../../crates/kfrc-cfg-opt/src/forward/inline.rs#L602-L649) `remap_ty` 漏拷贝 `RecordedTypes::vectors` 的既有缺陷；
- `kfrc-cfg-ir` 提供统一查询 `func.vec_width_bits(ty) -> Option<u16>`（返回 `Some(128 | 256 | 512)`）。

### 1.2 16B `InstRec` 下的 3 向量操作码精简设计（保持 `uses_extra_slice` 纯静态 + 单一 `SimdOp` 编码）

**审计发现（P1 + 简化收敛）**：[ir.rs](../../../crates/kfrc-cfg-ir/src/ir.rs#L208-L222) `Opcode::uses_extra_slice(self)` 是**仅依赖 `Opcode` 的静态属性**，全仓 ~10 处遍历/重映射/哈希/`GvnKey` 都按 `rec.op` 分派。同时，所有 1 操作数 SIMD 指令（含 `Splat8..64`、`Bitmask8..64`、`ShrU*Imm`、`AesImc`、`Vcvt*`）在 16B `InstRec` 中操作数形态**100% 相同**，且 `SimdOp` 枚举已涵盖 `Splat*` 与 `Bitmask*`，无需拆出 `VecSplat`/`VecBitmask` 制造双套编码与互斥校验。

**最终精简设计（严格保持 `size_of::<InstRec>() == 16`）**：废弃内存三地址型 `Opcode::SimdWide` 与旧 `Opcode::Simd128`，统一收口为 **3 个操作数形态完全静态的纯 SSA 操作码**：

| Opcode | `uses_extra_slice` | `aux: u32` | `a: u32` | `b: u32` | 覆盖指令示例 | `is_pure_for_gvn` |
| :--- | :---: | :--- | :--- | :--- | :--- | :---: |
| **`VecUnary`** | `false`（1 op） | `SimdOp::to_payload()`（16-bit，含 `imm8`） | `src` | `0`（未使用） | `Splat8/16/32/64`（scalar→vec）、`Bitmask8/16/32/64`（vec→u32/u64）、`ShrU16/32/64Imm(imm8)`、`Shl16Imm(imm8)`、`AesImc`、`AesKeygenAssist(imm8)`、`VcvtPh2Ps`、`VcvtPs2Ph(imm8)` | `true` |
| **`VecBinOp`** | `false`（2 ops） | `SimdOp::to_payload()`（16-bit，含 `imm8`） | `lhs` | `rhs` | `BitAnd/Or/Xor`、`Add/Sub/Cmp/Min/Max`、`Pshufb`、`Palignr(imm8)`、`Perm2x128(imm8)`、`Pclmul*`、`AesEnc*`、`Pack*`、`Shl32(vec, scalar)` | `true` |
| **`VecOp3`** | `true`（`extra[a..a+b]`） | `SimdOp::to_payload()` | `extra_off` | `3` | `Sha256Rnds2(cdgh, abef, wk)` 及未来 3-op（如 `vpternlog`/`vblendvb`） | `true`（GVN 按 `extra[a..a+3]` 哈希，或显式跳过） |

**操作码与 Arity 一致性约束（P1 审计补全）**：
- 同步修正 [kfrc-body/src/body.rs:629](../../../crates/kfrc-body/src/body.rs#L629) `Simd128Op::arity()`：当前 `ShrU16Imm`/`Shl16Imm`/`ShrU32Imm`/`ShrU64Imm` 的 `arity()` 返回 **`2`**（与其 `is_unary_imm_shift()` 矛盾），须统一改为 **`1`** 并同步清理 `convert/calls.rs` 冗余哑参；`verify_sir` 仅需一行断言 `op.arity() == expected_arity(rec.op)` 即可保证 100% 一致；
- **显式处理非对称宽度与跨 Bank 向量指令**：`VecUnary(Splat*)`（GPR→Vec）、`VecUnary(Bitmask*)`（Vec→GPR）、`VecBinOp(Shl32)`（`(Vec, GPR)→Vec`）、`VecUnary(VcvtPh2Ps)`（`Vec128→Vec256`）与 `VecUnary(VcvtPs2Ph)`（`Vec256→Vec128`）输入输出类型或宽度不同。`verify_sir`、`isel/simd.rs` 与 `ra_bridge` 须分别按 `func.ty(op)` 与 `func.ty(dst)` 推导各操作数 `RegClass`，**绝不可假设输入输出宽度恒等**；
- **机器表示合法性矩阵（`op × width × target_features`）**：逻辑上的 `Vec128`/`Vec256`/`Vec512` 并不保证目标 CPU 支持每条操作（例如 [numeric.rs:117-142, 170-189](../../../crates/rustc_codegen_kfrc/src/convert/intrinsics/simd/numeric.rs#L117-L142) 对宽运算已有白名单与 128-bit 分块回退，而 [encode.rs:2517-2542](../../../crates/kfrc-cfg-x64/src/encode.rs#L2517-L2542) 对未支持的 512-bit 操作会直接 `unreachable!`）。由统一表驱动查询 `simd_legality(op, width_bits, effective_features)` 返回三态 **`Native` / `SplitToNarrower(128 | 256)` / `Reject`**，在 MIR 转换与 `verify_sir`/`verify_lir` 强制拦截（详见 [backend-wimmer-x64.md](backend-wimmer-x64.md) §2.4 合法性矩阵），确保任何非法 `(op, width, features)` 组合绝不流入 `encode.rs`。

**未初始化 / 全零宽向量常量**：
- 现状 `ConstData` 仅有 `Scalar(u128) | ZeroSized | SymbolAddress`，且 `build.rs:1462-1473` 与 `sroa.rs:1210-1219` 对未初始化纯 SSA 局部槽发 `Const(Scalar(0))` + `ValueFact::Const(0)`。
- 新增 `ConstData::VecZero`（或直接对 `TypeShape::Simd` 允许 `Const(ConstData::VecZero)`，`ValueFact::Unknown`），`isel` 直接发射 `vxorps`/`pxor`（Wimmer 侧归为 `RematKind::VecZero(RegClass)`，不占寄存器压力且可重物质化）。
- 非零 256/512-bit 向量常量继续沿用现有 `.rodata` `ByReference` + `Load(SymbolAddr)`，依靠 `AliasDomain::ReadOnlyConst` 自动被标准 LICM 外提。

### 1.3 复用 `Load` / `Store` 的全中端 `<= 16B` 雷区清单（P0 必改，共 12 处）

复用 `Opcode::Load` / `Opcode::Store` 读写 `Vec128/256/512` 能零重复代码获得 `path_mem`、`sroa`、`licm_bce`、`memcpyopt`、`alias` 支持，但**代码库深度审计共发现 12 处隐含 `<= 16B` 或旧 `SimdWide` 假设的必改点**，缺一即引发阻塞或静默误编译：

| # | 位置 | 现状问题 | 严重度 | 必改修复 |
| :-: | :--- | :--- | :---: | :--- |
| **1** | [build.rs:843-853](../../../crates/kfrc-cfg-ir/src/build.rs#L843-L853) `can_be_pure_ssa` | `if sa.size > 16 { return false; }` 排在 `if sem.is_vector(ty) { return true; }` **之前**，直接把所有 32B/64B 向量局部量强行踢进 `StackSlot`！ | **P0 阻塞** | 将 `if sem.is_vector(ty) && vec_width_bits(ty).is_some() { return true; }` 提至 `sa.size > 16` 之前 |
| **2** | [build.rs:2412-2480, 2613-2640](../../../crates/kfrc-cfg-ir/src/build.rs#L2412-L2480) `InlineAsm` | 仅对 `bytes <= 8 \|\| is_128_int` 走 SSA `Load`/`Store`，其余 `>8B` 走 `place_address(*p)` + `CopyBytes`；宽向量纯 SSA 化后无栈槽会直接失败 | **P0 崩溃** | 扩展为 `bytes <= 8 \|\| is_128_int \|\| is_vector`，允许纯 SSA `Vec128/256/512` 经临时槽无缝进出 `InlineAsm` |
| **3** | [summary.rs:1460-1471](../../../crates/kfrc-cfg-ir/src/summary.rs#L1460-L1471) `mem_access_bytes` | 对 `sa.size > 16` 落入 `sa.min(8)` 返回 **`8`**！ | **P0 误编译** | 若 `func.vec_width_bits(ty)` 返回 `Some(bits)`，返回 `(bits / 8) as u32`（16 / 32 / 64） |
| **4** | [forward/reduce.rs:1767-1779](../../../crates/kfrc-cfg-opt/src/forward/reduce.rs#L1767-L1779) `Store` 缓存失效 | 调用 `mem_access_bytes` 计算 `[w_start, w_end)`，若返回 8 则 32B/64B `Store` 漏失效 `+8..+64` | **P0 误编译** | 随 #3 自动修复，并补充 32B/64B 部分重叠 `Load`/`Store` 单元测试 |
| **5** | [forward/sroa.rs](../../../crates/kfrc-cfg-opt/src/forward/sroa.rs#L21-L25) / [L155](../../../crates/kfrc-cfg-opt/src/forward/sroa.rs#L155) / [L197-214](../../../crates/kfrc-cfg-opt/src/forward/sroa.rs#L197-L214) / [L391](../../../crates/kfrc-cfg-opt/src/forward/sroa.rs#L391) / [L1005-1015](../../../crates/kfrc-cfg-opt/src/forward/sroa.rs#L1005-L1015) | `single_reg_layout` 限 `<=16B`；`slot_acc` 限 `1\|2\|4\|8\|16`；**`s.size > 64` 卡死 `SlimAVX2<3>` 真实热点中的 192B `[Mask<__m256i>; 3]`（每 `Mask` 含 `lo/hi`）与 96B `(__m256i, __m256i, __m256i)` 元组**；L1005 对 `>8B` 要求精确 `ty == slot_ty` 会拒绝 `__m256i`↔`i8x32` `transmute` | **P0 阻塞验收** | `single_reg_layout` 支持 32B/64B `TypeShape::Simd`；`slot_acc` 允许 `32\|64`；递归纯 SIMD 聚合（数组/结构体/元组，覆盖 192B `[Mask<__m256i>; 3]` 与 96B 3-tuple）槽位上限放宽至 **`256B`**；对同总位宽 `TypeShape::Simd` 放行位兼容提升 |
| **6** | [summary.rs:1622-1630, 1748](../../../crates/kfrc-cfg-ir/src/summary.rs#L1622-L1630) `CanonView::word_class` & `inst_sig` | `word_class` 把所有 `>16B` 归到同一桶 `3` 误合并 `Vec256`/`Vec512`；L1748 `Opcode::Call` 只判断 `sa.size > 8 && sa.size <= 16` | **P0 误编译** | 拆分为 `3 => 32B Vec256`, `4 => 64B Vec512`, `5 => Other`；`ShapeKey::compute` 与 `inst_sig(Call)` 显式区分向量宽度 |
| **7** | [abi.rs:505-557](../../../crates/kfrc-cfg-ir/src/abi.rs#L505-L557) `VariantPayload`/`Field` + [L606-619](../../../crates/kfrc-cfg-ir/src/abi.rs#L606-L619) | 仅对 `sa.size <= 16 && off == 0` 发 `Copy`，32B/64B 单字段包装（如 `ControlFlow<Never, __m256i>`）会误走 64-bit `ExtractWord` 截断 | **P0 误编译** | 将 `dst_is_pair` 推广为 `dst_is_whole_copy`（包含 `sa.size <= 16` 或 `vec_width_bits(dst_ty).is_some()` 且 `off == 0`） |
| **8** | [eval.rs:18-31, 470-530](../../../crates/kfrc-cfg-ir/src/eval.rs#L18-L31) | `EvalValue` 仅含 `Scalar(u64)` / `Scalar128(u128)`，32B/64B `Load`/`Store` 静默截断为 8B | **P1 测试失真** | 扩展 `EvalValue::Vec256([u8; 32])` / `Vec512([u8; 64])` 并实现 3 个 `Vec*` 解释执行 |
| **9** | [loops/promote.rs:212-222](../../../crates/kfrc-cfg-opt/src/loops/promote.rs#L212-L222) `run_loop_scalar_promote` | `!matches!(sz, 1 \| 2 \| 4 \| 8)` 直接跳过 16/32/64B 向量循环存储提升 | **P1 性能缺口** | 放行 `TypeShape::Simd`（16/32/64B）循环累加器提升至循环头 `BlockParam` |
| **10** | [memcpyopt/copy_fwd.rs:321-405](../../../crates/kfrc-cfg-opt/src/memcpyopt/copy_fwd.rs#L321-L405) & [inplace_nrvo.rs:10](../../../crates/kfrc-cfg-opt/src/memcpyopt/inplace_nrvo.rs#L10) | `copy_fwd` 仅对旧 `SimdWide` 转发 32B/64B；`run_simd_wide_build_in_place` 是专为内存型 `SimdWide` 写的 ~180 行补丁 | **P1 清理/正确性** | `copy_fwd` 的 `Load`/`Store` 路径接入修复后的 `mem_access_bytes` 支持 32B/64B 转发，并**整体删除 `run_simd_wide_build_in_place`** |
| **11** | [loops/autovec.rs:96-103, 598-604](../../../crates/kfrc-cfg-opt/src/loops/autovec.rs#L96-L103) & [slp.rs:191](../../../crates/kfrc-cfg-opt/src/slp.rs#L191) | `autovec` 借 `[u8; 16]` 数组绕过 `legalize_i128` 并用 `ExtractWord` 提取累加器；`slp` 发射旧 `Opcode::Simd128` | **P1 清理** | 均迁移至一等 `TypeShape::Simd` + `VecBinOp`/`Load`/`Store` |
| **12** | [forward/cfg_simplify.rs:17-23](../../../crates/kfrc-cfg-opt/src/forward/cfg_simplify.rs#L17-L23) | `thread_empty_goto_blocks` 为 `LoopXmmPlan`/`LoopVecPlan` 硬编码保留 `Simd128`/`SimdWide` 空预头块 | **P1 清理** | Stage 2b 删除旧向量规划器后移除该特判（仅保留 LICM 所需的常规预头块保护） |

### 1.4 跨函数调用宽向量 ABI 与条件 `vzeroupper` 契约（P0 审查修正）

**审查发现（P0，跨后端实证反例）**：基线 [rustc_codegen_kfrc/src/abi.rs:231-243](../../../crates/rustc_codegen_kfrc/src/abi.rs#L231-L243) 与 [abi/vector.rs:7-15, 51-54](../../../crates/rustc_codegen_kfrc/src/abi/vector.rs#L7-L15) 在 rustc 已经给出 `Direct(SimdVector)` 或单向量 `Cast` **之后**强行将 32B/64B 向量改写为 `PassMode::Indirect`。在 Linux x86-64 SysV 定参 `extern "C"` 下，开启 AVX 的调用方实际按 `ymm0/ymm1` 传参、从 `ymm0` 取返回值（AVX-512 对应 `zmm0/zmm1` / `zmm0`）。若两边由不同后端（如 LLVM 与 `kfrc`）编译，强改 `Indirect` 会导致一边传寄存器、另一边解引用指针而直接崩溃；同时若盲目在 [encode.rs:1063-1070](../../../crates/kfrc-cfg-x64/src/encode.rs#L1063-L1070) 的 `ret`（或 `call`）前无条件发射 `vzeroupper`，又会截断活着的 `ymm`/`zmm` 返回值或参数的高位 lane！

**修订后的严格契约**：
1. **外部与间接调用边界严格服从 rustc `FnAbi`**：在 `abi/vector.rs` 中，对 rustc 选出的 32B/64B `Direct(SimdVector)` 及单向量 `Cast`，保留真实 **`PassMode::Vector { bytes: 32 }`（`ymm0..7` / `ymm0`）与 `PassMode::Vector { bytes: 64 }`（`zmm0..7` / `zmm0`）**，严禁在外部/导出/`extern` 或间接调用（函数指针/vtable）边界私自改写为 `Indirect`；
2. **私有间接约定仅限封闭内部调用**：仅当编译器能证明调用点与目标函数均属于本编译单元控制、非取址、且双方同步改写时，才允许使用私有 `Indirect` 传参（而在 Stage 2b Wimmer Bank 1 全面支持 `Vec256`/`Vec512` 寄存器后，内部调用同样可直接走 `ymm0..7`/`zmm0..7`，消除双套约定分歧）；
3. **活跃寄存器感知的 `vzeroupper`**：
   - `call` 之前：仅当本函数 `uses_wide_vec` **且被调签名无任何活 `ymm`/`zmm` 参数**（且目标可能使用 legacy SSE）时才发射 `vzeroupper`；若存在 `PassMode::Vector { bytes: 32 | 64 }` 实参，严禁在 `call` 前清零高位；
   - `ret` 之前：仅当本函数 `uses_wide_vec` **且返回值不是 `PassMode::Vector { bytes: 32 | 64 }`** 时才发射 `vzeroupper`；若经 `ymm0`/`zmm0` 返回宽向量，严禁在 `ret` 前发射 `vzeroupper` 截断高 128/384 位；
4. **真正的 `PassMode::Indirect` / `sret` 路径**：对 rustc 本身已判定为 `Indirect`（如栈溢出参数、大聚合、显式 `sret`）的 `TypeShape::Simd`，`build.rs` 发射 `Load(param_ptr) -> Vec` / `Store(sret_ptr, val: Vec)`（而非 `CopyBytes`），使其在内联后能被 `Post-Inline SROA` / `LoadElimReducer` 零残留转发。

---

## 2. 编译期隔离的 `Sir` / `Lir` 边界规范（Stage 3）

### 2.1 编译期类型隔离、`InstTable` 封装与跨 Crate 密封构造协议

**审计修复（P0 + 细粒度审查 Dim 2.4/4.1）**：
1. `SirFunction` / `LirFunction` 定义在 `kfrc-cfg-ir`，而 `lower_sir_to_lir` 位于外部 crate `kfrc-cfg-opt::lowering`，Rust 的 `pub(crate)` 不能跨 crate 构造 `LirFunction`；同时 `post_lir` 与 `kfrc-cfg::program`（`MergeFunctions`/`FastPathSplit`）还需要可变修改 `LirFunction`；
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
    /// 唯一跨 Crate 构造门：内部强制通过 `verify_lir`（release 可经 `seal_verified` +
    /// `debug_assert!(verify_lir(&data).is_ok())`），绝不允许未降级 S-IR 绕过。
    pub fn try_seal(data: FunctionData) -> Result<Self, VerifyError> {
        verify_lir_data(&data)?;
        Ok(Self(data))
    }

    /// 供 `post_lir` / `MergeFunctions` / `FastPathSplit` 进行受控原地变更，
    /// 闭包退出时在 `KFRC_VERIFY=1` 或 debug 模式下自动复验 `verify_lir`。
    pub fn mutate_lir<R>(&mut self, f: impl FnOnce(&mut FunctionData) -> R) -> R { ... }
}

// 唯一公开降级入口：定义在 kfrc-cfg-opt::lowering（直接零分配查询 &RecordedTypes，不再在生产主路径构造丢弃式 TrackedQueryOracle）
pub fn lower_sir_to_lir(sir: SirFunction, summaries: &HashMap<String, FunctionSummary>) -> LirFunction;
```

- **类型隔离边界的诚实界定（审查修订）**：因为 `SirFunction`、`LirFunction` 与共享 16B `Opcode` 同处 `kfrc-cfg-ir`（避免为只读视图再拆一套重复 IR 存储 crate），`kfrc-cfg-x64` 在词法上仍可见 `kfrc_cfg_ir::SirFunction` 与共享 `Opcode` 枚举，**并不宣称字面上的符号不可见**。实际由类型系统与校验器共同强制的两条硬保证为：
  1. **编译期入口类型安全**：`kfrc-cfg-x64` 的所有公开入口仅接受 `&LirFunction`（绝不接受 `&SirFunction` 或裸 `&FunctionData`），且 `kfrc-cfg-x64` 不依赖 `kfrc-cfg-opt`；
  2. **经校验的唯一封口门**：`LirFunction` 的内部 `FunctionData` 字段私有，只能通过 `LirFunction::try_seal`（强制经 `verify_lir_data` 拒绝一切高阶 S-IR 操作码）构造，并通过 `LirFunction::mutate_lir` 在 `debug`/`KFRC_VERIFY=1` 下闭环复验；
  - *（可选增强权衡：若未来确有字面符号不可见需求，可将 `LirFunction` 只读视图单独抽成 `kfrc-cfg-lir`，使 `kfrc-cfg-x64` 彻底不依赖 `SirFunction`。）*
- 原 [kfrc-cfg-x64/src/isel/mod.rs:20](../../../crates/kfrc-cfg-x64/src/isel/mod.rs#L20) 引用的 `SYSV_ARG_REGS` / `SYSV_RET_REGS` 随迁移归位 `kfrc-cfg-x64`，避免产生 `x64 -> opt` 反向依赖。

### 2.2 审计后的精确 S-IR / L-IR 操作码归属表

| 操作码组 | L1 `Sir` | L2 `Lir` | `lower_sir_to_lir` 降级动作与审计修订说明 |
| :--- | :---: | :---: | :--- |
| 标量/浮点算术、比较、`Cast`、`Switch`、`Call`、`CallIndirect`、`InlineAsm`、`SlotAddr`/`FieldAddr`/`IndexAddr`、`CopyBytes`、`IntIntrinsic`/`FloatIntrinsic`、`CheckedBinOp` | ✅ | ✅ | 共享核心（`CheckedBinOp` 有意保留在 L2 以直选单指令 `MInst::AluOverflow`） |
| **`Load` / `Store`（含 `Vec`）、`VecUnary` / `VecBinOp` / `VecOp3`** | ✅ | ✅ | 一等 SSA 向量贯穿 L1/L2，彻底废弃旧内存型 `SimdWide` 与 `Simd128` |
| `MakeVariant` / `Discriminant` / `VariantPayload` / `Field` / `MakeSlice` / `SlicePtr` / `SliceLen` | ✅ | ❌ | 沿用现有 `abi.rs` 降级；**修正**：`MakeVariant` 不再遗留未降级的 `MakeAggregate`，且 `VariantPayload`/`Field` 修复 32B/64B 截断 |
| **`UpdateField`**（原计划遗漏！） | ✅ | ❌ | **新增降级**：此前在 `abi.rs` 与 `isel` 两边均缺失（静默丢弃！）；在 `abi_lower.rs` 降级为 2-word `PackWords(ExtractWord, new_val)` 或槽位写入 |
| **`MakeAggregate`** | ✅ | ❌ | **按 rustc Layout / ABI 精确分类降级（审查修正）**：**绝不能仅按非 ZST 字段个数决定 `PackWords`**（反例：`#[repr(C)] { a: u32, b: u32 }` 仅 8B、字段偏移 `0/4`，而 [isel/inst.rs:1058-1063](../../../crates/kfrc-cfg-x64/src/isel/inst.rs#L1058-L1063) 的 `PackWords` 会按两个 64-bit 机器字打包！）。沿用 [build.rs:834-880](../../../crates/kfrc-cfg-ir/src/build.rs#L834-L880) 布局判定：`size == 0` → `Const(ZeroSized)`；经确认的单标量 0 偏移全覆盖布局 → `Copy`；**仅当 rustc 布局确为 2-word `ScalarPair`（字段偏移精确为 `(0, 8)` 且各自匹配字宽）时才发 `PackWords`**；其余一切紧凑子字布局（如 `{ u32, u32 }`）、带填充布局及 `>=3` 字段聚合一律降为 `StackSlot` + 精确偏移字段 `Store`（顺便修复现 [isel/inst.rs:2066-2097](../../../crates/kfrc-cfg-x64/src/isel/inst.rs#L2066-L2097) 仅按两字保留前两字段、漏掉 `>=3` 字段及紧凑子字偏移的问题） |
| **`BoundsCheck`** | ✅ | ❌ | **中块 CFG 切分降级**：拆为 `BinOp(Lt, idx, len)` + `Branch(cont_bb, shared_trap_bb)`（见 §2.3），同时根治当前 `isel/inst.rs:1047-1057` 只 `CmpRR` 漏发 trap 的现存 bug |
| **`HeapAlloc` / `HeapFree`** | ✅ | ❌ | **保留完整 `Layout(size, align)`（P0 审查修正）**：基线 [build.rs:2691-2711](../../../crates/kfrc-cfg-ir/src/build.rs#L2691-L2711) 遇到三参 `__rust_dealloc(ptr, size, align)`（Rust 1.94.1 `alloc::alloc::__rust_dealloc` 签名）时丢弃了第 3 参数 `align`，导致 [isel/inst.rs:2114-2124](../../../crates/kfrc-cfg-x64/src/isel/inst.rs#L2114-L2124) 只传两参；同时 [loops/mod.rs:216-232](../../../crates/kfrc-cfg-opt/src/loops/mod.rs#L216-L232) Perceus 堆块复用仅比对 `size` 未核验 `align`（会把 8B 对齐的 64B 块误复用到 64B 对齐请求！）。**修复**：`HeapFree` 改为 `uses_extra_slice = true` 完整保存 `[ptr, size, align]`（若 `align` 不可用/非标量则保留原 `Call(__rust_dealloc)` 不降为 `HeapFree`），`abi_lower` 无损降级为三参 `Call(__rust_dealloc(ptr, size, align))` 与两参 `Call(__rust_alloc(size, align))`；同步要求 `loops/heap_opt.rs` Perceus 复用严格核验 **`old_size == new_size && old_align == new_align`**（满足 `GlobalAlloc` 精确 `Layout` 匹配契约），并删去 `isel` 中的对应分支 |
| `Escape` / `Assume` | ✅ | ❌ | **已在 [abi.rs:560-565](../../../crates/kfrc-cfg-ir/src/abi.rs#L560-L565) 擦除**；仅需删除 `isel/inst.rs:2126` 死分支并在 `verify_lir` 禁止残留 |
| **`ExtractWord` / `PackWords`**（原计划矛盾修订！） | ⚠️ 受控 | ✅ | **现状审计**：当前有 5 处 S-IR 生产者（`build.rs` ScalarPair、`sroa.rs` 16B 对拆、`path_mem.rs` 16B 折叠、`autovec.rs`、`legalize.rs` i128）。**明确决策**：`legalize.rs` 迁入 `lowering/`，`autovec.rs` 改用 `Vec*`；`ExtractWord`/`PackWords` 仍允许作为低层标量对（ScalarPair）共享原语存在，但**绝不**用于替代 32B/64B 向量或高阶枚举，由 `verify_sir` 校验其仅用于 `<=16B` 标量对 |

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
  1. **`lir_cleanup`（1 趟 RPO 线性扫）**：合并 `Copy`/`ExtractWord(PackWords)` 链折叠 + 2-way `Switch→Branch` + `legalize_i128` 死半字消除（100% 保留 `((a as u128 * b as u128) >> 64) as u64` 死低 64 位消除）+ 调用与 S-IR 共享的 `dead_slot_dse`（删 [abi.rs:835](../../../crates/kfrc-cfg-ir/src/abi.rs#L835) 重复实现）；
  2. **`cleanup_layout_cfg`**：复用 `branch_elim` 的空块穿透与线性块合并；
  3. **`fsched`**：`sink_constants` + `sink_increments` + 列表调度（顺手调度 `abi_lower`/`legalize_i128` 新指令，**直接删除 [abi.rs:725-833](../../../crates/kfrc-cfg-ir/src/abi.rs#L725-L833) `sink_single_use_constants` 重复实现**）。

经 `lower_sir_to_lir` → 3 步 `post_lir` 后的 `LirFunction` 依次流经：
1. `kfrc-cfg::program` 模块级 L-IR 优化：`merge_parameterized_functions`（`ShapeKey`/`CanonView`）与 `run_module_fastpath`；
2. `kfrc-cfg-x64`：纯 `isel` → `Wimmer` → `post_ra` → `encode`。
