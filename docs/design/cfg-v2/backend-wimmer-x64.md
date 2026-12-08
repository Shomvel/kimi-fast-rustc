# `cfg v2` 后端：纯 Isel、Wimmer 多宽分配器与 x64 编码规范

本文档细化 `kfrc-cfg-regalloc`（唯一新拆叶 Crate：目标无关 Wimmer 分配器）与 `kfrc-cfg-x64`（纯指令选择 + `GapResolver` + 编码器）的完整工程规格，**全面吸收了针对 `82b2a3a` 的全部 P0/P1 后端审计与细粒度代码审查修复**。

---

## 1. 后端分层（参考 V8 `InstructionSequence` + `GapResolver`）

```mermaid
flowchart LR
    LIR["LirFunction<br/>(零高阶 S-IR 残留)"] --> ISEL["kfrc-cfg-x64::isel<br/>纯指令选择: 仅产 VReg + 固定 ABI/ISA 约束 + rhs_mem 融合<br/>(零物理缓存, 净删 ~3,100 LOC)"]
    ISEL --> MIR["MFunc (MIR)<br/>vreg_classes: Vec&lt;RegClass&gt;<br/>分离的 PReg(0..15) 与 XmmReg(0..15)"]
    MIR --> BRIDGE["ra_bridge::to_ra_func<br/>Bank 0/1 固定约束 + Call XMM clobber + InlineAsmRendered<br/>(零 mfunc.clone(), 缓存 KFRC_DUMP_WIMMER)"]
    BRIDGE --> WIM["kfrc-cfg-regalloc (唯一新拆叶 Crate)<br/>Wimmer Multi-Bank Allocator<br/>Int(1u) / Float(1u) / Vec128(2u) / Vec256(4u) / Vec512(8u)"]
    WIM --> GAP["ra_bridge::GapResolver<br/>强制非对齐 vmovdqu/vmovdqu64<br/>8B Float 访存 + Stack→Stack 分块向量拷贝"]
    GAP --> POST["post_ra: Peephole (纯 GPR) + DeadSpillDSE + PostCfg + ShrinkWrap"]
    POST --> ENC["codegen::encode<br/>零隐式 xmm0..2 clobber + AVX 门控 VEX + SHA-NI 豁免 + vzeroupper"]
```

---

## 2. Stage 1：底层安全雷区清零清单（零 IR 改动前置底座）

在将任何 Bank-1 `VReg` 接入 Wimmer 之前，以下 **6 项 P0 底座工作**必须全部清零并通过多宽随机压力测试：

### 2.1 抽出 `kfrc-cfg-regalloc` 并修复全部 Wimmer 多宽度隐患

1. **扩展 `RegClass`**（原 [wimmer/reg.rs:21-53](../../../crates/kfrc-cfg-x64/src/wimmer/reg.rs#L21-L53)）：
   ```rust
   #[repr(u8)]
   #[derive(Copy, Clone, Eq, PartialEq, Debug)]
   pub enum RegClass {
       Int = 0,    // slot_units = 1 (8B),  bank = 0
       Float = 1,  // slot_units = 1 (8B),  bank = 1
       Vec128 = 2, // slot_units = 2 (16B), bank = 1
       Vec256 = 3, // slot_units = 4 (32B), bank = 1
       Vec512 = 4, // slot_units = 8 (64B), bank = 1
   }
   impl RegClass {
       pub const ALL: [RegClass; 5] = [Self::Int, Self::Float, Self::Vec128, Self::Vec256, Self::Vec512];
       pub fn bank(self) -> usize { usize::from(self != Self::Int) }
       pub fn slot_units(self) -> u32 { match self { Self::Int | Self::Float => 1, Self::Vec128 => 2, Self::Vec256 => 4, Self::Vec512 => 8 } }
       pub fn is_vector(self) -> bool { matches!(self, Self::Vec128 | Self::Vec256 | Self::Vec512) }
       pub fn is_bank1(self) -> bool { self.bank() == 1 }
   }
   ```
   替换原 `wimmer/regalloc.rs` 中全部 `== RegClass::Vector` / `!= RegClass::Vector` 与 `self.has_vectors` 混用点，并**拆清两种不同语义**：
   - **AArch64 `env.partially_saved` 语义**（低 64-bit callee-saved 仅对 `>64-bit` 向量视为 clobbered）：`forward_inst:485`、`sink_spill_stores:1118`、`build_intervals:2892`、`std_mask_for:3466`、`next_explicit_fixed_below:3496` → 统一判断 **`class.is_vector()`**（`slot_units() > 1`）；
   - **Bank-1 栈 scratch 重着色优化语义**：`recolor_float:4702` 与 `resolve_edits:5720` 的 `before_float_recolor` 回退（在 x86-64 下 `Float` 环拷贝同样需走 `bank1_scratch_slot`）→ 放宽为 **`self.bank_count[1] > 0`**；
   - **槽位宽/配对/排序语义**：`hoist_partial_reloads:709-710`、`sink_spill_stores:1102-1103`、`order_spill_moves:1700`、`build_intervals:2945`、`pair_slots:4852/4926` → 统一判断 **`class.slot_units() > 1`**。

2. **同时修复 `color_spill_slots`（L1190–1252）与 `place_slots`（L1344–1491）**：
   - 两者均硬编码了 `used: [u32; 2]`、`wide: |c| width[cells[c]] == 2` 以及 `place_slots` L1425–1455 `want` 循环里的 `let n = used[0]`；
   - 泛化为 **4 宽度桶** `BUCKET_UNITS = [1, 2, 4, 8]`（`used: [u32; 4]`）：
     - `place_slots` 的 `want` 相邻配对仅收集 **`bucket == 0`（`slot_units == 1`，即 `Int`/`Float`）** 的槽位；`copies` 传播校验 `bucket(x) == bucket(y)`；
     - `color_spill_slots` 末尾重映射从 2 桶的 `wide_start + 2 * place[c]` 推广为 **4 桶前缀和**：`bucket_start[b] + BUCKET_UNITS[b] * place[c]`（其中 `b >= 1` 的桶起点仅需按 `2-unit` / 16B 对齐，因为 `Vec256`/`Vec512` 走非对齐 `vmovdqu`/`vmovdqu64`，见 §2.2）。

3. **修复 `new_slot` 单空洞断言 panic（L3263–3279）**：
   - 当前 `self.slot_hole: u32` 仅记录 1 个 1-unit 空洞，且第 3266 行 `debug_assert_eq!(self.slot_hole, NONE)` 在 4/8-unit 对齐留多 unit 空洞时会直接 panic；
   - **修复**：移除 `slot_hole`（`color_spill_slots` 末尾本身就会紧缩重排全部槽位），按 2-unit（16B）对齐分配所有向量槽即可。

4. **修复 `pair_slots` 区间覆盖（L4842–4935）**：
   - 第 4905 行 `for u in [s, s + 1]` 改为 `for u in s..s + units`，防止 8B 标量槽重排踩入 `Vec256`/`Vec512` 的高半槽位。

5. **修复 `vector_scratch_slot` 与 `color_spill_slots:1205` 混合宽度 panic（P0 审计发现！）**：
   - **隐患**：[wimmer/regalloc.rs:1205](../../../crates/kfrc-cfg-x64/src/wimmer/regalloc.rs#L1205) 存在 `debug_assert!(*w == 0 || *w == n, "slot {s} used with two widths")`。若在 `color_spill_slots` 之前把 `Float`(1u) / `Vec128`(2u) / `Vec256`(4u) / `Vec512`(8u) 的 `Loc::Scratch` 都改写成同一个 `Loc::Stack(scratch_slot)`，会立刻触发 panic！
   - **修复（二选一，推荐方案 A）**：
     - **方案 A（推荐）**：在 `resolve_edits`（L5737–5749）与 `sequence_edits`（L6001）按 **`class.bank() == 1`** 识别全部 Bank-1 环拷贝（覆盖 `Float`！避免 `Float` 环拷贝误落到 GPR `R11`），并为 `{1u, 2u, 4u, 8u}` 各自按需延迟分配专属 `bank1_scratch_slot[bucket]`（每个函数至多用 1–2 个桶，绝不同槽混宽度，与 `color_spill_slots:1205` 天然兼容）；
     - **方案 B**：保留 `Loc::Scratch` 穿过 `color_spill_slots`，在着色完成后再在溢出区尾部追加唯一一个按本函数最大 Bank-1 宽度分配的 `bank1_scratch_slot`（节省槽位，且不干扰着色图）。

### 2.2 栈对齐 `#GP` 防护与 `bridge.rs` / `GapResolver` 完整修复（P0）

1. **强制非对齐 `vmovdqu` / `vmovdqu64`（杜绝 `#GP` 崩溃）**：
   - SysV x86-64 ABI 仅保证 **16B** 栈对齐，且 [encode.rs:66-76, 135-142](../../../crates/kfrc-cfg-x64/src/encode.rs#L66-L76) 不做动态 `and rsp, -32/-64` 重对齐。
   - **铁律**：`GapResolver` 对 `Vec256` 栈溢出/重载一律发 **`vmovdqu`**，对 `Vec512` 一律发 **`vmovdqu64`**（仅 reg-reg `Mov` 用 `vmovdqa`/`vmovdqa64`），`Vec128` 保证 16B 对齐可发 `vmovdqa`/`movdqa`（或统一 `vmovdqu` 在 Zen 4 零额外惩罚）。
2. **修复 RBP 向下偏移方向与 `!spill_first` 16B 对齐（[bridge.rs:1805-1833](../../../crates/kfrc-cfg-x64/src/wimmer/bridge.rs#L1805-L1833)）**：
   - `use_rsp_frame`（向上生长 `[rsp + 0 ..]`）：`disp = (slot * 8) as i32`；
   - `!use_rsp_frame`（向下生长 `[rbp - spill_base ..]`）：
     - `!spill_first` 时 `spill_base = align_up(mfunc.local_frame_bytes, 16)`（修复当前仅 8B 对齐问题）；
     - **`disp = -((spill_base + (slot + class.slot_units()) * 8) as i32)`**（防止 16/32/64B 写穿低槽位或保存的 `%rbp`）；
     - **`emergency_disp` 显式按 1-unit 计算**：`emergency_disp = spill_disp(ra_out.num_spill_slots, RegClass::Int)`（原 L1833 仅传 `slot`；同步确认 `needs_stack_to_stack_scratch` 在 Bank-1 `Stack -> Stack` 与 `r11_live` 共存时正确触发）。
3. **新增 8B 标量 `Float` 访存指令（防止踩相邻 8B 槽！）**：
   - `RegClass::Float` 占 1 unit（8B），必须在 `mir.rs` / `encode.rs` 新增 **`LoadFloat { dst: XmmReg, mem, is_f32 }` / `StoreFloat { src: XmmReg, mem, is_f32 }`**（`movsd`/`vmovsd`），绝不能复用 16B `LoadXmm128`/`StoreXmm128`！
4. **补齐 `Vec128/256/512` 的 `Stack -> Stack` 边拷贝（[bridge.rs:2138-2165](../../../crates/kfrc-cfg-x64/src/wimmer/bridge.rs#L2138-L2165)）**：
   - 当全部 16 个 XMM 均可分配时，`GapResolver` 没有预留 XMM 暂存寄存器；对 `(Loc::Stack(s), Loc::Stack(d), class)` 且 `class.slot_units() > 1`，通过 `PReg::R11`（若 `r11_live` 则先经 `emergency_disp` 保存/恢复）循环执行 `slot_units` 次 8B `Load`/`Store` 搬移。
5. **补齐 `bridge.rs` 其余 4 处 GPR-only 假定**：
   - `MFunc` 新增 `vreg_classes: Vec<RegClass>`，废弃 `ra.vreg_class.resize(nv, RegClass::Int)`（L1636）；
   - `construct_strict_ssa`（L1140–1406）继承 phi/重命名 `RegClass`，对 Bank-1 undef 发射 `VecZero`/`MovXmm`；
   - `emit_phys_parallel_copy`（L1408–1450）区分 Bank 0/1；
   - `caller_saved_set`（L50–60）加入全部 16 个 Bank-1 物理寄存器；`CallDirect`/`CallIndirect`/`TailCallDirect`/`Ret` 增加显式 `xmm0..7` 参数使用与 `xmm0..1` 返回定义约束；`RematKind::VecZero(RegClass)` 目标为 `Loc::Stack` 时直接向目标栈槽写 0（标量 `mov qword ptr [mem], 0` 分块）或经零向量写回，绝不经 `R11` 混类。

### 2.3 `mir.rs`：`PReg` 与 `XmmReg` 严格分离（拒绝 `16..32` 混编）

**审计修复（P1）**：不把 XMM 塞进 `PReg(16..32)`——因为 [peephole.rs:793-810](../../../crates/kfrc-cfg-x64/src/regalloc/peephole.rs#L793-L810) 的 `zext32: u16`（`1u16 << p`）、`reg_imm: [Option<i64>; 16]`、[eval.rs:14-15](../../../crates/kfrc-cfg-x64/src/eval.rs#L14-L15) 全假设 `PReg` 范围 `0..16`。
- **正确设计**：保持 `PReg(0..15)` 纯表示 GPR，新增独立类型 `XmmReg(pub u8)`（范围 `0..15`）与 `XmmOperand = VReg | XmmReg`；在 `ra_bridge` 与 Wimmer 交互时映射为 `WPReg(0..15)`（Bank 0）与 `WPReg(16..31)`（Bank 1）。
- 同步修复 [post_cfg.rs:286-288, 673-681](../../../crates/kfrc-cfg-x64/src/regalloc/post_cfg.rs#L286-L288)：`zero_epilogue` 与 `epilogue_bytes` 计入 `uses_wide_vec` 触发的 3B `vzeroupper`。

### 2.4 `encode.rs` 全量清零隐式 XMM 踩踏 + 统一 VEX 防 AVX-SSE 降频

清零以下全部隐式 `xmm0..2`/`xmm15` 暂存踩踏（按 `82b2a3a` 精确行号，改为 `isel` 拆指令或 MIR 显式 `EarlyDef` 临时 `VReg`）：
1. **[encode.rs:1456-1482](../../../crates/kfrc-cfg-x64/src/encode.rs#L1456-L1482)**：`MovHiToXmm` / `MovHiFromXmm`（原计划漏列！隐式踩 `xmm2`/`xmm15`）；
2. **[isel/inst.rs:2179-2191](../../../crates/kfrc-cfg-x64/src/isel/inst.rs#L2179-L2191)**：`lower_copy_bytes` 32–64B 内联拷贝（原计划漏列！硬编码 `xmm2`，改为申请 Bank-1 `VReg`）；
3. **[encode.rs:1969-2090](../../../crates/kfrc-cfg-x64/src/encode.rs#L1969-L2090)**：`emit_float_cast_xmm`（隐式踩 `xmm0..2`；**注意**：当前 `MInst::FloatCastXmm` 的 `dst`/`src` 均为 GPR `Reg`，内部经 `xmm0` 中转，且涵盖 3 种跨 Bank 形态——`FloatToFloat(Xmm→Xmm)`、`IntToFloat(GPR→Xmm)`、`FloatToInt(Xmm→GPR)`，其中 `u64 ↔ f32/f64` 还需显式 GPR + XMM 临时 `VReg`！须在 `mir.rs` 拆为 3 个清晰带 Bank 类型的变体而非单一 `FloatCastXmm`）；
4. **[encode.rs:2092-2135](../../../crates/kfrc-cfg-x64/src/encode.rs#L2092-L2135)**：`emit_float_unary_xmm`（无寄存器字段，硬编码 `xmm0`/`xmm1`）；
5. **[encode.rs:2152-2351](../../../crates/kfrc-cfg-x64/src/encode.rs#L2152-L2351)**：`emit_simd128_xmm`（`CmpEq64`/`CmpLtS*`/`CmpGtU*`/`CmpLtU*`/`MinS8`/`MaxS8` + L2242–2249 `Bitmask16` 隐式踩 `xmm1..2`；保留 `Sha256Rnds2` 硬件 `xmm0` 为显式固定约束）；
6. **[encode.rs:2576-2593](../../../crates/kfrc-cfg-x64/src/encode.rs#L2576-L2593)**：`emit_simd_wide_xmm`（`CmpGtU8`/`CmpLtU8` 隐式踩 `ymm0`/`ymm1`；并顺手修复 L2573–2575 `CmpLtS8/16/32` 忽略 `rhs_mem` 的 bug）。

**消除 AVX-SSE Transition Stall 与两处 ISA 安全边界（P0 审计修订）**：
- **AVX 特征门控（杜绝非 AVX CPU `SIGILL`！）**：当前 [encode.rs:46-61](../../../crates/kfrc-cfg-x64/src/encode.rs#L46-L61) 只要任意块里有 `InlineAsmRendered` 包含子串 `"ymm"`/`"zmm"` 就会令整函数 `uses_wide_vec = true`（即便该函数未开 `avx` target feature、仅在运行时 `is_x86_feature_detected!` 分支内联汇编用了 `ymm`）。因此**统一 128-bit VEX 编码必须受 `use_vex_128 = uses_wide_vec && func_allows_avx` 保护**（非 AVX 函数里仅因 `InlineAsmRendered` 触发 `uses_wide_vec` 时，标量/SSE2 路径必须维持 legacy SSE 编码，严禁把标量浮点改写为 VEX 导致 `SIGILL`）。
- **SHA-NI 无 VEX 编码例外（杜绝 `#UD`！）**：当 `use_vex_128 == true` 时，`LoadFloat`/`StoreFloat`/`FloatBinOpXmm`/`FloatCmpXmm`/`FloatCast*`/`FloatUnaryXmm` 以及 `Simd128Xmm` 的其余操作统一发射 VEX 128-bit 编码（`vaddsd`/`vucomisd`/`vpcmpeqb` 等）；**但 x86-64 ISA 对 7 条 SHA-NI 指令（`Sha1NextE`/`Sha1Msg1`/`Sha1Msg2`/`Sha1Rnds4`/`Sha256Rnds2`/`Sha256Msg1`/`Sha256Msg2`）根本不存在 VEX 编码**，必须显式保持 legacy `0F 38`/`0F 3A` 编码（若与宽向量混用则在其前插 `vzeroupper`）。

### 2.5 `InlineAsmRendered` 合流 Wimmer 与安全退役旧线性扫描

1. 为 [mir.rs:185-194](../../../crates/kfrc-cfg-x64/src/mir.rs#L185-L194) `MInlineAsm` 新增 `xmm_clobber_mask: u16`，在 [isel/inst.rs:2281-2433](../../../crates/kfrc-cfg-x64/src/isel/inst.rs#L2281-L2433) 保留 `in_xmm_mask | out_xmm_mask`、显式 XMM clobber 及 `clobber_abi_c` 对应的全 16 XMM clobber；
2. 在 `ra_bridge` 支持 `MInst::InlineAsmRendered(_)`（保留 `can_use_rsp_frame = false`），取消 [bridge.rs:1522-1528](../../../crates/kfrc-cfg-x64/src/wimmer/bridge.rs#L1522-L1528) 的回退错误；
3. 将 [regalloc/mod.rs:73-94](../../../crates/kfrc-cfg-x64/src/regalloc/mod.rs#L73-L94) 对 Wimmer `Err` 静默回退到旧 GPR-only 线性扫描的逻辑改为 **fail-fast**，并**立即删除 [regalloc/mod.rs:80](../../../crates/kfrc-cfg-x64/src/regalloc/mod.rs#L80) 每个函数分配前的整份 `mfunc.clone()`**（消除全程序每函数一次 `MFunc` 深拷贝）；旧线性扫描在 Stage 2b 完成后整体删除；
4. **细粒度审查热路径/卫生清理**：
   - 将 [bridge.rs:1737, 1942](../../../crates/kfrc-cfg-x64/src/wimmer/bridge.rs#L1737) 每函数调用 2 次的未缓存 `std::env::var_os("KFRC_DUMP_WIMMER")` 收口进 `PassEnv` `OnceLock`；
   - 清理 [wimmer/regalloc.rs:1](../../../crates/kfrc-cfg-x64/src/wimmer/regalloc.rs#L1) 整文件 `#![allow(dead_code)]` 与 L308/314/1528/1535 遗留 `FORGE_*` 环境变量开关。

---

## 3. Stage 2a → Stage 2b：零冲突两步切入 Bank 1（先 `Float/Simd128` 后 `Vec256/512`）

**为什么把子步骤顺序定为 `Stage 2a (Float+Simd128) → Stage 2b (Vec256/512)`？**
- 若先迁 `Vec256/512` 后迁 `Float+Simd128`，过渡期间 Wimmer Bank 1 会与 `isel/xmm.rs`（12 个 `MInst` + 跨块 `LoopXmmPlan` + `CopyBytes` `xmm2`）同时竞争 `xmm0..15`，极易产生静默踩踏；
- 调整后：**Stage 2a 零 IR 改动**，只需对遗留的 **5 个** `VecWide` 指令加临时桥接保护（且对混用函数禁用 `LoopVecPlan`），先彻底清空 `isel/xmm.rs` 缓存与 `LoopXmmPlan`；随后 **Stage 2b** 推进一等 SSA `Vec256`/`Vec512` 时，Bank 1 已完全由 Wimmer 独占，彻底零冲突！

### Stage 2a：`Float` + `Simd128` 迁入 Wimmer Bank 1 + 清理 `isel/xmm.rs`（净删 ~500 行）
1. 虚拟化全部 64/128-bit XMM `MInst`：`MovToXmm`、`MovHiToXmm`、`MovFromXmm`、`MovHiFromXmm`、`MovXmm`、`LoadFloat`、`StoreFloat`、`LoadXmm128`、`StoreXmm128`、`FloatBinOpXmm`、`FloatCmpXmm`、拆分后的 3 种 `FloatCast*`（`FloatToFloat` / `IntToFloat` / `FloatToInt`）、`FloatUnaryXmm`、`Simd128Xmm`（`Sha256Rnds2` 用 `xmm0` 固定操作数约束），以及 `lower_copy_bytes` 的 16B `VReg`；
2. 过渡期（仅 Stage 2a 持续到 Stage 2b 前）：对含任意 Bank-1 `VReg` 的函数禁用旧 `LoopVecPlan`，并在 `ra_bridge` 为 5 个旧 `VecWide` 指令登记固定 Bank-1 读写约束；
3. **精准拆分并删除**：先将 [isel/xmm.rs:501-862](../../../crates/kfrc-cfg-x64/src/isel/xmm.rs#L501-L862) 的 ~360 行通用标量/ABI 辅助（`alloc_vreg`、`vreg_of`、`is_128_int`、`match_shrd64_or`、`emit_sext_from_bits`、`emit_canonicalize_*`、`expand_call_args_abi`）迁入 `isel/mod.rs` / `isel/abi.rs`，再**整体删除** `LoopXmmPlan` 与 `isel/xmm.rs` 前 ~500 行 XMM 缓存代码。

### Stage 2b：一等 SSA `Vec256`/`Vec512` + 删除 `LoopVecPlan`（净删 ~2,600 + 3,830 行，兑现 `SlimAVX2<3>`）
1. 落地 [ir-and-simd.md](ir-and-simd.md) 全部 IR 与中端 12 处 `<=16B` 修复（`TypeShape::Simd`、`build.rs` `can_be_pure_ssa`/`InlineAsm`、3 个静态形态 `Vec*` 操作码、`mem_access_bytes`、`sroa.rs >64B` 与位兼容、`loops/promote.rs`、`memcpyopt`、`eval.rs`、`abi.rs`、`CanonView`）；
2. 虚拟化 `LoadVecWide`、`StoreVecWide`、`MovVecWide`、`BroadcastVec256`、`SimdWideXmm`（保留单用 `Load(Vec) -> VecBinOp` 的 `rhs_mem` reg-mem 融合），确保 Bank-1 宽向量 `Edit` 触发 `uses_wide_vec`（发射 `vzeroupper` + 受 AVX 门控的统一 VEX 128-bit 编码 + 栈溢出强制 `vmovdqu`/`vmovdqu64`）；
3. **整体删除**：`LoopVecPlan`、`isel/slots.rs` 宽向量钉扎规划（~1,400 行）、`isel/simd.rs` `vec_slots` LRU 缓存与 `flush_*`（~1,000 行）、`isel/block.rs` `detour` 重载跳板（~200 行）、以及旧线性扫描 `regalloc/{mod,rewrite}.rs`（-3,830 行）。
