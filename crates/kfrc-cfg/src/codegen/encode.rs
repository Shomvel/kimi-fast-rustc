//! Direct x86-64 binary encoder (`MFunc` -> `kfrc_body::EncodedFunction`) and
//! machine-level reference evaluator (`eval_machine`).
//!
//! Emits compact x86-64 machine code directly into byte buffers without going through
//! Cranelift or an external assembler, skipping frame setup entirely for leaf functions
//! with zero stack usage and zero callee-saved registers!

use kfrc_body::fx_hash::HashMap;
use kfrc_body::{
    BinaryOp, BitCountKind, CastKind, CodeRelocation, CodeRelocationKind, EncodedFunction,
    FloatIntrinsic, Simd128Op,
};

use crate::abi::SYSV_ARG_REGS;
use crate::codegen::isel::{AluOp, CondCode, MFunc, MInst, MemOp, PReg, Reg};

/// Encode a register-allocated `MFunc` directly into x86-64 bytes + ELF relocations.
pub fn encode_x86_64(mfunc: &MFunc) -> EncodedFunction {
    // Encode with exact 2-pass `rel8` short-branch relaxation:
    // Pass 1 assumes every internal `Jmp`/`Jcc` fits in 2 bytes (`EB rel8` / `7x rel8`),
    // widening any jump whose displacement falls outside `[-128, 127]` to `rel32` until fixpoint.
    // Omit the `%rbp` frame pointer completely whenever `total_frame_bytes == 0` and no
    // instruction references `%rbp` (e.g. stack-passed args) — saving 5-13B per zero-frame fn!
    let uses_rbp_mem = mfunc.blocks.iter().any(|b| {
        b.insts.iter().any(|inst| match inst {
            MInst::Load { mem, .. }
            | MInst::AtomicLoad { mem, .. }
            | MInst::LoadXmm128 { mem, .. }
            | MInst::LoadVecWide { mem, .. }
            | MInst::Store { mem, .. }
            | MInst::AtomicStore { mem, .. }
            | MInst::StoreXmm128 { mem, .. }
            | MInst::StoreVecWide { mem, .. }
            | MInst::StoreImm { mem, .. }
            | MInst::Lea { mem, .. }
            | MInst::CmpRM { mem, .. }
            | MInst::CmpMI { mem, .. }
            | MInst::AluRM { mem, .. } => {
                mem.base == Reg::Phys(PReg::Rbp)
                    || mem.index.is_some_and(|(r, _)| r == Reg::Phys(PReg::Rbp))
            }
            MInst::SlotAddr { .. } => true,
            _ => false,
        })
    });
    let uses_wide_vec = mfunc.blocks.iter().any(|b| {
        b.insts.iter().any(|i| {
            matches!(
                i,
                MInst::LoadVecWide { .. }
                    | MInst::BroadcastVec256 { .. }
                    | MInst::StoreVecWide { .. }
                    | MInst::MovVecWide { .. }
                    | MInst::SimdWideXmm { .. }
                    | MInst::VZeroUpper
            )
        })
    });
    let needs_rbp_frame = !mfunc.rbp_as_gpr && (mfunc.total_frame_bytes > 0 || uses_rbp_mem);
    let has_cs = !mfunc.used_callee_saved.is_empty();
    // Without `%rbp`, `rsp` starts 8 mod 16 (return address). Pushing an EVEN number of
    // callee-saved regs leaves `rsp` 8 mod 16 -> need 1 dummy `push rax` (1B) iff `has_calls`.
    // Pushing an ODD number (1, 3, 5) of callee-saved regs ALREADY aligns `rsp` to 16B!
    let need_no_rbp_align =
        !needs_rbp_frame && mfunc.has_calls && (mfunc.used_callee_saved.len() % 2 == 0);
    let has_prologue = needs_rbp_frame || has_cs || need_no_rbp_align;

    // Stage 3 ①: Lightweight Shrink-Wrapping (`encode.rs`).
    // When `bb0` guards an immediate frame-free fast return (`Ret` or `TailCallDirect`) that
    // touches zero callee-saved regs / `rbp` / `rsp` / calls, defer the prologue into the sole
    // slow-path entry block so fast-path calls execute with 0 `push`/`pop` and 0 stack frame!
    let shrink_wrap: Option<ShrinkWrapPlan> = if has_prologue
        && !uses_wide_vec
        && mfunc.blocks.len() >= 2
        && !crate::opt::PassEnv::get().is_disabled("shrink_wrap")
    {
        detect_lightweight_shrink_wrap(mfunc)
    } else {
        None
    };
    let fast_no_epilogue_bi = shrink_wrap.as_ref().map(|p| p.fast_bi);
    let prologue_at_bi = shrink_wrap.as_ref().map(|p| p.prologue_bi);

    // Shared Single Epilogue: when the epilogue is multi-byte (`>= 4B`) and the function
    // has >= 2 epilogue-bearing `Ret` instructions, emit the full epilogue ONCE at the last
    // epilogue-bearing `Ret` and emit a compact 2-byte `jmp rel8` at every earlier `Ret`!
    const SHARED_EPILOGUE_LABEL: u32 = u32::MAX - 1;
    let mut ret_count = 0usize;
    let mut branch_count = 0usize;
    for (bi, block) in mfunc.blocks.iter().enumerate() {
        for inst in &block.insts {
            if matches!(inst, MInst::Jmp { .. } | MInst::Jcc { .. }) {
                branch_count += 1;
            } else if matches!(inst, MInst::Ret { .. }) && Some(bi) != fast_no_epilogue_bi {
                ret_count += 1;
            }
        }
    }
    let share_epilogue = (needs_rbp_frame || mfunc.used_callee_saved.len() >= 2) && ret_count >= 2;
    if share_epilogue {
        branch_count += ret_count - 1;
    }
    let mut use_long_branch: Vec<bool> = vec![false; branch_count];

    let mut bytes = Vec::with_capacity(mfunc.blocks.len() * 20 + 16);
    let mut relocations = Vec::new();
    let mut label_offsets: HashMap<u32, usize> = HashMap::default();
    let mut fixups: Vec<(usize, u32, usize, bool)> = Vec::new();
    let mut jump_tables: Vec<(usize, Vec<u32>)> = Vec::new();

    let emit_epilogue_body = |bytes: &mut Vec<u8>, is_tail: bool| {
        if needs_rbp_frame {
            let pushed_bytes = (mfunc.used_callee_saved.len() as u32) * 8;
            let sub_bytes = if (mfunc.total_frame_bytes + pushed_bytes) % 16 == 0 {
                mfunc.total_frame_bytes
            } else {
                mfunc.total_frame_bytes + 8
            };
            for &cs in mfunc.used_callee_saved.iter().rev() {
                emit_pop(bytes, cs);
            }
            if sub_bytes > 0 {
                emit_add_rsp_imm(bytes, sub_bytes as i32);
            }
            emit_pop(bytes, PReg::Rbp);
        } else {
            if need_no_rbp_align {
                // 1-byte `pop rcx` on `ret` (never clobbers `rax`/`rdx`); `pop r11` on `tailcall`
                // (never clobbers `rcx` arg3)!
                emit_pop(bytes, if is_tail { PReg::R11 } else { PReg::Rcx });
            }
            if has_cs {
                for &cs in mfunc.used_callee_saved.iter().rev() {
                    emit_pop(bytes, cs);
                }
            }
        }
    };

    // Stage S1: Align only compact hot loop headers (`<= 48` insts and innermost or tiny <=4-block
    // loop) to 16B — avoids spraying 0..15B NOP padding onto huge outer parser loops!
    let mut lbl_to_pos: HashMap<u32, usize> = HashMap::default();
    let mut max_loop_depth = 0u16;
    for (bi, b) in mfunc.blocks.iter().enumerate() {
        lbl_to_pos.insert(b.label, bi);
        if !b.is_cold {
            max_loop_depth = max_loop_depth.max(b.loop_depth);
        }
    }
    let mut align_loop_header = vec![false; mfunc.blocks.len()];
    if mfunc.blocks.len() <= 200 {
        for (bi, b) in mfunc.blocks.iter().enumerate() {
            for inst in &b.insts {
                let target_opt = match *inst {
                    MInst::Jmp { target } | MInst::Jcc { target, .. } => Some(target),
                    _ => None,
                };
                if let Some(t) = target_opt
                    && let Some(&tbi) = lbl_to_pos.get(&t)
                    && tbi <= bi
                    && mfunc.blocks[tbi].loop_depth > 0
                    && !mfunc.blocks[tbi].is_cold
                    && tbi > 0
                    && mfunc.blocks[tbi].insts.len() <= 48
                    && (mfunc.blocks[tbi].loop_depth == max_loop_depth || bi - tbi <= 4)
                {
                    align_loop_header[tbi] = true;
                }
            }
        }
    }

    loop {
        bytes.clear();
        relocations.clear();
        label_offsets.clear();
        fixups.clear();
        jump_tables.clear();
        let mut branch_idx = 0usize;
        let mut rets_seen = 0usize;

        let emit_prologue_body = |bytes: &mut Vec<u8>| {
            if needs_rbp_frame {
                emit_push(bytes, PReg::Rbp);
                emit_mov_rr(bytes, PReg::Rbp, PReg::Rsp);
                let pushed_bytes = (mfunc.used_callee_saved.len() as u32) * 8;
                let sub_bytes = if (mfunc.total_frame_bytes + pushed_bytes) % 16 == 0 {
                    mfunc.total_frame_bytes
                } else {
                    mfunc.total_frame_bytes + 8
                };
                if sub_bytes > 0 {
                    emit_sub_rsp_imm(bytes, sub_bytes as i32);
                }
                for &cs in &mfunc.used_callee_saved {
                    emit_push(bytes, cs);
                }
            } else {
                if has_cs {
                    for &cs in &mfunc.used_callee_saved {
                        emit_push(bytes, cs);
                    }
                }
                if need_no_rbp_align {
                    emit_push(bytes, PReg::Rax);
                }
            }
        };

        // --- Compact Prologue (0B leaf, 1B `push cs`/`push rax`, full RBP only when needed!) ---
        if prologue_at_bi.is_none() {
            emit_prologue_body(&mut bytes);
        }

        for (bi, block) in mfunc.blocks.iter().enumerate() {
            if align_loop_header[bi] {
                let is_simd_loop = block.insts.iter().any(|i| {
                    matches!(
                        i,
                        MInst::Simd128Xmm { .. }
                            | MInst::LoadXmm128 { .. }
                            | MInst::StoreXmm128 { .. }
                            | MInst::SimdWideXmm { .. }
                            | MInst::LoadVecWide { .. }
                            | MInst::BroadcastVec256 { .. }
                    )
                });
                let want_align =
                    if is_simd_loop && block.loop_depth == max_loop_depth && block.insts.len() <= 24 {
                        32usize
                    } else {
                        16usize
                    };
                let rem = bytes.len() & (want_align - 1);
                if rem != 0 {
                    let pad = want_align - rem;
                    if pad <= 8 || block.loop_depth == max_loop_depth {
                        emit_nop_padding(&mut bytes, pad);
                    }
                }
            }
            label_offsets.insert(block.label, bytes.len());
            if prologue_at_bi == Some(bi) {
                emit_prologue_body(&mut bytes);
                if let Some(ref sw) = shrink_wrap {
                    for &(cs, arg) in &sw.sunk_entry_moves {
                        emit_mov_rr(&mut bytes, cs, arg);
                    }
                }
            }
            let sw_skip_prefix = if bi == 0 {
                shrink_wrap.as_ref().map_or(0, |p| p.sunk_entry_moves.len())
            } else {
                0
            };
            let sw_remap_buf: Vec<MInst>;
            let block_insts: &[MInst] = if bi == 0
                && let Some(ref sw) = shrink_wrap
                && !sw.sunk_entry_moves.is_empty()
            {
                sw_remap_buf = block.insts[sw_skip_prefix..]
                    .iter()
                    .map(|i| remap_shrinkwrap_inst(i, &sw.sunk_entry_moves))
                    .collect();
                &sw_remap_buf
            } else {
                &block.insts
            };
            // Compute exact per-instruction flag liveness backward so `MovImm(0)` (`xor`) and
            // `MovImm(-1)` (`or -1`) NEVER clobber live EFLAGS before `CMov`/`SetCc`/`Jcc`!
            let n_insts = block_insts.len();
            let mut flags_live = vec![false; n_insts];
            let mut live_f = false;
            for i in (0..n_insts).rev() {
                flags_live[i] = live_f;
                match block_insts[i] {
                    MInst::CMov { .. }
                    | MInst::SetCc { .. }
                    | MInst::Jcc { .. }
                    | MInst::AdcRR { .. }
                    | MInst::AdcRI { .. } => {
                        live_f = true;
                    }
                    MInst::CmpRR { .. }
                    | MInst::CmpRI { .. }
                    | MInst::TestRI { .. }
                    | MInst::CmpRM { .. }
                    | MInst::CmpMI { .. }
                    | MInst::AluRR { .. }
                    | MInst::AluRI { .. }
                    | MInst::AluRM { .. }
                    | MInst::AddCarry { .. }
                    | MInst::AluOverflow { .. }
                    | MInst::RotateImm { .. }
                    | MInst::RotateCl { .. }
                    | MInst::ShrdImm { .. }
                    | MInst::UnaryNeg { .. }
                    | MInst::Div { .. }
                    | MInst::MulHi { .. }
                    | MInst::MulWide { .. }
                    | MInst::BitOp { .. }
                    | MInst::CallDirect { .. }
                    | MInst::CallIndirect { .. }
                    | MInst::FloatCmpXmm { .. } => {
                        live_f = false;
                    }
                    _ => {}
                }
            }
            for (inst_idx, inst) in block_insts.iter().enumerate() {
                match inst {
                MInst::MovImm { dst, imm } => {
                    let d = phys(*dst);
                    let preserve_flags = flags_live[inst_idx];
                    if *imm == 0 && !preserve_flags {
                        // `xor r32, r32` (2-3 bytes, zero-extends to 64 bits & breaks dependency!)
                        emit_xor_r32_zero(&mut bytes, d);
                    } else if *imm == -1 && !preserve_flags {
                        // `or r64, -1` (4 bytes vs 7 bytes `mov r64, -1`)!
                        emit_alu_ri_w(&mut bytes, true, 1, d, -1);
                    } else if block.is_cold
                        && let Ok(i8v) = i8::try_from(*imm)
                        && i8v != 0
                    {
                        // Stage S1: Cold small signed constant via `push imm8; pop reg` (3-4B vs 5-7B)!
                        // Preserves EFLAGS and sign-extends `imm8` to 64 bits.
                        bytes.push(0x6A);
                        bytes.push(i8v as u8);
                        emit_pop(&mut bytes, d);
                    } else if *imm >= 0 && *imm <= u32::MAX as i64 {
                        // `mov r32, imm32` (5-6 bytes, zero-extends to 64 bits, preserves EFLAGS!)
                        emit_mov_r32_imm32(&mut bytes, d, *imm as u32);
                    } else if let Ok(i32_val) = i32::try_from(*imm) {
                        // `mov r64, sign-extended imm32` (7 bytes)
                        emit_rex(&mut bytes, true, 0, 0, d as u8);
                        bytes.push(0xC7);
                        bytes.push(modrm(3, 0, d as u8));
                        bytes.extend_from_slice(&i32_val.to_le_bytes());
                    } else {
                        // `movabs r64, imm64` (10 bytes)
                        emit_rex(&mut bytes, true, 0, 0, d as u8);
                        bytes.push(0xB8 + ((d as u8) & 7));
                        bytes.extend_from_slice(&imm.to_le_bytes());
                    }
                }
                MInst::Mov { dst, src } => {
                    let d = phys(*dst);
                    let s = phys(*src);
                    if d != s {
                        emit_mov_rr(&mut bytes, d, s);
                    }
                }
                MInst::Mov32 { dst, src } => {
                    let d = phys(*dst);
                    let s = phys(*src);
                    // Always emit `mov r32, r32` even when `d == s` so upper 32 bits are zero-extended!
                    emit_mov_rr_w(&mut bytes, false, d, s);
                }
                MInst::AluRR {
                    op,
                    dst,
                    lhs,
                    rhs,
                    is_32,
                } => {
                    let d = phys(*dst);
                    let l = phys(*lhs);
                    let r = phys(*rhs);
                    let rex_w = !*is_32;
                    if matches!(op, AluOp::Shl | AluOp::Shr | AluOp::Sar) {
                        // Variable shift uses CL (`rcx`); handle all aliasing among `(d, l, r, rcx, r11)`.
                        let sub = match op {
                            AluOp::Shl => 4,
                            AluOp::Shr => 5,
                            _ => 7,
                        };
                        let shift_dst = if l == PReg::Rcx {
                            if r == PReg::R11 {
                                // Swap `rcx` and `r11`: `xchg rcx, r11` (`49 87 cb`).
                                bytes.extend_from_slice(&[0x49, 0x87, 0xCB]);
                                PReg::R11
                            } else if d != PReg::Rcx && d != r {
                                emit_mov_rr_w(&mut bytes, rex_w, d, PReg::Rcx);
                                if r != PReg::Rcx {
                                    emit_mov_rr_w(&mut bytes, false, PReg::Rcx, r);
                                }
                                d
                            } else {
                                emit_mov_rr_w(&mut bytes, rex_w, PReg::R11, PReg::Rcx);
                                if r != PReg::Rcx {
                                    emit_mov_rr_w(&mut bytes, false, PReg::Rcx, r);
                                }
                                PReg::R11
                            }
                        } else {
                            if r != PReg::Rcx {
                                emit_mov_rr_w(&mut bytes, false, PReg::Rcx, r);
                            }
                            let sd = if d == PReg::Rcx { PReg::R11 } else { d };
                            if sd != l {
                                emit_mov_rr_w(&mut bytes, rex_w, sd, l);
                            }
                            sd
                        };
                        emit_rex(&mut bytes, rex_w, 0, 0, shift_dst as u8);
                        bytes.push(0xD3);
                        bytes.push(modrm(3, sub, shift_dst as u8));
                        if shift_dst != d {
                            emit_mov_rr_w(&mut bytes, rex_w, d, shift_dst);
                        }
                    } else if *op == AluOp::Add && d != l && d != r && l != PReg::Rsp && r != PReg::Rsp {
                        // Three-operand `lea d, [l + r]` (3-4B vs 5-6B `mov d, l; add d, r`)!
                        emit_mem_op(
                            &mut bytes,
                            rex_w,
                            &[0x8D],
                            d as u8,
                            MemOp {
                                base: Reg::Phys(l),
                                index: Some((Reg::Phys(r), 1)),
                                disp: 0,
                            },
                        );
                    } else {
                        let is_comm = matches!(
                            op,
                            AluOp::Add | AluOp::And | AluOp::Or | AluOp::Xor | AluOp::Imul
                        );
                        // Handle `Sub` when `d == r && d != l` without using `R11` as a scratch
                        // (which previously clobbered `r` whenever `d == r == R11`!).
                        // `neg d; add d, l` computes `l - r (mod 2^W)` in 2 instructions with zero
                        // scratch clobber (works for `d == r == R11`, `l == R11`, and general regs).
                        if *op == AluOp::Sub && d == r && d != l {
                            emit_rex(&mut bytes, rex_w, 0, 0, d as u8);
                            bytes.push(0xF7);
                            bytes.push(modrm(3, 3, d as u8)); // neg d
                            emit_alu_rr_w(&mut bytes, rex_w, 0x01, d, l); // add d, l
                        } else {
                            // For commutative ops when `d == r && d != l`, execute `op d, l` directly
                            // (3 bytes instead of `mov r11, r; mov d, l; op d, r11` = 9 bytes!)!
                            let rhs_reg = if is_comm && d == r && d != l {
                                l
                            } else {
                                if d != l {
                                    emit_mov_rr_w(&mut bytes, rex_w, d, l);
                                }
                                r
                            };
                            match op {
                                AluOp::Add => emit_alu_rr_w(&mut bytes, rex_w, 0x01, d, rhs_reg),
                                AluOp::Sub => emit_alu_rr_w(&mut bytes, rex_w, 0x29, d, rhs_reg),
                                AluOp::And => emit_alu_rr_w(&mut bytes, rex_w, 0x21, d, rhs_reg),
                                AluOp::Or => emit_alu_rr_w(&mut bytes, rex_w, 0x09, d, rhs_reg),
                                AluOp::Xor => emit_alu_rr_w(&mut bytes, rex_w, 0x31, d, rhs_reg),
                                AluOp::Imul => {
                                    emit_rex(&mut bytes, rex_w, d as u8, 0, rhs_reg as u8);
                                    bytes.push(0x0F);
                                    bytes.push(0xAF);
                                    bytes.push(modrm(3, d as u8, rhs_reg as u8));
                                }
                                _ => {}
                            }
                        }
                    }
                }
                MInst::AluRI {
                    op,
                    dst,
                    lhs,
                    imm,
                    is_32,
                } => {
                    let d = phys(*dst);
                    let l = phys(*lhs);
                    // Unsigned 32-bit `andl r32, imm` (with `imm >= 0`) zeroes upper 32 bits
                    // identically to 64-bit `andq`, dropping the 1-byte REX.W prefix!
                    let rex_w = if *op == AluOp::And && *imm >= 0 {
                        false
                    } else {
                        !*is_32
                    };
                    if *op == AluOp::Add && d != l && *imm != 0 {
                        // Three-operand `lea d, [l + imm]` (3-4B vs 6-10B `mov d, l; add d, imm`)!
                        emit_mem_op(
                            &mut bytes,
                            rex_w,
                            &[0x8D],
                            d as u8,
                            MemOp::base_disp(Reg::Phys(l), *imm),
                        );
                    } else if *op == AluOp::Sub && d != l && *imm != i32::MIN && *imm != 0 {
                        // Three-operand `lea d, [l - imm]`!
                        emit_mem_op(
                            &mut bytes,
                            rex_w,
                            &[0x8D],
                            d as u8,
                            MemOp::base_disp(Reg::Phys(l), -*imm),
                        );
                    } else if *op == AluOp::Shl && *imm == 1 && d != l && l != PReg::Rsp {
                        // Three-operand `lea d, [l + l]` (3-4B vs 5-6B `mov d, l; shl d, 1`)!
                        emit_mem_op(
                            &mut bytes,
                            rex_w,
                            &[0x8D],
                            d as u8,
                            MemOp {
                                base: Reg::Phys(l),
                                index: Some((Reg::Phys(l), 1)),
                                disp: 0,
                            },
                        );
                    } else if *op == AluOp::Imul {
                        // Three-operand `imul d, l, imm32`!
                        emit_rex(&mut bytes, rex_w, d as u8, 0, l as u8);
                        if let Ok(i8v) = i8::try_from(*imm) {
                            bytes.push(0x6B);
                            bytes.push(modrm(3, d as u8, l as u8));
                            bytes.push(i8v as u8);
                        } else {
                            bytes.push(0x69);
                            bytes.push(modrm(3, d as u8, l as u8));
                            bytes.extend_from_slice(&imm.to_le_bytes());
                        }
                    } else {
                        if d != l {
                            emit_mov_rr_w(&mut bytes, rex_w, d, l);
                        }
                        match op {
                            AluOp::Add if *imm == 1 => {
                                // `inc r32/r64` (2-3 bytes vs 3-4 bytes `add r, 1`)!
                                emit_rex(&mut bytes, rex_w, 0, 0, d as u8);
                                bytes.push(0xFF);
                                bytes.push(modrm(3, 0, d as u8));
                            }
                            AluOp::Add if *imm == -1 => {
                                // `dec r32/r64` (2-3 bytes vs 3-4 bytes `add r, -1`)!
                                emit_rex(&mut bytes, rex_w, 0, 0, d as u8);
                                bytes.push(0xFF);
                                bytes.push(modrm(3, 1, d as u8));
                            }
                            AluOp::Sub if *imm == 1 => {
                                // `dec r32/r64` (2-3 bytes vs 3-4 bytes `sub r, 1`)!
                                emit_rex(&mut bytes, rex_w, 0, 0, d as u8);
                                bytes.push(0xFF);
                                bytes.push(modrm(3, 1, d as u8));
                            }
                            AluOp::Sub if *imm == -1 => {
                                // `inc r32/r64` (2-3 bytes vs 3-4 bytes `sub r, -1`)!
                                emit_rex(&mut bytes, rex_w, 0, 0, d as u8);
                                bytes.push(0xFF);
                                bytes.push(modrm(3, 0, d as u8));
                            }
                            AluOp::Add => emit_alu_ri_w(&mut bytes, rex_w, 0, d, *imm),
                            AluOp::Or => emit_alu_ri_w(&mut bytes, rex_w, 1, d, *imm),
                            AluOp::And => emit_alu_ri_w(&mut bytes, rex_w, 4, d, *imm),
                            AluOp::Sub => emit_alu_ri_w(&mut bytes, rex_w, 5, d, *imm),
                            AluOp::Xor => emit_alu_ri_w(&mut bytes, rex_w, 6, d, *imm),
                            AluOp::Shl | AluOp::Shr | AluOp::Sar => {
                                let sub = match op {
                                    AluOp::Shl => 4,
                                    AluOp::Shr => 5,
                                    _ => 7,
                                };
                                let sh = (*imm as u8) & if rex_w { 63 } else { 31 };
                                emit_rex(&mut bytes, rex_w, 0, 0, d as u8);
                                if sh == 1 {
                                    // Dedicated 1-byte-shorter shift-by-1 opcode `D1`!
                                    bytes.push(0xD1);
                                    bytes.push(modrm(3, sub, d as u8));
                                } else {
                                    bytes.push(0xC1);
                                    bytes.push(modrm(3, sub, d as u8));
                                    bytes.push(sh);
                                }
                            }
                            AluOp::Imul => unreachable!(),
                        }
                    }
                }
                MInst::UnaryNeg { dst, src, is_32 } => {
                    let d = phys(*dst);
                    let s = phys(*src);
                    let rex_w = !*is_32;
                    if d != s {
                        emit_mov_rr_w(&mut bytes, rex_w, d, s);
                    }
                    emit_rex(&mut bytes, rex_w, 0, 0, d as u8);
                    bytes.push(0xF7);
                    bytes.push(modrm(3, 3, d as u8));
                }
                MInst::UnaryNot { dst, src, is_32 } => {
                    let d = phys(*dst);
                    let s = phys(*src);
                    let rex_w = !*is_32;
                    if d != s {
                        emit_mov_rr_w(&mut bytes, rex_w, d, s);
                    }
                    emit_rex(&mut bytes, rex_w, 0, 0, d as u8);
                    bytes.push(0xF7);
                    bytes.push(modrm(3, 2, d as u8));
                }
                MInst::Div {
                    dst,
                    lhs,
                    rhs,
                    signed,
                    is_rem,
                } => {
                    let d = phys(*dst);
                    let l = phys(*lhs);
                    let r = phys(*rhs);
                    // Move dividend into `rax` and divisor into `r11` safely without clobbering
                    // even when `l == r11` (spilled lhs) or `r == rax`!
                    if r == PReg::Rax && l == PReg::R11 {
                        // `xchg rax, r11` (`49 93`) — swaps without clobbering `r10`!
                        bytes.extend_from_slice(&[0x49, 0x93]);
                    } else if r == PReg::Rax {
                        emit_mov_rr(&mut bytes, PReg::R11, PReg::Rax);
                        if l != PReg::Rax {
                            emit_mov_rr(&mut bytes, PReg::Rax, l);
                        }
                    } else {
                        if l != PReg::Rax {
                            emit_mov_rr(&mut bytes, PReg::Rax, l);
                        }
                        if r != PReg::R11 {
                            emit_mov_rr(&mut bytes, PReg::R11, r);
                        }
                    }
                    if *signed {
                        bytes.extend_from_slice(&[0x48, 0x99]); // cqo
                        emit_rex(&mut bytes, true, 0, 0, PReg::R11 as u8);
                        bytes.push(0xF7);
                        bytes.push(modrm(3, 7, PReg::R11 as u8)); // idiv r11
                    } else {
                        emit_xor_r32_zero(&mut bytes, PReg::Rdx);
                        emit_rex(&mut bytes, true, 0, 0, PReg::R11 as u8);
                        bytes.push(0xF7);
                        bytes.push(modrm(3, 6, PReg::R11 as u8)); // div r11
                    }
                    let res = if *is_rem { PReg::Rdx } else { PReg::Rax };
                    if d != res {
                        emit_mov_rr(&mut bytes, d, res);
                    }
                }
                MInst::CmpRR { lhs, rhs, is_32 } => {
                    let l = phys(*lhs);
                    let r = phys(*rhs);
                    emit_alu_rr_w(&mut bytes, !*is_32, 0x39, l, r);
                }
                MInst::CmpRI { lhs, imm, is_32 } => {
                    let l = phys(*lhs);
                    let rex_w = !*is_32;
                    if *imm == 0 {
                        // `test r32/r64, r32/r64` (2-3 bytes, smaller & faster than `cmp r, 0`!)
                        emit_alu_rr_w(&mut bytes, rex_w, 0x85, l, l);
                    } else {
                        emit_alu_ri_w(&mut bytes, rex_w, 7, l, *imm);
                    }
                }
                MInst::TestRI { lhs, imm, is_32 } => {
                    let l = phys(*lhs);
                    if *imm >= 0 && *imm <= 255 {
                        // Compact 8-bit `testb $imm8, r8` (2B for `al`, 3-4B for other regs)!
                        if l == PReg::Rax {
                            bytes.push(0xA8);
                            bytes.push(*imm as u8);
                        } else {
                            if (l as u8) >= 4 {
                                bytes.push(0x40 | (((l as u8) >> 3) & 1));
                            }
                            bytes.push(0xF6);
                            bytes.push(modrm(3, 0, l as u8));
                            bytes.push(*imm as u8);
                        }
                    } else {
                        let rex_w = !*is_32 && *imm < 0;
                        emit_rex(&mut bytes, rex_w, 0, 0, l as u8);
                        if l == PReg::Rax {
                            bytes.push(0xA9);
                        } else {
                            bytes.push(0xF7);
                            bytes.push(modrm(3, 0, l as u8));
                        }
                        bytes.extend_from_slice(&imm.to_le_bytes());
                    }
                }
                MInst::CmpRM {
                    reg,
                    mem,
                    mem_is_lhs,
                    is_32,
                } => {
                    let r = phys(*reg);
                    let opcode = if *mem_is_lhs { 0x39 } else { 0x3B };
                    emit_mem_op(&mut bytes, !*is_32, &[opcode], r as u8, *mem);
                }
                MInst::CmpMI { mem, imm, is_32 } => {
                    if let Ok(i8v) = i8::try_from(*imm) {
                        emit_mem_op(&mut bytes, !*is_32, &[0x83], 7, *mem);
                        bytes.push(i8v as u8);
                    } else {
                        emit_mem_op(&mut bytes, !*is_32, &[0x81], 7, *mem);
                        bytes.extend_from_slice(&imm.to_le_bytes());
                    }
                }
                MInst::AluRM {
                    op,
                    dst,
                    mem,
                    is_32,
                } => {
                    let d = phys(*dst);
                    let opcode = match op {
                        AluOp::Add => 0x03,
                        AluOp::Or => 0x0B,
                        AluOp::And => 0x23,
                        AluOp::Sub => 0x2B,
                        AluOp::Xor => 0x33,
                        _ => 0x03,
                    };
                    emit_mem_op(&mut bytes, !*is_32, &[opcode], d as u8, *mem);
                }
                MInst::SetCc { dst, cc } => {
                    let d = phys(*dst);
                    if (d as u8) >= 4 {
                        bytes.push(0x40 | (((d as u8) >> 3) & 1));
                    }
                    bytes.push(0x0F);
                    bytes.push(0x90 + cc_code(*cc));
                    bytes.push(modrm(3, 0, d as u8));
                    // `movzbl r32, r8` automatically zero-extends to 64 bits without REX.W!
                    let need_byte_rex = (d as u8) >= 4;
                    if need_byte_rex {
                        let rex = 0x40
                            | (if (d as u8) >= 8 { 4 } else { 0 })
                            | (if (d as u8) >= 8 { 1 } else { 0 });
                        bytes.push(rex);
                    }
                    bytes.push(0x0F);
                    bytes.push(0xB6);
                    bytes.push(modrm(3, d as u8, d as u8));
                }
                MInst::CMov {
                    dst,
                    cc,
                    src,
                    fallback,
                    is_32,
                } => {
                    let d = phys(*dst);
                    let s = phys(*src);
                    let fb = phys(*fallback);
                    let rex_w = !*is_32;
                    if d == s && d != fb {
                        // `d` already holds `src`; invert condition to move `fb` when `!cc`
                        // (1 instruction, zero `R11` clobber even if `fb == R11`!).
                        emit_rex(&mut bytes, rex_w, d as u8, 0, fb as u8);
                        bytes.push(0x0F);
                        bytes.push(0x40 + cc_code(cc.invert()));
                        bytes.push(modrm(3, d as u8, fb as u8));
                    } else {
                        if d != fb {
                            emit_mov_rr_w(&mut bytes, rex_w, d, fb);
                        }
                        emit_rex(&mut bytes, rex_w, d as u8, 0, s as u8);
                        bytes.push(0x0F);
                        bytes.push(0x40 + cc_code(*cc));
                        bytes.push(modrm(3, d as u8, s as u8));
                    }
                }
                MInst::Load { dst, mem, bytes: w } | MInst::AtomicLoad { dst, mem, bytes: w } => {
                    let d = phys(*dst);
                    match *w {
                        1 => {
                            // `movzbl r32, byte [mem]` automatically zero-extends to 64 bits (no REX.W)!
                            emit_mem_op(&mut bytes, false, &[0x0F, 0xB6], d as u8, *mem);
                        }
                        2 => {
                            // `movzwl r32, word [mem]` automatically zero-extends to 64 bits (no REX.W)!
                            emit_mem_op(&mut bytes, false, &[0x0F, 0xB7], d as u8, *mem);
                        }
                        4 => {
                            emit_mem_op(&mut bytes, false, &[0x8B], d as u8, *mem);
                        }
                        _ => {
                            emit_mem_op(&mut bytes, true, &[0x8B], d as u8, *mem);
                        }
                    }
                }
                MInst::Store { mem, src, bytes: w }
                | MInst::AtomicStore {
                    mem,
                    src,
                    bytes: w,
                    ..
                } => {
                    let s = phys(*src);
                    match *w {
                        1 => {
                            // Force REX byte when `s` is `rsp/rbp/rsi/rdi` (4..=7) so `88 /r`
                            // encodes `spl/bpl/sil/dil`, never `ah/ch/dh/bh`!
                            emit_mem_op_byte(&mut bytes, &[0x88], s as u8, *mem);
                        }
                        2 => {
                            bytes.push(0x66);
                            emit_mem_op(&mut bytes, false, &[0x89], s as u8, *mem);
                        }
                        4 => {
                            emit_mem_op(&mut bytes, false, &[0x89], s as u8, *mem);
                        }
                        _ => {
                            emit_mem_op(&mut bytes, true, &[0x89], s as u8, *mem);
                        }
                    }
                    if matches!(inst, MInst::AtomicStore { seq_cst: true, .. }) {
                        bytes.extend_from_slice(&[0x0F, 0xAE, 0xF0]); // mfence
                    }
                }
                MInst::StoreImm {
                    mem,
                    imm,
                    bytes: w,
                } => match *w {
                    1 => {
                        emit_mem_op(&mut bytes, false, &[0xC6], 0, *mem);
                        bytes.push(*imm as u8);
                    }
                    2 => {
                        bytes.push(0x66);
                        emit_mem_op(&mut bytes, false, &[0xC7], 0, *mem);
                        bytes.extend_from_slice(&(*imm as i16).to_le_bytes());
                    }
                    4 => {
                        emit_mem_op(&mut bytes, false, &[0xC7], 0, *mem);
                        bytes.extend_from_slice(&imm.to_le_bytes());
                    }
                    _ => {
                        emit_mem_op(&mut bytes, true, &[0xC7], 0, *mem);
                        bytes.extend_from_slice(&imm.to_le_bytes());
                    }
                },
                MInst::Lea { dst, mem } => {
                    let d = phys(*dst);
                    emit_mem_op(&mut bytes, true, &[0x8D], d as u8, *mem);
                }
                MInst::LeaSymbol {
                    dst,
                    symbol,
                    addend,
                    is_tls,
                } => {
                    let d = phys(*dst);
                    if *is_tls {
                        // `mov dst, fs:[0]; lea dst, [dst + TPOFF32]`
                        bytes.push(0x64);
                        emit_rex(&mut bytes, true, d as u8, 0, 0);
                        bytes.extend_from_slice(&[0x8B, modrm(0, d as u8, 4), 0x25, 0, 0, 0, 0]);
                        emit_rex(&mut bytes, true, d as u8, 0, d as u8);
                        bytes.push(0x8D);
                        bytes.push(modrm(2, d as u8, d as u8));
                        let patch = bytes.len() as u64;
                        bytes.extend_from_slice(&0i32.to_le_bytes());
                        relocations.push(CodeRelocation {
                            offset: patch,
                            target: symbol.clone(),
                            addend: *addend,
                            kind: CodeRelocationKind::TlsLocalExec,
                        });
                    } else {
                        // `lea dst, [rip + disp32]`
                        emit_rex(&mut bytes, true, d as u8, 0, 0);
                        bytes.push(0x8D);
                        bytes.push(modrm(0, d as u8, 5));
                        let patch = bytes.len() as u64;
                        bytes.extend_from_slice(&0i32.to_le_bytes());
                        relocations.push(CodeRelocation {
                            offset: patch,
                            target: symbol.clone(),
                            addend: *addend - 4,
                            kind: CodeRelocationKind::PcRelative,
                        });
                    }
                }
                MInst::CallDirect { symbol, .. } => {
                    if uses_wide_vec {
                        bytes.extend_from_slice(&[0xC5, 0xF8, 0x77]); // vzeroupper
                    }
                    bytes.push(0xE8);
                    let patch = bytes.len() as u64;
                    bytes.extend_from_slice(&0i32.to_le_bytes());
                    relocations.push(CodeRelocation {
                        offset: patch,
                        target: symbol.clone(),
                        addend: -4,
                        kind: CodeRelocationKind::Call,
                    });
                }
                MInst::TailCallDirect { symbol, .. } => {
                    if uses_wide_vec {
                        bytes.extend_from_slice(&[0xC5, 0xF8, 0x77]); // vzeroupper
                    }
                    if Some(bi) != fast_no_epilogue_bi {
                        emit_epilogue_body(&mut bytes, true);
                    }
                    bytes.push(0xE9);
                    let patch = bytes.len() as u64;
                    bytes.extend_from_slice(&0i32.to_le_bytes());
                    relocations.push(CodeRelocation {
                        offset: patch,
                        target: symbol.clone(),
                        addend: -4,
                        kind: CodeRelocationKind::Call,
                    });
                }
                MInst::CallIndirect { target, .. } => {
                    if uses_wide_vec {
                        bytes.extend_from_slice(&[0xC5, 0xF8, 0x77]); // vzeroupper
                    }
                    let t = phys(*target);
                    if (t as u8) >= 8 {
                        bytes.push(0x41);
                    }
                    bytes.push(0xFF);
                    bytes.push(modrm(3, 2, t as u8));
                }
                MInst::Jmp { target } => {
                    let is_long = use_long_branch[branch_idx];
                    if is_long {
                        bytes.push(0xE9);
                        fixups.push((bytes.len(), *target, branch_idx, true));
                        bytes.extend_from_slice(&0i32.to_le_bytes());
                    } else {
                        bytes.push(0xEB);
                        fixups.push((bytes.len(), *target, branch_idx, false));
                        bytes.push(0);
                    }
                    branch_idx += 1;
                }
                MInst::Jcc { cc, target } => {
                    let is_long = use_long_branch[branch_idx];
                    if is_long {
                        bytes.push(0x0F);
                        bytes.push(0x80 + cc_code(*cc));
                        fixups.push((bytes.len(), *target, branch_idx, true));
                        bytes.extend_from_slice(&0i32.to_le_bytes());
                    } else {
                        bytes.push(0x70 + cc_code(*cc));
                        fixups.push((bytes.len(), *target, branch_idx, false));
                        bytes.push(0);
                    }
                    branch_idx += 1;
                }
                MInst::JumpTable { idx, tmp, targets } => {
                    // `leaq .Ljt(%rip), %r11` (7B: 4C 8D 1D rel32)
                    bytes.extend_from_slice(&[0x4C, 0x8D, 0x1D]);
                    let lea_patch = bytes.len();
                    bytes.extend_from_slice(&0i32.to_le_bytes());
                    jump_tables.push((lea_patch, targets.clone()));
                    // `movslq (%r11, %idx, 4), %tmp`
                    let t = phys(*tmp);
                    emit_mem_op(
                        &mut bytes,
                        true,
                        &[0x63],
                        t as u8,
                        MemOp {
                            base: Reg::Phys(PReg::R11),
                            index: Some((*idx, 4)),
                            disp: 0,
                        },
                    );
                    // `addq %r11, %tmp`
                    emit_alu_rr_w(&mut bytes, true, 0x01, t, PReg::R11);
                    // `jmpq *%tmp`
                    if (t as u8) >= 8 {
                        bytes.push(0x41);
                    }
                    bytes.push(0xFF);
                    bytes.push(modrm(3, 4, t as u8));
                }
                MInst::Ret { .. } => {
                    if Some(bi) == fast_no_epilogue_bi {
                        bytes.push(0xC3); // bare shrink-wrapped fast-path `ret`!
                        continue;
                    }
                    rets_seen += 1;
                    if share_epilogue && rets_seen < ret_count {
                        let is_long = use_long_branch[branch_idx];
                        if is_long {
                            bytes.push(0xE9);
                            fixups.push((bytes.len(), SHARED_EPILOGUE_LABEL, branch_idx, true));
                            bytes.extend_from_slice(&0i32.to_le_bytes());
                        } else {
                            bytes.push(0xEB);
                            fixups.push((bytes.len(), SHARED_EPILOGUE_LABEL, branch_idx, false));
                            bytes.push(0);
                        }
                        branch_idx += 1;
                    } else {
                        if share_epilogue {
                            label_offsets.insert(SHARED_EPILOGUE_LABEL, bytes.len());
                        }
                        if uses_wide_vec {
                            bytes.extend_from_slice(&[0xC5, 0xF8, 0x77]); // vzeroupper
                        }
                        emit_epilogue_body(&mut bytes, false);
                        bytes.push(0xC3); // ret
                    }
                }
                MInst::MulHi {
                    dst,
                    lhs,
                    rhs,
                    signed,
                } => {
                    let d = phys(*dst);
                    let l = phys(*lhs);
                    let r = phys(*rhs);
                    if r == PReg::Rax && l == PReg::R11 {
                        // `xchg rax, r11` (`49 93`) — swaps without clobbering `r10`!
                        bytes.extend_from_slice(&[0x49, 0x93]);
                    } else if r == PReg::Rax {
                        emit_mov_rr(&mut bytes, PReg::R11, PReg::Rax);
                        if l != PReg::Rax {
                            emit_mov_rr(&mut bytes, PReg::Rax, l);
                        }
                    } else {
                        if l != PReg::Rax {
                            emit_mov_rr(&mut bytes, PReg::Rax, l);
                        }
                        if r != PReg::R11 {
                            emit_mov_rr(&mut bytes, PReg::R11, r);
                        }
                    }
                    // mul r11 (`49 F7 E3`) / imul r11 (`49 F7 EB`)
                    bytes.extend_from_slice(&[0x49, 0xF7, if *signed { 0xEB } else { 0xE3 }]);
                    if d != PReg::Rdx {
                        emit_mov_rr(&mut bytes, d, PReg::Rdx);
                    }
                }
                MInst::MulWide {
                    dst_lo,
                    dst_hi,
                    lhs,
                    rhs,
                    signed,
                } => {
                    let dlo = phys(*dst_lo);
                    let dhi = phys(*dst_hi);
                    let l = phys(*lhs);
                    let r = phys(*rhs);
                    if r == PReg::Rax && l == PReg::R11 {
                        bytes.extend_from_slice(&[0x49, 0x93]);
                    } else if r == PReg::Rax {
                        emit_mov_rr(&mut bytes, PReg::R11, PReg::Rax);
                        if l != PReg::Rax {
                            emit_mov_rr(&mut bytes, PReg::Rax, l);
                        }
                    } else {
                        if l != PReg::Rax {
                            emit_mov_rr(&mut bytes, PReg::Rax, l);
                        }
                        if r != PReg::R11 {
                            emit_mov_rr(&mut bytes, PReg::R11, r);
                        }
                    }
                    // Single hardware `mul r11` / `imul r11`: produces low 64 in `rax`, high 64 in `rdx`!
                    bytes.extend_from_slice(&[0x49, 0xF7, if *signed { 0xEB } else { 0xE3 }]);
                    if dlo == PReg::Rdx && dhi == PReg::Rax {
                        // `xchg rax, rdx` (`48 92`)
                        bytes.extend_from_slice(&[0x48, 0x92]);
                    } else if dlo == PReg::Rdx {
                        if dhi != PReg::Rdx {
                            emit_mov_rr(&mut bytes, dhi, PReg::Rdx);
                        }
                        emit_mov_rr(&mut bytes, PReg::Rdx, PReg::Rax);
                    } else if dhi == PReg::Rax {
                        if dlo != PReg::Rax {
                            emit_mov_rr(&mut bytes, dlo, PReg::Rax);
                        }
                        emit_mov_rr(&mut bytes, PReg::Rax, PReg::Rdx);
                    } else {
                        if dlo != PReg::Rax {
                            emit_mov_rr(&mut bytes, dlo, PReg::Rax);
                        }
                        if dhi != PReg::Rdx {
                            emit_mov_rr(&mut bytes, dhi, PReg::Rdx);
                        }
                    }
                }
                MInst::BitOp {
                    kind,
                    bits,
                    dst,
                    src,
                    nonzero,
                } => {
                    emit_bit_op(&mut bytes, *kind, *bits, phys(*dst), phys(*src), *nonzero);
                }
                MInst::RotateImm {
                    dst,
                    src,
                    imm,
                    left,
                    bits,
                } => {
                    let d = phys(*dst);
                    let s = phys(*src);
                    let sub = if *left { 0u8 } else { 1u8 };
                    if d != s {
                        emit_mov_rr_w(&mut bytes, *bits == 64, d, s);
                    }
                    match *bits {
                        64 => {
                            emit_rex(&mut bytes, true, 0, 0, d as u8);
                            bytes.extend_from_slice(&[0xC1, modrm(3, sub, d as u8), *imm]);
                        }
                        32 => {
                            emit_rex(&mut bytes, false, 0, 0, d as u8);
                            bytes.extend_from_slice(&[0xC1, modrm(3, sub, d as u8), *imm]);
                        }
                        16 => {
                            bytes.push(0x66);
                            emit_rex(&mut bytes, false, 0, 0, d as u8);
                            bytes.extend_from_slice(&[0xC1, modrm(3, sub, d as u8), *imm]);
                            emit_rex(&mut bytes, false, d as u8, 0, d as u8);
                            bytes.extend_from_slice(&[0x0F, 0xB7, modrm(3, d as u8, d as u8)]);
                        }
                        _ => {
                            if (d as u8) >= 4 {
                                bytes.push(0x40 | (((d as u8) >> 3) & 1));
                            }
                            bytes.extend_from_slice(&[0xC0, modrm(3, sub, d as u8), *imm]);
                            if (d as u8) >= 4 {
                                let rex = 0x40
                                    | (if (d as u8) >= 8 { 4 } else { 0 })
                                    | (if (d as u8) >= 8 { 1 } else { 0 });
                                bytes.push(rex);
                            }
                            bytes.extend_from_slice(&[0x0F, 0xB6, modrm(3, d as u8, d as u8)]);
                        }
                    }
                }
                MInst::RotateCl {
                    dst,
                    src,
                    cnt,
                    left,
                    bits,
                } => {
                    let d = phys(*dst);
                    let l = phys(*src);
                    let r = phys(*cnt);
                    let rex_w = *bits == 64;
                    let sub = if *left { 0u8 } else { 1u8 };
                    let shift_dst = if l == PReg::Rcx {
                        if r == PReg::R11 {
                            bytes.extend_from_slice(&[0x49, 0x87, 0xCB]); // xchg rcx, r11
                            PReg::R11
                        } else if d != PReg::Rcx && d != r {
                            emit_mov_rr_w(&mut bytes, rex_w, d, PReg::Rcx);
                            if r != PReg::Rcx {
                                emit_mov_rr_w(&mut bytes, false, PReg::Rcx, r);
                            }
                            d
                        } else {
                            emit_mov_rr_w(&mut bytes, rex_w, PReg::R11, PReg::Rcx);
                            if r != PReg::Rcx {
                                emit_mov_rr_w(&mut bytes, false, PReg::Rcx, r);
                            }
                            PReg::R11
                        }
                    } else {
                        if r != PReg::Rcx {
                            emit_mov_rr_w(&mut bytes, false, PReg::Rcx, r);
                        }
                        let sd = if d == PReg::Rcx { PReg::R11 } else { d };
                        if sd != l {
                            emit_mov_rr_w(&mut bytes, rex_w, sd, l);
                        }
                        sd
                    };
                    match *bits {
                        64 => {
                            emit_rex(&mut bytes, true, 0, 0, shift_dst as u8);
                            bytes.extend_from_slice(&[0xD3, modrm(3, sub, shift_dst as u8)]);
                        }
                        32 => {
                            emit_rex(&mut bytes, false, 0, 0, shift_dst as u8);
                            bytes.extend_from_slice(&[0xD3, modrm(3, sub, shift_dst as u8)]);
                        }
                        16 => {
                            bytes.push(0x66);
                            emit_rex(&mut bytes, false, 0, 0, shift_dst as u8);
                            bytes.extend_from_slice(&[0xD3, modrm(3, sub, shift_dst as u8)]);
                            emit_rex(&mut bytes, false, shift_dst as u8, 0, shift_dst as u8);
                            bytes.extend_from_slice(&[
                                0x0F,
                                0xB7,
                                modrm(3, shift_dst as u8, shift_dst as u8),
                            ]);
                        }
                        _ => {
                            if (shift_dst as u8) >= 4 {
                                bytes.push(0x40 | (((shift_dst as u8) >> 3) & 1));
                            }
                            bytes.extend_from_slice(&[0xD2, modrm(3, sub, shift_dst as u8)]);
                            if (shift_dst as u8) >= 4 {
                                let rex = 0x40
                                    | (if (shift_dst as u8) >= 8 { 4 } else { 0 })
                                    | (if (shift_dst as u8) >= 8 { 1 } else { 0 });
                                bytes.push(rex);
                            }
                            bytes.extend_from_slice(&[
                                0x0F,
                                0xB6,
                                modrm(3, shift_dst as u8, shift_dst as u8),
                            ]);
                        }
                    }
                    if shift_dst != d {
                        emit_mov_rr_w(&mut bytes, rex_w, d, shift_dst);
                    }
                }
                MInst::AluOverflow {
                    is_sub,
                    signed,
                    is_32,
                    dst,
                    ovf,
                    lhs,
                    rhs,
                } => {
                    let d = phys(*dst);
                    let o = phys(*ovf);
                    let l = phys(*lhs);
                    let r = phys(*rhs);
                    let rex_w = !*is_32;
                    let op_byte = if *is_sub { 0x29u8 } else { 0x01u8 };
                    if !*is_sub {
                        if d == l {
                            emit_alu_rr_w(&mut bytes, rex_w, op_byte, d, r);
                        } else if d == r {
                            emit_alu_rr_w(&mut bytes, rex_w, op_byte, d, l);
                        } else {
                            emit_mov_rr_w(&mut bytes, rex_w, d, l);
                            emit_alu_rr_w(&mut bytes, rex_w, op_byte, d, r);
                        }
                    } else if d == l {
                        emit_alu_rr_w(&mut bytes, rex_w, op_byte, d, r);
                    } else if d == r {
                        if l == PReg::R11 {
                            // `sub r11, d; mov d, r11` preserves exact `sub` flags without clobbering `R11`.
                            emit_alu_rr_w(&mut bytes, rex_w, op_byte, PReg::R11, d);
                            emit_mov_rr_w(&mut bytes, rex_w, d, PReg::R11);
                        } else if d == PReg::R11 {
                            // Both `d` and `r` are `R11`: preserve `l` across `sub l, r11` (push/pop/mov
                            // do not modify EFLAGS, so `setcc` still sees exact `sub` OF/CF!).
                            emit_push(&mut bytes, l);
                            emit_alu_rr_w(&mut bytes, rex_w, op_byte, l, PReg::R11);
                            emit_mov_rr_w(&mut bytes, rex_w, PReg::R11, l);
                            emit_pop(&mut bytes, l);
                        } else {
                            emit_mov_rr_w(&mut bytes, rex_w, PReg::R11, r);
                            emit_mov_rr_w(&mut bytes, rex_w, d, l);
                            emit_alu_rr_w(&mut bytes, rex_w, op_byte, d, PReg::R11);
                        }
                    } else {
                        emit_mov_rr_w(&mut bytes, rex_w, d, l);
                        emit_alu_rr_w(&mut bytes, rex_w, op_byte, d, r);
                    }
                    let set_op = if *signed { 0x90u8 } else { 0x92u8 };
                    if (o as u8) >= 4 {
                        bytes.push(0x40 | (((o as u8) >> 3) & 1));
                    }
                    bytes.extend_from_slice(&[0x0F, set_op, modrm(3, 0, o as u8)]);
                    if (o as u8) >= 4 {
                        let rex = 0x40
                            | (if (o as u8) >= 8 { 4 } else { 0 })
                            | (if (o as u8) >= 8 { 1 } else { 0 });
                        bytes.push(rex);
                    }
                    bytes.extend_from_slice(&[0x0F, 0xB6, modrm(3, o as u8, o as u8)]);
                }
                MInst::ShrdImm { dst, lo, hi, imm } => {
                    let d = phys(*dst);
                    let l = phys(*lo);
                    let h = phys(*hi);
                    if d == h && d != l && l == PReg::R11 {
                        // `shrd r11, h, imm; mov d, r11` without clobbering `R11`.
                        emit_rex(&mut bytes, true, h as u8, 0, PReg::R11 as u8);
                        bytes.extend_from_slice(&[
                            0x0F,
                            0xAC,
                            modrm(3, h as u8, PReg::R11 as u8),
                            *imm,
                        ]);
                        emit_mov_rr(&mut bytes, d, PReg::R11);
                    } else if d == h && d != l && d == PReg::R11 {
                        // `d == h == R11`, `l != R11`: preserve `l` across `shrd l, r11, imm`.
                        emit_push(&mut bytes, l);
                        emit_rex(&mut bytes, true, PReg::R11 as u8, 0, l as u8);
                        bytes.extend_from_slice(&[
                            0x0F,
                            0xAC,
                            modrm(3, PReg::R11 as u8, l as u8),
                            *imm,
                        ]);
                        emit_mov_rr(&mut bytes, PReg::R11, l);
                        emit_pop(&mut bytes, l);
                    } else {
                        let h_reg = if d == h && d != l {
                            emit_mov_rr(&mut bytes, PReg::R11, h);
                            emit_mov_rr(&mut bytes, d, l);
                            PReg::R11
                        } else {
                            if d != l {
                                emit_mov_rr(&mut bytes, d, l);
                            }
                            h
                        };
                        // `shrdq $imm, h_reg, d` (`REX.W 0F AC /r imm8`)
                        emit_rex(&mut bytes, true, h_reg as u8, 0, d as u8);
                        bytes.extend_from_slice(&[0x0F, 0xAC, modrm(3, h_reg as u8, d as u8), *imm]);
                    }
                }
                MInst::AddCarry {
                    dst_lo,
                    carry,
                    lhs,
                    rhs,
                } => {
                    let d = phys(*dst_lo);
                    let l = phys(*lhs);
                    let r = phys(*rhs);
                    if d == l {
                        emit_alu_rr_w(&mut bytes, true, 0x01, d, r);
                    } else if d == r {
                        emit_alu_rr_w(&mut bytes, true, 0x01, d, l);
                    } else {
                        emit_mov_rr(&mut bytes, d, l);
                        emit_alu_rr_w(&mut bytes, true, 0x01, d, r);
                    }
                    if let Some(c_reg) = carry {
                        let c = phys(*c_reg);
                        if (c as u8) >= 4 {
                            bytes.push(0x40 | (((c as u8) >> 3) & 1));
                        }
                        bytes.extend_from_slice(&[0x0F, 0x90 + cc_code(CondCode::B), modrm(3, 0, c as u8)]);
                        if (c as u8) >= 4 {
                            let rex = 0x40
                                | (if (c as u8) >= 8 { 4 } else { 0 })
                                | (if (c as u8) >= 8 { 1 } else { 0 });
                            bytes.push(rex);
                        }
                        bytes.extend_from_slice(&[0x0F, 0xB6, modrm(3, c as u8, c as u8)]);
                    }
                }
                MInst::AdcRR { dst, lhs, rhs } => {
                    let d = phys(*dst);
                    let l = phys(*lhs);
                    let r = phys(*rhs);
                    if d == l {
                        emit_alu_rr_w(&mut bytes, true, 0x11, d, r);
                    } else if d == r {
                        emit_alu_rr_w(&mut bytes, true, 0x11, d, l);
                    } else {
                        emit_mov_rr(&mut bytes, d, l);
                        emit_alu_rr_w(&mut bytes, true, 0x11, d, r);
                    }
                }
                MInst::AdcRI { dst, lhs, imm } => {
                    let d = phys(*dst);
                    let l = phys(*lhs);
                    if d != l {
                        emit_mov_rr(&mut bytes, d, l);
                    }
                    emit_alu_ri_w(&mut bytes, true, 2, d, *imm);
                }
                MInst::Bswap { bits, dst, src } => {
                    emit_bswap(&mut bytes, *bits, phys(*dst), phys(*src));
                }
                MInst::MFence => {
                    bytes.extend_from_slice(&[0x0F, 0xAE, 0xF0]); // mfence
                }
                MInst::MovToXmm { xmm, src, is_f32 } => {
                    if uses_wide_vec {
                        emit_vex_rr(&mut bytes, 1, 1, u8::from(!*is_f32), 0, 0x6E, *xmm, 0, phys(*src) as u8);
                    } else {
                        emit_mov_xmm_from_gpr(&mut bytes, *xmm, phys(*src), *is_f32);
                    }
                }
                MInst::MovHiToXmm { xmm, src } => {
                    if uses_wide_vec {
                        emit_vex_rr(&mut bytes, 1, 1, 1, 0, 0x6E, 2, 0, phys(*src) as u8);
                        emit_vex_rr(&mut bytes, 1, 1, 0, 0, 0x6C, *xmm, *xmm, 2);
                    } else {
                        emit_mov_xmm_from_gpr(&mut bytes, 2, phys(*src), false);
                        emit_punpcklqdq(&mut bytes, *xmm, 2);
                    }
                }
                MInst::MovFromXmm { dst, xmm, is_f32 } => {
                    if uses_wide_vec {
                        emit_vex_rr(&mut bytes, 1, 1, u8::from(!*is_f32), 0, 0x7E, *xmm, 0, phys(*dst) as u8);
                    } else {
                        emit_mov_gpr_from_xmm(&mut bytes, phys(*dst), *xmm, *is_f32);
                    }
                }
                MInst::MovHiFromXmm { dst, xmm } => {
                    if uses_wide_vec {
                        emit_vex_rr(&mut bytes, 1, 0, 0, 0, 0x12, 2, 2, *xmm);
                        emit_vex_rr(&mut bytes, 1, 1, 1, 0, 0x7E, 2, 0, phys(*dst) as u8);
                    } else {
                        emit_movhlps(&mut bytes, 2, *xmm);
                        emit_mov_gpr_from_xmm(&mut bytes, phys(*dst), 2, false);
                    }
                }
                MInst::MovXmm { dst, src } => {
                    if *dst != *src {
                        if uses_wide_vec {
                            emit_vex_rr(&mut bytes, 1, 1, 0, 0, 0x6F, *dst, 0, *src);
                        } else {
                            emit_sse_rr(&mut bytes, 0x66, &[0x0F, 0x6F], *dst, *src);
                        }
                    }
                }
                MInst::LoadXmm128 { xmm, mem } => {
                    if uses_wide_vec {
                        // VEX.128.F3.0F.WIG 6F /r: vmovdqu xmm, [mem] (avoids 70-cycle AVX-SSE stall!)
                        emit_vex_mem(&mut bytes, 1, 2, 0, 0, 0x6F, *xmm, 0, *mem);
                    } else {
                        bytes.push(0xF3);
                        emit_mem_op(&mut bytes, false, &[0x0F, 0x6F], *xmm, *mem);
                    }
                }
                MInst::StoreXmm128 { mem, xmm } => {
                    if uses_wide_vec {
                        // VEX.128.F3.0F.WIG 7F /r: vmovdqu [mem], xmm (avoids 70-cycle AVX-SSE stall!)
                        emit_vex_mem(&mut bytes, 1, 2, 0, 0, 0x7F, *xmm, 0, *mem);
                    } else {
                        bytes.push(0xF3);
                        emit_mem_op(&mut bytes, false, &[0x0F, 0x7F], *xmm, *mem);
                    }
                }
                MInst::BroadcastVec256 { dst, src } => {
                    // VEX.128.66.0F.W0 6E /r: vmovd xmm_dst, src32
                    emit_vex_rr(&mut bytes, 1, 1, 0, 0, 0x6E, *dst, 0, phys(*src) as u8);
                    // VEX.256.66.0F38.W0 78 /r: vpbroadcastb ymm_dst, xmm_dst
                    emit_vex_rr(&mut bytes, 2, 1, 0, 1, 0x78, *dst, 0, *dst);
                }
                MInst::LoadVecWide { reg, mem, is_512 } => {
                    if *is_512 {
                        // EVEX.512.F3.0F.W1 6F /r: vmovdqu64 zmm, [mem]
                        emit_evex512_mem(&mut bytes, 1, 2, 1, 0x6F, *reg, 0, *mem);
                    } else {
                        // VEX.256.F3.0F.WIG 6F /r: vmovdqu ymm, [mem]
                        emit_vex_mem(&mut bytes, 1, 2, 0, 1, 0x6F, *reg, 0, *mem);
                    }
                }
                MInst::StoreVecWide { mem, reg, is_512 } => {
                    if *is_512 {
                        // EVEX.512.F3.0F.W1 7F /r: vmovdqu64 [mem], zmm
                        emit_evex512_mem(&mut bytes, 1, 2, 1, 0x7F, *reg, 0, *mem);
                    } else {
                        // VEX.256.F3.0F.WIG 7F /r: vmovdqu [mem], ymm
                        emit_vex_mem(&mut bytes, 1, 2, 0, 1, 0x7F, *reg, 0, *mem);
                    }
                }
                MInst::MovVecWide { dst, src, is_512 } => {
                    if *dst != *src {
                        if *is_512 {
                            // EVEX.512.66.0F.W1 6F /r: vmovdqa64 zmm, zmm
                            emit_evex512_rr(&mut bytes, 1, 1, 1, 0x6F, *dst, 0, *src);
                        } else {
                            // VEX.256.66.0F.WIG 6F /r: vmovdqa ymm, ymm
                            emit_vex_rr(&mut bytes, 1, 1, 0, 1, 0x6F, *dst, 0, *src);
                        }
                    }
                }
                MInst::SimdWideXmm {
                    op,
                    dst,
                    lhs,
                    rhs,
                    rhs_mem,
                    is_512,
                    bitmask_dst,
                } => {
                    emit_simd_wide_xmm(
                        &mut bytes,
                        *op,
                        *dst,
                        *lhs,
                        *rhs,
                        *rhs_mem,
                        *is_512,
                        bitmask_dst.map(phys),
                    );
                }
                MInst::VZeroUpper => {
                    bytes.extend_from_slice(&[0xC5, 0xF8, 0x77]);
                }
                MInst::FloatBinOpXmm {
                    op,
                    is_f32,
                    dst,
                    rhs,
                } => {
                    let pfx = if *is_f32 { 0xF3 } else { 0xF2 };
                    let opc = match op {
                        BinaryOp::Add => 0x58,
                        BinaryOp::Sub => 0x5C,
                        BinaryOp::Mul => 0x59,
                        BinaryOp::Div => 0x5E,
                        _ => 0x58,
                    };
                    emit_sse_rr(&mut bytes, pfx, &[0x0F, opc], *dst, *rhs);
                }
                MInst::FloatCmpXmm {
                    op,
                    is_f32,
                    dst,
                    lhs,
                    rhs,
                } => {
                    emit_float_cmp_xmm(&mut bytes, *op, *is_f32, phys(*dst), *lhs, *rhs);
                }
                MInst::FloatCastXmm {
                    kind,
                    src_bits,
                    src_signed,
                    dst_bits,
                    dst_signed,
                    dst,
                    src,
                } => {
                    emit_float_cast_xmm(
                        &mut bytes,
                        *kind,
                        *src_bits,
                        *src_signed,
                        *dst_bits,
                        *dst_signed,
                        phys(*dst),
                        phys(*src),
                    );
                }
                MInst::FloatUnaryXmm { op, is_f32 } => {
                    emit_float_unary_xmm(&mut bytes, *op, *is_f32);
                }
                MInst::Simd128Xmm {
                    op,
                    dst,
                    rhs,
                    bitmask_dst,
                } => {
                    emit_simd128_xmm(&mut bytes, *op, *dst, *rhs, bitmask_dst.map(phys));
                }
                MInst::Trap => {
                    bytes.extend_from_slice(&[0x0F, 0x0B]); // ud2
                }
                MInst::Nop | MInst::ParallelCopy(_) | MInst::SlotAddr { .. } => {}
            }
        }
    }

        // Patch branch displacements; if any short `rel8` overflows i8, widen it and re-encode!
        let mut widened = false;
        for &(patch_off, target_lbl, bidx, is_long) in &fixups {
            let Some(&target_off) = label_offsets.get(&target_lbl) else {
                panic!(
                    "kfrc-cfg encode: unresolved branch label {target_lbl:#x} in {}",
                    mfunc.symbol
                );
            };
            if is_long {
                let rel = (target_off as isize - (patch_off + 4) as isize) as i32;
                bytes[patch_off..patch_off + 4].copy_from_slice(&rel.to_le_bytes());
            } else {
                let rel = target_off as isize - (patch_off + 1) as isize;
                if let Ok(rel8) = i8::try_from(rel) {
                    bytes[patch_off] = rel8 as u8;
                } else {
                    use_long_branch[bidx] = true;
                    widened = true;
                }
            }
        }
        if !widened {
            // Emit inline 4-byte-aligned PC-relative jump tables at the tail of `.text` (0 relocs!).
            for (lea_patch, targets) in &jump_tables {
                while (bytes.len() & 3) != 0 {
                    bytes.push(0x90);
                }
                let jt_off = bytes.len();
                let lea_rel = (jt_off as isize - (*lea_patch + 4) as isize) as i32;
                bytes[*lea_patch..*lea_patch + 4].copy_from_slice(&lea_rel.to_le_bytes());
                for &target_lbl in targets {
                    let Some(&target_off) = label_offsets.get(&target_lbl) else {
                        panic!(
                            "kfrc-cfg encode: unresolved jump table label {target_lbl:#x} in {}",
                            mfunc.symbol
                        );
                    };
                    let rel = (target_off as isize - jt_off as isize) as i32;
                    bytes.extend_from_slice(&rel.to_le_bytes());
                }
            }
            break;
        }
    }

    let align = if mfunc.blocks.first().is_some_and(|b| b.is_cold) {
        16
    } else {
        fn_align()
    };
    EncodedFunction {
        symbol: mfunc.symbol.clone(),
        bytes,
        align,
        relocations,
    }
}

/// Configurable universal function alignment (default `32` bytes per blueprint Stage 1 ①;
/// override with `KFRC_FN_ALIGN=16|32|64` for L2/L3 ablation).
#[inline]
fn fn_align() -> u64 {
    static ALIGN: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *ALIGN.get_or_init(|| {
        std::env::var("KFRC_FN_ALIGN")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&a| a.is_power_of_two() && (16..=64).contains(&a))
            .unwrap_or(32)
    })
}

/// Inspect whether `inst` is safe to execute BEFORE the function prologue (touches zero
/// callee-saved regs, `rbp`, `rsp`, stack slots, calls, or indirect control transfers).
fn inst_is_shrinkwrap_safe(inst: &MInst, used_cs: &[PReg]) -> bool {
    let reg_ok = |r: Reg| -> bool {
        match r {
            Reg::Phys(pr) => {
                pr != PReg::Rbp && pr != PReg::Rsp && !used_cs.contains(&pr)
            }
            Reg::Virt(_) => false,
        }
    };
    let mem_ok = |m: &MemOp| -> bool {
        reg_ok(m.base) && m.index.is_none_or(|(ix, _)| reg_ok(ix))
    };
    match inst {
        MInst::Mov { dst, src }
        | MInst::Mov32 { dst, src }
        | MInst::UnaryNeg { dst, src, .. }
        | MInst::UnaryNot { dst, src, .. }
        | MInst::BitOp { dst, src, .. }
        | MInst::Bswap { dst, src, .. }
        | MInst::RotateImm { dst, src, .. } => reg_ok(*dst) && reg_ok(*src),
        MInst::MovImm { dst, .. }
        | MInst::LeaSymbol { dst, .. }
        | MInst::SetCc { dst, .. }
        | MInst::MovFromXmm { dst, .. }
        | MInst::MovHiFromXmm { dst, .. } => reg_ok(*dst),
        MInst::MovToXmm { src, .. } | MInst::MovHiToXmm { src, .. } => reg_ok(*src),
        MInst::AluRI { dst, lhs, .. } | MInst::AdcRI { dst, lhs, .. } => {
            reg_ok(*dst) && reg_ok(*lhs)
        }
        MInst::AluRR { dst, lhs, rhs, .. }
        | MInst::AdcRR { dst, lhs, rhs }
        | MInst::MulHi { dst, lhs, rhs, .. }
        | MInst::ShrdImm { dst, lo: lhs, hi: rhs, .. }
        | MInst::RotateCl { dst, src: lhs, cnt: rhs, .. } => {
            reg_ok(*dst) && reg_ok(*lhs) && reg_ok(*rhs)
        }
        MInst::AddCarry { dst_lo, carry, lhs, rhs } => {
            reg_ok(*dst_lo) && carry.is_none_or(reg_ok) && reg_ok(*lhs) && reg_ok(*rhs)
        }
        MInst::AluOverflow { dst, ovf, lhs, rhs, .. } => {
            reg_ok(*dst) && reg_ok(*ovf) && reg_ok(*lhs) && reg_ok(*rhs)
        }
        MInst::CmpRR { lhs, rhs, .. } => reg_ok(*lhs) && reg_ok(*rhs),
        MInst::CmpRI { lhs, .. } | MInst::TestRI { lhs, .. } => reg_ok(*lhs),
        MInst::CMov { dst, src, fallback, .. } => {
            reg_ok(*dst) && reg_ok(*src) && reg_ok(*fallback)
        }
        MInst::Lea { dst, mem }
        | MInst::Load { dst, mem, .. }
        | MInst::AtomicLoad { dst, mem, .. } => reg_ok(*dst) && mem_ok(mem),
        MInst::Store { mem, src, .. } | MInst::AtomicStore { mem, src, .. } => {
            mem_ok(mem) && reg_ok(*src)
        }
        MInst::StoreImm { mem, .. } | MInst::CmpMI { mem, .. } => mem_ok(mem),
        MInst::CmpRM { reg, mem, .. } => reg_ok(*reg) && mem_ok(mem),
        MInst::AluRM { dst, mem, .. } => reg_ok(*dst) && mem_ok(mem),
        MInst::Jcc { .. } | MInst::Ret { .. } => true,
        MInst::TailCallDirect { args, .. } => args.iter().all(|&r| reg_ok(r)),
        _ => false,
    }
}

struct ShrinkWrapPlan {
    fast_bi: usize,
    prologue_bi: usize,
    /// Prefix `mov arg, cs` instructions hoisted out of `bb0` and sunk right after the
    /// slow-path prologue at `prologue_bi` (with `cs` reads in `bb0` rewritten to `arg`).
    sunk_entry_moves: Vec<(PReg, PReg)>,
}

fn remap_shrinkwrap_inst(inst: &MInst, sunk: &[(PReg, PReg)]) -> MInst {
    let map_r = |r: Reg| -> Reg {
        if let Reg::Phys(pr) = r
            && let Some(&(_, arg)) = sunk.iter().find(|&&(cs, _)| cs == pr)
        {
            return Reg::Phys(arg);
        }
        r
    };
    let map_m = |m: MemOp| -> MemOp {
        MemOp {
            base: map_r(m.base),
            index: m.index.map(|(ix, sc)| (map_r(ix), sc)),
            disp: m.disp,
        }
    };
    let mut out = inst.clone();
    match &mut out {
        MInst::Mov { dst, src }
        | MInst::Mov32 { dst, src }
        | MInst::UnaryNeg { dst, src, .. }
        | MInst::UnaryNot { dst, src, .. }
        | MInst::BitOp { dst, src, .. }
        | MInst::Bswap { dst, src, .. }
        | MInst::RotateImm { dst, src, .. } => {
            *dst = map_r(*dst);
            *src = map_r(*src);
        }
        MInst::AluRI { dst, lhs, .. } | MInst::AdcRI { dst, lhs, .. } => {
            *dst = map_r(*dst);
            *lhs = map_r(*lhs);
        }
        MInst::AluRR { dst, lhs, rhs, .. }
        | MInst::AdcRR { dst, lhs, rhs }
        | MInst::MulHi { dst, lhs, rhs, .. }
        | MInst::ShrdImm { dst, lo: lhs, hi: rhs, .. }
        | MInst::RotateCl { dst, src: lhs, cnt: rhs, .. } => {
            *dst = map_r(*dst);
            *lhs = map_r(*lhs);
            *rhs = map_r(*rhs);
        }
        MInst::AddCarry { dst_lo, carry, lhs, rhs } => {
            *dst_lo = map_r(*dst_lo);
            if let Some(c) = carry {
                *c = map_r(*c);
            }
            *lhs = map_r(*lhs);
            *rhs = map_r(*rhs);
        }
        MInst::AluOverflow { dst, ovf, lhs, rhs, .. } => {
            *dst = map_r(*dst);
            *ovf = map_r(*ovf);
            *lhs = map_r(*lhs);
            *rhs = map_r(*rhs);
        }
        MInst::CmpRR { lhs, rhs, .. } => {
            *lhs = map_r(*lhs);
            *rhs = map_r(*rhs);
        }
        MInst::CmpRI { lhs, .. } | MInst::TestRI { lhs, .. } => {
            *lhs = map_r(*lhs);
        }
        MInst::CMov { dst, src, fallback, .. } => {
            *dst = map_r(*dst);
            *src = map_r(*src);
            *fallback = map_r(*fallback);
        }
        MInst::Lea { dst, mem }
        | MInst::Load { dst, mem, .. }
        | MInst::AtomicLoad { dst, mem, .. } => {
            *dst = map_r(*dst);
            *mem = map_m(*mem);
        }
        MInst::Store { mem, src, .. } => {
            *mem = map_m(*mem);
            *src = map_r(*src);
        }
        MInst::StoreImm { mem, .. } | MInst::CmpMI { mem, .. } => {
            *mem = map_m(*mem);
        }
        MInst::CmpRM { reg, mem, .. } => {
            *reg = map_r(*reg);
            *mem = map_m(*mem);
        }
        MInst::AluRM { dst, mem, .. } => {
            *dst = map_r(*dst);
            *mem = map_m(*mem);
        }
        _ => {}
    }
    out
}

/// Inspect whether `inst` writes to any physical register in `forbidden`.
fn inst_writes_any(inst: &MInst, forbidden: &[PReg]) -> bool {
    let hit = |r: Reg| matches!(r, Reg::Phys(pr) if forbidden.contains(&pr));
    match inst {
        MInst::Mov { dst, .. }
        | MInst::Mov32 { dst, .. }
        | MInst::MovImm { dst, .. }
        | MInst::LeaSymbol { dst, .. }
        | MInst::Lea { dst, .. }
        | MInst::Load { dst, .. }
        | MInst::AtomicLoad { dst, .. }
        | MInst::AluRI { dst, .. }
        | MInst::AluRR { dst, .. }
        | MInst::AluRM { dst, .. }
        | MInst::AdcRI { dst, .. }
        | MInst::AdcRR { dst, .. }
        | MInst::UnaryNeg { dst, .. }
        | MInst::UnaryNot { dst, .. }
        | MInst::BitOp { dst, .. }
        | MInst::Bswap { dst, .. }
        | MInst::RotateImm { dst, .. }
        | MInst::RotateCl { dst, .. }
        | MInst::ShrdImm { dst, .. }
        | MInst::MulHi { dst, .. }
        | MInst::SetCc { dst, .. }
        | MInst::CMov { dst, .. }
        | MInst::MovFromXmm { dst, .. }
        | MInst::MovHiFromXmm { dst, .. } => hit(*dst),
        MInst::AddCarry { dst_lo, carry, .. } => hit(*dst_lo) || carry.is_some_and(hit),
        MInst::AluOverflow { dst, ovf, .. } => hit(*dst) || hit(*ovf),
        MInst::CmpRR { .. }
        | MInst::CmpRI { .. }
        | MInst::TestRI { .. }
        | MInst::CmpRM { .. }
        | MInst::CmpMI { .. }
        | MInst::Store { .. }
        | MInst::StoreImm { .. }
        | MInst::Jcc { .. }
        | MInst::Ret { .. }
        | MInst::TailCallDirect { .. } => false,
        _ => true,
    }
}

/// Detect single-branch entry fast-return shrink-wrapping (including sinking entry `mov arg, cs`
/// copies into the slow-path prologue!).
fn detect_lightweight_shrink_wrap(mfunc: &MFunc) -> Option<ShrinkWrapPlan> {
    let n = mfunc.blocks.len();
    if n < 2 {
        return None;
    }
    let mut lbl_to_bi: HashMap<u32, usize> = HashMap::default();
    for (bi, b) in mfunc.blocks.iter().enumerate() {
        lbl_to_bi.insert(b.label, bi);
    }
    let mut in_edges = vec![0u32; n];
    for b in &mfunc.blocks {
        for inst in &b.insts {
            match inst {
                MInst::Jmp { target } | MInst::Jcc { target, .. } => {
                    if let Some(&tbi) = lbl_to_bi.get(target) {
                        in_edges[tbi] += 1;
                    }
                }
                MInst::JumpTable { targets, .. } => {
                    for t in targets {
                        if let Some(&tbi) = lbl_to_bi.get(t) {
                            in_edges[tbi] += 2;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    if in_edges[0] != 0 {
        return None;
    }
    let b0 = &mfunc.blocks[0];
    let Some(MInst::Jcc { target: jcc_tgt, .. }) = b0.insts.last() else {
        return None;
    };
    let &jcc_bi = lbl_to_bi.get(jcc_tgt)?;
    if jcc_bi <= 1 || in_edges[1] != 0 {
        return None;
    }

    // Peel leading `mov arg, cs` parameter-save moves at the start of `bb0` so they can be sunk
    // into the slow-path prologue after `push cs`!
    let mut sunk_entry_moves: Vec<(PReg, PReg)> = Vec::new();
    let mut sunk_args: Vec<PReg> = Vec::new();
    for inst in &b0.insts {
        if let MInst::Mov {
            dst: Reg::Phys(cs),
            src: Reg::Phys(arg),
        } = *inst
            && mfunc.used_callee_saved.contains(&cs)
            && cs != PReg::Rbp
            && cs != PReg::Rsp
            && arg != PReg::Rbp
            && arg != PReg::Rsp
            && !mfunc.used_callee_saved.contains(&arg)
            && !sunk_entry_moves.iter().any(|&(c, _)| c == cs)
        {
            sunk_entry_moves.push((cs, arg));
            if !sunk_args.contains(&arg) {
                sunk_args.push(arg);
            }
        } else {
            break;
        }
    }
    let prefix_len = sunk_entry_moves.len();
    if prefix_len >= b0.insts.len() {
        return None;
    }
    let rem_b0 = &b0.insts[prefix_len..];
    for (i, inst) in rem_b0.iter().enumerate() {
        if i + 1 < rem_b0.len()
            && matches!(
                inst,
                MInst::Jmp { .. }
                    | MInst::Jcc { .. }
                    | MInst::JumpTable { .. }
                    | MInst::Ret { .. }
                    | MInst::TailCallDirect { .. }
                    | MInst::Trap
            )
        {
            return None;
        }
        // Any remaining instruction in `bb0` must not overwrite sunk `arg` regs or sunk `cs` regs,
        // and after substituting `cs -> arg`, must be completely shrink-wrap safe!
        if !sunk_args.is_empty() && inst_writes_any(inst, &sunk_args) {
            return None;
        }
        if !sunk_entry_moves.is_empty()
            && inst_writes_any(inst, &mfunc.used_callee_saved)
        {
            return None;
        }
        let check_inst = if sunk_entry_moves.is_empty() {
            inst.clone()
        } else {
            remap_shrinkwrap_inst(inst, &sunk_entry_moves)
        };
        if !inst_is_shrinkwrap_safe(&check_inst, &mfunc.used_callee_saved) {
            return None;
        }
    }
    let is_fast_exit_block = |bi: usize| -> bool {
        let blk = &mfunc.blocks[bi];
        if !matches!(
            blk.insts.last(),
            Some(MInst::Ret { .. } | MInst::TailCallDirect { .. })
        ) {
            return false;
        }
        for (i, inst) in blk.insts.iter().enumerate() {
            if i + 1 < blk.insts.len()
                && matches!(
                    inst,
                    MInst::Jmp { .. }
                        | MInst::Jcc { .. }
                        | MInst::JumpTable { .. }
                        | MInst::Ret { .. }
                        | MInst::TailCallDirect { .. }
                        | MInst::Trap
                )
            {
                return false;
            }
            if !inst_is_shrinkwrap_safe(inst, &mfunc.used_callee_saved) {
                return false;
            }
        }
        true
    };
    let prev_falls_through = |target_bi: usize| -> bool {
        !matches!(
            mfunc.blocks[target_bi - 1].insts.last(),
            Some(
                MInst::Jmp { .. }
                    | MInst::Ret { .. }
                    | MInst::TailCallDirect { .. }
                    | MInst::Trap
                    | MInst::JumpTable { .. }
            )
        )
    };
    // Shape A: `bb0` falls through to slow `bb1`, `Jcc` jumps to sole-entry `fast_bi = jcc_bi`.
    if in_edges[jcc_bi] == 1 && is_fast_exit_block(jcc_bi) && !prev_falls_through(jcc_bi) {
        return Some(ShrinkWrapPlan {
            fast_bi: jcc_bi,
            prologue_bi: 1,
            sunk_entry_moves,
        });
    }
    // Shape B: `bb0` falls through to fast `bb1`, `Jcc` jumps to sole-entry slow `prologue_bi = jcc_bi`.
    if in_edges[jcc_bi] == 1 && is_fast_exit_block(1) && !prev_falls_through(jcc_bi) {
        return Some(ShrinkWrapPlan {
            fast_bi: 1,
            prologue_bi: jcc_bi,
            sunk_entry_moves,
        });
    }
    None
}

fn emit_bit_op(
    bytes: &mut Vec<u8>,
    kind: BitCountKind,
    bits: u8,
    dst: PReg,
    src: PReg,
    nonzero: bool,
) {
    // Fast direct 32/64-bit path without staging through `R11`!
    // x86-64 32-bit `popcnt`/`bsf`/`bsr` read only low 32 bits of `src` and zero-extend `dst`.
    let (in_reg, rex_w) = if bits == 64 {
        (src, true)
    } else if bits == 32 {
        (src, false)
    } else {
        if src != PReg::R11 {
            emit_mov_rr(bytes, PReg::R11, src);
        }
        let mask = ((1u64 << bits) - 1) as i32;
        emit_alu_ri_w(bytes, false, 4, PReg::R11, mask);
        (PReg::R11, false)
    };
    match kind {
        BitCountKind::Ones => {
            // popcnt dst{64|32}, in_reg
            bytes.push(0xF3);
            emit_rex(bytes, rex_w, dst as u8, 0, in_reg as u8);
            bytes.extend_from_slice(&[0x0F, 0xB8, modrm(3, dst as u8, in_reg as u8)]);
        }
        BitCountKind::TrailingZeros => {
            // bsf dst{64|32}, in_reg
            emit_rex(bytes, rex_w, dst as u8, 0, in_reg as u8);
            bytes.extend_from_slice(&[0x0F, 0xBC, modrm(3, dst as u8, in_reg as u8)]);
            if !nonzero {
                bytes.extend_from_slice(&[0x75, 0x00]); // jnz done
                let jnz_off = bytes.len() - 1;
                emit_mov_r32_imm32(bytes, dst, u32::from(bits));
                let end = bytes.len();
                bytes[jnz_off] = (end - (jnz_off + 1)) as u8;
            }
        }
        BitCountKind::LeadingZeros => {
            let xor_base = if rex_w { 63 } else { 31 };
            // bsr dst{64|32}, in_reg
            emit_rex(bytes, rex_w, dst as u8, 0, in_reg as u8);
            bytes.extend_from_slice(&[0x0F, 0xBD, modrm(3, dst as u8, in_reg as u8)]);
            if nonzero {
                if bits == 64 || bits == 32 {
                    emit_alu_ri_w(bytes, false, 6, dst, xor_base);
                } else {
                    // For `bits` in {8, 16}, `bsr` returns index `0..bits`; `(bits - 1) - idx == idx ^ (bits - 1)`.
                    emit_alu_ri_w(bytes, false, 6, dst, i32::from(bits - 1));
                }
            } else {
                bytes.extend_from_slice(&[0x74, 0x00]); // jz zero_case
                let jz_off = bytes.len() - 1;
                emit_alu_ri_w(bytes, false, 6, dst, xor_base);
                if bits < 32 {
                    emit_alu_ri_w(bytes, false, 5, dst, i32::from(32 - bits));
                }
                bytes.extend_from_slice(&[0xEB, 0x00]); // jmp done
                let jmp_off = bytes.len() - 1;
                let z_lbl = bytes.len();
                bytes[jz_off] = (z_lbl - (jz_off + 1)) as u8;
                emit_mov_r32_imm32(bytes, dst, u32::from(bits));
                let end = bytes.len();
                bytes[jmp_off] = (end - (jmp_off + 1)) as u8;
            }
        }
    }
}

fn emit_bswap(bytes: &mut Vec<u8>, bits: u8, dst: PReg, src: PReg) {
    if dst != src {
        emit_mov_rr(bytes, dst, src);
    }
    let d = dst as u8;
    match bits {
        8 => {
            emit_alu_ri_w(bytes, false, 4, dst, 0xFF);
        }
        16 => {
            // rol d16, 8 (`66 [REX.B] C1 /0 08`) + movzx d32, d16 (`[REX] 0F B7 /r`)
            bytes.push(0x66);
            emit_rex(bytes, false, 0, 0, d);
            bytes.extend_from_slice(&[0xC1, modrm(3, 0, d), 8]);
            emit_rex(bytes, false, d, 0, d);
            bytes.extend_from_slice(&[0x0F, 0xB7, modrm(3, d, d)]);
        }
        32 => {
            emit_rex(bytes, false, 0, 0, d);
            bytes.extend_from_slice(&[0x0F, 0xC8 + (d & 7)]);
        }
        _ => {
            emit_rex(bytes, true, 0, 0, d);
            bytes.extend_from_slice(&[0x0F, 0xC8 + (d & 7)]);
        }
    }
}

fn emit_mov_xmm_from_gpr(bytes: &mut Vec<u8>, xmm: u8, gpr: PReg, is_f32: bool) {
    bytes.push(0x66);
    emit_rex(bytes, !is_f32, xmm, 0, gpr as u8);
    bytes.extend_from_slice(&[0x0F, 0x6E, modrm(3, xmm, gpr as u8)]);
}

fn emit_mov_gpr_from_xmm(bytes: &mut Vec<u8>, gpr: PReg, xmm: u8, is_f32: bool) {
    bytes.push(0x66);
    emit_rex(bytes, !is_f32, xmm, 0, gpr as u8);
    bytes.extend_from_slice(&[0x0F, 0x7E, modrm(3, xmm, gpr as u8)]);
}

fn emit_punpcklqdq(bytes: &mut Vec<u8>, dst_xmm: u8, src_xmm: u8) {
    bytes.push(0x66);
    emit_rex(bytes, false, dst_xmm, 0, src_xmm);
    bytes.extend_from_slice(&[0x0F, 0x6C, modrm(3, dst_xmm, src_xmm)]);
}

fn emit_movhlps(bytes: &mut Vec<u8>, dst_xmm: u8, src_xmm: u8) {
    emit_rex(bytes, false, dst_xmm, 0, src_xmm);
    bytes.extend_from_slice(&[0x0F, 0x12, modrm(3, dst_xmm, src_xmm)]);
}

fn emit_ucomis(bytes: &mut Vec<u8>, is_f32: bool, a_xmm: u8, b_xmm: u8) {
    if !is_f32 {
        bytes.push(0x66);
    }
    emit_rex(bytes, false, a_xmm, 0, b_xmm);
    bytes.extend_from_slice(&[0x0F, 0x2E, modrm(3, a_xmm, b_xmm)]);
}

fn emit_shift_ri64(bytes: &mut Vec<u8>, subop: u8, dst: PReg, shift: u8) {
    emit_rex(bytes, true, 0, 0, dst as u8);
    bytes.extend_from_slice(&[0xC1, modrm(3, subop, dst as u8), shift]);
}

fn emit_mov_r64_imm64(bytes: &mut Vec<u8>, dst: PReg, val: u64) {
    emit_rex(bytes, true, 0, 0, dst as u8);
    bytes.push(0xB8 + ((dst as u8) & 7));
    bytes.extend_from_slice(&val.to_le_bytes());
}

fn emit_setcc_zext(bytes: &mut Vec<u8>, dst: PReg, cc: CondCode) {
    let opc = match cc {
        CondCode::E => 0x94,
        CondCode::Ne => 0x95,
        CondCode::L => 0x9C,
        CondCode::Le => 0x9E,
        CondCode::G => 0x9F,
        CondCode::Ge => 0x9D,
        CondCode::B => 0x92,
        CondCode::Be => 0x96,
        CondCode::A => 0x97,
        CondCode::Ae => 0x93,
    };
    let d = dst as u8;
    if d >= 4 {
        bytes.push(0x40 | if d >= 8 { 1 } else { 0 });
    }
    bytes.extend_from_slice(&[0x0F, opc, modrm(3, 0, d)]);
    // movzx d32, d8
    let mut rex = 0u8;
    if d >= 8 {
        rex |= 0x45; // REX.R | REX.B
    } else if d >= 4 {
        rex |= 0x40;
    }
    if rex != 0 {
        bytes.push(rex);
    }
    bytes.extend_from_slice(&[0x0F, 0xB6, modrm(3, d, d)]);
}

fn emit_float_cmp_xmm(
    bytes: &mut Vec<u8>,
    op: BinaryOp,
    is_f32: bool,
    dst: PReg,
    lhs: u8,
    rhs: u8,
) {
    match op {
        BinaryOp::Gt => {
            emit_ucomis(bytes, is_f32, lhs, rhs);
            emit_setcc_zext(bytes, dst, CondCode::A);
        }
        BinaryOp::Ge => {
            emit_ucomis(bytes, is_f32, lhs, rhs);
            emit_setcc_zext(bytes, dst, CondCode::Ae);
        }
        BinaryOp::Lt => {
            emit_ucomis(bytes, is_f32, rhs, lhs);
            emit_setcc_zext(bytes, dst, CondCode::A);
        }
        BinaryOp::Le => {
            emit_ucomis(bytes, is_f32, rhs, lhs);
            emit_setcc_zext(bytes, dst, CondCode::Ae);
        }
        BinaryOp::Eq => {
            // `mov dst32, 0` (does not clobber flags); `ucomis`; `jp done`; `jne done`; `mov dst32, 1`
            emit_mov_r32_imm32(bytes, dst, 0);
            emit_ucomis(bytes, is_f32, lhs, rhs);
            bytes.extend_from_slice(&[0x7A, 0x00]); // jp rel8
            let jp_off = bytes.len() - 1;
            bytes.extend_from_slice(&[0x75, 0x00]); // jne rel8
            let jne_off = bytes.len() - 1;
            emit_mov_r32_imm32(bytes, dst, 1);
            let end = bytes.len();
            bytes[jp_off] = (end - (jp_off + 1)) as u8;
            bytes[jne_off] = (end - (jne_off + 1)) as u8;
        }
        BinaryOp::Ne => {
            // `mov dst32, 1`; `ucomis`; `jp done`; `jne done`; `mov dst32, 0`
            emit_mov_r32_imm32(bytes, dst, 1);
            emit_ucomis(bytes, is_f32, lhs, rhs);
            bytes.extend_from_slice(&[0x7A, 0x00]); // jp rel8
            let jp_off = bytes.len() - 1;
            bytes.extend_from_slice(&[0x75, 0x00]); // jne rel8
            let jne_off = bytes.len() - 1;
            emit_mov_r32_imm32(bytes, dst, 0);
            let end = bytes.len();
            bytes[jp_off] = (end - (jp_off + 1)) as u8;
            bytes[jne_off] = (end - (jne_off + 1)) as u8;
        }
        _ => emit_xor_r32_zero(bytes, dst),
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_float_cast_xmm(
    bytes: &mut Vec<u8>,
    kind: CastKind,
    src_bits: u8,
    src_signed: bool,
    dst_bits: u8,
    dst_signed: bool,
    dst: PReg,
    src: PReg,
) {
    match kind {
        CastKind::FloatToFloat => {
            if src_bits == dst_bits {
                if dst != src {
                    emit_mov_rr(bytes, dst, src);
                }
            } else if src_bits == 32 && dst_bits == 64 {
                emit_mov_xmm_from_gpr(bytes, 0, src, true);
                bytes.extend_from_slice(&[0xF3, 0x0F, 0x5A, 0xC0]); // cvtss2sd xmm0, xmm0
                emit_mov_gpr_from_xmm(bytes, dst, 0, false);
            } else {
                emit_mov_xmm_from_gpr(bytes, 0, src, false);
                bytes.extend_from_slice(&[0xF2, 0x0F, 0x5A, 0xC0]); // cvtsd2ss xmm0, xmm0
                emit_mov_gpr_from_xmm(bytes, dst, 0, true);
            }
        }
        CastKind::IntToFloat => {
            let dst_is_f32 = dst_bits == 32;
            let pfx = if dst_is_f32 { 0xF3 } else { 0xF2 };
            // Prepare properly sign/zero-extended 64-bit integer in `R11`.
            if src != PReg::R11 {
                emit_mov_rr(bytes, PReg::R11, src);
            }
            if src_bits < 64 {
                if src_signed {
                    let shift = 64 - src_bits;
                    emit_shift_ri64(bytes, 4, PReg::R11, shift); // shl r11, shift
                    emit_shift_ri64(bytes, 7, PReg::R11, shift); // sar r11, shift
                } else if src_bits == 32 {
                    emit_mov_rr_w(bytes, false, PReg::R11, PReg::R11);
                } else {
                    let mask = ((1u64 << src_bits) - 1) as i32;
                    emit_alu_ri_w(bytes, false, 4, PReg::R11, mask); // and r11d, mask
                }
            }
            if src_bits == 64 && !src_signed {
                // Unsigned u64 -> f32/f64: exact IEEE-754 round-to-nearest-even!
                // test r11, r11; js high_bit
                bytes.extend_from_slice(&[0x4D, 0x85, 0xDB]); // test r11, r11
                bytes.extend_from_slice(&[0x78, 0x00]); // js high
                let js_off = bytes.len() - 1;
                bytes.extend_from_slice(&[pfx, 0x49, 0x0F, 0x2A, 0xC3]); // cvtsi2ss/sd xmm0, r11
                bytes.extend_from_slice(&[0xEB, 0x00]); // jmp done
                let jmp_off = bytes.len() - 1;
                let high_lbl = bytes.len();
                bytes[js_off] = (high_lbl - (js_off + 1)) as u8;
                // high_bit: xmm1 = r11; r11 = (r11 >> 1) | (r11 & 1) using xmm1/xmm2
                emit_mov_xmm_from_gpr(bytes, 1, PReg::R11, false);
                emit_alu_ri_w(bytes, false, 4, PReg::R11, 1); // and r11d, 1
                emit_mov_xmm_from_gpr(bytes, 2, PReg::R11, false);
                emit_mov_gpr_from_xmm(bytes, PReg::R11, 1, false);
                emit_shift_ri64(bytes, 5, PReg::R11, 1); // shr r11, 1
                emit_mov_xmm_from_gpr(bytes, 1, PReg::R11, false);
                bytes.extend_from_slice(&[0x66, 0x0F, 0xEB, 0xCA]); // por xmm1, xmm2
                emit_mov_gpr_from_xmm(bytes, PReg::R11, 1, false);
                bytes.extend_from_slice(&[pfx, 0x49, 0x0F, 0x2A, 0xC3]); // cvtsi2ss/sd xmm0, r11
                bytes.extend_from_slice(&[pfx, 0x0F, 0x58, 0xC0]); // addss/sd xmm0, xmm0
                let end = bytes.len();
                bytes[jmp_off] = (end - (jmp_off + 1)) as u8;
            } else {
                bytes.extend_from_slice(&[pfx, 0x49, 0x0F, 0x2A, 0xC3]); // cvtsi2ss/sd xmm0, r11
            }
            emit_mov_gpr_from_xmm(bytes, dst, 0, dst_is_f32);
        }
        CastKind::FloatToInt => {
            let src_is_f32 = src_bits == 32;
            let pfx = if src_is_f32 { 0xF3 } else { 0xF2 };
            emit_mov_xmm_from_gpr(bytes, 0, src, src_is_f32);
            if dst_bits == 64 && !dst_signed {
                // f32/f64 -> u64: if val >= 2^63, subtract 2^63, convert, and set bit 63!
                let two_63: u64 = if src_is_f32 {
                    0x5F00_0000
                } else {
                    0x43E0_0000_0000_0000
                };
                emit_mov_r64_imm64(bytes, PReg::R11, two_63);
                emit_mov_xmm_from_gpr(bytes, 1, PReg::R11, src_is_f32);
                emit_ucomis(bytes, src_is_f32, 0, 1);
                bytes.extend_from_slice(&[0x73, 0x00]); // jae large
                let jae_off = bytes.len() - 1;
                // small (< 2^63): cvttss2si/cvttsd2si dst, xmm0
                bytes.push(pfx);
                emit_rex(bytes, true, dst as u8, 0, 0);
                bytes.extend_from_slice(&[0x0F, 0x2C, modrm(3, dst as u8, 0)]);
                bytes.extend_from_slice(&[0xEB, 0x00]); // jmp done
                let jmp_off = bytes.len() - 1;
                let large_lbl = bytes.len();
                bytes[jae_off] = (large_lbl - (jae_off + 1)) as u8;
                bytes.extend_from_slice(&[pfx, 0x0F, 0x5C, 0xC1]); // subss/sd xmm0, xmm1
                bytes.push(pfx);
                emit_rex(bytes, true, dst as u8, 0, 0);
                bytes.extend_from_slice(&[0x0F, 0x2C, modrm(3, dst as u8, 0)]);
                // `btsq $63, dst` (`REX.W 0F BA /5 3F`): sets bit 63 without clobbering `R11`
                // even when `dst == R11` (spilled destination)!
                emit_rex(bytes, true, 0, 0, dst as u8);
                bytes.extend_from_slice(&[0x0F, 0xBA, modrm(3, 5, dst as u8), 63]);
                let end = bytes.len();
                bytes[jmp_off] = (end - (jmp_off + 1)) as u8;
            } else {
                // cvttss2si / cvttsd2si dst64, xmm0
                bytes.push(pfx);
                emit_rex(bytes, true, dst as u8, 0, 0);
                bytes.extend_from_slice(&[0x0F, 0x2C, modrm(3, dst as u8, 0)]);
            }
        }
        _ => {
            if dst != src {
                emit_mov_rr(bytes, dst, src);
            }
        }
    }
}

fn emit_float_unary_xmm(bytes: &mut Vec<u8>, op: FloatIntrinsic, is_f32: bool) {
    let pfx = if is_f32 { 0xF3 } else { 0xF2 };
    match op {
        FloatIntrinsic::Sqrt => {
            bytes.extend_from_slice(&[pfx, 0x0F, 0x51, 0xC0]); // sqrtss/sd xmm0, xmm0
        }
        FloatIntrinsic::MinNum | FloatIntrinsic::MaxNum => {
            // If xmm1 is NaN, return xmm0; else SSE min/max returns xmm1 if xmm0 is NaN or min/max.
            emit_ucomis(bytes, is_f32, 1, 1);
            bytes.extend_from_slice(&[0x7A, 0x04]); // jp +4 (skip 4-byte min/max)
            let opc = if op == FloatIntrinsic::MinNum {
                0x5D
            } else {
                0x5F
            };
            bytes.extend_from_slice(&[pfx, 0x0F, opc, 0xC1]); // min/maxss/sd xmm0, xmm1
        }
        FloatIntrinsic::Minimum | FloatIntrinsic::Maximum => {
            // NaN-propagating IEEE-754 minimum/maximum:
            // if xmm0 is NaN -> keep xmm0; else if xmm1 is NaN -> mov xmm0, xmm1; else min/max
            emit_ucomis(bytes, is_f32, 0, 0);
            bytes.extend_from_slice(&[0x7A, 0x00]); // jp done
            let jp0 = bytes.len() - 1;
            emit_ucomis(bytes, is_f32, 1, 1);
            bytes.extend_from_slice(&[0x7B, 0x00]); // jnp neither_nan
            let jnp1 = bytes.len() - 1;
            bytes.extend_from_slice(&[0x0F, 0x28, 0xC1]); // movaps xmm0, xmm1
            bytes.extend_from_slice(&[0xEB, 0x00]); // jmp done
            let jmp_done = bytes.len() - 1;
            let neither = bytes.len();
            bytes[jnp1] = (neither - (jnp1 + 1)) as u8;
            let opc = if op == FloatIntrinsic::Minimum {
                0x5D
            } else {
                0x5F
            };
            bytes.extend_from_slice(&[pfx, 0x0F, opc, 0xC1]); // min/maxss/sd xmm0, xmm1
            let end = bytes.len();
            bytes[jp0] = (end - (jp0 + 1)) as u8;
            bytes[jmp_done] = (end - (jmp_done + 1)) as u8;
        }
        _ => {}
    }
}

fn emit_sse_rr(bytes: &mut Vec<u8>, pfx: u8, opcodes: &[u8], reg: u8, rm: u8) {
    if pfx != 0 {
        bytes.push(pfx);
    }
    emit_rex(bytes, false, reg, 0, rm);
    bytes.extend_from_slice(opcodes);
    bytes.push(modrm(3, reg, rm));
}

fn emit_simd_load_const64_xmm2(bytes: &mut Vec<u8>, val: u64) {
    emit_mov_r64_imm64(bytes, PReg::R11, val);
    emit_mov_xmm_from_gpr(bytes, 2, PReg::R11, false);
    emit_punpcklqdq(bytes, 2, 2);
}

fn emit_simd128_xmm(
    bytes: &mut Vec<u8>,
    op: Simd128Op,
    dst: u8,
    rhs: u8,
    bitmask_dst: Option<PReg>,
) {
    match op {
        Simd128Op::BitAnd => emit_sse_rr(bytes, 0x66, &[0x0F, 0xDB], dst, rhs),
        Simd128Op::BitOr => emit_sse_rr(bytes, 0x66, &[0x0F, 0xEB], dst, rhs),
        Simd128Op::BitXor => emit_sse_rr(bytes, 0x66, &[0x0F, 0xEF], dst, rhs),
        Simd128Op::Add8 => emit_sse_rr(bytes, 0x66, &[0x0F, 0xFC], dst, rhs),
        Simd128Op::Add16 => emit_sse_rr(bytes, 0x66, &[0x0F, 0xFD], dst, rhs),
        Simd128Op::Add32 => emit_sse_rr(bytes, 0x66, &[0x0F, 0xFE], dst, rhs),
        Simd128Op::Add64 => emit_sse_rr(bytes, 0x66, &[0x0F, 0xD4], dst, rhs),
        Simd128Op::Sub8 => emit_sse_rr(bytes, 0x66, &[0x0F, 0xF8], dst, rhs),
        Simd128Op::Sub16 => emit_sse_rr(bytes, 0x66, &[0x0F, 0xF9], dst, rhs),
        Simd128Op::Sub32 => emit_sse_rr(bytes, 0x66, &[0x0F, 0xFA], dst, rhs),
        Simd128Op::Sub64 => emit_sse_rr(bytes, 0x66, &[0x0F, 0xFB], dst, rhs),
        Simd128Op::CmpEq8 => emit_sse_rr(bytes, 0x66, &[0x0F, 0x74], dst, rhs),
        Simd128Op::CmpEq16 => emit_sse_rr(bytes, 0x66, &[0x0F, 0x75], dst, rhs),
        Simd128Op::CmpEq32 => emit_sse_rr(bytes, 0x66, &[0x0F, 0x76], dst, rhs),
        Simd128Op::CmpEq64 => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x76], dst, rhs); // pcmpeqd dst, rhs
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x70], 2, dst); // pshufd xmm2, dst, 0xB1
            bytes.push(0xB1);
            emit_sse_rr(bytes, 0x66, &[0x0F, 0xDB], dst, 2); // pand dst, xmm2
        }
        Simd128Op::CmpGtS8 => emit_sse_rr(bytes, 0x66, &[0x0F, 0x64], dst, rhs),
        Simd128Op::CmpGtS16 => emit_sse_rr(bytes, 0x66, &[0x0F, 0x65], dst, rhs),
        Simd128Op::CmpGtS32 => emit_sse_rr(bytes, 0x66, &[0x0F, 0x66], dst, rhs),
        Simd128Op::CmpLtS8 => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x6F], 2, rhs); // movdqa xmm2, rhs
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x64], 2, dst); // pcmpgtb xmm2, dst
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x6F], dst, 2); // movdqa dst, xmm2
        }
        Simd128Op::CmpLtS16 => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x6F], 2, rhs);
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x65], 2, dst);
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x6F], dst, 2);
        }
        Simd128Op::CmpLtS32 => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x6F], 2, rhs);
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x66], 2, dst);
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x6F], dst, 2);
        }
        Simd128Op::CmpGtU8
        | Simd128Op::CmpGtU16
        | Simd128Op::CmpGtU32
        | Simd128Op::CmpLtU8
        | Simd128Op::CmpLtU16
        | Simd128Op::CmpLtU32 => {
            let (mask, opc, is_lt) = match op {
                Simd128Op::CmpGtU8 => (0x8080_8080_8080_8080u64, 0x64u8, false),
                Simd128Op::CmpGtU16 => (0x8000_8000_8000_8000u64, 0x65u8, false),
                Simd128Op::CmpGtU32 => (0x8000_0000_8000_0000u64, 0x66u8, false),
                Simd128Op::CmpLtU8 => (0x8080_8080_8080_8080u64, 0x64u8, true),
                Simd128Op::CmpLtU16 => (0x8000_8000_8000_8000u64, 0x65u8, true),
                _ => (0x8000_0000_8000_0000u64, 0x66u8, true),
            };
            emit_simd_load_const64_xmm2(bytes, mask);
            if rhs != 1 {
                emit_sse_rr(bytes, 0x66, &[0x0F, 0x6F], 1, rhs); // movdqa xmm1, rhs
            }
            emit_sse_rr(bytes, 0x66, &[0x0F, 0xEF], dst, 2); // pxor dst, xmm2
            emit_sse_rr(bytes, 0x66, &[0x0F, 0xEF], 1, 2); // pxor xmm1, xmm2
            if is_lt {
                emit_sse_rr(bytes, 0x66, &[0x0F, opc], 1, dst); // pcmpgt xmm1, dst
                emit_sse_rr(bytes, 0x66, &[0x0F, 0x6F], dst, 1); // movdqa dst, xmm1
            } else {
                emit_sse_rr(bytes, 0x66, &[0x0F, opc], dst, 1); // pcmpgt dst, xmm1
            }
        }
        Simd128Op::MinU8 => emit_sse_rr(bytes, 0x66, &[0x0F, 0xDA], dst, rhs),
        Simd128Op::MaxU8 => emit_sse_rr(bytes, 0x66, &[0x0F, 0xDE], dst, rhs),
        Simd128Op::MinS8 | Simd128Op::MaxS8 => {
            emit_simd_load_const64_xmm2(bytes, 0x8080_8080_8080_8080u64);
            if rhs != 1 {
                emit_sse_rr(bytes, 0x66, &[0x0F, 0x6F], 1, rhs);
            }
            emit_sse_rr(bytes, 0x66, &[0x0F, 0xEF], dst, 2);
            emit_sse_rr(bytes, 0x66, &[0x0F, 0xEF], 1, 2);
            let opc = if op == Simd128Op::MinS8 { 0xDA } else { 0xDE };
            emit_sse_rr(bytes, 0x66, &[0x0F, opc], dst, 1);
            emit_sse_rr(bytes, 0x66, &[0x0F, 0xEF], dst, 2);
        }
        Simd128Op::Bitmask8 => {
            let d = bitmask_dst.unwrap_or(PReg::Rax);
            emit_sse_rr(bytes, 0x66, &[0x0F, 0xD7], d as u8, dst);
        }
        Simd128Op::Bitmask16 => {
            let d = bitmask_dst.unwrap_or(PReg::Rax);
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x6F], 2, dst); // movdqa xmm2, dst
            bytes.extend_from_slice(&[0x66, 0x0F, 0x71, 0xE2, 0x0F]); // psraw xmm2, 15
            bytes.extend_from_slice(&[0x66, 0x0F, 0x63, 0xD2]); // packsswb xmm2, xmm2
            emit_sse_rr(bytes, 0x66, &[0x0F, 0xD7], d as u8, 2); // pmovmskb d, xmm2
            emit_alu_ri_w(bytes, false, 4, d, 0xFF); // and d32, 0xff
        }
        Simd128Op::Bitmask32 => {
            let d = bitmask_dst.unwrap_or(PReg::Rax);
            emit_sse_rr(bytes, 0, &[0x0F, 0x50], d as u8, dst);
        }
        Simd128Op::Bitmask64 => {
            let d = bitmask_dst.unwrap_or(PReg::Rax);
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x50], d as u8, dst);
        }
        Simd128Op::Pshufb => emit_sse_rr(bytes, 0x66, &[0x0F, 0x38, 0x00], dst, rhs),
        Simd128Op::Pclmul00 => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x3A, 0x44], dst, rhs);
            bytes.push(0x00);
        }
        Simd128Op::Pclmul01 => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x3A, 0x44], dst, rhs);
            bytes.push(0x01);
        }
        Simd128Op::Pclmul10 => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x3A, 0x44], dst, rhs);
            bytes.push(0x10);
        }
        Simd128Op::Pclmul11 => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x3A, 0x44], dst, rhs);
            bytes.push(0x11);
        }
        Simd128Op::PsadBw => emit_sse_rr(bytes, 0x66, &[0x0F, 0xF6], dst, rhs),
        Simd128Op::PmaddUbSw => emit_sse_rr(bytes, 0x66, &[0x0F, 0x38, 0x04], dst, rhs),
        Simd128Op::PmaddWd => emit_sse_rr(bytes, 0x66, &[0x0F, 0xF5], dst, rhs),
        Simd128Op::Shl32 => emit_sse_rr(bytes, 0x66, &[0x0F, 0xF2], dst, rhs),
        Simd128Op::Splat8 => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x60], dst, dst); // punpcklbw dst, dst
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x61], dst, dst); // punpcklwd dst, dst
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x70], dst, dst); // pshufd dst, dst, 0
            bytes.push(0x00);
        }
        Simd128Op::Splat16 => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x61], dst, dst);
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x70], dst, dst);
            bytes.push(0x00);
        }
        Simd128Op::Splat32 => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x70], dst, dst);
            bytes.push(0x00);
        }
        Simd128Op::Splat64 => emit_sse_rr(bytes, 0x66, &[0x0F, 0x6C], dst, dst),
        Simd128Op::Palignr(imm) => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x3A, 0x0F], dst, rhs);
            bytes.push(imm);
        }
        Simd128Op::ShrU16Imm(imm) => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x71], 2, dst);
            bytes.push(imm);
        }
        Simd128Op::Shl16Imm(imm) => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x71], 6, dst);
            bytes.push(imm);
        }
        Simd128Op::ShrU32Imm(imm) => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x72], 2, dst);
            bytes.push(imm);
        }
        Simd128Op::ShrU64Imm(imm) => {
            emit_sse_rr(bytes, 0x66, &[0x0F, 0x73], 2, dst);
            bytes.push(imm);
        }
        Simd128Op::Perm2x128(_) => {
            unreachable!("Perm2x128 is only valid for 256-bit SimdWide")
        }
    }
}

/// Emit 3-byte VEX prefix + opcode + ModRM for reg-reg AVX/AVX2 instructions (`xmm`/`ymm`).
#[allow(clippy::too_many_arguments)]
fn emit_vex_rr(
    bytes: &mut Vec<u8>,
    mmmmm: u8,
    pp: u8,
    w: u8,
    l: u8,
    opcode: u8,
    reg: u8,
    src1: u8,
    rm: u8,
) {
    let r = u8::from(reg < 8);
    let x = 1u8;
    let b = u8::from(rm < 8);
    let vvvv = (!src1) & 0x0F;
    bytes.push(0xC4);
    bytes.push((r << 7) | (x << 6) | (b << 5) | (mmmmm & 0x1F));
    bytes.push(((w & 1) << 7) | (vvvv << 3) | ((l & 1) << 2) | (pp & 0x03));
    bytes.push(opcode);
    bytes.push(modrm(3, reg, rm));
}

/// Emit 3-byte VEX prefix + opcode + ModRM/SIB/disp for memory AVX/AVX2 instructions.
#[allow(clippy::too_many_arguments)]
fn emit_vex_mem(
    bytes: &mut Vec<u8>,
    mmmmm: u8,
    pp: u8,
    w: u8,
    l: u8,
    opcode: u8,
    reg: u8,
    src1: u8,
    mem: MemOp,
) {
    let base = phys(mem.base) as u8;
    let idx = mem.index.map(|(ir, sc)| (phys(ir) as u8, sc));
    let r = u8::from(reg < 8);
    let x = u8::from(idx.is_none_or(|(i, _)| i < 8));
    let b = u8::from(base < 8);
    let vvvv = (!src1) & 0x0F;
    bytes.push(0xC4);
    bytes.push((r << 7) | (x << 6) | (b << 5) | (mmmmm & 0x1F));
    bytes.push(((w & 1) << 7) | (vvvv << 3) | ((l & 1) << 2) | (pp & 0x03));
    bytes.push(opcode);
    emit_modrm_mem(bytes, reg, base, idx, mem.disp, false);
}

/// Emit 4-byte EVEX prefix + opcode + ModRM for 512-bit reg-reg AVX-512 instructions (`zmm0..15`).
#[allow(clippy::too_many_arguments)]
fn emit_evex512_rr(
    bytes: &mut Vec<u8>,
    mmm: u8,
    pp: u8,
    w: u8,
    opcode: u8,
    reg: u8,
    src1: u8,
    rm: u8,
) {
    let r = u8::from(reg < 8);
    let x = 1u8;
    let b = u8::from(rm < 8);
    let p0 = (r << 7) | (x << 6) | (b << 5) | (1 << 4) | (mmm & 0x07);
    let p1 = ((w & 1) << 7) | (((!src1) & 0x0F) << 3) | (1 << 2) | (pp & 0x03);
    let p2 = 0x48u8; // z=0, L'L=10 (512-bit), b=0, V'=1, aaa=000
    bytes.extend_from_slice(&[0x62, p0, p1, p2, opcode, modrm(3, reg, rm)]);
}

/// Emit 4-byte EVEX prefix + opcode + ModRM/SIB/disp32 for 512-bit memory AVX-512 instructions.
/// Always forces `disp32` (never `disp8`) so EVEX disp8*N scaling never corrupts byte offsets!
#[allow(clippy::too_many_arguments)]
fn emit_evex512_mem(
    bytes: &mut Vec<u8>,
    mmm: u8,
    pp: u8,
    w: u8,
    opcode: u8,
    reg: u8,
    src1: u8,
    mem: MemOp,
) {
    let base = phys(mem.base) as u8;
    let idx = mem.index.map(|(ir, sc)| (phys(ir) as u8, sc));
    let r = u8::from(reg < 8);
    let x = u8::from(idx.is_none_or(|(i, _)| i < 8));
    let b = u8::from(base < 8);
    let p0 = (r << 7) | (x << 6) | (b << 5) | (1 << 4) | (mmm & 0x07);
    let p1 = ((w & 1) << 7) | (((!src1) & 0x0F) << 3) | (1 << 2) | (pp & 0x03);
    let p2 = 0x48u8;
    bytes.extend_from_slice(&[0x62, p0, p1, p2, opcode]);
    emit_modrm_mem(bytes, reg, base, idx, mem.disp, true);
}

fn emit_modrm_mem(
    bytes: &mut Vec<u8>,
    reg: u8,
    base: u8,
    idx: Option<(u8, u8)>,
    disp: i32,
    force_disp32: bool,
) {
    let needs_sib = idx.is_some() || (base & 7) == 4;
    let (md, disp_len) = if disp == 0 && (base & 7) != 5 {
        (0u8, 0usize)
    } else if !force_disp32 && i8::try_from(disp).is_ok() {
        (1u8, 1usize)
    } else {
        (2u8, 4usize)
    };
    if needs_sib {
        bytes.push(modrm(md, reg, 4));
        let (index_reg, scale) = idx.unwrap_or((4, 1));
        bytes.push(sib(scale, index_reg, base));
    } else {
        bytes.push(modrm(md, reg, base));
    }
    match disp_len {
        1 => bytes.push(disp as i8 as u8),
        4 => bytes.extend_from_slice(&disp.to_le_bytes()),
        _ => {}
    }
}

/// Emit optimal multi-byte Intel/AMD x86-64 NOP padding (`n` bytes) for 16B loop alignment.
fn emit_nop_padding(bytes: &mut Vec<u8>, mut n: usize) {
    while n > 0 {
        let slice: &[u8] = match n {
            1 => &[0x90],
            2 => &[0x66, 0x90],
            3 => &[0x0F, 0x1F, 0x00],
            4 => &[0x0F, 0x1F, 0x40, 0x00],
            5 => &[0x0F, 0x1F, 0x44, 0x00, 0x00],
            6 => &[0x66, 0x0F, 0x1F, 0x44, 0x00, 0x00],
            7 => &[0x0F, 0x1F, 0x80, 0x00, 0x00, 0x00, 0x00],
            8 => &[0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
            _ => &[0x66, 0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
        };
        bytes.extend_from_slice(slice);
        n -= slice.len();
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_simd_wide_xmm(
    bytes: &mut Vec<u8>,
    op: Simd128Op,
    dst: u8,
    lhs: u8,
    rhs: u8,
    rhs_mem: Option<MemOp>,
    is_512: bool,
    bitmask_dst: Option<PReg>,
) {
    if is_512 {
        let mut emit_512 = |mmm: u8, pp: u8, w: u8, opcode: u8| {
            if let Some(mem) = rhs_mem {
                emit_evex512_mem(bytes, mmm, pp, w, opcode, dst, lhs, mem);
            } else {
                emit_evex512_rr(bytes, mmm, pp, w, opcode, dst, lhs, rhs);
            }
        };
        match op {
            Simd128Op::BitAnd => emit_512(1, 1, 1, 0xDB),
            Simd128Op::BitOr => emit_512(1, 1, 1, 0xEB),
            Simd128Op::BitXor => emit_512(1, 1, 1, 0xEF),
            Simd128Op::Add32 => emit_512(1, 1, 0, 0xFE),
            Simd128Op::Add64 => emit_512(1, 1, 1, 0xD4),
            Simd128Op::Sub32 => emit_512(1, 1, 0, 0xFA),
            Simd128Op::Sub64 => emit_512(1, 1, 1, 0xFB),
            Simd128Op::Pclmul00 => {
                emit_512(3, 1, 0, 0x44);
                bytes.push(0x00);
            }
            Simd128Op::Pclmul01 => {
                emit_512(3, 1, 0, 0x44);
                bytes.push(0x01);
            }
            Simd128Op::Pclmul10 => {
                emit_512(3, 1, 0, 0x44);
                bytes.push(0x10);
            }
            Simd128Op::Pclmul11 => {
                emit_512(3, 1, 0, 0x44);
                bytes.push(0x11);
            }
            _ => unreachable!("unsupported 512-bit SimdWide op: {op:?}"),
        }
        return;
    }

    // 256-bit AVX2 (VEX.256 `ymm0..15`):
    let mut emit_256 = |mmmmm: u8, pp: u8, w: u8, l: u8, opcode: u8| {
        if let Some(mem) = rhs_mem {
            emit_vex_mem(bytes, mmmmm, pp, w, l, opcode, dst, lhs, mem);
        } else {
            emit_vex_rr(bytes, mmmmm, pp, w, l, opcode, dst, lhs, rhs);
        }
    };
    match op {
        Simd128Op::BitAnd => emit_256(1, 1, 0, 1, 0xDB),
        Simd128Op::BitOr => emit_256(1, 1, 0, 1, 0xEB),
        Simd128Op::BitXor => emit_256(1, 1, 0, 1, 0xEF),
        Simd128Op::Add8 => emit_256(1, 1, 0, 1, 0xFC),
        Simd128Op::Add16 => emit_256(1, 1, 0, 1, 0xFD),
        Simd128Op::Add32 => emit_256(1, 1, 0, 1, 0xFE),
        Simd128Op::Add64 => emit_256(1, 1, 0, 1, 0xD4),
        Simd128Op::Sub8 => emit_256(1, 1, 0, 1, 0xF8),
        Simd128Op::Sub16 => emit_256(1, 1, 0, 1, 0xF9),
        Simd128Op::Sub32 => emit_256(1, 1, 0, 1, 0xFA),
        Simd128Op::Sub64 => emit_256(1, 1, 0, 1, 0xFB),
        Simd128Op::CmpEq8 => emit_256(1, 1, 0, 1, 0x74),
        Simd128Op::CmpEq16 => emit_256(1, 1, 0, 1, 0x75),
        Simd128Op::CmpEq32 => emit_256(1, 1, 0, 1, 0x76),
        Simd128Op::CmpEq64 => emit_256(2, 1, 0, 1, 0x29),
        Simd128Op::CmpGtS8 => emit_256(1, 1, 0, 1, 0x64),
        Simd128Op::CmpGtS16 => emit_256(1, 1, 0, 1, 0x65),
        Simd128Op::CmpGtS32 => emit_256(1, 1, 0, 1, 0x66),
        Simd128Op::CmpLtS8 => emit_vex_rr(bytes, 1, 1, 0, 1, 0x64, dst, rhs, lhs),
        Simd128Op::CmpLtS16 => emit_vex_rr(bytes, 1, 1, 0, 1, 0x65, dst, rhs, lhs),
        Simd128Op::CmpLtS32 => emit_vex_rr(bytes, 1, 1, 0, 1, 0x66, dst, rhs, lhs),
        Simd128Op::CmpGtU8 => {
            // Pure-VEX unsigned `lhs > rhs`: `!(max_u8(lhs, rhs) == rhs)` using scratch `ymm0`
            // (never aliases `rhs` in `{1, 2..15}` or `dst` in `2..15`!).
            debug_assert!(rhs != 0 && dst != 0);
            emit_vex_rr(bytes, 1, 1, 0, 1, 0xDE, 0, lhs, rhs);
            emit_vex_rr(bytes, 1, 1, 0, 1, 0x74, 0, 0, rhs);
            emit_vex_rr(bytes, 1, 1, 0, 1, 0x74, dst, dst, dst);
            emit_vex_rr(bytes, 1, 1, 0, 1, 0xEF, dst, dst, 0);
        }
        Simd128Op::CmpLtU8 => {
            // Pure-VEX unsigned `lhs < rhs`: `!(max_u8(rhs, lhs) == lhs)` using scratch `ymm1`
            // (never aliases `lhs` in `{0, 2..15}` or `dst` in `2..15`!).
            debug_assert!(lhs != 1 && dst != 1);
            emit_vex_rr(bytes, 1, 1, 0, 1, 0xDE, 1, rhs, lhs);
            emit_vex_rr(bytes, 1, 1, 0, 1, 0x74, 1, 1, lhs);
            emit_vex_rr(bytes, 1, 1, 0, 1, 0x74, dst, dst, dst);
            emit_vex_rr(bytes, 1, 1, 0, 1, 0xEF, dst, dst, 1);
        }
        Simd128Op::MinU8 => emit_256(1, 1, 0, 1, 0xDA),
        Simd128Op::MaxU8 => emit_256(1, 1, 0, 1, 0xDE),
        Simd128Op::MinS8 => emit_256(2, 1, 0, 1, 0x38),
        Simd128Op::MaxS8 => emit_256(2, 1, 0, 1, 0x3C),
        Simd128Op::Pshufb => emit_256(2, 1, 0, 1, 0x00),
        Simd128Op::Bitmask8 => {
            let d = bitmask_dst.unwrap_or(PReg::Rax) as u8;
            emit_vex_rr(bytes, 1, 1, 0, 1, 0xD7, d, 0, lhs);
        }
        Simd128Op::Pclmul00 => {
            emit_256(3, 1, 0, 1, 0x44);
            bytes.push(0x00);
        }
        Simd128Op::Pclmul01 => {
            emit_256(3, 1, 0, 1, 0x44);
            bytes.push(0x01);
        }
        Simd128Op::Pclmul10 => {
            emit_256(3, 1, 0, 1, 0x44);
            bytes.push(0x10);
        }
        Simd128Op::Pclmul11 => {
            emit_256(3, 1, 0, 1, 0x44);
            bytes.push(0x11);
        }
        Simd128Op::Palignr(imm) => {
            // VEX.256.66.0F3A.WIG 0F /r ib: VPALIGNR dst, lhs(hi), rhs/m256(lo), imm8
            emit_256(3, 1, 0, 1, 0x0F);
            bytes.push(imm);
        }
        Simd128Op::Perm2x128(imm) => {
            // VEX.256.66.0F3A.W0 46 /r ib: VPERM2I128 dst, lhs, rhs/m256, imm8
            emit_256(3, 1, 0, 1, 0x46);
            bytes.push(imm);
        }
        Simd128Op::ShrU16Imm(imm) => {
            // VEX.256.66.0F.WIG 71 /2 ib: VPSRLW dst(vvvv), lhs(rm), imm8
            emit_vex_rr(bytes, 1, 1, 0, 1, 0x71, 2, dst, lhs);
            bytes.push(imm);
        }
        Simd128Op::Shl16Imm(imm) => {
            // VEX.256.66.0F.WIG 71 /6 ib: VPSLLW dst(vvvv), lhs(rm), imm8
            emit_vex_rr(bytes, 1, 1, 0, 1, 0x71, 6, dst, lhs);
            bytes.push(imm);
        }
        Simd128Op::ShrU32Imm(imm) => {
            // VEX.256.66.0F.WIG 72 /2 ib: VPSRLD dst(vvvv), lhs(rm), imm8
            emit_vex_rr(bytes, 1, 1, 0, 1, 0x72, 2, dst, lhs);
            bytes.push(imm);
        }
        Simd128Op::ShrU64Imm(imm) => {
            // VEX.256.66.0F.WIG 73 /2 ib: VPSRLQ dst(vvvv), lhs(rm), imm8
            emit_vex_rr(bytes, 1, 1, 0, 1, 0x73, 2, dst, lhs);
            bytes.push(imm);
        }
        _ => unreachable!("unsupported 256-bit SimdWide op: {op:?}"),
    }
}

fn phys(r: Reg) -> PReg {
    match r {
        Reg::Phys(p) => p,
        Reg::Virt(_) => PReg::Rax,
    }
}

fn modrm(md: u8, reg: u8, rm: u8) -> u8 {
    ((md & 3) << 6) | ((reg & 7) << 3) | (rm & 7)
}

fn sib(scale: u8, index: u8, base: u8) -> u8 {
    let s = match scale {
        1 => 0,
        2 => 1,
        4 => 2,
        _ => 3,
    };
    (s << 6) | ((index & 7) << 3) | (base & 7)
}

fn emit_rex(bytes: &mut Vec<u8>, w: bool, reg: u8, idx: u8, rm: u8) {
    let rex = 0x40
        | (if w { 8 } else { 0 })
        | (if reg >= 8 { 4 } else { 0 })
        | (if idx >= 8 { 2 } else { 0 })
        | (if rm >= 8 { 1 } else { 0 });
    if rex != 0x40 {
        bytes.push(rex);
    }
}

fn emit_push(bytes: &mut Vec<u8>, r: PReg) {
    if (r as u8) >= 8 {
        bytes.push(0x41);
    }
    bytes.push(0x50 + ((r as u8) & 7));
}

fn emit_pop(bytes: &mut Vec<u8>, r: PReg) {
    if (r as u8) >= 8 {
        bytes.push(0x41);
    }
    bytes.push(0x58 + ((r as u8) & 7));
}

fn emit_mov_rr(bytes: &mut Vec<u8>, dst: PReg, src: PReg) {
    emit_mov_rr_w(bytes, true, dst, src);
}

fn emit_mov_rr_w(bytes: &mut Vec<u8>, rex_w: bool, dst: PReg, src: PReg) {
    emit_rex(bytes, rex_w, src as u8, 0, dst as u8);
    bytes.push(0x89);
    bytes.push(modrm(3, src as u8, dst as u8));
}

fn emit_xor_r32_zero(bytes: &mut Vec<u8>, dst: PReg) {
    emit_rex(bytes, false, dst as u8, 0, dst as u8);
    bytes.push(0x31);
    bytes.push(modrm(3, dst as u8, dst as u8));
}

fn emit_mov_r32_imm32(bytes: &mut Vec<u8>, dst: PReg, imm: u32) {
    if (dst as u8) >= 8 {
        bytes.push(0x41);
    }
    bytes.push(0xB8 + ((dst as u8) & 7));
    bytes.extend_from_slice(&imm.to_le_bytes());
}

fn emit_alu_rr_w(bytes: &mut Vec<u8>, rex_w: bool, opcode: u8, dst: PReg, src: PReg) {
    emit_rex(bytes, rex_w, src as u8, 0, dst as u8);
    bytes.push(opcode);
    bytes.push(modrm(3, src as u8, dst as u8));
}

fn emit_alu_ri_w(bytes: &mut Vec<u8>, rex_w: bool, subop: u8, dst: PReg, imm: i32) {
    emit_rex(bytes, rex_w, 0, 0, dst as u8);
    if let Ok(i8v) = i8::try_from(imm) {
        bytes.push(0x83);
        bytes.push(modrm(3, subop, dst as u8));
        bytes.push(i8v as u8);
    } else if dst == PReg::Rax {
        // Dedicated 1-byte-shorter accumulator encoding (`05/0D/25/2D/35/3D imm32`, no ModRM)!
        bytes.push(0x05 + (subop << 3));
        bytes.extend_from_slice(&imm.to_le_bytes());
    } else {
        bytes.push(0x81);
        bytes.push(modrm(3, subop, dst as u8));
        bytes.extend_from_slice(&imm.to_le_bytes());
    }
}

fn emit_sub_rsp_imm(bytes: &mut Vec<u8>, imm: i32) {
    emit_alu_ri_w(bytes, true, 5, PReg::Rsp, imm);
}

fn emit_add_rsp_imm(bytes: &mut Vec<u8>, imm: i32) {
    emit_alu_ri_w(bytes, true, 0, PReg::Rsp, imm);
}

fn emit_mem_op_byte(bytes: &mut Vec<u8>, opcodes: &[u8], reg: u8, mem: MemOp) {
    let base = phys(mem.base) as u8;
    let idx = mem.index.map(|(ir, sc)| (phys(ir) as u8, sc));
    let idx_num = idx.map_or(0, |(r, _)| r);
    let rex = 0x40
        | (if reg >= 8 { 4 } else { 0 })
        | (if idx_num >= 8 { 2 } else { 0 })
        | (if base >= 8 { 1 } else { 0 });
    if rex != 0x40 || (4..=7).contains(&reg) {
        bytes.push(rex);
    }
    bytes.extend_from_slice(opcodes);
    emit_modrm_sib_disp(bytes, reg, base, idx, mem.disp);
}

fn emit_mem_op(bytes: &mut Vec<u8>, rex_w: bool, opcodes: &[u8], reg: u8, mem: MemOp) {
    let base = phys(mem.base) as u8;
    let idx = mem.index.map(|(ir, sc)| (phys(ir) as u8, sc));
    let idx_num = idx.map_or(0, |(r, _)| r);

    emit_rex(bytes, rex_w, reg, idx_num, base);
    bytes.extend_from_slice(opcodes);
    emit_modrm_sib_disp(bytes, reg, base, idx, mem.disp);
}

fn emit_modrm_sib_disp(
    bytes: &mut Vec<u8>,
    reg: u8,
    base: u8,
    idx: Option<(u8, u8)>,
    disp: i32,
) {
    let needs_disp0_workaround = (base & 7) == 5 && disp == 0;
    let (md, disp_bytes) = if disp == 0 && !needs_disp0_workaround {
        (0u8, 0usize)
    } else if i8::try_from(disp).is_ok() {
        (1u8, 1usize)
    } else {
        (2u8, 4usize)
    };

    if let Some((ir, sc)) = idx {
        bytes.push(modrm(md, reg, 4)); // SIB escape
        bytes.push(sib(sc, ir, base));
    } else if (base & 7) == 4 {
        bytes.push(modrm(md, reg, 4));
        bytes.push(sib(1, 4, base));
    } else {
        bytes.push(modrm(md, reg, base));
    }

    match disp_bytes {
        1 => bytes.push((disp as i8) as u8),
        4 => bytes.extend_from_slice(&disp.to_le_bytes()),
        _ => {}
    }
}

fn cc_code(cc: CondCode) -> u8 {
    match cc {
        CondCode::E => 0x4,
        CondCode::Ne => 0x5,
        CondCode::L => 0xC,
        CondCode::Ge => 0xD,
        CondCode::Le => 0xE,
        CondCode::G => 0xF,
        CondCode::B => 0x2,
        CondCode::Ae => 0x3,
        CondCode::Be => 0x6,
        CondCode::A => 0x7,
    }
}

/// Machine-level reference evaluator for register-allocated `MFunc` (differential testing!).
/// Executes the exact physical x86-64 register/memory semantics including flags, SIB addressing,
/// spills, and calls, returning `(rax, executed_inst_count)`.
pub fn eval_machine(mfunc: &MFunc, args: &[u64]) -> Result<(u64, u64), String> {
    let mut regs = [0u64; 16];
    let mut xmms = [0u128; 16];
    let mut stack = vec![0u8; 65536];
    let rbp_base = 32768u64;
    regs[PReg::Rbp as usize] = rbp_base;
    regs[PReg::Rsp as usize] = rbp_base - u64::from(mfunc.total_frame_bytes);

    for (i, &val) in args.iter().enumerate() {
        if let Some(&pr) = SYSV_ARG_REGS.get(i) {
            regs[pr as usize] = val;
        }
    }

    let mut label_to_idx: HashMap<u32, usize> = HashMap::default();
    for (i, b) in mfunc.blocks.iter().enumerate() {
        label_to_idx.insert(b.label, i);
    }

    let mut cur_bi = 0usize;
    let mut last_cmp: (u64, u64) = (0, 0);
    let mut last_cf = false;
    let mut executed = 0u64;

    let read_mem = |stack: &[u8], addr: u64, w: u8| -> Result<u64, String> {
        let a = addr as usize;
        let len = w as usize;
        if a + len > stack.len() {
            return Err(format!("machine eval read OOB at {addr}"));
        }
        let mut buf = [0u8; 8];
        buf[..len].copy_from_slice(&stack[a..a + len]);
        Ok(u64::from_le_bytes(buf))
    };

    let write_mem = |stack: &mut [u8], addr: u64, val: u64, w: u8| -> Result<(), String> {
        let a = addr as usize;
        let len = w as usize;
        if a + len > stack.len() {
            return Err(format!("machine eval write OOB at {addr}"));
        }
        let raw = val.to_le_bytes();
        stack[a..a + len].copy_from_slice(&raw[..len]);
        Ok(())
    };

    let calc_addr = |regs: &[u64; 16], m: MemOp| -> u64 {
        let base = regs[phys(m.base) as usize];
        let idx = m
            .index
            .map_or(0, |(ir, sc)| regs[phys(ir) as usize].wrapping_mul(u64::from(sc)));
        base.wrapping_add(idx).wrapping_add(m.disp as i64 as u64)
    };

    let eval_cc = |cc: CondCode, (l, r): (u64, u64)| -> bool {
        match cc {
            CondCode::E => l == r,
            CondCode::Ne => l != r,
            CondCode::L => (l as i64) < (r as i64),
            CondCode::Le => (l as i64) <= (r as i64),
            CondCode::G => (l as i64) > (r as i64),
            CondCode::Ge => (l as i64) >= (r as i64),
            CondCode::B => l < r,
            CondCode::Be => l <= r,
            CondCode::A => l > r,
            CondCode::Ae => l >= r,
        }
    };

    loop {
        if cur_bi >= mfunc.blocks.len() {
            return Err("fell off end of MFunc".into());
        }
        let mut jumped = false;
        for inst in &mfunc.blocks[cur_bi].insts {
            executed += 1;
            if executed > 2_000_000 {
                return Err("machine eval step limit exceeded".into());
            }
            match inst {
                MInst::MovImm { dst, imm } => regs[phys(*dst) as usize] = *imm as u64,
                MInst::Mov { dst, src } => regs[phys(*dst) as usize] = regs[phys(*src) as usize],
                MInst::Mov32 { dst, src } => {
                    regs[phys(*dst) as usize] = u64::from(regs[phys(*src) as usize] as u32);
                }
                MInst::AluRR {
                    op,
                    dst,
                    lhs,
                    rhs,
                    is_32,
                } => {
                    let l = regs[phys(*lhs) as usize];
                    let r = regs[phys(*rhs) as usize];
                    let res = if *is_32 {
                        let l32 = l as u32;
                        let r32 = r as u32;
                        let res32 = match op {
                            AluOp::Add => l32.wrapping_add(r32),
                            AluOp::Sub => l32.wrapping_sub(r32),
                            AluOp::Imul => l32.wrapping_mul(r32),
                            AluOp::And => l32 & r32,
                            AluOp::Or => l32 | r32,
                            AluOp::Xor => l32 ^ r32,
                            AluOp::Shl => l32.wrapping_shl(r32),
                            AluOp::Shr => l32.wrapping_shr(r32),
                            AluOp::Sar => (l32 as i32).wrapping_shr(r32) as u32,
                        };
                        u64::from(res32)
                    } else {
                        match op {
                            AluOp::Add => l.wrapping_add(r),
                            AluOp::Sub => l.wrapping_sub(r),
                            AluOp::Imul => l.wrapping_mul(r),
                            AluOp::And => l & r,
                            AluOp::Or => l | r,
                            AluOp::Xor => l ^ r,
                            AluOp::Shl => l.wrapping_shl(r as u32),
                            AluOp::Shr => l.wrapping_shr(r as u32),
                            AluOp::Sar => (l as i64).wrapping_shr(r as u32) as u64,
                        }
                    };
                    regs[phys(*dst) as usize] = res;
                    if matches!(op, AluOp::Sub | AluOp::And | AluOp::Or | AluOp::Xor) {
                        last_cmp = (res, 0);
                    }
                }
                MInst::AluRI {
                    op,
                    dst,
                    lhs,
                    imm,
                    is_32,
                } => {
                    let l = regs[phys(*lhs) as usize];
                    let res = if *is_32 {
                        let l32 = l as u32;
                        let r32 = *imm as u32;
                        let res32 = match op {
                            AluOp::Add => l32.wrapping_add(r32),
                            AluOp::Sub => l32.wrapping_sub(r32),
                            AluOp::Imul => l32.wrapping_mul(r32),
                            AluOp::And => l32 & r32,
                            AluOp::Or => l32 | r32,
                            AluOp::Xor => l32 ^ r32,
                            AluOp::Shl => l32.wrapping_shl(r32),
                            AluOp::Shr => l32.wrapping_shr(r32),
                            AluOp::Sar => (l32 as i32).wrapping_shr(r32) as u32,
                        };
                        u64::from(res32)
                    } else {
                        let r = *imm as i64 as u64;
                        match op {
                            AluOp::Add => l.wrapping_add(r),
                            AluOp::Sub => l.wrapping_sub(r),
                            AluOp::Imul => l.wrapping_mul(r),
                            AluOp::And => l & r,
                            AluOp::Or => l | r,
                            AluOp::Xor => l ^ r,
                            AluOp::Shl => l.wrapping_shl(*imm as u32),
                            AluOp::Shr => l.wrapping_shr(*imm as u32),
                            AluOp::Sar => (l as i64).wrapping_shr(*imm as u32) as u64,
                        }
                    };
                    regs[phys(*dst) as usize] = res;
                    if *dst == *lhs
                        && matches!(
                            op,
                            AluOp::Add | AluOp::Sub | AluOp::And | AluOp::Or | AluOp::Xor
                        )
                    {
                        last_cmp = (res, 0);
                    }
                }
                MInst::UnaryNeg { dst, src, is_32 } => {
                    let v = regs[phys(*src) as usize];
                    regs[phys(*dst) as usize] = if *is_32 {
                        u64::from((v as u32).wrapping_neg())
                    } else {
                        (v as i64).wrapping_neg() as u64
                    };
                }
                MInst::UnaryNot { dst, src, is_32 } => {
                    let v = regs[phys(*src) as usize];
                    regs[phys(*dst) as usize] = if *is_32 {
                        u64::from(!(v as u32))
                    } else {
                        !v
                    };
                }
                MInst::Div {
                    dst,
                    lhs,
                    rhs,
                    signed,
                    is_rem,
                } => {
                    let l = regs[phys(*lhs) as usize];
                    let r = regs[phys(*rhs) as usize];
                    if r == 0 {
                        return Err("division by zero".into());
                    }
                    regs[phys(*dst) as usize] = match (*signed, *is_rem) {
                        (true, false) => (l as i64).wrapping_div(r as i64) as u64,
                        (true, true) => (l as i64).wrapping_rem(r as i64) as u64,
                        (false, false) => l / r,
                        (false, true) => l % r,
                    };
                }
                MInst::MulHi {
                    dst,
                    lhs,
                    rhs,
                    signed,
                } => {
                    let l = regs[phys(*lhs) as usize];
                    let r = regs[phys(*rhs) as usize];
                    let hi = if *signed {
                        ((i128::from(l as i64) * i128::from(r as i64)) >> 64) as u64
                    } else {
                        ((u128::from(l) * u128::from(r)) >> 64) as u64
                    };
                    regs[phys(*dst) as usize] = hi;
                }
                MInst::MulWide {
                    dst_lo,
                    dst_hi,
                    lhs,
                    rhs,
                    signed,
                } => {
                    let l = regs[phys(*lhs) as usize];
                    let r = regs[phys(*rhs) as usize];
                    let (lo, hi) = if *signed {
                        let p = i128::from(l as i64) * i128::from(r as i64);
                        (p as u64, (p >> 64) as u64)
                    } else {
                        let p = u128::from(l) * u128::from(r);
                        (p as u64, (p >> 64) as u64)
                    };
                    regs[phys(*dst_lo) as usize] = lo;
                    regs[phys(*dst_hi) as usize] = hi;
                }
                MInst::RotateImm {
                    dst,
                    src,
                    imm,
                    left,
                    bits,
                } => {
                    let s = regs[phys(*src) as usize];
                    let amt = u32::from(*imm);
                    let res = match (*bits, *left) {
                        (64, true) => s.rotate_left(amt),
                        (64, false) => s.rotate_right(amt),
                        (32, true) => u64::from((s as u32).rotate_left(amt)),
                        (32, false) => u64::from((s as u32).rotate_right(amt)),
                        (16, true) => u64::from((s as u16).rotate_left(amt)),
                        (16, false) => u64::from((s as u16).rotate_right(amt)),
                        (_, true) => u64::from((s as u8).rotate_left(amt)),
                        (_, false) => u64::from((s as u8).rotate_right(amt)),
                    };
                    regs[phys(*dst) as usize] = res;
                }
                MInst::RotateCl {
                    dst,
                    src,
                    cnt,
                    left,
                    bits,
                } => {
                    let s = regs[phys(*src) as usize];
                    let amt = (regs[phys(*cnt) as usize] as u32) & (u32::from(*bits) - 1);
                    let res = match (*bits, *left) {
                        (64, true) => s.rotate_left(amt),
                        (64, false) => s.rotate_right(amt),
                        (32, true) => u64::from((s as u32).rotate_left(amt)),
                        (32, false) => u64::from((s as u32).rotate_right(amt)),
                        (16, true) => u64::from((s as u16).rotate_left(amt)),
                        (16, false) => u64::from((s as u16).rotate_right(amt)),
                        (_, true) => u64::from((s as u8).rotate_left(amt)),
                        (_, false) => u64::from((s as u8).rotate_right(amt)),
                    };
                    regs[phys(*dst) as usize] = res;
                }
                MInst::AluOverflow {
                    is_sub,
                    signed,
                    is_32,
                    dst,
                    ovf,
                    lhs,
                    rhs,
                } => {
                    let l = regs[phys(*lhs) as usize];
                    let r = regs[phys(*rhs) as usize];
                    let (res, of) = match (*is_32, *is_sub, *signed) {
                        (false, false, false) => l.overflowing_add(r),
                        (false, true, false) => l.overflowing_sub(r),
                        (false, false, true) => {
                            let (v, o) = (l as i64).overflowing_add(r as i64);
                            (v as u64, o)
                        }
                        (false, true, true) => {
                            let (v, o) = (l as i64).overflowing_sub(r as i64);
                            (v as u64, o)
                        }
                        (true, false, false) => {
                            let (v, o) = (l as u32).overflowing_add(r as u32);
                            (u64::from(v), o)
                        }
                        (true, true, false) => {
                            let (v, o) = (l as u32).overflowing_sub(r as u32);
                            (u64::from(v), o)
                        }
                        (true, false, true) => {
                            let (v, o) = (l as i32).overflowing_add(r as i32);
                            (u64::from(v as u32), o)
                        }
                        (true, true, true) => {
                            let (v, o) = (l as i32).overflowing_sub(r as i32);
                            (u64::from(v as u32), o)
                        }
                    };
                    regs[phys(*dst) as usize] = res;
                    regs[phys(*ovf) as usize] = u64::from(of);
                }
                MInst::ShrdImm { dst, lo, hi, imm } => {
                    let l = regs[phys(*lo) as usize];
                    let h = regs[phys(*hi) as usize];
                    regs[phys(*dst) as usize] = (l >> *imm) | (h << (64 - *imm));
                }
                MInst::AddCarry {
                    dst_lo,
                    carry,
                    lhs,
                    rhs,
                } => {
                    let l = regs[phys(*lhs) as usize];
                    let r = regs[phys(*rhs) as usize];
                    let (sum, cf) = l.overflowing_add(r);
                    last_cf = cf;
                    regs[phys(*dst_lo) as usize] = sum;
                    if let Some(c) = carry {
                        regs[phys(*c) as usize] = u64::from(cf);
                    }
                }
                MInst::AdcRR { dst, lhs, rhs } => {
                    let l = regs[phys(*lhs) as usize];
                    let r = regs[phys(*rhs) as usize];
                    let (s1, c1) = l.overflowing_add(r);
                    let (s2, c2) = s1.overflowing_add(u64::from(last_cf));
                    last_cf = c1 || c2;
                    regs[phys(*dst) as usize] = s2;
                }
                MInst::AdcRI { dst, lhs, imm } => {
                    let l = regs[phys(*lhs) as usize];
                    let r = *imm as i64 as u64;
                    let (s1, c1) = l.overflowing_add(r);
                    let (s2, c2) = s1.overflowing_add(u64::from(last_cf));
                    last_cf = c1 || c2;
                    regs[phys(*dst) as usize] = s2;
                }
                MInst::BitOp {
                    kind,
                    bits,
                    dst,
                    src,
                    ..
                } => {
                    let raw = regs[phys(*src) as usize];
                    let masked = if *bits >= 64 {
                        raw
                    } else {
                        raw & ((1u64 << *bits) - 1)
                    };
                    regs[phys(*dst) as usize] = match kind {
                        BitCountKind::Ones => u64::from(masked.count_ones()),
                        BitCountKind::TrailingZeros => {
                            if masked == 0 {
                                u64::from(*bits)
                            } else {
                                u64::from(masked.trailing_zeros())
                            }
                        }
                        BitCountKind::LeadingZeros => {
                            if masked == 0 {
                                u64::from(*bits)
                            } else {
                                u64::from(masked.leading_zeros() - (64 - u32::from(*bits)))
                            }
                        }
                    };
                }
                MInst::MovToXmm { xmm, src, is_f32 } => {
                    let v = regs[phys(*src) as usize];
                    xmms[*xmm as usize] = if *is_f32 {
                        u128::from(v as u32)
                    } else {
                        u128::from(v)
                    };
                }
                MInst::MovHiToXmm { xmm, src } => {
                    let hi = regs[phys(*src) as usize];
                    xmms[*xmm as usize] = (xmms[*xmm as usize] & u128::from(u64::MAX))
                        | (u128::from(hi) << 64);
                }
                MInst::MovFromXmm { dst, xmm, is_f32 } => {
                    let v = xmms[*xmm as usize] as u64;
                    regs[phys(*dst) as usize] = if *is_f32 { u64::from(v as u32) } else { v };
                }
                MInst::MovHiFromXmm { dst, xmm } => {
                    regs[phys(*dst) as usize] = (xmms[*xmm as usize] >> 64) as u64;
                }
                MInst::MovXmm { dst, src } => {
                    xmms[*dst as usize] = xmms[*src as usize];
                }
                MInst::LoadXmm128 { xmm, mem } => {
                    let addr = calc_addr(&regs, *mem);
                    let lo = read_mem(&stack, addr, 8)?;
                    let hi = read_mem(&stack, addr.wrapping_add(8), 8)?;
                    xmms[*xmm as usize] = u128::from(lo) | (u128::from(hi) << 64);
                }
                MInst::StoreXmm128 { mem, xmm } => {
                    let addr = calc_addr(&regs, *mem);
                    let v = xmms[*xmm as usize];
                    write_mem(&mut stack, addr, v as u64, 8)?;
                    write_mem(&mut stack, addr.wrapping_add(8), (v >> 64) as u64, 8)?;
                }
                MInst::Simd128Xmm {
                    op,
                    dst,
                    rhs,
                    bitmask_dst,
                } => {
                    let a128 = xmms[*dst as usize];
                    let b128 = xmms[*rhs as usize];
                    let lane_op = |w: usize, f: fn(u64, u64) -> u64| -> u128 {
                        let ab = a128.to_le_bytes();
                        let bb = b128.to_le_bytes();
                        let mut out = [0u8; 16];
                        for off in (0..16).step_by(w) {
                            let mut la = [0u8; 8];
                            let mut lb = [0u8; 8];
                            la[..w].copy_from_slice(&ab[off..off + w]);
                            lb[..w].copy_from_slice(&bb[off..off + w]);
                            let r = f(u64::from_le_bytes(la), u64::from_le_bytes(lb)).to_le_bytes();
                            out[off..off + w].copy_from_slice(&r[..w]);
                        }
                        u128::from_le_bytes(out)
                    };
                    match op {
                        kfrc_body::Simd128Op::BitAnd => xmms[*dst as usize] = a128 & b128,
                        kfrc_body::Simd128Op::BitOr => xmms[*dst as usize] = a128 | b128,
                        kfrc_body::Simd128Op::BitXor => xmms[*dst as usize] = a128 ^ b128,
                        kfrc_body::Simd128Op::Add8 => xmms[*dst as usize] = lane_op(1, u64::wrapping_add),
                        kfrc_body::Simd128Op::Add16 => xmms[*dst as usize] = lane_op(2, u64::wrapping_add),
                        kfrc_body::Simd128Op::Add32 => xmms[*dst as usize] = lane_op(4, u64::wrapping_add),
                        kfrc_body::Simd128Op::Add64 => xmms[*dst as usize] = lane_op(8, u64::wrapping_add),
                        kfrc_body::Simd128Op::Sub8 => xmms[*dst as usize] = lane_op(1, u64::wrapping_sub),
                        kfrc_body::Simd128Op::Sub16 => xmms[*dst as usize] = lane_op(2, u64::wrapping_sub),
                        kfrc_body::Simd128Op::Sub32 => xmms[*dst as usize] = lane_op(4, u64::wrapping_sub),
                        kfrc_body::Simd128Op::Sub64 => xmms[*dst as usize] = lane_op(8, u64::wrapping_sub),
                        kfrc_body::Simd128Op::CmpEq8 => {
                            xmms[*dst as usize] = lane_op(1, |x, y| if x == y { 0xff } else { 0 });
                        }
                        kfrc_body::Simd128Op::Bitmask8 => {
                            if let Some(bd) = bitmask_dst {
                                let ab = a128.to_le_bytes();
                                let mut mask = 0u64;
                                for (i, &byte) in ab.iter().enumerate() {
                                    if (byte & 0x80) != 0 {
                                        mask |= 1u64 << i;
                                    }
                                }
                                regs[phys(*bd) as usize] = mask;
                            }
                        }
                        kfrc_body::Simd128Op::PsadBw => {
                            let ab = a128.to_le_bytes();
                            let bb = b128.to_le_bytes();
                            let lo: u64 = (0..8).map(|i| u64::from(ab[i].abs_diff(bb[i]))).sum();
                            let hi: u64 = (8..16).map(|i| u64::from(ab[i].abs_diff(bb[i]))).sum();
                            xmms[*dst as usize] = u128::from(lo) | (u128::from(hi) << 64);
                        }
                        kfrc_body::Simd128Op::Splat8 => {
                            let byte = (a128 as u8) as u64;
                            let w = byte * 0x0101_0101_0101_0101u64;
                            xmms[*dst as usize] = u128::from(w) | (u128::from(w) << 64);
                        }
                        kfrc_body::Simd128Op::Splat16 => {
                            let h = (a128 as u16) as u64;
                            let w = h | (h << 16) | (h << 32) | (h << 48);
                            xmms[*dst as usize] = u128::from(w) | (u128::from(w) << 64);
                        }
                        kfrc_body::Simd128Op::Splat32 => {
                            let d = (a128 as u32) as u64;
                            let w = d | (d << 32);
                            xmms[*dst as usize] = u128::from(w) | (u128::from(w) << 64);
                        }
                        kfrc_body::Simd128Op::Splat64 => {
                            let w = a128 as u64;
                            xmms[*dst as usize] = u128::from(w) | (u128::from(w) << 64);
                        }
                        _ => {}
                    }
                }
                MInst::CmpRR { lhs, rhs, is_32 } => {
                    let l = regs[phys(*lhs) as usize];
                    let r = regs[phys(*rhs) as usize];
                    last_cmp = if *is_32 {
                        (l as u32 as i32 as i64 as u64, r as u32 as i32 as i64 as u64)
                    } else {
                        (l, r)
                    };
                }
                MInst::CmpRI { lhs, imm, is_32 } => {
                    let l = regs[phys(*lhs) as usize];
                    last_cmp = if *is_32 {
                        (l as u32 as i32 as i64 as u64, *imm as i64 as u64)
                    } else {
                        (l, *imm as i64 as u64)
                    };
                }
                MInst::TestRI { lhs, imm, is_32 } => {
                    let l = regs[phys(*lhs) as usize];
                    let masked = if *is_32 {
                        u64::from((l as u32) & (*imm as u32))
                    } else {
                        l & (*imm as i64 as u64)
                    };
                    last_cmp = (masked, 0);
                }
                MInst::CmpRM {
                    reg,
                    mem,
                    mem_is_lhs,
                    is_32,
                } => {
                    let addr = calc_addr(&regs, *mem);
                    let m = read_mem(&stack, addr, if *is_32 { 4 } else { 8 })?;
                    let r = regs[phys(*reg) as usize];
                    let (l, rv) = if *mem_is_lhs { (m, r) } else { (r, m) };
                    last_cmp = if *is_32 {
                        (l as u32 as i32 as i64 as u64, rv as u32 as i32 as i64 as u64)
                    } else {
                        (l, rv)
                    };
                }
                MInst::CmpMI { mem, imm, is_32 } => {
                    let addr = calc_addr(&regs, *mem);
                    let m = read_mem(&stack, addr, if *is_32 { 4 } else { 8 })?;
                    last_cmp = if *is_32 {
                        (m as u32 as i32 as i64 as u64, *imm as i64 as u64)
                    } else {
                        (m, *imm as i64 as u64)
                    };
                }
                MInst::AluRM {
                    op,
                    dst,
                    mem,
                    is_32,
                } => {
                    let addr = calc_addr(&regs, *mem);
                    let r = read_mem(&stack, addr, if *is_32 { 4 } else { 8 })?;
                    let l = regs[phys(*dst) as usize];
                    regs[phys(*dst) as usize] = if *is_32 {
                        let l32 = l as u32;
                        let r32 = r as u32;
                        u64::from(match op {
                            AluOp::Add => l32.wrapping_add(r32),
                            AluOp::Sub => l32.wrapping_sub(r32),
                            AluOp::And => l32 & r32,
                            AluOp::Or => l32 | r32,
                            AluOp::Xor => l32 ^ r32,
                            _ => l32,
                        })
                    } else {
                        match op {
                            AluOp::Add => l.wrapping_add(r),
                            AluOp::Sub => l.wrapping_sub(r),
                            AluOp::And => l & r,
                            AluOp::Or => l | r,
                            AluOp::Xor => l ^ r,
                            _ => l,
                        }
                    };
                }
                MInst::SetCc { dst, cc } => {
                    regs[phys(*dst) as usize] = u64::from(eval_cc(*cc, last_cmp));
                }
                MInst::CMov {
                    dst,
                    cc,
                    src,
                    fallback,
                    is_32,
                } => {
                    let val = if eval_cc(*cc, last_cmp) {
                        regs[phys(*src) as usize]
                    } else {
                        regs[phys(*fallback) as usize]
                    };
                    regs[phys(*dst) as usize] = if *is_32 { u64::from(val as u32) } else { val };
                }
                MInst::Load { dst, mem, bytes } | MInst::AtomicLoad { dst, mem, bytes } => {
                    let addr = calc_addr(&regs, *mem);
                    regs[phys(*dst) as usize] = read_mem(&stack, addr, *bytes)?;
                }
                MInst::Store { mem, src, bytes } => {
                    let addr = calc_addr(&regs, *mem);
                    write_mem(&mut stack, addr, regs[phys(*src) as usize], *bytes)?;
                }
                MInst::StoreImm { mem, imm, bytes } => {
                    let addr = calc_addr(&regs, *mem);
                    write_mem(&mut stack, addr, *imm as i64 as u64, *bytes)?;
                }
                MInst::Lea { dst, mem } => {
                    regs[phys(*dst) as usize] = calc_addr(&regs, *mem);
                }
                MInst::Jmp { target } => {
                    cur_bi = *label_to_idx
                        .get(target)
                        .ok_or_else(|| format!("unknown label {target}"))?;
                    jumped = true;
                    break;
                }
                MInst::Jcc { cc, target } => {
                    if eval_cc(*cc, last_cmp) {
                        cur_bi = *label_to_idx
                            .get(target)
                            .ok_or_else(|| format!("unknown label {target}"))?;
                        jumped = true;
                        break;
                    }
                }
                MInst::JumpTable { idx, targets, .. } => {
                    let i = regs[phys(*idx) as usize] as usize;
                    let target = *targets
                        .get(i)
                        .ok_or_else(|| format!("jump table index {i} OOB (len={})", targets.len()))?;
                    cur_bi = *label_to_idx
                        .get(&target)
                        .ok_or_else(|| format!("unknown jump table label {target}"))?;
                    jumped = true;
                    break;
                }
                MInst::Ret { .. } => {
                    return Ok((regs[PReg::Rax as usize], executed));
                }
                MInst::MFence | MInst::Nop => {}
                MInst::Trap => return Err("trap executed".into()),
                other => return Err(format!("unsupported machine eval inst {other:?}")),
            }
        }
        if !jumped {
            cur_bi += 1;
        }
    }
}
