# `cfg v2` 隐式类型系统不变量与历史暗桩清雷附录

> **定位**：本文档沉淀针对基线 `main @ 82b2a3a` 全仓 4 轴机械扫查（隐式类型/宽度、Bank-0/Bank-1/`Float`、`Opcode`/`MInst` `_ => {}` 通配符、前端/后端/LTO 历史 hack）确认的**基线问题（L1–L40）**与**显式化类型校验规范**；[L41–L53](#type-contracts) 是后续审查补出的阶段契约，其中包含设计风险和静态推导，不全是已复现故障。它作为主设计文档的独立清雷清单，不增加主架构复杂度，只在切入对应 Stage 时按表逐项清零并固化为回归测试。

---

## 1. 显式化“隐式类型系统”：`verify_sir` / `verify_lir` 硬不变量规范

基线 [verify.rs](../../../crates/kfrc-cfg-ir/src/verify.rs#L29-L321) 当前遗漏了大量类型、Bank、索引与标志位校验，导致许多现网误编译潜伏到 `isel` 或运行时才炸出。`cfg v2` 在 Stage 2a–3 分步将以下 **6 类隐式契约**硬编码进 `verify_sir` / `verify_lir`（`KFRC_VERIFY=1` 可提前逐步检查；release 交给 isel 的最终 L-IR 必须无条件通过）：

1. **表索引与切片越界（防 panic）**：
   - 补齐 `verify_function_strict`（L263–297）漏检的 `SymbolAddr`/`TlsAddr`（`symbols.len()`）、`CallIndirect`（`indirect_abis.len()`）、`IntIntrinsic`（`intrinsics.len()`）；
   - 所有 `extra_slice(rec.a, rec.b)`、`edge_arg_slice(t.args)` 与 `TyId`（`ty.0 < func.types.total_len()`）的越界均返回 `VerifyError` 而非 panic；跨表 `TyId` 另按 L47 经 owner 导入；
   - 校验 `decode_binop`/`decode_unop`/`decode_cast`/`decode_float_intrinsic`/`SimdOp::from_payload` 判别值合法。
2. **CFG 与参数安放不变量**：
   - `BlockId(0).params.is_empty()`；`Opcode::Param` / `Opcode::BlockParam` 严禁出现在 `block.insts` 中；
   - `Param.aux == pi`、`BlockParam.aux == pi && BlockParam.a == bb.0`、`param_values.len() == param_tys.len()`；
   - `Switch` 禁止重复 case key；校验覆盖不可达块或要求进入校验前已清理死块。
3. **显式 Bank / 表示契约（根治 Stage 2a/2b 跨 Bank 污染）**：
   - 将每个纯 SSA `TyId` 映射为唯一 `ValueRepr`：`IntGpr`（标量整数/指针/1–8B 非浮点 ADT）、`ScalarPairGpr`（9–16B 非向量标量对/枚举，规范位于 Bank 0 双 GPR）、`FloatBank1(32 | 64)`、`VecBank1(128 | 256 | 512)`、`Zst`；
   - **禁止跨 Bank 裸 `Opcode::Copy` 与 `BlockParam`/边实参类型失配**：`Copy(src) -> dst`、所有 `Terminator` 边实参 `arg -> target_param` 与 `Return(Some(v)) -> return_ty` 须先满足 L41 的语义类型或 L-IR 搬运契约；同一 `ValueRepr` 族仅是必要条件（`IntGpr ↔ FloatBank1`、`ScalarPairGpr ↔ VecBank1(128)` 必须显式经过 `Cast(Transmute)`，绝不允许裸 `Copy` 或 `ExtractWord(PackWords)` 跨 Bank 折叠！）；
   - **`PackWords` / `ExtractWord` 唯一合法域**：仅用于 `ScalarPairGpr`（`<=16B` 非向量），禁止操作 `Vec128/256/512`；当 `PackWords` 接收 `FloatBank1` 或 `ExtractWord` 产出 `FloatBank1` 时，由 `isel` 自动插 `MovFromXmm`/`MovToXmm` 维持 pair 本身规范在 Bank 0。
4. **IEEE-754 `Float` 事实隔离**：
   - `TypeShape::Float` 值在 `ValueFact` 中禁止携带 `UnsignedRange` 或 `NonNull`（`lattice.rs` 与 `summary.rs::join_return_facts` 对 `Float` 仅保 `Unknown` 或在消费者统一校验 `scalar_int_info`）；
   - 明确拒绝未实现的 `TypeShape::Float { bits: 16 | 128 }`（在前端 `convert/types.rs` 与 `verify_sir` 显式报错，绝不静默落入整型 ALU 或 `f64` 指令）。
5. **`inst_flags` 唯一真值约定**：
   - **`PINNED`**：所有可 trap 指令（含 `BinaryOp::{Div, Rem, DivExact}`、`CheckedBinOp`、`BoundsCheck`、`InlineAsm`、`HeapAlloc`/`HeapFree`、`Fence`）必须标 `PINNED`；
   - **`SIGNED`**：统一 `Opcode::Cast` 与 `Opcode::BinOp` 约定——`BinOp` 对全部有符号 `Div`/`Rem`/`DivExact`/`Shr`/`Cmp` 强制 `rec.is_signed() == operand_is_signed`；`Cast` 不再双标（统一由源/目标 `TyId` 决定，或清零 `Cast.flags` 中的 `SIGNED` 位避免 `GvnKey`/`ShapeKey` 虚假失配）。
6. **`verify_lir` 专属特征门禁**：
   - `simd_legality(op, width, func.target_features)` 仅在 `verify_lir` 强制拦截（不在内联前 `verify_sir` 拦截，保护 `httparse` `#[inline(always)]` AVX2 helper）。

---

## 2. 五大类历史暗桩清单（均已源码核实）

### Group 1：`Float` / IEEE-754 现网误编译（7 处）与 Stage 2a Bank-1 阻断项（7 处）

| # | 位置（`82b2a3a`） | 现网 / 迁移问题 | 归属阶段 & 必改修复 |
| :-: | :--- | :--- | :--- |
| **L1** | [loops/autovec.rs:794-839, 887-920](../../../crates/kfrc-cfg-opt/src/loops/autovec.rs#L794-L839) | Pattern 2 仅查 `mem_access_bytes ∈ {1,4,8}` 未排除 `Float`，把 `&mut [f32]`/`&mut [f64]` 的 `Add`/`Sub` 循环静默向量化成整型 `paddd`/`paddq`/`psubd`/`psubq`（`1.0 + 1.0 → 4.49e307`）！ | **Stage 1（现网 P0）**：要求 `func.scalar_int_info(elem_ty).is_some()` 严格排除 `TypeShape::Float` |
| **L2** | [forward/path_mem.rs:60-124, 166-205, 261-365](../../../crates/kfrc-cfg-opt/src/forward/path_mem.rs#L60-L124) | `PathFacts` 无 `Float` 守卫且浮点比较 `is_signed() == false`：① `record_false` 翻转 `Lt→Ge` 删除 `NaN` 分支；② `x != 0.0` 走无符号规则把 `-5.0 > 0.0` / `NaN > 0.0` 折成 `true`；③ `max_u_of` 按原始 IEEE-754 位序把 `if x < 1.0 { x < -1.0 }` 折成 `true` | **Stage 1（现网 P0）**：`record_true`/`record_false`/`eval_cmp` 入口遇 `TypeShape::Float` 直接跳过 |
| **L3** | [forward/reduce.rs:1335-1410](../../../crates/kfrc-cfg-opt/src/forward/reduce.rs#L1335-L1410) | `Select(a < b, 0, 1)` 无 `Float` 守卫翻成 `a >= b`（破坏 `NaN`）；L1338–1350 未检 `scalar_int_info(ty)` 对 `Select(c, from_bits(1), 0.0)` 错发 `Cast(IntToInt) -> f32` | **Stage 1（现网 P0）**：`Select` 比较翻转排除 `Float` 操作数；`Cast(IntToInt)` 折叠要求 `scalar_int_info(ty).is_some()` |
| **L4** | [forward/cfg_simplify.rs:485-583](../../../crates/kfrc-cfg-opt/src/forward/cfg_simplify.rs#L485-L583) | `thread_variant_branch_blocks` 对浮点 `Eq`/`Ne` 用裸 `u64` 位相等与 `is_arg_nonzero` 折叠（`-0.0 == +0.0` 折成 `false`、`NaN == NaN` 折成 `true`） | **Stage 1（现网 P0）**：`JoinTest::ScalarCmp` 排除 `TypeShape::Float` |
| **L5** | [summary.rs:838-908](../../../crates/kfrc-cfg-ir/src/summary.rs#L838-L908) + [forward/mod.rs:1612-1705](../../../crates/kfrc-cfg-opt/src/forward/mod.rs#L1612-L1705) | `FastExitRule` 未排除 `Float` 且假设 `x == x -> true`、`u64` 位序（`f(NaN, NaN)` 误删调用、`g(-2.0)` 满足 `x > 1.0`、`h(-0.0)` 误走 `x != 0.0`）；且 `FastExitCmp::eval` 未符号扩展窄有符号整型 `i8`/`i16`/`i32` | **Stage 1（现网 P0）**：`compute_fast_exit_rule` 仅接受 `scalar_int_info` 参数，并按真实位宽符号扩展 `i8`/`i16`/`i32` |
| **L6** | [forward/sroa.rs:4-27, 923-931, 1001-1045](../../../crates/kfrc-cfg-opt/src/forward/sroa.rs#L4-L27) + [abi.rs:598-621](../../../crates/kfrc-cfg-ir/src/abi.rs#L598-L621) + [reduce.rs:26, 2557-2573](../../../crates/kfrc-cfg-opt/src/forward/reduce.rs#L26) | `single_reg_layout` 把 `u64`/`f64`（`u32`/`f32`）视作同布局用裸 `Opcode::Copy` 转发；`reduce.rs:26` 消掉 `Copy` 后下游 `BinOp(Add)` 看到 `TypeShape::Int` 误发整型 `addq`（Stage 2a 更直接触发跨 Bank `BlockParam` 崩溃！） | **Stage 2a（现网 P0）**：`single_reg_layout` 区分 `is_float`；禁跨 Bank 裸 `Copy` 转发/折叠，跨 Bank 一律发 `Cast(Transmute)` |
| **L7** | [summary.rs:1622-1753, 1980-1999, 2420-2437](../../../crates/kfrc-cfg-ir/src/summary.rs#L1622-L1753) | ① **现网 P0**：`inst_type_sig(Cast)` 只哈希无符号 `IntToInt` 掩码，把 `fn(&f64, &mut i64)` 与 `fn(&f64, &mut u64)` 静默合并；② `word_class` 未区分 `f32`/`f64` 与 `u32`/`u64`；③ `merge_parameterized_functions` 把 `Float` 常量洞写成 `PassMode::Direct`（GPR！） | **Stage 2a（现网 P0）**：`inst_type_sig(Cast)` 完整区分 `CastKind`/源目标有符号性与浮点位宽；`word_class` 独立分出 `Float32`/`Float64`；`Float` 常量洞走 `DirectScalar(is_float: true)` 或排除合并 |
| **L8** | [isel/inst.rs:64-306](../../../crates/kfrc-cfg-x64/src/isel/inst.rs#L64-L306) | `Cast(Transmute)`/`Copy`/`Opaque` 对 `u32↔f32`、`u64↔f64`、`f32→i32/u32/u16/u8`、`u128↔Vec128` 零拷贝别名或直接在 Bank-1 `VReg` 发 GPR `Mov32`/`Shl`/`Sar`/`And` | **Stage 2a / 2b**：显式区分 Bank 0 ↔ Bank 1 转换（`MovToXmm`/`MovFromXmm`/`MovHi*`），同 Bank `Copy`/`Opaque` 用 `MovXmm`/`MovVecWide` |
| **L9** | [isel/inst.rs:694-714, 1116-1188](../../../crates/kfrc-cfg-x64/src/isel/inst.rs#L694-L714) | `UnaryOp::Neg` 与 `FloatIntrinsic::{Abs, CopySign}` 直接在 Bank-1 `Float` `VReg` 上发 GPR `Xor`/`And`/`Shl`/`Shr`/`Or` | **Stage 2a**：在 XMM 域实现（`xorps`/`xorpd`/`andps`/`andpd`）或显式经 `MovFromXmm`→GPR→`MovToXmm` |
| **L10** | [isel/inst.rs:761-810](../../../crates/kfrc-cfg-x64/src/isel/inst.rs#L761-L810) + [isel/block.rs:369-388](../../../crates/kfrc-cfg-x64/src/isel/block.rs#L369-L388) + [isel/simd.rs:61-107](../../../crates/kfrc-cfg-x64/src/isel/simd.rs#L61-L107) | `Select` 与 `fused_select_cmps` 未检结果类型，对 Bank-1 `Float`/`Vec` 结果无条件发 GPR 专属 `MInst::CMov`（x86-64 XMM/YMM/ZMM 无 `cmov`！） | **Stage 2a / 2b**：`fused_select_cmps` 排除 Bank-1 结果；Bank-1 `Select` 经分支/掩码 blend 降级 |
| **L11** | [isel/inst.rs:15-21, 351-383, 969, 1043, 1231-1272](../../../crates/kfrc-cfg-x64/src/isel/inst.rs#L15-L21) + [isel/mod.rs:265-272](../../../crates/kfrc-cfg-x64/src/isel/mod.rs#L265-L272) + [isel/block.rs:1712-1735](../../../crates/kfrc-cfg-x64/src/isel/block.rs#L1712-L1735) | ① `Const` 把 `Float` 塞进 GPR `remat_consts`；② IR `LoadFloat`/`StoreFloat` 对 `f32` 须发 **4B `movss`**（`GapResolver` spill 槽发 **8B `movsd`**，`peephole` 按 4/8B 失效）；③ `BlockParam`/`ParallelCopy` 全按 GPR 编且给 `Vec128` 误分 `val_to_vreg_hi`；④ 7 个合成 libm `CallDirect`（`fmod`/`floor`/`ceil`/`trunc`/`round`/`rint`/`fma`）无 `FnAbi`，Wimmer 漏挂 `xmm0..2` 固定约束 | **Stage 2a / 2b**：零浮点走 `RematKind::VecZero(Float)`、非零浮点不入 GPR `remat_consts`；`LoadFloat`/`StoreFloat` 区分 4B/8B；`ParallelCopy` 感知 Bank 0/1、`val_to_vreg_hi` 排除 `vec_width_bits`；为 7 个合成 libm 调用显式附带 XMM 固定约束 |
| **L12** | [build.rs:239-287, 871-913](../../../crates/kfrc-cfg-ir/src/build.rs#L871-L913) + [isel/inst.rs:1058-1102](../../../crates/kfrc-cfg-x64/src/isel/inst.rs#L1058-L1102) + [rustc_codegen_kfrc/src/abi.rs:244-252](../../../crates/rustc_codegen_kfrc/src/abi.rs#L244-L252) + [abi/vector.rs:31-58](../../../crates/rustc_codegen_kfrc/src/abi/vector.rs#L31-L58) | `Option<f64>`/`(f64, f64)` 经 `PackWords`/`ExtractWord` 混传 Bank 0/1；透明封装 `struct Meters(f64)` / `struct Wrap(__m256i)` 在 IR 为 `TypeShape::Adt`（Bank 0）却按 `xmm0`/`ymm0`（Bank 1）传递 | **Stage 2a / 2b**：`PackWords`/`ExtractWord` 遇 `Float` 自动 `MovFromXmm`/`MovToXmm` 保持 pair 在 Bank 0；透明 `Adt` 在入口/调用/返回桥接 `Adt ↔ Bank 1`（`build.rs:289` 同步处理 `PassMode::Vector` `Adt`） |
| **L13** | [lattice.rs:441-452, 787-793](../../../crates/kfrc-cfg-opt/src/lattice.rs#L441-L452) + [summary.rs:910-944](../../../crates/kfrc-cfg-ir/src/summary.rs#L910-L944) + [loops/unroll.rs:767](../../../crates/kfrc-cfg-opt/src/loops/unroll.rs#L767) | `lattice` 与 `join_return_facts` 对 `Float` 常量产出 `UnsignedRange`/`NonNull`；**`lattice.rs:787-793` 另有一份硬编码 128-bit `Bitmask*` 上界**（256/512-bit 掩码截断！）；`unroll.rs:767` 缺 `!Float` 守卫 | **Stage 1 / 2b**：`eval_inst_lattice`/`join_return_facts` 排除 `Float`；`lattice.rs:787` 按 `vec_width_bits / lane_bits` 算 `Bitmask*` 上界；`unroll.rs:767` 补 `scalar_int_info` 守卫 |

---

### Group 2：隐式布局、跨 Crate `TypeTable` 与 SysV ABI / 窄整数暗桩（8 处）

| # | 位置（`82b2a3a`） | 现网 / 迁移问题 | 归属阶段 & 必改修复 |
| :-: | :--- | :--- | :--- |
| **L14** | [forward/inline.rs:547-650](../../../crates/kfrc-cfg-opt/src/forward/inline.rs#L547-L650) + [kfrc-body/src/oracle.rs:482-560, 699-702](../../../crates/kfrc-body/src/oracle.rs#L482-L560) | **跨 Crate Soundness Bug**：`remap_ty` 只拷 `aggregates`/`enums`/`semantic_discriminants`，**静默丢弃 `unions` 与 `maybe_uninit`**（让 `is_union` 翻成 `false`、`is_product` 翻成 `true`，SROA/LoadElim 把 union 重叠字段当独立字段误优化！），并漏拷 `abi_pairs`/`scalar_validity`/`unsized_types`/`thin_unsized`/`static_slice_tails`/`ordering`/`semantic_inhabited_variants`；且 `RecordedTypes` 多处查询对 base `TyId` 早退忽略 overlay | **Stage 2b（现网 P0）**：`remap_ty` 完整拷贝全部 `RecordedTypes` 字段并递归重映射 `abi_pairs`/`TypeShape::Simd.element`；统一 `RecordedTypes` overlay 查表回退语义 |
| **L15** | [abi.rs:491-523, 543-558](../../../crates/kfrc-cfg-ir/src/abi.rs#L491-L523) + [summary.rs:871](../../../crates/kfrc-cfg-ir/src/summary.rs#L871) + [reduce.rs:2563](../../../crates/kfrc-cfg-opt/src/forward/reduce.rs#L2563) + [devirt.rs:247](../../../crates/kfrc-cfg-opt/src/devirt.rs#L247) | ① `VariantPayload` 对 16B Niche 枚举（`Option<&str>`、`Option<&[u8]>`）误发 `ExtractWord(1)` 丢掉首字段指针；② `Field` 忽略字节偏移 `off` 直接把**逻辑字段号 `rec.aux`** 传给 `ExtractWord(rec.aux)`（破坏重排结构体 `struct { a: u8, b: u64 }` 与前置 ZST `struct(PhantomData<T>, u64)`）；③ `FastExitRule`/`reduce.rs`/`devirt.rs` 同样混淆逻辑 `Field` 号与物理 `ExtractWord` 字号 | **Stage 3（现网 P0）**：按真实 `field_offset(src_ty, variant, idx)` 与 Niche 编码降级；所有折叠仅在精确验证偏移 `(0, 8)` 后才把 `ExtractWord` 映射到 `MakeAggregate` 字段 |
| **L16** | [forward/path_mem.rs:847-888](../../../crates/kfrc-cfg-opt/src/forward/path_mem.rs#L847-L888) | `try_fold_rodata_load` 对 16B 枚举用 `read_le(off, tag_sz)` **清零 `[tag_sz..8]` 的首 payload**（破坏 `enum E { A(u32, u64), B(u8) }`）；且把 16B `Vec128` `.rodata` 错折成 2-GPR `PackWords` | **Stage 2b（现网 P0）**：读完整 8B `w0`（或精确按布局拼接），并排除 `vec_width_bits(ty).is_some()` / `is_vector(ty)` |
| **L17** | [isel/inst.rs:1910-2061](../../../crates/kfrc-cfg-x64/src/isel/inst.rs#L1910-L2061) + [isel/block.rs:68-173, 419-428, 1226](../../../crates/kfrc-cfg-x64/src/isel/block.rs#L68-L173) + [isel/xmm.rs:762-821](../../../crates/kfrc-cfg-x64/src/isel/xmm.rs#L762-L821) | ① `CallIndirect` 漏 `PassMode::Cast` 浮点返回（读 `rax`/`rdx` 而非 `xmm0`/`xmm1`）；② `Cast`/`ScalarPair` 第 9+ 浮点偷 GPR 且 2-lane 聚合在边界半寄存器半栈违背 SysV psABI；③ `block.rs:1226` `ScalarPair` 浮点返回漏 `vreg_hi_or_zero`；④ `can_sibling_tco` 漏检 `callee.abi.ret == self.func.abi.ret` | **Stage 2a（现网 P0）**：四处同步修齐，遵循 SysV psABI §3.2.3 all-or-nothing 规则 |
| **L18** | [rustc_codegen_kfrc/src/abi.rs:247,265](../../../crates/rustc_codegen_kfrc/src/abi.rs#L247) + [isel/block.rs:286-301](../../../crates/kfrc-cfg-x64/src/isel/block.rs#L286-L301) + [isel/inst.rs:1866-1897, 2028-2059](../../../crates/kfrc-cfg-x64/src/isel/inst.rs#L1866-L1897) | 含 `i32`/`u32` 的 `PassMode::Pair`（如 `(i32, u64)`）与 `Direct` `Adt(i32)` 跳过 64-bit 符号/零扩展规范化，与 LLVM 跨后端调用高 32 位脏数据冲突 | **Stage 1 / 2a（现网 P0）**：让含 32-bit 整数的 2-scalar 对走 `ScalarPair`（或显式规范化），对单标量透明 `Adt` 穿透底层整数位宽做规范化 |
| **L19** | [lattice.rs:673-714, 1017-1024](../../../crates/kfrc-cfg-opt/src/lattice.rs#L1017-L1024) + [isel/inst.rs:223-237](../../../crates/kfrc-cfg-x64/src/isel/inst.rs#L223-L237) | `NonZeroI32`/`NonZeroI16`/`NonZeroI8` 及负值 `#[repr(i8)]` 枚举（以符号扩展 `0xFFFF_FFFF_FFFF_FFFF` 存 GPR）被 `lattice_from_type` 误标 `UnsignedRange { min: 1, max: u32::MAX }`，导致 `transmute::<NonZeroI32, u32>` 跳过 `Mov32` 零扩展 | **Stage 1（现网 P0）**：`lattice_from_type` 仅对底层为**无符号**整数/指针的类型发 `UnsignedRange`，有符号 `NonZeroI*`/有符号枚举只发 `NonNull` 不发无符号上界 |
| **L20** | [convert/intrinsics/simd/numeric.rs:407-412](../../../crates/rustc_codegen_kfrc/src/convert/intrinsics/simd/numeric.rs#L407-L412) + [convert/types.rs:223-225](../../../crates/rustc_codegen_kfrc/src/convert/types.rs#L223-L225) | ① `simd_cast`/`simd_as` 对浮点 lane 硬编码 `CastKind::IntToInt`（所有 `f32x4↔i32x4` / `f32x4↔f64x4` 变成位截断）；② `f16`/`f128` 无拒绝门禁，静默落成整型 GPR ALU 或 `f64` 指令 | **Stage 1 / 2b（现网 P0）**：`simd_cast` 按源/目标类型分派 `FloatToInt`/`IntToFloat`/`FloatToFloat`；`convert/types.rs` 与 `verify_sir` 显式拒绝 `f16`/`f128` 直到完整支持 |
| **L21** | [module_opt.rs:1108-1121](../../../crates/kfrc-cfg-opt/src/module_opt.rs#L1108-L1121) + [loops/promote.rs:237-257](../../../crates/kfrc-cfg-opt/src/loops/promote.rs#L237-L257) | ① `fastpath` 判 16B 向量依赖 `is_vector`，会误把 `nominal: None` 的合成 `TypeShape::Simd` 标成 2-GPR `Pair`；② `promote.rs` 对 1/2/4B 同宽 ADT 未宽化为中性无符号整型，会给 `None` 伪造 `NonZeroU32` 合法性 | **Stage 2b / 4**：`fastpath` 改用 `vec_width_bits(ty).is_some()`；`promote.rs` 对 1/2/4B 混合 ADT 同样宽化为 `u8`/`u16`/`u32` |

---

### Group 3：Alias / Escape / Side-Effect 与 `_ => {}` 通配符吞语义暗桩（9 处）

| # | 位置（`82b2a3a`） | 现网 / 迁移问题 | 归属阶段 & 必改修复 |
| :-: | :--- | :--- | :--- |
| **L22** | [build.rs:2149,2704,2728,2801,2839,2934,2979,3319](../../../crates/kfrc-cfg-ir/src/build.rs#L3319) + [reduce.rs:2096](../../../crates/kfrc-cfg-opt/src/forward/reduce.rs#L2096) + [copy_fwd.rs:106,275](../../../crates/kfrc-cfg-opt/src/memcpyopt/copy_fwd.rs#L106) | 直接读 `inst(v).alias` 而非 `value_ptr_alias(v)`，把容器的 `Frozen(0)`/`Local(0)` 域名传染给从容器 `Load` 出的指针（`fn f(r: &*mut u64) { let a = **r; **r = a + 1; **r }` 标成 `Frozen(0)` 后返回旧值 `a`！） | **Stage 1 / 4（现网 P0）**：修复列出的 11 处，并按 L42 检查内联实参。指针结果来源未知时，实际访存使用 `SHARED_UNKNOWN`，不能直接使用基线 `value_ptr_alias(Load)` 返回的 `NONE` |
| **L23** | [ir.rs:1301-1358](../../../crates/kfrc-cfg-ir/src/ir.rs#L1301-L1358) | `mark_inst_escapes_with_nocapture` 把 `Opcode::Opaque`（`std::hint::black_box`）落入 `_ => {}`，`let p = black_box(&mut x); *p = 2; return x;` 转发旧值 | **Stage 1（现网 P0）**：显式匹配 `Opcode::Opaque` 标记操作数逃逸（并将 `match rec.op` 改为全枚举穷举，禁止静默 `_ => {}`） |
| **L24** | [summary.rs:204, 225-338](../../../crates/kfrc-cfg-ir/src/summary.rs#L204) | `scan_local_effects_and_captures` 的 `_ => {}` 漏 `SlicePtr`/`Field`/`VariantPayload`/`ExtractWord`/`Opaque`（且按裸块号而非 RPO 遍历），给实际泄露指针的函数标假 `nocapture`/`is_pure` | **Stage 1 / 5（现网 P0）**：显式传播上述 5 个操作码的 `param_origin`（`Opaque` 同标写/不纯）；按 L43 先解值与边的来源到稳定，再消费返回值和逃逸点 |
| **L25** | [build.rs:2761](../../../crates/kfrc-cfg-ir/src/build.rs#L2761) | `BinaryOp::DivExact` 漏标 `inst_flags::PINNED`，被旋转/展开/简化投机执行触发 `#DE` `SIGFPE` 且标假 `nounwind` | **Stage 1（现网 P0）**：改为 `if op.may_trap() { rec.flags |= inst_flags::PINNED; }` 并由 `verify_sir` 强检 |
| **L26** | [loops/licm_bce.rs:154-182, 237-251, 304-313](../../../crates/kfrc-cfg-opt/src/loops/licm_bce.rs#L154-L182) | 3 处 LICM 漏洞：① `written_domains` `_ => {}` 漏 `HeapFree`/`HeapAlloc`；② 循环头 `Load`/`DivExact` 越过同块前置 `BoundsCheck`/`Call` 外提（空切片 `SIGSEGV`）；③ `dom_deref_loads` 无视中间 `HeapFree`/`Call` 造成 UAF | **Stage 4（现网 P0）**：`written_domains` 显式处理 `HeapFree`/`HeapAlloc`；循环头仅允许外提位于首个 trap/call 之前的指令；`dom_deref_loads` 遇中间 `HeapFree`/写调用失效 |
| **L27** | [loops/promote.rs:138-176](../../../crates/kfrc-cfg-opt/src/loops/promote.rs#L138-L176) + [copy_fwd.rs:463](../../../crates/kfrc-cfg-opt/src/memcpyopt/copy_fwd.rs#L463) | `_ => {}` 漏 `HeapFree`/`HeapAlloc`/`Opaque`/trapping `BinOp`（分别导致循环退出写后释放 WAF 与 `CopyBytes` 转发 UAF） | **Stage 4（现网 P0）**：两处显式拦截 `HeapFree`/`HeapAlloc`/`Opaque` 及 `may_trap()` |
| **L28** | [store_merge.rs:148,447,601-628,680](../../../crates/kfrc-cfg-opt/src/memcpyopt/store_merge.rs#L601-L628) + [idioms.rs:349](../../../crates/kfrc-cfg-opt/src/idioms.rs#L349) | Copy-Pair 合并遇中间 `Load` 不 flush（`dst[0]=src[0]; x=dst[0]; dst[1]=src[1]` 读旧值）；且 4 处写合并与 `slp.rs:181` 放行 trapping `BinOp(Div/Rem/DivExact)` | **Stage 4（现网 P0）**：Copy-Pair 遇可能别名待写槽的 `Load` 立即 flush；写合并与 `slp` 均检查 `!op.may_trap()` |
| **L29** | [cfg_simplify.rs:2077-2087](../../../crates/kfrc-cfg-opt/src/forward/cfg_simplify.rs#L2077-L2087) + [devirt.rs:424](../../../crates/kfrc-cfg-opt/src/devirt.rs#L424) | ① `fold_unsigned_range_branches` 把 `t2`/`e2` 边实参当块内使用，删 `next_bb` 后留引用死块定义的边实参（SSA 支配违规）；② `devirt.rs:424` `replace_all_uses` 漏改 `Opcode::Escape` `rec.a` | **Stage 4（现网 P0）**：`t2`/`e2` 边实参若含 `next_bb` 定义则拒绝折叠；`devirt` 改用统一 `ir.rs::remap_uses` |
| **L30** | [build.rs:2939](../../../crates/kfrc-cfg-ir/src/build.rs#L2939) vs [reduce.rs:1556](../../../crates/kfrc-cfg-opt/src/forward/reduce.rs#L1556) + [forward/reduce.rs:2616](../../../crates/kfrc-cfg-opt/src/forward/reduce.rs#L2616) | `Cast` 的 `inst_flags::SIGNED` 源/目标约定互相矛盾但被 `GvnKey`/`ShapeKey` 哈希；`MakeAggregate`/`MakeVariant` 在 `GvnKey` 中哈希 arena 偏移 `nrec.a`（0% 命中纯膨胀） | **Stage 3 / 4（P1）**：清零 `Cast` 的 `SIGNED` 位（见 §1.5）；`GvnKey` 对 `uses_extra_slice` 统一按实际操作数哈希或显式跳过 |

---

### Group 4：后端编码、窥孔与内联汇编暗桩（4 处现网 P0）

| # | 位置（`82b2a3a`） | 现网 / 迁移问题 | 归属阶段 & 必改修复 |
| :-: | :--- | :--- | :--- |
| **L31** | [encode.rs:916-931](../../../crates/kfrc-cfg-x64/src/encode.rs#L916-L931) | TLS `LeaSymbol { is_tls: true }` 当 `dst == PReg::R12` 时 `modrm(2, 12, 12) = 0xA4` **漏发必选 SIB `0x24`**（吃掉下条指令首字节导致指令流错位 `SIGSEGV`/`SIGILL`！）；且硬编码 `R_X86_64_TPOFF32` 令所有 `cdylib`/`dylib`/`proc-macro` TLS 链接必败 | **Stage 1（现网 P0）**：`(d & 7) == 4` 补发 SIB `0x24`；PIC / 共享库目标改为发射 `R_X86_64_TLSGD` + `__tls_get_addr` |
| **L32** | [encode.rs:267-300](../../../crates/kfrc-cfg-x64/src/encode.rs#L267-L300) | `flags_live` 反向分析对 `AluRR`/`AluRI`/`Rotate*` 无条件置 `live_f = false`，但它们实际可编为 **`lea`/`inc`/`dec`/rotate（保留 EFLAGS 或 CF！）**，导致前置 `MovImm(0)` 编成 `xor r32, r32` 踩毁 `CMov`/`Jcc`/`Adc` 标志位 | **Stage 1（现网 P0）**：仅当该 `AluRR`/`AluRI` 确认不走 `lea`/`inc`/`dec`（且 `Rotate` 永不杀 `live_f`）时才清 `live_f` |
| **L33** | [regalloc/peephole.rs:1044-1075](../../../crates/kfrc-cfg-x64/src/regalloc/peephole.rs#L1044-L1075) | Pass 2 `zext32` 的 `_ => {}` 漏掉 `MInst::InlineAsmRendered(_)` 与 `JumpTable`（且 L634/L1047 `InlineAsm` 清 `pr` 而非 `dst`），`asm!` 写出 64-bit 值后后续 `Mov` 被缩成 `Mov32` 静默截断高 32 位 | **Stage 1（现网 P0）**：`InlineAsmRendered` 全清 `zext32 = 0`（同 Pass 1.5 L642）；`JumpTable` 清 `tmp`；修复 `InlineAsm` `dst` 失效 |
| **L34** | [convert/asm_x86.rs:585-639, 911-923](../../../crates/rustc_codegen_kfrc/src/convert/asm_x86.rs#L585-L639) + [terminators.rs:185-281, 357, 480](../../../crates/rustc_codegen_kfrc/src/convert/terminators.rs#L480-L485) | ① **Stage 2a 致命暗桩**：前端 `asm_x86.rs` 在送进 `asm.rs` 之前就扔掉了 `clobber_abi("C")` 与 `out("xmm*") _` 的**全部向量 clobber**（`AsmDesc` 也无 XMM clobber 字段，`isel/inst.rs:1571` 无 XMM clobber），且 `push_buf` 路径会用 `pop r11` 踩 `out("r11")`；② `terminators.rs:480` 把 GAS 语句分隔符 `;` 当注释删掉（`asm!("; ud2")` 变空操作）、删掉 `asm!("")` 内存屏障、`fence` 快路径不检 operands、fallback 重复求值污染 builder、`Const` 调 `.to_string()` 吐 `42_i32` | **Stage 1（现网 P0）**：`asm_x86.rs` + `AsmDesc` 完整传递 XMM clobber 掩码（或含向量 clobber 时改走 `Terminator::InlineAsm`）；修 `terminators.rs` 5 处 bug；长期统一两套外置汇编器并把 `inline_asm_encode.rs:34` `panic!` 改为 `Result` |

---

### Group 5：全程序 / 前端历史 hack 暗桩（6 处）

| # | 位置（`82b2a3a`） | 现网 / 迁移问题 | 归属阶段 & 必改修复 |
| :-: | :--- | :--- | :--- |
| **L35** | [cfg_backend.rs:571-654](../../../crates/rustc_codegen_kfrc/src/cfg_backend.rs#L571-L654) + [pipeline.rs:899-943](../../../crates/kfrc-cfg/src/pipeline.rs#L899-L943) | `address_taken` 仅扫 `all_data` 与 `inline_asms`，**完全漏扫函数体内的 `Opcode::SymbolAddr` / `ConstData::SymbolAddress` 与 `adapter_targets`**——即便停用 `kfrc-object` ICF，`let a = f1 as fn(); let b = f2 as fn(); assert_ne!(a, b)` 仍会被 `Safe ICF` 破坏，且会在 `adapters` 留悬垂重定位 | **Stage 5（现网 P0）**：`ProgramGraph` 由唯一 `outgoing_refs` 统一收集代码级 `SymbolAddr`/`ConstData::SymbolAddress` 与 `Adapter` 目标标入 `ADDR_TAKEN` / `roots` |
| **L36** | [inmem_lto.rs:307-318](../../../crates/rustc_codegen_kfrc/src/inmem_lto.rs#L307-L318) | `fat_lazy` 对 `cdylib`/`dylib`/`proc-macro`/`staticlib`（`is_exe == false`）同样跳过 deferred stub 物化导致链接失败 | **Stage 5（现网 P0）**：对所有需要链接 `.rlib` 的 crate 类型均执行 deferred stub 扫描与物化/失效强检 |
| **L37** | [convert/calls.rs:40-51, 205-263, 307](../../../crates/rustc_codegen_kfrc/src/convert/calls.rs#L205-L263) + [shell_entry.rs:54-60](../../../crates/rustc_codegen_kfrc/src/shell_entry.rs#L54-L60) | ① `.contains("arch::")` 劫持用户自建 `mod arch` 同名函数，`IMM8: i32 as u8` 把 `256` 截断成 `0`；② L307 恒传 `Some(extra_args)` 使 `ExtractCache::instance_meta` 100% 失效；③ `shell_entry.rs:54` 仅凭裸名 `"ExitCode"` + 1B 大小拦截用户 `struct ExitCode(u8)` | **Stage 1 / 2b（P0/P1）**：改判 `core::arch` / `std::arch` 所属 crate 与精确范围 `0..=255`；无变参时传 `None` 恢复缓存；校验 `std::process::ExitCode` 真实路径/lang item |
| **L38** | [summary.rs:1127-1265](../../../crates/kfrc-cfg-ir/src/summary.rs#L1127-L1265) + [kfrc-cfg/src/lib.rs:142-159](../../../crates/kfrc-cfg/src/lib.rs#L142-L159) | `ShapeKey` / `CodeCache` 漏哈希 `calling_conv`、`func.abi`、`BlockParam` 类型与 `TargetFeatureSet`（且 `IntIntrinsic` 哈希了表索引 `rec.aux` 而非枚举值） | **Stage 1 / 5（P1）**：补齐上述 5 项哈希键 |
| **L39** | [kfrc-object/src/lib.rs:367](../../../crates/kfrc-object/src/lib.rs#L367) + [cfg_backend.rs:206-345, 415-427](../../../crates/rustc_codegen_kfrc/src/cfg_backend.rs#L415-L427) | `extern_weak` 写死 `weak: false`；函数 `#[link_section]` 静默忽略；`__kfrc_atomic_store_rel_*` 未注册进 `runtime_specs`；另 `abi.rs:180`（`KFRC_SCALAR_ABI`）与 `parallel.rs:25,29`（`KFRC_CODEGEN_THREADS`/`CARGO_MAKEFLAGS`）为漏列 `std::env::var*` | **Stage 1 / 5（P1）**：补 `weak` 外部未定义标志、`link_section` 检查、`store_release` runtime 兜底桩，并收编 2 处 `env::var*` |
| **L40** | [dod_bridge.rs:32,80](../../../crates/rustc_codegen_kfrc/src/dod_bridge.rs#L32) + [convert/intrinsics.rs:591](../../../crates/rustc_codegen_kfrc/src/convert/intrinsics.rs#L591) | `dod_bridge`（可选 feature）按 MIR 局部索引直接映到 `param_values` 忽略 `spread_arg`/ZST 偏移；`assert_inhabited`/`assert_zero_valid` 编译期报 fatal 而非运行时 trap；`pause`/`vzeroupper` 内建静默变空跳转 | **按需跟踪（P1）**：`dod_bridge` 经参数映射表索引；`assert_*` 降为 `Terminator::Trap` |

> **正面排除确认（无隐患）**：
> - `dod_hints.is_cold_preserve_most` 在后端并无自定义调用约定（仅加入 `no_inline_symbols`），与 Wimmer Bank 1 / `vzeroupper` 零冲突；
> - `kfrc-cfg-x64/src/runtime.rs` 全部桩（`atomic`/`volatile`/`clmul_u64`）均经标准 SysV `MInst::CallDirect` 调用（全 XMM caller-saved），无隐式跨调用 XMM 保留约定。

---

<a name="type-contracts"></a>

## 3. 类型与阶段边界复核：L41–L53

本轮分别对照 [15 项审查](https://github.com/Shomvel/kimi-fast-rustc/commit/0ad3647)、[20 项审查](https://github.com/Shomvel/kimi-fast-rustc/commit/ef32418) 和 L1–L40。以下每项给出新增的边界与最小回归。P0 阻断对应阶段切换；P1 在开放对应接口前补齐。源码链接对应本 PR 的实现基线 `82b2a3a`。只有 L41、L47 的 v1 行为和 L44 的独立 Clang 汇编在本轮运行过，详见[可复现探针](review-probes/README.md)；其余是源码路径或新设计的约束。表中的门禁均待 v2 实施。

| 阻断项 | 触发条件与证据 | 阶段门禁 |
| --- | --- | --- |
| **L41 · SSA 值替换** | L6 阻止跨 bank 裸拷贝；同 bank 的整数仍可能有不同宽度、扩展和有效值。[返回校验](../../../crates/kfrc-cfg-ir/src/verify.rs#L192)、[SROA 产出 Copy](../../../crates/kfrc-cfg-opt/src/forward/sroa.rs#L1034) 与[消去 Copy](../../../crates/kfrc-cfg-opt/src/forward/reduce.rs#L26)都需要[值替换契约](ir-and-simd.md)。 | **1–2a**：拒绝裸 `256:u64 → u8` 返回、同类边传参与 Copy；保留显式截断、`i8(-1)` 到不同目标的正确扩展，以及同宽 SIMD 显式 bitcast。 |
| **L42 · 访问域与指针来源** | L22 未覆盖[内联实参读取访问域](../../../crates/kfrc-cfg-opt/src/forward/inline.rs#L246)再[把域写入克隆指令](../../../crates/kfrc-cfg-opt/src/forward/inline.rs#L669)。从 Frozen 容器读出的指针不因此指向只读内存。槽号变化还会使旧 `Local(k)` 指向别的对象。 | **1、4**：把容器内指针传入 helper，先读后写再读；切换内联、加入可被紧缩的无用槽，均读到新值。用同一 remap 重写槽引用和域，重建逃逸集合。 |
| **L43 · 参数捕获摘要** | L24 提议换块序，但[扫描器](../../../crates/kfrc-cfg-ir/src/summary.rs#L208)先看 `Return` 再看同块 `FieldAddr`；[调用方](../../../crates/kfrc-cfg-opt/src/forward/mod.rs#L949)信任漏算的 `nocapture`。 | **1、5**：同块 `q=FieldAddr(p,8); return q`、经 diamond 或回边返回派生指针，均不得宣告 `p` 不逃逸；仅读取标量的对照仍可推得 `nocapture`。 |
| **L44 · 整次 SysV 调用布局** | L17 处理参数分配，未连接[变参标志](../../../crates/rustc_codegen_kfrc/src/abi.rs#L207)、[实参展开](../../../crates/kfrc-cfg-x64/src/isel/xmm.rs#L704)和[机器调用](../../../crates/kfrc-cfg-x64/src/wimmer/bridge.rs#L652)的隐式寄存器与栈对齐。无局部槽的 caller 也可能传第九个宽向量。 | **1（变参）、2b（宽栈参）**：整数变参直调、间调、适用的尾调检查 `%al=0`，间接目标与 `%rax` 竞争；LLVM ↔ kfrc 两向检查 9 个 32/64B 向量的全部 lane 和 callee 入口 `rsp+8` 对齐。 |
| **L45 · 跨物理块的 EFLAGS** | L32 修块内 kill；[尾合并](../../../crates/kfrc-cfg-x64/src/regalloc/post_cfg.rs#L744)之后，[每块从空集反扫](../../../crates/kfrc-cfg-x64/src/encode.rs#L264)看不到后继的读者，就可能[用 XOR 写零](../../../crates/kfrc-cfg-x64/src/encode.rs#L375)而清掉 CF。 | **1**：两条前驱分别产生 CF=0、1，在前驱物化 0/-1，进入共享的 `SetB` 或 `Adc` 尾块。开启/关闭尾合并的结果须一致。 |
| **L46 · 可失败分配** | L25–L27 的副作用和 Layout 无法保证成功；[builder](../../../crates/kfrc-cfg-ir/src/build.rs#L2698) 与 [lattice](../../../crates/kfrc-cfg-opt/src/lattice.rs#L831) 都写入非空，而 [GlobalAlloc](https://github.com/rust-lang/rust/blob/e408947bfd200af42db322daf0fadfe7e26d3bd1/library/core/src/alloc/global.rs#L161) 允许返回空。 | **3、B2**：对保留的调用注入失败，观察合法的空值分支；成功的 `alloc_zeroed` 包括复用脏块时均读到零。实现无法保留语义时走原符号普通调用。 |

| 接口与相邻约束 | 来源与新增规则 | 阶段门禁 |
| --- | --- | --- |
| **L47 · 类型表 owner**（P1） | L14 补侧表字段，但[直接访问 overlay.table](../../../crates/kfrc-body/src/oracle.rs#L406)仍可发出与 base 冲突的局部编号；经 owner intern、完整 remap 记录，只对公共 base 前缀复用 ID。 | **1–2b**：让两个 overlay 的同一局部 ID 代表不同类型，导入后查询布局、union、`MaybeUninit` 与来源一致。 |
| **L48 · Place、单位与 ZST**（P1） | [投影结果](../../../crates/kfrc-cfg-ir/src/build.rs#L3299)缺 metadata 种类，[Offset](../../../crates/kfrc-cfg-ir/src/build.rs#L2725)可猜步长，[SROA](../../../crates/kfrc-cfg-opt/src/forward/sroa.rs#L811)又用零大小表示退役。投影保留元数据和真实元素步长；槽存活单独判定。 | **2b、4**：嵌套引用/子切片保长，空切片合法；相同下标步进对 `u32` 为 4B、对 ZST 为 0；取址 `repr(align(64))` 的 ZST 仍非空且 64B 对齐。 |
| **L49 · LIR 编辑消费封口**（P1） | [快慢路径拆分](../../../crates/kfrc-cfg-opt/src/module_opt.rs#L1734)和[函数合并](../../../crates/kfrc-cfg-ir/src/summary.rs#L2185)可改 opcode 和边实参；仅首次 seal 或 debug 复验，不能保证实际发射的函数合法。按[封口协议](ir-and-simd.md)编辑并对最后版本重验。 | **3**：release 关闭两个 verify 开关，先 seal 成功，再注入高层 opcode 或错类型边实参。两者在 isel 前失败，未改写的合法函数仍可发射。 |
| **L50 · 汇编引用何时齐全**（P1） | [IR 枚举显式符号](../../../crates/kfrc-cfg/src/pipeline.rs#L115)，[裸文本依赖晚至编码才可见](../../../crates/kfrc-cfg-x64/src/inline_asm_encode.rs#L640)。对不完整的范围，早期 DCE、冻结及改名均需保守保护；最后的逐片 ELF 检查继续保留。 | **5**：Fat 中跨单元、仅由文本汇编引用的隐藏定义可链接运行；汇编改写静态后的读值与关闭冻结时一致。 |
| **L51 · ELF 弱未定义引用**（P1） | L39 只修[对象的 weak 位](../../../crates/kfrc-object/src/lib.rs#L367)还不够：[地址 fact](../../../crates/kfrc-cfg-opt/src/lattice.rs#L454)和[直接折叠 niche](../../../crates/kfrc-cfg-opt/src/forward/reduce.rs#L199)均须允许未解析、零加数的弱引用地址为零。弱定义去重另行处理。 | **5**：同一个调用方分别链接有/无定义的对象，检查弱未定义项的 ELF binding 及两次运行的非空/空分支。未支持的前端形式继续明确拒绝。 |
| **L52 · 入口值与软 hint**（相邻约束） | [bridge](../../../crates/kfrc-cfg-x64/src/wimmer/bridge.rs#L1188)用寄存器偏好为缺定义的使用选入口值。分开 ABI 入口绑定、显式允许的 undef 和软 hint；缺定义报错。 | **1–2a**：输入指定 RDI、返回偏好 RAX，删除或打乱软 hint 后保持同一结果；未绑定的入口使用须拒绝。 |
| **L53 · 调用返回与显式 trap**（相邻约束） | [isel](../../../crates/kfrc-cfg-x64/src/isel/block.rs#L432)从相邻 `Trap/Unreachable` 推断发散。对可观察的 `Trap`，只有独立的 callee 不返回证明才能省略；单独处理 `Unreachable`。 | **2a、3**：`Call(may_return); Trap` 在返回路径必 trap；对已证明发散的调用保留省略后续死路径的优化。 |

<a name="history-gates"></a>

### 从 Antigravity 历史故障反推门禁

这里的现象来自历史会话；已能核对到公开修复的单独给出提交。以下行为用于选择回归输入，不表示 v2 已经跑过这些项目。

| 历史观察 | v2 必须观察什么 |
| --- | --- |
| 原生 host `-O0` 编译的 `serde_core 1.0.228` 构建脚本生成 `__private`，LLVM 对照为 `__private228`。双地址减法在 `dst == rhs == R11` 时覆写输入的具体错误[已修](https://github.com/Shomvel/kimi-fast-rustc/commit/526233f896580d4bc81e5b6046750651fc3149fc)。 | Stage 0 对比 host 脚本的实际生成文件；保留非交换指令寄存器重叠用例。仅比较 target 或 `rg --version` 不能覆盖。 |
| 共享类型表后构建脚本异常；`Select` 条件位置写错，以及 `itoa` 窄化后残留高半字挤占下一实参。 | L47 查 ID 的发号者；L41 逐 opcode 核验操作数字段、目标宽度和扩展，并在后面再放一个可辨认的 ABI 实参。 |
| 内联 `Range::next(&mut self)` 后迭代器读被错误外提，循环不再前进；`base64` 子切片丢长度，`adler2` 把元素步长当字节。 | L42/L43 对比内联开关下的迭代次数与最终值；L48 检查嵌套投影的长度和非字节元素的实际地址。 |
| `base64` 的 `23usize.saturating_sub(26)` 因重物化破坏 CF 而回绕；join 穿透后也出现过引用已跳过块中定义的边实参。 | L32/L45 保留同块饱和减法并扩展到共享尾块；L49 对最后一次图改写验证支配与边类型。 |
| `ripgrep` 能显示版本，实际搜索在冷块的可返回调用上出错；旧 Cranelift 路径已[显式传递变参的隐藏输入](https://github.com/Shomvel/kimi-fast-rustc/commit/b77ceb8e1e11d8abec42cccfe583088fad334457)。 | L52/L53 以真实搜索检验调用前后的活值和终态；L44 在当前后端单独验证变参，旧后端的结果不作新后端验收。 |
| Fat 裁剪漏 TLS 引用、Safe ICF 漏合并描述符数据重定位，[已有定向修复](https://github.com/Shomvel/kimi-fast-rustc/commit/39f878991144336bff8d4db2469addfed50f89e3)。 | 保留两项显式边回归；L50 另查「引用尚未知就已删定义或冻结」的先后次序。 |

## 4. 按 Stage 索引的清雷执行表（切入每阶段前直接核对）

| 迁移阶段 | 基线清单（L1–L40） | 重点前置回归 | 类型边界补充（见 §3） |
| :--- | :--- | :--- | :--- |
| **Stage 1** | **L1–L5**（Float 误编译）、**L13**（`lattice` Float）、**L18–L20**（Pair `i32`/`NonZeroI32`/`f16`-`f128`）、**L22–L25**（容器别名传染/`Opaque` 逃逸/`DivExact` `PINNED`/`summary` `nocapture`）、**L31–L34**（TLS `r12` SIB、`flags_live`、`peephole` `zext32`、`asm_x86` XMM clobber + `terminators.rs`）、**L37–L39**（`calls.rs`/`shell_entry`/`ShapeKey`/`env::var`） | `r12` TLS、`lea`/`inc` 保 EFLAGS、`asm!` `zext32` + `clobber_abi("C")`、`black_box(&mut x)`、`&*mut u64`、NaN/`-0.0`/`autovec [f64]`、`NonZeroI32` transmute | L41–L45、L47、L52：先验标量和现有调用路径 |
| **Stage 2a** | **L6–L12**（`sroa` `Float/Int` 分离、`CanonView` `Cast`/`Float`、`isel` 跨 Bank `Transmute`/`Neg`/`Abs`/`CopySign`/`Select`/`Const`/`LoadFloat(4B/8B)`/`ParallelCopy`/7 libm `CallDirect`/`PackWords`-`ExtractWord`/透明 `Adt`）、**L17**（`CallIndirect` `Cast` 浮点返回、`Cast`/`ScalarPair` `>8` 浮点、TCO `ret` 校验） | `f32`/`f64` 跨 Bank `from_bits`/`to_bits`、`Option<f64>`/`(f64, f64)`/`struct Meters(f64)`、`Select(c, f1, f2)`、`CallIndirect -> Point`、`fmod`/`floor`/`fma` | L41、L52、L53：Bank 1 切换前 |
| **Stage 2b** | **L13**（`lattice.rs:787` `Bitmask*`）、**L14**（`remap_ty` 补 `unions`/`maybe_uninit`/`abi_pairs` 等）、**L16**（16B 枚举/`Vec128` `.rodata`）、**L20**（`simd_cast` 浮点）、**L21**（`fastpath` `Vec128`）、**L8/L10/L11/L12**（`Vec` 部分） | 跨 crate 内联 `union`/`MaybeUninit`、`vpmovmskb` 256-bit `lattice`、16B 枚举 `.rodata`、`f32x4 <-> i32x4` `simd_cast` | L44、L47、L48：宽栈参、跨表导入与 Place |
| **Stage 3** | **§1 全部 `verify_sir` / `verify_lir` 硬不变量**、**L15**（16B Niche `VariantPayload` & `Field` 真实偏移）、**L30**（`Cast` `SIGNED` 统一） | `Option<&str>`/`struct { a: u8, b: u64 }`、`verify` 负例（跨 Bank `Copy`、越界 `TyId`、缺 `PINNED`） | L46、L49、L53：可空分配、最终封口与 trap |
| **Stage 4** | **L21**（`promote` 1/2/4B ADT）、**L26–L29**（LICM 3 处、`promote`/`copy_fwd` `HeapFree`、Copy-Pair 中间 `Load` & trapping `BinOp`、`cfg_simplify:2077` 边实参、`devirt` `Escape`） | 空切片循环头 `BoundsCheck+Load`、`dst[0]=src[0]; x=dst[0]; dst[1]=src[1]`、`HeapFree` UAF/WAF | L42、L43、L48：换图、回边、活 ZST |
| **Stage 5** | **L35–L36**（`address_taken` 补码内 `SymbolAddr` & `adapter_targets`、`fat_lazy` 支持 `cdylib`/`dylib`/`proc-macro`/`staticlib`）、**L38–L39**（`CodeCache`、`extern_weak`、`link_section`、`store_release` 桩） | 码内取址 `let a = f1 as fn(); let b = f2 as fn(); assert_ne!(a, b)` Safe ICF、`cdylib` `fat_lazy` 链接 | L43、L50、L51：跨调用摘要、待解汇编与弱引用 |
| **Stage 6b / 7** | 复用已建立的门禁 | Tier A4 验 ZST 不消去元素下标；Tier B2 启用真实 allocator 前验失败与 zeroed 路径 | L46、L48 |
