# `cfg v2` 后端：纯 Isel、Wimmer 多宽分配器与 x64 编码规范

本文档细化 `kfrc-cfg-regalloc`（唯一新拆叶 Crate：目标无关 Wimmer 分配器）与 `kfrc-cfg-x64`（纯指令选择 + `GapResolver` + 编码器）的完整工程规格，**全面吸收了针对 `82b2a3a` 的全部 P0/P1 后端审计与细粒度代码审查修复**。

---

## 1. 后端分层（参考 V8 `InstructionSequence` + `GapResolver`）

```mermaid
flowchart LR
    LIR["LirFunction<br/>(零高阶 S-IR 残留)"] --> ISEL["kfrc-cfg-x64::isel<br/>纯指令选择: 仅产 VReg + 固定 ABI/ISA 约束 + 安全 rhs_mem 融合<br/>(零物理缓存, 净删 ~2,800 LOC)"]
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

2. **同时修复 `color_spill_slots`（L1190–1252，含 L1235–1240 回退路径）与 `place_slots`（L1344–1491）**：
   - 两者（含 `color_spill_slots` 超预算/未收敛回退分支 L1235–1240）均硬编码了 `used: [u32; 2]`、`wide: |c| width[cells[c]] == 2` 以及 `place_slots` L1425–1455 `want` 循环里的 `let n = used[0]`；
   - 泛化为 **4 宽度桶** `BUCKET_UNITS = [1, 2, 4, 8]`（`used: [u32; 4]`）：
     - `place_slots` 的 `want` 相邻配对仅收集 **`bucket == 0`（`slot_units == 1`，即 `Int`/`Float`）** 的槽位；`copies` 传播校验 `bucket(x) == bucket(y)`；
     - `color_spill_slots` 主路径与回退路径末尾重映射从 2 桶的 `wide_start + 2 * place[c]` 推广为 **4 桶前缀和**：`bucket_start[b] + BUCKET_UNITS[b] * place[c]`（其中 `b >= 1` 的桶起点仅需按 `2-unit` / 16B 对齐，因为 `Vec256`/`Vec512` 走非对齐 `vmovdqu`/`vmovdqu64`，见 §2.2）。

3. **修复 `new_slot` 单空洞断言 panic（L3263–3279）**：
   - 当前 `self.slot_hole: u32` 仅记录 1 个 1-unit 空洞，且第 3266 行 `debug_assert_eq!(self.slot_hole, NONE)` 在 4/8-unit 对齐留多 unit 空洞时会直接 panic；
   - **修复**：移除 `slot_hole`（`color_spill_slots` 末尾本身就会紧缩重排全部槽位），按 2-unit（16B）对齐分配所有向量槽即可。

4. **修复 `pair_slots` 区间覆盖（L4842–4935）**：
   - 将第 4843/4855 行 `wide: Vec<u32>` 改为 `Vec<(u32, u32)>`（记录 `(s, class.slot_units())`），并将第 4905 行 `for u in [s, s + 1]` 改为 `for u in s..s + units`，防止 8B 标量槽重排踩入 `Vec256`/`Vec512` 的高半槽位。

5. **修复 `vector_scratch_slot` 与 `color_spill_slots:1205` 混合宽度 panic，并解决非交换 2-address legacy SSE2 / SHA-NI 无 XMM scratch 不可编码问题（P0）**：
   - **隐患 A（混合宽度槽 panic）**：[wimmer/regalloc.rs:1205](../../../crates/kfrc-cfg-x64/src/wimmer/regalloc.rs#L1205) 存在 `debug_assert!(*w == 0 || *w == n, "slot {s} used with two widths")`。若在 `color_spill_slots` 之前把 `Float`(1u) / `Vec128`(2u) / `Vec256`(4u) / `Vec512`(8u) 的 `Loc::Scratch` 都改写成同一个 `Loc::Stack(scratch_slot)`，会立刻触发 panic！
     - **修复（推荐方案 A）**：在 `resolve_edits`（L5737–5749）与 `sequence_edits`（L6001）按 **`class.bank() == 1`** 识别全部 Bank-1 环拷贝（覆盖 `Float`！避免 `Float` 环拷贝误落到 GPR `R11`），并为 `{1u, 2u, 4u, 8u}` 各自按需延迟分配专属 `bank1_scratch_slot[bucket]`（每个函数至多用 1–2 个桶，绝不同槽混宽度，与 `color_spill_slots:1205` 天然兼容）；或采用方案 B（保留 `Loc::Scratch` 穿过 `color_spill_slots`，着色完成后在溢出区尾部追加唯一按最大 Bank-1 宽度分配的 `bank1_scratch_slot`）。
   - **隐患 B（非交换 legacy 2-address SSE2 / SHA-NI 不可编码）**：[wimmer/regalloc.rs:88-95](../../../crates/kfrc-cfg-x64/src/wimmer/regalloc.rs#L88-L95) 的 `INST_REUSE_HINT` / `AVOID_LINK` 仅是**软提示**；当 16 个 XMM 全部开放分配（零预留 XMM scratch）且处于 `!use_vex_128`（非 AVX 函数）或 7 条 legacy SHA-NI 指令时，Wimmer 仍合法地分配 `dst == rhs && dst != lhs`，导致 `FloatBinOpXmm(Sub/Div)`、`FloatUnaryXmm(MinNum/MaxNum/Minimum/Maximum)`、`Simd128Xmm(Sub*/CmpGtS*/Pshufb/Palignr/PmaddUbSw/Shl32/Pack*/Aes*/Sha*)` 与 `MovHiToXmm` 执行 `movaps dst, lhs` 时踩毁 `rhs` 而**无法编码**（GPR `Sub` 靠 `neg; add`、其余靠预留 `R11`，但浮点/SIMD 无此技巧）。
     - **修复**：在 `ra_bridge` 中，对 `!use_vex_128` 下的全部非交换 2-address legacy SSE2 指令以及全部 7 条 SHA-NI 指令，将 `dst` 标记为 **`OperandKind::EarlyDef`**（硬性禁止 Wimmer 分配 `dst == rhs`），或在 `!use_vex_128`/SHA-NI 函数中从 Bank-1 可分配集合保留 `xmm15` 作为 2-address 暂存寄存器（推荐 `EarlyDef`，在无冲突时保持全部 16 个 XMM 可用）。

### 2.2 栈对齐：私有溢出槽、可取址局部和 ABI 外发参数与 `bridge.rs` / `GapResolver` 完整修复（P0）

1. **区分栈区域；动态帧重对齐的 4 条硬不变量（P0 审查修正）**：
   - **Wimmer 私有溢出槽（不可取址）**：普通 SysV x86-64 调用只保证 **16B** 对齐，私有 spill 槽永不向外暴露 `&T` 地址。`GapResolver` 对 `Vec256` 栈溢出/重载一律发非对齐 **`vmovdqu`**，对 `Vec512` 一律发 **`vmovdqu64`**（仅 reg-reg `Mov` 用 `vmovdqa`/`vmovdqa64`），`Vec128` 保证 16B 对齐可发 `vmovdqa`/`movdqa`（或统一 `vmovdqu` 在 Zen 4 零额外惩罚），杜绝 `#GP` 崩溃；
   - **可取址用户 `StackSlot`（`align > 16`，如 `#[repr(align(32))]` / `#[repr(align(64))]` 或按 `&T` 传给外部函数的宽向量）**：基线 [build.rs:1764-1793](../../../crates/kfrc-cfg-ir/src/build.rs#L1764-L1793) 会把真实对象地址交给 callee，而 [isel/slots.rs:482-514](../../../crates/kfrc-cfg-x64/src/isel/slots.rs#L482-L514) 只对齐相对偏移、[encode.rs:315-332](../../../crates/kfrc-cfg-x64/src/encode.rs#L315-L332) 仅维持 16B 帧基址对齐（当 `rbp % 32 == 16` 时，`rbp - 32` 仍是 `16 mod 32`，违反 Rust 引用对齐 UB！）。
   - **ABI 外发区（L44）**：每个调用点从 `CallLayout.outgoing_stack` 提供字节数和绝对对齐。`frame_align = max(16, max_local_slot_align, max_outgoing_stack_align)`。即便函数没有局部槽，传第九个 32B/64B 向量也须在 `call` **之前**使 `%rsp` 满足相应对齐；进入 callee 时以 `%rsp + 8` 计。只对齐相对偏移不够。
   - **动态帧重对齐协议（`frame_align > 16`，4 条必须同时满足）**：
     1. **Callee-saved 保存与尾声恢复**：先 `push rbp; mov rbp, rsp`，紧接在 `and rsp, -(align)` **之前** `push used_callee_saved...`（或保存在固定 `[rbp - 8*k]`），再执行 `and rsp, -(frame_align as i64); sub rsp, aligned_frame_size`；尾声绝不可只发 `mov rsp, rbp; pop rbp`（会跳过 callee-saved 恢复！），必须发 **`lea rsp, [rbp - cs_bytes]; pop used_callee_saved...; pop rbp`**（且 `shrink_wrap` 在 `frame_align > 16` 时关闭）；
     2. **外发栈参预留区（禁止函数中间动态调整 `rsp`）**：[bridge.rs:625-735](../../../crates/kfrc-cfg-x64/src/wimmer/bridge.rs#L625-L735) 对带栈参的 `CallDirect`/`CallIndirect` 会在调用前后发 `sub rsp, stack_alloc`/`add rsp, stack_alloc`，会令其间的 `[rsp + disp]` 溢出重载与 `SlotAddr` remat 全部错位！在重对齐模式下必须在静态对齐帧底部预留 `[rsp + 0 .. max_outgoing_arg_bytes]`（按 `frame_align` 向上对齐），令调用点直接写 `[rsp + arg_off]` 而不再动态移动 `rsp`；
     3. **`aligned_frame_size` 与 `rsp_local_top` 均按 `frame_align` 对齐**：[bridge.rs:1788-1803](../../../crates/kfrc-cfg-x64/src/wimmer/bridge.rs#L1788-L1803) 的 `rsp_local_top` 原先按 16B 对齐（若 `top = 80, off = -64` 则 `[rsp + 16]` 仍非 64B 对齐），必须向上对齐至 `frame_align`，保证 `slot_offsets[si]` 反转到 `[rsp + rsp_local_top + off]` 后精确落在 `align` 倍数处；
     4. **仅重写负偏移局部 `[rbp - off]`，保留正偏移栈传入参**：[bridge.rs:1900-1908](../../../crates/kfrc-cfg-x64/src/wimmer/bridge.rs#L1900-L1908) 在有栈传入参或 `InlineAsmRendered` 时 `can_use_rsp_frame == false` 会跳过重写；重对齐模式下必须**独立于 `can_use_rsp_frame`**，把全部负偏移局部槽寻址（含 `InlineAsmRendered` 的 `FromSlot`/`out_gprs`/`out_xmms`）改写为 `[rsp + rsp_local_top + off]`，同时原样保留正偏移栈传入参 `[rbp + 16 + ...]`。
2. **修复 RBP 向下偏移方向与 `!spill_first` 16B 对齐（[bridge.rs:1805-1833](../../../crates/kfrc-cfg-x64/src/wimmer/bridge.rs#L1805-L1833)）**：
   - `use_rsp_frame`（向上生长 `[rsp + 0 ..]`）：`disp = (slot * 8) as i32`；
   - `!use_rsp_frame`（向下生长 `[rbp - spill_base ..]`，无动态重对齐时）：
     - `!spill_first` 时 `spill_base = align_up(mfunc.local_frame_bytes, 16)`（修复当前仅 8B 对齐问题）；
     - **`disp = -((spill_base + (slot + class.slot_units()) * 8) as i32)`**（防止 16/32/64B 写穿低槽位或保存的 `%rbp`）；
     - 启用动态帧重对齐时，局部槽与私有 spill 均按 `[rsp + max_outgoing_arg_bytes + ...]` 向上寻址（`rbp` 专用于尾声恢复、callee-saved 基准与正偏移栈传入参 `[rbp + 16 + ...]`）；
     - **`emergency_disp` 显式按 1-unit 计算**：`emergency_disp = spill_disp(ra_out.num_spill_slots, RegClass::Int)`（同步更新 `bridge.rs:1936-1940` 传入 `eliminate_dead_spill_stores` 的 `spill_offsets` 闭包为 `|u| spill_disp(u, RegClass::Int)`，并确认 `needs_stack_to_stack_scratch` 在 Bank-1 `Stack -> Stack` 与 `r11_live` 共存时正确触发）。
3. **新增 8B 标量 `Float` 访存指令并接入全部 Post-RA 访存分析（防止踩相邻 8B 槽或被误删！）**：
   - `RegClass::Float` 占 1 unit（8B），必须在 `mir.rs` / `encode.rs` 新增 **`LoadFloat { dst: XmmReg, mem, is_f32 }` / `StoreFloat { src: XmmReg, mem, is_f32 }`**（`movsd`/`vmovsd`），绝不能复用 16B `LoadXmm128`/`StoreXmm128`；
   - **全链路接入必查点**：必须同步将 `LoadFloat`/`StoreFloat` 接入 [regalloc/post_cfg.rs:92-193](../../../crates/kfrc-cfg-x64/src/regalloc/post_cfg.rs#L92-L193) `visit_inst_mem`（否则 Bank-1 `Float` `Stack -> Stack` 经 `R11` 写的 8B `Store` 会被 `eliminate_dead_spill_stores` 误删！）、[regalloc/peephole.rs:502-524](../../../crates/kfrc-cfg-x64/src/regalloc/peephole.rs#L502-L524) `inval_mem_write(mem, 8, ...)`（防 `mem_cache` 跨 `StoreFloat` 误转发）、以及 `mir.rs::for_each_mem_op`/`for_each_use_reg` 与全部 RSP/RBP 帧偏移重写函数。
4. **补齐 `Vec128/256/512` 的 `Stack -> Stack` 边拷贝与 `RematBase` `R11` 保护（[bridge.rs:2138-2188](../../../crates/kfrc-cfg-x64/src/wimmer/bridge.rs#L2138-L2188)）**：
   - 当全部 16 个 XMM 均可分配时，`GapResolver` 没有预留 XMM 暂存寄存器；对 `(Loc::Stack(s), Loc::Stack(d), class)` 且 `class.slot_units() > 1`，通过 `PReg::R11`（若 `r11_live` 则先经 `emergency_disp` 保存/恢复）循环执行 `slot_units` 次 8B `Load`/`Store` 搬移；
   - **修复 [bridge.rs:2166-2188](../../../crates/kfrc-cfg-x64/src/wimmer/bridge.rs#L2166-L2188) `RematBase(_, None)` 踩活 `R11`**：当前 `let save = r11_live && !from.uses_scratch()` 在同 gap 后续 edit 仍读取 `Loc::Scratch`（`R11`）时会错误置 `false` 而覆写 `R11`；须改为 `let save = r11_live && scratch_read_by_later_edit`（或仅在 `from` 是最后一次读 `Loc::Scratch` 时省略保存）。
5. **补齐 `bridge.rs` 其余 GPR-only 假定、SysV `>8` 浮点/向量栈参、与 `PassMode::IndirectOnStack`**：
   - `MFunc` 新增 `vreg_classes: Vec<RegClass>`、`func_allows_avx: bool`、`ret_is_wide_vec: bool`、`frame_align: u32`（综合局部槽与各 `CallLayout`）、`target_features: TargetFeatureSet`，废弃 `ra.vreg_class.resize(nv, RegClass::Int)`（L1636）；
   - `construct_strict_ssa` 继承 phi/重命名 `RegClass`。入口物理值由 ABI 的 `EntryBinding` 提供；只有 IR 显式允许的 `Undef` 才能按类选择合法填充值（例如 Bank 1 的 `VecZero`）。其他无定义的使用报错。`reg_hints` 只影响分配代价，不得授权读取入口寄存器或补零（L52）；`emit_phys_parallel_copy` 区分 Bank 0/1；
   - `caller_saved_set`（L50–60）加入全部 16 个 Bank-1 物理寄存器；`CallDirect`/`CallIndirect`/`TailCallDirect` 携带 `has_wide_vec_arg: bool`，与 `Ret` 一同按真实 `FnAbi` 登记 **`xmm0..7`/`ymm0..7`/`zmm0..7`（对应 `PassMode::Vector { bytes: 16 | 32 | 64 }`）** 的固定参数使用与 `xmm0..1`/`ymm0`/`zmm0` 返回定义约束；`RematKind::VecZero(RegClass)` 目标为 `Loc::Stack` 时直接向目标栈槽写 0（标量 `mov qword ptr [mem], 0` 分块）或经零向量写回，绝不经 `R11` 混类；
   - **修复 SysV `>8` 浮点/向量栈参（现网已坏！）与 `PassMode::IndirectOnStack`**：[isel/xmm.rs:732-760](../../../crates/kfrc-cfg-x64/src/isel/xmm.rs#L732-L760) 当前把第 9+ 个浮点/向量参数塞入 `gpr_args: Vec<Reg>`（既违背 SysV ABI 又与 callee [isel/block.rs:58-64](../../../crates/kfrc-cfg-x64/src/isel/block.rs#L58-L64) 冲突，且 Bank-1 `VReg` 根本无法放入 GPR 列表！），须改为压入独立 `stack_args` 并按 SysV psABI §3.2.3 自然对齐（`8/16/32/64B`，同步对齐 callee `stack_slot_idx` 及 `can_sibling_tco` 校验 `>8` 向量参和 `ret_is_wide_vec`）；同时在 `build.rs` 与 `isel` 完整处理 [rustc_codegen_kfrc/src/abi.rs:297](../../../crates/rustc_codegen_kfrc/src/abi.rs#L297) 产出的 `PassMode::IndirectOnStack`（禁止落入 `_ =>` 误编为 1-GPR）。

**从 `FnAbi` 到机器调用只构造一次 `CallLayout`（L44、L53）。** 直接、间接与候选尾调用共用实参/返回位置、隐式固定寄存器及 `outgoing_stack { size, align }`；isel、RA、帧布局与尾调判定消费同一结果。SysV C 变参必须在转移控制前定义 `%al`（所用向量实参寄存器数的合法上界，0–8）；当前支持的纯整数调用取 0。RA 把它视为与 `%rax` 重叠的固定 use，不能在写 `%al` 时破坏间接目标。若调用者的传入栈区不能满足尾调的大小与绝对对齐，则发普通调用。显式 `Call; Trap` 且 callee 可能返回时，须保留 trap；仅凭冷块、无后继或相邻 `Trap` 不能把调用改成跳转或删掉 trap。省略须有可信不返回契约；`Unreachable` 按自身语义处理。

**最后一次物理 CFG 改写后的 EFLAGS（L45）。** [尾合并](../../../crates/kfrc-cfg-x64/src/regalloc/post_cfg.rs#L744)可能把 `SetB` 或 `Adc` 移到新后继、把比较留在前驱。编码器选择 `xor r,r` / `or r,-1` 前须从后继向前传播仍活跃的标志位，并按实际指令的读、写、保留效果处理（如 `inc` 保 CF）；也可禁止切开仍活跃的定义–使用链。按块从空集开始反扫无法保证跨边语义。门禁见[清雷清单](known-landmines.md#type-contracts)。

### 2.3 `mir.rs`：`PReg` 与 `XmmReg` 严格分离（拒绝 `16..32` 混编）

**审计修复（P1）**：不把 XMM 塞进 `PReg(16..32)`——因为 [peephole.rs:793-810](../../../crates/kfrc-cfg-x64/src/regalloc/peephole.rs#L793-L810) 的 `zext32: u16`（`1u16 << p`）、`reg_imm: [Option<i64>; 16]`、[eval.rs:14-15](../../../crates/kfrc-cfg-x64/src/eval.rs#L14-L15) 全假设 `PReg` 范围 `0..16`。
- **正确设计**：保持 `PReg(0..15)` 纯表示 GPR，新增独立类型 `XmmReg(pub u8)`（范围 `0..15`）与 `XmmOperand = VReg | XmmReg`；在 `ra_bridge` 与 Wimmer 交互时映射为 `WPReg(0..15)`（Bank 0）与 `WPReg(16..31)`（Bank 1）。
- 同步修复 [post_cfg.rs:286-288, 673-681](../../../crates/kfrc-cfg-x64/src/regalloc/post_cfg.rs#L286-L288) 与 [encode.rs:121](../../../crates/kfrc-cfg-x64/src/encode.rs#L121)：`zero_epilogue` 与 `epilogue_bytes` 统一按 `uses_wide_vec && func_allows_avx && !ret_is_wide_vec` 计入 3B `vzeroupper`。

### 2.4 `encode.rs` 全量清零隐式 XMM 踩踏 + 统一 VEX 防 AVX-SSE 降频

清零以下全部隐式 `xmm0..2`/`xmm15` 暂存踩踏（按 `82b2a3a` 精确行号，改为 `isel` 拆指令或 MIR 显式 `EarlyDef` 临时 `VReg`）：
1. **[encode.rs:1456-1482](../../../crates/kfrc-cfg-x64/src/encode.rs#L1456-L1482)**：`MovHiToXmm` / `MovHiFromXmm`（原计划漏列！隐式踩 `xmm2`/`xmm15`）；
2. **[isel/inst.rs:2179-2191](../../../crates/kfrc-cfg-x64/src/isel/inst.rs#L2179-L2191)**：`lower_copy_bytes` 32–64B 内联拷贝（原计划漏列！硬编码 `xmm2`，改为申请 Bank-1 `VReg`）；
3. **[encode.rs:1969-2090](../../../crates/kfrc-cfg-x64/src/encode.rs#L1969-L2090)**：`emit_float_cast_xmm`（隐式踩 `xmm0..2`；**注意**：当前 `MInst::FloatCastXmm` 的 `dst`/`src` 均为 GPR `Reg`，内部经 `xmm0` 中转，且涵盖 3 种跨 Bank 形态——`FloatToFloat(Xmm→Xmm)`、`IntToFloat(GPR→Xmm)`、`FloatToInt(Xmm→GPR)`，其中 `u64 ↔ f32/f64` 还需显式 GPR + XMM 临时 `VReg`！须在 `mir.rs` 拆为 3 个清晰带 Bank 类型的变体而非单一 `FloatCastXmm`）；
4. **[encode.rs:2092-2135](../../../crates/kfrc-cfg-x64/src/encode.rs#L2092-L2135)**：`emit_float_unary_xmm`（无寄存器字段，硬编码 `xmm0`/`xmm1`）；
5. **[encode.rs:2152-2351](../../../crates/kfrc-cfg-x64/src/encode.rs#L2152-L2351)**：`emit_simd128_xmm`（`CmpEq64`/`CmpLtS*`/`CmpGtU*`/`CmpLtU*`/`MinS8`/`MaxS8` + L2242–2249 `Bitmask16` 隐式踩 `xmm1..2`；保留 `Sha256Rnds2` 硬件 `xmm0` 为显式固定约束）；
6. **[encode.rs:2576-2593](../../../crates/kfrc-cfg-x64/src/encode.rs#L2576-L2593)**：`emit_simd_wide_xmm`（`CmpGtU8`/`CmpLtU8` 隐式踩 `ymm0`/`ymm1` 且同 `CmpLtS8/16/32` L2573–2575 一样忽略 `rhs_mem`，一并修复）。

**消除 AVX-SSE Transition Stall、条件 `vzeroupper` 与完整 `op × width × target_features` 合法性矩阵（P0 审查补全）**：
- **AVX 特征门控（覆盖 128-bit VEX 与 `vzeroupper` 本身，杜绝非 AVX CPU `SIGILL`！）**：当前 [encode.rs:46-61](../../../crates/kfrc-cfg-x64/src/encode.rs#L46-L61) 只要任意块里有 `InlineAsmRendered` 包含子串 `"ymm"`/`"zmm"` 就会令整函数 `uses_wide_vec = true`（即便该函数未开 `avx` target feature、仅在运行时 `is_x86_feature_detected!` 分支内联汇编用了 `ymm`）。因此**统一 128-bit VEX 编码与 `vzeroupper`（`C5 F8 77` 本身即为 AVX 指令！）都必须受 `func_allows_avx` 保护**（`use_vex_128 = uses_wide_vec && func_allows_avx`，`emit_vzeroupper_base = uses_wide_vec && func_allows_avx`），非 AVX 函数里标量/SSE2 路径与 `call`/`tailcall`/`ret` 均绝不发 VEX 或 `vzeroupper`。
- **活跃 YMM/ZMM 感知的 `vzeroupper`（覆盖 `Ret` / `CallDirect` / `CallIndirect` / `TailCallDirect`，修复 [encode.rs:948-981, 1063-1070](../../../crates/kfrc-cfg-x64/src/encode.rs#L948-L981)）**：
  - `Ret` 前：仅当 `uses_wide_vec && func_allows_avx && !ret_is_wide_vec` 时发射 `vzeroupper`（`PassMode::Vector { bytes: 32 | 64 }` 返回值严禁清高位！）；
  - `CallDirect` / `CallIndirect` / **`TailCallDirect`** 前：仅当 `uses_wide_vec && func_allows_avx && !call_has_wide_vec_arg` 时发射 `vzeroupper`（含 `ymm0..7`/`zmm0..7` 实参的常规调用与尾调用均严禁清高位！）；
  - **SHA-NI 混用宽向量安全约束**：`vzeroupper` 会清零全部 `ymm0..15`/`zmm0..15` 高位，**严禁在 `encode.rs` 中不告知 Wimmer 就于 SHA-NI 前静默插 `vzeroupper`**（否则会踩毁跨 SHA-NI 存活的 `Vec256`/`Vec512`！）；若要在 `uses_wide_vec && func_allows_avx` 函数中于 SHA-NI 前发 `vzeroupper`，必须在 `ra_bridge` 显式声明该 SHA-NI 指令 clobber 全部宽向量高位（促使 Wimmer 溢出/重载跨指令存活的 `Vec256`/`Vec512`），或直接不在 SHA-NI 前插 `vzeroupper`；
  - `post_cfg.rs` 与 `encode.rs:121` 估算尾声大小与 `zero_epilogue` 时同步使用 `uses_wide_vec && func_allows_avx && !ret_is_wide_vec`。
- **`op × width × target_features` 三态合法性矩阵（杜绝 `#UD` 与 [encode.rs:2517-2542](../../../crates/kfrc-cfg-x64/src/encode.rs#L2517-L2542) 512-bit + [encode.rs:2649](../../../crates/kfrc-cfg-x64/src/encode.rs#L2649) 256-bit `unreachable!`）**：
  所有向量操作经 MIR 转换与 `verify_lir`（及 `encode.rs` 前置校验）均按 rustc 真实有效特征集查询 `simd_legality(op, width_bits, effective_features) -> Native | SplitToNarrower(128 | 256) | Reject`（单指令级细分特征约束：`Pshufb`/`PmaddUbSw`/`Palignr` 须 `ssse3`；`PackUsDw` 须 `sse4.1`；`VcvtPh2Ps`/`VcvtPs2Ph` 须 `f16c + avx`；`Aes*` 须 `aes`；128-bit `Pclmul*` 须 `pclmulqdq`；**256/512-bit `Pclmul*`（[encode.rs:2525-2540, 2603-2618](../../../crates/kfrc-cfg-x64/src/encode.rs#L2603-L2618)）必须显式要求 `vpclmulqdq`（Ice Lake / Zen 4），不可仅凭 `avx2`/`avx512f` + `pclmulqdq` 放行！**）：

  | 目标有效特征组合 | `Vec128` 规则 | `Vec256` 规则 | `Vec512` 规则 |
  | :--- | :--- | :--- | :--- |
  | **基础 x86-64（仅 SSE2）** | 仅 SSE2 操作 `Native`（legacy 编码，禁 VEX）；SSSE3/SSE4.1+/AES/PCLMUL/F16C/SHA `Reject` | 全量 `SplitToNarrower(128)`（若元素 op 合法）或 `Reject` | 同左（按 4×128 分块或 `Reject`） |
  | **仅 AVX1（无 AVX2）** | 合法 SSE2..SSE4.2/AES/PCLMUL/F16C 操作可用 128-bit VEX `Native`；SHA-NI 维持 legacy | 仅 256-bit 浮点与按位运算 `Native`；**所有 256-bit 整型运算（含 `BroadcastVec256` `vpbroadcastb`）`SplitToNarrower(128)` 或 `Reject`** | `SplitToNarrower(256)` / `SplitToNarrower(128)` 或 `Reject` |
  | **AVX2（含/不含 SHA-NI、VPCLMULQDQ）** | `use_vex_128` 开启时非 SHA-NI 合法操作统一 VEX 128-bit `Native`；**7 条 SHA-NI 指令（[encode.rs:2322-2324](../../../crates/kfrc-cfg-x64/src/encode.rs#L2322-L2324)）无 VEX 形式，强制保持 legacy `0F 38`/`0F 3A` 编码**（若混用宽向量插 `vzeroupper` 须先在 `ra_bridge` 声明宽向量 clobber） | AVX2 白名单支持操作 `Native`（256-bit `Pclmul*` 额外须 `vpclmulqdq`）；其余未在 [encode.rs:2550-2648](../../../crates/kfrc-cfg-x64/src/encode.rs#L2550-L2648) 支持的 256-bit 操作（如 `Bitmask16/32/64`、`CmpGtU16/32`、`PsadBw`、`Pmadd*`、`Shl32`、`Pack*` 等）强制 `SplitToNarrower(128)` 或 `Reject`，彻底根除 L2649 `unreachable!` | `SplitToNarrower(256)` / `SplitToNarrower(128)` 或 `Reject` |
  | **仅 AVX-512F（无 AVX-512BW / VL）** | 同 AVX2 规则（无 `avx512vl` 时不发 EVEX 128） | 同 AVX2 规则（无 `avx512vl` 时不发 EVEX 256） | 仅 32/64-bit 整型与浮点及按位运算 `Native`（EVEX 512；512-bit `Pclmul*` 额外须 `vpclmulqdq`）；**8/16-bit 字节/字运算（`Add8/16`、`CmpEq8/16`、`MinU8`、`Pshufb` 等需 `avx512bw`）强制 `SplitToNarrower(256)` 或 `Reject`**，彻底根除 [encode.rs:2517-2542](../../../crates/kfrc-cfg-x64/src/encode.rs#L2517-L2542) `unreachable!` |
  | **AVX-512F + BW + VL** | 全部合法操作 `Native`（SHA-NI 仍保持 legacy 编码例外） | 全部合法操作 `Native` | 全部白名单 512-bit 操作 `Native`（`Pclmul*` 仍须 `vpclmulqdq`），其余 `SplitToNarrower(256)` 或 `Reject` |

### 2.5 `InlineAsmRendered` + `__kfrc_x86_asm_*` 合流 Wimmer 与安全退役旧线性扫描

1. **补齐两条内联汇编路径的 XMM clobber 追踪**：
   - 路径 1（`Opcode::InlineAsm` → `MInlineAsm`）：为 [mir.rs:185-194](../../../crates/kfrc-cfg-x64/src/mir.rs#L185-L194) `MInlineAsm` 新增 `xmm_clobber_mask: u16`，在 [isel/inst.rs:2281-2433](../../../crates/kfrc-cfg-x64/src/isel/inst.rs#L2281-L2433) 保留 `in_xmm_mask | out_xmm_mask`、显式 XMM clobber 及 `clobber_abi_c` 对应的全 16 XMM clobber；同时扩展 `MAsmXmmIn`/`MAsmXmmOut` 直接接受 Bank-1 `XmmOperand`（修复 Stage 2a `Float` 迁 Bank-1 后 [isel/inst.rs:2458-2465](../../../crates/kfrc-cfg-x64/src/isel/inst.rs#L2458-L2465) `FromGpr` 错类及 Stage 2b `resolve_asm_slot_offset` 宽向量无槽崩溃）；
   - 路径 2（`__kfrc_x86_asm_<desc>` 合成调用）：修复 [asm.rs:149-152](../../../crates/kfrc-cfg-x64/src/asm.rs#L149-L152) `AsmDesc::parse` 当前直接丢弃 `kx<n>` XMM clobber 的遗留问题，将其完整传给 `ra_bridge`。
2. **`ra_bridge` 完整支持 `InlineAsmRendered`（补齐 2 个 P0 缺口）**：
   - **并入 callee-saved clobber**：[wimmer/regalloc.rs:5787-5791](../../../crates/kfrc-cfg-x64/src/wimmer/regalloc.rs#L5787-L5791) 的 `ra_out.used` 仅记录分配给 `VReg` 的寄存器、不包含 `clobbers` 与 `Operand::Phys`！[bridge.rs:1762-1768](../../../crates/kfrc-cfg-x64/src/wimmer/bridge.rs#L1762-L1768) 计算 `used_callee_saved` 时必须显式并入 `InlineAsm`/`InlineAsmRendered` 的 `clobber_mask`/`out_gprs`（否则 `rbx`/`r12..r15` 会漏保存/恢复！）；
   - **前置展开 `in_xmms`/`in_gprs`/`out_gprs`/`out_xmms`**：[encode.rs:1645-1654](../../../crates/kfrc-cfg-x64/src/encode.rs#L1645-L1654) 仅编码 `asm.rendered` 字节，必须在 `bridge.rs::expand_fixed_ops` 中按旧 [rewrite.rs:1068-1170](../../../crates/kfrc-cfg-x64/src/regalloc/rewrite.rs#L1068-L1170) 的语义展开全部 `in/out` 搬移，同时保留 `can_use_rsp_frame = false` 并取消 [bridge.rs:1522-1528](../../../crates/kfrc-cfg-x64/src/wimmer/bridge.rs#L1522-L1528) 的回退错误。
3. 将 [regalloc/mod.rs:73-94](../../../crates/kfrc-cfg-x64/src/regalloc/mod.rs#L73-L94) 对 Wimmer `Err` 静默回退到旧 GPR-only 线性扫描的逻辑改为 **fail-fast**，并**立即删除 [regalloc/mod.rs:80](../../../crates/kfrc-cfg-x64/src/regalloc/mod.rs#L80) 每个函数分配前的整份 `mfunc.clone()`**（消除全程序每函数一次 `MFunc` 深拷贝）；Stage 2b 删除旧线性扫描前先迁出 `RegAllocStats`、`allocate_registers` 与 `shift_local_rbp_offsets`（[regalloc/mod.rs:1663](../../../crates/kfrc-cfg-x64/src/regalloc/mod.rs#L1663)）。
4. **细粒度审查热路径/卫生清理**：
   - 将 [bridge.rs:1737, 1942](../../../crates/kfrc-cfg-x64/src/wimmer/bridge.rs#L1737) 每函数调用 2 次的未缓存 `std::env::var_os("KFRC_DUMP_WIMMER")` 收口进 `PassEnv` `OnceLock`；
   - 清理 [wimmer/regalloc.rs:1](../../../crates/kfrc-cfg-x64/src/wimmer/regalloc.rs#L1) 整文件 `#![allow(dead_code)]`、[wimmer/mod.rs:9, 11](../../../crates/kfrc-cfg-x64/src/wimmer/mod.rs#L9) 额外 `#[allow(dead_code)]` 与 L308/314/1528/1535 遗留 `FORGE_*` 环境变量开关。

---

## 3. Stage 2a → Stage 2b：零冲突两步切入 Bank 1（先 `Float/Simd128` 后 `Vec256/512`）

**为什么把子步骤顺序定为 `Stage 2a (Float+Simd128) → Stage 2b (Vec256/512)`？**
- 若先迁 `Vec256/512` 后迁 `Float+Simd128`，过渡期间 Wimmer Bank 1 会与 `isel/xmm.rs`（12 个 `MInst` + 跨块 `LoopXmmPlan` + `CopyBytes` `xmm2`）同时竞争 `xmm0..15`，极易产生静默踩踏；
- 调整后：**Stage 2a 零 IR 改动**，只需对遗留的 **5 个** `VecWide` 指令加临时桥接保护（且对混用函数禁用 `LoopVecPlan`），先彻底清空 `isel/xmm.rs` 缓存与 `LoopXmmPlan`；随后 **Stage 2b** 推进一等 SSA `Vec256`/`Vec512` 时，Bank 1 已完全由 Wimmer 独占，彻底零冲突！

### Stage 2a：`Float` + `Simd128` 迁入 Wimmer Bank 1 + 清理 `isel/xmm.rs`（净删 ~1,140 行）
1. 虚拟化全部 64/128-bit XMM `MInst`：`MovToXmm`、`MovHiToXmm`、`MovFromXmm`、`MovHiFromXmm`、`MovXmm`、`LoadFloat`（IR `f32` 为 4B `movss`、`f64` 与 `GapResolver` spill 为 8B `movsd`）、`StoreFloat`、`LoadXmm128`、`StoreXmm128`、`FloatBinOpXmm`、`FloatCmpXmm`、拆分后的 3 种 `FloatCast*`（`FloatToFloat` / `IntToFloat` / `FloatToInt`）、`FloatUnaryXmm`、`Simd128Xmm`（`Sha256Rnds2` 用 `xmm0` 固定操作数约束），以及 `lower_copy_bytes` 的 16B `VReg`；同步清零 [known-landmines.md](known-landmines.md) §2 Group 1（L6–L12、L17：跨 Bank `Transmute`/`Neg`/`Abs`/`CopySign`/`Select`/`Const`/`ParallelCopy`/7 个合成 libm `CallDirect`/`PackWords`-`ExtractWord`/透明 `Adt`/`CallIndirect` `Cast` 返回）与 Stage 1 后端暗桩（L31–L34：TLS `r12` SIB、`flags_live`、`peephole` `zext32`、`asm_x86` XMM clobber），并扩展 [isel/slots.rs:1859-1997](../../../crates/kfrc-cfg-x64/src/isel/slots.rs#L1859-L1997) `eliminate_dead_vreg_defs` 支持 Bank-1 `Xmm` `VReg`；
2. 过渡期（仅 Stage 2a 持续到 Stage 2b 前）：对含任意 Bank-1 `VReg` 的函数禁用旧 `LoopVecPlan`，并在 `ra_bridge` 为 5 个旧 `VecWide` 指令登记固定 Bank-1 读写约束；
3. **精准拆分并删除**：先将 [isel/xmm.rs:501-862](../../../crates/kfrc-cfg-x64/src/isel/xmm.rs#L501-L862) 的 ~360 行通用标量/ABI 辅助（`alloc_vreg`、`vreg_of`、`is_128_int`、`match_shrd64_or`、`emit_sext_from_bits`、`emit_canonicalize_*`、`expand_call_args_abi`）迁入 `isel/mod.rs` / `isel/abi.rs`，再**整体删除** [isel/xmm.rs:1-500](../../../crates/kfrc-cfg-x64/src/isel/xmm.rs#L1-L500) XMM 缓存（~500 行）与 [isel/slots.rs:1219-1857](../../../crates/kfrc-cfg-x64/src/isel/slots.rs#L1219-L1857) `LoopXmmPlan`（~639 行；保留 L6–533 `assign_colored_slot_offsets` 与 L1859–1997 通用尾块/死定义辅助）。

### Stage 2b：一等 SSA `Vec256`/`Vec512` + 删除 `LoopVecPlan`（净删 ~1,660 + 3,830 行，兑现 `SlimAVX2<3>`）
1. 落地 [ir-and-simd.md](ir-and-simd.md) 全部前端（`rustc_codegen_kfrc` 128-bit `u128` 迁移至 `TypeShape::Simd`）、IR 与中端全部 `<=16B` 修复（`TypeShape::Simd`、`build.rs` `can_be_pure_ssa`/`Transmute`/`Aggregate`/`classify_slot_locals`/`InlineAsm`、3 个静态形态 `Vec*` 操作码、`mem_access_bytes`、`sroa.rs` 全部 6 处、`copy_fwd.rs` 新 `Load` 转发、`loops/promote.rs`、`inplace_nrvo.rs`、`eval.rs`、`abi.rs`、`CanonView`），以及 6 处 `isel` 的 `PassMode::Vector { bytes: 32 | 64 }` 支持；
2. 虚拟化 `LoadVecWide`、`StoreVecWide`、`MovVecWide`、`BroadcastVec256`、`SimdWideXmm`，并按**严格内存安全前置条件**执行 `Load(Vec) -> VecBinOp` 的 `rhs_mem` reg-mem 融合（P0 审查修正，反例：`old = load(p); store(p, new); res = xor(mask, old)` 若仅按单用折入末尾 `vpxor ..., [p]` 会误读 `new`！对比 [isel/simd.rs:946-956](../../../crates/kfrc-cfg-x64/src/isel/simd.rs#L946-L956) 旧内存型宽向量与 [isel/block.rs:496-516](../../../crates/kfrc-cfg-x64/src/isel/block.rs#L496-L516) 现有标量融合）：
   - 仅当 **① `Load` 与 `VecBinOp` 位于同一基本块**、**② `Load` 单用且字节宽度精确匹配**、**③ 两者之间无任何可能改写该内存区间的指令**（零 `Store`/`CopyBytes`/`Call`/`CallIndirect`/`InlineAsm`/`Fence`，或经 `AliasDomain` + `EscapeState` 证明不相交，例如 `AliasDomain::ReadOnlyConst`）时，才允许把 `Load` 折入 `rhs_mem`（可交换操作可对调操作数折入 `lhs`；不可交换操作仅折 `rhs`）；
   - 确保 Bank-1 宽向量 `Edit` 触发 `uses_wide_vec`（按 `func_allows_avx` 与活跃寄存器门控发射条件 `vzeroupper` + 统一 VEX 128-bit 编码 + 私有栈溢出强制 `vmovdqu`/`vmovdqu64`）；同步更新 [kfrc-cfg-x64/src/eval.rs](../../../crates/kfrc-cfg-x64/src/eval.rs) 支持 256/512-bit 向量寄存器、`XmmReg`、`LoadFloat`/`StoreFloat`、拆分后的 `FloatCast*` 与动态帧重对齐。
3. **精准剥离并删除**：先保留 [isel/simd.rs:6-257, 1041+](../../../crates/kfrc-cfg-x64/src/isel/simd.rs#L6-L257) 通用标量辅助（`emit_cmp`/`lower_fused_select`/`select_mem_op`/`try_lower_unsigned_const_div_rem`），以及 [regalloc/mod.rs:1663](../../../crates/kfrc-cfg-x64/src/regalloc/mod.rs#L1663) `shift_local_rbp_offsets`/`RegAllocStats`/`allocate_registers`；随后**整体删除**：[isel/slots.rs:539-1217](../../../crates/kfrc-cfg-x64/src/isel/slots.rs#L539-L1217) `LoopVecPlan`（~679 行）、[isel/simd.rs:258-1040](../../../crates/kfrc-cfg-x64/src/isel/simd.rs#L258-L1040) `vec_slots` LRU 缓存与 `flush_*`（~780 行）、`isel/block.rs` `detour` 重载跳板（~200 行）、以及旧线性扫描 `regalloc/{mod,rewrite}.rs`（~-3,830 行）。
